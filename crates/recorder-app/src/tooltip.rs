//! Tooltip placement in screen pixels.

use recorder_interaction::Size;

use crate::sources::ScreenRect;

/// Centers the popup on the anchor, with a six-pixel gap below it unless it
/// would extend past the bottom of the work area.
pub fn place(anchor: ScreenRect, size: Size, work_area: ScreenRect) -> ScreenRect {
    const GAP: i32 = 6;
    let centered = anchor.x + (anchor.width as i32 - size.width() as i32).div_euclid(2);
    let rightmost = work_area.x + work_area.width.saturating_sub(size.width()) as i32;
    let x = centered.clamp(work_area.x, rightmost);
    let below = anchor.y + anchor.height as i32 + GAP;
    let y = if below + size.height() as i32 <= work_area.y + work_area.height as i32 {
        below
    } else {
        anchor.y - GAP - size.height() as i32
    };
    ScreenRect { x, y, width: size.width(), height: size.height() }
}
