//! Key frames and overview grids written into a recording's folder after
//! Stop, alongside the final Whisper pass.
//!
//! Key moments come from clicks and shortcuts in `events.json`, narration
//! segment starts, screenshots, frozen-canvas changes and scene changes
//! found by comparing frames sampled once a second. Scene scanning overlaps
//! Whisper; final selection waits for any running transcription. Close moments merge,
//! long gaps are filled, and the total is capped keeping coverage. A frame
//! nearly identical to the previous kept one is dropped. Selection and
//! comparison are pure; decoding and encoding sit behind [`FrameBackend`].

use std::cmp::Reverse;
use std::path::Path;
use std::sync::mpsc::Receiver;

use recorder_frames::grid::{self, GridLayout, TILES_PER_GRID};
use recorder_frames::similarity::{Fingerprint, NearDuplicateFilter};
use recorder_frames::Image;
use recorder_library::{
    InputEventKind, KeyframeReason, KeyframesStatus, Library, NewKeyframe, NewKeyframes, NewOverviewPage,
    RecordingId,
};

/// Most key frames per recording: 6 overview pages. Enough for a dense
/// 10-minute recording (a frame every ~6 s); finer detail is what on-demand
/// `get_frames` is for, and the bound keeps extraction to seconds.
pub const MAX_KEYFRAMES: usize = 96;
/// Moments closer than this merge into one key frame.
pub const MIN_SPACING_MS: u64 = 1_500;
/// Longer stretches without a moment get evenly spaced `gap` frames.
pub const MAX_GAP_MS: u64 = 10_000;
/// Clicks and shortcuts are shown this long after the input, once the UI reacted.
pub const EVENT_SETTLE_MS: u64 = 250;
/// The last frame chosen is this far before the recording's end.
pub const END_MARGIN_MS: u64 = 500;
/// Scene changes compare frames this far apart (one key frame interval).
pub const SCENE_SAMPLE_MS: u64 = 1_000;
/// Long recordings sample less often so the scene pass stays bounded.
pub const MAX_SCENE_SAMPLES: u64 = 1_800;
/// Key frames are JPEG, at most this wide, at this WIC quality (S16: low by default).
pub const KEYFRAME_WIDTH: u32 = 768;
pub const KEYFRAME_QUALITY: f32 = 0.6;
/// Grid tiles are 5x smaller than the screen; a little more quality keeps their text legible.
pub const GRID_QUALITY: f32 = 0.7;
/// Key frames decoded per call, bounding memory to a page of full frames.
const DECODE_BATCH: usize = TILES_PER_GRID;

/// Decodes and encodes frames of a recording's `video.mp4`.
pub trait FrameBackend: Send + Sync + 'static {
    /// Fingerprints of the frames on screen at `times_ms`, in order.
    fn fingerprints(&self, video: &Path, times_ms: &[u64]) -> Result<Vec<Fingerprint>, String>;
    /// The frames on screen at `times_ms`, at most `max_width` wide, in order.
    fn frames(&self, video: &Path, times_ms: &[u64], max_width: u32) -> Result<Vec<Image>, String>;
    /// JPEG of `image` at its own size (`quality` 0.0..=1.0).
    fn encode_jpeg(&self, image: &Image, quality: f32) -> Result<Vec<u8>, String>;
}

/// Media Foundation decode and WIC encode through `recorder-frames`.
pub struct MediaFoundationFrames;

impl FrameBackend for MediaFoundationFrames {
    fn fingerprints(&self, video: &Path, times_ms: &[u64]) -> Result<Vec<Fingerprint>, String> {
        recorder_frames::decode_frames(video, times_ms, &|image| Fingerprint::of(&image))
    }

    fn frames(&self, video: &Path, times_ms: &[u64], max_width: u32) -> Result<Vec<Image>, String> {
        recorder_frames::decode_frames(video, times_ms, &|image| image.scaled_to_fit(max_width, u32::MAX))
    }

    fn encode_jpeg(&self, image: &Image, quality: f32) -> Result<Vec<u8>, String> {
        recorder_frames::encode_jpeg(image, quality)
    }
}

/// Media times (ms) of the candidate moments of one recording.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MomentInputs {
    pub duration_ms: u64,
    pub clicks: Vec<u64>,
    /// Key chords (shortcuts), not plain typing.
    pub shortcuts: Vec<u64>,
    pub narration: Vec<u64>,
    pub screenshots: Vec<u64>,
    pub canvas: Vec<u64>,
    pub scenes: Vec<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Moment {
    pub at_ms: u64,
    /// Every reason merged into this moment, in [`KeyframeReason`] order.
    pub reasons: Vec<KeyframeReason>,
}

/// How much a reason is worth keeping when the total is capped.
fn weight(reason: KeyframeReason) -> u64 {
    match reason {
        KeyframeReason::Screenshot => 6,
        KeyframeReason::Canvas => 4,
        KeyframeReason::Click | KeyframeReason::Shortcut => 3,
        KeyframeReason::Narration | KeyframeReason::Scene => 2,
        KeyframeReason::Gap => 1,
    }
}

fn moment_weight(moment: &Moment) -> u64 {
    moment.reasons.iter().map(|&reason| weight(reason)).max().unwrap_or(1)
}

/// The last media time a key frame is taken at.
pub fn last_frame_ms(duration_ms: u64) -> u64 {
    duration_ms.saturating_sub(END_MARGIN_MS)
}

/// Chronological key moments, at most `cap`:
/// 1. every input becomes a candidate (clicks and shortcuts
///    [`EVENT_SETTLE_MS`] later), clamped to the last frame;
/// 2. candidates within [`MIN_SPACING_MS`] of a group's first one merge,
///    at the time of the most important reason;
/// 3. the start and the end get a `gap` moment when nothing is near them,
///    and stretches longer than [`MAX_GAP_MS`] get evenly spaced ones;
/// 4. over `cap`, the moment whose removal leaves the smallest hole
///    (weighted by its most important reason) goes first, so screenshots
///    and coverage of the whole recording survive.
pub fn select_moments(inputs: &MomentInputs, cap: usize) -> Vec<Moment> {
    if inputs.duration_ms == 0 || cap == 0 {
        return Vec::new();
    }
    let end = last_frame_ms(inputs.duration_ms);
    let mut candidates = Vec::new();
    for (times, offset, reason) in [
        (&inputs.clicks, EVENT_SETTLE_MS, KeyframeReason::Click),
        (&inputs.shortcuts, EVENT_SETTLE_MS, KeyframeReason::Shortcut),
        (&inputs.narration, 0, KeyframeReason::Narration),
        (&inputs.screenshots, 0, KeyframeReason::Screenshot),
        (&inputs.canvas, 0, KeyframeReason::Canvas),
        (&inputs.scenes, 0, KeyframeReason::Scene),
    ] {
        candidates.extend(times.iter().map(|&t| (t.saturating_add(offset).min(end), reason)));
    }
    candidates.sort_by_key(|&(at, reason)| (at, Reverse(weight(reason))));

    let mut moments: Vec<Moment> = Vec::new();
    let mut group_start = 0;
    for (at, reason) in candidates {
        match moments.last_mut() {
            Some(last) if at - group_start < MIN_SPACING_MS => {
                if weight(reason) > moment_weight(last) {
                    last.at_ms = at;
                }
                if !last.reasons.contains(&reason) {
                    last.reasons.push(reason);
                }
            }
            _ => {
                group_start = at;
                moments.push(Moment { at_ms: at, reasons: vec![reason] });
            }
        }
    }
    for moment in &mut moments {
        moment.reasons.sort_unstable();
    }

    let gap = |at_ms| Moment { at_ms, reasons: vec![KeyframeReason::Gap] };
    if moments.first().is_none_or(|first| first.at_ms >= MIN_SPACING_MS) {
        moments.insert(0, gap(0));
    }
    if moments.last().is_some_and(|last| last.at_ms + MIN_SPACING_MS <= end) {
        moments.push(gap(end));
    }
    let mut filled: Vec<Moment> = Vec::with_capacity(moments.len());
    for moment in moments {
        if let Some(previous) = filled.last().map(|m| m.at_ms) {
            let span = moment.at_ms - previous;
            if span > MAX_GAP_MS {
                let extra = span.div_ceil(MAX_GAP_MS) - 1;
                filled.extend((1..=extra).map(|k| gap(previous + span * k / (extra + 1))));
            }
        }
        filled.push(moment);
    }

    while filled.len() > cap {
        let hole = |i: usize| {
            let before = if i == 0 { 0 } else { filled[i - 1].at_ms };
            let after = filled.get(i + 1).map_or(end, |m| m.at_ms);
            (after - before) * moment_weight(&filled[i])
        };
        let drop = (0..filled.len()).min_by_key(|&i| hole(i)).expect("over cap means non-empty");
        filled.remove(drop);
    }
    filled
}

/// Media times sampled for scene changes: every [`SCENE_SAMPLE_MS`] (less
/// often past [`MAX_SCENE_SAMPLES`] samples) up to the last frame.
pub fn scene_sample_times(duration_ms: u64) -> Vec<u64> {
    if duration_ms == 0 {
        return Vec::new();
    }
    let end = last_frame_ms(duration_ms);
    let step = SCENE_SAMPLE_MS.max(end.div_ceil(MAX_SCENE_SAMPLES));
    (0..=end).step_by(step as usize).collect()
}

/// Times of samples that look like a new scene compared with the one before.
pub fn scene_changes(samples: &[(u64, Fingerprint)]) -> Vec<u64> {
    samples
        .windows(2)
        .filter(|pair| pair[0].1.is_scene_change(&pair[1].1))
        .map(|pair| pair[1].0)
        .collect()
}

/// Selects, decodes, deduplicates and writes the key frames and overview
/// pages of finalized recording `id`; `canvas_ms` are the frozen-canvas
/// changes the app saw while recording. If there is a transcription worker,
/// waits for it after scanning scenes. Marks `metadata.json` ready.
pub fn extract_keyframes(
    backend: &dyn FrameBackend,
    library: &Library,
    id: RecordingId,
    canvas_ms: &[u64],
    transcription_finished: Option<Receiver<()>>,
) -> Result<KeyframesStatus, String> {
    let details = library.get(id).map_err(|e| e.to_string())?;
    let duration_ms = details.metadata.duration_ms.unwrap_or(0);
    let video = details.video.as_path();

    let samples = scene_sample_times(duration_ms);
    let fingerprints = backend.fingerprints(video, &samples)?;
    let scenes = scene_changes(&samples.into_iter().zip(fingerprints).collect::<Vec<_>>());

    // Events and the transcript are hints: an unreadable file only loses its moments.
    let events = library.events(id).ok().flatten().unwrap_or_default().events;
    let mut inputs = MomentInputs { duration_ms, scenes, canvas: canvas_ms.to_vec(), ..MomentInputs::default() };
    for event in events {
        match event.kind {
            InputEventKind::Click { .. } => inputs.clicks.push(event.at_ms),
            InputEventKind::Key { is_chord: true, .. } => inputs.shortcuts.push(event.at_ms),
            InputEventKind::Key { .. } => {}
        }
    }
    inputs.screenshots = details.screenshots.iter().map(|shot| shot.media_time_ms).collect();

    if let Some(finished) = transcription_finished {
        // A dropped sender also releases extraction if the worker could not start or unwound.
        let _ = finished.recv();
    }
    if let Some(transcript) = library.transcript(id).ok().flatten() {
        inputs.narration = transcript.segments.iter().map(|segment| segment.start_ms).collect();
    }
    let moments = select_moments(&inputs, MAX_KEYFRAMES);

    let mut filter = NearDuplicateFilter::default();
    let mut frames = Vec::new();
    let mut tiles = Vec::new();
    for batch in moments.chunks(DECODE_BATCH) {
        let times: Vec<u64> = batch.iter().map(|moment| moment.at_ms).collect();
        let images = backend.frames(video, &times, KEYFRAME_WIDTH)?;
        if images.len() != times.len() {
            return Err(format!("{} frames decoded for {} times", images.len(), times.len()));
        }
        for (moment, image) in batch.iter().zip(images) {
            if !filter.keep(&Fingerprint::of(&image)) {
                continue;
            }
            let jpeg = backend.encode_jpeg(&image, KEYFRAME_QUALITY)?;
            let layout = GridLayout::new(TILES_PER_GRID, image.width, image.height);
            tiles.push((image.scaled_to_fit(layout.tile_width, layout.tile_height), moment.at_ms));
            frames.push(NewKeyframe {
                media_time_ms: moment.at_ms,
                reasons: moment.reasons.clone(),
                width: image.width,
                height: image.height,
                jpeg,
            });
        }
    }

    let mut pages = Vec::new();
    let chunks: Vec<_> = tiles.chunks(TILES_PER_GRID).collect();
    for (index, chunk) in chunks.iter().enumerate() {
        let first = (index * TILES_PER_GRID) as u32 + 1;
        let grid = grid::compose(chunk).expect("chunks are never empty");
        pages.push(NewOverviewPage {
            keyframes: (first..first + chunk.len() as u32).collect(),
            from_ms: if index == 0 { 0 } else { chunk[0].1 },
            to_ms: chunks.get(index + 1).map_or(duration_ms, |next| next[0].1),
            jpeg: backend.encode_jpeg(&grid, GRID_QUALITY)?,
        });
    }
    let new = NewKeyframes { frames, dropped_near_duplicates: filter.dropped(), pages };
    library.write_keyframes(id, &new).map_err(|e| e.to_string())
}
