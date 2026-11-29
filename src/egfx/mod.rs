//! EGFX (RDP Graphics Pipeline Extension) Integration
//!
//! This module integrates H.264 video streaming via the EGFX channel, using:
//! - `ironrdp-egfx` for protocol handling and frame transmission
//! - OpenH264 for actual video encoding
//! - PipeWire for screen capture
//!
//! # Architecture
//!
//! ```text
//! Capture (PipeWire / QEMU D-Bus) → RawFrame → EgfxVideoHandler → Avc420/444Encoder → H.264 NAL data
//!                              │                                       │
//!                              └───────────────────────────────────────┘
//!                                              │
//!                                              ▼
//!                                    LamcoGraphicsHandler
//!                                    (capability negotiation + callbacks)
//!                                              │
//!                                              │ send_avc420/444_frame()
//!                                              ▼
//!                                    EGFX Protocol Layer (internal)
//!                                              │
//!                                              │ DVC messages
//!                                              ▼
//!                                         RDP Client
//! ```
//!
//! # Codec Support
//!
//! - **AVC420**: Standard H.264 with 4:2:0 chroma subsampling (default)
//! - **AVC444**: Premium H.264 with 4:4:4 chroma via dual-stream encoding
//!
//! # API Boundaries
//!
//! This module exports only our own types. IronRDP types are used internally
//! by the server infrastructure but are not part of the public API.
//!
//! # Protocol Reference
//!
//! - [MS-RDPEGFX](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/)

// The encoders live in the lamco-encoder-engine workspace crate (specification
// 02, step 1); the names the rest of this tree uses are re-exported here
// unchanged.
#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
pub use lamco_encoder_engine::hardware;
// The engine's boundary (specification 02 section 4): frames in, regions out,
// the backend contract, the streams.
pub use lamco_encoder_engine::{
    Backend, BackendInfo, Bitstream, Codec, EncodeParams, EncodeReport, EncodedRegion, Input,
    LatencyClass, MixedPlan, MixedStream, Payload,
};
#[cfg(feature = "h264")]
pub use lamco_encoder_engine::{Engine, EngineConfig, EngineError, Inventory, Stream, StreamSpec};
pub use lamco_encoder_engine::{
    frame::{Buffer, DmabufDesc, DmabufPlane, Frame, Rect},
    h264::{
        avc444_encoder, color_convert, color_space, encode_diagnostics, encoder, h264_level,
        tone_map, yuv444_packing,
    },
    lossless::{planar, progressive},
};

pub mod flow_controller;
mod handler;
mod video_handler;

// LamcoGraphicsHandler implements ironrdp_egfx::GraphicsPipelineHandler internally
// but that trait is not part of our public API
pub use handler::{LamcoGraphicsHandler, SharedGraphicsHandler};
pub use lamco_encoder_engine::h264::{
    Avc420Encoder, Avc444Encoder, Avc444Frame, Avc444Stats, Avc444Timing, ColorMatrix, ColorRange,
    ColorSpaceConfig, ColourPrimaries, ConstraintViolation, EncoderConfig, EncoderError,
    EncoderResult, EncoderStats, H264ContentMode, H264Frame, H264Level, LevelConstraints,
    MatrixCoefficients, TransferCharacteristics, Yuv420Frame, Yuv444Frame, align_to_16,
    bgra_to_yuv444, pack_auxiliary_view, pack_dual_views, pack_main_view, subsample_chroma_420,
    validate_dimensions,
};
#[cfg(any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video"))]
pub use lamco_encoder_engine::hardware::{
    HardwareEncoder, HardwareEncoderError, HardwareEncoderResult, HardwareEncoderStats,
    QualityPreset, create_hardware_encoder,
};
pub use video_handler::{EgfxVideoConfig, EgfxVideoHandler, EncodedFrame, EncodingStats, RawFrame};

// Note: IronRDP EGFX types (Avc420Region, GraphicsPipelineServer, etc.) are NOT
// re-exported here. They are used internally by src/server/gfx_factory.rs which
// bridges our implementation with IronRDP's infrastructure.
