// No console window in the tray app; logs go to a file (see `win::log`).
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    use std::sync::Arc;

    use recorder_app::control::PIPE_NAME;
    use recorder_app::media::WindowsMedia;
    use recorder_app::session::{LibraryBackend, library_root_from_env};
    use recorder_app::transcription::WhisperTranscriber;
    use recorder_app::win;
    use recorder_app::win::control::{BindError, ControlPipe};
    use recorder_library::Library;

    // Single instance: whoever owns the control pipe is the app. A second
    // launch (e.g. by the MCP server racing a starting app) exits quietly.
    let control = match ControlPipe::bind(PIPE_NAME) {
        Ok(pipe) => Some(pipe),
        Err(BindError::AlreadyRunning) => {
            win::log("another instance already owns the control pipe; exiting");
            return;
        }
        Err(error) => {
            win::log(&format!("{error}; AI assistants cannot reach this app"));
            None
        }
    };

    let root = library_root_from_env();
    let library = match Library::open(&root) {
        Ok(library) => library,
        Err(error) => {
            win::log(&format!("cannot open the recording library at {}: {error}", root.display()));
            std::process::exit(1);
        }
    };
    win::log(&format!("library: {}", root.display()));
    let mut backend = LibraryBackend::new(library, WindowsMedia, Arc::new(WhisperTranscriber::from_env()));
    let processing = backend.subscribe_to_processing();
    // Replaces whatever status a previous run left for Pi (see `recorder_app::status`).
    backend.publish_idle_status();
    if let Err(error) = win::run(Box::new(backend), control, processing) {
        win::log(&format!("shell failed: {error}"));
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("video-prompting runs on Windows only");
    std::process::exit(1);
}
