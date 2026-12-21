//! Needs an interactive Windows desktop with a display. Run explicitly:
//! `cargo test --manifest-path crates/recorder-capture/Cargo.toml -- --ignored`
//! Set `RECORDER_CAPTURE_KEEP=1` to keep the MP4 and print its path.
#![cfg(windows)]

use recorder_capture::{AudioFormat, CaptureTarget, Recorder, RecordingOptions, RgbaLayer};
use std::{
    f32::consts::TAU,
    fs,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const STEREO_48K: AudioFormat = AudioFormat { sample_rate: 48_000, channels: 2 };

/// Writes a 440 Hz tone in 20 ms chunks stamped with the recorder's media time.
fn record_for(recorder: &Recorder, track: recorder_capture::TrackId, wall: Duration, phase: &mut f32) {
    let until = Instant::now() + wall;
    while Instant::now() < until {
        let at = recorder.position();
        let chunk: Vec<f32> = (0..960)
            .flat_map(|_| {
                *phase = (*phase + TAU * 440.0 / 48_000.0) % TAU;
                [phase.sin() * 0.2; 2]
            })
            .collect();
        recorder.write_audio(track, &chunk, at).unwrap();
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "records the primary monitor; needs a desktop session"]
fn records_two_seconds_of_the_primary_monitor_to_a_playable_mp4() {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("recorder-capture-{stamp}"));
    fs::create_dir_all(&dir).unwrap();
    let output = dir.join("video.mp4");

    let mut options = RecordingOptions::new(&output);
    let track = options.add_audio_track(STEREO_48K).unwrap();
    let started = Instant::now();
    let recorder = Recorder::start(CaptureTarget::primary_monitor().unwrap(), options).unwrap();
    let size = recorder.source_size();
    let mut phase = 0.0;

    record_for(&recorder, track, Duration::from_secs(1), &mut phase);
    // Frozen base with a 64x64 opaque red square at the top-left corner.
    recorder.freeze().unwrap();
    let row = size.width as usize * 4;
    let mut red_box = vec![0u8; row * size.height as usize];
    for y in 0..64 {
        red_box[y * row..y * row + 256].chunks_exact_mut(4).for_each(|p| p.copy_from_slice(&[255, 0, 0, 255]));
    }
    recorder.set_overlay(Some(RgbaLayer::new(size, red_box).unwrap())).unwrap();
    let frame = recorder.latest_composed_frame().unwrap();
    assert_eq!(frame.size, size);
    assert_eq!(&frame.bgra[..4], &[0, 0, 255, 255], "overlay is composited in BGRA");
    record_for(&recorder, track, Duration::from_millis(300), &mut phase);

    let paused_at = recorder.pause().unwrap();
    thread::sleep(Duration::from_millis(500));
    assert!(!recorder.write_audio(track, &[0.0; 960], paused_at).unwrap(), "paused audio is discarded");
    assert_eq!(recorder.position(), paused_at, "paused time is excluded");
    recorder.resume().unwrap();
    recorder.unfreeze();
    recorder.set_overlay(None).unwrap();
    record_for(&recorder, track, Duration::from_secs(1), &mut phase);
    recorder.pause().unwrap();

    let report = recorder.stop().unwrap(); // stop while paused
    let wall = started.elapsed();
    let bytes = fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
    println!("{report:?}\nencoder: {}\n{} bytes at {}", report.encoder, bytes, output.display());
    let keep = std::env::var_os("RECORDER_CAPTURE_KEEP").is_some();
    if !keep {
        fs::remove_dir_all(&dir).unwrap();
    }
    assert!(bytes > 0, "MP4 must exist with nonzero size");
    assert!(report.frames_written > 0);
    assert!(report.duration >= Duration::from_millis(2300), "{:?}", report.duration);
    assert!(
        report.duration + Duration::from_millis(500) <= wall,
        "duration {:?} must exclude the 500 ms pause (wall {wall:?})",
        report.duration
    );
}
