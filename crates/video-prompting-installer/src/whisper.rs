//! Stages verified whisper.cpp releases before updating the Windows runtime.

use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata, OpenOptions},
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::archive;

mod pins;

const EXES: [&str; 2] = ["whisper-cli.exe", "whisper-server.exe"];
const INSTALL_RECORD: &str = ".whisper-install.json";
const LOCK: &str = ".whisper-install.lock";

struct Artifact<'a> {
    name: &'static str,
    url: &'static str,
    sha256: &'a str,
}

struct Selection<'a> {
    backend: &'a str,
    binary: Artifact<'a>,
    model: Artifact<'a>,
    vad: Artifact<'a>,
}

/// Installs or updates Whisper in `dest`, using `cpu` or `cuda` and the selected
/// `tiny`, `small`, or `turbo` model. The pinned Silero VAD is also installed.
///
/// # Errors
/// Returns an error for an invalid choice or when staging, validation, or
/// installation fails. The destination is not changed until validation passes.
pub fn install(dest: &Path, model: &str, backend: &str) -> Result<(), String> {
    let selection = pins::select(model, backend)?;
    install_with(dest, &selection, archive::download, smoke_test)
}

fn install_with(
    dest: &Path,
    selection: &Selection<'_>,
    mut download: impl FnMut(&str, &Path) -> Result<(), String>,
    mut smoke: impl FnMut(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let dest = std::path::absolute(dest).map_err(|error| error.to_string())?;
    let _lock = destination_lock(&dest)?;
    let parent = dest.parent().ok_or("Whisper destination must not be a root directory")?;
    let existing = metadata(&dest)?;
    if existing.as_ref().is_some_and(|info| !info.is_dir() || is_link(info)) {
        return Err(format!("Whisper destination is not a regular directory: {}", dest.display()));
    }

    fs::create_dir_all(parent).map_err(|error| path_error(parent, error))?;
    // Keeping staging on the destination volume allows promotion and rollback by rename.
    let stage = tempfile::Builder::new()
        .prefix(".vp-whisper-")
        .tempdir_in(parent)
        .map_err(|error| path_error(parent, error))?;
    let mut changes = BTreeMap::new();
    let binaries = {
        // Always stage from the pinned archive. A local record is not a trust anchor.
        let zip = fetch(&selection.binary, stage.path(), &mut download)?;
        let extract = stage.path().join("extract");
        archive::extract(&zip, &extract)
            .map_err(|error| format!("{}: {error}", selection.binary.name))?;
        let dir = binary_directory(&extract)?;
        let files = runtime_files(&dir)?;
        let record = stage.path().join(INSTALL_RECORD);
        write_record(selection, &files, &record)?;
        changes.extend(files.into_iter().map(|(name, path)| (name, Some(path))));
        changes.insert(INSTALL_RECORD.into(), Some(record));
        dir
    };

    for artifact in [&selection.model, &selection.vad] {
        let target = dest.join(artifact.name);
        if !regular_file(&target)? || archive::verify(&target, artifact.sha256).is_err() {
            let staged = fetch(artifact, stage.path(), &mut download)?;
            changes.insert(artifact.name.into(), Some(staged));
        }
    }

    smoke(&binaries)?;
    if existing.is_some() {
        for entry in fs::read_dir(&dest).map_err(|error| path_error(&dest, error))? {
            let entry = entry.map_err(|error| path_error(&dest, error))?;
            let Ok(name) = entry.file_name().into_string() else { continue };
            let lower = name.to_ascii_lowercase();
            // Runtime families listed here are managed by the legacy installer too.
            let stale_model = lower != selection.model.name && pins::is_managed_model(&lower);
            if stale_model
                && !changes.keys().any(|key: &String| key.eq_ignore_ascii_case(&name))
            {
                let path = entry.path();
                if let Some(info) = metadata(&path)? {
                    if is_link(&info) {
                        return Err(format!("Cannot retire linked Whisper file: {}", path.display()));
                    }
                    if info.is_file() {
                        changes.insert(name, None);
                    }
                }
            }
        }
    }

    promote(&dest, existing.is_some(), stage, changes)
}

fn fetch(
    artifact: &Artifact<'_>,
    dir: &Path,
    download: &mut impl FnMut(&str, &Path) -> Result<(), String>,
) -> Result<PathBuf, String> {
    let file = dir.join(artifact.name);
    download(artifact.url, &file)
        .and_then(|()| archive::verify(&file, artifact.sha256))
        .map_err(|error| format!("{}: {error}", artifact.name))?;
    Ok(file)
}

fn binary_directory(root: &Path) -> Result<PathBuf, String> {
    for dir in [root.join("Release"), root.to_path_buf()] {
        if regular_file(&dir.join(EXES[0]))? {
            return Ok(dir);
        }
    }
    let mut pending = vec![root.to_path_buf()];
    let mut found = None;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).map_err(|error| path_error(&dir, error))? {
            let entry = entry.map_err(|error| path_error(&dir, error))?;
            let kind = entry.file_type().map_err(|error| path_error(&entry.path(), error))?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() && entry.file_name().eq_ignore_ascii_case(EXES[0]) {
                if found.is_some() {
                    return Err(format!("Archive contains multiple nested copies of {}", EXES[0]));
                }
                found = Some(dir.clone());
            }
        }
    }
    found.ok_or_else(|| format!("Extracted archive did not contain {}", EXES[0]))
}

fn runtime_files(dir: &Path) -> Result<BTreeMap<String, PathBuf>, String> {
    let mut files = BTreeMap::new();
    for exe in EXES {
        let path = dir.join(exe);
        if !regular_file(&path)? {
            return Err(format!("Extracted archive is missing {exe} in {}", dir.display()));
        }
        files.insert(exe.into(), path);
    }
    for entry in fs::read_dir(dir).map_err(|error| path_error(dir, error))? {
        let entry = entry.map_err(|error| path_error(dir, error))?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        if is_dll_name(&name) && regular_file(&entry.path())? {
            files.insert(name, entry.path());
        }
    }
    Ok(files)
}

fn is_dll_name(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".dll")
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        && name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
}

fn is_legacy_runtime_dll(lower: &str) -> bool {
    lower.ends_with(".dll") && (matches!(lower, "whisper.dll" | "parakeet.dll" | "sdl2.dll")
        || ["ggml", "cublas", "cudart", "nvblas", "nvrtc"].iter().any(|prefix| lower.starts_with(prefix)))
}

fn write_record(
    selection: &Selection<'_>,
    files: &BTreeMap<String, PathBuf>,
    path: &Path,
) -> Result<(), String> {
    for (_name, file) in files {
        let mut hash = Sha256::new();
        let mut stream = File::open(file).map_err(|error| path_error(file, error))?;
        let size = io::copy(&mut stream, &mut hash).map_err(|error| path_error(file, error))?;
        let digest = format!("{:x}", hash.finalize());
        let _ = (digest, size);
    }
    let record = json!({
        "version": pins::VERSION,
        "backend": selection.backend,
        "archiveName": selection.binary.name,
        "archiveSha256": selection.binary.sha256,
    });
    fs::write(path, record.to_string()).map_err(|error| path_error(path, error))
}

fn destination_lock(dest: &Path) -> Result<File, String> {
    let parent = dest.parent().ok_or("Missing destination parent")?;
    fs::create_dir_all(parent).map_err(|error| path_error(parent, error))?;
    let path = parent.join(LOCK);
    let file = OpenOptions::new().read(true).write(true).create(true).open(&path)
        .map_err(|error| path_error(&path, error))?;
    file.try_lock().map_err(|_| format!("Another Whisper installation holds the destination lock: {}", path.display()))?;
    Ok(file)
}

fn smoke_test(dir: &Path) -> Result<(), String> {
    let dir = dir.canonicalize().map_err(|error| path_error(dir, error))?;
    for exe in EXES {
        let mut command = Command::new(dir.join(exe));
        command.arg("--help").current_dir(&dir)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let error = |message| format!("Smoke test failed for '{exe} --help': {message}");
        let mut child = command.spawn().map_err(|cause| error(cause.to_string()))?;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let failure = match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(status)) => return Err(error(status.to_string())),
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
                Ok(None) => "timed out after 15 seconds".to_owned(),
                Err(cause) => cause.to_string(),
            };
            if child.kill().is_ok() {
                let _ = child.wait();
            }
            return Err(error(failure));
        }
    }
    Ok(())
}

fn promote(
    dest: &Path,
    already_exists: bool,
    stage: TempDir,
    changes: BTreeMap<String, Option<PathBuf>>,
) -> Result<(), String> {
    if changes.is_empty() { return Ok(()); }
    if !already_exists { fs::create_dir(dest).map_err(|error| path_error(dest, error))?; }
    // Atomically replace live files without moving the originals away first.
    // A failed rename never leaves an application entry point missing; rerun heals.
    let mut retire = Vec::new();
    let mut pending: Vec<_> = changes.into_iter().collect();
    pending.sort_by_key(|(name, source)| (source.is_none(), name == INSTALL_RECORD));
    for (name, source) in pending {
        let target = dest.join(name);
        let Some(source) = source else { retire.push(target); continue };
        if let Some(info) = metadata(&target)? {
            if !info.is_file() || is_link(&info) {
                return Err(format!("Whisper target is not a regular file: {}", target.display()));
            }
        }
        fs::rename(&source, &target).map_err(|error| format!(
            "Whisper update interrupted; run again to finish: {}", path_error(&target, error)))?;
    }
    for target in retire {
        fs::remove_file(&target).map_err(|error| path_error(&target, error))?;
    }
    drop(stage);
    Ok(())
}

fn metadata(path: &Path) -> Result<Option<Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(path_error(path, error)),
    }
}

fn regular_file(path: &Path) -> Result<bool, String> {
    Ok(metadata(path)?.is_some_and(|info| info.is_file() && !is_link(&info)))
}

fn is_link(info: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    info.file_type().is_symlink()
}

fn path_error(path: &Path, error: io::Error) -> String {
    format!("{}: {error}", path.display())
}

#[cfg(test)]
mod tests;
