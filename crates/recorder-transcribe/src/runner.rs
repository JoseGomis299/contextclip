//! Runs `whisper-cli` on a normalised temporary WAV and parses its JSON.

use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::{
    TranscribeError, TranscriptionRequest, TranscriptionStatus, WhisperConfig, normalize_wav,
    parse_whisper_json,
};

const POLL_INTERVAL: Duration = Duration::from_millis(20);
const STDERR_TAIL_BYTES: usize = 4096;

/// Observed milestones of one local Whisper attempt (not percentage estimates).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptionStep {
    CheckingInstallation,
    NormalizingAudio,
    RunningWhisper,
    ReadingOutput,
}

/// Transcribes `request.wav` with `config`, or with the environment when `None`.
///
/// A missing executable or model is `Ok(TranscriptionStatus::Unavailable)`.
/// Temporary files live in a private temp directory removed before returning.
pub fn transcribe(
    config: Option<&WhisperConfig>,
    request: &TranscriptionRequest,
) -> Result<TranscriptionStatus, TranscribeError> {
    transcribe_with_steps(config, request, |_| {})
}

/// Like [`transcribe`], reporting milestones synchronously on the calling thread.
pub fn transcribe_with_steps(
    config: Option<&WhisperConfig>,
    request: &TranscriptionRequest,
    mut step: impl FnMut(TranscriptionStep),
) -> Result<TranscriptionStatus, TranscribeError> {
    step(TranscriptionStep::CheckingInstallation);
    let resolved = match config {
        Some(config) => config.check().map(|()| config.clone()),
        None => WhisperConfig::from_env(),
    };
    let config = match resolved {
        Ok(config) => config,
        Err(reason) => return Ok(TranscriptionStatus::Unavailable(reason)),
    };

    step(TranscriptionStep::NormalizingAudio);
    let scratch = tempfile::Builder::new().prefix("recorder-transcribe-").tempdir()?;
    let wav = scratch.path().join("input-16k.wav");
    normalize_wav(&request.wav, &wav)?;
    let prefix = scratch.path().join("whisper");
    let stderr_path = scratch.path().join("stderr.log");

    let mut command = Command::new(&config.cli);
    command
        .arg("-m")
        .arg(&config.model)
        .arg("-f")
        .arg(&wav)
        .arg("-oj")
        .arg("-of")
        .arg(&prefix)
        .arg("-l")
        .arg(&config.language)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(&stderr_path)?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| TranscribeError::Spawn { cli: config.cli.clone(), error })?;

    step(TranscriptionStep::RunningWhisper);
    let deadline = Instant::now() + config.timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(TranscribeError::TimedOut {
                after: config.timeout,
                stderr_tail: stderr_tail(&stderr_path),
            });
        }
        std::thread::sleep(POLL_INTERVAL);
    };
    if !status.success() {
        return Err(TranscribeError::Failed {
            code: status.code(),
            stderr_tail: stderr_tail(&stderr_path),
        });
    }

    step(TranscriptionStep::ReadingOutput);
    let json_path = prefix.with_extension("json");
    let json = std::fs::read(&json_path).map_err(|_| TranscribeError::MissingOutput {
        path: json_path,
        stderr_tail: stderr_tail(&stderr_path),
    })?;
    let transcript = parse_whisper_json(&json, request.source, request.media_origin)?;
    // The transcript is valid even if best-effort temp cleanup fails.
    let _ = scratch.close();
    Ok(TranscriptionStatus::Completed(transcript))
}

fn stderr_tail(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    let tail = &bytes[bytes.len().saturating_sub(STDERR_TAIL_BYTES)..];
    String::from_utf8_lossy(tail).trim().to_owned()
}
