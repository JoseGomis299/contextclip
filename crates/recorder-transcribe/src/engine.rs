//! Persistent Whisper engine backed by a private `whisper-server` with
//! automatic one-shot `whisper-cli` fallback.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::audio::normalize_pcm;
use crate::runner::{final_threads, run_cli_on_wav};
use crate::server::WhisperServer;
use crate::{
    AudioSource, TranscribeError, Transcript, TranscriptionRequest, TranscriptionStatus,
    TranscriptionStep, Unavailable, WhisperConfig, normalize_wav,
};

const PREVIEW_ONLY_THREADS: usize = 2;

/// Which whisper.cpp executable served (or will serve) a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineBackend {
    /// Persistent local `whisper-server` keeping the model loaded across requests.
    Server,
    /// One-shot `whisper-cli` subprocess per request.
    Cli,
}

/// Decoding profile for one transcription request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineProfile {
    /// Fast greedy decoding (`-bs 1 -bo 1 -nf -ac 256`) for short live preview windows.
    Preview,
    /// Full beam-search decoding (`-bs 5 -bo 5`, temperature fallback) for final archives.
    Final,
}

/// Non-fatal operational notice emitted at most once when [`WhisperEngine`]
/// falls back from `whisper-server` to `whisper-cli`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineNotice {
    /// `whisper-server` was not found next to `whisper-cli`; using `whisper-cli`.
    ServerNotFound { path: PathBuf },
    /// `whisper-server` failed to start or errored on a request; fell back to `whisper-cli`.
    ServerFallback { reason: String },
}

impl fmt::Display for EngineNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ServerNotFound { path } => {
                write!(f, "whisper-server not found at {}; using whisper-cli", path.display())
            }
            Self::ServerFallback { reason } => {
                write!(f, "whisper-server failed ({reason}); fell back to whisper-cli")
            }
        }
    }
}

struct NoticeState {
    emitted: bool,
    pending: Option<EngineNotice>,
}

/// Keeps a private local `whisper-server` alive across multiple transcription
/// requests (live preview windows and/or the post-Stop final pass), falling
/// back automatically to `whisper-cli` if the server is missing, fails to
/// start, crashes, times out, or returns an error.
///
/// Thread-safe (`Send + Sync`): callers may share an `Arc<WhisperEngine>`
/// between [`crate::LiveWhisper`] and the final transcription pass. Dropping
/// the last handle kills and reaps any running `whisper-server` process.
pub struct WhisperEngine {
    config: WhisperConfig,
    server_threads: usize,
    below_normal: bool,
    /// Guards the persistent server process and serializes inference requests.
    state: Mutex<Option<WhisperServer>>,
    /// Mirrors whether `state` currently holds a live `WhisperServer`.
    server_running: AtomicBool,
    /// Set permanently once the server is missing or fails so `backend()` never
    /// blocks on `state`.
    server_disabled: AtomicBool,
    /// Short-lived lock for the one-time fallback notice; never held across I/O.
    notice: Mutex<NoticeState>,
}

impl WhisperEngine {
    /// Creates an engine using `config` and final-pass thread sizing so a
    /// single persistent server can serve both live preview and final passes.
    pub fn new(config: WhisperConfig) -> Self {
        Self::with_server_options(config, final_threads(), false)
    }

    /// Creates a preview-only engine (2 threads, below-normal Windows priority)
    /// used internally by standalone [`crate::LiveWhisper::start`].
    pub(crate) fn for_preview(config: WhisperConfig) -> Self {
        Self::with_server_options(config, PREVIEW_ONLY_THREADS, true)
    }

    fn with_server_options(config: WhisperConfig, server_threads: usize, below_normal: bool) -> Self {
        Self {
            config,
            server_threads,
            below_normal,
            state: Mutex::new(None),
            server_running: AtomicBool::new(false),
            server_disabled: AtomicBool::new(false),
            notice: Mutex::new(NoticeState { emitted: false, pending: None }),
        }
    }

    /// Builds an engine from [`crate::WhisperConfig::from_env`].
    pub fn from_env() -> Result<Self, Unavailable> {
        WhisperConfig::from_env().map(Self::new)
    }

    /// Returns the configuration this engine was created with.
    pub fn config(&self) -> &WhisperConfig {
        &self.config
    }

    /// Returns the active backend: [`EngineBackend::Server`] when a server is
    /// running or eligible to start (`whisper-server` exists next to
    /// `whisper-cli`), otherwise [`EngineBackend::Cli`].
    ///
    /// Never blocks behind server startup or in-flight inference.
    pub fn backend(&self) -> EngineBackend {
        if self.server_running.load(Ordering::Acquire) {
            return EngineBackend::Server;
        }
        if self.server_disabled.load(Ordering::Acquire) || !self.config.server_path().is_file() {
            EngineBackend::Cli
        } else {
            EngineBackend::Server
        }
    }

    /// Starts the persistent `whisper-server` eagerly so the model is already
    /// loaded before the first transcription request. On failure or missing
    /// binary, switches to [`EngineBackend::Cli`] and records a one-time
    /// [`EngineNotice`].
    pub fn warm_up(&self) -> EngineBackend {
        if self.config.check().is_err() {
            return EngineBackend::Cli;
        }
        let mut server_slot = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.ensure_server(&mut server_slot, None) {
            EngineBackend::Server
        } else {
            EngineBackend::Cli
        }
    }

    /// Takes the pending one-time fallback notice, if any.
    ///
    /// Never blocks behind server startup or in-flight inference.
    pub fn take_notice(&self) -> Option<EngineNotice> {
        self.notice.lock().unwrap_or_else(|e| e.into_inner()).pending.take()
    }

    /// Stops and reaps any running `whisper-server` immediately.
    pub fn shutdown(&self) {
        let mut server_slot = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *server_slot = None;
        self.server_running.store(false, Ordering::Release);
    }

    /// Transcribes `request.wav` with [`EngineProfile::Final`].
    pub fn transcribe(
        &self,
        request: &TranscriptionRequest,
    ) -> Result<TranscriptionStatus, TranscribeError> {
        self.transcribe_profile(request, EngineProfile::Final, |_| {})
    }

    /// Like [`Self::transcribe`], reporting milestones synchronously.
    pub fn transcribe_with_steps(
        &self,
        request: &TranscriptionRequest,
        step: impl FnMut(TranscriptionStep),
    ) -> Result<TranscriptionStatus, TranscribeError> {
        self.transcribe_profile(request, EngineProfile::Final, step)
    }

    /// Transcribes `request.wav` with an explicit [`EngineProfile`].
    pub fn transcribe_profile(
        &self,
        request: &TranscriptionRequest,
        profile: EngineProfile,
        mut step: impl FnMut(TranscriptionStep),
    ) -> Result<TranscriptionStatus, TranscribeError> {
        step(TranscriptionStep::CheckingInstallation);
        if let Err(reason) = self.config.check() {
            return Ok(TranscriptionStatus::Unavailable(reason));
        }
        let transcript = self.run_request(
            request.source,
            request.media_origin,
            profile,
            step,
            None,
            |wav| normalize_wav(&request.wav, wav),
        )?;
        Ok(TranscriptionStatus::Completed(transcript.expect("non-cancellable request")))
    }

    /// Transcribes borrowed interleaved PCM directly. Returns `Ok(None)` when
    /// `cancel` is triggered before completion.
    #[allow(clippy::too_many_arguments)]
    pub fn transcribe_pcm(
        &self,
        samples: &[f32],
        channels: u16,
        sample_rate: u32,
        source: AudioSource,
        media_origin: Duration,
        profile: EngineProfile,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<Transcript>, TranscribeError> {
        self.run_request(
            source,
            media_origin,
            profile,
            |_| {},
            cancel,
            |wav| normalize_pcm(samples, channels, sample_rate, wav),
        )
    }

    fn run_request(
        &self,
        source: AudioSource,
        media_origin: Duration,
        profile: EngineProfile,
        mut step: impl FnMut(TranscriptionStep),
        cancel: Option<&AtomicBool>,
        normalize: impl FnOnce(&Path) -> Result<(), TranscribeError>,
    ) -> Result<Option<Transcript>, TranscribeError> {
        if is_cancelled(cancel) {
            return Ok(None);
        }
        step(TranscriptionStep::NormalizingAudio);
        let scratch = tempfile::Builder::new().prefix("recorder-transcribe-").tempdir()?;
        let wav = scratch.path().join("input-16k.wav");
        normalize(&wav)?;
        if is_cancelled(cancel) {
            return Ok(None);
        }

        if let Some(result) =
            self.try_server(&wav, source, media_origin, profile, &mut step, cancel)
        {
            let _ = scratch.close();
            return Ok(result);
        }
        if is_cancelled(cancel) {
            return Ok(None);
        }

        let transcript = run_cli_on_wav(
            &self.config,
            &wav,
            scratch.path(),
            source,
            media_origin,
            profile,
            step,
            cancel,
        )?;
        let _ = scratch.close();
        Ok(transcript)
    }

    fn disable_server(&self, server_slot: &mut Option<WhisperServer>, notice: EngineNotice) {
        *server_slot = None;
        {
            let mut slot = self.notice.lock().unwrap_or_else(|e| e.into_inner());
            if !slot.emitted {
                slot.emitted = true;
                slot.pending = Some(notice);
            }
        }
        // Publish `server_disabled` before clearing `server_running` so any reader
        // observing `Cli` from `backend()` is guaranteed to see the stored notice.
        self.server_disabled.store(true, Ordering::Release);
        self.server_running.store(false, Ordering::Release);
    }

    /// Attempts to serve `wav` via the persistent `whisper-server`.
    ///
    /// Returns:
    /// - `Some(Some(transcript))` when the server succeeded,
    /// - `Some(None)` when `cancel` stopped the request,
    /// - `None` when the server is unavailable or failed (caller should fall back to CLI).
    fn try_server(
        &self,
        wav: &Path,
        source: AudioSource,
        media_origin: Duration,
        profile: EngineProfile,
        step: &mut impl FnMut(TranscriptionStep),
        cancel: Option<&AtomicBool>,
    ) -> Option<Option<Transcript>> {
        if self.server_disabled.load(Ordering::Acquire) {
            return None;
        }
        let mut server_slot = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !self.ensure_server(&mut server_slot, cancel) {
            return if is_cancelled(cancel) { Some(None) } else { None };
        }
        let server = server_slot.as_mut()?;
        match server.transcribe_wav(wav, &self.config, source, media_origin, profile, step, cancel)
        {
            Ok(Some(transcript)) => Some(Some(transcript)),
            Ok(None) => {
                // Cancel interrupted an in-flight inference; reap the busy server so
                // neither Drop nor a subsequent Final request blocks behind it.
                *server_slot = None;
                self.server_running.store(false, Ordering::Release);
                Some(None)
            }
            Err(reason) => {
                self.disable_server(&mut server_slot, EngineNotice::ServerFallback { reason });
                None
            }
        }
    }

    /// Ensures `server_slot` is running unless disabled or cancelled.
    /// Returns `true` if `server_slot` is `Some` and ready.
    fn ensure_server(
        &self,
        server_slot: &mut Option<WhisperServer>,
        cancel: Option<&AtomicBool>,
    ) -> bool {
        if server_slot.is_some() {
            return true;
        }
        if self.server_disabled.load(Ordering::Acquire) || is_cancelled(cancel) {
            return false;
        }
        let server_path = self.config.server_path();
        if !server_path.is_file() {
            self.disable_server(server_slot, EngineNotice::ServerNotFound { path: server_path });
            return false;
        }
        match WhisperServer::spawn(&self.config, self.server_threads, self.below_normal, cancel) {
            Ok(Some(server)) => {
                *server_slot = Some(server);
                self.server_running.store(true, Ordering::Release);
                true
            }
            Ok(None) => false,
            Err(reason) => {
                self.disable_server(server_slot, EngineNotice::ServerFallback { reason });
                false
            }
        }
    }
}

impl Drop for WhisperEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}
