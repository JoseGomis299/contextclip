use recorder_app::camera::{
    CameraFrame, CameraHit, CameraOverlayState, DEFAULT_HEIGHT, DEFAULT_MARGIN, DEFAULT_WIDTH, MIN_HEIGHT,
    MIN_WIDTH, CameraLayerPool, composite_camera_layer, cover_crop_region, render_camera_window,
    render_camera_window_into,
};
use recorder_app::mapping::SourceMapping;
use recorder_app::sources::ScreenRect;
use recorder_interaction::Size;

fn screen() -> ScreenRect {
    ScreenRect { x: 0, y: 0, width: 1920, height: 1080 }
}

#[test]
fn rgb32_conversion_handles_top_down_bottom_up_padding_and_mirror() {
    // 2x2 BGRX image with 4 bytes of row padding (stride = 12):
    // Row 0: left=(B=10,G=20,R=30), right=(B=40,G=50,R=60)
    // Row 1: left=(B=70,G=80,R=90), right=(B=100,G=110,R=120)
    let raw: Vec<u8> = vec![
        10, 20, 30, 0, 40, 50, 60, 0, 99, 99, 99, 99,
        70, 80, 90, 0, 100, 110, 120, 0, 88, 88, 88, 88,
    ];

    let normal = CameraFrame::from_rgb32(2, 2, 12, &raw, false).unwrap();
    assert_eq!(normal.rgba[0..4], [30, 20, 10, 255]);
    assert_eq!(normal.rgba[4..8], [60, 50, 40, 255]);
    assert_eq!(normal.rgba[8..12], [90, 80, 70, 255]);
    assert_eq!(normal.rgba[12..16], [120, 110, 100, 255]);

    // Bottom-up (negative stride) + horizontal mirror swaps rows AND columns.
    let flipped = CameraFrame::from_rgb32(2, 2, -12, &raw, true).unwrap();
    assert_eq!(flipped.rgba[0..4], [120, 110, 100, 255]);
    assert_eq!(flipped.rgba[4..8], [90, 80, 70, 255]);
    assert_eq!(flipped.rgba[8..12], [60, 50, 40, 255]);
    assert_eq!(flipped.rgba[12..16], [30, 20, 10, 255]);

    assert!(CameraFrame::from_rgb32(2, 2, 4, &raw, false).is_none(), "stride narrower than row");
    assert!(CameraFrame::from_rgb32(2, 2, 12, &raw[..10], false).is_none(), "truncated buffer");
}

#[test]
fn initial_placement_and_hit_testing_cover_edges_corners_and_body() {
    let state = CameraOverlayState::new(screen());
    let r = state.rect();
    assert_eq!(r.width, DEFAULT_WIDTH);
    assert_eq!(r.height, DEFAULT_HEIGHT);
    assert_eq!(r.x, 1920 - DEFAULT_WIDTH as i32 - DEFAULT_MARGIN);
    assert_eq!(r.y, 1080 - DEFAULT_HEIGHT as i32 - DEFAULT_MARGIN);

    assert_eq!(state.hit_test(r.x - 1, r.y), None);
    assert_eq!(state.hit_test(r.x + 2, r.y + 2), Some(CameraHit::TopLeft));
    assert_eq!(state.hit_test(r.x + r.width as i32 - 3, r.y + 2), Some(CameraHit::TopRight));
    assert_eq!(state.hit_test(r.x + 2, r.y + r.height as i32 - 3), Some(CameraHit::BottomLeft));
    assert_eq!(state.hit_test(r.x + r.width as i32 - 3, r.y + r.height as i32 - 3), Some(CameraHit::BottomRight));
    assert_eq!(state.hit_test(r.x + r.width as i32 / 2, r.y + 2), Some(CameraHit::Top));
    assert_eq!(state.hit_test(r.x + r.width as i32 / 2, r.y + r.height as i32 - 3), Some(CameraHit::Bottom));
    assert_eq!(state.hit_test(r.x + 2, r.y + r.height as i32 / 2), Some(CameraHit::Left));
    assert_eq!(state.hit_test(r.x + r.width as i32 - 3, r.y + r.height as i32 / 2), Some(CameraHit::Right));
    assert_eq!(state.hit_test(r.x + r.width as i32 / 2, r.y + r.height as i32 / 2), Some(CameraHit::Body));
}

#[test]
fn drag_and_resize_clamp_to_bounds_enforce_minimums_and_suppress_fast_clicks() {
    let bounds = screen();
    let mut state = CameraOverlayState::new(bounds);
    let start = state.rect();

    // Drag body toward top-left past the edge -> clamped at (0, 0).
    let grab_x = start.x + start.width as i32 / 2;
    let grab_y = start.y + start.height as i32 / 2;
    assert_eq!(state.begin_pointer(grab_x, grab_y), Some(CameraHit::Body));
    assert!(state.move_pointer(grab_x - 3000, grab_y - 3000, bounds));
    assert_eq!(state.rect(), ScreenRect { x: 0, y: 0, width: DEFAULT_WIDTH, height: DEFAULT_HEIGHT });
    // Even after moving away from `start`, `covers_click` still covers the drag origin until cleared.
    assert!(state.covers_click(grab_x, grab_y));
    assert!(state.end_pointer());
    assert!(state.covers_click(grab_x, grab_y));
    state.clear_settled_interaction_origin();
    assert!(!state.covers_click(grab_x, grab_y));

    // Resize bottom-right corner larger, then shrink past minimum -> clamped to MIN_WIDTH x MIN_HEIGHT.
    let br_x = state.rect().x + state.rect().width as i32 - 2;
    let br_y = state.rect().y + state.rect().height as i32 - 2;
    assert_eq!(state.begin_pointer(br_x, br_y), Some(CameraHit::BottomRight));
    assert!(state.move_pointer(br_x + 200, br_y + 120, bounds));
    assert_eq!(state.rect().width, DEFAULT_WIDTH + 200);
    assert_eq!(state.rect().height, DEFAULT_HEIGHT + 120);
    assert!(state.move_pointer(br_x - 500, br_y - 500, bounds));
    assert_eq!(state.rect().width, MIN_WIDTH);
    assert_eq!(state.rect().height, MIN_HEIGHT);
    state.end_pointer();

    // Resize top-left corner from (100, 100) downward/rightward never flips right/bottom edge.
    assert_eq!(state.begin_pointer(80, 45), Some(CameraHit::Body));
    state.move_pointer(280, 245, bounds);
    state.end_pointer();
    let moved = state.rect();
    let right = moved.x + moved.width as i32;
    let bottom = moved.y + moved.height as i32;
    assert_eq!(state.begin_pointer(moved.x + 2, moved.y + 2), Some(CameraHit::TopLeft));
    state.move_pointer(moved.x + 500, moved.y + 500, bounds);
    assert_eq!(state.rect().x + state.rect().width as i32, right);
    assert_eq!(state.rect().y + state.rect().height as i32, bottom);
    assert_eq!(state.rect().width, MIN_WIDTH);
    assert_eq!(state.rect().height, MIN_HEIGHT);
    state.end_pointer();
}

#[test]
fn double_click_toggles_fullscreen_and_esc_exits_restoring_pip_rect() {
    let bounds = screen();
    let mut state = CameraOverlayState::new(bounds);
    let pip = state.rect();
    assert!(!state.is_fullscreen());
    assert!(!state.exit_fullscreen(bounds), "Esc while not fullscreen is a no-op");

    // First double-click -> fullscreen.
    assert!(state.toggle_fullscreen(bounds));
    assert!(state.is_fullscreen());
    assert_eq!(state.rect(), bounds);
    assert_eq!(state.hit_test(1, 1), Some(CameraHit::Body), "no resize edge in fullscreen");

    // Second double-click -> back to exact saved PiP rect.
    assert!(!state.toggle_fullscreen(bounds));
    assert!(!state.is_fullscreen());
    assert_eq!(state.rect(), pip);

    // Fullscreen again, then Esc -> restores saved PiP rect.
    assert!(state.toggle_fullscreen(bounds));
    assert_eq!(state.pip_rect(), pip, "pip_rect preserves saved PiP bounds while fullscreen");
    assert!(state.exit_fullscreen(bounds));
    assert!(!state.is_fullscreen());
    assert_eq!(state.rect(), pip);

    // Restoring from a custom larger PiP rect preserves size (clamped to bounds).
    let custom = ScreenRect { x: 400, y: 200, width: 640, height: 360 };
    let restored = CameraOverlayState::from_rect(custom, bounds);
    assert_eq!(restored.rect(), custom);
}

#[test]
fn cover_crop_and_compositing_handle_rounded_pip_fullscreen_and_window_clipping() {
    // Wide 16:9 frame into square 1:1 box crops left/right symmetrically.
    assert_eq!(cover_crop_region(160, 90, 100, 100), (35, 0, 90, 90));
    // Tall 9:16 frame into 16:9 box crops top/bottom.
    let (cx, cy, cw, ch) = cover_crop_region(90, 160, 160, 90);
    assert_eq!((cx, cw), (0, 90));
    assert!(cy > 0 && ch < 160);

    // Solid green 4x4 camera frame.
    let frame = CameraFrame { width: 4, height: 4, rgba: [0, 200, 0, 255].repeat(16) };

    // PiP preview has transparent corner (0,0) and opaque center; fullscreen has opaque (0,0).
    let pip_bgra = render_camera_window(Some(&frame), Size::new(64, 48).unwrap(), false, None);
    assert_eq!(pip_bgra[3], 0, "rounded PiP corner must be transparent");
    let center_idx = (24 * 64 + 32) * 4;
    assert_eq!(&pip_bgra[center_idx..center_idx + 4], &[0, 200, 0, 255]);

    let fs_bgra = render_camera_window(Some(&frame), Size::new(64, 48).unwrap(), true, None);
    assert_eq!(&fs_bgra[0..4], &[0, 200, 0, 255], "fullscreen corner must be opaque edge-to-edge");

    // Compositing onto a smaller captured window clips cleanly and skips outside camera.
    let mapping = SourceMapping::new(
        ScreenRect { x: 100, y: 100, width: 200, height: 100 },
        Size::new(200, 100).unwrap(),
    );
    let outside = ScreenRect { x: 500, y: 500, width: 100, height: 80 };
    assert!(composite_camera_layer(&frame, outside, false, &mapping).is_none());

    let overlapping = ScreenRect { x: 250, y: 120, width: 100, height: 60 };
    let layer = composite_camera_layer(&frame, overlapping, true, &mapping).unwrap();
    // Pixel (170, 40) in window space = screen (270, 140) -> inside overlapping camera box.
    let inside_idx = (40 * 200 + 170) * 4;
    assert_eq!(&layer.pixels()[inside_idx..inside_idx + 4], &[0, 200, 0, 255]);
    // Pixel (10, 10) in window space -> transparent.
    let outside_idx = (10 * 200 + 10) * 4;
    assert_eq!(layer.pixels()[outside_idx + 3], 0);
}

fn gradient_frame(width: u32, height: u32) -> CameraFrame {
    let rgba = (0..width * height).flat_map(|i| [(i * 7 % 256) as u8, (i * 13 % 256) as u8, (i % 256) as u8, 255]).collect();
    CameraFrame { width, height, rgba }
}

#[test]
fn camera_window_renders_identically_into_a_reused_surface() {
    let frame = gradient_frame(16, 9);
    let size = Size::new(64, 48).unwrap();
    let len = 64 * 48 * 4;
    for (frame, fullscreen, hovered) in [
        (Some(&frame), false, None),
        (Some(&frame), true, None),
        (Some(&frame), false, Some(CameraHit::Left)),
        (None, false, Some(CameraHit::Body)),
    ] {
        let mut surface = vec![0x5A; len];
        render_camera_window_into(frame, size, fullscreen, hovered, &mut surface);
        assert_eq!(surface, render_camera_window(frame, size, fullscreen, hovered));
    }
}

#[test]
fn pooled_camera_layers_match_fresh_composites_and_reuse_the_replaced_buffer() {
    let frame = gradient_frame(32, 18);
    let mapping = SourceMapping::new(ScreenRect { x: 0, y: 0, width: 400, height: 300 }, Size::new(400, 300).unwrap());
    let steps = [
        (ScreenRect { x: 10, y: 10, width: 160, height: 90 }, false),
        (ScreenRect { x: 30, y: 25, width: 160, height: 90 }, false),
        (ScreenRect { x: 250, y: 200, width: 200, height: 120 }, false), // clipped by the source edge
        (ScreenRect { x: 0, y: 0, width: 400, height: 300 }, true),
        (ScreenRect { x: 900, y: 900, width: 160, height: 90 }, false), // off the source: no layer
        (ScreenRect { x: 5, y: 120, width: 170, height: 100 }, false),
        (ScreenRect { x: 6, y: 121, width: 170, height: 100 }, false),
    ];
    let mut pool = CameraLayerPool::default();
    // Stands in for the controller, which hands back the layer it replaces.
    let mut in_video = None;
    let mut recycled: Option<*const u8> = None;
    let mut reused = 0;
    for (rect, fullscreen) in steps {
        let layer = pool.composite(&frame, rect, fullscreen, &mapping);
        assert_eq!(layer, composite_camera_layer(&frame, rect, fullscreen, &mapping), "{rect:?}");
        let out = layer.as_ref().map(|l| l.pixels().as_ptr());
        if out.is_some() && out == recycled {
            reused += 1;
            recycled = None;
        }
        let previous = std::mem::replace(&mut in_video, layer);
        if let Some(previous) = &previous {
            recycled = Some(previous.pixels().as_ptr());
        }
        pool.recycle(previous);
    }
    // Steps 3, 4 and 6 had a replaced layer waiting; 5 painted nothing.
    assert_eq!(reused, 3);

    // A spare of another frame size is never reused.
    let other = SourceMapping::new(ScreenRect { x: 0, y: 0, width: 200, height: 100 }, Size::new(200, 100).unwrap());
    let rect = ScreenRect { x: 10, y: 10, width: 160, height: 90 };
    assert_eq!(pool.composite(&frame, rect, false, &other), composite_camera_layer(&frame, rect, false, &other));
}

/// A 1080p PiP video layer per camera frame: before (fresh zeroed frame each
/// time) vs after (pooled). Timing only; run with `--release -- --ignored --nocapture`.
#[test]
#[ignore = "micro-benchmark"]
fn bench_camera_layer_at_1080p() {
    let frame = gradient_frame(640, 360);
    let mapping = SourceMapping::new(screen(), Size::new(1920, 1080).unwrap());
    let rect = |i: i32| ScreenRect { x: 1500 - i, y: 850, width: 320, height: 180 };
    const RUNS: i32 = 30;
    let started = std::time::Instant::now();
    for i in 0..RUNS {
        std::hint::black_box(composite_camera_layer(&frame, rect(i), false, &mapping));
    }
    let before = started.elapsed() / RUNS as u32;
    let mut pool = CameraLayerPool::default();
    let mut in_video = None;
    let started = std::time::Instant::now();
    for i in 0..RUNS {
        let layer = pool.composite(&frame, rect(i), false, &mapping);
        pool.recycle(std::mem::replace(&mut in_video, layer));
    }
    let after = started.elapsed() / RUNS as u32;
    println!("camera layer at 1080p: before {before:?}, after {after:?}");
}
