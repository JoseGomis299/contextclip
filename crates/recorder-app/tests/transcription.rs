use std::path::PathBuf;

use recorder_app::session::{TranscriptOutcome, Transcriber};
use recorder_app::transcription::{WhisperTranscriber, unavailable_reason};
use recorder_transcribe::{Unavailable, WhisperConfig};

#[test]
fn unavailable_reasons_tell_the_user_what_to_configure() {
    assert_eq!(
        unavailable_reason(&Unavailable::CliNotConfigured),
        "set VIDEO_PROMPTING_WHISPER_CLI to the whisper-cli executable"
    );
    assert_eq!(
        unavailable_reason(&Unavailable::ModelNotConfigured),
        "set VIDEO_PROMPTING_WHISPER_MODEL to a ggml model file"
    );
    assert_eq!(
        unavailable_reason(&Unavailable::CliNotFound(PathBuf::from("C:/w/whisper-cli.exe"))),
        "whisper-cli not found at C:/w/whisper-cli.exe"
    );
    assert_eq!(
        unavailable_reason(&Unavailable::ModelNotFound(PathBuf::from("C:/w/model.bin"))),
        "Whisper model not found at C:/w/model.bin"
    );
}

#[test]
fn a_missing_whisper_installation_is_unavailable_not_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("whisper-cli.exe");
    let transcriber = WhisperTranscriber::with_config(WhisperConfig::new(&cli, dir.path().join("model.bin")));
    let outcome = transcriber.transcribe(&dir.path().join("narration.wav"));
    assert_eq!(outcome, TranscriptOutcome::Unavailable(format!("whisper-cli not found at {}", cli.display())));
}
