//! Acceptance 2 of specification 02 (section 9): a synthetic
//! sequence written into GBM BGRA buffers on the host's render node (linear,
//! or the layout `IMPORT_TEST_MODIFIER` names: `tile4` or a hex modifier),
//! encoded as AVC420 by a stream that is not allowed the CPU path; every
//! frame reported as imported and the nominal path's copy counter still at
//! zero; the bitstream decoded with OpenH264 and held to 35 dB against the
//! source at 5000 kbps. `IMPORT_TEST_DUMP` names a file for the stream, and
//! the CPU-picture test writes its AVC420 streams beside it
//! (`<file>.cpu-<backend>.h264`).
//!
//! The test passes trivially, saying so, on a host where no backend imports
//! (aibox under virgl, the CI runners): the measurement is taken on the
//! fleet's GPU hosts, and its numbers are recorded per backend in the
//! specification's as-built notes, not asserted beyond the floor.

#![cfg(all(
    feature = "h264",
    any(feature = "vaapi", feature = "nvenc", feature = "vulkan-video")
))]
// As in the crate's unit tests: a panic is the failure signal, a config
// built by mutating a default shows which fields the test sets, and the
// PSNR arithmetic names its planes as the literature does.
#![expect(
    clippy::expect_used,
    clippy::field_reassign_with_default,
    clippy::many_single_char_names,
    reason = "test code"
)]

mod common;

use std::{fs::File, os::unix::fs::MetadataExt, path::PathBuf, sync::Arc};

use common::{
    BITRATE_KBPS, ENCODER_FPS, FRAMES, HEIGHT, PSNR_FLOOR_DB, WIDTH, init_logging, pattern,
    require_present, skip,
};
use gbm::{BufferObject, BufferObjectFlags, Device, Format, Modifier};
use lamco_encoder_engine::{
    Codec, DmabufDesc, DmabufPlane, EncodeParams, Engine, EngineConfig, Frame, Payload, StreamSpec,
    frame::{FOURCC_ARGB8888, MODIFIER_INTEL_TILE4, MODIFIER_LINEAR},
    h264::{
        ColorSpaceConfig, bgra_to_yuv444, encoder::openh264_library_path, subsample_chroma_420,
    },
    map,
};
use openh264::{
    decoder::{Decoder, DecoderConfig, Flush},
    formats::YUVSource,
};

#[test]
fn a_gpu_buffer_sequence_is_encoded_without_a_cpu_copy() {
    init_logging();
    let mut config = EngineConfig::default();
    config.allow_cpu = false;
    config.hardware.enabled = true;
    config.h264.bitrate_kbps = BITRATE_KBPS;
    let engine = Engine::new(config.clone());
    let importers: Vec<(&'static str, Option<u64>, Vec<u64>)> = engine
        .inventory()
        .backends
        .iter()
        .filter(|b| b.imports_dmabuf())
        .map(|b| {
            let argb = b
                .imports
                .iter()
                .find(|(fourcc, _)| *fourcc == FOURCC_ARGB8888)
                .map(|(_, modifiers)| modifiers.clone())
                .unwrap_or_default();
            (b.name, b.device, argb)
        })
        .collect();
    if importers.is_empty() {
        let names: Vec<&str> = engine.inventory().backends.iter().map(|b| b.name).collect();
        skip(
            None,
            &format!(
                "import test skipped: no backend on this host imports GPU buffers (inventory: {})",
                names.join(", ")
            ),
        );
        return;
    }
    let found: Vec<&str> = importers.iter().map(|(name, _, _)| *name).collect();
    require_present("import test", &found);
    // Every backend that imports, one at a time, in each layout it lists
    // that the GPU makes: The numbers are per backend and layout.
    let wanted = std::env::var("IMPORT_TEST_MODIFIER").unwrap_or_default();
    for (name, device, listed) in importers {
        let mut only = config.clone();
        only.hardware.backend_priority = vec![name.to_string()];
        for layout in layouts(&wanted, &listed) {
            if let Layout::Exact(modifier) = layout
                && !listed.contains(&modifier)
            {
                println!("import test: backend={name} skipped: it doesn't list {modifier:#x}");
                continue;
            }
            import_sequence(
                &Engine::new(only.clone()),
                name,
                device,
                &layout,
                Codec::Avc420,
            );
        }
    }
}

/// A layout the test writes its sequence in.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Layout {
    /// Linear, through the usage flags.
    Linear,
    /// One of these tiled modifiers, the driver's choice, as the compositor
    /// asks for its swapchain (SDS 01 section 3.1).
    Tiled(Vec<u64>),
    /// Exactly this modifier.
    Exact(u64),
}

/// The layouts to run: `IMPORT_TEST_MODIFIER` (`linear`, `tile4` or a hex
/// modifier) when set, otherwise linear when the backend lists it and the
/// GPU's pick among the tiled modifiers it lists.
fn layouts(wanted: &str, listed: &[u64]) -> Vec<Layout> {
    match wanted {
        "" => {
            let mut out = Vec::new();
            if listed.contains(&MODIFIER_LINEAR) {
                out.push(Layout::Linear);
            }
            let tiled: Vec<u64> = listed
                .iter()
                .copied()
                .filter(|&m| m != MODIFIER_LINEAR)
                .collect();
            if !tiled.is_empty() {
                out.push(Layout::Tiled(tiled));
            }
            out
        }
        "linear" => vec![Layout::Linear],
        "tile4" => vec![Layout::Exact(MODIFIER_INTEL_TILE4)],
        hex => vec![Layout::Exact(
            u64::from_str_radix(hex.trim_start_matches("0x"), 16)
                .expect("IMPORT_TEST_MODIFIER: linear, tile4 or a hex modifier"),
        )],
    }
}

/// The acceptance sequence on the one backend `engine` is configured for,
/// in `layout`, as `codec`.
fn import_sequence(
    engine: &Engine,
    name: &str,
    device: Option<u64>,
    layout: &Layout,
    codec: Codec,
) {
    let node = render_node(device).expect("a render node to allocate on");
    let file = File::options()
        .read(true)
        .write(true)
        .open(&node)
        .expect("the render node opens");
    let device_id = file.metadata().expect("metadata").rdev();
    let gbm = Device::new(file).expect("a GBM device on the render node");

    let mut stream = engine
        .open(StreamSpec {
            codec,
            width: WIDTH,
            height: HEIGHT,
            gpu_frames: true,
        })
        .expect("a stream on the importing backend");
    assert_eq!(
        stream.backend(),
        name,
        "the stream opened on another backend"
    );
    assert!(
        stream.imports_dmabuf(),
        "the stream opened on {} which does not import",
        stream.backend()
    );
    stream.set_bitrate(BITRATE_KBPS);
    let copies_before = map::copies();

    // Two buffers in rotation, as a compositor's swapchain offers them.
    let allocate = || -> Result<BufferObject<()>, String> {
        match layout {
            // NVIDIA's GBM refuses a buffer that is both linear and a render
            // target and takes a linear one; the test writes it on the CPU.
            Layout::Linear => gbm
                .create_buffer_object::<()>(
                    WIDTH,
                    HEIGHT,
                    Format::Argb8888,
                    BufferObjectFlags::LINEAR | BufferObjectFlags::RENDERING,
                )
                .or_else(|_| {
                    gbm.create_buffer_object::<()>(
                        WIDTH,
                        HEIGHT,
                        Format::Argb8888,
                        BufferObjectFlags::LINEAR,
                    )
                })
                .map_err(|e| format!("no linear buffer: {e}")),
            Layout::Tiled(modifiers) => gbm
                .create_buffer_object_with_modifiers2::<()>(
                    WIDTH,
                    HEIGHT,
                    Format::Argb8888,
                    modifiers.iter().map(|&m| Modifier::from(m)),
                    BufferObjectFlags::RENDERING,
                )
                .map_err(|e| format!("GBM makes none of the listed tiled layouts: {e}")),
            Layout::Exact(modifier) => gbm
                .create_buffer_object_with_modifiers2::<()>(
                    WIDTH,
                    HEIGHT,
                    Format::Argb8888,
                    std::iter::once(Modifier::from(*modifier)),
                    BufferObjectFlags::RENDERING,
                )
                .map_err(|e| format!("GBM makes no {modifier:#x} buffer: {e}")),
        }
    };
    let mut buffers: Vec<BufferObject<()>> = Vec::with_capacity(2);
    for _ in 0..2 {
        match allocate() {
            Ok(bo) => buffers.push(bo),
            Err(e) => {
                println!("import test: backend={name} layout={layout:?} skipped: {e}");
                return;
            }
        }
    }
    // The test writes the pattern through GBM's mapping, which a driver may
    // not offer for a tiled layout (NVIDIA's block-linear); then through GL,
    // which lays the pattern out itself.
    let filler = match buffers[0].map_mut::<File, _, _>(0, 0, WIDTH, HEIGHT, |_| ()) {
        Ok(()) => None,
        Err(map_error) => match GlFiller::new(&gbm, &buffers) {
            Ok(filler) => Some(filler),
            Err(e) => {
                println!(
                    "import test: backend={name} layout={layout:?} skipped: modifier {:#x} \
                     neither maps for the CPU ({map_error}) nor takes a GL upload ({e})",
                    u64::from(buffers[0].modifier())
                );
                return;
            }
        },
    };
    let modifier = u64::from(buffers[0].modifier());
    println!(
        "import test: backend={} node={} buffers modifier=0x{:x} stride={}",
        name,
        node.display(),
        u64::from(buffers[0].modifier()),
        buffers[0].stride()
    );

    let mut sources = Vec::with_capacity(FRAMES as usize);
    let mut packets = Vec::with_capacity(FRAMES as usize);
    let mut bytes = 0usize;
    let mut encode_time = std::time::Duration::ZERO;
    for sequence in 0..FRAMES {
        let pixels = pattern(sequence);
        let index = (sequence % 2) as usize;
        let bo = &mut buffers[index];
        if let Some(filler) = &filler {
            filler.fill(index, &pixels).expect("the GL upload");
        } else {
            bo.map_mut::<File, _, _>(0, 0, WIDTH, HEIGHT, |mapped| {
                let stride = mapped.stride() as usize;
                let row = WIDTH as usize * 4;
                let data = mapped.buffer_mut();
                for y in 0..HEIGHT as usize {
                    data[y * stride..y * stride + row]
                        .copy_from_slice(&pixels[y * row..(y + 1) * row]);
                }
            })
            .expect("the buffer maps for writing");
        }
        let desc = DmabufDesc {
            planes: vec![DmabufPlane {
                fd: Arc::new(bo.fd().expect("the buffer exports")),
                offset: bo.offset(0),
                stride: bo.stride(),
            }],
            fourcc: Format::Argb8888 as u32,
            modifier: u64::from(bo.modifier()),
            width: WIDTH,
            height: HEIGHT,
            device: Some(device_id),
        };
        let frame = Frame::dmabuf(&desc, WIDTH, HEIGHT, sequence, sequence * 1000 / 60);
        let params = EncodeParams::default();
        let encoded = stream
            .encode(&frame, params)
            .unwrap_or_else(|e| panic!("frame {sequence} failed to encode: {e}"))
            .unwrap_or_else(|| panic!("frame {sequence} was skipped"));
        assert!(
            encoded.report.imported,
            "frame {sequence} went through the nominal path on {}",
            encoded.report.backend
        );
        bytes += encoded.report.bytes;
        encode_time += encoded.report.encode_time;
        let video = encoded.video().expect("a video region");
        let data = match (&video.payload, codec) {
            (Payload::H264(data), Codec::Avc420) => data,
            _ => panic!("frame {sequence} is not a {codec:?} payload"),
        };
        packets.push(data.clone());
        sources.push(pixels);
    }
    assert_eq!(
        map::copies() - copies_before,
        0,
        "the nominal path copied a buffer during the run"
    );

    // The nominal path reads the same buffer back as rows of pixels, in this
    // layout too: Exactly the pattern written, not memory in tile order.
    let last = buffers[((FRAMES - 1) % 2) as usize]
        .fd()
        .expect("the buffer exports");
    let desc = DmabufDesc {
        planes: vec![DmabufPlane {
            fd: Arc::new(last),
            offset: buffers[((FRAMES - 1) % 2) as usize].offset(0),
            stride: buffers[((FRAMES - 1) % 2) as usize].stride(),
        }],
        fourcc: Format::Argb8888 as u32,
        modifier,
        width: WIDTH,
        height: HEIGHT,
        device: Some(device_id),
    };
    let mapped = map::map_dmabuf(&desc).expect("the nominal path reads the buffer");
    let written = sources.last().expect("a frame was written");
    let differing = mapped
        .data
        .as_chunks::<4>()
        .0
        .iter()
        .zip(written.as_chunks::<4>().0)
        .filter(|(a, b)| a[..3] != b[..3])
        .count();
    println!(
        "map test: backend={name} modifier={modifier:#x} pixels_differing={differing} of {}",
        WIDTH * HEIGHT
    );
    assert_eq!(
        differing, 0,
        "the nominal path read modifier {modifier:#x} back wrong"
    );
    drop(filler);
    buffers.clear();

    // The bitstream as one Annex B file, for a look with other tools.
    if let Some(path) = std::env::var_os("IMPORT_TEST_DUMP") {
        std::fs::write(&path, packets.concat()).expect("the bitstream dump is written");
    }

    let mut luma = Vec::with_capacity(FRAMES as usize);
    let mut chroma = Vec::with_capacity(FRAMES as usize);
    let mut compare = |picture: &dyn YUVSource, index: usize| {
        let (y, uv) = psnr(&sources[index], picture);
        luma.push(y);
        chroma.push(uv);
    };
    let mut decoded = 0usize;
    if codec == Codec::Avc420 {
        // Decode with the same OpenH264 the software encoder loads.
        let library = openh264_library_path().expect("the OpenH264 runtime");
        let mut decoder = decoder(&library);
        for (index, packet) in packets.iter().enumerate() {
            let picture = decoder.decode(packet).unwrap_or_else(|e| {
                panic!(
                    "packet {index} ({} bytes) does not decode: {e}",
                    packet.len()
                )
            });
            if let Some(picture) = picture {
                compare(&picture, decoded);
                decoded += 1;
            }
        }
        for picture in decoder.flush_remaining().expect("the decoder flushes") {
            if decoded < sources.len() {
                compare(&picture, decoded);
                decoded += 1;
            }
        }
    }
    assert!(
        decoded >= FRAMES as usize - 1,
        "{decoded} of {FRAMES} frames decoded"
    );
    let min = luma.iter().copied().fold(f64::INFINITY, f64::min);
    let mean = luma.iter().sum::<f64>() / luma.len() as f64;
    let chroma_mean = chroma.iter().sum::<f64>() / chroma.len() as f64;
    println!(
        "import test: codec={codec:?} backend={} modifier={:#x} frames={FRAMES} imported={FRAMES} copies=0 \
         decoded={decoded} bytes={bytes} kbps={:.0} encode_mean_ms={:.2} psnr_y_min={min:.2} \
         psnr_y_mean={mean:.2} psnr_uv_mean={chroma_mean:.2}",
        stream.backend(),
        modifier,
        bytes as f64 * 8.0 / 1000.0 / (FRAMES as f64 / ENCODER_FPS),
        encode_time.as_secs_f64() * 1000.0 / FRAMES as f64,
    );
    assert!(
        min >= PSNR_FLOOR_DB,
        "luma PSNR fell to {min:.2} dB, under the {PSNR_FLOOR_DB} dB floor"
    );
}

/// The hardware backends from CPU pictures, the path the desktop server
/// takes, one backend at a time: AVC420 held to the same floor, and AVC444,
/// whose main view is held to it too while every packet of both views must
/// decode. Not part of acceptance 2; it guards the upload paths the import
/// work rebuilt (the Vulkan backend uploads into the textures it imports
/// into). Skips a backend that does not open here.
#[test]
fn cpu_pictures_encode_on_each_hardware_backend() {
    init_logging();
    let mut config = EngineConfig::default();
    config.allow_cpu = false;
    config.hardware.enabled = true;
    config.h264.bitrate_kbps = BITRATE_KBPS;
    let names: Vec<&'static str> = Engine::new(config.clone())
        .inventory()
        .backends
        .iter()
        .map(|b| b.name)
        .filter(|name| *name != "openh264")
        .collect();
    if names.is_empty() {
        skip(
            None,
            "cpu picture test skipped: no hardware backend on this host",
        );
        return;
    }
    require_present("cpu picture test", &names);
    let sources: Vec<Vec<u8>> = (0..FRAMES).map(pattern).collect();
    let library = openh264_library_path().expect("the OpenH264 runtime");
    for name in names {
        let mut only = config.clone();
        only.hardware.backend_priority = vec![name.to_string()];
        let engine = Engine::new(only);
        for codec in [Codec::Avc420, Codec::Avc444] {
            let mut stream = match engine.open(StreamSpec {
                codec,
                width: WIDTH,
                height: HEIGHT,
                gpu_frames: false,
            }) {
                Ok(stream) => stream,
                Err(e) => {
                    skip(
                        Some(name),
                        &format!("cpu picture test: {name} {codec:?} does not open here: {e}"),
                    );
                    continue;
                }
            };
            let mut decoder = decoder(&library);
            let (mut views, mut pictures, mut luma) = (0usize, 0usize, Vec::new());
            // The AVC420 stream, written as it comes so a stream that fails
            // to decode is still there to read.
            let mut dump = std::env::var_os("IMPORT_TEST_DUMP")
                .filter(|_| codec == Codec::Avc420)
                .map(|path| {
                    let mut path = PathBuf::from(path);
                    path.as_mut_os_string().push(format!(".cpu-{name}.h264"));
                    File::create(path).expect("the CPU stream's dump is created")
                });
            for (sequence, pixels) in (0..FRAMES).zip(&sources) {
                let frame = Frame::cpu(
                    pixels,
                    WIDTH,
                    HEIGHT,
                    WIDTH * 4,
                    sequence,
                    sequence * 1000 / 60,
                );
                let encoded = stream
                    .encode(&frame, EncodeParams::default())
                    .unwrap_or_else(|e| panic!("{name} {codec:?} frame {sequence}: {e}"))
                    .unwrap_or_else(|| panic!("{name} {codec:?} frame {sequence} was skipped"));
                let video = encoded.video().expect("a video region");
                let packets: Vec<Vec<u8>> = match &video.payload {
                    Payload::H264(data) => vec![data.clone()],
                    Payload::H264Dual { main, aux } => {
                        std::iter::once(main.clone()).chain(aux.clone()).collect()
                    }
                    other => panic!("{name} {codec:?}: unexpected payload {other:?}"),
                };
                for packet in packets {
                    views += 1;
                    if let Some(file) = dump.as_mut() {
                        std::io::Write::write_all(file, &packet).expect("the dump is written");
                    }
                    let picture = decoder.decode(&packet).unwrap_or_else(|e| {
                        panic!("{name} {codec:?} frame {sequence} view {views}: {e}")
                    });
                    // An AVC420 picture is held to its source, matched by
                    // count: A decoder may hand a picture out a call late.
                    if let Some(picture) = picture {
                        if codec == Codec::Avc420 {
                            luma.push(psnr(&sources[pictures], &picture).0);
                        }
                        pictures += 1;
                    }
                }
            }
            for picture in decoder.flush_remaining().expect("the decoder flushes") {
                if codec == Codec::Avc420 && pictures < sources.len() {
                    luma.push(psnr(&sources[pictures], &picture).0);
                }
                pictures += 1;
            }
            let min = luma.iter().copied().fold(f64::INFINITY, f64::min);
            println!(
                "cpu picture test: backend={} codec={codec:?} frames={FRAMES} views={views} \
                 pictures={pictures} psnr_y_min={}",
                stream.backend(),
                if luma.is_empty() {
                    "-".to_string()
                } else {
                    format!("{min:.2}")
                }
            );
            assert_eq!(
                stream.backend(),
                name,
                "the stream opened on another backend"
            );
            assert!(
                pictures + 1 >= views,
                "{pictures} pictures from {views} views"
            );
            assert!(
                luma.is_empty() || min >= PSNR_FLOOR_DB,
                "{name} {codec:?}: luma PSNR fell to {min:.2} dB"
            );
        }
    }
}

/// Every keyframe decodes on each hardware backend, however many there are
/// (lamco-rdp-server bug d26eb3eb). With frame_num and the POC at 0, an
/// `idr_pic_id` of 31, 47 or 63 puts `00 00 03` in an IDR's slice header, and
/// the header the engine had already escaped came out of Intel's driver
/// escaped twice, which no decoder reads. Seventy keyframes in a row pass all
/// three in both codecs; each packet of each view must decode. The slice
/// header is packed for AMD's driver too, which escapes it by the same flag,
/// so this is the check to run there as well.
#[test]
fn every_keyframe_decodes_on_each_hardware_backend() {
    const KEYFRAMES: u64 = 70;
    init_logging();
    let mut config = EngineConfig::default();
    config.allow_cpu = false;
    config.hardware.enabled = true;
    config.h264.bitrate_kbps = BITRATE_KBPS;
    let names: Vec<&'static str> = Engine::new(config.clone())
        .inventory()
        .backends
        .iter()
        .map(|b| b.name)
        .filter(|name| *name != "openh264")
        .collect();
    if names.is_empty() {
        skip(
            None,
            "keyframe test skipped: no hardware backend on this host",
        );
        return;
    }
    require_present("keyframe test", &names);
    let library = openh264_library_path().expect("the OpenH264 runtime");
    for name in names {
        let mut only = config.clone();
        only.hardware.backend_priority = vec![name.to_string()];
        let engine = Engine::new(only);
        for codec in [Codec::Avc420, Codec::Avc444] {
            let mut stream = match engine.open(StreamSpec {
                codec,
                width: WIDTH,
                height: HEIGHT,
                gpu_frames: false,
            }) {
                Ok(stream) => stream,
                Err(e) => {
                    skip(
                        Some(name),
                        &format!("keyframe test: {name} {codec:?} does not open here: {e}"),
                    );
                    continue;
                }
            };
            // One decoder per view: Main and Aux are separate streams.
            let mut decoders = [decoder(&library), decoder(&library)];
            let mut views = 0usize;
            for sequence in 0..KEYFRAMES {
                let pixels = pattern(sequence);
                let frame = Frame::cpu(
                    &pixels,
                    WIDTH,
                    HEIGHT,
                    WIDTH * 4,
                    sequence,
                    sequence * 1000 / 60,
                );
                let encoded = stream
                    .encode(
                        &frame,
                        EncodeParams {
                            force_keyframe: true,
                        },
                    )
                    .unwrap_or_else(|e| panic!("{name} {codec:?} keyframe {sequence}: {e}"))
                    .unwrap_or_else(|| panic!("{name} {codec:?} keyframe {sequence} was skipped"));
                let packets: Vec<Vec<u8>> = match &encoded.video().expect("a video region").payload
                {
                    Payload::H264(data) => vec![data.clone()],
                    Payload::H264Dual { main, aux } => {
                        std::iter::once(main.clone()).chain(aux.clone()).collect()
                    }
                    other => panic!("{name} {codec:?}: unexpected payload {other:?}"),
                };
                for (view, packet) in packets.iter().enumerate() {
                    views += 1;
                    decoders[view].decode(packet).unwrap_or_else(|e| {
                        panic!("{name} {codec:?} keyframe {sequence} view {view}: {e}")
                    });
                }
            }
            println!(
                "keyframe test: backend={} codec={codec:?} keyframes={KEYFRAMES} views={views}",
                stream.backend()
            );
        }
    }
}

/// The target a hardware stream is given after opening reaches the encoder
/// (lamco-rdp-server bug 38: Intel's VA-API H.264 driver, left to its default
/// rate control, made the same stream at 5,000 and at 150 kbps). AVC420 from
/// CPU pictures on each backend that takes a new bitrate, once at the
/// sequence's target and once at 150 kbps: The low target must at least
/// halve the rate. Vulkan Video keeps the bitrate it opened with, so it isn't
/// asked.
#[test]
fn a_new_bitrate_reaches_each_hardware_backend() {
    const LOW_KBPS: u32 = 150;
    init_logging();
    let mut config = EngineConfig::default();
    config.allow_cpu = false;
    config.hardware.enabled = true;
    config.h264.bitrate_kbps = BITRATE_KBPS;
    let names: Vec<&'static str> = Engine::new(config.clone())
        .inventory()
        .backends
        .iter()
        .map(|b| b.name)
        .filter(|name| matches!(*name, "vaapi" | "nvenc"))
        .collect();
    if names.is_empty() {
        skip(
            None,
            "bitrate test skipped: no VA-API or NVENC backend on this host",
        );
        return;
    }
    require_present("bitrate test", &names);
    let sources: Vec<Vec<u8>> = (0..FRAMES).map(pattern).collect();
    for name in names {
        let mut only = config.clone();
        only.hardware.backend_priority = vec![name.to_string()];
        let engine = Engine::new(only);
        let mut kbps = Vec::with_capacity(2);
        for target in [BITRATE_KBPS, LOW_KBPS] {
            let mut stream = engine
                .open(StreamSpec {
                    codec: Codec::Avc420,
                    width: WIDTH,
                    height: HEIGHT,
                    gpu_frames: false,
                })
                .unwrap_or_else(|e| panic!("{name}: an AVC420 stream: {e}"));
            stream.set_bitrate(target);
            let mut bytes = 0usize;
            for (sequence, pixels) in (0..FRAMES).zip(&sources) {
                let frame = Frame::cpu(
                    pixels,
                    WIDTH,
                    HEIGHT,
                    WIDTH * 4,
                    sequence,
                    sequence * 1000 / 60,
                );
                bytes += stream
                    .encode(&frame, EncodeParams::default())
                    .unwrap_or_else(|e| panic!("{name} at {target} kbps, frame {sequence}: {e}"))
                    .unwrap_or_else(|| panic!("{name} at {target} kbps, frame {sequence} skipped"))
                    .report
                    .bytes;
            }
            #[expect(
                clippy::cast_precision_loss,
                reason = "a 60-frame stream's byte count fits a double exactly"
            )]
            let rate = bytes as f64 * 8.0 / 1000.0 / (FRAMES as f64 / ENCODER_FPS);
            println!(
                "bitrate test: backend={} target_kbps={target} bytes={bytes} kbps={rate:.0}",
                stream.backend()
            );
            kbps.push(rate);
        }
        let (high, low) = (kbps[0], kbps[1]);
        assert!(
            low * 2.0 <= high,
            "{name}: {low:.0} kbps at a {LOW_KBPS} kbps target against {high:.0} at \
             {BITRATE_KBPS}; the new bitrate doesn't reach the encoder"
        );
    }
}

/// The render node of `device`, else the first one present.
fn render_node(device: Option<u64>) -> Option<PathBuf> {
    let nodes: Vec<PathBuf> = (128..=135)
        .map(|n| PathBuf::from(format!("/dev/dri/renderD{n}")))
        .filter(|p| p.exists())
        .collect();
    device
        .and_then(|dev| {
            nodes
                .iter()
                .find(|p| std::fs::metadata(p).is_ok_and(|m| m.rdev() == dev))
                .cloned()
        })
        .or_else(|| nodes.first().cloned())
}

#[expect(
    unsafe_code,
    reason = "the OpenH264 bindings cannot verify a library loaded at runtime; this is the \
              library the crate's own loader found and the encoder runs on"
)]
fn decoder(library: &str) -> Decoder {
    // SAFETY: the path came from the crate's loader, which found a
    // `libopenh264.so*` the encoder already runs on in this process.
    let api = unsafe { openh264_sys2::DynamicAPI::from_blob_path_unchecked(library) }
        .unwrap_or_else(|e| panic!("OpenH264 at {library}: {e}"));
    // No flush after a call that returns no picture: OpenH264's single-
    // threaded decoder leaks a picture slot on each such mid-stream flush
    // (cisco/openh264#3872), so with the crate's default a valid stream with
    // three references (NVIDIA's Vulkan Video encoder) runs out of pictures at
    // its sixth frame. The remaining pictures come out of `flush_remaining`.
    let config = DecoderConfig::new().flush_after_decode(Flush::NoFlush);
    Decoder::with_api_config(api, config).expect("an OpenH264 decoder")
}

/// Luma and mean chroma PSNR of a decoded picture against the BGRA source,
/// both in the full-range BT.709 the encoder declares.
#[expect(
    clippy::cast_precision_loss,
    reason = "sums of squared 8-bit differences over a 720p picture fit a double exactly"
)]
fn psnr(source: &[u8], picture: &dyn YUVSource) -> (f64, f64) {
    let (w, h) = (WIDTH as usize, HEIGHT as usize);
    let reference = bgra_to_yuv444(source, w, h, ColorSpaceConfig::BT709_FULL.matrix);
    let ref_u = subsample_chroma_420(&reference.u, w, h);
    let ref_v = subsample_chroma_420(&reference.v, w, h);
    let (dw, dh) = picture.dimensions();
    assert_eq!((dw, dh), (w, h), "decoded picture size");
    let (sy, su, sv) = picture.strides();
    let plane_mse = |plane: &[u8], stride: usize, reference: &[u8], width: usize, height: usize| {
        let mut sum = 0u64;
        for y in 0..height {
            let row = &plane[y * stride..y * stride + width];
            let want = &reference[y * width..(y + 1) * width];
            for (a, b) in row.iter().zip(want) {
                let d = i64::from(*a) - i64::from(*b);
                sum += (d * d) as u64;
            }
        }
        sum as f64 / (width * height) as f64
    };
    let to_db = |mse: f64| {
        if mse <= 0.0 {
            99.0
        } else {
            10.0 * (255.0f64 * 255.0 / mse).log10()
        }
    };
    let y = to_db(plane_mse(picture.y(), sy, &reference.y, w, h));
    let u = plane_mse(picture.u(), su, &ref_u, w / 2, h / 2);
    let v = plane_mse(picture.v(), sv, &ref_v, w / 2, h / 2);
    (y, to_db((u + v) / 2.0))
}

/// Writes the pattern into buffers GBM won't map for the CPU: Each buffer
/// becomes an EGLImage on an EGL display over the test's own GBM device and
/// a GL texture on it, and the pattern goes in with `glTexSubImage2D`, so the
/// driver lays it out in the buffer's modifier. Nothing in the engine is
/// used, so the import path under test is not also the one writing.
struct GlFiller {
    display: *mut std::ffi::c_void,
    context: *mut std::ffi::c_void,
    images: Vec<*mut std::ffi::c_void>,
    textures: Vec<u32>,
    egl: EglCalls,
    gl: GlCalls,
    _libraries: (libloading::Library, libloading::Library),
}

type Ptr = *mut std::ffi::c_void;

struct EglCalls {
    terminate: unsafe extern "C" fn(Ptr) -> u32,
    make_current: unsafe extern "C" fn(Ptr, Ptr, Ptr, Ptr) -> u32,
    destroy_context: unsafe extern "C" fn(Ptr, Ptr) -> u32,
    destroy_image: unsafe extern "C" fn(Ptr, Ptr) -> u32,
}

struct GlCalls {
    bind_texture: unsafe extern "C" fn(u32, u32),
    tex_sub_image: unsafe extern "C" fn(u32, i32, i32, i32, i32, i32, u32, u32, *const u8),
    finish: unsafe extern "C" fn(),
    get_error: unsafe extern "C" fn() -> u32,
    delete_textures: unsafe extern "C" fn(i32, *const u32),
}

const EGL_NONE: i32 = 0x3038;
const EGL_TRUE: u32 = 1;
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_BGRA_EXT: u32 = 0x80E1;
const GL_RGBA: u32 = 0x1908;
const GL_INVALID_OPERATION: u32 = 0x0502;
const GL_UNSIGNED_BYTE: u32 = 0x1401;

#[expect(
    unsafe_code,
    reason = "EGL and GLES are C libraries loaded at run time; each call is checked"
)]
impl GlFiller {
    fn new(gbm: &Device<File>, buffers: &[BufferObject<()>]) -> Result<Self, String> {
        use std::ffi::CString;

        use gbm::AsRaw;

        // SAFETY: loading the system's EGL and GLES libraries runs no code
        // beyond their initialisers.
        let egl_lib =
            unsafe { libloading::Library::new("libEGL.so.1") }.map_err(|e| e.to_string())?;
        // SAFETY: as above.
        let gles_lib =
            unsafe { libloading::Library::new("libGLESv2.so.2") }.map_err(|e| e.to_string())?;
        // SAFETY: each symbol is given its C prototype from the EGL and GLES
        // headers; a missing one is an error, not a call.
        unsafe {
            let get_proc: libloading::Symbol<
                '_,
                unsafe extern "C" fn(*const std::ffi::c_char) -> Ptr,
            > = egl_lib
                .get(b"eglGetProcAddress")
                .map_err(|e| e.to_string())?;
            let proc = |name: &str| -> Result<Ptr, String> {
                let c = CString::new(name).map_err(|e| e.to_string())?;
                let p = get_proc(c.as_ptr());
                if p.is_null() {
                    Err(format!("{name} is missing"))
                } else {
                    Ok(p)
                }
            };
            macro_rules! sym {
                ($lib:expr, $name:literal) => {
                    *$lib.get($name).map_err(|e| format!("{e}"))?
                };
            }
            let get_platform_display = std::mem::transmute::<
                Ptr,
                unsafe extern "C" fn(u32, Ptr, *const i32) -> Ptr,
            >(proc("eglGetPlatformDisplayEXT")?);
            let initialize: unsafe extern "C" fn(Ptr, *mut i32, *mut i32) -> u32 =
                sym!(egl_lib, b"eglInitialize");
            let bind_api: unsafe extern "C" fn(u32) -> u32 = sym!(egl_lib, b"eglBindAPI");
            let create_context: unsafe extern "C" fn(Ptr, Ptr, Ptr, *const i32) -> Ptr =
                sym!(egl_lib, b"eglCreateContext");
            let create_image = std::mem::transmute::<
                Ptr,
                unsafe extern "C" fn(Ptr, Ptr, u32, Ptr, *const i32) -> Ptr,
            >(proc("eglCreateImageKHR")?);
            let image_target = std::mem::transmute::<Ptr, unsafe extern "C" fn(u32, Ptr)>(proc(
                "glEGLImageTargetTexture2DOES",
            )?);
            let gen_textures: unsafe extern "C" fn(i32, *mut u32) =
                sym!(gles_lib, b"glGenTextures");
            let egl = EglCalls {
                terminate: sym!(egl_lib, b"eglTerminate"),
                make_current: sym!(egl_lib, b"eglMakeCurrent"),
                destroy_context: sym!(egl_lib, b"eglDestroyContext"),
                destroy_image: std::mem::transmute::<Ptr, unsafe extern "C" fn(Ptr, Ptr) -> u32>(
                    proc("eglDestroyImageKHR")?,
                ),
            };
            let gl = GlCalls {
                bind_texture: sym!(gles_lib, b"glBindTexture"),
                tex_sub_image: sym!(gles_lib, b"glTexSubImage2D"),
                finish: sym!(gles_lib, b"glFinish"),
                get_error: sym!(gles_lib, b"glGetError"),
                delete_textures: sym!(gles_lib, b"glDeleteTextures"),
            };

            // EGL_PLATFORM_GBM_KHR, on the test's own GBM device.
            let none = [EGL_NONE];
            let display = get_platform_display(0x31D7, gbm.as_raw_mut().cast(), none.as_ptr());
            if display.is_null()
                || initialize(display, std::ptr::null_mut(), std::ptr::null_mut()) != EGL_TRUE
            {
                return Err("no EGL display over GBM".to_string());
            }
            // EGL_OPENGL_ES_API, a configless (EGL_KHR_no_config_context)
            // GLES 2 context made current without a surface.
            if bind_api(0x30A0) != EGL_TRUE {
                (egl.terminate)(display);
                return Err("eglBindAPI".to_string());
            }
            let attribs = [0x3098, 2, EGL_NONE];
            let context = create_context(
                display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                attribs.as_ptr(),
            );
            if context.is_null()
                || (egl.make_current)(display, std::ptr::null_mut(), std::ptr::null_mut(), context)
                    != EGL_TRUE
            {
                (egl.terminate)(display);
                return Err("no surfaceless GLES context".to_string());
            }
            let mut filler = Self {
                display,
                context,
                images: Vec::new(),
                textures: Vec::new(),
                egl,
                gl,
                _libraries: (egl_lib, gles_lib),
            };
            for bo in buffers {
                let fd = bo.fd().map_err(|e| e.to_string())?;
                let modifier = u64::from(bo.modifier());
                let int = |v: u32| i32::try_from(v).map_err(|e| e.to_string());
                let half = |v: u64| i32::from_ne_bytes(u32::try_from(v).unwrap_or(0).to_ne_bytes());
                let attribs = [
                    0x3057,
                    int(WIDTH)?, // EGL_WIDTH
                    0x3056,
                    int(HEIGHT)?, // EGL_HEIGHT
                    0x3271,
                    int(Format::Argb8888 as u32)?, // EGL_LINUX_DRM_FOURCC_EXT
                    0x3272,
                    std::os::fd::AsRawFd::as_raw_fd(&fd), // EGL_DMA_BUF_PLANE0_FD_EXT
                    0x3273,
                    int(bo.offset(0))?, // EGL_DMA_BUF_PLANE0_OFFSET_EXT
                    0x3274,
                    int(bo.stride())?, // EGL_DMA_BUF_PLANE0_PITCH_EXT
                    0x3443,
                    half(modifier & 0xffff_ffff), // EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT
                    0x3444,
                    half(modifier >> 32), // EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT
                    EGL_NONE,
                ];
                // EGL_LINUX_DMA_BUF_EXT; EGL takes its own reference to the buffer.
                let image = create_image(
                    display,
                    std::ptr::null_mut(),
                    0x3270,
                    std::ptr::null_mut(),
                    attribs.as_ptr(),
                );
                if image.is_null() {
                    return Err(format!("eglCreateImageKHR for modifier {modifier:#x}"));
                }
                filler.images.push(image);
                let mut texture = 0;
                gen_textures(1, &raw mut texture);
                filler.textures.push(texture);
                (filler.gl.bind_texture)(GL_TEXTURE_2D, texture);
                image_target(GL_TEXTURE_2D, image);
                let error = (filler.gl.get_error)();
                if error != 0 {
                    return Err(format!(
                        "binding the image as a texture: GL error {error:#x}"
                    ));
                }
            }
            Ok(filler)
        }
    }

    /// Write `pixels` (packed BGRA rows) into buffer `index` and wait for it.
    /// A driver that imports the buffer as an RGBA texture (NVIDIA) refuses a
    /// BGRA upload; then the bytes go in as RGBA, which it stores in the
    /// buffer's own order.
    fn fill(&self, index: usize, pixels: &[u8]) -> Result<(), String> {
        match self.upload(index, pixels, GL_BGRA_EXT)? {
            0 => Ok(()),
            GL_INVALID_OPERATION => {
                let rgba: Vec<u8> = pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|p| [p[2], p[1], p[0], p[3]])
                    .collect();
                match self.upload(index, &rgba, GL_RGBA)? {
                    0 => Ok(()),
                    error => Err(format!("glTexSubImage2D, RGBA: GL error {error:#x}")),
                }
            }
            error => Err(format!("glTexSubImage2D: GL error {error:#x}")),
        }
    }

    /// One upload in `format`; the GL error it left.
    fn upload(&self, index: usize, pixels: &[u8], format: u32) -> Result<u32, String> {
        let int = |v: u32| i32::try_from(v).map_err(|e| e.to_string());
        let (width, height) = (int(WIDTH)?, int(HEIGHT)?);
        // SAFETY: the context is current on this thread (the test's only
        // one); `pixels` holds WIDTH by HEIGHT four-byte pixels.
        unsafe {
            (self.gl.bind_texture)(GL_TEXTURE_2D, self.textures[index]);
            (self.gl.tex_sub_image)(
                GL_TEXTURE_2D,
                0,
                0,
                0,
                width,
                height,
                format,
                GL_UNSIGNED_BYTE,
                pixels.as_ptr(),
            );
            (self.gl.finish)();
            Ok((self.gl.get_error)())
        }
    }
}

#[expect(unsafe_code, reason = "releasing what GlFiller::new created")]
impl Drop for GlFiller {
    fn drop(&mut self) {
        // SAFETY: each object was created in `new` on this display and is
        // released once; the display is the test's own (over its GBM device).
        unsafe {
            let count = i32::try_from(self.textures.len()).unwrap_or(0);
            (self.gl.delete_textures)(count, self.textures.as_ptr());
            for &image in &self.images {
                (self.egl.destroy_image)(self.display, image);
            }
            (self.egl.make_current)(
                self.display,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            (self.egl.destroy_context)(self.display, self.context);
            (self.egl.terminate)(self.display);
        }
    }
}
