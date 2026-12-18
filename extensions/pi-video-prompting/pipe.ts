import { spawn } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import { fileURLToPath } from "node:url";

export const PIPE_NAME = String.raw`\\.\pipe\video-prompting-control`;

export type RecordingMode = "setup" | "selected" | "audio_mic" | "audio_mic_and_system" | "audio_system";

export interface ControlReply {
	id: string | number | null;
	approved: boolean;
	error?: string;
}

export interface RequestRecordingOptions {
	pipeName?: string;
	appExe?: string;
	client?: string;
	description: string;
	mode?: RecordingMode;
	launchWaitMs?: number;
	replyTimeoutMs?: number;
}

export function resolveAppExecutable(
	env: NodeJS.ProcessEnv = process.env,
	extDir: string = path.dirname(fileURLToPath(import.meta.url)),
): string | undefined {
	const configured = env.VIDEO_PROMPTING_APP?.trim();
	if (configured && fs.existsSync(configured)) return configured;
	// Repo fallback: extensions/pi-video-prompting/ -> ../../target/release/video-prompting.exe
	const candidates = [
		path.resolve(extDir, "..", "..", "target", "release", "video-prompting.exe"),
		path.resolve(extDir, "..", "..", "target", "debug", "video-prompting.exe"),
	];
	// Installed copy from scripts/install.ps1: <InstallDir>\bin next to <InstallDir>\extensions\pi-video-prompting
	candidates.push(path.resolve(extDir, "..", "..", "bin", "video-prompting.exe"));
	// Default install dir when the extension lives somewhere else: %LOCALAPPDATA%\video-prompting\bin\video-prompting.exe
	const localAppData = env.LOCALAPPDATA?.trim();
	if (localAppData) candidates.push(path.join(localAppData, "video-prompting", "bin", "video-prompting.exe"));
	return candidates.find((p) => fs.existsSync(p));
}

function sendLine(pipeName: string, payload: string, timeoutMs: number): Promise<string> {
	return new Promise((resolve, reject) => {
		const socket = net.createConnection(pipeName);
		let buffer = "";
		let settled = false;

		const finish = (fn: () => void) => {
			if (settled) return;
			settled = true;
			clearTimeout(timer);
			socket.destroy();
			fn();
		};

		const timer = setTimeout(() => {
			finish(() => reject(new Error(`No response from Video Prompting within ${Math.round(timeoutMs / 1000)}s`)));
		}, timeoutMs);

		socket.on("connect", () => {
			socket.write(`${payload}\n`, "utf8");
		});
		socket.on("data", (chunk) => {
			buffer += chunk.toString("utf8");
			const nl = buffer.indexOf("\n");
			if (nl !== -1) {
				const line = buffer.slice(0, nl);
				finish(() => resolve(line));
			}
		});
		socket.on("error", (err) => {
			finish(() => reject(err));
		});
		socket.on("end", () => {
			if (!settled) {
				const line = buffer.trim();
				finish(() => (line ? resolve(line) : reject(new Error("Control pipe closed without a reply"))));
			}
		});
	});
}

interface PruneResult {
	removed: number;
	skipped: number;
	failed: number;
}

export interface PruneReply extends ControlReply {
	prune?: PruneResult;
}

/** One request to the running app. Never launch, retry, or supply deletion scope or approval. */
export async function requestPrune(
	{ pipeName = PIPE_NAME, replyTimeoutMs = 155_000 }: { pipeName?: string; replyTimeoutMs?: number } = {},
): Promise<PruneReply> {
	const id = `pi-prune-${process.pid}-${Date.now()}`;
	const invalid = { id, approved: false, error: "Invalid prune reply. Check Video Prompting before retrying." };
	let raw: string;
	try {
		raw = await sendLine(pipeName, JSON.stringify({ id, type: "request_prune" }), replyTimeoutMs);
	} catch (error) {
		const code = (error as NodeJS.ErrnoException)?.code;
		return {
			id,
			approved: false,
			error: code === "ENOENT"
				? "Start Video Prompting and run /rec prune again."
				: "No prune reply. Check Video Prompting before retrying.",
		};
	}
	let reply: PruneReply | null;
	try {
		reply = JSON.parse(raw);
	} catch {
		return invalid;
	}
	if (reply?.id !== id || typeof reply.approved !== "boolean") return invalid;
	if (!reply.approved) {
		if (reply.prune !== undefined || (reply.error !== undefined && typeof reply.error !== "string")) return invalid;
		if (reply.error === "the app did not answer") {
			return { id, approved: false, error: "No prune result. Check Video Prompting before retrying." };
		}
		if (reply.error === "malformed request: unknown type") {
			return { id, approved: false, error: "Update Video Prompting to a version that supports retention." };
		}
		return reply;
	}
	const result = reply.prune;
	if (reply.error !== undefined || !result ||
		![result.removed, result.skipped, result.failed].every((n) => Number.isSafeInteger(n) && n >= 0)) {
		return invalid;
	}
	return reply;
}

function sleep(ms: number): Promise<void> {
	return new Promise((resolve) => setTimeout(resolve, ms));
}

/**
 * Requests Video Prompting to start a recording over the local named pipe,
 * launching `video-prompting.exe` first if it is not yet running.
 * The app still requires a local Start action in setup or confirmation in a direct mode.
 */
export async function requestRecording(options: RequestRecordingOptions): Promise<ControlReply> {
	const pipeName = options.pipeName ?? PIPE_NAME;
	const id = `pi-${process.pid}-${Date.now()}`;
	const payload = JSON.stringify({
		id,
		type: "request_recording",
		client: options.client ?? "pi",
		description: options.description,
		mode: options.mode ?? "selected",
	});
	const replyTimeoutMs = options.replyTimeoutMs ?? 130_000;
	const launchWaitMs = options.launchWaitMs ?? 8_000;

	let launched = false;
	const deadline = Date.now() + launchWaitMs;
	for (;;) {
		try {
			const raw = await sendLine(pipeName, payload, replyTimeoutMs);
			const parsed = JSON.parse(raw) as ControlReply;
			if (parsed.id !== id || typeof parsed.approved !== "boolean") {
				return { id, approved: false, error: "Invalid reply from Video Prompting control pipe" };
			}
			return parsed;
		} catch (err) {
			const code = (err as NodeJS.ErrnoException)?.code;
			if ((code === "ENOENT" || code === "EBUSY") && Date.now() < deadline) {
				if (code === "ENOENT" && !launched) {
					const exe = options.appExe ?? resolveAppExecutable();
					if (!exe) {
						return {
							id,
							approved: false,
							error: "Video Prompting is not running and VIDEO_PROMPTING_APP could not be located",
						};
					}
					const child = spawn(exe, [], { detached: true, stdio: "ignore", windowsHide: false });
					child.on("error", () => {});
					child.unref();
					launched = true;
				}
				await sleep(250);
				continue;
			}
			return {
				id,
				approved: false,
				error: err instanceof Error ? err.message : String(err),
			};
		}
	}
}
