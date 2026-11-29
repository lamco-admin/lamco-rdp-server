//! Draws the login screen into a BGRx frame.
//!
//! The look follows the configuration GUI (`src/gui/theme.rs`): its dark
//! palette, cyan accent, 6 px input and button radius, and Liberation Sans,
//! the GUI's default font, found through fontdb as iced finds it.

use std::sync::OnceLock;

use ab_glyph::{Font, FontVec, PxScale, ScaleFont, VariableFont};
use tracing::{info, warn};

type Rgb = [u8; 3];

// colors in src/gui/theme.rs, as 8-bit sRGB
const BACKGROUND: Rgb = [20, 23, 28];
const HEADER_BG: Rgb = [15, 18, 23];
const SURFACE: Rgb = [28, 31, 36];
const SURFACE_LIGHT: Rgb = [46, 48, 56];
const BORDER: Rgb = [56, 61, 71];
const PRIMARY: Rgb = [0, 191, 217];
const TEXT_PRIMARY: Rgb = [237, 240, 245];
const TEXT_SECONDARY: Rgb = [166, 173, 191];
const TEXT_MUTED: Rgb = [115, 122, 140];
const ERROR: Rgb = [255, 89, 102];
const INFO: Rgb = [102, 166, 255];
const ON_PRIMARY: Rgb = [13, 13, 20];

pub struct LoginFonts {
    regular: FontVec,
    bold: FontVec,
}

/// Fonts are looked up once per process; `None` when the host has no usable
/// sans-serif font, in which case there can be no login screen.
pub fn fonts() -> Option<&'static LoginFonts> {
    static FONTS: OnceLock<Option<LoginFonts>> = OnceLock::new();
    FONTS.get_or_init(load_fonts).as_ref()
}

/// Asks fontconfig, whose cache the distribution maintains, for the file of
/// the best match; `None` when `fc-match` is absent or answers nothing.
/// Scanning the font directories ourselves touches every font file, which
/// on a host with thousands of them and cold storage took two minutes per
/// session start (debway, 2026-10-23), so the scan is the fallback only.
///
/// `bold` selects the weight on a variable font, where regular and bold are
/// one file (RHEL 10's default sans, Noto Sans, is one).
fn fontconfig_face(pattern: &str, bold: bool) -> Option<FontVec> {
    let output = std::process::Command::new("fc-match")
        .arg("-f")
        .arg("%{file}|%{index}")
        .arg(pattern)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let answer = String::from_utf8_lossy(&output.stdout);
    let (file, index) = answer.trim().split_once('|')?;
    let data = std::fs::read(file).ok()?;
    let mut font =
        FontVec::try_from_vec_and_index(data, face_index(index.parse().unwrap_or(0))).ok()?;
    if bold {
        // No effect on a font without a weight axis, whose bold is its own file.
        font.set_variation(b"wght", 700.0);
    }
    Some(font)
}

/// The face within the file, from the index fontconfig reports.
///
/// For a variable font fontconfig packs the named instance it matched into
/// the upper sixteen bits (`face | instance << 16`), so a bold match on
/// `NotoSans[wght].ttf` comes back as 262144. The loader takes the face
/// alone and has no face 262144.
fn face_index(fontconfig_index: u32) -> u32 {
    fontconfig_index & 0xFFFF
}

/// Sans families the fallback scan asks for by name, most wanted first.
/// fontdb's generic sans-serif means Arial unless it is told otherwise, which
/// no distribution ships, so the generic alone finds nothing.
const SANS_FAMILIES: [&str; 7] = [
    "Liberation Sans",
    "DejaVu Sans",
    "Noto Sans",
    "Adwaita Sans",
    "Cantarell",
    "Red Hat Text",
    "Open Sans",
];

fn load_fonts() -> Option<LoginFonts> {
    let started = std::time::Instant::now();
    if let (Some(regular), Some(bold)) = (
        fontconfig_face("Liberation Sans,sans-serif", false),
        fontconfig_face("Liberation Sans,sans-serif:weight=bold", true),
    ) {
        info!(
            ms = started.elapsed().as_millis(),
            "Login screen font loaded (fontconfig)"
        );
        return Some(LoginFonts { regular, bold });
    }
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    let families: Vec<fontdb::Family<'_>> = SANS_FAMILIES
        .iter()
        .map(|name| fontdb::Family::Name(name))
        .chain([fontdb::Family::SansSerif])
        .collect();
    let face = |weight| {
        let query = fontdb::Query {
            families: &families,
            weight,
            ..fontdb::Query::default()
        };
        let id = db.query(&query)?;
        db.with_face_data(id, |data, index| {
            FontVec::try_from_vec_and_index(data.to_vec(), index).ok()
        })
        .flatten()
    };
    let regular = face(fontdb::Weight::NORMAL);
    let bold = face(fontdb::Weight::BOLD);
    match (regular, bold) {
        (Some(regular), Some(bold)) => {
            info!(
                ms = started.elapsed().as_millis(),
                "Login screen font loaded (font directory scan)"
            );
            Some(LoginFonts { regular, bold })
        }
        (Some(regular), None) => {
            // Titles fall back to the regular face.
            let bold = FontVec::try_from_vec(regular.as_slice().to_vec()).ok()?;
            Some(LoginFonts { regular, bold })
        }
        _ => {
            warn!("Login screen: no sans-serif font found on this host");
            None
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Error,
}

/// Everything the screen shows; built by the form for each redraw.
pub struct View<'a> {
    pub host: &'a str,
    pub username: &'a str,
    pub username_editable: bool,
    pub secret_label: &'a str,
    /// Shown as typed, or as one dot per character when masked.
    pub secret: &'a str,
    pub secret_masked: bool,
    pub focus_secret: bool,
    pub busy: bool,
    pub message: Option<(Tone, &'a str)>,
    pub fingerprint: Option<&'a str>,
}

/// Where the interactive parts landed, for mouse hit tests.
#[derive(Debug, Clone, Copy, Default)]
pub struct Layout {
    pub username_box: Rect,
    pub secret_box: Rect,
    pub button: Rect,
}

struct Canvas {
    width: i32,
    height: i32,
    pixels: Vec<u8>,
}

impl Canvas {
    fn new(width: u32, height: u32) -> Self {
        let mut pixels = vec![0u8; width as usize * height as usize * 4];
        for px in pixels.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[BACKGROUND[2], BACKGROUND[1], BACKGROUND[0], 0xff]);
        }
        Self {
            width: width as i32,
            height: height as i32,
            pixels,
        }
    }

    fn blend(&mut self, x: i32, y: i32, color: Rgb, coverage: f32) {
        if x < 0 || y < 0 || x >= self.width || y >= self.height || coverage <= 0.0 {
            return;
        }
        let at = (y as usize * self.width as usize + x as usize) * 4;
        let a = coverage.min(1.0);
        // BGRx byte order
        for (channel, value) in [(0, color[2]), (1, color[1]), (2, color[0])] {
            let old = f32::from(self.pixels[at + channel]);
            self.pixels[at + channel] = (old + (f32::from(value) - old) * a).round() as u8;
        }
    }

    /// Filled rectangle with anti-aliased rounded corners.
    fn rounded_rect(&mut self, r: Rect, radius: f32, color: Rgb) {
        let radius = radius.min(r.w as f32 / 2.0).min(r.h as f32 / 2.0);
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                let px = x as f32 + 0.5;
                let py = y as f32 + 0.5;
                let cx = px.clamp(r.x as f32 + radius, (r.x + r.w) as f32 - radius);
                let cy = py.clamp(r.y as f32 + radius, (r.y + r.h) as f32 - radius);
                let distance = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
                self.blend(x, y, color, radius - distance + 0.5);
            }
        }
    }

    /// A rounded box with a border: the border colour, then the fill inset.
    fn bordered(&mut self, r: Rect, radius: f32, border: i32, border_color: Rgb, fill: Rgb) {
        self.rounded_rect(r, radius, border_color);
        let inner = Rect {
            x: r.x + border,
            y: r.y + border,
            w: r.w - 2 * border,
            h: r.h - 2 * border,
        };
        self.rounded_rect(inner, (radius - border as f32).max(0.0), fill);
    }

    fn text(&mut self, font: &FontVec, size: f32, x: i32, baseline: i32, color: Rgb, text: &str) {
        let scaled = font.as_scaled(PxScale::from(size));
        let mut caret = x as f32;
        let mut previous = None;
        for ch in text.chars() {
            let id = scaled.glyph_id(ch);
            if let Some(prev) = previous {
                caret += scaled.kern(prev, id);
            }
            let glyph = id.with_scale_and_position(
                PxScale::from(size),
                ab_glyph::point(caret, baseline as f32),
            );
            caret += scaled.h_advance(id);
            previous = Some(id);
            if let Some(outlined) = font.outline_glyph(glyph) {
                let bounds = outlined.px_bounds();
                outlined.draw(|gx, gy, coverage| {
                    self.blend(
                        bounds.min.x as i32 + gx as i32,
                        bounds.min.y as i32 + gy as i32,
                        color,
                        coverage,
                    );
                });
            }
        }
    }
}

fn text_width(font: &FontVec, size: f32, text: &str) -> i32 {
    let scaled = font.as_scaled(PxScale::from(size));
    let mut width = 0.0;
    let mut previous = None;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        if let Some(prev) = previous {
            width += scaled.kern(prev, id);
        }
        width += scaled.h_advance(id);
        previous = Some(id);
    }
    width.ceil() as i32
}

/// The tail of `text` that fits in `max_width`, so the caret end stays in view.
fn visible_tail<'a>(font: &FontVec, size: f32, text: &'a str, max_width: i32) -> &'a str {
    let mut start = 0;
    while start < text.len() && text_width(font, size, &text[start..]) > max_width {
        start += text[start..].chars().next().map_or(1, char::len_utf8);
    }
    &text[start..]
}

pub fn render(fonts: &LoginFonts, view: &View<'_>, width: u32, height: u32) -> (Vec<u8>, Layout) {
    let mut canvas = Canvas::new(width, height);
    let (w, h) = (width as i32, height as i32);

    // Header bar, as in the GUI.
    let header_h = 48.min(h / 8).max(32);
    canvas.rounded_rect(
        Rect {
            x: 0,
            y: 0,
            w,
            h: header_h,
        },
        0.0,
        HEADER_BG,
    );
    canvas.text(
        &fonts.bold,
        18.0,
        20,
        header_h / 2 + 7,
        TEXT_PRIMARY,
        "Lamco RDP Server",
    );

    // Card
    let card_w = 420.min(w - 32);
    let card_h = 344;
    let card = Rect {
        x: (w - card_w) / 2,
        y: header_h + ((h - header_h - card_h) / 2).max(8),
        w: card_w,
        h: card_h,
    };
    canvas.bordered(card, 8.0, 1, BORDER, SURFACE);

    let pad = 28;
    let inner_x = card.x + pad;
    let inner_w = card.w - 2 * pad;
    let mut y = card.y + pad;

    canvas.text(&fonts.bold, 24.0, inner_x, y + 22, TEXT_PRIMARY, "Sign in");
    y += 32;
    canvas.text(
        &fonts.regular,
        14.0,
        inner_x,
        y + 14,
        TEXT_SECONDARY,
        &format!("to the desktop on {}", view.host),
    );
    y += 34;

    let field_h = 40;
    let field =
        |canvas: &mut Canvas, y: i32, label: &str, value: &str, focused: bool, enabled: bool| {
            canvas.text(&fonts.regular, 13.0, inner_x, y + 12, TEXT_SECONDARY, label);
            let r = Rect {
                x: inner_x,
                y: y + 20,
                w: inner_w,
                h: field_h,
            };
            let (border, border_color) = if focused { (2, PRIMARY) } else { (1, BORDER) };
            canvas.bordered(r, 6.0, border, border_color, SURFACE_LIGHT);
            let text_color = if enabled { TEXT_PRIMARY } else { TEXT_MUTED };
            let shown = visible_tail(&fonts.regular, 16.0, value, r.w - 28);
            let baseline = r.y + r.h / 2 + 6;
            canvas.text(&fonts.regular, 16.0, r.x + 12, baseline, text_color, shown);
            if focused {
                let caret_x = r.x + 13 + text_width(&fonts.regular, 16.0, shown);
                canvas.rounded_rect(
                    Rect {
                        x: caret_x,
                        y: r.y + 10,
                        w: 2,
                        h: r.h - 20,
                    },
                    0.0,
                    PRIMARY,
                );
            }
            r
        };

    let username_box = field(
        &mut canvas,
        y,
        "User name",
        view.username,
        !view.focus_secret && view.username_editable && !view.busy,
        view.username_editable,
    );
    y += 20 + field_h + 14;

    let masked: String;
    let secret_shown = if view.secret_masked {
        masked = "\u{2022}".repeat(view.secret.chars().count());
        masked.as_str()
    } else {
        view.secret
    };
    let secret_box = field(
        &mut canvas,
        y,
        view.secret_label,
        secret_shown,
        view.focus_secret && !view.busy,
        true,
    );
    y += 20 + field_h + 22;

    let button = Rect {
        x: inner_x,
        y,
        w: inner_w,
        h: 40,
    };
    let (button_fill, button_text, label) = if view.busy {
        (SURFACE_LIGHT, TEXT_MUTED, "Checking\u{2026}")
    } else {
        (PRIMARY, ON_PRIMARY, "Sign in")
    };
    canvas.rounded_rect(button, 6.0, button_fill);
    let label_w = text_width(&fonts.bold, 15.0, label);
    canvas.text(
        &fonts.bold,
        15.0,
        button.x + (button.w - label_w) / 2,
        button.y + button.h / 2 + 5,
        button_text,
        label,
    );
    y += 40 + 16;

    if let Some((tone, message)) = view.message {
        let color = match tone {
            Tone::Info => INFO,
            Tone::Error => ERROR,
        };
        let shown = visible_tail(&fonts.regular, 13.0, message, inner_w);
        canvas.text(&fonts.regular, 13.0, inner_x, y + 12, color, shown);
    }

    // The certificate fingerprint, so a user who clicked through the
    // client's certificate warning can compare it with what the client saw.
    if let Some(fingerprint) = view.fingerprint {
        let line = format!("Server certificate SHA-256  {fingerprint}");
        let size = 11.0;
        let max = w - 32;
        let mut lines = vec![line.as_str()];
        if text_width(&fonts.regular, size, &line) > max
            && let Some(split) = line
                .char_indices()
                .map(|(i, _)| i)
                .find(|&i| i > line.len() / 2 && line[..i].ends_with(':'))
        {
            lines = vec![&line[..split], &line[split..]];
        }
        let mut baseline = h - 14 - 16 * (lines.len() as i32 - 1);
        for part in lines {
            let part_w = text_width(&fonts.regular, size, part);
            canvas.text(
                &fonts.regular,
                size,
                (w - part_w) / 2,
                baseline,
                TEXT_MUTED,
                part,
            );
            baseline += 16;
        }
    }

    (
        canvas.pixels,
        Layout {
            username_box,
            secret_box,
            button,
        },
    )
}

/// A notice shown in place of the desktop; built for each redraw.
pub struct NoticeView<'a> {
    pub host: &'a str,
    pub title: &'a str,
    pub lines: &'a [String],
    pub fingerprint: Option<&'a str>,
}

/// `text` broken into lines no wider than `max_width`, at spaces.
fn wrap(font: &FontVec, size: f32, text: &str, max_width: i32) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let candidate = if line.is_empty() {
            word.to_string()
        } else {
            format!("{line} {word}")
        };
        if !line.is_empty() && text_width(font, size, &candidate) > max_width {
            lines.push(std::mem::replace(&mut line, word.to_string()));
        } else {
            line = candidate;
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// The header and the certificate fingerprint, as on the login form.
fn frame_chrome(canvas: &mut Canvas, fonts: &LoginFonts, fingerprint: Option<&str>) -> i32 {
    let (w, h) = (canvas.width, canvas.height);
    let header_h = 48.min(h / 8).max(32);
    canvas.rounded_rect(
        Rect {
            x: 0,
            y: 0,
            w,
            h: header_h,
        },
        0.0,
        HEADER_BG,
    );
    canvas.text(
        &fonts.bold,
        18.0,
        20,
        header_h / 2 + 7,
        TEXT_PRIMARY,
        "Lamco RDP Server",
    );
    if let Some(fingerprint) = fingerprint {
        let line = format!("Server certificate SHA-256  {fingerprint}");
        let size = 11.0;
        for (index, part) in wrap(&fonts.regular, size, &line, w - 32).iter().enumerate() {
            let part_w = text_width(&fonts.regular, size, part);
            canvas.text(
                &fonts.regular,
                size,
                (w - part_w) / 2,
                h - 30 + 16 * index as i32,
                TEXT_MUTED,
                part,
            );
        }
    }
    header_h
}

/// Draws a notice: a card with the title, the host and what to do, in the login form's look.
pub fn render_notice(
    fonts: &LoginFonts,
    view: &NoticeView<'_>,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let mut canvas = Canvas::new(width, height);
    let (w, h) = (width as i32, height as i32);
    let header_h = frame_chrome(&mut canvas, fonts, view.fingerprint);

    let card_w = 560.min(w - 32);
    let pad = 28;
    let inner_w = card_w - 2 * pad;
    let body: Vec<String> = view
        .lines
        .iter()
        .flat_map(|line| wrap(&fonts.regular, 15.0, line, inner_w))
        .collect();
    let title = wrap(&fonts.bold, 22.0, view.title, inner_w);
    let card_h = pad * 2 + 30 * title.len() as i32 + 30 + 22 * body.len() as i32;
    let card = Rect {
        x: (w - card_w) / 2,
        y: header_h + ((h - header_h - card_h) / 2).max(8),
        w: card_w,
        h: card_h,
    };
    canvas.bordered(card, 8.0, 1, BORDER, SURFACE);
    // The accent bar marks it as the server's own screen, as the form's button does.
    canvas.rounded_rect(
        Rect {
            x: card.x,
            y: card.y,
            w: 4,
            h: card.h,
        },
        2.0,
        PRIMARY,
    );

    let inner_x = card.x + pad;
    let mut y = card.y + pad;
    for line in &title {
        canvas.text(&fonts.bold, 22.0, inner_x, y + 22, TEXT_PRIMARY, line);
        y += 30;
    }
    canvas.text(
        &fonts.regular,
        13.0,
        inner_x,
        y + 12,
        TEXT_SECONDARY,
        &format!("Remote desktop on {}", view.host),
    );
    y += 30;
    for line in &body {
        canvas.text(&fonts.regular, 15.0, inner_x, y + 15, TEXT_PRIMARY, line);
        y += 22;
    }
    canvas.pixels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn face_index_drops_the_named_instance_fontconfig_adds() {
        // fc-match on RHEL 10: NotoSans[wght].ttf|0 for regular, |262144 for bold.
        assert_eq!(face_index(0), 0);
        assert_eq!(face_index(262_144), 0);
        // Face 2 of a collection, instance 4.
        assert_eq!(face_index(2 | 4 << 16), 2);
    }

    #[test]
    fn renders_a_full_frame_with_hit_areas_inside_it() {
        let Some(fonts) = fonts() else {
            return;
        };
        let view = View {
            host: "debway",
            username: "greg",
            username_editable: true,
            secret_label: "Password",
            secret: "hunter2",
            secret_masked: true,
            focus_secret: true,
            busy: false,
            message: Some((Tone::Error, "Sign-in failed")),
            fingerprint: Some("AB:CD:EF"),
        };
        let (pixels, layout) = render(fonts, &view, 1280, 800);
        assert_eq!(pixels.len(), 1280 * 800 * 4);
        for r in [layout.username_box, layout.secret_box, layout.button] {
            assert!(r.x >= 0 && r.y >= 0 && r.x + r.w <= 1280 && r.y + r.h <= 800);
        }
        assert!(layout.secret_box.y > layout.username_box.y);
        assert!(layout.button.contains(640, layout.button.y + 5));
        // The button is filled with the accent colour (sampled clear of its label).
        let at = ((layout.button.y + 20) as usize * 1280 + (layout.button.x + 10) as usize) * 4;
        assert_eq!(&pixels[at..at + 3], &[PRIMARY[2], PRIMARY[1], PRIMARY[0]]);
    }

    #[test]
    fn a_notice_fills_the_frame_and_wraps_its_lines() {
        let Some(fonts) = fonts() else {
            return;
        };
        let lines = vec![
            "Someone at the computer must allow remote desktop in the dialog on its screen, and \
             leave remembering on so it isn't asked again."
                .to_string(),
        ];
        let view = NoticeView {
            host: "debway",
            title: "Waiting for permission on debway's screen",
            lines: &lines,
            fingerprint: Some("AB:CD:EF"),
        };
        for (w, h) in [(1280, 800), (640, 480)] {
            let pixels = render_notice(fonts, &view, w, h);
            assert_eq!(pixels.len(), (w * h * 4) as usize);
        }
        assert!(wrap(&fonts.regular, 15.0, &lines[0], 300).len() > 1);
        assert!(wrap(&fonts.regular, 15.0, "", 300).is_empty());
    }

    #[test]
    fn a_small_desktop_still_fits_the_form() {
        let Some(fonts) = fonts() else {
            return;
        };
        let view = View {
            host: "h",
            username: "",
            username_editable: true,
            secret_label: "Password",
            secret: "",
            secret_masked: true,
            focus_secret: false,
            busy: true,
            message: None,
            fingerprint: None,
        };
        let (_, layout) = render(fonts, &view, 640, 480);
        assert!(layout.button.y + layout.button.h <= 480);
    }
}
