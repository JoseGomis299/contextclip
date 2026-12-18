# Video Prompting

A Windows desktop screen, application, and audio recorder with live local Whisper transcription, on-screen overlays, and an MCP server for AI assistants.

## Language

**RecordingSession**:
The active lifecycle of a single capture, from target selection and per-run overrides through pause, freeze, overlays, finalization, and post-stop restoration.
_Avoid_: Controller, LibraryBackend, RecorderBackend, AfterStop

**StartPlan**:
The immutable per-run capture choices (source, audio tracks, video cap, camera overlay, live captions, and transcript saving) supplied when starting a recording.
_Avoid_: ConfirmedStart, SetupOptions + live_once + transcript_once

**TranscriptionCoordinator**:
The single owner of local Whisper engine leasing, live-caption audio tapping, off-UI worker shutdown, and post-stop final transcription.
_Avoid_: TranscriberSession, StoppedSession, PreviewSummary

**SetupSession**:
The interactive source-selection session where the user switches between Screens, Applications, and Audio, adjusts bottom-dock options, and confirms or cancels before a deadline.
_Avoid_: SetupUiState, Modal

**OverlayWorkspace**:
The coordinated set of on-screen recording overlays (toolbar, camera PiP, input HUD, cursor trail, annotation canvas, and region picker) together with their cross-overlay input suppression and dual-render rules.
_Avoid_: Shell overlays, App overlay fields

**Screenshot**:
A saved still image of a selected region at a specific point in a recording. The region picker preview is not a screenshot.
_Avoid_: Preview, frame
