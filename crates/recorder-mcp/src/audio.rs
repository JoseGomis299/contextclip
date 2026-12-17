//! Bounded inline audio clips for `get_audio`: one range of a recorded WAV
//! track, downmixed to mono and resampled to 16 kHz 16-bit PCM.
//!
//! The header is read before the user is asked, so an unreadable or
//! unsupported track fails without an approval prompt; only the frames that
//! cover the range are read afterwards. Downmixing and resampling are
//! `recorder-transcribe`'s (the band-limited filter used for Whisper input).
//! Frames outside the file read as silence, matching the recorder's
//! media-time WAV offsets.

use recorder_transcribe::{WHISPER_SAMPLE_RATE, downmix_resample};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Sample rate of inline clips: the shared resampler's output rate.
pub const CLIP_SAMPLE_RATE: u32 = WHISPER_SAMPLE_RATE;
/// Longest inline clip, in milliseconds (about 1.9 MB of WAV, 2.6 MB base64).
pub const MAX_INLINE_AUDIO_MS: u64 = 60_000;

const SAMPLES_PER_MS: u64 = CLIP_SAMPLE_RATE as u64 / 1000;
const HEADER_LEN: u64 = 44;

/// Size in bytes of the WAV for a clip of `ms` milliseconds.
pub fn clip_wav_len(ms: u64) -> u64 {
    HEADER_LEN + ms * SAMPLES_PER_MS * 2
}

#[derive(Clone, Copy)]
enum Sample {
    Pcm16,
    Float32,
}

/// Why a track cannot be clipped.
pub enum TrackError {
    /// Not 16-bit PCM or 32-bit float, or not a WAV at all.
    Unsupported(String),
    /// I/O failure; the message can name a local path and goes to the log.
    Io(String),
}

/// A WAV track whose header has been checked.
pub struct WavTrack {
    path: PathBuf,
    channels: u16,
    rate: u32,
    sample: Sample,
    data_offset: u64,
    frames: u64,
}

impl WavTrack {
    pub fn open(path: &Path) -> Result<Self, TrackError> {
        let io = |e: std::io::Error| TrackError::Io(format!("{}: {e}", path.display()));
        let mut file = BufReader::new(File::open(path).map_err(io)?);
        let file_len = file.get_ref().metadata().map_err(io)?.len();
        let unsupported = |why: &str| TrackError::Unsupported(format!("{}: {why}", path.display()));
        let mut riff = [0u8; 12];
        file.read_exact(&mut riff).map_err(|_| unsupported("no RIFF header"))?;
        if &riff[0..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
            return Err(unsupported("no RIFF/WAVE header"));
        }
        let mut format = None;
        let mut at = 12u64;
        loop {
            let mut chunk = [0u8; 8];
            file.read_exact(&mut chunk).map_err(|_| unsupported("no data chunk"))?;
            let size = u64::from(u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]));
            at += 8;
            match &chunk[0..4] {
                b"fmt " => {
                    if !(16..=1024).contains(&size) {
                        return Err(unsupported("bad fmt chunk"));
                    }
                    let mut fmt = vec![0u8; size as usize];
                    file.read_exact(&mut fmt).map_err(|_| unsupported("short fmt chunk"))?;
                    let u16_at = |i: usize| u16::from_le_bytes([fmt[i], fmt[i + 1]]);
                    let mut tag = u16_at(0);
                    if tag == 0xFFFE && fmt.len() >= 26 {
                        tag = u16_at(24); // WAVE_FORMAT_EXTENSIBLE sub-format
                    }
                    let (channels, bits, align) = (u16_at(2), u16_at(14), u16_at(12));
                    let rate = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]);
                    let sample = match (tag, bits) {
                        (1, 16) => Sample::Pcm16,
                        (3, 32) => Sample::Float32,
                        _ => return Err(unsupported(&format!("format {tag}, {bits}-bit"))),
                    };
                    if channels == 0 || rate == 0 || u32::from(align) != u32::from(channels) * u32::from(bits) / 8 {
                        return Err(unsupported("inconsistent fmt chunk"));
                    }
                    format = Some((channels, rate, sample, align));
                    if size & 1 == 1 {
                        file.seek_relative(1).map_err(io)?;
                    }
                    at += size + (size & 1);
                }
                b"data" => {
                    let (channels, rate, sample, align) = format.ok_or_else(|| unsupported("data before fmt"))?;
                    // A crashed writer can leave a stale length: trust the file.
                    let available = file_len.saturating_sub(at);
                    let len = if size == 0 || size > available { available } else { size };
                    return Ok(Self {
                        path: path.to_path_buf(),
                        channels,
                        rate,
                        sample,
                        data_offset: at,
                        frames: len / u64::from(align),
                    });
                }
                _ => {
                    let skip = size + (size & 1);
                    file.seek_relative(skip as i64).map_err(io)?;
                    at += skip;
                }
            }
        }
    }

    /// Length of the track in milliseconds.
    pub fn duration_ms(&self) -> u64 {
        self.frames * 1000 / u64::from(self.rate)
    }

    /// `[from_ms, to_ms)` as a complete 16 kHz mono 16-bit WAV file with
    /// exactly `(to_ms - from_ms) * 16` samples.
    ///
    /// Adapter over [`downmix_resample`], which converts a whole buffer: the
    /// read starts on a multiple of `down` input frames, so resampled sample
    /// `j` of the window is clip-timeline sample `m * up + j`, and `pad`
    /// frames on each side give the filter the same context it has in a
    /// whole-file conversion.
    pub fn clip(&self, from_ms: u64, to_ms: u64) -> Result<Vec<u8>, String> {
        let out_len = ((to_ms - from_ms) * SAMPLES_PER_MS) as usize;
        let g = gcd(self.rate, CLIP_SAMPLE_RATE);
        let (up, down) = (i64::from(CLIP_SAMPLE_RATE / g), i64::from(self.rate / g));
        // Output sample n sits at input frame n * down / up.
        let first = (from_ms * SAMPLES_PER_MS) as i64;
        let last = first + out_len as i64 - 1;
        // The shared kernel reaches about rate / 950 input frames each way.
        let pad = i64::from(self.rate) / 500 + 64;
        let m = (first * down / up - pad).div_euclid(down);
        let (lo, hi) = (m * down, last * down / up + pad + 1);
        let interleaved = self.read(lo, hi).map_err(|e| format!("{}: {e}", self.path.display()))?;
        let resampled = downmix_resample(&interleaved, self.channels, self.rate);
        let skip = (first - m * up) as usize;

        let mut wav = Vec::with_capacity(clip_wav_len(to_ms - from_ms) as usize);
        write_header(&mut wav, out_len as u32);
        for k in 0..out_len {
            let value = resampled.get(skip + k).copied().unwrap_or(0.0);
            wav.extend_from_slice(&((value.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes());
        }
        Ok(wav)
    }

    /// Interleaved samples for frames `[lo, hi)`; frames outside the file are 0.
    fn read(&self, lo: i64, hi: i64) -> std::io::Result<Vec<f32>> {
        let channels = usize::from(self.channels);
        let mut samples = vec![0f32; (hi - lo) as usize * channels];
        let clamp = |frame: i64| (frame.max(0) as u64).min(self.frames);
        let (start, end) = (clamp(lo), clamp(hi));
        if start >= end {
            return Ok(samples);
        }
        let width = match self.sample {
            Sample::Pcm16 => 2,
            Sample::Float32 => 4,
        };
        let align = width * channels;
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(self.data_offset + start * align as u64))?;
        let mut bytes = Vec::with_capacity((end - start) as usize * align);
        file.take((end - start) * align as u64).read_to_end(&mut bytes)?;
        let offset = (start as i64 - lo) as usize * channels;
        for (slot, b) in samples[offset..].iter_mut().zip(bytes.chunks_exact(width)) {
            *slot = match self.sample {
                Sample::Pcm16 => f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0,
                Sample::Float32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            };
        }
        Ok(samples)
    }
}

fn write_header(out: &mut Vec<u8>, samples: u32) {
    let data_len = samples * 2;
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&CLIP_SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(CLIP_SAMPLE_RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}
