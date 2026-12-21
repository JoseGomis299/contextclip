//! Stable user-scoped command for launching the installer wizard from any terminal.

use std::{fs, path::{Path, PathBuf}};

#[cfg(windows)]
pub const EXE: &str = "contextclip.exe";
#[cfg(not(windows))]
pub const EXE: &str = "contextclip";
pub const COMMAND_DIR: &str = "command";

pub trait PathStore {
    fn read(&mut self) -> Result<Option<String>, String>;
    fn write(&mut self, value: &str) -> Result<(), String>;
}

#[cfg(windows)]
fn same_entry(entry: &str, wanted: &str) -> bool {
    let clean = |s: &str| s.trim().trim_matches('"').trim_end_matches(['\\', '/']).replace('/', "\\").to_ascii_lowercase();
    clean(entry) == clean(wanted)
}

/// Keep every existing PATH entry in order and add the command directory once.
#[cfg(windows)]
pub fn append_path(existing: Option<&str>, directory: &str) -> Option<String> {
    let current = existing.unwrap_or_default();
    if current.split(';').any(|entry| same_entry(entry, directory)) { return None; }
    if current.trim().is_empty() { return Some(directory.to_owned()); }
    if current.ends_with(';') { Some(format!("{current}{directory}")) }
    else { Some(format!("{current};{directory}")) }
}

pub fn command_dir(root: &Path) -> PathBuf { root.join(COMMAND_DIR) }

#[cfg(windows)]
pub fn activate_with(root: &Path, executable: &Path, store: &mut dyn PathStore) -> Result<Vec<String>, String> {
    let dir = command_dir(root);
    fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let target = dir.join(EXE);
    let same_path = fs::canonicalize(executable).ok().is_some_and(|path| fs::canonicalize(&target).is_ok_and(|target| path == target));
    let same_bytes = !same_path && fs::read(executable).ok().is_some_and(|bytes| fs::read(&target).ok().as_deref() == Some(bytes.as_slice()));
    if !same_path && !same_bytes {
        let staging = dir.join(format!("{EXE}.new"));
        fs::copy(executable, &staging).map_err(|error| format!("{}: {error}", staging.display()))?;
        if target.exists() { fs::remove_file(&target).map_err(|error| format!("{}: {error}", target.display()))?; }
        fs::rename(&staging, &target).map_err(|error| format!("{}: {error}", target.display()))?;
    }
    let mut messages = vec![format!("command: contextclip ({})", target.display())];
    let dir_text = dir.to_string_lossy();
    if let Some(updated) = append_path(store.read()?.as_deref(), &dir_text) {
        store.write(&updated)?;
        messages.push("PATH: added command directory to the current user's PATH; open a new terminal".into());
    } else {
        messages.push("PATH: command directory already available".into());
    }
    Ok(messages)
}

#[cfg(windows)]
mod registry {
    use super::PathStore;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        System::Registry::{HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, REG_EXPAND_SZ, REG_SZ},
        UI::WindowsAndMessaging::{HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE},
    };

    fn wide(value: &str) -> Vec<u16> { value.encode_utf16().chain(std::iter::once(0)).collect() }
    fn key() -> Result<HKEY, String> {
        let mut key = null_mut();
        let code = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wide("Environment").as_ptr(), 0, KEY_QUERY_VALUE | KEY_SET_VALUE, &mut key) };
        if code != 0 { return Err(format!("Cannot open current user Environment (Windows error {code})")); }
        Ok(key)
    }

    /// Reads and writes HKCU\Environment\Path without touching any other entry.
    pub struct Environment;
    impl PathStore for Environment {
        fn read(&mut self) -> Result<Option<String>, String> {
            let key = key()?;
            let mut kind = 0;
            let mut bytes = 0u32;
            let name = wide("Path");
            let result = (|| unsafe {
                let code = RegQueryValueExW(key, name.as_ptr(), null(), &mut kind, null_mut(), &mut bytes);
                if code == 2 { return Ok(None); }
                if code != 0 { return Err(format!("Cannot read user PATH (Windows error {code})")); }
                if kind != REG_SZ && kind != REG_EXPAND_SZ { return Err("User PATH has an unsupported registry type".into()); }
                let mut buffer = vec![0u16; (bytes as usize).div_ceil(2)];
                let mut size = bytes;
                let code = RegQueryValueExW(key, name.as_ptr(), null(), &mut kind, buffer.as_mut_ptr().cast(), &mut size);
                if code != 0 { return Err(format!("Cannot read user PATH (Windows error {code})")); }
                buffer.truncate((size as usize) / 2);
                while buffer.last() == Some(&0) { buffer.pop(); }
                Ok(Some(String::from_utf16_lossy(&buffer)))
            })();
            unsafe { RegCloseKey(key); }
            result
        }

        fn write(&mut self, value: &str) -> Result<(), String> {
            let key = key()?;
            let name = wide("Path");
            // Windows rejects environment values above 32767 characters.
            if value.encode_utf16().count() >= 32767 { unsafe { RegCloseKey(key); } return Err("User PATH exceeds the Windows environment size limit; nothing was changed".into()); }
            let data = wide(value);
            let code = unsafe { RegSetValueExW(key, name.as_ptr(), 0, REG_EXPAND_SZ, data.as_ptr().cast(), (data.len() * 2) as u32) };
            unsafe { RegCloseKey(key); }
            if code != 0 { return Err(format!("Cannot update user PATH (Windows error {code}); nothing was changed")); }
            let mut result = 0usize;
            let changed = wide("Environment");
            unsafe { SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, changed.as_ptr() as isize, SMTO_ABORTIFHUNG, 3000, &mut result); }
            Ok(())
        }
    }
}

#[cfg(windows)]
pub use registry::Environment;

#[cfg(not(windows))]
fn activate_linux_at(home: &Path, root: &Path, on_path: bool) -> Result<Vec<String>, String> {
    let directory = home.join(".local").join("bin");
    let executable = root.join("bin").join(EXE);
    if !root.is_absolute() || !executable.is_file() {
        return Err(format!("Installed command is missing: {}", executable.display()));
    }
    match fs::symlink_metadata(&directory) {
        Ok(info) if !info.is_dir() || info.file_type().is_symlink() => {
            return Err(format!("Refusing unsafe command directory '{}'", directory.display()));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&directory).map_err(|error| format!("{}: {error}", directory.display()))?;
        }
        Err(error) => return Err(format!("{}: {error}", directory.display())),
    }
    let target = directory.join(EXE);
    match fs::symlink_metadata(&target) {
        Ok(info) if info.file_type().is_symlink() && fs::read_link(&target).ok().as_deref() == Some(executable.as_path()) => {}
        Ok(_) => return Err(format!("Refusing to overwrite unrelated command '{}'", target.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::os::unix::fs::symlink(&executable, &target).map_err(|error| format!("{}: {error}", target.display()))?;
        }
        Err(error) => return Err(format!("{}: {error}", target.display())),
    }
    let mut messages = vec![format!("command: contextclip ({})", target.display())];
    if on_path {
        messages.push("PATH: command directory already available".into());
    } else {
        messages.push(format!("PATH: add {} to your PATH (not modified automatically)", directory.display()));
    }
    Ok(messages)
}

#[cfg(not(windows))]
pub fn activate(root: &Path, _executable: &Path) -> Result<Vec<String>, String> {
    let home = std::env::var_os("HOME").map(PathBuf::from)
        .filter(|path| path.is_absolute()).ok_or("HOME missing or not absolute")?;
    let directory = home.join(".local").join("bin");
    let on_path = std::env::var_os("PATH").is_some_and(|value| std::env::split_paths(&value).any(|entry| entry == directory));
    activate_linux_at(&home, root, on_path)
}

#[cfg(windows)]
pub fn activate(root: &Path, executable: &Path) -> Result<Vec<String>, String> {
    activate_with(root, executable, &mut Environment)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    struct Memory(Option<String>, Option<String>);
    #[cfg(windows)]
    impl PathStore for Memory {
        fn read(&mut self) -> Result<Option<String>, String> { Ok(self.0.clone()) }
        fn write(&mut self, value: &str) -> Result<(), String> { self.1 = Some(value.to_owned()); self.0 = Some(value.to_owned()); Ok(()) }
    }

    #[cfg(windows)]
    #[test]
    fn path_addition_preserves_existing_entries_and_is_idempotent() {
        let dir = r"C:\Users\Demo\AppData\Local\contextclip\command";
        assert_eq!(append_path(None, dir).as_deref(), Some(dir));
        assert_eq!(append_path(Some("C:\\Tools;"), dir).as_deref(), Some(format!("C:\\Tools;{dir}").as_str()));
        assert_eq!(append_path(Some(&format!("\"{dir}\"")), dir), None);
        assert_eq!(append_path(Some(&format!("{dir}\\")), dir), None);
        assert_eq!(append_path(Some(&format!("C:\\Tools;;{};", dir.to_ascii_uppercase())), dir), None);
    }

    #[cfg(windows)]
    #[test]
    fn activation_copies_once_and_updates_path_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("contextclip");
        let exe = tmp.path().join("download").join("installer.exe");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"native executable").unwrap();
        let mut store = Memory(Some(r"C:\Tools".into()), None);
        let lines = activate_with(&root, &exe, &mut store).unwrap();
        assert!(lines.iter().any(|line| line.starts_with("PATH: added")));
        let dir = command_dir(&root);
        assert_eq!(fs::read(dir.join(EXE)).unwrap(), b"native executable");
        assert_eq!(store.1, Some(format!("C:\\Tools;{}", dir.display())));
        let before = fs::metadata(dir.join(EXE)).unwrap().modified().unwrap();
        store.1 = None;
        let lines = activate_with(&root, &exe, &mut store).unwrap();
        assert!(lines.iter().any(|line| line.contains("already available")));
        assert_eq!(store.1, None);
        assert_eq!(fs::metadata(dir.join(EXE)).unwrap().modified().unwrap(), before);
    }

    #[cfg(windows)]
    #[test]
    fn command_directory_is_separate_from_recorder_bin() {
        let root = Path::new("root");
        assert_eq!(EXE, "contextclip.exe");
        assert_ne!(command_dir(root), root.join("bin"));
    }

    #[cfg(not(windows))]
    #[test]
    fn linux_links_the_installed_app_without_clobbering_an_unrelated_command() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let root = tmp.path().join("contextclip");
        let app = root.join("bin/contextclip");
        fs::create_dir_all(app.parent().unwrap()).unwrap();
        fs::write(&app, b"app").unwrap();
        let linked = home.join(".local/bin/contextclip");
        let first = activate_linux_at(&home, &root, false).unwrap();
        assert!(first.iter().any(|line| line.contains("not modified automatically")));
        assert_eq!(fs::read_link(&linked).unwrap(), app);
        activate_linux_at(&home, &root, true).unwrap();
        fs::remove_file(&linked).unwrap();
        fs::write(&linked, b"someone else's command").unwrap();
        assert!(activate_linux_at(&home, &root, false).unwrap_err().contains("Refusing to overwrite"));
        assert_eq!(fs::read(&linked).unwrap(), b"someone else's command");
    }
}
