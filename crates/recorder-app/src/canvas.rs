//! Canvas tools: keys, palette layout and picture, the brush ring, and the
//! board that turns pointer and key input into marks and window damage.

use recorder_interaction::{
    Color, FramePoint, FrozenCanvas, Mark, PixelRect, PreviewPoint, PreviewRect, RgbaLayer, Size, Tool, brush_covers,
    render_marks,
};

use crate::config::Config;
use crate::pixels::{blend_over, canvas_window_damage, compose_canvas_region_with, to_frame};
use crate::session::Frame;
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

/// Brush and eraser sizes in frame pixels, stepped by [ and ], the palette
/// buttons or the mouse wheel.
pub const SIZES: [u32; 14] = [1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 128];

/// Starting sizes for strokes and shapes, the highlighter and the eraser.
const DEFAULT_SIZES: [u32; 3] = [4, 24, 24];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    Pen,
    Highlighter,
    Line,
    Arrow,
    Rectangle,
    Ellipse,
    Eraser,
}

impl ToolKind {
    /// In palette order.
    pub const ALL: [Self; 7] = [Self::Pen, Self::Highlighter, Self::Line, Self::Arrow, Self::Rectangle, Self::Ellipse, Self::Eraser];

    /// Tools in one family share a size.
    fn family(self) -> usize {
        match self {
            Self::Highlighter => 1,
            Self::Eraser => 2,
            _ => 0,
        }
    }

    fn virtual_key(self) -> u32 {
        u32::from(match self {
            Self::Pen => b'P',
            Self::Highlighter => b'H',
            Self::Line => b'L',
            Self::Arrow => b'A',
            Self::Rectangle => b'R',
            Self::Ellipse => b'O',
            Self::Eraser => b'E',
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasKey {
    Tool(ToolKind),
    /// Index into [`PALETTE`].
    Color(usize),
    Undo,
    Redo,
    /// Clears every mark as one undoable step.
    Clear,
    Smaller,
    Larger,
}

/// Maps a key press in the canvas window without Shift; see [`canvas_shortcut`].
pub fn canvas_key(virtual_key: u32, ctrl: bool) -> Option<CanvasKey> {
    canvas_shortcut(virtual_key, ctrl, false)
}

/// Maps a key press in the canvas window: P, H, L, A, R, O, E for tools,
/// 1–6 (also numpad) for colours, Delete to clear, Ctrl+Z to undo and
/// Ctrl+Y or Ctrl+Shift+Z to redo. Size keys arrive as characters
/// ([`canvas_char`]). Alt combinations never reach here, so the global
/// Ctrl+Alt shortcuts stay free.
pub fn canvas_shortcut(virtual_key: u32, ctrl: bool, shift: bool) -> Option<CanvasKey> {
    const NUMPAD_1: u32 = 0x61;
    const DELETE: u32 = 0x2E;
    match (virtual_key, ctrl) {
        (0x5A, true) if shift => Some(CanvasKey::Redo),
        (0x5A, true) => Some(CanvasKey::Undo),
        (0x59, true) => Some(CanvasKey::Redo),
        (_, true) => None,
        (DELETE, false) => Some(CanvasKey::Clear),
        (0x31..=0x36, false) => Some(CanvasKey::Color((virtual_key - 0x31) as usize)),
        (NUMPAD_1..=0x66, false) => Some(CanvasKey::Color((virtual_key - NUMPAD_1) as usize)),
        _ => ToolKind::ALL.into_iter().find(|kind| kind.virtual_key() == virtual_key).map(CanvasKey::Tool),
    }
}

/// Maps a typed character: [ or - for a smaller brush, ] + or = for a larger
/// one. Characters follow the keyboard layout, unlike virtual keys.
pub fn canvas_char(ch: char) -> Option<CanvasKey> {
    match ch {
        '[' | '-' => Some(CanvasKey::Smaller),
        ']' | '+' | '=' => Some(CanvasKey::Larger),
        _ => None,
    }
}

/// The selected tool, colour and a size per tool family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Brush {
    kind: ToolKind,
    color: usize,
    sizes: [u32; 3],
}

impl Default for Brush {
    fn default() -> Self {
        Self { kind: ToolKind::Pen, color: 0, sizes: DEFAULT_SIZES }
    }
}

impl Brush {
    pub fn kind(&self) -> ToolKind {
        self.kind
    }

    /// Width in frame pixels of the selected tool.
    pub fn size(&self) -> u32 {
        self.sizes[self.kind.family()]
    }

    /// The ink colour, `None` for the eraser.
    pub fn ink(&self) -> Option<Color> {
        (self.kind != ToolKind::Eraser).then_some(PALETTE[self.color])
    }

    /// Steps the selected tool's size through [`SIZES`], clamping at the ends.
    pub fn resize(&mut self, steps: i32) {
        let size = &mut self.sizes[self.kind.family()];
        let current = SIZES.iter().position(|&s| s >= *size).unwrap_or(SIZES.len() - 1) as i64;
        *size = SIZES[(current + i64::from(steps)).clamp(0, SIZES.len() as i64 - 1) as usize];
    }

    /// Applies a tool, colour or size choice; history keys are the canvas's business.
    /// A colour chosen while erasing switches back to the pen.
    pub fn apply(&mut self, key: CanvasKey) {
        match key {
            CanvasKey::Tool(kind) => self.kind = kind,
            CanvasKey::Color(index) if index < PALETTE.len() => {
                self.color = index;
                if self.kind == ToolKind::Eraser {
                    self.kind = ToolKind::Pen;
                }
            }
            CanvasKey::Smaller => self.resize(-1),
            CanvasKey::Larger => self.resize(1),
            _ => {}
        }
    }

    pub fn tool(&self) -> Tool {
        let (color, width) = (PALETTE[self.color], self.size());
        match self.kind {
            ToolKind::Pen => Tool::Pen { color, width },
            ToolKind::Highlighter => Tool::Highlighter { color, width },
            ToolKind::Line => Tool::Line { color, width },
            ToolKind::Arrow => Tool::Arrow { color, width },
            ToolKind::Rectangle => Tool::Rectangle { color, width },
            ToolKind::Ellipse => Tool::Ellipse { color, width },
            ToolKind::Eraser => Tool::Eraser { width },
        }
    }

    fn at_smallest(&self) -> bool {
        self.size() <= SIZES[0]
    }

    fn at_largest(&self) -> bool {
        self.size() >= SIZES[SIZES.len() - 1]
    }

    /// What the size controls change, for tooltips: (noun, thinner, thicker).
    fn size_words(&self) -> (&'static str, &'static str, &'static str) {
        match self.kind.family() {
            1 => ("highlighter", "Thinner", "Thicker"),
            2 => ("eraser", "Smaller", "Larger"),
            _ => ("stroke", "Thinner", "Thicker"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteItem {
    Tool(ToolKind),
    Color(usize),
    Smaller,
    /// Shows the current size; hovering explains how to change it.
    Size,
    Larger,
    Undo,
    Redo,
    Clear,
}

impl PaletteItem {
    /// What the control does and its shortcut, for the hover tip.
    pub fn tooltip(self, brush: &Brush) -> String {
        let (noun, thinner, thicker) = brush.size_words();
        match self {
            Self::Tool(ToolKind::Pen) => "Draw freehand (P)".into(),
            Self::Tool(ToolKind::Highlighter) => "Highlight with translucent ink (H)".into(),
            Self::Tool(ToolKind::Line) => "Draw a straight line (L) · hold Shift to snap to 45°".into(),
            Self::Tool(ToolKind::Arrow) => "Draw an arrow (A) · hold Shift to snap to 45°".into(),
            Self::Tool(ToolKind::Rectangle) => "Draw a rectangle outline (R) · hold Shift for a square".into(),
            Self::Tool(ToolKind::Ellipse) => "Draw an ellipse outline (O) · hold Shift for a circle".into(),
            Self::Tool(ToolKind::Eraser) => "Erase marks (E)".into(),
            Self::Color(index) => format!("Select ink color ({})", index + 1),
            Self::Smaller => format!("{thinner} {noun} ([ or -, or scroll down)"),
            Self::Size => {
                let mut name = noun.to_string();
                name[..1].make_ascii_uppercase();
                format!("{name} size: {} px ([ ] or the mouse wheel)", brush.size())
            }
            Self::Larger => format!("{thicker} {noun} (] or +, or scroll up)"),
            Self::Undo => "Undo the last mark (Ctrl+Z)".into(),
            Self::Redo => "Redo (Ctrl+Y or Ctrl+Shift+Z)".into(),
            Self::Clear => "Clear all marks (Delete) · Ctrl+Z brings them back".into(),
        }
    }
}

/// Top-left corner of the palette in window pixels.
pub const PALETTE_ORIGIN: (u32, u32) = (16, 16);
const BUTTON: u32 = 40;
const STEP: u32 = 46;
/// Extra space between groups of related buttons.
const GAP: u32 = 10;
const ROW: u32 = 46;
const TOOLS_X: u32 = STEP + GAP;
const ACTIONS_X: u32 = TOOLS_X + ToolKind::ALL.len() as u32 * STEP + GAP;
const SIZE_X: u32 = TOOLS_X + PALETTE.len() as u32 * STEP + GAP;
const PALETTE_WIDTH: u32 = ACTIONS_X + 2 * STEP + BUTTON;
const PALETTE_HEIGHT: u32 = ROW + BUTTON;

/// Each control and its top-left corner inside the palette. The top row holds
/// close, the tools, then history; the second row colours, then size.
fn layout() -> impl Iterator<Item = (PaletteItem, u32, u32)> {
    let tools = ToolKind::ALL.into_iter().enumerate().map(|(i, kind)| (PaletteItem::Tool(kind), TOOLS_X + i as u32 * STEP, 0));
    let history = [PaletteItem::Undo, PaletteItem::Redo, PaletteItem::Clear].into_iter().enumerate()
        .map(|(i, item)| (item, ACTIONS_X + i as u32 * STEP, 0));
    let colors = (0..PALETTE.len()).map(|i| (PaletteItem::Color(i), TOOLS_X + i as u32 * STEP, ROW));
    let size = [PaletteItem::Smaller, PaletteItem::Size, PaletteItem::Larger].into_iter().enumerate()
        .map(|(i, item)| (item, SIZE_X + i as u32 * STEP, ROW));
    tools.chain(history).chain(colors).chain(size)
}

fn window_rect(x: u32, y: u32) -> PixelRect {
    PixelRect { x: PALETTE_ORIGIN.0 + x, y: PALETTE_ORIGIN.1 + y, width: BUTTON, height: BUTTON }
}

fn contains(r: PixelRect, x: i32, y: i32) -> bool {
    (i64::from(r.x)..i64::from(r.x + r.width)).contains(&i64::from(x))
        && (i64::from(r.y)..i64::from(r.y + r.height)).contains(&i64::from(y))
}

/// Palette controls and their window rectangles, after the close button.
pub fn palette_items() -> impl Iterator<Item = (PaletteItem, PixelRect)> {
    layout().map(|(item, x, y)| (item, window_rect(x, y)))
}

/// The palette control under a window pixel.
pub fn palette_hit(x: i32, y: i32) -> Option<PaletteItem> {
    palette_items().find(|(_, r)| contains(*r, x, y)).map(|(item, _)| item)
}

/// Close is first so it remains visible even on narrow captures.
pub fn close_hit(x: i32, y: i32) -> bool {
    contains(window_rect(0, 0), x, y)
}

pub fn close_tooltip(config: &Config) -> String {
    close_drawing_tooltip(config)
}

/// Everything the palette picture depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaletteView {
    pub brush: Brush,
    pub can_undo: bool,
    pub can_redo: bool,
    pub can_clear: bool,
    pub hovered: Option<PaletteItem>,
}

impl PaletteView {
    fn enabled(&self, item: PaletteItem) -> bool {
        match item {
            PaletteItem::Undo => self.can_undo,
            PaletteItem::Redo => self.can_redo,
            PaletteItem::Clear => self.can_clear,
            PaletteItem::Smaller => !self.brush.at_smallest(),
            PaletteItem::Larger => !self.brush.at_largest(),
            _ => true,
        }
    }

    fn selected(&self, item: PaletteItem) -> bool {
        item == PaletteItem::Tool(self.brush.kind) || item == PaletteItem::Color(self.brush.color)
    }
}

/// The palette strip with nothing to undo, to draw at [`PALETTE_ORIGIN`], highlighting `brush`.
pub fn render_palette(brush: &Brush) -> RgbaLayer {
    render_palette_view(&PaletteView { brush: *brush, can_undo: false, can_redo: false, can_clear: false, hovered: None })
}

/// The palette strip: selected tool and colour outlined, unavailable actions
/// dimmed, the hovered control lighter.
pub fn render_palette_view(view: &PaletteView) -> RgbaLayer {
    let size = Size::new(PALETTE_WIDTH, PALETTE_HEIGHT).expect("non-empty");
    let stride = size.width() as usize;
    let mut background = vec![0u8; stride * size.height() as usize * 4];
    let mut fill = |left: u32, top: u32, rgba: [u8; 4], outline: bool| {
        for y in 0..BUTTON {
            for x in 0..BUTTON {
                let edge = x < 3 || y < 3 || x >= BUTTON - 3 || y >= BUTTON - 3;
                let i = ((top + y) as usize * stride + (left + x) as usize) * 4;
                background[i..i + 4].copy_from_slice(if outline && edge { &[255; 4] } else { &rgba });
            }
        }
    };
    fill(0, 0, [155, 32, 40, 250], false);
    let mut icons = close_icon(BUTTON / 2);
    for (item, left, top) in layout() {
        let enabled = view.enabled(item);
        let rgba = if enabled && view.hovered == Some(item) { [74, 74, 80, 245] } else { [45, 45, 48, 235] };
        fill(left, top, rgba, view.selected(item));
        icons.extend(icon(item, left, top, view, enabled));
    }
    if let Some((_, left, top)) = layout().find(|(item, ..)| *item == PaletteItem::Size) {
        draw_number(&mut background, stride, left, top + 5, view.brush.size());
    }
    let background = RgbaLayer::from_pixels(size, background).expect("sized");
    blend_over(&background, &render_marks(&icons, size))
}

fn close_icon(c: u32) -> Vec<Mark> {
    let white = Color { r: 255, g: 255, b: 255 };
    let at = |x: u32, y: u32| FramePoint { x, y };
    vec![
        Mark::Pen { color: white, width: 4, points: vec![at(c - 8, 12), at(c + 8, 28)] },
        Mark::Pen { color: white, width: 4, points: vec![at(c + 8, 12), at(c - 8, 28)] },
    ]
}

fn icon(item: PaletteItem, left: u32, top: u32, view: &PaletteView, enabled: bool) -> Vec<Mark> {
    let white = if enabled { Color { r: 255, g: 255, b: 255 } } else { Color { r: 105, g: 105, b: 110 } };
    let at = |x: u32, y: u32| FramePoint { x: left + x, y: top + y };
    let (c, m) = (BUTTON / 2, BUTTON / 2);
    match item {
        PaletteItem::Tool(ToolKind::Pen) => {
            vec![Mark::Pen { color: white, width: 4, points: vec![at(c - 10, 28), at(c - 3, 14), at(c + 3, 26), at(c + 10, 12)] }]
        }
        PaletteItem::Tool(ToolKind::Highlighter) => vec![Mark::Highlighter {
            color: Color { r: 255, g: 210, b: 0 }, width: 12, points: vec![at(c - 9, m + 7), at(c + 9, m - 7)],
        }],
        PaletteItem::Tool(ToolKind::Line) => vec![Mark::Line { color: white, width: 3, from: at(c - 11, m + 9), to: at(c + 11, m - 9) }],
        PaletteItem::Tool(ToolKind::Arrow) => vec![Mark::Arrow { color: white, width: 3, from: at(c - 11, 29), to: at(c + 11, 11) }],
        PaletteItem::Tool(ToolKind::Rectangle) => {
            vec![Mark::Rectangle { color: white, width: 2, from: at(c - 11, m - 8), to: at(c + 11, m + 8) }]
        }
        PaletteItem::Tool(ToolKind::Ellipse) => {
            vec![Mark::Ellipse { color: white, width: 2, from: at(c - 12, m - 8), to: at(c + 12, m + 8) }]
        }
        PaletteItem::Tool(ToolKind::Eraser) => {
            vec![Mark::Pen { color: Color { r: 255, g: 170, b: 190 }, width: 12, points: vec![at(c - 7, m), at(c + 7, m)] }]
        }
        PaletteItem::Color(n) => vec![Mark::Pen { color: PALETTE[n], width: 22, points: vec![at(c, m)] }],
        PaletteItem::Smaller => vec![Mark::Line { color: white, width: 4, from: at(c - 9, m), to: at(c + 9, m) }],
        PaletteItem::Larger => vec![
            Mark::Line { color: white, width: 4, from: at(c - 9, m), to: at(c + 9, m) },
            Mark::Line { color: white, width: 4, from: at(c, m - 9), to: at(c, m + 9) },
        ],
        PaletteItem::Size => {
            // A dot preview under the number, capped to fit the button.
            let color = view.brush.ink().unwrap_or(Color { r: 255, g: 255, b: 255 });
            vec![Mark::Pen { color, width: view.brush.size().clamp(2, 12), points: vec![at(c, 28)] }]
        }
        PaletteItem::Undo => vec![Mark::Arrow { color: white, width: 3, from: at(c + 11, m), to: at(c - 11, m) }],
        PaletteItem::Redo => vec![Mark::Arrow { color: white, width: 3, from: at(c - 11, m), to: at(c + 11, m) }],
        PaletteItem::Clear => vec![
            Mark::Rectangle { color: white, width: 2, from: at(c - 7, m - 4), to: at(c + 7, m + 11) },
            Mark::Line { color: white, width: 3, from: at(c - 11, m - 8), to: at(c + 11, m - 8) },
            Mark::Line { color: white, width: 2, from: at(c - 3, m - 12), to: at(c + 3, m - 12) },
        ],
    }
}

/// 3×5 digit glyphs, top row first, leftmost column in bit 2.
const DIGITS: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b001, 0b001, 0b001],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
];

/// Draws `value` in white, doubled glyphs, centred in the button at `left`.
fn draw_number(pixels: &mut [u8], stride: usize, left: u32, top: u32, value: u32) {
    const SCALE: u32 = 2;
    let text = value.to_string();
    let advance = 4 * SCALE;
    let width = text.len() as u32 * advance - SCALE;
    let start = left + BUTTON.saturating_sub(width) / 2;
    for (n, digit) in text.bytes().enumerate() {
        let glyph = DIGITS[usize::from(digit - b'0')];
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..3 {
                if bits & (0b100 >> col) == 0 {
                    continue;
                }
                for dy in 0..SCALE {
                    for dx in 0..SCALE {
                        let x = start + n as u32 * advance + col * SCALE + dx;
                        let y = top + row as u32 * SCALE + dy;
                        let i = (y as usize * stride + x as usize) * 4;
                        pixels[i..i + 4].copy_from_slice(&[255; 4]);
                    }
                }
            }
        }
    }
}

/// The outline of the area a press would paint, drawn under the pointer in
/// the canvas window only (never in the recording).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ring {
    /// Window position of the layer's top-left pixel.
    pub origin: (u32, u32),
    pub layer: RgbaLayer,
}

impl Ring {
    pub fn rect(&self) -> PixelRect {
        let size = self.layer.size();
        PixelRect { x: self.origin.0, y: self.origin.1, width: size.width(), height: size.height() }
    }
}

/// The ring for a dot of `width` at frame pixel `center`, as the canvas
/// window shows it. Its edge pixels are the outermost window pixels the dot
/// paints, in the ink colour (white for the eraser, `None`); a one-pixel halo
/// just outside contrasts with the edge. `None` if no window pixel shows it.
pub fn brush_ring(center: FramePoint, width: u32, color: Option<Color>, frame: Size, screen: Size) -> Option<Ring> {
    let reach = width.max(1) / 2 + 1;
    let (fx0, fy0) = (center.x.saturating_sub(reach), center.y.saturating_sub(reach));
    let fx1 = center.x.saturating_add(reach).min(frame.width() - 1);
    let fy1 = center.y.saturating_add(reach).min(frame.height() - 1);
    if fx0 > fx1 || fy0 > fy1 {
        return None;
    }
    let footprint = PixelRect { x: fx0, y: fy0, width: fx1 - fx0 + 1, height: fy1 - fy0 + 1 };
    let shown = canvas_window_damage(footprint, frame, screen)?;
    let (x0, y0) = (shown.x.saturating_sub(1), shown.y.saturating_sub(1));
    let x1 = (shown.x + shown.width).min(screen.width() - 1);
    let y1 = (shown.y + shown.height).min(screen.height() - 1);
    let (w, h) = ((x1 - x0 + 1) as usize, (y1 - y0 + 1) as usize);
    let painted: Vec<bool> = (0..w * h)
        .map(|i| {
            let (x, y) = (x0 + (i % w) as u32, y0 + (i / w) as u32);
            let (fx, fy) = to_frame(x, y, frame, screen);
            brush_covers(center, width, FramePoint { x: fx, y: fy })
        })
        .collect();
    let at = |x: isize, y: isize| {
        (0..w as isize).contains(&x) && (0..h as isize).contains(&y) && painted[y as usize * w + x as usize]
    };
    let edge = color.map_or([255; 4], |c| [c.r, c.g, c.b, 255]);
    let luminance = (299 * u32::from(edge[0]) + 587 * u32::from(edge[1]) + 114 * u32::from(edge[2])) / 1000;
    let halo = if luminance >= 128 { [0, 0, 0, 160] } else { [255, 255, 255, 200] };
    let mut pixels = vec![0u8; w * h * 4];
    for y in 0..h as isize {
        for x in 0..w as isize {
            let inside = at(x, y);
            let border = [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)].iter().any(|&(nx, ny)| at(nx, ny) != inside);
            if border {
                let i = (y as usize * w + x as usize) * 4;
                pixels[i..i + 4].copy_from_slice(if inside { &edge } else { &halo });
            }
        }
    }
    let size = Size::new(w as u32, h as u32).expect("non-empty");
    Some(Ring { origin: (x0, y0), layer: RgbaLayer::from_pixels(size, pixels).expect("sized") })
}

/// Window damage rectangles kept before collapsing them into their bounds.
const MAX_WINDOW_REGIONS: usize = 512;
/// Mouse wheel units per notch.
const WHEEL_NOTCH: i32 = 120;

/// The frozen canvas with its brush, palette and ring, as one window shows
/// them. Input methods record which window pixels changed; the window
/// recomposes only those ([`Board::take_damage`], [`Board::compose`]).
pub struct Board {
    canvas: FrozenCanvas<Vec<u8>>,
    brush: Brush,
    view: PaletteView,
    palette: RgbaLayer,
    screen: Size,
    pointer: Option<PreviewPoint>,
    pressed: bool,
    over_close: bool,
    hovered: Option<PaletteItem>,
    ring: Option<Ring>,
    ring_key: Option<(FramePoint, u32, Option<Color>)>,
    shift: bool,
    wheel: i32,
    recording_dirty: bool,
    damage: Vec<PixelRect>,
}

impl Board {
    /// A board over `frame` shown across a window of `screen` pixels. The
    /// first damage is the whole window.
    pub fn new(frame: Frame, screen: Size) -> Self {
        let brush = Brush::default();
        let view = PaletteView { brush, can_undo: false, can_redo: false, can_clear: false, hovered: None };
        Self {
            canvas: FrozenCanvas::new(frame, PreviewRect::new(0, 0, screen)),
            brush,
            palette: render_palette_view(&view),
            view,
            screen,
            pointer: None,
            pressed: false,
            over_close: false,
            hovered: None,
            ring: None,
            ring_key: None,
            shift: false,
            wheel: 0,
            recording_dirty: false,
            damage: vec![PixelRect { x: 0, y: 0, width: screen.width(), height: screen.height() }],
        }
    }

    pub fn canvas(&self) -> &FrozenCanvas<Vec<u8>> {
        &self.canvas
    }

    pub fn brush(&self) -> &Brush {
        &self.brush
    }

    /// The ring under the pointer, hidden over the controls and outside the window.
    pub fn ring(&self) -> Option<&Ring> {
        self.ring.as_ref()
    }

    /// Starts a mark with the current brush at a pointer press.
    pub fn begin(&mut self, at: PreviewPoint, shift: bool) {
        self.pressed = true;
        self.shift = shift;
        self.pointer = Some(at);
        self.canvas.begin(self.brush.tool(), at);
        self.sync();
    }

    /// Continues the mark while the button is held.
    pub fn drag(&mut self, at: PreviewPoint, shift: bool) {
        self.shift = shift;
        self.pointer = Some(at);
        self.canvas.extend_constrained(at, shift);
        self.sync();
    }

    /// Ends the mark at `at`, or where it was if the pointer capture was lost.
    pub fn release(&mut self, at: Option<PreviewPoint>, shift: bool) {
        if let Some(at) = at {
            self.pointer = Some(at);
            self.canvas.extend_constrained(at, shift);
        }
        self.canvas.finish();
        self.pressed = false;
        self.sync();
    }

    /// The pointer moved without a button, or left the window (`None`).
    pub fn hover(&mut self, at: Option<PreviewPoint>) {
        self.pointer = at;
        self.sync();
    }

    /// Shift changed: reshapes a rectangle, ellipse, line or arrow in progress.
    pub fn set_shift(&mut self, shift: bool) {
        if std::mem::replace(&mut self.shift, shift) != shift && self.pressed {
            if let Some(at) = self.pointer {
                self.canvas.extend_constrained(at, shift);
            }
            self.sync();
        }
    }

    /// Mouse wheel delta; each notch up or down steps the size once.
    pub fn wheel(&mut self, delta: i32) {
        self.wheel = self.wheel.saturating_add(delta);
        let steps = self.wheel / WHEEL_NOTCH;
        self.wheel %= WHEEL_NOTCH;
        if steps != 0 {
            self.brush.resize(steps);
            self.sync();
        }
    }

    /// A palette click. Returns whether the marks changed and the recording
    /// should take them now.
    pub fn press_item(&mut self, item: PaletteItem) -> bool {
        match item {
            PaletteItem::Tool(kind) => self.key(CanvasKey::Tool(kind)),
            PaletteItem::Color(index) => self.key(CanvasKey::Color(index)),
            PaletteItem::Smaller => self.key(CanvasKey::Smaller),
            PaletteItem::Larger => self.key(CanvasKey::Larger),
            PaletteItem::Size => false,
            PaletteItem::Undo => self.key(CanvasKey::Undo),
            PaletteItem::Redo => self.key(CanvasKey::Redo),
            PaletteItem::Clear => self.key(CanvasKey::Clear),
        }
    }

    /// A shortcut. Returns whether the marks changed and the recording
    /// should take them now.
    pub fn key(&mut self, key: CanvasKey) -> bool {
        let changed = match key {
            CanvasKey::Undo => {
                let had = self.canvas.can_undo();
                self.canvas.undo();
                had
            }
            CanvasKey::Redo => self.canvas.redo(),
            CanvasKey::Clear => self.canvas.clear(),
            other => {
                self.brush.apply(other);
                false
            }
        };
        self.sync();
        changed
    }

    /// The hover tip for the control under the pointer, hidden while drawing.
    pub fn tooltip(&self, config: &Config) -> Option<String> {
        if self.over_close {
            Some(close_tooltip(config))
        } else {
            self.hovered.map(|item| item.tooltip(&self.brush))
        }
    }

    /// Drains the window rectangles to recompose; they may overlap.
    pub fn take_damage(&mut self) -> Vec<PixelRect> {
        std::mem::take(&mut self.damage)
    }

    /// Recomposes `dirty` of the window into premultiplied BGRA `out`, which
    /// holds the whole window: frozen frame, marks, ring, then palette.
    pub fn compose(&self, dirty: PixelRect, out: &mut [u8]) {
        let ring = self.ring.as_ref().map(|ring| (&ring.layer, ring.origin));
        compose_canvas_region_with(self.canvas.base(), self.canvas.layer(), ring, &self.palette, PALETTE_ORIGIN,
            self.screen, dirty, out);
    }

    /// The recorder takes an owned full raster. Drain once per capture tick
    /// and at stroke boundaries, not on every pointer movement. `Some(None)`
    /// clears ink. The ring and palette never appear in it.
    pub fn take_recording_update(&mut self) -> Option<Option<RgbaLayer>> {
        std::mem::take(&mut self.recording_dirty)
            .then(|| self.canvas.has_ink().then(|| self.canvas.layer().clone()))
    }

    fn add_damage(&mut self, r: PixelRect) {
        let width = r.width.min(self.screen.width().saturating_sub(r.x));
        let height = r.height.min(self.screen.height().saturating_sub(r.y));
        if width == 0 || height == 0 {
            return;
        }
        self.damage.push(PixelRect { width, height, ..r });
        if self.damage.len() > MAX_WINDOW_REGIONS {
            let bounds = self.damage.drain(..).reduce(bounding).expect("non-empty");
            self.damage.push(bounds);
        }
    }

    /// Turns state changes into window damage: marks, palette, ring.
    fn sync(&mut self) {
        let frame = self.canvas.base().size;
        let marks = self.canvas.take_damage_regions();
        self.recording_dirty |= !marks.is_empty();
        for r in marks {
            if let Some(shown) = canvas_window_damage(r, frame, self.screen) {
                self.add_damage(shown);
            }
        }

        let pointer = self.pointer.filter(|_| !self.pressed);
        self.over_close = pointer.is_some_and(|p| close_hit(p.x, p.y));
        self.hovered = pointer.and_then(|p| palette_hit(p.x, p.y));
        let view = PaletteView {
            brush: self.brush,
            can_undo: self.canvas.can_undo(),
            can_redo: self.canvas.can_redo(),
            can_clear: self.canvas.can_clear(),
            hovered: self.hovered,
        };
        if view != self.view {
            self.view = view;
            self.palette = render_palette_view(&view);
            let size = self.palette.size();
            self.add_damage(PixelRect { x: PALETTE_ORIGIN.0, y: PALETTE_ORIGIN.1, width: size.width(), height: size.height() });
        }

        let on_controls = self.over_close || self.hovered.is_some();
        let key = self.pointer
            .filter(|_| self.pressed || !on_controls)
            .and_then(|p| self.canvas.frame_point(p))
            .map(|center| (center, self.brush.size(), self.brush.ink()));
        if key != self.ring_key {
            self.ring_key = key;
            if let Some(old) = self.ring.take() {
                self.add_damage(old.rect());
            }
            self.ring = key.and_then(|(center, width, color)| brush_ring(center, width, color, frame, self.screen));
            if let Some(new) = self.ring.as_ref().map(Ring::rect) {
                self.add_damage(new);
            }
        }
    }
}

/// The smallest rectangle containing both.
pub fn bounding(a: PixelRect, b: PixelRect) -> PixelRect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    PixelRect {
        x, y,
        width: (a.x + a.width).max(b.x + b.width) - x,
        height: (a.y + a.height).max(b.y + b.height) - y,
    }
}
