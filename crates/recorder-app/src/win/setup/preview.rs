//! Multi-target local WGC live thumbnails: GPU-downscaled on an isolated
//! worker D3D11/D2D1 device, viewport-culled, and strictly gated by
//! `Admission` (no capture starts or returns pixels after Cancel, Start,
//! close, timeout, or viewport revocation).

use std::collections::{HashMap, HashSet};
use std::mem::{ManuallyDrop, size_of};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, Receiver, SyncSender, TryRecvError},
};
use std::thread;
use std::time::{Duration, Instant};

use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::{Capture::*, DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat}, SizeInt32};
use windows::Win32::Foundation::{E_FAIL, HMODULE, HWND};
use windows::Win32::Graphics::{
    Direct2D::{
        Common::{D2D_RECT_F, D2D1_ALPHA_MODE_IGNORE, D2D1_PIXEL_FORMAT},
        D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_OPTIONS_TARGET,
        D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
        D2D1_INTERPOLATION_MODE_LINEAR, D2D1CreateFactory, ID2D1Bitmap1, ID2D1Device, ID2D1DeviceContext,
        ID2D1Factory1,
    },
    Direct3D::D3D_DRIVER_TYPE_HARDWARE,
    Direct3D11::*,
    Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
    Dxgi::{
        Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
        DXGI_ERROR_WAS_STILL_DRAWING, IDXGIDevice, IDXGISurface,
    },
    Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO},
};
use windows::Win32::System::WinRT::{
    Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
    Graphics::Capture::IGraphicsCaptureItemInterop,
    RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowDisplayAffinity, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
};
use windows::core::{Error, Interface, Result};

use crate::sources::{Source, SourceKind};

/// Target live-preview cadence (~30 FPS).
pub(super) const TICK_MS: u32 = 33;
/// Maximum simultaneous WGC capture streams (covers up to a 3x3 visible grid).
pub(super) const MAX_VISIBLE_STREAMS: usize = 9;
/// GPU downscale bounds for each card thumbnail (<= 360 KB per frame).
const THUMB_MAX_W: i32 = 400;
const THUMB_MAX_H: i32 = 226;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Target {
    Display(isize),
    Window(isize, u32),
}

impl Target {
    fn blocked(self) -> Option<PreviewStatus> {
        // SAFETY: read-only Win32 queries; invalid handles or changed PIDs are never captured.
        unsafe {
            match self {
                Self::Display(handle) => {
                    let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                    (!GetMonitorInfoW(HMONITOR(handle as *mut _), &mut monitor).as_bool())
                        .then_some(PreviewStatus::Unavailable)
                }
                Self::Window(handle, pid) => {
                    let hwnd = HWND(handle as *mut _);
                    let mut actual_pid = 0;
                    if GetWindowThreadProcessId(hwnd, Some(&mut actual_pid)) == 0 || pid != actual_pid {
                        return Some(PreviewStatus::Unavailable);
                    }
                    if IsIconic(hwnd).as_bool() {
                        return Some(PreviewStatus::Minimized);
                    }
                    let mut cloaked = 0u32;
                    let mut affinity = 0u32;
                    let hidden = !IsWindowVisible(hwnd).as_bool()
                        || (DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4).is_ok()
                            && cloaked != 0)
                        || (GetWindowDisplayAffinity(hwnd, &mut affinity).is_ok() && affinity != 0);
                    hidden.then_some(PreviewStatus::Unavailable)
                }
            }
        }
    }

    fn item(self) -> Result<GraphicsCaptureItem> {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // SAFETY: WGC validates the handle and enforces OS capture policy.
        unsafe {
            match self {
                Self::Display(handle) => interop.CreateForMonitor(HMONITOR(handle as *mut _)),
                Self::Window(handle, _) => interop.CreateForWindow(HWND(handle as *mut _)),
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Thumbnail {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) source_size: SizeInt32,
    pub(super) bgra: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PreviewStatus {
    Pending,
    Minimized,
    Unavailable,
    AudioOnly,
}

#[derive(Clone, Debug)]
pub(super) enum CardPreview {
    Status(PreviewStatus),
    Image { frame: Thumbnail, generation: u64 },
}

#[derive(Clone, Debug)]
struct ViewportBatch {
    revision: u64,
    targets: Vec<(usize, Target)>,
}

enum WorkerEvent {
    Status { revision: u64, source_index: usize, status: PreviewStatus },
    Frame { revision: u64, source_index: usize, frame: Thumbnail },
}

/// Shared admission gate between the UI thread and the WGC preview worker.
/// Checked before and after every WinRT boundary; the UI never joins the worker.
pub(super) struct Admission {
    revision: AtomicU64,
    closed: AtomicBool,
    deadline: Instant,
    wake: (Mutex<Option<ViewportBatch>>, Condvar),
}

impl Admission {
    fn new(deadline: Instant) -> Self {
        Self {
            revision: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            deadline,
            wake: (Mutex::new(None), Condvar::new()),
        }
    }

    fn is_open(&self) -> bool {
        !self.closed.load(Ordering::SeqCst) && Instant::now() < self.deadline
    }

    fn admits(&self, revision: u64) -> bool {
        self.is_open() && self.revision.load(Ordering::SeqCst) == revision
    }

    fn publish_viewport(&self, batch: ViewportBatch) {
        if let Ok(mut slot) = self.wake.0.lock() {
            *slot = Some(batch);
        }
        self.wake.1.notify_all();
    }

    fn revoke(&self) {
        // Hold the wake lock across the store+notify so the worker cannot
        // observe `is_open() == true` and then sleep past this wakeup.
        let _guard = self.wake.0.lock();
        self.closed.store(true, Ordering::SeqCst);
        self.wake.1.notify_all();
    }
}

/// UI-thread handle to the background multi-stream WGC preview pool.
pub(super) struct PreviewPool {
    revision: u64,
    active_signature: Vec<(usize, Target)>,
    cards: HashMap<usize, CardPreview>,
    next_generation: u64,
    admission: Arc<Admission>,
    events: Receiver<WorkerEvent>,
}

impl PreviewPool {
    /// Spawns the isolated preview worker. No job is admitted at or after `deadline`.
    pub(super) fn new(deadline: Instant) -> Self {
        Self::spawn(deadline, work)
    }

    fn spawn<W>(deadline: Instant, worker: W) -> Self
    where
        W: FnOnce(Arc<Admission>, SyncSender<WorkerEvent>) + Send + 'static,
    {
        let (tx, events) = mpsc::sync_channel(48);
        let admission = Arc::new(Admission::new(deadline));
        let shared = Arc::clone(&admission);
        let _ = thread::Builder::new()
            .name("setup-preview".into())
            .spawn(move || worker(shared, tx));
        Self {
            revision: 0,
            active_signature: Vec::new(),
            cards: HashMap::new(),
            next_generation: 1,
            admission,
            events,
        }
    }

    /// Permanently revokes admission (Cancel, Start, close, timeout) without
    /// waiting for the worker thread.
    pub(super) fn revoke(&self) {
        self.admission.revoke();
    }

    /// Updates which visible source indices should stream live previews.
    /// No-op if the visible target set is unchanged.
    pub(super) fn set_visible(&mut self, sources: &[Source], visible_indices: &[usize], picker_excluded: bool) {
        if !self.admission.is_open() {
            return;
        }
        let mut next_targets = Vec::with_capacity(visible_indices.len().min(MAX_VISIBLE_STREAMS));
        for &index in visible_indices {
            let Some(source) = sources.get(index) else { continue };
            match &source.kind {
                SourceKind::Monitor { .. } if picker_excluded => {
                    if next_targets.len() < MAX_VISIBLE_STREAMS {
                        next_targets.push((index, Target::Display(source.handle)));
                    }
                }
                SourceKind::Monitor { .. } => {
                    // Never feed an unexcluded picker back into its own display preview.
                    self.cards.insert(index, CardPreview::Status(PreviewStatus::Unavailable));
                }
                SourceKind::Window { process_id, .. } => {
                    if next_targets.len() < MAX_VISIBLE_STREAMS {
                        next_targets.push((index, Target::Window(source.handle, *process_id)));
                    }
                }
                SourceKind::AudioOnly { .. } => {
                    self.cards.insert(index, CardPreview::Status(PreviewStatus::AudioOnly));
                }
            }
        }
        if next_targets == self.active_signature {
            return;
        }
        let visible_set: HashSet<usize> = visible_indices.iter().copied().collect();
        self.cards.retain(|idx, preview| {
            visible_set.contains(idx)
                && (!matches!(preview, CardPreview::Status(PreviewStatus::Pending))
                    || next_targets.iter().any(|(target_idx, _)| target_idx == idx))
        });
        for (index, _) in &next_targets {
            self.cards.entry(*index).or_insert(CardPreview::Status(PreviewStatus::Pending));
        }
        self.active_signature = next_targets.clone();
        self.revision += 1;
        self.admission.revision.store(self.revision, Ordering::SeqCst);
        self.admission.publish_viewport(ViewportBatch {
            revision: self.revision,
            targets: next_targets,
        });
    }

    /// Drains newly arrived GPU-downscaled thumbnails or status transitions.
    /// Returns `true` when at least one card changed and the UI should repaint.
    pub(super) fn poll_updates(&mut self) -> bool {
        if !self.admission.is_open() {
            return false;
        }
        let mut changed = false;
        loop {
            match self.events.try_recv() {
                Ok(WorkerEvent::Frame { revision, source_index, frame }) => {
                    if revision != self.revision {
                        continue;
                    }
                    let generation = self.next_generation;
                    self.next_generation += 1;
                    self.cards.insert(source_index, CardPreview::Image { frame, generation });
                    changed = true;
                }
                Ok(WorkerEvent::Status { revision, source_index, status }) => {
                    if revision != self.revision {
                        continue;
                    }
                    let same = matches!(
                        self.cards.get(&source_index),
                        Some(CardPreview::Status(existing)) if *existing == status
                    );
                    if !same {
                        self.cards.insert(source_index, CardPreview::Status(status));
                        changed = true;
                    }
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
        changed
    }

    pub(super) fn card(&self, source_index: usize) -> Option<&CardPreview> {
        self.cards.get(&source_index)
    }
}

impl Drop for PreviewPool {
    /// WM_DESTROY backstop: revoke admission without joining the worker thread.
    fn drop(&mut self) {
        self.revoke();
    }
}

pub(super) fn fit(width: i32, height: i32, max_width: i32, max_height: i32) -> (i32, i32) {
    if width <= 0 || height <= 0 || max_width <= 0 || max_height <= 0 {
        return (1, 1);
    }
    if i64::from(max_width) * i64::from(height) <= i64::from(max_height) * i64::from(width) {
        (max_width, ((i64::from(max_width) * i64::from(height)) / i64::from(width)).max(1) as i32)
    } else {
        (((i64::from(max_height) * i64::from(width)) / i64::from(height)).max(1) as i32, max_height)
    }
}

fn work(admission: Arc<Admission>, events: SyncSender<WorkerEvent>) {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: paired with the successful RoInitialize on this worker thread.
            unsafe { RoUninitialize() };
        }
    }
    // SAFETY: dedicated worker thread entering MTA for WinRT WGC.
    if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
        return;
    }
    let _apartment = Apartment;
    let mut capture = Wgc { device: None };
    serve(&mut capture, &admission, events, Duration::from_millis(u64::from(TICK_MS)));
}

/// Capture boundary used by the worker: WGC in production, fake in unit tests.
trait Capture {
    type Item;
    type Stream;

    fn blocked(&mut self, target: Target) -> Option<PreviewStatus>;
    fn item(&mut self, target: Target) -> Result<Self::Item>;
    fn prepare(&mut self, item: Self::Item) -> Result<Self::Stream>;
    fn start(&mut self, stream: &mut Self::Stream) -> Result<()>;
    fn poll(&mut self, stream: &mut Self::Stream) -> Result<Poll>;
}

struct ActiveEntry<S> {
    target: Target,
    stream: Option<S>,
    failed: bool,
    last_status: Option<PreviewStatus>,
}

fn serve<C: Capture>(
    capture: &mut C,
    admission: &Admission,
    events: SyncSender<WorkerEvent>,
    tick: Duration,
) {
    let mut current_revision: u64 = 0;
    let mut active_order: Vec<(usize, Target)> = Vec::new();
    let mut entries: HashMap<usize, ActiveEntry<C::Stream>> = HashMap::new();

    while admission.is_open() {
        // Pull any newer viewport request without blocking.
        let latest = admission
            .wake
            .0
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());

        if let Some(batch) = latest {
            current_revision = batch.revision;
            active_order = batch.targets;
            let keep: HashSet<(usize, Target)> = active_order.iter().copied().collect();
            // Drop any stream no longer visible in the viewport immediately.
            entries.retain(|&idx, entry| keep.contains(&(idx, entry.target)));
            // Clear cached status on retained entries so status badges are always
            // re-emitted under the new revision (preventing Pending lock-in).
            for entry in entries.values_mut() {
                entry.last_status = None;
            }
            for &(idx, target) in &active_order {
                entries.entry(idx).or_insert_with(|| ActiveEntry {
                    target,
                    stream: None,
                    failed: false,
                    last_status: None,
                });
            }
        }

        if !admission.is_open() {
            break;
        }

        // Poll every currently visible target under strict admission checks.
        if current_revision != 0 && admission.admits(current_revision) {
            let mut disconnected = false;
            for &(source_index, target) in &active_order {
                if !admission.admits(current_revision) {
                    break;
                }
                let Some(entry) = entries.get_mut(&source_index) else { continue };
                let gate = Gate { admission, revision: current_revision, target };
                match gate.step(capture, entry) {
                    StepOutcome::Revoked => break,
                    StepOutcome::NoChange => {}
                    StepOutcome::Status(status) => {
                        if entry.last_status != Some(status) {
                            match events.try_send(WorkerEvent::Status {
                                revision: current_revision,
                                source_index,
                                status,
                            }) {
                                Ok(()) => entry.last_status = Some(status),
                                Err(mpsc::TrySendError::Full(_)) => {}
                                Err(mpsc::TrySendError::Disconnected(_)) => {
                                    disconnected = true;
                                    break;
                                }
                            }
                        }
                    }
                    StepOutcome::Frame(frame) => {
                        entry.last_status = None;
                        if matches!(
                            events.try_send(WorkerEvent::Frame {
                                revision: current_revision,
                                source_index,
                                frame,
                            }),
                            Err(mpsc::TrySendError::Disconnected(_))
                        ) {
                            disconnected = true;
                            break;
                        }
                    }
                }
            }
            if disconnected {
                break;
            }
        }

        if !admission.is_open() {
            break;
        }

        // Wait up to `tick`, waking immediately on revoke or a newer viewport batch.
        if let Ok(guard) = admission.wake.0.lock() {
            if guard.is_none() && admission.is_open() {
                let wait = admission
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .min(tick);
                if wait.is_zero() {
                    break;
                }
                let _ = admission.wake.1.wait_timeout(guard, wait);
            }
        }
    }

    // Explicitly drop every capture stream before exiting the MTA thread.
    entries.clear();
}

enum StepOutcome {
    Revoked,
    NoChange,
    Status(PreviewStatus),
    Frame(Thumbnail),
}

enum Bind<S> {
    Bound(S),
    Failed,
    Refused(Option<PreviewStatus>),
}

struct Gate<'a> {
    admission: &'a Admission,
    revision: u64,
    target: Target,
}

impl Gate<'_> {
    fn step<C: Capture>(&self, capture: &mut C, entry: &mut ActiveEntry<C::Stream>) -> StepOutcome {
        if let Some(refused) = self.refuse(capture) {
            entry.stream = None;
            return match refused {
                None => StepOutcome::Revoked,
                Some(status) => StepOutcome::Status(status),
            };
        }
        if entry.stream.is_none() {
            if entry.failed {
                return StepOutcome::Status(PreviewStatus::Unavailable);
            }
            match self.bind(capture) {
                Bind::Bound(stream) => entry.stream = Some(stream),
                Bind::Failed => {
                    entry.failed = true;
                    return StepOutcome::Status(PreviewStatus::Unavailable);
                }
                Bind::Refused(None) => return StepOutcome::Revoked,
                Bind::Refused(Some(status)) => return StepOutcome::Status(status),
            }
        }
        match entry.stream.as_mut().map(|s| capture.poll(s)) {
            Some(Ok(Poll::Static)) => StepOutcome::NoChange,
            Some(Ok(Poll::Image(frame))) => match self.refuse(capture) {
                None => StepOutcome::Frame(frame),
                Some(None) => {
                    entry.stream = None;
                    StepOutcome::Revoked
                }
                Some(Some(status)) => {
                    entry.stream = None;
                    StepOutcome::Status(status)
                }
            },
            Some(Ok(Poll::Resized)) => {
                // Reopen at the new size on the next tick; never show stale pixels.
                entry.stream = None;
                StepOutcome::NoChange
            }
            _ => {
                entry.stream = None;
                entry.failed = true;
                StepOutcome::Status(PreviewStatus::Unavailable)
            }
        }
    }

    /// `Some(None)` once Cancel, Start, close, deadline, or a newer revision revoked
    /// this batch; `Some(Some(status))` if HWND/PID/visibility/cloak/affinity blocked it.
    fn refuse<C: Capture>(&self, capture: &mut C) -> Option<Option<PreviewStatus>> {
        let blocked = capture.blocked(self.target);
        if !self.admission.admits(self.revision) {
            return Some(None);
        }
        blocked.map(Some)
    }

    /// Rechecks admission after every non-preemptible WinRT boundary call and
    /// drops intermediate objects immediately if refused.
    fn bind<C: Capture>(&self, capture: &mut C) -> Bind<C::Stream> {
        let Ok(item) = capture.item(self.target) else {
            return Bind::Failed;
        };
        if let Some(refused) = self.refuse(capture) {
            return Bind::Refused(refused);
        }
        let Ok(mut stream) = capture.prepare(item) else {
            return Bind::Failed;
        };
        if let Some(refused) = self.refuse(capture) {
            return Bind::Refused(refused);
        }
        if capture.start(&mut stream).is_err() {
            return Bind::Failed;
        }
        match self.refuse(capture) {
            Some(refused) => Bind::Refused(refused),
            None => Bind::Bound(stream),
        }
    }
}

struct Wgc {
    device: Option<Device>,
}

impl Capture for Wgc {
    type Item = GraphicsCaptureItem;
    type Stream = Stream;

    fn blocked(&mut self, target: Target) -> Option<PreviewStatus> {
        target.blocked()
    }

    fn item(&mut self, target: Target) -> Result<GraphicsCaptureItem> {
        if !GraphicsCaptureSession::IsSupported()? {
            return Err(E_FAIL.into());
        }
        target.item()
    }

    fn prepare(&mut self, item: GraphicsCaptureItem) -> Result<Stream> {
        if self.device.is_none() {
            self.device = Some(Device::new()?);
        }
        Stream::new(self.device.as_ref().ok_or(E_FAIL)?, item)
    }

    fn start(&mut self, stream: &mut Stream) -> Result<()> {
        stream.session.StartCapture()
    }

    fn poll(&mut self, stream: &mut Stream) -> Result<Poll> {
        stream.poll(self.device.as_ref().ok_or(E_FAIL)?)
    }
}

struct Device {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt: IDirect3DDevice,
    _d2d_factory: ID2D1Factory1,
    _d2d_device: ID2D1Device,
    d2d_context: ID2D1DeviceContext,
}

impl Device {
    fn new() -> Result<Self> {
        let (mut device, mut context) = (None, None);
        // SAFETY: worker-owned D3D11 + Direct2D device for GPU-filtered thumbnail downscaling.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.ok_or(E_FAIL)?;
            let context = context.ok_or(E_FAIL)?;
            let dxgi: IDXGIDevice = device.cast()?;
            let winrt = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
            let d2d_factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d2d_device = d2d_factory.CreateDevice(&dxgi)?;
            let d2d_context = d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            Ok(Self {
                device,
                context,
                winrt,
                _d2d_factory: d2d_factory,
                _d2d_device: d2d_device,
                d2d_context,
            })
        }
    }
}

struct Stream {
    item: GraphicsCaptureItem,
    closed: Arc<AtomicBool>,
    closed_token: Option<i64>,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    scaled_rt: ID3D11Texture2D,
    scaled_bitmap: ID2D1Bitmap1,
    staging: ID3D11Texture2D,
    thumb_width: i32,
    thumb_height: i32,
    size: SizeInt32,
    pending_readback: bool,
}

enum Poll {
    Static,
    Image(Thumbnail),
    Resized,
}

impl Stream {
    fn new(device: &Device, item: GraphicsCaptureItem) -> Result<Self> {
        let size = item.Size()?;
        if size.Width <= 0 || size.Height <= 0 || i64::from(size.Width) * i64::from(size.Height) > 33_554_432 {
            return Err(E_FAIL.into());
        }
        let (thumb_width, thumb_height) = fit(
            size.Width,
            size.Height,
            size.Width.min(THUMB_MAX_W),
            size.Height.min(THUMB_MAX_H),
        );

        let rt_desc = D3D11_TEXTURE2D_DESC {
            Width: thumb_width as u32,
            Height: thumb_height as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: thumb_width as u32,
            Height: thumb_height as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };

        let (scaled_rt, scaled_bitmap, staging) = unsafe {
            let mut rt = None;
            device.device.CreateTexture2D(&rt_desc, None, Some(&mut rt))?;
            let rt = rt.ok_or(E_FAIL)?;
            let rt_surface: IDXGISurface = rt.cast()?;
            let target_props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                colorContext: ManuallyDrop::new(None),
            };
            let bmp = device
                .d2d_context
                .CreateBitmapFromDxgiSurface(&rt_surface, Some(&target_props))?;
            let mut staging = None;
            device.device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
            (rt, bmp, staging.ok_or(E_FAIL)?)
        };

        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device.winrt,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            1,
            size,
        )?;
        let session = match pool.CreateCaptureSession(&item) {
            Ok(session) => session,
            Err(error) => {
                let _ = pool.Close();
                return Err(error);
            }
        };
        let closed = Arc::new(AtomicBool::new(false));
        let mut capture = Self {
            item,
            closed: Arc::clone(&closed),
            closed_token: None,
            pool,
            session,
            scaled_rt,
            scaled_bitmap,
            staging,
            thumb_width,
            thumb_height,
            size,
            pending_readback: false,
        };
        capture.closed_token = Some(capture.item.Closed(&TypedEventHandler::new(move |_, _| {
            closed.store(true, Ordering::Relaxed);
            Ok(())
        }))?);
        let _ = capture.session.SetIsCursorCaptureEnabled(false);
        // Best-effort yellow capture border suppression on Windows 11.
        let _ = capture.session.SetIsBorderRequired(false);
        let _ = capture
            .session
            .SetMinUpdateInterval(TimeSpan { Duration: i64::from(TICK_MS) * 10_000 });
        Ok(capture)
    }

    fn poll(&mut self, device: &Device) -> Result<Poll> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(E_FAIL.into());
        }
        if !self.pending_readback {
            let frame = match self.pool.TryGetNextFrame() {
                Err(error) if error.code() == Error::empty().code() => return Ok(Poll::Static),
                result => result?,
            };
            let staged = self.stage_downscaled(device, &frame);
            frame.Close()?;
            if !staged? {
                return Ok(Poll::Resized);
            }
            self.pending_readback = true;
        }
        self.read_thumbnail(device)
    }

    /// Hardware-filters the full-resolution WGC frame down to the tiny thumbnail
    /// render target on the GPU, then queues a <=360 KB copy to staging.
    fn stage_downscaled(&self, device: &Device, frame: &Direct3D11CaptureFrame) -> Result<bool> {
        if frame.ContentSize()? != self.size {
            return Ok(false);
        }
        let surface_access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        // SAFETY: all textures and D2D bitmaps belong to this worker-owned device.
        unsafe {
            let texture: ID3D11Texture2D = surface_access.GetInterface()?;
            let dxgi_surface: IDXGISurface = texture.cast()?;
            let src_props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
                colorContext: ManuallyDrop::new(None),
            };
            let src_bitmap = device
                .d2d_context
                .CreateBitmapFromDxgiSurface(&dxgi_surface, Some(&src_props))?;
            let dst_rect = D2D_RECT_F {
                left: 0.0,
                top: 0.0,
                right: self.thumb_width as f32,
                bottom: self.thumb_height as f32,
            };
            device.d2d_context.SetTarget(&self.scaled_bitmap);
            device.d2d_context.BeginDraw();
            device.d2d_context.DrawBitmap(
                &src_bitmap,
                Some(&dst_rect),
                1.0,
                D2D1_INTERPOLATION_MODE_LINEAR,
                None,
                None,
            );
            let draw_result = device.d2d_context.EndDraw(None, None);
            device.d2d_context.SetTarget(None);
            draw_result?;
            device.context.CopyResource(&self.staging, &self.scaled_rt);
            device.context.Flush();
        }
        Ok(true)
    }

    fn read_thumbnail(&mut self, device: &Device) -> Result<Poll> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let width = self.thumb_width as usize;
        let height = self.thumb_height as usize;
        let row_bytes = width * 4;
        let mut bgra = vec![0u8; row_bytes * height];
        // SAFETY: staging belongs to this worker's immediate context; every Map is paired with Unmap.
        unsafe {
            match device.context.Map(
                &self.staging,
                0,
                D3D11_MAP_READ,
                D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                Some(&mut mapped),
            ) {
                Err(error) if error.code() == DXGI_ERROR_WAS_STILL_DRAWING => return Ok(Poll::Static),
                result => result?,
            }
            self.pending_readback = false;
            let pitch = mapped.RowPitch as usize;
            let valid = !mapped.pData.is_null() && pitch >= row_bytes;
            if valid {
                let src = mapped.pData.cast::<u8>();
                for y in 0..height {
                    std::ptr::copy_nonoverlapping(
                        src.add(y * pitch),
                        bgra.as_mut_ptr().add(y * row_bytes),
                        row_bytes,
                    );
                }
            }
            device.context.Unmap(&self.staging, 0);
            if !valid {
                return Err(E_FAIL.into());
            }
        }
        Ok(Poll::Image(Thumbnail {
            width: self.thumb_width as u32,
            height: self.thumb_height as u32,
            source_size: self.size,
            bgra,
        }))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        if let Some(token) = self.closed_token {
            let _ = self.item.RemoveClosed(token);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{RecvTimeoutError, Sender};

    use crate::sources::ScreenRect;

    use super::*;

    const PID: u32 = 7;
    const WAIT: Duration = Duration::from_secs(5);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Step {
        Check,
        Item,
        Prepare,
        Start,
        Sample,
        Close,
    }
    use Step::*;

    struct Shared {
        steps: Vec<Step>,
        pid: u32,
        active_streams: usize,
    }

    struct Fake {
        shared: Arc<Mutex<Shared>>,
        pause: Option<(Step, Sender<()>, Receiver<()>)>,
        _alive: Sender<()>,
    }

    impl Fake {
        fn enter(&mut self, step: Step) {
            self.shared.lock().unwrap().steps.push(step);
            if self.pause.as_ref().is_some_and(|(at, ..)| *at == step) {
                let (_, reached, release) = self.pause.take().unwrap();
                let _ = reached.send(());
                let _ = release.recv();
            }
        }
    }

    struct FakeStream(Arc<Mutex<Shared>>);

    impl Drop for FakeStream {
        fn drop(&mut self) {
            let mut s = self.0.lock().unwrap();
            s.active_streams = s.active_streams.saturating_sub(1);
            s.steps.push(Close);
        }
    }

    impl Capture for Fake {
        type Item = ();
        type Stream = FakeStream;

        fn blocked(&mut self, target: Target) -> Option<PreviewStatus> {
            self.enter(Check);
            let pid = self.shared.lock().unwrap().pid;
            match target {
                Target::Window(_, expected) if expected == pid => None,
                Target::Display(_) => None,
                _ => Some(PreviewStatus::Unavailable),
            }
        }

        fn item(&mut self, _target: Target) -> Result<()> {
            self.enter(Item);
            Ok(())
        }

        fn prepare(&mut self, (): ()) -> Result<FakeStream> {
            self.enter(Prepare);
            self.shared.lock().unwrap().active_streams += 1;
            Ok(FakeStream(Arc::clone(&self.shared)))
        }

        fn start(&mut self, _stream: &mut FakeStream) -> Result<()> {
            self.enter(Start);
            Ok(())
        }

        fn poll(&mut self, _stream: &mut FakeStream) -> Result<Poll> {
            self.enter(Sample);
            Ok(Poll::Image(Thumbnail {
                width: 2, height: 2, source_size: SizeInt32 { Width: 2, Height: 2 }, bgra: vec![255; 16],
            }))
        }
    }

    fn window_source(handle: isize) -> Source {
        Source {
            handle,
            name: format!("Window {handle}"),
            kind: SourceKind::Window { process_id: PID, process_name: Some("app.exe".into()) },
            bounds: ScreenRect { x: 0, y: 0, width: 1280, height: 720 },
        }
    }

    fn far() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    struct Harness {
        pool: PreviewPool,
        shared: Arc<Mutex<Shared>>,
        reached: Receiver<()>,
        release: Sender<()>,
        alive: Receiver<()>,
    }

    impl Harness {
        fn new(pause: Option<Step>, deadline: Instant) -> Self {
            let shared = Arc::new(Mutex::new(Shared { steps: Vec::new(), pid: PID, active_streams: 0 }));
            let (reached_tx, reached) = mpsc::channel();
            let (release, release_rx) = mpsc::channel();
            let (alive_tx, alive) = mpsc::channel();
            let mut fake = Fake {
                shared: Arc::clone(&shared),
                pause: pause.map(|step| (step, reached_tx, release_rx)),
                _alive: alive_tx,
            };
            let pool = PreviewPool::spawn(deadline, move |admission, events| {
                serve(&mut fake, &admission, events, Duration::from_millis(10));
            });
            Self { pool, shared, reached, release, alive }
        }

        fn steps(&self) -> Vec<Step> {
            self.shared.lock().unwrap().steps.clone()
        }

        fn wait_for_exit(&self) {
            assert_eq!(self.alive.recv_timeout(WAIT), Err(RecvTimeoutError::Disconnected));
        }
    }

    #[test]
    fn only_admitted_cards_report_a_pending_preview() {
        let mut h = Harness::new(None, far());
        let sources: Vec<_> = (1..=MAX_VISIBLE_STREAMS as isize + 1).map(window_source).collect();
        let mut visible: Vec<_> = (0..=MAX_VISIBLE_STREAMS).collect();
        h.pool.set_visible(&sources, &visible, false);
        assert!(matches!(h.pool.card(0), Some(CardPreview::Status(PreviewStatus::Pending))));
        assert!(h.pool.card(MAX_VISIBLE_STREAMS).is_none());

        visible.rotate_left(1);
        h.pool.set_visible(&sources, &visible, false);
        assert!(h.pool.card(0).is_none());
        assert!(matches!(h.pool.card(MAX_VISIBLE_STREAMS), Some(CardPreview::Status(PreviewStatus::Pending))));
    }

    #[test]
    fn admitted_visible_windows_stream_concurrently_and_evict_on_scroll() {
        let mut h = Harness::new(None, far());
        let sources = vec![window_source(1), window_source(2), window_source(3)];
        h.pool.set_visible(&sources, &[0, 1], false);

        let started = Instant::now();
        while !matches!(h.pool.card(0), Some(CardPreview::Image { .. }))
            || !matches!(h.pool.card(1), Some(CardPreview::Image { .. }))
        {
            assert!(started.elapsed() < WAIT, "both visible cards must receive frames");
            h.pool.poll_updates();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(h.shared.lock().unwrap().active_streams, 2);

        // Scroll away from 0,1 to 2: streams 0 & 1 must close and 2 must stream.
        h.pool.set_visible(&sources, &[2], false);
        let started = Instant::now();
        while !matches!(h.pool.card(2), Some(CardPreview::Image { .. }))
            || h.shared.lock().unwrap().active_streams != 1
        {
            assert!(started.elapsed() < WAIT, "evicted streams must close");
            h.pool.poll_updates();
            thread::sleep(Duration::from_millis(5));
        }
        h.pool.revoke();
        h.wait_for_exit();
        assert_eq!(h.shared.lock().unwrap().active_streams, 0);
    }

    #[test]
    fn cancel_while_startup_is_paused_starts_no_capture_and_exits() {
        let mut h = Harness::new(Some(Check), far());
        let sources = vec![window_source(1)];
        h.pool.set_visible(&sources, &[0], false);
        h.reached.recv_timeout(WAIT).expect("worker reached Check");
        h.pool.revoke();
        let _ = h.release.send(());
        h.wait_for_exit();
        assert!(!h.pool.poll_updates());
        assert_eq!(h.steps(), [Check]);
        assert!(!matches!(h.pool.card(0), Some(CardPreview::Image { .. })));
    }

    #[test]
    fn cancel_during_item_creation_binds_nothing() {
        let mut h = Harness::new(Some(Item), far());
        let sources = vec![window_source(1)];
        h.pool.set_visible(&sources, &[0], false);
        h.reached.recv_timeout(WAIT).expect("worker reached Item");
        h.pool.revoke();
        let _ = h.release.send(());
        h.wait_for_exit();
        assert_eq!(h.steps(), [Check, Item, Check]);
        assert!(!matches!(h.pool.card(0), Some(CardPreview::Image { .. })));
    }

    #[test]
    fn cancel_during_prepare_closes_unstarted_stream() {
        let mut h = Harness::new(Some(Prepare), far());
        let sources = vec![window_source(1)];
        h.pool.set_visible(&sources, &[0], false);
        h.reached.recv_timeout(WAIT).expect("worker reached Prepare");
        h.pool.revoke();
        let _ = h.release.send(());
        h.wait_for_exit();
        assert_eq!(h.steps(), [Check, Item, Check, Prepare, Check, Close]);
        assert_eq!(h.shared.lock().unwrap().active_streams, 0);
    }

    #[test]
    fn cancel_during_start_closes_stream_without_sampling() {
        let mut h = Harness::new(Some(Start), far());
        let sources = vec![window_source(1)];
        h.pool.set_visible(&sources, &[0], false);
        h.reached.recv_timeout(WAIT).expect("worker reached Start");
        h.pool.revoke();
        let _ = h.release.send(());
        h.wait_for_exit();
        assert_eq!(h.steps(), [Check, Item, Check, Prepare, Check, Start, Check, Close]);
        assert_eq!(h.shared.lock().unwrap().active_streams, 0);
    }

    #[test]
    fn pid_change_during_sampling_discards_frame_and_marks_unavailable() {
        let mut h = Harness::new(Some(Sample), far());
        let sources = vec![window_source(1)];
        h.pool.set_visible(&sources, &[0], false);
        h.reached.recv_timeout(WAIT).expect("worker reached Sample");
        h.shared.lock().unwrap().pid = PID + 1;
        let _ = h.release.send(());

        let started = Instant::now();
        while !matches!(h.pool.card(0), Some(CardPreview::Status(PreviewStatus::Unavailable))) {
            assert!(started.elapsed() < WAIT, "PID change must mark card unavailable");
            h.pool.poll_updates();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!matches!(h.pool.card(0), Some(CardPreview::Image { .. })));
        h.pool.revoke();
        h.wait_for_exit();
    }

    #[test]
    fn deadline_during_startup_stops_worker_without_sampling() {
        let deadline = Instant::now() + Duration::from_millis(250);
        let mut h = Harness::new(Some(Check), deadline);
        let sources = vec![window_source(1)];
        h.pool.set_visible(&sources, &[0], false);
        h.reached.recv_timeout(WAIT).expect("worker reached Check");
        thread::sleep(Duration::from_millis(300));
        let _ = h.release.send(());
        h.wait_for_exit();
        assert_eq!(h.steps(), [Check]);
    }

    #[test]
    fn scroll_revision_bump_before_poll_reemits_blocked_status_for_retained_card() {
        let mut h = Harness::new(None, far());
        // Source 0 has a mismatched PID -> blocked -> Unavailable.
        let blocked_source = Source {
            handle: 1,
            name: "Blocked".into(),
            kind: SourceKind::Window { process_id: PID + 99, process_name: Some("other.exe".into()) },
            bounds: ScreenRect { x: 0, y: 0, width: 800, height: 600 },
        };
        let sources = vec![blocked_source, window_source(2), window_source(3)];
        h.pool.set_visible(&sources, &[0, 1], false);
        // Wait until worker processes rev 1 without calling poll_updates() on UI yet.
        let started = Instant::now();
        while h.steps().is_empty() {
            assert!(started.elapsed() < WAIT);
            thread::sleep(Duration::from_millis(5));
        }
        // Scroll so source 0 is retained while source 1 is replaced by source 2 (rev 2).
        // Rev 1's status event is stale and discarded; worker must re-emit under rev 2.
        h.pool.set_visible(&sources, &[0, 2], false);
        let started = Instant::now();
        while !matches!(h.pool.card(0), Some(CardPreview::Status(PreviewStatus::Unavailable)))
            || !matches!(h.pool.card(2), Some(CardPreview::Image { .. }))
        {
            assert!(started.elapsed() < WAIT, "retained blocked card must not stay stuck Pending");
            h.pool.poll_updates();
            thread::sleep(Duration::from_millis(5));
        }
        h.pool.revoke();
        h.wait_for_exit();
    }
}
