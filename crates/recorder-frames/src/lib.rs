//! Frames of a recording's `video.mp4`, shared by the desktop app (key frames
//! and overview grids at processing time) and the MCP server (`get_frames`).
//!
//! Decoding and encoding use Media Foundation and WIC on Windows and `ffmpeg`
//! subprocesses elsewhere; image scaling, near-duplicate comparison and grid
//! composition are platform-free.

#[cfg(windows)]
mod decode;
#[cfg(any(not(windows), test))]
mod ffmpeg;
pub mod grid;
mod image;
pub mod similarity;

pub use image::Image;

use std::path::Path;

/// Wider frames are scaled down (aspect kept) to bound image size.
pub const MAX_FRAME_WIDTH: u32 = 1280;

/// Output image format for extracted frames.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FrameFormat {
    #[default]
    Png,
    Jpeg,
}

impl FrameFormat {
    /// MIME type reported in MCP `image` content blocks.
    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }
}

/// One PNG per requested media time, in order.
pub fn extract_frames(video: &Path, times_ms: &[u64]) -> Result<Vec<Vec<u8>>, String> {
    extract_frames_with_format(video, times_ms, FrameFormat::Png)
}

/// One encoded frame (PNG or JPEG, at most [`MAX_FRAME_WIDTH`] wide) per
/// requested media time, in order.
pub fn extract_frames_with_format(
    video: &Path,
    times_ms: &[u64],
    format: FrameFormat,
) -> Result<Vec<Vec<u8>>, String> {
    #[cfg(windows)]
    {
        if times_ms.is_empty() {
            return Ok(Vec::new());
        }
        decode::extract(video, times_ms, format).map_err(|e| format!("frame extraction failed: {e}"))
    }
    #[cfg(not(windows))]
    {
        if times_ms.is_empty() {
            return Ok(Vec::new());
        }
        ffmpeg::extract(video, times_ms, format).map_err(|e| format!("frame extraction failed: {e}"))
    }
}

/// `map` of each frame on screen at the requested media times, decoded at
/// full resolution, in request order. `map` may run on worker threads; use
/// it to keep only what you need (a scaled copy, a fingerprint).
pub fn decode_frames<T: Clone + Send>(
    video: &Path,
    times_ms: &[u64],
    map: &(dyn Fn(Image) -> T + Sync),
) -> Result<Vec<T>, String> {
    #[cfg(windows)]
    {
        if times_ms.is_empty() {
            return Ok(Vec::new());
        }
        decode::decode(video, times_ms, map).map_err(|e| format!("frame extraction failed: {e}"))
    }
    #[cfg(not(windows))]
    {
        if times_ms.is_empty() {
            return Ok(Vec::new());
        }
        ffmpeg::decode(video, times_ms, map).map_err(|e| format!("frame extraction failed: {e}"))
    }
}

/// JPEG of `image` at its own size; `quality` is WIC's 0.0..=1.0 scale.
pub fn encode_jpeg(image: &Image, quality: f32) -> Result<Vec<u8>, String> {
    #[cfg(windows)]
    {
        decode::encode_jpeg(image, quality).map_err(|e| format!("JPEG encoding failed: {e}"))
    }
    #[cfg(not(windows))]
    {
        ffmpeg::encode_jpeg(image, quality).map_err(|e| format!("JPEG encoding failed: {e}"))
    }
}
