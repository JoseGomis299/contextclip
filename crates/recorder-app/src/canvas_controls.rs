//! Layout and local presentation for the detached drawing panel.

use recorder_interaction::{Color, FramePoint, Mark, PixelRect, PreviewPoint, RgbaLayer, Size, render_marks};

use crate::canvas::{Brush, PALETTE, ToolKind};
use crate::theme;
use crate::config::Config;
use crate::pixels::blend_over;
use crate::sources::ScreenRect;
use crate::toolbar::{Orientation, ToolbarItem, ToolbarState, close_drawing_tooltip, toolbar_size};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RgbChannel {
    Red,
    Green,
    Blue,
}

impl RgbChannel {
    pub(crate) fn value(self, color: Color) -> u8 {
        match self { Self::Red => color.r, Self::Green => color.g, Self::Blue => color.b }
    }

    pub(crate) fn with_value(self, color: Color, value: u8) -> Color {
        match self {
            Self::Red => Color { r: value, ..color },
            Self::Green => Color { g: value, ..color },
            Self::Blue => Color { b: value, ..color },
        }
    }

    fn name(self) -> &'static str {
        match self { Self::Red => "Red", Self::Green => "Green", Self::Blue => "Blue" }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelPress {
    Item(PaletteItem),
    Channel(RgbChannel, u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteItem {
    Brush,
    Size,
    Ink,
    Shapes,
    Tool(ToolKind),
    Color(usize),
    CustomInk,
    Channel(RgbChannel),
    Smaller,
    Larger,
    Undo,
    Redo,
    Clear,
    Close,
}

impl PaletteItem {
    pub(crate) const PRIMARY: [Self; 9] = [
        Self::Brush, Self::Size, Self::Ink, Self::Shapes, Self::Tool(ToolKind::Eraser),
        Self::Undo, Self::Redo, Self::Clear, Self::Close,
    ];

    pub fn options(self) -> &'static [Self] {
        match self {
            Self::Brush => &[Self::Tool(ToolKind::Pen), Self::Tool(ToolKind::Highlighter)],
            Self::Size => &[Self::Smaller, Self::Larger],
            Self::Ink => &[Self::Color(0), Self::Color(1), Self::Color(2),
                Self::Color(3), Self::Color(4), Self::Color(5), Self::CustomInk],
            Self::CustomInk => &[Self::Channel(RgbChannel::Red), Self::Channel(RgbChannel::Green),
                Self::Channel(RgbChannel::Blue)],
            Self::Shapes => &[Self::Tool(ToolKind::Line), Self::Tool(ToolKind::Arrow),
                Self::Tool(ToolKind::Rectangle), Self::Tool(ToolKind::Ellipse)],
            _ => &[],
        }
    }
}

impl PaletteItem {
    /// What the control does and its shortcut, for the hover tip.
    pub fn tooltip(self, brush: &Brush, config: &Config) -> String {
        let (noun, thinner, thicker) = brush.size_words();
        match self {
            Self::Brush => format!("Brush type · {}", Self::Tool(brush.brush_type()).tooltip(brush, config)),
            Self::Shapes => format!("Shape tools · {}", Self::Tool(brush.shape()).tooltip(brush, config)),
            Self::Ink => "Choose ink color (1–6)".into(),
            Self::CustomInk => "Choose a custom color".into(),
            Self::Channel(channel) => format!("{}: {} · click the slider or use Left/Right",
                channel.name(), channel.value(brush.color())),
            Self::Close => close_drawing_tooltip(config),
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
                format!("{name} size: {} px · click to adjust ([ ] or the mouse wheel)", brush.size())
            }
            Self::Larger => format!("{thicker} {noun} (] or +, or scroll up)"),
            Self::Undo => "Undo the last mark (Ctrl+Z)".into(),
            Self::Redo => "Redo (Ctrl+Y or Ctrl+Shift+Z)".into(),
            Self::Clear => "Clear all marks (Delete) · Ctrl+Z brings them back".into(),
        }
    }
}

const BUTTON: u32 = 36;
const GAP: u32 = 3;
const STEP: u32 = BUTTON + GAP;

/// The same wrapped grid drives paint, hit testing, and the space reserved
/// below the toolbar. Reserve the largest dropdown even when it is closed so
/// opening one never moves the pencil or flips the panel above it.
#[derive(Clone, Copy, Debug)]
pub struct PanelGrid {
    columns: u32,
    compact: bool,
}

impl PanelGrid {
    pub fn new(area: ScreenRect) -> Self {
        let fit = |compact| {
            let grid = Self { columns: 1, compact };
            let columns = (area.width.saturating_sub(grid.px(GAP)) / grid.px(STEP))
                .clamp(1, PaletteItem::PRIMARY.len() as u32);
            Self { columns, compact }
        };
        let regular = fit(false);
        if regular.toolbar_area(area).height < toolbar_size(Orientation::Vertical).height() {
            fit(true)
        } else {
            regular
        }
    }

    fn px(self, normal: u32) -> u32 { if self.compact { normal * 2 / 3 } else { normal } }

    fn width(self) -> u32 { self.px(self.columns * STEP + GAP) }

    fn primary_rows(self) -> u32 { (PaletteItem::PRIMARY.len() as u32).div_ceil(self.columns) }

    fn option_column(self, menu: Option<PaletteItem>) -> u32 {
        let Some(menu) = menu else { return 0 };
        let anchor = if menu == PaletteItem::CustomInk { PaletteItem::Ink } else { menu };
        let index = PaletteItem::PRIMARY.iter().position(|&item| item == anchor).unwrap_or(0);
        // The extra custom entry must not move any of the quick swatches.
        let count = if menu == PaletteItem::Ink { PALETTE.len() } else { menu.options().len() };
        (index as u32 % self.columns).min(self.columns.saturating_sub(count as u32))
    }

    fn option_slots(self, menu: Option<PaletteItem>) -> impl Iterator<Item = (PaletteItem, u32)> {
        let start = self.option_column(menu);
        menu.map_or([].as_slice(), PaletteItem::options).iter().copied().enumerate().map(move |(i, item)| {
            let at = start + i as u32;
            // Use the free cell before the swatches rather than reserve a new
            // row when they already run flush to the right of this one.
            let slot = if item == PaletteItem::CustomInk && start > 0 && at % self.columns == 0 {
                start - 1
            } else {
                at
            };
            (item, slot)
        })
    }

    fn height(self, menu: Option<PaletteItem>) -> u32 {
        let rows = self.option_slots(menu).map(|(_, slot)| slot / self.columns + 1).max().unwrap_or(0);
        self.px((self.primary_rows() + rows) * STEP + GAP)
    }

    /// Keep a bottom-docked or low floating toolbar above the panel while
    /// drawing. The saved toolbar placement itself doesn't change.
    pub fn toolbar_area(self, area: ScreenRect) -> ScreenRect {
        ScreenRect { height: area.height.saturating_sub(self.height(Some(PaletteItem::Ink)) + self.px(GAP)), ..area }
    }

    pub fn bounds(self, area: ScreenRect, toolbar: Option<(&ToolbarState, ScreenRect)>, view: PanelView) -> ScreenRect {
        let (x, y) = toolbar.map_or((area.x, area.y), |(state, rect)| {
            let pencil = state.items().find(|(item, _)| *item == ToolbarItem::FreezeCanvas).expect("pencil").1;
            (rect.x + (pencil.x + pencil.width / 2) as i32 - self.px(GAP + BUTTON / 2) as i32,
                rect.y + rect.height as i32 + self.px(GAP) as i32)
        });
        let width = self.width();
        let height = self.height(view.menu);
        ScreenRect {
            x: x.clamp(area.x, area.x + area.width.saturating_sub(width) as i32),
            y, width, height,
        }
    }

    pub fn items(self, view: PanelView) -> impl Iterator<Item = (PaletteItem, PixelRect)> {
        let position = move |item, column, row| (item, PixelRect {
            x: self.px(GAP + column * STEP), y: self.px(GAP + row * STEP),
            width: self.px(BUTTON), height: self.px(BUTTON),
        });
        PaletteItem::PRIMARY.into_iter().enumerate()
            .map(move |(i, item)| position(item, i as u32 % self.columns, i as u32 / self.columns))
            .chain(self.option_slots(view.menu).map(move |(item, slot)| {
                position(item, slot % self.columns, self.primary_rows() + slot / self.columns)
            }))
    }

    pub fn hit(self, view: PanelView, at: PreviewPoint) -> Option<PaletteItem> {
        self.hit_rect(view, at).map(|(item, _)| item)
    }

    pub fn press(self, view: PanelView, at: PreviewPoint) -> Option<PanelPress> {
        let (item, rect) = self.hit_rect(view, at)?;
        Some(match item {
            PaletteItem::Channel(channel) => {
                PanelPress::Channel(channel, slider_value(at.x as u32 - rect.x, rect.width, self.px(TRACK_INSET)))
            }
            _ => PanelPress::Item(item),
        })
    }

    fn hit_rect(self, view: PanelView, at: PreviewPoint) -> Option<(PaletteItem, PixelRect)> {
        let (x, y) = (u32::try_from(at.x).ok()?, u32::try_from(at.y).ok()?);
        self.items(view).find(|(_, r)| (r.x..r.x + r.width).contains(&x) && (r.y..r.y + r.height).contains(&y))
    }

    pub fn render(self, view: PanelView) -> RgbaLayer {
        let logical = Self { compact: false, ..self };
        let size = Size::new(logical.width(), logical.height(view.menu)).expect("non-empty");
        let stride = size.width() as usize;
        // Compact panels sample past the first logical pixel on the top and left.
        let outline = if self.compact { 2 } else { 1 };
        let mut pixels = Vec::with_capacity(stride * size.height() as usize * 4);
        for y in 0..size.height() {
            for x in 0..size.width() {
                let edge = x < outline || y < outline || x + outline >= size.width() || y + outline >= size.height();
                pixels.extend_from_slice(&theme::rgba(if edge { theme::BORDER } else { theme::SHELL }, 255));
            }
        }
        let mut icons = Vec::new();
        for (item, rect) in logical.items(view) {
            let enabled = view.enabled(item);
            let selected = view.selected(item);
            let fill = theme::rgba(if !enabled { theme::SHELL }
                else if view.hovered == Some(item) { theme::HOVER }
                else if selected { theme::SELECTED }
                else { theme::CONTROL }, 255);
            for y in 0..BUTTON {
                for x in 0..BUTTON {
                    let edge = x < outline || y < outline || x + outline >= BUTTON || y + outline >= BUTTON;
                    let pixel = ((rect.y + y) as usize * stride + (rect.x + x) as usize) * 4;
                    let rgba = if edge && view.focused == Some(item) { theme::rgba(theme::FOCUS, 255) }
                        else if edge && selected { theme::rgba(theme::ACCENT, 255) }
                        else if let PaletteItem::Channel(channel) = item {
                            slider_pixel(channel, view.brush.color(), x, y).unwrap_or(fill)
                        } else { fill };
                    pixels[pixel..pixel + 4].copy_from_slice(&rgba);
                }
            }
            if item == PaletteItem::Size {
                draw_number(&mut pixels, stride, rect.x, rect.y + 5, view.brush.size());
            }
            icons.extend(icon(item, rect.x, rect.y, &view, enabled));
            if !item.options().is_empty() {
                let at = |x, y| FramePoint { x: rect.x + x, y: rect.y + y };
                icons.push(Mark::Pen { color: theme::ink(theme::MUTED), width: 1,
                    points: vec![at(27, 27), at(30, 30), at(33, 27)] });
            }
        }
        let surface = RgbaLayer::from_pixels(size, pixels).expect("sized");
        let picture = blend_over(&surface, &render_marks(&icons, size));
        if !self.compact { return picture; }
        let size = Size::new(self.width(), self.height(view.menu)).expect("non-empty");
        let pixels = (0..size.height()).flat_map(|y| (0..size.width()).map(move |x| {
            ((3 * x + 1) / 2, (3 * y + 1) / 2)
        })).flat_map(|(x, y)| picture.pixel(x, y).expect("sample inside panel")).collect();
        RgbaLayer::from_pixels(size, pixels).expect("sized")
    }
}

/// All state needed to present a panel or route one of its visible controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PanelView {
    pub(crate) brush: Brush,
    pub(crate) can_undo: bool,
    pub(crate) can_redo: bool,
    pub(crate) can_clear: bool,
    pub(crate) menu: Option<PaletteItem>,
    pub(crate) hovered: Option<PaletteItem>,
    pub(crate) focused: Option<PaletteItem>,
}

impl PanelView {
    fn options(self) -> &'static [PaletteItem] { self.menu.map_or(&[], PaletteItem::options) }

    pub(crate) fn contains(self, item: PaletteItem) -> bool {
        PaletteItem::PRIMARY.contains(&item) || self.options().contains(&item)
    }

    pub(crate) fn focus_tip_item(self) -> Option<PaletteItem> {
        if self.hovered.is_some_and(|item| self.contains(item)) { return None; }
        self.focused.filter(|&item| matches!(item, PaletteItem::Channel(_)) && self.contains(item))
    }

    pub(crate) fn tip_item(self) -> Option<PaletteItem> {
        self.hovered.filter(|&item| self.contains(item)).or_else(|| self.focus_tip_item())
    }

    pub fn tooltip(self, config: &Config) -> Option<String> {
        self.tip_item().map(|item| item.tooltip(&self.brush, config))
    }

    fn enabled(self, item: PaletteItem) -> bool {
        match item {
            PaletteItem::Undo => self.can_undo,
            PaletteItem::Redo => self.can_redo,
            PaletteItem::Clear => self.can_clear,
            PaletteItem::Smaller => !self.brush.at_smallest(),
            PaletteItem::Larger => !self.brush.at_largest(),
            _ => true,
        }
    }

    fn selected(self, item: PaletteItem) -> bool {
        Some(item) == self.menu || match item {
            PaletteItem::Tool(kind) => kind == self.brush.kind(),
            PaletteItem::Color(n) => PALETTE[n] == self.brush.color(),
            PaletteItem::Ink => self.menu == Some(PaletteItem::CustomInk),
            PaletteItem::Brush => self.brush.kind() == self.brush.brush_type(),
            PaletteItem::Shapes => self.brush.kind() == self.brush.shape(),
            _ => false,
        }
    }
}

const TRACK_INSET: u32 = 3;

fn slider_value(x: u32, width: u32, inset: u32) -> u8 {
    let span = width - 2 * inset - 1;
    ((x.saturating_sub(inset).min(span) * 255 + span / 2) / span) as u8
}

fn slider_pixel(channel: RgbChannel, color: Color, x: u32, y: u32) -> Option<[u8; 4]> {
    let thumb = TRACK_INSET + (u32::from(channel.value(color)) * (BUTTON - 2 * TRACK_INSET - 1) + 127) / 255;
    if (12..24).contains(&y) && x.abs_diff(thumb) <= 1 {
        Some(theme::rgba(theme::TEXT, 255))
    } else if (16..20).contains(&y) && (TRACK_INSET..BUTTON - TRACK_INSET).contains(&x) {
        let tone = channel.with_value(Color { r: 24, g: 24, b: 24 }, slider_value(x, BUTTON, TRACK_INSET).max(64));
        Some([tone.r, tone.g, tone.b, 255])
    } else {
        None
    }
}

/// A standard diagonal pencil, shared by the toolbar and the brush selector.
pub(crate) fn pencil(x: u32, y: u32, color: Color) -> [Mark; 2] {
    let at = |dx: i32, dy: i32| FramePoint { x: x.saturating_add_signed(dx), y: y.saturating_add_signed(dy) };
    [
        Mark::Pen { color, width: 2, points: vec![at(-8, 8), at(-7, 3), at(4, -8), at(8, -4), at(-3, 7), at(-8, 8)] },
        Mark::Line { color, width: 2, from: at(1, -5), to: at(5, -1) },
    ]
}

fn icon(item: PaletteItem, left: u32, top: u32, view: &PanelView, enabled: bool) -> Vec<Mark> {
    let white = theme::ink(if enabled { theme::TEXT } else { theme::DISABLED });
    let at = |x: u32, y: u32| FramePoint { x: left + x, y: top + y };
    let c = BUTTON / 2;
    let m = c;
    match item {
        PaletteItem::Brush | PaletteItem::Shapes => {
            let kind = if item == PaletteItem::Brush { view.brush.brush_type() } else { view.brush.shape() };
            icon(PaletteItem::Tool(kind), left, top, view, enabled)
        }
        PaletteItem::Tool(ToolKind::Pen) => pencil(left + c, top + m, white).into(),
        PaletteItem::Tool(ToolKind::Highlighter) => vec![
            Mark::Pen { color: white, width: 2, points: vec![at(9, 24), at(11, 18), at(23, 6), at(29, 12), at(17, 24), at(9, 24)] },
            Mark::Line { color: Color { r: 219, g: 190, b: 99 }, width: 3, from: at(8, 29), to: at(23, 29) },
        ],
        PaletteItem::Tool(ToolKind::Line) => vec![Mark::Line { color: white, width: 3, from: at(c - 11, m + 9), to: at(c + 11, m - 9) }],
        PaletteItem::Tool(ToolKind::Arrow) => vec![Mark::Arrow { color: white, width: 3, from: at(c - 11, 29), to: at(c + 11, 11) }],
        PaletteItem::Tool(ToolKind::Rectangle) => {
            vec![Mark::Rectangle { color: white, width: 2, from: at(c - 11, m - 8), to: at(c + 11, m + 8) }]
        }
        PaletteItem::Tool(ToolKind::Ellipse) => {
            vec![Mark::Ellipse { color: white, width: 2, from: at(c - 12, m - 8), to: at(c + 12, m + 8) }]
        }
        PaletteItem::Tool(ToolKind::Eraser) => {
            vec![Mark::Pen { color: white, width: 2, points: vec![at(6, 21), at(20, 7), at(29, 16), at(16, 29), at(13, 29), at(6, 21)] },
                Mark::Line { color: white, width: 2, from: at(12, 15), to: at(23, 22) }]
        }
        PaletteItem::Ink | PaletteItem::Color(_) => {
            let color = match item { PaletteItem::Color(n) => PALETTE[n], _ => view.brush.color() };
            vec![Mark::Pen { color: white, width: 23, points: vec![at(c, m)] },
                Mark::Pen { color, width: 19, points: vec![at(c, m)] }]
        }
        PaletteItem::CustomInk => [(-6, -4), (0, 5), (6, -1)].into_iter().flat_map(|(dy, dx): (i32, i32)| {
            let y = m.saturating_add_signed(dy);
            let x = c.saturating_add_signed(dx);
            [Mark::Line { color: white, width: 1, from: at(c - 10, y), to: at(c + 10, y) },
                Mark::Pen { color: white, width: 4, points: vec![at(x, y)] }]
        }).collect(),
        PaletteItem::Channel(_) => vec![],
        PaletteItem::Close => vec![
            Mark::Line { color: white, width: 2, from: at(11, 11), to: at(25, 25) },
            Mark::Line { color: white, width: 2, from: at(25, 11), to: at(11, 25) },
        ],
        PaletteItem::Smaller => vec![Mark::Line { color: white, width: 4, from: at(c - 9, m), to: at(c + 9, m) }],
        PaletteItem::Larger => vec![
            Mark::Line { color: white, width: 4, from: at(c - 9, m), to: at(c + 9, m) },
            Mark::Line { color: white, width: 4, from: at(c, m - 9), to: at(c, m + 9) },
        ],
        PaletteItem::Size => {
            // A dot preview under the number, capped to fit the button.
            let color = view.brush.ink().unwrap_or(Color { r: 255, g: 255, b: 255 });
            vec![Mark::Pen { color, width: view.brush.size().clamp(2, 9), points: vec![at(c, 25)] }]
        }
        PaletteItem::Undo | PaletteItem::Redo => {
            let p = |x, y| at(if item == PaletteItem::Redo { BUTTON - x } else { x }, y);
            vec![Mark::Pen { color: white, width: 2, points: vec![p(26, 26), p(27, 21), p(24, 16), p(19, 14), p(8, 14)] },
                Mark::Pen { color: white, width: 2, points: vec![p(14, 8), p(8, 14), p(14, 20)] }]
        }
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

/// Draws `value` in doubled glyphs, centred in the button at `left`.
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
                        pixels[i..i + 4].copy_from_slice(&theme::rgba(theme::TEXT, 255));
                    }
                }
            }
        }
    }
}
