use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use recorder_app::session::{TranscriptOutcome, Transcriber, TranscriptionStep};
use recorder_app::transcription::{
    PreviewReuseDecision, PreviewReuseRejection, PreviewSummary, WhisperTranscriber,
    evaluate_preview_reuse, unavailable_reason,
};
use recorder_audio::{AudioChunk, AudioSource as CaptureKind, WavSampleFormat, WavWriter};
use recorder_library::{AudioSource, Transcript, TranscriptSegment};
use recorder_transcribe::{
    EngineProfile, LiveUpdate, LiveWhisper, SERVER_FILE_NAME, Unavailable, WhisperConfig,
};

const WAIT: Duration = Duration::from_secs(10);

/// Pure-std fake `whisper-server` compiled once into `CARGO_TARGET_TMPDIR`.
/// Behavior is configured via lines in `-m <model>` (`mode=...`, `delay_ms=...`).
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
        eprintln!("simulated server start failure");
        std::process::exit(42);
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
                &format!("req={req_count} wav_ok={is_wav} {}", summary.join(" ")),
            );
            let payload = format!(
                r#"{{"task":"transcribe","language":"auto","detected_language":"es","duration":1.5,"text":"server req {req_count}","segments":[{{"id":0,"start":0.25,"end":1.25,"text":" server req {req_count} "}}]}}"#
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(resp.as_bytes());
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
        let src = tmp.join("app_fake_whisper_server.rs");
        let bin = tmp.join(format!("app_fake_{SERVER_FILE_NAME}"));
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

fn write_test_wav(path: &Path) {
    let mut writer = WavWriter::create(path, 16_000, 1, WavSampleFormat::Pcm16).unwrap();
    writer
        .write_chunk(&AudioChunk {
            source: CaptureKind::Microphone,
            sample_rate: 16_000,
            channels: 1,
            samples: vec![0.2; 16_000],
            media_time: Duration::ZERO,
        })
        .unwrap();
    writer.finalize().unwrap();
}

fn setup_fake_whisper(server_mode: &str) -> (tempfile::TempDir, WhisperConfig, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cli = write_fake_cli(dir.path());
    std::fs::copy(compiled_fake_server(), dir.path().join(SERVER_FILE_NAME)).unwrap();
    let model = dir.path().join("ggml-tiny-q5_1.bin");
    std::fs::write(&model, format!("mode={server_mode}\n")).unwrap();
    let mut config = WhisperConfig::new(cli, model);
    config.timeout = Duration::from_secs(5);
    let wav = dir.path().join("narration.wav");
    write_test_wav(&wav);
    (dir, config, wav)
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
fn unavailable_reasons_tell_the_user_what_to_configure() {
    assert_eq!(
        unavailable_reason(&Unavailable::CliNotConfigured),
        "set VIDEO_PROMPTING_WHISPER_CLI to the whisper-cli executable"
    );
    assert_eq!(
        unavailable_reason(&Unavailable::ModelNotConfigured),
        "set VIDEO_PROMPTING_WHISPER_MODEL to a ggml model file"
    );
    assert_eq!(
        unavailable_reason(&Unavailable::CliNotFound(PathBuf::from("C:/w/whisper-cli.exe"))),
        "whisper-cli not found at C:/w/whisper-cli.exe"
    );
    assert_eq!(
        unavailable_reason(&Unavailable::ModelNotFound(PathBuf::from("C:/w/model.bin"))),
        "Whisper model not found at C:/w/model.bin"
    );
}

#[test]
fn a_missing_whisper_installation_is_unavailable_not_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("whisper-cli.exe");
    let transcriber = WhisperTranscriber::with_config(WhisperConfig::new(&cli, dir.path().join("model.bin")));
    let outcome = transcriber.transcribe(&dir.path().join("narration.wav"));
    assert_eq!(outcome, TranscriptOutcome::Unavailable(format!("whisper-cli not found at {}", cli.display())));
}

#[test]
fn persistent_engine_reuses_one_server_across_preview_and_final_and_shuts_down_when_idle() {
    let (dir, config, wav) = setup_fake_whisper("heartbeat");
    let transcriber = WhisperTranscriber::with_config(config);
    assert!(!transcriber.has_active_engine());
    assert_eq!(transcriber.active_leases(), 0);

    // 1. Recording starts with live preview ON: acquire shared session lease.
    let session = transcriber.begin_session().expect("session lease");
    assert!(transcriber.has_active_engine());
    assert_eq!(transcriber.active_leases(), 1);
    let engine = session.engine().expect("shared engine");

    // 2. Live preview runs a 4 s window on the shared engine.
    let live = LiveWhisper::start_with_engine(Arc::clone(&engine), AudioSource::Microphone).unwrap();
    let pcm = vec![0.25f32; 16_000 * 4];
    assert!(live.try_push(&pcm, 16_000, 1, Duration::ZERO));
    let update = wait_for("preview transcript", || live.try_update());
    assert!(matches!(update, LiveUpdate::Transcript(t) if t.segments[0].text == "server req 1"));
    drop(live);

    // Server stays warm while the recording's session lease is still held.
    assert!(transcriber.has_active_engine());
    let alive = dir.path().join("server-alive.log");
    wait_for("heartbeat log", || std::fs::metadata(&alive).ok().filter(|m| m.len() > 0));

    // 3. Final pass runs through the same transcriber and reuses the warm server.
    let mut steps = Vec::new();
    let outcome = transcriber.transcribe_audio(&wav, AudioSource::Microphone, &mut |s| steps.push(s));
    assert_eq!(
        steps,
        [
            TranscriptionStep::CheckingInstallation,
            TranscriptionStep::NormalizingAudio,
            TranscriptionStep::RunningWhisper,
            TranscriptionStep::ReadingOutput,
        ]
    );
    assert!(matches!(outcome, TranscriptOutcome::Completed(t) if t.segments[0].text == "server req 2"));
    assert!(transcriber.take_notices().is_empty());

    // 4. Dropping the session lease shuts down the idle server immediately.
    drop(session);
    assert!(!transcriber.has_active_engine());
    assert_eq!(transcriber.active_leases(), 0);
    let len_after_drop = std::fs::metadata(&alive).unwrap().len();
    thread::sleep(Duration::from_millis(250));
    assert_eq!(
        std::fs::metadata(&alive).unwrap().len(),
        len_after_drop,
        "whisper-server must shut down when the last lease drops"
    );

    // Verify ONE server spawn served both Preview and Final profiles, never CLI.
    let spawns = std::fs::read_to_string(dir.path().join("server-spawns.log")).unwrap();
    assert_eq!(spawns.lines().count(), 1, "expected 1 server spawn: {spawns}");
    let reqs = std::fs::read_to_string(dir.path().join("server-requests.log")).unwrap();
    let req_lines: Vec<_> = reqs.lines().collect();
    assert_eq!(req_lines.len(), 2, "{req_lines:?}");
    assert!(req_lines[0].contains("beam_size=1") && req_lines[0].contains("audio_ctx=256"), "{}", req_lines[0]);
    assert!(req_lines[1].contains("beam_size=5") && req_lines[1].contains("audio_ctx=0"), "{}", req_lines[1]);
    assert!(!dir.path().join("cli-calls.log").exists());
}

#[test]
fn overlapping_leases_do_not_shut_down_server_while_second_recording_is_active() {
    let (dir, config, wav) = setup_fake_whisper("heartbeat");
    let transcriber = WhisperTranscriber::with_config(config);

    let session1 = transcriber.begin_session().expect("lease 1");
    assert_eq!(transcriber.active_leases(), 1);
    let out1 = transcriber.transcribe_audio(&wav, AudioSource::Microphone, &mut |_| {});
    assert!(matches!(out1, TranscriptOutcome::Completed(t) if t.segments[0].text == "server req 1"));

    // Second recording acquires a lease before first finishes.
    let session2 = transcriber.begin_session().expect("lease 2");
    assert_eq!(transcriber.active_leases(), 2);

    // First recording finishes and drops its lease; server must STAY ALIVE!
    drop(session1);
    assert_eq!(transcriber.active_leases(), 1);
    assert!(transcriber.has_active_engine());

    let out2 = transcriber.transcribe_audio(&wav, AudioSource::Microphone, &mut |_| {});
    assert!(matches!(out2, TranscriptOutcome::Completed(t) if t.segments[0].text == "server req 2"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("server-spawns.log")).unwrap().lines().count(),
        1,
        "overlapping recordings must reuse the same persistent server"
    );

    // Once the second recording finishes too, server shuts down cleanly.
    drop(session2);
    assert_eq!(transcriber.active_leases(), 0);
    assert!(!transcriber.has_active_engine());
    let alive = dir.path().join("server-alive.log");
    let len_after_drop = std::fs::metadata(&alive).unwrap().len();
    thread::sleep(Duration::from_millis(250));
    assert_eq!(std::fs::metadata(&alive).unwrap().len(), len_after_drop);
}

#[test]
fn standalone_final_transcription_uses_server_and_shuts_down_when_idle() {
    let (dir, config, wav) = setup_fake_whisper("heartbeat");
    let transcriber = WhisperTranscriber::with_config(config);

    let outcome = transcriber.transcribe_audio(&wav, AudioSource::Microphone, &mut |_| {});
    assert!(matches!(outcome, TranscriptOutcome::Completed(t) if t.segments[0].text == "server req 1"));
    assert!(!transcriber.has_active_engine());
    assert_eq!(transcriber.active_leases(), 0);

    let alive = dir.path().join("server-alive.log");
    let len_after = std::fs::metadata(&alive).unwrap().len();
    thread::sleep(Duration::from_millis(250));
    assert_eq!(std::fs::metadata(&alive).unwrap().len(), len_after);
}

#[test]
fn server_fallback_surfaces_notice_once_and_completes_via_cli() {
    let (dir, config, wav) = setup_fake_whisper("exit_on_start");
    let transcriber = WhisperTranscriber::with_config(config);

    let session = transcriber.begin_session().expect("session");
    let outcome = transcriber.transcribe_audio(&wav, AudioSource::Microphone, &mut |_| {});
    assert!(matches!(outcome, TranscriptOutcome::Completed(t) if t.segments[0].text == "cli fallback"));
    drop(session);

    let notices = transcriber.take_notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("whisper-server") && notices[0].contains("whisper-cli"), "{notices:?}");
    assert!(transcriber.take_notices().is_empty(), "notice must be drained once");
    assert_eq!(std::fs::read_to_string(dir.path().join("cli-calls.log")).unwrap().lines().count(), 1);
}

#[test]
fn lossless_preview_reuse_rejects_every_non_lossless_condition_and_accepts_only_proven_lossless() {
    let sample_transcript = Transcript {
        language: Some("es".into()),
        segments: vec![TranscriptSegment {
            start_ms: 0,
            end_ms: 1_000,
            source: AudioSource::Microphone,
            text: "hola".into(),
        }],
    };
    let lossless = PreviewSummary {
        profile: EngineProfile::Final,
        source: AudioSource::Microphone,
        window_count: 1,
        decoded_frames: 48_000,
        total_frames: 48_000,
        dropped_packets: 0,
        discontinuities: 0,
        interrupted: false,
        transcript: Some(sample_transcript.clone()),
    };

    // Only an exact full-quality single-track contiguous match may reuse preview text.
    assert_eq!(
        evaluate_preview_reuse(&lossless, &[AudioSource::Microphone]),
        PreviewReuseDecision::ReuseTranscript(sample_transcript)
    );

    // Degraded Preview profile (beam_size=1, audio_ctx=256) NEVER bypasses Final.
    let mut degraded = lossless.clone();
    degraded.profile = EngineProfile::Preview;
    assert_eq!(
        evaluate_preview_reuse(&degraded, &[AudioSource::Microphone]),
        PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::DegradedProfile)
    );

    // Multi-track recording (mic + system/app) NEVER bypasses Final.
    assert_eq!(
        evaluate_preview_reuse(&lossless, &[AudioSource::Microphone, AudioSource::Application]),
        PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::SourceMismatchOrMultiTrack)
    );
    assert_eq!(
        evaluate_preview_reuse(&lossless, &[AudioSource::System]),
        PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::SourceMismatchOrMultiTrack)
    );

    // Interrupted (encoder overrun / cancel / error) NEVER bypasses Final.
    let mut interrupted = lossless.clone();
    interrupted.interrupted = true;
    assert_eq!(
        evaluate_preview_reuse(&interrupted, &[AudioSource::Microphone]),
        PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::Interrupted)
    );

    // Discontinuity (pause/resume or format change) NEVER bypasses Final.
    let mut paused = lossless.clone();
    paused.discontinuities = 1;
    assert_eq!(
        evaluate_preview_reuse(&paused, &[AudioSource::Microphone]),
        PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::Discontinuity)
    );

    // Dropped packets NEVER bypass Final.
    let mut dropped = lossless.clone();
    dropped.dropped_packets = 1;
    assert_eq!(
        evaluate_preview_reuse(&dropped, &[AudioSource::Microphone]),
        PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::DroppedPackets)
    );

    // Multi-window stitched preview (hard 4 s splits) or zero windows NEVER bypasses Final.
    for count in [0, 2] {
        let mut windowed = lossless.clone();
        windowed.window_count = count;
        assert_eq!(
            evaluate_preview_reuse(&windowed, &[AudioSource::Microphone]),
            PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::NotSingleWindow)
        );
    }

    // Incomplete coverage (undecoded tail) or empty recording NEVER bypasses Final.
    let mut partial = lossless.clone();
    partial.decoded_frames = 47_999;
    assert_eq!(
        evaluate_preview_reuse(&partial, &[AudioSource::Microphone]),
        PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::IncompleteCoverage)
    );
    let mut empty = lossless.clone();
    empty.decoded_frames = 0;
    empty.total_frames = 0;
    assert_eq!(
        evaluate_preview_reuse(&empty, &[AudioSource::Microphone]),
        PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::IncompleteCoverage)
    );

    // Segment source mismatch inside transcript NEVER bypasses Final.
    let mut bad_segment = lossless.clone();
    bad_segment.transcript.as_mut().unwrap().segments[0].source = AudioSource::System;
    assert_eq!(
        evaluate_preview_reuse(&bad_segment, &[AudioSource::Microphone]),
        PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::SourceMismatchOrMultiTrack)
    );

    // Missing transcript NEVER bypasses Final.
    let mut no_text = lossless;
    no_text.transcript = None;
    assert_eq!(
        evaluate_preview_reuse(&no_text, &[AudioSource::Microphone]),
        PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::NoTranscript)
    );
}

#[test]
#[ignore = "needs real Whisper CLI/server, model, and VIDEO_PROMPTING_TEST_SPEECH_WAV"]
fn real_whisper_warm_stop_to_final_timing() {
    let (Ok(config), Some(wav_os)) =
        (WhisperConfig::from_env(), std::env::var_os("VIDEO_PROMPTING_TEST_SPEECH_WAV"))
    else {
        eprintln!("skipping: Whisper or VIDEO_PROMPTING_TEST_SPEECH_WAV not set");
        return;
    };
    let wav = PathBuf::from(wav_os);

    // 1. Cold standalone Final pass (live preview OFF): spawns server, loads model, transcribes, shuts down.
    let cold_transcriber = WhisperTranscriber::with_config(config.clone());
    let cold_start = Instant::now();
    let cold_outcome = cold_transcriber.transcribe_audio(&wav, AudioSource::Microphone, &mut |_| {});
    let cold_elapsed = cold_start.elapsed();
    let cold_text = match cold_outcome {
        TranscriptOutcome::Completed(t) => {
            t.segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ")
        }
        other => panic!("cold final failed: {other:?}"),
    };
    assert!(!cold_transcriber.has_active_engine());

    // 2. Warm Stop -> Final pass (live preview ON): LiveWhisper shares the
    //    session's WhisperEngine during recording, then Stop -> Final reuses it
    //    with zero model reload.
    let warm_transcriber = WhisperTranscriber::with_config(config);
    let session = warm_transcriber.begin_session().expect("session lease");
    let engine = session.engine().expect("shared engine");
    assert_eq!(engine.warm_up(), recorder_transcribe::EngineBackend::Server);
    let live = LiveWhisper::start_with_engine(Arc::clone(&engine), AudioSource::Microphone).unwrap();
    let pcm = vec![0.05f32; 16_000 * 4];
    assert!(live.try_push(&pcm, 16_000, 1, Duration::ZERO));
    drop(live);
    // Ensure server stays warm if cancelling `live` interrupted an in-flight window.
    assert_eq!(engine.warm_up(), recorder_transcribe::EngineBackend::Server);

    let warm_start = Instant::now();
    let warm_outcome = warm_transcriber.transcribe_audio(&wav, AudioSource::Microphone, &mut |_| {});
    let warm_elapsed = warm_start.elapsed();
    let warm_text = match warm_outcome {
        TranscriptOutcome::Completed(t) => {
            t.segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>().join(" ")
        }
        other => panic!("warm final failed: {other:?}"),
    };
    drop(session);
    assert!(!warm_transcriber.has_active_engine());

    eprintln!("REAL WHISPER TIMING ({}):", wav.display());
    eprintln!("  cold Stop->Final (includes server startup + model load + shutdown): {cold_elapsed:?}");
    eprintln!("  warm Stop->Final (reusing live preview's loaded server):            {warm_elapsed:?}");
    eprintln!("  transcript identical: {}", cold_text == warm_text);
    eprintln!("  text: {warm_text}");
    assert_eq!(cold_text, warm_text, "warm reuse must be 100% lossless vs cold Final");
}

