//! Native Windows Media Foundation webcam enumeration and frame capture.
//!
//! Opens a webcam ONLY while recording with the camera toggle enabled or while
//! capture setup shows the camera PiP, decodes frames to `MFVideoFormat_RGB32`
//! on a dedicated background thread, and shuts down the `IMFMediaSource` when
//! that thread exits after `Drop` so the hardware LED turns off.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFMediaBuffer, IMFMediaSource, IMFMediaType, IMFSample, IMFSourceReader, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION, MFCreateAttributes,
    MFCreateMediaType, MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFSTARTUP_NOSOCKET, MFShutdown,
    MFStartup, MFMediaType_Video, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::core::GUID;

use crate::camera::CameraFrame;

/// A video capture device reported by Windows Media Foundation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraDevice {
    pub name: String,
    pub symbolic_link: String,
}

struct ComGuard(bool);

impl ComGuard {
    fn init() -> Result<Self, String> {
        // SAFETY: per-thread COM initialization paired with `CoUninitialize` in `Drop`
        // only when this call actually initialized COM on the thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self(false))
        } else {
            Err(format!("COM initialization failed: {hr}"))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: matches `CoInitializeEx` on this same thread.
            unsafe { CoUninitialize() };
        }
    }
}

struct MfGuard;

impl MfGuard {
    fn init() -> Result<Self, String> {
        // SAFETY: paired with `MFShutdown` in `Drop`.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
            .map(|_| Self)
            .map_err(|e| format!("Media Foundation startup failed: {e}"))
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: matches `MFStartup`.
        let _ = unsafe { MFShutdown() };
    }
}

struct SourceGuard(IMFMediaSource);

impl Drop for SourceGuard {
    fn drop(&mut self) {
        // SAFETY: releases the hardware webcam immediately on drop/unwind.
        let _ = unsafe { self.0.Shutdown() };
    }
}

struct BufferLock<'a> {
    buffer: &'a IMFMediaBuffer,
    ptr: *mut u8,
    len: usize,
}

impl<'a> BufferLock<'a> {
    fn lock(buffer: &'a IMFMediaBuffer) -> Result<Self, String> {
        let mut ptr = std::ptr::null_mut();
        let mut current_len = 0u32;
        // SAFETY: valid `IMFMediaBuffer`; paired with `Unlock` in `Drop`.
        unsafe { buffer.Lock(&mut ptr, None, Some(&mut current_len)) }
            .map_err(|e| format!("camera buffer lock failed: {e}"))?;
        Ok(Self { buffer, ptr, len: current_len as usize })
    }

    fn as_slice(&self) -> &[u8] {
        if self.ptr.is_null() || self.len == 0 {
            return &[];
        }
        // SAFETY: `Lock` returned `ptr` valid for `len` bytes until `Unlock` on drop.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for BufferLock<'_> {
    fn drop(&mut self) {
        // SAFETY: matches `BufferLock::lock`.
        let _ = unsafe { self.buffer.Unlock() };
    }
}

fn read_attr_string(activate: &IMFActivate, key: &GUID) -> Option<String> {
    // SAFETY: `activate` is a valid COM object; `GetStringLength` returns UTF-16 length excluding NUL.
    let len = unsafe { activate.GetStringLength(key) }.ok()? as usize;
    let mut buf = vec![0u16; len + 1];
    let mut written = 0u32;
    // SAFETY: `buf` holds at least `len + 1` UTF-16 code units.
    unsafe { activate.GetString(key, &mut buf, Some(&mut written)) }.ok()?;
    let end = buf.iter().position(|&c| c == 0).unwrap_or(written as usize);
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn enumerate_activates() -> Result<Vec<IMFActivate>, String> {
    let mut attrs = None;
    // SAFETY: valid Media Foundation attribute store creation.
    unsafe { MFCreateAttributes(&mut attrs, 1) }.map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
    let attrs = attrs.ok_or_else(|| "MFCreateAttributes returned null".to_string())?;
    // SAFETY: valid GUID attribute for video capture devices.
    unsafe { attrs.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID) }
        .map_err(|e| format!("SetGUID(VIDCAP) failed: {e}"))?;

    let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: `MFEnumDeviceSources` allocates a CoTaskMem array of `count` `IMFActivate` pointers.
    unsafe { MFEnumDeviceSources(&attrs, &mut raw_ptr, &mut count) }
        .map_err(|e| format!("MFEnumDeviceSources failed: {e}"))?;

    let mut devices = Vec::with_capacity(count as usize);
    if !raw_ptr.is_null() {
        // SAFETY: `raw_ptr` points to `count` contiguous `Option<IMFActivate>` slots owned by us.
        unsafe {
            let slice = std::slice::from_raw_parts_mut(raw_ptr, count as usize);
            for slot in slice.iter_mut() {
                if let Some(activate) = slot.take() {
                    devices.push(activate);
                }
            }
            CoTaskMemFree(Some(raw_ptr.cast()));
        }
    }
    Ok(devices)
}

/// Lists all available Windows video capture devices (webcams).
pub fn list_cameras() -> Vec<CameraDevice> {
    let Ok(_com) = ComGuard::init() else { return Vec::new() };
    let Ok(_mf) = MfGuard::init() else { return Vec::new() };
    let Ok(activates) = enumerate_activates() else { return Vec::new() };
    activates
        .iter()
        .enumerate()
        .map(|(idx, act)| {
            let name = read_attr_string(act, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("Camera {}", idx + 1));
            let symbolic_link =
                read_attr_string(act, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK).unwrap_or_default();
            CameraDevice { name, symbolic_link }
        })
        .collect()
}

fn read_format(media_type: &IMFMediaType) -> Result<(u32, u32, i32), String> {
    // SAFETY: valid media type returned by `GetCurrentMediaType`.
    let packed = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }
        .map_err(|e| format!("camera frame size unavailable: {e}"))?;
    let width = (packed >> 32) as u32;
    let height = (packed & 0xFFFF_FFFF) as u32;
    if width == 0 || height == 0 {
        return Err("camera reported zero frame dimensions".into());
    }
    // `MF_MT_DEFAULT_STRIDE` is stored as a `UINT32` bit-reinterpretation of `INT32`.
    // SAFETY: valid media type query.
    let stride = unsafe { media_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|raw| raw as i32)
        .unwrap_or((width as i32).saturating_mul(4));
    Ok((width, height, stride))
}

fn extract_frame(sample: &IMFSample, width: u32, height: u32, stride: i32) -> Option<CameraFrame> {
    // SAFETY: valid Media Foundation sample.
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }.ok()?;
    let locked = BufferLock::lock(&buffer).ok()?;
    CameraFrame::from_rgb32(width, height, stride, locked.as_slice(), true)
}

/// Live webcam reader running on a dedicated background thread.
pub struct CameraCapture {
    stop: Arc<AtomicBool>,
    seq: Arc<AtomicU64>,
    latest: Arc<Mutex<Option<Arc<CameraFrame>>>>,
    error: Arc<Mutex<Option<String>>>,
}

/// Longest a worker waits for a previous worker to release the same camera.
const RELEASE_WAIT: Duration = Duration::from_secs(10);
/// Longest `CameraCapture::start` waits for the device to open once released.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

/// Capture worker progress reported to `CameraCapture::start`.
enum Startup {
    /// A previous worker still holds the camera; waiting for its release.
    Waiting,
    /// That previous worker released the camera; opening it now.
    Opening,
    Done(Result<(), String>),
}

/// Waits for a worker's startup within `open_timeout`. Only when the worker
/// reports contention does the release wait get its own budget, after which
/// the device still gets the full `open_timeout`.
fn await_startup(ready: &mpsc::Receiver<Startup>, release_wait: Duration, open_timeout: Duration) -> Result<(), String> {
    let mut timeout = open_timeout;
    loop {
        match ready.recv_timeout(timeout) {
            // The worker spends `release_wait` itself; keep room to hear its verdict.
            Ok(Startup::Waiting) => timeout = release_wait + open_timeout,
            Ok(Startup::Opening) => timeout = open_timeout,
            Ok(Startup::Done(result)) => return result,
            Err(_) => return Err("camera took too long to start".into()),
        }
    }
}

impl CameraCapture {
    /// Starts capturing frames from the camera matching `symbolic_link` (or the
    /// first available camera if `None`). Fails immediately if no camera can be
    /// opened.
    pub fn start(symbolic_link: Option<String>) -> Result<Self, String> {
        let (capture, ready) = Self::spawn(symbolic_link)?;
        // On failure or timeout, dropping `capture` stops its worker without waiting.
        await_startup(&ready, RELEASE_WAIT, OPEN_TIMEOUT).map(|()| capture)
    }

    /// Open on the capture thread so setup can paint its warmup placeholder
    /// and respond to input while the device starts.
    pub(super) fn start_preview(symbolic_link: Option<String>) -> Result<Self, String> {
        Self::spawn(symbolic_link).map(|(capture, _ready)| capture)
    }

    fn spawn(symbolic_link: Option<String>) -> Result<(Self, mpsc::Receiver<Startup>), String> {
        let stop = Arc::new(AtomicBool::new(false));
        let seq = Arc::new(AtomicU64::new(0));
        let latest = Arc::new(Mutex::new(None));
        let error = Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Startup>(2);

        let stop_t = Arc::clone(&stop);
        let seq_t = Arc::clone(&seq);
        let latest_t = Arc::clone(&latest);
        let error_t = Arc::clone(&error);

        // Detached: the worker owns the device until it exits (see `DeviceHold`).
        std::thread::Builder::new()
            .name("camera-capture".into())
            .spawn(move || run_capture_thread(symbolic_link, stop_t, seq_t, latest_t, error_t, ready_tx))
            .map_err(|e| format!("cannot start camera thread: {e}"))?;

        Ok((Self { stop, seq, latest, error }, ready_rx))
    }

    /// Returns `(sequence_number, latest_frame)` without blocking the UI thread.
    pub fn latest_frame(&self) -> (u64, Option<Arc<CameraFrame>>) {
        let seq = self.seq.load(Ordering::Acquire);
        let frame = self.latest.lock().ok().and_then(|guard| guard.clone());
        (seq, frame)
    }

    /// Returns and clears any runtime capture error (e.g., webcam unplugged).
    pub fn take_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|mut guard| guard.take())
    }
}

impl Drop for CameraCapture {
    /// Never joins: the worker may be blocked in Media Foundation. It shuts the
    /// device down and releases its `DeviceHold` when it exits.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Symbolic links of cameras whose capture worker has not exited yet.
static HELD: (Mutex<Vec<String>>, Condvar) = (Mutex::new(Vec::new()), Condvar::new());

/// Marks a camera as held by the current worker until the guard drops.
struct DeviceHold(String);

impl DeviceHold {
    /// Waits up to `budget`, cancelled by `stop`, until no other worker holds
    /// `link`, then holds it. Other cameras are never waited on. `on_wait`
    /// runs once, before the first wait, only when the camera is contended.
    fn acquire(link: &str, stop: &AtomicBool, budget: Duration, on_wait: &mut dyn FnMut()) -> Result<Self, String> {
        let deadline = Instant::now() + budget;
        let mut held = HELD.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut waited = false;
        while held.iter().any(|h| h == link) {
            if !waited {
                waited = true;
                on_wait();
            }
            if stop.load(Ordering::Relaxed) {
                return Err("camera startup cancelled".into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("camera is still in use by the previous preview".into());
            }
            // Wake periodically to honour `stop`.
            let wait = left.min(Duration::from_millis(50));
            held = HELD.1.wait_timeout(held, wait).unwrap_or_else(PoisonError::into_inner).0;
        }
        held.push(link.to_owned());
        Ok(Self(link.to_owned()))
    }
}

impl Drop for DeviceHold {
    fn drop(&mut self) {
        let mut held = HELD.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = held.iter().position(|h| *h == self.0) {
            held.swap_remove(index);
        }
        HELD.1.notify_all();
    }
}

/// Publishes the newest frame, or `None` at end of stream so viewers show
/// their placeholder instead of a frozen image.
fn publish(seq: &AtomicU64, latest: &Mutex<Option<Arc<CameraFrame>>>, frame: Option<CameraFrame>) {
    if let Ok(mut guard) = latest.lock() {
        *guard = frame.map(Arc::new);
    }
    seq.fetch_add(1, Ordering::Release);
}

fn run_capture_thread(
    symbolic_link: Option<String>,
    stop: Arc<AtomicBool>,
    seq: Arc<AtomicU64>,
    latest: Arc<Mutex<Option<Arc<CameraFrame>>>>,
    error: Arc<Mutex<Option<String>>>,
    ready_tx: mpsc::SyncSender<Startup>,
) {
    // Declared first so it drops last, after the source, MF and COM shutdown.
    let mut _hold = None;
    let setup = (|| -> Result<(ComGuard, MfGuard, SourceGuard, IMFSourceReader, u32, u32, i32), String> {
        let com = ComGuard::init()?;
        let mf = MfGuard::init()?;
        let activates = enumerate_activates()?;
        if activates.is_empty() {
            return Err("no camera found on this PC".into());
        }
        let chosen = symbolic_link
            .as_deref()
            .and_then(|link| {
                activates.iter().find(|act| {
                    read_attr_string(act, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK).as_deref()
                        == Some(link)
                })
            })
            .unwrap_or(&activates[0]);
        let link = read_attr_string(chosen, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK).unwrap_or_default();
        let mut waited = false;
        _hold = Some(DeviceHold::acquire(&link, &stop, RELEASE_WAIT, &mut || {
            waited = true;
            let _ = ready_tx.send(Startup::Waiting);
        })?);
        if waited {
            let _ = ready_tx.send(Startup::Opening);
        }

        if stop.load(Ordering::Relaxed) {
            return Err("camera startup cancelled".into());
        }
        // SAFETY: `chosen` is a valid video-capture `IMFActivate`.
        let media_source: IMFMediaSource = unsafe { chosen.ActivateObject() }
            .map_err(|e| format!("cannot open camera (it may be in use by another app or blocked in Windows privacy settings): {e}"))?;
        let source_guard = SourceGuard(media_source);

        let mut reader_attrs = None;
        // SAFETY: valid MF attribute store creation.
        unsafe { MFCreateAttributes(&mut reader_attrs, 1) }.map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
        let reader_attrs = reader_attrs.ok_or_else(|| "MFCreateAttributes returned null".to_string())?;
        // Enable MF video processing so NV12/YUY2/MJPG webcams decode cleanly to RGB32.
        // SAFETY: valid UINT32 boolean attribute.
        unsafe { reader_attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1) }
            .map_err(|e| format!("enable video processing failed: {e}"))?;

        // SAFETY: `source_guard.0` is live and `reader_attrs` is valid.
        let reader = unsafe { MFCreateSourceReaderFromMediaSource(&source_guard.0, &reader_attrs) }
            .map_err(|e| format!("cannot create camera reader: {e}"))?;

        // SAFETY: valid RGB32 video media type creation.
        let desired = unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType failed: {e}"))?;
        unsafe {
            desired
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID(Video) failed: {e}"))?;
            desired
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
                .map_err(|e| format!("SetGUID(RGB32) failed: {e}"))?;
            reader
                .SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &desired)
                .map_err(|e| format!("camera does not support RGB32 conversion: {e}"))?;
        }

        // SAFETY: query negotiated frame size & stride.
        let actual = unsafe { reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32) }
            .map_err(|e| format!("cannot read negotiated camera format: {e}"))?;
        let (width, height, stride) = read_format(&actual)?;
        Ok((com, mf, source_guard, reader, width, height, stride))
    })();

    let (_com, _mf, _source_guard, reader, mut width, mut height, mut stride) = match setup {
        Ok(parts) => {
            let _ = ready_tx.send(Startup::Done(Ok(())));
            parts
        }
        Err(msg) => {
            // Setup does not wait on the handshake; its timer polls failures.
            if let Ok(mut guard) = error.lock() {
                *guard = Some(msg.clone());
            }
            let _ = ready_tx.send(Startup::Done(Err(msg)));
            return;
        }
    };

    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    while !stop.load(Ordering::Relaxed) {
        let mut flags = 0u32;
        let mut sample: Option<IMFSample> = None;
        // SAFETY: valid `IMFSourceReader` on this thread.
        let read = unsafe { reader.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample)) };
        if let Err(err) = read {
            if !stop.load(Ordering::Relaxed) {
                if let Ok(mut guard) = error.lock() {
                    *guard = Some(format!("camera stopped unexpectedly: {err}"));
                }
            }
            break;
        }
        if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
            // SAFETY: refresh format after driver type change.
            if let Ok(mt) = unsafe { reader.GetCurrentMediaType(stream) }
                && let Ok((w, h, s)) = read_format(&mt)
            {
                width = w;
                height = h;
                stride = s;
            }
        }
        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            publish(&seq, &latest, None);
            break;
        }
        if let Some(sample) = sample
            && let Some(frame) = extract_frame(&sample, width, height, stride)
        {
            publish(&seq, &latest, Some(frame));
        }
    }
    // `reader` drops before `_source_guard` (which calls `IMFMediaSource::Shutdown()`),
    // followed by `_mf` (`MFShutdown`) and `_com` (`CoUninitialize`).
}

#[cfg(test)]
mod tests {
    use super::*;

    const IN_USE: &str = "camera is still in use by the previous preview";

    /// A capture whose worker holds `link` like `run_capture_thread` and is
    /// stuck (as in `ActivateObject`/`ReadSample`) until `release` is sent.
    fn stuck_capture(link: &'static str) -> (CameraCapture, mpsc::Sender<()>) {
        let (release, stuck) = mpsc::channel::<()>();
        let (held_tx, held) = mpsc::channel();
        std::thread::spawn(move || {
            let _hold = DeviceHold::acquire(link, &AtomicBool::new(false), Duration::ZERO, &mut || {}).unwrap();
            let _ = held_tx.send(());
            let _ = stuck.recv();
        });
        held.recv().unwrap();
        let capture = CameraCapture {
            stop: Arc::new(AtomicBool::new(false)),
            seq: Arc::new(AtomicU64::new(0)),
            latest: Arc::new(Mutex::new(None)),
            error: Arc::new(Mutex::new(None)),
        };
        (capture, release)
    }

    /// A worker that waits for `link` like `run_capture_thread`, then takes
    /// `open` to activate it.
    fn open(link: &'static str, stop: Arc<AtomicBool>, release_wait: Duration, open: Duration) -> mpsc::Receiver<Startup> {
        let (tx, rx) = mpsc::sync_channel(2);
        std::thread::spawn(move || match DeviceHold::acquire(link, &stop, release_wait, &mut || {
            let _ = tx.send(Startup::Waiting);
        }) {
            Ok(_hold) => {
                let _ = tx.send(Startup::Opening);
                std::thread::sleep(open);
                let _ = tx.send(Startup::Done(Ok(())));
            }
            Err(error) => {
                let _ = tx.send(Startup::Done(Err(error)));
            }
        });
        rx
    }

    #[test]
    fn dropping_a_capture_returns_without_waiting_for_a_stuck_worker() {
        let (capture, release) = stuck_capture("drop");
        let stop = Arc::clone(&capture.stop);
        let (dropped_tx, dropped) = mpsc::channel();
        std::thread::spawn(move || {
            drop(capture);
            let _ = dropped_tx.send(());
        });
        let returned = dropped.recv_timeout(Duration::from_secs(2));
        let _ = release.send(());
        assert!(returned.is_ok(), "drop must not join a stuck worker");
        assert!(stop.load(Ordering::Relaxed), "drop must signal the worker to stop");
    }

    #[test]
    fn a_camera_stays_held_until_its_worker_exits() {
        let (capture, release) = stuck_capture("exit");
        drop(capture);
        let stop = AtomicBool::new(false);
        let early = DeviceHold::acquire("exit", &stop, Duration::from_millis(100), &mut || {}).err();
        release.send(()).unwrap();
        assert_eq!(early.as_deref(), Some(IN_USE));
        assert!(DeviceHold::acquire("exit", &stop, Duration::from_secs(2), &mut || {}).is_ok());
    }

    #[test]
    fn reopening_a_held_camera_waits_for_its_worker_then_gets_the_full_open_timeout() {
        let (capture, release) = stuck_capture("reopen");
        drop(capture);
        let started = Instant::now();
        let opening = open("reopen", Arc::default(), Duration::from_secs(5), Duration::from_millis(300));
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            let _ = release.send(());
        });
        let result = await_startup(&opening, Duration::from_secs(5), Duration::from_millis(500));
        releaser.join().unwrap();
        assert_eq!(result, Ok(()));
        assert!(started.elapsed() >= Duration::from_millis(700), "opening must wait for the release first");
    }

    #[test]
    fn an_uncontended_start_keeps_the_open_timeout() {
        // A worker stalled before any release wait (e.g. in device enumeration).
        let (_stalled, ready) = mpsc::sync_channel::<Startup>(2);
        let started = Instant::now();
        let result = await_startup(&ready, Duration::from_secs(10), Duration::from_millis(300));
        assert_eq!(result, Err("camera took too long to start".to_owned()));
        assert!(started.elapsed() < Duration::from_secs(2), "the release wait applies only on contention");
    }

    #[test]
    fn a_stuck_camera_does_not_block_a_different_camera() {
        let (capture, release) = stuck_capture("webcam-a");
        drop(capture);
        let opened = DeviceHold::acquire("webcam-b", &AtomicBool::new(false), Duration::ZERO, &mut || {});
        let _ = release.send(());
        assert!(opened.is_ok());
    }

    #[test]
    fn exceeding_the_release_wait_reports_the_camera_in_use_not_a_startup_timeout() {
        let (_capture, release) = stuck_capture("budget");
        let opening = open("budget", Arc::default(), Duration::from_millis(400), Duration::ZERO);
        let result = await_startup(&opening, Duration::from_millis(400), Duration::from_millis(300));
        let _ = release.send(());
        assert_eq!(result, Err(IN_USE.to_owned()));
    }

    #[test]
    fn stopping_cancels_a_release_wait() {
        let (_capture, release) = stuck_capture("cancel");
        let stop = Arc::new(AtomicBool::new(false));
        let opening = open("cancel", Arc::clone(&stop), Duration::from_secs(10), Duration::ZERO);
        stop.store(true, Ordering::Relaxed);
        let result = loop {
            match opening.recv_timeout(Duration::from_secs(2)) {
                Ok(Startup::Waiting) => continue,
                other => break other,
            }
        };
        let _ = release.send(());
        assert!(matches!(result, Ok(Startup::Done(Err(e))) if e == "camera startup cancelled"));
    }

    #[test]
    fn end_of_stream_clears_the_last_frame_so_the_placeholder_shows() {
        let (capture, release) = stuck_capture("eos");
        publish(&capture.seq, &capture.latest, CameraFrame::from_rgb32(1, 1, 4, &[0; 4], false));
        let (seq, frame) = capture.latest_frame();
        assert!(frame.is_some());
        publish(&capture.seq, &capture.latest, None);
        let (after, frame) = capture.latest_frame();
        assert!(frame.is_none(), "end of stream must not leave a frozen frame");
        assert_ne!(after, seq, "the UI must notice the cleared frame");
        let _ = release.send(());
    }
}
