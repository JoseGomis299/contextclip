//! Still frames from a recording's `video.mp4`: request planning here; the
//! Media Foundation decode and WIC encode live in `recorder-frames`, shared
//! with the desktop app's key-frame extraction.

use recorder_frames::similarity::{Fingerprint, NearDuplicateFilter};
use recorder_frames::{decode_frames, encode_jpeg};
use std::path::Path;

pub use recorder_frames::{FrameFormat, MAX_FRAME_WIDTH, extract_frames, extract_frames_with_format};

/// Most frames one `get_frames` call may return.
pub const MAX_FRAMES: u64 = 32;
pub(crate) const MAX_HIGH_FRAMES: u64 = 8;
pub(crate) const MAX_LOW_FRAME_WIDTH: u32 = 768;

pub(crate) fn sample_frames(
    video: &Path,
    sample_times: &[u64],
    format: FrameFormat,
) -> Result<(Vec<(u64, Vec<u8>)>, u32), String> {
    let compact = format == FrameFormat::Jpeg;
    let images = decode_frames(video, sample_times, &|image| {
        let fingerprint = Fingerprint::of(&image);
        let jpeg_input = compact.then(|| image.scaled_to_fit(MAX_LOW_FRAME_WIDTH, u32::MAX));
        (fingerprint, jpeg_input)
    })?;
    let mut duplicates = NearDuplicateFilter::default();
    let kept: Vec<_> = sample_times.iter().copied().zip(images)
        .filter_map(|(time, (fingerprint, image))| duplicates.keep(&fingerprint).then_some((time, image)))
        .collect();
    let frames = if compact {
        kept.into_iter()
            .map(|(time, image)| encode_jpeg(&image.expect("JPEG image retained by decoder"), 0.6).map(|bytes| (time, bytes)))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        // Use the shared PNG path; it also applies the existing 1280 px cap.
        let times: Vec<_> = kept.into_iter().map(|(time, _)| time).collect();
        let pngs = extract_frames_with_format(video, &times, format)?;
        times.into_iter().zip(pngs).collect()
    };
    Ok((frames, duplicates.dropped()))
}

/// Media times (ms) of `count` frames evenly spread over `[from_ms, to_ms)`:
/// the centre of each equal slice. The range must lie within `duration_ms`.
pub fn plan_frames(from_ms: u64, to_ms: u64, count: u64, duration_ms: u64) -> Result<Vec<u64>, String> {
    if !(1..=MAX_FRAMES).contains(&count) {
        return Err(format!("`count` must be from 1 to {MAX_FRAMES}"));
    }
    if to_ms <= from_ms {
        return Err("`to_ms` must be greater than `from_ms`".into());
    }
    if from_ms >= duration_ms {
        return Err(format!("`from_ms` {from_ms} is at or after the end of the recording ({duration_ms} ms)"));
    }
    if to_ms > duration_ms {
        return Err(format!("`to_ms` {to_ms} is after the end of the recording ({duration_ms} ms)"));
    }
    let span = u128::from(to_ms - from_ms);
    let count = u128::from(count);
    Ok((0..count)
        .map(|i| from_ms + (span * (2 * i + 1) / (2 * count)) as u64)
        .collect())
}
