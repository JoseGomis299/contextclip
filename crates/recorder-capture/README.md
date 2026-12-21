# recorder-capture: Windows and Linux screen recorder

Standalone crate (own `[workspace]` and `Cargo.lock`) until the parent folds it
into the root workspace. Windows 10 1903+ with Rust MSVC, Visual Studio C++
tools and the Windows SDK.

```powershell
cargo test --manifest-path crates/recorder-capture/Cargo.toml
# Records ~2.5 s of the primary monitor; needs a desktop session.
cargo test --manifest-path crates/recorder-capture/Cargo.toml -- --ignored
# Interactive: system picker, then a PNG probe or an MP4 recording.
cargo run --manifest-path crates/recorder-capture/Cargo.toml
cargo run --manifest-path crates/recorder-capture/Cargo.toml -- record out.mp4 5
```

Set `RECORDER_CAPTURE_KEEP=1` to keep the hardware test's MP4 (path printed).

## Linux backend (Wayland and X11)

Linux keeps the same `CaptureTarget`, `Recorder`, overlay, pause/freeze and audio-track API. It needs FFmpeg with `libx264`; X11 also needs `xrandr` and `xwininfo` from the desktop packages.

- **X11** uses FFmpeg `x11grab` as a raw BGRA frame source. `primary_monitor`, `monitors`, `top_level_windows`, `window_bounds`, `for_window`, `for_monitor` and Linux-only `for_region(x, y, width, height)` are supported. A window is captured as its current on-screen rectangle; moving it or covering it changes what is recorded. The rectangle is fixed at start.
- **Wayland** uses the official `org.freedesktop.portal.ScreenCast` portal and `OpenPipeWireRemote` over the session D-Bus. It needs `python3` with PyGObject (`python3-gi`) and GStreamer's `gst-launch-1.0` with `pipewiresrc` (Ubuntu packages `gir1.2-glib-2.0`, `gstreamer1.0-tools`, `gstreamer1.0-plugins-base`, `gstreamer1.0-plugins-good`, `gstreamer1.0-pipewire`). The portal prompts the user to choose a monitor or window; capture can start only after the compositor authorizes the stream. `for_region` and arbitrary window handles are not available without a portal selection.
- Selection follows `XDG_SESSION_TYPE=wayland` or a Wayland-only session. Set `CONTEXTCLIP_CAPTURE_BACKEND=x11` to force X11 (including XWayland) or `wayland` to force the portal.
- `CONTEXTCLIP_FFMPEG` overrides the FFmpeg executable for X11 capture, encoding, muxing and PNG probes. `CONTEXTCLIP_PYTHON` overrides `python3` for the Wayland helper.
- Captured frames are composed and paced in Rust on the pause-free media clock, then written to a second FFmpeg process (`libx264`, `yuv420p`) through stdin. Audio tracks are written as aligned raw PCM in a private temporary directory beside the output and muxed to AAC at stop. Temporary media is removed on success, error and drop.
- Frames skipped because encoding was late are filled by repeating the previous frame, preserving media time; `frames_dropped` counts them. Paused intervals emit no frames, and freeze/overlay changes apply to the next encoded frame after resume.
- Linux records nothing if the first frame is not delivered within 10 seconds. Missing compositor permission, portal denial, FFmpeg/GStreamer failure, or missing dependencies return an explicit error.

## API

- `pick_target()` opens the system picker; cancel returns `None`, nothing is
  captured. `CaptureTarget::primary_monitor()` is the non-interactive target.
- `RecordingOptions::new(path)`: `frame_rate` (default 30), `video_bitrate`
  (`100 kbps`–`200 Mbps`; `None` picks a size-based default for the encoded
  size), and optional resolution caps `max_width` / `max_height`
  (`2`–`16384` px; never upscales, preserves aspect ratio, rounded down to
  even dimensions).
  `options.add_audio_track(AudioFormat) -> TrackId` declares AAC tracks
  **before** `start`: the MP4 Sink Writer cannot add streams after writing
  begins. Accepted input: 44.1/48 kHz, 1-2 channels, interleaved `f32`.
- `Recorder::start(target, options)` returns once the first source frame
  arrived; media time zero is that moment. Nothing is recorded before.
- `pause/resume` (media time excludes paused intervals, via
  `recorder_session::RecordingClock`); `position()`; `state()`.
- `freeze/unfreeze` holds the base frame; the overlay keeps being composited.
- `set_overlay(Option<RgbaLayer>)`: straight-alpha RGBA, exactly
  `source_size()`; other sizes are rejected and the overlay is unchanged.
  `RgbaLayer::from_shared` wraps an `Arc<B>` (`B: AsRef<[u8]> + Send + Sync`)
  without copying pixel bytes.
- `latest_composed_frame()`: owned opaque BGRA copy at source size plus
  `media_time` at the call.
- `write_audio(track, samples, media_time) -> bool`: `false` (discarded)
  unless recording, so paused audio never reaches the file. Admission is
  atomic with `pause`/`stop` (one lock), and when written a chunk is cut at
  the first pause/stop point that came after its admission or falls inside
  its span; a chunk stamped wholly past such a later point is dropped.
- `stop()` (also while paused) finalizes the MP4 and returns
  `RecordingReport { duration, encoder, frames_written, frames_dropped }`.
  Dropping a `Recorder` also stops and finalizes.

## Pipeline

Free-threaded WGC frame pool (2 buffers) -> D3D11 `CopyResource` into a
staging texture -> CPU copy of the latest live frame -> per-tick CPU blend of
the overlay -> Media Foundation Sink Writer (RGB32 top-down input, H.264
output, `MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS`; PCM16 -> AAC per audio
track) -> MP4. A constant-frame-rate pacer writes one frame per slot of the
pause-free clock, so static screens and frozen frames still produce video;
`frames_dropped` counts slots skipped because the writer was late.

`encoder` reports the H.264 MFT the Sink Writer actually inserted
(`IMFSinkWriterEx::GetTransformForStream`): `Hardware` only when it carries
`MFT_ENUM_HARDWARE_URL_Attribute`, `Software` only when it has no hardware
URL and its CLSID is `CLSID_MSH264EncoderMFT`, otherwise `Unknown` (a missing
hardware URL alone proves nothing). The name comes from the instance or the
registered H.264 MFT with the same hardware URL.

Odd source dimensions drop the last column/row (H.264 needs even sizes);
when `max_width` / `max_height` caps a larger source, overlays are blended in
capture space and the composited frame is bilinearly downscaled to even,
aspect-ratio-preserving dimensions (`Recorder::encoded_size()`). Frames whose
content size changes after start are skipped, never padded.

Memory safety: the staging readback reads only the `width * 4` pixel bytes of
each mapped row (never row padding) and a guard unmaps on every path,
including unwinding. Encoder samples are filled as uninitialized memory
(`MaybeUninit`) via `copy_nonoverlapping`, and a guard unlocks the Media
Foundation buffer on every path. The `MFTEnumEx` activation array is released
and freed by a guard.

## Verified on this host (Intel GPU, 2560x1600 monitor, debug build)

- 32 unit tests: overlay blend in BGRA order, layer/size validation, even-size
  cropping, pitched-row copy without padding reads, composition into
  uninitialized samples, Unmap/Unlock on unwind (WARP device, MF 2D buffer),
  encoder kind classification, 100 ns conversion, frame pacing, the S6
  example (record 12 s, pause 10 s, resume, 3 s later = 00:15), audio
  admission vs pause/stop (including a controlled interleaving), PCM trimming,
  AAC format validation, PCM16 conversion, plus the original PNG probe test.
- Ignored hardware test passed: H.264 + AAC MP4 (`ffprobe`), ~2.5 s,
  frames_written > 0, duration excludes a 500 ms pause, stop while paused,
  encoder "hardware: Intel Quick Sync Video H.264 Encoder MFT". Manual
  `ffmpeg` inspection of a kept file: upright orientation, frozen overlay square
  present only during the frozen interval.

## Pending

- Picker flows (`pick_target`, `cargo run`) are not run automatically.
- Composition is CPU-side after staging readback; GPU composition and
  D3D-surface input to the encoder (`IMFDXGIDeviceManager`) are not done.
- Debug builds drop ~10% of 30 fps slots at 2560x1600 while an overlay is
  active; release-mode throughput, long recordings and A/V sync over minutes
  are not benchmarked.
- Window resize after start, minimized/closed sources and multi-GPU
  adapters are untested. HDR sources are captured as 8-bit BGRA.
- Audio timestamps are taken as given; integration must stamp chunks with
  `Recorder::position()` or the same pause-free clock.

## Primary references

- [Microsoft: screen capture](https://learn.microsoft.com/en-us/windows/uwp/audio-video-camera/screen-capture)
- [Microsoft: Sink Writer](https://learn.microsoft.com/en-us/windows/win32/medfound/sink-writer)
- [Microsoft: hardware MFTs](https://learn.microsoft.com/en-us/windows/win32/medfound/hardware-mfts)
- [Win32CaptureSample](https://github.com/robmikh/Win32CaptureSample)
