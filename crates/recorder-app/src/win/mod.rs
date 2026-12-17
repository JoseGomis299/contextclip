//! Win32 shell: hidden window, tray menu, global hotkeys and overlays.
//!
//! Every decision is delegated to the pure modules; this file only turns
//! window messages into their inputs and their outputs into pixels.

pub mod control;
mod layered;
mod tray;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, ReleaseCapture, SetCapture, UnregisterHotKey,
    VK_CONTROL, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW, GetCursorPos,
    GetMessageW, GetSystemMetrics, IDC_CROSS, KillTimer, LoadCursorW, MENU_ITEM_FLAGS, MF_CHECKED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, MSG, MF_POPUP, PostQuitMessage, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SetForegroundWindow, SetTimer,
    TPM_RETURNCMD, TrackPopupMenu, TranslateMessage, WM_APP, WM_CONTEXTMENU, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, Result, w};

use recorder_interaction::{FramePoint, FrozenCanvas, PreviewPoint, PreviewRect, Size, render_marks, render_trail};

use crate::backend::{Frame, RecorderBackend};
use crate::canvas::{Brush, CanvasKey, PALETTE_ORIGIN, PaletteItem, canvas_key, palette_hit, render_palette};
use crate::config::{Action, Config};
use crate::control::{Decision, OneAtATime, recording_prompt};
use crate::controller::{Controller, Outcome, Phase, Refusal, Request};
use crate::desktop;
use crate::mapping::SourceMapping;
use crate::picker::{PickerEvent, PickerSession, PickerStep};
use crate::sources::{ScreenRect, Source};
use crate::pixels::{compose_canvas_window, compose_picker_window, premultiplied_bgra};
use control::{AppDecider, Answer, ControlPipe, RemoteStart};
use layered::{Kind, Overlay};
use tray::Tray;

const SHELL_CLASS: PCWSTR = w!("VideoPromptingShell");
pub(crate) const OVERLAY_CLASS: PCWSTR = w!("VideoPromptingOverlay");
pub(crate) const WM_TRAY: u32 = WM_APP + 1;
/// A recording request from the control pipe is waiting (see `control`).
pub(crate) const WM_REMOTE: u32 = WM_APP + 2;
const TRAIL_TIMER: usize = 1;
/// Polls the backend for notices (e.g. transcription finished in the background).
const NOTICE_TIMER: usize = 2;
const MK_LBUTTON: usize = 0x1;
/// Menu ids of the source submenu entries start here.
const SOURCE_MENU_BASE: usize = 100;

pub(crate) fn instance() -> HINSTANCE {
    // SAFETY: querying the current module's handle has no preconditions.
    unsafe { GetModuleHandleW(None) }.map(|module| HINSTANCE(module.0)).unwrap_or_default()
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Appends to `%LOCALAPPDATA%\video-prompting\recorder-app.log` and stderr.
pub fn log(line: &str) {
    eprintln!("{line}");
    let Some(dir) = std::env::var_os("LOCALAPPDATA").map(|root| PathBuf::from(root).join("video-prompting")) else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("recorder-app.log"));
    if let Ok(mut file) = file {
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
        let _ = writeln!(file, "{seconds} {line}");
    }
}

/// `%APPDATA%\video-prompting\config.toml`.
pub fn config_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|root| PathBuf::from(root).join("video-prompting").join("config.toml"))
}

/// Asks the person at the desk whether a remotely requested recording may
/// start (`prompt` from [`crate::control::recording_prompt`]). Defaults to
/// No and closes itself as declined after `timeout`; nothing is captured
/// unless this returns [`Answer::Yes`].
pub fn confirm_recording_request(prompt: &str, timeout: Duration) -> Answer {
    control::ask("Video Prompting: start recording?", prompt, None, timeout)
}

fn request_for(action: Action) -> Request {
    match action {
        Action::StartStop => Request::ToggleRecording,
        Action::PauseResume => Request::TogglePause,
        Action::Screenshot => Request::Screenshot,
        Action::FreezeCanvas => Request::ToggleFreeze,
        Action::CursorTrail => Request::ToggleTrail,
    }
}

struct Trail {
    overlay: Overlay,
    /// Where the overlay window was placed.
    window: SourceMapping,
    points: VecDeque<((i32, i32), Instant)>,
    visible: bool,
}

struct Canvas {
    overlay: Overlay,
    canvas: FrozenCanvas<Vec<u8>>,
    brush: Brush,
}

struct Picker {
    overlay: Overlay,
    session: PickerSession,
}

struct App {
    hwnd: HWND,
    controller: Controller<Box<dyn RecorderBackend>>,
    config: Config,
    screen: Size,
    tray: Tray,
    trail: Option<Trail>,
    canvas: Option<Canvas>,
    picker: Option<Picker>,
    /// The source submenu's entries, in menu order.
    sources: Vec<Source>,
    /// Recording requests from the control pipe (MCP server).
    remote: Option<mpsc::Receiver<RemoteStart>>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs the shell until Quit. Blocks on the Win32 message loop. With
/// `control`, AI assistants (the MCP server) can ask for confirmations.
pub fn run(backend: Box<dyn RecorderBackend>, control: Option<ControlPipe>) -> Result<()> {
    // SAFETY: plain Win32 calls with valid static arguments; the window
    // procedure is a `extern "system"` fn with the required signature.
    let hwnd = unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mut class = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance(), lpszClassName: SHELL_CLASS, ..Default::default() };
        RegisterClassW(&class);
        class.lpszClassName = OVERLAY_CLASS;
        class.hCursor = LoadCursorW(None, IDC_CROSS).unwrap_or_default();
        RegisterClassW(&class);
        CreateWindowExW(WS_EX_TOOLWINDOW, SHELL_CLASS, w!("Video Prompting"), WS_POPUP, 0, 0, 0, 0, None, None, instance(), None)
    };
    if hwnd.0 == 0 {
        return Err(windows::core::Error::from_win32());
    }
    // SAFETY: no preconditions.
    let (width, height) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let screen = Size::new(width.max(1) as u32, height.max(1) as u32).expect("non-zero");

    let mut warnings = Vec::new();
    let config = match config_path().map(|path| Config::load(&path)).unwrap_or_else(|| Ok(Config::default())) {
        Ok(config) => config,
        Err(error) => {
            warnings.push(format!("{error}; using default shortcuts"));
            Config::default()
        }
    };
    for (index, action) in Action::ALL.into_iter().enumerate() {
        let chord = config.shortcut(action);
        let modifiers = HOT_KEY_MODIFIERS(chord.win32_modifiers()) | MOD_NOREPEAT;
        // SAFETY: `hwnd` is our live window; ids are unique per action.
        if let Err(error) = unsafe { RegisterHotKey(hwnd, index as i32 + 1, modifiers, chord.virtual_key()) } {
            warnings.push(format!("Shortcut {chord} for {} is taken by another app ({error})", action.key()));
        }
    }

    let mut controller = Controller::new(backend, screen);
    controller.backend_mut().set_audio_settings(config.audio());
    match desktop::primary_monitor() {
        Some(primary) => {
            if let Err(error) = controller.backend_mut().select_source(primary) {
                warnings.push(format!("cannot select the primary monitor: {error}"));
            }
        }
        None => warnings.push("no monitor found to record".into()),
    }
    // SAFETY: timer on our own window, alive as long as the shell.
    unsafe { SetTimer(hwnd, NOTICE_TIMER, 500, None) };
    let mut tray = Tray::add(hwnd, &controller.tooltip());
    for warning in &warnings {
        log(warning);
    }
    if !warnings.is_empty() {
        tray.warn(&warnings.join("\n"));
    }
    log("shell started");
    let remote = control.map(|pipe| {
        let (jobs, remote) = mpsc::channel();
        pipe.spawn(OneAtATime::new(AppDecider { shell: hwnd.0, jobs }));
        log("control pipe: serving");
        remote
    });
    let app =
        App { hwnd, controller, config, screen, tray, trail: None, canvas: None, picker: None, sources: Vec::new(), remote };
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

impl App {
    fn on_message(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        if hwnd == self.hwnd {
            match msg {
                WM_HOTKEY => {
                    let action = Action::ALL.get(wparam.0.wrapping_sub(1))?;
                    self.request(request_for(*action));
                }
                WM_TRAY if matches!(lparam.0 as u32 & 0xFFFF, WM_RBUTTONUP | WM_LBUTTONUP | WM_CONTEXTMENU) => self.menu(),
                WM_TIMER if wparam.0 == TRAIL_TIMER => self.tick_trail(),
                WM_TIMER if wparam.0 == NOTICE_TIMER => {
                    self.poll_notices();
                    // Also catches a WM_REMOTE that arrived while a modal menu was open.
                    self.take_remote();
                }
                WM_REMOTE => self.take_remote(),
                _ => return None,
            }
        } else if self.canvas.as_ref().is_some_and(|canvas| canvas.overlay.hwnd() == hwnd) {
            return self.canvas_input(hwnd, msg, wparam, lparam).then_some(LRESULT(0));
        } else if self.picker.as_ref().is_some_and(|picker| picker.overlay.hwnd() == hwnd) {
            return self.picker_input(hwnd, msg, wparam, lparam).then_some(LRESULT(0));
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
        for notice in self.controller.backend_mut().take_notices() {
            self.warn(&notice);
        }
    }

    fn take_remote(&mut self) {
        while let Some(job) = self.remote.as_ref().and_then(|remote| remote.try_recv().ok()) {
            let decision = self.remote_start(&job);
            log(&format!("recording request from {:?}: {decision:?}", job.request.client));
            let _ = job.reply.send(decision);
        }
    }

    /// Shows the local confirmation and starts recording the selected source
    /// only if the user accepts before the request's deadline.
    fn remote_start(&mut self, job: &RemoteStart) -> Decision {
        let Some(remaining) = job.deadline.checked_duration_since(Instant::now()) else {
            return Decision::TimedOut;
        };
        if self.controller.state().phase != Phase::Idle {
            return Decision::Failed(Refusal::AlreadyRecording.to_string());
        }
        let Some(source) = self.controller.backend().selected_source().map(Source::label) else {
            self.warn("An AI assistant asked to start recording, but no source is selected. Choose one under Source in the tray menu, then ask again.");
            return Decision::Failed("no recording source is selected in the app".into());
        };
        let prompt = recording_prompt(&job.request, Some(&source));
        let mut answer = Answer::No;
        let result = self.controller.start_remote(&job.request.description, |_| {
            answer = confirm_recording_request(&prompt, remaining);
            answer == Answer::Yes
        });
        self.tray.update(self.controller.state().phase, &self.controller.tooltip());
        match result {
            Ok(_) => Decision::Approved,
            Err(Refusal::Declined) if answer == Answer::TimedOut => Decision::TimedOut,
            Err(Refusal::Declined) => Decision::Declined,
            Err(refusal) => {
                self.warn(&format!("Recording requested by an AI assistant did not start: {refusal}"));
                Decision::Failed(refusal.to_string())
            }
        }
    }

    /// The selected source on screen now, and the frames it records (its
    /// on-screen size while idle). Overlays cover exactly these bounds.
    fn mapping(&self) -> SourceMapping {
        let backend = self.controller.backend();
        let frame = backend.frame_size();
        let bounds = match backend.selected_source() {
            Some(source) => desktop::current_bounds(source, frame),
            None => ScreenRect { x: 0, y: 0, width: self.screen.width(), height: self.screen.height() },
        };
        let shown = Size::new(bounds.width.max(1), bounds.height.max(1)).expect("non-zero");
        SourceMapping::new(bounds, frame.unwrap_or(shown))
    }

    fn request(&mut self, request: Request) {
        if request == Request::Screenshot && self.picker.is_some() {
            return;
        }
        match self.controller.handle(request) {
            Ok(Outcome::Frozen(frame)) => self.open_canvas(frame),
            Ok(Outcome::PickRegion(frame)) => self.open_picker(frame),
            Ok(Outcome::TrailOn) => self.open_trail(),
            Ok(_) => {}
            Err(refusal) => self.warn(&format!("{request:?}: {refusal}")),
        }
        let state = self.controller.state();
        log(&format!("{request:?} -> {state:?}"));
        if !state.frozen {
            self.canvas = None;
        }
        if !state.trail && self.trail.take().is_some() {
            // SAFETY: the timer was set on our own window.
            let _ = unsafe { KillTimer(self.hwnd, TRAIL_TIMER) };
        }
        if state.phase == Phase::Idle {
            self.picker = None;
        }
        self.tray.update(state.phase, &self.controller.tooltip());
        self.poll_notices();
    }

    /// The "Source" submenu: monitors, then windows; fixed while recording.
    fn source_menu(&mut self, active: bool) -> Option<windows::Win32::UI::WindowsAndMessaging::HMENU> {
        self.sources = desktop::monitor_sources();
        self.sources.extend(desktop::window_sources());
        let selected = self.controller.backend().selected_source().map(|source| source.handle);
        // SAFETY: the submenu is owned by the parent menu once appended and
        // destroyed with it; labels are copied by `AppendMenuW`.
        unsafe {
            let menu = CreatePopupMenu().ok()?;
            for (index, source) in self.sources.iter().enumerate() {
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

    fn choose_source(&mut self, index: usize) {
        let Some(source) = self.sources.get(index).cloned() else { return };
        let label = source.label();
        match self.controller.backend_mut().select_source(source) {
            Ok(()) => log(&format!("source: {label}")),
            Err(error) => self.warn(&format!("cannot record {label}: {error}")),
        }
    }

    fn menu(&mut self) {
        let state = self.controller.state();
        let active = state.phase != Phase::Idle;
        let label = |text: &str, action| format!("{text}\t{}", self.config.shortcut(action));
        let items = [
            (1, label(if active { "Stop recording" } else { "Start recording" }, Action::StartStop), true, false),
            (2, label(if state.phase == Phase::Paused { "Resume" } else { "Pause" }, Action::PauseResume), active, false),
            (3, label("Screenshot", Action::Screenshot), state.phase == Phase::Recording, false),
            (4, label("Freeze canvas", Action::FreezeCanvas), active, state.frozen),
            (5, label("Cursor trail", Action::CursorTrail), true, state.trail),
        ];
        let sources = self.source_menu(active);
        // SAFETY: the menu is created, shown modally and destroyed here; the
        // label buffers outlive `AppendMenuW`, which copies them.
        let chosen = unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            if let Some(sources) = sources {
                let _ = AppendMenuW(menu, MF_STRING | MF_POPUP, sources.0 as usize, w!("Source"));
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
            let _ = AppendMenuW(menu, MF_STRING, 9, w!("Quit"));
            let mut at = POINT::default();
            let _ = GetCursorPos(&mut at);
            SetForegroundWindow(self.hwnd);
            let chosen = TrackPopupMenu(menu, TPM_RETURNCMD, at.x, at.y, 0, self.hwnd, None).0;
            let _ = DestroyMenu(menu);
            chosen
        };
        match chosen {
            1 => self.request(Request::ToggleRecording),
            2 => self.request(Request::TogglePause),
            3 => self.request(Request::Screenshot),
            4 => self.request(Request::ToggleFreeze),
            5 => self.request(Request::ToggleTrail),
            id if id >= SOURCE_MENU_BASE as i32 => self.choose_source(id as usize - SOURCE_MENU_BASE),
            9 => {
                if active {
                    self.request(Request::ToggleRecording);
                }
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
                self.trail = Some(Trail { overlay, window, points: VecDeque::new(), visible: false });
                // SAFETY: timer on our own window, killed when the trail closes.
                unsafe { SetTimer(self.hwnd, TRAIL_TIMER, 33, None) };
            }
            Err(error) => {
                self.warn(&format!("cannot show cursor trail: {error}"));
                let _ = self.controller.handle(Request::ToggleTrail);
            }
        }
    }

    fn tick_trail(&mut self) {
        let video = self.mapping();
        let Some(trail) = self.trail.as_mut() else { return };
        let mut at = POINT::default();
        // SAFETY: writes into a local POINT.
        if unsafe { GetCursorPos(&mut at) }.is_ok() && trail.points.back().is_none_or(|(last, _)| *last != (at.x, at.y)) {
            trail.points.push_back(((at.x, at.y), Instant::now()));
        }
        while trail.points.front().is_some_and(|(_, when)| when.elapsed() >= recorder_interaction::TRAIL_LIFETIME) {
            trail.points.pop_front();
        }
        if trail.points.is_empty() && !trail.visible {
            return;
        }
        trail.visible = !trail.points.is_empty();
        // Cursor positions are screen pixels: the overlay window wants them
        // relative to itself, the video wants frame pixels of the source.
        let points = |map: &dyn Fn(i32, i32) -> Option<FramePoint>| -> Vec<(FramePoint, Duration)> {
            trail.points.iter().filter_map(|&((x, y), when)| Some((map(x, y)?, when.elapsed()))).collect()
        };
        let window = trail.window;
        let on_window = points(&|x, y| window.to_window(x, y).map(|(x, y)| FramePoint { x, y }));
        let layer = render_trail(&on_window, trail.overlay.size());
        if let Err(error) = trail.overlay.present(&premultiplied_bgra(&layer)) {
            log(&format!("trail draw failed: {error}"));
        }
        let in_video = render_trail(&points(&|x, y| video.to_frame(x, y)), video.frame());
        let visible = trail.visible;
        self.controller.update_trail(visible.then_some(in_video));
    }

    fn open_canvas(&mut self, frame: Frame) {
        match Overlay::create(Kind::Interactive, self.mapping().bounds()) {
            Ok(overlay) => {
                let canvas = FrozenCanvas::new(frame, PreviewRect::new(0, 0, overlay.size()));
                self.canvas = Some(Canvas { overlay, canvas, brush: Brush::default() });
                self.redraw_canvas();
                if let Some(canvas) = &self.canvas {
                    canvas.overlay.focus();
                }
            }
            Err(error) => {
                self.warn(&format!("cannot show canvas: {error}"));
                let _ = self.controller.handle(Request::ToggleFreeze);
            }
        }
    }

    fn redraw_canvas(&mut self) {
        let Some(Canvas { overlay, canvas, brush }) = &self.canvas else { return };
        let marks = render_marks(canvas.marks(), canvas.base().size);
        let window = compose_canvas_window(canvas.base(), &marks, &render_palette(brush), PALETTE_ORIGIN, overlay.size());
        if let Err(error) = overlay.present(&window) {
            log(&format!("canvas draw failed: {error}"));
        }
        let has_marks = !canvas.marks().is_empty();
        self.controller.update_marks(has_marks.then_some(marks));
    }

    fn canvas_input(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
        let Some(Canvas { canvas, brush, .. }) = self.canvas.as_mut() else { return false };
        match msg {
            WM_LBUTTONDOWN => {
                let at = point(lparam);
                match palette_hit(at.x, at.y) {
                    Some(PaletteItem::Tool(kind)) => brush.apply(CanvasKey::Tool(kind)),
                    Some(PaletteItem::Color(index)) => brush.apply(CanvasKey::Color(index)),
                    Some(PaletteItem::Undo) => canvas.undo(),
                    None => {
                        canvas.begin(brush.tool(), at);
                        // SAFETY: capturing the pointer for our own window.
                        unsafe { SetCapture(hwnd) };
                    }
                }
            }
            WM_MOUSEMOVE if wparam.0 & MK_LBUTTON != 0 => canvas.extend(point(lparam)),
            WM_LBUTTONUP => {
                canvas.extend(point(lparam));
                canvas.finish();
                // SAFETY: releases the capture taken on button down, if any.
                let _ = unsafe { ReleaseCapture() };
            }
            WM_KEYDOWN => {
                // SAFETY: reads keyboard state; no preconditions.
                let ctrl = unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } < 0;
                match canvas_key(wparam.0 as u32, ctrl) {
                    Some(CanvasKey::Undo) => canvas.undo(),
                    Some(key) => brush.apply(key),
                    None => return false,
                }
            }
            _ => return false,
        }
        self.redraw_canvas();
        true
    }

    fn open_picker(&mut self, frame: Frame) {
        match Overlay::create(Kind::Interactive, self.mapping().bounds()) {
            Ok(overlay) => {
                let session = PickerSession::open(frame, PreviewRect::new(0, 0, overlay.size()));
                let window = compose_picker_window(session.frame(), None, overlay.size());
                if let Err(error) = overlay.present(&window) {
                    log(&format!("picker draw failed: {error}"));
                }
                overlay.focus();
                self.picker = Some(Picker { overlay, session });
            }
            Err(error) => self.warn(&format!("cannot show region picker: {error}")),
        }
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
        let Some(Picker { overlay, session }) = self.picker.take() else { return false };
        let before = session.selection();
        match session.handle(event) {
            PickerStep::Open(session) => {
                if session.selection() != before {
                    let window = compose_picker_window(session.frame(), session.selection(), overlay.size());
                    if let Err(error) = overlay.present(&window) {
                        log(&format!("picker draw failed: {error}"));
                    }
                }
                self.picker = Some(Picker { overlay, session });
            }
            PickerStep::Confirmed(capture) => {
                drop(overlay);
                match self.controller.save_screenshot(capture) {
                    Ok(()) => log("screenshot saved"),
                    Err(refusal) => self.warn(&format!("screenshot not saved: {refusal}")),
                }
            }
            PickerStep::Cancelled => log("screenshot cancelled"),
        }
        true
    }
}

impl Drop for App {
    fn drop(&mut self) {
        for id in 1..=Action::ALL.len() as i32 {
            // SAFETY: unregistering our own hotkeys; failures are harmless.
            let _ = unsafe { UnregisterHotKey(self.hwnd, id) };
        }
    }
}
