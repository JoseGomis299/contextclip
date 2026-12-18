//! Retained presentation of the frozen canvas, and hover tips shared with the toolbar.

use recorder_interaction::{PixelRect, PreviewPoint, RgbaLayer};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::core::Result;

use crate::canvas::{Board, BoardAction, bounding};
use crate::canvas_controls::{PaletteItem, PanelGrid, PanelView};
use crate::config::Config;
use crate::session::Frame;
use crate::sources::ScreenRect;
use crate::toolbar::ToolbarState;
use super::layered::{Dib, Kind, Overlay};
use super::tooltip::{Tooltip, screen_anchor};
use super::log;

/// The canvas window: a [`Board`] presented through a retained DIB.
pub(super) struct Canvas {
    pub(super) overlay: Overlay,
    pub(super) board: Board,
    panel: Option<Panel>,
    dib: Dib,
    needs_full_present: bool,
}

/// A nonactivating sibling window so controls can sit below the pencil
/// even when the recorded source is a small or maximized window elsewhere.
struct Panel {
    tip: Tooltip, // Drop before its owning overlay.
    overlay: Overlay,
    shown: Option<(ScreenRect, PanelGrid, PanelView)>,
}

impl Canvas {
    pub(super) fn new(overlay: Overlay, frame: Frame) -> Result<Self> {
        let size = overlay.size();
        let mut this = Self {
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
            self.panel = Some(Panel {
                tip: Tooltip::default(), overlay: Overlay::create(Kind::Toolbar, bounds)?, shown: None,
            });
        }
        let panel = self.panel.as_mut().expect("panel prepared");
        if !panel.shown.is_some_and(|(old, _, picture)| old == bounds && picture == view) {
            panel.overlay.set_bounds(bounds);
            panel.overlay.present_layer(&grid.render(view))?;
            panel.shown = Some((bounds, grid, view));
        }
        Ok(())
    }

    pub(super) fn hide_panel(&mut self) {
        self.panel = None;
        self.board.hover_control(None);
    }

    pub(super) fn panel_hwnd(&self) -> Option<HWND> {
        self.panel.as_ref().map(|panel| panel.overlay.hwnd())
    }

    pub(super) fn hide_tip(&mut self) {
        if let Some(panel) = &mut self.panel {
            panel.tip.hide();
        }
    }

    pub(super) fn raise_tip(&self) {
        if let Some(panel) = &self.panel {
            panel.tip.raise();
        }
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

    /// Hover takes precedence; a keyboard-focused RGB value stays anchored to its slider.
    pub(super) fn update_tip(&mut self, config: &Config) {
        let Some(panel) = self.panel.as_mut() else { return };
        let target = panel.shown.and_then(|(bounds, grid, view)| {
            let item = view.tip_item()?;
            // SAFETY: query only; a tooltip must never acquire keyboard focus.
            if view.focus_tip_item() == Some(item) && unsafe { GetForegroundWindow() } != self.overlay.hwnd() {
                return None;
            }
            let (_, rect) = grid.items(view).find(|(candidate, _)| *candidate == item)?;
            Some((screen_anchor(bounds, rect), item.tooltip(&view.brush, config)))
        });
        if let Some((anchor, text)) = target {
            if let Err(error) = panel.tip.show(panel.overlay.hwnd(), anchor, &text) {
                log(&format!("cannot show drawing tooltip: {error}"));
            }
        } else {
            panel.tip.hide();
        }
    }
}
