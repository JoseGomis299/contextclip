use std::time::{Duration, Instant};

use recorder_interaction::{ComposedFrame, FramePoint, Size, render_trail};
use recorder_library::{InputEventKind, MouseButtonKind};

use recorder_app::camera::CameraOverlayState;
use recorder_app::canvas::Board;
use recorder_app::canvas_controls::{PaletteItem, PanelGrid};
use recorder_app::input_hud::{CLICK_LIFETIME, KeyToken, MouseButton};
use recorder_app::mapping::SourceMapping;
use recorder_app::overlay_workspace::{
    LifecycleAction, OverlayKind, OverlayWorkspace, WorkspaceInput, dual_render, map_trail_points,
};
use recorder_app::session::{Phase, Request, ShellState};
use recorder_app::sources::ScreenRect;
use recorder_app::toolbar::ToolbarState;

fn hd_mapping() -> SourceMapping {
    let bounds = ScreenRect { x: 0, y: 0, width: 1280, height: 720 };
    let size = Size::new(1280, 720).unwrap();
    SourceMapping::new(bounds, size)
}

fn work_area() -> ScreenRect {
    ScreenRect { x: 0, y: 0, width: 1920, height: 1040 }
}

#[test]
fn reconcile_drives_start_pause_audio_only_and_stop_uniformly() {
    let mut ws = OverlayWorkspace::new();
    let idle = ShellState {
        phase: Phase::Idle,
        frozen: false,
        trail: false,
        input_overlay: true,
        camera: false,
        audio_only: false,
    };
    let p_idle = ws.reconcile(idle);
    assert_eq!(p_idle.toolbar, LifecycleAction::Keep);
    assert!(!p_idle.redraw_toolbar);
    assert_eq!(p_idle.input_hud, LifecycleAction::Keep);

    // Start recording video with camera & trail enabled.
    let rec = ShellState {
        phase: Phase::Recording,
        frozen: false,
        trail: true,
        input_overlay: true,
        camera: true,
        audio_only: false,
    };
    let p_rec = ws.reconcile(rec);
    assert_eq!(p_rec.toolbar, LifecycleAction::Open);
    assert!(p_rec.redraw_toolbar);
    assert_eq!(p_rec.trail, LifecycleAction::Open);
    assert_eq!(p_rec.input_hud, LifecycleAction::Open);
    assert_eq!(p_rec.camera, LifecycleAction::Open);
    assert!(!p_rec.close_canvas && !p_rec.close_picker);

    // Realize open state in workspace.
    let area = work_area();
    let tb = ToolbarState::new(area);
    let tb_rect = tb.rect(area);
    ws.open_toolbar(tb, tb_rect);
    ws.open_trail(hd_mapping());
    ws.open_input_hud(hd_mapping());
    ws.open_camera(CameraOverlayState::new(area));
    ws.canvas_open = true;
    ws.picker_open = true;

    // Pause closes input HUD, unfreeze closes canvas, keeping toolbar/trail/camera.
    let paused = ShellState { phase: Phase::Paused, frozen: false, ..rec };
    let p_pause = ws.reconcile(paused);
    assert_eq!(p_pause.toolbar, LifecycleAction::Keep);
    assert_eq!(p_pause.input_hud, LifecycleAction::Close);
    assert_eq!(p_pause.camera, LifecycleAction::Keep);
    assert_eq!(p_pause.trail, LifecycleAction::Keep);
    assert!(p_pause.close_canvas);
    assert!(!p_pause.close_picker);

    // Audio-only closes visual overlays while keeping toolbar.
    let audio = ShellState { phase: Phase::Recording, audio_only: true, ..rec };
    let p_audio = ws.reconcile(audio);
    assert_eq!(p_audio.toolbar, LifecycleAction::Keep);
    assert_eq!(p_audio.trail, LifecycleAction::Close);
    assert_eq!(p_audio.input_hud, LifecycleAction::Close);
    assert_eq!(p_audio.camera, LifecycleAction::Close);

    // Stopping closes toolbar, input HUD, camera, canvas, picker (keeping trail if still armed).
    let p_stop = ws.reconcile(ShellState { trail: false, ..idle });
    assert_eq!(p_stop.toolbar, LifecycleAction::Close);
    assert_eq!(p_stop.trail, LifecycleAction::Close);
    assert_eq!(p_stop.input_hud, LifecycleAction::Close);
    assert_eq!(p_stop.camera, LifecycleAction::Close);
    assert!(p_stop.close_canvas);
    assert!(p_stop.close_picker);
}

#[test]
fn drain_input_suppresses_clicks_across_overlays_and_clears_settled_drag_origins() {
    let mut ws = OverlayWorkspace::new();
    let area = work_area();
    let mut tb = ToolbarState::new(area);
    let origin = tb.rect(area);
    let origin_x = origin.x + 8;
    let origin_y = origin.y + 10;

    // Fast handle drag: end_drag settles toolbar far below origin, while keeping origin suppressed for one drain.
    tb.begin_drag(origin_x, origin_y, area);
    let settled = tb.end_drag(origin_x, origin_y + 220, area);
    ws.open_toolbar(tb, settled);

    let cam_state = CameraOverlayState::new(area);
    let cam_rect = cam_state.rect();
    ws.open_camera(cam_state);
    ws.open_input_hud(hd_mapping());
    ws.canvas_open = true;

    let now = Instant::now();
    let mut to_frame = |x: i32, y: i32| Some(FramePoint { x: x as u32, y: y as u32 });
    let mut canvas_controls = |x: i32, y: i32| x == 40 && y == 40;

    let out = ws.drain_input(
        [
            WorkspaceInput::Click { x: origin_x, y: origin_y, button: MouseButton::Left },
            WorkspaceInput::Click { x: settled.x + 12, y: settled.y + 12, button: MouseButton::Left },
            WorkspaceInput::Click { x: cam_rect.x + 12, y: cam_rect.y + 12, button: MouseButton::Left },
            WorkspaceInput::Click { x: 40, y: 40, button: MouseButton::Left },
            WorkspaceInput::Click { x: 300, y: 300, button: MouseButton::Right },
            WorkspaceInput::Key(KeyToken::Char('A')),
        ],
        &mut canvas_controls,
        &mut to_frame,
        now,
    );

    assert_eq!(
        out.recorded_events,
        [
            InputEventKind::Click { button: MouseButtonKind::Right, x: 300, y: 300 },
            InputEventKind::Key { label: "A".into(), is_chord: false },
        ]
    );
    assert!(out.hud_needs_draw && out.hud_visible);

    // Settled origin was cleared by the drain, so a subsequent click at origin_rect reaches the HUD.
    let after_clear = ws.drain_input(
        [WorkspaceInput::Click { x: origin_x, y: origin_y, button: MouseButton::Left }],
        &mut canvas_controls,
        &mut to_frame,
        now + Duration::from_millis(10),
    );
    assert_eq!(
        after_clear.recorded_events,
        [InputEventKind::Click { button: MouseButtonKind::Left, x: origin_x as u32, y: origin_y as u32 }]
    );

    // Picker suppresses all clicks and keys while letting old HUD state expire.
    ws.picker_open = true;
    let suppressed = ws.drain_input(
        [
            WorkspaceInput::Click { x: 500, y: 500, button: MouseButton::Left },
            WorkspaceInput::Key(KeyToken::Char('B')),
        ],
        &mut canvas_controls,
        &mut to_frame,
        now + CLICK_LIFETIME + Duration::from_secs(2),
    );
    assert!(suppressed.recorded_events.is_empty());
    assert!(suppressed.hud_needs_draw && !suppressed.hud_visible);
}

#[test]
fn drawing_dropdown_click_stays_out_of_hud_but_the_same_point_is_live_after_dismissal() {
    let mut ws = OverlayWorkspace::new();
    let area = work_area();
    let grid = PanelGrid::new(area);
    let tb = ToolbarState::new(area);
    let bar = tb.rect(grid.toolbar_area(area));
    ws.open_toolbar(tb.clone(), bar);
    ws.open_input_hud(hd_mapping());
    ws.canvas_open = true;
    let size = Size::new(4, 4).unwrap();
    let frame = ComposedFrame { id: 1, image: vec![], size, media_time: Duration::ZERO };
    let mut board = Board::new(frame, size);
    board.press_item(PaletteItem::Ink);
    let expanded = grid.bounds(area, Some((&tb, bar)), board.panel());
    let (_, option) = grid.items(board.panel()).find(|(item, _)| *item == PaletteItem::Color(3)).unwrap();
    let (x, y) = (expanded.x + option.x as i32 + 3, expanded.y + option.y as i32 + 3);
    let click = WorkspaceInput::Click { x, y, button: MouseButton::Left };
    let mut to_frame = |x, y| Some(FramePoint { x: x as u32, y: y as u32 });
    let now = Instant::now();
    // Like the shell's pointer dispatch, drain against the presented bounds before
    // committing the selection, which removes this swatch from the panel.
    let hidden = ws.drain_input([click.clone()], &mut |x, y| expanded.contains(x, y), &mut to_frame, now);
    assert!(hidden.recorded_events.is_empty());
    assert!(!hidden.hud_needs_draw && !hidden.hud_visible);
    board.press_item(PaletteItem::Color(3));
    assert_eq!(board.take_recording_update(), None);
    let collapsed = grid.bounds(area, Some((&tb, bar)), board.panel());
    let shown = ws.drain_input([click], &mut |x, y| collapsed.contains(x, y), &mut to_frame, now);
    assert_eq!(shown.recorded_events, [InputEventKind::Click {
        button: MouseButtonKind::Left, x: x as u32, y: y as u32,
    }]);
    assert!(shown.hud_needs_draw && shown.hud_visible);
}

#[test]
fn dual_render_shares_1_to_1_and_scales_otherwise() {
    let win_size = Size::new(1280, 720).unwrap();
    let same_video = hd_mapping();
    let rendered = dual_render(
        true,
        &same_video,
        win_size,
        &same_video,
        |sz, _| recorder_interaction::RgbaLayer::new(sz),
    );
    assert_eq!(rendered.window.size(), win_size);
    assert_eq!(rendered.video.as_ref().unwrap().size(), win_size);

    let scaled_video = SourceMapping::new(
        ScreenRect { x: 0, y: 0, width: 1280, height: 720 },
        Size::new(640, 360).unwrap(),
    );
    let rendered_scaled = dual_render(
        true,
        &same_video,
        win_size,
        &scaled_video,
        |sz, map| {
            let mut pts = std::collections::VecDeque::new();
            pts.push_back(((640, 360), Instant::now()));
            let mapped = map_trail_points(&pts, Instant::now(), map);
            render_trail(&mapped, sz)
        },
    );
    assert_eq!(rendered_scaled.window.size(), win_size);
    assert_eq!(rendered_scaled.video.as_ref().unwrap().size(), Size::new(640, 360).unwrap());

    let hidden = dual_render(
        false,
        &same_video,
        win_size,
        &same_video,
        |sz, _| recorder_interaction::RgbaLayer::new(sz),
    );
    assert!(hidden.video.is_none());
}

#[test]
fn overlay_failed_maps_back_to_session_toggle_and_preserves_last_camera_rect() {
    let mut ws = OverlayWorkspace::new();
    let area = work_area();
    ws.open_trail(hd_mapping());
    ws.open_camera(CameraOverlayState::new(area));
    ws.open_input_hud(hd_mapping());
    ws.canvas_open = true;

    assert_eq!(ws.overlay_failed(OverlayKind::Trail), Request::ToggleTrail);
    assert!(ws.trail.is_none());
    assert_eq!(ws.overlay_failed(OverlayKind::Camera), Request::ToggleCamera);
    assert!(ws.camera.is_none() && ws.last_camera_rect.is_some());
    assert_eq!(ws.overlay_failed(OverlayKind::InputHud), Request::ToggleInputOverlay);
    assert!(ws.input_hud.is_none());
    assert_eq!(ws.overlay_failed(OverlayKind::Canvas), Request::ToggleFreeze);
    assert!(!ws.canvas_open);
}
