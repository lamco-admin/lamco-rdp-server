//! Client bindings for KWin's output protocols, generated from the XML in
//! `protocols/` (plasma-wayland-protocols c5ac4db8, MIT-CMU).
//!
//! No published crate carries these KDE-private protocols, so they are
//! generated here the way the wayland-protocols crates generate theirs.

#[expect(
    unreachable_pub,
    reason = "wayland-scanner output declares every protocol item pub"
)]
pub(super) mod device {
    use wayland_client;

    pub mod __interfaces {
        wayland_scanner::generate_interfaces!("src/compositor/protocols/kde-output-device-v2.xml");
    }
    use self::__interfaces::{
        KDE_OUTPUT_DEVICE_MODE_V2_INTERFACE, KDE_OUTPUT_DEVICE_REGISTRY_V2_INTERFACE,
        KDE_OUTPUT_DEVICE_V2_INTERFACE,
    };

    wayland_scanner::generate_client_code!("src/compositor/protocols/kde-output-device-v2.xml");
}

#[expect(
    unreachable_pub,
    reason = "wayland-scanner output declares every protocol item pub"
)]
pub(super) mod management {
    use wayland_client;

    pub use super::device::{kde_output_device_mode_v2, kde_output_device_v2};

    pub mod __interfaces {
        pub use super::super::device::__interfaces::{
            KDE_OUTPUT_DEVICE_MODE_V2_INTERFACE, KDE_OUTPUT_DEVICE_V2_INTERFACE,
            kde_output_device_mode_v2_interface, kde_output_device_v2_interface,
        };
        wayland_scanner::generate_interfaces!(
            "src/compositor/protocols/kde-output-management-v2.xml"
        );
    }
    use self::__interfaces::{
        KDE_MODE_LIST_V2_INTERFACE, KDE_OUTPUT_CONFIGURATION_V2_INTERFACE,
        KDE_OUTPUT_MANAGEMENT_V2_INTERFACE,
    };

    wayland_scanner::generate_client_code!("src/compositor/protocols/kde-output-management-v2.xml");
}
