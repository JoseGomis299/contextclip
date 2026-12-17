//! Platform-free tests for capture setup persistence, source re-validation,
//! and one-shot remote start / after-stop restoration (S14(8), S14(12)).

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use recorder_app::config::VideoSettings;
use recorder_app::control::{Decision, RecordingMode};
use recorder_app::remote_setup::{
    ConfirmedStart, SavedAudioMode, SavedSetup, SavedTarget, SetupAnswer, SetupChecks, SetupOptions, SetupStore,
    VideoQuality, initial_setup, mode_source, run_setup, same_target, time_left,
};
use recorder_app::session::{
    Frame, Media, MediaSession, Phase, RecordingSession, Request, StartRequest, Started, StartedPackage,
    TranscriptOutcome, Transcriber,
};
use recorder_app::sources::{AudioOnlyMode, AudioSettings, ScreenRect, Source, SourceKind, audio_plan};
use recorder_app::transcription::LivePreview;
use recorder_audio::CaptureSource;
use recorder_interaction::{RgbaLayer, Size};
use recorder_library::{AudioSource, Finalization, Library, Transcript, TranscriptSegment};
use recorder_transcribe::{LiveUpdate, WhisperEngine};

fn monitor(handle: isize, name: &str, primary: bool, width: u32) -> Source {
    Source {
        handle,
        name: name.into(),
        kind: SourceKind::Monitor { primary },
        bounds: ScreenRect { x: 0, y: 0, width, height: 1080 },
    }
}

fn window(handle: isize, name: &str, process_id: u32) -> Source {
    Source {
        handle,
        name: name.into(),
        kind: SourceKind::Window { process_id, process_name: Some("app.exe".into()) },
        bounds: ScreenRect { x: 10, y: 20, width: 1280, height: 720 },
    }
}

fn all_sources(desktop: Vec<Source>) -> Vec<Source> {
    let mut sources = desktop;
    sources.extend(AudioOnlyMode::ALL.map(Source::audio_only));
    sources
}

#[derive(Default, Clone)]
struct SpyMediaState {
    fail_start: Rc<Cell<bool>>,
    audio_at_start: Rc<RefCell<Vec<Vec<CaptureSource>>>>,
    video_at_start: Rc<RefCell<Vec<VideoSettings>>>,
}

struct FakeMedia {
    spy: SpyMediaState,
}

struct FakeMediaSession;

impl Media for FakeMedia {
    type Session = FakeMediaSession;

    fn start(
        &mut self,
        request: StartRequest<'_>,
        create: &mut dyn FnMut(&[AudioSource]) -> Result<StartedPackage, String>,
    ) -> Result<Started<Self::Session>, String> {
        self.spy.audio_at_start.borrow_mut().push(request.audio.clone());
        self.spy.video_at_start.borrow_mut().push(request.video);
        if self.spy.fail_start.get() {
            return Err("capture failed".into());
        }
        let started = create(&[AudioSource::Microphone])?;
        let _ = std::fs::write(started.package.narration(), b"wav");
        Ok(Started { session: FakeMediaSession, notices: Vec::new() })
    }

    fn encode_png(&self, _width: u32, _height: u32, _bgra: &[u8]) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }
}

impl MediaSession for FakeMediaSession {
    fn pause(&mut self) -> Result<(), String> { Ok(()) }
    fn resume(&mut self) -> Result<(), String> { Ok(()) }
    fn freeze(&mut self) -> Result<(), String> { Ok(()) }
    fn unfreeze(&mut self) {}
    fn set_overlay(&mut self, _overlay: Option<Arc<RgbaLayer>>) {}
    fn latest_frame(&mut self) -> Option<Frame> { None }
    fn frame_size(&self) -> Size { Size::new(1920, 1080).unwrap() }
    fn stop(self) -> Result<Finalization, String> {
        Ok(Finalization {
            duration: Duration::from_secs(1),
            frames_written: 1,
            frames_dropped: 0,
            encoder: "fake".into(),
        })
    }
}

struct FakeLive;
impl LivePreview for FakeLive {
    fn try_push(&self, _samples: &[f32], _sample_rate: u32, _channels: u16, _start: Duration) -> bool { true }
    fn mark_discontinuity(&self) {}
    fn cancel(&self) {}
    fn try_update(&self) -> Option<LiveUpdate> { None }
}

#[derive(Default)]
struct SpyTranscriber {
    live_started: Mutex<usize>,
    final_started: Mutex<usize>,
}

impl Transcriber for SpyTranscriber {
    fn transcribe(&self, _narration: &Path) -> TranscriptOutcome {
        *self.final_started.lock().unwrap() += 1;
        TranscriptOutcome::Completed(Transcript {
            language: None,
            segments: vec![TranscriptSegment { start_ms: 0, end_ms: 100, text: "hi".into(), source: AudioSource::Microphone }],
        })
    }

    fn start_live(&self, _source: AudioSource, _engine: Option<Arc<WhisperEngine>>) -> Result<Box<dyn LivePreview>, String> {
        *self.live_started.lock().unwrap() += 1;
        Ok(Box::new(FakeLive))
    }
}

struct SessionRig {
    _dir: tempfile::TempDir,
    library: Library,
    spy: SpyMediaState,
    transcriber: Arc<SpyTranscriber>,
    session: RecordingSession<FakeMedia>,
}

fn rig(selected: Option<Source>, audio: AudioSettings) -> SessionRig {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let spy = SpyMediaState::default();
    let transcriber = Arc::new(SpyTranscriber::default());
    let mut session = RecordingSession::new(
        library.clone(),
        FakeMedia { spy: spy.clone() },
        Arc::clone(&transcriber) as _,
    )
    .with_screen(Size::new(1920, 1080).unwrap());
    session.set_audio_settings(audio);
    if let Some(source) = selected {
        session.select_source(source).unwrap();
    }
    SessionRig { _dir: dir, library, spy, transcriber, session }
}

#[test]
fn setup_video_presets_only_tighten_resolution_and_keep_bitrate() {
    let configured = VideoSettings { max_width: Some(2560), max_height: Some(1440), bitrate_kbps: Some(12_000) };
    let options = |quality| SetupOptions { audio: AudioSettings::default(), camera: false, quality };
    assert_eq!(options(VideoQuality::Original).video_settings(configured), configured);
    for (quality, width, height) in [(VideoQuality::P1080, 1920, 1080), (VideoQuality::P720, 1280, 720)] {
        let expected = VideoSettings { max_width: Some(width), max_height: Some(height), ..configured };
        let capped = options(quality).video_settings(configured);
        assert_eq!(capped, expected);
        let narrower = VideoSettings { max_width: Some(800), ..VideoSettings::default() };
        assert_eq!(
            options(quality).video_settings(narrower),
            VideoSettings { max_height: Some(height), ..narrower },
        );
        #[cfg(windows)]
        {
            use recorder_capture::{FrameSize, fit_even_size};
            let small = FrameSize::new(640, 480);
            assert_eq!(fit_even_size(small, capped.max_width, capped.max_height).unwrap(), small);
            assert_eq!(
                fit_even_size(FrameSize::new(3840, 2160), capped.max_width, capped.max_height).unwrap(),
                FrameSize::new(width, height),
            );
        }
    }
}

#[test]
fn first_run_defaults_check_everything_but_the_camera() {
    let first_run = SetupChecks {
        microphone: true,
        application: true,
        system: true,
        camera: false,
        live_transcription: true,
        save_transcript: true,
    };
    assert_eq!(SetupChecks::default(), first_run);
    // No saved choice: the picker opens with the first-run defaults.
    let m1 = monitor(1, "Display 1", true, 1920);
    assert_eq!(initial_setup(&all_sources(vec![m1]), None, None), (Some(0), first_run));
}

#[test]
fn setup_json_without_save_transcript_loads_as_saving_and_new_files_keep_the_flag() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("setup.json");
    let store = SetupStore::at(&path);
    // A setup.json written before the save-transcript option existed.
    std::fs::write(&path, br#"{
  "version": 1,
  "target": { "kind": "monitor", "handle": 5, "name": "Display 1" },
  "microphone": true,
  "application": false,
  "system": true,
  "camera": false,
  "live_transcription": false
}"#).unwrap();
    let older = store.load().expect("an older setup.json still loads");
    assert_eq!(
        older,
        SavedSetup {
            version: 1,
            target: SavedTarget::Monitor { handle: 5, name: "Display 1".into() },
            microphone: true,
            application: false,
            system: true,
            camera: false,
            live_transcription: false,
            save_transcript: true,
        }
    );
    assert!(older.checks().save_transcript);

    let off = SavedSetup { save_transcript: false, ..older };
    store.save(&off).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(json["version"], 1, "no schema version bump");
    assert_eq!(json["save_transcript"], false);
    assert_eq!(store.load(), Some(off.clone()));
    assert!(!off.checks().save_transcript);
}

#[test]
fn run_setup_carries_save_transcript_for_audio_only_and_remembers_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("setup.json");
    let m1 = monitor(1, "Display 1", true, 1920);
    let sources = all_sources(vec![m1.clone()]);
    let now = Instant::now();
    let deadline = now + Duration::from_secs(60);
    let mut logs = Vec::new();

    let mut seen = None;
    let first = run_setup(
        &SetupStore::at(&path),
        &sources,
        Some(&m1),
        deadline,
        |initial, checks| {
            seen = Some((initial, checks));
            Ok(SetupAnswer { index: 2, video: None, live_transcription: true, save_transcript: false })
        },
        || panic!("audio-only choice should not re-enumerate desktop targets"),
        || now,
        &mut |msg| logs.push(msg),
    )
    .unwrap();
    assert_eq!(seen, Some((Some(0), SetupChecks::default())), "first run opens with the defaults");
    assert_eq!(
        first,
        ConfirmedStart {
            source: Some(Source::audio_only(AudioOnlyMode::MicrophoneAndSystem)),
            setup: None,
            live_transcription: true,
            save_transcript: false,
        }
    );

    // A fresh launch restores the unchecked save-transcript box with the target.
    let mut reopened = None;
    let second = run_setup(
        &SetupStore::at(&path),
        &sources,
        Some(&m1),
        deadline,
        |initial, checks| {
            reopened = Some((initial, checks));
            Ok(SetupAnswer {
                index: 0,
                video: Some(SetupOptions { audio: AudioSettings::default(), camera: false, quality: VideoQuality::Original }),
                live_transcription: false,
                save_transcript: true,
            })
        },
        || vec![m1.clone()],
        || now,
        &mut |msg| logs.push(msg),
    )
    .unwrap();
    let (initial, checks) = reopened.unwrap();
    assert_eq!(initial, Some(2));
    assert!(!checks.save_transcript && checks.live_transcription, "{checks:?}");
    assert!(second.save_transcript);
    assert!(SetupStore::at(&path).load().unwrap().save_transcript);
    assert!(logs.is_empty(), "{logs:?}");
}

#[test]
fn start_plan_passes_save_transcript_once_and_plain_confirmation_keeps_saving() {
    let m1 = monitor(1, "Display 1", true, 1920);
    let configured = AudioSettings::default();
    let mut r = rig(Some(m1), configured);
    let mut warnings = Vec::new();

    let audio_only = Source::audio_only(AudioOnlyMode::Microphone);
    let plan = ConfirmedStart {
        source: Some(audio_only.clone()),
        setup: None,
        live_transcription: true,
        save_transcript: false,
    }
    .into_start_plan(VideoSettings::default());
    let decision = r.session.start_remote(plan, "voice note", &mut |w| warnings.push(w));
    assert_eq!(decision, Decision::Approved);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(*r.transcriber.live_started.lock().unwrap(), 1, "live captions stay a separate option");
    r.session.handle(Request::ToggleRecording).unwrap();
    r.session.wait_for_transcriptions();
    let first_id = r.library.latest().unwrap().unwrap().id;
    assert_eq!(r.library.transcript(first_id).unwrap(), None);
    assert_eq!(*r.transcriber.final_started.lock().unwrap(), 0);

    // A plain confirmation (no capture setup) keeps saving transcripts.
    let plain = ConfirmedStart::from_confirmation(None);
    assert!(plain.save_transcript && !plain.live_transcription && plain.setup.is_none());
    assert_eq!(
        r.session.start_remote(plain.into_start_plan(VideoSettings::default()), "demo", &mut |w| warnings.push(w)),
        Decision::Approved,
    );
    r.session.handle(Request::ToggleRecording).unwrap();
    r.session.wait_for_transcriptions();
    let second_id = r.library.latest().unwrap().unwrap().id;
    assert_ne!(second_id, first_id);
    assert!(r.library.transcript(second_id).unwrap().is_some());
    assert_eq!(*r.transcriber.final_started.lock().unwrap(), 1);

    // A refused StartPlan never leaves the opt-out armed for a later hotkey start.
    r.spy.fail_start.set(true);
    let refused_plan = ConfirmedStart {
        source: Some(audio_only),
        setup: None,
        live_transcription: false,
        save_transcript: false,
    }
    .into_start_plan(VideoSettings::default());
    let refused = r.session.start_remote(refused_plan, "voice note", &mut |w| warnings.push(w));
    assert!(matches!(refused, Decision::Failed(_)), "{refused:?}");

    r.spy.fail_start.set(false);
    r.session.handle(Request::ToggleRecording).unwrap();
    r.session.handle(Request::ToggleRecording).unwrap();
    r.session.wait_for_transcriptions();
    assert_eq!(*r.transcriber.final_started.lock().unwrap(), 2, "the next start saves a transcript again");
}

#[test]
fn same_target_matches_monitors_windows_with_pid_and_audio_only() {
    let m1 = monitor(10, "DISPLAY1", true, 1920);
    let m1_resized = monitor(10, "DISPLAY1", false, 2560);
    let m2_same_name = monitor(20, "DISPLAY1", false, 1920);
    assert!(same_target(&m1, &m1_resized));
    assert!(!same_target(&m1, &m2_same_name));

    let w1 = window(10, "Editor", 500);
    let w1_retitled = window(10, "Editor - unsaved", 500);
    let w1_reused_pid = window(10, "Other app", 999);
    assert!(same_target(&w1, &w1_retitled));
    assert!(!same_target(&w1, &w1_reused_pid));
    assert!(!same_target(&m1, &w1), "equal numeric handles across monitor and window must not match");

    let mic = Source::audio_only(AudioOnlyMode::Microphone);
    let sys = Source::audio_only(AudioOnlyMode::System);
    assert!(same_target(&mic, &Source::audio_only(AudioOnlyMode::Microphone)));
    assert!(!same_target(&mic, &sys));
    assert!(!same_target(&mic, &m1));
}

#[test]
fn setup_store_from_appdata_uses_video_prompting_setup_json_and_handles_empty() {
    let store = SetupStore::from_appdata(Some(OsString::from(r"C:\Users\demo\AppData\Local")));
    assert_eq!(
        store.path(),
        Some(PathBuf::from(r"C:\Users\demo\AppData\Local").join("video-prompting").join("setup.json").as_path())
    );

    for empty in [None, Some(OsString::new())] {
        let store = SetupStore::from_appdata(empty);
        assert_eq!(store.path(), None);
        assert_eq!(store.load(), None);
        let saved = SavedSetup::confirmed(
            &Source::audio_only(AudioOnlyMode::Microphone),
            &SetupAnswer { index: 0, video: None, live_transcription: true, save_transcript: true },
        );
        assert!(store.save(&saved).is_ok());
    }
}

#[test]
fn setup_store_saves_and_reloads_atomically_for_all_target_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("setup.json");
    let store = SetupStore::at(&path);

    let mon = monitor(101, "DELL U2720Q", true, 3840);
    let mon_saved = SavedSetup::confirmed(
        &mon,
        &SetupAnswer {
            index: 0,
            video: Some(SetupOptions {
                audio: AudioSettings { microphone: true, application: false, system: true },
                camera: true,
                quality: VideoQuality::Original,
            }),
            live_transcription: false,
            save_transcript: true,
        },
    );
    assert_eq!(mon_saved.version, 1);
    assert_eq!(mon_saved.target, SavedTarget::Monitor { handle: 101, name: "DELL U2720Q".into() });
    store.save(&mon_saved).unwrap();
    assert_eq!(store.load(), Some(mon_saved));

    let win = window(202, "Notes", 7777);
    let win_saved = SavedSetup::confirmed(
        &win,
        &SetupAnswer {
            index: 1,
            video: Some(SetupOptions {
                audio: AudioSettings { microphone: true, application: true, system: false },
                camera: false,
                quality: VideoQuality::Original,
            }),
            live_transcription: true,
            save_transcript: true,
        },
    );
    assert_eq!(win_saved.target, SavedTarget::Window { handle: 202, process_id: 7777 });
    store.save(&win_saved).unwrap();
    assert_eq!(store.load(), Some(win_saved));

    let audio = Source::audio_only(AudioOnlyMode::MicrophoneAndSystem);
    let audio_saved = SavedSetup::confirmed(
        &audio,
        &SetupAnswer { index: 2, video: None, live_transcription: false, save_transcript: true },
    );
    assert_eq!(audio_saved.target, SavedTarget::AudioOnly { mode: SavedAudioMode::MicrophoneAndSystem });
    assert_eq!(
        audio_saved.checks(),
        SetupChecks {
            microphone: false,
            application: false,
            system: false,
            camera: false,
            live_transcription: false,
            save_transcript: true,
        }
    );
    store.save(&audio_saved).unwrap();
    assert_eq!(store.load(), Some(audio_saved));

    let entries: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, ["setup.json"], "atomic save must leave no temp files behind");
}

#[test]
fn setup_store_falls_back_cleanly_on_missing_corrupt_or_unsupported_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("setup.json");
    let store = SetupStore::at(&path);

    assert_eq!(store.load(), None);

    std::fs::write(&path, b"{not valid json").unwrap();
    assert_eq!(store.load(), None);

    let future = SavedSetup {
        version: 2,
        target: SavedTarget::AudioOnly { mode: SavedAudioMode::System },
        microphone: false,
        application: false,
        system: false,
        camera: false,
        live_transcription: false,
        save_transcript: true,
    };
    std::fs::write(&path, serde_json::to_vec(&future).unwrap()).unwrap();
    assert_eq!(store.load(), None);

    let zero = SavedSetup { version: 0, ..future };
    std::fs::write(&path, serde_json::to_vec(&zero).unwrap()).unwrap();
    assert_eq!(store.load(), None);
}

#[test]
fn initial_setup_remembers_target_with_monitor_name_fallback_and_handles_missing_window() {
    let m1 = monitor(1, "Primary", true, 1920);
    let m2 = monitor(2, "Secondary", false, 2560);
    let w1 = window(30, "Browser", 400);
    let sources = all_sources(vec![m1.clone(), m2.clone(), w1.clone()]);

    // No saved choice: prefers selected source, else index 0, with default checks.
    assert_eq!(initial_setup(&sources, Some(&m2), None), (Some(1), SetupChecks::default()));
    assert_eq!(initial_setup(&sources, None, None), (Some(0), SetupChecks::default()));
    assert_eq!(initial_setup(&[], None, None), (None, SetupChecks::default()));

    // Saved monitor: handle match wins over name match.
    let saved_mon = SavedSetup::confirmed(
        &m2,
        &SetupAnswer {
            index: 1,
            video: Some(SetupOptions {
                audio: AudioSettings { microphone: true, application: false, system: true },
                camera: false,
                quality: VideoQuality::Original,
            }),
            live_transcription: false,
            save_transcript: true,
        },
    );
    let renamed_same_handle = monitor(2, "Secondary Renamed", false, 2560);
    let other_same_name = monitor(99, "Secondary", false, 1920);
    let handle_priority = all_sources(vec![other_same_name.clone(), renamed_same_handle]);
    assert_eq!(initial_setup(&handle_priority, Some(&m1), Some(&saved_mon)), (Some(1), saved_mon.checks()));

    // Saved monitor after reboot (handle changed): falls back to monitor name.
    let rebooted_sources = all_sources(vec![m1.clone(), other_same_name]);
    assert_eq!(initial_setup(&rebooted_sources, Some(&m1), Some(&saved_mon)), (Some(1), saved_mon.checks()));

    // Saved window that disappeared or had its handle reused: falls back to selected source (or 0).
    let saved_win = SavedSetup::confirmed(
        &w1,
        &SetupAnswer {
            index: 2,
            video: Some(SetupOptions {
                audio: AudioSettings { microphone: true, application: true, system: false },
                camera: true,
                quality: VideoQuality::Original,
            }),
            live_transcription: true,
            save_transcript: true,
        },
    );
    let reused_handle_sources = all_sources(vec![m1.clone(), m2.clone(), window(30, "Different", 999)]);
    assert_eq!(initial_setup(&reused_handle_sources, Some(&m2), Some(&saved_win)), (Some(1), saved_win.checks()));
    assert_eq!(initial_setup(&reused_handle_sources, None, Some(&saved_win)), (Some(0), saved_win.checks()));

    // Saved audio-only target matches by mode.
    let saved_audio = SavedSetup::confirmed(
        &Source::audio_only(AudioOnlyMode::System),
        &SetupAnswer { index: 5, video: None, live_transcription: false, save_transcript: true },
    );
    assert_eq!(initial_setup(&sources, Some(&m1), Some(&saved_audio)), (Some(5), saved_audio.checks()));
}

#[test]
fn time_left_and_mode_source_enforce_deadline_and_phase() {
    let base = Instant::now();
    let deadline = base + Duration::from_secs(30);
    assert_eq!(time_left(deadline, base, Phase::Idle), Ok(Duration::from_secs(30)));
    assert_eq!(time_left(deadline, deadline, Phase::Idle), Err(Decision::TimedOut));
    assert_eq!(time_left(deadline, deadline + Duration::from_millis(1), Phase::Idle), Err(Decision::TimedOut));
    assert_eq!(
        time_left(deadline, base, Phase::Recording),
        Err(Decision::Failed("already recording".into()))
    );
    assert_eq!(
        time_left(deadline, base, Phase::Paused),
        Err(Decision::Failed("already recording".into()))
    );

    assert_eq!(mode_source(RecordingMode::Selected), None);
    assert_eq!(mode_source(RecordingMode::Setup), None);
    assert_eq!(mode_source(RecordingMode::AudioMic), Some(Source::audio_only(AudioOnlyMode::Microphone)));
    assert_eq!(
        mode_source(RecordingMode::AudioMicAndSystem),
        Some(Source::audio_only(AudioOnlyMode::MicrophoneAndSystem))
    );
    assert_eq!(mode_source(RecordingMode::AudioSystem), Some(Source::audio_only(AudioOnlyMode::System)));
}

#[test]
fn run_setup_confirms_saves_choice_revalidates_bounds_and_remembers_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("setup.json");
    let store = SetupStore::at(&path);

    let m1 = monitor(1, "Display 1", true, 1920);
    let m2 = monitor(2, "Display 2", false, 2560);
    let m2_fresh = monitor(2, "Display 2", false, 3840);
    let sources = all_sources(vec![m1.clone(), m2.clone()]);

    let now = Instant::now();
    let deadline = now + Duration::from_secs(60);
    let mut logs = Vec::new();
    let chosen_video = SetupOptions {
        audio: AudioSettings { microphone: true, application: false, system: true },
        camera: true,
        quality: VideoQuality::P1080,
    };

    let confirmed = run_setup(
        &store,
        &sources,
        Some(&m1),
        deadline,
        |initial, checks| {
            assert_eq!(initial, Some(0));
            assert_eq!(checks, SetupChecks::default());
            Ok(SetupAnswer { index: 1, video: Some(chosen_video), live_transcription: false, save_transcript: true })
        },
        || vec![m1.clone(), m2_fresh.clone()],
        || now,
        &mut |msg| logs.push(msg),
    )
    .unwrap();

    assert!(logs.is_empty());
    assert_eq!(
        confirmed,
        ConfirmedStart { source: Some(m2_fresh.clone()), setup: Some(chosen_video), live_transcription: false, save_transcript: true }
    );

    // Simulate a fresh app launch reading setup.json from disk.
    let restarted_store = SetupStore::at(&path);
    let mut seen = None;
    let second = run_setup(
        &restarted_store,
        &sources,
        Some(&m1),
        deadline,
        |initial, checks| {
            seen = Some((initial, checks));
            Ok(SetupAnswer { index: 2, video: None, live_transcription: true, save_transcript: true })
        },
        || panic!("audio-only choice should not re-enumerate desktop targets"),
        || now,
        &mut |msg| logs.push(msg),
    )
    .unwrap();

    assert_eq!(
        seen,
        Some((
            Some(1),
            SetupChecks {
                microphone: true,
                application: false,
                system: true,
                camera: true,
                live_transcription: false,
                save_transcript: true,
            }
        ))
    );
    assert_eq!(
        second,
        ConfirmedStart {
            source: Some(Source::audio_only(AudioOnlyMode::Microphone)),
            setup: None,
            live_transcription: true,
            save_transcript: true,
        }
    );
}

#[test]
fn run_setup_cancel_does_not_overwrite_saved_choice() {
    let dir = tempfile::tempdir().unwrap();
    let store = SetupStore::at(dir.path().join("setup.json"));
    let m1 = monitor(1, "Display 1", true, 1920);
    let previous = SavedSetup::confirmed(
        &m1,
        &SetupAnswer {
            index: 0,
            video: Some(SetupOptions {
                audio: AudioSettings { microphone: true, application: false, system: false },
                camera: false,
                quality: VideoQuality::Original,
            }),
            live_transcription: false,
            save_transcript: true,
        },
    );
    store.save(&previous).unwrap();

    let sources = all_sources(vec![m1.clone()]);
    let now = Instant::now();
    let mut logs = Vec::new();
    let result = run_setup(
        &store,
        &sources,
        Some(&m1),
        now + Duration::from_secs(30),
        |_, _| Err(Decision::Declined),
        || panic!("cancel must not enumerate desktop"),
        || now,
        &mut |msg| logs.push(msg),
    );
    assert_eq!(result, Err(Decision::Declined));
    assert_eq!(store.load(), Some(previous));
}

#[test]
fn run_setup_timeout_before_or_after_dialog_does_not_save() {
    let dir = tempfile::tempdir().unwrap();
    let store = SetupStore::at(dir.path().join("setup.json"));
    let m1 = monitor(1, "Display 1", true, 1920);
    let sources = all_sources(vec![m1.clone()]);
    let base = Instant::now();
    let deadline = base + Duration::from_secs(10);
    let mut logs = Vec::new();

    // Expired before opening dialog: ask is never invoked.
    let before = run_setup(
        &store,
        &sources,
        Some(&m1),
        deadline,
        |_, _| panic!("ask must not run after deadline"),
        || panic!("desktop_now must not run after deadline"),
        || deadline,
        &mut |msg| logs.push(msg),
    );
    assert_eq!(before, Err(Decision::TimedOut));
    assert_eq!(store.load(), None);

    // Expired while dialog was open (even though user clicked Start at the buzzer).
    let clock = Cell::new(base);
    let after = run_setup(
        &store,
        &sources,
        Some(&m1),
        deadline,
        |_, _| {
            clock.set(deadline);
            Ok(SetupAnswer {
                index: 0,
                video: Some(SetupOptions { audio: AudioSettings::default(), camera: false, quality: VideoQuality::Original }),
                live_transcription: true,
                save_transcript: true,
            })
        },
        || vec![m1.clone()],
        || clock.get(),
        &mut |msg| logs.push(msg),
    );
    assert_eq!(after, Err(Decision::TimedOut));
    assert_eq!(store.load(), None);
}

#[test]
fn run_setup_rejects_window_closed_or_handle_reused_during_dialog_without_saving() {
    let dir = tempfile::tempdir().unwrap();
    let store = SetupStore::at(dir.path().join("setup.json"));
    let m1 = monitor(1, "Display 1", true, 1920);
    let w1 = window(42, "Target Window", 1000);
    let previous = SavedSetup::confirmed(
        &m1,
        &SetupAnswer { index: 0, video: None, live_transcription: true, save_transcript: true },
    );
    store.save(&previous).unwrap();

    let sources = all_sources(vec![m1.clone(), w1.clone()]);
    let now = Instant::now();
    let deadline = now + Duration::from_secs(30);
    let mut logs = Vec::new();

    // Window closed before clicking Start.
    let closed = run_setup(
        &store,
        &sources,
        Some(&m1),
        deadline,
        |_, _| {
            Ok(SetupAnswer {
                index: 1,
                video: Some(SetupOptions { audio: AudioSettings::default(), camera: false, quality: VideoQuality::Original }),
                live_transcription: true,
                save_transcript: true,
            })
        },
        || vec![m1.clone()],
        || now,
        &mut |msg| logs.push(msg),
    );
    assert!(matches!(closed, Err(Decision::Failed(ref msg)) if msg.contains("no longer available")), "{closed:?}");
    assert_eq!(store.load(), Some(previous.clone()));

    // Handle reused by another process before clicking Start.
    let reused = run_setup(
        &store,
        &sources,
        Some(&m1),
        deadline,
        |_, _| {
            Ok(SetupAnswer {
                index: 1,
                video: Some(SetupOptions { audio: AudioSettings::default(), camera: false, quality: VideoQuality::Original }),
                live_transcription: true,
                save_transcript: true,
            })
        },
        || vec![m1.clone(), window(42, "Another App", 9999)],
        || now,
        &mut |msg| logs.push(msg),
    );
    assert!(matches!(reused, Err(Decision::Failed(ref msg)) if msg.contains("no longer available")), "{reused:?}");
    assert_eq!(store.load(), Some(previous));
}

#[test]
fn run_setup_logs_save_failure_and_still_returns_confirmed_start() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("blocked");
    std::fs::write(&blocker, b"file not dir").unwrap();
    let store = SetupStore::at(blocker.join("setup.json"));

    let m1 = monitor(1, "Display 1", true, 1920);
    let sources = all_sources(vec![m1.clone()]);
    let now = Instant::now();
    let mut logs = Vec::new();
    let confirmed = run_setup(
        &store,
        &sources,
        Some(&m1),
        now + Duration::from_secs(30),
        |_, _| Ok(SetupAnswer { index: 0, video: None, live_transcription: true, save_transcript: true }),
        || vec![m1.clone()],
        || now,
        &mut |msg| logs.push(msg),
    )
    .unwrap();
    assert_eq!(confirmed.source, Some(m1));
    assert_eq!(logs.len(), 1, "{logs:?}");
}

#[test]
fn start_plan_applies_oneshot_settings_and_restores_after_stop() {
    let m1 = monitor(1, "Display 1", true, 1920);
    let w1 = window(7, "Firefox", 4242);
    let configured = AudioSettings { microphone: true, application: true, system: false };
    let oneshot = AudioSettings { microphone: false, application: true, system: false };
    let configured_video = VideoSettings { max_width: None, max_height: None, bitrate_kbps: Some(4_000) };

    let mut r = rig(Some(m1.clone()), configured);
    let mut warnings = Vec::new();
    let plan = ConfirmedStart {
        source: Some(w1.clone()),
        setup: Some(SetupOptions { audio: oneshot, camera: true, quality: VideoQuality::P720 }),
        live_transcription: true,
        save_transcript: true,
    }
    .into_start_plan(configured_video);

    let decision = r.session.start_remote(plan, "record demo", &mut |w| warnings.push(w));

    assert_eq!(decision, Decision::Approved);
    assert!(warnings.is_empty());
    assert_eq!(r.session.state().phase, Phase::Recording);
    assert!(r.session.state().camera);
    assert_eq!(r.session.selected_source(), Some(&w1));
    assert_eq!(*r.spy.audio_at_start.borrow(), [audio_plan(&w1, &oneshot)]);
    assert_eq!(
        *r.spy.video_at_start.borrow(),
        [VideoSettings { max_width: Some(1280), max_height: Some(720), bitrate_kbps: Some(4_000) }],
    );
    assert_eq!(*r.transcriber.live_started.lock().unwrap(), 1);

    r.session.handle(Request::ToggleRecording).unwrap();
    assert_eq!(r.session.state().phase, Phase::Idle);
    assert_eq!(r.session.selected_source(), Some(&m1), "prior source restored automatically on stop");
    assert!(!r.session.state().camera, "prior camera state restored automatically on stop");

    // Next hotkey start uses configured audio & video defaults with m1.
    r.session.handle(Request::ToggleRecording).unwrap();
    assert_eq!(r.spy.audio_at_start.borrow().last().unwrap(), &audio_plan(&m1, &configured));
    assert_eq!(r.spy.video_at_start.borrow().last().unwrap(), &VideoSettings::default());
    r.session.handle(Request::ToggleRecording).unwrap();
}

#[test]
fn start_plan_leaves_prior_source_and_audio_untouched_on_failure_and_warns() {
    let m1 = monitor(1, "Display 1", true, 1920);
    let w1 = window(7, "Firefox", 4242);
    let configured = AudioSettings { microphone: true, application: true, system: false };
    let oneshot = AudioSettings { microphone: false, application: false, system: true };

    let mut r = rig(Some(m1.clone()), configured);
    r.spy.fail_start.set(true);
    let mut warnings = Vec::new();
    let plan = ConfirmedStart {
        source: Some(w1),
        setup: Some(SetupOptions { audio: oneshot, camera: true, quality: VideoQuality::Original }),
        live_transcription: true,
        save_transcript: true,
    }
    .into_start_plan(VideoSettings::default());

    let decision = r.session.start_remote(plan, "record demo", &mut |w| warnings.push(w));

    assert!(matches!(decision, Decision::Failed(ref msg) if msg.contains("capture failed")), "{decision:?}");
    assert_eq!(warnings.len(), 1);
    assert_eq!(r.session.state().phase, Phase::Idle);
    assert!(!r.session.state().camera);
    assert_eq!(r.session.selected_source(), Some(&m1));

    // Configured audio and source remain intact for a subsequent start.
    r.spy.fail_start.set(false);
    r.session.handle(Request::ToggleRecording).unwrap();
    assert_eq!(*r.spy.audio_at_start.borrow().last().unwrap(), audio_plan(&m1, &configured));
}

#[test]
fn start_plan_warns_on_camera_refusal_and_restores_prior_camera_after_stop() {
    let m1 = monitor(1, "Display 1", true, 1920);
    let m2 = monitor(2, "Display 2", false, 2560);
    let configured = AudioSettings::default();

    // Audio-only recording refuses camera toggle and emits a warning.
    let mut r = rig(Some(m1.clone()), configured);
    let mut warnings = Vec::new();
    let audio_plan = ConfirmedStart {
        source: Some(Source::audio_only(AudioOnlyMode::Microphone)),
        setup: Some(SetupOptions { audio: configured, camera: true, quality: VideoQuality::Original }),
        live_transcription: false,
        save_transcript: true,
    }
    .into_start_plan(VideoSettings::default());
    let decision = r.session.start_remote(audio_plan, "audio note", &mut |w| warnings.push(w));
    assert_eq!(decision, Decision::Approved);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("Camera overlay not changed"), "{warnings:?}");
    assert!(!r.session.state().camera);
    r.session.handle(Request::ToggleRecording).unwrap();
    assert_eq!(r.session.selected_source(), Some(&m1));

    // When camera was initially ON and remote setup turns it OFF, stop restores camera back ON.
    r.session.handle(Request::ToggleCamera).unwrap();
    assert!(r.session.state().camera);
    warnings.clear();
    let video_plan = ConfirmedStart {
        source: Some(m2.clone()),
        setup: Some(SetupOptions { audio: configured, camera: false, quality: VideoQuality::Original }),
        live_transcription: false,
        save_transcript: true,
    }
    .into_start_plan(VideoSettings::default());
    let decision = r.session.start_remote(video_plan, "second demo", &mut |w| warnings.push(w));
    assert_eq!(decision, Decision::Approved);
    assert!(warnings.is_empty());
    assert!(!r.session.state().camera);
    assert_eq!(r.session.selected_source(), Some(&m2));

    r.session.handle(Request::ToggleRecording).unwrap();
    assert_eq!(r.session.selected_source(), Some(&m1), "restored prior source");
    assert!(r.session.state().camera, "restored prior camera state");
}
