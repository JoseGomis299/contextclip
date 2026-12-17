# recorder-mcp

`video-prompting-mcp` is a Model Context Protocol server over stdio for the local
Video Prompting recording library. An AI client can list and search recordings, read
their metadata, ask the user to share content, ask the user to start a recording,
and save a review.

Content (transcripts, events, screenshots, frames, the video and audio files, inline
audio clips) is disclosed **only after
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
  `to_ms > from_ms`. Nothing is clamped silently.
- Error texts never contain local paths or URIs. Library I/O errors, damaged files
  and control-channel failures get a generic message, and the details go to stderr.

Why hand-rolled: the server uses five methods and handles one request at a time. The
official Rust SDK (`rmcp`) needs Tokio for stdio. A loop over `serde_json` is about
150 lines with no async runtime, and the in-memory tests drive the real loop.

## Configuration

| Variable | Default |
| - | - |
| `VIDEO_PROMPTING_LIBRARY` | `%USERPROFILE%\Videos\VideoPrompting` (same as the app) |
| `VIDEO_PROMPTING_APP` | `video-prompting.exe` next to `video-prompting-mcp.exe` |

## Tools

| Tool | Approval | Returns |
| - | - | - |
| `list_recordings` | no | finalized recordings, newest first |
| `get_latest_recording` | no | the last *finalized* recording, or `null` |
| `get_recording(id)` | no | one recording's metadata |
| `search_recordings(query, limit?)` | no | hits: `recording_id`, `field` (`title`, `review_summary`, `key_moment`, `transcript`), `media_time_ms`. A `snippet` is included only for titles and reviews. |
| `get_transcript(id, from_ms?, to_ms?)` | yes | segments overlapping `[from_ms, to_ms)`, ordered by start time, about 16 KB per page (see paging below) |
| `get_screenshot(id, number)` | yes | an `image` block (base64 PNG) plus the media time and region |
| `get_frames(id, from_ms, to_ms, count?, format?)` | yes | 1–8 (default 4) frames at the centres of equal slices of the range, as PNG (default) or JPEG (`format: "jpeg"`, smaller on the test fixture; actual savings vary) `image` blocks, at most 1280 px wide |
| `get_video(id)` | yes | a `resource_link` to the `file:///…/video.mp4` URI, never base64 |
| `get_audio(id, track?, from_ms?, to_ms?, delivery?)` | yes | `delivery: "link"` (default): a `resource_link` to `narration.wav` or `system.wav`. `"inline"`: a caption plus an MCP `audio` block (`audio/wav`, 16 kHz mono 16-bit) of `[from_ms, to_ms)`, at most 60 s. `"auto"`: inline for Gemini CLI given a range of at most 60 s, otherwise the link (see inline audio below) |
| `start_recording(description)` | app confirmation | `{accepted}`; capture starts only if the user accepts in the app |
| `save_review(id, summary, key_moments?)` | no | appends one review (reviewer = client name) |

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
- `auto` inlines only when `clientInfo.name` (from `initialize` or the per-request
  `_meta` clientInfo) is `gemini-cli-mcp-client`, the name Gemini CLI sends
  (`packages/core/src/tools/mcp-client.ts`), which forwards MCP audio to the model.
  MCP has no capability flag for this, so every other client gets the link.
- `auto` is best effort. With no `from_ms`/`to_ms`, or a range longer than 60 s,
  it returns the link instead, with one extra caption sentence asking for a range
  of at most 60 s for inline audio. Explicit `inline` keeps the strict errors.
- Models that cannot listen to audio should keep using `get_transcript`.

Metadata includes `id`, `title`, `target`, `audio`, `created_at_ms`,
`finalized_at_ms`, `duration_ms`, `screenshots[{number, media_time_ms, region}]`,
`transcript` (`available` or `none`) and `review_count`. It has no file paths and no
transcript text.

Reading never creates a review. `save_review` is the only path to
`Library::append_review`. The reviewer is `clientInfo.name` from `initialize`, or
from the modern per-request `_meta` clientInfo.

## App control channel (for the desktop app)

The app serves a named pipe `\\.\pipe\video-prompting-control` (byte or message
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
confirmation and the app started capture.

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
    "video-prompting": {
      "command": "C:\\Program Files\\VideoPrompting\\video-prompting-mcp.exe",
      "env": { "VIDEO_PROMPTING_LIBRARY": "${USERPROFILE}\\Videos\\VideoPrompting" },
      "timeout": 300,
      "description": "Local screen recordings: list, search, share with approval, start recording, save reviews"
    }
  }
}
```

You can also add it from a shell:
`pi mcp add video-prompting -- "C:\Program Files\VideoPrompting\video-prompting-mcp.exe"`.
Then run `pi mcp list` to check the connection. Tools appear as
`mcp__video_prompting__<tool>`. Pi truncates text results over 20 KB, which is why
`get_transcript` pages.

## Tests

```sh
cargo test --manifest-path crates/recorder-mcp/Cargo.toml
# Real Media Foundation frame extraction:
VIDEO_PROMPTING_SAMPLE_MP4='C:\path\to\clip.mp4' \
  cargo test --manifest-path crates/recorder-mcp/Cargo.toml -- --ignored
# Synthetic 1080p30 frame-extraction benchmark (generate clip via recorder-capture):
RECORDER_BENCH_CLIP='C:\path\to\bench.mp4' \
  cargo test --release -p recorder-capture --lib writer::tests::write_synthetic_benchmark_clip -- --ignored --nocapture
RECORDER_BENCH_CLIP='C:\path\to\bench.mp4' \
  cargo test --release -p recorder-mcp --test frames benchmark_frame_extraction -- --ignored --nocapture
```
