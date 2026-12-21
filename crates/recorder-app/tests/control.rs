//! The app side of the MCP control channel, driven through its public
//! protocol functions with a fake decision provider (no dialogs, no pipe).

use std::io::Cursor;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use recorder_app::control::{
    CaptureResult, Decider, Decision, MAX_REQUEST_BYTES, OneAtATime, PruneResult, Question, RecordingMode,
    RecordingRequest, handle_line, serve,
};

const ID: &str = "0123456789abcdef0123456789abcdef";

/// Answers every question with a fixed decision and remembers what it was asked.
struct Fake {
    decision: Decision,
    asked: Mutex<Vec<Question>>,
}

impl Fake {
    fn new(decision: Decision) -> Self {
        Self { decision, asked: Mutex::new(Vec::new()) }
    }

    fn asked(&self) -> Vec<Question> {
        self.asked.lock().unwrap().clone()
    }
}

impl Decider for Fake {
    fn decide(&self, question: &Question) -> Decision {
        self.asked.lock().unwrap().push(question.clone());
        self.decision.clone()
    }
}

fn share_line() -> String {
    format!(
        r#"{{"id":"4242-1","type":"authorize_share","client":"pi","recording_id":"{ID}","recording_title":"Checkout bug","content":"transcript","detail":"transcript of \"Checkout bug\" from 00:00.000 to the end"}}"#
    )
}

const RECORDING_LINE: &str =
    r#"{"id":"4242-2","type":"request_recording","client":"pi","description":"the checkout bug"}"#;

fn reply(line: &str, decider: &dyn Decider) -> String {
    handle_line(line.as_bytes(), decider).to_line()
}

#[test]
fn annotated_start_can_be_declined_without_issuing_a_session() {
    let fake = Fake::new(Decision::Declined);
    let line = r#"{"id":7,"type":"request_annotated_capture","kind":"screenshot","client":"pi","description":"label the checkout"}"#;
    assert_eq!(reply(line, &fake), "{\"id\":7,\"approved\":false}\n");
    assert_eq!(fake.asked().len(), 1);
}

#[test]
fn approved_annotated_finish_returns_only_the_saved_media_key() {
    let fake = Fake::new(Decision::Capture(CaptureResult::Finished {
        recording_id: ID.parse().unwrap(), screenshot_number: Some(1),
    }));
    let request = r#"{"id":7,"type":"finish_annotated_capture","session_id":"abcdef0123456789abcdef0123456789"}"#;
    assert_eq!(reply(request, &fake), format!(
        "{{\"id\":7,\"approved\":true,\"result\":{{\"recording_id\":\"{ID}\",\"screenshot_number\":1}}}}\n"
    ));
    assert_eq!(fake.asked().len(), 1);
}

#[test]
fn invalid_annotated_commands_do_not_reach_the_app() {
    let fake = Fake::new(Decision::Approved);
    for input in [
        r#"{"id":7,"type":"request_annotated_capture","kind":"video","client":"pi","description":"review","approved":true}"#.to_owned(),
        r#"{"id":7,"type":"request_annotated_capture","kind":"video","client":"pi","description":"review","unattended_annotated_capture":true}"#.to_owned(),
        r#"{"id":7,"type":"finish_annotated_capture","session_id":"not-an-id"}"#.to_owned(),
        format!(r#"{{"id":7,"type":"add_capture_annotation","session_id":"{ID}","annotation":{{"kind":"arrow","from":[0,0],"to":[1001,500]}}}}"#),
        format!(r#"{{"id":7,"type":"finish_annotated_capture","session_id":"{ID}","session_id":"{ID}"}}"#),
    ] {
        let response: serde_json::Value = serde_json::from_str(&reply(&input, &fake)).unwrap();
        assert_eq!(response["id"], 7);
        assert_eq!(response["approved"], false);
        assert!(response["error"].is_string());
        assert!(response.get("result").is_none());
    }
    assert!(fake.asked().is_empty());
}

#[test]
fn prune_request_only_asks_when_the_payload_has_no_caller_policy_scope_or_approval() {
    let line = r#"{"id":7,"type":"request_prune"}"#;
    let fake = Fake::new(Decision::Declined);
    assert_eq!(reply(line, &fake), "{\"id\":7,\"approved\":false}\n");
    assert_eq!(fake.asked(), [Question::Prune]);
    let counts = Fake::new(Decision::Pruned(PruneResult { removed: 1, skipped: 2, failed: 3 }));
    assert_eq!(
        reply(line, &counts),
        "{\"id\":7,\"approved\":true,\"prune\":{\"removed\":1,\"skipped\":2,\"failed\":3}}\n"
    );
    for extra in [
        r#""id":7"#,
        r#""type":"request_prune""#,
        r#""root":"unrelated""#,
        r#""paths":["elsewhere"]"#,
        r#""retention_days":1"#,
        r#""approved":true"#,
        r#""ids":["some-id"]"#,
    ] {
        let fake = Fake::new(Decision::Approved);
        let line = format!("{{\"id\":7,\"type\":\"request_prune\",{extra}}}");
        assert_eq!(
            reply(&line, &fake),
            "{\"id\":7,\"approved\":false,\"error\":\"malformed request: request_prune accepts only id and type\"}\n"
        );
        assert!(fake.asked().is_empty());
    }
}

#[test]
fn legacy_share_requests_are_acknowledged_without_asking_for_all_media_kinds() {
    let fake = Fake::new(Decision::Declined);
    for kind in ["transcript", "events", "screenshot", "frames", "video", "audio"] {
        let mut line: serde_json::Value = serde_json::from_str(&share_line()).unwrap();
        line["content"] = kind.into();
        assert_eq!(reply(&line.to_string(), &fake), "{\"id\":\"4242-1\",\"approved\":true}\n");
        assert!(fake.asked().is_empty(), "{kind}");
    }
}

#[test]
fn recording_request_asks_with_the_client_description() {
    let fake = Fake::new(Decision::Approved);

    assert_eq!(reply(RECORDING_LINE, &fake), "{\"id\":\"4242-2\",\"approved\":true}\n");
    assert_eq!(
        fake.asked(),
        vec![Question::Recording(RecordingRequest {
            client: "pi".into(),
            description: "the checkout bug".into(),
            mode: RecordingMode::Selected,
        })]
    );
}

#[test]
fn recording_request_accepts_optional_audio_only_modes_and_rejects_unknown_mode() {
    let fake = Fake::new(Decision::Approved);
    let line = r#"{"id":"m-1","type":"request_recording","client":"pi","description":"voice note","mode":"audio_mic"}"#;
    assert_eq!(reply(line, &fake), "{\"id\":\"m-1\",\"approved\":true}\n");
    assert_eq!(
        fake.asked(),
        vec![Question::Recording(RecordingRequest {
            client: "pi".into(),
            description: "voice note".into(),
            mode: RecordingMode::AudioMic,
        })]
    );

    let bad_fake = Fake::new(Decision::Approved);
    let bad = r#"{"id":"m-2","type":"request_recording","client":"pi","description":"x","mode":"webcam"}"#;
    assert_eq!(
        reply(bad, &bad_fake),
        "{\"id\":\"m-2\",\"approved\":false,\"error\":\"malformed request: `mode` must be selected, setup, audio_mic, audio_mic_and_system or audio_system\"}\n"
    );
    assert!(bad_fake.asked().is_empty());
}

#[test]
fn capture_setup_uses_the_local_decision_on_the_control_channel() {
    let line = b"{\"id\":\"setup\",\"type\":\"request_recording\",\"client\":\"pi\",\"description\":\"demo\",\"mode\":\"setup\"}\n";
    for (decision, expected) in [
        (Decision::Approved, "{\"id\":\"setup\",\"approved\":true}\n"),
        (Decision::Declined, "{\"id\":\"setup\",\"approved\":false}\n"),
        (Decision::TimedOut, "{\"id\":\"setup\",\"approved\":false}\n"),
        (
            Decision::Failed("capture did not start".into()),
            "{\"id\":\"setup\",\"approved\":false,\"error\":\"capture did not start\"}\n",
        ),
    ] {
        let fake = Fake::new(decision);
        let mut written = Vec::new();
        serve(Cursor::new(line), &mut written, &fake).unwrap();
        assert_eq!(String::from_utf8(written).unwrap(), expected);
        assert!(matches!(fake.asked().as_slice(), [Question::Recording(request)]
            if request.client == "pi" && request.description == "demo" && request.mode == RecordingMode::Setup));
    }
}

#[test]
fn legacy_setup_fields_do_not_affect_recording_requests_or_replies() {
    let fake = Fake::new(Decision::Approved);
    let line = r#"{"id":"setup","type":"request_recording","client":"pi","description":"demo","mode":"setup","quality":"720p","live_transcription":true}"#;
    assert_eq!(reply(line, &fake), "{\"id\":\"setup\",\"approved\":true}\n");
    assert!(matches!(fake.asked().as_slice(), [Question::Recording(request)]
        if request.client == "pi" && request.description == "demo" && request.mode == RecordingMode::Setup));
}

#[test]
fn recording_that_could_not_start_is_refused_with_the_reason() {
    let fake = Fake::new(Decision::Failed("no recording source is selected".into()));

    assert_eq!(
        reply(RECORDING_LINE, &fake),
        "{\"id\":\"4242-2\",\"approved\":false,\"error\":\"no recording source is selected\"}\n"
    );
}

#[test]
fn numeric_ids_are_echoed_unchanged() {
    let fake = Fake::new(Decision::Declined);
    let line = r#"{"id":7,"type":"request_recording","client":"pi","description":"x"}"#;

    assert_eq!(reply(line, &fake), "{\"id\":7,\"approved\":false}\n");
}

#[test]
fn invalid_requests_get_an_error_and_never_reach_the_user() {
    let share = |field: &str, value: &str| {
        let mut request: serde_json::Value = serde_json::from_str(&share_line()).unwrap();
        request[field] = serde_json::Value::String(value.into());
        request.to_string()
    };
    let cases: Vec<(String, &str)> = vec![
        ("not json".into(), "{\"id\":null,\"approved\":false,\"error\":\"malformed request: not a JSON object\"}\n"),
        ("[1,2]".into(), "{\"id\":null,\"approved\":false,\"error\":\"malformed request: not a JSON object\"}\n"),
        (
            r#"{"type":"request_recording","client":"pi","description":"x"}"#.into(),
            "{\"id\":null,\"approved\":false,\"error\":\"malformed request: `id` must be a string or a number\"}\n",
        ),
        (
            r#"{"id":"a","type":"delete_everything","client":"pi"}"#.into(),
            "{\"id\":\"a\",\"approved\":false,\"error\":\"malformed request: unknown type\"}\n",
        ),
        (
            r#"{"id":"a","type":"request_recording","client":"pi"}"#.into(),
            "{\"id\":\"a\",\"approved\":false,\"error\":\"malformed request: `description` is required\"}\n",
        ),
        (
            r#"{"id":"a","type":"request_recording","client":"  ","description":"x"}"#.into(),
            "{\"id\":\"a\",\"approved\":false,\"error\":\"malformed request: `client` is required\"}\n",
        ),
        (
            share("recording_id", "../../secrets"),
            "{\"id\":\"4242-1\",\"approved\":false,\"error\":\"malformed request: `recording_id` must be 32 lowercase hexadecimal characters\"}\n",
        ),
        (
            share("content", "passwords"),
            "{\"id\":\"4242-1\",\"approved\":false,\"error\":\"malformed request: `content` must be transcript, events, screenshot, frames, video or audio\"}\n",
        ),
        (
            share("detail", &"x".repeat(1_001)),
            "{\"id\":\"4242-1\",\"approved\":false,\"error\":\"malformed request: `detail` is longer than 1000 characters\"}\n",
        ),
    ];
    for (line, expected) in cases {
        let fake = Fake::new(Decision::Approved);
        assert_eq!(reply(&line, &fake), expected, "for {line}");
        assert!(fake.asked().is_empty(), "{line} reached the user");
    }
}

#[test]
fn serve_answers_one_line_per_connection() {
    let fake = Fake::new(Decision::Declined);
    let mut written = Vec::new();

    serve(Cursor::new(format!("{RECORDING_LINE}\n{RECORDING_LINE}\n")), &mut written, &fake).unwrap();

    assert_eq!(String::from_utf8(written).unwrap(), "{\"id\":\"4242-2\",\"approved\":false}\n");
    assert_eq!(fake.asked().len(), 1);
}

#[test]
fn oversized_lines_are_refused_without_reading_them_whole() {
    let fake = Fake::new(Decision::Approved);
    let mut line = format!(r#"{{"id":"big","type":"request_recording","client":"pi","description":""#);
    line.push_str(&"x".repeat(MAX_REQUEST_BYTES));
    line.push_str("\"}\n");
    let mut written = Vec::new();

    serve(Cursor::new(line), &mut written, &fake).unwrap();

    assert_eq!(
        String::from_utf8(written).unwrap(),
        "{\"id\":null,\"approved\":false,\"error\":\"request longer than 65536 bytes\"}\n"
    );
    assert!(fake.asked().is_empty());
}

#[test]
fn a_line_of_exactly_the_cap_is_accepted() {
    let fake = Fake::new(Decision::Declined);
    let head = r#"{"id":"edge","type":"request_recording","client":"pi","description":"x"}"#;
    let line = format!("{head}{}\n", " ".repeat(MAX_REQUEST_BYTES - head.len()));
    let mut written = Vec::new();

    serve(Cursor::new(line), &mut written, &fake).unwrap();

    assert_eq!(String::from_utf8(written).unwrap(), "{\"id\":\"edge\",\"approved\":false}\n");
}

#[test]
fn invalid_utf8_is_an_error_not_a_panic() {
    let fake = Fake::new(Decision::Approved);
    let mut written = Vec::new();

    serve(Cursor::new(b"{\"id\":\"\xff\"}\n".to_vec()), &mut written, &fake).unwrap();

    assert_eq!(
        String::from_utf8(written).unwrap(),
        "{\"id\":null,\"approved\":false,\"error\":\"malformed request: not a JSON object\"}\n"
    );
    assert!(fake.asked().is_empty());
}

#[test]
fn recording_request_accepts_all_modes_and_rejects_invalid_types_and_casing() {
    for (json_mode, expected) in [
        ("null", RecordingMode::Selected),
        ("\"selected\"", RecordingMode::Selected),
        ("\"audio_mic\"", RecordingMode::AudioMic),
        ("\"audio_mic_and_system\"", RecordingMode::AudioMicAndSystem),
        ("\"audio_system\"", RecordingMode::AudioSystem),
    ] {
        let fake = Fake::new(Decision::Approved);
        let line = format!(r#"{{"id":"ok","type":"request_recording","client":"pi","description":"d","mode":{json_mode}}}"#);
        assert_eq!(reply(&line, &fake), "{\"id\":\"ok\",\"approved\":true}\n");
        assert_eq!(
            fake.asked(),
            vec![Question::Recording(RecordingRequest { client: "pi".into(), description: "d".into(), mode: expected })]
        );
    }
    for bad in ["\"\"", "\"Setup\"", "\"AUDIO_MIC\"", "\"webcam\"", "123", "true", "{}", "[]"] {
        let fake = Fake::new(Decision::Approved);
        let line = format!(r#"{{"id":"bad","type":"request_recording","client":"pi","description":"d","mode":{bad}}}"#);
        assert_eq!(
            reply(&line, &fake),
            "{\"id\":\"bad\",\"approved\":false,\"error\":\"malformed request: `mode` must be selected, setup, audio_mic, audio_mic_and_system or audio_system\"}\n"
        );
        assert!(fake.asked().is_empty(), "invalid mode {bad} must not reach decider");
    }
}

/// Blocks inside `decide` until released, to hold a dialog "open".
struct Blocking {
    entered: Mutex<mpsc::Sender<()>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl Decider for Blocking {
    fn decide(&self, _question: &Question) -> Decision {
        self.entered.lock().unwrap().send(()).unwrap();
        self.release.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
        Decision::Approved
    }
}

#[test]
fn requests_while_a_dialog_is_open_are_declined_not_queued() {
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let gate =
        Arc::new(OneAtATime::new(Blocking { entered: Mutex::new(entered_tx), release: Mutex::new(release_rx) }));
    let first = {
        let gate = Arc::clone(&gate);
        std::thread::spawn(move || reply(RECORDING_LINE, &*gate))
    };
    entered.recv_timeout(Duration::from_secs(10)).unwrap();

    assert_eq!(
        reply(r#"{"id":"prune","type":"request_prune"}"#, &*gate),
        "{\"id\":\"prune\",\"approved\":false,\"error\":\"another confirmation is already open in the app\"}\n"
    );
    assert_eq!(reply(&share_line(), &*gate), "{\"id\":\"4242-1\",\"approved\":true}\n");

    release.send(()).unwrap();
    assert_eq!(first.join().unwrap(), "{\"id\":\"4242-2\",\"approved\":true}\n");
    // The gate is free again once the first dialog closed.
    release.send(()).unwrap();
    let again = std::thread::spawn({
        let gate = Arc::clone(&gate);
        move || reply(RECORDING_LINE, &*gate)
    });
    entered.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(again.join().unwrap(), "{\"id\":\"4242-2\",\"approved\":true}\n");
}

#[test]
fn unterminated_eof_without_newline_never_reaches_the_user() {
    let fake = Fake::new(Decision::Approved);
    let mut written = Vec::new();

    serve(Cursor::new(RECORDING_LINE.as_bytes()), &mut written, &fake).unwrap();

    assert!(fake.asked().is_empty(), "EOF without newline must not prompt the user");
    if !written.is_empty() {
        let text = String::from_utf8(written).unwrap();
        assert!(text.contains("\"approved\":false"), "unexpected reply: {text}");
    }
}

#[test]
fn empty_eof_without_newline_is_ignored_without_prompting() {
    let fake = Fake::new(Decision::Approved);
    let mut written = Vec::new();

    serve(Cursor::new(Vec::<u8>::new()), &mut written, &fake).unwrap();

    assert!(fake.asked().is_empty(), "empty EOF must not prompt the user");
    assert!(written.is_empty(), "empty EOF should not write a reply");
}

#[test]
fn captured_511_char_window_title_is_accepted_in_share_request() {
    let fake = Fake::new(Decision::Declined);
    let title = "A".repeat(511);
    let request = serde_json::json!({
        "id": "title-511",
        "type": "authorize_share",
        "client": "pi",
        "recording_id": ID,
        "recording_title": title,
        "content": "video",
        "detail": format!("video file of \"{title}\""),
    });

    assert_eq!(reply(&request.to_string(), &fake), "{\"id\":\"title-511\",\"approved\":true}\n");
    assert!(fake.asked().is_empty());
}
