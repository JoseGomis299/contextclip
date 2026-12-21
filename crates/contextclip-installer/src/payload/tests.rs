use super::{install, is_complete, uninstall, validate};
use std::{fs, path::Path};

#[cfg(windows)]
const RECORDER: &str = "bin/contextclip.exe";
#[cfg(windows)]
const MCP: &str = "bin/contextclip-mcp.exe";
#[cfg(not(windows))]
const RECORDER: &str = "bin/contextclip";
#[cfg(not(windows))]
const MCP: &str = "bin/contextclip-mcp";
const EXTENSION: &str = "extensions/pi-contextclip/index.ts";
const OPENCLAW_EXTENSION: &str = "extensions/openclaw-contextclip/index.ts";
const SKILL: &str = "skills/interpret-recordings/SKILL.md";
const OLD: &str = "skills/interpret-recordings/nested/old.md";
const USER: &str = "skills/interpret-recordings/personal.md";
const META: &str = "release.json";
const RELEASE: &[u8] = br#"{"name":"contextclip","version":"1.0.0","asset":"contextclip-windows-x64.zip"}"#;

fn put(root: &Path, path: &str, data: &[u8]) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

fn stage(root: &Path) {
    for path in [RECORDER, MCP, EXTENSION, OPENCLAW_EXTENSION, SKILL, OLD] {
        put(root, path, path.as_bytes());
    }
    put(root, META, RELEASE);
}

#[test]
fn validate_requires_release_metadata_and_each_entry_point() {
    let temp = tempfile::tempdir().unwrap();
    for missing in [RECORDER, MCP, EXTENSION, SKILL, META] {
        stage(temp.path());
        fs::remove_file(temp.path().join(missing)).unwrap();
        let error = validate(temp.path()).unwrap_err();
        assert!(error.contains(Path::new(missing).file_name().unwrap().to_str().unwrap()), "{error}");
    }
    stage(temp.path());
    assert_eq!(validate(temp.path()), Ok(()));
    put(temp.path(), META, b"not-json");
    assert!(validate(temp.path()).unwrap_err().contains(META));
}

#[test]
fn install_updates_only_managed_files_and_uninstall_is_idempotent() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("staged");
    let root = temp.path().join("installed");
    stage(&source);
    put(&source, "extensions/pi-contextclip/index.test.ts", b"test");
    put(&source, "extensions/openclaw-contextclip/extension.test.ts", b"test");
    put(&root, USER, b"personal");
    put(&root, "bin/other.exe", b"other binary");
    put(&root, "keep.txt", b"keep");

    install(&source, &root, &["pi".into(), "openclaw".into()]).unwrap();
    for path in [RECORDER, MCP, EXTENSION, OPENCLAW_EXTENSION, SKILL, OLD, META] {
        assert_eq!(fs::read(root.join(path)).unwrap(), fs::read(source.join(path)).unwrap());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in [RECORDER, MCP] {
            assert_eq!(fs::metadata(root.join(name)).unwrap().permissions().mode() & 0o777, 0o755);
        }
    }
    assert!(!root.join("extensions/pi-contextclip/index.test.ts").exists());
    assert!(!root.join("extensions/openclaw-contextclip/extension.test.ts").exists());
    let mcp_mtime = fs::metadata(root.join(MCP)).unwrap().modified().unwrap();
    install(&source, &root, &["pi".into(), "openclaw".into()]).unwrap();
    assert_eq!(fs::metadata(root.join(MCP)).unwrap().modified().unwrap(), mcp_mtime);
    put(&source, RECORDER, b"updated");
    fs::remove_file(source.join(OLD)).unwrap();

    install(&source, &root, &["pi".into(), "openclaw".into()]).unwrap();
    assert_eq!(fs::read(root.join(RECORDER)).unwrap(), b"updated");
    assert!(!root.join(OLD).exists());
    assert_eq!(fs::read(root.join(USER)).unwrap(), b"personal");

    uninstall(&root).unwrap();
    uninstall(&root).unwrap();
    for path in [RECORDER, MCP, EXTENSION, OPENCLAW_EXTENSION, SKILL, OLD, META] {
        assert!(!root.join(path).exists(), "{path}");
    }
    for (path, expected) in [(USER, b"personal".as_slice()), ("bin/other.exe", b"other binary"), ("keep.txt", b"keep")] {
        assert_eq!(fs::read(root.join(path)).unwrap(), expected);
    }
}

#[test]
fn unselected_plugins_are_omitted_without_touching_existing_installations() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("staged");
    let root = temp.path().join("installed");
    stage(&source);
    install(&source, &root, &[]).unwrap();
    assert!(root.join(SKILL).is_file());
    assert!(!root.join("extensions").exists());
    install(&source, &root, &["pi".into(), "openclaw".into()]).unwrap();
    assert!(root.join(OPENCLAW_EXTENSION).is_file());
    put(&source, EXTENSION, b"updated");
    install(&source, &root, &["openclaw".into()]).unwrap();
    assert_eq!(fs::read(root.join(EXTENSION)).unwrap(), EXTENSION.as_bytes());
}

#[test]
fn pi_only_payloads_stay_valid_and_reject_openclaw_selection_cleanly() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("staged");
    let root = temp.path().join("installed");
    stage(&source);
    fs::remove_file(source.join(OPENCLAW_EXTENSION)).unwrap();
    validate(&source).unwrap();
    install(&source, &root, &["pi".into()]).unwrap();
    assert!(root.join(EXTENSION).is_file());
    assert!(!root.join(OPENCLAW_EXTENSION).exists());

    let openclaw_root = temp.path().join("openclaw-install");
    let error = install(&source, &openclaw_root, &["openclaw".into()]).unwrap_err();
    assert!(error.contains("openclaw-contextclip"), "{error}");
    assert!(!openclaw_root.exists());
}

#[test]
fn completeness_tracks_each_selected_extension() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("staged");
    let root = temp.path().join("installed");
    stage(&source);
    install(&source, &root, &["pi".into(), "openclaw".into()]).unwrap();
    assert!(is_complete(&root, &["pi".into(), "openclaw".into()]));
    fs::remove_file(root.join(OPENCLAW_EXTENSION)).unwrap();
    assert!(!is_complete(&root, &["openclaw".into()]));
    assert!(is_complete(&root, &["pi".into()]));
}

#[test]
fn rejected_input_leaves_installation_and_source_untouched() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("staged");
    let root = temp.path().join("installed");
    stage(&source);
    put(&root, RECORDER, b"existing");
    fs::create_dir_all(root.join(SKILL)).unwrap();
    let error = install(&source, &root, &["pi".into(), "openclaw".into()]).unwrap_err();
    assert!(error.contains("SKILL.md"), "{error}");
    assert_eq!(fs::read(root.join(RECORDER)).unwrap(), b"existing");
    assert!(!root.join(MCP).exists());
    assert!(root.join(SKILL).is_dir());

    let error = install(&source, &source.join("child"), &["pi".into(), "openclaw".into()]).unwrap_err();
    assert!(error.contains("overlap"), "{error}");
    assert!(!source.join("child").exists());
}

#[test]
fn rejects_protected_destinations_before_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("staged");
    stage(&source);
    let drive_root = temp.path().ancestors().last().unwrap();
    let protected_temp = std::env::temp_dir();
    for root in [drive_root, protected_temp.as_path(), Path::new("relative")] {
        let error = install(&source, root, &["pi".into(), "openclaw".into()]).unwrap_err();
        assert!(error.contains("unsafe install path"), "{error}");
        let error = uninstall(root).unwrap_err();
        assert!(error.contains("unsafe install path"), "{error}");
    }
}

#[test]
fn update_replaces_hardlink_without_modifying_other_names() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("staged");
    let root = temp.path().join("installed");
    stage(&source);
    install(&source, &root, &[]).unwrap();
    let sibling = temp.path().join("other-name");
    fs::hard_link(root.join(RECORDER), &sibling).unwrap();
    put(&source, RECORDER, b"updated");
    install(&source, &root, &[]).unwrap();
    assert_eq!(fs::read(&sibling).unwrap(), RECORDER.as_bytes());
    assert_eq!(fs::read(root.join(RECORDER)).unwrap(), b"updated");
}

#[cfg(unix)]
fn directory_link(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

// mklink /J is a cmd.exe built-in and needs no symlink privilege.
#[cfg(windows)]
fn directory_link(target: &Path, link: &Path) {
    use std::{os::windows::process::CommandExt, process::Command};
    let argument = format!("/d /v:off /c mklink /J \"{}\" \"{}\"", link.display(), target.display());
    let output = Command::new("cmd.exe").raw_arg(argument).output().unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn refuses_linked_ancestors_and_managed_subdirectories() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("staged");
    let root = temp.path().join("installed");
    let outside = temp.path().join("outside");
    let redirected = temp.path().join("redirected");
    stage(&source);
    put(&outside, "keep.txt", b"keep");
    directory_link(&outside, &redirected);
    let error = install(&source, &redirected.join("new"), &["pi".into(), "openclaw".into()]).unwrap_err();
    assert!(error.contains("link or reparse point"), "{error}");
    assert!(!outside.join("new").exists());

    install(&source, &root, &["pi".into(), "openclaw".into()]).unwrap();
    let nested = root.join("skills/interpret-recordings/nested");
    fs::remove_dir_all(&nested).unwrap();
    directory_link(&outside, &nested);
    let error = uninstall(&root).unwrap_err();
    assert!(error.contains("link or reparse point"), "{error}");
    assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");
    assert!(root.join(RECORDER).exists());
    assert!(root.join(SKILL).exists());

    let nested = source.join("skills/interpret-recordings/nested");
    fs::remove_dir_all(&nested).unwrap();
    directory_link(&outside, &nested);
    let error = validate(&source).unwrap_err();
    assert!(error.contains("link or reparse point"), "{error}");
}

#[cfg(windows)]
#[test]
fn update_replaces_running_windows_binary_and_cleans_displaced_copy_later() {
    use std::process::{Command, Stdio};

    let temp = tempfile::tempdir().unwrap();
    let v1 = temp.path().join("v1");
    let v2 = temp.path().join("v2");
    let root = temp.path().join("installed");
    stage(&v1);
    stage(&v2);
    let system_exe = Path::new(r"C:\Windows\System32\sort.exe");
    let running_bytes = fs::read(system_exe).unwrap();
    put(&v1, MCP, &running_bytes);
    put(&v2, MCP, b"contextclip-mcp v2");

    install(&v1, &root, &[]).unwrap();
    let mut child = Command::new(root.join(MCP))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let update_result = install(&v2, &root, &[]);
    let _ = child.kill();
    let _ = child.wait();

    update_result.expect("updating a running Windows binary should succeed by displacing the old file");
    assert_eq!(fs::read(root.join(MCP)).unwrap(), b"contextclip-mcp v2");

    // Once the old process has exited, a subsequent install/uninstall cleans up any displaced `.old` file.
    install(&v2, &root, &[]).unwrap();
    let leftovers: Vec<_> = fs::read_dir(root.join("bin"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".contextclip-old-"))
        .collect();
    assert!(leftovers.is_empty(), "leftover displaced binaries: {leftovers:?}");
}
