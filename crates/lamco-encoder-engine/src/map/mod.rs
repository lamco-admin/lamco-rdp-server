//! The nominal path's one copy: a GPU buffer read into CPU memory for a
//! backend that cannot import it. Done here and nowhere else, and counted
//! by the caller (`EncodeReport::imported` is false for every frame that
//! passes through).
//!
//! The buffer is imported on a render node through GBM and mapped with
//! `gbm_bo_map`, which is the CPU access a foreign buffer defines: on a
//! virgl guest a raw mmap is stale (the host rendered, the guest's pages were
//! never transferred) and GBM's mapping does the transfer. A tiled buffer is
//! imported by its modifier, so the mapping untiles it (SDS 01 section 3.1:
//! never assume plain rows). A tiled buffer GBM won't map for the CPU
//! (NVIDIA's block-linear) is read back through GL instead ([`gl`]), which
//! untiles on the GPU. Only a linear buffer is ever read by a raw mmap,
//! bracketed by the DMA-BUF sync ioctl, as the last resort; a tiled one no
//! route can read is refused, never read as rows.

#[cfg(feature = "libloading")]
mod gl;

use std::{
    fs::File,
    os::fd::{AsFd, AsRawFd},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use tracing::{debug, trace};

use crate::{
    frame::DmabufDesc,
    h264::encoder::{EncoderError, EncoderResult},
};

/// A picture read out of a GPU buffer: tightly packed BGRA rows.
#[derive(Debug)]
pub struct MappedPixels {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// `width * 4`: the rows are packed.
    pub stride: u32,
}

/// GPU buffers read into CPU memory since the process started.
static COPIES: AtomicU64 = AtomicU64::new(0);

/// How many GPU buffers the nominal path has copied into CPU memory since
/// the process started: the counter the import test holds at zero.
pub fn copies() -> u64 {
    COPIES.load(Ordering::Relaxed)
}

/// Read `desc` into CPU memory.
pub fn map_dmabuf(desc: &DmabufDesc) -> EncoderResult<MappedPixels> {
    let pixels = read_dmabuf(desc)?;
    COPIES.fetch_add(1, Ordering::Relaxed);
    Ok(pixels)
}

fn read_dmabuf(desc: &DmabufDesc) -> EncoderResult<MappedPixels> {
    let plane = desc
        .planes
        .first()
        .ok_or_else(|| EncoderError::EncodeFailed("DMA-BUF descriptor has no planes".into()))?;
    if desc.width == 0 || desc.height == 0 {
        return Err(EncoderError::EncodeFailed(
            "DMA-BUF descriptor has no size".into(),
        ));
    }

    let mut errors = Vec::new();
    for node in render_nodes(desc.device) {
        match map_through_gbm(desc, &node) {
            Ok(pixels) => {
                trace!(node = %node.display(), "DMA-BUF mapped through GBM");
                return Ok(pixels);
            }
            Err(e) => errors.push(format!("{}: {e}", node.display())),
        }
    }
    // A tiled buffer GBM won't map: GL reads it back in rows.
    #[cfg(feature = "libloading")]
    if desc.modifier != crate::frame::MODIFIER_LINEAR {
        for node in render_nodes(desc.device) {
            match gl::read(desc, &node) {
                Ok(pixels) => {
                    trace!(node = %node.display(), "tiled DMA-BUF read back through GL");
                    return Ok(pixels);
                }
                Err(e) => errors.push(format!("{} (GL): {e}", node.display())),
            }
        }
    }
    // A raw mapping reads memory in the buffer's layout; only a linear one
    // is a picture.
    if desc.modifier != crate::frame::MODIFIER_LINEAR {
        return Err(EncoderError::EncodeFailed(format!(
            "no route reads the tiled DMA-BUF (modifier {:#x}) back in rows: {}",
            desc.modifier,
            errors.join("; ")
        )));
    }
    debug!(
        "no render node imported the DMA-BUF ({}); mapping it directly",
        errors.join("; ")
    );
    map_directly(desc, plane)
}

/// The render nodes to try: the one the descriptor names, else every one
/// present, lowest first.
fn render_nodes(device: Option<nix::libc::dev_t>) -> Vec<PathBuf> {
    let all: Vec<PathBuf> = (128..=135)
        .map(|n| PathBuf::from(format!("/dev/dri/renderD{n}")))
        .filter(|p| p.exists())
        .collect();
    let Some(device) = device else {
        return all;
    };
    let named: Vec<PathBuf> = all
        .iter()
        .filter(|p| {
            std::fs::metadata(p).is_ok_and(|m| std::os::unix::fs::MetadataExt::rdev(&m) == device)
        })
        .cloned()
        .collect();
    if named.is_empty() { all } else { named }
}

fn map_through_gbm(desc: &DmabufDesc, node: &PathBuf) -> Result<MappedPixels, String> {
    use gbm::{BufferObjectFlags, Device, Format};

    let plane = &desc.planes[0];
    let file = File::options()
        .read(true)
        .write(true)
        .open(node)
        .map_err(|e| format!("open: {e}"))?;
    let device = Device::new(file).map_err(|e| format!("GBM device: {e}"))?;
    let format = Format::try_from(desc.fourcc).map_err(|e| format!("format: {e:?}"))?;
    // A tiled buffer is imported by its modifier, so GBM's mapping
    // untiles it; a linear one by the LINEAR flag, which every GBM takes.
    let bo = if desc.modifier == crate::frame::MODIFIER_LINEAR {
        device.import_buffer_object_from_dma_buf::<()>(
            plane.fd.as_ref().as_fd(),
            desc.width,
            desc.height,
            plane.stride,
            format,
            BufferObjectFlags::LINEAR,
        )
    } else {
        let int = |v: u32| i32::try_from(v).map_err(|e| std::io::Error::other(e.to_string()));
        device.import_buffer_object_from_dma_buf_with_modifiers::<()>(
            1,
            [Some(plane.fd.as_ref().as_fd()), None, None, None],
            desc.width,
            desc.height,
            format,
            BufferObjectFlags::empty(),
            [int(plane.stride).map_err(|e| e.to_string())?, 0, 0, 0],
            [int(plane.offset).map_err(|e| e.to_string())?, 0, 0, 0],
            gbm::Modifier::from(desc.modifier),
        )
    }
    .map_err(|e| format!("import: {e}"))?;
    let (width, height) = (desc.width, desc.height);
    bo.map::<File, _, _>(0, 0, width, height, |mapped| {
        Ok(pack_rows(mapped.buffer(), mapped.stride(), width, height))
    })
    .map_err(|e| format!("map: {e}"))?
}

const DMA_BUF_SYNC_READ: u64 = 1 << 0;
const DMA_BUF_SYNC_START: u64 = 0;
const DMA_BUF_SYNC_END: u64 = 1 << 2;
/// `_IOW('b', 0, struct dma_buf_sync)`.
const DMA_BUF_IOCTL_SYNC: nix::libc::c_ulong = 0x4008_6200;

#[repr(C)]
struct DmaBufSync {
    flags: u64,
}

/// A raw mapping, with the sync bracket CPU access to a DMA-BUF requires.
#[expect(
    unsafe_code,
    reason = "mmap, munmap and the DMA-BUF sync ioctl have no safe wrappers"
)]
fn map_directly(
    desc: &DmabufDesc,
    plane: &crate::frame::DmabufPlane,
) -> EncoderResult<MappedPixels> {
    use std::{num::NonZeroUsize, os::fd::BorrowedFd};

    use nix::sys::mman::{MapFlags, ProtFlags, mmap, munmap};

    let len = plane.offset as usize + desc.height as usize * plane.stride as usize;
    let nz_len = NonZeroUsize::new(len)
        .ok_or_else(|| EncoderError::EncodeFailed("DMA-BUF plane has zero size".into()))?;
    let raw = plane.fd.as_ref().as_raw_fd();
    // SAFETY: a read-only shared mapping of a descriptor the caller keeps
    // open for the duration of this call; it is unmapped below, after the
    // rows have been copied out.
    let ptr = unsafe {
        mmap(
            None,
            nz_len,
            ProtFlags::PROT_READ,
            MapFlags::MAP_SHARED,
            BorrowedFd::borrow_raw(raw),
            0,
        )
    }
    .map_err(|e| EncoderError::EncodeFailed(format!("DMA-BUF mmap failed: {e}")))?;
    let sync = |flags: u64| {
        let args = DmaBufSync { flags };
        // SAFETY: the ioctl reads one `dma_buf_sync` struct from the pointer
        // and touches nothing else; a driver without it returns an error we
        // ignore, as the mapping may be coherent anyway.
        let _ = unsafe { nix::libc::ioctl(raw, DMA_BUF_IOCTL_SYNC, &args) };
    };
    sync(DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ);
    // SAFETY: the mapping is `len` bytes long for as long as it exists.
    let mapped = unsafe { std::slice::from_raw_parts(ptr.as_ptr().cast::<u8>(), len) };
    let pixels = pack_rows(
        &mapped[plane.offset as usize..],
        plane.stride,
        desc.width,
        desc.height,
    );
    sync(DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
    // SAFETY: unmapping what was mapped above, once.
    let _ = unsafe { munmap(ptr, len) };
    Ok(pixels)
}

/// Copy `height` rows of `width` BGRA pixels out of `src` (rows `stride`
/// apart) into a packed buffer.
fn pack_rows(src: &[u8], stride: u32, width: u32, height: u32) -> MappedPixels {
    let row = width as usize * 4;
    let mut data = Vec::with_capacity(row * height as usize);
    for y in 0..height as usize {
        let start = y * stride as usize;
        let end = (start + row).min(src.len());
        if start >= src.len() {
            data.resize(row * height as usize, 0);
            break;
        }
        data.extend_from_slice(&src[start..end]);
        if end - start < row {
            data.resize(data.len() + (row - (end - start)), 0);
        }
    }
    MappedPixels {
        data,
        width,
        height,
        stride: width * 4,
    }
}
