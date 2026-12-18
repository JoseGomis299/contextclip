//! Local Whisper transcription coordination behind the [`Transcriber`] seam.
//!
//! [`TranscriptionCoordinator`] owns the entire post-Stop processing of a
//! recording: acquiring a refcounted [`WhisperEngine`] lease for the final
//! transcription pass and running it off the UI thread, and extracting key
//! frames and overview grids on a worker of their own. Scene scanning runs
//! in parallel with Whisper; moment selection uses the saved transcript.
//!
//! [`WhisperTranscriber`] shares one warm model across overlapping final passes,
//! shutting down when the last active lease drops.

use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use recorder_library::{AudioSource, KeyframesStatus, Library, RecordingId, RecordingPackage};
use recorder_transcribe::{
    EngineNotice, TranscriptionRequest, TranscriptionStatus, Unavailable,
    WhisperConfig, WhisperEngine,
};

use crate::keyframes::{FrameBackend, extract_keyframes};
use crate::session::{ProcessingStage, ProcessingUpdate, TranscriptOutcome, Transcriber, TranscriberSession, TranscriptionStep};
use crate::status::StatusWriter;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn push_notice(notices: &Mutex<Vec<String>>, message: String) {
    lock(notices).push(message);
}

#[derive(Default)]
struct EnginePool {
    engine: Option<Arc<WhisperEngine>>,
    active_leases: usize,
}

/// Refcounted lease keeping [`WhisperTranscriber`]'s shared [`WhisperEngine`]
/// warm while post-Stop transcription is active.
///
/// Dropping the last lease removes the engine from the pool, drains any
/// pending fallback notice (safe because no active recording or final pass
/// holds a lease), and calls [`WhisperEngine::shutdown`] outside the pool lock.
pub struct EngineLease {
    pool: Arc<Mutex<EnginePool>>,
    notices: Arc<Mutex<Vec<String>>>,
    engine: Arc<WhisperEngine>,
}

impl EngineLease {
    /// Returns the shared [`WhisperEngine`] backed by this lease.
    pub fn engine(&self) -> Arc<WhisperEngine> {
        Arc::clone(&self.engine)
    }
}

impl Drop for EngineLease {
    fn drop(&mut self) {
        let to_shutdown = {
            let mut state = lock(&self.pool);
            state.active_leases = state.active_leases.saturating_sub(1);
            if state.active_leases == 0 {
                state.engine.take()
            } else {
                None
            }
        };
        if let Some(engine) = to_shutdown {
            drain_engine_notice(&engine, &self.notices);
            engine.shutdown();
        }
    }
}

fn drain_engine_notice(engine: &WhisperEngine, notices: &Mutex<Vec<String>>) {
    if let Some(notice @ EngineNotice::ServerFallback { .. }) = engine.take_notice() {
        push_notice(notices, notice.to_string());
    }
}

/// Runs post-Stop transcription and key-frame extraction and reaps
/// completed workers.
pub struct TranscriptionCoordinator {
    transcriber: Arc<dyn Transcriber>,
    /// Key frames are extracted only with a backend.
    frames: Option<Arc<dyn FrameBackend>>,
    status: Arc<StatusWriter>,
    notices: Arc<Mutex<Vec<String>>>,
    processing: Option<Sender<ProcessingUpdate>>,
    workers: Vec<JoinHandle<()>>,
}

impl TranscriptionCoordinator {
    pub(crate) fn new(
        transcriber: Arc<dyn Transcriber>,
        status: Arc<StatusWriter>,
        notices: Arc<Mutex<Vec<String>>>,
    ) -> Self {
        Self {
            transcriber,
            frames: None,
            status,
            notices,
            processing: None,
            workers: Vec::new(),
        }
    }

    pub fn set_frame_backend(&mut self, frames: Arc<dyn FrameBackend>) {
        self.frames = Some(frames);
    }

    /// Whether video recordings get key frames after Stop.
    pub fn extracts_keyframes(&self) -> bool {
        self.frames.is_some()
    }

    pub fn subscribe(&mut self) -> Receiver<ProcessingUpdate> {
        let (sender, receiver) = mpsc::channel();
        self.processing = Some(sender);
        receiver
    }

    pub fn has_in_flight(&self) -> bool {
        self.workers.iter().any(|job| !job.is_finished())
    }

    pub fn drain_notices(&self) {
        drain_transcriber_notices(self.transcriber.as_ref(), &self.notices);
    }

    /// Runs post-Stop transcription off the UI thread and, with
    /// `keyframes` (the frozen-canvas changes seen while recording; the
    /// recording's `keyframes` status must already be `pending`), key-frame
    /// extraction on its own worker in parallel.
    pub fn finish_recording(
        &mut self,
        save_transcript: bool,
        library: Library,
        package: RecordingPackage,
        audio: Vec<AudioSource>,
        keyframes: Option<Vec<u64>>,
    ) {
        self.reap_finished();
        let id = package.id();
        let report = self.stage_reporter(id);
        report(ProcessingStage::Finalized);
        // Reported before any transcription outcome, so the recording never
        // looks fully processed while extraction is still to run.
        let transcription_finished = if let (Some(canvas), Some(frames)) = (keyframes, self.frames.clone()) {
            let (sender, receiver) = if save_transcript && !audio.is_empty() {
                let (sender, receiver) = mpsc::channel();
                (Some(sender), Some(receiver))
            } else {
                (None, None)
            };
            self.start_extraction(frames, library.clone(), id, canvas, receiver, report.clone());
            sender
        } else {
            None
        };
        if audio.is_empty() {
            report(ProcessingStage::SkippedNoAudio);
            return;
        }
        if !save_transcript {
            // No final pass and no transcript.json; audio files remain.
            report(ProcessingStage::TranscriptOff);
            return;
        }
        let transcriber = Arc::clone(&self.transcriber);
        let notices = Arc::clone(&self.notices);
        let report_worker = report.clone();
        let spawned = std::thread::Builder::new().name("transcription".into()).spawn(move || {
            // Hold one lease across all audio sources in this final pass.
            let session = transcriber.begin_session();
            let terminal = match transcribe_recording(transcriber.as_ref(), &package, &audio, &report_worker) {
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
            // whisper-server is already shut down and reaped by completion.
            drop(session);
            drain_transcriber_notices(transcriber.as_ref(), &notices);
            if let ProcessingStage::Unavailable(message) | ProcessingStage::Failed(message) = &terminal {
                push_notice(&notices, message.clone());
            }
            report_worker(terminal);
            if let Some(finished) = transcription_finished {
                let _ = finished.send(());
            }
        });
        match spawned {
            Ok(handle) => self.workers.push(handle),
            Err(error) => {
                self.drain_notices();
                let message = format!("Transcription failed: {error}");
                push_notice(&self.notices, message.clone());
                report(ProcessingStage::Failed(message));
            }
        }
    }

    fn start_extraction(
        &mut self,
        frames: Arc<dyn FrameBackend>,
        library: Library,
        id: RecordingId,
        canvas: Vec<u64>,
        transcription_finished: Option<Receiver<()>>,
        report: impl Fn(ProcessingStage) + Clone + Send + 'static,
    ) {
        report(ProcessingStage::ExtractingKeyframes);
        let notices = Arc::clone(&self.notices);
        let (worker_library, worker_notices, worker_report) = (library.clone(), Arc::clone(&notices), report.clone());
        let spawned = std::thread::Builder::new().name("keyframes".into()).spawn(move || {
            // A panic must still resolve `pending`: readers wait on it.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                extract_keyframes(frames.as_ref(), &worker_library, id, &canvas, transcription_finished)
            }))
            .unwrap_or_else(|panic| Err(format!("extraction stopped unexpectedly: {}", panic_message(panic.as_ref()))));
            finish_extraction(outcome, &worker_library, id, &worker_notices, &worker_report);
        });
        match spawned {
            Ok(handle) => self.workers.push(handle),
            Err(error) => finish_extraction(Err(format!("cannot start: {error}")), &library, id, &notices, &report),
        }
    }

    pub fn wait_all(&mut self) {
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }

    fn stage_reporter(&self, id: RecordingId) -> impl Fn(ProcessingStage) + Clone + Send + 'static {
        let sender = self.processing.clone();
        let status = Arc::clone(&self.status);
        let notices = Arc::clone(&self.notices);
        move |stage: ProcessingStage| {
            if let Some(message) = status.stage(id, &stage) {
                push_notice(&notices, message);
            }
            if let Some(sender) = &sender {
                let _ = sender.send(ProcessingUpdate { id, stage });
            }
        }
    }

    fn reap_finished(&mut self) {
        let mut pending = Vec::with_capacity(self.workers.len());
        for handle in self.workers.drain(..) {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                pending.push(handle);
            }
        }
        self.workers = pending;
    }
}

impl Drop for TranscriptionCoordinator {
    fn drop(&mut self) {
        self.wait_all();
    }
}

/// Publishes the extraction outcome; a failure is non-fatal: the recording
/// keeps its video and metadata, and `keyframes` becomes `failed`.
fn finish_extraction(
    outcome: Result<KeyframesStatus, String>,
    library: &Library,
    id: RecordingId,
    notices: &Mutex<Vec<String>>,
    report: &impl Fn(ProcessingStage),
) {
    match outcome {
        Ok(status) => report(ProcessingStage::KeyframesReady { count: status.count, pages: status.pages }),
        Err(why) => {
            let message = format!("Key frames not extracted: {why}");
            if let Err(error) = library.set_keyframes_status(id, KeyframesStatus::failed(why)) {
                push_notice(notices, format!("Key frame status not saved: {error}"));
            }
            push_notice(notices, message.clone());
            report(ProcessingStage::KeyframesFailed(message));
        }
    }
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}

fn drain_transcriber_notices(transcriber: &dyn Transcriber, notices: &Mutex<Vec<String>>) {
    for notice in transcriber.take_notices() {
        push_notice(notices, notice);
    }
}

fn transcribe_recording(
    transcriber: &dyn Transcriber,
    package: &RecordingPackage,
    audio: &[AudioSource],
    report: &impl Fn(ProcessingStage),
) -> TranscriptOutcome {
    let run = |wav: &Path, source| {
        transcriber.transcribe_audio(wav, source, &mut |step| {
            report(ProcessingStage::Transcribing { source, step });
        })
    };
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
        let wav = if package.video().is_file() {
            crate::session::video_loopback_wav(package)
        } else {
            package.system_audio()
        };
        if wav.is_file() {
            return run(&wav, source);
        }
    }
    match empty_narration {
        Some(transcript) => TranscriptOutcome::Completed(transcript),
        None => TranscriptOutcome::Unavailable("no recorded WAV is available".into()),
    }
}

/// Transcribes captured audio with whisper.cpp via a session-scoped persistent
/// [`WhisperEngine`], configured by `VIDEO_PROMPTING_WHISPER_CLI` /
/// `VIDEO_PROMPTING_WHISPER_MODEL` (or `%LOCALAPPDATA%\video-prompting\whisper\`)
/// unless an explicit [`WhisperConfig`] is provided.
#[derive(Default)]
pub struct WhisperTranscriber {
    config: Option<WhisperConfig>,
    pool: Arc<Mutex<EnginePool>>,
    notices: Arc<Mutex<Vec<String>>>,
}

impl WhisperTranscriber {
    /// Resolves the installation from the environment when starting a session.
    pub fn from_env() -> Self {
        Self::default()
    }

    pub fn with_config(config: WhisperConfig) -> Self {
        Self { config: Some(config), pool: Arc::default(), notices: Arc::default() }
    }

    /// Acquires a refcounted lease on the shared [`WhisperEngine`], creating
    /// one if idle or reusing the currently active one across overlapping
    /// final transcription work.
    pub fn acquire_lease(&self) -> Result<EngineLease, Unavailable> {
        {
            let mut state = lock(&self.pool);
            if let Some(engine) = state.engine.clone() {
                state.active_leases += 1;
                return Ok(EngineLease {
                    pool: Arc::clone(&self.pool),
                    notices: Arc::clone(&self.notices),
                    engine,
                });
            }
        }
        // Resolve and verify config outside the pool lock.
        let config = match &self.config {
            Some(config) => {
                config.check()?;
                config.clone()
            }
            None => WhisperConfig::from_env()?,
        };
        let mut state = lock(&self.pool);
        let engine = match &state.engine {
            Some(existing) => Arc::clone(existing),
            None => {
                let created = Arc::new(WhisperEngine::new(config));
                state.engine = Some(Arc::clone(&created));
                created
            }
        };
        state.active_leases += 1;
        Ok(EngineLease {
            pool: Arc::clone(&self.pool),
            notices: Arc::clone(&self.notices),
            engine,
        })
    }

    /// Returns whether a persistent [`WhisperEngine`] is currently held in the pool.
    /// Does not touch `WhisperEngine`'s inference lock.
    pub fn has_active_engine(&self) -> bool {
        lock(&self.pool).engine.is_some()
    }

    /// Returns the number of currently active leases on the shared engine.
    pub fn active_leases(&self) -> usize {
        lock(&self.pool).active_leases
    }
}

impl Transcriber for WhisperTranscriber {
    fn transcribe(&self, narration: &Path) -> TranscriptOutcome {
        self.transcribe_audio(narration, AudioSource::Microphone, &mut |_| {})
    }

    fn transcribe_audio(
        &self,
        wav: &Path,
        source: AudioSource,
        step: &mut dyn FnMut(TranscriptionStep),
    ) -> TranscriptOutcome {
        let lease = match self.acquire_lease() {
            Ok(lease) => lease,
            Err(why) => {
                step(TranscriptionStep::CheckingInstallation);
                return TranscriptOutcome::Unavailable(unavailable_reason(&why));
            }
        };
        // Captured WAVs start at media time zero (gaps are silence).
        let request =
            TranscriptionRequest { wav: wav.to_path_buf(), source, media_origin: Duration::ZERO };
        let engine = lease.engine();
        let outcome = match engine.transcribe_with_steps(&request, step) {
            Ok(TranscriptionStatus::Completed(transcript)) => {
                TranscriptOutcome::Completed(transcript)
            }
            Ok(TranscriptionStatus::Unavailable(why)) => {
                TranscriptOutcome::Unavailable(unavailable_reason(&why))
            }
            Err(error) => TranscriptOutcome::Failed(error.to_string()),
        };
        drain_engine_notice(&engine, &self.notices);
        drop(lease);
        outcome
    }

    fn begin_session(&self) -> Option<TranscriberSession> {
        let lease = self.acquire_lease().ok()?;
        let engine = lease.engine();
        Some(TranscriberSession::new(Some(engine), Box::new(lease)))
    }

    fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.notices))
    }
}

pub fn unavailable_reason(why: &Unavailable) -> String {
    match why {
        Unavailable::CliNotConfigured => "set VIDEO_PROMPTING_WHISPER_CLI to the whisper-cli executable".into(),
        Unavailable::ModelNotConfigured => "set VIDEO_PROMPTING_WHISPER_MODEL to a ggml model file".into(),
        Unavailable::CliNotFound(path) => format!("whisper-cli not found at {}", path.display()),
        Unavailable::ModelNotFound(path) => format!("Whisper model not found at {}", path.display()),
    }
}
