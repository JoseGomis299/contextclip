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

See the [Windows visual style guide](docs/visual-style.md) for shared app chrome and native system exceptions.

## Install

From a clone, one command builds the release, installs it under `%LOCALAPPDATA%\video-prompting\bin`, and registers the MCP server, the `interpret-recordings` skill and the Pi extension with every detected client (Pi / Gentle Shell, OpenCode, Codex, Antigravity, Claude Code):

```powershell
powershell -ExecutionPolicy Bypass -File scripts\install.ps1
```

Without a clone, the same script downloads the published GitHub release asset `video-prompting-windows-x64.zip` and verifies its SHA-256:

```powershell
powershell -ExecutionPolicy Bypass -Command "& ([scriptblock]::Create((irm https://raw.githubusercontent.com/JoseGomis299/video-prompting/main/scripts/install.ps1)))"
```

Useful options:

- `-Whisper` also runs [`scripts/install-whisper.ps1`](#whisper-setup-local-transcription).
- `-Clients claude,codex` limits registration to those clients; `none` skips it.
- `-WhatIf` shows the plan without changing anything.
- `-Uninstall` removes what the installer added.

Reruns are idempotent. Every edited client config gets a timestamped backup and keeps its unrelated settings. See [docs/install.md](docs/install.md) for each client's exact files and commands, with sources, and for `scripts/package-release.ps1`, which builds the release zip and its `.sha256` locally without publishing.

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
| `Ctrl+Alt+D` | `freeze_canvas` | Toggle frozen annotation canvas (see controls below) |
| `Ctrl+Alt+T` | `cursor_trail` | Toggle cursor trail |
| `Ctrl+Alt+K` | `input_overlay` | Toggle visual click ripples & pressed-key HUD (on by default while recording; off unhooks global input hooks immediately for privacy) |
| `Ctrl+Alt+C` | `camera` | Toggle floating webcam overlay while recording (off by default; drag to move, drag edges/corners to resize, double-click for fullscreen, double-click or `Esc` to exit fullscreen; hardware camera closes immediately when off or stopped) |
| `Ctrl+Alt+A` | `audio_only` | Audio-only mode: choose Microphone, Microphone + System, or System audio only (no video captured); stops when already recording |

- **Screenshot confirmation:** a saved region screenshot shows a temporary thumbnail inside Video Prompting without taking focus. The notice shows `1/6` through `6/6` for the screenshots `/rec` attaches. Later screenshots are still saved and available through MCP, but `/rec` does not attach them. Click **×** to dismiss the notice without deleting the screenshot.
- **Floating dockable toolbar:** appears while recording, docked centered at the top edge by default; drag the handle to move freely or dock to top, bottom, left, or right (flips horizontal/vertical automatically). Never steals focus (`WS_EX_NOACTIVATE`) and is hidden from capture (`WDA_EXCLUDEFROMCAPTURE`).
- **Frozen annotation:** click the pencil or use `Ctrl+Alt+D`. The drawing panel opens below the pencil toolbar and wraps its controls when space is tight. From left to right: brush (pen/highlighter), current size (click to adjust), current color (six quick swatches and a custom RGB selector), and shapes (line, arrow, rectangle, ellipse). Eraser, undo, redo, clear, and close are also available. Hover for tooltips; use `Tab` / `Shift+Tab` and `Enter` or `Space` to operate the panel from the keyboard. In the color dropdown, the sliders icon opens the custom RGB selector. Click a slider or focus it and use `Left` / `Right` for exact adjustments; click the current color again to return to the swatches. `Esc` first dismisses an open dropdown; with no dropdown it closes drawing and discards current marks without stopping the recording. Existing tool, size, color, and history shortcuts still work.
- **Audio policy:** microphone on by default (`narration.wav` + MP4 track); window targets record only that process tree's application audio (never silently falling back to the global mix); monitor targets keep system audio muted unless enabled under `[audio]` in `config.toml`.
- **Video encoding (`[video]` in `%APPDATA%\video-prompting\config.toml`):** optional `max_width` (`2`–`16384`), `max_height` (`2`–`16384`), and `bitrate_kbps` (`100`–`200000`). Omitting them keeps the native capture resolution and a size-based default bitrate; when set and the captured source exceeds the cap, frames (with overlays composited in capture space) are downscaled to even, aspect-ratio-preserving dimensions before H.264 encoding without upscaling smaller sources.
- **Storage & Whisper:** recordings live in `VIDEO_PROMPTING_LIBRARY` (default `%USERPROFILE%\Videos\VideoPrompting`), including optional `events.json` (structured clicks & keystrokes recorded only while the input overlay is on). Missing Whisper never blocks finalizing a recording; see [Whisper Setup](#whisper-setup-local-transcription) below to install it with zero environment variables, or override paths with `VIDEO_PROMPTING_WHISPER_CLI`, `VIDEO_PROMPTING_WHISPER_MODEL`, and `VIDEO_PROMPTING_WHISPER_VAD_MODEL`.

## Whisper Setup (Local Transcription)

Run the Windows installer script to set up `whisper-cli.exe`, `whisper-server.exe`, required DLLs, a multilingual Whisper model (Tiny by default), and the Silero VAD model `ggml-silero-v6.2.0.bin` (~0.9 MB) inside `%LOCALAPPDATA%\video-prompting\whisper\` for automatic discovery with no environment variables:

```powershell
# Auto-selects CUDA if an NVIDIA GPU is detected, otherwise CPU
powershell -ExecutionPolicy Bypass -File scripts/install-whisper.ps1
```

Options:

- `-Backend auto|cpu|cuda` (default `auto`): `cpu` downloads ~8 MB (`whisper-bin-x64.zip`); `cuda` downloads ~671 MB (`whisper-cublas-12.4.0-bin-x64.zip`, self-contained CUDA 12.4 DLLs requiring only an NVIDIA GPU driver).
- `-Model tiny|small|turbo` (named only, default `tiny`):
  - `tiny`: `ggml-tiny-q5_1.bin` (~32 MB).
  - `small`: `ggml-small-q5_1.bin` (~190 MB).
  - `turbo`: `ggml-large-v3-turbo-q5_0.bin` (~574 MB).
- `-NoVad`: skip installing the Silero VAD model (`ggml-silero-v6.2.0.bin`).
- `-Destination <path>`: install to a custom folder instead of `%LOCALAPPDATA%\video-prompting\whisper\`.
- `-Force`: re-download and overwrite existing verified files.
- `-SourceDir <path>`: install offline from a local directory containing the archives and model files.
- `-SkipSmokeTest`: skip the binary startup checks (SHA-256 verification still runs).

The installer verifies the `whisper.cpp` v1.9.2 archives and model files against pinned SHA-256 hashes before extraction or placement. It runs `whisper-cli.exe --help` and `whisper-server.exe --help` before updating the install, using either the newly extracted binaries in staging or the existing binaries if reused. These checks verify binary startup only; they do not load a model or test transcription. If a smoke check fails, the installer leaves the destination unchanged.

When you choose a different `-Model`, the installer removes the other managed model files listed above from the destination. It leaves Silero VAD and unrelated files alone. If `VIDEO_PROMPTING_WHISPER_MODEL` is set, the app uses that path instead of auto-discovery. Clear it to use the model in the default install directory, or update it to point to the selected file, especially if it pointed to a model the installer removed.

## MCP & AI Skill Integration (Gentle Shell / Pi)

`scripts\install.ps1` registers the server automatically (see [Install](#install)). To configure a client by hand, point it to `video-prompting-mcp.exe` (stdio transport; for example `%LOCALAPPDATA%\video-prompting\bin\video-prompting-mcp.exe` or `target\release\video-prompting-mcp.exe`):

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

[extensions/pi-video-prompting/index.ts](extensions/pi-video-prompting/index.ts) is a zero-dependency Pi / Gentle Shell extension. Use `/rec` or `Alt+R` to open capture setup in the Windows app. Choose a target, adjust the icon toggles (hover or focus them to see their state), and confirm **Start Recording** locally; nothing records until then. Capture setup adds no resolution cap; the `[video]` settings still apply. The transcript is produced after Stop if **Save transcript** is on. Direct arguments are still available. When you stop, the extension stages the recording context, transcript, screenshots, and `events.json` **without sending**. In fullscreen Pi, click **View** to preview or **✕** to detach. In either mode, use `/rec show` or **Alt+W** to preview, and `/rec clear` or **Alt+X** to detach. Press `Enter` to send the draft with the staged attachment.

`scripts\install.ps1` adds the installed copy for you. If the app is not running, the extension launches it from `VIDEO_PROMPTING_APP`, a clone's `target\release` (or `target\debug`), the `bin` folder next to the installed extension (any `-InstallDir`), or `%LOCALAPPDATA%\video-prompting\bin`. To add it by hand, edit `%USERPROFILE%\.gentle-shell\agent\settings.json` (or launch `pi -e C:\Users\joseg\GitHub\video-prompting\extensions\pi-video-prompting\index.ts`):

```json
{
  "extensions": [
    "C:/Users/joseg/GitHub/video-prompting/extensions/pi-video-prompting/index.ts"
  ]
}
```

See [extensions/pi-video-prompting/README.md](extensions/pi-video-prompting/README.md) for all subcommands (`/rec video|audio|audio+sys|system|attach [id]|show|ready|clear|prune`).
