import assert from "node:assert/strict";
import { spawn, type ChildProcessByStdio } from "node:child_process";
import { EventEmitter, once } from "node:events";
import { PassThrough, type Readable, type Writable } from "node:stream";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import test, { type TestContext } from "node:test";
import { createContextClipExtension } from "./index.ts";
import { listFinalizedIds, loadRecording, resolveLibraryRoot, waitForNewRecording, waitForTranscript } from "./library.ts";
import { readAppStatus, waitForProcessing } from "./status.ts";
import { requestPrune, requestRecording, resolveAppExecutable, resolveControlEndpoint, type RequestRecordingOptions } from "./pipe.ts";
import {
	buildStagedRecording,
	editorPrefillFor,
	type ImageAttachment,
	transformInputWithStaged,
	widgetLinesFor,
} from "./staging.ts";

const PNG_1X1 = Buffer.from(
	"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=",
	"base64",
);

function makeTempRoot(): string {
	return fs.mkdtempSync(path.join(os.tmpdir(), "vp-pi-ext-test-"));
}

test("/rec finds finalized recordings in the recorder's legacy library without moving them", (t) => {
	const home = makeTempRoot();
	t.after(() => fs.rmSync(home, { recursive: true, force: true }));
	const env = { USERPROFILE: home };
	const current = path.join(home, "Videos", "ContextClip");
	const legacy = path.join(home, "Videos", "VideoPrompting");
	assert.equal(resolveLibraryRoot(env, "win32"), current);
	const id = "a".repeat(32);
	writeRecording(legacy, id, { video: true, state: "finalized" });
	assert.deepEqual(listFinalizedIds(resolveLibraryRoot(env, "win32")).map((rec) => rec.id), [id]);
	assert.equal(fs.existsSync(current), false);
	assert.equal(resolveLibraryRoot({ ...env, CONTEXTCLIP_LIBRARY: current }, "win32"), current);
	fs.mkdirSync(current);
	assert.equal(resolveLibraryRoot(env, "win32"), current);
	assert.deepEqual(listFinalizedIds(legacy).map((rec) => rec.id), [id]);
});

test("Windows and POSIX library paths honor explicit and platform defaults", () => {
	assert.equal(resolveLibraryRoot({ CONTEXTCLIP_LIBRARY: "D:\\recordings" }, "win32"), "D:\\recordings");
	assert.equal(
		resolveLibraryRoot({ USERPROFILE: "C:\\Users\\alice" }, "win32"),
		path.join("C:\\Users\\alice", "Videos", "ContextClip"),
	);
	assert.equal(
		resolveLibraryRoot({ XDG_DATA_HOME: "/run/user/1000/data", HOME: "/home/alice" }, "linux"),
		path.join("/run/user/1000/data", "contextclip", "recordings"),
	);
	assert.equal(resolveLibraryRoot({ HOME: "/home/alice", XDG_DATA_HOME: "relative" }, "linux"), path.join("/home/alice", ".local", "share", "contextclip", "recordings"));
});

test("IPC selects the Windows named pipe or POSIX Unix socket in contract order", () => {
	assert.equal(resolveControlEndpoint({}, "win32"), String.raw`\\.\pipe\contextclip-control`);
	assert.equal(
		resolveControlEndpoint({ CONTEXTCLIP_CONTROL_SOCKET: "/run/contextclip.sock", XDG_RUNTIME_DIR: "/ignored" }, "linux"),
		"/run/contextclip.sock",
	);
	assert.equal(
		resolveControlEndpoint({ XDG_RUNTIME_DIR: "/run/user/1000" }, "linux"),
		path.join("/run/user/1000", "contextclip-control.sock"),
	);
	assert.equal(resolveControlEndpoint({}, "linux"), undefined);
	assert.equal(resolveControlEndpoint({ XDG_RUNTIME_DIR: "relative" }, "linux"), undefined);
	assert.equal(resolveControlEndpoint({ CONTEXTCLIP_CONTROL_SOCKET: "relative", XDG_RUNTIME_DIR: "/safe" }, "linux"), undefined);
});

test("executable lookup uses contextclip.exe on Windows and contextclip on POSIX", (t) => {
	for (const platform of ["win32", "linux"] as const) {
		const root = makeTempRoot();
		t.after(() => fs.rmSync(root, { recursive: true, force: true }));
		const extDir = path.join(root, "extensions", "pi-contextclip");
		const executable = path.join(root, "target", "release", platform === "win32" ? "contextclip.exe" : "contextclip");
		fs.mkdirSync(path.dirname(executable), { recursive: true });
		fs.writeFileSync(executable, "binary");
		assert.equal(resolveAppExecutable({}, extDir, platform), executable);
	}
});

function writeRecording(
	root: string,
	id: string,
	opts: {
		state?: "recording" | "finalized";
		title?: string;
		source?: string;
		encoder?: string;
		audio?: string[];
		video?: boolean;
		narration?: boolean;
		systemAudio?: boolean;
		transcriptText?: string;
		screenshot?: boolean;
		events?: boolean;
		finalizedAt?: number;
		keyframes?: "pending" | "ready" | "failed" | "skipped";
	} = {},
) {
	const dir = path.join(root, id);
	fs.mkdirSync(dir, { recursive: true });
	const state = opts.state ?? "finalized";
	fs.writeFileSync(
		path.join(dir, "metadata.json"),
		JSON.stringify({
			id,
			title: opts.title ?? "Demo",
			source: opts.source ?? "monitor \"Monitor 1\" (1920x1080)",
			audio: opts.audio ?? ["microphone"],
			state,
			created_at_ms: 1_000,
			finalized_at_ms: state === "finalized" ? (opts.finalizedAt ?? 5_000) : null,
			duration_ms: state === "finalized" ? 15_000 : null,
			encoder: opts.encoder ?? "hardware: Quick Sync",
			frames_written: opts.video === false ? 0 : 450,
			frames_dropped: 0,
			keyframes: opts.keyframes && { status: opts.keyframes, count: 0, pages: 0 },
		}),
	);
	if (opts.video !== false) fs.writeFileSync(path.join(dir, "video.mp4"), Buffer.from("mp4"));
	if (opts.narration !== false) fs.writeFileSync(path.join(dir, "narration.wav"), Buffer.from("RIFF....WAVE"));
	if (opts.systemAudio) fs.writeFileSync(path.join(dir, "system.wav"), Buffer.from("RIFF....WAVE"));
	if (opts.transcriptText) {
		fs.writeFileSync(
			path.join(dir, "transcript.json"),
			JSON.stringify({
				language: "es",
				segments: [{ start_ms: 0, end_ms: 3_000, source: "microphone", text: opts.transcriptText }],
			}),
		);
	}
	if (opts.events) {
		fs.writeFileSync(
			path.join(dir, "events.json"),
			JSON.stringify({
				events: [
					{ at_ms: 1_200, type: "click", button: "left", x: 300, y: 200 },
					{ at_ms: 2_400, type: "key", label: "Ctrl+S", is_chord: true },
				],
			}),
		);
	}
	if (opts.screenshot) {
		const shots = path.join(dir, "screenshots");
		fs.mkdirSync(shots, { recursive: true });
		fs.writeFileSync(path.join(shots, "1.png"), PNG_1X1);
		fs.writeFileSync(
			path.join(shots, "1.json"),
			JSON.stringify({ number: 1, media_time_ms: 15_000, region: { x: 10, y: 20, width: 100, height: 80 } }),
		);
	}
}

// Grid bytes are opaque to Pi; the attachment must carry these exact bytes.
const gridBytes = (page: number) => Buffer.from([0xff, 0xd8, page, 0xff, 0xd9]);
const gridImage = (page: number): ImageAttachment => ({
	type: "image", data: gridBytes(page).toString("base64"), mimeType: "image/jpeg",
});

function writeOverview(dir: string, pageNumbers: number[]) {
	const overview = path.join(dir, "overview");
	fs.mkdirSync(overview, { recursive: true });
	const pages = pageNumbers.map((page) => {
		fs.writeFileSync(path.join(overview, `${page}.jpg`), gridBytes(page));
		return {
			page, file: `overview/${page}.jpg`, keyframes: [page],
			from_ms: (page - 1) * 30_000, to_ms: page * 30_000 - 1_000,
		};
	});
	fs.writeFileSync(path.join(overview, "index.json"), JSON.stringify({ version: 1, pages }));
	return pages;
}

test("library ignores unfinalized folders and detects newly finalized recording + late transcript", async () => {
	const root = makeTempRoot();
	try {
		const idA = "00000000000000000000000000000001";
		const idB = "00000000000000000000000000000002";
		writeRecording(root, idA, { state: "recording" });
		assert.deepEqual(listFinalizedIds(root), []);

		const known = new Set<string>();
		setTimeout(() => {
			writeRecording(root, idB, {
				state: "finalized",
				title: "Audio note",
				source: "audio only (microphone)",
				encoder: "audio-only (wav)",
				video: false,
				narration: true,
			});
		}, 60);

		const rec = await waitForNewRecording(root, known, { pollMs: 25 });
		assert.ok(rec);
		assert.equal(rec.id, idB);
		assert.equal(rec.media, "audio");

		setTimeout(() => {
			fs.writeFileSync(
				path.join(root, idB, "transcript.json"),
				JSON.stringify({
					language: "es",
					segments: [{ start_ms: 0, end_ms: 2_000, source: "microphone", text: "Arregla el botón de login" }],
				}),
			);
		}, 50);

		const withTranscript = await waitForTranscript(root, rec, 2_000, { pollMs: 25 });
		assert.equal(withTranscript.transcript?.segments[0]?.text, "Arregla el botón de login");
	} finally {
		fs.rmSync(root, { recursive: true, force: true });
	}
});

test("staging video keeps the transcript in the attachment with screenshots and events", () => {
	const root = makeTempRoot();
	try {
		const id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
		writeRecording(root, id, {
			title: "Checkout bug",
			transcriptText: "Mira el error al pulsar pagar",
			screenshot: true,
			events: true,
		});
		const loaded = loadRecording(root, id)!;
		const staged = buildStagedRecording(loaded);

		assert.equal(editorPrefillFor(staged), "");
		assert.equal(staged.images.length, 1);
		assert.equal(staged.images[0]?.mimeType, "image/png");
		const widget = widgetLinesFor(staged).join("\n");
		assert.match(widget, /Checkout bug/);
		assert.match(widget, /1 screenshot/);
		assert.match(widget, /2 events/);

		const transformed = transformInputWithStaged("Revisa el video", undefined, staged);
		assert.match(transformed.text, /^Revisa el video\n\n<contextclip-recording id="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"/);
		assert.match(transformed.text, /\n\[00:00 microphone\] Mira el error al pulsar pagar\n/);
		assert.match(transformed.text, /click\(left @ 300,200\)/);
		assert.match(transformed.text, /key\(Ctrl\+S\)/);
		assert.equal(transformed.images?.length, 1);
	} finally {
		fs.rmSync(root, { recursive: true, force: true });
	}
});

test("bare /rec stages a desktop recording without sending, attaches on Enter, and supports /rec clear", async () => {
	const root = makeTempRoot();
	try {
		const id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
		const commands = new Map<string, { handler: (args: string, ctx: unknown) => Promise<void> }>();
		const handlers = new Map<string, (event: unknown, ctx: unknown) => unknown>();
		let editorText = "";
		let widgetLines: string[] | undefined;
		let statusText: string | undefined;
		let sendUserMessageCalled = false;

		const mockPi = {
			registerCommand(name: string, def: { handler: (args: string, ctx: unknown) => Promise<void> }) {
				commands.set(name, def);
			},
			registerShortcut() {},
			sendUserMessage() {
				sendUserMessageCalled = true;
			},
			on(event: string, fn: (e: unknown, ctx: unknown) => unknown) {
				handlers.set(event, fn);
				return () => {};
			},
		};

		const mockCtx = {
			hasUI: true,
			ui: {
				getEditorText: () => editorText,
				pasteToEditor: (t: string) => {
					editorText += t;
				},
				setWidget: (_k: string, lines: string[] | undefined) => {
					widgetLines = lines;
				},
				setStatus: (_k: string, text: string | undefined) => {
					statusText = text;
				},
				notify: () => {},
				select: async () => assert.fail("Bare /rec must not show a Pi picker"),
			},
		};

		const ext = createContextClipExtension({
			libraryRoot: () => root,
			transcriptWaitMs: 500,
			requestRecording: async (opts) => {
				assert.deepEqual(opts, { mode: "setup", description: "Recording for chat", client: "pi" });
				setTimeout(() => {
					writeRecording(root, id, {
						title: "Audio only (microphone)",
						source: "audio only (microphone)",
						encoder: "audio-only (wav)",
						video: false,
						transcriptText: "Crea los tests para el login",
						screenshot: true,
					});
				}, 40);
				return { id: "1", approved: true };
			},
		});
		ext(mockPi as never);

		await commands.get("rec")!.handler("", mockCtx);
		// Wait for background watcher to pick up the finalized recording.
		for (let i = 0; i < 40 && !widgetLines; i++) {
			await new Promise((r) => setTimeout(r, 25));
		}

		// Codex-style guarantee: pasted into editor, NEVER auto-sent!
		assert.equal(sendUserMessageCalled, false);
		assert.equal(editorText, "Crea los tests para el login");
		assert.ok(widgetLines && widgetLines.length >= 1);
		assert.equal(statusText, undefined);

		// Slash commands do NOT consume the staged recording.
		const slashRes = handlers.get("input")!({ text: "/help", images: undefined }, mockCtx) as { action: string };
		assert.equal(slashRes.action, "continue");
		assert.ok(widgetLines);

		// Pressing Enter transforms the input with the attached recording + screenshots and clears the widget.
		const res = handlers.get("input")!({ text: editorText, images: undefined }, mockCtx) as {
			action: string;
			text: string;
			images?: ImageAttachment[];
		};
		assert.equal(res.action, "transform");
		assert.match(res.text, /^Crea los tests para el login/);
		assert.match(res.text, /<contextclip-recording id="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"/);
		assert.equal(res.images?.length, 1);
		assert.equal(widgetLines, undefined);

		// /rec attach + /rec clear cycle works cleanly.
		await commands.get("rec")!.handler("attach", mockCtx);
		assert.ok(widgetLines);
		await commands.get("rec")!.handler("clear", mockCtx);
		assert.equal(widgetLines, undefined);
	} finally {
		fs.rmSync(root, { recursive: true, force: true });
	}
});

test("requestRecording sends newline-framed JSON with mode over a named pipe and validates reply id", async (t) => {
	const root = makeTempRoot();
	t.after(() => fs.rmSync(root, { recursive: true, force: true }));
	const pipeName =
		process.platform === "win32"
			? `\\\\.\\pipe\\vp-pi-ext-test-${process.pid}-${Date.now()}`
			: path.join(root, "control.sock");
	const received: Array<Record<string, unknown>> = [];

	const server = net.createServer((socket) => {
		let buf = "";
		socket.on("data", (chunk) => {
			buf += chunk.toString("utf8");
			const nl = buf.indexOf("\n");
			if (nl === -1) return;
			const msg = JSON.parse(buf.slice(0, nl)) as Record<string, unknown>;
			received.push(msg);
			const reply =
				msg.mode === "audio_system"
					? { id: "wrong-id", approved: true }
					: { id: msg.id, approved: msg.mode === "audio_mic" || msg.mode === "setup" };
			socket.end(`${JSON.stringify(reply)}\n`, "utf8");
		});
	});

	await new Promise<void>((resolve, reject) => {
		server.once("error", reject);
		server.listen(pipeName, () => resolve());
	});

	try {
		if (process.platform !== "win32") fs.chmodSync(pipeName, 0o600);
		const ok = await requestRecording({
			pipeName,
			description: "Voice prompt",
			mode: "audio_mic",
			replyTimeoutMs: 5_000,
		});
		assert.equal(ok.approved, true);
		assert.equal(received[0]?.type, "request_recording");
		assert.equal(received[0]?.client, "pi");
		assert.equal(received[0]?.mode, "audio_mic");
		assert.equal(received[0]?.description, "Voice prompt");

		const setup = await requestRecording({ pipeName, description: "Recording for chat", mode: "setup", replyTimeoutMs: 5_000 });
		assert.equal(setup.approved, true);
		assert.deepEqual(received[1], { id: setup.id, type: "request_recording", client: "pi", description: "Recording for chat", mode: "setup" });

		const denied = await requestRecording({
			pipeName,
			description: "Screen recording",
			mode: "selected",
			replyTimeoutMs: 5_000,
		});
		assert.equal(denied.approved, false);

		const mismatched = await requestRecording({
			pipeName,
			description: "Bad reply",
			mode: "audio_system",
			replyTimeoutMs: 5_000,
		});
		assert.equal(mismatched.approved, false);
		assert.match(mismatched.error ?? "", /Invalid reply/);
	} finally {
		await new Promise<void>((resolve) => server.close(() => resolve()));
	}
});

test("detaching a pending transcript stops package reads while ready can still refresh it", async (t) => {
	const root = makeTempRoot();
	t.after(() => fs.rmSync(root, { recursive: true, force: true }));
	const id = "0123456789abcdef0123456789abcdef";
	writeRecording(root, id, { state: "finalized" });
	const original = loadRecording(root, id)!;
	assert.equal(original.transcript, undefined);

	const detach = new AbortController();
	const ready = new AbortController();
	const skip = AbortSignal.any([detach.signal, ready.signal]);
	const watch = waitForProcessing(root, original, 60_000, { signal: skip, detachSignal: detach.signal });
	const refresh = waitForProcessing(root, original, 60_000, { signal: ready.signal });
	writeRecording(root, id, { state: "finalized", transcriptText: "ready to attach" });
	detach.abort();
	ready.abort();
	assert.equal(await watch, original);
	assert.ok((await refresh).transcript);
});

test("prune sends only id and type to the running app and validates the reply", async (t) => {
	const root = makeTempRoot();
	t.after(() => fs.rmSync(root, { recursive: true, force: true }));
	const pipeName = process.platform === "win32"
		? `\\\\.\\pipe\\vp-prune-test-${process.pid}-${Date.now()}`
		: path.join(root, "prune.sock");
	const missing = await requestPrune({ pipeName, replyTimeoutMs: 1_000 });
	assert.equal(missing.approved, false);
	assert.equal(missing.error, "Start ContextClip and run /rec prune again.");
	const payloads: Array<Record<string, unknown>> = [];
	const server = net.createServer((socket) => {
		let buffer = "";
		socket.on("data", (chunk) => {
			buffer += chunk.toString("utf8");
			if (!buffer.includes("\n")) return;
			const payload = JSON.parse(buffer);
			payloads.push(payload);
			const response = payloads.length === 1
				? { id: payload.id, approved: true, prune: { removed: 1, skipped: 0, failed: 0 } }
				: payloads.length === 2
					? { id: "wrong", approved: true, prune: { removed: 5, skipped: 0, failed: 0 } }
					: { id: payload.id, approved: false, error: "malformed request: unknown type" };
			socket.end(`${JSON.stringify(response)}\n`);
		});
	});
	await new Promise<void>((resolve, reject) => {
		server.once("error", reject);
		server.listen(pipeName, resolve);
	});
	if (process.platform !== "win32") fs.chmodSync(pipeName, 0o600);
	try {
		const valid = await requestPrune({ pipeName, replyTimeoutMs: 1_000 });
		assert.deepEqual(valid, { id: valid.id, approved: true, prune: { removed: 1, skipped: 0, failed: 0 } });
		const mismatched = await requestPrune({ pipeName, replyTimeoutMs: 1_000 });
		assert.deepEqual(mismatched, {
			id: mismatched.id, approved: false, error: "Invalid prune reply. Check ContextClip before retrying.",
		});
		const older = await requestPrune({ pipeName, replyTimeoutMs: 1_000 });
		assert.deepEqual(older, {
			id: older.id, approved: false, error: "Update ContextClip to a version that supports retention.",
		});
		assert.deepEqual(payloads, [valid, mismatched, older].map(({ id }) => ({ id, type: "request_prune" })));
	} finally {
		await new Promise<void>((resolve) => server.close(() => resolve()));
	}
});

function mountRec(
	t: TestContext,
	deps: NonNullable<Parameters<typeof createContextClipExtension>[0]>,
	supportsComponents = true,
) {
	const root = makeTempRoot();
	t.after(() => fs.rmSync(root, { recursive: true, force: true }));
	const commands = new Map<string, (args: string, ctx: unknown) => Promise<void>>();
	const shortcuts = new Map<string, (ctx: unknown) => Promise<void>>();
	const events = new Map<string, (event: unknown, ctx: unknown) => unknown>();
	const widgets = new Map<string, unknown>();
	const notifications: Array<[string, string]> = [];
	const previews: Array<[string, string]> = [];
	const statuses = new Map<string, string | undefined>();
	let editor = "draft";
	let caret = editor.length;
	let choose: (options: string[]) => Promise<string | undefined> = async () => undefined;
	function setEditor(text: string, at = text.length) {
		editor = text;
		caret = at;
	}
	const ctx = {
		mode: "tui", hasUI: true,
		ui: {
			getEditorText: () => editor,
			setEditorText: setEditor,
			pasteToEditor: (text: string) => setEditor(editor.slice(0, caret) + text + editor.slice(caret), caret + text.length),
			notify: (message: string, kind: string) => notifications.push([message, kind]),
			setStatus: (key: string, value: string | undefined) => { statuses.set(key, value); },
			setWidget: (key: string, content: unknown) => {
				if (!supportsComponents && typeof content === "function") throw new Error("Component widgets unavailable");
				if (content === undefined) widgets.delete(key);
				else widgets.set(key, content);
			},
			editor: async (title: string, content: string) => {
				previews.push([title, content]);
				return "Ignored edits";
			},
			select: (_title: string, options: string[]) => choose(options),
		},
	};
	createContextClipExtension({ libraryRoot: () => root, ...deps })({
		registerCommand(name: string, def: { handler: (args: string, ctx: unknown) => Promise<void> }) {
			assert.equal(commands.has(name), false);
			commands.set(name, def.handler);
		},
		registerShortcut(key: string, def: { handler: (ctx: unknown) => Promise<void> }) {
			assert.equal(shortcuts.has(key), false);
			shortcuts.set(key, def.handler);
		},
		on(event: string, fn: (event: unknown, ctx: unknown) => unknown) {
			events.set(event, fn);
			return () => {};
		},
		sendUserMessage() { assert.fail("Recording must not auto-send"); },
	} as never);
	return {
		root, widgets, notifications, previews, ctx, setEditor,
		status: (key = "contextclip") => statuses.get(key),
		setConsent: (fn: typeof choose) => { choose = fn; },
		run: (args: string, name = "rec") => {
			const command = commands.get(name);
			assert.ok(command, `Missing command: ${name}`);
			return command(args, ctx);
		},
		shortcut: (key = "alt+r") => {
			const action = shortcuts.get(key);
			assert.ok(action, `Missing shortcut: ${key}`);
			return action(ctx);
		},
		emit: (event: string, data = {}) => events.get(event)?.(data, ctx),
		editor: () => editor,
		input: () => events.get("input")?.({ text: editor }, ctx),
		submit: () => {
			const text = editor.trim();
			setEditor("");
			return text ? events.get("input")?.({ text, source: "interactive" }, ctx) : undefined;
		},
	};
}

// A protocol peer with real stream semantics, but no executable, file or audio access.
function narrateFixture(t: TestContext) {
	let kills = 0;
	const exit = () => peer.emit("close");
	const peer = Object.assign(new EventEmitter(), {
		stdin: new PassThrough(), stdout: new PassThrough(), kill: () => { kills++; return exit(); },
	});
	const actions: string[] = [];
	peer.stdin.on("data", (chunk: Buffer) => actions.push(chunk.toString("utf8")));
	const app = mountRec(t, { spawnNarration: () => peer as unknown as ChildProcessByStdio<Writable, Readable, null> });
	const status = () => app.status("contextclip-narrate");
	const record = (type: string, extra = {}) => peer.stdout.write(JSON.stringify({ type, ...extra }) + "\n");
	t.after(exit);
	return { ...app, actions, status, record, peer, exit, kills: () => kills, start: async () => {
		app.setConsent(async (options) => options[1]);
		await app.run("", "narrate");
	} };
}

const HANDLED = { action: "handled" };
const CONTINUE = { action: "continue" };
const START = '{"action":"start"}\n';
const PAUSE = '{"action":"pause"}\n';
const CLOSE = '{"action":"close"}\n';

test("/narrate only launches after explicit TUI consent and cannot launch after shutdown", async (t) => {
	let launches = 0;
	const app = mountRec(t, { spawnNarration: () => { launches++; throw new Error("must not launch"); } });
	app.setConsent(async () => assert.fail("Not a TUI invocation"));
	app.ctx.mode = "rpc";
	await app.run("", "narrate");
	app.ctx.mode = "tui";
	await app.run("extra", "narrate");
	app.setConsent(async (options) => options[0]);
	await app.run("", "narrate");
	let decide!: (choice: string) => void;
	let approve!: string;
	app.setConsent((options) => new Promise((resolve) => { decide = resolve; approve = options[1]; }));
	const pending = app.run("", "narrate");
	await app.emit("session_shutdown");
	decide(approve);
	await pending;
	assert.equal(launches, 0);
	assert.equal(app.editor(), "draft");
	assert.equal(app.status("contextclip-narrate"), undefined);
});

test("Enter pauses once and keeps the staged attachment and late delta for the next Enter", async (t) => {
	const app = narrateFixture(t);
	const id = "0123456789abcdef0123456789abcdef";
	writeRecording(app.root, id, { state: "finalized" });
	await app.run(`attach ${id}`);
	await app.start();
	assert.match(app.status()!, /Starting.*Alt\+N.*Alt\+J/);
	assert.deepEqual(app.actions, []);
	app.record("ready");
	app.record("listening");
	assert.match(app.status()!, /Listening/);
	app.setEditor("  draft  ");
	assert.deepEqual(app.submit(), HANDLED);
	assert.equal(app.editor(), "draft"); // public Pi input is already normalized
	assert.match(app.status()!, /Finishing/);
	assert.deepEqual(app.actions, [START, PAUSE]);
	assert.deepEqual(app.submit(), HANDLED);
	assert.equal(app.editor(), "draft");
	app.setEditor("draft edited suffix", "draft edited".length);
	app.record("text", { text: "última" });
	assert.equal(app.editor(), "draft edited última suffix");
	app.record("paused");
	assert.match(app.status()!, /Paused.*Enter/);
	assert.deepEqual(app.actions, [START, PAUSE]);
	const sent = app.submit() as { action: string; text: string };
	assert.equal(sent.action, "transform");
	assert.match(sent.text, /draft edited última suffix/);
	assert.match(sent.text, /<contextclip-recording id="0123456789abcdef0123456789abcdef"/);
	assert.deepEqual(app.actions, [START, PAUSE, CLOSE]);
	assert.equal(app.status(), undefined);
	app.record("text", { text: "late" });
	assert.equal(app.editor(), "");
	assert.deepEqual(app.submit(), undefined);
});

test("/narrate consumes only ordinary interactive submissions, including before listening", async (t) => {
	const app = narrateFixture(t);
	await app.start();
	app.record("ready");
	for (const data of [
		{ source: "interactive", text: "/skill:example" },
		{ source: "rpc", text: "remote" },
		{ source: "extension", text: "injected" },
		{ source: "interactive", text: "queued", streamingBehavior: "followUp" },
	]) assert.deepEqual(app.emit("input", data), CONTINUE);
	app.ctx.mode = "rpc";
	assert.deepEqual(app.emit("input", { source: "interactive", text: "remote" }), CONTINUE);
	app.ctx.mode = "tui";
	assert.deepEqual(app.actions, [START]);
	// Pi may have an edit already present when another extension delays input dispatch.
	app.setEditor("new edit");
	assert.deepEqual(app.emit("input", { source: "interactive", text: "old draft" }), HANDLED);
	assert.equal(app.editor(), "new edit");
	assert.deepEqual(app.actions, [START, PAUSE]);
	app.record("listening");
	app.record("text", { text: "settled" });
	app.record("paused");
	assert.equal(app.editor(), "new edit settled");
	assert.deepEqual(app.submit(), CONTINUE);
	assert.deepEqual(app.actions, [START, PAUSE, CLOSE]);
});

test("Alt+N pauses even with no input hook, resumes in place, and Alt+J closes without late writes", async (t) => {
	const app = narrateFixture(t);
	app.setEditor("");
	await app.start();
	assert.equal(app.submit(), undefined);
	await app.shortcut("alt+n"); // pause before ready must not turn on the mic
	app.record("ready");
	assert.deepEqual(app.actions, []);
	assert.match(app.status()!, /Paused/);
	await app.shortcut("alt+n");
	app.record("listening");
	app.peer.stdout.write(Buffer.from('{"type":"text","text":"caf'));
	app.peer.stdout.write(Buffer.from([0xc3]));
	app.peer.stdout.write(Buffer.concat([Buffer.from([0xa9]), Buffer.from('"}\n')]));
	assert.equal(app.editor(), "café");
	await app.shortcut("alt+n");
	await app.shortcut("alt+n"); // still draining: never queue a resume
	app.record("text", { text: "first" });
	app.record("paused");
	await app.shortcut("alt+n");
	app.record("listening");
	app.record("text", { text: "second" });
	await app.shortcut("alt+j");
	app.record("text", { text: "late" });
	assert.equal(app.editor(), "café first second");
	assert.equal(app.status(), undefined);
	assert.deepEqual(app.actions, [START, PAUSE, START, CLOSE]);
});

test("dictation rejects invalid or out-of-order records and closes on errors or shutdown", async (t) => {
	for (const record of ['["ready"]', '{"type":"text","text":"early"}', '{"type":"text","text":4}',
		'{"type":"text","text":"unsafe\\u001b[201~"}', '{"type":"partial","text":"guess"}']) {
		const app = narrateFixture(t);
		await app.start();
		app.record("ready");
		if (!record.includes("early")) app.record("listening");
		app.peer.stdout.write(record + "\n");
		assert.deepEqual(app.notifications.at(-1), ["Invalid response from ContextClip dictation.", "warning"]);
		assert.deepEqual(app.actions, [START, CLOSE]);
		assert.equal(app.status(), undefined);
		assert.equal(app.editor(), "draft");
	}
	const app = narrateFixture(t);
	await app.start();
	app.record("ready");
	app.record("error", { message: "Local Whisper is unavailable." });
	assert.deepEqual(app.notifications.at(-1), ["Dictation stopped: Local Whisper is unavailable.", "warning"]);
	assert.equal(app.status(), undefined);
	assert.deepEqual(app.actions, [START, CLOSE]);
	const quitting = narrateFixture(t);
	await quitting.start();
	quitting.record("ready");
	quitting.record("listening");
	const shutdown = quitting.emit("session_shutdown");
	quitting.record("text", { text: "discarded" });
	quitting.exit();
	await shutdown;
	assert.deepEqual(quitting.actions, [START, CLOSE]);
	assert.equal(quitting.status(), undefined);
	assert.equal(quitting.editor(), "draft");
});

test("EOF disconnects dictation; an old or silent executable never receives start", async (t) => {
	const app = narrateFixture(t);
	await app.start();
	app.record("ready");
	app.record("listening");
	const eof = once(app.peer.stdout, "end");
	app.peer.stdout.end();
	await eof;
	assert.deepEqual(app.notifications.at(-1), ["ContextClip dictation disconnected.", "warning"]);
	assert.deepEqual(app.actions, [START, CLOSE]);
	assert.equal(app.status(), undefined);
	app.exit();

	t.mock.timers.enable({ apis: ["setTimeout"] });
	const old = narrateFixture(t);
	await old.start();
	t.mock.timers.tick(5000);
	assert.deepEqual(old.notifications.at(-1), ["Dictation did not start. Check that ContextClip is up to date.", "warning"]);
	assert.deepEqual(old.actions, []);
	assert.equal(old.status(), undefined);
	t.mock.timers.tick(1000);
	assert.equal(old.kills(), 1);
	assert.equal(old.editor(), "draft");
});

test("shutdown sends close and EOF and waits for a real offline child to exit", { timeout: 5000 }, async (t) => {
	let started!: Promise<void>;
	let result: [number | null, string | null] | undefined;
	const app = mountRec(t, { spawnNarration: () => {
		const child = spawn(process.execPath, ["-e", `
			let requests = '';
			process.stdin.on('data', chunk => {
				requests += chunk;
				if (requests === ${JSON.stringify(START)}) process.stdout.write('{"type":"listening"}\\n');
			});
			process.stdin.on('end', () => {
				process.exitCode = requests === ${JSON.stringify(START + CLOSE)} ? 0 : 1;
			});
			process.stdout.write('{"type":"ready"}\\n');
		`], { stdio: ["pipe", "pipe", "ignore"] });
		t.after(() => { if (child.exitCode === null && child.signalCode === null) child.kill(); });
		started = new Promise((resolve) => {
			let stdout = "";
			child.stdout.on("data", (chunk: Buffer) => {
				stdout += chunk.toString("utf8");
				if (stdout.endsWith('{"type":"listening"}\n')) resolve();
			});
		});
		child.once("close", (code, signal) => { result = [code, signal]; });
		return child;
	} });
	app.setConsent(async (options) => options[1]);
	await app.run("", "narrate");
	await started;
	await app.emit("session_shutdown");
	assert.deepEqual(result, [0, null]);
	assert.deepEqual(app.notifications, []);
	assert.equal(app.status("contextclip-narrate"), undefined);
	assert.equal(app.editor(), "draft");
});

test("/rec prune requests one local confirmation and never attaches while it is pending", async (t) => {
	let requests = 0;
	let getRootCalls = 0;
	let finish!: (value: { id: string; approved: true; prune: { removed: number; skipped: number; failed: number } }) => void;
	const app = mountRec(t, {
		libraryRoot: () => { getRootCalls++; return app.root; },
		requestPrune: () => {
			requests++;
			return new Promise((resolve) => { finish = resolve; });
		},
		requestRecording: async () => assert.fail("Prune must not request recording"),
	});
	await app.run("prune C:\\other");
	assert.deepEqual(app.notifications.pop(), ["Usage: /rec prune (no arguments)", "warning"]);
	assert.equal(requests, 0);

	const pending = app.run("prune");
	assert.equal(requests, 1);
	assert.equal(app.status(), "⏳ Review permanent deletion in ContextClip…");
	await app.run("attach");
	await app.run("prune");
	assert.equal(requests, 1);
	assert.equal(getRootCalls, 0);
	assert.equal(app.editor(), "draft");
	finish({ id: "p", approved: true, prune: { removed: 1, skipped: 2, failed: 1 } });
	await pending;
	assert.equal(app.status(), undefined);
	assert.deepEqual(app.notifications.at(-1), ["Prune: 1 removed, 2 skipped, 1 failed (may be partially deleted). Check ContextClip.", "warning"]);
});

test("/rec prune refuses to run while Pi is watching or has staged an attachment", async (t) => {
	const app = mountRec(t, {
		requestRecording: async () => ({ id: "r", approved: true }),
		waitForNewRecording: () => new Promise(() => {}),
		requestPrune: async () => assert.fail("Do not request prune while in use"),
	});
	await app.run("");
	await app.run("prune");
	assert.deepEqual(app.notifications.at(-1), ["Finish the recording or run /rec clear before pruning.", "warning"]);
	await app.run("clear");
	const id = "0123456789abcdef0123456789abcdef";
	writeRecording(app.root, id, { state: "finalized" });
	await app.run(`attach ${id}`);
	await app.run("prune");
	assert.deepEqual(app.notifications.at(-1), ["Send or detach the staged recording with /rec clear before pruning.", "warning"]);
	assert.equal(listFinalizedIds(app.root)[0]?.id, id);
	assert.equal((app.input() as { action: string }).action, "transform");
});

test("Alt+R and /rec open desktop setup; Pi shows no Rec button", async (t) => {
	const requests: RequestRecordingOptions[] = [];
	const rec = mountRec(t, {
		requestRecording: async (request) => {
			requests.push(request);
			return { id: "1", approved: false };
		},
	});
	rec.emit("session_start");
	assert.equal(rec.widgets.has("contextclip-rec"), false);

	await rec.shortcut();
	await rec.run("  ");
	const expected = { mode: "setup", description: "Recording for chat", client: "pi" };
	assert.deepEqual(requests, [expected, expected]);
	assert.deepEqual(rec.notifications, Array(2).fill(["Capture setup canceled.", "info"]));
	assert.equal(rec.status(), undefined);
	assert.deepEqual(rec.input(), { action: "continue" });
});

test("direct arguments and aliases retain their request modes and descriptions", async (t) => {
	const requests: RequestRecordingOptions[] = [];
	const rec = mountRec(t, {
		requestRecording: async (request) => {
			requests.push(request);
			return { id: "1", approved: false };
		},
	});
	for (const [aliases, mode, description] of [
		["video screen", "selected", "Screen recording for chat"],
		["audio mic voice", "audio_mic", "Audio voice note for chat"],
		["audio+sys both meeting", "audio_mic_and_system", "Audio recording (mic + system) for chat"],
		["system sys", "audio_system", "System audio recording for chat"],
	]) {
		for (const alias of aliases.split(" ")) {
			await rec.run(alias);
			assert.deepEqual(requests.splice(0), [{ mode, description, client: "pi" }]);
			assert.deepEqual(rec.notifications.splice(0), [["Recording request declined.", "warning"]]);
			assert.equal(rec.status(), undefined);
		}
	}
	await rec.run("setup");
	assert.deepEqual(requests, []);
	assert.deepEqual(rec.notifications, [[
		"Usage: /rec [video|audio|mic|audio+sys|system|attach [id]|show|clear|ready|prune]", "warning",
	]]);
});

test("ready skips the transcript wait and a live watch blocks another start", async (t) => {
	const id = "cccccccccccccccccccccccccccccccc";
	let calls = 0;
	const rec = mountRec(t, {
		requestRecording: async () => { calls++; return { id: "1", approved: true }; },
		waitForNewRecording: async (root) => loadRecording(root, id),
	});
	writeRecording(rec.root, id, { title: "No transcript yet" });
	await rec.run("audio");
	assert.match(rec.status() ?? "", /Waiting for Whisper/);
	await rec.run("video");
	assert.equal(calls, 1);
	await rec.run("ready");
	await new Promise<void>((resolve) => setImmediate(resolve));
	assert.deepEqual(rec.notifications, [
		["Recording started — stop it when ready and results will be staged into your chat box.", "info"],
		["Already waiting for an active recording. Stop it in ContextClip, or run /rec clear.", "warning"],
		["Attaching recording immediately. Missing: transcript and overview grids.", "info"],
		['Attached "No transcript yet" — press Enter to send or /rec clear to detach.', "info"],
	]);
	assert.equal(rec.status(), undefined);
	assert.match((rec.input() as { text: string }).text, /<contextclip-recording/);
});

const recordingId = "dddddddddddddddddddddddddddddddd";
const whisperStatus = "⏳ Waiting for Whisper transcript (/rec ready to skip)…";
const stagedHint = "   Enter: send · /rec show: view · /rec clear: detach";
const nextTurn = () => new Promise<void>((resolve) => setImmediate(resolve));

function clickStagedAction(rec: ReturnType<typeof mountRec>, label: "[✕]" | "[View]") {
	type Component = {
		render: (width: number) => string[];
		handleMouse: (event: { type: string; button: string; x: number; y: number; width: number }) => unknown;
	};
	const factories = Array.from(rec.widgets.values()).filter((value) => typeof value === "function");
	assert.equal(factories.length, 1, "staging installs one clickable component");
	const component = (factories[0] as (tui: unknown, theme: unknown) => Component)(
		{}, { fg: (_color: string, text: string) => text },
	);
	const width = 80;
	const lines = component.render(width);
	const y = lines.findIndex((line) => line.includes(label));
	assert.notEqual(y, -1, `Missing visible action: ${label}`);
	const x = lines[y]!.indexOf(label);
	assert.deepEqual(component.handleMouse({ type: "click", button: "left", x, y, width }), { handled: true });
}

for (const detach of ["click", "alt+x", "clear"]) {
	test(`detach with ${detach} clears a staged recording and aborts the current watch`, async (t) => {
		t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
		let watchSignal: AbortSignal | undefined;
		let finishWatch!: () => void;
		const rec = mountRec(t, {
			requestRecording: async () => ({ id: "1", approved: true }),
			waitForNewRecording: (root, _baseline, options) => {
				watchSignal = options?.signal;
				return new Promise((resolve) => { finishWatch = () => resolve(loadRecording(root, recordingId)); });
			},
		});
		writeRecording(rec.root, recordingId, { screenshot: true });
		await rec.run("attach");
		await rec.run("video");
		assert.equal(rec.status(), recStatus);
		assert.ok(watchSignal && !watchSignal.aborted);
		if (detach === "click") clickStagedAction(rec, "[✕]");
		else if (detach === "clear") await rec.run("clear");
		else await rec.shortcut(detach);
		assert.equal(watchSignal.aborted, true);
		assert.equal(rec.status(), undefined);
		assert.equal(rec.widgets.size, 0);
		assert.deepEqual(rec.notifications.at(-1), ["Detached staged ContextClip recording.", "info"]);
		finishWatch();
		await nextTurn();
		assert.equal(rec.status(), undefined);
		assert.equal(rec.widgets.size, 0);
		assert.equal(rec.editor(), "draft");
		assert.deepEqual(rec.input(), { action: "continue" });
	});
}

for (const view of ["click", "alt+w", "show"]) {
	test(`view with ${view} displays the staged data locally without consuming it`, async (t) => {
		const rec = mountRec(t, {}, view !== "show");
		writeRecording(rec.root, recordingId, {
			title: "Checkout bug", transcriptText: "Review checkout", screenshot: true, events: true, systemAudio: true,
			audio: ["microphone", "system"],
		});
		await rec.run("attach");
		const initialWidgets = Array.from(rec.widgets.entries());
		assert.ok(initialWidgets.length > 0);
		assert.deepEqual(rec.emit("input", { text: "/rec show" }), { action: "continue" });

		if (view === "click") clickStagedAction(rec, "[View]");
		else if (view === "show") await rec.run("show");
		else await rec.shortcut(view);
		await nextTurn();

		const dir = path.join(rec.root, recordingId);
		const attachment = [
			`<contextclip-recording id="${recordingId}" media="video" title="Checkout bug" duration="00:15">`,
			"Interpret this recording with the interpret-recordings skill.",
			'target: monitor "Monitor 1" (1920x1080)',
			`video: ${path.join(dir, "video.mp4")}`,
			`narration_wav: ${path.join(dir, "narration.wav")}`,
			`system_wav: ${path.join(dir, "system.wav")}`,
			"screenshots_attached_as_images: #1 @ 00:15 (10,20 100x80)",
			"transcript:",
			"[00:00 microphone] Review checkout",
			"input_events:",
			"[00:01] click(left @ 300,200)",
			"[00:02] key(Ctrl+S)",
			"</contextclip-recording>",
		].join("\n");
		assert.deepEqual(rec.previews, [[
			"Attached ContextClip recording (preview only; edits are discarded)",
			`${attachment}\n\nAudio sources: microphone, system\nAttached screenshots: 1\n${path.join(dir, "screenshots", "1.png")}\nAttached overview grids: 0`,
		]]);
		assert.deepEqual(Array.from(rec.widgets.entries()), initialWidgets);
		assert.equal(rec.status(), undefined);
		assert.equal(rec.editor(), "draft");
		assert.deepEqual(rec.input(), {
			action: "transform",
			text: `draft\n\n${attachment}`,
			images: [{ type: "image", data: PNG_1X1.toString("base64"), mimeType: "image/png" }],
		});
		assert.equal(rec.widgets.size, 0);
	});
}

test("/rec stages up to three ordered JPEG grids with six screenshots, and View lists their ranges", async (t) => {
	const rec = mountRec(t, {});
	writeRecording(rec.root, recordingId, { keyframes: "ready", screenshot: true });
	const dir = path.join(rec.root, recordingId);
	writeOverview(dir, [4, 2, 1, 3]);
	const shots = path.join(dir, "screenshots");
	for (let n = 2; n <= 7; n++) {
		fs.writeFileSync(path.join(shots, `${n}.png`), PNG_1X1);
		fs.writeFileSync(path.join(shots, `${n}.json`), JSON.stringify({
			number: n, media_time_ms: n * 1_000, region: { x: 10, y: 20, width: 100, height: 80 },
		}));
	}
	fs.mkdirSync(path.join(dir, "keyframes"));
	fs.writeFileSync(path.join(dir, "keyframes", "1.jpg"), gridBytes(99));

	await rec.run("attach");
	clickStagedAction(rec, "[View]");
	await nextTurn();
	const ranges = "page 1: 00:00–00:29; page 2: 00:30–00:59; page 3: 01:00–01:29";
	assert.ok(rec.previews[0]?.[1].includes(`\nAttached overview grids: 3 (${ranges})`));
	assert.ok(rec.previews[0]?.[1].includes("\nAttached screenshots: 6\n"));
	assert.match(String(rec.widgets.get("contextclip")), /6 screenshots/);
	const input = rec.input() as { action: string; text: string; images?: ImageAttachment[] };
	assert.equal(input.action, "transform");
	assert.deepEqual(input.images, [
		...Array(6).fill({ type: "image", data: PNG_1X1.toString("base64"), mimeType: "image/png" }),
		gridImage(1), gridImage(2), gridImage(3),
	]);
	assert.ok(input.text.includes(`\nOverview grids (tiles labelled mm:ss): ${ranges}\n`));
	assert.ok(input.text.includes("\nAttached 3 of 4 indexed overview pages; request other pages with get_overview(id, page).\n"));
	assert.match(input.text, /For details, use get_frames or get_clip\./);
	assert.doesNotMatch(input.text, /#7 @|page 4:|keyframes\//);
});

test("/rec context names the shared interpretation skill exactly once for video and audio", async (t) => {
	const rec = mountRec(t, {});
	for (const video of [true, false]) {
		writeRecording(rec.root, recordingId, { video, source: video ? "monitor" : "audio only" });
		await rec.run("attach");
		const input = rec.input() as { action: string; text: string };
		assert.equal(input.action, "transform");
		assert.deepEqual(input.text.split("\n").filter((line) => line.includes("interpret-recordings")), [
			"Interpret this recording with the interpret-recordings skill.",
		]);
	}
});

for (const indexCase of ["invalid JSON", "invalid schema", "file traversal", "outside overview directory"]) {
	test(`/rec attach ignores ${indexCase} in overview data`, async (t) => {
		const rec = mountRec(t, {});
		writeRecording(rec.root, recordingId, { keyframes: "ready" });
		const dir = path.join(rec.root, recordingId);
		if (indexCase === "outside overview directory") {
			const outside = path.join(rec.root, "outside");
			writeOverview(outside, [1]);
			fs.symlinkSync(path.join(outside, "overview"), path.join(dir, "overview"), "junction");
		} else {
			const [page] = writeOverview(dir, [1]);
			fs.writeFileSync(path.join(rec.root, "outside.jpg"), gridBytes(99));
			const content = indexCase === "invalid JSON" ? "{"
				: indexCase === "invalid schema" ? '{"version":1,"pages":null}'
				: JSON.stringify({ version: 1, pages: [{ ...page, file: "../../outside.jpg" }] });
			fs.writeFileSync(path.join(dir, "overview", "index.json"), content);
		}
		await rec.run("attach");
		const input = rec.input() as { action: string; text: string; images?: ImageAttachment[] };
		assert.equal(input.action, "transform");
		assert.equal(input.images, undefined);
		assert.deepEqual(input.text.split("\n").filter((line) => /overview/i.test(line)), [
			indexCase.startsWith("invalid") ? "Overview grids unavailable: invalid overview index."
				: "No overview grids could be attached.",
		]);
	});
}

test("/rec show explains when there is no attachment and rejects extra arguments without changing it", async (t) => {
	const rec = mountRec(t, {});
	await rec.run("show");
	assert.deepEqual(rec.notifications.pop(), ["No staged ContextClip recording.", "info"]);
	assert.equal(rec.widgets.size, 0);
	assert.deepEqual(rec.input(), { action: "continue" });

	writeRecording(rec.root, recordingId);
	await rec.run("attach");
	const initialWidgets = Array.from(rec.widgets.entries());
	await rec.run("show extra");
	assert.deepEqual(rec.notifications.pop(), ["Usage: /rec show (no arguments)", "warning"]);
	assert.deepEqual(rec.previews, []);
	assert.deepEqual(Array.from(rec.widgets.entries()), initialWidgets);
	assert.equal(rec.status(), undefined);
	assert.equal(rec.editor(), "draft");
	assert.equal((rec.input() as { action: string }).action, "transform");
});

for (const source of ["system", "application"]) {
	test(`/rec waits after finalize for ${source} transcription and attaches it only on Enter`, async (t) => {
		t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
		const rec = mountRec(t, { requestRecording: async () => ({ id: "1", approved: true }) });
		const video = source === "application";
		const target = video ? "window: Demo" : "audio only (system)";
		const media = video ? "video" : "audio";
		const dir = path.join(rec.root, recordingId);
		const writePackage = (state: "recording" | "finalized") => writeRecording(rec.root, recordingId, {
			state, source: target, audio: [source], video, narration: false, systemAudio: !video,
		});
		writePackage("recording");
		if (video) fs.writeFileSync(path.join(dir, "loopback.wav"), "RIFF....WAVE");
		await rec.run(video ? "" : "system");
		assert.equal(rec.status(), "● REC (stop in ContextClip to attach to chat)");
		assert.deepEqual(rec.input(), { action: "continue" });
		assert.equal(rec.widgets.get("contextclip"), undefined);

		writePackage("finalized");
		t.mock.timers.tick(300);
		await nextTurn();
		assert.equal(rec.status(), whisperStatus);
		assert.deepEqual(rec.input(), { action: "continue" });
		assert.equal(rec.widgets.get("contextclip"), undefined);

		fs.writeFileSync(path.join(dir, "transcript.json"), JSON.stringify({
			segments: [{ start_ms: 2_000, end_ms: 3_000, source, text: "Recorded speech" }],
		}));
		t.mock.timers.tick(250);
		await nextTurn();
		assert.equal(rec.status(), undefined);
		assert.equal(rec.editor(), "draft");
		assert.deepEqual(rec.notifications.at(-1), ['Attached "Demo" — press Enter to send or /rec clear to detach.', "info"]);
		assert.deepEqual(rec.widgets.get("contextclip"), [
			`📎 ContextClip staged: "Demo" (00:15 · ${media} · transcript) [id: dddddddd…]`,
			stagedHint,
		]);
		assert.deepEqual(rec.input(), {
			action: "transform",
			text: [
				"draft\n",
				`<contextclip-recording id="${recordingId}" media="${media}" title="Demo" duration="00:15">`,
				"Interpret this recording with the interpret-recordings skill.",
				`target: ${target}`,
				video ? `video: ${path.join(dir, "video.mp4")}` : `system_wav: ${path.join(dir, "system.wav")}`,
				"transcript:",
				`[00:02 ${source}] Recorded speech`,
				"</contextclip-recording>",
			].join("\n"),
			images: undefined,
		});
		assert.equal(rec.widgets.get("contextclip"), undefined);
		assert.deepEqual(rec.input(), { action: "continue" });
	});
}

test("/rec attach keeps all video transcript sources in the attachment without changing the draft", async (t) => {
	const rec = mountRec(t, {});
	writeRecording(rec.root, recordingId);
	fs.writeFileSync(path.join(rec.root, recordingId, "transcript.json"), JSON.stringify({
		segments: [
			{ start_ms: 0, end_ms: 1_000, source: "system", text: "System speech" },
			{ start_ms: 1_000, end_ms: 2_000, source: "microphone", text: "My narration" },
			{ start_ms: 2_000, end_ms: 3_000, source: "application", text: "Application speech" },
			{ start_ms: 3_000, end_ms: 4_000, source: "microphone", text: " [BLANK_AUDIO] " },
		],
	}));
	await rec.run(`attach ${recordingId}`);
	assert.equal(rec.editor(), "draft");
	assert.equal(rec.status(), undefined);
	assert.deepEqual(rec.notifications, [['Attached "Demo" — press Enter to send or /rec clear to detach.', "info"]]);
	assert.deepEqual(rec.widgets.get("contextclip"), [
		'📎 ContextClip staged: "Demo" (00:15 · video · transcript) [id: dddddddd…]',
		stagedHint,
	]);
	const input = rec.input() as { action: string; text: string };
	assert.equal(input.action, "transform");
	assert.match(input.text, /^draft\n\n<contextclip-recording /);
	assert.match(input.text, /\ntranscript:\n\[00:00 system\] System speech\n\[00:01 microphone\] My narration\n\[00:02 application\] Application speech\n<\/contextclip-recording>$/);
	assert.equal(rec.widgets.get("contextclip"), undefined);
});

for (const exit of ["ready", "timeout", "no audio file"]) {
	test(`/rec stages without a transcript on ${exit}`, async (t) => {
		t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
		const rec = mountRec(t, {
			requestRecording: async () => ({ id: "1", approved: true }),
			waitForNewRecording: async (root) => loadRecording(root, recordingId),
			transcriptWaitMs: 250,
		});
		writeRecording(rec.root, recordingId, { audio: ["system"], narration: false });
		const loopback = path.join(rec.root, recordingId, "loopback.wav");
		if (exit === "no audio file") fs.mkdirSync(loopback);
		else fs.writeFileSync(loopback, "RIFF....WAVE");
		await rec.run("video");
		if (exit !== "no audio file") {
			assert.equal(rec.status(), whisperStatus);
			assert.deepEqual(rec.input(), { action: "continue" });
			assert.equal(rec.widgets.get("contextclip"), undefined);
			if (exit === "ready") {
				await rec.run("ready");
			} else {
				t.mock.timers.tick(249);
				await nextTurn();
				assert.equal(rec.status(), whisperStatus);
				t.mock.timers.tick(1);
			}
			await nextTurn();
		}
		assert.equal(rec.status(), undefined);
		assert.equal(rec.editor(), "draft");
		assert.deepEqual(rec.notifications.slice(1), [
			...(exit === "ready" ? [["Attaching recording immediately. Missing: transcript and overview grids.", "info"]] : []),
			['Attached "Demo" — press Enter to send or /rec clear to detach.', "info"],
		]);
		assert.deepEqual(rec.widgets.get("contextclip"), [
			'📎 ContextClip staged: "Demo" (00:15 · video) [id: dddddddd…]',
			stagedHint,
		]);
		const input = rec.input() as { action: string; text: string };
		assert.equal(input.action, "transform");
		assert.match(input.text, /^draft\n\n<contextclip-recording /);
		assert.doesNotMatch(input.text, /transcript:|loopback\.wav/);
		assert.equal(rec.widgets.get("contextclip"), undefined);
	});
}

test("cancel detaches an in-flight request without letting its late approval restart the watch", async (t) => {
	const unfinalizedId = "cccccccccccccccccccccccccccccccc";
	let approve!: (reply: { id: string; approved: boolean }) => void;
	let requests = 0;
	let watches = 0;
	const rec = mountRec(t, {
		requestRecording: () => {
			requests++;
			return new Promise((resolve) => { approve = resolve; });
		},
		waitForNewRecording: async () => { watches++; return undefined; },
	});
	writeRecording(rec.root, unfinalizedId, { state: "recording" });

	await rec.run(`attach ${unfinalizedId}`);
	await rec.run("attach ../../etc/passwd");
	assert.deepEqual(rec.notifications.splice(0), [
		[`Recording ${unfinalizedId} not found or not finalized.`, "warning"],
		["Recording ../../etc/passwd not found or not finalized.", "warning"],
	]);
	assert.deepEqual(rec.input(), { action: "continue" });

	const pending = rec.run("video");
	assert.equal(requests, 1);
	assert.equal(rec.status(), "⏳ Starting recording in ContextClip…");
	await rec.run("system");
	await rec.run("cancel");
	await rec.run("audio");
	assert.equal(requests, 1);
	approve({ id: "1", approved: true });
	await pending;
	assert.equal(watches, 0);
	assert.equal(rec.status(), undefined);
	assert.deepEqual(rec.input(), { action: "continue" });
	assert.deepEqual(rec.notifications, [
		["A recording setup or request is already open in ContextClip.", "warning"],
		["Detached staged ContextClip recording.", "info"],
		["A recording setup or request is already open in ContextClip.", "warning"],
	]);
});

test("a failed request clears the transient status and releases the next request", async (t) => {
	let requests = 0;
	const rec = mountRec(t, {
		requestRecording: async () => {
			if (++requests === 1) throw new Error("App unavailable");
			return { id: "2", approved: false };
		},
		waitForNewRecording: async () => assert.fail("A failed setup must not watch for recordings"),
	});
	await rec.run("audio");
	await rec.run("video");
	assert.equal(requests, 2);
	assert.equal(rec.status(), undefined);
	assert.deepEqual(rec.input(), { action: "continue" });
	assert.deepEqual(rec.notifications, [
		["Recording not started: App unavailable", "warning"],
		["Recording request declined.", "warning"],
	]);
});

const recStatus = "● REC (stop in ContextClip to attach to chat)";
const oldId = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

function statusFile(root: string): string {
	return path.join(root, ".status", "current.json");
}

function writeStatus(root: string, status: Record<string, unknown> | string) {
	fs.mkdirSync(path.join(root, ".status"), { recursive: true });
	fs.writeFileSync(statusFile(root), typeof status === "string" ? status : JSON.stringify({
		version: 1, recording_id: recordingId, step: null, updated_unix_ms: 1, ...status,
	}));
}

async function advance(t: TestContext, ms: number, step = 250) {
	for (let elapsed = 0; elapsed < ms; elapsed += step) {
		t.mock.timers.tick(Math.min(step, ms - elapsed));
		await nextTurn();
	}
}

for (const exit of ["ready", "failed", "skipped", undefined] as const) {
	test(`/rec waits for pending grids independently of the transcript and stages when status becomes ${exit}`, async (t) => {
		t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
		const rec = mountRec(t, {
			requestRecording: async () => ({ id: "1", approved: true }),
			transcriptWaitMs: 250,
		});
		writeRecording(rec.root, recordingId, { state: "recording" });
		await rec.run("video");
		writeRecording(rec.root, recordingId, { keyframes: "pending", transcriptText: "Narration already done" });
		await advance(t, 750);
		assert.equal(rec.status(), "⏳ ContextClip: Waiting for overview grids (/rec ready to skip)…");
		assert.deepEqual(rec.input(), { action: "continue" });
		assert.equal(rec.widgets.size, 0);

		// App terminal status does not supersede explicit pending grid metadata.
		writeStatus(rec.root, { state: "done" });
		await advance(t, 250);
		assert.deepEqual(rec.input(), { action: "continue" });
		assert.equal(rec.editor(), "draft");

		if (exit !== undefined) writeOverview(path.join(rec.root, recordingId), [1]);
		writeRecording(rec.root, recordingId, { keyframes: exit, transcriptText: "Narration already done" });
		await advance(t, 250);
		assert.equal(rec.status(), undefined);
		assert.equal(rec.editor(), "draft");
		const input = rec.input() as { action: string; text: string; images?: ImageAttachment[] };
		assert.equal(input.action, "transform");
		assert.deepEqual(input.images, exit === "ready" ? [gridImage(1)] : undefined);
		assert.match(input.text, /\n\[00:00 microphone\] Narration already done\n/);
		const gridLines = input.text.split("\n").filter((line) => line.startsWith("Overview grids"));
		assert.deepEqual(gridLines, exit === "ready" ? ["Overview grids (tiles labelled mm:ss): page 1: 00:00–00:29"]
			: exit ? [`Overview grids unavailable: extraction ${exit}.`] : []);
	});
}

test("/rec still waits for a transcript if the overview finishes first", async (t) => {
	t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
	const rec = mountRec(t, { requestRecording: async () => ({ id: "1", approved: true }) });
	writeRecording(rec.root, recordingId, { state: "recording" });
	await rec.run("video");
	writeRecording(rec.root, recordingId, { keyframes: "pending" });
	await advance(t, 500);

	writeOverview(path.join(rec.root, recordingId), [1]);
	writeRecording(rec.root, recordingId, { keyframes: "ready" });
	await advance(t, 250);
	assert.equal(rec.status(), whisperStatus);
	assert.deepEqual(rec.input(), { action: "continue" });
	assert.equal(rec.widgets.size, 0);
	assert.equal(rec.editor(), "draft");

	writeRecording(rec.root, recordingId, { keyframes: "ready", transcriptText: "Transcript done" });
	await advance(t, 250);
	assert.equal(rec.status(), undefined);
	assert.equal(rec.editor(), "draft");
	const input = rec.input() as { action: string; text: string; images?: ImageAttachment[] };
	assert.equal(input.action, "transform");
	assert.match(input.text, /\n\[00:00 microphone\] Transcript done\n/);
	assert.deepEqual(input.images, [gridImage(1)]);
});

for (const missing of ["transcript and overview grids", "overview grids", "transcript"]) {
	test(`/rec ready immediately stages what exists and reports missing ${missing}`, async (t) => {
		t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
		const rec = mountRec(t, { requestRecording: async () => ({ id: "1", approved: true }) });
		writeRecording(rec.root, recordingId, { state: "recording" });
		await rec.run("video");
		writeRecording(rec.root, recordingId, {
			keyframes: "pending",
			transcriptText: missing === "overview grids" ? "Already transcribed" : undefined,
			screenshot: true,
		});
		writeStatus(rec.root, { state: "processing", step: "Extracting overview" });
		await advance(t, 500);
		assert.equal(rec.status(), "⏳ ContextClip: Extracting overview (/rec ready to skip)…");
		assert.deepEqual(rec.input(), { action: "continue" });
		// A grid published just before the command must be picked up on its final refresh.
		if (missing === "transcript") writeOverview(path.join(rec.root, recordingId), [1]);
		await rec.run("ready");
		await nextTurn();
		assert.equal(rec.status(), undefined);
		assert.deepEqual(rec.notifications.slice(1), [
			[`Attaching recording immediately. Missing: ${missing}.`, "info"],
			['Attached "Demo" — press Enter to send or /rec clear to detach.', "info"],
		]);
		assert.equal(rec.editor(), "draft");
		const input = rec.input() as { action: string; text: string; images?: ImageAttachment[] };
		assert.equal(input.action, "transform");
		assert.deepEqual(input.images, [
			{ type: "image", data: PNG_1X1.toString("base64"), mimeType: "image/png" },
			...(missing === "transcript" ? [gridImage(1)] : []),
		]);
		assert.equal(rec.widgets.size, 0);
	});
}

test("status parsing ignores legacy live_text", (t) => {
	const rec = mountRec(t, {});
	writeStatus(rec.root, { state: "processing", step: "Finishing recording", live_text: "Old app caption" });
	assert.deepEqual(readAppStatus(rec.root), {
		recordingId, state: "processing", step: "Finishing recording",
	});
});

test("no live text widget appears while recording, but the app processing step still appears", async (t) => {
	t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
	const rec = mountRec(t, { requestRecording: async () => ({ id: "1", approved: true }) });
	writeRecording(rec.root, oldId);
	writeStatus(rec.root, { recording_id: oldId, state: "recording", live_text: "Old recording" });
	writeRecording(rec.root, recordingId, { state: "recording" });
	await rec.run("audio");
	await advance(t, 500);
	assert.equal(rec.widgets.size, 0);

	writeStatus(rec.root, { state: "recording", live_text: "Hola" });
	await advance(t, 250);
	assert.equal(rec.widgets.size, 0);
	assert.equal(rec.status(), recStatus);
	assert.equal(rec.editor(), "draft");
	assert.deepEqual(rec.input(), { action: "continue" });

	for (const bad of [
		'{"version":1,"state":"rec',
		"not json",
		JSON.stringify({ version: 2, recording_id: recordingId, state: "processing", step: "Future" }),
		JSON.stringify({ version: 1, recording_id: recordingId, state: "bogus", step: "Bogus" }),
		JSON.stringify({ version: 1, recording_id: "../x", state: "processing", step: "Bad id" }),
		"missing",
	]) {
		if (bad === "missing") fs.rmSync(statusFile(rec.root));
		else writeStatus(rec.root, bad);
		await advance(t, 250);
		assert.equal(rec.widgets.size, 0, bad);
		assert.equal(rec.status(), recStatus);
	}

	writeStatus(rec.root, { recording_id: oldId, state: "processing", step: "Another recording" });
	await advance(t, 250);
	assert.equal(rec.status(), recStatus);

	writeStatus(rec.root, { state: "processing", step: "Finishing recording", live_text: "Ignore me" });
	await advance(t, 250);
	assert.equal(rec.widgets.size, 0);
	assert.equal(rec.status(), "⏳ ContextClip: Finishing recording…");
	assert.equal(rec.editor(), "draft");
	assert.deepEqual(rec.input(), { action: "continue" });
	await rec.run("clear");
});

for (const end of ["clear", "session_shutdown"]) {
	test(`${end} stops following the status file`, async (t) => {
		t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
		const rec = mountRec(t, { requestRecording: async () => ({ id: "1", approved: true }) });
		writeRecording(rec.root, recordingId, { state: "recording" });
		await rec.run("audio");
		writeStatus(rec.root, { state: "recording" });
		await advance(t, 250);
		writeStatus(rec.root, { state: "processing", step: "Before detach" });
		await advance(t, 250);
		assert.equal(rec.status(), "⏳ ContextClip: Before detach…");

		if (end === "clear") await rec.run("clear");
		else rec.emit("session_shutdown");
		const statusAfterEnd = rec.status();
		assert.equal(statusAfterEnd, end === "clear" ? undefined : "⏳ ContextClip: Before detach…");

		writeStatus(rec.root, { state: "processing", step: "Too late" });
		await advance(t, 500);
		writeRecording(rec.root, recordingId, { transcriptText: "Too late" });
		writeStatus(rec.root, { state: "done" });
		await advance(t, 1_000);
		assert.equal(rec.widgets.size, 0);
		assert.equal(rec.status(), statusAfterEnd);
		assert.equal(rec.editor(), "draft");
		assert.deepEqual(rec.input(), { action: "continue" });
	});
}

for (const exit of ["done", "failed", "ready"]) {
	test(`after Stop the app step replaces the 12 s wait and ${exit} stages the video without sending`, async (t) => {
		t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
		const rec = mountRec(t, { requestRecording: async () => ({ id: "1", approved: true }) });
		writeRecording(rec.root, recordingId, { state: "recording" });
		await rec.run("video");
		writeStatus(rec.root, { state: "recording" });
		await advance(t, 250);

		writeRecording(rec.root, recordingId);
		writeStatus(rec.root, { state: "processing", step: "Transcribing 10%" });
		await advance(t, 500);
		assert.equal(rec.status(), "⏳ ContextClip: Transcribing 10% (/rec ready to skip)…");

		// A transcript written mid-processing is not staged until the app reports done.
		if (exit !== "failed") {
			fs.writeFileSync(path.join(rec.root, recordingId, "transcript.json"), JSON.stringify({
				segments: [{ start_ms: 0, end_ms: 1_000, source: "microphone", text: "Arregla el login" }],
			}));
		}
		await advance(t, 70_000);
		writeStatus(rec.root, "garbage");
		await advance(t, 500);
		writeStatus(rec.root, { state: "processing", step: "Transcribing 80%" });
		await advance(t, 250);
		assert.equal(rec.status(), "⏳ ContextClip: Transcribing 80% (/rec ready to skip)…");
		assert.equal(rec.widgets.get("contextclip"), undefined);
		assert.equal(rec.editor(), "draft");
		assert.deepEqual(rec.input(), { action: "continue" });

		if (exit === "ready") {
			await rec.run("ready");
			await nextTurn();
		} else {
			writeStatus(rec.root, { state: exit, step: exit === "failed" ? "Transcription failed" : null });
			await advance(t, 250);
		}
		const transcript = exit !== "failed";
		assert.equal(rec.status(), undefined);
		assert.equal(rec.editor(), "draft");
		assert.deepEqual(rec.notifications.slice(1), [
			...(exit === "ready" ? [["Attaching recording immediately. Missing: overview grids.", "info"]] : []),
			['Attached "Demo" — press Enter to send or /rec clear to detach.', "info"],
		]);
		assert.deepEqual(rec.widgets.get("contextclip"), [
			`📎 ContextClip staged: "Demo" (00:15 · video${transcript ? " · transcript" : ""}) [id: dddddddd…]`,
			stagedHint,
		]);
		const input = rec.input() as { action: string; text: string };
		assert.equal(input.action, "transform");
		assert.match(input.text, /^draft\n\n<contextclip-recording /);
		if (transcript) assert.match(input.text, /\n\[00:00 microphone\] Arregla el login\n/);
	});
}

test("without a status file for this recording, the transcript fallback keeps a generous safety timeout", async (t) => {
	t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
	const rec = mountRec(t, {
		requestRecording: async () => ({ id: "1", approved: true }),
		waitForNewRecording: async (root) => loadRecording(root, recordingId),
	});
	writeRecording(rec.root, recordingId);
	writeStatus(rec.root, { recording_id: oldId, state: "processing", step: "Other recording" });
	await rec.run("audio");
	assert.equal(rec.status(), whisperStatus);
	await advance(t, 59_750);
	assert.equal(rec.status(), whisperStatus);
	assert.equal(rec.widgets.get("contextclip"), undefined);
	assert.deepEqual(rec.input(), { action: "continue" });
	await advance(t, 250);
	assert.equal(rec.status(), undefined);
	assert.equal(rec.editor(), "draft");
	assert.deepEqual(rec.notifications.at(-1), ['Attached "Demo" — press Enter to send or /rec clear to detach.', "info"]);
});

test("app lookup falls back to the installed %LOCALAPPDATA% copy after the env var and repo builds", (t) => {
	const root = makeTempRoot();
	t.after(() => fs.rmSync(root, { recursive: true, force: true }));
	const extDir = path.join(root, "repo", "extensions", "pi-contextclip");
	const localAppData = path.join(root, "LocalAppData");
	const installed = path.join(localAppData, "contextclip", "bin", "contextclip.exe");
	const touch = (file: string) => {
		fs.mkdirSync(path.dirname(file), { recursive: true });
		fs.writeFileSync(file, "");
	};
	fs.mkdirSync(extDir, { recursive: true });

	assert.equal(resolveAppExecutable({ LOCALAPPDATA: localAppData }, extDir, "win32"), undefined);
	touch(installed);
	assert.equal(resolveAppExecutable({ LOCALAPPDATA: localAppData }, extDir, "win32"), installed);
	assert.equal(resolveAppExecutable({}, extDir, "win32"), undefined);

	const repoDebug = path.join(root, "repo", "target", "debug", "contextclip.exe");
	touch(repoDebug);
	assert.equal(resolveAppExecutable({ LOCALAPPDATA: localAppData }, extDir, "win32"), repoDebug);
	const configured = path.join(root, "custom", "contextclip.exe");
	touch(configured);
	assert.equal(
		resolveAppExecutable({ LOCALAPPDATA: localAppData, CONTEXTCLIP_APP: configured }, extDir, "win32"),
		configured,
	);
});

test("app lookup finds the binary next to an extension installed under a custom InstallDir", (t) => {
	const root = makeTempRoot();
	t.after(() => fs.rmSync(root, { recursive: true, force: true }));
	const installDir = path.join(root, "custom");
	const extDir = path.join(installDir, "extensions", "pi-contextclip");
	const sibling = path.join(installDir, "bin", "contextclip.exe");
	const localAppData = path.join(root, "LocalAppData");
	const defaultInstall = path.join(localAppData, "contextclip", "bin", "contextclip.exe");
	const touch = (file: string) => {
		fs.mkdirSync(path.dirname(file), { recursive: true });
		fs.writeFileSync(file, "");
	};
	fs.mkdirSync(extDir, { recursive: true });
	touch(sibling);
	assert.equal(resolveAppExecutable({ LOCALAPPDATA: localAppData }, extDir, "win32"), sibling);
	touch(defaultInstall);
	assert.equal(resolveAppExecutable({ LOCALAPPDATA: localAppData }, extDir, "win32"), sibling);
	const repoRelease = path.join(installDir, "target", "release", "contextclip.exe");
	touch(repoRelease);
	assert.equal(resolveAppExecutable({ LOCALAPPDATA: localAppData }, extDir, "win32"), repoRelease);
});
