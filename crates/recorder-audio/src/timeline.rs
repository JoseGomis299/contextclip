//! Places captured packets on the shared recording clock and applies
//! pause and mute. Platform-free so it can be tested without devices.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use recorder_session::{RecordingClock, RecordingState};

use crate::{AudioChunk, AudioSource};

/// One clock shared by every audio source (and, at integration, the video).
pub type SharedClock = Arc<Mutex<RecordingClock>>;

/// Starts a new shared clock at `start`.
pub fn shared_clock(start: Instant) -> SharedClock {
    Arc::new(Mutex::new(RecordingClock::start(start)))
}

thread_local! {
    /// Set while this thread runs a `deliver` sink (i.e. inside a capture callback).
    static DELIVERING: Cell<bool> = const { Cell::new(false) };
}

/// The clock is the single source of truth for "paused": audio is dropped
/// whenever the shared clock is not recording, whoever paused it.
pub struct Timeline {
    clock: SharedClock,
    muted: [AtomicBool; 3],
    /// End of the last chunk stamped per source; the next one never starts earlier.
    ends: Mutex<[Option<Duration>; 3]>,
    /// Held per source from stamping until the sink returns.
    delivery: [Mutex<()>; 3],
    closed: AtomicBool,
}

impl Timeline {
    pub fn new(clock: SharedClock) -> Self {
        Self {
            clock,
            muted: Default::default(),
            ends: Mutex::new([None; 3]),
            delivery: Default::default(),
            closed: AtomicBool::new(false),
        }
    }

    /// Pauses the shared clock at `at` (unless already paused or stopped) and
    /// waits for chunks already being delivered, so none is delivered after
    /// this returns. Called from inside a delivery it does not wait for other
    /// sources (that could deadlock); the clock is still paused.
    pub fn pause(&self, at: Instant) {
        self.pause_with(|| at);
    }

    /// Like `pause`, reading the instant while holding the clock lock, so no
    /// chunk stamped before the pause can have been captured after it.
    pub(crate) fn pause_now(&self) {
        self.pause_with(Instant::now);
    }

    fn pause_with(&self, at: impl FnOnce() -> Instant) {
        {
            let mut clock = self.lock();
            if clock.state() == RecordingState::Recording {
                let _ = clock.pause(at());
            }
        }
        if !DELIVERING.get() {
            for lock in &self.delivery {
                drop(lock.lock().unwrap_or_else(|p| p.into_inner()));
            }
        }
    }

    /// Resumes the shared clock if it is paused.
    pub fn resume(&self, at: Instant) {
        let mut clock = self.lock();
        if clock.state() == RecordingState::Paused {
            let _ = clock.resume(at);
        }
    }

    /// Silences application or system audio (e.g. while the canvas is frozen):
    /// a muted source keeps producing chunks of the same length, filled with
    /// silence, so the audio track stays aligned with the video. Narration is
    /// never muted: `AudioSource::Microphone` is ignored.
    pub fn set_muted(&self, source: AudioSource, muted: bool) {
        if source != AudioSource::Microphone {
            self.muted[source as usize].store(muted, Ordering::Relaxed);
        }
    }

    /// Turns a packet whose first frame was captured at `captured_at` into a
    /// chunk, or `None` if it falls outside the active recording timeline.
    /// A packet overlapping the previous chunk of its source starts where
    /// that chunk ended.
    pub fn stamp(
        &self,
        source: AudioSource,
        sample_rate: u32,
        channels: u16,
        mut samples: Vec<f32>,
        captured_at: Instant,
    ) -> Option<AudioChunk> {
        if self.closed.load(Ordering::Relaxed) {
            return None;
        }
        let media_time = {
            let clock = self.lock();
            if clock.state() != RecordingState::Recording {
                return None;
            }
            // Fails for packets captured before the latest resume.
            clock.position(captured_at).ok()?
        };
        let frames = samples.len() / usize::from(channels.max(1));
        let span = Duration::from_secs_f64(frames as f64 / f64::from(sample_rate.max(1)));
        let media_time = {
            let mut ends = self.ends.lock().unwrap_or_else(|p| p.into_inner());
            let end = &mut ends[source as usize];
            let start = end.map_or(media_time, |end| media_time.max(end));
            *end = Some(start + span);
            start
        };
        if self.muted[source as usize].load(Ordering::Relaxed) {
            samples.fill(0.0);
        }
        Some(AudioChunk { source, sample_rate, channels, samples, media_time })
    }

    /// Stamps a packet and hands the chunk to `sink` while holding the
    /// source's delivery lock, which `pause` waits on. Returns whether a chunk
    /// was delivered.
    pub fn deliver(
        &self,
        source: AudioSource,
        sample_rate: u32,
        channels: u16,
        samples: Vec<f32>,
        captured_at: Instant,
        sink: impl FnOnce(AudioChunk),
    ) -> bool {
        let _delivering = self.delivery[source as usize].lock().unwrap_or_else(|p| p.into_inner());
        let Some(chunk) = self.stamp(source, sample_rate, channels, samples, captured_at) else {
            return false;
        };
        let outer = DELIVERING.replace(true);
        sink(chunk);
        DELIVERING.set(outer);
        true
    }

    /// No chunk is stamped or delivered after this.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }

    fn lock(&self) -> MutexGuard<'_, RecordingClock> {
        // The clock holds plain data; a panic elsewhere cannot corrupt it.
        self.clock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
