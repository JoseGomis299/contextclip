# recorder-app: Video Prompting tray recorder

Windows tray shell (`video-prompting.exe`) wired to the real pipeline:
`recorder-capture` (video), `recorder-audio` (WASAPI), `recorder-library`
(packages) and `recorder-transcribe` (local Whisper). Standalone crate (own
`[workspace]` and `Cargo.lock`) until the parent folds it into the root
workspace.

## Use

- Tray menu → **Source**: monitors, then visible top-level windows (title and
  process). The primary monitor is selected at start-up; the source is fixed
  while recording.
- Shortcuts (configurable): Ctrl+Alt+R start/stop, Ctrl+Alt+P pause/resume,
  Ctrl+Alt+S region screenshot (disabled while paused), Ctrl+Alt+D freeze
  canvas, Ctrl+Alt+T cursor trail.
- Library root: `VIDEO_PROMPTING_LIBRARY`, else
  `%USERPROFILE%\Videos\VideoPrompting` (same as the MCP server). Each
  recording is `<root>/<id>/{metadata.json, video.mp4, narration.wav,
  transcript.json, screenshots/}`; it becomes visible when stop finalizes it.
- Whisper: `VIDEO_PROMPTING_WHISPER_CLI` / `VIDEO_PROMPTING_WHISPER_MODEL`
  (see `crates/recorder-transcribe`). Transcription runs in the background
  after the video is finalized; if unavailable or failing, the recording is
  kept and a tray notice says why.

## Config (`%APPDATA%\video-prompting\config.toml`)

```toml
[shortcuts]
start_stop = "Ctrl+Alt+R"

[audio]
microphone = true          # default true; also written to narration.wav
application_audio = true   # window targets: that process tree only; default true
system_audio = false       # monitor targets: everything playing; default false
```

A window target never records the system mix instead of its application
audio: if process loopback is unsupported (Windows build < 20348) the
recording continues without it and the tray says so.

## Timeline

Video and audio share one media timeline (pauses excluded): the app owns the
audio clock and re-aligns it to `Recorder::position()` at start and on every
resume (`src/audio_mix.rs`). Screenshots use the media time of the frame shown
when the picker opened. Freezing the canvas mutes application/system audio;
the microphone stays live.

## Tests

```sh
cargo test --manifest-path crates/recorder-app/Cargo.toml
# ~5 s end-to-end: primary monitor + microphone into a temp library, deleted after.
cargo test --manifest-path crates/recorder-app/Cargo.toml -- --ignored --test-threads=1
```
