//! Whether an output is powered on, asked once through wlr-output-power-management.
//!
//! wlroots fails every screencopy frame of a powered-off output, and a capture
//! that's broken fails the same way, so a run of failed frames alone can't say
//! which (bug 55). This asks the compositor. The protocol gives one client at a
//! time control of an output's power object (its `failed` event: "Another
//! client already has exclusive power management mode control"), so the object
//! is held for one roundtrip and destroyed, never kept: holding it would stop a
//! tool such as wlopm from switching the display. GNOME and KWin don't offer the
//! protocol; their capture runs through PipeWire, which doesn't get here.

use std::collections::HashMap;

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_output, wl_registry},
};
use wayland_protocols_wlr::output_power_management::v1::client::{
    zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1,
    zwlr_output_power_v1::{self, ZwlrOutputPowerV1},
};

/// An output's power mode as the compositor reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputPower {
    On,
    Off,
    /// The compositor couldn't say, and why.
    Unknown(String),
}

#[derive(Default)]
struct QueryState {
    /// wl_output global name -> output name (wl_output version 4 `name`).
    names: HashMap<u32, String>,
    /// `Some(true)` on, `Some(false)` off; `None` until the power object answers.
    powered: Option<bool>,
    failed: bool,
}

/// Ask the compositor once whether the output named `output_name` (a connector
/// name such as `Virtual-1`) is powered on. Blocking: a few Wayland roundtrips.
pub fn query_output_power(output_name: &str) -> OutputPower {
    let conn = match Connection::connect_to_env() {
        Ok(conn) => conn,
        Err(e) => return OutputPower::Unknown(format!("no Wayland connection: {e}")),
    };
    let (globals, mut queue) = match registry_queue_init::<QueryState>(&conn) {
        Ok(pair) => pair,
        Err(e) => return OutputPower::Unknown(format!("Wayland registry: {e}")),
    };
    let qh = queue.handle();
    let Ok(manager) = globals.bind::<ZwlrOutputPowerManagerV1, _, _>(&qh, 1..=1, ()) else {
        return OutputPower::Unknown("the compositor has no wlr-output-power-management".into());
    };
    // Output names arrive in wl_output version 4's `name` event, so each output
    // is bound at version 4 with its global name as user data.
    let outputs: Vec<wl_output::WlOutput> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == "wl_output" && g.version >= 4)
            .map(|g| {
                globals
                    .registry()
                    .bind::<wl_output::WlOutput, _, _>(g.name, 4, &qh, g.name)
            })
            .collect()
    });
    let mut state = QueryState::default();
    let result = (|| {
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("Wayland roundtrip: {e}"))?;
        let output = outputs
            .iter()
            .find(|o| {
                o.data::<u32>()
                    .and_then(|global| state.names.get(global))
                    .is_some_and(|name| name == output_name)
            })
            .ok_or_else(|| format!("no output named {output_name}"))?;
        let power = manager.get_output_power(output, &qh, ());
        let answered = queue.roundtrip(&mut state);
        // Released at once, so another client can take power control.
        power.destroy();
        answered.map_err(|e| format!("Wayland roundtrip: {e}"))?;
        if state.failed {
            return Err(
                "the compositor refused the output's power object (another client \
                        may hold it)"
                    .into(),
            );
        }
        state
            .powered
            .ok_or_else(|| "the compositor sent no power mode".to_string())
    })();
    manager.destroy();
    for output in &outputs {
        output.release();
    }
    let _ = conn.flush();
    match result {
        Ok(true) => OutputPower::On,
        Ok(false) => OutputPower::Off,
        Err(reason) => OutputPower::Unknown(reason),
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for QueryState {
    fn event(
        _state: &mut Self,
        _registry: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, u32> for QueryState {
    fn event(
        state: &mut Self,
        _output: &wl_output::WlOutput,
        event: wl_output::Event,
        global: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            state.names.insert(*global, name);
        }
    }
}

impl Dispatch<ZwlrOutputPowerManagerV1, ()> for QueryState {
    fn event(
        _state: &mut Self,
        _manager: &ZwlrOutputPowerManagerV1,
        _event: <ZwlrOutputPowerManagerV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrOutputPowerV1, ()> for QueryState {
    fn event(
        state: &mut Self,
        _power: &ZwlrOutputPowerV1,
        event: zwlr_output_power_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_power_v1::Event::Mode {
                mode: WEnum::Value(mode),
            } => state.powered = Some(mode == zwlr_output_power_v1::Mode::On),
            zwlr_output_power_v1::Event::Failed => state.failed = true,
            _ => {}
        }
    }
}
