use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use recorder_transcribe::{
    AudioSource, LiveUpdate, LiveWhisper, TranscribeError, TranscriptSegment, Unavailable, WhisperConfig,
};

const RATE: u32 = 16_000;
const WAIT: Duration = Duration::from_secs(5);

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

fn wait_for<T>(why: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(result) = poll() {
            return result;
        }
        assert!(started.elapsed() < WAIT, "{why}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn push(live: &LiveWhisper, pcm: &[f32], rate: u32, channels: u16, origin_secs: u64) {
    wait_for("preview did not accept PCM", || {
        live.try_push(pcm, rate, channels, Duration::from_secs(origin_secs)).then_some(())
    });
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
    let Some(path) = std::env::var_os("VIDEO_PROMPTING_TEST_SPEECH_WAV") else { return };
    let wav = hound::WavReader::open(path).unwrap();
    let spec = wav.spec();
    assert_eq!((spec.sample_rate, spec.channels, spec.bits_per_sample), (RATE, 1, 16));
    let pcm: Vec<_> = wav.into_samples::<i16>().take(4 * RATE as usize)
        .map(|pcm| f32::from(pcm.unwrap()) / 32768.0).collect();
    assert_eq!(pcm.len(), 4 * RATE as usize, "fixture needs four seconds of audio");
    let live = LiveWhisper::start(Some(WhisperConfig::from_env().unwrap()), AudioSource::Microphone).unwrap();
    let origin = Duration::from_secs(25);
    for (i, packet) in pcm.chunks((RATE / 10) as usize).enumerate() {
        wait_for("preview did not accept synthetic speech", || {
            live.try_push(packet, RATE, 1, origin + Duration::from_millis(i as u64 * 100)).then_some(())
        });
    }
    let LiveUpdate::Transcript(transcript) = wait_for("no text before Stop", || live.try_update()) else {
        panic!("expected a transcript from the preview worker");
    };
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
    push(&live, &vec![-0.0; RATE as usize * 4], RATE, 1, 0);
    let rate = 32_000;
    let pcm: Vec<_> = (0..rate * 2).flat_map(|_| [0.50, 0.25]).collect();
    for origin in [4, 6, 8, 10] {
        push(&live, &pcm, rate, 2, origin);
        if origin % 4 == 2 {
            segment(&live, AudioSource::Application, origin - 2);
        }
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
    for origin in [0, 10, 12] {
        push(&live, &pcm, RATE, 1, origin);
    }
    segment(&live, AudioSource::System, 10);
}

#[test]
fn pause_boundary_does_not_concatenate_pcm_even_on_a_contiguous_media_clock() {
    let (_dir, config) = replying_cli();
    let live = LiveWhisper::start(Some(config), AudioSource::Microphone).unwrap();
    let pcm = vec![0.25; RATE as usize * 2];
    push(&live, &pcm, RATE, 1, 0);
    live.mark_discontinuity();
    push(&live, &pcm, RATE, 1, 2);
    push(&live, &pcm, RATE, 1, 4);
    segment(&live, AudioSource::Microphone, 2);
}

#[test]
fn full_queue_drops_without_waiting_and_explicit_cancel_reaps_the_child() {
    let (dir, config) = spinning_cli();
    let live = LiveWhisper::start(Some(config), AudioSource::Microphone).unwrap();
    let pcm = vec![0.25; RATE as usize * 4];
    push(&live, &pcm, RATE, 1, 0);
    let input = started_input(dir.path());
    assert!(Path::new(&input).is_file());
    push(&live, &pcm, RATE, 1, 4);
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
fn dropping_the_handle_reaps_an_in_flight_child() {
    let (dir, config) = spinning_cli();
    let live = LiveWhisper::start(Some(config), AudioSource::Microphone).unwrap();
    push(&live, &vec![0.25; RATE as usize * 4], RATE, 1, 0);
    let input = started_input(dir.path());
    drop(live);
    assert_reaped(&input);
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
    push(&live, &pcm, RATE, 1, 0);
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
    push(&live, &vec![0.25; RATE as usize * 4], RATE, 1, 0);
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
