//! Global shortcuts: X11 key grabs and the XDG GlobalShortcuts portal.
//!
//! Portal support depends on the compositor. Failure is reported to the shell;
//! local toolbar and tray controls remain available.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use gtk::glib::prelude::*;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, Keycode, ModMask};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::config::{Action, Config};
use crate::hotkey::Chord;

use super::desktop::DesktopKind;

#[derive(Debug)]
pub enum ShortcutEvent {
    Action(Action),
    Warning(String),
}

pub struct Shortcuts {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Shortcuts {
    pub fn start(config: &Config) -> (Self, mpsc::Receiver<ShortcutEvent>) {
        let (sender, receiver) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let stop = Arc::clone(&stop);
            let bindings = Action::ALL.map(|action| (action, *config.shortcut(action)));
            thread::Builder::new().name("linux-shortcuts".into()).spawn(move || {
                match DesktopKind::from_env() {
                    DesktopKind::X11 => run_x11(&bindings, sender, stop),
                    DesktopKind::Wayland => run_portal(&bindings, sender, stop),
                }
            }).expect("spawn Linux shortcut worker")
        };
        (Self { stop, worker: Some(worker) }, receiver)
    }
}

impl Drop for Shortcuts {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// XDG portal preferred-trigger syntax (GTK accelerator form).
pub fn portal_trigger(chord: &Chord) -> String {
    let modifiers = chord.win32_modifiers();
    let mut result = String::new();
    if modifiers & 2 != 0 { result.push_str("<Control>"); }
    if modifiers & 1 != 0 { result.push_str("<Alt>"); }
    if modifiers & 4 != 0 { result.push_str("<Shift>"); }
    if modifiers & 8 != 0 { result.push_str("<Super>"); }
    let key = match chord.virtual_key() as u16 {
        0x20 => "space".into(),
        0x21 => "Page_Up".into(),
        0x22 => "Page_Down".into(),
        0x23 => "End".into(),
        0x24 => "Home".into(),
        0x2C => "Print".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x13 => "Pause".into(),
        0x1B => "Escape".into(),
        key @ 0x30..=0x39 | key @ 0x41..=0x5A => char::from(key as u8).to_string(),
        key @ 0x70..=0x87 => format!("F{}", key - 0x6F),
        key => format!("0x{key:04x}"),
    };
    result.push_str(&key);
    result
}

fn x11_modifiers(chord: &Chord) -> ModMask {
    let flags = chord.win32_modifiers();
    let mut modifiers = ModMask::default();
    if flags & 1 != 0 { modifiers |= ModMask::M1; }
    if flags & 2 != 0 { modifiers |= ModMask::CONTROL; }
    if flags & 4 != 0 { modifiers |= ModMask::SHIFT; }
    if flags & 8 != 0 { modifiers |= ModMask::M4; }
    modifiers
}

fn keysym(chord: &Chord) -> u32 {
    match chord.virtual_key() as u16 {
        key @ 0x41..=0x5A => u32::from(key) + 32, // accept either case in the keyboard map
        key @ 0x30..=0x39 => u32::from(key),
        0x20 => 0x20,
        0x21 => 0xFF55,
        0x22 => 0xFF56,
        0x23 => 0xFF57,
        0x24 => 0xFF50,
        0x2C => 0xFF61,
        0x2D => 0xFF63,
        0x2E => 0xFFFF,
        0x13 => 0xFF13,
        0x1B => 0xFF1B,
        key @ 0x70..=0x87 => 0xFFBE + u32::from(key - 0x70),
        key => u32::from(key),
    }
}

fn keycode_for(conn: &RustConnection, symbol: u32) -> Result<Option<Keycode>, String> {
    let setup = conn.setup();
    let first = setup.min_keycode;
    let count = setup.max_keycode.saturating_sub(first).saturating_add(1);
    let mapping = conn.get_keyboard_mapping(first, count).map_err(|error| error.to_string())?
        .reply().map_err(|error| error.to_string())?;
    let per = usize::from(mapping.keysyms_per_keycode);
    for (index, code) in (first..=setup.max_keycode).enumerate() {
        let group = &mapping.keysyms[index * per..(index + 1) * per];
        let matches = group.iter().copied().any(|candidate| {
            candidate == symbol || (symbol >= u32::from(b'a') && symbol <= u32::from(b'z') && candidate == symbol - 32)
        });
        if matches {
            return Ok(Some(code));
        }
    }
    Ok(None)
}

fn run_x11(bindings: &[(Action, Chord)], sender: mpsc::Sender<ShortcutEvent>, stop: Arc<AtomicBool>) {
    let result = (|| -> Result<(), String> {
        let (conn, screen_number) = RustConnection::connect(None).map_err(|error| error.to_string())?;
        let root = conn.setup().roots[screen_number].root;
        let mut actions = HashMap::new();
        for (action, chord) in bindings {
            let Some(keycode) = keycode_for(&conn, keysym(chord))? else {
                let _ = sender.send(ShortcutEvent::Warning(format!("Shortcut {chord} is not available in the X11 keymap")));
                continue;
            };
            let base = x11_modifiers(chord);
            let mut grabbed = Vec::new();
            let mut failed = None;
            for extra in [ModMask::default(), ModMask::LOCK, ModMask::M2, ModMask::LOCK | ModMask::M2] {
                match conn.grab_key(false, root, base | extra, keycode, GrabMode::ASYNC, GrabMode::ASYNC)
                    .map_err(|error| error.to_string())?.check()
                {
                    Ok(()) => grabbed.push(extra),
                    Err(error) => {
                        failed = Some(error);
                        break;
                    }
                }
            }
            if let Some(error) = failed {
                for extra in grabbed {
                    let _ = conn.ungrab_key(keycode, root, base | extra);
                }
                let _ = sender.send(ShortcutEvent::Warning(format!("Shortcut {chord} is taken by another X11 client: {error}")));
            } else {
                actions.insert(keycode, *action);
            }
        }
        conn.flush().map_err(|error| error.to_string())?;
        while !stop.load(Ordering::Acquire) {
            match conn.poll_for_event() {
                Ok(Some(Event::KeyPress(event))) => {
                    if let Some(action) = actions.get(&event.detail) {
                        let _ = sender.send(ShortcutEvent::Action(*action));
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => thread::sleep(Duration::from_millis(20)),
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = sender.send(ShortcutEvent::Warning(format!("X11 global shortcuts unavailable: {error}")));
    }
}

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SHORTCUT_IFACE: &str = "org.freedesktop.portal.GlobalShortcuts";

fn run_portal(bindings: &[(Action, Chord)], sender: mpsc::Sender<ShortcutEvent>, stop: Arc<AtomicBool>) {
    if let Err(error) = portal_loop(bindings, &sender, stop) {
        let _ = sender.send(ShortcutEvent::Warning(format!(
            "Wayland global shortcuts unavailable: {error}. Use the recording toolbar or tray instead."
        )));
    }
}

fn portal_loop(bindings: &[(Action, Chord)], sender: &mpsc::Sender<ShortcutEvent>, stop: Arc<AtomicBool>) -> Result<(), String> {
    let context = gtk::glib::MainContext::new();
    context.with_thread_default(|| portal_loop_inner(bindings, sender, stop)).map_err(|error| error.to_string())?
}

fn portal_loop_inner(bindings: &[(Action, Chord)], sender: &mpsc::Sender<ShortcutEvent>, stop: Arc<AtomicBool>) -> Result<(), String> {
    let context = gtk::glib::MainContext::thread_default().ok_or("no portal main context")?;
    let conn = gtk::gio::bus_get_sync(gtk::gio::BusType::Session, gtk::gio::Cancellable::NONE)
        .map_err(|error| error.to_string())?;
    let create_options = portal_options("session", Some(&format!("contextclip_session_{}", std::process::id())))?;
    let created = gtk::glib::Variant::tuple_from_iter([create_options]);
    let response = portal_request(&conn, "CreateSession", created)?;
    let values: HashMap<String, gtk::glib::Variant> = response.child_value(1).get()
        .ok_or("CreateSession returned an invalid options dictionary")?;
    let session = values.get("session_handle").and_then(|value| value.str())
        .ok_or("CreateSession returned no session_handle")?.to_owned();
    let session_path = gtk::glib::variant::ObjectPath::try_from(session.as_str()).map_err(|error| error.to_string())?;
    if stop.load(Ordering::Acquire) {
        close_session(&conn, &session_path);
        return Ok(());
    }

    let mut shortcuts = Vec::new();
    let mut actions = HashMap::new();
    for (action, chord) in bindings {
        let id = action.key();
        actions.insert(id.to_string(), *action);
        let mut properties = HashMap::new();
        properties.insert("description".to_string(), format!("ContextClip {}", action.key()).to_variant());
        properties.insert("preferred_trigger".to_string(), portal_trigger(chord).to_variant());
        shortcuts.push((id.to_string(), properties));
    }
    let parameters = gtk::glib::Variant::tuple_from_iter([
        session_path.to_variant(),
        shortcuts.to_variant(),
        "".to_variant(),
        portal_options("bind", None)?,
    ]);
    portal_request(&conn, "BindShortcuts", parameters)?;
    if stop.load(Ordering::Acquire) {
        close_session(&conn, &session_path);
        return Ok(());
    }

    let session_for_signal = session_path.clone();
    let signal_sender = sender.clone();
    conn.signal_subscribe(
        Some(PORTAL), Some(SHORTCUT_IFACE), Some("Activated"), None, None, gtk::gio::DBusSignalFlags::NONE,
        move |_, _, _, _, _, parameters| {
            let signal_session = parameters.child_value(0).get::<gtk::glib::variant::ObjectPath>().unwrap_or_else(|| gtk::glib::variant::ObjectPath::try_from("/").expect("root object path"));
            let id = parameters.child_value(1).get::<String>().unwrap_or_default();
            if signal_session == session_for_signal
                && let Some(action) = actions.get(&id)
            {
                let _ = signal_sender.send(ShortcutEvent::Action(*action));
            }
        },
    );
    let loop_ = gtk::glib::MainLoop::new(Some(&context), false);
    let poll = loop_.clone();
    let _source = gtk::glib::timeout_source_new(
        Duration::from_millis(50), None, gtk::glib::Priority::default(),
        move || {
            if stop.load(Ordering::Acquire) {
                poll.quit();
                return gtk::glib::ControlFlow::Break;
            }
            gtk::glib::ControlFlow::Continue
        },
    ).attach(Some(&context));
    loop_.run();
    close_session(&conn, &session_path);
    Ok(())
}

fn close_session(conn: &gtk::gio::DBusConnection, session: &gtk::glib::variant::ObjectPath) {
    let _ = conn.call_sync(
        Some(PORTAL), session.as_str(), "org.freedesktop.portal.Session", "Close", None, None,
        gtk::gio::DBusCallFlags::NONE, 1_000, gtk::gio::Cancellable::NONE,
    );
}

fn portal_options(token: &str, session_token: Option<&str>) -> Result<gtk::glib::Variant, String> {
    let mut values = HashMap::new();
    values.insert("handle_token".to_string(), format!("contextclip_{}_{}", token.to_ascii_lowercase(), std::process::id()).to_variant());
    if let Some(token) = session_token {
        values.insert("session_handle_token".to_string(), token.to_variant());
    }
    Ok(values.to_variant())
}

fn portal_request(conn: &gtk::gio::DBusConnection, method: &str, parameters: gtk::glib::Variant) -> Result<gtk::glib::Variant, String> {
    let sender = conn.unique_name().ok_or("D-Bus connection has no unique name")?;
    let options_index = match method {
        "CreateSession" => 0,
        "BindShortcuts" => 3,
        _ => return Err(format!("unsupported portal method {method}")),
    };
    let options: HashMap<String, gtk::glib::Variant> = parameters.child_value(options_index).get()
        .ok_or("invalid portal options dictionary")?;
    let token = options.get("handle_token").and_then(|value| value.str())
        .ok_or("portal options have no handle_token")?;
    let path = format!("/org/freedesktop/portal/desktop/request/{}/{}", sender[1..].replace('.', "_"), token);
    let loop_ = gtk::glib::MainLoop::new(gtk::glib::MainContext::thread_default().as_ref(), false);
    let response = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = std::rc::Rc::clone(&response);
    let waiting = loop_.clone();
    let responded = Arc::new(AtomicBool::new(false));
    let responded_signal = Arc::clone(&responded);
    let subscription = conn.signal_subscribe(
        Some(PORTAL), Some("org.freedesktop.portal.Request"), Some("Response"), Some(&path), None,
        gtk::gio::DBusSignalFlags::NONE,
        move |_, _, _, _, _, parameters| {
            *slot.borrow_mut() = Some(parameters.clone());
            responded_signal.store(true, Ordering::Release);
            waiting.quit();
        },
    );
    let timeout_loop = loop_.clone();
    let timeout = gtk::glib::timeout_source_new_seconds(
        10, None, gtk::glib::Priority::default(),
        move || {
            if !responded.load(Ordering::Acquire) {
                timeout_loop.quit();
            }
            gtk::glib::ControlFlow::Break
        },
    ).attach(gtk::glib::MainContext::thread_default().as_ref());
    let reply_type = gtk::glib::VariantTy::new("(o)").map_err(|error| error.to_string())?;
    let reply = conn.call_sync(
        Some(PORTAL), PORTAL_PATH, SHORTCUT_IFACE, method, Some(&parameters), Some(reply_type),
        gtk::gio::DBusCallFlags::NONE, -1, gtk::gio::Cancellable::NONE,
    );
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            conn.signal_unsubscribe(subscription);
            remove_source(&timeout);
            return Err(error.to_string());
        }
    };
    let returned = match reply.child_value(0).get::<gtk::glib::variant::ObjectPath>() {
        Some(returned) => returned,
        None => {
            conn.signal_unsubscribe(subscription);
            remove_source(&timeout);
            return Err("portal returned no request handle".into());
        }
    };
    if returned.as_str() != path {
        conn.signal_unsubscribe(subscription);
        remove_source(&timeout);
        return Err(format!("portal returned unexpected request path {}", returned.as_str()));
    }
    loop_.run();
    conn.signal_unsubscribe(subscription);
    remove_source(&timeout);
    let response = response.borrow().clone().ok_or_else(|| format!("portal request {method} timed out"))?;
    let code = response.child_value(0).get::<u32>().unwrap_or(1);
    if code != 0 {
        return Err(format!("portal request {method} was rejected (response {code})"));
    }
    Ok(response)
}

fn remove_source(id: &gtk::glib::SourceId) {
    let context = gtk::glib::MainContext::thread_default().expect("portal main context");
    if let Some(source) = context.find_source_by_id(id) {
        source.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::xproto::{KEY_PRESS_EVENT, KEY_RELEASE_EVENT};
    use x11rb::protocol::xtest::ConnectionExt;

    #[test]
    #[ignore = "requires an isolated Xvfb display and synthetic XTEST events"]
    fn x11_grab_delivers_a_synthetic_chord() {
        let (conn, screen) = RustConnection::connect(None).unwrap();
        let root = conn.setup().roots[screen].root;
        let chord: Chord = "Ctrl+Alt+R".parse().unwrap();
        let key = keycode_for(&conn, keysym(&chord)).unwrap().unwrap();
        let control = keycode_for(&conn, 0xFFE3).unwrap().unwrap();
        let alt = keycode_for(&conn, 0xFFE9).unwrap().unwrap();
        let bindings = [(Action::StartStop, chord)];
        let (events, receiver) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let events = events.clone();
            let stop = Arc::clone(&stop);
            thread::spawn(move || run_x11(&bindings, events, stop))
        };
        thread::sleep(Duration::from_millis(150));
        for (kind, detail) in [
            (KEY_PRESS_EVENT, control), (KEY_PRESS_EVENT, alt), (KEY_PRESS_EVENT, key),
            (KEY_RELEASE_EVENT, key), (KEY_RELEASE_EVENT, alt), (KEY_RELEASE_EVENT, control),
        ] {
            conn.xtest_fake_input(kind, detail, 0, root, 0, 0, 0).unwrap().check().unwrap();
            conn.flush().unwrap();
        }
        let observed = receiver.recv_timeout(Duration::from_secs(3));
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
        assert!(matches!(observed, Ok(ShortcutEvent::Action(Action::StartStop))), "{observed:?}");
    }

    const MOCK_PORTAL: &str = r##"
import sys
from gi.repository import Gio, GLib
BUS = "org.freedesktop.portal.Desktop"
PATH = "/org/freedesktop/portal/desktop"
IFACE = "org.freedesktop.portal.GlobalShortcuts"
marker = sys.argv[1]
xml = """
<node>
 <interface name="org.freedesktop.portal.GlobalShortcuts">
  <method name="CreateSession"><arg type="a{sv}" direction="in"/><arg type="o" direction="out"/></method>
  <method name="BindShortcuts"><arg type="o" direction="in"/><arg type="a(sa{sv})" direction="in"/><arg type="s" direction="in"/><arg type="a{sv}" direction="in"/><arg type="o" direction="out"/></method>
 </interface>
 <interface name="org.freedesktop.portal.Session">
  <method name="Close"/>
 </interface>
</node>
"""
node = Gio.DBusNodeInfo.new_for_xml(xml)
conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
session = "/mock/contextclip/session"
def request_path(sender, options):
    return f"/org/freedesktop/portal/desktop/request/{sender[1:].replace('.', '_')}/{options['handle_token']}"
def activate(sender):
    conn.emit_signal(sender, PATH, IFACE, "Activated", GLib.Variant("(osta{sv})", (session, "start_stop", 0, {})))
    return False
def method_call(connection, sender, path, interface, method, params, invocation):
    values = params.unpack()
    if method == "CreateSession":
        returned = request_path(sender, values[0])
        invocation.return_value(GLib.Variant("(o)", (returned,)))
        connection.emit_signal(sender, returned, "org.freedesktop.portal.Request", "Response", GLib.Variant("(ua{sv})", (0, {"session_handle": GLib.Variant("o", session)})))
    elif method == "BindShortcuts":
        returned = request_path(sender, values[3])
        with open(marker, "a") as out:
            out.write("bind-ok\n")
        invocation.return_value(GLib.Variant("(o)", (returned,)))
        connection.emit_signal(sender, returned, "org.freedesktop.portal.Request", "Response", GLib.Variant("(ua{sv})", (0, {})))
        GLib.timeout_add(200, activate, sender)
    elif method == "Close":
        with open(marker, "a") as out:
            out.write("close-ok\n")
        invocation.return_value(None)
registration = conn.register_object(PATH, node.interfaces[0], method_call, None, None)
session_registration = conn.register_object(session, node.interfaces[1], method_call, None, None)
Gio.bus_own_name_on_connection(conn, BUS, Gio.BusNameOwnerFlags.REPLACE, None, None)
with open(marker, "w") as out:
    out.write("ready\n")
GLib.MainLoop().run()
"##;

    #[test]
    #[ignore = "requires an isolated D-Bus session and a strict synthetic portal"]
    fn wayland_portal_binds_and_receives_activation() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("portal-events");
        let mut mock = std::process::Command::new("python3")
            .args(["-c", MOCK_PORTAL]).arg(&marker)
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped())
            .spawn().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !marker.exists() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(marker.exists(), "mock portal did not start");
        let chord: Chord = "Ctrl+Alt+R".parse().unwrap();
        let bindings = [(Action::StartStop, chord)];
        let (events, receiver) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || portal_loop(&bindings, &events, stop))
        };
        let observed = receiver.recv_timeout(Duration::from_secs(5));
        stop.store(true, Ordering::Release);
        let result = worker.join().unwrap();
        let _ = mock.kill();
        let _ = mock.wait();
        assert!(matches!(observed, Ok(ShortcutEvent::Action(Action::StartStop))), "{observed:?}; {result:?}");
        assert_eq!(result, Ok(()));
        let events = std::fs::read_to_string(marker).unwrap();
        assert!(events.contains("bind-ok"), "{events}");
        assert!(events.contains("close-ok"), "{events}");
    }
}
