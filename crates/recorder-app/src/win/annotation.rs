//! Retained presentation of the frozen canvas, and hover tips shared with the toolbar.

use recorder_interaction::{PixelRect, PreviewPoint, RgbaLayer};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::Controls::{
    ICC_WIN95_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, TOOLTIPS_CLASSW, TTF_TRACK, TTF_TRANSPARENT,
    TTM_ADDTOOLW, TTM_TRACKACTIVATE, TTM_TRACKPOSITION, TTM_UPDATETIPTEXTW, TTS_ALWAYSTIP, TTS_NOPREFIX, TTTOOLINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetCursorPos, GetForegroundWindow, SendMessageW, SetWindowDisplayAffinity,
    WDA_EXCLUDEFROMCAPTURE,
    WINDOW_STYLE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{Error, PCWSTR, PWSTR, Result};

use crate::canvas::{Board, BoardAction, bounding};
use crate::canvas_controls::{PaletteItem, PanelGrid, PanelView};
use crate::config::Config;
use crate::session::Frame;
use crate::sources::ScreenRect;
use crate::toolbar::ToolbarState;
use crate::win::layered::{Dib, Kind, Overlay};

/// The canvas window: a [`Board`] presented through a retained DIB.
pub(super) struct Canvas {
    pub(super) tip: Option<HoverTip>, // Destroy before the owning overlay.
    pub(super) overlay: Overlay,
    pub(super) board: Board,
    panel: Option<Panel>,
    dib: Dib,
    needs_full_present: bool,
}

/// A nonactivating sibling window so controls can sit below the pencil
/// even when the recorded source is a small or maximized window elsewhere.
struct Panel {
    overlay: Overlay,
    shown: Option<(ScreenRect, PanelGrid, PanelView)>,
}

impl Canvas {
    pub(super) fn new(overlay: Overlay, frame: Frame) -> Result<Self> {
        let size = overlay.size();
        let mut this = Self {
            tip: None,
            overlay,
            board: Board::new(frame, size),
            panel: None,
            dib: Dib::new(size, None)?,
            needs_full_present: true,
        };
        this.present()?;
        Ok(this)
    }

    /// Recomposes only the board's damaged regions into the DIB and uploads
    /// their bounds, without rebuilding the frozen image.
    pub(super) fn present(&mut self) -> Result<()> {
        let regions = self.board.take_damage();
        let Some(bounds) = regions.iter().copied().reduce(bounding) else { return Ok(()) };
        let size = self.overlay.size();
        let dirty = if self.needs_full_present {
            self.board.compose(PixelRect { x: 0, y: 0, width: size.width(), height: size.height() }, self.dib.pixels_mut());
            None
        } else {
            for r in &regions {
                self.board.compose(*r, self.dib.pixels_mut());
            }
            Some(bounds)
        };
        let result = self.overlay.present_dib(&self.dib, dirty);
        // If a paint fails, the window may be behind the DIB. Resync on the next change.
        self.needs_full_present = result.is_err();
        result
    }

    /// Drained once per capture tick and at stroke boundaries; see [`Board::take_recording_update`].
    pub(super) fn take_recording_update(&mut self) -> Option<Option<RgbaLayer>> {
        self.board.take_recording_update()
    }

    pub(super) fn present_panel(
        &mut self, area: ScreenRect, toolbar: Option<(&ToolbarState, ScreenRect)>,
    ) -> Result<()> {
        let grid = PanelGrid::new(area);
        let view = self.board.panel();
        let bounds = grid.bounds(area, toolbar, view);
        if self.panel.is_none() {
            self.panel = Some(Panel { overlay: Overlay::create(Kind::Toolbar, bounds)?, shown: None });
        }
        let panel = self.panel.as_mut().expect("panel prepared");
        if !panel.shown.is_some_and(|(old, _, picture)| old == bounds && picture == view) {
            panel.overlay.set_bounds(bounds);
            panel.overlay.present_layer(&grid.render(view))?;
            panel.shown = Some((bounds, grid, view));
        }
        Ok(())
    }

    pub(super) fn hide_panel(&mut self, config: &Config) {
        self.panel = None;
        self.board.hover_control(None);
        self.update_tip(config);
    }

    pub(super) fn panel_hwnd(&self) -> Option<HWND> {
        self.panel.as_ref().map(|panel| panel.overlay.hwnd())
    }

    pub(super) fn panel_dirty(&self) -> bool {
        self.panel.as_ref().and_then(|panel| panel.shown)
            .is_none_or(|(_, _, last)| last != self.board.panel())
    }

    pub(super) fn panel_covers(&self, x: i32, y: i32) -> bool {
        self.panel.as_ref().and_then(|panel| panel.shown).is_some_and(|(r, _, _)| r.contains(x, y))
    }

    pub(super) fn panel_hit(&self, at: PreviewPoint) -> Option<PaletteItem> {
        let (_, grid, view) = self.panel.as_ref()?.shown?;
        grid.hit(view, at)
    }

    pub(super) fn press_panel(&mut self, at: PreviewPoint) -> BoardAction {
        let press = self.panel.as_ref().and_then(|panel| panel.shown)
            .and_then(|(_, grid, view)| grid.press(view, at));
        press.map_or(BoardAction::Keep, |press| self.board.press_panel(press))
    }

    /// Show the hover tip under the pointer, or anchor a focused RGB channel's
    /// value to its slider so keyboard adjustments don't depend on the pointer.
    pub(super) fn update_tip(&mut self, config: &Config) {
        let Some(tip) = self.tip.as_mut() else { return };
        let Some((bounds, grid, view)) = self.panel.as_ref().and_then(|panel| panel.shown) else {
            tip.set(None);
            return;
        };
        let focused_item = view.focus_tip_item();
        // SAFETY: query only; a tooltip must never acquire keyboard focus.
        if focused_item.is_some() && unsafe { GetForegroundWindow() } != self.overlay.hwnd() {
            tip.set(None);
            return;
        }
        let anchor = focused_item.and_then(|focused| {
            let (_, rect) = grid.items(view).find(|(item, _)| *item == focused)?;
            Some(POINT { x: bounds.x + rect.x as i32, y: bounds.y + (rect.y + rect.height) as i32 })
        });
        tip.set_at(view.tooltip(config).as_deref(), anchor);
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
        self.set_at(text, None);
    }

    fn set_at(&mut self, text: Option<&str>, anchor: Option<POINT>) {
        if let Some(text) = text {
            let unchanged = self.visible && self.text.iter().copied().eq(text.encode_utf16().chain([0]));
            if unchanged && anchor.is_none() { return; }
            let mut cursor = anchor.unwrap_or_default();
            // SAFETY: `cursor` is a valid out parameter when no anchor has been supplied.
            if anchor.is_none() && unsafe { GetCursorPos(&mut cursor) }.is_err() {
                return;
            }
            // The common-control message takes signed 16-bit screen coordinates.
            let pos = LPARAM((u32::from(cursor.x as u16) | (u32::from(cursor.y as u16) << 16)) as isize);
            if unchanged {
                // The focused slider can move with the toolbar without changing its value.
                // SAFETY: synchronous send to the live tooltip.
                unsafe { SendMessageW(self.hwnd, TTM_TRACKPOSITION, None, Some(pos)) };
                return;
            }
            let mut wide: Vec<_> = text.encode_utf16().chain([0]).collect();
            self.tool.lpszText = PWSTR(wide.as_mut_ptr());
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
    use crate::session::Phase;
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
