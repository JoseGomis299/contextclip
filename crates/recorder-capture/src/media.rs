//! Platform-free media timing and PCM helpers for the encoder thread.

use recorder_session::{ClockError, RecordingClock, RecordingState};
use std::{
    fmt,
    sync::Mutex,
    time::{Duration, Instant},
};

const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// The pause-free recording clock plus every media position where recording
/// stopped advancing (each pause and the stop). Audio admission and these
/// transitions are serialized by the one lock that owns a `Timeline`.
#[derive(Debug)]
pub(crate) struct Timeline {
    clock: RecordingClock,
    boundaries: Vec<Duration>,
}

/// Proof that a chunk was admitted while recording, after `epoch` boundaries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Admission {
    epoch: usize,
}

impl Timeline {
    pub fn start(at: Instant) -> Self {
        Self { clock: RecordingClock::start(at), boundaries: Vec::new() }
    }

    pub fn state(&self) -> RecordingState {
        self.clock.state()
    }

    pub fn position(&self, at: Instant) -> Result<Duration, ClockError> {
        self.clock.position(at)
    }

    pub fn pause(&mut self, at: Instant) -> Result<Duration, ClockError> {
        let position = self.clock.pause(at)?;
        self.boundaries.push(position);
        Ok(position)
    }

    pub fn resume(&mut self, at: Instant) -> Result<Duration, ClockError> {
        self.clock.resume(at)
    }

    pub fn stop(&mut self, at: Instant) -> Result<Duration, ClockError> {
        let position = self.clock.stop(at)?;
        self.boundaries.push(position);
        Ok(position)
    }

    /// Admits a chunk only while recording.
    pub fn admit(&self) -> Option<Admission> {
        (self.state() == RecordingState::Recording).then_some(Admission { epoch: self.boundaries.len() })
    }

    /// Admits under `timeline`'s lock and runs `enqueue` before releasing it,
    /// so no pause or stop can fall between the state check and the enqueue.
    pub fn submit<T>(timeline: &Mutex<Self>, enqueue: impl FnOnce(Admission) -> T) -> Option<T> {
        let timeline = timeline.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let admitted = timeline.admit()?;
        Some(enqueue(admitted))
    }

    /// How much of `[pts, pts + duration)` may be written, from its start.
    ///
    /// The chunk ends at the first boundary that either came after its
    /// admission (audio past a later pause/stop was captured while not
    /// recording) or falls inside it (late audio must not run past a pause
    /// point into media time that resumed recording reuses).
    pub fn audible(&self, admitted: Admission, pts: Duration, duration: Duration) -> Duration {
        let cut = self
            .boundaries
            .iter()
            .enumerate()
            .find(|&(index, &boundary)| index >= admitted.epoch || boundary > pts)
            .map(|(_, &boundary)| boundary);
        match cut {
            Some(cut) => cut.saturating_sub(pts).min(duration),
            None => duration,
        }
    }
}

/// Media Foundation time unit: 100 ns ticks.
pub(crate) fn to_hns(time: Duration) -> i64 {
    (time.as_nanos() / 100) as i64
}

/// Constant-frame-rate slots on the pause-free media timeline.
#[derive(Debug)]
pub(crate) struct FramePacer {
    fps: u32,
    next_slot: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct DueFrame {
    pub pts: Duration,
    /// Slots that passed without a frame because the writer was late.
    pub skipped: u64,
}

impl FramePacer {
    pub fn new(fps: u32) -> Self {
        assert!(fps > 0, "frame rate must be positive");
        Self { fps, next_slot: 0 }
    }

    pub fn frame_duration(&self) -> Duration {
        Duration::from_nanos((NANOS_PER_SECOND / u128::from(self.fps)) as u64)
    }

    /// The frame to write at media `position`, if a new slot has begun.
    pub fn poll(&mut self, position: Duration) -> Option<DueFrame> {
        let slot = (position.as_nanos() * u128::from(self.fps) / NANOS_PER_SECOND) as u64;
        if slot < self.next_slot {
            return None;
        }
        let skipped = slot - self.next_slot;
        self.next_slot = slot + 1;
        Some(DueFrame { pts: self.slot_start(slot), skipped })
    }

    /// Wall time to wait while recording before the next slot begins.
    pub fn until_next(&self, position: Duration) -> Duration {
        self.slot_start(self.next_slot).saturating_sub(position)
    }

    fn slot_start(&self, slot: u64) -> Duration {
        let nanos = u128::from(slot) * NANOS_PER_SECOND / u128::from(self.fps);
        Duration::from_nanos(nanos as u64)
    }
}

/// Interleaved PCM accepted by `write_audio`, encoded to AAC in the MP4.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioError {
    /// The Media Foundation AAC encoder accepts 44.1/48 kHz, mono or stereo.
    UnsupportedFormat(AudioFormat),
    PartialFrame { samples: usize, channels: u16 },
    UnknownTrack(usize),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFormat(format) => write!(
                f,
                "unsupported AAC input {} Hz x{}; use 44100/48000 Hz, 1-2 channels",
                format.sample_rate, format.channels
            ),
            Self::PartialFrame { samples, channels } => {
                write!(f, "{samples} samples do not divide into {channels} channels")
            }
            Self::UnknownTrack(track) => write!(f, "unknown audio track {track}"),
        }
    }
}

impl std::error::Error for AudioError {}

impl AudioFormat {
    pub fn validate(self) -> Result<Self, AudioError> {
        match (self.sample_rate, self.channels) {
            (44_100 | 48_000, 1 | 2) => Ok(self),
            _ => Err(AudioError::UnsupportedFormat(self)),
        }
    }

    /// Media duration of an interleaved chunk.
    pub(crate) fn chunk_duration(self, samples: &[f32]) -> Result<Duration, AudioError> {
        let channels = usize::from(self.channels.max(1));
        if samples.len() % channels != 0 {
            return Err(AudioError::PartialFrame { samples: samples.len(), channels: self.channels });
        }
        let frames = (samples.len() / channels) as u128;
        Ok(Duration::from_nanos((frames * NANOS_PER_SECOND / u128::from(self.sample_rate)) as u64))
    }

    /// The leading whole PCM16 frames of a chunk lasting `duration` that fit
    /// in `audible`, with their duration. Untrimmed chunks are returned as is.
    pub(crate) fn audible_pcm(self, pcm: &[u8], duration: Duration, audible: Duration) -> (&[u8], Duration) {
        if audible >= duration {
            return (pcm, duration);
        }
        let block = usize::from(self.channels.max(1)) * 2;
        let rate = u128::from(self.sample_rate);
        let frames = ((audible.as_nanos() * rate / NANOS_PER_SECOND) as usize).min(pcm.len() / block);
        let kept = Duration::from_nanos((frames as u128 * NANOS_PER_SECOND / rate) as u64);
        (&pcm[..frames * block], kept)
    }
}

/// Clamped float samples as little-endian signed 16-bit PCM.
pub(crate) fn pcm16(samples: &[f32]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|sample| ((sample.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes())
        .collect()
}

/// Bitrate heuristic for screen content: ~0.1 bit per pixel per frame.
pub(crate) fn default_bitrate(width: u32, height: u32, fps: u32) -> u32 {
    let bits = u64::from(width) * u64::from(height) * u64::from(fps) / 10;
    bits.clamp(1_000_000, 40_000_000) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use recorder_session::RecordingClock;
    use std::{sync::Mutex, thread, time::Instant};

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn converts_media_time_to_100ns_ticks() {
        assert_eq!(to_hns(Duration::from_millis(1500)), 15_000_000);
        assert_eq!(to_hns(Duration::from_nanos(250)), 2);
    }

    #[test]
    fn pacer_emits_each_slot_once_at_its_start_time() {
        let mut pacer = FramePacer::new(10);
        assert_eq!(pacer.poll(Duration::ZERO), Some(DueFrame { pts: Duration::ZERO, skipped: 0 }));
        assert_eq!(pacer.poll(Duration::from_millis(50)), None);
        assert_eq!(
            pacer.poll(Duration::from_millis(130)),
            Some(DueFrame { pts: Duration::from_millis(100), skipped: 0 })
        );
        assert_eq!(pacer.until_next(Duration::from_millis(130)), Duration::from_millis(70));
    }

    #[test]
    fn pacer_counts_slots_missed_by_a_late_writer() {
        let mut pacer = FramePacer::new(10);
        pacer.poll(Duration::ZERO);
        assert_eq!(
            pacer.poll(Duration::from_millis(420)),
            Some(DueFrame { pts: Duration::from_millis(400), skipped: 3 })
        );
    }

    #[test]
    fn paused_interval_writes_no_frames_and_leaves_no_gap() {
        // S6: record 12 s, pause 10 s, resume; 3 s later the media time is 00:15.
        let t0 = Instant::now();
        let mut clock = RecordingClock::start(t0);
        let mut pacer = FramePacer::new(10);
        pacer.poll(clock.position(t0 + S(12)).unwrap());
        clock.pause(t0 + S(12)).unwrap();
        for paused_for in [1, 5, 10] {
            assert_eq!(pacer.poll(clock.position(t0 + S(12 + paused_for)).unwrap()), None);
        }
        clock.resume(t0 + S(22)).unwrap();
        let first = pacer.poll(clock.position(t0 + S(22) + Duration::from_millis(100)).unwrap());
        assert_eq!(first, Some(DueFrame { pts: Duration::from_millis(12_100), skipped: 0 }));
        let later = pacer.poll(clock.position(t0 + S(25)).unwrap()).unwrap();
        assert_eq!(later.pts, S(15));
    }

    #[test]
    fn accepts_only_aac_encoder_input_formats() {
        let ok = |sample_rate, channels| AudioFormat { sample_rate, channels }.validate().is_ok();
        assert!(ok(48_000, 2) && ok(44_100, 1));
        assert_eq!(
            AudioFormat { sample_rate: 22_050, channels: 2 }.validate(),
            Err(AudioError::UnsupportedFormat(AudioFormat { sample_rate: 22_050, channels: 2 }))
        );
        assert!(!ok(48_000, 0) && !ok(48_000, 3));
    }

    #[test]
    fn chunk_duration_counts_interleaved_frames() {
        let stereo = AudioFormat { sample_rate: 48_000, channels: 2 };
        assert_eq!(stereo.chunk_duration(&[0.0; 960]), Ok(Duration::from_millis(10)));
        assert_eq!(
            stereo.chunk_duration(&[0.0; 3]),
            Err(AudioError::PartialFrame { samples: 3, channels: 2 })
        );
    }

    const MS: fn(u64) -> Duration = Duration::from_millis;

    #[test]
    fn audio_admitted_before_a_pause_is_cut_at_the_pause_point() {
        let t0 = Instant::now();
        let mut timeline = Timeline::start(t0);
        let admitted = timeline.admit().expect("recording admits audio");
        assert_eq!(timeline.pause(t0 + MS(1005)), Ok(MS(1005)));
        assert_eq!(timeline.audible(admitted, S(1), MS(20)), MS(5));
    }

    #[test]
    fn audio_offered_while_paused_or_stopped_is_rejected() {
        let t0 = Instant::now();
        let mut timeline = Timeline::start(t0);
        timeline.pause(t0 + S(1)).unwrap();
        assert!(timeline.admit().is_none(), "paused");
        timeline.stop(t0 + S(2)).unwrap();
        assert!(timeline.admit().is_none(), "stopped");
    }

    #[test]
    fn audio_stamped_past_a_later_pause_is_dropped() {
        let t0 = Instant::now();
        let mut timeline = Timeline::start(t0);
        let admitted = timeline.admit().unwrap();
        timeline.pause(t0 + MS(1005)).unwrap();
        assert_eq!(timeline.audible(admitted, MS(1010), MS(20)), Duration::ZERO);
    }

    #[test]
    fn after_resume_new_audio_is_whole_and_late_audio_stops_at_the_pause_point() {
        // S6: record 12 s, pause 10 s, resume: media time continues at 00:12.
        let t0 = Instant::now();
        let mut timeline = Timeline::start(t0);
        timeline.pause(t0 + S(12)).unwrap();
        assert_eq!(timeline.resume(t0 + S(22)), Ok(S(12)));
        let fresh = timeline.admit().unwrap();
        assert_eq!(timeline.audible(fresh, S(12), MS(20)), MS(20));
        let late = timeline.admit().unwrap();
        assert_eq!(timeline.audible(late, MS(11_990), MS(20)), MS(10));
        assert_eq!(timeline.position(t0 + S(25)), Ok(S(15)));
    }

    #[test]
    fn stop_cuts_queued_audio_at_the_final_position() {
        let t0 = Instant::now();
        let mut timeline = Timeline::start(t0);
        let admitted = timeline.admit().unwrap();
        assert_eq!(timeline.stop(t0 + MS(2250)), Ok(MS(2250)));
        assert_eq!(timeline.state(), RecordingState::Stopped);
        assert_eq!(timeline.audible(admitted, S(2), S(1)), MS(250));
    }

    #[test]
    fn pause_cannot_interleave_with_admission() {
        // A pause requested between the state check and the enqueue waits for
        // the enqueue, then cuts the queued chunk at the pause point.
        let timeline = Mutex::new(Timeline::start(Instant::now()));
        let hour = S(3600);
        thread::scope(|scope| {
            let (admitted, pauser) = Timeline::submit(&timeline, |admitted| {
                let pauser = scope.spawn(|| timeline.lock().unwrap().pause(Instant::now()).unwrap());
                assert!(timeline.try_lock().is_err(), "admission holds the timeline until enqueued");
                (admitted, pauser)
            })
            .expect("recording admits audio");
            let paused_at = pauser.join().unwrap();
            let timeline = timeline.lock().unwrap();
            assert_eq!(timeline.state(), RecordingState::Paused);
            assert_eq!(timeline.audible(admitted, Duration::ZERO, hour), paused_at);
            assert!(timeline.admit().is_none(), "nothing is admitted after the pause");
        });
    }

    #[test]
    fn audible_pcm_keeps_whole_frames_of_the_audible_span() {
        let stereo = AudioFormat { sample_rate: 48_000, channels: 2 };
        let pcm: Vec<u8> = (0..3840u32).map(|i| i as u8).collect(); // 960 frames, 20 ms
        assert_eq!(stereo.audible_pcm(&pcm, MS(20), MS(5)), (&pcm[..960], MS(5)));
        assert_eq!(stereo.audible_pcm(&pcm, MS(20), MS(20)), (&pcm[..], MS(20)));
        assert_eq!(stereo.audible_pcm(&pcm, MS(20), Duration::ZERO), (&pcm[..0], Duration::ZERO));
        let mono = AudioFormat { sample_rate: 44_100, channels: 1 };
        // One 44.1 kHz frame lasts 22 675 ns (truncated): it is kept whole.
        assert_eq!(mono.audible_pcm(&[1, 2], Duration::from_nanos(22_675), Duration::from_nanos(22_675)).0, &[1, 2]);
    }

    #[test]
    fn converts_float_samples_to_clamped_pcm16() {
        let bytes = pcm16(&[0.0, 1.0, -1.0, 0.5, 2.0, -3.0]);
        let samples: Vec<i16> = bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        assert_eq!(samples, [0, 32767, -32767, 16384, 32767, -32767]);
    }
}
