# recorder-app: ContextClip desktop recorder

Native Windows and Linux desktop shells (`contextclip.exe` / `contextclip`) wired to the real pipeline:
`recorder-capture` (video), `recorder-audio` (WASAPI or PulseAudio/PipeWire), `recorder-library`
(packages) and `recorder-transcribe` (local Whisper). Linux uses GTK3, Cairo/Pango,
StatusNotifierItem, X11 key grabs, and XDG desktop portals; it does not emulate
UI with terminal or message-box commands.

## Use

- Tray menu → **Source**: monitors, then visible top-level windows (title and
  process). The primary monitor is selected at start-up; the source is fixed
  while recording. **Start recording now** immediately records the named
  source. For capture setup instead, use `/rec` or `Alt+R` in Pi.
- Shortcuts (configurable): Ctrl+Alt+R start/stop, Ctrl+Alt+P pause/resume,
  Ctrl+Alt+S region screenshot (disabled while paused), Ctrl+Alt+D freeze
  canvas, Ctrl+Alt+T cursor trail, Ctrl+Alt+K toggle click & keystroke overlay.
- Floating recording toolbar: appears while recording, docked centered at the
  top edge by default; drag the left handle to move freely or snap/dock to any
  of the four screen edges (switches horizontal/vertical automatically). Hover
  over a control to see what it does and its configured shortcut, if any. Uses
  `WS_EX_NOACTIVATE` so clicking never steals focus, and `WDA_EXCLUDEFROMCAPTURE`
  so it never appears in the recording.
- Frozen drawing canvas: a two-row palette at the top left. Top row: the red
  **×**, the tools, then history; second row: colors, then size. Hover over
  any control for what it does and its shortcut.
  - Tools: **P** pen, **H** highlighter (translucent; overlapping parts of one
    stroke never darken), **L** straight line, **A** arrow, **R** rectangle,
    **O** ellipse, **E** eraser. Rectangles and ellipses are outlines. Hold
    **Shift** while dragging for a square or circle, or to snap lines and
    arrows to 45°; pressing or releasing Shift mid-drag reshapes at once.
  - Colors: **1–6** (also numpad). Picking a color while erasing returns to
    the pen.
  - Size: **[** / **]** (also **-** / **+**), the mouse wheel, or the
    palette's − and + buttons step through 1–128 px. Strokes and shapes,
    the highlighter and the eraser each keep their own size; the palette
    shows the current one.
  - A ring under the pointer outlines exactly the pixels a press will paint
    or erase, in the ink color (white for the eraser) with a contrasting
    halo. It follows moves and size changes, hides over the palette, and,
    like the palette, never appears in the recording.
  - History: **Ctrl+Z** undo, **Ctrl+Y** or **Ctrl+Shift+Z** redo,
    **Delete** clears all marks as one step that **Ctrl+Z** brings back.
    Unavailable actions are dimmed.

  Click the red **×** or press the configured freeze shortcut again to
  return to live video and clear the marks. Marks drawn while frozen are
  still recorded; palette and close clicks do not create click ripples.
  Only changed pixels are recomposed while drawing, so long lines and large
  shapes stay responsive.
- Click ripples & keystroke HUD: enabled by default while recording, composited
  into the video (cyan = left click, orange = right click, violet = middle click;
  bottom-center keycap chips for all pressed keys and shortcut chords). Toggle
  off anytime via the toolbar button or `Ctrl+Alt+K` (unhooks global input hooks
  immediately and clears the overlay, e.g. before typing passwords; raw keys are
  never written to disk or logs).
- Library root: `CONTEXTCLIP_LIBRARY`, else
  `%USERPROFILE%\Videos\ContextClip` (same as the MCP server). Each
  recording is `<root>/<id>/{metadata.json, video.mp4, narration.wav,
  transcript.json, screenshots/}`; it becomes visible when stop finalizes it.
- Whisper: `CONTEXTCLIP_WHISPER_CLI` / `CONTEXTCLIP_WHISPER_MODEL`
  (see `crates/recorder-transcribe`). After Stop, transcription runs in the
  background once the recording is finalized. A desktop overlay reports
  whether the recording was saved and shows transcript and key-frame outcomes
  separately. It never takes focus or appears in captures. After it closes,
  **Last recording** in the tray menu still shows the most recent result for
  this app session. If Whisper is unavailable or fails, the recording is kept
  and a tray notice says why.
- Visual artifacts (video only): after Stop, scene scanning runs in parallel
  with Whisper. The app selects the final key moments after the transcription
  attempt ends, using narration cues if a transcript was saved. If transcription
  is off or there is no audio, visual processing does not wait. `keyframes/`
  and `overview/` become ready together once both have been written and indexed.

## Private dictation child (Windows)

A local client can spawn `contextclip.exe --narrate-stdio` with piped
stdin and stdout. It bypasses the tray and recording library: no hotkeys,
recording packages, or saved transcripts. It uses the same local Whisper
configuration as the tray. The existing Whisper engine uses private temporary
files for inference and cleans them up when a request ends.

Send compact UTF-8 JSON objects, one per newline (up to 1024 bytes excluding
the newline). Drain stdout continuously. The child emits `{"type":"ready"}`
without opening the microphone. Send `{"action":"start"}` to start or
resume; `{"type":"listening"}` acknowledges capture. The default microphone
is the only input. `{"type":"text","text":"…"}` carries a settled, nonempty
chunk, never a partial rewrite. Send `{"action":"pause"}` to release the
microphone and decode the remaining accepted audio. `{"type":"paused"}` arrives
after those text records; wait for it before resuming. `{"action":"close"}` or
stdin EOF stops capture and cancels pending inference. It ends the session
with `{"type":"closed"}` then EOF if stdout is writable.

Malformed requests and redundant transitions are ignored. Failures use
`{"type":"error","message":"…"}` without paths or audio/text content.
If Whisper is unavailable or the microphone cannot open, the client can
retry `start`; a capture, inference, or queue failure during a turn ends
the session. The queue holds at most four seconds of pending audio while
inference is busy, with separate memory and packet-count limits. If the queue
cannot accept more audio, the child reports
`Dictation audio could not keep up.` and closes rather than silently dropping
speech. A quiet interval (~300 ms at a fixed amplitude threshold) can end a
phrase; continuous speech is split after at most four seconds of audio. This
is not a word-boundary guarantee.
Pause drains frames already accepted from WASAPI, not unread device buffers.

## Linux desktop app

Run `contextclip` without arguments on Linux in an X11 or Wayland desktop session.
The GTK3 app opens the recording library, registers a StatusNotifierItem tray,
starts global shortcuts, and serves the same JSON control protocol as Windows.
The tray provides source selection, capture setup, audio-only recording,
pause/resume, screenshots, annotation, and Quit. A native recording toolbar and
processing/status window remain available even when the desktop has no
StatusNotifierWatcher (the app reports that degraded tray state).

- **Sources and audio.** X11 lists monitors and top-level windows through the
  existing capture backend. Wayland cannot enumerate another application's
  windows or monitors: setup offers **Desktop or window (desktop portal)** and
  the compositor's own portal picker chooses the actual source when capture
  starts. Audio-only modes use the existing PulseAudio/PipeWire-compatible
  backend. Application-specific audio is not currently supported by the Linux
  audio backend and is never replaced silently with the system mix.
- **Shortcuts.** X11 uses real root-window key grabs (including CapsLock and
  NumLock variants). Wayland uses `org.freedesktop.portal.GlobalShortcuts` when
  the compositor implements it. Portal absence, rejection, or an X11 grab
  conflict produces a visible warning; tray and toolbar controls still work.
- **Annotation and screenshots.** The frozen canvas is a real GTK/Cairo drawing
  area with pen, highlighter, line, arrow, rectangle, ellipse, eraser, colors,
  brush sizes, undo/redo, and clear. Marks are passed to the same
  `RecordingSession` overlay timeline as Windows. Region screenshots use the
  existing picker state machine. Annotated-capture IPC supports stroke, arrow,
  and native Pango text annotations.
- **Processing.** Recording saved/transcript/key-frame milestones appear in a
  native non-activating status window and in the tray's Last recording item.

Current Linux limits, reported rather than silently emulated:

- Camera capture/overlay, cursor trail, and global click/keystroke HUD are not
  implemented by this backend. Their controls are not offered in setup, and a
  configured shortcut reports the unsupported feature.
- Wayland does not expose portable absolute window placement, global input, or
  source bounds. Annotation/picker windows therefore use fullscreen presentation
  there. Portal GlobalShortcuts support varies by compositor.
- GTK/X11/Wayland has no portable equivalent of Windows
  `WDA_EXCLUDEFROMCAPTURE`. Recording chrome exclusion is not guaranteed;
  frozen annotation and region picker images themselves come from the captured
  base frame, so their editing windows are not baked into those images.
- Live Wayland compositor/PipeWire behavior is **not** verified by the automated
  tests. X11 is exercised on Xvfb with synthetic XTEST input; the Wayland
  GlobalShortcuts protocol is exercised against a strict mock D-Bus portal.

The socket is `$XDG_RUNTIME_DIR/contextclip-control.sock`, or the absolute
path in `CONTEXTCLIP_CONTROL_SOCKET`. Its existing parent must be owned by
the effective user with mode `0700` and must have trusted, non-symlink
ancestors. The socket itself is mode `0600`. No shared `/tmp` socket is
used. If no secure directory is available, startup fails. An occupied path
is never removed at startup. After a crash, verify the old app has stopped
before manually removing a leftover socket. Each request and reply has a
five-second I/O deadline separate from the backend's decision. Control workers
preserve the existing one-app-request-at-a-time refusal and normal socket
cleanup on Quit.

With no `DISPLAY` or `WAYLAND_DISPLAY`, the original headless control host is
retained for service environments: recording, annotated capture, and retention
requests are refused without opening or changing the library. This fallback
does not replace or emulate the GTK desktop app.

The Linux library path is `CONTEXTCLIP_LIBRARY` when set, otherwise
`$XDG_DATA_HOME/contextclip/recordings` (default
`$HOME/.local/share/contextclip/recordings`). Configuration is read from
`$XDG_CONFIG_HOME/contextclip/config.toml` (default
`$HOME/.config/contextclip/config.toml`), and the setup store is the adjacent
`setup.json`.

## AI control channel (MCP)

On Windows, the app serves `\\.\pipe\contextclip-control` for `contextclip-mcp`
(wire format: `crates/recorder-mcp/README.md`, "App control channel"). The
protocol lives in `src/control.rs` (platform-free, tested with a fake
decider); the pipe and dialogs in `src/win/control.rs`.

- **Single instance.** The app claims the pipe name at start-up
  (`FILE_FLAG_FIRST_PIPE_INSTANCE`). If another process already owns it, the
  new instance logs that and exits with code 0 without serving anything.
- **Access.** The pipe's DACL is protected and grants only the current user
  (`D:P(A;;GA;;;<your SID>)`), and remote clients are rejected
  (`PIPE_REJECT_REMOTE_CLIENTS`).
- **Requests.** One JSON line per connection, at most 64 KiB; the app answers
  one line `{"id", "approved", "error"?}` and disconnects. A malformed, invalid
  or oversized request gets `approved: false` with an `error` and never shows a
  dialog. The pipe carries decisions and control results, never recording content.
- **Media access.** Any connected local MCP client can read saved recordings
  without confirmation. Only connect clients you trust with your recordings and
  capture sources. The app still validates and acknowledges the old
  `authorize_share` request for compatibility, but does not open a dialog or
  return media; current clients do not need to send that request.
- **`request_recording` with `"mode": "setup"`** opens the hardware-accelerated
  Discord-style Capture setup picker directly, with no separate permission
  dialog. Three top tabs (**Screens**, **Applications**, **Audio**) switch the
  main grid between live-preview display cards, live-preview application window
  cards (with app icons, titles, and process names), and audio-only mode cards.
  The bottom row has icon toggles for **Microphone**, **System audio** (Screens)
  or **Application audio** (Applications), **Camera**, and **Save transcript**.
  Hover or Tab to an icon to see its name and current state; press Space to toggle it.
  Everything is on by default except **Camera**; **Start Recording** remembers
  the choice. Switching tabs preserves their in-dialog settings. On the Audio tab,
  choose **Microphone**, **Microphone + System**, or **System Audio**; only the
  transcript toggle applies. Cancel, Esc, the close button, and timeout do not
  start capture or save the choice. **Start Recording** or double-clicking a
  source starts capture using the configured `[video]` settings, with no extra cap.
  Visible display and window cards show local previews when Windows permits it;
  previews are never saved or shared. With **Camera** on, the selected video
  preview shows the PiP at its recording position, or a placeholder while the
  camera starts, ends or is unavailable. Setup opens the camera only while that
  PiP lands on the selected source and stops it on exit without blocking. The
  recording camera waits up to 10 s for setup to release that same device, then
  gets its full 5 s to start; a longer release reports the camera as still in
  use. **Save transcript** runs local Whisper
  after Stop. When off, recording and audio are still saved, no
  `transcript.json` is written, and processing reports `transcript_off`.
  If the MP4 encoder drops audio, the Stop notice reports the missing duration;
  the separate WAV files keep that audio.
- **`request_recording` with `"mode": "selected"` (also the default)** starts
  recording the selected source without confirmation. The modes `audio_mic`,
  `audio_mic_and_system`, and `audio_system` start the corresponding audio-only
  capture without a picker. The reply is `approved: true` only if capture
  actually starts. No selected source in selected mode, or an active recording,
  still causes a refusal with an `error`. Recording indicators and local stop
  controls stay available.
- **Annotated capture.** `request_annotated_capture` starts a screenshot or a
  silent video on the selected display or window without confirmation. Drawing
  and finishing still require the session ID returned by the start request.
- **Timeout.** Manual capture setup and prune confirmation still time out.
- **One app request at a time.** While an app request is in progress, another
  capture or prune request is **declined, not queued**: `approved: false`,
  `error: "another confirmation is already open in the app"`. The legacy
  share acknowledgement does not need the app dispatcher.
- Request text length limits remain in force; invalid arguments are refused,
  not truncated.

Known limits: a client that connects and never sends a newline keeps one
idle connection thread; named pipes are machine-global, so if another
user's session already owns the name this app exits as "already running".

## Config (`%APPDATA%\contextclip\config.toml`)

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

The old `[mcp]` key `unattended_annotated_capture` is ignored, including
when set to `false`. Other preferences in `config.toml` still apply.

### Retention

Retention is off unless you add a positive whole number of days to
`config.toml` and restart the recorder:

```toml
[library]
retention_days = 30
```

This does not delete anything on startup or on a schedule. With the app
running, `/rec prune` in Pi asks the app to preview packages in its own
library that were finalized more than that many 24-hour days ago. The app
refuses during capture (including pause) or while any transcription or
recording cleanup is still running. Packages with screenshots, reviews,
unrecognized files, or unsafe links are not eligible.

The desktop confirmation lists every candidate by recording ID (its package
folder). **Delete permanently** applies only that preview; changed packages
are skipped. **Cancel** is the default, and closing or ignoring the dialog
for up to two minutes leaves files unchanged. If more than eight packages
qualify, nothing is deleted: increase the retention days and restart the app
to preview a smaller set. A reported deletion failure can mean some files
within that package were removed; inspect the app's library before retrying.

The current-user, local-only control pipe accepts only `id` and
`type: "request_prune"` for this request. The app owns the root and retention
policy and requires its own local confirmation. It returns counts, not
candidate names, IDs, or paths.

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
# Control pipe only (real pipes, fake auto-deny decider, no dialogs):
cargo test --manifest-path crates/recorder-app/Cargo.toml --test control_pipe -- --ignored
# Shows a self-closing message box for ~1 s (auto-decline watchdog):
cargo test --manifest-path crates/recorder-app/Cargo.toml --test control_dialog -- --ignored
# Shows native Capture setup for ~2 s using a synthetic source and no capture:
cargo test -p recorder-app --lib win::setup::tests::capture_setup_dialog_times_out_without_capture -- --ignored --exact
# Drives the picker with synthetic targets and checks the capture-option defaults:
cargo test -p recorder-app --lib win::setup::tests::native_setup_preview_is_checked_for_video_and_each_audio_only_choice -- --ignored --exact
```

Linux deterministic/native checks (fresh Xvfb and an isolated D-Bus session;
temporary XDG paths only):

```sh
cargo test -p recorder-app --test linux_desktop
xvfb-run -a -s "-screen 0 800x600x24" dbus-run-session -- \
  cargo test -p recorder-app --test linux_desktop -- --ignored --test-threads=1
xvfb-run -a -s "-screen 0 800x600x24" dbus-run-session -- \
  cargo test -p recorder-app --lib linux::shortcuts::tests:: -- --ignored --test-threads=1
```

The first native command creates GTK toolbars, status, canvas and picker
widgets. The second also drives real X11 grabs with synthetic XTEST chords and
checks the Wayland shortcut protocol against a strict mock portal. Neither uses
a real compositor, profile, recording, credential, or device.
