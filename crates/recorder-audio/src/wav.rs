//! WAV sink for the narration side file. File offsets match media time: a
//! late first chunk or a gap of 10 ms or more is filled with silence.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;
use std::time::Duration;

use crate::{AudioChunk, AudioError};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WavSampleFormat {
    Float32,
    Pcm16,
}

/// Gaps shorter than this are clock jitter between packets, not missing audio.
const GAP_TOLERANCE: Duration = Duration::from_millis(10);

pub struct WavWriter {
    inner: hound::WavWriter<BufWriter<File>>,
    sample_rate: u32,
    channels: u16,
    format: WavSampleFormat,
    frames_written: u64,
}

fn io(error: hound::Error) -> AudioError {
    AudioError::Io(error.to_string())
}

impl WavWriter {
    pub fn create(
        path: impl AsRef<Path>,
        sample_rate: u32,
        channels: u16,
        format: WavSampleFormat,
    ) -> Result<Self, AudioError> {
        let (bits_per_sample, sample_format) = match format {
            WavSampleFormat::Float32 => (32, hound::SampleFormat::Float),
            WavSampleFormat::Pcm16 => (16, hound::SampleFormat::Int),
        };
        let spec = hound::WavSpec { channels, sample_rate, bits_per_sample, sample_format };
        let inner = hound::WavWriter::create(path, spec).map_err(io)?;
        Ok(Self { inner, sample_rate, channels, format, frames_written: 0 })
    }

    pub fn write_chunk(&mut self, chunk: &AudioChunk) -> Result<(), AudioError> {
        let expected = (self.sample_rate, self.channels);
        let found = (chunk.sample_rate, chunk.channels);
        if found != expected {
            return Err(AudioError::StreamMismatch { expected, found });
        }
        let rate = u128::from(self.sample_rate);
        let start_frame = (chunk.media_time.as_nanos() * rate / 1_000_000_000) as u64;
        let tolerance = (GAP_TOLERANCE.as_nanos() * rate / 1_000_000_000) as u64;
        if start_frame >= self.frames_written + tolerance {
            let silence = (start_frame - self.frames_written) * u64::from(self.channels);
            for _ in 0..silence {
                self.write_sample(0.0)?;
            }
            self.frames_written = start_frame;
        }
        for &sample in &chunk.samples {
            self.write_sample(sample)?;
        }
        self.frames_written += chunk.frames() as u64;
        Ok(())
    }

    /// Flushes and fixes up the RIFF header lengths.
    pub fn finalize(self) -> Result<(), AudioError> {
        self.inner.finalize().map_err(io)
    }

    fn write_sample(&mut self, sample: f32) -> Result<(), AudioError> {
        match self.format {
            WavSampleFormat::Float32 => self.inner.write_sample(sample),
            WavSampleFormat::Pcm16 => {
                self.inner.write_sample((sample.clamp(-1.0, 1.0) * 32_767.0).round() as i16)
            }
        }
        .map_err(io)
    }
}
