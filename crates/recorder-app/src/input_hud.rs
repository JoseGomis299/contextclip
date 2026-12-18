//! Visual mouse-click ripples and pressed-key HUD rendered onto an
//! [`RgbaLayer`] for both the live click-through overlay and the recorded video.
//!
//! Raw keystrokes stay in memory only for [`KEY_LIFETIME`] and are never
//! written to disk or logs. Calling [`InputHudState::clear`] immediately drops
//! all buffered input (e.g. when toggled off for privacy before passwords).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use recorder_interaction::{FramePoint, RgbaLayer, Size};

/// How long a mouse click ripple stays visible.
pub const CLICK_LIFETIME: Duration = Duration::from_millis(550);
/// How long a keystroke chip stays visible after its last key press.
pub const KEY_LIFETIME: Duration = Duration::from_millis(1_800);
/// Maximum recent key chips displayed side by side.
const MAX_KEY_CHIPS: usize = 6;
/// Maximum characters accumulated inside a single consecutive typing chip.
const MAX_TYPING_CHARS: usize = 28;
/// Maximum time between consecutive typed characters to merge into one chip.
const TYPING_MERGE_GAP: Duration = Duration::from_millis(1_200);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    /// Distinct high-contrast color per button so viewers and AI clients can
    /// tell left, right, and middle clicks apart in frames.
    pub fn rgb(self) -> [u8; 3] {
        match self {
            Self::Left => [56, 189, 248],   // cyan / sky blue
            Self::Right => [251, 146, 60],  // orange / amber
            Self::Middle => [192, 132, 252], // violet
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyToken {
    /// A single printable character typed without Ctrl/Alt/Win.
    Char(char),
    /// A named special key without Ctrl/Alt/Win (Enter, Esc, Tab, ...).
    Special(String),
    /// A shortcut chord containing Ctrl, Alt, or Win (e.g. `Ctrl+S`).
    Chord(String),
}

#[derive(Clone, Copy, Debug)]
struct ClickEvent {
    screen_x: i32,
    screen_y: i32,
    button: MouseButton,
    at: Instant,
}

#[derive(Clone, Debug)]
struct KeyChip {
    text: String,
    is_typing: bool,
    is_chord: bool,
    at: Instant,
}

/// Active clicks and recent keystrokes to display.
#[derive(Clone, Debug, Default)]
pub struct InputHudState {
    clicks: VecDeque<ClickEvent>,
    keys: VecDeque<KeyChip>,
}

impl InputHudState {
    pub fn is_empty(&self) -> bool {
        self.clicks.is_empty() && self.keys.is_empty()
    }

    pub fn clear(&mut self) {
        self.clicks.clear();
        self.keys.clear();
    }

    pub fn push_click(&mut self, screen_x: i32, screen_y: i32, button: MouseButton, now: Instant) {
        self.clicks.push_back(ClickEvent { screen_x, screen_y, button, at: now });
        while self.clicks.len() > 16 {
            self.clicks.pop_front();
        }
    }

    pub fn push_key(&mut self, token: KeyToken, now: Instant) {
        match token {
            KeyToken::Char(ch) => {
                if let Some(last) = self.keys.back_mut()
                    && last.is_typing
                    && now.saturating_duration_since(last.at) <= TYPING_MERGE_GAP
                {
                    last.text.push(ch);
                    if last.text.chars().count() > MAX_TYPING_CHARS {
                        let tail: String = last
                            .text
                            .chars()
                            .rev()
                            .take(MAX_TYPING_CHARS - 1)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect();
                        last.text = format!("~{tail}");
                    }
                    last.at = now;
                    return;
                }
                self.keys.push_back(KeyChip { text: ch.to_string(), is_typing: true, is_chord: false, at: now });
            }
            KeyToken::Special(label) => {
                self.keys.push_back(KeyChip { text: label, is_typing: false, is_chord: false, at: now });
            }
            KeyToken::Chord(label) => {
                self.keys.push_back(KeyChip { text: label, is_typing: false, is_chord: true, at: now });
            }
        }
        while self.keys.len() > MAX_KEY_CHIPS {
            self.keys.pop_front();
        }
    }

    pub fn prune(&mut self, now: Instant) {
        while self.clicks.front().is_some_and(|c| now.saturating_duration_since(c.at) >= CLICK_LIFETIME) {
            self.clicks.pop_front();
        }
        while self.keys.front().is_some_and(|k| now.saturating_duration_since(k.at) >= KEY_LIFETIME) {
            self.keys.pop_front();
        }
    }

    /// Labels currently visible at `now`, with `(label, is_chord)`.
    pub fn visible_key_labels(&self, now: Instant) -> Vec<(String, bool)> {
        self.keys
            .iter()
            .filter(|k| now.saturating_duration_since(k.at) < KEY_LIFETIME)
            .map(|k| (k.text.clone(), k.is_chord))
            .collect()
    }
}

/// Converts a Win32 virtual key + modifier state + optional Unicode translation
/// into a displayable [`KeyToken`]. Standalone modifier presses return `None`.
pub fn format_key_token(
    vk: u32,
    unicode: Option<char>,
    ctrl: bool,
    alt: bool,
    shift: bool,
    win: bool,
) -> Option<KeyToken> {
    // Ignore standalone modifier keys (Shift, Ctrl, Alt, Win).
    if matches!(vk, 0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5) {
        return None;
    }

    let special = special_key_name(vk);
    let has_chord_mod = ctrl || alt || win;

    if !has_chord_mod {
        if let Some(name) = special {
            return Some(if shift && !matches!(name, "Space") {
                KeyToken::Chord(format!("Shift+{name}"))
            } else {
                KeyToken::Special(name.to_owned())
            });
        }
        if let Some(ch) = unicode.filter(|c| !c.is_control()) {
            return Some(KeyToken::Char(ch));
        }
        if let Some(fallback) = fallback_vk_char(vk, shift) {
            return Some(KeyToken::Char(fallback));
        }
        return None;
    }

    let key_name = if let Some(name) = special {
        name.to_owned()
    } else if let Some(name) = chord_vk_name(vk) {
        name
    } else if let Some(ch) = unicode.filter(|c| !c.is_control()) {
        ch.to_ascii_uppercase().to_string()
    } else {
        return None;
    };

    let mut parts = Vec::with_capacity(5);
    if ctrl {
        parts.push("Ctrl");
    }
    if alt {
        parts.push("Alt");
    }
    if shift {
        parts.push("Shift");
    }
    if win {
        parts.push("Win");
    }
    parts.push(&key_name);
    Some(KeyToken::Chord(parts.join("+")))
}

fn special_key_name(vk: u32) -> Option<&'static str> {
    match vk {
        0x08 => Some("Bksp"),
        0x09 => Some("Tab"),
        0x0D => Some("Enter"),
        0x1B => Some("Esc"),
        0x20 => Some("Space"),
        0x21 => Some("PgUp"),
        0x22 => Some("PgDn"),
        0x23 => Some("End"),
        0x24 => Some("Home"),
        0x25 => Some("Left"),
        0x26 => Some("Up"),
        0x27 => Some("Right"),
        0x28 => Some("Down"),
        0x2D => Some("Ins"),
        0x2E => Some("Del"),
        0x70 => Some("F1"),
        0x71 => Some("F2"),
        0x72 => Some("F3"),
        0x73 => Some("F4"),
        0x74 => Some("F5"),
        0x75 => Some("F6"),
        0x76 => Some("F7"),
        0x77 => Some("F8"),
        0x78 => Some("F9"),
        0x79 => Some("F10"),
        0x7A => Some("F11"),
        0x7B => Some("F12"),
        _ => None,
    }
}

fn chord_vk_name(vk: u32) -> Option<String> {
    match vk {
        0x30..=0x39 | 0x41..=0x5A => Some((vk as u8 as char).to_string()),
        0xBA => Some(";".into()),
        0xBB => Some("=".into()),
        0xBC => Some(",".into()),
        0xBD => Some("-".into()),
        0xBE => Some(".".into()),
        0xBF => Some("/".into()),
        0xC0 => Some("`".into()),
        0xDB => Some("[".into()),
        0xDC => Some("\\".into()),
        0xDD => Some("]".into()),
        0xDE => Some("'".into()),
        _ => None,
    }
}

fn fallback_vk_char(vk: u32, shift: bool) -> Option<char> {
    match vk {
        0x30..=0x39 => Some(vk as u8 as char),
        0x41..=0x5A => {
            let c = vk as u8 as char;
            Some(if shift { c } else { c.to_ascii_lowercase() })
        }
        _ => None,
    }
}

/// Renders active click ripples and keystroke HUD chips onto a transparent
/// `size` layer. `map_point` converts desktop screen pixels into layer pixels.
pub fn render_input_hud(
    hud: &InputHudState,
    now: Instant,
    size: Size,
    map_point: impl Fn(i32, i32) -> Option<FramePoint>,
) -> RgbaLayer {
    let (w, h) = (size.width(), size.height());
    let mut pixels = vec![0u8; w as usize * h as usize * 4];

    // 1. Click ripples at mapped positions.
    for click in &hud.clicks {
        let age = now.saturating_duration_since(click.at);
        if age >= CLICK_LIFETIME {
            continue;
        }
        let Some(pt) = map_point(click.screen_x, click.screen_y) else { continue };
        let t = (age.as_secs_f32() / CLICK_LIFETIME.as_secs_f32()).clamp(0.0, 1.0);
        let alpha = ((1.0 - t) * 235.0).round() as u8;
        let rgb = click.button.rgb();
        let outer_r = 10.0 + t * 24.0;
        let ring_thickness = 3.5;
        let dot_r = 4.5 * (1.0 - t * 0.4);
        draw_click_ripple(&mut pixels, w, h, pt.x as f32, pt.y as f32, outer_r, ring_thickness, dot_r, rgb, alpha);
    }

    // 2. Keystroke chips centered near the bottom of the layer.
    let active_keys: Vec<&KeyChip> = hud
        .keys
        .iter()
        .filter(|k| now.saturating_duration_since(k.at) < KEY_LIFETIME)
        .collect();
    if !active_keys.is_empty() && w >= 64 && h >= 48 {
        draw_key_hud(&mut pixels, w, h, &active_keys, now);
    }

    RgbaLayer::from_pixels(size, pixels).expect("sized")
}

#[allow(clippy::too_many_arguments)]
fn draw_click_ripple(
    pixels: &mut [u8],
    w: u32,
    h: u32,
    cx: f32,
    cy: f32,
    outer_r: f32,
    thickness: f32,
    dot_r: f32,
    rgb: [u8; 3],
    alpha: u8,
) {
    let bound = outer_r + thickness + 2.0;
    let x0 = (cx - bound).floor().max(0.0) as u32;
    let y0 = (cy - bound).floor().max(0.0) as u32;
    let x1 = (cx + bound).ceil().min((w - 1) as f32) as u32;
    let y1 = (cy + bound).ceil().min((h - 1) as f32) as u32;
    let inner_r = (outer_r - thickness).max(0.0);

    for y in y0..=y1 {
        for x in x0..=x1 {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let d = (dx * dx + dy * dy).sqrt();
            let px_alpha = if d <= dot_r {
                alpha
            } else if d >= inner_r && d <= outer_r {
                alpha
            } else if d > dot_r && d < inner_r {
                (alpha as u32 * 55 / 255) as u8
            } else {
                0
            };
            if px_alpha > 0 {
                blend_pixel(pixels, w, x, y, [rgb[0], rgb[1], rgb[2], px_alpha]);
            }
        }
    }
}

fn draw_key_hud(pixels: &mut [u8], w: u32, h: u32, chips: &[&KeyChip], now: Instant) {
    const SCALE: u32 = 2;
    const GLYPH_W: u32 = 5 * SCALE;
    const GLYPH_H: u32 = 7 * SCALE;
    const CHAR_STEP: u32 = GLYPH_W + SCALE;
    const PAD_X: u32 = 12;
    const PAD_Y: u32 = 8;
    const CHIP_GAP: u32 = 8;
    const BOTTOM_MARGIN: u32 = 24;

    let chip_h = GLYPH_H + PAD_Y * 2;
    let all_widths: Vec<u32> = chips
        .iter()
        .map(|chip| {
            let n = chip.text.chars().count().max(1) as u32;
            PAD_X * 2 + n * CHAR_STEP - SCALE
        })
        .collect();
    // Keep the newest chips that fit within the layer width.
    let max_w = w.saturating_sub(16);
    let mut start = chips.len();
    let mut total_w = 0u32;
    while start > 0 {
        let next_w = all_widths[start - 1];
        let added = if start == chips.len() { next_w } else { next_w + CHIP_GAP };
        if total_w + added > max_w && start < chips.len() {
            break;
        }
        total_w += added;
        start -= 1;
    }
    let chips = &chips[start..];
    let widths = &all_widths[start..];

    let mut cur_x = if total_w < w { (w - total_w) / 2 } else { 8 };
    let top_y = h.saturating_sub(chip_h + BOTTOM_MARGIN);

    for (chip, &chip_w) in chips.iter().zip(widths) {
        if cur_x + chip_w > w {
            break;
        }
        let age = now.saturating_duration_since(chip.at);
        let fade_start = KEY_LIFETIME.saturating_sub(Duration::from_millis(400));
        let opacity = if age <= fade_start {
            1.0
        } else {
            let rem = KEY_LIFETIME.saturating_sub(age).as_secs_f32();
            (rem / 0.4).clamp(0.0, 1.0)
        };
        let bg_a = (220.0 * opacity).round() as u8;
        let border_a = (240.0 * opacity).round() as u8;
        let fg_a = (255.0 * opacity).round() as u8;
        let border_rgb = if chip.is_chord { [56, 189, 248] } else { [96, 96, 110] };

        // Rounded chip background + 1px border.
        for ly in 0..chip_h {
            for lx in 0..chip_w {
                let Some(dist) = rounded_dist(lx, ly, chip_w, chip_h, 7) else { continue };
                let rgba = if dist <= 1.2 {
                    [border_rgb[0], border_rgb[1], border_rgb[2], border_a]
                } else {
                    [20, 20, 24, bg_a]
                };
                blend_pixel(pixels, w, cur_x + lx, top_y + ly, rgba);
            }
        }

        // Crisp 2x scaled 5x7 glyphs.
        let mut gx = cur_x + PAD_X;
        let gy = top_y + PAD_Y;
        for ch in chip.text.chars() {
            let rows = glyph_5x7(ch);
            for (row_idx, &bits) in rows.iter().enumerate() {
                for col in 0..5u32 {
                    if (bits >> (4 - col)) & 1 != 0 {
                        for sy in 0..SCALE {
                            for sx in 0..SCALE {
                                blend_pixel(
                                    pixels,
                                    w,
                                    gx + col * SCALE + sx,
                                    gy + row_idx as u32 * SCALE + sy,
                                    [250, 250, 250, fg_a],
                                );
                            }
                        }
                    }
                }
            }
            gx += CHAR_STEP;
        }

        cur_x += chip_w + CHIP_GAP;
    }
}

fn blend_pixel(pixels: &mut [u8], w: u32, x: u32, y: u32, src: [u8; 4]) {
    let idx = (y as usize * w as usize + x as usize) * 4;
    let dst = &mut pixels[idx..idx + 4];
    let (sa, da) = (u32::from(src[3]), u32::from(dst[3]));
    if sa == 0 {
        return;
    }
    let below = da * (255 - sa);
    let out_a_255 = sa * 255 + below;
    for i in 0..3 {
        let c = u32::from(src[i]) * sa * 255 + u32::from(dst[i]) * below;
        dst[i] = ((c + out_a_255 / 2) / out_a_255) as u8;
    }
    dst[3] = ((out_a_255 + 127) / 255) as u8;
}

fn rounded_dist(x: u32, y: u32, w: u32, h: u32, radius: u32) -> Option<f32> {
    let r = radius.min(w / 2).min(h / 2) as f32;
    let px = x as f32 + 0.5;
    let py = y as f32 + 0.5;
    let wf = w as f32;
    let hf = h as f32;
    let dx = (r - px).max(0.0).max(px - (wf - r));
    let dy = (r - py).max(0.0).max(py - (hf - r));
    if dx > 0.0 && dy > 0.0 {
        let d = (dx * dx + dy * dy).sqrt();
        (d <= r).then_some(r - d)
    } else {
        let edge = px.min(wf - px).min(py).min(hf - py);
        (edge >= 0.0).then_some(edge)
    }
}

/// Minimal crisp 5x7 bitmap font for printable ASCII + common Spanish letters.
fn glyph_5x7(ch: char) -> [u8; 7] {
    let normalized = match ch {
        'á' | 'à' | 'ä' | 'â' => 'a',
        'é' | 'è' | 'ë' | 'ê' => 'e',
        'í' | 'ì' | 'ï' | 'î' => 'i',
        'ó' | 'ò' | 'ö' | 'ô' => 'o',
        'ú' | 'ù' | 'ü' | 'û' => 'u',
        'Á' | 'À' | 'Ä' | 'Â' => 'A',
        'É' | 'È' | 'Ë' | 'Ê' => 'E',
        'Í' | 'Ì' | 'Ï' | 'Î' => 'I',
        'Ó' | 'Ò' | 'Ö' | 'Ô' => 'O',
        'Ú' | 'Ù' | 'Ü' | 'Û' => 'U',
        'ñ' => return [0x0E, 0x00, 0x16, 0x19, 0x11, 0x11, 0x11],
        'Ñ' => return [0x0E, 0x00, 0x11, 0x19, 0x15, 0x13, 0x11],
        '¡' => '!',
        '¿' => '?',
        other => other,
    };
    match normalized {
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '"' => [0x0A, 0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00],
        '#' => [0x0A, 0x1F, 0x0A, 0x0A, 0x1F, 0x0A, 0x00],
        '$' => [0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04],
        '%' => [0x19, 0x19, 0x02, 0x04, 0x08, 0x13, 0x13],
        '&' => [0x0C, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0D],
        '\'' => [0x04, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00],
        '(' => [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
        ')' => [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
        '*' => [0x00, 0x0A, 0x04, 0x1F, 0x04, 0x0A, 0x00],
        '+' => [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x04, 0x04, 0x08],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x06],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        ':' => [0x00, 0x06, 0x06, 0x00, 0x06, 0x06, 0x00],
        ';' => [0x00, 0x06, 0x06, 0x00, 0x06, 0x06, 0x04],
        '<' => [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
        '=' => [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
        '>' => [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
        '?' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
        '@' => [0x0E, 0x11, 0x17, 0x15, 0x17, 0x10, 0x0E],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '[' => [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
        '\\' => [0x10, 0x10, 0x08, 0x04, 0x02, 0x01, 0x01],
        ']' => [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
        '^' => [0x04, 0x0A, 0x11, 0x00, 0x00, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
        '`' => [0x08, 0x04, 0x02, 0x00, 0x00, 0x00, 0x00],
        'a' => [0x00, 0x00, 0x0E, 0x01, 0x0F, 0x11, 0x0F],
        'b' => [0x10, 0x10, 0x16, 0x19, 0x11, 0x11, 0x1E],
        'c' => [0x00, 0x00, 0x0E, 0x10, 0x10, 0x11, 0x0E],
        'd' => [0x01, 0x01, 0x0D, 0x13, 0x11, 0x11, 0x0F],
        'e' => [0x00, 0x00, 0x0E, 0x11, 0x1F, 0x10, 0x0E],
        'f' => [0x06, 0x09, 0x08, 0x1C, 0x08, 0x08, 0x08],
        'g' => [0x00, 0x0F, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        'h' => [0x10, 0x10, 0x16, 0x19, 0x11, 0x11, 0x11],
        'i' => [0x04, 0x00, 0x0C, 0x04, 0x04, 0x04, 0x0E],
        'j' => [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0C],
        'k' => [0x10, 0x10, 0x12, 0x14, 0x18, 0x14, 0x12],
        'l' => [0x0C, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'm' => [0x00, 0x00, 0x1A, 0x15, 0x15, 0x11, 0x11],
        'n' => [0x00, 0x00, 0x16, 0x19, 0x11, 0x11, 0x11],
        'o' => [0x00, 0x00, 0x0E, 0x11, 0x11, 0x11, 0x0E],
        'p' => [0x00, 0x00, 0x1E, 0x11, 0x1E, 0x10, 0x10],
        'q' => [0x00, 0x00, 0x0D, 0x13, 0x0F, 0x01, 0x01],
        'r' => [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
        's' => [0x00, 0x00, 0x0E, 0x10, 0x0E, 0x01, 0x1E],
        't' => [0x08, 0x08, 0x1C, 0x08, 0x08, 0x09, 0x06],
        'u' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0D],
        'v' => [0x00, 0x00, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'w' => [0x00, 0x00, 0x11, 0x11, 0x15, 0x15, 0x0A],
        'x' => [0x00, 0x00, 0x11, 0x0A, 0x04, 0x0A, 0x11],
        'y' => [0x00, 0x00, 0x11, 0x11, 0x0F, 0x01, 0x0E],
        'z' => [0x00, 0x00, 0x1F, 0x02, 0x04, 0x08, 0x1F],
        '{' => [0x02, 0x04, 0x04, 0x08, 0x04, 0x04, 0x02],
        '|' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '}' => [0x08, 0x04, 0x04, 0x02, 0x04, 0x04, 0x08],
        '~' => [0x00, 0x00, 0x08, 0x15, 0x02, 0x00, 0x00],
        _ => [0x0E, 0x11, 0x01, 0x06, 0x04, 0x00, 0x04],
    }
}
