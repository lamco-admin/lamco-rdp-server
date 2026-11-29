//! What the engine's acceptance tests share: The sequence's size, rate and
//! floor, and the moving pattern (SDS 02 section 9).

#![allow(dead_code, reason = "each test binary uses part of it")]

pub(crate) const WIDTH: u32 = 1280;
pub(crate) const HEIGHT: u32 = 720;
pub(crate) const FRAMES: u64 = 60;
pub(crate) const BITRATE_KBPS: u32 = 5000;
/// The frame rate every backend is configured for (NVENC's `framerate(30, 1)`,
/// VA-API's frame rate buffer, Vulkan's `target_framerate`): The bitrate the
/// test prints is per second at this rate, the one the target applies to.
pub(crate) const ENCODER_FPS: f64 = 30.0;
pub(crate) const PSNR_FLOOR_DB: f64 = 35.0;

/// The hardware backends a run must exercise, from `LAMCO_ENCODER_TEST_REQUIRE`
/// (backend names separated by commas, such as `vaapi`). Unset, a test skips a
/// backend that is missing or doesn't open, so the tests pass on a machine with
/// no encoder. Set, that skip fails instead, so a run meant to cover the
/// hardware can't pass by finding none: The 70-keyframe test that catches the
/// Intel keyframe fault (lamco-rdp-server bug d26eb3eb) reported "ok" on any
/// machine without a GPU (Greg, 2026-11-23). The release round's engine cell
/// sets it on the B60 and on AMD.
pub(crate) fn required_backends() -> Vec<String> {
    std::env::var("LAMCO_ENCODER_TEST_REQUIRE")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

/// Print `message` and let the caller skip `backend` (every backend when
/// `None`), or fail when the run requires what would be skipped.
pub(crate) fn skip(backend: Option<&str>, message: &str) {
    let required = required_backends();
    let lost: Vec<&str> = required
        .iter()
        .map(String::as_str)
        .filter(|name| backend.is_none_or(|b| b == *name))
        .collect();
    assert!(
        lost.is_empty(),
        "required backend {} would be skipped (LAMCO_ENCODER_TEST_REQUIRE): {message}",
        lost.join(", ")
    );
    println!("{message}");
}

/// Fail when a required backend isn't among `found`, the backends a test is
/// about to run.
pub(crate) fn require_present(test: &str, found: &[&str]) {
    for name in required_backends() {
        assert!(
            found.contains(&name.as_str()),
            "{test}: required backend {name} isn't among this host's ({}) \
             (LAMCO_ENCODER_TEST_REQUIRE)",
            found.join(", ")
        );
    }
}

/// The engine's own account of what it found, when `RUST_LOG` asks for one.
pub(crate) fn init_logging() {
    if std::env::var_os("RUST_LOG").is_some() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();
    }
}

/// A moving pattern: a colour gradient, a bright square crossing it, a bar
/// moving down, and a fixed checkerboard patch for detail.
pub(crate) fn pattern(frame: u64) -> Vec<u8> {
    let t = u32::try_from(frame).expect("a small frame number");
    let square_x = (t * 12) % (WIDTH - 160);
    let square_y = 200 + (t * 4) % 300;
    let bar_y = (t * 9) % HEIGHT;
    let mut out = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let i = ((y * WIDTH + x) * 4) as usize;
            let mut b = (x * 255 / (WIDTH - 1)) as u8;
            let mut g = (y * 255 / (HEIGHT - 1)) as u8;
            let mut r = ((x + y) * 255 / (WIDTH + HEIGHT - 2)) as u8;
            if (square_x..square_x + 160).contains(&x) && (square_y..square_y + 160).contains(&y) {
                (b, g, r) = (40, 220, 250);
            }
            if (bar_y..bar_y + 8).contains(&y) {
                (b, g, r) = (240, 40, 240);
            }
            if (64..128).contains(&x) && (64..128).contains(&y) {
                let on = ((x / 8) + (y / 8)) % 2 == 0;
                (b, g, r) = if on { (255, 255, 255) } else { (0, 0, 0) };
            }
            out[i..i + 4].copy_from_slice(&[b, g, r, 255]);
        }
    }
    out
}
