//! Hardware-accelerated native capture source picker for the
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
    Gdi::{ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetActiveWindow, GetCapture, GetKeyState, IsWindowEnabled, ReleaseCapture, SetCapture, TME_LEAVE,
    TRACKMOUSEEVENT, TrackMouseEvent, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT,
    VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::control::Decision;
use crate::remote_setup::{SetupAnswer, SetupChecks};
use crate::setup_ui::{
    DEFAULT_HEIGHT, DEFAULT_WIDTH, SetupEffects, SetupEvent, SetupKey, SetupOutcome, SetupSession,
    camera_preview_shown,
};
use crate::sources::{ScreenRect, Source};
use crate::theme;
use crate::whisper_install::{self, InstallUpdate, WhisperInstaller};
use recorder_interaction::Size;

use super::{camera::CameraCapture, desktop, instance, tooltip::Tooltip};

const SETUP_CLASS: PCWSTR = w!("ContextClipCaptureSetup");
const TIMER: usize = 1;
/// Win10 2004+ / Win11 dark titlebar attribute (`DWMWA_USE_IMMUTABLE_DARK_MODE`).
const DWMWA_USE_IMMUTABLE_DARK_MODE: DWMWINDOWATTRIBUTE = DWMWINDOWATTRIBUTE(20);
const CAPTION_COLOR_DARK: COLORREF = theme::colorref(theme::SHELL);

static REGISTER_CLASS: Once = Once::new();

pub(super) struct PreviewCamera<'a> {
    pub device: Option<&'a str>,
    pub placement: &'a dyn Fn(ScreenRect) -> ScreenRect,
}

struct Modal<'a> {
    sources: &'a [Source],
    session: RefCell<SetupSession<'a>>,
    dpi: Cell<f32>,
    renderer: RefCell<Option<render::Renderer>>,
    tooltip: RefCell<Tooltip>,
    camera: PreviewCamera<'a>,
    camera_capture: RefCell<Option<Result<CameraCapture, String>>>,
    camera_sequence: Cell<u64>,
    preview: RefCell<Option<preview::PreviewPool>>,
    whisper_installer: RefCell<Option<WhisperInstaller>>,
    picker_excluded: Cell<bool>,
    tracking_mouse: Cell<bool>,
    dirty: Cell<bool>,
    outcome: RefCell<Option<SetupOutcome>>,
    failed: Cell<bool>,
}

impl<'a> Modal<'a> {
    fn is_running(&self) -> bool {
        !self.failed.get() && self.outcome.borrow().is_none()
    }

    fn sync_visible_previews(&self) {
        let visible = self.session.borrow().visible_sources().to_vec();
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
        let session = self.session.borrow();
        let preview_guard = self.preview.borrow();
        let mut renderer_guard = self.renderer.borrow_mut();
        let (Some(renderer), Some(pool)) = (renderer_guard.as_mut(), preview_guard.as_ref()) else {
            return;
        };
        let camera = self.camera_pip(Some(pool)).map(|(bounds, rect)| {
            let frame = self.camera_capture.borrow().as_ref()
                .and_then(|capture| capture.as_ref().ok())
                .and_then(|capture| capture.latest_frame().1);
            render::CameraPip { bounds, rect, frame }
        });
        if renderer
            .draw(self.sources, session.state(), session.layout(), pool, camera)
            .is_ok()
        {
            return;
        }
        let mut rc = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok() {
            let _ = renderer.recover(
                (rc.right - rc.left).max(1) as u32,
                (rc.bottom - rc.top).max(1) as u32,
                self.dpi.get(),
            );
        }
    }

    /// Source bounds and PiP rectangle when the selected preview draws the camera.
    fn camera_pip(&self, pool: Option<&preview::PreviewPool>) -> Option<(ScreenRect, ScreenRect)> {
        let session = self.session.borrow();
        let (index, source) = session.camera_preview_source()?;
        let frame_size = match pool.and_then(|pool| pool.card(index)) {
            Some(preview::CardPreview::Image { frame, .. }) =>
                Size::new(frame.source_size.Width as u32, frame.source_size.Height as u32),
            _ => None,
        };
        let bounds = desktop::current_bounds(source, frame_size);
        let rect = (self.camera.placement)(bounds);
        camera_preview_shown(bounds, rect).then_some((bounds, rect))
    }

    /// Owns the webcam only while the PiP is drawn on the selected source.
    fn sync_camera(&self, hwnd: HWND) {
        // SAFETY: this is the current modal on its UI thread.
        let wanted = unsafe { IsWindowVisible(hwnd).as_bool() } && {
            let preview = self.preview.try_borrow().ok();
            self.camera_pip(preview.as_ref().and_then(|preview| preview.as_ref())).is_some()
        };
        let mut capture = self.camera_capture.borrow_mut();
        if wanted {
            if capture.is_none() {
                *capture = Some(CameraCapture::start_preview(self.camera.device.map(str::to_owned)));
            }
        } else {
            capture.take();
            self.camera_sequence.set(0);
        }
    }

    fn poll_camera(&self) {
        let mut slot = self.camera_capture.borrow_mut();
        if let Some(Ok(capture)) = slot.as_ref() {
            if let Some(error) = capture.take_error() {
                *slot = Some(Err(error));
                self.mark_dirty();
            } else {
                let (sequence, _) = capture.latest_frame();
                if self.camera_sequence.replace(sequence) != sequence {
                    self.mark_dirty();
                }
            }
        }
    }

    fn dispatch(&self, hwnd: HWND, event: SetupEvent) {
        let effects = self.session.borrow_mut().handle(event, Instant::now());
        self.apply_effects(hwnd, effects);
    }

    fn sync_tooltip(&self, hwnd: HWND) {
        let target = self.session.borrow().option_tooltip();
        let mut tooltip = self.tooltip.borrow_mut();
        // SAFETY: all window and coordinate operations are on the owner UI thread.
        unsafe {
            if let Some((rect, text)) = target
                && IsWindowVisible(hwnd).as_bool()
                && GetActiveWindow() == hwnd
            {
                let mut origin = POINT::default();
                if ClientToScreen(hwnd, &mut origin).as_bool() {
                    let px = |dip: f32| (dip * self.dpi.get() / 96.0).round() as i32;
                    let anchor = ScreenRect {
                        x: origin.x + px(rect.left),
                        y: origin.y + px(rect.top),
                        width: (px(rect.right) - px(rect.left)) as u32,
                        height: (px(rect.bottom) - px(rect.top)) as u32,
                    };
                    let _ = tooltip.show(hwnd, anchor, &text);
                    return;
                }
            }
        }
        tooltip.hide();
    }

    fn apply_effects(&self, hwnd: HWND, effects: SetupEffects) {
        if let Some(capture) = effects.capture_mouse {
            // SAFETY: `hwnd` is our modal window on its creating UI thread.
            unsafe {
                if capture {
                    if GetCapture() != hwnd {
                        let _ = SetCapture(hwnd);
                    }
                } else if GetCapture() == hwnd {
                    let _ = ReleaseCapture();
                }
            }
        }
        if effects.cancel_whisper_install
            && let Some(installer) = self.whisper_installer.borrow_mut().take()
        {
            installer.cancel();
        }
        if let Some(model) = effects.start_whisper_install {
            if let Some(prev) = self.whisper_installer.borrow_mut().take() {
                prev.cancel();
            }
            *self.whisper_installer.borrow_mut() = Some(WhisperInstaller::start(model));
        }
        if effects.visible_sources_changed {
            self.sync_visible_previews();
        }
        if effects.redraw {
            self.mark_dirty();
        }
        if let Some(outcome) = effects.outcome {
            self.finish(hwnd, outcome);
        } else if effects.redraw {
            self.sync_camera(hwnd);
            self.sync_tooltip(hwnd);
        }
    }

    fn poll_whisper_install(&self, hwnd: HWND) {
        let updates = {
            let mut slot = self.whisper_installer.borrow_mut();
            let Some(installer) = slot.as_ref() else {
                return;
            };
            let updates = installer.poll();
            if updates.iter().any(|u| matches!(u, InstallUpdate::Finished(_))) {
                slot.take();
            }
            updates
        };
        for update in updates {
            let effects = match update {
                InstallUpdate::Status(status) => self.session.borrow_mut().set_whisper_install_status(status),
                InstallUpdate::Finished(result) => self.session.borrow_mut().finish_whisper_install(result),
            };
            self.apply_effects(hwnd, effects);
        }
    }

    fn close(&self, hwnd: HWND) {
        self.tooltip.borrow_mut().hide();
        // Stop the preview camera without waiting; the recording camera waits
        // (off the UI thread) until this worker has released the same device.
        self.camera_capture.borrow_mut().take();
        if let Ok(preview) = self.preview.try_borrow()
            && let Some(pool) = preview.as_ref()
        {
            pool.revoke();
        }
        // SAFETY: terminates this modal window cleanly.
        let _ = unsafe { DestroyWindow(hwnd) };
    }

    fn finish(&self, hwnd: HWND, outcome: SetupOutcome) {
        if !self.is_running() {
            return;
        }
        if let Some(installer) = self.whisper_installer.borrow_mut().take() {
            installer.cancel();
        }
        *self.outcome.borrow_mut() = Some(outcome);
        self.close(hwnd);
    }

    fn fail(&self, hwnd: HWND) {
        if let Some(installer) = self.whisper_installer.borrow_mut().take() {
            installer.cancel();
        }
        self.failed.set(true);
        self.close(hwnd);
    }

    #[cfg(test)]
    fn confirm(&self, hwnd: HWND) {
        let effects = self.session.borrow_mut().confirm_now(Instant::now());
        self.apply_effects(hwnd, effects);
    }
}

pub(super) fn ask(
    owner: HWND,
    sources: &[Source],
    initial: Option<usize>,
    checks: SetupChecks,
    deadline: Instant,
    camera: PreviewCamera<'_>,
) -> Result<SetupAnswer, Decision> {
    ask_with_whisper(owner, sources, initial, checks, whisper_install::is_whisper_installed(), deadline, camera)
}

fn ask_with_whisper(
    owner: HWND,
    sources: &[Source],
    initial: Option<usize>,
    checks: SetupChecks,
    whisper_installed: bool,
    deadline: Instant,
    camera: PreviewCamera<'_>,
) -> Result<SetupAnswer, Decision> {
    if Instant::now() >= deadline {
        return Err(Decision::TimedOut);
    }
    register_class();

    let session = SetupSession::with_whisper(
        sources,
        initial,
        checks,
        whisper_installed,
        deadline,
        DEFAULT_WIDTH,
        DEFAULT_HEIGHT,
    );
    let modal = Modal {
        sources,
        session: RefCell::new(session),
        dpi: Cell::new(96.0),
        renderer: RefCell::new(None),
        tooltip: RefCell::default(),
        camera,
        camera_capture: RefCell::default(),
        camera_sequence: Cell::new(0),
        preview: RefCell::new(None),
        whisper_installer: RefCell::new(None),
        picker_excluded: Cell::new(false),
        tracking_mouse: Cell::new(false),
        dirty: Cell::new(true),
        outcome: RefCell::new(None),
        failed: Cell::new(false),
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
    // SAFETY: `modal` lives on this stack frame for the entire lifetime of the
    // modal window and its message loop; `WM_NCCREATE` stores `&modal`.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_APPWINDOW,
            SETUP_CLASS,
            w!("ContextClip — Capture setup"),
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

        if let Err(outcome) = initialize_window(&modal, hwnd) {
            match outcome {
                Some(outcome) => modal.finish(hwnd, outcome),
                None => modal.fail(hwnd),
            }
        }
    }

    let mut msg = MSG::default();
    while modal.is_running() && unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if got.0 <= 0 {
            if got.0 == 0 {
                // Re-post WM_QUIT so the parent shell receives it after modal exit.
                unsafe { PostQuitMessage(msg.wParam.0 as i32) };
            }
            modal.finish(hwnd, SetupOutcome::Cancelled);
            break;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if modal.is_running() {
            modal.paint_if_dirty(hwnd);
        }
    }

    if let Some(pool) = modal.preview.take() {
        pool.revoke();
    }
    modal.renderer.take();
    drop(owner_guard);

    if modal.failed.get() {
        return Err(setup_failed());
    }
    match modal.outcome.borrow_mut().take() {
        Some(SetupOutcome::Confirmed(answer)) => Ok(answer),
        Some(SetupOutcome::TimedOut) => Err(Decision::TimedOut),
        Some(SetupOutcome::Cancelled) => Err(Decision::Declined),
        None => Err(setup_failed()),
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

unsafe fn initialize_window(modal: &Modal<'_>, hwnd: HWND) -> Result<(), Option<SetupOutcome>> {
    unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96) as f32;
        modal.dpi.set(dpi);
        resize_for_dpi(hwnd, dpi);

        let mut client_rc = RECT::default();
        GetClientRect(hwnd, &mut client_rc).map_err(|_| None)?;
        let phys_w = (client_rc.right - client_rc.left).max(1) as u32;
        let phys_h = (client_rc.bottom - client_rc.top).max(1) as u32;
        let width_dip = phys_w as f32 * 96.0 / dpi;
        let height_dip = phys_h as f32 * 96.0 / dpi;
        let deadline = modal.session.borrow().deadline();

        let mut renderer = render::Renderer::new(hwnd, phys_w, phys_h, dpi).map_err(|_| None)?;
        renderer.ensure_icons(modal.sources);
        modal.renderer.replace(Some(renderer));
        modal.preview.replace(Some(preview::PreviewPool::new(deadline)));
        modal.dispatch(hwnd, SetupEvent::Resize { width: width_dip, height: height_dip });
        modal.sync_visible_previews();
        if SetTimer(Some(hwnd), TIMER, preview::TICK_MS, None) == 0 {
            return Err(None);
        }
        if Instant::now() >= deadline {
            return Err(Some(SetupOutcome::TimedOut));
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        modal.sync_camera(hwnd);
        modal.paint_if_dirty(hwnd);
        Ok(())
    }
}

fn cursor_work_area() -> RECT {
    // SAFETY: read-only monitor geometry query for the cursor's display.
    unsafe {
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            info.rcWork
        } else {
            RECT { left: 0, top: 0, right: 1280, bottom: 800 }
        }
    }
}

fn centered_bounds(work: RECT, desired_w: i32, desired_h: i32) -> (i32, i32, i32, i32) {
    let max_w = ((work.right - work.left) as f32 * 0.92) as i32;
    let max_h = ((work.bottom - work.top) as f32 * 0.92) as i32;
    let w = desired_w.min(max_w).max(680);
    let h = desired_h.min(max_h).max(520);
    let x = work.left + (work.right - work.left - w) / 2;
    let y = work.top + (work.bottom - work.top - h) / 2;
    (x, y, w, h)
}

fn compute_window_rect() -> (i32, i32, i32, i32) {
    centered_bounds(cursor_work_area(), DEFAULT_WIDTH as i32, DEFAULT_HEIGHT as i32)
}

unsafe fn resize_for_dpi(hwnd: HWND, dpi: f32) {
    unsafe {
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
        let (x, y, w, h) = centered_bounds(cursor_work_area(), rc.right - rc.left, rc.bottom - rc.top);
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
            WM_MOVE | WM_ACTIVATE => {
                modal.sync_tooltip(hwnd);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_SIZE => {
                let phys_w = (lparam.0 & 0xFFFF) as u32;
                let phys_h = ((lparam.0 >> 16) & 0xFFFF) as u32;
                if phys_w > 0 && phys_h > 0 {
                    let dpi = modal.dpi.get();
                    if let Some(renderer) = modal.renderer.borrow_mut().as_mut() {
                        let _ = renderer.resize(phys_w, phys_h, dpi);
                    }
                    modal.dispatch(
                        hwnd,
                        SetupEvent::Resize { width: phys_w as f32 * 96.0 / dpi, height: phys_h as f32 * 96.0 / dpi },
                    );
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
                modal.dispatch(hwnd, SetupEvent::TimerTick);
                if modal.is_running() {
                    modal.poll_whisper_install(hwnd);
                }
                if modal.is_running() {
                    // A moved source window can bring the PiP onto or off it.
                    modal.sync_camera(hwnd);
                }
                modal.poll_camera();
                if modal.is_running()
                    && let Some(pool) = modal.preview.borrow_mut().as_mut()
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
                modal.dispatch(hwnd, SetupEvent::MouseMove { x, y });
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                modal.tracking_mouse.set(false);
                modal.dispatch(hwnd, SetupEvent::MouseLeave);
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) as i16) as f32;
                let delta_y = -(delta / 120.0) * 64.0;
                modal.dispatch(hwnd, SetupEvent::MouseWheel { delta_y });
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = lparam_dip(lparam, modal.dpi.get());
                modal.dispatch(hwnd, SetupEvent::MouseDown { x, y });
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (x, y) = lparam_dip(lparam, modal.dpi.get());
                modal.dispatch(hwnd, SetupEvent::MouseUp { x, y });
                LRESULT(0)
            }
            WM_LBUTTONDBLCLK => {
                let (x, y) = lparam_dip(lparam, modal.dpi.get());
                modal.dispatch(hwnd, SetupEvent::DoubleClick { x, y });
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                if HWND(lparam.0 as *mut _) != hwnd {
                    modal.dispatch(hwnd, SetupEvent::CaptureLost);
                }
                LRESULT(0)
            }
            WM_SETCURSOR => {
                if (lparam.0 & 0xFFFF) as u32 == HTCLIENT {
                    let interactive = modal.session.borrow().is_hover_interactive();
                    let cursor_id = if interactive { IDC_HAND } else { IDC_ARROW };
                    if let Ok(cursor) = LoadCursorW(None, cursor_id) {
                        SetCursor(Some(cursor));
                    }
                    return LRESULT(1);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_KEYDOWN => {
                let key = match wparam.0 as u16 {
                    v if v == VK_ESCAPE.0 => Some(SetupKey::Escape),
                    v if v == VK_TAB.0 => {
                        let reverse = (GetKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0;
                        Some(SetupKey::Tab { reverse })
                    }
                    v if v == b'1' as u16 => Some(SetupKey::Digit1),
                    v if v == b'2' as u16 => Some(SetupKey::Digit2),
                    v if v == b'3' as u16 => Some(SetupKey::Digit3),
                    v if v == VK_LEFT.0 => Some(SetupKey::Left),
                    v if v == VK_RIGHT.0 => Some(SetupKey::Right),
                    v if v == VK_UP.0 => Some(SetupKey::Up),
                    v if v == VK_DOWN.0 => Some(SetupKey::Down),
                    v if v == VK_RETURN.0 => Some(SetupKey::Enter),
                    v if v == VK_SPACE.0 => Some(SetupKey::Space),
                    _ => None,
                };
                if let Some(key) = key {
                    // Bit 30 indicates key repeat. Holding Install must not activate Cancel.
                    if lparam.0 & (1 << 30) != 0
                        && matches!(key, SetupKey::Enter | SetupKey::Space)
                        && modal.session.borrow().is_whisper_installing()
                    {
                        return LRESULT(0);
                    }
                    modal.dispatch(hwnd, SetupEvent::KeyDown(key));
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_CLOSE => {
                modal.dispatch(hwnd, SetupEvent::CloseRequested);
                LRESULT(0)
            }
            WM_DESTROY => {
                modal.tooltip.borrow_mut().hide();
                modal.camera_capture.borrow_mut().take();
                let _ = KillTimer(Some(hwnd), TIMER);
                if let Some(installer) = modal.whisper_installer.borrow_mut().take() {
                    installer.cancel();
                }
                if modal.is_running() {
                    *modal.outcome.borrow_mut() = Some(SetupOutcome::Cancelled);
                }
                if let Ok(mut preview) = modal.preview.try_borrow_mut()
                    && let Some(pool) = preview.take()
                {
                    pool.revoke();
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

    use crate::sources::{AudioOnlyMode, AudioSettings, ScreenRect, SourceKind};

    use super::*;

    #[test]
    fn native_wnd_proc_clicks_survive_release_capture_reentrancy() {
        use crate::setup_ui::{OptionControl, RectF, SetupTab};

        struct HiddenWindow(HWND);
        impl Drop for HiddenWindow {
            fn drop(&mut self) {
                unsafe {
                    if IsWindow(Some(self.0)).as_bool() {
                        let _ = DestroyWindow(self.0);
                    }
                }
            }
        }

        fn center_lparam(rect: RectF) -> LPARAM {
            let x = ((rect.left + rect.right) * 0.5).round() as i16 as isize;
            let y = ((rect.top + rect.bottom) * 0.5).round() as i16 as isize;
            LPARAM((y << 16) | (x & 0xFFFF))
        }

        fn send_click(hwnd: HWND, rect: RectF) {
            let lparam = center_lparam(rect);
            unsafe {
                let _ = SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(0)), Some(lparam));
                let _ = SendMessageW(hwnd, WM_LBUTTONUP, Some(WPARAM(0)), Some(lparam));
            }
        }

        register_class();
        let sources: Vec<Source> = [
            Source {
                handle: 10,
                name: "Display 1".into(),
                kind: SourceKind::Monitor { primary: true },
                bounds: ScreenRect { x: 0, y: 0, width: 1920, height: 1080 },
            },
            Source {
                handle: 101,
                name: "Window 1".into(),
                kind: SourceKind::Window { process_id: 1001, process_name: Some("a.exe".into()) },
                bounds: ScreenRect { x: 0, y: 0, width: 1280, height: 720 },
            },
            Source {
                handle: 102,
                name: "Window 2".into(),
                kind: SourceKind::Window { process_id: 1002, process_name: Some("b.exe".into()) },
                bounds: ScreenRect { x: 0, y: 0, width: 1280, height: 720 },
            },
        ]
        .into_iter()
        .chain(AudioOnlyMode::ALL.map(Source::audio_only))
        .collect();

        let deadline = Instant::now() + Duration::from_secs(30);
        let modal = Modal {
            sources: &sources,
            session: RefCell::new(SetupSession::new(
                &sources,
                Some(0),
                SetupChecks::default(),
                deadline,
                DEFAULT_WIDTH,
                DEFAULT_HEIGHT,
            )),
            dpi: Cell::new(96.0),
            renderer: RefCell::new(None),
            tooltip: RefCell::default(),
            // Overlaps the 1920x1080 display, not the 1280x720 app windows.
            camera: PreviewCamera {
                device: None,
                placement: &|_| ScreenRect { x: 1576, y: 836, width: 320, height: 180 },
            },
            camera_capture: RefCell::default(),
            camera_sequence: Cell::new(0),
            preview: RefCell::new(None),
            whisper_installer: RefCell::new(None),
            picker_excluded: Cell::new(false),
            tracking_mouse: Cell::new(false),
            dirty: Cell::new(false),
            outcome: RefCell::new(None),
            failed: Cell::new(false),
        };

        let hwnd = HiddenWindow(unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                SETUP_CLASS,
                w!("TestSetupClick"),
                WS_POPUP,
                0,
                0,
                DEFAULT_WIDTH as i32,
                DEFAULT_HEIGHT as i32,
                None,
                None,
                Some(instance()),
                Some((&modal as *const Modal<'_>).cast()),
            )
            .expect("hidden setup window")
        });

        modal.dpi.set(96.0);
        modal.dispatch(hwnd.0, SetupEvent::Resize { width: DEFAULT_WIDTH, height: DEFAULT_HEIGHT });

        // Intervening WM_CAPTURECHANGED or ReleaseCapture between down and up cancels the click.
        let cancel_rect = modal.session.borrow().layout().cancel_rect;
        let cancel_lp = center_lparam(cancel_rect);
        unsafe {
            let _ = SendMessageW(hwnd.0, WM_LBUTTONDOWN, Some(WPARAM(0)), Some(cancel_lp));
            let _ = SendMessageW(hwnd.0, WM_CAPTURECHANGED, Some(WPARAM(0)), Some(LPARAM(0)));
            let _ = SendMessageW(hwnd.0, WM_LBUTTONUP, Some(WPARAM(0)), Some(cancel_lp));
        }
        assert!(modal.outcome.borrow().is_none(), "capture loss must abort click");

        unsafe {
            let _ = SendMessageW(hwnd.0, WM_LBUTTONDOWN, Some(WPARAM(0)), Some(cancel_lp));
            let _ = ReleaseCapture();
            let _ = SendMessageW(hwnd.0, WM_LBUTTONUP, Some(WPARAM(0)), Some(cancel_lp));
        }
        assert!(modal.outcome.borrow().is_none(), "ReleaseCapture must abort click");

        let cam_rect = modal
            .session
            .borrow()
            .layout()
            .option_buttons
            .iter()
            .find(|c| c.control == OptionControl::Camera)
            .unwrap()
            .rect;
        send_click(hwnd.0, cam_rect);
        assert!(modal.session.borrow().state().checks.camera, "camera click must toggle");

        // The sentinel stands in for an open webcam so no hardware is touched.
        modal.camera_capture.replace(Some(Err("test sentinel".into())));
        unsafe {
            let _ = SetWindowPos(hwnd.0, None, -32000, -32000, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            let _ = ShowWindow(hwnd.0, SW_SHOWNOACTIVATE);
        }
        modal.sync_camera(hwnd.0);
        assert!(modal.camera_capture.borrow().is_some(), "display overlaps PiP");

        let apps_tab_rect = modal.session.borrow().layout().tabs[SetupTab::Applications.index()].1;
        send_click(hwnd.0, apps_tab_rect);
        assert_eq!(modal.session.borrow().state().tab, SetupTab::Applications, "tab click must switch to Applications");
        assert!(modal.camera_capture.borrow().is_none(), "app window hides PiP");
        unsafe {
            let _ = ShowWindow(hwnd.0, SW_HIDE);
        }

        let second_win_rect = modal
            .session
            .borrow()
            .layout()
            .cards
            .iter()
            .find(|c| c.source_index == 2)
            .unwrap()
            .rect;
        send_click(hwnd.0, second_win_rect);

        let start_rect = modal.session.borrow().layout().start_rect;
        send_click(hwnd.0, start_rect);

        let outcome = modal.outcome.borrow().clone();
        let Some(SetupOutcome::Confirmed(answer)) = outcome else {
            panic!("expected Confirmed outcome from Win32 clicks, got {outcome:?}");
        };
        assert_eq!(answer.index, 2);
        let video = answer.video.expect("video options");
        assert!(video.camera);
    }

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
                if String::from_utf16_lossy(&cls[..len]) != "ContextClipCaptureSetup" {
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
            let result = ask_with_whisper(
                HWND::default(),
                &sources,
                Some(index),
                SetupChecks::default(),
                true,
                Instant::now() + Duration::from_secs(3),
                PreviewCamera { device: None, placement: &|bounds| bounds },
            );
            let _ = unsafe { KillTimer(None, timer) };
            let selected = result.expect("native Discord picker must confirm");
            assert_eq!(selected.index, index);
            assert!(selected.save_transcript);
            assert_eq!(
                selected.video.map(|v| (v.audio, v.camera)),
                match index {
                    0 => Some((
                        AudioSettings { microphone: true, application: false, system: true },
                        false,
                    )),
                    1 => Some((
                        AudioSettings { microphone: true, application: true, system: false },
                        false,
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
        let result = ask(
            HWND::default(), &[source], Some(0), SetupChecks::default(), started + timeout,
            PreviewCamera { device: None, placement: &|bounds| bounds },
        );
        assert_eq!(result.err(), Some(Decision::TimedOut));
        let elapsed = started.elapsed();
        assert!(elapsed >= timeout && elapsed < Duration::from_secs(10), "{elapsed:?}");
    }

    #[test]
    fn native_wnd_proc_missing_whisper_prompt_dismisses_and_confirms_with_transcript_off() {
        use crate::setup_ui::{RectF, WhisperPrompt};

        struct HiddenWindow(HWND);
        impl Drop for HiddenWindow {
            fn drop(&mut self) {
                unsafe {
                    if IsWindow(Some(self.0)).as_bool() {
                        let _ = DestroyWindow(self.0);
                    }
                }
            }
        }

        fn center_lparam(rect: RectF) -> LPARAM {
            let x = ((rect.left + rect.right) * 0.5).round() as i16 as isize;
            let y = ((rect.top + rect.bottom) * 0.5).round() as i16 as isize;
            LPARAM((y << 16) | (x & 0xFFFF))
        }

        fn send_click(hwnd: HWND, rect: RectF) {
            let lparam = center_lparam(rect);
            unsafe {
                let _ = SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(0)), Some(lparam));
                let _ = SendMessageW(hwnd, WM_LBUTTONUP, Some(WPARAM(0)), Some(lparam));
            }
        }

        register_class();
        let sources = vec![Source {
            handle: 10,
            name: "Display 1".into(),
            kind: SourceKind::Monitor { primary: true },
            bounds: ScreenRect { x: 0, y: 0, width: 1920, height: 1080 },
        }];
        let deadline = Instant::now() + Duration::from_secs(30);
        let modal = Modal {
            sources: &sources,
            session: RefCell::new(SetupSession::with_whisper(
                &sources,
                Some(0),
                SetupChecks::default(),
                false,
                deadline,
                DEFAULT_WIDTH,
                DEFAULT_HEIGHT,
            )),
            dpi: Cell::new(96.0),
            renderer: RefCell::new(None),
            tooltip: RefCell::default(),
            camera: PreviewCamera { device: None, placement: &|b| b },
            camera_capture: RefCell::default(),
            camera_sequence: Cell::new(0),
            preview: RefCell::new(None),
            whisper_installer: RefCell::new(None),
            picker_excluded: Cell::new(false),
            tracking_mouse: Cell::new(false),
            dirty: Cell::new(false),
            outcome: RefCell::new(None),
            failed: Cell::new(false),
        };

        let hwnd = HiddenWindow(unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                SETUP_CLASS,
                w!("TestWhisperPrompt"),
                WS_POPUP,
                0,
                0,
                DEFAULT_WIDTH as i32,
                DEFAULT_HEIGHT as i32,
                None,
                None,
                Some(instance()),
                Some((&modal as *const Modal<'_>).cast()),
            )
            .expect("hidden setup window")
        });

        modal.dpi.set(96.0);
        modal.dispatch(hwnd.0, SetupEvent::Resize { width: DEFAULT_WIDTH, height: DEFAULT_HEIGHT });
        assert_eq!(modal.session.borrow().state().whisper_prompt, Some(WhisperPrompt::Missing));

        // Enter the download state without applying the effect that starts PowerShell.
        {
            let mut session = modal.session.borrow_mut();
            let now = Instant::now();
            session.handle(SetupEvent::KeyDown(SetupKey::Tab { reverse: true }), now);
            let start = session.handle(SetupEvent::KeyDown(SetupKey::Enter), now);
            assert!(start.start_whisper_install.is_some());
        }
        unsafe {
            let _ = SendMessageW(hwnd.0, WM_CLOSE, None, None);
            let _ = SendMessageW(
                hwnd.0, WM_KEYDOWN, Some(WPARAM(VK_RETURN.0 as usize)), Some(LPARAM(1 << 30)),
            );
            let _ = SendMessageW(hwnd.0, WM_KEYDOWN, Some(WPARAM(VK_ESCAPE.0 as usize)), None);
            assert!(IsWindow(Some(hwnd.0)).as_bool());
        }
        assert!(modal.session.borrow().is_whisper_installing());
        assert_eq!(*modal.outcome.borrow(), None);
        let cancel = modal.session.borrow().layout().whisper_prompt.unwrap().dismiss_rect;
        send_click(hwnd.0, cancel);
        assert!(modal.session.borrow().state().whisper_prompt.is_none());

        // Reopening the prompt still allows keeping transcription off without installing.
        let transcript = modal.session.borrow().layout().option_buttons.iter()
            .find(|button| button.control == crate::setup_ui::OptionControl::SaveTranscript)
            .unwrap().rect;
        send_click(hwnd.0, transcript);
        let keep_off = modal.session.borrow().layout().whisper_prompt.unwrap().dismiss_rect;
        send_click(hwnd.0, keep_off);
        assert_eq!(modal.session.borrow().state().whisper_prompt, None);
        assert!(!modal.session.borrow().state().checks.save_transcript);

        let start_rect = modal.session.borrow().layout().start_rect;
        send_click(hwnd.0, start_rect);
        let outcome = modal.outcome.borrow().clone();
        let Some(SetupOutcome::Confirmed(answer)) = outcome else {
            panic!("expected Confirmed, got {outcome:?}");
        };
        assert!(!answer.save_transcript);
    }
}
