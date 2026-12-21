//! Post-stop processing state presented by the native GTK status window.

use std::time::{Duration, Instant};

use recorder_library::RecordingId;
use recorder_transcribe::TranscriptionStep;

use crate::session::{ProcessingStage, ProcessingUpdate};

const RESULT_DISPLAY: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Track {
    Idle,
    Active(ProcessingStage),
    Done(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Pending {
    id: RecordingId,
    transcription: Track,
    keyframes: Track,
}

impl Pending {
    fn running(&self) -> bool {
        matches!(self.transcription, Track::Active(_)) || matches!(self.keyframes, Track::Active(_))
    }

    fn label(&self) -> String {
        let transcription = match &self.transcription {
            Track::Active(stage) => active_label(stage),
            _ => "",
        };
        let keyframes = if matches!(self.keyframes, Track::Active(_)) { " Finding key frames." } else { "" };
        format!("Recording saved.{transcription}{keyframes}")
    }

    fn result(&self) -> String {
        let transcription = match self.transcription { Track::Done(label) => label, _ => "" };
        let keyframes = match self.keyframes { Track::Done(label) => label, _ => "" };
        format!("Recording saved.{transcription}{keyframes}")
    }
}

#[derive(Default)]
pub struct ProcessingModel {
    pending: Vec<Pending>,
    result: Option<(Instant, String)>,
}

impl ProcessingModel {
    pub fn update(&mut self, update: ProcessingUpdate, now: Instant) {
        if update.stage == ProcessingStage::FinalizeFailed {
            self.result = Some((now + RESULT_DISPLAY, "Recording not saved.".into()));
            return;
        }
        let mut item = match self.pending.iter().position(|item| item.id == update.id) {
            Some(index) => self.pending.remove(index),
            None => Pending { id: update.id, transcription: Track::Idle, keyframes: Track::Idle },
        };
        let track = match update.stage {
            ProcessingStage::ExtractingKeyframes | ProcessingStage::KeyframesReady { .. } | ProcessingStage::KeyframesFailed(_) => {
                &mut item.keyframes
            }
            _ => &mut item.transcription,
        };
        *track = match terminal_label(&update.stage) {
            Some(label) => Track::Done(label),
            None => Track::Active(update.stage),
        };
        if item.running() {
            self.pending.push(item);
        } else {
            self.result = Some((now + RESULT_DISPLAY, item.result()));
        }
    }

    pub fn last_result(&self) -> Option<&str> {
        self.result.as_ref().map(|(_, message)| message.as_str())
    }

    pub fn label(&self, now: Instant) -> Option<String> {
        self.pending.last().map(Pending::label).or_else(|| {
            self.result.as_ref().filter(|(expiry, _)| now < *expiry).map(|(_, message)| message.clone())
        })
    }
}

fn terminal_label(stage: &ProcessingStage) -> Option<&'static str> {
    match stage {
        ProcessingStage::Completed { has_segments: true } => Some(" Transcript ready."),
        ProcessingStage::Completed { has_segments: false } => Some(" No transcript text found."),
        ProcessingStage::SkippedNoAudio => Some(" No audio to transcribe."),
        ProcessingStage::TranscriptOff => Some(" Transcript off."),
        ProcessingStage::Unavailable(_) => Some(" Transcript not saved: Whisper unavailable."),
        ProcessingStage::Failed(_) => Some(" Transcript not saved."),
        ProcessingStage::KeyframesReady { .. } => Some(" Key frames ready."),
        ProcessingStage::KeyframesFailed(_) => Some(" Key frames not saved."),
        _ => None,
    }
}

fn active_label(stage: &ProcessingStage) -> &'static str {
    match stage {
        ProcessingStage::Finalized => "",
        ProcessingStage::Transcribing { step, .. } => match step {
            TranscriptionStep::CheckingInstallation => " Checking Whisper.",
            TranscriptionStep::NormalizingAudio => " Preparing audio.",
            TranscriptionStep::RunningWhisper => " Transcribing with Whisper.",
            TranscriptionStep::ReadingOutput => " Reading transcript.",
        },
        ProcessingStage::SavingTranscript => " Saving transcript.",
        _ => unreachable!("terminal stages are not queued"),
    }
}
