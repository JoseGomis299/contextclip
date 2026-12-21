# ContextClip for OpenClaw

Native, zero-runtime-dependency OpenClaw plugin for recording with ContextClip and staging the result for your next prompt in the same session. It provides `/rec`; `/narrate` is intentionally not included.

## Commands

- `/rec` opens ContextClip capture setup.
- `/rec video` records the selected screen/window. Aliases and audio modes match the Pi extension: `/rec audio` (`mic`, `voice`), `/rec audio+sys` (`both`, `meeting`), and `/rec system` (`sys`).
- `/rec attach [id]` stages the latest finalized recording, or the specified 32-character recording ID.
- `/rec show` displays the staged metadata, transcript, events, and visual retrieval information without consuming it.
- `/rec clear` (or `/rec cancel`) detaches a recording and cancels a pending watch.
- `/rec ready` stops waiting for transcription/overview processing and stages available results.
- `/rec prune` asks the running desktop app to confirm retention pruning. OpenClaw never supplies deletion approval or scope.

## Staging flow

OpenClaw must authorize the command and supply the channel, account ID, sender ID, session key, and session ID. `show`, `clear`, and `ready` affect only that scope. Missing identity is not treated as a shared default. The plugin discards matching stages and waits at session end, and all in-memory state when the gateway stops.

A finished recording is staged without sending a prompt. Only the next matching user-triggered `before_prompt_build` with host provenance `external_user` consumes it. Automated turns, inter-session deliveries, different senders or sessions, and turns lacking the required host fields receive nothing. Some OpenClaw versions, channels, or harnesses omit these fields; on those paths the plugin does not inject recording data.

The hook returns only `prependContext`: a `<contextclip-recording>` block with the recording ID, the `interpret-recordings` skill instruction, a timestamped transcript, and an event timeline. No visual bytes are attached. For visual evidence, enable the ContextClip MCP server and allow its read tools: `get_overview(id, page?)` retrieves a JPEG overview page and `get_screenshot(id, number)` retrieves a saved PNG. Use the recording ID and screenshot numbers in the block.

The desktop recording-start reply identifies the request, not the recording. The plugin binds automatic staging to the newly active ID in the desktop app's local status file at approval and never substitutes another finalized recording. If that ID cannot be observed, use `/rec attach <id>` after the recording finishes. Use `/rec ready` to stage partial results during processing. `/rec clear` does not stop the desktop recorder or delete a recording.

This isolates plugin staging, not the desktop library, MCP tools, or OpenClaw transcripts and replies. Only expose the plugin and ContextClip MCP to trusted users, and use private conversations with separate OpenClaw sessions for sensitive recordings. The status handoff assumes a trusted local app/library and that another local client does not replace the active recording between the approval and status read. The current IPC protocol does not return a request-bound recording ID.

## Setup

Install ContextClip and its `interpret-recordings` skill, then install or copy this directory as an OpenClaw plugin. For a local checkout, add its absolute path to OpenClaw's plugin load paths and enable `contextclip`, for example in `openclaw.json`:

```json
{
  "plugins": {
    "load": {
      "paths": ["C:\\path\\to\\contextclip\\extensions\\openclaw-contextclip"]
    },
    "entries": {
      "contextclip": {
        "enabled": true,
        "hooks": {
          "allowConversationAccess": true,
          "allowPromptModification": true
        }
      }
    }
  }
}
```

On OpenClaw versions that gate conversation hooks, grant the permissions above under `plugins.entries.contextclip.hooks` (not under the plugin's `config`). OpenClaw still controls which channels and senders can run commands and which tools the agent can use.

On Windows the plugin connects to `\\.\pipe\contextclip-control` and locates `contextclip.exe`. On Linux/POSIX, use an absolute `CONTEXTCLIP_CONTROL_SOCKET` path or `$XDG_RUNTIME_DIR/contextclip-control.sock`. If neither is configured, the control socket is unavailable; there is no shared `/tmp` fallback. The plugin locates the `contextclip` executable, and `CONTEXTCLIP_APP` overrides executable discovery.

The library is selected with `CONTEXTCLIP_LIBRARY`. Otherwise Windows uses `%USERPROFILE%\\Videos\\ContextClip` (including the existing legacy `VideoPrompting` fallback), while Linux uses `$XDG_DATA_HOME/contextclip/recordings` when set or `$HOME/.local/share/contextclip/recordings`.

## Tests

```sh
node --test extensions/openclaw-contextclip/extension.test.ts
```

Release packaging excludes `*.test.ts`, matching the existing ContextClip installer conventions.
