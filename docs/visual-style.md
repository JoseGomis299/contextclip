# Windows visual style

Use the Orca-inspired palette in [`theme.rs`](../crates/recorder-app/src/theme.rs) for first-party chrome. Graphite shells frame a cool charcoal work area and deeper preview wells. Use slightly raised graphite controls, quiet dividers, off-white text/icons and legible gray secondary text. Keep blue for the active selection and a lighter, separate keyboard-focus outline. Disabled controls recede; recording red, paused amber and resume green keep their meanings.

Use familiar silhouettes within the existing targets: crop corners, pencil, pointer with trail, keyboard, video camera and standard transport controls. The recording toolbar and drawing controls use icons with tooltips; brush size keeps its numeric label. Capture setup uses icon toggles with the same tooltips; keep descriptive labels on source cards, actions, status, and saved-screenshot confirmation.

| Surface | Treatment |
|---|---|
| Capture setup, its caption, source cards and preview wells | Shared palette for chrome; the option row uses accent icons and selected fill for on, muted icons and control fill for off. Source previews and app icons retain their own colors. The selected video preview scales the rounded camera PiP to the source image, with the camera warmup placeholder when no feed is available. Windows draws the caption controls. |
| Whisper prompt in Capture Setup | Use the same graphite controls and distinct selection and focus states. The model picker offers Tiny, Small, and Turbo (recommended and selected initially). During download, replace the picker with status and a clearly labeled **Cancel download** button. Escape, the window close button, and the Capture Setup timeout do not dismiss an active download. |
| Recording toolbar, drawing panel, color picker | Shared palette and consistent icons. Ink swatches, RGB tracks and marks show the actual pigments. |
| Saved-screenshot confirmation, post-Stop processing status | Shared palette; screenshot thumbnail content stays unchanged. |
| Camera PiP and warmup | Shared palette for the window frame and placeholder only; no tint on the camera feed. |
| Region selection / frozen image | Keep the neutral veil and high-contrast white selection frame over arbitrary source imagery; the image and selection geometry do not adopt the theme. |
| First-party control tooltips | Dark well, thin border, rounded corners and off-white text. Each popup is centered below its control, clamped horizontally to the monitor work area, and flips above only when it would not fit below. |
| Tray menus, tray icon tooltip and Windows approval/error dialogs | Windows-owned appearance. |
| Recorded video, camera imagery, brush marks, cursor trails, click and key visualizers | Media, not theme chrome; unchanged. |
