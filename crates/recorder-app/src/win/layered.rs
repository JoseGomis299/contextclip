//! Layered overlay windows over the recorded source that screen capture
//! never sees.

use windows::Win32::Foundation::{COLORREF, HWND, POINT, SIZE};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, SW_SHOW, SW_SHOWNOACTIVATE, SetForegroundWindow, SetWindowDisplayAffinity,
    ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{Result, w};

use recorder_interaction::Size;

use super::{CAMERA_CLASS, OVERLAY_CLASS, TOOLBAR_CLASS, instance};
use crate::sources::ScreenRect;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Passes all input through and never takes focus.
    ClickThrough,
    /// Takes pointer and keyboard input.
    Interactive,
    /// Takes mouse clicks and drags without ever stealing keyboard focus.
    Toolbar,
    /// Interactive floating camera PiP / fullscreen window (supports drag, resize, double-click, Esc).
    Camera,
}

/// An overlay window, destroyed on drop.
pub struct Overlay {
    hwnd: HWND,
    size: Size,
    origin: POINT,
}

impl Overlay {
    /// Creates the overlay covering `bounds` (the recorded source on screen)
    /// and hides it from capture. Fails rather than show something that
    /// would end up in the video.
    pub fn create(kind: Kind, bounds: ScreenRect) -> Result<Self> {
        let size = Size::new(bounds.width.max(1), bounds.height.max(1)).expect("non-zero");
        let origin = POINT { x: bounds.x, y: bounds.y };
        let mut style: WINDOW_EX_STYLE = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW;
        match kind {
            Kind::ClickThrough => style |= WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            Kind::Toolbar => style |= WS_EX_NOACTIVATE,
            Kind::Interactive | Kind::Camera => {}
        }
        let (width, height) = (size.width() as i32, size.height() as i32);
        let class = match kind {
            Kind::Toolbar => TOOLBAR_CLASS,
            Kind::Camera => CAMERA_CLASS,
            Kind::ClickThrough | Kind::Interactive => OVERLAY_CLASS,
        };
        // SAFETY: the class was registered by `run` before any overlay exists;
        // all pointers passed are static strings or null.
        let hwnd = unsafe {
            CreateWindowExW(style, class, w!("Video Prompting overlay"), WS_POPUP, origin.x, origin.y, width, height, None, None, Some(instance()), None)?
        };
        let overlay = Self { hwnd, size, origin };
        // SAFETY: `hwnd` is a live window owned by this thread.
        unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)? };
        Ok(overlay)
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Window size in pixels; window pixels are screen pixels.
    pub fn size(&self) -> Size {
        self.size
    }

    /// Updates the position and size applied on the next [`Overlay::present`].
    pub fn set_bounds(&mut self, bounds: ScreenRect) {
        self.origin = POINT { x: bounds.x, y: bounds.y };
        self.size = Size::new(bounds.width.max(1), bounds.height.max(1)).expect("non-zero");
    }

    /// Shows the window with `bgra` (premultiplied, sized to the overlay).
    pub fn present(&self, bgra: &[u8]) -> Result<()> {
        let (width, height) = (self.size.width() as i32, self.size.height() as i32);
        assert_eq!(bgra.len(), width as usize * height as usize * 4, "overlay buffer size");
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down rows
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        // SAFETY: the DIB section is created with exactly `width * height`
        // 32-bit pixels, so copying `bgra.len()` bytes stays in bounds; every
        // GDI object made here is deselected and deleted before returning.
        unsafe {
            let dc = CreateCompatibleDC(None);
            let mut bits = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bitmap) => bitmap,
                Err(error) => {
                    let _ = DeleteDC(dc);
                    return Err(error);
                }
            };
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), bgra.len());
            let previous = SelectObject(dc, bitmap.into());
            let size = SIZE { cx: width, cy: height };
            let result = UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&self.origin),
                Some(&size),
                Some(dc),
                Some(&POINT { x: 0, y: 0 }),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            SelectObject(dc, previous);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
            result?;
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
        Ok(())
    }

    /// Brings an interactive overlay to the front for keyboard input.
    pub fn focus(&self) {
        // SAFETY: `hwnd` is a live window owned by this thread.
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        // SAFETY: the window belongs to this thread and is destroyed once.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}
