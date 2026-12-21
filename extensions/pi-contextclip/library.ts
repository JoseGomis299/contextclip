import fs from "node:fs";
import path from "node:path";

export type RecordingMediaKind = "video" | "audio";

export interface RecordingMetadata {
	id: string;
	title: string;
	source: string;
	audio: string[];
	state: "recording" | "finalized";
	created_at_ms: number;
	finalized_at_ms?: number | null;
	duration_ms?: number | null;
	encoder?: string | null;
	frames_written?: number | null;
	frames_dropped?: number | null;
	keyframes?: { status: "pending" | "ready" | "failed" | "skipped" };
}

export interface TranscriptSegment {
	start_ms: number;
	end_ms: number;
	source: string;
	text: string;
}

export interface Transcript {
	language?: string | null;
	segments: TranscriptSegment[];
}

export interface InputEvent {
	at_ms: number;
	type: "click" | "key";
	button?: string;
	x?: number;
	y?: number;
	label?: string;
	is_chord?: boolean;
}

export interface InputLog {
	events: InputEvent[];
}

export interface ScreenshotInfo {
	number: number;
	media_time_ms: number;
	region: { x: number; y: number; width: number; height: number };
	imagePath: string;
}

export interface LoadedRecording {
	id: string;
	dir: string;
	metadata: RecordingMetadata;
	media: RecordingMediaKind;
	videoPath?: string;
	narrationPath?: string;
	systemAudioPath?: string;
	transcript?: Transcript;
	events?: InputLog;
	screenshots: ScreenshotInfo[];
}

const ID_RE = /^[0-9a-f]{32}$/;

export function resolveLibraryRoot(
	env: NodeJS.ProcessEnv = process.env,
	platform: NodeJS.Platform = process.platform,
): string {
	const configured = platform === "win32" ? env.CONTEXTCLIP_LIBRARY?.trim() : env.CONTEXTCLIP_LIBRARY;
	if (configured) return configured;
	if (platform === "win32") {
		const home = env.USERPROFILE || env.HOME || ".";
		const current = path.join(home, "Videos", "ContextClip");
		// Match the recorder's legacy::existing_library without merging libraries.
		if (env.CONTEXTCLIP_LIBRARY !== undefined || fs.existsSync(current)) return current;
		const legacy = path.join(home, "Videos", "VideoPrompting");
		return fs.existsSync(legacy) ? legacy : current;
	}
	const dataHome = env.XDG_DATA_HOME;
	const root = dataHome && path.posix.isAbsolute(dataHome) ? dataHome : path.join(env.HOME || ".", ".local", "share");
	return path.join(root, "contextclip", "recordings");
}

function readJson<T>(filePath: string): T | undefined {
	try {
		return JSON.parse(fs.readFileSync(filePath, "utf8")) as T;
	} catch {
		return undefined;
	}
}

export function listFinalizedIds(root: string): RecordingMetadata[] {
	let entries: fs.Dirent[];
	try {
		entries = fs.readdirSync(root, { withFileTypes: true });
	} catch {
		return [];
	}
	const finalized: RecordingMetadata[] = [];
	for (const entry of entries) {
		if (!entry.isDirectory() || !ID_RE.test(entry.name)) continue;
		const meta = readJson<RecordingMetadata>(path.join(root, entry.name, "metadata.json"));
		if (meta && meta.id === entry.name && meta.state === "finalized") {
			finalized.push(meta);
		}
	}
	finalized.sort((a, b) => (b.finalized_at_ms ?? 0) - (a.finalized_at_ms ?? 0));
	return finalized;
}

export function loadRecording(root: string, id: string): LoadedRecording | undefined {
	if (!ID_RE.test(id)) return undefined;
	const dir = path.join(root, id);
	const metadata = readJson<RecordingMetadata>(path.join(dir, "metadata.json"));
	if (!metadata || metadata.id !== id || metadata.state !== "finalized") return undefined;

	const videoCandidate = path.join(dir, "video.mp4");
	const hasVideo = fs.existsSync(videoCandidate);
	const isAudioOnly =
		!hasVideo &&
		(metadata.encoder === "audio-only (wav)" ||
			(typeof metadata.source === "string" && metadata.source.toLowerCase().startsWith("audio only")));
	const narrationCandidate = path.join(dir, "narration.wav");
	const systemCandidate = path.join(dir, "system.wav");

	const screenshots: ScreenshotInfo[] = [];
	const shotsDir = path.join(dir, "screenshots");
	try {
		const files = fs.readdirSync(shotsDir).filter((f) => /^\d+\.json$/.test(f));
		files.sort((a, b) => Number.parseInt(a, 10) - Number.parseInt(b, 10));
		for (const file of files) {
			const sidecar = readJson<{
				number: number;
				media_time_ms: number;
				region: { x: number; y: number; width: number; height: number };
			}>(path.join(shotsDir, file));
			const pngPath = path.join(shotsDir, file.replace(/\.json$/, ".png"));
			if (sidecar && fs.existsSync(pngPath)) {
				screenshots.push({ ...sidecar, imagePath: pngPath });
			}
		}
	} catch {
		// No screenshots directory yet.
	}

	return {
		id,
		dir,
		metadata,
		media: isAudioOnly ? "audio" : "video",
		videoPath: hasVideo ? videoCandidate : undefined,
		narrationPath: fs.existsSync(narrationCandidate) ? narrationCandidate : undefined,
		systemAudioPath: fs.existsSync(systemCandidate) ? systemCandidate : undefined,
		transcript: readJson<Transcript>(path.join(dir, "transcript.json")),
		events: readJson<InputLog>(path.join(dir, "events.json")),
		screenshots,
	};
}

export interface OverviewPage {
	page: number;
	file: string;
	from_ms: number;
	to_ms: number;
}

function isOverviewPage(value: unknown): value is OverviewPage {
	if (!value || typeof value !== "object") return false;
	const { page, file, from_ms, to_ms } = value as OverviewPage;
	return Number.isSafeInteger(page) && page > 0 && typeof file === "string" &&
		Number.isSafeInteger(from_ms) && from_ms >= 0 && Number.isSafeInteger(to_ms) && to_ms >= from_ms;
}

/** Overview artifacts must be regular files at their recorded paths, not redirects. */
function overviewFilePath(dir: string, file: string): string | undefined {
	try {
		const candidate = path.join(dir, file);
		const resolved = fs.realpathSync(candidate);
		if (path.relative(candidate, resolved) === "" && fs.statSync(resolved).isFile()) return resolved;
	} catch {
		// The file is missing or unreadable.
	}
	return undefined;
}

export function readOverview(recording: LoadedRecording, limit: number): {
	grids: { page: OverviewPage; bytes: Buffer }[];
	pageCount: number;
	invalidIndex?: boolean;
} {
	const grids: { page: OverviewPage; bytes: Buffer }[] = [];
	const empty = { grids, pageCount: 0 };
	const status = recording.metadata.keyframes?.status;
	if (recording.media !== "video" || status === "failed" || status === "skipped") return empty;

	let dir: string;
	try {
		// Canonicalize the library root, but do not follow a redirect of the recording folder.
		dir = path.join(fs.realpathSync(path.dirname(recording.dir)), recording.id);
	} catch {
		return empty;
	}
	const indexPath = overviewFilePath(dir, "overview/index.json");
	if (!indexPath) return empty;
	const index = readJson<{ version?: unknown; pages?: unknown }>(indexPath);
	if (index?.version !== 1 || !Array.isArray(index.pages) || !index.pages.every(isOverviewPage)) {
		return { ...empty, invalidIndex: true };
	}
	for (const page of index.pages.sort((a, b) => a.page - b.page)) {
		if (grids.length === limit) break;
		// Only the contract's numbered JPEG for this page may be attached.
		if (page.file !== `overview/${page.page}.jpg`) continue;
		const imagePath = overviewFilePath(dir, page.file);
		if (!imagePath) continue;
		try {
			grids.push({ page, bytes: fs.readFileSync(imagePath) });
		} catch {
			// Skip unreadable grids.
		}
	}
	return { grids, pageCount: index.pages.length };
}

export function latestFinalizedRecording(root: string): LoadedRecording | undefined {
	const latest = listFinalizedIds(root)[0];
	return latest ? loadRecording(root, latest.id) : undefined;
}

export interface WaitOptions {
	pollMs?: number;
	signal?: AbortSignal;
}

export function sleep(ms: number, signal?: AbortSignal): Promise<void> {
	return new Promise((resolve) => {
		if (signal?.aborted) return resolve();
		const timer = setTimeout(() => {
			signal?.removeEventListener("abort", onAbort);
			resolve();
		}, ms);
		const onAbort = () => {
			clearTimeout(timer);
			resolve();
		};
		signal?.addEventListener("abort", onAbort, { once: true });
	});
}

/**
 * Waits until a recording not present in `knownIds` is finalized in `root`.
 * Returns `undefined` if aborted.
 */
export async function waitForNewRecording(
	root: string,
	knownIds: Set<string>,
	options: WaitOptions = {},
): Promise<LoadedRecording | undefined> {
	const pollMs = options.pollMs ?? 300;
	while (!options.signal?.aborted) {
		const newest = listFinalizedIds(root).find((m) => !knownIds.has(m.id));
		if (newest) {
			const loaded = loadRecording(root, newest.id);
			if (loaded) return loaded;
		}
		await sleep(pollMs, options.signal);
	}
	return undefined;
}

export function shouldWaitForTranscript(recording: LoadedRecording, timeoutMs: number): boolean {
	if (recording.transcript || timeoutMs <= 0) return false;

	// The video loopback WAV is a local Whisper input, not an attachment.
	const loopback = recording.media === "audio"
		? recording.systemAudioPath
		: recording.videoPath && path.join(recording.dir, "loopback.wav");
	return [recording.narrationPath, loopback].some((candidate) => {
		if (!candidate) return false;
		try {
			return fs.statSync(candidate).isFile();
		} catch {
			return false;
		}
	});
}

/**
 * Briefly waits for `transcript.json` after finalization when a recorded WAV
 * is available to background Whisper. Returns the reloaded recording whether
 * or not Whisper completed before `timeoutMs`.
 */
export async function waitForTranscript(
	root: string,
	recording: LoadedRecording,
	timeoutMs: number,
	options: WaitOptions = {},
): Promise<LoadedRecording> {
	if (!shouldWaitForTranscript(recording, timeoutMs)) {
		return recording;
	}
	const pollMs = options.pollMs ?? 250;
	const deadline = Date.now() + timeoutMs;
	while (!options.signal?.aborted && Date.now() < deadline) {
		const reloaded = loadRecording(root, recording.id);
		if (reloaded?.transcript) return reloaded;
		await sleep(pollMs, options.signal);
	}
	return loadRecording(root, recording.id) ?? recording;
}
