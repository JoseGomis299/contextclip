//! Local Whisper transcription coordination behind the [`Transcriber`] seam.
//!
//! [`TranscriptionCoordinator`] owns the entire transcription lifecycle for a
//! recording: acquiring a refcounted [`WhisperEngine`] lease when needed,
//! starting live-caption preview with a non-blocking [`LiveAudioTap`] for the
//! media layer, shutting down cancelled preview workers off the UI thread, and
//! executing the post-Stop final pass.
//!
//! [`WhisperTranscriber`] backs [`Transcriber`] in production with a
//! refcounted persistent `whisper-server` pool so live preview and the final
//! pass share one warm model without reloading VRAM, shutting down immediately
//! when the last active lease drops.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use recorder_library::{AudioSource, Library, RecordingId, RecordingPackage, Transcript};
use recorder_transcribe::{
    EngineNotice, LiveUpdate, LiveWhisper, TranscriptionRequest, TranscriptionStatus, Unavailable,
    WhisperConfig, WhisperEngine,
};

use crate::session::{ProcessingStage, ProcessingUpdate, TranscriptOutcome, Transcriber, TranscriberSession, TranscriptionStep};
use crate::status::StatusWriter;

/// A live caption older than this (about two preview windows without speech)
/// is cleared instead of remaining stale on screen.
const CAPTION_STALE_AFTER: Duration = Duration::from_secs(9);

/// Longest live caption shown on screen; older words scroll off the left.
pub(crate) const LIVE_CAPTION_CHARS: usize = 120;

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
/// warm while a recording (live preview) and/or post-Stop final transcription
/// is active.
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

/// Live-caption worker interface behind [`Transcriber::start_live`].
pub trait LivePreview: Send + Sync {
    fn try_push(&self, samples: &[f32], sample_rate: u32, channels: u16, media_time: Duration) -> bool;
    fn mark_discontinuity(&self);
    fn cancel(&self);
    fn try_update(&self) -> Option<LiveUpdate>;
}

impl LivePreview for LiveWhisper {
    fn try_push(&self, samples: &[f32], sample_rate: u32, channels: u16, media_time: Duration) -> bool {
        LiveWhisper::try_push(self, samples, sample_rate, channels, media_time)
    }

    fn mark_discontinuity(&self) {
        LiveWhisper::mark_discontinuity(self);
    }

    fn cancel(&self) {
        LiveWhisper::cancel(self);
    }

    fn try_update(&self) -> Option<LiveUpdate> {
        LiveWhisper::try_update(self)
    }
}

/// Non-blocking audio tap handed to the media capture layer.
///
/// Holds only a [`Weak`] reference to the live preview worker so capture
/// threads never own or drop the final `Arc<dyn LivePreview>` handle.
#[derive(Clone)]
pub struct LiveAudioTap {
    source: AudioSource,
    preview: Weak<dyn LivePreview>,
    cancelled: Arc<AtomicBool>,
}

impl LiveAudioTap {
    pub fn source(&self) -> AudioSource {
        self.source
    }

    pub fn push(&self, sample_rate: u32, channels: u16, media_time: Duration, samples: &[f32]) -> bool {
        if self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        let Some(preview) = self.preview.upgrade() else {
            return false;
        };
        preview.try_push(samples, sample_rate, channels, media_time)
    }

    pub fn mark_discontinuity(&self) {
        if let Some(preview) = self.preview.upgrade() {
            preview.mark_discontinuity();
        }
    }

    /// Cancels the live preview (for example on video encoder overrun). Returns
    /// `true` once on the first cancellation so callers only emit one notice.
    pub fn cancel(&self) -> bool {
        let was_cancelled = self.cancelled.swap(true, Ordering::AcqRel);
        if let Some(preview) = self.preview.upgrade() {
            preview.cancel();
        }
        !was_cancelled
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Transcription state owned by an active recording while capturing.
pub struct ActiveTranscription {
    live: Option<Arc<dyn LivePreview>>,
    tap: Option<LiveAudioTap>,
    cancelled: Arc<AtomicBool>,
    caption: Option<(String, Instant)>,
    lease: Option<TranscriberSession>,
    save_transcript: bool,
}

impl ActiveTranscription {
    pub fn tap(&self) -> Option<LiveAudioTap> {
        self.tap.clone()
    }

    pub fn cancel_live(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(live) = &self.live {
            live.cancel();
        }
        self.tap = None;
        self.caption = None;
    }

    pub fn mark_discontinuity(&self) {
        if let Some(tap) = &self.tap {
            tap.mark_discontinuity();
        }
    }

    /// Polls any new provisional live caption, clears stale captions after
    /// [`CAPTION_STALE_AFTER`], and emits any non-fatal preview notices.
    pub fn poll_caption(&mut self, now: Instant, notices: &Mutex<Vec<String>>) -> Option<String> {
        let mut stop_preview = self.cancelled.load(Ordering::Acquire);
        if let Some(live) = &self.live
            && !stop_preview
        {
            match live.try_update() {
                Some(LiveUpdate::Transcript(transcript)) => {
                    if let Some(caption) = live_caption_text(&transcript) {
                        self.caption = Some((caption, now));
                    }
                }
                Some(LiveUpdate::Unavailable(why)) => {
                    push_notice(notices, format!("Live transcription unavailable: {}", unavailable_reason(&why)));
                    stop_preview = true;
                }
                Some(LiveUpdate::Failed(error)) => {
                    push_notice(notices, format!("Live transcription stopped: {error}"));
                    stop_preview = true;
                }
                None => {}
            }
        }
        if stop_preview {
            self.cancel_live();
            // Still drain `self.live`? Keep `Arc` until Stop/abort so UI thread never joins.
            self.live_disabled_caption();
            return None;
        }
        if self.caption.as_ref().is_some_and(|(_, at)| now.saturating_duration_since(*at) >= CAPTION_STALE_AFTER) {
            self.caption = None;
        }
        self.caption.as_ref().map(|(caption, _)| caption.clone())
    }

    fn live_disabled_caption(&mut self) {
        self.caption = None;
    }
}

/// Coordinates local Whisper engine leasing, live preview tapping, off-UI
/// worker cleanup, and post-Stop final transcription across recordings.
pub struct TranscriptionCoordinator {
    transcriber: Arc<dyn Transcriber>,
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
            status,
            notices,
            processing: None,
            workers: Vec::new(),
        }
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
        for notice in self.transcriber.take_notices() {
            push_notice(&self.notices, notice);
        }
    }

    /// Acquires a warm engine lease and starts live preview (if enabled and
    /// audio actually opened) for one recording.
    pub fn begin_recording(
        &self,
        recorded: &[AudioSource],
        live_transcription: bool,
        save_transcript: bool,
    ) -> (ActiveTranscription, Vec<String>) {
        let mut startup_notices = Vec::new();
        if recorded.is_empty() || !live_transcription {
            return (
                ActiveTranscription {
                    live: None,
                    tap: None,
                    cancelled: Arc::new(AtomicBool::new(false)),
                    caption: None,
                    lease: None,
                    save_transcript,
                },
                startup_notices,
            );
        }
        // Acquire a persistent engine lease before capture starts only when live
        // preview is enabled; otherwise the post-Stop worker acquires its own
        // lease so VRAM is never held idle during recording.
        let lease = self.transcriber.begin_session();
        let engine = lease.as_ref().and_then(TranscriberSession::engine);
        let started = preview_source(recorded).and_then(|source| {
            match self.transcriber.start_live(source, engine) {
                Ok(preview) => Some((source, preview)),
                Err(error) => {
                    startup_notices.push(format!("Live transcription unavailable: {error}"));
                    None
                }
            }
        });
        let cancelled = Arc::new(AtomicBool::new(false));
        let (live, tap, lease) = match started {
            Some((source, preview)) => {
                let preview: Arc<dyn LivePreview> = Arc::from(preview);
                let tap = LiveAudioTap {
                    source,
                    preview: Arc::downgrade(&preview),
                    cancelled: Arc::clone(&cancelled),
                };
                (Some(preview), Some(tap), lease)
            }
            None => {
                drop(lease);
                self.drain_notices();
                (None, None, None)
            }
        };
        (
            ActiveTranscription { live, tap, cancelled, caption: None, lease, save_transcript },
            startup_notices,
        )
    }

    /// Aborts transcription resources for a failed start or unfinalized stop
    /// without blocking the UI thread on preview worker joins.
    pub fn abort_recording(&mut self, mut active: ActiveTranscription) {
        active.cancel_live();
        self.defer_cleanup(active.live.take(), active.lease.take());
    }

    /// Hands off finalization results and runs post-Stop transcription off the
    /// UI thread (never blocking on preview worker joins).
    pub fn finish_recording(
        &mut self,
        mut active: ActiveTranscription,
        library: Library,
        package: RecordingPackage,
        audio: Vec<AudioSource>,
    ) {
        active.cancel_live();
        self.reap_finished();
        let id = package.id();
        let report = self.stage_reporter(id);
        report(ProcessingStage::Finalized);
        if audio.is_empty() {
            self.defer_cleanup(active.live.take(), active.lease.take());
            report(ProcessingStage::SkippedNoAudio);
            return;
        }
        if !active.save_transcript {
            // No final pass and no transcript.json; audio files remain.
            self.defer_cleanup(active.live.take(), active.lease.take());
            report(ProcessingStage::TranscriptOff);
            return;
        }
        let transcriber = Arc::clone(&self.transcriber);
        let notices = Arc::clone(&self.notices);
        let report_worker = report.clone();
        let live = active.live.take();
        let lease = active.lease.take();
        let spawned = std::thread::Builder::new().name("transcription".into()).spawn(move || {
            // Drop any cancelled live preview handle off the UI thread first so
            // LiveWhisper::drop joins here before the final pass and before the
            // engine lease is released.
            drop(live);
            let session = lease.or_else(|| transcriber.begin_session());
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
            for notice in transcriber.take_notices() {
                push_notice(&notices, notice);
            }
            if let ProcessingStage::Unavailable(message) | ProcessingStage::Failed(message) = &terminal {
                push_notice(&notices, message.clone());
            }
            report_worker(terminal);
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

    fn defer_cleanup(&mut self, live: Option<Arc<dyn LivePreview>>, lease: Option<TranscriberSession>) {
        if live.is_none() {
            drop(lease);
            self.drain_notices();
            return;
        }
        self.reap_finished();
        let (transcriber, notices) = (Arc::clone(&self.transcriber), Arc::clone(&self.notices));
        let spawned = std::thread::Builder::new().name("transcription-cleanup".into()).spawn(move || {
            // Join/drop any cancelled live preview worker BEFORE releasing the
            // engine lease so its Arc<WhisperEngine> drops first.
            drop(live);
            drop(lease);
            for notice in transcriber.take_notices() {
                push_notice(&notices, notice);
            }
        });
        match spawned {
            Ok(handle) => self.workers.push(handle),
            Err(_) => self.drain_notices(),
        }
    }
}

impl Drop for TranscriptionCoordinator {
    fn drop(&mut self) {
        self.wait_all();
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
    /// preview and final transcription work.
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

    fn start_live(
        &self,
        source: AudioSource,
        engine: Option<Arc<WhisperEngine>>,
    ) -> Result<Box<dyn LivePreview>, String> {
        let live = match engine {
            Some(engine) => LiveWhisper::start_with_engine(engine, source),
            None => LiveWhisper::start(self.config.clone(), source),
        }
        .map_err(|error| error.to_string())?;
        Ok(Box::new(live))
    }

    fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.notices))
    }
}

/// The one recorded source the live preview follows: the microphone when it
/// really opened (the user's voice), otherwise the single recorded loopback.
pub(crate) fn preview_source(recorded: &[AudioSource]) -> Option<AudioSource> {
    recorded.iter().copied().find(|&source| source == AudioSource::Microphone).or_else(|| recorded.first().copied())
}

/// The on-screen caption for one preview window: trimmed segment text without
/// control characters, keeping the newest `LIVE_CAPTION_CHARS` characters.
/// `None` when the window produced no text.
pub(crate) fn live_caption_text(transcript: &Transcript) -> Option<String> {
    let text: String = transcript.segments.iter().map(|s| s.text.trim()).filter(|t| !t.is_empty())
        .collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).collect();
    if text.is_empty() {
        return None;
    }
    let skip = text.chars().count().saturating_sub(LIVE_CAPTION_CHARS);
    let tail: String = text.chars().skip(skip).collect();
    Some(if skip > 0 { format!("Live: …{tail}") } else { format!("Live: {tail}") })
}

pub fn unavailable_reason(why: &Unavailable) -> String {
    match why {
        Unavailable::CliNotConfigured => "set VIDEO_PROMPTING_WHISPER_CLI to the whisper-cli executable".into(),
        Unavailable::ModelNotConfigured => "set VIDEO_PROMPTING_WHISPER_MODEL to a ggml model file".into(),
        Unavailable::CliNotFound(path) => format!("whisper-cli not found at {}", path.display()),
        Unavailable::ModelNotFound(path) => format!("Whisper model not found at {}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(texts: &[&str]) -> Transcript {
        Transcript {
            language: None,
            segments: texts.iter().enumerate().map(|(i, text)| recorder_library::TranscriptSegment {
                start_ms: i as u64 * 1_000,
                end_ms: i as u64 * 1_000 + 900,
                source: AudioSource::Microphone,
                text: (*text).into(),
            }).collect(),
        }
    }

    #[test]
    fn live_caption_joins_trims_strips_controls_and_keeps_the_newest_text() {
        assert_eq!(live_caption_text(&window(&[" hola ", "", "mundo\u{7}\n"])).as_deref(), Some("Live: hola mundo"));
        assert_eq!(live_caption_text(&window(&["  ", ""])), None);
        let long = "a".repeat(LIVE_CAPTION_CHARS) + "XYZ";
        let caption = live_caption_text(&window(&[&long])).unwrap();
        assert_eq!(caption.chars().count(), "Live: …".chars().count() + LIVE_CAPTION_CHARS);
        assert!(caption.starts_with("Live: …") && caption.ends_with("XYZ"), "{caption}");
    }

    #[test]
    fn preview_prefers_the_negotiated_microphone_otherwise_the_recorded_loopback() {
        use AudioSource::*;
        for (recorded, expected) in [
            (&[Application, Microphone][..], Some(Microphone)),
            (&[Microphone, System][..], Some(Microphone)),
            (&[Microphone][..], Some(Microphone)),
            (&[Application][..], Some(Application)),
            (&[System][..], Some(System)),
            (&[][..], None),
        ] {
            assert_eq!(preview_source(recorded), expected, "{recorded:?}");
        }
    }
}
