//! Pause versus in-flight delivery, and per-source non-overlap.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use recorder_audio::{AudioSource, Timeline, shared_clock};

const MS: Duration = Duration::from_millis(1);

#[test]
fn overlapping_packet_starts_where_the_previous_chunk_ended() {
    let t0 = Instant::now();
    let timeline = Timeline::new(shared_clock(t0));
    // 480 frames at 48 kHz = 10 ms.
    let first = timeline
        .stamp(AudioSource::Microphone, 48_000, 1, vec![0.1; 480], t0 + 1_000 * MS)
        .unwrap();
    let second = timeline
        .stamp(AudioSource::Microphone, 48_000, 1, vec![0.1; 480], t0 + 1_005 * MS)
        .unwrap();
    assert_eq!(first.media_time, 1_000 * MS);
    assert_eq!(second.media_time, 1_010 * MS);
    // Other sources keep their own continuity.
    let app = timeline
        .stamp(AudioSource::Application, 48_000, 1, vec![0.1; 480], t0 + 1_005 * MS)
        .unwrap();
    assert_eq!(app.media_time, 1_005 * MS);
}

#[test]
fn pause_waits_for_an_in_flight_delivery_and_blocks_later_ones() {
    let t0 = Instant::now();
    let timeline = Arc::new(Timeline::new(shared_clock(t0)));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let worker_timeline = timeline.clone();
    let worker = thread::spawn(move || {
        worker_timeline.deliver(AudioSource::Microphone, 48_000, 1, vec![0.1; 480], Instant::now(), |_| {
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        })
    });
    entered_rx.recv().unwrap();

    let paused = Arc::new(AtomicBool::new(false));
    let (pauser_timeline, pauser_flag) = (timeline.clone(), paused.clone());
    let pauser = thread::spawn(move || {
        pauser_timeline.pause(Instant::now());
        pauser_flag.store(true, Ordering::SeqCst);
    });
    thread::sleep(100 * MS);
    assert!(!paused.load(Ordering::SeqCst), "pause returned while a chunk was being delivered");

    release_tx.send(()).unwrap();
    pauser.join().unwrap();
    assert!(worker.join().unwrap(), "the in-flight chunk was delivered");
    assert!(paused.load(Ordering::SeqCst));
    assert!(!timeline.deliver(AudioSource::Microphone, 48_000, 1, vec![0.1; 480], Instant::now(), |_| {
        panic!("delivered after pause returned")
    }));
}

#[test]
fn pause_from_inside_a_delivery_does_not_deadlock() {
    let t0 = Instant::now();
    let timeline = Timeline::new(shared_clock(t0));
    let delivered = timeline.deliver(AudioSource::Microphone, 48_000, 1, vec![0.1; 480], t0 + MS, |_| {
        timeline.pause(t0 + 2 * MS);
    });
    assert!(delivered);
    assert_eq!(timeline.stamp(AudioSource::Microphone, 48_000, 1, vec![0.1; 4], t0 + 3 * MS), None);
}
