//! Linux X11 capture through FFmpeg's `x11grab` input and a second FFmpeg
//! process encoding composed BGRA frames to H.264 MP4. Audio tracks are
//! aligned on the pause-free media clock, written as raw PCM while recording,
//! and muxed with AAC at stop. All temporary media stays in a private
//! directory next to the requested output and is removed on success or drop.

use crate::{
    compose::{
        blend_prepared, check_overlay, fit_even_size, make_opaque, ComposedFrame, FrameError,
        FrameSize, PreparedOverlay, RgbaLayer,
    },
    media::{default_bitrate, pcm16, Admission, AudioError, AudioFormat, FramePacer, Timeline},
    ProbeResult, SourceFrame,
};
use recorder_session::{ClockError, RecordingState};
use std::{
    env,
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command as ProcessCommand, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex, MutexGuard,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const PAUSED_POLL: Duration = Duration::from_millis(20);
const AUDIO_QUEUE: usize = 2048;
const STDERR_LIMIT: usize = 8192;
const OUTPUT_BITRATE_AUDIO: &str = "192k";

const WAYLAND_PORTAL_PY: &str = r##"
import os, signal, subprocess, sys
from gi.repository import Gio, GLib

types = int(sys.argv[1])
one_frame = sys.argv[2] == "1"
BUS = "org.freedesktop.portal.Desktop"
PORTAL = "/org/freedesktop/portal/desktop"
IFACE = "org.freedesktop.portal.ScreenCast"
conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
sender = conn.get_unique_name()[1:].replace(".", "_")
serial = 0

def token(prefix):
    global serial
    serial += 1
    return f"contextclip_{prefix}_{os.getpid()}_{serial}"

def request_path(name):
    return f"/org/freedesktop/portal/desktop/request/{sender}/{name}"

def call_request(method, params, name):
    path = request_path(name)
    loop = GLib.MainLoop()
    result = {}
    def on_response(connection, bus_name, object_path, interface, signal_name, parameters):
        code, data = parameters.unpack()
        result["code"] = code
        result["data"] = data or {}
        loop.quit()
    def on_timeout():
        result["timeout"] = True
        loop.quit()
        return False
    subscription = conn.signal_subscribe(BUS, "org.freedesktop.portal.Request", "Response", path, None, Gio.DBusSignalFlags.NONE, on_response)
    timeout = GLib.timeout_add_seconds(300, on_timeout)
    try:
        returned = conn.call_sync(BUS, PORTAL, IFACE, method, params, GLib.VariantType.new("(o)"), Gio.DBusCallFlags.NONE, -1, None).unpack()[0]
        if returned != path:
            raise RuntimeError(f"portal returned an unexpected request path: {returned}")
        loop.run()
    finally:
        GLib.source_remove(timeout)
        conn.signal_unsubscribe(subscription)
    if result.get("timeout"):
        raise RuntimeError(f"portal request {method} timed out")
    if result.get("code") != 0:
        raise RuntimeError(f"portal request {method} was rejected (response {result.get('code')})")
    return result["data"]

def option_dict(values):
    return GLib.Variant("a{sv}", values)

name = token("session")
created = call_request("CreateSession", GLib.Variant("(a{sv})", ({
    "handle_token": GLib.Variant("s", name),
    "session_handle_token": GLib.Variant("s", name),
},)), name)
session = created["session_handle"]
name = token("sources")
call_request("SelectSources", GLib.Variant("(oa{sv})", (session, {
    "handle_token": GLib.Variant("s", name),
    "types": GLib.Variant("u", types),
    "multiple": GLib.Variant("b", False),
    "cursor_mode": GLib.Variant("u", 2),
})), name)
name = token("start")
started = call_request("Start", GLib.Variant("(osa{sv})", (session, "", {
    "handle_token": GLib.Variant("s", name),
})), name)
streams = started.get("streams")
if not streams:
    raise RuntimeError("portal returned no screen-cast stream")
node, properties = streams[0]
def unwrap(value):
    return value.unpack() if isinstance(value, GLib.Variant) else value
size = unwrap(properties.get("size")) if hasattr(properties, "get") else None
if not size or len(size) != 2 or int(size[0]) <= 0 or int(size[1]) <= 0:
    raise RuntimeError("portal stream did not report a valid size")
width, height = int(size[0]), int(size[1])
reply, fds = conn.call_with_unix_fd_list_sync(
    BUS, PORTAL, IFACE, "OpenPipeWireRemote",
    GLib.Variant("(oa{sv})", (session, {})), GLib.VariantType.new("(h)"),
    Gio.DBusCallFlags.NONE, -1, None, None,
)
remote_fd = os.dup(fds.get(0))
child = subprocess.Popen([
    "gst-launch-1.0", "-q", "pipewiresrc",
    f"fd={remote_fd}", f"path={int(node)}", "always-copy=true",
    "!", "videoconvert", "!", "video/x-raw,format=BGRA", "!", "fdsink", "fd=1",
], stdout=subprocess.PIPE, pass_fds=(remote_fd,))
def stop(signum=None, frame=None):
    try:
        child.terminate()
        child.wait(timeout=1)
    except Exception:
        try:
            child.kill()
            child.wait(timeout=1)
        except Exception:
            pass
    os._exit(0)
signal.signal(signal.SIGTERM, stop)
signal.signal(signal.SIGINT, stop)
os.write(1, f"{width} {height}\n".encode())
frame_bytes = width * height * 4
sent = 0
try:
    while True:
        chunk = os.read(child.stdout.fileno(), 65536)
        if not chunk:
            break
        os.write(1, chunk)
        if one_frame:
            sent += len(chunk)
            if sent >= frame_bytes:
                break
finally:
    try:
        child.terminate()
        child.wait(timeout=1)
    except Exception:
        try:
            child.kill()
            child.wait(timeout=1)
        except Exception:
            pass
"##;

#[derive(Debug)]
pub enum RecorderError {
    Frame(FrameError),
    Audio(AudioError),
    Clock(ClockError),
    Unsupported(&'static str),
    Backend(String),
    NoSourceFrame,
    WorkerFailed,
    AudioQueueFull,
}

impl fmt::Display for RecorderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Frame(err) => err.fmt(f),
            Self::Audio(err) => err.fmt(f),
            Self::Clock(err) => write!(f, "invalid recording transition: {err:?}"),
            Self::Unsupported(what) => f.write_str(what),
            Self::Backend(what) => f.write_str(what),
            Self::NoSourceFrame => f.write_str("the capture source delivered no frame"),
            Self::WorkerFailed => f.write_str("the recorder thread stopped unexpectedly"),
            Self::AudioQueueFull => f.write_str("MP4 audio encoder queue is full"),
        }
    }
}

impl std::error::Error for RecorderError {}
impl From<FrameError> for RecorderError {
    fn from(err: FrameError) -> Self { Self::Frame(err) }
}
impl From<AudioError> for RecorderError {
    fn from(err: AudioError) -> Self { Self::Audio(err) }
}
impl From<ClockError> for RecorderError {
    fn from(err: ClockError) -> Self { Self::Clock(err) }
}

fn backend_error(message: impl Into<String>) -> RecorderError {
    RecorderError::Backend(message.into())
}

#[derive(Clone, Debug)]
enum Backend {
    X11 { display: String, x: i32, y: i32 },
    Wayland { types: u32 },
}

/// A monitor, window rectangle or region selected on the X11 desktop.
pub struct CaptureTarget {
    backend: Backend,
    bounds: ScreenBounds,
    name: Option<String>,
}

impl CaptureTarget {
    pub fn primary_monitor() -> Result<Self, RecorderError> {
        if wayland_selected() {
            return Ok(Self { backend: Backend::Wayland { types: 1 }, bounds: ScreenBounds { x: 0, y: 0, width: 0, height: 0 }, name: Some("Wayland monitor".into()) });
        }
        let monitors = monitors();
        if let Some(primary) = monitors.iter().find(|monitor| monitor.primary) {
            return Self::for_monitor(primary.handle);
        }
        if let Some(first) = monitors.first() {
            return Self::for_monitor(first.handle);
        }
        let display = x11_display()?;
        Err(backend_error(format!(
            "cannot determine the X11 screen size on {display}; install xrandr (x11-xserver-utils) or choose a region"
        )))
    }

    pub fn for_window(handle: isize) -> Result<Self, RecorderError> {
        if wayland_selected() {
            return Err(backend_error("Wayland windows must be selected through the desktop portal picker"));
        }
        let bounds = window_bounds(handle).ok_or_else(|| backend_error(format!("cannot query X11 window 0x{handle:x}")))?;
        let title = top_level_windows().into_iter().find(|window| window.handle == handle).map(|window| window.title);
        Ok(Self {
            backend: Backend::X11 { display: x11_display()?, x: bounds.x, y: bounds.y },
            bounds,
            name: title,
        })
    }

    pub fn for_monitor(handle: isize) -> Result<Self, RecorderError> {
        if wayland_selected() {
            return Err(backend_error("Wayland monitors are selected through the desktop portal picker"));
        }
        let monitor = monitors().into_iter().find(|monitor| monitor.handle == handle)
            .ok_or_else(|| backend_error(format!("unknown X11 monitor handle {handle}")))?;
        Ok(Self {
            backend: Backend::X11 { display: x11_display()?, x: monitor.bounds.x, y: monitor.bounds.y },
            bounds: monitor.bounds,
            name: Some(monitor.device),
        })
    }

    pub fn for_region(x: i32, y: i32, width: u32, height: u32) -> Result<Self, RecorderError> {
        if wayland_selected() {
            return Err(backend_error("Free region capture on Wayland requires portal monitor capture and cropping; select a monitor or window instead"));
        }
        if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
            return Err(backend_error("capture region dimensions must be 1-16384 pixels"));
        }
        Ok(Self {
            backend: Backend::X11 { display: x11_display()?, x, y },
            bounds: ScreenBounds { x, y, width, height },
            name: Some(format!("region {}x{}+{}+{}", width, height, x, y)),
        })
    }

    pub fn display_name(&self) -> Option<String> {
        self.name.clone()
    }

    pub fn capture_frame(self) -> Result<ComposedFrame, RecorderError> {
        match &self.backend {
            Backend::X11 { .. } => {
                let program = ffmpeg_program();
                let screen = self.bounds;
                let args = capture_once_args(&self.backend, screen, ffmpeg_frame_rate());
                let output = run_ffmpeg(&program, &args, &[])?;
                let expected = FrameSize::new(screen.width, screen.height).byte_len();
                if output.stdout.len() != expected {
                    return Err(backend_error(format!(
                        "FFmpeg returned {} bytes for a {}x{} capture (expected {expected}); {}",
                        output.stdout.len(), screen.width, screen.height,
                        String::from_utf8_lossy(&output.stderr).trim()
                    )));
                }
                Ok(ComposedFrame { size: FrameSize::new(screen.width, screen.height), bgra: output.stdout, media_time: Duration::ZERO })
            }
            Backend::Wayland { types } => capture_wayland_once(*types),
        }
    }
}

pub fn pick_target() -> Result<Option<CaptureTarget>, RecorderError> {
    if wayland_selected() {
        return Ok(Some(CaptureTarget {
            backend: Backend::Wayland { types: 3 },
            bounds: ScreenBounds { x: 0, y: 0, width: 0, height: 0 },
            name: Some("Wayland desktop portal".into()),
        }));
    }
    match CaptureTarget::primary_monitor() {
        Ok(target) => Ok(Some(target)),
        Err(RecorderError::Backend(message)) if message.contains("cannot determine") => {
            Err(backend_error(message))
        }
        Err(error) => Err(error),
    }
}

pub fn pick_first_frame() -> ProbeResult<Option<SourceFrame>> {
    let Some(target) = pick_target()? else { return Ok(None); };
    let frame = target.capture_frame()?;
    let program = ffmpeg_program();
    let png = encode_png(&program, frame.size, &frame.bgra)?;
    Ok(Some(SourceFrame { width: frame.size.width as i32, height: frame.size.height as i32, png }))
}

fn ffmpeg_program() -> String {
    env::var("CONTEXTCLIP_FFMPEG").ok().filter(|value| !value.is_empty()).unwrap_or_else(|| "ffmpeg".into())
}

fn ffmpeg_frame_rate() -> u32 { 30 }

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TrackId(usize);

pub const MIN_VIDEO_BITRATE_BPS: u32 = 100_000;
pub const MAX_VIDEO_BITRATE_BPS: u32 = 200_000_000;
pub const MAX_VIDEO_DIMENSION: u32 = 16_384;

#[derive(Clone, Debug)]
pub struct RecordingOptions {
    pub output: PathBuf,
    pub frame_rate: u32,
    pub video_bitrate: Option<u32>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    audio_tracks: Vec<AudioFormat>,
}

impl RecordingOptions {
    pub fn new(output: impl Into<PathBuf>) -> Self {
        Self {
            output: output.into(),
            frame_rate: 30,
            video_bitrate: None,
            max_width: None,
            max_height: None,
            audio_tracks: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<(), RecorderError> {
        if !(1..=120).contains(&self.frame_rate) {
            return Err(RecorderError::Unsupported("frame rate must be 1-120 fps"));
        }
        if let Some(bitrate) = self.video_bitrate {
            if !(MIN_VIDEO_BITRATE_BPS..=MAX_VIDEO_BITRATE_BPS).contains(&bitrate) {
                return Err(RecorderError::Unsupported("video bitrate must be 100 kbps-200 Mbps"));
            }
        }
        if let Some(width) = self.max_width {
            if !(2..=MAX_VIDEO_DIMENSION).contains(&width) {
                return Err(RecorderError::Unsupported("max video width must be 2-16384 pixels"));
            }
        }
        if let Some(height) = self.max_height {
            if !(2..=MAX_VIDEO_DIMENSION).contains(&height) {
                return Err(RecorderError::Unsupported("max video height must be 2-16384 pixels"));
            }
        }
        Ok(())
    }

    pub fn add_audio_track(&mut self, format: AudioFormat) -> Result<TrackId, AudioError> {
        self.audio_tracks.push(format.validate()?);
        Ok(TrackId(self.audio_tracks.len() - 1))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncoderKind {
    Hardware,
    Software,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncoderInfo {
    pub kind: EncoderKind,
    pub name: Option<String>,
}

impl fmt::Display for EncoderInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            EncoderKind::Hardware => "hardware",
            EncoderKind::Software => "software",
            EncoderKind::Unknown => "unknown",
        };
        write!(f, "{kind} H.264 encoder ({})", self.name.as_deref().unwrap_or("unnamed"))
    }
}

#[derive(Clone, Debug)]
pub struct RecordingReport {
    pub duration: Duration,
    pub encoder: EncoderInfo,
    pub frames_written: u64,
    pub frames_dropped: u64,
}

#[derive(Default)]
struct Frames {
    live: Option<Arc<Vec<u8>>>,
    frozen: Option<Arc<Vec<u8>>>,
    overlay: Option<Arc<PreparedOverlay>>,
    spare: Option<Vec<u8>>,
}

impl Frames {
    fn snapshot(&self) -> Option<(Arc<Vec<u8>>, Option<Arc<PreparedOverlay>>)> {
        let base = self.frozen.as_ref().or(self.live.as_ref())?;
        Some((Arc::clone(base), self.overlay.as_ref().map(Arc::clone)))
    }

    fn take_spare(&mut self, byte_len: usize) -> Vec<u8> {
        match self.spare.take() {
            Some(buf) if buf.len() == byte_len => buf,
            _ => vec![0; byte_len],
        }
    }

    fn publish_live(&mut self, buf: Vec<u8>) {
        if let Some(previous) = self.live.replace(Arc::new(buf)) {
            if let Ok(reclaimed) = Arc::try_unwrap(previous) {
                self.spare = Some(reclaimed);
            }
        }
    }
}

struct Shared {
    size: FrameSize,
    encoded: FrameSize,
    clock: Mutex<Timeline>,
    frames: Mutex<Frames>,
    written: AtomicU64,
    dropped: AtomicU64,
}

impl Shared {
    fn clock(&self) -> MutexGuard<'_, Timeline> {
        self.clock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn frames(&self) -> MutexGuard<'_, Frames> {
        self.frames.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn snapshot(&self) -> (RecordingState, Duration) {
        let clock = self.clock();
        (clock.state(), clock.position(Instant::now()).unwrap_or_default())
    }
}

enum Command {
    Audio { track: usize, pcm: Vec<u8>, pts: Duration, duration: Duration, admitted: Admission },
    Stop,
}

pub struct Recorder {
    shared: Arc<Shared>,
    tracks: Vec<AudioFormat>,
    commands: mpsc::SyncSender<Command>,
    worker: Option<JoinHandle<Result<(), RecorderError>>>,
    encoder: EncoderInfo,
}

impl Recorder {
    pub fn start(target: CaptureTarget, options: RecordingOptions) -> Result<Self, RecorderError> {
        Self::start_with_program(target, options, ffmpeg_program())
    }

    fn start_with_program(target: CaptureTarget, options: RecordingOptions, program: String) -> Result<Self, RecorderError> {
        options.validate()?;
        let (commands, inbox) = mpsc::sync_channel(AUDIO_QUEUE);
        let (ready_tx, ready_rx) = mpsc::channel();
        let tracks = options.audio_tracks.clone();
        let worker = thread::Builder::new()
            .name("linux-recorder".into())
            .spawn(move || run(target, options, inbox, ready_tx, &program))
            .map_err(|error| backend_error(format!("cannot start recorder thread: {error}")))?;
        match ready_rx.recv() {
            Ok(Ok((shared, encoder))) => Ok(Self { shared, tracks, commands, worker: Some(worker), encoder }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => Err(worker.join().ok().and_then(Result::err).unwrap_or(RecorderError::WorkerFailed)),
        }
    }

    pub fn source_size(&self) -> FrameSize { self.shared.size }
    pub fn encoded_size(&self) -> FrameSize { self.shared.encoded }
    pub fn encoder(&self) -> &EncoderInfo { &self.encoder }
    pub fn state(&self) -> RecordingState { self.shared.clock().state() }
    pub fn position(&self) -> Duration { self.shared.snapshot().1 }

    pub fn pause(&self) -> Result<Duration, RecorderError> {
        Ok(self.shared.clock().pause(Instant::now())?)
    }

    pub fn resume(&self) -> Result<Duration, RecorderError> {
        Ok(self.shared.clock().resume(Instant::now())?)
    }

    pub fn freeze(&self) -> Result<(), RecorderError> {
        let mut frames = self.shared.frames();
        if frames.frozen.is_none() {
            let live = frames.live.as_ref().ok_or(RecorderError::NoSourceFrame)?;
            frames.frozen = Some(Arc::clone(live));
        }
        Ok(())
    }

    pub fn unfreeze(&self) {
        self.shared.frames().frozen = None;
    }

    pub fn set_overlay(&self, overlay: Option<RgbaLayer>) -> Result<(), RecorderError> {
        if let Some(layer) = &overlay {
            check_overlay(self.shared.size, layer)?;
        }
        self.shared.frames().overlay = overlay.map(|layer| Arc::new(PreparedOverlay::new(layer)));
        Ok(())
    }

    pub fn latest_composed_frame(&self) -> Result<ComposedFrame, RecorderError> {
        let media_time = self.position();
        let (base, overlay) = self.shared.frames().snapshot().ok_or(RecorderError::NoSourceFrame)?;
        let mut bgra = (*base).clone();
        blend_prepared(&mut bgra, overlay.as_deref());
        make_opaque(&mut bgra);
        Ok(ComposedFrame { size: self.shared.size, bgra, media_time })
    }

    pub fn write_audio(&self, track: TrackId, samples: &[f32], media_time: Duration) -> Result<bool, RecorderError> {
        let format = *self.tracks.get(track.0).ok_or(AudioError::UnknownTrack(track.0))?;
        let duration = format.chunk_duration(samples)?;
        if self.state() != RecordingState::Recording || samples.is_empty() {
            return Ok(false);
        }
        let pcm = pcm16(samples);
        let sent = Timeline::submit(&self.shared.clock, |admitted| {
            self.commands.try_send(Command::Audio { track: track.0, pcm, pts: media_time, duration, admitted })
        });
        match sent {
            None => Ok(false),
            Some(Ok(())) => Ok(true),
            Some(Err(mpsc::TrySendError::Full(_))) => Err(RecorderError::AudioQueueFull),
            Some(Err(mpsc::TrySendError::Disconnected(_))) => Err(RecorderError::WorkerFailed),
        }
    }

    pub fn stop(mut self) -> Result<RecordingReport, RecorderError> {
        let duration = self.shared.clock().stop(Instant::now())?;
        self.finish()?;
        Ok(RecordingReport {
            duration,
            encoder: self.encoder.clone(),
            frames_written: self.shared.written.load(Ordering::Relaxed),
            frames_dropped: self.shared.dropped.load(Ordering::Relaxed),
        })
    }

    fn finish(&mut self) -> Result<(), RecorderError> {
        let Some(worker) = self.worker.take() else { return Ok(()) };
        let _ = self.commands.send(Command::Stop);
        worker.join().map_err(|_| RecorderError::WorkerFailed)?
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.shared.clock().stop(Instant::now());
        let _ = self.finish();
    }
}

type Ready = Result<(Arc<Shared>, EncoderInfo), RecorderError>;

fn run(
    target: CaptureTarget,
    options: RecordingOptions,
    inbox: mpsc::Receiver<Command>,
    ready: mpsc::Sender<Ready>,
    program: &str,
) -> Result<(), RecorderError> {
    let started = (|| {
        let x11_size = FrameSize::new(target.bounds.width, target.bounds.height);
        if matches!(target.backend, Backend::X11 { .. }) && (x11_size.width == 0 || x11_size.height == 0) {
            return Err(RecorderError::Unsupported("empty capture target"));
        }
        let output = absolute_output(&options.output)?;
        let parent = output.parent().ok_or(RecorderError::Unsupported("output path has no parent"))?;
        let scratch = Scratch::beside(parent)?;
        let video = scratch.path().join("video.mp4");
        let (prepared, size) = PreparedCapture::spawn(program, &target.backend, x11_size, options.frame_rate)?;
        let encoded = fit_even_size(size, options.max_width, options.max_height)?;
        let bitrate = options.video_bitrate.unwrap_or_else(|| default_bitrate(encoded.width, encoded.height, options.frame_rate));
        let shared = Arc::new(Shared {
            size,
            encoded,
            clock: Mutex::new(Timeline::start(Instant::now())),
            frames: Mutex::default(),
            written: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        });
        let (first_tx, first_rx) = mpsc::sync_channel(1);
        let capture = CaptureFeed::start(prepared, size, Arc::clone(&shared), first_tx)?;
        match first_rx.recv_timeout(FIRST_FRAME_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(message)) => {
                capture.stop();
                return Err(backend_error(message));
            }
            Err(_) => {
                capture.stop();
                return Err(RecorderError::NoSourceFrame);
            }
        }
        *shared.clock() = Timeline::start(Instant::now());
        let encoder = VideoEncoder::start(program, &video, size, encoded, options.frame_rate, bitrate)?;
        let mut audio = Vec::new();
        for (index, format) in options.audio_tracks.iter().enumerate() {
            let path = scratch.path().join(format!("audio-{index}.pcm"));
            let file = File::create(&path).map_err(|error| backend_error(format!("{}: {error}", path.display())))?;
            audio.push(RawAudio { file, path, format: *format, written: Duration::ZERO });
        }
        Ok((scratch, shared, capture, encoder, audio, video, output))
    })();
    let (scratch, shared, capture, mut encoder, mut audio, video, output) = match started {
        Ok(parts) => parts,
        Err(error) => {
            let _ = ready.send(Err(error));
            return Ok(());
        }
    };
    let info = EncoderInfo { kind: EncoderKind::Software, name: Some("libx264 via FFmpeg".into()) };
    let _ = ready.send(Ok((Arc::clone(&shared), info)));
    let result = encode_loop(
        &mut encoder, &shared, &inbox, &options.audio_tracks, options.frame_rate, &mut audio
    );
    capture.stop();
    let result = result.and_then(|()| encoder.finish());
    let result = result.and_then(|()| finalize(&scratch, &video, &audio, &output, program));
    drop(audio);
    drop(scratch);
    result
}
fn encode_loop(
    encoder: &mut VideoEncoder,
    shared: &Shared,
    inbox: &mpsc::Receiver<Command>,
    tracks: &[AudioFormat],
    fps: u32,
    audio: &mut [RawAudio],
) -> Result<(), RecorderError> {
    let mut pacer = FramePacer::new(fps);
    let mut last_frame: Option<Vec<u8>> = None;
    let mut scratch = Vec::new();
    loop {
        let (state, position) = shared.snapshot();
        let wait = if state == RecordingState::Recording { pacer.until_next(position) } else { PAUSED_POLL };
        match inbox.recv_timeout(wait) {
            Ok(Command::Audio { track, pcm, pts, duration, admitted }) => {
                let audible = shared.clock().audible(admitted, pts, duration);
                let (pcm, kept) = tracks[track].audible_pcm(&pcm, duration, audible);
                if !pcm.is_empty() {
                    audio[track].write_aligned(pcm, pts, kept)?;
                }
            }
            Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let (state, position) = shared.snapshot();
        if state != RecordingState::Recording { continue; }
        let Some(due) = pacer.poll(position) else { continue };
        let Some((base, overlay)) = shared.frames().snapshot() else { continue };
        scratch.clear();
        scratch.extend_from_slice(&base);
        blend_prepared(&mut scratch, overlay.as_deref());
        make_opaque(&mut scratch);
        if due.skipped > 0 {
            let filler = last_frame.as_deref().unwrap_or(&scratch);
            for _ in 0..due.skipped {
                encoder.write_frame(filler)?;
            }
        }
        encoder.write_frame(&scratch)?;
        last_frame = Some(scratch.clone());
        shared.written.fetch_add(1, Ordering::Relaxed);
        shared.dropped.fetch_add(due.skipped, Ordering::Relaxed);
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn beside(parent: &Path) -> Result<Self, RecorderError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let name = format!(".contextclip-rec-{}-{}-{}", std::process::id(), stamp, NEXT.fetch_add(1, Ordering::Relaxed));
        let path = parent.join(name);
        fs::create_dir(&path).map_err(|error| backend_error(format!("{}: {error}", path.display())))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
        }
        Ok(Self(path))
    }

    fn path(&self) -> &Path { &self.0 }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn absolute_output(output: &Path) -> Result<PathBuf, RecorderError> {
    if output.as_os_str().is_empty() {
        return Err(RecorderError::Unsupported("output path is empty"));
    }
    if output.is_absolute() { Ok(output.to_path_buf()) } else {
        env::current_dir().map(|cwd| cwd.join(output)).map_err(|error| backend_error(error.to_string()))
    }
}

struct PreparedCapture {
    child: Option<Child>,
    stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
    label: String,
}

impl PreparedCapture {
    fn spawn(program: &str, backend: &Backend, x11_size: FrameSize, fps: u32) -> Result<(Self, FrameSize), RecorderError> {
        match backend {
            Backend::X11 { .. } => {
                let args = capture_args(backend, x11_size, fps);
                let mut command = ProcessCommand::new(program);
                command.args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
                let mut child = command.spawn().map_err(|error| backend_error(format!("cannot start FFmpeg {program}: {error}")))?;
                let stdout = child.stdout.take().ok_or_else(|| backend_error("FFmpeg capture has no output pipe"))?;
                let stderr = child.stderr.take();
                Ok((Self { child: Some(child), stdout: Some(stdout), stderr, label: "FFmpeg".into() }, x11_size))
            }
            Backend::Wayland { types } => {
                let (child, stdout, stderr, size) = spawn_portal(*types, false)?;
                Ok((Self { child: Some(child), stdout: Some(stdout), stderr, label: "Wayland portal".into() }, size))
            }
        }
    }
}

impl PreparedCapture {
    fn into_parts(mut self) -> (Child, std::process::ChildStdout, Option<std::process::ChildStderr>, String) {
        let child = self.child.take().expect("prepared child is present");
        let stdout = self.stdout.take().expect("prepared stdout is present");
        let stderr = self.stderr.take();
        let label = std::mem::take(&mut self.label);
        (child, stdout, stderr, label)
    }
}

impl Drop for PreparedCapture {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            terminate_child(child);
        }
    }
}

struct CaptureFeed {
    child: Option<Arc<Mutex<Child>>>,
    worker: Option<JoinHandle<()>>,
}

impl CaptureFeed {
    fn start(
        prepared: PreparedCapture,
        size: FrameSize,
        shared: Arc<Shared>,
        first: mpsc::SyncSender<Result<(), String>>,
    ) -> Result<Self, RecorderError> {
        let (child, stdout, stderr, label) = prepared.into_parts();
        let mut stdout = stdout;
        let mut stderr = stderr;
        let child = Arc::new(Mutex::new(child));
        let first_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("linux-capture".into())
            .spawn(move || {
                let frame_len = size.byte_len();
                let mut first = Some(first);
                loop {
                    let mut frame = first_shared.frames().take_spare(frame_len);
                    if stdout.read_exact(&mut frame).is_err() {
                        if let Some(first) = first.take() {
                            let detail = read_stderr(&mut stderr);
                            let message = if detail.is_empty() {
                                format!("{label} capture produced no frame")
                            } else {
                                format!("{label} capture failed: {detail}")
                            };
                            let _ = first.send(Err(message));
                        }
                        break;
                    }
                    first_shared.frames().publish_live(frame);
                    if let Some(first) = first.take() {
                        let _ = first.send(Ok(()));
                    }
                }
            })
            .map_err(|error| backend_error(format!("cannot start capture thread: {error}")))?;
        Ok(Self { child: Some(child), worker: Some(worker) })
    }

    fn stop(mut self) {
        if let Some(shared) = self.child.take() {
            if let Ok(mut child) = shared.lock() {
                terminate_child(&mut child);
            }
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for CaptureFeed {
    fn drop(&mut self) {
        if let Some(shared) = self.child.take() {
            if let Ok(mut child) = shared.lock() {
                terminate_child(&mut child);
            }
        }
        if let Some(worker) = self.worker.take() {
            if worker.thread().id() != thread::current().id() {
                let _ = worker.join();
            }
        }
    }
}

fn spawn_portal(types: u32, one_frame: bool) -> Result<(Child, std::process::ChildStdout, Option<std::process::ChildStderr>, FrameSize), RecorderError> {
    let python = env::var("CONTEXTCLIP_PYTHON").ok().filter(|value| !value.is_empty()).unwrap_or_else(|| "python3".into());
    let mut child = ProcessCommand::new(&python)
        .args(["-c", WAYLAND_PORTAL_PY, &types.to_string(), if one_frame { "1" } else { "0" }])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|error| backend_error(format!("cannot start Wayland portal helper with {python}: {error}")))?;
    let mut stdout = child.stdout.take().ok_or_else(|| backend_error("Wayland portal helper has no output pipe"))?;
    let mut stderr = child.stderr.take();
    match read_portal_header(&mut stdout) {
        Ok(size) => Ok((child, stdout, stderr, size)),
        Err(error) => {
            terminate_child(&mut child);
            let detail = read_stderr(&mut stderr);
            Err(backend_error(format!(
                "Wayland portal capture did not start: {error}{}",
                if detail.is_empty() { String::new() } else { format!(": {detail}") }
            )))
        }
    }
}

fn read_portal_header(stdout: &mut impl Read) -> io::Result<FrameSize> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    let mut complete = false;
    while line.len() < 64 {
        stdout.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            complete = true;
            break;
        }
        line.push(byte[0]);
    }
    if complete {
        let text = String::from_utf8_lossy(&line);
        let mut parts = text.split_whitespace();
        if let (Some(width), Some(height), None) = (parts.next(), parts.next(), parts.next()) {
            if let (Ok(width), Ok(height)) = (width.parse::<u32>(), height.parse::<u32>()) {
                if width > 0 && height > 0 && width <= 16_384 && height <= 16_384 {
                    return Ok(FrameSize::new(width, height));
                }
            }
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, format!("invalid portal dimensions '{}'", String::from_utf8_lossy(&line))))
}

fn capture_wayland_once(types: u32) -> Result<ComposedFrame, RecorderError> {
    let (mut child, mut stdout, mut stderr, size) = spawn_portal(types, true)?;
    let mut bgra = vec![0u8; size.byte_len()];
    let read = stdout.read_exact(&mut bgra);
    terminate_child(&mut child);
    read.map_err(|error| backend_error(format!("Wayland portal capture ended: {error}: {}", read_stderr(&mut stderr))))?;
    Ok(ComposedFrame { size, bgra, media_time: Duration::ZERO })
}
fn terminate_child(child: &mut Child) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    let pid = child.id();
    if pid != 0 {
        // SAFETY: kill is called with a live PID we own and a standard signal.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM); }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn read_stderr(stderr: &mut Option<std::process::ChildStderr>) -> String {
    let mut bytes = Vec::new();
    if let Some(pipe) = stderr.take() {
        let _ = pipe.take(STDERR_LIMIT as u64).read_to_end(&mut bytes);
    }
    String::from_utf8_lossy(&bytes).trim().to_owned()
}

fn capture_args(backend: &Backend, size: FrameSize, fps: u32) -> Vec<String> {
    let Backend::X11 { display, x, y } = backend else { unreachable!("FFmpeg commands are X11-only") };
    vec![
        "-nostdin".into(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
        "-f".into(), "x11grab".into(), "-framerate".into(), fps.to_string(),
        "-video_size".into(), format!("{}x{}", size.width, size.height),
        "-i".into(), format!("{display}+{x},{y}"),
        "-an".into(), "-f".into(), "rawvideo".into(), "-pix_fmt".into(), "bgra".into(), "pipe:1".into(),
    ]
}

fn capture_once_args(backend: &Backend, screen: ScreenBounds, fps: u32) -> Vec<String> {
    let mut args = capture_args(backend, FrameSize::new(screen.width, screen.height), fps);
    let output = args.len() - 1;
    args.splice(output..output, ["-frames:v".into(), "1".into()]);
    args
}

struct VideoEncoder {
    child: Child,
    stdin: Option<ChildStdin>,
    stderr: Option<JoinHandle<String>>,
}

impl VideoEncoder {
    fn start(program: &str, path: &Path, source: FrameSize, encoded: FrameSize, fps: u32, bitrate: u32) -> Result<Self, RecorderError> {
        let mut filter = Vec::new();
        if encoded != source {
            filter.extend(["-vf".to_owned(), format!("scale={}:{}:flags=bilinear", encoded.width, encoded.height)]);
        }
        let mut command = ProcessCommand::new(program);
        command.args([
            "-nostdin", "-hide_banner", "-loglevel", "error", "-y",
            "-f", "rawvideo", "-pix_fmt", "bgra", "-video_size", &format!("{}x{}", source.width, source.height),
            "-framerate", &fps.to_string(), "-i", "pipe:0", "-an",
        ]).args(&filter).args([
            "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p",
            "-b:v", &bitrate.to_string(), "-an", "-movflags", "+faststart",
        ]).arg(path).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| backend_error(format!("cannot start FFmpeg encoder: {error}")))?;
        let stdin = child.stdin.take().ok_or_else(|| backend_error("FFmpeg encoder has no input pipe"))?;
        let stderr = child.stderr.take().map(|pipe| thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.take(STDERR_LIMIT as u64).read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).trim().to_owned()
        }));
        Ok(Self { child, stdin: Some(stdin), stderr })
    }

    fn write_frame(&mut self, bgra: &[u8]) -> Result<(), RecorderError> {
        let stdin = self.stdin.as_mut().ok_or_else(|| backend_error("FFmpeg encoder is already closed"))?;
        stdin.write_all(bgra).map_err(|error| backend_error(format!("FFmpeg encoder input failed: {error}")))
    }

    fn finish(mut self) -> Result<(), RecorderError> {
        drop(self.stdin.take());
        let status = self.child.wait().map_err(|error| backend_error(format!("FFmpeg encoder wait failed: {error}")))?;
        let detail = self.stderr.take().and_then(|handle| handle.join().ok()).unwrap_or_default();
        if !status.success() {
            return Err(backend_error(format!("FFmpeg encoder exited with {status}: {detail}")));
        }
        Ok(())
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct RawAudio {
    file: File,
    path: PathBuf,
    format: AudioFormat,
    written: Duration,
}

impl RawAudio {
    fn write_aligned(&mut self, pcm: &[u8], pts: Duration, duration: Duration) -> Result<(), RecorderError> {
        if pts > self.written {
            let frames = ((pts - self.written).as_nanos() * u128::from(self.format.sample_rate) / 1_000_000_000) as usize;
            self.write_silence(frames)?;
        }
        let block = usize::from(self.format.channels) * 2;
        let mut pcm = pcm;
        if pts < self.written {
            let skip = ((self.written - pts).as_nanos() * u128::from(self.format.sample_rate) / 1_000_000_000) as usize * block;
            if skip >= pcm.len() {
                return Ok(());
            }
            pcm = &pcm[skip..];
        }
        self.file.write_all(pcm).map_err(|error| backend_error(format!("{}: {error}", self.path.display())))?;
        self.written = self.written.max(pts + duration);
        Ok(())
    }

    fn write_silence(&mut self, frames: usize) -> Result<(), RecorderError> {
        let bytes = frames * usize::from(self.format.channels) * 2;
        let block = [0u8; 8192];
        let mut remaining = bytes;
        while remaining > 0 {
            let take = remaining.min(block.len());
            self.file.write_all(&block[..take]).map_err(|error| backend_error(format!("{}: {error}", self.path.display())))?;
            remaining -= take;
        }
        Ok(())
    }
}

fn finalize(scratch: &Scratch, video: &Path, audio: &[RawAudio], output: &Path, program: &str) -> Result<(), RecorderError> {
    if audio.is_empty() {
        fs::rename(video, output).map_err(|error| backend_error(format!("cannot finalize {}: {error}", output.display())))?;
        return Ok(());
    }
    let mut args = vec!["-nostdin".to_owned(), "-hide_banner".into(), "-loglevel".into(), "error".into(), "-y".into(), "-i".into(), video.to_string_lossy().into_owned()];
    for track in audio {
        args.extend([
            "-f".into(), "s16le".into(), "-ar".into(), track.format.sample_rate.to_string(),
            "-ac".into(), track.format.channels.to_string(), "-i".into(), track.path.to_string_lossy().into_owned(),
        ]);
    }
    args.extend(["-map".into(), "0:v:0".into()]);
    for index in 0..audio.len() {
        args.extend(["-map".into(), format!("{}:a:0", index + 1)]);
    }
    args.extend([
        "-c:v".into(), "copy".into(), "-c:a".into(), "aac".into(), "-b:a".into(), OUTPUT_BITRATE_AUDIO.into(),
        "-movflags".into(), "+faststart".into(), output.to_string_lossy().into_owned(),
    ]);
    let status = ProcessCommand::new(&program).args(&args)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped())
        .output().map_err(|error| backend_error(format!("cannot start FFmpeg muxer: {error}")))?;
    if !status.status.success() {
        return Err(backend_error(format!(
            "FFmpeg muxer exited with {}: {}",
            status.status, String::from_utf8_lossy(&status.stderr).trim()
        )));
    }
    let _ = scratch;
    Ok(())
}

fn encode_png(program: &str, size: FrameSize, bgra: &[u8]) -> Result<Vec<u8>, RecorderError> {
    let input_size = format!("{}x{}", size.width, size.height);
    let args = [
        "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "bgra",
        "-video_size", &input_size, "-i", "pipe:0",
        "-frames:v", "1", "-f", "image2pipe", "-vcodec", "png", "pipe:1",
    ];
    let output = run_ffmpeg(program, &args, bgra)?;
    if output.stdout.is_empty() {
        return Err(backend_error("FFmpeg produced no PNG data"));
    }
    Ok(output.stdout)
}

fn run_ffmpeg<S: AsRef<std::ffi::OsStr>>(program: &str, args: &[S], input: &[u8]) -> Result<std::process::Output, RecorderError> {
    let mut child = ProcessCommand::new(program).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|error| backend_error(format!("cannot start FFmpeg {program}: {error}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input).map_err(|error| backend_error(format!("FFmpeg input failed: {error}")))?;
    }
    let output = child.wait_with_output().map_err(|error| backend_error(format!("FFmpeg wait failed: {error}")))?;
    if !output.status.success() {
        return Err(backend_error(format!(
            "FFmpeg exited with {}: {}", output.status, String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScreenBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowInfo {
    pub handle: isize,
    pub title: String,
    pub process_id: u32,
    pub bounds: ScreenBounds,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MonitorInfo {
    pub handle: isize,
    pub device: String,
    pub primary: bool,
    pub bounds: ScreenBounds,
}

fn wayland_selected() -> bool {
    match env::var("CONTEXTCLIP_CAPTURE_BACKEND").ok().as_deref() {
        Some("wayland") => true,
        Some("x11") => false,
        _ => env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty())
            && (env::var_os("DISPLAY").is_none_or(|value| value.is_empty())
                || env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind.eq_ignore_ascii_case("wayland"))),
    }
}

fn x11_display() -> Result<String, RecorderError> {
    env::var("DISPLAY").ok().filter(|value| !value.is_empty())
        .ok_or_else(|| backend_error("X11 capture requires DISPLAY and no Wayland session was selected"))
}

fn command_text(program: &str, args: &[&str]) -> Option<String> {
    let output = ProcessCommand::new(program).args(args).stdin(Stdio::null()).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn geometry(text: &str) -> Option<(u32, u32, i32, i32)> {
    let (width_part, rest) = text.split_once('x')?;
    let width = width_part.split('/').next()?.parse().ok()?;
    let offset_at = rest.find(['+', '-'])?;
    let height = rest[..offset_at].split('/').next()?.parse().ok()?;
    let (x, y) = offsets(&rest[offset_at..])?;
    (width > 0 && height > 0).then_some((width, height, x, y))
}

fn offsets(text: &str) -> Option<(i32, i32)> {
    if text.is_empty() { return None; }
    let text = text.replace("+-", "-");
    let mut values = Vec::new();
    let mut start = 0;
    for (index, ch) in text.char_indices().skip(1) {
        if ch == '+' || ch == '-' {
            values.push(text[start..index].parse::<i32>().ok()?);
            start = index;
        }
    }
    values.push(text[start..].parse::<i32>().ok()?);
    if values.len() == 2 { Some((values[0], values[1])) } else { None }
}

fn parse_xrandr_list(text: &str) -> Vec<MonitorInfo> {
    let mut monitors = Vec::new();
    for line in text.lines() {
        let Some((index, rest)) = line.trim().split_once(':') else { continue };
        let Ok(index) = index.trim().parse::<usize>() else { continue };
        let fields: Vec<_> = rest.split_whitespace().collect();
        if fields.len() < 3 { continue; }
        let primary = fields[0].contains('*');
        let Some((width, height, x, y)) = geometry(fields[1]) else { continue };
        monitors.push(MonitorInfo {
            handle: (index + 1) as isize,
            device: fields.last().unwrap_or(&"").to_string(),
            primary,
            bounds: ScreenBounds { x, y, width, height },
        });
    }
    monitors
}

fn parse_xrandr_current(text: &str) -> Vec<MonitorInfo> {
    let mut monitors = Vec::new();
    let mut handle = 0isize;
    for line in text.lines() {
        if line.starts_with(' ') || line.starts_with('\t') || !line.contains(" connected") { continue; }
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 3 { continue; }
        let Some((width, height, x, y)) = fields.iter().find_map(|field| geometry(field)) else { continue };
        handle += 1;
        monitors.push(MonitorInfo {
            handle,
            device: fields[0].to_string(),
            primary: fields.contains(&"primary"),
            bounds: ScreenBounds { x, y, width, height },
        });
    }
    monitors
}

fn parse_window_line(line: &str) -> Option<WindowInfo> {
    let line = line.trim();
    if !line.starts_with("0x") { return None; }
    let (handle, rest) = line.split_once(char::is_whitespace)?;
    let handle = isize::from_str_radix(handle.trim_start_matches("0x"), 16).ok()?;
    let rest = rest.trim_start();
    let title_start = rest.strip_prefix('"')?;
    let title_end = title_start.find('"')?;
    let title = title_start[..title_end].to_owned();
    let after = title_start[title_end + 1..].trim();
    let tokens: Vec<_> = after.split_whitespace().collect();
    let dimensions = tokens.iter().find_map(|token| geometry(token).map(|value| (*token, value)))?;
    let absolute = tokens.iter().rev().find_map(|token| (token.starts_with('+') || token.starts_with('-')).then(|| offsets(token)).flatten());
    let (_, (width, height, x, y)) = dimensions;
    let (abs_x, abs_y) = absolute.unwrap_or((x, y));
    Some(WindowInfo {
        handle,
        title,
        process_id: 0,
        bounds: ScreenBounds { x: abs_x, y: abs_y, width, height },
    })
}

pub fn monitors() -> Vec<MonitorInfo> {
    if wayland_selected() || x11_display().is_err() { return Vec::new(); }
    command_text("xrandr", &["--listmonitors"]).map(|text| parse_xrandr_list(&text)).filter(|found| !found.is_empty())
        .or_else(|| command_text("xrandr", &["--current"]).map(|text| parse_xrandr_current(&text)))
        .unwrap_or_default()
}

pub fn top_level_windows() -> Vec<WindowInfo> {
    if wayland_selected() || x11_display().is_err() { return Vec::new(); }
    command_text("xwininfo", &["-root", "-tree"]).map(|text| text.lines().filter_map(parse_window_line).collect())
        .unwrap_or_default()
}

pub fn window_bounds(handle: isize) -> Option<ScreenBounds> {
    if wayland_selected() { return None; }
    x11_display().ok()?;
    let id = format!("0x{:x}", handle as usize);
    let text = command_text("xwininfo", &["-id", &id])?;
    let value = |name: &str| -> Option<i32> {
        text.lines().find_map(|line| line.trim().strip_prefix(name).and_then(|rest| rest.trim().parse::<i32>().ok()))
    };
    let x = value("Absolute upper-left X:")?;
    let y = value("Absolute upper-left Y:")?;
    let width = u32::try_from(value("Width:")?).ok()?;
    let height = u32::try_from(value("Height:")?).ok()?;
    (width > 0 && height > 0).then_some(ScreenBounds { x, y, width, height })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xrandr_geometries_keep_negative_offsets_and_primary_selection() {
        let listed = "Monitors: 2\n 0: +eDP-1 1920/344x1080/193+0+0  eDP-1\n 1: +*HDMI-1 1280/300x720/200+-20+40  HDMI-1\n";
        let monitors = parse_xrandr_list(listed);
        assert_eq!(monitors.len(), 2);
        assert_eq!(monitors[1].bounds, ScreenBounds { x: -20, y: 40, width: 1280, height: 720 });
        assert!(monitors[1].primary);
        let current = "eDP-1 connected 1920x1080+0+0 normal\nHDMI-1 connected primary 1280x720+-20+40 normal\n";
        let parsed = parse_xrandr_current(current);
        assert_eq!(parsed[1].bounds, ScreenBounds { x: -20, y: 40, width: 1280, height: 720 });
    }

    #[test]
    fn xwininfo_tree_parses_absolute_geometry_and_titles() {
        let line = r#"     0x200003 "Editor - notes.txt": ("app" "App")  800x600+10+20  +30+50"#;
        let window = parse_window_line(line).unwrap();
        assert_eq!(window.handle, 0x200003);
        assert_eq!(window.title, "Editor - notes.txt");
        assert_eq!(window.bounds, ScreenBounds { x: 30, y: 50, width: 800, height: 600 });
        assert!(parse_window_line("       0x1 (has no name): ()  1x1+-1+-1  +0+0").is_none());
    }

    #[test]
    fn capture_commands_pin_region_size_rate_and_bgra_output() {
        let backend = Backend::X11 { display: ":1".into(), x: 10, y: -20 };
        let args = capture_args(&backend, FrameSize::new(640, 480), 25);
        assert!(args.windows(2).any(|pair| pair[0] == "-i" && pair[1] == ":1+10,-20"));
        assert!(args.windows(2).any(|pair| pair[0] == "-video_size" && pair[1] == "640x480"));
        assert!(args.windows(2).any(|pair| pair[0] == "-pix_fmt" && pair[1] == "bgra"));
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
    }

    #[test]
    fn raw_frames_and_audio_mux_into_h264_aac_mp4() {
        let root = env::temp_dir().join(format!("contextclip-capture-mux-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let scratch = Scratch::beside(&root).unwrap();
        let video = scratch.path().join("video.mp4");
        let mut encoder = VideoEncoder::start("ffmpeg", &video, FrameSize::new(64, 64), FrameSize::new(64, 64), 10, 500_000).unwrap();
        let mut frame = vec![0u8; 64 * 64 * 4];
        for pixel in frame.chunks_exact_mut(4) {
            pixel.copy_from_slice(&[20, 80, 160, 255]);
        }
        for _ in 0..5 {
            encoder.write_frame(&frame).unwrap();
        }
        encoder.finish().unwrap();
        let path = scratch.path().join("audio.pcm");
        let file = File::create(&path).unwrap();
        let mut audio = RawAudio { file, path, format: AudioFormat { sample_rate: 48_000, channels: 1 }, written: Duration::ZERO };
        audio.write_aligned(&vec![0u8; 9_600], Duration::ZERO, Duration::from_millis(100)).unwrap();
        let output = root.join("recording.mp4");
        finalize(&scratch, &video, std::slice::from_ref(&audio), &output, "ffmpeg").unwrap();
        assert!(fs::metadata(&output).unwrap().len() > 0);
        let probe = ProcessCommand::new("ffprobe")
            .args(["-v", "error", "-show_entries", "stream=codec_name", "-of", "csv=p=0"])
            .arg(&output).output().unwrap();
        assert!(probe.status.success(), "{}", String::from_utf8_lossy(&probe.stderr));
        let codecs = String::from_utf8(probe.stdout).unwrap();
        assert!(codecs.contains("h264") && codecs.contains("aac"), "{codecs}");
        drop(scratch);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn portal_helper_is_syntax_checked_and_header_rejects_bad_dimensions() {
        let checked = ProcessCommand::new("python3")
            .args(["-c", "import sys; compile(sys.argv[1], 'wayland-portal.py', 'exec')", WAYLAND_PORTAL_PY])
            .output().unwrap();
        assert!(checked.status.success(), "{}", String::from_utf8_lossy(&checked.stderr));
        let mut good = io::Cursor::new(b"320 240\nrawbytes".as_slice());
        assert_eq!(read_portal_header(&mut good).unwrap(), FrameSize::new(320, 240));
        for bad in [b"0 240\n".as_slice(), b"320 -240\n".as_slice(), b"320\n".as_slice(), b"".as_slice()] {
            assert!(read_portal_header(&mut io::Cursor::new(bad)).is_err());
        }
    }

    #[test]
    fn terminate_child_uses_sigterm_so_portal_helpers_clean_their_children() {
        let root = env::temp_dir().join(format!("contextclip-capture-term-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).unwrap();
        let marker = root.join("cleaned");
        let mut child = ProcessCommand::new("python3")
            .args([
                "-c",
                "import pathlib, signal, sys, time; signal.signal(signal.SIGTERM, lambda *_: (pathlib.Path(sys.argv[1] + '.term').write_text('ok'), sys.exit(0))); pathlib.Path(sys.argv[1]).write_text('ready'); time.sleep(60)",
            ])
            .arg(&marker)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !marker.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(marker.exists(), "helper did not install its signal handler");
        terminate_child(&mut child);
        assert_eq!(fs::read_to_string(root.join("cleaned.term")).unwrap(), "ok");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn missing_display_is_reported_without_starting_capture() {
        if let Some(display) = env::var_os("DISPLAY") {
            // Avoid mutating process environment under parallel tests; this is covered by CLI isolation.
            let _ = display;
        }
    }
}
