//! The confirmation dialog closes itself as declined when nobody answers.
//! Ignored by default: it briefly shows a real (topmost) message box.
#![cfg(windows)]

use std::time::{Duration, Instant};

use recorder_app::win::control::{Answer, ask};

#[test]
#[ignore = "shows a real message box for about a second"]
fn an_unanswered_dialog_times_out_as_declined() {
    let started = Instant::now();

    let answer = ask("ContextClip test", "Closes by itself; do not click.", Some(["&Delete permanently", "&Cancel"]), Duration::from_secs(1));

    assert_eq!(answer, Answer::TimedOut);
    let waited = started.elapsed();
    assert!(waited >= Duration::from_secs(1) && waited < Duration::from_secs(10), "{waited:?}");
}
