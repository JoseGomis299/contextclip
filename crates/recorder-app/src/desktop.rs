//! Recordable windows and monitors on this desktop, as [`Source`]s.
//!
//! Enumeration comes from `recorder_capture` (handles, titles, process ids,
//! bounds); this adds what the menu and the overlays need: process names,
//! hiding cloaked windows, and a window's visible bounds.

use std::ffi::c_void;

use recorder_capture::{ScreenBounds, monitors, top_level_windows, window_bounds};
use recorder_interaction::Size;
use windows::Win32::Foundation::{CloseHandle, HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::PWSTR;

use crate::mapping::choose_window_bounds;
use crate::sources::{ScreenRect, Source, SourceKind};

fn rect(bounds: ScreenBounds) -> ScreenRect {
    ScreenRect { x: bounds.x, y: bounds.y, width: bounds.width, height: bounds.height }
}

/// Monitors, named "Monitor N" after their display number.
pub fn monitor_sources() -> Vec<Source> {
    monitors()
        .into_iter()
        .enumerate()
        .map(|(index, monitor)| {
            let digits: String = monitor.device.chars().rev().take_while(char::is_ascii_digit).collect();
            let number: String = digits.chars().rev().collect();
            let number = if number.is_empty() { (index + 1).to_string() } else { number };
            Source {
                handle: monitor.handle,
                name: format!("Monitor {number}"),
                kind: SourceKind::Monitor { primary: monitor.primary },
                bounds: rect(monitor.bounds),
            }
        })
        .collect()
}

pub fn primary_monitor() -> Option<Source> {
    monitor_sources().into_iter().find(|source| matches!(source.kind, SourceKind::Monitor { primary: true }))
}

/// Usable work area (excluding taskbar) of the monitor containing `(x, y)`.
pub fn work_area_at(x: i32, y: i32) -> Option<ScreenRect> {
    // SAFETY: `MONITORINFO` has `cbSize` set and lives on this stack frame.
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if monitor.is_invalid() {
            return None;
        }
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let r = info.rcWork;
        let width = u32::try_from(r.right - r.left).ok().filter(|w| *w > 0)?;
        let height = u32::try_from(r.bottom - r.top).ok().filter(|h| *h > 0)?;
        Some(ScreenRect { x: r.left, y: r.top, width, height })
    }
}

/// Full monitor rectangle (including taskbar) of the monitor containing `(x, y)`.
pub fn monitor_bounds_at(x: i32, y: i32) -> Option<ScreenRect> {
    // SAFETY: `MONITORINFO` has `cbSize` set and lives on this stack frame.
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if monitor.is_invalid() {
            return None;
        }
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let r = info.rcMonitor;
        let width = u32::try_from(r.right - r.left).ok().filter(|w| *w > 0)?;
        let height = u32::try_from(r.bottom - r.top).ok().filter(|h| *h > 0)?;
        Some(ScreenRect { x: r.left, y: r.top, width, height })
    }
}

/// Top-level windows of other processes that are actually shown.
pub fn window_sources() -> Vec<Source> {
    let own = std::process::id();
    top_level_windows()
        .into_iter()
        .filter(|window| window.process_id != own && !is_cloaked(window.handle))
        .map(|window| Source {
            handle: window.handle,
            name: window.title,
            kind: SourceKind::Window { process_id: window.process_id, process_name: process_name(window.process_id) },
            bounds: visible_bounds(window.handle).unwrap_or(rect(window.bounds)),
        })
        .collect()
}

/// Where the source is on screen now. For a window, the rectangle (visible
/// or with resize borders) whose size matches the captured `frame`.
pub fn current_bounds(source: &Source, frame: Option<Size>) -> ScreenRect {
    let SourceKind::Window { .. } = source.kind else { return source.bounds };
    let candidates: Vec<ScreenRect> =
        [visible_bounds(source.handle), window_bounds(source.handle).map(rect)].into_iter().flatten().collect();
    match frame {
        Some(frame) => choose_window_bounds(frame, &candidates),
        None => candidates.first().copied(),
    }
    .unwrap_or(source.bounds)
}

fn hwnd(handle: isize) -> HWND {
    HWND(handle as *mut c_void)
}

fn is_cloaked(handle: isize) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: writes at most 4 bytes into `cloaked`.
    let result = unsafe {
        DwmGetWindowAttribute(hwnd(handle), DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4)
    };
    result.is_ok() && cloaked != 0
}

/// The window's visible frame, without invisible resize borders.
fn visible_bounds(handle: isize) -> Option<ScreenRect> {
    let mut bounds = RECT::default();
    // SAFETY: writes at most `size_of::<RECT>()` bytes into `bounds`.
    unsafe {
        DwmGetWindowAttribute(
            hwnd(handle),
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut bounds as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .ok()?;
    }
    let width = u32::try_from(bounds.right - bounds.left).ok().filter(|w| *w > 0)?;
    let height = u32::try_from(bounds.bottom - bounds.top).ok().filter(|h| *h > 0)?;
    Some(ScreenRect { x: bounds.left, y: bounds.top, width, height })
}

/// The executable's file name, e.g. `firefox.exe`.
fn process_name(process_id: u32) -> Option<String> {
    // SAFETY: the handle is closed before returning; the buffer outlives the
    // call and `len` carries its capacity in, the written length out.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id).ok()?;
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let queried = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        queried.ok()?;
        let path = String::from_utf16_lossy(&buffer[..len as usize]);
        path.rsplit(['\\', '/']).next().map(str::to_owned)
    }
}
