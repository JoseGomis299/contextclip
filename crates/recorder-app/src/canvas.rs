//! Canvas tools: keys, palette layout and the palette picture.

use recorder_interaction::{Color, FramePoint, Mark, PixelRect, RgbaLayer, Size, Tool, render_marks};

use crate::config::Config;
use crate::pixels::blend_over;
use crate::toolbar::close_drawing_tooltip;

/// Colours on keys 1–6.
pub const PALETTE: [Color; 6] = [
    Color { r: 230, g: 30, b: 40 },
    Color { r: 255, g: 210, b: 0 },
    Color { r: 40, g: 200, b: 70 },
    Color { r: 30, g: 120, b: 255 },
    Color { r: 255, g: 255, b: 255 },
    Color { r: 0, g: 0, b: 0 },
];

const PEN_WIDTH: u32 = 4;
const ERASER_WIDTH: u32 = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    Pen,
    Arrow,
    Eraser,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasKey {
    Tool(ToolKind),
    /// Index into [`PALETTE`].
    Color(usize),
    Undo,
}

/// Maps a key press in the canvas window: P, A, E, 1–6 (also numpad), Ctrl+Z.
pub fn canvas_key(virtual_key: u32, ctrl: bool) -> Option<CanvasKey> {
    const NUMPAD_1: u32 = 0x61;
    match (virtual_key, ctrl) {
        (0x5A, true) => Some(CanvasKey::Undo),
        (_, true) => None,
        (0x50, false) => Some(CanvasKey::Tool(ToolKind::Pen)),
        (0x41, false) => Some(CanvasKey::Tool(ToolKind::Arrow)),
        (0x45, false) => Some(CanvasKey::Tool(ToolKind::Eraser)),
        (0x31..=0x36, false) => Some(CanvasKey::Color((virtual_key - 0x31) as usize)),
        (NUMPAD_1..=0x66, false) => Some(CanvasKey::Color((virtual_key - NUMPAD_1) as usize)),
        _ => None,
    }
}

/// The selected tool and colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Brush {
    kind: Option<ToolKind>,
    color: usize,
}

impl Brush {
    pub fn kind(&self) -> ToolKind {
        self.kind.unwrap_or(ToolKind::Pen)
    }

    /// Applies a tool or colour choice; `Undo` is the canvas's business.
    pub fn apply(&mut self, key: CanvasKey) {
        match key {
            CanvasKey::Tool(kind) => self.kind = Some(kind),
            CanvasKey::Color(index) if index < PALETTE.len() => self.color = index,
            _ => {}
        }
    }

    pub fn tool(&self) -> Tool {
        let color = PALETTE[self.color];
        match self.kind() {
            ToolKind::Pen => Tool::Pen { color, width: PEN_WIDTH },
            ToolKind::Arrow => Tool::Arrow { color, width: PEN_WIDTH },
            ToolKind::Eraser => Tool::Eraser { width: ERASER_WIDTH },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteItem {
    Tool(ToolKind),
    Color(usize),
    Undo,
}

impl PaletteItem {
    pub fn tooltip(self) -> String {
        match self {
            Self::Tool(ToolKind::Pen) => "Draw freehand (P)".into(),
            Self::Tool(ToolKind::Arrow) => "Draw an arrow (A)".into(),
            Self::Tool(ToolKind::Eraser) => "Erase marks (E)".into(),
            Self::Color(index) => format!("Select ink color ({})", index + 1),
            Self::Undo => "Undo the last mark (Ctrl+Z)".into(),
        }
    }
}

/// Top-left corner of the palette in window pixels.
pub const PALETTE_ORIGIN: (u32, u32) = (16, 16);
const BUTTON: u32 = 40;
const STEP: u32 = 46;
const ITEMS: usize = 10;

fn item(index: usize) -> PaletteItem {
    match index {
        0 => PaletteItem::Tool(ToolKind::Pen),
        1 => PaletteItem::Tool(ToolKind::Arrow),
        2 => PaletteItem::Tool(ToolKind::Eraser),
        9 => PaletteItem::Undo,
        n => PaletteItem::Color(n - 3),
    }
}

fn button_rect(slot: u32) -> PixelRect {
    PixelRect { x: PALETTE_ORIGIN.0 + slot * STEP, y: PALETTE_ORIGIN.1, width: BUTTON, height: BUTTON }
}

fn contains(r: PixelRect, x: i32, y: i32) -> bool {
    (r.x as i32..(r.x + r.width) as i32).contains(&x) && (r.y as i32..(r.y + r.height) as i32).contains(&y)
}

/// Palette tools, colors and undo, left to right after the close button.
pub fn palette_items() -> impl Iterator<Item = (PaletteItem, PixelRect)> {
    (0..ITEMS).map(|i| (item(i), button_rect(i as u32 + 1)))
}

/// The tool, color or undo button under a window pixel.
pub fn palette_hit(x: i32, y: i32) -> Option<PaletteItem> {
    palette_items().find(|(_, r)| contains(*r, x, y)).map(|(item, _)| item)
}

/// Close is first so it remains visible even on narrow captures.
pub fn close_hit(x: i32, y: i32) -> bool {
    contains(button_rect(0), x, y)
}

pub fn close_tooltip(config: &Config) -> String {
    close_drawing_tooltip(config)
}

/// The palette strip, to draw at [`PALETTE_ORIGIN`], highlighting `brush`.
pub fn render_palette(brush: &Brush) -> RgbaLayer {
    let size = Size::new(STEP * ITEMS as u32 + BUTTON, BUTTON).expect("non-empty");
    let mut background = vec![0u8; size.width() as usize * size.height() as usize * 4];
    let mut icons = Vec::new();
    let white = Color { r: 255, g: 255, b: 255 };
    let at = |x: u32, y: u32| FramePoint { x, y };
    let buttons = std::iter::once(None).chain(palette_items().map(|(item, _)| Some(item)));
    for (index, entry) in buttons.enumerate() {
        let left = index as u32 * STEP;
        let selected = entry == Some(PaletteItem::Tool(brush.kind())) || entry == Some(PaletteItem::Color(brush.color));
        for y in 0..BUTTON {
            for x in 0..BUTTON {
                let edge = x < 3 || y < 3 || x >= BUTTON - 3 || y >= BUTTON - 3;
                let rgba = if entry.is_none() {
                    [155, 32, 40, 250]
                } else if selected && edge {
                    [255, 255, 255, 255]
                } else {
                    [45, 45, 48, 235]
                };
                let i = (y as usize * size.width() as usize + (left + x) as usize) * 4;
                background[i..i + 4].copy_from_slice(&rgba);
            }
        }
        let c = left + BUTTON / 2;
        let icon = match entry {
            Some(PaletteItem::Tool(ToolKind::Pen)) => {
                Mark::Pen { color: white, width: 4, points: vec![at(c - 10, 28), at(c - 3, 14), at(c + 3, 26), at(c + 10, 12)] }
            }
            Some(PaletteItem::Tool(ToolKind::Arrow)) => Mark::Arrow { color: white, width: 3, from: at(c - 11, 29), to: at(c + 11, 11) },
            Some(PaletteItem::Tool(ToolKind::Eraser)) => {
                Mark::Pen { color: Color { r: 255, g: 170, b: 190 }, width: 12, points: vec![at(c - 7, 20), at(c + 7, 20)] }
            }
            Some(PaletteItem::Color(n)) => Mark::Pen { color: PALETTE[n], width: 22, points: vec![at(c, 20)] },
            Some(PaletteItem::Undo) => Mark::Arrow { color: white, width: 3, from: at(c + 11, 20), to: at(c - 11, 20) },
            None => {
                icons.push(Mark::Pen { color: white, width: 4, points: vec![at(c - 8, 12), at(c + 8, 28)] });
                Mark::Pen { color: white, width: 4, points: vec![at(c + 8, 12), at(c - 8, 28)] }
            }
        };
        icons.push(icon);
    }
    let background = RgbaLayer::from_pixels(size, background).expect("sized");
    blend_over(&background, &render_marks(&icons, size))
}
