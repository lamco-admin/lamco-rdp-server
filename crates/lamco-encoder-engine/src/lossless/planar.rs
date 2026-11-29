//! RDP 6.0 Planar bitmaps for EGFX clients that get neither H.264 nor RemoteFX
//! Progressive.
//!
//! **Execution path:** EGFX, desktop pipeline. **Status:** Active; used for a
//! client that negotiated EGFX 8.0 alone, where the only other choice is raw
//! pixels (Progressive needs 8.1, MS-RDPEGFX 2.2.3.2).
//!
//! Lossless: RLE over separate colour planes in the ARGB colour space, with no
//! alpha plane because the surface is XRGB and a missing plane reads as opaque
//! (MS-RDPEGDI 2.2.2.5.1).

use ironrdp_graphics::rdp6::{BgrAChannels, BitmapStreamEncoder, RgbAChannels};

use super::progressive::ChannelOrder;

/// Encodes the `width` by `height` rectangle at the top-left corner of `pixels`,
/// whose rows are `stride` bytes apart.
///
/// Returns `None` when the stream wouldn't fit in `limit` bytes, which is the
/// caller's cost of sending the same update some other way: Noise makes RLE grow
/// past the pixels it replaces. Also `None` when the rectangle doesn't fit in
/// `pixels`.
pub fn encode_planar(
    pixels: &[u8],
    stride: usize,
    width: usize,
    height: usize,
    order: ChannelOrder,
    limit: usize,
) -> Option<Vec<u8>> {
    let row_bytes = width.checked_mul(4)?;
    if width == 0 || height == 0 || stride < row_bytes {
        return None;
    }
    if pixels.len() < stride.checked_mul(height - 1)?.checked_add(row_bytes)? {
        return None;
    }

    let rectangle = pixels
        .chunks(stride)
        .take(height)
        .flat_map(move |row| row[..row_bytes].as_chunks::<4>().0)
        .map(<[u8; 4]>::as_slice);
    let mut encoder = BitmapStreamEncoder::new(width, height);
    let mut stream = vec![0; limit];
    let written = match order {
        ChannelOrder::Bgr => {
            encoder.encode_pixels_stream::<_, BgrAChannels>(rectangle, &mut stream, true)
        }
        ChannelOrder::Rgb => {
            encoder.encode_pixels_stream::<_, RgbAChannels>(rectangle, &mut stream, true)
        }
    }
    .ok()?;
    stream.truncate(written);
    Some(stream)
}

#[cfg(test)]
mod tests {
    use ironrdp_graphics::rdp6::BitmapStreamDecoder;

    use super::*;

    /// A picture whose every pixel differs, so that a swapped channel, a row
    /// out of place or a flipped image can't decode to the same bytes.
    fn pixel(x: usize, y: usize) -> [u8; 3] {
        [(x * 3) as u8, (y * 5) as u8, (x + y * 7) as u8]
    }

    /// `width` by `height` in the given order, with `padding` unused bytes a row.
    fn frame(width: usize, height: usize, order: ChannelOrder, padding: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity((width * 4 + padding) * height);
        for y in 0..height {
            for x in 0..width {
                let [r, g, b] = pixel(x, y);
                out.extend_from_slice(&match order {
                    ChannelOrder::Bgr => [b, g, r, 0],
                    ChannelOrder::Rgb => [r, g, b, 0],
                });
            }
            out.resize(out.len() + padding, 0xAB);
        }
        out
    }

    fn decoded_rgb(stream: &[u8], width: usize, height: usize) -> Vec<u8> {
        let mut out = Vec::new();
        BitmapStreamDecoder::default()
            .decode_bitmap_stream_to_rgb24(stream, &mut out, width, height)
            .expect("the stream decodes");
        out
    }

    fn expected_rgb(width: usize, height: usize) -> Vec<u8> {
        (0..height)
            .flat_map(|y| (0..width).flat_map(move |x| pixel(x, y)))
            .collect()
    }

    #[test]
    fn a_stream_decodes_to_the_same_picture_in_either_channel_order() {
        for order in [ChannelOrder::Bgr, ChannelOrder::Rgb] {
            let pixels = frame(64, 48, order, 0);
            let stream =
                encode_planar(&pixels, 64 * 4, 64, 48, order, pixels.len()).expect("it fits");
            assert_eq!(
                decoded_rgb(&stream, 64, 48),
                expected_rgb(64, 48),
                "{order:?}"
            );
        }
    }

    #[test]
    fn a_stream_has_no_alpha_plane_so_the_client_reads_opaque() {
        let pixels = frame(16, 16, ChannelOrder::Bgr, 0);
        let stream = encode_planar(&pixels, 16 * 4, 16, 16, ChannelOrder::Bgr, pixels.len())
            .expect("it fits");
        // MS-RDPEGDI 2.2.2.5.1: Bits 0 to 2 CLL, bit 4 RLE, bit 5 NA.
        assert_eq!(stream[0], 0b0011_0000);
    }

    #[test]
    fn padding_at_the_end_of_each_row_stays_out_of_the_picture() {
        let pixels = frame(32, 16, ChannelOrder::Bgr, 12);
        let stride = 32 * 4 + 12;
        let stream =
            encode_planar(&pixels, stride, 32, 16, ChannelOrder::Bgr, pixels.len()).expect("fits");
        assert_eq!(decoded_rgb(&stream, 32, 16), expected_rgb(32, 16));
    }

    #[test]
    fn a_rectangle_at_the_origin_leaves_the_rest_of_the_frame_out() {
        let pixels = frame(64, 48, ChannelOrder::Bgr, 0);
        let stream = encode_planar(&pixels, 64 * 4, 20, 10, ChannelOrder::Bgr, pixels.len())
            .expect("it fits");
        assert_eq!(decoded_rgb(&stream, 20, 10), expected_rgb(20, 10));
    }

    #[test]
    fn a_flat_screen_costs_a_small_part_of_its_raw_pixels() {
        let pixels = vec![0x40; 1280 * 720 * 4];
        let stream = encode_planar(
            &pixels,
            1280 * 4,
            1280,
            720,
            ChannelOrder::Bgr,
            pixels.len(),
        )
        .expect("it fits");
        assert!(stream.len() * 50 < pixels.len(), "{} bytes", stream.len());
    }

    #[test]
    fn a_stream_over_the_limit_is_refused_rather_than_cut_short() {
        let pixels = frame(64, 48, ChannelOrder::Bgr, 0);
        let fits = encode_planar(&pixels, 64 * 4, 64, 48, ChannelOrder::Bgr, pixels.len())
            .expect("it fits")
            .len();
        assert!(encode_planar(&pixels, 64 * 4, 64, 48, ChannelOrder::Bgr, fits - 1).is_none());
        assert!(encode_planar(&pixels, 64 * 4, 64, 48, ChannelOrder::Bgr, 0).is_none());
        assert_eq!(
            encode_planar(&pixels, 64 * 4, 64, 48, ChannelOrder::Bgr, fits).map(|s| s.len()),
            Some(fits)
        );
    }

    #[test]
    fn a_rectangle_that_does_not_fit_the_buffer_is_refused() {
        let pixels = frame(8, 8, ChannelOrder::Bgr, 0);
        let order = ChannelOrder::Bgr;
        assert!(encode_planar(&pixels, 8 * 4, 0, 8, order, 1024).is_none());
        assert!(encode_planar(&pixels, 8 * 4, 8, 0, order, 1024).is_none());
        assert!(encode_planar(&pixels, 8 * 4, 8, 9, order, 1024).is_none());
        assert!(encode_planar(&pixels, 8 * 4, 9, 8, order, 1024).is_none());
    }
}
