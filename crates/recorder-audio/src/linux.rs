//! Linux audio capture through FFmpeg's PulseAudio input (PipeWire's Pulse
//! compatibility server works too). Each source owns one bounded subprocess
//! and delivers 20 ms PCM chunks on the shared recording timeline.

use std::{
    io::Read,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use crate::{
    AudioChunk, AudioError, AudioEvent, AudioSource, CaptureSource, SampleFormat,
    samples_to_f32, validate_sources,
};
use crate::timeline::{SharedClock, Timeline};

type Callback = dyn Fn(AudioEvent) + Send + Sync;

const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
const FRAMES: usize = 960; // 20 ms
const CHUNK_BYTES: usize = FRAMES * 2 * 2;
const STDERR_LIMIT: usize = 4096;

/// Running Linux capture of all requested sources.
pub struct AudioCapture {
    timeline: Arc<Timeline>,
    stop: Arc<AtomicBool>,
    workers: Vec<Worker>,
}

struct Worker {
    handle: JoinHandle<()>,
    child: Arc<Mutex<Child>>,
}

impl AudioCapture {
    pub fn start<F>(sources: &[CaptureSource], clock: SharedClock, callback: F) -> Result<Self, AudioError>
    where
        F: Fn(AudioEvent) + Send + Sync + 'static,
    {
        start_with(sources, clock, callback, "ffmpeg")
    }

    pub fn pause(&self) {
        self.timeline.pause_now();
    }

    pub fn resume(&self) {
        self.timeline.resume(Instant::now());
    }

    pub fn set_muted(&self, source: AudioSource, muted: bool) {
        self.timeline.set_muted(source, muted);
    }

    pub fn stop(self) {}
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.timeline.close();
        for worker in &self.workers {
            if let Ok(mut child) = worker.child.lock() {
                let _ = child.kill();
            }
        }
        for worker in self.workers.drain(..) {
            if worker.handle.thread().id() != thread::current().id() {
                let _ = worker.handle.join();
            }
            if let Ok(mut child) = worker.child.lock() {
                let _ = child.wait();
            }
        }
    }
}

fn start_with<F>(
    sources: &[CaptureSource],
    clock: SharedClock,
    callback: F,
    program: &str,
) -> Result<AudioCapture, AudioError>
where
    F: Fn(AudioEvent) + Send + Sync + 'static,
{
    validate_sources(sources)?;
    for &source in sources {
        if matches!(source, CaptureSource::Application { .. }) {
            return Err(AudioError::NoDevice(AudioSource::Application));
        }
    }
    let callback: Arc<Callback> = Arc::new(callback);
    let mut capture = AudioCapture {
        timeline: Arc::new(Timeline::new(clock)),
        stop: Arc::new(AtomicBool::new(false)),
        workers: Vec::new(),
    };
    for &source in sources {
        let child = spawn(program, source)?;
        let child = Arc::new(Mutex::new(child));
        let (ready_tx, ready_rx) = mpsc::channel();
        let (timeline, callback, stop) =
            (capture.timeline.clone(), callback.clone(), capture.stop.clone());
        let process = Arc::clone(&child);
        let name = format!("audio-linux-{:?}", source.audio_source());
        let handle = thread::Builder::new()
            .name(name)
            .spawn(move || run_stream(process, source.audio_source(), &timeline, &*callback, &stop, ready_tx))
            .map_err(|error| AudioError::Io(error.to_string()))?;
        capture.workers.push(Worker { handle, child });
        ready_rx.recv().unwrap_or_else(|_| Err(AudioError::Io("audio capture thread exited early".into())))?;
    }
    Ok(capture)
}

fn command(program: &str, source: CaptureSource) -> Command {
    let name = match source {
        CaptureSource::Microphone => "@DEFAULT_SOURCE@",
        CaptureSource::SystemMix => "@DEFAULT_MONITOR@",
        CaptureSource::Application { .. } => unreachable!("rejected before spawning"),
    };
    let mut command = Command::new(program);
    command
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "pulse"])
        .args(["-sample_rate", "48000", "-channels", "2", "-i", name])
        .args(["-f", "s16le", "-acodec", "pcm_s16le", "-ar", "48000", "-ac", "2", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn spawn(program: &str, source: CaptureSource) -> Result<Child, AudioError> {
    command(program, source)
        .spawn()
        .map_err(|error| AudioError::Io(format!("cannot start ffmpeg for {source:?}: {error}")))
}

#[allow(clippy::too_many_arguments)]
fn run_stream(
    process: Arc<Mutex<Child>>,
    source: AudioSource,
    timeline: &Timeline,
    callback: &Callback,
    stop: &AtomicBool,
    ready: mpsc::Sender<Result<(), AudioError>>,
) {
    let Some(mut stdout) = process.lock().ok().and_then(|mut child| child.stdout.take()) else {
        let _ = ready.send(Err(AudioError::Io("missing ffmpeg output pipe".into())));
        return;
    };
    let stderr = process.lock().ok().and_then(|mut child| child.stderr.take());
    let stderr_reader = stderr.map(|pipe| {
        thread::spawn(move || {
            let mut tail = Vec::new();
            let mut buffer = [0u8; 512];
            let mut reader = pipe;
            while let Ok(read) = reader.read(&mut buffer) {
                if read == 0 { break; }
                tail.extend_from_slice(&buffer[..read]);
                if tail.len() > STDERR_LIMIT {
                    let drop = tail.len() - STDERR_LIMIT;
                    tail.drain(..drop);
                }
            }
            String::from_utf8_lossy(&tail).trim().to_owned()
        })
    });
    let mut bytes = [0u8; CHUNK_BYTES];
    let mut ready = Some(ready);
    loop {
        match stdout.read_exact(&mut bytes) {
            Ok(()) => {
                if let Some(sender) = ready.take() {
                    let _ = sender.send(Ok(()));
                }
                let captured_at = Instant::now();
                let samples = samples_to_f32(&bytes, SampleFormat::I16);
                if let Some(chunk) = stamp_chunk(timeline, source, samples, captured_at) {
                    callback(AudioEvent::Chunk(chunk));
                }
            }
            Err(_) => {
                let detail = stderr_reader
                    .map(|handle| handle.join().unwrap_or_default())
                    .filter(|detail| !detail.is_empty());
                let failure = || {
                    if let Some(detail) = detail {
                        AudioError::Io(format!("ffmpeg {:?} capture ended: {detail}", source))
                    } else {
                        AudioError::DeviceLost(source)
                    }
                };
                if let Some(sender) = ready.take() {
                    let _ = sender.send(Err(failure()));
                } else if !stop.load(Ordering::Relaxed) {
                    callback(AudioEvent::Failed { source, error: failure() });
                }
                break;
            }
        }
    }
}

fn stamp_chunk(
    timeline: &Timeline,
    source: AudioSource,
    samples: Vec<f32>,
    captured_at: Instant,
) -> Option<AudioChunk> {
    timeline.stamp(source, RATE, CHANNELS, samples, captured_at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn scratch() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "contextclip-audio-test-{}-{}", std::process::id(), NEXT.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    fn fake_ffmpeg(dir: &std::path::Path, script: &str) -> std::path::PathBuf {
        let path = dir.join("ffmpeg");
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn chunks_are_twenty_millisecond_pcm_on_the_shared_clock() {
        let tmp = scratch();
        let program = fake_ffmpeg(&tmp, "#!/bin/sh\nhead -c 7680 /dev/zero\n");
        let chunks = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&chunks);
        let capture = start_with(
            &[CaptureSource::Microphone],
            crate::shared_clock(Instant::now()),
            move |event| match event {
                AudioEvent::Chunk(chunk) => sink.lock().unwrap().push(chunk),
                AudioEvent::Failed { .. } => {}
            },
            program.to_str().unwrap(),
        )
        .unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while chunks.lock().unwrap().len() < 2 && Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        capture.stop();
        let chunks = chunks.lock().unwrap();
        assert_eq!(chunks.len(), 2);
        assert_eq!((chunks[0].sample_rate, chunks[0].channels), (48_000, 2));
        assert_eq!(chunks[0].frames(), 960);
        assert!(chunks[0].samples.iter().all(|sample| *sample == 0.0));
        assert!(chunks[0].media_time <= chunks[1].media_time);
        drop(chunks);
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn dropping_capture_reaps_the_ffmpeg_child() {
        let tmp = scratch();
        let pid_file = tmp.join("pid");
        let script = format!(
            "#!/bin/sh\necho $$ > '{}'\nhead -c 3840 /dev/zero\nexec sleep 60\n",
            pid_file.display()
        );
        let program = fake_ffmpeg(&tmp, &script);
        let capture = start_with(
            &[CaptureSource::Microphone],
            crate::shared_clock(Instant::now()),
            |_| {},
            program.to_str().unwrap(),
        )
        .unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while !pid_file.exists() && Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let pid: u32 = fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        capture.stop();
        let proc_path = std::path::PathBuf::from(format!("/proc/{pid}"));
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while proc_path.exists() && Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!proc_path.exists(), "ffmpeg pid {pid} was left alive or as a zombie");
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn application_capture_is_rejected_without_starting_ffmpeg_and_bad_input_is_an_error() {
        let tmp = scratch();
        let missing = tmp.join("missing");
        let result = start_with(
            &[CaptureSource::Application { process_id: 7 }],
            crate::shared_clock(Instant::now()),
            |_| {},
            missing.to_str().unwrap(),
        );
        assert!(matches!(result, Err(AudioError::NoDevice(AudioSource::Application))));

        let program = fake_ffmpeg(&tmp, "#!/bin/sh\nprintf 'no pulse server\\n' >&2\nexit 1\n");
        let result = start_with(
            &[CaptureSource::Microphone],
            crate::shared_clock(Instant::now()),
            |_| {},
            program.to_str().unwrap(),
        );
        assert!(matches!(result, Err(AudioError::Io(ref message)) if message.contains("no pulse server")));
        fs::remove_dir_all(tmp).unwrap();
    }
}
