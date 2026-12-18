//! Layered overlay windows over the recorded source that screen capture
//! never sees.

use std::ptr::NonNull;

use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, HBITMAP, HDC, HGDIOBJ, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, IsWindowVisible, SW_SHOW, SW_SHOWNOACTIVATE, SetForegroundWindow,
    SetWindowDisplayAffinity,
    ShowWindow, ULW_ALPHA, ULW_EX_NORESIZE, UPDATE_LAYERED_WINDOW_FLAGS, UPDATELAYEREDWINDOWINFO,
    UpdateLayeredWindow, UpdateLayeredWindowIndirect,
    WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{Error, Result, w};

use recorder_interaction::{PixelRect, RgbaLayer, Size};

use super::{CAMERA_CLASS, OVERLAY_CLASS, TOOLBAR_CLASS, instance, screenshot_notice::CLASS};
use crate::pixels::premultiply_into;
use crate::sources::ScreenRect;


#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Passes all input through and never takes focus.
    ClickThrough,
    /// Takes pointer and keyboard input.
    Interactive,
    /// Takes mouse clicks and drags without ever stealing keyboard focus.
    Toolbar,
    /// Takes pointer input without taking focus, even when clicked to dismiss.
    ScreenshotNotice,
    /// Interactive floating camera PiP / fullscreen window (supports drag, resize, double-click, Esc).
    Camera,
    /// A click-through popup owned by the window hosting its anchor.
    Tooltip(HWND),
}

/// An overlay window, destroyed on drop.
pub struct Overlay {
    hwnd: HWND,
    size: Size,
    origin: POINT,
    /// Retained source surface for [`Overlay::present`], reused while the size holds.
    surface: Option<Dib>,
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
            Kind::ClickThrough | Kind::Tooltip(_) => style |= WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            Kind::Toolbar | Kind::ScreenshotNotice => style |= WS_EX_NOACTIVATE,
            Kind::Interactive | Kind::Camera => {}
        }
        let (width, height) = (size.width() as i32, size.height() as i32);
        let (class, owner) = match kind {
            Kind::Toolbar => (TOOLBAR_CLASS, None),
            Kind::Camera => (CAMERA_CLASS, None),
            Kind::ScreenshotNotice => (CLASS, None),
            Kind::ClickThrough | Kind::Interactive => (OVERLAY_CLASS, None),
            Kind::Tooltip(owner) => (w!("STATIC"), Some(owner)),
        };
        // SAFETY: app classes are registered in `run`; STATIC is built in.
        // An optional owner is a live top-level window on this thread.
        let hwnd = unsafe {
            CreateWindowExW(style, class, w!("Video Prompting overlay"), WS_POPUP, origin.x, origin.y, width, height, owner, None, Some(instance()), None)?
        };
        let overlay = Self { hwnd, size, origin, surface: None };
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

    /// Shows the window with a straight-RGBA `layer` sized to the overlay,
    /// premultiplied straight into the retained surface.
    pub fn present_layer(&mut self, layer: &RgbaLayer) -> Result<()> {
        assert_eq!(layer.size(), self.size, "overlay buffer size");
        self.present_with(|pixels| premultiply_into(layer, pixels))
    }

    /// `fill` must write every byte of the overlay's premultiplied BGRA.
    pub(super) fn present_with(&mut self, fill: impl FnOnce(&mut [u8])) -> Result<()> {
        fill(surface_for(&mut self.surface, self.size)?.pixels_mut());
        let surface = self.surface.as_ref().expect("surface just prepared");
        self.present_dib(surface, None)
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
                // Repaints and geometry updates must not reshuffle the topmost group.
                if !IsWindowVisible(self.hwnd).as_bool() {
                    let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                }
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

/// The surface in `slot`, created only when missing or of another size.
fn surface_for(slot: &mut Option<Dib>, size: Size) -> Result<&mut Dib> {
    if slot.as_ref().is_none_or(|dib| dib.size != size) {
        *slot = None; // Release the old GDI objects before allocating new ones.
        *slot = Some(Dib::new(size, None)?);
    }
    Ok(slot.as_mut().expect("surface just created"))
}

#[cfg(test)]
thread_local! {
    static DIBS_CREATED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Dib {
    pub(super) fn new(size: Size, bgra: Option<&[u8]>) -> Result<Self> {
        #[cfg(test)]
        DIBS_CREATED.with(|count| count.set(count.get() + 1));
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

    pub(super) fn dc(&self) -> HDC {
        self.dc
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

#[cfg(test)]
mod tests {
    use super::*;

    fn created() -> usize {
        DIBS_CREATED.with(std::cell::Cell::get)
    }

    #[test]
    fn repeated_presents_of_one_size_reuse_a_single_surface() {
        let mut slot = None;
        let small = Size::new(4, 2).unwrap();
        let before = created();
        for frame in 0..30u8 {
            let pixels = surface_for(&mut slot, small).unwrap().pixels_mut();
            pixels.fill(frame);
            assert!(pixels.iter().all(|&byte| byte == frame));
        }
        assert_eq!(created() - before, 1, "one DIB for 30 same-size presents");

        let wide = Size::new(8, 2).unwrap();
        let resized = surface_for(&mut slot, wide).unwrap();
        assert_eq!((resized.size, resized.pixels_mut().len()), (wide, 8 * 2 * 4));
        assert_eq!(created() - before, 2, "a new size makes exactly one new DIB");
    }
}
