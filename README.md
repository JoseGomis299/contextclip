# ContextClip

ContextClip is a screen recorder and local MCP server that turns screen activity into reviewable context for AI assistants: annotated captures, clips, frames, transcripts and screenshots.

Record with the tray app, annotate while paused or frozen, and stop when the moment is over. Recordings are stored locally.

## Quick start

Requires Windows 11 or Linux x64.

### npm

With Node.js 18 or newer:

```powershell
npx @jose299/contextclip
```

Or install the command globally:

```powershell
npm install -g @jose299/contextclip
contextclip
```

The launcher downloads the latest platform installer from GitHub, verifies its SHA-256 and opens the setup wizard. On Windows, `contextclip` is added to your user `PATH` for new terminals. On Linux, the installer links `~/.local/bin/contextclip`; add `~/.local/bin` to your `PATH` if it is not already there.

### Linux bootstrap

Download, verify and run the native Linux installer with explicit unattended flags:

```sh
curl -fsSL https://github.com/JoseGomis299/contextclip/releases/latest/download/install.sh | bash -s -- --install --clients auto --plugins pi,openclaw --model tiny
```

Omit `--model` to skip Whisper, or use `--model tiny`, `small`, or `turbo`; Linux downloads use the pinned CPU runtime. The installer supports the same flags as Windows. `scripts/install.sh` requires `curl` or `wget`, `sha256sum`, and `mktemp`. From a terminal, run `bash scripts/install.sh --install --dry-run` to preview with the repository bootstrap script.

### PowerShell

Downloads the latest native installer, verifies its SHA-256 and opens the setup wizard:

```powershell
$ErrorActionPreference = 'Stop'
$dir = Join-Path $env:TEMP "contextclip-setup-$PID"
try {
  New-Item -ItemType Directory -Force $dir | Out-Null
  $exe = Join-Path $dir 'contextclip-installer.exe'
  $base = 'https://github.com/JoseGomis299/contextclip/releases/latest/download'
  Invoke-WebRequest "$base/contextclip-installer.exe" -OutFile $exe
  $expected = ((Invoke-WebRequest "$base/contextclip-installer.exe.sha256").Content -split '\s+')[0]
  if ((Get-FileHash $exe -Algorithm SHA256).Hash -ne $expected) { throw 'Installer SHA-256 mismatch' }
  & $exe
  if ($LASTEXITCODE -ne 0) { throw "ContextClip setup failed (exit $LASTEXITCODE)" }
} finally {
  Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction SilentlyContinue
}
```

The wizard lets you choose:

- MCP clients and optional plugins independently.
- Whisper transcription: **Turbo** is recommended and preselected, with **Small**, **Tiny** and **Do not install Whisper** available.
- Install, Update, Check for updates or Uninstall. If a newer release exists, the wizard shows it on entry and preselects **Update**.

See [docs/install.md](docs/install.md) for automation flags and per-client details.

### Agent-driven install

An agent can install ContextClip without the wizard. Download `contextclip-installer.exe` and its `.sha256` sidecar from the latest release, verify the hash, then run the installer with explicit flags:

```powershell
# Preview the plan without changing anything.
.\contextclip-installer.exe --install --clients auto --plugins pi --model turbo --dry-run

# Install with MCP registration, the Pi / Gentle Shell extension and Whisper Turbo.
.\contextclip-installer.exe --install --clients auto --plugins pi --model turbo

# Install OpenClaw MCP registration and its extension without downloading Whisper.
.\contextclip-installer.exe --install --clients openclaw --plugins openclaw
```

- `--clients auto` registers the MCP server for the clients detected on the PC. Use an explicit list such as `--clients pi,codex,openclaw` or `--clients none` instead.
- `--plugins pi` adds the Pi / Gentle Shell extension; `--plugins openclaw` adds the OpenClaw extension. Automation installs no plugin unless asked: request each plugin explicitly, otherwise use `--plugins none` or omit it.
- `--model turbo` installs Whisper Turbo (`ggml-large-v3-turbo-q5_0.bin`, ~574 MB) with its runtime under `%LOCALAPPDATA%\contextclip\whisper` on Windows or `$XDG_DATA_HOME/contextclip/whisper` (default `~/.local/share/contextclip/whisper`) on Linux. `--backend auto` selects CUDA when detected on Windows and CPU elsewhere; `--model skip` keeps an existing model.
- `--root PATH` installs under `PATH` instead. `--release-dir PATH` installs from a local `contextclip-windows-x64.zip` or `contextclip-linux-x64.zip` and its `.sha256`.

The installer no longer offers a capture-permission setting. The app ignores the old permission setting and still honors unrelated preferences.

Verify the result and report it:

```powershell
.\contextclip-installer.exe --check
Get-Item "$env:LOCALAPPDATA\contextclip\bin\contextclip.exe", "$env:LOCALAPPDATA\contextclip\bin\contextclip-mcp.exe", "$env:LOCALAPPDATA\contextclip\whisper\ggml-large-v3-turbo-q5_0.bin"
```

Restart affected AI clients afterwards. If the user only needs the one-file PowerShell installer, it accepts the same choices: `-Whisper -WhisperModel turbo` installs Whisper Turbo, and the Pi / Gentle Shell extension is installed unless `-OmitExtensions` is passed.

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -Command "& ([scriptblock]::Create((irm https://github.com/JoseGomis299/contextclip/releases/latest/download/install.ps1))) -Whisper -WhisperModel turbo"
```

See [docs/install.md](docs/install.md) for every flag and per-client registration detail.

### From source

Requires the Rust MSVC toolchain, Visual Studio C++ Build Tools and Windows 11 SDK.

```powershell
cargo build --release --locked -p contextclip-installer
target\release\contextclip-installer.exe
```

To install an unreleased build offline, package it with `scripts\package-release.ps1` and pass `--release-dir target\package` to the installer.

## How it works

```text
record → annotate and finalize locally → AI client calls MCP → reviewed context
```

1. **Record.** Capture a monitor, window or region with Windows Graphics Capture and Media Foundation H.264/AAC encoding. Pauses are excluded from the media timeline. Microphone narration, application audio and optional system audio are captured alongside it.
2. **Annotate.** Use the floating toolbar, region screenshots, frozen annotation canvas, cursor trail, click ripples and keystroke overlay.
3. **Finalize.** Stopping writes an immutable recording folder with `video.mp4`, metadata, audio, screenshots and optional events or transcript. Overview grids and keyframes are generated in the background. Missing Whisper never blocks finalizing.
4. **Use through MCP.** Your AI client runs `contextclip-mcp.exe` over stdio. Metadata and search are immediately available; media access opens an Allow/Deny dialog in `contextclip.exe` by default.
5. **Review.** A client can attach a summary and key moments, making them searchable with the recording.

The library is stored in `CONTEXTCLIP_LIBRARY` or by default `%USERPROFILE%\Videos\ContextClip`.

### Components

| Crate | Role |
|---|---|
| `crates/recorder-app` | `contextclip.exe` — tray app, shortcuts, toolbar, annotation canvas, capture setup, overlays and local MCP control pipe. |
| `crates/recorder-mcp` | `contextclip-mcp.exe` — stdio MCP server with metadata, search, reviews and local media access. |
| `crates/recorder-capture` | Windows Graphics Capture, Direct3D11 and Media Foundation H.264/AAC recorder. |
| `crates/recorder-audio` | WASAPI microphone, application loopback and optional system audio capture. |
| `crates/recorder-library` | Local recording archive, screenshots, transcripts, keyframes, overviews, reviews and search. |
| `crates/recorder-frames` | Frame decoding, keyframe selection, duplicate detection and overview composition. |
| `crates/recorder-transcribe` | Local `whisper.cpp` transcription and preview. |
| `crates/recorder-interaction` | Region selection and annotation state. |
| `crates/recorder-session` | Shared pause-excluded timeline. |

See the [Windows visual style guide](docs/visual-style.md) for app chrome details.

## MCP and AI clients

The setup wizard registers the server automatically. Manual configuration points a client at `contextclip-mcp.exe` over stdio:

```json
{
  "mcpServers": {
    "contextclip": {
      "command": "C:\\Users\\you\\AppData\\Local\\contextclip\\bin\\contextclip-mcp.exe"
    }
  }
}
```

### Tools

| Tool | Purpose |
|---|---|
| `list_recordings` | Finalized recordings, newest first |
| `get_latest_recording` | Metadata for the most recent recording |
| `get_recording` | Metadata for one recording |
| `search_recordings` | Search titles, reviews, key moments and transcripts |
| `get_transcript` | Timestamped transcript segments, paged |
| `get_events` | Clicks and keys on the media timeline |
| `get_screenshot` | One saved region screenshot as PNG |
| `get_overview` | JPEG grid of up to 16 timestamped key moments |
| `get_frames` | Sampled frames; JPEG by default, PNG/high detail limited to 8 |
| `get_clip` | MP4 clip of a range, at most 60 s |
| `get_video` | Resource link to `video.mp4` |
| `get_audio` | Audio link, or an inline WAV clip up to 60 s |
| `start_recording` | Requests a recording from the desktop app |
| `start_annotated_capture` | Starts an annotated screenshot or silent video session |
| `add_capture_annotation` | Adds a stroke, arrow or text label |
| `finish_annotated_capture` | Saves the annotated capture and returns its recording ID |
| `save_review` | Appends a review with summary and key moments |

MCP uses local stdio and does not open a network endpoint. Media reads require no prompt, and the app does not prompt before capture starts; the tool descriptions and embedded guide require the agent to confirm screen or audio capture with you in the conversation first. Annotation tools still require an active session. Deletion is separate and still requires explicit confirmation in the app. Errors never include local paths. The server embeds the interpretation guide in MCP `instructions` and exposes the `review_recording` prompt.

For direct inspection, see [skills/interpret-recordings/SKILL.md](skills/interpret-recordings/SKILL.md). Full protocol details are in [crates/recorder-mcp/README.md](crates/recorder-mcp/README.md).

## Shortcuts and recording features

Shortcuts are configurable in `%APPDATA%\contextclip\config.toml`:

| Shortcut | Config key | Action |
|---|---|---|
| `Ctrl+Alt+R` | `start_stop` | Start or stop recording |
| `Ctrl+Alt+P` | `pause_resume` | Pause or resume; pauses are excluded from media time |
| `Ctrl+Alt+S` | `screenshot` | Region screenshot linked to the invocation frame |
| `Ctrl+Alt+D` | `freeze_canvas` | Toggle frozen annotation canvas |
| `Ctrl+Alt+T` | `cursor_trail` | Toggle cursor trail |
| `Ctrl+Alt+K` | `input_overlay` | Toggle click ripples and key HUD |
| `Ctrl+Alt+C` | `camera` | Toggle and position the webcam overlay |
| `Ctrl+Alt+A` | `audio_only` | Audio-only capture |

- **Capture Setup:** `Loading preview…` means the app is waiting for a source preview, not recording.
- **Screenshots:** saved region screenshots show a local thumbnail and notice. Dismissing the notice does not delete the screenshot.
- **Toolbar:** dockable and movable without stealing focus; hidden from capture.
- **Frozen annotation:** pen, highlighter, line, arrow, rectangle, ellipse, eraser, undo, redo, clear, colors and sizes, operable by keyboard.
- **Audio:** microphone is on by default; window captures use that window's application audio; monitor captures keep system audio muted unless enabled under `[audio]`.
- **Video:** optional `max_width`, `max_height` and `bitrate_kbps` under `[video]`.
- **Storage:** recordings include optional `events.json` when the input overlay is enabled.

## Client extensions

[extensions/pi-contextclip/index.ts](extensions/pi-contextclip/index.ts) is a zero-dependency Pi / Gentle Shell extension. Use `/rec` or `Alt+R` to open capture setup, choose a target and confirm **Start Recording**. The extension stages recordings, overview grids, transcripts, screenshots and events without sending. Use `/rec show` to preview or `/rec clear` to detach; press `Enter` to send the draft with its attachment. See [extensions/pi-contextclip/README.md](extensions/pi-contextclip/README.md) for subcommands.

[extensions/openclaw-contextclip/](extensions/openclaw-contextclip/) provides the matching OpenClaw integration: `/rec` capture commands and `before_prompt_build` staging. The native setup wizard registers it in `openclaw.json` only when `--plugins openclaw` is selected; `--clients openclaw` independently configures MCP and installs the shared interpretation skill.

The setup wizard installs each plugin only when selected.

## Whisper transcription

Run `contextclip` and choose a model in the wizard:

- **Turbo** (~574 MB): recommended and preselected; highest accuracy.
- **Small** (~190 MB): balanced accuracy and resource use.
- **Tiny** (~32 MB): lowest resource use.
- **Do not install Whisper**: skips runtime, model and backend selection.

Choose CPU, CUDA or Auto. Auto reuses an existing verified backend, then selects CUDA when available or CPU otherwise. Existing verified models, runtime and Silero VAD are reused without downloading again. Runtime and model files are verified against pinned SHA-256 hashes. Override discovery with `CONTEXTCLIP_WHISPER_CLI`, `CONTEXTCLIP_WHISPER_MODEL` and `CONTEXTCLIP_WHISPER_VAD_MODEL`.

## Build, test and release

```sh
cargo test --workspace
node --test extensions/pi-contextclip/extension.test.ts
node --test extensions/openclaw-contextclip/extension.test.ts
cargo build --workspace --release
```

Release executables are `target\release\contextclip.exe` and `target\release\contextclip-mcp.exe`. Package a release locally with:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package-release.ps1
```

On Windows the package contains `contextclip-windows-x64.zip`, its `.sha256`, `contextclip-installer.exe` and its `.sha256`. On Linux, run `bash scripts/package-release.sh`; it writes the equivalent `contextclip-linux-x64.zip`, `contextclip-installer-linux-x64`, their `.sha256` sidecars, and `install.sh`. Both ZIPs include the Pi and OpenClaw extensions, excluding extension tests.

Hardware and OS integration tests are ignored by default:

```sh
cargo test -p recorder-capture -- --ignored --test-threads=1
cargo test -p recorder-audio -- --ignored --test-threads=1
cargo test -p recorder-app --test control_pipe -- --ignored --test-threads=1
cargo test -p recorder-app --test control_dialog -- --ignored --test-threads=1
cargo test -p recorder-app --test hardware -- --ignored --test-threads=1
```
