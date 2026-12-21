# ContextClip for OpenClaw

Native, zero-runtime-dependency OpenClaw plugin for recording with ContextClip and injecting the result into the next prompt. It provides `/rec`; `/narrate` is intentionally not included.

## Commands

- `/rec` opens ContextClip capture setup.
- `/rec video` records the selected screen/window. Aliases and audio modes match the Pi extension: `/rec audio` (`mic`, `voice`), `/rec audio+sys` (`both`, `meeting`), and `/rec system` (`sys`).
- `/rec attach [id]` stages the latest finalized recording, or the specified 32-character recording ID.
- `/rec show` displays the staged metadata, transcript, events, and attachment paths without consuming it.
- `/rec clear` (or `/rec cancel`) detaches a recording and cancels a pending watch.
- `/rec ready` stops waiting for transcription/overview processing and stages available results.
- `/rec prune` asks the running desktop app to confirm retention pruning. OpenClaw never supplies deletion approval or scope.

## Staging flow

A finished recording is staged without sending a prompt. The next `before_prompt_build` hook consumes it once and prepends a `<contextclip-recording>` block containing the `interpret-recordings` skill instruction, media paths, timestamped transcript, and input event timeline. Screenshot and overview-grid images are supplied as attachments where the OpenClaw hook supports them; their paths are also included as text metadata. A later prompt receives no recording unless another one is staged.

The plugin waits for ContextClip processing in the same way as the Pi extension. Use `/rec ready` to attach partial results immediately. `/rec clear` does not stop the desktop recorder or delete a recording.

## Setup

Install ContextClip and its `interpret-recordings` skill, then install or copy this directory as an OpenClaw plugin. For a local checkout, add its absolute path to OpenClaw's plugin load paths and enable `contextclip`, for example in `openclaw.json`:

```json
{
  "plugins": {
    "load": {
      "paths": ["C:\\path\\to\\contextclip\\extensions\\openclaw-contextclip"]
    },
    "entries": {
      "contextclip": { "enabled": true }
    }
  }
}
```

On Windows the plugin connects to `\\.\pipe\contextclip-control` and locates `contextclip.exe`. On Linux/POSIX it uses `CONTEXTCLIP_CONTROL_SOCKET`, then `$XDG_RUNTIME_DIR/contextclip-control.sock`, then `/tmp/contextclip-control.sock`, and locates the `contextclip` executable. `CONTEXTCLIP_APP` overrides executable discovery.

The library is selected with `CONTEXTCLIP_LIBRARY`. Otherwise Windows uses `%USERPROFILE%\\Videos\\ContextClip` (including the existing legacy `VideoPrompting` fallback), while Linux uses `$XDG_DATA_HOME/contextclip/recordings` when set or `$HOME/Videos/ContextClip`.

## Tests

```sh
node --test extensions/openclaw-contextclip/extension.test.ts
```

Release packaging excludes `*.test.ts`, matching the existing ContextClip installer conventions.
