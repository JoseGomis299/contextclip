use recorder_app::pixels::{blend_over, premultiplied_bgra};
use recorder_interaction::{RgbaLayer, Size};

fn layer(pixels: Vec<u8>) -> RgbaLayer {
    RgbaLayer::from_pixels(Size::new(2, 1).unwrap(), pixels).unwrap()
}

#[test]
fn straight_rgba_becomes_premultiplied_bgra() {
    let source = layer(vec![255, 128, 0, 255, 200, 100, 50, 128]);
    assert_eq!(premultiplied_bgra(&source), [0, 128, 255, 255, 25, 50, 100, 128]);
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
