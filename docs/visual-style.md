# Windows visual style

Use the Orca-inspired palette in [`theme.rs`](../crates/recorder-app/src/theme.rs) for first-party chrome. Graphite shells frame a cool charcoal work area and deeper preview wells. Use slightly raised graphite controls, quiet dividers, off-white text/icons and legible gray secondary text. Keep blue for the active selection and a lighter, separate keyboard-focus outline. Disabled controls recede; recording red, paused amber and resume green keep their meanings.

Use familiar silhouettes within the existing targets: crop corners, pencil, pointer with trail, keyboard, video camera and standard transport controls. The recording toolbar and drawing controls use icons with tooltips; brush size keeps its numeric label. Keep descriptive labels in setup, status, and saved-screenshot confirmation.

| Surface | Treatment |
|---|---|
| Capture setup, its caption, source cards and preview wells | Shared palette for chrome; source previews and app icons stay unchanged. Windows draws the caption controls. |
| Recording toolbar, drawing panel, color picker | Shared palette and consistent icons. Ink swatches, RGB tracks and marks show the actual pigments. |
| Saved-screenshot confirmation, processing/live transcript status | Shared palette; screenshot thumbnail content stays unchanged. |
| Camera PiP and warmup | Shared palette for the window frame and placeholder only; no tint on the camera feed. |
| Region selection / frozen image | Keep the neutral veil and high-contrast white selection frame over arbitrary source imagery; the image and selection geometry do not adopt the theme. |
| First-party control tooltips | Dark well, thin border, rounded corners and off-white text. Each popup is centered below its control, clamped horizontally to the monitor work area, and flips above only when it would not fit below. |
| Tray menus, tray icon tooltip and Windows approval/error dialogs | Windows-owned appearance. |
| Recorded video, camera imagery, brush marks, cursor trails, click and key visualizers | Media, not theme chrome; unchanged. |
