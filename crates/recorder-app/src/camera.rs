//! Platform-free webcam Picture-in-Picture (PiP) state, resizing, dragging,
//! double-click/Esc fullscreen toggling, and software cover-crop compositing.

use recorder_interaction::{RgbaLayer, Size};

use crate::mapping::SourceMapping;
use crate::theme;
use crate::sources::ScreenRect;

/// Initial PiP box dimensions (16:9).
pub const DEFAULT_WIDTH: u32 = 320;
pub const DEFAULT_HEIGHT: u32 = 180;
/// Inset from the bottom-right corner when the camera first opens.
pub const DEFAULT_MARGIN: i32 = 24;
/// Minimum PiP box dimensions when resizing.
pub const MIN_WIDTH: u32 = 160;
pub const MIN_HEIGHT: u32 = 90;
/// Edge and corner grab zones in pixels for resizing in PiP mode.
pub const RESIZE_EDGE_PX: i32 = 10;
pub const RESIZE_CORNER_PX: i32 = 18;
/// Rounded corner radius in PiP mode (fullscreen uses sharp edges).
pub const PIP_CORNER_RADIUS: u32 = 14;

/// A decoded webcam frame in tightly-packed, top-down straight RGBA.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl CameraFrame {
    /// Converts a Media Foundation `MFVideoFormat_RGB32` (BGRX, 4 bytes/px)
    /// buffer into a top-down straight RGBA frame. Supports both positive
    /// (top-down) and negative (bottom-up) strides and optional horizontal
    /// mirroring for natural PiP preview.
    pub fn from_rgb32(width: u32, height: u32, stride: i32, raw: &[u8], mirror_x: bool) -> Option<Self> {
        if width == 0 || height == 0 {
            return None;
        }
        let abs_stride = stride.unsigned_abs() as usize;
        let row_bytes = (width as usize).checked_mul(4)?;
        if abs_stride < row_bytes {
            return None;
        }
        let needed = abs_stride.checked_mul(height as usize)?;
        if raw.len() < needed {
            return None;
        }
        let mut rgba = vec![0u8; row_bytes.checked_mul(height as usize)?];
        let bottom_up = stride < 0;
        let w = width as usize;
        let h = height as usize;
        for dst_y in 0..h {
            let src_y = if bottom_up { h - 1 - dst_y } else { dst_y };
            let src_row = &raw[src_y * abs_stride..src_y * abs_stride + row_bytes];
            let dst_row = &mut rgba[dst_y * row_bytes..(dst_y + 1) * row_bytes];
            if mirror_x {
                for x in 0..w {
                    let s = (w - 1 - x) * 4;
                    let d = x * 4;
                    dst_row[d] = src_row[s + 2];
                    dst_row[d + 1] = src_row[s + 1];
                    dst_row[d + 2] = src_row[s];
                    dst_row[d + 3] = 255;
                }
            } else {
                for x in 0..w {
                    let s = x * 4;
                    dst_row[s] = src_row[s + 2];
                    dst_row[s + 1] = src_row[s + 1];
                    dst_row[s + 2] = src_row[s];
                    dst_row[s + 3] = 255;
                }
            }
        }
        Some(Self { width, height, rgba })
    }
}

/// Interactive hit zone on the floating camera window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CameraHit {
    Body,
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl CameraHit {
    pub fn is_resize(self) -> bool {
        self != Self::Body
    }
}

#[derive(Clone, Copy, Debug)]
struct Interaction {
    hit: CameraHit,
    start_rect: ScreenRect,
    start_x: i32,
    start_y: i32,
}

/// Pure placement, drag, resize and fullscreen state for the camera box.
#[derive(Clone, Debug)]
pub struct CameraOverlayState {
    rect: ScreenRect,
    saved_pip_rect: Option<ScreenRect>,
    fullscreen: bool,
    interaction: Option<Interaction>,
    interaction_origin_rect: Option<ScreenRect>,
}

impl CameraOverlayState {
    /// Places the initial PiP box in the bottom-right corner of `bounds`.
    pub fn new(bounds: ScreenRect) -> Self {
        let w = DEFAULT_WIDTH.min(bounds.width.max(1));
        let h = DEFAULT_HEIGHT.min(bounds.height.max(1));
        let margin_x = DEFAULT_MARGIN.min((bounds.width.saturating_sub(w)) as i32);
        let margin_y = DEFAULT_MARGIN.min((bounds.height.saturating_sub(h)) as i32);
        let x = bounds.x + bounds.width as i32 - w as i32 - margin_x;
        let y = bounds.y + bounds.height as i32 - h as i32 - margin_y;
        Self {
            rect: ScreenRect { x, y, width: w, height: h },
            saved_pip_rect: None,
            fullscreen: false,
            interaction: None,
            interaction_origin_rect: None,
        }
    }

    /// Restores a previously sized/positioned PiP box, clamped inside `bounds`.
    pub fn from_rect(rect: ScreenRect, bounds: ScreenRect) -> Self {
        Self {
            rect: clamp_rect(rect, bounds),
            saved_pip_rect: None,
            fullscreen: false,
            interaction: None,
            interaction_origin_rect: None,
        }
    }

    pub fn rect(&self) -> ScreenRect {
        self.rect
    }

    /// Returns the PiP rectangle (if currently fullscreen, returns the saved PiP rect).
    pub fn pip_rect(&self) -> ScreenRect {
        self.saved_pip_rect.unwrap_or(self.rect)
    }

    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen
    }

    pub fn is_interacting(&self) -> bool {
        self.interaction.is_some()
    }

    /// Hit-tests screen coordinates against the camera window edges, corners or body.
    pub fn hit_test(&self, screen_x: i32, screen_y: i32) -> Option<CameraHit> {
        if !self.rect.contains(screen_x, screen_y) {
            return None;
        }
        if self.fullscreen {
            return Some(CameraHit::Body);
        }
        let lx = screen_x - self.rect.x;
        let ly = screen_y - self.rect.y;
        let w = self.rect.width as i32;
        let h = self.rect.height as i32;

        let near_left_c = lx < RESIZE_CORNER_PX;
        let near_right_c = lx >= w - RESIZE_CORNER_PX;
        let near_top_c = ly < RESIZE_CORNER_PX;
        let near_bottom_c = ly >= h - RESIZE_CORNER_PX;

        if near_left_c && near_top_c {
            return Some(CameraHit::TopLeft);
        }
        if near_right_c && near_top_c {
            return Some(CameraHit::TopRight);
        }
        if near_left_c && near_bottom_c {
            return Some(CameraHit::BottomLeft);
        }
        if near_right_c && near_bottom_c {
            return Some(CameraHit::BottomRight);
        }

        if lx < RESIZE_EDGE_PX {
            return Some(CameraHit::Left);
        }
        if lx >= w - RESIZE_EDGE_PX {
            return Some(CameraHit::Right);
        }
        if ly < RESIZE_EDGE_PX {
            return Some(CameraHit::Top);
        }
        if ly >= h - RESIZE_EDGE_PX {
            return Some(CameraHit::Bottom);
        }
        Some(CameraHit::Body)
    }

    /// Begins dragging or resizing when the user presses left mouse on the camera box.
    pub fn begin_pointer(&mut self, screen_x: i32, screen_y: i32) -> Option<CameraHit> {
        let hit = self.hit_test(screen_x, screen_y)?;
        self.interaction_origin_rect = Some(self.rect);
        if !self.fullscreen {
            self.interaction = Some(Interaction { hit, start_rect: self.rect, start_x: screen_x, start_y: screen_y });
        }
        Some(hit)
    }

    /// Updates position or size during an active drag/resize, clamped within `bounds`.
    /// Returns `true` when the rectangle changed.
    pub fn move_pointer(&mut self, screen_x: i32, screen_y: i32, bounds: ScreenRect) -> bool {
        let Some(act) = self.interaction else { return false };
        let dx = screen_x - act.start_x;
        let dy = screen_y - act.start_y;
        let b_left = bounds.x;
        let b_top = bounds.y;
        let b_right = bounds.x + bounds.width as i32;
        let b_bottom = bounds.y + bounds.height as i32;
        let min_w = MIN_WIDTH.min(bounds.width.max(1)) as i32;
        let min_h = MIN_HEIGHT.min(bounds.height.max(1)) as i32;

        let next = if act.hit == CameraHit::Body {
            let w = act.start_rect.width as i32;
            let h = act.start_rect.height as i32;
            let max_x = (b_right - w).max(b_left);
            let max_y = (b_bottom - h).max(b_top);
            ScreenRect {
                x: (act.start_rect.x + dx).clamp(b_left, max_x),
                y: (act.start_rect.y + dy).clamp(b_top, max_y),
                width: act.start_rect.width,
                height: act.start_rect.height,
            }
        } else {
            let mut left = act.start_rect.x;
            let mut top = act.start_rect.y;
            let mut right = act.start_rect.x + act.start_rect.width as i32;
            let mut bottom = act.start_rect.y + act.start_rect.height as i32;

            match act.hit {
                CameraHit::Left | CameraHit::TopLeft | CameraHit::BottomLeft => {
                    left = (left + dx).clamp(b_left, right - min_w);
                }
                CameraHit::Right | CameraHit::TopRight | CameraHit::BottomRight => {
                    right = (right + dx).clamp(left + min_w, b_right);
                }
                _ => {}
            }
            match act.hit {
                CameraHit::Top | CameraHit::TopLeft | CameraHit::TopRight => {
                    top = (top + dy).clamp(b_top, bottom - min_h);
                }
                CameraHit::Bottom | CameraHit::BottomLeft | CameraHit::BottomRight => {
                    bottom = (bottom + dy).clamp(top + min_h, b_bottom);
                }
                _ => {}
            }
            ScreenRect {
                x: left,
                y: top,
                width: (right - left).max(1) as u32,
                height: (bottom - top).max(1) as u32,
            }
        };

        if next != self.rect {
            self.rect = next;
            true
        } else {
            false
        }
    }

    /// Ends any active drag/resize interaction.
    pub fn end_pointer(&mut self) -> bool {
        self.interaction.take().is_some()
    }

    /// Double-click handler: enters fullscreen (saving PiP bounds) or exits back
    /// to the saved PiP bounds. Returns the new `fullscreen` state.
    pub fn toggle_fullscreen(&mut self, fullscreen_bounds: ScreenRect) -> bool {
        self.interaction_origin_rect = Some(self.rect);
        self.interaction = None;
        if self.fullscreen {
            self.exit_fullscreen(fullscreen_bounds);
        } else {
            self.saved_pip_rect = Some(self.rect);
            self.rect = fullscreen_bounds;
            self.fullscreen = true;
        }
        self.fullscreen
    }

    /// `Esc` handler: exits fullscreen back to the saved PiP box. Returns `true`
    /// if the camera was fullscreen and exited.
    pub fn exit_fullscreen(&mut self, clamp_bounds: ScreenRect) -> bool {
        if !self.fullscreen {
            return false;
        }
        self.fullscreen = false;
        self.interaction = None;
        let restored = self.saved_pip_rect.take().unwrap_or_else(|| Self::new(clamp_bounds).rect);
        self.rect = clamp_rect(restored, clamp_bounds);
        true
    }

    /// True if a global click at `(screen_x, screen_y)` belongs to the camera
    /// window (including fast drags/resizes/double-clicks) so `InputHud` does
    /// not emit a bogus click ripple on top of camera chrome interactions.
    pub fn covers_click(&self, screen_x: i32, screen_y: i32) -> bool {
        self.rect.contains(screen_x, screen_y)
            || self.interaction_origin_rect.is_some_and(|origin| origin.contains(screen_x, screen_y))
    }

    /// Clears the saved pre-interaction rectangle once pending clicks were drained.
    pub fn clear_settled_interaction_origin(&mut self) {
        if self.interaction.is_none() {
            self.interaction_origin_rect = None;
        }
    }
}

fn clamp_rect(rect: ScreenRect, bounds: ScreenRect) -> ScreenRect {
    let w = rect.width.clamp(MIN_WIDTH.min(bounds.width.max(1)), bounds.width.max(1));
    let h = rect.height.clamp(MIN_HEIGHT.min(bounds.height.max(1)), bounds.height.max(1));
    let max_x = (bounds.x + bounds.width as i32 - w as i32).max(bounds.x);
    let max_y = (bounds.y + bounds.height as i32 - h as i32).max(bounds.y);
    ScreenRect { x: rect.x.clamp(bounds.x, max_x), y: rect.y.clamp(bounds.y, max_y), width: w, height: h }
}

/// Computes the centered source crop `(x, y, w, h)` that fills `(dst_w, dst_h)`
/// without distortion ("cover" fit).
pub fn cover_crop_region(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> (u32, u32, u32, u32) {
    let sw = u64::from(src_w.max(1));
    let sh = u64::from(src_h.max(1));
    let dw = u64::from(dst_w.max(1));
    let dh = u64::from(dst_h.max(1));

    if sw * dh > dw * sh {
        // Source is wider than destination: crop left/right.
        let crop_w = ((sh * dw + dh / 2) / dh).clamp(1, sw);
        let crop_x = (sw - crop_w) / 2;
        (crop_x as u32, 0, crop_w as u32, sh as u32)
    } else if sw * dh < dw * sh {
        // Source is taller than destination: crop top/bottom.
        let crop_h = ((sw * dh + dw / 2) / dw).clamp(1, sh);
        let crop_y = (sh - crop_h) / 2;
        (0, crop_y as u32, sw as u32, crop_h as u32)
    } else {
        (0, 0, src_w.max(1), src_h.max(1))
    }
}

/// Returns `true` if `(x, y)` lies inside a rounded rectangle of `(w, h)` with
/// corner radius `r`.
#[inline]
fn inside_rounded(x: u32, y: u32, w: u32, h: u32, r: u32) -> bool {
    if r == 0 {
        return true;
    }
    let r = r.min(w / 2).min(h / 2);
    let dx = if x < r {
        r - x
    } else if x >= w - r {
        x - (w - r - 1)
    } else {
        return true;
    };
    let dy = if y < r {
        r - y
    } else if y >= h - r {
        y - (h - r - 1)
    } else {
        return true;
    };
    u64::from(dx) * u64::from(dx) + u64::from(dy) * u64::from(dy) <= u64::from(r) * u64::from(r)
}

#[inline]
fn on_rounded_border(x: u32, y: u32, w: u32, h: u32, r: u32, thickness: u32) -> bool {
    if thickness == 0 || w <= thickness * 2 || h <= thickness * 2 {
        return false;
    }
    if x < thickness || y < thickness || x >= w - thickness || y >= h - thickness {
        return true;
    }
    let inner_r = r.saturating_sub(thickness);
    !inside_rounded(x - thickness, y - thickness, w - thickness * 2, h - thickness * 2, inner_r)
}

fn build_lut(crop_origin: u32, crop_span: u32, dst_span: u32, src_limit: u32) -> Vec<usize> {
    let mut lut = Vec::with_capacity(dst_span as usize);
    let ds = u64::from(dst_span.max(1));
    let cs = u64::from(crop_span.max(1));
    let max_idx = src_limit.saturating_sub(1) as usize;
    for d in 0..dst_span {
        let idx = crop_origin as usize + ((u64::from(d) * cs) / ds) as usize;
        lut.push(idx.min(max_idx));
    }
    lut
}

/// Renders the floating camera preview window as premultiplied BGRA for
/// `UpdateLayeredWindow`. Shows a subtle border and resize-hover cue in PiP
/// mode, and clean edge-to-edge video in fullscreen mode.
pub fn render_camera_window(
    frame: Option<&CameraFrame>,
    size: Size,
    fullscreen: bool,
    hovered: Option<CameraHit>,
) -> Vec<u8> {
    let mut out = vec![0u8; size.width() as usize * size.height() as usize * 4];
    render_camera_window_into(frame, size, fullscreen, hovered, &mut out);
    out
}

/// [`render_camera_window`] written over every byte of `out`, e.g. straight
/// into the window's retained surface.
pub fn render_camera_window_into(
    frame: Option<&CameraFrame>,
    size: Size,
    fullscreen: bool,
    hovered: Option<CameraHit>,
    out: &mut [u8],
) {
    let (w, h) = (size.width(), size.height());
    assert_eq!(out.len(), w as usize * h as usize * 4, "camera window buffer size");
    let radius = if fullscreen { 0 } else { PIP_CORNER_RADIUS };
    let border_px = if fullscreen { 0 } else { 2 };
    let border_bgra = if hovered.is_some_and(CameraHit::is_resize) {
        theme::bgra(theme::FOCUS, 255)
    } else if hovered.is_some() {
        theme::bgra(theme::TEXT, 235)
    } else {
        theme::bgra(theme::MUTED, 190)
    };
    let premul_border = [
        ((u32::from(border_bgra[0]) * u32::from(border_bgra[3]) + 127) / 255) as u8,
        ((u32::from(border_bgra[1]) * u32::from(border_bgra[3]) + 127) / 255) as u8,
        ((u32::from(border_bgra[2]) * u32::from(border_bgra[3]) + 127) / 255) as u8,
        border_bgra[3],
    ];

    if let Some(frame) = frame
        && frame.width > 0
        && frame.height > 0
        && frame.rgba.len() == frame.width as usize * frame.height as usize * 4
    {
        let (cx, cy, cw, ch) = cover_crop_region(frame.width, frame.height, w, h);
        let x_lut = build_lut(cx, cw, w, frame.width);
        let y_lut = build_lut(cy, ch, h, frame.height);
        let sw = frame.width as usize;

        for y in 0..h {
            let src_row_off = y_lut[y as usize] * sw * 4;
            let dst_row_off = y as usize * w as usize * 4;
            for x in 0..w {
                let d = dst_row_off + x as usize * 4;
                if !inside_rounded(x, y, w, h, radius) {
                    out[d..d + 4].fill(0);
                    continue;
                }
                if on_rounded_border(x, y, w, h, radius, border_px) {
                    out[d..d + 4].copy_from_slice(&premul_border);
                    continue;
                }
                let s = src_row_off + x_lut[x as usize] * 4;
                // Straight RGBA (alpha 255) -> premultiplied BGRA.
                out[d] = frame.rgba[s + 2];
                out[d + 1] = frame.rgba[s + 1];
                out[d + 2] = frame.rgba[s];
                out[d + 3] = 255;
            }
        }
    } else {
        // Warmup card before the first camera frame arrives.
        let card = theme::bgra(theme::WORK_AREA, 235);
        let premul_card = [
            ((u32::from(card[0]) * u32::from(card[3]) + 127) / 255) as u8,
            ((u32::from(card[1]) * u32::from(card[3]) + 127) / 255) as u8,
            ((u32::from(card[2]) * u32::from(card[3]) + 127) / 255) as u8,
            card[3],
        ];
        let (mx, my) = (w as i32 / 2, h as i32 / 2);
        let ring_outer_sq = 18 * 18;
        let ring_inner_sq = 12 * 12;
        for y in 0..h {
            let dst_row_off = y as usize * w as usize * 4;
            for x in 0..w {
                let d = dst_row_off + x as usize * 4;
                if !inside_rounded(x, y, w, h, radius) {
                    out[d..d + 4].fill(0);
                    continue;
                }
                if on_rounded_border(x, y, w, h, radius, border_px) {
                    out[d..d + 4].copy_from_slice(&premul_border);
                    continue;
                }
                let dx = x as i32 - mx;
                let dy = y as i32 - my;
                let dist_sq = dx * dx + dy * dy;
                if dist_sq <= ring_outer_sq && dist_sq >= ring_inner_sq {
                    out[d..d + 4].copy_from_slice(&theme::bgra(theme::MUTED, 255));
                } else {
                    out[d..d + 4].copy_from_slice(&premul_card);
                }
            }
        }
    }
}

/// Composites `frame` into a full-frame straight-RGBA overlay layer aligned
/// with the recorded source (`mapping`). Returns `None` if `camera_rect` does
/// not overlap the recorded source bounds at all.
pub fn composite_camera_layer(
    frame: &CameraFrame,
    camera_rect: ScreenRect,
    fullscreen: bool,
    mapping: &SourceMapping,
) -> Option<RgbaLayer> {
    composite_camera(frame, camera_rect, fullscreen, mapping, |len| vec![0; len]).map(|(layer, _)| layer)
}

/// Frame pixels `x0..x1` × `y0..y1` a composite may have painted.
#[derive(Clone, Copy, Debug)]
struct Painted {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

/// Recycles camera video layers: a 1080p layer per camera frame otherwise
/// costs a zeroed full-frame allocation. The layer the video replaces comes
/// back through [`CameraLayerPool::recycle`]; the next composite clears only
/// the box that layer painted.
#[derive(Debug, Default)]
pub struct CameraLayerPool {
    spare: Option<(Vec<u8>, Size, Option<Painted>)>,
    /// What the layer now in the video painted, and the one just composited.
    live: Option<Painted>,
    pending: Option<Painted>,
}

impl CameraLayerPool {
    /// Same pixels as [`composite_camera_layer`].
    pub fn composite(
        &mut self,
        frame: &CameraFrame,
        camera_rect: ScreenRect,
        fullscreen: bool,
        mapping: &SourceMapping,
    ) -> Option<RgbaLayer> {
        let size = mapping.frame();
        let mut spare = self.spare.take().filter(|(pixels, spare_size, _)| {
            *spare_size == size && pixels.len() == size.width() as usize * size.height() as usize * 4
        });
        let composed = composite_camera(frame, camera_rect, fullscreen, mapping, |len| match spare.take() {
            Some((mut pixels, _, painted)) => {
                clear(&mut pixels, size, painted);
                pixels
            }
            None => vec![0; len],
        });
        self.spare = spare; // Unused when nothing was painted.
        self.pending = composed.as_ref().map(|(_, painted)| *painted);
        composed.map(|(layer, _)| layer)
    }

    /// Takes back the layer the last composite replaced in the video.
    pub fn recycle(&mut self, previous: Option<RgbaLayer>) {
        let painted = std::mem::replace(&mut self.live, self.pending.take());
        if let Some(layer) = previous {
            let size = layer.size();
            self.spare = Some((layer.into_pixels(), size, painted));
        }
    }
}

/// Zeroes what a recycled layer painted; all of it when that is unknown.
fn clear(pixels: &mut [u8], size: Size, painted: Option<Painted>) {
    let Some(p) = painted else {
        pixels.fill(0);
        return;
    };
    let stride = size.width() as usize * 4;
    for y in p.y0..p.y1 {
        let row = y as usize * stride;
        pixels[row + p.x0 as usize * 4..row + p.x1 as usize * 4].fill(0);
    }
}

/// `buffer(len)` returns `len` zeroed bytes.
fn composite_camera(
    frame: &CameraFrame,
    camera_rect: ScreenRect,
    fullscreen: bool,
    mapping: &SourceMapping,
    buffer: impl FnOnce(usize) -> Vec<u8>,
) -> Option<(RgbaLayer, Painted)> {
    if frame.width == 0
        || frame.height == 0
        || frame.rgba.len() != frame.width as usize * frame.height as usize * 4
    {
        return None;
    }
    let sb = mapping.bounds();
    if sb.width == 0 || sb.height == 0 || camera_rect.width == 0 || camera_rect.height == 0 {
        return None;
    }
    let fw = mapping.frame().width();
    let fh = mapping.frame().height();

    // Map the camera box corners from screen coordinates to recorded-frame
    // coordinates (can extend outside [0, fw) / [0, fh) when recording a
    // smaller window).
    let map_x = |sx: i32| -> i64 {
        (i64::from(sx - sb.x) * i64::from(fw)).div_euclid(i64::from(sb.width))
    };
    let map_y = |sy: i32| -> i64 {
        (i64::from(sy - sb.y) * i64::from(fh)).div_euclid(i64::from(sb.height))
    };

    let dst_x0 = map_x(camera_rect.x);
    let dst_y0 = map_y(camera_rect.y);
    let dst_x1 = map_x(camera_rect.x + camera_rect.width as i32);
    let dst_y1 = map_y(camera_rect.y + camera_rect.height as i32);
    let box_w = (dst_x1 - dst_x0).max(1) as u32;
    let box_h = (dst_y1 - dst_y0).max(1) as u32;

    let clip_x0 = dst_x0.clamp(0, i64::from(fw)) as u32;
    let clip_y0 = dst_y0.clamp(0, i64::from(fh)) as u32;
    let clip_x1 = dst_x1.clamp(0, i64::from(fw)) as u32;
    let clip_y1 = dst_y1.clamp(0, i64::from(fh)) as u32;
    if clip_x0 >= clip_x1 || clip_y0 >= clip_y1 {
        return None;
    }

    let (cx, cy, cw, ch) = cover_crop_region(frame.width, frame.height, box_w, box_h);
    let x_lut = build_lut(cx, cw, box_w, frame.width);
    let y_lut = build_lut(cy, ch, box_h, frame.height);
    let radius = if fullscreen { 0 } else { PIP_CORNER_RADIUS };

    let mut pixels = buffer(fw as usize * fh as usize * 4);
    let sw = frame.width as usize;
    let fw_us = fw as usize;

    for fy in clip_y0..clip_y1 {
        let local_y = (i64::from(fy) - dst_y0) as u32;
        let src_row_off = y_lut[local_y as usize] * sw * 4;
        let dst_row_off = fy as usize * fw_us * 4;
        for fx in clip_x0..clip_x1 {
            let local_x = (i64::from(fx) - dst_x0) as u32;
            if !inside_rounded(local_x, local_y, box_w, box_h, radius) {
                continue;
            }
            let s = src_row_off + x_lut[local_x as usize] * 4;
            let d = dst_row_off + fx as usize * 4;
            pixels[d..d + 4].copy_from_slice(&frame.rgba[s..s + 4]);
        }
    }

    let painted = Painted { x0: clip_x0, y0: clip_y0, x1: clip_x1, y1: clip_y1 };
    RgbaLayer::from_pixels(mapping.frame(), pixels).map(|layer| (layer, painted))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_visual_identity_leaves_frame_pixels_unchanged() {
        let size = Size::new(64, 48).unwrap();
        let top = size.width() as usize / 2 * 4;
        let center = (size.width() as usize * (size.height() as usize / 2) + size.width() as usize / 2) * 4;
        let warmup = render_camera_window(None, size, false, None);
        assert_eq!(&warmup[center..center + 4], &[45, 38, 33, 235], "premultiplied BGRA");
        let frame = CameraFrame { width: 1, height: 1, rgba: vec![11, 59, 201, 255] };
        let pip = render_camera_window(Some(&frame), size, false, None);
        let full = render_camera_window(Some(&frame), size, true, None);
        assert_eq!(&pip[top..top + 4], &[137, 133, 131, 190]);
        assert_eq!(&pip[center..center + 4], &[201, 59, 11, 255]);
        assert!(full.chunks_exact(4).all(|p| p == [201, 59, 11, 255]));
    }
}
