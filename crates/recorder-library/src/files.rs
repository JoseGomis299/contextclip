//! Crash-safe file publication: readers never see a partially written file.

use crate::RecordingId;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

/// Writes `bytes` to a new hidden temp file in `dir`.
fn write_temp(dir: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let path = dir.join(format!(".tmp-{}", RecordingId::generate()?));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&path)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    if let Err(error) = written {
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

/// Replaces `path` atomically (temp file in the same folder + rename).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let temp = write_temp(dir, bytes)?;
    fs::rename(&temp, path).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

/// Publishes `bytes` as `path` only if it does not exist yet. Returns
/// `Ok(false)` when it already exists; existing files are never replaced.
pub fn publish_new(path: &Path, bytes: &[u8]) -> io::Result<bool> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let temp = write_temp(dir, bytes)?;
    let linked = fs::hard_link(&temp, path);
    let _ = fs::remove_file(&temp);
    match linked {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
        // Volumes without hard links: create-new is still never-overwrite.
        Err(_) => match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(mut file) => file.write_all(bytes).and_then(|()| file.sync_all()).map(|()| true),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error),
        },
    }
}

/// Publishes one file per extension under a single number `n` in `dir`
/// (numbering from 1, after every existing `<n>.<ext>` of any listed
/// extension, in any letter case). Parts are published in order; if any part
/// collides, the parts already published under that number are removed and
/// the next number is tried, so a later part never pairs with a stale earlier
/// one. Returns the number used.
pub fn publish_next(
    dir: &Path,
    parts: &[(&str, &dyn Fn(u32) -> Vec<u8>)],
) -> io::Result<u32> {
    fs::create_dir_all(dir)?;
    let mut number = 1;
    for (ext, _) in parts {
        if let Some((last, _)) = numbered(dir, ext)?.last() {
            number = number.max(last + 1);
        }
    }
    loop {
        let mut published = Vec::new();
        for (ext, content) in parts {
            let path = dir.join(format!("{number}.{ext}"));
            let created = publish_new(&path, &content(number));
            if !matches!(created, Ok(true)) {
                for path in &published {
                    let _ = fs::remove_file(path);
                }
                created?;
                break;
            }
            published.push(path);
        }
        if published.len() == parts.len() {
            return Ok(number);
        }
        // Any entry that blocks a name (another writer, a case alias)
        // moves on to the next number.
        number = number
            .checked_add(1)
            .ok_or_else(|| io::Error::other("numbered files exhausted"))?;
    }
}

/// Files named `<n>.<ext>` in `dir` (extension in any letter case),
/// ascending. A missing folder is empty.
pub fn numbered(dir: &Path, ext: &str) -> io::Result<Vec<(u32, PathBuf)>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some((stem, found_ext)) = name.to_str().and_then(|n| n.split_once('.')) else {
            continue;
        };
        if !found_ext.eq_ignore_ascii_case(ext) {
            continue;
        }
        if let Ok(number) = stem.parse::<u32>()
            && number.to_string() == stem
        {
            found.push((number, entry.path()));
        }
    }
    found.sort();
    Ok(found)
}
