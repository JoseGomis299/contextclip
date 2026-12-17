//! The real recorder backend: a recording's lifecycle against the library.
//!
//! [`LibraryBackend`] owns the order of things — create the package, record
//! into it, finalize with the encoder's report so the video is visible
//! immediately, then transcribe the captured audio on a background thread —
//! and delegates capture to a [`Media`] implementation (`crate::media` on
//! Windows) and Whisper to a [`Transcriber`]. Transcription never affects
//! whether a recording can be finalized.

use std::ffi::OsString;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use recorder_audio::CaptureSource;
use recorder_interaction::{RegionCapture, RgbaLayer, Size};
use recorder_library::{
    AudioSource, Finalization, InputEvent, InputEventKind, InputLog, Library, NewRecording, PixelRegion,
    PruneOutcome, PrunePlan, RecordingId, RecordingPackage, Transcript,
};
pub use recorder_transcribe::TranscriptionStep;
use recorder_transcribe::WhisperEngine;

/// Upper bound on structured input events stored per recording in `events.json`.
const MAX_RECORDED_EVENTS: usize = 50_000;

use crate::backend::{BackendError, Frame, RecorderBackend};
use crate::config::VideoSettings;
use crate::control::{Decision, PruneResult};
use crate::pixels::crop_bgra;
use crate::sources::{AudioSettings, Source, audio_plan};
use crate::status::{STEP_FINALIZE_FAILED, STEP_FINALIZING, StatusState, StatusWriter};
use crate::transcription::{ActiveTranscription, LiveAudioTap, LivePreview, TranscriptionCoordinator};

/// The library folder: `library` (`VIDEO_PROMPTING_LIBRARY`) when set, else
/// `<home>\Videos\VideoPrompting` (`%USERPROFILE%`), as the MCP server does.
pub fn library_root(library: Option<OsString>, home: Option<OsString>) -> PathBuf {
    match library.filter(|root| !root.is_empty()) {
        Some(root) => PathBuf::from(root),
        None => PathBuf::from(home.unwrap_or_default()).join("Videos").join("VideoPrompting"),
    }
}

/// [`library_root`] from this process's environment.
pub fn library_root_from_env() -> PathBuf {
    library_root(std::env::var_os("VIDEO_PROMPTING_LIBRARY"), std::env::var_os("USERPROFILE"))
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

/// Package and optional live-caption audio tap created once opened audio
/// tracks are known.
pub struct StartedPackage {
    pub package: RecordingPackage,
    pub live_tap: Option<LiveAudioTap>,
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
        create: &mut dyn FnMut(&[AudioSource]) -> Result<StartedPackage, String>,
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
/// Keeps the underlying persistent [`WhisperEngine`] (if any) warm across live
/// preview and final transcription; dropping the guard releases the lease so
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

    /// Acquires a session lease for a recording's live preview and/or final
    /// transcription pass. Test doubles without a persistent engine inherit
    /// the default `None`.
    fn begin_session(&self) -> Option<TranscriberSession> {
        None
    }

    /// Starts live-caption preview for one recorded audio track.
    fn start_live(
        &self,
        _source: AudioSource,
        _engine: Option<Arc<WhisperEngine>>,
    ) -> Result<Box<dyn LivePreview>, String> {
        Err("live transcription unavailable".into())
    }

    /// Drains non-fatal operational notices (such as a `whisper-server`
    /// fallback to `whisper-cli`) without blocking on active inference.
    fn take_notices(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Processing milestones after Stop. `Completed`, `SkippedNoAudio`,
/// `TranscriptOff`, `Unavailable`, and `Failed` are terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessingStage {
    Finalized,
    Transcribing { source: AudioSource, step: TranscriptionStep },
    SavingTranscript,
    Completed { has_segments: bool },
    SkippedNoAudio,
    /// The capture setup turned the transcript off: no final pass ran.
    TranscriptOff,
    Unavailable(String),
    Failed(String),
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
    /// Owned after `session` so WASAPI capture threads stop before transcription drops.
    transcription: ActiveTranscription,
}

pub struct LibraryBackend<M: Media> {
    library: Library,
    media: M,
    settings: AudioSettings,
    video: VideoSettings,
    source: Option<Source>,
    active: Option<Active<M::Session>>,
    notices: Arc<Mutex<Vec<String>>>,
    coordinator: TranscriptionCoordinator,
    /// Live preview for the next start only (set by the local capture setup).
    live_once: bool,
    /// Final transcript for the next start; only the capture setup turns it off.
    transcript_once: bool,
    /// `<library>/.status/current.json` for local readers (see `crate::status`).
    status: Arc<StatusWriter>,
}

impl<M: Media> LibraryBackend<M> {
    pub fn new(library: Library, media: M, transcriber: Arc<dyn Transcriber>) -> Self {
        let notices = Arc::default();
        let status = Arc::new(StatusWriter::new(library.root()));
        let coordinator = TranscriptionCoordinator::new(transcriber, Arc::clone(&status), Arc::clone(&notices));
        Self {
            media,
            settings: AudioSettings::default(),
            video: VideoSettings::default(),
            source: None,
            active: None,
            notices,
            coordinator,
            live_once: false,
            transcript_once: true,
            status,
            library,
        }
    }

    pub fn library(&self) -> &Library {
        &self.library
    }

    /// Previews this backend's own library, asks locally, then applies only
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
                "Retention is off. Set [library] retention_days in config.toml and restart Video Prompting.".into()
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
                "Too many candidates to display safely. Increase retention_days, restart Video Prompting, and try again.".into()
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
        let failure = self.status.idle();
        self.report_status_failure(failure);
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

    /// Waits for every background transcription started so far.
    pub fn wait_for_transcriptions(&mut self) {
        self.coordinator.wait_all();
    }

    fn notify(&self, message: String) {
        push(&self.notices, message);
    }

    fn session(&mut self) -> Result<&mut M::Session, BackendError> {
        self.active.as_mut().map(|active| &mut active.session).ok_or_else(|| BackendError("not recording".into()))
    }
}

impl<M: Media> Drop for LibraryBackend<M> {
    fn drop(&mut self) {
        // Stop capture before joining background transcription workers so no
        // WASAPI thread, preview worker, EngineLease, or whisper-server outlives us.
        if let Some(active) = self.active.take() {
            drop(active.session);
            self.coordinator.abort_recording(active.transcription);
        }
        self.coordinator.wait_all();
    }
}

fn push(notices: &Mutex<Vec<String>>, message: String) {
    notices.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(message);
}

fn err(message: impl Into<String>) -> BackendError {
    BackendError(message.into())
}

impl<M: Media> RecorderBackend for LibraryBackend<M> {
    fn start(&mut self) -> Result<(), BackendError> {
        if self.active.is_some() {
            return Err(err("already recording"));
        }
        let source = self.source.clone().ok_or_else(|| err("no recording source selected"))?;
        let audio = audio_plan(&source, &self.settings);
        let live_transcription = std::mem::take(&mut self.live_once);
        let save_transcript = std::mem::replace(&mut self.transcript_once, true);
        let library = &self.library;
        let coordinator = &self.coordinator;
        let mut package = None;
        let mut transcription = None;
        let mut live_notices = Vec::new();
        let mut create = |recorded: &[AudioSource]| {
            let new = NewRecording { title: source.title(), source: source.description(), audio: recorded.to_vec() };
            let created = library.create_recording(new).map_err(|error| error.to_string())?;
            let (active_tx, tx_notices) =
                coordinator.begin_recording(recorded, live_transcription, save_transcript);
            let live_tap = active_tx.tap();
            package = Some(created.clone());
            transcription = Some(active_tx);
            live_notices = tx_notices;
            Ok(StartedPackage { package: created, live_tap })
        };
        let started = match self.media.start(StartRequest { source: &source, audio, video: self.video }, &mut create) {
            Ok(started) => started,
            Err(error) => {
                if let Some(active_tx) = transcription.take() {
                    self.coordinator.abort_recording(active_tx);
                }
                self.coordinator.drain_notices();
                if let Some(orphan) = package {
                    let _ = std::fs::remove_dir_all(orphan.directory());
                }
                return Err(err(format!("cannot start recording: {error}")));
            }
        };
        let package = package.ok_or_else(|| err("cannot start recording: no package was created"))?;
        let transcription =
            transcription.ok_or_else(|| err("cannot start recording: no transcription state created"))?;
        for notice in started.notices.into_iter().chain(live_notices) {
            self.notify(notice);
        }
        let failure = self.status.recording(package.id());
        self.report_status_failure(failure);
        self.active = Some(Active { package, session: started.session, events: Vec::new(), transcription });
        Ok(())
    }

    /// Ends the recording whatever happens: a session that fails to stop or
    /// finalize is reported as a notice, and the shell returns to idle.
    fn stop(&mut self) -> Result<(), BackendError> {
        let Active { package, mut session, events, transcription } =
            self.active.take().ok_or_else(|| err("not recording"))?;
        let failure = self.status.step(package.id(), StatusState::Processing, STEP_FINALIZING);
        self.report_status_failure(failure);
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
        let finalized = stopped
            .and_then(|report| self.library.finalize(package.id(), report).map_err(|error| error.to_string()));
        match finalized {
            Ok(metadata) => {
                self.coordinator
                    .finish_recording(transcription, self.library.clone(), package, metadata.audio);
            }
            Err(error) => {
                self.coordinator.abort_recording(transcription);
                self.notify(format!("Recording could not be finalized: {error}"));
                let failure = self.status.step(package.id(), StatusState::Failed, STEP_FINALIZE_FAILED);
                self.report_status_failure(failure);
            }
        }
        Ok(())
    }

    fn pause(&mut self) -> Result<(), BackendError> {
        if let Some(active) = self.active.as_ref() {
            active.transcription.mark_discontinuity();
        }
        self.session()?.pause().map_err(err)
    }

    fn resume(&mut self) -> Result<(), BackendError> {
        self.session()?.resume().map_err(err)
    }

    fn screenshot(&mut self, capture: RegionCapture<Vec<u8>>) -> Result<(), BackendError> {
        let id = self.active.as_ref().ok_or_else(|| err("not recording"))?.package.id();
        let r = capture.region;
        let pixels = crop_bgra(&capture.frame, r).ok_or_else(|| err("screenshot not saved: the frame has no pixels"))?;
        let png = self.media.encode_png(r.width, r.height, &pixels).map_err(|e| err(format!("screenshot not saved: {e}")))?;
        let region = PixelRegion { x: r.x, y: r.y, width: r.width, height: r.height };
        self.library
            .add_screenshot(id, capture.frame.media_time, region, &png)
            .map(drop)
            .map_err(|error| err(format!("screenshot not saved: {error}")))
    }

    fn freeze(&mut self) -> Result<(), BackendError> {
        self.session()?.freeze().map_err(err)
    }

    fn unfreeze(&mut self) -> Result<(), BackendError> {
        self.session()?.unfreeze();
        Ok(())
    }

    fn set_overlay(&mut self, overlay: Option<Arc<RgbaLayer>>) {
        if let Some(active) = self.active.as_mut() {
            active.session.set_overlay(overlay);
        }
    }

    fn latest_composed_frame(&mut self) -> Option<Frame> {
        self.active.as_mut()?.session.latest_frame()
    }

    fn select_source(&mut self, source: Source) -> Result<(), BackendError> {
        if self.active.is_some() {
            return Err(err("the source cannot change while recording"));
        }
        self.source = Some(source);
        self.live_once = false;
        self.transcript_once = true;
        Ok(())
    }

    fn set_transcript_once(&mut self, save: bool) {
        self.transcript_once = save;
    }

    fn select_source_for_setup(&mut self, source: Source, live_transcription: bool) -> Result<(), BackendError> {
        self.select_source(source)?;
        self.live_once = live_transcription;
        Ok(())
    }

    fn live_caption(&mut self) -> Option<String> {
        let active = self.active.as_mut()?;
        let caption = active.transcription.poll_caption(Instant::now(), &self.notices);
        let failure = self.status.live(active.package.id(), caption.as_deref());
        self.report_status_failure(failure);
        caption
    }

    fn selected_source(&self) -> Option<&Source> {
        self.source.as_ref()
    }

    fn set_audio_settings(&mut self, settings: AudioSettings) {
        self.settings = settings;
    }

    fn set_video_settings(&mut self, settings: VideoSettings) {
        self.video = settings;
    }

    fn frame_size(&self) -> Option<Size> {
        self.active.as_ref().map(|active| active.session.frame_size())
    }

    fn take_notices(&mut self) -> Vec<String> {
        if let Some(active) = self.active.as_mut() {
            for notice in active.session.take_notices() {
                push(&self.notices, notice);
            }
        }
        std::mem::take(&mut *self.notices.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    fn record_input_event(&mut self, event: InputEventKind) {
        let Some(active) = self.active.as_mut() else { return };
        if active.events.len() >= MAX_RECORDED_EVENTS {
            return;
        }
        let at_ms = u64::try_from(active.session.position().as_millis()).unwrap_or(u64::MAX);
        active.events.push(InputEvent { at_ms, kind: event });
    }

    fn finish_background_work(&mut self) {
        self.wait_for_transcriptions();
    }
}
