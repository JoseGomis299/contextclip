use std::time::Duration;

use recorder_app::canvas::{
    Board, BoardAction, Brush, CanvasKey, PALETTE, SIZES, ToolKind, brush_ring, canvas_char, canvas_key,
    canvas_shortcut,
};
use recorder_app::canvas_controls::{PaletteItem, PanelGrid, PanelPress, RgbChannel};
use recorder_app::config::Config;
use recorder_app::pixels::{
    canvas_window_damage, compose_canvas_region, compose_canvas_window, compose_picker_window, update_picker_window,
};
use recorder_app::picker::{PickerEvent, PickerSession, PickerStep};
use recorder_app::sources::ScreenRect;
use recorder_app::toolbar::{DockEdge, Orientation, ToolbarItem, ToolbarPlacement, ToolbarState};
use recorder_interaction::{Color, ComposedFrame, FramePoint, Mark, PixelRect, PreviewPoint, PreviewRect, RgbaLayer, Size, Tool, render_marks};

fn panel_area() -> ScreenRect {
    ScreenRect { x: 0, y: 0, width: 800, height: 600 }
}

fn panel_items(board: &Board, grid: PanelGrid) -> Vec<PaletteItem> {
    grid.items(board.panel()).map(|(item, _)| item).collect()
}

#[test]
fn drawing_escape_dismisses_one_dropdown_then_requests_the_same_close_as_x() {
    assert_eq!(canvas_shortcut(0x1B, false, false), Some(CanvasKey::Escape));
    assert_eq!(canvas_shortcut(0x1B, true, false), None);
    let frame = board_frame(200, 150);
    let mut board = Board::new(frame.clone(), frame.size);
    board.begin(at(40, 50), false);
    board.release(None, false);
    let before = board.take_recording_update().unwrap().unwrap();
    let grid = PanelGrid::new(panel_area());
    for trigger in [PaletteItem::Brush, PaletteItem::Size, PaletteItem::Ink, PaletteItem::Shapes] {
        assert_eq!(board.press_item(trigger), BoardAction::Keep);
        assert!(panel_items(&board, grid).ends_with(trigger.options()));
        assert_eq!(board.escape(), BoardAction::Keep);
        assert!(!panel_items(&board, grid).ends_with(trigger.options()));
        assert_eq!(board.canvas().layer(), &before);
        assert_eq!(board.take_recording_update(), None, "Escape did not enqueue a new frame layer");
    }
    assert_eq!(board.escape(), BoardAction::Close);
    assert_eq!(board.press_item(PaletteItem::Close), BoardAction::Close);
    assert_eq!(board.take_recording_update(), None);
}

#[test]
fn drawing_panel_selects_each_brush_shape_and_color_through_its_dropdown() {
    use PaletteItem::*;
    let frame = board_frame(320, 200);
    let mut board = Board::new(frame.clone(), frame.size);
    let grid = PanelGrid::new(panel_area());
    let primary = [Brush, Size, Ink, Shapes, Tool(ToolKind::Eraser), Undo, Redo, Clear, Close];
    assert_eq!(panel_items(&board, grid), primary);
    assert_eq!(board.press_item(Tool(ToolKind::Highlighter)), BoardAction::Keep);
    assert_eq!(board.brush().kind(), ToolKind::Pen, "hidden tool cannot be activated");
    for (trigger, options) in [
        (Brush, vec![Tool(ToolKind::Pen), Tool(ToolKind::Highlighter)]),
        (Shapes, vec![Tool(ToolKind::Line), Tool(ToolKind::Arrow), Tool(ToolKind::Rectangle), Tool(ToolKind::Ellipse)]),
        (Ink, (0..PALETTE.len()).map(Color).collect()),
    ] {
        for option in &options {
            assert_eq!(board.press_item(trigger), BoardAction::Keep);
            let mut shown = [primary.as_slice(), options.as_slice()].concat();
            if trigger == Ink { shown.push(CustomInk); }
            assert_eq!(panel_items(&board, grid), shown);
            let (_, rect) = grid.items(board.panel()).find(|(item, _)| item == option).unwrap();
            let chosen = grid.hit(board.panel(), at(rect.x as i32 + 3, rect.y as i32 + 3)).unwrap();
            assert_eq!(chosen, *option);
            assert_eq!(board.press_item(chosen), BoardAction::Keep);
            assert_eq!(panel_items(&board, grid), primary);
            match chosen {
                Tool(kind) => assert_eq!(board.brush().kind(), kind),
                Color(i) => assert_eq!(board.brush().ink(), Some(PALETTE[i])),
                _ => unreachable!(),
            }
            assert_eq!(board.take_recording_update(), None);
        }
    }
    assert_eq!(board.press_item(Tool(ToolKind::Eraser)), BoardAction::Keep);
    assert_eq!(board.brush().kind(), ToolKind::Eraser);
    assert_eq!(board.press_item(Size), BoardAction::Keep);
    assert_eq!(board.press_item(Larger), BoardAction::Keep);
    assert_eq!(board.brush().size(), 32);
    assert_eq!(board.press_item(Smaller), BoardAction::Keep);
    assert_eq!(board.brush().size(), 24);
    assert_eq!(panel_items(&board, grid), [primary.as_slice(), &[Smaller, Larger]].concat());
    assert_eq!(board.take_recording_update(), None);
    assert!(board.canvas().marks().is_empty());
}

#[test]
fn drawing_custom_color_can_be_selected_in_the_color_dropdown() {
    let frame = board_frame(320, 200);
    let mut board = Board::new(frame.clone(), frame.size);
    let grid = PanelGrid::new(panel_area());
    let config = Config::default();
    board.press_item(PaletteItem::Ink);
    let custom = panel_items(&board, grid).into_iter()
        .find(|item| item.tooltip(board.brush(), &config) == "Choose a custom color")
        .expect("the color dropdown offers a custom color control alongside the presets");
    let rect_for = |board: &Board, item| grid.items(board.panel()).find(|(found, _)| *found == item).unwrap().1;
    let click = |board: &mut Board, item, right| {
        let r = rect_for(board, item);
        let x = if right { r.x + r.width - 1 } else { r.x };
        let press = grid.press(board.panel(), at(x as i32, (r.y + r.height / 2) as i32)).unwrap();
        assert_eq!(board.press_panel(press), BoardAction::Keep);
    };
    assert_eq!(board.press_panel(PanelPress::Channel(RgbChannel::Red, 100)), BoardAction::Keep);
    assert_eq!(board.brush().ink(), Some(PALETTE[0]), "a hidden channel cannot edit the color");
    assert!(!board.step_channel(1));
    click(&mut board, custom, false);
    let tips: Vec<_> = panel_items(&board, grid).into_iter()
        .map(|item| item.tooltip(board.brush(), &config)).collect();
    for channel in ["Red:", "Green:", "Blue:"] {
        assert!(tips.iter().any(|tip| tip.starts_with(channel)), "missing {channel} control");
    }
    click(&mut board, PaletteItem::Channel(RgbChannel::Red), false);
    assert!(board.step_channel(-1));
    assert_eq!(board.brush().ink().unwrap().r, 0, "red clamps at zero");
    assert!(board.step_channel(1));
    click(&mut board, PaletteItem::Channel(RgbChannel::Green), true);
    assert!(board.step_channel(1));
    assert_eq!(board.brush().ink().unwrap().g, 255, "green clamps at 255");
    assert!(board.step_channel(-1));
    board.focus_control(false);
    assert!(board.step_channel(1));
    let expected = Color { r: 1, g: 254, b: 41 };
    assert_eq!(board.brush().ink(), Some(expected));
    assert_eq!(board.panel().tooltip(&config).as_deref(), Some("Blue: 41 · click the slider or use Left/Right"));
    let r = rect_for(&board, PaletteItem::Ink);
    let active = grid.render(board.panel()).pixel(r.x + r.width / 2, r.y + r.height / 2);
    assert_eq!(active, Some([expected.r, expected.g, expected.b, 255]));
    assert_eq!(board.take_recording_update(), None);
    assert!(board.canvas().marks().is_empty());

    assert_eq!(board.escape(), BoardAction::Keep);
    assert!(!board.step_channel(1));
    assert_eq!(board.activate_control(), BoardAction::Keep, "Escape restores focus to the color trigger");
    board.focus_control(true);
    assert_eq!(board.activate_control(), BoardAction::Keep, "the custom control opens by keyboard as well");
    assert!(panel_items(&board, grid).contains(&PaletteItem::Channel(RgbChannel::Red)));
    assert_eq!(board.brush().ink(), Some(expected));
    assert_eq!(board.escape(), BoardAction::Keep);
    assert_eq!(board.escape(), BoardAction::Close);

    board.begin(at(40, 50), false);
    board.release(None, false);
    let recorded = board.take_recording_update().unwrap().unwrap();
    assert_eq!(recorded.pixel(40, 50), active, "the active swatch and recorded mark use identical RGB");
    assert!(!board.key(canvas_shortcut(u32::from(b'4'), false, false).unwrap()));
    assert_eq!(board.brush().ink(), Some(PALETTE[3]));
    assert_eq!(board.take_recording_update(), None, "changing colors doesn't recolor an existing mark");
    assert_eq!(board.canvas().layer().pixel(40, 50), active);
}

#[test]
fn drawing_custom_color_preserves_preset_positions_and_key_bindings() {
    let frame = board_frame(320, 200);
    let mut board = Board::new(frame.clone(), frame.size);
    board.press_item(PaletteItem::Ink);
    for (area, x, y, step, button) in [
        (panel_area(), 81, 42, 39, 36),
        (ScreenRect { width: 324, ..panel_area() }, 81, 81, 39, 36),
        (ScreenRect { width: 640, height: 360, ..panel_area() }, 54, 28, 26, 24),
    ] {
        let grid = PanelGrid::new(area);
        let bounds = grid.bounds(area, None, board.panel());
        assert_eq!(bounds.height, y + button + (step - button), "custom entry needs no extra row here");
        for (i, color) in PALETTE.into_iter().enumerate() {
            let item = PaletteItem::Color(i);
            let (_, rect) = grid.items(board.panel()).find(|(found, _)| *found == item).unwrap();
            assert_eq!(rect, PixelRect { x: x + i as u32 * step, y, width: button, height: button });
            assert_eq!(grid.hit(board.panel(), at(rect.x as i32, rect.y as i32)), Some(item));
            for key in [u32::from(b'1') + i as u32, 0x61 + i as u32] {
                assert!(!board.key(canvas_shortcut(key, false, false).unwrap()));
                assert_eq!(board.brush().ink(), Some(color));
                assert_eq!(board.take_recording_update(), None);
            }
        }
    }
}

#[test]
fn drawing_panel_visual_identity_distinguishes_focus_and_selection() {
    let frame = board_frame(320, 200);
    let mut board = Board::new(frame.clone(), frame.size);
    let grid = PanelGrid::new(panel_area());
    let (brush, rect) = grid.items(board.panel()).next().unwrap();
    assert_eq!(brush, PaletteItem::Brush);
    let unfocused = grid.render(board.panel()).pixel(rect.x, rect.y);
    board.focus_control(false);
    let focused = grid.render(board.panel()).pixel(rect.x, rect.y);
    assert_ne!(unfocused, focused);
    assert_eq!(unfocused, Some([149, 184, 229, 255]), "selected brush outline");
    assert_eq!(focused, Some([195, 215, 243, 255]), "focus takes precedence over selection");
    let compact = PanelGrid::new(ScreenRect { width: 640, height: 360, ..panel_area() });
    let (_, compact_brush) = compact.items(board.panel()).next().unwrap();
    assert_eq!(compact.render(board.panel()).pixel(compact_brush.x, compact_brush.y), focused);
    let picture = grid.render(board.panel());
    assert_eq!(picture.pixel(0, 0), Some([75, 78, 84, 255]));
    assert_eq!(picture.pixel(1, 1), Some([39, 39, 40, 255]));
    assert_eq!(picture.pixel(rect.x + 3, rect.y + 3), Some([54, 67, 82, 255]));
    board.activate_control();
    board.focus_control(false);
    board.activate_control();
    assert_eq!(board.brush().kind(), ToolKind::Highlighter);
    assert_eq!(grid.render(board.panel()).pixel(rect.x, rect.y), focused);
    board.focus_control(true);
    assert_eq!(board.activate_control(), BoardAction::Close);
    assert_eq!(board.take_recording_update(), None);
}

#[test]
fn drawing_panel_stays_below_the_pencil_and_reflows_inside_the_work_area() {
    let frame = board_frame(320, 200);
    let mut board = Board::new(frame.clone(), frame.size);
    let area = ScreenRect { x: -1100, y: -100, width: 930, height: 550 };
    let narrow = ScreenRect { width: 324, ..area };
    let vertical = ScreenRect { width: 190, ..area };
    let short = ScreenRect { width: 640, height: 360, ..area };
    for (area, placement) in [
        (area, ToolbarPlacement::Docked { edge: DockEdge::Top, offset: area.x }),
        (narrow, ToolbarPlacement::Docked { edge: DockEdge::Bottom, offset: area.x + 123 }),
        (vertical, ToolbarPlacement::Docked { edge: DockEdge::Left, offset: area.y + 250 }),
        (vertical, ToolbarPlacement::Docked { edge: DockEdge::Right, offset: area.y + 250 }),
        (short, ToolbarPlacement::Docked { edge: DockEdge::Right, offset: area.y + 250 }),
        (narrow, ToolbarPlacement::Floating { x: area.x + 80, y: area.y + 510 }),
    ] {
        let grid = PanelGrid::new(area);
        let mut toolbar = ToolbarState::new(area);
        toolbar.set_placement(placement);
        let bar = toolbar.rect(grid.toolbar_area(area));
        let (_, pencil) = toolbar.items().find(|(item, _)| *item == ToolbarItem::FreezeCanvas).unwrap();
        let pointer = |r: PixelRect| at((r.x + r.width / 2) as i32, (r.y + r.height / 2) as i32);
        let before = grid.bounds(area, Some((&toolbar, bar)), board.panel());
        for trigger in [PaletteItem::Ink, PaletteItem::CustomInk] {
            board.press_item(trigger);
            let panel = grid.bounds(area, Some((&toolbar, bar)), board.panel());
            assert_eq!((panel.x, panel.y), (before.x, before.y));
            assert!(panel.y >= bar.y + bar.height as i32);
            for r in [bar, panel] {
                assert!(r.x >= area.x && r.y >= area.y);
                assert!(r.x + r.width as i32 <= area.x + area.width as i32);
                assert!(r.y + r.height as i32 <= area.y + area.height as i32);
            }
            let items: Vec<_> = grid.items(board.panel()).collect();
            let paint = grid.render(board.panel());
            assert_eq!((paint.size().width(), paint.size().height()), (panel.width, panel.height));
            for (item, rect) in items {
                assert!(rect.width >= 24 && rect.height >= 24);
                assert!(rect.x + rect.width <= panel.width && rect.y + rect.height <= panel.height);
                assert_eq!(grid.hit(board.panel(), pointer(rect)), Some(item));
                assert_ne!(paint.pixel(rect.x, rect.y), None);
            }
            let brush = pointer(grid.items(board.panel()).next().unwrap().1);
            let penc = bar.x + pointer(pencil).x;
            if penc - brush.x >= area.x && penc - brush.x + panel.width as i32 <= area.x + area.width as i32 {
                assert_eq!(panel.x + brush.x, penc);
            }
        }
        assert_eq!(toolbar.placement(), placement);
        board.escape();
    }

    let grid = PanelGrid::new(short);
    let room = grid.toolbar_area(short);
    let mut toolbar = ToolbarState::new(short);
    let start = toolbar.rect(room);
    toolbar.begin_drag(start.x + 10, start.y + 10, room);
    board.press_item(PaletteItem::Ink);
    for bar in [
        toolbar.drag_to(start.x + 10, short.y + short.height as i32 - 1, room),
        toolbar.end_drag(start.x + 10, short.y + short.height as i32 - 1, room),
    ] {
        let panel = grid.bounds(short, Some((&toolbar, bar)), board.panel());
        assert!(panel.y >= bar.y + bar.height as i32);
        assert!(panel.y + panel.height as i32 <= short.y + short.height as i32);
    }
    assert_eq!(toolbar.dock_edge(), Some(DockEdge::Bottom));
}

#[test]
fn drawing_short_right_dock_keeps_every_color_panel_inside() {
    let area = ScreenRect { x: 0, y: 0, width: 640, height: 312 };
    let dock = ToolbarPlacement::Docked { edge: DockEdge::Right, offset: 0 };
    let grid = PanelGrid::new(area);
    let mut toolbar = ToolbarState::new(area);
    toolbar.set_placement(dock);
    let original = ScreenRect { x: 594, y: 0, width: 46, height: 300 };
    assert_eq!(toolbar.rect(area), original);
    let room = grid.toolbar_area(area);
    toolbar.set_drawing_room(Some(room));
    let bar = toolbar.rect(room);
    assert_eq!(bar, ScreenRect { x: 340, y: 0, width: 300, height: 46 });
    let pencil = toolbar.items().find(|(item, _)| *item == ToolbarItem::FreezeCanvas).unwrap().1;
    assert_eq!(toolbar.hit((pencil.x + pencil.width / 2) as i32, (pencil.y + pencil.height / 2) as i32),
        Some(ToolbarItem::FreezeCanvas));
    let frame = board_frame(320, 200);
    let mut board = Board::new(frame.clone(), frame.size);
    let bounds = |board: &Board| grid.bounds(area, Some((&toolbar, bar)), board.panel());
    let closed = bounds(&board);
    // Select Ink and Custom by keyboard in the compact drawing layout.
    for _ in 0..3 { board.focus_control(false); }
    assert_eq!(board.activate_control(), BoardAction::Keep);
    let ink = bounds(&board);
    assert!(panel_items(&board, grid).contains(&PaletteItem::CustomInk));
    board.focus_control(true);
    assert_eq!(board.activate_control(), BoardAction::Keep);
    let custom = bounds(&board);
    assert!(board.step_channel(1));
    let within = |r: ScreenRect| area.contains(r.x, r.y) && area.contains(r.x + r.width as i32 - 1, r.y + r.height as i32 - 1);
    assert!(within(bar));
    assert!([closed, ink, custom].into_iter().all(|panel| within(panel) && panel.y >= bar.y + bar.height as i32),
        "bar={bar:?}; closed={closed:?}; ink={ink:?}; custom={custom:?}");
    assert_eq!(toolbar.placement(), dock);
    toolbar.set_drawing_room(None);
    assert_eq!(toolbar.rect(area), original);
    let taller = ScreenRect { height: 360, ..area };
    toolbar.set_drawing_room(Some(PanelGrid::new(taller).toolbar_area(taller)));
    assert_eq!(toolbar.orientation(), Orientation::Vertical, "keep a side dock vertical when it fits");
}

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
    let config = Config::default();
    brush.apply(CanvasKey::Tool(ToolKind::Eraser));
    assert_eq!(PaletteItem::Size.tooltip(&brush, &config), "Eraser size: 24 px · click to adjust ([ ] or the mouse wheel)");
    assert_eq!(PaletteItem::Smaller.tooltip(&brush, &config), "Smaller eraser ([ or -, or scroll down)");
    assert_eq!(PaletteItem::Larger.tooltip(&brush, &config), "Larger eraser (] or +, or scroll up)");
    brush.apply(CanvasKey::Tool(ToolKind::Highlighter));
    brush.apply(CanvasKey::Larger);
    assert_eq!(PaletteItem::Size.tooltip(&brush, &config), "Highlighter size: 32 px · click to adjust ([ ] or the mouse wheel)");
    assert_eq!(PaletteItem::Smaller.tooltip(&brush, &config), "Thinner highlighter ([ or -, or scroll down)");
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

    // Entering the detached panel hides the drawing ring and exposes its hover tip.
    board.hover_control(Some(PaletteItem::Redo));
    assert!(board.ring().is_none());
    assert_eq!(board.panel().tooltip(&Config::default()).as_deref(), Some("Redo (Ctrl+Y or Ctrl+Shift+Z)"));
    window.sync(&mut board);
    board.hover_control(None);
    assert!(board.ring().is_none() && board.panel().tooltip(&Config::default()).is_none());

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
        for item in [PaletteItem::Undo, PaletteItem::Redo, PaletteItem::Clear] {
            board.hover_control(Some(item));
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
    assert_eq!(board.press_item(PaletteItem::Undo), BoardAction::MarksChanged);
    assert!(board.take_recording_update().unwrap().is_some());
    assert_eq!(board.press_item(PaletteItem::Redo), BoardAction::MarksChanged);
    assert_eq!(board.take_recording_update(), Some(None));
    assert!(!board.key(CanvasKey::Redo), "nothing left to redo");
    assert!(!board.key(CanvasKey::Larger));
    assert_eq!(board.press_item(PaletteItem::Size), BoardAction::Keep);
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
