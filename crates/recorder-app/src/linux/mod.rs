//! Native GTK3 Linux desktop shell for ContextClip.

pub mod agent;
pub mod app;
pub mod canvas;
pub mod control;
pub mod desktop;
pub mod media;
pub mod overlay;
pub mod processing;
pub mod setup;
pub mod shortcuts;
pub mod tray;

pub use app::run;
pub use media::{LinuxMedia, LinuxSession};
