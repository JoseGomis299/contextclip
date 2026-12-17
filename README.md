# Video Prompting

A Windows-first Rust desktop screen recorder and MCP server built for preparing screen recordings, narration transcripts, annotated frames, and targeted screenshots for AI assistants.

## Workspace Crates

| Crate | Binary / Role |
|---|---|
| `crates/recorder-app` | `video-prompting.exe` — Windows tray app, global shortcuts, floating dockable toolbar, frozen annotation canvas, region screenshot picker, cursor trail, click & keystroke HUD, and local MCP approval pipe (`\\.\pipe\video-prompting-control`). |
| `crates/recorder-mcp` | `video-prompting-mcp.exe` — stdio MCP server exposing metadata, search, review history, and per-call user-approved access to transcripts, screenshots, extracted video frames, video paths, and remote recording requests. |
| `crates/recorder-capture` | Native Windows Graphics Capture (WGC) + Direct3D11 + Media Foundation H.264/AAC MP4 recorder with pause-excluded timeline, frame freezing, and RGBA overlay compositing. |
| `crates/recorder-audio` | WASAPI microphone, process-tree application loopback, and opt-in system loopback capture plus WAV narration export. |
| `crates/recorder-library` | Atomic local recording archive (`<root>/<32-hex id>/`), finalized-only listing, screenshots, transcripts, append-only timestamped reviews, and full-text search. |
| `crates/recorder-transcribe` | Local `whisper.cpp` CLI runner (`16 kHz` mono WAV normalization -> `transcript.json`) outside the recording path. |
| `crates/recorder-interaction` | Platform-free region selection, frozen canvas state, and software RGBA mark/trail rasterizer. |
| `crates/recorder-session` | Shared pause-excluded `RecordingClock` timeline used across capture, audio, screenshots, and reviews. |

## Build & Test

Requires Windows 11 with the Rust MSVC toolchain, Visual Studio C++ Build Tools, and Windows 11 SDK (`10.0.26100.0` or newer).

```sh
# Run the full workspace test suite
cargo test --workspace

# Build optimized release binaries:
#   target\release\video-prompting.exe
#   target\release\video-prompting-mcp.exe
cargo build --workspace --release
```

Hardware and OS-integration tests are `#[ignore]`d by default and can be run explicitly:

```sh
cargo test -p recorder-capture -- --ignored --test-threads=1
cargo test -p recorder-audio -- --ignored --test-threads=1
cargo test -p recorder-app --test control_pipe -- --ignored --test-threads=1
cargo test -p recorder-app --test control_dialog -- --ignored --test-threads=1
cargo test -p recorder-app --test hardware -- --ignored --test-threads=1
```

## Recording Workflow & Shortcuts

Default shortcuts (configurable in `%APPDATA%\video-prompting\config.toml`):

| Shortcut | Config key | Action |
|---|---|---|
| `Ctrl+Alt+R` | `start_stop` | Start / stop recording |
| `Ctrl+Alt+P` | `pause_resume` | Pause / resume (pauses are excluded from media time) |
| `Ctrl+Alt+S` | `screenshot` | Region screenshot linked to the invocation frame's media timestamp (releasing the drag captures it, `Esc` cancels) |
| `Ctrl+Alt+D` | `freeze_canvas` | Toggle frozen annotation canvas (`P` pen, `A` arrow, `E` eraser, `1`–`6` colors, `Ctrl+Z` undo; closing discards marks) |
| `Ctrl+Alt+T` | `cursor_trail` | Toggle cursor trail |
| `Ctrl+Alt+K` | `input_overlay` | Toggle visual click ripples & pressed-key HUD (on by default while recording; off unhooks global input hooks immediately for privacy) |
| `Ctrl+Alt+C` | `camera` | Toggle floating webcam overlay while recording (off by default; drag to move, drag edges/corners to resize, double-click for fullscreen, double-click or `Esc` to exit fullscreen; hardware camera closes immediately when off or stopped) |
| `Ctrl+Alt+A` | `audio_only` | Audio-only mode: choose Microphone, Microphone + System, or System audio only (no video captured); stops when already recording |

- **Floating dockable toolbar:** appears while recording, docked centered at the top edge by default; drag the handle to move freely or dock to top, bottom, left, or right (flips horizontal/vertical automatically). Never steals focus (`WS_EX_NOACTIVATE`) and is hidden from capture (`WDA_EXCLUDEFROMCAPTURE`).
- **Audio policy:** microphone on by default (`narration.wav` + MP4 track); window targets record only that process tree's application audio (never silently falling back to the global mix); monitor targets keep system audio muted unless enabled under `[audio]` in `config.toml`.
- **Storage & Whisper:** recordings live in `VIDEO_PROMPTING_LIBRARY` (default `%USERPROFILE%\Videos\VideoPrompting`), including optional `events.json` (structured clicks & keystrokes recorded only while the input overlay is on). Set `VIDEO_PROMPTING_WHISPER_CLI` and `VIDEO_PROMPTING_WHISPER_MODEL` — or place `whisper-cli.exe` and a `ggml-*.bin` model inside `%LOCALAPPDATA%\video-prompting\whisper\` — to enable automatic background transcription after finalization; missing Whisper never blocks finalizing a recording.

## MCP & AI Skill Integration (Gentle Shell / Pi)

Point your MCP client to `target\release\video-prompting-mcp.exe` (stdio transport):

```json
{
  "mcpServers": {
    "video-prompting": {
      "command": "C:\\Users\\joseg\\GitHub\\video-prompting\\target\\release\\video-prompting-mcp.exe",
      "env": {
        "VIDEO_PROMPTING_APP": "C:\\Users\\joseg\\GitHub\\video-prompting\\target\\release\\video-prompting.exe"
      }
    }
  }
}
```

- Every disclosure tool (`get_transcript`, `get_events`, `get_screenshot`, `get_frames`, `get_video`, `get_audio`) and `start_recording` requires explicit local approval in `video-prompting.exe` (Allow/Deny dialog defaulting to Deny, cancellable with `Esc`, auto-declined after 120 s, over a current-user-only local named pipe).
- The MCP server is self-contained: it sends the full interpretation guide in `instructions` and exposes the `review_recording` MCP prompt (`prompts/list`, `prompts/get`). For direct disk inspection (without MCP) or clients that ignore MCP `instructions`, use [skills/interpret-recordings/SKILL.md](skills/interpret-recordings/SKILL.md).

## Pi Extension (Record & Stage Into Chat Without Auto-Sending)

[extensions/pi-video-prompting/index.ts](extensions/pi-video-prompting/index.ts) is a zero-dependency Pi / Gentle Shell extension. Use `/rec`, `Alt+R`, or **[ Rec ]** in fullscreen mode to open capture setup in the Windows app. Choose a target and confirm **Start** locally; nothing records until then. Direct arguments are still available. When you stop, the extension stages the recording context, transcript, screenshots, and `events.json` **without sending** — review the input before pressing `Enter`.

Add it to `%USERPROFILE%\.gentle-shell\agent\settings.json` (or launch `pi -e C:\Users\joseg\GitHub\video-prompting\extensions\pi-video-prompting\index.ts`):

```json
{
  "extensions": [
    "C:/Users/joseg/GitHub/video-prompting/extensions/pi-video-prompting/index.ts"
  ]
}
```

See [extensions/pi-video-prompting/README.md](extensions/pi-video-prompting/README.md) for all subcommands (`/rec video|audio|audio+sys|system|attach [id]|ready|clear`).
