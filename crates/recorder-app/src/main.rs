// No console window in the tray app; logs go to a file (see `win::log`).
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    use std::sync::Arc;

    use recorder_app::control::PIPE_NAME;
    use recorder_app::keyframes::MediaFoundationFrames;
    use recorder_app::media::WindowsMedia;
    use recorder_app::session::{RecordingSession, library_root_from_env};
    use recorder_app::transcription::WhisperTranscriber;
    use recorder_app::win;
    use recorder_app::win::control::{BindError, ControlPipe};
    use recorder_library::Library;

    if std::env::args_os().nth(1).is_some_and(|arg| arg == "--narrate-stdio") {
        recorder_app::dictation::run_stdio();
        return;
    }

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

    let mut root = library_root_from_env();
    if std::env::var_os("CONTEXTCLIP_LIBRARY").is_none() {
        root = recorder_app::legacy::existing_library(root);
    }
    let library = match Library::open(&root) {
        Ok(library) => library,
        Err(error) => {
            win::log(&format!("cannot open the recording library at {}: {error}", root.display()));
            std::process::exit(1);
        }
    };
    win::log(&format!("library: {}", root.display()));
    let mut session = RecordingSession::new(library, WindowsMedia, Arc::new(WhisperTranscriber::from_env()))
        .with_frame_backend(Arc::new(MediaFoundationFrames));
    let processing = session.subscribe_to_processing();
    // Replaces whatever status a previous run left for Pi (see `recorder_app::status`).
    session.publish_idle_status();
    // Key frames a previous run left `pending` would keep `/rec` waiting.
    session.recover_interrupted_keyframes();
    if let Err(error) = win::run(session, control, processing) {
        win::log(&format!("shell failed: {error}"));
        std::process::exit(1);
    }
}

#[cfg(target_os = "linux")]
fn main() {
    use std::sync::Arc;

    use recorder_app::control::{ControlSocket, Decider, Decision, Question, control_socket_from_env};
    use recorder_app::keyframes::MediaFoundationFrames;
    use recorder_app::linux::{self, LinuxMedia};
    use recorder_app::session::{RecordingSession, library_root_from_env};
    use recorder_app::transcription::WhisperTranscriber;
    use recorder_library::Library;

    struct NoDesktopBackend;
    impl Decider for NoDesktopBackend {
        fn decide(&self, _: &Question) -> Decision {
            Decision::Failed("Linux desktop capture is not available yet".into())
        }
    }

    if std::env::args_os().nth(1).is_some() {
        eprintln!("contextclip: the Linux desktop app takes no arguments; dictation is not available yet");
        std::process::exit(1);
    }

    let path = match control_socket_from_env() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("contextclip: {error}");
            std::process::exit(1);
        }
    };
    let socket = match ControlSocket::bind(path) {
        Ok(socket) => socket,
        Err(error) => {
            eprintln!("contextclip: {error}");
            std::process::exit(1);
        }
    };
    let has_display = ["DISPLAY", "WAYLAND_DISPLAY"].into_iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    if !has_display {
        // Preserve the original control-only behavior for headless service
        // environments. In particular, no library or desktop state is opened.
        if let Err(error) = socket.run(NoDesktopBackend) {
            eprintln!("contextclip: {error}");
            std::process::exit(1);
        }
        return;
    }

    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let root = library_root_from_env();
        let library = Library::open(&root)?;
        let session = RecordingSession::new(library, LinuxMedia, Arc::new(WhisperTranscriber::from_env()))
            .with_frame_backend(Arc::new(MediaFoundationFrames));
        let mut session = session;
        let processing = session.subscribe_to_processing();
        session.publish_idle_status();
        session.recover_interrupted_keyframes();
        linux::run(session, socket, processing)?;
        Ok(())
    })();
    if let Err(error) = result {
        eprintln!("contextclip: {error}");
        std::process::exit(1);
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() {
    eprintln!("contextclip supports Windows and Linux only");
    std::process::exit(1);
}
