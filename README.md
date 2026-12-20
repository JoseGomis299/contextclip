# Video Prompting

Video Prompting is a Windows desktop screen recorder and local MCP server that prepares screen recordings, narration transcripts, annotated frames, clips and targeted screenshots for AI assistants.

You record with a tray app, annotate while paused or frozen, and stop when the moment is over. The finished recording is stored locally and exposed to AI clients through `video-prompting-mcp.exe`. Content is shared with a client only after you approve each request in the desktop app; recordings stay local unless you choose to send them.

## Quick start

### Install or update the native setup wizard

Requires Windows 11, PowerShell 5.1 or 7+, and an interactive terminal. This downloads the latest native installer, verifies its published SHA-256, opens the [English setup wizard](docs/install.md#native-windows-installer), and removes the temporary download. After choosing Install or Update, open a new terminal and run `video-prompting` from any directory to reopen the wizard.

```powershell
$ErrorActionPreference = 'Stop'
$dir = Join-Path $env:TEMP "video-prompting-setup-$PID"
try {
  New-Item -ItemType Directory -Force $dir | Out-Null
  $exe = Join-Path $dir 'video-prompting-installer.exe'
  $base = 'https://github.com/JoseGomis299/video-prompting/releases/latest/download'
  Invoke-WebRequest "$base/video-prompting-installer.exe" -OutFile $exe
  $expected = ((Invoke-WebRequest "$base/video-prompting-installer.exe.sha256").Content -split '\s+')[0]
  if ((Get-FileHash $exe -Algorithm SHA256).Hash -ne $expected) { throw 'Installer SHA-256 mismatch' }
  & $exe
  if ($LASTEXITCODE -ne 0) { throw "Video Prompting setup failed (exit $LASTEXITCODE)" }
} finally {
  Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction SilentlyContinue
}
```

To build the installer from source instead, run `cargo build --release --locked -p video-prompting-installer` and open `target\release\video-prompting-installer.exe`.

### Run with npm

On Windows 11 with Node.js 18 or newer, the npm launcher downloads the latest published installer, verifies its SHA-256 and opens the same wizard:

```powershell
npx video-prompting
```

Or install the command globally and run it from any directory:

```powershell
npm install -g video-prompting
video-prompting
```

After the wizard installs or updates the app, `video-prompting` is also added to your user `PATH` for new terminals, so npm is no longer required. See the [npm package](packages/npm/README.md) for arguments, cache location and platform requirements.

### Legacy PowerShell install or update (no clone)

Requires Windows 11 and Windows PowerShell 5.1 or PowerShell 7+. This runs the latest release installer for the current user:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -Command "& ([scriptblock]::Create((irm https://github.com/JoseGomis299/video-prompting/releases/latest/download/install.ps1)))"
```

- **In a terminal with no options**, choose a guided install/update or a read-only update check. Review the selected clients, optional Pi / Gentle Shell extension, and optional Whisper model before confirming. Enter cancels.
- Options, console redirection, stream redirection on the installer call, or a `-NonInteractive` PowerShell host preserve unattended operation. Add installer options after the closing parentheses; for example `-Whisper` also installs local transcription with `whisper.cpp`.
- Release installs verify the ZIP's SHA-256 and replace only files and client registrations that changed.
- Inside a clone, run `powershell -ExecutionPolicy Bypass -File scripts\install.ps1 -Update` to update from the latest release without running `cargo build`.
- `-Uninstall` removes the binaries, skills and client registrations added by the installer, and keeps your recordings and Whisper files.

What the installer sets up:

- `video-prompting.exe` and `video-prompting-mcp.exe` in `%LOCALAPPDATA%\video-prompting\bin`.
- The `interpret-recordings` skill and, by default, the Pi / Gentle Shell extension, plus the `release.json` version marker for release installs.
- The MCP server registered with every detected client: Pi / Gentle Shell, OpenCode, Codex, Antigravity and Claude Code. Each edited config gets a timestamped backup; unrelated settings stay untouched.
- Optional Whisper binaries, a model and the Silero VAD model under `%LOCALAPPDATA%\video-prompting\whisper`.

See [docs/install.md](docs/install.md) for every option, per-client file and command, and the full safety notes.

### From a clone

Requires the Rust MSVC toolchain, Visual Studio C++ Build Tools and Windows 11 SDK `10.0.26100.0` or newer.

```powershell
powershell -ExecutionPolicy Bypass -File scripts\install.ps1
```

For a default install from a clone, the installer runs `cargo build --workspace --release` and installs from `target\release`. Use `-NoBuild` to reuse an existing build, `-Clients claude,codex` to limit registration, `-WhatIf` to print the plan without changes, or `-Whisper` to set up local transcription.

## How it works

```text
record → finalize into the local library → AI client calls MCP → you approve in the app → reviewed evidence
```

1. **Record.** The tray app captures a monitor, window or region with native Windows Graphics Capture and Media Foundation H.264/AAC MP4 encoding. Capture is pause-aware, so paused time is excluded from the media timeline. Microphone narration, application audio and optional system audio are captured alongside it.
2. **Annotate while recording.** Use the floating toolbar, region screenshots, frozen annotation canvas, cursor trail, click ripples and keystroke HUD. A shortcut marks exactly the moment you want to explain.
3. **Finalize.** Stopping writes an immutable recording folder under the library root with `metadata.json`, `video.mp4`, `narration.wav` / `system.wav`, screenshots, optional `events.json` and an optional `transcript.json`. Background overview-grid generation picks distinct moments and keyframes. Missing Whisper never blocks finalizing.
4. **Interpret through MCP.** Your AI client runs `video-prompting-mcp.exe` over stdio. It can list and search recordings freely, but any transcript, event log, screenshot, frame, overview grid, clip, video or audio access opens an Allow/Deny dialog in `video-prompting.exe` (default Deny, cancellable with `Esc`, auto-declined after 120 s, over a current-user-only named pipe).
5. **Review.** The client can append a review with a summary and key moments, which becomes part of the searchable record.

Your library lives in `VIDEO_PROMPTING_LIBRARY` or by default `%USERPROFILE%\Videos\VideoPrompting`.

### Components

| Crate | Binary / role |
|---|---|
| `crates/recorder-app` | `video-prompting.exe` — Windows tray app, global shortcuts, dockable toolbar, frozen annotation canvas, screenshot picker and notice, cursor trail, click/keystroke HUD, camera overlay, capture setup, overview-grid generation and the local MCP approval pipe (`\\.\pipe\video-prompting-control`). |
| `crates/recorder-mcp` | `video-prompting-mcp.exe` — stdio MCP server exposing metadata, search, review history and per-call user-approved access to transcripts, events, screenshots, overview grids, frames, clips, video and audio, plus remote recording requests. |
| `crates/recorder-capture` | Native Windows Graphics Capture + Direct3D11 + Media Foundation H.264/AAC MP4 recorder with pause-excluded timeline, configurable resolution/bitrate, and frame extraction. |
| `crates/recorder-audio` | WASAPI microphone, process-tree application loopback and opt-in system loopback capture plus WAV narration export. |
| `crates/recorder-library` | Atomic local recording archive (`<root>/<32-hex id>/`), finalized-only listing, screenshots, transcripts, keyframes, overview artifacts, append-only timestamped reviews and full-text search. |
| `crates/recorder-frames` | Shared frame decoding, keyframe selection, near-duplicate detection and overview-grid composition used by the app and MCP. |
| `crates/recorder-transcribe` | Local `whisper.cpp` runner (`16 kHz` mono WAV normalization → `transcript.json`) with bounded live preview and a persistent `whisper-server` engine outside the recording path. |
| `crates/recorder-interaction` | Platform-free region selection, frozen canvas state and software RGBA mark/trail rasterizer. |
| `crates/recorder-session` | Shared pause-excluded `RecordingClock` timeline used across capture, audio, screenshots and reviews. |

See the [Windows visual style guide](docs/visual-style.md) for shared app chrome and native system exceptions.

## MCP and AI clients

`scripts\install.ps1` registers the server automatically. To configure a client by hand, point it at `video-prompting-mcp.exe` (stdio transport, for example `%LOCALAPPDATA%\video-prompting\bin\video-prompting-mcp.exe` or `target\release\video-prompting-mcp.exe`):

```json
{
  "mcpServers": {
    "video-prompting": {
      "command": "C:\\Users\\you\\AppData\\Local\\video-prompting\\bin\\video-prompting-mcp.exe"
    }
  }
}
```

### Tools

| Tool | Approval | Purpose |
|---|---|---|
| `list_recordings` | No | Finalized recordings, newest first: metadata, screenshots, transcript/events status and review count |
| `get_latest_recording` | No | Metadata for the most recently finalized recording |
| `get_recording` | No | Metadata for one recording |
| `search_recordings` | No | Full-text hits across titles, reviews, key moments and transcript |
| `get_transcript` | Yes | Timestamped transcript segments, paged in ~16 KB pages |
| `get_events` | Yes | Structured clicks and pressed keys/shortcuts on the media timeline, when the input overlay was enabled |
| `get_screenshot` | Yes | One saved region screenshot as a PNG image |
| `get_overview` | Yes | One JPEG overview grid of up to 16 timestamped key moments, with keyframe metadata and near-duplicate count |
| `get_frames` | Yes | Up to 32 sampled frames from a range (default 4); near-duplicates dropped; JPEG by default, PNG/high detail limited to 8 |
| `get_clip` | Yes | An MP4 clip of a range, aligned to a keyframe and at most 60 s, for models that accept video |
| `get_video` | Yes | A resource link to `video.mp4` (never base64) |
| `get_audio` | Yes | Whole-track link by default; `delivery: "inline"` returns a 16 kHz mono WAV clip of at most 60 s |
| `start_recording` | App confirmation | Asks you in the app to start a new recording; capture starts only if you accept |
| `start_annotated_capture` | App confirmation | Starts a screenshot or silent video session for the display or window selected in the app |
| `add_capture_annotation` | Existing session | Adds a stroke, arrow, or text label in the captured frame |
| `finish_annotated_capture` | Existing session | Saves the annotated PNG or video and returns its recording ID, without sharing the media |
| `save_review` | No | Appends a review with a summary and optional key moments |

Request validation happens before any approval prompt: bad IDs, out-of-range slices, oversized clips and undeclared arguments fail without asking. Error messages never contain local paths. The server also embeds the full interpretation guide in MCP `instructions` and exposes the `review_recording` prompt.

For direct inspection without MCP, or clients that ignore MCP instructions, use [skills/interpret-recordings/SKILL.md](skills/interpret-recordings/SKILL.md). Full MCP protocol, paging and inline-audio details are in [crates/recorder-mcp/README.md](crates/recorder-mcp/README.md).

## Recording features and shortcuts

Default shortcuts (configurable in `%APPDATA%\video-prompting\config.toml`):

| Shortcut | Config key | Action |
|---|---|---|
| `Ctrl+Alt+R` | `start_stop` | Start / stop recording |
| `Ctrl+Alt+P` | `pause_resume` | Pause / resume (pauses are excluded from media time) |
| `Ctrl+Alt+S` | `screenshot` | Region screenshot linked to the invocation frame's media timestamp (releasing the drag captures it, `Esc` cancels) |
| `Ctrl+Alt+D` | `freeze_canvas` | Toggle frozen annotation canvas |
| `Ctrl+Alt+T` | `cursor_trail` | Toggle cursor trail |
| `Ctrl+Alt+K` | `input_overlay` | Toggle visual click ripples and pressed-key HUD (on by default while recording; off unhooks global input hooks immediately) |
| `Ctrl+Alt+C` | `camera` | Toggle floating webcam overlay while recording (drag to move, drag edges/corners to resize, double-click for fullscreen, double-click or `Esc` to exit fullscreen) |
| `Ctrl+Alt+A` | `audio_only` | Audio-only mode: choose Microphone, Microphone + System, or System audio only; stops when already recording |

- **Screenshot confirmation:** a saved region screenshot shows a temporary thumbnail inside Video Prompting without taking focus. The notice shows `1/6` through `6/6` for the screenshots `/rec` attaches. Later screenshots are still saved and available through MCP, but `/rec` does not attach them. Click **×** to dismiss the notice without deleting the screenshot.
- **Floating dockable toolbar:** appears while recording, docked centered at the top edge by default; drag the handle to move freely or dock to top, bottom, left or right (flips horizontal/vertical automatically). Never steals focus (`WS_EX_NOACTIVATE`) and is hidden from capture (`WDA_EXCLUDEFROMCAPTURE`).
- **Frozen annotation:** click the pencil or use `Ctrl+Alt+D`. The drawing panel opens below the pencil toolbar and wraps its controls when space is tight. It offers pen, highlighter, line, arrow, rectangle, ellipse, eraser, undo, redo, clear and close; six quick color swatches plus a custom RGB selector; and independent sizes. Hover for tooltips; use `Tab` / `Shift+Tab` and `Enter` or `Space` to operate the panel from the keyboard. Hold `Shift` while dragging for squares/circles or 45° line snapping. `Esc` first dismisses an open dropdown; with no dropdown it closes drawing and discards current marks without stopping the recording.
- **Audio policy:** microphone on by default (`narration.wav` + MP4 track); window targets record only that process tree's application audio (never silently falling back to the global mix); monitor targets keep system audio muted unless enabled under `[audio]` in `config.toml`.
- **Video encoding (`[video]` in `%APPDATA%\video-prompting\config.toml`):** optional `max_width` (`2`–`16384`), `max_height` (`2`–`16384`) and `bitrate_kbps` (`100`–`200000`). Omitting them keeps native capture resolution and a size-based default bitrate; when a cap is set, frames (with overlays composited in capture space) are downscaled to even, aspect-ratio-preserving dimensions before H.264 encoding without upscaling smaller sources.
- **Storage:** recordings live in `VIDEO_PROMPTING_LIBRARY` (default `%USERPROFILE%\Videos\VideoPrompting`), including optional `events.json` (clicks and keystrokes recorded only while the input overlay is on). Missing Whisper never blocks finalizing a recording.

## Pi extension

[extensions/pi-video-prompting/index.ts](extensions/pi-video-prompting/index.ts) is a zero-dependency Pi / Gentle Shell extension. Use `/rec` or `Alt+R` to open capture setup in the Windows app. Choose a target, adjust the icon toggles (hover or focus them to see their state), and confirm **Start Recording** locally; nothing records until then. The transcript is produced after Stop if **Save transcript** is on. Direct arguments are still available. When you stop, the extension stages the recording context, transcript, overview grid, screenshots and `events.json` **without sending**. In fullscreen Pi, click **View** to preview or **✕** to detach; use `/rec show` or **Alt+W** to preview and `/rec clear` or **Alt+X** to detach. Press `Enter` to send the draft with the staged attachment.

`scripts\install.ps1` copies the extension by default and adds it to settings when Pi / Gentle Shell is selected. Use `-OmitExtensions` on install or update to skip both steps without removing an existing extension or changing MCP registration or skills. Do not combine it with `-Uninstall`. If the app is not running, the extension launches it from `VIDEO_PROMPTING_APP`, a clone's `target\release` (or `target\debug`), the `bin` folder next to the installed extension, or `%LOCALAPPDATA%\video-prompting\bin`. See [extensions/pi-video-prompting/README.md](extensions/pi-video-prompting/README.md) for all subcommands (`/rec video|audio|audio+sys|system|attach [id]|show|ready|clear|prune`).

## Whisper setup (local transcription)

Use `-Whisper` with the installer, or run the Whisper installer directly to place `whisper-cli.exe`, `whisper-server.exe`, required DLLs, a multilingual Whisper model (Tiny by default) and the Silero VAD model `ggml-silero-v6.2.0.bin` (~0.9 MB) inside `%LOCALAPPDATA%\video-prompting\whisper\` for automatic discovery with no environment variables:

```powershell
# Auto-selects CUDA if an NVIDIA GPU is detected, otherwise CPU
powershell -ExecutionPolicy Bypass -File scripts\install-whisper.ps1
```

Options:

- `-Backend auto|cpu|cuda` (default `auto`): `cpu` downloads ~8 MB (`whisper-bin-x64.zip`); `cuda` downloads ~671 MB (`whisper-cublas-12.4.0-bin-x64.zip`, self-contained CUDA 12.4 DLLs requiring only an NVIDIA GPU driver).
- `-Model tiny|small|turbo` (named only, default `tiny`): `ggml-tiny-q5_1.bin` (~32 MB), `ggml-small-q5_1.bin` (~190 MB), `ggml-large-v3-turbo-q5_0.bin` (~574 MB).
- `-NoVad`: skip installing the Silero VAD model (`ggml-silero-v6.2.0.bin`).
- `-Destination <path>`: install to a custom folder instead of `%LOCALAPPDATA%\video-prompting\whisper\`.
- `-Force`: re-download and overwrite existing verified files.
- `-SourceDir <path>`: install offline from a local directory containing the archives and model files.
- `-SkipSmokeTest`: skip the binary startup checks (SHA-256 verification still runs).

The installer verifies `whisper.cpp` v1.9.2 archives and model files against pinned SHA-256 hashes before extraction or placement, and runs `whisper-cli.exe --help` / `whisper-server.exe --help` before updating the install. These checks verify binary startup only; they do not load a model or test transcription. If a smoke check fails, the destination is left unchanged. Switching `-Model` removes the other managed model files from the destination, leaving Silero VAD and unrelated files alone. Override discovery with `VIDEO_PROMPTING_WHISPER_CLI`, `VIDEO_PROMPTING_WHISPER_MODEL` and `VIDEO_PROMPTING_WHISPER_VAD_MODEL`; clear an override to return to auto-discovery.

## Build, test and release

```sh
# Run the full workspace test suite
cargo test --workspace

# Run the Pi extension tests
node --test extensions/pi-video-prompting/extension.test.ts

# Build optimized release binaries:
#   target\release\video-prompting.exe
#   target\release\video-prompting-mcp.exe
cargo build --workspace --release
```

Installer and release-packager tests run offline against isolated temp profiles:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\install.test.ps1
```

Hardware and OS-integration tests are `#[ignore]`d by default and can be run explicitly:

```sh
cargo test -p recorder-capture -- --ignored --test-threads=1
cargo test -p recorder-audio -- --ignored --test-threads=1
cargo test -p recorder-app --test control_pipe -- --ignored --test-threads=1
cargo test -p recorder-app --test control_dialog -- --ignored --test-threads=1
cargo test -p recorder-app --test hardware -- --ignored --test-threads=1
```

To package a release locally (builds the workspace unless `-NoBuild` is passed):

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package-release.ps1
```

This writes `target\package\video-prompting-windows-x64.zip`, its `.sha256`, and `install.ps1`. Publishing them to a GitHub release is a manual step; see [docs/install.md](docs/install.md#release-asset-packaging-only) for the release layout and upload command.
