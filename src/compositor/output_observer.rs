//! Wayland output-management observer/controller.
//!
//! A server-lifetime Wayland client that reads every output and its modes and
//! can drive a resolution change for a client resize. Two backends:
//! wlroots-family compositors (Sway, Hyprland, River, COSMIC) through
//! `zwlr_output_management_v1`, below, and KWin through
//! `kde_output_management_v2` (see `kde_output`). GNOME has no Wayland output
//! management; Mutter's is `org.gnome.Mutter.DisplayConfig` on D-Bus, not
//! used here.
//!
//! # wlroots object graph
//!
//! ```text
//! zwlr_output_manager_v1
//!   ├─ head  ─> zwlr_output_head_v1  (name, geometry, current_mode, ...)
//!   │            └─ mode ─> zwlr_output_mode_v1  (size, refresh, preferred)
//!   ├─ done(serial)                  // a serial required to apply a config
//!   └─ create_configuration(serial) ─> zwlr_output_configuration_v1
//!        └─ enable_head(head) ─> zwlr_output_configuration_head_v1
//!             └─ set_mode / set_custom_mode ; then apply  (succeeded|failed|cancelled)
//! ```

use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
    thread,
};

use anyhow::{Context, Result};
use tracing::{debug, info, warn};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::wl_registry,
};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1::{self, ZwlrOutputConfigurationHeadV1},
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};

use super::kde_output::KdeOutputs;

/// One mode advertised by a head.
#[derive(Debug, Clone, Default)]
pub struct OutputMode {
    pub width: i32,
    pub height: i32,
    /// Vertical refresh in mHz (e.g. 59_997 for 59.997 Hz).
    pub refresh_mhz: i32,
    pub preferred: bool,
}

/// A head (physical output) and its current state.
#[derive(Debug, Clone, Default)]
pub struct OutputHead {
    pub name: String,
    pub description: String,
    pub make: String,
    pub model: String,
    pub enabled: bool,
    pub position: (i32, i32),
    /// The mode currently in use, if any.
    pub current_mode: Option<OutputMode>,
    pub modes: Vec<OutputMode>,
}

/// Handle to the output observer/controller.
#[derive(Clone)]
pub struct OutputObserver(Backend);

#[derive(Clone)]
enum Backend {
    Wlr(WlrOutputs),
    Kde(KdeOutputs),
}

impl OutputObserver {
    /// Connect, bind whichever output management the compositor has, and
    /// spawn a thread that keeps output and mode state current. Returns
    /// `None` (after logging) when there is no Wayland display or neither
    /// protocol is exposed.
    pub fn spawn() -> Option<Self> {
        let connect = || match Connection::connect_to_env() {
            Ok(conn) => Some(conn),
            Err(e) => {
                debug!("[output_observer] no Wayland connection: {e}");
                None
            }
        };
        let wlr_error = match spawn_loop(connect()?) {
            Ok(observer) => {
                info!("[output_observer] zwlr_output_management_v1 observer running");
                return Some(Self(Backend::Wlr(observer)));
            }
            Err(e) => e,
        };
        match KdeOutputs::spawn(connect()?) {
            Ok(observer) => {
                info!("[output_observer] kde_output_management_v2 observer running");
                Some(Self(Backend::Kde(observer)))
            }
            Err(kde_error) => {
                debug!(
                    "[output_observer] not starting: wlroots: {wlr_error:#}; KWin: {kde_error:#}"
                );
                None
            }
        }
    }

    /// Which compositor's output management is in use, for log lines.
    pub fn backend_name(&self) -> &'static str {
        match self.0 {
            Backend::Wlr(_) => "wlroots",
            Backend::Kde(_) => "KWin",
        }
    }

    /// Current outputs keyed by name.
    pub fn heads(&self) -> HashMap<String, OutputHead> {
        match &self.0 {
            Backend::Wlr(outputs) => outputs.heads(),
            Backend::Kde(outputs) => outputs.heads(),
        }
    }

    /// How many output configurations the compositor has rejected. A caller waiting for a mode
    /// it requested reads this before and after, to stop waiting when the request is refused.
    /// Always 0 on KWin, whose backend doesn't count them.
    pub fn rejected_configurations(&self) -> u64 {
        match &self.0 {
            Backend::Wlr(outputs) => {
                outputs
                    .shared
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .rejected
            }
            Backend::Kde(_) => 0,
        }
    }

    /// Request that output `head_name` switch to `width`x`height` at
    /// `refresh_mhz` (mHz; 0 lets the compositor choose). Fire-and-forget:
    /// the outcome is logged by the observer thread. Returns an error only
    /// when the request could not be sent.
    pub fn request_custom_mode(
        &self,
        head_name: &str,
        width: i32,
        height: i32,
        refresh_mhz: i32,
    ) -> Result<()> {
        match &self.0 {
            Backend::Wlr(outputs) => {
                outputs.request_custom_mode(head_name, width, height, refresh_mhz)
            }
            Backend::Kde(outputs) => outputs.request_mode(head_name, width, height, refresh_mhz),
        }
    }
}

/// The wlroots backend: `zwlr_output_management_v1`.
#[derive(Clone)]
struct WlrOutputs {
    shared: Arc<RwLock<Published>>,
    manager: ZwlrOutputManagerV1,
    conn: Connection,
    qh: QueueHandle<OutputState>,
}

impl WlrOutputs {
    fn heads(&self) -> HashMap<String, OutputHead> {
        self.shared
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .heads
            .values()
            .map(|h| (h.info.name.clone(), h.info.clone()))
            .collect()
    }

    /// Request that `head_name` switch to `width`x`height` at `refresh_mhz`
    /// (mHz; 0 means any rate). An advertised mode of that size is used when
    /// the head has one; otherwise a custom mode is requested. Fire-and-forget:
    /// the outcome (succeeded/failed/cancelled) is logged by the observer
    /// thread. Returns an error only if the head or the apply serial is not
    /// yet known.
    fn request_custom_mode(
        &self,
        head_name: &str,
        width: i32,
        height: i32,
        refresh_mhz: i32,
    ) -> Result<()> {
        let guard = self
            .shared
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let serial = guard
            .serial
            .context("no output-manager serial yet (compositor state not settled)")?;
        let entry = guard
            .heads
            .values()
            .find(|h| h.info.name == head_name)
            .with_context(|| format!("no output head named {head_name}"))?;
        let head = entry.proxy.clone();
        let current_refresh = entry.info.current_mode.as_ref().map(|m| m.refresh_mhz);
        let wanted_refresh = (0 < refresh_mhz).then_some(refresh_mhz).or(current_refresh);
        let advertised = pick_mode(
            entry.mode_by_id.iter().map(|(&id, mode)| (id, mode)),
            width,
            height,
            wanted_refresh,
        )
        .and_then(|id| {
            Some((
                entry.mode_proxies.get(&id)?.clone(),
                entry.mode_by_id.get(&id)?.clone(),
            ))
        });
        drop(guard);

        // A custom mode always carries a rate. The protocol lets 0 mean "any", but cosmic-comp
        // (0.1~1792508925) panics on it in its KMS backend and takes the session down, while the same
        // size with a rate applies.
        let custom_refresh = wanted_refresh
            .filter(|&r| 0 < r)
            .unwrap_or(FALLBACK_REFRESH_MHZ);
        // Once a configuration is applied the observer records its mode as the head's current one
        // itself. Hyprland announces no mode object for a custom mode, so no current-mode event
        // follows. Sway reports a custom mode applied that it didn't take, and then sends no event
        // for the restore either, since nothing changed; recording every applied request's mode
        // corrects that with the restore.
        let requested = (
            head.id().protocol_id(),
            advertised.as_ref().map_or_else(
                || OutputMode {
                    width,
                    height,
                    refresh_mhz: custom_refresh,
                    preferred: false,
                },
                |(_, mode)| mode.clone(),
            ),
        );
        let config = self
            .manager
            .create_configuration(serial, &self.qh, requested);
        let cfg_head = config.enable_head(&head, &self.qh, ());
        let (requested_refresh, kind) = match &advertised {
            Some((proxy, mode)) => {
                cfg_head.set_mode(proxy);
                (mode.refresh_mhz, "advertised")
            }
            None => {
                cfg_head.set_custom_mode(width, height, custom_refresh);
                (custom_refresh, "custom")
            }
        };
        config.apply();
        self.conn
            .flush()
            .context("failed to flush output configuration to compositor")?;
        info!(
            "[output_observer] requested {head_name} -> {width}x{height}@{requested_refresh}mHz ({kind} mode)"
        );
        Ok(())
    }
}

/// The rate of a custom mode when neither the request nor the head's current
/// mode gives one.
const FALLBACK_REFRESH_MHZ: i32 = 60_000;

/// The advertised mode of exactly `width`x`height` whose rate is nearest
/// `refresh_mhz` (ties and an unknown rate go to the higher rate), or `None`
/// when the head advertises no mode of that size.
fn pick_mode<'a>(
    modes: impl Iterator<Item = (u32, &'a OutputMode)>,
    width: i32,
    height: i32,
    refresh_mhz: Option<i32>,
) -> Option<u32> {
    modes
        .filter(|(_, mode)| mode.width == width && mode.height == height)
        .min_by_key(|(_, mode)| {
            let distance =
                refresh_mhz.map_or(0, |wanted| (mode.refresh_mhz - wanted).unsigned_abs());
            (distance, std::cmp::Reverse(mode.refresh_mhz))
        })
        .map(|(id, _)| id)
}

/// Head plus its live proxy (needed to build a configuration).
struct HeadEntry {
    proxy: ZwlrOutputHeadV1,
    info: OutputHead,
    /// mode proxy id -> mode, so `current_mode` (which references a mode object)
    /// can be resolved.
    mode_by_id: HashMap<u32, OutputMode>,
    /// mode proxy id -> proxy, to hand an advertised mode back in `set_mode`.
    mode_proxies: HashMap<u32, ZwlrOutputModeV1>,
}

/// Published, proxy-bearing state shared with the handle.
#[derive(Default)]
struct Published {
    serial: Option<u32>,
    /// head proxy id -> entry
    heads: HashMap<u32, HeadEntry>,
    /// Configurations the compositor rejected so far, so a caller waiting for a mode can stop
    /// when its request is refused.
    rejected: u64,
}

/// Dispatch state owned by the observer thread.
struct OutputState {
    shared: Arc<RwLock<Published>>,
    /// mode proxy id -> owning head proxy id
    mode_owner: HashMap<u32, u32>,
}

fn spawn_loop(conn: Connection) -> Result<WlrOutputs> {
    let (globals, mut event_queue) = registry_queue_init::<OutputState>(&conn)
        .context("failed to initialize Wayland registry")?;
    let qh = event_queue.handle();

    let manager: ZwlrOutputManagerV1 = globals
        .bind(&qh, 1..=4, ())
        .context("compositor does not expose zwlr_output_manager_v1")?;

    let shared = Arc::new(RwLock::new(Published::default()));
    let mut state = OutputState {
        shared: Arc::clone(&shared),
        mode_owner: HashMap::new(),
    };

    thread::Builder::new()
        .name("output-observer".into())
        .spawn(move || {
            loop {
                if let Err(e) = event_queue.blocking_dispatch(&mut state) {
                    warn!("[output_observer] dispatch ended: {e}");
                    break;
                }
            }
        })
        .context("failed to spawn output-observer thread")?;

    Ok(WlrOutputs {
        shared,
        manager,
        conn,
        qh,
    })
}

// ---- Dispatch impls -------------------------------------------------------

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for OutputState {
    fn event(
        _state: &mut Self,
        _registry: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // The manager itself was bound at init; registry churn is not tracked here.
    }
}

impl Dispatch<ZwlrOutputManagerV1, ()> for OutputState {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_manager_v1::Event::Head { head } => {
                state
                    .shared
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .heads
                    .insert(
                        head.id().protocol_id(),
                        HeadEntry {
                            proxy: head,
                            info: OutputHead::default(),
                            mode_by_id: HashMap::new(),
                            mode_proxies: HashMap::new(),
                        },
                    );
            }
            zwlr_output_manager_v1::Event::Done { serial } => {
                state
                    .shared
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .serial = Some(serial);
                debug!("[output_observer] state settled (serial {serial})");
            }
            _ => {}
        }
    }

    event_created_child!(OutputState, ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputHeadV1, ()> for OutputState {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let head_id = proxy.id().protocol_id();
        let mut guard = state
            .shared
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = guard.heads.get_mut(&head_id) else {
            return;
        };
        match event {
            zwlr_output_head_v1::Event::Name { name } => entry.info.name = name,
            zwlr_output_head_v1::Event::Description { description } => {
                entry.info.description = description;
            }
            zwlr_output_head_v1::Event::Make { make } => entry.info.make = make,
            zwlr_output_head_v1::Event::Model { model } => entry.info.model = model,
            zwlr_output_head_v1::Event::Enabled { enabled } => entry.info.enabled = enabled != 0,
            zwlr_output_head_v1::Event::Position { x, y } => entry.info.position = (x, y),
            zwlr_output_head_v1::Event::Mode { mode } => {
                state.mode_owner.insert(mode.id().protocol_id(), head_id);
                entry
                    .mode_by_id
                    .insert(mode.id().protocol_id(), OutputMode::default());
                entry.mode_proxies.insert(mode.id().protocol_id(), mode);
            }
            zwlr_output_head_v1::Event::CurrentMode { mode } => {
                if let Some(m) = entry.mode_by_id.get(&mode.id().protocol_id()) {
                    entry.info.current_mode = Some(m.clone());
                }
            }
            zwlr_output_head_v1::Event::Finished => {
                guard.heads.remove(&head_id);
            }
            _ => {}
        }
    }

    event_created_child!(OutputState, ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputModeV1, ()> for OutputState {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputModeV1,
        event: zwlr_output_mode_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let mode_id = proxy.id().protocol_id();
        let Some(&head_id) = state.mode_owner.get(&mode_id) else {
            return;
        };
        let mut guard = state
            .shared
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = guard.heads.get_mut(&head_id) else {
            return;
        };
        let Some(mode) = entry.mode_by_id.get_mut(&mode_id) else {
            return;
        };
        match event {
            zwlr_output_mode_v1::Event::Size { width, height } => {
                mode.width = width;
                mode.height = height;
            }
            zwlr_output_mode_v1::Event::Refresh { refresh } => mode.refresh_mhz = refresh,
            zwlr_output_mode_v1::Event::Preferred => mode.preferred = true,
            zwlr_output_mode_v1::Event::Finished => {
                // The compositor dropped this mode; it must not be offered in set_mode again.
                entry.mode_by_id.remove(&mode_id);
                entry.mode_proxies.remove(&mode_id);
                state.mode_owner.remove(&mode_id);
            }
            _ => {}
        }
        // Republish this head's mode list from the map.
        let modes: Vec<OutputMode> = entry.mode_by_id.values().cloned().collect();
        entry.info.modes = modes;
    }
}

/// The head and mode a configuration asked for.
type ModeRequest = (u32, OutputMode);

impl Dispatch<ZwlrOutputConfigurationV1, ModeRequest> for OutputState {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        (head_id, mode): &ModeRequest,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_configuration_v1::Event::Succeeded => {
                info!("[output_observer] configuration applied");
                let mut guard = state
                    .shared
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = guard.heads.get_mut(head_id) {
                    entry.info.current_mode = Some(mode.clone());
                }
            }
            zwlr_output_configuration_v1::Event::Failed => {
                warn!("[output_observer] configuration rejected by compositor");
                state
                    .shared
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .rejected += 1;
            }
            zwlr_output_configuration_v1::Event::Cancelled => {
                debug!("[output_observer] configuration cancelled (stale serial); will retry");
            }
            _ => return,
        }
        // Each of the three results is final for the configuration, which the client then destroys.
        proxy.destroy();
    }
}

impl Dispatch<ZwlrOutputConfigurationHeadV1, ()> for OutputState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwlrOutputConfigurationHeadV1,
        _event: zwlr_output_configuration_head_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // No events defined on configuration heads.
    }
}

#[cfg(test)]
mod tests {
    use super::{OutputMode, pick_mode};

    fn mode(width: i32, height: i32, refresh_mhz: i32) -> OutputMode {
        OutputMode {
            width,
            height,
            refresh_mhz,
            preferred: false,
        }
    }

    fn cosmic_virtio_modes() -> Vec<(u32, OutputMode)> {
        vec![
            (1, mode(1280, 800, 74_994)),
            (2, mode(1920, 1080, 60_000)),
            (3, mode(1920, 1080, 50_000)),
            (4, mode(1920, 1200, 59_885)),
        ]
    }

    #[test]
    fn an_advertised_size_is_chosen_at_the_rate_nearest_the_current_one() {
        let modes = cosmic_virtio_modes();
        let picked = pick_mode(
            modes.iter().map(|(id, m)| (*id, m)),
            1920,
            1080,
            Some(74_994),
        );
        assert_eq!(picked, Some(2));
        let picked = pick_mode(
            modes.iter().map(|(id, m)| (*id, m)),
            1920,
            1080,
            Some(50_000),
        );
        assert_eq!(picked, Some(3));
    }

    #[test]
    fn without_a_rate_the_highest_rate_of_that_size_is_chosen() {
        let modes = cosmic_virtio_modes();
        let picked = pick_mode(modes.iter().map(|(id, m)| (*id, m)), 1920, 1080, None);
        assert_eq!(picked, Some(2));
    }

    #[test]
    fn a_size_the_head_doesnt_advertise_falls_back_to_a_custom_mode() {
        let modes = cosmic_virtio_modes();
        let picked = pick_mode(
            modes.iter().map(|(id, m)| (*id, m)),
            1500,
            900,
            Some(60_000),
        );
        assert_eq!(picked, None);
    }
}
