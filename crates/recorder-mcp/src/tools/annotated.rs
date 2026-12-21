//! Public schemas and validation for the app-owned annotated capture session.

use super::{Context, Outcome, structured, tool};
use crate::control::{AnnotatedCaptureRequest as Request, AnnotatedCaptureResult as Reply, AppControl};
use recorder_interaction::annotation::{Annotation, CaptureKind};
use recorder_library::RecordingId;
use serde_json::{Value, json};

pub(super) fn definitions() -> [Value; 3] {
    let point = json!({
        "type": "array", "minItems": 2, "maxItems": 2,
        "items": {"type": "integer", "minimum": 0, "maximum": 1000},
    });
    let variant = |description, properties, required| json!({
        "type": "object", "properties": properties, "required": required,
        "additionalProperties": false,
        "description": description,
    });
    let annotation = json!({
        "description": "Points are relative to the captured frame, not the desktop: [0, 0] is top-left, [1000, 1000] is bottom-right.",
        "oneOf": [
            variant("Freehand stroke", json!({"kind": {"const": "stroke"}, "points": {
                "type": "array", "minItems": 2, "maxItems": 128, "items": point,
            }}), &["kind", "points"][..]),
            variant("Arrow with distinct endpoints", json!({"kind": {"const": "arrow"}, "from": point, "to": point}), &["kind", "from", "to"][..]),
            variant("Visible, single-line text without control characters", json!({
                "kind": {"const": "text"}, "at": point, "text": {"type": "string", "minLength": 1, "maxLength": 120},
            }), &["kind", "at", "text"][..]),
        ],
    });
    let session_id = json!({
        "type": "string", "pattern": "^[0-9a-f]{32}$",
        "description": "Session capability returned by start_annotated_capture, not a recording id.",
    });
    [
        tool("start_annotated_capture",
            "Start an annotated screenshot or live video in the Windows app. Call only after the user explicitly confirms the capture in the conversation; the app does not prompt. Returns a session_id if capture starts.",
            json!({"kind": {"type": "string", "enum": ["screenshot", "video"]}, "description": {
                "type": "string", "minLength": 1, "maxLength": 500,
                "description": "Nonblank purpose of the capture; no control characters.",
            }}), &["kind", "description"]),
        tool("add_capture_annotation",
            "Add a stroke, arrow or text to an active capture before saving a screenshot or while recording video.",
            json!({"session_id": session_id, "annotation": annotation}), &["session_id", "annotation"]),
        tool("finish_annotated_capture",
            "Save the active annotated capture. Returns only recording metadata; use get_screenshot or get_video to read the saved media.",
            json!({"session_id": session_id}), &["session_id"]),
    ]
}

fn session_id(args: &Value) -> Result<RecordingId, String> {
    args["session_id"].as_str().and_then(|id| id.parse().ok())
        .ok_or_else(|| "`session_id` must be 32 lowercase hexadecimal characters".into())
}

pub(super) fn start<C: AppControl>(cx: &Context<C>, args: &Value) -> Outcome {
    let kind: CaptureKind = serde_json::from_value(args["kind"].clone())
        .map_err(|_| "`kind` must be \"screenshot\" or \"video\"")?;
    let description = args["description"].as_str()
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 500 && !s.chars().any(char::is_control))
        .ok_or("`description` must be a nonblank string of at most 500 characters without control characters")?;
    request(cx, Request::Start { kind, description: description.into(), client: cx.client.into() })
}

pub(super) fn add<C: AppControl>(cx: &Context<C>, args: &Value) -> Outcome {
    let session_id = session_id(args)?;
    let annotation: Annotation = serde_json::from_value(args["annotation"].clone())
        .map_err(|_| "`annotation` must be a stroke, arrow or text in the advertised format")?;
    annotation.validate().map_err(|reason| format!("invalid annotation: {reason}"))?;
    request(cx, Request::Add { session_id, annotation })
}

pub(super) fn finish<C: AppControl>(cx: &Context<C>, args: &Value) -> Outcome {
    request(cx, Request::Finish { session_id: session_id(args)? })
}

fn request<C: AppControl>(cx: &Context<C>, request: Request) -> Outcome {
    let reply = cx.control.request_annotated(&request);
    let body = match (&request, reply) {
        (Request::Start { client, .. }, Ok(Some(Reply::Started { session_id })))
            if client.parse::<RecordingId>().ok() != Some(session_id) => json!({"session_id": session_id}),
        (Request::Add { .. }, Ok(Some(Reply::Added))) => json!({}),
        (Request::Finish { session_id }, Ok(Some(Reply::Screenshot { recording_id })))
            if *session_id != recording_id => json!({"recording_id": recording_id, "screenshot_number": 1}),
        (Request::Finish { session_id }, Ok(Some(Reply::Video { recording_id })))
            if *session_id != recording_id => json!({"recording_id": recording_id}),
        (_, Ok(None)) => return Err("The annotated capture request was declined or the session is not available.".into()),
        (_, result) => {
            let error = result.err().unwrap_or_else(|| "unexpected annotated capture result".into());
            eprintln!("contextclip-mcp: annotated capture request failed: {error}");
            return Err("The ContextClip app did not confirm the annotated capture request (details are in the server log).".into());
        }
    };
    Ok(structured(body))
}
