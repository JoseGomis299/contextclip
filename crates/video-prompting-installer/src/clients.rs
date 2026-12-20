//! Client selection, scoped registrations, and explicit capture consent.
use std::{
    collections::HashSet,
    ffi::OsString,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value, json};
use toml_edit::{DocumentMut, ImDocument, Item, Table, Value as TomlValue, value};

mod files;
use files::{Config, Skill, checked};

#[cfg(test)]
mod tests;

const SERVER: &str = "video-prompting";
const SKILL: &str = "interpret-recordings";
const EXTENSION: &str = "pi-video-prompting";
const CONSENT: &str = "unattended_annotated_capture";

/// Supported MCP client IDs, in display order.
pub const CLIENTS: &[&str] = &["pi", "opencode", "codex", "antigravity", "claude"];
const PLUGINS: &[&str] = &["pi"];

fn env(name: &str) -> Option<OsString> {
    #[cfg(test)]
    if let Some(value) = tests::fixture_var(name) {
        return value;
    }
    std::env::var_os(name).filter(|value| !value.is_empty())
}

fn home() -> Result<PathBuf, String> {
    env("USERPROFILE").or_else(|| env("HOME")).map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| "No absolute user profile path (USERPROFILE or HOME)".into())
}

fn app_config() -> Result<PathBuf, String> {
    env("APPDATA").map(|path| PathBuf::from(path).join(SERVER).join("config.toml"))
        .ok_or_else(|| "APPDATA is not set".into())
}

fn same_path(left: &str, right: &str) -> bool {
    let (left, right) = (left.replace('\\', "/"), right.replace('\\', "/"));
    if cfg!(windows) { left.eq_ignore_ascii_case(&right) } else { left == right }
}

fn pi_dirs(home: &Path) -> Vec<PathBuf> {
    let local_gentle = env("LOCALAPPDATA").map(|path| PathBuf::from(path).join("gentle-shell").join("install").join("agent"));
    let mut dirs: Vec<PathBuf> = Vec::new();
    for path in [
        env("PI_CODING_AGENT_DIR").map(PathBuf::from),
        Some(home.join(".pi").join("agent")),
        Some(home.join(".gentle-shell").join("agent")),
        local_gentle,
    ].into_iter().flatten().map(|path| path.components().collect::<PathBuf>()) {
        // Retain a linked or inaccessible candidate so apply refuses it rather than silently
        // treating it as absent and creating a registration in a different directory.
        if !matches!(checked(&path), Ok(None)) && !dirs.iter().any(|old| same_path(&old.to_string_lossy(), &path.to_string_lossy())) {
            dirs.push(path);
        }
    }
    dirs
}

fn opencode_dir(home: &Path) -> PathBuf {
    env("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config")).join("opencode")
}

fn opencode_path(home: &Path) -> Result<PathBuf, String> {
    let dir = opencode_dir(home);
    let json = dir.join("opencode.json");
    let jsonc = dir.join("opencode.jsonc");
    if checked(&json)?.is_none() && checked(&jsonc)?.is_some() { Ok(jsonc) } else { Ok(json) }
}

fn codex_dir(home: &Path) -> PathBuf {
    env("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".codex"))
}

fn antigravity_dir(home: &Path) -> PathBuf {
    home.join(".gemini").join("config")
}

fn cli_path(name: &str, native_only: bool) -> Option<PathBuf> {
    if cfg!(windows) {
        let extensions: &[&str] = if native_only { &[".exe"] } else { &[".exe", ".com", ".cmd", ".bat"] };
        let path = env("PATH")?;
        std::env::split_paths(&path).filter(|dir| dir.is_absolute()).find_map(|dir| {
            extensions.iter().map(|ext| dir.join(format!("{name}{ext}"))).find(|path| {
                if native_only { checked(path).is_ok_and(|m| m.is_some_and(|m| m.is_file())) }
                else { path.is_file() }
            })
        })
    } else {
        std::env::split_paths(&env("PATH")?).filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name)).find(|path| checked(path).is_ok_and(|m| m.is_some_and(|m| m.is_file())))
    }
}

/// Client IDs with a CLI on PATH or a known client directory.
pub fn detected() -> Vec<String> {
    let home = home().ok();
    CLIENTS.iter().filter(|&&id| {
        let cli = if id == "antigravity" { "agy" } else { id };
        cli_path(cli, false).is_some() || home.as_ref().is_some_and(|home| match id {
            "pi" => pi_dirs(home).iter().any(|path| path.is_dir()),
            "opencode" => opencode_dir(home).is_dir(),
            "codex" => codex_dir(home).is_dir(),
            "antigravity" => antigravity_dir(home).is_dir() || home.join(".gemini").join("antigravity").is_dir(),
            "claude" => home.join(".claude").is_dir(),
            _ => false,
        })
    }).map(|&id| id.to_owned()).collect()
}

/// IDs that support a separately selectable plugin.
pub fn plugins() -> Vec<String> {
    PLUGINS.iter().map(|&id| id.to_owned()).collect()
}

fn parse_toml(config: &Config) -> Result<DocumentMut, String> {
    config.old.as_deref().unwrap_or_default().parse()
        .map_err(|_| format!("Invalid TOML at {}", config.path.display()))
}

fn capture_doc(config: &Config) -> Result<ImDocument<&str>, String> {
    ImDocument::parse(config.old.as_deref().unwrap_or_default())
        .map_err(|_| format!("Invalid TOML at {}", config.path.display()))
}

fn capture_value(doc: &Table, path: &Path) -> Result<Option<bool>, String> {
    let Some(item) = doc.get("mcp") else { return Ok(None) };
    let invalid = || format!("Expected an [mcp] table at {}", path.display());
    let setting = if let Some(table) = item.as_table().filter(|table| !table.is_dotted()) {
        table.get(CONSENT).map(|setting| setting.as_bool())
    } else if let Some(table) = item.as_value().and_then(TomlValue::as_inline_table) {
        table.get(CONSENT).map(|setting| setting.as_bool())
    } else {
        return Err(invalid());
    };
    match setting {
        None => Ok(None),
        Some(Some(value)) => Ok(Some(value)),
        Some(None) => Err(format!("Invalid capture preference at {}: expected a boolean", path.display())),
    }
}

/// Current app-local capture consent; absence defaults to false. Malformed files are refused.
pub fn preference() -> Result<bool, String> {
    let config = Config::read(app_config()?)?;
    let doc = capture_doc(&config)?;
    Ok(capture_value(doc.as_table(), &config.path)?.unwrap_or(false))
}

fn preserve_newlines(old_text: &str, new: String) -> String {
    if old_text.contains("\r\n") && old_text.matches('\n').count() == old_text.matches("\r\n").count() {
        new.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        new
    }
}

fn plan_capture(choice: bool, plan: &mut Changes) -> Result<(), String> {
    let config = Config::read(app_config()?)?;
    let doc = capture_doc(&config)?;
    let old_text = config.old.as_deref().unwrap_or_default();
    if capture_value(doc.as_table(), &config.path)? == Some(choice) {
        return Ok(());
    }
    // Existing boolean literals are replaced in place, preserving comments,
    // whitespace, CRLF and whether the file uses a table or an inline table.
    let literal_span = match doc.as_table().get("mcp") {
        Some(Item::Table(table)) if !table.is_dotted() => table.get(CONSENT).and_then(Item::span),
        Some(Item::Value(TomlValue::InlineTable(table))) => table.get(CONSENT).and_then(TomlValue::span),
        None => None,
        Some(_) => return Err(format!("Expected an [mcp] table at {}", config.path.display())),
    };
    let new = if let Some(span) = literal_span {
        let mut new = old_text.to_owned();
        new.replace_range(span, if choice { "true" } else { "false" });
        new
    } else {
        let mut doc = doc.into_mut();
        if let Some(Item::Value(TomlValue::InlineTable(table))) = doc.as_table_mut().get_mut("mcp") {
            table.insert(CONSENT, TomlValue::from(choice));
        } else {
            doc["mcp"][CONSENT] = value(choice);
        }
        preserve_newlines(old_text, doc.to_string())
    };
    plan.operations.push(Operation::Write(config, new));
    Ok(())
}

fn json_object(config: &Config) -> Result<Map<String, Value>, String> {
    match config.old.as_deref() {
        None => Ok(Map::new()),
        Some(text) => serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text))
            .map_err(|_| format!("Invalid JSON object at {}", config.path.display())),
    }
}

fn json_text(config: &Config, object: Map<String, Value>) -> Result<String, String> {
    let bom = if config.old.as_deref().is_some_and(|s| s.starts_with('\u{feff}')) { "\u{feff}" } else { "" };
    let pretty = serde_json::to_string_pretty(&object).map_err(|e| e.to_string())?;
    Ok(format!("{bom}{pretty}\n"))
}

fn json_container<'a>(root: &'a mut Map<String, Value>, name: &str, config: &Config, create: bool) -> Result<Option<&'a mut Map<String, Value>>, String> {
    let item = if create { Some(root.entry(name).or_insert_with(|| Value::Object(Map::new()))) }
        else { root.get_mut(name) };
    item.map(|item| item.as_object_mut().ok_or_else(|| format!("{name} is not an object at {}", config.path.display()))).transpose()
}

fn foreign(config: &Config, plan: &mut Changes) {
    plan.results.push(format!("manual: {} already has a {SERVER} entry for another command; left unchanged", config.path.display()));
}

fn plan_mcp_json(config: Config, command: &str, opencode: bool, plan: &mut Changes, cli: Option<ClientCli>) -> Result<(), String> {
    let mut root = json_object(&config)?;
    let container = if opencode { "mcp" } else { "mcpServers" };
    let Some(parent) = json_container(&mut root, container, &config, !plan.uninstall)? else { return Ok(()) };
    // OpenCode 2 supports both formats. Keep a pre-existing V1 entry in its original location,
    // and don't mistake a V1 server literally named "servers" for the V2 container.
    let v2 = opencode && parent.get("servers").and_then(Value::as_object).is_some_and(|map| {
        !matches!(map.get("type").and_then(Value::as_str), Some("local" | "remote"))
    });
    let legacy = parent.contains_key(SERVER);
    let parent = if v2 && !legacy { parent.get_mut("servers").and_then(Value::as_object_mut).ok_or_else(|| "Invalid OpenCode servers map".to_owned())? }
        else { parent };
    if v2 && legacy && parent["servers"].get(SERVER).is_some() {
        return Err(format!("Ambiguous {SERVER} entries at {}", config.path.display()));
    }
    if let Some(entry) = parent.get(SERVER) {
        let ours = if opencode {
            entry.get("type").and_then(Value::as_str) == Some("local") &&
                entry.get("command").and_then(Value::as_array).is_some_and(|args| {
                    args.len() == 1 && args[0].as_str().is_some_and(|path| same_path(path, command))
                })
        } else {
            entry.get("command").and_then(Value::as_str).is_some_and(|path| same_path(path, command))
        };
        if !ours { foreign(&config, plan); return Ok(()) }
        if !plan.uninstall { return Ok(()) }
        parent.remove(SERVER);
    } else if plan.uninstall {
        return Ok(());
    } else {
        let entry = if v2 { json!({"type":"local", "command":[command]}) }
            else if opencode { json!({"type":"local", "command":[command], "enabled":true}) }
            else { json!({"command":command}) };
        parent.insert(SERVER.into(), entry);
    }
    if let Some(cli) = cli {
        plan.operations.push(Operation::Cli(config, cli));
    } else {
        let new = json_text(&config, root)?;
        plan.operations.push(Operation::Write(config, new));
    }
    Ok(())
}

fn plan_pi_extension(config: Config, index: &str, plan: &mut Changes) -> Result<(), String> {
    let mut root = json_object(&config)?;
    let list = if plan.uninstall { root.get_mut("extensions") }
        else { Some(root.entry("extensions").or_insert_with(|| json!([]))) };
    let Some(list) = list else { return Ok(()) };
    let entries = list.as_array_mut().ok_or_else(|| format!("extensions is not an array at {}", config.path.display()))?;
    let ours = |e: &Value| e.as_str().is_some_and(|s| same_path(s, index));
    if plan.uninstall {
        let before = entries.len();
        entries.retain(|entry| !ours(entry));
        if before == entries.len() { return Ok(()) }
    } else {
        let existing = entries.iter().any(|entry| ours(entry) || entry.as_str().is_some_and(|path| {
            let path = path.replace('\\', "/").to_ascii_lowercase();
            let path = path.trim_end_matches('/').trim_end_matches("/index.ts");
            path.rsplit('/').next() == Some(EXTENSION)
        }));
        if existing { return Ok(()) }
        entries.push(Value::String(index.to_owned()));
    }
    let new = json_text(&config, root)?;
    plan.operations.push(Operation::Write(config, new));
    Ok(())
}

fn plan_codex(config: Config, command: &str, plan: &mut Changes, cli: Option<ClientCli>) -> Result<(), String> {
    let mut doc = parse_toml(&config)?;
    if doc.get("mcp_servers").is_none() {
        if plan.uninstall { return Ok(()) }
        doc["mcp_servers"] = Item::Table(Table::new());
    }
    let servers = doc.get_mut("mcp_servers").and_then(Item::as_table_like_mut)
        .ok_or_else(|| format!("mcp_servers is not a table at {}", config.path.display()))?;
    if let Some(existing) = servers.get(SERVER) {
        let ours = existing.as_table_like().and_then(|table| table.get("command"))
            .and_then(Item::as_str).is_some_and(|path| same_path(path, command));
        if !ours { foreign(&config, plan); return Ok(()) }
        if !plan.uninstall { return Ok(()) }
        servers.remove(SERVER);
    } else if plan.uninstall {
        return Ok(());
    } else {
        let mut server = Table::new();
        server.insert("command", value(command));
        servers.insert(SERVER, Item::Table(server));
    }
    if let Some(cli) = cli {
        plan.operations.push(Operation::Cli(config, cli));
    } else {
        plan.operations.push(Operation::Write(config, doc.to_string()));
    }
    Ok(())
}

// Claude's CLI is the only supported way to change its user-level settings. Inspect the
// user-level map, not project-scope `mcp get` output, before issuing a scoped command.
fn plan_claude(config: Config, command: &str, plan: &mut Changes, cli: Option<ClientCli>) -> Result<(), String> {
    let mut root = json_object(&config)?;
    let entry = json_container(&mut root, "mcpServers", &config, false)?.and_then(|parent| parent.get(SERVER));
    if let Some(entry) = entry {
        if !entry.get("command").and_then(Value::as_str).is_some_and(|path| same_path(path, command)) {
            foreign(&config, plan);
            return Ok(());
        }
        if !plan.uninstall { return Ok(()) }
    } else if plan.uninstall {
        return Ok(());
    }
    if let Some(cli) = cli {
        plan.operations.push(Operation::Cli(config, cli));
    } else {
        let instruction = if plan.uninstall {
            format!("claude mcp remove {SERVER} --scope user")
        } else {
            let command = command.replace('`', "``").replace('$', "`$").replace('"', "`\"");
            format!("claude mcp add --scope user {SERVER} -- \"{command}\"")
        };
        plan.results.push(format!("manual: Claude Code CLI unavailable; run: {instruction}"));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum CliKind { Claude, Codex, Antigravity }

struct ClientCli {
    exe: PathBuf,
    kind: CliKind,
}

impl ClientCli {
    fn find(name: &str, kind: CliKind) -> Option<Self> {
        cli_path(name, true).map(|exe| Self { exe, kind })
    }

    fn run(&self, home: &Path, command: &str, uninstall: bool) -> Result<(), String> {
        let args: &[&str] = match (self.kind, uninstall) {
            (CliKind::Claude, false) => &["mcp", "add", "--scope", "user", SERVER, "--", command],
            (CliKind::Claude, true) => &["mcp", "remove", SERVER, "--scope", "user"],
            (CliKind::Codex, false) => &["mcp", "add", SERVER, "--", command],
            (CliKind::Antigravity, false) => &["mcp", "add", SERVER, command],
            (_, true) => &["mcp", "remove", SERVER],
        };
        #[cfg(test)]
        if let Some(result) = tests::fixture_cli(&self.exe, args) {
            return result;
        }
        use std::{process::{Command, Stdio}, time::{Duration, Instant}};
        checked(&self.exe)?;
        checked(home)?;
        let error = || format!("{} mcp {} failed", self.exe.display(), args[1]);
        let mut child = Command::new(&self.exe).args(args).current_dir(home)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn().map_err(|_| error())?;
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(_)) => return Err(error()),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                result => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(if result.is_ok() { format!("{} mcp {} timed out", self.exe.display(), args[1]) } else { error() });
                }
            }
        }
    }
}

enum Operation { Write(Config, String), Cli(Config, ClientCli), Skill(Skill) }

struct Changes {
    uninstall: bool,
    operations: Vec<Operation>,
    results: Vec<String>,
}

impl Changes {
    fn apply(mut self, home: &Path, command: &str) -> Result<Vec<String>, String> {
        for operation in self.operations {
            match operation {
                Operation::Write(config, new) => config.write(&new, self.uninstall, &mut self.results)?,
                Operation::Skill(skill) => skill.apply(self.uninstall, &mut self.results)?,
                Operation::Cli(config, cli) => {
                    config.confirm_unchanged()?;
                    if !self.uninstall { config.backup(&mut self.results)?; }
                    config.confirm_unchanged()?;
                    cli.run(home, command, self.uninstall)?;
                    self.results.push(format!("{}: {} via {}", if self.uninstall { "removed" } else { "updated" }, config.path.display(), cli.exe.display()));
                }
            }
        }
        Ok(self.results)
    }
}

/// Apply selected MCP and plugin registrations independently. A `None` capture selection
/// leaves the existing consent untouched; uninstall never changes consent.
pub fn apply(root: &Path, clients: &[String], plugins: &[String], capture: Option<bool>, uninstall: bool) -> Result<Vec<String>, String> {
    for id in clients {
        if !CLIENTS.contains(&id.as_str()) { return Err(format!("Unknown client: {id}")) }
    }
    for id in plugins {
        if !PLUGINS.contains(&id.as_str()) { return Err(format!("Unsupported plugin client: {id}")) }
    }
    let mut plan = Changes { uninstall, operations: Vec::new(), results: Vec::new() };
    let capture = capture.filter(|_| !uninstall);
    if clients.is_empty() && plugins.is_empty() {
        if let Some(choice) = capture {
            plan_capture(choice, &mut plan)?;
        }
        return plan.apply(Path::new(""), "");
    }
    let home = home()?;
    checked(&home)?;
    let command = root.join("bin").join("video-prompting-mcp.exe");
    if !clients.is_empty() { checked(&command)?; }
    let command = command.to_str().ok_or("MCP path is not valid Unicode")?;
    let pi_plugin = plugins.iter().any(|id| id == "pi");
    let mut agents = Vec::new();
    if pi_plugin || clients.iter().any(|id| id == "pi") {
        agents = pi_dirs(&home);
        if agents.is_empty() {
            agents.push(home.join(".pi").join("agent"));
        }
    }
    let mut seen = HashSet::new();
    for id in clients.iter().map(String::as_str).filter(|&id| seen.insert(id)) {
        match id {
            "pi" => {
                for dir in &agents {
                    plan_mcp_json(Config::read(dir.join("mcp.json"))?, command, false, &mut plan, None)?;
                }
            }
            "opencode" => plan_mcp_json(Config::read(opencode_path(&home)?)?, command, true, &mut plan, None)?,
            "codex" => plan_codex(Config::read(codex_dir(&home).join("config.toml"))?, command, &mut plan, ClientCli::find("codex", CliKind::Codex))?,
            "antigravity" => plan_mcp_json(Config::read(antigravity_dir(&home).join("mcp_config.json"))?, command, false, &mut plan, ClientCli::find("agy", CliKind::Antigravity))?,
            "claude" => {
                let base = env("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home.clone());
                plan_claude(Config::read(base.join(".claude.json"))?, command, &mut plan, ClientCli::find("claude", CliKind::Claude))?;
            }
            _ => {}
        }
    }
    if pi_plugin {
        let index = root.join("extensions").join(EXTENSION).join("index.ts");
        checked(&index)?;
        let index = index.to_str().ok_or("Extension path is not valid Unicode")?.replace('\\', "/");
        for dir in &agents {
            plan_pi_extension(Config::read(dir.join("settings.json"))?, &index, &mut plan)?;
        }
    }
    let source = root.join("skills").join(SKILL);
    let backups = root.join("backups");
    let shared = clients.iter().any(|id| id != "claude");
    let claude = clients.iter().any(|id| id == "claude");
    for (selected, dir) in [(shared, ".agents"), (claude, ".claude")] {
        if selected && let Some(skill) = Skill::plan(&source, home.join(dir).join("skills").join(SKILL), backups.join(dir.trim_start_matches('.')), uninstall)? {
            plan.operations.push(Operation::Skill(skill));
        }
    }
    if let Some(choice) = capture {
        plan_capture(choice, &mut plan)?;
    }
    plan.apply(&home, command)
}
