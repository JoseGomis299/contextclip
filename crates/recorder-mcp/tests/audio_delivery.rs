//! `get_audio` delivery modes, driven through the public JSON-RPC loop.

use recorder_library::{AudioSource, Finalization, Library, NewRecording};
use recorder_mcp::{AppControl, ControlRequest, Server, ShareContent};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::f32::consts::PI;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// `clientInfo.name` sent by Gemini CLI (packages/core/src/tools/mcp-client.ts).
const GEMINI_CLI: &str = "gemini-cli-mcp-client";

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "recorder-mcp-audio-test-{}-{}",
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

fn exchange(root: &Path, app: &FakeApp, messages: &[Value]) -> Vec<Value> {
    let input: String = messages.iter().map(|m| format!("{m}\n")).collect();
    let mut output = Vec::new();
    Server::new(root, app).serve(input.as_bytes(), &mut output).unwrap();
    String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
        .collect()
}

/// One `tools/call` after a legacy handshake from client `client`.
fn call_as(root: &Path, app: &FakeApp, client: &str, tool: &str, arguments: Value) -> Value {
    let replies = exchange(root, app, &[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": client, "version": "1.0.0"}
        }}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}),
    ]);
    assert_eq!(replies.len(), 2, "{replies:?}");
    replies[1]["result"].clone()
}

fn call(root: &Path, app: &FakeApp, arguments: Value) -> Value {
    call_as(root, app, "pi", "get_audio", arguments)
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

fn kinds(result: &Value) -> Vec<String> {
    result["content"].as_array().unwrap().iter().map(|c| c["type"].as_str().unwrap().to_owned()).collect()
}

fn wav_header(format_tag: u16, channels: u16, rate: u32, bits: u16, data_len: u32) -> Vec<u8> {
    let block = channels * bits / 8;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&format_tag.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * u32::from(block)).to_le_bytes());
    out.extend_from_slice(&block.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out
}

/// `seconds` of interleaved audio where every channel carries `signal(t)`.
fn samples(rate: u32, channels: u16, seconds: f32, signal: impl Fn(f32) -> f32) -> Vec<f32> {
    let frames = (rate as f32 * seconds) as usize;
    (0..frames)
        .flat_map(|i| std::iter::repeat_n(signal(i as f32 / rate as f32), usize::from(channels)))
        .collect()
}

fn pcm16_wav(rate: u32, channels: u16, interleaved: &[f32]) -> Vec<u8> {
    let mut out = wav_header(1, channels, rate, 16, (interleaved.len() * 2) as u32);
    for s in interleaved {
        out.extend_from_slice(&((s * 32767.0).round() as i16).to_le_bytes());
    }
    out
}

fn float_wav(rate: u32, channels: u16, interleaved: &[f32]) -> Vec<u8> {
    let mut out = wav_header(3, channels, rate, 32, (interleaved.len() * 4) as u32);
    for s in interleaved {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// A finalized audio-only recording ("Voice note") with the given track files.
fn audio_recording(root: &Path, seconds: u64, narration: Option<&[u8]>, system: Option<&[u8]>) -> String {
    let library = Library::open(root).unwrap();
    let pkg = library
        .create_recording(NewRecording {
            title: "Voice note".into(),
            source: "audio only (microphone + system)".into(),
            audio: vec![AudioSource::Microphone, AudioSource::System],
        })
        .unwrap();
    if let Some(bytes) = narration {
        std::fs::write(pkg.narration(), bytes).unwrap();
    }
    if let Some(bytes) = system {
        std::fs::write(pkg.system_audio(), bytes).unwrap();
    }
    library
        .finalize(pkg.id(), Finalization {
            duration: Duration::from_secs(seconds),
            encoder: "audio-only (wav)".into(),
            frames_written: 0,
            frames_dropped: 0,
        })
        .unwrap();
    pkg.id().to_string()
}

fn decode_base64(input: &str) -> Vec<u8> {
    let val = |b: u8| -> u32 {
        u32::from(match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("invalid base64 byte: {b}"),
        })
    };
    let bytes = input.as_bytes();
    assert_eq!(bytes.len() % 4, 0);
    let mut out = Vec::new();
    for chunk in bytes.chunks_exact(4) {
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        let n = (val(chunk[0]) << 18)
            | (val(chunk[1]) << 12)
            | if pad < 2 { val(chunk[2]) << 6 } else { 0 }
            | if pad < 1 { val(chunk[3]) } else { 0 };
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

/// Checks the inline block is a canonical 16 kHz mono 16-bit WAV and returns its samples.
fn inline_samples(result: &Value) -> Vec<i16> {
    assert_eq!(result["isError"], false, "{result}");
    let content = result["content"].as_array().unwrap();
    assert_eq!(kinds(result), vec!["text", "audio"], "{result}");
    let audio = &content[1];
    assert_eq!(audio["mimeType"], "audio/wav");
    let wav = decode_base64(audio["data"].as_str().unwrap());
    assert_eq!(&wav[0..4], b"RIFF");
    assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize, wav.len() - 8);
    assert_eq!(&wav[8..16], b"WAVEfmt ");
    assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16);
    assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1, "PCM");
    assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1, "mono");
    assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
    assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 32_000, "byte rate");
    assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 2, "block align");
    assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
    assert_eq!(&wav[36..40], b"data");
    let data_len = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
    assert_eq!(data_len, wav.len() - 44);
    wav[44..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect()
}

fn rms(samples: &[i16]) -> f64 {
    (samples.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt()
}

/// The server's `file:` URI encoding, as the link result has always used.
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

fn tone(t: f32) -> f32 {
    0.5 * (2.0 * PI * 440.0 * t).sin()
}

#[test]
fn get_audio_schema_advertises_range_and_delivery() {
    let root = TempRoot::new();
    let app = FakeApp::answering(Ok(true));
    let replies = exchange(root.path(), &app, &[
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
    ]);
    let tools = replies[0]["result"]["tools"].as_array().unwrap();
    let audio = tools.iter().find(|t| t["name"] == "get_audio").unwrap();
    let props = &audio["inputSchema"]["properties"];
    assert_eq!(props["delivery"]["type"], "string");
    assert_eq!(props["delivery"]["enum"], json!(["link", "inline", "auto"]));
    for key in ["from_ms", "to_ms"] {
        assert_eq!(props[key]["type"], "integer", "{key}");
        assert_eq!(props[key]["minimum"], 0, "{key}");
    }
    assert_eq!(audio["inputSchema"]["required"], json!(["id"]));
    let description = audio["description"].as_str().unwrap();
    for needle in ["inline", "only if you can listen to audio", "60 s", "auto"] {
        assert!(description.contains(needle), "missing {needle:?}: {description}");
    }
}

#[test]
fn link_stays_the_default_and_is_unchanged() {
    let root = TempRoot::new();
    let narration = pcm16_wav(48_000, 2, &samples(48_000, 2, 1.0, tone));
    let id = audio_recording(root.path(), 12, Some(&narration), None);
    let path = recorder_library::RecordingPackage::new(root.path(), id.parse().unwrap()).narration();
    let uri = file_uri(&path);
    let size = narration.len();
    let expected = json!({
        "resultType": "complete",
        "content": [
            {"type": "text", "text": format!("Audio (microphone) of \"Voice note\" (00:12.000, {size} bytes): {uri}")},
            {
                "type": "resource_link", "uri": uri, "name": "narration.wav", "title": "Voice note",
                "description": format!("Audio (microphone) of recording {id}, 00:12.000"),
                "mimeType": "audio/wav", "size": size,
            },
        ],
        "isError": false,
    });
    let app = FakeApp::answering(Ok(true));
    let default = call(root.path(), &app, json!({"id": id}));
    assert_eq!(default.to_string(), expected.to_string());
    let explicit = call(root.path(), &app, json!({"id": id, "delivery": "link"}));
    assert_eq!(explicit.to_string(), expected.to_string());
    let approval = ControlRequest::AuthorizeShare {
        client: "pi".into(),
        recording_id: id.clone(),
        recording_title: "Voice note".into(),
        content: ShareContent::Audio,
        detail: "microphone audio file of \"Voice note\"".into(),
    };
    assert_eq!(*app.requests.borrow(), vec![approval.clone(), approval]);
}

#[test]
fn inline_returns_an_exact_16khz_mono_clip_of_the_range() {
    let root = TempRoot::new();
    // Silence for the first 2 s, then a 440 Hz tone (48 kHz stereo 16-bit, as recorded).
    let signal = |t: f32| if t < 2.0 { 0.0 } else { tone(t) };
    let narration = pcm16_wav(48_000, 2, &samples(48_000, 2, 5.0, signal));
    let id = audio_recording(root.path(), 5, Some(&narration), None);
    let app = FakeApp::answering(Ok(true));

    let result = call(root.path(), &app, json!({"id": id, "from_ms": 1_000, "to_ms": 3_000, "delivery": "inline"}));
    let clip = inline_samples(&result);
    assert_eq!(clip.len(), 32_000, "2000 ms at 16 kHz");
    let quiet = clip[..15_900].iter().map(|s| s.unsigned_abs()).max().unwrap();
    assert!(quiet < 200, "silence before 00:02 stays silent: peak {quiet}");
    let loud = rms(&clip[16_100..]);
    let expected = 0.5 / 2f64.sqrt() * 32767.0;
    assert!((loud - expected).abs() < expected * 0.03, "tone after 00:02: rms {loud}, expected {expected}");
    let bytes = 44 + 32_000 * 2;
    assert_eq!(
        text_of(&result),
        format!(
            "Audio clip (microphone) of \"Voice note\" (recording {id}) from 00:01.000 to 00:03.000 (2000 ms): \
             16 kHz mono 16-bit WAV, {bytes} bytes."
        )
    );
    assert_eq!(*app.requests.borrow(), vec![ControlRequest::AuthorizeShare {
        client: "pi".into(),
        recording_id: id.clone(),
        recording_title: "Voice note".into(),
        content: ShareContent::Audio,
        detail: "microphone audio clip of \"Voice note\" from 00:01.000 to 00:03.000 (about 63 KB, inline 16 kHz mono WAV)"
            .into(),
    }]);
}

#[test]
fn inline_reads_float_tracks_at_other_rates_and_defaults_to_the_whole_short_recording() {
    let root = TempRoot::new();
    let system = float_wav(44_100, 1, &samples(44_100, 1, 1.5, |t| 0.5 * tone(t)));
    let id = audio_recording(root.path(), 1, None, Some(&system));
    let app = FakeApp::answering(Ok(true));

    // Recording duration is 1 s: the default range is [0, 1000).
    let result = call(root.path(), &app, json!({"id": id, "track": "system", "delivery": "inline"}));
    let clip = inline_samples(&result);
    assert_eq!(clip.len(), 16_000);
    let level = rms(&clip[100..]);
    let expected = 0.25 / 2f64.sqrt() * 32767.0;
    assert!((level - expected).abs() < expected * 0.03, "rms {level}, expected {expected}");
    assert!(text_of(&result).contains("Audio clip (system)"), "{result}");
}

#[test]
fn inline_cap_and_bad_ranges_fail_before_approval() {
    let root = TempRoot::new();
    let narration = pcm16_wav(16_000, 1, &samples(16_000, 1, 1.0, tone));
    let id = audio_recording(root.path(), 90, Some(&narration), None);
    let app = FakeApp::answering(Ok(true));
    let cases = [
        (
            json!({"id": id, "delivery": "inline", "from_ms": 0, "to_ms": 60_001}),
            "Inline audio is limited to 60000 ms per call; 00:00.000 to 01:00.001 is 60001 ms. \
             Pass `from_ms`/`to_ms` spanning at most 60000 ms, or use delivery \"link\" for the whole file.",
        ),
        (
            json!({"id": id, "delivery": "inline"}),
            "Inline audio is limited to 60000 ms per call; 00:00.000 to 01:30.000 is 90000 ms. \
             Pass `from_ms`/`to_ms` spanning at most 60000 ms, or use delivery \"link\" for the whole file.",
        ),
        (json!({"id": id, "delivery": "inline", "from_ms": 5_000, "to_ms": 5_000}), "`to_ms` must be greater than `from_ms`"),
        (json!({"id": id, "delivery": "inline", "from_ms": 90_000}), "`from_ms` 90000 is at or after the end of the recording (90000 ms)"),
        (json!({"id": id, "delivery": "inline", "from_ms": 0, "to_ms": 90_001}), "`to_ms` 90001 is after the end of the recording (90000 ms)"),
        (json!({"id": id, "from_ms": 10, "to_ms": 5}), "`to_ms` must be greater than `from_ms`"),
        (json!({"id": id, "from_ms": -1}), "`from_ms` must be a non-negative integer (milliseconds)"),
        (json!({"id": id, "delivery": "stream"}), "`delivery` must be \"link\", \"inline\" or \"auto\""),
        (json!({"id": id, "delivery": null}), "`delivery` must be \"link\", \"inline\" or \"auto\""),
    ];
    for (args, message) in cases {
        let result = call(root.path(), &app, args.clone());
        assert_eq!(result["isError"], true, "{args}: {result}");
        assert_eq!(text_of(&result), message, "{args}");
        assert_eq!(kinds(&result), vec!["text"], "{args}");
    }
    // Exactly 60 s is allowed.
    let ok = call(root.path(), &app, json!({"id": id, "delivery": "inline", "from_ms": 30_000, "to_ms": 90_000}));
    assert_eq!(inline_samples(&ok).len(), 960_000);
    assert_eq!(app.requests.borrow().len(), 1, "only the valid call asked the user");
}

#[test]
fn inline_rejects_an_unsupported_wav_before_approval() {
    let root = TempRoot::new();
    let mut narration = wav_header(1, 1, 16_000, 24, 300);
    narration.extend(std::iter::repeat_n(0u8, 300));
    let id = audio_recording(root.path(), 1, Some(&narration), None);
    let app = FakeApp::answering(Ok(true));
    let result = call(root.path(), &app, json!({"id": id, "delivery": "inline"}));
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(
        text_of(&result),
        "The microphone audio track is not a WAV this server can cut (16-bit PCM or 32-bit float)."
    );
    assert!(app.requests.borrow().is_empty());
}

#[test]
fn auto_inlines_only_for_gemini_cli() {
    let root = TempRoot::new();
    let narration = pcm16_wav(48_000, 2, &samples(48_000, 2, 3.0, tone));
    let id = audio_recording(root.path(), 3, Some(&narration), None);
    let args = json!({"id": id, "from_ms": 500, "to_ms": 1_500, "delivery": "auto"});

    let app = FakeApp::answering(Ok(true));
    let gemini = call_as(root.path(), &app, GEMINI_CLI, "get_audio", args.clone());
    assert_eq!(inline_samples(&gemini).len(), 16_000);

    // Modern per-request clientInfo is honoured too.
    let replies = exchange(root.path(), &app, &[json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {
        "name": "get_audio", "arguments": args.clone(),
        "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": GEMINI_CLI, "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {}
        }
    }})]);
    assert_eq!(inline_samples(&replies[0]["result"]).len(), 16_000);

    for client in ["pi", "claude-code", "Gemini CLI", "gemini-cli-mcp-client-fork"] {
        let other = call_as(root.path(), &app, client, "get_audio", args.clone());
        assert_eq!(other["isError"], false, "{client}: {other}");
        assert_eq!(kinds(&other), vec!["text", "resource_link"], "{client}");
        assert!(!other.to_string().contains("\"data\""), "{client}: never inline");
        assert!(
            text_of(&other).ends_with(" The link covers the whole track; the requested range is 00:00.500 to 00:01.500."),
            "{client}: {other}"
        );
    }
    let details: Vec<String> = app
        .requests
        .borrow()
        .iter()
        .map(|r| match r {
            ControlRequest::AuthorizeShare { content: ShareContent::Audio, detail, .. } => detail.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    let inline = "microphone audio clip of \"Voice note\" from 00:00.500 to 00:01.500 (about 32 KB, inline 16 kHz mono WAV)";
    let link = "microphone audio file of \"Voice note\"";
    assert_eq!(details, vec![inline, inline, link, link, link, link]);
}

#[test]
fn auto_falls_back_to_the_link_without_a_range_or_over_the_cap() {
    let root = TempRoot::new();
    let narration = pcm16_wav(16_000, 1, &samples(16_000, 1, 1.0, tone));
    let id = audio_recording(root.path(), 90, Some(&narration), None);
    let path = recorder_library::RecordingPackage::new(root.path(), id.parse().unwrap()).narration();
    let (uri, size) = (file_uri(&path), narration.len());
    let hint = "For inline audio, pass `from_ms`/`to_ms` spanning at most 60 s.";
    let link = |caption: String| {
        json!({
            "resultType": "complete",
            "content": [
                {"type": "text", "text": caption},
                {
                    "type": "resource_link", "uri": uri, "name": "narration.wav", "title": "Voice note",
                    "description": format!("Audio (microphone) of recording {id}, 01:30.000"),
                    "mimeType": "audio/wav", "size": size,
                },
            ],
            "isError": false,
        })
        .to_string()
    };
    let base = format!("Audio (microphone) of \"Voice note\" (01:30.000, {size} bytes): {uri}");
    let app = FakeApp::answering(Ok(true));

    let missing = call_as(root.path(), &app, GEMINI_CLI, "get_audio", json!({"id": id, "delivery": "auto"}));
    assert_eq!(missing.to_string(), link(format!("{base} {hint}")));
    let over = call_as(
        root.path(),
        &app,
        GEMINI_CLI,
        "get_audio",
        json!({"id": id, "delivery": "auto", "from_ms": 0, "to_ms": 60_001}),
    );
    let ranged = " The link covers the whole track; the requested range is 00:00.000 to 01:00.001.";
    assert_eq!(over.to_string(), link(format!("{base}{ranged} {hint}")));
    let tail = call_as(root.path(), &app, GEMINI_CLI, "get_audio", json!({"id": id, "delivery": "auto", "from_ms": 20_000}));
    let ranged = " The link covers the whole track; the requested range is 00:20.000 to 01:30.000.";
    assert_eq!(tail.to_string(), link(format!("{base}{ranged} {hint}")));

    // A short recording without a range also links: auto never guesses a range.
    let short_root = TempRoot::new();
    let short = audio_recording(short_root.path(), 1, Some(&narration), None);
    let result = call_as(short_root.path(), &app, GEMINI_CLI, "get_audio", json!({"id": short, "delivery": "auto"}));
    assert_eq!(kinds(&result), vec!["text", "resource_link"], "{result}");
    assert!(text_of(&result).ends_with(hint), "{result}");

    // Every fallback asked for the link, never for a clip.
    let details: Vec<String> = app
        .requests
        .borrow()
        .iter()
        .map(|r| match r {
            ControlRequest::AuthorizeShare { content: ShareContent::Audio, detail, .. } => detail.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(details, vec!["microphone audio file of \"Voice note\""; 4]);

    // Explicit inline stays strict.
    let strict = FakeApp::answering(Ok(true));
    let result = call_as(root.path(), &strict, GEMINI_CLI, "get_audio", json!({"id": id, "delivery": "inline"}));
    assert_eq!(result["isError"], true, "{result}");
    assert!(text_of(&result).starts_with("Inline audio is limited to 60000 ms per call"), "{result}");
    assert!(strict.requests.borrow().is_empty());
}

#[test]
fn declined_inline_audio_discloses_nothing() {
    let root = TempRoot::new();
    let narration = pcm16_wav(48_000, 2, &samples(48_000, 2, 2.0, tone));
    let id = audio_recording(root.path(), 2, Some(&narration), None);
    for answer in [Ok(false), Err("pipe not found".to_string())] {
        let app = FakeApp::answering(answer);
        let result = call_as(root.path(), &app, GEMINI_CLI, "get_audio", json!({"id": id, "delivery": "inline", "to_ms": 1_000}));
        assert_eq!(result["isError"], true, "{result}");
        assert_eq!(kinds(&result), vec!["text"], "{result}");
        assert!(!result.to_string().contains("\"data\""), "{result}");
        assert!(!result.to_string().contains("narration.wav"), "{result}");
        assert!(text_of(&result).contains("Nothing was disclosed."), "{result}");
        assert_eq!(app.requests.borrow().len(), 1);
        assert!(matches!(
            &app.requests.borrow()[0],
            ControlRequest::AuthorizeShare { content: ShareContent::Audio, client, .. } if client == GEMINI_CLI
        ));
    }
}
