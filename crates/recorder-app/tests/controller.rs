use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use recorder_app::control::Decision;
use recorder_app::session::{
    Frame, Media, MediaSession, Outcome, Phase, RecordingSession, Refusal, Request, StartPlan, StartRequest,
    Started, StartedPackage, TranscriptOutcome, Transcriber,
};
use recorder_app::sources::{AudioOnlyMode, ScreenRect, Source, SourceKind};
use recorder_interaction::{ComposedFrame, PixelRect, RegionCapture, RgbaLayer, Size};
use recorder_library::{AudioSource, Finalization, Library};

#[derive(Default, Clone)]
struct SpyState {
    calls: Rc<RefCell<Vec<String>>>,
    overlays: Rc<RefCell<Vec<Option<usize>>>>,
    last_overlay: Rc<RefCell<Option<Arc<RgbaLayer>>>>,
    fail_start: Rc<Cell<bool>>,
    no_frames: Rc<Cell<bool>>,
}

struct FakeMedia {
    spy: SpyState,
}

struct FakeMediaSession {
    spy: SpyState,
}

impl Media for FakeMedia {
    type Session = FakeMediaSession;

    fn start(
        &mut self,
        _request: StartRequest<'_>,
        create: &mut dyn FnMut(&[AudioSource]) -> Result<StartedPackage, String>,
    ) -> Result<Started<Self::Session>, String> {
        self.spy.calls.borrow_mut().push("start".into());
        if self.spy.fail_start.replace(false) {
            return Err("start failed".into());
        }
        let _ = create(&[])?;
        Ok(Started { session: FakeMediaSession { spy: self.spy.clone() }, notices: Vec::new() })
    }

    fn encode_png(&self, width: u32, height: u32, _bgra: &[u8]) -> Result<Vec<u8>, String> {
        self.spy.calls.borrow_mut().push(format!("encode:{width}x{height}"));
        Ok(b"\x89PNG\r\n\x1a\n".to_vec())
    }
}

impl MediaSession for FakeMediaSession {
    fn pause(&mut self) -> Result<(), String> {
        self.spy.calls.borrow_mut().push("pause".into());
        Ok(())
    }
    fn resume(&mut self) -> Result<(), String> {
        self.spy.calls.borrow_mut().push("resume".into());
        Ok(())
    }
    fn freeze(&mut self) -> Result<(), String> {
        self.spy.calls.borrow_mut().push("freeze".into());
        Ok(())
    }
    fn unfreeze(&mut self) {
        self.spy.calls.borrow_mut().push("unfreeze".into());
    }
    fn set_overlay(&mut self, overlay: Option<Arc<RgbaLayer>>) {
        self.spy.overlays.borrow_mut().push(overlay.as_ref().map(|layer| layer.pixels().len()));
        *self.spy.last_overlay.borrow_mut() = overlay;
    }
    fn latest_frame(&mut self) -> Option<Frame> {
        self.spy.calls.borrow_mut().push("frame".into());
        (!self.spy.no_frames.get()).then(|| ComposedFrame {
            id: 7,
            media_time: Duration::from_secs(15),
            size: size(),
            image: vec![0; 4 * 4 * 2],
        })
    }
    fn frame_size(&self) -> Size {
        size()
    }
    fn stop(self) -> Result<Finalization, String> {
        self.spy.calls.borrow_mut().push("stop".into());
        Ok(Finalization {
            duration: Duration::from_secs(20),
            frames_written: 10,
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

fn size() -> Size {
    Size::new(4, 2).unwrap()
}

fn monitor() -> Source {
    Source {
        handle: 1,
        name: "Display 1".into(),
        kind: SourceKind::Monitor { primary: true },
        bounds: ScreenRect { x: 0, y: 0, width: 4, height: 2 },
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    library: Library,
    spy: SpyState,
    session: RecordingSession<FakeMedia>,
}

fn harness() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let spy = SpyState::default();
    let mut session =
        RecordingSession::new(library.clone(), FakeMedia { spy: spy.clone() }, Arc::new(NoopTranscriber))
            .with_screen(size());
    session.select_source(monitor()).unwrap();
    Rig { _dir: dir, library, spy, session }
}

#[test]
fn recording_toggles_between_idle_recording_and_paused() {
    let mut h = harness();
    assert_eq!(h.session.state().phase, Phase::Idle);
    assert!(matches!(h.session.handle(Request::TogglePause), Err(Refusal::NotRecording)));

    assert!(matches!(h.session.handle(Request::ToggleRecording), Ok(Outcome::Started)));
    assert!(matches!(h.session.handle(Request::TogglePause), Ok(Outcome::Paused)));
    assert_eq!(h.session.state().phase, Phase::Paused);
    assert!(matches!(h.session.handle(Request::TogglePause), Ok(Outcome::Resumed)));
    assert!(matches!(h.session.handle(Request::TogglePause), Ok(Outcome::Paused)));
    // Stop works while paused.
    assert!(matches!(h.session.handle(Request::ToggleRecording), Ok(Outcome::Stopped)));
    assert_eq!(h.session.state().phase, Phase::Idle);
    assert_eq!(*h.spy.calls.borrow(), ["start", "pause", "resume", "pause", "stop"]);
}

#[test]
fn media_start_failure_leaves_the_state_unchanged() {
    let mut h = harness();
    h.spy.fail_start.set(true);
    let refusal = h.session.handle(Request::ToggleRecording).unwrap_err();
    assert_eq!(refusal.to_string(), "recorder error: cannot start recording: start failed");
    assert_eq!(h.session.state().phase, Phase::Idle);
}

#[test]
fn remote_start_refuses_second_start_when_already_recording() {
    let mut h = harness();
    let mut warnings = Vec::new();
    assert_eq!(h.session.start_remote(StartPlan::default(), "first", &mut |w| warnings.push(w)), Decision::Approved);
    assert!(warnings.is_empty());
    assert_eq!(*h.spy.calls.borrow(), ["start"]);

    let second = h.session.start_remote(StartPlan::default(), "second", &mut |w| warnings.push(w));
    assert_eq!(second, Decision::Failed("already recording".into()));
    assert_eq!(warnings.len(), 1);
    assert_eq!(*h.spy.calls.borrow(), ["start"]);
}

#[test]
fn freeze_needs_a_recording_and_unfreezing_discards_marks() {
    let mut h = harness();
    assert!(matches!(h.session.handle(Request::ToggleFreeze), Err(Refusal::NotRecording)));
    h.session.handle(Request::ToggleRecording).unwrap();

    match h.session.handle(Request::ToggleFreeze) {
        Ok(Outcome::Frozen(frame)) => assert_eq!(frame.id, 7),
        other => panic!("unexpected {other:?}"),
    }
    assert!(h.session.state().frozen);
    h.session.update_marks(Some(RgbaLayer::new(size())));
    assert!(matches!(h.session.handle(Request::ToggleFreeze), Ok(Outcome::Unfrozen)));
    assert!(!h.session.state().frozen);
    assert_eq!(*h.spy.calls.borrow(), ["start", "frame", "freeze", "unfreeze"]);
    assert_eq!(*h.spy.overlays.borrow(), [Some(32), None]);
}

#[test]
fn stopping_while_frozen_unfreezes_first() {
    let mut h = harness();
    h.session.handle(Request::ToggleRecording).unwrap();
    h.session.handle(Request::ToggleFreeze).unwrap();
    assert!(matches!(h.session.handle(Request::ToggleRecording), Ok(Outcome::Stopped)));
    assert!(!h.session.state().frozen);
    assert_eq!(*h.spy.calls.borrow(), ["start", "frame", "freeze", "unfreeze", "stop"]);
}

#[test]
fn screenshot_uses_the_frame_at_invocation() {
    let mut h = harness();
    assert!(matches!(h.session.handle(Request::Screenshot), Err(Refusal::NotRecording)));
    h.session.handle(Request::ToggleRecording).unwrap();
    let Ok(Outcome::PickRegion(frame)) = h.session.handle(Request::Screenshot) else { panic!("no picker") };
    let capture = RegionCapture { frame, region: PixelRect { x: 0, y: 0, width: 2, height: 2 } };
    h.session.save_screenshot(capture).unwrap();
    h.session.handle(Request::ToggleRecording).unwrap();
    let id = h.library.latest().unwrap().unwrap().id;
    let details = h.library.get(id).unwrap();
    assert_eq!(details.screenshots.len(), 1);
    assert_eq!(details.screenshots[0].media_time_ms, 15_000);
    assert_eq!(*h.spy.calls.borrow(), ["start", "frame", "encode:2x2", "stop"]);
}

#[test]
fn screenshot_is_disabled_while_paused() {
    let mut h = harness();
    h.session.handle(Request::ToggleRecording).unwrap();
    h.session.handle(Request::TogglePause).unwrap();
    let refusal = h.session.handle(Request::Screenshot).unwrap_err();
    assert!(matches!(refusal, Refusal::Paused));
    assert_eq!(refusal.to_string(), "recording is paused");
    assert_eq!(*h.spy.calls.borrow(), ["start", "pause"], "no frame is taken");
    h.session.handle(Request::TogglePause).unwrap();
    assert!(matches!(h.session.handle(Request::Screenshot), Ok(Outcome::PickRegion(_))));
}

#[test]
fn trail_toggles_any_time_and_overlays_reach_the_session_only_while_recording() {
    let mut h = harness();
    assert!(matches!(h.session.handle(Request::ToggleTrail), Ok(Outcome::TrailOn)));
    h.session.update_trail(Some(RgbaLayer::new(size())));
    assert!(h.spy.overlays.borrow().is_empty());

    h.session.handle(Request::ToggleRecording).unwrap();
    h.session.update_trail(Some(RgbaLayer::new(size())));
    assert!(matches!(h.session.handle(Request::ToggleTrail), Ok(Outcome::TrailOff)));
    assert!(!h.session.state().trail);
    assert_eq!(*h.spy.overlays.borrow(), [Some(32), None]);
}

#[test]
fn clearing_an_absent_layer_sends_nothing_once_the_video_already_matches() {
    let mut h = harness();
    h.session.handle(Request::ToggleRecording).unwrap();
    h.session.update_input_hud(None);
    h.session.update_input_hud(None);
    h.session.update_camera(None);
    h.session.update_trail(None);
    h.session.update_marks(None);
    assert!(h.spy.overlays.borrow().is_empty(), "a fresh recording has no overlay to clear");

    h.session.update_trail(Some(RgbaLayer::new(size())));
    h.session.update_input_hud(None);
    assert_eq!(*h.spy.overlays.borrow(), [Some(32)]);
    h.session.update_trail(None);
    h.session.update_trail(None);
    h.session.update_input_hud(None);
    assert_eq!(*h.spy.overlays.borrow(), [Some(32), None]);
    // Pausing clears the HUD layer; with none shown there is nothing to send.
    h.session.handle(Request::TogglePause).unwrap();
    assert_eq!(*h.spy.overlays.borrow(), [Some(32), None]);
}

#[test]
fn a_layer_kept_while_idle_still_reaches_the_video_on_the_next_update() {
    let mut h = harness();
    h.session.handle(Request::ToggleTrail).unwrap();
    h.session.update_trail(Some(RgbaLayer::new(size())));
    h.session.handle(Request::ToggleRecording).unwrap();
    h.session.update_input_hud(None);
    assert_eq!(*h.spy.overlays.borrow(), [Some(32)]);
}

#[test]
fn stacked_layers_reach_the_session_composited_bottom_to_top() {
    use recorder_app::pixels::blend_over;
    let solid = |rgba: [u8; 4]| RgbaLayer::from_pixels(size(), rgba.repeat(8)).unwrap();
    let (camera, trail, hud, marks) =
        (solid([10, 20, 30, 255]), solid([200, 0, 0, 100]), solid([0, 90, 0, 0]), solid([0, 0, 250, 30]));
    let mut h = harness();
    h.session.handle(Request::ToggleRecording).unwrap();
    h.session.update_camera(Some(camera.clone()));
    assert_eq!(h.spy.last_overlay.borrow().as_deref(), Some(&camera), "a single layer goes through unchanged");
    h.session.update_trail(Some(trail.clone()));
    h.session.update_input_hud(Some(hud.clone()));
    h.session.update_marks(Some(marks.clone()));
    let expected = blend_over(&blend_over(&blend_over(&camera, &trail), &hud), &marks);
    assert_eq!(h.spy.last_overlay.borrow().as_deref(), Some(&expected));
}

#[test]
fn replacing_the_camera_layer_hands_back_the_previous_one_for_reuse() {
    let mut h = harness();
    let first = RgbaLayer::from_pixels(size(), [1, 2, 3, 255].repeat(8)).unwrap();
    assert_eq!(h.session.update_camera(Some(first.clone())), None);
    assert_eq!(h.session.update_camera(Some(RgbaLayer::new(size()))), Some(first));
    assert_eq!(h.session.update_camera(None), Some(RgbaLayer::new(size())));
}

#[test]
fn single_active_layer_shares_exact_pixel_buffer_without_cloning() {
    let mut h = harness();
    h.session.handle(Request::ToggleRecording).unwrap();

    let cam = RgbaLayer::from_pixels(size(), [10, 20, 30, 255].repeat(8)).unwrap();
    let cam_ptr = cam.pixels().as_ptr();
    assert_eq!(h.session.update_camera(Some(cam)), None);
    let sent_ptr = h.spy.last_overlay.borrow().as_ref().expect("overlay pushed").pixels().as_ptr();
    assert_eq!(sent_ptr, cam_ptr, "single active camera layer must be shared without copying pixels");

    // Adding a second same-size layer composites into a new buffer.
    let trail = RgbaLayer::from_pixels(size(), [200, 0, 0, 128].repeat(8)).unwrap();
    let trail_ptr = trail.pixels().as_ptr();
    h.session.update_trail(Some(trail));
    let blended_ptr = h.spy.last_overlay.borrow().as_ref().expect("blended overlay").pixels().as_ptr();
    assert_ne!(blended_ptr, cam_ptr);
    assert_ne!(blended_ptr, trail_ptr);

    // Clearing the trail returns to single-layer zero-copy sharing of the original camera buffer.
    h.session.update_trail(None);
    let restored_ptr = h.spy.last_overlay.borrow().as_ref().expect("restored camera").pixels().as_ptr();
    assert_eq!(restored_ptr, cam_ptr, "returning to one layer must share its original pixel buffer");

    // Replacing the camera layer swaps the media session first, so the previous unshared buffer can still be recycled.
    let next_cam = RgbaLayer::from_pixels(size(), [40, 50, 60, 255].repeat(8)).unwrap();
    let next_ptr = next_cam.pixels().as_ptr();
    let recycled = h.session.update_camera(Some(next_cam)).expect("unshared previous camera layer is recycled");
    assert_eq!(recycled.pixels().as_ptr(), cam_ptr);
    assert_eq!(h.spy.last_overlay.borrow().as_ref().expect("new camera").pixels().as_ptr(), next_ptr);

    // If an encoder snapshot still holds a strong ref to the old layer, update_camera
    // declines recycling instead of aliasing live memory.
    let in_flight = Arc::clone(h.spy.last_overlay.borrow().as_ref().expect("active camera"));
    let third_cam = RgbaLayer::from_pixels(size(), [70, 80, 90, 255].repeat(8)).unwrap();
    assert_eq!(h.session.update_camera(Some(third_cam)), None, "shared layer must not be recycled while held");
    drop(in_flight);
}

#[test]
fn tooltip_shows_the_recording_indicator() {
    let mut h = harness();
    assert_eq!(h.session.tooltip(), "Video Prompting: idle");
    h.session.handle(Request::ToggleRecording).unwrap();
    assert_eq!(h.session.tooltip(), "Video Prompting: ● REC");
    h.session.handle(Request::ToggleFreeze).unwrap();
    h.session.handle(Request::ToggleTrail).unwrap();
    assert_eq!(h.session.tooltip(), "Video Prompting: ● REC, canvas frozen, cursor trail");
    h.session.handle(Request::TogglePause).unwrap();
    assert_eq!(h.session.tooltip(), "Video Prompting: ❚❚ paused, canvas frozen, cursor trail");
}

#[test]
fn without_media_frames_a_blank_frame_of_the_screen_is_used() {
    let mut h = harness();
    h.spy.no_frames.set(true);
    h.session.handle(Request::ToggleRecording).unwrap();
    let Ok(Outcome::PickRegion(frame)) = h.session.handle(Request::Screenshot) else { panic!("no picker") };
    assert_eq!(frame.size, size());
    assert!(frame.image.is_empty());
}

#[test]
fn input_overlay_defaults_on_and_clears_immediately_when_toggled_off() {
    let mut h = harness();
    assert!(h.session.state().input_overlay);

    h.session.handle(Request::ToggleRecording).unwrap();
    h.session.update_input_hud(Some(RgbaLayer::new(size())));
    assert!(matches!(h.session.handle(Request::ToggleInputOverlay), Ok(Outcome::InputOverlayOff)));
    assert!(!h.session.state().input_overlay);
    assert_eq!(*h.spy.overlays.borrow(), [Some(32), None]);

    assert!(matches!(h.session.handle(Request::ToggleInputOverlay), Ok(Outcome::InputOverlayOn)));
    assert!(h.session.state().input_overlay);
}

#[test]
fn camera_starts_off_updates_video_overlay_and_clears_on_off_or_stop() {
    let mut h = harness();
    assert!(!h.session.state().camera);

    h.session.handle(Request::ToggleRecording).unwrap();
    assert!(matches!(h.session.handle(Request::ToggleCamera), Ok(Outcome::CameraOn)));
    assert!(h.session.state().camera);

    h.session.update_camera(Some(RgbaLayer::new(size())));
    assert_eq!(*h.spy.overlays.borrow(), [Some(32)]);

    assert!(matches!(h.session.handle(Request::ToggleCamera), Ok(Outcome::CameraOff)));
    assert!(!h.session.state().camera);
    assert_eq!(*h.spy.overlays.borrow(), [Some(32), None]);

    // Turning camera on again and stopping recording clears the overlay cleanly.
    h.session.handle(Request::ToggleCamera).unwrap();
    h.session.update_camera(Some(RgbaLayer::new(size())));
    h.session.handle(Request::ToggleRecording).unwrap();
    assert_eq!(h.session.state().phase, Phase::Idle);
}

#[test]
fn audio_only_mode_refuses_visual_actions_and_updates_tooltip() {
    let mut h = harness();
    h.session.select_source(Source::audio_only(AudioOnlyMode::Microphone)).unwrap();
    h.session.handle(Request::ToggleTrail).unwrap();
    assert!(h.session.state().trail);
    h.session.handle(Request::ToggleRecording).unwrap();
    assert!(h.session.state().audio_only);
    assert_eq!(h.session.tooltip(), "Video Prompting: ● REC (audio)");
    assert!(matches!(h.session.handle(Request::Screenshot), Err(Refusal::AudioOnly)));
    assert!(matches!(h.session.handle(Request::ToggleFreeze), Err(Refusal::AudioOnly)));
    assert!(matches!(h.session.handle(Request::ToggleTrail), Err(Refusal::AudioOnly)));
    assert!(matches!(h.session.handle(Request::ToggleInputOverlay), Err(Refusal::AudioOnly)));
    assert!(matches!(h.session.handle(Request::ToggleCamera), Err(Refusal::AudioOnly)));
    assert!(!h.session.state().camera);
    assert!(h.session.state().input_overlay);
    h.session.handle(Request::TogglePause).unwrap();
    assert_eq!(h.session.tooltip(), "Video Prompting: ❚❚ paused (audio)");
    assert!(matches!(h.session.handle(Request::ToggleTrail), Err(Refusal::AudioOnly)));
    assert!(matches!(h.session.handle(Request::ToggleInputOverlay), Err(Refusal::AudioOnly)));
    assert!(matches!(h.session.handle(Request::ToggleCamera), Err(Refusal::AudioOnly)));
    assert!(!h.session.tooltip().contains("cursor trail"));
    h.session.handle(Request::ToggleRecording).unwrap();
    assert!(!h.session.state().audio_only);
    assert!(h.session.tooltip().contains("cursor trail"));
    h.session.handle(Request::ToggleTrail).unwrap();
    h.session.handle(Request::ToggleInputOverlay).unwrap();
    assert!(matches!(h.session.handle(Request::ToggleCamera), Ok(Outcome::CameraOn)));
    assert!(h.session.state().camera);
    assert!(matches!(h.session.handle(Request::ToggleCamera), Ok(Outcome::CameraOff)));
    assert!(!h.session.state().camera);
}
