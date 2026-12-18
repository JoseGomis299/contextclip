//! Tool definitions and handlers.

use crate::RpcError;
use crate::audio::{MAX_INLINE_AUDIO_MS, TrackError, WavTrack, clip_wav_len};
use crate::control::AppControl;
use crate::control::{ControlRequest, ShareContent};
use crate::frames::{FrameFormat, extract_frames_with_format, plan_frames};
use recorder_library::{
    HitKind, InvalidRecordingId, KeyMoment, Library, LibraryError, NewReview, RecordingDetails, RecordingId,
    TranscriptSegment,
};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::fs;
use std::path::Path;

pub(crate) struct Context<'a, C> {
    pub root: &'a Path,
    pub control: &'a C,
    pub client: &'a str,
    pub pages: &'a RefCell<Vec<PageCursor>>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PageKind {
    Transcript,
    Events,
}

/// Where a transcript or event-log page stopped: a later call with `from_ms`
/// equal to the returned `next_from_ms` (same kind, id and `to_ms`) skips the
/// `emitted` items, so entries sharing a timestamp are neither repeated nor
/// skipped.
pub(crate) struct PageCursor {
    kind: PageKind,
    id: RecordingId,
    from_ms: u64,
    to_ms: Option<u64>,
    /// Indices into the stored vector, already returned.
    emitted: Vec<usize>,
}

const MAX_PAGE_CURSORS: usize = 32;

/// Problems a client could act on are reported as is; anything that could
/// carry a local path (I/O, damaged files) goes to stderr only.
fn library_error(error: LibraryError) -> String {
    match error {
        LibraryError::NotFound(id) => format!("recording {id} not found"),
        LibraryError::AlreadyFinalized(id) => format!("recording {id} is already finalized"),
        LibraryError::InvalidInput(reason) => format!("invalid input: {reason}"),
        other => {
            eprintln!("video-prompting-mcp: library error: {other}");
            "the recording library could not be read; details are in the server log".into()
        }
    }
}

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type": "object", "properties": properties, "required": required, "additionalProperties": false},
    })
}

pub(crate) fn definitions() -> Value {
    let id = json!({"type": "string", "description": "Recording id: 32 lowercase hex characters"});
    let ms = |what: &str| json!({"type": "integer", "minimum": 0, "description": what});
    json!([
        tool("list_recordings", "List finalized recordings, newest first: id, title, target, times, duration, screenshots (media time and region), transcript/events status and review count. Metadata only; no approval needed.", json!({}), &[]),
        tool("get_latest_recording", "Metadata of the most recently finalized recording (never one still recording).", json!({}), &[]),
        tool("get_recording", "Metadata of one recording. Reading never creates a review.", json!({"id": id}), &["id"]),
        tool("search_recordings", "Search titles, saved reviews and transcripts. Hits give recording id, field and media time; snippets are returned only for titles and reviews (use get_transcript for spoken text).", json!({"query": {"type": "string"}, "limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "Default 20"}}), &["query"]),
        tool("get_transcript", "Transcript segments overlapping [from_ms, to_ms). Needs the user's approval in the app for each call. Long ranges are cut; page with next_from_ms.", json!({"id": id, "from_ms": ms("Start, default 0"), "to_ms": ms("End (exclusive), default end of recording")}), &["id"]),
        tool("get_events", "Structured mouse clicks (button, x, y in source pixels) and pressed keys/shortcuts recorded during [from_ms, to_ms) on the pause-excluded media timeline (only recorded while input overlay is enabled; may omit intervals hidden for privacy). Needs the user's approval in the app for each call; page with next_from_ms.", json!({"id": id, "from_ms": ms("Start, default 0"), "to_ms": ms("End (exclusive), default end of recording")}), &["id"]),
        tool("get_screenshot", "One saved screenshot as a PNG image. Needs the user's approval in the app.", json!({"id": id, "number": {"type": "integer", "minimum": 1}}), &["id", "number"]),
        tool("get_frames", "Up to 8 still frames evenly spread over [from_ms, to_ms) of the video, as PNG (default) or JPEG images (max 1280 px wide). Pass format=\"jpeg\" for lighter/faster payloads (typically 5-10x smaller than PNG). Visual cues in frames: cyan/orange/violet rings = left/right/middle clicks, bottom chips = pressed keys/shortcuts, yellow line = cursor trail, static base + marks = frozen canvas. Needs the user's approval in the app.", json!({"id": id, "from_ms": ms("Start"), "to_ms": ms("End (exclusive)"), "count": {"type": "integer", "minimum": 1, "maximum": 8, "description": "Default 4"}, "format": {"type": "string", "enum": ["png", "jpeg"], "description": "Output image format: \"png\" (default, lossless) or \"jpeg\" (smaller/faster, ~5-10x lighter)"}}), &["id", "from_ms", "to_ms"]),
        tool("get_video", "A file link to the recording's video.mp4 (never inline; unavailable for audio-only recordings). Needs the user's approval in the app.", json!({"id": id}), &["id"]),
        tool("get_audio", "A recording's WAV audio track (narration.wav for microphone or system.wav for system capture). delivery=\"link\" (default) returns a file link to the whole track. delivery=\"inline\" returns [from_ms, to_ms) as a 16 kHz mono 16-bit WAV MCP audio block (at most 60 s per call); request inline only if you can listen to audio input, otherwise use get_transcript. delivery=\"auto\" inlines for clients known to pass audio to the model (Gemini CLI) when from_ms/to_ms span at most 60 s, and links otherwise. Needs the user's approval in the app.", json!({"id": id, "track": {"type": "string", "enum": ["microphone", "system"], "description": "Optional track to open; defaults to microphone (narration.wav) if present, else system (system.wav)"}, "from_ms": ms("Clip start for inline delivery, default 0"), "to_ms": ms("Clip end (exclusive) for inline delivery, default end of recording; at most 60000 ms after from_ms"), "delivery": {"type": "string", "enum": ["link", "inline", "auto"], "description": "\"link\" (default): file link to the whole track. \"inline\": base64 16 kHz mono WAV clip of the range, only if you can listen to audio. \"auto\": inline for audio-capable clients (Gemini CLI) given a range of at most 60 s, else link"}}), &["id"]),
        tool("start_recording", "Ask the user, in the app, to start a new recording. Returns whether they accepted; capture never starts without their confirmation.", json!({"description": {"type": "string", "description": "What to record and why, shown to the user"}}), &["description"]),
        tool("save_review", "Append your completed review of a recording: a short summary and key moments. Call once per review; this is the only way a review is saved.", json!({"id": id, "summary": {"type": "string"}, "key_moments": {"type": "array", "items": {"type": "object", "properties": {"at_ms": ms("Media time"), "note": {"type": "string"}}, "required": ["at_ms", "note"], "additionalProperties": false}}}), &["id", "summary"]),
    ])
}

pub(crate) fn call<C: AppControl>(cx: &Context<C>, params: &Value) -> Result<Value, RpcError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new(-32602, "tools/call needs a tool name"))?;
    let empty = json!({});
    let args = params.get("arguments").filter(|a| !a.is_null()).unwrap_or(&empty);
    let tools = definitions();
    let definition = tools
        .as_array()
        .and_then(|tools| tools.iter().find(|t| t["name"] == name))
        .ok_or_else(|| RpcError::new(-32602, format!("Unknown tool: {name}")))?;
    if let Err(message) = check_arguments(name, definition, args) {
        return Ok(tool_error(&message));
    }
    let outcome = match name {
        "list_recordings" => list_recordings(cx),
        "get_latest_recording" => get_latest_recording(cx),
        "get_recording" => get_recording(cx, args),
        "search_recordings" => search_recordings(cx, args),
        "get_transcript" => get_transcript(cx, args),
        "get_events" => get_events(cx, args),
        "get_screenshot" => get_screenshot(cx, args),
        "get_frames" => get_frames(cx, args),
        "get_video" => get_video(cx, args),
        "get_audio" => get_audio(cx, args),
        "start_recording" => start_recording(cx, args),
        "save_review" => save_review(cx, args),
        _ => return Err(RpcError::new(-32602, format!("Unknown tool: {name}"))),
    };
    Ok(outcome.unwrap_or_else(|message| tool_error(&message)))
}

/// `additionalProperties: false`: an argument the schema does not declare
/// is rejected rather than silently ignored.
fn check_arguments(name: &str, definition: &Value, args: &Value) -> Result<(), String> {
    let args = args.as_object().ok_or("`arguments` must be an object")?;
    let empty = serde_json::Map::new();
    let allowed = definition["inputSchema"]["properties"].as_object().unwrap_or(&empty);
    match args.keys().find(|key| !allowed.contains_key(*key)) {
        Some(unknown) => {
            let names: Vec<&str> = allowed.keys().map(String::as_str).collect();
            Err(format!("unknown argument `{unknown}` for {name} (accepted: {})", names.join(", ")))
        }
        None => Ok(()),
    }
}

type Outcome = Result<Value, String>;

/// A successful result carrying `value` as structured content and as text.
fn structured(value: Value) -> Value {
    json!({
        "resultType": "complete",
        "content": [{"type": "text", "text": value.to_string()}],
        "structuredContent": value,
        "isError": false,
    })
}

fn content_result(content: Vec<Value>) -> Value {
    json!({"resultType": "complete", "content": content, "isError": false})
}

fn text(text: impl Into<String>) -> Value {
    json!({"type": "text", "text": text.into()})
}

fn png_image(png: &[u8]) -> Value {
    encoded_image(png, FrameFormat::Png)
}

fn encoded_image(bytes: &[u8], format: FrameFormat) -> Value {
    json!({"type": "image", "data": base64(bytes), "mimeType": format.mime_type()})
}

fn tool_error(message: &str) -> Value {
    json!({
        "resultType": "complete",
        "content": [{"type": "text", "text": message}],
        "isError": true,
    })
}

fn open<C>(cx: &Context<C>) -> Result<Library, String> {
    Library::open(cx.root).map_err(|e| {
        eprintln!("video-prompting-mcp: cannot open the library at {}: {e}", cx.root.display());
        "the recording library could not be opened; details are in the server log".to_string()
    })
}

fn optional_ms(args: &Value, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be a non-negative integer (milliseconds)")),
    }
}

fn required_ms(args: &Value, key: &str) -> Result<u64, String> {
    optional_ms(args, key)?.ok_or_else(|| format!("missing required argument `{key}`"))
}

/// `mm:ss.mmm`, or `h:mm:ss.mmm` past an hour.
fn clock(ms: u64) -> String {
    let seconds = ms / 1000;
    let (hours, minutes, rest) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{rest:02}.{:03}", ms % 1000)
    } else {
        format!("{minutes:02}:{rest:02}.{:03}", ms % 1000)
    }
}

fn recording_id(args: &Value) -> Result<RecordingId, String> {
    let text = args.get("id").and_then(Value::as_str).ok_or("missing required argument `id` (a recording id)")?;
    text.parse().map_err(|e: InvalidRecordingId| format!("invalid recording id: {e}"))
}

/// Rejects a range reaching outside the recording before anyone is asked.
fn check_range(from: u64, to: Option<u64>, duration: u64) -> Result<(), String> {
    if from >= duration {
        return Err(format!("`from_ms` {from} is at or after the end of the recording ({duration} ms)"));
    }
    match to {
        Some(to) if to > duration => Err(format!("`to_ms` {to} is after the end of the recording ({duration} ms)")),
        _ => Ok(()),
    }
}

fn is_audio_only(details: &recorder_library::RecordingDetails) -> bool {
    details.metadata.encoder.as_deref() == Some("audio-only (wav)")
        || details.metadata.source.to_ascii_lowercase().starts_with("audio only")
}

/// Metadata only: no file paths and no transcript or review text.
fn describe(library: &Library, id: RecordingId) -> Result<Value, String> {
    let details = library.get(id).map_err(library_error)?;
    let reviews = library.reviews(id).map_err(library_error)?.len();
    let m = &details.metadata;
    let screenshots: Vec<Value> = details
        .screenshots
        .iter()
        .map(|s| json!({"number": s.number, "media_time_ms": s.media_time_ms, "region": s.region}))
        .collect();
    let mut audio_files = Vec::new();
    if details.narration.is_some() {
        audio_files.push("narration.wav");
    }
    if details.system_audio.is_some() {
        audio_files.push("system.wav");
    }
    Ok(json!({
        "id": m.id.to_string(),
        "title": m.title,
        "media": if !details.has_video && is_audio_only(&details) { "audio" } else { "video" },
        "target": m.source,
        "audio": m.audio,
        "audio_files": audio_files,
        "created_at_ms": m.created_at_ms,
        "finalized_at_ms": m.finalized_at_ms,
        "duration_ms": m.duration_ms,
        "screenshots": screenshots,
        "transcript": if details.transcript_available { "available" } else { "none" },
        "events": if details.events_available { "available" } else { "none" },
        "review_count": reviews,
    }))
}

fn list_recordings<C>(cx: &Context<C>) -> Outcome {
    let library = open(cx)?;
    let listing = library.list().map_err(library_error)?;
    let mut recordings = Vec::new();
    let mut skipped = listing.warnings.len();
    for recording in &listing.recordings {
        match describe(&library, recording.id) {
            Ok(described) => recordings.push(described),
            Err(error) => {
                eprintln!("video-prompting-mcp: skipping {}: {error}", recording.id);
                skipped += 1;
            }
        }
    }
    Ok(structured(json!({"recordings": recordings, "skipped_entries": skipped})))
}

fn get_latest_recording<C>(cx: &Context<C>) -> Outcome {
    let library = open(cx)?;
    let recording = match library.latest().map_err(library_error)? {
        Some(latest) => describe(&library, latest.id)?,
        None => Value::Null,
    };
    Ok(structured(json!({"recording": recording})))
}

fn get_recording<C>(cx: &Context<C>, args: &Value) -> Outcome {
    let id = recording_id(args)?;
    Ok(structured(json!({"recording": describe(&open(cx)?, id)?})))
}

fn search_recordings<C>(cx: &Context<C>, args: &Value) -> Outcome {
    let query = args.get("query").and_then(Value::as_str).filter(|q| !q.trim().is_empty());
    let query = query.ok_or("missing required argument `query`")?;
    let limit = match args.get("limit") {
        None | Some(Value::Null) => 20,
        Some(limit) => limit.as_u64().filter(|l| (1..=100).contains(l)).ok_or("`limit` must be an integer from 1 to 100")?,
    };
    let hits = open(cx)?.search(query, limit as usize).map_err(library_error)?;
    let hits: Vec<Value> = hits
        .iter()
        .map(|hit| {
            let field = match hit.kind {
                HitKind::Title => "title",
                HitKind::ReviewSummary => "review_summary",
                HitKind::KeyMoment => "key_moment",
                HitKind::Transcript => "transcript",
            };
            let mut entry = json!({"recording_id": hit.recording_id.to_string(), "recording_title": hit.recording_title, "field": field});
            if let Some(at) = hit.media_time_ms {
                entry["media_time_ms"] = json!(at);
            }
            if let Some(number) = hit.review_number {
                entry["review_number"] = json!(number);
            }
            // Spoken text is content: only disclosed through get_transcript.
            if hit.kind != HitKind::Transcript {
                entry["snippet"] = json!(hit.text);
            }
            entry
        })
        .collect();
    Ok(structured(json!({"hits": hits})))
}

/// Asks the user, through the app, to approve this one disclosure. Anything
/// but an explicit approval is an error and nothing is disclosed.
fn authorize<C: AppControl>(cx: &Context<C>, details: &RecordingDetails, content: ShareContent, detail: String) -> Result<(), String> {
    let request = ControlRequest::AuthorizeShare {
        client: cx.client.to_owned(),
        recording_id: details.metadata.id.to_string(),
        recording_title: details.metadata.title.clone(),
        content,
        detail: detail.clone(),
    };
    match cx.control.request(&request) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!("The user declined to share the {detail}. Nothing was disclosed.")),
        Err(error) => {
            eprintln!("video-prompting-mcp: approval request failed: {error}");
            Err(format!(
                "Could not ask the user to approve sharing the {detail}: {APP_UNREACHABLE}. Nothing was disclosed."
            ))
        }
    }
}

/// Control-channel failures can name local paths; they are logged instead.
const APP_UNREACHABLE: &str = "the Video Prompting app could not be reached (details are in the server log)";

fn details<C>(cx: &Context<C>, id: RecordingId) -> Result<(Library, RecordingDetails), String> {
    let library = open(cx)?;
    let details = library.get(id).map_err(library_error)?;
    Ok((library, details))
}

/// Transcript JSON per call stays well under Pi's 20 KB text cut.
const TRANSCRIPT_BUDGET: usize = 16 * 1024;

fn get_transcript<C: AppControl>(cx: &Context<C>, args: &Value) -> Outcome {
    let id = recording_id(args)?;
    let from = optional_ms(args, "from_ms")?.unwrap_or(0);
    let to = optional_ms(args, "to_ms")?;
    if to.is_some_and(|to| to <= from) {
        return Err("`to_ms` must be greater than `from_ms`".into());
    }
    let (library, details) = details(cx, id)?;
    if let Some(duration) = details.metadata.duration_ms {
        check_range(from, to, duration)?;
    }
    if !details.transcript_available {
        return Err(format!("Recording {id} has no transcript yet."));
    }
    let range = match to {
        Some(to) => format!("from {} to {}", clock(from), clock(to)),
        None => format!("from {} to the end", clock(from)),
    };
    authorize(cx, &details, ShareContent::Transcript, format!("transcript of \"{}\" {range}", details.metadata.title))?;
    let transcript = library
        .transcript(id)
        .map_err(library_error)?
        .ok_or("the transcript is no longer available")?;
    let all = &transcript.segments;
    // Cap default end at duration_ms when known so Whisper tail segments starting
    // at/after duration_ms never emit an uncallable next_from_ms.
    let end = to.or(details.metadata.duration_ms).unwrap_or(u64::MAX);
    // Half-open overlap with [at, end); empty or reversed stored intervals never overlap.
    let overlaps = |s: &TranscriptSegment, at: u64| s.start_ms < s.end_ms && s.start_ms < end && s.end_ms > at;
    let skip = cx
        .pages
        .borrow()
        .iter()
        .find(|c| c.kind == PageKind::Transcript && c.id == id && c.from_ms == from && c.to_ms == to)
        .map(|c| c.emitted.clone())
        .unwrap_or_default();
    // Emission order (start, then stored order) is what the cursor resumes.
    let mut order: Vec<usize> = (0..all.len()).filter(|i| overlaps(&all[*i], from) && !skip.contains(i)).collect();
    order.sort_by_key(|&i| (all[i].start_ms, i));

    let (mut segments, mut emitted, mut used, mut cut_at, mut shortened) = (Vec::new(), Vec::new(), 0, None, false);
    for (position, &i) in order.iter().enumerate() {
        let s = &all[i];
        let mut entry = json!({"start_ms": s.start_ms, "end_ms": s.end_ms, "source": s.source, "text": s.text});
        let size = entry.to_string().len();
        if used + size <= TRANSCRIPT_BUDGET {
            used += size;
            segments.push(entry);
            emitted.push(i);
            continue;
        }
        if segments.is_empty() {
            // A single segment over the budget: keep its start, marked, and move on.
            let room = TRANSCRIPT_BUDGET.saturating_sub(size - json_len(&s.text) + TEXT_CUT_MARKER.len() + 32);
            entry["text"] = json!(format!("{}{TEXT_CUT_MARKER}", shorten(&s.text, room)));
            entry["text_truncated"] = json!(true);
            segments.push(entry);
            emitted.push(i);
            shortened = true;
            cut_at = order.get(position + 1).copied();
        } else {
            cut_at = Some(i);
        }
        break;
    }
    let next_from_ms = cut_at.map(|i| all[i].start_ms.max(from));
    let mut pages = cx.pages.borrow_mut();
    pages.retain(|c| !(c.kind == PageKind::Transcript && c.id == id && c.from_ms == from && c.to_ms == to));
    if let Some(next) = next_from_ms {
        let done = skip.iter().chain(&emitted).copied().filter(|&i| overlaps(&all[i], next)).collect();
        pages.retain(|c| !(c.kind == PageKind::Transcript && c.id == id && c.from_ms == next && c.to_ms == to));
        pages.insert(0, PageCursor { kind: PageKind::Transcript, id, from_ms: next, to_ms: to, emitted: done });
        pages.truncate(MAX_PAGE_CURSORS);
    }
    drop(pages);
    let body = json!({
        "recording_id": id.to_string(),
        "language": transcript.language,
        "from_ms": from,
        "to_ms": to,
        "segments": segments,
        "truncated": next_from_ms.is_some() || shortened,
        "next_from_ms": next_from_ms,
    });
    Ok(content_result(vec![text(body.to_string())]))
}

fn get_events<C: AppControl>(cx: &Context<C>, args: &Value) -> Outcome {
    let id = recording_id(args)?;
    let from = optional_ms(args, "from_ms")?.unwrap_or(0);
    let to = optional_ms(args, "to_ms")?;
    if to.is_some_and(|to| to <= from) {
        return Err("`to_ms` must be greater than `from_ms`".into());
    }
    let (library, details) = details(cx, id)?;
    if let Some(duration) = details.metadata.duration_ms {
        check_range(from, to, duration)?;
    }
    if !details.events_available {
        return Err(format!("Recording {id} has no recorded click/keystroke events."));
    }
    let range = match to {
        Some(to) => format!("from {} to {}", clock(from), clock(to)),
        None => format!("from {} to the end", clock(from)),
    };
    authorize(
        cx,
        &details,
        ShareContent::Events,
        format!("click and keystroke events of \"{}\" {range}", details.metadata.title),
    )?;
    let log = library
        .events(id)
        .map_err(library_error)?
        .ok_or("the event log is no longer available")?;
    let all = &log.events;
    let end = to.or(details.metadata.duration_ms).unwrap_or(u64::MAX);
    let in_range = |at_ms: u64, start: u64| at_ms >= start && at_ms < end;
    let skip = cx
        .pages
        .borrow()
        .iter()
        .find(|c| c.kind == PageKind::Events && c.id == id && c.from_ms == from && c.to_ms == to)
        .map(|c| c.emitted.clone())
        .unwrap_or_default();
    let mut order: Vec<usize> = (0..all.len()).filter(|i| in_range(all[*i].at_ms, from) && !skip.contains(i)).collect();
    order.sort_by_key(|&i| (all[i].at_ms, i));

    let (mut events, mut emitted, mut used, mut cut_at) = (Vec::new(), Vec::new(), 0, None);
    for (position, &i) in order.iter().enumerate() {
        let entry = serde_json::to_value(&all[i]).unwrap_or(Value::Null);
        let size = entry.to_string().len();
        if used + size <= TRANSCRIPT_BUDGET || events.is_empty() {
            used += size;
            events.push(entry);
            emitted.push(i);
            if used > TRANSCRIPT_BUDGET {
                cut_at = order.get(position + 1).copied();
                break;
            }
        } else {
            cut_at = Some(i);
            break;
        }
    }
    let next_from_ms = cut_at.map(|i| all[i].at_ms.max(from));
    let mut pages = cx.pages.borrow_mut();
    pages.retain(|c| !(c.kind == PageKind::Events && c.id == id && c.from_ms == from && c.to_ms == to));
    if let Some(next) = next_from_ms {
        let done = skip.iter().chain(&emitted).copied().filter(|&i| in_range(all[i].at_ms, next)).collect();
        pages.retain(|c| !(c.kind == PageKind::Events && c.id == id && c.from_ms == next && c.to_ms == to));
        pages.insert(0, PageCursor { kind: PageKind::Events, id, from_ms: next, to_ms: to, emitted: done });
        pages.truncate(MAX_PAGE_CURSORS);
    }
    drop(pages);
    let body = json!({
        "recording_id": id.to_string(),
        "from_ms": from,
        "to_ms": to,
        "events": events,
        "truncated": next_from_ms.is_some(),
        "next_from_ms": next_from_ms,
    });
    Ok(content_result(vec![text(body.to_string())]))
}

const TEXT_CUT_MARKER: &str = " […text cut]";

/// Length of `text` once escaped inside a JSON string (without quotes).
fn json_len(text: &str) -> usize {
    text.chars().map(json_char_len).sum()
}

fn json_char_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// The longest prefix of `text` whose escaped length fits in `room`.
fn shorten(text: &str, room: usize) -> &str {
    let mut used = 0;
    for (at, c) in text.char_indices() {
        used += json_char_len(c);
        if used > room {
            return &text[..at];
        }
    }
    text
}

fn get_screenshot<C: AppControl>(cx: &Context<C>, args: &Value) -> Outcome {
    let id = recording_id(args)?;
    let number = args
        .get("number")
        .and_then(Value::as_u64)
        .ok_or("missing required argument `number` (screenshot number, from 1)")?;
    let (_, details) = details(cx, id)?;
    let shot = details
        .screenshots
        .iter()
        .find(|s| u64::from(s.number) == number)
        .ok_or_else(|| format!("Recording {id} has no screenshot {number} (it has {}).", details.screenshots.len()))?;
    let at = clock(shot.media_time_ms);
    authorize(cx, &details, ShareContent::Screenshot, format!("screenshot {number} (at {at}) of \"{}\"", details.metadata.title))?;
    let png = fs::read(&shot.image).map_err(|e| {
        eprintln!("video-prompting-mcp: cannot read {}: {e}", shot.image.display());
        format!("screenshot {number} could not be read; details are in the server log")
    })?;
    let r = shot.region;
    Ok(content_result(vec![
        text(format!(
            "Screenshot {number} of recording {id}, taken at {at} ({} ms); region x={} y={} {}x{}.",
            shot.media_time_ms, r.x, r.y, r.width, r.height
        )),
        png_image(&png),
    ]))
}

fn get_frames<C: AppControl>(cx: &Context<C>, args: &Value) -> Outcome {
    let id = recording_id(args)?;
    let (from, to) = (required_ms(args, "from_ms")?, required_ms(args, "to_ms")?);
    let count = match args.get("count") {
        None | Some(Value::Null) => 4,
        Some(count) => count.as_u64().ok_or("`count` must be an integer from 1 to 8")?,
    };
    let format = match args.get("format") {
        None => FrameFormat::Png,
        Some(Value::String(s)) if s == "png" => FrameFormat::Png,
        Some(Value::String(s)) if s == "jpeg" => FrameFormat::Jpeg,
        Some(_) => return Err("`format` must be \"png\" or \"jpeg\"".into()),
    };
    let (_, details) = details(cx, id)?;
    if !details.has_video {
        return Err(if is_audio_only(&details) {
            format!("Recording {id} is audio-only and has no video file.")
        } else {
            format!("Recording {id} has no video file.")
        });
    }
    let duration = details.metadata.duration_ms.unwrap_or(0);
    let times = plan_frames(from, to, count, duration)?;
    let scope = format!("{} frame(s) between {} and {}", times.len(), clock(from), clock(to));
    authorize(cx, &details, ShareContent::Frames, format!("{scope} of \"{}\"", details.metadata.title))?;
    let frames = extract_frames_with_format(&details.video, &times, format).map_err(|e| {
        eprintln!("video-prompting-mcp: {e}");
        "the frames could not be extracted; details are in the server log".to_string()
    })?;
    let mut content = Vec::with_capacity(frames.len() * 2);
    for (time, bytes) in times.iter().zip(&frames) {
        content.push(text(format!("Frame at {} ({time} ms)", clock(*time))));
        content.push(encoded_image(bytes, format));
    }
    Ok(content_result(content))
}

fn get_video<C: AppControl>(cx: &Context<C>, args: &Value) -> Outcome {
    let id = recording_id(args)?;
    let (_, details) = details(cx, id)?;
    if !details.has_video {
        return Err(if is_audio_only(&details) {
            format!("Recording {id} is audio-only and has no video file.")
        } else {
            format!("Recording {id} has no video file.")
        });
    }
    let size = fs::metadata(&details.video)
        .ok()
        .filter(|m| m.is_file())
        .ok_or_else(|| format!("Recording {id} has no video file."))?
        .len();
    let title = &details.metadata.title;
    authorize(cx, &details, ShareContent::Video, format!("video file of \"{title}\""))?;
    let uri = file_uri(&details.video);
    let duration = clock(details.metadata.duration_ms.unwrap_or(0));
    Ok(content_result(vec![
        text(format!("Video of \"{title}\" ({duration}, {size} bytes): {uri}")),
        json!({
            "type": "resource_link",
            "uri": uri,
            "name": "video.mp4",
            "title": title,
            "description": format!("Screen recording {id}, {duration}"),
            "mimeType": "video/mp4",
            "size": size,
        }),
    ]))
}

/// Clients known to hand MCP `audio` blocks to the model, for
/// `delivery: "auto"`. Gemini CLI connects as `gemini-cli-mcp-client`
/// (google-gemini/gemini-cli packages/core/src/tools/mcp-client.ts,
/// `connectToMcpServer`, commit 47337ee) and its mcp-tool.ts forwards audio
/// content as Gemini `inlineData`. No MCP capability advertises this, so the
/// match is on `clientInfo.name` (initialize or per-request `_meta`).
const INLINE_AUDIO_CLIENTS: &[&str] = &["gemini-cli-mcp-client"];

fn get_audio<C: AppControl>(cx: &Context<C>, args: &Value) -> Outcome {
    let id = recording_id(args)?;
    let track = match args.get("track") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s == "microphone" => Some("microphone"),
        Some(Value::String(s)) if s == "system" => Some("system"),
        Some(_) => return Err("`track` must be \"microphone\" or \"system\"".into()),
    };
    let (from, to) = (optional_ms(args, "from_ms")?, optional_ms(args, "to_ms")?);
    // `auto` is best effort: inline only for a listening client and a range
    // that fits the cap; otherwise the link plus a hint.
    let (inline, best_effort) = match args.get("delivery") {
        None => (false, false),
        Some(Value::String(s)) if s == "link" => (false, false),
        Some(Value::String(s)) if s == "inline" => (true, false),
        Some(Value::String(s)) if s == "auto" => (INLINE_AUDIO_CLIENTS.contains(&cx.client), true),
        Some(_) => return Err("`delivery` must be \"link\", \"inline\" or \"auto\"".into()),
    };
    if let (Some(from), Some(to)) = (from, to)
        && to <= from
    {
        return Err("`to_ms` must be greater than `from_ms`".into());
    }
    let (_, details) = details(cx, id)?;
    let (label, name, path) = match track {
        Some("microphone") => (
            "microphone",
            "narration.wav",
            details.narration.as_ref().ok_or_else(|| format!("Recording {id} has no microphone audio file."))?,
        ),
        Some("system") => (
            "system",
            "system.wav",
            details.system_audio.as_ref().ok_or_else(|| format!("Recording {id} has no system audio file."))?,
        ),
        None => match (&details.narration, &details.system_audio) {
            (Some(path), _) => ("microphone", "narration.wav", path),
            (None, Some(path)) => ("system", "system.wav", path),
            (None, None) => return Err(format!("Recording {id} has no standalone audio file.")),
        },
        _ => unreachable!(),
    };
    let size = fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .ok_or_else(|| format!("Recording {id} has no {label} audio file."))?
        .len();
    let title = &details.metadata.title;
    let ranged = from.is_some() || to.is_some();
    if ranged && let Some(duration) = details.metadata.duration_ms {
        check_range(from.unwrap_or(0), to, duration)?;
    }
    let mut hint = false;
    if inline {
        if best_effort && !ranged {
            hint = true;
        } else {
            match inline_audio(cx, &details, label, path, from.unwrap_or(0), to, best_effort)? {
                Some(result) => return Ok(result),
                None => hint = true,
            }
        }
    }
    authorize(cx, &details, ShareContent::Audio, format!("{label} audio file of \"{title}\""))?;
    let uri = file_uri(path);
    let duration = clock(details.metadata.duration_ms.unwrap_or(0));
    let mut caption = format!("Audio ({label}) of \"{title}\" ({duration}, {size} bytes): {uri}");
    if ranged {
        let end = to.or(details.metadata.duration_ms).map_or_else(|| "the end".to_owned(), clock);
        caption.push_str(&format!(
            " The link covers the whole track; the requested range is {} to {end}.",
            clock(from.unwrap_or(0))
        ));
    }
    if hint {
        caption.push_str(&format!(
            " For inline audio, pass `from_ms`/`to_ms` spanning at most {} s.",
            MAX_INLINE_AUDIO_MS / 1000
        ));
    }
    Ok(content_result(vec![
        text(caption),
        json!({
            "type": "resource_link",
            "uri": uri,
            "name": name,
            "title": title,
            "description": format!("Audio ({label}) of recording {id}, {duration}"),
            "mimeType": "audio/wav",
            "size": size,
        }),
    ]))
}

/// One bounded range of a track as an MCP `audio` block. Every check runs
/// before the user is asked; the approval names track, range and size.
/// With `best_effort`, a range over the cap is `Ok(None)` (caller links).
fn inline_audio<C: AppControl>(
    cx: &Context<C>,
    details: &RecordingDetails,
    label: &str,
    path: &Path,
    from: u64,
    to: Option<u64>,
    best_effort: bool,
) -> Result<Option<Value>, String> {
    let track = WavTrack::open(path).map_err(|error| match error {
        TrackError::Unsupported(why) => {
            eprintln!("video-prompting-mcp: cannot cut {why}");
            format!("The {label} audio track is not a WAV this server can cut (16-bit PCM or 32-bit float).")
        }
        TrackError::Io(why) => {
            eprintln!("video-prompting-mcp: cannot read {why}");
            format!("the {label} audio file could not be read; details are in the server log")
        }
    })?;
    let end = details.metadata.duration_ms.unwrap_or_else(|| track.duration_ms());
    check_range(from, to, end)?;
    let to = to.unwrap_or(end);
    let ms = to - from;
    if ms > MAX_INLINE_AUDIO_MS && best_effort {
        return Ok(None);
    }
    if ms > MAX_INLINE_AUDIO_MS {
        return Err(format!(
            "Inline audio is limited to {MAX_INLINE_AUDIO_MS} ms per call; {} to {} is {ms} ms. \
             Pass `from_ms`/`to_ms` spanning at most {MAX_INLINE_AUDIO_MS} ms, or use delivery \"link\" for the whole file.",
            clock(from),
            clock(to)
        ));
    }
    let (title, bytes) = (&details.metadata.title, clip_wav_len(ms));
    let range = format!("from {} to {}", clock(from), clock(to));
    authorize(
        cx,
        details,
        ShareContent::Audio,
        format!("{label} audio clip of \"{title}\" {range} (about {} KB, inline 16 kHz mono WAV)", bytes.div_ceil(1024)),
    )?;
    let wav = track.clip(from, to).map_err(|error| {
        eprintln!("video-prompting-mcp: cannot read {error}");
        format!("the {label} audio file could not be read; details are in the server log")
    })?;
    let id = details.metadata.id;
    Ok(Some(content_result(vec![
        text(format!(
            "Audio clip ({label}) of \"{title}\" (recording {id}) {range} ({ms} ms): 16 kHz mono 16-bit WAV, {} bytes.",
            wav.len()
        )),
        json!({"type": "audio", "data": base64(&wav), "mimeType": "audio/wav"}),
    ])))
}

fn start_recording<C: AppControl>(cx: &Context<C>, args: &Value) -> Outcome {
    let description = args
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .ok_or("missing required argument `description`")?;
    let request = ControlRequest::RequestRecording { client: cx.client.to_owned(), description: description.to_owned() };
    match cx.control.request(&request) {
        Ok(true) => Ok(structured(json!({
            "accepted": true,
            "message": "The user accepted; the app is recording. Once it is stopped, use get_latest_recording.",
        }))),
        Ok(false) => Ok(structured(json!({"accepted": false, "message": "The user declined; no recording was started."}))),
        Err(error) => {
            eprintln!("video-prompting-mcp: recording request failed: {error}");
            Err(format!("Could not ask the user to start a recording: {APP_UNREACHABLE}. No recording was started."))
        }
    }
}

fn save_review<C>(cx: &Context<C>, args: &Value) -> Outcome {
    let id = recording_id(args)?;
    let summary = args
        .get("summary")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or("`summary` must be a non-empty string")?;
    let moment = |item: &Value| -> Result<KeyMoment, String> {
        let obj = item.as_object().ok_or("each key moment must be an object with `at_ms` and `note`")?;
        if let Some(unknown) = obj.keys().find(|k| !matches!(k.as_str(), "at_ms" | "note")) {
            return Err(format!("unknown field `{unknown}` in key_moments item (accepted: at_ms, note)"));
        }
        let at_ms = obj.get("at_ms").and_then(Value::as_u64);
        let note = obj.get("note").and_then(Value::as_str);
        match (at_ms, note) {
            (Some(at_ms), Some(note)) => Ok(KeyMoment { at_ms, note: note.to_owned() }),
            _ => Err("each key moment needs `at_ms` (integer) and `note` (string)".into()),
        }
    };
    let key_moments = match args.get("key_moments") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().map(moment).collect::<Result<_, _>>()?,
        Some(_) => return Err("`key_moments` must be an array of {at_ms, note}".into()),
    };
    let (library, details) = details(cx, id)?;
    let duration = details.metadata.duration_ms.unwrap_or(u64::MAX);
    if let Some(late) = key_moments.iter().find(|m| m.at_ms > duration) {
        return Err(format!("key moment at {} ms is after the end of the recording ({duration} ms)", late.at_ms));
    }
    let review = library
        .append_review(id, NewReview { summary: summary.to_owned(), key_moments, reviewer: cx.client.to_owned() })
        .map_err(library_error)?;
    Ok(structured(json!({
        "recording_id": id.to_string(),
        "review_number": review.number,
        "created_at_ms": review.created_at_ms,
        "reviewer": review.reviewer,
    })))
}

/// `file:` URI with percent-encoding outside the unreserved set.
fn file_uri(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let path = path.strip_prefix("//?/").unwrap_or(&path);
    let mut uri = String::from(match path {
        p if p.starts_with("//") => "file:",
        p if p.starts_with('/') => "file://",
        _ => "file:///",
    });
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => uri.push(byte as char),
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() { ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}
