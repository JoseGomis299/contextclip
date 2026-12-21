//! Linux desktop source discovery and capture routing.
//!
//! X11 exposes monitor/window handles. Wayland deliberately exposes only a
//! portal choice: compositors do not permit global source enumeration, and the
//! user chooses the actual monitor or window in the system portal dialog.

use recorder_capture::{MonitorInfo, ScreenBounds, WindowInfo};
use recorder_interaction::Size;

use gtk::gdk::prelude::MonitorExt;

use crate::sources::{AudioOnlyMode, ScreenRect, Source, SourceKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopKind {
    X11,
    Wayland,
}

impl DesktopKind {
    pub fn from_env() -> Self {
        match std::env::var("CONTEXTCLIP_CAPTURE_BACKEND").ok().as_deref() {
            Some("wayland") => return Self::Wayland,
            Some("x11") => return Self::X11,
            _ => {}
        }
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty());
        let x11 = std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty());
        let wayland_session = std::env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind.eq_ignore_ascii_case("wayland"));
        if wayland && (!x11 || wayland_session) { Self::Wayland } else { Self::X11 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureRoute {
    Monitor,
    Window,
    Portal,
    AudioOnly,
}

pub fn capture_route(source: &Source, desktop: DesktopKind) -> CaptureRoute {
    if source.is_audio_only() {
        return CaptureRoute::AudioOnly;
    }
    if desktop == DesktopKind::Wayland {
        return CaptureRoute::Portal;
    }
    match source.kind {
        SourceKind::Monitor { .. } => CaptureRoute::Monitor,
        SourceKind::Window { .. } => CaptureRoute::Window,
        SourceKind::AudioOnly { .. } => unreachable!(),
    }
}

pub fn portal_source() -> Source {
    Source {
        handle: 0,
        name: "Desktop or window (desktop portal)".into(),
        kind: SourceKind::Monitor { primary: true },
        bounds: ScreenRect { x: 0, y: 0, width: 0, height: 0 },
    }
}

fn rect(bounds: ScreenBounds) -> ScreenRect {
    ScreenRect { x: bounds.x, y: bounds.y, width: bounds.width, height: bounds.height }
}

fn monitor_source(index: usize, monitor: MonitorInfo) -> Source {
    let digits: String = monitor.device.chars().rev().take_while(char::is_ascii_digit).collect();
    let number: String = digits.chars().rev().collect();
    let number = if number.is_empty() { (index + 1).to_string() } else { number };
    Source {
        handle: monitor.handle,
        name: format!("Monitor {number}"),
        kind: SourceKind::Monitor { primary: monitor.primary },
        bounds: rect(monitor.bounds),
    }
}

fn window_source(window: WindowInfo) -> Source {
    let process_name = (window.process_id != 0)
        .then(|| std::fs::read_to_string(format!("/proc/{}/comm", window.process_id)).ok())
        .flatten()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    Source {
        handle: window.handle,
        name: window.title,
        kind: SourceKind::Window { process_id: window.process_id, process_name },
        bounds: rect(window.bounds),
    }
}

pub fn desktop_sources() -> Vec<Source> {
    match DesktopKind::from_env() {
        DesktopKind::Wayland => vec![portal_source()],
        DesktopKind::X11 => {
            let monitors = recorder_capture::monitors().into_iter().enumerate()
                .map(|(index, monitor)| monitor_source(index, monitor));
            let own = std::process::id();
            let windows = recorder_capture::top_level_windows().into_iter()
                .filter(|window| window.process_id != own && !window.title.trim().is_empty())
                .map(window_source);
            monitors.chain(windows).collect()
        }
    }
}

pub fn selectable_sources(mut sources: Vec<Source>) -> Vec<Source> {
    sources.extend(AudioOnlyMode::ALL.map(Source::audio_only));
    sources
}

pub fn primary_source() -> Option<Source> {
    let sources = desktop_sources();
    sources.iter().find(|source| matches!(source.kind, SourceKind::Monitor { primary: true }))
        .cloned().or_else(|| sources.into_iter().next())
}

pub fn current_bounds(source: &Source, frame: Option<Size>) -> ScreenRect {
    if source.bounds.width != 0 && source.bounds.height != 0 {
        return source.bounds;
    }
    let fallback = frame.map(|size| ScreenRect { x: 0, y: 0, width: size.width(), height: size.height() })
        .or_else(primary_monitor_geometry)
        .unwrap_or(ScreenRect { x: 0, y: 0, width: 1, height: 1 });
    fallback
}

pub fn primary_monitor_geometry() -> Option<ScreenRect> {
    let display = gtk::gdk::Display::default()?;
    let monitor = display.primary_monitor().or_else(|| display.monitor(0))?;
    let geometry = monitor.geometry();
    Some(ScreenRect {
        x: geometry.x(), y: geometry.y(), width: geometry.width().max(1) as u32, height: geometry.height().max(1) as u32,
    })
}

pub fn screen_size() -> Size {
    primary_monitor_geometry()
        .and_then(|bounds| Size::new(bounds.width, bounds.height))
        .unwrap_or_else(|| Size::new(1, 1).expect("non-zero"))
}
