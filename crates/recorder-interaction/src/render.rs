//! Software rasteriser for canvas marks and the cursor trail.
//!
//! Layers are transparent where nothing is drawn, so the recorder can blend
//! them over the composed frame. Edges are hard: every pixel is either fully
//! covered or untouched, which keeps erasing exact.

use std::time::Duration;

use crate::{Color, FramePoint, Mark, PixelRect, Size};

/// Straight-alpha RGBA8 pixels, row-major, `width * 4` bytes per row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaLayer {
    size: Size,
    pixels: Vec<u8>,
}

impl RgbaLayer {
    /// A fully transparent layer.
    pub fn new(size: Size) -> Self {
        let len = size.width() as usize * size.height() as usize * 4;
        Self { size, pixels: vec![0; len] }
    }

    /// Wraps existing pixels; `None` unless there are exactly four bytes per pixel.
    pub fn from_pixels(size: Size, pixels: Vec<u8>) -> Option<Self> {
        (pixels.len() == size.width() as usize * size.height() as usize * 4).then_some(Self { size, pixels })
    }

    pub fn size(&self) -> Size {
        self.size
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub fn into_pixels(self) -> Vec<u8> {
        self.pixels
    }

    /// The RGBA value at a pixel, `None` outside the layer.
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        let index = self.index(x, y)?;
        let mut rgba = [0; 4];
        rgba.copy_from_slice(&self.pixels[index..index + 4]);
        Some(rgba)
    }

    fn index(&self, x: u32, y: u32) -> Option<usize> {
        (x < self.size.width() && y < self.size.height())
            .then(|| (y as usize * self.size.width() as usize + x as usize) * 4)
    }

    /// Calls `paint` for every pixel whose centre lies within `radius` of the
    /// segment `a`–`b`. Coordinates are pixel centres; the box is clipped.
    fn capsule(&mut self, a: Vec2, b: Vec2, radius: f64, mut paint: impl FnMut(&mut [u8], f64)) -> Option<PixelRect> {
        let (ab_x, ab_y) = (b.0 - a.0, b.1 - a.1);
        let len2 = ab_x * ab_x + ab_y * ab_y;
        let bounds = (a.0.min(b.0) - radius, a.1.min(b.1) - radius, a.0.max(b.0) + radius, a.1.max(b.1) + radius);
        let visit = |pixel: &mut [u8], p: Vec2| {
            #[cfg(test)]
            tests::CAPSULE_CANDIDATES.with(|count| count.set(count.get() + 1));
            let t = if len2 == 0.0 { 0.0 } else { (((p.0 - a.0) * ab_x + (p.1 - a.1) * ab_y) / len2).clamp(0.0, 1.0) };
            let (dx, dy) = (p.0 - (a.0 + t * ab_x), p.1 - (a.1 + t * ab_y));
            if dx * dx + dy * dy <= radius * radius {
                paint(pixel, t);
            }
        };
        // Short or nearly axis-aligned moves already have a tight box.
        let min_span = (8.0 * radius).max(16.0);
        if ab_x.abs() <= min_span || ab_y.abs() <= min_span {
            return self.for_each_in(bounds, |_, x0, x1| (x0, x1), visit);
        }
        // A covered pixel is within radius on both axes of some point on AB.
        // Projecting that point to this row shifts x by at most radius * |dx/dy|,
        // even at the clamped end caps. Subpixel slack covers f64 rounding at u32 coordinates.
        let inv_dy = ab_y.recip();
        let half_span = (radius + 1.0 / 1024.0) * (1.0 + (ab_x * inv_dy).abs());
        self.for_each_in(bounds, |y, x0, x1| {
            let center = a.0 + ((y - a.1) * inv_dy).clamp(0.0, 1.0) * ab_x;
            let first = (center - half_span).floor().max(f64::from(x0)) as u32;
            let last = (center + half_span).ceil().min(f64::from(x1)) as u32;
            (first, last)
        }, visit)
    }

    /// Calls `paint` for every pixel whose centre lies inside the triangle.
    fn triangle(&mut self, [p0, p1, p2]: [Vec2; 3], mut paint: impl FnMut(&mut [u8])) -> Option<PixelRect> {
        let edge = |a: Vec2, b: Vec2, p: Vec2| (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0);
        let area = edge(p0, p1, p2);
        if area == 0.0 {
            return None;
        }
        let bounds = (
            p0.0.min(p1.0).min(p2.0),
            p0.1.min(p1.1).min(p2.1),
            p0.0.max(p1.0).max(p2.0),
            p0.1.max(p1.1).max(p2.1),
        );
        // Inclusive edges, whichever way the triangle winds.
        let inside = |p| [edge(p0, p1, p), edge(p1, p2, p), edge(p2, p0, p)].iter().all(|w| w * area.signum() >= -1e-9);
        self.for_each_in(bounds, |_, x0, x1| (x0, x1), |pixel, p| {
            if inside(p) {
                paint(pixel);
            }
        })
    }

    fn for_each_in(
        &mut self,
        (x0, y0, x1, y1): (f64, f64, f64, f64),
        row_span: impl Fn(f64, u32, u32) -> (u32, u32),
        mut visit: impl FnMut(&mut [u8], Vec2),
    ) -> Option<PixelRect> {
        let clip = |low: f64, high: f64, length: u32| {
            let low = low.floor().max(0.0);
            let high = high.ceil().min(f64::from(length) - 1.0);
            (low <= high).then_some((low as u32, high as u32))
        };
        let (x0, x1) = clip(x0, x1, self.size.width())?;
        let (y0, y1) = clip(y0, y1, self.size.height())?;
        for y in y0..=y1 {
            let (first, last) = row_span(f64::from(y), x0, x1);
            for x in first..=last {
                let index = (y as usize * self.size.width() as usize + x as usize) * 4;
                visit(&mut self.pixels[index..index + 4], (f64::from(x), f64::from(y)));
            }
        }
        // Preserve the original clipped damage box, not the narrowed candidates.
        Some(PixelRect { x: x0, y: y0, width: x1 - x0 + 1, height: y1 - y0 + 1 })
    }

    pub(crate) fn restore(&mut self, underlay: &Self, rect: PixelRect) {
        for y in rect.y..rect.y + rect.height {
            let start = (y as usize * self.size.width() as usize + rect.x as usize) * 4;
            let row = start..start + rect.width as usize * 4;
            self.pixels[row.clone()].copy_from_slice(&underlay.pixels[row]);
        }
    }

    pub(crate) fn paint_mark(&mut self, mark: &Mark) -> Option<PixelRect> {
        match mark {
            Mark::Pen { color, width, points } => self.paint_stroke(Some(*color), *width, points),
            Mark::Eraser { width, points } => self.paint_stroke(None, *width, points),
            Mark::Arrow { color, width, from, to } => draw_arrow(self, *color, *width, *from, *to),
        }
    }

    pub(crate) fn paint_stroke(&mut self, color: Option<Color>, width: u32, points: &[FramePoint]) -> Option<PixelRect> {
        let paint = solid(color);
        segments(points).fold(None, |damage, (a, b)| {
            union(damage, self.capsule(a, b, radius(width), |pixel, _| paint(pixel)))
        })
    }
}

/// Bounding rectangle of the affected pixels, in a single layer's coordinates.
pub(crate) fn union(a: Option<PixelRect>, b: Option<PixelRect>) -> Option<PixelRect> {
    match (a, b) {
        (Some(a), Some(b)) => {
            let (x, y) = (a.x.min(b.x), a.y.min(b.y));
            Some(PixelRect {
                x, y,
                width: (a.x + a.width).max(b.x + b.width) - x,
                height: (a.y + a.height).max(b.y + b.height) - y,
            })
        }
        _ => a.or(b),
    }
}

type Vec2 = (f64, f64);

fn vec2(point: FramePoint) -> Vec2 {
    (f64::from(point.x), f64::from(point.y))
}

fn radius(width: u32) -> f64 {
    f64::from(width.max(1)) / 2.0
}

fn solid(color: Option<Color>) -> impl Fn(&mut [u8]) {
    let rgba = color.map_or([0; 4], |color| [color.r, color.g, color.b, 255]);
    move |pixel| pixel.copy_from_slice(&rgba)
}

/// Each consecutive pair of points, or the lone point paired with itself.
fn segments(points: &[FramePoint]) -> impl Iterator<Item = (Vec2, Vec2)> + '_ {
    let lone = (points.len() == 1).then(|| (vec2(points[0]), vec2(points[0])));
    points.windows(2).map(|pair| (vec2(pair[0]), vec2(pair[1]))).chain(lone)
}

/// Draws `marks` in order onto a transparent layer of `size`. Erasers clear
/// whatever was drawn before them, so later marks show over erased paths.
/// Points outside the layer are clipped.
pub fn render_marks(marks: &[Mark], size: Size) -> RgbaLayer {
    let mut layer = RgbaLayer::new(size);
    for mark in marks {
        layer.paint_mark(mark);
    }
    layer
}

fn draw_arrow(layer: &mut RgbaLayer, color: Color, width: u32, from: FramePoint, to: FramePoint) -> Option<PixelRect> {
    let paint = solid(Some(color));
    let (from, to) = (vec2(from), vec2(to));
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let length = (dx * dx + dy * dy).sqrt();
    if length == 0.0 {
        return layer.capsule(from, to, radius(width), |pixel, _| paint(pixel));
    }
    let head = (f64::from(width.max(1)) * 5.0).max(14.0).min(length);
    let (ux, uy) = (dx / length, dy / length);
    let base = (to.0 - ux * head, to.1 - uy * head);
    let half = head / 2.0;
    let shaft = layer.capsule(from, base, radius(width), |pixel, _| paint(pixel));
    let corner = |side: f64| (base.0 - uy * half * side, base.1 + ux * half * side);
    union(shaft, layer.triangle([to, corner(1.0), corner(-1.0)], &paint))
}

/// How long a cursor trail point stays visible.
pub const TRAIL_LIFETIME: Duration = Duration::from_millis(600);
/// Colour of the cursor trail.
pub const TRAIL_COLOR: Color = Color { r: 255, g: 196, b: 0 };
/// Width of the cursor trail in frame pixels.
pub const TRAIL_WIDTH: u32 = 10;

/// Draws a fading cursor trail. Each point carries its age; opacity falls
/// linearly from opaque at age zero to invisible at [`TRAIL_LIFETIME`].
/// Points may come in any order; segments take the opacity of their older end.
pub fn render_trail(points: &[(FramePoint, Duration)], size: Size) -> RgbaLayer {
    let mut layer = RgbaLayer::new(size);
    let alpha = |age: Duration| {
        let left = 1.0 - age.as_secs_f64() / TRAIL_LIFETIME.as_secs_f64();
        (left * 255.0).round().clamp(0.0, 255.0) as u8
    };
    let mut draw = |a: FramePoint, b: FramePoint, alpha: u8| {
        if alpha == 0 {
            return;
        }
        layer.capsule(vec2(a), vec2(b), radius(TRAIL_WIDTH), |pixel, _| {
            let rgba = [TRAIL_COLOR.r, TRAIL_COLOR.g, TRAIL_COLOR.b, pixel[3].max(alpha)];
            pixel.copy_from_slice(&rgba);
        });
    };
    for &(point, age) in points {
        draw(point, point, alpha(age));
    }
    for pair in points.windows(2) {
        let ((a, age_a), (b, age_b)) = (pair[0], pair[1]);
        draw(a, b, alpha(age_a.max(age_b)));
    }
    layer
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    thread_local! {
        pub(super) static CAPSULE_CANDIDATES: Cell<usize> = const { Cell::new(0) };
    }

    #[test]
    fn long_diagonal_capsule_keeps_coverage_without_scanning_its_box() {
        let size = Size::new(1920, 1080).unwrap();
        let mut layer = RgbaLayer::new(size);
        // A fractional endpoint, as on an arrow shaft, and a clipped start cap.
        let (a, b, radius) = ((0.0, 0.0), (1900.3, 1068.7), 2.0);
        CAPSULE_CANDIDATES.with(|count| count.set(0));
        let bounds = layer.capsule(a, b, radius, |pixel, _| pixel.fill(255));
        assert_eq!(bounds, Some(PixelRect { x: 0, y: 0, width: 1904, height: 1072 }));
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        for y in 0..size.height() {
            for x in 0..size.width() {
                let (px, py) = (f64::from(x), f64::from(y));
                let t = ((px * dx + py * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
                let (rx, ry) = (px - t * dx, py - t * dy);
                let expected = if rx * rx + ry * ry <= radius * radius { 255 } else { 0 };
                assert_eq!(layer.pixel(x, y), Some([expected; 4]), "pixel at {x},{y}");
            }
        }
        let candidates = CAPSULE_CANDIDATES.with(Cell::get);
        println!("1080p diagonal capsule: {candidates} candidate pixels");
        assert!(candidates <= 16_000, "{candidates} candidates for a thin 1080p diagonal");
    }
}
