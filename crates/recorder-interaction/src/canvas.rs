use crate::render::{Coverage, union};
use crate::{ComposedFrame, FramePoint, PixelRect, PreviewPoint, PreviewRect, RgbaLayer, Size, render_marks};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// A drawing tool. Widths are in frame pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Pen { color: Color, width: u32 },
    /// Translucent freehand ink; see [`crate::HIGHLIGHTER_ALPHA`].
    Highlighter { color: Color, width: u32 },
    /// A straight line; constrained drags snap to 45°.
    Line { color: Color, width: u32 },
    /// Constrained drags snap to 45°.
    Arrow { color: Color, width: u32 },
    /// An outline; constrained drags make a square.
    Rectangle { color: Color, width: u32 },
    /// An outline; constrained drags make a circle.
    Ellipse { color: Color, width: u32 },
    Eraser { width: u32 },
}

/// Something drawn on the canvas, in frame pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mark {
    /// A single point is a dot.
    Pen { color: Color, width: u32, points: Vec<FramePoint> },
    /// Like a pen, blended once per pixel at [`crate::HIGHLIGHTER_ALPHA`].
    Highlighter { color: Color, width: u32, points: Vec<FramePoint> },
    /// Paints exactly like a pen through both ends.
    Line { color: Color, width: u32, from: FramePoint, to: FramePoint },
    Arrow { color: Color, width: u32, from: FramePoint, to: FramePoint },
    /// Square-cornered outline through the pixel centres of two corners.
    Rectangle { color: Color, width: u32, from: FramePoint, to: FramePoint },
    /// Outline inscribed in the rectangle with corners `from` and `to`.
    Ellipse { color: Color, width: u32, from: FramePoint, to: FramePoint },
    /// Clears the marks before it along its path, never the base frame.
    Eraser { width: u32, points: Vec<FramePoint> },
    /// Clears every mark before it; undoing it brings them back.
    Clear,
}

impl Mark {
    /// Ends of a two-point shape that follows the pointer while dragged.
    fn shape_ends(&self) -> Option<(FramePoint, FramePoint)> {
        match *self {
            Self::Line { from, to, .. } | Self::Arrow { from, to, .. }
            | Self::Rectangle { from, to, .. } | Self::Ellipse { from, to, .. } => Some((from, to)),
            _ => None,
        }
    }

    /// A shape that never left its starting pixel, discarded when finished.
    fn is_empty_shape(&self) -> bool {
        self.shape_ends().is_some_and(|(from, to)| from == to)
    }
}

/// Damage rectangles kept before collapsing them into their bounds.
const MAX_REGIONS: usize = 1024;

/// Annotations over a frozen frame. Only the picture is frozen: the recorder
/// keeps advancing media time while the marks evolve.
///
/// Keeps the mark geometry and its transparent raster together. Blend the
/// raster over `base`; drawing onto the base would make erasing impossible.
#[derive(Debug)]
pub struct FrozenCanvas<F> {
    base: ComposedFrame<F>,
    preview: PreviewRect,
    marks: Vec<Mark>,
    layer: RgbaLayer,
    damage: Vec<PixelRect>,
    // Before the active shape, and the regions it currently covers.
    shape_underlay: Option<(RgbaLayer, Vec<PixelRect>)>,
    coverage: Coverage,
    /// Stamp of the active highlighter mark.
    highlight: u32,
    /// Undone marks, the next one to redo last.
    redo: Vec<Mark>,
    /// Redo history set aside while a mark is drawn; dropped once the mark is kept.
    redo_before_mark: Option<Vec<Mark>>,
    /// Whether the last mark is still being drawn.
    drawing: bool,
}

impl<F> FrozenCanvas<F> {
    pub fn new(base: ComposedFrame<F>, preview: PreviewRect) -> Self {
        let layer = RgbaLayer::new(base.size);
        Self {
            base, preview, marks: Vec::new(), layer, damage: Vec::new(), shape_underlay: None,
            coverage: Coverage::default(), highlight: 0, redo: Vec::new(), redo_before_mark: None, drawing: false,
        }
    }

    pub fn base(&self) -> &ComposedFrame<F> {
        &self.base
    }

    /// Marks in drawing order, including one still being drawn.
    pub fn marks(&self) -> &[Mark] {
        &self.marks
    }

    /// Exact straight-alpha pixels of the marks, without base or palette.
    pub fn layer(&self) -> &RgbaLayer {
        &self.layer
    }

    /// The frame pixel a press at `point` starts on; `None` outside the frame.
    pub fn frame_point(&self, point: PreviewPoint) -> Option<FramePoint> {
        self.preview.contains(point).then(|| self.preview.map_point(point, self.base.size))
    }

    /// Drains the bounding rectangle of pixels that may have changed.
    pub fn take_damage(&mut self) -> Option<PixelRect> {
        self.damage.drain(..).fold(None, |bounds, r| union(bounds, Some(r)))
    }

    /// Drains the same damage as [`Self::take_damage`], as possibly
    /// overlapping rectangles that together contain every changed pixel.
    /// A long diagonal or a large outline damages far less than its box.
    pub fn take_damage_regions(&mut self) -> Vec<PixelRect> {
        std::mem::take(&mut self.damage)
    }

    fn add_damage(&mut self, regions: impl IntoIterator<Item = PixelRect>) {
        self.damage.extend(regions);
        if self.damage.len() > MAX_REGIONS {
            let bounds = self.take_damage();
            self.damage.extend(bounds);
        }
    }

    fn full_damage(&mut self) {
        let size = self.base.size;
        self.add_damage([PixelRect { x: 0, y: 0, width: size.width(), height: size.height() }]);
    }

    /// Whether the marks currently show anything a clear would remove.
    pub fn has_ink(&self) -> bool {
        self.marks.last().is_some_and(|mark| *mark != Mark::Clear)
    }

    pub fn can_undo(&self) -> bool {
        !self.marks.is_empty()
    }

    /// Redo waits while a mark is being drawn; keeping that mark discards it.
    pub fn can_redo(&self) -> bool {
        !self.drawing && !self.redo.is_empty()
    }

    pub fn can_clear(&self) -> bool {
        self.has_ink()
    }

    /// Starts a mark, finishing any other. Ignored outside the frame.
    pub fn begin(&mut self, tool: Tool, point: PreviewPoint) {
        self.finish();
        let Some(point) = self.frame_point(point) else { return };
        let mark = match tool {
            Tool::Pen { color, width } => Mark::Pen { color, width, points: vec![point] },
            Tool::Highlighter { color, width } => Mark::Highlighter { color, width, points: vec![point] },
            Tool::Line { color, width } => Mark::Line { color, width, from: point, to: point },
            Tool::Arrow { color, width } => Mark::Arrow { color, width, from: point, to: point },
            Tool::Rectangle { color, width } => Mark::Rectangle { color, width, from: point, to: point },
            Tool::Ellipse { color, width } => Mark::Ellipse { color, width, from: point, to: point },
            Tool::Eraser { width } => Mark::Eraser { width, points: vec![point] },
        };
        let mut regions = Vec::new();
        if let Mark::Highlighter { color, width, points } = &mark {
            self.highlight = self.coverage.next(self.layer.pixels().len() / 4);
            self.layer.paint_highlight(*color, *width, points, &mut self.coverage, self.highlight, &mut regions);
        } else {
            let underlay = mark.shape_ends().map(|_| self.layer.clone());
            self.layer.paint_mark(&mark, &mut self.coverage, &mut regions);
            self.shape_underlay = underlay.map(|underlay| (underlay, regions.clone()));
        }
        self.add_damage(regions);
        self.redo_before_mark = Some(std::mem::take(&mut self.redo));
        self.marks.push(mark);
        self.drawing = true;
    }

    /// Continues the current mark, clamping to the frame.
    pub fn extend(&mut self, point: PreviewPoint) {
        self.extend_constrained(point, false);
    }

    /// Continues the current mark. With `constrain` (Shift), rectangles and
    /// ellipses become squares and circles, and lines and arrows snap to
    /// multiples of 45°, staying inside the frame. Freehand marks ignore it.
    /// Call again with the same point when the modifier changes mid-drag.
    pub fn extend_constrained(&mut self, point: PreviewPoint, constrain: bool) {
        if !self.drawing {
            return;
        }
        let point = self.preview.map_point(point, self.base.size);
        let size = self.base.size;
        let Some(mark) = self.marks.last_mut() else { return };
        let mut regions = Vec::new();
        if let Some((from, old_to)) = mark.shape_ends() {
            let target = if !constrain {
                point
            } else if matches!(mark, Mark::Rectangle { .. } | Mark::Ellipse { .. }) {
                square_corner(from, point, size)
            } else {
                snap_45(from, point, size)
            };
            if old_to == target {
                return;
            }
            set_shape_end(mark, target);
            let (underlay, covered) = self.shape_underlay.as_mut().expect("active shape has an underlay");
            for r in covered.iter() {
                self.layer.restore(underlay, *r);
            }
            regions.append(covered);
            self.layer.paint_mark(mark, &mut self.coverage, covered);
            regions.extend_from_slice(covered);
        } else {
            let (Mark::Pen { points, .. } | Mark::Eraser { points, .. } | Mark::Highlighter { points, .. }) = mark else { return };
            if points.last() == Some(&point) {
                return;
            }
            points.push(point);
            match &*mark {
                Mark::Pen { color, width, points } => {
                    self.layer.paint_stroke(Some(*color), *width, &points[points.len() - 2..], &mut regions);
                }
                Mark::Eraser { width, points } => self.layer.paint_stroke(None, *width, &points[points.len() - 2..], &mut regions),
                Mark::Highlighter { color, width, points } => {
                    let tail = &points[points.len() - 2..];
                    self.layer.paint_highlight(*color, *width, tail, &mut self.coverage, self.highlight, &mut regions);
                }
                _ => {}
            }
        }
        self.add_damage(regions);
    }

    /// Ends the current mark, dropping a shape without size.
    pub fn finish(&mut self) {
        if self.drawing {
            let redo = self.redo_before_mark.take();
            if self.marks.last().is_some_and(Mark::is_empty_shape) {
                self.marks.pop();
                if let Some((underlay, old)) = self.shape_underlay.take() {
                    for r in &old {
                        self.layer.restore(&underlay, *r);
                    }
                    self.add_damage(old);
                }
                self.redo = redo.unwrap_or_default();
            }
        }
        self.shape_underlay = None;
        self.drawing = false;
    }

    /// Removes the last mark, abandoning it if still being drawn. It can be redone.
    pub fn undo(&mut self) {
        if let Some(mark) = self.marks.pop() {
            match self.redo_before_mark.take().filter(|_| self.drawing) {
                Some(redo) if mark.is_empty_shape() => self.redo = redo,
                Some(_) => self.redo = vec![mark],
                None => self.redo.push(mark),
            }
            self.layer = render_marks(&self.marks, self.base.size);
            self.full_damage();
        }
        self.shape_underlay = None;
        self.redo_before_mark = None;
        self.drawing = false;
    }

    /// Restores the last undone mark. Returns `false` with nothing to redo or
    /// while a mark is being drawn.
    pub fn redo(&mut self) -> bool {
        if self.drawing {
            return false;
        }
        let Some(mark) = self.redo.pop() else { return false };
        let mut regions = Vec::new();
        self.layer.paint_mark(&mark, &mut self.coverage, &mut regions);
        self.add_damage(regions);
        self.marks.push(mark);
        true
    }

    /// Clears every mark as one undoable step, finishing the current mark.
    /// Returns `false`, adding nothing, when no ink is showing.
    pub fn clear(&mut self) -> bool {
        self.finish();
        if !self.has_ink() {
            return false;
        }
        self.redo.clear();
        let mut regions = Vec::new();
        self.layer.clear(&mut regions);
        self.add_damage(regions);
        self.marks.push(Mark::Clear);
        true
    }
}

fn set_shape_end(mark: &mut Mark, point: FramePoint) {
    if let Mark::Line { to, .. } | Mark::Arrow { to, .. } | Mark::Rectangle { to, .. } | Mark::Ellipse { to, .. } = mark {
        *to = point;
    }
}

/// The corner of the largest square from `from` towards `to` that the
/// pointer's longer axis reaches, shrunk to stay inside the frame.
fn square_corner(from: FramePoint, to: FramePoint, size: Size) -> FramePoint {
    let (dx, dy) = (i64::from(to.x) - i64::from(from.x), i64::from(to.y) - i64::from(from.y));
    let (sx, sy) = (if dx < 0 { -1 } else { 1 }, if dy < 0 { -1 } else { 1 });
    let room = |start: u32, sign: i64, length: u32| {
        if sign < 0 { i64::from(start) } else { i64::from(length) - 1 - i64::from(start) }
    };
    let side = dx.abs().max(dy.abs()).min(room(from.x, sx, size.width())).min(room(from.y, sy, size.height()));
    FramePoint { x: (i64::from(from.x) + sx * side) as u32, y: (i64::from(from.y) + sy * side) as u32 }
}

/// `to` moved onto the nearest horizontal, vertical or 45° diagonal through `from`.
fn snap_45(from: FramePoint, to: FramePoint, size: Size) -> FramePoint {
    let (ax, ay) = (u64::from(to.x.abs_diff(from.x)), u64::from(to.y.abs_diff(from.y)));
    // tan(22.5°) = √2 − 1 ≈ 0.41421
    if ay * 100_000 <= ax * 41_421 {
        FramePoint { x: to.x, y: from.y }
    } else if ax * 100_000 <= ay * 41_421 {
        FramePoint { x: from.x, y: to.y }
    } else {
        square_corner(from, to, size)
    }
}

/// Live, or frozen with a canvas.
#[derive(Debug)]
pub struct AnnotationSurface<F> {
    canvas: Option<FrozenCanvas<F>>,
}

impl<F> Default for AnnotationSurface<F> {
    fn default() -> Self {
        Self { canvas: None }
    }
}

impl<F> AnnotationSurface<F> {
    /// The canvas while frozen, `None` while live.
    pub fn canvas(&self) -> Option<&FrozenCanvas<F>> {
        self.canvas.as_ref()
    }

    pub fn canvas_mut(&mut self) -> Option<&mut FrozenCanvas<F>> {
        self.canvas.as_mut()
    }

    /// Freezes on `base` with an empty canvas. If already frozen, keeps the
    /// current canvas and returns `false`.
    pub fn freeze(&mut self, base: ComposedFrame<F>, preview: PreviewRect) -> bool {
        if self.canvas.is_some() {
            return false;
        }
        self.canvas = Some(FrozenCanvas::new(base, preview));
        true
    }

    /// Discards the canvas and its frozen frame.
    pub fn return_to_live(&mut self) {
        self.canvas = None;
    }
}
