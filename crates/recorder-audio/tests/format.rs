use recorder_audio::{MixFormat, SampleFormat, samples_to_f32};

fn i16_bytes(values: &[i16]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

#[test]
fn int16_samples_scale_to_unit_range() {
    let bytes = i16_bytes(&[-32768, 0, 16384, 32767]);
    assert_eq!(
        samples_to_f32(&bytes, SampleFormat::I16),
        vec![-1.0, 0.0, 0.5, 0.999_969_5]
    );
}

#[test]
fn packed_int24_samples_are_sign_extended() {
    // 0x800000 = most negative, 0x400000 = +half, 0xC00000 = -half, 0x000001 = 1 LSB.
    let bytes = [0x00, 0x00, 0x80, 0x00, 0x00, 0x40, 0x00, 0x00, 0xC0, 0x01, 0x00, 0x00];
    assert_eq!(
        samples_to_f32(&bytes, SampleFormat::I24),
        vec![-1.0, 0.5, -0.5, 1.0 / 8_388_608.0]
    );
}

#[test]
fn int32_container_samples_scale_to_unit_range() {
    // 24 valid bits left-justified in a 32-bit container, as WASAPI delivers them.
    let bytes: Vec<u8> = [i32::MIN, 0x4000_0000, 0x0000_0100]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    assert_eq!(
        samples_to_f32(&bytes, SampleFormat::I32),
        vec![-1.0, 0.5, 1.0 / 8_388_608.0]
    );
}

#[test]
fn float32_samples_pass_through() {
    let bytes: Vec<u8> = [0.25f32, -0.75].iter().flat_map(|v| v.to_le_bytes()).collect();
    assert_eq!(samples_to_f32(&bytes, SampleFormat::F32), vec![0.25, -0.75]);
}

fn waveformatex(tag: u16, channels: u16, rate: u32, bits: u16, cb_size: u16) -> Vec<u8> {
    let align = channels * bits / 8;
    let mut b = Vec::new();
    b.extend(tag.to_le_bytes());
    b.extend(channels.to_le_bytes());
    b.extend(rate.to_le_bytes());
    b.extend((rate * u32::from(align)).to_le_bytes());
    b.extend(align.to_le_bytes());
    b.extend(bits.to_le_bytes());
    b.extend(cb_size.to_le_bytes());
    b
}

fn extensible(channels: u16, rate: u32, bits: u16, valid: u16, sub_tag: u32) -> Vec<u8> {
    let mut b = waveformatex(0xFFFE, channels, rate, bits, 22);
    b.extend(valid.to_le_bytes());
    b.extend(3u32.to_le_bytes()); // channel mask: front left | front right
    b.extend(sub_tag.to_le_bytes());
    b.extend([0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]);
    b
}

#[test]
fn extensible_float_mix_format_is_recognised() {
    assert_eq!(
        MixFormat::parse(&extensible(2, 48_000, 32, 32, 3)),
        Ok(MixFormat { sample_rate: 48_000, channels: 2, sample: SampleFormat::F32 })
    );
}

#[test]
fn extensible_24_in_32_pcm_reads_as_int32_container() {
    assert_eq!(
        MixFormat::parse(&extensible(2, 44_100, 32, 24, 1)),
        Ok(MixFormat { sample_rate: 44_100, channels: 2, sample: SampleFormat::I32 })
    );
}

#[test]
fn plain_pcm_formats_are_recognised() {
    assert_eq!(
        MixFormat::parse(&waveformatex(1, 1, 16_000, 16, 0)),
        Ok(MixFormat { sample_rate: 16_000, channels: 1, sample: SampleFormat::I16 })
    );
    assert_eq!(
        MixFormat::parse(&waveformatex(1, 2, 48_000, 24, 0)),
        Ok(MixFormat { sample_rate: 48_000, channels: 2, sample: SampleFormat::I24 })
    );
    assert_eq!(
        MixFormat::parse(&waveformatex(3, 2, 48_000, 32, 0)),
        Ok(MixFormat { sample_rate: 48_000, channels: 2, sample: SampleFormat::F32 })
    );
}

#[test]
fn unsupported_formats_are_rejected() {
    assert!(MixFormat::parse(&waveformatex(1, 2, 48_000, 8, 0)).is_err());
    assert!(MixFormat::parse(&[0u8; 4]).is_err());
}
