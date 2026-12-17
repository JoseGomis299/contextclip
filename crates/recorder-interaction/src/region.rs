use crate::{ComposedFrame, PixelRect, PreviewPoint, PreviewRect};

/// Region selection over the composed frame current when the picker opened.
///
/// It owns that frame and only lends it out immutably, so recording can carry
/// on and selection graphics have no path into the composite.
#[derive(Debug)]
pub struct RegionPicker<F> {
    frame: ComposedFrame<F>,
    preview: PreviewRect,
    drag_start: Option<PreviewPoint>,
    selection: Option<PixelRect>,
}

/// A confirmed region screenshot, ready to crop and save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegionCapture<F> {
    /// The whole frame from when the picker opened, with its own media time.
    pub frame: ComposedFrame<F>,
    /// The part of `frame` to keep. Always within its bounds.
    pub region: PixelRect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmError {
    NoSelection,
    DragInProgress,
}

impl<F> RegionPicker<F> {
    pub fn open(frame: ComposedFrame<F>, preview: PreviewRect) -> Self {
        Self { frame, preview, drag_start: None, selection: None }
    }

    /// The frozen frame to show beneath the selection graphics.
    pub fn frame(&self) -> &ComposedFrame<F> {
        &self.frame
    }

    /// The current selection, including one still being dragged.
    pub fn selection(&self) -> Option<PixelRect> {
        self.selection
    }

    /// Starts a new selection, replacing any previous one.
    pub fn pointer_down(&mut self, point: PreviewPoint) {
        self.drag_start = Some(point);
        self.selection = None;
    }

    pub fn pointer_move(&mut self, point: PreviewPoint) {
        if let Some(start) = self.drag_start {
            self.selection = self.preview.map_drag(start, point, self.frame.size);
        }
    }

    pub fn pointer_up(&mut self, point: PreviewPoint) {
        self.pointer_move(point);
        self.drag_start = None;
    }

    /// Produces the capture, or hands the picker back so selection can go on.
    pub fn confirm(self) -> Result<RegionCapture<F>, (Self, ConfirmError)> {
        if self.drag_start.is_some() {
            return Err((self, ConfirmError::DragInProgress));
        }
        match self.selection {
            Some(region) => Ok(RegionCapture { frame: self.frame, region }),
            None => Err((self, ConfirmError::NoSelection)),
        }
    }

    /// Closes the picker, releasing its frame. Same as dropping it.
    pub fn cancel(self) {}
}
