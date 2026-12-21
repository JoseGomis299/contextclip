//! Linux media adapter for [`RecordingSession`](crate::session::RecordingSession).
//!
//! X11/Wayland video comes from `recorder-capture`; microphone and system audio
//! come from the existing PulseAudio/PipeWire-compatible `recorder-audio`
//! backend. The shared pause/freeze/overlay and WAV timeline contracts match
//! the Windows adapter.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use recorder_audio::{
    AudioCapture, AudioChunk, AudioEvent, AudioSource as AudioKind, SharedClock, WavSampleFormat, WavWriter,
    shared_clock,
};
use recorder_capture::{AudioFormat, CaptureTarget, FrameSize, Recorder, RecorderError, RecordingOptions, TrackId};
use recorder_interaction::{ComposedFrame, RgbaLayer, Size};
use recorder_library::{AudioSource, Finalization, RecordingPackage};

use crate::audio_mix::{StereoConverter, TRACK_FORMAT, aligned_clock};
use crate::session::{Frame, Media, MediaSession, StartRequest, Started, video_loopback_wav};
use crate::sources::{library_source, plan_after_audio_error};

use super::desktop::{CaptureRoute, DesktopKind, capture_route};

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
pub struct LinuxMedia;

pub(crate) fn capture_target(source: &crate::sources::Source) -> Result<Option<CaptureTarget>, String> {
    let route = capture_route(source, DesktopKind::from_env());
    let target = match route {
        CaptureRoute::AudioOnly => return Ok(None),
        CaptureRoute::Portal => recorder_capture::pick_target()
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "Wayland source selection was cancelled".to_string())?,
        CaptureRoute::Window => CaptureTarget::for_window(source.handle)
            .map_err(|error| format!("{} cannot be captured: {error}", source.name))?,
        CaptureRoute::Monitor => CaptureTarget::for_monitor(source.handle)
            .map_err(|error| format!("{} cannot be captured: {error}", source.name))?,
    };
    Ok(Some(target))
}

impl Media for LinuxMedia {
    type Session = LinuxSession;

    fn start(
        &mut self,
        request: StartRequest<'_>,
        create: &mut dyn FnMut(&[AudioSource]) -> Result<RecordingPackage, String>,
    ) -> Result<Started<LinuxSession>, String> {
        let audio_only = request.source.is_audio_only();
        let target = capture_target(request.source)?;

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
        let recorded: Vec<AudioSource> = plan.iter().map(|source| library_source(source.audio_source())).collect();
        let package = create(&recorded)?;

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
            Ok(Started {
                session: LinuxSession { recorder: Some(recorder), audio, clock, sink, frame_size, next_id: 0 },
                notices,
            })
        } else {
            sink.attach_audio_only(package.narration(), package.system_audio());
            *lock(&clock) = aligned_clock(Duration::ZERO, Instant::now());
            Ok(Started {
                session: LinuxSession {
                    recorder: None, audio, clock, sink,
                    frame_size: Size::new(1, 1).expect("non-zero"), next_id: 0,
                },
                notices,
            })
        }
    }

    fn encode_png(&self, width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>, String> {
        encode_png(width, height, bgra)
    }
}

pub fn encode_png(width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>, String> {
    let expected = (width as usize).checked_mul(height as usize).and_then(|pixels| pixels.checked_mul(4))
        .ok_or("PNG dimensions are too large")?;
    if width == 0 || height == 0 || bgra.len() != expected {
        return Err("PNG input does not match its dimensions".into());
    }
    let program = std::env::var("CONTEXTCLIP_FFMPEG").ok().filter(|value| !value.is_empty())
        .unwrap_or_else(|| "ffmpeg".into());
    let mut child = Command::new(&program)
        .args([
            "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "bgra",
            "-video_size", &format!("{width}x{height}"), "-i", "pipe:0", "-frames:v", "1",
            "-f", "image2pipe", "-vcodec", "png", "pipe:1",
        ])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|error| format!("cannot start FFmpeg {program}: {error}"))?;
    child.stdin.take().expect("piped stdin").write_all(bgra).map_err(|error| format!("FFmpeg input failed: {error}"))?;
    let output = child.wait_with_output().map_err(|error| format!("FFmpeg wait failed: {error}"))?;
    if !output.status.success() {
        return Err(format!("PNG encoding failed: {}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    if output.stdout.is_empty() {
        return Err("FFmpeg produced no PNG data".into());
    }
    Ok(output.stdout)
}

pub struct LinuxSession {
    recorder: Option<Arc<Recorder>>,
    audio: Option<AudioCapture>,
    clock: SharedClock,
    sink: Arc<AudioSink>,
    frame_size: Size,
    next_id: u64,
}

impl LinuxSession {
    fn mute_sources(&self, muted: bool) {
        if let Some(audio) = &self.audio {
            audio.set_muted(AudioKind::Application, muted);
            audio.set_muted(AudioKind::System, muted);
        }
    }
}

impl Drop for LinuxSession {
    fn drop(&mut self) {
        if let Some(audio) = self.audio.take() {
            audio.stop();
        }
    }
}

impl MediaSession for LinuxSession {
    fn pause(&mut self) -> Result<(), String> {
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
        let Some(recorder) = &self.recorder else { return Err("not available in audio-only mode".into()) };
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

    fn frame_size(&self) -> Size { self.frame_size }

    fn position(&self) -> Duration {
        match &self.recorder {
            Some(recorder) => recorder.position(),
            None => lock(&self.clock).position(Instant::now()).unwrap_or_default(),
        }
    }

    fn take_notices(&mut self) -> Vec<String> { std::mem::take(&mut *lock(&self.sink.notices)) }

    fn closing_notices(&mut self) -> Vec<String> {
        let dropped = lock(&self.sink.state).mux_dropped;
        if dropped.is_zero() {
            Vec::new()
        } else {
            vec![format!("video.mp4 is missing {:.1} s of audio because the encoder fell behind.", dropped.as_secs_f64())]
        }
    }

    fn stop(mut self) -> Result<Finalization, String> {
        let recorder = self.recorder.take();
        let audio = self.audio.take();
        if let Some(audio) = audio {
            audio.stop();
        }
        let (narration, loopback) = self.sink.detach();
        if let Some(narration) = narration
            && let Err(error) = narration.finalize()
        {
            eprintln!("narration.wav not finalized: {error}");
        }
        if let Some(loopback) = loopback
            && let Err(error) = loopback.finalize()
        {
            eprintln!("{} not finalized: {error}", if recorder.is_some() { "loopback.wav" } else { "system.wav" });
        }
        match recorder {
            Some(recorder) => match Arc::try_unwrap(recorder).map_err(|_| "the recorder is still in use".to_string()) {
                Ok(recorder) => recorder.stop().map_err(|error| error.to_string()).map(|report| Finalization {
                    duration: report.duration,
                    encoder: report.encoder.to_string(),
                    frames_written: report.frames_written,
                    frames_dropped: report.frames_dropped,
                }),
                Err(error) => Err(error),
            },
            None => Ok(Finalization {
                duration: lock(&self.clock).stop(Instant::now()).unwrap_or_default(),
                encoder: "audio-only (wav)".into(), frames_written: 0, frames_dropped: 0,
            }),
        }
    }
}

struct Track {
    source: AudioKind,
    id: TrackId,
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
    mux_overrun_reported: bool,
    mux_dropped: Duration,
}

#[derive(Default)]
struct AudioSink {
    state: Mutex<SinkState>,
    notices: Mutex<Vec<String>>,
}

impl AudioSink {
    fn notice(&self, message: String) { lock(&self.notices).push(message); }

    fn attach_video(&self, recorder: Arc<Recorder>, tracks: Vec<Track>, narration: PathBuf, loopback: PathBuf) {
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
        if chunk.source == AudioKind::Microphone {
            if let Err(error) = write_wav_slot(&mut state.narration, &state.narration_path, &mut state.narration_failed, chunk)
                && !std::mem::replace(&mut state.narration_failed, true)
            {
                self.notice(format!("Narration not saved: {error}"));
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
        if samples.is_empty() {
            return;
        }
        match recorder.write_audio(track.id, &samples, chunk.media_time) {
            Err(RecorderError::AudioQueueFull) => {
                let frames = chunk.frames() as f64;
                state.mux_dropped += Duration::from_secs_f64(frames / f64::from(chunk.sample_rate.max(1)));
                if !std::mem::replace(&mut state.mux_overrun_reported, true) {
                    let wav = if state.narration_failed || state.loopback_failed {
                        "a separate WAV file also failed to save (see the earlier notice)"
                    } else {
                        "the separate WAV files are complete"
                    };
                    self.notice(format!(
                        "The video encoder fell behind, so some audio is missing from video.mp4; {wav}."
                    ));
                }
            }
            Err(error) => eprintln!("{} chunk not muxed: {error}", kind_name(chunk.source)),
            Ok(_) => {}
        }
    }
}

fn write_wav_slot(
    writer: &mut Option<WavWriter>, path: &Option<PathBuf>, failed: &mut bool, chunk: &AudioChunk,
) -> Result<(), String> {
    if *failed {
        return Ok(());
    }
    if writer.is_none() {
        let Some(path) = path else { return Ok(()) };
        *writer = Some(WavWriter::create(path, chunk.sample_rate, chunk.channels, WavSampleFormat::Pcm16)
            .map_err(|error| error.to_string())?);
    }
    match writer.as_mut() {
        Some(writer) => writer.write_chunk(chunk).map_err(|error| error.to_string()),
        None => Ok(()),
    }
}

struct SharedOverlayPixels(Arc<RgbaLayer>);

impl AsRef<[u8]> for SharedOverlayPixels {
    fn as_ref(&self) -> &[u8] { self.0.pixels() }
}

fn shared_capture_layer(layer: Arc<RgbaLayer>) -> Result<recorder_capture::RgbaLayer, recorder_capture::FrameError> {
    recorder_capture::RgbaLayer::from_shared(
        FrameSize::new(layer.size().width(), layer.size().height()), Arc::new(SharedOverlayPixels(layer)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_capture_layer_reuses_the_interaction_pixel_buffer() {
        let size = Size::new(2, 2).unwrap();
        let layer = Arc::new(RgbaLayer::from_pixels(size, [1, 2, 3, 255].repeat(4)).unwrap());
        let expected = layer.pixels().as_ptr();
        let capture = shared_capture_layer(layer).unwrap();
        assert_eq!(capture.size(), FrameSize::new(2, 2));
        assert_eq!(capture.pixels().as_ptr(), expected);
    }

    #[test]
    fn invalid_png_buffers_are_rejected_without_starting_a_process() {
        assert!(encode_png(0, 1, &[]).is_err());
        assert!(encode_png(2, 2, &[0; 4]).is_err());
    }
}
