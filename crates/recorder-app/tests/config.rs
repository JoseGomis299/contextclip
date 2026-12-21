use recorder_app::config::{Action, Config, ConfigError, VideoSettings};
use recorder_app::hotkey::{Chord, ChordError};
use recorder_app::sources::AudioSettings;

#[test]
fn chords_parse_modifiers_and_key_case_insensitively() {
    let chord: Chord = "ctrl+ALT+r".parse().unwrap();
    assert_eq!(chord.to_string(), "Ctrl+Alt+R");
    // MOD_ALT | MOD_CONTROL, virtual key 'R'.
    assert_eq!(chord.win32_modifiers(), 0x1 | 0x2);
    assert_eq!(chord.virtual_key(), u32::from(b'R'));

    let chord: Chord = "Win + Shift + F12".parse().unwrap();
    assert_eq!(chord.to_string(), "Shift+Win+F12");
    assert_eq!(chord.win32_modifiers(), 0x4 | 0x8);
    assert_eq!(chord.virtual_key(), 0x7B);

    let chord: Chord = "Control+5".parse().unwrap();
    assert_eq!(chord.virtual_key(), u32::from(b'5'));
}

#[test]
fn chords_reject_malformed_text() {
    assert_eq!("".parse::<Chord>(), Err(ChordError::Empty));
    assert_eq!("R".parse::<Chord>(), Err(ChordError::NoModifier));
    assert_eq!("Ctrl+Alt".parse::<Chord>(), Err(ChordError::NoKey));
    assert_eq!("Ctrl+R+S".parse::<Chord>(), Err(ChordError::SecondKey("S".into())));
    assert_eq!("Ctrl+Ctrl+R".parse::<Chord>(), Err(ChordError::RepeatedModifier("Ctrl".into())));
    assert_eq!("Ctrl+Banana".parse::<Chord>(), Err(ChordError::UnknownKey("Banana".into())));
    assert_eq!("Ctrl++R".parse::<Chord>(), Err(ChordError::Empty));
}

#[test]
fn defaults_are_the_documented_shortcuts() {
    let config = Config::default();
    let shown: Vec<_> = Action::ALL.iter().map(|&action| config.shortcut(action).to_string()).collect();
    assert_eq!(
        shown,
        ["Ctrl+Alt+R", "Ctrl+Alt+P", "Ctrl+Alt+S", "Ctrl+Alt+D", "Ctrl+Alt+T", "Ctrl+Alt+K", "Ctrl+Alt+C", "Ctrl+Alt+A"]
    );
}

#[test]
fn config_overrides_some_shortcuts_and_keeps_other_defaults() {
    let text = "# my shortcuts\n\n[shortcuts]\nstart_stop = \"Ctrl+Shift+F9\"  # record\nscreenshot=\"Alt+F8\"\n";
    let config = Config::parse(text).unwrap();
    assert_eq!(config.shortcut(Action::StartStop).to_string(), "Ctrl+Shift+F9");
    assert_eq!(config.shortcut(Action::Screenshot).to_string(), "Alt+F8");
    assert_eq!(config.shortcut(Action::PauseResume).to_string(), "Ctrl+Alt+P");
    assert_eq!(Config::parse("").unwrap(), Config::default());
}

#[test]
fn legacy_unattended_setting_is_ignored_without_losing_other_preferences() {
    let preferences = "[audio]\nmicrophone = false\n[video]\nmax_width = 1280\n[library]\nretention_days = 7\n";
    let expected = Config::parse(preferences).unwrap();
    assert!(!expected.audio().microphone);
    assert_eq!(expected.video().max_width, Some(1280));
    assert_eq!(expected.retention_days().unwrap().get(), 7);

    for legacy in [
        "unattended_annotated_capture = false\n",
        "unattended_annotated_capture = true\n",
        "unattended_annotated_capture = 1\n",
        "unattended_annotated_capture = true\nunattended_annotated_capture = false\n",
    ] {
        let config = format!("[mcp]\n{legacy}{preferences}");
        assert_eq!(Config::parse(&config).unwrap(), expected, "legacy entry: {legacy}");
    }
}

#[test]
fn config_errors_name_the_line_and_problem() {
    let error = Config::parse("[shortcuts]\nzoom = \"Ctrl+Alt+Z\"\n").unwrap_err();
    assert_eq!(error, ConfigError::UnknownAction { line: 2, name: "zoom".into() });
    assert_eq!(
        error.to_string(),
        "config line 2: unknown action `zoom` (expected start_stop, pause_resume, screenshot, freeze_canvas, cursor_trail, input_overlay, camera or audio_only)"
    );

    let error = Config::parse("[shortcuts]\npause_resume = \"Ctrl+Alt\"\n").unwrap_err();
    assert_eq!(error.to_string(), "config line 2: invalid shortcut for pause_resume: no key after the modifiers");

    assert_eq!(
        Config::parse("start_stop = \"Ctrl+Alt+R\"\n").unwrap_err().to_string(),
        "config line 1: settings must be inside a [shortcuts], [audio], [video], [library] or [mcp] section"
    );
    assert_eq!(
        Config::parse("[colours]\n").unwrap_err().to_string(),
        "config line 1: unknown section [colours] (expected [shortcuts], [audio], [video], [library] or [mcp])"
    );
    assert_eq!(
        Config::parse("[shortcuts]\nstart_stop = Ctrl+Alt+R\n").unwrap_err().to_string(),
        "config line 2: expected action = \"Modifier+Key\""
    );
    assert_eq!(
        Config::parse("[shortcuts]\nscreenshot = \"Alt+F8\"\nscreenshot = \"Alt+F9\"\n").unwrap_err().to_string(),
        "config line 3: screenshot is set twice"
    );
}

#[test]
fn two_actions_on_one_chord_is_a_conflict() {
    let error = Config::parse("[shortcuts]\ncursor_trail = \"alt+ctrl+r\"\n").unwrap_err();
    assert_eq!(error, ConfigError::Conflict { chord: "Ctrl+Alt+R".into(), first: Action::StartStop, second: Action::CursorTrail });
    assert_eq!(error.to_string(), "shortcut Ctrl+Alt+R is assigned to both start_stop and cursor_trail");
}

#[test]
fn audio_defaults_are_microphone_and_application_on_system_off() {
    assert_eq!(Config::default().audio(), AudioSettings { microphone: true, application: true, system: false });
    assert_eq!(Config::parse("[shortcuts]\nscreenshot = \"Alt+F8\"\n").unwrap().audio(), AudioSettings::default());
}

#[test]
fn audio_section_switches_sources_and_keeps_other_defaults() {
    let text = "[audio]\nsystem_audio = true # monitors only\nmicrophone = false\n\n[shortcuts]\nscreenshot = \"Alt+F8\"\n";
    let config = Config::parse(text).unwrap();
    assert_eq!(config.audio(), AudioSettings { microphone: false, application: true, system: true });
    assert_eq!(config.shortcut(Action::Screenshot).to_string(), "Alt+F8");
    let config = Config::parse("[audio]\napplication_audio = false\n").unwrap();
    assert_eq!(config.audio(), AudioSettings { microphone: true, application: false, system: false });
}

#[test]
fn audio_errors_name_the_line_and_problem() {
    assert_eq!(
        Config::parse("[audio]\nmicrophone = \"yes\"\n").unwrap_err().to_string(),
        "config line 2: microphone expects true or false"
    );
    assert_eq!(
        Config::parse("[audio]\nspeakers = true\n").unwrap_err().to_string(),
        "config line 2: unknown audio setting `speakers` (expected microphone, application_audio or system_audio)"
    );
    assert_eq!(
        Config::parse("[audio]\nmicrophone = true\nmicrophone = false\n").unwrap_err().to_string(),
        "config line 3: microphone is set twice"
    );
    assert_eq!(Config::parse("[audio]\nmicrophone\n").unwrap_err().to_string(), "config line 2: expected setting = true or false");
}

#[test]
fn missing_config_file_means_defaults() {
    let dir = std::env::temp_dir().join(format!("recorder-app-config-{}", std::process::id()));
    let missing = dir.join("absent.toml");
    assert_eq!(Config::load(&missing).unwrap(), Config::default());
}

#[test]
fn library_retention_is_opt_in_and_accepts_only_positive_integer_days() {
    assert_eq!(Config::parse("[library]\n").unwrap(), Config::default());
    let enabled = Config::parse("[library]\nretention_days = 30 # opt in\n").unwrap();
    assert_eq!(enabled.retention_days().map(|days| days.get()), Some(30));
    assert_eq!(Config::default().retention_days(), None);
    for value in ["0", "-1", "1.5", "\"30\"", "true", "4294967296"] {
        let config = format!("[library]\nretention_days = {value}\n");
        assert_eq!(
            Config::parse(&config).unwrap_err().to_string(),
            "config line 2: retention_days expects a positive integer in days"
        );
    }
    assert!(Config::parse("[library]\nretention_days = 1\n").is_ok());
    assert_eq!(
        Config::parse("[library]\nretention_days = 1\nretention_days = 2\n").unwrap_err().to_string(),
        "config line 3: retention_days is set twice"
    );
    assert_eq!(
        Config::parse("[library]\nroot = \"other\"\n").unwrap_err().to_string(),
        "config line 2: unknown library setting `root` (expected retention_days)"
    );
}

#[test]
fn video_defaults_are_uncapped_and_backward_compatible_with_legacy_configs() {
    assert_eq!(Config::default().video(), VideoSettings { max_width: None, max_height: None, bitrate_kbps: None });
    assert_eq!(Config::default().video().bitrate_bps(), None);
    let legacy = "[shortcuts]\nscreenshot = \"Alt+F8\"\n\n[audio]\nmicrophone = false\n";
    let parsed = Config::parse(legacy).unwrap();
    assert_eq!(parsed.video(), VideoSettings::default());
}

#[test]
fn video_section_parses_resolution_caps_and_bitrate_independently() {
    let text = "[video]\nmax_width = 1920 # 1080p cap\nmax_height = 1080\nbitrate_kbps = 6000\n";
    let config = Config::parse(text).unwrap();
    assert_eq!(
        config.video(),
        VideoSettings { max_width: Some(1920), max_height: Some(1080), bitrate_kbps: Some(6000) }
    );
    assert_eq!(config.video().bitrate_bps(), Some(6_000_000));

    let height_only = Config::parse("[video]\nmax_height = 720\n").unwrap();
    assert_eq!(height_only.video(), VideoSettings { max_width: None, max_height: Some(720), bitrate_kbps: None });
}

#[test]
fn video_errors_reject_invalid_bounds_syntax_unknown_keys_and_duplicates() {
    assert_eq!(
        Config::parse("[video]\nmax_width = 0\n").unwrap_err().to_string(),
        "config line 2: max_width expects an integer from 2 to 16384"
    );
    assert_eq!(
        Config::parse("[video]\nmax_width = 1\n").unwrap_err().to_string(),
        "config line 2: max_width expects an integer from 2 to 16384"
    );
    assert_eq!(
        Config::parse("[video]\nmax_height = 99999\n").unwrap_err().to_string(),
        "config line 2: max_height expects an integer from 2 to 16384"
    );
    assert_eq!(
        Config::parse("[video]\nbitrate_kbps = 0\n").unwrap_err().to_string(),
        "config line 2: bitrate_kbps expects an integer from 100 to 200000"
    );
    assert_eq!(
        Config::parse("[video]\nbitrate_kbps = 50\n").unwrap_err().to_string(),
        "config line 2: bitrate_kbps expects an integer from 100 to 200000"
    );
    assert_eq!(
        Config::parse("[video]\nbitrate_kbps = 250000\n").unwrap_err().to_string(),
        "config line 2: bitrate_kbps expects an integer from 100 to 200000"
    );
    assert_eq!(
        Config::parse("[video]\nmax_width = \"1920\"\n").unwrap_err().to_string(),
        "config line 2: max_width expects an integer from 2 to 16384"
    );
    assert_eq!(
        Config::parse("[video]\ncodec = \"h265\"\n").unwrap_err().to_string(),
        "config line 2: unknown video setting `codec` (expected max_width, max_height or bitrate_kbps)"
    );
    assert_eq!(
        Config::parse("[video]\nmax_width = 1280\nmax_width = 1920\n").unwrap_err().to_string(),
        "config line 3: max_width is set twice"
    );
    assert_eq!(
        Config::parse("[video]\nmax_width\n").unwrap_err().to_string(),
        "config line 2: expected setting = integer"
    );
}
