//! Regression tests from the independent T7 verification.

use std::time::{Duration, Instant};

use recorder_audio::{AudioSource, Timeline, shared_clock};

#[test]
fn mute_controls_do_not_silence_microphone() {
    let t0 = Instant::now();
    let timeline = Timeline::new(shared_clock(t0));
    for source in [AudioSource::System, AudioSource::Application, AudioSource::Microphone] {
        timeline.set_muted(source, true);
    }
    let at = t0 + Duration::from_secs(1);
    let stamp = |source| timeline.stamp(source, 48_000, 1, vec![0.4; 4], at).unwrap().samples;
    assert_eq!(stamp(AudioSource::System), vec![0.0; 4]);
    assert_eq!(stamp(AudioSource::Application), vec![0.0; 4]);
    assert_eq!(stamp(AudioSource::Microphone), vec![0.4; 4]);
}

#[cfg(windows)]
mod hardware {
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    use recorder_audio::{AudioCapture, AudioChunk, AudioEvent, CaptureSource, shared_clock};

    #[test]
    #[ignore = "needs a microphone"]
    fn callback_can_stop_its_capture_without_joining_itself() {
        let slot: Arc<Mutex<Option<AudioCapture>>> = Arc::default();
        let (stopped_tx, stopped_rx) = mpsc::channel();
        let callback_slot = slot.clone();
        let capture = AudioCapture::start(
            &[CaptureSource::Microphone],
            shared_clock(Instant::now()),
            move |event| {
                if let AudioEvent::Chunk(_) = event {
                    let taken = callback_slot.lock().unwrap().take();
                    if let Some(capture) = taken {
                        capture.stop();
                        let _ = stopped_tx.send(());
                    }
                }
            },
        )
        .expect("microphone starts");
        *slot.lock().unwrap() = Some(capture);
        stopped_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("stop() called from the callback returns within 2 s");
    }

    #[test]
    #[ignore = "needs a microphone"]
    fn delayed_reads_after_resume_keep_nonoverlapping_packet_times() {
        let chunks: Arc<Mutex<Vec<AudioChunk>>> = Arc::default();
        let sink = chunks.clone();
        let capture = AudioCapture::start(
            &[CaptureSource::Microphone],
            shared_clock(Instant::now()),
            move |event| {
                if let AudioEvent::Chunk(chunk) = event {
                    sink.lock().unwrap().push(chunk);
                    // A slow consumer: packets queue up in WASAPI and are read late.
                    std::thread::sleep(Duration::from_millis(15));
                }
            },
        )
        .expect("microphone starts");
        std::thread::sleep(Duration::from_millis(300));
        capture.pause();
        std::thread::sleep(Duration::from_millis(300));
        capture.resume();
        std::thread::sleep(Duration::from_millis(500));
        capture.stop();

        let chunks = chunks.lock().unwrap();
        assert!(chunks.len() > 2, "got {} chunks", chunks.len());
        for pair in chunks.windows(2) {
            let (prev, next) = (&pair[0], &pair[1]);
            let span = Duration::from_secs_f64(prev.frames() as f64 / f64::from(prev.sample_rate));
            assert!(
                next.media_time + Duration::from_millis(2) >= prev.media_time + span,
                "packet at {:?} overlaps previous {:?} + {span:?}",
                next.media_time,
                prev.media_time
            );
        }
    }
}
