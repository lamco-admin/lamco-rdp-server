//! What a frame is to the engine: a GPU buffer first (specification 02
//! section 4.1), CPU pixels as the nominal case, with the picture's size,
//! its damage and its place in the stream.

use std::{os::fd::OwnedFd, sync::Arc};

/// A rectangle in picture pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    /// The whole of a `width` by `height` picture.
    pub fn whole(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }
}

/// Where a frame's pixels are.
#[derive(Debug, Clone, Copy)]
pub enum Buffer<'a> {
    /// The normal input: a GPU buffer the backend imports.
    Dmabuf(&'a DmabufDesc),
    /// The nominal input: BGRA rows in CPU memory, `stride` bytes apart.
    Cpu { data: &'a [u8], stride: u32 },
}

/// One picture to encode. Borrowed for the duration of the encode, which is
/// synchronous, so the producer drops its buffer afterwards and nothing in
/// the engine keeps a reference to it (a backend that needs one copies into
/// its own surface).
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    pub buffer: Buffer<'a>,
    /// Picture width in pixels; a DMA-BUF may be larger (aligned).
    pub width: u32,
    /// Picture height in pixels.
    pub height: u32,
    /// What changed since the previous frame of this stream, in picture
    /// pixels; empty means unknown, which the engine treats as everything.
    pub damage: &'a [Rect],
    /// The producer's frame number.
    pub sequence: u64,
    /// Presentation time in milliseconds since the stream's start.
    pub timestamp_ms: u64,
}

impl<'a> Frame<'a> {
    /// A frame of CPU pixels.
    pub fn cpu(
        data: &'a [u8],
        width: u32,
        height: u32,
        stride: u32,
        sequence: u64,
        timestamp_ms: u64,
    ) -> Self {
        Self {
            buffer: Buffer::Cpu { data, stride },
            width,
            height,
            damage: &[],
            sequence,
            timestamp_ms,
        }
    }

    /// A frame in a GPU buffer; the picture is `width` by `height` within it.
    pub fn dmabuf(
        desc: &'a DmabufDesc,
        width: u32,
        height: u32,
        sequence: u64,
        timestamp_ms: u64,
    ) -> Self {
        Self {
            buffer: Buffer::Dmabuf(desc),
            width,
            height,
            damage: &[],
            sequence,
            timestamp_ms,
        }
    }

    /// The same frame with its damage attached.
    pub fn with_damage(mut self, damage: &'a [Rect]) -> Self {
        self.damage = damage;
        self
    }
}

/// A GPU buffer the engine imports (or, on the nominal path, maps): one
/// DMA-BUF descriptor per plane, the DRM format and modifier, the size, and
/// the device it lives on when the producer knows it.
#[derive(Debug, Clone)]
pub struct DmabufDesc {
    /// One per plane; a single plane for the BGRA formats offered today.
    pub planes: Vec<DmabufPlane>,
    /// DRM fourcc (`ARGB8888`, `XRGB8888`).
    pub fourcc: u32,
    /// DRM format modifier; linear to begin with.
    pub modifier: u64,
    /// Buffer width in pixels.
    pub width: u32,
    /// Buffer height in pixels.
    pub height: u32,
    /// The render node the buffer was allocated on, when known; selection
    /// prefers a backend on the same device.
    pub device: Option<nix::libc::dev_t>,
}

/// One plane of a [`DmabufDesc`].
#[derive(Debug, Clone)]
pub struct DmabufPlane {
    /// The plane's descriptor, shared so the engine can hand it to a driver
    /// while the producer keeps its own; the buffer stays allocated until
    /// every clone is gone.
    pub fd: Arc<OwnedFd>,
    /// Byte offset of the plane in the buffer.
    pub offset: u32,
    /// Row stride in bytes.
    pub stride: u32,
}

/// `DRM_FORMAT_ARGB8888`: BGRA bytes in memory on a little-endian host.
pub const FOURCC_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
/// `DRM_FORMAT_XRGB8888`: BGRX bytes in memory on a little-endian host.
pub const FOURCC_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
/// `DRM_FORMAT_MOD_LINEAR`.
pub const MODIFIER_LINEAR: u64 = 0;
/// Intel's Tile4 layout (`I915_FORMAT_MOD_4_TILED`): what Mesa's iris
/// driver gives a render target on Xe-class GPUs.
pub const MODIFIER_INTEL_TILE4: u64 = (1 << 56) | 9;

impl DmabufDesc {
    /// A linear single-plane descriptor.
    pub fn single_plane(
        fd: Arc<OwnedFd>,
        fourcc: u32,
        width: u32,
        height: u32,
        stride: u32,
        offset: u32,
    ) -> Self {
        Self {
            planes: vec![DmabufPlane { fd, offset, stride }],
            fourcc,
            modifier: MODIFIER_LINEAR,
            width,
            height,
            device: None,
        }
    }
}
