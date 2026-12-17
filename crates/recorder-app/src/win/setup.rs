//! Discord-style hardware-accelerated native capture source picker for the
//! control pipe's setup mode.

mod preview;
mod render;

use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::sync::Once;
use std::time::Instant;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::{
    Dwm::{
        DWM_WINDOW_CORNER_PREFERENCE, DWMWA_CAPTION_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        DWMWINDOWATTRIBUTE, DwmSetWindowAttribute,
    },
    Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, IsWindowEnabled, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT,
    TrackMouseEvent, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::control::{Decision, shown};
use crate::remote_setup::{SetupAnswer, SetupChecks};
use crate::setup_ui::{
    DEFAULT_HEIGHT, DEFAULT_WIDTH, FocusTarget, HitTarget, SetupLayout, SetupTab, SetupUiState,
};
use crate::sources::Source;

use super::{instance, wide};

const SETUP_CLASS: PCWSTR = w!("VideoPromptingCaptureSetup");
const TIMER: usize = 1;
/// Win10 2004+ / Win11 dark titlebar attribute (`DWMWA_USE_IMMUTABLE_DARK_MODE`).
const DWMWA_USE_IMMUTABLE_DARK_MODE: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(20);
/// Matches `BG_CHROME` (`#1E1F22`) in Win32 `0x00BBGGRR` COLORREF order.
const CAPTION_COLOR_DARK: COLORREF = COLORREF(0x0022_1F1E);

static REGISTER_CLASS: Once = Once::new();

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Running,
    Confirmed,
    Declined,
    TimedOut,
    Failed,
}

struct ScrollDrag {
    grab_offset_y: f32,
}

struct Modal<'a> {
    client: &'a str,
    sources: &'a [Source],
    deadline: Instant,
    state: RefCell<SetupUiState>,
    layout: RefCell<SetupLayout>,
    dpi: Cell<f32>,
    width_dip: Cell<f32>,
    height_dip: Cell<f32>,
    renderer: RefCell<Option<render::Renderer>>,
    preview: RefCell<Option<preview::PreviewPool>>,
    picker_excluded: Cell<bool>,
    tracking_mouse: Cell<bool>,
    scroll_drag: RefCell<Option<ScrollDrag>>,
    dirty: Cell<bool>,
    outcome: Cell<Outcome>,
    choice: Cell<Option<SetupAnswer>>,
}

impl<'a> Modal<'a> {
    fn recompute_layout(&self) {
        let mut state = self.state.borrow_mut();
        let w = self.width_dip.get();
        let h = self.height_dip.get();
        let layout = state.layout(self.sources, w, h);
        state.clamp_scroll(layout.max_scroll);
        let final_layout = state.layout(self.sources, w, h);
        *self.layout.borrow_mut() = final_layout;
    }

    fn sync_visible_previews(&self) {
        let visible = self.layout.borrow().visible_source_indices();
        if let Ok(mut preview) = self.preview.try_borrow_mut()
            && let Some(pool) = preview.as_mut()
        {
            pool.set_visible(self.sources, &visible, self.picker_excluded.get());
        }
    }

    fn mark_dirty(&self) {
        self.dirty.set(true);
    }

    fn paint_if_dirty(&self, hwnd: HWND) {
        if !self.dirty.replace(false) {
            return;
        }
        let state = self.state.borrow();
        let layout = self.layout.borrow();
        let preview_guard = self.preview.borrow();
        if let (Some(renderer), Some(pool)) = (self.renderer.borrow_mut().as_mut(), preview_guard.as_ref()) {
            if renderer.draw(self.client, self.sources, &state, &layout, pool).is_err() {
                let mut rc = RECT::default();
                if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok() {
                    let _ = renderer.recover(
                        (rc.right - rc.left).max(1) as u32,
                        (rc.bottom - rc.top).max(1) as u32,
                        self.dpi.get(),
                    );
                }
            }
        }
    }

    fn finish(&self, hwnd: HWND, outcome: Outcome) {
        if self.outcome.get() != Outcome::Running {
            return;
        }
        self.outcome.set(outcome);
        if let Ok(preview) = self.preview.try_borrow()
            && let Some(pool) = preview.as_ref()
        {
            pool.revoke();
        }
        // SAFETY: terminates this modal window cleanly.
        let _ = unsafe { DestroyWindow(hwnd) };
    }

    fn confirm(&self, hwnd: HWND) {
        if Instant::now() >= self.deadline {
            self.finish(hwnd, Outcome::TimedOut);
            return;
        }
        let answer = self.state.borrow().build_answer(self.sources);
        if let Some(answer) = answer {
            self.choice.set(Some(answer));
            self.finish(hwnd, Outcome::Confirmed);
        }
    }
}

pub(super) fn ask(
    owner: HWND,
    client: &str,
    sources: &[Source],
    initial: Option<usize>,
    checks: SetupChecks,
    deadline: Instant,
) -> Result<SetupAnswer, Decision> {
    if Instant::now() >= deadline {
        return Err(Decision::TimedOut);
    }
    register_class();

    let state = SetupUiState::new(sources, initial, checks);
    let initial_layout = state.layout(sources, DEFAULT_WIDTH, DEFAULT_HEIGHT);
    let modal = Modal {
        client,
        sources,
        deadline,
        state: RefCell::new(state),
        layout: RefCell::new(initial_layout),
        dpi: Cell::new(96.0),
        width_dip: Cell::new(DEFAULT_WIDTH),
        height_dip: Cell::new(DEFAULT_HEIGHT),
        renderer: RefCell::new(None),
        preview: RefCell::new(None),
        picker_excluded: Cell::new(false),
        tracking_mouse: Cell::new(false),
        scroll_drag: RefCell::new(None),
        dirty: Cell::new(true),
        outcome: Cell::new(Outcome::Running),
        choice: Cell::new(None),
    };

    // Temporarily disable owner for modal behavior and restore on drop.
    struct OwnerGuard(Option<HWND>);
    impl Drop for OwnerGuard {
        fn drop(&mut self) {
            if let Some(owner) = self.0 {
                // SAFETY: re-enables the owner window we disabled on entry.
                let _ = unsafe { EnableWindow(owner, true) };
            }
        }
    }
    let owner_guard = if !owner.is_invalid() && unsafe { IsWindowEnabled(owner) }.as_bool() {
        let _ = unsafe { EnableWindow(owner, false) };
        OwnerGuard(Some(owner))
    } else {
        OwnerGuard(None)
    };

    let (win_x, win_y, win_w, win_h) = compute_window_rect();
    let title = wide(&format!(
        "Video Prompting — Capture setup (requested by {})",
        shown(client, false)
    ));

    // SAFETY: `modal` lives on this stack frame for the entire lifetime of the
    // modal window and its message loop; `WM_NCCREATE` stores `&modal`.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_APPWINDOW,
            SETUP_CLASS,
            PCWSTR(title.as_ptr()),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
            win_x,
            win_y,
            win_w,
            win_h,
            (!owner.is_invalid()).then_some(owner),
            None,
            Some(instance()),
            Some((&modal as *const Modal<'_>).cast()),
        )
    };

    let Ok(hwnd) = hwnd else {
        drop(owner_guard);
        return Err(setup_failed());
    };

    // Apply dark DWM titlebar + rounded corners + WDA_EXCLUDEFROMCAPTURE before show.
    // SAFETY: valid owned top-level HWND.
    unsafe {
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMUTABLE_DARK_MODE, (&dark as *const i32).cast(), 4);
        let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            (&CAPTION_COLOR_DARK as *const COLORREF).cast(),
            size_of::<COLORREF>() as u32,
        );
        modal
            .picker_excluded
            .set(SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok());

        let dpi = GetDpiForWindow(hwnd).max(96) as f32;
        modal.dpi.set(dpi);
        // Re-adjust outer frame to exact DPI-scaled client size within work area.
        resize_for_dpi(hwnd, dpi);

        let mut client_rc = RECT::default();
        if GetClientRect(hwnd, &mut client_rc).is_err() {
            modal.finish(hwnd, Outcome::Failed);
        } else {
            let phys_w = (client_rc.right - client_rc.left).max(1) as u32;
            let phys_h = (client_rc.bottom - client_rc.top).max(1) as u32;
            modal.width_dip.set(phys_w as f32 * 96.0 / dpi);
            modal.height_dip.set(phys_h as f32 * 96.0 / dpi);
            modal.state.borrow_mut().ensure_selected_visible(
                modal.sources,
                modal.width_dip.get(),
                modal.height_dip.get(),
            );
            modal.recompute_layout();

            match render::Renderer::new(hwnd, phys_w, phys_h, dpi) {
                Ok(mut renderer) => {
                    renderer.ensure_icons(modal.sources);
                    modal.renderer.replace(Some(renderer));
                    modal.preview.replace(Some(preview::PreviewPool::new(modal.deadline)));
                    modal.sync_visible_previews();
                    if SetTimer(Some(hwnd), TIMER, preview::TICK_MS, None) == 0 {
                        modal.finish(hwnd, Outcome::Failed);
                    } else if Instant::now() >= modal.deadline {
                        modal.finish(hwnd, Outcome::TimedOut);
                    } else {
                        let _ = ShowWindow(hwnd, SW_SHOW);
                        let _ = SetForegroundWindow(hwnd);
                        modal.mark_dirty();
                        modal.paint_if_dirty(hwnd);
                    }
                }
                Err(_) => {
                    modal.finish(hwnd, Outcome::Failed);
                }
            }
        }
    }

    // Modal message loop until DestroyWindow transitions `outcome` out of Running.
    let mut msg = MSG::default();
    while modal.outcome.get() == Outcome::Running && unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if got.0 <= 0 {
            if got.0 == 0 {
                // Re-post WM_QUIT so the parent shell receives it after modal exit.
                unsafe { PostQuitMessage(msg.wParam.0 as i32) };
            }
            modal.finish(hwnd, Outcome::Declined);
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if modal.outcome.get() == Outcome::Running {
            modal.paint_if_dirty(hwnd);
        }
    }

    // Backstop revocation before leaving the stack frame.
    if let Some(pool) = modal.preview.take() {
        pool.revoke();
    }
    modal.renderer.take();
    drop(owner_guard);

    match modal.outcome.get() {
        Outcome::Confirmed => modal.choice.take().ok_or_else(setup_failed),
        Outcome::TimedOut => Err(Decision::TimedOut),
        Outcome::Declined => Err(Decision::Declined),
        Outcome::Failed | Outcome::Running => Err(setup_failed()),
    }
}

fn setup_failed() -> Decision {
    Decision::Failed("cannot open capture setup".into())
}

fn register_class() {
    REGISTER_CLASS.call_once(|| {
        // SAFETY: registers our process-local window class once.
        unsafe {
            let class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
                lpfnWndProc: Some(wnd_proc),
                hInstance: instance().into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: SETUP_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassExW(&class);
        }
    });
}

fn compute_window_rect() -> (i32, i32, i32, i32) {
    // SAFETY: queries cursor monitor work area for centering.
    unsafe {
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let work = if GetMonitorInfoW(monitor, &mut info).as_bool() {
            info.rcWork
        } else {
            RECT { left: 0, top: 0, right: 1280, bottom: 800 }
        };
        let max_w = ((work.right - work.left) as f32 * 0.92) as i32;
        let max_h = ((work.bottom - work.top) as f32 * 0.92) as i32;
        let w = (DEFAULT_WIDTH as i32).min(max_w).max(680);
        let h = (DEFAULT_HEIGHT as i32).min(max_h).max(520);
        let x = work.left + (work.right - work.left - w) / 2;
        let y = work.top + (work.bottom - work.top - h) / 2;
        (x, y, w, h)
    }
}

unsafe fn resize_for_dpi(hwnd: HWND, dpi: f32) {
    unsafe {
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let work = if GetMonitorInfoW(monitor, &mut info).as_bool() {
            info.rcWork
        } else {
            RECT { left: 0, top: 0, right: 1920, bottom: 1080 }
        };
        let scale = dpi / 96.0;
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: (DEFAULT_WIDTH * scale).round() as i32,
            bottom: (DEFAULT_HEIGHT * scale).round() as i32,
        };
        let _ = AdjustWindowRectEx(
            &mut rc,
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN,
            false,
            WS_EX_TOPMOST | WS_EX_APPWINDOW,
        );
        let max_w = ((work.right - work.left) as f32 * 0.92) as i32;
        let max_h = ((work.bottom - work.top) as f32 * 0.92) as i32;
        let w = (rc.right - rc.left).min(max_w).max(680);
        let h = (rc.bottom - rc.top).min(max_h).max(520);
        let x = work.left + (work.right - work.left - w) / 2;
        let y = work.top + (work.bottom - work.top - h) / 2;
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

fn lparam_dip(lparam: LPARAM, dpi: f32) -> (f32, f32) {
    let px_x = (lparam.0 & 0xFFFF) as i16 as f32;
    let px_y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    let scale = 96.0 / dpi.max(96.0);
    (px_x * scale, px_y * scale)
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = lparam.0 as *const CREATESTRUCTW;
            if let Some(cs) = cs.as_ref() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Modal<'_>;
        let Some(modal) = ptr.as_ref() else {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        };

        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
                let _ = windows::Win32::Graphics::Gdi::BeginPaint(hwnd, &mut ps);
                let _ = windows::Win32::Graphics::Gdi::EndPaint(hwnd, &ps);
                modal.mark_dirty();
                modal.paint_if_dirty(hwnd);
                LRESULT(0)
            }
            WM_SIZE => {
                let phys_w = (lparam.0 & 0xFFFF) as u32;
                let phys_h = ((lparam.0 >> 16) & 0xFFFF) as u32;
                if phys_w > 0 && phys_h > 0 {
                    let dpi = modal.dpi.get();
                    modal.width_dip.set(phys_w as f32 * 96.0 / dpi);
                    modal.height_dip.set(phys_h as f32 * 96.0 / dpi);
                    modal.recompute_layout();
                    modal.sync_visible_previews();
                    if let Some(renderer) = modal.renderer.borrow_mut().as_mut() {
                        let _ = renderer.resize(phys_w, phys_h, dpi);
                    }
                    modal.mark_dirty();
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let new_dpi = (wparam.0 & 0xFFFF).max(96) as f32;
                modal.dpi.set(new_dpi);
                if let Some(suggested) = (lparam.0 as *const RECT).as_ref() {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TIMER => {
                if Instant::now() >= modal.deadline {
                    modal.finish(hwnd, Outcome::TimedOut);
                } else if let Some(pool) = modal.preview.borrow_mut().as_mut()
                    && pool.poll_updates()
                {
                    modal.mark_dirty();
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                if !modal.tracking_mouse.replace(true) {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                }
                let (x, y) = lparam_dip(lparam, modal.dpi.get());
                if let Some(drag) = modal.scroll_drag.borrow().as_ref() {
                    let (track_opt, thumb_opt, max_scroll) = {
                        let l = modal.layout.borrow();
                        (l.scrollbar_track, l.scrollbar_thumb, l.max_scroll)
                    };
                    if let (Some(track), Some(thumb)) = (track_opt, thumb_opt) {
                        let travel = (track.height() - thumb.height()).max(1.0);
                        let ratio = ((y - drag.grab_offset_y - track.top) / travel).clamp(0.0, 1.0);
                        modal.state.borrow_mut().scroll_y = ratio * max_scroll;
                        modal.recompute_layout();
                        modal.sync_visible_previews();
                        modal.mark_dirty();
                    }
                    return LRESULT(0);
                }
                let hit = modal.layout.borrow().hit_test(x, y);
                let mut state = modal.state.borrow_mut();
                if state.hover != hit {
                    state.hover = hit;
                    modal.mark_dirty();
                }
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                modal.tracking_mouse.set(false);
                let mut state = modal.state.borrow_mut();
                if state.hover.is_some() {
                    state.hover = None;
                    modal.mark_dirty();
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) as i16) as f32;
                let max_scroll = modal.layout.borrow().max_scroll;
                if max_scroll > 0.0 {
                    let step = -(delta / 120.0) * 64.0;
                    modal.state.borrow_mut().scroll_by(step, max_scroll);
                    modal.recompute_layout();
                    modal.sync_visible_previews();
                    modal.mark_dirty();
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = lparam_dip(lparam, modal.dpi.get());
                let hit = modal.layout.borrow().hit_test(x, y);
                match hit {
                    Some(HitTarget::ScrollbarThumb) => {
                        let thumb = modal.layout.borrow().scrollbar_thumb;
                        if let Some(thumb) = thumb {
                            *modal.scroll_drag.borrow_mut() = Some(ScrollDrag { grab_offset_y: y - thumb.top });
                            modal.state.borrow_mut().pressed = Some(HitTarget::ScrollbarThumb);
                            SetCapture(hwnd);
                            modal.mark_dirty();
                        }
                    }
                    Some(HitTarget::ScrollbarTrack) => {
                        let (track_opt, thumb_opt, max_scroll) = {
                            let l = modal.layout.borrow();
                            (l.scrollbar_track, l.scrollbar_thumb, l.max_scroll)
                        };
                        if let (Some(track), Some(thumb)) = (track_opt, thumb_opt) {
                            let travel = (track.height() - thumb.height()).max(1.0);
                            let ratio = ((y - thumb.height() * 0.5 - track.top) / travel).clamp(0.0, 1.0);
                            modal.state.borrow_mut().scroll_y = ratio * max_scroll;
                            modal.recompute_layout();
                            modal.sync_visible_previews();
                            modal.mark_dirty();
                        }
                    }
                    other => {
                        modal.state.borrow_mut().pressed = other;
                        if other.is_some() {
                            SetCapture(hwnd);
                        }
                        modal.mark_dirty();
                    }
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let _ = ReleaseCapture();
                *modal.scroll_drag.borrow_mut() = None;
                let (x, y) = lparam_dip(lparam, modal.dpi.get());
                let released_on = modal.layout.borrow().hit_test(x, y);
                let pressed = modal.state.borrow_mut().pressed.take();
                modal.mark_dirty();

                if pressed.is_some() && pressed == released_on {
                    match released_on {
                        Some(HitTarget::Tab(tab)) => {
                            {
                                let mut state = modal.state.borrow_mut();
                                state.set_tab(tab, modal.sources);
                                state.focus = FocusTarget::Tab(tab);
                            }
                            modal.recompute_layout();
                            modal.sync_visible_previews();
                        }
                        Some(HitTarget::Card(idx)) => {
                            let mut state = modal.state.borrow_mut();
                            state.select_card(idx, modal.sources);
                            state.focus = FocusTarget::Grid;
                        }
                        Some(HitTarget::Quality(q)) => {
                            let mut state = modal.state.borrow_mut();
                            state.set_quality(q);
                            state.focus = FocusTarget::Quality(q);
                        }
                        Some(HitTarget::Option(ctrl)) => {
                            {
                                let mut state = modal.state.borrow_mut();
                                state.toggle_option(ctrl);
                                state.focus = FocusTarget::Option(ctrl);
                            }
                            modal.recompute_layout();
                        }
                        Some(HitTarget::Start) => modal.confirm(hwnd),
                        Some(HitTarget::Cancel) => modal.finish(hwnd, Outcome::Declined),
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_LBUTTONDBLCLK => {
                let (x, y) = lparam_dip(lparam, modal.dpi.get());
                let hit = modal.layout.borrow().hit_test(x, y);
                if let Some(HitTarget::Card(idx)) = hit {
                    modal.state.borrow_mut().select_card(idx, modal.sources);
                    modal.confirm(hwnd);
                }
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                *modal.scroll_drag.borrow_mut() = None;
                let mut state = modal.state.borrow_mut();
                if state.pressed.take().is_some() {
                    modal.mark_dirty();
                }
                LRESULT(0)
            }
            WM_SETCURSOR => {
                if (lparam.0 & 0xFFFF) as u32 == HTCLIENT {
                    let interactive = {
                        let state = modal.state.borrow();
                        match state.hover {
                            None => false,
                            Some(HitTarget::Start) => state.selected_source(modal.sources).is_some(),
                            Some(_) => true,
                        }
                    };
                    let cursor_id = if interactive { IDC_HAND } else { IDC_ARROW };
                    if let Ok(cursor) = LoadCursorW(None, cursor_id) {
                        SetCursor(Some(cursor));
                    }
                    return LRESULT(1);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                if vk == VK_ESCAPE.0 {
                    modal.finish(hwnd, Outcome::Declined);
                    return LRESULT(0);
                }
                if vk == VK_TAB.0 {
                    let reverse = (GetKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0;
                    modal.state.borrow_mut().cycle_focus(reverse, modal.sources);
                    modal.mark_dirty();
                    return LRESULT(0);
                }
                if vk == b'1' as u16 || vk == b'2' as u16 || vk == b'3' as u16 {
                    let tab = match vk as u8 {
                        b'1' => SetupTab::Screens,
                        b'2' => SetupTab::Applications,
                        _ => SetupTab::Audio,
                    };
                    modal.state.borrow_mut().set_tab(tab, modal.sources);
                    modal.recompute_layout();
                    modal.sync_visible_previews();
                    modal.mark_dirty();
                    return LRESULT(0);
                }
                if vk == VK_LEFT.0 || vk == VK_RIGHT.0 || vk == VK_UP.0 || vk == VK_DOWN.0 {
                    let (dx, dy) = match vk {
                        v if v == VK_LEFT.0 => (-1, 0),
                        v if v == VK_RIGHT.0 => (1, 0),
                        v if v == VK_UP.0 => (0, -1),
                        _ => (0, 1),
                    };
                    {
                        let mut state = modal.state.borrow_mut();
                        state.move_grid_selection(dx, dy, modal.sources, modal.width_dip.get(), modal.height_dip.get());
                        state.focus = FocusTarget::Grid;
                    }
                    modal.recompute_layout();
                    modal.sync_visible_previews();
                    modal.mark_dirty();
                    return LRESULT(0);
                }
                if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
                    let focus = modal.state.borrow().focus;
                    match focus {
                        FocusTarget::Tab(tab) => {
                            modal.state.borrow_mut().set_tab(tab, modal.sources);
                            modal.recompute_layout();
                            modal.sync_visible_previews();
                            modal.mark_dirty();
                        }
                        FocusTarget::Quality(q) => {
                            modal.state.borrow_mut().set_quality(q);
                            modal.mark_dirty();
                        }
                        FocusTarget::Option(ctrl) => {
                            modal.state.borrow_mut().toggle_option(ctrl);
                            modal.recompute_layout();
                            modal.mark_dirty();
                        }
                        FocusTarget::Start => modal.confirm(hwnd),
                        FocusTarget::Cancel => modal.finish(hwnd, Outcome::Declined),
                        FocusTarget::Grid if vk == VK_RETURN.0 => modal.confirm(hwnd),
                        FocusTarget::Grid => {}
                    }
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_CLOSE => {
                modal.finish(hwnd, Outcome::Declined);
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), TIMER);
                if modal.outcome.get() == Outcome::Running {
                    modal.outcome.set(Outcome::Declined);
                }
                if let Ok(mut preview) = modal.preview.try_borrow_mut() {
                    if let Some(pool) = preview.take() {
                        pool.revoke();
                    }
                }
                LRESULT(0)
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::remote_setup::VideoQuality;
    use crate::sources::{AudioOnlyMode, AudioSettings, ScreenRect, SourceKind};

    use super::*;

    #[test]
    #[ignore = "opens the native Discord-style picker with synthetic targets without starting capture"]
    fn native_setup_preview_is_checked_for_video_and_each_audio_only_choice() {
        use windows::Win32::System::Threading::GetCurrentThreadId;

        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }
        let minimized = TestWindow(unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("Synthetic minimized window"),
                WS_POPUP | WS_MINIMIZE,
                0,
                0,
                100,
                100,
                None,
                None,
                Some(instance()),
                None,
            )
            .unwrap()
        });
        assert!(unsafe { IsIconic(minimized.0) }.as_bool());

        let sources: Vec<Source> = [
            Source {
                handle: 0,
                name: "Synthetic display".into(),
                kind: SourceKind::Monitor { primary: true },
                bounds: ScreenRect { x: 0, y: 0, width: 1920, height: 1080 },
            },
            Source {
                handle: minimized.0.0 as isize,
                name: "Synthetic minimized window".into(),
                kind: SourceKind::Window { process_id: std::process::id(), process_name: Some("test.exe".into()) },
                bounds: ScreenRect { x: 0, y: 0, width: 800, height: 600 },
            },
        ]
        .into_iter()
        .chain(AudioOnlyMode::ALL.map(Source::audio_only))
        .collect();

        unsafe extern "system" fn click_start_cb(hwnd: HWND, _lparam: LPARAM) -> windows::core::BOOL {
            unsafe {
                let mut cls = [0u16; 64];
                let len = GetClassNameW(hwnd, &mut cls) as usize;
                if String::from_utf16_lossy(&cls[..len]) != "VideoPromptingCaptureSetup" {
                    return true.into();
                }
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Modal<'_>;
                if let Some(modal) = ptr.as_ref() {
                    modal.confirm(hwnd);
                }
                false.into()
            }
        }

        unsafe extern "system" fn drive(_hwnd: HWND, _msg: u32, timer: usize, _time: u32) {
            unsafe {
                let _ = EnumThreadWindows(GetCurrentThreadId(), Some(click_start_cb), LPARAM(0));
                let _ = KillTimer(None, timer);
            }
        }

        for index in 0..sources.len() {
            let timer = unsafe { SetTimer(None, 0, 120, Some(drive)) };
            assert_ne!(timer, 0);
            let result = ask(
                HWND::default(),
                "test",
                &sources,
                Some(index),
                SetupChecks::default(),
                Instant::now() + Duration::from_secs(3),
            );
            let _ = unsafe { KillTimer(None, timer) };
            let selected = result.expect("native Discord picker must confirm");
            assert_eq!(selected.index, index);
            assert!(selected.live_transcription);
            assert!(selected.save_transcript);
            assert_eq!(
                selected.video.map(|v| (v.audio, v.camera, v.quality)),
                match index {
                    0 => Some((
                        AudioSettings { microphone: true, application: false, system: true },
                        false,
                        VideoQuality::Original,
                    )),
                    1 => Some((
                        AudioSettings { microphone: true, application: true, system: false },
                        false,
                        VideoQuality::Original,
                    )),
                    _ => None,
                }
            );
        }
    }

    #[test]
    #[ignore = "shows the real Win32 capture setup dialog for about two seconds"]
    fn capture_setup_dialog_times_out_without_capture() {
        let source = Source::audio_only(AudioOnlyMode::MicrophoneAndSystem);
        let timeout = Duration::from_secs(1);
        let started = Instant::now();
        let result = ask(HWND::default(), "test", &[source], Some(0), SetupChecks::default(), started + timeout);
        assert_eq!(result.err(), Some(Decision::TimedOut));
        let elapsed = started.elapsed();
        assert!(elapsed >= timeout && elapsed < Duration::from_secs(10), "{elapsed:?}");
    }
}
