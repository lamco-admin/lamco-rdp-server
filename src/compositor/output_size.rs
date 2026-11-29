//! The size of the host's primary output, asked once through `wl_output`.
//!
//! A server that starts before its desktop session has no capture to take the desktop's size
//! from, but a client that connects meanwhile negotiates a size all the same (IronRDP sets it
//! before the display handler sees the client's). Every Wayland compositor announces its
//! outputs' modes, so the primary output's current mode is the size the capture will most
//! likely have: The waiting notice is drawn at the size the client will keep.

use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_output, wl_registry},
};

#[derive(Default)]
struct Output {
    position: Option<(i32, i32)>,
    current_mode: Option<(i32, i32)>,
}

#[derive(Default)]
struct QueryState {
    outputs: Vec<Output>,
}

/// The current mode of the output at the origin of the compositor's layout, or of the first one
/// announced. Blocking: two Wayland roundtrips. None without a Wayland connection or outputs.
pub fn primary_output_size() -> Option<(u32, u32)> {
    let conn = Connection::connect_to_env().ok()?;
    let (globals, mut queue) = registry_queue_init::<QueryState>(&conn).ok()?;
    let qh = queue.handle();
    let count = globals.contents().with_list(|list| {
        let mut count = 0usize;
        for global in list.iter().filter(|g| g.interface == "wl_output") {
            globals.registry().bind::<wl_output::WlOutput, _, _>(
                global.name,
                global.version.min(2),
                &qh,
                count,
            );
            count += 1;
        }
        count
    });
    let mut state = QueryState {
        outputs: (0..count).map(|_| Output::default()).collect(),
    };
    queue.roundtrip(&mut state).ok()?;
    queue.roundtrip(&mut state).ok()?;
    let at_origin = state
        .outputs
        .iter()
        .find(|o| o.position == Some((0, 0)) && o.current_mode.is_some());
    let (width, height) = at_origin
        .or_else(|| state.outputs.iter().find(|o| o.current_mode.is_some()))?
        .current_mode?;
    Some((u32::try_from(width).ok()?, u32::try_from(height).ok()?))
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for QueryState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, usize> for QueryState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(*index) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, .. } => output.position = Some((x, y)),
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => {
                output.current_mode = Some((width, height));
            }
            _ => {}
        }
    }
}
