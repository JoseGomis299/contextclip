use recorder_audio::{AudioSource as Source, Timeline, shared_clock};
use recorder_session::RecordingState;
use std::{
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(2);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[test]
fn mute_preserves_stereo_narration_and_unmute_restores_both_loopbacks() {
    let t = Instant::now();
    let timeline = Timeline::new(shared_clock(t));
    let pcm = [-0.75, 0.125, 0.0, 0.5];
    let samples = |source, at| {
        timeline
            .stamp(source, 48_000, 2, pcm.to_vec(), at)
            .unwrap()
            .samples
    };
    for source in [Source::Microphone, Source::System, Source::Application] {
        timeline.set_muted(source, true);
    }
    assert_eq!(samples(Source::Microphone, t), pcm);
    assert_eq!(samples(Source::System, t), [0.0; 4]);
    assert_eq!(samples(Source::Application, t), [0.0; 4]);
    for source in [Source::System, Source::Application] {
        timeline.set_muted(source, false);
        assert_eq!(samples(source, t + ms(10)), pcm);
    }
}

#[test]
fn pause_drains_held_callback_and_rejects_late_paused_packets() {
    let t = Instant::now();
    let clock = shared_clock(t);
    let timeline = Arc::new(Timeline::new(clock.clone()));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let delivery = timeline.clone();
    let worker = thread::spawn(move || {
        assert!(delivery.deliver(
            Source::Microphone,
            48_000,
            1,
            vec![0.4; 480],
            t + ms(11_995),
            |chunk| {
                entered_tx.send(chunk).unwrap();
                release_rx.recv_timeout(WAIT).unwrap();
            }
        ));
    });
    let prev = entered_rx.recv_timeout(WAIT).unwrap();
    let (paused_tx, paused_rx) = mpsc::channel();
    let pause = timeline.clone();
    let pauser = thread::spawn(move || {
        pause.pause(t + ms(12_000));
        paused_tx.send(()).unwrap();
    });
    let start = Instant::now();
    while clock.lock().unwrap().state() != RecordingState::Paused {
        assert!(start.elapsed() < WAIT, "pause did not reach the shared clock");
        thread::yield_now();
    }
    assert!(matches!(
        paused_rx.recv_timeout(ms(30)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    release_tx.send(()).unwrap();
    paused_rx.recv_timeout(WAIT).unwrap();
    worker.join().unwrap();
    pauser.join().unwrap();
    let reject = |at| {
        assert!(!timeline.deliver(
            Source::Microphone,
            48_000,
            1,
            vec![0.9; 480],
            t + ms(at),
            |_| panic!("delivered packet captured at {at} ms")
        ))
    };
    reject(12_001); // Dequeued after pause() returned.
    timeline.resume(t + ms(22_000));
    reject(12_000); // First instant of the pause, dequeued after resume.
    reject(21_999); // Last millisecond before resume.
    let packet = |at| {
        timeline
            .stamp(Source::Microphone, 48_000, 1, vec![0.4; 480], t + ms(at))
            .unwrap()
    };
    let next = packet(22_000);
    let span = Duration::from_secs_f64(prev.frames() as f64 / f64::from(prev.sample_rate));
    assert!(next.media_time + ms(2) >= prev.media_time + span);
    // 12 s recorded, 10 s paused, 3 s more: 00:15 on the media timeline.
    assert_eq!(packet(25_000).media_time, ms(15_000));
}

#[cfg(windows)]
#[test]
#[ignore = "needs a microphone"]
fn normal_stop_returns_while_callback_is_held() {
    use recorder_audio::{AudioCapture, AudioEvent, CaptureSource};
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let first = AtomicBool::new(true);
    let capture = AudioCapture::start(
        &[CaptureSource::Microphone],
        shared_clock(Instant::now()),
        move |event| {
            if matches!(event, AudioEvent::Chunk(_)) && first.swap(false, Ordering::SeqCst) {
                entered_tx.send(()).unwrap();
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(4));
            }
        },
    )
    .unwrap();
    entered_rx.recv_timeout(WAIT).unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    let stopper = thread::spawn(move || {
        let at = Instant::now();
        capture.stop();
        done_tx.send(at.elapsed()).unwrap();
    });
    let elapsed = done_rx.recv_timeout(WAIT);
    release_tx.send(()).unwrap();
    stopper.join().unwrap();
    let elapsed = elapsed.expect("normal stop should return before the held callback is released");
    assert!(elapsed < WAIT);
}
