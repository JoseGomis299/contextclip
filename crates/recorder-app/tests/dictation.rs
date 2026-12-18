use std::io::{BufRead, BufReader, Write, pipe};
#[cfg(windows)]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use recorder_app::dictation::{AudioSink, serve};
use recorder_audio::{AudioChunk, AudioEvent, AudioSource};

const WAIT: Duration = Duration::from_secs(8);
const START: &str = "{\"action\":\"start\"}\n";
const PAUSE: &str = "{\"action\":\"pause\"}\n";
const CLOSE: &str = "{\"action\":\"close\"}\n";

fn lines(reader: impl std::io::Read + Send + 'static) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

fn record(rx: &mpsc::Receiver<String>, expected: &str) {
    assert_eq!(rx.recv_timeout(WAIT).unwrap(), format!("{expected}\n"));
}

#[test]
#[cfg(windows)]
fn gui_child_uses_private_pipes_without_opening_library_or_mic() {
    for explicit_close in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let library = root.path().join("library");
        let mut child = Command::new(env!("CARGO_BIN_EXE_video-prompting"))
            .arg("--narrate-stdio")
            .env("VIDEO_PROMPTING_LIBRARY", &library)
            .env("APPDATA", root.path())
            .env("LOCALAPPDATA", root.path())
            .env("USERPROFILE", root.path())
            .env("VIDEO_PROMPTING_WHISPER_CLI", root.path().join("private-cli.exe"))
            .env("VIDEO_PROMPTING_WHISPER_MODEL", root.path().join("private-model.bin"))
            .env_remove("VIDEO_PROMPTING_WHISPER_VAD_MODEL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = lines(child.stdout.take().unwrap());
        let mut input = child.stdin.take().unwrap();
        record(&output, r#"{"type":"ready"}"#);
        if explicit_close {
            // Neither invalid/oversized input nor idle pause may touch capture.
            input.write_all(&[b'x'; 5000]).unwrap();
            input.write_all(b"\n\xff\n{\"action\":\"other\"}\n").unwrap();
            input.write_all(PAUSE.as_bytes()).unwrap();
            input.write_all(START.as_bytes()).unwrap();
            record(&output, r#"{"type":"error","message":"Local Whisper is unavailable."}"#);
            input.write_all(CLOSE.as_bytes()).unwrap();
        } else {
            drop(input);
        }
        record(&output, r#"{"type":"closed"}"#);
        assert_eq!(output.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Disconnected));
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(output.stderr, b"");
        assert_eq!(root.path().read_dir().unwrap().count(), 0);
    }
}

struct Mic {
    _sink: Arc<AudioSink>,
    stopped: mpsc::Sender<()>,
}

impl Drop for Mic {
    fn drop(&mut self) {
        let _ = self.stopped.send(());
    }
}

struct Session {
    input: std::io::PipeWriter,
    output: mpsc::Receiver<String>,
    prepared: mpsc::Receiver<()>,
    opened: mpsc::Receiver<Arc<AudioSink>>,
    stopped: mpsc::Receiver<()>,
    join: thread::JoinHandle<std::io::Result<()>>,
}

impl Session {
    fn new(decode: impl Fn(&[f32], u32, &AtomicBool) -> Result<String, ()> + Send + Sync + 'static) -> Self {
        let (input, send) = pipe().unwrap();
        let (read, output) = pipe().unwrap();
        let (prepare, prepared) = mpsc::channel();
        let (open, opened) = mpsc::channel();
        let (stop, stopped) = mpsc::channel();
        let join = thread::spawn(move || {
            let mut decode = Some(decode);
            serve(BufReader::new(input), output, move |sink| {
                let sink = Arc::new(sink);
                open.send(sink.clone()).unwrap();
                Ok(Mic { _sink: sink, stopped: stop.clone() })
            }, move || {
                let _ = prepare.send(());
                Ok(decode.take().expect("one decoder per session"))
            })
        });
        let session = Self { input: send, output: lines(read), prepared, opened, stopped, join };
        session.record(r#"{"type":"ready"}"#);
        session
    }

    fn send(&mut self, commands: &str) {
        self.input.write_all(commands.as_bytes()).unwrap();
    }

    fn record(&self, expected: &str) {
        record(&self.output, expected);
    }

    fn start(&mut self) -> Arc<AudioSink> {
        self.send(START);
        self.record(r#"{"type":"listening"}"#);
        self.opened.recv_timeout(WAIT).unwrap()
    }

    fn finish(self, close: bool) {
        let Self { mut input, output, join, .. } = self;
        if close {
            input.write_all(CLOSE.as_bytes()).unwrap();
        } else {
            drop(input);
        }
        record(&output, r#"{"type":"closed"}"#);
        assert_eq!(output.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Disconnected));
        join.join().unwrap().unwrap();
    }
}

fn pcm(sink: &AudioSink, samples: Vec<f32>) {
    pcm_at_rate(sink, 1000, samples);
}

fn pcm_at_rate(sink: &AudioSink, sample_rate: u32, samples: Vec<f32>) {
    sink(AudioEvent::Chunk(AudioChunk {
        source: AudioSource::Microphone,
        sample_rate,
        channels: 1,
        samples,
        media_time: Duration::ZERO,
    }));
}

#[test]
fn array_start_does_not_prepare_or_open_the_microphone() {
    let mut session = Session::new(|_, _, _| panic!("unexpected decoding"));
    session.send("[\"start\"]\n");
    session.send(CLOSE);
    session.record(r#"{"type":"closed"}"#);
    assert_eq!(session.output.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Disconnected));
    session.join.join().unwrap().unwrap();
    assert_eq!(session.prepared.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    assert!(matches!(session.opened.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
}

#[test]
fn array_close_does_not_prevent_a_valid_start() {
    let mut session = Session::new(|_, _, _| panic!("unexpected decoding"));
    // Leading JSON whitespace and CRLF remain valid for an object envelope.
    session.send("[\"close\"]\n \t{\"action\":\"start\"}\r\n");
    session.record(r#"{"type":"listening"}"#);
    session.prepared.recv_timeout(WAIT).unwrap();
    let sink = session.opened.recv_timeout(WAIT).unwrap();
    drop(sink);
    session.send(PAUSE);
    session.stopped.recv_timeout(WAIT).unwrap();
    session.record(r#"{"type":"paused"}"#);
    assert_eq!(session.prepared.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert!(matches!(session.opened.try_recv(), Err(mpsc::TryRecvError::Empty)));
    session.finish(true);
}

#[test]
fn pause_releases_mic_before_inference_drains_then_resume_reuses_decoder() {
    let (decoded, decoding) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    let mut session = Session::new(move |samples, rate, _| {
        assert_eq!(rate, 1000);
        decoded.send(samples.iter().filter(|&&s| s != 0.0).count()).unwrap();
        gate.lock().unwrap().recv_timeout(WAIT).unwrap();
        Ok("  café  ".into())
    });
    assert!(session.opened.try_recv().is_err());
    let sink = session.start();
    session.send(START); // An already active start is ignored.
    let mut phrase = vec![0.5; 700];
    phrase.extend([0.0; 400]);
    pcm(&sink, phrase);
    assert_eq!(decoding.recv_timeout(WAIT).unwrap(), 700); // phrase fed before pause or hard cap
    pcm(&sink, vec![0.25; 120]);
    session.send(PAUSE);
    session.stopped.recv_timeout(WAIT).unwrap(); // decoder is still blocked
    assert!(session.opened.try_recv().is_err());
    assert!(session.output.try_recv().is_err());
    drop(sink);
    release.send(()).unwrap();
    session.record(r#"{"type":"text","text":"café"}"#);
    assert_eq!(decoding.recv_timeout(WAIT).unwrap(), 120);
    release.send(()).unwrap();
    session.record(r#"{"type":"text","text":"café"}"#);
    session.record(r#"{"type":"paused"}"#);
    session.send(PAUSE); // Duplicate pause cannot produce another record.
    let sink = session.start();
    pcm_at_rate(&sink, 2000, vec![0.0; 1200]); // a new turn can negotiate a new rate
    drop(sink);
    session.send(PAUSE);
    session.stopped.recv_timeout(WAIT).unwrap();
    session.record(r#"{"type":"paused"}"#);
    assert!(decoding.try_recv().is_err());
    session.finish(true);
}

#[test]
fn monologue_is_partitioned_once_and_whitespace_is_not_emitted() {
    let (decoded, decoding) = mpsc::channel();
    let mut session = Session::new(move |samples, _, _| {
        decoded.send(samples.len()).unwrap();
        Ok(match samples.len() {
            301 => "intro",
            4000 => "sí\nvale",
            _ => " \t ",
        }.into())
    });
    let sink = session.start();
    // Settle an intro to pace arrival, leaving 123 speech frames buffered.
    // Each later 4 s packet must split mid-packet rather than at its edge.
    let mut intro = vec![0.5];
    intro.extend([0.0; 300]);
    intro.extend([0.5; 123]);
    pcm(&sink, intro);
    session.record(r#"{"type":"text","text":"intro"}"#);
    assert_eq!(decoding.recv_timeout(WAIT).unwrap(), 301);
    for _ in 0..2 {
        pcm(&sink, vec![0.5; 4000]);
        session.record(r#"{"type":"text","text":"sí\nvale"}"#);
    }
    drop(sink);
    session.send(PAUSE);
    session.stopped.recv_timeout(WAIT).unwrap();
    session.record(r#"{"type":"paused"}"#);
    for expected in [4000, 4000, 123] {
        assert_eq!(decoding.recv_timeout(WAIT).unwrap(), expected);
    }
    assert!(decoding.try_recv().is_err());
    session.finish(true);
}

fn wait_for_cancellation(cancel: &AtomicBool) -> Result<String, ()> {
    let limit = Instant::now() + WAIT;
    while !cancel.load(Ordering::Acquire) {
        assert!(Instant::now() < limit, "decoder did not receive cancellation");
        thread::sleep(Duration::from_millis(5));
    }
    Ok("must not be emitted".into())
}

#[test]
fn close_and_eof_stop_capture_and_cancel_inference() {
    for close in [true, false] {
        let (entered, decoding) = mpsc::channel();
        let (cancelled, cancellation) = mpsc::channel();
        let mut session = Session::new(move |_, _, cancel| {
            entered.send(()).unwrap();
            let result = wait_for_cancellation(cancel);
            cancelled.send(()).unwrap();
            result
        });
        let sink = session.start();
        pcm(&sink, vec![0.5; 4000]);
        decoding.recv_timeout(WAIT).unwrap();
        let stopped = std::mem::replace(&mut session.stopped, mpsc::channel().1);
        session.finish(close);
        drop(sink); // Even a lingering callback cannot hold inference open on close.
        stopped.recv_timeout(WAIT).unwrap();
        cancellation.recv_timeout(WAIT).unwrap();
    }
}

#[test]
fn one_window_of_short_packets_drains_in_order_after_busy_decoder() {
    let (decoded, decoding) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    let mut session = Session::new(move |samples, rate, _| {
        assert_eq!(rate, 1000);
        decoded.send(samples.to_vec()).unwrap();
        gate.lock().unwrap().recv_timeout(WAIT).unwrap();
        Ok(if samples[0] == 0.5 { "first" } else { "second" }.into())
    });
    let sink = session.start();
    let first = vec![0.5; 4000];
    pcm(&sink, first.clone());
    assert_eq!(decoding.recv_timeout(WAIT).unwrap(), first);

    let mut pending = Vec::new();
    for i in 0..400 {
        let packet = vec![0.125 + i as f32 / 1000.0; 10]; // 10 ms each
        pending.extend_from_slice(&packet);
        pcm(&sink, packet);
    }
    for _ in 0..4097 {
        pcm(&sink, Vec::new());
    }
    assert_eq!(session.stopped.try_recv(), Err(mpsc::TryRecvError::Empty));
    session.send(PAUSE);
    session.stopped.recv_timeout(WAIT).unwrap();
    assert_eq!(session.output.try_recv(), Err(mpsc::TryRecvError::Empty));
    drop(sink);
    release.send(()).unwrap();
    session.record(r#"{"type":"text","text":"first"}"#);
    assert_eq!(decoding.recv_timeout(WAIT).unwrap(), pending);
    release.send(()).unwrap();
    session.record(r#"{"type":"text","text":"second"}"#);
    session.record(r#"{"type":"paused"}"#);
    assert_eq!(decoding.try_recv(), Err(mpsc::TryRecvError::Empty));
    session.finish(true);
}

fn assert_window_boundary(rate: u32, packets: impl IntoIterator<Item = usize>, over: bool) {
    let (decoded, decoding) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    let mut session = Session::new(move |samples, sample_rate, _| {
        assert_eq!(sample_rate, rate);
        decoded.send(samples.len()).unwrap();
        if samples[0] == 0.5 {
            gate.lock().unwrap().recv_timeout(WAIT).unwrap();
            Ok("first".into())
        } else {
            Ok("queued".into())
        }
    });
    let sink = session.start();
    let mut phrase = vec![0.5; 10];
    phrase.resize(10 + rate as usize * 300 / 1000, 0.0);
    for packet in phrase.chunks(16_000) {
        pcm_at_rate(&sink, rate, packet.to_vec());
    }
    assert_eq!(decoding.recv_timeout(WAIT).unwrap(), phrase.len());

    for frames in packets {
        pcm_at_rate(&sink, rate, vec![0.25; frames]);
    }
    // In the acceptance case pause stops the mic, but the backlog cannot be
    // drained until the first decode is released. An overflow instead cancels it.
    session.send(PAUSE);
    session.stopped.recv_timeout(WAIT).unwrap();
    drop(sink);
    release.send(()).unwrap();
    if over {
        session.record(r#"{"type":"error","message":"Dictation audio could not keep up."}"#);
        session.record(r#"{"type":"closed"}"#);
        assert_eq!(session.output.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Disconnected));
        session.join.join().unwrap().unwrap();
    } else {
        session.record(r#"{"type":"text","text":"first"}"#);
        assert_eq!(decoding.recv_timeout(WAIT).unwrap(), rate as usize * 4);
        session.record(r#"{"type":"text","text":"queued"}"#);
        session.record(r#"{"type":"paused"}"#);
        session.finish(true);
    }
    assert_eq!(decoding.try_recv(), Err(mpsc::TryRecvError::Disconnected));
}

#[test]
fn single_pending_packet_is_limited_to_exactly_four_seconds() {
    for extra in [0, 1] {
        assert_window_boundary(8_000, [32_000 + extra], extra != 0);
    }
}

#[test]
fn fragmented_pending_audio_is_limited_to_exactly_four_seconds() {
    for extra in [0, 1] {
        // 3,940 packets. Rounding each 389-frame packet down to nanoseconds
        // hides more than one 384 kHz frame across the entire backlog.
        let packets = std::iter::repeat_n(389, 3939).chain([3729 + extra]);
        assert_window_boundary(384_000, packets, extra != 0);
    }
}

#[test]
fn changing_the_sample_rate_during_capture_reports_a_mic_error() {
    let mut session = Session::new(|_, rate, _| {
        assert_eq!(rate, 1000);
        Ok("first".into())
    });
    let sink = session.start();
    pcm(&sink, vec![0.5; 4000]);
    session.record(r#"{"type":"text","text":"first"}"#);
    pcm_at_rate(&sink, 2000, vec![0.25; 20]);
    session.stopped.recv_timeout(WAIT).unwrap();
    session.record(r#"{"type":"error","message":"Microphone capture failed."}"#);
    session.record(r#"{"type":"closed"}"#);
    assert_eq!(session.output.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Disconnected));
    session.join.join().unwrap().unwrap();
}

fn assert_capture_overflow(rate: u32, fill: impl FnOnce(&AudioSink)) {
    let (entered, decoding) = mpsc::channel();
    let mut session = Session::new(move |_, _, cancel| {
        entered.send(()).unwrap();
        wait_for_cancellation(cancel)
    });
    let sink = session.start();
    let mut phrase = vec![0.5; 10];
    phrase.resize(10 + (rate as usize * 300).div_ceil(1000), 0.0);
    pcm_at_rate(&sink, rate, phrase);
    decoding.recv_timeout(WAIT).unwrap();
    fill(&sink);
    // Keep the callback and stdin alive: a fault must stop the session itself.
    session.stopped.recv_timeout(WAIT).unwrap();
    session.record(r#"{"type":"error","message":"Dictation audio could not keep up."}"#);
    let Session { output, join, .. } = session;
    record(&output, r#"{"type":"closed"}"#);
    assert_eq!(output.recv_timeout(WAIT), Err(mpsc::RecvTimeoutError::Disconnected));
    join.join().unwrap().unwrap();
    drop(sink);
}

#[test]
fn capture_overflow_ends_session_with_an_error_instead_of_silent_loss() {
    assert_capture_overflow(1000, |sink| {
        for _ in 0..80 {
            pcm(sink, vec![0.5; 50]);
        }
        pcm(sink, vec![0.5]); // one frame over a full window, below the other limits
    });
}

#[test]
fn capture_overflow_counts_allocated_pcm_bytes() {
    assert_capture_overflow(1000, |sink| {
        for _ in 0..128 {
            let mut samples = Vec::with_capacity(32_768);
            samples.push(0.5);
            pcm(sink, samples);
        }
        pcm(sink, vec![0.5]); // under a second of audio, but past 16 MiB
    });
}

#[test]
fn capture_overflow_bounds_tiny_packet_metadata() {
    assert_capture_overflow(48_000, |sink| {
        for _ in 0..4097 {
            pcm_at_rate(sink, 48_000, vec![0.5]); // < 100 ms and < 17 KiB of samples total
        }
    });
}
