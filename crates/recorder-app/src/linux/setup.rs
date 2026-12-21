//! Native GTK capture setup and confirmation dialogs.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::prelude::*;

use crate::control::Decision;
use crate::remote_setup::{SetupAnswer, SetupChecks};
use crate::setup_ui::{SetupTab, SetupUiState};
use crate::sources::{AudioOnlyMode, Source};

use super::desktop::DesktopKind;

pub fn capture_setup(
    sources: &[Source], initial: Option<usize>, checks: SetupChecks, deadline: Instant,
) -> Result<SetupAnswer, Decision> {
    if sources.is_empty() {
        return Err(Decision::Failed("no recording sources are available".into()));
    }
    let state = Rc::new(RefCell::new(SetupUiState::new(sources, initial, checks)));
    state.borrow_mut().checks.camera = false;
    let dialog = gtk::Dialog::with_buttons(
        Some("ContextClip — Capture setup"), None::<&gtk::Window>, gtk::DialogFlags::MODAL,
        &[("Cancel", gtk::ResponseType::Cancel), ("Start Recording", gtk::ResponseType::Accept)],
    );
    dialog.set_default_size(620, 330);
    dialog.set_resizable(false);
    let content = dialog.content_area();
    content.set_spacing(12);
    content.set_border_width(18);

    let notebook = gtk::Notebook::new();
    let mut combos = Vec::new();
    for tab in SetupTab::ALL {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 8);
        page.set_border_width(12);
        let combo = gtk::ComboBoxText::new();
        for (index, source) in sources.iter().enumerate().filter(|(_, source)| tab.matches(source)) {
            combo.append(Some(&index.to_string()), &source.label());
        }
        page.pack_start(&combo, false, false, 0);
        if tab == SetupTab::Applications && DesktopKind::from_env() == DesktopKind::Wayland {
            page.pack_start(&gtk::Label::new(Some(
                "Wayland does not expose application enumeration. Select Start Recording to choose in the system portal.",
            )), false, false, 0);
        }
        let label = gtk::Label::new(Some(tab.label()));
        notebook.append_page(&page, Some(&label));
        combos.push((tab, combo));
    }
    content.pack_start(&notebook, true, true, 0);

    let microphone = gtk::CheckButton::with_label("Microphone");
    let application = gtk::CheckButton::with_label("Application audio");
    let system = gtk::CheckButton::with_label("System audio");
    let transcript = gtk::CheckButton::with_label("Save transcript with local Whisper");
    for (button, value) in [
        (&microphone, checks.microphone), (&application, checks.application),
        (&system, checks.system), (&transcript, checks.save_transcript),
    ] {
        button.set_active(value);
    }
    for button in [&microphone, &application, &system, &transcript] {
        content.pack_start(button, false, false, 0);
    }
    content.pack_start(&gtk::Label::new(Some(
        "Camera, cursor trail, and global input HUD are not available in this Linux backend.",
    )), false, false, 0);

    fn select_active(combo: &gtk::ComboBoxText, index: Option<usize>) {
        if let Some(index) = index {
            combo.set_active_id(Some(&index.to_string()));
        } else {
            combo.set_active(None);
        }
    }
    let selected_tab = state.borrow().tab;
    notebook.set_current_page(Some(selected_tab.index() as u32));
    for (tab, combo) in &combos {
        select_active(combo, state.borrow().selected_by_tab[tab.index()]);
    }
    let update_options = {
        let state = Rc::clone(&state);
        let microphone = microphone.clone();
        let application = application.clone();
        let system = system.clone();
        move |tab: SetupTab| {
            let video = tab != SetupTab::Audio;
            microphone.set_visible(video);
            application.set_visible(video && tab == SetupTab::Applications);
            system.set_visible(video && tab == SetupTab::Screens);
            let mut state = state.borrow_mut();
            state.tab = tab;
            state.scroll_y = 0.0;
        }
    };
    update_options(selected_tab);
    for (tab, combo) in &combos {
        combo.connect_changed({
            let state = Rc::clone(&state);
            let tab = *tab;
            move |combo| {
                if let Some(index) = combo.active_id().and_then(|id| id.parse::<usize>().ok()) {
                    let mut state = state.borrow_mut();
                    state.selected_by_tab[tab.index()] = Some(index);
                }
            }
        });
    }
    let switch_state = Rc::clone(&state);
    let switch_combos = combos.clone();
    notebook.connect_switch_page(move |_, _, page| {
        let tab = SetupTab::ALL[page as usize];
        update_options(tab);
        select_active(&switch_combos[tab.index()].1, switch_state.borrow().selected_by_tab[tab.index()]);
    });
    for (button, toggle) in [
        (&microphone, 0_u8), (&application, 1), (&system, 2), (&transcript, 3),
    ] {
        let state = state.clone();
        button.connect_toggled(move |button| {
            let mut state = state.borrow_mut();
            match toggle {
                0 => state.checks.microphone = button.is_active(),
                1 => state.checks.application = button.is_active(),
                2 => state.checks.system = button.is_active(),
                _ => state.checks.save_transcript = button.is_active(),
            }
        });
    }
    dialog.show_all();
    // Re-apply platform visibility after show_all.
    microphone.set_visible(selected_tab != SetupTab::Audio);
    application.set_visible(selected_tab == SetupTab::Applications);
    system.set_visible(selected_tab == SetupTab::Screens);
    let timed_out = Rc::new(RefCell::new(false));
    let timeout = gtk::glib::timeout_add_local(Duration::from_millis(100), {
        let dialog = dialog.clone();
        let timed_out = Rc::clone(&timed_out);
        move || {
            if Instant::now() >= deadline {
                *timed_out.borrow_mut() = true;
                dialog.response(gtk::ResponseType::Cancel);
                return gtk::glib::ControlFlow::Break;
            }
            gtk::glib::ControlFlow::Continue
        }
    });
    let response = dialog.run();
    timeout.remove();
    // SAFETY: this modal capture dialog is owned and destroyed on the GTK main thread.
    unsafe { dialog.destroy() };
    if *timed_out.borrow() || Instant::now() >= deadline {
        return Err(Decision::TimedOut);
    }
    if response != gtk::ResponseType::Accept {
        return Err(Decision::Declined);
    }
    state.borrow().build_answer(sources).ok_or(Decision::Declined)
}

pub fn choose_source(sources: &[Source], selected: Option<&Source>) -> Option<Source> {
    let dialog = gtk::Dialog::with_buttons(
        Some("ContextClip — Recording source"), None::<&gtk::Window>, gtk::DialogFlags::MODAL,
        &[("Cancel", gtk::ResponseType::Cancel), ("Select", gtk::ResponseType::Accept)],
    );
    let combo = gtk::ComboBoxText::new();
    for (index, source) in sources.iter().enumerate() {
        combo.append(Some(&index.to_string()), &source.label());
    }
    let initial = selected.and_then(|selected| {
        sources.iter().position(|source| crate::remote_setup::same_target(source, selected))
    }).or(Some(0));
    if let Some(index) = initial {
        combo.set_active_id(Some(&index.to_string()));
    }
    combo.set_border_width(18);
    dialog.content_area().pack_start(&combo, true, true, 0);
    dialog.show_all();
    let response = dialog.run();
    let chosen = combo.active_id().and_then(|id| id.parse::<usize>().ok()).and_then(|index| sources.get(index)).cloned();
    // SAFETY: this source dialog is owned and destroyed on the GTK main thread.
    unsafe { dialog.destroy() };
    (response == gtk::ResponseType::Accept).then_some(chosen).flatten()
}

pub fn choose_audio_only() -> Option<Source> {
    let sources = AudioOnlyMode::ALL.map(Source::audio_only);
    choose_source(&sources, None)
}

pub fn confirm_prune(prompt: &str, remaining: Duration) -> Result<(), Decision> {
    let dialog = gtk::MessageDialog::new(
        None::<&gtk::Window>, gtk::DialogFlags::MODAL, gtk::MessageType::Warning, gtk::ButtonsType::None, prompt,
    );
    dialog.set_title("ContextClip: permanently delete recordings?");
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    dialog.add_button("Delete permanently", gtk::ResponseType::Accept);
    dialog.set_default_response(gtk::ResponseType::Cancel);
    let deadline = Instant::now() + remaining;
    let timed_out = Rc::new(RefCell::new(false));
    let timeout = gtk::glib::timeout_add_local(Duration::from_millis(100), {
        let dialog = dialog.clone();
        let timed_out = Rc::clone(&timed_out);
        move || {
            if Instant::now() >= deadline {
                *timed_out.borrow_mut() = true;
                dialog.response(gtk::ResponseType::Cancel);
                return gtk::glib::ControlFlow::Break;
            }
            gtk::glib::ControlFlow::Continue
        }
    });
    let response = dialog.run();
    timeout.remove();
    // SAFETY: this confirmation dialog is owned and destroyed on the GTK main thread.
    unsafe { dialog.destroy() };
    if *timed_out.borrow() {
        return Err(Decision::TimedOut);
    }
    if response == gtk::ResponseType::Accept { Ok(()) } else { Err(Decision::Declined) }
}
