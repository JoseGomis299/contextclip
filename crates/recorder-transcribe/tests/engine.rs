use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use recorder_transcribe::{
    AudioSource, EngineBackend, EngineNotice, EngineProfile, LiveUpdate, LiveWhisper,
    SERVER_FILE_NAME, TranscriptSegment, TranscriptionRequest, TranscriptionStatus,
    TranscriptionStep, WhisperConfig, WhisperEngine,
};

const WAIT: Duration = Duration::from_secs(10);

/// Pure-std fake `whisper-server` compiled once per test binary into
/// `CARGO_TARGET_TMPDIR`. Behavior is controlled by lines in the `-m <model>`
/// file so parallel tests never share environment variables.
const FAKE_SERVER_SRC: &str = r##"
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

fn append_line(path: &PathBuf, line: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_str.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_len);
    Some((method, path, headers, body))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let mut i = 0;
    let end = haystack.len() - needle.len();
    while i <= end {
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_multipart(content_type: &str, body: &[u8]) -> (HashMap<String, String>, Vec<u8>) {
    let mut fields = HashMap::new();
    let mut file_bytes = Vec::new();
    let boundary = match content_type.split("boundary=").nth(1) {
        Some(b) => b.trim().trim_matches('"').to_string(),
        None => return (fields, file_bytes),
    };
    let delim = format!("--{boundary}").into_bytes();
    let mut pos = 0;
    while let Some(rel) = find_subslice(&body[pos..], &delim) {
        let start = pos + rel + delim.len();
        if body[start..].starts_with(b"--") {
            break;
        }
        let part_start = if body[start..].starts_with(b"\r\n") { start + 2 } else { start };
        let next = match find_subslice(&body[part_start..], &delim) {
            Some(p) => part_start + p,
            None => body.len(),
        };
        let mut part = &body[part_start..next];
        if part.ends_with(b"\r\n") {
            part = &part[..part.len() - 2];
        }
        if let Some(hdr_end) = find_subslice(part, b"\r\n\r\n") {
            let hdr = String::from_utf8_lossy(&part[..hdr_end]);
            let val = &part[hdr_end + 4..];
            if let Some(name_part) = hdr.split("name=\"").nth(1) {
                if let Some(name) = name_part.split('"').next() {
                    if name == "file" {
                        file_bytes = val.to_vec();
                    } else {
                        fields.insert(name.to_string(), String::from_utf8_lossy(val).to_string());
                    }
                }
            }
        }
        pos = next;
    }
    (fields, file_bytes)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 8080;
    let mut inference_path = "/inference".to_string();
    let mut model_path = PathBuf::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--host" if i + 1 < args.len() => { host = args[i + 1].clone(); i += 2; }
            "--port" if i + 1 < args.len() => { port = args[i + 1].parse().unwrap_or(8080); i += 2; }
            "--inference-path" if i + 1 < args.len() => { inference_path = args[i + 1].clone(); i += 2; }
            "-m" if i + 1 < args.len() => { model_path = PathBuf::from(&args[i + 1]); i += 2; }
            _ => { i += 1; }
        }
    }
    let dir = model_path.parent().map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let mut mode = String::from("ok");
    if let Ok(cfg) = fs::read_to_string(&model_path) {
        for line in cfg.lines() {
            if let Some(m) = line.strip_prefix("mode=") {
                mode = m.trim().to_string();
            }
        }
    }
    append_line(&dir.join("server-spawns.log"), &args[1..].join(" "));

    if mode == "exit_on_start" {
        eprintln!("simulated CUDA init failure");
        std::process::exit(42);
    }
    if mode == "hang_on_start" {
        eprintln!("hanging before bind");
        loop {
            append_line(&dir.join("server-alive.log"), "x");
            thread::sleep(Duration::from_millis(25));
        }
    }

    let listener = TcpListener::bind(format!("{host}:{port}")).expect("bind failed");
    if mode == "heartbeat" {
        let alive_path = dir.join("server-alive.log");
        thread::spawn(move || loop {
            append_line(&alive_path, "x");
            thread::sleep(Duration::from_millis(20));
        });
    }

    let mut req_count: usize = 0;
    for incoming in listener.incoming() {
        let Ok(mut stream) = incoming else { continue };
        let Some((method, path, headers, body)) = read_http_request(&mut stream) else { continue };
        if method == "GET" && path == "/health" {
            let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}";
            let _ = stream.write_all(resp);
            continue;
        }
        if method == "POST" && path == inference_path {
            req_count += 1;
            let ct = headers.get("content-type").cloned().unwrap_or_default();
            let (fields, wav) = parse_multipart(&ct, &body);
            let is_wav = wav.len() >= 44 && &wav[0..4] == b"RIFF" && &wav[8..12] == b"WAVE";
            let mut summary: Vec<String> = fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
            summary.sort();
            append_line(
                &dir.join("server-requests.log"),
                &format!("req={req_count} wav_ok={is_wav} wav_len={} {}", wav.len(), summary.join(" ")),
            );

            if mode == "crash_on_second" && req_count == 2 {
                eprintln!("simulated crash on second request");
                std::process::exit(139);
            }
            if mode == "http_500" {
                let err = b"{\"error\":\"internal server failure\"}";
                let resp = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    err.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(err);
                continue;
            }
            if mode == "hang_on_inference" {
                eprintln!("inference hung");
                loop {
                    append_line(&dir.join("server-alive.log"), "x");
                    thread::sleep(Duration::from_millis(25));
                }
            }
            let payload = format!(
                r#"{{"task":"transcribe","language":"auto","detected_language":"es","duration":1.5,"text":"server req {req_count}","segments":[{{"id":0,"start":0.25,"end":1.25,"text":" server req {req_count} "}}]}}"#
            );
            if mode == "chunked" {
                let b = payload.as_bytes();
                let mid = b.len() / 2;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                    mid,
                    std::str::from_utf8(&b[..mid]).unwrap(),
                    b.len() - mid,
                    std::str::from_utf8(&b[mid..]).unwrap(),
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            continue;
        }
        let resp = b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found";
        let _ = stream.write_all(resp);
    }
}
"##;

fn compiled_fake_server() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        std::fs::create_dir_all(&tmp).unwrap();
        let src = tmp.join("fake_whisper_server.rs");
        let bin = tmp.join(format!("fake_{SERVER_FILE_NAME}"));
        let up_to_date = bin.is_file()
            && std::fs::read_to_string(&src).ok().as_deref() == Some(FAKE_SERVER_SRC);
        if !up_to_date {
            std::fs::write(&src, FAKE_SERVER_SRC).unwrap();
            let rustc = Path::new(env!("CARGO"))
                .with_file_name(if cfg!(windows) { "rustc.exe" } else { "rustc" });
            let out = Command::new(&rustc)
                .args(["--edition", "2021", "-C", "opt-level=0", "-o"])
                .arg(&bin)
                .arg(&src)
                .output()
                .unwrap_or_else(|e| panic!("failed to invoke {rustc:?}: {e}"));
            assert!(
                out.status.success(),
                "compiling fake whisper-server failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        bin
    })
}

fn write_test_wav(path: &Path) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    for i in 0..4_800 {
        let v = ((i as f32 / 100.0).sin() * 0.2 * 32767.0) as i16;
        writer.write_sample(v).unwrap();
        writer.write_sample(v).unwrap();
    }
    writer.finalize().unwrap();
}

fn write_fake_cli(dir: &Path) -> PathBuf {
    let here = dir.display().to_string();
    let (name, body) = if cfg!(windows) {
        (
            "whisper-cli.cmd",
            format!(
                "@echo off\r\nset \"OUT=%~7\"\r\n>> \"{here}\\cli-calls.log\" echo called\r\n\
                 > \"%OUT%.json\" echo {{\"result\":{{\"language\":\"es\"}},\"transcription\":[{{\"offsets\":{{\"from\":100,\"to\":900}},\"text\":\" cli fallback \"}}]}}\r\nexit /b 0\r\n"
            ),
        )
    } else {
        (
            "whisper-cli",
            format!(
                "#!/bin/sh\necho called >> \"{here}/cli-calls.log\"\n\
                 printf '%s' '{{\"result\":{{\"language\":\"es\"}},\"transcription\":[{{\"offsets\":{{\"from\":100,\"to\":900}},\"text\":\" cli fallback \"}}]}}' > \"$7.json\"\n"
            ),
        )
    };
    let cli = dir.join(name);
    std::fs::write(&cli, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    cli
}

fn setup_engine_dir(
    with_server: bool,
    server_mode: &str,
    with_vad: bool,
) -> (tempfile::TempDir, WhisperConfig, TranscriptionRequest) {
    let dir = tempfile::tempdir().unwrap();
    let cli = write_fake_cli(dir.path());
    if with_server {
        let server_dst = dir.path().join(SERVER_FILE_NAME);
        std::fs::copy(compiled_fake_server(), &server_dst).unwrap();
    }
    let model = dir.path().join("ggml-tiny-q5_1.bin");
    std::fs::write(&model, format!("mode={server_mode}\n")).unwrap();
    let mut config = WhisperConfig::new(cli, model);
    config.timeout = Duration::from_secs(5);
    if with_vad {
        let vad = dir.path().join("ggml-silero-v6.2.0.bin");
        std::fs::write(&vad, b"fake silero vad").unwrap();
        config.vad_model = Some(vad);
    }
    let wav = dir.path().join("input.wav");
    write_test_wav(&wav);
    let request = TranscriptionRequest {
        wav,
        source: AudioSource::Microphone,
        media_origin: Duration::from_millis(1_000),
    };
    (dir, config, request)
}

fn wait_for<T>(why: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(v) = poll() {
            return v;
        }
        assert!(started.elapsed() < WAIT, "{why}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn persistent_server_reuses_one_process_across_preview_and_final_requests() {
    let (dir, config, request) = setup_engine_dir(true, "ok", true);
    let engine = WhisperEngine::new(config.clone());

    assert_eq!(engine.warm_up(), EngineBackend::Server);
    assert_eq!(engine.backend(), EngineBackend::Server);
    assert_eq!(engine.take_notice(), None);

    // 1. Preview profile request
    let mut steps = Vec::new();
    let s1 = engine
        .transcribe_profile(&request, EngineProfile::Preview, |s| steps.push(s))
        .unwrap();
    assert_eq!(
        steps,
        [
            TranscriptionStep::CheckingInstallation,
            TranscriptionStep::NormalizingAudio,
            TranscriptionStep::RunningWhisper,
            TranscriptionStep::ReadingOutput,
        ]
    );
    assert_eq!(
        s1,
        TranscriptionStatus::Completed(recorder_transcribe::Transcript {
            language: Some("es".to_owned()),
            segments: vec![TranscriptSegment {
                start_ms: 1_250,
                end_ms: 2_250,
                source: AudioSource::Microphone,
                text: "server req 1".to_owned(),
            }],
        })
    );

    // 2. Final profile request
    let s2 = engine.transcribe(&request).unwrap();
    assert!(matches!(s2, TranscriptionStatus::Completed(ref t) if t.segments[0].text == "server req 2"));

    // 3. Direct PCM request
    let pcm = vec![0.25f32; 16_000];
    let t3 = engine
        .transcribe_pcm(&pcm, 1, 16_000, AudioSource::System, Duration::from_secs(5), EngineProfile::Preview, None)
        .unwrap()
        .unwrap();
    assert_eq!(t3.segments[0].text, "server req 3");
    assert_eq!(t3.segments[0].start_ms, 5_250);
    assert_eq!(t3.segments[0].source, AudioSource::System);

    // Verify ONE server spawn served all 3 requests, CLI was never invoked.
    let spawns = std::fs::read_to_string(dir.path().join("server-spawns.log")).unwrap();
    let spawn_lines: Vec<_> = spawns.lines().collect();
    assert_eq!(spawn_lines.len(), 1, "expected exactly 1 server spawn: {spawn_lines:?}");
    let args = spawn_lines[0];
    assert!(args.contains("--host 127.0.0.1"), "must bind 127.0.0.1 only: {args}");
    assert!(args.contains("--inference-path /vp-"), "must use random /vp- path: {args}");
    assert!(args.contains("--vad") && args.contains("-vm"), "must pass VAD flags: {args}");
    assert!(!dir.path().join("cli-calls.log").exists(), "CLI should not run when server succeeds");

    let reqs = std::fs::read_to_string(dir.path().join("server-requests.log")).unwrap();
    let req_lines: Vec<_> = reqs.lines().collect();
    assert_eq!(req_lines.len(), 3, "expected 3 requests: {req_lines:?}");
    assert!(req_lines[0].contains("wav_ok=true"), "{}", req_lines[0]);
    assert!(req_lines[0].contains("beam_size=1") && req_lines[0].contains("audio_ctx=256") && req_lines[0].contains("temperature_inc=0.0"), "{}", req_lines[0]);
    assert!(req_lines[1].contains("beam_size=5") && req_lines[1].contains("best_of=5") && req_lines[1].contains("audio_ctx=0"), "{}", req_lines[1]);

    // A second engine must choose a distinct random inference path.
    let engine2 = WhisperEngine::new(config);
    assert_eq!(engine2.warm_up(), EngineBackend::Server);
    let spawns2 = std::fs::read_to_string(dir.path().join("server-spawns.log")).unwrap();
    let lines2: Vec<_> = spawns2.lines().collect();
    assert_eq!(lines2.len(), 2);
    let path_of = |line: &str| {
        line.split_whitespace()
            .skip_while(|&a| a != "--inference-path")
            .nth(1)
            .unwrap()
            .to_owned()
    };
    let p1 = path_of(lines2[0]);
    let p2 = path_of(lines2[1]);
    assert_ne!(p1, p2, "inference paths must be unique per session");
    assert!(p1.len() >= 36, "inference path should carry 128-bit hex entropy: {p1}");
}

#[test]
fn decodes_chunked_server_responses() {
    let (_dir, config, request) = setup_engine_dir(true, "chunked", false);
    let engine = WhisperEngine::new(config);
    let status = engine.transcribe(&request).unwrap();
    assert!(matches!(status, TranscriptionStatus::Completed(ref t) if t.segments[0].text == "server req 1"));
    assert_eq!(engine.backend(), EngineBackend::Server);
}

#[test]
fn missing_server_falls_back_to_cli_and_emits_notice_once() {
    let (dir, config, request) = setup_engine_dir(false, "ok", false);
    let engine = WhisperEngine::new(config.clone());
    assert_eq!(engine.backend(), EngineBackend::Cli);

    let status = engine.transcribe(&request).unwrap();
    assert!(matches!(status, TranscriptionStatus::Completed(ref t) if t.segments[0].text == "cli fallback"));
    assert_eq!(engine.take_notice(), Some(EngineNotice::ServerNotFound { path: config.server_path() }));
    assert_eq!(engine.take_notice(), None, "notice must only be emitted once");

    let status2 = engine.transcribe(&request).unwrap();
    assert!(matches!(status2, TranscriptionStatus::Completed(ref t) if t.segments[0].text == "cli fallback"));
    assert_eq!(engine.take_notice(), None);
    assert_eq!(std::fs::read_to_string(dir.path().join("cli-calls.log")).unwrap().lines().count(), 2);
}

#[test]
fn server_startup_failure_falls_back_to_cli_and_emits_notice_once() {
    let (dir, config, request) = setup_engine_dir(true, "exit_on_start", false);
    let engine = WhisperEngine::new(config);

    let status = engine.transcribe(&request).unwrap();
    assert!(matches!(status, TranscriptionStatus::Completed(ref t) if t.segments[0].text == "cli fallback"));
    assert_eq!(engine.backend(), EngineBackend::Cli);
    match engine.take_notice() {
        Some(EngineNotice::ServerFallback { reason }) => {
            assert!(reason.contains("42") || reason.contains("CUDA"), "reason: {reason:?}");
        }
        other => panic!("expected ServerFallback notice, got {other:?}"),
    }
    assert_eq!(engine.take_notice(), None);

    // Second request must go straight to CLI without re-spawning the failing server.
    assert!(matches!(engine.transcribe(&request).unwrap(), TranscriptionStatus::Completed(_)));
    assert_eq!(std::fs::read_to_string(dir.path().join("server-spawns.log")).unwrap().lines().count(), 1);
    assert_eq!(std::fs::read_to_string(dir.path().join("cli-calls.log")).unwrap().lines().count(), 2);
}

#[test]
fn server_mid_session_crash_falls_back_to_cli_without_failing_request() {
    let (dir, config, request) = setup_engine_dir(true, "crash_on_second", false);
    let engine = WhisperEngine::new(config);

    // First request succeeds on persistent server.
    let s1 = engine.transcribe(&request).unwrap();
    assert!(matches!(s1, TranscriptionStatus::Completed(ref t) if t.segments[0].text == "server req 1"));
    assert_eq!(engine.backend(), EngineBackend::Server);

    // Second request crashes server -> transparent CLI fallback!
    let s2 = engine.transcribe(&request).unwrap();
    assert!(matches!(s2, TranscriptionStatus::Completed(ref t) if t.segments[0].text == "cli fallback"));
    assert_eq!(engine.backend(), EngineBackend::Cli);
    assert!(matches!(engine.take_notice(), Some(EngineNotice::ServerFallback { .. })));
    assert_eq!(engine.take_notice(), None);

    // Third request uses CLI directly.
    let s3 = engine.transcribe(&request).unwrap();
    assert!(matches!(s3, TranscriptionStatus::Completed(ref t) if t.segments[0].text == "cli fallback"));
    assert_eq!(std::fs::read_to_string(dir.path().join("cli-calls.log")).unwrap().lines().count(), 2);
}

#[test]
fn server_http_error_falls_back_to_cli() {
    let (_dir, config, request) = setup_engine_dir(true, "http_500", false);
    let engine = WhisperEngine::new(config);
    let status = engine.transcribe(&request).unwrap();
    assert!(matches!(status, TranscriptionStatus::Completed(ref t) if t.segments[0].text == "cli fallback"));
    assert_eq!(engine.backend(), EngineBackend::Cli);
    match engine.take_notice() {
        Some(EngineNotice::ServerFallback { reason }) => {
            assert!(reason.contains("500"), "expected HTTP 500 in reason: {reason:?}");
        }
        other => panic!("expected ServerFallback, got {other:?}"),
    }
}

#[test]
fn server_timeout_kills_and_reaps_process_and_falls_back_to_cli() {
    let (dir, mut config, request) = setup_engine_dir(true, "hang_on_inference", false);
    config.timeout = Duration::from_millis(500);
    let engine = WhisperEngine::new(config);

    let status = engine.transcribe(&request).unwrap();
    assert!(matches!(status, TranscriptionStatus::Completed(ref t) if t.segments[0].text == "cli fallback"));
    assert_eq!(engine.backend(), EngineBackend::Cli);
    assert!(matches!(engine.take_notice(), Some(EngineNotice::ServerFallback { .. })));

    // Verify the hung server was actually killed and is no longer writing heartbeats.
    let alive = dir.path().join("server-alive.log");
    let len_after = std::fs::metadata(&alive).map(|m| m.len()).unwrap_or(0);
    thread::sleep(Duration::from_millis(200));
    let len_later = std::fs::metadata(&alive).map(|m| m.len()).unwrap_or(0);
    assert_eq!(len_after, len_later, "hung server process kept running after timeout");
}

#[test]
fn dropping_engine_kills_and_reaps_running_server_before_returning() {
    let (dir, config, _request) = setup_engine_dir(true, "heartbeat", false);
    let engine = WhisperEngine::new(config);
    assert_eq!(engine.warm_up(), EngineBackend::Server);

    let alive = dir.path().join("server-alive.log");
    wait_for("fake server did not emit heartbeat", || {
        std::fs::metadata(&alive).ok().filter(|m| m.len() > 0)
    });
    drop(engine);

    let len_after_drop = std::fs::metadata(&alive).unwrap().len();
    thread::sleep(Duration::from_millis(250));
    assert_eq!(
        std::fs::metadata(&alive).unwrap().len(),
        len_after_drop,
        "whisper-server kept running after WhisperEngine::drop"
    );
}

#[test]
fn live_whisper_shares_persistent_engine_with_final_pass() {
    let (dir, config, request) = setup_engine_dir(true, "ok", false);
    let engine = Arc::new(WhisperEngine::new(config));
    let live = LiveWhisper::start_with_engine(Arc::clone(&engine), AudioSource::Microphone).unwrap();

    let pcm = vec![0.25f32; 16_000 * 4];
    assert!(live.try_push(&pcm, 16_000, 1, Duration::from_secs(2)));
    let update = wait_for("no preview update from shared engine", || live.try_update());
    match update {
        LiveUpdate::Transcript(t) => {
            assert_eq!(t.segments[0].text, "server req 1");
            assert_eq!(t.segments[0].start_ms, 2_250);
        }
        other => panic!("expected Transcript, got {other:?}"),
    }
    drop(live);

    // Final archive pass reuses the exact same already-warm server process!
    let final_status = engine.transcribe(&request).unwrap();
    assert!(matches!(final_status, TranscriptionStatus::Completed(ref t) if t.segments[0].text == "server req 2"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("server-spawns.log")).unwrap().lines().count(),
        1,
        "preview and final must reuse the same persistent server process"
    );
}

#[test]
fn live_whisper_start_reuses_persistent_server_across_windows_and_reaps_on_drop() {
    let (dir, config, _request) = setup_engine_dir(true, "heartbeat", false);
    let live = LiveWhisper::start(Some(config), AudioSource::Microphone).unwrap();
    let pcm = vec![0.25f32; 16_000 * 4];
    for (idx, origin_s) in [(1, 0u64), (2, 4u64)] {
        assert!(live.try_push(&pcm, 16_000, 1, Duration::from_secs(origin_s)));
        let update = wait_for("no preview update", || live.try_update());
        match update {
            LiveUpdate::Transcript(t) => assert_eq!(t.segments[0].text, format!("server req {idx}")),
            other => panic!("expected Transcript, got {other:?}"),
        }
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("server-spawns.log")).unwrap().lines().count(),
        1,
        "LiveWhisper::start must reuse one persistent server across preview windows"
    );
    drop(live);
    let alive = dir.path().join("server-alive.log");
    let len_after_drop = std::fs::metadata(&alive).unwrap().len();
    thread::sleep(Duration::from_millis(250));
    assert_eq!(
        std::fs::metadata(&alive).unwrap().len(),
        len_after_drop,
        "LiveWhisper::drop must reap its persistent whisper-server"
    );
}

#[test]
#[ignore = "needs real Whisper CLI/server, model, and VIDEO_PROMPTING_TEST_SPEECH_WAV"]
fn real_whisper_engine_reuses_persistent_server() {
    let (Ok(config), Some(wav)) =
        (WhisperConfig::from_env(), std::env::var_os("VIDEO_PROMPTING_TEST_SPEECH_WAV"))
    else {
        eprintln!("skipping: whisper or VIDEO_PROMPTING_TEST_SPEECH_WAV unavailable");
        return;
    };
    let engine = WhisperEngine::new(config);
    let warm_start = Instant::now();
    let backend = engine.warm_up();
    let warm_elapsed = warm_start.elapsed();
    eprintln!("warm_up: backend={backend:?} in {warm_elapsed:?}, notice={:?}", engine.take_notice());
    assert_eq!(backend, EngineBackend::Server, "expected real whisper-server next to whisper-cli");

    let req = TranscriptionRequest {
        wav: wav.into(),
        source: AudioSource::Microphone,
        media_origin: Duration::ZERO,
    };
    for (idx, profile) in [(1, EngineProfile::Preview), (2, EngineProfile::Final)] {
        let t0 = Instant::now();
        match engine.transcribe_profile(&req, profile, |_| {}).unwrap() {
            TranscriptionStatus::Completed(transcript) => {
                assert!(!transcript.segments.is_empty(), "run {idx} produced no segments");
                let text: Vec<_> = transcript.segments.iter().map(|s| s.text.as_str()).collect();
                eprintln!("real server run {idx} ({profile:?}) in {:?}: {}", t0.elapsed(), text.join(" "));
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }
    assert_eq!(engine.backend(), EngineBackend::Server);
    engine.shutdown();
}
