//! Pointer and key handling for the region picker window.
//!
//! Releasing a drag captures that rectangle at once; Enter, or a click
//! without dragging, confirms an existing selection; Esc closes with nothing
//! saved.

use recorder_interaction::{PixelRect, PreviewPoint, PreviewRect, RegionCapture, RegionPicker};

use crate::session::Frame;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerEvent {
    Down(PreviewPoint),
    Move(PreviewPoint),
    Up(PreviewPoint),
    Enter,
    Escape,
}

pub enum PickerStep {
    Open(PickerSession),
    Confirmed(RegionCapture<Vec<u8>>),
    Cancelled,
}

pub struct PickerSession {
    picker: RegionPicker<Vec<u8>>,
    /// A press that has not moved yet: either a click or a drag's start.
    pressed: Option<PreviewPoint>,
    dragging: bool,
}

impl PickerSession {
    pub fn open(frame: Frame, preview: PreviewRect) -> Self {
        Self { picker: RegionPicker::open(frame, preview), pressed: None, dragging: false }
    }

    pub fn frame(&self) -> &Frame {
        self.picker.frame()
    }

    pub fn selection(&self) -> Option<PixelRect> {
        self.picker.selection()
    }

    pub fn handle(mut self, event: PickerEvent) -> PickerStep {
        match event {
            PickerEvent::Escape => return PickerStep::Cancelled,
            PickerEvent::Enter => return self.confirm(),
            PickerEvent::Down(point) => {
                self.pressed = Some(point);
                self.dragging = false;
            }
            PickerEvent::Move(point) => match self.pressed {
                Some(start) if start != point => {
                    self.picker.pointer_down(start);
                    self.picker.pointer_move(point);
                    self.pressed = None;
                    self.dragging = true;
                }
                None if self.dragging => self.picker.pointer_move(point),
                _ => {}
            },
            PickerEvent::Up(point) => {
                if self.dragging {
                    self.picker.pointer_up(point);
                    self.dragging = false;
                    // An empty rectangle keeps the picker open for another try.
                    if self.selection().is_some() {
                        return self.confirm();
                    }
                } else if self.pressed.take().is_some() && self.selection().is_some() {
                    return self.confirm();
                }
            }
        }
        PickerStep::Open(self)
    }

    fn confirm(self) -> PickerStep {
        let Self { pressed, dragging, .. } = self;
        match self.picker.confirm() {
            Ok(capture) => PickerStep::Confirmed(capture),
            Err((picker, _)) => PickerStep::Open(Self { picker, pressed, dragging }),
        }
    }
}
