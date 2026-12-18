use std::rc::Rc;
use std::time::Duration;

use recorder_interaction::{
    AnnotationSurface, Color, ComposedFrame, FramePoint, FrozenCanvas, Mark, PreviewPoint,
    PixelRect, PreviewRect, Size, Tool, render_marks,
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
fn retained_pixels_match_full_replay_and_damage_contains_every_changed_pixel() {
    let mut canvas = canvas();
    let mut previous = render_marks(&[], canvas.base().size);
    let mut check = |canvas: &mut FrozenCanvas<_>| {
        let expected = render_marks(canvas.marks(), canvas.base().size);
        let damage = canvas.take_damage();
        assert_eq!(canvas.layer(), &expected);
        assert_eq!(canvas.take_damage(), None);
        for y in 0..expected.size().height() {
            for x in 0..expected.size().width() {
                if expected.pixel(x, y) != previous.pixel(x, y) {
                    assert!(damage.is_some_and(|r| (r.x..r.x + r.width).contains(&x) && (r.y..r.y + r.height).contains(&y)), "missing damage at {x},{y}");
                }
            }
        }
        previous = expected;
        damage
    };

    let contrasting_arrow = Tool::Arrow { color: Color { r: 0, g: 0, b: 255 }, width: 4 };
    for tool in [PEN, ERASER, PEN, contrasting_arrow] {
        canvas.begin(tool, at(20, 20));
        check(&mut canvas);
        canvas.extend(at(46, 22));
        check(&mut canvas);
        canvas.extend(at(46, 22));
        assert_eq!(check(&mut canvas), None);
        // Replace a long arrow with a shorter one, then clamp outside the frame.
        canvas.extend(at(19, 20));
        check(&mut canvas);
        canvas.extend(at(500, 60));
        check(&mut canvas);
        canvas.finish();
        assert_eq!(check(&mut canvas), None);
    }
    canvas.begin(ARROW, at(10, 10));
    check(&mut canvas);
    canvas.begin(PEN, at(9, 10)); // implicit finish drops the zero-length arrow
    check(&mut canvas);
    canvas.begin(ERASER, at(20, 20));
    check(&mut canvas);
    canvas.undo(); // undo also abandons an active eraser and restores the underlying ink
    check(&mut canvas);
    for _ in 0..4 {
        canvas.undo();
        check(&mut canvas);
    }
    canvas.undo();
    assert_eq!(check(&mut canvas), None);
}

#[test]
fn a_short_pen_move_dirties_only_one_segment_after_a_long_stroke() {
    let size = Size::new(1920, 1080).unwrap();
    let mut canvas = FrozenCanvas::new(ComposedFrame { size, ..frame(1) }, PreviewRect::new(0, 0, size));
    canvas.begin(PEN, at(10, 50));
    for x in 11..1010 {
        canvas.extend(at(x, 50));
    }
    canvas.take_damage();
    canvas.extend(at(1010, 50));
    assert_eq!(canvas.take_damage(), Some(PixelRect { x: 1007, y: 48, width: 6, height: 5 }));
    assert_eq!(canvas.marks(), [Mark::Pen { color: RED, width: 4, points: (10..=1010).map(|x| px(x, 50)).collect() }]);
    assert_eq!(canvas.layer(), &render_marks(canvas.marks(), size));
}

#[test]
fn clipped_diagonal_drags_keep_the_same_damage_and_underlay() {
    let size = Size::new(320, 240).unwrap();
    let mut canvas = FrozenCanvas::new(ComposedFrame { size, ..frame(1) }, PreviewRect::new(0, 0, size));
    let full = Some(PixelRect { x: 0, y: 0, width: 320, height: 240 });
    let check_draw = |canvas: &mut FrozenCanvas<_>| {
        assert_eq!(canvas.take_damage(), full);
        assert_eq!(canvas.layer(), &render_marks(canvas.marks(), size));
    };
    canvas.begin(PEN, at(0, 0));
    canvas.extend(at(400, 400));
    canvas.finish();
    check_draw(&mut canvas);
    let ink = canvas.layer().clone();

    canvas.begin(ERASER, at(319, 0));
    canvas.extend(at(-40, 400));
    canvas.finish();
    check_draw(&mut canvas);
    assert_eq!(canvas.layer().pixel(160, 120), Some([0; 4]));
    assert_eq!(canvas.layer().pixel(0, 0), Some([255, 0, 0, 255]));
    let erased = canvas.layer().clone();

    let blue_arrow = Tool::Arrow { color: Color { r: 0, g: 0, b: 255 }, width: 4 };
    canvas.begin(blue_arrow, at(0, 0));
    canvas.extend(at(400, 400));
    check_draw(&mut canvas);
    assert_eq!(canvas.layer().pixel(160, 120), Some([0, 0, 255, 255]));
    canvas.extend(at(400, -40));
    check_draw(&mut canvas);
    assert_eq!(canvas.layer().pixel(160, 120), Some([0; 4]));
    canvas.undo();
    assert_eq!(canvas.take_damage(), full);
    assert_eq!(canvas.layer(), &erased);
    canvas.undo();
    assert_eq!(canvas.take_damage(), full);
    assert_eq!(canvas.layer(), &ink);
}

#[test]
#[ignore = "micro-benchmark"]
fn bench_canvas_moves_at_1080p() {
    use std::hint::black_box;
    use std::time::Instant;

    let size = Size::new(1920, 1080).unwrap();
    for (name, tool, start, tips, moves) in [
        ("long diagonal arrow", ARROW, at(20, 20), [at(1900, 1060), at(1890, 1040)], 80),
        ("short pen", PEN, at(100, 100), [at(100, 100), at(102, 102)], 100_000),
        ("long diagonal line", Tool::Line { color: RED, width: 4 }, at(20, 20), [at(1900, 1060), at(1890, 1040)], 80),
        ("large rectangle", Tool::Rectangle { color: RED, width: 4 }, at(100, 100), [at(1800, 1000), at(1790, 990)], 80),
        ("large ellipse", Tool::Ellipse { color: RED, width: 4 }, at(100, 100), [at(1800, 1000), at(1790, 990)], 80),
        ("short highlighter", Tool::Highlighter { color: RED, width: 24 }, at(100, 100), [at(100, 100), at(102, 102)], 100_000),
    ] {
        let mut samples = [Duration::ZERO; 5];
        for sample in &mut samples {
            let mut canvas = FrozenCanvas::new(ComposedFrame { size, ..frame(1) }, PreviewRect::new(0, 0, size));
            canvas.begin(tool, start);
            for i in 1..=32 {
                canvas.extend(tips[i % 2]);
            }
            canvas.take_damage();
            let start = Instant::now();
            for i in 1..=moves {
                canvas.extend(black_box(tips[i as usize % 2]));
                black_box(canvas.take_damage());
            }
            *sample = start.elapsed() / moves;
            black_box(canvas.layer());
        }
        samples.sort_unstable();
        println!("1080p {name}: {:?}/move (median of {} samples of {moves} moves)", samples[2], samples.len());
    }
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
