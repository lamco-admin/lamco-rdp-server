//! A framebuffer shared between a frame producer and the EGFX encode pipeline.
//!
//! The producer (a QEMU display listener, the headless compositor source)
//! writes whole frames and dirty rectangles under the state lock and wakes
//! the pipeline through `dirty_notify`; the pipeline takes the dirty
//! rectangles and a handle to the pixels under a brief lock, and copies the
//! pixels after releasing it. Pixels are always 32-bit BGRA (little-endian
//! ARGB8888) rows, `stride` bytes apart.

use std::sync::Arc;

use parking_lot::RwLock;
use tokio::sync::Notify;

/// QEMU's pixman code for the 32-bit BGRA layout (`PIXMAN_x8r8g8b8`), the
/// value its display listener records. The pipeline assumes that layout for
/// every producer and never reads the code; producers write it so the state
/// says what it holds.
pub const PIXEL_FORMAT_BGRX: u32 = 0x2002_0888;

/// Dirty rectangle in display coordinates.
#[derive(Debug, Clone, Copy)]
pub struct DirtyRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl DirtyRect {
    /// The whole of a `width` by `height` display.
    pub fn whole(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            w: width as i32,
            h: height as i32,
        }
    }
}

/// Shared framebuffer state between the producer and the encoding pipeline.
pub struct SharedFramebuffer {
    pub state: Arc<RwLock<FramebufferState>>,
    /// Notified whenever dirty rectangles were added.
    pub dirty_notify: Arc<Notify>,
}

impl Default for SharedFramebuffer {
    fn default() -> Self {
        Self {
            state: Arc::new(RwLock::new(FramebufferState::default())),
            dirty_notify: Arc::new(Notify::new()),
        }
    }
}

impl SharedFramebuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the whole picture: new geometry, new pixels, everything dirty.
    pub fn replace(&self, width: u32, height: u32, stride: u32, backing: FramebufferBacking) {
        let mut state = self.state.write();
        state.width = width;
        state.height = height;
        state.stride = stride;
        state.format = PIXEL_FORMAT_BGRX;
        state.backing = backing;
        state.dirty_rects.clear();
        state.dirty_rects.push(DirtyRect::whole(width, height));
        drop(state);
        self.dirty_notify.notify_one();
    }
}

impl Clone for SharedFramebuffer {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            dirty_notify: Arc::clone(&self.dirty_notify),
        }
    }
}

/// Current framebuffer state: pixel data plus metadata.
pub struct FramebufferState {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: u32,
    pub backing: FramebufferBacking,
    pub dirty_rects: Vec<DirtyRect>,
}

impl Default for FramebufferState {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            stride: 0,
            format: 0,
            backing: FramebufferBacking::None,
            dirty_rects: Vec::new(),
        }
    }
}

impl FramebufferState {
    /// Read pixel data regardless of backing type.
    pub fn pixels(&self) -> Option<&[u8]> {
        match &self.backing {
            FramebufferBacking::Shared(shared) => Some((**shared).as_ref()),
            FramebufferBacking::Owned(data) => Some(data),
            FramebufferBacking::None => None,
        }
    }
}

/// Pixel data backing: a buffer the producer keeps, or one it handed over.
#[derive(Clone)]
pub enum FramebufferBacking {
    /// A read-only buffer the producer shares (a mapping of QEMU's scanout,
    /// a composited frame).
    ///
    /// `Arc`-wrapped so the capture loop can clone the handle under a brief
    /// lock and run the pixel copy *after* releasing it, keeping the memcpy
    /// off the writer-lock hot path. The buffer stays alive until the last
    /// clone drops, even if the producer swaps `backing` mid-copy.
    Shared(Arc<dyn AsRef<[u8]> + Send + Sync>),
    /// A buffer the producer handed over (the D-Bus copy path).
    Owned(Vec<u8>),
    /// Not yet initialized.
    None,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_marks_everything_dirty_and_wakes_the_pipeline() {
        let fb = SharedFramebuffer::new();
        let pixels: Arc<Vec<u8>> = Arc::new(vec![0; 4 * 3 * 2]);
        fb.replace(3, 2, 12, FramebufferBacking::Shared(pixels));
        let state = fb.state.read();
        assert_eq!((state.width, state.height, state.stride), (3, 2, 12));
        assert_eq!(state.format, PIXEL_FORMAT_BGRX);
        assert_eq!(state.pixels().map(<[u8]>::len), Some(24));
        assert_eq!(state.dirty_rects.len(), 1);
        let whole = state.dirty_rects[0];
        assert_eq!((whole.x, whole.y, whole.w, whole.h), (0, 0, 3, 2));
    }
}
