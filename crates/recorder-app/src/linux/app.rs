//! GTK application controller, control-socket dispatch, and recording lifecycle.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use recorder_interaction::annotation::CaptureKind;
use recorder_interaction::{RegionCapture, RgbaLayer, Size};
use recorder_library::RecordingId;
use crate::config::{Action, Config};
use crate::control::{
    ANSWER_TIMEOUT, CaptureCommand, CaptureResult, ControlSocket, Decider, Decision, OneAtATime, Question,
    RecordingRequest,
};
use crate::mapping::SourceMapping;
use crate::remote_setup::{ConfirmedStart, SetupStore, run_setup, same_target, time_left};
use crate::session::{Frame, Outcome, Phase, ProcessingUpdate, RecordingSession, Request};
use crate::sources::{ScreenRect, Source};

use super::agent;
use super::canvas::{NativeCanvas, NativePicker};
use super::control::prepare_regular_start;
use super::desktop::{current_bounds, desktop_sources, primary_monitor_geometry, primary_source, screen_size, selectable_sources};
use super::media::{LinuxMedia, capture_target};
use super::overlay::{RecordingToolbar, StatusWindow};
use super::processing::ProcessingModel;
use super::setup;
use super::shortcuts::{ShortcutEvent, Shortcuts};
use super::tray::{self, ContextClipTray, TrayCommand};

type AppSession = RecordingSession<LinuxMedia>;

#[derive(Debug)]
pub enum UiEvent {
    Action(Action),
    PickerFinished(Option<RegionCapture<Vec<u8>>>),
}

struct RemoteStart {
    request: RecordingRequest,
    deadline: Instant,
}

enum RemoteRequest {
    Start(RemoteStart),
    Capture(CaptureCommand, Instant),
    Prune(Instant),
}

struct RemoteJob {
    request: RemoteRequest,
    reply: mpsc::Sender<Decision>,
}

struct AppDecider {
    jobs: mpsc::Sender<RemoteJob>,
}

impl Decider for AppDecider {
    fn decide(&self, question: &Question) -> Decision {
        let deadline = Instant::now() + ANSWER_TIMEOUT;
        let request = match question {
            Question::Recording(request) => RemoteRequest::Start(RemoteStart { request: request.clone(), deadline }),
            Question::Capture(command) => RemoteRequest::Capture(command.clone(), deadline),
            Question::Prune => RemoteRequest::Prune(deadline),
        };
        let (reply, decision) = mpsc::channel();
        if self.jobs.send(RemoteJob { request, reply }).is_err() {
            return Decision::Failed("the app is shutting down".into());
        }
        decision.recv_timeout(ANSWER_TIMEOUT + Duration::from_secs(30))
            .unwrap_or_else(|_| Decision::Failed("the app did not answer".into()))
    }
}

struct ControlServer {
    socket: Arc<ControlSocket>,
    path: PathBuf,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl ControlServer {
    fn start(socket: ControlSocket, jobs: mpsc::Sender<RemoteJob>) -> Self {
        const WORKERS: usize = 16;
        let path = crate::control::control_socket_from_env().expect("control socket was resolved before binding");
        let socket = Arc::new(socket);
        let decider = Arc::new(OneAtATime::new(AppDecider { jobs }));
        let stop = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            let socket = Arc::clone(&socket);
            let decider = Arc::clone(&decider);
            let stop = Arc::clone(&stop);
            workers.push(thread::Builder::new().name("linux-control-client".into()).spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    if let Err(error) = socket.serve_next(&*decider) {
                        if error.kind() != std::io::ErrorKind::Interrupted {
                            eprintln!("control socket: {error}");
                        }
                    }
                }
            }).expect("spawn Linux control worker"));
        }
        Self { socket, path, stop, workers }
    }
    fn stop_accepts(&self) {
        self.stop.store(true, Ordering::Release);
        // Wake each blocking accept with a protocol-level empty request. Every
        // worker exits, then the last Arc drops ControlSocket and removes its
        // own socket using the shared identity checks.
        for _ in 0..self.workers.len() {
            if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&self.path) {
                use std::io::Write;
                let _ = stream.write_all(b"\n");
            }
        }
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.stop_accepts();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        drop(Arc::clone(&self.socket));    }
}

struct AgentCapture {
    token: RecordingId,
    target: AgentTarget,
}

enum AgentTarget {
    Screenshot { source: Source, frame: Frame },
    Video { recording: RecordingId },
}

struct App {
    session: AppSession,
    config: Config,
    events: mpsc::Sender<UiEvent>,
    ui: mpsc::Receiver<UiEvent>,
    remote: mpsc::Receiver<RemoteJob>,
    shortcuts_events: mpsc::Receiver<ShortcutEvent>,
    _shortcuts: Shortcuts,
    tray_events: mpsc::Receiver<TrayCommand>,
    tray: Option<ksni::blocking::Handle<ContextClipTray>>,
    tray_key: Option<(Phase, String, bool, bool, Option<String>)>,
    toolbar: Option<RecordingToolbar>,
    status: StatusWindow,
    processing_model: ProcessingModel,
    processing: mpsc::Receiver<ProcessingUpdate>,
    notice: Option<(Instant, String)>,
    canvas: Option<NativeCanvas>,
    picker: Option<NativePicker>,
    setup_store: SetupStore,
    agent_capture: Option<AgentCapture>,
}

/// Runs the real GTK desktop until Quit. The library, media, transcriber, and
/// frame backend are the same session services used by the Windows shell.
pub fn run(
    mut session: AppSession,
    control: ControlSocket,
    processing: mpsc::Receiver<ProcessingUpdate>,
) -> Result<(), String> {
    gtk::init().map_err(|error| format!("cannot initialize GTK: {error}"))?;
    let mut warnings = Vec::new();
    let config = match config_path().map(|path| Config::load(&path)).unwrap_or_else(|| Ok(Config::default())) {
        Ok(config) => config,
        Err(error) => {
            warnings.push(format!("{error}; using default settings"));
            Config::default()
        }
    };
    session.set_screen(screen_size());
    session.set_audio_settings(config.audio());
    session.set_video_settings(config.video());
    if let Some(source) = primary_source() {
        session.select_source(source).map_err(|error| error.to_string())?;
    } else {
        warnings.push("no visual source found; choose an audio-only mode or open Capture setup".into());
    }

    let (jobs, remote) = mpsc::channel();
    let control_server = ControlServer::start(control, jobs);
    let (events, ui) = mpsc::channel();
    let (_shortcuts, shortcuts_events) = Shortcuts::start(&config);
    let (tray_sender, tray_events) = mpsc::channel();
    let tray = match tray::spawn(session.state().phase, session.tooltip(), tray_sender) {
        Ok(handle) => Some(handle),
        Err(error) => {
            warnings.push(format!("StatusNotifierItem tray unavailable: {error}"));
            None
        }
    };
    let app = Rc::new(RefCell::new(App {
        session, config, events, ui, remote, shortcuts_events, _shortcuts,
        tray_events, tray, tray_key: None, toolbar: None, status: StatusWindow::default(),
        processing_model: ProcessingModel::default(), processing, notice: None,
        canvas: None, picker: None,
        setup_store: SetupStore::from_xdg(std::env::var_os("XDG_CONFIG_HOME"), std::env::var_os("HOME")),
        agent_capture: None,
    }));
    for warning in warnings {
        app.borrow_mut().warn(&warning);
    }
    app.borrow_mut().sync();
    let timer = gtk::glib::timeout_add_local(Duration::from_millis(33), {
        let app = Rc::clone(&app);
        move || {
            if let Ok(mut app) = app.try_borrow_mut() {
                app.tick();
            }
            gtk::glib::ControlFlow::Continue
        }
    });
    gtk::main();
    timer.remove();
    control_server.stop_accepts();
    app.borrow_mut().take_remote();
    drop(control_server);
    {
        let mut app = app.borrow_mut();
        if app.session.state().phase != Phase::Idle {
            app.request(Request::ToggleRecording);
        }
        app.session.wait_for_transcriptions();
        app.poll_processing();
        app.canvas = None;
        app.picker = None;
        app.toolbar = None;
        if let Some(tray) = app.tray.take() {
            tray.shutdown().wait();
        }
    }
    Ok(())
}

pub fn config_path() -> Option<PathBuf> {
    let root = std::env::var_os("XDG_CONFIG_HOME").filter(|path| PathBuf::from(path).is_absolute())
        .or_else(|| std::env::var_os("HOME").filter(|path| PathBuf::from(path).is_absolute()).map(|home| PathBuf::from(home).join(".config").into_os_string()));
    root.map(|root| PathBuf::from(root).join("contextclip").join("config.toml"))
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

impl App {
    fn tick(&mut self) {
        while let Ok(event) = self.shortcuts_events.try_recv() {
            match event {
                ShortcutEvent::Action(action) => self.action(action),
                ShortcutEvent::Warning(warning) => self.warn(&warning),
            }
        }
        while let Ok(command) = self.tray_events.try_recv() {
            match command {
                TrayCommand::Action(action) => self.action(action),
                TrayCommand::Setup => self.open_setup(),
                TrayCommand::Sources => self.choose_source(),
                TrayCommand::AudioOnly => self.audio_only(),
                TrayCommand::Quit => self.quit(),
            }
        }
        while let Ok(event) = self.ui.try_recv() {
            match event {
                UiEvent::Action(action) => self.action(action),
                UiEvent::PickerFinished(capture) => self.finish_picker(capture),
            }
        }
        self.take_remote();
        self.flush_canvas();
        self.poll_processing();
        for notice in self.session.take_notices() {
            self.warn(&notice);
        }
        self.sync();
    }

    fn quit(&mut self) {
        if self.session.state().phase != Phase::Idle {
            self.request(Request::ToggleRecording);
        }
        self.session.wait_for_transcriptions();
        self.poll_processing();
        gtk::main_quit();
    }

    fn warn(&mut self, message: &str) {
        eprintln!("{message}");
        self.notice = Some((Instant::now() + Duration::from_secs(6), message.to_owned()));
    }

    fn poll_processing(&mut self) {
        let now = Instant::now();
        for update in self.processing.try_iter() {
            self.processing_model.update(update, now);
        }
    }

    fn sync(&mut self) {
        let now = Instant::now();
        let state = self.session.state();
        if state.phase == Phase::Idle {
            self.toolbar = None;
            self.picker = None;
        } else if self.toolbar.is_none() {
            self.toolbar = Some(RecordingToolbar::new(self.events.clone()));
        }
        if let Some(toolbar) = &self.toolbar {
            toolbar.sync(state.phase, state.audio_only);
        }
        if !state.frozen {
            self.canvas = None;
        }
        let processing = self.processing_model.label(now);
        let notice = self.notice.as_ref().filter(|(expiry, _)| now < *expiry).map(|(_, text)| text.clone());
        self.status.sync(notice.or(processing));
        let key = (state.phase, self.session.tooltip(), state.phase != Phase::Idle, state.audio_only,
            self.processing_model.last_result().map(str::to_owned));
        if self.tray_key.as_ref() != Some(&key) {
            if let Some(tray) = &self.tray {
                let (_, tooltip, recording, audio_only, last_result) = key.clone();
                tray.update(move |tray| {
                    tray.phase = state.phase;
                    tray.tooltip = tooltip;
                    tray.recording = recording;
                    tray.audio_only = audio_only;
                    tray.last_result = last_result;
                });
            }
            self.tray_key = Some(key);
        }
    }

    fn action(&mut self, action: Action) {
        match action {
            Action::AudioOnly => self.audio_only(),
            Action::CursorTrail | Action::InputOverlay | Action::Camera => {
                self.warn(match action {
                    Action::CursorTrail => "Cursor trail is not available in the Linux desktop backend",
                    Action::InputOverlay => "Global click and keystroke HUD is not available in the Linux desktop backend",
                    _ => "Camera overlay is not available in the Linux desktop backend",
                });
            }
            _ => {
                if let Some(request) = request_for(action) {
                    self.request(request);
                }
            }
        }
    }

    fn mapping(&self) -> SourceMapping {
        let frame = self.session.frame_size();
        let bounds = self.session.selected_source().map(|source| current_bounds(source, frame))
            .unwrap_or_else(|| primary_monitor_geometry().unwrap_or(ScreenRect { x: 0, y: 0, width: 1, height: 1 }));
        let frame = frame.or_else(|| Size::new(bounds.width, bounds.height))
            .unwrap_or_else(|| Size::new(1, 1).expect("non-zero"));
        SourceMapping::new(bounds, frame)
    }

    fn request(&mut self, request: Request) {
        if request == Request::Screenshot && self.picker.is_some() {
            return;
        }
        self.flush_canvas();
        match self.session.handle(request) {
            Ok(Outcome::Frozen(frame)) => {
                let bounds = self.mapping().bounds();
                match NativeCanvas::new(frame, bounds, self.events.clone()) {
                    Ok(canvas) => self.canvas = Some(canvas),
                    Err(error) => {
                        self.warn(&format!("cannot show annotation canvas: {error}"));
                        let _ = self.session.handle(Request::ToggleFreeze);
                    }
                }
            }
            Ok(Outcome::PickRegion(frame)) => {
                let bounds = self.mapping().bounds();
                match NativePicker::new(frame, bounds, self.events.clone()) {
                    Ok(picker) => self.picker = Some(picker),
                    Err(error) => self.warn(&format!("cannot show region picker: {error}")),
                }
            }
            Ok(_) => {}
            Err(refusal) => self.warn(&format!("{request:?}: {refusal}")),
        }
        self.sync();
    }

    fn flush_canvas(&mut self) {
        if let Some(marks) = self.canvas.as_mut().and_then(NativeCanvas::flush_marks) {
            self.session.update_marks(marks);
        }
    }

    fn finish_picker(&mut self, capture: Option<RegionCapture<Vec<u8>>>) {
        self.picker = None;
        let Some(capture) = capture else { return };
        match self.session.save_screenshot_with_pixels(capture) {
            Ok((_size, _pixels, number)) => self.warn(&format!("Screenshot #{number} saved")),
            Err(refusal) => self.warn(&format!("screenshot not saved: {refusal}")),
        }
    }

    fn audio_only(&mut self) {
        if self.session.state().phase != Phase::Idle {
            self.request(Request::ToggleRecording);
            return;
        }
        if let Some(source) = setup::choose_audio_only() {
            if let Err(error) = self.session.select_source(source) {
                self.warn(&format!("cannot select audio source: {error}"));
                return;
            }
            self.request(Request::ToggleRecording);
        }
    }

    fn choose_source(&mut self) {
        if self.session.state().phase != Phase::Idle {
            return;
        }
        let sources = selectable_sources(desktop_sources());
        let selected = self.session.selected_source().cloned();
        if let Some(source) = setup::choose_source(&sources, selected.as_ref()) {
            if let Err(error) = self.session.select_source(source) {
                self.warn(&format!("cannot select source: {error}"));
            }
        }
    }

    fn open_setup(&mut self) {
        if self.session.state().phase != Phase::Idle {
            return;
        }
        let sources = selectable_sources(desktop_sources());
        let selected = self.session.selected_source().cloned();
        let deadline = Instant::now() + ANSWER_TIMEOUT;
        match run_setup(
            &self.setup_store, &sources, selected.as_ref(), deadline,
            |initial, checks| setup::capture_setup(&sources, initial, checks, deadline),
            desktop_sources, Instant::now, &mut |line| eprintln!("{line}"),
        ) {
            Ok(start) => {
                let mut warnings = Vec::new();
                let decision = self.session.start_remote(start.into_start_plan(), &mut |warning| warnings.push(warning));
                for warning in warnings {
                    self.warn(&warning);
                }
                if let Decision::Failed(error) = decision {
                    self.warn(&error);
                }
            }
            Err(Decision::Failed(error)) => self.warn(&error),
            Err(Decision::TimedOut) => self.warn("Capture setup timed out"),
            Err(_) => {}
        }
        self.sync();
    }

    fn take_remote(&mut self) {
        while let Some(job) = self.remote.try_recv().ok() {
            let decision = match job.request {
                RemoteRequest::Start(start) => self.remote_start(&start),
                RemoteRequest::Capture(command, deadline) => self.remote_capture(command, deadline),
                RemoteRequest::Prune(deadline) => self.session.prune_recordings(
                    self.config.retention_days(), deadline,
                    |prompt, remaining| setup::confirm_prune(prompt, remaining),
                ),
            };
            let _ = job.reply.send(decision);
        }
    }

    fn remote_start(&mut self, job: &RemoteStart) -> Decision {
        if let Err(decision) = time_left(job.deadline, Instant::now(), self.session.state().phase) {
            return decision;
        }
        let plan = match self.prepare_remote_start(job) {
            Ok(start) => start.into_start_plan(),
            Err(decision) => return decision,
        };
        let mut warnings = Vec::new();
        let decision = self.session.start_remote(plan, &mut |warning| warnings.push(warning));
        for warning in warnings {
            self.warn(&warning);
        }
        self.sync();
        decision
    }

    fn prepare_remote_start(&mut self, job: &RemoteStart) -> Result<ConfirmedStart, Decision> {
        let selected = self.session.selected_source().cloned();
        if job.request.mode == crate::control::RecordingMode::Setup {
            let sources = selectable_sources(desktop_sources());
            return run_setup(
                &self.setup_store, &sources, selected.as_ref(), job.deadline,
                |initial, checks| setup::capture_setup(&sources, initial, checks, job.deadline),
                desktop_sources, Instant::now, &mut |line| eprintln!("{line}"),
            );
        }
        prepare_regular_start(job.request.mode, selected.as_ref())
    }

    fn sync_agent_capture(&mut self) {
        let stale = match self.agent_capture.as_ref().map(|active| &active.target) {
            Some(AgentTarget::Screenshot { .. }) => self.session.state().phase != Phase::Idle,
            Some(AgentTarget::Video { recording }) => self.session.active_id() != Some(*recording),
            None => false,
        };
        if stale {
            self.agent_capture = None;
        }
    }

    fn remote_capture(&mut self, command: CaptureCommand, deadline: Instant) -> Decision {
        if Instant::now() >= deadline {
            return Decision::TimedOut;
        }
        self.sync_agent_capture();
        let result = match command {
            CaptureCommand::Start { kind, .. } => self.start_agent_capture(kind, deadline),
            CaptureCommand::Add { session_id, annotation, .. } => self.add_agent_annotation(session_id, &annotation),
            CaptureCommand::Finish { session_id, .. } => self.finish_agent_capture(session_id),
        };
        self.sync();
        match result {
            Ok(result) => Decision::Capture(result),
            Err(decision) => decision,
        }
    }

    fn start_agent_capture(&mut self, kind: CaptureKind, deadline: Instant) -> Result<CaptureResult, Decision> {
        time_left(deadline, Instant::now(), self.session.state().phase)?;
        if self.agent_capture.is_some() {
            return Err(Decision::Failed("an annotated capture is already in progress".into()));
        }
        let source = resolve_capture_source(self.session.selected_source(), desktop_sources)?;
        let token = RecordingId::generate().map_err(|error| failed("cannot create an annotated capture session", error))?;
        time_left(deadline, Instant::now(), self.session.state().phase)?;
        let target = match kind {
            CaptureKind::Video => AgentTarget::Video {
                recording: self.session.start_agent_video(source).map_err(|error| failed("cannot start the annotated video", error))?,
            },
            CaptureKind::Screenshot => {
                let target = capture_target(&source).map_err(Decision::Failed)?
                    .ok_or_else(|| Decision::Failed("not a visual capture source".into()))?;
                let target = target.capture_frame().map_err(|error| failed("cannot take the annotated screenshot", error))?;
                let size = Size::new(target.size.width, target.size.height).ok_or_else(|| Decision::Failed("empty capture source".into()))?;
                AgentTarget::Screenshot {
                    source,
                    frame: Frame { id: 0, media_time: target.media_time, size, image: target.bgra },
                }
            }
        };
        self.agent_capture = Some(AgentCapture { token, target });
        Ok(CaptureResult::Started { session_id: token })
    }

    fn add_agent_annotation(&mut self, token: RecordingId, annotation: &recorder_interaction::annotation::Annotation) -> Result<CaptureResult, Decision> {
        let active = self.agent_capture.as_mut().filter(|active| active.token == token)
            .ok_or_else(no_session)?;
        match &mut active.target {
            AgentTarget::Screenshot { frame, .. } => {
                let layer = agent::render(frame.size.width(), frame.size.height(), std::slice::from_ref(annotation))
                    .map_err(|error| failed("cannot render the annotation", error))?;
                *frame = blend_frame(frame, &layer)?;
            }
            AgentTarget::Video { recording } => {
                if self.session.state().phase != Phase::Recording {
                    return Err(Decision::Failed("resume the video in the app before adding an annotation".into()));
                }
                let size = self.session.frame_size().ok_or_else(no_session)?;
                let layer = agent::render(size.width(), size.height(), std::slice::from_ref(annotation))
                    .map_err(|error| failed("cannot render the annotation", error))?;
                self.session.append_agent_mark(*recording, layer).map_err(|error| failed("cannot draw on the video", error))?;
            }
        }
        Ok(CaptureResult::Added {})
    }

    fn finish_agent_capture(&mut self, token: RecordingId) -> Result<CaptureResult, Decision> {
        if self.agent_capture.as_ref().is_none_or(|active| active.token != token) {
            return Err(no_session());
        }
        match self.agent_capture.take().expect("validated session").target {
            AgentTarget::Video { recording } => {
                self.flush_canvas();
                let recording_id = self.session.finish_agent_video(recording).map_err(|error| failed("cannot save the annotated video", error))?;
                Ok(CaptureResult::Finished { recording_id, screenshot_number: None })
            }
            AgentTarget::Screenshot { source, frame } => {
                let (recording_id, number) = self.session.save_agent_screenshot(&source, frame)
                    .map_err(|error| failed("cannot save the annotated screenshot", error))?;
                Ok(CaptureResult::Finished { recording_id, screenshot_number: Some(number) })
            }
        }
    }
}

fn blend_frame(frame: &Frame, layer: &RgbaLayer) -> Result<Frame, Decision> {
    let rgba = frame.image.chunks_exact(4).flat_map(|pixel| [pixel[2], pixel[1], pixel[0], pixel[3]]).collect();
    let base = RgbaLayer::from_pixels(frame.size, rgba).ok_or_else(|| Decision::Failed("invalid screenshot pixels".into()))?;
    let combined = crate::pixels::blend_over(&base, layer);
    let bgra = combined.pixels().chunks_exact(4).flat_map(|pixel| [pixel[2], pixel[1], pixel[0], pixel[3]]).collect();
    Ok(Frame { image: bgra, ..frame.clone() })
}

fn resolve_capture_source(selected: Option<&Source>, desktop_now: impl FnOnce() -> Vec<Source>) -> Result<Source, Decision> {
    let selected = selected.filter(|source| !source.is_audio_only())
        .ok_or_else(|| Decision::Failed("choose a display or window in the app's Source menu".into()))?;
    desktop_now().into_iter().find(|source| same_target(selected, source))
        .ok_or_else(|| Decision::Failed("the selected display or window is no longer available".into()))
}

fn no_session() -> Decision {
    Decision::Failed("no active annotated capture matches that session".into())
}

fn failed(message: &str, error: impl std::fmt::Display) -> Decision {
    eprintln!("{message}: {error}");
    Decision::Failed(message.into())
}
