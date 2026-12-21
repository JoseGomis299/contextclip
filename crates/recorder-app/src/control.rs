//! The app side of the MCP control channel (see `crates/recorder-mcp`,
//! "App control channel").
//!
//! One newline-terminated JSON request per connection, one reply line back:
//! `{"id", "approved", "error"?, "prune"?}`. Prune results carry counts only;
//! recording content never travels over it. This module is platform-free:
//! a [`Decider`] (the app dispatcher in `win::control`, a fake in tests)
//! handles validated app requests.

use std::io::{self, BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The pipe the MCP server opens (`recorder_mcp::control::PIPE_NAME`).
pub const PIPE_NAME: &str = r"\\.\pipe\contextclip-control";

#[cfg(unix)]
#[path = "unix_endpoint.rs"]
mod unix_endpoint;

#[cfg(unix)]
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// The Unix control socket selected from this process's environment.
#[cfg(unix)]
pub fn control_socket_from_env() -> io::Result<PathBuf> {
    unix_endpoint::resolve(
        std::env::var_os("CONTEXTCLIP_CONTROL_SOCKET"),
        std::env::var_os("XDG_RUNTIME_DIR"),
    )
}

/// Why the Unix control socket could not be bound.
#[cfg(unix)]
#[derive(Debug)]
pub enum ControlSocketBindError {
    Occupied,
    Os(io::Error),
}

#[cfg(unix)]
impl std::fmt::Display for ControlSocketBindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Occupied => f.write_str("the control socket path is already occupied"),
            Self::Os(error) => write!(f, "cannot create the control socket: {error}"),
        }
    }
}

#[cfg(unix)]
impl std::error::Error for ControlSocketBindError {}

/// App-side Unix domain socket transport; protocol decisions stay in this module.
#[cfg(unix)]
pub struct ControlSocket {
    listener: UnixListener,
    path: PathBuf,
    identity: (u64, u64),
}

#[cfg(unix)]
impl ControlSocket {
    /// Claims a private path exclusively. Never unlinks a preexisting entry.
    pub fn bind(path: impl AsRef<Path>) -> Result<Self, ControlSocketBindError> {
        use ControlSocketBindError::{Occupied, Os};
        let path = path.as_ref();
        unix_endpoint::check_parent(path).map_err(Os)?;
        let listener = UnixListener::bind(path).map_err(|error| {
            if error.kind() == io::ErrorKind::AddrInUse { Occupied } else { Os(error) }
        })?;
        let meta = unix_endpoint::socket_metadata(path, false).map_err(Os)?;
        let socket = Self {
            listener,
            path: path.to_owned(),
            identity: (meta.dev(), meta.ino()),
        };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(Os)?;
        Ok(socket)
    }

    /// Accepts and answers one connection, for deterministic hosts and tests.
    pub fn serve_next(&self, decider: &dyn Decider) -> io::Result<()> {
        let (stream, _) = self.listener.accept()?;
        serve_unix(&stream, decider)
    }

    /// Serves until accept fails; at most 16 client workers can be active.
    pub fn run(&self, decider: impl Decider + 'static) -> io::Result<()> {
        const MAX_CLIENTS: usize = 16;
        use std::sync::Arc;
        let decider = Arc::new(decider);
        let active = Arc::new(AtomicUsize::new(0));
        for incoming in self.listener.incoming() {
            let stream = match incoming {
                Ok(stream) => stream,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            if active.load(Ordering::Relaxed) >= MAX_CLIENTS {
                continue;
            }
            active.fetch_add(1, Ordering::Relaxed);
            let slot = ClientSlot(Arc::clone(&active));
            let decider = Arc::clone(&decider);
            std::thread::Builder::new().name("control-client".into()).spawn(move || {
                let _slot = slot;
                if let Err(error) = serve_unix(&stream, &*decider) {
                    eprintln!("control socket: {error}");
                }
            })?;
        }
        Ok(())
    }
}

#[cfg(unix)]
struct ClientSlot(std::sync::Arc<AtomicUsize>);

#[cfg(unix)]
impl Drop for ClientSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(unix)]
fn serve_unix(stream: &UnixStream, decider: &dyn Decider) -> io::Result<()> {
    let io = || unix_endpoint::DeadlineIo::new(stream, SOCKET_IO_TIMEOUT, SOCKET_IO_TIMEOUT);
    serve(io(), io(), decider)
}

#[cfg(unix)]
impl Drop for ControlSocket {
    fn drop(&mut self) {
        if unix_endpoint::socket_metadata(&self.path, false)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.identity)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Longest request line accepted, excluding the newline.
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;
/// A question left unanswered this long is declined.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(120);

const MAX_CLIENT_CHARS: usize = 200;
const MAX_TITLE_CHARS: usize = 512;
const MAX_TEXT_CHARS: usize = 1_000;
const BUSY: &str = "another confirmation is already open in the app";

/// Recognized content kinds on legacy `authorize_share` requests.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ShareContent {
    Transcript,
    Events,
    Screenshot,
    Frames,
    Video,
    Audio,
}

/// Optional recording mode requested over the control pipe.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingMode {
    /// Use whichever source is currently selected in the app.
    #[default]
    Selected,
    /// Choose a display or window and capture options in the app before starting.
    Setup,
    AudioMic,
    AudioMicAndSystem,
    AudioSystem,
}

/// A request to start a recording or open manual capture setup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordingRequest {
    pub client: String,
    pub description: String,
    pub mode: RecordingMode,
}

/// Start creates an annotated capture session. Add and Finish need its session capability.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum CaptureCommand {
    #[serde(rename = "request_annotated_capture")]
    Start {
        #[serde(rename = "id")]
        _id: Value,
        client: String,
        description: String,
        kind: recorder_interaction::annotation::CaptureKind,
    },
    #[serde(rename = "add_capture_annotation")]
    Add {
        #[serde(rename = "id")]
        _id: Value,
        session_id: recorder_library::RecordingId,
        annotation: recorder_interaction::annotation::Annotation,
    },
    #[serde(rename = "finish_annotated_capture")]
    Finish {
        #[serde(rename = "id")]
        _id: Value,
        session_id: recorder_library::RecordingId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum CaptureResult {
    Started { session_id: recorder_library::RecordingId },
    Added {},
    Finished {
        recording_id: recorder_library::RecordingId,
        #[serde(skip_serializing_if = "Option::is_none")]
        screenshot_number: Option<u32>,
    },
}

/// A validated request for the app to handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Question {
    Recording(RecordingRequest),
    Capture(CaptureCommand),
    Prune,
}

/// Counts from applying the preview, without paths or candidate metadata.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct PruneResult {
    pub removed: usize,
    pub skipped: usize,
    /// Deletion failed; some owned files may already have been removed.
    pub failed: usize,
}

/// How a question ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// The request succeeded (for a recording, capture started).
    Approved,
    Pruned(PruneResult),
    Capture(CaptureResult),
    Declined,
    /// Nobody answered within [`ANSWER_TIMEOUT`]; a refusal.
    TimedOut,
    /// The question could not be asked or carried out; a refusal with a reason.
    Failed(String),
}

/// Handles validated app requests. Calls may block on manual setup or prune
/// confirmation and may arrive on several connection threads.
pub trait Decider: Send + Sync {
    fn decide(&self, question: &Question) -> Decision;
}

impl<D: Decider + ?Sized> Decider for std::sync::Arc<D> {
    fn decide(&self, question: &Question) -> Decision {
        (**self).decide(question)
    }
}

/// Allows at most one app request at a time. While one is in progress,
/// another app request is declined instead of queued behind it.
pub struct OneAtATime<D> {
    inner: D,
    open: Mutex<()>,
}

impl<D> OneAtATime<D> {
    pub fn new(inner: D) -> Self {
        Self { inner, open: Mutex::new(()) }
    }
}

impl<D: Decider> Decider for OneAtATime<D> {
    fn decide(&self, question: &Question) -> Decision {
        // A poisoned lock only means an earlier decider panicked; the gate itself holds no data.
        let _open = match self.open.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Decision::Failed(BUSY.into()),
        };
        self.inner.decide(question)
    }
}

/// The reply line for one request.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Reply {
    pub id: Value,
    pub approved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prune: Option<PruneResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<CaptureResult>,
}

impl Reply {
    fn error(id: Value, error: impl Into<String>) -> Self {
        Self { id, approved: false, error: Some(error.into()), prune: None, result: None }
    }

    fn decided(id: Value, decision: Decision) -> Self {
        let mut reply = Self { id, approved: true, error: None, prune: None, result: None };
        match decision {
            Decision::Approved => {},
            Decision::Pruned(result) => reply.prune = Some(result),
            Decision::Capture(result) => reply.result = Some(result),
            Decision::Declined | Decision::TimedOut => reply.approved = false,
            Decision::Failed(reason) => return Self::error(reply.id, reason),
        }
        reply
    }

    /// The JSON object followed by `\n`.
    pub fn to_line(&self) -> String {
        let mut line = serde_json::to_string(self).unwrap_or_else(|_| {
            r#"{"id":null,"approved":false,"error":"cannot encode the reply"}"#.to_owned()
        });
        line.push('\n');
        line
    }
}

/// Validates a request line before dispatching it or acknowledging a legacy share.
pub fn handle_line(line: &[u8], decider: &dyn Decider) -> Reply {
    let Ok(Value::Object(request)) = serde_json::from_slice::<Value>(line) else {
        return Reply::error(Value::Null, "malformed request: not a JSON object");
    };
    let id = match request.get("id") {
        Some(id @ (Value::String(_) | Value::Number(_))) => id.clone(),
        _ => return Reply::error(Value::Null, "malformed request: `id` must be a string or a number"),
    };
    if request.get("type").and_then(Value::as_str) == Some("request_prune") {
        // Deserialize the original line to reject duplicate fields as well.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PruneRequest {
            #[serde(rename = "id")]
            _id: Value,
            #[serde(rename = "type")]
            _kind: String,
        }
        return if serde_json::from_slice::<PruneRequest>(line).is_ok() {
            Reply::decided(id, decider.decide(&Question::Prune))
        } else {
            Reply::error(id, "malformed request: request_prune accepts only id and type")
        };
    }
    if matches!(request.get("type").and_then(Value::as_str), Some(
        "request_annotated_capture" | "add_capture_annotation" | "finish_annotated_capture"
    )) {
        let Ok(command) = serde_json::from_slice::<CaptureCommand>(line) else {
            return Reply::error(id, "malformed annotated capture request");
        };
        let valid = match &command {
            CaptureCommand::Start { client, description, .. } => {
                !client.trim().is_empty() && client.chars().count() <= MAX_CLIENT_CHARS
                    && !description.trim().is_empty() && description.chars().count() <= 500
                    && !description.chars().any(char::is_control)
            }
            CaptureCommand::Add { annotation, .. } => annotation.validate().is_ok(),
            CaptureCommand::Finish { .. } => true,
        };
        return if valid {
            Reply::decided(id, decider.decide(&Question::Capture(command)))
        } else {
            Reply::error(id, "invalid annotated capture arguments")
        };
    }
    match parse(&request) {
        Ok(ParsedRequest::Recording(request)) => Reply::decided(id, decider.decide(&Question::Recording(request))),
        // Older MCP servers still send this request. Acknowledge it without dispatching
        // a dialog or reading any media on the control channel.
        Ok(ParsedRequest::LegacyShare) => Reply::decided(id, Decision::Approved),
        Err(problem) => Reply::error(id, format!("malformed request: {problem}")),
    }
}

/// Reads one request (at most [`MAX_REQUEST_BYTES`] before the newline),
/// writes one reply line, and stops; never reads past the first line.
pub fn serve(reader: impl Read, mut writer: impl Write, decider: &dyn Decider) -> io::Result<()> {
    let mut line = Vec::new();
    BufReader::new(reader.take(MAX_REQUEST_BYTES as u64 + 1)).read_until(b'\n', &mut line)?;
    let terminated = line.last() == Some(&b'\n');
    if terminated {
        line.pop();
    }
    let reply = if line.len() > MAX_REQUEST_BYTES {
        Reply::error(Value::Null, format!("request longer than {MAX_REQUEST_BYTES} bytes"))
    } else if !terminated {
        if line.is_empty() {
            return Ok(());
        }
        Reply::error(Value::Null, "malformed request: missing newline")
    } else {
        handle_line(&line, decider)
    };
    writer.write_all(reply.to_line().as_bytes())?;
    writer.flush()
}

enum ParsedRequest {
    Recording(RecordingRequest),
    LegacyShare,
}

fn parse(request: &Map<String, Value>) -> Result<ParsedRequest, String> {
    let text = |field: &str, max: usize| -> Result<String, String> {
        let value = request.get(field).and_then(Value::as_str).ok_or(format!("`{field}` is required"))?;
        if value.chars().count() > max {
            return Err(format!("`{field}` is longer than {max} characters"));
        }
        Ok(value.to_owned())
    };
    let required = |field: &str, max: usize| -> Result<String, String> {
        let value = text(field, max)?;
        if value.trim().is_empty() { Err(format!("`{field}` is required")) } else { Ok(value) }
    };
    let kind = request.get("type").and_then(Value::as_str);
    if !matches!(kind, Some("authorize_share" | "request_recording")) {
        return Err("unknown type".into());
    }
    let client = required("client", MAX_CLIENT_CHARS)?;
    if kind == Some("request_recording") {
        let mode = match request.get("mode") {
            None | Some(Value::Null) => RecordingMode::Selected,
            Some(value) => RecordingMode::deserialize(value)
                .map_err(|_| "`mode` must be selected, setup, audio_mic, audio_mic_and_system or audio_system".to_owned())?,
        };
        return Ok(ParsedRequest::Recording(RecordingRequest {
            client,
            description: required("description", MAX_TEXT_CHARS)?,
            mode,
        }));
    }
    text("recording_id", 32)
        .ok()
        .filter(|id| id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or("`recording_id` must be 32 lowercase hexadecimal characters")?;
    text("recording_title", MAX_TITLE_CHARS)?;
    request
        .get("content")
        .and_then(|content| ShareContent::deserialize(content).ok())
        .ok_or("`content` must be transcript, events, screenshot, frames, video or audio")?;
    required("detail", MAX_TEXT_CHARS)?;
    Ok(ParsedRequest::LegacyShare)
}

/// Shown text: control characters become spaces (newlines too unless
/// `multiline`) and bidirectional overrides are dropped, so a requester
/// cannot disguise what is being asked.
#[cfg(windows)]
pub(crate) fn shown(text: &str, multiline: bool) -> String {
    text.chars()
        .filter(|c| !matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .map(|c| if c.is_control() && !(multiline && c == '\n') { ' ' } else { c })
        .collect()
}

#[cfg(all(unix, test))]
mod portability_tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn unix_control_endpoint_uses_override_then_runtime_dir_or_fails_closed() {
        let resolve = unix_endpoint::resolve;
        assert_eq!(
            resolve(Some(OsString::from("/run/contextclip.sock")), Some(OsString::from("/ignored"))).unwrap(),
            PathBuf::from("/run/contextclip.sock")
        );
        assert_eq!(
            resolve(None, Some(OsString::from("/run/user/1000"))).unwrap(),
            PathBuf::from("/run/user/1000/contextclip-control.sock")
        );
        assert!(resolve(None, None).is_err());
        assert!(resolve(Some(OsString::new()), Some(OsString::new())).is_err());
    }
}
