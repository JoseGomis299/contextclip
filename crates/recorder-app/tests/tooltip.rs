use recorder_app::{sources::ScreenRect, tooltip::place};
use recorder_interaction::Size;

const WORK: ScreenRect = rect(-300, -100, 300, 240);

const fn rect(x: i32, y: i32, width: u32, height: u32) -> ScreenRect {
    ScreenRect { x, y, width, height }
}

fn tip_size() -> Size {
    Size::new(100, 30).unwrap()
}

#[test]
fn tooltip_is_centered_below_the_anchor() {
    assert_eq!(place(rect(-190, -20, 40, 32), tip_size(), WORK), rect(-220, 18, 100, 30));
}

#[test]
fn tooltip_clamps_to_the_left_edge() {
    assert_eq!(place(rect(-297, -20, 40, 32), tip_size(), WORK), rect(-300, 18, 100, 30));
}

#[test]
fn tooltip_clamps_to_the_right_edge() {
    assert_eq!(place(rect(-43, -20, 40, 32), tip_size(), WORK), rect(-100, 18, 100, 30));
}

#[test]
fn tooltip_stays_below_when_it_fits_exactly() {
    assert_eq!(place(rect(-190, 72, 40, 32), tip_size(), WORK), rect(-220, 110, 100, 30));
}

#[test]
fn tooltip_flips_above_only_when_no_room_below() {
    assert_eq!(place(rect(-190, 73, 40, 32), tip_size(), WORK), rect(-220, 37, 100, 30));
}
