//! Device mix formats and their conversion to interleaved f32.

use crate::AudioError;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SampleFormat {
    F32,
    I16,
    /// Packed 3-byte little-endian samples.
    I24,
    /// 32-bit container (full 32-bit or left-justified 24-bit samples).
    I32,
}

impl SampleFormat {
    pub fn bytes(self) -> usize {
        match self {
            Self::I16 => 2,
            Self::I24 => 3,
            Self::F32 | Self::I32 => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MixFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub sample: SampleFormat,
}

const TAG_PCM: u32 = 1;
const TAG_FLOAT: u32 = 3;
const TAG_EXTENSIBLE: u16 = 0xFFFE;
/// Bytes 4..16 of every `KSDATAFORMAT_SUBTYPE_*` GUID derived from a format tag.
const KS_SUBTYPE_TAIL: [u8; 12] = [0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71];

impl MixFormat {
    /// Parses the raw bytes of a `WAVEFORMATEX` or `WAVEFORMATEXTENSIBLE`.
    pub fn parse(raw: &[u8]) -> Result<Self, AudioError> {
        let u16_at = |i: usize| raw.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
        let u32_at = |i: usize| raw.get(i..i + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        let bad = |why: &str| AudioError::UnsupportedFormat(why.to_owned());
        let (Some(tag), Some(channels), Some(sample_rate), Some(align), Some(bits)) =
            (u16_at(0), u16_at(2), u32_at(4), u16_at(12), u16_at(14))
        else {
            return Err(bad("truncated WAVEFORMATEX"));
        };
        let tag = if tag == TAG_EXTENSIBLE {
            match (u32_at(24), raw.get(28..40)) {
                (Some(sub), Some(tail)) if tail == KS_SUBTYPE_TAIL => sub,
                _ => return Err(bad("unknown WAVEFORMATEXTENSIBLE sub-format")),
            }
        } else {
            u32::from(tag)
        };
        let sample = match (tag, bits) {
            (TAG_FLOAT, 32) => SampleFormat::F32,
            (TAG_PCM, 16) => SampleFormat::I16,
            (TAG_PCM, 24) => SampleFormat::I24,
            (TAG_PCM, 32) => SampleFormat::I32,
            _ => return Err(bad(&format!("format tag {tag} with {bits} bits"))),
        };
        if channels == 0 || usize::from(align) != usize::from(channels) * sample.bytes() {
            return Err(bad("block alignment does not match channels and sample size"));
        }
        Ok(Self { sample_rate, channels, sample })
    }

    pub fn block_align(&self) -> usize {
        usize::from(self.channels) * self.sample.bytes()
    }
}

/// Converts little-endian interleaved samples to f32 in [-1, 1]. A trailing
/// partial sample is ignored.
pub fn samples_to_f32(data: &[u8], format: SampleFormat) -> Vec<f32> {
    let chunks = data.chunks_exact(format.bytes());
    match format {
        SampleFormat::F32 => chunks.map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect(),
        SampleFormat::I16 => chunks
            .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32_768.0)
            .collect(),
        SampleFormat::I24 => chunks
            .map(|b| (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0)
            .collect(),
        SampleFormat::I32 => chunks
            .map(|b| (f64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])) / 2_147_483_648.0) as f32)
            .collect(),
    }
}
