use std::{fs, process::Command};

fn installer(home: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_contextclip-installer"));
    for key in ["APPDATA", "LOCALAPPDATA", "USERPROFILE", "HOME", "PI_CODING_AGENT_DIR", "CODEX_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME"] {
        cmd.env(key, home);
    }
    cmd.env("OPENCLAW_CONFIG_PATH", home.join("openclaw.json"));
    cmd.env("OPENCLAW_STATE_DIR", home.join("openclaw-state"));
    cmd.current_dir(home).env("PATH", "");
    cmd
}

#[test]
fn offline_install_update_and_remove_in_a_disposable_profile() {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let root = dir.join("contextclip");
    let asset = if cfg!(windows) { "contextclip-windows-x64.zip" } else { "contextclip-linux-x64.zip" };
    let binaries: [(&str, &str); 2] = if cfg!(windows) {
        [("bin/contextclip.exe", "app"), ("bin/contextclip-mcp.exe", "server")]
    } else {
        [("bin/contextclip", "app"), ("bin/contextclip-mcp", "server")]
    };
    let file = dir.join(asset);
    let mut zip = zip::ZipWriter::new(fs::File::create(&file).unwrap());
    for (name, data) in [
        ("release.json", format!(r#"{{"name":"contextclip","version":"1.0.0","asset":"{asset}"}}"#)),
        (binaries[0].0, binaries[0].1.to_owned()), (binaries[1].0, binaries[1].1.to_owned()),
        ("extensions/pi-contextclip/index.ts", "plugin".into()),
        ("extensions/openclaw-contextclip/index.ts", "plugin".into()),
        ("extensions/openclaw-contextclip/extension.test.ts", "test".into()),
        ("skills/interpret-recordings/SKILL.md", "skill".into()),
    ] {
        zip.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(data.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
    let hash = Sha256::digest(fs::read(file).unwrap());
    fs::write(dir.join(format!("{asset}.sha256")), format!("{hash:x}  {asset}\n")).unwrap();
    for action in ["--install", "--update", "--uninstall"] {
        let output = installer(dir).args([action, "--clients", "pi,openclaw", "--plugins", "pi,openclaw", "--release-dir"]).arg(dir).output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(output.stderr.is_empty());
        let installed = action != "--uninstall";
        let config: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("mcp.json")).unwrap()).unwrap();
        assert_eq!(config["mcpServers"]["contextclip"]["command"].is_string(), installed);
        assert_eq!(root.join(binaries[0].0).exists(), installed);
        assert_eq!(root.join("extensions/pi-contextclip/index.ts").exists(), installed);
        assert_eq!(root.join("extensions/openclaw-contextclip/index.ts").exists(), installed);
        assert!(!root.join("extensions/openclaw-contextclip/extension.test.ts").exists());
        let openclaw: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("openclaw.json")).unwrap()).unwrap();
        assert_eq!(openclaw["mcp"]["servers"]["contextclip"]["command"].is_string(), installed);
        assert_eq!(openclaw["plugins"]["entries"]["contextclip"]["enabled"].as_bool(), installed.then_some(true));
        assert_eq!(openclaw["plugins"]["load"]["paths"].as_array().is_some_and(|paths| paths.iter().any(|path| path.as_str().is_some_and(|path| path.contains("openclaw-contextclip")))), installed);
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
    assert_eq!(String::from_utf8(result.stdout).unwrap(), format!("install: {}\nMCP: codex\nPlugins: pi\nWhisper: turbo (auto)\nConnected local MCP clients can take screenshots, record the screen or microphone, and read any recording without confirmation.\n", home.path().join("contextclip").display()));
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn openclaw_preview_accepts_client_and_plugin_without_modifying_profiles() {
    let home = tempfile::tempdir().unwrap();
    let result = installer(home.path()).args(["--install", "--clients", "openclaw", "--plugins", "openclaw", "--dry-run"]).output().unwrap();
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    assert!(result.stderr.is_empty());
    assert_eq!(String::from_utf8(result.stdout).unwrap(), format!("install: {}\nMCP: openclaw\nPlugins: openclaw\nWhisper: skip (auto)\nConnected local MCP clients can take screenshots, record the screen or microphone, and read any recording without confirmation.\n", home.path().join("contextclip").display()));
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn update_preview_leaves_old_permission_and_other_preferences_untouched() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("contextclip");
    fs::create_dir(&root).unwrap();
    let config = root.join("config.toml");
    let result_file_count = || fs::read_dir(&root).unwrap().count();
    for original in [
        "# User preferences\r\n[library]\r\nretention_days = 7\r\n[mcp]\r\nunattended_annotated_capture = false\r\n",
        "[mcp]\nunattended_annotated_capture = 'invalid'\n",
    ] {
        fs::write(&config, original).unwrap();
        let result = installer(home.path()).args(["--update", "--clients", "none", "--dry-run"]).output().unwrap();
        assert_eq!(result.status.code(), Some(0));
        assert!(result.stderr.is_empty());
        assert_eq!(String::from_utf8(result.stdout).unwrap(), format!("update: {}\nMCP: \nPlugins: \nWhisper: skip (auto)\nConnected local MCP clients can take screenshots, record the screen or microphone, and read any recording without confirmation.\n", root.display()));
        assert_eq!(fs::read(&config).unwrap(), original.as_bytes());
        assert_eq!(result_file_count(), 1);
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 1);
    }
}

#[cfg(not(windows))]
#[test]
fn linux_default_root_uses_xdg_data_home_or_the_local_share_fallback() {
    for (configured, expected) in [
        (Some("xdg"), "xdg/contextclip"),
        (Some("relative"), ".local/share/contextclip"),
        (None, ".local/share/contextclip"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_contextclip-installer"));
        cmd.env_remove("LOCALAPPDATA").env("HOME", home.path()).env("PATH", "")
            .args(["--install", "--clients", "none", "--model", "skip", "--dry-run"]);
        if let Some(value) = configured {
            cmd.env("XDG_DATA_HOME", if value == "xdg" { home.path().join("xdg") } else { value.into() });
        } else { cmd.env_remove("XDG_DATA_HOME"); }
        let output = cmd.output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.starts_with(&format!("install: {}\n", home.path().join(expected).display())), "{stdout}");
    }
}

#[cfg(not(windows))]
#[test]
fn linux_rejects_cuda_whisper_before_touching_profiles_or_downloading() {
    let home = tempfile::tempdir().unwrap();
    let result = installer(home.path()).args(["--install", "--clients", "openclaw", "--model", "tiny", "--backend", "cuda"]).output().unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(String::from_utf8(result.stderr).unwrap(), "Error: CUDA Whisper downloads are not available on Linux; use auto or cpu\n");
    assert!(result.stdout.is_empty());
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn help_describes_mcp_access_without_a_permission_setting() {
    let home = tempfile::tempdir().unwrap();
    let result = installer(home.path()).arg("--help").output().unwrap();
    assert_eq!(result.status.code(), Some(0));
    assert!(result.stderr.is_empty());
    let help = String::from_utf8(result.stdout).unwrap();
    assert!(help.lines().any(|line| line == "Connected local MCP clients can take screenshots, record the screen or microphone, and read any recording without confirmation."), "{help}");
    assert!(help.contains("--clients auto|all|none|pi,opencode,codex,antigravity,claude,openclaw"), "{help}");
    assert!(help.contains("--plugins none|pi,openclaw"), "{help}");
    assert!(!help.contains("Unattended capture consent"), "{help}");
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}
