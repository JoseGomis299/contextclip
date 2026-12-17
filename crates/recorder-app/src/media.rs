//! Windows media for [`crate::session::LibraryBackend`]: Windows.Graphics.
//! Capture video (`recorder_capture`) and WASAPI audio (`recorder_audio`)
//! on one timeline (see `crate::audio_mix` for how the clocks are kept
//! equal).
//!
//! Every planned audio source gets its own 48 kHz stereo AAC track in
//! `video.mp4`; microphone chunks are also written in their native format to
//! `narration.wav`. Captured loopback goes to `loopback.wav` for video or
//! `system.wav` for audio-only capture. WAV gaps are filled with silence,
//! so file time = media time for local transcription.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use recorder_audio::{
    AudioCapture, AudioChunk, AudioEvent, AudioSource as AudioKind, SharedClock, WavSampleFormat, WavWriter,
    shared_clock,
};
use recorder_capture::{AudioFormat, CaptureTarget, FrameSize, Recorder, RecorderError, RecordingOptions, TrackId};
use recorder_interaction::{ComposedFrame, RgbaLayer, Size};
use recorder_library::{AudioSource, Finalization, RecordingPackage};
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapEncoder, BitmapPixelFormat};
use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};

use crate::audio_mix::{StereoConverter, TRACK_FORMAT, aligned_clock};
use crate::backend::Frame;
use crate::session::{Media, MediaSession, StartRequest, Started, StoppedSession, video_loopback_wav};
use crate::sources::{SourceKind, library_source, plan_after_audio_error};
use crate::transcription::{PreviewSummary, live_caption_text, preview_source, unavailable_reason};
use recorder_transcribe::{EngineProfile, LiveUpdate, LiveWhisper};

/// A caption older than this (about two preview windows without speech) is
/// cleared instead of being shown as if it were current.
const CAPTION_STALE_AFTER: Duration = Duration::from_secs(9);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn kind_name(source: AudioKind) -> &'static str {
    match source {
        AudioKind::Microphone => "Microphone",
        AudioKind::Application => "Application audio",
        AudioKind::System => "System audio",
    }
}

#[derive(Default)]
pub struct WindowsMedia;

impl Media for WindowsMedia {
    type Session = LiveSession;

    fn start(
        &mut self,
        request: StartRequest<'_>,
        create: &mut dyn FnMut(&[AudioSource]) -> Result<RecordingPackage, String>,
    ) -> Result<Started<LiveSession>, String> {
        let source = request.source;
        let audio_only = source.is_audio_only();
        let target = match source.kind {
            SourceKind::Window { .. } => Some(
                CaptureTarget::for_window(source.handle)
                    .map_err(|error| format!("{} cannot be captured: {error}", source.name))?,
            ),
            SourceKind::Monitor { .. } => Some(
                CaptureTarget::for_monitor(source.handle)
                    .map_err(|error| format!("{} cannot be captured: {error}", source.name))?,
            ),
            SourceKind::AudioOnly { .. } => None,
        };

        // Audio opens first, on a paused clock (nothing is delivered yet), so
        // the package lists only the sources that really opened.
        let now = Instant::now();
        let clock = shared_clock(now);
        let _ = lock(&clock).pause(now);
        let sink = Arc::new(AudioSink::default());
        let mut notices = Vec::new();
        let mut plan = request.audio;
        let audio = loop {
            if plan.is_empty() {
                break None;
            }
            let events = Arc::clone(&sink);
            match AudioCapture::start(&plan, Arc::clone(&clock), move |event| events.on_event(event)) {
                Ok(capture) => break Some(capture),
                Err(error) => {
                    let (next, notice) = plan_after_audio_error(&plan, &error);
                    notices.push(notice);
                    plan = next;
                }
            }
        };
        if audio_only && audio.is_none() {
            return Err("no requested audio source could be opened for audio-only recording".into());
        }
        let recorded: Vec<AudioSource> = plan.iter().map(|s| library_source(s.audio_source())).collect();
        let package = create(&recorded)?;
        // Local preview of one already captured source; it never opens a device.
        // Reuses the shared WhisperEngine when supplied so the post-Stop final
        // pass inherits the warm whisper-server with zero model reload.
        let live = request.live_transcription.then(|| preview_source(&recorded)).flatten().and_then(|source| {
            let started = match request.live_engine.clone() {
                Some(engine) => LiveWhisper::start_with_engine(engine, source),
                None => LiveWhisper::start(None, source),
            };
            match started {
                Ok(live) => Some((source, Arc::new(live))),
                Err(error) => {
                    notices.push(format!("Live transcription unavailable: {error}"));
                    None
                }
            }
        });
        let live_source = live.as_ref().map(|(source, _)| *source);
        sink.set_preview_source(live_source);
        let _replaced = sink.set_live(live.clone());
        drop(_replaced);
        let live = live.map(|(_, live)| live);

        if let Some(target) = target {
            let mut options = RecordingOptions::new(package.video());
            options.max_width = request.video.max_width;
            options.max_height = request.video.max_height;
            options.video_bitrate = request.video.bitrate_bps();
            let mut tracks = Vec::new();
            for planned in &plan {
                let format = AudioFormat { sample_rate: TRACK_FORMAT.sample_rate, channels: TRACK_FORMAT.channels };
                let id = options.add_audio_track(format).map_err(|error| error.to_string())?;
                tracks.push(Track { source: planned.audio_source(), id, converter: None });
            }
            let recorder = Arc::new(Recorder::start(target, options).map_err(|error| error.to_string())?);
            let size = recorder.source_size();
            let frame_size = Size::new(size.width, size.height).ok_or("the source has no pixels")?;
            sink.attach_video(Arc::clone(&recorder), tracks, package.narration(), video_loopback_wav(&package));
            *lock(&clock) = aligned_clock(recorder.position(), Instant::now());
            let session = LiveSession {
                recorder: Some(recorder), audio, clock, sink, frame_size, next_id: 0, live,
                deferred_live: Vec::new(), live_source, preview_windows: 0, caption: None,
            };
            Ok(Started { session, notices })
        } else {
            sink.attach_audio_only(package.narration(), package.system_audio());
            *lock(&clock) = aligned_clock(Duration::ZERO, Instant::now());
            let frame_size = Size::new(1, 1).expect("non-zero");
            let session = LiveSession {
                recorder: None, audio, clock, sink, frame_size, next_id: 0, live,
                deferred_live: Vec::new(), live_source, preview_windows: 0, caption: None,
            };
            Ok(Started { session, notices })
        }
    }

    fn encode_png(&self, width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>, String> {
        encode_png(width, height, bgra).map_err(|error| format!("PNG encoding failed: {error}"))
    }
}

/// Encodes opaque BGRA pixels with the Windows imaging codecs.
pub fn encode_png(width: u32, height: u32, bgra: &[u8]) -> windows::core::Result<Vec<u8>> {
    let stream = InMemoryRandomAccessStream::new()?;
    let encoder = BitmapEncoder::CreateAsync(BitmapEncoder::PngEncoderId()?, &stream)?.get()?;
    encoder.SetPixelData(BitmapPixelFormat::Bgra8, BitmapAlphaMode::Ignore, width, height, 96.0, 96.0, bgra)?;
    encoder.FlushAsync()?.get()?;
    let size = u32::try_from(stream.Size()?).map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY))?;
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
    reader.LoadAsync(size)?.get()?;
    let mut png = vec![0; size as usize];
    reader.ReadBytes(&mut png)?;
    Ok(png)
}

pub struct LiveSession {
    /// `None` in audio-only mode (no screen/video capture).
    recorder: Option<Arc<Recorder>>,
    audio: Option<AudioCapture>,
    /// Owned here: only this session pauses or re-aligns it.
    clock: SharedClock,
    sink: Arc<AudioSink>,
    frame_size: Size,
    next_id: u64,
    /// Local Whisper preview of one recorded source, when enabled in setup.
    live: Option<Arc<LiveWhisper>>,
    /// Cancelled preview handles deferred so neither the capture thread nor
    /// the UI thread blocks joining a worker queued behind an overlapping pass.
    deferred_live: Vec<Arc<LiveWhisper>>,
    /// The source that live preview was started for, if any.
    live_source: Option<AudioSource>,
    /// Number of preview windows received during this recording.
    preview_windows: usize,
    /// Latest caption and when it arrived.
    caption: Option<(String, Instant)>,
}

impl LiveSession {
    /// Cancels and detaches the preview without dropping the last
    /// `Arc<LiveWhisper>` on the capture or UI thread; deferred handles are
    /// handed off on Stop (or dropped after `audio.stop()` on abnormal Drop).
    fn stop_live(&mut self) {
        // 1. Cancel via borrow while `self.live` keeps refcount >= 2.
        if let Some(live) = &self.live {
            live.cancel();
        }
        // 2. Detach from `AudioSink` outside its mutex BEFORE touching `self.live`,
        //    so a WASAPI capture thread can never drop the last `Arc<LiveWhisper>`.
        if let Some((_, sink_live)) = self.sink.set_live(None) {
            self.deferred_live.push(sink_live);
        }
        self.deferred_live.extend(self.sink.take_retired_live());
        // 3. Move `self.live` into `deferred_live` instead of blocking the UI
        //    thread in `LiveWhisper::drop`.
        if let Some(live) = self.live.take() {
            self.deferred_live.push(live);
        }
        self.caption = None;
    }

    fn build_preview_summary(&self) -> Option<PreviewSummary> {
        let source = self.live_source?;
        let state = lock(&self.sink.state);
        Some(PreviewSummary {
            // `LiveWhisper` always runs `EngineProfile::Preview` over 4-second
            // windows, so the lossless reuse gate always runs `EngineProfile::Final`
            // on the finalized WAV while reusing the warm `whisper-server`.
            profile: EngineProfile::Preview,
            source,
            window_count: self.preview_windows,
            decoded_frames: 0,
            total_frames: state.preview_total_frames,
            dropped_packets: state.preview_dropped_packets,
            discontinuities: state.preview_discontinuities,
            interrupted: state.preview_interrupted,
            transcript: None,
        })
    }

    /// Application and system audio go silent while the canvas is frozen;
    /// the microphone keeps narrating.
    fn mute_sources(&self, muted: bool) {
        if let Some(audio) = &self.audio {
            audio.set_muted(AudioKind::Application, muted);
            audio.set_muted(AudioKind::System, muted);
        }
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        // Cancel first, detach from sink outside its lock, stop WASAPI capture
        // threads, then drop any remaining `LiveWhisper` handles.
        self.stop_live();
        if let Some(audio) = self.audio.take() {
            audio.stop();
        }
        self.deferred_live.clear();
    }
}

impl MediaSession for LiveSession {
    fn pause(&mut self) -> Result<(), String> {
        // Media time excludes the pause, so the preview must not join across it.
        if let Some(live) = &self.live {
            live.mark_discontinuity();
            lock(&self.sink.state).preview_discontinuities += 1;
        }
        // Audio first, so no chunk is stamped after the video stops.
        if let Some(audio) = &self.audio {
            audio.pause();
        }
        match &self.recorder {
            Some(recorder) => recorder.pause().map(drop).map_err(|error| error.to_string()),
            None => Ok(()),
        }
    }

    fn resume(&mut self) -> Result<(), String> {
        match &self.recorder {
            Some(recorder) => {
                recorder.resume().map_err(|error| error.to_string())?;
                // Re-aligning resumes audio exactly at the video position and drops
                // packets captured during the pause.
                *lock(&self.clock) = aligned_clock(recorder.position(), Instant::now());
                Ok(())
            }
            None => {
                if let Some(audio) = &self.audio {
                    audio.resume();
                }
                Ok(())
            }
        }
    }

    fn freeze(&mut self) -> Result<(), String> {
        let Some(recorder) = &self.recorder else {
            return Err("not available in audio-only mode".into());
        };
        recorder.freeze().map_err(|error| error.to_string())?;
        self.mute_sources(true);
        Ok(())
    }

    fn unfreeze(&mut self) {
        if let Some(recorder) = &self.recorder {
            recorder.unfreeze();
            self.mute_sources(false);
        }
    }

    fn set_overlay(&mut self, overlay: Option<Arc<RgbaLayer>>) {
        let Some(recorder) = &self.recorder else { return };
        let layer = overlay.map(shared_capture_layer);
        let result = match layer.transpose() {
            Ok(layer) => recorder.set_overlay(layer),
            Err(error) => Err(error.into()),
        };
        if let Err(error) = result {
            self.sink.notice(format!("Annotations not recorded: {error}"));
        }
    }

    fn latest_frame(&mut self) -> Option<Frame> {
        let frame = self.recorder.as_ref()?.latest_composed_frame().ok()?;
        self.next_id += 1;
        let size = Size::new(frame.size.width, frame.size.height)?;
        Some(ComposedFrame { id: self.next_id, media_time: frame.media_time, size, image: frame.bgra })
    }

    fn frame_size(&self) -> Size {
        self.frame_size
    }

    fn position(&self) -> Duration {
        match &self.recorder {
            Some(recorder) => recorder.position(),
            None => lock(&self.clock).position(Instant::now()).unwrap_or_default(),
        }
    }

    fn take_notices(&mut self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.sink.notices))
    }

    fn live_caption(&mut self) -> Option<String> {
        let live = self.live.as_ref()?;
        match live.try_update() {
            Some(LiveUpdate::Transcript(transcript)) => {
                self.preview_windows += 1;
                if let Some(caption) = live_caption_text(&transcript) {
                    self.caption = Some((caption, Instant::now()));
                }
            }
            Some(LiveUpdate::Unavailable(why)) => {
                lock(&self.sink.state).preview_interrupted = true;
                self.sink.notice(format!("Live transcription unavailable: {}", unavailable_reason(&why)));
                self.stop_live();
            }
            Some(LiveUpdate::Failed(error)) => {
                lock(&self.sink.state).preview_interrupted = true;
                self.sink.notice(format!("Live transcription stopped: {error}"));
                self.stop_live();
            }
            None => {}
        }
        if self.caption.as_ref().is_some_and(|(_, at)| at.elapsed() >= CAPTION_STALE_AFTER) {
            self.caption = None;
        }
        if lock(&self.sink.state).live.is_none() && self.live.is_some() {
            // The sink stopped the preview to protect the recording.
            self.stop_live();
        }
        self.caption.as_ref().map(|(caption, _)| caption.clone())
    }

    fn closing_notices(&mut self) -> Vec<String> {
        let dropped = lock(&self.sink.state).mux_dropped;
        if dropped.is_zero() {
            return Vec::new();
        }
        vec![format!("video.mp4 is missing {:.1} s of audio because the encoder fell behind.", dropped.as_secs_f64())]
    }

    fn preview_summary(&mut self) -> Option<PreviewSummary> {
        self.build_preview_summary()
    }

    fn take_cleanup(&mut self) -> Option<Box<dyn Send>> {
        self.stop_live();
        let cleanup = std::mem::take(&mut self.deferred_live);
        (!cleanup.is_empty()).then(|| Box::new(cleanup) as Box<dyn Send>)
    }

    fn stop(self) -> Result<Finalization, String> {
        let StoppedSession { finalization, cleanup, .. } = self.stop_with_handoff();
        drop(cleanup);
        finalization
    }

    fn stop_with_handoff(mut self) -> StoppedSession {
        // 1 & 2. Cancel preview and detach from `AudioSink` without dropping any
        // `Arc<LiveWhisper>` on the UI or capture thread.
        let cleanup = self.take_cleanup();
        let recorder = self.recorder.take();
        let audio = self.audio.take();
        // 3. Audio first: its threads are joined BEFORE joining LiveWhisper, so
        // no chunk is in flight and all frames are accounted for.
        if let Some(audio) = audio {
            audio.stop();
        }
        // 4. Sample preview telemetry strictly after audio capture has stopped.
        let preview_summary = self.build_preview_summary();
        let (narration, loopback) = self.sink.detach();
        if let Some(narration) = narration
            && let Err(error) = narration.finalize()
        {
            eprintln!("narration.wav not finalized: {error}");
        }
        if let Some(loopback) = loopback
            && let Err(error) = loopback.finalize()
        {
            let name = if recorder.is_some() { "loopback.wav" } else { "system.wav" };
            eprintln!("{name} not finalized: {error}");
        }
        let finalization = match recorder {
            Some(recorder) => {
                match Arc::try_unwrap(recorder).map_err(|_| "the recorder is still in use".to_string()) {
                    Ok(recorder) => recorder.stop().map_err(|error| error.to_string()).map(|report| Finalization {
                        duration: report.duration,
                        encoder: report.encoder.to_string(),
                        frames_written: report.frames_written,
                        frames_dropped: report.frames_dropped,
                    }),
                    Err(error) => Err(error),
                }
            }
            None => {
                let duration = lock(&self.clock).stop(Instant::now()).unwrap_or_default();
                Ok(Finalization {
                    duration,
                    encoder: "audio-only (wav)".into(),
                    frames_written: 0,
                    frames_dropped: 0,
                })
            }
        };
        StoppedSession { finalization, preview_summary, cleanup }
    }
}

struct Track {
    source: AudioKind,
    id: TrackId,
    /// Built from the first chunk's format; rebuilt if it changes.
    converter: Option<((u32, u16), StereoConverter)>,
}

#[derive(Default)]
struct SinkState {
    active: bool,
    recorder: Option<Arc<Recorder>>,
    tracks: Vec<Track>,
    narration_path: Option<PathBuf>,
    narration: Option<WavWriter>,
    narration_failed: bool,
    loopback_path: Option<PathBuf>,
    loopback: Option<WavWriter>,
    loopback_failed: bool,
    /// Set after the first packet the overloaded encoder rejected.
    mux_overrun_reported: bool,
    /// Total audio the overloaded encoder rejected from video.mp4.
    mux_dropped: Duration,
    /// The previewed source and its worker; packets are offered, never awaited.
    live: Option<(AudioSource, Arc<LiveWhisper>)>,
    /// Preview workers retired on capture-thread overrun; held here so a WASAPI
    /// capture thread never drops an `Arc<LiveWhisper>` (inside or outside the lock).
    retired_live: Vec<Arc<LiveWhisper>>,
    /// The audio source preview was attached to (preserved even after cancel so
    /// `preview_total_frames` keeps counting every frame written until Stop).
    preview_source: Option<AudioSource>,
    /// Telemetry for the lossless preview-reuse gate at Stop.
    preview_total_frames: u64,
    preview_dropped_packets: u64,
    preview_discontinuities: u64,
    preview_interrupted: bool,
}

/// Receives audio on the capture threads: microphone and loopback to
/// separate WAVs and, when recording video, to their respective MP4 tracks.
#[derive(Default)]
struct AudioSink {
    state: Mutex<SinkState>,
    notices: Mutex<Vec<String>>,
}

impl AudioSink {
    fn notice(&self, message: String) {
        lock(&self.notices).push(message);
    }

    fn set_preview_source(&self, source: Option<AudioSource>) {
        lock(&self.state).preview_source = source;
    }

    /// Replaces the live preview handle and returns the previous one so it is
    /// never dropped while `self.state` is locked.
    fn set_live(
        &self,
        live: Option<(AudioSource, Arc<LiveWhisper>)>,
    ) -> Option<(AudioSource, Arc<LiveWhisper>)> {
        std::mem::replace(&mut lock(&self.state).live, live)
    }

    /// Takes any preview handles retired on overrun so they are dropped outside
    /// `self.state` and off the WASAPI capture thread.
    fn take_retired_live(&self) -> Vec<Arc<LiveWhisper>> {
        std::mem::take(&mut lock(&self.state).retired_live)
    }

    fn attach_video(
        &self, recorder: Arc<Recorder>, tracks: Vec<Track>, narration: PathBuf, loopback: PathBuf,
    ) {
        let mut state = lock(&self.state);
        state.active = true;
        state.recorder = Some(recorder);
        state.tracks = tracks;
        state.narration_path = Some(narration);
        state.loopback_path = Some(loopback);
    }

    fn attach_audio_only(&self, narration: PathBuf, system: PathBuf) {
        let mut state = lock(&self.state);
        state.active = true;
        state.recorder = None;
        state.tracks.clear();
        state.narration_path = Some(narration);
        state.loopback_path = Some(system);
    }

    /// Releases the recorder and hands back any open WAV writers.
    fn detach(&self) -> (Option<WavWriter>, Option<WavWriter>) {
        let mut state = lock(&self.state);
        state.active = false;
        state.recorder = None;
        (state.narration.take(), state.loopback.take())
    }

    fn on_event(&self, event: AudioEvent) {
        match event {
            AudioEvent::Chunk(chunk) => self.write(&chunk),
            AudioEvent::Failed { source, error } => self.notice(format!("{} stopped: {error}", kind_name(source))),
        }
    }

    fn write(&self, chunk: &AudioChunk) {
        let mut guard = lock(&self.state);
        let state = &mut *guard;
        if !state.active {
            return;
        }
        if state.preview_source == Some(library_source(chunk.source)) {
            state.preview_total_frames = state.preview_total_frames.saturating_add(chunk.frames() as u64);
        }
        if let Some((source, live)) = &state.live
            && *source == library_source(chunk.source)
        {
            // Non-blocking; a busy preview simply skips this packet.
            if !live.try_push(&chunk.samples, chunk.sample_rate, chunk.channels, chunk.media_time) {
                state.preview_dropped_packets = state.preview_dropped_packets.saturating_add(1);
            }
        }
        if chunk.source == AudioKind::Microphone {
            if let Err(error) = write_wav_slot(&mut state.narration, &state.narration_path, &mut state.narration_failed, chunk) {
                if !std::mem::replace(&mut state.narration_failed, true) {
                    self.notice(format!("Narration not saved: {error}"));
                }
            }
        } else if let Err(error) = write_wav_slot(
            &mut state.loopback, &state.loopback_path, &mut state.loopback_failed, chunk,
        ) && !std::mem::replace(&mut state.loopback_failed, true)
        {
            self.notice(format!("{} not saved: {error}", kind_name(chunk.source)));
        }
        let Some(recorder) = state.recorder.clone() else { return };
        let Some(track) = state.tracks.iter_mut().find(|track| track.source == chunk.source) else { return };
        let format = (chunk.sample_rate, chunk.channels);
        if track.converter.as_ref().is_none_or(|(seen, _)| *seen != format) {
            track.converter = Some((format, StereoConverter::new(chunk.sample_rate, chunk.channels)));
        }
        let Some((_, converter)) = track.converter.as_mut() else { return };
        let samples = converter.convert(&chunk.samples);
        if !samples.is_empty() {
            // `false` means the video is paused: the chunk is discarded.
            match recorder.write_audio(track.id, &samples, chunk.media_time) {
                Err(RecorderError::AudioQueueFull) => {
                    let frames = chunk.frames() as f64;
                    state.mux_dropped += Duration::from_secs_f64(frames / f64::from(chunk.sample_rate.max(1)));
                    // The preview competes for CPU; give it up so the recording keeps up.
                    if let Some((_, live)) = state.live.take() {
                        state.preview_interrupted = true;
                        live.cancel();
                        // Never drop `Arc<LiveWhisper>` inside `self.state` or on the
                        // WASAPI capture thread; `LiveSession` reaps it on Stop/Drop.
                        state.retired_live.push(live);
                        self.notice("Live transcription stopped so the recording can keep up; \
                            the full transcript is still made after Stop.".into());
                    }
                    if !std::mem::replace(&mut state.mux_overrun_reported, true) {
                        let wav = if state.narration_failed || state.loopback_failed {
                            "a separate WAV file also failed to save (see the earlier notice)"
                        } else {
                            "the separate WAV files are complete"
                        };
                        self.notice(format!("The video encoder fell behind, so some audio is missing from video.mp4; {wav}."));
                    }
                }
                Err(error) => eprintln!("{} chunk not muxed: {error}", kind_name(chunk.source)),
                Ok(_) => {}
            }
        }
    }
}

fn write_wav_slot(
    writer: &mut Option<WavWriter>,
    path: &Option<PathBuf>,
    failed: &mut bool,
    chunk: &AudioChunk,
) -> Result<(), String> {
    if *failed {
        return Ok(());
    }
    if writer.is_none() {
        let Some(path) = path else { return Ok(()) };
        let created = WavWriter::create(path, chunk.sample_rate, chunk.channels, WavSampleFormat::Pcm16)
            .map_err(|error| error.to_string())?;
        *writer = Some(created);
    }
    match writer.as_mut() {
        Some(w) => w.write_chunk(chunk).map_err(|error| error.to_string()),
        None => Ok(()),
    }
}

/// Shares an immutable `recorder_interaction::RgbaLayer` with `recorder_capture`
/// without copying its pixel buffer.
struct SharedOverlayPixels(Arc<RgbaLayer>);

impl AsRef<[u8]> for SharedOverlayPixels {
    fn as_ref(&self) -> &[u8] {
        self.0.pixels()
    }
}

fn shared_capture_layer(layer: Arc<RgbaLayer>) -> Result<recorder_capture::RgbaLayer, recorder_capture::FrameError> {
    let size = FrameSize::new(layer.size().width(), layer.size().height());
    recorder_capture::RgbaLayer::from_shared(size, Arc::new(SharedOverlayPixels(layer)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_capture_layer_reuses_exact_interaction_pixel_pointer() {
        let size = Size::new(4, 2).unwrap();
        let layer = Arc::new(RgbaLayer::from_pixels(size, [1, 2, 3, 255].repeat(8)).unwrap());
        let expected_ptr = layer.pixels().as_ptr();
        let capture = shared_capture_layer(Arc::clone(&layer)).unwrap();
        assert_eq!(capture.size(), FrameSize::new(4, 2));
        assert_eq!(capture.pixels().as_ptr(), expected_ptr);
    }
}
