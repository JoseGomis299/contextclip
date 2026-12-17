# Recording format (Video Prompting)

Library root: `VIDEO_PROMPTING_LIBRARY`, default `%USERPROFILE%\Videos\VideoPrompting`. One folder per recording, named by its 32-hex id.

| File | Content |
|---|---|
| `metadata.json` | title, source (window or monitor), audio sources, state (`recording` or `finalized`), finalization (duration, encoder, frames written/dropped). Only `finalized` recordings are listed. |
| `video.mp4` | H.264 video, 30 fps, plus AAC tracks per audio source (microphone, application or system). |
| `narration.wav` | Microphone only; source of the transcript. |
| `transcript.json` | `{ language, segments: [{ start_ms, end_ms, source, text }] }`, local Whisper. May be absent while processing or if Whisper is not installed. `[BLANK_AUDIO]` segments carry no speech. |
| `screenshots/<n>.png` + `<n>.json` | Region the user selected; sidecar `{ number, media_time_ms, region { x, y, width, height } }` in source-frame pixels. |
| `reviews/<n>.json` | Append-only: `{ number, created_at_ms, summary, reviewer, key_moments: [{ at_ms, note }] }`. |

## Timeline semantics

- Media time excludes pauses: 12 s recorded, 10 s paused, 3 s more = `00:15`.
- A screenshot belongs to the frame shown when its selector opened, not when it was confirmed.
- Frozen canvas: the base image stays still while annotations (pen, arrows, eraser) evolve. Application/system audio is muted, the microphone keeps narrating. Returning to live clears the marks.
- Cursor trail: a fading line showing where the pointer moved.
- Application audio is the selected window's process tree; system audio appears only when the user enabled it for a monitor recording.
