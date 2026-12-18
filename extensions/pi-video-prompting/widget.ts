import type { ExtensionContext } from "@earendil-works/pi-coding-agent";
import { widgetLinesFor, type StagedRecording } from "./staging.ts";

const WIDGET_KEY = "video-prompting";
const ACTIONS_KEY = "video-prompting-actions";

export function setAttachmentWidget(
	ctx: ExtensionContext,
	staged: StagedRecording,
	actions: { detach: () => void; view: () => void },
) {
	// Pi wraps the plain summary at the terminal width. Only the fixed-width
	// action row needs a mouse-aware component.
	ctx.ui.setWidget(WIDGET_KEY, widgetLinesFor(staged), { placement: "aboveEditor" });
	if (ctx.mode !== "tui") return;

	try {
		ctx.ui.setWidget(ACTIONS_KEY, (_tui, theme) => {
			// Each character in this fixed row takes one terminal cell.
			const row = " [✕] Alt+X   [View] Alt+W";
			const buttons = [
				{ label: "[✕]", run: actions.detach },
				{ label: "[View]", run: actions.view },
			].map(({ label, run }) => {
				const start = row.indexOf(label);
				return { start, end: start + label.length, run };
			});
			return {
				render: (width) => [theme.fg("accent", row.slice(0, width))],
				invalidate() {},
				handleMouse(event) {
					if (event.type !== "click" || event.button !== "left" || event.y !== 0) return;
					const button = buttons.find(({ start, end }) => event.width >= end && event.x >= start && event.x < end);
					if (!button) return;
					button.run();
					return { handled: true };
				},
			};
		}, { placement: "aboveEditor" });
	} catch {
		// Hosts that only support plain widget lines still show the command hints.
	}
}

export function clearAttachmentWidget(ctx: ExtensionContext) {
	ctx.ui.setWidget(WIDGET_KEY, undefined);
	if (ctx.mode === "tui") ctx.ui.setWidget(ACTIONS_KEY, undefined);
}
