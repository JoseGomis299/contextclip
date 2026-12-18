//! Software rasteriser for canvas marks and the cursor trail.
//!
//! Layers are transparent where nothing is drawn, so the recorder can blend
//! them over the composed frame. Edges are hard: every pixel is either fully
//! covered or untouched, which keeps erasing exact.

use std::time::Duration;

use crate::{Color, FramePoint, Mark, PixelRect, Size};

/// Opacity of highlighter ink. Each mark covers a pixel at most once, so
/// overlapping parts of one stroke never darken; separate marks stack.
pub const HIGHLIGHTER_ALPHA: u8 = 120;

/// Rows per damage band for long diagonal strokes and ellipses, so a thin
/// line across the frame does not damage its whole bounding box.
const BAND_ROWS: u32 = 16;

/// Straight-alpha RGBA8 pixels, row-major, `width * 4` bytes per row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaLayer {
    size: Size,
    pixels: Vec<u8>,
}

/// Per-pixel marker of the highlighter mark that last covered a pixel, so each
/// mark blends a pixel exactly once however its segments overlap.
#[derive(Debug, Default)]
pub(crate) struct Coverage {
    stamps: Vec<u32>,
    generation: u32,
}

impl Coverage {
    /// Starts a new mark over a layer of `pixels` pixels and returns its stamp.
    pub(crate) fn next(&mut self, pixels: usize) -> u32 {
        if self.stamps.len() != pixels {
            self.stamps = vec![0; pixels];
            self.generation = 0;
        }
        if self.generation == u32::MAX {
            self.stamps.fill(0);
            self.generation = 0;
        }
        self.generation += 1;
        self.generation
    }
}

/// Whether a pen or eraser dot of `width` centred on `center` paints `pixel`:
/// exactly the pixels a click with that tool changes.
pub fn brush_covers(center: FramePoint, width: u32, pixel: FramePoint) -> bool {
    let (dx, dy) = (f64::from(pixel.x) - f64::from(center.x), f64::from(pixel.y) - f64::from(center.y));
    let radius = radius(width);
    dx * dx + dy * dy <= radius * radius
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

    fn full(&self) -> PixelRect {
        PixelRect { x: 0, y: 0, width: self.size.width(), height: self.size.height() }
    }

    /// Calls `paint` for every pixel whose centre lies within `radius` of the
    /// segment `a`–`b`, with the pixel's index. Coordinates are pixel centres;
    /// the box is clipped. Returns the clipped box.
    #[cfg(test)]
    fn capsule(&mut self, a: Vec2, b: Vec2, radius: f64, paint: impl FnMut(&mut [u8], usize)) -> Option<PixelRect> {
        self.capsule_into(a, b, radius, &mut Vec::new(), paint)
    }

    /// [`Self::capsule`], also pushing rectangles that contain every painted
    /// pixel onto `out`: the box, or row bands for long diagonals.
    fn capsule_into(
        &mut self, a: Vec2, b: Vec2, radius: f64, out: &mut Vec<PixelRect>, mut paint: impl FnMut(&mut [u8], usize),
    ) -> Option<PixelRect> {
        let (ab_x, ab_y) = (b.0 - a.0, b.1 - a.1);
        let len2 = ab_x * ab_x + ab_y * ab_y;
        let bounds = (a.0.min(b.0) - radius, a.1.min(b.1) - radius, a.0.max(b.0) + radius, a.1.max(b.1) + radius);
        let visit = |pixel: &mut [u8], p: Vec2, index: usize| {
            #[cfg(test)]
            tests::CAPSULE_CANDIDATES.with(|count| count.set(count.get() + 1));
            let t = if len2 == 0.0 { 0.0 } else { (((p.0 - a.0) * ab_x + (p.1 - a.1) * ab_y) / len2).clamp(0.0, 1.0) };
            let (dx, dy) = (p.0 - (a.0 + t * ab_x), p.1 - (a.1 + t * ab_y));
            if dx * dx + dy * dy <= radius * radius {
                paint(pixel, index);
            }
        };
        // Short or nearly axis-aligned moves already have a tight box.
        let min_span = (8.0 * radius).max(16.0);
        if ab_x.abs() <= min_span || ab_y.abs() <= min_span {
            return self.for_each_in(bounds, false, |_, x0, x1| [(x0, x1), EMPTY], visit, out);
        }
        // A covered pixel is within radius on both axes of some point on AB.
        // Projecting that point to this row shifts x by at most radius * |dx/dy|,
        // even at the clamped end caps. Subpixel slack covers f64 rounding at u32 coordinates.
        let inv_dy = ab_y.recip();
        let half_span = (radius + 1.0 / 1024.0) * (1.0 + (ab_x * inv_dy).abs());
        self.for_each_in(bounds, true, |y, x0, x1| {
            let center = a.0 + ((y - a.1) * inv_dy).clamp(0.0, 1.0) * ab_x;
            [span(center - half_span, center + half_span, x0, x1), EMPTY]
        }, visit, out)
    }

    /// Calls `paint` for every pixel whose centre lies inside the triangle.
    fn triangle(&mut self, [p0, p1, p2]: [Vec2; 3], out: &mut Vec<PixelRect>, mut paint: impl FnMut(&mut [u8], usize)) -> Option<PixelRect> {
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
        self.for_each_in(bounds, false, |_, x0, x1| [(x0, x1), EMPTY], |pixel, p, index| {
            if inside(p) {
                paint(pixel, index);
            }
        }, out)
    }

    /// Paints every pixel of the inclusive integer box `(x0, y0, x1, y1)`.
    fn fill_box(&mut self, bounds: (f64, f64, f64, f64), out: &mut Vec<PixelRect>, mut paint: impl FnMut(&mut [u8], usize)) {
        self.for_each_in(bounds, false, |_, x0, x1| [(x0, x1), EMPTY], |pixel, _, index| paint(pixel, index), out);
    }

    /// A rectangle outline through pixel centres `a` and `b`: every pixel
    /// within `radius` of the outline on each axis, so corners are square.
    fn rectangle(&mut self, a: Vec2, b: Vec2, radius: f64, out: &mut Vec<PixelRect>, mut paint: impl FnMut(&mut [u8], usize)) {
        let (x0, x1, y0, y1) = (a.0.min(b.0), a.0.max(b.0), a.1.min(b.1), a.1.max(b.1));
        // Outer box is inclusive; the hole excludes pixels strictly inside by more than radius.
        let (ox0, ox1, oy0, oy1) = ((x0 - radius).ceil(), (x1 + radius).floor(), (y0 - radius).ceil(), (y1 + radius).floor());
        let (hx0, hx1, hy0, hy1) = ((x0 + radius).floor() + 1.0, (x1 - radius).ceil() - 1.0, (y0 + radius).floor() + 1.0, (y1 - radius).ceil() - 1.0);
        if hx0 > hx1 || hy0 > hy1 {
            self.fill_box((ox0, oy0, ox1, oy1), out, paint);
            return;
        }
        self.fill_box((ox0, oy0, ox1, hy0 - 1.0), out, &mut paint);
        self.fill_box((ox0, hy1 + 1.0, ox1, oy1), out, &mut paint);
        self.fill_box((ox0, hy0, hx0 - 1.0, hy1), out, &mut paint);
        self.fill_box((hx1 + 1.0, hy0, ox1, hy1), out, &mut paint);
    }

    /// An ellipse outline inscribed in the box with centre corners `a` and
    /// `b`: pixels inside the ellipse grown by `radius` and not strictly
    /// inside the one shrunk by `radius`.
    fn ellipse(&mut self, a: Vec2, b: Vec2, radius: f64, out: &mut Vec<PixelRect>, mut paint: impl FnMut(&mut [u8], usize)) {
        let (cx, cy) = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
        let (ra, rb) = ((b.0 - a.0).abs() / 2.0, (b.1 - a.1).abs() / 2.0);
        let (oa, ob) = (ra + radius, rb + radius);
        let (ia, ib) = (ra - radius, rb - radius);
        let hole = ia > 0.0 && ib > 0.0;
        let within = |p: Vec2, a: f64, b: f64| {
            let (u, v) = ((p.0 - cx) / a, (p.1 - cy) / b);
            u * u + v * v
        };
        let inside = |p: Vec2| within(p, oa, ob) <= 1.0 && !(hole && within(p, ia, ib) < 1.0);
        let bounds = (cx - oa, cy - ob, cx + oa, cy + ob);
        self.for_each_in(bounds, true, |y, x0, x1| {
            let half = |a: f64, b: f64| {
                let v = (y - cy) / b;
                (v.abs() < 1.0).then(|| a * (1.0 - v * v).sqrt())
            };
            // One pixel of slack each way; every candidate is tested exactly.
            let Some(outer) = half(oa, ob).or_else(|| ((y - cy).abs() <= ob).then_some(0.0)) else { return [EMPTY, EMPTY] };
            let (lo, hi) = (cx - outer - 1.0, cx + outer + 1.0);
            match half(ia, ib).filter(|_| hole) {
                Some(inner) => [span(lo, cx - inner + 1.0, x0, x1), span(cx + inner - 1.0, hi, x0, x1)],
                // Split at the centre so the halves form separate damage bands.
                None => [span(lo, cx.floor(), x0, x1), span(cx.floor() + 1.0, hi, x0, x1)],
            }
        }, |pixel, p, index| {
            if inside(p) {
                paint(pixel, index);
            }
        }, out);
    }

    /// Visits up to two spans per row of the clipped `bounds`, as given by
    /// `row_spans`. Pushes the clipped box onto `out`, or with `banded` one
    /// rectangle per span column and band of rows. Returns the clipped box.
    fn for_each_in(
        &mut self,
        (x0, y0, x1, y1): (f64, f64, f64, f64),
        banded: bool,
        row_spans: impl Fn(f64, u32, u32) -> [(u32, u32); 2],
        mut visit: impl FnMut(&mut [u8], Vec2, usize),
        out: &mut Vec<PixelRect>,
    ) -> Option<PixelRect> {
        let clip = |low: f64, high: f64, length: u32| {
            let low = low.floor().max(0.0);
            let high = high.ceil().min(f64::from(length) - 1.0);
            (low <= high).then_some((low as u32, high as u32))
        };
        let (x0, x1) = clip(x0, x1, self.size.width())?;
        let (y0, y1) = clip(y0, y1, self.size.height())?;
        let width = self.size.width() as usize;
        let mut bands: [Option<(u32, u32)>; 2] = [None, None];
        let mut band_top = y0;
        for y in y0..=y1 {
            for (side, (first, last)) in row_spans(f64::from(y), x0, x1).into_iter().enumerate() {
                if first > last {
                    continue;
                }
                for x in first..=last {
                    let index = y as usize * width + x as usize;
                    visit(&mut self.pixels[index * 4..index * 4 + 4], (f64::from(x), f64::from(y)), index);
                }
                let band = &mut bands[side];
                *band = Some(band.map_or((first, last), |(lo, hi)| (lo.min(first), hi.max(last))));
            }
            if banded && (y == y1 || (y + 1 - band_top) % BAND_ROWS == 0) {
                for (lo, hi) in bands.iter_mut().filter_map(Option::take) {
                    out.push(PixelRect { x: lo, y: band_top, width: hi - lo + 1, height: y + 1 - band_top });
                }
                band_top = y + 1;
            }
        }
        // Preserve the original clipped damage box, not the narrowed candidates.
        let clipped = PixelRect { x: x0, y: y0, width: x1 - x0 + 1, height: y1 - y0 + 1 };
        if !banded {
            out.push(clipped);
        }
        Some(clipped)
    }

    pub(crate) fn restore(&mut self, underlay: &Self, rect: PixelRect) {
        for y in rect.y..rect.y + rect.height {
            let start = (y as usize * self.size.width() as usize + rect.x as usize) * 4;
            let row = start..start + rect.width as usize * 4;
            self.pixels[row.clone()].copy_from_slice(&underlay.pixels[row]);
        }
    }

    /// Makes the whole layer transparent.
    pub(crate) fn clear(&mut self, out: &mut Vec<PixelRect>) {
        self.pixels.fill(0);
        out.push(self.full());
    }

    /// Paints a whole mark, pushing rectangles containing its pixels onto `out`.
    pub(crate) fn paint_mark(&mut self, mark: &Mark, coverage: &mut Coverage, out: &mut Vec<PixelRect>) {
        match mark {
            Mark::Pen { color, width, points } => self.paint_stroke(Some(*color), *width, points, out),
            Mark::Eraser { width, points } => self.paint_stroke(None, *width, points, out),
            Mark::Highlighter { color, width, points } => {
                let stamp = coverage.next(self.pixels.len() / 4);
                self.paint_highlight(*color, *width, points, coverage, stamp, out);
            }
            Mark::Line { color, width, from, to } => self.paint_stroke(Some(*color), *width, &[*from, *to], out),
            Mark::Arrow { color, width, from, to } => draw_arrow(self, *color, *width, *from, *to, out),
            Mark::Rectangle { color, width, from, to } => {
                self.rectangle(vec2(*from), vec2(*to), radius(*width), out, solid(Some(*color)));
            }
            Mark::Ellipse { color, width, from, to } => {
                self.ellipse(vec2(*from), vec2(*to), radius(*width), out, solid(Some(*color)));
            }
            Mark::Clear => self.clear(out),
        }
    }

    pub(crate) fn paint_stroke(&mut self, color: Option<Color>, width: u32, points: &[FramePoint], out: &mut Vec<PixelRect>) {
        let paint = solid(color);
        for (a, b) in segments(points) {
            self.capsule_into(a, b, radius(width), out, &paint);
        }
    }

    /// Highlighter segments of the mark stamped `stamp`: each pixel blends once.
    pub(crate) fn paint_highlight(
        &mut self, color: Color, width: u32, points: &[FramePoint], coverage: &mut Coverage, stamp: u32, out: &mut Vec<PixelRect>,
    ) {
        let ink = [color.r, color.g, color.b, HIGHLIGHTER_ALPHA];
        let stamps = &mut coverage.stamps;
        for (a, b) in segments(points) {
            self.capsule_into(a, b, radius(width), out, |pixel, index| {
                if stamps[index] != stamp {
                    stamps[index] = stamp;
                    blend_over(pixel, ink);
                }
            });
        }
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

/// A span no row visits.
const EMPTY: (u32, u32) = (1, 0);

/// The pixel columns from `low` to `high`, clipped to `x0..=x1`.
fn span(low: f64, high: f64, x0: u32, x1: u32) -> (u32, u32) {
    let first = low.floor().max(f64::from(x0));
    let last = high.ceil().min(f64::from(x1));
    if first > last { EMPTY } else { (first as u32, last as u32) }
}

fn vec2(point: FramePoint) -> Vec2 {
    (f64::from(point.x), f64::from(point.y))
}

fn radius(width: u32) -> f64 {
    f64::from(width.max(1)) / 2.0
}

fn solid(color: Option<Color>) -> impl Fn(&mut [u8], usize) {
    let rgba = color.map_or([0; 4], |color| [color.r, color.g, color.b, 255]);
    move |pixel, _| pixel.copy_from_slice(&rgba)
}

/// Straight-alpha `top` over the straight-alpha `pixel`, rounded to nearest.
fn blend_over(pixel: &mut [u8], top: [u8; 4]) {
    let (ta, ba) = (u32::from(top[3]), u32::from(pixel[3]));
    if ba == 0 {
        pixel.copy_from_slice(&top);
        return;
    }
    let below = ba * (255 - ta);
    let alpha_255 = ta * 255 + below;
    for i in 0..3 {
        let c = u32::from(top[i]) * ta * 255 + u32::from(pixel[i]) * below;
        pixel[i] = ((c + alpha_255 / 2) / alpha_255) as u8;
    }
    pixel[3] = ((alpha_255 + 127) / 255) as u8;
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
    let mut coverage = Coverage::default();
    let mut damage = Vec::new();
    for mark in marks {
        layer.paint_mark(mark, &mut coverage, &mut damage);
        damage.clear();
    }
    layer
}

fn draw_arrow(layer: &mut RgbaLayer, color: Color, width: u32, from: FramePoint, to: FramePoint, out: &mut Vec<PixelRect>) {
    let paint = solid(Some(color));
    let (from, to) = (vec2(from), vec2(to));
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let length = (dx * dx + dy * dy).sqrt();
    if length == 0.0 {
        layer.capsule_into(from, to, radius(width), out, &paint);
        return;
    }
    let head = (f64::from(width.max(1)) * 5.0).max(14.0).min(length);
    let (ux, uy) = (dx / length, dy / length);
    let base = (to.0 - ux * head, to.1 - uy * head);
    let half = head / 2.0;
    layer.capsule_into(from, base, radius(width), out, &paint);
    let corner = |side: f64| (base.0 - uy * half * side, base.1 + ux * half * side);
    layer.triangle([to, corner(1.0), corner(-1.0)], out, &paint);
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
    let mut damage = Vec::new();
    let alpha = |age: Duration| {
        let left = 1.0 - age.as_secs_f64() / TRAIL_LIFETIME.as_secs_f64();
        (left * 255.0).round().clamp(0.0, 255.0) as u8
    };
    let mut draw = |a: FramePoint, b: FramePoint, alpha: u8| {
        if alpha == 0 {
            return;
        }
        layer.capsule_into(vec2(a), vec2(b), radius(TRAIL_WIDTH), &mut damage, |pixel, _| {
            let rgba = [TRAIL_COLOR.r, TRAIL_COLOR.g, TRAIL_COLOR.b, pixel[3].max(alpha)];
            pixel.copy_from_slice(&rgba);
        });
        damage.clear();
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
