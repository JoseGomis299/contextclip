//! Media Foundation Sink Writer: H.264 video and AAC audio streams in one MP4.
//! Every object here lives on the recorder's MTA worker thread.

use crate::{
    compose::FrameSize,
    media::{to_hns, AudioFormat},
};
use std::{fmt, path::Path, time::Duration};
use windows::{
    core::{Interface, GUID, HSTRING},
    Win32::{Media::MediaFoundation::*, System::Com::CoTaskMemFree},
};

/// Whether the H.264 encoder MFT is a hardware transform, with evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncoderKind {
    /// The MFT carries `MFT_ENUM_HARDWARE_URL_Attribute`.
    Hardware,
    /// The MFT exposes attributes without a hardware URL.
    Software,
    /// The pipeline did not expose the encoder; nothing is claimed.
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
            sink.SetInputMediaType(video, &input, None)?;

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

    /// `fill` receives the locked, tightly packed BGRA sample buffer.
    pub fn write_video(&self, pts: Duration, duration: Duration, fill: impl FnOnce(&mut [u8])) -> windows::core::Result<()> {
        self.write(self.video, self.size.byte_len(), pts, duration, fill)
    }

    pub fn write_audio(&self, track: usize, pcm: &[u8], pts: Duration, duration: Duration) -> windows::core::Result<()> {
        let stream = self.audio[track];
        self.write(stream, pcm.len(), pts, duration, |buffer| buffer.copy_from_slice(pcm))
    }

    fn write(&self, stream: u32, len: usize, pts: Duration, duration: Duration, fill: impl FnOnce(&mut [u8])) -> windows::core::Result<()> {
        let len32 = u32::try_from(len).map_err(|_| windows::core::Error::from(E_INVALIDARG))?;
        // SAFETY: the locked pointer is valid for `len` bytes until Unlock,
        // and no other reference to this new buffer exists meanwhile.
        unsafe {
            let buffer = MFCreateMemoryBuffer(len32)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            fill(std::slice::from_raw_parts_mut(data, len));
            buffer.Unlock()?;
            buffer.SetCurrentLength(len32)?;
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
        let hardware = hardware_url.is_some();
        let name = string(&attributes, &MFT_FRIENDLY_NAME_Attribute)
            .or_else(|| hardware_url.as_deref().and_then(|url| registered_hardware_name(url)))
            .or(hardware_url)
            .or_else(|| {
            let clsid = attributes.GetGUID(&MFT_TRANSFORM_CLSID_Attribute).ok()?;
            (clsid == CLSID_MSH264EncoderMFT).then(|| "Microsoft H.264 Encoder MFT".to_owned())
        });
        let kind = if hardware { EncoderKind::Hardware } else { EncoderKind::Software };
        return EncoderInfo { kind, name };
    }
    unknown
}

/// Hardware MFT instances often lack a friendly name; the registration has it.
unsafe fn registered_hardware_name(url: &str) -> Option<String> {
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0;
    let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    // One hardware URL is shared by every codec MFT of a device: filter H.264.
    let h264 = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, None, Some(&h264), &mut activates, &mut count).ok()?;
    if activates.is_null() {
        return None;
    }
    // SAFETY: MFTEnumEx returned `count` activation pointers in a CoTaskMem
    // array; each element is released by `take`, then the array is freed.
    let list = std::slice::from_raw_parts_mut(activates, count as usize);
    let name = list
        .iter()
        .flatten()
        .find(|activate| string(activate, &MFT_ENUM_HARDWARE_URL_Attribute).as_deref() == Some(url))
        .and_then(|activate| string(activate, &MFT_FRIENDLY_NAME_Attribute));
    list.iter_mut().for_each(|activate| drop(activate.take()));
    CoTaskMemFree(Some(activates as *const _));
    name
}

unsafe fn string(attributes: &IMFAttributes, key: &GUID) -> Option<String> {
    let len = attributes.GetStringLength(key).ok()? as usize;
    let mut buffer = vec![0u16; len + 1];
    attributes.GetString(key, &mut buffer, None).ok()?;
    Some(String::from_utf16_lossy(&buffer[..len]))
}
