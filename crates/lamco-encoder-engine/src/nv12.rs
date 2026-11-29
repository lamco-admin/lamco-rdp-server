//! BGRA to NV12 conversion shared by every encoder backend that takes NV12.
//!
//! MS-RDPEGFX 3.3.8.3.1 defines the colour conversion for H.264 over EGFX as full-range
//! BT.709, and clients decode with that fixed assumption: mstsc, Windows App and FreeRDP
//! ignore or disagree about the VUI range flag, so a stream that is not full-range BT.709 in
//! the data itself shows lifted blacks and dim whites. Every backend (VA-API, Vulkan Video,
//! NVENC) therefore takes NV12 produced here and never lets the GPU convert RGB itself, since
//! an encoder-internal RGB conversion is limited-range.
//!
//! The caller passes the [`ColorSpaceConfig`] it declares in the stream's VUI, so the pixel
//! math and the signalled colour space cannot drift apart.

#![expect(
    unsafe_code,
    reason = "SIMD intrinsics (AVX2, NEON) for optimized NV12 color conversion"
)]

use crate::h264::color_space::ColorSpaceConfig;

/// Convert BGRA to NV12 (Y plane + interleaved UV plane) with configurable color space
///
/// NV12 format:
/// - Y plane: width * height bytes
/// - UV plane: width * height / 2 bytes (U and V interleaved, half resolution)
///
/// Uses SIMD (AVX2 on x86_64, NEON on aarch64) for the Y plane, with scalar
/// fallback for the UV plane's 2x2 chroma subsampling.
// Every encoder converts into a buffer it keeps (`bgra_to_nv12_into`). The tests use this
// allocating form.
#[cfg(test)]
pub(crate) fn bgra_to_nv12(
    bgra: &[u8],
    width: usize,
    height: usize,
    config: &ColorSpaceConfig,
) -> Vec<u8> {
    let mut nv12 = Vec::new();
    bgra_to_nv12_into(bgra, width, height, config, &mut nv12);
    nv12
}

/// [`bgra_to_nv12`] into a buffer the caller keeps between frames.
///
/// A hardware backend converts every frame, and a 1920x1080 NV12 frame is 3 MB. Allocated and
/// freed per frame, it stays in the encoder thread's glibc arena, so each backend keeps one
/// buffer. Both planes are written in full, so what the buffer held before doesn't matter.
pub(crate) fn bgra_to_nv12_into(
    bgra: &[u8],
    width: usize,
    height: usize,
    config: &ColorSpaceConfig,
    nv12: &mut Vec<u8>,
) {
    let y_size = width * height;
    let uv_size = (width / 2) * (height / 2) * 2;
    if nv12.len() != y_size + uv_size {
        nv12.clear();
        nv12.resize(y_size + uv_size, 0);
    }

    let (y_plane, uv_plane) = nv12.split_at_mut(y_size);

    let (kr, kg, kb) = config.matrix.luma_coefficients();
    let (y_min, y_max) = config.range.y_range();
    let (uv_min, uv_max) = config.range.uv_range();

    let y_scale = (y_max - y_min) as f32;
    let uv_scale = (uv_max - uv_min) as f32;
    let y_offset = y_min as f32;
    let uv_center = ((uv_min as f32 + uv_max as f32) / 2.0).round();

    // Y plane: full resolution, use SIMD where available
    bgra_to_y_plane(
        bgra, y_plane, width, height, kr, kg, kb, y_scale, y_offset, y_min, y_max,
    );

    // UV plane: half resolution with 2x2 chroma subsampling
    bgra_to_uv_plane(
        bgra, uv_plane, width, height, kr, kg, kb, uv_scale, uv_center, uv_min, uv_max,
    );
}

/// Compute Y plane from BGRA. Dispatches to SIMD where available.
#[inline]
#[expect(
    clippy::too_many_arguments,
    reason = "BT.601/709 conversion coefficients and the studio-swing clamp bounds are\n              passed positionally so the SIMD and scalar kernels share one signature;\n              boxing them into a struct would add an indirection to a per-pixel hot path"
)]
fn bgra_to_y_plane(
    bgra: &[u8],
    y_plane: &mut [u8],
    width: usize,
    height: usize,
    kr: f32,
    kg: f32,
    kb: f32,
    y_scale: f32,
    y_offset: f32,
    y_min: u8,
    y_max: u8,
) {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 detected at runtime
            unsafe {
                bgra_to_y_plane_avx2(
                    bgra, y_plane, width, height, kr, kg, kb, y_scale, y_offset, y_min, y_max,
                );
            }
            return;
        }
    }

    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is always available on aarch64
        unsafe {
            bgra_to_y_plane_neon(
                bgra, y_plane, width, height, kr, kg, kb, y_scale, y_offset, y_min, y_max,
            );
        }
        return;
    }

    bgra_to_y_plane_scalar(
        bgra, y_plane, width, height, kr, kg, kb, y_scale, y_offset, y_min, y_max,
    );
}

/// Scalar Y plane computation
#[expect(
    clippy::too_many_arguments,
    reason = "BT.601/709 conversion coefficients and the studio-swing clamp bounds are\n              passed positionally so the SIMD and scalar kernels share one signature;\n              boxing them into a struct would add an indirection to a per-pixel hot path"
)]
fn bgra_to_y_plane_scalar(
    bgra: &[u8],
    y_plane: &mut [u8],
    width: usize,
    height: usize,
    kr: f32,
    kg: f32,
    kb: f32,
    y_scale: f32,
    y_offset: f32,
    y_min: u8,
    y_max: u8,
) {
    for y in 0..height {
        for x in 0..width {
            let src_idx = (y * width + x) * 4;
            let b = bgra[src_idx] as f32;
            let g = bgra[src_idx + 1] as f32;
            let r = bgra[src_idx + 2] as f32;

            let y_val = y_offset + y_scale * (kr * r + kg * g + kb * b) / 255.0;
            // Round-to-nearest, matching the SIMD paths' default rounding
            // (`_mm256_cvtps_epi32`/`vcvtnq_u32_f32`) so this scalar
            // fallback agrees with the vectorized output instead of
            // differing by truncation bias.
            y_plane[y * width + x] = y_val.clamp(y_min as f32, y_max as f32).round() as u8;
        }
    }
}

/// AVX2-optimized Y plane: processes 8 pixels per iteration
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[expect(
    clippy::too_many_arguments,
    reason = "BT.601/709 conversion coefficients and the studio-swing clamp bounds are\n              passed positionally so the SIMD and scalar kernels share one signature;\n              boxing them into a struct would add an indirection to a per-pixel hot path"
)]
unsafe fn bgra_to_y_plane_avx2(
    bgra: &[u8],
    y_plane: &mut [u8],
    width: usize,
    height: usize,
    kr: f32,
    kg: f32,
    kb: f32,
    y_scale: f32,
    y_offset: f32,
    y_min: u8,
    y_max: u8,
) {
    use std::arch::x86_64::{
        __m128i, _mm_packs_epi32, _mm_packus_epi16, _mm_storel_epi64, _mm256_add_ps,
        _mm256_castsi256_si128, _mm256_cvtps_epi32, _mm256_extracti128_si256, _mm256_fmadd_ps,
        _mm256_loadu_ps, _mm256_max_ps, _mm256_min_ps, _mm256_mul_ps, _mm256_set1_ps,
    };

    // SAFETY: caller guarantees AVX2 is available via is_x86_feature_detected!
    // All intrinsics operate on stack-local arrays with bounds-checked indices.
    unsafe {
        let scale_div = y_scale / 255.0;
        let vkr = _mm256_set1_ps(kr * scale_div);
        let vkg = _mm256_set1_ps(kg * scale_div);
        let vkb = _mm256_set1_ps(kb * scale_div);
        let voffset = _mm256_set1_ps(y_offset);
        let vmin = _mm256_set1_ps(y_min as f32);
        let vmax = _mm256_set1_ps(y_max as f32);

        let pixels_per_iter = 8;
        let total_pixels = width * height;
        let simd_end = total_pixels - (total_pixels % pixels_per_iter);

        for i in (0..simd_end).step_by(pixels_per_iter) {
            let base = i * 4;

            // Extract B, G, R channels from 8 BGRA pixels into separate float vectors
            let mut r_arr = [0f32; 8];
            let mut g_arr = [0f32; 8];
            let mut b_arr = [0f32; 8];
            for j in 0..8 {
                b_arr[j] = bgra[base + j * 4] as f32;
                g_arr[j] = bgra[base + j * 4 + 1] as f32;
                r_arr[j] = bgra[base + j * 4 + 2] as f32;
            }

            let vr = _mm256_loadu_ps(r_arr.as_ptr());
            let vg = _mm256_loadu_ps(g_arr.as_ptr());
            let vb = _mm256_loadu_ps(b_arr.as_ptr());

            // Y = offset + scale * (kr*R + kg*G + kb*B) / 255
            let mut vy = _mm256_mul_ps(vkr, vr);
            vy = _mm256_fmadd_ps(vkg, vg, vy);
            vy = _mm256_fmadd_ps(vkb, vb, vy);
            vy = _mm256_add_ps(vy, voffset);

            // Clamp
            vy = _mm256_max_ps(vy, vmin);
            vy = _mm256_min_ps(vy, vmax);

            // Convert to integer and store
            let yi = _mm256_cvtps_epi32(vy);

            // yi holds pixels [0,1,2,3] in the low 128-bit lane and [4,5,6,7]
            // in the high lane. `_mm256_packs_epi32`/`_mm256_packus_epi16`
            // pack *within* each 128-bit lane independently rather than
            // merging across lanes, so calling them on a single 256-bit
            // register (as the previous version did, passing `yi` as both
            // operands) self-duplicates each lane's 4 values instead of
            // combining 0-3 with 4-7 — pixels 4-7 were silently discarded
            // and overwritten with a second copy of 0-3 (same bug class as
            // `color_convert.rs`'s `bgra_to_yuv444_avx2_impl`, fixed there
            // the same way). Extracting each 128-bit lane first and packing
            // the pair with the 128-bit (non-lane-crossing) `_mm_packs_epi32`
            // merges pixels 0-3 and 4-7 correctly in one step.
            let yi_lo = _mm256_castsi256_si128(yi);
            let yi_hi = _mm256_extracti128_si256(yi, 1);
            let yi16 = _mm_packs_epi32(yi_lo, yi_hi);
            let yi8 = _mm_packus_epi16(yi16, yi16);

            let mut out_bytes = [0u8; 8];
            _mm_storel_epi64(out_bytes.as_mut_ptr() as *mut __m128i, yi8);
            y_plane[i..i + 8].copy_from_slice(&out_bytes);
        }

        // Handle remaining pixels with scalar
        for (i, y_out) in y_plane
            .iter_mut()
            .enumerate()
            .take(total_pixels)
            .skip(simd_end)
        {
            let base = i * 4;
            let b = bgra[base] as f32;
            let g = bgra[base + 1] as f32;
            let r = bgra[base + 2] as f32;
            let y_val = y_offset + (kr * r + kg * g + kb * b) * scale_div;
            // Round-to-nearest, matching the AVX2 main loop's default
            // rounding (`_mm256_cvtps_epi32`) so this remainder tail agrees.
            *y_out = y_val.clamp(y_min as f32, y_max as f32).round() as u8;
        }
    }
}

/// NEON-optimized Y plane: processes 8 pixels per iteration
#[cfg(target_arch = "aarch64")]
unsafe fn bgra_to_y_plane_neon(
    bgra: &[u8],
    y_plane: &mut [u8],
    width: usize,
    height: usize,
    kr: f32,
    kg: f32,
    kb: f32,
    y_scale: f32,
    y_offset: f32,
    y_min: u8,
    y_max: u8,
) {
    use std::arch::aarch64::*;

    // SAFETY: NEON is always available on aarch64. All intrinsics operate on
    // stack-local arrays with bounds-checked indices.
    unsafe {
        let scale_div = y_scale / 255.0;
        let vkr = vdupq_n_f32(kr * scale_div);
        let vkg = vdupq_n_f32(kg * scale_div);
        let vkb = vdupq_n_f32(kb * scale_div);
        let voffset = vdupq_n_f32(y_offset);
        let vmin = vdupq_n_f32(y_min as f32);
        let vmax = vdupq_n_f32(y_max as f32);

        let total_pixels = width * height;
        let simd_end = total_pixels - (total_pixels % 4);

        // Process 4 pixels at a time (NEON has 128-bit vectors = 4 floats)
        for i in (0..simd_end).step_by(4) {
            let base = i * 4;

            let mut r_arr = [0f32; 4];
            let mut g_arr = [0f32; 4];
            let mut b_arr = [0f32; 4];
            for j in 0..4 {
                b_arr[j] = bgra[base + j * 4] as f32;
                g_arr[j] = bgra[base + j * 4 + 1] as f32;
                r_arr[j] = bgra[base + j * 4 + 2] as f32;
            }

            let vr = vld1q_f32(r_arr.as_ptr());
            let vg = vld1q_f32(g_arr.as_ptr());
            let vb = vld1q_f32(b_arr.as_ptr());

            // Y = offset + kr*R + kg*G + kb*B (all pre-scaled)
            let mut vy = vfmaq_f32(voffset, vkr, vr);
            vy = vfmaq_f32(vy, vkg, vg);
            vy = vfmaq_f32(vy, vkb, vb);

            // Clamp
            vy = vmaxq_f32(vy, vmin);
            vy = vminq_f32(vy, vmax);

            // Convert to u32, narrow to u16, narrow to u8
            let yi32 = vcvtnq_u32_f32(vy);
            let yi16 = vmovn_u32(yi32);
            let yi8 = vmovn_u16(vcombine_u16(yi16, yi16));

            // Store 4 bytes
            vst1_lane_u32(
                y_plane[i..].as_mut_ptr() as *mut u32,
                vreinterpret_u32_u8(yi8),
                0,
            );
        }

        // Scalar remainder
        for i in simd_end..total_pixels {
            let base = i * 4;
            let b = bgra[base] as f32;
            let g = bgra[base + 1] as f32;
            let r = bgra[base + 2] as f32;
            let y_val = y_offset + (kr * r + kg * g + kb * b) * scale_div;
            // Round-to-nearest, matching the NEON main loop's default
            // rounding (`vcvtnq_u32_f32`) so this remainder tail agrees.
            y_plane[i] = y_val.clamp(y_min as f32, y_max as f32).round() as u8;
        }
    }
}

/// UV plane with 2x2 chroma subsampling (scalar, since the 2x2 averaging
/// pattern doesn't vectorize as cleanly and UV is 1/4 the size of Y)
#[expect(
    clippy::too_many_arguments,
    reason = "BT.601/709 conversion coefficients and the studio-swing clamp bounds are\n              passed positionally so the SIMD and scalar kernels share one signature;\n              boxing them into a struct would add an indirection to a per-pixel hot path"
)]
fn bgra_to_uv_plane(
    bgra: &[u8],
    uv_plane: &mut [u8],
    width: usize,
    height: usize,
    kr: f32,
    _kg: f32,
    kb: f32,
    uv_scale: f32,
    uv_center: f32,
    uv_min: u8,
    uv_max: u8,
) {
    let uv_width = width / 2;

    for y in 0..height / 2 {
        for x in 0..uv_width {
            // Average 2x2 block for chroma subsampling
            let mut b_sum = 0f32;
            let mut g_sum = 0f32;
            let mut r_sum = 0f32;

            for dy in 0..2 {
                for dx in 0..2 {
                    let src_idx = ((y * 2 + dy) * width + (x * 2 + dx)) * 4;
                    b_sum += bgra[src_idx] as f32;
                    g_sum += bgra[src_idx + 1] as f32;
                    r_sum += bgra[src_idx + 2] as f32;
                }
            }

            let b = b_sum / 4.0;
            let g = g_sum / 4.0;
            let r = r_sum / 4.0;

            // Normalized luma for chroma offset calculation
            let y_norm = (kr * r + (1.0 - kr - kb) * g + kb * b) / 255.0;

            // Cb = (B' - Y') / (2 * (1 - Kb)), Cr = (R' - Y') / (2 * (1 - Kr))
            let u_val = uv_center + (uv_scale / 2.0) * (b / 255.0 - y_norm) / (1.0 - kb);
            let v_val = uv_center + (uv_scale / 2.0) * (r / 255.0 - y_norm) / (1.0 - kr);

            let uv_idx = (y * uv_width + x) * 2;
            uv_plane[uv_idx] = u_val.clamp(uv_min as f32, uv_max as f32) as u8;
            uv_plane[uv_idx + 1] = v_val.clamp(uv_min as f32, uv_max as f32) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_y_plane_dispatch_matches_scalar_per_pixel() {
        // Solid-color fixtures (as in test_bgra_to_nv12 below) can't catch a
        // pixel-duplication bug: duplicating an identical value is
        // indistinguishable from computing it correctly. This is exactly
        // the blind spot that let the AVX2 Y-plane pack bug (pixels 4-7 of
        // every 8-wide group discarded and overwritten with a second copy
        // of 0-3) go undetected. Use a distinct value per pixel instead, so
        // any duplication or misordering shows up as a mismatch.
        let width = 16; // two full 8-pixel AVX2 groups
        let height = 1;
        let mut bgra = vec![0u8; width * height * 4];
        for i in 0..width {
            let base = i * 4;
            bgra[base] = ((i * 7) % 256) as u8; // B
            bgra[base + 1] = ((i * 13) % 256) as u8; // G
            bgra[base + 2] = ((i * 19) % 256) as u8; // R
            bgra[base + 3] = 255;
        }

        let config = ColorSpaceConfig::BT709_FULL;
        let (kr, kg, kb) = config.matrix.luma_coefficients();
        let (y_min, y_max) = config.range.y_range();
        let y_scale = (y_max - y_min) as f32;
        let y_offset = y_min as f32;

        let mut dispatched = vec![0u8; width * height];
        bgra_to_y_plane(
            &bgra,
            &mut dispatched,
            width,
            height,
            kr,
            kg,
            kb,
            y_scale,
            y_offset,
            y_min,
            y_max,
        );

        let mut scalar = vec![0u8; width * height];
        bgra_to_y_plane_scalar(
            &bgra,
            &mut scalar,
            width,
            height,
            kr,
            kg,
            kb,
            y_scale,
            y_offset,
            y_min,
            y_max,
        );

        assert_eq!(
            dispatched, scalar,
            "SIMD-dispatched Y-plane output must match the scalar reference for every pixel"
        );
    }

    #[test]
    fn test_bgra_to_nv12() {
        // Create simple 4x4 test image (red)
        let bgra = vec![
            0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0,
            255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
            255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255,
        ];

        // Test with BT.709 limited range
        let config = ColorSpaceConfig::BT709_LIMITED;
        let nv12 = bgra_to_nv12(&bgra, 4, 4, &config);

        // Y plane should be 16 bytes, UV plane should be 8 bytes
        assert_eq!(nv12.len(), 24);

        // Red in BT.709 limited range: Y approx 63 (Kr*255 scaled to 16-235)
        for &y in &nv12[0..16] {
            assert!(
                (50..=100).contains(&y),
                "Y value {y} out of range for red in BT.709"
            );
        }
    }

    #[test]
    fn test_bgra_to_nv12_different_color_spaces() {
        // Create simple 4x4 test image (green)
        let bgra = vec![
            0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255,
            0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255,
            0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255,
        ];

        // BT.709: Kg = 0.7152, so green is brightest
        let bt709 = ColorSpaceConfig::BT709_LIMITED;
        let nv12_709 = bgra_to_nv12(&bgra, 4, 4, &bt709);

        // BT.601: Kg = 0.587, so green is still bright but different
        let bt601 = ColorSpaceConfig::BT601_LIMITED;
        let nv12_601 = bgra_to_nv12(&bgra, 4, 4, &bt601);

        // Both should have high Y values for green
        assert!(nv12_709[0] > 150, "BT.709 green Y should be high");
        assert!(nv12_601[0] > 130, "BT.601 green Y should be high");

        // BT.709 should have higher Y for green due to higher Kg coefficient
        assert!(
            nv12_709[0] > nv12_601[0],
            "BT.709 should have higher Y for green than BT.601: {} vs {}",
            nv12_709[0],
            nv12_601[0]
        );
    }

    #[test]
    fn test_nv12_size() {
        // Verify NV12 output size for various resolutions
        let bgra_1080 = vec![128u8; 1920 * 1080 * 4];
        let config = ColorSpaceConfig::BT709_LIMITED;
        let nv12 = bgra_to_nv12(&bgra_1080, 1920, 1080, &config);

        let expected_y = 1920 * 1080;
        let expected_uv = (1920 / 2) * (1080 / 2) * 2;
        assert_eq!(nv12.len(), expected_y + expected_uv);
    }

    /// Solid-colour frame, BGRA byte order.
    fn solid(width: usize, height: usize, r: u8, g: u8, b: u8) -> Vec<u8> {
        std::iter::repeat_n([b, g, r, 255], width * height)
            .flatten()
            .collect()
    }

    #[test]
    fn full_range_bt709_spans_the_whole_byte_range() {
        // The defect this pins: NVENC used to convert ARGB itself, limited-range, so black
        // came out as 16 and white as 235 while the stream said full range. MS-RDPEGFX
        // 3.3.8.3.1 wants full-range BT.709, where black is Y 0 and white is Y 255.
        let cfg = ColorSpaceConfig::BT709_FULL;
        let black = bgra_to_nv12(&solid(4, 4, 0, 0, 0), 4, 4, &cfg);
        let white = bgra_to_nv12(&solid(4, 4, 255, 255, 255), 4, 4, &cfg);
        let grey = bgra_to_nv12(&solid(4, 4, 128, 128, 128), 4, 4, &cfg);
        assert!(
            black[..16].iter().all(|&y| y == 0),
            "black Y {:?}",
            &black[..4]
        );
        assert!(
            white[..16].iter().all(|&y| y == 255),
            "white Y {:?}",
            &white[..4]
        );
        assert!(
            grey[..16].iter().all(|&y| y == 128),
            "grey Y {:?}",
            &grey[..4]
        );
        for plane in [&black, &white, &grey] {
            assert!(
                plane[16..].iter().all(|&c| (127..=128).contains(&c)),
                "neutral colours must sit at the chroma centre: {:?}",
                &plane[16..]
            );
        }
    }

    #[test]
    fn full_range_bt709_primaries_match_the_spec_matrix() {
        let cfg = ColorSpaceConfig::BT709_FULL;
        // (colour, expected Y, expected Cb, expected Cr) from the BT.709 matrix, full range.
        for ((r, g, b), (ey, ecb, ecr)) in [
            ((255, 0, 0), (54, 99, 255)),
            ((0, 255, 0), (182, 30, 12)),
            ((0, 0, 255), (18, 255, 116)),
        ] {
            let nv12 = bgra_to_nv12(&solid(4, 4, r, g, b), 4, 4, &cfg);
            let (y, cb, cr) = (nv12[0], nv12[16], nv12[17]);
            for (got, want, what) in [(y, ey, "Y"), (cb, ecb, "Cb"), (cr, ecr, "Cr")] {
                assert!(
                    (i32::from(got) - want).abs() <= 1,
                    "({r},{g},{b}) {what}: got {got}, want {want}"
                );
            }
        }
    }

    #[test]
    fn every_hardware_backend_signals_what_it_converts() {
        // The value the backends declare in the VUI and hand to bgra_to_nv12 is full-range
        // BT.709: the range flag is set and the luma matrix is BT.709.
        let cfg = ColorSpaceConfig::BT709_FULL;
        assert_eq!(cfg.range.vui_flag(), 1);
        assert_eq!(cfg.vui_full_range_flag(), 1);
        let (kr, kg, kb) = cfg.matrix.luma_coefficients();
        assert!(
            (kr - 0.2126).abs() < 1e-4 && (kg - 0.7152).abs() < 1e-4 && (kb - 0.0722).abs() < 1e-4
        );
    }

    #[test]
    fn nv12_into_a_stale_buffer_matches_a_fresh_conversion() {
        for config in [
            ColorSpaceConfig::BT709_FULL,
            ColorSpaceConfig::BT709_LIMITED,
        ] {
            for (width, height) in [
                (1280usize, 800usize),
                (1920, 1088),
                (70, 34),
                (34, 2),
                (2, 2),
            ] {
                let bgra: Vec<u8> = (0..width * height * 4)
                    .map(|i| (i.wrapping_mul(31) ^ (i >> 3)) as u8)
                    .collect();
                let fresh = bgra_to_nv12(&bgra, width, height, &config);

                // A kept buffer that is larger, smaller, and the same size, full of stale bytes.
                for kept_len in [fresh.len() + 64, 1, fresh.len()] {
                    let mut kept = vec![0xAA; kept_len];
                    bgra_to_nv12_into(&bgra, width, height, &config, &mut kept);
                    assert!(
                        kept == fresh,
                        "{width}x{height} from {kept_len} stale bytes"
                    );
                }
            }
        }
    }
}
