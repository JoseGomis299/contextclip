//! Native recording toolbar and processing/notice status overlay.

use std::sync::mpsc;
use std::time::Duration;

use gtk::prelude::*;
use recorder_interaction::Size;

use crate::config::Action;
use crate::session::{Frame, Phase};
use crate::sources::ScreenRect;

use super::app::UiEvent;
use super::canvas::{NativeCanvas, NativePicker};

pub struct RecordingToolbar {
    window: gtk::Window,
    pause: gtk::Button,
    screenshot: gtk::Button,
    annotate: gtk::Button,
}

impl RecordingToolbar {
    pub fn new(events: mpsc::Sender<UiEvent>) -> Self {
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_title("ContextClip — Recording");
        window.set_decorated(false);
        window.set_resizable(false);
        window.set_keep_above(true);
        window.set_skip_taskbar_hint(true);
        window.set_skip_pager_hint(true);
        window.set_accept_focus(false);
        window.set_focus_on_map(false);
        window.set_type_hint(gtk::gdk::WindowTypeHint::Toolbar);
        window.set_border_width(6);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let indicator = gtk::Label::new(Some("● REC"));
        let pause = gtk::Button::with_label("Pause");
        let screenshot = gtk::Button::with_label("Screenshot");
        let annotate = gtk::Button::with_label("Annotate");
        let stop = gtk::Button::with_label("Stop");
        for widget in [&pause, &screenshot, &annotate, &stop] {
            widget.set_focus_on_click(false);
        }
        row.pack_start(&indicator, false, false, 6);
        row.pack_start(&pause, false, false, 0);
        row.pack_start(&screenshot, false, false, 0);
        row.pack_start(&annotate, false, false, 0);
        row.pack_start(&stop, false, false, 0);
        window.add(&row);
        for (button, action) in [
            (&pause, Action::PauseResume), (&screenshot, Action::Screenshot),
            (&annotate, Action::FreezeCanvas), (&stop, Action::StartStop),
        ] {
            button.connect_clicked({
                let events = events.clone();
                move |_| { let _ = events.send(UiEvent::Action(action)); }
            });
        }
        window.show_all();
        Self { window, pause, screenshot, annotate }
    }

    pub fn sync(&self, phase: Phase, audio_only: bool) {
        self.pause.set_label(if phase == Phase::Paused { "Resume" } else { "Pause" });
        self.screenshot.set_sensitive(phase == Phase::Recording && !audio_only);
        self.annotate.set_sensitive(!audio_only);
    }

    pub fn is_visible(&self) -> bool { self.window.is_visible() }
}

impl Drop for RecordingToolbar {
    fn drop(&mut self) {
        // SAFETY: the toolbar is owned and destroyed on the GTK main thread.
        unsafe { self.window.destroy() };
    }
}

#[derive(Default)]
pub struct StatusWindow {
    window: Option<gtk::Window>,
    label: Option<gtk::Label>,
    shown: Option<String>,
}

impl StatusWindow {
    pub fn sync(&mut self, text: Option<String>) {
        if self.shown == text {
            return;
        }
        self.shown = text.clone();
        let Some(text) = text else {
            if let Some(window) = &self.window {
                window.hide();
            }
            return;
        };
        if self.window.is_none() {
            let window = gtk::Window::new(gtk::WindowType::Toplevel);
            window.set_title("ContextClip — Status");
            window.set_decorated(false);
            window.set_resizable(false);
            window.set_keep_above(true);
            window.set_skip_taskbar_hint(true);
            window.set_skip_pager_hint(true);
            window.set_accept_focus(false);
            window.set_focus_on_map(false);
            window.set_type_hint(gtk::gdk::WindowTypeHint::Notification);
            window.set_border_width(12);
            let label = gtk::Label::new(None);
            label.set_line_wrap(true);
            label.set_max_width_chars(80);
            window.add(&label);
            self.label = Some(label);
            self.window = Some(window);
        }
        self.label.as_ref().expect("created").set_text(&text);
        self.window.as_ref().expect("created").show_all();
    }

    pub fn is_visible(&self) -> bool { self.window.as_ref().is_some_and(|window| window.is_visible()) }
}

/// Deterministic native-widget smoke used only by the explicit Xvfb test.
/// No recording, portal, profile, library, or real desktop input is touched.
pub fn native_smoke() -> Result<(), String> {
    gtk::init().map_err(|error| error.to_string())?;
    let (events, _receiver) = mpsc::channel();
    let toolbar = RecordingToolbar::new(events.clone());
    toolbar.sync(Phase::Recording, false);
    if !toolbar.is_visible() {
        return Err("native recording toolbar is not visible".into());
    }
    let mut status = StatusWindow::default();
    status.sync(Some("Recording saved. Transcript off.".into()));
    if !status.is_visible() {
        return Err("native processing overlay is not visible".into());
    }
    let size = Size::new(96, 64).expect("non-zero");
    let frame = Frame {
        id: 1, media_time: Duration::ZERO, size,
        image: [30, 40, 50, 255].repeat(96 * 64),
    };
    let bounds = ScreenRect { x: 0, y: 0, width: 96, height: 64 };
    let canvas = NativeCanvas::new(frame.clone(), bounds, events.clone())?;
    let picker = NativePicker::new(frame, bounds, events)?;
    for _ in 0..20 {
        gtk::main_iteration_do(false);
    }
    if !canvas.is_visible() || !picker.is_visible() {
        return Err("native annotation canvas or region picker is not visible".into());
    }
    drop(picker);
    drop(canvas);
    drop(toolbar);
    status.sync(None);
    for _ in 0..10 {
        gtk::main_iteration_do(false);
    }
    Ok(())
}
