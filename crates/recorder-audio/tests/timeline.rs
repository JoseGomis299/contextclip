use std::time::{Duration, Instant};

use recorder_audio::{AudioSource, Timeline, shared_clock};

const SECOND: Duration = Duration::from_secs(1);

#[test]
fn chunks_are_stamped_with_recording_clock_position() {
    let t0 = Instant::now();
    let timeline = Timeline::new(shared_clock(t0));
    let chunk = timeline
        .stamp(AudioSource::Microphone, 48_000, 2, vec![0.25; 960], t0 + 2 * SECOND)
        .expect("chunk while recording");
    assert_eq!(chunk.media_time, 2 * SECOND);
    assert_eq!(chunk.source, AudioSource::Microphone);
    assert_eq!((chunk.sample_rate, chunk.channels), (48_000, 2));
    assert_eq!(chunk.samples, vec![0.25; 960]);
}

#[test]
fn pause_gap_is_excluded_from_media_time() {
    // S6: record 12 s, pause 10 s, resume; audio 3 s later sits at 00:15, not 00:25.
    let t0 = Instant::now();
    let timeline = Timeline::new(shared_clock(t0));
    timeline.pause(t0 + 12 * SECOND);
    assert_eq!(
        timeline.stamp(AudioSource::Microphone, 48_000, 1, vec![0.1; 480], t0 + 15 * SECOND),
        None,
        "no chunks while paused"
    );
    timeline.resume(t0 + 22 * SECOND);
    assert_eq!(
        timeline.stamp(AudioSource::Microphone, 48_000, 1, vec![0.1; 480], t0 + 20 * SECOND),
        None,
        "audio captured during the pause but read after resuming is dropped"
    );
    let chunk = timeline
        .stamp(AudioSource::Microphone, 48_000, 1, vec![0.1; 480], t0 + 25 * SECOND)
        .expect("chunk after resume");
    assert_eq!(chunk.media_time, 15 * SECOND);
}

#[test]
fn pausing_twice_or_resuming_while_recording_is_harmless() {
    let t0 = Instant::now();
    let timeline = Timeline::new(shared_clock(t0));
    timeline.resume(t0 + SECOND);
    timeline.pause(t0 + 2 * SECOND);
    timeline.pause(t0 + 3 * SECOND);
    timeline.resume(t0 + 4 * SECOND);
    let chunk = timeline
        .stamp(AudioSource::System, 48_000, 2, vec![0.0; 2], t0 + 5 * SECOND)
        .expect("chunk after resume");
    assert_eq!(chunk.media_time, 3 * SECOND);
}

#[test]
fn muted_source_emits_silence_of_equal_length_and_microphone_is_unaffected() {
    let t0 = Instant::now();
    let timeline = Timeline::new(shared_clock(t0));
    timeline.set_muted(AudioSource::Application, true);

    let app = timeline
        .stamp(AudioSource::Application, 48_000, 2, vec![0.5; 960], t0 + SECOND)
        .expect("muted sources still produce chunks");
    assert_eq!(app.samples, vec![0.0; 960]);
    assert_eq!(app.media_time, SECOND);

    let mic = timeline
        .stamp(AudioSource::Microphone, 48_000, 1, vec![0.5; 480], t0 + SECOND)
        .expect("microphone chunk");
    assert_eq!(mic.samples, vec![0.5; 480]);

    timeline.set_muted(AudioSource::Application, false);
    let app = timeline
        .stamp(AudioSource::Application, 48_000, 2, vec![0.5; 960], t0 + 2 * SECOND)
        .expect("unmuted chunk");
    assert_eq!(app.samples, vec![0.5; 960]);
}
