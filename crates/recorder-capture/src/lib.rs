//! Screen recorder backend: Windows Graphics Capture/Media Foundation,
//! Linux X11 capture/FFmpeg, and portable overlay composition and media types.

#[cfg_attr(not(windows), allow(dead_code))]
mod compose;
#[cfg_attr(not(windows), allow(dead_code))]
mod media;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod recorder;
#[cfg(windows)]
mod targets;
#[cfg(all(not(windows), not(target_os = "linux")))]
mod unsupported;
#[cfg(windows)]
mod writer;

pub use compose::{blend_over_bgra, fit_even_size, ComposedFrame, FrameError, FrameSize, RgbaLayer};
pub use media::{AudioError, AudioFormat};
#[cfg(windows)]
pub use recorder::{
    pick_target, CaptureTarget, Recorder, RecorderError, RecordingOptions, RecordingReport, TrackId,
    MAX_VIDEO_BITRATE_BPS, MAX_VIDEO_DIMENSION, MIN_VIDEO_BITRATE_BPS,
};
pub use recorder_session::RecordingState;
#[cfg(windows)]
pub use targets::{monitors, top_level_windows, window_bounds, MonitorInfo, ScreenBounds, WindowInfo};
#[cfg(target_os = "linux")]
pub use linux::{
    monitors, pick_first_frame, pick_target, top_level_windows, window_bounds, CaptureTarget, EncoderInfo,
    EncoderKind, MonitorInfo, Recorder, RecorderError, RecordingOptions, RecordingReport, ScreenBounds, TrackId,
    WindowInfo, MAX_VIDEO_BITRATE_BPS, MAX_VIDEO_DIMENSION, MIN_VIDEO_BITRATE_BPS,
};
#[cfg(all(not(windows), not(target_os = "linux")))]
pub use unsupported::{
    monitors, pick_first_frame, pick_target, top_level_windows, window_bounds, CaptureTarget, EncoderInfo,
    EncoderKind, MonitorInfo, Recorder, RecorderError, RecordingOptions, RecordingReport, ScreenBounds, TrackId,
    WindowInfo, MAX_VIDEO_BITRATE_BPS, MAX_VIDEO_DIMENSION, MIN_VIDEO_BITRATE_BPS,
};
#[cfg(windows)]
pub use writer::{EncoderInfo, EncoderKind};

#[cfg(windows)]
use windows::{
    Graphics::Imaging::{BitmapEncoder, SoftwareBitmap},
    Storage::Streams::{Buffer, DataReader, InMemoryRandomAccessStream},
    Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED, RO_INIT_TYPE},
};

type ProbeResult<T> = Result<T, Box<dyn std::error::Error>>;

#[cfg(windows)]
struct Apartment(std::marker::PhantomData<*mut ()>);

#[cfg(windows)]
impl Apartment {
    fn new(kind: RO_INIT_TYPE) -> windows::core::Result<Self> {
        // SAFETY: balanced by Drop on this thread; the guard is not Send.
        unsafe { RoInitialize(kind)? };
        Ok(Self(std::marker::PhantomData))
    }
}

#[cfg(windows)]
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: paired with the successful RoInitialize in `new` on this thread.
        unsafe { RoUninitialize() };
    }
}

/// Owned source pixels encoded losslessly, before composition or cropping.
pub struct SourceFrame {
    pub width: i32,
    pub height: i32,
    pub png: Vec<u8>,
}

impl SourceFrame {
    #[cfg(windows)]
    fn encode(bitmap: &SoftwareBitmap) -> ProbeResult<Self> {
        let stream = InMemoryRandomAccessStream::new()?;
        let encoder = BitmapEncoder::CreateAsync(BitmapEncoder::PngEncoderId()?, &stream)?.get()?;
        encoder.SetSoftwareBitmap(bitmap)?;
        encoder.FlushAsync()?.get()?;
        let size = u32::try_from(stream.Size()?)?;
        let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
        if size == 0 || reader.LoadAsync(size)?.get()? != size {
            return Err("Incomplete PNG stream".into());
        }
        let mut png = vec![0; size as usize];
        reader.ReadBytes(&mut png)?;
        Ok(Self {
            width: bitmap.PixelWidth()?,
            height: bitmap.PixelHeight()?,
            png,
        })
    }
}

#[cfg(windows)]
use std::{sync::mpsc, thread, time::Duration};
#[cfg(windows)]
use windows_future::AsyncStatus;
#[cfg(windows)]
use windows::{
    core::{w, Error, Interface},
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCapturePicker, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::{HMODULE, HWND},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::{
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_SDK_VERSION,
            },
            Dxgi::IDXGIDevice,
        },
        System::WinRT::{Direct3D11::CreateDirect3D11DeviceFromDXGIDevice, RO_INIT_SINGLETHREADED},
        UI::{Shell::IInitializeWithWindow, WindowsAndMessaging::*},
    },
};

/// Invoke from a fresh thread or MTA. Only the system picker can supply a source.
/// Cancelling returns None and never creates a capture session.
#[cfg(windows)]
pub fn pick_first_frame() -> ProbeResult<Option<SourceFrame>> {
    let _apartment = Apartment::new(RO_INIT_MULTITHREADED)?;
    if !GraphicsCaptureSession::IsSupported()? {
        return Err("Windows Graphics Capture is unavailable".into());
    }
    let selection = thread::spawn(pick)
        .join()
        .map_err(|_| "Picker thread failed")??;
    let Some(item) = selection else {
        return Ok(None);
    };
    let bitmap = capture(&item)?;
    SourceFrame::encode(&bitmap).map(Some)
}

#[cfg(windows)]
fn pick() -> windows::core::Result<Option<GraphicsCaptureItem>> {
    let _apartment = Apartment::new(RO_INIT_SINGLETHREADED)?;
    // SAFETY: this dedicated STA owns the window and pumps only its own queue.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(), w!("STATIC"), w!("Select a window or display to capture"),
            WS_CAPTION | WS_VISIBLE, CW_USEDEFAULT, CW_USEDEFAULT, 450, 80,
            None, None, None, None,
        )?
    };
    let result = pick_with_owner(hwnd);
    // SAFETY: the window was created on this thread and is destroyed once.
    let _ = unsafe { DestroyWindow(hwnd) };
    result
}

#[cfg(windows)]
fn pick_with_owner(hwnd: HWND) -> windows::core::Result<Option<GraphicsCaptureItem>> {
    let picker = GraphicsCapturePicker::new()?;
    // SAFETY: hwnd belongs to this STA and lives until the picker returns.
    unsafe { picker.cast::<IInitializeWithWindow>()?.Initialize(hwnd)? };
    let operation = picker.PickSingleItemAsync()?;
    while operation.Status()? == AsyncStatus::Started {
        let mut msg = MSG::default();
        // SAFETY: msg is initialized and not retained by any of these calls.
        unsafe {
            if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT || (msg.hwnd == hwnd && msg.message == WM_CLOSE) {
                    operation.Cancel()?;
                    return Ok(None);
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            } else {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    if operation.Status()? == AsyncStatus::Canceled {
        return Ok(None);
    }
    match operation.GetResults() {
        // windows-core represents a successful null interface as an empty error.
        Err(err) if err.code().0 == 0 => Ok(None),
        result => result.map(Some),
    }
}

/// Hardware D3D11 device with BGRA support, plus its WinRT wrapper.
#[cfg(windows)]
fn d3d_device() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext, IDirect3DDevice)> {
    let mut device = None;
    let mut context = None;
    // SAFETY: default adapter, no software module, valid out pointers.
    unsafe {
        D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION,
            Some(&mut device), None, Some(&mut context))?;
    }
    let missing = || Error::from(windows::Win32::Foundation::E_POINTER);
    let device = device.ok_or_else(missing)?;
    let context = context.ok_or_else(missing)?;
    let dxgi: IDXGIDevice = device.cast()?;
    // SAFETY: dxgi is a live DXGI device obtained from the device above.
    let winrt = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
    Ok((device, context, winrt))
}

#[cfg(windows)]
fn capture(item: &GraphicsCaptureItem) -> ProbeResult<SoftwareBitmap> {
    let size = item.Size()?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err("Empty capture source".into());
    }
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &d3d_device()?.2, DirectXPixelFormat::B8G8R8A8UIntNormalized, 1, size,
    )?;
    let session = pool.CreateCaptureSession(item)?;
    let (tx, rx) = mpsc::sync_channel(1);
    let token = pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
        let _ = tx.try_send(());
        Ok(())
    }))?;
    let result = (|| -> ProbeResult<SoftwareBitmap> {
        session.StartCapture()?;
        rx.recv_timeout(Duration::from_secs(3))?;
        let frame = pool.TryGetNextFrame()?;
        // Never encode padding or clipped pixels if the source changed size.
        if frame.ContentSize()? != size {
            return Err("Source resized; please select again".into());
        }
        let operation = SoftwareBitmap::CreateCopyFromSurfaceAsync(&frame.Surface()?)?;
        let started = std::time::Instant::now();
        while operation.Status()? == AsyncStatus::Started {
            if started.elapsed() >= Duration::from_secs(3) {
                operation.Cancel()?;
                return Err("Frame readback timed out".into());
            }
            thread::sleep(Duration::from_millis(5));
        }
        let copy = operation.GetResults()?;
        frame.Close()?;
        Ok(copy)
    })();
    let stopped = session.Close();
    let detached = pool.RemoveFrameArrived(token);
    let closed = pool.Close();
    stopped?;
    detached?;
    closed?;
    result
}

#[cfg(windows)]
fn bitmap_frame(bitmap: &SoftwareBitmap) -> Result<ComposedFrame, RecorderError> {
    let (width, height) = (bitmap.PixelWidth()?, bitmap.PixelHeight()?);
    if !(1..=MAX_VIDEO_DIMENSION as i32).contains(&width) || !(1..=MAX_VIDEO_DIMENSION as i32).contains(&height) {
        return Err(RecorderError::Unsupported("unsupported screenshot size"));
    }
    let size = FrameSize::new(width as u32, height as u32);
    let bytes = u32::try_from(size.byte_len()).map_err(|_| RecorderError::Unsupported("screenshot is too large"))?;
    let buffer = Buffer::Create(bytes)?;
    buffer.SetLength(bytes)?;
    bitmap.CopyToBuffer(&buffer)?;
    let mut bgra = vec![0; bytes as usize];
    DataReader::FromBuffer(&buffer)?.ReadBytes(&mut bgra)?;
    for pixel in bgra.chunks_exact_mut(4) {
        pixel[3] = 255;
    }
    Ok(ComposedFrame { size, bgra, media_time: Duration::ZERO })
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows::Graphics::Imaging::BitmapPixelFormat;

    #[test]
    fn one_shot_bitmap_has_tightly_packed_bgra_rows() -> Result<(), Box<dyn std::error::Error>> {
        let _apartment = Apartment::new(RO_INIT_MULTITHREADED)?;
        let writer = windows::Storage::Streams::DataWriter::new()?;
        let pixels: Vec<u8> = (0..6).flat_map(|x| [x, x + 7, x + 20, 0]).collect();
        writer.WriteBytes(&pixels)?;
        let bitmap = SoftwareBitmap::CreateCopyFromBuffer(&writer.DetachBuffer()?, BitmapPixelFormat::Bgra8, 3, 2)?;
        let frame = bitmap_frame(&bitmap)?;
        let expected: Vec<u8> = (0..6).flat_map(|x| [x, x + 7, x + 20, 255]).collect();
        assert_eq!(frame.size, FrameSize::new(3, 2));
        assert_eq!(frame.media_time, Duration::ZERO);
        assert_eq!(frame.bgra, expected);
        Ok(())
    }

    #[test]
    fn encodes_a_source_frame_as_png() -> Result<(), Box<dyn std::error::Error>> {
        let _apartment = Apartment::new(RO_INIT_MULTITHREADED)?;
        let bitmap = SoftwareBitmap::Create(BitmapPixelFormat::Bgra8, 3, 2)?;
        let frame = SourceFrame::encode(&bitmap)?;
        assert_eq!((frame.width, frame.height), (3, 2));
        assert_eq!(&frame.png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&frame.png[16..24], &[0, 0, 0, 3, 0, 0, 0, 2]);
        Ok(())
    }
}
