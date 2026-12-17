//! Screen pixels to recorded-frame pixels for the source being recorded.
//!
//! Overlay windows (trail, canvas, region picker) are placed exactly over the
//! source's on-screen bounds, so window, non-primary monitor and primary
//! monitor targets all map the same way: subtract the source origin, then
//! scale bounds to frame size (nearest pixel, floor).

use recorder_interaction::{FramePoint, Size};

use crate::sources::ScreenRect;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceMapping {
    bounds: ScreenRect,
    frame: Size,
}

impl SourceMapping {
    pub fn new(bounds: ScreenRect, frame: Size) -> Self {
        Self { bounds, frame }
    }

    pub fn bounds(&self) -> ScreenRect {
        self.bounds
    }

    pub fn frame(&self) -> Size {
        self.frame
    }

    /// Size of the overlay windows: the source's on-screen size.
    pub fn window_size(&self) -> Size {
        Size::new(self.bounds.width.max(1), self.bounds.height.max(1)).expect("non-zero")
    }

    /// The overlay-window pixel under a screen pixel, if it is on the source.
    pub fn to_window(&self, x: i32, y: i32) -> Option<(u32, u32)> {
        self.bounds.contains(x, y).then(|| ((x - self.bounds.x) as u32, (y - self.bounds.y) as u32))
    }

    /// The frame pixel under a screen pixel, if it is on the source.
    pub fn to_frame(&self, x: i32, y: i32) -> Option<FramePoint> {
        let (wx, wy) = self.to_window(x, y)?;
        let scale = |v: u32, from: u32, to: u32| (u64::from(v) * u64::from(to) / u64::from(from)) as u32;
        Some(FramePoint {
            x: scale(wx, self.bounds.width, self.frame.width()),
            y: scale(wy, self.bounds.height, self.frame.height()),
        })
    }
}

/// Picks a window's on-screen bounds: the candidate whose size equals the
/// captured frame (window rectangles may or may not include invisible resize
/// borders), else the first candidate.
pub fn choose_window_bounds(frame: Size, candidates: &[ScreenRect]) -> Option<ScreenRect> {
    candidates
        .iter()
        .find(|rect| rect.width == frame.width() && rect.height == frame.height())
        .or(candidates.first())
        .copied()
}
