//! A recording's complete lifecycle against the library, media capture,
//! Whisper transcription, and shell overlay stack.
//!
//! [`RecordingSession`] owns both the recording package lifecycle (create
//! package, start capture, save events, finalize immediately so video is
//! visible, then transcribe and extract key frames in the background) and
//! the shell state machine
//! (idle/recording/paused phases, overlay layer stack, and one-shot
//! [`StartPlan`] overrides with automatic restore on stop).

use std::ffi::OsString;
use std::fmt;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use recorder_audio::CaptureSource;
use recorder_interaction::{ComposedFrame, RegionCapture, RgbaLayer, Size};
use recorder_library::{
    AudioSource, Finalization, InputEvent, InputEventKind, InputLog, KeyframesStatus, Library, NewRecording,
    PixelRegion, PruneOutcome, PrunePlan, RecordingId, RecordingPackage, Transcript,
};
pub use recorder_transcribe::TranscriptionStep;
use recorder_transcribe::WhisperEngine;

use crate::config::VideoSettings;
use crate::control::{Decision, PruneResult};
use crate::keyframes::FrameBackend;
use crate::pixels::{blend_stack, crop_bgra};
use crate::sources::{AudioSettings, Source, audio_plan};
use crate::status::{STEP_FINALIZING, StatusState, StatusWriter};
use crate::transcription::TranscriptionCoordinator;

/// Upper bound on structured input events stored per recording in `events.json`.
const MAX_RECORDED_EVENTS: usize = 50_000;

/// Canvas mark changes closer than this form one burst, kept at its end.
const CANVAS_BURST_MS: u64 = 1_000;

/// A composed frame whose image is BGRA8, row-major, `width * 4` bytes per
/// row. An empty image means the capture pipeline had no pixels to offer.
pub type Frame = ComposedFrame<Vec<u8>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionError(pub String);

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SessionError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Recording,
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShellState {
    pub phase: Phase,
    pub frozen: bool,
    pub trail: bool,
    pub input_overlay: bool,
    pub camera: bool,
    pub audio_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    ToggleRecording,
    TogglePause,
    Screenshot,
    ToggleFreeze,
    ToggleTrail,
    ToggleInputOverlay,
    ToggleCamera,
}

/// What happened, for the shell to show.
#[derive(Debug)]
pub enum Outcome {
    Started,
    Stopped,
    Paused,
    Resumed,
    /// Open the canvas over this base frame.
    Frozen(Frame),
    /// Close the canvas; its marks are gone.
    Unfrozen,
    /// Open the region picker over this frame, taken now.
    PickRegion(Frame),
    TrailOn,
    TrailOff,
    InputOverlayOn,
    InputOverlayOff,
    CameraOn,
    CameraOff,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    NotRecording,
    /// Screenshots need a live recording (S6/S7).
    Paused,
    /// Visual-only action requested while recording audio only.
    AudioOnly,
    AlreadyRecording,
    Failed(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRecording => f.write_str("not recording"),
            Self::Paused => f.write_str("recording is paused"),
            Self::AudioOnly => f.write_str("not available in audio-only mode"),
            Self::AlreadyRecording => f.write_str("already recording"),
            Self::Failed(error) => write!(f, "recorder error: {error}"),
        }
    }
}

impl From<SessionError> for Refusal {
    fn from(error: SessionError) -> Self {
        Self::Failed(error.0)
    }
}

/// Complete parameter set for one recording run. Any override applies only to
/// that run and is restored automatically when the recording stops; a failed
/// start leaves configured state untouched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartPlan {
    /// `None` records the session's selected source without changing it later.
    pub source: Option<Source>,
    /// `None` uses the session's configured audio defaults.
    pub audio: Option<AudioSettings>,
    /// `None` keeps the current camera overlay state; `Some(want)` applies for this run only.
    pub camera: Option<bool>,
    pub save_transcript: bool,
}

impl Default for StartPlan {
    fn default() -> Self {
        Self {
            source: None,
            audio: None,
            camera: None,
            save_transcript: true,
        }
    }
}

/// The library folder: `library` (`CONTEXTCLIP_LIBRARY`) when set, else
/// `%USERPROFILE%\Videos\ContextClip` on Windows, or `contextclip/recordings`
/// under XDG data (`$HOME/.local/share` by default) on Unix.
pub fn library_root(library: Option<OsString>, home: Option<OsString>) -> PathBuf {
    library_root_with_xdg(library, home, std::env::var_os("XDG_DATA_HOME"))
}

/// Deterministic form of [`library_root`] with the XDG value supplied by the caller.
pub fn library_root_with_xdg(
    library: Option<OsString>,
    home: Option<OsString>,
    xdg_data_home: Option<OsString>,
) -> PathBuf {
    if let Some(root) = library.filter(|root| !root.is_empty()) {
        return PathBuf::from(root);
    }
    #[cfg(windows)]
    {
        let _ = xdg_data_home;
        PathBuf::from(home.unwrap_or_default()).join("Videos").join("ContextClip")
    }
    #[cfg(not(windows))]
    {
        xdg_data_home.map(PathBuf::from).filter(|root| root.is_absolute())
            .unwrap_or_else(|| PathBuf::from(home.unwrap_or_default()).join(".local/share"))
            .join("contextclip/recordings")
    }
}

/// [`library_root`] from this process's environment.
pub fn library_root_from_env() -> PathBuf {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    library_root(std::env::var_os("CONTEXTCLIP_LIBRARY"), home)
}

/// What to start recording.
pub struct StartRequest<'a> {
    pub source: &'a Source,
    /// Planned audio, in order; the media layer may drop sources it cannot
    /// open (and says so in [`Started::notices`]) but never adds any.
    pub audio: Vec<CaptureSource>,
    /// Optional MP4 resolution cap and target bitrate from `[video]` config.
    pub video: VideoSettings,
}

pub struct Started<S> {
    pub session: S,
    /// Messages for the user, e.g. audio recorded without a source.
    pub notices: Vec<String>,
}

/// Starts captures and encodes screenshots.
pub trait Media {
    type Session: MediaSession;

    /// Starts recording. Calls `create` exactly once, as soon as the audio
    /// sources that will really be recorded are known, and records into the
    /// returned package (`video.mp4`, `narration.wav`).
    fn start(
        &mut self,
        request: StartRequest<'_>,
        create: &mut dyn FnMut(&[AudioSource]) -> Result<RecordingPackage, String>,
    ) -> Result<Started<Self::Session>, String>;

    /// PNG of a tightly packed BGRA image.
    fn encode_png(&self, width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>, String>;
}

/// One running recording: video and audio on one timeline.
pub trait MediaSession {
    /// Pauses video and audio together.
    fn pause(&mut self) -> Result<(), String>;
    fn resume(&mut self) -> Result<(), String>;
    /// Holds the base frame and mutes application/system audio; the
    /// microphone stays live.
    fn freeze(&mut self) -> Result<(), String>;
    fn unfreeze(&mut self);
    fn set_overlay(&mut self, overlay: Option<Arc<RgbaLayer>>);
    fn latest_frame(&mut self) -> Option<Frame>;
    fn frame_size(&self) -> Size;
    /// Current media timeline position (pauses excluded).
    fn position(&self) -> Duration {
        Duration::ZERO
    }
    /// Messages raised while recording, e.g. an audio device that was lost.
    fn take_notices(&mut self) -> Vec<String> {
        Vec::new()
    }
    /// One-time summaries for the user, taken just before [`Self::stop`].
    fn closing_notices(&mut self) -> Vec<String> {
        Vec::new()
    }
    /// Stops (also while paused) and finishes every file of the package.
    fn stop(self) -> Result<Finalization, String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptOutcome {
    Completed(Transcript),
    Unavailable(String),
    Failed(String),
}

/// Active session lease returned by [`Transcriber::begin_session`].
///
/// Keeps the underlying persistent [`WhisperEngine`] (if any) warm during
/// final transcription; dropping the guard releases the lease so
/// idle servers shut down promptly.
pub struct TranscriberSession {
    engine: Option<Arc<WhisperEngine>>,
    _lease: Box<dyn Send + Sync>,
}

impl TranscriberSession {
    pub fn new(engine: Option<Arc<WhisperEngine>>, lease: Box<dyn Send + Sync>) -> Self {
        Self { engine, _lease: lease }
    }

    pub fn engine(&self) -> Option<Arc<WhisperEngine>> {
        self.engine.clone()
    }
}

pub trait Transcriber: Send + Sync + 'static {
    /// Transcribes the narration WAV; media time zero is its first sample.
    fn transcribe(&self, narration: &Path) -> TranscriptOutcome;

    /// Transcribes one source without conflating loopback with narration.
    fn transcribe_audio(
        &self,
        wav: &Path,
        source: AudioSource,
        _step: &mut dyn FnMut(TranscriptionStep),
    ) -> TranscriptOutcome {
        let mut outcome = self.transcribe(wav);
        if let TranscriptOutcome::Completed(transcript) = &mut outcome {
            for segment in &mut transcript.segments {
                segment.source = source;
            }
        }
        outcome
    }

    /// Acquires a session lease for the final transcription pass. Test doubles
    /// without a persistent engine inherit the default `None`.
    fn begin_session(&self) -> Option<TranscriberSession> {
        None
    }

    /// Drains non-fatal operational notices (such as a `whisper-server`
    /// fallback to `whisper-cli`) without blocking on active inference.
    fn take_notices(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Processing milestones after Stop, on two tracks that run in parallel.
/// Transcription: `Completed`, `SkippedNoAudio`, `TranscriptOff`,
/// `Unavailable`, and `Failed` are terminal. Key frames (video recordings
/// only): `ExtractingKeyframes` until `KeyframesReady` or `KeyframesFailed`.
/// A recording is fully processed when both tracks ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessingStage {
    Finalized,
    /// No recording was finalized, so optional processing does not run.
    FinalizeFailed,
    Transcribing { source: AudioSource, step: TranscriptionStep },
    SavingTranscript,
    Completed { has_segments: bool },
    SkippedNoAudio,
    /// The capture setup turned the transcript off: no final pass ran.
    TranscriptOff,
    Unavailable(String),
    Failed(String),
    ExtractingKeyframes,
    KeyframesReady { count: u32, pages: u32 },
    /// Non-fatal: the recording is kept without key frames.
    KeyframesFailed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessingUpdate {
    pub id: RecordingId,
    pub stage: ProcessingStage,
}

/// Local transcription input for video loopback. `system.wav` remains the
/// audio-only export; this sidecar is not exposed as audio by the MCP API.
pub(crate) fn video_loopback_wav(package: &RecordingPackage) -> PathBuf {
    package.directory().join("loopback.wav")
}

struct Active<S> {
    package: RecordingPackage,
    session: S,
    events: Vec<InputEvent>,
    /// Media times the frozen canvas opened or its marks changed (burst ends).
    canvas_ms: Vec<u64>,
    save_transcript: bool,
    restore_source: Option<Option<Source>>,
    restore_camera: Option<bool>,
    restore_input_overlay: Option<bool>,
}

pub struct RecordingSession<M: Media> {
    library: Library,
    media: M,
    screen: Size,
    settings: AudioSettings,
    video: VideoSettings,
    source: Option<Source>,
    active: Option<Active<M::Session>>,
    state: ShellState,
    camera: Option<Arc<RgbaLayer>>,
    marks: Option<Arc<RgbaLayer>>,
    agent_marks: Option<Arc<RgbaLayer>>,
    trail: Option<Arc<RgbaLayer>>,
    input_hud: Option<Arc<RgbaLayer>>,
    /// Capture shows the exact current layers, so clearing an absent one is a no-op.
    synced: bool,
    notices: Arc<Mutex<Vec<String>>>,
    coordinator: TranscriptionCoordinator,
    /// `<library>/.status/current.json` for local readers (see `crate::status`).
    status: Arc<StatusWriter>,
}

impl<M: Media> RecordingSession<M> {
    pub fn new(library: Library, media: M, transcriber: Arc<dyn Transcriber>) -> Self {
        let notices = Arc::default();
        let status = Arc::new(StatusWriter::new(library.root()));
        let coordinator = TranscriptionCoordinator::new(transcriber, Arc::clone(&status), Arc::clone(&notices));
        Self {
            library,
            media,
            screen: Size::new(1, 1).expect("non-zero"),
            settings: AudioSettings::default(),
            video: VideoSettings::default(),
            source: None,
            active: None,
            state: ShellState {
                phase: Phase::Idle,
                frozen: false,
                trail: false,
                input_overlay: true,
                camera: false,
                audio_only: false,
            },
            camera: None,
            marks: None,
            agent_marks: None,
            trail: None,
            input_hud: None,
            synced: false,
            notices,
            coordinator,
            status,
        }
    }

    /// Extracts key frames and overview grids of video recordings after Stop.
    pub fn with_frame_backend(mut self, frames: Arc<dyn FrameBackend>) -> Self {
        self.coordinator.set_frame_backend(frames);
        self
    }

    pub fn with_screen(mut self, screen: Size) -> Self {
        self.screen = screen;
        self
    }

    pub fn set_screen(&mut self, screen: Size) {
        self.screen = screen;
    }

    pub fn state(&self) -> ShellState {
        self.state
    }

    pub fn selected_source(&self) -> Option<&Source> {
        self.source.as_ref()
    }

    pub fn is_audio_only(&self) -> bool {
        self.selected_source().is_some_and(Source::is_audio_only)
    }

    pub fn select_source(&mut self, source: Source) -> Result<(), SessionError> {
        if self.active.is_some() {
            return Err(err("the source cannot change while recording"));
        }
        self.source = Some(source);
        Ok(())
    }

    pub fn set_audio_settings(&mut self, settings: AudioSettings) {
        self.settings = settings;
    }

    pub fn set_video_settings(&mut self, settings: VideoSettings) {
        self.video = settings;
    }

    pub fn frame_size(&self) -> Option<Size> {
        self.active.as_ref().map(|active| active.session.frame_size())
    }

    pub fn library(&self) -> &Library {
        &self.library
    }

    /// Previews this session's library, asks locally, then applies only
    /// that plan. The shell holds its UI borrow across the modal call, so
    /// neither a hotkey nor another control request can start work mid-apply.
    pub fn prune_recordings(
        &self,
        days: Option<NonZeroU32>,
        deadline: Instant,
        confirm: impl FnOnce(&str, Duration) -> Result<(), Decision>,
    ) -> Decision {
        let Some(days) = days else {
            return Decision::Failed(
                "Retention is off. Set [library] retention_days in config.toml and restart ContextClip.".into()
            );
        };
        let busy = || self.active.is_some() || self.coordinator.has_in_flight();
        let busy_reply = || Decision::Failed("Wait for recording and transcription to finish, then run /rec prune again.".into());
        if Instant::now() >= deadline {
            return Decision::TimedOut;
        }
        if busy() {
            return busy_reply();
        }

        let age = Duration::from_secs(u64::from(days.get()) * 86_400);
        let cutoff = SystemTime::now().checked_sub(age).unwrap_or(UNIX_EPOCH);
        let Ok(plan) = PrunePlan::preview(self.library.root(), cutoff, &[]) else {
            return Decision::Failed("Cannot preview the recording library. Check that the library is accessible and not linked.".into());
        };
        // Keep the entire list visible in the confirmation. Never truncate
        // the prompt and then apply to candidates that were not displayed.
        const MAX_DISPLAYED_CANDIDATES: usize = 8;
        let ids: Vec<_> = plan.candidates().take(MAX_DISPLAYED_CANDIDATES + 1).map(|metadata| metadata.id.to_string()).collect();
        if ids.is_empty() {
            return Decision::Pruned(PruneResult::default());
        }
        if ids.len() > MAX_DISPLAYED_CANDIDATES {
            return Decision::Failed(
                "Too many candidates to display safely. Increase retention_days, restart ContextClip, and try again.".into()
            );
        }
        let prompt = format!(
            "Permanently delete these {} finalized recordings from this app's library?\n\n{}\n\nOnly the listed recordings are eligible. Cancel keeps all files.",
            ids.len(), ids.join("\n"),
        );
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Decision::TimedOut;
        }
        if let Err(decision) = confirm(&prompt, remaining) {
            return decision;
        }

        // Modal message loops can run while asking. Check the deadline and
        // backend activity again before any file is removed.
        if Instant::now() >= deadline {
            return Decision::TimedOut;
        }
        if busy() {
            return busy_reply();
        }
        let Ok(outcomes) = plan.apply(&[]) else {
            return Decision::Failed("Cannot apply retention. Check the recording library and run /rec prune again.".into());
        };
        let mut result = PruneResult::default();
        for outcome in outcomes {
            match outcome {
                PruneOutcome::Removed(_) => result.removed += 1,
                PruneOutcome::Skipped(_) => result.skipped += 1,
                PruneOutcome::Failed(_, _) => result.failed += 1,
            }
        }
        Decision::Pruned(result)
    }

    /// Publishes `idle` in the status file, replacing whatever a previous run
    /// of the app left there. Call once at start-up.
    pub fn publish_idle_status(&mut self) {
        self.report_status_failure(self.status.idle());
    }

    /// Marks `failed` the key frames a previous run left `pending` (the app
    /// closed mid-extraction), so readers waiting on them never wait forever.
    /// Call once at start-up, before recording.
    pub fn recover_interrupted_keyframes(&mut self) {
        if self.active.is_some() || self.coordinator.has_in_flight() {
            return;
        }
        if let Err(error) = self.library.resolve_interrupted_keyframes() {
            self.notify(format!("Unfinished key frames could not be marked failed: {error}"));
        }
    }

    fn report_status_failure(&self, failure: Option<String>) {
        if let Some(message) = failure {
            self.notify(message);
        }
    }

    /// Subscribes the desktop shell before recording starts. Drain with
    /// `try_iter` on the UI timer; keep display state keyed by recording id.
    pub fn subscribe_to_processing(&mut self) -> Receiver<ProcessingUpdate> {
        self.coordinator.subscribe()
    }

    /// Waits for every background transcription and key-frame extraction started so far.
    pub fn wait_for_transcriptions(&mut self) {
        self.coordinator.wait_all();
    }

    fn notify(&self, message: String) {
        push(&self.notices, message);
    }

    /// Handles a shell control request, advancing state only on success.
    pub fn handle(&mut self, request: Request) -> Result<Outcome, Refusal> {
        let phase = self.state.phase;
        match request {
            Request::ToggleRecording if phase == Phase::Idle => self.start_with_plan(StartPlan::default()),
            Request::ToggleRecording => self.stop(),
            Request::ToggleTrail if self.state.audio_only => Err(Refusal::AudioOnly),
            Request::ToggleTrail => {
                self.state.trail = !self.state.trail;
                if self.state.trail {
                    Ok(Outcome::TrailOn)
                } else {
                    self.update_trail(None);
                    Ok(Outcome::TrailOff)
                }
            }
            Request::ToggleInputOverlay if self.state.audio_only => Err(Refusal::AudioOnly),
            Request::ToggleInputOverlay => {
                self.state.input_overlay = !self.state.input_overlay;
                if self.state.input_overlay {
                    Ok(Outcome::InputOverlayOn)
                } else {
                    self.update_input_hud(None);
                    Ok(Outcome::InputOverlayOff)
                }
            }
            Request::ToggleCamera if self.state.audio_only => Err(Refusal::AudioOnly),
            Request::ToggleCamera => {
                self.state.camera = !self.state.camera;
                if self.state.camera {
                    Ok(Outcome::CameraOn)
                } else {
                    self.update_camera(None);
                    Ok(Outcome::CameraOff)
                }
            }
            _ if phase == Phase::Idle => Err(Refusal::NotRecording),
            Request::TogglePause if phase == Phase::Recording => {
                self.update_input_hud(None);
                self.active_session_mut()?.pause().map_err(Refusal::Failed)?;
                self.state.phase = Phase::Paused;
                Ok(Outcome::Paused)
            }
            Request::TogglePause => {
                self.active_session_mut()?.resume().map_err(Refusal::Failed)?;
                self.state.phase = Phase::Recording;
                Ok(Outcome::Resumed)
            }
            Request::Screenshot if self.state.audio_only => Err(Refusal::AudioOnly),
            Request::Screenshot if phase == Phase::Paused => Err(Refusal::Paused),
            Request::Screenshot => Ok(Outcome::PickRegion(self.frame_now())),
            Request::ToggleFreeze if self.state.audio_only => Err(Refusal::AudioOnly),
            Request::ToggleFreeze if self.state.frozen => {
                self.unfreeze();
                Ok(Outcome::Unfrozen)
            }
            Request::ToggleFreeze => {
                let frame = self.frame_now();
                self.active_session_mut()?.freeze().map_err(Refusal::Failed)?;
                self.state.frozen = true;
                self.note_canvas_change();
                Ok(Outcome::Frozen(frame))
            }
        }
    }

    pub fn start_with_plan(&mut self, plan: StartPlan) -> Result<Outcome, Refusal> {
        let mut camera_warnings = Vec::new();
        let outcome = self.start_plan_inner(plan, &mut |message| camera_warnings.push(message));
        for warning in camera_warnings {
            self.notify(warning);
        }
        outcome
    }

    pub fn start_remote(&mut self, plan: StartPlan, warn: &mut dyn FnMut(String)) -> Decision {
        match self.start_plan_inner(plan, warn) {
            Ok(_) => Decision::Approved,
            Err(refusal) => {
                warn(format!("Recording requested by an AI assistant did not start: {refusal}"));
                Decision::Failed(refusal.to_string())
            }
        }
    }

    fn start_plan_inner(&mut self, plan: StartPlan, warn_camera: &mut dyn FnMut(String)) -> Result<Outcome, Refusal> {
        if self.state.phase != Phase::Idle || self.active.is_some() {
            return Err(Refusal::AlreadyRecording);
        }
        let source = plan
            .source
            .as_ref()
            .or(self.source.as_ref())
            .cloned()
            .ok_or_else(|| err("no recording source selected"))?;
        let audio_settings = plan.audio.unwrap_or(self.settings);
        let audio = audio_plan(&source, &audio_settings);
        let library = &self.library;
        let mut package = None;
        let mut create = |recorded: &[AudioSource]| {
            let new = NewRecording { title: source.title(), source: source.description(), audio: recorded.to_vec() };
            let created = library.create_recording(new).map_err(|error| error.to_string())?;
            package = Some(created.clone());
            Ok(created)
        };
        let started = match self.media.start(
            StartRequest { source: &source, audio, video: self.video },
            &mut create,
        ) {
            Ok(started) => started,
            Err(error) => {
                if let Some(orphan) = package {
                    let _ = std::fs::remove_dir_all(orphan.directory());
                }
                return Err(err(format!("cannot start recording: {error}")).into());
            }
        };
        let package = package.ok_or_else(|| err("cannot start recording: no package was created"))?;
        for notice in started.notices {
            self.notify(notice);
        }
        self.report_status_failure(self.status.recording(package.id()));

        let restore_source = plan.source.as_ref().map(|_| std::mem::replace(&mut self.source, Some(source.clone())));
        let restore_camera = plan.camera.map(|_| self.state.camera);

        self.state.phase = Phase::Recording;
        self.state.audio_only = source.is_audio_only();
        // A new recording starts without an overlay; layers kept while idle still need sending.
        let blank = self.layers().next().is_none();
        self.synced = blank;

        if let Some(want_camera) = plan.camera
            && self.state.camera != want_camera
            && let Err(refusal) = self.handle(Request::ToggleCamera)
        {
            warn_camera(format!("Camera overlay not changed: {refusal}"));
        }

        self.active = Some(Active {
            package,
            session: started.session,
            events: Vec::new(),
            canvas_ms: Vec::new(),
            save_transcript: plan.save_transcript,
            restore_source,
            restore_camera,
            restore_input_overlay: None,
        });
        Ok(Outcome::Started)
    }

    pub fn start_agent_video(&mut self, source: Source) -> Result<RecordingId, Refusal> {
        if source.is_audio_only() {
            return Err(err("annotated capture needs a display or window").into());
        }
        self.start_with_plan(StartPlan {
            source: Some(source),
            audio: Some(AudioSettings { microphone: false, application: false, system: false }),
            camera: Some(false),
            save_transcript: false,
        })?;
        let active = self.active.as_mut().expect("start has succeeded");
        active.restore_input_overlay = Some(std::mem::replace(&mut self.state.input_overlay, false));
        self.input_hud = None;
        Ok(active.package.id())
    }

    pub(crate) fn active_id(&self) -> Option<RecordingId> {
        self.active.as_ref().map(|active| active.package.id())
    }

    pub fn append_agent_mark(&mut self, recording: RecordingId, mark: RgbaLayer) -> Result<(), Refusal> {
        if !self.matches_agent_video(recording) || self.state.phase != Phase::Recording {
            return Err(Refusal::NotRecording);
        }
        if self.frame_size() != Some(mark.size()) {
            return Err(err("annotation dimensions do not match the recorded frame").into());
        }
        let next = match &self.agent_marks {
            Some(previous) => blend_stack(&[previous, &mark]).ok_or_else(|| err("cannot compose annotations"))?,
            None => mark,
        };
        self.agent_marks = Some(Arc::new(next));
        self.push_overlay();
        Ok(())
    }

    pub fn finish_agent_video(&mut self, recording: RecordingId) -> Result<RecordingId, Refusal> {
        if !self.matches_agent_video(recording) {
            return Err(Refusal::NotRecording);
        }
        self.stop_recording()?.ok_or_else(|| err("recording could not be finalized").into())
    }

    fn matches_agent_video(&self, recording: RecordingId) -> bool {
        self.active.as_ref().is_some_and(|active| active.restore_input_overlay.is_some() && active.package.id() == recording)
    }

    fn stop(&mut self) -> Result<Outcome, Refusal> {
        self.stop_recording().map(|_| Outcome::Stopped)
    }

    /// Ends the recording even after a failure, returning its id only if it was finalized.
    fn stop_recording(&mut self) -> Result<Option<RecordingId>, Refusal> {
        let Active { package, mut session, events, canvas_ms, save_transcript, restore_source, restore_camera, restore_input_overlay } =
            self.active.take().ok_or(Refusal::NotRecording)?;
        let id = package.id();
        // Key frames are planned in the finalizing write itself, so `pending`
        // is visible as soon as the recording is.
        let extracts = self.coordinator.extracts_keyframes();
        let video = !self.state.audio_only;
        let keyframes = match (extracts, video) {
            (false, _) => None,
            (true, true) => Some(KeyframesStatus::pending()),
            (true, false) => Some(KeyframesStatus::skipped()),
        };
        if self.state.frozen {
            session.unfreeze();
            self.state.frozen = false;
            self.marks = None;
        }
        self.camera = None;
        self.input_hud = None;
        self.agent_marks = None;

        self.report_status_failure(self.status.step(package.id(), StatusState::Processing, STEP_FINALIZING));
        for notice in session.take_notices().into_iter().chain(session.closing_notices()) {
            self.notify(notice);
        }
        let stopped = session.stop();
        if stopped.is_ok()
            && !events.is_empty()
            && let Err(error) = self.library.write_events(package.id(), &InputLog { events })
        {
            self.notify(format!("Input events not saved: {error}"));
        }
        let finalized = stopped.and_then(|report| {
            self.library.finalize_with_keyframes(package.id(), report, keyframes).map_err(|error| error.to_string())
        });
        let saved = match finalized {
            Ok(metadata) => {
                let extraction = (extracts && video).then_some(canvas_ms);
                self.coordinator
                    .finish_recording(save_transcript, self.library.clone(), package, metadata.audio, extraction);
                Some(id)
            }
            Err(error) => {
                self.notify(format!("Recording could not be finalized: {error}"));
                self.coordinator.stage_reporter(id)(ProcessingStage::FinalizeFailed);
                None
            }
        };

        self.state.phase = Phase::Idle;
        self.state.audio_only = false;
        self.synced = false;
        if let Some(prev_source) = restore_source {
            self.source = prev_source;
        }
        if let Some(prev_camera) = restore_camera {
            self.state.camera = prev_camera;
        }
        if let Some(prev) = restore_input_overlay {
            self.state.input_overlay = prev;
        }
        Ok(saved)
    }

    pub fn save_agent_screenshot(&self, source: &Source, frame: Frame) -> Result<(RecordingId, u32), Refusal> {
        if self.state.phase != Phase::Idle {
            return Err(Refusal::AlreadyRecording);
        }
        let (width, height) = (frame.size.width(), frame.size.height());
        let png = self.media.encode_png(width, height, &frame.image).map_err(err)?;
        let package = self.library.create_recording(NewRecording {
            title: source.title(), source: source.description(), audio: vec![],
        }).map_err(|error| err(error.to_string()))?;
        let id = package.id();
        let saved = self.library.add_screenshot(id, Duration::ZERO, PixelRegion { x: 0, y: 0, width, height }, &png)
            .and_then(|screenshot| self.library.finalize(id, Finalization {
                duration: Duration::ZERO, encoder: "PNG".into(), frames_written: 1, frames_dropped: 0,
            }).map(|_| screenshot.number));
        match saved {
            Ok(number) => Ok((id, number)),
            Err(error) => {
                if let Err(cleanup) = std::fs::remove_dir_all(package.directory()) {
                    self.notify(format!("Cannot clean up unfinished screenshot: {cleanup}"));
                }
                Err(err(error.to_string()).into())
            }
        }
    }

    pub fn save_screenshot(&mut self, capture: RegionCapture<Vec<u8>>) -> Result<(), Refusal> {
        self.save_screenshot_with_pixels(capture).map(drop)
    }

    /// Saves the screenshot and returns the very same cropped BGRA pixels for
    /// the in-app notice, together with the number assigned by the library.
    pub fn save_screenshot_with_pixels(&mut self, capture: RegionCapture<Vec<u8>>) -> Result<(Size, Vec<u8>, u32), Refusal> {
        let id = self.active.as_ref().ok_or(Refusal::NotRecording)?.package.id();
        let r = capture.region;
        let pixels = crop_bgra(&capture.frame, r)
            .ok_or_else(|| err("screenshot not saved: the frame has no pixels"))?;
        let png = self.media.encode_png(r.width, r.height, &pixels)
            .map_err(|e| err(format!("screenshot not saved: {e}")))?;
        let region = PixelRegion { x: r.x, y: r.y, width: r.width, height: r.height };
        let saved = self.library
            .add_screenshot(id, capture.frame.media_time, region, &png)
            .map_err(|error| err(format!("screenshot not saved: {error}")))?;
        Ok((Size::new(r.width, r.height).expect("valid crop"), pixels, saved.number))
    }

    /// Replaces the webcam Picture-in-Picture / fullscreen layer sent to the
    /// video, handing back the replaced layer when no longer shared so its
    /// buffer can be reused.
    pub fn update_camera(&mut self, camera: Option<RgbaLayer>) -> Option<RgbaLayer> {
        let previous = std::mem::replace(&mut self.camera, camera.map(Arc::new));
        self.layer_changed(previous.is_some() || self.camera.is_some());
        previous.and_then(|layer| Arc::try_unwrap(layer).ok())
    }

    /// Replaces the canvas layer sent to the video.
    pub fn update_marks(&mut self, marks: Option<RgbaLayer>) {
        if self.state.frozen && marks.is_some() {
            self.note_canvas_change();
        }
        let changed = self.marks.is_some() || marks.is_some();
        self.marks = marks.map(Arc::new);
        self.layer_changed(changed);
    }

    /// Replaces the cursor trail layer sent to the video.
    pub fn update_trail(&mut self, trail: Option<RgbaLayer>) {
        let changed = self.trail.is_some() || trail.is_some();
        self.trail = trail.map(Arc::new);
        self.layer_changed(changed);
    }

    /// Replaces the click-ripple & keystroke HUD layer sent to the video.
    pub fn update_input_hud(&mut self, input_hud: Option<RgbaLayer>) {
        let changed = self.input_hud.is_some() || input_hud.is_some();
        self.input_hud = input_hud.map(Arc::new);
        self.layer_changed(changed);
    }

    /// Records a structured click/keystroke event only while actively recording
    /// video with the input overlay enabled.
    pub fn record_input_event(&mut self, event: InputEventKind) {
        if self.state.phase != Phase::Recording || !self.state.input_overlay || self.state.audio_only {
            return;
        }
        let Some(active) = self.active.as_mut() else { return };
        if active.events.len() >= MAX_RECORDED_EVENTS {
            return;
        }
        let at_ms = u64::try_from(active.session.position().as_millis()).unwrap_or(u64::MAX);
        active.events.push(InputEvent { at_ms, kind: event });
    }

    /// Tray tooltip, carrying the recording indicator.
    pub fn tooltip(&self) -> String {
        let mut text = String::from("ContextClip: ");
        text.push_str(match (self.state.phase, self.state.audio_only) {
            (Phase::Idle, _) => "idle",
            (Phase::Recording, true) => "● REC (audio)",
            (Phase::Recording, false) => "● REC",
            (Phase::Paused, true) => "❚❚ paused (audio)",
            (Phase::Paused, false) => "❚❚ paused",
        });
        if self.state.frozen {
            text.push_str(", canvas frozen");
        }
        if self.state.trail && !self.state.audio_only {
            text.push_str(", cursor trail");
        }
        text
    }

    pub fn take_notices(&mut self) -> Vec<String> {
        if let Some(active) = self.active.as_mut() {
            for notice in active.session.take_notices() {
                push(&self.notices, notice);
            }
        }
        std::mem::take(&mut *self.notices.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    /// Remembers a frozen-canvas change for key frames: a change within
    /// [`CANVAS_BURST_MS`] of the last one moves it, so each burst of drawing
    /// is kept once, at its end.
    fn note_canvas_change(&mut self) {
        let Some(active) = self.active.as_mut() else { return };
        let at_ms = u64::try_from(active.session.position().as_millis()).unwrap_or(u64::MAX);
        match active.canvas_ms.last_mut() {
            Some(last) if at_ms.saturating_sub(*last) < CANVAS_BURST_MS => *last = at_ms,
            _ => active.canvas_ms.push(at_ms),
        }
    }

    fn unfreeze(&mut self) {
        if let Some(active) = self.active.as_mut() {
            active.session.unfreeze();
        }
        self.state.frozen = false;
        self.update_marks(None);
    }

    fn frame_now(&mut self) -> Frame {
        self.active.as_mut().and_then(|active| active.session.latest_frame()).unwrap_or(ComposedFrame {
            id: 0,
            media_time: Duration::ZERO,
            size: self.screen,
            image: Vec::new(),
        })
    }

    /// Layers bottom to top.
    fn layers(&self) -> impl Iterator<Item = &Arc<RgbaLayer>> {
        [&self.camera, &self.trail, &self.input_hud, &self.agent_marks, &self.marks].into_iter().flatten()
    }

    /// `changed` is false when an absent layer was cleared again: the HUD and
    /// camera clear theirs on every UI sync, which needs no 1080p recomposite.
    fn layer_changed(&mut self, changed: bool) {
        if changed || !self.synced {
            self.push_overlay();
        }
    }

    fn push_overlay(&mut self) {
        if self.state.phase == Phase::Idle {
            self.synced = false;
            return;
        }
        let layers: Vec<&Arc<RgbaLayer>> = self.layers().collect();
        // A size mismatch keeps only the top same-size run; sharing a single
        // contributing layer avoids cloning its pixel buffer.
        let start = (1..layers.len()).rev().find(|&i| layers[i].size() != layers[i - 1].size()).unwrap_or(0);
        let combined = match layers.get(start..).unwrap_or(&[]) {
            [] => None,
            [only] => Some(Arc::clone(only)),
            many => {
                let refs: Vec<&RgbaLayer> = many.iter().map(|layer| layer.as_ref()).collect();
                blend_stack(&refs).map(Arc::new)
            }
        };
        if let Some(active) = self.active.as_mut() {
            active.session.set_overlay(combined);
        }
        self.synced = true;
    }

    fn active_session_mut(&mut self) -> Result<&mut M::Session, SessionError> {
        self.active.as_mut().map(|active| &mut active.session).ok_or_else(|| err("not recording"))
    }
}

impl<M: Media> Drop for RecordingSession<M> {
    fn drop(&mut self) {
        // Stop capture before joining background transcription workers so no
        // WASAPI thread, EngineLease, or whisper-server outlives us.
        if let Some(active) = self.active.take() {
            drop(active.session);
        }
        self.coordinator.wait_all();
    }
}

fn push(notices: &Mutex<Vec<String>>, message: String) {
    notices.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(message);
}

fn err(message: impl Into<String>) -> SessionError {
    SessionError(message.into())
}
