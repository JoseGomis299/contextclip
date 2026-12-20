use std::{fs, process::Command};

fn installer(home: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_video-prompting-installer"));
    for key in ["APPDATA", "LOCALAPPDATA", "USERPROFILE", "HOME", "PI_CODING_AGENT_DIR", "CODEX_HOME", "XDG_CONFIG_HOME"] {
        cmd.env(key, home);
    }
    cmd.current_dir(home).env("PATH", "");
    cmd
}

#[test]
fn offline_install_update_and_remove_in_a_disposable_profile() {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let root = dir.join("video-prompting");
    let asset = "video-prompting-windows-x64.zip";
    let file = dir.join(asset);
    let mut zip = zip::ZipWriter::new(fs::File::create(&file).unwrap());
    for (name, data) in [
        ("release.json", r#"{"name":"video-prompting","version":"1.0.0","asset":"video-prompting-windows-x64.zip"}"#),
        ("bin/video-prompting.exe", "app"), ("bin/video-prompting-mcp.exe", "server"),
        ("extensions/pi-video-prompting/index.ts", "plugin"),
        ("skills/interpret-recordings/SKILL.md", "skill"),
    ] {
        zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(data.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
    let hash = Sha256::digest(fs::read(file).unwrap());
    fs::write(dir.join(format!("{asset}.sha256")), format!("{hash:x}  {asset}\n")).unwrap();
    for action in ["--install", "--update", "--uninstall"] {
        let output = installer(dir).args([action, "--clients", "pi", "--plugins", "pi", "--release-dir"]).arg(dir).output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(output.stderr.is_empty());
        let installed = action != "--uninstall";
        let config: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("mcp.json")).unwrap()).unwrap();
        assert_eq!(config["mcpServers"]["video-prompting"]["command"].is_string(), installed);
        assert_eq!(root.join("bin/video-prompting.exe").exists(), installed);
        assert_eq!(root.join("extensions/pi-video-prompting/index.ts").exists(), installed);
        assert!(!root.join("config.toml").exists());
    }
}

#[test]
fn no_implicit_install_in_a_pipe() {
    let home = tempfile::tempdir().unwrap();
    let result = installer(home.path()).output().unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(result.stderr, b"Error: Interactive terminal required. See --help for unattended options.\n");
    assert!(result.stdout.is_empty());
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn preview_does_not_modify_profiles() {
    let home = tempfile::tempdir().unwrap();
    let result = installer(home.path()).args(["--install", "--clients", "codex", "--plugins", "pi", "--model", "turbo", "--dry-run"]).output().unwrap();
    assert_eq!(result.status.code(), Some(0));
    assert!(result.stderr.is_empty());
    assert_eq!(String::from_utf8(result.stdout).unwrap(), format!("install: {}\nMCP: codex\nPlugins: pi\nWhisper: turbo (auto)\nUnattended capture: unchanged\n",home.path().join("video-prompting").display()));
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}
