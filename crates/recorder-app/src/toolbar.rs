//! Floating, edge-dockable recording toolbar (layout, dragging, docking and
//! software rendering). Platform-free so every geometry and hit-test rule can
//! be tested without a desktop.

use recorder_interaction::{Color, FramePoint, Mark, PixelRect, RgbaLayer, Size, render_marks};

use crate::config::{Action, Config};
use crate::pixels::blend_over;
use crate::session::Phase;
use crate::sources::ScreenRect;
use crate::theme;

/// Outer padding around the button strip in pixels.
const PADDING: u32 = 6;
/// Width/height of a square action button.
const BUTTON: u32 = 34;
/// Shorter dimension of the drag handle along the bar's main axis.
const HANDLE_SPAN: u32 = 22;
/// Gap between adjacent items.
const GAP: u32 = 4;
/// Distance from a screen work-area edge within which releasing snaps/docks.
pub const DOCK_SNAP_PX: i32 = 40;
/// Rounded corner radius of the toolbar pill.
const CORNER_RADIUS: u32 = 10;

/// Which screen edge the toolbar is docked against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockEdge {
    Top,
    Bottom,
    Left,
    Right,
}

/// Strip orientation: horizontal on Top/Bottom or floating, vertical on Left/Right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Orientation {
    Horizontal,
    Vertical,
}

/// Current placement of the toolbar on the desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolbarPlacement {
    /// Flush against `edge`, positioned along that edge at `offset` (screen X for
    /// Top/Bottom, screen Y for Left/Right).
    Docked { edge: DockEdge, offset: i32 },
    /// Free-floating at top-left screen coordinates `(x, y)`.
    Floating { x: i32, y: i32 },
}

/// Interactive items on the toolbar, in strip order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolbarItem {
    Handle,
    PauseResume,
    Screenshot,
    FreezeCanvas,
    CursorTrail,
    InputOverlay,
    Camera,
    Stop,
}

impl ToolbarItem {
    pub const ALL: [ToolbarItem; 8] = [
        Self::Handle,
        Self::PauseResume,
        Self::Screenshot,
        Self::FreezeCanvas,
        Self::CursorTrail,
        Self::InputOverlay,
        Self::Camera,
        Self::Stop,
    ];

    /// The same action used for hotkey dispatch; the handle has no shortcut.
    pub fn action(self) -> Option<Action> {
        Some(match self {
            Self::Handle => return None,
            Self::PauseResume => Action::PauseResume,
            Self::Screenshot => Action::Screenshot,
            Self::FreezeCanvas => Action::FreezeCanvas,
            Self::CursorTrail => Action::CursorTrail,
            Self::InputOverlay => Action::InputOverlay,
            Self::Camera => Action::Camera,
            Self::Stop => Action::StartStop,
        })
    }

    fn unavailable(self, state: ToolbarSnapshot) -> Option<&'static str> {
        match self {
            Self::Screenshot | Self::FreezeCanvas | Self::CursorTrail | Self::InputOverlay | Self::Camera
                if state.audio_only => Some(" — unavailable in audio-only mode"),
            Self::Screenshot if state.phase == Phase::Paused => Some(" — unavailable while paused"),
            _ => None,
        }
    }

    pub fn tooltip(self, state: ToolbarSnapshot, config: &Config) -> String {
        let label = match self {
            Self::Handle => return "Drag to move or dock the toolbar".into(),
            Self::PauseResume if state.phase == Phase::Paused => "Resume recording",
            Self::PauseResume => "Pause recording",
            Self::Screenshot => "Capture a region screenshot",
            Self::FreezeCanvas if state.frozen => return close_drawing_tooltip(config),
            Self::FreezeCanvas => "Freeze the picture to draw",
            Self::CursorTrail => "Toggle the cursor trail",
            Self::InputOverlay => "Toggle click and keystroke highlights",
            Self::Camera => "Toggle the webcam overlay",
            Self::Stop => "Stop recording",
        };
        let reason = self.unavailable(state).unwrap_or_default();
        let shortcut = config.shortcut(self.action().expect("button action"));
        format!("{label}{reason} ({shortcut})")
    }

    fn span(self) -> u32 {
        match self {
            Self::Handle => HANDLE_SPAN,
            _ => BUTTON,
        }
    }
}

pub(crate) fn close_drawing_tooltip(config: &Config) -> String {
    format!("Close drawing and discard marks ({})", config.shortcut(Action::FreezeCanvas))
}

/// Visual state rendered into the toolbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolbarSnapshot {
    pub phase: Phase,
    pub frozen: bool,
    pub trail: bool,
    pub input_overlay: bool,
    pub camera: bool,
    pub audio_only: bool,
    pub hovered: Option<ToolbarItem>,
}

#[derive(Clone, Copy, Debug)]
struct DragState {
    grab_x: i32,
    grab_y: i32,
}

/// Pure placement & drag state for the recording toolbar.
#[derive(Clone, Debug)]
pub struct ToolbarState {
    placement: ToolbarPlacement,
    horizontal_for_drawing: bool,
    dragging: Option<DragState>,
    drag_origin_rect: Option<ScreenRect>,
}

/// Pixel dimensions of the toolbar for a given orientation.
pub fn toolbar_size(orientation: Orientation) -> Size {
    let main_axis: u32 = PADDING * 2
        + ToolbarItem::ALL.iter().map(|item| item.span()).sum::<u32>()
        + GAP * (ToolbarItem::ALL.len() as u32 - 1);
    let cross_axis: u32 = PADDING * 2 + BUTTON;
    match orientation {
        Orientation::Horizontal => Size::new(main_axis, cross_axis).expect("non-zero"),
        Orientation::Vertical => Size::new(cross_axis, main_axis).expect("non-zero"),
    }
}

impl ToolbarState {
    /// Starts docked centered against the top edge of `work_area`.
    pub fn new(work_area: ScreenRect) -> Self {
        let size = toolbar_size(Orientation::Horizontal);
        let offset = work_area.x + (work_area.width as i32 - size.width() as i32) / 2;
        Self { placement: ToolbarPlacement::Docked { edge: DockEdge::Top, offset },
            horizontal_for_drawing: false, dragging: None, drag_origin_rect: None }
    }

    pub fn placement(&self) -> ToolbarPlacement {
        self.placement
    }

    pub fn set_placement(&mut self, placement: ToolbarPlacement) {
        self.placement = placement;
    }

    pub fn dock_edge(&self) -> Option<DockEdge> {
        match self.placement {
            ToolbarPlacement::Docked { edge, .. } => Some(edge),
            ToolbarPlacement::Floating { .. } => None,
        }
    }

    /// Reflow a side dock only when the room reserved above the drawing panel
    /// fits a horizontal bar but no longer fits a vertical one. Keep the saved
    /// dock edge and offset so they still apply when drawing closes.
    pub fn set_drawing_room(&mut self, room: Option<ScreenRect>) {
        self.horizontal_for_drawing = room.is_some_and(|room| {
            let horizontal = toolbar_size(Orientation::Horizontal);
            room.width >= horizontal.width() && room.height >= horizontal.height()
                && room.height < toolbar_size(Orientation::Vertical).height()
        });
    }

    pub fn orientation(&self) -> Orientation {
        match self.placement {
            ToolbarPlacement::Docked { edge: DockEdge::Left | DockEdge::Right, .. }
                if !self.horizontal_for_drawing => Orientation::Vertical,
            _ => Orientation::Horizontal,
        }
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging.is_some()
    }

    /// Screen rectangle of the toolbar, clamped inside `work_area`.
    pub fn rect(&self, work_area: ScreenRect) -> ScreenRect {
        let size = toolbar_size(self.orientation());
        let (w, h) = (size.width(), size.height());
        let clamp_x = |x: i32| clamp_axis(x, work_area.x, work_area.width, w);
        let clamp_y = |y: i32| clamp_axis(y, work_area.y, work_area.height, h);
        let (x, y) = match self.placement {
            ToolbarPlacement::Docked { edge: DockEdge::Top, offset } => (clamp_x(offset), work_area.y),
            ToolbarPlacement::Docked { edge: DockEdge::Bottom, offset } => {
                (clamp_x(offset), work_area.y + work_area.height as i32 - h as i32)
            }
            ToolbarPlacement::Docked { edge: DockEdge::Left, offset } => (work_area.x, clamp_y(offset)),
            ToolbarPlacement::Docked { edge: DockEdge::Right, offset } => {
                (work_area.x + work_area.width as i32 - w as i32, clamp_y(offset))
            }
            ToolbarPlacement::Floating { x, y } => (clamp_x(x), clamp_y(y)),
        };
        ScreenRect { x, y, width: w, height: h }
    }

    /// Starts dragging from screen coordinates `(screen_x, screen_y)`.
    pub fn begin_drag(&mut self, screen_x: i32, screen_y: i32, work_area: ScreenRect) {
        let current = self.rect(work_area);
        let grab_x = (screen_x - current.x).clamp(0, current.width as i32 - 1);
        let grab_y = (screen_y - current.y).clamp(0, current.height as i32 - 1);
        self.drag_origin_rect = Some(current);
        self.dragging = Some(DragState { grab_x, grab_y });
    }

    /// True if screen point `(x, y)` lies inside the toolbar's current `rect`
    /// OR its pre-drag handle rect (so a fast drag within one timer tick never
    /// leaks the handle-press click into the video click-ripple overlay).
    pub fn covers_click(&self, current_rect: ScreenRect, x: i32, y: i32) -> bool {
        let inside = |r: ScreenRect| {
            x >= r.x && x < r.x + r.width as i32 && y >= r.y && y < r.y + r.height as i32
        };
        inside(current_rect) || self.drag_origin_rect.is_some_and(inside)
    }

    /// Clears the remembered pre-drag rect once dragging has finished and the
    /// input HUD has drained pending events.
    pub fn clear_settled_drag_origin(&mut self) {
        if self.dragging.is_none() {
            self.drag_origin_rect = None;
        }
    }

    /// Updates position while dragging; floats horizontally under the cursor and
    /// clamps inside `work_area`.
    pub fn drag_to(&mut self, screen_x: i32, screen_y: i32, work_area: ScreenRect) -> ScreenRect {
        let Some(drag) = self.dragging else { return self.rect(work_area) };
        let size = toolbar_size(Orientation::Horizontal);
        let grab_x = drag.grab_x.min(size.width() as i32 - 1);
        let grab_y = drag.grab_y.min(size.height() as i32 - 1);
        let x = clamp_axis(screen_x - grab_x, work_area.x, work_area.width, size.width());
        let y = clamp_axis(screen_y - grab_y, work_area.y, work_area.height, size.height());
        self.placement = ToolbarPlacement::Floating { x, y };
        self.rect(work_area)
    }

    /// Finishes dragging and docks to the nearest edge if within [`DOCK_SNAP_PX`].
    pub fn end_drag(&mut self, screen_x: i32, screen_y: i32, work_area: ScreenRect) -> ScreenRect {
        let rect = self.drag_to(screen_x, screen_y, work_area);
        self.dragging = None;

        let left = (rect.x - work_area.x).max(0);
        let right = ((work_area.x + work_area.width as i32) - (rect.x + rect.width as i32)).max(0);
        let top = (rect.y - work_area.y).max(0);
        let bottom = ((work_area.y + work_area.height as i32) - (rect.y + rect.height as i32)).max(0);

        let candidates = [
            (top, DockEdge::Top),
            (bottom, DockEdge::Bottom),
            (left, DockEdge::Left),
            (right, DockEdge::Right),
        ];
        if let Some(&(dist, edge)) = candidates.iter().min_by_key(|&&(dist, _)| dist)
            && dist <= DOCK_SNAP_PX
        {
            let offset = match edge {
                DockEdge::Top | DockEdge::Bottom => rect.x,
                DockEdge::Left | DockEdge::Right => rect.y,
            };
            self.placement = ToolbarPlacement::Docked { edge, offset };
        }
        self.rect(work_area)
    }

    /// Local bounding rectangle of each toolbar item in window pixels.
    pub fn items(&self) -> impl Iterator<Item = (ToolbarItem, PixelRect)> {
        items_for(self.orientation())
    }

    /// Hit-tests window-local coordinates `(local_x, local_y)`.
    pub fn hit(&self, local_x: i32, local_y: i32) -> Option<ToolbarItem> {
        let (x, y) = (u32::try_from(local_x).ok()?, u32::try_from(local_y).ok()?);
        self.items()
            .find(|(_, r)| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height)
            .map(|(item, _)| item)
    }
}

fn clamp_axis(pos: i32, origin: i32, area_len: u32, bar_len: u32) -> i32 {
    let max = origin + (area_len as i32 - bar_len as i32).max(0);
    pos.clamp(origin, max)
}

/// Local rectangles for all items in the requested orientation.
pub fn items_for(orientation: Orientation) -> impl Iterator<Item = (ToolbarItem, PixelRect)> {
    let mut cursor = PADDING;
    let mut rects = Vec::with_capacity(ToolbarItem::ALL.len());
    for item in ToolbarItem::ALL {
        let span = item.span();
        let rect = match orientation {
            Orientation::Horizontal => PixelRect { x: cursor, y: PADDING, width: span, height: BUTTON },
            Orientation::Vertical => PixelRect { x: PADDING, y: cursor, width: BUTTON, height: span },
        };
        rects.push((item, rect));
        cursor += span + GAP;
    }
    rects.into_iter()
}

/// Renders the toolbar as a straight-alpha RGBA layer.
pub fn render_toolbar(orientation: Orientation, state: ToolbarSnapshot) -> RgbaLayer {
    let size = toolbar_size(orientation);
    let (w, h) = (size.width(), size.height());
    let mut bg = vec![0u8; w as usize * h as usize * 4];

    paint_rounded_box(
        &mut bg, w, PixelRect { x: 0, y: 0, width: w, height: h }, CORNER_RADIUS,
        theme::rgba(theme::SHELL, 246), Some(theme::rgba(theme::BORDER, 250)),
    );

    let mut marks = Vec::new();
    let at = |x: u32, y: u32| FramePoint { x, y };
    for (item, rect) in items_for(orientation) {
        let disabled = item.unavailable(state).is_some();
        let active = !disabled
            && match item {
                ToolbarItem::FreezeCanvas => state.frozen,
                ToolbarItem::CursorTrail => state.trail,
                ToolbarItem::InputOverlay => state.input_overlay,
                ToolbarItem::Camera => state.camera,
                _ => false,
            };
        let hovered = state.hovered == Some(item);

        if item != ToolbarItem::Handle {
            let fill = if item == ToolbarItem::Stop {
                if hovered { [130, 41, 41, 255] } else { [103, 36, 36, 255] }
            } else {
                theme::rgba(if disabled { theme::SHELL }
                    else if hovered { theme::HOVER }
                    else if active { theme::SELECTED }
                    else { theme::CONTROL }, 255)
            };
            let border = active.then(|| theme::rgba(theme::ACCENT, 255));
            paint_rounded_box(&mut bg, w, rect, 6, fill, border);
        }

        let cx = rect.x + rect.width / 2;
        let cy = rect.y + rect.height / 2;
        let color = theme::ink(if disabled { theme::DISABLED } else { theme::TEXT });
        let point = |(x, y): (i32, i32)| at(cx.saturating_add_signed(x), cy.saturating_add_signed(y));
        let path = |coords: &[(i32, i32)]| Mark::Pen {
            color, width: 2, points: coords.iter().copied().map(point).collect(),
        };
        match item {
            ToolbarItem::Handle => {
                let dot = if state.phase == Phase::Paused {
                    Color { r: 245, g: 158, b: 11 }
                } else {
                    Color { r: 239, g: 68, b: 68 }
                };
                let grip = theme::ink(theme::MUTED);
                match orientation {
                    Orientation::Horizontal => {
                        marks.push(Mark::Pen { color: dot, width: 6, points: vec![at(cx, rect.y + 6)] });
                        for dy in [15, 21, 27] {
                            marks.push(Mark::Pen { color: grip, width: 3, points: vec![at(cx - 3, rect.y + dy)] });
                            marks.push(Mark::Pen { color: grip, width: 3, points: vec![at(cx + 3, rect.y + dy)] });
                        }
                    }
                    Orientation::Vertical => {
                        marks.push(Mark::Pen { color: dot, width: 6, points: vec![at(rect.x + 6, cy)] });
                        for dx in [15, 21, 27] {
                            marks.push(Mark::Pen { color: grip, width: 3, points: vec![at(rect.x + dx, cy - 3)] });
                            marks.push(Mark::Pen { color: grip, width: 3, points: vec![at(rect.x + dx, cy + 3)] });
                        }
                    }
                }
            }
            ToolbarItem::PauseResume if state.phase == Phase::Paused => {
                marks.push(Mark::Pen {
                    color: Color { r: 74, g: 222, b: 128 }, width: 2,
                    points: [(-6, -7), (7, 0), (-6, 7), (-6, -7)].into_iter().map(point).collect(),
                });
            }
            ToolbarItem::PauseResume => {
                for dx in [-4, 4] {
                    marks.push(path(&[(dx, -7), (dx, 7)]));
                }
            }
            ToolbarItem::Screenshot => {
                // Interlocking crop corners.
                marks.push(path(&[(-5, 9), (-5, -5), (9, -5)]));
                marks.push(path(&[(-9, 5), (5, 5), (5, -9)]));
            }
            ToolbarItem::FreezeCanvas => marks.extend(crate::canvas_controls::pencil(cx, cy, color)),
            ToolbarItem::CursorTrail => {
                marks.push(path(&[(-3, -9), (8, 0), (3, 1), (6, 6), (3, 8), (0, 3), (-3, 6), (-3, -9)]));
                marks.push(path(&[(-8, 2), (-8, 2)]));
                marks.push(path(&[(-10, 7), (-10, 7)]));
            }
            ToolbarItem::InputOverlay => {
                marks.push(path(&[(-9, -6), (9, -6), (9, 6), (-9, 6), (-9, -6)]));
                for dx in [-5, 0, 5] {
                    marks.push(path(&[(dx, -2), (dx, -2)]));
                }
                marks.push(path(&[(-5, 2), (5, 2)]));
            }
            ToolbarItem::Camera => {
                marks.push(path(&[(-9, -6), (3, -6), (3, 6), (-9, 6), (-9, -6)]));
                marks.push(path(&[(3, -2), (9, -6), (9, 6), (3, 2)]));
            }
            ToolbarItem::Stop => {
                let stop_box = PixelRect { x: cx - 6, y: cy - 6, width: 12, height: 12 };
                paint_rounded_box(&mut bg, w, stop_box, 2, [248, 113, 113, 255], None);
            }
        }
    }

    let base = RgbaLayer::from_pixels(size, bg).expect("sized");
    blend_over(&base, &render_marks(&marks, size))
}

pub(crate) fn paint_rounded_box(
    pixels: &mut [u8], stride_px: u32, rect: PixelRect, radius: u32, fill: [u8; 4], border: Option<[u8; 4]>,
) {
    for ly in 0..rect.height {
        for lx in 0..rect.width {
            if let Some(distance) = rounded_rect_edge_distance(lx, ly, rect.width, rect.height, radius) {
                let rgba = if distance <= 1.2 { border.unwrap_or(fill) } else { fill };
                let gx = rect.x + lx;
                let gy = rect.y + ly;
                let idx = (gy as usize * stride_px as usize + gx as usize) * 4;
                pixels[idx..idx + 4].copy_from_slice(&rgba);
            }
        }
    }
}

/// Returns `Some(distance_inside_edge)` if `(x, y)` lies inside the rounded
/// rectangle `(w, h, radius)`, or `None` if outside.
fn rounded_rect_edge_distance(x: u32, y: u32, w: u32, h: u32, radius: u32) -> Option<f32> {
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
