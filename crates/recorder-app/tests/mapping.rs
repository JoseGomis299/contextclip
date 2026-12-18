use recorder_app::mapping::{SourceMapping, choose_window_bounds};
use recorder_app::sources::ScreenRect;
use recorder_interaction::{FramePoint, Size};

fn at(x: u32, y: u32) -> Option<FramePoint> {
    Some(FramePoint { x, y })
}

#[test]
fn a_window_on_a_monitor_left_of_the_primary_maps_from_its_own_origin() {
    let bounds = ScreenRect { x: -1500, y: 100, width: 1200, height: 800 };
    let mapping = SourceMapping::new(bounds, Size::new(1200, 800).unwrap());
    assert_eq!(mapping.to_frame(-1500, 100), at(0, 0));
    assert_eq!(mapping.to_frame(-301, 899), at(1199, 799));
    assert_eq!(mapping.to_frame(-1000, 500), at(500, 400));
    // Outside the window: nothing reaches the video.
    assert_eq!(mapping.to_frame(-1501, 100), None);
    assert_eq!(mapping.to_frame(-300, 100), None);
    assert_eq!(mapping.to_frame(0, 0), None);
    // Overlay windows sit on the source, so their pixels are relative to it.
    assert_eq!(mapping.to_window(-1000, 500), Some((500, 400)));
    assert_eq!(mapping.window_size(), Size::new(1200, 800).unwrap());
}

#[test]
fn a_secondary_monitor_with_a_scaled_frame_maps_proportionally() {
    let bounds = ScreenRect { x: 2560, y: -200, width: 1920, height: 1080 };
    let mapping = SourceMapping::new(bounds, Size::new(960, 540).unwrap());
    assert_eq!(mapping.to_frame(2560, -200), at(0, 0));
    assert_eq!(mapping.to_frame(2562, -198), at(1, 1));
    assert_eq!(mapping.to_frame(2560 + 1919, -200 + 1079), at(959, 539));
    assert_eq!(mapping.to_frame(100, 100), None, "a point on the primary monitor is not in this source");
}

#[test]
fn window_bounds_prefer_the_candidate_matching_the_captured_frame() {
    let visible = ScreenRect { x: 107, y: 100, width: 1186, height: 793 };
    let with_borders = ScreenRect { x: 100, y: 100, width: 1200, height: 800 };
    let frame = |w, h| Size::new(w, h).unwrap();
    assert_eq!(choose_window_bounds(frame(1200, 800), &[visible, with_borders]), Some(with_borders));
    assert_eq!(choose_window_bounds(frame(1186, 793), &[visible, with_borders]), Some(visible));
    // No exact match (e.g. resized since): the first, visible bounds.
    assert_eq!(choose_window_bounds(frame(640, 480), &[visible, with_borders]), Some(visible));
    assert_eq!(choose_window_bounds(frame(640, 480), &[]), None);
}
