# Pi Extension for Video Prompting

Records audio or screen video with `video-prompting.exe` and stages the finished results directly into Pi's chat input **without auto-sending** (Codex-style dictation & attachment workflow).

## Features

- **`/rec`**, **`Alt+R`**, or the **Rec** button in fullscreen: opens setup in Video Prompting, where you choose what to capture and start recording. In regular terminal mode, `Rec  Alt+R` is a keyboard hint, not a button.
- **Direct modes are unchanged:** use `/rec video` (`screen`), `/rec audio` (`mic`, `voice`), `/rec audio+sys` (`both`, `meeting`), or `/rec system` (`sys`) to request that mode directly with the existing confirmation.
- **One Start action in setup:** sends `request_recording` over `\\.\pipe\video-prompting-control` (launching `video-prompting.exe` if needed). The source picker starts capture when you click **Start**, without a second confirmation.
- **Stage into chat without sending:** after the recording finalizes, if a microphone or loopback WAV was captured and the transcript isn't ready, Pi briefly shows **Waiting for Whisper transcript**. Use `/rec ready` to skip the wait and stage immediately. Only microphone speech is pasted into the editor, **without submitting**. The attachment chip indicates when a transcript is present, even when nothing was pasted.
- **Automatic attachments on Enter:** when you press Enter, `pi.on("input")` appends the recording metadata, timestamped transcript, `events.json` click/keystroke timeline, and file paths (`video.mp4` / `narration.wav` / `system.wav`), and attaches any `screenshots/*.png` as native Pi `ImageContent[]`. System and application speech stays in the source-labeled recording context, separate from your editable message. The video loopback WAV is used locally for transcription and isn't attached.
- **`/rec attach [id]`** stages the latest (or specific) finalized recording manually; **`/rec clear`** (alias **`/rec cancel`**) stops staging or detaches a staged recording. It does not close desktop setup or stop an active recording.

The inline Rec button uses Pi 1.6.0’s documented fullscreen component mouse dispatch (`docs/tui.md`, “Handle mouse input”) and the extension widget slot; it does not replace the editor or footer. Gentle Shell 5.4.0-1.6.0 bundles that Pi version.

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
