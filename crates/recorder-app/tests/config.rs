use recorder_app::config::{Action, Config, ConfigError};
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
        "config line 1: settings must be inside a [shortcuts] or [audio] section"
    );
    assert_eq!(
        Config::parse("[colours]\n").unwrap_err().to_string(),
        "config line 1: unknown section [colours] (expected [shortcuts] or [audio])"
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
