//! The notification-area icon: recording indicator, tooltip and balloons.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIcon, DestroyIcon, HICON};

use crate::controller::Phase;

use super::{WM_TRAY, instance};

/// Fills a fixed UTF-16 buffer, truncating and keeping the terminating NUL.
fn copy_wide<const N: usize>(target: &mut [u16; N], text: &str) {
    let wide: Vec<u16> = text.encode_utf16().take(N - 1).collect();
    target[..wide.len()].copy_from_slice(&wide);
    target[wide.len()..].fill(0);
}

/// A 16×16 dot icon; falls back to no icon if creation fails.
fn dot_icon(rgb: [u8; 3]) -> HICON {
    let mut and_mask = [0u8; 32];
    let mut colour = [0u8; 16 * 16 * 4];
    for y in 0..16 {
        for x in 0..16 {
            let (dx, dy) = (x as f32 - 7.5, y as f32 - 7.5);
            if dx * dx + dy * dy <= 42.0 {
                let i = (y * 16 + x) * 4;
                colour[i..i + 4].copy_from_slice(&[rgb[2], rgb[1], rgb[0], 255]);
            } else {
                and_mask[y * 2 + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    // SAFETY: both buffers match a 16×16 icon: a 1-bit mask with 2-byte rows
    // and 32-bit colour pixels.
    unsafe { CreateIcon(Some(instance()), 16, 16, 1, 32, and_mask.as_ptr(), colour.as_ptr()) }.unwrap_or_default()
}

pub struct Tray {
    data: NOTIFYICONDATAW,
    icons: [HICON; 3],
}

impl Tray {
    pub fn add(hwnd: HWND, tooltip: &str) -> Self {
        let icons = [dot_icon([150, 150, 150]), dot_icon([230, 30, 40]), dot_icon([255, 180, 0])];
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: icons[0],
            ..Default::default()
        };
        copy_wide(&mut data.szTip, tooltip);
        // SAFETY: `data` is fully initialised and outlives the call.
        unsafe { let _ = Shell_NotifyIconW(NIM_ADD, &data); }
        Self { data, icons }
    }

    /// Updates the indicator icon and tooltip.
    pub fn update(&mut self, phase: Phase, tooltip: &str) {
        self.data.uFlags = NIF_ICON | NIF_TIP;
        self.data.hIcon = self.icons[match phase {
            Phase::Idle => 0,
            Phase::Recording => 1,
            Phase::Paused => 2,
        }];
        copy_wide(&mut self.data.szTip, tooltip);
        // SAFETY: as in `add`.
        unsafe { let _ = Shell_NotifyIconW(NIM_MODIFY, &self.data); }
    }

    /// Shows a warning balloon.
    pub fn warn(&mut self, message: &str) {
        let mut data = self.data;
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_WARNING;
        copy_wide(&mut data.szInfoTitle, "Video Prompting");
        copy_wide(&mut data.szInfo, message);
        // SAFETY: as in `add`.
        unsafe { let _ = Shell_NotifyIconW(NIM_MODIFY, &data); }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: removes the icon this value added, then frees its icons once.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.data);
            for icon in self.icons {
                if !icon.is_invalid() {
                    let _ = DestroyIcon(icon);
                }
            }
        }
    }
}
