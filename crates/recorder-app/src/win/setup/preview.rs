//! Local WGC thumbnails only: no recorder, audio/video input device, or files.

use std::mem::{discriminant, size_of};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
};
use std::thread;
use std::time::Instant;

use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::{Capture::*, DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat}, SizeInt32};
use windows::Win32::Foundation::{COLORREF, E_FAIL, HMODULE, HWND};
use windows::Win32::Graphics::{
    Direct3D::D3D_DRIVER_TYPE_HARDWARE, Direct3D11::*, Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
    Dxgi::{DXGI_ERROR_WAS_STILL_DRAWING, IDXGIDevice, Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC}}, Gdi::*,
};
use windows::Win32::System::WinRT::{
    Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
    Graphics::Capture::IGraphicsCaptureItemInterop, RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
};
use windows::Win32::UI::Controls::DRAWITEMSTRUCT;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowDisplayAffinity, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
};
use windows::core::{Error, Interface, PCWSTR, Result, w};

use crate::sources::{Source, SourceKind};

pub(super) const TICK_MS: u32 = 250;

#[derive(Clone, Copy)]
enum Target {
    Display(isize),
    Window(isize, u32),
}

impl Target {
    fn blocked(self) -> Option<Picture> {
        // SAFETY: these are queries only. Invalid handles or a changed PID are not captured.
        unsafe {
            match self {
                Self::Display(handle) => {
                    let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                    (!GetMonitorInfoW(HMONITOR(handle as *mut _), &mut monitor).as_bool()).then_some(Picture::Unavailable)
                }
                Self::Window(handle, pid) => {
                    let hwnd = HWND(handle as *mut _);
                    let mut actual_pid = 0;
                    if GetWindowThreadProcessId(hwnd, Some(&mut actual_pid)) == 0 || pid != actual_pid {
                        return Some(Picture::Unavailable);
                    }
                    if IsIconic(hwnd).as_bool() {
                        return Some(Picture::Minimized);
                    }
                    let mut cloaked = 0u32;
                    let mut affinity = 0u32;
                    let hidden = !IsWindowVisible(hwnd).as_bool()
                        || (DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4).is_ok() && cloaked != 0)
                        || (GetWindowDisplayAffinity(hwnd, &mut affinity).is_ok() && affinity != 0);
                    hidden.then_some(Picture::Unavailable)
                }
            }
        }
    }

    fn item(self) -> Result<GraphicsCaptureItem> {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // SAFETY: WGC validates the handle and enforces the OS capture policy.
        unsafe {
            match self {
                Self::Display(handle) => interop.CreateForMonitor(HMONITOR(handle as *mut _)),
                Self::Window(handle, _) => interop.CreateForWindow(HWND(handle as *mut _)),
            }
        }
    }
}

struct Thumbnail {
    width: i32,
    height: i32,
    bgra: Vec<u8>,
}

enum Picture {
    NoSelection,
    AudioOnly,
    Unavailable,
    Minimized,
    Image(Thumbnail),
}

impl Picture {
    fn label(&self) -> PCWSTR {
        match self {
            Self::NoSelection => w!("Select a display or window to preview"),
            Self::AudioOnly => w!("No preview for audio-only recording"),
            Self::Unavailable => w!("Preview unavailable"),
            Self::Minimized => w!("Preview unavailable: window is minimized"),
            Self::Image(_) => w!("Live source thumbnail"),
        }
    }
}

type Job = (u64, Option<Target>);

/// Which preview job may still bind a capture or return pixels. Shared with the
/// worker, which checks it at every WGC boundary; the UI never waits for it.
pub(super) struct Admission {
    revision: AtomicU64,
    closed: AtomicBool,
    deadline: Instant,
}

impl Admission {
    fn admits(&self, revision: u64) -> bool {
        !self.closed.load(Ordering::SeqCst)
            && self.revision.load(Ordering::SeqCst) == revision
            && Instant::now() < self.deadline
    }
}

pub(super) struct Preview {
    job: Job,
    picture: Picture,
    admission: Arc<Admission>,
    requests: Option<SyncSender<Job>>,
    results: Receiver<Option<Picture>>,
    // One job may be in flight, with one result slot. No backlog of frames or selections.
    in_flight: Option<u64>,
    sent: Option<u64>,
}

impl Preview {
    /// No job is admitted at or after the picker's `deadline`.
    pub(super) fn new(deadline: Instant) -> Self {
        Self::spawn(deadline, work)
    }

    fn spawn<W>(deadline: Instant, worker: W) -> Self
    where
        W: FnOnce(Receiver<Job>, SyncSender<Option<Picture>>, Arc<Admission>) + Send + 'static,
    {
        let (requests, jobs) = mpsc::sync_channel(0);
        let (pictures, results) = mpsc::sync_channel(1);
        let admission = Arc::new(Admission { revision: AtomicU64::new(0), closed: AtomicBool::new(false), deadline });
        let shared = Arc::clone(&admission);
        let started = thread::Builder::new().name("setup-preview".into()).spawn(move || worker(jobs, pictures, shared));
        Self {
            job: (0, None), picture: Picture::NoSelection, admission, requests: started.ok().map(|_| requests),
            results, in_flight: None, sent: None,
        }
    }

    /// Permanently withdraws admission (Cancel, Start, close, timeout) without
    /// waiting for the worker.
    pub(super) fn revoke(&self) {
        self.admission.closed.store(true, Ordering::SeqCst);
    }

    pub(super) fn select(&mut self, source: Option<&Source>, picker_excluded: bool) -> PCWSTR {
        let (target, picture) = match source.map(|source| (source.handle, &source.kind)) {
            Some((handle, SourceKind::Monitor { .. })) if picker_excluded => (Some(Target::Display(handle)), Picture::Unavailable),
            Some((handle, SourceKind::Window { process_id, .. })) => (Some(Target::Window(handle, *process_id)), Picture::Unavailable),
            Some((_, SourceKind::AudioOnly { .. })) => (None, Picture::AudioOnly),
            Some(_) => (None, Picture::Unavailable),
            None => (None, Picture::NoSelection),
        };
        self.job = (self.job.0 + 1, target);
        self.admission.revision.store(self.job.0, Ordering::SeqCst);
        self.picture = picture;
        self.picture.label()
    }

    pub(super) fn tick(&mut self) -> Option<PCWSTR> {
        if self.admission.closed.load(Ordering::SeqCst) || Instant::now() >= self.admission.deadline {
            // Closing the channel ends the worker and its stream; nothing waits for it.
            self.requests = None;
            return None;
        }
        let requests = self.requests.as_ref()?;
        let mut changed = None;
        if let Some(version) = self.in_flight {
            match self.results.try_recv() {
                Ok(result) => {
                    self.in_flight = None;
                    if version == self.job.0 && let Some(picture) = result {
                        // Avoid repainting a static placeholder at the capture cadence.
                        if discriminant(&self.picture) != discriminant(&picture) || matches!(picture, Picture::Image(_)) {
                            self.picture = picture;
                            changed = Some(self.picture.label());
                        }
                    }
                }
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => {
                    self.requests = None;
                    if self.job.1.is_some() {
                        self.picture = Picture::Unavailable;
                        return Some(self.picture.label());
                    }
                    return None;
                }
            }
        }
        if self.job.1.is_some() || self.sent.is_some_and(|version| version != self.job.0) {
            match requests.try_send(self.job) {
                Ok(()) => {
                    self.in_flight = Some(self.job.0);
                    self.sent = Some(self.job.0);
                }
                Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Disconnected(_)) => self.requests = None,
            }
        }
        changed
    }

    pub(super) fn draw(&self, item: &DRAWITEMSTRUCT) {
        let rect = item.rcItem;
        // SAFETY: the HDC and item are provided by WM_DRAWITEM. GDI only reads the thumbnail slice.
        unsafe {
            FillRect(item.hDC, &rect, GetSysColorBrush(COLOR_WINDOW));
            if let Picture::Image(frame) = &self.picture {
                let (width, height) = fit(frame.width, frame.height, rect.right - rect.left, rect.bottom - rect.top);
                let x = rect.left + (rect.right - rect.left - width) / 2;
                let y = rect.top + (rect.bottom - rect.top - height) / 2;
                let info = BITMAPINFO { bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: frame.width, biHeight: -frame.height,
                    biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default()
                }, ..Default::default() };
                StretchDIBits(item.hDC, x, y, width, height, 0, 0, frame.width, frame.height,
                    Some(frame.bgra.as_ptr().cast()), &info, DIB_RGB_COLORS, SRCCOPY);
            } else {
                let mut text = [0; 96];
                let len = GetWindowTextW(item.hwndItem, &mut text) as usize;
                let background = SetBkMode(item.hDC, TRANSPARENT);
                let foreground = SetTextColor(item.hDC, COLORREF(GetSysColor(COLOR_WINDOWTEXT)));
                let mut text_rect = rect;
                DrawTextW(item.hDC, &mut text[..len], &mut text_rect, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX);
                SetTextColor(item.hDC, foreground);
                let _ = SetBkMode(item.hDC, BACKGROUND_MODE(background as u32));
            }
        }
    }
}

impl Drop for Preview {
    /// WM_DESTROY backstop: revoke, then drop the request channel. The worker is never joined.
    fn drop(&mut self) {
        self.revoke();
    }
}

fn fit(width: i32, height: i32, max_width: i32, max_height: i32) -> (i32, i32) {
    if max_width * height <= max_height * width {
        (max_width, (max_width * height / width).max(1))
    } else {
        ((max_height * width / height).max(1), max_height)
    }
}

fn work(jobs: Receiver<Job>, pictures: SyncSender<Option<Picture>>, admission: Arc<Admission>) {
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: paired with the successful RoInitialize on this thread.
            unsafe { RoUninitialize() };
        }
    }
    // SAFETY: this dedicated thread has not entered an apartment.
    if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_err() {
        return;
    }
    let _apartment = Apartment;
    // Dropped (streams first, then the device) before the apartment.
    let mut capture = Wgc { device: None };
    serve(&mut capture, &admission, jobs, pictures);
}

/// The capture boundary used by the worker: WGC in the app, a fake in tests.
trait Capture {
    type Item;
    type Stream;
    /// HWND, PID, visibility, cloak and display-affinity checks.
    fn blocked(&mut self, target: Target) -> Option<Picture>;
    fn item(&mut self, target: Target) -> Result<Self::Item>;
    /// Builds a stopped session; dropping the stream closes it.
    fn prepare(&mut self, item: Self::Item) -> Result<Self::Stream>;
    fn start(&mut self, stream: &mut Self::Stream) -> Result<()>;
    fn poll(&mut self, stream: &mut Self::Stream) -> Result<Poll>;
}

fn serve<C: Capture>(capture: &mut C, admission: &Admission, jobs: Receiver<Job>, pictures: SyncSender<Option<Picture>>) {
    let mut version = None;
    let mut stream = None;
    for (revision, target) in jobs {
        let picture = match target {
            None => {
                stream = None;
                version = None;
                None
            }
            Some(target) => Gate { admission, revision, target }.step(capture, &mut version, &mut stream),
        };
        if pictures.try_send(picture).is_err() {
            break; // the dialog was destroyed
        }
    }
}

enum Bind<S> {
    Bound(S),
    Failed,
    Refused(Option<Picture>),
}

struct Gate<'a> {
    admission: &'a Admission,
    revision: u64,
    target: Target,
}

impl Gate<'_> {
    /// Binds on a new revision (once; a failed bind is not retried), then samples.
    fn step<C: Capture>(&self, capture: &mut C, version: &mut Option<u64>, stream: &mut Option<C::Stream>) -> Option<Picture> {
        if let Some(refused) = self.refuse(capture) {
            *stream = None;
            *version = None;
            return refused;
        }
        if *version != Some(self.revision) {
            drop(stream.take());
            *version = Some(self.revision);
            match self.bind(capture) {
                Bind::Bound(bound) => *stream = Some(bound),
                Bind::Failed => {}
                Bind::Refused(refused) => {
                    *version = None;
                    return refused;
                }
            }
        }
        match stream.as_mut().map(|stream| capture.poll(stream)) {
            Some(Ok(Poll::Static)) => None,
            // Revalidate after sampling: a revoked or changed target never shows pixels.
            Some(Ok(Poll::Image(frame))) => match self.refuse(capture) {
                None => Some(Picture::Image(frame)),
                Some(refused) => {
                    *stream = None;
                    *version = None;
                    refused
                }
            },
            Some(Ok(Poll::Resized)) => {
                // Reopen for the new size on the next tick, never show old pixels.
                *stream = None;
                *version = None;
                Some(Picture::Unavailable)
            }
            _ => {
                *stream = None;
                Some(Picture::Unavailable)
            }
        }
    }

    /// `Some(None)` once Cancel, Start, close, the deadline or a newer selection
    /// revoked this job; `Some(placeholder)` if the HWND, PID, visibility, cloak
    /// or display affinity no longer qualify.
    fn refuse<C: Capture>(&self, capture: &mut C) -> Option<Option<Picture>> {
        let blocked = capture.blocked(self.target);
        if !self.admission.admits(self.revision) {
            return Some(None);
        }
        blocked.map(Some)
    }

    /// Called right after `refuse` passed. A WinRT call that was already admitted
    /// cannot be preempted, so each is rechecked as soon as it returns and its
    /// result is closed (dropped) before the next call if refused.
    fn bind<C: Capture>(&self, capture: &mut C) -> Bind<C::Stream> {
        let Ok(item) = capture.item(self.target) else { return Bind::Failed };
        if let Some(refused) = self.refuse(capture) {
            return Bind::Refused(refused);
        }
        let Ok(mut stream) = capture.prepare(item) else { return Bind::Failed };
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

    fn blocked(&mut self, target: Target) -> Option<Picture> {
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
}

impl Device {
    fn new() -> Result<Self> {
        let (mut device, mut context) = (None, None);
        // SAFETY: all output pointers are writable locals; this context is worker-owned.
        unsafe {
            D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context))?;
            let device = device.ok_or(E_FAIL)?;
            let context = context.ok_or(E_FAIL)?;
            let dxgi: IDXGIDevice = device.cast()?;
            let winrt = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
            Ok(Self { device, context, winrt })
        }
    }
}

struct Stream {
    item: GraphicsCaptureItem,
    closed: Arc<AtomicBool>,
    closed_token: Option<i64>,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    staging: ID3D11Texture2D,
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
        // Bound both GPU readback and sampling (one staging texture and one pool slot).
        if size.Width <= 0 || size.Height <= 0 || i64::from(size.Width) * i64::from(size.Height) > 16_777_216 {
            return Err(E_FAIL.into());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.Width as u32, Height: size.Height as u32, MipLevels: 1, ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut staging = None;
        // SAFETY: the descriptor is initialized and the out pointer is a writable local.
        unsafe { device.device.CreateTexture2D(&desc, None, Some(&mut staging))? };
        let staging = staging.ok_or(E_FAIL)?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device.winrt, DirectXPixelFormat::B8G8R8A8UIntNormalized, 1, size)?;
        let session = match pool.CreateCaptureSession(&item) {
            Ok(session) => session,
            Err(error) => {
                let _ = pool.Close();
                return Err(error);
            }
        };
        let closed = Arc::new(AtomicBool::new(false));
        let mut capture = Self {
            item, closed: Arc::clone(&closed), closed_token: None, pool, session, staging, size,
            pending_readback: false,
        };
        capture.closed_token = Some(capture.item.Closed(&TypedEventHandler::new(move |_, _| {
            closed.store(true, Ordering::Relaxed);
            Ok(())
        }))?);
        let _ = capture.session.SetIsCursorCaptureEnabled(false);
        // Where Windows exposes it, bound the producer cadence as well as readback.
        let _ = capture.session.SetMinUpdateInterval(TimeSpan { Duration: i64::from(TICK_MS) * 10_000 });
        Ok(capture)
    }

    fn poll(&mut self, device: &Device) -> Result<Poll> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(E_FAIL.into());
        }
        if !self.pending_readback {
            let frame = match self.pool.TryGetNextFrame() {
                // The Windows projection reports a null frame (nothing new) as Error::empty.
                Err(error) if error.code() == Error::empty().code() => return Ok(Poll::Static),
                result => result?,
            };
            let staged = self.stage(device, &frame);
            frame.Close()?;
            if !staged? {
                return Ok(Poll::Resized);
            }
            self.pending_readback = true;
        }
        self.sample(device)
    }

    fn stage(&self, device: &Device, frame: &Direct3D11CaptureFrame) -> Result<bool> {
        if frame.ContentSize()? != self.size {
            return Ok(false);
        }
        let surface: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        // SAFETY: the frame and staging texture have the same size, format and device;
        // only this worker uses the context. Submit the copy before polling the readback.
        unsafe {
            let texture: ID3D11Texture2D = surface.GetInterface()?;
            device.context.CopyResource(&self.staging, &texture);
            device.context.Flush();
        }
        Ok(true)
    }

    fn sample(&mut self, device: &Device) -> Result<Poll> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let (source_width, source_height) = (self.size.Width as usize, self.size.Height as usize);
        let (width, height) = fit(self.size.Width, self.size.Height, self.size.Width.min(320), self.size.Height.min(180));
        let mut bgra = vec![0; width as usize * height as usize * 4];
        // SAFETY: the staging texture belongs to this context. Every successful
        // Map is followed by Unmap before polling another copy.
        unsafe {
            match device.context.Map(&self.staging, 0, D3D11_MAP_READ,
                D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut mapped))
            {
                Err(error) if error.code() == DXGI_ERROR_WAS_STILL_DRAWING => return Ok(Poll::Static),
                result => result?,
            }
            self.pending_readback = false;
            let pitch = mapped.RowPitch as usize;
            let valid = !mapped.pData.is_null() && pitch >= source_width * 4;
            if valid {
                let pixels = mapped.pData.cast::<u8>();
                for y in 0..height as usize {
                    let row = pixels.add((y * source_height / height as usize) * pitch);
                    for x in 0..width as usize {
                        let offset = (y * width as usize + x) * 4;
                        let pixel = row.add((x * source_width / width as usize) * 4);
                        std::ptr::copy_nonoverlapping(pixel, bgra.as_mut_ptr().add(offset), 4);
                    }
                }
            }
            device.context.Unmap(&self.staging, 0);
            if !valid {
                return Err(E_FAIL.into());
            }
        }
        Ok(Poll::Image(Thumbnail { width, height, bgra }))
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
    use std::sync::Mutex;
    use std::sync::mpsc::{RecvTimeoutError, Sender};
    use std::time::Duration;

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
    }

    /// Records every boundary call; pauses once inside the chosen call, like a
    /// WinRT call that cannot be preempted.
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
                reached.send(()).unwrap();
                release.recv().unwrap();
            }
        }
    }

    struct FakeStream(Arc<Mutex<Shared>>);

    impl Drop for FakeStream {
        fn drop(&mut self) {
            self.0.lock().unwrap().steps.push(Close);
        }
    }

    impl Capture for Fake {
        type Item = ();
        type Stream = FakeStream;

        fn blocked(&mut self, target: Target) -> Option<Picture> {
            self.enter(Check);
            let pid = self.shared.lock().unwrap().pid;
            (!matches!(target, Target::Window(_, expected) if expected == pid)).then_some(Picture::Unavailable)
        }

        fn item(&mut self, _target: Target) -> Result<()> {
            self.enter(Item);
            Ok(())
        }

        fn prepare(&mut self, (): ()) -> Result<FakeStream> {
            self.enter(Prepare);
            Ok(FakeStream(Arc::clone(&self.shared)))
        }

        fn start(&mut self, _stream: &mut FakeStream) -> Result<()> {
            self.enter(Start);
            Ok(())
        }

        fn poll(&mut self, _stream: &mut FakeStream) -> Result<Poll> {
            self.enter(Sample);
            Ok(Poll::Image(Thumbnail { width: 1, height: 1, bgra: vec![0; 4] }))
        }
    }

    fn window() -> Source {
        Source {
            handle: 1, name: "Fake window".into(), kind: SourceKind::Window { process_id: PID, process_name: None },
            bounds: ScreenRect { x: 0, y: 0, width: 1, height: 1 },
        }
    }

    fn far() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    struct Harness {
        preview: Preview,
        shared: Arc<Mutex<Shared>>,
        reached: Receiver<()>,
        release: Sender<()>,
        alive: Receiver<()>,
    }

    impl Harness {
        fn new(pause: Step, deadline: Instant) -> Self {
            let shared = Arc::new(Mutex::new(Shared { steps: Vec::new(), pid: PID }));
            let (reached_tx, reached) = mpsc::channel();
            let (release, release_rx) = mpsc::channel();
            let (alive_tx, alive) = mpsc::channel();
            let mut fake = Fake { shared: Arc::clone(&shared), pause: Some((pause, reached_tx, release_rx)), _alive: alive_tx };
            let preview = Preview::spawn(deadline, move |jobs, pictures, admission| serve(&mut fake, &admission, jobs, pictures));
            Self { preview, shared, reached, release, alive }
        }

        /// Selects a capturable window and waits until the worker is paused in the chosen call.
        fn start(&mut self) {
            self.preview.select(Some(&window()), false);
            let started = Instant::now();
            while self.preview.in_flight.is_none() {
                assert!(started.elapsed() < WAIT, "the worker never accepted the job");
                assert!(self.preview.tick().is_none());
                thread::sleep(Duration::from_millis(1));
            }
            self.reached.recv_timeout(WAIT).expect("the worker never reached the pause");
        }

        /// Releases the pause and returns the worker's own answer, before UI filtering.
        fn resume(&mut self) -> Option<Picture> {
            self.release.send(()).unwrap();
            let result = self.preview.results.recv_timeout(WAIT).expect("the worker never answered");
            self.preview.in_flight = None;
            result
        }

        fn steps(&self) -> Vec<Step> {
            self.shared.lock().unwrap().steps.clone()
        }

        /// Once revoked the UI sends nothing more and the worker exits by itself; nobody joins it.
        fn assert_worker_exits_without_image(&mut self) {
            assert!(self.preview.tick().is_none());
            assert!(!matches!(self.preview.picture, Picture::Image(_)));
            assert_eq!(self.alive.recv_timeout(WAIT), Err(RecvTimeoutError::Disconnected));
            assert_eq!(self.steps().iter().filter(|step| **step == Sample).count(), 0);
        }
    }

    #[test]
    fn admitted_window_starts_capture_once_and_returns_an_image() {
        let mut h = Harness::new(Check, far());
        h.start();
        assert!(matches!(h.resume(), Some(Picture::Image(_))));
        assert_eq!(h.steps().iter().filter(|step| **step == Start).count(), 1);
    }

    #[test]
    fn cancel_while_startup_is_paused_starts_no_capture_and_returns_no_image() {
        let mut h = Harness::new(Check, far());
        h.start();
        h.preview.revoke();
        assert!(h.resume().is_none());
        assert_eq!(h.steps(), [Check]);
        h.assert_worker_exits_without_image();
    }

    #[test]
    fn reselect_while_startup_is_paused_starts_no_capture_and_returns_no_image() {
        let mut h = Harness::new(Check, far());
        h.start();
        h.preview.select(None, false);
        assert!(h.resume().is_none());
        let started = Instant::now();
        while h.preview.sent != Some(2) || h.preview.in_flight.is_some() {
            assert!(started.elapsed() < WAIT, "the new selection was never applied");
            h.preview.tick();
            thread::sleep(Duration::from_millis(1));
        }
        assert!(matches!(h.preview.picture, Picture::NoSelection));
        assert_eq!(h.steps(), [Check]);
    }

    #[test]
    fn deadline_while_startup_is_paused_starts_no_capture_and_returns_no_image() {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut h = Harness::new(Check, deadline);
        h.start();
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
        assert!(Instant::now() >= deadline);
        assert!(h.resume().is_none());
        assert_eq!(h.steps(), [Check]);
        h.assert_worker_exits_without_image();
    }

    #[test]
    fn cancel_during_item_creation_binds_nothing() {
        let mut h = Harness::new(Item, far());
        h.start();
        h.preview.revoke();
        assert!(h.resume().is_none());
        assert_eq!(h.steps(), [Check, Item, Check]);
        h.assert_worker_exits_without_image();
    }

    #[test]
    fn pid_change_before_binding_starts_no_capture() {
        for (pause, expected) in [(Item, vec![Check, Item, Check]), (Prepare, vec![Check, Item, Check, Prepare, Check, Close])] {
            let mut h = Harness::new(pause, far());
            h.start();
            h.shared.lock().unwrap().pid = PID + 1;
            assert!(matches!(h.resume(), Some(Picture::Unavailable)), "{pause:?}");
            assert_eq!(h.steps(), expected, "{pause:?}");
        }
    }

    #[test]
    fn cancel_during_start_capture_closes_it_at_once_without_an_image() {
        // A StartCapture already in progress cannot be preempted: it is closed right after it returns.
        let mut h = Harness::new(Start, far());
        h.start();
        h.preview.revoke();
        assert!(h.resume().is_none());
        assert_eq!(h.steps(), [Check, Item, Check, Prepare, Check, Start, Check, Close]);
        h.assert_worker_exits_without_image();
    }

    #[test]
    fn pid_change_before_returning_pixels_discards_the_image() {
        let mut h = Harness::new(Sample, far());
        h.start();
        h.shared.lock().unwrap().pid = PID + 1;
        assert!(matches!(h.resume(), Some(Picture::Unavailable)));
        assert_eq!(h.steps(), [Check, Item, Check, Prepare, Check, Start, Check, Sample, Check, Close]);
    }
}
