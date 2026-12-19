//! Continuous recorder: free-threaded WGC frame pool -> D3D11 staging readback
//! -> overlay composition -> Sink Writer, paced on the pause-free media clock.

use crate::{
    compose::{
        blend_prepared, check_overlay, compose_rows, copy_pitched_rows, encoded_size, fit_even_size, make_opaque,
        BgraScaler, ComposedFrame, FrameError, FrameSize, PreparedOverlay, RgbaLayer,
    },
    d3d_device,
    media::{default_bitrate, pcm16, Admission, AudioError, AudioFormat, FramePacer, Timeline},
    pick,
    writer::{EncoderInfo, MediaFoundation, Writer},
    Apartment,
};
use recorder_session::{ClockError, RecordingState};
use std::{
    fmt,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex, MutexGuard, OnceLock,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    core::Interface,
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::DirectXPixelFormat,
        SizeInt32,
    },
    Win32::{
        Foundation::{E_INVALIDARG, E_POINTER, POINT},
        Graphics::{
            Direct3D11::*,
            Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
            Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY},
        },
        System::Com::CoIncrementMTAUsage,
        System::WinRT::{
            Direct3D11::IDirect3DDxgiInterfaceAccess, Graphics::Capture::IGraphicsCaptureItemInterop,
            RO_INIT_MULTITHREADED,
        },
    },
};

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
const PAUSED_POLL: Duration = Duration::from_millis(20);

#[derive(Debug)]
pub enum RecorderError {
    Windows(windows::core::Error),
    Frame(FrameError),
    Audio(AudioError),
    Clock(ClockError),
    Unsupported(&'static str),
    NoSourceFrame,
    WorkerFailed,
    /// The encoder fell behind and its bounded audio queue is full; this
    /// packet was not muxed (the caller's own WAV copy is unaffected).
    AudioQueueFull,
}

impl fmt::Display for RecorderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Windows(err) => write!(f, "Windows media error: {err}"),
            Self::Frame(err) => err.fmt(f),
            Self::Audio(err) => err.fmt(f),
            Self::Clock(err) => write!(f, "invalid recording transition: {err:?}"),
            Self::Unsupported(what) => f.write_str(what),
            Self::NoSourceFrame => f.write_str("the capture source delivered no frame"),
            Self::WorkerFailed => f.write_str("the recorder thread stopped unexpectedly"),
            Self::AudioQueueFull => f.write_str("MP4 audio encoder queue is full"),
        }
    }
}

impl std::error::Error for RecorderError {}

impl From<windows::core::Error> for RecorderError {
    fn from(err: windows::core::Error) -> Self {
        Self::Windows(err)
    }
}
impl From<FrameError> for RecorderError {
    fn from(err: FrameError) -> Self {
        Self::Frame(err)
    }
}
impl From<AudioError> for RecorderError {
    fn from(err: AudioError) -> Self {
        Self::Audio(err)
    }
}
impl From<ClockError> for RecorderError {
    fn from(err: ClockError) -> Self {
        Self::Clock(err)
    }
}

/// A window or display chosen by the user (or the primary monitor).
pub struct CaptureTarget {
    pub(crate) item: GraphicsCaptureItem,
}

impl CaptureTarget {
    /// Non-interactive target for automation and tests.
    pub fn primary_monitor() -> Result<Self, RecorderError> {
        on_mta(|| {
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            // SAFETY: MonitorFromPoint with DEFAULTTOPRIMARY always yields a monitor handle.
            let item = unsafe {
                let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
                interop.CreateForMonitor(monitor)?
            };
            Ok(Self { item })
        })
    }

    /// Takes one frame from this target and closes the capture session. No encoder is opened.
    pub fn capture_frame(self) -> Result<ComposedFrame, RecorderError> {
        on_mta(move || {
            let bitmap = crate::capture(&self.item).map_err(|_| RecorderError::NoSourceFrame)?;
            crate::bitmap_frame(&bitmap)
        })
    }

    pub fn display_name(&self) -> Option<String> {
        self.item.DisplayName().ok().map(|name| name.to_string())
    }
}

/// Opens the system picker. Cancelling returns `None` and captures nothing.
pub fn pick_target() -> Result<Option<CaptureTarget>, RecorderError> {
    on_mta(|| {
        if !GraphicsCaptureSession::IsSupported()? {
            return Err(RecorderError::Unsupported("Windows Graphics Capture is unavailable"));
        }
        let item = thread::spawn(pick).join().map_err(|_| RecorderError::WorkerFailed)??;
        Ok(item.map(|item| CaptureTarget { item }))
    })
}

/// Keeps the process MTA alive for the process lifetime, so capture items and
/// recorder objects stay valid after the thread that created them exits.
fn keep_mta_alive() -> Result<(), RecorderError> {
    static MTA: OnceLock<Result<(), windows::core::Error>> = OnceLock::new();
    // SAFETY: no preconditions; the usage cookie is intentionally never released.
    let usage = MTA.get_or_init(|| unsafe { CoIncrementMTAUsage().map(drop) });
    usage.clone().map_err(RecorderError::Windows)
}

/// Runs `job` on a fresh MTA thread so callers may live in any apartment.
fn on_mta<T: Send + 'static>(job: impl FnOnce() -> Result<T, RecorderError> + Send + 'static) -> Result<T, RecorderError> {
    keep_mta_alive()?;
    thread::spawn(move || {
        let _apartment = Apartment::new(RO_INIT_MULTITHREADED)?;
        job()
    })
    .join()
    .map_err(|_| RecorderError::WorkerFailed)?
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TrackId(usize);

pub const MIN_VIDEO_BITRATE_BPS: u32 = 100_000;
pub const MAX_VIDEO_BITRATE_BPS: u32 = 200_000_000;
pub const MAX_VIDEO_DIMENSION: u32 = 16_384;

#[derive(Clone, Debug)]
pub struct RecordingOptions {
    pub output: PathBuf,
    pub frame_rate: u32,
    /// Bits per second; `None` picks a size-based default for the encoded size.
    pub video_bitrate: Option<u32>,
    /// Optional upper bound on encoded width in pixels; `None` keeps native width.
    pub max_width: Option<u32>,
    /// Optional upper bound on encoded height in pixels; `None` keeps native height.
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

    /// Validates frame rate, bitrate, and resolution cap bounds before starting capture.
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

    /// Declares an AAC track before `Recorder::start`: the MP4 sink writer
    /// cannot add streams once writing has begun.
    pub fn add_audio_track(&mut self, format: AudioFormat) -> Result<TrackId, AudioError> {
        self.audio_tracks.push(format.validate()?);
        Ok(TrackId(self.audio_tracks.len() - 1))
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
    /// Recycled live-frame buffer so `read_frame` avoids per-frame allocations
    /// without ever holding the mutex during D3D staging copies or encoding.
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
    /// Pause/resume/stop and audio admission are serialized by this lock.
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

/// Commands (all tracks share it) the encoder may lag behind. WASAPI delivers
/// roughly 10 ms packets per source, so with three sources (~300 packets/s)
/// 2048 slots absorb a stall of about 6.8 s (~4 MB of PCM16) before audio is
/// rejected: enough for encoder warm-up and GPU contention, yet a stuck
/// encoder can no longer grow memory without bound.
const AUDIO_QUEUE: usize = 2048;

// Shared by Recorder::start and the hardware-free command tests.
fn command_channel() -> (mpsc::SyncSender<Command>, mpsc::Receiver<Command>) {
    mpsc::sync_channel(AUDIO_QUEUE)
}

pub struct Recorder {
    shared: Arc<Shared>,
    tracks: Vec<AudioFormat>,
    commands: mpsc::SyncSender<Command>,
    worker: Option<JoinHandle<Result<(), RecorderError>>>,
    encoder: EncoderInfo,
}

impl Recorder {
    /// Starts capturing and encoding; media time zero is the first source frame.
    pub fn start(target: CaptureTarget, options: RecordingOptions) -> Result<Self, RecorderError> {
        options.validate()?;
        keep_mta_alive()?;
        let (commands, inbox) = command_channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let tracks = options.audio_tracks.clone();
        let worker = thread::spawn(move || run(target, options, inbox, ready_tx));
        match ready_rx.recv() {
            Ok(Ok((shared, encoder))) => Ok(Self { shared, tracks, commands, worker: Some(worker), encoder }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => Err(worker.join().ok().and_then(Result::err).unwrap_or(RecorderError::WorkerFailed)),
        }
    }

    pub fn source_size(&self) -> FrameSize {
        self.shared.size
    }

    /// Encoded MP4 video frame size (even, capped by `RecordingOptions` if set).
    pub fn encoded_size(&self) -> FrameSize {
        self.shared.encoded
    }

    pub fn encoder(&self) -> &EncoderInfo {
        &self.encoder
    }

    pub fn state(&self) -> RecordingState {
        self.shared.clock().state()
    }

    /// Current media time; paused intervals are excluded.
    pub fn position(&self) -> Duration {
        self.shared.snapshot().1
    }

    pub fn pause(&self) -> Result<Duration, RecorderError> {
        Ok(self.shared.clock().pause(Instant::now())?)
    }

    pub fn resume(&self) -> Result<Duration, RecorderError> {
        Ok(self.shared.clock().resume(Instant::now())?)
    }

    /// Holds the current source frame as the base; overlays keep compositing.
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

    /// Straight-alpha RGBA layer of exactly `source_size()`, or `None` to clear.
    pub fn set_overlay(&self, overlay: Option<RgbaLayer>) -> Result<(), RecorderError> {
        if let Some(layer) = &overlay {
            check_overlay(self.shared.size, layer)?;
        }
        // Its bounds are found once, off this (UI) thread, by the first frame that blends it.
        self.shared.frames().overlay = overlay.map(|layer| Arc::new(PreparedOverlay::new(layer)));
        Ok(())
    }

    /// Owned copy of the frame as it is being recorded now, at source size.
    pub fn latest_composed_frame(&self) -> Result<ComposedFrame, RecorderError> {
        let media_time = self.position();
        let (base, overlay) = self.shared.frames().snapshot().ok_or(RecorderError::NoSourceFrame)?;
        let mut bgra = (*base).clone();
        blend_prepared(&mut bgra, overlay.as_deref());
        make_opaque(&mut bgra);
        Ok(ComposedFrame { size: self.shared.size, bgra, media_time })
    }

    /// Muxes interleaved samples at `media_time`. Returns `false` (nothing
    /// written) unless the recorder is recording: paused audio is discarded.
    /// Admission is atomic with pause/stop; audio that runs past a pause or
    /// stop point is cut there when written.
    pub fn write_audio(&self, track: TrackId, samples: &[f32], media_time: Duration) -> Result<bool, RecorderError> {
        let format = *self.tracks.get(track.0).ok_or(AudioError::UnknownTrack(track.0))?;
        let duration = format.chunk_duration(samples)?;
        // Cheap early rejection; the authoritative check is under the lock below.
        if self.state() != RecordingState::Recording || samples.is_empty() {
            return Ok(false);
        }
        let pcm = pcm16(samples);
        let sent = Timeline::submit(&self.shared.clock, |admitted| {
            // Never block while holding the timeline lock.
            self.commands.try_send(Command::Audio { track: track.0, pcm, pts: media_time, duration, admitted })
        });
        match sent {
            None => Ok(false),
            Some(Ok(())) => Ok(true),
            Some(Err(mpsc::TrySendError::Full(_))) => Err(RecorderError::AudioQueueFull),
            Some(Err(mpsc::TrySendError::Disconnected(_))) => Err(RecorderError::WorkerFailed),
        }
    }

    /// Stops (also while paused) and finalizes a playable MP4.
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

fn run(target: CaptureTarget, options: RecordingOptions, inbox: mpsc::Receiver<Command>, ready: mpsc::Sender<Ready>) -> Result<(), RecorderError> {
    let started = (|| {
        let apartment = Apartment::new(RO_INIT_MULTITHREADED)?;
        let mf = MediaFoundation::startup()?;
        let item = target.item.Size()?;
        let size = FrameSize::new(item.Width.max(0) as u32, item.Height.max(0) as u32);
        let encoded = fit_even_size(size, options.max_width, options.max_height)?;
        let bitrate = options.video_bitrate.unwrap_or_else(|| default_bitrate(encoded.width, encoded.height, options.frame_rate));
        let writer = Writer::create(&options.output, encoded, options.frame_rate, bitrate, &options.audio_tracks)?;
        let shared = Arc::new(Shared {
            size,
            encoded,
            clock: Mutex::new(Timeline::start(Instant::now())),
            frames: Mutex::default(),
            written: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        });
        let (first_tx, first_rx) = mpsc::sync_channel(1);
        let capture = Capture::start(&target.item, Arc::clone(&shared), first_tx)?;
        if first_rx.recv_timeout(FIRST_FRAME_TIMEOUT).is_err() {
            capture.stop();
            return Err(RecorderError::NoSourceFrame);
        }
        *shared.clock() = Timeline::start(Instant::now());
        Ok((apartment, mf, writer, shared, capture, encoded))
    })();
    let (apartment, mf, writer, shared, capture, encoded) = match started {
        Ok(parts) => parts,
        Err(err) => {
            let _ = ready.send(Err(err));
            return Ok(());
        }
    };
    let _ = ready.send(Ok((Arc::clone(&shared), writer.encoder.clone())));
    let result = encode(&writer, &shared, &inbox, &options.audio_tracks, options.frame_rate, encoded);
    capture.stop();
    let finalized = writer.finalize();
    drop(shared);
    drop(mf); // MFShutdown after every Media Foundation object is released,
    drop(apartment); // and before this thread leaves the MTA.
    result?;
    Ok(finalized?)
}

fn encode(
    writer: &Writer,
    shared: &Shared,
    inbox: &mpsc::Receiver<Command>,
    tracks: &[AudioFormat],
    fps: u32,
    encoded: FrameSize,
) -> Result<(), RecorderError> {
    let mut pacer = FramePacer::new(fps);
    let source_row = shared.size.width as usize * 4;
    let encoded_row = encoded.width as usize * 4;
    let source_even = encoded_size(shared.size).expect("source size validated at start");
    let scaler = (encoded != source_even).then(|| BgraScaler::new(shared.size, encoded));
    let mut scratch = Vec::new();
    loop {
        let (state, position) = shared.snapshot();
        let wait = if state == RecordingState::Recording { pacer.until_next(position) } else { PAUSED_POLL };
        match inbox.recv_timeout(wait) {
            Ok(Command::Audio { track, pcm, pts, duration, admitted }) => {
                // Recheck at consumption: a pause or stop after admission cuts the chunk.
                let audible = shared.clock().audible(admitted, pts, duration);
                let (pcm, kept) = tracks[track].audible_pcm(&pcm, duration, audible);
                if !pcm.is_empty() {
                    writer.write_audio(track, pcm, pts, kept)?;
                }
            }
            Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let (state, position) = shared.snapshot();
        if state != RecordingState::Recording {
            continue;
        }
        let Some(due) = pacer.poll(position) else { continue };
        let Some((base, overlay)) = shared.frames().snapshot() else { continue };
        writer.write_video(due.pts, pacer.frame_duration(), |sample| {
            if let Some(scaler) = &scaler {
                scaler.compose_into(sample, &base, overlay.as_deref(), &mut scratch);
            } else {
                compose_rows(sample, &base, overlay.as_deref(), source_row, encoded_row);
            }
        })?;
        shared.written.fetch_add(1, Ordering::Relaxed);
        shared.dropped.fetch_add(due.skipped, Ordering::Relaxed);
    }
}

struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    token: i64,
}

impl Capture {
    fn start(item: &GraphicsCaptureItem, shared: Arc<Shared>, first: mpsc::SyncSender<()>) -> Result<Self, RecorderError> {
        let (device, context, winrt) = d3d_device()?;
        let size = SizeInt32 { Width: shared.size.width as i32, Height: shared.size.height as i32 };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: shared.size.width,
            Height: shared.size.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        // SAFETY: desc is a valid local; the out pointer receives an owned texture.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging))? };
        let staging = staging.ok_or(RecorderError::NoSourceFrame)?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
        let session = pool.CreateCaptureSession(item)?;
        let token = pool.FrameArrived(&TypedEventHandler::new(move |pool: windows::core::Ref<Direct3D11CaptureFramePool>, _| {
            let frame = pool.ok()?.TryGetNextFrame()?;
            let copied = read_frame(&frame, size, &context, &staging, &shared);
            frame.Close()?;
            if copied? {
                let _ = first.try_send(());
            }
            Ok(())
        }))?;
        let capture = Self { pool, session, token };
        capture.session.StartCapture()?;
        Ok(capture)
    }

    fn stop(self) {
        // Teardown happens in Drop so unwind and error paths close cleanly too.
        drop(self);
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.RemoveFrameArrived(self.token);
        let _ = self.pool.Close();
    }
}

/// Copies a source frame into `shared.frames.live`. Frames whose content size
/// differs from the recording size are skipped, never padded or clipped.
fn read_frame(frame: &Direct3D11CaptureFrame, size: SizeInt32, context: &ID3D11DeviceContext, staging: &ID3D11Texture2D, shared: &Shared) -> windows::core::Result<bool> {
    if frame.ContentSize()? != size {
        return Ok(false);
    }
    let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
    let row = shared.size.width as usize * 4;
    let rows = shared.size.height as usize;
    // SAFETY: both textures are BGRA of the pool size on the same device; the
    // callback is the only user of `context`.
    unsafe {
        let texture: ID3D11Texture2D = access.GetInterface()?;
        context.CopyResource(staging, &texture);
    }
    let mapped = Mapped::read(context, staging)?;
    let mut live = shared.frames().take_spare(row * rows);
    mapped.copy_rows(&mut live, row)?;
    drop(mapped);
    shared.frames().publish_live(live);
    Ok(true)
}

/// Subresource 0 of a CPU-readable staging texture, mapped for reading and
/// unmapped when dropped, including during unwinding.
struct Mapped<'a> {
    context: &'a ID3D11DeviceContext,
    texture: &'a ID3D11Texture2D,
    data: *const u8,
    pitch: usize,
    height: usize,
}

impl<'a> Mapped<'a> {
    fn read(context: &'a ID3D11DeviceContext, texture: &'a ID3D11Texture2D) -> windows::core::Result<Self> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `texture` is a live staging texture of `context`'s device;
        // the out pointers are locals. A successful Map is balanced by Drop.
        unsafe {
            texture.GetDesc(&mut desc);
            context.Map(texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        }
        let guard = Self {
            context,
            texture,
            data: mapped.pData as *const u8,
            pitch: mapped.RowPitch as usize,
            height: desc.Height as usize,
        };
        if guard.data.is_null() {
            return Err(windows::core::Error::from(E_POINTER));
        }
        Ok(guard)
    }

    /// Copies the first `row` bytes of each mapped row into `dst` (whole rows
    /// of `row` bytes). Only checked pixel bytes are read, never row padding.
    fn copy_rows(&self, dst: &mut [u8], row: usize) -> windows::core::Result<()> {
        if row == 0 || row > self.pitch || dst.len() % row != 0 || dst.len() / row > self.height {
            return Err(windows::core::Error::from(E_INVALIDARG));
        }
        // SAFETY: while mapped, each of the `height` rows starts at
        // `data + y * pitch` and holds `pitch >= row` bytes that CopyResource
        // (or the texture's creation) initialized; we read `row` bytes of at
        // most `height` rows.
        unsafe { copy_pitched_rows(dst, self.data, self.pitch, row) };
        Ok(())
    }
}

impl Drop for Mapped<'_> {
    fn drop(&mut self) {
        // SAFETY: balances the successful Map in `read` on the same context.
        unsafe { self.context.Unmap(self.texture, 0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use windows::Win32::{Foundation::HMODULE, Graphics::Direct3D::D3D_DRIVER_TYPE_WARP};

    const QUEUED_PACKETS: usize = AUDIO_QUEUE;
    const TEST_WAIT: Duration = Duration::from_secs(5);
    const PACKET: [f32; 960] = [0.0; 960]; // 10 ms of stereo 48 kHz audio

    fn recorder_with_inbox(at: Instant) -> (Recorder, mpsc::Receiver<Command>) {
        let (commands, inbox) = command_channel();
        let shared = Arc::new(Shared {
            size: FrameSize::new(2, 2),
            encoded: FrameSize::new(2, 2),
            clock: Mutex::new(Timeline::start(at)),
            frames: Mutex::default(),
            written: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        });
        let tracks = vec![AudioFormat { sample_rate: 48_000, channels: 2 }];
        let encoder = EncoderInfo { kind: crate::EncoderKind::Unknown, name: None };
        (Recorder { shared, tracks, commands, worker: None, encoder }, inbox)
    }

    #[test]
    fn full_audio_queue_rejects_without_waiting_for_consumer() {
        let (recorder, inbox) = recorder_with_inbox(Instant::now());
        let (done, result) = mpsc::channel();
        let producer = thread::spawn(move || {
            for _ in 0..QUEUED_PACKETS {
                assert!(recorder.write_audio(TrackId(0), &PACKET, Duration::ZERO).unwrap());
            }
            let overflow = recorder.write_audio(TrackId(0), &PACKET, Duration::from_secs(1));
            assert!(!recorder.write_audio(TrackId(0), &[], Duration::ZERO).unwrap());
            let paused_at = recorder.pause().unwrap();
            assert!(!recorder.write_audio(TrackId(0), &PACKET, paused_at).unwrap());
            done.send((recorder, overflow)).unwrap();
        });

        // Do not drain even one packet until the producer has returned.
        let (recorder, overflow) = result.recv_timeout(TEST_WAIT).expect("a held consumer must not block admission");
        producer.join().unwrap();
        let error = overflow.expect_err("the packet past AUDIO_QUEUE must be rejected, not admitted or reported as paused");
        assert_eq!(error.to_string(), "MP4 audio encoder queue is full");
        assert_eq!(inbox.try_iter().count(), QUEUED_PACKETS, "rejected audio must not enter the queue");

        drop(inbox);
        let resumed_at = recorder.resume().unwrap();
        assert!(matches!(
            recorder.write_audio(TrackId(0), &PACKET, resumed_at),
            Err(RecorderError::WorkerFailed)
        ));
    }

    #[test]
    fn stop_while_paused_drains_queued_audio_in_order_with_generation_clipping() {
        let start = Instant::now() - Duration::from_secs(1);
        let (mut recorder, inbox) = recorder_with_inbox(start);
        let ms = Duration::from_millis;
        let pts = move |seq| if seq == 0 { ms(4) } else { ms(5) + Duration::from_micros(seq as u64) };
        assert!(recorder.write_audio(TrackId(0), &PACKET, pts(0)).unwrap());
        recorder.shared.clock().pause(start + ms(5)).unwrap();
        recorder.shared.clock().resume(start + ms(10)).unwrap();
        for seq in 1..QUEUED_PACKETS {
            assert!(recorder.write_audio(TrackId(0), &PACKET, pts(seq)).unwrap());
        }
        assert_eq!(recorder.shared.clock().pause(start + ms(17)).unwrap(), ms(12));

        let shared = Arc::clone(&recorder.shared);
        recorder.worker = Some(thread::spawn(move || {
            // Hold the full queue until stop changes the clock. Reading that
            // state must not require the producer to enqueue Stop first.
            let deadline = Instant::now() + TEST_WAIT;
            while !shared.clock.try_lock().is_ok_and(|clock| clock.state() == RecordingState::Stopped) {
                assert!(Instant::now() < deadline, "stop must release the clock before waiting for a queue slot");
                thread::yield_now();
            }
            for seq in 0..QUEUED_PACKETS {
                let Command::Audio { pts: timestamp, duration, admitted, .. } = inbox.recv_timeout(TEST_WAIT).unwrap() else {
                    panic!("Stop overtook accepted audio");
                };
                assert_eq!(timestamp, pts(seq), "accepted audio stays in submission order");
                let audible = shared.clock().audible(admitted, timestamp, duration);
                assert_eq!(audible, if seq == 0 { ms(1) } else { ms(12) - timestamp });
            }
            assert!(matches!(inbox.recv_timeout(TEST_WAIT), Ok(Command::Stop)));
            Ok(())
        }));

        let report = recorder.stop().unwrap();
        assert_eq!(report.duration, ms(12));
        assert_eq!((report.frames_written, report.frames_dropped), (0, 0));
    }

    fn warp_staging(width: u32, height: u32) -> (ID3D11DeviceContext, ID3D11Texture2D) {
        let (mut device, mut context) = (None, None);
        // SAFETY: software (WARP) adapter, valid out pointers.
        unsafe {
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_WARP, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None,
                D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context)).unwrap();
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        // SAFETY: desc is a valid local; the out pointer receives an owned texture.
        unsafe { device.unwrap().CreateTexture2D(&desc, None, Some(&mut staging)).unwrap() };
        (context.unwrap(), staging.unwrap())
    }

    #[test]
    fn staging_texture_is_unmapped_even_when_reading_panics() {
        let (context, staging) = warp_staging(4, 2);
        let read = catch_unwind(AssertUnwindSafe(|| {
            let mapped = Mapped::read(&context, &staging).unwrap();
            let mut live = vec![0; 4 * 4 * 2];
            mapped.copy_rows(&mut live, 4 * 4).unwrap();
            panic!("simulated failure while the texture is mapped");
        }));
        let payload = read.expect_err("simulated panic must unwind");
        assert_eq!(
            payload.downcast_ref::<&str>().copied(),
            Some("simulated failure while the texture is mapped"),
            "unwind must come from the simulated panic"
        );
        let mapped = Mapped::read(&context, &staging).unwrap();
        let mut live = vec![0; 4 * 4 * 2];
        mapped.copy_rows(&mut live, 4 * 4).unwrap();
    }

    #[test]
    fn mapped_copy_rows_rejects_bad_geometry_and_accepts_odd_dimensions() {
        let (context, staging) = warp_staging(3, 3);
        let mapped = Mapped::read(&context, &staging).unwrap();
        let mut empty = vec![];
        assert!(mapped.copy_rows(&mut empty, 0).is_err(), "zero row width");
        let mut partial = vec![0u8; 13];
        assert!(mapped.copy_rows(&mut partial, 12).is_err(), "buffer not a whole number of rows");
        let mut too_tall = vec![0u8; 12 * 4];
        assert!(mapped.copy_rows(&mut too_tall, 12).is_err(), "more rows than texture height");
        let mut exact = vec![0u8; 12 * 3];
        assert!(mapped.copy_rows(&mut exact, 12).is_ok(), "odd 3x3 dimensions fit");
    }

    #[test]
    fn mapped_rows_wider_than_the_pitch_are_rejected() {
        let (context, staging) = warp_staging(4, 2);
        let mapped = Mapped::read(&context, &staging).unwrap();
        let mut live = vec![0; 4096 * 2];
        assert!(mapped.copy_rows(&mut live, 4096).is_err(), "row longer than the mapped pitch");
    }

    #[test]
    fn frames_snapshot_keeps_frozen_base_immutable_and_recycles_unshared_buffers() {
        let mut frames = Frames::default();
        frames.publish_live(vec![1; 16]);
        let (snap1, _) = frames.snapshot().unwrap();
        assert_eq!(snap1.as_slice(), &[1; 16]);

        // Freeze shares the Arc without mutating when new live frames arrive.
        frames.frozen = frames.live.as_ref().map(Arc::clone);
        frames.publish_live(vec![2; 16]);
        let (frozen_snap, _) = frames.snapshot().unwrap();
        assert_eq!(frozen_snap.as_slice(), &[1; 16]);

        // Unfreezing reveals the newer live frame, and releasing old frames recycles their buffer.
        frames.frozen = None;
        drop(snap1);
        drop(frozen_snap);
        let (live_snap, _) = frames.snapshot().unwrap();
        assert_eq!(live_snap.as_slice(), &[2; 16]);
        drop(live_snap);
        frames.publish_live(vec![3; 16]);
        assert!(frames.spare.is_some(), "unshared previous live buffer should be recycled into spare");
        assert_eq!(frames.take_spare(16).len(), 16);
    }

    #[test]
    fn recording_options_validates_frame_rate_bitrate_and_resolution_caps() {
        let valid = RecordingOptions::new("out.mp4");
        assert!(valid.validate().is_ok());

        let mut custom = RecordingOptions::new("out.mp4");
        custom.video_bitrate = Some(4_000_000);
        custom.max_width = Some(1920);
        custom.max_height = Some(1080);
        assert!(custom.validate().is_ok());

        let mut bad_fps = RecordingOptions::new("out.mp4");
        bad_fps.frame_rate = 0;
        assert!(bad_fps.validate().is_err());

        for bad_bitrate in [0, 99_999, 200_000_001] {
            let mut opts = RecordingOptions::new("out.mp4");
            opts.video_bitrate = Some(bad_bitrate);
            assert!(opts.validate().is_err(), "bitrate {bad_bitrate} must be rejected");
        }
        for bad_dim in [0, 1, 16_385] {
            let mut opts = RecordingOptions::new("out.mp4");
            opts.max_width = Some(bad_dim);
            assert!(opts.validate().is_err(), "max_width {bad_dim} must be rejected");
            let mut opts = RecordingOptions::new("out.mp4");
            opts.max_height = Some(bad_dim);
            assert!(opts.validate().is_err(), "max_height {bad_dim} must be rejected");
        }
    }

    #[test]
    fn set_overlay_shares_pixel_buffer_without_copying() {
        let (recorder, _inbox) = recorder_with_inbox(Instant::now());
        let shared = Arc::new(vec![0u8; 2 * 2 * 4]);
        let ptr = shared.as_ptr();
        let layer = RgbaLayer::from_shared(FrameSize::new(2, 2), Arc::clone(&shared)).unwrap();
        recorder.set_overlay(Some(layer)).unwrap();
        let stored = recorder.shared.frames().overlay.clone().expect("overlay stored");
        assert_eq!(stored.layer().pixels().as_ptr(), ptr);
    }
}
