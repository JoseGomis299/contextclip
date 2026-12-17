//! Layered overlay windows over the recorded source that screen capture
//! never sees.

use std::ptr::NonNull;

use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, HBITMAP, HDC, HGDIOBJ, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, SW_SHOW, SW_SHOWNOACTIVATE, SetForegroundWindow, SetWindowDisplayAffinity,
    ShowWindow, ULW_ALPHA, ULW_EX_NORESIZE, UPDATE_LAYERED_WINDOW_FLAGS, UPDATELAYEREDWINDOWINFO,
    UpdateLayeredWindow, UpdateLayeredWindowIndirect,
    WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{Error, Result, w};

use recorder_interaction::{PixelRect, Size};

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
        self.present_dib(&Dib::new(self.size, Some(bgra))?, None)
    }

    /// First paint is full. Subsequent paints may upload only `dirty`.
    pub(super) fn present_dib(&self, dib: &Dib, dirty: Option<PixelRect>) -> Result<()> {
        assert_eq!(dib.size, self.size, "overlay buffer size");
        let size = SIZE { cx: self.size.width() as i32, cy: self.size.height() as i32 };
        let origin = POINT::default();
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
            ..Default::default()
        };
        // SAFETY: each call borrows a live DC and stack values that outlive the call.
        unsafe {
            if let Some(r) = dirty {
                let rect = RECT {
                    left: r.x as i32, top: r.y as i32,
                    right: (r.x + r.width) as i32, bottom: (r.y + r.height) as i32,
                };
                let info = UPDATELAYEREDWINDOWINFO {
                    cbSize: std::mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
                    pptDst: &self.origin,
                    psize: &size,
                    hdcSrc: dib.dc,
                    pptSrc: &origin,
                    pblend: &blend,
                    dwFlags: UPDATE_LAYERED_WINDOW_FLAGS(ULW_ALPHA.0 | ULW_EX_NORESIZE.0),
                    prcDirty: &rect,
                    ..Default::default()
                };
                UpdateLayeredWindowIndirect(self.hwnd, &info).ok()?;
            } else {
                UpdateLayeredWindow(self.hwnd, None, Some(&self.origin), Some(&size), Some(dib.dc),
                    Some(&origin), COLORREF(0), Some(&blend), ULW_ALPHA)?;
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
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

/// A top-down premultiplied BGRA source surface. The canvas keeps one for
/// its lifetime and writes changed pixels directly into it before presenting.
pub(super) struct Dib {
    size: Size,
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: NonNull<u8>,
}

impl Dib {
    pub(super) fn new(size: Size, bgra: Option<&[u8]>) -> Result<Self> {
        let (width, height) = (size.width() as i32, size.height() as i32);
        let len = width as usize * height as usize * 4;
        if let Some(bgra) = bgra {
            assert_eq!(bgra.len(), len, "overlay buffer size");
        }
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
        // SAFETY: Win32 allocates the bits for the dimensions above; the DC
        // and bitmap are cleaned up here on failure, or by `Drop` on success.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return Err(Error::from_win32());
            }
            let mut bits = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bitmap) => bitmap,
                Err(error) => {
                    let _ = DeleteDC(dc);
                    return Err(error);
                }
            };
            let previous = SelectObject(dc, bitmap.into());
            if previous.is_invalid() {
                let error = Error::from_win32();
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(dc);
                return Err(error);
            }
            // A successful CreateDIBSection returns the bits along with the bitmap.
            let bits = NonNull::<u8>::new(bits.cast()).expect("DIB bits");
            // Initialize before exposing the pixels, without a second copy for immediate paints.
            if let Some(bgra) = bgra {
                std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.as_ptr(), len);
            } else {
                bits.as_ptr().write_bytes(0, len);
            }
            Ok(Self { size, dc, bitmap, previous, bits })
        }
    }

    pub(super) fn pixels_mut(&mut self) -> &mut [u8] {
        let len = self.size.width() as usize * self.size.height() as usize * 4;
        // SAFETY: `bits` belongs to this live DIB, is initialized and has
        // exactly `len` bytes. `&mut self` excludes simultaneous presentation.
        unsafe { std::slice::from_raw_parts_mut(self.bits.as_ptr(), len) }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        // SAFETY: each GDI object is owned by this DIB; deselect before deleting.
        unsafe {
            SelectObject(self.dc, self.previous);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        // SAFETY: the window belongs to this thread and is destroyed once.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}
