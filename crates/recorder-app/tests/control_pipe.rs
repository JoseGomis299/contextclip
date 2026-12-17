//! The real named-pipe server with a fake decider (no dialogs). Ignored by
//! default because it creates OS pipes; each test uses its own pipe name so
//! it never collides with a running app.
#![cfg(windows)]

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use recorder_app::control::{Decider, Decision, Question};
use recorder_app::win::control::{BindError, ControlPipe};

/// Auto-denies everything, as a dialog that nobody answers would.
#[derive(Default)]
struct AutoDeny {
    asked: Mutex<Vec<Question>>,
}

impl Decider for AutoDeny {
    fn decide(&self, question: &Question) -> Decision {
        self.asked.lock().unwrap().push(question.clone());
        Decision::TimedOut
    }
}

fn pipe_name(test: &str) -> String {
    format!(r"\\.\pipe\video-prompting-control-test-{test}-{}", std::process::id())
}

fn open(pipe: &str) -> std::fs::File {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match OpenOptions::new().read(true).write(true).open(pipe) {
            Ok(file) => break file,
            Err(error) if Instant::now() < deadline => {
                let _ = error;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("cannot open {pipe}: {error}"),
        }
    }
}

fn ask(pipe: &str, request: &str) -> String {
    let file = open(pipe);
    (&file).write_all(format!("{request}\n").as_bytes()).unwrap();
    let mut line = String::new();
    BufReader::new(&file).read_line(&mut line).unwrap();
    line
}

#[test]
#[ignore = "creates real named pipes"]
fn a_real_client_gets_a_declined_reply_and_no_content() {
    let name = pipe_name("decline");
    let decider = Arc::new(AutoDeny::default());
    ControlPipe::bind(&name).unwrap().spawn(decider.clone());

    let reply = ask(&name, r#"{"id":"t-1","type":"request_recording","client":"pi","description":"the bug"}"#);
    assert_eq!(reply, "{\"id\":\"t-1\",\"approved\":false}\n");
    // The server keeps serving: a second connection is answered too.
    let reply = ask(&name, "not json");
    assert_eq!(reply, "{\"id\":null,\"approved\":false,\"error\":\"malformed request: not a JSON object\"}\n");
    assert_eq!(decider.asked.lock().unwrap().len(), 1);
}

/// The pipe's DACL in SDDL form, read through a client handle.
fn dacl(file: &std::fs::File) -> String {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT,
    };
    use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
    use windows::core::PWSTR;

    // SAFETY: out-pointers refer to locals; system allocations are freed once.
    unsafe {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        GetSecurityInfo(
            HANDLE(file.as_raw_handle()),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            Some(&mut descriptor),
        )
        .ok()
        .unwrap();
        let mut text = PWSTR::null();
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            None,
        )
        .unwrap();
        let sddl = text.to_string().unwrap();
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        sddl
    }
}

/// The current user's SID as reported by Windows' own `whoami`.
fn current_user_sid() -> String {
    let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let output = std::process::Command::new(format!(r"{system}\System32\whoami.exe"))
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .unwrap();
    let line = String::from_utf8_lossy(&output.stdout);
    line.trim().rsplit(',').next().unwrap().trim_matches('"').to_owned()
}

#[test]
#[ignore = "creates real named pipes"]
fn only_the_current_user_may_open_the_pipe() {
    let name = pipe_name("dacl");
    ControlPipe::bind(&name).unwrap().spawn(AutoDeny::default());

    let sddl = dacl(&open(&name));

    // Protected (no inherited entries) with a single allow entry: this user, full access.
    assert_eq!(sddl, format!("D:P(A;;FA;;;{})", current_user_sid()));
}

#[test]
#[ignore = "creates real named pipes"]
fn a_second_instance_does_not_serve_the_same_pipe() {
    let name = pipe_name("single");
    let first = ControlPipe::bind(&name).unwrap();

    assert!(matches!(ControlPipe::bind(&name), Err(BindError::AlreadyRunning)));

    drop(first);
    assert!(ControlPipe::bind(&name).is_ok(), "the name is free again once the first instance closed");
}

#[test]
#[ignore = "creates real named pipes"]
fn premature_client_disconnect_never_releases_pipe_ownership() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let name = pipe_name("single-race");
    let decider = Arc::new(AutoDeny::default());
    ControlPipe::bind(&name).unwrap().spawn(decider);

    let stop = Arc::new(AtomicBool::new(false));
    let hijacked = Arc::new(AtomicBool::new(false));

    let p_client = name.clone();
    let stop_client = Arc::clone(&stop);
    let client_churn = std::thread::spawn(move || {
        while !stop_client.load(Ordering::Relaxed) {
            if let Ok(handle) = OpenOptions::new().read(true).write(true).open(&p_client) {
                drop(handle);
            }
        }
    });

    let p_bind = name.clone();
    let stop_bind = Arc::clone(&stop);
    let hijacked_bind = Arc::clone(&hijacked);
    let rival = std::thread::spawn(move || {
        while !stop_bind.load(Ordering::Relaxed) {
            if let Ok(stolen) = ControlPipe::bind(&p_bind) {
                hijacked_bind.store(true, Ordering::SeqCst);
                drop(stolen);
                break;
            }
        }
    });

    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) && !hijacked.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(10));
    }
    stop.store(true, Ordering::SeqCst);
    client_churn.join().unwrap();
    rival.join().unwrap();

    assert!(!hijacked.load(Ordering::SeqCst), "second ControlPipe::bind hijacked pipe during client churn");
}

#[test]
#[ignore = "creates real named pipes"]
fn remote_unc_loopback_client_is_rejected() {
    let name = pipe_name("remote-reject");
    ControlPipe::bind(&name).unwrap().spawn(AutoDeny::default());
    let _local = open(&name);
    std::thread::sleep(Duration::from_millis(50));

    let unc = name.replacen(r"\\.", r"\\127.0.0.1", 1);
    let err = OpenOptions::new().read(true).write(true).open(&unc).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(5), "expected ERROR_ACCESS_DENIED (5), got {err:?}");
}
