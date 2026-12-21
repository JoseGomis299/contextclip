//! WASAPI audio capture for the recorder: microphone, application (process-tree
//! loopback) and system loopback, delivered as f32 chunks on the shared
//! recording clock.

use std::fmt;
use std::time::Duration;

mod format;
#[cfg(not(windows))]
mod linux;
mod timeline;
mod wav;
#[cfg(windows)]
mod wasapi;

pub use format::{MixFormat, SampleFormat, samples_to_f32};
pub use timeline::{SharedClock, Timeline, shared_clock};
pub use wav::{WavSampleFormat, WavWriter};
#[cfg(not(windows))]
pub use linux::AudioCapture;
#[cfg(windows)]
pub use wasapi::AudioCapture;

/// First Windows build with process-tree loopback activation.
pub const PROCESS_LOOPBACK_MIN_BUILD: u32 = 20_348;

/// Application capture never falls back to the global mix on older builds.
pub fn require_process_loopback(current_build: u32) -> Result<(), AudioError> {
    if current_build >= PROCESS_LOOPBACK_MIN_BUILD {
        Ok(())
    } else {
        Err(AudioError::Unsupported {
            feature: "process-tree loopback capture",
            required_build: PROCESS_LOOPBACK_MIN_BUILD,
            current_build,
        })
    }
}

/// Rejects an empty request and repeated source kinds (mute is per kind).
#[cfg_attr(not(windows), allow(dead_code))]
fn validate_sources(sources: &[CaptureSource]) -> Result<(), AudioError> {
    if sources.is_empty() {
        return Err(AudioError::InvalidSources("no sources requested"));
    }
    for (i, source) in sources.iter().enumerate() {
        if sources[..i].iter().any(|s| s.audio_source() == source.audio_source()) {
            return Err(AudioError::InvalidSources("each source kind may be requested once"));
        }
    }
    Ok(())
}

/// Which stream a chunk came from (matches the library's `AudioSource`).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum AudioSource {
    Microphone,
    Application,
    System,
}

/// What to capture. `SystemMix` is never used implicitly in place of
/// `Application`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureSource {
    /// Default capture endpoint (eCapture, eConsole).
    Microphone,
    /// Audio rendered by `process_id` and its child processes.
    Application { process_id: u32 },
    /// Loopback of the default render endpoint (everything playing).
    SystemMix,
}

impl CaptureSource {
    pub fn audio_source(self) -> AudioSource {
        match self {
            Self::Microphone => AudioSource::Microphone,
            Self::Application { .. } => AudioSource::Application,
            Self::SystemMix => AudioSource::System,
        }
    }
}

/// Interleaved f32 PCM whose first frame sits at `media_time` on the
/// recording clock (pauses excluded).
#[derive(Clone, Debug, PartialEq)]
pub struct AudioChunk {
    pub source: AudioSource,
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
    pub media_time: Duration,
}

impl AudioChunk {
    pub fn frames(&self) -> usize {
        self.samples.len() / usize::from(self.channels.max(1))
    }
}

/// Delivered to the capture callback from the source's capture thread.
#[derive(Debug)]
pub enum AudioEvent {
    Chunk(AudioChunk),
    /// The source stopped (e.g. device unplugged); other sources continue.
    Failed { source: AudioSource, error: AudioError },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioError {
    /// The OS cannot provide the requested capture mode.
    Unsupported { feature: &'static str, required_build: u32, current_build: u32 },
    UnsupportedFormat(String),
    /// No active endpoint exists for the source.
    NoDevice(AudioSource),
    /// The endpoint was removed or reconfigured during capture.
    DeviceLost(AudioSource),
    InvalidSources(&'static str),
    /// A chunk does not match the stream already being written.
    StreamMismatch { expected: (u32, u16), found: (u32, u16) },
    Os { context: &'static str, code: i32, message: String },
    Io(String),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported { feature, required_build, current_build } => write!(
                f,
                "{feature} requires Windows build {required_build} or later (this is build {current_build})"
            ),
            Self::UnsupportedFormat(why) => write!(f, "unsupported audio format: {why}"),
            Self::NoDevice(source) => write!(f, "no audio device for {source:?}"),
            Self::DeviceLost(source) => write!(f, "audio device for {source:?} was lost"),
            Self::InvalidSources(why) => write!(f, "invalid capture sources: {why}"),
            Self::StreamMismatch { expected, found } => write!(
                f,
                "chunk is {} Hz/{} ch but the stream is {} Hz/{} ch",
                found.0, found.1, expected.0, expected.1
            ),
            Self::Os { context, code, message } => write!(f, "{context} failed (0x{code:08X}): {message}"),
            Self::Io(why) => write!(f, "audio file error: {why}"),
        }
    }
}

impl std::error::Error for AudioError {}
