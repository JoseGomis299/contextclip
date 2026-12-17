use std::time::{Duration, Instant};

use recorder_app::input_hud::{
    CLICK_LIFETIME, InputHudState, KEY_LIFETIME, KeyToken, MouseButton, format_key_token, render_input_hud,
};
use recorder_interaction::{FramePoint, Size};

#[test]
fn formats_shortcuts_special_keys_and_typed_characters() {
    // Pure modifiers alone produce nothing.
    assert_eq!(format_key_token(0x11, None, true, false, false, false), None); // VK_CONTROL
    assert_eq!(format_key_token(0x10, None, false, false, true, false), None); // VK_SHIFT

    // Shortcut combos keep modifier prefixes.
    assert_eq!(
        format_key_token(u32::from(b'C'), Some('\u{3}'), true, false, false, false),
        Some(KeyToken::Chord("Ctrl+C".into()))
    );
    assert_eq!(
        format_key_token(u32::from(b'P'), None, true, false, true, false),
        Some(KeyToken::Chord("Ctrl+Shift+P".into()))
    );
    assert_eq!(
        format_key_token(0x0D, Some('\r'), false, false, false, false),
        Some(KeyToken::Special("Enter".into()))
    );
    assert_eq!(
        format_key_token(0x1B, None, false, false, false, false),
        Some(KeyToken::Special("Esc".into()))
    );
    assert_eq!(
        format_key_token(0x73, None, false, true, false, false),
        Some(KeyToken::Chord("Alt+F4".into()))
    );

    // Printable keys without Ctrl/Alt/Win emit typed characters.
    assert_eq!(
        format_key_token(u32::from(b'A'), Some('a'), false, false, false, false),
        Some(KeyToken::Char('a'))
    );
    assert_eq!(
        format_key_token(u32::from(b'A'), Some('A'), false, false, true, false),
        Some(KeyToken::Char('A'))
    );
}

#[test]
fn consecutive_typed_characters_group_into_one_chip_and_expire() {
    let t0 = Instant::now();
    let mut hud = InputHudState::default();
    for (i, ch) in ['h', 'o', 'l', 'a'].into_iter().enumerate() {
        hud.push_key(KeyToken::Char(ch), t0 + Duration::from_millis(i as u64 * 80));
    }
    hud.push_key(KeyToken::Special("Enter".into()), t0 + Duration::from_millis(400));
    hud.push_key(KeyToken::Chord("Ctrl+S".into()), t0 + Duration::from_millis(500));

    let labels = hud.visible_key_labels(t0 + Duration::from_millis(600));
    assert_eq!(labels, vec![("hola".to_owned(), false), ("Enter".to_owned(), false), ("Ctrl+S".to_owned(), true)]);

    // After KEY_LIFETIME, all key chips expire cleanly.
    hud.prune(t0 + Duration::from_millis(500) + KEY_LIFETIME + Duration::from_millis(1));
    assert!(hud.is_empty());
}

#[test]
fn clicks_expire_and_clear_immediately_wipes_all_state() {
    let t0 = Instant::now();
    let mut hud = InputHudState::default();
    hud.push_click(100, 200, MouseButton::Left, t0);
    hud.push_click(150, 220, MouseButton::Right, t0 + Duration::from_millis(100));
    hud.push_key(KeyToken::Char('p'), t0 + Duration::from_millis(120));
    assert!(!hud.is_empty());

    // Privacy off -> clear drops clicks and keystrokes immediately.
    hud.clear();
    assert!(hud.is_empty());

    // Expiration removes old clicks cleanly.
    hud.push_click(100, 200, MouseButton::Middle, t0);
    hud.prune(t0 + CLICK_LIFETIME + Duration::from_millis(1));
    assert!(hud.is_empty());
}

#[test]
fn renders_click_ripples_with_distinct_colors_and_keystroke_pill() {
    let t0 = Instant::now();
    let mut hud = InputHudState::default();
    hud.push_click(80, 80, MouseButton::Left, t0);
    hud.push_click(220, 80, MouseButton::Right, t0);
    hud.push_click(360, 80, MouseButton::Middle, t0);
    hud.push_key(KeyToken::Chord("Ctrl+S".into()), t0);

    let size = Size::new(480, 240).unwrap();
    let now = t0 + Duration::from_millis(120);
    let layer = render_input_hud(&hud, now, size, |x, y| {
        Some(FramePoint { x: u32::try_from(x).ok()?, y: u32::try_from(y).ok()? })
    });

    // Each click center has visible pixels with its button's hue.
    let left_px = layer.pixel(80, 80).unwrap();
    let right_px = layer.pixel(220, 80).unwrap();
    let middle_px = layer.pixel(360, 80).unwrap();
    assert!(left_px[3] > 100 && left_px[2] > left_px[0], "left click should be cyan/blue: {left_px:?}");
    assert!(right_px[3] > 100 && right_px[0] > right_px[2], "right click should be amber/orange: {right_px:?}");
    assert!(middle_px[3] > 100 && middle_px[0] > 140 && middle_px[2] > 180, "middle click should be violet: {middle_px:?}");

    // Bottom area contains rendered keystroke HUD pill pixels.
    let bottom_has_ink = (170..235).any(|y| {
        (140..340).any(|x| layer.pixel(x, y).is_some_and(|px| px[3] > 200 && px[0] > 200))
    });
    assert!(bottom_has_ink, "expected crisp keycap glyph pixels near bottom center");
}

/// Per-tick UI work of a typing HUD at 1080p: before (render for window and
/// video, premultiply into a fresh Vec) vs after (render once, premultiply into
/// a retained surface). Timing only; run with `--release -- --ignored --nocapture`.
#[test]
#[ignore = "micro-benchmark"]
fn bench_input_hud_tick_at_1080p() {
    use recorder_app::pixels::{premultiplied_bgra, premultiply_into};
    let size = Size::new(1920, 1080).unwrap();
    let map = |x: i32, y: i32| Some(FramePoint { x: x as u32, y: y as u32 });
    let mut hud = InputHudState::default();
    let now = Instant::now();
    hud.push_click(900, 500, MouseButton::Left, now);
    for ch in "hello".chars() {
        hud.push_key(KeyToken::Char(ch), now);
    }
    let at = now + Duration::from_millis(50);
    const TICKS: u32 = 30;
    let started = Instant::now();
    for _ in 0..TICKS {
        let on_window = render_input_hud(&hud, at, size, map);
        std::hint::black_box(premultiplied_bgra(&on_window));
        std::hint::black_box(render_input_hud(&hud, at, size, map));
    }
    let before = started.elapsed() / TICKS;
    let mut surface = vec![0u8; size.width() as usize * size.height() as usize * 4];
    let started = Instant::now();
    for _ in 0..TICKS {
        let layer = render_input_hud(&hud, at, size, map);
        premultiply_into(&layer, &mut surface);
        std::hint::black_box((&layer, &surface));
    }
    let after = started.elapsed() / TICKS;
    println!("input hud tick at 1080p: before {before:?}, after {after:?}");
}
