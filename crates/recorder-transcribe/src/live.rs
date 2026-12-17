//! Best-effort preview from the recorder's selected, already-captured PCM.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, Thread};
use std::time::Duration;

use crate::audio::normalize_pcm;
use crate::runner::{resolve_config, run_whisper};
use crate::{AudioSource, TranscribeError, Transcript, Unavailable, WhisperConfig};

const WINDOW_SECS: usize = 4;
// One additional quarter-second for an unsplit WASAPI packet (the capture
// crate requests a 200 ms buffer). 384k samples/s covers 48k/8ch or 192k/2ch.
const MAX_SAMPLES_PER_SEC: usize = 384_000;
const MAX_WINDOW_SAMPLES: usize = MAX_SAMPLES_PER_SEC * (WINDOW_SECS * 4 + 1) / 4;
// Allow sub-ms device timestamp jitter, not a missing WASAPI packet.
const TIMESTAMP_TOLERANCE: Duration = Duration::from_millis(1);

/// The latest preview result. A missing installation or an error ends the
/// preview once, without affecting capture or the final archive pass.
#[derive(Debug)]
pub enum LiveUpdate {
    Transcript(Transcript),
    Unavailable(Unavailable),
    Failed(TranscribeError),
}

/// A preview session for a single selected audio source. No device is opened.
/// The final archive transcription is independent of this handle.
///
/// Dropping the handle cancels and waits for the worker, so no `whisper-cli`
/// process or temporary directory outlives it (e.g. when the owner exits).
pub struct LiveWhisper {
    shared: Arc<Shared>,
    worker: Thread,
    join: Option<JoinHandle<()>>,
}

struct Shared {
    pending: Mutex<Window>,
    update: Mutex<Option<LiveUpdate>>,
    discontinuity: AtomicUsize,
    stopped: AtomicBool,
}

struct Window {
    samples: Vec<f32>,
    sample_rate: u32,
    channels: u16,
    origin: Duration,
    next: Duration,
    discontinuity: usize,
}

impl Window {
    fn new() -> Self {
        Self {
            samples: Vec::with_capacity(MAX_WINDOW_SAMPLES),
            sample_rate: 0,
            channels: 0,
            origin: Duration::ZERO,
            next: Duration::ZERO,
            discontinuity: 0,
        }
    }

    fn ready(&self) -> bool {
        !self.samples.is_empty()
            && self.samples.len() >= self.sample_rate as usize * usize::from(self.channels) * WINDOW_SECS
    }
}

impl LiveWhisper {
    /// Starts a worker. `None` uses the same installation discovery as the
    /// archive runner. Installation status is reported asynchronously.
    pub fn start(config: Option<WhisperConfig>, source: AudioSource) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            pending: Mutex::new(Window::new()),
            update: Mutex::new(None),
            discontinuity: AtomicUsize::new(0),
            stopped: AtomicBool::new(false),
        });
        let worker_shared = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("recorder-whisper-preview".to_owned())
            .spawn(move || worker(&worker_shared, source, config.as_ref()))?;
        Ok(Self { shared, worker: join.thread().clone(), join: Some(join) })
    }

    /// Tries to copy one borrowed interleaved PCM packet into a preallocated
    /// window without waiting. Returns false if busy, full, stopped, or if
    /// the format/packet exceeds the preview's bounds. The recorder keeps
    /// every packet independently of this return value.
    pub fn try_push(&self, samples: &[f32], sample_rate: u32, channels: u16, origin: Duration) -> bool {
        if samples.is_empty() || self.shared.stopped.load(Ordering::Acquire) {
            return false;
        }
        let chans = usize::from(channels);
        let Some(samples_per_sec) = (sample_rate as usize).checked_mul(chans) else {
            self.mark_discontinuity();
            return false;
        };
        if samples_per_sec == 0 || samples_per_sec > MAX_SAMPLES_PER_SEC || samples.len() % chans != 0 {
            self.mark_discontinuity();
            return false;
        }
        let max_samples = samples_per_sec * (WINDOW_SECS * 4 + 1) / 4;
        let Ok(mut pending) = self.shared.pending.try_lock() else {
            self.mark_discontinuity();
            return false;
        };
        if pending.ready() || self.shared.stopped.load(Ordering::Acquire) {
            return false;
        }
        let discontinuity = self.shared.discontinuity.load(Ordering::Acquire);
        if pending.sample_rate != sample_rate
            || pending.channels != channels
            || pending.discontinuity != discontinuity
            || pending.next.abs_diff(origin) > TIMESTAMP_TOLERANCE
        {
            pending.samples.clear();
        }
        if samples.len() > max_samples - pending.samples.len() {
            self.mark_discontinuity();
            return false;
        }
        if pending.samples.is_empty() {
            pending.sample_rate = sample_rate;
            pending.channels = channels;
            pending.discontinuity = discontinuity;
            pending.origin = origin;
        }
        pending.samples.extend_from_slice(samples);
        let frames = (samples.len() / chans) as u64;
        let packet_duration = Duration::from_nanos(frames * 1_000_000_000 / u64::from(sample_rate));
        pending.next = origin.saturating_add(packet_duration);
        let ready = pending.ready();
        drop(pending);
        if ready {
            self.worker.unpark();
        }
        true
    }

    /// Breaks any incomplete window before accepting the next packet (e.g.
    /// after pause, when the media clock has no gap). A complete window can
    /// still be decoded. Never waits for the worker.
    pub fn mark_discontinuity(&self) {
        self.shared.discontinuity.fetch_add(1, Ordering::Release);
    }

    /// Takes the latest pending result without waiting. Multiple successful
    /// windows may coalesce if the UI does not poll; terminal status wins.
    pub fn try_update(&self) -> Option<LiveUpdate> {
        self.shared.update.try_lock().ok()?.take()
    }

    /// Cancels without processing queued PCM. The worker kills and reaps
    /// an active CLI asynchronously; the caller need not hold capture open.
    pub fn cancel(&self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.worker.unpark();
    }
}

impl Drop for LiveWhisper {
    /// Cancels, then joins the worker. The wait is short: the worker checks
    /// cancellation every 20 ms while the CLI runs, then kills and reaps it
    /// and removes its scratch directory; normalizing one window is bounded.
    fn drop(&mut self) {
        self.cancel();
        if let Some(join) = self.join.take() {
            // A panicked worker has nothing left to reap.
            let _ = join.join();
        }
    }
}

fn worker(shared: &Shared, source: AudioSource, config: Option<&WhisperConfig>) {
    let config = match resolve_config(config) {
        Ok(config) => config,
        Err(reason) => {
            finish(shared, LiveUpdate::Unavailable(reason));
            return;
        }
    };
    let mut window = Window::new();
    while !shared.stopped.load(Ordering::Acquire) {
        {
            let mut pending = shared.pending.lock().expect("preview PCM lock poisoned");
            if pending.ready() {
                std::mem::swap(&mut window, &mut *pending);
            }
        }
        if window.samples.is_empty() {
            thread::park();
            continue;
        }
        if !window.samples.iter().all(|sample| *sample == 0.0) {
            let transcript = run_whisper(
                &config,
                source,
                window.origin,
                |_| {},
                Some(&shared.stopped),
                |wav| normalize_pcm(&window.samples, window.channels, window.sample_rate, wav),
            );
            match transcript {
                Ok(Some(transcript)) if !transcript.segments.is_empty() => {
                    if !shared.stopped.load(Ordering::Acquire) {
                        *shared.update.lock().expect("preview update lock poisoned") =
                            Some(LiveUpdate::Transcript(transcript));
                    }
                }
                Ok(_) => (),
                Err(error) => {
                    finish(shared, LiveUpdate::Failed(error));
                    return;
                }
            }
        }
        window.samples.clear();
    }
}

fn finish(shared: &Shared, update: LiveUpdate) {
    if !shared.stopped.swap(true, Ordering::AcqRel) {
        *shared.update.lock().expect("preview update lock poisoned") = Some(update);
    }
}
