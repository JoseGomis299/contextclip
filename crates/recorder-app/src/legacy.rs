//! Read-only compatibility with recordings stored under the former product name.

use std::path::PathBuf;

pub fn existing_library(current: PathBuf) -> PathBuf {
    let legacy = current.parent().map(|parent| parent.join("VideoPrompting"));
    match legacy {
        Some(legacy) if !current.exists() && legacy.exists() => legacy,
        _ => current,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_existing_legacy_library_without_moving_files() {
        let temp = tempfile::tempdir().unwrap();
        let current = temp.path().join("ContextClip");
        let legacy = temp.path().join("VideoPrompting");
        assert_eq!(existing_library(current.clone()), current);
        std::fs::create_dir(&legacy).unwrap();
        assert_eq!(existing_library(current.clone()), legacy);
        std::fs::create_dir(&current).unwrap();
        assert_eq!(existing_library(current.clone()), current);
    }
}
