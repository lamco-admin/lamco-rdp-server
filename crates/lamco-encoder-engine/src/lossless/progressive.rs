//! RemoteFX Progressive frames for EGFX clients that get no H.264.
//!
//! **Execution path:** EGFX, desktop pipeline. **Status:** Active; used when
//! the client negotiated EGFX 8.1 or later but H.264 is out, because the
//! client did not advertise AVC (Android RD Client's AVC_DISABLED, minimal
//! clients) or because this host has no H.264 encoder.
//!
//! Such clients used to get every frame uncompressed, 4 to 8 MB each. A
//! client in EGFX mode ignores FastPath bitmaps, so the old RemoteFX bitmap
//! path is no answer; this is RemoteFX inside the graphics channel.
//!
//! The Progressive codec (MS-RDPEGFX 2.2.4.2), not plain RemoteFX (codec
//! 0x0003): Windows servers send it too, and IronRDP's EGFX client, which
//! rdpdo and ironrdp-web use, decodes Progressive but not plain RemoteFX. Tiles go out as RFX_PROGRESSIVE_TILE_SIMPLE, one pass at the
//! quantization the FastPath RemoteFX encoder uses, so there is no upgrade
//! pass to schedule.
//!
//! Only 64x64 tiles whose pixels differ from what the client last received
//! are encoded. A tile counts as received once the frame carrying it was
//! queued ([`ProgressiveFrameEncoder::commit`]), so a frame refused for
//! backpressure leaves its tiles to go out with the next one.
//!
//! Reduce-extrapolate is signalled in both the CONTEXT and REGION flags.
//! FreeRDP, following the spec, reads it from the REGION (the CONTEXT bit is
//! RFX_SUBBAND_DIFFING there); IronRDP reads it from the CONTEXT. With both
//! set, as Windows sends them, the two decode alike.

use std::sync::atomic::{AtomicU32, Ordering};

use ironrdp_graphics::{
    progressive::{COEFFICIENTS_PER_COMPONENT, encode_first_pass, rgba_to_ycbcr},
    rlgr::RlgrError,
};
use ironrdp_pdu::codecs::rfx::{
    RfxRectangle,
    progressive::{
        ComponentCodecQuant, FLAG_DWT_REDUCE_EXTRAPOLATE, ProgressiveBlock, ProgressiveContextPdu,
        ProgressiveFrameBeginPdu, ProgressiveFrameEndPdu, ProgressiveRegion, ProgressiveSyncPdu,
        ProgressiveTile, TileSimple, encode_progressive_stream,
    },
};

use crate::mixed::{TILE, TileRect, fingerprint};

/// Source of codec context ids. Each encoder, so each surface and each
/// restart, takes a new one, so no client can apply tile state from an
/// earlier surface: after a resize to a new surface under the same id, the
/// Android RD Client showed lasting artifacts that xfreerdp3 did not.
static NEXT_CODEC_CONTEXT_ID: AtomicU32 = AtomicU32::new(1);

/// The FastPath RemoteFX encoder's default quantization (IronRDP `Quant`).
const QUANT: ComponentCodecQuant = ComponentCodecQuant {
    ll3: 6,
    hl3: 6,
    lh3: 6,
    hh3: 6,
    hl2: 7,
    lh2: 7,
    hh2: 8,
    hl1: 8,
    lh1: 8,
    hh1: 9,
};

/// Output buffer per component. RLGR1 of quantized coefficients stays well
/// under this; a tile that does not fit is retried with four times as much.
const COMPONENT_BUFFER: usize = 16 * 1024;

/// Changed tiles above which encoding is spread over threads.
const PARALLEL_MIN_TILES: usize = 16;

/// Byte order of the frame's 32-bit pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelOrder {
    /// B, G, R, X in memory (PipeWire BGRx/BGRA).
    Bgr,
    /// R, G, B, X in memory (PipeWire RGBx/RGBA).
    Rgb,
}

#[derive(Debug, thiserror::Error)]
pub enum ProgressiveError {
    #[error("frame is {len} bytes, {needed} needed for {width}x{height} at stride {stride}")]
    ShortFrame {
        len: usize,
        needed: usize,
        width: usize,
        height: usize,
        stride: usize,
    },
    #[error("RLGR encoding failed: {0:?}")]
    Rlgr(RlgrError),
    #[error("progressive stream encoding failed: {0}")]
    Stream(String),
}

/// One frame's Progressive stream and the tiles it carries.
pub struct ProgressiveUpdate {
    pub data: Vec<u8>,
    sent: Vec<(usize, u64)>,
}

impl ProgressiveUpdate {
    pub fn tile_count(&self) -> usize {
        self.sent.len()
    }
}

struct EncodedTile {
    rect: TileRect,
    column: u16,
    row: u16,
    y: Vec<u8>,
    cb: Vec<u8>,
    cr: Vec<u8>,
}

pub struct ProgressiveFrameEncoder {
    width: usize,
    height: usize,
    columns: usize,
    /// Fingerprint of what the client holds for each tile.
    sent: Vec<Option<u64>>,
    frame_index: u32,
    codec_context_id: u32,
}

impl ProgressiveFrameEncoder {
    /// `width` and `height` are the frame size; the surface may be larger.
    pub fn new(width: u16, height: u16) -> Self {
        let (width, height) = (usize::from(width), usize::from(height));
        let columns = width.div_ceil(TILE);
        Self {
            width,
            height,
            columns,
            sent: vec![None; columns * height.div_ceil(TILE)],
            frame_index: 0,
            codec_context_id: NEXT_CODEC_CONTEXT_ID.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// The `codecContextId` this encoder's frames must be sent with.
    pub fn codec_context_id(&self) -> u32 {
        self.codec_context_id
    }

    pub fn size(&self) -> (u16, u16) {
        (self.width as u16, self.height as u16)
    }

    /// Forget what the client holds: the next frame sends every tile, in a
    /// new codec context.
    pub fn reset(&mut self) {
        self.sent.fill(None);
        self.codec_context_id = NEXT_CODEC_CONTEXT_ID.fetch_add(1, Ordering::Relaxed);
    }

    fn tile_rect(&self, index: usize) -> TileRect {
        let (column, row) = (index % self.columns, index / self.columns);
        let (x, y) = (column * TILE, row * TILE);
        TileRect {
            x: x as u16,
            y: y as u16,
            width: TILE.min(self.width - x) as u16,
            height: TILE.min(self.height - y) as u16,
        }
    }

    /// Encode the tiles of `frame` the client does not hold yet. `None` when
    /// nothing changed.
    pub fn encode(
        &mut self,
        frame: &[u8],
        stride: usize,
        order: ChannelOrder,
    ) -> Result<Option<ProgressiveUpdate>, ProgressiveError> {
        let needed = stride * (self.height - 1) + self.width * 4;
        if stride < self.width * 4 || frame.len() < needed {
            return Err(ProgressiveError::ShortFrame {
                len: frame.len(),
                needed,
                width: self.width,
                height: self.height,
                stride,
            });
        }

        let changed: Vec<(usize, u64)> = (0..self.sent.len())
            .filter_map(|index| {
                let fp = fingerprint(frame, stride, self.tile_rect(index));
                (self.sent[index] != Some(fp)).then_some((index, fp))
            })
            .collect();
        if changed.is_empty() {
            return Ok(None);
        }

        let tiles = self.encode_tiles(frame, stride, order, &changed)?;
        let data = self.assemble(&tiles)?;
        self.frame_index = self.frame_index.wrapping_add(1);
        Ok(Some(ProgressiveUpdate {
            data,
            sent: changed,
        }))
    }

    /// Record that `update` reached the client's queue.
    pub fn commit(&mut self, update: &ProgressiveUpdate) {
        for &(index, fp) in &update.sent {
            self.sent[index] = Some(fp);
        }
    }

    fn encode_tiles(
        &self,
        frame: &[u8],
        stride: usize,
        order: ChannelOrder,
        changed: &[(usize, u64)],
    ) -> Result<Vec<EncodedTile>, ProgressiveError> {
        let encode_one = |&(index, _): &(usize, u64)| {
            let rect = self.tile_rect(index);
            encode_tile(frame, stride, order, rect).map(|[y, cb, cr]| EncodedTile {
                rect,
                column: (index % self.columns) as u16,
                row: (index / self.columns) as u16,
                y,
                cb,
                cr,
            })
        };

        let threads = std::thread::available_parallelism().map_or(1, usize::from);
        if threads < 2 || changed.len() < PARALLEL_MIN_TILES {
            return changed.iter().map(encode_one).collect();
        }
        let chunk = changed.len().div_ceil(threads);
        std::thread::scope(|scope| {
            let workers: Vec<_> = changed
                .chunks(chunk)
                .map(|part| {
                    scope.spawn(move || part.iter().map(encode_one).collect::<Result<Vec<_>, _>>())
                })
                .collect();
            let mut tiles = Vec::with_capacity(changed.len());
            for worker in workers {
                match worker.join() {
                    Ok(part) => tiles.extend(part?),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
            Ok(tiles)
        })
    }

    fn assemble(&self, tiles: &[EncodedTile]) -> Result<Vec<u8>, ProgressiveError> {
        let region = ProgressiveRegion {
            tile_size: TILE as u8,
            rects: tiles
                .iter()
                .map(|t| RfxRectangle {
                    x: t.rect.x,
                    y: t.rect.y,
                    width: t.rect.width,
                    height: t.rect.height,
                })
                .collect(),
            quant_vals: vec![QUANT],
            quant_prog_vals: Vec::new(),
            flags: FLAG_DWT_REDUCE_EXTRAPOLATE,
            tiles: tiles
                .iter()
                .map(|t| {
                    ProgressiveTile::Simple(TileSimple {
                        quant_idx_y: 0,
                        quant_idx_cb: 0,
                        quant_idx_cr: 0,
                        x_idx: t.column,
                        y_idx: t.row,
                        flags: 0,
                        y_data: &t.y,
                        cb_data: &t.cb,
                        cr_data: &t.cr,
                        tail_data: &[],
                    })
                })
                .collect(),
        };
        encode_progressive_stream(&[
            ProgressiveBlock::Sync(ProgressiveSyncPdu),
            ProgressiveBlock::Context(ProgressiveContextPdu {
                context_id: 0,
                tile_size: TILE as u16,
                flags: FLAG_DWT_REDUCE_EXTRAPOLATE,
            }),
            ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                frame_index: self.frame_index,
                region_count: 1,
            }),
            ProgressiveBlock::Region(region),
            ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
        ])
        .map_err(|e| ProgressiveError::Stream(e.to_string()))
    }
}

/// Y, Cb and Cr of one tile, RLGR1-encoded. A partial edge tile is padded by
/// repeating its last column and row, which keeps the wavelet from ringing
/// into the visible part.
fn encode_tile(
    frame: &[u8],
    stride: usize,
    order: ChannelOrder,
    rect: TileRect,
) -> Result<[Vec<u8>; 3], ProgressiveError> {
    let (x0, y0) = (usize::from(rect.x), usize::from(rect.y));
    let (width, height) = (usize::from(rect.width), usize::from(rect.height));

    let mut rgba = [0u8; TILE * TILE * 4];
    for row in 0..TILE {
        let src_row = (y0 + row.min(height - 1)) * stride;
        for column in 0..TILE {
            let src = src_row + (x0 + column.min(width - 1)) * 4;
            let dst = (row * TILE + column) * 4;
            let (r, g, b) = match order {
                ChannelOrder::Bgr => (frame[src + 2], frame[src + 1], frame[src]),
                ChannelOrder::Rgb => (frame[src], frame[src + 1], frame[src + 2]),
            };
            rgba[dst..dst + 4].copy_from_slice(&[r, g, b, 0xff]);
        }
    }

    let mut y = [0i16; COEFFICIENTS_PER_COMPONENT];
    let mut cb = [0i16; COEFFICIENTS_PER_COMPONENT];
    let mut cr = [0i16; COEFFICIENTS_PER_COMPONENT];
    rgba_to_ycbcr(&rgba, &mut y, &mut cb, &mut cr);
    Ok([
        encode_component(&y)?,
        encode_component(&cb)?,
        encode_component(&cr)?,
    ])
}

fn encode_component(
    coefficients: &[i16; COEFFICIENTS_PER_COMPONENT],
) -> Result<Vec<u8>, ProgressiveError> {
    let mut size = COMPONENT_BUFFER;
    loop {
        // encode_first_pass transforms its input in place.
        let mut work = *coefficients;
        let mut out = vec![0u8; size];
        match encode_first_pass(
            &mut work,
            &mut out,
            &QUANT,
            &ComponentCodecQuant::LOSSLESS,
            true,
        ) {
            Ok(len) => {
                out.truncate(len);
                return Ok(out);
            }
            Err(e) if size > COMPONENT_BUFFER => return Err(ProgressiveError::Rlgr(e)),
            Err(_) => size *= 4,
        }
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_graphics::progressive::ProgressiveDecoder;

    use super::*;

    const W: u16 = 200;
    const H: u16 = 130;
    const TILES: usize = 4 * 3;

    /// Gradients with hard edges, BGRx.
    fn frame(seed: u8) -> Vec<u8> {
        let (w, h) = (usize::from(W), usize::from(H));
        let mut data = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                let edge = if (x / 9 + y / 7) % 2 == 0 { 40 } else { 0 };
                data[i] = (x * 255 / w) as u8;
                data[i + 1] = (y * 255 / h) as u8;
                data[i + 2] = seed.wrapping_add(edge);
            }
        }
        data
    }

    /// The decoded picture as RGBA.
    fn decode(decoder: &mut ProgressiveDecoder, data: &[u8], picture: &mut [u8]) {
        let tiles = decoder
            .decode_bitmap(1, 1, W, H, data)
            .expect("stream decodes");
        let w = usize::from(W);
        for tile in tiles {
            let (tx, ty) = (
                usize::from(tile.x_idx) * TILE,
                usize::from(tile.y_idx) * TILE,
            );
            for rect in &tile.update_rectangles {
                for y in usize::from(rect.top)..usize::from(rect.bottom) {
                    for x in usize::from(rect.left)..usize::from(rect.right) {
                        let src = ((y - ty) * TILE + (x - tx)) * 4;
                        let dst = (y * w + x) * 4;
                        picture[dst..dst + 4].copy_from_slice(&tile.pixels[src..src + 4]);
                    }
                }
            }
        }
    }

    fn worst_error(source_bgrx: &[u8], picture_rgba: &[u8]) -> i32 {
        source_bgrx
            .chunks(4)
            .zip(picture_rgba.chunks(4))
            .flat_map(|(s, d)| [(s[2], d[0]), (s[1], d[1]), (s[0], d[2])])
            .map(|(s, d)| (i32::from(s) - i32::from(d)).abs())
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn the_first_frame_carries_every_tile_and_decodes_close_to_the_source() {
        let source = frame(90);
        let mut encoder = ProgressiveFrameEncoder::new(W, H);
        let update = encoder
            .encode(&source, usize::from(W) * 4, ChannelOrder::Bgr)
            .unwrap()
            .unwrap();
        assert_eq!(update.tile_count(), TILES);

        let mut picture = vec![0u8; source.len()];
        decode(&mut ProgressiveDecoder::new(), &update.data, &mut picture);
        let worst = worst_error(&source, &picture);
        assert!(worst <= 24, "worst channel error {worst}");
    }

    #[test]
    fn rgb_order_input_decodes_the_same_picture() {
        let bgr = frame(30);
        let mut rgb = bgr.clone();
        for px in rgb.chunks_mut(4) {
            px.swap(0, 2);
        }
        let stride = usize::from(W) * 4;
        let a = ProgressiveFrameEncoder::new(W, H)
            .encode(&bgr, stride, ChannelOrder::Bgr)
            .unwrap()
            .unwrap();
        let b = ProgressiveFrameEncoder::new(W, H)
            .encode(&rgb, stride, ChannelOrder::Rgb)
            .unwrap()
            .unwrap();
        assert_eq!(a.data, b.data);
    }

    #[test]
    fn after_a_commit_only_changed_tiles_go_out() {
        let mut source = frame(90);
        let stride = usize::from(W) * 4;
        let mut encoder = ProgressiveFrameEncoder::new(W, H);
        let mut decoder = ProgressiveDecoder::new();
        let mut picture = vec![0u8; source.len()];

        let first = encoder
            .encode(&source, stride, ChannelOrder::Bgr)
            .unwrap()
            .unwrap();
        decode(&mut decoder, &first.data, &mut picture);
        encoder.commit(&first);
        assert!(
            encoder
                .encode(&source, stride, ChannelOrder::Bgr)
                .unwrap()
                .is_none()
        );

        // A block inside tile (column 2, row 1), which also covers the
        // bottom-right partial tile's neighbour.
        for y in 70..90 {
            for x in 140..160 {
                source[(y * usize::from(W) + x) * 4..][..3].copy_from_slice(&[255, 255, 255]);
            }
        }
        let second = encoder
            .encode(&source, stride, ChannelOrder::Bgr)
            .unwrap()
            .unwrap();
        assert_eq!(second.tile_count(), 1);
        decode(&mut decoder, &second.data, &mut picture);
        let worst = worst_error(&source, &picture);
        assert!(worst <= 24, "worst channel error after update {worst}");
    }

    #[test]
    fn tiles_of_an_uncommitted_frame_go_out_again() {
        let source = frame(10);
        let stride = usize::from(W) * 4;
        let mut encoder = ProgressiveFrameEncoder::new(W, H);
        encoder
            .encode(&source, stride, ChannelOrder::Bgr)
            .unwrap()
            .unwrap();
        let retry = encoder
            .encode(&source, stride, ChannelOrder::Bgr)
            .unwrap()
            .unwrap();
        assert_eq!(retry.tile_count(), TILES);

        encoder.commit(&retry);
        encoder.reset();
        let after_reset = encoder
            .encode(&source, stride, ChannelOrder::Bgr)
            .unwrap()
            .unwrap();
        assert_eq!(after_reset.tile_count(), TILES);
    }

    #[test]
    fn a_padded_stride_encodes_like_a_tight_one() {
        let tight = frame(200);
        let (w, h) = (usize::from(W), usize::from(H));
        let stride = w * 4 + 64;
        let mut padded = vec![0x55u8; stride * h];
        for y in 0..h {
            padded[y * stride..y * stride + w * 4]
                .copy_from_slice(&tight[y * w * 4..(y + 1) * w * 4]);
        }
        let a = ProgressiveFrameEncoder::new(W, H)
            .encode(&tight, w * 4, ChannelOrder::Bgr)
            .unwrap()
            .unwrap();
        let b = ProgressiveFrameEncoder::new(W, H)
            .encode(&padded, stride, ChannelOrder::Bgr)
            .unwrap()
            .unwrap();
        assert_eq!(a.data, b.data);
    }

    #[test]
    fn each_encoder_and_each_reset_uses_a_new_codec_context() {
        let mut first = ProgressiveFrameEncoder::new(W, H);
        let second = ProgressiveFrameEncoder::new(H, W);
        assert_ne!(first.codec_context_id(), second.codec_context_id());
        let before = first.codec_context_id();
        first.reset();
        assert_ne!(first.codec_context_id(), before);
    }

    #[test]
    fn a_short_frame_is_an_error() {
        let mut encoder = ProgressiveFrameEncoder::new(W, H);
        assert!(matches!(
            encoder.encode(&[0u8; 100], usize::from(W) * 4, ChannelOrder::Bgr),
            Err(ProgressiveError::ShortFrame { .. })
        ));
    }
}
