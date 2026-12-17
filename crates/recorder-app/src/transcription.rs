//! Local Whisper (whisper.cpp CLI) behind the backend's [`Transcriber`] seam.

use std::path::Path;
use std::time::Duration;

use recorder_library::AudioSource;
use recorder_transcribe::{TranscriptionRequest, TranscriptionStatus, Unavailable, WhisperConfig, transcribe};

use crate::session::{TranscriptOutcome, Transcriber};

/// Transcribes the narration (microphone) with whisper.cpp, configured by
/// `VIDEO_PROMPTING_WHISPER_CLI` / `VIDEO_PROMPTING_WHISPER_MODEL` unless a
/// config is given.
#[derive(Default)]
pub struct WhisperTranscriber {
    config: Option<WhisperConfig>,
}

impl WhisperTranscriber {
    /// Reads the environment at each transcription.
    pub fn from_env() -> Self {
        Self { config: None }
    }

    pub fn with_config(config: WhisperConfig) -> Self {
        Self { config: Some(config) }
    }
}

impl Transcriber for WhisperTranscriber {
    fn transcribe(&self, narration: &Path) -> TranscriptOutcome {
        // The narration WAV starts at media time zero (gaps are silence).
        let request = TranscriptionRequest {
            wav: narration.to_path_buf(),
            source: AudioSource::Microphone,
            media_origin: Duration::ZERO,
        };
        match transcribe(self.config.as_ref(), &request) {
            Ok(TranscriptionStatus::Completed(transcript)) => TranscriptOutcome::Completed(transcript),
            Ok(TranscriptionStatus::Unavailable(why)) => TranscriptOutcome::Unavailable(unavailable_reason(&why)),
            Err(error) => TranscriptOutcome::Failed(error.to_string()),
        }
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
