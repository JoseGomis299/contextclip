//! Local Whisper transcription through the whisper.cpp CLI (`whisper-cli`).
//!
//! Runs entirely on this machine; nothing is sent to a network service.
//! A missing executable or model yields [`TranscriptionStatus::Unavailable`]
//! so the recorder keeps the finalized video and marks transcription
//! unavailable instead of failing.

mod audio;
mod live;
mod runner;
mod whisper_json;

use std::path::{Path, PathBuf};
use std::time::Duration;

/// Transcript types are the library's own, so a completed transcript is
/// stored with `Library::write_transcript` without conversion.
pub use recorder_library::{AudioSource, Transcript, TranscriptSegment};

pub use audio::{WHISPER_SAMPLE_RATE, downmix_resample, normalize_wav};
pub use live::{LiveUpdate, LiveWhisper};
pub use runner::{TranscriptionStep, transcribe, transcribe_with_steps};
pub use whisper_json::parse_whisper_json;

/// Environment variable naming the `whisper-cli` executable.
pub const CLI_ENV: &str = "VIDEO_PROMPTING_WHISPER_CLI";
/// Environment variable naming the ggml model file.
pub const MODEL_ENV: &str = "VIDEO_PROMPTING_WHISPER_MODEL";

/// Location of the whisper.cpp executable and model plus run options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhisperConfig {
    pub cli: PathBuf,
    pub model: PathBuf,
    /// Passed as `-l`; `"auto"` lets whisper detect the spoken language.
    pub language: String,
    /// The whisper process is killed when it runs longer than this.
    pub timeout: Duration,
}

/// Why transcription cannot run on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unavailable {
    CliNotConfigured,
    ModelNotConfigured,
    CliNotFound(PathBuf),
    ModelNotFound(PathBuf),
}

/// Result of a transcription attempt that did not fail outright.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptionStatus {
    Completed(Transcript),
    Unavailable(Unavailable),
}

/// Input of one transcription run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptionRequest {
    /// WAV file: any sample rate, int or float samples, any channel count.
    pub wav: PathBuf,
    pub source: AudioSource,
    /// Media time of the first sample of `wav`; added to every segment.
    pub media_origin: Duration,
}

/// Failures while transcribing with an available whisper installation.
#[derive(Debug, thiserror::Error)]
pub enum TranscribeError {
    #[error("cannot read audio {path:?}: {error}")]
    ReadAudio { path: PathBuf, error: hound::Error },
    #[error("unsupported audio: {0}")]
    UnsupportedAudio(String),
    #[error("cannot write normalised audio: {0}")]
    WriteAudio(hound::Error),
    #[error("temporary file error: {0}")]
    Io(#[from] std::io::Error),
    #[error("cannot start {cli:?}: {error}")]
    Spawn { cli: PathBuf, error: std::io::Error },
    #[error("whisper timed out after {after:?}; stderr: {stderr_tail}")]
    TimedOut { after: Duration, stderr_tail: String },
    #[error("whisper exited with {code:?}; stderr: {stderr_tail}")]
    Failed { code: Option<i32>, stderr_tail: String },
    #[error("whisper produced no JSON output at {path:?}; stderr: {stderr_tail}")]
    MissingOutput { path: PathBuf, stderr_tail: String },
    #[error("cannot parse whisper JSON: {0}")]
    ParseOutput(#[from] serde_json::Error),
}

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60 * 60);

impl WhisperConfig {
    /// Config with automatic language detection and a one-hour timeout.
    pub fn new(cli: impl Into<PathBuf>, model: impl Into<PathBuf>) -> Self {
        Self {
            cli: cli.into(),
            model: model.into(),
            language: "auto".to_owned(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Builds a config from optional paths; either missing or nonexistent is `Unavailable`.
    pub fn from_parts(cli: Option<PathBuf>, model: Option<PathBuf>) -> Result<Self, Unavailable> {
        let cli = cli.filter(|p| !p.as_os_str().is_empty());
        let model = model.filter(|p| !p.as_os_str().is_empty());
        let config = Self::new(
            cli.ok_or(Unavailable::CliNotConfigured)?,
            model.ok_or(Unavailable::ModelNotConfigured)?,
        );
        config.check()?;
        Ok(config)
    }

    /// Looks for `whisper-cli.exe` (or `whisper-cli`/`main.exe`) and a `.bin`
    /// ggml model file inside `dir`.
    pub fn discover_in(dir: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
        let cli = ["whisper-cli.exe", "whisper-cli", "main.exe"]
            .into_iter()
            .map(|name| dir.join(name))
            .find(|path| path.is_file());
        let mut bins: Vec<PathBuf> = std::fs::read_dir(dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("bin")))
            .collect();
        bins.sort();
        // Prefer `ggml-*.bin` over arbitrary `.bin` files.
        let model = bins
            .iter()
            .find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.to_ascii_lowercase().starts_with("ggml-")))
            .cloned()
            .or_else(|| bins.into_iter().next());
        (cli, model)
    }

    /// Reads [`CLI_ENV`] and [`MODEL_ENV`], falling back for any unset variable
    /// to `%LOCALAPPDATA%\video-prompting\whisper\`.
    pub fn from_env() -> Result<Self, Unavailable> {
        let env_cli = std::env::var_os(CLI_ENV).map(PathBuf::from).filter(|p| !p.as_os_str().is_empty());
        let env_model = std::env::var_os(MODEL_ENV).map(PathBuf::from).filter(|p| !p.as_os_str().is_empty());
        let (auto_cli, auto_model) = if env_cli.is_none() || env_model.is_none() {
            std::env::var_os("LOCALAPPDATA")
                .map(|root| PathBuf::from(root).join("video-prompting").join("whisper"))
                .map(|dir| Self::discover_in(&dir))
                .unwrap_or((None, None))
        } else {
            (None, None)
        };
        Self::from_parts(env_cli.or(auto_cli), env_model.or(auto_model))
    }

    /// Verifies that both configured files exist.
    pub fn check(&self) -> Result<(), Unavailable> {
        if !self.cli.is_file() {
            return Err(Unavailable::CliNotFound(self.cli.clone()));
        }
        if !self.model.is_file() {
            return Err(Unavailable::ModelNotFound(self.model.clone()));
        }
        Ok(())
    }
}
