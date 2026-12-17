//! `video-prompting-mcp`: MCP over stdio. stdout carries only JSON-RPC
//! messages; diagnostics go to stderr.

use recorder_mcp::{PipeControl, Server};
use std::path::PathBuf;

/// `VIDEO_PROMPTING_LIBRARY`, else `%USERPROFILE%\Videos\VideoPrompting`
/// (the desktop app's default).
fn library_root() -> PathBuf {
    if let Some(root) = std::env::var_os("VIDEO_PROMPTING_LIBRARY").filter(|r| !r.is_empty()) {
        return PathBuf::from(root);
    }
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
    home.join("Videos").join("VideoPrompting")
}

fn main() {
    let root = library_root();
    eprintln!("video-prompting-mcp {}: library {}", env!("CARGO_PKG_VERSION"), root.display());
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    if let Err(error) = Server::new(root, PipeControl::from_env()).serve(stdin.lock(), stdout.lock()) {
        eprintln!("video-prompting-mcp: {error}");
        std::process::exit(1);
    }
}
