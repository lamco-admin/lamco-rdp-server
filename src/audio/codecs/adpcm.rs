//! IMA ADPCM Audio Codec Implementation
//!
//! IMA ADPCM (Interactive Multimedia Association Adaptive Differential
//! Pulse-Code Modulation) provides 4:1 compression ratio (16-bit to 4-bit).
//!
//! Produces the WAV block layout of `WAVE_FORMAT_DVI_ADPCM` (0x0011), the
//! variant Windows decodes: each block starts with a 4-byte header per channel
//! (first sample, step index, reserved), followed by 4-byte words per channel
//! in turn, each carrying 8 samples of that channel, low nibble first. A
//! client decodes whole `nBlockAlign` blocks only, so the encoder buffers
//! input and emits nothing but complete blocks.
//!
//! Typical usage: 44.1 kHz stereo = ~355 kbps
//!
//! References:
//! - IMA Digital Audio Focus and Technical Working Groups, "Recommended
//!   Practices for Enhancing Digital Audio Compatibility in Multimedia
//!   Systems" (1992)
//! - Microsoft Multimedia Standards Update, `IMAADPCMWAVEFORMAT`

const INDEX_TABLE: [i8; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

const STEP_SIZE_TABLE: [i16; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

/// Samples per channel in one block: the header sample plus 110 words of 8.
/// About 20 ms at 44.1 kHz, the capture frame size, so buffering adds almost
/// no latency.
pub const SAMPLES_PER_BLOCK: usize = 881;

/// Samples per channel carried in one 4-byte word.
const SAMPLES_PER_WORD: usize = 8;

/// Bytes in one block (`nBlockAlign`) for `samples_per_block` samples per channel.
pub const fn block_align(channels: usize, samples_per_block: usize) -> usize {
    4 * channels * (1 + (samples_per_block - 1) / SAMPLES_PER_WORD)
}

#[derive(Debug, Clone, Default)]
pub struct AdpcmChannelState {
    predictor: i16,
    step_index: u8,
}

impl AdpcmChannelState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.predictor = 0;
        self.step_index = 0;
    }

    pub fn predictor(&self) -> i16 {
        self.predictor
    }

    pub fn step_index(&self) -> u8 {
        self.step_index
    }

    pub fn set_state(&mut self, predictor: i16, step_index: u8) {
        self.predictor = predictor;
        self.step_index = step_index.min(88);
    }

    /// Apply one nibble; shared by encoder and decoder so both track the same
    /// predictor.
    fn apply(&mut self, nibble: u8) -> i16 {
        let step = i32::from(STEP_SIZE_TABLE[self.step_index as usize]);
        let mut diff = step >> 3;
        if nibble & 4 != 0 {
            diff += step;
        }
        if nibble & 2 != 0 {
            diff += step >> 1;
        }
        if nibble & 1 != 0 {
            diff += step >> 2;
        }
        let predictor = if nibble & 8 != 0 {
            i32::from(self.predictor) - diff
        } else {
            i32::from(self.predictor) + diff
        };
        self.predictor = i16::try_from(predictor.clamp(i32::from(i16::MIN), i32::from(i16::MAX)))
            .unwrap_or_default();
        self.step_index = (self.step_index as i8 + INDEX_TABLE[nibble as usize]).clamp(0, 88) as u8;
        self.predictor
    }

    fn quantize(&mut self, sample: i16) -> u8 {
        let step = i32::from(STEP_SIZE_TABLE[self.step_index as usize]);
        let diff = i32::from(sample) - i32::from(self.predictor);
        let mut nibble = if diff < 0 { 8u8 } else { 0u8 };
        let mut remaining = diff.abs();
        let mut delta = step;
        for bit in [4u8, 2, 1] {
            if remaining >= delta {
                nibble |= bit;
                remaining -= delta;
            }
            delta >>= 1;
        }
        self.apply(nibble);
        nibble
    }
}

#[derive(Debug, Clone)]
pub struct AdpcmEncoder {
    states: [AdpcmChannelState; 2],
    channels: usize,
    samples_per_block: usize,
    /// Interleaved input not yet forming a whole block.
    pending: Vec<i16>,
}

impl Default for AdpcmEncoder {
    fn default() -> Self {
        Self::new(2, SAMPLES_PER_BLOCK)
    }
}

impl AdpcmEncoder {
    pub fn new(channels: usize, samples_per_block: usize) -> Self {
        assert!(
            channels == 1 || channels == 2,
            "Only mono or stereo supported"
        );
        assert!(
            samples_per_block > 1 && (samples_per_block - 1).is_multiple_of(SAMPLES_PER_WORD),
            "IMA ADPCM blocks hold one header sample plus whole 8-sample words"
        );

        Self {
            states: [AdpcmChannelState::new(), AdpcmChannelState::new()],
            channels,
            samples_per_block,
            pending: Vec::new(),
        }
    }

    pub fn block_size(&self) -> usize {
        block_align(self.channels, self.samples_per_block)
    }

    pub fn reset(&mut self) {
        for state in &mut self.states {
            state.reset();
        }
        self.pending.clear();
    }

    /// Encode exactly one block of interleaved samples
    /// (`samples_per_block * channels` of them).
    pub fn encode_block(&mut self, pcm: &[i16]) -> Vec<u8> {
        let channels = self.channels;
        debug_assert_eq!(pcm.len(), self.samples_per_block * channels);
        let mut output = Vec::with_capacity(self.block_size());

        for (ch, state) in self.states.iter_mut().enumerate().take(channels) {
            state.predictor = pcm[ch];
            output.extend_from_slice(&state.predictor.to_le_bytes());
            output.push(state.step_index);
            output.push(0);
        }

        let words = (self.samples_per_block - 1) / SAMPLES_PER_WORD;
        for word in 0..words {
            let first = 1 + word * SAMPLES_PER_WORD;
            for (ch, state) in self.states.iter_mut().enumerate().take(channels) {
                for pair in 0..SAMPLES_PER_WORD / 2 {
                    let lo = state.quantize(pcm[(first + pair * 2) * channels + ch]);
                    let hi = state.quantize(pcm[(first + pair * 2 + 1) * channels + ch]);
                    output.push(lo | (hi << 4));
                }
            }
        }

        output
    }

    /// Buffer interleaved samples and return every block now complete; the
    /// remainder waits for the next call.
    pub fn encode(&mut self, pcm: &[i16]) -> Vec<u8> {
        self.pending.extend_from_slice(pcm);
        let block_samples = self.samples_per_block * self.channels;
        let whole = self.pending.len() / block_samples * block_samples;
        let ready: Vec<i16> = self.pending.drain(..whole).collect();

        let mut output = Vec::with_capacity(whole / block_samples * self.block_size());
        for block in ready.chunks_exact(block_samples) {
            output.extend(self.encode_block(block));
        }
        output
    }
}

#[derive(Debug, Clone)]
pub struct AdpcmDecoder {
    states: [AdpcmChannelState; 2],
    channels: usize,
}

impl AdpcmDecoder {
    pub fn new(channels: usize) -> Self {
        Self {
            states: [AdpcmChannelState::new(), AdpcmChannelState::new()],
            channels,
        }
    }

    /// Decode one block into interleaved samples.
    pub fn decode_block(&mut self, data: &[u8]) -> Vec<i16> {
        let channels = self.channels;
        let header = 4 * channels;
        if data.len() < header {
            return Vec::new();
        }

        let words = (data.len() - header) / (4 * channels);
        let samples_per_channel = 1 + words * SAMPLES_PER_WORD;
        let mut output = vec![0i16; samples_per_channel * channels];

        for (ch, state) in self.states.iter_mut().enumerate().take(channels) {
            let at = ch * 4;
            let predictor = i16::from_le_bytes([data[at], data[at + 1]]);
            state.set_state(predictor, data[at + 2]);
            output[ch] = predictor;
        }

        for word in 0..words {
            let first = 1 + word * SAMPLES_PER_WORD;
            for (ch, state) in self.states.iter_mut().enumerate().take(channels) {
                let at = header + (word * channels + ch) * 4;
                for (pair, &byte) in data[at..at + 4].iter().enumerate() {
                    output[(first + pair * 2) * channels + ch] = state.apply(byte & 0x0F);
                    output[(first + pair * 2 + 1) * channels + ch] = state.apply(byte >> 4);
                }
            }
        }

        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(len: usize, freq: f32, amplitude: f32) -> Vec<i16> {
        (0..len)
            .map(|i| {
                // Ramp in so the adaptive step size can follow the signal.
                let envelope = (i as f32 / 50.0).min(1.0);
                ((i as f32 * freq).sin() * amplitude * envelope) as i16
            })
            .collect()
    }

    fn assert_close(original: &[i16], decoded: &[i16], channels: usize) {
        assert_eq!(original.len(), decoded.len());
        assert_eq!(
            &original[..channels],
            &decoded[..channels],
            "header samples are stored exactly"
        );
        for (i, (orig, dec)) in original.iter().zip(decoded).enumerate().skip(channels) {
            let tolerance = if i < 50 * channels { 3000 } else { 1500 };
            let error = (i32::from(*orig) - i32::from(*dec)).abs();
            assert!(error < tolerance, "sample {i}: {orig} vs {dec}");
        }
    }

    #[test]
    fn mono_block_roundtrip() {
        let mut encoder = AdpcmEncoder::new(1, 505);
        let mut decoder = AdpcmDecoder::new(1);
        let samples = tone(505, 0.1, 8000.0);

        let encoded = encoder.encode_block(&samples);
        assert_eq!(encoded.len(), block_align(1, 505));
        assert_close(&samples, &decoder.decode_block(&encoded), 1);
    }

    #[test]
    fn stereo_block_roundtrip_keeps_channels_apart() {
        let mut encoder = AdpcmEncoder::new(2, SAMPLES_PER_BLOCK);
        let mut decoder = AdpcmDecoder::new(2);
        let left = tone(SAMPLES_PER_BLOCK, 0.05, 8000.0);
        let right = tone(SAMPLES_PER_BLOCK, 0.2, 4000.0);
        let samples: Vec<i16> = left
            .iter()
            .zip(&right)
            .flat_map(|(l, r)| [*l, *r])
            .collect();

        let encoded = encoder.encode_block(&samples);
        assert_eq!(encoded.len(), block_align(2, SAMPLES_PER_BLOCK));
        assert_close(&samples, &decoder.decode_block(&encoded), 2);
    }

    #[test]
    fn stereo_words_carry_eight_samples_of_one_channel() {
        // Left rises steadily, right stays silent. After the 8-byte header the
        // block alternates left word, right word; a right word may only hold
        // the smallest steps (magnitude bits clear), never the left ramp.
        let mut encoder = AdpcmEncoder::new(2, 17);
        let samples: Vec<i16> = (0..17).flat_map(|i| [i * 500, 0]).collect();

        let encoded = encoder.encode_block(&samples);
        assert_eq!(encoded.len(), 8 + 4 * 4);
        for right_word in [&encoded[12..16], &encoded[20..24]] {
            assert!(
                right_word.iter().all(|b| b & 0x44 == 0),
                "right word {right_word:?} carries left-channel steps"
            );
        }
        assert!(
            encoded[8..12].iter().any(|b| b & 0x44 != 0),
            "left word carries the ramp"
        );
    }

    #[test]
    fn encode_emits_only_whole_blocks() {
        let mut encoder = AdpcmEncoder::new(2, SAMPLES_PER_BLOCK);
        let frame = vec![0i16; 882 * 2]; // one 20 ms capture frame at 44.1 kHz

        let first = encoder.encode(&frame);
        assert_eq!(first.len(), block_align(2, SAMPLES_PER_BLOCK));

        let mut total = first.len();
        for _ in 0..880 {
            total += encoder.encode(&frame).len();
        }
        // 881 frames of 882 samples are exactly 882 blocks of 881.
        assert_eq!(total, 882 * block_align(2, SAMPLES_PER_BLOCK));
        assert!(encoder.pending.is_empty());
    }

    /// What a client that decodes IMA ADPCM hears. No stock FreeRDP build
    /// can (it hands WAVE_FORMAT_DVI_ADPCM to FFmpeg's IMA OKI decoder and
    /// filters that out, backlog bug 45), so the check is FFmpeg's
    /// adpcm_ima_wav, given the blocks in a WAV file with exactly the format
    /// the server offers.
    #[test]
    #[ignore = "needs ffmpeg on PATH"]
    fn ffmpeg_decodes_the_stream_as_ima_adpcm() {
        let channels = 2;
        let blocks = 50;
        let align = block_align(channels, SAMPLES_PER_BLOCK);
        let left = tone(SAMPLES_PER_BLOCK * blocks, 0.1425, 8000.0); // about 1 kHz at 44.1 kHz
        let right = tone(SAMPLES_PER_BLOCK * blocks, 0.0712, 6000.0);
        let pcm: Vec<i16> = left
            .iter()
            .zip(&right)
            .flat_map(|(l, r)| [*l, *r])
            .collect();

        let data = AdpcmEncoder::new(channels, SAMPLES_PER_BLOCK).encode(&pcm);
        assert_eq!(data.len(), blocks * align);
        let mut decoder = AdpcmDecoder::new(channels);
        let ours: Vec<i16> = data
            .chunks(align)
            .flat_map(|block| decoder.decode_block(block))
            .collect();

        // WAVEFORMATEX with cbSize 2 carrying the samples per block, as offered.
        let fmt_len = 20u32;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(4 + 8 + fmt_len + 8 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&fmt_len.to_le_bytes());
        wav.extend_from_slice(&0x0011u16.to_le_bytes());
        wav.extend_from_slice(&(channels as u16).to_le_bytes());
        wav.extend_from_slice(&44_100u32.to_le_bytes());
        wav.extend_from_slice(&((44_100 * align / SAMPLES_PER_BLOCK) as u32).to_le_bytes());
        wav.extend_from_slice(&(align as u16).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&(SAMPLES_PER_BLOCK as u16).to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        let path = std::env::temp_dir().join(format!("lamco-ima-adpcm-{}.wav", std::process::id()));
        std::fs::write(&path, &wav).unwrap();

        let output = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&path)
            .args(["-f", "s16le", "-acodec", "pcm_s16le", "-"])
            .output()
            .unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(
            output.status.success(),
            "ffmpeg: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let theirs: Vec<i16> = output
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();

        // FFmpeg reads the same headers, nibbles and stereo words, but it works
        // out each step's difference as ((2 * delta + 1) * step) >> 3 where the
        // IMA reference (and Windows' decoder) adds shifted steps, so its
        // samples land a few counts from ours (42 at most, measured with FFmpeg
        // 7.1); a layout fault would give noise instead.
        assert_eq!(theirs.len(), pcm.len());
        let worst = theirs
            .iter()
            .zip(&ours)
            .map(|(t, o)| (i32::from(*t) - i32::from(*o)).abs())
            .max()
            .unwrap_or(0);
        assert!(worst <= 64, "FFmpeg strays {worst} from our decoder");
        assert_close(&pcm, &theirs, channels);
    }

    #[test]
    fn full_scale_swings_do_not_overflow() {
        let mut encoder = AdpcmEncoder::new(1, 9);
        let samples = [
            i16::MIN,
            i16::MAX,
            i16::MIN,
            i16::MAX,
            i16::MIN,
            i16::MAX,
            0,
            i16::MIN,
            1,
        ];
        assert_eq!(encoder.encode_block(&samples).len(), block_align(1, 9));
    }
}
