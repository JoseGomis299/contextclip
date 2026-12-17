//! Retained presentation of the frozen canvas, and hover tips shared with the toolbar.

use recorder_interaction::{FrozenCanvas, PixelRect, PreviewPoint, PreviewRect, RgbaLayer};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::Controls::{
    ICC_WIN95_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, TOOLTIPS_CLASSW, TTF_TRACK, TTF_TRANSPARENT,
    TTM_ADDTOOLW, TTM_TRACKACTIVATE, TTM_TRACKPOSITION, TTM_UPDATETIPTEXTW, TTS_ALWAYSTIP, TTS_NOPREFIX, TTTOOLINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetCursorPos, SendMessageW, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
    WINDOW_STYLE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{Error, PCWSTR, PWSTR, Result};

use crate::backend::Frame;
use crate::canvas::{Brush, CanvasKey, PALETTE_ORIGIN, close_hit, close_tooltip, palette_hit, render_palette};
use crate::config::Config;
use crate::pixels::{canvas_window_damage, compose_canvas_region};
use crate::win::layered::{Dib, Overlay};

pub(super) struct Canvas {
    pub(super) tip: Option<HoverTip>, // Destroy before the owning overlay.
    pub(super) overlay: Overlay,
    pub(super) canvas: FrozenCanvas<Vec<u8>>,
    brush: Brush,
    palette: RgbaLayer,
    dib: Dib,
    recording_dirty: bool,
    needs_full_present: bool,
}

impl Canvas {
    pub(super) fn new(overlay: Overlay, frame: Frame) -> Result<Self> {
        let size = overlay.size();
        let brush = Brush::default();
        let mut this = Self {
            tip: None,
            overlay,
            canvas: FrozenCanvas::new(frame, PreviewRect::new(0, 0, size)),
            brush,
            palette: render_palette(&brush),
            dib: Dib::new(size, None)?,
            recording_dirty: false,
            needs_full_present: true,
        };
        this.paint(None)?;
        Ok(this)
    }

    pub(super) fn begin(&mut self, at: PreviewPoint) {
        self.canvas.begin(self.brush.tool(), at);
    }

    pub(super) fn apply(&mut self, key: CanvasKey) -> Result<()> {
        if key == CanvasKey::Undo {
            self.canvas.undo();
            return self.redraw();
        }
        let previous = self.brush;
        self.brush.apply(key);
        if previous != self.brush {
            self.palette = render_palette(&self.brush);
            let (x, y) = PALETTE_ORIGIN;
            let size = self.palette.size();
            self.paint(Some(PixelRect { x, y, width: size.width(), height: size.height() }))?;
        }
        Ok(())
    }

    /// Processes raster damage without rebuilding the frozen image or uploading the whole window.
    pub(super) fn redraw(&mut self) -> Result<()> {
        if let Some(damage) = self.canvas.take_damage() {
            self.recording_dirty = true;
            if let Some(dirty) = canvas_window_damage(damage, self.canvas.base().size, self.overlay.size()) {
                self.paint(Some(dirty))?;
            }
        }
        Ok(())
    }

    /// The recorder still takes an owned full raster. Drain once per capture tick and
    /// at stroke boundaries, not on every pointer movement. `Some(None)` clears ink.
    pub(super) fn take_recording_update(&mut self) -> Option<Option<RgbaLayer>> {
        std::mem::take(&mut self.recording_dirty)
            .then(|| (!self.canvas.marks().is_empty()).then(|| self.canvas.layer().clone()))
    }

    pub(super) fn hover(&mut self, point: Option<PreviewPoint>, config: &Config) {
        let Some(tip) = self.tip.as_mut() else { return };
        let text = point.and_then(|at| {
            if close_hit(at.x, at.y) {
                Some(close_tooltip(config))
            } else {
                palette_hit(at.x, at.y).map(|item| item.tooltip())
            }
        });
        tip.set(text.as_deref());
    }

    fn paint(&mut self, dirty: Option<PixelRect>) -> Result<()> {
        let size = self.overlay.size();
        let full = PixelRect { x: 0, y: 0, width: size.width(), height: size.height() };
        let dirty = dirty.filter(|_| !self.needs_full_present).map(|r| PixelRect {
            width: r.width.min(size.width().saturating_sub(r.x)),
            height: r.height.min(size.height().saturating_sub(r.y)),
            ..r
        });
        if dirty.is_some_and(|r| r.width == 0 || r.height == 0) {
            return Ok(());
        }
        compose_canvas_region(self.canvas.base(), self.canvas.layer(), &self.palette, PALETTE_ORIGIN,
            size, dirty.unwrap_or(full), self.dib.pixels_mut());
        let result = self.overlay.present_dib(&self.dib, dirty);
        // If a paint fails, the window may be behind the DIB. Resync on the next change.
        self.needs_full_present = result.is_err();
        result
    }
}

/// One non-activating native tooltip for an overlay; the caller owns hover/leave tracking.
pub(super) struct HoverTip {
    hwnd: HWND,
    tool: TTTOOLINFOW,
    text: Vec<u16>,
    visible: bool,
}

impl HoverTip {
    pub(super) fn new(owner: HWND) -> Result<Self> {
        // SAFETY: initializes common controls and creates an owned popup on the UI thread.
        let hwnd = unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_WIN95_CLASSES,
            }).ok()?;
            CreateWindowExW(WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, TOOLTIPS_CLASSW, PCWSTR::null(),
                WS_POPUP | WINDOW_STYLE(TTS_ALWAYSTIP | TTS_NOPREFIX), 0, 0, 0, 0, Some(owner), None, None, None)?
        };
        let mut tip = Self {
            hwnd,
            tool: TTTOOLINFOW {
                // TTTOOLINFOW_V2_SIZE: the v5 common controls reject the v6-only lpReserved tail.
                cbSize: std::mem::offset_of!(TTTOOLINFOW, lpReserved) as u32,
                hwnd: owner,
                uFlags: TTF_TRACK | TTF_TRANSPARENT,
                uId: 1,
                ..Default::default()
            },
            text: vec![0],
            visible: false,
        };
        tip.tool.lpszText = PWSTR(tip.text.as_mut_ptr());
        // SAFETY: the popup is live; its tool info and text are owned by `tip`.
        unsafe {
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)?;
            if SendMessageW(hwnd, TTM_ADDTOOLW, None, Some(tip.tool_param())).0 == 0 {
                return Err(Error::from_win32());
            }
        }
        Ok(tip)
    }

    pub(super) fn set(&mut self, text: Option<&str>) {
        if let Some(text) = text {
            if self.visible && self.text.iter().copied().eq(text.encode_utf16().chain([0])) {
                return;
            }
            let mut cursor = POINT::default();
            // SAFETY: `cursor` is a valid out parameter.
            if unsafe { GetCursorPos(&mut cursor) }.is_err() {
                return;
            }
            let mut wide: Vec<_> = text.encode_utf16().chain([0]).collect();
            self.tool.lpszText = PWSTR(wide.as_mut_ptr());
            // The common-control message takes signed 16-bit screen coordinates.
            let pos = LPARAM((u32::from(cursor.x as u16) | (u32::from(cursor.y as u16) << 16)) as isize);
            // SAFETY: synchronous sends to our popup. Both old and new strings live through the update.
            unsafe {
                SendMessageW(self.hwnd, TTM_UPDATETIPTEXTW, None, Some(self.tool_param()));
                SendMessageW(self.hwnd, TTM_TRACKPOSITION, None, Some(pos));
                SendMessageW(self.hwnd, TTM_TRACKACTIVATE, Some(WPARAM(1)), Some(self.tool_param()));
            }
            self.text = wide;
            self.visible = true;
        } else if std::mem::take(&mut self.visible) {
            // SAFETY: the live tool is registered with this popup.
            unsafe { SendMessageW(self.hwnd, TTM_TRACKACTIVATE, Some(WPARAM(0)), Some(self.tool_param())) };
        }
    }

    fn tool_param(&self) -> LPARAM {
        LPARAM(std::ptr::from_ref(&self.tool) as isize)
    }
}

impl Drop for HoverTip {
    fn drop(&mut self) {
        // SAFETY: destroyed on its creating UI thread while the tool text still lives.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::Phase;
    use crate::toolbar::{ToolbarItem, ToolbarSnapshot};
    use windows::Win32::UI::Controls::TTM_GETTEXTW;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowDisplayAffinity, IsWindowVisible, SW_SHOWNOACTIVATE, ShowWindow,
    };
    use windows::core::w;

    struct TestOwner(HWND);

    impl Drop for TestOwner {
        fn drop(&mut self) {
            // SAFETY: this test owns the window on its creating thread.
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }

    #[test]
    #[ignore = "opens a synthetic native tooltip without recording"]
    fn native_hover_tip_shows_each_control_and_hides_without_recording() {
        // SAFETY: creates a synthetic, non-activating owner without moving the pointer.
        let owner = TestOwner(unsafe {
            let hwnd = CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, w!("STATIC"),
                PCWSTR::null(), WS_POPUP, -32000, -32000, 1, 1, None, None, None, None)
                .unwrap();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            hwnd
        });
        let mut tip = HoverTip::new(owner.0).unwrap();
        let config = Config::default();
        let state = ToolbarSnapshot {
            phase: Phase::Recording, frozen: false, trail: false, input_overlay: false,
            camera: false, audio_only: false, hovered: None,
        };
        let mut affinity = 0;
        // SAFETY: live popup and valid output pointer on the creating thread.
        unsafe { GetWindowDisplayAffinity(tip.hwnd, &mut affinity) }.unwrap();
        assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0);
        for item in ToolbarItem::ALL {
            let expected = item.tooltip(state, &config);
            tip.set(Some(&expected));
            let mut text = [0u16; 256];
            let tool = TTTOOLINFOW { lpszText: PWSTR(text.as_mut_ptr()), ..tip.tool };
            // SAFETY: synchronous native calls; tool and its destination are live.
            unsafe {
                assert!(IsWindowVisible(tip.hwnd).as_bool(), "{item:?}");
                SendMessageW(tip.hwnd, TTM_GETTEXTW, Some(WPARAM(text.len())),
                    Some(LPARAM(std::ptr::from_ref(&tool) as isize)));
            }
            let len = text.iter().position(|&ch| ch == 0).unwrap();
            assert_eq!(String::from_utf16_lossy(&text[..len]), expected);
        }
        tip.set(None);
        // SAFETY: the popup is still alive.
        assert!(!unsafe { IsWindowVisible(tip.hwnd) }.as_bool());
    }
}
