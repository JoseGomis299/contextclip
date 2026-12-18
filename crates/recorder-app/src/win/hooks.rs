//! Global low-level mouse and keyboard hooks (`WH_MOUSE_LL`, `WH_KEYBOARD_LL`)
//! active ONLY while recording with click/keystroke visualization enabled.
//!
//! Dropping [`InputHooks`] unhooks immediately, so no global hook stays
//! installed while paused, idle, or when the user toggles the privacy switch off.

use std::cell::RefCell;
use std::sync::mpsc::{self, Receiver, Sender};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, GetKeyboardLayout, ToUnicodeEx, VK_CAPITAL, VK_CONTROL, VK_LCONTROL, VK_LWIN,
    VK_MENU, VK_RCONTROL, VK_RMENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId, HHOOK, KBDLLHOOKSTRUCT, MSLLHOOKSTRUCT,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_MBUTTONDOWN, WM_RBUTTONDOWN, WM_SYSKEYDOWN, WindowFromPoint,
};
use windows::core::Result;

use super::instance;
use crate::input_hud::{KeyToken, MouseButton, format_key_token};

/// Raw input event forwarded from the low-level Win32 hooks to the shell.
#[derive(Clone, Debug)]
pub enum RawInput {
    Click { x: i32, y: i32, button: MouseButton },
    Key(KeyToken),
}

thread_local! {
    static SINK: RefCell<Option<Sender<RawInput>>> = const { RefCell::new(None) };
}

/// Active global mouse + keyboard hooks; unhooked automatically on drop.
pub struct InputHooks {
    mouse: HHOOK,
    keyboard: HHOOK,
    rx: Receiver<RawInput>,
}

impl InputHooks {
    pub fn install() -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        SINK.with(|cell| *cell.borrow_mut() = Some(tx));
        // SAFETY: hook procedures match HOOKPROC, live on the UI message-loop
        // thread, and are unhooked in Drop (or on partial-install failure below).
        let mouse = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(instance()), 0) } {
            Ok(hook) => hook,
            Err(error) => {
                SINK.with(|cell| *cell.borrow_mut() = None);
                return Err(error);
            }
        };
        let keyboard = match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(instance()), 0) } {
            Ok(hook) => hook,
            Err(error) => {
                // SAFETY: `mouse` was just installed on this thread.
                let _ = unsafe { UnhookWindowsHookEx(mouse) };
                SINK.with(|cell| *cell.borrow_mut() = None);
                return Err(error);
            }
        };
        Ok(Self { mouse, keyboard, rx })
    }

    pub fn drain(&self) -> Vec<RawInput> {
        let mut events = Vec::new();
        while let Ok(event) = self.rx.try_recv() {
            events.push(event);
        }
        events
    }
}

impl Drop for InputHooks {
    fn drop(&mut self) {
        SINK.with(|cell| *cell.borrow_mut() = None);
        // SAFETY: hooks were installed by `install` on this thread and are
        // unhooked once.
        unsafe {
            let _ = UnhookWindowsHookEx(self.keyboard);
            let _ = UnhookWindowsHookEx(self.mouse);
        }
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let button = match wparam.0 as u32 {
            WM_LBUTTONDOWN => Some(MouseButton::Left),
            WM_RBUTTONDOWN => Some(MouseButton::Right),
            WM_MBUTTONDOWN => Some(MouseButton::Middle),
            _ => None,
        };
        if let Some(button) = button && lparam.0 != 0 {
            // SAFETY: when `code >= 0`, Windows passes a valid MSLLHOOKSTRUCT pointer.
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            // SAFETY: this is a screen point supplied by the mouse hook.
            let target = unsafe { WindowFromPoint(info.pt) };
            queue_mouse_down(info.pt, button, target);
        }
    }
    // SAFETY: pass through to the next hook unconditionally.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn queue_mouse_down(point: POINT, button: MouseButton, target: HWND) {
    // Classify before enqueuing. The notice can be dismissed before the HUD drains the hook.
    let mut name = [0u16; 64];
    // SAFETY: this queries the window under the pointer into a valid stack buffer.
    // The notice class is a static, null-terminated wide string.
    let on_notice = !target.is_invalid() && unsafe {
        let len = GetClassNameW(target, &mut name) as usize;
        &name[..len] == super::screenshot_notice::CLASS.as_wide()
    };
    if on_notice {
        return;
    }
    SINK.with(|cell| {
        if let Some(tx) = cell.borrow().as_ref() {
            let _ = tx.send(RawInput::Click { x: point.x, y: point.y, button });
        }
    });
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN) && lparam.0 != 0 {
        // SAFETY: when `code >= 0`, Windows passes a valid KBDLLHOOKSTRUCT pointer.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let vk = info.vkCode;
        // SAFETY: querying async key state has no preconditions.
        let down = |key: u16| unsafe { GetAsyncKeyState(i32::from(key)) } < 0;
        let ctrl = down(VK_CONTROL.0);
        let alt = down(VK_MENU.0);
        let shift = down(VK_SHIFT.0);
        let win = down(VK_LWIN.0) || down(VK_RWIN.0);
        // On Spanish/European layouts, AltGr synthesizes LCtrl+RAlt; translate it
        // as a printable character rather than a `Ctrl+Alt+...` shortcut chord.
        let altgr = down(VK_RMENU.0) && down(VK_LCONTROL.0) && !down(VK_RCONTROL.0) && !win;

        let unicode = if altgr || !(ctrl || alt || win) {
            translate_unicode(vk, info.scanCode, shift, altgr)
        } else {
            None
        };
        let (eff_ctrl, eff_alt) = if altgr && unicode.is_some() { (false, false) } else { (ctrl, alt) };
        if let Some(token) = format_key_token(vk, unicode, eff_ctrl, eff_alt, shift, win) {
            SINK.with(|cell| {
                if let Some(tx) = cell.borrow().as_ref() {
                    let _ = tx.send(RawInput::Key(token));
                }
            });
        }
    }
    // SAFETY: pass through to the next hook unconditionally.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Builds a clean 256-byte Win32 key-state table without reading the calling
/// thread's potentially stale synchronous `GetKeyboardState`.
pub(crate) fn keyboard_state_for(shift: bool, altgr: bool, caps_lock: bool) -> [u8; 256] {
    let mut state = [0u8; 256];
    if shift {
        state[VK_SHIFT.0 as usize] = 0x80;
    }
    if altgr {
        state[VK_CONTROL.0 as usize] = 0x80;
        state[VK_MENU.0 as usize] = 0x80;
    }
    if caps_lock {
        state[VK_CAPITAL.0 as usize] = 0x01;
    }
    state
}

/// Translates `vk`/`scan_code` to a character using the foreground window's
/// keyboard layout without mutating Windows dead-key state (`flags = 0x4`).
fn translate_unicode(vk: u32, scan_code: u32, shift: bool, altgr: bool) -> Option<char> {
    // SAFETY: reading Caps Lock toggle bit (low bit) has no preconditions.
    let caps_lock = (unsafe { GetKeyState(i32::from(VK_CAPITAL.0)) } & 1) != 0;
    let state = keyboard_state_for(shift, altgr, caps_lock);
    // SAFETY: local 256-byte buffer; Win32 queries foreground thread layout.
    unsafe {
        let fg = GetForegroundWindow();
        let tid = if !fg.is_invalid() { GetWindowThreadProcessId(fg, None) } else { 0 };
        let layout = GetKeyboardLayout(tid);
        let mut buf = [0u16; 8];
        // Flag 1 << 2 (0x4): do not change keyboard/dead-key state (Win10 1607+).
        let written = ToUnicodeEx(vk, scan_code, &state, &mut buf, 0x4, Some(layout));
        if written == 1 {
            char::from_u32(u32::from(buf[0]))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_down_on_screenshot_notice_stays_out_of_hud_after_dismissal() {
        use super::super::screenshot_notice::{CLASS, wndproc};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, RegisterClassW, WINDOW_EX_STYLE, WNDCLASSW, WS_POPUP,
        };
        use windows::core::{PCWSTR, w};

        let point = POINT { x: 30, y: 40 };
        // SAFETY: these synthetic windows are hidden and belong to this test thread.
        unsafe {
            let module = instance();
            let class = WNDCLASSW { hInstance: module, lpszClassName: CLASS, lpfnWndProc: Some(wndproc), ..Default::default() };
            assert_ne!(RegisterClassW(&class), 0);
            let window = |class| CreateWindowExW(WINDOW_EX_STYLE::default(), class, PCWSTR::null(), WS_POPUP,
                point.x, point.y, 100, 100, None, None, Some(module), None).unwrap();
            let notice = window(CLASS);
            let underlying = window(w!("STATIC"));
            let (tx, rx) = mpsc::channel();
            SINK.with(|cell| *cell.borrow_mut() = Some(tx));
            queue_mouse_down(point, MouseButton::Left, notice);
            DestroyWindow(notice).unwrap();
            let after_dismissal = rx.try_recv();
            queue_mouse_down(point, MouseButton::Left, underlying);
            let after_real_click = rx.try_recv();
            SINK.with(|cell| *cell.borrow_mut() = None);
            DestroyWindow(underlying).unwrap();
            assert!(matches!(after_dismissal, Err(mpsc::TryRecvError::Empty)), "{after_dismissal:?}");
            assert!(matches!(after_real_click, Ok(RawInput::Click { x: 30, y: 40, button: MouseButton::Left })));
        }
    }

    #[test]
    fn keyboard_state_starts_clean_without_stale_modifiers() {
        let plain = keyboard_state_for(false, false, false);
        assert_eq!(plain[VK_CONTROL.0 as usize], 0);
        assert_eq!(plain[VK_MENU.0 as usize], 0);
        assert_eq!(plain[VK_SHIFT.0 as usize], 0);
        assert_eq!(plain[VK_CAPITAL.0 as usize], 0);

        let shifted_caps = keyboard_state_for(true, false, true);
        assert_eq!(shifted_caps[VK_SHIFT.0 as usize], 0x80);
        assert_eq!(shifted_caps[VK_CAPITAL.0 as usize], 0x01);
        assert_eq!(shifted_caps[VK_CONTROL.0 as usize], 0);
        assert_eq!(shifted_caps[VK_MENU.0 as usize], 0);

        let altgr = keyboard_state_for(false, true, false);
        assert_eq!(altgr[VK_CONTROL.0 as usize], 0x80);
        assert_eq!(altgr[VK_MENU.0 as usize], 0x80);
    }
}
