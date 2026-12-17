//! Still frames from a recording's `video.mp4` (Media Foundation source
//! reader to RGB32, then WIC to PNG).

use std::path::Path;

/// Most frames one `get_frames` call may return.
pub const MAX_FRAMES: u64 = 8;
/// Wider frames are scaled down (aspect kept) to bound image size.
pub const MAX_FRAME_WIDTH: u32 = 1280;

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
    #[cfg(windows)]
    {
        media::extract(video, times_ms).map_err(|e| format!("frame extraction failed: {e}"))
    }
    #[cfg(not(windows))]
    {
        let _ = (video, times_ms);
        Err("frame extraction needs Windows Media Foundation".into())
    }
}

#[cfg(windows)]
mod media {
    use super::MAX_FRAME_WIDTH;
    use std::mem::ManuallyDrop;
    use std::path::Path;
    use windows::Win32::Foundation::{E_FAIL, HGLOBAL};
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::StructuredStorage::{
        CreateStreamOnHGlobal, PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
        STREAM_SEEK_END, STREAM_SEEK_SET,
    };
    use windows::Win32::System::Variant::VT_I8;
    use windows::core::{GUID, HSTRING, Interface, Result};

    const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

    pub fn extract(video: &Path, times_ms: &[u64]) -> Result<Vec<Vec<u8>>> {
        unsafe {
            let com = CoInitializeEx(None, COINIT_MULTITHREADED);
            let result = MFStartup(MF_VERSION, MFSTARTUP_FULL).and_then(|()| {
                let frames = read_frames(video, times_ms);
                let _ = MFShutdown();
                frames
            });
            if com.is_ok() {
                CoUninitialize();
            }
            result
        }
    }

    unsafe fn read_frames(video: &Path, times_ms: &[u64]) -> Result<Vec<Vec<u8>>> {
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1)?;
            let attributes: IMFAttributes = attributes.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(video), &attributes)?;
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(VIDEO, true)?;
            let wanted = MFCreateMediaType()?;
            wanted.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            wanted.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            reader.SetCurrentMediaType(VIDEO, None, &wanted)?;
            let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;

            let mut pngs = Vec::with_capacity(times_ms.len());
            for &time in times_ms {
                let target = i64::try_from(time).unwrap_or(i64::MAX / 10_000) * 10_000;
                reader.SetCurrentPosition(&GUID::zeroed(), &position(target))?;
                // Seeking lands on a key frame; decode forward to the frame
                // on screen at `target` (or the last one before the end).
                let mut chosen = None;
                loop {
                    let (mut flags, mut timestamp, mut sample) = (0u32, 0i64, None);
                    reader.ReadSample(VIDEO, 0, None, Some(&mut flags), Some(&mut timestamp), Some(&mut sample))?;
                    if let Some(sample) = sample {
                        let shown_until = timestamp + sample.GetSampleDuration().unwrap_or(0).max(1);
                        chosen = Some(sample);
                        if shown_until > target {
                            break;
                        }
                    }
                    if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                        break;
                    }
                }
                let sample = chosen.ok_or_else(|| windows::core::Error::new(E_FAIL, "no video frame at that time"))?;
                let layout = frame_layout(&reader.GetCurrentMediaType(VIDEO)?)?;
                let pixels = copy_pixels(&sample, &layout)?;
                pngs.push(encode_png(&factory, layout.crop.2, layout.crop.3, &pixels)?);
            }
            Ok(pngs)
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
    }

    unsafe fn frame_layout(media_type: &IMFMediaType) -> Result<Layout> {
        unsafe {
            let size = media_type.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (width, height) = ((size >> 32) as u32, size as u32);
            let stride = media_type.GetUINT32(&MF_MT_DEFAULT_STRIDE).map_or(width as i32 * 4, |s| s as i32);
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
            Ok(Layout { width, height, stride, crop })
        }
    }

    /// Top-down tightly packed BGRX rows of the visible area, whatever the
    /// buffer's stride sign.
    unsafe fn copy_pixels(sample: &IMFSample, layout: &Layout) -> Result<Vec<u8>> {
        unsafe {
            let Layout { width, height, stride, crop: (x0, y0, crop_w, crop_h) } = *layout;
            let row = crop_w as usize * 4;
            let mut out = vec![0u8; row * crop_h as usize];
            let buffer = sample.ConvertToContiguousBuffer()?;
            let copy_rows = |top: *const u8, pitch: isize, out: &mut [u8]| {
                for y in 0..crop_h as usize {
                    let src = top.offset((y0 as usize + y) as isize * pitch).add(x0 as usize * 4);
                    std::ptr::copy_nonoverlapping(src, out[y * row..].as_mut_ptr(), row);
                }
            };
            if let Ok(planar) = buffer.cast::<IMF2DBuffer>() {
                let (mut top, mut pitch) = (std::ptr::null_mut(), 0i32);
                planar.Lock2D(&mut top, &mut pitch)?;
                copy_rows(top, pitch as isize, &mut out);
                planar.Unlock2D()?;
            } else {
                let (mut start, mut length) = (std::ptr::null_mut(), 0u32);
                buffer.Lock(&mut start, None, Some(&mut length))?;
                let span = stride.unsigned_abs() as usize;
                if span < width as usize * 4 || (length as usize) < span * height as usize {
                    buffer.Unlock()?;
                    return Err(windows::core::Error::new(E_FAIL, "video buffer smaller than its frame"));
                }
                let top = if stride < 0 { start.add(span * (height as usize - 1)) } else { start };
                copy_rows(top, stride as isize, &mut out);
                buffer.Unlock()?;
            }
            Ok(out)
        }
    }

    unsafe fn encode_png(factory: &IWICImagingFactory, width: u32, height: u32, bgrx: &[u8]) -> Result<Vec<u8>> {
        unsafe {
            let bitmap = factory.CreateBitmapFromMemory(width, height, &GUID_WICPixelFormat32bppBGR, width * 4, bgrx)?;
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
            // RGB32's fourth byte is undefined; drop it rather than ship it as alpha.
            let converter = factory.CreateFormatConverter()?;
            converter.Initialize(&source, &GUID_WICPixelFormat24bppBGR, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;

            let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
            let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let (mut frame, mut options) = (None, None);
            encoder.CreateNewFrame(&mut frame, &mut options)?;
            let frame = frame.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            frame.Initialize(options.as_ref())?;
            frame.SetSize(out_w, out_h)?;
            let mut format = GUID_WICPixelFormat24bppBGR;
            frame.SetPixelFormat(&mut format)?;
            frame.WriteSource(&converter, std::ptr::null())?;
            frame.Commit()?;
            encoder.Commit()?;

            let mut size = 0u64;
            stream.Seek(0, STREAM_SEEK_END, Some(&mut size))?;
            stream.Seek(0, STREAM_SEEK_SET, None)?;
            let mut png = vec![0u8; size as usize];
            let mut read = 0u32;
            stream.Read(png.as_mut_ptr().cast(), size as u32, Some(&mut read)).ok()?;
            png.truncate(read as usize);
            Ok(png)
        }
    }
}
