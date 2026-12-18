//! MCP stdio server for the Video Prompting recording library.
//!
//! One JSON-RPC message per line on stdin/stdout; logs go to stderr only.
//! Dual-era: answers the legacy `initialize` handshake (2025-11-25 and
//! earlier) and modern per-request `_meta` versions with `server/discover`
//! (2026-07-28). Metadata is served directly; any recording content needs a
//! per-call approval from the desktop app through [`AppControl`].

mod audio;
mod control;
mod frames;
mod tools;

pub use control::{AppControl, ControlRequest, PIPE_NAME, PipeControl, ShareContent};
pub use frames::{FrameFormat, MAX_FRAME_WIDTH, MAX_FRAMES, extract_frames, extract_frames_with_format, plan_frames};

use serde_json::{Value, json};
use std::cell::RefCell;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

pub const SERVER_NAME: &str = "video-prompting";
/// Modern revisions: version carried on every request in `_meta`.
pub const MODERN_VERSIONS: &[&str] = &["2026-07-28"];
/// Legacy revisions negotiated by `initialize`, newest first.
pub const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const VERSION_META: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_INFO_META: &str = "io.modelcontextprotocol/clientInfo";
const INSTRUCTIONS: &str = "\
Local screen and audio-only recordings made with the Video Prompting app.\n\
- Metadata and search (`list_recordings`, `get_latest_recording`, `get_recording`, `search_recordings`) are free. \
Content tools (`get_transcript`, `get_events`, `get_screenshot`, `get_frames`, `get_video`, `get_audio`) and `start_recording` require \
explicit user approval in the app on every call; request the smallest range that answers the question and never retry a declined call.\n\
- Media time excludes pauses (e.g. 12 s recorded + 10 s paused + 3 s more = 00:15). Never convert timestamps to wall clock.\n\
- Cheapest evidence order: read metadata first (note `media`: `\"video\"` or `\"audio\"`), then page `get_transcript` (microphone = user narration, application/system = recorded content) \
and `get_events` (structured clicks & keystrokes on media time when available), then `get_screenshot` (user-selected regions at invocation time), \
then `get_frames` (up to 8 PNGs or JPEGs around key cues; pass `format: \"jpeg\"` for lighter payloads); use `get_video` or `get_audio` (for audio-only or raw WAV tracks) only when transcript/frames cannot answer.\n\
- Visual cues in frames: static base with growing marks = frozen-canvas explanation; fading yellow line = cursor trail; \
expanding rings = clicks (cyan = left, orange = right, violet = middle); bottom-center dark chips = pressed keys and cyan-bordered shortcuts \
(users can toggle capture off anytime with `Ctrl+Alt+K` or the toolbar for passwords, so missing chips/events do not mean no keys were pressed); \
the floating recording toolbar is excluded from capture.\n\
- After completing real analysis, call `save_review` once with a concise 1-3 sentence summary and `key_moments` (`at_ms`, `note`). Reading never creates a review.";

/// A JSON-RPC protocol error (as opposed to a tool result with `isError`).
#[derive(Debug)]
pub(crate) struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    pub(crate) fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None }
    }
}

pub struct Server<C> {
    library_root: PathBuf,
    control: C,
    /// `clientInfo.name` from the legacy handshake; reviewer of saved reviews.
    client_name: Option<String>,
    /// Transcript pages handed out by this process (see `get_transcript`).
    pages: RefCell<Vec<tools::PageCursor>>,
}

/// Longest accepted input line (one JSON-RPC message), in bytes. Longer lines
/// are discarded without being buffered and answered with `-32600`.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

enum Line {
    Message(Vec<u8>),
    TooLong,
}

/// Reads up to the next `\n`, keeping at most [`MAX_LINE_BYTES`]; `None` at
/// end of input.
fn read_line(input: &mut impl BufRead) -> io::Result<Option<Line>> {
    let (mut line, mut too_long, mut any) = (Vec::new(), false, false);
    loop {
        let available = input.fill_buf()?;
        if available.is_empty() {
            break;
        }
        any = true;
        let (chunk, used, done) = match available.iter().position(|&b| b == b'\n') {
            Some(end) => (&available[..end], end + 1, true),
            None => (available, available.len(), false),
        };
        if !too_long && line.len() + chunk.len() > MAX_LINE_BYTES {
            too_long = true;
            line = Vec::new();
        }
        if !too_long {
            line.extend_from_slice(chunk);
        }
        input.consume(used);
        if done {
            break;
        }
    }
    Ok(any.then(|| if too_long { Line::TooLong } else { Line::Message(line) }))
}

impl<C: AppControl> Server<C> {
    pub fn new(library_root: impl Into<PathBuf>, control: C) -> Self {
        Self { library_root: library_root.into(), control, client_name: None, pages: RefCell::new(Vec::new()) }
    }

    /// Serves requests until `input` reaches end of file.
    pub fn serve(&mut self, mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
        while let Some(line) = read_line(&mut input)? {
            let response = match line {
                Line::TooLong => Some(reply(
                    Value::Null,
                    Err(RpcError::new(-32600, format!("Invalid Request: messages are limited to {MAX_LINE_BYTES} bytes"))),
                )),
                Line::Message(bytes) => match String::from_utf8(bytes) {
                    Ok(line) if line.trim().is_empty() => None,
                    Ok(line) => self.handle_message(&line),
                    Err(_) => Some(reply(Value::Null, Err(RpcError::new(-32700, "Parse error: not UTF-8")))),
                },
            };
            if let Some(reply) = response {
                writeln!(output, "{reply}")?;
                output.flush()?;
            }
        }
        Ok(())
    }

    /// Handles one JSON-RPC message; notifications and responses get no reply.
    pub fn handle_message(&mut self, line: &str) -> Option<String> {
        let message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(error) => {
                return Some(reply(Value::Null, Err(RpcError::new(-32700, format!("Parse error: {error}")))));
            }
        };
        let id = message.get("id").cloned();
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            // Not JSON-RPC 2.0: never dispatched, so it can have no effect.
            let is_notification = message.get("method").is_some() && id.is_none();
            return (!is_notification).then(|| {
                reply(id.unwrap_or(Value::Null), Err(RpcError::new(-32600, "Invalid Request: jsonrpc must be \"2.0\"")))
            });
        }
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            let is_response = message.get("result").is_some() || message.get("error").is_some();
            return (!is_response).then(|| reply(id.unwrap_or(Value::Null), Err(RpcError::new(-32600, "Invalid Request"))));
        };
        let id = id?;
        if id.is_null() {
            return Some(reply(id, Err(RpcError::new(-32600, "Invalid Request: id must not be null"))));
        }
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        Some(reply(id, self.dispatch(method, &params)))
    }

    fn dispatch(&mut self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let meta = params.get("_meta");
        if method != "initialize"
            && let Some(requested) = meta.and_then(|m| m.get(VERSION_META))
            && !requested.as_str().is_some_and(|v| MODERN_VERSIONS.contains(&v) || LEGACY_VERSIONS.contains(&v))
        {
            return Err(RpcError {
                code: -32022,
                message: "Unsupported protocol version".into(),
                data: Some(json!({"supported": supported_versions(), "requested": requested})),
            });
        }
        let client = meta
            .and_then(|m| m.get(CLIENT_INFO_META))
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.client_name.clone())
            .unwrap_or_else(|| "unknown client".into());
        match method {
            "initialize" => Ok(self.initialize(params)),
            "server/discover" => Ok(json!({
                "resultType": "complete",
                "supportedVersions": supported_versions(),
                "capabilities": {"tools": {}, "prompts": {}},
                "_meta": {"io.modelcontextprotocol/serverInfo": server_info()},
                "instructions": INSTRUCTIONS,
            })),
            "ping" => Ok(json!({"resultType": "complete"})),
            "tools/list" => Ok(json!({"resultType": "complete", "tools": tools::definitions()})),
            "tools/call" => {
                let context = tools::Context {
                    root: &self.library_root,
                    control: &self.control,
                    client: &client,
                    pages: &self.pages,
                };
                tools::call(&context, params)
            }
            "prompts/list" => Ok(json!({"resultType": "complete", "prompts": prompts_list()})),
            "prompts/get" => prompts_get(params),
            _ => Err(RpcError::new(-32601, format!("Method not found: {method}"))),
        }
    }

    fn initialize(&mut self, params: &Value) -> Value {
        if let Some(name) = params.pointer("/clientInfo/name").and_then(Value::as_str) {
            self.client_name = Some(name.to_owned());
        }
        let requested = params.get("protocolVersion").and_then(Value::as_str);
        let version = requested
            .filter(|v| LEGACY_VERSIONS.contains(v))
            .unwrap_or(LEGACY_VERSIONS[0]);
        json!({
            "protocolVersion": version,
            "capabilities": {"tools": {}, "prompts": {}},
            "serverInfo": server_info(),
            "instructions": INSTRUCTIONS,
        })
    }
}

fn prompts_list() -> Value {
    json!([
        {
            "name": "review_recording",
            "description": "Guided workflow to analyze a Video Prompting recording using metadata, transcript, click/keystroke events, screenshots, and targeted frames, then save one timestamped review.",
            "arguments": [
                {
                    "name": "id",
                    "description": "Optional 32-hex recording id; omit to review the most recently finalized recording.",
                    "required": false
                }
            ]
        }
    ])
}

fn prompts_get(params: &Value) -> Result<Value, RpcError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new(-32602, "prompts/get needs a prompt name"))?;
    if name != "review_recording" {
        return Err(RpcError::new(-32602, format!("Unknown prompt: {name}")));
    }
    let id = match params.get("arguments") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => {
            if let Some(unknown) = map.keys().find(|k| k.as_str() != "id") {
                return Err(RpcError::new(-32602, format!("Unknown prompt argument: {unknown}")));
            }
            match map.get("id") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    let parsed: recorder_library::RecordingId = s
                        .trim()
                        .parse()
                        .map_err(|_| RpcError::new(-32602, "Prompt argument `id` must be 32 lowercase hex characters"))?;
                    Some(parsed.to_string())
                }
                Some(_) => return Err(RpcError::new(-32602, "Prompt argument `id` must be 32 lowercase hex characters")),
            }
        }
        Some(_) => return Err(RpcError::new(-32602, "`arguments` must be an object")),
    };
    let target = match id {
        Some(id) => format!("recording `{id}` via `get_recording`"),
        None => "the latest finalized recording via `get_latest_recording`".to_owned(),
    };
    let text = format!(
        "Review {target} following these steps:\n\
         1. Inspect metadata first (media type `video` or `audio`, duration, title, target, audio sources/files, screenshots, transcript status, events status, review count).\n\
         2. Request the cheapest approved evidence needed: page `get_transcript` and (for screen recordings when available) `get_events` to pinpoint exact spoken cues, clicks, and shortcuts on the pause-excluded media timeline.\n\
         3. For video recordings, fetch relevant `get_screenshot` images and targeted `get_frames` (up to 8 PNG or JPEG frames per call; pass `format: \"jpeg\"` for lighter payloads) around key moments; use `get_video` or `get_audio` (for audio-only or raw WAV tracks) only if transcript/frames cannot answer. Never retry a declined approval.\n\
         4. Correlate narration, structured click/key events, screenshots, and on-frame cues (cyan=left click, orange=right, violet=middle, bottom keychips, frozen-canvas marks). Note that missing key events can mean the user toggled `Ctrl+Alt+K` off for privacy.\n\
         5. Answer clearly with `mm:ss` timestamps and inspected evidence, then call `save_review` once with a concise 1-3 sentence summary and `key_moments`."
    );
    Ok(json!({
        "resultType": "complete",
        "description": "Guided Video Prompting recording review",
        "messages": [
            {
                "role": "user",
                "content": { "type": "text", "text": text }
            }
        ]
    }))
}

fn server_info() -> Value {
    json!({"name": SERVER_NAME, "title": "Video Prompting", "version": env!("CARGO_PKG_VERSION")})
}

fn supported_versions() -> Vec<&'static str> {
    MODERN_VERSIONS.iter().chain(LEGACY_VERSIONS).copied().collect()
}

fn reply(id: Value, outcome: Result<Value, RpcError>) -> String {
    match outcome {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => {
            let mut body = json!({"code": error.code, "message": error.message});
            if let Some(data) = error.data {
                body["data"] = data;
            }
            json!({"jsonrpc": "2.0", "id": id, "error": body})
        }
    }
    .to_string()
}
