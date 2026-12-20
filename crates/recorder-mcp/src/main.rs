//! `contextclip-mcp`: MCP over stdio. stdout carries only JSON-RPC
//! messages; diagnostics go to stderr.

use recorder_mcp::{PipeControl, Server};
use std::path::PathBuf;

/// `CONTEXTCLIP_LIBRARY`, else `%USERPROFILE%\Videos\ContextClip`
/// (the desktop app's default).
fn library_root() -> PathBuf {
    if let Some(root) = std::env::var_os("CONTEXTCLIP_LIBRARY").filter(|r| !r.is_empty()) {
        return PathBuf::from(root);
    }
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
    home.join("Videos").join("ContextClip")
}

fn main() {
    let mut root = library_root();
    if std::env::var_os("CONTEXTCLIP_LIBRARY").is_none()
        && let Some(legacy) = root.parent().map(|parent| parent.join("VideoPrompting"))
        && !root.exists()
        && legacy.exists()
    {
        root = legacy;
    }
    eprintln!("contextclip-mcp {}: library {}", env!("CARGO_PKG_VERSION"), root.display());
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    if let Err(error) = Server::new(root, PipeControl::from_env()).serve(stdin.lock(), stdout.lock()) {
        eprintln!("contextclip-mcp: {error}");
        std::process::exit(1);
    }
}
