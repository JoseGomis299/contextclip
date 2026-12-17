//! Platform-free decisions behind a recording requested over the control
//! pipe (`win::App::remote_start`): where the capture setup opens and what it
//! remembers across restarts, re-validating the choice after the dialog, and
//! applying one-shot settings that are put back once the recording stops.
//! The Win32 side only shows the dialogs and enumerates the desktop.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::backend::RecorderBackend;
use crate::config::VideoSettings;
use crate::control::{Decision, RecordingMode};
use crate::controller::{Controller, Phase, Refusal, Request};
use crate::sources::{AudioOnlyMode, AudioSettings, Source, SourceKind};

/// Schema version of `setup.json`.
pub const SETUP_VERSION: u32 = 1;

/// One-shot resolution choice in Capture setup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoQuality {
    Original,
    P1080,
    P720,
}

/// A display or window recording's options from the capture setup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupOptions {
    pub audio: AudioSettings,
    pub camera: bool,
    pub quality: VideoQuality,
}

impl SetupOptions {
    /// Apply only an additional resolution ceiling; the encoder already preserves
    /// aspect ratio and never upscales.
    pub fn video_settings(self, mut configured: VideoSettings) -> VideoSettings {
        let (width, height) = match self.quality {
            VideoQuality::Original => return configured,
            VideoQuality::P1080 => (1920, 1080),
            VideoQuality::P720 => (1280, 720),
        };
        configured.max_width = Some(configured.max_width.map_or(width, |limit| limit.min(width)));
        configured.max_height = Some(configured.max_height.map_or(height, |limit| limit.min(height)));
        configured
    }
}

/// What the user confirmed with Start: a row of the offered sources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupAnswer {
    pub index: usize,
    /// `None` for an audio-only choice.
    pub video: Option<SetupOptions>,
    pub live_transcription: bool,
    /// Run the final Whisper pass and save `transcript.json` (every choice).
    pub save_transcript: bool,
}

/// The capture setup's checkboxes when it opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SetupChecks {
    pub microphone: bool,
    pub application: bool,
    pub system: bool,
    pub camera: bool,
    pub live_transcription: bool,
    pub save_transcript: bool,
}

/// First-run defaults (no saved choice): everything but the camera is checked.
impl Default for SetupChecks {
    fn default() -> Self {
        Self {
            microphone: true,
            application: true,
            system: true,
            camera: false,
            live_transcription: true,
            save_transcript: true,
        }
    }
}

/// True when both are the same display, window (same process), or audio-only mode.
pub fn same_target(a: &Source, b: &Source) -> bool {
    match (&a.kind, &b.kind) {
        (SourceKind::Monitor { .. }, SourceKind::Monitor { .. }) => a.handle == b.handle,
        (SourceKind::Window { process_id: pid_a, .. }, SourceKind::Window { process_id: pid_b, .. }) => {
            a.handle == b.handle && pid_a == pid_b
        }
        (SourceKind::AudioOnly { mode: mode_a }, SourceKind::AudioOnly { mode: mode_b }) => mode_a == mode_b,
        _ => false,
    }
}

/// The target of a remembered setup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SavedTarget {
    Monitor { handle: i64, name: String },
    Window { handle: i64, process_id: u32 },
    AudioOnly { mode: SavedAudioMode },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedAudioMode {
    Microphone,
    MicrophoneAndSystem,
    System,
}

impl From<AudioOnlyMode> for SavedAudioMode {
    fn from(mode: AudioOnlyMode) -> Self {
        match mode {
            AudioOnlyMode::Microphone => Self::Microphone,
            AudioOnlyMode::MicrophoneAndSystem => Self::MicrophoneAndSystem,
            AudioOnlyMode::System => Self::System,
        }
    }
}

impl From<SavedAudioMode> for AudioOnlyMode {
    fn from(mode: SavedAudioMode) -> Self {
        match mode {
            SavedAudioMode::Microphone => Self::Microphone,
            SavedAudioMode::MicrophoneAndSystem => Self::MicrophoneAndSystem,
            SavedAudioMode::System => Self::System,
        }
    }
}

/// The last setup confirmed with Start (`setup.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSetup {
    pub version: u32,
    pub target: SavedTarget,
    pub microphone: bool,
    pub application: bool,
    pub system: bool,
    pub camera: bool,
    pub live_transcription: bool,
    /// Absent in files saved before this option existed; those keep saving.
    #[serde(default = "saves_transcript")]
    pub save_transcript: bool,
}

fn saves_transcript() -> bool {
    true
}

impl SavedSetup {
    pub fn confirmed(source: &Source, answer: &SetupAnswer) -> Self {
        let target = match &source.kind {
            SourceKind::Monitor { .. } => SavedTarget::Monitor {
                handle: source.handle as i64,
                name: source.name.clone(),
            },
            SourceKind::Window { process_id, .. } => SavedTarget::Window {
                handle: source.handle as i64,
                process_id: *process_id,
            },
            SourceKind::AudioOnly { mode } => SavedTarget::AudioOnly {
                mode: (*mode).into(),
            },
        };
        let (microphone, application, system, camera) = match answer.video {
            Some(video) if !source.is_audio_only() => {
                (video.audio.microphone, video.audio.application, video.audio.system, video.camera)
            }
            _ => (false, false, false, false),
        };
        Self {
            version: SETUP_VERSION,
            target,
            microphone,
            application,
            system,
            camera,
            live_transcription: answer.live_transcription,
            save_transcript: answer.save_transcript,
        }
    }

    pub fn checks(&self) -> SetupChecks {
        SetupChecks {
            microphone: self.microphone,
            application: self.application,
            system: self.system,
            camera: self.camera,
            live_transcription: self.live_transcription,
            save_transcript: self.save_transcript,
        }
    }

    pub fn position(&self, sources: &[Source]) -> Option<usize> {
        match &self.target {
            SavedTarget::Monitor { handle, name } => sources
                .iter()
                .position(|source| matches!(source.kind, SourceKind::Monitor { .. }) && source.handle as i64 == *handle)
                .or_else(|| {
                    sources.iter().position(|source| {
                        matches!(source.kind, SourceKind::Monitor { .. }) && source.name == *name
                    })
                }),
            SavedTarget::Window { handle, process_id } => sources.iter().position(|source| {
                matches!(source.kind, SourceKind::Window { process_id: pid, .. } if pid == *process_id)
                    && source.handle as i64 == *handle
            }),
            SavedTarget::AudioOnly { mode } => {
                let target_mode = AudioOnlyMode::from(*mode);
                sources.iter().position(|source| matches!(source.kind, SourceKind::AudioOnly { mode } if mode == target_mode))
            }
        }
    }
}

/// Where the last confirmed setup is kept.
pub struct SetupStore {
    path: Option<PathBuf>,
}

impl SetupStore {
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: Some(path.into()) }
    }

    pub fn from_appdata(appdata: Option<OsString>) -> Self {
        let path = appdata
            .filter(|root| !root.is_empty())
            .map(|root| PathBuf::from(root).join("video-prompting").join("setup.json"));
        Self { path }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn load(&self) -> Option<SavedSetup> {
        let path = self.path.as_deref()?;
        let bytes = std::fs::read(path).ok()?;
        let saved: SavedSetup = serde_json::from_slice(&bytes).ok()?;
        (saved.version == SETUP_VERSION).then_some(saved)
    }

    pub fn save(&self, saved: &SavedSetup) -> io::Result<()> {
        let Some(path) = self.path.as_deref() else {
            return Ok(());
        };
        let bytes = serde_json::to_vec_pretty(saved).map_err(io::Error::other)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::status::write_atomic(path, &bytes)
    }
}

pub fn initial_setup(
    sources: &[Source], selected: Option<&Source>, saved: Option<&SavedSetup>,
) -> (Option<usize>, SetupChecks) {
    let index = saved
        .and_then(|saved| saved.position(sources))
        .or_else(|| selected.and_then(|selected| sources.iter().position(|source| same_target(source, selected))))
        .or_else(|| (!sources.is_empty()).then_some(0));
    let checks = saved.map(SavedSetup::checks).unwrap_or_default();
    (index, checks)
}

/// What a confirmed request starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmedStart {
    /// `None` records the currently selected source.
    pub source: Option<Source>,
    pub setup: Option<SetupOptions>,
    pub live_transcription: bool,
    pub save_transcript: bool,
}

impl ConfirmedStart {
    /// A start accepted in the plain confirmation dialog (no capture setup).
    pub fn from_confirmation(source: Option<Source>) -> Self {
        Self { source, setup: None, live_transcription: false, save_transcript: true }
    }
}

pub fn time_left(deadline: Instant, now: Instant, phase: Phase) -> Result<Duration, Decision> {
    let remaining = deadline
        .checked_duration_since(now)
        .filter(|remaining| !remaining.is_zero())
        .ok_or(Decision::TimedOut)?;
    if phase != Phase::Idle {
        return Err(Decision::Failed(Refusal::AlreadyRecording.to_string()));
    }
    Ok(remaining)
}

pub fn mode_source(mode: RecordingMode) -> Option<Source> {
    match mode {
        RecordingMode::Selected | RecordingMode::Setup => None,
        RecordingMode::AudioMic => Some(Source::audio_only(AudioOnlyMode::Microphone)),
        RecordingMode::AudioMicAndSystem => Some(Source::audio_only(AudioOnlyMode::MicrophoneAndSystem)),
        RecordingMode::AudioSystem => Some(Source::audio_only(AudioOnlyMode::System)),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_setup(
    store: &SetupStore,
    sources: &[Source],
    selected: Option<&Source>,
    deadline: Instant,
    ask: impl FnOnce(Option<usize>, SetupChecks) -> Result<SetupAnswer, Decision>,
    desktop_now: impl FnOnce() -> Vec<Source>,
    now: impl Fn() -> Instant,
    log: &mut dyn FnMut(String),
) -> Result<ConfirmedStart, Decision> {
    if now() >= deadline {
        return Err(Decision::TimedOut);
    }
    let saved = store.load();
    let (initial_index, initial_checks) = initial_setup(sources, selected, saved.as_ref());
    let answer = ask(initial_index, initial_checks)?;
    if now() >= deadline {
        return Err(Decision::TimedOut);
    }
    let chosen = sources
        .get(answer.index)
        .ok_or_else(|| Decision::Failed("the chosen display or window is no longer available".into()))?;
    let source = if chosen.is_audio_only() {
        chosen.clone()
    } else {
        // A desktop source could disappear or have its handle reused while the dialog is open.
        desktop_now()
            .into_iter()
            .find(|source| same_target(source, chosen))
            .ok_or_else(|| Decision::Failed("the chosen display or window is no longer available".into()))?
    };
    if now() >= deadline {
        return Err(Decision::TimedOut);
    }
    let setup = (!source.is_audio_only()).then_some(answer.video).flatten();
    let saved = SavedSetup::confirmed(&source, &answer);
    if let Err(error) = store.save(&saved) {
        log(format!("Capture setup choice not saved: {error}"));
    }
    Ok(ConfirmedStart {
        source: Some(source),
        setup,
        live_transcription: answer.live_transcription,
        save_transcript: answer.save_transcript,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AfterStop {
    pub source: Option<Source>,
    pub camera: Option<bool>,
}

impl AfterStop {
    pub fn keep_current_source(&mut self) {
        self.source = None;
    }

    pub fn restore<B: RecorderBackend>(&mut self, controller: &mut Controller<B>) {
        if let Some(prev) = self.source.take() {
            let _ = controller.backend_mut().select_source(prev);
        }
        if let Some(camera) = self.camera.take()
            && camera != controller.state().camera
        {
            let _ = controller.handle(Request::ToggleCamera);
        }
    }
}

pub fn start_confirmed<B: RecorderBackend>(
    controller: &mut Controller<B>, confirmed: ConfirmedStart, description: &str,
    configured_audio: AudioSettings, after_stop: &mut AfterStop, warn: &mut dyn FnMut(String),
) -> Decision {
    let previous_source = controller.backend().selected_source().cloned();
    let switched_for_remote = confirmed.source.is_some();
    if let Some(source) = confirmed.source
        && let Err(error) = controller.backend_mut().select_source_for_setup(source, confirmed.live_transcription)
    {
        warn(format!("Recording requested by an AI assistant did not start: {error}"));
        return Decision::Failed(error.to_string());
    }
    controller.backend_mut().set_transcript_once(confirmed.save_transcript);
    if let Some(options) = confirmed.setup {
        controller.backend_mut().set_audio_settings(options.audio);
    }
    let result = controller.start_remote(description, |_| true);
    if result.is_err() {
        // A refusal before the backend started must not carry the opt-out over.
        controller.backend_mut().set_transcript_once(true);
    }
    if let Some(options) = confirmed.setup {
        // The backend takes its audio plan at start; later sessions use the configured defaults.
        controller.backend_mut().set_audio_settings(configured_audio);
        if result.is_ok() {
            let previous_camera = controller.state().camera;
            after_stop.camera = Some(previous_camera);
            if previous_camera != options.camera
                && let Err(refusal) = controller.handle(Request::ToggleCamera)
            {
                warn(format!("Camera overlay not changed: {refusal}"));
            }
        }
    }
    if switched_for_remote {
        if result.is_ok() {
            after_stop.source = previous_source;
        } else if let Some(prev) = previous_source {
            let _ = controller.backend_mut().select_source(prev);
        }
    }
    match result {
        Ok(_) => Decision::Approved,
        Err(Refusal::Declined) => Decision::Declined,
        Err(refusal) => {
            warn(format!("Recording requested by an AI assistant did not start: {refusal}"));
            Decision::Failed(refusal.to_string())
        }
    }
}
