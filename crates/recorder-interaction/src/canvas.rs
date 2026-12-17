use crate::render::union;
use crate::{ComposedFrame, FramePoint, PixelRect, PreviewPoint, PreviewRect, RgbaLayer, render_marks};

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
    Arrow { color: Color, width: u32 },
    Eraser { width: u32 },
}

/// Something drawn on the canvas, in frame pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mark {
    /// A single point is a dot.
    Pen { color: Color, width: u32, points: Vec<FramePoint> },
    Arrow { color: Color, width: u32, from: FramePoint, to: FramePoint },
    /// Clears the marks before it along its path, never the base frame.
    Eraser { width: u32, points: Vec<FramePoint> },
}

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
    damage: Option<PixelRect>,
    // Before the active arrow, and the region it currently covers.
    arrow_underlay: Option<(RgbaLayer, PixelRect)>,
    /// Whether the last mark is still being drawn.
    drawing: bool,
}

impl<F> FrozenCanvas<F> {
    pub fn new(base: ComposedFrame<F>, preview: PreviewRect) -> Self {
        let layer = RgbaLayer::new(base.size);
        Self { base, preview, marks: Vec::new(), layer, damage: None, arrow_underlay: None, drawing: false }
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

    /// Drains the bounding rectangle of pixels that may have changed.
    pub fn take_damage(&mut self) -> Option<PixelRect> {
        self.damage.take()
    }

    /// Starts a mark, finishing any other. Ignored outside the frame.
    pub fn begin(&mut self, tool: Tool, point: PreviewPoint) {
        self.finish();
        if !self.preview.contains(point) {
            return;
        }
        let point = self.preview.map_point(point, self.base.size);
        let mark = match tool {
            Tool::Pen { color, width } => Mark::Pen { color, width, points: vec![point] },
            Tool::Arrow { color, width } => Mark::Arrow { color, width, from: point, to: point },
            Tool::Eraser { width } => Mark::Eraser { width, points: vec![point] },
        };
        let underlay = matches!(mark, Mark::Arrow { .. }).then(|| self.layer.clone());
        let damage = self.layer.paint_mark(&mark);
        self.arrow_underlay = underlay.zip(damage);
        self.damage = union(self.damage, damage);
        self.marks.push(mark);
        self.drawing = true;
    }

    /// Continues the current mark, clamping to the frame.
    pub fn extend(&mut self, point: PreviewPoint) {
        if !self.drawing {
            return;
        }
        let point = self.preview.map_point(point, self.base.size);
        let Some(mark) = self.marks.last_mut() else { return };
        let mut stroke = |color, width, points: &mut Vec<FramePoint>| {
            if points.last() == Some(&point) {
                return None;
            }
            points.push(point);
            self.layer.paint_stroke(color, width, &points[points.len() - 2..])
        };
        let damage = match mark {
            Mark::Pen { color, width, points } => stroke(Some(*color), *width, points),
            Mark::Eraser { width, points } => stroke(None, *width, points),
            Mark::Arrow { to, .. } if *to != point => {
                *to = point;
                let (underlay, old) = self.arrow_underlay.as_mut().expect("active arrow has an underlay");
                self.layer.restore(underlay, *old);
                let new = self.layer.paint_mark(mark).expect("arrow begins inside the frame");
                let damage = union(Some(*old), Some(new));
                *old = new;
                damage
            }
            _ => None,
        };
        self.damage = union(self.damage, damage);
    }

    /// Ends the current mark, dropping an arrow without length.
    pub fn finish(&mut self) {
        if self.drawing
            && matches!(self.marks.last(), Some(Mark::Arrow { from, to, .. }) if from == to)
        {
            self.marks.pop();
            if let Some((underlay, old)) = self.arrow_underlay.take() {
                self.layer.restore(&underlay, old);
                self.damage = union(self.damage, Some(old));
            }
        }
        self.arrow_underlay = None;
        self.drawing = false;
    }

    /// Removes the last mark, abandoning it if still being drawn.
    pub fn undo(&mut self) {
        if self.marks.pop().is_some() {
            let size = self.base.size;
            self.layer = render_marks(&self.marks, size);
            self.damage = Some(PixelRect { x: 0, y: 0, width: size.width(), height: size.height() });
        }
        self.arrow_underlay = None;
        self.drawing = false;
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
