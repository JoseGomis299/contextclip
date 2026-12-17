//! Private local `whisper-server` child process and pure-std HTTP/1.1 client.
//!
//! Security boundary:
//! - Binds ONLY to `127.0.0.1` on an OS-chosen ephemeral port.
//! - Uses a fresh 128-bit random `--inference-path` per server instance so
//!   other local callers cannot guess the inference endpoint.
//! - Runs with `current_dir` inside a private temporary directory and never
//!   touches external hosts.
//! - Kills and reaps the child process before removing its scratch directory
//!   on [`Drop`].

use std::collections::hash_map::RandomState;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use crate::runner::{POLL_INTERVAL, TranscriptionStep, kill_and_reap, stderr_tail};
use crate::{AudioSource, EngineProfile, Transcript, WhisperConfig, parse_server_json};

const MAX_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SPAWN_ATTEMPTS: usize = 2;
const IO_POLL_SLICE: Duration = Duration::from_millis(50);
const HEALTH_CONNECT_TIMEOUT: Duration = Duration::from_millis(50);
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_HEALTH_RESPONSE_BYTES: usize = 4096;
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const ERROR_BODY_SNIPPET: usize = 512;

enum ReadyOutcome {
    Ready,
    Cancelled,
    ExitedEarly(String),
    Failed(String),
}

pub(crate) struct WhisperServer {
    child: Child,
    addr: SocketAddrV4,
    inference_path: String,
    stderr_path: PathBuf,
    // Declared after `child` and also dropped after `kill_and_reap` in `Drop`.
    _scratch: TempDir,
}

impl WhisperServer {
    /// Spawns `whisper-server` on `127.0.0.1` with an OS-chosen port and random
    /// inference path, waiting for `GET /health` to return HTTP 200 with
    /// `{"status":"ok"}`.
    ///
    /// If the first process exits before becoming ready (e.g., an ephemeral
    /// port claim race after releasing the probe listener), retries once on a
    /// fresh loopback port within the same overall startup deadline.
    ///
    /// Returns `Ok(None)` if `cancel` is triggered before readiness.
    pub(crate) fn spawn(
        config: &WhisperConfig,
        threads: usize,
        below_normal: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<Self>, String> {
        if is_cancelled(cancel) {
            return Ok(None);
        }
        let server_exe = config.server_path();
        if !server_exe.is_file() {
            return Err(format!("whisper-server not found at {}", server_exe.display()));
        }
        let startup_limit = config.timeout.min(MAX_STARTUP_TIMEOUT);
        let deadline = Instant::now() + startup_limit;

        for attempt in 0..MAX_SPAWN_ATTEMPTS {
            if is_cancelled(cancel) {
                return Ok(None);
            }
            let scratch = tempfile::Builder::new()
                .prefix("recorder-whisper-server-")
                .tempdir()
                .map_err(|e| format!("cannot create server scratch directory: {e}"))?;
            let stderr_path = scratch.path().join("stderr.log");
            let port =
                pick_ephemeral_port().map_err(|e| format!("cannot pick loopback port: {e}"))?;
            let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
            let inference_path = format!("/vp-{}", random_hex_128());

            let stderr_file = File::create(&stderr_path)
                .map_err(|e| format!("cannot create server stderr log: {e}"))?;
            let mut command = Command::new(&server_exe);
            command
                .arg("-m")
                .arg(&config.model)
                .arg("--host")
                .arg("127.0.0.1")
                .arg("--port")
                .arg(port.to_string())
                .arg("--inference-path")
                .arg(&inference_path)
                .arg("-l")
                .arg(&config.language)
                .arg("-t")
                .arg(threads.max(1).to_string())
                .args(["-bs", "5", "-bo", "5", "-nlp"])
                .current_dir(scratch.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(stderr_file);
            if let Some(vad) = config.vad_model_file() {
                command.arg("--vad").arg("-vm").arg(vad);
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
                let priority = if below_normal { BELOW_NORMAL_PRIORITY_CLASS } else { 0 };
                command.creation_flags(CREATE_NO_WINDOW | priority);
            }
            #[cfg(not(windows))]
            let _ = below_normal;

            let child = command
                .spawn()
                .map_err(|e| format!("cannot start {}: {e}", server_exe.display()))?;

            let mut server = Self {
                child,
                addr,
                inference_path,
                stderr_path,
                _scratch: scratch,
            };
            match server.wait_until_ready(deadline, startup_limit, cancel) {
                ReadyOutcome::Ready => return Ok(Some(server)),
                ReadyOutcome::Cancelled => return Ok(None),
                ReadyOutcome::ExitedEarly(err) => {
                    if attempt + 1 < MAX_SPAWN_ATTEMPTS && Instant::now() < deadline {
                        continue;
                    }
                    return Err(err);
                }
                ReadyOutcome::Failed(err) => return Err(err),
            }
        }
        unreachable!("MAX_SPAWN_ATTEMPTS is at least 1")
    }

    fn wait_until_ready(
        &mut self,
        deadline: Instant,
        startup_limit: Duration,
        cancel: Option<&AtomicBool>,
    ) -> ReadyOutcome {
        loop {
            if is_cancelled(cancel) {
                return ReadyOutcome::Cancelled;
            }
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    let tail = stderr_tail(&self.stderr_path);
                    return ReadyOutcome::ExitedEarly(format!(
                        "whisper-server exited before becoming ready (code {:?}){}",
                        status.code(),
                        format_stderr(&tail)
                    ));
                }
                Ok(None) => (),
                Err(error) => {
                    return ReadyOutcome::Failed(format!(
                        "cannot check whisper-server status: {error}"
                    ));
                }
            }
            if probe_health(self.addr, deadline) {
                return ReadyOutcome::Ready;
            }
            if Instant::now() >= deadline {
                let tail = stderr_tail(&self.stderr_path);
                return ReadyOutcome::Failed(format!(
                    "whisper-server did not become ready within {startup_limit:?}{}",
                    format_stderr(&tail)
                ));
            }
            let sleep_for = POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_for.is_zero() {
                std::thread::sleep(sleep_for);
            }
        }
    }

    /// Sends a normalized 16 kHz mono WAV to the running server over loopback
    /// HTTP/1.1 `multipart/form-data` and parses its JSON response.
    ///
    /// Returns `Ok(None)` when `cancel` is triggered before completion.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn transcribe_wav(
        &mut self,
        wav_path: &Path,
        config: &WhisperConfig,
        source: AudioSource,
        media_origin: Duration,
        profile: EngineProfile,
        mut step: impl FnMut(TranscriptionStep),
        cancel: Option<&AtomicBool>,
    ) -> Result<Option<Transcript>, String> {
        if is_cancelled(cancel) {
            return Ok(None);
        }
        if let Ok(Some(status)) = self.child.try_wait() {
            let tail = stderr_tail(&self.stderr_path);
            return Err(format!(
                "whisper-server exited unexpectedly (code {:?}){}",
                status.code(),
                format_stderr(&tail)
            ));
        }

        let wav_bytes =
            std::fs::read(wav_path).map_err(|e| format!("cannot read normalized WAV: {e}"))?;
        let boundary = format!("----vp-boundary-{}", random_hex_128());
        let body = build_multipart_body(&boundary, &wav_bytes, config, profile);
        drop(wav_bytes);

        step(TranscriptionStep::RunningWhisper);
        let deadline = Instant::now() + config.timeout;
        let response = match post_multipart(
            self.addr,
            &self.inference_path,
            &boundary,
            &body,
            deadline,
            cancel,
        ) {
            Ok(Some(response)) => response,
            Ok(None) => return Ok(None),
            Err(error) => {
                let tail = stderr_tail(&self.stderr_path);
                return Err(format!("{error}{}", format_stderr(&tail)));
            }
        };
        drop(body);

        if response.status != 200 {
            let snippet = String::from_utf8_lossy(
                &response.body[..response.body.len().min(ERROR_BODY_SNIPPET)],
            )
            .trim()
            .to_owned();
            let tail = stderr_tail(&self.stderr_path);
            return Err(format!(
                "whisper-server returned HTTP {}: {snippet}{}",
                response.status,
                format_stderr(&tail)
            ));
        }

        step(TranscriptionStep::ReadingOutput);
        let transcript = parse_server_json(&response.body, source, media_origin)
            .map_err(|e| format!("cannot parse whisper-server response: {e}"))?;
        Ok(Some(transcript))
    }
}

impl Drop for WhisperServer {
    fn drop(&mut self) {
        kill_and_reap(&mut self.child);
    }
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

fn format_stderr(tail: &str) -> String {
    if tail.is_empty() { String::new() } else { format!("; stderr: {tail}") }
}

fn pick_ephemeral_port() -> io::Result<u16> {
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

/// Generates 128 bits of hex entropy from `RandomState` (OS-CSPRNG-seeded per
/// thread and stepped on each call).
fn random_hex_128() -> String {
    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(0x9e37_79b9_7f4a_7c15);
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(0xbf58_476d_1ce4_e5b9);
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

fn probe_health(addr: SocketAddrV4, startup_deadline: Instant) -> bool {
    let now = Instant::now();
    let deadline = startup_deadline.min(now + HEALTH_PROBE_TIMEOUT);
    let connect_timeout = deadline.saturating_duration_since(now).min(HEALTH_CONNECT_TIMEOUT);
    if connect_timeout.is_zero() {
        return false;
    }
    let Ok(mut stream) = TcpStream::connect_timeout(&addr.into(), connect_timeout) else {
        return false;
    };
    let req = format!(
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        addr.port()
    );
    let mut pending = req.as_bytes();
    while !pending.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || stream.set_write_timeout(Some(remaining)).is_err() {
            return false;
        }
        match stream.write(pending) {
            Ok(0) => return false,
            Ok(n) => pending = &pending[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }

    let mut raw = Vec::with_capacity(256);
    let mut progress = ResponseProgress::default();
    let mut buf = [0u8; 512];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || stream.set_read_timeout(Some(remaining)).is_err() {
            return false;
        }
        match stream.read(&mut buf) {
            // Only actual EOF completes a close-delimited response.
            Ok(0) => break,
            Ok(n) => {
                if raw.len().saturating_add(n) > MAX_HEALTH_RESPONSE_BYTES {
                    return false;
                }
                raw.extend_from_slice(&buf[..n]);
                if progress.advance(&raw) {
                    break;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    is_healthy_response(&raw) && Instant::now() < deadline
}

fn is_healthy_response(raw: &[u8]) -> bool {
    let Ok(response) = parse_http_response(raw) else {
        return false;
    };
    response.status == 200
        && matches!(serde_json::from_slice::<serde_json::Value>(&response.body),
            Ok(serde_json::Value::Object(fields)) if fields.len() == 1
                && fields.get("status").and_then(serde_json::Value::as_str) == Some("ok"))
}

fn build_multipart_body(
    boundary: &str,
    wav_bytes: &[u8],
    config: &WhisperConfig,
    profile: EngineProfile,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav_bytes.len() + 1024);
    let mut push_field = |name: &str, value: &str| {
        let _ = write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        );
    };

    push_field("response_format", "verbose_json");
    push_field("language", &config.language);
    push_field("temperature", "0.0");
    push_field("no_language_probabilities", "true");
    match profile {
        EngineProfile::Preview => {
            push_field("beam_size", "1");
            push_field("best_of", "1");
            push_field("temperature_inc", "0.0");
            push_field("audio_ctx", "256");
        }
        EngineProfile::Final => {
            push_field("beam_size", "5");
            push_field("best_of", "5");
            push_field("temperature_inc", "0.2");
            push_field("audio_ctx", "0");
        }
    }
    if config.vad_model_file().is_some() {
        push_field("vad", "true");
    }

    let _ = write!(
        body,
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"input.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
    );
    body.extend_from_slice(wav_bytes);
    let _ = write!(body, "\r\n--{boundary}--\r\n");
    body
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

fn post_multipart(
    addr: SocketAddrV4,
    path: &str,
    boundary: &str,
    body: &[u8],
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<Option<HttpResponse>, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("whisper-server request timed out before connecting".to_owned());
    }
    let connect_wait = remaining.min(Duration::from_secs(2));
    let mut stream = TcpStream::connect_timeout(&addr.into(), connect_wait)
        .map_err(|e| format!("cannot connect to whisper-server at {addr}: {e}"))?;
    stream
        .set_write_timeout(Some(IO_POLL_SLICE))
        .map_err(|e| format!("cannot configure socket write timeout: {e}"))?;
    stream
        .set_read_timeout(Some(IO_POLL_SLICE))
        .map_err(|e| format!("cannot configure socket read timeout: {e}"))?;

    let header = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: multipart/form-data; boundary={boundary}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        addr.port(),
        body.len()
    );
    if !write_all_bounded(&mut stream, header.as_bytes(), deadline, cancel)? {
        return Ok(None);
    }
    if !write_all_bounded(&mut stream, body, deadline, cancel)? {
        return Ok(None);
    }
    let _ = stream.flush();

    let Some(raw) = read_response_bounded(&mut stream, deadline, cancel)? else {
        return Ok(None);
    };
    parse_http_response(&raw).map(Some)
}

fn write_all_bounded(
    stream: &mut TcpStream,
    mut data: &[u8],
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<bool, String> {
    while !data.is_empty() {
        if is_cancelled(cancel) {
            return Ok(false);
        }
        if Instant::now() >= deadline {
            return Err("whisper-server request timed out while sending audio".to_owned());
        }
        match stream.write(data) {
            Ok(0) => return Err("whisper-server closed connection while receiving audio".to_owned()),
            Ok(n) => data = &data[n..],
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {
                continue;
            }
            Err(e) => return Err(format!("error sending audio to whisper-server: {e}")),
        }
    }
    Ok(true)
}

fn read_response_bounded(
    stream: &mut TcpStream,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<Option<Vec<u8>>, String> {
    let mut buf = Vec::new();
    let mut progress = ResponseProgress::default();
    let mut chunk = [0u8; 8192];
    loop {
        if is_cancelled(cancel) {
            return Ok(None);
        }
        if Instant::now() >= deadline {
            return Err("whisper-server request timed out waiting for response".to_owned());
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len().saturating_add(n) > MAX_RESPONSE_BYTES {
                    return Err("whisper-server response exceeded size limit".to_owned());
                }
                buf.extend_from_slice(&chunk[..n]);
                if progress.advance(&buf) {
                    break;
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {
                continue;
            }
            Err(e) => return Err(format!("error reading response from whisper-server: {e}")),
        }
    }
    if buf.is_empty() {
        return Err("whisper-server closed connection without sending a response".to_owned());
    }
    Ok(Some(buf))
}

#[derive(Default)]
enum ResponseFrame {
    #[default]
    Headers,
    ContentLength(usize),
    ChunkSize(usize),
    ChunkBody(usize),
    Trailers(usize),
    NeedsEof,
    Complete,
}

/// Locates the end of a framed response in an append-only buffer. Parsed
/// offsets and delimiter search progress survive fragmented socket reads.
#[derive(Default)]
struct ResponseProgress {
    frame: ResponseFrame,
    scan_from: usize,
}

impl ResponseProgress {
    fn advance(&mut self, raw: &[u8]) -> bool {
        loop {
            self.frame = match self.frame {
                ResponseFrame::Headers => {
                    let Some(end) = self.scan_for(raw, b"\r\n\r\n") else {
                        return false;
                    };
                    let headers = String::from_utf8_lossy(&raw[..end]);
                    if is_chunked(&headers) {
                        ResponseFrame::ChunkSize(end)
                    } else if let Some(end) = header_value(&headers, "content-length")
                        .and_then(|v| v.parse::<usize>().ok())
                        .and_then(|len| end.checked_add(len))
                    {
                        ResponseFrame::ContentLength(end)
                    } else {
                        ResponseFrame::NeedsEof
                    }
                }
                ResponseFrame::ContentLength(end) => return raw.len() >= end,
                ResponseFrame::ChunkSize(start) => {
                    let Some(end) = self.scan_for(raw, b"\r\n") else {
                        return false;
                    };
                    match parse_chunk_size(&raw[start..end - 2]) {
                        Ok(0) => ResponseFrame::Trailers(end),
                        Ok(size) => match end.checked_add(size).and_then(|n| n.checked_add(2)) {
                            Some(next) => ResponseFrame::ChunkBody(next),
                            None => ResponseFrame::NeedsEof,
                        },
                        // The final parser still reports the framing error at EOF.
                        Err(_) => ResponseFrame::NeedsEof,
                    }
                }
                ResponseFrame::ChunkBody(end) => {
                    if raw.len() < end {
                        return false;
                    }
                    if &raw[end - 2..end] != b"\r\n" {
                        ResponseFrame::NeedsEof
                    } else {
                        self.scan_from = end;
                        ResponseFrame::ChunkSize(end)
                    }
                }
                ResponseFrame::Trailers(start) => {
                    if raw[start..].starts_with(b"\r\n") || self.scan_for(raw, b"\r\n\r\n").is_some() {
                        ResponseFrame::Complete
                    } else {
                        return false;
                    }
                }
                ResponseFrame::NeedsEof => return false,
                ResponseFrame::Complete => return true,
            };
        }
    }

    fn scan_for(&mut self, raw: &[u8], delimiter: &[u8]) -> Option<usize> {
        let mut windows = raw[self.scan_from..].windows(delimiter.len());
        let count = windows.len();
        if let Some(relative) = windows.position(|window| {
            #[cfg(test)]
            SCAN_WINDOWS.set(SCAN_WINDOWS.get() + 1);
            window == delimiter
        }) {
            self.scan_from += relative + delimiter.len();
            Some(self.scan_from)
        } else {
            // Advance past every tested start while retaining the partial suffix.
            self.scan_from += count;
            None
        }
    }
}

#[cfg(test)]
thread_local! {
    static SCAN_WINDOWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn find_header_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|w| w == b"\r\n\r\n").map(|pos| pos + 4)
}

fn parse_status_code(raw: &[u8]) -> Option<u16> {
    let line_end = raw.windows(2).position(|w| w == b"\r\n").unwrap_or(raw.len());
    let line = std::str::from_utf8(&raw[..line_end]).ok()?;
    let mut parts = line.split_whitespace();
    let version = parts.next()?;
    if !version.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse().ok()
}

fn header_value<'a>(headers: &'a str, target: &str) -> Option<&'a str> {
    for line in headers.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case(target) {
                return Some(value.trim());
            }
        }
    }
    None
}

fn is_chunked(headers: &str) -> bool {
    header_value(headers, "transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
}

fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let header_end = find_header_end(raw)
        .ok_or_else(|| "malformed HTTP response from whisper-server (no header boundary)".to_owned())?;
    let status = parse_status_code(&raw[..header_end])
        .ok_or_else(|| "malformed HTTP status line from whisper-server".to_owned())?;
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    let raw_body = &raw[header_end..];
    let body = if is_chunked(&headers) {
        decode_chunked(raw_body)?
    } else if let Some(len) = header_value(&headers, "content-length").and_then(|v| v.parse::<usize>().ok()) {
        if raw_body.len() < len {
            return Err("truncated HTTP response body from whisper-server".to_owned());
        }
        raw_body[..len].to_vec()
    } else {
        raw_body.to_vec()
    };
    Ok(HttpResponse { status, body })
}

fn parse_chunk_size(line: &[u8]) -> Result<usize, String> {
    let size_line = std::str::from_utf8(line)
        .map_err(|_| "invalid UTF-8 in chunk size".to_owned())?;
    let size_hex = size_line.split(';').next().unwrap_or("").trim();
    usize::from_str_radix(size_hex, 16).map_err(|_| format!("invalid chunk size {size_hex:?}"))
}

fn decode_chunked(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0;
    loop {
        let Some(rel) = input[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Err("truncated chunked HTTP response".to_owned());
        };
        let size = parse_chunk_size(&input[pos..pos + rel])?;
        pos += rel + 2;
        if size == 0 {
            // Require terminating CRLF (immediately or after trailer lines).
            if !input[pos..].starts_with(b"\r\n") && !input[pos..].windows(4).any(|w| w == b"\r\n\r\n") {
                return Err("truncated final HTTP chunk".to_owned());
            }
            return Ok(out);
        }
        let Some(body_end) = pos.checked_add(size) else {
            return Err("HTTP chunk size overflow".to_owned());
        };
        let Some(next_pos) = body_end.checked_add(2) else {
            return Err("HTTP chunk size overflow".to_owned());
        };
        if input.len() < next_pos {
            return Err("truncated HTTP chunk body".to_owned());
        }
        out.extend_from_slice(&input[pos..body_end]);
        if &input[body_end..next_pos] != b"\r\n" {
            return Err("missing CRLF after HTTP chunk".to_owned());
        }
        pos = next_pos;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_hex_128_is_32_hex_chars_and_varies() {
        let a = random_hex_128();
        let b = random_hex_128();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn parses_content_length_and_chunked_http_responses() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"text\":\"\"}extra";
        let resp = parse_http_response(plain).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, br#"{"text":""}"#);

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let resp = parse_http_response(chunked).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");

        let overflow = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nhello";
        assert!(!ResponseProgress::default().advance(overflow));
        assert!(parse_http_response(overflow).is_err());

        let truncated = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\nshort";
        assert!(!ResponseProgress::default().advance(truncated));
        assert!(parse_http_response(truncated).is_err());
    }

    #[test]
    fn multipart_body_contains_profile_fields_and_wav_payload() {
        let cfg = WhisperConfig::new("whisper-cli.exe", "model.bin");
        let wav = b"RIFF....WAVEfmt ";
        let preview = build_multipart_body("bound123", wav, &cfg, EngineProfile::Preview);
        let preview_str = String::from_utf8_lossy(&preview);
        assert!(preview_str.contains("name=\"beam_size\"\r\n\r\n1\r\n"));
        assert!(preview_str.contains("name=\"audio_ctx\"\r\n\r\n256\r\n"));
        assert!(preview_str.contains("name=\"temperature_inc\"\r\n\r\n0.0\r\n"));
        assert!(preview_str.contains("RIFF....WAVEfmt "));

        let final_body = build_multipart_body("bound123", wav, &cfg, EngineProfile::Final);
        let final_str = String::from_utf8_lossy(&final_body);
        assert!(final_str.contains("name=\"beam_size\"\r\n\r\n5\r\n"));
        assert!(final_str.contains("name=\"best_of\"\r\n\r\n5\r\n"));
        assert!(final_str.contains("name=\"audio_ctx\"\r\n\r\n0\r\n"));
    }

    #[test]
    fn is_chunked_complete_validates_chunks_trailers_and_overflow() {
        let is_chunked_complete = |body: &[u8]| {
            let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            raw.extend_from_slice(body);
            ResponseProgress::default().advance(&raw)
        };
        assert!(is_chunked_complete(b"0\r\n\r\n"));
        assert!(is_chunked_complete(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"));
        assert!(is_chunked_complete(b"5;ext=1\r\nhello\r\n0;last=yes\r\n\r\n"));
        assert!(is_chunked_complete(b"5\r\nhello\r\n0\r\nX-Trailer: ok\r\nX-Two: 2\r\n\r\n"));

        assert!(!is_chunked_complete(b""));
        assert!(!is_chunked_complete(b"0\r\n"));
        assert!(!is_chunked_complete(b"5\r\nhello\r\n"));
        assert!(!is_chunked_complete(b"5\r\nhel"));
        assert!(!is_chunked_complete(b"5\r\nhelloXX0\r\n\r\n"));
        assert!(!is_chunked_complete(b"5\r\nhello\r\n0\r\nX-Trailer: incomplete\r\n"));
        assert!(!is_chunked_complete(b"zzzz\r\nhello\r\n0\r\n\r\n"));
        assert!(!is_chunked_complete(b"ffffffffffffffff\r\nhello"));
        let near_max = format!("{:x}\r\nhello", usize::MAX - 1);
        assert!(!is_chunked_complete(near_max.as_bytes()));
    }

    #[test]
    fn fragmented_http_response_scans_each_delimiter_window_at_most_once() {
        let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        let extension = "x".repeat(128);
        write!(raw, "1;name={extension}\r\na\r\n").unwrap();
        for _ in 0..128 {
            raw.extend_from_slice(b"1\r\na\r\n");
        }
        write!(raw, "0\r\nX-Trailer: {extension}\r\n\r\n").unwrap();

        SCAN_WINDOWS.set(0);
        let mut progress = ResponseProgress::default();
        for end in 1..=raw.len() {
            assert_eq!(progress.advance(&raw[..end]), end == raw.len(), "prefix {end}");
        }
        let windows = SCAN_WINDOWS.get();
        assert!(windows <= raw.len(), "scanned {windows} windows for {} bytes", raw.len());
        assert_eq!(parse_http_response(&raw).unwrap().body, vec![b'a'; 129]);
    }

    #[test]
    fn health_response_requires_http_200_and_json_status_ok() {
        assert!(is_healthy_response(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\n\r\n{\"status\":\"ok\"}"
        ));
        assert!(is_healthy_response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nf\r\n{\"status\":\"ok\"}\r\n0\r\n\r\n"
        ));
        assert!(is_healthy_response(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"status\": \"ok\"}"
        ));
        assert!(!is_healthy_response(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"status\": \"ok\", \"extra\": 1}"
        ));

        assert!(!is_healthy_response(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK"));
        assert!(!is_healthy_response(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 20\r\n\r\n{\"status\":\"loading\"}"
        ));
        assert!(!is_healthy_response(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}"
        ));
        assert!(!is_healthy_response(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 15\r\n\r\n{\"status\":\"ok\"}"
        ));
        assert!(!is_healthy_response(
            b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\n\r\n{\"status\":\"o"
        ));
    }
}
