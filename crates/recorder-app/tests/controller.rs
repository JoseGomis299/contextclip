use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use recorder_app::backend::{BackendError, Frame, LoggingBackend, RecorderBackend};
use recorder_app::controller::{Controller, Outcome, Phase, Refusal, Request};
use recorder_interaction::{ComposedFrame, PixelRect, RegionCapture, RgbaLayer, Size};

/// Records every backend call; can be told to fail the next one.
#[derive(Default)]
struct Fake {
    calls: Vec<String>,
    fail: bool,
    overlays: Vec<Option<usize>>,
    last_overlay: Option<Arc<RgbaLayer>>,
}

impl Fake {
    fn call(&mut self, name: &str) -> Result<(), BackendError> {
        self.calls.push(name.into());
        if std::mem::take(&mut self.fail) { Err(BackendError(format!("{name} failed"))) } else { Ok(()) }
    }
}

impl RecorderBackend for Fake {
    fn start(&mut self) -> Result<(), BackendError> {
        self.call("start")
    }
    fn stop(&mut self) -> Result<(), BackendError> {
        self.call("stop")
    }
    fn pause(&mut self) -> Result<(), BackendError> {
        self.call("pause")
    }
    fn resume(&mut self) -> Result<(), BackendError> {
        self.call("resume")
    }
    fn screenshot(&mut self, capture: RegionCapture<Vec<u8>>) -> Result<(), BackendError> {
        self.call(&format!("screenshot@{}ms", capture.frame.media_time.as_millis()))
    }
    fn freeze(&mut self) -> Result<(), BackendError> {
        self.call("freeze")
    }
    fn unfreeze(&mut self) -> Result<(), BackendError> {
        self.call("unfreeze")
    }
    fn set_overlay(&mut self, overlay: Option<Arc<RgbaLayer>>) {
        self.overlays.push(overlay.as_ref().map(|layer| layer.pixels().len()));
        self.last_overlay = overlay;
    }
    fn latest_composed_frame(&mut self) -> Option<Frame> {
        self.calls.push("frame".into());
        Some(ComposedFrame { id: 7, media_time: Duration::from_secs(15), size: size(), image: vec![0; 4 * 4 * 2] })
    }
}

fn size() -> Size {
    Size::new(4, 2).unwrap()
}

fn controller() -> Controller<Fake> {
    Controller::new(Fake::default(), size())
}

#[test]
fn recording_toggles_between_idle_recording_and_paused() {
    let mut app = controller();
    assert_eq!(app.state().phase, Phase::Idle);
    assert!(matches!(app.handle(Request::TogglePause), Err(Refusal::NotRecording)));

    assert!(matches!(app.handle(Request::ToggleRecording), Ok(Outcome::Started)));
    assert!(matches!(app.handle(Request::TogglePause), Ok(Outcome::Paused)));
    assert_eq!(app.state().phase, Phase::Paused);
    assert!(matches!(app.handle(Request::TogglePause), Ok(Outcome::Resumed)));
    assert!(matches!(app.handle(Request::TogglePause), Ok(Outcome::Paused)));
    // Stop works while paused.
    assert!(matches!(app.handle(Request::ToggleRecording), Ok(Outcome::Stopped)));
    assert_eq!(app.state().phase, Phase::Idle);
    assert_eq!(app.backend().calls, ["start", "pause", "resume", "pause", "stop"]);
}

#[test]
fn backend_failure_leaves_the_state_unchanged() {
    let mut app = controller();
    app.backend_mut().fail = true;
    let refusal = app.handle(Request::ToggleRecording).unwrap_err();
    assert_eq!(refusal.to_string(), "recorder error: start failed");
    assert_eq!(app.state().phase, Phase::Idle);
}

#[test]
fn remote_start_needs_local_confirmation_before_any_capture() {
    let mut app = controller();
    let mut asked = None;
    let result = app.start_remote("Record the browser for the bug report", |text| {
        asked = Some(text.to_owned());
        false
    });
    assert!(matches!(result, Err(Refusal::Declined)));
    assert_eq!(asked.as_deref(), Some("Record the browser for the bug report"));
    assert!(app.backend().calls.is_empty());
    assert_eq!(app.state().phase, Phase::Idle);

    assert!(matches!(app.start_remote("again", |_| true), Ok(Outcome::Started)));
    assert_eq!(app.backend().calls, ["start"]);
    // Already recording: nothing to confirm, nothing started twice.
    assert!(matches!(app.start_remote("third", |_| panic!("must not ask")), Err(Refusal::AlreadyRecording)));
}

#[test]
fn freeze_needs_a_recording_and_unfreezing_discards_marks() {
    let mut app = controller();
    assert!(matches!(app.handle(Request::ToggleFreeze), Err(Refusal::NotRecording)));
    app.handle(Request::ToggleRecording).unwrap();

    match app.handle(Request::ToggleFreeze) {
        Ok(Outcome::Frozen(frame)) => assert_eq!(frame.id, 7),
        other => panic!("unexpected {other:?}"),
    }
    assert!(app.state().frozen);
    app.update_marks(Some(RgbaLayer::new(size())));
    assert!(matches!(app.handle(Request::ToggleFreeze), Ok(Outcome::Unfrozen)));
    assert!(!app.state().frozen);
    assert_eq!(app.backend().calls, ["start", "frame", "freeze", "unfreeze"]);
    assert_eq!(app.backend().overlays, [Some(32), None]);
}

#[test]
fn stopping_while_frozen_unfreezes_first() {
    let mut app = controller();
    app.handle(Request::ToggleRecording).unwrap();
    app.handle(Request::ToggleFreeze).unwrap();
    assert!(matches!(app.handle(Request::ToggleRecording), Ok(Outcome::Stopped)));
    assert!(!app.state().frozen);
    assert_eq!(app.backend().calls, ["start", "frame", "freeze", "unfreeze", "stop"]);
}

#[test]
fn screenshot_uses_the_frame_at_invocation() {
    let mut app = controller();
    assert!(matches!(app.handle(Request::Screenshot), Err(Refusal::NotRecording)));
    app.handle(Request::ToggleRecording).unwrap();
    let Ok(Outcome::PickRegion(frame)) = app.handle(Request::Screenshot) else { panic!("no picker") };
    let capture = RegionCapture { frame, region: PixelRect { x: 0, y: 0, width: 2, height: 2 } };
    app.save_screenshot(capture).unwrap();
    assert_eq!(app.backend().calls, ["start", "frame", "screenshot@15000ms"]);
}

#[test]
fn screenshot_is_disabled_while_paused() {
    let mut app = controller();
    app.handle(Request::ToggleRecording).unwrap();
    app.handle(Request::TogglePause).unwrap();
    let refusal = app.handle(Request::Screenshot).unwrap_err();
    assert!(matches!(refusal, Refusal::Paused));
    assert_eq!(refusal.to_string(), "recording is paused");
    assert_eq!(app.backend().calls, ["start", "pause"], "no frame is taken");
    app.handle(Request::TogglePause).unwrap();
    assert!(matches!(app.handle(Request::Screenshot), Ok(Outcome::PickRegion(_))));
}

#[test]
fn trail_toggles_any_time_and_overlays_reach_the_backend_only_while_recording() {
    let mut app = controller();
    assert!(matches!(app.handle(Request::ToggleTrail), Ok(Outcome::TrailOn)));
    app.update_trail(Some(RgbaLayer::new(size())));
    assert!(app.backend().overlays.is_empty());

    app.handle(Request::ToggleRecording).unwrap();
    app.update_trail(Some(RgbaLayer::new(size())));
    assert!(matches!(app.handle(Request::ToggleTrail), Ok(Outcome::TrailOff)));
    assert!(!app.state().trail);
    assert_eq!(app.backend().overlays, [Some(32), None]);
}

#[test]
fn clearing_an_absent_layer_sends_nothing_once_the_video_already_matches() {
    let mut app = controller();
    app.handle(Request::ToggleRecording).unwrap();
    app.update_input_hud(None);
    app.update_input_hud(None);
    app.update_camera(None);
    app.update_trail(None);
    app.update_marks(None);
    assert!(app.backend().overlays.is_empty(), "a fresh recording has no overlay to clear");

    app.update_trail(Some(RgbaLayer::new(size())));
    app.update_input_hud(None);
    assert_eq!(app.backend().overlays, [Some(32)]);
    app.update_trail(None);
    app.update_trail(None);
    app.update_input_hud(None);
    assert_eq!(app.backend().overlays, [Some(32), None]);
    // Pausing clears the HUD layer; with none shown there is nothing to send.
    app.handle(Request::TogglePause).unwrap();
    assert_eq!(app.backend().overlays, [Some(32), None]);
}

#[test]
fn a_layer_kept_while_idle_still_reaches_the_video_on_the_next_update() {
    let mut app = controller();
    app.handle(Request::ToggleTrail).unwrap();
    app.update_trail(Some(RgbaLayer::new(size())));
    app.handle(Request::ToggleRecording).unwrap();
    app.update_input_hud(None);
    assert_eq!(app.backend().overlays, [Some(32)]);
}

#[test]
fn stacked_layers_reach_the_backend_composited_bottom_to_top() {
    use recorder_app::pixels::blend_over;
    let solid = |rgba: [u8; 4]| RgbaLayer::from_pixels(size(), rgba.repeat(8)).unwrap();
    let (camera, trail, hud, marks) = (solid([10, 20, 30, 255]), solid([200, 0, 0, 100]), solid([0, 90, 0, 0]), solid([0, 0, 250, 30]));
    let mut app = controller();
    app.handle(Request::ToggleRecording).unwrap();
    app.update_camera(Some(camera.clone()));
    assert_eq!(app.backend().last_overlay.as_deref(), Some(&camera), "a single layer goes through unchanged");
    app.update_trail(Some(trail.clone()));
    app.update_input_hud(Some(hud.clone()));
    app.update_marks(Some(marks.clone()));
    let expected = blend_over(&blend_over(&blend_over(&camera, &trail), &hud), &marks);
    assert_eq!(app.backend().last_overlay.as_deref(), Some(&expected));
}

#[test]
fn replacing_the_camera_layer_hands_back_the_previous_one_for_reuse() {
    let mut app = controller();
    let first = RgbaLayer::from_pixels(size(), [1, 2, 3, 255].repeat(8)).unwrap();
    assert_eq!(app.update_camera(Some(first.clone())), None);
    assert_eq!(app.update_camera(Some(RgbaLayer::new(size()))), Some(first));
    assert_eq!(app.update_camera(None), Some(RgbaLayer::new(size())));
}

#[test]
fn single_active_layer_shares_exact_pixel_buffer_without_cloning() {
    let mut app = controller();
    app.handle(Request::ToggleRecording).unwrap();

    let cam = RgbaLayer::from_pixels(size(), [10, 20, 30, 255].repeat(8)).unwrap();
    let cam_ptr = cam.pixels().as_ptr();
    assert_eq!(app.update_camera(Some(cam)), None);
    let sent_ptr = app.backend().last_overlay.as_ref().expect("overlay pushed").pixels().as_ptr();
    assert_eq!(sent_ptr, cam_ptr, "single active camera layer must be shared without copying pixels");

    // Adding a second same-size layer composites into a new buffer.
    let trail = RgbaLayer::from_pixels(size(), [200, 0, 0, 128].repeat(8)).unwrap();
    let trail_ptr = trail.pixels().as_ptr();
    app.update_trail(Some(trail));
    let blended_ptr = app.backend().last_overlay.as_ref().expect("blended overlay").pixels().as_ptr();
    assert_ne!(blended_ptr, cam_ptr);
    assert_ne!(blended_ptr, trail_ptr);

    // Clearing the trail returns to single-layer zero-copy sharing of the original camera buffer.
    app.update_trail(None);
    let restored_ptr = app.backend().last_overlay.as_ref().expect("restored camera").pixels().as_ptr();
    assert_eq!(restored_ptr, cam_ptr, "returning to one layer must share its original pixel buffer");

    // Replacing the camera layer swaps the backend first, so the previous unshared buffer can still be recycled.
    let next_cam = RgbaLayer::from_pixels(size(), [40, 50, 60, 255].repeat(8)).unwrap();
    let next_ptr = next_cam.pixels().as_ptr();
    let recycled = app.update_camera(Some(next_cam)).expect("unshared previous camera layer is recycled");
    assert_eq!(recycled.pixels().as_ptr(), cam_ptr);
    assert_eq!(app.backend().last_overlay.as_ref().expect("new camera").pixels().as_ptr(), next_ptr);

    // If an encoder snapshot still holds a strong ref to the old layer, update_camera
    // declines recycling instead of aliasing live memory.
    let in_flight = Arc::clone(app.backend().last_overlay.as_ref().expect("active camera"));
    let third_cam = RgbaLayer::from_pixels(size(), [70, 80, 90, 255].repeat(8)).unwrap();
    assert_eq!(app.update_camera(Some(third_cam)), None, "shared layer must not be recycled while held");
    drop(in_flight);
}

#[test]
fn tooltip_shows_the_recording_indicator() {
    let mut app = controller();
    assert_eq!(app.tooltip(), "Video Prompting: idle");
    app.handle(Request::ToggleRecording).unwrap();
    assert_eq!(app.tooltip(), "Video Prompting: ● REC");
    app.handle(Request::ToggleFreeze).unwrap();
    app.handle(Request::ToggleTrail).unwrap();
    assert_eq!(app.tooltip(), "Video Prompting: ● REC, canvas frozen, cursor trail");
    app.handle(Request::TogglePause).unwrap();
    assert_eq!(app.tooltip(), "Video Prompting: ❚❚ paused, canvas frozen, cursor trail");
}

#[test]
fn logging_backend_reports_each_call_and_has_no_frames() {
    let lines = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&lines);
    let mut backend = LoggingBackend::new(move |line| sink.borrow_mut().push(line));
    backend.start().unwrap();
    backend.set_overlay(None);
    assert!(backend.latest_composed_frame().is_none());
    assert_eq!(*lines.borrow(), ["backend: start", "backend: set_overlay(none)", "backend: latest_composed_frame -> none"]);
}

#[test]
fn without_backend_frames_a_blank_frame_of_the_screen_is_used() {
    let mut app = Controller::new(LoggingBackend::new(|_| {}), size());
    app.handle(Request::ToggleRecording).unwrap();
    let Ok(Outcome::PickRegion(frame)) = app.handle(Request::Screenshot) else { panic!("no picker") };
    assert_eq!(frame.size, size());
    assert!(frame.image.is_empty());
}

#[test]
fn input_overlay_defaults_on_and_clears_immediately_when_toggled_off() {
    let mut app = controller();
    assert!(app.state().input_overlay);

    app.handle(Request::ToggleRecording).unwrap();
    app.update_input_hud(Some(RgbaLayer::new(size())));
    assert!(matches!(app.handle(Request::ToggleInputOverlay), Ok(Outcome::InputOverlayOff)));
    assert!(!app.state().input_overlay);
    assert_eq!(app.backend().overlays, [Some(32), None]);

    assert!(matches!(app.handle(Request::ToggleInputOverlay), Ok(Outcome::InputOverlayOn)));
    assert!(app.state().input_overlay);
}

#[test]
fn camera_starts_off_updates_video_overlay_and_clears_on_off_or_stop() {
    let mut app = Controller::new(Fake::default(), size());
    assert!(!app.state().camera);

    app.handle(Request::ToggleRecording).unwrap();
    assert!(matches!(app.handle(Request::ToggleCamera), Ok(Outcome::CameraOn)));
    assert!(app.state().camera);

    app.update_camera(Some(RgbaLayer::new(size())));
    assert_eq!(app.backend().overlays, [Some(32)]);

    assert!(matches!(app.handle(Request::ToggleCamera), Ok(Outcome::CameraOff)));
    assert!(!app.state().camera);
    assert_eq!(app.backend().overlays, [Some(32), None]);

    // Turning camera on again and stopping recording clears the overlay cleanly.
    app.handle(Request::ToggleCamera).unwrap();
    app.update_camera(Some(RgbaLayer::new(size())));
    app.handle(Request::ToggleRecording).unwrap();
    assert_eq!(app.state().phase, Phase::Idle);
}

#[test]
fn audio_only_mode_refuses_visual_actions_and_updates_tooltip() {
    use recorder_app::sources::{AudioOnlyMode, Source};

    struct AudioOnlyFake(Source);
    impl RecorderBackend for AudioOnlyFake {
        fn start(&mut self) -> Result<(), BackendError> { Ok(()) }
        fn stop(&mut self) -> Result<(), BackendError> { Ok(()) }
        fn pause(&mut self) -> Result<(), BackendError> { Ok(()) }
        fn resume(&mut self) -> Result<(), BackendError> { Ok(()) }
        fn screenshot(&mut self, _: RegionCapture<Vec<u8>>) -> Result<(), BackendError> { Ok(()) }
        fn freeze(&mut self) -> Result<(), BackendError> { Ok(()) }
        fn unfreeze(&mut self) -> Result<(), BackendError> { Ok(()) }
        fn set_overlay(&mut self, _: Option<Arc<RgbaLayer>>) {}
        fn latest_composed_frame(&mut self) -> Option<Frame> { None }
        fn selected_source(&self) -> Option<&Source> { Some(&self.0) }
    }

    let mut app = Controller::new(AudioOnlyFake(Source::audio_only(AudioOnlyMode::Microphone)), size());
    app.handle(Request::ToggleTrail).unwrap();
    assert!(app.state().trail);
    app.handle(Request::ToggleRecording).unwrap();
    assert!(app.state().audio_only);
    assert_eq!(app.tooltip(), "Video Prompting: ● REC (audio)");
    assert!(matches!(app.handle(Request::Screenshot), Err(Refusal::AudioOnly)));
    assert!(matches!(app.handle(Request::ToggleFreeze), Err(Refusal::AudioOnly)));
    assert!(matches!(app.handle(Request::ToggleTrail), Err(Refusal::AudioOnly)));
    assert!(matches!(app.handle(Request::ToggleInputOverlay), Err(Refusal::AudioOnly)));
    assert!(matches!(app.handle(Request::ToggleCamera), Err(Refusal::AudioOnly)));
    assert!(!app.state().camera);
    assert!(app.state().input_overlay);
    app.handle(Request::TogglePause).unwrap();
    assert_eq!(app.tooltip(), "Video Prompting: ❚❚ paused (audio)");
    assert!(matches!(app.handle(Request::ToggleTrail), Err(Refusal::AudioOnly)));
    assert!(matches!(app.handle(Request::ToggleInputOverlay), Err(Refusal::AudioOnly)));
    assert!(matches!(app.handle(Request::ToggleCamera), Err(Refusal::AudioOnly)));
    assert!(!app.tooltip().contains("cursor trail"));
    app.handle(Request::ToggleRecording).unwrap();
    assert!(!app.state().audio_only);
    assert!(app.tooltip().contains("cursor trail"));
    app.handle(Request::ToggleTrail).unwrap();
    app.handle(Request::ToggleInputOverlay).unwrap();
    assert!(matches!(app.handle(Request::ToggleCamera), Ok(Outcome::CameraOn)));
    assert!(app.state().camera);
    assert!(matches!(app.handle(Request::ToggleCamera), Ok(Outcome::CameraOff)));
    assert!(!app.state().camera);
}
