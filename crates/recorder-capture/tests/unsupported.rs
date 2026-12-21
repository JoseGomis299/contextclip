#![cfg(target_os = "linux")]

use std::{fs, path::PathBuf, process::Command};

#[test]
fn probe_and_record_fail_without_reporting_success_or_creating_a_recording() {
    let scratch = Command::new("mktemp").arg("-d").output().expect("run mktemp");
    assert!(scratch.status.success());
    let scratch = PathBuf::from(String::from_utf8(scratch.stdout).unwrap().trim_end());
    let output_path = scratch.join("recording.mp4");
    let binary = env!("CARGO_BIN_EXE_recorder-capture");
    let probe = Command::new(binary).output().expect("run recorder probe");
    let record = Command::new(binary)
        .arg("record")
        .arg(&output_path)
        .arg("0")
        .output()
        .expect("run recorder record");
    let files = fs::read_dir(&scratch).unwrap().count();
    fs::remove_dir_all(&scratch).expect("remove test scratch");

    assert_eq!(files, 0);
    assert_eq!(probe.status.code(), Some(1));
    assert!(probe.stdout.is_empty());
    assert_eq!(probe.stderr, b"Error: \"screen capture is not available on this platform\"\n");
    assert_eq!(record.status.code(), Some(1));
    assert!(record.stdout.is_empty());
    assert_eq!(record.stderr, b"Error: Unsupported(\"screen capture is not available on this platform\")\n");
}
