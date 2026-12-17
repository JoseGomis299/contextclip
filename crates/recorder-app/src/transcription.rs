//! Local Whisper (whisper.cpp CLI) behind the backend's [`Transcriber`] seam.

use std::path::Path;
use std::time::Duration;

use recorder_library::AudioSource;
use recorder_transcribe::{TranscriptionRequest, TranscriptionStatus, Unavailable, WhisperConfig, transcribe_with_steps};

use crate::session::{TranscriptOutcome, Transcriber, TranscriptionStep};

/// Transcribes a captured WAV with whisper.cpp, configured by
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
        self.transcribe_audio(narration, AudioSource::Microphone, &mut |_| {})
    }

    fn transcribe_audio(
        &self,
        wav: &Path,
        source: AudioSource,
        step: &mut dyn FnMut(TranscriptionStep),
    ) -> TranscriptOutcome {
        // Captured WAVs start at media time zero (gaps are silence).
        let request = TranscriptionRequest { wav: wav.to_path_buf(), source, media_origin: Duration::ZERO };
        match transcribe_with_steps(self.config.as_ref(), &request, step) {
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
