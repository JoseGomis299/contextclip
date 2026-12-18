//! Key-moment selection, scene changes and the extraction pipeline (with a
//! fake frame backend and a real library in a temp folder).

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use recorder_app::keyframes::{
    FrameBackend, MAX_GAP_MS, MAX_KEYFRAMES, MIN_SPACING_MS, Moment, MomentInputs, extract_keyframes,
    scene_changes, scene_sample_times, select_moments,
};
use recorder_frames::Image;
use recorder_frames::similarity::Fingerprint;
use recorder_library::{
    Finalization, InputEvent, InputEventKind, InputLog, KeyframeReason, KeyframesState, KeyframesStatus, Library,
    MouseButtonKind, NewRecording, PixelRegion, RecordingId, Transcript, TranscriptSegment,
};
use KeyframeReason::*;

fn moment(at_ms: u64, reasons: &[KeyframeReason]) -> Moment {
    Moment { at_ms, reasons: reasons.to_vec() }
}

fn inputs(duration_ms: u64) -> MomentInputs {
    MomentInputs { duration_ms, ..MomentInputs::default() }
}

#[test]
fn without_events_the_start_end_and_evenly_spaced_gaps_are_chosen() {
    assert_eq!(select_moments(&inputs(0), 48), []);
    assert_eq!(
        select_moments(&inputs(35_000), 48),
        [
            moment(0, &[Gap]),
            moment(8_625, &[Gap]),
            moment(17_250, &[Gap]),
            moment(25_875, &[Gap]),
            moment(34_500, &[Gap]),
        ],
    );
    // A recording shorter than the spacing gets one frame.
    assert_eq!(select_moments(&inputs(1_000), 48), [moment(0, &[Gap])]);
}

#[test]
fn close_moments_merge_with_every_reason_at_the_most_important_time() {
    let mut input = inputs(20_000);
    input.clicks = vec![1_000];
    input.screenshots = vec![1_400];
    input.shortcuts = vec![2_000];
    assert_eq!(
        select_moments(&input, 48),
        [moment(1_400, &[Click, Shortcut, Screenshot]), moment(10_450, &[Gap]), moment(19_500, &[Gap])],
    );

    // Clicks and shortcuts are shown once the UI reacted; times past the
    // last frame are clamped to it.
    let mut input = inputs(20_000);
    input.clicks = vec![5_000];
    input.narration = vec![12_000];
    input.canvas = vec![8_000];
    input.scenes = vec![15_000];
    input.screenshots = vec![50_000];
    assert_eq!(
        select_moments(&input, 48),
        [
            moment(0, &[Gap]),
            moment(5_250, &[Click]),
            moment(8_000, &[Canvas]),
            moment(12_000, &[Narration]),
            moment(15_000, &[Scene]),
            moment(19_500, &[Screenshot]),
        ],
    );
}

#[test]
fn moments_stay_apart_and_long_gaps_are_filled() {
    let mut input = inputs(120_000);
    input.clicks = (0..20).map(|i| 30_000 + i * 300).collect();
    input.narration = vec![90_000];
    let moments = select_moments(&input, 48);
    let times: Vec<u64> = moments.iter().map(|m| m.at_ms).collect();
    assert!(times.windows(2).all(|w| w[1] > w[0]), "{times:?}");
    let mut edges = vec![0];
    edges.extend(&times);
    edges.push(119_500);
    assert!(edges.windows(2).all(|w| w[1] - w[0] <= MAX_GAP_MS), "{times:?}");
    let burst = moments.iter().filter(|m| m.reasons.contains(&Click)).count();
    assert!(burst <= (20 * 300 / MIN_SPACING_MS + 1) as usize, "{times:?}");
}

#[test]
fn a_busy_recording_is_capped_keeping_screenshots_and_whole_coverage() {
    let mut input = inputs(401_000);
    input.clicks = (0..200).map(|i| i * 2_000).collect();
    input.screenshots = vec![101_000];
    let moments = select_moments(&input, 48);
    assert_eq!(moments.len(), 48);
    assert!(moments.iter().any(|m| m.reasons.contains(&Screenshot)));
    let mut edges = vec![0];
    edges.extend(moments.iter().map(|m| m.at_ms));
    edges.push(400_500);
    let widest = edges.windows(2).map(|w| w[1] - w[0]).max().unwrap();
    assert!(widest <= 20_000, "coverage hole of {widest} ms");
    assert_eq!(select_moments(&input, MAX_KEYFRAMES).len(), MAX_KEYFRAMES);
}

#[test]
fn scene_samples_are_bounded_and_scene_changes_are_detected() {
    assert_eq!(scene_sample_times(0), Vec::<u64>::new());
    assert_eq!(scene_sample_times(3_000), [0, 1_000, 2_000]);
    let long = scene_sample_times(4 * 3_600_000);
    assert!(long.len() <= 1_801 && long.len() >= 1_700, "{}", long.len());

    let grey = Fingerprint::of(&Image::filled(64, 36, [128; 3]));
    let white = Fingerprint::of(&Image::filled(64, 36, [255; 3]));
    let samples = [(0, grey.clone()), (1_000, grey.clone()), (2_000, white.clone()), (3_000, white), (4_000, grey)];
    assert_eq!(scene_changes(&samples), [2_000, 4_000]);
}

/// Frames are grey until 10 s, white until 20 s, then grey again; every
/// call is recorded so the test can check what was decoded.
#[derive(Default)]
struct FakeFrames {
    fail: Option<String>,
    panic: bool,
    decoded: Mutex<Vec<u64>>,
}

fn color_at(ms: u64) -> [u8; 3] {
    if (10_000..20_000).contains(&ms) { [255; 3] } else { [128; 3] }
}

impl FrameBackend for FakeFrames {
    fn fingerprints(&self, _video: &Path, times_ms: &[u64]) -> Result<Vec<Fingerprint>, String> {
        Ok(times_ms.iter().map(|&t| Fingerprint::of(&Image::filled(64, 36, color_at(t)))).collect())
    }

    fn frames(&self, _video: &Path, times_ms: &[u64], max_width: u32) -> Result<Vec<Image>, String> {
        if self.panic {
            panic!("decoder bug");
        }
        if let Some(why) = &self.fail {
            return Err(why.clone());
        }
        self.decoded.lock().unwrap().extend_from_slice(times_ms);
        Ok(times_ms.iter().map(|&t| Image::filled(1920, 1080, color_at(t)).scaled_to_fit(max_width, u32::MAX)).collect())
    }

    fn encode_jpeg(&self, image: &Image, quality: f32) -> Result<Vec<u8>, String> {
        let mut jpeg = b"\xFF\xD8\xFF".to_vec();
        jpeg.extend(format!("{}x{} q{quality}", image.width, image.height).bytes());
        Ok(jpeg)
    }
}

fn recording(library: &Library) -> RecordingId {
    let id = library
        .create_recording(NewRecording { title: "t".into(), source: "Monitor 1".into(), audio: vec![] })
        .unwrap()
        .id();
    let png = b"\x89PNG\r\n\x1a\nx";
    let region = PixelRegion { x: 0, y: 0, width: 4, height: 4 };
    library.add_screenshot(id, Duration::from_millis(15_000), region, png).unwrap();
    library
        .write_events(id, &InputLog {
            events: vec![
                InputEvent { at_ms: 2_000, kind: InputEventKind::Click { button: MouseButtonKind::Left, x: 1, y: 1 } },
                InputEvent { at_ms: 2_300, kind: InputEventKind::Click { button: MouseButtonKind::Left, x: 1, y: 1 } },
                InputEvent { at_ms: 6_000, kind: InputEventKind::Key { label: "a".into(), is_chord: false } },
                InputEvent { at_ms: 25_000, kind: InputEventKind::Key { label: "Ctrl+S".into(), is_chord: true } },
            ],
        })
        .unwrap();
    library
        .finalize_with_keyframes(
            id,
            Finalization { duration: Duration::from_secs(30), encoder: "fake".into(), frames_written: 900, frames_dropped: 0 },
            Some(KeyframesStatus::pending()),
        )
        .unwrap();
    id
}

#[test]
fn extraction_writes_deduplicated_keyframes_and_overview_pages() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let id = recording(&library);
    library
        .write_transcript(id, &Transcript {
            language: None,
            segments: vec![TranscriptSegment {
                start_ms: 22_000,
                end_ms: 23_000,
                source: recorder_library::AudioSource::Microphone,
                text: "x".into(),
            }],
        })
        .unwrap();
    let backend = FakeFrames::default();
    let status = extract_keyframes(&backend, &library, id, &[12_000], None).unwrap();

    let index = library.keyframes(id).unwrap().unwrap();
    let kept: Vec<(u64, Vec<KeyframeReason>)> = index.frames.iter().map(|f| (f.media_time_ms, f.reasons.clone())).collect();
    // Selected: 0 gap, 2250 click (two merged), 10000 scene, 12000 canvas,
    // 15000 screenshot, 20000 scene, 22000 narration, 25250 shortcut, 29500 gap.
    // Grey/white/grey content keeps only the first frame of each run.
    assert_eq!(kept, [(0, vec![Gap]), (10_000, vec![Scene]), (20_000, vec![Scene])]);
    assert_eq!(index.dropped_near_duplicates, 6);
    assert_eq!(
        *backend.decoded.lock().unwrap(),
        [0, 2_250, 10_000, 12_000, 15_000, 20_000, 22_000, 25_250, 29_500],
    );
    assert!(index.frames.iter().all(|f| (f.width, f.height) == (768, 432)));
    assert_eq!(library.keyframe_jpeg(id, 1).unwrap(), b"\xFF\xD8\xFF768x432 q0.6");

    let overview = library.overview(id).unwrap().unwrap();
    assert_eq!(overview.pages.len(), 1);
    assert_eq!(overview.pages[0].keyframes, [1, 2, 3]);
    assert_eq!((overview.pages[0].from_ms, overview.pages[0].to_ms), (0, 30_000));
    let grid = library.overview_jpeg(id, 1).unwrap();
    assert!(grid.starts_with(b"\xFF\xD8\xFF1568x"), "{}", String::from_utf8_lossy(&grid));
    assert!(grid.ends_with(b" q0.7"));

    assert_eq!(status, KeyframesStatus { status: KeyframesState::Ready, count: 3, pages: 1, error: None });
    assert_eq!(library.get(id).unwrap().metadata.keyframes, Some(status));
}

#[test]
fn many_moments_make_several_chronological_pages() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let id = recording(&library);
    // Content changes with every second so nothing is a near duplicate.
    struct Alternating;
    impl FrameBackend for Alternating {
        fn fingerprints(&self, _: &Path, times: &[u64]) -> Result<Vec<Fingerprint>, String> {
            Ok(times.iter().map(|_| Fingerprint::of(&Image::filled(64, 36, [0; 3]))).collect())
        }
        fn frames(&self, _: &Path, times: &[u64], _: u32) -> Result<Vec<Image>, String> {
            Ok(times.iter().map(|&t| Image::filled(768, 432, [((t / 1_000) * 37 % 256) as u8; 3])).collect())
        }
        fn encode_jpeg(&self, _: &Image, _: f32) -> Result<Vec<u8>, String> {
            Ok(b"\xFF\xD8\xFF".to_vec())
        }
    }
    let canvas: Vec<u64> = (0..18).map(|i| i * 1_600).collect();
    let status = extract_keyframes(&Alternating, &library, id, &canvas, None).unwrap();
    let index = library.keyframes(id).unwrap().unwrap();
    let overview = library.overview(id).unwrap().unwrap();
    assert!(status.count > 16, "{status:?}");
    assert_eq!(status.pages as usize, (status.count as usize).div_ceil(16));
    assert_eq!(overview.pages[0].keyframes, (1..=16).collect::<Vec<u32>>());
    assert_eq!(overview.pages[0].from_ms, 0);
    assert_eq!(overview.pages[0].to_ms, index.frames[16].media_time_ms);
    assert_eq!(overview.pages[1].from_ms, index.frames[16].media_time_ms);
    assert_eq!(overview.pages.last().unwrap().to_ms, 30_000);
    let times: Vec<u64> = index.frames.iter().map(|f| f.media_time_ms).collect();
    assert!(times.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn a_backend_failure_is_returned_and_writes_no_keyframes() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let id = recording(&library);
    let backend = FakeFrames { fail: Some("no decoder".into()), ..FakeFrames::default() };
    assert_eq!(extract_keyframes(&backend, &library, id, &[], None), Err("no decoder".to_string()));
    assert_eq!(library.keyframes(id).unwrap(), None);
    assert_eq!(library.get(id).unwrap().metadata.keyframes, Some(KeyframesStatus::pending()));
}

/// Real Media Foundation decode and WIC encode through `MediaFoundationFrames`
/// on a synthetic H.264 clip: grey for 2 s, white for 2 s, grey for 2 s.
#[cfg(windows)]
#[test]
fn real_decode_writes_jpeg_keyframes_and_a_grid_for_each_scene() {
    use recorder_app::keyframes::MediaFoundationFrames;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows::core::HSTRING;

    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let package = library
        .create_recording(NewRecording { title: "t".into(), source: "Monitor 1".into(), audio: vec![] })
        .unwrap();
    let (width, height, fps, frames) = (640u32, 360u32, 10u32, 60u32);
    let pack = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    unsafe {
        let com = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        let sink = MFCreateSinkWriterFromURL(&HSTRING::from(package.video().as_os_str()), None, None).unwrap();
        let video_type = |subtype: &windows::core::GUID| {
            let media = MFCreateMediaType().unwrap();
            media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
            media.SetGUID(&MF_MT_SUBTYPE, subtype).unwrap();
            media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).unwrap();
            media.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height)).unwrap();
            media.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).unwrap();
            media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).unwrap();
            media
        };
        let output = video_type(&MFVideoFormat_H264);
        output.SetUINT32(&MF_MT_AVG_BITRATE, 1_000_000).unwrap();
        let stream = sink.AddStream(&output).unwrap();
        let input = video_type(&MFVideoFormat_RGB32);
        input.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4).unwrap();
        let mut params = None;
        MFCreateAttributes(&mut params, 1).unwrap();
        let params = params.unwrap();
        params.SetUINT32(&CODECAPI_AVEncMPVGOPSize, fps).unwrap();
        sink.SetInputMediaType(stream, &input, &params).unwrap();
        sink.BeginWriting().unwrap();
        let len = (width * height * 4) as usize;
        for frame in 0..frames {
            let level = if (2 * fps..4 * fps).contains(&frame) { 240 } else { 90 };
            let bgra = [level, level, level, 255].repeat(len / 4);
            let buffer = MFCreateMemoryBuffer(len as u32).unwrap();
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None).unwrap();
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), data, len);
            buffer.Unlock().unwrap();
            buffer.SetCurrentLength(len as u32).unwrap();
            let sample = MFCreateSample().unwrap();
            sample.AddBuffer(&buffer).unwrap();
            sample.SetSampleTime(i64::from(frame) * 10_000_000 / i64::from(fps)).unwrap();
            sample.SetSampleDuration(10_000_000 / i64::from(fps)).unwrap();
            sink.WriteSample(stream, &sample).unwrap();
        }
        sink.Finalize().unwrap();
        drop(sink);
        let _ = MFShutdown();
        if com.is_ok() {
            CoUninitialize();
        }
    }
    let id = package.id();
    library
        .finalize_with_keyframes(
            id,
            Finalization { duration: Duration::from_secs(6), encoder: "test".into(), frames_written: 60, frames_dropped: 0 },
            Some(KeyframesStatus::pending()),
        )
        .unwrap();

    let status = extract_keyframes(&MediaFoundationFrames, &library, id, &[], None).unwrap();
    let index = library.keyframes(id).unwrap().unwrap();
    let times: Vec<u64> = index.frames.iter().map(|f| f.media_time_ms).collect();
    assert_eq!(times, [0, 2_000, 4_000], "one frame per scene: {index:?}");
    assert_eq!(index.frames[1].reasons, [Scene]);
    assert!(index.frames.iter().all(|f| (f.width, f.height) == (640, 360)), "never upscaled");
    for number in 1..=3 {
        assert!(library.keyframe_jpeg(id, number).unwrap().starts_with(b"\xFF\xD8\xFF"));
    }
    assert!(library.overview_jpeg(id, 1).unwrap().starts_with(b"\xFF\xD8\xFF"));
    assert_eq!((status.count, status.pages), (3, 1));
}
