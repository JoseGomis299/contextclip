//! Platform-free interaction state for the recorder: region screenshots,
//! the frozen annotation canvas and a software rasteriser for its marks.
//!
//! Nothing here touches the recorder. The host passes in the composed frame
//! current at invocation, forwards pointer input, and renders from the state.

#![forbid(unsafe_code)]

pub mod annotation;
mod canvas;
mod geometry;
mod region;
mod render;

use std::time::Duration;

pub use canvas::{AnnotationSurface, Color, FrozenCanvas, Mark, Tool};
pub use geometry::{FramePoint, PixelRect, PreviewPoint, PreviewRect, Size};
pub use region::{ConfirmError, RegionCapture, RegionPicker};
pub use render::{
    HIGHLIGHTER_ALPHA, RgbaLayer, TRAIL_COLOR, TRAIL_LIFETIME, TRAIL_WIDTH, brush_covers, render_marks, render_trail,
};

/// A composed recording frame, as supplied by the recorder.
///
/// `image` is whatever handle the recorder uses for pixels. It must stay
/// unchanged while held here, so pass a copy or a reference the capture pool
/// will not recycle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposedFrame<F> {
    pub id: u64,
    /// Position in the recording, excluding pauses. Never derived here.
    pub media_time: Duration,
    /// Size of `image` in pixels.
    pub size: Size,
    pub image: F,
}
