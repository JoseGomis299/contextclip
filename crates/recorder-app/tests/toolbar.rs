use recorder_app::config::{Action, Config};
use recorder_app::session::Phase;
use recorder_app::sources::ScreenRect;
use recorder_app::toolbar::{
    DockEdge, Orientation, ToolbarItem, ToolbarPlacement, ToolbarSnapshot, ToolbarState, items_for, render_toolbar,
};

fn screen() -> ScreenRect {
    ScreenRect { x: 0, y: 0, width: 1920, height: 1040 }
}

#[test]
fn toolbar_starts_docked_centered_at_top_edge() {
    let area = screen();
    let toolbar = ToolbarState::new(area);
    assert_eq!(toolbar.dock_edge(), Some(DockEdge::Top));
    assert_eq!(toolbar.orientation(), Orientation::Horizontal);

    let rect = toolbar.rect(area);
    assert_eq!(rect.y, area.y);
    assert_eq!(rect.x + rect.width as i32 / 2, area.x + area.width as i32 / 2);
    assert!(rect.width > rect.height, "top-docked bar must be horizontal");
}

#[test]
fn dragging_handle_moves_freely_and_docks_to_all_four_edges() {
    let area = screen();
    let mut toolbar = ToolbarState::new(area);
    let initial = toolbar.rect(area);

    // Drag to the center of the screen -> stays floating, horizontal.
    toolbar.begin_drag(initial.x + 10, initial.y + 10, area);
    let moved = toolbar.drag_to(900, 500, area);
    assert_eq!(moved.x, 890);
    assert_eq!(moved.y, 490);
    let floating = toolbar.end_drag(900, 500, area);
    assert_eq!(toolbar.dock_edge(), None);
    assert_eq!(toolbar.orientation(), Orientation::Horizontal);
    assert_eq!(floating.x, 890);
    assert_eq!(floating.y, 490);

    // Drag to left edge -> docks Left and flips to vertical.
    toolbar.begin_drag(floating.x + 10, floating.y + 10, area);
    let left = toolbar.end_drag(12, 400, area);
    assert_eq!(toolbar.dock_edge(), Some(DockEdge::Left));
    assert_eq!(toolbar.orientation(), Orientation::Vertical);
    assert_eq!(left.x, area.x);
    assert!(left.height > left.width, "left-docked bar must be vertical");

    // Drag to right edge -> docks Right and stays vertical.
    toolbar.begin_drag(left.x + 10, left.y + 10, area);
    let right = toolbar.end_drag(area.width as i32 - 5, 420, area);
    assert_eq!(toolbar.dock_edge(), Some(DockEdge::Right));
    assert_eq!(toolbar.orientation(), Orientation::Vertical);
    assert_eq!(right.x + right.width as i32, area.x + area.width as i32);

    // Drag to bottom edge -> docks Bottom and flips back to horizontal.
    toolbar.begin_drag(right.x + 10, right.y + 10, area);
    let bottom = toolbar.end_drag(800, area.height as i32 - 8, area);
    assert_eq!(toolbar.dock_edge(), Some(DockEdge::Bottom));
    assert_eq!(toolbar.orientation(), Orientation::Horizontal);
    assert_eq!(bottom.y + bottom.height as i32, area.y + area.height as i32);

    // Drag back to top edge -> docks Top.
    toolbar.begin_drag(bottom.x + 10, bottom.y + 10, area);
    let top = toolbar.end_drag(700, 5, area);
    assert_eq!(toolbar.dock_edge(), Some(DockEdge::Top));
    assert_eq!(toolbar.orientation(), Orientation::Horizontal);
    assert_eq!(top.y, area.y);
}

#[test]
fn toolbar_clamps_inside_negative_origin_secondary_monitor() {
    let left_monitor = ScreenRect { x: -1920, y: 0, width: 1920, height: 1080 };
    let mut toolbar = ToolbarState::new(left_monitor);
    let r = toolbar.rect(left_monitor);
    assert_eq!(r.y, 0);
    assert!(r.x >= left_monitor.x && r.x + r.width as i32 <= 0);

    // Floating past the monitor edges clamps cleanly inside the work area.
    toolbar.begin_drag(r.x + 10, r.y + 10, left_monitor);
    let dragged = toolbar.drag_to(-2500, 500, left_monitor);
    assert_eq!(dragged.x, left_monitor.x);
    let docked = toolbar.end_drag(-2500, 500, left_monitor);
    assert_eq!(toolbar.dock_edge(), Some(DockEdge::Left));
    assert_eq!(docked.x, left_monitor.x);
}

#[test]
fn hit_testing_covers_handle_and_every_action_in_both_orientations() {
    let area = screen();
    let mut toolbar = ToolbarState::new(area);

    for edge in [DockEdge::Top, DockEdge::Left] {
        toolbar.set_placement(ToolbarPlacement::Docked { edge, offset: 100 });
        let items: Vec<_> = toolbar.items().collect();
        assert_eq!(items.len(), 8);
        assert_eq!(items[0].0, ToolbarItem::Handle);
        assert_eq!(items[6].0, ToolbarItem::Camera);
        assert_eq!(items[7].0, ToolbarItem::Stop);
        for (item, rect) in items {
            let cx = (rect.x + rect.width / 2) as i32;
            let cy = (rect.y + rect.height / 2) as i32;
            assert_eq!(toolbar.hit(cx, cy), Some(item));
        }
        assert_eq!(toolbar.hit(-1, 10), None);
        assert_eq!(toolbar.hit(10_000, 10), None);
    }
}

#[test]
fn every_toolbar_item_explains_its_action_and_uses_the_configured_binding() {
    let config = Config::parse(r#"
[shortcuts]
start_stop = "Alt+F1"
pause_resume = "Alt+F2"
screenshot = "Alt+F3"
freeze_canvas = "Alt+F4"
cursor_trail = "Alt+F5"
input_overlay = "Alt+F6"
camera = "Alt+F7"
"#).unwrap();
    let state = ToolbarSnapshot {
        phase: Phase::Recording, frozen: false, trail: false, input_overlay: false, camera: false,
        audio_only: false, hovered: None,
    };
    let actions = [
        (None, "Drag to move or dock the toolbar"),
        (Some(Action::PauseResume), "Pause recording (Alt+F2)"),
        (Some(Action::Screenshot), "Capture a region screenshot (Alt+F3)"),
        (Some(Action::FreezeCanvas), "Freeze the picture to draw (Alt+F4)"),
        (Some(Action::CursorTrail), "Toggle the cursor trail (Alt+F5)"),
        (Some(Action::InputOverlay), "Toggle click and keystroke highlights (Alt+F6)"),
        (Some(Action::Camera), "Toggle the webcam overlay (Alt+F7)"),
        (Some(Action::StartStop), "Stop recording (Alt+F1)"),
    ];
    for (item, (action, text)) in ToolbarItem::ALL.into_iter().zip(actions) {
        assert_eq!(item.action(), action);
        assert_eq!(item.tooltip(state, &config), text);
    }
    let paused = ToolbarSnapshot { phase: Phase::Paused, frozen: true, ..state };
    assert_eq!(ToolbarItem::PauseResume.tooltip(paused, &config), "Resume recording (Alt+F2)");
    assert_eq!(ToolbarItem::Screenshot.tooltip(paused, &config), "Capture a region screenshot — unavailable while paused (Alt+F3)");
    assert_eq!(ToolbarItem::FreezeCanvas.tooltip(paused, &config), "Close drawing and discard marks (Alt+F4)");
    let audio = ToolbarSnapshot { audio_only: true, ..state };
    assert_eq!(ToolbarItem::Camera.tooltip(audio, &config), "Toggle the webcam overlay — unavailable in audio-only mode (Alt+F7)");
}

#[test]
fn toolbar_renders_non_empty_pixels_for_both_orientations_and_states() {
    let snapshot = ToolbarSnapshot {
        phase: Phase::Recording,
        frozen: true,
        trail: true,
        input_overlay: true,
        camera: true,
        audio_only: false,
        hovered: Some(ToolbarItem::PauseResume),
    };
    let h = render_toolbar(Orientation::Horizontal, snapshot);
    let v = render_toolbar(Orientation::Vertical, ToolbarSnapshot { phase: Phase::Paused, audio_only: true, ..snapshot });
    assert!(h.size().width() > h.size().height());
    assert!(v.size().height() > v.size().width());
    assert!(h.pixels().chunks_exact(4).any(|px| px[3] > 200));
    assert!(v.pixels().chunks_exact(4).any(|px| px[3] > 200));

    let (_, pencil) = items_for(Orientation::Horizontal).find(|(item, _)| *item == ToolbarItem::FreezeCanvas).unwrap();
    let (x, y) = (pencil.x + pencil.width / 2, pencil.y + pencil.height / 2);
    // The closed diagonal silhouette has a tip, square cap and open barrel.
    for (px, py) in [(x - 8, y + 8), (x + 4, y - 8), (x + 8, y - 4)] {
        assert_eq!(h.pixel(px, py), Some([244, 244, 245, 255]));
    }
    assert_ne!(h.pixel(x, y), Some([244, 244, 245, 255]));
}
