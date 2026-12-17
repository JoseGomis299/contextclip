//! Media Foundation Sink Writer: H.264 video and AAC audio streams in one MP4.
//! Every object here lives on the recorder's MTA worker thread.

use crate::{
    compose::{init_bytes, FrameSize},
    media::{to_hns, AudioFormat},
};
use std::{fmt, mem::MaybeUninit, path::Path, time::Duration};
use windows::{
    core::{Interface, GUID, HSTRING},
    Win32::{Media::MediaFoundation::*, System::Com::CoTaskMemFree},
};

/// Whether the H.264 encoder MFT is a hardware transform, with evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncoderKind {
    /// The MFT carries `MFT_ENUM_HARDWARE_URL_Attribute`.
    Hardware,
    /// The MFT has no hardware URL and its CLSID is the Microsoft software
    /// H.264 encoder (`CLSID_MSH264EncoderMFT`).
    Software,
    /// Neither is proven (e.g. no hardware URL, unknown CLSID) or the pipeline
    /// did not expose the encoder; nothing is claimed.
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncoderInfo {
    pub kind: EncoderKind,
    /// `MFT_FRIENDLY_NAME_Attribute` of the instance or of its hardware
    /// registration, else the hardware URL, else the Microsoft software MFT.
    pub name: Option<String>,
}

impl fmt::Display for EncoderInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            EncoderKind::Hardware => "hardware",
            EncoderKind::Software => "software",
            EncoderKind::Unknown => "unknown",
        };
        write!(f, "{kind} H.264 encoder ({})", self.name.as_deref().unwrap_or("unnamed MFT"))
    }
}

pub(crate) struct MediaFoundation;

impl MediaFoundation {
    pub fn startup() -> windows::core::Result<Self> {
        // SAFETY: paired with MFShutdown in Drop; COM is initialized by the caller.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL)? };
        Ok(Self)
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        // SAFETY: balances the successful MFStartup above.
        let _ = unsafe { MFShutdown() };
    }
}

pub(crate) struct Writer {
    sink: IMFSinkWriter,
    video: u32,
    audio: Vec<u32>,
    size: FrameSize,
    pub encoder: EncoderInfo,
}

const fn pack(high: u32, low: u32) -> u64 {
    (high as u64) << 32 | low as u64
}

impl Writer {
    /// `size` must already be even; samples are top-down BGRA of that size.
    pub fn create(
        path: &Path,
        size: FrameSize,
        fps: u32,
        bitrate: u32,
        tracks: &[AudioFormat],
    ) -> windows::core::Result<Self> {
        // SAFETY: plain COM calls on owned objects; pointers are locals.
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 2)?;
            let attributes = attributes.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            attributes.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
            let sink = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attributes)?;

            let output = video_type(&MFVideoFormat_H264, size, fps)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            let video = sink.AddStream(&output)?;
            let input = video_type(&MFVideoFormat_RGB32, size, fps)?;
            // Positive stride: rows are top-down, as captured.
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, size.width * 4)?;
            // A key frame every second: frame extraction seeks to the key
            // frame before a time and decodes forward from there, and
            // encoders default to several seconds between key frames.
            let mut encoding = None;
            MFCreateAttributes(&mut encoding, 1)?;
            let encoding = encoding.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            encoding.SetUINT32(&CODECAPI_AVEncMPVGOPSize, fps)?;
            sink.SetInputMediaType(video, &input, &encoding)?;

            let mut audio = Vec::with_capacity(tracks.len());
            for format in tracks {
                let output = audio_type(&MFAudioFormat_AAC, *format)?;
                output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?;
                let stream = sink.AddStream(&output)?;
                let input = audio_type(&MFAudioFormat_PCM, *format)?;
                let block = u32::from(format.channels) * 2;
                input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block)?;
                input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, block * format.sample_rate)?;
                input.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
                sink.SetInputMediaType(stream, &input, None)?;
                audio.push(stream);
            }
            sink.BeginWriting()?;
            let encoder = video_encoder(&sink, video);
            Ok(Self { sink, video, audio, size, encoder })
        }
    }

    /// `fill` receives the locked, uninitialized, tightly packed BGRA sample
    /// buffer and must initialize every byte of it.
    pub fn write_video(
        &self,
        pts: Duration,
        duration: Duration,
        fill: impl FnOnce(&mut [MaybeUninit<u8>]),
    ) -> windows::core::Result<()> {
        self.write(self.video, self.size.byte_len(), pts, duration, fill)
    }

    pub fn write_audio(&self, track: usize, pcm: &[u8], pts: Duration, duration: Duration) -> windows::core::Result<()> {
        let stream = self.audio[track];
        self.write(stream, pcm.len(), pts, duration, |buffer| {
            init_bytes(buffer, pcm);
        })
    }

    fn write(
        &self,
        stream: u32,
        len: usize,
        pts: Duration,
        duration: Duration,
        fill: impl FnOnce(&mut [MaybeUninit<u8>]),
    ) -> windows::core::Result<()> {
        let len32 = u32::try_from(len).map_err(|_| windows::core::Error::from(E_INVALIDARG))?;
        // SAFETY: COM calls on objects owned by this thread.
        unsafe {
            let buffer = MFCreateMemoryBuffer(len32)?;
            fill_buffer(&buffer, len, fill)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(to_hns(pts))?;
            sample.SetSampleDuration(to_hns(duration))?;
            self.sink.WriteSample(stream, &sample)
        }
    }

    /// Flushes encoders and writes the MP4 index; the file is then playable.
    pub fn finalize(self) -> windows::core::Result<()> {
        // SAFETY: the sink writer is live and used only on this thread.
        unsafe { self.sink.Finalize() }
    }
}

use windows::Win32::Foundation::{E_INVALIDARG, E_POINTER};

/// Locks `buffer`, lets `fill` initialize its first `len` bytes, unlocks it
/// (also when `fill` panics) and sets the current length to `len`.
///
/// # Safety
/// `buffer` must be a live buffer not locked or accessed elsewhere meanwhile.
unsafe fn fill_buffer(
    buffer: &IMFMediaBuffer,
    len: usize,
    fill: impl FnOnce(&mut [MaybeUninit<u8>]),
) -> windows::core::Result<()> {
    let len32 = u32::try_from(len).map_err(|_| windows::core::Error::from(E_INVALIDARG))?;
    let (mut data, mut capacity) = (std::ptr::null_mut(), 0);
    buffer.Lock(&mut data, Some(&mut capacity), None)?;
    let locked = Locked(buffer);
    if data.is_null() || (capacity as usize) < len {
        return Err(windows::core::Error::from(E_INVALIDARG));
    }
    // SAFETY: while locked, `data` is valid for `capacity >= len` bytes and
    // nothing else references them; `MaybeUninit` makes no claim that the
    // fresh bytes are initialized.
    fill(std::slice::from_raw_parts_mut(data.cast::<MaybeUninit<u8>>(), len));
    locked.unlock()?;
    buffer.SetCurrentLength(len32)
}

/// Unlocks a locked media buffer when dropped, including during unwinding.
struct Locked<'a>(&'a IMFMediaBuffer);

impl Locked<'_> {
    /// Unlocks now, reporting the result instead of ignoring it.
    fn unlock(self) -> windows::core::Result<()> {
        let buffer = self.0;
        std::mem::forget(self);
        // SAFETY: balances the successful Lock that created this guard.
        unsafe { buffer.Unlock() }
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        // SAFETY: balances the successful Lock that created this guard.
        let _ = unsafe { self.0.Unlock() };
    }
}

unsafe fn video_type(subtype: &GUID, size: FrameSize, fps: u32) -> windows::core::Result<IMFMediaType> {
    let media = MFCreateMediaType()?;
    media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
    media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    media.SetUINT64(&MF_MT_FRAME_SIZE, pack(size.width, size.height))?;
    media.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
    media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
    Ok(media)
}

unsafe fn audio_type(subtype: &GUID, format: AudioFormat) -> windows::core::Result<IMFMediaType> {
    let media = MFCreateMediaType()?;
    media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
    media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
    media.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
    media.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, format.sample_rate)?;
    media.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(format.channels))?;
    Ok(media)
}

/// Inspects the transforms the sink writer actually inserted for `stream`.
unsafe fn video_encoder(sink: &IMFSinkWriter, stream: u32) -> EncoderInfo {
    let unknown = EncoderInfo { kind: EncoderKind::Unknown, name: None };
    let Ok(extended) = sink.cast::<IMFSinkWriterEx>() else {
        return unknown;
    };
    for index in 0.. {
        let mut category = GUID::zeroed();
        let mut transform = None;
        if extended.GetTransformForStream(stream, index, Some(&mut category), &mut transform).is_err() {
            break;
        }
        if category != MFT_CATEGORY_VIDEO_ENCODER {
            continue;
        }
        let Some(Ok(attributes)) = transform.map(|t| t.GetAttributes()) else {
            return unknown;
        };
        let hardware_url = string(&attributes, &MFT_ENUM_HARDWARE_URL_Attribute);
        let clsid = attributes.GetGUID(&MFT_TRANSFORM_CLSID_Attribute).ok();
        let kind = encoder_kind(hardware_url.is_some(), clsid);
        let name = string(&attributes, &MFT_FRIENDLY_NAME_Attribute)
            .or_else(|| hardware_url.as_deref().and_then(|url| registered_hardware_name(url)))
            .or(hardware_url)
            .or_else(|| (clsid == Some(CLSID_MSH264EncoderMFT)).then(|| "Microsoft H.264 Encoder MFT".to_owned()));
        return EncoderInfo { kind, name };
    }
    unknown
}

/// Hardware needs the hardware URL attribute; Software needs positive
/// identification as the Microsoft software MFT; anything else is Unknown.
fn encoder_kind(has_hardware_url: bool, clsid: Option<GUID>) -> EncoderKind {
    if has_hardware_url {
        EncoderKind::Hardware
    } else if clsid == Some(CLSID_MSH264EncoderMFT) {
        EncoderKind::Software
    } else {
        EncoderKind::Unknown
    }
}

/// Hardware MFT instances often lack a friendly name; the registration has it.
unsafe fn registered_hardware_name(url: &str) -> Option<String> {
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0;
    let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    // One hardware URL is shared by every codec MFT of a device: filter H.264.
    let h264 = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, None, Some(&h264), &mut activates, &mut count).ok()?;
    let list = Activations { items: activates, count: count as usize };
    list.as_slice()
        .iter()
        .flatten()
        .find(|activate| string(activate, &MFT_ENUM_HARDWARE_URL_Attribute).as_deref() == Some(url))
        .and_then(|activate| string(activate, &MFT_FRIENDLY_NAME_Attribute))
}

/// The CoTaskMem activation array returned by `MFTEnumEx`. Dropping it, also
/// during unwinding, releases every activation and frees the array.
struct Activations {
    items: *mut Option<IMFActivate>,
    count: usize,
}

impl Activations {
    fn as_slice(&self) -> &[Option<IMFActivate>] {
        if self.items.is_null() {
            return &[];
        }
        // SAFETY: MFTEnumEx returned `count` initialized activation pointers
        // (`Option<IMFActivate>` has the layout of a nullable COM pointer).
        unsafe { std::slice::from_raw_parts(self.items, self.count) }
    }
}

impl Drop for Activations {
    fn drop(&mut self) {
        if self.items.is_null() {
            return;
        }
        // SAFETY: we own the array and each reference in it; every element is
        // released once by `take`, then the array is freed exactly once.
        unsafe {
            std::slice::from_raw_parts_mut(self.items, self.count).iter_mut().for_each(|activate| drop(activate.take()));
            CoTaskMemFree(Some(self.items as *const _));
        }
    }
}

unsafe fn string(attributes: &IMFAttributes, key: &GUID) -> Option<String> {
    let len = attributes.GetStringLength(key).ok()? as usize;
    let mut buffer = vec![0u16; len + 1];
    attributes.GetString(key, &mut buffer, None).ok()?;
    Some(String::from_utf16_lossy(&buffer[..len]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Apartment;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use windows::Win32::System::WinRT::RO_INIT_MULTITHREADED;

    /// A 2D buffer refuses `Lock2D` while `Lock` holds it, so a successful
    /// `Lock2D` proves the buffer was unlocked.
    fn lock2d_succeeds(buffer: &IMFMediaBuffer) -> bool {
        let twod: IMF2DBuffer = buffer.cast().unwrap();
        let (mut scanline, mut pitch) = (std::ptr::null_mut(), 0);
        // SAFETY: valid out pointers; a successful lock is balanced at once.
        unsafe { twod.Lock2D(&mut scanline, &mut pitch).is_ok() && twod.Unlock2D().is_ok() }
    }

    #[test]
    fn encoder_kind_claims_software_only_for_the_microsoft_software_mft() {
        let other = GUID::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
        assert_eq!(encoder_kind(true, None), EncoderKind::Hardware);
        assert_eq!(encoder_kind(true, Some(CLSID_MSH264EncoderMFT)), EncoderKind::Hardware);
        assert_eq!(encoder_kind(false, Some(CLSID_MSH264EncoderMFT)), EncoderKind::Software);
        assert_eq!(encoder_kind(false, Some(other)), EncoderKind::Unknown, "no hardware URL is not proof of software");
        assert_eq!(encoder_kind(false, None), EncoderKind::Unknown);
    }

    #[test]
    fn encoder_kind_is_shown_in_the_description() {
        let info = EncoderInfo { kind: EncoderKind::Unknown, name: None };
        assert_eq!(info.to_string(), "unknown H.264 encoder (unnamed MFT)");
    }

    #[test]
    fn media_buffer_is_unlocked_even_when_filling_panics() {
        let _apartment = Apartment::new(RO_INIT_MULTITHREADED).unwrap();
        let _mf = MediaFoundation::startup().unwrap();
        // SAFETY: 4x2 RGB32 (FourCC 22) system-memory buffer.
        let buffer = unsafe { MFCreate2DMediaBuffer(4, 2, 22, false) }.unwrap();
        let filled = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: `buffer` is a live buffer used only on this thread.
            unsafe {
                fill_buffer(&buffer, 32, |bytes| {
                    assert_eq!(bytes.len(), 32);
                    assert!(!lock2d_succeeds(&buffer), "the buffer is locked while filling");
                    panic!("simulated failure while the buffer is locked");
                })
            }
        }));
        assert!(filled.is_err());
        assert!(lock2d_succeeds(&buffer), "the guard unlocked during unwind");
    }

    #[test]
    fn filled_bytes_reach_the_buffer_and_set_its_length() {
        let _apartment = Apartment::new(RO_INIT_MULTITHREADED).unwrap();
        let _mf = MediaFoundation::startup().unwrap();
        // SAFETY: plain buffer creation and lock/unlock on this thread only.
        unsafe {
            let buffer = MFCreateMemoryBuffer(4).unwrap();
            fill_buffer(&buffer, 4, |bytes| {
                init_bytes(bytes, &[1, 2, 3, 4]);
            })
            .unwrap();
            assert_eq!(buffer.GetCurrentLength().unwrap(), 4);
            let (mut data, mut len) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut data, None, Some(&mut len)).unwrap();
            assert_eq!(std::slice::from_raw_parts(data, len as usize), &[1, 2, 3, 4]);
            buffer.Unlock().unwrap();
        }
    }

    /// Writes `frames` frames of a changing 320x240 picture at 30 fps and
    /// returns the timestamps (100 ns) of the key frames in the file.
    fn key_frames_of_a_written_clip(frames: u32) -> Vec<i64> {
        use crate::media::FramePacer;
        let path = std::env::temp_dir().join(format!("recorder-capture-gop-{}.mp4", std::process::id()));
        let (size, fps) = (FrameSize::new(320, 240), 30);
        let _apartment = Apartment::new(RO_INIT_MULTITHREADED).unwrap();
        let _mf = MediaFoundation::startup().unwrap();
        let writer = Writer::create(&path, size, fps, 1_000_000, &[]).unwrap();
        let mut pacer = FramePacer::new(fps);
        for frame in 0..frames {
            let due = pacer.poll(Duration::from_millis(u64::from(frame) * 1000 / 30 + 1)).unwrap();
            writer
                .write_video(due.pts, pacer.frame_duration(), |sample| {
                    let bytes: Vec<u8> = (0..sample.len()).map(|i| (i as u32 / 4 + frame * 9) as u8).collect();
                    init_bytes(sample, &bytes);
                })
                .unwrap();
        }
        writer.finalize().unwrap();
        // SAFETY: plain source reader calls on this thread.
        let keys = unsafe {
            let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None).unwrap();
            let mut keys = Vec::new();
            loop {
                let (mut flags, mut timestamp, mut sample) = (0u32, 0i64, None);
                reader.ReadSample(video, 0, None, Some(&mut flags), Some(&mut timestamp), Some(&mut sample)).unwrap();
                if sample.is_some_and(|s| s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0) {
                    keys.push(timestamp);
                }
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    break keys;
                }
            }
        };
        let _ = std::fs::remove_file(&path);
        keys
    }

    #[test]
    fn recordings_have_a_key_frame_at_least_every_second() {
        let keys = key_frames_of_a_written_clip(150);
        assert_eq!(keys.first(), Some(&0));
        let gaps: Vec<i64> = keys.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert!(keys.len() >= 5 && gaps.iter().all(|&gap| gap <= 10_000_000), "key frames at {keys:?}");
    }

    /// Benchmark input, not a check: a deterministic screen-like 1080p30 clip
    /// written through the recorder's own `Writer` (same settings, bitrate
    /// heuristic and constant-frame-rate timestamps as a recording). Frame `i`
    /// shows `i` as 16 black/white 48 px blocks at the top left (bit 0 first)
    /// so frame extraction can be checked against the frame on screen.
    /// `RECORDER_BENCH_CLIP` (default: a file in the temp dir, kept and
    /// printed) and `RECORDER_BENCH_SECONDS` (default 90).
    #[test]
    #[ignore = "writes a large synthetic benchmark MP4; run with --release"]
    fn write_synthetic_benchmark_clip() {
        use crate::media::{default_bitrate, FramePacer};
        let seconds: u32 = std::env::var("RECORDER_BENCH_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(90);
        let path = std::env::var_os("RECORDER_BENCH_CLIP").map(std::path::PathBuf::from).unwrap_or_else(|| {
            std::env::temp_dir().join(format!("recorder-bench-{}.mp4", std::process::id()))
        });
        let (size, fps) = (FrameSize::new(1920, 1080), 30u32);
        let _apartment = Apartment::new(RO_INIT_MULTITHREADED).unwrap();
        let _mf = MediaFoundation::startup().unwrap();
        let writer = Writer::create(&path, size, fps, default_bitrate(size.width, size.height, fps), &[]).unwrap();
        let encoder = writer.encoder.clone();
        let background = synthetic_background(size);
        let mut pacer = FramePacer::new(fps);
        let started = std::time::Instant::now();
        for frame in 0..seconds * fps {
            // The recorder's pacer polled at each slot start, never late.
            let slot = Duration::from_nanos(u64::from(frame) * 1_000_000_000 / u64::from(fps) + 1);
            let due = pacer.poll(slot).expect("one due frame per slot");
            assert_eq!(due.skipped, 0);
            writer
                .write_video(due.pts, pacer.frame_duration(), |sample| {
                    draw_synthetic_frame(init_bytes(sample, &background), &background, size, frame);
                })
                .unwrap();
        }
        writer.finalize().unwrap();
        let bytes = std::fs::metadata(&path).unwrap().len();
        eprintln!(
            "synthetic clip: {} ({} frames, {seconds} s, {bytes} bytes, {encoder}, written in {:.1} s)",
            path.display(),
            seconds * fps,
            started.elapsed().as_secs_f64()
        );
    }

    /// Light background with dark "text" runs, like an editor or browser.
    fn synthetic_background(size: FrameSize) -> Vec<u8> {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut bgra = vec![0xf0u8; size.byte_len()];
        let (cell_w, cell_h) = (9usize, 18usize);
        for row in 0..size.height as usize / cell_h {
            for col in 0..size.width as usize / cell_w {
                if next() % 3 == 0 {
                    continue;
                }
                let shade = (next() % 96) as u8;
                for y in row * cell_h + 4..row * cell_h + 14 {
                    let start = (y * size.width as usize + col * cell_w + 1) * 4;
                    bgra[start..start + 7 * 4].chunks_exact_mut(4).for_each(|p| p.copy_from_slice(&[shade, shade, shade, 255]));
                }
            }
        }
        bgra
    }

    /// A scrolling panel, a bouncing square and the frame-number marker.
    fn draw_synthetic_frame(out: &mut [u8], background: &[u8], size: FrameSize, frame: u32) {
        let width = size.width as usize;
        let (left, right, top, bottom) = (1000usize, 1800usize, 200usize, 900usize);
        for y in top..bottom {
            let source = top + (y - top + frame as usize * 3) % (bottom - top);
            let (dst, src) = ((y * width + left) * 4, (source * width + left) * 4);
            out[dst..dst + (right - left) * 4].copy_from_slice(&background[src..src + (right - left) * 4]);
        }
        let travel = frame as usize * 7 % 1400;
        let x0 = 100 + if travel < 700 { travel } else { 1400 - travel };
        let color = [(frame * 5 % 256) as u8, 80, (255 - frame * 3 % 256) as u8, 255];
        fill(out, width, (x0, 600, 160, 160), color);
        for bit in 0..16 {
            let on = frame >> bit & 1 == 1;
            fill(out, width, (16 + bit * 56, 16, 48, 48), if on { [255; 4] } else { [0, 0, 0, 255] });
        }
    }

    fn fill(out: &mut [u8], width: usize, (x, y, w, h): (usize, usize, usize, usize), color: [u8; 4]) {
        for row in y..y + h {
            out[(row * width + x) * 4..(row * width + x + w) * 4].chunks_exact_mut(4).for_each(|p| p.copy_from_slice(&color));
        }
    }

    #[test]
    fn oversized_fill_is_rejected_and_leaves_the_buffer_unlocked() {
        let _apartment = Apartment::new(RO_INIT_MULTITHREADED).unwrap();
        let _mf = MediaFoundation::startup().unwrap();
        // SAFETY: 4x2 RGB32 buffer; the fill closure must never run.
        let buffer = unsafe { MFCreate2DMediaBuffer(4, 2, 22, false) }.unwrap();
        let result = unsafe { fill_buffer(&buffer, 4096, |_| unreachable!("larger than the buffer")) };
        assert!(result.is_err());
        assert!(lock2d_succeeds(&buffer));
    }

    #[test]
    fn downscaled_clip_encodes_with_capped_frame_size_and_custom_bitrate() {
        use crate::compose::{BgraScaler, PreparedOverlay, RgbaLayer, fit_even_size};
        use crate::media::FramePacer;

        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let path = std::env::temp_dir().join(format!("recorder-capture-scaled-{}.mp4", std::process::id()));
        let _cleanup = Cleanup(path.clone());
        let source = FrameSize::new(640, 360);
        let encoded = fit_even_size(source, Some(320), Some(240)).unwrap();
        assert_eq!(encoded, FrameSize::new(320, 180));

        let fps = 30u32;
        let custom_bitrate = 500_000u32;
        let _apartment = Apartment::new(RO_INIT_MULTITHREADED).unwrap();
        let _mf = MediaFoundation::startup().unwrap();
        let writer = Writer::create(&path, encoded, fps, custom_bitrate, &[]).unwrap();
        let scaler = BgraScaler::new(source, encoded);
        let mut scratch = Vec::new();
        let base = vec![40u8, 80, 120, 255].repeat((source.width * source.height) as usize);
        let mut overlay_px = vec![0u8; source.byte_len()];
        for y in 0..180usize {
            for x in 0..320usize {
                let i = (y * source.width as usize + x) * 4;
                overlay_px[i..i + 4].copy_from_slice(&[255, 255, 0, 255]);
            }
        }
        let prepared = PreparedOverlay::new(RgbaLayer::new(source, overlay_px).unwrap());
        let mut pacer = FramePacer::new(fps);
        for frame in 0..30u32 {
            let due = pacer.poll(Duration::from_millis(u64::from(frame) * 1000 / 30 + 1)).unwrap();
            writer
                .write_video(due.pts, pacer.frame_duration(), |sample| {
                    scaler.compose_into(sample, &base, Some(&prepared), &mut scratch);
                })
                .unwrap();
        }
        writer.finalize().unwrap();

        // Read back the MP4's native video media type and verify encoded dimensions + decodability.
        // SAFETY: plain source reader calls on this thread.
        let (decoded_w, decoded_h, sample_count) = unsafe {
            let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None).unwrap();
            let native = reader.GetNativeMediaType(video, 0).unwrap();
            let packed = native.GetUINT64(&MF_MT_FRAME_SIZE).unwrap();
            let w = (packed >> 32) as u32;
            let h = (packed & 0xFFFF_FFFF) as u32;
            let mut count = 0u32;
            loop {
                let (mut flags, mut sample) = (0u32, None);
                reader.ReadSample(video, 0, None, Some(&mut flags), None, Some(&mut sample)).unwrap();
                if sample.is_some() {
                    count += 1;
                }
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    break (w, h, count);
                }
            }
        };
        let _ = std::fs::remove_file(&path);
        assert_eq!((decoded_w, decoded_h), (320, 180));
        assert!(sample_count >= 25, "expected encoded frames, got {sample_count}");
    }
}
