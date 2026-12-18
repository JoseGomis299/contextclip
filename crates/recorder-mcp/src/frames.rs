//! Still frames from a recording's `video.mp4`: request planning here; the
//! Media Foundation decode and WIC encode live in `recorder-frames`, shared
//! with the desktop app's key-frame extraction.

pub use recorder_frames::{FrameFormat, MAX_FRAME_WIDTH, extract_frames, extract_frames_with_format};

/// Most frames one `get_frames` call may return.
pub const MAX_FRAMES: u64 = 8;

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
