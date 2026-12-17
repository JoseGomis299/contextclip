//! Serde types shared with the app, transcription and MCP crates.

use crate::RecordingId;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioSource {
    Microphone,
    Application,
    System,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub source: AudioSource,
    pub text: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Transcript {
    pub language: Option<String>,
    pub segments: Vec<TranscriptSegment>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButtonKind {
    Left,
    Right,
    Middle,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputEventKind {
    Click { button: MouseButtonKind, x: u32, y: u32 },
    Key { label: String, is_chord: bool },
}

/// One mouse click or keystroke stamped on the pause-excluded media timeline.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InputEvent {
    pub at_ms: u64,
    #[serde(flatten)]
    pub kind: InputEventKind,
}

/// Structured input log (`events.json`), recorded only while the input overlay
/// is enabled.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct InputLog {
    pub events: Vec<InputEvent>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct KeyMoment {
    pub at_ms: u64,
    pub note: String,
}

/// A completed review summary to append to a recording's history.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NewReview {
    pub summary: String,
    pub key_moments: Vec<KeyMoment>,
    pub reviewer: String,
}

/// A stored review; `number` starts at 1 and never repeats for a recording.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Review {
    pub number: u32,
    pub created_at_ms: u64,
    pub reviewer: String,
    pub summary: String,
    pub key_moments: Vec<KeyMoment>,
}

/// A region of the recorded source, in its pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PixelRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Screenshot {
    pub number: u32,
    /// Media time the capture was invoked at, pauses excluded.
    pub media_time_ms: u64,
    pub region: PixelRegion,
    pub image: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NewRecording {
    pub title: String,
    /// Human-readable capture target, e.g. a monitor or application name.
    pub source: String,
    pub audio: Vec<AudioSource>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Finalization {
    pub duration: Duration,
    pub encoder: String,
    pub frames_written: u64,
    pub frames_dropped: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecordingState {
    Recording,
    Finalized,
}

/// Contents of `metadata.json`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecordingMetadata {
    pub id: RecordingId,
    pub title: String,
    pub source: String,
    pub audio: Vec<AudioSource>,
    pub state: RecordingState,
    pub created_at_ms: u64,
    #[serde(default)]
    pub finalized_at_ms: Option<u64>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub encoder: Option<String>,
    #[serde(default)]
    pub frames_written: Option<u64>,
    #[serde(default)]
    pub frames_dropped: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecordingDetails {
    pub metadata: RecordingMetadata,
    pub video: PathBuf,
    #[serde(default)]
    pub has_video: bool,
    pub narration: Option<PathBuf>,
    #[serde(default)]
    pub system_audio: Option<PathBuf>,
    pub transcript_available: bool,
    #[serde(default)]
    pub events_available: bool,
    pub screenshots: Vec<Screenshot>,
}

/// A folder under the root that could not be read as a recording.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LibraryWarning {
    pub entry: String,
    pub problem: String,
}

/// Finalized recordings, newest finalization first, plus skipped entries.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Listing {
    pub recordings: Vec<RecordingMetadata>,
    pub warnings: Vec<LibraryWarning>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HitKind {
    Title,
    ReviewSummary,
    KeyMoment,
    Transcript,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub recording_id: RecordingId,
    pub recording_title: String,
    pub kind: HitKind,
    /// Present for key moments and transcript segments.
    pub media_time_ms: Option<u64>,
    /// Present for review summaries and key moments.
    pub review_number: Option<u32>,
    pub text: String,
}

#[derive(Debug)]
pub enum LibraryError {
    /// No visible recording with this id (unknown, or still recording for
    /// operations that need a finalized one).
    NotFound(RecordingId),
    AlreadyFinalized(RecordingId),
    InvalidInput(String),
    Corrupt { path: PathBuf, reason: String },
    Io(std::io::Error),
}

impl fmt::Display for LibraryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "recording {id} not found"),
            Self::AlreadyFinalized(id) => write!(f, "recording {id} is already finalized"),
            Self::InvalidInput(reason) => write!(f, "invalid input: {reason}"),
            Self::Corrupt { path, reason } => write!(f, "{} is corrupt: {reason}", path.display()),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for LibraryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for LibraryError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
