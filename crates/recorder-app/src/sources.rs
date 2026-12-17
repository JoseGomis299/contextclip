//! What to record and which audio goes with it (S1, S5).
//!
//! A window target records that application's audio (its process tree) and
//! never the global mix in its place; a monitor target records the system
//! mix only when the user enabled it. The microphone is independent.

use recorder_audio::{AudioError, AudioSource, CaptureSource};

/// A rectangle on the virtual desktop, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl ScreenRect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        let inside = |v: i32, origin: i32, len: u32| (0..i64::from(len)).contains(&(i64::from(v) - i64::from(origin)));
        inside(x, self.x, self.width) && inside(y, self.y, self.height)
    }
}

/// Which audio sources to record in audio-only mode (no screen capture).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioOnlyMode {
    Microphone,
    MicrophoneAndSystem,
    System,
}

impl AudioOnlyMode {
    pub const ALL: [Self; 3] = [Self::Microphone, Self::MicrophoneAndSystem, Self::System];

    fn handle(self) -> isize {
        match self {
            Self::Microphone => -1,
            Self::MicrophoneAndSystem => -2,
            Self::System => -3,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Microphone => "Audio only (microphone)",
            Self::MicrophoneAndSystem => "Audio only (microphone + system)",
            Self::System => "Audio only (system)",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Monitor { primary: bool },
    /// `process_id` owns the window; its process tree is the application audio.
    Window { process_id: u32, process_name: Option<String> },
    /// Audio-only capture without any screen/video track.
    AudioOnly { mode: AudioOnlyMode },
}

/// A recordable window or monitor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    /// `HWND` or `HMONITOR` value.
    pub handle: isize,
    /// Window title or monitor name.
    pub name: String,
    pub kind: SourceKind,
    /// Where the source is on screen, as last seen.
    pub bounds: ScreenRect,
}

impl Source {
    /// Constructs a selectable audio-only recording source.
    pub fn audio_only(mode: AudioOnlyMode) -> Self {
        Self {
            handle: mode.handle(),
            name: mode.name().to_owned(),
            kind: SourceKind::AudioOnly { mode },
            bounds: ScreenRect { x: 0, y: 0, width: 0, height: 0 },
        }
    }

    pub fn is_audio_only(&self) -> bool {
        matches!(self.kind, SourceKind::AudioOnly { .. })
    }

    /// The recording title.
    pub fn title(&self) -> String {
        self.name.clone()
    }

    /// The source menu entry.
    pub fn label(&self) -> String {
        match &self.kind {
            SourceKind::Window { process_name: Some(process), .. } => format!("{} ({process})", self.name),
            SourceKind::Window { process_name: None, .. } => self.name.clone(),
            SourceKind::Monitor { primary } => {
                let size = format!("{}x{}", self.bounds.width, self.bounds.height);
                if *primary { format!("{} ({size}, primary)", self.name) } else { format!("{} ({size})", self.name) }
            }
            SourceKind::AudioOnly { .. } => self.name.clone(),
        }
    }

    /// The library's human-readable `source` field.
    pub fn description(&self) -> String {
        match &self.kind {
            SourceKind::Window { process_id, process_name } => {
                let process = process_name.as_deref().unwrap_or("unknown process");
                format!("window \"{}\" ({process}, pid {process_id})", self.name)
            }
            SourceKind::Monitor { .. } => {
                format!("monitor \"{}\" ({}x{})", self.name, self.bounds.width, self.bounds.height)
            }
            SourceKind::AudioOnly { mode } => match mode {
                AudioOnlyMode::Microphone => "audio only (microphone)".into(),
                AudioOnlyMode::MicrophoneAndSystem => "audio only (microphone + system)".into(),
                AudioOnlyMode::System => "audio only (system)".into(),
            },
        }
    }
}

/// Audio switches from the config file's `[audio]` section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioSettings {
    pub microphone: bool,
    /// Audio of a recorded window's process tree.
    pub application: bool,
    /// Everything playing, for monitor recordings only.
    pub system: bool,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self { microphone: true, application: true, system: false }
    }
}

/// The audio sources to capture for `source`.
pub fn audio_plan(source: &Source, settings: &AudioSettings) -> Vec<CaptureSource> {
    if let SourceKind::AudioOnly { mode } = source.kind {
        return match mode {
            AudioOnlyMode::Microphone => vec![CaptureSource::Microphone],
            AudioOnlyMode::MicrophoneAndSystem => vec![CaptureSource::Microphone, CaptureSource::SystemMix],
            AudioOnlyMode::System => vec![CaptureSource::SystemMix],
        };
    }
    let mut plan = Vec::new();
    if settings.microphone {
        plan.push(CaptureSource::Microphone);
    }
    match source.kind {
        SourceKind::Window { process_id, .. } if settings.application => {
            plan.push(CaptureSource::Application { process_id })
        }
        SourceKind::Monitor { .. } if settings.system => plan.push(CaptureSource::SystemMix),
        _ => {}
    }
    plan
}

fn source_name(source: AudioSource) -> &'static str {
    match source {
        AudioSource::Microphone => "Microphone",
        AudioSource::Application => "Application audio",
        AudioSource::System => "System audio",
    }
}

/// After audio capture failed to start with `error`, the plan to retry with
/// and the notice for the user. Only the failing source is dropped; nothing
/// is ever substituted for it. An error naming no source drops all audio.
pub fn plan_after_audio_error(plan: &[CaptureSource], error: &AudioError) -> (Vec<CaptureSource>, String) {
    let failed = match error {
        AudioError::Unsupported { .. } => Some(AudioSource::Application),
        AudioError::NoDevice(source) | AudioError::DeviceLost(source) => Some(*source),
        _ => None,
    };
    match failed {
        Some(failed) if plan.iter().any(|s| s.audio_source() == failed) => {
            let next = plan.iter().copied().filter(|s| s.audio_source() != failed).collect();
            (next, format!("{} is not available ({error}); recording without it.", source_name(failed)))
        }
        _ => (Vec::new(), format!("Audio capture failed ({error}); recording video without audio.")),
    }
}

/// The library's label for an audio crate source.
pub fn library_source(source: AudioSource) -> recorder_library::AudioSource {
    match source {
        AudioSource::Microphone => recorder_library::AudioSource::Microphone,
        AudioSource::Application => recorder_library::AudioSource::Application,
        AudioSource::System => recorder_library::AudioSource::System,
    }
}
