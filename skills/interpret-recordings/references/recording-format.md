# Recording format (Video Prompting)

Library root: `VIDEO_PROMPTING_LIBRARY`, default `%USERPROFILE%\Videos\VideoPrompting`. One folder per recording, named by its 32-hex id.

| File | Content |
|---|---|
| `metadata.json` | Title, source, audio sources, state (`recording` or `finalized`), finalization (duration, encoder, frames written/dropped), and `keyframes: { status, count, pages }`. Only `finalized` recordings are listed. |
| `video.mp4` | H.264 video, 30 fps, plus AAC tracks per audio source (microphone, application or system). Absent in audio-only recordings (`media: "audio"`). |
| `narration.wav` | Microphone only (pause-excluded media time); source of the Whisper transcript. |
| `system.wav` | System loopback audio written in audio-only mode when system audio is selected. |
| `transcript.json` | `{ language, segments: [{ start_ms, end_ms, source, text }] }`, local Whisper. May be absent while processing or if Whisper is not installed. `[BLANK_AUDIO]` segments carry no speech. |
| `events.json` | `{ events: [...] }` on pause-excluded media time. Each event is `{ at_ms, type: "click", button, x, y }` or `{ at_ms, type: "key", label, is_chord }`. Recorded only while the input overlay (`Ctrl+Alt+K`) is enabled; absent when off or no input occurred. |
| `screenshots/<n>.png` + `<n>.json` | Region the user selected; sidecar `{ number, media_time_ms, region: { x, y, width, height } }` in source-frame pixels. |
| `keyframes/<n>.jpg` + `keyframes/index.json` | Video only; JPEG keyframes up to 768 px wide. Index `{ version: 1, frames: [{ number, media_time_ms, reasons, file, width, height }], dropped_near_duplicates }`. Reasons: `click`, `shortcut`, `narration`, `screenshot`, `canvas`, `scene`, `gap`. Paths are relative to the recording folder. |
| `overview/<page>.jpg` + `overview/index.json` | Video only; chronological 4×4 JPEG grids with up to 16 keyframes per page, each labelled `mm:ss`. Index `{ version: 1, pages: [{ page, file, keyframes, from_ms, to_ms }] }`; `keyframes` lists frame numbers and `file` is relative to the recording folder. |
| `reviews/<n>.json` | Append-only: `{ number, created_at_ms, summary, reviewer, key_moments: [{ at_ms, note }] }`. |

`metadata.json`'s `keyframes` field reports `status` (`pending`, `ready`, `failed`, or `skipped`), frame `count` and overview `pages`. A failed extraction may include `error`; `skipped` means audio-only. If the field is absent in an older recording, availability is unknown. After Stop, `status.json`'s `step` reflects extraction alongside transcription.

## Timeline semantics

- Media time excludes pauses: 12 s recorded, 10 s paused, 3 s more = `00:15`.
- A screenshot belongs to the frame shown when its selector opened, not when it was confirmed.
- Frozen canvas: the base image stays still while annotations (pen, arrows, eraser) evolve. Application/system audio is muted, the microphone keeps narrating. Returning to live clears the marks.
- Cursor trail: a fading line showing where the pointer moved.
- Click ripples: expanding concentric rings at the click point (~550 ms lifetime) — cyan/blue = left click, orange/amber = right click, violet = middle click. Clicks on the recording toolbar are ignored.
- Keystroke HUD: dark translucent pill chips centered near the bottom of the frame (~1.8 s lifetime) showing all pressed keys — consecutive typed text grouped in a chip, named special keys (`Enter`, `Esc`, `Tab`, `Bksp`, etc.), and shortcut chords (`Ctrl+S`, `Alt+Tab`, etc.) outlined in cyan. Enabled by default during recording and toggleable via toolbar button or `Ctrl+Alt+K` (e.g. to hide passwords). `events.json` records key labels while the overlay is enabled.
- Floating recording toolbar: starts docked at the top edge, can be dragged by its handle and docked to any of the four screen edges, and is excluded from capture (`WDA_EXCLUDEFROMCAPTURE`) so it never appears in `video.mp4`.
- In video recordings, application audio is the selected window's process tree; system audio is opt-in for monitor recordings.
