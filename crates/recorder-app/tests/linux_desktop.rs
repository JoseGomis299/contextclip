#![cfg(target_os = "linux")]

use std::str::FromStr;
use std::time::{Duration, Instant};

use recorder_app::control::{Decision, RecordingMode};
use recorder_app::hotkey::Chord;
use recorder_app::linux::control::prepare_regular_start;
use recorder_app::linux::desktop::{CaptureRoute, DesktopKind, capture_route, portal_source};
use recorder_app::linux::processing::ProcessingModel;
use recorder_app::linux::shortcuts::portal_trigger;
use recorder_app::linux::tray::icon;
use recorder_app::session::{Media, Phase, ProcessingStage};
use recorder_app::sources::{AudioOnlyMode, ScreenRect, Source, SourceKind};

fn monitor() -> Source {
    Source {
        handle: 7,
        name: "Display 1".into(),
        kind: SourceKind::Monitor { primary: true },
        bounds: ScreenRect { x: 0, y: 0, width: 1280, height: 720 },
    }
}

fn window() -> Source {
    Source {
        handle: 9,
        name: "Editor".into(),
        kind: SourceKind::Window { process_id: 42, process_name: Some("editor".into()) },
        bounds: ScreenRect { x: 20, y: 30, width: 800, height: 600 },
    }
}

#[test]
fn source_routing_preserves_x11_targets_and_uses_the_wayland_portal() {
    assert_eq!(capture_route(&monitor(), DesktopKind::X11), CaptureRoute::Monitor);
    assert_eq!(capture_route(&window(), DesktopKind::X11), CaptureRoute::Window);
    assert_eq!(capture_route(&monitor(), DesktopKind::Wayland), CaptureRoute::Portal);
    assert_eq!(capture_route(&window(), DesktopKind::Wayland), CaptureRoute::Portal);
    let audio = Source::audio_only(AudioOnlyMode::Microphone);
    assert_eq!(capture_route(&audio, DesktopKind::Wayland), CaptureRoute::AudioOnly);

    let portal = portal_source();
    assert!(matches!(portal.kind, SourceKind::Monitor { primary: true }));
    assert_eq!(portal.name, "Desktop or window (desktop portal)");
    assert_eq!(capture_route(&portal, DesktopKind::Wayland), CaptureRoute::Portal);
}

#[test]
fn linux_media_encodes_real_png_without_windows_code() {
    let media = recorder_app::linux::LinuxMedia;
    let png = media.encode_png(2, 1, &[1, 2, 3, 255, 4, 5, 6, 255]).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(&png[16..24], &[0, 0, 0, 2, 0, 0, 0, 1]);
}

#[test]
fn portal_shortcuts_use_the_documented_accelerator_form() {
    let chord = Chord::from_str("Ctrl+Alt+R").unwrap();
    assert_eq!(portal_trigger(&chord), "<Control><Alt>R");
    let chord = Chord::from_str("Super+Shift+F12").unwrap();
    assert_eq!(portal_trigger(&chord), "<Shift><Super>F12");
    let chord = Chord::from_str("Ctrl+PrintScreen").unwrap();
    assert_eq!(portal_trigger(&chord), "<Control>Print");
}

#[test]
fn tray_icons_are_argb_and_change_with_recording_phase() {
    let idle = icon(Phase::Idle);
    let recording = icon(Phase::Recording);
    let paused = icon(Phase::Paused);
    assert_eq!((idle.width, idle.height), (22, 22));
    assert_eq!(idle.data.len(), 22 * 22 * 4);
    assert_ne!(idle.data, recording.data);
    assert_ne!(recording.data, paused.data);
}

#[test]
fn processing_status_keeps_both_tracks_until_they_finish() {
    let now = Instant::now();
    let id = "00000000000000000000000000000001".parse().unwrap();
    let mut model = ProcessingModel::default();
    model.update(recorder_app::session::ProcessingUpdate { id, stage: ProcessingStage::Finalized }, now);
    model.update(recorder_app::session::ProcessingUpdate { id, stage: ProcessingStage::ExtractingKeyframes }, now);
    model.update(recorder_app::session::ProcessingUpdate {
        id,
        stage: ProcessingStage::TranscriptOff,
    }, now);
    assert_eq!(model.label(now).as_deref(), Some("Recording saved. Finding key frames."));
    assert_eq!(model.last_result(), None);
    model.update(recorder_app::session::ProcessingUpdate {
        id,
        stage: ProcessingStage::KeyframesReady { count: 2, pages: 1 },
    }, now);
    assert_eq!(model.label(now).as_deref(), Some("Recording saved. Transcript off. Key frames ready."));
    assert_eq!(model.last_result(), Some("Recording saved. Transcript off. Key frames ready."));
    assert_eq!(model.label(now + Duration::from_secs(6)), None);
    assert_eq!(model.last_result(), Some("Recording saved. Transcript off. Key frames ready."));
}

#[test]
fn remote_selected_and_audio_modes_match_the_existing_control_contract() {
    let selected = monitor();
    assert_eq!(
        prepare_regular_start(RecordingMode::Selected, Some(&selected)).unwrap().into_start_plan().source,
        None,
    );
    assert_eq!(
        prepare_regular_start(RecordingMode::Selected, None),
        Err(Decision::Failed("no recording source is selected in the app".into())),
    );
    for (mode, audio_mode) in [
        (RecordingMode::AudioMic, AudioOnlyMode::Microphone),
        (RecordingMode::AudioMicAndSystem, AudioOnlyMode::MicrophoneAndSystem),
        (RecordingMode::AudioSystem, AudioOnlyMode::System),
    ] {
        assert_eq!(
            prepare_regular_start(mode, None).unwrap().into_start_plan().source,
            Some(Source::audio_only(audio_mode)),
        );
    }
}

#[test]
fn annotated_capture_renderer_supports_shapes_and_native_text() {
    use recorder_interaction::annotation::Annotation;
    let layer = recorder_app::linux::agent::render(160, 80, &[
        Annotation::Stroke { points: vec![[0, 0], [500, 500], [1000, 0]] },
        Annotation::Arrow { from: [0, 750], to: [1000, 750] },
        Annotation::Text { at: [1000, 1000], text: "Señal & Ω".into() },
    ]).unwrap();
    assert_eq!(layer.size().width(), 160);
    assert_eq!(layer.size().height(), 80);
    assert!(layer.pixels().chunks_exact(4).any(|pixel| pixel[3] != 0));
    assert!(layer.pixels().chunks_exact(4).any(|pixel| pixel[3] == 0));
    assert!(layer.pixels().chunks_exact(4).any(|pixel| pixel[3] == 255));
}

#[test]
#[ignore = "run under Xvfb; creates only synthetic native widgets"]
fn gtk_native_widgets_smoke() {
    recorder_app::linux::overlay::native_smoke().unwrap();
}

#[test]
#[ignore = "run under Xvfb; records a temporary X11 desktop without audio"]
fn linux_media_session_records_and_composites_live_annotations() {
    use std::sync::Arc;
    use recorder_app::canvas::Board;
    use recorder_app::session::{Outcome, RecordingSession, Request, StartPlan, Transcriber, TranscriptOutcome};
    use recorder_app::sources::AudioSettings;
    use recorder_interaction::{PreviewPoint, RgbaLayer};
    use recorder_library::Library;

    struct NoTranscription;
    impl Transcriber for NoTranscription {
        fn transcribe(&self, _: &std::path::Path) -> TranscriptOutcome {
            TranscriptOutcome::Unavailable("synthetic test has no transcription".into())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path().join("library")).unwrap();
    let mut session = RecordingSession::new(library, recorder_app::linux::LinuxMedia, Arc::new(NoTranscription));
    session.set_audio_settings(AudioSettings { microphone: false, application: false, system: false });
    let source = recorder_app::linux::desktop::primary_source().expect("Xvfb monitor");
    session.select_source(source).unwrap();
    session.start_with_plan(StartPlan { save_transcript: false, ..Default::default() }).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let frame = match session.handle(Request::ToggleFreeze).unwrap() {
        Outcome::Frozen(frame) => frame,
        other => panic!("unexpected freeze outcome: {other:?}"),
    };
    let mut board = Board::new(frame, session.frame_size().unwrap());
    board.begin(PreviewPoint { x: 2, y: 2 }, false);
    board.drag(PreviewPoint { x: 40, y: 40 }, false);
    board.release(Some(PreviewPoint { x: 40, y: 40 }), false);
    let marks: Option<RgbaLayer> = board.take_recording_update().expect("stroke changed");
    session.update_marks(marks);
    let composed = match session.handle(Request::Screenshot).unwrap() {
        Outcome::PickRegion(frame) => frame,
        other => panic!("unexpected screenshot outcome: {other:?}"),
    };
    assert!(composed.image.chunks_exact(4).any(|pixel| pixel[2] > 200 && pixel[1] < 80 && pixel[0] < 80));
    session.handle(Request::ToggleFreeze).unwrap();
    session.handle(Request::ToggleRecording).unwrap();
    session.wait_for_transcriptions();
    let videos: Vec<_> = std::fs::read_dir(dir.path().join("library")).unwrap()
        .map(|entry| entry.unwrap().path().join("video.mp4"))
        .filter(|path| path.is_file())
        .collect();
    assert_eq!(videos.len(), 1);
    assert!(std::fs::metadata(&videos[0]).unwrap().len() > 100);
}

#[test]
#[ignore = "run under Xvfb and an isolated D-Bus session; synthetic IPC only"]
fn desktop_binary_preserves_control_socket_roundtrip() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::process::{Child, Command, Stdio};

    struct App(Child);
    impl Drop for App {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
            let mut stderr = String::new();
            if let Some(mut pipe) = self.0.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr);
            }
            eprintln!("desktop app stderr: {stderr}");
        }
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("contextclip-control.sock");
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextclip"));
    command.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("DISPLAY", std::env::var_os("DISPLAY").expect("Xvfb DISPLAY"))
        .env("CONTEXTCLIP_CAPTURE_BACKEND", "x11")
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("HOME", dir.path())
        .env("NO_AT_BRIDGE", "1")
        .stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(address) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS") {
        command.env("DBUS_SESSION_BUS_ADDRESS", address);
    }
    if let Some(authority) = std::env::var_os("XAUTHORITY") {
        command.env("XAUTHORITY", authority);
    }
    let mut app = App(command.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        if let Ok(stream) = UnixStream::connect(&socket) {
            break stream;
        }
        assert_eq!(app.0.try_wait().unwrap(), None, "desktop app exited before listening");
        assert!(Instant::now() < deadline, "desktop app never listened");
        std::thread::sleep(Duration::from_millis(20));
    };
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    stream.write_all(b"{\"id\":\"probe\",\"type\":\"request_prune\"}\n").unwrap();
    let mut reply = String::new();
    BufReader::new(&mut stream).read_line(&mut reply).unwrap();
    assert_eq!(reply, "{\"id\":\"probe\",\"approved\":false,\"error\":\"Retention is off. Set [library] retention_days in config.toml and restart ContextClip.\"}\n");
    assert!(dir.path().join("data/contextclip/recordings/.status/current.json").is_file());
}
