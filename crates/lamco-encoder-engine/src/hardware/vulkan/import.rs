//! The import route for Vulkan Video (specification 02 section 5): the
//! producer's DMA-BUF becomes a `wgpu::Texture` on the encoder's device
//! through wgpu's Vulkan layer (`VK_EXT_external_memory_dma_buf` with the
//! layout given by `VK_EXT_image_drm_format_modifier`), the conversion in
//! [`super::convert`] writes it into the NV12 texture the encoder takes, and
//! no CPU copy happens anywhere. Vulkan owns the duplicated descriptor and
//! closes it with the texture; the producer's own descriptor is untouched.
//!
//! The inventory learns the tier here too: whether the adapter imports
//! (the `VULKAN_EXTERNAL_MEMORY_DMA_BUF` feature), and which render node it
//! is (`VK_EXT_physical_device_drm`), so a stream can be opened on the
//! producer's device.

use wgpu::hal::api::Vulkan;

use crate::frame::{DmabufDesc, FOURCC_ARGB8888, FOURCC_XRGB8888, MODIFIER_LINEAR};

/// The formats this route imports when the device can't be asked: linear
/// BGRA and BGRX, which every driver with the extension takes.
pub(crate) fn import_formats() -> Vec<(u32, Vec<u64>)> {
    vec![
        (FOURCC_ARGB8888, vec![MODIFIER_LINEAR]),
        (FOURCC_XRGB8888, vec![MODIFIER_LINEAR]),
    ]
}

/// The formats and modifiers `adapter` imports (SDS 01 section 3.1: the
/// compositor renders in one of them): The single-plane modifiers its
/// driver lists for `B8G8R8A8_UNORM` with sampling, kept where an image of
/// that modifier can be imported from a DMA-BUF, with linear always in.
/// Linear alone when the driver lists nothing.
#[expect(
    unsafe_code,
    reason = "the HAL adapter and the format queries have no safe wrappers"
)]
pub(crate) fn adapter_import_formats(adapter: &wgpu::Adapter) -> Vec<(u32, Vec<u64>)> {
    use ash::vk;

    // SAFETY: the HAL adapter is only read, within this call, while the
    // wgpu adapter that owns it is alive.
    let Some(hal) = (unsafe { adapter.as_hal::<Vulkan>() }) else {
        return import_formats();
    };
    let instance = hal.shared_instance().raw_instance();
    let physical = hal.raw_physical_device();
    let format = vk::Format::B8G8R8A8_UNORM;

    let mut count_list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut properties = vk::FormatProperties2::default().push_next(&mut count_list);
    // SAFETY: a Vulkan 1.1 query writing into the chain built above.
    unsafe { instance.get_physical_device_format_properties2(physical, format, &mut properties) };
    let count = count_list.drm_format_modifier_count as usize;
    let mut entries = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
    let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
        .drm_format_modifier_properties(&mut entries);
    let mut properties = vk::FormatProperties2::default().push_next(&mut list);
    // SAFETY: as above, with room for `count` entries.
    unsafe { instance.get_physical_device_format_properties2(physical, format, &mut properties) };
    let written = list.drm_format_modifier_count as usize;

    let importable = |modifier: u64| {
        let mut drm = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .push_next(&mut external)
            .push_next(&mut drm);
        let mut external_properties = vk::ExternalImageFormatProperties::default();
        let mut image_properties =
            vk::ImageFormatProperties2::default().push_next(&mut external_properties);
        // SAFETY: a Vulkan 1.1 query on chains built above.
        let asked = unsafe {
            instance.get_physical_device_image_format_properties2(
                physical,
                &info,
                &mut image_properties,
            )
        };
        asked.is_ok()
            && external_properties
                .external_memory_properties
                .external_memory_features
                .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
    };
    let mut modifiers: Vec<u64> = entries
        .iter()
        .take(written)
        .filter(|e| {
            e.drm_format_modifier_plane_count == 1
                && e.drm_format_modifier_tiling_features
                    .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
        })
        .map(|e| e.drm_format_modifier)
        .filter(|&m| importable(m))
        .collect();
    if !modifiers.contains(&MODIFIER_LINEAR) {
        modifiers.push(MODIFIER_LINEAR);
    }
    vec![
        (FOURCC_ARGB8888, modifiers.clone()),
        (FOURCC_XRGB8888, modifiers),
    ]
}

/// The texture format a DRM format is sampled as. Both are B, G, R, A in
/// memory; the alpha of `XRGB8888` is undefined and never read.
fn texture_format_for(drm_fourcc: u32) -> Option<wgpu::TextureFormat> {
    match drm_fourcc {
        FOURCC_ARGB8888 | FOURCC_XRGB8888 => Some(wgpu::TextureFormat::Bgra8Unorm),
        _ => None,
    }
}

/// Whether `adapter` can import a DMA-BUF at all.
pub(crate) fn adapter_imports(adapter: &wgpu::Adapter) -> bool {
    adapter
        .features()
        .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
}

/// The adapter's render node, from `VK_EXT_physical_device_drm`, when the
/// driver reports one.
#[expect(
    unsafe_code,
    reason = "the HAL adapter and a physical device properties query have no safe wrappers"
)]
pub(crate) fn render_device(adapter: &wgpu::Adapter) -> Option<nix::libc::dev_t> {
    // SAFETY: the HAL adapter is only read, within this call, while the
    // wgpu adapter that owns it is alive.
    let hal = unsafe { adapter.as_hal::<Vulkan>() }?;
    let instance = hal.shared_instance().raw_instance();
    let mut drm = ash::vk::PhysicalDeviceDrmPropertiesEXT::default();
    let mut properties = ash::vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
    // SAFETY: a Vulkan 1.1 query writing into the chain built above; the
    // physical device handle comes from the same instance.
    unsafe { instance.get_physical_device_properties2(hal.raw_physical_device(), &mut properties) };
    if drm.has_render == ash::vk::TRUE {
        let major = u32::try_from(drm.render_major).ok()?;
        let minor = u32::try_from(drm.render_minor).ok()?;
        Some(nix::libc::makedev(major, minor))
    } else {
        None
    }
}

/// Import `desc` as a texture the conversion can sample. One plane, a listed
/// format, the buffer's own modifier, stride and offset.
#[expect(
    unsafe_code,
    reason = "the HAL device's import and the wrapping of the raw texture are unsafe by contract"
)]
pub(super) fn texture_from_dmabuf(
    device: &wgpu::Device,
    desc: &DmabufDesc,
) -> Result<wgpu::Texture, String> {
    let [plane] = desc.planes.as_slice() else {
        return Err(format!(
            "{} planes; this route imports single-plane buffers",
            desc.planes.len()
        ));
    };
    let format = texture_format_for(desc.fourcc)
        .ok_or_else(|| format!("DRM format {:#010x} is not imported here", desc.fourcc))?;
    // Vulkan takes ownership of the descriptor it is given; the producer keeps its own.
    let fd = plane
        .fd
        .try_clone()
        .map_err(|e| format!("duplicating the DMA-BUF descriptor: {e}"))?;
    let size = wgpu::Extent3d {
        width: desc.width,
        height: desc.height,
        depth_or_array_layers: 1,
    };
    let hal_desc = wgpu::hal::TextureDescriptor {
        label: Some("lamco imported DMA-BUF"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUses::RESOURCE,
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        view_formats: Vec::new(),
    };
    // SAFETY: the descriptor is a DMA-BUF whose layout `desc` describes
    // (the producer's word, as for every importer); on success Vulkan owns
    // the duplicate and on failure the HAL closes it.
    let hal_texture = unsafe {
        let hal = device
            .as_hal::<Vulkan>()
            .ok_or_else(|| "the encoder's device is not a Vulkan device".to_string())?;
        hal.texture_from_dmabuf_fd(
            fd,
            &hal_desc,
            desc.modifier,
            u64::from(plane.stride),
            u64::from(plane.offset),
        )
        .map_err(|e| format!("Vulkan DMA-BUF import: {e:?}"))?
    };
    // SAFETY: the raw texture was created by this device's HAL with the
    // descriptor repeated here, and is used only as a sampled resource.
    let texture = unsafe {
        device.create_texture_from_hal::<Vulkan>(
            hal_texture,
            &wgpu::TextureDescriptor {
                label: Some("lamco imported DMA-BUF"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
            wgpu::TextureUses::RESOURCE,
        )
    };
    Ok(texture)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_listed_formats_are_the_sampled_ones() {
        for (fourcc, modifiers) in import_formats() {
            assert_eq!(
                texture_format_for(fourcc),
                Some(wgpu::TextureFormat::Bgra8Unorm)
            );
            assert_eq!(modifiers, vec![MODIFIER_LINEAR]);
        }
        assert_eq!(texture_format_for(u32::from_le_bytes(*b"NV12")), None);
    }
}
