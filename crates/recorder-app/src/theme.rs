//! Shared paint roles for first-party chrome, separate from capture and ink.
use recorder_interaction::Color;

pub(crate) type Rgb = [u8; 3];

pub(crate) const SHELL: Rgb = [39, 39, 40];
pub(crate) const WORK_AREA: Rgb = [36, 41, 49];
#[cfg(windows)]
pub(crate) const WELL: Rgb = [23, 23, 24];
pub(crate) const CONTROL: Rgb = [51, 52, 55];
pub(crate) const HOVER: Rgb = [65, 67, 72];
pub(crate) const SELECTED: Rgb = [54, 67, 82];
pub(crate) const BORDER: Rgb = [75, 78, 84];
pub(crate) const TEXT: Rgb = [240, 240, 238];
pub(crate) const MUTED: Rgb = [176, 179, 184];
pub(crate) const DISABLED: Rgb = [125, 129, 137];
pub(crate) const ACCENT: Rgb = [149, 184, 229];
pub(crate) const FOCUS: Rgb = [195, 215, 243];

pub(crate) const fn ink([r, g, b]: Rgb) -> Color {
    Color { r, g, b }
}

pub(crate) const fn rgba([r, g, b]: Rgb, a: u8) -> [u8; 4] {
    [r, g, b, a]
}

/// BGRA in byte order only; layered-window pixels with alpha < 255 still need premultiplication.
pub(crate) const fn bgra([r, g, b]: Rgb, a: u8) -> [u8; 4] {
    [b, g, r, a]
}

#[cfg(windows)]
pub(crate) const fn colorref([r, g, b]: Rgb) -> windows::Win32::Foundation::COLORREF {
    windows::Win32::Foundation::COLORREF(u32::from_le_bytes([r, g, b, 0]))
}
