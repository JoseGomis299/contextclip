# recorder-mcp

`video-prompting-mcp` is a Model Context Protocol server over stdio for the local
Video Prompting recording library. An AI client can list and search recordings, read
their metadata, ask the user to share content, ask the user to start a recording,
and save a review.

Content (transcripts, screenshots, frames, the video file) is disclosed **only after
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
- Tool failures, such as a bad id, a declined approval, or an unreachable app, are
  results with `isError: true` and a text explanation.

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
| `get_transcript(id, from_ms?, to_ms?)` | yes | segments overlapping `[from_ms, to_ms)`, capped at about 16 KB. If `truncated`, call again with `from_ms = next_from_ms`. |
| `get_screenshot(id, number)` | yes | an `image` block (base64 PNG) plus the media time and region |
| `get_frames(id, from_ms, to_ms, count?)` | yes | 1–8 (default 4) frames at the centres of equal slices of the range, as PNG `image` blocks, at most 1280 px wide |
| `get_video(id)` | yes | a `resource_link` to the `file:///…/video.mp4` URI, never base64 |
| `start_recording(description)` | app confirmation | `{accepted}`; capture starts only if the user accepts in the app |
| `save_review(id, summary, key_moments?)` | no | appends one review (reviewer = client name) |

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

`content` is one of `transcript`, `screenshot`, `frames` or `video`. Show `detail` in
the confirmation.

Response:

```json
{"id": "4242-1", "approved": true}
{"id": "4242-2", "approved": false, "error": "optional reason"}
```

Fail-closed rules: the server treats the answer as a refusal and discloses nothing
when:

- the response has an `error`;
- the response `id` does not match the request;
- the line is malformed;
- the pipe cannot be reached.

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
```
