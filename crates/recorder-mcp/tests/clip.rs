//! `get_clip` through the public JSON-RPC loop: a bounded, keyframe-aligned
//! MP4 returned as an embedded `video/mp4` resource plus its disk path, with
//! approval required before any bytes are produced.

use recorder_library::{AudioSource, Finalization, Library, NewRecording, RecordingId};
use recorder_mcp::{AppControl, ControlRequest, Server, ShareContent};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "recorder-mcp-clip-delivery-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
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

struct Approvals {
    answers: RefCell<VecDeque<Result<bool, String>>>,
    requests: RefCell<Vec<ControlRequest>>,
}

impl Approvals {
    fn new(answers: Vec<Result<bool, String>>) -> Self {
        Self { answers: RefCell::new(answers.into_iter().collect()), requests: RefCell::default() }
    }
}

impl AppControl for Approvals {
    fn request(&self, request: &ControlRequest) -> Result<bool, String> {
        self.requests.borrow_mut().push(request.clone());
        self.answers.borrow_mut().pop_front().expect("unexpected approval prompt")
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
    let replies: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), cases.len());
    replies
        .into_iter()
        .enumerate()
        .map(|(i, reply)| {
            assert_eq!(reply["id"], i);
            assert!(reply.get("error").is_none(), "{reply}");
            reply["result"].clone()
        })
        .collect()
}

fn text_of(result: &Value) -> String {
    result["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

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

fn recording(
    root: &TempRoot,
    title: &str,
    source: &str,
    encoder: &str,
    duration_ms: u64,
    video: Option<&[u8]>,
) -> RecordingId {
    let library = Library::open(root.path()).unwrap();
    let package = library
        .create_recording(NewRecording {
            title: title.into(),
            source: source.into(),
            audio: vec![AudioSource::Microphone],
        })
        .unwrap();
    if let Some(bytes) = video {
        std::fs::write(package.video(), bytes).unwrap();
    }
    library
        .finalize(
            package.id(),
            Finalization {
                duration: Duration::from_millis(duration_ms),
                encoder: encoder.into(),
                frames_written: 120,
                frames_dropped: 0,
            },
        )
        .unwrap();
    package.id()
}

fn clip_path(id: &RecordingId, from: u64, to: u64) -> PathBuf {
    std::env::temp_dir()
        .join("video-prompting-clips")
        .join(std::process::id().to_string())
        .join(format!("{id}-{from}-{to}.mp4"))
}

fn wrap(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = u32::try_from(8 + payload.len()).unwrap();
    let mut out = size.to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    out
}

fn mvhd(timescale: u32, duration: u32) -> Vec<u8> {
    let mut payload = vec![0u8; 100];
    payload[12..16].copy_from_slice(&timescale.to_be_bytes());
    payload[16..20].copy_from_slice(&duration.to_be_bytes());
    payload[20..24].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    wrap(b"mvhd", &payload)
}

fn tkhd(track_id: u32, duration: u32) -> Vec<u8> {
    let mut payload = vec![0u8; 84];
    payload[12..16].copy_from_slice(&track_id.to_be_bytes());
    payload[20..24].copy_from_slice(&duration.to_be_bytes());
    wrap(b"tkhd", &payload)
}

fn mdhd(timescale: u32, duration: u32) -> Vec<u8> {
    let mut payload = vec![0u8; 32];
    payload[12..16].copy_from_slice(&timescale.to_be_bytes());
    payload[16..20].copy_from_slice(&duration.to_be_bytes());
    wrap(b"mdhd", &payload)
}

fn hdlr(handler: &[u8; 4]) -> Vec<u8> {
    let mut payload = vec![0u8; 24];
    payload[8..12].copy_from_slice(handler);
    wrap(b"hdlr", &payload)
}

fn stts(durations: &[u32]) -> Vec<u8> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &duration in durations {
        match runs.last_mut() {
            Some((count, delta)) if *delta == duration => *count += 1,
            _ => runs.push((1, duration)),
        }
    }
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (count, delta) in runs {
        payload.extend_from_slice(&count.to_be_bytes());
        payload.extend_from_slice(&delta.to_be_bytes());
    }
    wrap(b"stts", &payload)
}

fn stss(numbers: &[u32]) -> Vec<u8> {
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(&(numbers.len() as u32).to_be_bytes());
    for number in numbers {
        payload.extend_from_slice(&number.to_be_bytes());
    }
    wrap(b"stss", &payload)
}

fn stsc(chunks: &[u32]) -> Vec<u8> {
    let mut entries: Vec<(u32, u32, u32)> = Vec::new();
    for (index, &count) in chunks.iter().enumerate() {
        if entries.last().is_none_or(|last| last.1 != count) {
            entries.push((index as u32 + 1, count, 1));
        }
    }
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (first, count, desc) in entries {
        payload.extend_from_slice(&first.to_be_bytes());
        payload.extend_from_slice(&count.to_be_bytes());
        payload.extend_from_slice(&desc.to_be_bytes());
    }
    wrap(b"stsc", &payload)
}

fn stsz(sizes: &[u32]) -> Vec<u8> {
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
    for size in sizes {
        payload.extend_from_slice(&size.to_be_bytes());
    }
    wrap(b"stsz", &payload)
}

fn stco(offsets: &[u32]) -> Vec<u8> {
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(&(offsets.len() as u32).to_be_bytes());
    for offset in offsets {
        payload.extend_from_slice(&offset.to_be_bytes());
    }
    wrap(b"stco", &payload)
}

fn chunk_counts(samples: usize, per_chunk: usize) -> Vec<u32> {
    let mut counts = Vec::new();
    let mut left = samples;
    while left > 0 {
        let count = left.min(per_chunk);
        counts.push(count as u32);
        left -= count;
    }
    counts
}

fn chunk_offsets(start: usize, counts: &[u32], sizes: &[u32]) -> Vec<u32> {
    let mut offsets = Vec::new();
    let mut at = start;
    let mut index = 0usize;
    for &count in counts {
        offsets.push(u32::try_from(at).unwrap());
        for _ in 0..count {
            at += sizes[index] as usize;
            index += 1;
        }
    }
    assert_eq!(index, sizes.len());
    offsets
}

struct TrackSpec<'a> {
    handler: [u8; 4],
    track_id: u32,
    timescale: u32,
    durations: &'a [u32],
    sizes: &'a [u32],
    chunks: &'a [u32],
    chunk_offsets: &'a [u32],
    stss: Option<&'a [u32]>,
}

fn trak(spec: &TrackSpec<'_>) -> Vec<u8> {
    let duration: u32 = spec.durations.iter().sum();
    let mut stbl_payload = Vec::new();
    stbl_payload.extend_from_slice(&wrap(b"stsd", &[0u8; 8]));
    stbl_payload.extend_from_slice(&stts(spec.durations));
    if let Some(numbers) = spec.stss {
        stbl_payload.extend_from_slice(&stss(numbers));
    }
    stbl_payload.extend_from_slice(&stsc(spec.chunks));
    stbl_payload.extend_from_slice(&stsz(spec.sizes));
    stbl_payload.extend_from_slice(&stco(spec.chunk_offsets));
    let stbl = wrap(b"stbl", &stbl_payload);
    let minf = wrap(b"minf", &stbl);
    let mut mdia_payload = mdhd(spec.timescale, duration);
    mdia_payload.extend_from_slice(&hdlr(&spec.handler));
    mdia_payload.extend_from_slice(&minf);
    let mdia = wrap(b"mdia", &mdia_payload);
    let mut trak_payload = tkhd(spec.track_id, duration * 1000 / spec.timescale);
    trak_payload.extend_from_slice(&mdia);
    wrap(b"trak", &trak_payload)
}

/// 12 s MP4 with a 10 fps video track (100 ms frames, a keyframe every 10
/// samples = 1 s) and a matching 48 kHz audio track, in the recorder's layout.
fn synthetic_mp4() -> Vec<u8> {
    let (video_samples, audio_samples) = (120usize, 1200usize);
    let ftyp = wrap(b"ftyp", b"isom\0\0\0\0isomiso2mp41");
    let video_durations = vec![100u32; video_samples];
    let video_sizes: Vec<u32> = (0..video_samples).map(|i| 9 + (i % 4) as u32).collect();
    let audio_durations = vec![480u32; audio_samples];
    let audio_sizes: Vec<u32> = (0..audio_samples).map(|i| 6 + (i % 3) as u32).collect();
    let video_chunks = chunk_counts(video_samples, 10);
    let audio_chunks = chunk_counts(audio_samples, 20);
    let video_total: usize = video_sizes.iter().map(|&size| size as usize).sum();
    let audio_total: usize = audio_sizes.iter().map(|&size| size as usize).sum();
    let data_start = ftyp.len() + 8;
    let video_offsets = chunk_offsets(data_start, &video_chunks, &video_sizes);
    let audio_offsets = chunk_offsets(data_start + video_total, &audio_chunks, &audio_sizes);
    let sync: Vec<u32> = (0..video_samples).step_by(10).map(|i| i as u32 + 1).collect();
    let video_trak = trak(&TrackSpec {
        handler: *b"vide",
        track_id: 1,
        timescale: 1000,
        durations: &video_durations,
        sizes: &video_sizes,
        chunks: &video_chunks,
        chunk_offsets: &video_offsets,
        stss: Some(&sync),
    });
    let audio_trak = trak(&TrackSpec {
        handler: *b"soun",
        track_id: 2,
        timescale: 48_000,
        durations: &audio_durations,
        sizes: &audio_sizes,
        chunks: &audio_chunks,
        chunk_offsets: &audio_offsets,
        stss: None,
    });
    let mut moov_payload = mvhd(1000, 12_000);
    moov_payload.extend_from_slice(&video_trak);
    moov_payload.extend_from_slice(&audio_trak);
    let moov = wrap(b"moov", &moov_payload);

    let mut mdat = Vec::with_capacity(8 + video_total + audio_total);
    mdat.extend_from_slice(&u32::try_from(8 + video_total + audio_total).unwrap().to_be_bytes());
    mdat.extend_from_slice(b"mdat");
    mdat.extend(std::iter::repeat_n(0x5au8, video_total + audio_total));

    let mut file = ftyp;
    file.extend_from_slice(&mdat);
    file.extend_from_slice(&moov);
    file
}

#[test]
fn approved_clip_returns_embedded_mp4_and_matching_disk_path() {
    let root = TempRoot::new();
    let id = recording(&root, "Demo", "Monitor 1", "test", 12_000, Some(&synthetic_mp4()));
    let app = Approvals::new(vec![Ok(true)]);

    let replies = calls(root.path(), &app, &[(
        "get_clip",
        json!({"id": id, "from_ms": 1500, "to_ms": 3500}),
    )]);
    let reply = &replies[0];
    assert_eq!(reply["resultType"], "complete");
    assert_eq!(reply["isError"], false);
    assert!(text_of(reply).contains("Video clip of \"Demo\""), "{reply}");

    // The request starts at the preceding keyframe (1000 ms) and ends at 3500 ms.
    let facts = &reply["structuredContent"];
    assert_eq!(facts["from_ms"], 1000);
    assert_eq!(facts["to_ms"], 3500);
    assert_eq!(facts["duration_ms"], 2500);
    let bytes = facts["bytes"].as_u64().unwrap() as usize;
    let path = facts["path"].as_str().unwrap();
    assert!(text_of(reply).contains(path), "{reply}");

    let content = reply["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "{reply}");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[1]["type"], "resource");
    let resource = &content[1]["resource"];
    assert_eq!(resource["mimeType"], "video/mp4");
    let uri = resource["uri"].as_str().unwrap();
    assert!(uri.starts_with("file:///"), "{uri}");
    assert!(uri.ends_with(".mp4"), "{uri}");
    assert!(uri.ends_with(path.rsplit(['/', '\\']).next().unwrap()), "{uri}");

    let blob = decode_base64(resource["blob"].as_str().unwrap());
    assert_eq!(blob.len(), bytes);
    assert_eq!(&blob[4..8], b"ftyp");
    assert_eq!(std::fs::read(path).unwrap(), blob);
    let _ = std::fs::remove_file(path);

    let requests = app.requests.borrow();
    assert_eq!(requests.len(), 1);
    let ControlRequest::AuthorizeShare { client, recording_id, recording_title, content, detail } =
        &requests[0]
    else {
        panic!("unexpected request: {:?}", requests[0]);
    };
    assert_eq!(client, "unknown client");
    assert_eq!(recording_id, &id.to_string());
    assert_eq!(recording_title, "Demo");
    assert_eq!(*content, ShareContent::Video);
    let kb = bytes.div_ceil(1024);
    assert_eq!(
        detail,
        &format!("video clip of \"Demo\" from 00:01.000 to 00:03.500 (2500 ms, about {kb} KB, embedded MP4)")
    );
}

#[test]
fn invalid_clip_requests_fail_before_approval() {
    let root = TempRoot::new();
    let id = recording(&root, "Demo", "Monitor 1", "test", 12_000, Some(&synthetic_mp4()));
    let broken = recording(&root, "Broken", "Monitor 1", "test", 8_000, Some(b"not an mp4"));
    let missing = recording(&root, "Missing", "Monitor 1", "test", 5_000, None);
    let audio = recording(
        &root,
        "Voice note",
        "audio only (microphone + system)",
        "audio-only (wav)",
        12_000,
        None,
    );
    let app = Approvals::new(vec![]);

    let cases: Vec<(Value, String)> = vec![
        (json!({"id": id, "to_ms": 3000}), "missing required argument `from_ms`".into()),
        (json!({"id": id, "from_ms": 0}), "missing required argument `to_ms`".into()),
        (
            json!({"id": id, "from_ms": -1, "to_ms": 3000}),
            "`from_ms` must be a non-negative integer (milliseconds)".into(),
        ),
        (
            json!({"id": id, "from_ms": 3000, "to_ms": 3000}),
            "`to_ms` must be greater than `from_ms`".into(),
        ),
        (
            json!({"id": id, "from_ms": 4000, "to_ms": 3000}),
            "`to_ms` must be greater than `from_ms`".into(),
        ),
        (
            json!({"id": id, "from_ms": 0, "to_ms": 60_001}),
            "Video clips are limited to 60000 ms per call; 00:00.000 to 01:00.001 is 60001 ms. \
             Pass `from_ms`/`to_ms` spanning at most 60000 ms, or use get_frames."
                .into(),
        ),
        (
            json!({"id": id, "from_ms": 12_000, "to_ms": 12_500}),
            "`from_ms` 12000 is at or after the end of the recording (12000 ms)".into(),
        ),
        (
            json!({"id": id, "from_ms": 11_500, "to_ms": 12_100}),
            "`to_ms` 12100 is after the end of the recording (12000 ms)".into(),
        ),
        (
            json!({"id": broken, "from_ms": 0, "to_ms": 1000}),
            "The video clip could not be extracted; details are in the server log.".into(),
        ),
        (
            json!({"id": missing, "from_ms": 0, "to_ms": 1000}),
            format!("Recording {missing} has no video file."),
        ),
        (
            json!({"id": audio, "from_ms": 0, "to_ms": 1000}),
            format!("Recording {audio} is audio-only and has no video file."),
        ),
    ];
    let prepared: Vec<(&str, Value)> =
        cases.iter().map(|(args, _)| ("get_clip", args.clone())).collect();
    let replies = calls(root.path(), &app, &prepared);
    for ((args, expected), reply) in cases.iter().zip(&replies) {
        assert_eq!(reply["isError"], true, "{args}: {reply}");
        assert_eq!(text_of(reply), *expected, "{args}");
        assert!(reply.get("structuredContent").is_none(), "{args}: {reply}");
    }
    assert!(app.requests.borrow().is_empty(), "invalid calls must not ask the user");
    assert!(!clip_path(&broken, 0, 1000).exists());
    assert!(!clip_path(&id, 0, 60_001).exists());
}

#[test]
fn declined_or_unreachable_clip_discloses_nothing() {
    let root = TempRoot::new();
    let id = recording(&root, "Demo", "Monitor 1", "test", 12_000, Some(&synthetic_mp4()));

    for (answer, prefix) in [
        (Ok(false), "The user declined to share the "),
        (Err("pipe not found".to_string()), "Could not ask the user to approve sharing the "),
    ] {
        let app = Approvals::new(vec![answer]);
        let replies = calls(root.path(), &app, &[(
            "get_clip",
            json!({"id": id, "from_ms": 1500, "to_ms": 3500}),
        )]);
        let reply = &replies[0];
        assert_eq!(reply["isError"], true, "{reply}");
        assert!(reply.get("structuredContent").is_none(), "{reply}");
        assert_eq!(reply["content"].as_array().unwrap().len(), 1, "{reply}");
        assert_eq!(reply["content"][0]["type"], "text");
        assert!(!reply.to_string().contains("blob"), "{reply}");
        assert!(!reply.to_string().contains("video-prompting-clips"), "{reply}");

        let requests = app.requests.borrow();
        let ControlRequest::AuthorizeShare { content, detail, .. } = &requests[0] else {
            panic!("unexpected request: {:?}", requests[0]);
        };
        assert_eq!(*content, ShareContent::Video);
        assert!(detail.starts_with("video clip of \"Demo\" from 00:01.000 to 00:03.500 ("), "{detail}");
        let text = text_of(reply);
        assert!(text.starts_with(prefix), "{text}");
        assert!(text.contains(detail.as_str()), "{text}");
        assert!(text.ends_with("Nothing was disclosed."), "{text}");
    }
    assert!(!clip_path(&id, 1500, 3500).exists());
    assert!(!clip_path(&id, 1000, 3500).exists());
}

#[test]
fn get_clip_is_advertised_with_the_contract_schema() {
    let root = TempRoot::new();
    let app = Approvals::new(vec![]);
    let replies = calls(root.path(), &app, &[("", json!({}))]);
    let tools = replies[0]["tools"].as_array().unwrap();
    let clip = tools.iter().find(|tool| tool["name"] == "get_clip").expect("get_clip listed");
    assert_eq!(clip["inputSchema"]["required"], json!(["id", "from_ms", "to_ms"]));
    assert_eq!(clip["inputSchema"]["additionalProperties"], false);
    assert_eq!(clip["inputSchema"]["properties"]["from_ms"]["minimum"], 0);
    assert_eq!(clip["inputSchema"]["properties"]["to_ms"]["minimum"], 0);
    assert_eq!(clip["inputSchema"]["properties"]["id"]["type"], "string");
    assert!(app.requests.borrow().is_empty());
}
