//! Themed, nonactivating tooltips for Win32 controls.

use recorder_interaction::{PixelRect, Size};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, DEFAULT_CHARSET, DT_CALCRECT,
    DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DeleteObject, DrawTextW, FF_DONTCARE, FW_NORMAL,
    GdiFlush, GetDC, HFONT, OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows::core::{Error, Result, w};

use super::layered::{Dib, Kind, Overlay};
use super::raise_overlay;
use crate::sources::ScreenRect;
use crate::toolbar::paint_rounded_box;
use crate::{desktop, theme, tooltip::place};

#[derive(Default)]
pub(super) struct Tooltip(Option<Popup>);

struct Popup {
    owner: HWND,
    overlay: Overlay,
    anchor: ScreenRect,
    text: String,
}

impl Tooltip {
    /// Show below a control whose bounds are in physical screen pixels.
    /// Call on the owner's UI thread and hide or drop before destroying the owner.
    pub(super) fn show(&mut self, owner: HWND, anchor: ScreenRect, text: &str) -> Result<()> {
        let popup = self.0.take().filter(|popup| popup.owner == owner);
        if text.is_empty() {
            return Ok(());
        }
        let popup = match popup {
            Some(popup) if popup.anchor == anchor && popup.text == text => popup,
            previous => {
                let work = desktop::work_area_at(anchor.x + anchor.width as i32 / 2,
                    anchor.y + anchor.height as i32 / 2).ok_or_else(Error::from_win32)?;
                if work.width <= 2 * PAD_X {
                    return Ok(());
                }
                let (size, dib) = render(owner, text, work.width)?;
                let bounds = place(anchor, size, work);
                let mut overlay = match previous {
                    Some(popup) => popup.overlay,
                    None => Overlay::create(Kind::Tooltip(owner), bounds)?,
                };
                overlay.set_bounds(bounds);
                overlay.present_dib(&dib, None)?;
                Popup { owner, overlay, anchor, text: text.to_owned() }
            }
        };
        raise_overlay(popup.overlay.hwnd())?;
        self.0 = Some(popup);
        Ok(())
    }

    pub(super) fn hide(&mut self) {
        self.0 = None;
    }

    /// Keep a visible popup above sibling controls after their explicit z-order updates.
    pub(super) fn raise(&self) {
        if let Some(popup) = &self.0 {
            let _ = raise_overlay(popup.overlay.hwnd());
        }
    }
}

/// Translate an overlay-local control rectangle to the screen.
pub(super) fn screen_anchor(bounds: ScreenRect, local: PixelRect) -> ScreenRect {
    ScreenRect {
        x: bounds.x + local.x as i32, y: bounds.y + local.y as i32,
        width: local.width, height: local.height,
    }
}

const PAD_X: u32 = 10;
const PAD_Y: u32 = 6;

fn render(owner: HWND, text: &str, max_width: u32) -> Result<(Size, Dib)> {
    // SAFETY: GDI copies the static face name; the font remains live until both DCs deselect it.
    let font = unsafe {
        CreateFontW(-15, 0, 0, 0, FW_NORMAL.0 as i32, 0, 0, 0, DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY,
            FF_DONTCARE.0 as u32, w!("Segoe UI"))
    };
    if font.is_invalid() {
        return Err(Error::from_win32());
    }
    let result = (|| {
        let mut text: Vec<u16> = text.encode_utf16().collect();
        let measured = measure(owner, font, &mut text)?;
        let width = (measured.right as u32 + 2 * PAD_X).min(max_width);
        let height = measured.bottom as u32 + 2 * PAD_Y;
        let size = Size::new(width, height).expect("non-empty padded tooltip");
        let mut dib = Dib::new(size, None)?;
        // Both fills are opaque (already premultiplied BGRA); corners stay transparent.
        paint_rounded_box(dib.pixels_mut(), width, PixelRect { x: 0, y: 0, width, height }, 6,
            theme::bgra(theme::WELL, 255), Some(theme::bgra(theme::BORDER, 255)));
        let rect = RECT { left: PAD_X as i32, top: PAD_Y as i32,
            right: (width - PAD_X) as i32, bottom: (height - PAD_Y) as i32 };
        draw_text(&mut dib, font, &mut text, rect, width)?;
        Ok((size, dib))
    })();
    // SAFETY: the measurement and draw both deselect this font before returning.
    let _ = unsafe { DeleteObject(font.into()) };
    result
}

fn measure(owner: HWND, font: HFONT, text: &mut [u16]) -> Result<RECT> {
    // SAFETY: this borrows the live owner's DC, restoring its font before releasing it.
    unsafe {
        let dc = GetDC(Some(owner));
        if dc.is_invalid() {
            return Err(Error::from_win32());
        }
        let previous = SelectObject(dc, font.into());
        let result = if previous.is_invalid() {
            Err(Error::from_win32())
        } else {
            let mut rect = RECT::default();
            let height = DrawTextW(dc, text, &mut rect, DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX);
            let result = if height == 0 { Err(Error::from_win32()) } else { Ok(rect) };
            SelectObject(dc, previous);
            result
        };
        ReleaseDC(Some(owner), dc);
        result
    }
}

fn draw_text(dib: &mut Dib, font: HFONT, text: &mut [u16], rect: RECT, width: u32) -> Result<()> {
    let dc = dib.dc();
    // SAFETY: all drawing uses the DIB's live DC and synchronous text/rect borrows.
    unsafe {
        let previous = SelectObject(dc, font.into());
        if previous.is_invalid() {
            return Err(Error::from_win32());
        }
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, theme::colorref(theme::TEXT));
        let mut draw_rect = rect;
        let drawn = DrawTextW(dc, text, &mut draw_rect, DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);
        let result = if drawn == 0 { Err(Error::from_win32()) } else { GdiFlush().ok() };
        SelectObject(dc, previous);
        result?;
    }
    // GDI may clear alpha within the clipped text rectangle, which is fully opaque.
    let pixels = dib.pixels_mut();
    for y in rect.top..rect.bottom {
        for x in rect.left..rect.right {
            pixels[(y as usize * width as usize + x as usize) * 4 + 3] = 255;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GW_HWNDPREV, GW_OWNER, GWL_EXSTYLE, GetWindow,
        GetWindowDisplayAffinity, GetWindowLongPtrW, IsWindow, IsWindowVisible, SW_SHOWNOACTIVATE,
        ShowWindow, WDA_EXCLUDEFROMCAPTURE, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows::core::PCWSTR;

    struct TestOwner(HWND);

    impl Drop for TestOwner {
        fn drop(&mut self) {
            // SAFETY: this test owns the off-screen window on its creating thread.
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }

    #[test]
    fn tooltip_stays_above_its_owner_after_a_layered_repaint_and_hides() {
        let anchor = ScreenRect { x: -32000, y: -32000, width: 40, height: 32 };
        // SAFETY: this is a synthetic off-screen window that never activates.
        let root = TestOwner(unsafe {
            let hwnd = CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, w!("STATIC"), PCWSTR::null(),
                WS_POPUP, anchor.x, anchor.y, 1, 1, None, None, None, None).unwrap();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            hwnd
        });
        let mut owner = Overlay::create(Kind::Tooltip(root.0), anchor).unwrap();
        owner.present_with(|pixels| pixels.fill(255)).unwrap();
        let mut tip = Tooltip::default();
        tip.show(owner.hwnd(), anchor, "Pen & highlighter · Ctrl+Alt+D").unwrap();
        let hwnd = tip.0.as_ref().unwrap().overlay.hwnd();
        let style = WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_TRANSPARENT;
        // SAFETY: both owned overlays are live and on the creating thread.
        unsafe {
            assert_eq!(GetWindow(hwnd, GW_OWNER).unwrap(), owner.hwnd());
            assert!(IsWindowVisible(hwnd).as_bool());
            assert_eq!(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & style.0, style.0);
            let mut affinity = 0;
            GetWindowDisplayAffinity(hwnd, &mut affinity).unwrap();
            assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0);
        }
        owner.set_bounds(ScreenRect { x: anchor.x + 10, ..anchor });
        owner.present_with(|pixels| pixels.fill(128)).unwrap();
        raise_overlay(owner.hwnd()).unwrap();
        // SAFETY: the owner is live; its tooltip must still precede it in z-order.
        assert_eq!(unsafe { GetWindow(owner.hwnd(), GW_HWNDPREV) }.unwrap(), hwnd);
        tip.hide();
        // SAFETY: querying a just-destroyed handle on the same thread.
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
    }
}
