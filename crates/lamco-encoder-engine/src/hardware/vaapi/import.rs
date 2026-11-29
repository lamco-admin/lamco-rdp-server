//! The import route (specification 02 section 5): a GPU buffer becomes a
//! VA surface through a DRM PRIME 2 descriptor, and the device's video
//! processor converts it into the NV12 surface the H.264 encoder takes.
//! No CPU copy anywhere: the descriptor is handed to the driver, which
//! imports the buffer on its own device, and the conversion runs on the GPU
//! with the colour standard set explicitly (sRGB in, full-range BT.709 out,
//! which is what the encoder's VUI declares and what MS-RDPEGFX 3.3.8.3.1
//! requires).
//!
//! The H.264 encoder takes NV12 only, so the conversion is a stage of its
//! own rather than an RGB surface fed to the encoder. That keeps the colour
//! matrix under this crate's control on every driver (Intel's iHD and
//! Mesa's radeonsi both expose the video processing entry point) instead of
//! whatever an encoder's own RGB input stage would choose.

use std::{fs::File, os::fd::AsRawFd, path::Path, rc::Rc};

use cros_libva::{
    self as libva, BufferType, Context, Display, ExternalBufferDescriptor, MemoryType, Picture,
    ProcColorProperties, ProcPipelineParameterBuffer, Surface, UsageHint, VAEntrypoint, VAProfile,
};
use tracing::debug;

use crate::frame::{
    DmabufDesc, DmabufPlane, FOURCC_ARGB8888, FOURCC_XRGB8888, MODIFIER_INTEL_TILE4,
    MODIFIER_LINEAR,
};

/// `VAProcColorStandardSRGB` (va_vpp.h): the imported picture is sRGB.
const COLOR_STANDARD_SRGB: u8 = 8;
/// `VAProcColorStandardBT709`: the NV12 the encoder takes.
const COLOR_STANDARD_BT709: u8 = 2;
/// `VA_SOURCE_RANGE_FULL`, on both sides of the conversion.
const RANGE_FULL: u8 = 2;

/// The formats this route imports for `driver` (the VA vendor string): the
/// linear BGRA and BGRX buffers every producer can offer (SDS 01's
/// `ConsumerCaps::linear_dmabuf`), and on Intel's iHD driver also the Tile4
/// layout Mesa gives a render target on Xe-class GPUs, measured on the Arc
/// Pro B60 (2026-10-23). A layout is listed only once a device has imported
/// it in the acceptance test; the producer falls back to linear otherwise.
pub(crate) fn import_formats(driver: &str) -> Vec<(u32, Vec<u64>)> {
    let mut modifiers = vec![MODIFIER_LINEAR];
    if driver.contains("iHD") {
        modifiers.push(MODIFIER_INTEL_TILE4);
    }
    vec![
        (FOURCC_ARGB8888, modifiers.clone()),
        (FOURCC_XRGB8888, modifiers),
    ]
}

/// The VA fourcc a DRM format imports as. DRM names its formats by the
/// packed little-endian word (`ARGB8888` is B, G, R, A in memory); libva
/// names them by byte order, so the same memory is `BGRA` there.
fn va_fourcc_for(drm_fourcc: u32) -> Option<u32> {
    match drm_fourcc {
        FOURCC_ARGB8888 => Some(libva::VA_FOURCC_BGRA),
        FOURCC_XRGB8888 => Some(libva::VA_FOURCC_BGRX),
        _ => None,
    }
}

/// A DMA-BUF as libva's DRM PRIME 2 descriptor. Holds the raw descriptor
/// only: the producer's shared file descriptor keeps the buffer open for
/// the whole of the encode, which covers `vaCreateSurfaces`, and the driver
/// takes a reference of its own on import.
pub(super) struct PrimeImport {
    desc: libva::VADRMPRIMESurfaceDescriptor,
}

impl PrimeImport {
    pub(super) fn new(buffer: &DmabufDesc) -> Result<Self, String> {
        let [plane] = buffer.planes.as_slice() else {
            return Err(format!(
                "{} planes; a packed RGB buffer has one",
                buffer.planes.len()
            ));
        };
        let fourcc = va_fourcc_for(buffer.fourcc).ok_or_else(|| {
            format!(
                "DRM format {:#010x} is not one this route imports",
                buffer.fourcc
            )
        })?;
        if buffer.width == 0 || buffer.height == 0 {
            return Err("the buffer has no size".to_string());
        }
        let size = buffer_size(plane).unwrap_or_else(|| {
            plane
                .offset
                .saturating_add(plane.stride.saturating_mul(buffer.height))
        });
        let mut desc = libva::VADRMPRIMESurfaceDescriptor {
            fourcc,
            width: buffer.width,
            height: buffer.height,
            num_objects: 1,
            num_layers: 1,
            ..Default::default()
        };
        desc.objects[0] = libva::VADRMPRIMESurfaceDescriptorObject {
            fd: plane.fd.as_ref().as_raw_fd(),
            size,
            drm_format_modifier: buffer.modifier,
        };
        desc.layers[0] = libva::VADRMPRIMESurfaceDescriptorLayer {
            drm_format: buffer.fourcc,
            num_planes: 1,
            object_index: [0; 4],
            offset: [plane.offset, 0, 0, 0],
            pitch: [plane.stride, 0, 0, 0],
        };
        Ok(Self { desc })
    }

    /// The VA fourcc the surface is created with.
    pub(super) fn va_fourcc(&self) -> u32 {
        self.desc.fourcc
    }

    #[cfg(test)]
    fn descriptor(&self) -> &libva::VADRMPRIMESurfaceDescriptor {
        &self.desc
    }
}

/// The buffer's length as the kernel reports it (`fstat` on a DMA-BUF gives
/// it), which the Intel driver reads from the descriptor.
fn buffer_size(plane: &DmabufPlane) -> Option<u32> {
    let dup = plane.fd.as_ref().try_clone().ok()?;
    let len = File::from(dup).metadata().ok()?.len();
    u32::try_from(len).ok()
}

impl ExternalBufferDescriptor for PrimeImport {
    const MEMORY_TYPE: MemoryType = MemoryType::DrmPrime2;
    type DescriptorAttribute = libva::VADRMPRIMESurfaceDescriptor;

    fn va_surface_attribute(&mut self) -> Self::DescriptorAttribute {
        self.desc
    }
}

/// Import `buffer` as an RGB surface for the video processor to read.
pub(super) fn import_surface(
    display: &Rc<Display>,
    buffer: &DmabufDesc,
) -> Result<Surface<PrimeImport>, String> {
    let import = PrimeImport::new(buffer)?;
    let fourcc = import.va_fourcc();
    let mut surfaces = display
        .create_surfaces(
            libva::VA_RT_FORMAT_RGB32,
            Some(fourcc),
            buffer.width,
            buffer.height,
            Some(UsageHint::USAGE_HINT_VPP_READ),
            vec![import],
        )
        .map_err(|e| format!("vaCreateSurfaces with a DRM PRIME 2 descriptor: {e}"))?;
    surfaces
        .pop()
        .ok_or_else(|| "no surface was created".to_string())
}

/// The device's video processor, converting an imported RGB surface into
/// one of the encoder's NV12 input surfaces.
pub(super) struct Vpp {
    context: Rc<Context>,
    /// Outlives the context, as libva requires.
    _config: libva::Config,
}

impl Vpp {
    /// Open the video processor at the encoder's size. An error names what
    /// the device lacks; the encoder then imports nothing.
    pub(super) fn open(display: &Rc<Display>, width: u32, height: u32) -> Result<Self, String> {
        if !has_video_processing(display) {
            return Err("no video processing entry point".to_string());
        }
        let config = display
            .create_config(
                Vec::new(),
                VAProfile::VAProfileNone,
                VAEntrypoint::VAEntrypointVideoProc,
            )
            .map_err(|e| format!("video processing config: {e}"))?;
        let context = display
            .create_context(&config, width, height, None::<&Vec<Surface<()>>>, true)
            .map_err(|e| format!("video processing context: {e}"))?;
        Ok(Self {
            context,
            _config: config,
        })
    }

    /// Convert the whole of `source` (sRGB, full range) into `target`
    /// (NV12, BT.709, full range), and wait for it.
    ///
    /// Both regions are passed as null, which VA-API defines as the whole
    /// surface: the source and the target are the stream's size. A rectangle
    /// here would also dangle: the crate's buffer keeps the rectangles only
    /// until `vaCreateBuffer` has copied the parameter block, and the driver
    /// reads the rectangle pointers later, at `vaRenderPicture`.
    pub(super) fn convert(
        &self,
        source: &Surface<PrimeImport>,
        target: &Surface<()>,
        timestamp_ms: u64,
    ) -> Result<(), String> {
        let params = ProcPipelineParameterBuffer::new(
            source.id(),
            None,
            COLOR_STANDARD_SRGB,
            None,
            0,
            COLOR_STANDARD_BT709,
            0,
            libva::VA_FILTER_SCALING_DEFAULT,
            None,
            None,
            None,
            0,
            None,
            0,
            None,
            0,
            0,
            ProcColorProperties::new(0, RANGE_FULL, 0, 0, 0),
            ProcColorProperties::new(0, RANGE_FULL, 0, 0, 0),
            0,
            None,
        );
        let buffer = self
            .context
            .create_buffer(BufferType::ProcPipelineParameter(params))
            .map_err(|e| format!("pipeline parameter buffer: {e}"))?;
        let mut picture = Picture::new(timestamp_ms, Rc::clone(&self.context), target);
        picture.add_buffer(buffer);
        let picture = picture
            .begin()
            .map_err(|e| format!("vaBeginPicture (video processing): {e}"))?;
        let picture = picture
            .render()
            .map_err(|e| format!("vaRenderPicture (video processing): {e}"))?;
        let picture = picture
            .end()
            .map_err(|e| format!("vaEndPicture (video processing): {e}"))?;
        picture
            .sync()
            .map_err(|(e, _)| format!("vaSyncSurface (video processing): {e}"))?;
        Ok(())
    }
}

fn has_video_processing(display: &Display) -> bool {
    display
        .query_config_entrypoints(VAProfile::VAProfileNone)
        .is_ok_and(|entrypoints| entrypoints.contains(&VAEntrypoint::VAEntrypointVideoProc))
}

/// What a render node's VA-API driver offers for H.264, learned without
/// building an encoder: the inventory's capability tier.
pub(crate) struct Capabilities {
    /// The driver's vendor string ("Intel iHD driver ...", "Mesa Gallium
    /// driver ... for AMD ...").
    pub(crate) driver: String,
    /// What the device imports: the formats of [`import_formats`] when it
    /// has a video processor, nothing otherwise.
    pub(crate) imports: Vec<(u32, Vec<u64>)>,
}

/// `None` when the node has no VA-API H.264 encoder.
pub(crate) fn probe(device: &Path) -> Option<Capabilities> {
    let display = match Display::open_drm_display(device) {
        Ok(display) => display,
        Err(e) => {
            debug!(device = %device.display(), "no VA-API display: {e:?}");
            return None;
        }
    };
    let driver = display
        .query_vendor_string()
        .unwrap_or_else(|_| "unknown".to_string());
    let profiles = display.query_config_profiles().ok()?;
    let profile = [VAProfile::VAProfileH264High, VAProfile::VAProfileH264Main]
        .into_iter()
        .find(|p| profiles.contains(p))?;
    let entrypoints = display.query_config_entrypoints(profile).ok()?;
    if !entrypoints.contains(&VAEntrypoint::VAEntrypointEncSlice) {
        debug!(device = %device.display(), driver, "VA-API without H.264 encode");
        return None;
    }
    let imports = if has_video_processing(&display) {
        import_formats(&driver)
    } else {
        debug!(device = %device.display(), driver, "VA-API without video processing: no import");
        Vec::new()
    };
    Some(Capabilities { driver, imports })
}

#[cfg(test)]
mod tests {
    use std::{os::fd::OwnedFd, sync::Arc};

    use super::*;

    #[test]
    fn the_colour_constants_are_libvas() {
        assert_eq!(
            u32::from(COLOR_STANDARD_SRGB),
            libva::_VAProcColorStandardType_VAProcColorStandardSRGB
        );
        assert_eq!(
            u32::from(COLOR_STANDARD_BT709),
            libva::_VAProcColorStandardType_VAProcColorStandardBT709
        );
        assert_eq!(u32::from(RANGE_FULL), libva::VA_SOURCE_RANGE_FULL);
    }

    #[test]
    fn tile4_is_listed_on_the_intel_driver_only() {
        let intel = import_formats("Intel iHD driver for Intel(R) Gen Graphics - 26.2.4 ()");
        assert!(
            intel
                .iter()
                .all(|(_, m)| m == &[MODIFIER_LINEAR, MODIFIER_INTEL_TILE4])
        );
        let amd = import_formats("Mesa Gallium driver 26.1.6 for AMD Radeon Graphics");
        assert!(amd.iter().all(|(_, m)| m == &[MODIFIER_LINEAR]));
        assert_eq!(intel.len(), 2);
        assert_eq!(amd.len(), 2);
    }

    #[test]
    fn drm_formats_map_to_their_byte_order_names() {
        assert_eq!(va_fourcc_for(FOURCC_ARGB8888), Some(libva::VA_FOURCC_BGRA));
        assert_eq!(va_fourcc_for(FOURCC_XRGB8888), Some(libva::VA_FOURCC_BGRX));
        assert_eq!(va_fourcc_for(u32::from_le_bytes(*b"NV12")), None);
    }

    /// A memory file stands in for a DMA-BUF: `fstat` reports its length
    /// the same way.
    fn memory_buffer(len: usize) -> Arc<OwnedFd> {
        let file = tempfile::tempfile().expect("a temporary file");
        file.set_len(len as u64).expect("sized");
        Arc::new(OwnedFd::from(file))
    }

    #[test]
    fn the_descriptor_carries_the_plane_and_the_buffer_length() {
        let fd = memory_buffer(640 * 480 * 4 + 64);
        let raw = fd.as_ref().as_raw_fd();
        let buffer = DmabufDesc {
            planes: vec![DmabufPlane {
                fd,
                offset: 64,
                stride: 640 * 4,
            }],
            fourcc: FOURCC_XRGB8888,
            modifier: MODIFIER_LINEAR,
            width: 640,
            height: 480,
            device: None,
        };
        let import = PrimeImport::new(&buffer).expect("a descriptor");
        let desc = import.descriptor();
        assert_eq!(desc.fourcc, libva::VA_FOURCC_BGRX);
        assert_eq!((desc.width, desc.height), (640, 480));
        assert_eq!(desc.num_objects, 1);
        assert_eq!(desc.objects[0].fd, raw);
        assert_eq!(desc.objects[0].size, 640 * 480 * 4 + 64);
        assert_eq!(desc.objects[0].drm_format_modifier, MODIFIER_LINEAR);
        assert_eq!(desc.num_layers, 1);
        assert_eq!(desc.layers[0].drm_format, FOURCC_XRGB8888);
        assert_eq!(desc.layers[0].num_planes, 1);
        assert_eq!(desc.layers[0].offset[0], 64);
        assert_eq!(desc.layers[0].pitch[0], 640 * 4);
    }

    #[test]
    fn a_foreign_format_or_a_multiplanar_buffer_is_refused() {
        let plane = DmabufPlane {
            fd: memory_buffer(16),
            offset: 0,
            stride: 8,
        };
        let nv12 = DmabufDesc {
            planes: vec![plane.clone()],
            fourcc: u32::from_le_bytes(*b"NV12"),
            modifier: MODIFIER_LINEAR,
            width: 2,
            height: 2,
            device: None,
        };
        assert!(PrimeImport::new(&nv12).is_err());
        let two_planes = DmabufDesc {
            planes: vec![plane.clone(), plane],
            fourcc: FOURCC_ARGB8888,
            modifier: MODIFIER_LINEAR,
            width: 2,
            height: 2,
            device: None,
        };
        assert!(PrimeImport::new(&two_planes).is_err());
    }
}
