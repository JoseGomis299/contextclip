//! Drawing tools beyond pen/arrow/eraser: highlighter, line, rectangle,
//! ellipse, clear-all, redo, Shift constraints and the brush footprint.

use std::time::Duration;

use recorder_interaction::{
    Color, ComposedFrame, FramePoint, FrozenCanvas, HIGHLIGHTER_ALPHA, Mark, PixelRect, PreviewPoint, PreviewRect,
    RgbaLayer, Size, Tool, brush_covers, render_marks,
};

const RED: Color = Color { r: 255, g: 0, b: 0 };
const YELLOW: Color = Color { r: 255, g: 210, b: 0 };
const PEN: Tool = Tool::Pen { color: RED, width: 4 };
const ERASER: Tool = Tool::Eraser { width: 20 };
const LINE: Tool = Tool::Line { color: RED, width: 4 };
const ARROW: Tool = Tool::Arrow { color: RED, width: 4 };
const RECT: Tool = Tool::Rectangle { color: RED, width: 4 };
const ELLIPSE: Tool = Tool::Ellipse { color: RED, width: 4 };
const HIGHLIGHTER: Tool = Tool::Highlighter { color: YELLOW, width: 10 };

fn px(x: u32, y: u32) -> FramePoint {
    FramePoint { x, y }
}

fn at(x: i32, y: i32) -> PreviewPoint {
    PreviewPoint { x, y }
}

/// A 200x100 frame shown one-to-one at the origin.
fn canvas_of(width: u32, height: u32) -> FrozenCanvas<()> {
    let size = Size::new(width, height).unwrap();
    FrozenCanvas::new(ComposedFrame { id: 1, media_time: Duration::ZERO, size, image: () }, PreviewRect::new(0, 0, size))
}

fn canvas() -> FrozenCanvas<()> {
    canvas_of(200, 100)
}

fn inside(r: PixelRect, x: u32, y: u32) -> bool {
    (r.x..r.x + r.width).contains(&x) && (r.y..r.y + r.height).contains(&y)
}

/// Every pixel that changed from `before` lies in one of `regions`.
fn assert_regions_cover(before: &RgbaLayer, after: &RgbaLayer, regions: &[PixelRect]) {
    let size = after.size();
    for r in regions {
        assert!(r.width > 0 && r.height > 0 && r.x + r.width <= size.width() && r.y + r.height <= size.height(), "{r:?}");
    }
    for y in 0..size.height() {
        for x in 0..size.width() {
            if before.pixel(x, y) != after.pixel(x, y) {
                assert!(regions.iter().any(|r| inside(*r, x, y)), "changed pixel {x},{y} outside {regions:?}");
            }
        }
    }
}

#[test]
fn rectangle_is_a_square_cornered_outline_of_the_stroke_width() {
    let mark = Mark::Rectangle { color: RED, width: 4, from: px(60, 40), to: px(20, 10) };
    let layer = render_marks(&[mark], Size::new(100, 60).unwrap());
    for y in 0..60 {
        for x in 0..100 {
            let (fx, fy) = (f64::from(x), f64::from(y));
            let outer = (18.0..=62.0).contains(&fx) && (8.0..=42.0).contains(&fy);
            let hole = fx > 22.0 && fx < 58.0 && fy > 12.0 && fy < 38.0;
            let expected = if outer && !hole { [255, 0, 0, 255] } else { [0; 4] };
            assert_eq!(layer.pixel(x, y), Some(expected), "pixel {x},{y}");
        }
    }
}

#[test]
fn ellipse_is_an_outline_inscribed_in_its_corners() {
    let (from, to, width) = (px(10, 10), px(90, 50), 4u32);
    let layer = render_marks(&[Mark::Ellipse { color: RED, width, from, to }], Size::new(100, 60).unwrap());
    let (cx, cy, a, b, r) = (50.0, 30.0, 40.0, 20.0, 2.0);
    for y in 0..60 {
        for x in 0..100 {
            let (dx, dy) = (f64::from(x) - cx, f64::from(y) - cy);
            let within = |a: f64, b: f64| (dx / a) * (dx / a) + (dy / b) * (dy / b);
            let expected = within(a + r, b + r) <= 1.0 && within(a - r, b - r) >= 1.0;
            let rgba = if expected { [255, 0, 0, 255] } else { [0; 4] };
            assert_eq!(layer.pixel(x, y), Some(rgba), "pixel {x},{y}");
        }
    }
    assert_eq!(layer.pixel(50, 30), Some([0; 4]), "outline only, never filled");
    assert_eq!(layer.pixel(10, 30), Some([255, 0, 0, 255]));
}

#[test]
fn a_line_paints_exactly_like_a_two_point_pen_stroke() {
    let size = Size::new(100, 60).unwrap();
    let line = render_marks(&[Mark::Line { color: RED, width: 5, from: px(3, 50), to: px(90, 7) }], size);
    let pen = render_marks(&[Mark::Pen { color: RED, width: 5, points: vec![px(3, 50), px(90, 7)] }], size);
    assert_eq!(line, pen);
}

#[test]
fn highlighter_is_translucent_uniform_within_a_mark_and_blends_over_ink() {
    let size = Size::new(100, 60).unwrap();
    let ink = Mark::Pen { color: RED, width: 4, points: vec![px(50, 0), px(50, 59)] };
    // Doubles back over itself: overlapping segments must not darken.
    let highlight = Mark::Highlighter { color: YELLOW, width: 10, points: vec![px(10, 30), px(90, 30), px(20, 30), px(20, 31)] };
    let layer = render_marks(&[ink, highlight], size);
    assert_eq!(layer.pixel(30, 30), Some([255, 210, 0, HIGHLIGHTER_ALPHA]));
    assert_eq!(layer.pixel(20, 31), Some([255, 210, 0, HIGHLIGHTER_ALPHA]));
    // Over opaque red ink: straight-alpha over, still opaque.
    let a = u32::from(HIGHLIGHTER_ALPHA);
    let mix = |top: u32, bottom: u32| ((top * a + bottom * (255 - a) + 127) / 255) as u8;
    assert_eq!(layer.pixel(50, 30), Some([mix(255, 255), mix(210, 0), 0, 255]));
    assert_eq!(layer.pixel(50, 10), Some([255, 0, 0, 255]), "ink outside the highlight is untouched");
    assert_eq!(layer.pixel(30, 40), Some([0; 4]));

    let erased = render_marks(&[Mark::Highlighter { color: YELLOW, width: 10, points: vec![px(10, 30), px(90, 30)] },
        Mark::Eraser { width: 200, points: vec![px(50, 30)] }], size);
    assert!(erased.pixels().iter().all(|&b| b == 0), "the eraser removes highlights exactly");
}

#[test]
fn brush_footprint_is_exactly_the_dot_the_pen_and_eraser_paint() {
    let size = Size::new(80, 80).unwrap();
    let center = px(40, 40);
    for width in [1, 2, 3, 4, 5, 6, 8, 11, 24, 33] {
        let dot = render_marks(&[Mark::Pen { color: RED, width, points: vec![center] }], size);
        let ink = render_marks(&[Mark::Pen { color: RED, width: 80, points: vec![center] }], size);
        let rub = render_marks(&[Mark::Pen { color: RED, width: 80, points: vec![center] }, Mark::Eraser { width, points: vec![center] }], size);
        for y in 0..80 {
            for x in 0..80 {
                let covered = brush_covers(center, width, px(x, y));
                assert_eq!(dot.pixel(x, y).unwrap()[3] == 255, covered, "pen width {width} at {x},{y}");
                assert_eq!(rub.pixel(x, y) != ink.pixel(x, y), covered, "eraser width {width} at {x},{y}");
            }
        }
    }
}

#[test]
fn shapes_follow_the_pointer_and_shift_constrains_them() {
    let mut canvas = canvas();
    canvas.begin(RECT, at(20, 20));
    canvas.extend_constrained(at(50, 30), true);
    canvas.finish();
    canvas.begin(ELLIPSE, at(100, 50));
    canvas.extend_constrained(at(90, 10), true);
    canvas.finish();
    // A square near the edge shrinks to stay square inside the frame.
    canvas.begin(RECT, at(190, 90));
    canvas.extend_constrained(at(250, 60), true);
    canvas.finish();
    // Unconstrained follows the pointer exactly.
    canvas.begin(RECT, at(10, 10));
    canvas.extend_constrained(at(30, 15), false);
    canvas.finish();
    assert_eq!(canvas.marks(), [
        Mark::Rectangle { color: RED, width: 4, from: px(20, 20), to: px(50, 50) },
        Mark::Ellipse { color: RED, width: 4, from: px(100, 50), to: px(60, 10) },
        Mark::Rectangle { color: RED, width: 4, from: px(190, 90), to: px(199, 81) },
        Mark::Rectangle { color: RED, width: 4, from: px(10, 10), to: px(30, 15) },
    ]);
}

#[test]
fn shift_snaps_lines_and_arrows_to_45_degrees_but_not_freehand() {
    let mut canvas = canvas();
    for (tool, to) in [(LINE, at(80, 34)), (LINE, at(45, 90)), (ARROW, at(60, 57)), (PEN, at(80, 34))] {
        canvas.begin(tool, at(40, 40));
        canvas.extend_constrained(to, true);
        canvas.finish();
    }
    assert_eq!(canvas.marks(), [
        Mark::Line { color: RED, width: 4, from: px(40, 40), to: px(80, 40) },
        Mark::Line { color: RED, width: 4, from: px(40, 40), to: px(40, 90) },
        Mark::Arrow { color: RED, width: 4, from: px(40, 40), to: px(60, 60) },
        Mark::Pen { color: RED, width: 4, points: vec![px(40, 40), px(80, 34)] },
    ]);
}

#[test]
fn pressing_shift_mid_drag_reshapes_the_active_shape_in_place() {
    let mut canvas = canvas();
    canvas.begin(RECT, at(20, 20));
    canvas.extend_constrained(at(60, 30), false);
    canvas.take_damage_regions();
    let before = canvas.layer().clone();
    canvas.extend_constrained(at(60, 30), true);
    assert_eq!(canvas.marks(), [Mark::Rectangle { color: RED, width: 4, from: px(20, 20), to: px(60, 60) }]);
    assert_eq!(canvas.layer(), &render_marks(canvas.marks(), canvas.base().size));
    let regions = canvas.take_damage_regions();
    assert_regions_cover(&before, canvas.layer(), &regions);
}

#[test]
fn clicking_a_shape_tool_without_dragging_leaves_nothing_and_keeps_redo() {
    let mut canvas = canvas();
    canvas.begin(PEN, at(20, 20));
    canvas.finish();
    canvas.undo();
    assert!(canvas.can_redo());
    for tool in [LINE, ARROW, RECT, ELLIPSE] {
        canvas.begin(tool, at(50, 50));
        assert!(!canvas.can_redo(), "redo waits while a mark is being drawn");
        canvas.finish();
        assert!(canvas.marks().is_empty());
        assert!(canvas.layer().pixels().iter().all(|&b| b == 0));
        assert!(canvas.can_redo(), "{tool:?} click must not discard redo");
    }
}

#[test]
fn redo_restores_undone_marks_exactly_and_a_new_mark_discards_redo() {
    let mut canvas = canvas();
    for tool in [PEN, HIGHLIGHTER, ERASER, RECT] {
        canvas.begin(tool, at(20, 20));
        canvas.extend(at(70, 40));
        canvas.finish();
    }
    let full = canvas.layer().clone();
    let marks = canvas.marks().to_vec();
    assert!(canvas.can_undo() && !canvas.can_redo());
    for _ in 0..4 {
        canvas.undo();
    }
    assert!(!canvas.can_undo() && canvas.can_redo());
    for _ in 0..4 {
        canvas.take_damage_regions();
        let before = canvas.layer().clone();
        assert!(canvas.redo());
        assert_eq!(canvas.layer(), &render_marks(canvas.marks(), canvas.base().size));
        let regions = canvas.take_damage_regions();
        assert!(!regions.contains(&PixelRect { x: 0, y: 0, width: 200, height: 100 }), "redo repaints only the mark");
        assert_regions_cover(&before, canvas.layer(), &regions);
    }
    assert!(!canvas.redo());
    assert_eq!(canvas.marks(), marks.as_slice());
    assert_eq!(canvas.layer(), &full);

    canvas.undo();
    canvas.begin(PEN, at(5, 5));
    canvas.finish();
    assert!(!canvas.can_redo());
    assert!(!canvas.redo());
}

#[test]
fn undo_mid_stroke_can_be_redone() {
    let mut canvas = canvas();
    canvas.begin(PEN, at(20, 20));
    canvas.extend(at(40, 30));
    canvas.undo();
    assert!(canvas.marks().is_empty());
    assert!(canvas.redo());
    assert_eq!(canvas.marks(), [Mark::Pen { color: RED, width: 4, points: vec![px(20, 20), px(40, 30)] }]);
}

#[test]
fn clear_all_is_one_undoable_mark() {
    let mut canvas = canvas();
    assert!(!canvas.clear(), "nothing to clear");
    assert!(canvas.marks().is_empty());
    canvas.begin(PEN, at(20, 20));
    canvas.extend(at(60, 60));
    // Clear also finishes the stroke in progress.
    assert!(canvas.has_ink() && canvas.can_clear());
    let ink = canvas.layer().clone();
    canvas.take_damage();
    assert!(canvas.clear());
    assert_eq!(canvas.take_damage(), Some(PixelRect { x: 0, y: 0, width: 200, height: 100 }));
    assert!(canvas.layer().pixels().iter().all(|&b| b == 0));
    assert!(!canvas.has_ink() && !canvas.can_clear());
    assert!(!canvas.clear(), "a second clear adds nothing");
    assert_eq!(canvas.marks().len(), 2);
    assert_eq!(canvas.marks()[1], Mark::Clear);

    canvas.undo();
    assert_eq!(canvas.layer(), &ink);
    assert!(canvas.has_ink());
    assert!(canvas.redo());
    assert!(canvas.layer().pixels().iter().all(|&b| b == 0));
    // Marks after a clear draw normally and replay identically.
    canvas.begin(HIGHLIGHTER, at(10, 10));
    canvas.extend(at(30, 10));
    canvas.finish();
    assert_eq!(canvas.layer(), &render_marks(canvas.marks(), canvas.base().size));
}

#[test]
fn every_tool_keeps_retained_pixels_equal_to_replay_with_covering_damage() {
    let mut canvas = canvas();
    let blue = Color { r: 0, g: 0, b: 255 };
    let tools = [
        PEN, HIGHLIGHTER, Tool::Highlighter { color: blue, width: 7 }, LINE, RECT, ELLIPSE, ERASER, ARROW,
        Tool::Rectangle { color: blue, width: 1 }, Tool::Ellipse { color: blue, width: 9 }, Tool::Line { color: blue, width: 2 },
    ];
    let mut previous = canvas.layer().clone();
    let mut check = |canvas: &mut FrozenCanvas<()>| {
        let regions = canvas.take_damage_regions();
        assert_eq!(canvas.layer(), &render_marks(canvas.marks(), canvas.base().size));
        assert_regions_cover(&previous, canvas.layer(), &regions);
        assert_eq!(canvas.take_damage(), None);
        previous = canvas.layer().clone();
    };
    for tool in tools {
        canvas.begin(tool, at(30, 30));
        check(&mut canvas);
        for (point, shift) in [(at(120, 70), false), (at(120, 70), true), (at(25, 80), false), (at(400, -9), true), (at(31, 30), false)] {
            canvas.extend_constrained(point, shift);
            check(&mut canvas);
        }
        canvas.finish();
        check(&mut canvas);
    }
    canvas.undo();
    check(&mut canvas);
    assert!(canvas.redo());
    check(&mut canvas);
}

#[test]
fn dragging_large_shapes_at_1080p_damages_a_fraction_of_their_box() {
    let mut canvas = canvas_of(1920, 1080);
    for (tool, from, tips) in [
        (LINE, at(20, 20), [at(1900, 1060), at(1890, 1040)]),
        (ARROW, at(20, 20), [at(1900, 1060), at(1890, 1040)]),
        (RECT, at(100, 100), [at(1800, 1000), at(1790, 990)]),
        (ELLIPSE, at(100, 100), [at(1800, 1000), at(1790, 990)]),
    ] {
        canvas.begin(tool, from);
        canvas.extend(tips[0]);
        canvas.take_damage_regions();
        let before = canvas.layer().clone();
        canvas.extend(tips[1]);
        let regions = canvas.take_damage_regions();
        assert_regions_cover(&before, canvas.layer(), &regions);
        let area: u64 = regions.iter().map(|r| u64::from(r.width) * u64::from(r.height)).sum();
        let bounds = canvas.take_damage();
        assert_eq!(bounds, None, "regions and bounds drain the same damage");
        println!("{tool:?}: {area} damaged pixels in {} regions", regions.len());
        assert!(area < 1920 * 1080 / 4, "{tool:?} damaged {area} pixels, close to the whole frame");
        canvas.finish();
        assert_eq!(canvas.layer(), &render_marks(canvas.marks(), canvas.base().size));
    }
}

#[test]
fn frame_point_reports_where_a_press_would_start() {
    let size = Size::new(200, 100).unwrap();
    let canvas = FrozenCanvas::new(
        ComposedFrame { id: 1, media_time: Duration::ZERO, size, image: () },
        PreviewRect::new(10, 10, Size::new(100, 50).unwrap()),
    );
    assert_eq!(canvas.frame_point(at(20, 20)), Some(px(21, 21)));
    assert_eq!(canvas.frame_point(at(9, 20)), None);
    assert_eq!(canvas.frame_point(at(109, 59)), Some(px(199, 99)));
}
