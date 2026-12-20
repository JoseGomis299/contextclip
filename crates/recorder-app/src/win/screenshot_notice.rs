//! A transient, non-activating confirmation for a saved region screenshot.

use std::time::{Duration, Instant};

use recorder_interaction::{PreviewPoint, Size};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    DEFAULT_GUI_FONT, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DrawTextW, GdiFlush,
    GetStockObject, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{MA_NOACTIVATE, WM_MOUSEACTIVATE};
use windows::core::{Error, PCWSTR, Result, w};

use crate::pixels::to_frame;
use crate::sources::ScreenRect;
use crate::theme;

use super::layered::{Dib, Kind, Overlay};

pub(super) const CLASS: PCWSTR = w!("ContextClipScreenshotNotice");
const DISPLAY_FOR: Duration = Duration::from_secs(5);
const MARGIN: u32 = 16;
const PADDING: u32 = 10;
const HEADER: u32 = 36;
const CLOSE_SIZE: u32 = 26;
const MAX_ATTACHED_SCREENSHOTS: u32 = 6;
const PREVIEW_WELL: [u8; 4] = theme::bgra(theme::WELL, 255);

pub(super) struct ScreenshotNotice {
    overlay: Overlay,
    close: ScreenRect,
    deadline: Instant,
}

impl ScreenshotNotice {
    pub(super) fn show(area: ScreenRect, crop: Size, bgra: &[u8], number: u32) -> Result<Option<Self>> {
        let Some(bounds) = card_bounds(area) else { return Ok(None) };
        let overlay = Overlay::create(Kind::ScreenshotNotice, bounds)?;
        let size = overlay.size();
        let close = close_button(size);
        let mut dib = Dib::new(size, None)?;
        paint_card(size, close, crop, bgra, dib.pixels_mut());
        draw_header(&mut dib, close.x, number)?;
        overlay.present_dib(&dib, None)?;
        Ok(Some(Self { overlay, close, deadline: Instant::now() + DISPLAY_FOR }))
    }

    pub(super) fn hwnd(&self) -> HWND {
        self.overlay.hwnd()
    }

    pub(super) fn dismisses(&self, point: PreviewPoint) -> bool {
        dismiss_hit(self.close, point)
    }

    pub(super) fn expired(&self, now: Instant) -> bool {
        now >= self.deadline
    }
}

pub(super) unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // Also refuse activation while the shell is busy and cannot route input.
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    // SAFETY: these are the original arguments passed by Win32.
    unsafe { super::wndproc(hwnd, msg, wparam, lparam) }
}

fn card_bounds(area: ScreenRect) -> Option<ScreenRect> {
    let width = area.width.saturating_sub(2 * MARGIN).min(272);
    let height = area.height.saturating_sub(2 * MARGIN).min(184);
    if width < 142 || height <= HEADER + PADDING {
        return None;
    }
    Some(ScreenRect {
        x: area.x + (area.width - width - MARGIN) as i32,
        y: area.y + (area.height - height - MARGIN) as i32,
        width,
        height,
    })
}

fn close_button(size: Size) -> ScreenRect {
    ScreenRect {
        x: (size.width() - PADDING - CLOSE_SIZE) as i32,
        y: ((HEADER - CLOSE_SIZE) / 2) as i32,
        width: CLOSE_SIZE,
        height: CLOSE_SIZE,
    }
}

fn dismiss_hit(close: ScreenRect, point: PreviewPoint) -> bool {
    close.contains(point.x, point.y)
}

fn paint_card(size: Size, close: ScreenRect, crop: Size, bgra: &[u8], dst: &mut [u8]) {
    let (w, h) = (size.width(), size.height());
    let mut fill = |x, y, width, height, color: [u8; 4]| {
        for row in y..y + height {
            let start = pixel_offset(w, x, row);
            let end = pixel_offset(w, x + width, row);
            for pixel in dst[start..end].chunks_exact_mut(4) {
                pixel.copy_from_slice(&color);
            }
        }
    };
    fill(0, 0, w, h, theme::bgra(theme::BORDER, 255));
    fill(1, 1, w - 2, h - 2, theme::bgra(theme::SHELL, 255));
    let (well_w, well_h) = (w - 2 * PADDING, h - HEADER - PADDING);
    fill(PADDING, HEADER, well_w, well_h, PREVIEW_WELL);
    let (cx, cy) = (close.x as u32, close.y as u32);
    fill(cx, cy, CLOSE_SIZE, CLOSE_SIZE, theme::bgra(theme::CONTROL, 255));
    for i in 0..10 {
        let ink = theme::bgra(theme::TEXT, 255);
        fill(cx + 8 + i, cy + 8 + i, 2, 1, ink);
        fill(cx + 17 - i, cy + 8 + i, 2, 1, ink);
    }

    let (sw, sh) = (u64::from(crop.width()), u64::from(crop.height()));
    let (max_w, max_h) = (u64::from(well_w).min(sw), u64::from(well_h).min(sh));
    let (tw, th) = if max_w * sh <= max_h * sw {
        (max_w, (max_w * sh / sw).max(1))
    } else {
        ((max_h * sw / sh).max(1), max_h)
    };
    let thumb = Size::new(tw as u32, th as u32).expect("non-empty preview");
    let left = PADDING + (well_w - thumb.width()) / 2;
    let top = HEADER + (well_h - thumb.height()) / 2;
    // Sample straight into the bounded DIB, never allocate a second crop.
    for y in 0..thumb.height() {
        for x in 0..thumb.width() {
            let (sx, sy) = to_frame(x, y, crop, thumb);
            let src = pixel_offset(crop.width(), sx, sy);
            let out = pixel_offset(w, left + x, top + y);
            dst[out..out + 3].copy_from_slice(&bgra[src..src + 3]);
        }
    }
}

fn pixel_offset(width: u32, x: u32, y: u32) -> usize {
    (y as usize * width as usize + x as usize) * 4
}

fn attachment_label(number: u32) -> String {
    if number <= MAX_ATTACHED_SCREENSHOTS {
        format!("Eligible for /rec: {number} of {MAX_ATTACHED_SCREENSHOTS}")
    } else {
        "/rec limit reached".into()
    }
}

fn draw_header(dib: &mut Dib, close_x: i32, number: u32) -> Result<()> {
    let dc = dib.dc();
    let label = attachment_label(number);
    let line_height = HEADER as i32 / 2;
    // SAFETY: the DIB owns `dc`, GDI owns the font, and each text buffer and
    // rectangle live through their synchronous draw.
    unsafe {
        let _ = SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
        let _ = SetBkMode(dc, TRANSPARENT);
        let lines = [("Screenshot saved locally", theme::TEXT), (label.as_str(), theme::MUTED)];
        for (row, (line, color)) in lines.into_iter().enumerate() {
            let top = row as i32 * line_height;
            let mut rect = RECT { left: PADDING as i32, top, right: close_x - 4, bottom: top + line_height };
            let mut text: Vec<u16> = line.encode_utf16().collect();
            let _ = SetTextColor(dc, theme::colorref(color));
            if DrawTextW(dc, &mut text, &mut rect, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX) == 0 {
                return Err(Error::from_win32());
            }
        }
        GdiFlush().ok()?;
    }
    // GDI text can clear the alpha byte. The card is explicitly opaque.
    for pixel in dib.pixels_mut().chunks_exact_mut(4) {
        pixel[3] = 255;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_notice_reports_the_rec_attachment_limit_without_blocking_saves() {
        assert_eq!(attachment_label(1), "Eligible for /rec: 1 of 6");
        assert_eq!(attachment_label(6), "Eligible for /rec: 6 of 6");
        assert_eq!(attachment_label(7), "/rec limit reached");
        let pi_staging = include_str!("../../../../extensions/pi-contextclip/staging.ts");
        assert!(pi_staging.lines().any(|line| line == format!("const MAX_ATTACHED_SCREENSHOTS = {MAX_ATTACHED_SCREENSHOTS};")));

    }

    #[test]
    fn screenshot_notice_fits_the_work_area_and_only_the_close_button_dismisses() {
        let work = ScreenRect { x: -180, y: -100, width: 180, height: 100 };
        let bounds = card_bounds(work).unwrap();
        assert_eq!(bounds, ScreenRect { x: -164, y: -84, width: 148, height: 68 });
        let close = close_button(Size::new(bounds.width, bounds.height).unwrap());
        assert!(dismiss_hit(close, PreviewPoint { x: close.x, y: close.y }));
        assert!(!dismiss_hit(close, PreviewPoint { x: close.x + CLOSE_SIZE as i32, y: close.y }));
        assert!(!dismiss_hit(close, PreviewPoint { x: close.x, y: HEADER as i32 + 1 }));
    }

    #[test]
    fn screenshot_notice_visual_identity_preserves_crop_proportions() {
        let size = Size::new(148, 68).unwrap();
        let crop = Size::new(100, 50).unwrap();
        let mut bgra = Vec::new();
        for y in 0..50u8 {
            for x in 0..100u8 {
                bgra.extend([x, y, 117, 0]);
            }
        }
        let mut dib = Dib::new(size, None).unwrap();
        let close = close_button(size);
        paint_card(size, close, crop, &bgra, dib.pixels_mut());
        let pixel = |x, y| pixel_offset(size.width(), x, y);
        let pixels = dib.pixels_mut();
        assert_eq!(pixels[pixel(0, 0)..][..4], [84, 78, 75, 255]);
        assert_eq!(pixels[pixel(1, 1)..][..4], [40, 39, 39, 255]);
        assert_eq!(pixels[pixel(close.x as u32, close.y as u32)..][..4], [55, 52, 51, 255]);
        // 128×22 well, 44×22 thumbnail, centred horizontally.
        assert_eq!(pixels[pixel(51, 36)..][..4], [24, 23, 23, 255]);
        assert_eq!(pixels[pixel(52, 36)..][..4], [0, 0, 117, 255]);
        assert_eq!(pixels[pixel(95, 57)..][..4], [97, 47, 117, 255]);
        assert_eq!(pixels[pixel(96, 57)..][..4], [24, 23, 23, 255]);
        draw_header(&mut dib, close.x, 1).unwrap();
        let pixels = dib.pixels_mut();
        assert!((1..HEADER).any(|y| {
            pixels[pixel(PADDING, y)..pixel(close.x as u32 - 4, y)]
                .chunks_exact(4).any(|p| p[0] > 160 && p[3] == 255)
        }));
    }

    #[test]
    fn screenshot_notice_refuses_mouse_activation_without_routing_through_the_app() {
        // SAFETY: this branch handles the synthetic message without consulting the window.
        let result = unsafe { wndproc(HWND::default(), WM_MOUSEACTIVATE, WPARAM(0), LPARAM(0)) };
        assert_eq!(result.0, MA_NOACTIVATE as isize);
    }
}
