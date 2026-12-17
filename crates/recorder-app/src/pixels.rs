//! Pixel conversions between interaction layers and Win32 layered windows,
//! which want premultiplied BGRA.

use recorder_interaction::{PixelRect, RgbaLayer, Size};

use crate::mapping::SourceMapping;
use crate::session::Frame;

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
pub(crate) fn to_frame(x: u32, y: u32, frame: Size, screen: Size) -> (u32, u32) {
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
    compose_canvas_region_with(base, marks, None, palette, palette_at, screen, dirty, out);
}

/// [`compose_canvas_region`] with an optional window-space `sprite` (such as
/// the brush ring) at its top-left position, between the marks and the palette.
#[allow(clippy::too_many_arguments)]
pub fn compose_canvas_region_with(
    base: &Frame, marks: &RgbaLayer, sprite: Option<(&RgbaLayer, (u32, u32))>, palette: &RgbaLayer,
    palette_at: (u32, u32), screen: Size, dirty: PixelRect, out: &mut [u8],
) {
    let stride = screen.width() as usize * 4;
    assert_eq!(out.len(), stride * screen.height() as usize, "overlay buffer size");
    let right = dirty.x.saturating_add(dirty.width).min(screen.width());
    let bottom = dirty.y.saturating_add(dirty.height).min(screen.height());
    if dirty.x >= right || dirty.y >= bottom {
        return;
    }
    let scale = |v: u32, from: u32, to: u32| (u64::from(v) * u64::from(to) / u64::from(from)) as u32;
    // Column mappings are the same on every row; compute them once per region.
    let columns = |size: Size| -> Vec<u32> { (dirty.x..right).map(|x| scale(x, screen.width(), size.width())).collect() };
    let base_columns = columns(base.size);
    let mark_columns = (marks.size() != base.size).then(|| columns(marks.size()));
    let mark_columns = mark_columns.as_deref().unwrap_or(&base_columns);
    let has_image = base.image.len() == base.size.width() as usize * base.size.height() as usize * 4;
    let (base_width, mark_width) = (base.size.width() as usize, marks.size().width() as usize);
    // A layer pixel over `px`: transparent keeps it and opaque replaces it,
    // exactly as the general premultiplied blend would.
    let layer_over = |px: &mut [u8; 4], rgba: &[u8]| match rgba[3] {
        0 => {}
        255 => *px = [rgba[2], rgba[1], rgba[0], 255],
        _ => over(px, premultiply(rgba)),
    };
    fn window_row(layer: &RgbaLayer, (left, top): (u32, u32), y: u32) -> Option<(&[u8], u32)> {
        let row = y.checked_sub(top).filter(|&row| row < layer.size().height())?;
        let start = row as usize * layer.size().width() as usize * 4;
        Some((&layer.pixels()[start..start + layer.size().width() as usize * 4], left))
    }
    for y in dirty.y..bottom {
        let fy = scale(y, screen.height(), base.size.height()) as usize;
        let my = scale(y, screen.height(), marks.size().height()) as usize;
        let sprite_row = sprite.and_then(|(layer, at)| window_row(layer, at, y));
        let palette_row = window_row(palette, palette_at, y);
        let out_row = &mut out[y as usize * stride..(y as usize + 1) * stride];
        for (i, x) in (dirty.x..right).enumerate() {
            let mut px = if has_image {
                let b = (fy * base_width + base_columns[i] as usize) * 4;
                [base.image[b], base.image[b + 1], base.image[b + 2], 255]
            } else {
                CATCH_INPUT
            };
            let m = (my * mark_width + mark_columns[i] as usize) * 4;
            layer_over(&mut px, &marks.pixels()[m..m + 4]);
            for (row, left) in [sprite_row, palette_row].into_iter().flatten() {
                if let Some(local) = x.checked_sub(left).map(|lx| lx as usize * 4).filter(|&lx| lx < row.len()) {
                    layer_over(&mut px, &row[local..local + 4]);
                }
            }
            out_row[x as usize * 4..x as usize * 4 + 4].copy_from_slice(&px);
        }
    }
}

/// Repaints a retained picker surface and returns disjoint window rectangles
/// whose selection appearance changed. `out` must hold the `before` image.
pub fn update_picker_window(
    base: &Frame, before: Option<PixelRect>, after: Option<PixelRect>, screen: Size, out: &mut [u8],
) -> impl Iterator<Item = PixelRect> + use<> {
    let old = PickerAppearance::new(before, base.size, screen);
    let new = PickerAppearance::new(after, base.size, screen);

    // Where only one outer rectangle reaches, a dim pixel becomes bright or
    // white (or vice versa). Inside their overlap only a bright/white change
    // matters: the inner difference clipped to the other outer rectangle.
    let damage = difference(old.outer, new.outer)
        .chain(difference(new.outer, old.outer))
        .chain(difference(intersection(old.inner, new.outer), new.inner))
        .chain(difference(intersection(new.inner, old.outer), old.inner));
    for r in damage.clone() {
        compose_picker_region(base, new, screen, r, out);
    }
    damage
}

/// The region picker window: the invocation frame dimmed outside the
/// selection, with a white border. Premultiplied BGRA of `screen`.
pub fn compose_picker_window(base: &Frame, selection: Option<PixelRect>, screen: Size) -> Vec<u8> {
    let mut out = vec![0; screen.width() as usize * screen.height() as usize * 4];
    compose_picker_window_into(base, selection, screen, &mut out);
    out
}

/// The full initial picker image, written directly into its backing surface.
pub fn compose_picker_window_into(base: &Frame, selection: Option<PixelRect>, screen: Size, out: &mut [u8]) {
    let full = PixelRect { x: 0, y: 0, width: screen.width(), height: screen.height() };
    compose_picker_region(base, PickerAppearance::new(selection, base.size, screen), screen, full, out);
}

#[derive(Clone, Copy)]
struct PickerAppearance {
    inner: Option<PixelRect>,
    outer: Option<PixelRect>,
}

impl PickerAppearance {
    fn new(selection: Option<PixelRect>, frame: Size, screen: Size) -> Self {
        let project = |r| canvas_window_damage(r, frame, screen);
        let outer = selection.and_then(|r| {
            const BORDER: u32 = 2;
            let x = r.x.saturating_sub(BORDER);
            let y = r.y.saturating_sub(BORDER);
            let width = r.x.saturating_add(r.width).saturating_add(BORDER) - x;
            let height = r.y.saturating_add(r.height).saturating_add(BORDER) - y;
            project(PixelRect { x, y, width, height })
        });
        Self { inner: selection.and_then(project), outer }
    }
}

fn rect(x: u32, y: u32, right: u32, bottom: u32) -> Option<PixelRect> {
    Some(PixelRect { x, y, width: right.checked_sub(x)?, height: bottom.checked_sub(y)? })
        .filter(|r| r.width != 0 && r.height != 0)
}

/// Rectangles here are already clipped to the window.
fn intersection(a: Option<PixelRect>, b: Option<PixelRect>) -> Option<PixelRect> {
    let (a, b) = (a?, b?);
    rect(a.x.max(b.x), a.y.max(b.y), (a.x + a.width).min(b.x + b.width), (a.y + a.height).min(b.y + b.height))
}

/// Up to four disjoint, nonempty strips of `a` not covered by `b`.
fn difference(a: Option<PixelRect>, b: Option<PixelRect>) -> impl Iterator<Item = PixelRect> + Clone {
    let strips = match (a, intersection(a, b)) {
        (Some(a), Some(i)) => {
            let (ir, ib) = (i.x + i.width, i.y + i.height);
            let (ar, ab) = (a.x + a.width, a.y + a.height);
            [
                rect(a.x, a.y, ar, i.y),
                rect(a.x, ib, ar, ab),
                rect(a.x, i.y, i.x, ib),
                rect(ir, i.y, ar, ib),
            ]
        }
        _ => [a, None, None, None],
    };
    strips.into_iter().flatten()
}

fn compose_picker_region(base: &Frame, appearance: PickerAppearance, screen: Size, r: PixelRect, out: &mut [u8]) {
    const VEIL: [u8; 4] = [0, 0, 0, 120];
    let stride = screen.width() as usize * 4;
    assert_eq!(out.len(), stride * screen.height() as usize, "overlay buffer size");
    for y in r.y..r.y + r.height {
        for x in r.x..r.x + r.width {
            let contains = |rect: Option<PixelRect>| {
                rect.is_some_and(|r| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height)
            };
            let bright = contains(appearance.inner);
            let px = if !bright && contains(appearance.outer) {
                [255; 4]
            } else {
                let (fx, fy) = to_frame(x, y, base.size, screen);
                let mut px = base_pixel(base, fx, fy).unwrap_or(CATCH_INPUT);
                if !bright {
                    over(&mut px, VEIL);
                }
                px
            };
            let i = y as usize * stride + x as usize * 4;
            out[i..i + 4].copy_from_slice(&px);
        }
    }
}
