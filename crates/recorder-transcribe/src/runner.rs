//! Runs `whisper-cli` on a normalised temporary WAV and parses its JSON.

use std::fs::File;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::{
    AudioSource, EngineProfile, TranscribeError, Transcript, TranscriptionRequest,
    TranscriptionStatus, Unavailable, WhisperConfig, normalize_wav, parse_whisper_json,
};

pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(20);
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
    let config = match resolve_config(config) {
        Ok(config) => config,
        Err(reason) => return Ok(TranscriptionStatus::Unavailable(reason)),
    };
    let transcript = run_whisper(
        &config,
        request.source,
        request.media_origin,
        EngineProfile::Final,
        step,
        None,
        |wav| normalize_wav(&request.wav, wav),
    )?;
    Ok(TranscriptionStatus::Completed(transcript.expect("final runs are not cancellable")))
}

pub(crate) fn resolve_config(config: Option<&WhisperConfig>) -> Result<WhisperConfig, Unavailable> {
    match config {
        Some(config) => config.check().map(|()| config.clone()),
        None => WhisperConfig::from_env(),
    }
}

/// The same one-shot CLI invocation for archive WAV and live PCM. Only a
/// preview supplies cancellation and receives `None` when it is stopped.
pub(crate) fn run_whisper(
    config: &WhisperConfig,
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
    let transcript =
        run_cli_on_wav(config, &wav, scratch.path(), source, media_origin, profile, step, cancel)?;
    // The transcript is valid even if best-effort temp cleanup fails.
    let _ = scratch.close();
    Ok(transcript)
}

/// Runs `whisper-cli` on an already-normalized 16 kHz mono WAV inside `scratch`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_cli_on_wav(
    config: &WhisperConfig,
    wav: &Path,
    scratch: &Path,
    source: AudioSource,
    media_origin: Duration,
    profile: EngineProfile,
    mut step: impl FnMut(TranscriptionStep),
    cancel: Option<&AtomicBool>,
) -> Result<Option<Transcript>, TranscribeError> {
    if is_cancelled(cancel) {
        return Ok(None);
    }
    let prefix = scratch.join("whisper");
    let stderr_path = scratch.join("stderr.log");

    let mut command = Command::new(&config.cli);
    command
        .arg("-m")
        .arg(&config.model)
        .arg("-f")
        .arg(wav)
        .arg("-oj")
        .arg("-of")
        .arg(&prefix)
        .arg("-l")
        .arg(&config.language)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(&stderr_path)?);
    match profile {
        EngineProfile::Preview => {
            // Preview windows are ~4 s: greedy decoding without temperature
            // fallback, and an audio context of 256 frames (5.12 s) instead of
            // the full 30 s, keep each window faster than real time. Measured on
            // a 4 s Spanish sample with tiny-q5_1: 5.3 s with defaults (and a
            // hallucinated sentence) vs 0.95 s with these flags.
            command.args(["-t", "2", "-bs", "1", "-bo", "1", "-nf", "-ac", "256"]);
        }
        EngineProfile::Final => {
            command.arg("-t").arg(final_threads().to_string());
        }
    }
    if let Some(vad) = config.vad_model_file() {
        command.arg("--vad").arg("-vm").arg(vad);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        let priority = if profile == EngineProfile::Preview { BELOW_NORMAL_PRIORITY_CLASS } else { 0 };
        command.creation_flags(CREATE_NO_WINDOW | priority);
    }
    let mut child = command
        .spawn()
        .map_err(|error| TranscribeError::Spawn { cli: config.cli.clone(), error })?;

    step(TranscriptionStep::RunningWhisper);
    let deadline = Instant::now() + config.timeout;
    let status = loop {
        if is_cancelled(cancel) {
            kill_and_reap(&mut child);
            return Ok(None);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => (),
            Err(error) => {
                kill_and_reap(&mut child);
                return Err(error.into());
            }
        }
        if Instant::now() >= deadline {
            kill_and_reap(&mut child);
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
    let transcript = parse_whisper_json(&json, source, media_origin)?;
    Ok(Some(transcript))
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

/// Threads for a final (post-Stop) run: half the logical CPUs, at least
/// whisper-cli's own default of 4 and at most 12, never above the machine.
/// Decoding settings (beam search, fallback) are unchanged, so the text is
/// the same; measured on 28 logical CPUs with a 195.6 s Spanish WAV and
/// tiny-q5_1: 11.9 s with the default 4 threads vs 9.4 s with 12.
pub(crate) fn final_threads() -> usize {
    let parallelism = std::thread::available_parallelism().map_or(1, |n| n.get());
    (parallelism / 2).clamp(4, 12).min(parallelism)
}

pub(crate) fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn stderr_tail(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_default();
    let tail = &bytes[bytes.len().saturating_sub(STDERR_TAIL_BYTES)..];
    String::from_utf8_lossy(tail).trim().to_owned()
}
