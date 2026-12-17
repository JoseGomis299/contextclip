//! Pixel conversions between interaction layers and Win32 layered windows,
//! which want premultiplied BGRA.

use recorder_interaction::{PixelRect, RgbaLayer, Size};

use crate::backend::Frame;
use crate::mapping::SourceMapping;

/// Whether an overlay window of `window_size` placed by `window` shows exactly
/// the video layer of `video`: same bounds and a one-to-one frame. Then a
/// layer rendered for the window serves the video too.
pub fn window_layer_is_video_layer(window: &SourceMapping, window_size: Size, video: &SourceMapping) -> bool {
    let (bounds, frame) = (video.bounds(), video.frame());
    window.bounds() == bounds && window_size == frame && (bounds.width, bounds.height) == (frame.width(), frame.height())
}

fn mul(c: u8, a: u8) -> u8 {
    ((u32::from(c) * u32::from(a) + 127) / 255) as u8
}

fn premultiply(px: &[u8]) -> [u8; 4] {
    [mul(px[2], px[3]), mul(px[1], px[3]), mul(px[0], px[3]), px[3]]
}

/// Straight RGBA to premultiplied BGRA, same layout.
pub fn premultiplied_bgra(layer: &RgbaLayer) -> Vec<u8> {
    let mut out = vec![0; layer.pixels().len()];
    premultiply_into(layer, &mut out);
    out
}

/// [`premultiplied_bgra`] written over every byte of `out` (same length),
/// e.g. straight into a retained window surface.
pub fn premultiply_into(layer: &RgbaLayer, out: &mut [u8]) {
    assert_eq!(out.len(), layer.pixels().len(), "overlay buffer size");
    const ALPHAS: u128 = u128::from_le_bytes([0, 0, 0, 0xFF, 0, 0, 0, 0xFF, 0, 0, 0, 0xFF, 0, 0, 0, 0xFF]);
    let whole = out.len() / 16 * 16;
    let (src, src_rest) = layer.pixels().split_at(whole);
    let (dst, dst_rest) = out.split_at_mut(whole);
    // Overlays are mostly transparent: four clear pixels at a time need one test.
    for (dst, src) in dst.chunks_exact_mut(16).zip(src.chunks_exact(16)) {
        if u128::from_le_bytes(src.try_into().expect("16 bytes")) & ALPHAS == 0 {
            dst.fill(0);
        } else {
            premultiply_pixels(src, dst);
        }
    }
    premultiply_pixels(src_rest, dst_rest);
}

fn premultiply_pixels(src: &[u8], dst: &mut [u8]) {
    for (dst, px) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        let rgba = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
        // Transparent and opaque pixels need no division.
        let bgra = match rgba >> 24 {
            0 => 0,
            255 => (rgba & 0xFF00_FF00) | ((rgba >> 16) & 0xFF) | ((rgba & 0xFF) << 16),
            _ => u32::from_le_bytes(premultiply(px)),
        };
        dst.copy_from_slice(&bgra.to_le_bytes());
    }
}

/// `top` over `bottom`, both straight RGBA. Mismatched sizes keep `top`.
pub fn blend_over(bottom: &RgbaLayer, top: &RgbaLayer) -> RgbaLayer {
    blend_stack(&[bottom, top]).expect("two layers")
}

/// `layers` (bottom to top) folded with [`blend_over`], into one new buffer.
/// `None` without layers.
pub fn blend_stack(layers: &[&RgbaLayer]) -> Option<RgbaLayer> {
    // A size mismatch keeps the upper layer alone, so only the same-size run
    // ending at the top contributes.
    let start = (1..layers.len()).rev().find(|&i| layers[i].size() != layers[i - 1].size()).unwrap_or(0);
    let (bottom, above) = layers.get(start..)?.split_first()?;
    let mut out = bottom.pixels().to_vec();
    for top in above {
        blend_into(&mut out, top.pixels());
    }
    Some(RgbaLayer::from_pixels(bottom.size(), out).expect("same size"))
}

/// Straight-alpha `top` over the straight-alpha pixels of `out`, in place.
fn blend_into(out: &mut [u8], top: &[u8]) {
    for (b, t) in out.chunks_exact_mut(4).zip(top.chunks_exact(4)) {
        let (ta, ba) = (u32::from(t[3]), u32::from(b[3]));
        // Exact shortcuts of the formula below: a clear top keeps the bottom
        // (clear stays all-zero), an opaque top replaces it.
        match ta {
            0 if ba != 0 => continue,
            0 => {
                b.fill(0);
                continue;
            }
            255 => {
                b.copy_from_slice(t);
                continue;
            }
            _ => {}
        }
        let below = ba * (255 - ta);
        let alpha_255 = ta * 255 + below;
        for i in 0..3 {
            let c = u32::from(t[i]) * ta * 255 + u32::from(b[i]) * below;
            b[i] = ((c + alpha_255 / 2) / alpha_255) as u8;
        }
        b[3] = ((alpha_255 + 127) / 255) as u8;
    }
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
