//! Needs an X11 desktop with `xrandr` and FFmpeg. Run explicitly:
//! `cargo test --locked -p recorder-capture --test linux_x11 -- --ignored`
#![cfg(target_os = "linux")]

use recorder_capture::{AudioFormat, CaptureTarget, Recorder, RecordingOptions, RgbaLayer};
use std::{
    f32::consts::TAU,
    fs,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const STEREO_48K: AudioFormat = AudioFormat { sample_rate: 48_000, channels: 2 };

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
#[ignore = "records an X11 display; needs DISPLAY, xrandr and FFmpeg"]
fn cross_platform_x11_freeze_overlay_pause_audio_and_mp4_path_work() {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("recorder-capture-x11-{stamp}"));
    fs::create_dir_all(&dir).unwrap();
    let output = dir.join("video.mp4");
    let target = CaptureTarget::primary_monitor().unwrap();
    let mut options = RecordingOptions::new(&output);
    let track = options.add_audio_track(STEREO_48K).unwrap();
    let recorder = Recorder::start(target, options).unwrap();
    let size = recorder.source_size();
    let mut phase = 0.0;
    record_for(&recorder, track, Duration::from_millis(500), &mut phase);
    recorder.freeze().unwrap();
    let row = size.width as usize * 4;
    let mut red_box = vec![0u8; row * size.height as usize];
    for y in 0..size.height.min(64) as usize {
        red_box[y * row..y * row + (size.width.min(64) as usize * 4)]
            .chunks_exact_mut(4)
            .for_each(|pixel| pixel.copy_from_slice(&[255, 0, 0, 255]));
    }
    recorder.set_overlay(Some(RgbaLayer::new(size, red_box).unwrap())).unwrap();
    let frame = recorder.latest_composed_frame().unwrap();
    assert_eq!(frame.size, size);
    assert_eq!(&frame.bgra[..4], &[0, 0, 255, 255]);
    let paused_at = recorder.pause().unwrap();
    thread::sleep(Duration::from_millis(300));
    assert!(!recorder.write_audio(track, &[0.0; 960], paused_at).unwrap());
    assert_eq!(recorder.position(), paused_at);
    recorder.resume().unwrap();
    recorder.unfreeze();
    recorder.set_overlay(None).unwrap();
    record_for(&recorder, track, Duration::from_millis(500), &mut phase);
    let report = recorder.stop().unwrap();
    let bytes = fs::metadata(&output).unwrap().len();
    assert!(bytes > 0);
    assert!(report.frames_written > 0);
    assert!(report.duration >= Duration::from_millis(700), "{:?}", report.duration);
    assert!(report.duration < Duration::from_millis(1_500), "{:?}", report.duration);
    if std::env::var_os("RECORDER_CAPTURE_KEEP").is_none() {
        fs::remove_dir_all(&dir).unwrap();
    }
}
