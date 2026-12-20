# recorder-mcp

`contextclip-mcp` is a Model Context Protocol server over stdio for the local
ContextClip recording library. An AI client can list and search recordings, read
their metadata, ask the user to share content or start a capture, add marks during
an approved annotated capture, and save a review.

Content (transcripts, events, screenshots, overview grids, frames, video clips,
the video and audio files, inline audio clips) is disclosed **only after
the user approves that one call in the desktop app**. The server never starts
capture itself.

## Protocol

- Transport: stdio, one JSON-RPC 2.0 message per line, no embedded newlines.
  stdout carries only MCP messages; logs go to stderr.
- Dual-era:
  - Legacy clients (`2025-11-25`, `2025-06-18`, `2025-03-26`, `2024-11-05`) use
    `initialize`. A supported `protocolVersion` is echoed back; any other value
    gets `2025-11-25`.
  - Modern clients (`2026-07-28`) send `_meta["io.modelcontextprotocol/protocolVersion"]`
    on every request and may call `server/discover`. An unsupported version gets
    error `-32022` with `data.supported` and `data.requested`.
- Methods: `initialize`, `server/discover`, `ping`, `tools/list`, `tools/call`.
  Notifications get no reply. An unknown tool returns error `-32602`, and an unknown
  method returns `-32601`.
- Envelope checks: a message whose `jsonrpc` is not `"2.0"` is never dispatched.
  It gets error `-32600` and has no effect. A line longer than 1 MiB
  (`MAX_LINE_BYTES` = 1,048,576 bytes) is discarded without being buffered. It gets
  `-32600` with a `null` id, and the server keeps reading the next line.
- Tool failures are results with `isError: true` and a text explanation. They
  include a bad id, an undeclared argument (every `inputSchema` has
  `additionalProperties: false`), an out-of-range value, a declined approval and an
  unreachable app.
- Arguments are validated before the app is asked. A recording id, range, `count`
  or screenshot number that is invalid never produces an approval prompt. Ranges must
  lie within the recording: `from_ms` before the end, `to_ms` not after it, and
  `to_ms > from_ms`. Nothing is clamped silently. Frame requests accept 1–32 frames
  (1–8 with PNG or `detail: "high"`), and clips span at most 60,000 ms.
- Error texts never contain local paths or URIs. Library I/O errors, damaged files
  and control-channel failures get a generic message, and the details go to stderr.

Why hand-rolled: the server uses five methods and handles one request at a time. The
official Rust SDK (`rmcp`) needs Tokio for stdio. A loop over `serde_json` is about
150 lines with no async runtime, and the in-memory tests drive the real loop.

## Configuration

| Variable | Default |
| - | - |
| `CONTEXTCLIP_LIBRARY` | `%USERPROFILE%\Videos\ContextClip` (same as the app) |
| `CONTEXTCLIP_APP` | `contextclip.exe` next to `contextclip-mcp.exe` |

## Tools

| Tool | Approval | Returns |
| - | - | - |
| `list_recordings` | no | finalized recordings, newest first |
| `get_latest_recording` | no | the last *finalized* recording, or `null` |
| `get_recording(id)` | no | one recording's metadata |
| `search_recordings(query, limit?)` | no | hits: `recording_id`, `field` (`title`, `review_summary`, `key_moment`, `transcript`), `media_time_ms`. A `snippet` is included only for titles and reviews. |
| `get_transcript(id, from_ms?, to_ms?)` | yes | segments overlapping `[from_ms, to_ms)`, ordered by start time, about 16 KB per page (see paging below) |
| `get_screenshot(id, number)` | yes | an `image` block (base64 PNG) plus the media time and region |
| `get_overview(id, page?)` | yes | page 1 default: one JPEG overview grid of up to 16 timestamped key moments, as an `image` block, with `structuredContent` `{page, pages, from_ms, to_ms, keyframes[{number, media_time_ms, reasons}], dropped_near_duplicates}`. One approval per page; unavailable until keyframe extraction is ready |
| `get_frames(id, from_ms, to_ms, count?, format?, detail?)` | yes | up to 32 (default 4) frames at the centres of equal slices of the range, with near-duplicates dropped and reported as `dropped_near_duplicates`. Default JPEG (up to 768 px wide, also when `count > 8`). `detail: "high"` returns PNG up to 1280 px wide, at most 8 frames; explicit `format: "png"` also allows at most 8. Stored `keyframes/` are served directly when they cover the range |
| `get_clip(id, from_ms, to_ms)` | yes | an MP4 clip of `[from_ms, to_ms)` (video recordings only): starts at the preceding keyframe and lasts at most 60 s. Returned as an embedded `resource` block (`video/mp4`, base64) plus a caption with the disk path; `structuredContent` gives `path`, keyframe-aligned `from_ms`/`to_ms`, `duration_ms` and `bytes`. Remuxed without re-encoding |
| `get_video(id)` | yes | a `resource_link` to the `file:///…/video.mp4` URI, never base64 |
| `get_audio(id, track?, from_ms?, to_ms?, delivery?)` | yes | `delivery: "link"` (default) or `"auto"`: a `resource_link` to `narration.wav` or `system.wav` (the whole track). `"inline"`: a caption plus an MCP `audio` block (`audio/wav`, 16 kHz mono 16-bit) of `[from_ms, to_ms)`, at most 60 s (see inline audio below) |
| `start_recording(description)` | app confirmation | `{accepted}`; starts a regular recording only if the user accepts in the app |
| `start_annotated_capture(kind, description)` | app confirmation by default | `{session_id}` when the app starts a `screenshot` or `video` session |
| `add_capture_annotation(session_id, annotation)` | active approved session | `{}` after adding one mark to the held screenshot frame or live video |
| `finish_annotated_capture(session_id)` | active approved session | `{recording_id, screenshot_number: 1}` for a screenshot or `{recording_id}` for a video |
| `save_review(id, summary, key_moments?)` | no | appends one review (reviewer = client name) |

For an annotated capture, choose a display or window in the Windows app's
**Source** menu. The app asks for approval unless [unattended annotated capture](#unattended-annotated-capture) is enabled.
The description must be nonblank, at most 500 characters, and contain no control
characters. A screenshot holds one frame for annotation before saving a PNG.
A video starts without audio and includes marks added while it records. Marks
are part of the output, not drawn on the desktop.

Use the `session_id` issued by the app. It is a 32-character lowercase
hexadecimal capability, not a recording ID or client name. Treat it as private.
The session ends when it is finished, when the user stops the video or discards
an unfinished screenshot in the tray menu, or when the app quits. If the user
declines or the session is unavailable, the tool returns an error.

| Annotation | Shape | Constraints |
| - | - | - |
| Stroke | `{"kind":"stroke","points":[[0,0],[1000,1000]]}` | 2–128 points |
| Arrow | `{"kind":"arrow","from":[100,200],"to":[300,400]}` | endpoints must differ |
| Text | `{"kind":"text","at":[50,100],"text":"Checkout"}` | 1–120 characters, nonblank, one line, no control characters |

Points are pairs of integers from 0 to 1000, inclusive, relative to the captured
frame: `[0,0]` is the top-left, and `[1000,1000]` the bottom-right. They are never
desktop coordinates. Extra fields, file paths as arguments, and executable
or automation actions are not supported.

All three tools return metadata only, never an image, video, file path or
resource link. Use `get_screenshot(id, number)` or `get_video(id)` with the saved
`recording_id` (and `screenshot_number` for a screenshot); reading that media
requires its own approval in the app.

Transcript paging works as follows:

- When `next_from_ms` is set, call again with `from_ms = next_from_ms` and the same
  `to_ms`.
- The server remembers which segments that cursor already returned, including
  segments that share a start time or overlap the cursor. Each segment then
  appears exactly once across pages, and `next_from_ms` stays within the range.
- A single segment larger than a page is returned alone, with its text cut and
  marked (`"text_truncated": true`, ending in ` […text cut]`). Paging then moves
  on to the next segment.
- `truncated` is true when either of those things left something out.
- Cursors live only in the server process, which keeps the 32 most recent.
  - After a restart, a call with the old `from_ms` returns every segment that
    overlaps it, which can repeat segments.
  - A fresh call whose `from_ms` happens to equal a recent cursor skips the
    segments that cursor already returned.

Inline audio (`get_audio` with `delivery`):

- `link` is the default and returns exactly what earlier versions returned. A
  `from_ms`/`to_ms` range is validated and named in the caption; the link still
  covers the whole track.
- `inline` cuts `[from_ms, to_ms)` (default: the whole recording) from the WAV
  track, downmixes it to mono and resamples it to 16 kHz with the transcriber's
  own resampler (`recorder_transcribe::downmix_resample`). The clip has exactly
  `(to_ms - from_ms) * 16` samples; time past the end of the file is silence.
  Supported tracks are 16-bit PCM and 32-bit float WAV.
- A clip longer than 60,000 ms, a bad range, an unsupported WAV or an unknown
  `delivery` fails before the app is asked. The approval detail names the track,
  range and approximate size, for example
  `microphone audio clip of "Demo" from 00:01.000 to 00:03.000 (about 63 KB, inline 16 kHz mono WAV)`.
- `auto` is kept as an alias for `link` and always returns the whole-track link,
  even when a range of at most 60 s is supplied. Audio capability is never
  inferred from the client name or from `clientCapabilities`; the model requests
  `inline` explicitly when it can listen to audio.
- Models that cannot listen to audio should keep using `get_transcript`.

Metadata includes `id`, `title`, `target`, `audio`, `created_at_ms`,
`finalized_at_ms`, `duration_ms`, `screenshots[{number, media_time_ms, region}]`,
`transcript` (`available` or `none`) and `review_count`. It has no file paths and no
transcript text.

Reading never creates a review. `save_review` is the only path to
`Library::append_review`. The reviewer is `clientInfo.name` from `initialize`, or
from the modern per-request `_meta` clientInfo.

## Unattended annotated capture

On the Windows PC that runs the desktop app and MCP server, add this to
`%APPDATA%\contextclip\config.toml` and restart the app:

```toml
[mcp]
unattended_annotated_capture = true
```

This applies to every MCP client that can reach the app's local user-only pipe.
Enable it only if you trust the clients connected to that PC. The setting does
not open a network endpoint. A remote agent needs an existing connection to
the MCP server running on the Windows PC.

Only annotated capture skips confirmation. It uses the source selected in the
app, which starts on the primary display by default. The agent cannot pick a
source with these tools. Regular `start_recording` and media reads still require
their usual approvals. Set the value to `false` or remove it and restart the
app to restore the dialog.

Example: ask the agent, "Take a screenshot to document the checkout error" or
"Record a short video showing how to check out." You do not need to specify an
annotation or coordinates. The MCP instructions tell the agent to highlight the
important detail or add a short explanatory label before saving, unless you ask
for a clean capture.

The agent calls `start_annotated_capture`, uses the returned `session_id` with
`add_capture_annotation`, and ends with `finish_annotated_capture`. The app
saves the output on the Windows PC and returns the recording ID, not the file.

## App control channel (for the desktop app)

The app serves a named pipe `\\.\pipe\contextclip-control` (byte or message
mode). For each question the server:

1. Opens the pipe. If the pipe does not exist, it launches the app once and retries
   every 200 ms for up to 10 s. A busy pipe (`ERROR_PIPE_BUSY`) is also retried.
2. Writes one UTF-8 JSON object followed by `\n`.
3. Reads one line back and closes the pipe.

Requests:

```json
{"id": "4242-1", "type": "authorize_share", "client": "pi",
 "recording_id": "0123456789abcdef0123456789abcdef", "recording_title": "Checkout bug",
 "content": "transcript", "detail": "transcript of \"Checkout bug\" from 00:00.000 to the end"}
{"id": "4242-2", "type": "request_recording", "client": "pi",
 "description": "the checkout bug"}
```

`content` is one of `transcript`, `events`, `screenshot`, `frames`, `video` or `audio`.
Show `detail` in the confirmation.

Response:

```json
{"id": "4242-1", "approved": true}
{"id": "4242-2", "approved": false, "error": "optional reason"}
```

Fail-closed rules: the server treats the answer as a refusal and discloses nothing
when:

- the response has an `error` key, with any value, including `null`;
- the response `id` does not match the request;
- `approved` is not a boolean;
- the line is malformed or longer than 64 KiB;
- the pipe cannot be reached;
- no answer arrives within 130 s, which is longer than the app's 120 s
  auto-decline.

For `request_recording`, `approved: true` means the user accepted the local
confirmation and the app started capture. This legacy request does not accept annotations.

Annotated capture uses these requests on the same pipe:

```json
{"id":"4242-3","type":"request_annotated_capture","kind":"screenshot","description":"Highlight checkout","client":"pi"}
{"id":"4242-4","type":"add_capture_annotation","session_id":"1123456789abcdef0123456789abcdef","annotation":{"kind":"text","at":[50,100],"text":"Checkout"}}
{"id":"4242-5","type":"finish_annotated_capture","session_id":"1123456789abcdef0123456789abcdef"}
```

Each approved reply must contain the matching `id` and exactly the result object
for that operation. For the requests above:

```json
{"id":"4242-3","approved":true,"result":{"session_id":"1123456789abcdef0123456789abcdef"}}
{"id":"4242-4","approved":true,"result":{}}
{"id":"4242-5","approved":true,"result":{"recording_id":"0123456789abcdef0123456789abcdef","screenshot_number":1}}
```

For video, omit `screenshot_number` (do not send `null`). A refusal has
`approved: false` and no `result`. Extra fields in these replies or their result
objects are rejected; any `error` field still fails closed, including `error: null`.

The app should auto-decline a confirmation that the user leaves unanswered, for
example after 120 s, so the MCP call does not hang. The trait is
`recorder_mcp::AppControl`. `PipeControl` is the real client, and the tests use a
fake.

## Register in Pi / Gentle Shell

Pi reads user servers from `~/.pi/agent/mcp.json`. Project servers in
`.pi/mcp.json` are read only in trusted projects. `command` is a single
executable, not a shell string. Raise `timeout` (default 60 s) so there is time to
answer approvals:

```json
{
  "mcpServers": {
    "contextclip": {
      "command": "C:\\Program Files\\ContextClip\\contextclip-mcp.exe",
      "env": { "CONTEXTCLIP_LIBRARY": "${USERPROFILE}\\Videos\\ContextClip" },
      "timeout": 300,
      "description": "Local screen recordings: list, search, share with approval, start recording, save reviews"
    }
  }
}
```

You can also add it from a shell:
`pi mcp add contextclip -- "C:\Program Files\ContextClip\contextclip-mcp.exe"`.
Then run `pi mcp list` to check the connection. Tools appear as
`mcp__contextclip__<tool>`. Pi truncates text results over 20 KB, which is why
`get_transcript` pages.

## Tests

```sh
cargo test --manifest-path crates/recorder-mcp/Cargo.toml
# Real MP4 tests (Media Foundation frame extraction and clip remux/decode):
CONTEXTCLIP_SAMPLE_MP4='C:\path\to\clip.mp4' \
  cargo test --manifest-path crates/recorder-mcp/Cargo.toml -- --ignored
# Synthetic 1080p30 frame-extraction benchmark (generate clip via recorder-capture):
RECORDER_BENCH_CLIP='C:\path\to\bench.mp4' \
  cargo test --release -p recorder-capture --lib writer::tests::write_synthetic_benchmark_clip -- --ignored --nocapture
RECORDER_BENCH_CLIP='C:\path\to\bench.mp4' \
  cargo test --release -p recorder-mcp --test frames benchmark_frame_extraction -- --ignored --nocapture
```
