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
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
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
use crate::transcription::{PreviewReuseDecision, PreviewSummary, evaluate_preview_reuse};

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
    pub live_transcription: bool,
    /// Optional shared persistent Whisper engine for live preview so the
    /// post-Stop final pass can reuse the already-warm server without
    /// reloading the model.
    pub live_engine: Option<Arc<WhisperEngine>>,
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

/// Output of [`MediaSession::stop_with_handoff`], bundling finalization with
/// the post-audio-stop [`PreviewSummary`] and any deferred cleanup (such as a
/// cancelled `LiveWhisper` worker) so the UI thread never blocks joining a
/// preview worker that may be queued behind an overlapping Final pass.
pub struct StoppedSession {
    pub finalization: Result<Finalization, String>,
    pub preview_summary: Option<PreviewSummary>,
    pub cleanup: Option<Box<dyn Send>>,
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
    fn live_caption(&mut self) -> Option<String> {
        None
    }
    /// One-time summaries for the user, taken just before [`Self::stop`].
    fn closing_notices(&mut self) -> Vec<String> {
        Vec::new()
    }
    /// Summary of what the live preview observed during this recording, taken
    /// just before [`Self::stop`] to evaluate lossless preview reuse.
    fn preview_summary(&mut self) -> Option<PreviewSummary> {
        None
    }
    /// Takes any deferred background cleanup (such as a cancelled `LiveWhisper`
    /// worker) to be dropped off the UI thread.
    fn take_cleanup(&mut self) -> Option<Box<dyn Send>> {
        None
    }
    /// Stops (also while paused) and finishes every file of the package.
    fn stop(self) -> Result<Finalization, String>;
    /// Stops the session and hands off post-audio-stop preview summary and
    /// deferred cleanup without blocking the caller on preview worker joins.
    fn stop_with_handoff(mut self) -> StoppedSession
    where
        Self: Sized,
    {
        let preview_summary = self.preview_summary();
        let cleanup = self.take_cleanup();
        let finalization = self.stop();
        StoppedSession { finalization, preview_summary, cleanup }
    }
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
    /// Keeps the persistent Whisper engine warm across live preview and Stop.
    transcription_session: Option<TranscriberSession>,
    /// False when the capture setup turned the transcript off for this recording.
    save_transcript: bool,
}

pub struct LibraryBackend<M: Media> {
    library: Library,
    media: M,
    transcriber: Arc<dyn Transcriber>,
    settings: AudioSettings,
    video: VideoSettings,
    source: Option<Source>,
    active: Option<Active<M::Session>>,
    notices: Arc<Mutex<Vec<String>>>,
    processing: Option<Sender<ProcessingUpdate>>,
    transcriptions: Vec<JoinHandle<()>>,
    /// Live preview for the next start only (set by the local capture setup).
    live_once: bool,
    /// Final transcript for the next start; only the capture setup turns it off.
    transcript_once: bool,
    /// `<library>/.status/current.json` for local readers (see `crate::status`).
    status: Arc<StatusWriter>,
}

impl<M: Media> LibraryBackend<M> {
    pub fn new(library: Library, media: M, transcriber: Arc<dyn Transcriber>) -> Self {
        Self {
            media,
            transcriber,
            settings: AudioSettings::default(),
            video: VideoSettings::default(),
            source: None,
            active: None,
            notices: Arc::default(),
            processing: None,
            transcriptions: Vec::new(),
            live_once: false,
            transcript_once: true,
            status: Arc::new(StatusWriter::new(library.root())),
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
        let busy = || self.active.is_some() || self.transcriptions.iter().any(|job| !job.is_finished());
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
        let (sender, receiver) = mpsc::channel();
        self.processing = Some(sender);
        receiver
    }

    /// Waits for every background transcription started so far.
    pub fn wait_for_transcriptions(&mut self) {
        for handle in self.transcriptions.drain(..) {
            let _ = handle.join();
        }
    }

    fn notify(&self, message: String) {
        push(&self.notices, message);
    }

    fn session(&mut self) -> Result<&mut M::Session, BackendError> {
        self.active.as_mut().map(|active| &mut active.session).ok_or_else(|| BackendError("not recording".into()))
    }

    fn reap_finished_transcriptions(&mut self) {
        let mut pending = Vec::with_capacity(self.transcriptions.len());
        for handle in self.transcriptions.drain(..) {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                pending.push(handle);
            }
        }
        self.transcriptions = pending;
    }

    fn drain_transcriber_notices(&self) {
        for notice in self.transcriber.take_notices() {
            self.notify(notice);
        }
    }

    /// Releases deferred session cleanup (e.g. a cancelled `LiveWhisper` worker
    /// that might be waiting behind an overlapping Final pass) and its
    /// `TranscriberSession` off the UI thread when no transcription runs.
    fn defer_cleanup(
        &mut self,
        cleanup: Option<Box<dyn Send>>,
        transcription_session: Option<TranscriberSession>,
    ) {
        if cleanup.is_none() {
            drop(transcription_session);
            self.drain_transcriber_notices();
            return;
        }
        self.reap_finished_transcriptions();
        let (transcriber, notices) = (Arc::clone(&self.transcriber), Arc::clone(&self.notices));
        let spawned = std::thread::Builder::new().name("transcription-cleanup".into()).spawn(move || {
            // Join/drop any cancelled live preview worker BEFORE releasing the
            // engine lease so its Arc<WhisperEngine> is dropped first.
            drop(cleanup);
            drop(transcription_session);
            for notice in transcriber.take_notices() {
                push(&notices, notice);
            }
        });
        match spawned {
            Ok(handle) => self.transcriptions.push(handle),
            Err(_) => {
                // `cleanup` and `transcription_session` were moved into the closure
                // and dropped cleanly when spawn failed.
                self.drain_transcriber_notices();
            }
        }
    }

    fn transcribe_in_background(
        &mut self,
        package: RecordingPackage,
        audio: Vec<AudioSource>,
        transcription_session: Option<TranscriberSession>,
        preview_summary: Option<PreviewSummary>,
        cleanup: Option<Box<dyn Send>>,
        save_transcript: bool,
    ) {
        self.reap_finished_transcriptions();
        let id = package.id();
        let sender = self.processing.clone();
        let (status, status_notices) = (Arc::clone(&self.status), Arc::clone(&self.notices));
        let report = move |stage: ProcessingStage| {
            if let Some(message) = status.stage(id, &stage) {
                push(&status_notices, message);
            }
            if let Some(sender) = &sender {
                let _ = sender.send(ProcessingUpdate { id, stage });
            }
        };
        report(ProcessingStage::Finalized);
        if audio.is_empty() {
            self.defer_cleanup(cleanup, transcription_session);
            report(ProcessingStage::SkippedNoAudio);
            return;
        }
        if !save_transcript {
            // No final pass and no transcript.json; the audio files stay. The
            // terminal stage is published now so no reader waits for Whisper.
            self.defer_cleanup(cleanup, transcription_session);
            report(ProcessingStage::TranscriptOff);
            return;
        }
        let library = self.library.clone();
        let (transcriber, notices) = (Arc::clone(&self.transcriber), Arc::clone(&self.notices));
        let report_worker = report.clone();
        let spawned = std::thread::Builder::new().name("transcription".into()).spawn(move || {
            // Drop any cancelled preview handle off the UI thread first so
            // LiveWhisper::drop joins here (not on the UI thread) before the
            // final pass runs and before the engine lease is released.
            drop(cleanup);
            // Reuse the recording's warm engine lease when live preview ran, or
            // acquire one here for live-off recordings so multi-track fallbacks
            // stay warm and shut down cleanly when this worker exits.
            let session = transcription_session.or_else(|| transcriber.begin_session());
            let terminal = match transcribe_recording(
                transcriber.as_ref(),
                &package,
                &audio,
                preview_summary.as_ref(),
                &report_worker,
            ) {
                TranscriptOutcome::Completed(transcript) => {
                    report_worker(ProcessingStage::SavingTranscript);
                    match library.write_transcript(id, &transcript) {
                        Ok(()) => ProcessingStage::Completed { has_segments: !transcript.segments.is_empty() },
                        Err(error) => ProcessingStage::Failed(format!("Transcript not saved: {error}")),
                    }
                }
                TranscriptOutcome::Unavailable(why) => {
                    ProcessingStage::Unavailable(format!("Transcription unavailable: {why}"))
                }
                TranscriptOutcome::Failed(why) => ProcessingStage::Failed(format!("Transcription failed: {why}")),
            };
            // Release the lease before publishing the terminal stage so any idle
            // whisper-server is already shut down and reaped by the time callers
            // observe completion.
            drop(session);
            for notice in transcriber.take_notices() {
                push(&notices, notice);
            }
            if let ProcessingStage::Unavailable(message) | ProcessingStage::Failed(message) = &terminal {
                push(&notices, message.clone());
            }
            report_worker(terminal);
        });
        match spawned {
            Ok(handle) => self.transcriptions.push(handle),
            Err(error) => {
                self.drain_transcriber_notices();
                let message = format!("Transcription failed: {error}");
                self.notify(message.clone());
                report(ProcessingStage::Failed(message));
            }
        }
    }
}

impl<M: Media> Drop for LibraryBackend<M> {
    fn drop(&mut self) {
        // Stop any active capture/live preview first so its session lease is
        // released before joining every background transcription/cleanup thread;
        // guarantees no detached thread, EngineLease, or whisper-server outlives
        // the backend.
        self.active = None;
        self.wait_for_transcriptions();
    }
}

fn transcribe_recording(
    transcriber: &dyn Transcriber,
    package: &RecordingPackage,
    audio: &[AudioSource],
    preview_summary: Option<&PreviewSummary>,
    report: &impl Fn(ProcessingStage),
) -> TranscriptOutcome {
    if let Some(summary) = preview_summary
        && let PreviewReuseDecision::ReuseTranscript(transcript) =
            evaluate_preview_reuse(summary, audio)
    {
        return TranscriptOutcome::Completed(transcript);
    }
    let run = |wav: &Path, source| {
        transcriber.transcribe_audio(wav, source, &mut |step| {
            report(ProcessingStage::Transcribing { source, step });
        })
    };
    // Keep narration as the primary transcript (it is also used for dictation).
    // Try loopback if narration is absent or Whisper returned no segments.
    let narration = package.narration();
    let mut empty_narration = None;
    if audio.contains(&AudioSource::Microphone) && narration.is_file() {
        match run(&narration, AudioSource::Microphone) {
            TranscriptOutcome::Completed(transcript) if transcript.segments.is_empty() => {
                empty_narration = Some(transcript);
            }
            outcome => return outcome,
        }
    }
    if let Some(&source) = audio.iter().find(|&&source| source != AudioSource::Microphone) {
        let wav = if package.video().is_file() { video_loopback_wav(package) } else { package.system_audio() };
        if wav.is_file() {
            return run(&wav, source);
        }
    }
    match empty_narration {
        Some(transcript) => TranscriptOutcome::Completed(transcript),
        None => TranscriptOutcome::Unavailable("no recorded WAV is available".into()),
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
        // Acquire a persistent engine lease before capture starts only when live
        // preview is enabled and audio is planned; otherwise the post-Stop worker
        // acquires its own lease so VRAM is never held idle during recording.
        let mut transcription_session = (live_transcription && !audio.is_empty())
            .then(|| self.transcriber.begin_session())
            .flatten();
        let live_engine = transcription_session.as_ref().and_then(TranscriberSession::engine);
        let library = &self.library;
        let mut package = None;
        let mut recorded_any_audio = false;
        let mut create = |recorded: &[AudioSource]| {
            recorded_any_audio = !recorded.is_empty();
            let new = NewRecording { title: source.title(), source: source.description(), audio: recorded.to_vec() };
            let created = library.create_recording(new).map_err(|error| error.to_string())?;
            package = Some(created.clone());
            Ok(created)
        };
        let started = match self.media.start(
            StartRequest { source: &source, audio, video: self.video, live_transcription, live_engine },
            &mut create,
        ) {
            Ok(started) => started,
            Err(error) => {
                drop(transcription_session);
                self.drain_transcriber_notices();
                if let Some(orphan) = package {
                    let _ = std::fs::remove_dir_all(orphan.directory());
                }
                return Err(err(format!("cannot start recording: {error}")));
            }
        };
        if !recorded_any_audio {
            transcription_session = None;
            self.drain_transcriber_notices();
        }
        let package = package.ok_or_else(|| err("cannot start recording: no package was created"))?;
        for notice in started.notices {
            self.notify(notice);
        }
        let failure = self.status.recording(package.id());
        self.report_status_failure(failure);
        self.active = Some(Active {
            package, session: started.session, events: Vec::new(), transcription_session, save_transcript,
        });
        Ok(())
    }

    /// Ends the recording whatever happens: a session that fails to stop or
    /// finalize is reported as a notice, and the shell returns to idle.
    fn stop(&mut self) -> Result<(), BackendError> {
        let Active { package, mut session, events, transcription_session, save_transcript } =
            self.active.take().ok_or_else(|| err("not recording"))?;
        let failure = self.status.step(package.id(), StatusState::Processing, STEP_FINALIZING);
        self.report_status_failure(failure);
        for notice in session.take_notices().into_iter().chain(session.closing_notices()) {
            self.notify(notice);
        }
        let StoppedSession { finalization: stopped, preview_summary, cleanup } =
            session.stop_with_handoff();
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
                self.transcribe_in_background(
                    package,
                    metadata.audio,
                    transcription_session,
                    preview_summary,
                    cleanup,
                    save_transcript,
                )
            }
            Err(error) => {
                self.defer_cleanup(cleanup, transcription_session);
                self.notify(format!("Recording could not be finalized: {error}"));
                let failure = self.status.step(package.id(), StatusState::Failed, STEP_FINALIZE_FAILED);
                self.report_status_failure(failure);
            }
        }
        Ok(())
    }

    fn pause(&mut self) -> Result<(), BackendError> {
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
        let caption = active.session.live_caption();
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
