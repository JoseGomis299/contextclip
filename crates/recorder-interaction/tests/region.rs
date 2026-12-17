use std::rc::Rc;
use std::time::Duration;

use recorder_interaction::{
    ComposedFrame, ConfirmError, PixelRect, PreviewPoint, PreviewRect, RegionPicker, Size,
};

type Image = Rc<Vec<u8>>;

fn frame_at(seconds: u64, width: u32, height: u32) -> ComposedFrame<Image> {
    ComposedFrame {
        id: seconds * 30,
        media_time: Duration::from_secs(seconds),
        size: Size::new(width, height).unwrap(),
        image: Rc::new(vec![seconds as u8; 16]),
    }
}

fn preview(x: i32, y: i32, width: u32, height: u32) -> PreviewRect {
    PreviewRect::new(x, y, Size::new(width, height).unwrap())
}

fn at(x: i32, y: i32) -> PreviewPoint {
    PreviewPoint { x, y }
}

fn drag<F>(picker: &mut RegionPicker<F>, from: PreviewPoint, to: PreviewPoint) {
    picker.pointer_down(from);
    picker.pointer_move(to);
    picker.pointer_up(to);
}

fn select(
    (width, height): (u32, u32),
    preview: PreviewRect,
    from: PreviewPoint,
    to: PreviewPoint,
) -> Option<PixelRect> {
    let mut picker = RegionPicker::open(frame_at(15, width, height), preview);
    drag(&mut picker, from, to);
    picker.selection()
}

fn rect(x: u32, y: u32, width: u32, height: u32) -> Option<PixelRect> {
    Some(PixelRect { x, y, width, height })
}

#[test]
fn opened_at_15_confirmed_at_18_belongs_to_15_while_recording_advances() {
    // 12 s recorded, 10 s paused, 3 s resumed: the recorder passes media time 00:15.
    let mut latest = frame_at(15, 1920, 1080);
    let invoked = latest.clone();
    let mut picker = RegionPicker::open(latest.clone(), preview(0, 0, 960, 540));
    for second in 16..=18 {
        latest = frame_at(second, 1920, 1080);
        picker.pointer_down(at(10, 20));
        picker.pointer_up(at(109, 69));
    }

    let capture = picker.confirm().unwrap();

    assert_eq!(latest.media_time, Duration::from_secs(18));
    assert_eq!(capture.frame.media_time, Duration::from_secs(15));
    assert_eq!(capture.frame.id, invoked.id);
    assert_eq!(Some(capture.region), rect(20, 40, 200, 100));
}

#[test]
fn capture_holds_the_very_image_supplied_by_the_recorder() {
    let frame = frame_at(15, 100, 100);
    let image = Rc::clone(&frame.image);
    let mut picker = RegionPicker::open(frame, preview(0, 0, 100, 100));
    drag(&mut picker, at(1, 1), at(5, 5));

    let capture = picker.confirm().unwrap();

    assert!(Rc::ptr_eq(&image, &capture.frame.image));
    assert_eq!(*image, vec![15; 16]);
}

#[test]
fn media_time_keeps_sub_millisecond_precision() {
    let mut frame = frame_at(0, 10, 10);
    frame.media_time = Duration::from_nanos(15_000_033_300);
    let mut picker = RegionPicker::open(frame, preview(0, 0, 10, 10));
    drag(&mut picker, at(1, 1), at(5, 5));
    let capture = picker.confirm().unwrap();
    assert_eq!(capture.frame.media_time.as_nanos(), 15_000_033_300);
}

#[test]
fn cancel_releases_the_frame_and_yields_nothing() {
    let frame = frame_at(15, 100, 100);
    let image = Rc::clone(&frame.image);
    let mut picker = RegionPicker::open(frame, preview(0, 0, 100, 100));
    drag(&mut picker, at(1, 1), at(50, 50));

    picker.cancel();

    assert_eq!(Rc::strong_count(&image), 1);
    assert_eq!(*image, vec![15; 16]);
}

#[test]
fn every_drag_direction_selects_the_same_region() {
    let corners = [
        (at(10, 20), at(29, 49)),
        (at(29, 49), at(10, 20)),
        (at(29, 20), at(10, 49)),
        (at(10, 49), at(29, 20)),
    ];
    for (from, to) in corners {
        let region = select((100, 100), preview(0, 0, 100, 100), from, to);
        assert_eq!(region, rect(10, 20, 20, 30));
    }
}

#[test]
fn letterboxed_preview_is_offset_and_clamped_to_the_source() {
    // 1920x1080 shown at half size inside a 1000x700 client area.
    let shown = preview(20, 80, 960, 540);
    let source = (1920, 1080);
    assert_eq!(select(source, shown, at(20, 80), at(29, 89)), rect(0, 0, 20, 20));
    assert_eq!(select(source, shown, at(0, 0), at(999, 699)), rect(0, 0, 1920, 1080));
    assert_eq!(select(source, shown, at(0, 0), at(900, 70)), None);
}

#[test]
fn preview_on_a_monitor_left_of_the_primary_uses_negative_coordinates() {
    let region = select((1920, 1080), preview(-1920, -100, 1920, 1080), at(-1920, -100), at(-1821, -51));
    assert_eq!(region, rect(0, 0, 100, 50));
}

#[test]
fn last_preview_pixel_reaches_the_last_source_pixel() {
    let region = select((1920, 1080), preview(0, 0, 1920, 1080), at(0, 0), at(1919, 1079));
    assert_eq!(region, rect(0, 0, 1920, 1080));
}

#[test]
fn fractional_scaling_includes_every_touched_source_pixel() {
    // 3 preview pixels show 10 source pixels, then the reverse.
    assert_eq!(select((10, 10), preview(0, 0, 3, 3), at(1, 1), at(2, 2)), rect(3, 3, 7, 7));
    assert_eq!(select((3, 3), preview(0, 0, 10, 10), at(0, 0), at(3, 3)), rect(0, 0, 2, 2));
}

#[test]
fn extreme_coordinates_do_not_overflow() {
    let max = u32::MAX;
    let shown = preview(i32::MIN, i32::MIN, max, max);
    let region = select((max, max), shown, at(i32::MIN, i32::MIN), at(i32::MAX, i32::MAX));
    assert_eq!(region, rect(0, 0, max, max));
}

#[test]
fn confirm_without_a_rectangle_returns_a_usable_picker() {
    let mut picker = RegionPicker::open(frame_at(15, 100, 100), preview(0, 0, 100, 100));
    for to in [at(10, 10), at(50, 10), at(10, 50)] {
        drag(&mut picker, at(10, 10), to);
        let (returned, error) = picker.confirm().unwrap_err();
        assert_eq!(error, ConfirmError::NoSelection);
        picker = returned;
    }

    drag(&mut picker, at(10, 10), at(19, 19));
    let capture = picker.confirm().unwrap();
    assert_eq!(Some(capture.region), rect(10, 10, 10, 10));
    assert_eq!(capture.frame.media_time, Duration::from_secs(15));
}

#[test]
fn confirm_waits_for_the_drag_to_finish() {
    let mut picker = RegionPicker::open(frame_at(15, 100, 100), preview(0, 0, 100, 100));
    picker.pointer_down(at(10, 10));
    picker.pointer_move(at(19, 19));
    assert_eq!(picker.selection(), rect(10, 10, 10, 10));

    let (mut picker, error) = picker.confirm().unwrap_err();
    assert_eq!(error, ConfirmError::DragInProgress);

    picker.pointer_up(at(29, 29));
    assert_eq!(Some(picker.confirm().unwrap().region), rect(10, 10, 20, 20));
}

#[test]
fn pointer_events_without_a_button_press_do_not_change_the_selection() {
    let mut picker = RegionPicker::open(frame_at(15, 100, 100), preview(0, 0, 100, 100));
    picker.pointer_move(at(5, 5));
    picker.pointer_up(at(50, 50));
    assert_eq!(picker.selection(), None);

    drag(&mut picker, at(10, 10), at(19, 19));
    picker.pointer_move(at(90, 90));
    picker.pointer_up(at(95, 95));
    assert_eq!(picker.selection(), rect(10, 10, 10, 10));
}

#[test]
fn a_click_clears_the_previous_selection() {
    let mut picker = RegionPicker::open(frame_at(15, 100, 100), preview(0, 0, 100, 100));
    drag(&mut picker, at(10, 10), at(19, 19));
    drag(&mut picker, at(40, 40), at(40, 40));
    assert_eq!(picker.selection(), None);
}

#[test]
fn empty_sizes_are_rejected() {
    assert_eq!(Size::new(0, 10), None);
    assert_eq!(Size::new(10, 0), None);
}
