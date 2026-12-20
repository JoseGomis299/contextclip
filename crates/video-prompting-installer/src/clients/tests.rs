use super::*;
use std::{cell::RefCell, collections::HashMap, ffi::OsString, fs};

thread_local! {
    static VARS: RefCell<Option<HashMap<&'static str, OsString>>> = const { RefCell::new(None) };
    static CLI_CALLS: RefCell<Vec<(PathBuf, Vec<String>)>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn fixture_var(name: &str) -> Option<Option<OsString>> {
    VARS.with_borrow(|vars| vars.as_ref().map(|vars| vars.get(name).cloned()))
}

pub(super) fn fixture_cli(exe: &Path, args: &[&str]) -> Option<Result<(), String>> {
    VARS.with_borrow(|vars| vars.as_ref().map(|_| {
        CLI_CALLS.with_borrow_mut(|calls| calls.push((exe.to_owned(), args.iter().map(|arg| (*arg).into()).collect())));
        Ok(())
    }))
}

struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    app: PathBuf,
    local: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let app = temp.path().join("appdata");
        let local = temp.path().join("local");
        let root = temp.path().join("payload");
        put(root.join("bin/video-prompting-mcp.exe"), "fixture binary");
        put(root.join("skills/interpret-recordings/SKILL.md"), "skill");
        put(root.join("skills/interpret-recordings/references/format.md"), "reference");
        put(root.join("extensions/pi-video-prompting/index.ts"), "extension");
        VARS.replace(Some(HashMap::new()));
        for (key, path) in [("USERPROFILE", &home), ("APPDATA", &app), ("LOCALAPPDATA", &local)] {
            Self::set(key, path);
        }
        Self { _temp: temp, home, app, local, root }
    }

    fn set(key: &'static str, path: &Path) {
        VARS.with_borrow_mut(|vars| vars.as_mut().unwrap().insert(key, path.into()));
    }

    fn apply(&self, clients: &[&str], plugins: &[&str], capture: Option<bool>, remove: bool) -> Result<Vec<String>, String> {
        let ids = |ids: &[&str]| ids.iter().map(|id| (*id).into()).collect::<Vec<_>>();
        apply(&self.root, &ids(clients), &ids(plugins), capture, remove)
    }

    fn command(&self) -> String {
        self.root.join("bin").join("video-prompting-mcp.exe").display().to_string()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        VARS.replace(None);
        CLI_CALLS.take();
    }
}

fn put(path: impl AsRef<Path>, content: &str) {
    let path = path.as_ref();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn text(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path).unwrap()
}

fn json_at(path: impl AsRef<Path>) -> Value {
    serde_json::from_str(&text(path)).unwrap()
}

#[test]
fn gentle_shell_agent_is_detected_and_plugin_and_mcp_are_independent() {
    let f = Fixture::new();
    let agent = f.local.join("gentle-shell/install/agent");
    let settings = agent.join("settings.json");
    let mcp = agent.join("mcp.json");
    put(&settings, r#"{"theme":"dark","extensions":["user.ts"]}"#);
    assert_eq!(detected(), ["pi"]);
    assert_eq!(plugins(), ["pi"]);
    f.apply(&[], &["pi"], None, false).unwrap();
    assert!(!mcp.exists());
    assert_eq!(json_at(&settings)["extensions"][1], f.root.join("extensions/pi-video-prompting/index.ts").to_string_lossy().replace('\\', "/"));
    assert_eq!(json_at(&settings)["theme"], "dark");
    f.apply(&["pi"], &[], None, false).unwrap();
    assert_eq!(json_at(&mcp)["mcpServers"][SERVER]["command"], f.command());
    f.apply(&[], &["pi"], None, true).unwrap();
    assert_eq!(json_at(&settings)["extensions"], json!(["user.ts"]));
    assert!(mcp.exists());
    assert!(!f.home.join(".pi/agent").exists());
}

#[test]
fn pi_registers_without_rewriting_on_rerun_and_removes_only_its_entry() {
    let f = Fixture::new();
    let agent = f.home.join(".pi/agent");
    let mcp = agent.join("mcp.json");
    let original = r#"{"other":1,"mcpServers":{"mine":{"command":"custom"}}}"#;
    put(&mcp, original);
    let first = f.apply(&["pi"], &[], None, false).unwrap();
    let backup = first.iter().find_map(|s| s.strip_prefix("backup: ")).unwrap();
    assert_eq!(text(backup), original);
    let content = text(&mcp);
    assert!(f.apply(&["pi"], &[], None, false).unwrap().is_empty());
    assert_eq!(text(&mcp), content);
    f.apply(&["pi"], &[], None, true).unwrap();
    assert_eq!(json_at(&mcp), serde_json::from_str::<Value>(original).unwrap());
    assert!(f.apply(&["pi"], &[], None, true).unwrap().is_empty());
    assert_eq!(fs::read_dir(agent).unwrap().count(), 2);
}

#[test]
fn opencode_v1_v2_and_codex_and_antigravity_keep_their_config_shapes() {
    let f = Fixture::new();
    let xdg = f.home.join("custom config");
    Fixture::set("XDG_CONFIG_HOME", &xdg);
    let codex_dir = f.home.join("custom codex");
    Fixture::set("CODEX_HOME", &codex_dir);
    let codex = codex_dir.join("config.toml");
    let agy = f.home.join(".gemini/config/mcp_config.json");
    let open = xdg.join("opencode/opencode.jsonc");
    put(&open, r#"{"mcp":{"servers":{"mine":{"type":"remote","url":"example"}}}}"#);
    put(&codex, "# Keep this\nmodel = 'my-model'\n\n[mcp_servers.mine]\ncommand = 'custom'\n");
    put(&agy, "{}");
    f.apply(&["opencode", "codex", "antigravity"], &[], None, false).unwrap();
    assert_eq!(json_at(&open)["mcp"]["servers"][SERVER], json!({"type":"local", "command":[f.command()]}));
    assert_eq!(json_at(&open)["mcp"]["servers"]["mine"]["type"], "remote");
    let doc = text(&codex).parse::<DocumentMut>().unwrap();
    assert!(text(&codex).starts_with("# Keep this\nmodel = 'my-model'\n"));
    assert_eq!(doc["mcp_servers"][SERVER]["command"].as_str(), Some(f.command().as_str()));
    assert_eq!(doc["mcp_servers"]["mine"]["command"].as_str(), Some("custom"));
    assert_eq!(json_at(&agy)["mcpServers"][SERVER]["command"], f.command());
    put(&open, r#"{"mcp":{}}"#);
    f.apply(&["opencode"], &[], None, false).unwrap();
    assert_eq!(json_at(&open)["mcp"][SERVER], json!({"type":"local", "command":[f.command()], "enabled":true}));
}

#[test]
fn capture_defaults_to_false_and_only_explicit_install_changes_it() {
    let f = Fixture::new();
    let config = f.app.join("video-prompting/config.toml");
    assert!(!preference().unwrap());
    assert!(f.apply(&[], &[], None, false).unwrap().is_empty());
    assert!(!config.exists());
    let original = "# Keep this comment\r\n[library]\r\nretention_days = 7\r\n\r\n[mcp]\r\nunattended_annotated_capture = true # Keep inline comment\r\n";
    put(&config, original);
    assert!(preference().unwrap());
    assert!(f.apply(&[], &[], None, false).unwrap().is_empty());
    assert!(f.apply(&[], &[], Some(false), true).unwrap().is_empty());
    assert_eq!(text(&config), original);
    let first = f.apply(&[], &[], Some(false), false).unwrap();
    assert_eq!(text(first[0].strip_prefix("backup: ").unwrap()), original);
    assert_eq!(text(&config), original.replace(" = true", " = false"));
    assert!(!preference().unwrap());
    assert!(f.apply(&[], &[], Some(false), false).unwrap().is_empty());
    f.apply(&[], &[], Some(true), false).unwrap();
    assert!(preference().unwrap());
    assert_eq!(text(&config), original);
}

#[test]
fn explicit_capture_can_add_a_setting_to_existing_toml() {
    let f = Fixture::new();
    let config = f.app.join("video-prompting/config.toml");
    let original = "[library]\r\nretention_days = 7 # keep\r\n\r\n[mcp]\r\n";
    put(&config, original);
    assert!(!preference().unwrap());
    f.apply(&[], &[], Some(true), false).unwrap();
    assert!(preference().unwrap());
    assert_eq!(text(&config), format!("{original}{CONSENT} = true\r\n"));
}

#[test]
fn inline_mcp_table_updates_consent_without_changing_other_settings() {
    let f = Fixture::new();
    let config = f.app.join("video-prompting/config.toml");
    let original = "# generated by the desktop app\r\nmcp = { unattended_annotated_capture = true } # keep\r\n";
    put(&config, original);
    assert!(preference().unwrap());
    f.apply(&[], &[], Some(false), false).unwrap();
    assert_eq!(text(&config), original.replace("= true", "= false"));
    assert!(!preference().unwrap());
    f.apply(&[], &[], Some(true), false).unwrap();
    assert!(preference().unwrap());
    assert_eq!(text(&config), original);
}

#[test]
fn inline_table_gains_consent_without_losing_existing_keys() {
    let f = Fixture::new();
    let config = f.app.join("video-prompting/config.toml");
    put(&config, "library = 'recordings'\r\nmcp = { other = 7 }\r\n");
    f.apply(&[], &[], Some(true), false).unwrap();
    assert!(preference().unwrap());
    let updated = text(&config);
    assert!(updated.contains("mcp = {") && updated.contains("other = 7") && updated.contains("unattended_annotated_capture = true"), "{updated}");
    assert!(updated.contains("\r\n"));
}

#[test]
fn malformed_consent_is_reported_without_panic_or_changes() {
    let f = Fixture::new();
    let config = f.app.join("video-prompting/config.toml");
    for original in ["[broken", "mcp = 7", "[mcp]\nunattended_annotated_capture = 'true'"] {
        put(&config, original);
        assert!(preference().is_err(), "{original}");
        assert!(f.apply(&[], &[], Some(false), false).is_err());
        assert_eq!(text(&config), original);
        assert_eq!(fs::read_dir(config.parent().unwrap()).unwrap().count(), 1);
    }
}

#[test]
fn malformed_client_shapes_fail_and_preflight_does_not_change_other_clients() {
    let f = Fixture::new();
    let pi = f.home.join(".pi/agent/mcp.json");
    let agy = f.home.join(".gemini/config/mcp_config.json");
    put(&pi, "{}");
    for original in ["", "{", "[]", r#"{"mcpServers":false}"#] {
        put(&agy, original);
        for remove in [false, true] {
            assert!(f.apply(&["pi", "antigravity"], &[], None, remove).is_err(), "{original:?}");
            assert_eq!(text(&pi), "{}");
            assert_eq!(text(&agy), original);
            assert_eq!(fs::read_dir(agy.parent().unwrap()).unwrap().count(), 1);
            assert_eq!(fs::read_dir(pi.parent().unwrap()).unwrap().count(), 1);
            assert!(!f.home.join(".agents").exists());
        }
    }
}

#[test]
fn foreign_mcp_entry_is_unchanged_and_reported_as_manual() {
    let f = Fixture::new();
    let mcp = f.home.join(".pi/agent/mcp.json");
    let original = r#"{"mcpServers":{"video-prompting":{"command":"elsewhere.exe"}}}"#;
    put(&mcp, original);
    for remove in [false, true] {
        let result = f.apply(&["pi"], &[], None, remove).unwrap();
        assert!(result.iter().any(|entry| entry.starts_with("manual: ")));
        assert_eq!(text(&mcp), original);
        assert_eq!(fs::read_dir(mcp.parent().unwrap()).unwrap().count(), 1);
    }
}

#[test]
fn shared_skill_is_fully_copied_backed_up_and_only_removed_if_unchanged() {
    let f = Fixture::new();
    let target = f.home.join(".agents/skills/interpret-recordings");
    put(target.join("SKILL.md"), "original");
    put(target.join("private.md"), "personal");
    let result = f.apply(&["pi"], &[], None, false).unwrap();
    let backup = result.iter().find_map(|s| s.strip_prefix("backup: ")).unwrap();
    assert_eq!(text(Path::new(backup).join("private.md")), "personal");
    assert_eq!(text(target.join("references/format.md")), "reference");
    put(target.join("references/format.md"), "edited");
    f.apply(&["pi"], &[], None, true).unwrap();
    assert_eq!(text(target.join("references/format.md")), "edited");
    put(target.join("references/format.md"), "reference");
    f.apply(&["pi"], &[], None, true).unwrap();
    assert!(!target.exists());
    assert!(target.parent().unwrap().is_dir());
}

#[test]
fn claude_without_cli_gives_user_scope_instructions_and_installs_only_its_skill() {
    let f = Fixture::new();
    let result = f.apply(&["claude"], &[], None, false).unwrap();
    assert_eq!(result[0], format!("manual: Claude Code CLI unavailable; run: claude mcp add --scope user {SERVER} -- \"{}\"", f.command()));
    assert_eq!(text(f.home.join(".claude/skills/interpret-recordings/SKILL.md")), "skill");
    assert!(!f.home.join(".agents").exists());
    assert!(!f.home.join(".claude.json").exists());
}

#[test]
fn native_clis_are_used_only_for_needed_scoped_operations() {
    let f = Fixture::new();
    let bin = f.root.join("client-bin");
    Fixture::set("PATH", &bin);
    let executable = |id| if cfg!(windows) { bin.join(format!("{id}.exe")) } else { bin.join(id) };
    for id in ["claude", "codex", "agy"] {
        put(executable(id), "mocked CLI");
    }
    let claude = f.home.join(".claude.json");
    put(&claude, r#"{"projects":{},"mcpServers":{}}"#);
    let result = f.apply(&["claude", "codex", "antigravity"], &[], None, false).unwrap();
    let cmd = f.command();
    let expected = [
        ("claude", vec!["mcp", "add", "--scope", "user", SERVER, "--", &cmd]),
        ("codex", vec!["mcp", "add", SERVER, "--", &cmd]),
        ("agy", vec!["mcp", "add", SERVER, &cmd]),
    ];
    assert_eq!(CLI_CALLS.take(), expected.map(|(exe, args)| (executable(exe), args.into_iter().map(str::to_owned).collect::<Vec<_>>())));
    let backup = result.iter().find_map(|s| s.strip_prefix("backup: ")).unwrap();
    assert_eq!(text(backup), text(&claude));
    put(&claude, &json!({"mcpServers": {SERVER: {"command": cmd}}}).to_string());
    f.apply(&["claude"], &[], None, false).unwrap();
    assert!(CLI_CALLS.take().is_empty());
    f.apply(&["claude"], &[], None, true).unwrap();
    assert_eq!(CLI_CALLS.take(), [(executable("claude"), ["mcp", "remove", SERVER, "--scope", "user"].map(str::to_owned).to_vec())]);
}

fn link_dir(link: &Path, external: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(external, link).unwrap();
    #[cfg(windows)]
    {
        // Directory junctions do not require Developer Mode or elevated privileges.
        for path in [link, external] {
            assert!(!path.to_string_lossy().contains(['%', '!', '&', '|', '>', '<', '^', '(', ')', '"', '\n', '\r']));
        }
        let output = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link).arg(external).output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

#[test]
fn linked_skill_folder_is_refused_before_any_client_config_is_created() {
    let f = Fixture::new();
    let source = f.root.join("skills").join("interpret-recordings").join("references");
    let external = f.root.join("external");
    put(external.join("unchanged.md"), "not part of the skill");
    let link = source.join("linked-folder");
    link_dir(&link, &external);
    let error = f.apply(&["pi"], &[], None, false).unwrap_err();
    assert_eq!(error, format!("Refusing link at {}", link.display()));
    assert!(!f.home.join(".pi").exists());
    assert_eq!(text(external.join("unchanged.md")), "not part of the skill");
}

#[test]
fn linked_client_config_parent_is_refused_for_install_and_uninstall() {
    let f = Fixture::new();
    let link = f.home.join(".pi").join("agent");
    let external = f.root.join("external");
    put(external.join("mcp.json"), "{}");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    link_dir(&link, &external);
    for remove in [false, true] {
        let error = f.apply(&["pi"], &[], None, remove).unwrap_err();
        assert_eq!(error, format!("Refusing link at {}", link.display()));
        assert_eq!(text(external.join("mcp.json")), "{}");
        assert_eq!(fs::read_dir(&external).unwrap().count(), 1);
        assert!(!f.home.join(".agents").exists());
    }
}
