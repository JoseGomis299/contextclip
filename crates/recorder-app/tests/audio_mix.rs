use std::time::{Duration, Instant};

use recorder_app::audio_mix::{TRACK_FORMAT, StereoConverter, aligned_clock};
use recorder_session::{ClockError, RecordingState};

#[test]
fn the_audio_clock_is_aligned_to_the_video_position_and_drops_earlier_packets() {
    let now = Instant::now();
    let clock = aligned_clock(Duration::from_millis(12_000), now);
    assert_eq!(clock.state(), RecordingState::Recording);
    assert_eq!(clock.position(now), Ok(Duration::from_millis(12_000)));
    assert_eq!(clock.position(now + Duration::from_millis(3_000)), Ok(Duration::from_millis(15_000)));
    // A packet captured before the (re)alignment, e.g. during a pause, has no
    // place on the timeline.
    assert_eq!(clock.position(now - Duration::from_millis(1)), Err(ClockError::TimeWentBackwards));
}

#[test]
fn the_video_tracks_are_48k_stereo() {
    assert_eq!((TRACK_FORMAT.sample_rate, TRACK_FORMAT.channels), (48_000, 2));
}

#[test]
fn stereo_48k_passes_through_unchanged() {
    let mut converter = StereoConverter::new(48_000, 2);
    assert_eq!(converter.convert(&[0.1, -0.1, 0.2, -0.2]), [0.1, -0.1, 0.2, -0.2]);
}

#[test]
fn mono_is_duplicated_and_extra_channels_are_averaged() {
    let mut mono = StereoConverter::new(48_000, 1);
    assert_eq!(mono.convert(&[0.5, -0.25]), [0.5, 0.5, -0.25, -0.25]);
    // A 4-channel microphone array becomes the average on both sides.
    let mut array = StereoConverter::new(48_000, 4);
    assert_eq!(array.convert(&[0.125, 0.375, 0.5, 0.75, 1.0, 1.0, 0.0, 0.0]), [0.4375, 0.4375, 0.5, 0.5]);
}

#[test]
fn other_rates_are_resampled_to_48k_across_chunk_boundaries() {
    let mut converter = StereoConverter::new(44_100, 2);
    let chunk: Vec<f32> = [0.25, -0.25].repeat(441);
    let mut frames = 0;
    for _ in 0..100 {
        let out = converter.convert(&chunk);
        assert!(out.chunks_exact(2).all(|f| (f[0] - 0.25).abs() < 1e-6 && (f[1] + 0.25).abs() < 1e-6));
        frames += out.len() / 2;
    }
    // One second of 44.1 kHz input is one second at 48 kHz, within a frame.
    assert!((47_999..=48_001).contains(&frames), "{frames} frames");
}

#[test]
fn a_ramp_stays_continuous_when_upsampled() {
    let mut converter = StereoConverter::new(24_000, 1);
    let first = converter.convert(&[0.0, 0.1, 0.2]);
    let second = converter.convert(&[0.3, 0.4]);
    let left: Vec<f32> = first.iter().chain(&second).step_by(2).copied().collect();
    let expected = [0.0, 0.05, 0.1, 0.15, 0.2, 0.25, 0.3, 0.35, 0.4];
    assert_eq!(left.len(), expected.len(), "{left:?}");
    for (got, want) in left.iter().zip(expected) {
        assert!((got - want).abs() < 1e-6, "{left:?}");
    }
}
