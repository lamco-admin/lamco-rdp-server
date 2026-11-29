//! Hand-built H.264 SPS/PPS NAL units for VA-API packed headers.
//!
//! The VA-API encode pipeline in `mod.rs` tells the driver what to encode via
//! `EncSequenceParameter`/`EncPictureParameter` buffers, but on this stack
//! (Intel `iHD` driver, confirmed on an Arc Pro B60 SR-IOV VF) the driver does
//! NOT auto-generate SPS/PPS NAL units into the coded output from those
//! buffers alone — every IDR frame it produces is a bare slice NAL with no
//! parameter sets anywhere in the stream, which every conformant decoder
//! (OpenH264, ffmpeg, real RDP clients) rejects outright ("non-existing PPS
//! referenced"). `va_enc_h264.h` documents the fix: submit the parameter sets
//! explicitly as `VAEncPackedHeaderSequence`/`Picture` buffers. This module
//! builds those NAL units byte-for-byte from the same field values already
//! passed to the driver via `build_sequence_params`/`build_picture_params`,
//! so the two never drift apart.
//!
//! Per `va_enc_h264.h`, each H.264 packed header data buffer must contain the
//! start code prefix followed by the complete NAL unit (header byte + RBSP),
//! with `has_emulation_bytes` telling the driver whether emulation-prevention
//! bytes are already inserted. This module inserts them itself so the start
//! code (which must stay literal) and the RBSP (which must be escaped) are
//! never conflated.
//!
//! The slice header is packed too, on Mesa only. Mesa (24.3 and later)
//! writes only the headers the application packs, and none at all unless one
//! of them is a slice header; the slice's NAL header and fields come only
//! from parsing it (frontends/va/picture_h264_enc.c,
//! radeonsi/radeon_vcn_enc.c, mesa-25.0.7). Without one, AMD's stream carried
//! no SPS or PPS and a slice NAL header of 0x00 (lamco-rdp-server bug 39).
//! Intel's driver writes its own slice header when none is packed. It also
//! takes one, but escaped the escaped header here a second time, so it isn't
//! given one (bug d26eb3eb; see `packs_slice_header` in mod.rs).

use super::ColorSpaceConfig;

/// H.264 profile_idc for the profiles this encoder ever selects (High or Main).
pub(super) const PROFILE_IDC_HIGH: u8 = 100;

/// Bits of `frame_num` and of the POC LSB in every slice header. A stream
/// runs on the pipeline's own keyframe cadence (every few seconds, both
/// AVC444 views counting), which passes 256 pictures, so both use the
/// largest width H.264 allows; the counters are masked to it.
pub(super) const LOG2_MAX_FRAME_NUM: u32 = 16;
pub(super) const LOG2_MAX_POC_LSB: u32 = 16;

/// MSB-first bit writer for H.264 RBSP syntax (`u(n)`, `ue(v)`, `se(v)`).
struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    bits_in_cur: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            cur: 0,
            bits_in_cur: 0,
        }
    }

    fn write_bit(&mut self, bit: u8) {
        self.cur = (self.cur << 1) | (bit & 1);
        self.bits_in_cur += 1;
        if self.bits_in_cur == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.bits_in_cur = 0;
        }
    }

    /// `u(n)`: n-bit unsigned value, MSB first.
    fn write_bits(&mut self, value: u32, n: u32) {
        for i in (0..n).rev() {
            self.write_bit(((value >> i) & 1) as u8);
        }
    }

    /// `ue(v)`: unsigned Exp-Golomb, per H.264 spec 9.1.
    fn write_ue(&mut self, value: u32) {
        let code_num = value + 1;
        let num_bits = 32 - code_num.leading_zeros();
        for _ in 0..(num_bits - 1) {
            self.write_bit(0);
        }
        self.write_bits(code_num, num_bits);
    }

    /// `se(v)`: signed Exp-Golomb, per H.264 spec 9.1.1.
    fn write_se(&mut self, value: i32) {
        let code_num = if value <= 0 {
            (-value as u32) * 2
        } else {
            (value as u32) * 2 - 1
        };
        self.write_ue(code_num);
    }

    /// `rbsp_trailing_bits()`: stop bit + zero-padding to a byte boundary.
    fn rbsp_trailing_bits(&mut self) {
        self.write_bit(1);
        while self.bits_in_cur != 0 {
            self.write_bit(0);
        }
    }

    /// The bytes and the bit count of a syntax that ends mid-byte, as a
    /// slice header does where the slice data begins: The last byte is padded
    /// with zeros, which the count leaves out.
    fn finish_unaligned(mut self) -> (Vec<u8>, u32) {
        let padding = (8 - u32::from(self.bits_in_cur)) % 8;
        let bits = self.bytes.len() as u32 * 8 + u32::from(self.bits_in_cur);
        while self.bits_in_cur != 0 {
            self.write_bit(0);
        }
        debug_assert_eq!(self.bytes.len() as u32 * 8 - padding, bits);
        (self.bytes, bits)
    }

    fn finish(self) -> Vec<u8> {
        debug_assert_eq!(
            self.bits_in_cur, 0,
            "RBSP must be byte-aligned before finish()"
        );
        self.bytes
    }
}

/// Insert `emulation_prevention_three_byte` (0x03) per H.264 spec 7.4.1.1:
/// after any run of two 0x00 bytes immediately followed by a byte <= 0x03.
fn insert_emulation_prevention(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 3 + 1);
    let mut zero_run = 0u32;
    for &b in data {
        if zero_run >= 2 && b <= 0x03 {
            out.push(0x03);
            zero_run = 0;
        }
        out.push(b);
        zero_run = if b == 0 { zero_run + 1 } else { 0 };
    }
    out
}

/// Wrap an RBSP (header byte + payload) into a full packed-header buffer:
/// start code (left un-escaped) + emulation-prevented NAL unit.
fn to_packed_header_buffer(nal_unit_bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![0x00, 0x00, 0x00, 0x01];
    out.extend_from_slice(&insert_emulation_prevention(nal_unit_bytes));
    out
}

/// Build a complete SPS NAL (with start code) matching the fields already
/// submitted to the driver via `build_sequence_params`.
pub(super) fn build_sps_nal(
    profile_idc: u8,
    level_idc: u8,
    mb_width: u16,
    mb_height: u16,
    width: u32,
    height: u32,
    color: &ColorSpaceConfig,
) -> Vec<u8> {
    let mut bw = BitWriter::new();

    // profile_idc, constraint flags (none set), level_idc
    bw.write_bits(u32::from(profile_idc), 8);
    bw.write_bits(0, 8);
    bw.write_bits(u32::from(level_idc), 8);

    bw.write_ue(0); // seq_parameter_set_id

    if profile_idc == PROFILE_IDC_HIGH {
        bw.write_ue(1); // chroma_format_idc = 4:2:0
        bw.write_ue(0); // bit_depth_luma_minus8
        bw.write_ue(0); // bit_depth_chroma_minus8
        bw.write_bit(0); // qpprime_y_zero_transform_bypass_flag
        bw.write_bit(0); // seq_scaling_matrix_present_flag
    }

    bw.write_ue(LOG2_MAX_FRAME_NUM - 4);
    bw.write_ue(0); // pic_order_cnt_type
    bw.write_ue(LOG2_MAX_POC_LSB - 4); // pic_order_cnt_type 0

    bw.write_ue(1); // max_num_ref_frames
    bw.write_bit(0); // gaps_in_frame_num_value_allowed_flag

    bw.write_ue(u32::from(mb_width) - 1); // pic_width_in_mbs_minus1
    bw.write_ue(u32::from(mb_height) - 1); // pic_height_in_map_units_minus1 (frame_mbs_only=1)

    bw.write_bit(1); // frame_mbs_only_flag
    bw.write_bit(1); // direct_8x8_inference_flag

    // Signal cropping for any macroblock-alignment padding beyond the actual
    // capture dimensions, so decoders don't display padding rows/columns.
    let coded_width = u32::from(mb_width) * 16;
    let coded_height = u32::from(mb_height) * 16;
    let crop_right = (coded_width - width) / 2; // CropUnitX = SubWidthC = 2 (4:2:0)
    let crop_bottom = (coded_height - height) / 2; // CropUnitY = 2*(2-frame_mbs_only_flag) = 2
    let frame_cropping = crop_right != 0 || crop_bottom != 0;
    bw.write_bit(u8::from(frame_cropping));
    if frame_cropping {
        bw.write_ue(0); // frame_crop_left_offset
        bw.write_ue(crop_right);
        bw.write_ue(0); // frame_crop_top_offset
        bw.write_ue(crop_bottom);
    }

    bw.write_bit(1); // vui_parameters_present_flag
    write_vui_parameters(&mut bw, color);

    bw.rbsp_trailing_bits();

    let mut nal_unit = vec![0x67]; // nal_ref_idc=3, nal_unit_type=7 (SPS)
    nal_unit.extend(bw.finish());
    to_packed_header_buffer(&nal_unit)
}

fn write_vui_parameters(bw: &mut BitWriter, color: &ColorSpaceConfig) {
    bw.write_bit(0); // aspect_ratio_info_present_flag
    bw.write_bit(0); // overscan_info_present_flag

    bw.write_bit(1); // video_signal_type_present_flag
    bw.write_bits(5, 3); // video_format = Unspecified
    bw.write_bit(color.range.vui_flag()); // video_full_range_flag
    bw.write_bit(1); // colour_description_present_flag
    bw.write_bits(color.primaries as u32, 8);
    bw.write_bits(color.transfer as u32, 8);
    bw.write_bits(color.matrix_coeff as u32, 8);

    bw.write_bit(0); // chroma_loc_info_present_flag

    bw.write_bit(1); // timing_info_present_flag
    bw.write_bits(1, 32); // num_units_in_tick
    bw.write_bits(60, 32); // time_scale (2x frame rate per spec convention, 30fps)
    bw.write_bit(0); // fixed_frame_rate_flag

    bw.write_bit(0); // nal_hrd_parameters_present_flag
    bw.write_bit(0); // vcl_hrd_parameters_present_flag
    // low_delay_hrd_flag omitted: only present if either HRD flag above is set.

    bw.write_bit(0); // pic_struct_present_flag

    // Declare that no frame is ever reordered. Without this a High profile
    // stream with pic_order_cnt_type 0 lets the decoder hold up to a full DPB
    // of frames before output, which Media Foundation (mstsc) does: the AVC444
    // main and auxiliary views then come out of different frames (ghosted,
    // banded colour) and a static screen stalls until later frames push the
    // held ones out.
    bw.write_bit(1); // bitstream_restriction_flag
    bw.write_bit(1); // motion_vectors_over_pic_boundaries_flag
    bw.write_ue(2); // max_bytes_per_pic_denom (spec default)
    bw.write_ue(1); // max_bits_per_mb_denom (spec default)
    bw.write_ue(16); // log2_max_mv_length_horizontal (spec default)
    bw.write_ue(16); // log2_max_mv_length_vertical (spec default)
    bw.write_ue(0); // max_num_reorder_frames
    bw.write_ue(1); // max_dec_frame_buffering (= max_num_ref_frames)
}

/// Build a complete PPS NAL (with start code) matching the fields already
/// submitted to the driver via `build_picture_params`.
pub(super) fn build_pps_nal(profile_idc: u8, pic_init_qp: u8) -> Vec<u8> {
    let mut bw = BitWriter::new();

    bw.write_ue(0); // pic_parameter_set_id
    bw.write_ue(0); // seq_parameter_set_id
    bw.write_bit(1); // entropy_coding_mode_flag (CABAC)
    bw.write_bit(0); // bottom_field_pic_order_in_frame_present_flag
    bw.write_ue(0); // num_slice_groups_minus1
    bw.write_ue(0); // num_ref_idx_l0_default_active_minus1
    bw.write_ue(0); // num_ref_idx_l1_default_active_minus1
    bw.write_bit(0); // weighted_pred_flag
    bw.write_bits(0, 2); // weighted_bipred_idc
    bw.write_se(i32::from(pic_init_qp) - 26); // pic_init_qp_minus26
    bw.write_se(0); // pic_init_qs_minus26
    bw.write_se(0); // chroma_qp_index_offset
    bw.write_bit(1); // deblocking_filter_control_present_flag
    bw.write_bit(0); // constrained_intra_pred_flag
    bw.write_bit(0); // redundant_pic_cnt_present_flag

    if profile_idc == PROFILE_IDC_HIGH {
        bw.write_bit(1); // transform_8x8_mode_flag
        bw.write_bit(0); // pic_scaling_matrix_present_flag
        bw.write_se(0); // second_chroma_qp_index_offset
    }

    bw.rbsp_trailing_bits();

    let mut nal_unit = vec![0x68]; // nal_ref_idc=3, nal_unit_type=8 (PPS)
    nal_unit.extend(bw.finish());
    to_packed_header_buffer(&nal_unit)
}

/// What a slice header carries that changes from picture to picture, as
/// `build_slice_params` gives the driver.
pub(super) struct SliceHeader {
    pub(super) idr: bool,
    pub(super) frame_num: u16,
    pub(super) idr_pic_id: u16,
    pub(super) pic_order_cnt_lsb: u16,
    /// `num_ref_idx_active_override_flag`, with one reference when set.
    pub(super) one_reference: bool,
}

/// Build a packed slice header (start code, NAL header and `slice_header()`,
/// H.264 7.3.3) for the one slice of a picture, matching the SPS and PPS
/// above and the fields `build_slice_params` sends: Slice QP delta 0, CABAC
/// init 0, deblocking on with no offsets. Returns the buffer and its length
/// in bits, which ends mid-byte where the driver appends the slice data.
pub(super) fn build_slice_header_nal(header: &SliceHeader) -> (Vec<u8>, u32) {
    let mut bw = BitWriter::new();
    // nal_ref_idc 3 for an IDR, 2 for a reference P picture (as x264 and
    // OpenH264 write them); nal_unit_type 5 or 1.
    bw.write_bits(if header.idr { 0x65 } else { 0x41 }, 8);
    bw.write_ue(0); // first_mb_in_slice
    bw.write_ue(if header.idr { 7 } else { 5 }); // slice_type, all slices I or P
    bw.write_ue(0); // pic_parameter_set_id
    bw.write_bits(u32::from(header.frame_num), LOG2_MAX_FRAME_NUM);
    if header.idr {
        bw.write_ue(u32::from(header.idr_pic_id));
    }
    bw.write_bits(u32::from(header.pic_order_cnt_lsb), LOG2_MAX_POC_LSB);
    if !header.idr {
        bw.write_bit(u8::from(header.one_reference)); // num_ref_idx_active_override_flag
        if header.one_reference {
            bw.write_ue(0); // num_ref_idx_l0_active_minus1
        }
        bw.write_bit(0); // ref_pic_list_modification_flag_l0
    }
    // dec_ref_pic_marking(): nal_ref_idc is never 0 here.
    if header.idr {
        bw.write_bit(0); // no_output_of_prior_pics_flag
        bw.write_bit(0); // long_term_reference_flag
    } else {
        bw.write_bit(0); // adaptive_ref_pic_marking_mode_flag
        bw.write_ue(0); // cabac_init_idc (CABAC, not an I slice)
    }
    bw.write_se(0); // slice_qp_delta
    bw.write_ue(0); // disable_deblocking_filter_idc
    bw.write_se(0); // slice_alpha_c0_offset_div2
    bw.write_se(0); // slice_beta_offset_div2
    let (nal_unit, bits) = bw.finish_unaligned();
    let padding = nal_unit.len() as u32 * 8 - bits;
    let packed = to_packed_header_buffer(&nal_unit);
    let length = packed.len() as u32 * 8 - padding;
    (packed, length)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h264::color_space::ColorSpaceConfig;

    #[test]
    fn sps_starts_with_start_code_and_sps_nal_header() {
        let nal = build_sps_nal(
            PROFILE_IDC_HIGH,
            31,
            80,
            50,
            1280,
            800,
            &ColorSpaceConfig::OPENH264_COMPATIBLE,
        );
        assert_eq!(&nal[0..5], &[0x00, 0x00, 0x00, 0x01, 0x67]);
    }

    #[test]
    fn pps_starts_with_start_code_and_pps_nal_header() {
        let nal = build_pps_nal(PROFILE_IDC_HIGH, 23);
        assert_eq!(&nal[0..5], &[0x00, 0x00, 0x00, 0x01, 0x68]);
    }

    #[test]
    fn no_frame_cropping_when_dimensions_are_mb_aligned() {
        // 1280x800 is exactly 80x50 macroblocks: no cropping needed.
        let nal = build_sps_nal(
            PROFILE_IDC_HIGH,
            31,
            80,
            50,
            1280,
            800,
            &ColorSpaceConfig::OPENH264_COMPATIBLE,
        );
        // Not a structural assertion (would need a bit reader to verify the
        // flag precisely) — just confirms construction doesn't panic and
        // produces a plausible, non-trivial NAL for the aligned case.
        assert!(nal.len() > 10);
    }

    #[test]
    fn sps_declares_no_frame_reordering() {
        let nal = build_sps_nal(
            PROFILE_IDC_HIGH,
            31,
            80,
            50,
            1280,
            800,
            &ColorSpaceConfig::OPENH264_COMPATIBLE,
        );
        let bits: String = nal[5..]
            .iter()
            .flat_map(|b| {
                (0..8)
                    .rev()
                    .map(move |i| if b >> i & 1 == 1 { '1' } else { '0' })
            })
            .collect();
        let rbsp = bits.trim_end_matches('0').strip_suffix('1').unwrap();
        // bitstream_restriction_flag, motion_vectors_over_pic_boundaries_flag,
        // ue(2), ue(1), ue(16), ue(16), max_num_reorder_frames ue(0),
        // max_dec_frame_buffering ue(1)
        assert!(rbsp.ends_with("110110100000100010000100011010"), "{rbsp}");
    }

    /// The bits after a packed header's start code, the padding cut off.
    fn bits_after_start_code(packed: &[u8], length: u32) -> String {
        let bits: String = packed[4..]
            .iter()
            .flat_map(|b| {
                (0..8)
                    .rev()
                    .map(move |i| if b >> i & 1 == 1 { '1' } else { '0' })
            })
            .collect();
        bits[..(length as usize - 32)].to_string()
    }

    #[test]
    fn an_idr_slice_header_matches_the_syntax() {
        let (packed, length) = build_slice_header_nal(&SliceHeader {
            idr: true,
            frame_num: 0,
            idr_pic_id: 1,
            pic_order_cnt_lsb: 0,
            one_reference: false,
        });
        assert_eq!(&packed[..5], &[0x00, 0x00, 0x00, 0x01, 0x65]);
        let expected = [
            "1",             // first_mb_in_slice 0
            "0001000",       // slice_type 7
            "1",             // pic_parameter_set_id 0
            &"0".repeat(16), // frame_num
            "010",           // idr_pic_id 1
            &"0".repeat(16), // pic_order_cnt_lsb
            "00",            // no_output_of_prior_pics, long_term_reference
            "1",             // slice_qp_delta 0
            "1",             // disable_deblocking_filter_idc 0
            "11",            // alpha and beta offsets 0
        ]
        .concat();
        assert_eq!(bits_after_start_code(&packed, length)[8..], expected);
        assert_eq!(length, 32 + 8 + 50);
    }

    #[test]
    fn a_p_slice_header_names_one_reference_and_cabac_init() {
        let (packed, length) = build_slice_header_nal(&SliceHeader {
            idr: false,
            frame_num: 1,
            idr_pic_id: 1,
            pic_order_cnt_lsb: 1,
            one_reference: true,
        });
        assert_eq!(packed[4], 0x41);
        let expected = [
            "1",                // first_mb_in_slice 0
            "00110",            // slice_type 5
            "1",                // pic_parameter_set_id 0
            "0000000000000001", // frame_num 1
            "0000000000000001", // pic_order_cnt_lsb 1
            "1",                // num_ref_idx_active_override_flag
            "1",                // num_ref_idx_l0_active_minus1 0
            "0",                // ref_pic_list_modification_flag_l0
            "0",                // adaptive_ref_pic_marking_mode_flag
            "1",                // cabac_init_idc 0
            "1",                // slice_qp_delta 0
            "1",                // disable_deblocking_filter_idc 0
            "11",               // alpha and beta offsets 0
        ]
        .concat();
        assert_eq!(bits_after_start_code(&packed, length)[8..], expected);
    }

    #[test]
    fn emulation_prevention_escapes_triple_zero_run() {
        let escaped = insert_emulation_prevention(&[0x00, 0x00, 0x00, 0x00, 0x01]);
        assert_eq!(escaped, vec![0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x01]);
    }

    #[test]
    fn ue_golomb_matches_known_codes() {
        let mut bw = BitWriter::new();
        bw.write_ue(0);
        bw.write_ue(1);
        bw.write_ue(2);
        bw.write_ue(3);
        bw.rbsp_trailing_bits();
        let bytes = bw.finish();
        // ue(0)=1, ue(1)=010, ue(2)=011, ue(3)=00100 (12 bits), then rbsp stop
        // bit + 3 zero padding bits to reach the next byte boundary (16 bits
        // total): 10100110 01001000.
        assert_eq!(bytes, vec![0b1010_0110, 0b0100_1000]);
    }
}
