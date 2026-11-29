//! YUV444 to dual YUV420 packing for AVC444
//!
//! Implements the MS-RDPEGFX macroblock-level packing algorithm for encoding
//! YUV444 (4:4:4 chroma) content using two standard YUV420 H.264 streams.
//!
//! # The Core Algorithm
//!
//! AVC444 achieves full 4:4:4 chroma by splitting YUV444 into two YUV420 streams:
//!
//! 1. **Main View (Stream 1)**: Standard YUV420 encoding
//!    - Y plane: Full luma (unchanged)
//!    - U plane: 2×2 box filter subsampled from U444
//!    - V plane: 2×2 box filter subsampled from V444
//!
//! 2. **Auxiliary View (Stream 2)**: Residual chroma as "fake" luma
//!    - Y plane: Missing U444 samples (the 75% discarded by 4:2:0)
//!    - U plane: Missing V444 samples
//!    - V plane: Neutral (128) for encoder stability
//!
//! # Client Reconstruction
//!
//! The client combines both streams to reconstruct full YUV444:
//! - Even pixel positions: Use main view chroma (subsampled)
//! - Odd pixel positions: Use auxiliary view "luma" as chroma
//!
//! # MS-RDPEGFX Reference
//!
//! See MS-RDPEGFX Section 3.3.8.3.2 and Figure 7 for the specification.

use super::color_convert::{ColorMatrix, Yuv444Frame, subsample_chroma_420_into};

/// YUV420 frame (4:2:0 chroma subsampling)
///
/// Standard H.264-compatible frame format where chroma planes are
/// half the resolution of luma in both dimensions.
#[derive(Debug, Clone)]
pub struct Yuv420Frame {
    /// Luma plane (width × height)
    pub y: Vec<u8>,
    /// Chroma U (Cb) plane (width/2 × height/2)
    pub u: Vec<u8>,
    /// Chroma V (Cr) plane (width/2 × height/2)
    pub v: Vec<u8>,
    /// Frame width in pixels
    pub width: usize,
    /// Frame height in pixels
    pub height: usize,
}

impl Yuv420Frame {
    pub fn new(width: usize, height: usize) -> Self {
        let y_size = width * height;
        let uv_size = (width / 2) * (height / 2);
        Self {
            y: vec![0u8; y_size],
            u: vec![128u8; uv_size],
            v: vec![128u8; uv_size],
            width,
            height,
        }
    }

    #[inline]
    pub fn total_size(&self) -> usize {
        self.y.len() + self.u.len() + self.v.len()
    }

    /// Convert YUV420 back to BGRA for feeding to OpenH264
    ///
    /// OpenH264's `YUVBuffer::from_bgra8_source()` expects BGRA input and does
    /// its own YUV420 conversion internally. Since we've already computed
    /// YUV420, we must convert back to BGRA.
    ///
    /// Uses BT.709 inverse matrix for HD content.
    pub fn to_bgra(&self) -> Vec<u8> {
        self.to_bgra_with_matrix(ColorMatrix::BT709)
    }

    /// Convert YUV420 back to BGRA with specified color matrix
    pub fn to_bgra_with_matrix(&self, matrix: ColorMatrix) -> Vec<u8> {
        let pixel_count = self.width * self.height;
        let mut bgra = vec![0u8; pixel_count * 4];

        // Get inverse matrix coefficients
        // Note: OpenH264 uses BT.601 matrix with limited range, so same inverse coefficients
        let (rv, gu, gv, bu) = match matrix {
            ColorMatrix::BT601 | ColorMatrix::OpenH264 => (1.402, -0.344136, -0.714136, 1.772),
            ColorMatrix::BT709 => (1.5748, -0.1873, -0.4681, 1.8556),
        };

        let chroma_width = self.width / 2;

        for y in 0..self.height {
            for x in 0..self.width {
                let y_val = self.y[y * self.width + x] as f32;

                // Chroma is subsampled - same value for 2×2 luma block
                let chroma_idx = (y / 2) * chroma_width + (x / 2);
                let u_val = self.u[chroma_idx] as f32 - 128.0;
                let v_val = self.v[chroma_idx] as f32 - 128.0;

                // YUV to RGB conversion
                let r = (y_val + rv * v_val).clamp(0.0, 255.0);
                let g = (y_val + gu * u_val + gv * v_val).clamp(0.0, 255.0);
                let b = (y_val + bu * u_val).clamp(0.0, 255.0);

                let idx = (y * self.width + x) * 4;
                bgra[idx] = b as u8; // B
                bgra[idx + 1] = g as u8; // G
                bgra[idx + 2] = r as u8; // R
                bgra[idx + 3] = 255; // A (opaque)
            }
        }

        bgra
    }

    /// Create YUV buffer compatible with OpenH264 encoding
    ///
    /// Returns the planes in I420 order: Y, U, V with correct strides.
    pub fn to_i420_planes(&self) -> (&[u8], &[u8], &[u8], usize, usize) {
        let y_stride = self.width;
        let uv_stride = self.width / 2;
        (&self.y, &self.u, &self.v, y_stride, uv_stride)
    }

    // === OpenH264 YUVSource-compatible interface ===
    // These methods match the openh264::formats::YUVSource trait signature,
    // allowing direct use with YUVSlices without double-conversion.

    #[inline]
    pub fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// For planar YUV420, Y stride = width, U/V stride = width/2
    #[inline]
    pub fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }

    #[inline]
    pub fn y_plane(&self) -> &[u8] {
        &self.y
    }

    #[inline]
    pub fn u_plane(&self) -> &[u8] {
        &self.u
    }

    #[inline]
    pub fn v_plane(&self) -> &[u8] {
        &self.v
    }

    /// Checks that:
    /// - Dimensions are even (required for YUV420)
    /// - Plane sizes match expected dimensions
    /// - Strides are valid
    pub fn validate_for_encoding(&self) -> Result<(), String> {
        if !self.width.is_multiple_of(2) {
            return Err(format!("Width {} must be even for YUV420", self.width));
        }
        if !self.height.is_multiple_of(2) {
            return Err(format!("Height {} must be even for YUV420", self.height));
        }

        let expected_y = self.width * self.height;
        if self.y.len() != expected_y {
            return Err(format!(
                "Y plane size {} doesn't match expected {}",
                self.y.len(),
                expected_y
            ));
        }

        let expected_uv = (self.width / 2) * (self.height / 2);
        if self.u.len() != expected_uv {
            return Err(format!(
                "U plane size {} doesn't match expected {}",
                self.u.len(),
                expected_uv
            ));
        }
        if self.v.len() != expected_uv {
            return Err(format!(
                "V plane size {} doesn't match expected {}",
                self.v.len(),
                expected_uv
            ));
        }

        Ok(())
    }
}

/// Create main YUV420 view (full luma + subsampled chroma)
///
/// This is the "luma view" or "Stream 1" in AVC444 terminology.
///
/// # Algorithm
///
/// - **Y plane**: Direct copy from YUV444 Y (no modification)
/// - **U plane**: 2×2 box filter subsample from YUV444 U
/// - **V plane**: 2×2 box filter subsample from YUV444 V
///
pub fn pack_main_view(yuv444: &Yuv444Frame) -> Yuv420Frame {
    let mut main = Yuv420Frame::new(0, 0);
    pack_main_view_into(yuv444, &mut main);
    main
}

/// [`pack_main_view`] into a frame the caller keeps between calls, so that packing a frame
/// allocates nothing. All three planes are written in full.
pub fn pack_main_view_into(yuv444: &Yuv444Frame, main: &mut Yuv420Frame) {
    let width = yuv444.width;
    let height = yuv444.height;

    // Y plane: Copy full luma (no subsampling)
    main.y.clear();
    main.y.extend_from_slice(&yuv444.y);

    // U and V planes: 2×2 box filter subsample
    subsample_chroma_420_into(&yuv444.u, width, height, &mut main.u);
    subsample_chroma_420_into(&yuv444.v, width, height, &mut main.v);

    // NOTE: We don't pad chroma planes here because openh264 does its own
    // macroblock alignment internally. Padding breaks openh264-rs buffer validation.

    main.width = width;
    main.height = height;
}

/// Create auxiliary YUV420 view (residual chroma data)
///
/// This is the "chroma view" or "Stream 2" in AVC444 terminology.
///
/// # The Core Trick
///
/// Standard 4:2:0 subsampling keeps only 25% of chroma samples (one per 2×2 block).
/// The auxiliary view captures the other 75% by encoding chroma as "fake luma".
///
/// # Spec-Compliant Packing (MS-RDPEGFX Section 3.3.8.3.2)
///
/// For each pixel position (x, y):
/// - **Even positions** (x % 2 == 0 AND y % 2 == 0): Already in main view
/// - **Odd positions** (any other case): Packed into auxiliary view
///
/// The auxiliary frame structure:
/// - **Y plane**: U444 samples at odd positions
/// - **U plane**: V444 samples at odd positions (subsampled)
/// - **V plane**: Neutral (128) for encoder stability
///
pub fn pack_auxiliary_view(yuv444: &Yuv444Frame) -> Yuv420Frame {
    // TESTING: Row-level macroblock packing WITH all-keyframes encoder
    // This will tell us if the packing is correct but P-frame prediction is the issue
    pack_auxiliary_view_spec_compliant(yuv444)

    // Other variants for testing:
    // pack_auxiliary_view_minimal(yuv444)         // All 128s (breaks colors completely)
    // pack_auxiliary_view_simplified(yuv444)      // Pixel-level (also shows lavender)
}

/// Minimal auxiliary view for diagnostic testing
///
/// Returns an auxiliary view with ALL planes set to neutral (128).
/// This effectively disables the auxiliary chroma contribution, making
/// AVC444 behave like AVC420 (reduced color quality but should be corruption-free).
///
/// **Purpose**: Isolate whether corruption is caused by auxiliary view packing.
#[expect(dead_code, reason = "diagnostic tool for AVC444 corruption debugging")]
fn pack_auxiliary_view_minimal(yuv444: &Yuv444Frame) -> Yuv420Frame {
    let width = yuv444.width;
    let height = yuv444.height;

    // All neutral gray (128)
    let y_size = width * height;
    let uv_size = (width / 2) * (height / 2);

    Yuv420Frame {
        y: vec![128u8; y_size],
        u: vec![128u8; uv_size],
        v: vec![128u8; uv_size],
        width,
        height,
    }
}

/// Spec-compliant auxiliary view packing (MS-RDPEGFX Section 3.3.8.3.2)
///
/// Implements the row-level macroblock structure defined in the MS-RDPEGFX specification.
///
/// # Macroblock Structure (16-row alignment)
///
/// The auxiliary Y plane is organized in 16-row macroblocks:
/// - Rows 0-7 of each macroblock: U444 odd rows (1, 3, 5, 7, 9, 11, 13, 15, ...)
/// - Rows 8-15 of each macroblock: V444 odd rows (1, 3, 5, 7, 9, 11, 13, 15, ...)
/// - Pattern repeats every 16 rows for multi-macroblock frames
///
/// Each row is copied ENTIRELY from the source U444/V444 (all columns, not just odd pixels).
/// This row-level structure ensures temporal consistency for H.264 P-frame inter-prediction.
///
/// # Client Reconstruction
///
/// The decoder (FreeRDP, Windows RDP) reads entire rows from auxiliary Y and writes
/// them to U444/V444 odd rows. The row-based structure (not pixel-based) is critical
/// for matching client expectations.
///
/// # Temporal Consistency
///
/// Direct row copying (no interpolation) ensures that static content produces identical
/// auxiliary frames across time, resulting in zero P-frame residuals and no artifacts.
///
/// # References
///
/// - MS-RDPEGFX Section 3.3.8.3.2 (B4/B5 blocks)
/// - FreeRDP: general_YUV444SplitToYUV420 in prim_YUV.c
/// - Microsoft Research: "Tunneling High-Resolution Color Content" (Wu et al., 2013)
fn pack_auxiliary_view_spec_compliant(yuv444: &Yuv444Frame) -> Yuv420Frame {
    let mut aux = Yuv420Frame::new(0, 0);
    pack_auxiliary_view_into(yuv444, &mut aux);
    aux
}

/// The spec-compliant auxiliary view (see `pack_auxiliary_view_spec_compliant`) into a frame the
/// caller keeps between calls, so that packing a frame allocates nothing.
///
/// Every byte of the three planes is written: a row of the Y plane either takes a source row or,
/// when its source row lies beyond the picture, the neutral value. What the frame held before
/// doesn't matter.
pub fn pack_auxiliary_view_into(yuv444: &Yuv444Frame, aux: &mut Yuv420Frame) {
    let width = yuv444.width;
    let height = yuv444.height;

    // The auxiliary frame is laid out in 16-row macroblocks, and the plane handed to the
    // encoder is its first `height` rows. Rows past that are padding nobody reads, so they
    // aren't built.
    resize_plane(&mut aux.y, height * width);
    let aux_y = &mut aux.y;

    // B4 and B5 blocks: Pack odd rows from U444 and V444
    //
    // MS-RDPEGFX Section 3.3.8.3.2 macroblock structure:
    // - Auxiliary row 0: U444 row 1 (entire row)
    // - Auxiliary row 1: U444 row 3
    // - ...
    // - Auxiliary row 7: U444 row 15
    // - Auxiliary row 8: V444 row 1 (switches to V444)
    // - Auxiliary row 9: V444 row 3
    // - ...
    // - Auxiliary row 15: V444 row 15
    // - Auxiliary row 16: U444 row 17 (pattern repeats)

    let mut u_row_counter = 0; // Tracks which U444 odd row to pack next
    let mut v_row_counter = 0; // Tracks which V444 odd row to pack next

    for aux_row in 0..height {
        let macroblock_row = aux_row % 16;
        let aux_start = aux_row * width;

        if macroblock_row < 8 {
            // Rows 0-7 of macroblock: Pack from U444 odd rows
            let source_row = 2 * u_row_counter + 1;
            u_row_counter += 1;

            // A row whose source lies beyond the frame is neutral (128)
            if source_row >= height {
                aux_y[aux_start..aux_start + width].fill(128);
                continue;
            }

            // Copy ENTIRE row from U444 (all columns: even and odd!)
            let src_start = source_row * width;
            aux_y[aux_start..aux_start + width]
                .copy_from_slice(&yuv444.u[src_start..src_start + width]);
        } else {
            // Rows 8-15 of macroblock: Pack from V444 odd rows
            let source_row = 2 * v_row_counter + 1;
            v_row_counter += 1;

            // A row whose source lies beyond the frame is neutral (128)
            if source_row >= height {
                aux_y[aux_start..aux_start + width].fill(128);
                continue;
            }

            // Copy ENTIRE row from V444 (all columns: even and odd!)
            let src_start = source_row * width;
            aux_y[aux_start..aux_start + width]
                .copy_from_slice(&yuv444.v[src_start..src_start + width]);
        }
    }

    // B6 and B7 blocks: Pack chroma from odd columns at even rows
    //
    // MS-RDPEGFX Section 3.3.8.3.2 B6/B7 blocks:
    // - Auxiliary U/V planes are standard YUV420 chroma (halfWidth × halfHeight)
    // - Sample from U444/V444 at positions: (2x+1, 2y) - odd column, even row
    //
    // This captures the chroma values not included in the main view's subsampling.
    let chroma_width = width / 2;
    let chroma_height = height / 2;

    // CRITICAL FIX: Don't pad aux_u/aux_v!
    // Previous code padded to 8x8 boundaries but told encoder unpadded stride.
    // This stride mismatch caused encoder to read wrong memory regions.
    // Let OpenH264 handle any padding it needs internally.

    // Both planes are written in full by the loop below.
    resize_plane(&mut aux.u, chroma_width * chroma_height);
    resize_plane(&mut aux.v, chroma_width * chroma_height);
    let (aux_u, aux_v) = (&mut aux.u, &mut aux.v);

    // Fill actual data with UNPADDED stride (matches what we tell encoder)
    for cy in 0..chroma_height {
        let y = cy * 2; // Even row in source (0, 2, 4, 6, ...)

        for cx in 0..chroma_width {
            let x = cx * 2 + 1; // Odd column in source (1, 3, 5, 7, ...)
            let idx = y * width + x;

            // Write to buffer with UNPADDED stride (matches strides() return value)
            let out_idx = cy * chroma_width + cx; // ← Use chroma_width, not padded!

            // B6: Sample U444 at (odd_col, even_row)
            aux_u[out_idx] = yuv444.u[idx];

            // B7: Sample V444 at (odd_col, even_row)
            aux_v[out_idx] = yuv444.v[idx];
        }
    }

    // The planes' sizes match what the encoder is told: Y is height * width, and U and V are
    // chroma_width * chroma_height (width/2 * height/2).
    aux.width = width;
    aux.height = height;
}

/// Set a plane to `len` bytes, keeping its memory when the length is unchanged. The caller
/// writes every byte, so the contents are left as they are.
fn resize_plane(plane: &mut Vec<u8>, len: usize) {
    if plane.len() != len {
        plane.clear();
        plane.resize(len, 0);
    }
}

/// Historical: Old pixel-level packing approach (REMOVED - caused P-frame corruption)
///
/// This was the original implementation that used pixel-level odd/even filtering
/// with interpolation at even positions. It caused lavender corruption in P-frames
/// due to frame-dependent interpolated values creating artificial temporal changes.
///
/// Replaced with row-level macroblock packing (2025-12-27) to match MS-RDPEGFX spec
/// and eliminate P-frame artifacts. See docs/AVC444-COMPREHENSIVE-RESEARCH-AND-FIX-2025-12-27.md
///
/// Alternative simplified packing for debugging/testing
///
/// Uses a simpler pixel extraction pattern that may not match the spec
/// exactly but is easier to debug.
#[expect(dead_code, reason = "alternative packing for debugging AVC444 issues")]
pub(super) fn pack_auxiliary_view_simplified(yuv444: &Yuv444Frame) -> Yuv420Frame {
    let width = yuv444.width;
    let height = yuv444.height;

    // Y plane: All U444 values at odd positions, 128 at even
    let mut aux_y = Vec::with_capacity(width * height);

    for y in 0..height {
        for x in 0..width {
            let idx = y * width + x;
            if x % 2 == 1 || y % 2 == 1 {
                aux_y.push(yuv444.u[idx]);
            } else {
                aux_y.push(128); // Neutral
            }
        }
    }

    // U plane: Just take one V sample per 2×2 block
    let chroma_width = width / 2;
    let chroma_height = height / 2;
    let mut aux_u = Vec::with_capacity(chroma_width * chroma_height);

    for y in (0..height).step_by(2) {
        for x in (0..width).step_by(2) {
            // Take the (x+1, y+1) sample (diagonal)
            let idx = (y + 1) * width + (x + 1);
            aux_u.push(yuv444.v[idx]);
        }
    }

    // V plane: Neutral
    let aux_v = vec![128u8; chroma_width * chroma_height];

    Yuv420Frame {
        y: aux_y,
        u: aux_u,
        v: aux_v,
        width,
        height,
    }
}

pub fn pack_dual_views(yuv444: &Yuv444Frame) -> (Yuv420Frame, Yuv420Frame) {
    let main_view = pack_main_view(yuv444);
    let aux_view = pack_auxiliary_view(yuv444);
    (main_view, aux_view)
}

/// [`pack_dual_views`] into two frames the caller keeps between calls.
pub fn pack_dual_views_into(yuv444: &Yuv444Frame, main: &mut Yuv420Frame, aux: &mut Yuv420Frame) {
    pack_main_view_into(yuv444, main);
    pack_auxiliary_view_into(yuv444, aux);
}

/// Validate that a YUV444 frame has valid dimensions for AVC444 encoding
///
/// Returns true if dimensions are even (required for 4:2:0 subsampling).
#[inline]
pub fn validate_dimensions(width: usize, height: usize) -> bool {
    width.is_multiple_of(2) && height.is_multiple_of(2) && width > 0 && height > 0
}

/// Align dimension to 16-pixel boundary (macroblock alignment)
///
/// H.264 encoding works with 16×16 macroblocks, so dimensions should
/// be aligned for optimal encoding.
#[inline]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used when macroblock-aligned encoding is needed")
)]
pub(super) fn align_to_16(dim: usize) -> usize {
    (dim + 15) & !15
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_yuv444(width: usize, height: usize) -> Yuv444Frame {
        let size = width * height;
        let mut y = vec![128u8; size];
        let mut u = vec![128u8; size];
        let mut v = vec![128u8; size];

        // Create a gradient pattern for testing
        for row in 0..height {
            for col in 0..width {
                let idx = row * width + col;
                y[idx] = ((col * 255) / width) as u8;
                u[idx] = ((row * 255) / height) as u8;
                v[idx] = (((col + row) * 255) / (width + height)) as u8;
            }
        }

        Yuv444Frame {
            y,
            u,
            v,
            width,
            height,
        }
    }

    #[test]
    fn test_pack_main_view_dimensions() {
        let yuv444 = create_test_yuv444(1920, 1080);
        let main = pack_main_view(&yuv444);

        // Y plane: full resolution
        assert_eq!(main.y.len(), 1920 * 1080);
        assert_eq!(main.width, 1920);
        assert_eq!(main.height, 1080);

        // U/V planes: half resolution in each dimension (no padding for main view)
        // openh264 handles macroblock alignment internally
        assert_eq!(main.u.len(), 960 * 540);
        assert_eq!(main.v.len(), 960 * 540);
    }

    #[test]
    fn test_pack_main_view_luma_unchanged() {
        let yuv444 = create_test_yuv444(64, 64);
        let main = pack_main_view(&yuv444);

        // Luma should be identical to source
        assert_eq!(main.y, yuv444.y);
    }

    #[test]
    fn test_pack_auxiliary_view_dimensions() {
        let yuv444 = create_test_yuv444(1920, 1080);
        let aux = pack_auxiliary_view(&yuv444);

        // Y plane: full resolution (contains U444 data)
        assert_eq!(aux.y.len(), 1920 * 1080);
        assert_eq!(aux.width, 1920);
        assert_eq!(aux.height, 1080);

        // U/V planes: half resolution
        assert_eq!(aux.u.len(), 960 * 540);
        assert_eq!(aux.v.len(), 960 * 540);
    }

    #[test]
    fn test_auxiliary_view_row_macroblock_structure() {
        // Spec-compliant auxiliary view uses row-level macroblock structure,
        // not pixel-level packing. This test verifies the row structure.
        let yuv444 = create_test_yuv444(64, 64);
        let aux = pack_auxiliary_view(&yuv444);

        // Auxiliary Y contains:
        // - Rows 0-7 of macroblock: U444 odd rows (1, 3, 5, 7, ...)
        // - Rows 8-15 of macroblock: V444 odd rows (1, 3, 5, 7, ...)

        // Verify first macroblock structure (64x64 has 4 macroblocks vertically)
        // Row 0 of aux should be row 1 of U444
        for x in 0..64 {
            let aux_idx = x; // Row 0
            let u444_idx = 64 + x; // Row 1 of U444 (odd row)
            assert_eq!(
                aux.y[aux_idx], yuv444.u[u444_idx],
                "Auxiliary Y row 0 should be U444 row 1"
            );
        }

        // Row 8 of aux should be row 1 of V444
        for x in 0..64 {
            let aux_idx = 8 * 64 + x; // Row 8
            let v444_idx = 64 + x; // Row 1 of V444 (odd row)
            assert_eq!(
                aux.y[aux_idx], yuv444.v[v444_idx],
                "Auxiliary Y row 8 should be V444 row 1"
            );
        }
    }

    #[test]
    fn test_pack_dual_views() {
        let yuv444 = create_test_yuv444(320, 240);
        let (main, aux) = pack_dual_views(&yuv444);

        assert_eq!(main.width, 320);
        assert_eq!(main.height, 240);
        assert_eq!(aux.width, 320);
        assert_eq!(aux.height, 240);
    }

    #[test]
    fn test_yuv420_to_bgra_black() {
        let yuv420 = Yuv420Frame {
            y: vec![0; 4],   // 2×2 black
            u: vec![128; 1], // 1×1 neutral chroma
            v: vec![128; 1],
            width: 2,
            height: 2,
        };

        let bgra = yuv420.to_bgra();

        assert_eq!(bgra.len(), 4 * 4); // 4 pixels × 4 bytes

        // All pixels should be black (B=0, G=0, R=0, A=255)
        for i in 0..4 {
            assert_eq!(bgra[i * 4], 0, "Pixel {i} B should be 0");
            assert_eq!(bgra[i * 4 + 1], 0, "Pixel {i} G should be 0");
            assert_eq!(bgra[i * 4 + 2], 0, "Pixel {i} R should be 0");
            assert_eq!(bgra[i * 4 + 3], 255, "Pixel {i} A should be 255");
        }
    }

    #[test]
    fn test_yuv420_to_bgra_white() {
        let yuv420 = Yuv420Frame {
            y: vec![255; 4], // 2×2 white
            u: vec![128; 1], // 1×1 neutral chroma
            v: vec![128; 1],
            width: 2,
            height: 2,
        };

        let bgra = yuv420.to_bgra();

        // All pixels should be white (B=255, G=255, R=255, A=255)
        for i in 0..4 {
            assert_eq!(bgra[i * 4], 255, "Pixel {i} B should be 255");
            assert_eq!(bgra[i * 4 + 1], 255, "Pixel {i} G should be 255");
            assert_eq!(bgra[i * 4 + 2], 255, "Pixel {i} R should be 255");
            assert_eq!(bgra[i * 4 + 3], 255, "Pixel {i} A should be 255");
        }
    }

    #[test]
    fn test_validate_dimensions() {
        assert!(validate_dimensions(1920, 1080));
        assert!(validate_dimensions(1280, 720));
        assert!(validate_dimensions(2, 2));

        assert!(!validate_dimensions(1921, 1080)); // Odd width
        assert!(!validate_dimensions(1920, 1081)); // Odd height
        assert!(!validate_dimensions(0, 100)); // Zero width
        assert!(!validate_dimensions(100, 0)); // Zero height
    }

    #[test]
    fn test_align_to_16() {
        assert_eq!(align_to_16(1920), 1920); // Already aligned
        assert_eq!(align_to_16(1080), 1088); // Needs padding
        assert_eq!(align_to_16(800), 800); // Already aligned
        assert_eq!(align_to_16(600), 608); // Needs padding
        assert_eq!(align_to_16(1), 16);
        assert_eq!(align_to_16(15), 16);
        assert_eq!(align_to_16(16), 16);
        assert_eq!(align_to_16(17), 32);
    }

    #[test]
    fn test_yuv420_frame_new() {
        let frame = Yuv420Frame::new(1920, 1080);

        assert_eq!(frame.width, 1920);
        assert_eq!(frame.height, 1080);
        assert_eq!(frame.y.len(), 1920 * 1080);
        assert_eq!(frame.u.len(), 960 * 540);
        assert_eq!(frame.v.len(), 960 * 540);

        // Y should be 0, U/V should be 128 (neutral)
        assert!(frame.y.iter().all(|&v| v == 0));
        assert!(frame.u.iter().all(|&v| v == 128));
        assert!(frame.v.iter().all(|&v| v == 128));
    }

    #[test]
    fn test_yuv420_total_size() {
        let frame = Yuv420Frame::new(1920, 1080);
        // Y: 1920×1080, U: 960×540, V: 960×540
        // Total: 1920*1080 + 2*(960*540) = 2073600 + 1036800 = 3110400
        assert_eq!(frame.total_size(), 1920 * 1080 + 2 * (960 * 540));
    }

    // NOTE: test_interpolate_even_position_center removed - function was removed
    // during aux omission refactoring (interpolation no longer used)

    #[test]
    fn test_pack_and_unpack_roundtrip() {
        // Create a test pattern
        let yuv444 = create_test_yuv444(64, 64);

        // Pack to dual views
        let (main, aux) = pack_dual_views(&yuv444);

        // Convert both to BGRA
        let main_bgra = main.to_bgra();
        let aux_bgra = aux.to_bgra();

        // Verify dimensions
        assert_eq!(main_bgra.len(), 64 * 64 * 4);
        assert_eq!(aux_bgra.len(), 64 * 64 * 4);
    }

    // =================================================================
    // YUV420Frame Plane Accessor Tests (for OpenH264 compatibility)
    // =================================================================

    #[test]
    fn test_yuv420_plane_accessors() {
        let frame = Yuv420Frame::new(1920, 1080);

        // Test dimensions
        let (w, h) = frame.dimensions();
        assert_eq!(w, 1920);
        assert_eq!(h, 1080);

        // Test strides
        let (y_stride, u_stride, v_stride) = frame.strides();
        assert_eq!(y_stride, 1920);
        assert_eq!(u_stride, 960);
        assert_eq!(v_stride, 960);

        // Test plane lengths
        assert_eq!(frame.y_plane().len(), 1920 * 1080);
        assert_eq!(frame.u_plane().len(), 960 * 540);
        assert_eq!(frame.v_plane().len(), 960 * 540);
    }

    #[test]
    fn test_yuv420_validate_for_encoding_valid() {
        let frame = Yuv420Frame::new(1920, 1080);
        assert!(frame.validate_for_encoding().is_ok());

        let frame2 = Yuv420Frame::new(1280, 720);
        assert!(frame2.validate_for_encoding().is_ok());

        let frame3 = Yuv420Frame::new(640, 480);
        assert!(frame3.validate_for_encoding().is_ok());
    }

    #[test]
    fn test_yuv420_validate_for_encoding_invalid_width() {
        // Create a frame with invalid (odd) width by modifying internals
        let mut frame = Yuv420Frame::new(1920, 1080);
        frame.width = 1921; // Invalid odd width

        let result = frame.validate_for_encoding();
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Width"));
    }

    #[test]
    fn test_yuv420_validate_for_encoding_invalid_height() {
        let mut frame = Yuv420Frame::new(1920, 1080);
        frame.height = 1081; // Invalid odd height

        let result = frame.validate_for_encoding();
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Height"));
    }

    // =================================================================
    // Pack Main View Tests
    // =================================================================

    #[test]
    fn test_pack_main_view_1080p() {
        let yuv444 = create_test_yuv444(1920, 1080);
        let main = pack_main_view(&yuv444);

        assert_eq!(main.width, 1920);
        assert_eq!(main.height, 1080);
        assert_eq!(main.y.len(), 1920 * 1080);

        // Chroma planes: half resolution (no padding - openh264 handles alignment)
        assert_eq!(main.u.len(), 960 * 540);
        assert_eq!(main.v.len(), 960 * 540);

        // Y plane should be identical
        assert_eq!(main.y, yuv444.y);
    }

    #[test]
    fn test_pack_main_view_luma_preserved() {
        // Create frame with distinct luma pattern
        let mut yuv444 = Yuv444Frame::new(16, 16);
        for i in 0..256 {
            yuv444.y[i] = i as u8;
        }

        let main = pack_main_view(&yuv444);

        // Luma should be perfectly preserved
        for i in 0..256 {
            assert_eq!(main.y[i], i as u8, "Luma mismatch at {i}");
        }
    }

    // =================================================================
    // Pack Auxiliary View Tests
    // =================================================================

    #[test]
    fn test_pack_auxiliary_view_1080p() {
        let yuv444 = create_test_yuv444(1920, 1080);
        let aux = pack_auxiliary_view(&yuv444);

        assert_eq!(aux.width, 1920);
        assert_eq!(aux.height, 1080);
        assert_eq!(aux.y.len(), 1920 * 1080);
        assert_eq!(aux.u.len(), 960 * 540);
        assert_eq!(aux.v.len(), 960 * 540);
    }

    #[test]
    fn test_pack_auxiliary_view_has_chroma_data() {
        let yuv444 = create_test_yuv444(64, 64);
        let aux = pack_auxiliary_view(&yuv444);

        // Spec-compliant auxiliary view includes sampled V444 data in aux.v
        // (not neutral 128 - that's only the "minimal" variant)
        // The V plane contains samples from (odd_col, even_row) positions of V444

        // Check that aux_v has non-neutral values (not all 128)
        let has_non_neutral = aux.v.iter().any(|&v| v != 128);
        assert!(
            has_non_neutral,
            "Auxiliary V plane should contain sampled V444 data, not all neutral"
        );

        // Verify aux_v contains values from yuv444.v gradient
        // create_test_yuv444 creates V gradient, so aux should have some of those values
        let min = aux.v.iter().min().copied().unwrap_or(128);
        let max = aux.v.iter().max().copied().unwrap_or(128);
        assert!(
            max > min,
            "Auxiliary V plane should have variation from V444 gradient"
        );
    }

    // =================================================================
    // Dual View Consistency Tests
    // =================================================================

    #[test]
    fn test_dual_views_same_dimensions() {
        let yuv444 = create_test_yuv444(320, 240);
        let (main, aux) = pack_dual_views(&yuv444);

        assert_eq!(main.width, aux.width);
        assert_eq!(main.height, aux.height);
        assert_eq!(main.y.len(), aux.y.len());
        assert_eq!(main.u.len(), aux.u.len());
        assert_eq!(main.v.len(), aux.v.len());
    }

    #[test]
    fn test_dual_views_uniform_input() {
        // Uniform color should produce consistent output
        let mut yuv444 = Yuv444Frame::new(8, 8);
        for i in 0..64 {
            yuv444.y[i] = 128;
            yuv444.u[i] = 100;
            yuv444.v[i] = 150;
        }

        let (main, _aux) = pack_dual_views(&yuv444);

        // Main Y should be 128
        assert!(main.y.iter().all(|&v| v == 128));

        // Main U/V should be uniform (no padding in main view)
        // For 8x8 input: chroma is 4x4=16 elements
        assert!(
            main.u.iter().all(|&v| v == 100),
            "Chroma U should be 100 (uniform input)"
        );

        assert!(
            main.v.iter().all(|&v| v == 150),
            "Chroma V should be 150 (uniform input)"
        );
    }

    // =================================================================
    // to_bgra Roundtrip Tests
    // =================================================================

    #[test]
    fn test_yuv420_to_bgra_dimensions() {
        let frame = Yuv420Frame::new(640, 480);
        let bgra = frame.to_bgra();

        // Should have 4 bytes per pixel
        assert_eq!(bgra.len(), 640 * 480 * 4);
    }

    #[test]
    fn test_yuv420_to_bgra_neutral_color() {
        // Y=128, U=128, V=128 should produce gray
        let mut frame = Yuv420Frame::new(2, 2);
        frame.y = vec![128; 4];
        frame.u = vec![128; 1];
        frame.v = vec![128; 1];

        let bgra = frame.to_bgra();

        // All pixels should be approximately gray (128, 128, 128)
        for i in 0..4 {
            let b = bgra[i * 4];
            let g = bgra[i * 4 + 1];
            let r = bgra[i * 4 + 2];
            let a = bgra[i * 4 + 3];

            assert!((b as i32 - 128).abs() <= 2, "B should be ~128");
            assert!((g as i32 - 128).abs() <= 2, "G should be ~128");
            assert!((r as i32 - 128).abs() <= 2, "R should be ~128");
            assert_eq!(a, 255, "A should be 255");
        }
    }

    // =================================================================
    // Stress Tests
    // =================================================================

    #[test]
    fn test_pack_dual_views_stress() {
        // Test various resolutions
        let resolutions = [(64, 64), (320, 240), (640, 480), (1280, 720)];

        for (w, h) in resolutions {
            let yuv444 = create_test_yuv444(w, h);
            let (main, aux) = pack_dual_views(&yuv444);

            assert_eq!(main.width, w);
            assert_eq!(main.height, h);
            assert_eq!(aux.width, w);
            assert_eq!(aux.height, h);

            // Both should be valid for encoding
            assert!(main.validate_for_encoding().is_ok());
            assert!(aux.validate_for_encoding().is_ok());
        }
    }

    /// A 4:4:4 frame whose planes differ from each other and from pixel to pixel, so a byte
    /// taken from the wrong place or left unwritten shows up.
    fn patterned_yuv444(width: usize, height: usize) -> Yuv444Frame {
        let plane = |seed: usize| -> Vec<u8> {
            (0..width * height)
                .map(|i| ((i + seed).wrapping_mul(37) ^ (i >> 2)) as u8)
                .collect()
        };
        Yuv444Frame {
            y: plane(1),
            u: plane(1_000_003),
            v: plane(2_000_003),
            width,
            height,
        }
    }

    /// A frame an encoder kept from an earlier picture, every plane full of 0xAA.
    fn stale_yuv420(width: usize, height: usize) -> Yuv420Frame {
        let mut frame = Yuv420Frame::new(width, height);
        frame.y.fill(0xAA);
        frame.u.fill(0xAA);
        frame.v.fill(0xAA);
        frame
    }

    /// The auxiliary view as it was built before it could be packed into a kept frame: a plane
    /// padded to whole macroblocks and filled with the neutral value, the rows copied over it,
    /// and the padding cut off. `pack_auxiliary_view_into` must give the same bytes.
    fn auxiliary_view_reference(yuv444: &Yuv444Frame) -> Yuv420Frame {
        let (width, height) = (yuv444.width, yuv444.height);
        let padded_height = height.div_ceil(16) * 16;
        let mut y = vec![128u8; padded_height * width];
        let (mut u_rows, mut v_rows) = (0, 0);
        for aux_row in 0..padded_height {
            let (plane, counter) = if aux_row % 16 < 8 {
                (&yuv444.u, &mut u_rows)
            } else {
                (&yuv444.v, &mut v_rows)
            };
            let source_row = 2 * *counter + 1;
            *counter += 1;
            if source_row < height {
                y[aux_row * width..(aux_row + 1) * width]
                    .copy_from_slice(&plane[source_row * width..(source_row + 1) * width]);
            }
        }
        y.truncate(height * width);

        let (cw, ch) = (width / 2, height / 2);
        let mut u = vec![128u8; cw * ch];
        let mut v = vec![128u8; cw * ch];
        for cy in 0..ch {
            for cx in 0..cw {
                u[cy * cw + cx] = yuv444.u[cy * 2 * width + cx * 2 + 1];
                v[cy * cw + cx] = yuv444.v[cy * 2 * width + cx * 2 + 1];
            }
        }
        Yuv420Frame {
            y,
            u,
            v,
            width,
            height,
        }
    }

    // A height of 1080 or 34 isn't a whole number of macroblocks, so some rows of the auxiliary
    // view have no source row and take the neutral value. 800 and 1088 have none.
    const REUSE_SIZES: [(usize, usize); 5] =
        [(1280, 800), (1920, 1080), (1920, 1088), (70, 34), (2, 2)];

    #[test]
    fn auxiliary_view_into_a_stale_frame_matches_the_original_packing() {
        for (width, height) in REUSE_SIZES {
            let yuv444 = patterned_yuv444(width, height);
            let reference = auxiliary_view_reference(&yuv444);

            // A kept frame that is larger, smaller, and the same size, full of stale bytes.
            for (kept_w, kept_h) in [(width + 16, height + 16), (2, 2), (width, height)] {
                let mut kept = stale_yuv420(kept_w, kept_h);
                pack_auxiliary_view_into(&yuv444, &mut kept);
                assert_eq!((kept.width, kept.height), (width, height));
                assert!(kept.y == reference.y, "{width}x{height}: aux Y differs");
                assert!(kept.u == reference.u, "{width}x{height}: aux U differs");
                assert!(kept.v == reference.v, "{width}x{height}: aux V differs");
            }
            // The allocating form is the same packing.
            let fresh = pack_auxiliary_view(&yuv444);
            assert!(fresh.y == reference.y && fresh.u == reference.u && fresh.v == reference.v);
        }
    }

    #[test]
    fn main_view_into_a_stale_frame_is_the_luma_and_the_subsampled_chroma() {
        for (width, height) in REUSE_SIZES {
            let yuv444 = patterned_yuv444(width, height);
            let u = super::super::color_convert::subsample_chroma_420(&yuv444.u, width, height);
            let v = super::super::color_convert::subsample_chroma_420(&yuv444.v, width, height);

            for (kept_w, kept_h) in [(width + 16, height + 16), (2, 2), (width, height)] {
                let mut kept = stale_yuv420(kept_w, kept_h);
                pack_main_view_into(&yuv444, &mut kept);
                assert_eq!((kept.width, kept.height), (width, height));
                assert!(kept.y == yuv444.y, "{width}x{height}: main Y differs");
                assert!(kept.u == u, "{width}x{height}: main U differs");
                assert!(kept.v == v, "{width}x{height}: main V differs");
            }
        }
    }
}
