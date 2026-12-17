//! The shell's state machine. State only advances after the backend accepts
//! a call, so a failed call leaves everything as it was.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use recorder_interaction::{ComposedFrame, RegionCapture, RgbaLayer, Size};
use recorder_library::InputEventKind;

use crate::backend::{BackendError, Frame, RecorderBackend};
use crate::pixels::blend_stack;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Recording,
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShellState {
    pub phase: Phase,
    pub frozen: bool,
    pub trail: bool,
    pub input_overlay: bool,
    pub camera: bool,
    pub audio_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    ToggleRecording,
    TogglePause,
    Screenshot,
    ToggleFreeze,
    ToggleTrail,
    ToggleInputOverlay,
    ToggleCamera,
}

/// What happened, for the shell to show.
#[derive(Debug)]
pub enum Outcome {
    Started,
    Stopped,
    Paused,
    Resumed,
    /// Open the canvas over this base frame.
    Frozen(Frame),
    /// Close the canvas; its marks are gone.
    Unfrozen,
    /// Open the region picker over this frame, taken now.
    PickRegion(Frame),
    TrailOn,
    TrailOff,
    InputOverlayOn,
    InputOverlayOff,
    CameraOn,
    CameraOff,
}

#[derive(Debug)]
pub enum Refusal {
    NotRecording,
    /// Screenshots need a live recording (S6/S7).
    Paused,
    /// Visual-only action requested while recording audio only.
    AudioOnly,
    AlreadyRecording,
    Declined,
    Backend(BackendError),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRecording => f.write_str("not recording"),
            Self::Paused => f.write_str("recording is paused"),
            Self::AudioOnly => f.write_str("not available in audio-only mode"),
            Self::AlreadyRecording => f.write_str("already recording"),
            Self::Declined => f.write_str("recording request declined"),
            Self::Backend(error) => write!(f, "recorder error: {error}"),
        }
    }
}

impl From<BackendError> for Refusal {
    fn from(error: BackendError) -> Self {
        Self::Backend(error)
    }
}

pub struct Controller<B> {
    backend: B,
    screen: Size,
    state: ShellState,
    camera: Option<Arc<RgbaLayer>>,
    marks: Option<Arc<RgbaLayer>>,
    trail: Option<Arc<RgbaLayer>>,
    input_hud: Option<Arc<RgbaLayer>>,
    /// The backend shows exactly the current layers, so clearing an absent one is a no-op.
    synced: bool,
}

impl<B: RecorderBackend> Controller<B> {
    /// `screen` sizes the blank frame used when the backend has none.
    pub fn new(backend: B, screen: Size) -> Self {
        let state = ShellState {
            phase: Phase::Idle,
            frozen: false,
            trail: false,
            input_overlay: true,
            camera: false,
            audio_only: false,
        };
        Self { backend, screen, state, camera: None, marks: None, trail: None, input_hud: None, synced: false }
    }

    pub fn state(&self) -> ShellState {
        self.state
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn handle(&mut self, request: Request) -> Result<Outcome, Refusal> {
        let phase = self.state.phase;
        match request {
            Request::ToggleRecording if phase == Phase::Idle => {
                self.backend.start()?;
                self.state.phase = Phase::Recording;
                // A new recording starts without an overlay; layers kept while idle still need sending.
                let blank = self.layers().next().is_none();
                self.synced = blank;
                self.state.audio_only = self.backend.is_audio_only();
                Ok(Outcome::Started)
            }
            Request::ToggleRecording => {
                if self.state.frozen {
                    self.unfreeze()?;
                }
                self.camera = None;
                self.input_hud = None;
                self.backend.stop()?;
                self.state.phase = Phase::Idle;
                self.state.audio_only = false;
                Ok(Outcome::Stopped)
            }
            Request::ToggleTrail if self.state.audio_only => Err(Refusal::AudioOnly),
            Request::ToggleTrail => {
                self.state.trail = !self.state.trail;
                if self.state.trail {
                    Ok(Outcome::TrailOn)
                } else {
                    self.update_trail(None);
                    Ok(Outcome::TrailOff)
                }
            }
            Request::ToggleInputOverlay if self.state.audio_only => Err(Refusal::AudioOnly),
            Request::ToggleInputOverlay => {
                self.state.input_overlay = !self.state.input_overlay;
                if self.state.input_overlay {
                    Ok(Outcome::InputOverlayOn)
                } else {
                    self.update_input_hud(None);
                    Ok(Outcome::InputOverlayOff)
                }
            }
            Request::ToggleCamera if self.state.audio_only => Err(Refusal::AudioOnly),
            Request::ToggleCamera => {
                self.state.camera = !self.state.camera;
                if self.state.camera {
                    Ok(Outcome::CameraOn)
                } else {
                    self.update_camera(None);
                    Ok(Outcome::CameraOff)
                }
            }
            _ if phase == Phase::Idle => Err(Refusal::NotRecording),
            Request::TogglePause if phase == Phase::Recording => {
                self.update_input_hud(None);
                self.backend.pause()?;
                self.state.phase = Phase::Paused;
                Ok(Outcome::Paused)
            }
            Request::TogglePause => {
                self.backend.resume()?;
                self.state.phase = Phase::Recording;
                Ok(Outcome::Resumed)
            }
            Request::Screenshot if self.state.audio_only => Err(Refusal::AudioOnly),
            Request::Screenshot if phase == Phase::Paused => Err(Refusal::Paused),
            Request::Screenshot => Ok(Outcome::PickRegion(self.frame_now())),
            Request::ToggleFreeze if self.state.audio_only => Err(Refusal::AudioOnly),
            Request::ToggleFreeze if self.state.frozen => {
                self.unfreeze()?;
                Ok(Outcome::Unfrozen)
            }
            Request::ToggleFreeze => {
                let frame = self.frame_now();
                self.backend.freeze()?;
                self.state.frozen = true;
                Ok(Outcome::Frozen(frame))
            }
        }
    }

    /// Starts a recording asked for from outside (the MCP server). Nothing is
    /// captured unless `confirm` — a local prompt — accepts `description`.
    pub fn start_remote(&mut self, description: &str, confirm: impl FnOnce(&str) -> bool) -> Result<Outcome, Refusal> {
        if self.state.phase != Phase::Idle {
            return Err(Refusal::AlreadyRecording);
        }
        if !confirm(description) {
            return Err(Refusal::Declined);
        }
        self.handle(Request::ToggleRecording)
    }

    pub fn save_screenshot(&mut self, capture: RegionCapture<Vec<u8>>) -> Result<(), Refusal> {
        if self.state.phase == Phase::Idle {
            return Err(Refusal::NotRecording);
        }
        Ok(self.backend.screenshot(capture)?)
    }

    /// Replaces the webcam Picture-in-Picture / fullscreen layer sent to the
    /// video, handing back the replaced layer when no longer shared so its
    /// buffer can be reused.
    pub fn update_camera(&mut self, camera: Option<RgbaLayer>) -> Option<RgbaLayer> {
        let previous = std::mem::replace(&mut self.camera, camera.map(Arc::new));
        self.layer_changed(previous.is_some() || self.camera.is_some());
        previous.and_then(|layer| Arc::try_unwrap(layer).ok())
    }

    /// Replaces the canvas layer sent to the video.
    pub fn update_marks(&mut self, marks: Option<RgbaLayer>) {
        let changed = self.marks.is_some() || marks.is_some();
        self.marks = marks.map(Arc::new);
        self.layer_changed(changed);
    }

    /// Replaces the cursor trail layer sent to the video.
    pub fn update_trail(&mut self, trail: Option<RgbaLayer>) {
        let changed = self.trail.is_some() || trail.is_some();
        self.trail = trail.map(Arc::new);
        self.layer_changed(changed);
    }

    /// Replaces the click-ripple & keystroke HUD layer sent to the video.
    pub fn update_input_hud(&mut self, input_hud: Option<RgbaLayer>) {
        let changed = self.input_hud.is_some() || input_hud.is_some();
        self.input_hud = input_hud.map(Arc::new);
        self.layer_changed(changed);
    }

    /// Records a structured click/keystroke event only while actively recording
    /// video with the input overlay enabled.
    pub fn record_input_event(&mut self, event: InputEventKind) {
        if self.state.phase == Phase::Recording && self.state.input_overlay && !self.state.audio_only {
            self.backend.record_input_event(event);
        }
    }

    /// Tray tooltip, carrying the recording indicator.
    pub fn tooltip(&self) -> String {
        let mut text = String::from("Video Prompting: ");
        text.push_str(match (self.state.phase, self.state.audio_only) {
            (Phase::Idle, _) => "idle",
            (Phase::Recording, true) => "● REC (audio)",
            (Phase::Recording, false) => "● REC",
            (Phase::Paused, true) => "❚❚ paused (audio)",
            (Phase::Paused, false) => "❚❚ paused",
        });
        if self.state.frozen {
            text.push_str(", canvas frozen");
        }
        if self.state.trail && !self.state.audio_only {
            text.push_str(", cursor trail");
        }
        text
    }

    fn unfreeze(&mut self) -> Result<(), Refusal> {
        self.backend.unfreeze()?;
        self.state.frozen = false;
        self.update_marks(None);
        Ok(())
    }

    fn frame_now(&mut self) -> Frame {
        self.backend.latest_composed_frame().unwrap_or(ComposedFrame {
            id: 0,
            media_time: Duration::ZERO,
            size: self.screen,
            image: Vec::new(),
        })
    }

    /// Layers bottom to top.
    fn layers(&self) -> impl Iterator<Item = &Arc<RgbaLayer>> {
        [&self.camera, &self.trail, &self.input_hud, &self.marks].into_iter().flatten()
    }

    /// `changed` is false when an absent layer was cleared again: the HUD and
    /// camera clear theirs on every UI sync, which needs no 1080p recomposite.
    fn layer_changed(&mut self, changed: bool) {
        if changed || !self.synced {
            self.push_overlay();
        }
    }

    fn push_overlay(&mut self) {
        if self.state.phase == Phase::Idle {
            self.synced = false;
            return;
        }
        let layers: Vec<&Arc<RgbaLayer>> = self.layers().collect();
        // A size mismatch keeps only the top same-size run; sharing a single
        // contributing layer avoids cloning its pixel buffer.
        let start = (1..layers.len()).rev().find(|&i| layers[i].size() != layers[i - 1].size()).unwrap_or(0);
        let combined = match layers.get(start..).unwrap_or(&[]) {
            [] => None,
            [only] => Some(Arc::clone(only)),
            many => {
                let refs: Vec<&RgbaLayer> = many.iter().map(|layer| layer.as_ref()).collect();
                blend_stack(&refs).map(Arc::new)
            }
        };
        self.backend.set_overlay(combined);
        self.synced = true;
    }
}
