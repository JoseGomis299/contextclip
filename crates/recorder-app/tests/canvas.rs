use std::time::Duration;

use recorder_app::canvas::{Brush, CanvasKey, PALETTE, PaletteItem, ToolKind, canvas_key, palette_hit, palette_items};
use recorder_app::picker::{PickerEvent, PickerSession, PickerStep};
use recorder_interaction::{ComposedFrame, PixelRect, PreviewPoint, PreviewRect, Size, Tool};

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
    let items: Vec<_> = palette_items().map(|(item, _)| item).collect();
    assert_eq!(items.len(), 10);
    assert_eq!(items[0], PaletteItem::Tool(ToolKind::Pen));
    assert_eq!(items[9], PaletteItem::Undo);
    for (item, rect) in palette_items() {
        let centre = (rect.x + rect.width / 2, rect.y + rect.height / 2);
        assert_eq!(palette_hit(centre.0 as i32, centre.1 as i32), Some(item));
    }
    assert_eq!(palette_hit(1000, 1000), None);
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

fn dragged() -> PickerSession {
    let session = step(session(), PickerEvent::Down(at(10, 10)));
    let session = step(session, PickerEvent::Move(at(30, 20)));
    step(session, PickerEvent::Up(at(39, 29)))
}

#[test]
fn drag_then_enter_confirms_with_the_invocation_time() {
    let session = dragged();
    assert_eq!(session.selection(), Some(PixelRect { x: 10, y: 10, width: 30, height: 20 }));
    let PickerStep::Confirmed(capture) = session.handle(PickerEvent::Enter) else { panic!("not confirmed") };
    assert_eq!(capture.region, PixelRect { x: 10, y: 10, width: 30, height: 20 });
    assert_eq!(capture.frame.media_time, Duration::from_secs(15));
}

#[test]
fn click_without_drag_confirms_an_existing_selection() {
    let session = step(dragged(), PickerEvent::Down(at(100, 50)));
    assert!(matches!(session.handle(PickerEvent::Up(at(100, 50))), PickerStep::Confirmed(_)));
}

#[test]
fn enter_or_click_without_selection_keeps_the_picker_open() {
    let session = step(session(), PickerEvent::Enter);
    let session = step(session, PickerEvent::Down(at(5, 5)));
    let session = step(session, PickerEvent::Up(at(5, 5)));
    assert_eq!(session.selection(), None);
}

#[test]
fn escape_cancels_even_with_a_selection() {
    assert!(matches!(dragged().handle(PickerEvent::Escape), PickerStep::Cancelled));
}
