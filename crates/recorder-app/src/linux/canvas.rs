//! Cairo/GTK presentation of the existing frozen canvas and region picker.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;

use gtk::cairo::{Format, ImageSurface};
use gtk::gdk::{EventMask, ModifierType, ScrollDirection};
use gtk::prelude::*;
use recorder_interaction::{PixelRect, PreviewPoint, PreviewRect, RgbaLayer, Size};

use crate::canvas::{Board, BoardAction, CanvasKey, ToolKind, canvas_char, canvas_shortcut};
use crate::config::Action;
use crate::picker::{PickerEvent, PickerSession, PickerStep};
use crate::pixels::compose_picker_window;
use crate::session::Frame;
use crate::sources::ScreenRect;

use super::app::UiEvent;
use super::desktop::DesktopKind;

fn point(x: f64, y: f64) -> PreviewPoint {
    PreviewPoint { x: x.round() as i32, y: y.round() as i32 }
}

fn surface(size: Size, pixels: Vec<u8>) -> Result<ImageSurface, gtk::cairo::Error> {
    ImageSurface::create_for_data(
        pixels, Format::ARgb32, size.width() as i32, size.height() as i32, size.width() as i32 * 4,
    )
}

fn interactive_window(title: &str, bounds: ScreenRect, decorated: bool) -> gtk::Window {
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title(title);
    window.set_decorated(decorated);
    window.set_resizable(false);
    window.set_keep_above(true);
    window.set_skip_taskbar_hint(true);
    window.set_skip_pager_hint(true);
    window.set_default_size(bounds.width.max(1) as i32, bounds.height.max(1) as i32);
    if DesktopKind::from_env() == DesktopKind::Wayland {
        window.fullscreen();
    } else {
        window.move_(bounds.x, bounds.y);
    }
    window
}

pub struct NativeCanvas {
    window: gtk::Window,
    board: Rc<RefCell<Board>>,
}

impl NativeCanvas {
    pub fn new(frame: Frame, bounds: ScreenRect, events: mpsc::Sender<UiEvent>) -> Result<Self, String> {
        let size = Size::new(bounds.width, bounds.height).ok_or("annotation canvas has no screen area")?;
        let window = interactive_window("ContextClip — Live annotation", bounds, true);
        let area = gtk::DrawingArea::new();
        area.set_size_request(size.width() as i32, size.height() as i32);
        area.add_events(
            EventMask::BUTTON_PRESS_MASK | EventMask::BUTTON_RELEASE_MASK | EventMask::POINTER_MOTION_MASK
                | EventMask::SCROLL_MASK | EventMask::LEAVE_NOTIFY_MASK | EventMask::KEY_PRESS_MASK,
        );
        area.set_can_focus(true);
        window.add(&area);

        let header = gtk::HeaderBar::new();
        header.set_title(Some("ContextClip — Live annotation"));
        header.set_show_close_button(false);
        let tools = gtk::ComboBoxText::new();
        for (id, label) in [
            ("pen", "Pen (P)"), ("highlighter", "Highlighter (H)"), ("line", "Line (L)"),
            ("arrow", "Arrow (A)"), ("rectangle", "Rectangle (R)"), ("ellipse", "Ellipse (O)"),
            ("eraser", "Eraser (E)"),
        ] {
            tools.append(Some(id), label);
        }
        tools.set_active_id(Some("pen"));
        header.pack_start(&tools);
        let colors = gtk::ComboBoxText::new();
        for (index, name) in ["Red", "Yellow", "Green", "Blue", "White", "Black"].into_iter().enumerate() {
            colors.append(Some(&index.to_string()), &format!("{} ({})", name, index + 1));
        }
        colors.set_active_id(Some("0"));
        header.pack_start(&colors);
        let smaller = gtk::Button::with_label("−");
        let larger = gtk::Button::with_label("+");
        let undo = gtk::Button::with_label("Undo");
        let redo = gtk::Button::with_label("Redo");
        let clear = gtk::Button::with_label("Clear");
        let close = gtk::Button::with_label("Close drawing");
        for button in [&smaller, &larger, &undo, &redo, &clear] {
            header.pack_start(button);
        }
        header.pack_end(&close);
        window.set_titlebar(Some(&header));

        let board = Rc::new(RefCell::new(Board::new(frame, size)));
        area.connect_draw({
            let board = Rc::clone(&board);
            move |_area, cairo| {
                let mut board = board.borrow_mut();
                let _ = board.take_damage();
                let mut pixels = vec![0; size.width() as usize * size.height() as usize * 4];
                board.compose(PixelRect { x: 0, y: 0, width: size.width(), height: size.height() }, &mut pixels);
                if let Ok(image) = surface(size, pixels) {
                    cairo.set_source_surface(&image, 0.0, 0.0).ok();
                    cairo.paint().ok();
                }
                gtk::glib::Propagation::Proceed
            }
        });
        tools.connect_changed({
            let board = Rc::clone(&board);
            let area = area.clone();
            move |tools| {
                let kind = match tools.active_id().as_deref() {
                    Some("highlighter") => ToolKind::Highlighter,
                    Some("line") => ToolKind::Line,
                    Some("arrow") => ToolKind::Arrow,
                    Some("rectangle") => ToolKind::Rectangle,
                    Some("ellipse") => ToolKind::Ellipse,
                    Some("eraser") => ToolKind::Eraser,
                    _ => ToolKind::Pen,
                };
                board.borrow_mut().key(CanvasKey::Tool(kind));
                area.queue_draw();
            }
        });
        colors.connect_changed({
            let board = Rc::clone(&board);
            let area = area.clone();
            move |colors| {
                if let Some(index) = colors.active_id().and_then(|id| id.parse::<usize>().ok()) {
                    board.borrow_mut().key(CanvasKey::Color(index));
                    area.queue_draw();
                }
            }
        });
        for (button, key) in [
            (&smaller, CanvasKey::Smaller), (&larger, CanvasKey::Larger),
            (&undo, CanvasKey::Undo), (&redo, CanvasKey::Redo), (&clear, CanvasKey::Clear),
        ] {
            button.connect_clicked({
                let board = Rc::clone(&board);
                let area = area.clone();
                move |_| {
                    board.borrow_mut().key(key);
                    area.queue_draw();
                }
            });
        }
        close.connect_clicked({
            let events = events.clone();
            move |_| { let _ = events.send(UiEvent::Action(Action::FreezeCanvas)); }
        });
        window.connect_delete_event({
            let events = events.clone();
            move |_, _| {
                let _ = events.send(UiEvent::Action(Action::FreezeCanvas));
                gtk::glib::Propagation::Stop
            }
        });
        area.connect_button_press_event({
            let board = Rc::clone(&board);
            move |area, event| {
                if event.button() == 1 {
                    area.grab_focus();
                    board.borrow_mut().begin(point(event.position().0, event.position().1), event.state().contains(ModifierType::SHIFT_MASK));
                    area.queue_draw();
                    return gtk::glib::Propagation::Stop;
                }
                gtk::glib::Propagation::Proceed
            }
        });
        area.connect_motion_notify_event({
            let board = Rc::clone(&board);
            move |area, event| {
                let at = point(event.position().0, event.position().1);
                if event.state().contains(ModifierType::BUTTON1_MASK) {
                    board.borrow_mut().drag(at, event.state().contains(ModifierType::SHIFT_MASK));
                } else {
                    board.borrow_mut().hover(Some(at));
                }
                area.queue_draw();
                gtk::glib::Propagation::Stop
            }
        });
        area.connect_button_release_event({
            let board = Rc::clone(&board);
            move |area, event| {
                if event.button() == 1 {
                    board.borrow_mut().release(Some(point(event.position().0, event.position().1)), event.state().contains(ModifierType::SHIFT_MASK));
                    area.queue_draw();
                }
                gtk::glib::Propagation::Stop
            }
        });
        area.connect_leave_notify_event({
            let board = Rc::clone(&board);
            move |area, _| {
                board.borrow_mut().hover(None);
                area.queue_draw();
                gtk::glib::Propagation::Stop
            }
        });
        area.connect_scroll_event({
            let board = Rc::clone(&board);
            move |area, event| {
                let delta = match event.direction() {
                    ScrollDirection::Up => 120,
                    ScrollDirection::Down => -120,
                    _ => 0,
                };
                board.borrow_mut().wheel(delta);
                area.queue_draw();
                gtk::glib::Propagation::Stop
            }
        });
        area.connect_key_press_event({
            let board = Rc::clone(&board);
            let events = events.clone();
            move |area, event| {
                let state = event.state();
                let ctrl = state.contains(ModifierType::CONTROL_MASK);
                let shift = state.contains(ModifierType::SHIFT_MASK);
                let keyval = *event.keyval().to_upper();
                let vk = match keyval {
                    0xFF1B => 0x1B,
                    0xFFFF => 0x2E,
                    0xFFB1..=0xFFB6 => 0x61 + (keyval - 0xFFB1),
                    value @ 0x20..=0x7E => value,
                    _ => 0,
                };
                if let Some(key) = canvas_shortcut(vk, ctrl, shift) {
                    if key == CanvasKey::Escape {
                        let action = board.borrow_mut().escape();
                        if action == BoardAction::Close {
                            let _ = events.send(UiEvent::Action(Action::FreezeCanvas));
                        }
                    } else {
                        board.borrow_mut().key(key);
                    }
                    area.queue_draw();
                    return gtk::glib::Propagation::Stop;
                }
                if let Some(key) = event.keyval().to_unicode().and_then(canvas_char) {
                    board.borrow_mut().key(key);
                    area.queue_draw();
                    return gtk::glib::Propagation::Stop;
                }
                gtk::glib::Propagation::Proceed
            }
        });
        window.show_all();
        area.grab_focus();
        Ok(Self { window, board })
    }

    pub fn flush_marks(&mut self) -> Option<Option<RgbaLayer>> {
        self.board.borrow_mut().take_recording_update()
    }

    pub fn is_visible(&self) -> bool { self.window.is_visible() }
}

impl Drop for NativeCanvas {
    fn drop(&mut self) {
        // SAFETY: the canvas window is owned and destroyed on the GTK main thread.
        unsafe { self.window.destroy() };
    }
}

pub struct NativePicker {
    window: gtk::Window,
}

impl NativePicker {
    pub fn new(frame: Frame, bounds: ScreenRect, events: mpsc::Sender<UiEvent>) -> Result<Self, String> {
        let size = Size::new(bounds.width, bounds.height).ok_or("region picker has no screen area")?;
        let window = interactive_window("ContextClip — Select screenshot region", bounds, false);
        let area = gtk::DrawingArea::new();
        area.set_size_request(size.width() as i32, size.height() as i32);
        area.set_can_focus(true);
        area.add_events(
            EventMask::BUTTON_PRESS_MASK | EventMask::BUTTON_RELEASE_MASK | EventMask::POINTER_MOTION_MASK
                | EventMask::KEY_PRESS_MASK,
        );
        window.add(&area);
        let session = Rc::new(RefCell::new(Some(PickerSession::open(frame, PreviewRect::new(0, 0, size)))));
        area.connect_draw({
            let session = Rc::clone(&session);
            move |_, cairo| {
                if let Some(session) = session.borrow().as_ref() {
                    let image = surface(size, compose_picker_window(session.frame(), session.selection(), size));
                    if let Ok(image) = image {
                        cairo.set_source_surface(&image, 0.0, 0.0).ok();
                        cairo.paint().ok();
                    }
                }
                gtk::glib::Propagation::Proceed
            }
        });
        let drive = {
            let session = Rc::clone(&session);
            let area = area.clone();
            move |event: PickerEvent| {
                let Some(current) = session.borrow_mut().take() else { return };
                match current.handle(event) {
                    PickerStep::Open(next) => {
                        *session.borrow_mut() = Some(next);
                        area.queue_draw();
                    }
                    PickerStep::Confirmed(capture) => { let _ = events.send(UiEvent::PickerFinished(Some(capture))); }
                    PickerStep::Cancelled => { let _ = events.send(UiEvent::PickerFinished(None)); }
                }
            }
        };
        let drive = Rc::new(drive);
        area.connect_button_press_event({
            let drive = Rc::clone(&drive);
            move |_, event| {
                if event.button() == 1 {
                    drive(PickerEvent::Down(point(event.position().0, event.position().1)));
                }
                gtk::glib::Propagation::Stop
            }
        });
        area.connect_motion_notify_event({
            let drive = Rc::clone(&drive);
            move |_, event| {
                drive(PickerEvent::Move(point(event.position().0, event.position().1)));
                gtk::glib::Propagation::Stop
            }
        });
        area.connect_button_release_event({
            let drive = Rc::clone(&drive);
            move |_, event| {
                if event.button() == 1 {
                    drive(PickerEvent::Up(point(event.position().0, event.position().1)));
                }
                gtk::glib::Propagation::Stop
            }
        });
        area.connect_key_press_event({
            let drive = Rc::clone(&drive);
            move |_, event| {
                match *event.keyval() {
                    0xFF0D => drive(PickerEvent::Enter),
                    0xFF1B => drive(PickerEvent::Escape),
                    _ => return gtk::glib::Propagation::Proceed,
                }
                gtk::glib::Propagation::Stop
            }
        });
        window.connect_delete_event({
            let drive = Rc::clone(&drive);
            move |_, _| {
                drive(PickerEvent::Escape);
                gtk::glib::Propagation::Stop
            }
        });
        window.show_all();
        area.grab_focus();
        Ok(Self { window })
    }

    pub fn is_visible(&self) -> bool { self.window.is_visible() }
}

impl Drop for NativePicker {
    fn drop(&mut self) {
        // SAFETY: the picker window is owned and destroyed on the GTK main thread.
        unsafe { self.window.destroy() };
    }
}
