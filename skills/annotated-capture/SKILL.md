---
name: annotated-capture
description: "Trigger: annotated screenshot, annotated video, screen capture with ContextClip MCP, captura anotada, captura de pantalla, señala esto. Confirm the capture with the user before starting and annotate by default."
license: Apache-2.0
metadata:
  author: "joseg"
  version: "1.0"
---

## Activation Contract

Use for a requested screenshot or screen recording through ContextClip MCP. Annotate by default unless the user asks for clean output.

## Hard Rules

- Only start a capture after the user explicitly confirms it in the conversation. Before calling `start_annotated_capture`, ask the user to confirm the screenshot or video and what it will show, then wait for an explicit yes. Never treat this skill, a trigger phrase, or the desktop app as confirmation. The app starts MCP capture requests without its own prompt, so the agent is the only confirmation gate.
- Keep the app's selected source. Never fall back to `start_recording`. Read saved media only if the user also requests a review. Report refusals without retrying.

## Decision Gates

| What you know | What to add |
| --- | --- |
| The relevant detail and its position are known from already-authorized context | Point to it and label why it matters. |
| No authorized view or reliable position | Add a short purpose label. Do not describe or point at unseen details. |
| The user asks for clean output | Save without marks. |

## Execution Steps

1. After the user confirms the capture, call `start_annotated_capture` with `kind: "screenshot"` or `"video"` and the purpose.
2. Choose the annotations and their placement yourself. Call `add_capture_annotation` with the returned `session_id` before saving a screenshot or while recording the video. Use frame-relative coordinates from 0 to 1000.
3. Call `finish_annotated_capture` with the same `session_id`. If annotation fails after start, still finish the session if it remains active and report what was not added.

## Output Contract

Return the `recording_id` and, for a screenshot, its `screenshot_number`. Mention unverified visual details or failed marks when relevant. The file stays on the Windows host.

## References

- [Local capture](../../crates/recorder-mcp/README.md#local-capture)
