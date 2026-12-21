//! Control channel to the desktop app, which owns capture.
//!
//! Wire format (see README): newline-delimited JSON over a named pipe. The
//! server writes one request object and reads one response line
//! `{"id", "approved", "error"?}`. An approved annotated capture reply
//! also carries an operation-specific `result` object.

use recorder_interaction::annotation::{Annotation, CaptureKind};
use recorder_library::RecordingId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(windows)]
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::sync::mpsc;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const PIPE_NAME: &str = r"\\.\pipe\contextclip-control";
#[cfg(windows)]
const ERROR_PIPE_BUSY: i32 = 231;

#[cfg(unix)]
#[path = "../../recorder-app/src/unix_endpoint.rs"]
mod unix_endpoint;

#[cfg(windows)]
type ControlStream = std::fs::File;
#[cfg(unix)]
type ControlStream = UnixStream;

/// A request to start a regular recording in the app.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlRequest {
    RequestRecording { client: String, description: String },
}

/// Requests for an annotated capture session. Only Start carries
/// client identity; the other operations require the app-issued capability.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "type")]
pub enum AnnotatedCaptureRequest {
    #[serde(rename = "request_annotated_capture")]
    Start { kind: CaptureKind, description: String, client: String },
    #[serde(rename = "add_capture_annotation")]
    Add { session_id: RecordingId, annotation: Annotation },
    #[serde(rename = "finish_annotated_capture")]
    Finish { session_id: RecordingId },
}

/// The validated metadata returned by the app, never a path or media block.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AnnotatedCaptureResult {
    Started { session_id: RecordingId },
    Added,
    Screenshot { recording_id: RecordingId },
    Video { recording_id: RecordingId },
}

pub trait AppControl {
    /// `Ok(true)` only when the app reports capture started; `Err` for
    /// control-channel failures (callers must fail closed).
    fn request(&self, request: &ControlRequest) -> Result<bool, String>;

    /// `Ok(None)` for an explicit refusal. Controls without annotated capture
    /// support return an error by default.
    fn request_annotated(&self, _: &AnnotatedCaptureRequest) -> Result<Option<AnnotatedCaptureResult>, String> {
        Err("annotated capture is not supported by this app control".into())
    }
}

impl<T: AppControl + ?Sized> AppControl for &T {
    fn request(&self, request: &ControlRequest) -> Result<bool, String> {
        (**self).request(request)
    }

    fn request_annotated(&self, request: &AnnotatedCaptureRequest) -> Result<Option<AnnotatedCaptureResult>, String> {
        (**self).request_annotated(request)
    }
}

/// Reads one reply line: `Ok(approved)` only for `{"id": <same>, "approved":
/// bool}`; a present `error` (any value) or any other shape is a refusal.
fn parse_response(line: &str, id: &str) -> Result<bool, String> {
    let reply: Value = serde_json::from_str(line.trim()).map_err(|e| format!("invalid reply from the app: {e}"))?;
    if reply.get("id").and_then(Value::as_str) != Some(id) {
        return Err("the app answered a different request".into());
    }
    match reply.get("error") {
        None => {}
        Some(Value::String(error)) => return Err(error.clone()),
        Some(_) => return Err("invalid reply from the app: `error` is not a string".into()),
    }
    reply
        .get("approved")
        .and_then(Value::as_bool)
        .ok_or_else(|| "invalid reply from the app: `approved` is not a boolean".into())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnnotatedReply<T> {
    id: String,
    approved: bool,
    result: Option<T>,
}

fn annotated_reply<T: DeserializeOwned>(line: &str, id: &str) -> Result<Option<T>, String> {
    // Serde structs also accept positional arrays. Require JSON objects on
    // the wire, and don't let Option interpret an explicit null as absence.
    // Deserialize the original line for strict field and duplicate checking.
    let invalid = |e| format!("invalid annotated capture reply from the app: {e}");
    if !line.ends_with('\n') {
        return Err("incomplete or oversized annotated capture reply from the app".into());
    }
    let shape: Value = serde_json::from_str(line).map_err(invalid)?;
    if !shape.is_object() || shape.get("result").is_some_and(|result| !result.is_object()) {
        return Err("invalid annotated capture reply object".into());
    }
    // No `error` field is declared: even `error: null` makes this invalid.
    let reply: AnnotatedReply<T> = serde_json::from_str(line).map_err(invalid)?;
    if reply.id != id {
        return Err("the app answered a different request".into());
    }
    if reply.approved != reply.result.is_some() {
        return Err("annotated capture approval and result do not agree".into());
    }
    Ok(reply.result)
}

fn parse_annotated_response(
    line: &str,
    id: &str,
    request: &AnnotatedCaptureRequest,
) -> Result<Option<AnnotatedCaptureResult>, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Started {
        session_id: RecordingId,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Added {}
    #[derive(Deserialize)]
    #[serde(untagged, deny_unknown_fields)]
    enum Finished {
        Screenshot { recording_id: RecordingId, screenshot_number: u32 },
        Video { recording_id: RecordingId },
    }

    use AnnotatedCaptureResult as ResultKind;
    match request {
        AnnotatedCaptureRequest::Start { .. } => Ok(annotated_reply::<Started>(line, id)?
            .map(|r| ResultKind::Started { session_id: r.session_id })),
        AnnotatedCaptureRequest::Add { .. } => Ok(annotated_reply::<Added>(line, id)?.map(|_| ResultKind::Added)),
        AnnotatedCaptureRequest::Finish { .. } => match annotated_reply::<Finished>(line, id)? {
            None => Ok(None),
            Some(Finished::Screenshot { recording_id, screenshot_number: 1 }) => Ok(Some(ResultKind::Screenshot { recording_id })),
            Some(Finished::Video { recording_id }) => Ok(Some(ResultKind::Video { recording_id })),
            Some(Finished::Screenshot { .. }) => Err("invalid annotated capture screenshot number".into()),
        },
    }
}

/// Longer than the app's 120 s request deadline, so the app normally answers first.
const REPLY_DEADLINE: Duration = Duration::from_secs(130);
const MAX_REPLY_BYTES: u64 = 64 * 1024;

/// Local control client; launches the app when its endpoint does not exist yet.
pub struct PipeControl {
    endpoint: io::Result<PathBuf>,
    app: Option<PathBuf>,
    launch_wait: Duration,
    reply_deadline: Duration,
    next_id: AtomicU64,
}

impl PipeControl {
    pub fn new(pipe: impl Into<String>, app: Option<PathBuf>) -> Self {
        Self::at(Ok(PathBuf::from(pipe.into())), app)
    }

    fn at(endpoint: io::Result<PathBuf>, app: Option<PathBuf>) -> Self {
        Self {
            endpoint,
            app,
            launch_wait: Duration::from_secs(10),
            reply_deadline: REPLY_DEADLINE,
            next_id: AtomicU64::new(1),
        }
    }

    /// The platform control endpoint and `CONTEXTCLIP_APP`, else the
    /// platform's `contextclip` executable next to this executable.
    pub fn from_env() -> Self {
        let executable = if cfg!(windows) { "contextclip.exe" } else { "contextclip" };
        let app = std::env::var_os("CONTEXTCLIP_APP").map(PathBuf::from).or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join(executable)))
        });
        #[cfg(windows)]
        let endpoint = Ok(PathBuf::from(PIPE_NAME));
        #[cfg(unix)]
        let endpoint = unix_endpoint::resolve(
            std::env::var_os("CONTEXTCLIP_CONTROL_SOCKET"),
            std::env::var_os("XDG_RUNTIME_DIR"),
        );
        Self::at(endpoint, app)
    }

    pub fn with_launch_wait(mut self, wait: Duration) -> Self {
        self.launch_wait = wait;
        self
    }

    fn connect(&self, endpoint: &Path) -> Result<ControlStream, String> {
        let endpoint_display = endpoint.display();
        let mut deadline = Instant::now() + self.launch_wait;
        let mut launched = false;
        loop {
            match Self::open(endpoint) {
                Ok(pipe) => return Ok(pipe),
                Err(error) if Self::retryable(&error) => {
                    if error.kind() == ErrorKind::NotFound && !launched {
                        self.launch()?;
                        launched = true;
                        deadline = Instant::now() + self.launch_wait;
                    }
                    if Instant::now() >= deadline {
                        return Err(format!(
                            "the ContextClip app did not open {endpoint_display} within {} s",
                            self.launch_wait.as_secs()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(error) => return Err(format!("cannot open {endpoint_display}: {error}")),
            }
        }
    }

    #[cfg(windows)]
    fn open(endpoint: &Path) -> io::Result<ControlStream> {
        OpenOptions::new().read(true).write(true).open(endpoint)
    }

    #[cfg(unix)]
    fn open(endpoint: &Path) -> io::Result<ControlStream> {
        unix_endpoint::check_parent(endpoint)?;
        unix_endpoint::socket_metadata(endpoint, true)?;
        #[cfg(target_os = "linux")]
        return linux_connect(endpoint);
        #[cfg(not(target_os = "linux"))]
        UnixStream::connect(endpoint)
    }

    #[cfg(windows)]
    fn retryable(error: &io::Error) -> bool {
        error.kind() == ErrorKind::NotFound || error.raw_os_error() == Some(ERROR_PIPE_BUSY)
    }

    #[cfg(unix)]
    fn retryable(error: &io::Error) -> bool {
        matches!(error.kind(), ErrorKind::NotFound | ErrorKind::WouldBlock | ErrorKind::Interrupted)
    }

    fn launch(&self) -> Result<(), String> {
        let app = self.app.as_ref().ok_or("the app is not running and no executable is configured (set CONTEXTCLIP_APP)")?;
        if !app.is_file() {
            return Err(format!(
                "the app is not running and {} does not exist (set CONTEXTCLIP_APP)",
                app.display()
            ));
        }
        // Null stdio: the app must never write into this server's stdout.
        Command::new(app)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot launch {}: {e}", app.display()))?;
        eprintln!("contextclip-mcp: launched {}", app.display());
        Ok(())
    }

    fn exchange(&self, request: &impl Serialize) -> Result<(String, String), String> {
        let endpoint = self.endpoint.as_ref().map_err(ToString::to_string)?;
        let pipe = self.connect(endpoint)?;
        let id = format!("{}-{}", std::process::id(), self.next_id.fetch_add(1, Ordering::Relaxed));
        let mut message = serde_json::to_value(request).map_err(|e| e.to_string())?;
        message["id"] = Value::String(id.clone());
        let line = self.exchange_line(pipe, &format!("{message}\n"), endpoint)?;
        Ok((line, id))
    }

    #[cfg(windows)]
    fn exchange_line(&self, mut pipe: ControlStream, message: &str, endpoint: &Path) -> Result<String, String> {
        write_request(&mut pipe, message, endpoint)?;
        // A blocking pipe read cannot time out; the helper ends when the app
        // closes the pipe. Preserve the existing Windows pipe behavior.
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(read_reply(pipe));
        });
        match receiver.recv_timeout(self.reply_deadline) {
            Ok(Ok(line)) => Ok(line),
            Ok(Err(error)) => Err(format!("cannot read from {}: {error}", endpoint.display())),
            Err(_) => Err(format!("no answer from the app within {} s", self.reply_deadline.as_secs())),
        }
    }

    #[cfg(unix)]
    fn exchange_line(&self, pipe: ControlStream, message: &str, endpoint: &Path) -> Result<String, String> {
        let mut io = unix_endpoint::DeadlineIo::new(&pipe, self.reply_deadline, Duration::from_secs(5));
        write_request(&mut io, message, endpoint)?;
        let line = read_reply(io).map_err(|error| match error.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock =>
                format!("no answer from the app within {} s", self.reply_deadline.as_secs()),
            _ => format!("cannot read from {}: {error}", endpoint.display()),
        })?;
        if !line.ends_with('\n') {
            return Err("incomplete or oversized reply from the app".into());
        }
        Ok(line)
    }
}

fn write_request(mut pipe: impl Write, message: &str, endpoint: &Path) -> Result<(), String> {
    pipe.write_all(message.as_bytes()).and_then(|()| pipe.flush())
        .map_err(|error| format!("cannot write to {}: {error}", endpoint.display()))
}

fn read_reply(pipe: impl Read) -> io::Result<String> {
    let mut line = String::new();
    BufReader::new(pipe.take(MAX_REPLY_BYTES + u64::from(cfg!(unix)))).read_line(&mut line)?;
    Ok(line)
}

#[cfg(target_os = "linux")]
fn linux_connect(endpoint: &Path) -> io::Result<UnixStream> {
    use std::ffi::c_int;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    // Linux UAPI (linux/un.h, linux/net.h, and asm-generic/socket.h).
    const AF_UNIX: c_int = 1;
    const SOCK_STREAM: c_int = 1;
    const SOCK_NONBLOCK: c_int = 0o4000;
    const SOCK_CLOEXEC: c_int = 0o2000000;
    #[repr(C)]
    struct UnixAddr {
        family: u16,
        path: [u8; 108],
    }
    unsafe extern "C" {
        fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;
        fn connect(fd: c_int, addr: *const UnixAddr, len: u32) -> c_int;
    }

    let mut address = UnixAddr { family: AF_UNIX as u16, path: [0; 108] };
    let bytes = endpoint.as_os_str().as_bytes();
    if bytes.len() >= address.path.len() {
        return Err(ErrorKind::InvalidInput.into());
    }
    address.path[..bytes.len()].copy_from_slice(bytes);
    // SAFETY: Linux socket takes values only. A successful descriptor is owned here.
    let fd = unsafe { socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: address uses the Linux sockaddr_un layout, has a NUL-terminated
    // path, and lives across the call. A full listen queue yields EAGAIN.
    if unsafe { connect(fd.as_raw_fd(), &address, std::mem::size_of::<UnixAddr>() as u32) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

impl AppControl for PipeControl {
    fn request(&self, request: &ControlRequest) -> Result<bool, String> {
        let (line, id) = self.exchange(request)?;
        parse_response(&line, &id)
    }

    fn request_annotated(&self, request: &AnnotatedCaptureRequest) -> Result<Option<AnnotatedCaptureResult>, String> {
        let (line, id) = self.exchange(request)?;
        parse_annotated_response(&line, &id, request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotated_replies_require_correlated_explicit_approval_and_exact_results() {
        let session = "1123456789abcdef0123456789abcdef";
        let recording = "0123456789abcdef0123456789abcdef";
        let session_id = session.parse().unwrap();
        let recording_id = recording.parse().unwrap();
        let start = AnnotatedCaptureRequest::Start { kind: CaptureKind::Video, client: "pi".into(), description: "test".into() };
        let add = AnnotatedCaptureRequest::Add { session_id, annotation: Annotation::Text { at: [0, 0], text: "test".into() } };
        let finish = AnnotatedCaptureRequest::Finish { session_id };
        let approved = |body: &str| format!("{{\"id\":\"7-1\",\"approved\":true,\"result\":{body}}}\n");
        for (request, body, expected) in [
            (&start, format!(r#"{{"session_id":"{session}"}}"#), AnnotatedCaptureResult::Started { session_id }),
            (&add, "{}".into(), AnnotatedCaptureResult::Added),
            (&finish, format!(r#"{{"recording_id":"{recording}","screenshot_number":1}}"#), AnnotatedCaptureResult::Screenshot { recording_id }),
            (&finish, format!(r#"{{"recording_id":"{recording}"}}"#), AnnotatedCaptureResult::Video { recording_id }),
        ] {
            let line = approved(&body);
            assert_eq!(parse_annotated_response(&line, "7-1", request), Ok(Some(expected)));
            assert!(parse_annotated_response(&line, "7-2", request).is_err());
            assert!(parse_annotated_response(line.trim_end(), "7-1", request).is_err());
            for tail in [r#", "error":null"#, r#", "error":"denied"#, r#", "path":"hidden"#, r#", "approved":true"#] {
                let line = format!("{}{tail}}}\n", line.trim_end().strip_suffix('}').unwrap());
                assert!(parse_annotated_response(&line, "7-1", request).is_err(), "{line}");
            }
            for line in [
                "not json", r#"{"id":"7-1","approved":true}"#, r#"{"id":"7-1","approved":false,"result":null}"#,
                r#"{"id":"7-1","approved":false,"result":{}}"#, r#"{"id":"7-1","approved":"true","result":{}}"#,
                r#"["7-1",true,{}]"#,
            ] {
                assert!(parse_annotated_response(&format!("{line}\n"), "7-1", request).is_err(), "{line}");
            }
            assert_eq!(parse_annotated_response("{\"id\":\"7-1\",\"approved\":false}\n", "7-1", request), Ok(None));
        }
        for (request, body) in [
            (&start, "{}".into()),
            (&start, format!(r#"["{session}"]"#)),
            (&start, format!(r#"{{"session_id":"{session}","session_id":"{session}"}}"#)),
            (&start, r#"{"session_id":"../capture"}"#.into()),
            (&add, "null".into()),
            (&add, "[]".into()),
            (&add, format!(r#"{{"session_id":"{session}"}}"#)),
            (&finish, format!(r#"{{"recording_id":"{recording}","screenshot_number":null}}"#)),
            (&finish, format!(r#"{{"recording_id":"{recording}","screenshot_number":2}}"#)),
            (&finish, format!(r#"{{"recording_id":"{recording}","uri":"file:///private"}}"#)),
            (&finish, r#"{"recording_id":"invalid"}"#.into()),
        ] {
            assert!(parse_annotated_response(&approved(&body), "7-1", request).is_err(), "{body}");
        }
    }

    #[test]
    fn only_an_explicit_answer_to_the_same_request_counts() {
        assert_eq!(parse_response(r#"{"id":"7-1","approved":true}"#, "7-1"), Ok(true));
        assert_eq!(parse_response(r#"{"id":"7-1","approved":false}"#, "7-1"), Ok(false));
        for malformed in [
            r#"{"id":"7-1","approved":true,"error":null}"#,
            r#"{"id":"7-1","approved":true,"error":5}"#,
            r#"{"id":"7-2","approved":true}"#,
            r#"{"id":"7-1","approved":"yes"}"#,
            r#"{"id":"7-1"}"#,
            "not json",
            "",
        ] {
            assert!(parse_response(malformed, "7-1").is_err(), "{malformed}");
        }
        assert_eq!(
            parse_response(r#"{"id":"7-1","approved":true,"error":"busy"}"#, "7-1"),
            Err("busy".to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn pipe_control_exchanges_json_over_a_unix_domain_socket() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use std::os::unix::net::UnixListener;

        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!("contextclip-mcp-test-{}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let temp = TempDir(dir);
        let path = temp.0.join("control.sock");
        let listener = UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let server = std::thread::spawn(move || {
            for terminated in [true, false] {
                let (stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut request = String::new();
                BufReader::new(&stream).read_line(&mut request).unwrap();
                let value: Value = serde_json::from_str(&request).unwrap();
                assert_eq!(value["type"], "request_recording");
                let id = value["id"].as_str().unwrap();
                (&stream).write_all(format!("{{\"id\":\"{id}\",\"approved\":true}}{}", if terminated { "\n" } else { "" }).as_bytes()).unwrap();
            }
        });
        let control = PipeControl::at(Ok(path), None);
        let request = ControlRequest::RequestRecording {
            client: "pi".into(), description: "Unix socket test".into(),
        };
        assert_eq!(control.request(&request), Ok(true));
        assert_eq!(control.request(&request), Err("incomplete or oversized reply from the app".into()));
        server.join().unwrap();
    }
}
