use std::{env, fs, io::{self, IsTerminal}, path::{Path, PathBuf}, process::ExitCode};
use contextclip_installer::{MCP_ACCESS_NOTICE, Plan, archive, clients, command, hardware, payload, ui, whisper};

const HELP: &str = "ContextClip | Desktop setup

Run without arguments for the interactive wizard. For automation choose one action:
  --install | --update | --check | --uninstall
  --clients auto|all|none|pi,opencode,codex,antigravity,claude,openclaw
  --plugins none|pi,openclaw
                        Independent of MCP (default: none in automation)
  --model tiny|small|turbo|skip   Skip keeps an existing model
  --backend auto|cpu|cuda
  --root PATH             Install directory (default: %LOCALAPPDATA%\\contextclip on Windows; $XDG_DATA_HOME/contextclip or ~/.local/share/contextclip on Linux)
  --release-dir PATH      Offline release ZIP and .sha256 directory
  --dry-run               Show plan without changes
  --force                 Download and reapply the package even when already current

The install and update actions expose `contextclip` for opening this wizard (user PATH on Windows; ~/.local/bin link on Linux).
Restart clients after installation. Close the recorder before updating.";
#[cfg(windows)]
const ASSET: &str = "contextclip-windows-x64.zip";
#[cfg(not(windows))]
const ASSET: &str = "contextclip-linux-x64.zip";
const BASE: &str = "https://github.com/JoseGomis299/contextclip/releases/latest/download";
const LATEST_API: &str = "https://api.github.com/repos/JoseGomis299/contextclip/releases/latest";

fn selection(value: &str, allowed: &[&str]) -> Result<Vec<String>, String> {
    if value == "none" { return Ok(Vec::new()); }
    let mut list = Vec::new();
    for id in value.split(',') {
        if !allowed.contains(&id) { return Err(format!("Unsupported selection: {id}")); }
        if !list.iter().any(|s| s == id) { list.push(id.to_owned()); }
    }
    Ok(list)
}

fn release(dir: Option<&Path>, temp: &Path) -> Result<PathBuf,String> {
    let base = dir.unwrap_or(temp);
    let file = base.join(ASSET);
    let sum = base.join(format!("{ASSET}.sha256"));
    if dir.is_none() {
        archive::download(&format!("{BASE}/{ASSET}.sha256"), &sum)?;
        archive::download(&format!("{BASE}/{ASSET}"), &file)?;
    }
    let text = fs::read_to_string(sum).map_err(|e| format!("Release checksum: {e}"))?;
    archive::verify(&file, text.split_whitespace().next().ok_or("Missing checksum")?)?;
    let out = temp.join("package");
    archive::extract(&file, &out)?;
    Ok(out)
}

fn latest_version() -> Result<String,String> {
    let text = archive::get_text(LATEST_API)?;
    let meta: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("Release metadata: {e}"))?;
    let tag = meta["tag_name"].as_str().ok_or("Release metadata is missing tag_name")?;
    let version = tag.trim_start_matches('v');
    if version.is_empty() || !version.chars().all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c)) {
        return Err("Invalid release tag".into());
    }
    Ok(version.to_owned())
}

fn release_tuple(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim_start_matches('v').split('.');
    let tuple = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    parts.next().is_none().then_some(tuple)
}

fn is_newer(available: &str, installed: &str) -> bool {
    match (release_tuple(available), release_tuple(installed)) {
        (Some(available), Some(installed)) => available > installed,
        _ => false,
    }
}

fn version(root: &Path) -> Result<String,String> {
    let bytes = fs::read(root.join("release.json")).map_err(|e| e.to_string())?;
    let meta: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let v = meta["version"].as_str().ok_or("Missing version")?;
    if meta["name"] != "contextclip" || v.is_empty() || !v.chars().all(|c| c.is_ascii_alphanumeric() || ".-+".contains(c)) {
        return Err("Invalid release metadata".into());
    }
    Ok(v.to_owned())
}

fn execute(plan: Plan, offline: Option<&Path>, dry: bool, force: bool) -> Result<(),String> {
    let root = &plan.root;
    let setup = matches!(plan.action.as_str(), "install" | "update");
    #[cfg(not(windows))]
    if setup && plan.model.is_some() && plan.backend == "cuda" {
        return Err("CUDA Whisper downloads are not available on Linux; use auto or cpu".into());
    }
    payload::validate_destination(root)?;
    if dry {
        println!("{}: {}\nMCP: {}\nPlugins: {}\nWhisper: {} ({})", plan.action, root.display(), plan.clients.join(","), plan.plugins.join(","), plan.model.as_deref().unwrap_or("skip"), plan.backend);
        if setup { println!("{MCP_ACCESS_NOTICE}"); }
        return Ok(());
    }
    if setup { println!("{MCP_ACCESS_NOTICE}"); }
    let remove = plan.action == "uninstall";
    if !remove {
        let current = version(root).ok();
        if plan.action == "check" && offline.is_none() {
            let latest = latest_version()?;
            println!("Installed: {}\nAvailable: {latest}", current.as_deref().unwrap_or("unknown"));
            return Ok(());
        }
        let already_current = if !force && offline.is_none() && payload::is_complete(root, &plan.plugins) && current.is_some() {
            latest_version().ok().is_some_and(|latest| Some(latest.as_str()) == current.as_deref())
        } else { false };
        if already_current {
            println!("ContextClip {} is already installed; skipping package download and file copy.", current.as_deref().unwrap_or_default());
        } else {
            let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
            let package = release(offline, tmp.path())?;
            let latest = version(&package)?;
            if plan.action == "check" {
                println!("Installed: {}\nAvailable: {latest}", current.as_deref().unwrap_or("unknown"));
                return Ok(());
            }
            println!("Installing ContextClip {latest}...");
            payload::install(&package, root, &plan.plugins)?;
        }
    }
    for line in clients::apply(root, &plan.clients, &plan.plugins, remove)? { println!("{line}"); }
    if remove {
        payload::uninstall(root)?;
    } else {
        if setup {
            let executable = std::env::current_exe().map_err(|error| error.to_string())?;
            for line in command::activate(root, &executable)? { println!("{line}"); }
        }
        if let Some(model) = plan.model {
        let destination = root.join("whisper");
        let installed = ["cuda", "cpu"].into_iter().find(|backend| whisper::is_installed(&destination, &model, backend));
        let backend = match plan.backend.as_str() {
            "auto" => installed.unwrap_or_else(|| if cfg!(windows) && hardware::detect().cuda() { "cuda" } else { "cpu" }),
            value => value,
        };
        if installed == Some(backend) {
            println!("Whisper {model} ({backend}) is already installed and verified; skipping download and file copy.");
        } else {
            println!("Installing Whisper {model} ({backend})...");
            whisper::install(&destination, &model, backend)?;
        }
        }
    }
    println!("Done. Restart ContextClip and your AI clients to apply changes.");
    Ok(())
}

fn default_root() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        return Ok(PathBuf::from(env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA missing")?).join("contextclip"));
    }
    #[cfg(not(windows))]
    {
        let home = env::var_os("HOME").filter(|value| !value.is_empty())
            .map(PathBuf::from).filter(|path| path.is_absolute()).ok_or("HOME missing or not absolute")?;
        let data = env::var_os("XDG_DATA_HOME").map(PathBuf::from)
            .filter(|path| path.is_absolute()).unwrap_or_else(|| home.join(".local").join("share"));
        Ok(data.join("contextclip"))
    }
}

fn run() -> Result<(),String> {
    let mut args = env::args().skip(1);
    let action = args.next();
    if matches!(action.as_deref(), Some("--help" | "-h")) { println!("{HELP}\n\n{MCP_ACCESS_NOTICE}"); return Ok(()); }
    let mut plan = Plan {
        root: default_root()?,
        backend: "auto".into(), action: "install".into(), ..Plan::default()
    };
    let plugins = clients::plugins();
    let Some(action) = action else {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err("Interactive terminal required. See --help for unattended options.".into());
        }
        plan.clients = clients::detected();
        let hardware = hardware::detect();
        let update = version(&plan.root).ok().and_then(|installed| {
            let available = latest_version().ok()?;
            is_newer(&available, &installed).then_some(ui::UpdateOffer { installed, available })
        });
        let choice = ui::wizard(plan, clients::CLIENTS, &plugins, &hardware, update.as_ref())?;
        return match choice { Some(plan) => execute(plan, None, false, false), None => Ok(()) };
    };
    if !matches!(action.as_str(), "--install"|"--update"|"--check"|"--uninstall") { return Err("Choose an action. See --help.".into()); }
    plan.action = action[2..].to_string();
    let mut offline = None;
    let mut dry = false;
    let mut force = false;
    let mut selected = None;
    while let Some(flag) = args.next() {
        if flag == "--dry-run" { dry = true; continue; }
        if flag == "--force" { force = true; continue; }
        let value = args.next().ok_or_else(|| format!("Missing value for {flag}"))?;
        match flag.as_str() {
            "--clients" => selected = Some(value),
            "--plugins" => plan.plugins = selection(&value, &plugins.iter().map(String::as_str).collect::<Vec<_>>())?,
            "--root" => plan.root = PathBuf::from(value),
            "--release-dir" => offline = Some(PathBuf::from(value)),
            "--backend" if matches!(value.as_str(), "cpu"|"cuda"|"auto") => plan.backend = value,
            "--model" if matches!(value.as_str(), "tiny"|"small"|"turbo"|"skip") => plan.model = (value != "skip").then_some(value),
            _ => return Err(format!("Invalid option or value: {flag}")),
        }
    }
    plan.clients = match selected.as_deref().unwrap_or("auto") {
        "auto" => clients::detected(),
        "all" => clients::CLIENTS.iter().map(|s| s.to_string()).collect(),
        value => selection(value, clients::CLIENTS)?,
    };
    execute(plan, offline.as_deref(), dry, force)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => { eprintln!("Error: {e}"); ExitCode::FAILURE }
    }
}

#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn only_newer_numeric_releases_offer_an_update() {
        assert!(is_newer("0.2.2", "0.2.1"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.2.1", "0.2.1"));
        assert!(!is_newer("0.2.0", "0.2.1"));
        assert!(!is_newer("development", "0.2.1"));
        assert!(!is_newer("0.2.1", "unknown"));
    }
}
