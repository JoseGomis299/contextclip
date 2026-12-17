//! Windows-only checks. The ignored end-to-end test records the primary
//! monitor and the microphone into a temporary library, which is deleted
//! afterwards (it holds private desktop content). Run explicitly:
//! `cargo test --manifest-path crates/recorder-app/Cargo.toml -- --ignored --test-threads=1`
#![cfg(windows)]

use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use recorder_app::controller::{Controller, Outcome, Request};
use recorder_app::desktop;
use recorder_app::media::{WindowsMedia, encode_png};
use recorder_app::session::LibraryBackend;
use recorder_app::sources::{AudioSettings, SourceKind};
use recorder_app::backend::RecorderBackend;
use recorder_app::transcription::WhisperTranscriber;
use recorder_interaction::{PixelRect, RegionCapture, Size};
use recorder_library::Library;

#[test]
fn screenshots_are_encoded_as_png_of_the_cropped_size() {
    let bgra = [0, 0, 255, 255].repeat(3 * 2);
    let png = encode_png(3, 2, &bgra).unwrap();
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(&png[12..16], b"IHDR");
    assert_eq!(&png[16..24], &[0, 0, 0, 3, 0, 0, 0, 2]);
}

#[test]
fn the_primary_monitor_is_offered_as_a_source() {
    let primary = desktop::primary_monitor().expect("a primary monitor");
    assert_eq!(primary.kind, SourceKind::Monitor { primary: true });
    assert!(primary.name.starts_with("Monitor "), "{}", primary.name);
    assert!(desktop::monitor_sources().contains(&primary));
}

#[test]
#[ignore = "records the primary monitor and microphone; needs a desktop session"]
fn records_pauses_takes_a_screenshot_and_finalizes_into_the_library() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let mut backend = LibraryBackend::new(library.clone(), WindowsMedia, Arc::new(WhisperTranscriber::from_env()));
    backend.set_audio_settings(AudioSettings { microphone: true, application: false, system: false });
    backend.select_source(desktop::primary_monitor().unwrap()).unwrap();
    let mut app = Controller::new(backend, Size::new(1, 1).unwrap());

    let started = Instant::now();
    assert!(matches!(app.handle(Request::ToggleRecording), Ok(Outcome::Started)));
    sleep(Duration::from_millis(1_500));
    assert!(matches!(app.handle(Request::TogglePause), Ok(Outcome::Paused)));
    sleep(Duration::from_millis(1_000));
    assert!(matches!(app.handle(Request::TogglePause), Ok(Outcome::Resumed)));
    sleep(Duration::from_millis(500));
    let Ok(Outcome::PickRegion(frame)) = app.handle(Request::Screenshot) else { panic!("no frame for the picker") };
    assert!(!frame.image.is_empty(), "the picker gets real pixels");
    let shot_at = frame.media_time;
    let region = PixelRect { x: 0, y: 0, width: 64, height: 64 };
    app.save_screenshot(RegionCapture { frame, region }).unwrap();
    sleep(Duration::from_millis(1_000));
    assert!(matches!(app.handle(Request::ToggleRecording), Ok(Outcome::Stopped)));
    let wall = started.elapsed();
    let notices = app.backend_mut().take_notices();
    app.backend_mut().wait_for_transcriptions();
    let late_notices = app.backend_mut().take_notices();
    println!("notices: {notices:?} then {late_notices:?}; wall {wall:?}");

    let latest = library.latest().unwrap().expect("the recording is finalized");
    let details = library.get(latest.id).unwrap();
    let duration = Duration::from_millis(latest.duration_ms.unwrap());
    println!("duration {duration:?}, encoder {:?}, frames {:?}", latest.encoder, latest.frames_written);
    assert!(
        notices.iter().all(|n| !n.contains("finalized")),
        "stop must finalize: {notices:?}"
    );
    let video = std::fs::metadata(&details.video).map(|m| m.len()).unwrap_or(0);
    assert!(video > 0, "video.mp4 must be nonzero");
    assert!(latest.frames_written.unwrap() > 0);
    // ~3 s active; the 1 s pause is excluded.
    assert!(duration >= Duration::from_millis(2_700) && duration + Duration::from_millis(800) <= wall, "{duration:?} of {wall:?}");
    assert_eq!(details.screenshots.len(), 1);
    let shot = Duration::from_millis(details.screenshots[0].media_time_ms);
    assert_eq!(shot.as_millis(), shot_at.as_millis());
    // Taken 2 s into the active timeline (1.5 s + 0.5 s), not at 3 s wall.
    assert!(shot >= Duration::from_millis(1_800) && shot <= Duration::from_millis(2_500), "{shot:?}");
    assert!(shot < duration);
    assert_eq!(details.screenshots[0].region.width, 64);
    let narration = details.narration.expect("narration.wav exists");
    assert!(std::fs::metadata(narration).unwrap().len() > 44, "narration has audio");
    assert_eq!(latest.audio, [recorder_library::AudioSource::Microphone]);
    drop(library);
    dir.close().unwrap();
}

#[test]
#[ignore = "records real microphone + system loopback without video"]
fn records_audio_only_with_pause_and_no_video_file() {
    use recorder_app::sources::{AudioOnlyMode, Source};

    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let mut backend = LibraryBackend::new(library.clone(), WindowsMedia, Arc::new(WhisperTranscriber::from_env()));
    backend.select_source(Source::audio_only(AudioOnlyMode::MicrophoneAndSystem)).unwrap();
    let mut app = Controller::new(backend, Size::new(1, 1).unwrap());

    let started = Instant::now();
    assert!(matches!(app.handle(Request::ToggleRecording), Ok(Outcome::Started)));
    assert!(app.state().audio_only);
    sleep(Duration::from_millis(800));
    assert!(matches!(app.handle(Request::TogglePause), Ok(Outcome::Paused)));
    sleep(Duration::from_millis(800));
    assert!(matches!(app.handle(Request::TogglePause), Ok(Outcome::Resumed)));
    sleep(Duration::from_millis(700));
    assert!(matches!(app.handle(Request::ToggleRecording), Ok(Outcome::Stopped)));
    let wall = started.elapsed();
    app.backend_mut().wait_for_transcriptions();

    let latest = library.latest().unwrap().expect("audio-only recording finalized");
    let details = library.get(latest.id).unwrap();
    let duration = Duration::from_millis(latest.duration_ms.unwrap());
    assert!(!details.has_video, "audio-only recording must have no video.mp4");
    assert!(!details.video.exists());
    assert_eq!(latest.frames_written, Some(0));
    assert!(duration >= Duration::from_millis(1_100) && duration + Duration::from_millis(500) <= wall, "{duration:?} of {wall:?}");
    let narration = details.narration.expect("narration.wav exists");
    assert!(std::fs::metadata(narration).unwrap().len() > 44);
    let system_wav = details.system_audio.expect("system.wav exists");
    assert!(std::fs::metadata(system_wav).unwrap().len() > 44);
    drop(library);
    dir.close().unwrap();
}
