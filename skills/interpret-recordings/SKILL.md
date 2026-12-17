---
name: interpret-recordings
description: "Trigger: Video Prompting recording, screen recording review, analyze my recording, video-prompting MCP, último video. Interpret recordings, transcripts, screenshots and frames."
license: Apache-2.0
metadata:
  author: "joseg"
  version: "1.0"
---

## Activation Contract

Use when a user asks you to look at, summarize, debug from, or search recordings made with Video Prompting, through its MCP tools (`list_recordings`, `get_transcript`, …) or its library folders.

## Hard Rules

- Metadata first: `get_latest_recording` or `get_recording` before any content call. "Latest" means the last finalized recording.
- Each content call (`get_transcript`, `get_screenshot`, `get_frames`, `get_video`) asks the user in the app. Request the smallest range that answers the question; never loop on a declined call.
- Timestamps are media time: paused intervals are removed. Never convert them to wall-clock time.
- Screenshots and canvas marks are deliberate user emphasis. Weigh them above incidental frames.
- Click ripples and bottom-center keystroke chips in frames show exact user actions (cyan ring = left click, orange = right click, violet = middle click; bottom pill = typed text, special keys, and cyan-bordered shortcut chords). Users can toggle this off anytime via toolbar or `Ctrl+Alt+K` (e.g. before passwords), so missing keychips do not mean no keys were pressed.
- Microphone segments are the user's narration and intent. Application/system segments are the recorded content.
- Do not claim to have seen anything you did not receive. Say which frames or ranges you inspected.
- Save a review only after real analysis, once, with `save_review`. Reading never creates a review.

## Decision Gates

| Need | Do |
|---|---|
| "What did I show/say?" | Transcript in pages (`next_from_ms`), then frames at the key cues |
| A visual bug or UI detail | Screenshots (exact region the user chose), then `get_frames` around their `media_time_ms` |
| Find an older recording | `search_recordings`, then `get_recording` |
| No transcript (status unavailable) | Frames spread over the recording; say narration was not transcribed |
| Client accepts video files | `get_video` link only when frames cannot answer |

## Execution Steps

1. Read metadata: duration, title/target, audio sources, screenshot list, transcript status, existing reviews.
2. Plan the cheapest evidence: transcript pages, screenshots, then up to 8 frames per call around cues.
3. Correlate by media time: narration ↔ frames ↔ screenshots ↔ on-frame click ripples and keystroke chips. A static image with growing marks is a frozen-canvas explanation.
4. Answer the user's question with timestamps (`mm:ss`) and the evidence used.
5. If you reviewed the recording, call `save_review` with a 1–3 sentence summary and `key_moments` (`at_ms` + note).

## Output Contract

Return the answer, the timestamps that support it, the evidence inspected (ranges, frame times, screenshot numbers), anything declined or unavailable, and whether a review was saved.

## References

- `references/recording-format.md`: folder layout, file fields and timeline semantics.
