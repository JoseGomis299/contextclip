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

/// The one recorded source the live preview follows: the microphone when it
/// really opened (the user's voice), otherwise the single recorded loopback.
pub(crate) fn preview_source(recorded: &[AudioSource]) -> Option<AudioSource> {
    recorded.iter().copied().find(|&source| source == AudioSource::Microphone).or_else(|| recorded.first().copied())
}

/// Longest live caption shown on screen; older words scroll off the left.
pub(crate) const LIVE_CAPTION_CHARS: usize = 120;

/// The on-screen caption for one preview window: trimmed segment text without
/// control characters, keeping the newest `LIVE_CAPTION_CHARS` characters.
/// `None` when the window produced no text.
pub(crate) fn live_caption_text(transcript: &recorder_library::Transcript) -> Option<String> {
    let text: String = transcript.segments.iter().map(|s| s.text.trim()).filter(|t| !t.is_empty())
        .collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).collect();
    if text.is_empty() {
        return None;
    }
    let skip = text.chars().count().saturating_sub(LIVE_CAPTION_CHARS);
    let tail: String = text.chars().skip(skip).collect();
    Some(if skip > 0 { format!("Live: …{tail}") } else { format!("Live: {tail}") })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(texts: &[&str]) -> recorder_library::Transcript {
        recorder_library::Transcript {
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

pub fn unavailable_reason(why: &Unavailable) -> String {
    match why {
        Unavailable::CliNotConfigured => "set VIDEO_PROMPTING_WHISPER_CLI to the whisper-cli executable".into(),
        Unavailable::ModelNotConfigured => "set VIDEO_PROMPTING_WHISPER_MODEL to a ggml model file".into(),
        Unavailable::CliNotFound(path) => format!("whisper-cli not found at {}", path.display()),
        Unavailable::ModelNotFound(path) => format!("Whisper model not found at {}", path.display()),
    }
}
