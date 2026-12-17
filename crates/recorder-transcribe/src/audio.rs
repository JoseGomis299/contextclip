//! WAV normalisation for whisper.cpp: mono, 16 kHz, 16-bit PCM.
//!
//! Resampling uses a band-limited windowed-sinc (Blackman) interpolator.
//! The low-pass cutoff sits at 95% of the lower Nyquist frequency, so content
//! above 8 kHz is rejected instead of aliasing into the speech band (a linear
//! interpolator would fold it back). Kernels are precomputed per rational
//! phase (`to / gcd`), which makes common rates (48 k, 44.1 k) cheap; very
//! unusual rates fall back to computing the kernel per output sample.

use std::f64::consts::PI;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::TranscribeError;

/// Sample rate whisper.cpp expects.
pub const WHISPER_SAMPLE_RATE: u32 = 16_000;

const ZERO_CROSSINGS: f64 = 16.0;
const CUTOFF_MARGIN: f64 = 0.95;
const MAX_TABLE: usize = 1 << 22;

/// Averages interleaved channels to mono and resamples to 16 kHz.
pub fn downmix_resample(interleaved: &[f32], channels: u16, sample_rate: u32) -> Vec<f32> {
    let channels = usize::from(channels.max(1));
    let mono: Vec<f32> = interleaved
        .chunks_exact(channels)
        .map(|frame| frame.iter().sum::<f32>() / channels as f32)
        .collect();
    resample(&mono, sample_rate, WHISPER_SAMPLE_RATE)
}

/// Reads any int/float WAV and writes a mono 16 kHz 16-bit copy to `output`.
pub fn normalize_wav(input: &Path, output: &Path) -> Result<(), TranscribeError> {
    let read_err = |error| TranscribeError::ReadAudio { path: input.to_path_buf(), error };
    let (spec, samples) = match read_packed(input).map_err(read_err)? {
        Some(read) => read,
        None => read_any(input)?,
    };
    if spec.sample_rate == 0 {
        return Err(TranscribeError::UnsupportedAudio("sample rate 0".to_owned()));
    }
    normalize_pcm(&samples, spec.channels, spec.sample_rate, output)
}

/// Bulk-decodes the recorder's own formats (16-bit int, 32-bit float) when
/// samples are tightly packed; `None` defers to hound's per-sample reader.
/// Measured on a 10-minute 48 kHz stereo WAV, per-sample reading was most of
/// the normalization time.
fn read_packed(input: &Path) -> Result<Option<(hound::WavSpec, Vec<f32>)>, hound::Error> {
    let mut file = BufReader::with_capacity(1 << 16, File::open(input)?);
    let wav = hound::WavReader::new(&mut file)?;
    let (spec, len) = (wav.spec(), wav.len() as usize);
    drop(wav);
    let width = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 32) => 4,
        (hound::SampleFormat::Int, 16) => 2,
        _ => return Ok(None),
    };
    // hound stops right after the data chunk header, whose last field is the
    // data length: it tells whether each sample occupies exactly `width` bytes.
    let data = file.stream_position()?;
    file.seek(SeekFrom::Start(data.saturating_sub(4)))?;
    let mut data_len = [0; 4];
    file.read_exact(&mut data_len)?;
    if data < 4 || u32::from_le_bytes(data_len) as usize != len * width {
        return Ok(None);
    }
    let mut samples = Vec::with_capacity(len);
    let mut block = vec![0; (1 << 16) * width];
    while samples.len() < len {
        let bytes = &mut block[..(len - samples.len()).min(1 << 16) * width];
        file.read_exact(bytes)?;
        if width == 4 {
            samples.extend(bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
        } else {
            samples.extend(bytes.chunks_exact(2).map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0));
        }
    }
    Ok(Some((spec, samples)))
}

fn read_any(input: &Path) -> Result<(hound::WavSpec, Vec<f32>), TranscribeError> {
    let read_err = |error| TranscribeError::ReadAudio { path: input.to_path_buf(), error };
    let reader = hound::WavReader::open(input).map_err(read_err)?;
    let spec = reader.spec();
    let samples: Vec<f32> = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, 32) => {
            reader.into_samples::<f32>().collect::<Result<_, _>>().map_err(read_err)?
        }
        (hound::SampleFormat::Int, bits @ 1..=32) => {
            let scale = 1.0 / (1u64 << (bits - 1)) as f32;
            reader
                .into_samples::<i32>()
                .map(|s| s.map(|s| s as f32 * scale))
                .collect::<Result<_, _>>()
                .map_err(read_err)?
        }
        (format, bits) => {
            return Err(TranscribeError::UnsupportedAudio(format!("{format:?} {bits}-bit")));
        }
    };
    Ok((spec, samples))
}

/// Shared normalized WAV format for file input and live PCM windows.
pub(crate) fn normalize_pcm(
    samples: &[f32],
    channels: u16,
    sample_rate: u32,
    output: &Path,
) -> Result<(), TranscribeError> {
    let mono = downmix_resample(samples, channels, sample_rate);
    let out_spec = hound::WavSpec {
        channels: 1,
        sample_rate: WHISPER_SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(output, out_spec).map_err(TranscribeError::WriteAudio)?;
    // hound's 16-bit sample writer skips per-sample format dispatch.
    for chunk in mono.chunks(1 << 16) {
        let mut block = writer.get_i16_writer(chunk.len() as u32);
        for sample in chunk {
            block.write_sample((sample.clamp(-1.0, 1.0) * 32767.0).round() as i16);
        }
        block.flush().map_err(TranscribeError::WriteAudio)?;
    }
    writer.finalize().map_err(TranscribeError::WriteAudio)
}

fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || input.is_empty() {
        return input.to_vec();
    }
    let g = gcd(from, to);
    let (up, down) = (u64::from(to / g), u64::from(from / g));
    let out_len = (input.len() as u64 * up).div_ceil(down) as usize;
    // Cutoff relative to the input Nyquist; the kernel widens when downsampling.
    let cutoff = (f64::from(to) / f64::from(from)).min(1.0) * CUTOFF_MARGIN;
    let half_width = ZERO_CROSSINGS / cutoff;
    let reach = half_width.ceil() as usize;
    let taps = 2 * reach;

    let phase_weights = |phase: u64| -> Vec<f32> {
        let frac = phase as f64 / up as f64;
        let mut w: Vec<f64> = (0..taps)
            .map(|i| {
                let x = i as f64 - (reach - 1) as f64 - frac;
                if x.abs() >= half_width {
                    0.0
                } else {
                    cutoff * sinc(cutoff * x) * blackman(x / half_width)
                }
            })
            .collect();
        let sum: f64 = w.iter().sum();
        if sum.abs() > 1e-12 {
            w.iter_mut().for_each(|v| *v /= sum); // unity DC gain
        }
        w.into_iter().map(|v| v as f32).collect()
    };
    let table: Option<Vec<f32>> =
        (up as usize * taps <= MAX_TABLE).then(|| (0..up).flat_map(phase_weights).collect());

    (0..out_len)
        .map(|j| {
            let pos = j as u64 * down;
            let (center, phase) = ((pos / up) as i64, pos % up);
            let owned;
            let weights: &[f32] = match &table {
                Some(t) => &t[phase as usize * taps..(phase as usize + 1) * taps],
                None => {
                    owned = phase_weights(phase);
                    &owned
                }
            };
            let start = center - (reach as i64 - 1);
            if let Some(window) = usize::try_from(start).ok().and_then(|s| input.get(s..s + taps)) {
                return dot(weights, window);
            }
            // Near either end, taps outside the input contribute nothing.
            weights
                .iter()
                .enumerate()
                .filter_map(|(i, w)| {
                    let idx = start + i as i64;
                    (0..input.len() as i64).contains(&idx).then(|| w * input[idx as usize])
                })
                .sum()
        })
        .collect()
}

/// Dot product over independent lanes so the compiler can vectorize it
/// (a single running sum is a serial dependency chain).
fn dot(weights: &[f32], input: &[f32]) -> f32 {
    const LANES: usize = 8;
    let (weight_lanes, input_lanes) = (weights.chunks_exact(LANES), input.chunks_exact(LANES));
    let tail: f32 = weight_lanes.remainder().iter().zip(input_lanes.remainder()).map(|(w, x)| w * x).sum();
    let mut acc = [0f32; LANES];
    for (w, x) in weight_lanes.zip(input_lanes) {
        for lane in 0..LANES {
            acc[lane] += w[lane] * x[lane];
        }
    }
    acc.iter().sum::<f32>() + tail
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-12 { 1.0 } else { (PI * x).sin() / (PI * x) }
}

/// Blackman window centred on 0 for `u` in [-1, 1].
fn blackman(u: f64) -> f64 {
    0.42 + 0.5 * (PI * u).cos() + 0.08 * (2.0 * PI * u).cos()
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}
