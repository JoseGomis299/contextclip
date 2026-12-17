# Pi Extension for Video Prompting

Records audio or screen video with `video-prompting.exe` and stages the finished results directly into Pi's chat input **without auto-sending** (Codex-style dictation & attachment workflow).

## Features

- **`/rec`** (or **`Alt+R`**): opens a quick picker (`Audio only (microphone)`, `Audio only (microphone + system)`, `Audio only (system)`, `Screen / window`). Also accepts direct arguments: `/rec audio`, `/rec video`, `/rec audio+sys`, `/rec system`.
- **Local confirmation preserved:** sends `request_recording` over `\\.\pipe\video-prompting-control` (launching `video-prompting.exe` if needed), so capture never starts without your confirmation in the app.
- **Stage into chat without sending:** when you stop the recording, the extension waits briefly for Whisper's `transcript.json` (skippable with `/rec ready`), pastes your spoken transcript into Pi's editor (`pasteToEditor`) **without submitting**, and displays an attachment chip above the editor.
- **Automatic attachments on Enter:** when you press Enter, `pi.on("input")` appends the recording metadata, timestamped transcript, `events.json` click/keystroke timeline, and file paths (`video.mp4` / `narration.wav` / `system.wav`), and attaches any `screenshots/*.png` as native Pi `ImageContent[]`.
- **`/rec attach [id]`** stages the latest (or specific) finalized recording manually; **`/rec clear`** cancels watching or detaches a staged recording.

## Enable in Gentle Shell / Pi

Add the extension path to `%USERPROFILE%\.gentle-shell\agent\settings.json` (or `%USERPROFILE%\.pi\agent\settings.json`):

```json
{
  "extensions": [
    "C:\\Users\\joseg\\GitHub\\video-prompting\\extensions\\pi-video-prompting\\index.ts"
  ]
}
```

Or run once via CLI:

```sh
pi -e C:\Users\joseg\GitHub\video-prompting\extensions\pi-video-prompting\index.ts
```

## Tests

```sh
node --test extensions/pi-video-prompting/extension.test.ts
```
