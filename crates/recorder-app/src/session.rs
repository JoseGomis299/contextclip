//! The real recorder backend: a recording's lifecycle against the library.
//!
//! [`LibraryBackend`] owns the order of things — create the package, record
//! into it, finalize with the encoder's report so the video is visible
//! immediately, then transcribe the captured audio on a background thread —
//! and delegates capture to a [`Media`] implementation (`crate::media` on
//! Windows) and Whisper to a [`Transcriber`]. Transcription never affects
//! whether a recording can be finalized.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use recorder_audio::CaptureSource;
use recorder_interaction::{RegionCapture, RgbaLayer, Size};
use recorder_library::{
    AudioSource, Finalization, InputEvent, InputEventKind, InputLog, Library, NewRecording, PixelRegion,
    RecordingId, RecordingPackage, Transcript,
};
pub use recorder_transcribe::TranscriptionStep;

/// Upper bound on structured input events stored per recording in `events.json`.
const MAX_RECORDED_EVENTS: usize = 50_000;

use crate::backend::{BackendError, Frame, RecorderBackend};
use crate::pixels::crop_bgra;
use crate::sources::{AudioSettings, Source, audio_plan};
use crate::status::{STEP_FINALIZE_FAILED, STEP_FINALIZING, StatusState, StatusWriter};

/// The library folder: `library` (`VIDEO_PROMPTING_LIBRARY`) when set, else
/// `<home>\Videos\VideoPrompting` (`%USERPROFILE%`), as the MCP server does.
pub fn library_root(library: Option<OsString>, home: Option<OsString>) -> PathBuf {
    match library.filter(|root| !root.is_empty()) {
        Some(root) => PathBuf::from(root),
        None => PathBuf::from(home.unwrap_or_default()).join("Videos").join("VideoPrompting"),
    }
}

/// [`library_root`] from this process's environment.
pub fn library_root_from_env() -> PathBuf {
    library_root(std::env::var_os("VIDEO_PROMPTING_LIBRARY"), std::env::var_os("USERPROFILE"))
}

/// What to start recording.
pub struct StartRequest<'a> {
    pub source: &'a Source,
    /// Planned audio, in order; the media layer may drop sources it cannot
    /// open (and says so in [`Started::notices`]) but never adds any.
    pub audio: Vec<CaptureSource>,
    pub live_transcription: bool,
}

pub struct Started<S> {
    pub session: S,
    /// Messages for the user, e.g. audio recorded without a source.
    pub notices: Vec<String>,
}

/// Starts captures and encodes screenshots.
pub trait Media {
    type Session: MediaSession;

    /// Starts recording. Calls `create` exactly once, as soon as the audio
    /// sources that will really be recorded are known, and records into the
    /// returned package (`video.mp4`, `narration.wav`).
    fn start(
        &mut self,
        request: StartRequest<'_>,
        create: &mut dyn FnMut(&[AudioSource]) -> Result<RecordingPackage, String>,
    ) -> Result<Started<Self::Session>, String>;

    /// PNG of a tightly packed BGRA image.
    fn encode_png(&self, width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>, String>;
}

/// One running recording: video and audio on one timeline.
pub trait MediaSession {
    /// Pauses video and audio together.
    fn pause(&mut self) -> Result<(), String>;
    fn resume(&mut self) -> Result<(), String>;
    /// Holds the base frame and mutes application/system audio; the
    /// microphone stays live.
    fn freeze(&mut self) -> Result<(), String>;
    fn unfreeze(&mut self);
    fn set_overlay(&mut self, overlay: Option<RgbaLayer>);
    fn latest_frame(&mut self) -> Option<Frame>;
    fn frame_size(&self) -> Size;
    /// Current media timeline position (pauses excluded).
    fn position(&self) -> Duration {
        Duration::ZERO
    }
    /// Messages raised while recording, e.g. an audio device that was lost.
    fn take_notices(&mut self) -> Vec<String> {
        Vec::new()
    }
    fn live_caption(&mut self) -> Option<String> {
        None
    }
    /// One-time summaries for the user, taken just before [`Self::stop`].
    fn closing_notices(&mut self) -> Vec<String> {
        Vec::new()
    }
    /// Stops (also while paused) and finishes every file of the package.
    fn stop(self) -> Result<Finalization, String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptOutcome {
    Completed(Transcript),
    Unavailable(String),
    Failed(String),
}

pub trait Transcriber: Send + Sync + 'static {
    /// Transcribes the narration WAV; media time zero is its first sample.
    fn transcribe(&self, narration: &Path) -> TranscriptOutcome;

    /// Transcribes one source without conflating loopback with narration.
    fn transcribe_audio(
        &self,
        wav: &Path,
        source: AudioSource,
        _step: &mut dyn FnMut(TranscriptionStep),
    ) -> TranscriptOutcome {
        let mut outcome = self.transcribe(wav);
        if let TranscriptOutcome::Completed(transcript) = &mut outcome {
            for segment in &mut transcript.segments {
                segment.source = source;
            }
        }
        outcome
    }
}

/// Processing milestones after Stop. `Completed`, `SkippedNoAudio`,
/// `Unavailable`, and `Failed` are terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessingStage {
    Finalized,
    Transcribing { source: AudioSource, step: TranscriptionStep },
    SavingTranscript,
    Completed { has_segments: bool },
    SkippedNoAudio,
    Unavailable(String),
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessingUpdate {
    pub id: RecordingId,
    pub stage: ProcessingStage,
}

/// Local transcription input for video loopback. `system.wav` remains the
/// audio-only export; this sidecar is not exposed as audio by the MCP API.
pub(crate) fn video_loopback_wav(package: &RecordingPackage) -> PathBuf {
    package.directory().join("loopback.wav")
}

struct Active<S> {
    package: RecordingPackage,
    session: S,
    events: Vec<InputEvent>,
}

pub struct LibraryBackend<M: Media> {
    library: Library,
    media: M,
    transcriber: Arc<dyn Transcriber>,
    settings: AudioSettings,
    source: Option<Source>,
    active: Option<Active<M::Session>>,
    notices: Arc<Mutex<Vec<String>>>,
    processing: Option<Sender<ProcessingUpdate>>,
    transcriptions: Vec<JoinHandle<()>>,
    /// Live preview for the next start only (set by the local capture setup).
    live_once: bool,
    /// `<library>/.status/current.json` for local readers (see `crate::status`).
    status: Arc<StatusWriter>,
}

impl<M: Media> LibraryBackend<M> {
    pub fn new(library: Library, media: M, transcriber: Arc<dyn Transcriber>) -> Self {
        Self {
            media,
            transcriber,
            settings: AudioSettings::default(),
            source: None,
            active: None,
            notices: Arc::default(),
            processing: None,
            transcriptions: Vec::new(),
            live_once: false,
            status: Arc::new(StatusWriter::new(library.root())),
            library,
        }
    }

    pub fn library(&self) -> &Library {
        &self.library
    }

    /// Publishes `idle` in the status file, replacing whatever a previous run
    /// of the app left there. Call once at start-up.
    pub fn publish_idle_status(&mut self) {
        let failure = self.status.idle();
        self.report_status_failure(failure);
    }

    fn report_status_failure(&self, failure: Option<String>) {
        if let Some(message) = failure {
            self.notify(message);
        }
    }

    /// Subscribes the desktop shell before recording starts. Drain with
    /// `try_iter` on the UI timer; keep display state keyed by recording id.
    pub fn subscribe_to_processing(&mut self) -> Receiver<ProcessingUpdate> {
        let (sender, receiver) = mpsc::channel();
        self.processing = Some(sender);
        receiver
    }

    /// Waits for every background transcription started so far.
    pub fn wait_for_transcriptions(&mut self) {
        for handle in self.transcriptions.drain(..) {
            let _ = handle.join();
        }
    }

    fn notify(&self, message: String) {
        push(&self.notices, message);
    }

    fn session(&mut self) -> Result<&mut M::Session, BackendError> {
        self.active.as_mut().map(|active| &mut active.session).ok_or_else(|| BackendError("not recording".into()))
    }

    fn transcribe_in_background(&mut self, package: RecordingPackage, audio: Vec<AudioSource>) {
        let id = package.id();
        let sender = self.processing.clone();
        let (status, status_notices) = (Arc::clone(&self.status), Arc::clone(&self.notices));
        let report = move |stage: ProcessingStage| {
            if let Some(message) = status.stage(id, &stage) {
                push(&status_notices, message);
            }
            if let Some(sender) = &sender {
                let _ = sender.send(ProcessingUpdate { id, stage });
            }
        };
        report(ProcessingStage::Finalized);
        if audio.is_empty() {
            report(ProcessingStage::SkippedNoAudio);
            return;
        }
        let library = self.library.clone();
        let (transcriber, notices) = (Arc::clone(&self.transcriber), Arc::clone(&self.notices));
        let report_worker = report.clone();
        let spawned = std::thread::Builder::new().name("transcription".into()).spawn(move || {
            let terminal = match transcribe_recording(transcriber.as_ref(), &package, &audio, &report_worker) {
                TranscriptOutcome::Completed(transcript) => {
                    report_worker(ProcessingStage::SavingTranscript);
                    match library.write_transcript(id, &transcript) {
                        Ok(()) => ProcessingStage::Completed { has_segments: !transcript.segments.is_empty() },
                        Err(error) => ProcessingStage::Failed(format!("Transcript not saved: {error}")),
                    }
                }
                TranscriptOutcome::Unavailable(why) => {
                    ProcessingStage::Unavailable(format!("Transcription unavailable: {why}"))
                }
                TranscriptOutcome::Failed(why) => ProcessingStage::Failed(format!("Transcription failed: {why}")),
            };
            if let ProcessingStage::Unavailable(message) | ProcessingStage::Failed(message) = &terminal {
                push(&notices, message.clone());
            }
            report_worker(terminal);
        });
        match spawned {
            Ok(handle) => self.transcriptions.push(handle),
            Err(error) => {
                let message = format!("Transcription failed: {error}");
                self.notify(message.clone());
                report(ProcessingStage::Failed(message));
            }
        }
    }
}

fn transcribe_recording(
    transcriber: &dyn Transcriber,
    package: &RecordingPackage,
    audio: &[AudioSource],
    report: &impl Fn(ProcessingStage),
) -> TranscriptOutcome {
    let run = |wav: &Path, source| {
        transcriber.transcribe_audio(wav, source, &mut |step| {
            report(ProcessingStage::Transcribing { source, step });
        })
    };
    // Keep narration as the primary transcript (it is also used for dictation).
    // Try loopback if narration is absent or Whisper returned no segments.
    let narration = package.narration();
    let mut empty_narration = None;
    if audio.contains(&AudioSource::Microphone) && narration.is_file() {
        match run(&narration, AudioSource::Microphone) {
            TranscriptOutcome::Completed(transcript) if transcript.segments.is_empty() => {
                empty_narration = Some(transcript);
            }
            outcome => return outcome,
        }
    }
    if let Some(&source) = audio.iter().find(|&&source| source != AudioSource::Microphone) {
        let wav = if package.video().is_file() { video_loopback_wav(package) } else { package.system_audio() };
        if wav.is_file() {
            return run(&wav, source);
        }
    }
    match empty_narration {
        Some(transcript) => TranscriptOutcome::Completed(transcript),
        None => TranscriptOutcome::Unavailable("no recorded WAV is available".into()),
    }
}

fn push(notices: &Mutex<Vec<String>>, message: String) {
    notices.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(message);
}

fn err(message: impl Into<String>) -> BackendError {
    BackendError(message.into())
}

impl<M: Media> RecorderBackend for LibraryBackend<M> {
    fn start(&mut self) -> Result<(), BackendError> {
        if self.active.is_some() {
            return Err(err("already recording"));
        }
        let source = self.source.clone().ok_or_else(|| err("no recording source selected"))?;
        let audio = audio_plan(&source, &self.settings);
        let library = &self.library;
        let mut package = None;
        let mut create = |recorded: &[AudioSource]| {
            let new = NewRecording { title: source.title(), source: source.description(), audio: recorded.to_vec() };
            let created = library.create_recording(new).map_err(|error| error.to_string())?;
            package = Some(created.clone());
            Ok(created)
        };
        let started = match self.media.start(StartRequest { source: &source, audio, live_transcription: std::mem::take(&mut self.live_once) }, &mut create) {
            Ok(started) => started,
            Err(error) => {
                if let Some(orphan) = package {
                    let _ = std::fs::remove_dir_all(orphan.directory());
                }
                return Err(err(format!("cannot start recording: {error}")));
            }
        };
        let package = package.ok_or_else(|| err("cannot start recording: no package was created"))?;
        for notice in started.notices {
            self.notify(notice);
        }
        let failure = self.status.recording(package.id());
        self.report_status_failure(failure);
        self.active = Some(Active { package, session: started.session, events: Vec::new() });
        Ok(())
    }

    /// Ends the recording whatever happens: a session that fails to stop or
    /// finalize is reported as a notice, and the shell returns to idle.
    fn stop(&mut self) -> Result<(), BackendError> {
        let Active { package, mut session, events } = self.active.take().ok_or_else(|| err("not recording"))?;
        let failure = self.status.step(package.id(), StatusState::Processing, STEP_FINALIZING);
        self.report_status_failure(failure);
        for notice in session.take_notices().into_iter().chain(session.closing_notices()) {
            self.notify(notice);
        }
        let stopped = session.stop();
        if stopped.is_ok()
            && !events.is_empty()
            && let Err(error) = self.library.write_events(package.id(), &InputLog { events })
        {
            self.notify(format!("Input events not saved: {error}"));
        }
        let finalized = stopped
            .and_then(|report| self.library.finalize(package.id(), report).map_err(|error| error.to_string()));
        match finalized {
            Ok(metadata) => self.transcribe_in_background(package, metadata.audio),
            Err(error) => {
                self.notify(format!("Recording could not be finalized: {error}"));
                let failure = self.status.step(package.id(), StatusState::Failed, STEP_FINALIZE_FAILED);
                self.report_status_failure(failure);
            }
        }
        Ok(())
    }

    fn pause(&mut self) -> Result<(), BackendError> {
        self.session()?.pause().map_err(err)
    }

    fn resume(&mut self) -> Result<(), BackendError> {
        self.session()?.resume().map_err(err)
    }

    fn screenshot(&mut self, capture: RegionCapture<Vec<u8>>) -> Result<(), BackendError> {
        let id = self.active.as_ref().ok_or_else(|| err("not recording"))?.package.id();
        let r = capture.region;
        let pixels = crop_bgra(&capture.frame, r).ok_or_else(|| err("screenshot not saved: the frame has no pixels"))?;
        let png = self.media.encode_png(r.width, r.height, &pixels).map_err(|e| err(format!("screenshot not saved: {e}")))?;
        let region = PixelRegion { x: r.x, y: r.y, width: r.width, height: r.height };
        self.library
            .add_screenshot(id, capture.frame.media_time, region, &png)
            .map(drop)
            .map_err(|error| err(format!("screenshot not saved: {error}")))
    }

    fn freeze(&mut self) -> Result<(), BackendError> {
        self.session()?.freeze().map_err(err)
    }

    fn unfreeze(&mut self) -> Result<(), BackendError> {
        self.session()?.unfreeze();
        Ok(())
    }

    fn set_overlay(&mut self, overlay: Option<RgbaLayer>) {
        if let Some(active) = self.active.as_mut() {
            active.session.set_overlay(overlay);
        }
    }

    fn latest_composed_frame(&mut self) -> Option<Frame> {
        self.active.as_mut()?.session.latest_frame()
    }

    fn select_source(&mut self, source: Source) -> Result<(), BackendError> {
        if self.active.is_some() {
            return Err(err("the source cannot change while recording"));
        }
        self.source = Some(source);
        self.live_once = false;
        Ok(())
    }

    fn select_source_for_setup(&mut self, source: Source, live_transcription: bool) -> Result<(), BackendError> {
        self.select_source(source)?;
        self.live_once = live_transcription;
        Ok(())
    }

    fn live_caption(&mut self) -> Option<String> {
        let active = self.active.as_mut()?;
        let caption = active.session.live_caption();
        let failure = self.status.live(active.package.id(), caption.as_deref());
        self.report_status_failure(failure);
        caption
    }

    fn selected_source(&self) -> Option<&Source> {
        self.source.as_ref()
    }

    fn set_audio_settings(&mut self, settings: AudioSettings) {
        self.settings = settings;
    }

    fn frame_size(&self) -> Option<Size> {
        self.active.as_ref().map(|active| active.session.frame_size())
    }

    fn take_notices(&mut self) -> Vec<String> {
        if let Some(active) = self.active.as_mut() {
            for notice in active.session.take_notices() {
                push(&self.notices, notice);
            }
        }
        std::mem::take(&mut *self.notices.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    fn record_input_event(&mut self, event: InputEventKind) {
        let Some(active) = self.active.as_mut() else { return };
        if active.events.len() >= MAX_RECORDED_EVENTS {
            return;
        }
        let at_ms = u64::try_from(active.session.position().as_millis()).unwrap_or(u64::MAX);
        active.events.push(InputEvent { at_ms, kind: event });
    }

    fn finish_background_work(&mut self) {
        self.wait_for_transcriptions();
    }
}
