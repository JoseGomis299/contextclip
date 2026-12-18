//! The recorder's status for local readers such as the Pi extension.
//!
//! One small JSON file, `<library_root>/.status/current.json`, replaced
//! atomically (temp file + rename) so a reader never sees a partial write:
//!
//! ```json
//! {"version":1,"recording_id":"<32 hex>"|null,"state":"idle"|"recording"|"processing"|"done"|"failed",
//!  "step":string|null,"live_text":string|null,"updated_unix_ms":number}
//! ```
//!
//! `live_text` is the provisional caption, present only while recording and
//! cleared at Stop. The file never carries audio or the final transcript.
//! Writing is best effort: a failure is reported once and never affects the
//! recording.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use recorder_library::RecordingId;
use recorder_transcribe::TranscriptionStep;
use serde::Serialize;

use crate::session::ProcessingStage;

pub const STATUS_VERSION: u32 = 1;
/// Live text is rewritten at most this often (about two writes a second).
pub const LIVE_TEXT_INTERVAL: Duration = Duration::from_millis(500);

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

/// The state and step a processing milestone publishes.
pub fn stage_status(stage: &ProcessingStage) -> (StatusState, &'static str) {
    use StatusState::{Done, Failed, Processing};
    match stage {
        ProcessingStage::Finalized => (Processing, "recording_saved"),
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
    }
}

#[derive(Serialize)]
struct Record<'a> {
    version: u32,
    recording_id: Option<String>,
    state: StatusState,
    step: Option<&'a str>,
    live_text: Option<&'a str>,
    updated_unix_ms: u64,
}

#[derive(Default)]
struct Inner {
    /// The newest recording started; older recordings' updates are ignored.
    current: Option<RecordingId>,
    /// Live text last written for `current`, and when.
    live: Option<String>,
    live_at: Option<Instant>,
    reported_failure: bool,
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
        inner.current = None;
        inner.live = None;
        self.write(&mut inner, None, StatusState::Idle, None, None)
    }

    pub(crate) fn recording(&self, id: RecordingId) -> Option<String> {
        let mut inner = self.lock();
        inner.current = Some(id);
        inner.live = None;
        inner.live_at = None;
        self.write(&mut inner, Some(id), StatusState::Recording, None, None)
    }

    /// The live caption polled while recording, written when it changed and
    /// the last live write is at least [`LIVE_TEXT_INTERVAL`] old.
    pub(crate) fn live(&self, id: RecordingId, caption: Option<&str>) -> Option<String> {
        let mut inner = self.lock();
        let text = caption.map(|caption| caption.strip_prefix("Live: ").unwrap_or(caption).to_owned());
        if inner.current != Some(id) || inner.live == text {
            return None;
        }
        let now = Instant::now();
        if inner.live_at.is_some_and(|at| now.duration_since(at) < LIVE_TEXT_INTERVAL) {
            return None;
        }
        inner.live_at = Some(now);
        inner.live.clone_from(&text);
        self.write(&mut inner, Some(id), StatusState::Recording, None, text.as_deref())
    }

    /// A step of `id` after Stop; live text is gone from here on.
    pub(crate) fn step(&self, id: RecordingId, state: StatusState, step: &str) -> Option<String> {
        let mut inner = self.lock();
        if inner.current != Some(id) {
            return None;
        }
        inner.live = None;
        self.write(&mut inner, Some(id), state, Some(step), None)
    }

    pub(crate) fn stage(&self, id: RecordingId, stage: &ProcessingStage) -> Option<String> {
        let (state, step) = stage_status(stage);
        self.step(id, state, step)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(
        &self, inner: &mut Inner, id: Option<RecordingId>, state: StatusState, step: Option<&str>,
        live_text: Option<&str>,
    ) -> Option<String> {
        let record = Record {
            version: STATUS_VERSION,
            recording_id: id.map(|id| id.to_string()),
            state,
            step,
            live_text,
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
