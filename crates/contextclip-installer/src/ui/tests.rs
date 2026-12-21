use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

fn install(clients: Vec<String>) -> Plan {
    Plan {
        action: "install".into(),
        clients,
        backend: "auto".into(),
        root: "fixture/ContextClip".into(),
        ..Plan::default()
    }
}

fn session<'a>(plan: Plan, available: &'a [&'a str], plugins: &'a [String]) -> Session<'a> {
    Session::new(
        plan,
        available,
        plugins,
        &Hardware { ram_gib: Some(16), threads: 8, vram_mib: Some(4096) },
        None,
    )
}

fn play(session: Session<'_>, keys: &[KeyCode]) -> (Option<Plan>, Vec<Vec<String>>) {
    play_events(session, keys.iter().map(|&code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE))))
}

fn play_events(session: Session<'_>, events: impl IntoIterator<Item = Event>) -> (Option<Plan>, Vec<Vec<String>>) {
    let mut events = events.into_iter();
    let mut screens = Vec::new();
    let result = run(
        session,
        || events.next().ok_or_else(|| io::Error::other("fixture ran out of keys")),
        |session| {
            let frame = session.frame(80, 24);
            screens.push(frame.text().map(str::to_owned).collect());
            Ok(frame.view)
        },
    ).unwrap();
    (result, screens)
}

use KeyCode::{Backspace, Char, Down, Enter, Esc, Left};
const SPACE: KeyCode = Char(' ');
const CONFIRM: KeyCode = Char('y');

#[test]
fn newer_release_is_announced_and_update_is_selected_on_entry() {
    let offer = UpdateOffer { installed: "0.2.0".into(), available: "0.2.1".into() };
    let session = Session::new(
        install(vec![]),
        &["pi"],
        &[],
        &Hardware { ram_gib: Some(16), threads: 8, vram_mib: Some(4096) },
        Some(offer),
    );
    assert_eq!(session.plan.action, "update");
    let (_, screens) = play(session, &[Esc]);
    let first = screens[0].join("\n");
    assert!(first.contains("Update available: 0.2.0 -> 0.2.1"), "{first}");
    assert!(first.contains("> Update"), "{first}");
}

#[test]
fn gentle_shell_users_can_identify_their_client_and_plugin() {
    let plugins = [String::from("pi")];
    let (_, screens) = play(session(install(vec![]), &["pi"], &plugins), &[Enter, Enter, Esc]);
    for screen in &screens[1..3] {
        assert!(screen.iter().any(|line| line.contains("Pi / Gentle Shell")));
    }
}

#[test]
fn openclaw_is_labelled_in_client_and_plugin_choices() {
    let plugins = [String::from("openclaw")];
    let (_, screens) = play(session(install(vec![]), &["openclaw"], &plugins), &[Enter, Enter, Esc]);
    for screen in &screens[1..3] {
        assert!(screen.iter().any(|line| line.contains("OpenClaw")), "{}", screen.join("\n"));
    }
}

#[test]
fn no_whisper_is_explicit_and_skips_runtime_backend_questions() {
    let (plan, screens) = play(
        session(install(vec![]), &[], &[]),
        &[Enter, Enter, Enter, Down, Down, Down, Enter, CONFIRM],
    );
    assert_eq!(plan.unwrap().model, None);
    let frames = screens.iter().map(|lines| lines.join("\n")).collect::<Vec<_>>();
    assert!(frames.iter().any(|frame| frame.contains("> Do not install Whisper")));
    assert!(!frames.iter().any(|frame| frame.contains("Whisper processor")));
    let review = frames.last().unwrap();
    assert!(review.contains("Whisper") && review.contains("Do not install"));
    assert!(!review.contains("Processor"));
}

#[test]
fn detected_registrations_and_plugins_can_be_changed_independently() {
    let plugins = [String::from("pi"), String::from("opencode")];
    let (plan, screens) = play(
        session(install(vec!["pi".into()]), &["pi", "codex"], &plugins),
        &[Enter, SPACE, Down, SPACE, Enter, SPACE, Down, SPACE, Enter, Down, Down, Down, Enter, CONFIRM],
    );
    let plan = plan.expect("confirmation returns a plan");
    assert_eq!(plan.clients, ["codex"]);
    assert_eq!(plan.plugins, ["pi", "opencode"]);
    assert_eq!(plan.model, None);
    assert_eq!(plan.backend, "auto");
    let summary = screens.last().unwrap().join("\n");
    assert!(summary.contains("codex"));
    assert!(summary.contains("opencode"));
    assert!(summary.contains("fixture/ContextClip"));
}

#[test]
fn install_and_update_go_from_plugins_directly_to_whisper() {
    for keys in [&[Enter, Enter, Enter, Esc][..], &[Down, Enter, Enter, Enter, Esc][..]] {
        let (_, screens) = play(session(install(vec![]), &[], &[]), keys);
        assert_eq!(screens.last().unwrap()[3], "Whisper transcription");
    }
}

#[test]
fn setup_review_discloses_automatic_capture_and_media_access() {
    let (plan, screens) = play(
        session(install(vec![]), &["pi"], &[]),
        &[Enter, SPACE, Enter, Enter, Enter, Enter, CONFIRM],
    );
    assert_eq!(plan.unwrap().clients, ["pi"]);
    let review = screens.last().unwrap().join(" ");
    assert!(review.contains("Connected local MCP clients can take screenshots, record the screen or microphone, and read any recording without confirmation."), "{review}");
}

#[test]
fn backing_up_from_backend_preserves_model_default_and_can_select_cuda() {
    let (plan, screens) = play(
        session(install(vec![]), &[], &[]),
        &[Enter, Enter, Enter, Enter, Left, Enter, Down, Down, Enter, CONFIRM],
    );
    let plan = plan.unwrap();
    assert_eq!(plan.model.as_deref(), Some("turbo"));
    assert_eq!(plan.backend, "cuda");
    let frames = screens.iter().map(|lines| lines.join("\n")).collect::<Vec<_>>();
    assert!(frames.iter().any(|frame| frame.contains("16 GiB RAM") && frame.contains("4096 MiB CUDA VRAM") && frame.contains("Recommended: turbo")));
    assert!(frames.iter().any(|frame| frame.contains("> Turbo (~574 MB)  Recommended")));
    assert!(frames.iter().any(|frame| frame.contains("does not guarantee")));
}

#[test]
fn early_confirmation_repeated_confirmation_and_enter_on_review_do_not_apply() {
    let presses = [CONFIRM, Enter, Enter, Enter, Enter, Enter, Enter];
    let (plan, screens) = play_events(
        session(install(vec![]), &[], &[]),
        presses.into_iter().map(|key| Event::Key(KeyEvent::new(key, KeyModifiers::NONE))).chain([
            Event::Key(KeyEvent::new_with_kind(CONFIRM, KeyModifiers::NONE, KeyEventKind::Repeat)),
            Event::Key(KeyEvent::new(Char('c'), KeyModifiers::CONTROL)),
        ]),
    );
    assert!(plan.is_none());
    assert!(screens.last().unwrap().join("\n").contains("Y confirm"));
    assert!(play(session(install(vec![]), &[], &[]), &[Backspace, Esc]).0.is_none());
}

#[test]
fn maintenance_actions_do_not_offer_irrelevant_configuration_changes() {
    for (action, keys) in [
        ("check", &[Down, Down, Enter, CONFIRM][..]),
        ("uninstall", &[Down, Down, Down, Enter, Enter, Enter, CONFIRM][..]),
    ] {
        let (plan, screens) = play(session(install(vec!["pi".into()]), &["pi"], &[]), keys);
        let plan = plan.unwrap();
        assert_eq!(plan.action, action);
        assert_eq!(plan.clients, ["pi"]);
        assert_eq!(plan.model, None);
        assert!(!screens.iter().any(|lines| lines.join("\n").contains("Recommended:")));
        if action == "check" {
            assert!(!screens.last().unwrap().join("\n").contains("MCP"));
        }
    }
    let (plan, _) = play(session(install(vec![]), &[], &[]), &[Down, Enter, Enter, Enter, Enter, Enter, CONFIRM]);
    assert_eq!(plan.unwrap().action, "update");
}

#[test]
fn viewport_stays_inside_terminal_and_scrolls_to_the_focused_item() {
    let labels = (0..100).map(|i| format!("client-{i:03}")).collect::<Vec<_>>();
    let borrowed = labels.iter().map(String::as_str).collect::<Vec<_>>();
    let mut screens = Vec::new();
    let mut keys = [Enter].into_iter().chain([Down; 99]).chain([Esc]);
    let _ = run(
        session(install(vec![]), &borrowed, &[]),
        || Ok(Event::Key(KeyEvent::new(keys.next().unwrap(), KeyModifiers::NONE))),
        |session| {
            for (width, height) in [(180, 50), (139, 40), (80, 24), (40, 12)] {
                let frame = session.frame(width, height);
                assert!(frame.text().count() <= usize::from(height));
                assert!(frame.text().all(|line| line.len() < usize::from(width)));
            }
            let frame = session.frame(40, 12);
            screens.push(frame.text().collect::<Vec<_>>().join("\n"));
            Ok(frame.view)
        },
    ).unwrap();
    assert!(screens.last().unwrap().contains("> [ ] client-099"));
}

#[test]
fn a_too_small_terminal_cannot_confirm_until_review_is_visible_again() {
    use std::cell::Cell;

    let size = Cell::new((80, 24));
    let mut keys = [Enter; 5].map(|key| Event::Key(KeyEvent::new(key, KeyModifiers::NONE)))
        .into_iter()
        .chain([
            Event::Resize(20, 6),
            Event::Key(KeyEvent::new(CONFIRM, KeyModifiers::NONE)),
            Event::Resize(80, 24),
            Event::Key(KeyEvent::new(Esc, KeyModifiers::NONE)),
        ]);
    let mut resized_review = false;
    let mut saw_small = false;
    let result = run(
        session(install(vec![]), &[], &[]),
        || {
            let event = keys.next().ok_or_else(|| io::Error::other("fixture ran out of keys"))?;
            if let Event::Resize(width, height) = event {
                size.set((width, height));
            }
            Ok(event)
        },
        |session| {
            let (width, height) = size.get();
            let frame = session.frame(width, height);
            let lines = frame.text().collect::<Vec<_>>();
            if width == 20 {
                saw_small = true;
                assert_eq!(lines, ["Resize or Esc"]);
            } else if saw_small {
                resized_review = lines.iter().any(|line| line.contains("Y confirm"));
            }
            Ok(frame.view)
        },
    ).unwrap();
    assert!(result.is_none());
    assert!(resized_review);
}
