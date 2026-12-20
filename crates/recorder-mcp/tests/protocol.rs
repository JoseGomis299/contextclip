//! Drives the MCP server through its public newline-delimited JSON-RPC loop.

use recorder_library::{
    AudioSource, Finalization, KeyMoment, Library, NewRecording, NewReview, PixelRegion,
    RecordingId, Transcript, TranscriptSegment,
};
use recorder_mcp::{AnnotatedCaptureRequest, AnnotatedCaptureResult, AppControl, ControlRequest, Server};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// An isolated library root under the system temp directory, removed on drop.
struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "recorder-mcp-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Stands in for the desktop app: answers every request the same way and
/// remembers what was asked.
struct FakeApp {
    answer: Result<bool, String>,
    requests: RefCell<Vec<ControlRequest>>,
}

impl FakeApp {
    fn answering(answer: Result<bool, String>) -> Self {
        Self { answer, requests: RefCell::new(Vec::new()) }
    }
}

impl AppControl for FakeApp {
    fn request(&self, request: &ControlRequest) -> Result<bool, String> {
        self.requests.borrow_mut().push(request.clone());
        self.answer.clone()
    }
}

fn exchange(root: &Path, app: &impl AppControl, messages: &[Value]) -> Vec<Value> {
    let input: String = messages.iter().map(|m| format!("{m}\n")).collect();
    let mut output = Vec::new();
    Server::new(root, app).serve(input.as_bytes(), &mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
        .collect()
}

fn initialize() -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25",
        "capabilities": {},
        "clientInfo": {"name": "pi", "version": "1.0.0"}
    }})
}

fn initialized() -> Value {
    json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
}

/// Runs one `tools/call` after the legacy handshake and returns its `result`.
fn call(root: &Path, app: &impl AppControl, tool: &str, arguments: Value) -> Value {
    let replies = exchange(root, app, &[initialize(), initialized(), json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}
    })]);
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[1]["id"], 2);
    replies[1]["result"].clone()
}

fn text_of(result: &Value) -> String {
    result["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

const INTERPRET_RECORDINGS_SKILL: &str = include_str!("../../../skills/interpret-recordings/SKILL.md");

fn skill_parts() -> (Vec<&'static str>, String) {
    let mut lines = INTERPRET_RECORDINGS_SKILL.lines();
    assert_eq!(lines.next(), Some("---"));
    let frontmatter = lines.by_ref().take_while(|line| *line != "---").collect();
    let body = lines.collect::<Vec<_>>().join("\n");
    assert!(!body.trim().is_empty(), "the skill must have a body after its frontmatter");
    (frontmatter, body.trim().to_owned())
}

#[test]
fn interpretation_skill_metadata_version_matches_mcp_crate_version() {
    let (frontmatter, _) = skill_parts();
    let version = frontmatter.iter()
        .skip_while(|&&line| line != "metadata:")
        .skip(1)
        .take_while(|line| line.starts_with(' '))
        .find_map(|line| line.trim_start().strip_prefix("version:"))
        .map(|value| value.trim().trim_matches('"'));
    assert_eq!(version, Some(env!("CARGO_PKG_VERSION")));
}

#[test]
fn initialize_echoes_a_supported_version_and_identifies_the_server() {
    let root = TempRoot::new();
    let app = FakeApp::answering(Ok(true));
    let replies = exchange(root.path(), &app, &[initialize(), initialized()]);
    assert_eq!(replies.len(), 1, "notifications get no reply: {replies:?}");
    let result = &replies[0]["result"];
    assert_eq!(replies[0]["jsonrpc"], "2.0");
    assert_eq!(replies[0]["id"], 1);
    assert_eq!(result["protocolVersion"], "2025-11-25");
    assert_eq!(result["serverInfo"], json!({
        "name": "contextclip", "title": "ContextClip", "version": env!("CARGO_PKG_VERSION")
    }));
    assert_eq!(result["capabilities"], json!({"tools": {}, "prompts": {}}));
    let (_, body) = skill_parts();
    let instructions = result["instructions"].as_str().unwrap().replace("\r\n", "\n");
    assert!(instructions == body, "initialize instructions must equal the canonical skill body");

    let unknown = json!({"jsonrpc": "2.0", "id": "a", "method": "initialize", "params": {
        "protocolVersion": "1999-01-01", "capabilities": {}, "clientInfo": {"name": "x", "version": "0"}
    }});
    let replies = exchange(root.path(), &app, &[unknown]);
    assert_eq!(replies[0]["id"], "a");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
}

#[test]
fn mcp_instructions_make_useful_capture_annotations_the_default() {
    let root = TempRoot::new();
    let app = FakeApp::answering(Ok(true));
    let replies = exchange(root.path(), &app, &[initialize()]);
    let instructions = replies[0]["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("Choose the important detail yourself"));
    assert!(instructions.contains("Use a short explanatory label if you cannot locate the detail"));
    assert!(instructions.contains("unless the user asks for a clean capture"));
    assert!(app.requests.borrow().is_empty(), "instructions must not start a capture");
}

#[test]
fn server_discover_lists_versions_and_rejects_unsupported_request_versions() {
    let root = TempRoot::new();
    let app = FakeApp::answering(Ok(true));
    let meta = |version: &str| json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientInfo": {"name": "pi", "version": "2"},
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    let replies = exchange(root.path(), &app, &[
        json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": meta("2026-07-28")}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {"_meta": meta("1900-01-01")}}),
    ]);
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["jsonrpc"], "2.0");
    assert_eq!(replies[0]["id"], 1);
    let discovered = &replies[0]["result"];
    assert_eq!(discovered["resultType"], "complete");
    let versions = discovered["supportedVersions"].as_array().unwrap();
    assert!(versions.contains(&json!("2026-07-28")) && versions.contains(&json!("2025-11-25")));
    assert_eq!(discovered["capabilities"], json!({"tools": {}, "prompts": {}}));
    assert_eq!(discovered["_meta"]["io.modelcontextprotocol/serverInfo"], json!({
        "name": "contextclip", "title": "ContextClip", "version": env!("CARGO_PKG_VERSION")
    }));
    let (_, body) = skill_parts();
    let instructions = discovered["instructions"].as_str().unwrap().replace("\r\n", "\n");
    assert!(instructions == body, "server/discover instructions must equal the canonical skill body");

    let error = &replies[1]["error"];
    assert_eq!(error["code"], -32022);
    assert_eq!(error["data"]["requested"], "1900-01-01");
    assert!(error["data"]["supported"].as_array().unwrap().contains(&json!("2026-07-28")));
}

#[test]
fn tools_list_names_every_tool_with_an_object_schema() {
    let root = TempRoot::new();
    let app = FakeApp::answering(Ok(true));
    let replies = exchange(root.path(), &app, &[
        initialize(),
        initialized(),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    ]);
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, vec![
        "add_capture_annotation", "finish_annotated_capture", "get_audio", "get_clip",
        "get_events", "get_frames", "get_latest_recording", "get_overview", "get_recording",
        "get_screenshot", "get_transcript", "get_video", "list_recordings", "save_review",
        "search_recordings", "start_annotated_capture", "start_recording",
    ]);
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        assert!(tool["description"].as_str().is_some_and(|d| !d.is_empty()), "{tool}");
    }
    let schema = |name| &tools.iter().find(|t| t["name"] == name).unwrap()["inputSchema"];
    for (name, required) in [
        ("start_annotated_capture", json!(["kind", "description"])),
        ("add_capture_annotation", json!(["session_id", "annotation"])),
        ("finish_annotated_capture", json!(["session_id"])),
    ] {
        let schema = schema(name);
        assert_eq!(schema["required"], required);
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"].as_object().unwrap().len(), required.as_array().unwrap().len());
    }
    assert_eq!(schema("start_recording")["properties"].as_object().unwrap().len(), 1);
    let start = &schema("start_annotated_capture")["properties"];
    assert_eq!(start["kind"]["enum"], json!(["screenshot", "video"]));
    assert_eq!(start["description"]["maxLength"], 500);
    let add = &schema("add_capture_annotation")["properties"];
    assert_eq!(add["session_id"]["pattern"], "^[0-9a-f]{32}$");
    assert_eq!(add["session_id"], schema("finish_annotated_capture")["properties"]["session_id"]);
    let variants = add["annotation"]["oneOf"].as_array().unwrap();
    assert_eq!(variants.len(), 3);
    for (variant, (kind, fields)) in variants.iter().zip([
        ("stroke", json!(["kind", "points"])),
        ("arrow", json!(["kind", "from", "to"])),
        ("text", json!(["kind", "at", "text"])),
    ]) {
        assert_eq!(variant["properties"]["kind"]["const"], kind);
        assert_eq!(variant["required"], fields);
        assert_eq!(variant["additionalProperties"], false);
    }
    assert_eq!(variants[0]["properties"]["points"]["minItems"], 2);
    assert_eq!(variants[0]["properties"]["points"]["maxItems"], 128);
    assert_eq!(variants[2]["properties"]["text"]["maxLength"], 120);
    for point in [
        &variants[0]["properties"]["points"]["items"], &variants[1]["properties"]["from"],
        &variants[1]["properties"]["to"], &variants[2]["properties"]["at"],
    ] {
        assert_eq!(point["minItems"], 2);
        assert_eq!(point["maxItems"], 2);
        assert_eq!(point["items"], json!({"type":"integer", "minimum": 0, "maximum": 1000}));
    }
}

#[test]
fn unknown_tools_methods_and_malformed_lines_are_json_rpc_errors() {
    let root = TempRoot::new();
    let app = FakeApp::answering(Ok(true));
    let replies = exchange(root.path(), &app, &[
        initialize(),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "format_disk", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "resources/destroy", "params": {}}),
    ]);
    assert_eq!(replies[1]["id"], 2);
    assert_eq!(replies[1]["error"]["code"], -32602);
    assert_eq!(replies[1]["error"]["message"], "Unknown tool: format_disk");
    assert_eq!(replies[2]["id"], 3);
    assert_eq!(replies[2]["error"]["code"], -32601);

    let mut output = Vec::new();
    Server::new(root.path(), &app)
        .serve("{not json\n".as_bytes(), &mut output)
        .unwrap();
    let reply: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(reply["error"]["code"], -32700);
    assert!(reply["id"].is_null());
    assert!(app.requests.borrow().is_empty());
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot-really-pixels";

fn finalized(library: &Library, title: &str, seconds: u64) -> RecordingId {
    let id = library
        .create_recording(NewRecording {
            title: title.to_string(),
            source: "Monitor 1".to_string(),
            audio: vec![AudioSource::Microphone],
        })
        .unwrap()
        .id();
    library
        .finalize(id, Finalization {
            duration: Duration::from_secs(seconds),
            encoder: "test".to_string(),
            frames_written: 30 * seconds,
            frames_dropped: 0,
        })
        .unwrap();
    id
}

fn segment(start_ms: u64, end_ms: u64, text: &str) -> TranscriptSegment {
    TranscriptSegment { start_ms, end_ms, source: AudioSource::Microphone, text: text.to_string() }
}

/// A finalized recording with a screenshot at 00:15, a three-segment
/// transcript and nothing reviewed yet.
fn demo_library(root: &Path) -> (Library, RecordingId) {
    let library = Library::open(root).unwrap();
    let id = library
        .create_recording(NewRecording {
            title: "Checkout walkthrough".to_string(),
            source: "Firefox".to_string(),
            audio: vec![AudioSource::Microphone, AudioSource::Application],
        })
        .unwrap()
        .id();
    let region = PixelRegion { x: 10, y: 20, width: 300, height: 200 };
    library.add_screenshot(id, Duration::from_millis(15_000), region, PNG).unwrap();
    library
        .finalize(id, Finalization {
            duration: Duration::from_secs(30),
            encoder: "test".to_string(),
            frames_written: 900,
            frames_dropped: 0,
        })
        .unwrap();
    library
        .write_transcript(id, &Transcript {
            language: Some("en".to_string()),
            segments: vec![
                segment(0, 4_000, "first we open the cart"),
                segment(9_000, 12_000, "the secret coupon code is BANANA"),
                segment(20_000, 25_000, "and the payment fails"),
            ],
        })
        .unwrap();
    (library, id)
}

#[test]
fn list_and_latest_describe_finalized_recordings_newest_first() {
    let root = TempRoot::new();
    let (library, demo) = demo_library(root.path());
    let newer = finalized(&library, "Second take", 5);
    library
        .create_recording(NewRecording { title: "still going".into(), source: "x".into(), audio: vec![] })
        .unwrap();
    let app = FakeApp::answering(Ok(true));

    let listed = call(root.path(), &app, "list_recordings", json!({}));
    assert_eq!(listed["isError"], false);
    let recordings = listed["structuredContent"]["recordings"].as_array().unwrap();
    let ids: Vec<&str> = recordings.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec![newer.to_string(), demo.to_string()]);
    let described = &recordings[1];
    assert_eq!(described["title"], "Checkout walkthrough");
    assert_eq!(described["target"], "Firefox");
    assert_eq!(described["duration_ms"], 30_000);
    assert!(described["created_at_ms"].is_u64() && described["finalized_at_ms"].is_u64());
    assert_eq!(described["transcript"], "available");
    assert_eq!(described["review_count"], 0);
    assert_eq!(described["screenshots"], json!([
        {"number": 1, "media_time_ms": 15_000, "region": {"x": 10, "y": 20, "width": 300, "height": 200}}
    ]));
    assert_eq!(recordings[0]["transcript"], "none");
    let text = text_of(&listed);
    assert!(text.contains("Second take") && !text.contains("BANANA"), "{text}");

    let latest = call(root.path(), &app, "get_latest_recording", json!({}));
    assert_eq!(latest["structuredContent"]["recording"]["id"], newer.to_string());
    let one = call(root.path(), &app, "get_recording", json!({"id": demo.to_string()}));
    assert_eq!(one["structuredContent"]["recording"]["title"], "Checkout walkthrough");
    assert!(app.requests.borrow().is_empty(), "metadata needs no approval");
}

#[test]
fn latest_of_an_empty_library_is_null_not_an_error() {
    let root = TempRoot::new();
    let app = FakeApp::answering(Ok(true));
    let latest = call(root.path(), &app, "get_latest_recording", json!({}));
    assert_eq!(latest["isError"], false);
    assert!(latest["structuredContent"]["recording"].is_null());
}

#[test]
fn search_gives_snippets_for_titles_and_reviews_but_not_transcripts() {
    let root = TempRoot::new();
    let (library, id) = demo_library(root.path());
    library
        .append_review(id, NewReview {
            summary: "Coupon field rejects valid codes".to_string(),
            key_moments: vec![KeyMoment { at_ms: 9_500, note: "coupon typed".to_string() }],
            reviewer: "pi".to_string(),
        })
        .unwrap();
    let app = FakeApp::answering(Ok(true));

    let found = call(root.path(), &app, "search_recordings", json!({"query": "coupon"}));
    assert_eq!(found["isError"], false);
    let hits = found["structuredContent"]["hits"].as_array().unwrap();
    let fields: Vec<&str> = hits.iter().map(|h| h["field"].as_str().unwrap()).collect();
    assert_eq!(fields, vec!["review_summary", "key_moment", "transcript"]);
    assert_eq!(hits[0]["snippet"], "Coupon field rejects valid codes");
    assert_eq!(hits[1]["media_time_ms"], 9_500);
    assert_eq!(hits[2]["media_time_ms"], 9_000);
    assert_eq!(hits[2]["recording_id"], id.to_string());
    assert!(hits[2].get("snippet").is_none(), "{}", hits[2]);
    assert!(!found.to_string().contains("BANANA"), "transcript text leaked: {found}");
    let limited = call(root.path(), &app, "search_recordings", json!({"query": "coupon", "limit": 2}));
    assert_eq!(limited["isError"], false);
    assert_eq!(limited["structuredContent"]["hits"], json!(hits[..2]));

    let titled = call(root.path(), &app, "search_recordings", json!({"query": "walkthrough", "limit": 5}));
    assert_eq!(titled["structuredContent"]["hits"][0]["field"], "title");
    assert_eq!(titled["structuredContent"]["hits"][0]["snippet"], "Checkout walkthrough");
    assert!(app.requests.borrow().is_empty());
}

#[test]
fn invalid_or_path_like_ids_are_tool_errors_that_touch_nothing() {
    let root = TempRoot::new();
    let (library, id) = demo_library(root.path());
    let app = FakeApp::answering(Ok(true));
    for bad in ["../secrets", "0123456789ABCDEF0123456789ABCDEF", r"C:\Windows\win.ini", ""] {
        for tool in ["get_recording", "get_transcript", "get_video", "save_review"] {
            let args = if tool == "save_review" { json!({"id": bad, "summary": "x"}) } else { json!({"id": bad}) };
            let result = call(root.path(), &app, tool, args);
            assert_eq!(result["isError"], true, "{tool} {bad}: {result}");
            assert!(text_of(&result).contains("recording id"), "{tool}: {result}");
        }
    }
    let missing = call(root.path(), &app, "get_recording", json!({}));
    assert_eq!(missing["isError"], true);
    let unknown = call(root.path(), &app, "get_recording", json!({"id": "ffffffffffffffffffffffffffffffff"}));
    assert_eq!(unknown["isError"], true);
    assert!(text_of(&unknown).contains("not found"), "{unknown}");
    assert!(app.requests.borrow().is_empty());
    assert!(library.reviews(id).unwrap().is_empty());
}

#[test]
fn declined_or_unreachable_approval_discloses_no_transcript_text() {
    let root = TempRoot::new();
    let (_library, id) = demo_library(root.path());
    let declined = FakeApp::answering(Ok(false));
    let result = call(root.path(), &declined, "get_transcript", json!({"id": id.to_string()}));
    assert_eq!(result["isError"], true);
    assert!(text_of(&result).contains("declined"), "{result}");
    for spoken in ["BANANA", "cart", "payment"] {
        assert!(!result.to_string().contains(spoken), "leaked {spoken}: {result}");
    }
    let asked = declined.requests.borrow();
    assert_eq!(asked.len(), 1);
    let ControlRequest::AuthorizeShare { client, recording_id, content, .. } = &asked[0] else {
        panic!("{:?}", asked[0]);
    };
    assert_eq!((client.as_str(), recording_id.as_str()), ("pi", id.to_string().as_str()));
    assert_eq!(*content, recorder_mcp::ShareContent::Transcript);

    let offline = FakeApp::answering(Err("pipe not found".to_string()));
    let result = call(root.path(), &offline, "get_transcript", json!({"id": id.to_string()}));
    assert_eq!(result["isError"], true);
    assert!(text_of(&result).contains("could not be reached"), "{result}");
    assert!(!text_of(&result).contains("pipe not found"), "control details stay in the log: {result}");
    assert!(!result.to_string().contains("BANANA"), "{result}");
}

#[test]
fn approved_transcript_returns_only_segments_overlapping_the_range() {
    let root = TempRoot::new();
    let (_library, id) = demo_library(root.path());
    let app = FakeApp::answering(Ok(true));
    let ranged = call(root.path(), &app, "get_transcript", json!({"id": id.to_string(), "from_ms": 8_000, "to_ms": 13_000}));
    assert_eq!(ranged["isError"], false, "{ranged}");
    let body: Value = serde_json::from_str(&text_of(&ranged)).unwrap();
    assert_eq!(body["segments"], json!([
        {"start_ms": 9_000, "end_ms": 12_000, "source": "microphone", "text": "the secret coupon code is BANANA"}
    ]));
    assert_eq!(body["truncated"], false);
    assert!(!ranged.to_string().contains("cart"));

    let whole = call(root.path(), &app, "get_transcript", json!({"id": id.to_string()}));
    let body: Value = serde_json::from_str(&text_of(&whole)).unwrap();
    assert_eq!(body["segments"].as_array().unwrap().len(), 3);

    let backwards = call(root.path(), &app, "get_transcript", json!({"id": id.to_string(), "from_ms": 5_000, "to_ms": 5_000}));
    assert_eq!(backwards["isError"], true);
    assert_eq!(app.requests.borrow().len(), 2, "invalid ranges are rejected before asking");
}

#[test]
fn approved_transcript_skips_invalid_intervals_without_changing_the_archive() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let id = finalized(&library, "Range controls", 5);
    let transcript = Transcript {
        language: None,
        segments: vec![
            segment(500, 1_000, "ends at lower boundary"),
            segment(900, 1_500, "overlaps lower boundary"),
            segment(1_000, 1_000, "zero length at lower boundary"),
            segment(1_800, 1_600, "reversed inside range"),
            segment(2_000, 2_000, "zero length inside range"),
            segment(2_800, 3_100, "overlaps upper boundary"),
            segment(3_000, 4_000, "starts at explicit upper boundary"),
            segment(5_000, 5_200, "starts at recording duration"),
        ],
    };
    library.write_transcript(id, &transcript).unwrap();
    let app = FakeApp::answering(Ok(true));

    for (to, indexes) in [(Some(3_000), &[1, 5][..]), (None, &[1, 5, 6][..])] {
        let result = call(root.path(), &app, "get_transcript", json!({
            "id": id.to_string(), "from_ms": 1_000, "to_ms": to,
        }));
        let segments: Vec<_> = indexes.iter().map(|&i| &transcript.segments[i]).collect();
        let body = json!({
            "recording_id": id.to_string(), "language": null, "from_ms": 1_000, "to_ms": to,
            "segments": segments, "truncated": false, "next_from_ms": null,
        });
        assert_eq!(result, json!({
            "resultType": "complete", "content": [{"type": "text", "text": body.to_string()}],
            "isError": false,
        }));
    }
    let approvals: Vec<_> = ["from 00:01.000 to 00:03.000", "from 00:01.000 to the end"]
        .into_iter()
        .map(|range| ControlRequest::AuthorizeShare {
            client: "pi".into(),
            recording_id: id.to_string(),
            recording_title: "Range controls".into(),
            content: recorder_mcp::ShareContent::Transcript,
            detail: format!("transcript of \"Range controls\" {range}"),
        })
        .collect();
    assert_eq!(*app.requests.borrow(), approvals);
    assert_eq!(library.transcript(id).unwrap(), Some(transcript));
}

#[test]
fn transcript_pages_return_every_overlapping_segment_exactly_once() {
    let root = TempRoot::new();
    let (library, id) = demo_library(root.path());
    let words = |i: u64, n: usize| format!("segment {i} {}", "word ".repeat(n));
    // Long overlapping segments, equal start times, one segment far over a page.
    let mut segments: Vec<TranscriptSegment> = (0..12)
        .map(|i| segment(i * 2_000, i * 2_000 + 5_000, &words(i, 700)))
        .collect();
    segments.push(TranscriptSegment { source: AudioSource::Application, ..segment(4_000, 9_000, &words(100, 700)) });
    segments.push(segment(26_000, 29_000, &words(200, 6_000)));
    segments.push(segment(27_000, 28_000, "after the long one"));
    let stored = segments.iter().cloned().chain([
        segment(3_000, 2_900, "reversed at the first page start"),
        segment(6_000, 6_000, "zero length at the next page start"),
    ]).collect();
    library.write_transcript(id, &Transcript { language: None, segments: stored }).unwrap();
    let app = FakeApp::answering(Ok(true));
    // Cursors live in the server process, as with one stdio session.
    let mut server = Server::new(root.path(), &app);
    let mut call = |_: &Path, _: &FakeApp, tool: &str, arguments: Value| -> Value {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": arguments}});
        let mut output = Vec::new();
        server.serve(format!("{line}\n").as_bytes(), &mut output).unwrap();
        serde_json::from_slice::<Value>(&output).unwrap()["result"].clone()
    };

    let (from, to) = (3_000u64, 28_000u64);
    let mut expected: Vec<&TranscriptSegment> = segments
        .iter()
        .filter(|s| s.start_ms < to && s.end_ms > from)
        .collect();
    expected.sort_by_key(|s| s.start_ms);
    let mut seen = Vec::new();
    let mut cursor = from;
    let next_pages = [Some(6_000), Some(14_000), Some(22_000), Some(26_000), Some(27_000), None];
    for next_expected in next_pages {
        let page = call(root.path(), &app, "get_transcript", json!({"id": id.to_string(), "from_ms": cursor, "to_ms": to}));
        let body: Value = serde_json::from_str(&text_of(&page)).unwrap();
        assert!(text_of(&page).len() <= 17 * 1024, "page too large");
        for s in body["segments"].as_array().unwrap() {
            let words = s["text"].as_str().unwrap().split(' ').take(2).collect::<Vec<_>>().join(" ");
            seen.push((s["start_ms"].as_u64().unwrap(), s["source"].as_str().unwrap().to_string(), words));
        }
        assert_eq!(body["next_from_ms"], json!(next_expected), "page from {cursor}");
        match next_expected {
            Some(next) => {
                assert!((from..to).contains(&next), "cursor {next} left the range");
                cursor = next;
            }
            None => break,
        }
    }
    let source = |s: &TranscriptSegment| serde_json::to_value(s.source).unwrap().as_str().unwrap().to_string();
    let wanted: Vec<_> = expected
        .iter()
        .map(|s| (s.start_ms, source(s), s.text.split(' ').take(2).collect::<Vec<_>>().join(" ")))
        .collect();
    assert_eq!(seen, wanted);
    assert_eq!(app.requests.borrow().len(), next_pages.len());
}

#[test]
fn screenshots_and_video_are_shared_only_when_approved() {
    let root = TempRoot::new();
    let (_library, id) = demo_library(root.path());
    std::fs::write(recorder_library::RecordingPackage::new(root.path(), id).video(), b"mp4").unwrap();

    let declined = FakeApp::answering(Ok(false));
    for (tool, args) in [
        ("get_screenshot", json!({"id": id.to_string(), "number": 1})),
        ("get_video", json!({"id": id.to_string()})),
        ("get_frames", json!({"id": id.to_string(), "from_ms": 0, "to_ms": 10_000, "count": 2})),
    ] {
        let result = call(root.path(), &declined, tool, args);
        assert_eq!(result["isError"], true, "{tool}: {result}");
        let kinds: Vec<&str> = result["content"].as_array().unwrap().iter().map(|c| c["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, vec!["text"], "{tool}: {result}");
        assert!(!result.to_string().contains("video.mp4"), "{tool}: {result}");
    }
    assert_eq!(declined.requests.borrow().len(), 3);

    let app = FakeApp::answering(Ok(true));
    let shot = call(root.path(), &app, "get_screenshot", json!({"id": id.to_string(), "number": 1}));
    let image = shot["content"].as_array().unwrap().iter().find(|c| c["type"] == "image").unwrap().clone();
    assert_eq!(image["mimeType"], "image/png");
    assert_eq!(image["data"], "iVBORw0KGgpub3QtcmVhbGx5LXBpeGVscw==");
    let absent = call(root.path(), &app, "get_screenshot", json!({"id": id.to_string(), "number": 2}));
    assert_eq!(absent["isError"], true);

    let video = call(root.path(), &app, "get_video", json!({"id": id.to_string()}));
    let link = video["content"].as_array().unwrap().iter().find(|c| c["type"] == "resource_link").unwrap().clone();
    assert!(link["uri"].as_str().unwrap().starts_with("file:///"), "{link}");
    assert!(link["uri"].as_str().unwrap().ends_with(&format!("/{id}/video.mp4")), "{link}");
    assert_eq!(link["mimeType"], "video/mp4");
    assert!(!video.to_string().contains("\"data\""), "never inline: {video}");

    let too_many = call(root.path(), &app, "get_frames", json!({"id": id.to_string(), "from_ms": 0, "to_ms": 10_000, "count": 33}));
    assert_eq!(too_many["isError"], true);
    assert_eq!(app.requests.borrow().len(), 2, "count is validated before asking");
}

#[test]
fn start_recording_reports_the_users_answer_and_fails_closed() {
    let root = TempRoot::new();
    let accepted = FakeApp::answering(Ok(true));
    let result = call(root.path(), &accepted, "start_recording", json!({"description": "the checkout bug"}));
    assert_eq!(result["isError"], false);
    assert_eq!(result["structuredContent"]["accepted"], true);
    assert_eq!(*accepted.requests.borrow(), vec![ControlRequest::RequestRecording {
        client: "pi".to_string(),
        description: "the checkout bug".to_string(),
    }]);

    let declined = FakeApp::answering(Ok(false));
    let result = call(root.path(), &declined, "start_recording", json!({"description": "x"}));
    assert_eq!(result["isError"], false);
    assert_eq!(result["structuredContent"]["accepted"], false);

    let offline = FakeApp::answering(Err("app not found".to_string()));
    let result = call(root.path(), &offline, "start_recording", json!({"description": "x"}));
    assert_eq!(result["isError"], true);
    assert!(text_of(&result).contains("could not be reached"), "{result}");
    assert!(!text_of(&result).contains("app not found"), "control details stay in the log: {result}");
}

#[test]
fn legacy_start_recording_rejects_an_annotation_without_asking() {
    let root = TempRoot::new();
    let app = FakeApp::answering(Ok(true));
    assert_eq!(call(root.path(), &app, "start_recording", json!({
        "description": "checkout", "annotation": {"kind": "text", "at": [0, 0], "text": "checkout"},
    })), capture_error("unknown argument `annotation` for start_recording (accepted: description)"));
    assert!(app.requests.borrow().is_empty());
}

const SESSION: &str = "1123456789abcdef0123456789abcdef";
const START: &str = "start_annotated_capture";
const ADD: &str = "add_capture_annotation";
const FINISH: &str = "finish_annotated_capture";

struct CaptureApp {
    answers: RefCell<std::collections::VecDeque<Result<Option<AnnotatedCaptureResult>, String>>>,
    requests: RefCell<Vec<Value>>,
}

impl CaptureApp {
    fn new(answers: impl IntoIterator<Item = Result<Option<AnnotatedCaptureResult>, String>>) -> Self {
        Self { answers: RefCell::new(answers.into_iter().collect()), requests: RefCell::new(Vec::new()) }
    }
}

impl AppControl for CaptureApp {
    fn request(&self, _: &ControlRequest) -> Result<bool, String> {
        panic!("annotated tools must not call legacy control")
    }

    fn request_annotated(&self, request: &AnnotatedCaptureRequest) -> Result<Option<AnnotatedCaptureResult>, String> {
        self.requests.borrow_mut().push(serde_json::to_value(request).unwrap());
        self.answers.borrow_mut().pop_front().expect("unexpected annotated control dispatch")
    }
}

fn capture_error(message: &str) -> Value {
    json!({"resultType": "complete", "content": [{"type": "text", "text": message}], "isError": true})
}

fn capture_success(body: Value) -> Value {
    json!({"resultType": "complete", "content": [{"type": "text", "text": body.to_string()}],
           "structuredContent": body, "isError": false})
}

#[test]
fn annotated_capture_validates_before_dispatch() {
    let root = TempRoot::new();
    let app = CaptureApp::new([]);
    let description = "`description` must be a nonblank string of at most 500 characters without control characters";
    for input in [json!(null), json!(4), json!(""), json!("  \u{2003}"), json!("\ncheckout"), json!("é".repeat(501))] {
        assert_eq!(call(root.path(), &app, START, json!({"kind": "video", "description": input})), capture_error(description));
    }
    assert_eq!(call(root.path(), &app, START, json!({"kind": "window", "description": "checkout"})),
        capture_error("`kind` must be \"screenshot\" or \"video\""));
    for (tool, args, allowed) in [
        (START, json!({"kind": "video", "description": "checkout", "path": "anything"}), "description, kind"),
        (ADD, json!({"session_id": SESSION, "annotation": {}, "path": "anything"}), "annotation, session_id"),
        (FINISH, json!({"session_id": SESSION, "path": "anything"}), "session_id"),
    ] {
        assert_eq!(call(root.path(), &app, tool, args),
            capture_error(&format!("unknown argument `path` for {tool} (accepted: {allowed})")));
    }
    for session in [json!(null), json!("../x"), json!("pi"), json!(SESSION.to_ascii_uppercase()), json!(&SESSION[..31])] {
        for (tool, args) in [
            (ADD, json!({"session_id": session, "annotation": {"kind": "text", "at": [0, 0], "text": "x"}})),
            (FINISH, json!({"session_id": session})),
        ] {
            assert_eq!(call(root.path(), &app, tool, args),
                capture_error("`session_id` must be 32 lowercase hexadecimal characters"));
        }
    }
    for annotation in [
        json!(null), json!({"kind": "click", "at": [0, 0]}), json!({"kind": "stroke", "points": [[0, 0], [1, 1]], "color": "red"}),
        json!({"kind": "arrow", "from": [0, 0], "to": [1, 1], "path": "x"}),
        json!({"kind": "text", "at": [0, 0], "text": "x", "command": "x"}),
        json!({"kind": "text", "at": [0.5, 0], "text": "x"}), json!({"kind": "text", "at": [0, 0, 0], "text": "x"}),
    ] {
        assert_eq!(call(root.path(), &app, ADD, json!({"session_id": SESSION, "annotation": annotation})),
            capture_error("`annotation` must be a stroke, arrow or text in the advertised format"), "{annotation}");
    }
    let points = "a stroke must have 2 to 128 points";
    let coordinates = "annotation coordinates must be between 0 and 1000";
    let visible_text = "annotation text must be 1 to 120 characters of visible single-line text without controls";
    for (annotation, reason) in [
        (json!({"kind": "stroke", "points": [[0, 0]]}), points),
        (json!({"kind": "stroke", "points": vec![[0, 0]; 129]}), points),
        (json!({"kind": "stroke", "points": [[0, -1], [1, 1]]}), coordinates),
        (json!({"kind": "arrow", "from": [0, 0], "to": [1001, 0]}), coordinates),
        (json!({"kind": "arrow", "from": [1, 1], "to": [1, 1]}), "an arrow must have distinct endpoints"),
        (json!({"kind": "text", "at": [-1, 0], "text": "x"}), coordinates),
        (json!({"kind": "text", "at": [0, 0], "text": ""}), visible_text),
        (json!({"kind": "text", "at": [0, 0], "text": "  \u{200b}"}), visible_text),
        (json!({"kind": "text", "at": [0, 0], "text": "é".repeat(121)}), visible_text),
        (json!({"kind": "text", "at": [0, 0], "text": "x\ny"}), visible_text),
        (json!({"kind": "text", "at": [0, 0], "text": "x\u{7f}"}), visible_text),
    ] {
        assert_eq!(call(root.path(), &app, ADD, json!({"session_id": SESSION, "annotation": annotation})),
            capture_error(&format!("invalid annotation: {reason}")), "{annotation}");
    }
    assert!(app.requests.borrow().is_empty());
    assert_eq!(call(root.path(), &app, "list_recordings", json!({})),
        capture_success(json!({"recordings": [], "skipped_entries": 0})));
}

#[test]
fn annotated_capture_dispatches_exact_fields_and_returns_only_metadata() {
    let root = TempRoot::new();
    let (_library, recording_id) = demo_library(root.path());
    let session_id = SESSION.parse().unwrap();
    let marks = [
        json!({"kind": "stroke", "points": [[0, 0], [1000, 1000]]}),
        json!({"kind": "stroke", "points": (0..128).map(|x| [x, x]).collect::<Vec<_>>()}),
        json!({"kind": "arrow", "from": [1000, 0], "to": [0, 1000]}),
        json!({"kind": "text", "at": [0, 1000], "text": "é".repeat(120)}),
    ];
    for (kind, finish, body) in [
        ("screenshot", AnnotatedCaptureResult::Screenshot { recording_id }, json!({"recording_id": recording_id, "screenshot_number": 1})),
        ("video", AnnotatedCaptureResult::Video { recording_id }, json!({"recording_id": recording_id})),
    ] {
        let app = CaptureApp::new(std::iter::once(Ok(Some(AnnotatedCaptureResult::Started { session_id })))
            .chain(marks.iter().map(|_| Ok(Some(AnnotatedCaptureResult::Added))))
            .chain([Ok(Some(finish))]));
        let description = format!(" {} ", "é".repeat(498));
        let calls = std::iter::once((START, json!({"kind": kind, "description": description}), json!({"session_id": SESSION})))
            .chain(marks.iter().map(|annotation| (ADD, json!({"session_id": SESSION, "annotation": annotation}), json!({}))))
            .chain([(FINISH, json!({"session_id": SESSION}), body)]);
        let mut messages = vec![initialize(), initialized()];
        let mut expected_replies = Vec::new();
        for (i, (tool, arguments, body)) in calls.enumerate() {
            let id = i + 2;
            messages.push(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}));
            expected_replies.push(json!({"jsonrpc": "2.0", "id": id, "result": capture_success(body)}));
        }
        assert_eq!(exchange(root.path(), &app, &messages)[1..], expected_replies);
        let expected = std::iter::once(json!({"type": "request_annotated_capture", "kind": kind, "description": description, "client": "pi"}))
            .chain(marks.iter().map(|annotation| json!({"type": "add_capture_annotation", "session_id": SESSION, "annotation": annotation})))
            .chain([json!({"type": "finish_annotated_capture", "session_id": SESSION})]).collect::<Vec<_>>();
        assert_eq!(*app.requests.borrow(), expected);
        assert!(app.answers.borrow().is_empty());
    }
}

#[test]
fn annotated_capture_declines_unavailable_or_mismatched_results() {
    let root = TempRoot::new();
    let unconfirmed = capture_error("The ContextClip app did not confirm the annotated capture request (details are in the server log).");
    let legacy = FakeApp::answering(Ok(true));
    let start = json!({"kind": "screenshot", "description": "checkout"});
    assert_eq!(call(root.path(), &legacy, START, start.clone()), unconfirmed);
    assert!(legacy.requests.borrow().is_empty());
    let cases = [
        (START, start),
        (ADD, json!({"session_id": SESSION, "annotation": {"kind": "text", "at": [0, 0], "text": "x"}})),
        (FINISH, json!({"session_id": SESSION})),
    ];
    for (tool, arguments) in cases {
        let declined = CaptureApp::new([Ok(None)]);
        assert_eq!(call(root.path(), &declined, tool, arguments.clone()),
            capture_error("The annotated capture request was declined or the session is not available."));
        assert_eq!(declined.requests.borrow().len(), 1);
        let failed = CaptureApp::new([Err(r"unexpected C:\private\capture".into())]);
        assert_eq!(call(root.path(), &failed, tool, arguments), unconfirmed);
        assert_eq!(failed.requests.borrow().len(), 1);
    }
    let mismatched = CaptureApp::new([Ok(Some(AnnotatedCaptureResult::Video { recording_id: SESSION.parse().unwrap() }))]);
    assert_eq!(call(root.path(), &mismatched, FINISH, json!({"session_id": SESSION})), unconfirmed);
    let wrong_operation = CaptureApp::new([Ok(Some(AnnotatedCaptureResult::Added))]);
    assert_eq!(call(root.path(), &wrong_operation, FINISH, json!({"session_id": SESSION})), unconfirmed);

    let echoed_client = CaptureApp::new([Ok(Some(AnnotatedCaptureResult::Started { session_id: SESSION.parse().unwrap() }))]);
    let replies = exchange(root.path(), &echoed_client, &[json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {
        "name": START, "arguments": {"kind": "video", "description": "checkout"},
        "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientInfo": {"name": SESSION, "version": "5"}}
    }})]);
    assert_eq!(replies, [json!({"jsonrpc": "2.0", "id": 7, "result": unconfirmed})]);
}

#[test]
fn save_review_appends_exactly_one_review_and_reads_append_none() {
    let root = TempRoot::new();
    let (library, id) = demo_library(root.path());
    let app = FakeApp::answering(Ok(true));
    for (tool, args) in [
        ("get_recording", json!({"id": id.to_string()})),
        ("get_transcript", json!({"id": id.to_string()})),
        ("get_screenshot", json!({"id": id.to_string(), "number": 1})),
        ("list_recordings", json!({})),
        ("search_recordings", json!({"query": "checkout"})),
    ] {
        call(root.path(), &app, tool, args);
    }
    assert!(library.reviews(id).unwrap().is_empty());

    let saved = call(root.path(), &app, "save_review", json!({
        "id": id.to_string(),
        "summary": "Coupon BANANA is rejected at checkout",
        "key_moments": [{"at_ms": 9_000, "note": "coupon entered"}],
    }));
    assert_eq!(saved["isError"], false, "{saved}");
    assert_eq!(saved["structuredContent"]["review_number"], 1);
    let reviews = library.reviews(id).unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].reviewer, "pi");
    assert_eq!(reviews[0].summary, "Coupon BANANA is rejected at checkout");
    assert_eq!(reviews[0].key_moments, vec![KeyMoment { at_ms: 9_000, note: "coupon entered".into() }]);

    let empty = call(root.path(), &app, "save_review", json!({"id": id.to_string(), "summary": "  "}));
    assert_eq!(empty["isError"], true);
    let late = call(root.path(), &app, "save_review", json!({"id": id.to_string(), "summary": "s", "key_moments": [{"at_ms": 99_000, "note": "after the end"}]}));
    assert_eq!(late["isError"], true);
    assert_eq!(library.reviews(id).unwrap().len(), 1);
    assert_eq!(call(root.path(), &app, "get_recording", json!({"id": id.to_string()}))["structuredContent"]["recording"]["review_count"], 1);
}

#[test]
fn a_modern_client_names_itself_per_request() {
    let root = TempRoot::new();
    let (library, id) = demo_library(root.path());
    let app = FakeApp::answering(Ok(true));
    let replies = exchange(root.path(), &app, &[json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {
        "name": "save_review",
        "arguments": {"id": id.to_string(), "summary": "modern review"},
        "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "gentle-shell", "version": "5"},
            "io.modelcontextprotocol/clientCapabilities": {}
        }
    }})]);
    assert_eq!(replies[0]["result"]["isError"], false, "{replies:?}");
    assert_eq!(library.reviews(id).unwrap()[0].reviewer, "gentle-shell");
}

#[test]
fn frame_requests_are_bounded_and_spread_over_the_range() {
    use recorder_mcp::plan_frames;
    assert_eq!(plan_frames(0, 8_000, 4, 30_000).unwrap(), vec![1_000, 3_000, 5_000, 7_000]);
    assert_eq!(plan_frames(10_000, 20_000, 2, 20_000).unwrap(), vec![12_500, 17_500]);
    assert_eq!(
        plan_frames(10_000, 40_000, 2, 20_000).unwrap_err(),
        "`to_ms` 40000 is after the end of the recording (20000 ms)",
        "never silently clamped"
    );
    assert_eq!(plan_frames(0, 30_000, 8, 30_000).unwrap().len(), 8);
    assert_eq!(plan_frames(0, 30_000, 32, 30_000).unwrap().len(), 32);
    assert!(plan_frames(0, 1_000, 0, 30_000).is_err());
    assert!(plan_frames(0, 1_000, 33, 30_000).is_err());
    assert!(plan_frames(5_000, 5_000, 1, 30_000).is_err());
    assert!(plan_frames(30_000, 31_000, 1, 30_000).is_err(), "starts after the end");
}

#[test]
fn an_unreachable_app_fails_closed() {
    let control = recorder_mcp::PipeControl::new(
        format!(r"\\.\pipe\contextclip-test-absent-{}", std::process::id()),
        Some(std::env::temp_dir().join("no-such-contextclip-app.exe")),
    )
    .with_launch_wait(Duration::from_millis(300));
    let answer = control.request(&ControlRequest::RequestRecording { client: "pi".into(), description: "x".into() });
    let error = answer.unwrap_err();
    assert!(error.contains("no-such-contextclip-app.exe"), "{error}");
}

#[test]
fn the_binary_speaks_only_json_rpc_on_stdout() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let root = TempRoot::new();
    let mut command = Command::new(env!("CARGO_BIN_EXE_contextclip-mcp"));
    Command::env(&mut command, "CONTEXTCLIP_LIBRARY", root.path());
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let input = format!("{}\n{}\n{}\n", initialize(), initialized(),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "list_recordings", "arguments": {}}}));
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let lines: Vec<Value> = String::from_utf8(output.stdout).unwrap().lines()
        .map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["result"]["serverInfo"]["name"], "contextclip");
    assert_eq!(lines[1]["result"]["structuredContent"]["recordings"], json!([]));
}

#[test]
fn prompts_list_and_get_expose_self_contained_review_guide() {
    let root = TempRoot::new();
    let (_library, recording_id) = demo_library(root.path());
    let app = FakeApp::answering(Ok(true));
    let replies = exchange(root.path(), &app, &[
        initialize(),
        initialized(),
        json!({"jsonrpc": "2.0", "id": 2, "method": "prompts/list", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "prompts/get", "params": {"name": "review_recording"}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "prompts/get", "params": {"name": "review_recording", "arguments": {"id": format!(" {recording_id} ")}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "prompts/get", "params": {"name": "unknown_prompt"}}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "prompts/get", "params": {"name": "review_recording", "arguments": {"extra": "no"}}}),
        json!({"jsonrpc": "2.0", "id": 7, "method": "prompts/get", "params": {"name": "review_recording", "arguments": {"id": "0123456789ABCDEF0123456789ABCDEF"}}}),
    ]);

    assert_eq!(replies.len(), 7);
    let listed = &replies[1]["result"];
    assert_eq!(listed["resultType"], "complete");
    assert_eq!(listed["prompts"][0]["name"], "review_recording");
    assert_eq!(listed["prompts"][0]["arguments"][0]["name"], "id");
    assert_eq!(listed["prompts"][0]["arguments"][0]["required"], false);
    let (_, body) = skill_parts();
    for (reply, id, target) in [
        (&replies[2], 3, "the latest finalized recording via `get_latest_recording`".to_owned()),
        (&replies[3], 4, format!("recording `{recording_id}` via `get_recording`")),
    ] {
        let mut reply = reply.clone();
        let text = reply["result"]["messages"][0]["content"]["text"].take();
        let text = text.as_str().unwrap().replace("\r\n", "\n");
        let opening = format!("Review {target} following these steps:\n\n");
        assert_eq!(reply, json!({"jsonrpc": "2.0", "id": id, "result": {
            "resultType": "complete", "description": "Guided ContextClip recording review",
            "messages": [{"role": "user", "content": {"type": "text", "text": null}}]
        }}));
        assert!(text.ends_with(&body), "review_recording must append the canonical skill body");
        assert_eq!(&text[..text.len() - body.len()], opening);
    }
    for (reply, id, message) in [
        (&replies[4], 5, "Unknown prompt: unknown_prompt"),
        (&replies[5], 6, "Unknown prompt argument: extra"),
        (&replies[6], 7, "Prompt argument `id` must be 32 lowercase hex characters"),
    ] {
        assert_eq!(*reply, json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": message}}));
    }
    let recording = call(root.path(), &app, "get_recording", json!({"id": recording_id.to_string()}));
    assert_eq!(recording["structuredContent"]["recording"]["review_count"], 0);
    assert!(app.requests.borrow().is_empty());
}

#[test]
fn get_events_requires_approval_validates_before_asking_and_pages_cleanly() {
    use recorder_library::{InputEvent, InputEventKind, InputLog, MouseButtonKind};

    let root = TempRoot::new();
    let (library, id) = demo_library(root.path());
    let mut events = Vec::new();
    for i in 0..250u64 {
        events.push(InputEvent {
            at_ms: i * 100,
            kind: if i % 2 == 0 {
                InputEventKind::Click { button: MouseButtonKind::Left, x: i as u32, y: 100 }
            } else {
                InputEventKind::Key { label: format!("Ctrl+Key{i}"), is_chord: true }
            },
        });
    }
    library.write_events(id, &InputLog { events }).unwrap();

    // Metadata advertises events availability.
    let meta = call(root.path(), &FakeApp::answering(Ok(false)), "get_recording", json!({"id": id.to_string()}));
    assert_eq!(meta["structuredContent"]["recording"]["events"], "available");

    // Bad range fails before asking the user.
    let declined = FakeApp::answering(Ok(false));
    let bad = call(root.path(), &declined, "get_events", json!({"id": id.to_string(), "from_ms": 99_999}));
    assert_eq!(bad["isError"], true);
    assert!(declined.requests.borrow().is_empty());

    // Declined approval discloses nothing.
    let refused = call(root.path(), &declined, "get_events", json!({"id": id.to_string()}));
    assert_eq!(refused["isError"], true);
    assert_eq!(declined.requests.borrow().len(), 1);
    assert!(matches!(
        &declined.requests.borrow()[0],
        ControlRequest::AuthorizeShare { content: recorder_mcp::ShareContent::Events, .. }
    ));

    // Approved paging returns every event in range and clears cursor after the last page.
    let app = FakeApp::answering(Ok(true));
    let mut server = Server::new(root.path(), &app);
    let mut run_call = |args: Value| -> Value {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "get_events", "arguments": args}});
        let mut out = Vec::new();
        server.serve(format!("{line}\n").as_bytes(), &mut out).unwrap();
        let reply: Value = serde_json::from_slice(&out).unwrap();
        serde_json::from_str(&text_of(&reply["result"])).unwrap()
    };
    let mut collected = Vec::new();
    let mut cursor = 0u64;
    for _ in 0..20 {
        let body = run_call(json!({"id": id.to_string(), "from_ms": cursor}));
        for ev in body["events"].as_array().unwrap() {
            collected.push(ev["at_ms"].as_u64().unwrap());
        }
        match body["next_from_ms"].as_u64() {
            Some(next) => cursor = next,
            None => break,
        }
    }
    assert_eq!(collected.len(), 250);
    // Re-reading from 0 after finishing starts cleanly from the beginning (cursor cleared).
    let fresh = run_call(json!({"id": id.to_string(), "from_ms": 0}));
    assert_eq!(fresh["events"][0]["at_ms"], 0);
}

#[test]
fn transcript_tail_past_duration_never_dead_ends_and_save_review_rejects_extra_moment_keys() {
    let root = TempRoot::new();
    let (library, id) = demo_library(root.path()); // duration_ms = 30_000
    library
        .write_transcript(
            id,
            &Transcript {
                language: Some("en".into()),
                segments: vec![
                    TranscriptSegment {
                        start_ms: 0,
                        end_ms: 29_500,
                        source: AudioSource::Microphone,
                        text: "a ".repeat(9_000),
                    },
                    TranscriptSegment {
                        start_ms: 30_000,
                        end_ms: 30_200,
                        source: AudioSource::Microphone,
                        text: "whisper rounding tail".into(),
                    },
                ],
            },
        )
        .unwrap();

    let app = FakeApp::answering(Ok(true));
    let page = call(root.path(), &app, "get_transcript", json!({"id": id.to_string()}));
    let body: Value = serde_json::from_str(&text_of(&page)).unwrap();
    assert_eq!(body["next_from_ms"], Value::Null, "segment starting at duration_ms must not yield an uncallable next_from_ms");

    let bad_review = call(
        root.path(),
        &app,
        "save_review",
        json!({"id": id.to_string(), "summary": "ok", "key_moments": [{"at_ms": 1000, "note": "hi", "extra": 1}]}),
    );
    assert_eq!(bad_review["isError"], true);
    assert!(text_of(&bad_review).contains("unknown field `extra`"));
}

#[test]
fn audio_only_recording_reports_audio_media_serves_get_audio_and_refuses_video_tools() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let pkg = library
        .create_recording(NewRecording {
            title: "Voice note".into(),
            source: "audio only (microphone + system)".into(),
            audio: vec![AudioSource::Microphone, AudioSource::System],
        })
        .unwrap();
    std::fs::write(pkg.narration(), b"RIFF....WAVE").unwrap();
    std::fs::write(pkg.system_audio(), b"RIFF....WAVE").unwrap();
    library
        .finalize(
            pkg.id(),
            Finalization {
                duration: Duration::from_secs(12),
                encoder: "audio-only (wav)".into(),
                frames_written: 0,
                frames_dropped: 0,
            },
        )
        .unwrap();
    let id = pkg.id().to_string();

    let meta = call(root.path(), &FakeApp::answering(Ok(false)), "get_recording", json!({"id": id}));
    assert_eq!(meta["structuredContent"]["recording"]["media"], "audio");
    assert_eq!(meta["structuredContent"]["recording"]["audio_files"], json!(["narration.wav", "system.wav"]));

    // Video tools fail before asking approval on audio-only recordings.
    let declined = FakeApp::answering(Ok(false));
    let no_vid = call(root.path(), &declined, "get_video", json!({"id": id}));
    assert_eq!(no_vid["isError"], true);
    assert!(text_of(&no_vid).contains("audio-only"));
    let no_frames = call(root.path(), &declined, "get_frames", json!({"id": id, "from_ms": 0, "to_ms": 5000}));
    assert_eq!(no_frames["isError"], true);
    assert!(text_of(&no_frames).contains("audio-only"));
    assert!(declined.requests.borrow().is_empty(), "video tools must fail before approval");

    // get_audio requires approval and returns resource_link for narration.wav / system.wav.
    let refused = call(root.path(), &declined, "get_audio", json!({"id": id}));
    assert_eq!(refused["isError"], true);
    assert!(matches!(
        &declined.requests.borrow()[0],
        ControlRequest::AuthorizeShare { content: recorder_mcp::ShareContent::Audio, .. }
    ));

    let approved = FakeApp::answering(Ok(true));
    let mic = call(root.path(), &approved, "get_audio", json!({"id": id}));
    let link = mic["content"].as_array().unwrap().iter().find(|c| c["type"] == "resource_link").unwrap();
    assert_eq!(link["name"], "narration.wav");
    assert_eq!(link["mimeType"], "audio/wav");

    let sys = call(root.path(), &approved, "get_audio", json!({"id": id, "track": "system"}));
    let sys_link = sys["content"].as_array().unwrap().iter().find(|c| c["type"] == "resource_link").unwrap();
    assert_eq!(sys_link["name"], "system.wav");
    assert_eq!(sys_link["mimeType"], "audio/wav");
}

#[test]
fn missing_video_file_on_video_recording_is_not_mislabeled_as_audio_only() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let pkg = library
        .create_recording(NewRecording {
            title: "Missing mp4".into(),
            source: "monitor \"Monitor 1\" (1920x1080)".into(),
            audio: vec![AudioSource::Microphone],
        })
        .unwrap();
    library
        .finalize(
            pkg.id(),
            Finalization {
                duration: Duration::from_secs(5),
                encoder: "hardware: Quick Sync".into(),
                frames_written: 150,
                frames_dropped: 0,
            },
        )
        .unwrap();
    let id = pkg.id().to_string();

    let app = FakeApp::answering(Ok(true));
    let meta = call(root.path(), &app, "get_recording", json!({"id": id}));
    assert_eq!(meta["structuredContent"]["recording"]["media"], "video");

    let vid = call(root.path(), &app, "get_video", json!({"id": id}));
    assert_eq!(vid["isError"], true);
    assert_eq!(text_of(&vid), format!("Recording {id} has no video file."));

    let frames = call(root.path(), &app, "get_frames", json!({"id": id, "from_ms": 0, "to_ms": 2000}));
    assert_eq!(frames["isError"], true);
    assert_eq!(text_of(&frames), format!("Recording {id} has no video file."));
    assert!(app.requests.borrow().is_empty());
}

#[test]
fn get_frames_rejects_invalid_format_before_approval_and_advertises_format_schema() {
    let root = TempRoot::new();
    let (_library, id) = demo_library(root.path());
    std::fs::write(recorder_library::RecordingPackage::new(root.path(), id).video(), b"mp4").unwrap();
    let app = FakeApp::answering(Ok(true));

    // Schema advertises optional format enum ["png", "jpeg"].
    let replies = exchange(root.path(), &app, &[
        initialize(),
        initialized(),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    ]);
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    let get_frames_tool = tools.iter().find(|t| t["name"] == "get_frames").unwrap();
    assert_eq!(
        get_frames_tool["inputSchema"]["properties"]["format"]["enum"],
        json!(["png", "jpeg"])
    );

    // Invalid format string or non-string is rejected before asking the user.
    for bad in [Value::Null, json!("bmp"), json!("PNG"), json!(123)] {
        let res = call(
            root.path(),
            &app,
            "get_frames",
            json!({"id": id.to_string(), "from_ms": 0, "to_ms": 5_000, "count": 1, "format": bad}),
        );
        assert_eq!(res["isError"], true, "format={bad}: {res}");
        assert_eq!(text_of(&res), "`format` must be \"png\" or \"jpeg\"");
    }
    assert!(app.requests.borrow().is_empty(), "invalid format must fail before approval");
}

#[cfg(windows)]
fn write_tiny_mp4(path: &Path) {
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows::core::HSTRING;

    let (width, height, fps) = (320u32, 180u32, 30u32);
    let pack = |hi: u32, lo: u32| (u64::from(hi) << 32) | u64::from(lo);
    unsafe {
        let com = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        let sink = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, None).unwrap();
        let make_type = |subtype: &windows::core::GUID| {
            let mt = MFCreateMediaType().unwrap();
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
            mt.SetGUID(&MF_MT_SUBTYPE, subtype).unwrap();
            mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).unwrap();
            mt.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height)).unwrap();
            mt.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).unwrap();
            mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).unwrap();
            mt
        };
        let out_type = make_type(&MFVideoFormat_H264);
        out_type.SetUINT32(&MF_MT_AVG_BITRATE, 1_000_000).unwrap();
        let stream = sink.AddStream(&out_type).unwrap();
        let in_type = make_type(&MFVideoFormat_RGB32);
        in_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4).unwrap();
        sink.SetInputMediaType(stream, &in_type, None).unwrap();
        sink.BeginWriting().unwrap();

        let len = (width * height * 4) as usize;
        for frame in 0..30u32 {
            let mut bgra = vec![0u8; len];
            for (i, px) in bgra.chunks_exact_mut(4).enumerate() {
                let (x, y) = ((i % width as usize) as u32, (i / width as usize) as u32);
                px.copy_from_slice(&[(x + frame * 7) as u8, (y + frame * 3) as u8, (frame * 8) as u8, 255]);
            }
            let buffer = MFCreateMemoryBuffer(len as u32).unwrap();
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None).unwrap();
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), data, len);
            buffer.Unlock().unwrap();
            buffer.SetCurrentLength(len as u32).unwrap();
            let sample = MFCreateSample().unwrap();
            sample.AddBuffer(&buffer).unwrap();
            sample.SetSampleTime(i64::from(frame) * 10_000_000 / i64::from(fps)).unwrap();
            sample.SetSampleDuration(10_000_000 / i64::from(fps)).unwrap();
            sink.WriteSample(stream, &sample).unwrap();
        }
        sink.Finalize().unwrap();
        drop(sink);
        let _ = MFShutdown();
        if com.is_ok() {
            CoUninitialize();
        }
    }
}

#[cfg(windows)]
fn decode_base64(input: &str) -> Vec<u8> {
    let val = |b: u8| -> u8 {
        match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("invalid base64 byte: {b}"),
        }
    };
    let bytes = input.as_bytes();
    assert_eq!(bytes.len() % 4, 0);
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks_exact(4) {
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        let n = (u32::from(val(chunk[0])) << 18)
            | (u32::from(val(chunk[1])) << 12)
            | if pad < 2 { u32::from(val(chunk[2])) << 6 } else { 0 }
            | if pad < 1 { u32::from(val(chunk[3])) } else { 0 };
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    out
}

#[cfg(windows)]
#[test]
fn get_frames_defaults_to_jpeg_and_returns_png_when_requested() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let pkg = library
        .create_recording(NewRecording {
            title: "Format test".into(),
            source: "Monitor 1".into(),
            audio: vec![],
        })
        .unwrap();
    write_tiny_mp4(&pkg.video());
    library
        .finalize(
            pkg.id(),
            Finalization {
                duration: Duration::from_secs(1),
                encoder: "test".into(),
                frames_written: 30,
                frames_dropped: 0,
            },
        )
        .unwrap();
    let id = pkg.id().to_string();
    let app = FakeApp::answering(Ok(true));

    // Default (omitting `format` and `detail`) is low-quality JPEG.
    let default_res = call(
        root.path(),
        &app,
        "get_frames",
        json!({"id": id, "from_ms": 0, "to_ms": 1_000, "count": 2}),
    );
    assert_eq!(default_res["isError"], false, "{default_res}");
    let default_imgs: Vec<&Value> = default_res["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["type"] == "image")
        .collect();
    assert_eq!(default_imgs.len(), 2);
    let mut jpeg_bytes = 0usize;
    for img in &default_imgs {
        assert_eq!(img["mimeType"], "image/jpeg");
        let raw = decode_base64(img["data"].as_str().unwrap());
        assert!(raw.starts_with(&[0xFF, 0xD8, 0xFF]));
        jpeg_bytes += raw.len();
    }

    // Explicit `format: "jpeg"` matches the default JPEG contract.
    let jpeg_res = call(
        root.path(),
        &app,
        "get_frames",
        json!({"id": id, "from_ms": 0, "to_ms": 1_000, "count": 2, "format": "jpeg"}),
    );
    assert_eq!(jpeg_res["isError"], false, "{jpeg_res}");
    let jpeg_imgs: Vec<&Value> = jpeg_res["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["type"] == "image")
        .collect();
    assert_eq!(jpeg_imgs.len(), 2);
    for img in &jpeg_imgs {
        assert_eq!(img["mimeType"], "image/jpeg");
        let raw = decode_base64(img["data"].as_str().unwrap());
        assert!(raw.starts_with(&[0xFF, 0xD8, 0xFF]));
    }

    // Explicit `format: "png"` succeeds with image/png (up to 8 frames).
    let explicit_png = call(
        root.path(),
        &app,
        "get_frames",
        json!({"id": id, "from_ms": 0, "to_ms": 1_000, "count": 2, "format": "png"}),
    );
    assert_eq!(explicit_png["isError"], false, "{explicit_png}");
    let png_imgs: Vec<&Value> = explicit_png["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["type"] == "image")
        .collect();
    assert_eq!(png_imgs.len(), 2);
    let mut png_bytes = 0usize;
    for img in &png_imgs {
        assert_eq!(img["mimeType"], "image/png");
        let raw = decode_base64(img["data"].as_str().unwrap());
        assert!(raw.starts_with(b"\x89PNG\r\n\x1a\n"));
        png_bytes += raw.len();
    }
    assert!(
        jpeg_bytes < png_bytes,
        "expected JPEG ({jpeg_bytes} bytes) smaller than PNG ({png_bytes} bytes)"
    );

    // `detail: "high"` returns PNG and caps the count at 8.
    let high = call(
        root.path(),
        &app,
        "get_frames",
        json!({"id": id, "from_ms": 0, "to_ms": 1_000, "count": 1, "detail": "high"}),
    );
    assert_eq!(high["isError"], false, "{high}");
    let img = high["content"].as_array().unwrap().iter().find(|c| c["type"] == "image").unwrap();
    assert_eq!(img["mimeType"], "image/png");
    let too_many = call(
        root.path(),
        &app,
        "get_frames",
        json!({"id": id, "from_ms": 0, "to_ms": 1_000, "count": 9, "detail": "high"}),
    );
    assert_eq!(too_many["isError"], true);
    assert_eq!(text_of(&too_many), "`count` must be from 1 to 8 with `detail: \"high\"`");
}

#[test]
#[ignore = "needs CONTEXTCLIP_SAMPLE_MP4 pointing at a real MP4"]
fn extracts_png_frames_from_a_real_mp4() {
    let path = std::env::var_os("CONTEXTCLIP_SAMPLE_MP4").expect("set CONTEXTCLIP_SAMPLE_MP4");
    let frames = recorder_mcp::extract_frames(Path::new(&path), &[0, 500]).unwrap();
    assert_eq!(frames.len(), 2);
    for png in frames {
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let width = u32::from_be_bytes(png[16..20].try_into().unwrap());
        assert!(width > 0 && width <= recorder_mcp::MAX_FRAME_WIDTH, "{width}");
    }
}
