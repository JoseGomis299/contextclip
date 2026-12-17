use crate::{ComposedFrame, FramePoint, PreviewPoint, PreviewRect};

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
/// Render `marks` in order on a transparent layer, then blend it over `base`
/// once; drawing straight onto the base would make erasing impossible.
#[derive(Debug)]
pub struct FrozenCanvas<F> {
    base: ComposedFrame<F>,
    preview: PreviewRect,
    marks: Vec<Mark>,
    /// Whether the last mark is still being drawn.
    drawing: bool,
}

impl<F> FrozenCanvas<F> {
    pub fn new(base: ComposedFrame<F>, preview: PreviewRect) -> Self {
        Self { base, preview, marks: Vec::new(), drawing: false }
    }

    pub fn base(&self) -> &ComposedFrame<F> {
        &self.base
    }

    /// Marks in drawing order, including one still being drawn.
    pub fn marks(&self) -> &[Mark] {
        &self.marks
    }

    /// Starts a mark, finishing any other. Ignored outside the frame.
    pub fn begin(&mut self, tool: Tool, point: PreviewPoint) {
        self.finish();
        if !self.preview.contains(point) {
            return;
        }
        let point = self.preview.map_point(point, self.base.size);
        self.marks.push(match tool {
            Tool::Pen { color, width } => Mark::Pen { color, width, points: vec![point] },
            Tool::Arrow { color, width } => Mark::Arrow { color, width, from: point, to: point },
            Tool::Eraser { width } => Mark::Eraser { width, points: vec![point] },
        });
        self.drawing = true;
    }

    /// Continues the current mark, clamping to the frame.
    pub fn extend(&mut self, point: PreviewPoint) {
        if !self.drawing {
            return;
        }
        let point = self.preview.map_point(point, self.base.size);
        match self.marks.last_mut() {
            Some(Mark::Pen { points, .. } | Mark::Eraser { points, .. }) => {
                if points.last() != Some(&point) {
                    points.push(point);
                }
            }
            Some(Mark::Arrow { to, .. }) => *to = point,
            None => {}
        }
    }

    /// Ends the current mark, dropping an arrow without length.
    pub fn finish(&mut self) {
        if self.drawing
            && matches!(self.marks.last(), Some(Mark::Arrow { from, to, .. }) if from == to)
        {
            self.marks.pop();
        }
        self.drawing = false;
    }

    /// Removes the last mark, abandoning it if still being drawn.
    pub fn undo(&mut self) {
        self.marks.pop();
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
