/// A non-empty size in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    width: u32,
    height: u32,
}

impl Size {
    /// Returns `None` if either side is zero.
    pub fn new(width: u32, height: u32) -> Option<Self> {
        (width > 0 && height > 0).then_some(Self { width, height })
    }

    pub fn width(self) -> u32 {
        self.width
    }

    pub fn height(self) -> u32 {
        self.height
    }
}

/// The preview pixel under the pointer, in the same coordinates as [`PreviewRect`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewPoint {
    pub x: i32,
    pub y: i32,
}

/// A pixel of the composed frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FramePoint {
    pub x: u32,
    pub y: u32,
}

/// A non-empty region of the composed frame, in its pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Where the whole composed frame is drawn in the preview, excluding any
/// letterbox bars.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewRect {
    x: i32,
    y: i32,
    size: Size,
}

impl PreviewRect {
    pub fn new(x: i32, y: i32, size: Size) -> Self {
        Self { x, y, size }
    }

    pub(crate) fn contains(self, point: PreviewPoint) -> bool {
        let inside = |point: i32, origin: i32, length: u32| {
            (0..i64::from(length)).contains(&(i64::from(point) - i64::from(origin)))
        };
        inside(point.x, self.x, self.size.width) && inside(point.y, self.y, self.size.height)
    }

    /// Maps a point to the nearest frame pixel, clamping to the frame.
    pub(crate) fn map_point(self, point: PreviewPoint, frame: Size) -> FramePoint {
        FramePoint {
            x: map_position(point.x, self.x, self.size.width, frame.width),
            y: map_position(point.y, self.y, self.size.height, frame.height),
        }
    }

    /// Maps a drag to every frame pixel it touches, clamped to the frame.
    /// Both end pixels are included. Returns `None` if the drag did not move
    /// on both axes or lies entirely outside the frame.
    pub(crate) fn map_drag(
        self,
        from: PreviewPoint,
        to: PreviewPoint,
        frame: Size,
    ) -> Option<PixelRect> {
        let (x, width) = map_span(from.x, to.x, self.x, self.size.width, frame.width)?;
        let (y, height) = map_span(from.y, to.y, self.y, self.size.height, frame.height)?;
        Some(PixelRect { x, y, width, height })
    }
}

/// Maps the centre of a preview pixel along one axis.
fn map_position(point: i32, origin: i32, shown: u32, frame: u32) -> u32 {
    let offset = (i64::from(point) - i64::from(origin)).clamp(0, i64::from(shown) - 1);
    ((2 * offset as u128 + 1) * u128::from(frame) / (2 * u128::from(shown))) as u32
}

/// Maps a span along one axis to its frame start and length.
fn map_span(from: i32, to: i32, origin: i32, shown: u32, frame: u32) -> Option<(u32, u32)> {
    if from == to {
        return None;
    }
    let edge = |point: i64| (point - i64::from(origin)).clamp(0, i64::from(shown)) as u64;
    let start = edge(i64::from(from.min(to)));
    let end = edge(i64::from(from.max(to)) + 1);
    if start == end {
        return None;
    }
    // Round outwards. Products of two u32 values cannot overflow u64.
    let start = (start * u64::from(frame) / u64::from(shown)) as u32;
    let end = (end * u64::from(frame)).div_ceil(u64::from(shown)) as u32;
    Some((start, end - start))
}
