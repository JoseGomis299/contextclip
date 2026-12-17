//! Converts captured audio to the video's AAC track format.
//!
//! The MP4 tracks must be declared before recording starts, but a device's
//! mix format is only known once it delivers audio. Every track is therefore
//! 48 kHz stereo, and each source's chunks are converted on the way in: mono
//! is duplicated, more than two channels are averaged (microphone arrays),
//! other rates are linearly resampled with state kept across chunks. The
//! narration WAV keeps the microphone's native format; this is only for the
//! video's audio tracks.
//!
//! # One timeline for audio and video
//!
//! The video recorder keeps its own pause-free clock (zero = first source
//! frame) and does not expose it; the audio crate stamps chunks with a
//! separate `SharedClock`. The app owns that audio clock and keeps it equal
//! to the video position: it is created paused (no chunks), then replaced
//! by [`aligned_clock`]`(recorder.position(), now)` right after the video
//! starts and again right after every resume. Pausing stops the audio clock
//! first and then the video. So audio `media_time` *is* video media time —
//! the WAV and the MP4 tracks share it with screenshots and transcripts —
//! and the residual skew is the few microseconds between two consecutive
//! calls, reset on every resume instead of accumulating.

use std::time::{Duration, Instant};

use recorder_session::RecordingClock;

/// A recording clock at `position` now, which rejects packets captured
/// before `now` (like a clock that was just resumed).
pub fn aligned_clock(position: Duration, now: Instant) -> RecordingClock {
    let mut clock = RecordingClock::start(now.checked_sub(position).unwrap_or(now));
    // Same instant: no time passes, but `now` becomes the earliest valid
    // capture instant. Transitions from a fresh clock cannot fail.
    let _ = clock.pause(now);
    let _ = clock.resume(now);
    clock
}

/// Format of every audio track in the video.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

pub const TRACK_FORMAT: TrackFormat = TrackFormat { sample_rate: 48_000, channels: 2 };

/// One source's converter to [`TRACK_FORMAT`].
#[derive(Clone, Debug)]
pub struct StereoConverter {
    channels: usize,
    /// Input frames per output frame.
    step: f64,
    /// Input position of the next output frame, relative to the next chunk's
    /// first frame; in `[-1, 0)` it lies between `previous` and that frame.
    position: f64,
    previous: Option<[f32; 2]>,
}

impl StereoConverter {
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        let rate = if sample_rate == 0 { TRACK_FORMAT.sample_rate } else { sample_rate };
        Self {
            channels: usize::from(channels.max(1)),
            step: f64::from(rate) / f64::from(TRACK_FORMAT.sample_rate),
            position: 0.0,
            previous: None,
        }
    }

    /// Interleaved input in, interleaved 48 kHz stereo out.
    pub fn convert(&mut self, interleaved: &[f32]) -> Vec<f32> {
        let frames: Vec<[f32; 2]> = interleaved
            .chunks_exact(self.channels)
            .map(|frame| match frame {
                [mono] => [*mono, *mono],
                [left, right] => [*left, *right],
                many => {
                    let mean = many.iter().sum::<f32>() / many.len() as f32;
                    [mean, mean]
                }
            })
            .collect();
        let Some(&last) = frames.last() else { return Vec::new() };
        if self.step == 1.0 {
            return frames.into_iter().flatten().collect();
        }
        let end = (frames.len() - 1) as f64;
        let mut out = Vec::with_capacity(((frames.len() as f64 / self.step) as usize + 1) * 2);
        while self.position <= end {
            let index = self.position.floor();
            let t = (self.position - index) as f32;
            let (a, b) = if index < 0.0 {
                (self.previous.unwrap_or(frames[0]), frames[0])
            } else {
                let i = index as usize;
                (frames[i], frames[(i + 1).min(frames.len() - 1)])
            };
            out.extend([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]);
            self.position += self.step;
        }
        self.position -= frames.len() as f64;
        self.previous = Some(last);
        out
    }
}
