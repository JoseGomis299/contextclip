//! Win32 shell: hidden window, tray menu, global hotkeys and overlays.
//!
//! Every decision is delegated to the pure modules; this file only turns
//! window messages into their inputs and their outputs into pixels.

mod annotation;
mod camera;
pub mod control;
mod hooks;
mod layered;
mod processing;
mod agent_annotation;
mod agent_capture;
mod screenshot_notice;
mod setup;
mod tooltip;
mod tray;

use std::cell::RefCell;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
#[cfg(test)]
use std::time::Duration;

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, GetKeyState, HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, ReleaseCapture, SetCapture, TME_LEAVE,
    TRACKMOUSEEVENT, TrackMouseEvent, UnregisterHotKey, VIRTUAL_KEY, VK_CONTROL, VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CS_DBLCLKS, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    GetCursorPos, GetForegroundWindow, GetMessageW, GetSystemMetrics, HWND_TOPMOST, IDC_ARROW, IDC_CROSS, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS,
    IDC_SIZENWSE, IDC_SIZEWE, KillTimer, LoadCursorW, MA_NOACTIVATE, MENU_ITEM_FLAGS, MF_CHECKED, MF_DISABLED, MF_GRAYED,
    MF_POPUP, MF_SEPARATOR, MF_STRING, MSG, PostQuitMessage, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SetCursor,
    SetForegroundWindow, SetTimer, SetWindowPos, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, TPM_RETURNCMD, TrackPopupMenu, TranslateMessage, WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED,
    WM_CONTEXTMENU, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP, WM_CHAR, WM_KEYUP,
    WM_MOUSEWHEEL,
};
use windows::core::{Error, PCWSTR, Result, w};

use recorder_interaction::{PreviewPoint, PreviewRect, Size, render_trail};

use crate::camera::{CameraFrame, CameraHit, CameraLayerPool, CameraOverlayState, render_camera_window_into};
use crate::canvas::{BoardAction, CanvasKey, canvas_char, canvas_shortcut};
use crate::canvas_controls::PanelGrid;
use crate::config::{Action, Config};
use crate::control::{Decision, OneAtATime, RecordingMode};
use crate::desktop;
use crate::input_hud::{KeyToken, render_input_hud};
use crate::mapping::SourceMapping;
use crate::media::WindowsMedia;
use crate::overlay_workspace::{
    LifecycleAction, OverlayKind, OverlayWorkspace, WorkspaceInput, dual_render, map_trail_points,
};
use crate::picker::{PickerEvent, PickerSession, PickerStep};
use crate::remote_setup::{ConfirmedStart, SetupStore, mode_source, run_setup, time_left};
use crate::session::{Frame, Outcome, Phase, ProcessingUpdate, RecordingSession, Request};
use crate::sources::{AudioOnlyMode, ScreenRect, Source};
use crate::toolbar::{ToolbarItem, ToolbarSnapshot, ToolbarState, render_toolbar};
use crate::pixels::{compose_picker_window_into, update_picker_window};
use annotation::Canvas;
use camera::{CameraCapture, CameraDevice, list_cameras};
use control::{AppDecider, Answer, ControlPipe, RemoteJob, RemoteRequest, RemoteStart};
use hooks::{InputHooks, RawInput};
use layered::{Dib, Kind, Overlay};
use processing::ProcessingOverlay;
use screenshot_notice::ScreenshotNotice;
use tooltip::{Tooltip, screen_anchor};
use tray::Tray;

const SHELL_CLASS: PCWSTR = w!("ContextClipShell");
pub(crate) const OVERLAY_CLASS: PCWSTR = w!("ContextClipOverlay");
pub(crate) const TOOLBAR_CLASS: PCWSTR = w!("ContextClipToolbar");
pub(crate) const CAMERA_CLASS: PCWSTR = w!("ContextClipCamera");
pub(crate) const WM_TRAY: u32 = WM_APP + 1;
/// A recording request from the control pipe is waiting (see `control`).
pub(crate) const WM_REMOTE: u32 = WM_APP + 2;
const TRAIL_TIMER: usize = 1;
/// Polls the backend for notices (e.g. transcription finished in the background).
const NOTICE_TIMER: usize = 2;
/// Refreshes mouse-click ripples and pressed-key HUD while recording.
const INPUT_TIMER: usize = 3;
/// Refreshes the floating webcam window and video overlay (~30 fps).
const CAMERA_TIMER: usize = 4;
/// Flushes pending annotation pixels to the recorder (~30 fps).
const CANVAS_TIMER: usize = 5;
/// Temporary hotkey registered ONLY while the camera box is fullscreen so `Esc` always exits it.
const CAMERA_ESC_HOTKEY: i32 = 100;
const MK_LBUTTON: usize = 0x1;
const MK_SHIFT: usize = 0x4;
/// Menu ids of the source submenu entries start here.
const SOURCE_MENU_BASE: usize = 100;
/// Menu ids of the camera device submenu entries start here.
const CAMERA_MENU_BASE: usize = 1000;

pub(crate) fn instance() -> HINSTANCE {
    // SAFETY: querying the current module's handle has no preconditions.
    unsafe { GetModuleHandleW(None) }.map(|module| HINSTANCE(module.0)).unwrap_or_default()
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Appends to `%LOCALAPPDATA%\contextclip\recorder-app.log` and stderr.
pub fn log(line: &str) {
    eprintln!("{line}");
    let Some(dir) = std::env::var_os("LOCALAPPDATA").map(|root| PathBuf::from(root).join("contextclip")) else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("recorder-app.log"));
    if let Ok(mut file) = file {
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
        let _ = writeln!(file, "{seconds} {line}");
    }
}

/// `%APPDATA%\contextclip\config.toml`.
pub fn config_path() -> Option<PathBuf> {
    let appdata = PathBuf::from(std::env::var_os("APPDATA")?);
    let current = appdata.join("contextclip").join("config.toml");
    let legacy = appdata.join("video-prompting").join("config.toml");
    Some(if !current.exists() && legacy.exists() { legacy } else { current })
}

fn request_for(action: Action) -> Option<Request> {
    match action {
        Action::StartStop => Some(Request::ToggleRecording),
        Action::PauseResume => Some(Request::TogglePause),
        Action::Screenshot => Some(Request::Screenshot),
        Action::FreezeCanvas => Some(Request::ToggleFreeze),
        Action::CursorTrail => Some(Request::ToggleTrail),
        Action::InputOverlay => Some(Request::ToggleInputOverlay),
        Action::Camera => Some(Request::ToggleCamera),
        Action::AudioOnly => None,
    }
}

struct InputHud {
    overlay: Overlay,
    hooks: InputHooks,
}

struct Toolbar {
    tip: Tooltip, // Drop before its owning overlay.
    overlay: Overlay,
}

struct CameraWindow {
    overlay: Overlay,
    capture: CameraCapture,
    last_frame: Option<Arc<CameraFrame>>,
    last_seq: u64,
    esc_hotkey_registered: bool,
    /// Recycles the 1080p video layers composited per camera frame.
    layers: CameraLayerPool,
    /// A drag moved the box; the next camera tick sends it to the video.
    video_stale: bool,
}

struct Picker {
    overlay: Overlay,
    session: PickerSession,
    dib: Dib,
    needs_full_present: bool,
}

type AppSession = RecordingSession<WindowsMedia>;

struct App {
    hwnd: HWND,
    session: AppSession,
    config: Config,
    screen: Size,
    tray: Tray,
    overlays: OverlayWorkspace,
    trail: Option<Overlay>,
    input_hud: Option<InputHud>,
    toolbar: Option<Toolbar>,
    camera: Option<CameraWindow>,
    canvas: Option<Canvas>,
    picker: Option<Picker>,
    screenshot_notice: Option<ScreenshotNotice>,
    /// The source submenu's entries, in menu order.
    sources: Vec<Source>,
    /// The camera device submenu's entries, in menu order.
    cameras: Vec<CameraDevice>,
    /// Symbolic link of the selected webcam (`None` uses the first available camera).
    selected_camera: Option<String>,
    /// Remembers the last capture setup confirmed with Start across restarts.
    setup_store: SetupStore,
    /// Requests from the control pipe that need the recording library.
    remote: Option<mpsc::Receiver<RemoteJob>>,
    agent_capture: Option<agent_capture::AgentCapture>,
    processing: mpsc::Receiver<ProcessingUpdate>,
    processing_overlay: ProcessingOverlay,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs the shell until Quit. Blocks on the Win32 message loop. With
/// `control`, connected local MCP clients can request capture or retention pruning.
pub fn run(
    mut session: AppSession,
    control: Option<ControlPipe>,
    processing: mpsc::Receiver<ProcessingUpdate>,
) -> Result<()> {
    // SAFETY: plain Win32 calls with valid static arguments; the window
    // procedure is a `extern "system"` fn with the required signature.
    let hwnd = unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mut class = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance(), lpszClassName: SHELL_CLASS, ..Default::default() };
        RegisterClassW(&class);
        class.lpszClassName = OVERLAY_CLASS;
        class.hCursor = LoadCursorW(None, IDC_CROSS).unwrap_or_default();
        RegisterClassW(&class);
        class.lpszClassName = TOOLBAR_CLASS;
        class.hCursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        RegisterClassW(&class);
        class.lpszClassName = CAMERA_CLASS;
        class.style = CS_DBLCLKS;
        class.hCursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        RegisterClassW(&class);
        class.lpszClassName = screenshot_notice::CLASS;
        class.lpfnWndProc = Some(screenshot_notice::wndproc);
        class.style = Default::default();
        RegisterClassW(&class);
        CreateWindowExW(WS_EX_TOOLWINDOW, SHELL_CLASS, w!("ContextClip"), WS_POPUP, 0, 0, 0, 0, None, None, Some(instance()), None)?
    };
    // SAFETY: no preconditions.
    let (width, height) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let screen = Size::new(width.max(1) as u32, height.max(1) as u32).expect("non-zero");

    let mut warnings = Vec::new();
    let config = match config_path().map(|path| Config::load(&path)).unwrap_or_else(|| Ok(Config::default())) {
        Ok(config) => config,
        Err(error) => {
            warnings.push(format!("{error}; using default settings"));
            Config::default()
        }
    };
    for (index, action) in Action::ALL.into_iter().enumerate() {
        let chord = config.shortcut(action);
        let modifiers = HOT_KEY_MODIFIERS(chord.win32_modifiers()) | MOD_NOREPEAT;
        // SAFETY: `hwnd` is our live window; ids are unique per action.
        if let Err(error) = unsafe { RegisterHotKey(Some(hwnd), index as i32 + 1, modifiers, chord.virtual_key()) } {
            log(&format!("Shortcut {chord} for {} is taken by another app ({error})", action.key()));
        }
    }

    session.set_screen(screen);
    session.set_audio_settings(config.audio());
    session.set_video_settings(config.video());
    match desktop::primary_monitor() {
        Some(primary) => {
            if let Err(error) = session.select_source(primary) {
                warnings.push(format!("cannot select the primary monitor: {error}"));
            }
        }
        None => warnings.push("no monitor found to record".into()),
    }
    // SAFETY: timer on our own window, alive as long as the shell.
    unsafe { SetTimer(Some(hwnd), NOTICE_TIMER, 500, None) };
    let mut tray = Tray::add(hwnd, &session.tooltip());
    for warning in &warnings {
        log(warning);
    }
    if !warnings.is_empty() {
        tray.warn(&warnings.join("\n"));
    }
    log("shell started");
    let remote = control.map(|pipe| {
        let (jobs, remote) = mpsc::channel();
        pipe.spawn(OneAtATime::new(AppDecider { shell: hwnd.0 as isize, jobs }));
        log("control pipe: serving");
        remote
    });
    let app = App {
        hwnd,
        session,
        config,
        screen,
        tray,
        overlays: OverlayWorkspace::new(),
        trail: None,
        input_hud: None,
        toolbar: None,
        camera: None,
        canvas: None,
        picker: None,
        screenshot_notice: None,
        sources: Vec::new(),
        cameras: Vec::new(),
        selected_camera: None,
        setup_store: SetupStore::from_appdata(std::env::var_os("LOCALAPPDATA")),
        remote,
        agent_capture: None,
        processing,
        processing_overlay: ProcessingOverlay::default(),
    };
    APP.with(|cell| *cell.borrow_mut() = Some(app));

    let mut msg = MSG::default();
    // SAFETY: standard message loop on the thread that owns the windows.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    APP.with(|cell| cell.borrow_mut().take());
    Ok(())
}

/// Routes messages to the app. While the app is busy (a modal menu or
/// dialog, or a window being created or destroyed from inside a handler)
/// messages fall back to default handling instead of re-entering it.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let handled = APP.with(|cell| match cell.try_borrow_mut() {
        Ok(mut app) => app.as_mut().and_then(|app| app.on_message(hwnd, msg, wparam, lparam)),
        Err(_) => None,
    });
    // SAFETY: forwarding the exact arguments Windows passed in.
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

fn point(lparam: LPARAM) -> PreviewPoint {
    PreviewPoint { x: i32::from(lparam.0 as u16 as i16), y: i32::from((lparam.0 >> 16) as u16 as i16) }
}

fn track_mouse_leave(hwnd: HWND) {
    let mut track = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    // SAFETY: valid local TRACKMOUSEEVENT for our own overlay window.
    let _ = unsafe { TrackMouseEvent(&mut track) };
}

fn desktop_sources() -> Vec<Source> {
    let mut sources = desktop::monitor_sources();
    sources.extend(desktop::window_sources());
    sources
}

fn selectable_sources(mut sources: Vec<Source>) -> Vec<Source> {
    sources.extend(AudioOnlyMode::ALL.map(Source::audio_only));
    sources
}

#[cfg(test)]
#[test]
fn capture_choices_include_all_fixed_audio_modes_without_desktop_targets() {
    use crate::remote_setup::same_target;

    let choices = selectable_sources(Vec::new());
    let labels: Vec<_> = choices.iter().map(Source::label).collect();
    assert_eq!(labels, ["Audio only (microphone)", "Audio only (microphone + system)", "Audio only (system)"]);
    for (source, mode) in choices.iter().zip(AudioOnlyMode::ALL) {
        assert!(same_target(source, &Source::audio_only(mode)));
    }
}

#[cfg(test)]
#[test]
fn capture_choices_preserve_tray_source_order() {
    use crate::sources::SourceKind;

    let monitor = Source {
        handle: 1,
        name: "Display".into(),
        kind: SourceKind::Monitor { primary: true },
        bounds: ScreenRect { x: 0, y: 0, width: 1920, height: 1080 },
    };
    let mut window = monitor.clone();
    window.handle = 2;
    window.name = "Window".into();
    window.kind = SourceKind::Window { process_id: 3, process_name: None };
    let desktop = [monitor, window];
    let choices = selectable_sources(desktop.to_vec());
    assert_eq!(choices[..desktop.len()], desktop);
    assert_eq!(choices[desktop.len()..], AudioOnlyMode::ALL.map(Source::audio_only));
}

fn start_stop_menu_text(active: bool, source: Option<&Source>) -> String {
    if active {
        "Stop recording".into()
    } else if let Some(source) = source {
        // Win32 treats tabs as shortcut columns and ampersands as mnemonics.
        let source = source.label().replace(['\t', '\r', '\n'], " ").replace('&', "&&");
        format!("Start recording now: {source}")
    } else {
        "Start recording now".into()
    }
}

#[cfg(test)]
#[test]
fn tray_start_names_the_selected_source_and_starts_now() {
    let source = Source {
        handle: 2,
        name: "Notes & drafts".into(),
        kind: crate::sources::SourceKind::Window { process_id: 3, process_name: None },
        bounds: ScreenRect { x: 0, y: 0, width: 1920, height: 1080 },
    };
    assert_eq!(start_stop_menu_text(false, Some(&source)), "Start recording now: Notes && drafts");
    assert_eq!(start_stop_menu_text(false, Some(&Source::audio_only(AudioOnlyMode::System))), "Start recording now: Audio only (system)");
    assert_eq!(start_stop_menu_text(false, None), "Start recording now");
    assert_eq!(start_stop_menu_text(true, Some(&source)), "Stop recording");
}

/// See [`App::mapping`]; a free function so hot paths can borrow app fields disjointly.
fn source_mapping(session: &AppSession, screen: Size) -> SourceMapping {
    let frame = session.frame_size();
    let bounds = match session.selected_source() {
        Some(source) => desktop::current_bounds(source, frame),
        None => ScreenRect { x: 0, y: 0, width: screen.width(), height: screen.height() },
    };
    let shown = Size::new(bounds.width.max(1), bounds.height.max(1)).expect("non-zero");
    SourceMapping::new(bounds, frame.unwrap_or(shown))
}

/// Dispatch a request after any pending input that needs the pre-transition geometry.
fn dispatch_request<T>(
    app: &mut T, request: Request, canvas_open: bool,
    drain: impl FnOnce(&mut T), apply: impl FnOnce(&mut T, Request),
) {
    // The opening pencil down is already queued. Both opening and closing
    // drawing can move the toolbar, so classify it with the original bounds.
    if request == Request::ToggleFreeze || (canvas_open && request == Request::ToggleRecording) {
        drain(app);
    }
    apply(app, request);
}

#[cfg(test)]
#[test]
fn opening_drawing_drains_the_pencil_down_before_moving_the_bottom_toolbar() {
    use recorder_interaction::FramePoint;
    use recorder_library::{InputEventKind, MouseButtonKind};

    use crate::input_hud::MouseButton;
    use crate::overlay_workspace::DrainOutcome;
    use crate::toolbar::{DockEdge, ToolbarPlacement};

    struct Probe {
        workspace: OverlayWorkspace,
        pending: Vec<WorkspaceInput>,
        panel: Option<ScreenRect>,
    }
    impl Probe {
        fn drain(&mut self) -> DrainOutcome {
            let panel = self.panel;
            self.workspace.drain_input(std::mem::take(&mut self.pending), &mut |x, y| panel.is_some_and(|r| r.contains(x, y)),
                &mut |x, y| Some(FramePoint { x: x as u32, y: y as u32 }), Instant::now())
        }
    }

    let area = ScreenRect { x: 0, y: 0, width: 1920, height: 1040 };
    let mut toolbar = ToolbarState::new(area);
    toolbar.set_placement(ToolbarPlacement::Docked { edge: DockEdge::Bottom, offset: 810 });
    let original = toolbar.rect(area);
    assert_eq!(original.y, 994);
    let (x, y) = (935, 1017);
    let action = toolbar.hit(x - original.x, y - original.y).and_then(ToolbarItem::action).unwrap();
    let request = request_for(action).unwrap();
    assert_eq!(request, Request::ToggleFreeze);
    let click = WorkspaceInput::Click { x, y, button: MouseButton::Left };
    let mut workspace = OverlayWorkspace::new();
    workspace.open_toolbar(toolbar, original);
    let size = Size::new(area.width, area.height).unwrap();
    workspace.open_input_hud(SourceMapping::new(area, size));
    let mut probe = Probe { workspace, pending: vec![click.clone()], panel: None };
    let canvas_open = probe.workspace.canvas_open;

    // Drive the same pre-transition dispatch as App::request, substituting only
    // the hook queue and the recording session's freeze/window operations.
    dispatch_request(&mut probe, request, canvas_open, |probe| {
        let early = probe.drain();
        assert!(early.recorded_events.is_empty() && !early.hud_visible);
    }, |probe, _| {
        probe.workspace.canvas_open = true;
        let tb = probe.workspace.toolbar.as_mut().unwrap();
        let grid = PanelGrid::new(area);
        let room = grid.toolbar_area(area);
        tb.state.set_drawing_room(Some(room));
        tb.rect = tb.state.rect(room);
        let frame = Frame { id: 1, image: vec![], size, media_time: Duration::ZERO };
        let board = crate::canvas::Board::new(frame, size);
        let panel = grid.bounds(area, Some((&tb.state, tb.rect)), board.panel());
        probe.panel = Some(panel);
        assert_eq!(tb.rect.y, 910);
        assert!(!tb.rect.contains(x, y) && !panel.contains(x, y));
    });
    let after_opening = probe.drain();
    assert_eq!(after_opening.recorded_events, [], "pencil down leaked after toolbar relocation");
    assert!(!after_opening.hud_visible);
    probe.pending.push(click);
    let subsequent = probe.drain();
    assert!(subsequent.hud_visible && subsequent.hud_needs_draw);
    assert_eq!(subsequent.recorded_events, [InputEventKind::Click {
        button: MouseButtonKind::Left, x: x as u32, y: y as u32,
    }]);
}

impl App {
    fn on_message(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        if hwnd == self.hwnd {
            match msg {
                WM_HOTKEY => {
                    if wparam.0 == CAMERA_ESC_HOTKEY as usize {
                        self.route_camera_hotkey();
                    } else {
                        let action = *Action::ALL.get(wparam.0.wrapping_sub(1))?;
                        match request_for(action) {
                            Some(req) => self.request(req),
                            None => self.trigger_audio_only(),
                        }
                    }
                }
                WM_TRAY if matches!(lparam.0 as u32 & 0xFFFF, WM_RBUTTONUP | WM_LBUTTONUP | WM_CONTEXTMENU) => self.menu(),
                WM_TIMER if wparam.0 == TRAIL_TIMER => self.tick_trail(),
                WM_TIMER if wparam.0 == INPUT_TIMER => self.tick_input_hud(),
                WM_TIMER if wparam.0 == CAMERA_TIMER => self.tick_camera(),
                WM_TIMER if wparam.0 == CANVAS_TIMER => self.flush_canvas_marks(),
                WM_TIMER if wparam.0 == NOTICE_TIMER => {
                    self.poll_notices();
                    // Also catches a WM_REMOTE that arrived while a modal menu was open.
                    self.take_remote();
                }
                WM_REMOTE => self.take_remote(),
                _ => return None,
            }
        } else if self.toolbar.as_ref().is_some_and(|toolbar| toolbar.overlay.hwnd() == hwnd) {
            return self.toolbar_input(hwnd, msg, wparam, lparam);
        } else if self.camera.as_ref().is_some_and(|cam| cam.overlay.hwnd() == hwnd) {
            return self.camera_input(hwnd, msg, wparam, lparam);
        } else if self.canvas.as_ref().and_then(Canvas::panel_hwnd) == Some(hwnd) {
            return self.panel_input(hwnd, msg, wparam, lparam);
        } else if self.canvas.as_ref().is_some_and(|canvas| canvas.overlay.hwnd() == hwnd) {
            return self.canvas_input(hwnd, msg, wparam, lparam).then_some(LRESULT(0));
        } else if self.picker.as_ref().is_some_and(|picker| picker.overlay.hwnd() == hwnd) {
            return self.picker_input(hwnd, msg, wparam, lparam).then_some(LRESULT(0));
        } else if let Some(notice) = self.screenshot_notice.as_ref()
            && notice.hwnd() == hwnd && msg == WM_LBUTTONUP && notice.dismisses(point(lparam))
        {
            self.screenshot_notice = None;
        } else {
            return None;
        }
        Some(LRESULT(0))
    }

    fn warn(&mut self, message: &str) {
        log(message);
        self.tray.warn(message);
    }

    fn poll_notices(&mut self) {
        let now = Instant::now();
        if self.screenshot_notice.as_ref().is_some_and(|notice| notice.expired(now)) {
            self.screenshot_notice = None;
        }
        for update in self.processing.try_iter() {
            self.processing_overlay.update(update, now);
        }
        self.processing_overlay.sync(self.hwnd, now);
        for notice in self.session.take_notices() {
            self.warn(&notice);
        }
    }

    fn take_remote(&mut self) {
        while let Some(job) = self.remote.as_ref().and_then(|remote| remote.try_recv().ok()) {
            let decision = match job.request {
                RemoteRequest::Start(start) => {
                    let decision = self.remote_start(&start);
                    log(&format!("recording request from {:?}: {decision:?}", start.request.client));
                    decision
                }
                RemoteRequest::Capture(command, deadline) => self.remote_capture(command, deadline),
                RemoteRequest::Prune(deadline) => {
                    let decision = self.session.prune_recordings(
                        self.config.retention_days(), deadline,
                        |prompt, remaining| match control::ask(
                            "ContextClip: permanently delete recordings?",
                            prompt,
                            Some(["&Delete permanently", "&Cancel"]),
                            remaining,
                        ) {
                            Answer::Yes => Ok(()),
                            Answer::No => Err(Decision::Declined),
                            Answer::TimedOut => Err(Decision::TimedOut),
                        },
                    );
                    log(&format!("retention request: {decision:?}"));
                    decision
                }
            };
            let _ = job.reply.send(decision);
        }
    }

    /// Starts a local MCP recording, showing a source picker only for setup mode.
    fn remote_start(&mut self, job: &RemoteStart) -> Decision {
        if let Err(decision) = time_left(job.deadline, Instant::now(), self.session.state().phase) {
            return decision;
        }
        let plan = match self.prepare_remote_start(job) {
            Ok(start) => start.into_start_plan(),
            Err(decision) => return decision,
        };
        let mut warnings = Vec::new();
        let decision = self.session.start_remote(plan, &mut |message| warnings.push(message));
        for message in warnings {
            self.warn(&message);
        }
        self.sync_overlays();
        self.tray.update(self.session.state().phase, &self.session.tooltip());
        decision
    }

    fn prepare_remote_start(&mut self, job: &RemoteStart) -> std::result::Result<ConfirmedStart, Decision> {
        let selected = self.session.selected_source();
        if job.request.mode == RecordingMode::Setup {
            let sources = selectable_sources(desktop_sources());
            let hwnd = self.hwnd;
            return run_setup(
                &self.setup_store,
                &sources,
                selected,
                job.deadline,
                |initial, checks| setup::ask(
                    hwnd, &sources, initial, checks, job.deadline,
                    setup::PreviewCamera {
                        device: self.selected_camera.as_deref(),
                        placement: &|bounds| self.camera_initial_state(bounds).rect(),
                    },
                ),
                desktop_sources,
                Instant::now,
                &mut |line| log(&line),
            );
        }
        prepare_regular_start(job.request.mode, selected).inspect_err(|_| {
            self.warn("An AI assistant asked to start recording, but no source is selected. Choose one under Source in the tray menu, then ask again.");
        })
    }

    /// The selected source on screen now, and the frames it records (its
    /// on-screen size while idle). Overlays cover exactly these bounds.
    fn mapping(&self) -> SourceMapping {
        source_mapping(&self.session, self.screen)
    }

    fn request(&mut self, request: Request) {
        if request == Request::Screenshot && self.picker.is_some() {
            return;
        }
        dispatch_request(self, request, self.canvas.is_some(), Self::tick_input_hud, Self::apply_request);
    }

    fn apply_request(&mut self, request: Request) {
        if matches!(request, Request::Screenshot | Request::TogglePause | Request::ToggleRecording) {
            self.flush_canvas_marks();
        }
        match self.session.handle(request) {
            Ok(Outcome::Frozen(frame)) => self.open_canvas(frame),
            Ok(Outcome::PickRegion(frame)) => self.open_picker(frame),
            Ok(_) => {}
            Err(refusal) => self.warn(&format!("{request:?}: {refusal}")),
        }
        let state = self.session.state();
        log(&format!("{request:?} -> {state:?}"));
        self.sync_overlays();
        self.tray.update(state.phase, &self.session.tooltip());
        self.poll_notices();
    }

    fn sync_overlays(&mut self) {
        self.sync_agent_capture();
        let plan = self.overlays.reconcile(self.session.state());
        match plan.trail {
            LifecycleAction::Open => self.open_trail(),
            LifecycleAction::Close => self.close_trail(),
            LifecycleAction::Keep => {}
        }
        if plan.close_canvas {
            self.close_canvas();
            if plan.toolbar != LifecycleAction::Close {
                self.place_toolbar();
            }
        }
        if plan.close_picker {
            self.close_picker();
        }
        match plan.toolbar {
            LifecycleAction::Open => self.open_toolbar(),
            LifecycleAction::Close => self.close_toolbar(),
            LifecycleAction::Keep => {}
        }
        if plan.redraw_toolbar {
            self.redraw_toolbar();
        }
        match plan.input_hud {
            LifecycleAction::Open => self.open_input_hud(),
            LifecycleAction::Close => self.close_input_hud(),
            LifecycleAction::Keep => {}
        }
        match plan.camera {
            LifecycleAction::Open => self.open_camera(),
            LifecycleAction::Close => self.close_camera(),
            LifecycleAction::Keep => {}
        }
    }

    fn fail_overlay(&mut self, kind: OverlayKind, message: &str) {
        self.warn(message);
        let _ = self.session.handle(self.overlays.overlay_failed(kind));
        self.redraw_toolbar();
    }

    /// The "Source" submenu: monitors, windows, then audio-only modes; fixed while recording.
    fn source_menu(&mut self, active: bool) -> Option<windows::Win32::UI::WindowsAndMessaging::HMENU> {
        let desktop = desktop_sources();
        let audio_start = desktop.len();
        self.sources = selectable_sources(desktop);
        let selected = self.session.selected_source().map(|source| source.handle);
        // SAFETY: the submenu is owned by the parent menu once appended and
        // destroyed with it; labels are copied by `AppendMenuW`.
        unsafe {
            let menu = CreatePopupMenu().ok()?;
            for (index, source) in self.sources.iter().enumerate() {
                if index == audio_start && audio_start > 0 {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                }
                let mut flags: MENU_ITEM_FLAGS = MF_STRING;
                if active {
                    flags |= MF_GRAYED;
                }
                if Some(source.handle) == selected {
                    flags |= MF_CHECKED;
                }
                let text = wide(&source.label().replace('&', "&&"));
                let _ = AppendMenuW(menu, flags, SOURCE_MENU_BASE + index, PCWSTR(text.as_ptr()));
            }
            Some(menu)
        }
    }

    /// Shortcut `Ctrl+Alt+A`: when idle, lets the user pick which audio-only
    /// mode to record (microphone, microphone + system, or system only) and
    /// starts immediately; when recording, stops.
    fn trigger_audio_only(&mut self) {
        if self.session.state().phase != Phase::Idle {
            self.request(Request::ToggleRecording);
            return;
        }
        // SAFETY: modal popup menu created and destroyed here on the UI thread.
        let chosen = unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            for (index, mode) in AudioOnlyMode::ALL.into_iter().enumerate() {
                let text = wide(mode.name());
                let _ = AppendMenuW(menu, MF_STRING, index + 1, PCWSTR(text.as_ptr()));
            }
            let mut at = POINT::default();
            let _ = GetCursorPos(&mut at);
            let _ = SetForegroundWindow(self.hwnd);
            let chosen = TrackPopupMenu(menu, TPM_RETURNCMD, at.x, at.y, Some(0), self.hwnd, None).0;
            let _ = DestroyMenu(menu);
            chosen
        };
        let Some(&mode) = (chosen > 0).then(|| AudioOnlyMode::ALL.get((chosen - 1) as usize)).flatten() else {
            return;
        };
        if let Err(error) = self.session.select_source(Source::audio_only(mode)) {
            self.warn(&format!("cannot select {}: {error}", mode.name()));
            return;
        }
        self.request(Request::ToggleRecording);
    }

    fn choose_source(&mut self, index: usize) {
        let Some(source) = self.sources.get(index).cloned() else { return };
        let label = source.label();
        match self.session.select_source(source) {
            Ok(()) => log(&format!("source: {label}")),
            Err(error) => self.warn(&format!("cannot record {label}: {error}")),
        }
    }

    fn menu(&mut self) {
        let state = self.session.state();
        let active = state.phase != Phase::Idle;
        let label = |text: &str, action| format!("{text}\t{}", self.config.shortcut(action));
        let items = [
            (1, label(&start_stop_menu_text(active, self.session.selected_source()), Action::StartStop), true, false),
            (7, label("Record audio only…", Action::AudioOnly), !active, false),
            (2, label(if state.phase == Phase::Paused { "Resume" } else { "Pause" }, Action::PauseResume), active, false),
            (3, label("Screenshot", Action::Screenshot), state.phase == Phase::Recording && !state.audio_only, false),
            (4, label("Freeze canvas", Action::FreezeCanvas), active && !state.audio_only, state.frozen),
            (5, label("Cursor trail", Action::CursorTrail), !state.audio_only, state.trail),
            (6, label("Clicks & keys", Action::InputOverlay), !state.audio_only, state.input_overlay),
            (8, label("Camera", Action::Camera), !state.audio_only, state.camera),
        ];
        let sources = self.source_menu(active);
        let cameras = self.camera_menu();
        // SAFETY: the menu is created, shown modally and destroyed here; the
        // label buffers outlive `AppendMenuW`, which copies them.
        let chosen = unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            if let Some(sources) = sources {
                let _ = AppendMenuW(menu, MF_STRING | MF_POPUP, sources.0 as usize, w!("Source"));
            }
            if let Some(cameras) = cameras {
                let _ = AppendMenuW(menu, MF_STRING | MF_POPUP, cameras.0 as usize, w!("Camera device"));
            }
            if sources.is_some() || cameras.is_some() {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }
            for (id, text, enabled, checked) in &items {
                let mut flags: MENU_ITEM_FLAGS = MF_STRING;
                if !enabled {
                    flags |= MF_GRAYED;
                }
                if *checked {
                    flags |= MF_CHECKED;
                }
                let text = wide(text);
                let _ = AppendMenuW(menu, flags, *id, PCWSTR(text.as_ptr()));
            }
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            if let Some(result) = self.processing_overlay.last_result() {
                let text = wide(&format!("Last recording: {result}"));
                let _ = AppendMenuW(menu, MF_STRING | MF_DISABLED, 0, PCWSTR(text.as_ptr()));
            }
            if self.pending_agent_screenshot() {
                let _ = AppendMenuW(menu, MF_STRING, 10, w!("Discard pending AI screenshot"));
            }
            let _ = AppendMenuW(menu, MF_STRING, 9, w!("Quit"));
            let mut at = POINT::default();
            let _ = GetCursorPos(&mut at);
            let _ = SetForegroundWindow(self.hwnd);
            let chosen = TrackPopupMenu(menu, TPM_RETURNCMD, at.x, at.y, Some(0), self.hwnd, None).0;
            let _ = DestroyMenu(menu);
            chosen
        };
        match chosen {
            1 => self.request(Request::ToggleRecording),
            2 => self.request(Request::TogglePause),
            3 => self.request(Request::Screenshot),
            4 => self.request(Request::ToggleFreeze),
            5 => self.request(Request::ToggleTrail),
            6 => self.request(Request::ToggleInputOverlay),
            7 => self.trigger_audio_only(),
            8 => self.request(Request::ToggleCamera),
            10 if self.pending_agent_screenshot() => self.agent_capture = None,
            id if id >= CAMERA_MENU_BASE as i32 => self.choose_camera(id as usize - CAMERA_MENU_BASE),
            id if id >= SOURCE_MENU_BASE as i32 => self.choose_source(id as usize - SOURCE_MENU_BASE),
            9 => {
                if active {
                    self.request(Request::ToggleRecording);
                }
                self.session.wait_for_transcriptions();
                self.poll_notices();
                // SAFETY: ends this thread's message loop.
                unsafe { PostQuitMessage(0) };
            }
            _ => {}
        }
    }

    fn open_trail(&mut self) {
        let window = self.mapping();
        match Overlay::create(Kind::ClickThrough, window.bounds()) {
            Ok(overlay) => {
                self.trail = Some(overlay);
                self.overlays.open_trail(window);
                // SAFETY: timer on our own window, killed when the trail closes.
                unsafe { SetTimer(Some(self.hwnd), TRAIL_TIMER, 33, None) };
            }
            Err(error) => self.fail_overlay(OverlayKind::Trail, &format!("cannot show cursor trail: {error}")),
        }
    }

    fn close_trail(&mut self) {
        self.overlays.close_trail();
        if self.trail.take().is_some() {
            // SAFETY: the timer was set on our own window.
            let _ = unsafe { KillTimer(Some(self.hwnd), TRAIL_TIMER) };
        }
        self.session.update_trail(None);
    }

    fn tick_trail(&mut self) {
        if self.trail.is_none() {
            return;
        }
        let mut at = POINT::default();
        // SAFETY: writes into a local POINT.
        let cursor = unsafe { GetCursorPos(&mut at) }.is_ok().then_some((at.x, at.y));
        let now = Instant::now();
        let Some(visible) = self.overlays.tick_trail(cursor, now) else { return };
        // Only a trail with something to draw or clear pays for the source lookup.
        let video = self.mapping();
        let (Some(overlay), Some(trail_ws)) = (self.trail.as_mut(), self.overlays.trail.as_ref()) else {
            return;
        };
        let rendered = dual_render(visible, &trail_ws.window, overlay.size(), &video, |size, map| {
            let points = map_trail_points(&trail_ws.points, now, map);
            render_trail(&points, size)
        });
        if let Err(error) = overlay.present_layer(&rendered.window) {
            log(&format!("trail draw failed: {error}"));
        }
        self.session.update_trail(rendered.video);
    }

    fn work_area_for(&self, x: i32, y: i32) -> ScreenRect {
        desktop::work_area_at(x, y).unwrap_or(ScreenRect {
            x: 0,
            y: 0,
            width: self.screen.width(),
            height: self.screen.height(),
        })
    }

    fn monitor_bounds_for(&self, x: i32, y: i32) -> ScreenRect {
        desktop::monitor_bounds_at(x, y).unwrap_or(ScreenRect {
            x: 0,
            y: 0,
            width: self.screen.width(),
            height: self.screen.height(),
        })
    }

    fn camera_menu(&mut self) -> Option<windows::Win32::UI::WindowsAndMessaging::HMENU> {
        self.cameras = list_cameras();
        if self.cameras.is_empty() {
            return None;
        }
        let selected = self
            .selected_camera
            .as_deref()
            .or_else(|| self.cameras.first().map(|c| c.symbolic_link.as_str()));
        // SAFETY: menu is owned by parent menu once appended and destroyed with it.
        unsafe {
            let menu = CreatePopupMenu().ok()?;
            for (index, cam) in self.cameras.iter().enumerate() {
                let mut flags: MENU_ITEM_FLAGS = MF_STRING;
                if Some(cam.symbolic_link.as_str()) == selected {
                    flags |= MF_CHECKED;
                }
                let text = wide(&cam.name.replace('&', "&&"));
                let _ = AppendMenuW(menu, flags, CAMERA_MENU_BASE + index, PCWSTR(text.as_ptr()));
            }
            Some(menu)
        }
    }

    fn choose_camera(&mut self, index: usize) {
        let Some(cam) = self.cameras.get(index).cloned() else { return };
        log(&format!("camera device: {}", cam.name));
        self.selected_camera = Some(cam.symbolic_link);
        if self.camera.is_some() {
            self.close_camera();
            self.sync_overlays();
        }
    }

    fn close_camera(&mut self) {
        self.overlays.close_camera();
        if let Some(cam) = self.camera.take() {
            if cam.esc_hotkey_registered {
                // SAFETY: matches our `RegisterHotKey` for `CAMERA_ESC_HOTKEY`.
                let _ = unsafe { UnregisterHotKey(Some(self.hwnd), CAMERA_ESC_HOTKEY) };
            }
            // SAFETY: timer was set on our own window.
            let _ = unsafe { KillTimer(Some(self.hwnd), CAMERA_TIMER) };
        }
        self.session.update_camera(None);
    }

    fn camera_initial_state(&self, bounds: ScreenRect) -> CameraOverlayState {
        self.overlays.camera_initial_state(
            bounds,
            |x, y| self.work_area_for(x, y),
            |x, y| self.monitor_bounds_for(x, y),
        )
    }

    fn open_camera(&mut self) {
        if self.camera.is_some() {
            return;
        }
        let capture = match CameraCapture::start(self.selected_camera.clone()) {
            Ok(capture) => capture,
            Err(error) => {
                self.fail_overlay(OverlayKind::Camera, &format!("cannot start camera: {error}"));
                return;
            }
        };
        let cam_state = self.camera_initial_state(self.mapping().bounds());
        let rect = cam_state.rect();
        match Overlay::create(Kind::Camera, rect) {
            Ok(overlay) => {
                self.overlays.open_camera(cam_state);
                self.camera = Some(CameraWindow {
                    overlay,
                    capture,
                    last_frame: None,
                    last_seq: 0,
                    esc_hotkey_registered: false,
                    layers: CameraLayerPool::default(),
                    video_stale: false,
                });
                self.redraw_camera(true);
                // SAFETY: timer on our own window, killed in `close_camera`.
                unsafe { SetTimer(Some(self.hwnd), CAMERA_TIMER, 33, None) };
            }
            Err(error) => {
                self.fail_overlay(OverlayKind::Camera, &format!("cannot show camera window: {error}"));
            }
        }
    }

    fn tick_camera(&mut self) {
        let runtime_error = self.camera.as_ref().and_then(|cam| cam.capture.take_error());
        if let Some(error) = runtime_error {
            self.close_camera();
            self.fail_overlay(OverlayKind::Camera, &error);
            return;
        }
        let Some((seq, frame)) = self.camera.as_ref().map(|cam| cam.capture.latest_frame()) else { return };
        let changed = self.camera.as_mut().is_some_and(|cam| {
            if seq != cam.last_seq && frame.is_some() {
                cam.last_seq = seq;
                cam.last_frame = frame;
                true
            } else {
                false
            }
        });
        if changed {
            self.redraw_camera(true);
        } else if self.camera.as_ref().is_some_and(|cam| cam.video_stale) {
            self.push_camera_video();
        }
    }

    fn redraw_camera(&mut self, update_video: bool) {
        let (Some(cam), Some(cam_ws)) = (self.camera.as_mut(), self.overlays.camera.as_ref()) else { return };
        let rect = cam_ws.state.rect();
        let fullscreen = cam_ws.state.is_fullscreen();
        cam.overlay.set_bounds(rect);
        let (size, frame, hovered) = (cam.overlay.size(), cam.last_frame.as_deref(), cam_ws.hovered);
        let drawn = cam.overlay.present_with(|pixels| render_camera_window_into(frame, size, fullscreen, hovered, pixels));
        if let Err(error) = drawn {
            log(&format!("camera draw failed: {error}"));
        }
        if update_video {
            self.push_camera_video();
        }
    }

    /// Composites the latest camera frame at the box's place into the video.
    fn push_camera_video(&mut self) {
        let video = self.mapping();
        let (Some(cam), Some(cam_ws)) = (self.camera.as_mut(), self.overlays.camera.as_ref()) else { return };
        cam.video_stale = false;
        let Some(frame) = cam.last_frame.clone() else { return };
        let layer = cam.layers.composite(&frame, cam_ws.state.rect(), cam_ws.state.is_fullscreen(), &video);
        let previous = self.session.update_camera(layer);
        cam.layers.recycle(previous);
    }

    fn set_camera_esc_hotkey(&mut self, enable: bool) {
        let Some(cam) = self.camera.as_mut() else { return };
        if enable && !cam.esc_hotkey_registered {
            // SAFETY: registered on our own shell HWND and unregistered on fullscreen exit / camera close.
            if unsafe { RegisterHotKey(Some(self.hwnd), CAMERA_ESC_HOTKEY, MOD_NOREPEAT, VK_ESCAPE.0 as u32) }
                .is_ok()
            {
                cam.esc_hotkey_registered = true;
            }
        } else if !enable && cam.esc_hotkey_registered {
            // SAFETY: matches our `RegisterHotKey` above.
            let _ = unsafe { UnregisterHotKey(Some(self.hwnd), CAMERA_ESC_HOTKEY) };
            cam.esc_hotkey_registered = false;
        }
    }

    // The existing fullscreen camera registration can intercept Escape before
    // WM_KEYDOWN. Give it to the interactive window that actually has focus.
    fn route_camera_hotkey(&mut self) {
        // SAFETY: this reads the current foreground window without activating anything.
        let foreground = unsafe { GetForegroundWindow() };
        let escape = WPARAM(VK_ESCAPE.0 as usize);
        if self.picker.as_ref().is_some_and(|picker| picker.overlay.hwnd() == foreground) {
            self.picker_input(foreground, WM_KEYDOWN, escape, LPARAM(0));
        } else if self.canvas.as_ref().is_some_and(|canvas| canvas.overlay.hwnd() == foreground) {
            self.canvas_input(foreground, WM_KEYDOWN, escape, LPARAM(0));
        } else {
            self.exit_camera_fullscreen();
        }
    }

    fn exit_camera_fullscreen(&mut self) {
        let Some(rect) = self.overlays.camera.as_ref().map(|cam| cam.state.rect()) else { return };
        let bounds = self.monitor_bounds_for(rect.x + rect.width as i32 / 2, rect.y + rect.height as i32 / 2);
        let exited = self.overlays.camera.as_mut().is_some_and(|cam| cam.state.exit_fullscreen(bounds));
        if exited {
            self.set_camera_esc_hotkey(false);
            self.redraw_camera(true);
        }
    }

    fn camera_input(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM, _lparam: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_MOUSEACTIVATE => {
                // Keep PiP dragging/resizing non-focus-stealing; fullscreen activates on double-click for Esc.
                if self.overlays.camera.as_ref().is_some_and(|cam| !cam.state.is_fullscreen()) {
                    return Some(LRESULT(MA_NOACTIVATE as isize));
                }
                None
            }
            WM_SETCURSOR => {
                let mut pt = POINT::default();
                // SAFETY: writes into a local POINT.
                let _ = unsafe { GetCursorPos(&mut pt) };
                let hit = self.overlays.camera.as_ref().and_then(|cam| cam.state.hit_test(pt.x, pt.y));
                let cursor_id = match hit {
                    Some(CameraHit::TopLeft | CameraHit::BottomRight) => IDC_SIZENWSE,
                    Some(CameraHit::TopRight | CameraHit::BottomLeft) => IDC_SIZENESW,
                    Some(CameraHit::Left | CameraHit::Right) => IDC_SIZEWE,
                    Some(CameraHit::Top | CameraHit::Bottom) => IDC_SIZENS,
                    Some(CameraHit::Body) => {
                        if self.overlays.camera.as_ref().is_some_and(|cam| cam.state.is_fullscreen()) {
                            IDC_ARROW
                        } else {
                            IDC_SIZEALL
                        }
                    }
                    None => IDC_ARROW,
                };
                // SAFETY: loading a system cursor and setting it during `WM_SETCURSOR`.
                unsafe {
                    if let Ok(cursor) = LoadCursorW(None, cursor_id) {
                        let _ = SetCursor(Some(cursor));
                    }
                }
                Some(LRESULT(1))
            }
            WM_LBUTTONDBLCLK => {
                let mut pt = POINT::default();
                // SAFETY: writes into a local POINT.
                let _ = unsafe { GetCursorPos(&mut pt) };
                let bounds = self.monitor_bounds_for(pt.x, pt.y);
                let now_fullscreen = self.overlays.camera.as_mut().is_some_and(|cam| cam.state.toggle_fullscreen(bounds));
                self.set_camera_esc_hotkey(now_fullscreen);
                self.redraw_camera(true);
                if now_fullscreen
                    && let Some(cam) = self.camera.as_ref()
                {
                    cam.overlay.focus();
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                let mut pt = POINT::default();
                // SAFETY: writes into a local POINT.
                let _ = unsafe { GetCursorPos(&mut pt) };
                let started = self.overlays.camera.as_mut().is_some_and(|cam| {
                    let hit = cam.state.begin_pointer(pt.x, pt.y);
                    hit.is_some() && cam.state.is_interacting()
                });
                if started {
                    // SAFETY: capturing the pointer for our own camera window.
                    unsafe { SetCapture(hwnd) };
                }
                Some(LRESULT(0))
            }
            WM_MOUSEMOVE => {
                let mut pt = POINT::default();
                // SAFETY: writes into a local POINT.
                let _ = unsafe { GetCursorPos(&mut pt) };
                let interacting = self.overlays.camera.as_ref().is_some_and(|cam| cam.state.is_interacting());
                if interacting {
                    let bounds = self.monitor_bounds_for(pt.x, pt.y);
                    let moved = self.overlays.camera.as_mut().is_some_and(|cam| cam.state.move_pointer(pt.x, pt.y, bounds));
                    if moved {
                        // The window follows every move; the 1080p video layer
                        // follows at the camera timer's pace (`tick_camera`).
                        self.redraw_camera(false);
                        if let Some(cam) = self.camera.as_mut() {
                            cam.video_stale = true;
                        }
                    }
                } else {
                    let changed = self.overlays.camera.as_mut().is_some_and(|cam| {
                        let next = cam.state.hit_test(pt.x, pt.y);
                        if next != cam.hovered {
                            cam.hovered = next;
                            true
                        } else {
                            false
                        }
                    });
                    if changed {
                        track_mouse_leave(hwnd);
                        self.redraw_camera(false);
                    }
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                if let Some(cam) = self.overlays.camera.as_mut()
                    && cam.hovered.take().is_some()
                {
                    self.redraw_camera(false);
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let ended = self.overlays.camera.as_mut().is_some_and(|cam| cam.state.end_pointer());
                if ended {
                    // SAFETY: releases capture taken on button down.
                    let _ = unsafe { ReleaseCapture() };
                    if let Some(cam) = self.overlays.camera.as_ref()
                        && !cam.state.is_fullscreen()
                    {
                        self.overlays.last_camera_rect = Some(cam.state.rect());
                    }
                }
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                if let Some(cam) = self.overlays.camera.as_mut() {
                    cam.state.end_pointer();
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN if wparam.0 == usize::from(VK_ESCAPE.0) => {
                self.exit_camera_fullscreen();
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    fn open_toolbar(&mut self) {
        if self.toolbar.is_some() {
            return;
        }
        let bounds = self.mapping().bounds();
        let area = self.work_area_for(bounds.x + bounds.width as i32 / 2, bounds.y + bounds.height as i32 / 2);
        let toolbar_state = ToolbarState::new(area);
        let rect = toolbar_state.rect(area);
        match Overlay::create(Kind::Toolbar, rect) {
            Ok(overlay) => {
                self.overlays.open_toolbar(toolbar_state, rect);
                self.toolbar = Some(Toolbar { tip: Tooltip::default(), overlay });
            }
            Err(error) => {
                self.warn(&format!("cannot show recording toolbar: {error}"));
            }
        }
    }

    fn toolbar_area(&mut self, x: i32, y: i32) -> ScreenRect {
        let area = self.work_area_for(x, y);
        let room = self.canvas.is_some().then(|| PanelGrid::new(area).toolbar_area(area));
        if let Some(tb) = self.overlays.toolbar.as_mut() {
            tb.state.set_drawing_room(room);
        }
        room.unwrap_or(area)
    }

    fn place_toolbar(&mut self) {
        if let Some(tb) = self.overlays.toolbar.as_ref() {
            let rect = tb.rect;
            let area = self.toolbar_area(rect.x + rect.width as i32 / 2, rect.y + rect.height as i32 / 2);
            if let (Some(tb), Some(native)) = (self.overlays.toolbar.as_mut(), self.toolbar.as_mut()) {
                tb.rect = tb.state.rect(area);
                native.overlay.set_bounds(tb.rect);
            }
        }
        self.redraw_toolbar();
    }

    fn close_toolbar(&mut self) {
        self.overlays.close_toolbar();
        self.toolbar = None;
    }

    fn redraw_toolbar(&mut self) {
        let state = self.session.state();
        let (Some(toolbar), Some(tb_ws)) = (self.toolbar.as_mut(), self.overlays.toolbar.as_ref()) else { return };
        let snapshot = ToolbarSnapshot {
            phase: state.phase,
            frozen: state.frozen,
            trail: state.trail,
            input_overlay: state.input_overlay,
            camera: state.camera,
            audio_only: state.audio_only,
            hovered: tb_ws.hovered,
        };
        let target = tb_ws.hovered.and_then(|hovered| {
            let (item, rect) = tb_ws.state.items().find(|(item, _)| *item == hovered)?;
            Some((screen_anchor(tb_ws.rect, rect), item.tooltip(snapshot, &self.config)))
        });
        let layer = render_toolbar(tb_ws.state.orientation(), snapshot);
        if let Err(error) = toolbar.overlay.present_layer(&layer) {
            log(&format!("toolbar draw failed: {error}"));
        }
        self.refresh_canvas_panel();
        // Show after both control overlays so neither can cover the popup on first paint.
        if let Some(toolbar) = &mut self.toolbar {
            if let Some((anchor, text)) = target {
                if let Err(error) = toolbar.tip.show(toolbar.overlay.hwnd(), anchor, &text) {
                    log(&format!("cannot show toolbar tooltip: {error}"));
                }
            } else {
                toolbar.tip.hide();
            }
        }
    }

    fn toolbar_input(&mut self, hwnd: HWND, msg: u32, _wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_MOUSEACTIVATE => return Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_LBUTTONDOWN => {
                let local = point(lparam);
                let hit = self.overlays.toolbar.as_ref().and_then(|tb| tb.state.hit(local.x, local.y));
                if hit == Some(ToolbarItem::Handle) {
                    let mut pt = POINT::default();
                    // SAFETY: writes into a local POINT.
                    let _ = unsafe { GetCursorPos(&mut pt) };
                    let area = self.toolbar_area(pt.x, pt.y);
                    if let Some(tb) = self.overlays.toolbar.as_mut() {
                        tb.state.begin_drag(pt.x, pt.y, area);
                        tb.hovered = None;
                    }
                    self.redraw_toolbar();
                    // SAFETY: capturing the pointer for our own toolbar window.
                    unsafe { SetCapture(hwnd) };
                } else if let Some(action) = hit.and_then(ToolbarItem::action)
                    && (!self.session.state().audio_only || matches!(action, Action::PauseResume | Action::StartStop))
                    && let Some(request) = request_for(action)
                {
                    self.request(request);
                }
            }
            WM_MOUSEMOVE => {
                let dragging = self.overlays.toolbar.as_ref().is_some_and(|tb| tb.state.is_dragging());
                if dragging {
                    if self.canvas.is_some() { self.tick_input_hud(); }
                    let mut pt = POINT::default();
                    // SAFETY: writes into a local POINT.
                    let _ = unsafe { GetCursorPos(&mut pt) };
                    let area = self.toolbar_area(pt.x, pt.y);
                    if let (Some(tb_ws), Some(tb)) = (self.overlays.toolbar.as_mut(), self.toolbar.as_mut()) {
                        let rect = tb_ws.state.drag_to(pt.x, pt.y, area);
                        tb_ws.rect = rect;
                        tb.overlay.set_bounds(rect);
                    }
                    self.redraw_toolbar();
                } else {
                    let local = point(lparam);
                    let changed = self.overlays.toolbar.as_mut().is_some_and(|tb| {
                        let next = tb.state.hit(local.x, local.y);
                        if next != tb.hovered {
                            tb.hovered = next;
                            true
                        } else {
                            false
                        }
                    });
                    if changed {
                        track_mouse_leave(hwnd);
                        self.redraw_toolbar();
                    }
                }
            }
            WM_MOUSELEAVE => {
                if let Some(tb) = self.overlays.toolbar.as_mut()
                    && tb.hovered.take().is_some()
                {
                    self.redraw_toolbar();
                }
            }
            WM_LBUTTONUP | WM_CAPTURECHANGED => {
                let dragging = self.overlays.toolbar.as_ref().is_some_and(|tb| tb.state.is_dragging());
                if dragging {
                    let mut pt = POINT::default();
                    // SAFETY: writes into a local POINT.
                    let _ = unsafe { GetCursorPos(&mut pt) };
                    let area = self.toolbar_area(pt.x, pt.y);
                    if let (Some(tb_ws), Some(tb)) = (self.overlays.toolbar.as_mut(), self.toolbar.as_mut()) {
                        let rect = tb_ws.state.end_drag(pt.x, pt.y, area);
                        tb_ws.rect = rect;
                        tb.overlay.set_bounds(rect);
                    }
                    if msg == WM_LBUTTONUP {
                        // SAFETY: releases capture taken on handle press.
                        let _ = unsafe { ReleaseCapture() };
                    }
                    self.redraw_toolbar();
                }
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }

    fn open_input_hud(&mut self) {
        if self.input_hud.is_some() {
            return;
        }
        let window = self.mapping();
        let started = Overlay::create(Kind::ClickThrough, window.bounds())
            .and_then(|overlay| InputHooks::install().map(|hooks| (overlay, hooks)));
        match started {
            Ok((overlay, hooks)) => {
                self.overlays.open_input_hud(window);
                self.input_hud = Some(InputHud { overlay, hooks });
                // SAFETY: timer on our own window, killed when input HUD closes.
                unsafe { SetTimer(Some(self.hwnd), INPUT_TIMER, 33, None) };
            }
            Err(error) => {
                self.fail_overlay(OverlayKind::InputHud, &format!("cannot show clicks and keys overlay: {error}"));
            }
        }
    }

    fn close_input_hud(&mut self) {
        self.overlays.close_input_hud();
        if self.input_hud.take().is_some() {
            // SAFETY: timer was set on our own window.
            let _ = unsafe { KillTimer(Some(self.hwnd), INPUT_TIMER) };
        }
        self.session.update_input_hud(None);
    }

    fn tick_input_hud(&mut self) {
        let Some(hud) = self.input_hud.as_mut() else { return };
        // Escape is a UI action in the focused canvas, not part of the recording HUD.
        // SAFETY: reads the foreground window without changing focus.
        let canvas_focused = self.canvas.as_ref().is_some_and(|canvas| {
            canvas.overlay.hwnd() == unsafe { GetForegroundWindow() }
        });
        let drained: Vec<WorkspaceInput> = hud
            .hooks
            .drain()
            .into_iter()
            .filter_map(|raw| match raw {
                RawInput::Click { x, y, button } => Some(WorkspaceInput::Click { x, y, button }),
                RawInput::Key(KeyToken::Special(label)) if canvas_focused && label == "Esc" => None,
                RawInput::Key(token) => Some(WorkspaceInput::Key(token)),
            })
            .collect();
        let now = Instant::now();
        let screen = self.screen;
        let session = &mut self.session;
        let canvas = self.canvas.as_ref();
        let mut canvas_controls_hit = |x, y| canvas.is_some_and(|canvas| canvas.panel_covers(x, y));
        let mut video: Option<SourceMapping> = None;
        let mut to_frame = |x: i32, y: i32| {
            video.get_or_insert_with(|| source_mapping(session, screen)).to_frame(x, y)
        };
        let outcome = self.overlays.drain_input(drained, &mut canvas_controls_hit, &mut to_frame, now);
        for event in outcome.recorded_events {
            session.record_input_event(event);
        }
        if !outcome.hud_needs_draw {
            return;
        }
        let video = video.unwrap_or_else(|| source_mapping(session, screen));
        let (Some(hud_hw), Some(hud_ws)) = (self.input_hud.as_mut(), self.overlays.input_hud.as_ref()) else {
            return;
        };
        let rendered = dual_render(outcome.hud_visible, &hud_ws.window, hud_hw.overlay.size(), &video, |size, map| {
            render_input_hud(&hud_ws.state, now, size, map)
        });
        if let Err(error) = hud_hw.overlay.present_layer(&rendered.window) {
            log(&format!("input hud draw failed: {error}"));
        }
        self.session.update_input_hud(rendered.video);
    }

    fn open_canvas(&mut self, frame: Frame) {
        let started = Overlay::create(Kind::Interactive, self.mapping().bounds())
            .and_then(|overlay| Canvas::new(overlay, frame))
            .and_then(|canvas| {
                // SAFETY: timer on our own window, killed when the canvas closes.
                if unsafe { SetTimer(Some(self.hwnd), CANVAS_TIMER, 33, None) } == 0 {
                    return Err(Error::from_win32());
                }
                Ok(canvas)
            });
        match started {
            Ok(canvas) => {
                self.canvas = Some(canvas);
                self.overlays.canvas_open = true;
                self.place_toolbar();
                if let Some(picker) = self.picker.as_ref() {
                    let _ = raise_overlay(picker.overlay.hwnd());
                } else {
                    self.focus_canvas();
                }
            }
            Err(error) => {
                self.fail_overlay(OverlayKind::Canvas, &format!("cannot show canvas: {error}"));
            }
        }
    }

    fn refresh_canvas_panel(&mut self) {
        if self.canvas.is_none() || self.picker.is_some() { return; }
        let toolbar = self.overlays.toolbar.as_ref();
        let base = toolbar.map_or_else(|| self.mapping().bounds(), |toolbar| toolbar.rect);
        let area = self.work_area_for(base.x + base.width as i32 / 2, base.y + base.height as i32 / 2);
        let canvas = self.canvas.as_mut().expect("canvas active");
        if let Err(error) = canvas.present_panel(area, toolbar.map(|tb| (&tb.state, tb.rect))) {
            log(&format!("drawing panel failed: {error}"));
        }
        canvas.update_tip(&self.config);
    }

    fn raise_canvas_controls(&self) {
        if self.picker.is_some() { return; }
        if let Some(toolbar) = self.toolbar.as_ref() {
            let _ = raise_overlay(toolbar.overlay.hwnd());
        }
        if let Some(canvas) = self.canvas.as_ref() {
            if let Some(panel) = canvas.panel_hwnd() {
                let _ = raise_overlay(panel);
            }
            canvas.raise_tip();
        }
        if let Some(toolbar) = self.toolbar.as_ref() {
            toolbar.tip.raise();
        }
    }

    fn focus_canvas(&mut self) {
        if let Some(canvas) = self.canvas.as_ref() {
            canvas.overlay.focus();
            self.refresh_canvas_panel();
            self.raise_canvas_controls();
        }
    }

    fn close_canvas(&mut self) {
        self.overlays.canvas_open = false;
        if let Some(canvas) = self.canvas.take() {
            // SAFETY: the timer belongs to our shell; release only the canvas's own capture.
            unsafe {
                let _ = KillTimer(Some(self.hwnd), CANVAS_TIMER);
                if GetCapture() == canvas.overlay.hwnd() {
                    let _ = ReleaseCapture();
                }
            }
        }
    }

    fn flush_canvas_marks(&mut self) {
        if let Some(marks) = self.canvas.as_mut().and_then(Canvas::take_recording_update) {
            self.session.update_marks(marks);
        }
    }

    fn finish_control(&mut self, action: BoardAction) {
        match action {
            BoardAction::Close => self.request(Request::ToggleFreeze),
            BoardAction::MarksChanged => {
                self.present_canvas();
                self.flush_canvas_marks();
            }
            BoardAction::Keep => self.present_canvas(),
        }
    }

    fn panel_input(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let at = point(lparam);
        match msg {
            WM_MOUSEACTIVATE => return Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_LBUTTONDOWN => {
                // Drain before a choice can remove its dropdown from hit-testing.
                self.tick_input_hud();
                self.focus_canvas();
                let action = self.canvas.as_mut()?.press_panel(at);
                self.finish_control(action);
            }
            WM_MOUSEMOVE => {
                track_mouse_leave(hwnd);
                let canvas = self.canvas.as_mut()?;
                let item = canvas.panel_hit(at);
                if item.is_none() {
                    canvas.board.hover(None);
                }
                canvas.board.hover_control(item);
                self.present_canvas();
            }
            WM_MOUSELEAVE => {
                self.canvas.as_mut()?.board.hover_control(None);
                self.refresh_canvas_panel();
            }
            WM_MOUSEWHEEL => {
                self.canvas.as_mut()?.board.wheel(i32::from((wparam.0 >> 16) as u16 as i16));
                self.refresh_canvas_panel();
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }

    fn present_canvas(&mut self) {
        if let Some(canvas) = self.canvas.as_mut()
            && let Err(error) = canvas.present()
        {
            log(&format!("canvas draw failed: {error}"));
        }
        if self.canvas.as_ref().is_some_and(Canvas::panel_dirty) {
            self.refresh_canvas_panel();
        }
    }

    fn canvas_input(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
        let at = point(lparam);
        if msg == WM_ACTIVATE {
            if wparam.0 & 0xFFFF != 0 {
                self.raise_canvas_controls();
            } else if let Some(canvas) = self.canvas.as_mut() {
                canvas.hide_tip();
            }
            return false;
        }
        if (msg == WM_LBUTTONDOWN || msg == WM_KEYDOWN)
            && self.canvas.as_ref().is_some_and(|canvas| canvas.board.panel().menu.is_some())
        {
            self.tick_input_hud();
        }
        let Some(canvas) = self.canvas.as_mut() else { return false };
        // Mouse messages carry the modifier state; key messages read it.
        let shift = wparam.0 & MK_SHIFT != 0;
        // SAFETY: reads keyboard state; no preconditions.
        let down = |key: VIRTUAL_KEY| unsafe { GetKeyState(i32::from(key.0)) } < 0;
        let repeat = (lparam.0 as u32 & (1 << 30)) != 0;
        let mut flush = false;
        match msg {
            WM_LBUTTONDOWN => {
                // SAFETY: capture and ownership check on our UI thread.
                unsafe {
                    SetCapture(hwnd);
                    if GetCapture() == hwnd {
                        canvas.board.begin(at, shift);
                    }
                }
            }
            WM_MOUSEMOVE if wparam.0 & MK_LBUTTON != 0 && unsafe { GetCapture() } == hwnd => canvas.board.drag(at, shift),
            WM_MOUSEMOVE => {
                track_mouse_leave(hwnd);
                canvas.board.hover(Some(at));
            }
            WM_MOUSELEAVE => canvas.board.hover(None),
            WM_LBUTTONUP => {
                // SAFETY: checking capture for this UI thread has no preconditions.
                if unsafe { GetCapture() } != hwnd {
                    return true;
                }
                canvas.board.release(Some(at), shift);
                // SAFETY: the canvas still owns the capture taken on button down.
                let _ = unsafe { ReleaseCapture() };
                flush = true;
            }
            WM_CAPTURECHANGED => {
                canvas.board.release(None, false);
                flush = true;
            }
            // Each notch steps the size; the high word is the signed delta.
            WM_MOUSEWHEEL => canvas.board.wheel(i32::from((wparam.0 >> 16) as u16 as i16)),
            WM_KEYDOWN | WM_KEYUP if wparam.0 == usize::from(VK_SHIFT.0) => canvas.board.set_shift(msg == WM_KEYDOWN),
            WM_KEYDOWN if wparam.0 == usize::from(VK_TAB.0) && !down(VK_CONTROL) => {
                canvas.board.focus_control(down(VK_SHIFT));
            }
            WM_KEYDOWN if [VK_LEFT.0, VK_RIGHT.0].contains(&(wparam.0 as u16)) && !down(VK_CONTROL) => {
                let step = if wparam.0 == usize::from(VK_LEFT.0) { -1 } else { 1 };
                if !canvas.board.step_channel(step) { return false; }
            }
            WM_KEYDOWN if [VK_RETURN.0, VK_SPACE.0].contains(&(wparam.0 as u16)) && !down(VK_CONTROL) => {
                if !repeat {
                    let action = canvas.board.activate_control();
                    self.finish_control(action);
                }
                return true;
            }
            WM_KEYDOWN => {
                let Some(key) = canvas_shortcut(wparam.0 as u32, down(VK_CONTROL), down(VK_SHIFT)) else { return false };
                if key == CanvasKey::Escape {
                    if !repeat {
                        let action = canvas.board.escape();
                        self.finish_control(action);
                    }
                    return true;
                }
                flush = canvas.board.key(key);
            }
            WM_CHAR => {
                let Some(key) = char::from_u32(wparam.0 as u32).and_then(canvas_char) else { return false };
                flush = canvas.board.key(key);
            }
            _ => return false,
        }
        self.present_canvas();
        if flush {
            self.flush_canvas_marks();
        }
        true
    }

    fn open_picker(&mut self, frame: Frame) {
        match Overlay::create(Kind::Interactive, self.mapping().bounds()) {
            Ok(overlay) => {
                let size = overlay.size();
                let session = PickerSession::open(frame, PreviewRect::new(0, 0, size));
                let mut dib = match Dib::new(size, None) {
                    Ok(dib) => dib,
                    Err(error) => {
                        log(&format!("picker draw failed: {error}"));
                        return;
                    }
                };
                compose_picker_window_into(session.frame(), None, size, dib.pixels_mut());
                let result = overlay.present_dib(&dib, None);
                let needs_full_present = result.is_err();
                if let Err(error) = result {
                    log(&format!("picker draw failed: {error}"));
                }
                if self.canvas.is_some() {
                    self.tick_input_hud();
                    if let Some(canvas) = self.canvas.as_mut() {
                        canvas.hide_panel();
                    }
                }
                overlay.focus();
                self.picker = Some(Picker { overlay, session, dib, needs_full_present });
                self.overlays.picker_open = true;
            }
            Err(error) => self.warn(&format!("cannot show region picker: {error}")),
        }
    }

    fn close_picker(&mut self) {
        self.overlays.picker_open = false;
        self.picker = None;
    }

    fn picker_input(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
        let event = match msg {
            WM_LBUTTONDOWN => {
                // SAFETY: capturing the pointer for our own window.
                unsafe { SetCapture(hwnd) };
                PickerEvent::Down(point(lparam))
            }
            WM_MOUSEMOVE => PickerEvent::Move(point(lparam)),
            WM_LBUTTONUP => {
                // SAFETY: releases the capture taken on button down.
                let _ = unsafe { ReleaseCapture() };
                PickerEvent::Up(point(lparam))
            }
            WM_KEYDOWN if wparam.0 == usize::from(VK_RETURN.0) => PickerEvent::Enter,
            WM_KEYDOWN if wparam.0 == usize::from(VK_ESCAPE.0) => PickerEvent::Escape,
            _ => return false,
        };
        let Some(Picker { overlay, session, mut dib, mut needs_full_present }) = self.picker.take() else { return false };
        let before = session.selection();
        match session.handle(event) {
            PickerStep::Open(session) => {
                let after = session.selection();
                if before != after {
                    let mut damage = update_picker_window(session.frame(), before, after, overlay.size(), dib.pixels_mut());
                    let result = if needs_full_present {
                        // A failed GDI transfer can leave the window behind the
                        // DIB. Resend the retained image, without recomposing it.
                        overlay.present_dib(&dib, None)
                    } else {
                        damage.try_for_each(|rect| overlay.present_dib(&dib, Some(rect)))
                    };
                    needs_full_present = result.is_err();
                    if let Err(error) = result {
                        log(&format!("picker draw failed: {error}"));
                    }
                }
                self.picker = Some(Picker { overlay, session, dib, needs_full_present });
            }
            PickerStep::Confirmed(capture) => {
                self.overlays.picker_open = false;
                drop(overlay);
                self.focus_canvas();
                match self.session.save_screenshot_with_pixels(capture) {
                    Ok((size, pixels, number)) => {
                        log("screenshot saved");
                        let source = self.mapping().bounds();
                        let area = self.work_area_for(source.x + source.width as i32 / 2, source.y + source.height as i32 / 2);
                        self.screenshot_notice = match ScreenshotNotice::show(area, size, &pixels, number) {
                            Ok(notice) => notice,
                            Err(error) => {
                                log(&format!("cannot show saved screenshot notice: {error}"));
                                None
                            }
                        };
                    }
                    Err(refusal) => self.warn(&format!("screenshot not saved: {refusal}")),
                }
            }
            PickerStep::Cancelled => {
                self.overlays.picker_open = false;
                drop(overlay);
                self.focus_canvas();
                log("screenshot cancelled");
            }
        }
        true
    }
}

fn prepare_regular_start(mode: RecordingMode, selected: Option<&Source>) -> std::result::Result<ConfirmedStart, Decision> {
    let audio_source = mode_source(mode);
    if audio_source.is_none() && selected.is_none() {
        return Err(Decision::Failed("no recording source is selected in the app".into()));
    }
    Ok(ConfirmedStart::without_setup(audio_source))
}

#[cfg(test)]
mod regular_start_tests {
    use super::*;
    use crate::sources::SourceKind;

    #[test]
    fn screen_and_audio_modes_prepare_capture_without_confirmation() {
        let screen = Source {
            handle: 1,
            name: "Display 1".into(),
            bounds: ScreenRect { x: 0, y: 0, width: 1920, height: 1080 },
            kind: SourceKind::Monitor { primary: true },
        };
        for (mode, selected, expected) in [
            (RecordingMode::Selected, Some(&screen), None),
            (RecordingMode::AudioMic, None, Some(Source::audio_only(AudioOnlyMode::Microphone))),
            (RecordingMode::AudioMicAndSystem, None, Some(Source::audio_only(AudioOnlyMode::MicrophoneAndSystem))),
            (RecordingMode::AudioSystem, None, Some(Source::audio_only(AudioOnlyMode::System))),
        ] {
            let plan = prepare_regular_start(mode, selected).unwrap().into_start_plan();
            assert_eq!(plan.source, expected);
            assert!(plan.audio.is_none());
            assert!(plan.camera.is_none());
            assert!(plan.save_transcript);
        }
    }

    #[test]
    fn missing_selected_source_is_still_refused() {
        assert_eq!(
            prepare_regular_start(RecordingMode::Selected, None),
            Err(Decision::Failed("no recording source is selected in the app".into()))
        );
    }
}

fn raise_overlay(hwnd: HWND) -> Result<()> {
    // SAFETY: live app-owned popup; this adjusts only z-order, never activation.
    unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE) }
}

impl Drop for App {
    fn drop(&mut self) {
        self.close_canvas();
        self.close_camera();
        self.input_hud = None;
        self.toolbar = None;
        // SAFETY: unregistering our own timers and hotkeys; failures are harmless.
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TRAIL_TIMER);
            let _ = KillTimer(Some(self.hwnd), INPUT_TIMER);
            let _ = KillTimer(Some(self.hwnd), NOTICE_TIMER);
            for id in 1..=Action::ALL.len() as i32 {
                let _ = UnregisterHotKey(Some(self.hwnd), id);
            }
        }
    }
}
