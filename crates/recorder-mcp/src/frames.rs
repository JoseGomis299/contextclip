//! Still frames from a recording's `video.mp4` (Media Foundation source
//! reader with DXVA D3D11 hardware NV12 decode and safe software fallbacks,
//! parallel NV12-to-BGR conversion, and WIC PNG/JPEG encoding).

use std::path::Path;

/// Most frames one `get_frames` call may return.
pub const MAX_FRAMES: u64 = 8;
/// Wider frames are scaled down (aspect kept) to bound image size.
pub const MAX_FRAME_WIDTH: u32 = 1280;

/// Output image format for extracted frames.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FrameFormat {
    #[default]
    Png,
    Jpeg,
}

impl FrameFormat {
    /// MIME type reported in MCP `image` content blocks.
    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }
}

/// Media times (ms) of `count` frames evenly spread over `[from_ms, to_ms)`:
/// the centre of each equal slice. The range must lie within `duration_ms`.
pub fn plan_frames(from_ms: u64, to_ms: u64, count: u64, duration_ms: u64) -> Result<Vec<u64>, String> {
    if !(1..=MAX_FRAMES).contains(&count) {
        return Err(format!("`count` must be from 1 to {MAX_FRAMES}"));
    }
    if to_ms <= from_ms {
        return Err("`to_ms` must be greater than `from_ms`".into());
    }
    if from_ms >= duration_ms {
        return Err(format!("`from_ms` {from_ms} is at or after the end of the recording ({duration_ms} ms)"));
    }
    if to_ms > duration_ms {
        return Err(format!("`to_ms` {to_ms} is after the end of the recording ({duration_ms} ms)"));
    }
    let span = u128::from(to_ms - from_ms);
    let count = u128::from(count);
    Ok((0..count)
        .map(|i| from_ms + (span * (2 * i + 1) / (2 * count)) as u64)
        .collect())
}

/// One PNG per requested media time, in order.
pub fn extract_frames(video: &Path, times_ms: &[u64]) -> Result<Vec<Vec<u8>>, String> {
    extract_frames_with_format(video, times_ms, FrameFormat::Png)
}

/// One encoded frame (PNG or JPEG) per requested media time, in order.
pub fn extract_frames_with_format(
    video: &Path,
    times_ms: &[u64],
    format: FrameFormat,
) -> Result<Vec<Vec<u8>>, String> {
    #[cfg(windows)]
    {
        if times_ms.is_empty() {
            return Ok(Vec::new());
        }
        media::extract(video, times_ms, format).map_err(|e| format!("frame extraction failed: {e}"))
    }
    #[cfg(not(windows))]
    {
        let _ = (video, times_ms, format);
        Err("frame extraction needs Windows Media Foundation".into())
    }
}

#[cfg(windows)]
mod media {
    use super::{FrameFormat, MAX_FRAME_WIDTH};
    use std::mem::ManuallyDrop;
    use std::path::Path;
    use std::sync::{Arc, Mutex, mpsc};
    use windows::Win32::Foundation::{E_FAIL, HGLOBAL, HMODULE};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice,
        ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::StructuredStorage::{
        CreateStreamOnHGlobal, IPropertyBag2, PROPBAG2, PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
        STREAM_SEEK_END, STREAM_SEEK_SET,
    };
    use windows::Win32::System::Variant::{VT_I8, VT_R4};
    use windows::core::{GUID, HRESULT, HSTRING, Interface, PWSTR, Result};

    const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

    /// Default WIC JPEG quality (0.0..=1.0) for `FrameFormat::Jpeg`.
    const JPEG_IMAGE_QUALITY: f32 = 0.85;

    /// Key frame interval assumed until seeks show a longer one: recordings
    /// have a key frame every second (recorder-capture).
    const KEY_FRAME_INTERVAL_HNS: i64 = 10_000_000;

    /// Maximum concurrent Media Foundation software readers across independent GOPs.
    const MAX_READERS: usize = 8;

    /// Maximum concurrent DXVA readers sharing one hardware video decode engine
    /// (opening more contends on `ID3D11Multithread` and GPU decoder sessions).
    const MAX_DXVA_READERS: usize = 4;

    /// Maximum concurrent color-convert + WIC PNG encoder worker threads.
    const MAX_ENCODERS: usize = 8;

    /// Ordered reader configurations from DXVA hardware NV12 to software NV12
    /// and broadest fallback (software video processor RGB32).
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum DecodeMode {
        HardwareNv12,
        SoftwareNv12,
        SoftwareRgb32,
    }

    #[cfg(test)]
    const DECODE_MODES: [DecodeMode; 3] = [
        DecodeMode::HardwareNv12,
        DecodeMode::SoftwareNv12,
        DecodeMode::SoftwareRgb32,
    ];

    /// Distinguishes a stream cleanly reporting no frame at the target time
    /// (terminal; do not retry other decode modes) from a setup/decode/readback
    /// failure (retryable via fallback modes).
    #[derive(Debug)]
    enum FallbackError<E> {
        Terminal(E),
        Retryable(E),
    }

    impl<E> FallbackError<E> {
        fn into_inner(self) -> E {
            match self {
                Self::Terminal(e) | Self::Retryable(e) => e,
            }
        }
    }

    struct CachedStaging {
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        texture: ID3D11Texture2D,
    }

    /// Multithread-protected D3D11 device + `IMFDXGIDeviceManager` shared by
    /// hardware DXVA source readers during one `extract` call.
    struct DxvaContext {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        manager: IMFDXGIDeviceManager,
        /// Serializes staging texture readback on the immediate context.
        staging: Mutex<Option<CachedStaging>>,
    }

    // SAFETY: COM is initialized in MTA (`COINIT_MULTITHREADED`), `ID3D11Multithread`
    // protection is enabled on `device`, `IMFDXGIDeviceManager` is designed for
    // cross-thread sharing, and staging readback on `context` is serialized by `staging`.
    unsafe impl Send for DxvaContext {}
    unsafe impl Sync for DxvaContext {}

    impl DxvaContext {
        unsafe fn create() -> Result<Self> {
            unsafe {
                let mut device: Option<ID3D11Device> = None;
                let mut context: Option<ID3D11DeviceContext> = None;
                let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
                let feature_levels = [
                    D3D_FEATURE_LEVEL_11_0,
                    D3D_FEATURE_LEVEL_10_1,
                    D3D_FEATURE_LEVEL_10_0,
                ];
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    flags,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )?;
                let device = device.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
                let context = context.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
                let multithread: ID3D11Multithread = device.cast()?;
                let _ = multithread.SetMultithreadProtected(true);

                let mut reset_token = 0u32;
                let mut manager: Option<IMFDXGIDeviceManager> = None;
                MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)?;
                let manager = manager.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
                manager.ResetDevice(&device, reset_token)?;
                Ok(Self { device, context, manager, staging: Mutex::new(None) })
            }
        }

        /// Copies one NV12 texture array slice from GPU memory to a cached
        /// staging texture and extracts the visible cropped Y/UV planes.
        unsafe fn readback_nv12(
            &self,
            texture: &ID3D11Texture2D,
            subresource: u32,
            layout: &Layout,
        ) -> Result<Nv12Frame> {
            unsafe {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                if desc.Format != DXGI_FORMAT_NV12 || desc.Width == 0 || desc.Height < 2 {
                    return Err(windows::core::Error::new(E_FAIL, "DXGI decode surface is not NV12"));
                }

                let mut guard = self.staging.lock().map_err(|_| windows::core::Error::from(E_FAIL))?;
                let needs_new = guard.as_ref().is_none_or(|c| {
                    c.width != desc.Width || c.height != desc.Height || c.format != desc.Format
                });
                if needs_new {
                    let staging_desc = D3D11_TEXTURE2D_DESC {
                        Width: desc.Width,
                        Height: desc.Height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: desc.Format,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut staging = None;
                    self.device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
                    let staging = staging.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
                    *guard = Some(CachedStaging {
                        width: desc.Width,
                        height: desc.Height,
                        format: desc.Format,
                        texture: staging,
                    });
                }
                let staging = &guard.as_ref().expect("staging initialized").texture;
                self.context.CopySubresourceRegion(staging, 0, 0, 0, 0, texture, subresource, None);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let _map_guard = D3d11MapGuard { context: &self.context, resource: staging, subresource: 0 };
                let pitch = validate_dxgi_mapped_nv12(mapped.pData.cast::<u8>(), mapped.RowPitch, desc.Width, desc.Height)?;
                let total_rows = (desc.Height as usize)
                    .checked_add(desc.Height as usize / 2)
                    .ok_or_else(|| windows::core::Error::from(E_FAIL))?;
                let total_bytes = pitch
                    .checked_mul(total_rows)
                    .ok_or_else(|| windows::core::Error::from(E_FAIL))?;
                let raw = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), total_bytes);
                let tex_layout = Layout {
                    width: desc.Width,
                    height: desc.Height,
                    stride: i32::try_from(pitch).unwrap_or(i32::MAX),
                    crop: layout.crop,
                    color: layout.color,
                };
                extract_nv12_planes(raw, pitch, &tex_layout)
            }
        }
    }

    /// RAII guard ensuring `ID3D11DeviceContext::Unmap` runs even on early error or panic.
    struct D3d11MapGuard<'a> {
        context: &'a ID3D11DeviceContext,
        resource: &'a ID3D11Texture2D,
        subresource: u32,
    }

    impl Drop for D3d11MapGuard<'_> {
        fn drop(&mut self) {
            unsafe {
                self.context.Unmap(self.resource, self.subresource);
            }
        }
    }

    /// RAII guard ensuring `IMF2DBuffer2::Unlock2D` runs even on early error or panic.
    struct Buffer2D2LockGuard<'a> {
        buffer: &'a IMF2DBuffer2,
        unlocked: bool,
    }

    impl<'a> Buffer2D2LockGuard<'a> {
        fn new(buffer: &'a IMF2DBuffer2) -> Self {
            Self { buffer, unlocked: false }
        }

        unsafe fn unlock(mut self) -> Result<()> {
            self.unlocked = true;
            unsafe { self.buffer.Unlock2D() }
        }
    }

    impl Drop for Buffer2D2LockGuard<'_> {
        fn drop(&mut self) {
            if !self.unlocked {
                unsafe {
                    let _ = self.buffer.Unlock2D();
                }
            }
        }
    }

    /// RAII guard ensuring `IMF2DBuffer::Unlock2D` runs even on early error or panic.
    struct Buffer2DLockGuard<'a> {
        buffer: &'a IMF2DBuffer,
        unlocked: bool,
    }

    impl<'a> Buffer2DLockGuard<'a> {
        fn new(buffer: &'a IMF2DBuffer) -> Self {
            Self { buffer, unlocked: false }
        }

        unsafe fn unlock(mut self) -> Result<()> {
            self.unlocked = true;
            unsafe { self.buffer.Unlock2D() }
        }
    }

    impl Drop for Buffer2DLockGuard<'_> {
        fn drop(&mut self) {
            if !self.unlocked {
                unsafe {
                    let _ = self.buffer.Unlock2D();
                }
            }
        }
    }

    /// RAII guard ensuring `IMFMediaBuffer::Unlock` runs even on early error or panic.
    struct MediaBufferLockGuard<'a> {
        buffer: &'a IMFMediaBuffer,
        unlocked: bool,
    }

    impl<'a> MediaBufferLockGuard<'a> {
        fn new(buffer: &'a IMFMediaBuffer) -> Self {
            Self { buffer, unlocked: false }
        }

        unsafe fn unlock(mut self) -> Result<()> {
            self.unlocked = true;
            unsafe { self.buffer.Unlock() }
        }
    }

    impl Drop for MediaBufferLockGuard<'_> {
        fn drop(&mut self) {
            if !self.unlocked {
                unsafe {
                    let _ = self.buffer.Unlock();
                }
            }
        }
    }

    /// The last returned frame; the reader is positioned right after it.
    struct Shown {
        start: i64,
        until: i64,
        png: usize,
    }

    /// YUV-to-RGB matrix and nominal-range parameters in 1/256 fixed point.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct YuvColor {
        y_scale: i32,
        y_offset: i32,
        c_rv: i32,
        c_gu: i32,
        c_gv: i32,
        c_bu: i32,
    }

    impl YuvColor {
        const BT709_STUDIO: Self = Self { y_scale: 298, y_offset: 16, c_rv: 459, c_gu: -55, c_gv: -136, c_bu: 541 };
        const BT601_STUDIO: Self = Self { y_scale: 298, y_offset: 16, c_rv: 409, c_gu: -100, c_gv: -208, c_bu: 516 };
        const BT709_FULL: Self = Self { y_scale: 256, y_offset: 0, c_rv: 403, c_gu: -48, c_gv: -120, c_bu: 475 };
        const BT601_FULL: Self = Self { y_scale: 256, y_offset: 0, c_rv: 359, c_gu: -88, c_gv: -183, c_bu: 454 };

        fn select(bt709: bool, full_range: bool) -> Self {
            match (bt709, full_range) {
                (true, false) => Self::BT709_STUDIO,
                (false, false) => Self::BT601_STUDIO,
                (true, true) => Self::BT709_FULL,
                (false, true) => Self::BT601_FULL,
            }
        }
    }

    /// Tightly cropped NV12 planes ready for off-thread BGR conversion.
    struct Nv12Frame {
        width: u32,
        height: u32,
        /// Whether the original crop origin had odd x/y coordinates.
        x_odd: bool,
        y_odd: bool,
        uv_stride: usize,
        y_plane: Vec<u8>,
        uv_plane: Vec<u8>,
        color: YuvColor,
    }

    enum FramePixels {
        Nv12(Nv12Frame),
        /// Tightly packed top-down BGRX (4 bytes per pixel).
        Bgrx { width: u32, height: u32, bytes: Vec<u8> },
    }

    /// Decoded pixels for unique request `index`.
    struct Job {
        index: usize,
        pixels: FramePixels,
    }

    type Encoded = (usize, Result<Vec<u8>>);

    pub fn extract(video: &Path, times_ms: &[u64], format: FrameFormat) -> Result<Vec<Vec<u8>>> {
        unsafe {
            let com = CoInitializeEx(None, COINIT_MULTITHREADED);
            let result = MFStartup(MF_VERSION, MFSTARTUP_FULL).and_then(|()| {
                let frames = read_frames(video, times_ms, format);
                let _ = MFShutdown();
                frames
            });
            if com.is_ok() {
                CoUninitialize();
            }
            result
        }
    }

    /// Converts media time in milliseconds to Media Foundation 100-nanosecond
    /// units, clamping safely below `i64::MAX` to avoid arithmetic overflow.
    fn ms_to_hns(ms: u64) -> i64 {
        i64::try_from(ms).unwrap_or(i64::MAX).min(i64::MAX / 10_000) * 10_000
    }

    /// Runs `attempt` across `modes` in order until one succeeds or returns a
    /// terminal error (such as requesting a timestamp past the end of video).
    fn try_modes_in_order<T, E>(
        modes: &[DecodeMode],
        mut attempt: impl FnMut(DecodeMode) -> std::result::Result<T, FallbackError<E>>,
    ) -> std::result::Result<(T, DecodeMode), FallbackError<E>> {
        let mut last_err = None;
        for &mode in modes {
            match attempt(mode) {
                Ok(value) => return Ok((value, mode)),
                Err(FallbackError::Terminal(err)) => return Err(FallbackError::Terminal(err)),
                Err(FallbackError::Retryable(err)) => last_err = Some(err),
            }
        }
        Err(FallbackError::Retryable(last_err.expect("modes must be non-empty")))
    }

    /// Mode order with `preferred` first, omitting `HardwareNv12` when DXVA is
    /// unavailable so software failures preserve the real Media Foundation error
    /// instead of overwriting it with `"DXVA device unavailable"`.
    fn decode_modes(preferred: DecodeMode, has_dxva: bool) -> Vec<DecodeMode> {
        let ordered = match preferred {
            DecodeMode::HardwareNv12 => [DecodeMode::HardwareNv12, DecodeMode::SoftwareNv12, DecodeMode::SoftwareRgb32],
            DecodeMode::SoftwareNv12 => [DecodeMode::SoftwareNv12, DecodeMode::SoftwareRgb32, DecodeMode::HardwareNv12],
            DecodeMode::SoftwareRgb32 => [DecodeMode::SoftwareRgb32, DecodeMode::SoftwareNv12, DecodeMode::HardwareNv12],
        };
        if has_dxva {
            ordered.into_iter().collect()
        } else {
            ordered.into_iter().filter(|&m| m != DecodeMode::HardwareNv12).collect()
        }
    }

    unsafe fn open_reader_with_mode(
        video: &Path,
        mode: DecodeMode,
        dxva: Option<&DxvaContext>,
        decoder_threads: Option<u32>,
    ) -> Result<IMFSourceReader> {
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 3)?;
            let attributes: IMFAttributes = attributes.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            match mode {
                DecodeMode::HardwareNv12 => {
                    let dxva = dxva.ok_or_else(|| windows::core::Error::new(E_FAIL, "DXVA device unavailable"))?;
                    attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
                    attributes.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &dxva.manager)?;
                }
                DecodeMode::SoftwareNv12 => {}
                DecodeMode::SoftwareRgb32 => {
                    attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
                }
            }
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(video), &attributes)?;
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(VIDEO, true)?;
            let wanted = MFCreateMediaType()?;
            wanted.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            let subtype = match mode {
                DecodeMode::HardwareNv12 | DecodeMode::SoftwareNv12 => &MFVideoFormat_NV12,
                DecodeMode::SoftwareRgb32 => &MFVideoFormat_RGB32,
            };
            wanted.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            reader.SetCurrentMediaType(VIDEO, None, &wanted)?;
            if mode != DecodeMode::HardwareNv12 {
                if let Some(threads) = decoder_threads {
                    configure_decoder_threads(&reader, threads);
                }
            }
            Ok(reader)
        }
    }

    /// Best-effort hint bounding per-reader software decoder threads when several
    /// readers run concurrently, preventing N readers from oversubscribing CPUs.
    unsafe fn configure_decoder_threads(reader: &IMFSourceReader, threads: u32) {
        unsafe {
            let Ok(ex) = reader.cast::<IMFSourceReaderEx>() else {
                return;
            };
            for index in 0..4 {
                let mut category = GUID::zeroed();
                let mut transform = None;
                if ex.GetTransformForStream(VIDEO, index, Some(&mut category), &mut transform).is_err() {
                    break;
                }
                if category != MFT_CATEGORY_VIDEO_DECODER {
                    continue;
                }
                if let Some(Ok(attrs)) = transform.map(|t| t.GetAttributes()) {
                    let _ = attrs.SetUINT32(&CODECAPI_AVDecNumWorkerThreads, threads);
                }
            }
        }
    }

    /// Partitions sorted unique times into balanced contiguous `(offset, slice)`
    /// chunks bounded by key-frame slots and `max_readers`.
    fn partition_times(unique_times: &[u64], max_readers: usize) -> Vec<(usize, &[u64])> {
        let n = unique_times.len();
        if n == 0 {
            return Vec::new();
        }
        let span_ms = unique_times[n - 1].saturating_sub(unique_times[0]);
        let gop_slots = usize::try_from(span_ms / 1_000 + 1).unwrap_or(usize::MAX);
        let parts = n.min(gop_slots).min(max_readers).max(1);
        let base = n / parts;
        let extra = n % parts;
        let mut chunks = Vec::with_capacity(parts);
        let mut offset = 0;
        for i in 0..parts {
            let size = base + usize::from(i < extra);
            chunks.push((offset, &unique_times[offset..offset + size]));
            offset += size;
        }
        chunks
    }

    /// Decodes the first timestamp of a chunk with automatic fallback through
    /// `modes` if reader creation, seek/decode, or pixel extraction fails.
    unsafe fn open_and_decode_first(
        video: &Path,
        modes: &[DecodeMode],
        dxva: Option<&DxvaContext>,
        decoder_threads: Option<u32>,
        first_time_ms: u64,
    ) -> Result<(IMFSourceReader, DecodeMode, Decoded, FramePixels)> {
        let target = ms_to_hns(first_time_ms);
        let ((reader, frame, pixels), mode) = try_modes_in_order(modes, |mode| unsafe {
            let reader = open_reader_with_mode(video, mode, dxva, decoder_threads)
                .map_err(FallbackError::Retryable)?;
            reader
                .SetCurrentPosition(&GUID::zeroed(), &position(target))
                .map_err(FallbackError::Retryable)?;
            let frame = decode_to(&reader, target)
                .map_err(FallbackError::Retryable)?
                .ok_or_else(|| {
                    FallbackError::Terminal(windows::core::Error::new(E_FAIL, "no video frame at that time"))
                })?;
            let pixels = extract_sample_pixels(&reader, &frame.sample, mode, dxva)
                .map_err(FallbackError::Retryable)?;
            Ok((reader, frame, pixels))
        })
        .map_err(FallbackError::into_inner)?;
        Ok((reader, mode, frame, pixels))
    }

    unsafe fn read_frames(video: &Path, times_ms: &[u64], format: FrameFormat) -> Result<Vec<Vec<u8>>> {
        unsafe {
            let mut unique_times = times_ms.to_vec();
            unique_times.sort_unstable();
            unique_times.dedup();

            // Fail fast on unreadable paths before creating D3D11 or worker threads.
            if std::fs::metadata(video).is_err() {
                return Err(windows::core::Error::new(E_FAIL, "video file not accessible"));
            }

            // Best-effort shared DXVA D3D11 device; if unavailable, software
            // modes run directly without retrying HardwareNv12.
            let dxva = DxvaContext::create().ok();
            let max_readers = if dxva.is_some() { MAX_DXVA_READERS } else { MAX_READERS };
            let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
            let chunks = partition_times(&unique_times, cpus.clamp(1, max_readers));
            let decoder_threads = Some((cpus / chunks.len()).clamp(1, 2) as u32);
            let preferred = if dxva.is_some() {
                DecodeMode::HardwareNv12
            } else {
                DecodeMode::SoftwareNv12
            };

            // Single unique timestamp: decode and encode inline with zero thread overhead.
            if unique_times.len() == 1 {
                let modes = decode_modes(preferred, dxva.is_some());
                let (reader, _mode, _frame, pixels) = open_and_decode_first(
                    video,
                    &modes,
                    dxva.as_ref(),
                    decoder_threads,
                    unique_times[0],
                )?;
                drop(reader);
                drop(dxva);
                let factory: IWICImagingFactory =
                    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
                let encoded = encode_frame(&factory, pixels, format)?;
                return Ok(vec![encoded; times_ms.len()]);
            }

            let encoder_count = cpus.clamp(1, MAX_ENCODERS).min(unique_times.len()).max(1);
            let (jobs, queue) = mpsc::sync_channel::<Job>(encoder_count * 2);
            let queue = Arc::new(Mutex::new(queue));
            let (done, results) = mpsc::channel::<Encoded>();
            let dxva_ref = dxva.as_ref();

            let unique_frames = std::thread::scope(|scope| -> Result<Vec<Vec<u8>>> {
                for _ in 0..encoder_count {
                    let (queue, done) = (Arc::clone(&queue), done.clone());
                    scope.spawn(move || encode_worker(queue, done, format));
                }
                // Drop parent references so if every encoder exits/panics, the
                // receiver closes immediately and `jobs.send` cannot deadlock.
                drop(queue);
                drop(done);

                let mut reader_handles = Vec::with_capacity(chunks.len().saturating_sub(1));
                for &(offset, part) in &chunks[1..] {
                    let jobs = jobs.clone();
                    reader_handles.push(scope.spawn(move || {
                        decode_worker(video, preferred, dxva_ref, decoder_threads, offset, part, jobs)
                    }));
                }

                // Chunk 0 runs on the calling thread and drops the last `jobs` sender.
                let first_result = decode_chunk_with_fallback(
                    video,
                    preferred,
                    dxva_ref,
                    decoder_threads,
                    chunks[0].0,
                    chunks[0].1,
                    jobs,
                );

                let mut chunk_results = Vec::with_capacity(chunks.len());
                chunk_results.push(first_result);
                for handle in reader_handles {
                    let res = handle.join().unwrap_or_else(|_| Err(windows::core::Error::from(E_FAIL)));
                    chunk_results.push(res);
                }

                // All `jobs` senders are dropped now; drain every encoder response cleanly.
                let mut frames: Vec<Option<Vec<u8>>> = vec![None; unique_times.len()];
                let mut failed = None;
                for (index, encoded) in results {
                    match encoded {
                        Ok(bytes) => frames[index] = Some(bytes),
                        Err(error) => failed = failed.or(Some(error)),
                    }
                }

                let mut same = vec![None; unique_times.len()];
                for (chunk_idx, result) in chunk_results.into_iter().enumerate() {
                    let part_same = result?;
                    let offset = chunks[chunk_idx].0;
                    same[offset..offset + part_same.len()].copy_from_slice(&part_same);
                }
                if let Some(error) = failed {
                    return Err(error);
                }

                let mut out: Vec<Vec<u8>> = Vec::with_capacity(unique_times.len());
                for (index, repeat) in same.into_iter().enumerate() {
                    // A repeat always names an earlier, encoded unique index in the same chunk.
                    let bytes = match repeat {
                        Some(earlier) => out[earlier].clone(),
                        None => frames[index].take().ok_or_else(|| windows::core::Error::from(E_FAIL))?,
                    };
                    out.push(bytes);
                }
                Ok(out)
            })?;
            drop(dxva);

            // Map unique sorted results back to the caller's original order (including duplicates).
            let mut out = Vec::with_capacity(times_ms.len());
            for &t in times_ms {
                let idx = unique_times.binary_search(&t).expect("every requested time is in unique_times");
                out.push(unique_frames[idx].clone());
            }
            Ok(out)
        }
    }

    fn decode_worker(
        video: &Path,
        preferred: DecodeMode,
        dxva: Option<&DxvaContext>,
        decoder_threads: Option<u32>,
        offset: usize,
        times_ms: &[u64],
        jobs: mpsc::SyncSender<Job>,
    ) -> Result<Vec<Option<usize>>> {
        unsafe {
            let com = CoInitializeEx(None, COINIT_MULTITHREADED);
            let result = decode_chunk_with_fallback(video, preferred, dxva, decoder_threads, offset, times_ms, jobs);
            if com.is_ok() {
                CoUninitialize();
            }
            result
        }
    }

    /// Encodes jobs until the queue closes. Every job gets an answer, so
    /// decoders never block on a full queue.
    fn encode_worker(queue: Arc<Mutex<mpsc::Receiver<Job>>>, done: mpsc::Sender<Encoded>, format: FrameFormat) {
        unsafe {
            let com = CoInitializeEx(None, COINIT_MULTITHREADED);
            let factory: Result<IWICImagingFactory> =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER);
            loop {
                let job = queue.lock().map_err(|_| ()).and_then(|queue| queue.recv().map_err(|_| ()));
                let Ok(job) = job else { break };
                let encoded = factory.clone().and_then(|factory| encode_frame(&factory, job.pixels, format));
                let _ = done.send((job.index, encoded));
            }
            drop(factory);
            if com.is_ok() {
                CoUninitialize();
            }
        }
    }

    /// Opens a reader for this chunk, decodes and extracts the first frame with
    /// full fallback across available decode modes before queuing any job, and
    /// then decodes the remaining timestamps in the chunk.
    unsafe fn decode_chunk_with_fallback(
        video: &Path,
        preferred: DecodeMode,
        dxva: Option<&DxvaContext>,
        decoder_threads: Option<u32>,
        offset: usize,
        times_ms: &[u64],
        jobs: mpsc::SyncSender<Job>,
    ) -> Result<Vec<Option<usize>>> {
        unsafe {
            let Some((&first_time, rest)) = times_ms.split_first() else {
                return Ok(Vec::new());
            };
            let modes = decode_modes(preferred, dxva.is_some());
            let (reader, mode, first_frame, first_pixels) =
                open_and_decode_first(video, &modes, dxva, decoder_threads, first_time)?;

            let mut same = Vec::with_capacity(times_ms.len());
            let first_target = ms_to_hns(first_time);
            let mut key_interval = KEY_FRAME_INTERVAL_HNS.max(first_target - first_frame.first);
            let mut last = (first_frame.on_screen && !first_frame.end).then_some(Shown {
                start: first_frame.start,
                until: first_frame.until,
                png: offset,
            });
            jobs.send(Job { index: offset, pixels: first_pixels })
                .map_err(|_| windows::core::Error::from(E_FAIL))?;
            same.push(None);

            for (rest_i, &time) in rest.iter().enumerate() {
                let index = offset + 1 + rest_i;
                let target = ms_to_hns(time);
                // The frame already returned is still on screen: same pixels.
                if let Some(shown) = last.as_ref().filter(|s| (s.start..s.until).contains(&target)) {
                    same.push(Some(shown.png));
                    continue;
                }
                let ahead = last.as_ref().is_some_and(|s| target >= s.until && target - s.until < key_interval / 2);
                let mut found = None;
                if ahead {
                    // Only the frame on screen at `target` counts; past the
                    // last frame the seek below decides, as it always did.
                    found = decode_to(&reader, target)?.filter(|frame| frame.on_screen);
                }
                if found.is_none() {
                    reader.SetCurrentPosition(&GUID::zeroed(), &position(target))?;
                    found = decode_to(&reader, target)?;
                    if let Some(frame) = &found {
                        key_interval = key_interval.max(target - frame.first);
                    }
                }
                let frame = found.ok_or_else(|| windows::core::Error::new(E_FAIL, "no video frame at that time"))?;
                last = (frame.on_screen && !frame.end).then_some(Shown {
                    start: frame.start,
                    until: frame.until,
                    png: index,
                });
                let pixels = extract_sample_pixels(&reader, &frame.sample, mode, dxva)?;
                jobs.send(Job { index, pixels }).map_err(|_| windows::core::Error::from(E_FAIL))?;
                same.push(None);
            }
            drop(reader);
            Ok(same)
        }
    }

    struct Decoded {
        sample: IMFSample,
        /// Timestamp of the first frame decoded (a key frame after a seek).
        first: i64,
        start: i64,
        until: i64,
        /// Shown at the target, not merely the last frame before the end.
        on_screen: bool,
        /// The stream ended with this read.
        end: bool,
    }

    /// Decodes forward to the frame on screen at `target` (or the last one
    /// before the end); after a seek, decoding starts at a key frame.
    unsafe fn decode_to(reader: &IMFSourceReader, target: i64) -> Result<Option<Decoded>> {
        unsafe {
            let (mut chosen, mut first) = (None, None);
            loop {
                let (mut flags, mut timestamp, mut sample) = (0u32, 0i64, None);
                reader.ReadSample(VIDEO, 0, None, Some(&mut flags), Some(&mut timestamp), Some(&mut sample))?;
                let end = flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0;
                if let Some(sample) = sample {
                    let until = timestamp + sample.GetSampleDuration().unwrap_or(0).max(1);
                    let on_screen = until > target;
                    let first = *first.get_or_insert(timestamp);
                    chosen = Some(Decoded { sample, first, start: timestamp, until, on_screen, end });
                    if on_screen {
                        return Ok(chosen);
                    }
                }
                if end {
                    return Ok(chosen.map(|frame| Decoded { end: true, ..frame }));
                }
            }
        }
    }

    fn position(hundred_ns: i64) -> PROPVARIANT {
        PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_I8,
                    Anonymous: PROPVARIANT_0_0_0 { hVal: hundred_ns },
                    ..Default::default()
                }),
            },
        }
    }

    #[derive(Clone, Copy)]
    struct Layout {
        width: u32,
        height: u32,
        stride: i32,
        /// Visible area `(x, y, width, height)`: decoders pad frames (e.g.
        /// 1080 to 1088 rows) beyond the display aperture.
        crop: (u32, u32, u32, u32),
        color: YuvColor,
    }

    unsafe fn frame_layout(media_type: &IMFMediaType, default_row_bytes_per_px: i32) -> Result<Layout> {
        unsafe {
            let size = media_type.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (width, height) = ((size >> 32) as u32, size as u32);
            if width == 0 || height == 0 {
                return Err(windows::core::Error::new(E_FAIL, "video frame has zero dimensions"));
            }
            let stride = media_type
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map_or(width as i32 * default_row_bytes_per_px, |s| s as i32);
            let mut area = MFVideoArea::default();
            let bytes = std::slice::from_raw_parts_mut((&raw mut area).cast::<u8>(), size_of::<MFVideoArea>());
            let crop = match media_type.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None) {
                Ok(()) => {
                    let x = (area.OffsetX.value.max(0) as u32).min(width.saturating_sub(1));
                    let y = (area.OffsetY.value.max(0) as u32).min(height.saturating_sub(1));
                    let w = (area.Area.cx.max(1) as u32).min(width - x);
                    let h = (area.Area.cy.max(1) as u32).min(height - y);
                    (x, y, w, h)
                }
                Err(_) => (0, 0, width, height),
            };
            // Match Windows MF Video Processor defaults: BT.709 for HD, BT.601 for SD.
            let bt709 = match media_type.GetUINT32(&MF_MT_YUV_MATRIX).ok() {
                Some(v) if v == MFVideoTransferMatrix_BT709.0 as u32 => true,
                Some(v) if v == MFVideoTransferMatrix_BT601.0 as u32 => false,
                _ => crop.3 >= 720 || crop.2 >= 1280,
            };
            let full_range = media_type
                .GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE)
                .ok()
                .is_some_and(|v| MFNominalRange(v as i32) == MFNominalRange_0_255);
            Ok(Layout { width, height, stride, crop, color: YuvColor::select(bt709, full_range) })
        }
    }

    unsafe fn extract_sample_pixels(
        reader: &IMFSourceReader,
        sample: &IMFSample,
        mode: DecodeMode,
        dxva: Option<&DxvaContext>,
    ) -> Result<FramePixels> {
        unsafe {
            let media_type = reader.GetCurrentMediaType(VIDEO)?;
            match mode {
                DecodeMode::HardwareNv12 | DecodeMode::SoftwareNv12 => {
                    let layout = frame_layout(&media_type, 1)?;
                    Ok(FramePixels::Nv12(copy_nv12(sample, &layout, dxva)?))
                }
                DecodeMode::SoftwareRgb32 => {
                    let layout = frame_layout(&media_type, 4)?;
                    let bytes = copy_bgrx(sample, &layout)?;
                    Ok(FramePixels::Bgrx { width: layout.crop.2, height: layout.crop.3, bytes })
                }
            }
        }
    }

    /// Validates raw pointer and offset invariants returned by
    /// `IMF2DBuffer2::Lock2DSize` before constructing a Rust slice.
    /// Returns `(pitch_bytes, available_bytes_from_scanline)`.
    fn validate_2d_lock(
        scanline: *const u8,
        buf_start: *const u8,
        buf_len: u32,
        pitch: i32,
    ) -> Result<(usize, usize)> {
        if scanline.is_null() || buf_start.is_null() {
            return Err(windows::core::Error::new(E_FAIL, "null NV12 2D buffer pointer"));
        }
        if pitch <= 0 {
            return Err(windows::core::Error::new(E_FAIL, "unexpected non-positive NV12 stride"));
        }
        let base = (scanline as usize)
            .checked_sub(buf_start as usize)
            .ok_or_else(|| windows::core::Error::new(E_FAIL, "invalid NV12 scanline pointer"))?;
        let avail = (buf_len as usize)
            .checked_sub(base)
            .ok_or_else(|| windows::core::Error::new(E_FAIL, "NV12 scanline past end of buffer"))?;
        Ok((pitch as usize, avail))
    }

    /// Validates raw pointer and stride returned by `IMFMediaBuffer::Lock`.
    fn validate_linear_lock(start: *const u8, stride: i32) -> Result<usize> {
        if start.is_null() {
            return Err(windows::core::Error::new(E_FAIL, "null NV12 buffer pointer"));
        }
        if stride <= 0 {
            return Err(windows::core::Error::new(E_FAIL, "unexpected non-positive NV12 stride"));
        }
        Ok(stride as usize)
    }

    /// Validates pointer and row pitch returned by `ID3D11DeviceContext::Map`.
    fn validate_dxgi_mapped_nv12(data: *const u8, row_pitch: u32, width: u32, height: u32) -> Result<usize> {
        if data.is_null() {
            return Err(windows::core::Error::new(E_FAIL, "null DXGI NV12 mapped pointer"));
        }
        let pitch = row_pitch as usize;
        if pitch < width as usize || height < 2 {
            return Err(windows::core::Error::new(E_FAIL, "invalid DXGI NV12 mapped layout"));
        }
        Ok(pitch)
    }

    /// Copies the visible cropped Y and UV planes from a contiguous NV12 slice
    /// with row stride `pitch`.
    fn extract_nv12_planes(raw: &[u8], pitch: usize, layout: &Layout) -> Result<Nv12Frame> {
        let Layout { width, height, crop: (x0, y0, crop_w, crop_h), color, .. } = *layout;
        let (w, h) = (width as usize, height as usize);
        let (x0, y0, crop_w_u, crop_h_u) = (x0 as usize, y0 as usize, crop_w as usize, crop_h as usize);
        if pitch < w
            || h < 2
            || crop_w_u == 0
            || crop_h_u == 0
            || x0.checked_add(crop_w_u).is_none_or(|end| end > w)
            || y0.checked_add(crop_h_u).is_none_or(|end| end > h)
        {
            return Err(windows::core::Error::new(E_FAIL, "invalid NV12 frame dimensions"));
        }
        let uv_plane_start = pitch.checked_mul(h).ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        let uv_y0 = y0 / 2;
        let uv_y1 = (y0 + crop_h_u).div_ceil(2);
        let uv_rows = uv_y1 - uv_y0;
        let uv_x0 = x0 & !1;
        let uv_x1 = (x0 + crop_w_u + 1) & !1;
        let uv_stride = uv_x1 - uv_x0;
        let needed = uv_plane_start
            .checked_add(uv_y1.checked_mul(pitch).ok_or_else(|| windows::core::Error::from(E_FAIL))?)
            .ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        if raw.len() < needed || uv_x1 > pitch {
            return Err(windows::core::Error::new(E_FAIL, "NV12 video buffer smaller than its frame"));
        }

        let mut y_plane = vec![0u8; crop_w_u * crop_h_u];
        if x0 == 0 && crop_w_u == pitch {
            let src_start = y0 * pitch;
            y_plane.copy_from_slice(&raw[src_start..src_start + crop_w_u * crop_h_u]);
        } else {
            for row in 0..crop_h_u {
                let src = (y0 + row) * pitch + x0;
                y_plane[row * crop_w_u..(row + 1) * crop_w_u].copy_from_slice(&raw[src..src + crop_w_u]);
            }
        }

        let mut uv_plane = vec![0u8; uv_stride * uv_rows];
        if uv_x0 == 0 && uv_stride == pitch {
            let src_start = uv_plane_start + uv_y0 * pitch;
            uv_plane.copy_from_slice(&raw[src_start..src_start + uv_stride * uv_rows]);
        } else {
            for row in 0..uv_rows {
                let src = uv_plane_start + (uv_y0 + row) * pitch + uv_x0;
                uv_plane[row * uv_stride..(row + 1) * uv_stride].copy_from_slice(&raw[src..src + uv_stride]);
            }
        }

        Ok(Nv12Frame {
            width: crop_w,
            height: crop_h,
            x_odd: (x0 & 1) != 0,
            y_odd: (y0 & 1) != 0,
            uv_stride,
            y_plane,
            uv_plane,
            color,
        })
    }

    unsafe fn copy_nv12(sample: &IMFSample, layout: &Layout, dxva: Option<&DxvaContext>) -> Result<Nv12Frame> {
        unsafe {
            // Fast path for DXVA hardware samples: read back directly from the
            // GPU ID3D11Texture2D slice without triggering a hidden MF copy.
            if let Some(dxva) = dxva {
                if sample.GetBufferCount().unwrap_or(0) == 1 {
                    if let Ok(buf0) = sample.GetBufferByIndex(0) {
                        if let Ok(dxgi_buf) = buf0.cast::<IMFDXGIBuffer>() {
                            let mut texture: Option<ID3D11Texture2D> = None;
                            dxgi_buf.GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())?;
                            let texture = texture.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
                            let subresource = dxgi_buf.GetSubresourceIndex()?;
                            return dxva.readback_nv12(&texture, subresource, layout);
                        }
                    }
                }
            }

            let buffer = sample.ConvertToContiguousBuffer()?;
            if let Ok(planar2) = buffer.cast::<IMF2DBuffer2>() {
                let (mut scanline, mut pitch, mut buf_start, mut buf_len) =
                    (std::ptr::null_mut(), 0i32, std::ptr::null_mut(), 0u32);
                planar2.Lock2DSize(
                    MF2DBuffer_LockFlags_Read,
                    &mut scanline,
                    &mut pitch,
                    &mut buf_start,
                    &mut buf_len,
                )?;
                let lock = Buffer2D2LockGuard::new(&planar2);
                let (pitch_u, avail) = validate_2d_lock(scanline, buf_start, buf_len, pitch)?;
                let raw = std::slice::from_raw_parts(scanline, avail);
                let frame = extract_nv12_planes(raw, pitch_u, layout)?;
                lock.unlock()?;
                return Ok(frame);
            }
            let (mut start, mut length) = (std::ptr::null_mut(), 0u32);
            buffer.Lock(&mut start, None, Some(&mut length))?;
            let lock = MediaBufferLockGuard::new(&buffer);
            let pitch_u = validate_linear_lock(start, layout.stride)?;
            let raw = std::slice::from_raw_parts(start, length as usize);
            let frame = extract_nv12_planes(raw, pitch_u, layout)?;
            lock.unlock()?;
            Ok(frame)
        }
    }

    /// Converts tightly cropped NV12 planes to top-down tightly packed 24bpp BGR.
    fn nv12_to_bgr24(frame: &Nv12Frame) -> Vec<u8> {
        let w = frame.width as usize;
        let h = frame.height as usize;
        let YuvColor { y_scale, y_offset, c_rv, c_gu, c_gv, c_bu } = frame.color;
        let mut bgr = vec![0u8; w * h * 3];

        // Fast path: even crop origin and even dimensions (standard H.264 4:2:0).
        // Processes 2x2 blocks so each UV sample and chroma offset is computed once per 4 pixels.
        if !frame.x_odd && !frame.y_odd && (w & 1) == 0 && (h & 1) == 0 {
            let row_bytes = w * 3;
            for (dst_pair, (y_pair, uv_row)) in bgr
                .chunks_exact_mut(row_bytes * 2)
                .zip(frame.y_plane.chunks_exact(w * 2).zip(frame.uv_plane.chunks_exact(frame.uv_stride)))
            {
                let (dst0, dst1) = dst_pair.split_at_mut(row_bytes);
                let (y0, y1) = y_pair.split_at(w);
                for (((d0, d1), (yp0, yp1)), uv) in dst0
                    .chunks_exact_mut(6)
                    .zip(dst1.chunks_exact_mut(6))
                    .zip(y0.chunks_exact(2).zip(y1.chunks_exact(2)))
                    .zip(uv_row.chunks_exact(2))
                {
                    let u = i32::from(uv[0]) - 128;
                    let v = i32::from(uv[1]) - 128;
                    let db = c_bu * u + 128;
                    let dg = c_gu * u + c_gv * v + 128;
                    let dr = c_rv * v + 128;

                    let c00 = y_scale * (i32::from(yp0[0]) - y_offset);
                    d0[0] = ((c00 + db) >> 8).clamp(0, 255) as u8;
                    d0[1] = ((c00 + dg) >> 8).clamp(0, 255) as u8;
                    d0[2] = ((c00 + dr) >> 8).clamp(0, 255) as u8;

                    let c01 = y_scale * (i32::from(yp0[1]) - y_offset);
                    d0[3] = ((c01 + db) >> 8).clamp(0, 255) as u8;
                    d0[4] = ((c01 + dg) >> 8).clamp(0, 255) as u8;
                    d0[5] = ((c01 + dr) >> 8).clamp(0, 255) as u8;

                    let c10 = y_scale * (i32::from(yp1[0]) - y_offset);
                    d1[0] = ((c10 + db) >> 8).clamp(0, 255) as u8;
                    d1[1] = ((c10 + dg) >> 8).clamp(0, 255) as u8;
                    d1[2] = ((c10 + dr) >> 8).clamp(0, 255) as u8;

                    let c11 = y_scale * (i32::from(yp1[1]) - y_offset);
                    d1[3] = ((c11 + db) >> 8).clamp(0, 255) as u8;
                    d1[4] = ((c11 + dg) >> 8).clamp(0, 255) as u8;
                    d1[5] = ((c11 + dr) >> 8).clamp(0, 255) as u8;
                }
            }
            return bgr;
        }

        // General path: handles odd crop origins or odd dimensions.
        let x_bias = usize::from(frame.x_odd);
        let y_bias = usize::from(frame.y_odd);
        for y in 0..h {
            let y_row = &frame.y_plane[y * w..(y + 1) * w];
            let uv_y = (y + y_bias) / 2;
            let uv_row = &frame.uv_plane[uv_y * frame.uv_stride..(uv_y + 1) * frame.uv_stride];
            let dst = &mut bgr[y * w * 3..(y + 1) * w * 3];
            for x in 0..w {
                let uv_x = (x + x_bias) & !1;
                let u = i32::from(uv_row[uv_x]) - 128;
                let v = i32::from(uv_row[uv_x + 1]) - 128;
                let c = y_scale * (i32::from(y_row[x]) - y_offset);
                let i = x * 3;
                dst[i] = ((c + c_bu * u + 128) >> 8).clamp(0, 255) as u8;
                dst[i + 1] = ((c + c_gu * u + c_gv * v + 128) >> 8).clamp(0, 255) as u8;
                dst[i + 2] = ((c + c_rv * v + 128) >> 8).clamp(0, 255) as u8;
            }
        }
        bgr
    }

    /// Top-down tightly packed BGRX rows of the visible area, whatever the
    /// buffer's stride sign.
    unsafe fn copy_bgrx(sample: &IMFSample, layout: &Layout) -> Result<Vec<u8>> {
        unsafe {
            let Layout { width, height, stride, crop: (x0, y0, crop_w, crop_h), .. } = *layout;
            let (w, h) = (width as usize, height as usize);
            let (x0_u, y0_u, crop_w_u, crop_h_u) = (x0 as usize, y0 as usize, crop_w as usize, crop_h as usize);
            if w == 0
                || h == 0
                || crop_w_u == 0
                || crop_h_u == 0
                || x0_u.checked_add(crop_w_u).is_none_or(|end| end > w)
                || y0_u.checked_add(crop_h_u).is_none_or(|end| end > h)
            {
                return Err(windows::core::Error::new(E_FAIL, "invalid BGRX frame dimensions"));
            }
            let row = crop_w_u * 4;
            let mut out = vec![0u8; row * crop_h_u];
            let buffer = sample.ConvertToContiguousBuffer()?;
            let copy_rows = |top: *const u8, pitch: isize, out: &mut [u8]| {
                for y in 0..crop_h_u {
                    let src = top.offset((y0_u + y) as isize * pitch).add(x0_u * 4);
                    std::ptr::copy_nonoverlapping(src, out[y * row..].as_mut_ptr(), row);
                }
            };
            if let Ok(planar) = buffer.cast::<IMF2DBuffer>() {
                let (mut top, mut pitch) = (std::ptr::null_mut(), 0i32);
                planar.Lock2D(&mut top, &mut pitch)?;
                let lock = Buffer2DLockGuard::new(&planar);
                if top.is_null() || pitch == 0 || (pitch.unsigned_abs() as usize) < w * 4 {
                    return Err(windows::core::Error::new(E_FAIL, "invalid BGRX 2D buffer"));
                }
                copy_rows(top, pitch as isize, &mut out);
                lock.unlock()?;
            } else {
                let (mut start, mut length) = (std::ptr::null_mut(), 0u32);
                buffer.Lock(&mut start, None, Some(&mut length))?;
                let lock = MediaBufferLockGuard::new(&buffer);
                let span = stride.unsigned_abs() as usize;
                if start.is_null() || span < w * 4 || (length as usize) < span * h {
                    return Err(windows::core::Error::new(E_FAIL, "video buffer smaller than its frame"));
                }
                let top = if stride < 0 { start.add(span * (h - 1)) } else { start };
                copy_rows(top, stride as isize, &mut out);
                lock.unlock()?;
            }
            Ok(out)
        }
    }

    #[repr(C)]
    union VariantPayload {
        flt_val: f32,
        _align: u64,
        _record: [*const std::ffi::c_void; 2],
    }

    /// Binary-compatible Win32 `VARIANT` carrying a `VT_R4` (`f32`) value,
    /// avoiding an extra `Win32_System_Ole` dependency feature.
    #[repr(C)]
    struct VariantF32 {
        vt: u16,
        reserved: [u16; 3],
        payload: VariantPayload,
    }

    /// Writes the WIC JPEG encoder `ImageQuality` property (`0.0..=1.0`) via
    /// `IPropertyBag2::Write` (frozen COM vtable slot 4).
    unsafe fn set_jpeg_quality(bag: &IPropertyBag2, quality: f32) -> Result<()> {
        unsafe {
            let mut name: Vec<u16> = "ImageQuality\0".encode_utf16().collect();
            let prop = PROPBAG2 {
                pstrName: PWSTR::from_raw(name.as_mut_ptr()),
                ..Default::default()
            };
            let value = VariantF32 {
                vt: VT_R4.0,
                reserved: [0; 3],
                payload: VariantPayload { flt_val: quality },
            };
            type WriteFn = unsafe extern "system" fn(
                *mut std::ffi::c_void,
                u32,
                *const PROPBAG2,
                *const VariantF32,
            ) -> HRESULT;
            let raw = bag.as_raw();
            let vtable = *(raw as *const *const usize);
            let write: WriteFn = std::mem::transmute(*vtable.add(4));
            write(raw, 1, &prop, &value).ok()
        }
    }

    unsafe fn encode_frame(factory: &IWICImagingFactory, pixels: FramePixels, format: FrameFormat) -> Result<Vec<u8>> {
        unsafe {
            match pixels {
                FramePixels::Nv12(frame) => {
                    let bgr = nv12_to_bgr24(&frame);
                    encode_bgr24(factory, frame.width, frame.height, &bgr, format, JPEG_IMAGE_QUALITY)
                }
                FramePixels::Bgrx { width, height, bytes } => {
                    // Drop the undefined fourth byte so both paths share the 24bpp BGR pipeline.
                    let mut bgr = Vec::with_capacity((width * height * 3) as usize);
                    for px in bytes.chunks_exact(4) {
                        bgr.extend_from_slice(&px[..3]);
                    }
                    encode_bgr24(factory, width, height, &bgr, format, JPEG_IMAGE_QUALITY)
                }
            }
        }
    }

    unsafe fn encode_bgr24(
        factory: &IWICImagingFactory,
        width: u32,
        height: u32,
        bgr: &[u8],
        format: FrameFormat,
        jpeg_quality: f32,
    ) -> Result<Vec<u8>> {
        unsafe {
            let bitmap =
                factory.CreateBitmapFromMemory(width, height, &GUID_WICPixelFormat24bppBGR, width * 3, bgr)?;
            let (out_w, out_h) = if width > MAX_FRAME_WIDTH {
                (MAX_FRAME_WIDTH, ((height as u64 * MAX_FRAME_WIDTH as u64) / width as u64).max(1) as u32)
            } else {
                (width, height)
            };
            let source: IWICBitmapSource = if out_w == width {
                bitmap.cast()?
            } else {
                let scaler = factory.CreateBitmapScaler()?;
                scaler.Initialize(&bitmap, out_w, out_h, WICBitmapInterpolationModeFant)?;
                scaler.cast()?
            };

            let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
            let container = match format {
                FrameFormat::Png => &GUID_ContainerFormatPng,
                FrameFormat::Jpeg => &GUID_ContainerFormatJpeg,
            };
            let encoder = factory.CreateEncoder(container, std::ptr::null())?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let (mut frame, mut options) = (None, None);
            encoder.CreateNewFrame(&mut frame, &mut options)?;
            let frame = frame.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            if format == FrameFormat::Jpeg {
                if let Some(bag) = options.as_ref() {
                    let _ = set_jpeg_quality(bag, jpeg_quality);
                }
            }
            frame.Initialize(options.as_ref())?;
            frame.SetSize(out_w, out_h)?;
            let mut pixel_format = GUID_WICPixelFormat24bppBGR;
            frame.SetPixelFormat(&mut pixel_format)?;
            frame.WriteSource(&source, std::ptr::null())?;
            frame.Commit()?;
            encoder.Commit()?;

            let mut size = 0u64;
            stream.Seek(0, STREAM_SEEK_END, Some(&mut size))?;
            stream.Seek(0, STREAM_SEEK_SET, None)?;
            let mut encoded = vec![0u8; size as usize];
            let mut read = 0u32;
            stream.Read(encoded.as_mut_ptr().cast(), size as u32, Some(&mut read)).ok()?;
            encoded.truncate(read as usize);
            Ok(encoded)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn try_modes_in_order_falls_back_on_open_and_first_decode_failures_but_stops_on_terminal() {
            // Case 1: Hardware opens fine, fails on first decode/extract -> falls back to SoftwareNv12.
            let mut tried = Vec::new();
            let (chosen, mode) = try_modes_in_order(&DECODE_MODES, |mode| {
                tried.push(mode);
                match mode {
                    DecodeMode::HardwareNv12 => {
                        let _opened = "hw-reader";
                        Err(FallbackError::Retryable("first ReadSample / DXGI readback failed"))
                    }
                    DecodeMode::SoftwareNv12 => Ok("sw-nv12-first-frame"),
                    DecodeMode::SoftwareRgb32 => Ok("sw-rgb32-first-frame"),
                }
            })
            .unwrap();
            assert_eq!(chosen, "sw-nv12-first-frame");
            assert_eq!(mode, DecodeMode::SoftwareNv12);
            assert_eq!(tried, vec![DecodeMode::HardwareNv12, DecodeMode::SoftwareNv12]);

            // Case 2: Both NV12 modes fail at first frame copy -> falls back to SoftwareRgb32.
            let mut tried_all = Vec::new();
            let (chosen, mode) = try_modes_in_order(&DECODE_MODES, |mode| {
                tried_all.push(mode);
                match mode {
                    DecodeMode::SoftwareRgb32 => Ok("sw-rgb32-first-frame"),
                    _ => Err(FallbackError::Retryable("nv12 surface copy failed")),
                }
            })
            .unwrap();
            assert_eq!(chosen, "sw-rgb32-first-frame");
            assert_eq!(mode, DecodeMode::SoftwareRgb32);
            assert_eq!(tried_all, DECODE_MODES);

            // Case 3: Terminal error (e.g. timestamp past end of video) stops immediately without retrying.
            let mut tried_terminal = Vec::new();
            let err = try_modes_in_order(&DECODE_MODES, |mode| {
                tried_terminal.push(mode);
                Err::<&str, _>(FallbackError::Terminal("no video frame at that time"))
            })
            .unwrap_err();
            assert!(matches!(err, FallbackError::Terminal("no video frame at that time")));
            assert_eq!(tried_terminal, vec![DecodeMode::HardwareNv12]);
        }

        #[test]
        fn lock_validators_reject_null_oob_and_non_positive_strides() {
            let buf = [0u8; 64];
            let base = buf.as_ptr();

            // Null pointers rejected.
            assert!(validate_2d_lock(std::ptr::null(), base, 64, 16).is_err());
            assert!(validate_2d_lock(base, std::ptr::null(), 64, 16).is_err());
            assert!(validate_linear_lock(std::ptr::null(), 16).is_err());
            assert!(validate_dxgi_mapped_nv12(std::ptr::null(), 16, 16, 4).is_err());

            // Non-positive strides rejected.
            assert!(validate_2d_lock(base, base, 64, 0).is_err());
            assert!(validate_2d_lock(base, base, 64, -16).is_err());
            assert!(validate_linear_lock(base, 0).is_err());
            assert!(validate_linear_lock(base, -16).is_err());
            assert!(validate_dxgi_mapped_nv12(base, 8, 16, 4).is_err());

            // Out-of-bounds scanline (base > buf_len or scanline < buf_start) rejected.
            let past_end = base.wrapping_add(65);
            assert!(validate_2d_lock(past_end, base, 64, 16).is_err());
            let before_start = base.wrapping_add(16);
            assert!(validate_2d_lock(base, before_start, 64, 16).is_err());

            // Valid offsets succeed with exact remaining byte count.
            let mid = base.wrapping_add(16);
            assert_eq!(validate_2d_lock(mid, base, 64, 16).unwrap(), (16, 48));
            assert_eq!(validate_linear_lock(base, 16).unwrap(), 16);
            assert_eq!(validate_dxgi_mapped_nv12(base, 32, 16, 4).unwrap(), 32);
        }

        #[test]
        fn partition_times_keeps_single_gop_on_one_reader_and_spreads_across_gops() {
            // 8 times within 500 ms -> 1 reader (avoid duplicate GOP decode).
            let dense_short = [1000, 1050, 1100, 1200, 1250, 1300, 1400, 1500];
            assert_eq!(partition_times(&dense_short, 8), vec![(0, &dense_short[..])]);

            // 8 times spread across 90 s -> 8 balanced readers.
            let spread_8 = [5_000, 15_000, 25_000, 35_000, 45_000, 55_000, 65_000, 75_000];
            let chunks = partition_times(&spread_8, 8);
            assert_eq!(chunks.len(), 8);
            assert_eq!(chunks[0], (0, &spread_8[0..1]));
            assert_eq!(chunks[7], (7, &spread_8[7..8]));

            // 10 times across 10 s with 8 readers -> balanced [2, 2, 1, 1, 1, 1, 1, 1].
            let ten: Vec<u64> = (0..10).map(|i| i * 1_100).collect();
            let chunks = partition_times(&ten, 8);
            assert_eq!(chunks.len(), 8);
            let lengths: Vec<usize> = chunks.iter().map(|(_, s)| s.len()).collect();
            assert_eq!(lengths, vec![2, 2, 1, 1, 1, 1, 1, 1]);
        }

        #[test]
        fn nv12_crop_and_conversion_handles_padding_stride_and_odd_crop() {
            // 4x4 NV12 frame with padded pitch = 6.
            let pitch = 6usize;
            let height = 4usize;
            let mut raw = vec![0u8; pitch * (height + height / 2)];
            // Studio white (Y=235, U=128, V=128) in top-left 2x2; studio black (Y=16, U=128, V=128) elsewhere.
            for y in 0..height {
                for x in 0..4 {
                    raw[y * pitch + x] = if x < 2 && y < 2 { 235 } else { 16 };
                }
            }
            for uv_y in 0..height / 2 {
                for uv_x in 0..4 {
                    raw[pitch * height + uv_y * pitch + uv_x] = 128;
                }
            }

            // Even crop (0, 0, 4, 4) -> fast path.
            let layout = Layout { width: 4, height: 4, stride: 6, crop: (0, 0, 4, 4), color: YuvColor::BT709_STUDIO };
            let nv12 = extract_nv12_planes(&raw, pitch, &layout).unwrap();
            let bgr = nv12_to_bgr24(&nv12);
            assert_eq!(&bgr[0..3], &[255, 255, 255]); // (0, 0) white
            assert_eq!(&bgr[6..9], &[0, 0, 0]); // (2, 0) black
            assert_eq!(&bgr[(2 * 4) * 3..(2 * 4) * 3 + 3], &[0, 0, 0]); // (0, 2) black

            // Odd crop (1, 1, 2, 2) -> general path: (1,1) white, others black.
            let odd_layout =
                Layout { width: 4, height: 4, stride: 6, crop: (1, 1, 2, 2), color: YuvColor::BT709_STUDIO };
            let odd_nv12 = extract_nv12_planes(&raw, pitch, &odd_layout).unwrap();
            let odd_bgr = nv12_to_bgr24(&odd_nv12);
            assert_eq!(&odd_bgr[0..3], &[255, 255, 255]);
            assert_eq!(&odd_bgr[3..6], &[0, 0, 0]);
            assert_eq!(&odd_bgr[6..9], &[0, 0, 0]);
            assert_eq!(&odd_bgr[9..12], &[0, 0, 0]);

            // Out-of-bounds crop rectangles are rejected cleanly.
            let bad_x = Layout { width: 4, height: 4, stride: 6, crop: (3, 0, 2, 4), color: YuvColor::BT709_STUDIO };
            let bad_y = Layout { width: 4, height: 4, stride: 6, crop: (0, 3, 4, 2), color: YuvColor::BT709_STUDIO };
            assert!(extract_nv12_planes(&raw, pitch, &bad_x).is_err());
            assert!(extract_nv12_planes(&raw, pitch, &bad_y).is_err());

            // Truncated buffer is rejected cleanly.
            assert!(extract_nv12_planes(&raw[..raw.len() - 1], pitch, &layout).is_err());
        }

        #[test]
        fn all_decode_modes_produce_identical_png_bytes() {
            struct TempClip(std::path::PathBuf);
            impl Drop for TempClip {
                fn drop(&mut self) {
                    let _ = std::fs::remove_file(&self.0);
                }
            }

            let clip = TempClip(
                std::env::temp_dir().join(format!("recorder-mcp-modes-{}.mp4", std::process::id())),
            );
            let (width, height, fps) = (320u32, 180u32, 30u32);
            let pack = |hi: u32, lo: u32| (u64::from(hi) << 32) | u64::from(lo);

            unsafe {
                let com = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();

                let sink = MFCreateSinkWriterFromURL(&HSTRING::from(clip.0.as_os_str()), None, None).unwrap();
                let make_type = |subtype: &GUID| {
                    let mt = MFCreateMediaType().unwrap();
                    mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
                    mt.SetGUID(&MF_MT_SUBTYPE, subtype).unwrap();
                    mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).unwrap();
                    mt.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height)).unwrap();
                    mt.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).unwrap();
                    mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).unwrap();
                    mt
                };
                let out_type = make_type(&MFVideoFormat_H264);
                out_type.SetUINT32(&MF_MT_AVG_BITRATE, 1_000_000).unwrap();
                let stream = sink.AddStream(&out_type).unwrap();
                let in_type = make_type(&MFVideoFormat_RGB32);
                in_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4).unwrap();
                sink.SetInputMediaType(stream, &in_type, None).unwrap();
                sink.BeginWriting().unwrap();

                let len = (width * height * 4) as usize;
                for frame in 0..30u32 {
                    let mut bgra = vec![0u8; len];
                    for (i, px) in bgra.chunks_exact_mut(4).enumerate() {
                        let (x, y) = ((i % width as usize) as u32, (i / width as usize) as u32);
                        px.copy_from_slice(&[(x + frame * 7) as u8, (y + frame * 3) as u8, (frame * 8) as u8, 255]);
                    }
                    let buffer = MFCreateMemoryBuffer(len as u32).unwrap();
                    let mut data = std::ptr::null_mut();
                    buffer.Lock(&mut data, None, None).unwrap();
                    std::ptr::copy_nonoverlapping(bgra.as_ptr(), data, len);
                    buffer.Unlock().unwrap();
                    buffer.SetCurrentLength(len as u32).unwrap();
                    let sample = MFCreateSample().unwrap();
                    sample.AddBuffer(&buffer).unwrap();
                    sample.SetSampleTime(i64::from(frame) * 10_000_000 / i64::from(fps)).unwrap();
                    sample.SetSampleDuration(10_000_000 / i64::from(fps)).unwrap();
                    sink.WriteSample(stream, &sample).unwrap();
                }
                sink.Finalize().unwrap();
                drop(sink);

                let dxva = DxvaContext::create().ok();
                let factory: IWICImagingFactory =
                    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap();
                let target = 400i64 * 10_000;
                let mut results = Vec::new();
                for mode in DECODE_MODES {
                    let Ok(reader) = open_reader_with_mode(&clip.0, mode, dxva.as_ref(), Some(1)) else {
                        // Hardware DXVA mode may be unavailable on headless hosts; software fallbacks must succeed.
                        assert_eq!(mode, DecodeMode::HardwareNv12, "{mode:?} fallback must succeed");
                        continue;
                    };
                    reader.SetCurrentPosition(&GUID::zeroed(), &position(target)).unwrap();
                    let frame = decode_to(&reader, target).unwrap().unwrap();
                    if mode == DecodeMode::HardwareNv12 {
                        let buf0 = frame.sample.GetBufferByIndex(0).unwrap();
                        let is_dxgi = buf0.cast::<IMFDXGIBuffer>().is_ok();
                        eprintln!("HardwareNv12 DXGI GPU surface active: {is_dxgi}");
                    }
                    let pixels = extract_sample_pixels(&reader, &frame.sample, mode, dxva.as_ref()).unwrap();
                    let png = encode_frame(&factory, pixels, FrameFormat::Png).unwrap();
                    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
                    results.push((mode, png));
                }
                drop(factory);
                drop(dxva);
                let _ = MFShutdown();
                if com.is_ok() {
                    CoUninitialize();
                }

                assert!(results.len() >= 2, "at least SoftwareNv12 and SoftwareRgb32 must run");
                let (_, reference) = &results[0];
                for (mode, png) in &results[1..] {
                    assert_eq!(png, reference, "{mode:?} PNG bytes differ from {:?}", results[0].0);
                }
            }
        }

        #[test]
        fn ms_to_hns_clamps_huge_timestamps_without_overflow() {
            assert_eq!(ms_to_hns(0), 0);
            assert_eq!(ms_to_hns(1_500), 15_000_000);
            let max_safe_ms = (i64::MAX / 10_000) as u64;
            let max_hns = (i64::MAX / 10_000) * 10_000;
            assert_eq!(ms_to_hns(max_safe_ms), max_hns);
            assert_eq!(ms_to_hns(max_safe_ms + 1), max_hns);
            assert_eq!(ms_to_hns(i64::MAX as u64), max_hns);
            assert_eq!(ms_to_hns(u64::MAX), max_hns);
        }

        #[test]
        fn decode_modes_omits_hardware_when_dxva_unavailable_and_preserves_software_error() {
            assert_eq!(
                decode_modes(DecodeMode::HardwareNv12, true),
                vec![DecodeMode::HardwareNv12, DecodeMode::SoftwareNv12, DecodeMode::SoftwareRgb32]
            );
            assert_eq!(
                decode_modes(DecodeMode::SoftwareNv12, false),
                vec![DecodeMode::SoftwareNv12, DecodeMode::SoftwareRgb32]
            );
            assert_eq!(
                decode_modes(DecodeMode::HardwareNv12, false),
                vec![DecodeMode::SoftwareNv12, DecodeMode::SoftwareRgb32]
            );

            // On a corrupt file with `dxva = None`, software modes fail with a
            // real Media Foundation error — never "DXVA device unavailable".
            struct TempFile(std::path::PathBuf);
            impl Drop for TempFile {
                fn drop(&mut self) {
                    let _ = std::fs::remove_file(&self.0);
                }
            }
            let corrupt = TempFile(
                std::env::temp_dir().join(format!("recorder-mcp-corrupt-{}.mp4", std::process::id())),
            );
            std::fs::write(&corrupt.0, b"not a valid mp4 container").unwrap();

            unsafe {
                let com = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
                let modes = decode_modes(DecodeMode::SoftwareNv12, false);
                let err = open_and_decode_first(&corrupt.0, &modes, None, Some(1), 0)
                    .err()
                    .expect("corrupt mp4 must fail");
                let _ = MFShutdown();
                if com.is_ok() {
                    CoUninitialize();
                }
                assert!(
                    !err.message().contains("DXVA device unavailable"),
                    "real MF error was overwritten: {err}"
                );
            }
        }

        #[test]
        fn jpeg_quality_property_is_applied_to_wic_encoder() {
            // Verify Win32 VARIANT ABI layout matches target pointer width.
            #[cfg(target_pointer_width = "64")]
            assert_eq!(size_of::<VariantF32>(), 24);
            #[cfg(target_pointer_width = "32")]
            assert_eq!(size_of::<VariantF32>(), 16);
            assert_eq!(align_of::<VariantF32>(), 8);

            // Textured 256x256 BGR24 image with high-frequency detail so JPEG quality visibly changes size.
            let (width, height) = (256u32, 256u32);
            let mut bgr = Vec::with_capacity((width * height * 3) as usize);
            for y in 0..height {
                for x in 0..width {
                    let b = ((x.wrapping_mul(37) ^ y.wrapping_mul(17)) & 0xFF) as u8;
                    let g = ((x.wrapping_mul(13).wrapping_add(y.wrapping_mul(29))) & 0xFF) as u8;
                    let r = ((x.wrapping_mul(7) ^ y.wrapping_mul(53)) & 0xFF) as u8;
                    bgr.extend_from_slice(&[b, g, r]);
                }
            }

            unsafe {
                let com = CoInitializeEx(None, COINIT_MULTITHREADED);
                let factory: IWICImagingFactory =
                    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap();

                // Verify IPropertyBag2::Write returns Ok(()) directly.
                let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true).unwrap();
                let encoder = factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null()).unwrap();
                encoder.Initialize(&stream, WICBitmapEncoderNoCache).unwrap();
                let (mut frame, mut options) = (None, None);
                encoder.CreateNewFrame(&mut frame, &mut options).unwrap();
                set_jpeg_quality(options.as_ref().expect("JPEG encoder provides IPropertyBag2"), JPEG_IMAGE_QUALITY)
                    .expect("IPropertyBag2::Write ImageQuality must succeed");
                drop(frame);
                drop(options);
                drop(encoder);
                drop(stream);

                let q_low = encode_bgr24(&factory, width, height, &bgr, FrameFormat::Jpeg, 0.15).unwrap();
                let q_mid = encode_bgr24(&factory, width, height, &bgr, FrameFormat::Jpeg, JPEG_IMAGE_QUALITY).unwrap();
                let q_high = encode_bgr24(&factory, width, height, &bgr, FrameFormat::Jpeg, 0.99).unwrap();
                drop(factory);
                if com.is_ok() {
                    CoUninitialize();
                }

                for bytes in [&q_low, &q_mid, &q_high] {
                    assert!(bytes.starts_with(&[0xFF, 0xD8, 0xFF]));
                }
                assert!(
                    q_low.len() < q_mid.len() && q_mid.len() < q_high.len(),
                    "expected q_low ({}) < q_mid ({}) < q_high ({})",
                    q_low.len(),
                    q_mid.len(),
                    q_high.len()
                );
            }
        }

        #[test]
        fn raii_media_buffer_lock_guard_unlocks_on_unwind() {
            unsafe {
                let com = CoInitializeEx(None, COINIT_MULTITHREADED);
                MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
                let buffer = MFCreate2DMediaBuffer(16, 16, MFVideoFormat_NV12.data1, false).unwrap();
                let planar = buffer.cast::<IMF2DBuffer>().unwrap();
                let (mut scanline, mut pitch) = (std::ptr::null_mut(), 0);

                let mut ptr = std::ptr::null_mut();
                buffer.Lock(&mut ptr, None, None).unwrap();
                let guard = MediaBufferLockGuard::new(&buffer);
                // Media Foundation forbids mixing Lock and Lock2D. Unlike a
                // second Lock, this observes whether the first lock is still held.
                assert!(planar.Lock2D(&mut scanline, &mut pitch).is_err());
                let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    let _guard = guard;
                    panic!("simulated panic while buffer is locked");
                }));
                assert!(unwound.is_err());

                planar.Lock2D(&mut scanline, &mut pitch).unwrap();
                planar.Unlock2D().unwrap();

                drop(planar);
                drop(buffer);
                let _ = MFShutdown();
                if com.is_ok() {
                    CoUninitialize();
                }
            }
        }
    }
}
