# Pi Extension for Video Prompting

Records audio or screen video with `video-prompting.exe` and stages the finished results directly into Pi's chat input **without auto-sending** (Codex-style dictation & attachment workflow).

## Features

- **`/rec`**, **`Alt+R`**, or the **Rec** button in Gentle Shell: opens setup in Video Prompting, where you choose what to capture and start recording. Plain Pi shows no Rec button; in regular terminal mode Gentle Shell shows `Rec  Alt+R` as a keyboard hint, not a button.
- **Direct modes are unchanged:** use `/rec video` (`screen`), `/rec audio` (`mic`, `voice`), `/rec audio+sys` (`both`, `meeting`), or `/rec system` (`sys`) to request that mode directly with the existing confirmation.
- **One Start action in setup:** sends `request_recording` over `\\.\pipe\video-prompting-control` (launching `video-prompting.exe` if needed). The source picker starts capture when you click **Start**, without a second confirmation.
- **Live text while recording:** while a recording started from Pi runs, the provisional live transcript the app publishes is shown in a widget above the editor (`🎙 Live (provisional, not sent): …`, last 160 characters). It is never put in the editor or sent, and it disappears when recording stops, on `/rec clear`, or when the session ends.
- **Stage into chat without sending:** after Stop, Pi shows the app's current processing step (`⏳ Video Prompting: <step> (/rec ready to skip)…`) and stages the recording as soon as the app reports it done (or failed), with no fixed time cap. With an older app that publishes no status for the recording, Pi falls back to waiting for `transcript.json` (**Waiting for Whisper transcript**) for up to 60 s when a microphone or loopback WAV was captured. Use `/rec ready` to skip either wait and stage immediately. Only microphone speech is pasted into the editor, **without submitting**. The attachment chip indicates when a transcript is present, even when nothing was pasted.
- **Automatic attachments on Enter:** when you press Enter, `pi.on("input")` appends the recording metadata, timestamped transcript, `events.json` click/keystroke timeline, and file paths (`video.mp4` / `narration.wav` / `system.wav`), and attaches any `screenshots/*.png` as native Pi `ImageContent[]`. System and application speech stays in the source-labeled recording context, separate from your editable message. The video loopback WAV is used locally for transcription and isn't attached.
- **`/rec attach [id]`** stages the latest (or specific) finalized recording manually; **`/rec clear`** (alias **`/rec cancel`**) stops staging or detaches a staged recording. It does not close desktop setup or stop an active recording.

### Optional retention: `/rec prune`

Set a positive `[library]` `retention_days` in the
[recorder config](../../crates/recorder-app/README.md#retention) and restart
Video Prompting. With the app running, enter `/rec prune` without arguments.
Pi does not start the app for this command and will not request it while
waiting for a recording or holding a staged attachment. Finish the recording
and send or detach the attachment first.

The app previews eligible finalized packages in its own library and lists
their exact recording IDs. Nothing is deleted unless you choose **Delete
permanently** in that desktop dialog. **Cancel** is the default; closing or
ignoring the dialog leaves files unchanged. Pi reports the result without
receiving the list or authorizing deletion. There is no automatic pruning.

### Status file

The app writes `<library_root>/.status/current.json` atomically: `{"version":1,"recording_id":"<32 hex>"|null,"state":"idle"|"recording"|"processing"|"done"|"failed","step":string|null,"live_text":string|null,"updated_unix_ms":number}`. Pi polls it every 250 ms (no `fs.watch`) only while a `/rec` recording is pending, and follows only a recording that was not already finalized when `/rec` started. Missing, partial, or corrupt files and any `version` other than `1` are ignored; control characters in `step`/`live_text` are replaced before display. The library root is `VIDEO_PROMPTING_LIBRARY` or `%USERPROFILE%\Videos\VideoPrompting`.

The Rec button is registered only when Gentle Shell launches Pi (`PI_PROGRAM_STATUS_APP=gentle-shell`). It uses Pi 1.6.0’s documented fullscreen component mouse dispatch (`docs/tui.md`, “Handle mouse input”) and the extension widget slot; it does not replace the editor or footer. Gentle Shell 5.4.0-1.6.0 bundles that Pi version.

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
