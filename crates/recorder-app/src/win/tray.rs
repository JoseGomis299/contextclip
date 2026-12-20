//! The notification-area icon: recording indicator, tooltip and balloons.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIcon, DestroyIcon, HICON};

use crate::session::Phase;

use super::{WM_TRAY, instance};

/// Fills a fixed UTF-16 buffer, truncating and keeping the terminating NUL.
fn copy_wide<const N: usize>(target: &mut [u16; N], text: &str) {
    let wide: Vec<u16> = text.encode_utf16().take(N - 1).collect();
    target[..wide.len()].copy_from_slice(&wide);
    target[wide.len()..].fill(0);
}

/// A 16×16 dot icon; falls back to no icon if creation fails.
fn dot_icon(phase: Phase) -> HICON {
    let (and_mask, colour) = dot_icon_bits(phase);
    // SAFETY: both buffers match a 16×16 icon: a 1-bit mask with 2-byte rows
    // and 32-bit colour pixels.
    unsafe { CreateIcon(Some(instance()), 16, 16, 1, 32, and_mask.as_ptr(), colour.as_ptr()) }.unwrap_or_default()
}

fn dot_icon_bits(phase: Phase) -> ([u8; 32], [u8; 16 * 16 * 4]) {
    let mut and_mask = [0u8; 32];
    let mut colour = [0u8; 16 * 16 * 4];
    for y in 0..16 {
        for x in 0..16 {
            let (dx, dy) = (x as f32 - 7.5, y as f32 - 7.5);
            let distance_squared = dx * dx + dy * dy;
            if distance_squared <= 42.0 {
                let [r, g, b] = match phase {
                    Phase::Paused => [255, 180, 0],
                    Phase::Recording if (5..11).contains(&x) && (5..11).contains(&y) => [255; 3],
                    Phase::Idle | Phase::Recording if distance_squared <= 5.5 * 5.5 => [0xFF, 0x5C, 0x5C],
                    Phase::Idle | Phase::Recording => [0x26; 3],
                };
                let i = (y * 16 + x) * 4;
                colour[i..i + 4].copy_from_slice(&[b, g, r, 255]);
            } else {
                and_mask[y * 2 + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    (and_mask, colour)
}

pub struct Tray {
    data: NOTIFYICONDATAW,
    icons: [HICON; 3],
}

impl Tray {
    pub fn add(hwnd: HWND, tooltip: &str) -> Self {
        let icons = [Phase::Idle, Phase::Recording, Phase::Paused].map(dot_icon);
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
        copy_wide(&mut data.szInfoTitle, "ContextClip");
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

#[cfg(test)]
mod tests {
    use super::{Phase, dot_icon_bits};

    const RED: [u8; 4] = [0x5C, 0x5C, 0xFF, 0xFF];

    #[test]
    fn idle_dot_has_red_fill_and_one_dark_gray_perimeter() {
        let (mask, colour) = dot_icon_bits(Phase::Idle);
        let expected = [
            "................",
            "................",
            ".....OOOOOO.....",
            "...OORRRRRROO...",
            "...ORRRRRRRRO...",
            "..ORRRRRRRRRRO..",
            "..ORRRRRRRRRRO..",
            "..ORRRRRRRRRRO..",
            "..ORRRRRRRRRRO..",
            "..ORRRRRRRRRRO..",
            "..ORRRRRRRRRRO..",
            "...ORRRRRRRRO...",
            "...OORRRRRROO...",
            ".....OOOOOO.....",
            "................",
            "................",
        ];
        for (y, row) in expected.iter().enumerate() {
            for (x, pixel) in row.bytes().enumerate() {
                let i = (y * 16 + x) * 4;
                let expected_colour = match pixel {
                    b'R' => RED,
                    b'O' => [0x26, 0x26, 0x26, 0xFF],
                    _ => [0; 4],
                };
                assert_eq!(colour[i..i + 4], expected_colour, "pixel ({x}, {y})");
                let transparent = mask[y * 2 + x / 8] & (0x80 >> (x % 8)) != 0;
                assert_eq!(transparent, pixel == b'.', "mask ({x}, {y})");
            }
        }
    }

    #[test]
    fn recording_dot_has_a_centered_white_stop_square() {
        let (idle_mask, _) = dot_icon_bits(Phase::Idle);
        let (mask, colour) = dot_icon_bits(Phase::Recording);
        assert_eq!(mask, idle_mask);
        for (i, pixel) in colour.chunks_exact(4).enumerate() {
            let (x, y) = (i % 16, i / 16);
            assert_eq!(
                pixel == [255; 4],
                (5..11).contains(&x) && (5..11).contains(&y),
                "pixel ({x}, {y})"
            );
        }
        assert_eq!(colour[(7 * 16 + 4) * 4..(7 * 16 + 5) * 4], RED);
    }

    #[test]
    fn paused_dot_keeps_its_amber_fill_and_transparent_corners() {
        let (idle_mask, _) = dot_icon_bits(Phase::Idle);
        let (mask, colour) = dot_icon_bits(Phase::Paused);
        assert_eq!(mask, idle_mask);
        for (i, pixel) in colour.chunks_exact(4).enumerate() {
            let (x, y) = (i % 16, i / 16);
            let transparent = mask[y * 2 + x / 8] & (0x80 >> (x % 8)) != 0;
            let expected = if transparent { [0; 4] } else { [0, 180, 255, 255] };
            assert_eq!(pixel, expected, "pixel ({x}, {y})");
        }
    }
}
