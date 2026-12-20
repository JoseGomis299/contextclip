//! Stages verified whisper.cpp releases before updating the Windows runtime.

use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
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

const EXES: [&str; 2] = ["whisper-cli.exe", "whisper-server.exe"];
const INSTALL_RECORD: &str = ".whisper-install.json";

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
    let reuse = stage.path().join("reuse");
    let binaries = if stage_installed_runtime(&dest, &reuse, selection).is_some() {
        reuse
    } else {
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
        let replacing_runtime = changes.contains_key(INSTALL_RECORD);
        for entry in fs::read_dir(&dest).map_err(|error| path_error(&dest, error))? {
            let entry = entry.map_err(|error| path_error(&dest, error))?;
            let Ok(name) = entry.file_name().into_string() else { continue };
            let lower = name.to_ascii_lowercase();
            // Runtime families listed here are managed by the legacy installer too.
            let stale_runtime = replacing_runtime && is_legacy_runtime_dll(&lower);
            let stale_model = lower != selection.model.name && pins::is_managed_model(&lower);
            if (stale_runtime || stale_model)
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
    let mut exe_hashes = BTreeMap::new();
    let mut dll_hashes = BTreeMap::new();
    let mut dll_sizes = BTreeMap::new();
    for (name, file) in files {
        let mut hash = Sha256::new();
        let mut stream = File::open(file).map_err(|error| path_error(file, error))?;
        let size = io::copy(&mut stream, &mut hash).map_err(|error| path_error(file, error))?;
        let digest = format!("{:x}", hash.finalize());
        if is_dll_name(name) {
            dll_hashes.insert(name, digest);
            dll_sizes.insert(name, size);
        } else {
            exe_hashes.insert(name, digest);
        }
    }
    let record = json!({
        "version": pins::VERSION,
        "backend": selection.backend,
        "archiveName": selection.binary.name,
        "archiveSha256": selection.binary.sha256,
        "exeHashes": exe_hashes,
        "dllHashes": dll_hashes,
        "dllSizes": dll_sizes,
    });
    fs::write(path, record.to_string()).map_err(|error| path_error(path, error))
}

fn stage_installed_runtime(dest: &Path, reuse: &Path, selection: &Selection<'_>) -> Option<()> {
    let record = dest.join(INSTALL_RECORD);
    if !regular_file(&record).ok()? || fs::metadata(&record).ok()?.len() > 1024 * 1024 {
        return None;
    }
    let record: Value = serde_json::from_slice(&fs::read(record).ok()?).ok()?;
    if record["version"].as_str()? != pins::VERSION
        || record["backend"].as_str()? != selection.backend
        || record["archiveSha256"].as_str()? != selection.binary.sha256
    {
        return None;
    }
    // Do not execute legacy installations based on DLL sizes alone. Smoke-test
    // only the recorded, hash-checked files in a private directory.
    let dll_hashes = record["dllHashes"].as_object()?;
    fs::create_dir(reuse).ok()?;
    for (name, hash) in EXES.into_iter().map(|exe| (exe, &record["exeHashes"][exe]))
        .chain(dll_hashes.iter().map(|(name, hash)| (name.as_str(), hash)))
    {
        if !EXES.contains(&name) && !is_dll_name(name) {
            return None;
        }
        let source = dest.join(name);
        if !regular_file(&source).ok()? {
            return None;
        }
        let staged = reuse.join(name);
        if staged.try_exists().ok()? {
            return None;
        }
        fs::copy(source, &staged).ok()?;
        archive::verify(&staged, hash.as_str()?).ok()?;
    }
    Some(())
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
    if changes.is_empty() {
        return Ok(());
    }
    let backup_dir = stage.path().join("backup");
    fs::create_dir(&backup_dir).map_err(|error| path_error(&backup_dir, error))?;
    let mut pending = Vec::new();
    for (index, (name, source)) in changes.into_iter().enumerate() {
        let target = dest.join(name);
        let backup = match metadata(&target)? {
            Some(info) if info.is_file() && !is_link(&info) => Some(backup_dir.join(index.to_string())),
            Some(_) => return Err(format!("Whisper target is not a regular file: {}", target.display())),
            None => None,
        };
        pending.push((source, target, backup));
    }
    // Publish the record last; replace the selected model before retiring the old one.
    pending.sort_by_key(|(source, target, _)| {
        if target.file_name().is_some_and(|name| name == INSTALL_RECORD) {
            2
        } else {
            u8::from(source.is_none())
        }
    });
    if !already_exists {
        fs::create_dir(dest).map_err(|error| path_error(dest, error))?;
    }
    let mut undo = Vec::new();
    let result = (|| -> Result<(), String> {
        for (source, target, backup) in pending {
            if let Some(backup) = backup {
                fs::rename(&target, &backup).map_err(|error| path_error(&target, error))?;
                undo.push((backup, target.clone()));
            }
            if let Some(source) = source {
                fs::rename(&source, &target).map_err(|error| path_error(&target, error))?;
                undo.push((target, source));
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut rollback_errors = Vec::new();
        for (from, to) in undo.into_iter().rev() {
            if let Err(cause) = fs::rename(&from, &to) {
                rollback_errors.push(format!("{} -> {}: {cause}", from.display(), to.display()));
            }
        }
        if !already_exists {
            if let Err(cause) = fs::remove_dir(dest) {
                rollback_errors.push(path_error(dest, cause));
            }
        }
        return if rollback_errors.is_empty() {
            Err(error)
        } else {
            Err(format!("{error}; rollback incomplete ({}). Recovery files: {}",
                rollback_errors.join("; "), stage.keep().display()))
        };
    }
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
