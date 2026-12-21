import type { LoadedRecording, TranscriptSegment } from "./library.ts";

export interface StagedRecording {
	recording: LoadedRecording;
}

const MAX_SCREENSHOTS_SHOWN = 6;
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

export function buildStagedRecording(recording: LoadedRecording): StagedRecording {
	return { recording };
}

export function widgetLinesFor(staged: StagedRecording): string[] {
	const rec = staged.recording;
	const parts: string[] = [formatClock(rec.metadata.duration_ms), rec.media];
	if (rec.transcript?.segments.some(hasTranscriptText)) parts.push("transcript");
	const shotCount = rec.screenshots.length;
	if (shotCount > 0) parts.push(`${shotCount} screenshot${shotCount === 1 ? "" : "s"}`);
	const eventCount = rec.events?.events.length ?? 0;
	if (eventCount > 0) parts.push(`${eventCount} events`);
	return [
		`📎 ContextClip staged: "${rec.metadata.title}" (${parts.join(" · ")}) [id: ${rec.id.slice(0, 8)}…]`,
		"   Your next prompt in this session: attach · /rec show: view · /rec clear: detach",
	];
}

export function attachmentText(staged: StagedRecording): string {
	const rec = staged.recording;
	const id = JSON.stringify(rec.id);
	const lines: string[] = [];
	lines.push(`<contextclip-recording id="${rec.id}" media="${rec.media}" title="${rec.metadata.title.replace(/"/g, "'")}" duration="${formatClock(rec.metadata.duration_ms)}">`);
	lines.push("Interpret this recording with the interpret-recordings skill.");
	lines.push("Visual evidence is not attached. Retrieve it when needed using authorized tools from the ContextClip MCP server.");
	if (rec.media === "video") {
		const status = rec.metadata.keyframes?.status;
		if (status) lines.push(`Overview extraction: ${status}.`);
		lines.push(`For available overview grids, use get_overview(id=${id}, page=1); use the returned page count to request further pages by number.`);
		lines.push("For details, use get_frames or get_clip with the same recording ID.");
	}
	lines.push(`target: ${rec.metadata.source}`);
	if (rec.screenshots.length > 0) {
		lines.push("Saved screenshots (request by recording ID and screenshot number):");
		for (const shot of rec.screenshots.slice(0, MAX_SCREENSHOTS_SHOWN)) {
			lines.push(`#${shot.number} @ ${formatClock(shot.media_time_ms)} (${shot.region.x},${shot.region.y} ${shot.region.width}x${shot.region.height}): get_screenshot(id=${id}, number=${shot.number})`);
		}
		if (rec.screenshots.length > MAX_SCREENSHOTS_SHOWN) {
			lines.push(`…(+${rec.screenshots.length - MAX_SCREENSHOTS_SHOWN} more screenshots)`);
		}
	}

	if (rec.transcript && rec.transcript.segments.length > 0) {
		const segmentLines = rec.transcript.segments.filter(hasTranscriptText).map((segment) =>
			`[${formatClock(segment.start_ms)} ${segment.source}] ${segment.text.trim()}`
		);
		if (segmentLines.length > 0) {
			let joined = segmentLines.join("\n");
			if (joined.length > MAX_TRANSCRIPT_CHARS) {
				joined = `${joined.slice(0, MAX_TRANSCRIPT_CHARS)}\n…(truncated; use get_transcript for full text)`;
			}
			lines.push("transcript:");
			lines.push(joined);
		}
	}
	if (rec.events && rec.events.events.length > 0) {
		const shown = rec.events.events.slice(0, MAX_EVENTS_SHOWN).map((event) => event.type === "click"
			? `[${formatClock(event.at_ms)}] click(${event.button ?? "left"} @ ${event.x ?? 0},${event.y ?? 0})`
			: `[${formatClock(event.at_ms)}] key(${event.label ?? ""})`);
		if (rec.events.events.length > MAX_EVENTS_SHOWN) {
			shown.push(`…(+${rec.events.events.length - MAX_EVENTS_SHOWN} more; use get_events)`);
		}
		lines.push(`input_events:\n${shown.join("\n")}`);
	}
	lines.push("</contextclip-recording>");
	return lines.join("\n");
}

export function stagedPreviewFor(staged: StagedRecording): string {
	return [
		attachmentText(staged),
		"",
		`Audio sources: ${staged.recording.metadata.audio?.join(", ") || "none"}`,
		`Saved screenshots: ${staged.recording.screenshots.length}`,
	].join("\n").replace(/[\u0000-\u0009\u000b-\u001f\u007f-\u009f]/g, " ");
}

/** Result consumed by OpenClaw's before_prompt_build hook. */
export function transformPromptWithStaged(staged: StagedRecording): { prependContext: string } {
	return { prependContext: attachmentText(staged) };
}
