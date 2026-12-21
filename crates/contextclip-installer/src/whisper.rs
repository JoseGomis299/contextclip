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

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::archive;

mod pins;

#[cfg(windows)]
const EXES: [&str; 2] = ["whisper-cli.exe", "whisper-server.exe"];
#[cfg(not(windows))]
const EXES: [&str; 2] = ["whisper-cli", "whisper-server"];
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
    install_with(dest, &selection, archive::download, extract_archive, smoke_test)
}

#[cfg(windows)]
fn extract_archive(file: &Path, dest: &Path) -> Result<(), String> { archive::extract(file, dest) }

#[cfg(not(windows))]
fn extract_archive(file: &Path, dest: &Path) -> Result<(), String> { archive::extract_tar_gz(file, dest) }

/// Checks an existing installation without executing it or downloading anything.
pub fn is_installed(dest: &Path, model: &str, backend: &str) -> bool {
    let Ok(selection) = pins::select(model, backend) else { return false };
    let record_path = dest.join(INSTALL_RECORD);
    if !regular_file(&record_path).unwrap_or(false)
        || fs::metadata(&record_path).map(|m| m.len() > 1024 * 1024).unwrap_or(true)
    {
        return false;
    }
    let Ok(record) = fs::read(&record_path).and_then(|bytes| serde_json::from_slice::<Value>(&bytes).map_err(io::Error::other)) else { return false };
    if record["version"].as_str() != Some(pins::VERSION) || record["backend"].as_str() != Some(backend) {
        return false;
    }
    for artifact in [&selection.model, &selection.vad] {
        let entry = &record[if artifact.name == selection.model.name { "model" } else { "vad" }];
        // Older installer records omitted model/VAD metadata. In that case the
        // pinned release hashes still prove the same files are already present.
        let hash = if entry.is_null() {
            artifact.sha256
        } else if entry["name"].as_str() == Some(artifact.name) {
            let Some(hash) = entry["sha256"].as_str() else { return false };
            hash
        } else {
            return false;
        };
        let path = dest.join(artifact.name);
        if !regular_file(&path).unwrap_or(false) || archive::verify(&path, hash).is_err() {
            return false;
        }
    }
    let Some(exe_hashes) = record["exeHashes"].as_object() else { return false };
    let Some(dll_hashes) = record["dllHashes"].as_object() else { return false };
    if EXES.iter().any(|exe| !exe_hashes.contains_key(*exe)) || dll_hashes.is_empty() { return false; }
    exe_hashes.iter().map(|(name, hash)| (name.as_str(), hash, EXES.contains(&name.as_str()) || is_runtime_library(name)))
        .chain(dll_hashes.iter().map(|(name, hash)| (name.as_str(), hash, is_runtime_library(name))))
        .all(|(name, hash, allowed)| {
            allowed && hash.as_str().is_some_and(|hash| {
                let path = dest.join(name);
                regular_file(&path).unwrap_or(false) && archive::verify(&path, hash).is_ok()
            })
        })
}

fn install_with(
    dest: &Path,
    selection: &Selection<'_>,
    mut download: impl FnMut(&str, &Path) -> Result<(), String>,
    mut extract: impl FnMut(&Path, &Path) -> Result<(), String>,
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
        let extracted = stage.path().join("extract");
        extract(&zip, &extracted)
            .map_err(|error| format!("{}: {error}", selection.binary.name))?;
        let dir = binary_directory(&extracted)?;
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
        let previous: Value = fs::read(dest.join(INSTALL_RECORD)).ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or(Value::Null);
        let replacing_runtime = changes.contains_key(INSTALL_RECORD);
        for entry in fs::read_dir(&dest).map_err(|error| path_error(&dest, error))? {
            let entry = entry.map_err(|error| path_error(&dest, error))?;
            let Ok(name) = entry.file_name().into_string() else { continue };
            let lower = name.to_ascii_lowercase();
            // Retire a known runtime DLL only when a prior record names it and
            // its content still matches that record; never delete unknown files.
            let previous_hash = previous["dllHashes"][&name].as_str();
            let owned_runtime = replacing_runtime && is_legacy_runtime_dll(&lower)
                && previous_hash.is_some_and(|hash| archive::verify(&entry.path(), hash).is_ok());
            let stale_model = lower != selection.model.name && pins::is_managed_model(&lower);
            if (owned_runtime || stale_model)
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
        if is_runtime_library(&name) && regular_file(&entry.path())? {
            files.insert(name, entry.path());
        }
    }
    Ok(files)
}

#[cfg(windows)]
fn is_runtime_library(name: &str) -> bool { is_dll_name(name) }

#[cfg(not(windows))]
fn is_runtime_library(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("lib") && lower.contains(".so")
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_+.".contains(&byte))
}

#[cfg(windows)]
fn is_dll_name(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".dll")
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        && name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
}

#[cfg(windows)]
fn is_legacy_runtime_dll(lower: &str) -> bool {
    lower.ends_with(".dll") && (matches!(lower, "whisper.dll" | "parakeet.dll" | "sdl2.dll")
        || ["ggml", "cublas", "cudart", "nvblas", "nvrtc"].iter().any(|prefix| lower.starts_with(prefix)))
}

#[cfg(not(windows))]
fn is_legacy_runtime_dll(lower: &str) -> bool { is_runtime_library(lower) }

#[cfg(all(test, not(windows)))]
mod linux_tests {
    use super::*;

    #[test]
    fn selects_pinned_linux_cpu_archive_and_rejects_cuda_downloads() {
        let selection = pins::select("tiny", "cpu").unwrap();
        assert_eq!(selection.binary.name, "whisper-bin-ubuntu-x64.tar.gz");
        assert_eq!(selection.binary.sha256, "46811a3ecf584307480a220b9ef5ff81b7b22dc41577cbc274ce3afc61f753b1");
        assert!(pins::select("tiny", "cuda").err().unwrap().contains("not available on Linux"));
    }

    #[test]
    fn runtime_libraries_include_versioned_shared_objects_but_not_other_archives() {
        for name in ["libwhisper.so", "libggml.so.0.18.1", "libggml-cpu-haswell.so"] {
            assert!(is_runtime_library(name), "{name}");
        }
        for name in ["libwhisper.a", "whisper-cli", "libbad name.so"] {
            assert!(!is_runtime_library(name), "{name}");
        }
    }
}

fn write_record(
    selection: &Selection<'_>,
    files: &BTreeMap<String, PathBuf>,
    path: &Path,
) -> Result<(), String> {
    let mut exe_hashes = BTreeMap::new();
    let mut dll_hashes = BTreeMap::new();
    for (name, file) in files {
        let mut hash = Sha256::new();
        let mut stream = File::open(file).map_err(|error| path_error(file, error))?;
        io::copy(&mut stream, &mut hash).map_err(|error| path_error(file, error))?;
        let digest = format!("{:x}", hash.finalize());
        if is_runtime_library(name) { dll_hashes.insert(name, digest); }
        else { exe_hashes.insert(name, digest); }
    }
    let record = json!({
        "version": pins::VERSION,
        "backend": selection.backend,
        "archiveName": selection.binary.name,
        "archiveSha256": selection.binary.sha256,
        "model": {"name": selection.model.name, "sha256": selection.model.sha256},
        "vad": {"name": selection.vad.name, "sha256": selection.vad.sha256},
        "exeHashes": exe_hashes,
        "dllHashes": dll_hashes,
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
    let backup = stage.path().join("backup");
    fs::create_dir(&backup).map_err(|error| path_error(&backup, error))?;
    let mut retire: Vec<(usize, PathBuf)> = Vec::new();
    let mut pending: Vec<_> = changes.into_iter().collect();
    pending.sort_by_key(|(name, source)| (source.is_none(), name == INSTALL_RECORD));
    // Copy prior content without moving it out. Live paths remain present; an
    // ordinary failed rename can restore the prior installation from these.
    for (index, (name, _source)) in pending.iter().enumerate() {
        let target = dest.join(name);
        if let Some(info) = metadata(&target)? {
            if !info.is_file() || is_link(&info) {
                return Err(format!("Whisper target is not a regular file: {}", target.display()));
            }
            fs::copy(&target, backup.join(index.to_string())).map_err(|error| path_error(&target, error))?;
        }
    }
    let mut applied: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let mut failure = None;
    for (index, (name, source)) in pending.into_iter().enumerate() {
        let target = dest.join(name);
        let Some(source) = source else { retire.push((index, target)); continue };
        let saved = backup.join(index.to_string());
        let old = saved.exists().then_some(saved);
        if let Err(error) = fs::rename(&source, &target) {
            failure = Some(path_error(&target, error));
            break;
        }
        applied.push((target, old));
    }
    if failure.is_none() {
        for (index, target) in retire {
            let saved = backup.join(index.to_string());
            let old = saved.exists().then_some(saved);
            if let Err(error) = fs::remove_file(&target) { failure = Some(path_error(&target, error)); break; }
            applied.push((target, old));
        }
    }
    if let Some(error) = failure {
        let mut restore_errors = Vec::new();
        for (_index, (target, old)) in applied.into_iter().rev().enumerate() {
            let result = match old {
                Some(saved) => {
                    let tmp = tempfile::Builder::new().prefix(".vp-restore-").tempfile_in(dest);
                    tmp.and_then(|tmp| {
                        let path = tmp.into_temp_path();
                        fs::copy(saved, &path).and_then(|_| fs::rename(&path, &target))
                    })
                }
                None => fs::remove_file(&target),
            };
            if let Err(cause) = result { restore_errors.push(path_error(&target, cause)); }
        }
        if restore_errors.is_empty() { return Err(error); }
        let kept = stage.keep();
        return Err(format!("{error}; rollback incomplete: {}; recovery files: {}", restore_errors.join("; "), kept.display()));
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

#[cfg(all(test, windows))]
mod tests;
