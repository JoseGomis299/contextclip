//! Control channel to the desktop app, which owns every user confirmation.
//!
//! Wire format (see README): newline-delimited JSON over a named pipe. The
//! server writes one request object and reads one response line
//! `{"id", "approved", "error"?}`. Anything other than an explicit approval
//! for the same id is a refusal.

use serde::Serialize;
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::sync::mpsc;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const PIPE_NAME: &str = r"\\.\pipe\video-prompting-control";
const ERROR_PIPE_BUSY: i32 = 231;

/// What an `authorize_share` request would disclose.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareContent {
    Transcript,
    Events,
    Screenshot,
    Frames,
    Video,
    Audio,
}

/// A question for the user, asked locally by the app.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlRequest {
    /// May `client` receive `content` of this recording? `detail` is the
    /// human-readable scope shown in the confirmation.
    AuthorizeShare {
        client: String,
        recording_id: String,
        recording_title: String,
        content: ShareContent,
        detail: String,
    },
    /// Open the local start-recording confirmation; never starts capture
    /// without the user accepting there.
    RequestRecording { client: String, description: String },
}

pub trait AppControl {
    /// `Ok(true)` only when the user approved; `Err` when the app could not be
    /// asked (callers must fail closed).
    fn request(&self, request: &ControlRequest) -> Result<bool, String>;
}

impl<T: AppControl + ?Sized> AppControl for &T {
    fn request(&self, request: &ControlRequest) -> Result<bool, String> {
        (**self).request(request)
    }
}

/// Reads one reply line: `Ok(approved)` only for `{"id": <same>, "approved":
/// bool}`; a present `error` (any value) or any other shape is a refusal.
fn parse_response(line: &str, id: &str) -> Result<bool, String> {
    let reply: Value = serde_json::from_str(line.trim()).map_err(|e| format!("invalid reply from the app: {e}"))?;
    if reply.get("id").and_then(Value::as_str) != Some(id) {
        return Err("the app answered a different request".into());
    }
    match reply.get("error") {
        None => {}
        Some(Value::String(error)) => return Err(error.clone()),
        Some(_) => return Err("invalid reply from the app: `error` is not a string".into()),
    }
    reply
        .get("approved")
        .and_then(Value::as_bool)
        .ok_or_else(|| "invalid reply from the app: `approved` is not a boolean".into())
}

/// Longer than the app's 120 s auto-decline, so the app normally answers first.
const REPLY_DEADLINE: Duration = Duration::from_secs(130);
const MAX_REPLY_BYTES: u64 = 64 * 1024;

/// Named-pipe client; launches the app when its pipe does not exist yet.
pub struct PipeControl {
    pipe: String,
    app: Option<PathBuf>,
    launch_wait: Duration,
    reply_deadline: Duration,
    next_id: AtomicU64,
}

impl PipeControl {
    pub fn new(pipe: impl Into<String>, app: Option<PathBuf>) -> Self {
        Self {
            pipe: pipe.into(),
            app,
            launch_wait: Duration::from_secs(10),
            reply_deadline: REPLY_DEADLINE,
            next_id: AtomicU64::new(1),
        }
    }

    /// [`PIPE_NAME`] and `VIDEO_PROMPTING_APP`, else `video-prompting.exe`
    /// next to this executable.
    pub fn from_env() -> Self {
        let app = std::env::var_os("VIDEO_PROMPTING_APP").map(PathBuf::from).or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join("video-prompting.exe")))
        });
        Self::new(PIPE_NAME, app)
    }

    pub fn with_launch_wait(mut self, wait: Duration) -> Self {
        self.launch_wait = wait;
        self
    }

    fn connect(&self) -> Result<File, String> {
        let mut deadline = Instant::now() + self.launch_wait;
        let mut launched = false;
        loop {
            match OpenOptions::new().read(true).write(true).open(&self.pipe) {
                Ok(pipe) => return Ok(pipe),
                Err(error) if error.kind() == ErrorKind::NotFound || error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    if error.kind() == ErrorKind::NotFound && !launched {
                        self.launch()?;
                        launched = true;
                        deadline = Instant::now() + self.launch_wait;
                    }
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "the Video Prompting app did not open {} within {} s",
                            self.pipe,
                            self.launch_wait.as_secs()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(error) => return Err(format!("cannot open {}: {error}", self.pipe)),
            }
        }
    }

    fn launch(&self) -> Result<(), String> {
        let app = self.app.as_ref().ok_or("the app is not running and no executable is configured (set VIDEO_PROMPTING_APP)")?;
        if !app.is_file() {
            return Err(format!(
                "the app is not running and {} does not exist (set VIDEO_PROMPTING_APP)",
                app.display()
            ));
        }
        // Null stdio: the app must never write into this server's stdout.
        Command::new(app)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot launch {}: {e}", app.display()))?;
        eprintln!("video-prompting-mcp: launched {}", app.display());
        Ok(())
    }
}

impl AppControl for PipeControl {
    fn request(&self, request: &ControlRequest) -> Result<bool, String> {
        let pipe = self.connect()?;
        let id = format!("{}-{}", std::process::id(), self.next_id.fetch_add(1, Ordering::Relaxed));
        let mut message = serde_json::to_value(request).map_err(|e| e.to_string())?;
        message["id"] = Value::String(id.clone());
        (&pipe)
            .write_all(format!("{message}\n").as_bytes())
            .and_then(|()| (&pipe).flush())
            .map_err(|e| format!("cannot write to {}: {e}", self.pipe))?;
        // A blocking pipe read cannot time out; read on a helper thread and
        // give up (fail closed) at the deadline. The thread ends when the app
        // closes the pipe.
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let read = BufReader::new(Read::take(&pipe, MAX_REPLY_BYTES)).read_line(&mut line);
            let _ = sender.send(read.map(|_| line));
        });
        let line = match receiver.recv_timeout(self.reply_deadline) {
            Ok(Ok(line)) => line,
            Ok(Err(error)) => return Err(format!("cannot read from {}: {error}", self.pipe)),
            Err(_) => return Err(format!("no answer from the app within {} s", self.reply_deadline.as_secs())),
        };
        parse_response(&line, &id)
    }
}

#[cfg(test)]
mod tests {
    use super::parse_response;

    #[test]
    fn only_an_explicit_answer_to_the_same_request_counts() {
        assert_eq!(parse_response(r#"{"id":"7-1","approved":true}"#, "7-1"), Ok(true));
        assert_eq!(parse_response(r#"{"id":"7-1","approved":false}"#, "7-1"), Ok(false));
        for malformed in [
            r#"{"id":"7-1","approved":true,"error":null}"#,
            r#"{"id":"7-1","approved":true,"error":5}"#,
            r#"{"id":"7-2","approved":true}"#,
            r#"{"id":"7-1","approved":"yes"}"#,
            r#"{"id":"7-1"}"#,
            "not json",
            "",
        ] {
            assert!(parse_response(malformed, "7-1").is_err(), "{malformed}");
        }
        assert_eq!(
            parse_response(r#"{"id":"7-1","approved":true,"error":"busy"}"#, "7-1"),
            Err("busy".to_string())
        );
    }
}
