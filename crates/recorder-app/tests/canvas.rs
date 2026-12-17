use std::time::Duration;

use recorder_app::canvas::{
    Board, Brush, CanvasKey, PALETTE, PALETTE_ORIGIN, PaletteItem, SIZES, ToolKind, brush_ring, canvas_char, canvas_key,
    canvas_shortcut, close_hit, close_tooltip, palette_hit, palette_items, render_palette,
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
fn palette_offers_every_tool_colour_size_and_history_action_with_its_shortcut() {
    let tips = [
        "Draw freehand (P)",
        "Highlight with translucent ink (H)",
        "Draw a straight line (L) · hold Shift to snap to 45°",
        "Draw an arrow (A) · hold Shift to snap to 45°",
        "Draw a rectangle outline (R) · hold Shift for a square",
        "Draw an ellipse outline (O) · hold Shift for a circle",
        "Erase marks (E)",
        "Undo the last mark (Ctrl+Z)",
        "Redo (Ctrl+Y or Ctrl+Shift+Z)",
        "Clear all marks (Delete) · Ctrl+Z brings them back",
        "Select ink color (1)", "Select ink color (2)", "Select ink color (3)", "Select ink color (4)",
        "Select ink color (5)", "Select ink color (6)",
        "Thinner stroke ([ or -, or scroll down)",
        "Stroke size: 4 px ([ ] or the mouse wheel)",
        "Thicker stroke (] or +, or scroll up)",
    ];
    let brush = Brush::default();
    let items: Vec<_> = palette_items().collect();
    assert_eq!(items.len(), tips.len());
    let palette = render_palette(&brush).size();
    let (ox, oy) = PALETTE_ORIGIN;
    for (index, ((item, rect), tip)) in items.iter().zip(tips).enumerate() {
        let centre = (rect.x + rect.width / 2, rect.y + rect.height / 2);
        assert_eq!(palette_hit(centre.0 as i32, centre.1 as i32), Some(*item));
        assert!(!close_hit(centre.0 as i32, centre.1 as i32));
        assert_eq!(item.tooltip(&brush), tip);
        assert!(rect.width >= 24 && rect.height >= 24, "{item:?} is a usable target");
        assert!(rect.x >= ox && rect.y >= oy && rect.x + rect.width <= ox + palette.width() && rect.y + rect.height <= oy + palette.height());
        for (other, other_rect) in &items[index + 1..] {
            let apart = rect.x + rect.width <= other_rect.x || other_rect.x + other_rect.width <= rect.x
                || rect.y + rect.height <= other_rect.y || other_rect.y + other_rect.height <= rect.y;
            assert!(apart, "{item:?} overlaps {other:?}");
        }
    }
    for kind in ToolKind::ALL {
        assert!(items.iter().any(|(item, _)| *item == PaletteItem::Tool(kind)), "{kind:?} missing");
    }
    assert!(palette.width() <= 560 && palette.height() <= 90, "compact: {palette:?}");
    assert_eq!(palette_hit(1000, 1000), None);
}

#[test]
fn canvas_shortcuts_cover_every_tool_history_and_size_without_conflicts() {
    let key = |ch: u8| canvas_shortcut(u32::from(ch), false, false);
    assert_eq!(key(b'H'), Some(CanvasKey::Tool(ToolKind::Highlighter)));
    assert_eq!(key(b'L'), Some(CanvasKey::Tool(ToolKind::Line)));
    assert_eq!(key(b'R'), Some(CanvasKey::Tool(ToolKind::Rectangle)));
    assert_eq!(key(b'O'), Some(CanvasKey::Tool(ToolKind::Ellipse)));
    assert_eq!(canvas_shortcut(u32::from(b'R'), false, true), Some(CanvasKey::Tool(ToolKind::Rectangle)), "Shift+letter still picks");
    assert_eq!(canvas_shortcut(0x2E, false, false), Some(CanvasKey::Clear), "Delete");
    assert_eq!(canvas_shortcut(u32::from(b'Y'), true, false), Some(CanvasKey::Redo));
    assert_eq!(canvas_shortcut(u32::from(b'Z'), true, true), Some(CanvasKey::Redo));
    assert_eq!(canvas_shortcut(u32::from(b'Z'), true, false), Some(CanvasKey::Undo));
    assert_eq!(canvas_shortcut(u32::from(b'H'), true, false), None, "Ctrl+letter is not a tool");
    assert_eq!(canvas_shortcut(u32::from(b'Y'), false, false), None);
    // Previous bindings keep their meaning.
    for (vk, expected) in [
        (b'P', CanvasKey::Tool(ToolKind::Pen)), (b'A', CanvasKey::Tool(ToolKind::Arrow)),
        (b'E', CanvasKey::Tool(ToolKind::Eraser)), (b'1', CanvasKey::Color(0)), (b'6', CanvasKey::Color(5)),
    ] {
        assert_eq!(key(vk), Some(expected));
        assert_eq!(canvas_key(u32::from(vk), false), Some(expected));
    }
    // One distinct letter per tool, none of them a global-hotkey letter's plain press.
    let mut letters: Vec<u8> = (b'A'..=b'Z').filter(|&ch| matches!(key(ch), Some(CanvasKey::Tool(_)))).collect();
    assert_eq!(letters.len(), ToolKind::ALL.len());
    letters.dedup();
    assert_eq!(letters.len(), ToolKind::ALL.len());
    // Size keys come from the typed character, so they work on any layout.
    for ch in ['[', '-'] {
        assert_eq!(canvas_char(ch), Some(CanvasKey::Smaller));
    }
    for ch in [']', '+', '='] {
        assert_eq!(canvas_char(ch), Some(CanvasKey::Larger));
    }
    for ch in ['p', 'P', '1', '\u{1a}', ' '] {
        assert_eq!(canvas_char(ch), None, "{ch:?} is handled as a key, not a character");
    }
}

#[test]
fn brush_sizes_step_through_presets_clamp_and_stay_per_tool_family() {
    let mut brush = Brush::default();
    assert_eq!(brush.size(), 4);
    brush.apply(CanvasKey::Larger);
    assert_eq!(brush.tool(), Tool::Pen { color: PALETTE[0], width: 6 });
    for kind in [ToolKind::Line, ToolKind::Arrow, ToolKind::Rectangle, ToolKind::Ellipse] {
        brush.apply(CanvasKey::Tool(kind));
        assert_eq!(brush.size(), 6, "{kind:?} shares the stroke size");
    }
    brush.apply(CanvasKey::Tool(ToolKind::Eraser));
    assert_eq!(brush.tool(), Tool::Eraser { width: 24 });
    for _ in 0..40 {
        brush.apply(CanvasKey::Larger);
    }
    assert_eq!(brush.size(), *SIZES.last().unwrap());
    brush.apply(CanvasKey::Tool(ToolKind::Highlighter));
    assert_eq!(brush.tool(), Tool::Highlighter { color: PALETTE[0], width: 24 });
    for _ in 0..40 {
        brush.apply(CanvasKey::Smaller);
    }
    assert_eq!(brush.size(), SIZES[0]);
    assert_eq!(SIZES[0], 1);
    assert!(SIZES.windows(2).all(|pair| pair[0] < pair[1]));
    brush.apply(CanvasKey::Tool(ToolKind::Pen));
    assert_eq!(brush.size(), 6);
    // Picking a colour while erasing returns to the pen, which shows it.
    brush.apply(CanvasKey::Tool(ToolKind::Eraser));
    brush.apply(CanvasKey::Color(2));
    assert_eq!(brush.tool(), Tool::Pen { color: PALETTE[2], width: 6 });
}

#[test]
fn size_tooltip_names_the_active_tool_family_and_its_current_size() {
    let mut brush = Brush::default();
    brush.apply(CanvasKey::Tool(ToolKind::Eraser));
    assert_eq!(PaletteItem::Size.tooltip(&brush), "Eraser size: 24 px ([ ] or the mouse wheel)");
    assert_eq!(PaletteItem::Smaller.tooltip(&brush), "Smaller eraser ([ or -, or scroll down)");
    assert_eq!(PaletteItem::Larger.tooltip(&brush), "Larger eraser (] or +, or scroll up)");
    brush.apply(CanvasKey::Tool(ToolKind::Highlighter));
    brush.apply(CanvasKey::Larger);
    assert_eq!(PaletteItem::Size.tooltip(&brush), "Highlighter size: 32 px ([ ] or the mouse wheel)");
    assert_eq!(PaletteItem::Smaller.tooltip(&brush), "Thinner highlighter ([ or -, or scroll down)");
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


// --- Drawing board: brush ring, retained window damage and recording. ---

fn board_frame(width: u32, height: u32) -> ComposedFrame<Vec<u8>> {
    let size = Size::new(width, height).unwrap();
    let image = (0..width * height).flat_map(|i| [(i * 7) as u8, (i * 13) as u8, (i * 29) as u8, 0]).collect();
    ComposedFrame { id: 1, media_time: Duration::from_secs(3), size, image }
}

/// Applies a board's damage to a retained window image and checks it equals
/// a fresh composition, as the canvas window's DIB must.
struct Window {
    screen: Size,
    pixels: Vec<u8>,
}

impl Window {
    fn open(board: &mut Board, screen: Size) -> Self {
        let mut pixels = vec![0xAB; screen.width() as usize * screen.height() as usize * 4];
        for r in board.take_damage() {
            board.compose(r, &mut pixels);
        }
        let window = Self { screen, pixels };
        window.check(board);
        window
    }

    /// Repaints only the damage; returns the damaged pixel count.
    fn sync(&mut self, board: &mut Board) -> u64 {
        let damage = board.take_damage();
        let mut area = 0;
        for r in &damage {
            assert!(r.width > 0 && r.height > 0 && r.x + r.width <= self.screen.width() && r.y + r.height <= self.screen.height(), "{r:?}");
            area += u64::from(r.width) * u64::from(r.height);
            board.compose(*r, &mut self.pixels);
        }
        self.check(board);
        area
    }

    fn check(&self, board: &Board) {
        let mut fresh = vec![0; self.pixels.len()];
        board.compose(PixelRect { x: 0, y: 0, width: self.screen.width(), height: self.screen.height() }, &mut fresh);
        assert!(fresh == self.pixels, "retained window differs from a fresh composition");
    }

    fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.screen.width() + x) * 4) as usize;
        self.pixels[i..i + 4].try_into().unwrap()
    }
}

#[test]
fn ring_outlines_exactly_the_pixels_a_dot_paints() {
    let frame = Size::new(120, 90).unwrap();
    for (screen, width) in [(frame, 1), (frame, 4), (frame, 9), (frame, 24), (Size::new(240, 180).unwrap(), 5)] {
        let center = FramePoint { x: 60, y: 45 };
        let dot = render_marks(&[Mark::Pen { color: PALETTE[3], width, points: vec![center] }], frame);
        let ring = brush_ring(center, width, Some(PALETTE[3]), frame, screen).unwrap();
        let (rx, ry) = ring.origin;
        let painted = |x: i64, y: i64| {
            (0..i64::from(screen.width())).contains(&x) && (0..i64::from(screen.height())).contains(&y) && {
                let fx = x as u64 * u64::from(frame.width()) / u64::from(screen.width());
                let fy = y as u64 * u64::from(frame.height()) / u64::from(screen.height());
                dot.pixel(fx as u32, fy as u32).unwrap()[3] == 255
            }
        };
        let mut edges = 0;
        for y in 0..i64::from(screen.height()) {
            for x in 0..i64::from(screen.width()) {
                let local = (x - i64::from(rx), y - i64::from(ry));
                let shown = u32::try_from(local.0).ok().zip(u32::try_from(local.1).ok())
                    .and_then(|(lx, ly)| ring.layer.pixel(lx, ly)).unwrap_or([0; 4]);
                let neighbours = [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)];
                let edge = painted(x, y) && neighbours.iter().any(|&(nx, ny)| !painted(nx, ny));
                let halo = !painted(x, y) && neighbours.iter().any(|&(nx, ny)| painted(nx, ny));
                let expected = if edge {
                    edges += 1;
                    [PALETTE[3].r, PALETTE[3].g, PALETTE[3].b, 255]
                } else if halo {
                    [255, 255, 255, 200]
                } else {
                    [0; 4]
                };
                assert_eq!(shown, expected, "width {width} screen {screen:?} at {x},{y}");
            }
        }
        assert!(edges > 0);
    }
    // The eraser ring is white on a dark halo; light ink gets a dark halo too.
    let center = FramePoint { x: 10, y: 10 };
    let eraser = brush_ring(center, 6, None, frame, frame).unwrap();
    let yellow = brush_ring(center, 6, Some(PALETTE[1]), frame, frame).unwrap();
    let (x, y) = (13 - eraser.origin.0, 10 - eraser.origin.1);
    assert_eq!(eraser.layer.pixel(x, y), Some([255, 255, 255, 255]));
    assert_eq!(eraser.layer.pixel(x + 1, y), Some([0, 0, 0, 160]));
    assert_eq!(yellow.layer.pixel(x + 1, y), Some([0, 0, 0, 160]));
}

#[test]
fn ring_follows_the_pointer_and_size_but_never_reaches_the_recording() {
    let screen = Size::new(320, 200).unwrap();
    let mut board = Board::new(board_frame(320, 200), screen);
    let mut window = Window::open(&mut board, screen);
    assert!(board.ring().is_none());
    board.hover(Some(PreviewPoint { x: 200, y: 150 }));
    let first = board.ring().unwrap().clone();
    assert_eq!(first, brush_ring(FramePoint { x: 200, y: 150 }, 4, Some(PALETTE[0]), board.canvas().base().size, screen).unwrap());
    let area = window.sync(&mut board);
    assert!(area <= 2 * u64::from(first.rect().width * first.rect().height), "only the ring is repainted: {area}");
    assert_eq!(window.pixel(202, 150), [PALETTE[0].b, PALETTE[0].g, PALETTE[0].r, 255], "edge pixel in BGRA");

    board.hover(Some(PreviewPoint { x: 210, y: 150 }));
    assert_eq!(board.ring().unwrap().origin, (first.origin.0 + 10, first.origin.1));
    window.sync(&mut board);
    board.wheel(120);
    assert_eq!(board.brush().size(), 6);
    assert_eq!(board.ring().unwrap(), &brush_ring(FramePoint { x: 210, y: 150 }, 6, Some(PALETTE[0]), board.canvas().base().size, screen).unwrap());
    window.sync(&mut board);
    board.key(CanvasKey::Tool(ToolKind::Eraser));
    assert_eq!(board.ring().unwrap(), &brush_ring(FramePoint { x: 210, y: 150 }, 24, None, board.canvas().base().size, screen).unwrap());
    window.sync(&mut board);

    // Over the palette the ring hides and the tooltip explains the control.
    let (item, rect) = palette_items().find(|(item, _)| *item == PaletteItem::Redo).unwrap();
    board.hover(Some(PreviewPoint { x: (rect.x + 5) as i32, y: (rect.y + 5) as i32 }));
    assert!(board.ring().is_none());
    assert_eq!(board.tooltip(&Config::default()), Some(item.tooltip(board.brush())));
    window.sync(&mut board);
    board.hover(Some(PreviewPoint { x: PALETTE_ORIGIN.0 as i32 + 20, y: PALETTE_ORIGIN.1 as i32 + 20 }));
    assert_eq!(board.tooltip(&Config::default()), Some(close_tooltip(&Config::default())));
    board.hover(None);
    assert!(board.ring().is_none() && board.tooltip(&Config::default()).is_none());
    window.sync(&mut board);

    // Nothing drawn: the ring alone never produces a recording update.
    assert_eq!(board.take_recording_update(), None);
    board.key(CanvasKey::Tool(ToolKind::Pen));
    board.begin(PreviewPoint { x: 100, y: 100 }, false);
    board.drag(PreviewPoint { x: 140, y: 120 }, false);
    board.release(Some(PreviewPoint { x: 140, y: 120 }), false);
    assert!(board.ring().is_some());
    window.sync(&mut board);
    let recorded = board.take_recording_update().unwrap().unwrap();
    assert_eq!(&recorded, board.canvas().layer());
    assert_eq!(recorded, render_marks(board.canvas().marks(), board.canvas().base().size), "marks only, no ring");
    assert_eq!(board.take_recording_update(), None, "drained");
}

#[test]
fn wheel_steps_accumulate_partial_notches() {
    let screen = Size::new(64, 48).unwrap();
    let mut board = Board::new(board_frame(64, 48), screen);
    board.wheel(60);
    assert_eq!(board.brush().size(), 4);
    board.wheel(60);
    assert_eq!(board.brush().size(), 6);
    board.wheel(-240);
    assert_eq!(board.brush().size(), 3);
    board.wheel(-1200);
    assert_eq!(board.brush().size(), 1);
}

#[test]
fn board_damage_keeps_the_retained_window_exact_through_every_tool_and_action() {
    for screen in [Size::new(160, 120).unwrap(), Size::new(240, 150).unwrap()] {
        let mut board = Board::new(board_frame(160, 120), screen);
        let mut window = Window::open(&mut board, screen);
        let at = |x, y| PreviewPoint { x, y };
        for (kind, shift) in [
            (ToolKind::Pen, false), (ToolKind::Highlighter, false), (ToolKind::Line, true), (ToolKind::Arrow, false),
            (ToolKind::Rectangle, true), (ToolKind::Ellipse, false), (ToolKind::Eraser, false),
        ] {
            board.key(CanvasKey::Tool(kind));
            window.sync(&mut board);
            board.hover(Some(at(30, 100)));
            window.sync(&mut board);
            board.begin(at(30, 100), shift);
            window.sync(&mut board);
            for point in [at(90, 110), at(140, 60), at(-20, 300)] {
                board.drag(point, shift);
                window.sync(&mut board);
            }
            board.set_shift(!shift);
            window.sync(&mut board);
            board.release(Some(at(120, 70)), shift);
            window.sync(&mut board);
            board.key(CanvasKey::Larger);
            window.sync(&mut board);
        }
        for key in [CanvasKey::Undo, CanvasKey::Undo, CanvasKey::Redo, CanvasKey::Clear, CanvasKey::Undo, CanvasKey::Color(4)] {
            board.key(key);
            window.sync(&mut board);
        }
        for (item, rect) in palette_items() {
            board.hover(Some(at((rect.x + 3) as i32, (rect.y + 3) as i32)));
            window.sync(&mut board);
            board.press_item(item);
            window.sync(&mut board);
        }
        assert_eq!(board.canvas().layer(), &render_marks(board.canvas().marks(), board.canvas().base().size));
    }
}

#[test]
fn history_actions_report_when_the_recording_must_update_now() {
    let screen = Size::new(100, 80).unwrap();
    let mut board = Board::new(board_frame(100, 80), screen);
    assert!(!board.key(CanvasKey::Undo), "nothing to undo");
    assert!(!board.key(CanvasKey::Clear), "nothing to clear");
    board.begin(PreviewPoint { x: 50, y: 50 }, false);
    board.release(Some(PreviewPoint { x: 60, y: 50 }), false);
    assert!(board.take_recording_update().unwrap().is_some());
    assert!(board.key(CanvasKey::Clear));
    assert_eq!(board.take_recording_update(), Some(None), "a cleared canvas records no ink");
    assert!(board.press_item(PaletteItem::Undo));
    assert!(board.take_recording_update().unwrap().is_some());
    assert!(board.press_item(PaletteItem::Redo));
    assert_eq!(board.take_recording_update(), Some(None));
    assert!(!board.key(CanvasKey::Redo), "nothing left to redo");
    assert!(!board.key(CanvasKey::Larger));
    assert!(!board.press_item(PaletteItem::Size));
}

#[test]
fn shift_pressed_mid_drag_squares_the_rectangle_through_the_board() {
    let screen = Size::new(200, 100).unwrap();
    let mut board = Board::new(board_frame(200, 100), screen);
    board.key(CanvasKey::Tool(ToolKind::Rectangle));
    board.begin(PreviewPoint { x: 20, y: 20 }, false);
    board.drag(PreviewPoint { x: 60, y: 30 }, false);
    board.set_shift(true);
    assert_eq!(board.canvas().marks(), [Mark::Rectangle { color: PALETTE[0], width: 4, from: FramePoint { x: 20, y: 20 }, to: FramePoint { x: 60, y: 60 } }]);
    board.set_shift(false);
    board.release(Some(PreviewPoint { x: 60, y: 30 }), false);
    assert_eq!(board.canvas().marks(), [Mark::Rectangle { color: PALETTE[0], width: 4, from: FramePoint { x: 20, y: 20 }, to: FramePoint { x: 60, y: 30 } }]);
}

#[test]
fn a_short_move_after_a_long_stroke_repaints_a_small_window_area_at_1080p() {
    let screen = Size::new(1920, 1080).unwrap();
    let mut board = Board::new(board_frame(1920, 1080), screen);
    board.take_damage();
    board.begin(PreviewPoint { x: 100, y: 500 }, false);
    for x in 101..1500 {
        board.drag(PreviewPoint { x, y: 500 }, false);
    }
    board.take_damage();
    board.drag(PreviewPoint { x: 1502, y: 501 }, false);
    let area: u32 = board.take_damage().iter().map(|r| r.width * r.height).sum();
    assert!(area < 400, "{area} pixels repainted for a 2-pixel move");
    board.key(CanvasKey::Tool(ToolKind::Ellipse));
    board.release(None, false);
    board.begin(PreviewPoint { x: 100, y: 100 }, false);
    board.drag(PreviewPoint { x: 1800, y: 1000 }, false);
    board.take_damage();
    board.drag(PreviewPoint { x: 1790, y: 990 }, false);
    let area: u64 = board.take_damage().iter().map(|r| u64::from(r.width) * u64::from(r.height)).sum();
    assert!(area < 1920 * 1080 / 4, "{area} pixels repainted for a large ellipse move");
}

#[test]
#[ignore = "micro-benchmark"]
fn bench_board_moves_with_composition_at_1080p() {
    use std::hint::black_box;
    use std::time::Instant;

    let screen = Size::new(1920, 1080).unwrap();
    for (name, kind, start, tips, moves) in [
        ("short pen", ToolKind::Pen, (300, 300), [(300, 300), (303, 302)], 20_000),
        ("hover ring 24 px eraser", ToolKind::Eraser, (300, 300), [(300, 300), (303, 302)], 20_000),
        ("long diagonal arrow", ToolKind::Arrow, (20, 20), [(1900, 1060), (1890, 1040)], 200),
        ("large rectangle", ToolKind::Rectangle, (100, 100), [(1800, 1000), (1790, 990)], 200),
        ("large ellipse", ToolKind::Ellipse, (100, 100), [(1800, 1000), (1790, 990)], 200),
    ] {
        let mut board = Board::new(board_frame(1920, 1080), screen);
        let mut out = vec![0; 1920 * 1080 * 4];
        board.key(CanvasKey::Tool(kind));
        let at = |(x, y): (i32, i32)| PreviewPoint { x, y };
        let hovering = name.starts_with("hover");
        if !hovering {
            board.begin(at(start), false);
        }
        let mut samples = [Duration::ZERO; 5];
        for sample in &mut samples {
            for r in board.take_damage() {
                board.compose(r, &mut out);
            }
            let started = Instant::now();
            for i in 0..moves {
                let point = at(tips[i % 2]);
                if hovering { board.hover(Some(point)) } else { board.drag(point, false) }
                for r in black_box(board.take_damage()) {
                    board.compose(r, &mut out);
                }
            }
            *sample = started.elapsed() / moves as u32;
        }
        samples.sort_unstable();
        println!("1080p board {name}: {:?}/move incl. composition (median of 5 x {moves})", samples[2]);
        black_box(&out);
    }
}
