//! The recording library over one local root folder.

use crate::files::{numbered, publish_next, write_atomic};
use crate::types::*;
use crate::{RecordingId, RecordingPackage};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const JPEG_SIGNATURE: &[u8] = b"\xFF\xD8\xFF";
/// `index.json` in `keyframes/` and `overview/`.
const INDEX: &str = "index.json";
const INTERRUPTED: &str = "key frame extraction was interrupted (the app closed before it finished)";

type Result<T> = std::result::Result<T, LibraryError>;

/// Sidecar `screenshots/<n>.json`; the image path is derived on read.
#[derive(Serialize, Deserialize)]
struct ScreenshotRecord {
    number: u32,
    media_time_ms: u64,
    region: PixelRegion,
}

#[derive(Clone, Debug)]
pub struct Library {
    root: PathBuf,
}

impl Library {
    /// Opens (creating if needed) the library rooted at `root`.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Starts a new recording with a library-generated id, state `recording`.
    pub fn create_recording(&self, new: NewRecording) -> Result<RecordingPackage> {
        let package = loop {
            let package = RecordingPackage::new(&self.root, RecordingId::generate()?);
            match fs::create_dir(package.directory()) {
                Ok(()) => break package,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        };
        let metadata = RecordingMetadata {
            id: package.id(),
            title: new.title,
            source: new.source,
            audio: new.audio,
            state: RecordingState::Recording,
            created_at_ms: now_ms(),
            finalized_at_ms: None,
            duration_ms: None,
            encoder: None,
            frames_written: None,
            frames_dropped: None,
            keyframes: None,
        };
        write_atomic(&package.metadata(), &to_json(&metadata)?)?;
        Ok(package)
    }

    /// Marks a recording finalized, making it visible. Finalization times are
    /// strictly increasing so "latest" is unambiguous.
    pub fn finalize(&self, id: RecordingId, finalization: Finalization) -> Result<RecordingMetadata> {
        self.finalize_with_keyframes(id, finalization, None)
    }

    /// [`Self::finalize`] that also records the planned key-frame extraction
    /// (`pending` or `skipped`) in the same `metadata.json` write, so no
    /// reader sees a finalized video recording without it.
    pub fn finalize_with_keyframes(
        &self,
        id: RecordingId,
        finalization: Finalization,
        keyframes: Option<KeyframesStatus>,
    ) -> Result<RecordingMetadata> {
        let mut metadata = self.metadata(id)?;
        if metadata.state == RecordingState::Finalized {
            return Err(LibraryError::AlreadyFinalized(id));
        }
        let after_latest = self.latest()?.and_then(|m| m.finalized_at_ms).map_or(0, |t| t + 1);
        metadata.state = RecordingState::Finalized;
        metadata.finalized_at_ms = Some(now_ms().max(after_latest));
        metadata.duration_ms = Some(millis(finalization.duration));
        metadata.encoder = Some(finalization.encoder);
        metadata.frames_written = Some(finalization.frames_written);
        metadata.frames_dropped = Some(finalization.frames_dropped);
        metadata.keyframes = keyframes;
        write_atomic(&self.package(id).metadata(), &to_json(&metadata)?)?;
        Ok(metadata)
    }

    /// Stores a PNG screenshot of `region` taken at `media_time` (pauses
    /// excluded) as the next numbered file under `screenshots/`.
    pub fn add_screenshot(
        &self,
        id: RecordingId,
        media_time: Duration,
        region: PixelRegion,
        png: &[u8],
    ) -> Result<Screenshot> {
        self.metadata(id)?;
        if region.width == 0 || region.height == 0 {
            return Err(LibraryError::InvalidInput("screenshot region is empty".into()));
        }
        if !png.starts_with(PNG_SIGNATURE) {
            return Err(LibraryError::InvalidInput("screenshot is not a PNG image".into()));
        }
        let dir = self.package(id).screenshots();
        let record = |number| ScreenshotRecord {
            number,
            media_time_ms: millis(media_time),
            region,
        };
        // The image is published first and the sidecar last, under one number
        // free for both, so a sidecar only ever describes its own image.
        let image = |_| png.to_vec();
        let sidecar = |n| to_vec(&record(n));
        let number = publish_next(&dir, &[("png", &image), ("json", &sidecar)])?;
        Ok(screenshot(&dir, record(number)))
    }

    /// Finalized recordings, newest finalization first. Unreadable or unknown
    /// entries are skipped and reported in `warnings`.
    pub fn list(&self) -> Result<Listing> {
        let mut listing = Listing::default();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let warn = |problem: String| LibraryWarning { entry: name.clone(), problem };
            let Ok(id) = name.parse::<RecordingId>() else {
                listing.warnings.push(warn("not a recording folder".into()));
                continue;
            };
            match self.metadata(id) {
                Ok(m) if m.state == RecordingState::Finalized => listing.recordings.push(m),
                Ok(_) => {}
                Err(LibraryError::NotFound(_)) => listing.warnings.push(warn("missing metadata.json".into())),
                Err(error) => listing.warnings.push(warn(error.to_string())),
            }
        }
        listing
            .recordings
            .sort_by(|a, b| b.finalized_at_ms.cmp(&a.finalized_at_ms));
        Ok(listing)
    }

    /// The last finalized recording; never one still recording.
    pub fn latest(&self) -> Result<Option<RecordingMetadata>> {
        Ok(self.list()?.recordings.into_iter().next())
    }

    pub fn get(&self, id: RecordingId) -> Result<RecordingDetails> {
        let metadata = self.finalized(id)?;
        let package = self.package(id);
        let dir = package.screenshots();
        let mut screenshots = Vec::new();
        for (_, path) in numbered(&dir, "json")? {
            screenshots.push(screenshot(&dir, read_json::<ScreenshotRecord>(&path)?));
        }
        let narration = package.narration();
        let system_audio = package.system_audio();
        let video = package.video();
        Ok(RecordingDetails {
            metadata,
            has_video: video.is_file(),
            video,
            narration: narration.is_file().then_some(narration),
            system_audio: system_audio.is_file().then_some(system_audio),
            transcript_available: package.transcript().is_file(),
            events_available: package.events().is_file(),
            screenshots,
        })
    }

    /// Writes (or replaces) the transcript atomically; the recording may still
    /// be in progress or already finalized.
    pub fn write_transcript(&self, id: RecordingId, transcript: &Transcript) -> Result<()> {
        self.metadata(id)?;
        write_atomic(&self.package(id).transcript(), &to_json(transcript)?)?;
        Ok(())
    }

    pub fn transcript(&self, id: RecordingId) -> Result<Option<Transcript>> {
        self.finalized(id)?;
        read_optional(&self.package(id).transcript())
    }

    /// Writes (or replaces) the structured click/keystroke event log atomically;
    /// the recording may still be in progress or already finalized.
    pub fn write_events(&self, id: RecordingId, log: &InputLog) -> Result<()> {
        self.metadata(id)?;
        write_atomic(&self.package(id).events(), &to_json(log)?)?;
        Ok(())
    }

    /// Reads `events.json` for a finalized recording, or `None` if absent.
    pub fn events(&self, id: RecordingId) -> Result<Option<InputLog>> {
        self.finalized(id)?;
        read_optional(&self.package(id).events())
    }

    /// Appends a completed review as a new numbered file; never overwrites.
    pub fn append_review(&self, id: RecordingId, review: NewReview) -> Result<Review> {
        self.finalized(id)?;
        if review.summary.trim().is_empty() {
            return Err(LibraryError::InvalidInput("review summary is empty".into()));
        }
        let created_at_ms = now_ms();
        let build = |number| Review {
            number,
            created_at_ms,
            reviewer: review.reviewer.clone(),
            summary: review.summary.clone(),
            key_moments: review.key_moments.clone(),
        };
        let content = |n| to_vec(&build(n));
        let number = publish_next(&self.package(id).reviews(), &[("json", &content)])?;
        Ok(build(number))
    }

    /// Reviews in the order they were appended. Fails with `Corrupt` if any
    /// review file is unreadable (search, in contrast, skips only that file).
    pub fn reviews(&self, id: RecordingId) -> Result<Vec<Review>> {
        self.finalized(id)?;
        numbered(&self.package(id).reviews(), "json")?
            .iter()
            .map(|(_, path)| read_json(path))
            .collect()
    }

    /// Case-insensitive search (every whitespace-separated term must occur)
    /// over titles, review summaries, key-moment notes and transcript text of
    /// finalized recordings, newest first. Each unreadable review or
    /// transcript file is skipped on its own; the rest is still searched.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut hits = Vec::new();
        if terms.is_empty() || limit == 0 {
            return Ok(hits);
        }
        let matches = |text: &str| {
            let text = text.to_lowercase();
            terms.iter().all(|term| text.contains(term.as_str()))
        };
        for recording in self.list()?.recordings {
            let hit = |kind, media_time_ms, review_number, text: &str| SearchHit {
                recording_id: recording.id,
                recording_title: recording.title.clone(),
                kind,
                media_time_ms,
                review_number,
                text: text.to_string(),
            };
            // Stop at the limit, without reading further reviews or transcripts.
            let mut push = |found: SearchHit| {
                hits.push(found);
                hits.len() >= limit
            };
            if matches(&recording.title) && push(hit(HitKind::Title, None, None, &recording.title)) {
                break;
            }
            for (_, path) in numbered(&self.package(recording.id).reviews(), "json")? {
                let Ok(review) = read_json::<Review>(&path) else { continue };
                if matches(&review.summary)
                    && push(hit(HitKind::ReviewSummary, None, Some(review.number), &review.summary))
                {
                    return Ok(hits);
                }
                for moment in review.key_moments.iter().filter(|m| matches(&m.note)) {
                    if push(hit(HitKind::KeyMoment, Some(moment.at_ms), Some(review.number), &moment.note)) {
                        return Ok(hits);
                    }
                }
            }
            let transcript = self.transcript(recording.id).ok().flatten().unwrap_or_default();
            for segment in transcript.segments.iter().filter(|s| matches(&s.text)) {
                if push(hit(HitKind::Transcript, Some(segment.start_ms), None, &segment.text)) {
                    return Ok(hits);
                }
            }
        }
        Ok(hits)
    }


    /// Writes key frames, overview grids and both index files, then marks
    /// `metadata.json` `keyframes` ready. Frames and pages are numbered from 1
    /// in the given order; file names derive from those numbers. Nothing is
    /// written when any image is not a JPEG or a page names a missing frame.
    pub fn write_keyframes(&self, id: RecordingId, new: &NewKeyframes) -> Result<KeyframesStatus> {
        let mut metadata = self.finalized(id)?;
        let invalid = |reason: String| Err(LibraryError::InvalidInput(reason));
        for (index, frame) in new.frames.iter().enumerate() {
            if !frame.jpeg.starts_with(JPEG_SIGNATURE) {
                return invalid(format!("key frame {} is not a JPEG image", index + 1));
            }
        }
        for (index, page) in new.pages.iter().enumerate() {
            let page_number = index + 1;
            if let Some(missing) = page.keyframes.iter().find(|&&n| n == 0 || n as usize > new.frames.len()) {
                return invalid(format!("overview page {page_number} lists key frame {missing}, which does not exist"));
            }
            if !page.jpeg.starts_with(JPEG_SIGNATURE) {
                return invalid(format!("overview page {page_number} is not a JPEG image"));
            }
        }
        let package = self.package(id);
        let (frames_dir, overview_dir) = (package.keyframes(), package.overview());
        fs::create_dir_all(&frames_dir)?;
        fs::create_dir_all(&overview_dir)?;
        let mut frames = Vec::with_capacity(new.frames.len());
        for (number, frame) in (1u32..).zip(&new.frames) {
            write_atomic(&frames_dir.join(format!("{number}.jpg")), &frame.jpeg)?;
            frames.push(Keyframe {
                number,
                media_time_ms: frame.media_time_ms,
                reasons: frame.reasons.clone(),
                file: format!("keyframes/{number}.jpg"),
                width: frame.width,
                height: frame.height,
            });
        }
        let mut pages = Vec::with_capacity(new.pages.len());
        for (page, grid) in (1u32..).zip(&new.pages) {
            write_atomic(&overview_dir.join(format!("{page}.jpg")), &grid.jpeg)?;
            pages.push(OverviewPage {
                page,
                file: format!("overview/{page}.jpg"),
                keyframes: grid.keyframes.clone(),
                from_ms: grid.from_ms,
                to_ms: grid.to_ms,
            });
        }
        // Indexes after their images, metadata last: `ready` means every file exists.
        let overview = OverviewIndex { version: KEYFRAMES_VERSION, pages };
        write_atomic(&overview_dir.join(INDEX), &to_json(&overview)?)?;
        let index = KeyframeIndex {
            version: KEYFRAMES_VERSION,
            frames,
            dropped_near_duplicates: new.dropped_near_duplicates,
        };
        write_atomic(&frames_dir.join(INDEX), &to_json(&index)?)?;
        let status = KeyframesStatus {
            status: KeyframesState::Ready,
            count: index.frames.len() as u32,
            pages: overview.pages.len() as u32,
            error: None,
        };
        metadata.keyframes = Some(status.clone());
        write_atomic(&package.metadata(), &to_json(&metadata)?)?;
        Ok(status)
    }

    /// Records key-frame progress (`pending`, `failed`, `skipped`) in
    /// `metadata.json`, keeping every other field.
    pub fn set_keyframes_status(&self, id: RecordingId, status: KeyframesStatus) -> Result<()> {
        let mut metadata = self.finalized(id)?;
        metadata.keyframes = Some(status);
        write_atomic(&self.package(id).metadata(), &to_json(&metadata)?)?;
        Ok(())
    }

    /// Marks `failed` every finalized recording still `pending`, as left by
    /// an app that closed mid-extraction. Call only while no extraction runs
    /// (at start-up). Returns the recordings it changed, newest first.
    pub fn resolve_interrupted_keyframes(&self) -> Result<Vec<RecordingId>> {
        let mut resolved = Vec::new();
        for metadata in self.list()?.recordings {
            if metadata.keyframes.as_ref().is_some_and(|k| k.status == KeyframesState::Pending) {
                self.set_keyframes_status(metadata.id, KeyframesStatus::failed(INTERRUPTED))?;
                resolved.push(metadata.id);
            }
        }
        Ok(resolved)
    }

    /// `keyframes/index.json`, or `None` before (or without) extraction.
    pub fn keyframes(&self, id: RecordingId) -> Result<Option<KeyframeIndex>> {
        self.finalized(id)?;
        read_optional(&self.package(id).keyframes().join(INDEX))
    }

    /// `overview/index.json`, or `None` before (or without) extraction.
    pub fn overview(&self, id: RecordingId) -> Result<Option<OverviewIndex>> {
        self.finalized(id)?;
        read_optional(&self.package(id).overview().join(INDEX))
    }

    /// The JPEG of key frame `number`, which must be in the index; the path
    /// derives from the number, never from the index's `file`.
    pub fn keyframe_jpeg(&self, id: RecordingId, number: u32) -> Result<Vec<u8>> {
        let frames = self.keyframes(id)?.map(|index| index.frames).unwrap_or_default();
        if !frames.iter().any(|frame| frame.number == number) {
            return Err(LibraryError::InvalidInput(format!(
                "recording {id} has no key frame {number} (it has {})",
                frames.len()
            )));
        }
        Ok(fs::read(self.package(id).keyframes().join(format!("{number}.jpg")))?)
    }

    /// The JPEG of overview grid `page`, which must be in the index.
    pub fn overview_jpeg(&self, id: RecordingId, page: u32) -> Result<Vec<u8>> {
        let pages = self.overview(id)?.map(|index| index.pages).unwrap_or_default();
        if !pages.iter().any(|entry| entry.page == page) {
            return Err(LibraryError::InvalidInput(format!(
                "recording {id} has no overview page {page} (it has {})",
                pages.len()
            )));
        }
        Ok(fs::read(self.package(id).overview().join(format!("{page}.jpg")))?)
    }

    fn package(&self, id: RecordingId) -> RecordingPackage {
        RecordingPackage::new(&self.root, id)
    }

    /// Metadata of an existing recording in any state.
    fn metadata(&self, id: RecordingId) -> Result<RecordingMetadata> {
        read_metadata(&self.package(id))
    }

    /// Metadata of a visible (finalized) recording.
    fn finalized(&self, id: RecordingId) -> Result<RecordingMetadata> {
        let metadata = self.metadata(id)?;
        match metadata.state {
            RecordingState::Finalized => Ok(metadata),
            RecordingState::Recording => Err(LibraryError::NotFound(id)),
        }
    }
}

fn screenshot(dir: &Path, record: ScreenshotRecord) -> Screenshot {
    Screenshot {
        number: record.number,
        media_time_ms: record.media_time_ms,
        region: record.region,
        image: dir.join(format!("{}.png", record.number)),
    }
}

fn read_optional<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| LibraryError::Corrupt { path: path.to_path_buf(), reason: e.to_string() }),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn read_metadata(package: &RecordingPackage) -> Result<RecordingMetadata> {
    let id = package.id();
    let path = package.metadata();
    let metadata: RecordingMetadata = match read_optional(&path)? {
        Some(metadata) => metadata,
        None => return Err(LibraryError::NotFound(id)),
    };
    if metadata.id != id {
        return Err(LibraryError::Corrupt {
            path,
            reason: format!("records id {} instead of {id}", metadata.id),
        });
    }
    Ok(metadata)
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    read_optional(path)?.ok_or_else(|| LibraryError::Corrupt {
        path: path.to_path_buf(),
        reason: "disappeared while reading".into(),
    })
}

/// Serializes the library's own plain-data types (strings, integers, enums),
/// for which writing JSON to memory cannot fail.
fn to_vec<T: Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec_pretty(value).expect("library records always serialize")
}

fn to_json<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(value).map_err(|e| LibraryError::InvalidInput(e.to_string()))
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, millis)
}
