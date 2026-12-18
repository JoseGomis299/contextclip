use recorder_app::sources::{AudioSettings, ScreenRect, Source, SourceKind, audio_plan, plan_after_audio_error};
use recorder_audio::{AudioError, AudioSource, CaptureSource};

fn window() -> Source {
    Source {
        handle: 0x1234,
        name: "Bug report - Mozilla Firefox".into(),
        kind: SourceKind::Window { process_id: 4242, process_name: Some("firefox.exe".into()) },
        bounds: ScreenRect { x: -1500, y: 100, width: 1200, height: 800 },
    }
}

fn monitor() -> Source {
    Source {
        handle: 0x77,
        name: "Monitor 2".into(),
        kind: SourceKind::Monitor { primary: false },
        bounds: ScreenRect { x: 2560, y: 0, width: 1920, height: 1080 },
    }
}

#[test]
fn defaults_record_microphone_and_application_audio_but_not_the_system_mix() {
    let settings = AudioSettings::default();
    assert_eq!(settings, AudioSettings { microphone: true, application: true, system: false });
    assert_eq!(
        audio_plan(&window(), &settings),
        [CaptureSource::Microphone, CaptureSource::Application { process_id: 4242 }]
    );
    // A monitor never gets application audio, and the system mix stays off.
    assert_eq!(audio_plan(&monitor(), &settings), [CaptureSource::Microphone]);
}

#[test]
fn system_mix_is_recorded_only_for_monitors_and_only_when_enabled() {
    let all = AudioSettings { microphone: true, application: true, system: true };
    assert_eq!(audio_plan(&monitor(), &all), [CaptureSource::Microphone, CaptureSource::SystemMix]);
    // A window target never falls back to the global mix.
    assert_eq!(
        audio_plan(&window(), &all),
        [CaptureSource::Microphone, CaptureSource::Application { process_id: 4242 }]
    );
    let none = AudioSettings { microphone: false, application: false, system: false };
    assert!(audio_plan(&window(), &none).is_empty());
    assert!(audio_plan(&monitor(), &none).is_empty());
}

#[test]
fn unsupported_application_audio_is_dropped_with_a_notice_and_never_replaced() {
    let plan = [CaptureSource::Microphone, CaptureSource::Application { process_id: 4242 }];
    let error = AudioError::Unsupported { feature: "process-tree loopback capture", required_build: 20_348, current_build: 19_045 };
    let (next, notice) = plan_after_audio_error(&plan, &error);
    assert_eq!(next, [CaptureSource::Microphone]);
    assert_eq!(
        notice,
        "Application audio is not available (process-tree loopback capture requires Windows build 20348 or later \
         (this is build 19045)); recording without it."
    );
}

#[test]
fn a_missing_device_drops_only_that_source() {
    let plan = [CaptureSource::Microphone, CaptureSource::SystemMix];
    let (next, notice) = plan_after_audio_error(&plan, &AudioError::NoDevice(AudioSource::Microphone));
    assert_eq!(next, [CaptureSource::SystemMix]);
    assert_eq!(notice, "Microphone is not available (no audio device for Microphone); recording without it.");
}

#[test]
fn any_other_audio_failure_records_video_without_audio() {
    let plan = [CaptureSource::Microphone];
    let error = AudioError::Os { context: "IAudioClient::Initialize", code: 0x8889_0008_u32 as i32, message: "bad".into() };
    let (next, notice) = plan_after_audio_error(&plan, &error);
    assert!(next.is_empty());
    assert_eq!(
        notice,
        "Audio capture failed (IAudioClient::Initialize failed (0x88890008): bad); recording video without audio."
    );
}

#[test]
fn sources_name_the_recording_and_describe_the_target() {
    assert_eq!(window().title(), "Bug report - Mozilla Firefox");
    assert_eq!(window().label(), "Bug report - Mozilla Firefox (firefox.exe)");
    assert_eq!(window().description(), "window \"Bug report - Mozilla Firefox\" (firefox.exe, pid 4242)");
    assert_eq!(monitor().title(), "Monitor 2");
    assert_eq!(monitor().label(), "Monitor 2 (1920x1080)");
    assert_eq!(monitor().description(), "monitor \"Monitor 2\" (1920x1080)");
    let mut primary = monitor();
    primary.kind = SourceKind::Monitor { primary: true };
    assert_eq!(primary.label(), "Monitor 2 (1920x1080, primary)");
}

#[test]
fn audio_sources_map_to_the_library_labels() {
    use recorder_app::sources::library_source;
    assert_eq!(library_source(AudioSource::Microphone), recorder_library::AudioSource::Microphone);
    assert_eq!(library_source(AudioSource::Application), recorder_library::AudioSource::Application);
    assert_eq!(library_source(AudioSource::System), recorder_library::AudioSource::System);
}

#[test]
fn audio_only_sources_plan_exact_chosen_tracks_and_ignore_screen_settings() {
    use recorder_app::sources::AudioOnlyMode;
    use recorder_audio::CaptureSource;

    let muted_settings = AudioSettings { microphone: false, application: false, system: false };
    let mic = Source::audio_only(AudioOnlyMode::Microphone);
    let both = Source::audio_only(AudioOnlyMode::MicrophoneAndSystem);
    let sys = Source::audio_only(AudioOnlyMode::System);

    assert!(mic.is_audio_only() && both.is_audio_only() && sys.is_audio_only());
    assert_ne!(mic.handle, both.handle);
    assert_ne!(both.handle, sys.handle);
    assert_eq!(audio_plan(&mic, &muted_settings), vec![CaptureSource::Microphone]);
    assert_eq!(audio_plan(&both, &muted_settings), vec![CaptureSource::Microphone, CaptureSource::SystemMix]);
    assert_eq!(audio_plan(&sys, &muted_settings), vec![CaptureSource::SystemMix]);
    assert_eq!(mic.description(), "audio only (microphone)");
    assert_eq!(both.description(), "audio only (microphone + system)");
    assert_eq!(sys.description(), "audio only (system)");
}
