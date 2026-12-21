//! Tray shell for the recorder.
//!
//! The pure modules hold every decision (shortcuts, state, canvas input,
//! pixels) so they test without a desktop; `win` is thin Win32 glue.

pub mod audio_mix;
pub mod camera;
pub mod canvas;
pub mod canvas_controls;
pub mod config;
pub mod control;
#[cfg(windows)]
pub mod desktop;
pub mod dictation;
pub mod hotkey;
pub mod input_hud;
pub mod keyframes;
pub mod legacy;
pub mod mapping;
#[cfg(windows)]
pub mod media;
pub mod overlay_workspace;
pub mod picker;
pub mod pixels;
pub mod remote_setup;
pub mod session;
pub mod setup_ui;
pub mod sources;
pub mod status;
mod theme;
pub mod toolbar;
pub mod tooltip;
pub mod transcription;
pub mod whisper_install;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(windows)]
pub mod win;
