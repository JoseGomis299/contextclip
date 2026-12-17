//! Explicit retention for old finalized packages. Never called by library open.

use crate::library::{read_json, read_metadata};
use crate::{InputLog, RecordingId, RecordingMetadata, RecordingPackage, RecordingState, Transcript};
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// An in-memory preview, tied to the existing root and exact candidates seen.
/// Dropping it does nothing. Apply only after the user confirms this preview.
#[derive(Debug)]
pub struct PrunePlan {
    root: PathBuf,
    root_created: SystemTime,
    cutoff: Duration,
    candidates: Vec<Candidate>,
}

#[derive(Debug)]
pub enum PruneOutcome {
    Removed(RecordingId),
    /// No longer safe to delete (e.g. active, changed, or missing).
    Skipped(RecordingId),
    /// Deletion failed; some owned files may already have been removed.
    Failed(RecordingId, io::Error),
}

impl PrunePlan {
    /// Previews packages finalized strictly before `finalized_before`. The root
    /// must already exist and neither it nor its ancestors may be links.
    /// Only packages consisting of known recorder files are eligible; unknown
    /// files and all subdirectories (including screenshots and reviews) are
    /// left untouched. Callers must exclude active/processing/staged IDs and
    /// coordinate apply with their own jobs that read or write these packages.
    pub fn preview(root: &Path, finalized_before: SystemTime, protected: &[RecordingId]) -> io::Result<Self> {
        if root.as_os_str().is_empty() || root.components().any(|part| part == Component::ParentDir) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected an existing library root without '..'"));
        }
        let root = std::path::absolute(root)?;
        let directories = open_root(&root)?;
        let root_created = directories.last().expect("absolute path has a root").metadata.created()?;
        let cutoff = finalized_before.duration_since(UNIX_EPOCH).unwrap_or_default();
        let mut candidates = Vec::new();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let Some(id) = entry.file_name().to_str().and_then(|name| name.parse::<RecordingId>().ok()) else {
                continue;
            };
            if !protected.contains(&id)
                && let Some((candidate, _directory)) = snapshot(&RecordingPackage::new(&root, id), cutoff)
            {
                candidates.push(candidate);
            }
        }
        candidates.sort_unstable_by_key(|c| (c.metadata.finalized_at_ms, c.metadata.id.to_string()));
        Ok(Self { root, root_created, cutoff, candidates })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn candidates(&self) -> impl Iterator<Item = &RecordingMetadata> {
        self.candidates.iter().map(|candidate| &candidate.metadata)
    }

    /// Revalidates the previewed candidates with the current protected IDs.
    /// Never discovers or deletes additional packages during apply.
    pub fn apply(self, protected: &[RecordingId]) -> io::Result<Vec<PruneOutcome>> {
        let directories = open_root(&self.root)?;
        if directories.last().expect("absolute path has a root").metadata.created()? != self.root_created {
            return Err(io::Error::other("library root changed since preview"));
        }
        let mut outcomes = Vec::with_capacity(self.candidates.len());
        for expected in self.candidates {
            let id = expected.metadata.id;
            let package = RecordingPackage::new(&self.root, id);
            if !protected.contains(&id)
                && let Some((current, directory)) = snapshot(&package, self.cutoff)
                && current == expected
            {
                outcomes.push(match remove(&package, &expected, directory) {
                    Ok(()) => PruneOutcome::Removed(id),
                    Err(error) => PruneOutcome::Failed(id, error),
                });
            } else {
                outcomes.push(PruneOutcome::Skipped(id));
            }
        }
        Ok(outcomes)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    created: SystemTime,
    modified: SystemTime,
    len: u64,
}

impl Stamp {
    fn new(metadata: &Metadata) -> io::Result<Self> {
        Ok(Self { created: metadata.created()?, modified: metadata.modified()?, len: metadata.len() })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Candidate {
    metadata: RecordingMetadata,
    directory: Stamp,
    files: Vec<(PathBuf, Stamp)>,
}

fn snapshot(package: &RecordingPackage, cutoff: Duration) -> Option<(Candidate, Directory)> {
    let directory = Directory::open(package.directory()).ok()?;
    let directory_stamp = Stamp::new(&directory.metadata).ok()?;
    let metadata_path = package.metadata();
    let metadata_stamp = regular_file(&metadata_path).ok()?;
    let metadata = read_metadata(package).ok()?;
    let finalized = metadata.finalized_at_ms?;
    if metadata.state != RecordingState::Finalized
        || finalized == 0
        || finalized < metadata.created_at_ms
        || Duration::from_millis(finalized) >= cutoff
    {
        return None;
    }
    let transcript = package.transcript();
    let events = package.events();
    let owned = [package.video(), package.narration(), package.system_audio(), transcript.clone(), events.clone()];
    let mut files = Vec::new();
    for entry in fs::read_dir(package.directory()).ok()? {
        let entry = entry.ok()?;
        let path = entry.path();
        if path == metadata_path {
            continue;
        }
        // The app also writes loopback.wav as a local Whisper input for video.
        if !owned.contains(&path) && entry.file_name() != "loopback.wav" {
            return None;
        }
        let stamp = regular_file(&path).ok()?;
        if path == transcript {
            read_json::<Transcript>(&path).ok()?;
        } else if path == events {
            read_json::<InputLog>(&path).ok()?;
        }
        files.push((path, stamp));
    }
    files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    // Keep metadata visible if a media file cannot be deleted. Always verify
    // it again: the app publishes metadata and sidecars by atomic replacement.
    files.push((metadata_path, metadata_stamp));
    if Stamp::new(&directory_metadata(package.directory()).ok()?).ok()? != directory_stamp
        || files.iter().any(|(path, stamp)| regular_file(path).as_ref().ok() != Some(stamp))
    {
        return None;
    }
    Some((Candidate { metadata, directory: directory_stamp, files }, directory))
}

fn remove(package: &RecordingPackage, candidate: &Candidate, directory: Directory) -> io::Result<()> {
    for (path, expected) in &candidate.files {
        // No recursive deletion: unpreviewed artifacts are never removed,
        // even if another writer adds one while deletion is in progress.
        directory_metadata(package.directory())?;
        if regular_file(path)? != *expected {
            return Err(io::Error::other("recording file changed during apply"));
        }
        fs::remove_file(path)?;
    }
    drop(directory);
    if directory_metadata(package.directory())?.created()? != candidate.directory.created {
        return Err(io::Error::other("recording directory changed during apply"));
    }
    fs::remove_dir(package.directory())
}

fn plain(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    !metadata.is_symlink()
}

fn directory_metadata(path: &Path) -> io::Result<Metadata> {
    verify_directory(fs::symlink_metadata(path)?)
}

fn verify_directory(metadata: Metadata) -> io::Result<Metadata> {
    if !metadata.is_dir() || !plain(&metadata) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "retention requires a plain directory"));
    }
    Ok(metadata)
}

fn regular_file(path: &Path) -> io::Result<Stamp> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || !plain(&metadata) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "retention requires a regular file"));
    }
    Stamp::new(&metadata)
}

struct Directory {
    metadata: Metadata,
    #[cfg(windows)]
    _handle: fs::File,
}

impl Directory {
    fn open(path: &Path) -> io::Result<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ_WRITE: u32 = 0x1 | 0x2;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            // Pin ancestors and the package while using paths under them.
            // No delete-sharing: Windows refuses a concurrent rename/removal.
            let handle = fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)?;
            Ok(Self { metadata: verify_directory(handle.metadata()?)?, _handle: handle })
        }
        #[cfg(not(windows))]
        {
            Ok(Self { metadata: directory_metadata(path)? })
        }
    }
}

fn open_root(root: &Path) -> io::Result<Vec<Directory>> {
    let mut path = PathBuf::new();
    let mut directories = Vec::new();
    for component in root.components() {
        path.push(component.as_os_str());
        if !matches!(component, Component::Prefix(_)) {
            directories.push(Directory::open(&path)?);
        }
    }
    Ok(directories)
}
