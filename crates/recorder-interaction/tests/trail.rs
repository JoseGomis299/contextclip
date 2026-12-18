use std::time::Duration;

use recorder_interaction::{FramePoint, Size, TRAIL_COLOR, TRAIL_LIFETIME, TRAIL_WIDTH, render_trail};

#[test]
fn diagonal_trail_matches_the_full_scan_at_every_pixel() {
    let size = Size::new(347, 251).unwrap();
    let point = |x, y, age| (FramePoint { x, y }, Duration::from_millis(age));
    let fixtures = [
        [point(0, 0, 120), point(349, 180, 51), point(29, 246, 390), point(345, 3, 600)],
        [point(94, 257, 330), point(3, 1, 0), point(335, 30, 240), point(9, 0, 255)],
        [point(u32::MAX, u32::MAX, 125), point(2, 1, 55), point(3, 1, 500), point(3, 1, 900)],
    ];

    for (i, points) in fixtures.iter().enumerate() {
        let layer = render_trail(points, size);
        for y in 0..size.height() {
            for x in 0..size.width() {
                // Reference scans the whole layer, using the original distance and age rules.
                let alpha = |a: &(FramePoint, Duration), b: &(FramePoint, Duration)| {
                    let (ax, ay) = (f64::from(a.0.x), f64::from(a.0.y));
                    let (dx, dy) = (f64::from(b.0.x) - ax, f64::from(b.0.y) - ay);
                    let (px, py) = (f64::from(x), f64::from(y));
                    let len2 = dx * dx + dy * dy;
                    let t = if len2 == 0.0 { 0.0 } else { (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0) };
                    let (rx, ry) = (px - (ax + t * dx), py - (ay + t * dy));
                    let radius = f64::from(TRAIL_WIDTH) / 2.0;
                    if rx * rx + ry * ry > radius * radius {
                        return 0;
                    }
                    let life = 1.0 - a.1.max(b.1).as_secs_f64() / TRAIL_LIFETIME.as_secs_f64();
                    (life * 255.0).round().clamp(0.0, 255.0) as u8
                };
                let opacity = points.iter().map(|p| alpha(p, p)).chain(points.windows(2).map(|p| alpha(&p[0], &p[1]))).max().unwrap();
                let expected = if opacity == 0 { [0; 4] } else { [TRAIL_COLOR.r, TRAIL_COLOR.g, TRAIL_COLOR.b, opacity] };
                assert_eq!(layer.pixel(x, y), Some(expected), "fixture {i}, pixel at {x},{y}");
            }
        }
    }
}
