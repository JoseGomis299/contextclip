use std::{
    env,
    ffi::OsStr,
    fs::{self, Metadata},
    io,
    path::{Component, Path, PathBuf},
};

pub(super) fn at<T>(path: &Path, result: io::Result<T>) -> Result<T, String> {
    result.map_err(|error| format!("'{}': {error}", path.display()))
}

fn reparse(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

pub(super) fn check_open_file(path: &Path, metadata: &Metadata) -> Result<(), String> {
    check_type(path, metadata, false)
}

pub(super) fn checked(path: &Path, directory: bool) -> Result<Option<Metadata>, String> {
    let metadata = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => at(path, other)?,
    };
    check_type(path, &metadata, directory)?;
    Ok(Some(metadata))
}

fn check_type(path: &Path, metadata: &Metadata, directory: bool) -> Result<(), String> {
    if reparse(metadata) {
        return Err(format!("Refusing link or reparse point '{}'", path.display()));
    }
    if !(if directory { metadata.is_dir() } else { metadata.is_file() }) {
        let kind = if directory { "directory" } else { "regular file" };
        return Err(format!("Expected a {kind} at '{}'", path.display()));
    }
    Ok(())
}

pub(super) fn parent(path: &Path) -> Result<&Path, String> {
    path.parent().ok_or_else(|| format!("No parent for '{}'", path.display()))
}

pub(super) fn directory_chain(path: &Path) -> Result<bool, String> {
    if let Some(ancestor) = path.parent() {
        if !directory_chain(ancestor)? {
            return Ok(false);
        }
    }
    Ok(checked(path, true)?.is_some())
}

pub(super) fn file_exists(path: &Path) -> Result<bool, String> {
    Ok(directory_chain(parent(path)?)? && checked(path, false)?.is_some())
}

// Pin each ancestor while mutating a leaf on Windows. Opening the link itself and
// disallowing delete sharing prevents redirecting a checked ancestor by rename.
pub(super) fn pin_directories(path: &Path) -> Result<impl Drop + use<>, String> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let mut handles = Vec::new();
        let ancestors: Vec<_> = path.ancestors().collect();
        for directory in ancestors.into_iter().rev() {
            let handle = at(
                directory,
                fs::OpenOptions::new()
                    .access_mode(1) // FILE_LIST_DIRECTORY
                    .share_mode(3) // FILE_SHARE_READ | FILE_SHARE_WRITE
                    .custom_flags(0x0220_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
                    .open(directory),
            )?;
            check_type(directory, &at(directory, handle.metadata())?, true)?;
            handles.push(handle);
        }
        Ok(handles)
    }
    #[cfg(not(windows))]
    {
        if !directory_chain(path)? {
            return Err(format!("Missing directory '{}'", path.display()));
        }
        Ok(Vec::<fs::File>::new())
    }
}

pub(super) fn ensure_directory(path: &Path) -> Result<(), String> {
    if directory_chain(path)? {
        return Ok(());
    }
    let ancestor = parent(path)?;
    ensure_directory(ancestor)?;
    let _guard = pin_directories(ancestor)?;
    match fs::create_dir(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if checked(path, true)?.is_none() {
                return Err(format!("Directory disappeared: '{}'", path.display()));
            }
        }
        result => at(path, result)?,
    }
    Ok(())
}

pub(super) fn normal_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else { return false };
    let base = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
        && !name.chars().any(|ch| ch <= '\u{1f}')
        && !matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        && !base.strip_prefix("COM").or_else(|| base.strip_prefix("LPT"))
            .is_some_and(|suffix| matches!(suffix, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"))
}

#[cfg(windows)]
fn local(path: &Path) -> bool {
    use std::path::Prefix;
    // Canonical Windows paths may use the verbatim prefix internally, not as user input.
    matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)))
}

#[cfg(not(windows))]
fn local(_: &Path) -> bool {
    true
}

fn absolute_local(path: &Path) -> bool {
    path.is_absolute()
        && local(path)
        && path.components().all(|part| match part {
            Component::Normal(name) => normal_name(name),
            Component::ParentDir | Component::CurDir => false,
            _ => true,
        })
}

pub(super) fn checked_source(root: &Path) -> Result<PathBuf, String> {
    if !absolute_local(root) || !directory_chain(root)? {
        return Err(format!("Invalid staged release directory '{}'", root.display()));
    }
    at(root, fs::canonicalize(root))
}

pub(super) fn same_component(a: Component<'_>, b: Component<'_>) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CompareStringOrdinal(
                left: *const u16, left_len: i32, right: *const u16, right_len: i32, ignore_case: i32,
            ) -> i32;
        }
        let left: Vec<_> = a.as_os_str().encode_wide().collect();
        let right: Vec<_> = b.as_os_str().encode_wide().collect();
        // SAFETY: Both strings are live and their lengths are passed explicitly.
        unsafe {
            CompareStringOrdinal(left.as_ptr(), left.len() as i32, right.as_ptr(), right.len() as i32, 1) == 2
        }
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

pub(super) fn under(path: &Path, base: &Path) -> bool {
    let mut parts = path.components();
    base.components().all(|b| parts.next().is_some_and(|a| same_component(a, b)))
}

pub(super) fn same_path(a: &Path, b: &Path) -> bool {
    under(a, b) && under(b, a)
}

fn canonical_location(path: &Path) -> Result<PathBuf, String> {
    if directory_chain(path)? {
        return at(path, fs::canonicalize(path));
    }
    let name = path.file_name().ok_or_else(|| format!("No name for '{}'", path.display()))?;
    Ok(canonical_location(parent(path)?)?.join(name))
}

pub(super) fn checked_destination(root: &Path) -> Result<PathBuf, String> {
    let unsafe_path = |reason| format!("Refusing unsafe install path '{}': {reason}", root.display());
    if !absolute_local(root) || root.parent().is_none() {
        return Err(unsafe_path("use an absolute local path below the drive root"));
    }
    if root.to_string_lossy().contains(['%', '!', '^', '&', '`']) {
        return Err(unsafe_path("contains shell metacharacters"));
    }
    let canonical = canonical_location(root)?;
    if !local(&canonical) {
        #[cfg(windows)]
        {
            use std::path::Prefix;
            if !matches!(canonical.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::VerbatimDisk(_))) {
                return Err(unsafe_path("network and device paths are not supported"));
            }
        }
    }

    let system = ["SystemRoot", "windir", "ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"];
    let profile = ["ProgramData", "USERPROFILE", "HOME", "LOCALAPPDATA", "APPDATA", "PUBLIC"];
    let protected = system.into_iter().map(|name| (name, true))
        .chain(profile.into_iter().map(|name| (name, false)))
        .filter_map(|(name, descendants)| env::var_os(name).map(|p| (PathBuf::from(p), descendants)))
        .chain(std::iter::once((env::temp_dir(), false)));
    for (path, descendants) in protected.filter(|(path, _)| path.is_absolute()) {
        let forbidden = |candidate: &Path, protected: &Path| {
            under(protected, candidate) || (descendants && under(candidate, protected))
        };
        if forbidden(root, &path)
            || fs::canonicalize(&path).is_ok_and(|path| forbidden(&canonical, &path))
        {
            return Err(unsafe_path("use a dedicated folder outside protected system and profile locations"));
        }
    }
    Ok(canonical)
}
