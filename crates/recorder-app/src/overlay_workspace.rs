//! Platform-free overlay coordination for the desktop shell (`win`).
//!
//! Owns the pure state and cross-overlay invariants for all six overlays
//! (toolbar, camera PiP/fullscreen, cursor trail, click/keystroke HUD, frozen
//! annotation canvas, and screenshot region picker): lifecycle reconciliation,
//! shared preview/video dual-rendering, click suppression during pointer drain,
//! settled drag-origin clearing, and failure rollbacks.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use recorder_interaction::{FramePoint, RgbaLayer, Size, TRAIL_LIFETIME};
use recorder_library::{InputEventKind, MouseButtonKind};

use crate::camera::{CameraHit, CameraOverlayState};
use crate::input_hud::{InputHudState, KeyToken, MouseButton};
use crate::mapping::SourceMapping;
use crate::pixels::window_layer_is_video_layer;
use crate::session::{Phase, Request, ShellState};
use crate::sources::ScreenRect;
use crate::toolbar::{ToolbarItem, ToolbarState};

/// Lifecycle decision for an overlay derived from the session [`ShellState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleAction {
    Keep,
    Open,
    Close,
}

/// Complete reconciliation plan across all six overlays for one shell state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverlayPlan {
    pub toolbar: LifecycleAction,
    pub redraw_toolbar: bool,
    pub trail: LifecycleAction,
    pub input_hud: LifecycleAction,
    pub camera: LifecycleAction,
    pub close_canvas: bool,
    pub close_picker: bool,
}

/// Overlay types that roll back their toggle flag in [`crate::session::RecordingSession`]
/// if native window/hook setup fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayKind {
    Trail,
    Camera,
    InputHud,
    Canvas,
}

/// One raw input event drained on the UI timer before forwarding to the HUD/session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceInput {
    Click { x: i32, y: i32, button: MouseButton },
    Key(KeyToken),
}

/// Pure result of draining input events through [`OverlayWorkspace::drain_input`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrainOutcome {
    pub recorded_events: Vec<InputEventKind>,
    pub hud_needs_draw: bool,
    pub hud_visible: bool,
}

/// Output of [`dual_render`]: the window layer to present locally plus the
/// optional layer for the recorded video stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DualRendered {
    pub window: RgbaLayer,
    pub video: Option<RgbaLayer>,
}

/// Platform-free state for the floating toolbar.
#[derive(Clone, Debug)]
pub struct ToolbarWorkspace {
    pub state: ToolbarState,
    pub hovered: Option<ToolbarItem>,
    pub rect: ScreenRect,
}

/// Platform-free state for the floating/fullscreen camera window.
#[derive(Clone, Debug)]
pub struct CameraWorkspace {
    pub state: CameraOverlayState,
    pub hovered: Option<CameraHit>,
}

/// Platform-free state for the click-through cursor trail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrailWorkspace {
    pub window: SourceMapping,
    pub points: VecDeque<((i32, i32), Instant)>,
    pub visible: bool,
}

/// Platform-free state for the click/keystroke HUD.
#[derive(Clone, Debug)]
pub struct InputHudWorkspace {
    pub window: SourceMapping,
    pub state: InputHudState,
    pub visible: bool,
}

/// Platform-free coordinator across all six overlays.
#[derive(Default)]
pub struct OverlayWorkspace {
    pub toolbar: Option<ToolbarWorkspace>,
    pub camera: Option<CameraWorkspace>,
    pub trail: Option<TrailWorkspace>,
    pub input_hud: Option<InputHudWorkspace>,
    pub last_camera_rect: Option<ScreenRect>,
    pub canvas_open: bool,
    pub picker_open: bool,
}

impl OverlayWorkspace {
    pub fn new() -> Self {
        Self::default()
    }

    /// Computes what each overlay must do to match `state`. Both UI requests and
    /// remote starts reconcile through this single rule set.
    pub fn reconcile(&self, state: ShellState) -> OverlayPlan {
        let toolbar_wanted = state.phase != Phase::Idle;
        let trail_wanted = state.trail && !state.audio_only;
        let input_hud_wanted = state.phase == Phase::Recording && state.input_overlay && !state.audio_only;
        let camera_wanted = state.phase != Phase::Idle && state.camera && !state.audio_only;

        OverlayPlan {
            toolbar: action(self.toolbar.is_some(), toolbar_wanted),
            redraw_toolbar: toolbar_wanted,
            trail: action(self.trail.is_some(), trail_wanted),
            input_hud: action(self.input_hud.is_some(), input_hud_wanted),
            camera: action(self.camera.is_some(), camera_wanted),
            close_canvas: !state.frozen && self.canvas_open,
            close_picker: state.phase == Phase::Idle && self.picker_open,
        }
    }

    /// Maps an overlay creation/startup failure back to the toggle request that
    /// clears its flag in the session, cleaning up partial workspace state.
    pub fn overlay_failed(&mut self, kind: OverlayKind) -> Option<Request> {
        match kind {
            OverlayKind::Trail => {
                self.trail = None;
                Some(Request::ToggleTrail)
            }
            OverlayKind::Camera => {
                self.close_camera();
                Some(Request::ToggleCamera)
            }
            OverlayKind::InputHud => {
                self.input_hud = None;
                Some(Request::ToggleInputOverlay)
            }
            OverlayKind::Canvas => {
                self.canvas_open = false;
                Some(Request::ToggleFreeze)
            }
        }
    }

    /// Computes the initial camera rectangle for a new camera overlay from
    /// [`Self::last_camera_rect`] or the target's work area.
    pub fn camera_initial_state(
        &self,
        target_bounds: ScreenRect,
        work_area: impl FnOnce(i32, i32) -> ScreenRect,
        monitor_bounds: impl FnOnce(i32, i32) -> ScreenRect,
    ) -> CameraOverlayState {
        match self.last_camera_rect {
            Some(saved) => {
                let bounds = monitor_bounds(saved.x + saved.width as i32 / 2, saved.y + saved.height as i32 / 2);
                CameraOverlayState::from_rect(saved, bounds)
            }
            None => {
                let area = work_area(
                    target_bounds.x + target_bounds.width as i32 / 2,
                    target_bounds.y + target_bounds.height as i32 / 2,
                );
                CameraOverlayState::new(area)
            }
        }
    }

    pub fn open_toolbar(&mut self, state: ToolbarState, rect: ScreenRect) {
        self.toolbar = Some(ToolbarWorkspace { state, hovered: None, rect });
    }

    pub fn close_toolbar(&mut self) -> Option<ToolbarWorkspace> {
        self.toolbar.take()
    }

    pub fn open_camera(&mut self, state: CameraOverlayState) {
        self.camera = Some(CameraWorkspace { state, hovered: None });
    }

    pub fn close_camera(&mut self) -> Option<CameraWorkspace> {
        let cam = self.camera.take()?;
        self.last_camera_rect = Some(cam.state.pip_rect());
        Some(cam)
    }

    pub fn open_trail(&mut self, window: SourceMapping) {
        self.trail = Some(TrailWorkspace { window, points: VecDeque::new(), visible: false });
    }

    pub fn close_trail(&mut self) -> Option<TrailWorkspace> {
        self.trail.take()
    }

    pub fn open_input_hud(&mut self, window: SourceMapping) {
        self.input_hud = Some(InputHudWorkspace {
            window,
            state: InputHudState::default(),
            visible: false,
        });
    }

    pub fn close_input_hud(&mut self) -> Option<InputHudWorkspace> {
        self.input_hud.take()
    }

    /// Advances cursor-trail sample history at `now`, returning `Some(visible)`
    /// when the trail window/video layer needs an update (either drawing points
    /// or clearing a previously visible trail).
    pub fn tick_trail(&mut self, cursor: Option<(i32, i32)>, now: Instant) -> Option<bool> {
        let trail = self.trail.as_mut()?;
        if let Some(pos) = cursor
            && trail.points.back().is_none_or(|(last, _)| *last != pos)
        {
            trail.points.push_back((pos, now));
        }
        while trail
            .points
            .front()
            .is_some_and(|(_, when)| now.saturating_duration_since(*when) >= TRAIL_LIFETIME)
        {
            trail.points.pop_front();
        }
        if trail.points.is_empty() && !trail.visible {
            return None;
        }
        trail.visible = !trail.points.is_empty();
        Some(trail.visible)
    }

    /// Drains raw clicks and keystrokes through cross-overlay click suppression
    /// (region picker, toolbar + settled drag origin, camera + settled drag origin,
    /// and canvas controls), updates HUD state, clears settled drag origins once
    /// drained, and returns the frame-space events to save.
    pub fn drain_input(
        &mut self,
        inputs: impl IntoIterator<Item = WorkspaceInput>,
        canvas_controls_hit: &mut dyn FnMut(i32, i32) -> bool,
        to_frame: &mut dyn FnMut(i32, i32) -> Option<FramePoint>,
        now: Instant,
    ) -> DrainOutcome {
        let suppress_all = self.picker_open;
        let canvas_open = self.canvas_open;
        let mut recorded_events = Vec::new();

        if let Some(hud) = self.input_hud.as_mut() {
            for event in inputs {
                if suppress_all {
                    continue;
                }
                match event {
                    WorkspaceInput::Click { x, y, button } => {
                        let on_toolbar = self.toolbar.as_ref().is_some_and(|tb| tb.state.covers_click(tb.rect, x, y));
                        let on_camera = self.camera.as_ref().is_some_and(|cam| cam.state.covers_click(x, y));
                        let on_canvas_controls = canvas_open && canvas_controls_hit(x, y);
                        if !on_toolbar && !on_camera && !on_canvas_controls {
                            hud.state.push_click(x, y, button, now);
                            if let Some(frame_pt) = to_frame(x, y) {
                                let kind_btn = match button {
                                    MouseButton::Left => MouseButtonKind::Left,
                                    MouseButton::Right => MouseButtonKind::Right,
                                    MouseButton::Middle => MouseButtonKind::Middle,
                                };
                                recorded_events.push(InputEventKind::Click {
                                    button: kind_btn,
                                    x: frame_pt.x,
                                    y: frame_pt.y,
                                });
                            }
                        }
                    }
                    WorkspaceInput::Key(token) => {
                        let (label, is_chord) = match &token {
                            KeyToken::Char(ch) => (ch.to_string(), false),
                            KeyToken::Special(s) => (s.clone(), false),
                            KeyToken::Chord(s) => (s.clone(), true),
                        };
                        hud.state.push_key(token, now);
                        recorded_events.push(InputEventKind::Key { label, is_chord });
                    }
                }
            }
        }

        if let Some(tb) = self.toolbar.as_mut() {
            tb.state.clear_settled_drag_origin();
        }
        if let Some(cam) = self.camera.as_mut() {
            cam.state.clear_settled_interaction_origin();
        }

        let Some(hud) = self.input_hud.as_mut() else {
            return DrainOutcome::default();
        };
        hud.state.prune(now);
        if hud.state.is_empty() && !hud.visible {
            return DrainOutcome { recorded_events, hud_needs_draw: false, hud_visible: false };
        }
        hud.visible = !hud.state.is_empty();
        DrainOutcome {
            recorded_events,
            hud_needs_draw: true,
            hud_visible: hud.visible,
        }
    }
}

fn action(is_open: bool, wanted: bool) -> LifecycleAction {
    match (is_open, wanted) {
        (false, true) => LifecycleAction::Open,
        (true, false) => LifecycleAction::Close,
        _ => LifecycleAction::Keep,
    }
}

/// Renders an overlay for both its native window and the recorded video stream,
/// reusing the window's raster when window bounds and video frame match 1:1.
pub fn dual_render(
    visible: bool,
    window: &SourceMapping,
    window_size: Size,
    video: &SourceMapping,
    render: impl Fn(Size, &dyn Fn(i32, i32) -> Option<FramePoint>) -> RgbaLayer,
) -> DualRendered {
    let on_window = render(window_size, &|x, y| {
        window.to_window(x, y).map(|(wx, wy)| FramePoint { x: wx, y: wy })
    });
    let in_video = if !visible {
        None
    } else if window_layer_is_video_layer(window, window_size, video) {
        Some(on_window.clone())
    } else {
        Some(render(video.frame(), &|x, y| video.to_frame(x, y)))
    };
    DualRendered { window: on_window, video: in_video }
}

/// Convenience wrapper converting cursor samples `((x, y), when)` into frame/window
/// points relative to `now` for trail rendering.
pub fn map_trail_points(
    points: &VecDeque<((i32, i32), Instant)>,
    now: Instant,
    map: &dyn Fn(i32, i32) -> Option<FramePoint>,
) -> Vec<(FramePoint, Duration)> {
    points
        .iter()
        .filter_map(|&((x, y), when)| Some((map(x, y)?, now.saturating_duration_since(when))))
        .collect()
}
