//! Pixel conversions between interaction layers and Win32 layered windows,
//! which want premultiplied BGRA.

use recorder_interaction::{PixelRect, RgbaLayer, Size};

use crate::backend::Frame;

fn mul(c: u8, a: u8) -> u8 {
    ((u32::from(c) * u32::from(a) + 127) / 255) as u8
}

fn premultiply(px: &[u8]) -> [u8; 4] {
    [mul(px[2], px[3]), mul(px[1], px[3]), mul(px[0], px[3]), px[3]]
}

/// Straight RGBA to premultiplied BGRA, same layout.
pub fn premultiplied_bgra(layer: &RgbaLayer) -> Vec<u8> {
    let mut out = Vec::with_capacity(layer.pixels().len());
    for px in layer.pixels().chunks_exact(4) {
        out.extend_from_slice(&premultiply(px));
    }
    out
}

/// `top` over `bottom`, both straight RGBA. Mismatched sizes keep `top`.
pub fn blend_over(bottom: &RgbaLayer, top: &RgbaLayer) -> RgbaLayer {
    if bottom.size() != top.size() {
        return top.clone();
    }
    let mut out = Vec::with_capacity(top.pixels().len());
    for (b, t) in bottom.pixels().chunks_exact(4).zip(top.pixels().chunks_exact(4)) {
        let (ta, ba) = (u32::from(t[3]), u32::from(b[3]));
        let below = ba * (255 - ta);
        let alpha_255 = ta * 255 + below;
        if alpha_255 == 0 {
            out.extend_from_slice(&[0; 4]);
            continue;
        }
        for i in 0..3 {
            let c = u32::from(t[i]) * ta * 255 + u32::from(b[i]) * below;
            out.push(((c + alpha_255 / 2) / alpha_255) as u8);
        }
        out.push(((alpha_255 + 127) / 255) as u8);
    }
    RgbaLayer::from_pixels(top.size(), out).expect("same size")
}

/// The BGRA pixels of `region` of `frame`, row-major; `None` if the frame has
/// no pixels or the region is not inside it.
pub fn crop_bgra(frame: &Frame, region: PixelRect) -> Option<Vec<u8>> {
    let (width, height) = (frame.size.width() as usize, frame.size.height() as usize);
    let (x, y, w, h) = (region.x as usize, region.y as usize, region.width as usize, region.height as usize);
    if frame.image.len() != width * height * 4 || w == 0 || h == 0 || x + w > width || y + h > height {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 4);
    for row in y..y + h {
        let start = (row * width + x) * 4;
        out.extend_from_slice(&frame.image[start..start + w * 4]);
    }
    Some(out)
}

/// Premultiplied `src` over premultiplied `dst`, one pixel.
fn over(dst: &mut [u8], src: [u8; 4]) {
    let keep = 255 - src[3];
    for i in 0..4 {
        dst[i] = src[i].saturating_add(mul(dst[i], keep));
    }
}

/// Maps a window pixel to the frame pixel under it (nearest neighbour).
fn to_frame(x: u32, y: u32, frame: Size, screen: Size) -> (u32, u32) {
    let scale = |v: u32, from: u32, to: u32| (u64::from(v) * u64::from(to) / u64::from(from)) as u32;
    (scale(x, screen.width(), frame.width()), scale(y, screen.height(), frame.height()))
}

fn base_pixel(frame: &Frame, x: u32, y: u32) -> Option<[u8; 4]> {
    let size = frame.size;
    if frame.image.len() != size.width() as usize * size.height() as usize * 4 {
        return None;
    }
    let i = (y as usize * size.width() as usize + x as usize) * 4;
    Some([frame.image[i], frame.image[i + 1], frame.image[i + 2], 255])
}

/// Barely visible, so the layered window still receives the pointer.
const CATCH_INPUT: [u8; 4] = [0, 0, 0, 1];

/// The canvas window: frozen frame (or a near-transparent sheet), marks,
/// then the palette at `palette_at`. Premultiplied BGRA of `screen`.
pub fn compose_canvas_window(base: &Frame, marks: &RgbaLayer, palette: &RgbaLayer, palette_at: (u32, u32), screen: Size) -> Vec<u8> {
    let mut out = vec![0; screen.width() as usize * screen.height() as usize * 4];
    let full = PixelRect { x: 0, y: 0, width: screen.width(), height: screen.height() };
    compose_canvas_region(base, marks, palette, palette_at, screen, full, &mut out);
    out
}

/// The window pixels that sample `damage` with the compositor's floor mapping.
pub fn canvas_window_damage(damage: PixelRect, frame: Size, screen: Size) -> Option<PixelRect> {
    let scale = |v: u32, from: u32, to: u32| (u64::from(v.min(from)) * u64::from(to)).div_ceil(u64::from(from)) as u32;
    let x = scale(damage.x, frame.width(), screen.width());
    let y = scale(damage.y, frame.height(), screen.height());
    let right = scale(damage.x.saturating_add(damage.width), frame.width(), screen.width());
    let bottom = scale(damage.y.saturating_add(damage.height), frame.height(), screen.height());
    (right > x && bottom > y).then_some(PixelRect { x, y, width: right - x, height: bottom - y })
}

/// Recompose only `dirty` (clipped to the window) in a full-size BGRA buffer.
pub fn compose_canvas_region(
    base: &Frame, marks: &RgbaLayer, palette: &RgbaLayer, palette_at: (u32, u32),
    screen: Size, dirty: PixelRect, out: &mut [u8],
) {
    let stride = screen.width() as usize * 4;
    assert_eq!(out.len(), stride * screen.height() as usize, "overlay buffer size");
    let right = dirty.x.saturating_add(dirty.width).min(screen.width());
    let bottom = dirty.y.saturating_add(dirty.height).min(screen.height());
    for y in dirty.y..bottom {
        for x in dirty.x..right {
            let (fx, fy) = to_frame(x, y, base.size, screen);
            let mut px = base_pixel(base, fx, fy).unwrap_or(CATCH_INPUT);
            let (mx, my) = to_frame(x, y, marks.size(), screen);
            if let Some(mark) = marks.pixel(mx, my) {
                over(&mut px, premultiply(&mark));
            }
            if let (Some(px_x), Some(px_y)) = (x.checked_sub(palette_at.0), y.checked_sub(palette_at.1))
                && let Some(palette_pixel) = palette.pixel(px_x, px_y)
            {
                over(&mut px, premultiply(&palette_pixel));
            }
            let i = y as usize * stride + x as usize * 4;
            out[i..i + 4].copy_from_slice(&px);
        }
    }
}

/// The region picker window: the invocation frame dimmed outside the
/// selection, with a white border. Premultiplied BGRA of `screen`.
pub fn compose_picker_window(base: &Frame, selection: Option<PixelRect>, screen: Size) -> Vec<u8> {
    const VEIL: [u8; 4] = [0, 0, 0, 120];
    let mut out = Vec::with_capacity(screen.width() as usize * screen.height() as usize * 4);
    for y in 0..screen.height() {
        for x in 0..screen.width() {
            let (fx, fy) = to_frame(x, y, base.size, screen);
            let mut px = base_pixel(base, fx, fy).unwrap_or(CATCH_INPUT);
            let inside = |r: PixelRect, grow: u32| {
                fx + grow >= r.x && fx < r.x + r.width + grow && fy + grow >= r.y && fy < r.y + r.height + grow
            };
            match selection {
                Some(r) if inside(r, 0) => {}
                Some(r) if inside(r, 2) => px = [255, 255, 255, 255],
                _ => over(&mut px, VEIL),
            }
            out.extend_from_slice(&px);
        }
    }
    out
}
