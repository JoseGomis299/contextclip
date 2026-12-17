use std::rc::Rc;
use std::time::Duration;

use recorder_interaction::{
    AnnotationSurface, Color, ComposedFrame, FramePoint, FrozenCanvas, Mark, PreviewPoint,
    PreviewRect, Size, Tool,
};

const RED: Color = Color { r: 255, g: 0, b: 0 };
const PEN: Tool = Tool::Pen { color: RED, width: 4 };
const ARROW: Tool = Tool::Arrow { color: RED, width: 4 };
const ERASER: Tool = Tool::Eraser { width: 20 };

fn frame(id: u64) -> ComposedFrame<Rc<u64>> {
    ComposedFrame {
        id,
        media_time: Duration::from_millis(id * 10),
        size: Size::new(200, 100).unwrap(),
        image: Rc::new(id),
    }
}

/// Source shown at half size, offset by (10, 10).
fn shown() -> PreviewRect {
    PreviewRect::new(10, 10, Size::new(100, 50).unwrap())
}

fn at(x: i32, y: i32) -> PreviewPoint {
    PreviewPoint { x, y }
}

fn px(x: u32, y: u32) -> FramePoint {
    FramePoint { x, y }
}

fn canvas() -> FrozenCanvas<Rc<u64>> {
    FrozenCanvas::new(frame(1), shown())
}

#[test]
fn returning_to_live_discards_marks_and_base() {
    let mut surface = AnnotationSurface::default();
    assert!(surface.canvas().is_none());

    let base = frame(1);
    let image = Rc::clone(&base.image);
    assert!(surface.freeze(base, shown()));
    let canvas = surface.canvas_mut().unwrap();
    canvas.begin(PEN, at(20, 20));
    canvas.finish();
    surface.return_to_live();

    assert!(surface.canvas().is_none());
    assert_eq!(Rc::strong_count(&image), 1);

    assert!(surface.freeze(frame(2), shown()));
    let canvas = surface.canvas().unwrap();
    assert_eq!(canvas.base().id, 2);
    assert!(canvas.marks().is_empty());
}

#[test]
fn freezing_again_keeps_the_current_base_and_marks() {
    let mut surface = AnnotationSurface::default();
    surface.freeze(frame(1), shown());
    surface.canvas_mut().unwrap().begin(PEN, at(20, 20));

    assert!(!surface.freeze(frame(2), shown()));

    let canvas = surface.canvas().unwrap();
    assert_eq!(canvas.base().id, 1);
    assert_eq!(canvas.marks().len(), 1);
}

#[test]
fn pen_evolves_in_source_pixels_over_an_unchanged_base() {
    let mut canvas = canvas();
    canvas.begin(PEN, at(10, 10));
    assert_eq!(canvas.marks().len(), 1);
    canvas.extend(at(20, 20));
    canvas.extend(at(20, 20));
    canvas.extend(at(500, 500));
    canvas.finish();
    canvas.extend(at(30, 30));

    assert_eq!(
        canvas.marks(),
        [Mark::Pen { color: RED, width: 4, points: vec![px(1, 1), px(21, 21), px(199, 99)] }]
    );
    assert_eq!(*canvas.base(), frame(1));
}

#[test]
fn arrow_keeps_only_its_ends_and_needs_length() {
    let mut canvas = canvas();
    canvas.begin(ARROW, at(10, 10));
    canvas.extend(at(40, 40));
    canvas.extend(at(20, 10));
    canvas.finish();
    canvas.begin(ARROW, at(30, 30));
    canvas.finish();

    assert_eq!(
        canvas.marks(),
        [Mark::Arrow { color: RED, width: 4, from: px(1, 1), to: px(21, 1) }]
    );
}

#[test]
fn eraser_is_ordered_between_marks_and_can_be_undone() {
    let mut canvas = canvas();
    for tool in [PEN, ERASER, PEN] {
        canvas.begin(tool, at(20, 20));
        canvas.finish();
    }
    assert!(matches!(
        canvas.marks(),
        [Mark::Pen { .. }, Mark::Eraser { width: 20, .. }, Mark::Pen { .. }]
    ));

    canvas.undo();
    canvas.undo();
    assert!(matches!(canvas.marks(), [Mark::Pen { .. }]));
    canvas.undo();
    canvas.undo();
    assert!(canvas.marks().is_empty());
}

#[test]
fn undo_during_a_stroke_abandons_that_stroke() {
    let mut canvas = canvas();
    canvas.begin(PEN, at(20, 20));
    canvas.finish();
    canvas.begin(PEN, at(30, 30));
    canvas.undo();
    canvas.extend(at(40, 40));
    assert_eq!(
        canvas.marks(),
        [Mark::Pen { color: RED, width: 4, points: vec![px(21, 21)] }]
    );
}

#[test]
fn strokes_cannot_start_outside_the_source() {
    let mut canvas = canvas();
    for outside in [at(9, 20), at(20, 9), at(110, 20), at(20, 60)] {
        canvas.begin(PEN, outside);
        canvas.extend(at(20, 20));
        canvas.finish();
    }
    assert!(canvas.marks().is_empty());
}
