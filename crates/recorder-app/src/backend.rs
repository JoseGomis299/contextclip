//! The seam between the shell and the recorder pipeline.
//!
//! The real implementation is [`crate::session::LibraryBackend`] over the
//! Windows media in `crate::media`; [`LoggingBackend`] only reports calls and
//! remains as a no-frames stand-in.

use std::fmt;
use std::sync::Arc;

use recorder_interaction::{ComposedFrame, RegionCapture, RgbaLayer, Size};
use recorder_library::InputEventKind;

use crate::config::VideoSettings;
use crate::sources::{AudioSettings, Source};

/// A composed frame whose image is BGRA8, row-major, `width * 4` bytes per
/// row. An empty image means the backend had no pixels to offer.
pub type Frame = ComposedFrame<Vec<u8>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendError(pub String);

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BackendError {}

/// What the shell asks of the recorder. Calls arrive on the UI thread and
/// should return quickly.
pub trait RecorderBackend {
    fn start(&mut self) -> Result<(), BackendError>;
    fn stop(&mut self) -> Result<(), BackendError>;
    fn pause(&mut self) -> Result<(), BackendError>;
    fn resume(&mut self) -> Result<(), BackendError>;
    /// Saves the region of a frame taken when the picker opened; its media
    /// time is the screenshot's point in the recording.
    fn screenshot(&mut self, capture: RegionCapture<Vec<u8>>) -> Result<(), BackendError>;
    /// Holds the current base frame; overlays keep being composited.
    fn freeze(&mut self) -> Result<(), BackendError>;
    fn unfreeze(&mut self) -> Result<(), BackendError>;
    /// The annotation and trail layer to composite into the video, if any.
    /// Shared via `Arc` so single-layer updates avoid copying pixel buffers.
    fn set_overlay(&mut self, overlay: Option<Arc<RgbaLayer>>);
    fn latest_composed_frame(&mut self) -> Option<Frame>;

    /// Chooses what the next recording captures.
    fn select_source(&mut self, _source: Source) -> Result<(), BackendError> {
        Err(BackendError("this backend records no sources".into()))
    }
    /// Selects the source and the local picker's one-shot preview choice together.
    fn select_source_for_setup(&mut self, source: Source, _live_transcription: bool) -> Result<(), BackendError> {
        self.select_source(source)
    }
    /// Whether the next start saves a final transcript (`transcript.json`).
    /// One-shot like the setup's live preview: a start consumes it and any
    /// source selection resets it to `true`.
    fn set_transcript_once(&mut self, _save: bool) {}
    fn selected_source(&self) -> Option<&Source> {
        None
    }
    /// True when the currently selected source is audio-only (no screen capture).
    fn is_audio_only(&self) -> bool {
        self.selected_source().is_some_and(Source::is_audio_only)
    }
    fn set_audio_settings(&mut self, _settings: AudioSettings) {}
    fn set_video_settings(&mut self, _settings: VideoSettings) {}
    /// Size of the recorded frames while recording; overlays use it.
    fn frame_size(&self) -> Option<Size> {
        None
    }
    /// Messages for the user raised since the last call, possibly from
    /// background work (transcription).
    fn take_notices(&mut self) -> Vec<String> {
        Vec::new()
    }
    /// Local-only status or provisional caption from the active recording.
    fn live_caption(&mut self) -> Option<String> {
        None
    }
    /// Appends one click or keystroke event stamped at the current media time.
    fn record_input_event(&mut self, _event: InputEventKind) {}
    /// Waits for any in-flight background work (such as Whisper transcription)
    /// before the app exits.
    fn finish_background_work(&mut self) {}
}

impl<B: RecorderBackend + ?Sized> RecorderBackend for Box<B> {
    fn start(&mut self) -> Result<(), BackendError> {
        (**self).start()
    }
    fn stop(&mut self) -> Result<(), BackendError> {
        (**self).stop()
    }
    fn pause(&mut self) -> Result<(), BackendError> {
        (**self).pause()
    }
    fn resume(&mut self) -> Result<(), BackendError> {
        (**self).resume()
    }
    fn screenshot(&mut self, capture: RegionCapture<Vec<u8>>) -> Result<(), BackendError> {
        (**self).screenshot(capture)
    }
    fn freeze(&mut self) -> Result<(), BackendError> {
        (**self).freeze()
    }
    fn unfreeze(&mut self) -> Result<(), BackendError> {
        (**self).unfreeze()
    }
    fn set_overlay(&mut self, overlay: Option<Arc<RgbaLayer>>) {
        (**self).set_overlay(overlay)
    }
    fn latest_composed_frame(&mut self) -> Option<Frame> {
        (**self).latest_composed_frame()
    }
    fn select_source(&mut self, source: Source) -> Result<(), BackendError> {
        (**self).select_source(source)
    }
    fn select_source_for_setup(&mut self, source: Source, live_transcription: bool) -> Result<(), BackendError> {
        (**self).select_source_for_setup(source, live_transcription)
    }
    fn set_transcript_once(&mut self, save: bool) {
        (**self).set_transcript_once(save)
    }
    fn selected_source(&self) -> Option<&Source> {
        (**self).selected_source()
    }
    fn is_audio_only(&self) -> bool {
        (**self).is_audio_only()
    }
    fn set_audio_settings(&mut self, settings: AudioSettings) {
        (**self).set_audio_settings(settings)
    }
    fn set_video_settings(&mut self, settings: VideoSettings) {
        (**self).set_video_settings(settings)
    }
    fn frame_size(&self) -> Option<Size> {
        (**self).frame_size()
    }
    fn take_notices(&mut self) -> Vec<String> {
        (**self).take_notices()
    }
    fn live_caption(&mut self) -> Option<String> {
        (**self).live_caption()
    }
    fn record_input_event(&mut self, event: InputEventKind) {
        (**self).record_input_event(event)
    }
    fn finish_background_work(&mut self) {
        (**self).finish_background_work()
    }
}

/// A stand-in that records nothing and logs every call.
pub struct LoggingBackend {
    sink: Box<dyn FnMut(String)>,
}

impl LoggingBackend {
    pub fn new(sink: impl FnMut(String) + 'static) -> Self {
        Self { sink: Box::new(sink) }
    }

    fn log(&mut self, what: impl fmt::Display) -> Result<(), BackendError> {
        (self.sink)(format!("backend: {what}"));
        Ok(())
    }
}

impl RecorderBackend for LoggingBackend {
    fn start(&mut self) -> Result<(), BackendError> {
        self.log("start")
    }
    fn stop(&mut self) -> Result<(), BackendError> {
        self.log("stop")
    }
    fn pause(&mut self) -> Result<(), BackendError> {
        self.log("pause")
    }
    fn resume(&mut self) -> Result<(), BackendError> {
        self.log("resume")
    }
    fn screenshot(&mut self, capture: RegionCapture<Vec<u8>>) -> Result<(), BackendError> {
        let r = capture.region;
        let at = capture.frame.media_time.as_millis();
        self.log(format_args!("screenshot at {at}ms region {},{} {}x{}", r.x, r.y, r.width, r.height))
    }
    fn freeze(&mut self) -> Result<(), BackendError> {
        self.log("freeze")
    }
    fn unfreeze(&mut self) -> Result<(), BackendError> {
        self.log("unfreeze")
    }
    fn set_overlay(&mut self, overlay: Option<Arc<RgbaLayer>>) {
        let _ = match overlay {
            Some(layer) => self.log(format_args!("set_overlay({}x{})", layer.size().width(), layer.size().height())),
            None => self.log("set_overlay(none)"),
        };
    }
    fn latest_composed_frame(&mut self) -> Option<Frame> {
        let _ = self.log("latest_composed_frame -> none");
        None
    }
}
