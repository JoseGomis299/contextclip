use std::f32::consts::PI;
use std::path::{Path, PathBuf};
use std::time::Duration;

use recorder_transcribe::{
    AudioSource, TranscribeError, Transcript, TranscriptSegment, TranscriptionRequest, TranscriptionStatus,
    TranscriptionStep, Unavailable, WhisperConfig, downmix_resample, normalize_wav, parse_server_json,
    parse_whisper_json, transcribe, transcribe_with_steps,
};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/whisper-output.json")
}

fn expected_fixture_transcript(origin_ms: u64) -> Transcript {
    Transcript {
        language: Some("es".to_owned()),
        segments: vec![
            TranscriptSegment {
                start_ms: origin_ms,
                end_ms: origin_ms + 3240,
                source: AudioSource::Microphone,
                text: "Vamos a grabar la pantalla.".to_owned(),
            },
            TranscriptSegment {
                start_ms: origin_ms + 4000,
                end_ms: origin_ms + 7520,
                source: AudioSource::Microphone,
                text: "Ahora pausamos y guardamos una captura.".to_owned(),
            },
        ],
    }
}

fn write_wav(path: &Path, spec: hound::WavSpec, frames: usize, sample: impl Fn(usize, u16) -> f32) {
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    for i in 0..frames {
        for ch in 0..spec.channels {
            let v = sample(i, ch);
            match spec.sample_format {
                hound::SampleFormat::Float => writer.write_sample(v).unwrap(),
                hound::SampleFormat::Int => writer.write_sample((v * 32768.0) as i16).unwrap(),
            }
        }
    }
    writer.finalize().unwrap();
}

fn read_mono16(path: &Path) -> (hound::WavSpec, Vec<f32>) {
    let mut reader = hound::WavReader::open(path).unwrap();
    let spec = reader.spec();
    let samples = reader.samples::<i16>().map(|s| s.unwrap() as f32 / 32768.0).collect();
    (spec, samples)
}

#[test]
fn parses_whisper_cpp_json_with_origin_offset_trimming_and_dropping_empty_segments() {
    let json = std::fs::read(fixture()).unwrap();
    let transcript =
        parse_whisper_json(&json, AudioSource::Microphone, Duration::from_millis(15_000)).unwrap();
    assert_eq!(transcript, expected_fixture_transcript(15_000));
}

#[test]
fn transcripts_are_the_library_types_so_they_store_without_conversion() {
    let transcript: recorder_library::Transcript = expected_fixture_transcript(0);
    let source: recorder_library::AudioSource = transcript.segments[0].source;
    assert_eq!(source, recorder_library::AudioSource::Microphone);
}

#[test]
fn transcript_serializes_with_shared_field_names() {
    let json = serde_json::to_value(expected_fixture_transcript(0)).unwrap();
    assert_eq!(json["language"], "es");
    assert_eq!(json["segments"][1]["start_ms"], 4000);
    assert_eq!(json["segments"][1]["end_ms"], 7520);
    assert_eq!(json["segments"][1]["source"], "microphone");
}

#[test]
fn normalizes_48k_stereo_float_wav_to_16k_mono_int16() {
    let dir = tempfile::tempdir().unwrap();
    let (input, output) = (dir.path().join("in.wav"), dir.path().join("out.wav"));
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    // Left and right carry opposite DC offsets that cancel when downmixed.
    write_wav(&input, spec, 48_000, |i, ch| {
        let tone = 0.5 * (2.0 * PI * 1000.0 * i as f32 / 48_000.0).sin();
        if ch == 0 { tone + 0.2 } else { tone - 0.2 }
    });

    normalize_wav(&input, &output).unwrap();

    let (out_spec, samples) = read_mono16(&output);
    assert_eq!(
        (out_spec.channels, out_spec.sample_rate, out_spec.bits_per_sample, out_spec.sample_format),
        (1, 16_000, 16, hound::SampleFormat::Int)
    );
    assert_eq!(samples.len(), 16_000);
    for i in 200..15_800 {
        let expected = 0.5 * (2.0 * PI * 1000.0 * i as f32 / 16_000.0).sin();
        assert!((samples[i] - expected).abs() < 0.01, "sample {i}: {} vs {expected}", samples[i]);
    }
}

#[test]
fn normalizes_44_1k_stereo_int16_wav() {
    let dir = tempfile::tempdir().unwrap();
    let (input, output) = (dir.path().join("in.wav"), dir.path().join("out.wav"));
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 44_100,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    write_wav(&input, spec, 44_100, |_, ch| if ch == 0 { 0.75 } else { 0.25 });

    normalize_wav(&input, &output).unwrap();

    let (_, samples) = read_mono16(&output);
    assert_eq!(samples.len(), 16_000);
    for (i, s) in samples.iter().enumerate().take(15_800).skip(200) {
        assert!((s - 0.5).abs() < 0.005, "sample {i}: {s}");
    }
}

#[test]
fn normalizes_24_bit_and_32_bit_int_wavs() {
    let dir = tempfile::tempdir().unwrap();
    for bits in [24, 32] {
        let (input, output) = (dir.path().join(format!("in{bits}.wav")), dir.path().join("out.wav"));
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: bits,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&input, spec).unwrap();
        let full = (1i64 << (bits - 1)) as f64;
        for _ in 0..48_000 {
            writer.write_sample((0.75 * full) as i32).unwrap();
            writer.write_sample((0.25 * full) as i32).unwrap();
        }
        writer.finalize().unwrap();

        normalize_wav(&input, &output).unwrap();

        let (_, samples) = read_mono16(&output);
        assert_eq!(samples.len(), 16_000, "{bits}-bit");
        for (i, s) in samples.iter().enumerate().take(15_800).skip(200) {
            assert!((s - 0.5).abs() < 0.005, "{bits}-bit sample {i}: {s}");
        }
    }
}

#[test]
fn resampler_rejects_content_above_8khz_instead_of_aliasing() {
    let tone: Vec<f32> = (0..48_000)
        .map(|i| 0.5 * (2.0 * PI * 12_000.0 * i as f32 / 48_000.0).sin())
        .collect();
    let out = downmix_resample(&tone, 1, 48_000);
    assert_eq!(out.len(), 16_000);
    let peak = out[200..15_800].iter().fold(0f32, |m, s| m.max(s.abs()));
    assert!(peak < 0.02, "12 kHz leaked into 16 kHz output with peak {peak}");
}

#[test]
fn missing_configuration_is_unavailable() {
    let model = Some(PathBuf::from("model.bin"));
    assert_eq!(WhisperConfig::from_parts(None, model), Err(Unavailable::CliNotConfigured));
    let cli = Some(PathBuf::from("whisper-cli.exe"));
    assert_eq!(WhisperConfig::from_parts(cli, None), Err(Unavailable::ModelNotConfigured));

    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("whisper-cli.exe");
    let config = WhisperConfig::new(&missing, dir.path().join("model.bin"));
    let request = TranscriptionRequest {
        wav: dir.path().join("narration.wav"),
        source: AudioSource::Microphone,
        media_origin: Duration::ZERO,
    };
    assert_eq!(
        transcribe(Some(&config), &request).unwrap(),
        TranscriptionStatus::Unavailable(Unavailable::CliNotFound(missing))
    );
}

/// Writes a test-only stand-in for `whisper-cli` into `dir`. `@DIR@` in a
/// body becomes `dir` itself, so the script writes only there: cmd's
/// `%~dp0` is not used because it can resolve to the working directory
/// (the crate) depending on how the script path reaches `cmd`.
fn fake_cli(dir: &Path, windows_body: &str, unix_body: &str) -> PathBuf {
    let here = dir.display().to_string();
    let (name, body) = if cfg!(windows) {
        let body = windows_body.replace("@DIR@", &here).replace('\n', "\r\n");
        ("fake-whisper.cmd", format!("@echo off\r\n{body}\r\n"))
    } else {
        ("fake-whisper.sh", format!("#!/bin/sh\n{}\n", unix_body.replace("@DIR@", &here)))
    };
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

fn fake_setup(windows_body: &str, unix_body: &str) -> (tempfile::TempDir, WhisperConfig, TranscriptionRequest) {
    let dir = tempfile::tempdir().unwrap();
    let cli = fake_cli(dir.path(), windows_body, unix_body);
    let model = dir.path().join("model.bin");
    std::fs::write(&model, b"not a real model").unwrap();
    let wav = dir.path().join("narration.wav");
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    write_wav(&wav, spec, 4_800, |i, _| (i as f32 / 100.0).sin() * 0.1);
    let request = TranscriptionRequest {
        wav,
        source: AudioSource::Application,
        media_origin: Duration::from_millis(2_500),
    };
    (dir, WhisperConfig::new(cli, model), request)
}

#[test]
fn successful_run_parses_output_offsets_segments_and_cleans_temp_files() {
    let fx = fixture().display().to_string();
    let fx_win = fx.replace('/', "\\"); // cmd's `copy` rejects forward slashes
    // Final runs use half the logical CPUs, at least whisper's default of 4
    // and at most 12, never more than the machine has.
    let parallelism = std::thread::available_parallelism().map_or(1, |n| n.get());
    let threads = (parallelism / 2).clamp(4, 12).min(parallelism);
    let windows = format!(
        "if not \"%~1\"==\"-m\" exit /b 31\nif not \"%~3\"==\"-f\" exit /b 32\n\
         if not \"%~5\"==\"-oj\" exit /b 33\nif not \"%~6\"==\"-of\" exit /b 34\n\
         if not \"%~8\"==\"-l\" exit /b 35\nif not \"%~9\"==\"auto\" exit /b 36\n\
         set \"IN=%~4\"\nset \"OUT=%~7\"\nshift\nif not \"%~9\"==\"-t\" exit /b 37\n\
         shift\nif not \"%~9\"==\"{threads}\" exit /b 38\nshift\nif not \"%~9\"==\"\" exit /b 39\n\
         copy /Y \"%IN%\" \"@DIR@\\received.wav\" >nul\n> \"@DIR@\\input-path.txt\" echo %IN%\n\
         copy /Y \"{fx_win}\" \"%OUT%.json\" >nul\nexit /b 0"
    );
    let unix = format!(
        "[ \"$#\" = 11 ] && [ \"$1\" = -m ] && [ \"$3\" = -f ] && [ \"$5\" = -oj ] && \
         [ \"$6\" = -of ] && [ \"$8\" = -l ] && [ \"$9\" = auto ] && \
         [ \"${{10}}\" = -t ] && [ \"${{11}}\" = {threads} ] || exit 31\n\
         cp \"$4\" \"@DIR@/received.wav\"; printf '%s' \"$4\" > \"@DIR@/input-path.txt\"\n\
         cp \"{fx}\" \"$7.json\""
    );
    let (dir, config, request) = fake_setup(&windows, &unix);

    let mut steps = Vec::new();
    let status = transcribe_with_steps(Some(&config), &request, |step| steps.push(step)).unwrap();
    assert_eq!(
        steps,
        [
            TranscriptionStep::CheckingInstallation,
            TranscriptionStep::NormalizingAudio,
            TranscriptionStep::RunningWhisper,
            TranscriptionStep::ReadingOutput,
        ]
    );
    let mut expected = expected_fixture_transcript(2_500);
    for segment in &mut expected.segments {
        segment.source = AudioSource::Application;
    }
    assert_eq!(status, TranscriptionStatus::Completed(expected));
    let (spec, samples) = read_mono16(&dir.path().join("received.wav"));
    assert_eq!((spec.channels, spec.sample_rate, samples.len()), (1, 16_000, 1_600));
    let temp_input = std::fs::read_to_string(dir.path().join("input-path.txt")).unwrap();
    let temp_input = Path::new(temp_input.trim());
    assert!(!temp_input.exists(), "temporary 16 kHz WAV was left behind");
    assert!(!temp_input.parent().unwrap().exists(), "temporary directory was left behind");
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    for stray in ["received.wav", "input-path.txt"] {
        assert!(!crate_dir.join(stray).exists(), "the fake CLI wrote {stray} outside its temp dir");
    }
}

#[test]
fn non_zero_exit_is_an_error_carrying_stderr() {
    let (_dir, config, request) = fake_setup(
        "echo whisper_init_from_file: failed to load model 1>&2\nexit /b 3",
        "echo 'whisper_init_from_file: failed to load model' >&2\nexit 3",
    );
    match transcribe(Some(&config), &request) {
        Err(TranscribeError::Failed { code, stderr_tail }) => {
            assert_eq!(code, Some(3));
            assert!(stderr_tail.contains("failed to load model"), "stderr: {stderr_tail:?}");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[test]
fn zero_exit_without_output_still_reports_whisper_stderr() {
    let (_dir, config, request) = fake_setup(
        "echo failed to process audio 1>&2\nexit /b 0",
        "echo 'failed to process audio' >&2\nexit 0",
    );
    let error = transcribe(Some(&config), &request).unwrap_err().to_string();
    assert!(error.starts_with("whisper produced no JSON output"));
    assert!(error.ends_with("; stderr: failed to process audio"), "{error}");
}

#[test]
fn incomplete_json_is_not_an_empty_transcript() {
    let bogus = br#"{"result":{"language":"es"}}"#;
    let error = parse_whisper_json(bogus, AudioSource::System, Duration::ZERO).unwrap_err();
    assert!(error.to_string().contains("missing field `transcription`"), "{error}");
}

#[test]
fn hung_process_is_killed_after_timeout() {
    let (_dir, mut config, request) = fake_setup(
        "echo loading model 1>&2\n:spin\ngoto spin",
        "echo 'loading model' >&2\nwhile :; do :; done",
    );
    config.timeout = Duration::from_millis(500);
    match transcribe(Some(&config), &request) {
        Err(TranscribeError::TimedOut { after, stderr_tail }) => {
            assert_eq!(after, Duration::from_millis(500));
            assert!(stderr_tail.contains("loading model"), "stderr: {stderr_tail:?}");
        }
        other => panic!("expected TimedOut, got {other:?}"),
    }
}

/// Runs the real whisper.cpp installation named by the environment variables.
#[test]
#[ignore = "needs CONTEXTCLIP_WHISPER_CLI and CONTEXTCLIP_WHISPER_MODEL"]
fn real_whisper_cli_transcribes_a_tone() {
    let config = match WhisperConfig::from_env() {
        Ok(config) => config,
        Err(reason) => {
            eprintln!("skipping: whisper unavailable ({reason:?})");
            return;
        }
    };
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("tone.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 44_100,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    write_wav(&wav, spec, 44_100 * 2, |i, _| 0.1 * (2.0 * PI * 440.0 * i as f32 / 44_100.0).sin());
    let request = TranscriptionRequest {
        wav,
        source: AudioSource::Microphone,
        media_origin: Duration::from_secs(1),
    };
    match transcribe(Some(&config), &request).unwrap() {
        TranscriptionStatus::Completed(transcript) => {
            assert!(transcript.segments.iter().all(|s| s.start_ms >= 1_000 && !s.text.is_empty()));
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

/// Final (post-Stop) path on real speech; prints the wall time and text.
#[test]
#[ignore = "needs a real Whisper CLI, model, and CONTEXTCLIP_TEST_SPEECH_WAV"]
fn real_whisper_cli_transcribes_speech() {
    let (Ok(config), Some(wav)) = (WhisperConfig::from_env(), std::env::var_os("CONTEXTCLIP_TEST_SPEECH_WAV")) else {
        eprintln!("skipping: whisper or CONTEXTCLIP_TEST_SPEECH_WAV unavailable");
        return;
    };
    let request = TranscriptionRequest { wav: wav.into(), source: AudioSource::Microphone, media_origin: Duration::ZERO };
    let started = std::time::Instant::now();
    match transcribe(Some(&config), &request).unwrap() {
        TranscriptionStatus::Completed(transcript) => {
            assert!(!transcript.segments.is_empty(), "no speech recognized");
            assert!(transcript.segments.iter().all(|s| !s.text.is_empty()));
            let text: Vec<_> = transcript.segments.iter().map(|s| s.text.as_str()).collect();
            eprintln!("final transcription in {:?}: {}", started.elapsed(), text.join(" "));
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

/// Post-stop share of normalization: run with `--release -- --ignored --nocapture`.
#[test]
#[ignore = "timing measurement; run in release with --nocapture"]
fn times_normalizing_ten_minutes_of_48k_stereo() {
    let dir = tempfile::tempdir().unwrap();
    let frames = 48_000 * 600;
    let sample = |i: usize, ch: u16| 0.25 * ((i as f32 + f32::from(ch)) / 37.0).sin();
    let pcm: Vec<f32> = (0..frames).flat_map(|i| [sample(i, 0), sample(i, 1)]).collect();
    let started = std::time::Instant::now();
    let resampled = downmix_resample(&pcm, 2, 48_000);
    let resampling = started.elapsed();
    assert_eq!(resampled.len(), 16_000 * 600);
    // The recorder writes 16-bit WAVs; float WAVs are also accepted.
    for (bits, format) in [(16, hound::SampleFormat::Int), (32, hound::SampleFormat::Float)] {
        let (input, output) = (dir.path().join(format!("long{bits}.wav")), dir.path().join("out.wav"));
        let spec = hound::WavSpec { channels: 2, sample_rate: 48_000, bits_per_sample: bits, sample_format: format };
        write_wav(&input, spec, frames, sample);
        let started = std::time::Instant::now();
        normalize_wav(&input, &output).unwrap();
        let elapsed = started.elapsed();
        let (out_spec, samples) = read_mono16(&output);
        assert_eq!((out_spec.channels, out_spec.sample_rate, samples.len()), (1, 16_000, 16_000 * 600));
        eprintln!(
            "normalize_wav: 10 min 48 kHz stereo {format:?}{bits} -> 16 kHz mono in {elapsed:?} \
             (in-memory downmix+resample alone: {resampling:?})"
        );
    }
}

#[test]
fn detects_whisper_from_the_native_install_layout() {
    use recorder_transcribe::{CLI_ENV, MODEL_ENV, VAD_MODEL_ENV, Unavailable};
    use std::{env, fs, process::Command};

    const EXPECTED_DIR: &str = "CONTEXTCLIP_TEST_EXPECTED_WHISPER_DIR";
    const TURBO: &str = "ggml-large-v3-turbo-q5_0.bin";
    const TINY: &str = "ggml-tiny-q5_1.bin";
    const APP: &str = if cfg!(windows) { "contextclip.exe" } else { "contextclip" };
    const CLI: &str = if cfg!(windows) { "whisper-cli.exe" } else { "whisper-cli" };
    const SERVER: &str = if cfg!(windows) { "whisper-server.exe" } else { "whisper-server" };
    const MISSING_CLI: &str = "missing-whisper-cli";
    const VAD: &str = "ggml-silero-v6.2.0.bin";
    if let Some(dir) = env::var_os(EXPECTED_DIR).map(PathBuf::from) {
        let cli = env::var_os(CLI_ENV).filter(|path| !path.is_empty())
            .map_or_else(|| dir.join(CLI), PathBuf::from);
        let model = if env::var_os(MODEL_ENV).is_some() {
            dir.join(TINY)
        } else {
            dir.join(TURBO)
        };
        let actual = WhisperConfig::from_env();
        if cli.ends_with(MISSING_CLI) {
            assert_eq!(actual, Err(Unavailable::CliNotFound(cli)));
            return;
        }
        let mut expected = WhisperConfig::from_parts(Some(cli.clone()), Some(model)).unwrap();
        let vad = dir.join(if env::var_os(VAD_MODEL_ENV).is_some() { "override-vad.bin" } else { VAD });
        expected.vad_model = Some(vad.clone());
        let actual = actual.unwrap();
        assert_eq!(actual.vad_model_file(), Some(vad.as_path()));
        assert_eq!(actual.server_path(), cli.with_file_name(SERVER));
        assert_eq!(actual, expected);
        return;
    }

    // Run from the packaged executable location and isolate env overrides per child.
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("custom install");
    let data_root = scratch.path().join("user-data");
    let default = data_root.join("contextclip").join("whisper");
    let custom = root.join("whisper");
    let exe = root.join("bin").join(APP);
    let test_exe = env::current_exe().unwrap();
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    fs::copy(&test_exe, &exe).unwrap();
    let populate = |dir: &Path| {
        fs::create_dir_all(dir).unwrap();
        for name in [CLI, TURBO, VAD, SERVER] {
            fs::write(dir.join(name), b"fixture").unwrap();
        }
    };
    #[cfg(not(windows))]
    let home = scratch.path().join("home");
    #[cfg(not(windows))]
    let config_root = scratch.path().join("user-config");
    let child = |executable: &Path, expected: &Path| {
        let mut command = Command::new(executable);
        command.args(["--exact", "detects_whisper_from_the_native_install_layout"])
            .current_dir(scratch.path())
            .env(EXPECTED_DIR, expected)
            .env_remove(CLI_ENV).env_remove(MODEL_ENV).env_remove(VAD_MODEL_ENV);
        #[cfg(windows)]
        command.env("LOCALAPPDATA", &data_root);
        #[cfg(not(windows))]
        command.env_remove("LOCALAPPDATA")
            .env("HOME", &home)
            .env("XDG_DATA_HOME", &data_root)
            .env("XDG_CONFIG_HOME", &config_root);
        command
    };
    let check = |command: &mut Command| {
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", String::from_utf8_lossy(&output.stdout));
        assert!(output.stdout.windows(b"1 passed".len()).any(|part| part == b"1 passed"));
        assert!(output.stderr.is_empty(), "{}", String::from_utf8_lossy(&output.stderr));
    };

    populate(&custom);
    check(&mut child(&exe, &custom));
    populate(&default);
    check(&mut child(&test_exe, &default));
    check(&mut child(&exe, &custom));

    #[cfg(not(windows))]
    {
        let home_default = home.join(".local/share/contextclip/whisper");
        populate(&home_default);
        populate(&config_root.join("contextclip/whisper"));
        populate(&scratch.path().join("relative-data/contextclip/whisper"));
        check(&mut child(&test_exe, &default));
        check(child(&test_exe, &home_default).env_remove("XDG_DATA_HOME"));
        check(child(&test_exe, &home_default).env("XDG_DATA_HOME", "relative-data"));
    }

    let overrides = scratch.path().join("overrides");
    fs::create_dir(&overrides).unwrap();
    let cli = overrides.join(CLI);
    let model = custom.join(TINY);
    let vad = custom.join("override-vad.bin");
    for path in [&cli, &model, &vad] {
        fs::write(path, b"override").unwrap();
    }
    check(child(&exe, &custom).env(CLI_ENV, "").env(MODEL_ENV, model).env(VAD_MODEL_ENV, vad));
    check(child(&exe, &custom).env(CLI_ENV, cli).env(MODEL_ENV, custom.join(TINY)));
    check(child(&exe, &custom).env(CLI_ENV, overrides.join(MISSING_CLI)));
}

#[test]
fn discovers_whisper_cli_and_ggml_model_inside_a_directory() {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("whisper-cli.exe");
    let other_bin = dir.path().join("other.bin");
    let ggml = dir.path().join("ggml-base.bin");
    std::fs::write(&cli, b"fake").unwrap();
    std::fs::write(&other_bin, b"fake").unwrap();
    std::fs::write(&ggml, b"fake").unwrap();

    let (found_cli, found_model) = WhisperConfig::discover_in(dir.path());
    assert_eq!(found_cli.as_deref(), Some(cli.as_path()));
    assert_eq!(found_model.as_deref(), Some(ggml.as_path()));

    let missing = dir.path().join("does-not-exist");
    assert_eq!(WhisperConfig::discover_in(&missing), (None, None));
}

#[test]
fn discovers_vad_model_separately_from_whisper_model() {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("whisper-cli.exe");
    let vad = dir.path().join("ggml-silero-v6.2.0.bin");
    let whisper = dir.path().join("ggml-tiny-q5_1.bin");
    std::fs::write(&cli, b"fake").unwrap();
    std::fs::write(&vad, b"fake vad").unwrap();
    std::fs::write(&whisper, b"fake model").unwrap();

    let (found_cli, found_model) = WhisperConfig::discover_in(dir.path());
    assert_eq!(found_cli.as_deref(), Some(cli.as_path()));
    assert_eq!(found_model.as_deref(), Some(whisper.as_path()));
    assert_eq!(WhisperConfig::discover_vad_in(dir.path()).as_deref(), Some(vad.as_path()));

    let config = WhisperConfig::from_parts(found_cli, found_model).unwrap();
    assert_eq!(config.vad_model_file(), Some(vad.as_path()));
}

#[test]
fn passes_vad_flags_to_cli_only_when_vad_model_exists() {
    let fx = fixture().display().to_string();
    let fx_win = fx.replace('/', "\\");
    let windows = format!(
        "set \"ARGS=%*\"\n> \"@DIR@\\args.txt\" echo %ARGS%\n\
         set \"OUT=%~7\"\ncopy /Y \"{fx_win}\" \"%OUT%.json\" >nul\nexit /b 0"
    );
    let unix = format!(
        "printf '%s' \"$*\" > \"@DIR@/args.txt\"\ncp \"{fx}\" \"$7.json\""
    );
    let (dir, mut config, request) = fake_setup(&windows, &unix);
    let vad = dir.path().join("ggml-silero-v6.2.0.bin");
    std::fs::write(&vad, b"fake vad").unwrap();
    config.vad_model = Some(vad.clone());

    assert!(matches!(transcribe(Some(&config), &request).unwrap(), TranscriptionStatus::Completed(_)));
    let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
    assert!(args.contains("--vad"), "expected --vad in CLI args: {args:?}");
    assert!(args.contains("-vm"), "expected -vm in CLI args: {args:?}");
    assert!(args.contains("ggml-silero-v6.2.0.bin"), "expected VAD path in CLI args: {args:?}");

    // Non-existent VAD file must be ignored rather than passed to whisper-cli.
    config.vad_model = Some(dir.path().join("ggml-silero-missing.bin"));
    assert!(matches!(transcribe(Some(&config), &request).unwrap(), TranscriptionStatus::Completed(_)));
    let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
    assert!(!args.contains("--vad"), "unexpected --vad for missing file: {args:?}");
    assert!(!args.contains("-vm"), "unexpected -vm for missing file: {args:?}");
}

#[test]
fn parses_server_verbose_json_with_origin_trimming_and_detected_language() {
    let json = br#"{
        "task": "transcribe",
        "language": "auto",
        "detected_language": "spanish",
        "duration": 7.52,
        "text": " Vamos a grabar la pantalla. Ahora pausamos. ",
        "segments": [
            {"id": 0, "start": -0.25, "end": 3.24, "text": " Vamos a grabar la pantalla. "},
            {"id": 1, "start": 3.24, "end": 4.0, "text": "   "},
            {"id": 2, "start": 5.0, "end": 4.5, "text": "Ahora pausamos."}
        ]
    }"#;
    let transcript =
        parse_server_json(json, AudioSource::Microphone, Duration::from_millis(10_000)).unwrap();
    assert_eq!(transcript.language.as_deref(), Some("spanish"));
    assert_eq!(
        transcript.segments,
        [
            TranscriptSegment {
                start_ms: 10_000,
                end_ms: 13_240,
                source: AudioSource::Microphone,
                text: "Vamos a grabar la pantalla.".to_owned(),
            },
            TranscriptSegment {
                start_ms: 15_000,
                end_ms: 15_000,
                source: AudioSource::Microphone,
                text: "Ahora pausamos.".to_owned(),
            },
        ]
    );
}

#[test]
fn parses_server_empty_segments_and_plain_json_shapes() {
    let silent = br#"{"task":"transcribe","language":"es","duration":4.0,"text":"","segments":[]}"#;
    let transcript = parse_server_json(silent, AudioSource::System, Duration::from_secs(2)).unwrap();
    assert_eq!(transcript.language.as_deref(), Some("es"));
    assert!(transcript.segments.is_empty());

    let plain = br#"{"language":"es","duration":2.5,"text":"  Hola mundo.  "}"#;
    let transcript = parse_server_json(plain, AudioSource::Application, Duration::from_secs(1)).unwrap();
    assert_eq!(transcript.language.as_deref(), Some("es"));
    assert_eq!(
        transcript.segments,
        [TranscriptSegment {
            start_ms: 1_000,
            end_ms: 3_500,
            source: AudioSource::Application,
            text: "Hola mundo.".to_owned(),
        }]
    );
}

#[test]
fn rejects_incomplete_or_malformed_server_json() {
    for bogus in [
        br#"{"language":"es"}"#.as_slice(),
        br#"{"error":"failed to read WAV file"}"#.as_slice(),
        br#"{"text":"ok","segments":[{"bad":1}]}"#.as_slice(),
    ] {
        assert!(
            parse_server_json(bogus, AudioSource::Microphone, Duration::ZERO).is_err(),
            "expected error for {}",
            String::from_utf8_lossy(bogus)
        );
    }
}
