//! KWin output observer/controller (`kde_output_device_v2` +
//! `kde_output_management_v2`), the KDE counterpart of the wlroots path in
//! `output_observer`.
//!
//! Reads every output device and its modes and drives a client-requested
//! resolution: to an advertised mode of that size when there is one,
//! otherwise to a custom mode it adds (management version 18 and devices
//! with the custom-modes capability), switching once KWin announces it.
//! Restoring a native mode also puts the device's custom-mode list back to
//! what the user had.
//!
//! # Object graph
//!
//! ```text
//! kde_output_device_registry_v2 (v21+) ─ output ─> kde_output_device_v2
//!   (older KWin: one kde_output_device_v2 global per output)
//! kde_output_device_v2 ─ mode ─> kde_output_device_mode_v2 (size, refresh, flags)
//!                      ─ current_mode, name, geometry, capabilities, done
//! kde_output_management_v2
//!   ├─ create_mode_list ─> kde_mode_list_v2 (set_resolution, set_refresh_rate, add_mode)
//!   └─ create_configuration ─> kde_output_configuration_v2
//!        └─ mode / set_custom_modes ; apply  (applied | failed)
//! ```

use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
    thread,
};

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::wl_registry,
};

use super::{
    kde_output_protocol::{
        device::{
            kde_output_device_mode_v2::{self, KdeOutputDeviceModeV2},
            kde_output_device_registry_v2::{self, KdeOutputDeviceRegistryV2},
            kde_output_device_v2::{self, KdeOutputDeviceV2},
        },
        management::{
            kde_mode_list_v2::{self, KdeModeListV2},
            kde_output_configuration_v2::{self, KdeOutputConfigurationV2},
            kde_output_management_v2::{self, KdeOutputManagementV2},
        },
    },
    output_observer::{OutputHead, OutputMode},
};

/// Management version that introduced `set_custom_modes`.
const CUSTOM_MODES_SINCE: u32 = 18;
/// Mode version that reports the custom flag, needed to keep the user's
/// own custom modes when setting the list.
const MODE_FLAGS_SINCE: u32 = 19;
/// Mode version that has the `release` destructor.
const MODE_RELEASE_SINCE: u32 = 26;
/// `kde_output_device_v2.capability.custom_modes`.
const CAPABILITY_CUSTOM_MODES: u32 = 0x2000;
/// `kde_output_device_mode_v2.flags.custom`.
const MODE_FLAG_CUSTOM: u32 = 0x1;
/// `kde_output_device_mode_v2.flags.reduced_blanking` (reported until
/// version 24, where timings replace it).
const MODE_FLAG_REDUCED_BLANKING: u32 = 0x2;
/// Refresh rate for a custom mode requested without one.
const DEFAULT_REFRESH_MHZ: i32 = 60_000;
/// Management version that introduced `kde_mode_list_v2.add_cvt`.
const ADD_CVT_SINCE: u32 = 22;

#[derive(Clone)]
pub(super) struct KdeOutputs {
    shared: Arc<RwLock<Published>>,
    management: KdeOutputManagementV2,
    conn: Connection,
    qh: QueueHandle<KdeState>,
}

impl KdeOutputs {
    pub(super) fn spawn(conn: Connection) -> Result<Self> {
        let (globals, mut event_queue) = registry_queue_init::<KdeState>(&conn)
            .context("failed to initialize Wayland registry")?;
        let qh = event_queue.handle();

        let management: KdeOutputManagementV2 = globals
            .bind(&qh, 1..=22, ())
            .context("compositor does not expose kde_output_management_v2")?;

        // A registry lists the devices from version 21; older KWin makes
        // each device a global of its own.
        let registry = globals.bind::<KdeOutputDeviceRegistryV2, _, _>(&qh, 21..=26, ());
        if registry.is_err() {
            let devices: Vec<(u32, u32)> = globals.contents().with_list(|list| {
                list.iter()
                    .filter(|g| g.interface == KdeOutputDeviceV2::interface().name)
                    .map(|g| (g.name, g.version))
                    .collect()
            });
            if devices.is_empty() {
                bail!("compositor exposes no kde_output_device_v2");
            }
            for (name, version) in devices {
                globals
                    .registry()
                    .bind::<KdeOutputDeviceV2, _, _>(name, version.min(20), &qh, ());
            }
        }

        let shared = Arc::new(RwLock::new(Published::default()));
        let mut state = KdeState {
            shared: Arc::clone(&shared),
            management: management.clone(),
            mode_owner: HashMap::new(),
        };
        // Settle the initial device and mode burst before the handle is used.
        event_queue
            .roundtrip(&mut state)
            .context("initial kde_output_device roundtrip failed")?;
        event_queue
            .roundtrip(&mut state)
            .context("initial kde_output_device roundtrip failed")?;

        thread::Builder::new()
            .name("kde-output-observer".into())
            .spawn(move || {
                loop {
                    if let Err(e) = event_queue.blocking_dispatch(&mut state) {
                        warn!("[kde_output] dispatch ended: {e}");
                        break;
                    }
                }
            })
            .context("failed to spawn kde-output-observer thread")?;

        Ok(Self {
            shared,
            management,
            conn,
            qh,
        })
    }

    pub(super) fn heads(&self) -> HashMap<String, OutputHead> {
        read(&self.shared)
            .devices
            .values()
            .filter(|d| !d.info.name.is_empty())
            .map(|d| (d.info.name.clone(), d.info.clone()))
            .collect()
    }

    /// Switch `name` to `width`x`height` (`refresh_mhz` 0: whatever rate the
    /// matching mode has, or 60 Hz for a custom one). The outcome is logged
    /// by the observer thread; an error means the request was not sent.
    pub(super) fn request_mode(
        &self,
        name: &str,
        width: i32,
        height: i32,
        refresh_mhz: i32,
    ) -> Result<()> {
        let target = Target {
            width,
            height,
            refresh_mhz,
        };
        let mut guard = self
            .shared
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let device = guard
            .devices
            .values_mut()
            .find(|d| d.info.name == name)
            .with_context(|| format!("no KDE output device named {name}"))?;

        if let Some(mode) = device.find_mode(&target) {
            let restoring = !device.is_custom(&mode);
            switch_mode(&self.management, &self.qh, device, &mode);
            if restoring {
                device.restore_custom_after_switch = device.original_custom.is_some();
            }
            drop(guard);
            info!("[kde_output] requested {name} -> {width}x{height} (advertised mode)");
            return self.flush();
        }

        if self.management.version() < CUSTOM_MODES_SINCE || !device.custom_modes_capable {
            bail!(
                "{name} has no {width}x{height} mode and KWin cannot add one \
                 (management v{}, custom modes {})",
                self.management.version(),
                if device.custom_modes_capable {
                    "supported"
                } else {
                    "not supported by the device"
                }
            );
        }

        let refresh_mhz = if refresh_mhz > 0 {
            refresh_mhz
        } else {
            DEFAULT_REFRESH_MHZ
        };
        if device.original_custom.is_none() {
            device.original_custom = Some(device.custom_modes());
        }
        let mut list = device.original_custom.clone().unwrap_or_default();
        list.push(CustomMode {
            mode: OutputMode {
                width,
                height,
                refresh_mhz,
                preferred: false,
            },
            reduced_blanking: false,
            cvt: None,
        });
        set_custom_modes(&self.management, &self.qh, device, &list);
        device.pending = Some(target);
        drop(guard);
        info!("[kde_output] adding custom mode {width}x{height}@{refresh_mhz}mHz to {name}");
        self.flush()
    }

    fn flush(&self) -> Result<()> {
        self.conn
            .flush()
            .context("failed to flush output configuration to KWin")
    }
}

#[derive(Clone, Copy, Debug)]
struct Target {
    width: i32,
    height: i32,
    refresh_mhz: i32,
}

struct ModeEntry {
    proxy: KdeOutputDeviceModeV2,
    mode: OutputMode,
    custom: bool,
    reduced_blanking: bool,
    cvt: Option<Cvt>,
}

/// A mode's exact timings as KWin reports them (`kde_output_device_mode_v2.cvt`).
#[derive(Clone, Copy, Debug)]
struct Cvt {
    dot_clock: u32,
    hdisplay: u32,
    hsync_start: u32,
    hsync_end: u32,
    htotal: u32,
    hskew: u32,
    vdisplay: u32,
    vsync_start: u32,
    vsync_end: u32,
    vtotal: u32,
    vscan: u32,
    flags: u32,
}

/// An entry of a device's custom-mode list. The user's own modes are put
/// back with their exact timings when KWin reported them (mode version 24,
/// management 22). Otherwise they are regenerated from the refresh rate
/// rounded to whole hertz: KWin derives a mode's timings from the rate asked
/// for and reports the slightly lower rate they give (60 Hz becomes 59.85),
/// and deriving again from that reported rate lowers it further.
#[derive(Clone, Debug)]
struct CustomMode {
    mode: OutputMode,
    reduced_blanking: bool,
    cvt: Option<Cvt>,
}

struct DeviceEntry {
    proxy: KdeOutputDeviceV2,
    info: OutputHead,
    modes: HashMap<u32, ModeEntry>,
    current: Option<u32>,
    custom_modes_capable: bool,
    /// A size waiting for the custom mode just added to be announced.
    pending: Option<Target>,
    /// The custom modes the user had before this server added one; put back
    /// when a native mode is restored.
    original_custom: Option<Vec<CustomMode>>,
    restore_custom_after_switch: bool,
}

impl DeviceEntry {
    fn new(proxy: KdeOutputDeviceV2) -> Self {
        Self {
            proxy,
            info: OutputHead::default(),
            modes: HashMap::new(),
            current: None,
            custom_modes_capable: false,
            pending: None,
            original_custom: None,
            restore_custom_after_switch: false,
        }
    }

    /// The mode of the target size whose refresh is closest to the one asked
    /// for, or to the current one when none was.
    fn find_mode(&self, target: &Target) -> Option<KdeOutputDeviceModeV2> {
        let wanted = if target.refresh_mhz > 0 {
            target.refresh_mhz
        } else {
            self.info
                .current_mode
                .as_ref()
                .map_or(DEFAULT_REFRESH_MHZ, |m| m.refresh_mhz)
        };
        self.modes
            .values()
            .filter(|m| m.mode.width == target.width && m.mode.height == target.height)
            .min_by_key(|m| (m.mode.refresh_mhz - wanted).abs())
            .map(|m| m.proxy.clone())
    }

    fn is_custom(&self, mode: &KdeOutputDeviceModeV2) -> bool {
        self.modes
            .get(&mode.id().protocol_id())
            .is_some_and(|m| m.custom)
    }

    fn custom_modes(&self) -> Vec<CustomMode> {
        self.modes
            .values()
            .filter(|m| m.custom)
            .map(|m| CustomMode {
                mode: m.mode.clone(),
                reduced_blanking: m.reduced_blanking,
                cvt: m.cvt,
            })
            .collect()
    }

    fn publish(&mut self) {
        self.info.modes = self.modes.values().map(|m| m.mode.clone()).collect();
        self.info.current_mode = self
            .current
            .and_then(|id| self.modes.get(&id))
            .map(|m| m.mode.clone());
    }
}

fn switch_mode(
    management: &KdeOutputManagementV2,
    qh: &QueueHandle<KdeState>,
    device: &DeviceEntry,
    mode: &KdeOutputDeviceModeV2,
) {
    let config = management.create_configuration(qh, Purpose::SwitchMode);
    config.mode(&device.proxy, mode);
    config.apply();
}

fn set_custom_modes(
    management: &KdeOutputManagementV2,
    qh: &QueueHandle<KdeState>,
    device: &DeviceEntry,
    modes: &[CustomMode],
) {
    let list = management.create_mode_list(qh, ());
    for custom in modes {
        if let Some(cvt) = custom.cvt
            && management.version() >= ADD_CVT_SINCE
        {
            list.add_cvt(
                cvt.dot_clock,
                cvt.hdisplay,
                cvt.hsync_start,
                cvt.hsync_end,
                cvt.htotal,
                cvt.hskew,
                cvt.vdisplay,
                cvt.vsync_start,
                cvt.vsync_end,
                cvt.vtotal,
                cvt.vscan,
                cvt.flags,
            );
            continue;
        }
        let mode = &custom.mode;
        list.set_resolution(mode.width.unsigned_abs(), mode.height.unsigned_abs());
        list.set_refresh_rate((mode.refresh_mhz.unsigned_abs() + 500) / 1000 * 1000);
        list.set_reduced_blanking(u32::from(custom.reduced_blanking));
        list.add_mode();
    }
    let config = management.create_configuration(qh, Purpose::SetCustomModes);
    config.set_custom_modes(&device.proxy, &list);
    config.apply();
    list.destroy();
}

fn read(shared: &RwLock<Published>) -> std::sync::RwLockReadGuard<'_, Published> {
    shared
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Default)]
struct Published {
    /// device proxy id -> device
    devices: HashMap<u32, DeviceEntry>,
}

pub(super) struct KdeState {
    shared: Arc<RwLock<Published>>,
    management: KdeOutputManagementV2,
    /// mode proxy id -> owning device proxy id
    mode_owner: HashMap<u32, u32>,
}

impl KdeState {
    /// After a device's state settles: switch to a custom mode that was just
    /// announced, or put the custom-mode list back after a restore.
    fn follow_up(&self, qh: &QueueHandle<Self>, device: &mut DeviceEntry) {
        if let Some(target) = device.pending
            && let Some(mode) = device.find_mode(&target)
        {
            device.pending = None;
            switch_mode(&self.management, qh, device, &mode);
            info!(
                "[kde_output] {} custom mode {}x{} is available, switching to it",
                device.info.name, target.width, target.height
            );
            return;
        }
        let on_native = device
            .current
            .is_some_and(|id| device.modes.get(&id).is_some_and(|m| !m.custom));
        if device.restore_custom_after_switch && on_native {
            device.restore_custom_after_switch = false;
            if let Some(original) = device.original_custom.take() {
                set_custom_modes(&self.management, qh, device, &original);
                debug!(
                    "[kde_output] {} custom modes put back to the user's {}",
                    device.info.name,
                    original.len()
                );
            }
        }
    }
}

// ---- Dispatch impls -------------------------------------------------------

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for KdeState {
    fn event(
        _state: &mut Self,
        _registry: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // Devices come from kde_output_device_registry_v2, or were bound at
        // start on older KWin; outputs hotplugged there are not tracked.
    }
}

impl Dispatch<KdeOutputManagementV2, ()> for KdeState {
    fn event(
        _state: &mut Self,
        _proxy: &KdeOutputManagementV2,
        _event: kde_output_management_v2::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // kde_output_management_v2 has no events.
    }
}

impl Dispatch<KdeModeListV2, ()> for KdeState {
    fn event(
        _state: &mut Self,
        _proxy: &KdeModeListV2,
        _event: kde_mode_list_v2::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // kde_mode_list_v2 has no events.
    }
}

/// What a configuration was for, to word its outcome.
#[derive(Debug, Clone, Copy)]
enum Purpose {
    SwitchMode,
    SetCustomModes,
}

impl Dispatch<KdeOutputConfigurationV2, Purpose> for KdeState {
    fn event(
        _state: &mut Self,
        proxy: &KdeOutputConfigurationV2,
        event: kde_output_configuration_v2::Event,
        purpose: &Purpose,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            kde_output_configuration_v2::Event::Applied => {
                info!("[kde_output] {purpose:?} applied");
                proxy.destroy();
            }
            kde_output_configuration_v2::Event::Failed => {
                warn!("[kde_output] {purpose:?} rejected by KWin");
                proxy.destroy();
            }
            kde_output_configuration_v2::Event::FailureReason { reason } => {
                warn!("[kde_output] {purpose:?} failed: {reason}");
            }
        }
    }
}

impl Dispatch<KdeOutputDeviceRegistryV2, ()> for KdeState {
    fn event(
        state: &mut Self,
        _proxy: &KdeOutputDeviceRegistryV2,
        event: kde_output_device_registry_v2::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let kde_output_device_registry_v2::Event::Output { output } = event {
            state
                .shared
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .devices
                .insert(output.id().protocol_id(), DeviceEntry::new(output));
        }
    }

    event_created_child!(KdeState, KdeOutputDeviceRegistryV2, [
        kde_output_device_registry_v2::EVT_OUTPUT_OPCODE => (KdeOutputDeviceV2, ()),
    ]);
}

impl Dispatch<KdeOutputDeviceV2, ()> for KdeState {
    fn event(
        state: &mut Self,
        proxy: &KdeOutputDeviceV2,
        event: kde_output_device_v2::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let device_id = proxy.id().protocol_id();
        let mut guard = state
            .shared
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A device bound as a global on older KWin arrives without a
        // registry event.
        let device = guard
            .devices
            .entry(device_id)
            .or_insert_with(|| DeviceEntry::new(proxy.clone()));
        match event {
            kde_output_device_v2::Event::Name { name } => device.info.name = name,
            kde_output_device_v2::Event::Geometry { x, y, .. } => device.info.position = (x, y),
            kde_output_device_v2::Event::Enabled { enabled } => {
                device.info.enabled = enabled != 0;
            }
            kde_output_device_v2::Event::Capabilities { flags } => {
                let flags = match flags {
                    WEnum::Value(flags) => flags.bits(),
                    WEnum::Unknown(bits) => bits,
                };
                device.custom_modes_capable = flags & CAPABILITY_CUSTOM_MODES != 0;
            }
            kde_output_device_v2::Event::Mode { mode } => {
                let mode_id = mode.id().protocol_id();
                state.mode_owner.insert(mode_id, device_id);
                device.modes.insert(
                    mode_id,
                    ModeEntry {
                        proxy: mode,
                        mode: OutputMode::default(),
                        custom: false,
                        reduced_blanking: false,
                        cvt: None,
                    },
                );
            }
            kde_output_device_v2::Event::CurrentMode { mode } => {
                device.current = Some(mode.id().protocol_id());
            }
            kde_output_device_v2::Event::Done => {
                if let Some(mut device) = guard.devices.remove(&device_id) {
                    device.publish();
                    state.follow_up(qh, &mut device);
                    guard.devices.insert(device_id, device);
                }
            }
            kde_output_device_v2::Event::Removed => {
                guard.devices.remove(&device_id);
            }
            _ => {}
        }
    }

    event_created_child!(KdeState, KdeOutputDeviceV2, [
        kde_output_device_v2::EVT_MODE_OPCODE => (KdeOutputDeviceModeV2, ()),
    ]);
}

impl Dispatch<KdeOutputDeviceModeV2, ()> for KdeState {
    fn event(
        state: &mut Self,
        proxy: &KdeOutputDeviceModeV2,
        event: kde_output_device_mode_v2::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let mode_id = proxy.id().protocol_id();
        let Some(&device_id) = state.mode_owner.get(&mode_id) else {
            return;
        };
        let mut guard = state
            .shared
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(device) = guard.devices.get_mut(&device_id) else {
            return;
        };
        if let kde_output_device_mode_v2::Event::Removed = event {
            device.modes.remove(&mode_id);
            state.mode_owner.remove(&mode_id);
            if proxy.version() >= MODE_RELEASE_SINCE {
                proxy.release();
            }
            return;
        }
        let Some(entry) = device.modes.get_mut(&mode_id) else {
            return;
        };
        match event {
            kde_output_device_mode_v2::Event::Size { width, height } => {
                entry.mode.width = width;
                entry.mode.height = height;
            }
            kde_output_device_mode_v2::Event::Refresh { refresh } => {
                entry.mode.refresh_mhz = refresh;
            }
            kde_output_device_mode_v2::Event::Preferred => entry.mode.preferred = true,
            kde_output_device_mode_v2::Event::Flags { flags }
                if proxy.version() >= MODE_FLAGS_SINCE =>
            {
                let flags = match flags {
                    WEnum::Value(flags) => u32::from(flags),
                    WEnum::Unknown(bits) => bits,
                };
                entry.custom = flags & MODE_FLAG_CUSTOM != 0;
                entry.reduced_blanking = flags & MODE_FLAG_REDUCED_BLANKING != 0;
            }
            kde_output_device_mode_v2::Event::Cvt {
                dot_clock,
                hdisplay,
                hsync_start,
                hsync_end,
                htotal,
                hskew,
                vdisplay,
                vsync_start,
                vsync_end,
                vtotal,
                vscan,
                flags,
            } => {
                entry.cvt = Some(Cvt {
                    dot_clock,
                    hdisplay,
                    hsync_start,
                    hsync_end,
                    htotal,
                    hskew,
                    vdisplay,
                    vsync_start,
                    vsync_end,
                    vtotal,
                    vscan,
                    flags,
                });
            }
            _ => {}
        }
    }
}
