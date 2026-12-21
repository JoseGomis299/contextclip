//! Typed non-Windows capture boundary.
//!
//! Platform-neutral composition, media formats, options and errors remain
//! available to callers. Capture operations fail explicitly until a native
//! backend is provided; no Windows crate or untyped placeholder is involved.

use crate::{
    compose::{ComposedFrame, FrameError, FrameSize, RgbaLayer},
    media::{AudioError, AudioFormat},
    ProbeResult, SourceFrame,
};
use recorder_session::{ClockError, RecordingState};
use std::{fmt, path::PathBuf, time::Duration};

const UNSUPPORTED: &str = "screen capture is not available on this platform";

#[derive(Debug)]
pub enum RecorderError {
    Frame(FrameError),
    Audio(AudioError),
    Clock(ClockError),
    Unsupported(&'static str),
    NoSourceFrame,
    WorkerFailed,
    AudioQueueFull,
}

impl fmt::Display for RecorderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Frame(err) => err.fmt(f),
            Self::Audio(err) => err.fmt(f),
            Self::Clock(err) => write!(f, "invalid recording transition: {err:?}"),
            Self::Unsupported(what) => f.write_str(what),
            Self::NoSourceFrame => f.write_str("the capture source delivered no frame"),
            Self::WorkerFailed => f.write_str("the recorder thread stopped unexpectedly"),
            Self::AudioQueueFull => f.write_str("MP4 audio encoder queue is full"),
        }
    }
}

impl std::error::Error for RecorderError {}

impl From<FrameError> for RecorderError {
    fn from(err: FrameError) -> Self {
        Self::Frame(err)
    }
}
impl From<AudioError> for RecorderError {
    fn from(err: AudioError) -> Self {
        Self::Audio(err)
    }
}
impl From<ClockError> for RecorderError {
    fn from(err: ClockError) -> Self {
        Self::Clock(err)
    }
}

/// A window or display chosen by the user (or the primary monitor).
pub struct CaptureTarget {
    _private: (),
}

impl CaptureTarget {
    pub fn primary_monitor() -> Result<Self, RecorderError> {
        Err(RecorderError::Unsupported(UNSUPPORTED))
    }

    pub fn for_window(_handle: isize) -> Result<Self, RecorderError> {
        Err(RecorderError::Unsupported(UNSUPPORTED))
    }

    pub fn for_monitor(_handle: isize) -> Result<Self, RecorderError> {
        Err(RecorderError::Unsupported(UNSUPPORTED))
    }

    pub fn capture_frame(self) -> Result<ComposedFrame, RecorderError> {
        Err(RecorderError::Unsupported(UNSUPPORTED))
    }

    pub fn display_name(&self) -> Option<String> {
        None
    }
}

pub fn pick_target() -> Result<Option<CaptureTarget>, RecorderError> {
    Err(RecorderError::Unsupported(UNSUPPORTED))
}

pub fn pick_first_frame() -> ProbeResult<Option<SourceFrame>> {
    Err(UNSUPPORTED.into())
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TrackId(usize);

pub const MIN_VIDEO_BITRATE_BPS: u32 = 100_000;
pub const MAX_VIDEO_BITRATE_BPS: u32 = 200_000_000;
pub const MAX_VIDEO_DIMENSION: u32 = 16_384;

#[derive(Clone, Debug)]
pub struct RecordingOptions {
    pub output: PathBuf,
    pub frame_rate: u32,
    pub video_bitrate: Option<u32>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    audio_tracks: Vec<AudioFormat>,
}

impl RecordingOptions {
    pub fn new(output: impl Into<PathBuf>) -> Self {
        Self {
            output: output.into(),
            frame_rate: 30,
            video_bitrate: None,
            max_width: None,
            max_height: None,
            audio_tracks: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<(), RecorderError> {
        if !(1..=120).contains(&self.frame_rate) {
            return Err(RecorderError::Unsupported("frame rate must be 1-120 fps"));
        }
        if let Some(bitrate) = self.video_bitrate {
            if !(MIN_VIDEO_BITRATE_BPS..=MAX_VIDEO_BITRATE_BPS).contains(&bitrate) {
                return Err(RecorderError::Unsupported("video bitrate must be 100 kbps-200 Mbps"));
            }
        }
        if let Some(width) = self.max_width {
            if !(2..=MAX_VIDEO_DIMENSION).contains(&width) {
                return Err(RecorderError::Unsupported("max video width must be 2-16384 pixels"));
            }
        }
        if let Some(height) = self.max_height {
            if !(2..=MAX_VIDEO_DIMENSION).contains(&height) {
                return Err(RecorderError::Unsupported("max video height must be 2-16384 pixels"));
            }
        }
        Ok(())
    }

    pub fn add_audio_track(&mut self, format: AudioFormat) -> Result<TrackId, AudioError> {
        self.audio_tracks.push(format.validate()?);
        Ok(TrackId(self.audio_tracks.len() - 1))
    }
}

/// Whether an encoder is known to be hardware or software.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncoderKind {
    Hardware,
    Software,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncoderInfo {
    pub kind: EncoderKind,
    pub name: Option<String>,
}

impl fmt::Display for EncoderInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            EncoderKind::Hardware => "hardware",
            EncoderKind::Software => "software",
            EncoderKind::Unknown => "unknown",
        };
        write!(f, "{kind} H.264 encoder ({})", self.name.as_deref().unwrap_or("unnamed MFT"))
    }
}

#[derive(Clone, Debug)]
pub struct RecordingReport {
    pub duration: Duration,
    pub encoder: EncoderInfo,
    pub frames_written: u64,
    pub frames_dropped: u64,
}

pub struct Recorder {
    _private: (),
}

impl Recorder {
    pub fn start(_target: CaptureTarget, _options: RecordingOptions) -> Result<Self, RecorderError> {
        Err(RecorderError::Unsupported(UNSUPPORTED))
    }

    pub fn source_size(&self) -> FrameSize {
        FrameSize::new(0, 0)
    }

    pub fn encoded_size(&self) -> FrameSize {
        FrameSize::new(0, 0)
    }

    pub fn encoder(&self) -> &EncoderInfo {
        static ENCODER: EncoderInfo = EncoderInfo { kind: EncoderKind::Unknown, name: None };
        &ENCODER
    }

    pub fn state(&self) -> RecordingState {
        RecordingState::Stopped
    }

    pub fn position(&self) -> Duration {
        Duration::ZERO
    }

    pub fn pause(&self) -> Result<Duration, RecorderError> {
        Err(RecorderError::Unsupported(UNSUPPORTED))
    }

    pub fn resume(&self) -> Result<Duration, RecorderError> {
        Err(RecorderError::Unsupported(UNSUPPORTED))
    }

    pub fn freeze(&self) -> Result<(), RecorderError> {
        Err(RecorderError::Unsupported(UNSUPPORTED))
    }

    pub fn unfreeze(&self) {}

    pub fn set_overlay(&self, _overlay: Option<RgbaLayer>) -> Result<(), RecorderError> {
        Err(RecorderError::Unsupported(UNSUPPORTED))
    }

    pub fn latest_composed_frame(&self) -> Result<ComposedFrame, RecorderError> {
        Err(RecorderError::Unsupported(UNSUPPORTED))
    }

    pub fn write_audio(
        &self,
        _track: TrackId,
        _samples: &[f32],
        _media_time: Duration,
    ) -> Result<bool, RecorderError> {
        Err(RecorderError::Unsupported(UNSUPPORTED))
    }

    pub fn stop(self) -> Result<RecordingReport, RecorderError> {
        Err(RecorderError::Unsupported(UNSUPPORTED))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScreenBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowInfo {
    pub handle: isize,
    pub title: String,
    pub process_id: u32,
    pub bounds: ScreenBounds,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MonitorInfo {
    pub handle: isize,
    pub device: String,
    pub primary: bool,
    pub bounds: ScreenBounds,
}

pub fn top_level_windows() -> Vec<WindowInfo> {
    Vec::new()
}

pub fn window_bounds(_handle: isize) -> Option<ScreenBounds> {
    None
}

pub fn monitors() -> Vec<MonitorInfo> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    #[test]
    fn capture_selection_reports_that_the_backend_is_unavailable() {
        let error = match crate::pick_target() {
            Ok(_) => panic!("a non-Windows capture target unexpectedly exists"),
            Err(error) => error,
        };
        assert_eq!(error.to_string(), "screen capture is not available on this platform");
    }
}
