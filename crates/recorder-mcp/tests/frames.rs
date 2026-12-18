//! Real Media Foundation frame extraction from a synthetic H.264 MP4 whose
//! frames show their own number, so the chosen frame and its pixels can be
//! checked through the public `extract_frames` interface.
#![cfg(windows)]

use recorder_mcp::{FrameFormat, MAX_FRAME_WIDTH, extract_frames, extract_frames_with_format, plan_frames};
use std::path::{Path, PathBuf};
use std::time::Instant;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::HSTRING;

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// COM (MTA) and Media Foundation for this test thread.
struct Mf;

impl Mf {
    fn start() -> Self {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        Self
    }
}

impl Drop for Mf {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

/// A directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("recorder-mcp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Where frame `i` shows bit `b` of `i`: square blocks along the top left.
#[derive(Clone, Copy)]
struct Marker {
    bits: u32,
    origin: usize,
    pitch: usize,
    side: usize,
}

/// The layout recorder-capture's synthetic benchmark clip uses.
const BENCH_MARKER: Marker = Marker { bits: 16, origin: 16, pitch: 56, side: 48 };
const TEST_MARKER: Marker = Marker { bits: 8, origin: 8, pitch: 28, side: 24 };

const TEST_FPS: u32 = 30;
const TEST_FRAMES: u32 = 120;
const TEST_SIZE: (u32, u32) = (640, 360);

/// 4 s, 640x360, 30 fps, software H.264 with a key frame every 30 frames,
/// so requests cross several key frames.
fn write_test_clip(path: &Path) {
    let (width, height) = TEST_SIZE;
    let pack = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    unsafe {
        let sink = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, None).unwrap();
        let video_type = |subtype: &windows::core::GUID| {
            let media = MFCreateMediaType().unwrap();
            media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
            media.SetGUID(&MF_MT_SUBTYPE, subtype).unwrap();
            media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).unwrap();
            media.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height)).unwrap();
            media.SetUINT64(&MF_MT_FRAME_RATE, pack(TEST_FPS, 1)).unwrap();
            media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).unwrap();
            media
        };
        let output = video_type(&MFVideoFormat_H264);
        output.SetUINT32(&MF_MT_AVG_BITRATE, 2_000_000).unwrap();
        let stream = sink.AddStream(&output).unwrap();
        let input = video_type(&MFVideoFormat_RGB32);
        input.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4).unwrap();
        let mut params = None;
        MFCreateAttributes(&mut params, 1).unwrap();
        let params = params.unwrap();
        params.SetUINT32(&CODECAPI_AVEncMPVGOPSize, 30).unwrap();
        sink.SetInputMediaType(stream, &input, &params).unwrap();
        sink.BeginWriting().unwrap();
        let len = (width * height * 4) as usize;
        for frame in 0..TEST_FRAMES {
            let mut bgra = vec![0u8; len];
            for (i, pixel) in bgra.chunks_exact_mut(4).enumerate() {
                let (x, y) = ((i % width as usize) as u32, (i / width as usize) as u32);
                pixel.copy_from_slice(&[(x + frame * 4) as u8, (y + frame * 2) as u8, (frame * 2) as u8, 255]);
            }
            draw_marker(&mut bgra, width as usize, TEST_MARKER, frame);
            let buffer = MFCreateMemoryBuffer(len as u32).unwrap();
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None).unwrap();
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), data, len);
            buffer.Unlock().unwrap();
            buffer.SetCurrentLength(len as u32).unwrap();
            let sample = MFCreateSample().unwrap();
            sample.AddBuffer(&buffer).unwrap();
            sample.SetSampleTime(i64::from(frame) * 10_000_000 / i64::from(TEST_FPS)).unwrap();
            sample.SetSampleDuration(10_000_000 / i64::from(TEST_FPS)).unwrap();
            sink.WriteSample(stream, &sample).unwrap();
        }
        sink.Finalize().unwrap();
    }
}

fn draw_marker(bgra: &mut [u8], width: usize, marker: Marker, frame: u32) {
    for bit in 0..marker.bits as usize {
        let color = if frame >> bit & 1 == 1 { [255u8; 4] } else { [0, 0, 0, 255] };
        let x = marker.origin + bit * marker.pitch;
        for y in marker.origin..marker.origin + marker.side {
            bgra[(y * width + x) * 4..(y * width + x + marker.side) * 4]
                .chunks_exact_mut(4)
                .for_each(|p| p.copy_from_slice(&color));
        }
    }
}

/// Decoded PNG: width, height, tightly packed BGR rows.
fn decode_png(png: &[u8]) -> (u32, u32, Vec<u8>) {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap();
        let stream = factory.CreateStream().unwrap();
        stream.InitializeFromMemory(png).unwrap();
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .unwrap();
        let frame = decoder.GetFrame(0).unwrap();
        let converter = factory.CreateFormatConverter().unwrap();
        converter
            .Initialize(&frame, &GUID_WICPixelFormat24bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
            .unwrap();
        let (mut width, mut height) = (0, 0);
        converter.GetSize(&mut width, &mut height).unwrap();
        let mut bgr = vec![0u8; (width * height * 3) as usize];
        converter.CopyPixels(std::ptr::null(), width * 3, &mut bgr).unwrap();
        (width, height, bgr)
    }
}

/// The frame number a decoded frame shows; `source_width` maps the marker
/// geometry onto a downscaled frame.
fn shown_frame(png: &[u8], marker: Marker, source_width: u32) -> u32 {
    let (width, _, bgr) = decode_png(png);
    let scale = f64::from(width) / f64::from(source_width);
    let centre = |at: usize| ((at as f64 + marker.side as f64 / 2.0) * scale) as usize;
    (0..marker.bits).fold(0, |value, bit| {
        let (x, y) = (centre(marker.origin + bit as usize * marker.pitch), centre(marker.origin));
        let i = (y * width as usize + x) * 3;
        let luma = (u32::from(bgr[i]) + u32::from(bgr[i + 1]) + u32::from(bgr[i + 2])) / 3;
        value | (u32::from(luma > 128) << bit)
    })
}

/// The frame on screen at `ms` in a constant `fps` clip.
fn frame_at(ms: u64, fps: u32) -> u32 {
    (ms * u64::from(fps) / 1000) as u32
}

/// `(timestamp, is_key_frame)` of every compressed video sample, in order.
fn compressed_samples(path: &Path) -> Vec<(i64, bool)> {
    unsafe {
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None).unwrap();
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false).unwrap();
        reader.SetStreamSelection(VIDEO, true).unwrap();
        let mut samples = Vec::new();
        loop {
            let (mut flags, mut timestamp, mut sample) = (0u32, 0i64, None);
            reader.ReadSample(VIDEO, 0, None, Some(&mut flags), Some(&mut timestamp), Some(&mut sample)).unwrap();
            if let Some(sample) = sample {
                let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
                samples.push((timestamp, key));
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return samples;
            }
        }
    }
}

#[test]
fn every_requested_time_gets_the_frame_on_screen_whatever_the_order() {
    let _mf = Mf::start();
    let dir = TempDir::new("frames-order");
    let clip = dir.0.join("clip.mp4");
    write_test_clip(&clip);
    let keys = compressed_samples(&clip).iter().filter(|(_, key)| *key).count();
    assert!(keys >= 3, "the clip must have several key frames to cross, got {keys}");

    // Ascending close and far, exact frame boundaries, backwards, repeated,
    // and the last frame.
    let times = [0, 17, 50, 990, 1000, 1001, 1500, 1520, 1540, 1560, 3900, 200, 200, 3990, 2500, 2533, 2534, 1100];
    let frames = extract_frames(&clip, &times).unwrap();
    assert_eq!(frames.len(), times.len());
    let shown: Vec<u32> = frames.iter().map(|png| shown_frame(png, TEST_MARKER, TEST_SIZE.0)).collect();
    let expected: Vec<u32> = times.iter().map(|&t| frame_at(t, TEST_FPS)).collect();
    assert_eq!(shown, expected);
}

#[test]
fn a_batch_returns_the_same_png_bytes_as_one_request_per_time() {
    let _mf = Mf::start();
    let dir = TempDir::new("frames-batch");
    let clip = dir.0.join("clip.mp4");
    write_test_clip(&clip);

    // Every 4th frame, ascending (as dense `get_frames` ranges ask), a jump
    // back, a jump far ahead, the last frame and repeats: each must match a
    // fresh reader that seeks straight to it.
    let mut times: Vec<u64> = (0..TEST_FRAMES as u64).step_by(4).map(|f| f * 1000 / u64::from(TEST_FPS) + 5).collect();
    times.extend([700, 2900, 3960, 3999, 3999, 3970]);
    let batch = extract_frames(&clip, &times).unwrap();
    for (time, png) in times.iter().zip(&batch) {
        let single = extract_frames(&clip, &[*time]).unwrap();
        assert!(single[0] == *png, "frame at {time} ms differs from a fresh extraction");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), TEST_SIZE.0);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), TEST_SIZE.1);
    }
}

#[test]
fn a_time_past_the_last_frame_fails_like_a_fresh_request() {
    let _mf = Mf::start();
    let dir = TempDir::new("frames-end");
    let clip = dir.0.join("clip.mp4");
    write_test_clip(&clip);

    let fresh = extract_frames(&clip, &[4100]).unwrap_err();
    assert_eq!(extract_frames(&clip, &[3960, 4100]).unwrap_err(), fresh, "just after an earlier frame");
    assert_eq!(extract_frames(&clip, &[3999, 4100]).unwrap_err(), fresh, "just after the last frame");
}

#[test]
fn empty_duplicate_single_frame_and_missing_file_behave_cleanly() {
    let _mf = Mf::start();
    let dir = TempDir::new("frames-edge");
    let clip = dir.0.join("clip.mp4");
    write_test_clip(&clip);

    assert!(extract_frames(&clip, &[]).unwrap().is_empty());

    let single = extract_frames(&clip, &[500]).unwrap();
    let repeated = extract_frames(&clip, &[500, 500, 500]).unwrap();
    assert_eq!(repeated.len(), 3);
    assert!(repeated.iter().all(|png| png == &single[0]));
    assert_eq!(shown_frame(&single[0], TEST_MARKER, TEST_SIZE.0), frame_at(500, TEST_FPS));

    assert!(extract_frames(&dir.0.join("does-not-exist.mp4"), &[0]).is_err());
}

#[test]
fn jpeg_frames_are_valid_accurate_and_smaller_than_png() {
    let _mf = Mf::start();
    let dir = TempDir::new("frames-jpeg");
    let clip = dir.0.join("clip.mp4");
    write_test_clip(&clip);

    let times = [0, 500, 1_500, 2_500, 3_900, 500];
    let pngs = extract_frames_with_format(&clip, &times, FrameFormat::Png).unwrap();
    let default_pngs = extract_frames(&clip, &times).unwrap();
    assert_eq!(pngs, default_pngs, "extract_frames must stay identical to FrameFormat::Png");

    let jpegs = extract_frames_with_format(&clip, &times, FrameFormat::Jpeg).unwrap();
    assert_eq!(jpegs.len(), times.len());

    let expected: Vec<u32> = times.iter().map(|&t| frame_at(t, TEST_FPS)).collect();
    let shown: Vec<u32> = jpegs
        .iter()
        .map(|jpg| {
            assert!(jpg.starts_with(&[0xFF, 0xD8, 0xFF]), "missing JPEG SOI header");
            let (w, h, _) = decode_png(jpg);
            assert_eq!((w, h), TEST_SIZE);
            shown_frame(jpg, TEST_MARKER, TEST_SIZE.0)
        })
        .collect();
    assert_eq!(shown, expected);
    assert_eq!(jpegs[1], jpegs[5], "duplicate timestamps reuse identical JPEG bytes");

    let png_bytes: usize = pngs.iter().map(Vec::len).sum();
    let jpeg_bytes: usize = jpegs.iter().map(Vec::len).sum();
    eprintln!(
        "JPEG vs PNG ({} frames {}x{}): PNG={} bytes, JPEG={} bytes ({:.2}x smaller)",
        times.len(),
        TEST_SIZE.0,
        TEST_SIZE.1,
        png_bytes,
        jpeg_bytes,
        png_bytes as f64 / jpeg_bytes as f64
    );
    assert!(
        jpeg_bytes < png_bytes,
        "expected JPEG ({jpeg_bytes} bytes) to be smaller than PNG ({png_bytes} bytes)"
    );
}

fn spread(count: u64, duration_ms: u64) -> Vec<u64> {
    (0..count).map(|i| duration_ms * (2 * i + 1) / (2 * count)).collect()
}

/// FNV-1a over decoded pixels: equal digests mean equal output images even
/// if PNG encoder settings change the bytes.
fn pixel_digest(frames: &[Vec<u8>]) -> u64 {
    frames.iter().fold(0xcbf2_9ce4_8422_2325, |hash, png| {
        let (w, h, bgr) = decode_png(png);
        w.to_le_bytes().iter().chain(&h.to_le_bytes()).chain(&bgr).fold(hash, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        })
    })
}

/// Timing benchmark over recorder-capture's synthetic clip (see README).
/// Skipped unless `RECORDER_BENCH_CLIP` names that clip.
#[test]
#[ignore = "benchmark: needs RECORDER_BENCH_CLIP; run with --release --nocapture"]
fn benchmark_frame_extraction() {
    let Some(clip) = std::env::var_os("RECORDER_BENCH_CLIP").map(PathBuf::from) else {
        eprintln!("RECORDER_BENCH_CLIP is unset; skipping the benchmark");
        return;
    };
    let runs: usize = std::env::var("RECORDER_BENCH_RUNS").ok().and_then(|s| s.parse().ok()).unwrap_or(3);
    let _mf = Mf::start();
    let samples = compressed_samples(&clip);
    let keys: Vec<i64> = samples.iter().filter(|(_, key)| *key).map(|(t, _)| *t).collect();
    let duration_ms = (samples.last().unwrap().0 / 10_000) as u64 + 1;
    let max_gap = keys.windows(2).map(|w| w[1] - w[0]).max().unwrap_or(0) / 10_000;
    eprintln!(
        "clip: {} frames, {duration_ms} ms, {} key frames (largest gap {max_gap} ms), {} bytes",
        samples.len(),
        keys.len(),
        std::fs::metadata(&clip).unwrap().len()
    );
    let mid = duration_ms / 2;
    let scenarios: Vec<(&str, Vec<u64>)> = vec![
        ("1 frame, middle", vec![mid]),
        ("get_frames 8, whole clip", plan_frames(0, duration_ms, 8, duration_ms).unwrap()),
        ("get_frames 8, 10 s range", plan_frames(mid, mid + 10_000, 8, duration_ms).unwrap()),
        ("6 spread", spread(6, duration_ms)),
        ("12 spread", spread(12, duration_ms)),
        ("24 spread", spread(24, duration_ms)),
        ("dense 100 every 100 ms", (0..100).map(|i| mid - 5_000 + i * 100).collect()),
        ("dense 60 every 1 s", (0..60).map(|i| 10_000 + i * 1_000).collect()),
    ];
    for (name, times) in scenarios {
        let mut elapsed = Vec::with_capacity(runs);
        let mut frames = Vec::new();
        for _ in 0..runs {
            let started = Instant::now();
            frames = extract_frames(&clip, &times).unwrap();
            elapsed.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        elapsed.sort_by(f64::total_cmp);
        let shown: Vec<u32> = frames.iter().map(|png| shown_frame(png, BENCH_MARKER, 1920)).collect();
        let expected: Vec<u32> = times.iter().map(|&t| frame_at(t, 30)).collect();
        assert_eq!(shown, expected, "{name}: wrong frames");
        let bytes: usize = frames.iter().map(Vec::len).sum();
        assert!(frames.iter().all(|png| u32::from_be_bytes(png[16..20].try_into().unwrap()) == MAX_FRAME_WIDTH));
        eprintln!(
            "{name:<26} {:>3} frames  median {:>8.1} ms  min {:>8.1} ms  {:>6.1} ms/frame  {:>9} PNG bytes  pixels {:016x}",
            times.len(),
            elapsed[runs / 2],
            elapsed[0],
            elapsed[runs / 2] / times.len() as f64,
            bytes,
            pixel_digest(&frames)
        );
    }
}
