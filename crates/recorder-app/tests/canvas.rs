use std::time::Duration;

use recorder_app::canvas::{
    Brush, CanvasKey, PALETTE, PALETTE_ORIGIN, PaletteItem, ToolKind, canvas_key, close_hit, close_tooltip,
    palette_hit, palette_items, render_palette,
};
use recorder_app::config::Config;
use recorder_app::pixels::{
    canvas_window_damage, compose_canvas_region, compose_canvas_window, compose_picker_window, update_picker_window,
};
use recorder_app::picker::{PickerEvent, PickerSession, PickerStep};
use recorder_interaction::{ComposedFrame, FramePoint, Mark, PixelRect, PreviewPoint, PreviewRect, RgbaLayer, Size, Tool, render_marks};

#[test]
fn canvas_keys_select_tools_colours_and_undo() {
    assert_eq!(canvas_key(u32::from(b'P'), false), Some(CanvasKey::Tool(ToolKind::Pen)));
    assert_eq!(canvas_key(u32::from(b'A'), false), Some(CanvasKey::Tool(ToolKind::Arrow)));
    assert_eq!(canvas_key(u32::from(b'E'), false), Some(CanvasKey::Tool(ToolKind::Eraser)));
    assert_eq!(canvas_key(u32::from(b'1'), false), Some(CanvasKey::Color(0)));
    assert_eq!(canvas_key(u32::from(b'6'), false), Some(CanvasKey::Color(5)));
    assert_eq!(canvas_key(0x61, false), Some(CanvasKey::Color(0)), "numpad 1");
    assert_eq!(canvas_key(u32::from(b'7'), false), None);
    assert_eq!(canvas_key(u32::from(b'Z'), true), Some(CanvasKey::Undo));
    assert_eq!(canvas_key(u32::from(b'Z'), false), None);
    assert_eq!(canvas_key(u32::from(b'P'), true), None);
}

#[test]
fn brush_applies_keys_and_builds_tools() {
    let mut brush = Brush::default();
    assert_eq!(brush.tool(), Tool::Pen { color: PALETTE[0], width: 4 });
    brush.apply(CanvasKey::Color(3));
    brush.apply(CanvasKey::Tool(ToolKind::Arrow));
    assert_eq!(brush.tool(), Tool::Arrow { color: PALETTE[3], width: 4 });
    brush.apply(CanvasKey::Tool(ToolKind::Eraser));
    assert_eq!(brush.tool(), Tool::Eraser { width: 24 });
}

#[test]
fn palette_offers_three_tools_six_colours_and_undo() {
    let tips = [
        "Draw freehand (P)", "Draw an arrow (A)", "Erase marks (E)",
        "Select ink color (1)", "Select ink color (2)", "Select ink color (3)", "Select ink color (4)",
        "Select ink color (5)", "Select ink color (6)", "Undo the last mark (Ctrl+Z)",
    ];
    assert_eq!(palette_items().count(), tips.len());
    assert_eq!(palette_items().next().unwrap().0, PaletteItem::Tool(ToolKind::Pen));
    assert_eq!(palette_items().last().unwrap().0, PaletteItem::Undo);
    for ((item, rect), tip) in palette_items().zip(tips) {
        let centre = (rect.x + rect.width / 2, rect.y + rect.height / 2);
        assert_eq!(palette_hit(centre.0 as i32, centre.1 as i32), Some(item));
        assert_eq!(item.tooltip(), tip);
    }
    assert_eq!(palette_hit(1000, 1000), None);
}

#[test]
fn drawing_palette_has_a_visible_distinct_close_action_and_the_freeze_binding() {
    let (x, y) = PALETTE_ORIGIN;
    assert!(close_hit(x as i32 + 20, y as i32 + 20));
    assert!(!close_hit(x as i32 - 1, y as i32 + 20));
    assert!(!close_hit(x as i32 + 40, y as i32 + 20));
    assert_eq!(palette_hit(x as i32 + 20, y as i32 + 20), None);
    assert_eq!(render_palette(&Brush::default()).pixel(20, 20), Some([255, 255, 255, 255]));
    let config = Config::parse("[shortcuts]\nfreeze_canvas = \"Alt+F4\"").unwrap();
    assert_eq!(close_tooltip(&config), "Close drawing and discard marks (Alt+F4)");
}

#[test]
fn crop_composition_updates_only_the_projected_damage_including_palette_overlap() {
    let mut base = frame();
    base.size = Size::new(4, 3).unwrap();
    let screen = Size::new(9, 7).unwrap();
    let palette = RgbaLayer::from_pixels(Size::new(1, 1).unwrap(), vec![40, 100, 220, 128]).unwrap();
    let mark = Mark::Pen { color: PALETTE[0], width: 1, points: vec![FramePoint { x: 1, y: 1 }] };
    let source_damage = PixelRect { x: 1, y: 1, width: 1, height: 1 };
    let window_damage = PixelRect { x: 3, y: 3, width: 2, height: 2 };
    assert_eq!(canvas_window_damage(source_damage, base.size, screen), Some(window_damage));
    let unsampled = PixelRect { x: 1, y: 0, width: 1, height: 1 };
    assert_eq!(canvas_window_damage(unsampled, base.size, Size::new(2, 1).unwrap()), None);

    let ink = render_marks(&[mark], base.size);
    let empty = RgbaLayer::new(base.size);
    let palette_at = (4, 3);
    for image in [vec![], [29, 11, 4, 0].repeat(12)] {
        base.image = image;
        let old = compose_canvas_window(&base, &empty, &palette, palette_at, screen);
        let mut partial = old.clone();
        let stride = screen.width() as usize * 4;
        compose_canvas_region(&base, &ink, &palette, palette_at, screen, window_damage, &mut partial);
        assert_eq!(partial, compose_canvas_window(&base, &ink, &palette, palette_at, screen));
        for y in 0..screen.height() as usize {
            for x in 0..screen.width() as usize {
                let i = y * stride + x * 4;
                let expected = match (x, y) {
                    (4, 3) => &[130, 65, 135, 255],
                    (3..=4, 3..=4) => &[40, 30, 230, 255],
                    _ => &old[i..i + 4],
                };
                assert_eq!(&partial[i..i + 4], expected);
            }
        }
        compose_canvas_region(&base, &empty, &palette, palette_at, screen, window_damage, &mut partial);
        assert_eq!(partial, old);
    }
}

fn frame() -> ComposedFrame<Vec<u8>> {
    ComposedFrame { id: 1, media_time: Duration::from_secs(15), size: Size::new(200, 100).unwrap(), image: Vec::new() }
}

fn session() -> PickerSession {
    PickerSession::open(frame(), PreviewRect::new(0, 0, Size::new(200, 100).unwrap()))
}

fn at(x: i32, y: i32) -> PreviewPoint {
    PreviewPoint { x, y }
}

fn step(session: PickerSession, event: PickerEvent) -> PickerSession {
    match session.handle(event) {
        PickerStep::Open(session) => session,
        _ => panic!("picker closed on {event:?}"),
    }
}

/// A drag in progress (button still held).
fn dragging() -> PickerSession {
    let session = step(session(), PickerEvent::Down(at(10, 10)));
    step(session, PickerEvent::Move(at(30, 20)))
}

#[test]
fn picker_drag_updates_two_strips_instead_of_the_full_1080p_window() {
    let size = Size::new(1920, 1080).unwrap();
    let base = ComposedFrame { size, image: [29, 101, 173, 0].repeat(1920 * 1080), ..frame() };
    let before = Some(PixelRect { x: 100, y: 100, width: 1600, height: 800 });
    let after = Some(PixelRect { x: 100, y: 100, width: 1601, height: 800 });
    let mut backing = compose_picker_window(&base, before, size);
    // A marker in the large overlap proves the compositor didn't rewrite it.
    let overlap = (200 * 1920 + 200) * 4;
    let original: [u8; 4] = backing[overlap..overlap + 4].try_into().unwrap();
    backing[overlap..overlap + 4].copy_from_slice(&[0; 4]);
    let damage: Vec<_> = update_picker_window(&base, before, after, size, &mut backing).collect();

    assert_eq!(damage.iter().map(|r| r.width * r.height).sum::<u32>(), 1604, "pixels repainted and sent as damage");
    assert_eq!(damage.len(), 2);
    assert!(damage.contains(&PixelRect { x: 1700, y: 100, width: 1, height: 800 }));
    assert!(damage.contains(&PixelRect { x: 1702, y: 98, width: 1, height: 804 }));
    assert_eq!(backing[overlap..overlap + 4], [0; 4]);
    backing[overlap..overlap + 4].copy_from_slice(&original);
    assert!(backing == compose_picker_window(&base, after, size), "partial and full compositions differ");
}

#[test]
fn picker_damage_matches_visible_changes_through_scaled_reversals_and_empty_drags() {
    for (size, screen) in [
        (Size::new(7, 6).unwrap(), Size::new(11, 9).unwrap()),
        (Size::new(11, 9).unwrap(), Size::new(7, 6).unwrap()),
    ] {
        for has_image in [true, false] {
            let image = if has_image {
                (0..size.width() * size.height()).flat_map(|i| [29 + i as u8, 101, 173, 0]).collect()
            } else {
                vec![]
            };
            let base = ComposedFrame { size, image, ..frame() };
            let preview = PreviewRect::new(0, 0, screen);
            let session = step(PickerSession::open(base, preview), PickerEvent::Down(at(3, 3)));
            let mut backing = compose_picker_window(session.frame(), None, screen);
            let mut session = session;
            // Expand beyond an edge, repeat, reverse past the anchor, cross each
            // degenerate axis, reverse again, and release an empty rectangle.
            for event in [
                PickerEvent::Move(at(20, 20)), PickerEvent::Move(at(21, 21)),
                PickerEvent::Move(at(2, 1)), PickerEvent::Move(at(1, 3)),
                PickerEvent::Move(at(1, 4)), PickerEvent::Move(at(3, 4)),
                PickerEvent::Up(at(3, 4)),
            ] {
                let before = session.selection();
                session = step(session, event);
                let after = session.selection();
                let base = session.frame();
                let previous = backing.clone();
                let damage: Vec<_> = update_picker_window(base, before, after, screen, &mut backing).collect();
                for r in &damage {
                    assert!(r.width > 0 && r.height > 0 && r.x + r.width <= screen.width() && r.y + r.height <= screen.height());
                }
                for y in 0..screen.height() {
                    for x in 0..screen.width() {
                        let fx = x * size.width() / screen.width();
                        let fy = y * size.height() / screen.height();
                        let source = fy * size.width() + fx;
                        let inside = |r: PixelRect, grow| {
                            fx + grow >= r.x && fx < r.x + r.width + grow
                                && fy + grow >= r.y && fy < r.y + r.height + grow
                        };
                        let expected = match after {
                            Some(r) if inside(r, 0) && has_image => [29 + source as u8, 101, 173, 255],
                            Some(r) if inside(r, 0) => [0, 0, 0, 1],
                            Some(r) if inside(r, 2) => [255; 4],
                            _ if has_image => [(((29 + source) * 135 + 127) / 255) as u8, 53, 92, 255],
                            _ => [0, 0, 0, 121],
                        };
                        let i = ((y * screen.width() + x) * 4) as usize;
                        assert_eq!(backing[i..i + 4], expected, "{event:?} pixel ({x}, {y})");
                        let hits = damage.iter()
                            .filter(|r| x >= r.x && y >= r.y && x < r.x + r.width && y < r.y + r.height)
                            .count();
                        assert_eq!(hits, usize::from(previous[i..i + 4] != expected), "{event:?} damage at ({x}, {y})");
                    }
                }
            }
            assert_eq!(session.selection(), None);
        }
    }
}

#[test]
fn releasing_a_drag_captures_at_once_with_the_invocation_time() {
    let session = step(dragging(), PickerEvent::Move(at(39, 29)));
    assert_eq!(session.selection(), Some(PixelRect { x: 10, y: 10, width: 30, height: 20 }));
    let PickerStep::Confirmed(capture) = session.handle(PickerEvent::Up(at(47, 35))) else { panic!("not confirmed") };
    assert_eq!(capture.region, PixelRect { x: 10, y: 10, width: 38, height: 26 });
    assert_eq!(capture.frame, frame());
}

#[test]
fn enter_or_click_without_selection_keeps_the_picker_open() {
    let session = step(session(), PickerEvent::Enter);
    let session = step(session, PickerEvent::Down(at(5, 5)));
    let session = step(session, PickerEvent::Up(at(5, 5)));
    assert_eq!(session.selection(), None);
}

#[test]
fn escape_cancels_even_during_a_drag() {
    assert!(matches!(dragging().handle(PickerEvent::Escape), PickerStep::Cancelled));
}
