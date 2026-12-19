//! The app side of the MCP control channel (see `crates/recorder-mcp`,
//! "App control channel").
//!
//! One newline-terminated JSON request per connection, one reply line back:
//! `{"id", "approved", "error"?, "prune"?}`. Prune results carry counts only;
//! recording content never travels over it. This module is platform-free:
//! a [`Decider`] (local dialogs in `win::control`, a fake in tests) answers
//! each validated [`Question`].

use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The pipe the MCP server opens (`recorder_mcp::control::PIPE_NAME`).
pub const PIPE_NAME: &str = r"\\.\pipe\video-prompting-control";
/// Longest request line accepted, excluding the newline.
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;
/// A question left unanswered this long is declined.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(120);

const MAX_CLIENT_CHARS: usize = 200;
const MAX_TITLE_CHARS: usize = 512;
const MAX_TEXT_CHARS: usize = 1_000;
const BUSY: &str = "another confirmation is already open in the app";

/// What an `authorize_share` request would disclose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareContent {
    Transcript,
    Events,
    Screenshot,
    Frames,
    Video,
    Audio,
}

impl ShareContent {
    fn wording(self) -> &'static str {
        match self {
            Self::Transcript => "the transcript",
            Self::Events => "the click and keystroke event log",
            Self::Screenshot => "a screenshot",
            Self::Frames => "video frames",
            Self::Video => "the video file",
            Self::Audio => "the audio file",
        }
    }
}

/// May `client` receive `content` of a recording? `detail` is the exact
/// scope (range, screenshot number, frame count) chosen by the MCP server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareRequest {
    pub client: String,
    pub recording_id: String,
    pub recording_title: String,
    pub content: ShareContent,
    pub detail: String,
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

/// May `client` start a recording? Nothing is captured unless the user accepts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordingRequest {
    pub client: String,
    pub description: String,
    pub mode: RecordingMode,
}

/// Only Start requests permission. Add and Finish need the session capability.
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

/// A validated request, to be put to the person at the desk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Question {
    Share(ShareRequest),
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
    /// The user accepted (and, for a recording, capture started).
    Approved,
    Pruned(PruneResult),
    Capture(CaptureResult),
    Declined,
    /// Nobody answered within [`ANSWER_TIMEOUT`]; a refusal.
    TimedOut,
    /// The question could not be asked or carried out; a refusal with a reason.
    Failed(String),
}

/// Asks the user. Implementations block until the user answers or the
/// question times out, and may be called from several connection threads.
pub trait Decider: Send + Sync {
    fn decide(&self, question: &Question) -> Decision;
}

impl<D: Decider + ?Sized> Decider for std::sync::Arc<D> {
    fn decide(&self, question: &Question) -> Decision {
        (**self).decide(question)
    }
}

/// Shows at most one question at a time: a request arriving while another
/// is open is declined with an error instead of queued, so no dialog piles
/// up behind another and every client gets a prompt answer.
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

/// Validates one request line and asks `decider` only when it is valid.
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
        Ok(question) => Reply::decided(id, decider.decide(&question)),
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

fn parse(request: &Map<String, Value>) -> Result<Question, String> {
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
        return Ok(Question::Recording(RecordingRequest {
            client,
            description: required("description", MAX_TEXT_CHARS)?,
            mode,
        }));
    }
    let recording_id = text("recording_id", 32)
        .ok()
        .filter(|id| id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or("`recording_id` must be 32 lowercase hexadecimal characters")?;
    let recording_title = text("recording_title", MAX_TITLE_CHARS)?;
    let content = request
        .get("content")
        .and_then(|content| ShareContent::deserialize(content).ok())
        .ok_or("`content` must be transcript, events, screenshot, frames, video or audio")?;
    let detail = required("detail", MAX_TEXT_CHARS)?;
    Ok(Question::Share(ShareRequest { client, recording_id, recording_title, content, detail }))
}

/// Shown text: control characters become spaces (newlines too unless
/// `multiline`) and bidirectional overrides are dropped, so a requester
/// cannot disguise what is being asked.
pub(crate) fn shown(text: &str, multiline: bool) -> String {
    text.chars()
        .filter(|c| !matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .map(|c| if c.is_control() && !(multiline && c == '\n') { ' ' } else { c })
        .collect()
}

fn minutes(timeout: Duration) -> String {
    match timeout.as_secs() {
        60 => "1 minute".into(),
        seconds if seconds % 60 == 0 => format!("{} minutes", seconds / 60),
        seconds => format!("{seconds} seconds"),
    }
}

/// The confirmation text for a share request; Allow / Deny, Deny by default.
pub fn share_prompt(request: &ShareRequest) -> String {
    format!(
        "\"{}\" is asking to receive {} from the recording \"{}\":\n\n{}\n\nRecording id: {}\n\n\
         Nothing is sent unless you choose Allow. This request is denied automatically after {}.",
        shown(&request.client, false),
        request.content.wording(),
        shown(&request.recording_title, false),
        shown(&request.detail, true),
        request.recording_id,
        minutes(ANSWER_TIMEOUT),
    )
}

/// The confirmation text for a remote recording request; `source` is what
/// would be captured and `audio_only` comes from the actual typed `Source`,
/// never from untrusted window-title prefixes.
pub fn recording_prompt(request: &RecordingRequest, source: Option<&str>, audio_only: bool) -> String {
    let kind = if audio_only { "an audio-only recording" } else { "a screen recording" };
    let target = source.map(|source| format!(" of {}", shown(source, false))).unwrap_or_default();
    format!(
        "\"{}\" is asking to start {kind}{target}:\n\n{}\n\n\
         Nothing is captured unless you choose Yes. This request is declined automatically after {}.",
        shown(&request.client, false),
        shown(&request.description, true),
        minutes(ANSWER_TIMEOUT),
    )
}
