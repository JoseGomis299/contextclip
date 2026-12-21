import { spawn } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import { fileURLToPath } from "node:url";

export const PIPE_NAME = String.raw`\\.\pipe\contextclip-control`;

const MISSING_ENDPOINT = "Set XDG_RUNTIME_DIR or CONTEXTCLIP_CONTROL_SOCKET to use the Linux control socket.";
const MAX_LINE_BYTES = 64 * 1024;

function isSocketPath(endpoint: string): boolean {
	return path.posix.isAbsolute(endpoint) && !endpoint.split("/").includes("..") &&
		!endpoint.includes("\0") && Buffer.byteLength(endpoint) <= 107;
}

export function resolveControlEndpoint(
	env: NodeJS.ProcessEnv = process.env,
	platform: NodeJS.Platform = process.platform,
): string | undefined {
	if (platform === "win32") return PIPE_NAME;
	const configured = env.CONTEXTCLIP_CONTROL_SOCKET;
	if (configured) return isSocketPath(configured) ? configured : undefined;
	const runtime = env.XDG_RUNTIME_DIR;
	if (!runtime || !isSocketPath(runtime)) return undefined;
	const endpoint = `${runtime.replace(/\/+$/, "")}/contextclip-control.sock`;
	return isSocketPath(endpoint) ? path.join(runtime, "contextclip-control.sock") : undefined;
}

function checkUnixEndpoint(endpoint: string): void {
	const uid = process.geteuid?.();
	const unsafeParent = () => new Error("ContextClip control socket requires a user-owned 0700 parent directory with trusted ancestors.");
	if (uid === undefined || !isSocketPath(endpoint)) throw unsafeParent();
	const parent = path.dirname(endpoint);
	const ancestors = [parent];
	while (ancestors.at(-1) !== "/") ancestors.push(path.dirname(ancestors.at(-1)!));
	for (let i = ancestors.length - 1; i >= 0; i--) {
		let metadata: fs.Stats;
		try {
			metadata = fs.lstatSync(ancestors[i]);
		} catch {
			// A missing runtime directory is not an absent app; do not launch.
			throw unsafeParent();
		}
		if (!metadata.isDirectory() || (metadata.uid !== uid && metadata.uid !== 0) ||
			((metadata.mode & 0o022) !== 0 && (metadata.mode & 0o1000) === 0) ||
			(i === 0 && (metadata.uid !== uid || (metadata.mode & 0o777) !== 0o700))) throw unsafeParent();
	}
	const socket = fs.lstatSync(endpoint);
	if (!socket.isSocket() || socket.uid !== uid || (socket.mode & 0o077) !== 0) {
		throw new Error("ContextClip control endpoint is not a private, user-owned socket.");
	}
}

export type RecordingMode = "setup" | "selected" | "audio_mic" | "audio_mic_and_system" | "audio_system";

export interface ControlReply {
	id: string | number | null;
	approved: boolean;
	error?: string;
}

export interface RequestRecordingOptions {
	/** Named pipe on Windows or Unix domain socket path on POSIX. */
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
	platform: NodeJS.Platform = process.platform,
): string | undefined {
	const configured = env.CONTEXTCLIP_APP?.trim();
	if (configured && fs.existsSync(configured)) return configured;
	const executable = platform === "win32" ? "contextclip.exe" : "contextclip";
	const candidates = [
		path.resolve(extDir, "..", "..", "target", "release", executable),
		path.resolve(extDir, "..", "..", "target", "debug", executable),
		path.resolve(extDir, "..", "..", "bin", executable),
	];
	if (platform === "win32") {
		// Default install dir when the extension lives somewhere else.
		const localAppData = env.LOCALAPPDATA?.trim();
		if (localAppData) candidates.push(path.join(localAppData, "contextclip", "bin", executable));
	} else {
		const dataHome = env.XDG_DATA_HOME;
		if (dataHome && path.posix.isAbsolute(dataHome)) candidates.push(path.join(dataHome, "contextclip", "bin", executable));
		const home = env.HOME?.trim();
		if (home) {
			candidates.push(path.join(home, ".local", "share", "contextclip", "bin", executable));
			candidates.push(path.join(home, ".local", "bin", executable));
		}
	}
	return candidates.find((candidate) => fs.existsSync(candidate));
}

function sendLine(endpoint: string, payload: string, timeoutMs: number): Promise<string> {
	return new Promise((resolve, reject) => {
		const unix = process.platform !== "win32";
		if (unix) {
			checkUnixEndpoint(endpoint);
			if (Buffer.byteLength(payload) > MAX_LINE_BYTES) throw new Error("ContextClip control request is too large.");
		}
		const socket = net.createConnection(endpoint);
		const chunks: Buffer[] = [];
		let size = 0;
		let settled = false;
		const finish = (fn: () => void) => {
			if (settled) return;
			settled = true;
			clearTimeout(timer);
			socket.destroy();
			fn();
		};
		const timer = setTimeout(() => {
			finish(() => reject(new Error(`No response from ContextClip within ${Math.round(timeoutMs / 1000)}s`)));
		}, timeoutMs);
		socket.on("connect", () => socket.write(`${payload}\n`, "utf8"));
		socket.on("data", (chunk: Buffer) => {
			const newline = chunk.indexOf(0x0a);
			const part = newline < 0 ? chunk : chunk.subarray(0, newline);
			size += part.length;
			if (unix && size > MAX_LINE_BYTES) {
				finish(() => reject(new Error("ContextClip control reply is too large.")));
				return;
			}
			chunks.push(part);
			if (newline >= 0) finish(() => resolve(Buffer.concat(chunks, size).toString("utf8")));
		});
		socket.on("error", (error) => finish(() => reject(error)));
		socket.on("end", () => {
			finish(() => {
				const line = unix ? "" : Buffer.concat(chunks, size).toString("utf8").trim();
				if (line) resolve(line);
				else reject(new Error("Control pipe closed without a reply"));
			});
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
	{ pipeName, replyTimeoutMs = 155_000 }: { pipeName?: string; replyTimeoutMs?: number } = {},
): Promise<PruneReply> {
	const endpoint = pipeName ?? resolveControlEndpoint();
	const id = `pi-prune-${process.pid}-${Date.now()}`;
	if (!endpoint) return { id, approved: false, error: MISSING_ENDPOINT };
	const invalid = { id, approved: false, error: "Invalid prune reply. Check ContextClip before retrying." };
	let raw: string;
	try {
		raw = await sendLine(endpoint, JSON.stringify({ id, type: "request_prune" }), replyTimeoutMs);
	} catch (error) {
		const code = (error as NodeJS.ErrnoException)?.code;
		return {
			id,
			approved: false,
			error: code === "ENOENT"
				? "Start ContextClip and run /rec prune again."
				: "No prune reply. Check ContextClip before retrying.",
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
			return { id, approved: false, error: "No prune result. Check ContextClip before retrying." };
		}
		if (reply.error === "malformed request: unknown type") {
			return { id, approved: false, error: "Update ContextClip to a version that supports retention." };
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
 * Requests ContextClip to start a recording over the local named pipe,
 * launching `contextclip.exe` first if it is not yet running.
 * Setup requires a local Start action; direct modes start without confirmation.
 */
export async function requestRecording(options: RequestRecordingOptions): Promise<ControlReply> {
	const endpoint = options.pipeName ?? resolveControlEndpoint();
	const id = `pi-${process.pid}-${Date.now()}`;
	if (!endpoint) return { id, approved: false, error: MISSING_ENDPOINT };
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
			const raw = await sendLine(endpoint, payload, replyTimeoutMs);
			const parsed = JSON.parse(raw) as ControlReply;
			if (parsed.id !== id || typeof parsed.approved !== "boolean") {
				return { id, approved: false, error: "Invalid reply from ContextClip control pipe" };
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
							error: "ContextClip is not running and CONTEXTCLIP_APP could not be located",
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
