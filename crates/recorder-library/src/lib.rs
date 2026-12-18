//! Local recording library: one folder per recording under a configured root.
//!
//! Layout per recording: `<root>/<32-hex id>/{metadata.json, video.mp4,
//! narration.wav?, transcript.json?, screenshots/<n>.{png,json},
//! reviews/<n>.json, keyframes/{<n>.jpg,index.json},
//! overview/{<page>.jpg,index.json}}`. Only a `metadata.json` whose state is `finalized` makes
//! a recording visible. Everything, including search, is derived from these
//! folders; there is no separate index.

mod files;
mod library;
mod prune;
mod types;

pub use library::Library;
pub use prune::{PruneOutcome, PrunePlan};
pub use types::{
    AudioSource, Finalization, HitKind, InputEvent, InputEventKind, InputLog, KEYFRAMES_VERSION, KeyMoment,
    Keyframe, KeyframeIndex, KeyframeReason, KeyframesState, KeyframesStatus, LibraryError, LibraryWarning,
    Listing, MouseButtonKind, NewKeyframe, NewKeyframes, NewOverviewPage, NewRecording, NewReview,
    OverviewIndex, OverviewPage, PixelRegion, RecordingDetails, RecordingMetadata, RecordingState, Review,
    Screenshot, SearchHit, Transcript, TranscriptSegment,
};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// A canonical recording key, not a path supplied by a caller.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct RecordingId(u128);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidRecordingId;

impl RecordingId {
    /// A fresh random 128-bit id from the operating system's generator.
    pub(crate) fn generate() -> std::io::Result<Self> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(Self(u128::from_le_bytes(bytes)))
    }
}

impl FromStr for RecordingId {
    type Err = InvalidRecordingId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() != 32 || !value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(InvalidRecordingId);
        }
        u128::from_str_radix(value, 16)
            .map(Self)
            .map_err(|_| InvalidRecordingId)
    }
}

impl fmt::Display for RecordingId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

impl fmt::Display for InvalidRecordingId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a recording id is 32 lowercase hexadecimal characters")
    }
}

impl std::error::Error for InvalidRecordingId {}

impl Serialize for RecordingId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for RecordingId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// Files for one recording under the desktop app's configured local root.
/// These helpers do not open files, verify finalization, or authorize sharing.
#[derive(Clone, Debug)]
pub struct RecordingPackage {
    id: RecordingId,
    directory: PathBuf,
}

impl RecordingPackage {
    pub fn new(library_root: &Path, id: RecordingId) -> Self {
        Self {
            id,
            directory: library_root.join(id.to_string()),
        }
    }

    pub fn id(&self) -> RecordingId {
        self.id
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn video(&self) -> PathBuf {
        self.directory.join("video.mp4")
    }

    pub fn narration(&self) -> PathBuf {
        self.directory.join("narration.wav")
    }

    pub fn system_audio(&self) -> PathBuf {
        self.directory.join("system.wav")
    }

    pub fn metadata(&self) -> PathBuf {
        self.directory.join("metadata.json")
    }

    pub fn transcript(&self) -> PathBuf {
        self.directory.join("transcript.json")
    }

    pub fn events(&self) -> PathBuf {
        self.directory.join("events.json")
    }

    pub fn screenshots(&self) -> PathBuf {
        self.directory.join("screenshots")
    }

    pub fn reviews(&self) -> PathBuf {
        self.directory.join("reviews")
    }

    /// `keyframes/`: `<n>.jpg` and `index.json`.
    pub fn keyframes(&self) -> PathBuf {
        self.directory.join("keyframes")
    }

    /// `overview/`: `<page>.jpg` grids and `index.json`.
    pub fn overview(&self) -> PathBuf {
        self.directory.join("overview")
    }
}
