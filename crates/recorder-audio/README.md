# recorder-audio

WASAPI audio capture for the recorder (task T7; specs S5, S6). Standalone crate
during wave 1 (own `[workspace]`, `Cargo.lock`, `target/`).

## Sources

| `CaptureSource` | `AudioSource` | WASAPI path |
| --- | --- | --- |
| `Microphone` | `Microphone` | default `eCapture` endpoint, shared mode |
| `Application { process_id }` | `Application` | `ActivateAudioInterfaceAsync` process loopback, `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`, 48 kHz stereo |
| `SystemMix` | `System` | loopback of the default render endpoint |

The application source needs Windows build 20348 or later. On older builds it fails
with `AudioError::Unsupported`. It never falls back to the global mix. Use
`SystemMix` only when the user explicitly asks for it. It keeps a silent render
stream open, so loopback keeps delivering packets while nothing is playing.

## API

```rust
let clock = recorder_audio::shared_clock(Instant::now()); // or the recorder's SharedClock
let capture = AudioCapture::start(&[CaptureSource::Microphone], clock, |event| match event {
    AudioEvent::Chunk(chunk) => { /* interleaved f32 at chunk.media_time */ }
    AudioEvent::Failed { source, error } => { /* e.g. DeviceLost: report it */ }
})?;
capture.pause();                                  // pauses the shared clock: no chunks
capture.resume();
capture.set_muted(AudioSource::Application, true); // equal-length silence (frozen canvas)
capture.stop();
```

- Each source runs on its own thread with an MTA COM apartment. The callback runs
  on that thread, so keep it short.
- `media_time` is the shared `recorder_session::RecordingClock` position of a
  chunk's first frame, with pauses excluded. It comes from the device's QPC
  capture timestamp, so reading a packet late does not shift it. Packets
  captured while paused, or before the latest resume, are dropped, even when
  they are read after the resume. The chunks of one source never overlap: a
  chunk that would overlap starts where the previous one ended.
- When `pause()` returns, no chunk is being delivered and none will be until
  `resume()`, because `pause()` waits for callbacks that are already running.
  Called from inside a callback, it only pauses the clock.
- `set_muted` applies to `Application` and `System` only. The microphone (the
  narration) is never muted, and `set_muted(Microphone, _)` is ignored.
- `stop()` (or dropping the capture) delivers no new chunks. It waits at most
  1 s for the capture threads; a thread still blocked in its callback after
  that is detached. `stop()` can be called from the callback, and that thread
  is detached instead of joined.
- Mix formats float32, int16, packed int24 and int32 (also 24-in-32
  `WAVEFORMATEXTENSIBLE`) are converted to f32.
- Device loss is reported as `AudioEvent::Failed { error: DeviceLost(_) }`. It
  does not panic, and the other sources keep running.

`WavWriter` writes chunks for one source to a 32-bit float or 16-bit PCM WAV file,
such as the narration side file. A late first chunk, or a gap of 10 ms or more,
is filled with silence, so a position in the file matches the media time.

## Linux (Wayland and X11)

On Linux, `AudioCapture` runs one FFmpeg PulseAudio input per source and works under PipeWire's Pulse compatibility server on both Wayland and X11:

- `Microphone` records `@DEFAULT_SOURCE@` at 48 kHz stereo. `SystemMix` records `@DEFAULT_MONITOR@`. Both are decoded from signed 16-bit PCM to interleaved `f32` in 20 ms chunks.
- `Application { .. }` is not implemented by this backend and returns `AudioError::NoDevice(Application)`; callers drop only that source and never substitute system audio.
- FFmpeg must be on `PATH` and a reachable PulseAudio or pipewire-pulse server must provide the requested source. `CONTEXTCLIP_FFMPEG` is not used here; the command is `ffmpeg`.
- `pause`/`resume` and `set_muted` use the same shared timeline as Windows: paused capture delivers no chunks, and muted system capture emits equal-length silence. `stop` kills the capture subprocesses and reaps their reader threads.
- PipeWire/Pulse native device selection is delegated to the system's default source and monitor. Selecting a non-default endpoint requires configuring the system default.

## Dependencies

- `windows` / `windows-core` 0.61: official WASAPI/COM bindings and `#[implement]`
  for the activation completion handler.
- `hound`: small pure-Rust WAV encoder (float32 and PCM16 headers).
- `recorder-session` (path): the shared recording clock, used read-only.

## Tests

```sh
cargo test --manifest-path crates/recorder-audio/Cargo.toml              # deterministic
cargo test --manifest-path crates/recorder-audio/Cargo.toml -- --ignored # 1 s hardware smoke
```
