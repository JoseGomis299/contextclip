# Pi Extension for ContextClip

Records audio or screen video with `contextclip.exe` and stages the finished results directly into Pi's chat input **without auto-sending** (attachment workflow).

## Features

- **`/rec`** or **`Alt+R`**: opens setup in ContextClip, where you choose what to capture and start recording.
- **Direct modes:** use `/rec video` (`screen`), `/rec audio` (`mic`, `voice`), `/rec audio+sys` (`both`, `meeting`), or `/rec system` (`sys`) to request a mode without opening capture setup.
- **One Start action in setup:** sends `request_recording` over `\\.\pipe\contextclip-control` (launching `contextclip.exe` if needed). The source picker starts capture when you click **Start**, without a second confirmation.
- **Stage into chat without sending:** after Stop, Pi shows the app's current processing step (`⏳ ContextClip: <step> (/rec ready to skip)…`) and waits for transcription and overview grid extraction. If no app status describes the recording, Pi waits for `transcript.json` for up to 60 s when a microphone or loopback WAV was captured. Pi waits for grids only while `metadata.json` explicitly marks extraction as `pending`; older recordings without that field don't wait for grids. Use `/rec ready` to stage what is available immediately and report any missing transcript or video grids. For audio-only recordings, microphone speech is pasted into the editor **without submitting**. Video transcripts stay in the attachment and leave the draft unchanged. The attachment chip indicates when a transcript is present, even when nothing was pasted.
- **Automatic attachments on Enter:** the staged context points to the `interpret-recordings` skill and includes recording metadata, timestamped transcript, `events.json` click/keystroke timeline, and file paths (`video.mp4` / `narration.wav` / `system.wav`). Pi attaches up to six user screenshots and, for video, up to three JPEG overview grids in page order without re-encoding. The context lists grid time ranges and explains that tiles are labelled `mm:ss`. Use `get_overview(id, page)` for further pages and `get_frames` or `get_clip` for details; individual keyframes aren't attached. System and application speech stays in the source-labeled context, separate from the editable message. The video loopback WAV is used locally for transcription and isn't attached.
- **`/rec attach [id]`** stages the latest (or specific) finalized recording manually.
- **View the attachment:** run **`/rec show`** or press **Alt+W** to preview the recording context, transcript, screenshot count and paths, overview grid count and time ranges, events, and media paths. This opens a local preview; edits there are discarded and nothing is sent.
- **Detach the attachment:** **`/rec clear`** (alias **`/rec cancel`**) stops staging or detaches a staged recording. **Alt+X** detaches a staged recording too. Detaching does not close desktop setup or stop an active recording.
- **Fullscreen Pi:** click **View** or **✕** on the attachment widget. In regular mode, use the commands or shortcuts; the terminal handles mouse input itself.

### Optional retention: `/rec prune`

Set a positive `[library]` `retention_days` in the
[recorder config](../../crates/recorder-app/README.md#retention) and restart
ContextClip. With the app running, enter `/rec prune` without arguments.
Pi does not start the app for this command and will not request it while
waiting for a recording or holding a staged attachment. Finish the recording
and send or detach the attachment first.

The app previews eligible finalized packages in its own library and lists
their exact recording IDs. Nothing is deleted unless you choose **Delete
permanently** in that desktop dialog. **Cancel** is the default; closing or
ignoring the dialog leaves files unchanged. Pi reports the result without
receiving the list or authorizing deletion. There is no automatic pruning.

### Status file

The app writes `<library_root>/.status/current.json` atomically: `{"version":1,"recording_id":"<32 hex>"|null,"state":"idle"|"recording"|"processing"|"done"|"failed","step":string|null,"updated_unix_ms":number}`. Pi polls it every 250 ms (no `fs.watch`) only while a `/rec` recording is pending, and follows only a recording that was not already finalized when `/rec` started. Missing, partial, or corrupt files and any `version` other than `1` are ignored; control characters in `step` are replaced before display. Legacy `live_text` fields are ignored. The library root is `CONTEXTCLIP_LIBRARY` or `%USERPROFILE%\Videos\ContextClip`. When the override is unset and that folder is absent, `/rec` and `/rec attach` use the existing `%USERPROFILE%\Videos\VideoPrompting` library, just like the recorder. No recordings are moved.

## MCP access

The local ContextClip MCP server lets connected clients read recordings and request captures. The app does not prompt before capture starts; the MCP tool descriptions and skill require the agent to confirm screen or audio capture with you in the conversation first. Connect only clients you trust. This does not change how Pi stages attachments or the separate desktop confirmation for `/rec prune`.

## Enable in Gentle Shell / Pi

Add the extension path to `%USERPROFILE%\.gentle-shell\agent\settings.json` (or `%USERPROFILE%\.pi\agent\settings.json`):

```json
{
  "extensions": [
    "C:\\Users\\joseg\\GitHub\\contextclip\\extensions\\pi-contextclip\\index.ts"
  ]
}
```

Or run once via CLI:

```sh
pi -e C:\Users\joseg\GitHub\contextclip\extensions\pi-contextclip\index.ts
```

## Tests

```sh
node --test extensions/pi-contextclip/extension.test.ts
```
