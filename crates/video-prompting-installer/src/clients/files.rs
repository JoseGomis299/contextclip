use std::{
    collections::BTreeMap,
    fs::{self, Metadata},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

fn file_error(action: &str, path: &Path) -> String {
    format!("Cannot {action} {}", path.display())
}

/// Check the leaf and its ancestors without traversing any symlink/reparse point.
pub(super) fn checked(path: &Path) -> Result<Option<Metadata>, String> {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(format!("Expected an absolute path without '..': {}", path.display()));
    }
    let ancestors: Vec<_> = path.ancestors().collect();
    for part in ancestors.into_iter().rev() {
        let meta = match fs::symlink_metadata(part) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(file_error("inspect", part)),
        };
        #[cfg(windows)]
        let reparse = std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0;
        #[cfg(not(windows))]
        let reparse = false;
        if reparse || meta.file_type().is_symlink() {
            return Err(format!("Refusing link at {}", part.display()));
        }
        if part == path {
            return Ok(Some(meta));
        }
        if !meta.is_dir() {
            return Err(file_error("use non-directory", part));
        }
    }
    Ok(None)
}

fn ensure_dir(path: &Path) -> Result<(), String> {
    checked(path)?;
    fs::create_dir_all(path).map_err(|_| file_error("create directory", path))?;
    checked(path)?;
    Ok(())
}

pub(super) struct Config {
    pub path: PathBuf,
    pub old: Option<String>,
}

impl Config {
    pub fn read(path: PathBuf) -> Result<Self, String> {
        let old = match checked(&path)? {
            None => None,
            Some(meta) if meta.is_file() => {
                Some(fs::read_to_string(&path).map_err(|_| file_error("read", &path))?)
            }
            Some(_) => return Err(file_error("read non-file", &path)),
        };
        Ok(Self { path, old })
    }

    pub fn confirm_unchanged(&self) -> Result<(), String> {
        if Self::read(self.path.clone())?.old != self.old {
            return Err(format!("Configuration changed during install: {}", self.path.display()));
        }
        Ok(())
    }

    pub fn backup(&self, results: &mut Vec<String>) -> Result<(), String> {
        let Some(old) = &self.old else { return Ok(()) };
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs();
        let parent = self.path.parent().ok_or_else(|| file_error("locate parent for", &self.path))?;
        checked(parent)?;
        let mut prefix = self.path.file_name().unwrap_or_default().to_owned();
        prefix.push(format!(".video-prompting-backup-{stamp}-"));
        let mut backup = tempfile::Builder::new().prefix(&prefix).tempfile_in(parent)
            .map_err(|_| file_error("back up", &self.path))?;
        backup.write_all(old.as_bytes()).map_err(|_| file_error("back up", &self.path))?;
        let (_, path) = backup.keep().map_err(|_| file_error("keep backup for", &self.path))?;
        results.push(format!("backup: {}", path.display()));
        Ok(())
    }

    pub fn write(self, new: &str, uninstall: bool, results: &mut Vec<String>) -> Result<(), String> {
        self.confirm_unchanged()?;
        let parent = self.path.parent().ok_or_else(|| file_error("locate parent for", &self.path))?;
        ensure_dir(parent)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|_| file_error("stage", &self.path))?;
        temp.write_all(new.as_bytes()).map_err(|_| file_error("write", &self.path))?;
        if !uninstall {
            self.backup(results)?;
        }
        self.confirm_unchanged()?;
        let result = if self.old.is_some() { temp.persist(&self.path) } else { temp.persist_noclobber(&self.path) };
        result.map_err(|_| file_error("replace", &self.path))?;
        results.push(format!("updated: {}", self.path.display()));
        Ok(())
    }
}

#[derive(PartialEq, Eq)]
enum Entry {
    Folder,
    File(Vec<u8>),
}

type Tree = BTreeMap<PathBuf, Entry>;

fn skill_tree(root: &Path) -> Result<Option<Tree>, String> {
    let Some(meta) = checked(root)? else { return Ok(None) };
    if !meta.is_dir() {
        return Err(file_error("use non-directory skill", root));
    }
    fn walk(path: &Path, relative: &Path, entries: &mut Tree) -> Result<(), String> {
        for entry in fs::read_dir(path).map_err(|_| file_error("list", path))? {
            let entry = entry.map_err(|_| file_error("list", path))?;
            let child = entry.path();
            let key = relative.join(entry.file_name());
            let meta = checked(&child)?.ok_or_else(|| file_error("inspect", &child))?;
            if meta.is_dir() {
                walk(&child, &key, entries)?;
                entries.insert(key, Entry::Folder);
            } else if meta.is_file() {
                entries.insert(key, Entry::File(fs::read(&child).map_err(|_| file_error("read", &child))?));
            } else {
                return Err(file_error("include special file in skill", &child));
            }
        }
        Ok(())
    }
    let mut entries = Tree::new();
    walk(root, Path::new(""), &mut entries)?;
    Ok(Some(entries))
}

pub(super) struct Skill {
    target: PathBuf,
    backup_root: PathBuf,
    old: Option<Tree>,
    source: Tree,
}

impl Skill {
    pub fn plan(source: &Path, target: PathBuf, backup_root: PathBuf, uninstall: bool) -> Result<Option<Self>, String> {
        let old = skill_tree(&target)?;
        if uninstall && old.is_none() {
            return Ok(None);
        }
        let Some(source_tree) = skill_tree(source)? else {
            // Without the original copy we cannot prove ownership on uninstall.
            return if uninstall { Ok(None) } else { Err(file_error("find bundled skill", source)) };
        };
        if !matches!(source_tree.get(Path::new("SKILL.md")), Some(Entry::File(_))) {
            return Err(file_error("find bundled SKILL.md at", source));
        }
        let matches_payload = old.as_ref() == Some(&source_tree);
        if (uninstall && !matches_payload) || (!uninstall && matches_payload) {
            return Ok(None);
        }
        if old.is_some() && !uninstall && checked(&backup_root)?.is_some_and(|meta| !meta.is_dir()) {
            return Err(file_error("use non-directory backup path", &backup_root));
        }
        Ok(Some(Self { target, backup_root, old, source: source_tree }))
    }

    fn confirm_unchanged(&self) -> Result<(), String> {
        if skill_tree(&self.target)? != self.old {
            return Err(format!("Skill changed during install: {}", self.target.display()));
        }
        Ok(())
    }

    pub fn apply(self, uninstall: bool, results: &mut Vec<String>) -> Result<(), String> {
        self.confirm_unchanged()?;
        if uninstall {
            fs::remove_dir_all(&self.target).map_err(|_| file_error("remove skill at", &self.target))?;
            results.push(format!("removed: {}", self.target.display()));
            return Ok(());
        }
        let parent = self.target.parent().ok_or_else(|| file_error("locate parent for", &self.target))?;
        ensure_dir(parent)?;
        let stage = tempfile::tempdir_in(parent).map_err(|_| file_error("stage skill at", &self.target))?;
        let copy = stage.path().join("skill");
        ensure_dir(&copy)?;
        for (relative, entry) in &self.source {
            let path = copy.join(relative);
            match entry {
                Entry::Folder => ensure_dir(&path)?,
                Entry::File(bytes) => fs::write(&path, bytes).map_err(|_| file_error("stage skill file at", &path))?,
            }
        }
        self.confirm_unchanged()?;
        let backup = if self.old.is_some() {
            ensure_dir(&self.backup_root)?;
            let dir = tempfile::Builder::new().prefix("skill-").tempdir_in(&self.backup_root)
                .map_err(|_| file_error("create skill backup at", &self.backup_root))?;
            let backup = dir.path().join(self.target.file_name().unwrap_or_default());
            fs::rename(&self.target, &backup).map_err(|_| file_error("back up skill at", &self.target))?;
            let _ = dir.keep();
            Some(backup)
        } else {
            None
        };
        if fs::rename(&copy, &self.target).is_err() {
            if let Some(backup) = backup {
                return Err(format!("Cannot install skill at {}; previous copy is at {}", self.target.display(), backup.display()));
            }
            return Err(file_error("install skill at", &self.target));
        }
        if let Some(backup) = backup {
            results.push(format!("backup: {}", backup.display()));
        }
        results.push(format!("updated: {}", self.target.display()));
        Ok(())
    }
}
