use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use recorder_transcribe::{
    AudioSource, LiveUpdate, LiveWhisper, TranscribeError, TranscriptSegment, Unavailable, WhisperConfig,
};

const RATE: u32 = 16_000;
const WAIT: Duration = Duration::from_secs(5);
// A real CLI reloads the model per window; allow a slow or busy machine.
const REAL_WAIT: Duration = Duration::from_secs(60);

fn fake_cli(windows: &str, unix: &str) -> (tempfile::TempDir, WhisperConfig) {
    let dir = tempfile::tempdir().unwrap();
    let (name, body) = if cfg!(windows) {
        ("whisper.cmd", format!("@echo off\n{windows}\n").replace('\n', "\r\n"))
    } else {
        ("whisper.sh", format!("#!/bin/sh\n{unix}\n"))
    };
    let cli = dir.path().join(name);
    std::fs::write(&cli, body.replace("@DIR@", &dir.path().to_string_lossy())).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let model = dir.path().join("model.bin");
    std::fs::write(&model, b"fake model").unwrap();
    let mut config = WhisperConfig::new(cli, model);
    config.timeout = WAIT * 2;
    (dir, config)
}

fn replying_cli() -> (tempfile::TempDir, WhisperConfig) {
    // Pin preview-only thread limiting and write valid JSON with an offset.
    fake_cli(
        r#"if not "%~1"=="-m" exit /b 31
if not "%~3"=="-f" exit /b 32
if not "%~5"=="-oj" exit /b 33
if not "%~6"=="-of" exit /b 34
if not "%~8"=="-l" exit /b 35
if not "%~9"=="auto" exit /b 36
set "IN=%~4"
set "OUT=%~7"
shift
shift
if not "%~8"=="-t" exit /b 37
if not "%~9"=="2" exit /b 38
copy /Y "%IN%" "@DIR@\received.wav" >nul
>> "@DIR@\calls" echo called
> "%OUT%.json" echo {"transcription":[{"offsets":{"from":250,"to":750},"text":" preview "}]}"#,
        r#"[ "$1" = -m ] && [ "$3" = -f ] && [ "$5" = -oj ] && [ "$6" = -of ] && [ "$8" = -l ] && [ "$9" = auto ] && [ "${10}" = -t ] && [ "${11}" = 2 ] || exit 31
cp "$4" "@DIR@/received.wav"
echo called >> "@DIR@/calls"
printf '%s' '{"transcription":[{"offsets":{"from":250,"to":750},"text":" preview "}]}' > "$7.json""#,
    )
}

/// Like `spinning_cli`, but appends to `alive` on every loop iteration so a
/// test can observe whether the process is still running.
fn heartbeat_cli() -> (tempfile::TempDir, WhisperConfig) {
    fake_cli(
        r#"> "@DIR@\started" echo %~4
:spin
>> "@DIR@\alive" echo x
goto spin"#,
        r#"printf '%s\n' "$4" > "@DIR@/started"
while :; do echo x >> "@DIR@/alive"; done"#,
    )
}

fn spinning_cli() -> (tempfile::TempDir, WhisperConfig) {
    fake_cli(
        r#"> "@DIR@\started" echo %~4
echo preview loading 1>&2
:spin
goto spin"#,
        r#"printf '%s\n' "$4" > "@DIR@/started"
echo 'preview loading' >&2
while :; do :; done"#,
    )
}

fn wait_within<T>(limit: Duration, mut poll: impl FnMut() -> Option<T>) -> Option<T> {
    let started = Instant::now();
    loop {
        if let Some(result) = poll() {
            return Some(result);
        }
        if started.elapsed() >= limit {
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for<T>(why: &str, poll: impl FnMut() -> Option<T>) -> T {
    wait_within(WAIT, poll).unwrap_or_else(|| panic!("{why}"))
}

/// Queues the packets of one window. `try_push` may reject a packet while
/// the worker holds the window lock or has not taken the previous window;
/// a lock rejection also starts a fresh window, so retrying only the rejected
/// packet would shift the window's origin. Restart from the first packet
/// instead: the queued window is then the same for every interleaving.
fn push_window_within(limit: Duration, live: &LiveWhisper, rate: u32, channels: u16, packets: &[(&[f32], Duration)]) {
    let accepted = wait_within(limit, || {
        packets.iter().all(|(pcm, origin)| live.try_push(pcm, rate, channels, *origin)).then_some(())
    });
    assert!(accepted.is_some(), "preview did not accept the window within {limit:?}");
}

fn push_window(live: &LiveWhisper, rate: u32, channels: u16, packets: &[(&[f32], u64)]) {
    let packets: Vec<_> = packets.iter().map(|(pcm, secs)| (*pcm, Duration::from_secs(*secs))).collect();
    push_window_within(WAIT, live, rate, channels, &packets);
}

fn segment(live: &LiveWhisper, source: AudioSource, origin_secs: u64) {
    match wait_for("no live update before Stop", || live.try_update()) {
        LiveUpdate::Transcript(transcript) => assert_eq!(
            transcript.segments,
            [TranscriptSegment {
                start_ms: origin_secs * 1_000 + 250,
                end_ms: origin_secs * 1_000 + 750,
                source,
                text: "preview".to_owned(),
            }]
        ),
        other => panic!("expected a transcript, got {other:?}"),
    }
}

fn started_input(dir: &Path) -> String {
    wait_for("fake preview CLI did not start", || {
        let path = std::fs::read_to_string(dir.join("started")).ok()?;
        (!path.trim().is_empty()).then(|| path.trim().to_owned())
    })
}

fn assert_reaped(input: &str) {
    let scratch = Path::new(input).parent().unwrap();
    wait_for("preview did not reap the child and clean up its temporary directory", || {
        (!scratch.exists()).then_some(())
    });
}

#[test]
#[ignore = "needs a real Whisper CLI, model, and a synthetic speech WAV"]
fn real_whisper_emits_text_during_a_preview() {
    let Some(path) = std::env::var_os("VIDEO_PROMPTING_TEST_SPEECH_WAV") else {
        eprintln!("skipping: VIDEO_PROMPTING_TEST_SPEECH_WAV is not set");
        return;
    };
    let wav = hound::WavReader::open(&path).unwrap_or_else(|e| panic!("cannot open speech WAV {path:?}: {e}"));
    let spec = wav.spec();
    assert_eq!(
        (spec.sample_rate, spec.channels, spec.bits_per_sample),
        (RATE, 1, 16),
        "speech WAV must be 16 kHz, mono, 16-bit"
    );
    let pcm: Vec<_> = wav.into_samples::<i16>().take(4 * RATE as usize)
        .map(|pcm| f32::from(pcm.unwrap()) / 32768.0).collect();
    assert_eq!(pcm.len(), 4 * RATE as usize, "fixture needs four seconds of audio");
    let config = WhisperConfig::from_env()
        .unwrap_or_else(|reason| panic!("set VIDEO_PROMPTING_WHISPER_CLI and _MODEL: {reason:?}"));
    let live = LiveWhisper::start(Some(config), AudioSource::Microphone).unwrap();
    let origin = Duration::from_secs(25);
    let packets: Vec<_> = pcm.chunks((RATE / 10) as usize).enumerate()
        .map(|(i, packet)| (packet, origin + Duration::from_millis(i as u64 * 100)))
        .collect();
    push_window_within(REAL_WAIT, &live, RATE, 1, &packets);
    let queued = Instant::now();
    let Some(update) = wait_within(REAL_WAIT, || live.try_update()) else {
        panic!(
            "no preview update within {REAL_WAIT:?} after queueing a 4 s speech window; \
             the CLI neither produced text nor reported an error (is the machine overloaded?)"
        );
    };
    let LiveUpdate::Transcript(transcript) = update else {
        panic!("expected preview text after {:?}, got {update:?}", queued.elapsed());
    };
    eprintln!("preview text after {:?}: {:?}", queued.elapsed(), transcript.segments);
    assert!(!transcript.segments.is_empty());
    assert!(transcript.segments.iter().all(|segment| {
        segment.source == AudioSource::Microphone && segment.start_ms >= 25_000
            && !segment.text.trim().is_empty()
    }));
    live.cancel();
}

#[test]
fn emits_normalized_timed_updates_before_stop_and_skips_exact_digital_silence() {
    let (dir, config) = replying_cli();
    let live = LiveWhisper::start(Some(config), AudioSource::Application).unwrap();
    push_window(&live, RATE, 1, &[(&vec![-0.0; RATE as usize * 4], 0)]);
    let rate = 32_000;
    let pcm: Vec<_> = (0..rate * 2).flat_map(|_| [0.50, 0.25]).collect();
    for origin in [4, 8] {
        push_window(&live, rate, 2, &[(&pcm, origin), (&pcm, origin + 2)]);
        segment(&live, AudioSource::Application, origin);
    }
    assert_eq!(std::fs::read_to_string(dir.path().join("calls")).unwrap().lines().count(), 2);
    let mut wav = hound::WavReader::open(dir.path().join("received.wav")).unwrap();
    assert_eq!(
        (wav.spec().channels, wav.spec().sample_rate, wav.spec().bits_per_sample, wav.duration()),
        (1, RATE, 16, RATE * 4)
    );
    assert_eq!(wav.samples::<i16>().nth(RATE as usize).unwrap().unwrap(), 12_288);
}

#[test]
fn timestamp_gap_does_not_concatenate_pcm() {
    let (_dir, config) = replying_cli();
    let live = LiveWhisper::start(Some(config), AudioSource::System).unwrap();
    let pcm = vec![0.25; RATE as usize * 2];
    push_window(&live, RATE, 1, &[(&pcm, 0)]);
    push_window(&live, RATE, 1, &[(&pcm, 10), (&pcm, 12)]);
    segment(&live, AudioSource::System, 10);
}

/// Queues half a window at 0 s, then `reset` must discard it: the next
/// complete window starts at 2 s instead of concatenating onto 0 s.
fn assert_resets_the_window(reset: impl FnOnce(&LiveWhisper), rate: u32, channels: u16) {
    let (dir, config) = replying_cli();
    let live = LiveWhisper::start(Some(config), AudioSource::Microphone).unwrap();
    push_window(&live, RATE, 1, &[(&vec![0.25; RATE as usize * 2], 0)]);
    reset(&live);
    let half = vec![0.25; rate as usize * usize::from(channels) * 2];
    push_window(&live, rate, channels, &[(&half, 2), (&half, 4)]);
    segment(&live, AudioSource::Microphone, 2);
    let wav = hound::WavReader::open(dir.path().join("received.wav")).unwrap();
    assert_eq!((wav.spec().channels, wav.spec().sample_rate, wav.duration()), (1, RATE, RATE * 4));
}

#[test]
fn rejects_invalid_packet_formats_and_starts_a_fresh_window() {
    let cases: [(&str, Vec<f32>, u32, u16); 5] = [
        ("rate * channels overflow", vec![0.25; 65_535], u32::MAX, u16::MAX),
        ("zero sample rate", vec![0.25; 16], 0, 1),
        ("zero channels", vec![0.25; 16], RATE, 0),
        ("above 384k samples/s", vec![0.25; 4], 192_001, 2),
        ("length not a multiple of channels", vec![0.25; 3], RATE, 2),
    ];
    for (why, packet, rate, channels) in cases {
        assert_resets_the_window(
            |live| assert!(!live.try_push(&packet, rate, channels, Duration::from_secs(2)), "accepted {why}"),
            RATE,
            1,
        );
    }
}

#[test]
fn rejects_packets_beyond_the_window_bound_and_starts_a_fresh_window() {
    // The bound is 4.25 s of the packet's format: 68,000 mono samples at 16 kHz.
    let over_empty = vec![0.25; RATE as usize * 9 / 2];
    let over_pending = vec![0.25; RATE as usize * 5 / 2];
    for (why, packet) in [("4.5 s packet", over_empty), ("2.5 s onto 2 s pending", over_pending)] {
        assert_resets_the_window(
            |live| assert!(!live.try_push(&packet, RATE, 1, Duration::from_secs(2)), "accepted {why}"),
            RATE,
            1,
        );
    }
}

#[test]
fn accepts_packets_at_the_format_and_window_bounds() {
    let (dir, config) = replying_cli();
    let live = LiveWhisper::start(Some(config), AudioSource::Microphone).unwrap();
    assert!(live.try_push(&[0.25; 384], 192_000, 2, Duration::ZERO), "rejected exactly 384k samples/s");
    push_window(&live, RATE, 1, &[(&vec![0.25; RATE as usize * 17 / 4], 3)]);
    segment(&live, AudioSource::Microphone, 3);
    let wav = hound::WavReader::open(dir.path().join("received.wav")).unwrap();
    assert_eq!(wav.duration(), RATE * 17 / 4);
}

#[test]
fn mid_window_format_change_starts_a_fresh_window() {
    // Channel count change (2 s mono, then stereo) and sample-rate change.
    assert_resets_the_window(|_| (), RATE, 2);
    assert_resets_the_window(|_| (), 32_000, 1);
}

#[test]
fn pause_boundary_does_not_concatenate_pcm_even_on_a_contiguous_media_clock() {
    let (_dir, config) = replying_cli();
    let live = LiveWhisper::start(Some(config), AudioSource::Microphone).unwrap();
    let pcm = vec![0.25; RATE as usize * 2];
    push_window(&live, RATE, 1, &[(&pcm, 0)]);
    live.mark_discontinuity();
    push_window(&live, RATE, 1, &[(&pcm, 2), (&pcm, 4)]);
    segment(&live, AudioSource::Microphone, 2);
}

#[test]
fn full_queue_drops_without_waiting_and_explicit_cancel_reaps_the_child() {
    let (dir, config) = spinning_cli();
    let live = LiveWhisper::start(Some(config), AudioSource::Microphone).unwrap();
    let pcm = vec![0.25; RATE as usize * 4];
    push_window(&live, RATE, 1, &[(&pcm, 0)]);
    let input = started_input(dir.path());
    assert!(Path::new(&input).is_file());
    push_window(&live, RATE, 1, &[(&pcm, 4)]);
    let started = Instant::now();
    for i in 2..130 {
        assert!(
            !live.try_push(&pcm, RATE, 1, Duration::from_secs(i * 4)),
            "accepted backlog window {i}"
        );
    }
    assert!(started.elapsed() < WAIT, "capture was blocked waiting for the preview child");
    assert!(live.try_update().is_none());
    live.cancel();
    assert!(!live.try_push(&pcm, RATE, 1, Duration::from_secs(520)));
    assert_reaped(&input);
    assert!(live.try_update().is_none(), "cancellation should not report an error");
}

#[test]
fn dropping_the_handle_reaps_the_child_and_scratch_before_returning() {
    let (dir, config) = heartbeat_cli();
    let live = LiveWhisper::start(Some(config), AudioSource::Microphone).unwrap();
    push_window(&live, RATE, 1, &[(&vec![0.25; RATE as usize * 4], 0)]);
    let input = started_input(dir.path());
    let alive = dir.path().join("alive");
    wait_for("fake CLI did not start its heartbeat", || alive.is_file().then_some(()));
    drop(live);
    let scratch = Path::new(&input).parent().unwrap();
    assert!(!scratch.exists(), "Drop returned before removing the preview scratch directory");
    let beats = std::fs::metadata(&alive).unwrap().len();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        std::fs::metadata(&alive).unwrap().len(),
        beats,
        "Drop returned while the preview CLI was still running"
    );
}

#[test]
fn missing_cli_is_terminal_and_does_not_accept_pcm() {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("missing-whisper.exe");
    let config = WhisperConfig::new(&cli, dir.path().join("model.bin"));
    let live = LiveWhisper::start(Some(config), AudioSource::Microphone).unwrap();
    match wait_for("no unavailable update", || live.try_update()) {
        LiveUpdate::Unavailable(reason) => assert_eq!(reason, Unavailable::CliNotFound(cli)),
        other => panic!("expected unavailable, got {other:?}"),
    }
    assert!(!live.try_push(&[0.25], RATE, 1, Duration::ZERO));
    assert!(live.try_update().is_none());
}

#[test]
fn failed_cli_reports_stderr_once_and_ends_the_preview() {
    let (_dir, config) = fake_cli("echo bad model 1>&2\nexit /b 3", "echo bad model >&2\nexit 3");
    let live = LiveWhisper::start(Some(config), AudioSource::Microphone).unwrap();
    let pcm = vec![0.25; RATE as usize * 4];
    push_window(&live, RATE, 1, &[(&pcm, 0)]);
    match wait_for("no failed update", || live.try_update()) {
        LiveUpdate::Failed(TranscribeError::Failed { code, stderr_tail }) => {
            assert_eq!(code, Some(3));
            assert_eq!(stderr_tail, "bad model");
        }
        other => panic!("expected CLI failure, got {other:?}"),
    }
    assert!(!live.try_push(&pcm, RATE, 1, Duration::from_secs(4)));
    assert!(live.try_update().is_none());
}

#[test]
fn preview_honors_the_one_shot_timeout_and_reaps_the_child() {
    let (dir, mut config) = spinning_cli();
    config.timeout = Duration::from_millis(700);
    let live = LiveWhisper::start(Some(config), AudioSource::System).unwrap();
    push_window(&live, RATE, 1, &[(&vec![0.25; RATE as usize * 4], 0)]);
    let input = started_input(dir.path());
    match wait_for("no timeout update", || live.try_update()) {
        LiveUpdate::Failed(TranscribeError::TimedOut { after, stderr_tail }) => {
            assert_eq!(after, Duration::from_millis(700));
            assert_eq!(stderr_tail, "preview loading");
        }
        other => panic!("expected timeout, got {other:?}"),
    }
    assert_reaped(&input);
}
