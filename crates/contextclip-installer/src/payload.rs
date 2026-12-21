//! Local release payload management, independent of downloading and client setup.

use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, Write},
    path::{Component, Path, PathBuf},
};

mod paths;
#[cfg(test)]
mod tests;

use paths::{
    at, checked, checked_destination, checked_source, directory_chain, ensure_directory, file_exists,
    normal_name, parent, pin_directories, same_path, under,
};

const META: &str = "release.json";
#[cfg(windows)]
const BINARIES: [&str; 2] = ["bin/contextclip.exe", "bin/contextclip-mcp.exe"];
#[cfg(not(windows))]
const BINARIES: [&str; 2] = ["bin/contextclip", "bin/contextclip-mcp"];
const SKILL: &str = "skills/interpret-recordings";
const EXTENSION: &str = "extensions/pi-contextclip";
const OPENCLAW_EXTENSION: &str = "extensions/openclaw-contextclip";
const SKILL_ENTRY: &str = "skills/interpret-recordings/SKILL.md";
const EXTENSION_ENTRY: &str = "extensions/pi-contextclip/index.ts";
const OPENCLAW_EXTENSION_ENTRY: &str = "extensions/openclaw-contextclip/index.ts";
const EXTENSIONS: [(&str, &str, &str); 2] = [
    ("pi", EXTENSION, EXTENSION_ENTRY),
    ("openclaw", OPENCLAW_EXTENSION, OPENCLAW_EXTENSION_ENTRY),
];
// The named trees can contain user files, which are not recursively removed.
const INVENTORY: &str = ".contextclip-payload.json";

type Files = BTreeSet<PathBuf>;

fn extension_id(path: &Path) -> Option<&'static str> {
    EXTENSIONS.iter().find_map(|(id, tree, _)| under(path, Path::new(tree)).then_some(*id))
}

fn extension_file(path: &Path) -> bool {
    extension_id(path).is_some()
}

fn tree_file(path: &Path) -> bool {
    [SKILL, EXTENSION, OPENCLAW_EXTENSION].into_iter().any(|tree| {
        let tree = Path::new(tree);
        under(path, tree) && !same_path(path, tree)
    })
}

fn read_file(path: &Path) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = at(path, options.open(path))?;
    paths::check_open_file(path, &at(path, file.metadata())?)?;
    Ok(file)
}

fn read_json(path: &Path) -> Result<serde_json::Value, String> {
    serde_json::from_reader(BufReader::new(read_file(path)?))
        .map_err(|error| format!("Invalid '{}': {error}", path.display()))
}

fn scan_tree(root: &Path, relative: &Path, files: &mut Files) -> Result<(), String> {
    let directory = root.join(relative);
    let _guard = pin_directories(&directory)?;
    for entry in at(&directory, fs::read_dir(&directory))? {
        let entry = at(&directory, entry)?;
        let name = entry.file_name();
        let path = entry.path();
        if !normal_name(&name) {
            return Err(format!("Unsafe staged name '{}'", path.display()));
        }
        let relative = relative.join(&name);
        let is_dir = at(&path, entry.file_type())?.is_dir();
        if checked(&path, is_dir)?.is_none() {
            return Err(format!("Staged entry disappeared: '{}'", path.display()));
        }
        if is_dir {
            scan_tree(root, &relative, files)?;
        } else if !extension_file(&relative) || !name.to_string_lossy().to_ascii_lowercase().ends_with(".test.ts") {
            files.insert(relative);
        }
    }
    Ok(())
}

fn staged_files(root: &Path) -> Result<Files, String> {
    let required = BINARIES.into_iter().chain([META, SKILL_ENTRY, EXTENSION_ENTRY]);
    for name in required {
        let path = root.join(name);
        if !file_exists(&path)? {
            return Err(format!("Install payload is incomplete: '{}' is missing.", path.display()));
        }
    }
    let meta = root.join(META);
    let _guard = pin_directories(root)?;
    let release = read_json(&meta)?;
    if release["name"].as_str() != Some("contextclip")
        || ["version", "asset"].into_iter().any(|key| {
            release[key].as_str().is_none_or(|value| value.trim().is_empty())
        })
    {
        return Err(format!("Invalid '{}': expected ContextClip release metadata", meta.display()));
    }
    let mut files = BINARIES.into_iter().chain([META]).map(PathBuf::from).collect();
    for tree in [SKILL, EXTENSION] {
        scan_tree(root, Path::new(tree), &mut files)?;
    }
    if file_exists(&root.join(OPENCLAW_EXTENSION_ENTRY))? {
        scan_tree(root, Path::new(OPENCLAW_EXTENSION), &mut files)?;
    }
    Ok(files)
}

/// True when the release marker and requested installed entry points are present.
pub fn is_complete(root: &Path, plugins: &[String]) -> bool {
    let required = BINARIES.into_iter().chain([META, SKILL_ENTRY]).chain(
        EXTENSIONS.iter().filter(|(id, _, _)| plugins.iter().any(|plugin| plugin == id)).map(|(_, _, entry)| *entry),
    );
    required.into_iter().all(|name| file_exists(&root.join(name)).unwrap_or(false))
}

/// Check the destination before any client registration or removal.
pub fn validate_destination(root: &Path) -> Result<(), String> {
    checked_destination(root).map(|_| ())
}

/// Check the staged release's metadata, entry points and managed source trees.
pub fn validate(root: &Path) -> Result<(), String> {
    checked_source(root)?;
    staged_files(root).map(|_| ())
}

fn read_inventory(root: &Path) -> Result<Files, String> {
    let path = root.join(INVENTORY);
    if !file_exists(&path)? {
        return Ok(Files::new());
    }
    let _guard = pin_directories(root)?;
    let contents = read_json(&path)?;
    let invalid = || format!("Invalid payload inventory '{}'", path.display());
    let mut files = Files::new();
    for entry in contents.as_array().ok_or_else(invalid)? {
        let entry = entry.as_str().ok_or_else(invalid)?;
        if !entry.split('/').all(|segment| normal_name(segment.as_ref())) {
            return Err(invalid());
        }
        let relative = PathBuf::from(entry);
        if !tree_file(&relative) || !files.insert(relative) {
            return Err(invalid());
        }
    }
    Ok(files)
}

fn write_inventory(root: &Path, files: &Files) -> Result<(), String> {
    let path = root.join(INVENTORY);
    let entries: Vec<String> = files.iter().map(|path| {
        path.components().filter_map(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        }).collect::<Vec<_>>().join("/")
    }).collect();
    let bytes = serde_json::to_vec(&entries).map_err(|error| error.to_string())?;
    let _guard = pin_directories(root)?;
    let exists = checked(&path, false)?.is_some();
    if exists {
        let mut current = Vec::new();
        at(&path, read_file(&path)?.read_to_end(&mut current))?;
        if current == bytes {
            return Ok(());
        }
    }
    replace_file(&path, exists, |out| out.write_all(&bytes))
}

fn replace_file(path: &Path, exists: bool, write: impl FnOnce(&mut File) -> io::Result<()>) -> Result<(), String> {
    let dir = parent(path)?;
    let mut temp = at(path, tempfile::NamedTempFile::new_in(dir))?;
    at(path, write(temp.as_file_mut()))?;
    at(path, temp.as_file_mut().sync_all())?;
    // Replace the directory entry, not its contents: a hardlink may have other owners.
    let result = if exists { temp.persist(path) } else { temp.persist_noclobber(path) };
    match result {
        Ok(_) => Ok(()),
        #[cfg(windows)]
        Err(error) if exists && error.error.kind() == io::ErrorKind::PermissionDenied => {
            replace_locked_windows_file(path, dir, error.file)
        }
        Err(error) => Err(format!("Could not replace '{}': {}", path.display(), error.error)),
    }
}

#[cfg(windows)]
fn replace_locked_windows_file(path: &Path, dir: &Path, temp: tempfile::NamedTempFile) -> Result<(), String> {
    // Windows rejects overwriting a running executable (os error 5), but allows
    // renaming it aside within the same directory before placing the new file.
    let slot = at(path, tempfile::Builder::new().prefix(".contextclip-old-").suffix(".old").tempfile_in(dir))?;
    let (_, displaced) = slot.keep().map_err(|error| format!("Could not replace '{}': {}", path.display(), error.error))?;
    if let Err(error) = fs::rename(path, &displaced) {
        let _ = fs::remove_file(&displaced);
        return Err(format!("Could not replace '{}': {error}", path.display()));
    }
    match temp.persist_noclobber(path) {
        Ok(_) => {
            let _ = fs::remove_file(&displaced);
            Ok(())
        }
        Err(error) => {
            let _ = fs::rename(&displaced, path);
            Err(format!("Could not replace '{}': {}", path.display(), error.error))
        }
    }
}

#[cfg(windows)]
fn cleanup_displaced_binaries(root: &Path) -> Result<(), String> {
    let bin = root.join("bin");
    if !directory_chain(&bin)? || checked(&bin, true)?.is_none() {
        return Ok(());
    }
    let _guard = pin_directories(&bin)?;
    let entries = at(&bin, fs::read_dir(&bin))?;
    for entry in entries {
        let entry = at(&bin, entry)?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(".contextclip-old-") && name.ends_with(".old") {
            let candidate = entry.path();
            if checked(&candidate, false)?.is_some() {
                let _ = fs::remove_file(&candidate);
            }
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn cleanup_displaced_binaries(_: &Path) -> Result<(), String> { Ok(()) }

fn same_content(source: &mut File, destination: File) -> io::Result<bool> {
    if source.metadata()?.len() != destination.metadata()?.len() {
        return Ok(false);
    }
    let mut left = BufReader::new(source);
    let mut right = BufReader::new(destination);
    loop {
        let a = left.fill_buf()?;
        let b = right.fill_buf()?;
        let count = a.len().min(b.len());
        if count == 0 {
            return Ok(a.len() == b.len());
        }
        if a[..count] != b[..count] {
            return Ok(false);
        }
        left.consume(count);
        right.consume(count);
    }
}

fn copy_file(source: &Path, destination: &Path) -> Result<(), String> {
    let _source_guard = pin_directories(parent(source)?)?;
    let mut input = read_file(source)?;
    let directory = parent(destination)?;
    ensure_directory(directory)?;
    let _destination_guard = pin_directories(directory)?;
    let exists = checked(destination, false)?.is_some();
    if exists && at(destination, same_content(&mut input, read_file(destination)?))? {
        return Ok(());
    }
    at(source, input.rewind())?;
    replace_file(destination, exists, |out| io::copy(&mut input, out).map(|_| ()))
}

fn remove_file(path: &Path) -> Result<(), String> {
    if !file_exists(path)? {
        return Ok(());
    }
    let _guard = pin_directories(parent(path)?)?;
    if checked(path, false)?.is_some() {
        at(path, fs::remove_file(path))?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn set_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let _guard = pin_directories(parent(path)?)?;
    at(path, fs::set_permissions(path, fs::Permissions::from_mode(0o755)))
}

#[cfg(windows)]
fn set_executable(_: &Path) -> Result<(), String> { Ok(()) }

fn prune(root: &Path, files: &Files) -> Result<(), String> {
    let directories: BTreeSet<_> = files.iter().flat_map(|path| {
        path.ancestors().skip(1).take_while(|ancestor| !ancestor.as_os_str().is_empty())
    }).collect();
    // Descendants sort after their ancestors. Never remove the install root itself.
    for relative in directories.into_iter().rev() {
        let directory = root.join(relative);
        if directory_chain(&directory)? {
            let _guard = pin_directories(parent(&directory)?)?;
            if checked(&directory, true)?.is_some() {
                match fs::remove_dir(&directory) {
                    Err(error) if matches!(error.kind(), io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound) => (),
                    result => at(&directory, result)?,
                }
            }
        }
    }
    Ok(())
}

/// Install or update managed files. Unselected extensions are omitted without
/// uninstalling or changing files from a previous installation.
pub fn install(source: &Path, root: &Path, plugins: &[String]) -> Result<(), String> {
    let source_location = checked_source(source)?;
    let destination = checked_destination(root)?;
    if under(&source_location, &destination) || under(&destination, &source_location) {
        return Err("The staged release and install paths overlap".into());
    }
    let selected = |id| plugins.iter().any(|plugin| plugin == id);
    for (id, _, entry) in EXTENSIONS {
        if selected(id) && !file_exists(&source.join(entry))? {
            return Err(format!("Install payload is incomplete: '{}' is missing.", source.join(entry).display()));
        }
    }
    let mut desired = staged_files(source)?;
    desired.retain(|path| extension_id(path).is_none_or(|id| selected(id)));
    let previous = read_inventory(root)?;
    let mut next: Files = desired.iter().filter(|path| tree_file(path)).cloned().collect();
    next.extend(previous.iter().filter(|path| extension_id(path).is_some_and(|id| !selected(id))).cloned());
    let stale: Files = previous.iter().filter(|path| !next.iter().any(|keep| same_path(path, keep))).cloned().collect();
    for file in desired.iter().chain(&stale) {
        file_exists(&root.join(file))?;
    }

    ensure_directory(root)?;
    // Keep an inventory of both versions while changing files so a later run can
    // find obsolete files even after an interrupted update.
    if !stale.is_empty() {
        write_inventory(root, &next.union(&stale).cloned().collect())?;
    } else {
        write_inventory(root, &next)?;
    }
    for file in &desired {
        if file != Path::new(META) {
            copy_file(&source.join(file), &root.join(file))?;
            if BINARIES.iter().any(|binary| Path::new(binary) == file) {
                set_executable(&root.join(file))?;
            }
        }
    }
    for file in &stale {
        remove_file(&root.join(file))?;
    }
    cleanup_displaced_binaries(root)?;
    prune(root, &stale)?;
    copy_file(&source.join(META), &root.join(META))?;
    if !stale.is_empty() {
        write_inventory(root, &next)?;
    }
    Ok(())
}

/// Remove only known payload files and prune their empty directories. For legacy
/// installs without an inventory, only the fixed entry points are known.
pub fn uninstall(root: &Path) -> Result<(), String> {
    checked_destination(root)?;
    let mut files = read_inventory(root)?;
    files.extend(BINARIES.into_iter().chain([SKILL_ENTRY, EXTENSION_ENTRY, OPENCLAW_EXTENSION_ENTRY, META]).map(PathBuf::from));
    for file in &files {
        file_exists(&root.join(file))?;
    }
    for file in &files {
        remove_file(&root.join(file))?;
    }
    cleanup_displaced_binaries(root)?;
    prune(root, &files)?;
    remove_file(&root.join(INVENTORY))
}
