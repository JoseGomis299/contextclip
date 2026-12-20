use std::path::PathBuf;

pub mod archive;
pub mod clients;
pub mod command;
pub mod hardware;
pub mod payload;
pub mod ui;
pub mod whisper;

#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub action: String,
    pub clients: Vec<String>,
    pub plugins: Vec<String>,
    pub capture: Option<bool>,
    pub model: Option<String>,
    pub backend: String,
    pub root: PathBuf,
}
