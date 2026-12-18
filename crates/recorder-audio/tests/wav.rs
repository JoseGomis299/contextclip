use std::path::PathBuf;
use std::time::Duration;

use recorder_audio::{AudioChunk, AudioError, AudioSource, WavSampleFormat, WavWriter};

/// Fresh scratch file under the system temp dir, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("recorder-audio-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn file(&self) -> PathBuf {
        self.0.join("narration.wav")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn chunk(samples: Vec<f32>, channels: u16, media_ms: u64) -> AudioChunk {
    AudioChunk {
        source: AudioSource::Microphone,
        sample_rate: 8_000,
        channels,
        samples,
        media_time: Duration::from_millis(media_ms),
    }
}

#[test]
fn float32_wav_round_trips_chunks_exactly() {
    let scratch = Scratch::new("f32");
    let mut writer = WavWriter::create(scratch.file(), 8_000, 2, WavSampleFormat::Float32).unwrap();
    writer.write_chunk(&chunk(vec![0.25, -0.25, 0.5, -0.5], 2, 0)).unwrap();
    writer.write_chunk(&chunk(vec![1.0, -1.0], 2, 0)).unwrap();
    writer.finalize().unwrap();

    let mut reader = hound::WavReader::open(scratch.file()).unwrap();
    let spec = reader.spec();
    assert_eq!((spec.sample_rate, spec.channels, spec.bits_per_sample), (8_000, 2, 32));
    assert_eq!(spec.sample_format, hound::SampleFormat::Float);
    let samples: Vec<f32> = reader.samples::<f32>().map(Result::unwrap).collect();
    assert_eq!(samples, vec![0.25, -0.25, 0.5, -0.5, 1.0, -1.0]);
}

#[test]
fn pcm16_wav_quantises_and_clamps() {
    let scratch = Scratch::new("pcm16");
    let mut writer = WavWriter::create(scratch.file(), 8_000, 1, WavSampleFormat::Pcm16).unwrap();
    writer.write_chunk(&chunk(vec![0.0, 0.5, -1.0, 1.0, 2.0], 1, 0)).unwrap();
    writer.finalize().unwrap();

    let mut reader = hound::WavReader::open(scratch.file()).unwrap();
    assert_eq!(reader.spec().bits_per_sample, 16);
    let samples: Vec<i16> = reader.samples::<i16>().map(Result::unwrap).collect();
    assert_eq!(samples, vec![0, 16_384, -32_767, 32_767, 32_767]);
}

#[test]
fn gaps_in_media_time_are_filled_with_silence_but_jitter_is_not() {
    // At 8 kHz: a chunk stamped 1 ms late is timestamp jitter (< 10 ms) and is
    // appended directly; a chunk at 50 ms (frame 400) after 3 written frames
    // gets 397 frames of silence, so file offsets keep matching media time.
    let scratch = Scratch::new("gap");
    let mut writer = WavWriter::create(scratch.file(), 8_000, 1, WavSampleFormat::Float32).unwrap();
    writer.write_chunk(&chunk(vec![0.5, 0.5], 1, 0)).unwrap();
    writer.write_chunk(&chunk(vec![0.25], 1, 1)).unwrap();
    writer.write_chunk(&chunk(vec![0.75], 1, 50)).unwrap();
    writer.finalize().unwrap();

    let samples: Vec<f32> = hound::WavReader::open(scratch.file())
        .unwrap()
        .samples::<f32>()
        .map(Result::unwrap)
        .collect();
    assert_eq!(samples.len(), 401);
    assert_eq!(samples[..3], [0.5, 0.5, 0.25]);
    assert!(samples[3..400].iter().all(|&s| s == 0.0));
    assert_eq!(samples[400], 0.75);
}

#[test]
fn late_first_chunk_is_preceded_by_silence() {
    let scratch = Scratch::new("late");
    let mut writer = WavWriter::create(scratch.file(), 8_000, 2, WavSampleFormat::Float32).unwrap();
    writer.write_chunk(&chunk(vec![0.5, -0.5], 2, 100)).unwrap();
    writer.finalize().unwrap();

    let samples: Vec<f32> = hound::WavReader::open(scratch.file())
        .unwrap()
        .samples::<f32>()
        .map(Result::unwrap)
        .collect();
    assert_eq!(samples.len(), 2 * 801);
    assert!(samples[..1600].iter().all(|&s| s == 0.0));
    assert_eq!(samples[1600..], [0.5, -0.5]);
}

#[test]
fn chunk_with_different_stream_shape_is_rejected() {
    let scratch = Scratch::new("mismatch");
    let mut writer = WavWriter::create(scratch.file(), 8_000, 2, WavSampleFormat::Float32).unwrap();
    assert_eq!(
        writer.write_chunk(&chunk(vec![0.1], 1, 0)),
        Err(AudioError::StreamMismatch { expected: (8_000, 2), found: (8_000, 1) })
    );
    writer.finalize().unwrap();
    assert_eq!(hound::WavReader::open(scratch.file()).unwrap().len(), 0);
}
