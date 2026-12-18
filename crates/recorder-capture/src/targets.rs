//! Programmatic capture targets: a top-level window or a monitor chosen by
//! handle, plus the enumeration a host needs to offer them. The system picker
//! (`pick_target`) hides which process owns a window; these do not, so a host
//! can pair a window with that process's audio.
//!
//! Handles are plain `isize` values (`HWND` / `HMONITOR`) so callers need not
//! share this crate's `windows` version. Bounds are virtual-desktop pixels as
//! seen by the calling process (physical pixels when it is per-monitor DPI
//! aware).

use crate::{Apartment, CaptureTarget, RecorderError};
use std::{sync::OnceLock, thread};
use windows::{
    core::BOOL,
    Graphics::Capture::{GraphicsCaptureItem, GraphicsCaptureSession},
    Win32::{
        Foundation::{HWND, LPARAM, RECT},
        Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW},
        System::{
            Com::CoIncrementMTAUsage,
            WinRT::{Graphics::Capture::IGraphicsCaptureItemInterop, RO_INIT_MULTITHREADED},
        },
        UI::WindowsAndMessaging::{
            EnumWindows, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
            IsIconic, IsWindow, IsWindowVisible, GWL_EXSTYLE, GW_OWNER, WS_EX_TOOLWINDOW,
        },
    },
};

/// `MONITORINFOF_PRIMARY`.
const PRIMARY: u32 = 1;

/// A rectangle on the virtual desktop.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScreenBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl ScreenBounds {
    fn from_rect(rect: RECT) -> Option<Self> {
        let width = u32::try_from(rect.right - rect.left).ok().filter(|w| *w > 0)?;
        let height = u32::try_from(rect.bottom - rect.top).ok().filter(|h| *h > 0)?;
        Some(Self { x: rect.left, y: rect.top, width, height })
    }
}

/// A visible, titled, unowned top-level window that is not minimized.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowInfo {
    /// The `HWND` value.
    pub handle: isize,
    pub title: String,
    /// Owning process; pair it with process-tree audio capture.
    pub process_id: u32,
    /// `GetWindowRect`, which on Windows 10+ includes invisible resize borders.
    pub bounds: ScreenBounds,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MonitorInfo {
    /// The `HMONITOR` value.
    pub handle: isize,
    /// GDI device name, e.g. `\\.\DISPLAY1`.
    pub device: String,
    pub primary: bool,
    pub bounds: ScreenBounds,
}

impl CaptureTarget {
    /// Captures the top-level window `handle` (an `HWND` value).
    pub fn for_window(handle: isize) -> Result<Self, RecorderError> {
        on_mta(move || {
            let interop = capture_interop()?;
            // SAFETY: `CreateForWindow` validates the handle and fails for a
            // window that no longer exists or cannot be captured.
            let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd(handle))? };
            Ok(Self { item })
        })
    }

    /// Captures the monitor `handle` (an `HMONITOR` value).
    pub fn for_monitor(handle: isize) -> Result<Self, RecorderError> {
        on_mta(move || {
            let interop = capture_interop()?;
            // SAFETY: `CreateForMonitor` validates the handle.
            let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(HMONITOR(handle as *mut _))? };
            Ok(Self { item })
        })
    }
}

/// Visible top-level windows in Z order (topmost first), without tool
/// windows, owned popups, minimized or untitled windows.
pub fn top_level_windows() -> Vec<WindowInfo> {
    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the `&mut Vec` passed by `top_level_windows`,
        // alive for the whole synchronous enumeration.
        let found = unsafe { &mut *(lparam.0 as *mut Vec<WindowInfo>) };
        if let Some(info) = window_info(hwnd) {
            found.push(info);
        }
        true.into()
    }
    let mut found = Vec::new();
    // SAFETY: the callback only runs during this call and casts `lparam` back
    // to the vector it points at.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut found as *mut Vec<WindowInfo> as isize)) };
    found
}

/// Current bounds of a window, or `None` once it is gone.
pub fn window_bounds(handle: isize) -> Option<ScreenBounds> {
    let hwnd = hwnd(handle);
    let mut rect = RECT::default();
    // SAFETY: plain queries on a window handle; invalid handles fail.
    unsafe { IsWindow(Some(hwnd)).as_bool().then_some(())?; GetWindowRect(hwnd, &mut rect).ok()? };
    ScreenBounds::from_rect(rect)
}

/// Every monitor, in GDI enumeration order.
pub fn monitors() -> Vec<MonitorInfo> {
    unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the `&mut Vec` passed by `monitors`.
        let found = unsafe { &mut *(lparam.0 as *mut Vec<MonitorInfo>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `info` is a correctly sized MONITORINFOEXW.
        let ok = unsafe { GetMonitorInfoW(monitor, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) };
        if ok.as_bool() {
            if let Some(bounds) = ScreenBounds::from_rect(info.monitorInfo.rcMonitor) {
                found.push(MonitorInfo {
                    handle: monitor.0 as isize,
                    device: utf16(&info.szDevice),
                    primary: info.monitorInfo.dwFlags & PRIMARY != 0,
                    bounds,
                });
            }
        }
        true.into()
    }
    let mut found = Vec::new();
    // SAFETY: as in `top_level_windows`.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut found as *mut Vec<MonitorInfo> as isize)) };
    found
}

fn window_info(hwnd: HWND) -> Option<WindowInfo> {
    // SAFETY: read-only queries on a handle supplied by EnumWindows.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        if GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.is_invalid()) {
            return None;
        }
        if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
            return None;
        }
        let mut text = [0u16; 512];
        let len = usize::try_from(GetWindowTextW(hwnd, &mut text)).unwrap_or(0);
        let title = String::from_utf16_lossy(&text[..len]).trim().to_owned();
        if title.is_empty() {
            return None;
        }
        let mut process_id = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut process_id));
        let mut rect = RECT::default();
        GetWindowRect(hwnd, &mut rect).ok()?;
        Some(WindowInfo { handle: hwnd.0 as isize, title, process_id, bounds: ScreenBounds::from_rect(rect)? })
    }
}

fn hwnd(handle: isize) -> HWND {
    HWND(handle as *mut _)
}

fn utf16(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

fn capture_interop() -> Result<IGraphicsCaptureItemInterop, RecorderError> {
    if !GraphicsCaptureSession::IsSupported()? {
        return Err(RecorderError::Unsupported("Windows Graphics Capture is unavailable"));
    }
    Ok(windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?)
}

/// Same contract as the recorder's helper: run on a fresh MTA thread and keep
/// the process MTA alive so the item outlives that thread.
fn on_mta<T: Send + 'static>(job: impl FnOnce() -> Result<T, RecorderError> + Send + 'static) -> Result<T, RecorderError> {
    static MTA: OnceLock<Result<(), windows::core::Error>> = OnceLock::new();
    // SAFETY: no preconditions; the usage cookie is intentionally never released.
    MTA.get_or_init(|| unsafe { CoIncrementMTAUsage().map(drop) }).clone()?;
    thread::spawn(move || {
        let _apartment = Apartment::new(RO_INIT_MULTITHREADED)?;
        job()
    })
    .join()
    .map_err(|_| RecorderError::WorkerFailed)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_reject_empty_or_inverted_rectangles() {
        let rect = |left, top, right, bottom| RECT { left, top, right, bottom };
        assert_eq!(
            ScreenBounds::from_rect(rect(-1920, -200, 0, 880)),
            Some(ScreenBounds { x: -1920, y: -200, width: 1920, height: 1080 })
        );
        assert_eq!(ScreenBounds::from_rect(rect(10, 10, 10, 20)), None);
        assert_eq!(ScreenBounds::from_rect(rect(10, 30, 20, 20)), None);
    }

    #[test]
    fn enumerates_at_least_one_primary_monitor() {
        let monitors = monitors();
        assert_eq!(monitors.iter().filter(|m| m.primary).count(), 1, "{monitors:?}");
        assert!(monitors.iter().all(|m| m.device.starts_with(r"\\.\")));
    }

    #[test]
    fn stale_window_handles_have_no_bounds() {
        assert_eq!(window_bounds(0), None);
    }
}
