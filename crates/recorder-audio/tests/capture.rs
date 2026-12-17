use recorder_audio::{AudioError, PROCESS_LOOPBACK_MIN_BUILD, require_process_loopback};

#[test]
fn process_loopback_is_unsupported_before_build_20348() {
    assert_eq!(PROCESS_LOOPBACK_MIN_BUILD, 20_348);
    assert_eq!(
        require_process_loopback(19_045),
        Err(AudioError::Unsupported {
            feature: "process-tree loopback capture",
            required_build: 20_348,
            current_build: 19_045,
        })
    );
    assert_eq!(require_process_loopback(20_348), Ok(()));
    assert_eq!(require_process_loopback(26_100), Ok(()));
}

#[cfg(windows)]
mod windows {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use recorder_audio::{
        AudioCapture, AudioChunk, AudioError, AudioEvent, CaptureSource, shared_clock,
    };

    fn start(sources: &[CaptureSource]) -> Result<AudioCapture, AudioError> {
        AudioCapture::start(sources, shared_clock(Instant::now()), |_| {})
    }

    #[test]
    fn no_sources_is_rejected() {
        assert!(matches!(start(&[]), Err(AudioError::InvalidSources(_))));
    }

    #[test]
    fn the_same_source_kind_twice_is_rejected() {
        let sources = [
            CaptureSource::Application { process_id: 1 },
            CaptureSource::Application { process_id: 2 },
        ];
        assert!(matches!(start(&sources), Err(AudioError::InvalidSources(_))));
    }

    /// Captures `source` for one second and reports what arrived.
    fn smoke(source: CaptureSource) {
        let chunks: Arc<Mutex<Vec<AudioChunk>>> = Arc::default();
        let errors: Arc<Mutex<Vec<AudioError>>> = Arc::default();
        let (c, e) = (chunks.clone(), errors.clone());
        let clock_start = Instant::now();
        let capture = AudioCapture::start(&[source], shared_clock(clock_start), move |event| {
            match event {
                AudioEvent::Chunk(chunk) => c.lock().unwrap().push(chunk),
                AudioEvent::Failed { error, .. } => e.lock().unwrap().push(error),
            }
        })
        .unwrap_or_else(|error| panic!("{source:?} failed to start: {error}"));
        std::thread::sleep(Duration::from_secs(1));
        capture.stop();
        let elapsed = clock_start.elapsed();

        let chunks = chunks.lock().unwrap();
        let frames: usize = chunks.iter().map(AudioChunk::frames).sum();
        println!(
            "{source:?}: {} chunks, {frames} frames, format {:?}, last media_time {:?}, errors {:?}",
            chunks.len(),
            chunks.first().map(|c| (c.sample_rate, c.channels)),
            chunks.last().map(|c| c.media_time),
            errors.lock().unwrap()
        );
        assert!(errors.lock().unwrap().is_empty());
        assert!(!chunks.is_empty(), "no audio chunks in 1 s");
        assert!(chunks.windows(2).all(|w| w[0].media_time <= w[1].media_time));
        assert!(chunks.last().unwrap().media_time <= elapsed, "media_time ahead of the clock");
    }

    #[test]
    #[ignore = "needs a microphone"]
    fn hardware_microphone_one_second() {
        smoke(CaptureSource::Microphone);
    }

    #[test]
    #[ignore = "needs an audio render device"]
    fn hardware_system_loopback_one_second() {
        smoke(CaptureSource::SystemMix);
    }

    #[test]
    #[ignore = "needs an audio render device and Windows build 20348+"]
    fn hardware_application_loopback_one_second() {
        smoke(CaptureSource::Application { process_id: std::process::id() });
    }
}
