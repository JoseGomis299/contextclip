use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use recorder_app::config::{Action, Config, ConfigError};
use recorder_app::input_hud::{
    CLICK_LIFETIME, InputHudState, KEY_LIFETIME, KeyToken, MouseButton, format_key_token, render_input_hud,
};
use recorder_app::session::{
    Frame, Media, MediaSession, Outcome, Phase, RecordingSession, Request, StartRequest, Started,
    TranscriptOutcome, Transcriber,
};
use recorder_app::sources::{ScreenRect, Source, SourceKind};
use recorder_app::toolbar::{
    DOCK_SNAP_PX, DockEdge, Orientation, ToolbarItem, ToolbarSnapshot, ToolbarState, render_toolbar, toolbar_size,
};
use recorder_interaction::{ComposedFrame, FramePoint, RgbaLayer, Size};
use recorder_library::{AudioSource, Finalization, Library, RecordingPackage};

#[derive(Default)]
struct SpyMedia {
    overlays: Rc<RefCell<Vec<Option<Arc<RgbaLayer>>>>>,
}

struct SpyMediaSession {
    overlays: Rc<RefCell<Vec<Option<Arc<RgbaLayer>>>>>,
}

impl Media for SpyMedia {
    type Session = SpyMediaSession;

    fn start(
        &mut self,
        _request: StartRequest<'_>,
        create: &mut dyn FnMut(&[AudioSource]) -> Result<RecordingPackage, String>,
    ) -> Result<Started<Self::Session>, String> {
        let _ = create(&[])?;
        Ok(Started { session: SpyMediaSession { overlays: Rc::clone(&self.overlays) }, notices: Vec::new() })
    }

    fn encode_png(&self, _width: u32, _height: u32, _bgra: &[u8]) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }
}

impl MediaSession for SpyMediaSession {
    fn pause(&mut self) -> Result<(), String> { Ok(()) }
    fn resume(&mut self) -> Result<(), String> { Ok(()) }
    fn freeze(&mut self) -> Result<(), String> { Ok(()) }
    fn unfreeze(&mut self) {}
    fn set_overlay(&mut self, overlay: Option<Arc<RgbaLayer>>) {
        self.overlays.borrow_mut().push(overlay);
    }
    fn latest_frame(&mut self) -> Option<Frame> {
        Some(ComposedFrame {
            id: 1,
            media_time: Duration::from_secs(1),
            size: Size::new(4, 4).unwrap(),
            image: vec![0; 4 * 4 * 4],
        })
    }
    fn frame_size(&self) -> Size {
        Size::new(4, 4).unwrap()
    }
    fn stop(self) -> Result<Finalization, String> {
        Ok(Finalization {
            duration: Duration::from_secs(1),
            frames_written: 1,
            frames_dropped: 0,
            encoder: "fake".into(),
        })
    }
}

struct NoopTranscriber;
impl Transcriber for NoopTranscriber {
    fn transcribe(&self, _narration: &Path) -> TranscriptOutcome {
        TranscriptOutcome::Unavailable("none".into())
    }
}

#[test]
fn fast_toolbar_handle_drag_still_suppresses_click_at_origin_rect() {
    let area = ScreenRect { x: 0, y: 0, width: 1920, height: 1040 };
    let mut tb = ToolbarState::new(area);
    let origin = tb.rect(area);
    let click_x = origin.x + 8;
    let click_y = origin.y + 12;

    tb.begin_drag(click_x, click_y, area);
    let moved = tb.drag_to(click_x, click_y + 200, area);
    assert!(moved.y > origin.y + origin.height as i32, "toolbar moved completely past origin");

    // Even after moving away before INPUT_TIMER drains, the origin handle click is suppressed.
    assert!(tb.covers_click(moved, click_x, click_y));
    assert!(tb.covers_click(moved, moved.x + 8, moved.y + 8));
    assert!(!tb.covers_click(moved, 50, 500));

    let settled = tb.end_drag(click_x, click_y + 200, area);
    // Still suppressed until the post-drag drain clears it.
    assert!(tb.covers_click(settled, click_x, click_y));
    tb.clear_settled_drag_origin();
    assert!(!tb.covers_click(settled, click_x, click_y));
}

#[test]
fn render_input_hud_handles_tiny_and_boundary_sizes_and_out_of_bounds_clicks() {
    let t0 = Instant::now();
    let mut hud = InputHudState::default();
    hud.push_click(0, 0, MouseButton::Left, t0);
    hud.push_click(50_000, 50_000, MouseButton::Right, t0);
    hud.push_click(-200, -200, MouseButton::Middle, t0);
    hud.push_key(KeyToken::Special("".into()), t0);
    for ch in ['ñ', 'á', '€', '🚀'] {
        hud.push_key(KeyToken::Char(ch), t0);
    }
    hud.push_key(KeyToken::Chord("Ctrl+Alt+Shift+Win+F12".into()), t0);

    for (w, h) in [(1, 1), (2, 2), (10, 10), (63, 47), (63, 48), (64, 47), (64, 48), (80, 50), (120, 60)] {
        let size = Size::new(w, h).unwrap();
        let layer = render_input_hud(&hud, t0 + Duration::from_millis(50), size, |x, y| {
            (x >= 0 && y >= 0).then_some(FramePoint { x: x as u32, y: y as u32 })
        });
        assert_eq!(layer.size(), size);
        assert_eq!(layer.pixels().len(), w as usize * h as usize * 4);
    }
}

#[test]
fn huge_typing_burst_and_multibyte_chars_are_capped_without_panic() {
    let t0 = Instant::now();
    let mut hud = InputHudState::default();
    for i in 0..500u64 {
        let ch = if i % 3 == 0 { 'ñ' } else if i % 3 == 1 { '🔥' } else { 'a' };
        hud.push_key(KeyToken::Char(ch), t0 + Duration::from_millis(i * 10));
    }
    let now = t0 + Duration::from_millis(5000);
    let labels = hud.visible_key_labels(now);
    assert_eq!(labels.len(), 1);
    assert!(labels[0].0.starts_with('~'));
    assert_eq!(labels[0].0.chars().count(), 28);

    let later = now + Duration::from_millis(1_300);
    hud.push_key(KeyToken::Char('x'), later);
    assert_eq!(hud.visible_key_labels(later).len(), 2);

    for i in 0..50u64 {
        hud.push_key(KeyToken::Special(format!("K{i}")), later + Duration::from_millis(i));
    }
    let labels = hud.visible_key_labels(later + Duration::from_millis(50));
    assert_eq!(labels.len(), 6);
    assert_eq!(labels[0].0, "K44");
    assert_eq!(labels[5].0, "K49");

    for i in 0..100u64 {
        hud.push_click(i as i32, i as i32, MouseButton::Left, later + Duration::from_millis(i));
    }
    hud.prune(later + Duration::from_millis(100) + KEY_LIFETIME + CLICK_LIFETIME);
    assert!(hud.is_empty());
}

#[test]
fn format_key_token_rejects_all_standalone_modifiers_and_control_chars() {
    for vk in [0x10, 0x11, 0x12, 0x5B, 0x5C, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5] {
        assert_eq!(format_key_token(vk, None, true, true, true, true), None);
    }
    assert_eq!(format_key_token(0xFF, Some('\x00'), false, false, false, false), None);
    assert_eq!(format_key_token(0x20, Some(' '), false, false, true, false), Some(KeyToken::Special("Space".into())));
    assert_eq!(format_key_token(0x09, Some('\t'), false, false, true, false), Some(KeyToken::Chord("Shift+Tab".into())));
    assert_eq!(
        format_key_token(u32::from(b'K'), None, true, true, true, true),
        Some(KeyToken::Chord("Ctrl+Alt+Shift+Win+K".into()))
    );
}

#[test]
fn toolbar_handles_tiny_work_areas_and_all_render_states() {
    for area in [
        ScreenRect { x: 0, y: 0, width: 1, height: 1 },
        ScreenRect { x: 0, y: 0, width: 10, height: 10 },
        ScreenRect { x: -3840, y: -1080, width: 1920, height: 1080 },
    ] {
        let mut tb = ToolbarState::new(area);
        let r0 = tb.rect(area);
        assert_eq!(tb.drag_to(500, 500, area), r0);
        tb.begin_drag(area.x + 1, area.y + 1, area);
        let _ = tb.end_drag(area.x + area.width as i32, area.y + area.height as i32, area);
        assert!(!tb.is_dragging());
    }

    let area = ScreenRect { x: 0, y: 0, width: 1920, height: 1040 };
    let mut tb = ToolbarState::new(area);
    let r = tb.rect(area);
    tb.begin_drag(r.x, r.y, area);
    let snapped = tb.end_drag(500, DOCK_SNAP_PX, area);
    assert_eq!(tb.dock_edge(), Some(DockEdge::Top));
    tb.begin_drag(snapped.x, snapped.y, area);
    let floated = tb.end_drag(500, DOCK_SNAP_PX + 1, area);
    assert_eq!(tb.dock_edge(), None);
    assert_eq!(floated.y, DOCK_SNAP_PX + 1);

    for orientation in [Orientation::Horizontal, Orientation::Vertical] {
        for phase in [Phase::Idle, Phase::Recording, Phase::Paused] {
            for hovered in std::iter::once(None).chain(ToolbarItem::ALL.into_iter().map(Some)) {
                let layer = render_toolbar(
                    orientation,
                    ToolbarSnapshot { phase, frozen: true, trail: true, input_overlay: false, camera: false, audio_only: false, hovered },
                );
                assert_eq!(layer.size(), toolbar_size(orientation));
            }
        }
    }
}

#[test]
fn controller_input_overlay_interactions_with_freeze_trail_pause_and_stop() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let size = Size::new(4, 4).unwrap();
    let solid = |rgba: [u8; 4]| {
        RgbaLayer::from_pixels(size, rgba.into_iter().cycle().take(4 * 4 * 4).collect()).unwrap()
    };
    let overlays = Rc::new(RefCell::new(Vec::new()));
    let mut session = RecordingSession::new(
        library,
        SpyMedia { overlays: Rc::clone(&overlays) },
        Arc::new(NoopTranscriber),
    )
    .with_screen(size);
    session
        .select_source(Source {
            handle: 1,
            name: "Display 1".into(),
            kind: SourceKind::Monitor { primary: true },
            bounds: ScreenRect { x: 0, y: 0, width: 4, height: 4 },
        })
        .unwrap();

    assert!(matches!(session.handle(Request::ToggleInputOverlay), Ok(Outcome::InputOverlayOff)));
    session.handle(Request::ToggleRecording).unwrap();
    assert!(!session.state().input_overlay);

    session.handle(Request::ToggleInputOverlay).unwrap();
    session.handle(Request::ToggleTrail).unwrap();
    session.handle(Request::ToggleFreeze).unwrap();
    session.update_trail(Some(solid([10, 0, 0, 255])));
    session.update_input_hud(Some(solid([0, 200, 0, 128])));
    session.update_marks(Some(solid([0, 0, 10, 128])));

    session.handle(Request::ToggleInputOverlay).unwrap();
    let after_off = overlays.borrow().last().unwrap().as_ref().unwrap().pixel(0, 0).unwrap();
    assert_eq!(after_off[1], 0);
    assert!(after_off[0] > 0 && after_off[2] > 0);

    session.handle(Request::ToggleInputOverlay).unwrap();
    session.update_input_hud(Some(solid([0, 200, 0, 255])));
    session.handle(Request::TogglePause).unwrap();
    assert_eq!(overlays.borrow().last().unwrap().as_ref().unwrap().pixel(0, 0).unwrap()[1], 0);

    session.handle(Request::TogglePause).unwrap();
    session.update_input_hud(Some(solid([0, 200, 0, 255])));
    session.handle(Request::ToggleRecording).unwrap();
    session.handle(Request::ToggleRecording).unwrap();
    session.update_trail(Some(solid([10, 0, 0, 255])));
    assert_eq!(overlays.borrow().last().unwrap().as_ref().unwrap().pixel(0, 0).unwrap(), [10, 0, 0, 255]);
}

#[test]
fn config_detects_conflicts_with_ctrl_alt_k_and_allows_rebinding() {
    assert_eq!(
        Config::parse("[shortcuts]\nstart_stop = \"ctrl+alt+k\"\n").unwrap_err(),
        ConfigError::Conflict { chord: "Ctrl+Alt+K".into(), first: Action::StartStop, second: Action::InputOverlay }
    );
    assert_eq!(
        Config::parse("[shortcuts]\ninput_overlay = \"Ctrl+Alt+R\"\n").unwrap_err(),
        ConfigError::Conflict { chord: "Ctrl+Alt+R".into(), first: Action::StartStop, second: Action::InputOverlay }
    );
    assert_eq!(
        Config::parse("[shortcuts]\ninput_overlay = \"Ctrl+Shift+K\"\ninput_overlay = \"Ctrl+Shift+J\"\n").unwrap_err(),
        ConfigError::Repeated { line: 3, action: Action::InputOverlay }
    );
    let cfg = Config::parse("[shortcuts]\ncursor_trail = \"Ctrl+Alt+K\"\ninput_overlay = \"Ctrl+Shift+K\"\n").unwrap();
    assert_eq!(cfg.shortcut(Action::CursorTrail).to_string(), "Ctrl+Alt+K");
    assert_eq!(cfg.shortcut(Action::InputOverlay).to_string(), "Ctrl+Shift+K");
}
