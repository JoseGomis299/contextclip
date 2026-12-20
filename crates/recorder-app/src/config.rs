//! Shortcut, audio, video, and library configuration: a small TOML subset with the
//! documented defaults.
//!
//! ```toml
//! [shortcuts]
//! start_stop = "Ctrl+Alt+R"   # comments allowed
//!
//! [audio]
//! microphone = true           # default true
//! application_audio = true    # window targets: that app's audio; default true
//! system_audio = false        # monitor targets: everything playing; default false
//!
//! [video]
//! max_width = 1920            # optional cap in pixels (default: native capture width)
//! max_height = 1080           # optional cap in pixels (default: native capture height)
//! bitrate_kbps = 6000         # optional target bitrate in kbps (default: size-based)
//!
//! [library]
//! retention_days = 30         # optional: /rec prune only, never automatic
//! ```
//!
//! Anything left out keeps its default.

use std::fmt;
use std::num::NonZeroU32;
use std::path::Path;

use crate::hotkey::{Chord, ChordError};
use crate::sources::AudioSettings;

const AUDIO_KEYS: [&str; 3] = ["microphone", "application_audio", "system_audio"];
const VIDEO_KEYS: [&str; 3] = ["max_width", "max_height", "bitrate_kbps"];

pub const MIN_VIDEO_DIMENSION: u32 = 2;
pub const MAX_VIDEO_DIMENSION: u32 = 16_384;
pub const MIN_VIDEO_BITRATE_KBPS: u32 = 100;
pub const MAX_VIDEO_BITRATE_KBPS: u32 = 200_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoSettings {
    /// Optional upper bound on encoded video width in pixels; `None` keeps native width.
    pub max_width: Option<u32>,
    /// Optional upper bound on encoded video height in pixels; `None` keeps native height.
    pub max_height: Option<u32>,
    /// Optional target video bitrate in kilobits per second; `None` uses the size-based default.
    pub bitrate_kbps: Option<u32>,
}

impl VideoSettings {
    /// Target bitrate in bits per second, when configured.
    pub fn bitrate_bps(self) -> Option<u32> {
        self.bitrate_kbps.and_then(|kbps| kbps.checked_mul(1_000))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    None,
    Shortcuts,
    Audio,
    Video,
    Library,
    Mcp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    StartStop,
    PauseResume,
    Screenshot,
    FreezeCanvas,
    CursorTrail,
    InputOverlay,
    Camera,
    AudioOnly,
}

impl Action {
    pub const ALL: [Action; 8] = [
        Action::StartStop,
        Action::PauseResume,
        Action::Screenshot,
        Action::FreezeCanvas,
        Action::CursorTrail,
        Action::InputOverlay,
        Action::Camera,
        Action::AudioOnly,
    ];

    /// The config key.
    pub fn key(self) -> &'static str {
        match self {
            Action::StartStop => "start_stop",
            Action::PauseResume => "pause_resume",
            Action::Screenshot => "screenshot",
            Action::FreezeCanvas => "freeze_canvas",
            Action::CursorTrail => "cursor_trail",
            Action::InputOverlay => "input_overlay",
            Action::Camera => "camera",
            Action::AudioOnly => "audio_only",
        }
    }

    fn default_chord(self) -> &'static str {
        match self {
            Action::StartStop => "Ctrl+Alt+R",
            Action::PauseResume => "Ctrl+Alt+P",
            Action::Screenshot => "Ctrl+Alt+S",
            Action::FreezeCanvas => "Ctrl+Alt+D",
            Action::CursorTrail => "Ctrl+Alt+T",
            Action::InputOverlay => "Ctrl+Alt+K",
            Action::Camera => "Ctrl+Alt+C",
            Action::AudioOnly => "Ctrl+Alt+A",
        }
    }

    fn index(self) -> usize {
        Action::ALL.iter().position(|&action| action == self).unwrap_or(0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    shortcuts: [Chord; 8],
    audio: AudioSettings,
    video: VideoSettings,
    retention_days: Option<NonZeroU32>,
    unattended_annotated_capture: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    Io { path: String, message: String },
    Syntax { line: usize },
    OutsideSection { line: usize },
    UnknownSection { line: usize, name: String },
    UnknownAction { line: usize, name: String },
    Repeated { line: usize, action: Action },
    InvalidChord { line: usize, action: Action, error: ChordError },
    UnknownAudioSetting { line: usize, name: String },
    AudioSyntax { line: usize },
    InvalidSwitch { line: usize, name: &'static str },
    UnknownVideoSetting { line: usize, name: String },
    VideoSyntax { line: usize },
    InvalidVideoValue { line: usize, name: &'static str, min: u32, max: u32 },
    UnknownLibrarySetting { line: usize, name: String },
    LibrarySyntax { line: usize },
    InvalidRetentionDays { line: usize },
    UnknownMcpSetting { line: usize, name: String },
    McpSyntax { line: usize },
    RepeatedSetting { line: usize, name: &'static str },
    Conflict { chord: String, first: Action, second: Action },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => write!(f, "cannot read config {path}: {message}"),
            Self::Syntax { line } => write!(f, "config line {line}: expected action = \"Modifier+Key\""),
            Self::OutsideSection { line } => {
                write!(f, "config line {line}: settings must be inside a [shortcuts], [audio], [video], [library] or [mcp] section")
            }
            Self::UnknownSection { line, name } => {
                write!(f, "config line {line}: unknown section [{name}] (expected [shortcuts], [audio], [video], [library] or [mcp])")
            }
            Self::UnknownAudioSetting { line, name } => write!(
                f,
                "config line {line}: unknown audio setting `{name}` (expected microphone, application_audio or system_audio)"
            ),
            Self::AudioSyntax { line } => write!(f, "config line {line}: expected setting = true or false"),
            Self::InvalidSwitch { line, name } => write!(f, "config line {line}: {name} expects true or false"),
            Self::UnknownVideoSetting { line, name } => write!(
                f,
                "config line {line}: unknown video setting `{name}` (expected max_width, max_height or bitrate_kbps)"
            ),
            Self::VideoSyntax { line } => write!(f, "config line {line}: expected setting = integer"),
            Self::InvalidVideoValue { line, name, min, max } => {
                write!(f, "config line {line}: {name} expects an integer from {min} to {max}")
            }
            Self::UnknownLibrarySetting { line, name } => {
                write!(f, "config line {line}: unknown library setting `{name}` (expected retention_days)")
            }
            Self::LibrarySyntax { line } => write!(f, "config line {line}: expected retention_days = integer"),
            Self::InvalidRetentionDays { line } => {
                write!(f, "config line {line}: retention_days expects a positive integer in days")
            }
            Self::UnknownMcpSetting { line, name } => write!(
                f,
                "config line {line}: unknown MCP setting `{name}` (expected unattended_annotated_capture)"
            ),
            Self::McpSyntax { line } => write!(f, "config line {line}: expected unattended_annotated_capture = true or false"),
            Self::RepeatedSetting { line, name } => write!(f, "config line {line}: {name} is set twice"),
            Self::UnknownAction { line, name } => write!(
                f,
                "config line {line}: unknown action `{name}` (expected start_stop, pause_resume, screenshot, freeze_canvas, cursor_trail, input_overlay, camera or audio_only)"
            ),
            Self::Repeated { line, action } => write!(f, "config line {line}: {} is set twice", action.key()),
            Self::InvalidChord { line, action, error } => {
                write!(f, "config line {line}: invalid shortcut for {}: {error}", action.key())
            }
            Self::Conflict { chord, first, second } => {
                write!(f, "shortcut {chord} is assigned to both {} and {}", first.key(), second.key())
            }
        }
    }
}

impl std::error::Error for ConfigError {}

impl Default for Config {
    fn default() -> Self {
        Self {
            shortcuts: Action::ALL.map(|action| action.default_chord().parse().expect("valid default")),
            audio: AudioSettings::default(),
            video: VideoSettings::default(),
            retention_days: None,
            unattended_annotated_capture: false,
        }
    }
}

impl Config {
    pub fn shortcut(&self, action: Action) -> &Chord {
        &self.shortcuts[action.index()]
    }

    pub fn audio(&self) -> AudioSettings {
        self.audio
    }

    pub fn video(&self) -> VideoSettings {
        self.video
    }

    /// When absent, no recording is eligible for retention pruning.
    pub fn retention_days(&self) -> Option<NonZeroU32> {
        self.retention_days
    }

    /// A local opt-in to start annotated captures without prompting.
    pub(crate) fn unattended_annotated_capture(&self) -> bool {
        self.unattended_annotated_capture
    }

    /// Reads the file at `path`; a missing file means the defaults.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(ConfigError::Io { path: path.display().to_string(), message: error.to_string() }),
        }
    }

    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut config = Self::default();
        let mut set = [false; 8];
        let mut audio_set = [false; 3];
        let mut video_set = [false; 3];
        let mut mcp_set = false;
        let mut section = Section::None;
        for (index, raw) in text.lines().enumerate() {
            let line = index + 1;
            let content = strip_comment(raw).trim();
            if content.is_empty() {
                continue;
            }
            if let Some(name) = content.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
                section = match name.trim() {
                    "shortcuts" => Section::Shortcuts,
                    "audio" => Section::Audio,
                    "video" => Section::Video,
                    "library" => Section::Library,
                    "mcp" => Section::Mcp,
                    other => return Err(ConfigError::UnknownSection { line, name: other.into() }),
                };
                continue;
            }
            match section {
                Section::None => return Err(ConfigError::OutsideSection { line }),
                Section::Audio => {
                    config.parse_audio(line, content, &mut audio_set)?;
                    continue;
                }
                Section::Video => {
                    config.parse_video(line, content, &mut video_set)?;
                    continue;
                }
                Section::Library => {
                    let (name, value) = content.split_once('=').ok_or(ConfigError::LibrarySyntax { line })?;
                    if name.trim() != "retention_days" {
                        return Err(ConfigError::UnknownLibrarySetting { line, name: name.trim().into() });
                    }
                    if config.retention_days.is_some() {
                        return Err(ConfigError::RepeatedSetting { line, name: "retention_days" });
                    }
                    let value = value.trim();
                    config.retention_days = Some(
                        value.parse::<NonZeroU32>().ok()
                            .filter(|_| value.bytes().all(|b| b.is_ascii_digit()))
                            .ok_or(ConfigError::InvalidRetentionDays { line })?,
                    );
                    continue;
                }
                Section::Mcp => {
                    const NAME: &str = "unattended_annotated_capture";
                    let (name, value) = content.split_once('=').ok_or(ConfigError::McpSyntax { line })?;
                    if name.trim() != NAME {
                        return Err(ConfigError::UnknownMcpSetting { line, name: name.trim().into() });
                    }
                    if mcp_set {
                        return Err(ConfigError::RepeatedSetting { line, name: NAME });
                    }
                    config.unattended_annotated_capture = match value.trim() {
                        "true" => true,
                        "false" => false,
                        _ => return Err(ConfigError::InvalidSwitch { line, name: NAME }),
                    };
                    mcp_set = true;
                    continue;
                }
                Section::Shortcuts => {}
            }
            let (name, value) = content.split_once('=').ok_or(ConfigError::Syntax { line })?;
            let (name, value) = (name.trim(), value.trim());
            let value = value
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .filter(|inner| !inner.contains('"'))
                .ok_or(ConfigError::Syntax { line })?;
            let action = Action::ALL
                .into_iter()
                .find(|action| action.key() == name)
                .ok_or_else(|| ConfigError::UnknownAction { line, name: name.into() })?;
            if std::mem::replace(&mut set[action.index()], true) {
                return Err(ConfigError::Repeated { line, action });
            }
            config.shortcuts[action.index()] =
                value.parse().map_err(|error| ConfigError::InvalidChord { line, action, error })?;
        }
        config.check_conflicts()?;
        Ok(config)
    }

    fn parse_audio(&mut self, line: usize, content: &str, set: &mut [bool; 3]) -> Result<(), ConfigError> {
        let (name, value) = content.split_once('=').ok_or(ConfigError::AudioSyntax { line })?;
        let name = name.trim();
        let index = AUDIO_KEYS
            .iter()
            .position(|key| *key == name)
            .ok_or_else(|| ConfigError::UnknownAudioSetting { line, name: name.into() })?;
        let name = AUDIO_KEYS[index];
        let on = match value.trim() {
            "true" => true,
            "false" => false,
            _ => return Err(ConfigError::InvalidSwitch { line, name }),
        };
        if std::mem::replace(&mut set[index], true) {
            return Err(ConfigError::RepeatedSetting { line, name });
        }
        let switch = match index {
            0 => &mut self.audio.microphone,
            1 => &mut self.audio.application,
            _ => &mut self.audio.system,
        };
        *switch = on;
        Ok(())
    }

    fn parse_video(&mut self, line: usize, content: &str, set: &mut [bool; 3]) -> Result<(), ConfigError> {
        let (name, value) = content.split_once('=').ok_or(ConfigError::VideoSyntax { line })?;
        let name = name.trim();
        let index = VIDEO_KEYS
            .iter()
            .position(|key| *key == name)
            .ok_or_else(|| ConfigError::UnknownVideoSetting { line, name: name.into() })?;
        let name = VIDEO_KEYS[index];
        let (min, max) = match index {
            0 | 1 => (MIN_VIDEO_DIMENSION, MAX_VIDEO_DIMENSION),
            _ => (MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS),
        };
        let raw = value.trim();
        let parsed = (!raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()))
            .then(|| raw.parse::<u32>().ok())
            .flatten()
            .filter(|v| (min..=max).contains(v))
            .ok_or(ConfigError::InvalidVideoValue { line, name, min, max })?;
        if std::mem::replace(&mut set[index], true) {
            return Err(ConfigError::RepeatedSetting { line, name });
        }
        match index {
            0 => self.video.max_width = Some(parsed),
            1 => self.video.max_height = Some(parsed),
            _ => self.video.bitrate_kbps = Some(parsed),
        }
        Ok(())
    }

    fn check_conflicts(&self) -> Result<(), ConfigError> {
        for (i, first) in Action::ALL.into_iter().enumerate() {
            for second in Action::ALL.into_iter().skip(i + 1) {
                if self.shortcut(first) == self.shortcut(second) {
                    return Err(ConfigError::Conflict { chord: self.shortcut(first).to_string(), first, second });
                }
            }
        }
        Ok(())
    }
}

/// Drops a `#` comment that is not inside a quoted value.
fn strip_comment(line: &str) -> &str {
    let mut quoted = false;
    for (index, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '#' if !quoted => return &line[..index],
            _ => {}
        }
    }
    line
}
