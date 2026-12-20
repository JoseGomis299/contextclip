import { spawn } from "node:child_process";
import { displayText } from "./status.ts";
import { resolveAppExecutable } from "./pipe.ts";

const READY_TIMEOUT_MS = 5_000;
const EXIT_GRACE_MS = 1_000;
const MAX_RECORD_BYTES = 64 * 1024;
const INVALID = "Invalid response from ContextClip dictation.";
const UNAVAILABLE = "Dictation did not start. Check that ContextClip is up to date.";
const DISCONNECTED = "ContextClip dictation disconnected.";

export function spawnNarrationChild() {
	const exe = resolveAppExecutable();
	if (!exe) return undefined;
	return spawn(exe, ["--narrate-stdio"], { stdio: ["pipe", "pipe", "ignore"], shell: false, windowsHide: true });
}

type Phase = "booting" | "pause-before-ready" | "starting" | "pause-before-listening" | "listening" | "draining" | "paused";
export type NarrationState = "starting" | "listening" | "draining" | "paused";

export function watchNarration(
	child: NonNullable<ReturnType<typeof spawnNarrationChild>>,
	onState: (state: NarrationState | undefined) => void,
	onText: (text: string) => void,
	onError: (message: string) => void,
) {
	let phase: Phase | undefined = "booting";
	let ready = false;
	let sentStart = false;
	let timer: ReturnType<typeof setTimeout> | undefined;
	let pending = Buffer.alloc(0);
	const decoder = new TextDecoder("utf-8", { fatal: true });
	const done = new Promise<void>((resolve) => child.once("close", () => {
		clearTimeout(timer);
		if (phase) stop(ready ? DISCONNECTED : UNAVAILABLE, true);
		resolve();
	}));

	function write(action: "start" | "pause") {
		child.stdin.write(`${JSON.stringify({ action })}\n`);
	}

	function stop(message?: string, exited = false, cleanedUp = false) {
		if (!phase) return;
		phase = undefined; // Disable all draft/status updates before closing any pipes.
		clearTimeout(timer);
		pending = Buffer.alloc(0);
		if (!exited) {
			child.stdin.end(ready && !cleanedUp ? '{"action":"close"}\n' : undefined);
			// Only kill an unstarted process (e.g. an old tray binary) or a peer
			// that has confirmed it already released its native resources. Once
			// started, the native close/EOF path must reap Whisper and its scratch.
			if (!sentStart || cleanedUp) timer = setTimeout(() => child.kill("SIGKILL"), EXIT_GRACE_MS);
		}
		onState(undefined);
		if (message) onError(message);
	}

	function start() {
		phase = "starting";
		sentStart = true;
		onState("starting");
		write("start");
	}

	function pause() {
		if (phase === "booting") phase = "pause-before-ready";
		else if (phase === "starting") phase = "pause-before-listening";
		else if (phase === "listening") phase = "draining";
		else return;
		onState("draining");
		if (ready) write("pause");
	}

	function accept(line: Buffer) {
		let record: Record<string, unknown>;
		try {
			record = JSON.parse(decoder.decode(line));
		} catch {
			stop(ready ? INVALID : UNAVAILABLE);
			return;
		}
		if (record && typeof record === "object" && !Array.isArray(record)) {
			const size = Object.keys(record).length;
			switch (record.type) {
				case "ready":
					if (size !== 1 || ready) break;
					ready = true;
					clearTimeout(timer);
					if (phase === "pause-before-ready") {
						phase = "paused"; // Ready confirms the mic has never opened.
						onState("paused");
					} else start();
					return;
				case "listening":
					if (size !== 1) break;
					if (phase === "pause-before-listening") phase = "draining";
					else if (phase === "starting") {
						phase = "listening";
						onState("listening");
					} else break;
					return;
				case "text":
					// Paste must not contain embedded terminal/bracketed-paste controls.
					if (size === 2 && (phase === "listening" || phase === "draining") &&
						typeof record.text === "string" && record.text.trim() && !/[\x00-\x08\x0b-\x1f\x7f-\x9f]/.test(record.text)) {
						onText(record.text.trim());
						return;
					}
					break;
				case "paused":
					if (size !== 1 || phase !== "draining") break;
					phase = "paused";
					onState("paused");
					return;
				case "error": {
					const message = size === 2 && typeof record.message === "string" ? displayText(record.message, 120) : undefined;
					if (!ready || !message) break;
					stop(`Dictation stopped: ${message}`);
					return;
				}
				case "closed":
					if (size !== 1 || !ready) break;
					stop(DISCONNECTED, false, true);
					return;
			}
		}
		stop(ready ? INVALID : UNAVAILABLE);
	}

	timer = setTimeout(() => stop(UNAVAILABLE), READY_TIMEOUT_MS);
	child.on("error", () => stop(ready ? DISCONNECTED : UNAVAILABLE));
	child.stdin.on("error", () => stop(ready ? DISCONNECTED : UNAVAILABLE));
	child.stdout.on("error", () => stop(ready ? DISCONNECTED : UNAVAILABLE));
	child.stdout.on("end", () => stop(ready ? DISCONNECTED : UNAVAILABLE));
	child.stdout.on("data", (chunk: Buffer) => {
		for (let offset = 0; phase && offset < chunk.length;) {
			const newline = chunk.indexOf(0x0a, offset);
			const end = newline === -1 ? chunk.length : newline;
			if (pending.length + end - offset > MAX_RECORD_BYTES) {
				stop(ready ? INVALID : UNAVAILABLE);
				return;
			}
			pending = Buffer.concat([pending, chunk.subarray(offset, end)]);
			if (newline === -1) return;
			const line = pending;
			pending = Buffer.alloc(0);
			accept(line);
			offset = newline + 1;
		}
	});

	return {
		get state(): NarrationState | undefined {
			if (phase === "booting") return "starting";
			if (phase === "pause-before-ready" || phase === "pause-before-listening") return "draining";
			return phase;
		},
		pause,
		resume: () => { if (phase === "paused") start(); },
		close: () => stop(),
		done,
	};
}
