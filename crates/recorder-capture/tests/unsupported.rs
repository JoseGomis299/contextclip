#![cfg(target_os = "linux")]

use std::{fs, path::PathBuf, process::Command};

#[test]
fn missing_x11_display_fails_without_creating_a_recording() {
    let scratch = Command::new("mktemp").arg("-d").output().expect("run mktemp");
    assert!(scratch.status.success());
    let scratch = PathBuf::from(String::from_utf8(scratch.stdout).unwrap().trim_end());
    let output_path = scratch.join("recording.mp4");
    let binary = env!("CARGO_BIN_EXE_recorder-capture");
    let isolated = || {
        let mut command = Command::new(binary);
        command.env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY").env_remove("CONTEXTCLIP_FFMPEG");
        command
    };
    let probe = isolated().output().expect("run recorder probe");
    let record = isolated()
        .arg("record")
        .arg(&output_path)
        .arg("0")
        .output()
        .expect("run recorder record");
    let files = fs::read_dir(&scratch).unwrap().count();
    fs::remove_dir_all(&scratch).expect("remove test scratch");

    let expected = b"Error: Backend(\"X11 capture requires DISPLAY; Wayland portal capture is not available yet\")\n";
    assert_eq!(files, 0);
    assert_eq!(probe.status.code(), Some(1));
    assert!(probe.stdout.is_empty());
    assert_eq!(probe.stderr, expected);
    assert_eq!(record.status.code(), Some(1));
    assert!(record.stdout.is_empty());
    assert_eq!(record.stderr, expected);
}
