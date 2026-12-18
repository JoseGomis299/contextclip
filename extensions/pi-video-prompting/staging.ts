import fs from "node:fs";
import { readOverview, type LoadedRecording, type OverviewPage, type TranscriptSegment } from "./library.ts";

export interface ImageAttachment {
	type: "image";
	data: string;
	mimeType: string;
}

export interface StagedRecording {
	recording: LoadedRecording;
	dictationText: string;
	images: ImageAttachment[];
	screenshotPaths: string[];
	overviewPages: OverviewPage[];
	overviewPageCount: number;
	invalidOverviewIndex?: boolean;
}

const MAX_ATTACHED_SCREENSHOTS = 6;
const MAX_ATTACHED_OVERVIEW_PAGES = 3;
const MAX_TRANSCRIPT_CHARS = 8_000;
const MAX_EVENTS_SHOWN = 60;

export function formatClock(ms: number | null | undefined): string {
	const totalMs = Math.max(0, Math.floor(ms ?? 0));
	const totalSecs = Math.floor(totalMs / 1000);
	const mins = Math.floor(totalSecs / 60);
	const secs = totalSecs % 60;
	return `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}`;
}

function hasTranscriptText(segment: TranscriptSegment): boolean {
	const text = segment.text.trim();
	return text.length > 0 && text !== "[BLANK_AUDIO]";
}

export function extractSpokenText(recording: LoadedRecording): string {
	const segments = recording.transcript?.segments ?? [];
	const parts = segments
		.filter((s) => s.source === "microphone" && hasTranscriptText(s))
		.map((s) => s.text.trim());
	return parts.join(" ").replace(/\s+/g, " ").trim();
}

export function buildStagedRecording(recording: LoadedRecording): StagedRecording {
	const images: ImageAttachment[] = [];
	const screenshotPaths: string[] = [];
	for (const shot of recording.screenshots.slice(0, MAX_ATTACHED_SCREENSHOTS)) {
		try {
			const bytes = fs.readFileSync(shot.imagePath);
			images.push({
				type: "image",
				data: bytes.toString("base64"),
				mimeType: "image/png",
			});
			screenshotPaths.push(shot.imagePath);
		} catch {
			// Skip unreadable screenshot file.
		}
	}
	const overview = readOverview(recording, MAX_ATTACHED_OVERVIEW_PAGES);
	for (const { bytes } of overview.grids) {
		images.push({ type: "image", data: bytes.toString("base64"), mimeType: "image/jpeg" });
	}
	return {
		recording,
		dictationText: extractSpokenText(recording),
		images,
		screenshotPaths,
		overviewPages: overview.grids.map(({ page }) => page),
		overviewPageCount: overview.pageCount,
		invalidOverviewIndex: overview.invalidIndex,
	};
}

/**
 * Text pasted directly into the Pi chat editor WITHOUT sending, matching
 * Codex-style voice dictation: spoken narration lands in the input box ready
 * to edit or extend before the user presses Enter.
 */
export function editorPrefillFor(staged: StagedRecording): string {
	return staged.dictationText;
}

/**
 * Compact attachment chip displayed above Pi's chat input while a recording is
 * staged and waiting for the user to press Enter (or `/rec clear`).
 */
export function widgetLinesFor(staged: StagedRecording): string[] {
	const rec = staged.recording;
	const parts: string[] = [formatClock(rec.metadata.duration_ms), rec.media];
	if (rec.transcript?.segments.some(hasTranscriptText)) parts.push("transcript");
	const shotCount = staged.screenshotPaths.length;
	if (shotCount > 0) parts.push(`${shotCount} screenshot${shotCount === 1 ? "" : "s"}`);
	const eventCount = rec.events?.events.length ?? 0;
	if (eventCount > 0) parts.push(`${eventCount} events`);

	return [
		`📎 Video Prompting staged: "${rec.metadata.title}" (${parts.join(" · ")}) [id: ${rec.id.slice(0, 8)}…]`,
		"   Enter: send · /rec show: view · /rec clear: detach",
	];
}

function overviewRanges(pages: OverviewPage[]): string {
	return pages.map((p) => `page ${p.page}: ${formatClock(p.from_ms)}–${formatClock(p.to_ms)}`).join("; ");
}

function attachmentText(staged: StagedRecording): string {
	const rec = staged.recording;
	const lines: string[] = [];
	lines.push(
		`<video-prompting-recording id="${rec.id}" media="${rec.media}" title="${rec.metadata.title.replace(/"/g, "'")}" duration="${formatClock(rec.metadata.duration_ms)}">`,
	);
	lines.push("Interpret this recording with the interpret-recordings skill.");
	lines.push(`target: ${rec.metadata.source}`);
	if (rec.videoPath) lines.push(`video: ${rec.videoPath}`);
	if (rec.narrationPath) lines.push(`narration_wav: ${rec.narrationPath}`);
	if (rec.systemAudioPath) lines.push(`system_wav: ${rec.systemAudioPath}`);

	if (rec.screenshots.length > 0) {
		const shotSummary = rec.screenshots
			.slice(0, MAX_ATTACHED_SCREENSHOTS)
			.map(
				(s) =>
					`#${s.number} @ ${formatClock(s.media_time_ms)} (${s.region.x},${s.region.y} ${s.region.width}x${s.region.height})`,
			)
			.join("; ");
		lines.push(`screenshots_attached_as_images: ${shotSummary}`);
	}

	const gridCount = staged.overviewPages.length;
	const gridStatus = rec.metadata.keyframes?.status;
	if (gridCount > 0) {
		lines.push(`Overview grids (tiles labelled mm:ss): ${overviewRanges(staged.overviewPages)}`);
		if (staged.overviewPageCount > gridCount) {
			lines.push(`Attached ${gridCount} of ${staged.overviewPageCount} indexed overview pages; request other pages with get_overview(id, page).`);
		}
		lines.push("For details, use get_frames or get_clip.");
	} else if (gridStatus === "failed" || gridStatus === "skipped") {
		lines.push(`Overview grids unavailable: extraction ${gridStatus}.`);
	} else if (staged.invalidOverviewIndex) {
		lines.push("Overview grids unavailable: invalid overview index.");
	} else if (gridStatus === "pending") {
		lines.push("Overview grids are still being generated.");
	} else if (gridStatus === "ready" || staged.overviewPageCount > 0) {
		lines.push("No overview grids could be attached.");
	}

	if (rec.transcript && rec.transcript.segments.length > 0) {
		const segLines = rec.transcript.segments
			.filter(hasTranscriptText)
			.map((s) => `[${formatClock(s.start_ms)} ${s.source}] ${s.text.trim()}`);
		if (segLines.length > 0) {
			let joined = segLines.join("\n");
			if (joined.length > MAX_TRANSCRIPT_CHARS) {
				joined = `${joined.slice(0, MAX_TRANSCRIPT_CHARS)}\n…(truncated; use get_transcript for full text)`;
			}
			lines.push("transcript:");
			lines.push(joined);
		}
	}

	if (rec.events && rec.events.events.length > 0) {
		const shown = rec.events.events.slice(0, MAX_EVENTS_SHOWN).map((ev) => {
			if (ev.type === "click") {
				return `[${formatClock(ev.at_ms)}] click(${ev.button ?? "left"} @ ${ev.x ?? 0},${ev.y ?? 0})`;
			}
			return `[${formatClock(ev.at_ms)}] key(${ev.label ?? ""})`;
		});
		if (rec.events.events.length > MAX_EVENTS_SHOWN) {
			shown.push(`…(+${rec.events.events.length - MAX_EVENTS_SHOWN} more; use get_events)`);
		}
		lines.push(`input_events:\n${shown.join("\n")}`);
	}

	lines.push("</video-prompting-recording>");
	return lines.join("\n");
}

export function stagedPreviewFor(staged: StagedRecording): string {
	const ranges = overviewRanges(staged.overviewPages);
	return [
		attachmentText(staged),
		"",
		`Audio sources: ${staged.recording.metadata.audio?.join(", ") || "none"}`,
		`Attached screenshots: ${staged.screenshotPaths.length}`,
		...staged.screenshotPaths,
		`Attached overview grids: ${staged.overviewPages.length}${ranges ? ` (${ranges})` : ""}`,
	].join("\n").replace(/[\u0000-\u0009\u000b-\u001f\u007f-\u009f]/g, " ");
}

/** Combines the user's prompt with the recording context and staged images on Enter. */
export function transformInputWithStaged(
	userText: string,
	existingImages: ImageAttachment[] | undefined,
	staged: StagedRecording,
): { text: string; images?: ImageAttachment[] } {
	const trimmed = userText.trim();
	const prefix = trimmed.length > 0 ? trimmed : "Review the attached Video Prompting recording.";
	const combinedText = `${prefix}\n\n${attachmentText(staged)}`;
	const mergedImages = [...(existingImages ?? []), ...staged.images];

	return {
		text: combinedText,
		images: mergedImages.length > 0 ? mergedImages : undefined,
	};
}
