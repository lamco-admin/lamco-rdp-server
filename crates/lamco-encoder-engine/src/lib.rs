//! The encoder engine behind the Lamco remote desktop products.
//!
//! One crate holds every encoder the products use: H.264 in software
//! (OpenH264) and on the GPU (VA-API, NVENC, Vulkan Video) for AVC420 and
//! AVC444, lossless ClearCodec tiles and the mixed-frame router that decides
//! which tiles go lossless, and RemoteFX Progressive. Nothing here knows what
//! RDP is: the engine emits encoded bitstreams with the rectangles they
//! belong to, and the products wrap them into their wire format (ADR-MC-013).
//!
//! The boundary (specification 02 section 4): a [`Frame`] comes in, a GPU
//! buffer first and CPU pixels as the nominal case; an [`EncodedFrame`] of
//! regions and a report goes out; [`Backend`] is what every encoder
//! implements, with import as a duty; [`Engine`] probes the host once into
//! an [`Inventory`] and opens [`Stream`]s. The modules under `h264/`,
//! `hardware/`, `mixed/` and `lossless/` are the encoders as they moved out of
//! the products' tree (step 1), kept under their old names so the products'
//! own paths still resolve while they move onto streams.

#![warn(clippy::all)]
// Test-only lint relaxations, as in the products: a panic is the failure
// signal in a test, a config built by mutating a default shows which field
// the case varies, and sample values like 3.14 are not approximations of PI.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::field_reassign_with_default,
        clippy::approx_constant
    )
)]

pub mod backend;
pub mod config;
/// The engine and its streams; H.264 is the one codec with backends today.
#[cfg(feature = "h264")]
pub mod engine;
pub mod frame;
pub mod h264;
pub mod lossless;
pub mod map;
pub mod mixed;
pub mod output;
pub mod third_party;

/// GPU encoders: VA-API, NVENC, Vulkan Video, behind one trait and a
/// factory. Compiled in with any of the `vaapi`, `nvenc` and `vulkan-video`
/// features.
#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
pub mod hardware;
#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
pub(crate) mod nv12;

pub use backend::{Backend, BackendInfo, Bitstream, EncodeParams, Input, LatencyClass};
#[cfg(feature = "h264")]
pub use engine::{Engine, EngineConfig, EngineError, Inventory, Stream, StreamSpec};
pub use frame::{Buffer, DmabufDesc, DmabufPlane, Frame, Rect};
pub use mixed::stream::{MixedPlan, MixedStream};
pub use output::{Codec, EncodeReport, EncodedFrame, EncodedRegion, Payload};
pub use third_party::OPENH264_ATTRIBUTION;
