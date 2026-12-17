//! Canvas tools: keys, palette layout and picture, the brush ring, and the
//! board that turns pointer and key input into marks and window damage.

use recorder_interaction::{
    Color, FramePoint, FrozenCanvas, PixelRect, PreviewPoint, PreviewRect, RgbaLayer, Size, Tool, brush_covers,
};

use crate::pixels::{canvas_window_damage, compose_canvas_region_with, to_frame};
use crate::session::Frame;
use crate::canvas_controls::{PanelPress, PanelView, PaletteItem, RgbChannel};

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
    Escape,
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
/// Ctrl+Y or Ctrl+Shift+Z to redo and Esc to dismiss. Size keys arrive as characters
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
        (0x1B, false) if !shift => Some(CanvasKey::Escape),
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
    color: Color,
    brush_type: ToolKind,
    shape: ToolKind,
    sizes: [u32; 3],
}

impl Default for Brush {
    fn default() -> Self {
        Self { kind: ToolKind::Pen, color: PALETTE[0], brush_type: ToolKind::Pen, shape: ToolKind::Rectangle, sizes: DEFAULT_SIZES }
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

    pub(crate) fn brush_type(&self) -> ToolKind { self.brush_type }

    pub(crate) fn shape(&self) -> ToolKind { self.shape }

    pub(crate) fn color(&self) -> Color { self.color }

    /// The ink colour, `None` for the eraser.
    pub fn ink(&self) -> Option<Color> {
        (self.kind != ToolKind::Eraser).then_some(self.color)
    }

    fn set_ink(&mut self, color: Color) {
        self.color = color;
        if self.kind == ToolKind::Eraser {
            self.apply(CanvasKey::Tool(ToolKind::Pen));
        }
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
            CanvasKey::Tool(kind) => {
                self.kind = kind;
                match kind {
                    ToolKind::Pen | ToolKind::Highlighter => self.brush_type = kind,
                    ToolKind::Eraser => {},
                    _ => self.shape = kind,
                }
            }
            CanvasKey::Color(index) if index < PALETTE.len() => self.set_ink(PALETTE[index]),
            CanvasKey::Smaller => self.resize(-1),
            CanvasKey::Larger => self.resize(1),
            _ => {}
        }
    }

    pub fn tool(&self) -> Tool {
        let (color, width) = (self.color, self.size());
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

    pub(crate) fn at_smallest(&self) -> bool {
        self.size() <= SIZES[0]
    }

    pub(crate) fn at_largest(&self) -> bool {
        self.size() >= SIZES[SIZES.len() - 1]
    }

    /// What the size controls change, for tooltips: (noun, thinner, thicker).
    pub(crate) fn size_words(&self) -> (&'static str, &'static str, &'static str) {
        match self.kind.family() {
            1 => ("highlighter", "Thinner", "Thicker"),
            2 => ("eraser", "Smaller", "Larger"),
            _ => ("stroke", "Thinner", "Thicker"),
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

/// What the shell must do after a canvas control gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardAction {
    Keep,
    MarksChanged,
    Close,
}

/// The frozen canvas with its brush, controls and ring, as one window shows
/// them. Input methods record which window pixels changed; the window
/// recomposes only those ([`Board::take_damage`], [`Board::compose`]).
pub struct Board {
    canvas: FrozenCanvas<Vec<u8>>,
    brush: Brush,
    empty_layer: RgbaLayer,
    menu: Option<PaletteItem>,
    hovered: Option<PaletteItem>,
    focused: Option<PaletteItem>,
    screen: Size,
    pointer: Option<PreviewPoint>,
    pressed: bool,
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
        Self {
            canvas: FrozenCanvas::new(frame, PreviewRect::new(0, 0, screen)),
            brush,
            empty_layer: RgbaLayer::new(Size::new(1, 1).expect("non-empty")),
            menu: None,
            hovered: None,
            focused: None,
            screen,
            pointer: None,
            pressed: false,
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
        self.dismiss_menu();
        self.focused = None;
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

    pub fn panel(&self) -> PanelView {
        PanelView {
            brush: self.brush, can_undo: self.canvas.can_undo(), can_redo: self.canvas.can_redo(),
            can_clear: self.canvas.can_clear(), menu: self.menu, hovered: self.hovered, focused: self.focused,
        }
    }

    pub fn hover_control(&mut self, item: Option<PaletteItem>) {
        self.hovered = item;
        if item.is_some() {
            self.hover(None);
        }
    }

    pub fn focus_control(&mut self, reverse: bool) {
        let items = self.menu.map_or(PaletteItem::PRIMARY.as_slice(), PaletteItem::options);
        let index = items.iter().position(|&item| self.focused == Some(item));
        let next = match index {
            Some(i) if reverse => (i + items.len() - 1) % items.len(),
            Some(i) => (i + 1) % items.len(),
            None if reverse => items.len() - 1,
            None => 0,
        };
        self.focused = Some(items[next]);
        if self.menu == Some(PaletteItem::CustomInk) {
            self.hovered = None;
        }
    }

    pub fn press_panel(&mut self, press: PanelPress) -> BoardAction {
        match press {
            PanelPress::Item(item) => self.press_item(item),
            PanelPress::Channel(channel, value) => {
                self.set_channel(channel, value);
                BoardAction::Keep
            }
        }
    }

    /// Arrow keys edit only the focused, visible RGB channel.
    pub fn step_channel(&mut self, step: i8) -> bool {
        let Some(PaletteItem::Channel(channel)) = self.focused else { return false };
        self.hovered = None;
        self.set_channel(channel, channel.value(self.brush.color()).saturating_add_signed(step))
    }

    fn set_channel(&mut self, channel: RgbChannel, value: u8) -> bool {
        if self.menu != Some(PaletteItem::CustomInk) { return false; }
        self.focused = Some(PaletteItem::Channel(channel));
        self.brush.set_ink(channel.with_value(self.brush.color(), value));
        self.sync();
        true
    }

    pub fn activate_control(&mut self) -> BoardAction {
        self.focused.map_or(BoardAction::Keep, |item| self.press_item(item))
    }

    pub fn press_item(&mut self, item: PaletteItem) -> BoardAction {
        if !self.panel().contains(item) {
            return BoardAction::Keep;
        }
        self.focused = Some(item);
        if !item.options().is_empty() {
            if self.menu == Some(item) {
                self.dismiss_menu();
            } else {
                let from_custom = self.menu == Some(PaletteItem::CustomInk);
                self.menu = Some(item);
                self.focused = if from_custom && item == PaletteItem::Ink { Some(PaletteItem::CustomInk) }
                    else { item.options().first().copied() };
            }
            return BoardAction::Keep;
        }
        if matches!(item, PaletteItem::Channel(_)) {
            return BoardAction::Keep;
        }

        if self.menu.is_some_and(|menu| menu.options().contains(&item)) {
            // Keep the size stepper open for repeated changes.
            if !matches!(item, PaletteItem::Smaller | PaletteItem::Larger) {
                self.dismiss_menu();
            }
        } else {
            self.menu = None;
        }
        let key = match item {
            PaletteItem::Tool(kind) => CanvasKey::Tool(kind),
            PaletteItem::Color(index) => CanvasKey::Color(index),
            PaletteItem::Smaller => CanvasKey::Smaller,
            PaletteItem::Larger => CanvasKey::Larger,
            PaletteItem::Undo => CanvasKey::Undo,
            PaletteItem::Redo => CanvasKey::Redo,
            PaletteItem::Clear => CanvasKey::Clear,
            PaletteItem::Close => return BoardAction::Close,
            _ => unreachable!("dropdown triggers handled above"),
        };
        if self.key(key) { BoardAction::MarksChanged } else { BoardAction::Keep }
    }

    /// Escape consumes the dropdown first, without changing ink or history.
    pub fn escape(&mut self) -> BoardAction {
        if self.dismiss_menu() { BoardAction::Keep } else { BoardAction::Close }
    }

    fn dismiss_menu(&mut self) -> bool {
        let Some(menu) = self.menu.take() else { return false };
        self.focused = Some(if menu == PaletteItem::CustomInk { PaletteItem::Ink } else { menu });
        self.hovered = self.hovered.filter(|item| !menu.options().contains(item));
        true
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

    /// Drains the window rectangles to recompose; they may overlap.
    pub fn take_damage(&mut self) -> Vec<PixelRect> {
        std::mem::take(&mut self.damage)
    }

    /// Recomposes `dirty` of the window into premultiplied BGRA `out`, which
    /// holds the whole frozen-frame window: base, marks, and brush ring.
    pub fn compose(&self, dirty: PixelRect, out: &mut [u8]) {
        let ring = self.ring.as_ref().map(|ring| (&ring.layer, ring.origin));
        compose_canvas_region_with(self.canvas.base(), self.canvas.layer(), ring, &self.empty_layer, (0, 0),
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

    /// Turns state changes into window damage: marks and ring.
    fn sync(&mut self) {
        let frame = self.canvas.base().size;
        let marks = self.canvas.take_damage_regions();
        self.recording_dirty |= !marks.is_empty();
        for r in marks {
            if let Some(shown) = canvas_window_damage(r, frame, self.screen) {
                self.add_damage(shown);
            }
        }

        let key = self.pointer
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
