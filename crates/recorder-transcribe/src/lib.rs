//! Local Whisper transcription through whisper.cpp.
//!
//! [`WhisperEngine`] keeps the model loaded in a private `whisper-server`
//! (the one shipped next to `whisper-cli`), bound to 127.0.0.1 on an
//! OS-chosen port behind a random request path, and falls back to one
//! `whisper-cli` run per request when the server is missing or fails.
//! Runs entirely on this machine; nothing is sent to a network service.
//! A missing executable or model yields [`TranscriptionStatus::Unavailable`]
//! so the recorder keeps the finalized video and marks transcription
//! unavailable instead of failing.

mod audio;
mod engine;
mod runner;
mod server;
mod whisper_json;

use std::path::{Path, PathBuf};
use std::time::Duration;

/// Transcript types are the library's own, so a completed transcript is
/// stored with `Library::write_transcript` without conversion.
pub use recorder_library::{AudioSource, Transcript, TranscriptSegment};

pub use audio::{WHISPER_SAMPLE_RATE, downmix_resample, normalize_wav};
pub use engine::{EngineBackend, EngineNotice, EngineProfile, WhisperEngine};
pub use runner::{TranscriptionStep, transcribe, transcribe_with_steps};
pub use whisper_json::{parse_server_json, parse_whisper_json};

/// Environment variable naming the `whisper-cli` executable.
pub const CLI_ENV: &str = "CONTEXTCLIP_WHISPER_CLI";
/// Environment variable naming the ggml model file.
pub const MODEL_ENV: &str = "CONTEXTCLIP_WHISPER_MODEL";
/// Environment variable naming a Silero VAD ggml model; overrides the
/// `ggml-silero-*.bin` found next to the Whisper model.
pub const VAD_MODEL_ENV: &str = "CONTEXTCLIP_WHISPER_VAD_MODEL";

/// File name of the server shipped next to `whisper-cli` in whisper.cpp releases.
#[cfg(windows)]
pub const SERVER_FILE_NAME: &str = "whisper-server.exe";
/// File name of the server shipped next to `whisper-cli` in whisper.cpp releases.
#[cfg(not(windows))]
pub const SERVER_FILE_NAME: &str = "whisper-server";

/// Location of the whisper.cpp executable and model plus run options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhisperConfig {
    pub cli: PathBuf,
    pub model: PathBuf,
    /// Passed as `-l`; `"auto"` lets whisper detect the spoken language.
    pub language: String,
    /// The whisper process is killed when it runs longer than this. A
    /// persistent server gets the same bound per request and for startup
    /// (startup is additionally capped at 30 s).
    pub timeout: Duration,
    /// Silero VAD ggml model. When it names an existing file, whisper skips
    /// non-speech (`--vad -vm <file>`); segment times stay in input time.
    /// [`WhisperConfig::new`] leaves it unset; [`WhisperConfig::from_parts`]
    /// and [`WhisperConfig::from_env`] fill it in.
    pub vad_model: Option<PathBuf>,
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
            vad_model: None,
        }
    }

    /// Builds a config from optional paths; either missing or nonexistent is
    /// `Unavailable`. A `ggml-silero-*.bin` next to the model enables VAD.
    pub fn from_parts(cli: Option<PathBuf>, model: Option<PathBuf>) -> Result<Self, Unavailable> {
        let cli = cli.filter(|p| !p.as_os_str().is_empty());
        let model = model.filter(|p| !p.as_os_str().is_empty());
        let mut config = Self::new(
            cli.ok_or(Unavailable::CliNotConfigured)?,
            model.ok_or(Unavailable::ModelNotConfigured)?,
        );
        config.check()?;
        config.vad_model = config.model.parent().and_then(Self::discover_vad_in);
        Ok(config)
    }

    /// `whisper-server` in the same folder as the configured CLI, where
    /// whisper.cpp releases ship it. It may not exist.
    pub fn server_path(&self) -> PathBuf {
        self.cli.with_file_name(SERVER_FILE_NAME)
    }

    /// The VAD model to pass to whisper: [`Self::vad_model`] if it exists.
    pub fn vad_model_file(&self) -> Option<&Path> {
        self.vad_model.as_deref().filter(|path| path.is_file())
    }

    /// First (sorted) `ggml-silero-*.bin` Silero VAD model inside `dir`.
    pub fn discover_vad_in(dir: &Path) -> Option<PathBuf> {
        let mut found: Vec<PathBuf> = ggml_bins(dir).into_iter().filter(|p| is_vad_model(p)).collect();
        found.sort();
        found.into_iter().next()
    }

    /// Looks for `whisper-cli` (or the platform's `.exe`/`main` variants)
    /// and a `.bin` ggml model file inside `dir`. Silero VAD models
    /// (`ggml-silero-*.bin`) are never chosen as the Whisper model.
    pub fn discover_in(dir: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
        #[cfg(windows)]
        let names = ["whisper-cli.exe", "whisper-cli", "main.exe"];
        #[cfg(not(windows))]
        let names = ["whisper-cli", "main", "whisper-cli.exe", "main.exe"];
        let cli = names
            .into_iter()
            .map(|name| dir.join(name))
            .find(|path| path.is_file());
        let mut bins: Vec<PathBuf> = ggml_bins(dir).into_iter().filter(|p| !is_vad_model(p)).collect();
        bins.sort();
        // Prefer `ggml-*.bin` over arbitrary `.bin` files.
        let model = bins
            .iter()
            .find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.to_ascii_lowercase().starts_with("ggml-")))
            .cloned()
            .or_else(|| bins.into_iter().next());
        (cli, model)
    }

    /// Reads [`CLI_ENV`] and [`MODEL_ENV`]. For unset paths, first looks in
    /// the `whisper` directory beside the installed recorder's `bin` directory,
    /// then in `%LOCALAPPDATA%\contextclip\whisper\` on Windows or the XDG
    /// data directory and `~/.local/share/contextclip/whisper` on Unix.
    /// [`VAD_MODEL_ENV`], when set, replaces the VAD model found next to the model.
    pub fn from_env() -> Result<Self, Unavailable> {
        let mut config = Self::from_env_paths()?;
        if let Some(vad) = std::env::var_os(VAD_MODEL_ENV).map(PathBuf::from).filter(|p| !p.as_os_str().is_empty()) {
            config.vad_model = Some(vad);
        }
        Ok(config)
    }

    fn from_env_paths() -> Result<Self, Unavailable> {
        let env_cli = std::env::var_os(CLI_ENV).map(PathBuf::from).filter(|p| !p.as_os_str().is_empty());
        let env_model = std::env::var_os(MODEL_ENV).map(PathBuf::from).filter(|p| !p.as_os_str().is_empty());
        let (auto_cli, auto_model) = if env_cli.is_none() || env_model.is_none() {
            installed_whisper_dir()
                .map(|dir| Self::discover_in(&dir))
                .filter(|(cli, model)| {
                    (env_cli.is_some() || cli.is_some()) && (env_model.is_some() || model.is_some())
                })
                .or_else(|| discover_user_whisper(env_cli.is_some(), env_model.is_some()))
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

fn discover_user_whisper(has_cli: bool, has_model: bool) -> Option<(Option<PathBuf>, Option<PathBuf>)> {
    #[cfg(windows)]
    let _ = (has_cli, has_model);
    for dir in user_whisper_dirs() {
        let found = WhisperConfig::discover_in(&dir);
        #[cfg(windows)]
        return Some(found);
        #[cfg(not(windows))]
        if (has_cli || found.0.is_some()) && (has_model || found.1.is_some()) {
            return Some(found);
        }
    }
    None
}

#[cfg(windows)]
fn user_whisper_dirs() -> Vec<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(|root| PathBuf::from(root).join("contextclip").join("whisper"))
        .into_iter()
        .collect()
}

#[cfg(not(windows))]
fn user_whisper_dirs() -> Vec<PathBuf> {
    unix_whisper_dirs(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
}

#[cfg(any(not(windows), test))]
fn unix_whisper_dirs(
    xdg_data_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(data) = xdg_data_home.map(PathBuf::from).filter(|root| root.is_absolute()) {
        dirs.push(data.join("contextclip").join("whisper"));
    }
    if let Some(home) = home.filter(|root| !root.is_empty()) {
        dirs.push(PathBuf::from(home).join(".local/share/contextclip/whisper"));
    }
    dirs
}

fn installed_whisper_dir() -> Option<PathBuf> {
    // The native installer's --root places bin/contextclip[.exe] and whisper/ under one root.
    let exe = std::env::current_exe().ok()?;
    let bin = exe.parent()?;
    let executable = if cfg!(windows) { "contextclip.exe" } else { "contextclip" };
    if !exe.file_name()?.eq_ignore_ascii_case(executable)
        || !bin.file_name()?.eq_ignore_ascii_case("bin")
    {
        return None;
    }
    Some(bin.parent()?.join("whisper"))
}

fn ggml_bins(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("bin")))
        .collect()
}

fn is_vad_model(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().starts_with("ggml-silero-"))
}

#[cfg(test)]
mod portability_tests {
    use super::*;

    #[test]
    fn unix_whisper_dirs_check_xdg_then_the_default_local_data_dir() {
        let root = std::env::current_dir().unwrap();
        let data = root.join("run/user/1000/data");
        let home = root.join("home/ana");
        let fallback = home.join(".local/share/contextclip/whisper");
        assert_eq!(
            unix_whisper_dirs(Some(data.clone().into_os_string()), Some(home.clone().into_os_string())),
            vec![data.join("contextclip/whisper"), fallback.clone()]
        );
        assert_eq!(
            unix_whisper_dirs(None, Some(home.into_os_string())),
            vec![fallback]
        );
        assert!(unix_whisper_dirs(None, None).is_empty());
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_discovery_uses_extensionless_cli_and_server_names() {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("whisper-cli");
        let model = dir.path().join("ggml-tiny.bin");
        std::fs::write(&cli, b"fixture").unwrap();
        std::fs::write(&model, b"fixture").unwrap();
        assert_eq!(WhisperConfig::discover_in(dir.path()), (Some(cli.clone()), Some(model.clone())));
        assert_eq!(WhisperConfig::new(cli, model).server_path(), dir.path().join("whisper-server"));
    }
}
