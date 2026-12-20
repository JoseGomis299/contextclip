//! Stable user-scoped command for launching the installer wizard from any terminal.

use std::{fs, io, path::{Path, PathBuf}};

pub const EXE: &str = "video-prompting.exe";
pub const COMMAND_DIR: &str = "command";

pub trait PathStore {
    fn read(&mut self) -> Result<Option<String>, String>;
    fn write(&mut self, value: &str) -> Result<(), String>;
}

fn same_entry(entry: &str, wanted: &str) -> bool {
    let clean = |s: &str| s.trim().trim_matches('"').trim_end_matches(['\\', '/']).replace('/', "\\").to_ascii_lowercase();
    clean(entry) == clean(wanted)
}

/// Keep every existing PATH entry in order and add the command directory once.
pub fn append_path(existing: Option<&str>, directory: &str) -> Option<String> {
    let current = existing.unwrap_or_default();
    if current.split(';').any(|entry| same_entry(entry, directory)) { return None; }
    if current.trim().is_empty() { return Some(directory.to_owned()); }
    if current.ends_with(';') { Some(format!("{current}{directory}")) }
    else { Some(format!("{current};{directory}")) }
}

pub fn command_dir(root: &Path) -> PathBuf { root.join(COMMAND_DIR) }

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
    let mut messages = vec![format!("command: video-prompting ({})", target.display())];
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
pub struct Environment;
#[cfg(not(windows))]
impl PathStore for Environment {
    fn read(&mut self) -> Result<Option<String>, String> { Err("The Windows command installer is only available on Windows".into()) }
    fn write(&mut self, _: &str) -> Result<(), String> { Err("The Windows command installer is only available on Windows".into()) }
}

pub fn activate(root: &Path, executable: &Path) -> Result<Vec<String>, String> {
    activate_with(root, executable, &mut Environment)
}

pub fn same_file(a: &Path, b: &Path) -> bool {
    fs::canonicalize(a).ok().is_some_and(|a| fs::canonicalize(b).ok().is_some_and(|b| a == b))
}

#[allow(dead_code)]
fn _io_error(error: io::Error) -> String { error.to_string() }

#[cfg(test)]
mod tests {
    use super::*;

    struct Memory(Option<String>, Option<String>);
    impl PathStore for Memory {
        fn read(&mut self) -> Result<Option<String>, String> { Ok(self.0.clone()) }
        fn write(&mut self, value: &str) -> Result<(), String> { self.1 = Some(value.to_owned()); self.0 = Some(value.to_owned()); Ok(()) }
    }

    #[test]
    fn path_addition_preserves_existing_entries_and_is_idempotent() {
        let dir = r"C:\Users\Demo\AppData\Local\video-prompting\command";
        assert_eq!(append_path(None, dir).as_deref(), Some(dir));
        assert_eq!(append_path(Some("C:\\Tools;"), dir).as_deref(), Some(format!("C:\\Tools;{dir}").as_str()));
        assert_eq!(append_path(Some(&format!("\"{dir}\"")), dir), None);
        assert_eq!(append_path(Some(&format!("{dir}\\")), dir), None);
        assert_eq!(append_path(Some(&format!("C:\\Tools;;{};", dir.to_ascii_uppercase())), dir), None);
    }

    #[test]
    fn activation_copies_once_and_updates_path_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("video-prompting");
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

    #[test]
    fn command_name_is_separate_from_recorder_app_and_mcp() {
        let dir = command_dir(Path::new("root"));
        assert!(!same_file(&dir.join(EXE), &dir.join("video-prompting.exe")));
        assert_eq!(EXE, "video-prompting.exe");
        assert_ne!(&dir, &Path::new("root").join("bin"));
    }
}
