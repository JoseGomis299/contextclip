//! The recorder's status for local readers such as the Pi extension.
//!
//! One small JSON file, `<library_root>/.status/current.json`, replaced
//! atomically (temp file + rename) so a reader never sees a partial write:
//!
//! ```json
//! {"version":1,"recording_id":"<32 hex>"|null,"state":"idle"|"recording"|"processing"|"done"|"failed",
//!  "step":string|null,"updated_unix_ms":number}
//! ```
//!
//! After Stop, transcription and key-frame extraction run in parallel; the
//! state stays `processing` until both ended. While extraction runs, `step`
//! is `"<transcription step>, extracting_keyframes"`, or just
//! `"extracting_keyframes"` once transcription ended; afterwards it is the
//! transcription's own step. Extraction failing never makes the state
//! `failed` (see `metadata.json` `keyframes`).
//!
//! The file never carries audio or transcript text. Writing is best effort:
//! a failure is reported once and never affects recording.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use recorder_library::RecordingId;
use recorder_transcribe::TranscriptionStep;
use serde::Serialize;

use crate::session::ProcessingStage;

pub const STATUS_VERSION: u32 = 1;

/// `<library_root>/.status/current.json`.
pub fn status_path(library_root: &Path) -> PathBuf {
    library_root.join(".status").join("current.json")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StatusState {
    Idle,
    Recording,
    Processing,
    Done,
    Failed,
}

/// Step written at Stop, before the recording is finalized.
pub const STEP_FINALIZING: &str = "finalizing";
/// Terminal step when the recording itself could not be finalized.
pub const STEP_FINALIZE_FAILED: &str = "finalize_failed";
/// Step (or step suffix) while key frames are being extracted.
pub const STEP_EXTRACTING_KEYFRAMES: &str = "extracting_keyframes";

/// The state and step a processing milestone publishes on its own track.
pub fn stage_status(stage: &ProcessingStage) -> (StatusState, &'static str) {
    use StatusState::{Done, Failed, Processing};
    match stage {
        ProcessingStage::Finalized => (Processing, "recording_saved"),
        ProcessingStage::FinalizeFailed => (Failed, STEP_FINALIZE_FAILED),
        ProcessingStage::Transcribing { step, .. } => (Processing, match step {
            TranscriptionStep::CheckingInstallation => "checking_whisper",
            TranscriptionStep::NormalizingAudio => "preparing_audio",
            TranscriptionStep::RunningWhisper => "transcribing",
            TranscriptionStep::ReadingOutput => "reading_transcript",
        }),
        ProcessingStage::SavingTranscript => (Processing, "saving_transcript"),
        ProcessingStage::Completed { has_segments: true } => (Done, "transcript_ready"),
        ProcessingStage::Completed { has_segments: false } => (Done, "no_transcript_text"),
        ProcessingStage::SkippedNoAudio => (Done, "no_audio"),
        ProcessingStage::TranscriptOff => (Done, "transcript_off"),
        ProcessingStage::Unavailable(_) => (Failed, "whisper_unavailable"),
        ProcessingStage::Failed(_) => (Failed, "transcription_failed"),
        ProcessingStage::ExtractingKeyframes => (Processing, STEP_EXTRACTING_KEYFRAMES),
        ProcessingStage::KeyframesReady { .. } => (Done, "keyframes_ready"),
        ProcessingStage::KeyframesFailed(_) => (Done, "keyframes_failed"),
    }
}

#[derive(Serialize)]
struct Record<'a> {
    version: u32,
    recording_id: Option<String>,
    state: StatusState,
    step: Option<&'a str>,
    updated_unix_ms: u64,
}

#[derive(Default)]
struct Inner {
    /// The newest recording started; older recordings' updates are ignored.
    current: Option<RecordingId>,
    reported_failure: bool,
    /// The current recording's last transcription-track state and step.
    transcription: Option<(StatusState, &'static str)>,
    /// Key frames of the current recording are being extracted.
    extracting: bool,
}

impl Inner {
    fn reset(&mut self, current: Option<RecordingId>) {
        self.current = current;
        self.transcription = None;
        self.extracting = false;
    }

    /// Both tracks combined: processing until neither runs.
    fn combined(&self) -> (StatusState, String) {
        let (state, step) = self.transcription.unwrap_or((StatusState::Processing, STEP_FINALIZING));
        match (self.extracting, state) {
            (false, _) => (state, step.to_string()),
            (true, StatusState::Processing) => (state, format!("{step}, {STEP_EXTRACTING_KEYFRAMES}")),
            (true, _) => (StatusState::Processing, STEP_EXTRACTING_KEYFRAMES.to_string()),
        }
    }
}

/// Serializes every write of one status file. Each method returns a message
/// for the user the first time a write fails, and `None` otherwise.
pub(crate) struct StatusWriter {
    path: PathBuf,
    inner: Mutex<Inner>,
}

impl StatusWriter {
    pub(crate) fn new(library_root: &Path) -> Self {
        Self { path: status_path(library_root), inner: Mutex::default() }
    }

    pub(crate) fn idle(&self) -> Option<String> {
        let mut inner = self.lock();
        inner.reset(None);
        self.write(&mut inner, None, StatusState::Idle, None)
    }

    pub(crate) fn recording(&self, id: RecordingId) -> Option<String> {
        let mut inner = self.lock();
        inner.reset(Some(id));
        self.write(&mut inner, Some(id), StatusState::Recording, None)
    }

    /// A transcription-track step of `id` after Stop.
    pub(crate) fn step(&self, id: RecordingId, state: StatusState, step: &'static str) -> Option<String> {
        self.update(id, |inner| inner.transcription = Some((state, step)))
    }

    pub(crate) fn stage(&self, id: RecordingId, stage: &ProcessingStage) -> Option<String> {
        match stage {
            ProcessingStage::ExtractingKeyframes => self.update(id, |inner| inner.extracting = true),
            ProcessingStage::KeyframesReady { .. } | ProcessingStage::KeyframesFailed(_) => {
                self.update(id, |inner| inner.extracting = false)
            }
            _ => {
                let (state, step) = stage_status(stage);
                self.step(id, state, step)
            }
        }
    }

    fn update(&self, id: RecordingId, change: impl FnOnce(&mut Inner)) -> Option<String> {
        let mut inner = self.lock();
        if inner.current != Some(id) {
            return None;
        }
        change(&mut inner);
        let (state, step) = inner.combined();
        self.write(&mut inner, Some(id), state, Some(&step))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(
        &self, inner: &mut Inner, id: Option<RecordingId>, state: StatusState, step: Option<&str>,
    ) -> Option<String> {
        let record = Record {
            version: STATUS_VERSION,
            recording_id: id.map(|id| id.to_string()),
            state,
            step,
            updated_unix_ms: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64),
        };
        let written = serde_json::to_vec(&record).map_err(io::Error::other).and_then(|bytes| {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            write_atomic(&self.path, &bytes)
        });
        match written {
            Err(error) if !inner.reported_failure => {
                inner.reported_failure = true;
                Some(format!("Recording status for Pi not saved: {error} ({})", self.path.display()))
            }
            _ => None,
        }
    }
}

/// Replaces `path` atomically: a uniquely named temp file in the same folder,
/// flushed, then renamed over it. The temp file is removed on failure.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let temp = path.with_file_name(format!(
        ".{name}.{}-{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed),
    ));
    let written = (|| {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_the_file_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("current.json");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert!(write_atomic(&dir.path().join("missing").join("x.json"), b"x").is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
