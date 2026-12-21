use std::path::PathBuf;

pub mod archive;
pub mod clients;
pub mod command;
pub mod hardware;
pub mod payload;
pub mod ui;
pub mod whisper;

/// What connecting a client to the local MCP server allows.
pub const MCP_ACCESS_NOTICE: &str = "Connected local MCP clients can take screenshots, record the screen or microphone, and read any recording without confirmation.";

#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub action: String,
    pub clients: Vec<String>,
    pub plugins: Vec<String>,
    pub model: Option<String>,
    pub backend: String,
    pub root: PathBuf,
}
