//! The UDP side channel, reported at the normal log level.
//!
//! IronRDP sets up the side channel (RDP-UDP, TLS on top, then the multitransport tunnel) and moves
//! the graphics pipeline onto it, but says what happened only at debug level and gives the server
//! no way to ask. This layer reads those few debug events whatever level the log is at, and
//! states the outcome at INFO, or at WARN for a side channel dropped while the session goes on,
//! which is how UDP failed unnoticed on omarchy-hyprland-114 (2026-11-28). IronRDP drops the side
//! channel the same way when the connection ends, and that is said at INFO as a normal close.
//!
//! The lines are logged from a thread of the layer's own, not from inside the event that prompted
//! them: A per-layer-filtered layer that logs from its own `on_event` lost those lines.

use std::{
    fmt,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
    info, warn,
};
use tracing_subscriber::{
    Layer,
    filter::{Filtered, Targets},
    layer::Context,
};

const RDPEUDP: &str = "ironrdp_rdpeudp::connection";
const SERVER: &str = "ironrdp_server::server";
const DRIVER: &str = "ironrdp_rdpeudp_tokio::driver";

const TARGET: &str = "lamco_rdp_server::udp";

/// The layer, with the filter that hands it IronRDP's UDP events at debug level and nothing else.
pub fn layer<S>() -> Filtered<UdpTransportReport, Targets, S>
where
    S: Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    filtered(UdpTransportReport::new(log_on_own_thread()))
}

fn filtered<S>(report: UdpTransportReport) -> Filtered<UdpTransportReport, Targets, S>
where
    S: Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    let targets = Targets::new()
        .with_target(RDPEUDP, Level::DEBUG)
        .with_target(SERVER, Level::DEBUG)
        .with_target(DRIVER, Level::DEBUG);
    report.with_filter(targets)
}

type Say = Box<dyn Fn(Report) + Send + Sync>;

/// A sender to a thread that logs each report through the process's own subscriber. Without the
/// thread, the reports are dropped and the log simply doesn't have them.
fn log_on_own_thread() -> Say {
    let (sender, receiver) = mpsc::channel::<Report>();
    let spawned = std::thread::Builder::new()
        .name("udp-report".to_string())
        .spawn(move || {
            for report in receiver {
                match report {
                    Report::Info(line) => info!(target: TARGET, "{line}"),
                    Report::Warn(line) => warn!(target: TARGET, "{line}"),
                }
            }
        });
    if spawned.is_err() {
        return Box::new(|_| {});
    }
    Box::new(move |report| {
        let _ = sender.send(report);
    })
}

pub struct UdpTransportReport {
    /// What the last RDP-UDP connection the server accepted runs on, for the line that says the
    /// picture moved to it.
    link: Mutex<Option<String>>,
    /// Whether the connection's client loop has ended for good (a disconnect, a redirection or an
    /// error), after which a dropped side channel is the connection closing. A reactivation ends
    /// the loop too, but the session goes on.
    connection_ended: AtomicBool,
    say: Say,
}

#[derive(Default)]
struct Fields {
    message: String,
    side: String,
    wire: String,
    mtu: Option<u64>,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        match field.name() {
            "message" => self.message = format!("{value:?}"),
            "side" => self.side = format!("{value:?}"),
            "wire" => self.wire = format!("{value:?}"),
            _ => {}
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message = value.to_string(),
            "side" => self.side = value.to_string(),
            "wire" => self.wire = value.to_string(),
            _ => {}
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "mtu" {
            self.mtu = Some(value);
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if field.name() == "mtu" {
            self.mtu = u64::try_from(value).ok();
        }
    }
}

/// `V1 { version: 2 }` as IronRDP debug-prints the wire format: The RDP-UDP version it carries.
fn udp_version(wire: &str) -> Option<&str> {
    let (_, rest) = wire.split_once("version: ")?;
    rest.split(|c: char| !c.is_ascii_digit())
        .next()
        .filter(|v| !v.is_empty())
}

impl UdpTransportReport {
    fn new(say: Say) -> Self {
        Self {
            link: Mutex::new(None),
            connection_ended: AtomicBool::new(false),
            say,
        }
    }

    fn link(&self) -> String {
        self.link
            .lock()
            .ok()
            .and_then(|link| link.clone())
            .unwrap_or_else(|| "RDP-UDP".to_string())
    }

    /// What one of IronRDP's UDP events means, as the line to log; `None` for events that
    /// change nothing worth saying.
    fn report(&self, target: &str, fields: &Fields) -> Option<Report> {
        let message = fields.message.as_str();
        match target {
            RDPEUDP if message == "Connection established" && fields.side == "Server" => {
                let version = udp_version(&fields.wire).unwrap_or("?");
                let link = match fields.mtu {
                    Some(mtu) => format!("RDP-UDP version {version}, MTU {mtu}"),
                    None => format!("RDP-UDP version {version}"),
                };
                if let Ok(mut slot) = self.link.lock() {
                    *slot = Some(link);
                }
                None
            }
            SERVER if message == "Client accepted" => {
                self.connection_ended.store(false, Ordering::Relaxed);
                None
            }
            SERVER if message.starts_with("End of client loop") => {
                let reactivation = message.contains("DeactivationReactivation");
                self.connection_ended
                    .store(!reactivation, Ordering::Relaxed);
                None
            }
            SERVER if message.starts_with("Soft-Sync request sent") => Some(Report::Info(
                "Asked the client to move the picture to the UDP side channel".to_string(),
            )),
            SERVER if message == "EGFX is now sent over the UDP transport" => {
                Some(Report::Info(format!(
                    "The picture now goes over the UDP side channel ({})",
                    self.link()
                )))
            }
            SERVER if message.starts_with("UDP transport did not come up") => Some(Report::Info(
                "The UDP side channel didn't come up; the session goes on over TCP".to_string(),
            )),
            DRIVER if message.starts_with("UDP driver dropped without finishing") => {
                if self.connection_ended.load(Ordering::Relaxed) {
                    return Some(Report::Info(format!(
                        "The UDP side channel ({}) closed with the connection",
                        self.link()
                    )));
                }
                Some(Report::Warn(format!(
                    "The UDP side channel ({}) was dropped; whatever it carried goes over TCP \
                     from now on",
                    self.link()
                )))
            }
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Report {
    Info(String),
    Warn(String),
}

impl<S: Subscriber> Layer<S> for UdpTransportReport {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        if let Some(report) = self.report(event.metadata().target(), &fields) {
            (self.say)(report);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::{EnvFilter, layer::SubscriberExt as _, registry::Registry};

    use super::*;

    /// IronRDP's own types, as far as their debug printing goes.
    #[derive(Debug)]
    enum Side {
        Server,
    }

    #[derive(Debug)]
    #[expect(
        dead_code,
        reason = "read only through Debug, as IronRDP's own WireFormat is"
    )]
    enum Wire {
        V1 { version: u8 },
    }

    /// What the report hands over for each of `emit`'s events, with the report filtered as in
    /// the log and beside an output filtered at INFO, as the log's own outputs are.
    fn with_report(emit: impl FnOnce()) -> Vec<Report> {
        let said = Arc::new(Mutex::new(Vec::new()));
        let collect = Arc::clone(&said);
        let report = UdpTransportReport::new(Box::new(move |r| collect.lock().unwrap().push(r)));
        let subscriber = Registry::default()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_test_writer()
                    .with_filter(EnvFilter::new("info")),
            )
            .with(filtered(report));
        tracing::subscriber::with_default(subscriber, emit);
        let said = said.lock().unwrap();
        said.iter()
            .map(|r| match r {
                Report::Info(l) => Report::Info(l.clone()),
                Report::Warn(l) => Report::Warn(l.clone()),
            })
            .collect()
    }

    #[test]
    fn the_move_to_udp_is_said_at_info_with_the_link() {
        let said = with_report(|| {
            tracing::debug!(
                target: "ironrdp_rdpeudp::connection",
                side = ?Side::Server,
                wire = ?Wire::V1 { version: 2 },
                mtu = 1232_u16,
                "Connection established"
            );
            tracing::debug!(
                target: "ironrdp_server::server",
                egfx_dvc_id = 4_u32,
                "Soft-Sync request sent, asking to move EGFX to reliable UDP"
            );
            tracing::debug!(
                target: "ironrdp_server::server",
                egfx_dvc_id = 4_u32,
                "EGFX is now sent over the UDP transport"
            );
        });
        assert_eq!(
            said,
            vec![
                Report::Info(
                    "Asked the client to move the picture to the UDP side channel".to_string()
                ),
                Report::Info(
                    "The picture now goes over the UDP side channel (RDP-UDP version 2, MTU 1232)"
                        .to_string()
                ),
            ]
        );
    }

    #[test]
    fn a_dropped_side_channel_is_a_warning() {
        let said = with_report(|| {
            tracing::debug!(
                target: "ironrdp_rdpeudp_tokio::driver",
                "UDP driver dropped without finishing, aborting the stream"
            );
        });
        assert!(
            matches!(said.as_slice(), [Report::Warn(line)] if line.contains("was dropped")),
            "{said:?}"
        );
    }

    #[test]
    fn a_side_channel_dropped_after_a_disconnect_is_a_normal_close() {
        let said = with_report(|| {
            tracing::debug!(target: "ironrdp_server::server", "Client accepted");
            tracing::debug!(target: "ironrdp_server::server", "End of client loop: Ok(Disconnect)");
            tracing::debug!(
                target: "ironrdp_rdpeudp_tokio::driver",
                "UDP driver dropped without finishing, aborting the stream"
            );
        });
        assert!(
            matches!(said.as_slice(), [Report::Info(line)] if line.contains("closed with the connection")),
            "{said:?}"
        );
    }

    #[test]
    fn a_side_channel_dropped_at_a_reactivation_is_a_warning() {
        let said = with_report(|| {
            tracing::debug!(target: "ironrdp_server::server", "Client accepted");
            tracing::debug!(
                target: "ironrdp_server::server",
                "End of client loop: Ok(DeactivationReactivation {{ desktop_size: DesktopSize {{ width: 1280, height: 800 }} }})"
            );
            tracing::debug!(
                target: "ironrdp_rdpeudp_tokio::driver",
                "UDP driver dropped without finishing, aborting the stream"
            );
        });
        assert!(
            matches!(said.as_slice(), [Report::Warn(line)] if line.contains("was dropped")),
            "{said:?}"
        );
    }

    #[test]
    fn a_new_connection_after_a_disconnect_warns_again() {
        let said = with_report(|| {
            tracing::debug!(target: "ironrdp_server::server", "End of client loop: Ok(Disconnect)");
            tracing::debug!(target: "ironrdp_server::server", "Client accepted");
            tracing::debug!(
                target: "ironrdp_rdpeudp_tokio::driver",
                "UDP driver dropped without finishing, aborting the stream"
            );
        });
        assert!(matches!(said.as_slice(), [Report::Warn(_)]), "{said:?}");
    }

    #[test]
    fn other_events_say_nothing() {
        let said = with_report(|| {
            tracing::debug!(target: "ironrdp_server::server", rtt_ms = 3_u64, "RTT measured");
            tracing::debug!(target: "ironrdp_rdpeudp::connection", "Received final ACK");
            tracing::info!(target: "lamco_rdp_server::server", "EGFX is now sent over the UDP transport");
        });
        assert!(said.is_empty(), "{said:?}");
    }

    #[test]
    fn the_version_is_read_from_the_wire_format() {
        assert_eq!(udp_version("V1 { version: 2 }"), Some("2"));
        assert_eq!(udp_version("V2 { version: 3, extra: 1 }"), Some("3"));
        assert_eq!(udp_version("Unknown"), None);
    }
}
