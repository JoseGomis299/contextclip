use std::time::{Duration, Instant};

use recorder_app::input_hud::{InputHudState, KeyToken, MouseButton, render_input_hud};
use recorder_app::mapping::SourceMapping;
use recorder_app::pixels::{blend_over, blend_stack, premultiplied_bgra, premultiply_into, window_layer_is_video_layer};
use recorder_app::sources::ScreenRect;
use recorder_interaction::{FramePoint, RgbaLayer, Size};

fn layer(pixels: Vec<u8>) -> RgbaLayer {
    RgbaLayer::from_pixels(Size::new(2, 1).unwrap(), pixels).unwrap()
}

#[test]
fn straight_rgba_becomes_premultiplied_bgra() {
    let source = layer(vec![255, 128, 0, 255, 200, 100, 50, 128]);
    assert_eq!(premultiplied_bgra(&source), [0, 128, 255, 255, 25, 50, 100, 128]);
}

/// Every (channel, alpha) pair, so a fast path can never drift from the formula.
fn every_value() -> (RgbaLayer, Vec<u8>) {
    let mut pixels = Vec::with_capacity(256 * 256 * 4);
    for a in 0..=255u8 {
        for c in 0..=255u8 {
            pixels.extend_from_slice(&[c, 255 - c, c / 2, a]);
        }
    }
    let expected = formula(&pixels);
    (RgbaLayer::from_pixels(Size::new(256, 256).unwrap(), pixels).unwrap(), expected)
}

fn formula(pixels: &[u8]) -> Vec<u8> {
    pixels
        .chunks_exact(4)
        .flat_map(|p| {
            let m = |c: u8| ((u32::from(c) * u32::from(p[3]) + 127) / 255) as u8;
            [m(p[2]), m(p[1]), m(p[0]), p[3]]
        })
        .collect()
}

#[test]
fn premultiplied_bgra_keeps_its_rounding_for_every_value() {
    let (source, expected) = every_value();
    assert_eq!(premultiplied_bgra(&source), expected);
}

#[test]
fn premultiplying_into_a_reused_buffer_overwrites_every_byte_identically() {
    let (source, expected) = every_value();
    let mut reused = vec![0xAB; expected.len()];
    premultiply_into(&source, &mut reused);
    assert_eq!(reused, expected);

    // Widths that are not a multiple of four pixels, mixing clear and painted runs.
    for width in 1..=9u32 {
        let pixels: Vec<u8> = (0..width * 4).map(|i| if i % 4 == 3 && i % 12 == 3 { 0 } else { (i * 37 % 256) as u8 }).collect();
        let odd = RgbaLayer::from_pixels(Size::new(width, 1).unwrap(), pixels.clone()).unwrap();
        let mut out = vec![0xCD; pixels.len()];
        premultiply_into(&odd, &mut out);
        assert_eq!(out, formula(&pixels), "width {width}");
        assert_eq!(premultiplied_bgra(&odd), formula(&pixels), "width {width}");
    }
}

#[test]
fn one_render_serves_window_and_video_only_when_they_map_one_to_one() {
    let bounds = ScreenRect { x: 100, y: 50, width: 320, height: 200 };
    let size = Size::new(320, 200).unwrap();
    let video = SourceMapping::new(bounds, size);
    let window = SourceMapping::new(bounds, size);
    assert!(window_layer_is_video_layer(&window, size, &video));
    // Every screen pixel, on or off the source, maps to the same layer pixel.
    for y in (bounds.y - 3..bounds.y + 203).step_by(7) {
        for x in (bounds.x - 3..bounds.x + 323).step_by(5) {
            assert_eq!(window.to_window(x, y).map(|(x, y)| FramePoint { x, y }), video.to_frame(x, y));
        }
    }
    let mut hud = InputHudState::default();
    let now = Instant::now();
    hud.push_click(260, 120, MouseButton::Left, now);
    hud.push_key(KeyToken::Char('k'), now);
    let later = now + Duration::from_millis(100);
    let on_window = render_input_hud(&hud, later, size, |x, y| window.to_window(x, y).map(|(x, y)| FramePoint { x, y }));
    let in_video = render_input_hud(&hud, later, video.frame(), |x, y| video.to_frame(x, y));
    assert_eq!(on_window, in_video);
    assert!(on_window.pixels().chunks_exact(4).any(|px| px[3] > 0), "the HUD drew something");

    // Moved source, scaled frame or a differently sized window each need their own render.
    let moved = SourceMapping::new(ScreenRect { x: 101, ..bounds }, size);
    assert!(!window_layer_is_video_layer(&moved, size, &video));
    let scaled = SourceMapping::new(bounds, Size::new(640, 400).unwrap());
    assert!(!window_layer_is_video_layer(&window, size, &scaled));
    assert!(!window_layer_is_video_layer(&window, Size::new(321, 200).unwrap(), &video));
}

/// The straight-alpha `over` the recorder has always used, one pixel.
fn reference_over(b: &[u8], t: &[u8]) -> [u8; 4] {
    let (ta, ba) = (u32::from(t[3]), u32::from(b[3]));
    let below = ba * (255 - ta);
    let alpha_255 = ta * 255 + below;
    if alpha_255 == 0 {
        return [0; 4];
    }
    let c = |i: usize| ((u32::from(t[i]) * ta * 255 + u32::from(b[i]) * below + alpha_255 / 2) / alpha_255) as u8;
    [c(0), c(1), c(2), ((alpha_255 + 127) / 255) as u8]
}

fn reference_blend(bottom: &RgbaLayer, top: &RgbaLayer) -> RgbaLayer {
    if bottom.size() != top.size() {
        return top.clone();
    }
    let pixels = bottom.pixels().chunks_exact(4).zip(top.pixels().chunks_exact(4)).flat_map(|(b, t)| reference_over(b, t)).collect();
    RgbaLayer::from_pixels(top.size(), pixels).unwrap()
}

/// Every (bottom alpha, top alpha) pair, with colour also under clear alpha.
fn alpha_pairs(seed: u8) -> (RgbaLayer, RgbaLayer) {
    let (mut bottom, mut top) = (Vec::new(), Vec::new());
    for ba in 0..=255u8 {
        for ta in 0..=255u8 {
            bottom.extend_from_slice(&[ba ^ seed, ta, seed, ba]);
            top.extend_from_slice(&[ta, seed.wrapping_mul(3), ba, ta]);
        }
    }
    let size = Size::new(256, 256).unwrap();
    (RgbaLayer::from_pixels(size, bottom).unwrap(), RgbaLayer::from_pixels(size, top).unwrap())
}

#[test]
fn blend_over_matches_the_reference_for_every_alpha_pair() {
    for seed in [0, 7, 200] {
        let (bottom, top) = alpha_pairs(seed);
        assert_eq!(blend_over(&bottom, &top), reference_blend(&bottom, &top), "seed {seed}");
    }
}

#[test]
fn a_layer_stack_composites_exactly_like_blending_one_layer_at_a_time() {
    let (a, b) = alpha_pairs(7);
    let (c, d) = alpha_pairs(91);
    let fold = |layers: &[&RgbaLayer]| {
        let mut combined: Option<RgbaLayer> = None;
        for layer in layers {
            combined = Some(match combined {
                Some(bottom) => reference_blend(&bottom, layer),
                None => (*layer).clone(),
            });
        }
        combined
    };
    assert_eq!(blend_stack(&[]), None);
    assert_eq!(blend_stack(&[&a]), Some(a.clone()));
    assert_eq!(blend_stack(&[&a, &b]), fold(&[&a, &b]));
    assert_eq!(blend_stack(&[&a, &b, &c, &d]), fold(&[&a, &b, &c, &d]));
    // A size change keeps only the layers from the last mismatch up, like the fold.
    let small = layer(vec![1, 2, 3, 128, 4, 5, 6, 0]);
    assert_eq!(blend_stack(&[&a, &small, &b, &c]), fold(&[&a, &small, &b, &c]));
    assert_eq!(blend_stack(&[&a, &b, &small]), Some(small.clone()));
}

/// Stacking four 1080p layers: before (clone, then a fresh layer per blend)
/// vs after. Timing only; run with `--release -- --ignored --nocapture`.
#[test]
#[ignore = "micro-benchmark"]
fn bench_layer_stack_at_1080p() {
    let size = Size::new(1920, 1080).unwrap();
    let make = |at: usize, rgba: [u8; 4]| {
        let mut pixels = vec![0u8; 1920 * 1080 * 4];
        pixels[at * 4..at * 4 + 40_000].chunks_exact_mut(4).for_each(|px| px.copy_from_slice(&rgba));
        RgbaLayer::from_pixels(size, pixels).unwrap()
    };
    let layers = [make(0, [0, 200, 0, 255]), make(500_000, [9, 9, 9, 128]), make(900_000, [255, 0, 0, 200]), make(1_500_000, [1, 2, 3, 255])];
    let refs: Vec<&RgbaLayer> = layers.iter().collect();
    const RUNS: u32 = 10;
    let started = Instant::now();
    for _ in 0..RUNS {
        let mut combined: Option<RgbaLayer> = None;
        for layer in &refs {
            combined = Some(match combined {
                Some(bottom) => reference_blend(&bottom, layer),
                None => (*layer).clone(),
            });
        }
        std::hint::black_box(combined);
    }
    let before = started.elapsed() / RUNS;
    let started = Instant::now();
    for _ in 0..RUNS {
        std::hint::black_box(blend_stack(&refs));
    }
    let after = started.elapsed() / RUNS;
    println!("four-layer stack at 1080p: before {before:?}, after {after:?}");
}

#[test]
fn top_layer_blends_over_bottom_in_straight_alpha() {
    let bottom = layer(vec![255, 0, 0, 255, 0, 0, 255, 255]);
    let top = layer(vec![0, 0, 0, 0, 0, 255, 0, 255]);
    assert_eq!(blend_over(&bottom, &top).pixels(), [255, 0, 0, 255, 0, 255, 0, 255]);

    let half = layer(vec![0, 0, 255, 128, 0, 0, 0, 0]);
    let transparent = RgbaLayer::new(Size::new(2, 1).unwrap());
    assert_eq!(blend_over(&transparent, &half).pixels(), half.pixels());
}
