//! WASAPI backend: one capture thread per source, each with its own COM
//! apartment (MTA), shared-mode event-driven `IAudioClient`.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, EDataFlow, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows_core::{HRESULT, IUnknown, Interface, Ref, implement};

use crate::timeline::{SharedClock, Timeline};
use crate::{
    AudioError, AudioEvent, AudioSource, CaptureSource, MixFormat, require_process_loopback,
    samples_to_f32, validate_sources,
};

type Callback = dyn Fn(AudioEvent) + Send + Sync;

/// Requested shared-mode buffer: 200 ms in 100-ns units.
const BUFFER_HNS: i64 = 2_000_000;
/// Wake-up bound so `stop()` is honoured even if no packet event arrives.
const WAIT_MS: u32 = 50;
/// Format requested from the process loopback device (it has no mix format).
const APP_RATE: u32 = 48_000;
const APP_CHANNELS: u16 = 2;
const E_NOTFOUND: HRESULT = HRESULT(0x8007_0490_u32 as i32);
/// Longest `stop()` waits for capture threads (e.g. behind a blocked callback).
const STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// Running capture of one or more sources. Chunks and failures reach the
/// callback on the sources' capture threads; keep it short.
pub struct AudioCapture {
    timeline: Arc<Timeline>,
    stop: Arc<AtomicBool>,
    workers: Vec<Worker>,
}

struct Worker {
    handle: JoinHandle<()>,
    /// Disconnects when the thread has finished.
    done: mpsc::Receiver<()>,
}

impl AudioCapture {
    /// Starts every source or none: if one fails to open, the others are
    /// stopped and its error is returned.
    pub fn start<F>(sources: &[CaptureSource], clock: SharedClock, callback: F) -> Result<Self, AudioError>
    where
        F: Fn(AudioEvent) + Send + Sync + 'static,
    {
        validate_sources(sources)?;
        let callback: Arc<Callback> = Arc::new(callback);
        let mut capture = Self {
            timeline: Arc::new(Timeline::new(clock)),
            stop: Arc::new(AtomicBool::new(false)),
            workers: Vec::new(),
        };
        for &source in sources {
            let (ready_tx, ready_rx) = mpsc::channel();
            let (done_tx, done) = mpsc::channel::<()>();
            let (timeline, callback, stop) =
                (capture.timeline.clone(), callback.clone(), capture.stop.clone());
            let handle = thread::Builder::new()
                .name(format!("audio-{:?}", source.audio_source()))
                .spawn(move || {
                    let _done = done_tx; // dropped last, after COM teardown
                    capture_thread(source, &timeline, &*callback, &stop, ready_tx)
                })
                .map_err(|e| AudioError::Io(e.to_string()))?;
            capture.workers.push(Worker { handle, done });
            // On error, dropping `capture` stops and joins the started threads.
            ready_rx.recv().unwrap_or_else(|_| Err(os_message("capture thread", "exited early")))?;
        }
        Ok(capture)
    }

    /// Pauses the shared clock. When it returns, no chunk is being delivered
    /// and none will be until `resume` (packets captured during the pause are
    /// dropped even if read later). It waits for callbacks in progress; called
    /// from a callback it only pauses the clock.
    pub fn pause(&self) {
        self.timeline.pause_now();
    }

    pub fn resume(&self) {
        self.timeline.resume(Instant::now());
    }

    /// Muted application/system sources keep delivering chunks of equal length
    /// filled with silence. The microphone is never muted (ignored).
    pub fn set_muted(&self, source: AudioSource, muted: bool) {
        self.timeline.set_muted(source, muted);
    }

    /// Stops every source: no chunk is delivered once this begins, apart from
    /// callbacks already running. Waits up to `STOP_TIMEOUT` (1 s) for the
    /// capture threads; a thread still blocked in its callback after that is
    /// detached and exits when the callback returns. Safe to call from the
    /// callback (that thread is detached, not joined).
    pub fn stop(self) {}
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.timeline.close();
        let current = thread::current().id();
        let deadline = Instant::now() + STOP_TIMEOUT;
        for worker in self.workers.drain(..) {
            if worker.handle.thread().id() == current {
                continue; // stop() from our own callback: never join ourselves
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if !matches!(worker.done.recv_timeout(left), Err(mpsc::RecvTimeoutError::Timeout)) {
                let _ = worker.handle.join();
            }
        }
    }
}

fn capture_thread(
    source: CaptureSource,
    timeline: &Timeline,
    callback: &Callback,
    stop: &AtomicBool,
    ready: mpsc::Sender<Result<(), AudioError>>,
) {
    let kind = source.audio_source();
    // Declared first so COM is uninitialised after the stream is released.
    let _com = match Com::init() {
        Ok(com) => com,
        Err(error) => return drop(ready.send(Err(error))),
    };
    let stream = match Stream::open(source) {
        Ok(stream) => stream,
        Err(error) => return drop(ready.send(Err(error))),
    };
    let _ = ready.send(Ok(()));
    if let Err(error) = stream.run(kind, timeline, callback, stop)
        && !stop.load(Ordering::Relaxed)
    {
        callback(AudioEvent::Failed { source: kind, error });
    }
}

fn os(context: &'static str, source: AudioSource) -> impl Fn(windows_core::Error) -> AudioError {
    move |e| {
        let code = e.code();
        if code == AUDCLNT_E_DEVICE_INVALIDATED {
            AudioError::DeviceLost(source)
        } else if code == E_NOTFOUND {
            AudioError::NoDevice(source)
        } else {
            AudioError::Os { context, code: code.0, message: e.message() }
        }
    }
}

fn os_message(context: &'static str, message: &str) -> AudioError {
    AudioError::Os { context, code: 0, message: message.to_owned() }
}

struct Com;

impl Com {
    fn init() -> Result<Self, AudioError> {
        // SAFETY: first COM call on this freshly spawned thread; balanced by
        // CoUninitialize in Drop only when it succeeded.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|e| AudioError::Os { context: "CoInitializeEx", code: e.code().0, message: e.message() })?;
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: balances the successful CoInitializeEx on this thread.
        unsafe { CoUninitialize() }
    }
}

struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateEventW and is owned only here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

// Field order is drop order: the service interface is released before its
// client, and the event handle after both.
struct Stream {
    capture: IAudioCaptureClient,
    client: IAudioClient,
    keepalive: Option<SilentRender>,
    format: MixFormat,
    event: Event,
}

impl Stream {
    fn open(source: CaptureSource) -> Result<Self, AudioError> {
        let kind = source.audio_source();
        let err = |context| os(context, kind);
        // SAFETY: COM calls on a thread with COM initialised; the format bytes
        // outlive Initialize, which copies them.
        unsafe {
            let (client, raw_format, flags, keepalive) = match source {
                CaptureSource::Microphone => {
                    let device = default_device(eCapture, kind)?;
                    let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(err("IMMDevice::Activate"))?;
                    let format = mix_format(&client, kind)?;
                    (client, format, 0, None)
                }
                CaptureSource::SystemMix => {
                    let device = default_device(eRender, kind)?;
                    let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(err("IMMDevice::Activate"))?;
                    let format = mix_format(&client, kind)?;
                    (client, format, AUDCLNT_STREAMFLAGS_LOOPBACK, Some(SilentRender::start(&device, kind)?))
                }
                CaptureSource::Application { process_id } => {
                    require_process_loopback(os_build())?;
                    let client = activate_process_loopback(process_id, kind)?;
                    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
                    (client, pcm16_format(APP_RATE, APP_CHANNELS), flags, None)
                }
            };
            let format = MixFormat::parse(&raw_format)?;
            let event = Event(CreateEventW(None, false, false, None).map_err(err("CreateEventW"))?);
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    BUFFER_HNS,
                    0,
                    raw_format.as_ptr().cast::<WAVEFORMATEX>(),
                    None,
                )
                .map_err(err("IAudioClient::Initialize"))?;
            client.SetEventHandle(event.0).map_err(err("SetEventHandle"))?;
            let capture: IAudioCaptureClient = client.GetService().map_err(err("GetService"))?;
            client.Start().map_err(err("IAudioClient::Start"))?;
            Ok(Self { client, capture, format, keepalive, event })
        }
    }

    fn run(&self, kind: AudioSource, timeline: &Timeline, callback: &Callback, stop: &AtomicBool) -> Result<(), AudioError> {
        let err = |context| os(context, kind);
        let (rate, channels) = (self.format.sample_rate, self.format.channels);
        while !stop.load(Ordering::Relaxed) {
            // SAFETY: the event handle is valid for the lifetime of `self`.
            if unsafe { WaitForSingleObject(self.event.0, WAIT_MS) } == WAIT_FAILED {
                return Err(os_message("WaitForSingleObject", "wait failed"));
            }
            if let Some(keepalive) = &self.keepalive {
                keepalive.top_up(kind)?;
            }
            // SAFETY: COM calls on the thread that created the client; the
            // buffer is only read between GetBuffer and ReleaseBuffer.
            unsafe {
                // Checking `stop` here keeps a slow callback from pinning the
                // thread in an ever-growing backlog.
                while !stop.load(Ordering::Relaxed)
                    && self.capture.GetNextPacketSize().map_err(err("GetNextPacketSize"))? > 0
                {
                    let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut(), 0u32, 0u32, 0u64);
                    self.capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))
                        .map_err(err("GetBuffer"))?;
                    let captured_at = capture_instant(qpc, flags, frames, rate);
                    let samples = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        vec![0.0; frames as usize * usize::from(channels)]
                    } else {
                        // SAFETY: WASAPI guarantees `frames` whole frames at `data`.
                        let bytes = std::slice::from_raw_parts(data, frames as usize * self.format.block_align());
                        samples_to_f32(bytes, self.format.sample)
                    };
                    self.capture.ReleaseBuffer(frames).map_err(err("ReleaseBuffer"))?;
                    timeline.deliver(kind, rate, channels, samples, captured_at, |chunk| {
                        callback(AudioEvent::Chunk(chunk))
                    });
                }
            }
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: stopping a started client on its own thread.
        let _ = unsafe { self.client.Stop() };
    }
}

/// Plays silence to the render endpoint so system loopback keeps delivering
/// packets (WASAPI loopback goes quiet when nothing renders), which keeps the
/// audio timeline continuous.
struct SilentRender {
    render: IAudioRenderClient, // released before its client
    client: IAudioClient,
    buffer_frames: u32,
}

impl SilentRender {
    /// SAFETY: call on a thread with COM initialised.
    unsafe fn start(device: &IMMDevice, kind: AudioSource) -> Result<Self, AudioError> {
        let err = |context| os(context, kind);
        // SAFETY: COM calls on an initialised thread; format bytes outlive Initialize.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(err("IMMDevice::Activate"))?;
            let format = mix_format(&client, kind)?;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_HNS, 0, format.as_ptr().cast(), None)
                .map_err(err("render Initialize"))?;
            let buffer_frames = client.GetBufferSize().map_err(err("GetBufferSize"))?;
            let render: IAudioRenderClient = client.GetService().map_err(err("GetService"))?;
            let keepalive = Self { render, client, buffer_frames };
            keepalive.top_up(kind)?;
            keepalive.client.Start().map_err(err("render Start"))?;
            Ok(keepalive)
        }
    }

    fn top_up(&self, kind: AudioSource) -> Result<(), AudioError> {
        let err = |context| os(context, kind);
        // SAFETY: COM calls on the creating thread; the buffer is released
        // with the SILENT flag, so its contents are never read.
        unsafe {
            let padding = self.client.GetCurrentPadding().map_err(err("GetCurrentPadding"))?;
            let free = self.buffer_frames.saturating_sub(padding);
            if free > 0 {
                self.render.GetBuffer(free).map_err(err("render GetBuffer"))?;
                self.render
                    .ReleaseBuffer(free, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                    .map_err(err("render ReleaseBuffer"))?;
            }
        }
        Ok(())
    }
}

impl Drop for SilentRender {
    fn drop(&mut self) {
        // SAFETY: stopping a started client on its own thread.
        let _ = unsafe { self.client.Stop() };
    }
}

/// SAFETY: call on a thread with COM initialised.
unsafe fn default_device(flow: EDataFlow, kind: AudioSource) -> Result<IMMDevice, AudioError> {
    // SAFETY: plain COM calls; see function contract.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(os("CoCreateInstance", kind))?;
        enumerator.GetDefaultAudioEndpoint(flow, eConsole).map_err(os("GetDefaultAudioEndpoint", kind))
    }
}

/// Copies the client's mix format (WAVEFORMATEX plus extension) out of COM memory.
/// SAFETY: call on a thread with COM initialised.
unsafe fn mix_format(client: &IAudioClient, kind: AudioSource) -> Result<Vec<u8>, AudioError> {
    // SAFETY: GetMixFormat returns a CoTaskMem block holding a WAVEFORMATEX
    // followed by `cbSize` extension bytes; it is copied, then freed once.
    unsafe {
        let ptr = client.GetMixFormat().map_err(os("GetMixFormat", kind))?;
        let header = std::slice::from_raw_parts(ptr.cast::<u8>(), size_of::<WAVEFORMATEX>());
        let extra = usize::from(u16::from_le_bytes([header[16], header[17]]));
        let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), header.len() + extra).to_vec();
        CoTaskMemFree(Some(ptr.cast::<c_void>()));
        Ok(bytes)
    }
}

/// Maps a packet's device capture time (QPC, 100-ns units, from GetBuffer)
/// onto `Instant`, so queueing delay before the read does not shift it.
/// Falls back to "now minus packet length" if the device flags no timestamp.
fn capture_instant(qpc_position: u64, flags: u32, frames: u32, rate: u32) -> Instant {
    let now = Instant::now();
    let fallback = || {
        now.checked_sub(Duration::from_secs_f64(f64::from(frames) / f64::from(rate)))
            .unwrap_or(now)
    };
    if qpc_position == 0 || flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
        return fallback();
    }
    let (mut counter, mut frequency) = (0i64, 0i64);
    // SAFETY: both out-pointers are valid, writable locals.
    let read = unsafe { QueryPerformanceCounter(&mut counter).and(QueryPerformanceFrequency(&mut frequency)) };
    if read.is_err() || counter <= 0 || frequency <= 0 {
        return fallback();
    }
    let now_hns = (counter as u128 * 10_000_000 / frequency as u128) as u64;
    let age = Duration::from_nanos(now_hns.saturating_sub(qpc_position).saturating_mul(100));
    now.checked_sub(age).unwrap_or(now)
}

/// Raw little-endian `WAVEFORMATEX` for 16-bit PCM.
fn pcm16_format(rate: u32, channels: u16) -> Vec<u8> {
    let align = channels * 2;
    [&1u16.to_le_bytes()[..], &channels.to_le_bytes(), &rate.to_le_bytes()]
        .into_iter()
        .chain([&(rate * u32::from(align)).to_le_bytes()[..], &align.to_le_bytes(), &16u16.to_le_bytes(), &0u16.to_le_bytes()])
        .flatten()
        .copied()
        .collect()
}

/// Real OS build number (RtlGetVersion is not subject to manifest shims).
fn os_build() -> u32 {
    let mut info = OSVERSIONINFOW { dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32, ..Default::default() };
    // SAFETY: `info` is a correctly sized OSVERSIONINFOW that RtlGetVersion fills.
    let status = unsafe { RtlGetVersion(&mut info) };
    if status.0 >= 0 { info.dwBuildNumber } else { 0 }
}

/// `implement` also makes the handler agile (IAgileObject), as the API requires.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationDone(mpsc::SyncSender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationDone_Impl {
    fn ActivateCompleted(&self, _operation: Ref<'_, IActivateAudioInterfaceAsyncOperation>) -> windows_core::Result<()> {
        let _ = self.0.try_send(());
        Ok(())
    }
}

/// SAFETY: call on a thread with COM initialised.
unsafe fn activate_process_loopback(process_id: u32, kind: AudioSource) -> Result<IAudioClient, AudioError> {
    let err = |context| os(context, kind);
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: process_id,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    // ManuallyDrop: the crate's `Drop for PROPVARIANT` calls PropVariantClear,
    // which would CoTaskMemFree the borrowed `params` (heap corruption).
    let mut variant = ManuallyDrop::new(PROPVARIANT::default());
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let handler: IActivateAudioInterfaceCompletionHandler = ActivationDone(done_tx).into();
    // SAFETY: the PROPVARIANT borrows `params` as a VT_BLOB for the duration
    // of the activation (we wait for completion below) and is never dropped.
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: (&raw mut params).cast::<u8>(),
        };
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*variant),
            &handler,
        )
        .map_err(err("ActivateAudioInterfaceAsync"))?;
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| os_message("ActivateAudioInterfaceAsync", "activation timed out"))?;
        let (mut result, mut unknown) = (HRESULT(0), None::<IUnknown>);
        operation.GetActivateResult(&mut result, &mut unknown).map_err(err("GetActivateResult"))?;
        result.ok().map_err(err("process loopback activation"))?;
        unknown
            .ok_or_else(|| os_message("process loopback activation", "no interface returned"))?
            .cast()
            .map_err(err("IAudioClient cast"))
    }
}
