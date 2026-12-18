use std::time::Duration;

use recorder_interaction::{Color, FramePoint, Mark, Size, TRAIL_LIFETIME, render_marks, render_trail};

const RED: Color = Color { r: 255, g: 0, b: 0 };
const BLUE: Color = Color { r: 0, g: 0, b: 255 };

fn size() -> Size {
    Size::new(100, 60).unwrap()
}

fn px(x: u32, y: u32) -> FramePoint {
    FramePoint { x, y }
}

fn pen(color: Color, width: u32, points: &[(u32, u32)]) -> Mark {
    Mark::Pen { color, width, points: points.iter().map(|&(x, y)| px(x, y)).collect() }
}

fn eraser(width: u32, points: &[(u32, u32)]) -> Mark {
    Mark::Eraser { width, points: points.iter().map(|&(x, y)| px(x, y)).collect() }
}

#[test]
fn layer_is_straight_rgba_row_major_and_transparent_without_marks() {
    let layer = render_marks(&[], size());
    assert_eq!(layer.size(), size());
    assert_eq!(layer.pixels().len(), 100 * 60 * 4);
    assert!(layer.pixels().iter().all(|&byte| byte == 0));
}

#[test]
fn layers_wrap_pixel_buffers_of_the_right_length_only() {
    let pixels = vec![1, 2, 3, 4, 5, 6, 7, 8];
    let layer = recorder_interaction::RgbaLayer::from_pixels(Size::new(2, 1).unwrap(), pixels.clone()).unwrap();
    assert_eq!(layer.pixel(1, 0), Some([5, 6, 7, 8]));
    assert_eq!(layer.into_pixels(), pixels);
    assert!(recorder_interaction::RgbaLayer::from_pixels(Size::new(2, 1).unwrap(), vec![0; 7]).is_none());
}

#[test]
fn pen_pixels_are_opaque_in_its_colour() {
    let layer = render_marks(&[pen(RED, 4, &[(10, 30), (50, 30)])], size());
    assert_eq!(layer.pixel(30, 30), Some([255, 0, 0, 255]));
    // Round cap reaches past the end point by half the width.
    assert_eq!(layer.pixel(51, 30), Some([255, 0, 0, 255]));
    assert_eq!(layer.pixel(30, 40), Some([0, 0, 0, 0]));
    // Row-major: pixel (30, 30) lives at (30 * width + 30) * 4.
    let index = (30 * 100 + 30) * 4;
    assert_eq!(&layer.pixels()[index..index + 4], &[255, 0, 0, 255]);
}

#[test]
fn single_point_pen_is_a_dot() {
    let layer = render_marks(&[pen(BLUE, 6, &[(20, 20)])], size());
    assert_eq!(layer.pixel(20, 20), Some([0, 0, 255, 255]));
    assert_eq!(layer.pixel(22, 20), Some([0, 0, 255, 255]));
    assert_eq!(layer.pixel(26, 20), Some([0, 0, 0, 0]));
}

#[test]
fn eraser_clears_earlier_marks_and_later_pen_shows_again() {
    let stroke = pen(RED, 4, &[(10, 30), (90, 30)]);
    let rub = eraser(10, &[(50, 10), (50, 50)]);

    let erased = render_marks(&[stroke.clone(), rub.clone()], size());
    assert_eq!(erased.pixel(50, 30), Some([0, 0, 0, 0]));
    assert_eq!(erased.pixel(20, 30), Some([255, 0, 0, 255]));

    let redrawn = render_marks(&[stroke, rub, pen(BLUE, 4, &[(50, 20), (50, 40)])], size());
    assert_eq!(redrawn.pixel(50, 30), Some([0, 0, 255, 255]));
}

#[test]
fn eraser_alone_leaves_the_layer_transparent() {
    let layer = render_marks(&[eraser(20, &[(10, 10), (80, 50)])], size());
    assert!(layer.pixels().iter().all(|&byte| byte == 0));
}

#[test]
fn arrow_draws_shaft_and_filled_head() {
    let arrow = Mark::Arrow { color: RED, width: 2, from: px(10, 30), to: px(80, 30) };
    let layer = render_marks(&[arrow], size());
    // Shaft.
    assert_eq!(layer.pixel(30, 30), Some([255, 0, 0, 255]));
    // Head is wider than the shaft near its base.
    assert_eq!(layer.pixel(70, 34), Some([255, 0, 0, 255]));
    assert_eq!(layer.pixel(70, 26), Some([255, 0, 0, 255]));
    assert_eq!(layer.pixel(30, 34), Some([0, 0, 0, 0]));
    // Tip reached, nothing beyond.
    assert_eq!(layer.pixel(79, 30), Some([255, 0, 0, 255]));
    assert_eq!(layer.pixel(84, 30), Some([0, 0, 0, 0]));
}

#[test]
fn out_of_bounds_points_are_clipped_without_panics() {
    let marks = [
        pen(RED, 8, &[(90, 30), (u32::MAX, u32::MAX)]),
        Mark::Arrow { color: BLUE, width: u32::MAX, from: px(5_000, 5), to: px(0, 0) },
        eraser(u32::MAX, &[(u32::MAX, 0)]),
        pen(RED, 0, &[(1_000, 1_000)]),
    ];
    let layer = render_marks(&marks, size());
    assert_eq!(layer.pixels().len(), 100 * 60 * 4);
    assert_eq!(layer.pixel(100, 0), None);
    assert_eq!(layer.pixel(0, 60), None);
}

#[test]
fn trail_alpha_decreases_with_age() {
    let points = [
        (px(10, 30), Duration::ZERO),
        (px(50, 30), TRAIL_LIFETIME / 3),
        (px(90, 30), TRAIL_LIFETIME * 2 / 3),
    ];
    let layer = render_trail(&points, size());
    let alpha = |x| layer.pixel(x, 30).unwrap()[3];
    assert!(alpha(10) > alpha(50), "{} vs {}", alpha(10), alpha(50));
    assert!(alpha(50) > alpha(90), "{} vs {}", alpha(50), alpha(90));
    assert!(alpha(90) > 0);
}

#[test]
fn expired_trail_points_are_not_drawn() {
    let layer = render_trail(&[(px(50, 30), TRAIL_LIFETIME)], size());
    assert!(layer.pixels().iter().all(|&byte| byte == 0));
}
