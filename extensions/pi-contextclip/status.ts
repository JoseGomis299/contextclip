import fs from "node:fs";
import path from "node:path";
import { loadRecording, shouldWaitForTranscript, sleep, type LoadedRecording, type WaitOptions } from "./library.ts";

/** App lifecycle states published in `<library_root>/.status/current.json` (contract version 1). */
export type AppState = "idle" | "recording" | "processing" | "done" | "failed";

export interface AppStatus {
	recordingId: string | null;
	state: AppState;
	step: string | null;
}

const STATES: readonly AppState[] = ["idle", "recording", "processing", "done", "failed"];
const ID_RE = /^[0-9a-f]{32}$/;

export function statusFilePath(root: string): string {
	return path.join(root, ".status", "current.json");
}

function optionalText(value: unknown): string | null {
	return typeof value === "string" ? value : null;
}

/**
 * Reads the desktop app's status file. Returns `undefined` for a missing,
 * partial, corrupt, or unknown-version file so callers simply ignore it.
 */
export function readAppStatus(root: string): AppStatus | undefined {
	let raw: unknown;
	try {
		raw = JSON.parse(fs.readFileSync(statusFilePath(root), "utf8").replace(/^\uFEFF/, ""));
	} catch {
		return undefined;
	}
	if (!raw || typeof raw !== "object") return undefined;
	const data = raw as Record<string, unknown>;
	if (data.version !== 1 || !STATES.includes(data.state as AppState)) return undefined;
	const id = data.recording_id;
	if (id !== null && !(typeof id === "string" && ID_RE.test(id))) return undefined;
	return {
		recordingId: id,
		state: data.state as AppState,
		step: optionalText(data.step),
	};
}

/** Collapses whitespace and strips control characters so app text cannot break the TUI. */
export function displayText(value: string | null | undefined, maxChars: number): string | undefined {
	const text = (value ?? "").replace(/[\u0000-\u001f\u007f-\u009f]/g, " ").replace(/\s+/g, " ").trim();
	if (!text) return undefined;
	return text.length > maxChars ? `…${text.slice(-(maxChars - 1))}` : text;
}

export interface ProcessingWaitOptions extends WaitOptions {
	/** A detached watcher must not reload the package, unlike /rec ready. */
	detachSignal?: AbortSignal;
	onWait?: (status: AppStatus | "transcript" | "overview") => void;
}

/**
 * After finalization, follows the app status for `recording`: while it reports
 * `processing` there is no deadline. `done` or `failed` ends transcription
 * waiting but does not override explicit pending grid metadata. With no
 * matching status, the legacy transcript fallback still uses `safetyMs`.
 * An unreadable status after a processing report may be a transient atomic
 * replace; wait out the fallback deadline before treating it as absent.
 * Refreshes once on skip; detaching returns the original without another read.
 */
export async function waitForProcessing(
	root: string,
	recording: LoadedRecording,
	safetyMs: number,
	options: ProcessingWaitOptions = {},
): Promise<LoadedRecording> {
	const pollMs = options.pollMs ?? 250;
	let deadline = Date.now() + safetyMs;
	let sawProcessing = false;
	let appFinished = false;
	let latest = recording;
	const legacyTranscriptWait = shouldWaitForTranscript(recording, safetyMs);
	while (!options.signal?.aborted) {
		const status = readAppStatus(root);
		if (status?.recordingId === recording.id) {
			if (status.state === "done" || status.state === "failed") appFinished = true;
			if (status.state === "processing") {
				sawProcessing = true;
				appFinished = false;
				options.onWait?.(status);
				deadline = Date.now() + safetyMs;
				await sleep(pollMs, options.signal);
				continue;
			}
		}
		if (!status && sawProcessing && !appFinished && Date.now() < deadline) {
			await sleep(pollMs, options.signal);
			continue;
		}
		latest = loadRecording(root, recording.id) ?? latest;
		if (latest.metadata.keyframes?.status === "pending") {
			options.onWait?.("overview");
		} else if (!appFinished && (legacyTranscriptWait || sawProcessing) && !latest.transcript && Date.now() < deadline) {
			options.onWait?.("transcript");
		} else {
			return latest;
		}
		await sleep(pollMs, options.signal);
	}
	return options.detachSignal?.aborted ? recording : loadRecording(root, recording.id) ?? latest;
}
