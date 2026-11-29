//! H.264: the AVC420 and AVC444 encoders, colour conversion, 4:4:4 packing,
//! level selection, tone mapping and the encode diagnostics, on OpenH264 in
//! software (the `h264` feature) and on the GPU encoders of [`crate::hardware`].
//!
//! MS-RDPEGFX 2.2.4.4 requires Annex B bitstreams; every encoder here emits
//! them. The product's EGFX layer is what makes PDUs of them.

pub mod encoder;

#[cfg(feature = "h264")]
pub(crate) mod openh264_compat;
#[cfg(feature = "h264")]
pub mod software;

pub mod avc444_encoder;
pub mod color_convert;
pub mod color_space;
pub mod encode_diagnostics;
pub mod h264_level;
pub mod tone_map;
pub mod yuv444_packing;

pub use avc444_encoder::{Avc444Encoder, Avc444Frame, Avc444Stats, Avc444Timing};
pub use color_convert::{ColorMatrix, Yuv444Frame, bgra_to_yuv444, subsample_chroma_420};
pub use color_space::{
    ColorRange, ColorSpaceConfig, ColourPrimaries, MatrixCoefficients, TransferCharacteristics,
};
pub use encoder::{
    Avc420Encoder, EncoderConfig, EncoderError, EncoderResult, EncoderStats, H264ContentMode,
    H264Frame, align_to_16,
};
pub use h264_level::{ConstraintViolation, H264Level, LevelConstraints};
pub use yuv444_packing::{
    Yuv420Frame, pack_auxiliary_view, pack_dual_views, pack_main_view, validate_dimensions,
};
