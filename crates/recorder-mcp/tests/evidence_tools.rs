//! Evidence delivery through the public JSON-RPC loop.

use recorder_library::{
    Finalization, KeyframeReason, Library, NewKeyframe, NewKeyframes, NewOverviewPage,
    NewRecording, RecordingId,
};
use recorder_mcp::{AppControl, ControlRequest, Server, ShareContent};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "recorder-mcp-evidence-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture() -> (TempRoot, RecordingId) {
    let root = TempRoot::new();
    let library = Library::open(&root.0).unwrap();
    let package = library.create_recording(NewRecording {
        title: "Demo".into(),
        source: "screen".into(),
        audio: vec![],
    }).unwrap();
    let id = package.id();
    std::fs::write(package.video(), b"unused video").unwrap();
    library.finalize(id, Finalization {
        duration: Duration::from_secs(8),
        encoder: "test".into(),
        frames_written: 240,
        frames_dropped: 0,
    }).unwrap();
    let frames = (1..=17).map(|n| NewKeyframe {
        media_time_ms: n * 350 + 23,
        reasons: vec![KeyframeReason::Click],
        width: 768,
        height: 432,
        jpeg: vec![255, 216, 255, n as u8],
    }).collect();
    library.write_keyframes(id, &NewKeyframes {
        frames,
        dropped_near_duplicates: 3,
        pages: vec![
            NewOverviewPage { keyframes: (1..=16).collect(), from_ms: 373, to_ms: 5973, jpeg: vec![255, 216, 255, 41] },
            NewOverviewPage { keyframes: vec![17], from_ms: 5973, to_ms: 8000, jpeg: vec![255, 216, 255, 42] },
        ],
    }).unwrap();
    (root, id)
}

struct Approvals {
    answers: RefCell<std::vec::IntoIter<bool>>,
    requests: RefCell<Vec<ControlRequest>>,
}

impl Approvals {
    fn new(answers: Vec<bool>) -> Self {
        Self { answers: RefCell::new(answers.into_iter()), requests: RefCell::default() }
    }
}

impl AppControl for Approvals {
    fn request(&self, request: &ControlRequest) -> Result<bool, String> {
        self.requests.borrow_mut().push(request.clone());
        Ok(self.answers.borrow_mut().next().expect("unexpected approval prompt"))
    }
}

fn calls(root: &Path, app: &Approvals, cases: &[(&str, Value)]) -> Vec<Value> {
    let mut input = String::new();
    for (id, (name, args)) in cases.iter().enumerate() {
        let method = if *name == "" { "tools/list" } else { "tools/call" };
        input.push_str(&format!("{}\n", json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": {
                "name": name, "arguments": args,
                "_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}
            }
        })));
    }
    let mut output = Vec::new();
    Server::new(root, app).serve(input.as_bytes(), &mut output).unwrap();
    let replies: Vec<Value> = String::from_utf8(output).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(replies.len(), cases.len());
    replies.into_iter().enumerate().map(|(i, reply)| {
        assert_eq!(reply["id"], i);
        assert!(reply.get("error").is_none(), "{reply}");
        reply["result"].clone()
    }).collect()
}

fn approval(id: RecordingId, detail: &str) -> ControlRequest {
    ControlRequest::AuthorizeShare {
        client: "unknown client".into(),
        recording_id: id.to_string(),
        recording_title: "Demo".into(),
        content: ShareContent::Frames,
        detail: detail.into(),
    }
}

fn error(message: &str) -> Value {
    json!({"resultType": "complete", "content": [{"type": "text", "text": message}], "isError": true})
}

#[test]
fn overview_pages_are_jpeg_with_indexed_times_and_one_approval_each() {
    let (root, id) = fixture();
    let app = Approvals::new(vec![true, false, true]);
    let before = Library::open(&root.0).unwrap().get(id).unwrap().metadata;
    let replies = calls(&root.0, &app, &[
        ("get_overview", json!({"id": id})),
        ("get_overview", json!({"id": id, "page": 2})),
        ("get_overview", json!({"id": id, "page": 2})),
    ]);
    for (i, page, from, to, end, data) in [(0, 1, 373, 5973, 16, "/9j/KQ=="), (2, 2, 5973, 8000, 17, "/9j/Kg==")] {
        let start = if page == 1 { 1 } else { 17 };
        let keyframes: Vec<_> = (start..=end).map(|n| json!({"number": n, "media_time_ms": n * 350 + 23, "reasons": ["click"]})).collect();
        let meta = json!({"page": page, "pages": 2, "from_ms": from, "to_ms": to, "keyframes": keyframes, "dropped_near_duplicates": 3});
        assert_eq!(replies[i], json!({
            "resultType": "complete", "isError": false, "structuredContent": meta,
            "content": [{"type": "text", "text": meta.to_string()}, {"type": "image", "data": data, "mimeType": "image/jpeg"}]
        }));
    }
    assert_eq!(replies[1], error("The user declined to share the overview page 2 of \"Demo\". Nothing was disclosed."));
    assert_eq!(*app.requests.borrow(), [
        approval(id, "overview page 1 of \"Demo\""),
        approval(id, "overview page 2 of \"Demo\""),
        approval(id, "overview page 2 of \"Demo\""),
    ]);
    assert_eq!(Library::open(&root.0).unwrap().get(id).unwrap().metadata, before);
}

#[test]
fn invalid_pages_and_frame_counts_fail_without_asking() {
    let (root, id) = fixture();
    let app = Approvals::new(vec![]);
    let replies = calls(&root.0, &app, &[
        ("get_overview", json!({"id": id, "page": 0})),
        ("get_overview", json!({"id": id, "page": 3})),
        ("get_frames", json!({"id": id, "from_ms": 0, "to_ms": 8000, "count": 33})),
        ("get_frames", json!({"id": id, "from_ms": 0, "to_ms": 8000, "count": 9, "detail": "high"})),
    ]);
    assert_eq!(replies, [
        error("`page` must be a positive integer"),
        error("Overview page 3 is unavailable for this recording."),
        error("`count` must be from 1 to 32"),
        error("`count` must be from 1 to 8 with `detail: \"high\"`"),
    ]);
    assert!(app.requests.borrow().is_empty());
}

#[test]
fn indexed_frames_use_the_requested_range_and_report_extraction_drops() {
    let (root, id) = fixture();
    let app = Approvals::new(vec![false, true]);
    let args = json!({"id": id, "from_ms": 500, "to_ms": 1100, "count": 32});
    let replies = calls(&root.0, &app, &[("get_frames", args.clone()), ("get_frames", args)]);
    let scope = "32 frame(s) between 00:00.500 and 00:01.100 of \"Demo\"";
    assert_eq!(replies[0], error(&format!("The user declined to share the {scope}. Nothing was disclosed.")));
    assert_eq!(replies[1], json!({
        "resultType": "complete", "isError": false,
        "structuredContent": {"media_times_ms": [723, 1073], "dropped_near_duplicates": 3},
        "content": [
            {"type": "text", "text": "Frame at 00:00.723 (723 ms)"},
            {"type": "image", "data": "/9j/Ag==", "mimeType": "image/jpeg"},
            {"type": "text", "text": "Frame at 00:01.073 (1073 ms)"},
            {"type": "image", "data": "/9j/Aw==", "mimeType": "image/jpeg"},
            {"type": "text", "text": "Near-duplicates dropped during recording-wide key-frame extraction: 3."}
        ]
    }));
    assert_eq!(*app.requests.borrow(), [approval(id, scope), approval(id, scope)]);
}
