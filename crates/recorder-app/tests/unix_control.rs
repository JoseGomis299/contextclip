#![cfg(target_os = "linux")]

use recorder_app::control::{ControlSocket, Decision, Decider, Question};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct NeverDecide;

impl Decider for NeverDecide {
    fn decide(&self, _: &Question) -> Decision {
        panic!("a truncated request must not reach the backend")
    }
}

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

#[test]
fn bind_refuses_shared_and_symlink_directories_without_creating_socket() {
    let dir = private_dir();
    let shared = dir.path().join("shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
    let path = shared.join("control.sock");
    assert!(ControlSocket::bind(&path).is_err());
    assert!(!path.exists());

    let alias = shared.join("alias");
    symlink(dir.path(), &alias).unwrap();
    assert!(ControlSocket::bind(alias.join("control.sock")).is_err());
    assert!(!dir.path().join("control.sock").exists());
}

#[test]
fn bind_preserves_live_socket_and_drop_preserves_replacement() {
    let dir = private_dir();
    let path = dir.path().join("control.sock");
    let socket = ControlSocket::bind(&path).unwrap();
    let meta = fs::symlink_metadata(&path).unwrap();
    assert!(meta.file_type().is_socket());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert!(ControlSocket::bind(&path).is_err());
    drop(UnixStream::connect(&path).unwrap());
    fs::rename(&path, dir.path().join("original.sock")).unwrap();
    fs::write(&path, b"replacement fixture").unwrap();
    drop(socket);
    assert_eq!(fs::read(&path).unwrap(), b"replacement fixture");
}

#[test]
fn incomplete_open_request_is_bounded_and_not_dispatched() {
    let dir = private_dir();
    let path = dir.path().join("control.sock");
    let socket = ControlSocket::bind(&path).unwrap();
    let (result, observed) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || result.send(socket.serve_next(&NeverDecide)).ok());
    let mut client = UnixStream::connect(&path).unwrap();
    client.write_all(b"{\"id\":1}").unwrap();
    let observed = observed.recv_timeout(Duration::from_secs(8));
    drop(client);
    server.join().unwrap();
    let error = observed.expect("server must not wait forever for newline").unwrap_err();
    assert!(matches!(error.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock));
}

struct App(Child);

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn connect_app(app: &mut App, path: &Path) -> UnixStream {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(stream) = UnixStream::connect(path) {
            return stream;
        }
        assert_eq!(app.0.try_wait().unwrap(), None, "Linux control host exited before listening");
        assert!(Instant::now() < until, "Linux control host never listened");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn linux_binary_serves_a_real_roundtrip_without_capture_or_library_writes() {
    let dir = private_dir();
    let path = dir.path().join("contextclip-control.sock");
    let library = dir.path().join("unused-library");
    let mut app = App(Command::new(env!("CARGO_BIN_EXE_contextclip"))
        .env_clear()
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("CONTEXTCLIP_LIBRARY", &library)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn().unwrap());
    let mut stream = connect_app(&mut app, &path);
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    stream.write_all(b"{\"id\":\"probe\",\"type\":\"request_recording\",\"client\":\"test\",\"description\":\"synthetic\"}\n").unwrap();
    let mut reply = String::new();
    BufReader::new(&stream).read_line(&mut reply).unwrap();
    assert_eq!(reply, "{\"id\":\"probe\",\"approved\":false,\"error\":\"Linux desktop capture is not available yet\"}\n");
    assert!(!library.exists());
}

#[test]
fn linux_binary_fails_closed_when_no_runtime_is_configured() {
    let output = Command::new(env!("CARGO_BIN_EXE_contextclip")).env_clear().output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(String::from_utf8_lossy(&output.stderr), "contextclip: set XDG_RUNTIME_DIR or CONTEXTCLIP_CONTROL_SOCKET to use the Linux control socket\n");
}
