//! Platform-free tests for capture setup persistence, source re-validation,
//! and one-shot remote start / after-stop restoration (S14(8), S14(12)).

use std::cell::Cell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use recorder_app::backend::{BackendError, Frame, RecorderBackend};
use recorder_app::config::VideoSettings;
use recorder_app::control::{Decision, RecordingMode};
use recorder_app::controller::{Controller, Phase, Request};
use recorder_app::remote_setup::{
    AfterStop, ConfirmedStart, SavedAudioMode, SavedSetup, SavedTarget, SetupAnswer, SetupChecks,
    SetupOptions, SetupStore, VideoQuality, initial_setup, mode_source, run_setup, same_target, start_confirmed,
    time_left,
};
use recorder_app::sources::{AudioOnlyMode, AudioSettings, ScreenRect, Source, SourceKind};
use recorder_interaction::{RegionCapture, RgbaLayer, Size};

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

struct FakeBackend {
    selected: Option<Source>,
    audio: AudioSettings,
    audio_at_start: Option<AudioSettings>,
    live_at_start: Option<bool>,
    /// The one-shot save-transcript flag, as `LibraryBackend` keeps it.
    transcript_once: bool,
    transcript_at_start: Option<bool>,
    fail_select: bool,
    fail_start: bool,
    calls: Vec<String>,
}

impl FakeBackend {
    fn new(selected: Option<Source>, audio: AudioSettings) -> Self {
        Self {
            selected,
            audio,
            audio_at_start: None,
            live_at_start: None,
            transcript_once: true,
            transcript_at_start: None,
            fail_select: false,
            fail_start: false,
            calls: Vec::new(),
        }
    }
}

impl RecorderBackend for FakeBackend {
    fn start(&mut self) -> Result<(), BackendError> {
        self.calls.push("start".into());
        self.audio_at_start = Some(self.audio);
        self.transcript_at_start = Some(std::mem::replace(&mut self.transcript_once, true));
        if self.fail_start {
            return Err(BackendError("capture failed".into()));
        }
        Ok(())
    }
    fn stop(&mut self) -> Result<(), BackendError> {
        self.calls.push("stop".into());
        Ok(())
    }
    fn pause(&mut self) -> Result<(), BackendError> {
        Ok(())
    }
    fn resume(&mut self) -> Result<(), BackendError> {
        Ok(())
    }
    fn screenshot(&mut self, _capture: RegionCapture<Vec<u8>>) -> Result<(), BackendError> {
        Ok(())
    }
    fn freeze(&mut self) -> Result<(), BackendError> {
        Ok(())
    }
    fn unfreeze(&mut self) -> Result<(), BackendError> {
        Ok(())
    }
    fn set_overlay(&mut self, _overlay: Option<Arc<RgbaLayer>>) {}
    fn latest_composed_frame(&mut self) -> Option<Frame> {
        None
    }
    fn select_source(&mut self, source: Source) -> Result<(), BackendError> {
        self.calls.push(format!("select:{}", source.name));
        if self.fail_select {
            return Err(BackendError("cannot select source".into()));
        }
        self.selected = Some(source);
        self.live_at_start = None;
        self.transcript_once = true;
        Ok(())
    }
    fn set_transcript_once(&mut self, save: bool) {
        self.calls.push(format!("transcript:save={save}"));
        self.transcript_once = save;
    }
    fn select_source_for_setup(&mut self, source: Source, live: bool) -> Result<(), BackendError> {
        self.calls.push(format!("select_setup:{}:live={live}", source.name));
        if self.fail_select {
            return Err(BackendError("cannot select source".into()));
        }
        self.selected = Some(source);
        self.live_at_start = Some(live);
        self.transcript_once = true;
        Ok(())
    }
    fn selected_source(&self) -> Option<&Source> {
        self.selected.as_ref()
    }
    fn set_audio_settings(&mut self, settings: AudioSettings) {
        self.audio = settings;
        self.calls.push(format!(
            "audio:mic={},app={},sys={}",
            settings.microphone, settings.application, settings.system
        ));
    }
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
fn start_confirmed_passes_save_transcript_once_and_plain_confirmation_keeps_saving() {
    let m1 = monitor(1, "Display 1", true, 1920);
    let configured = AudioSettings::default();
    let mut controller = Controller::new(FakeBackend::new(Some(m1.clone()), configured), Size::new(1920, 1080).unwrap());
    let mut after_stop = AfterStop::default();
    let mut warnings = Vec::new();

    let audio_only = Source::audio_only(AudioOnlyMode::Microphone);
    let decision = start_confirmed(
        &mut controller,
        ConfirmedStart { source: Some(audio_only.clone()), setup: None, live_transcription: true, save_transcript: false },
        "voice note",
        configured,
        &mut after_stop,
        &mut |w| warnings.push(w),
    );
    assert_eq!(decision, Decision::Approved);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(controller.backend().transcript_at_start, Some(false));
    assert_eq!(controller.backend().live_at_start, Some(true), "live captions stay a separate option");
    assert_eq!(
        controller.backend().calls,
        [format!("select_setup:{}:live=true", audio_only.name), "transcript:save=false".into(), "start".into()],
    );
    controller.handle(Request::ToggleRecording).unwrap();
    after_stop.restore(&mut controller);

    // A plain confirmation (no capture setup) keeps saving transcripts.
    let plain = ConfirmedStart::from_confirmation(None);
    assert!(plain.save_transcript && !plain.live_transcription && plain.setup.is_none());
    assert_eq!(
        start_confirmed(&mut controller, plain, "demo", configured, &mut after_stop, &mut |w| warnings.push(w)),
        Decision::Approved,
    );
    assert_eq!(controller.backend().transcript_at_start, Some(true));
    controller.handle(Request::ToggleRecording).unwrap();

    // A refused start never leaves the opt-out armed for a later hotkey start.
    controller.backend_mut().fail_start = true;
    let refused = start_confirmed(
        &mut controller,
        ConfirmedStart { source: Some(audio_only), setup: None, live_transcription: false, save_transcript: false },
        "voice note",
        configured,
        &mut after_stop,
        &mut |w| warnings.push(w),
    );
    assert!(matches!(refused, Decision::Failed(_)), "{refused:?}");
    assert!(controller.backend().transcript_once, "the next start saves a transcript again");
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
fn start_confirmed_applies_oneshot_settings_and_restores_after_stop() {
    let m1 = monitor(1, "Display 1", true, 1920);
    let w1 = window(7, "Firefox", 4242);
    let configured = AudioSettings { microphone: true, application: true, system: false };
    let oneshot = AudioSettings { microphone: false, application: true, system: false };

    let mut controller = Controller::new(FakeBackend::new(Some(m1.clone()), configured), Size::new(1920, 1080).unwrap());
    let mut after_stop = AfterStop::default();
    let mut warnings = Vec::new();

    let decision = start_confirmed(
        &mut controller,
        ConfirmedStart {
            source: Some(w1.clone()),
            setup: Some(SetupOptions { audio: oneshot, camera: true, quality: VideoQuality::Original }),
            live_transcription: true,
            save_transcript: true,
        },
        "record demo",
        configured,
        &mut after_stop,
        &mut |w| warnings.push(w),
    );

    assert_eq!(decision, Decision::Approved);
    assert!(warnings.is_empty());
    assert_eq!(controller.state().phase, Phase::Recording);
    assert!(controller.state().camera);
    assert_eq!(controller.backend().selected_source(), Some(&w1));
    assert_eq!(controller.backend().audio_at_start, Some(oneshot));
    assert_eq!(controller.backend().audio, configured, "configured audio restored immediately after start");
    assert_eq!(controller.backend().live_at_start, Some(true));
    assert_eq!(after_stop, AfterStop { source: Some(m1.clone()), camera: Some(false) });

    controller.handle(Request::ToggleRecording).unwrap();
    assert_eq!(controller.state().phase, Phase::Idle);
    after_stop.restore(&mut controller);
    assert_eq!(controller.backend().selected_source(), Some(&m1));
    assert!(!controller.state().camera);
    assert_eq!(after_stop, AfterStop::default());
}

#[test]
fn start_confirmed_restores_prior_source_and_audio_on_failure_and_warns() {
    let m1 = monitor(1, "Display 1", true, 1920);
    let w1 = window(7, "Firefox", 4242);
    let configured = AudioSettings { microphone: true, application: true, system: false };
    let oneshot = AudioSettings { microphone: false, application: false, system: true };

    let mut backend = FakeBackend::new(Some(m1.clone()), configured);
    backend.fail_start = true;
    let mut controller = Controller::new(backend, Size::new(1920, 1080).unwrap());
    let mut after_stop = AfterStop::default();
    let mut warnings = Vec::new();

    let decision = start_confirmed(
        &mut controller,
        ConfirmedStart {
            source: Some(w1.clone()),
            setup: Some(SetupOptions { audio: oneshot, camera: true, quality: VideoQuality::Original }),
            live_transcription: true,
            save_transcript: true,
        },
        "record demo",
        configured,
        &mut after_stop,
        &mut |w| warnings.push(w),
    );

    assert!(matches!(decision, Decision::Failed(ref msg) if msg.contains("capture failed")), "{decision:?}");
    assert_eq!(warnings.len(), 1);
    assert_eq!(controller.state().phase, Phase::Idle);
    assert!(!controller.state().camera);
    assert_eq!(controller.backend().selected_source(), Some(&m1));
    assert_eq!(controller.backend().audio, configured);
    assert_eq!(after_stop, AfterStop::default());

    // Selection failure before start also warns and leaves state untouched.
    let mut backend2 = FakeBackend::new(Some(m1.clone()), configured);
    backend2.fail_select = true;
    let mut controller2 = Controller::new(backend2, Size::new(1920, 1080).unwrap());
    let mut warnings2 = Vec::new();
    let decision2 = start_confirmed(
        &mut controller2,
        ConfirmedStart {
            source: Some(w1),
            setup: Some(SetupOptions { audio: oneshot, camera: true, quality: VideoQuality::Original }),
            live_transcription: false,
            save_transcript: true,
        },
        "record demo",
        configured,
        &mut after_stop,
        &mut |w| warnings2.push(w),
    );
    assert_eq!(decision2, Decision::Failed("cannot select source".into()));
    assert_eq!(warnings2.len(), 1);
    assert_eq!(controller2.backend().selected_source(), Some(&m1));
    assert_eq!(controller2.backend().audio, configured);
}

#[test]
fn start_confirmed_warns_on_camera_refusal_and_respects_keep_current_source() {
    let m1 = monitor(1, "Display 1", true, 1920);
    let m2 = monitor(2, "Display 2", false, 2560);
    let configured = AudioSettings::default();

    // Audio-only recording refuses camera toggle and emits a warning.
    let mut controller = Controller::new(FakeBackend::new(Some(m1.clone()), configured), Size::new(1920, 1080).unwrap());
    let mut after_stop = AfterStop::default();
    let mut warnings = Vec::new();
    let decision = start_confirmed(
        &mut controller,
        ConfirmedStart {
            source: Some(Source::audio_only(AudioOnlyMode::Microphone)),
            setup: Some(SetupOptions { audio: configured, camera: true, quality: VideoQuality::Original }),
            live_transcription: false,
            save_transcript: true,
        },
        "audio note",
        configured,
        &mut after_stop,
        &mut |w| warnings.push(w),
    );
    assert_eq!(decision, Decision::Approved);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("Camera overlay not changed"), "{warnings:?}");
    assert!(!controller.state().camera);
    controller.handle(Request::ToggleRecording).unwrap();
    after_stop.restore(&mut controller);
    assert_eq!(controller.backend().selected_source(), Some(&m1));

    // When camera was initially ON and remote setup turns it OFF, restore turns it back ON,
    // while keep_current_source keeps the newly selected source.
    controller.handle(Request::ToggleCamera).unwrap();
    assert!(controller.state().camera);
    warnings.clear();
    let decision = start_confirmed(
        &mut controller,
        ConfirmedStart {
            source: Some(m2.clone()),
            setup: Some(SetupOptions { audio: configured, camera: false, quality: VideoQuality::Original }),
            live_transcription: false,
            save_transcript: true,
        },
        "second demo",
        configured,
        &mut after_stop,
        &mut |w| warnings.push(w),
    );
    assert_eq!(decision, Decision::Approved);
    assert!(warnings.is_empty());
    assert!(!controller.state().camera);
    assert_eq!(controller.backend().selected_source(), Some(&m2));

    after_stop.keep_current_source();
    controller.handle(Request::ToggleRecording).unwrap();
    after_stop.restore(&mut controller);
    assert_eq!(controller.backend().selected_source(), Some(&m2), "kept current source");
    assert!(controller.state().camera, "restored prior camera state");
}
