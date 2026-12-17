import assert from "node:assert/strict";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { createVideoPromptingExtension } from "./index.ts";
import { listFinalizedIds, loadRecording, waitForNewRecording, waitForTranscript } from "./library.ts";
import { requestRecording } from "./pipe.ts";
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

function writeRecording(
	root: string,
	id: string,
	opts: {
		state?: "recording" | "finalized";
		title?: string;
		source?: string;
		encoder?: string;
		video?: boolean;
		narration?: boolean;
		systemAudio?: boolean;
		transcriptText?: string;
		screenshot?: boolean;
		events?: boolean;
		finalizedAt?: number;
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
			audio: ["microphone"],
			state,
			created_at_ms: 1_000,
			finalized_at_ms: state === "finalized" ? (opts.finalizedAt ?? 5_000) : null,
			duration_ms: state === "finalized" ? 15_000 : null,
			encoder: opts.encoder ?? "hardware: Quick Sync",
			frames_written: opts.video === false ? 0 : 450,
			frames_dropped: 0,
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

test("staging pastes spoken transcript without sending and transforms input on Enter with screenshots + events", () => {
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

		assert.equal(editorPrefillFor(staged), "Mira el error al pulsar pagar");
		assert.equal(staged.images.length, 1);
		assert.equal(staged.images[0]?.mimeType, "image/png");
		const widget = widgetLinesFor(staged).join("\n");
		assert.match(widget, /Checkout bug/);
		assert.match(widget, /1 screenshot/);
		assert.match(widget, /2 events/);

		const transformed = transformInputWithStaged("Mira el error al pulsar pagar (y revísalo en tests)", undefined, staged);
		assert.ok(transformed.text.startsWith("Mira el error al pulsar pagar (y revísalo en tests)"));
		assert.match(transformed.text, /<video-prompting-recording id="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"/);
		assert.match(transformed.text, /click\(left @ 300,200\)/);
		assert.match(transformed.text, /key\(Ctrl\+S\)/);
		assert.equal(transformed.images?.length, 1);
	} finally {
		fs.rmSync(root, { recursive: true, force: true });
	}
});

test("Pi extension stages recording into editor without sending, attaches on Enter, and supports /rec clear", async () => {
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
				select: async () => "Audio only (microphone) — voice prompt",
			},
		};

		const ext = createVideoPromptingExtension({
			libraryRoot: () => root,
			transcriptWaitMs: 500,
			requestRecording: async (opts) => {
				assert.equal(opts.mode, "audio_mic");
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

		await commands.get("rec")!.handler("audio", mockCtx);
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
		assert.match(res.text, /<video-prompting-recording id="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"/);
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

test("requestRecording sends newline-framed JSON with mode over a named pipe and validates reply id", async () => {
	const pipeName =
		process.platform === "win32"
			? `\\\\.\\pipe\\vp-pi-ext-test-${process.pid}-${Date.now()}`
			: path.join(os.tmpdir(), `vp-pi-ext-test-${process.pid}-${Date.now()}.sock`);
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
					: { id: msg.id, approved: msg.mode === "audio_mic" };
			socket.end(`${JSON.stringify(reply)}\n`, "utf8");
		});
	});

	await new Promise<void>((resolve, reject) => {
		server.once("error", reject);
		server.listen(pipeName, () => resolve());
	});

	try {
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

test("Pi extension guards concurrent /rec requests (including during select) and rejects unfinalized/traversal attach", async () => {
	const root = makeTempRoot();
	try {
		const unfinalizedId = "cccccccccccccccccccccccccccccccc";
		writeRecording(root, unfinalizedId, { state: "recording" });

		const commands = new Map<string, { handler: (args: string, ctx: unknown) => Promise<void> }>();
		let widgetLines: string[] | undefined;
		const warnings: string[] = [];
		let reqCount = 0;
		let releaseReq!: () => void;
		let releaseSelect!: (choice: string | undefined) => void;

		const mockPi = {
			registerCommand(name: string, def: { handler: (args: string, ctx: unknown) => Promise<void> }) {
				commands.set(name, def);
			},
			registerShortcut() {},
			sendUserMessage() {
				throw new Error("sendUserMessage must never be called");
			},
			on() {
				return () => {};
			},
		};

		const mockCtx = {
			hasUI: true,
			ui: {
				getEditorText: () => "",
				pasteToEditor: () => {},
				setWidget: (_k: string, lines: string[] | undefined) => {
					widgetLines = lines;
				},
				setStatus: () => {},
				notify: (msg: string, kind: string) => {
					if (kind === "warning") warnings.push(msg);
				},
				select: () =>
					new Promise<string | undefined>((resolve) => {
						releaseSelect = resolve;
					}),
			},
		};

		const ext = createVideoPromptingExtension({
			libraryRoot: () => root,
			requestRecording: async () => {
				reqCount += 1;
				await new Promise<void>((resolve) => {
					releaseReq = resolve;
				});
				return { id: "1", approved: false };
			},
		});
		ext(mockPi as never);

		// Unfinalized ID and traversal path must never stage a recording.
		await commands.get("rec")!.handler(`attach ${unfinalizedId}`, mockCtx);
		await commands.get("rec")!.handler("attach ../../etc/passwd", mockCtx);
		assert.equal(widgetLines, undefined);
		assert.equal(warnings.length, 2);

		// Start interactive picker, then fire a direct /rec video while picker is still open.
		const selectFlow = commands.get("rec")!.handler("", mockCtx);
		const directFlow = commands.get("rec")!.handler("video", mockCtx);
		await new Promise((r) => setTimeout(r, 15));
		assert.equal(reqCount, 1);

		// Resolving the picker while directFlow is still confirming must NOT send a second request.
		releaseSelect("Audio only (microphone) — voice prompt");
		await selectFlow;
		assert.equal(reqCount, 1);

		// Another concurrent /rec while confirmation is still pending is also refused.
		await commands.get("rec")!.handler("audio", mockCtx);
		assert.equal(reqCount, 1);

		releaseReq();
		await directFlow;
	} finally {
		fs.rmSync(root, { recursive: true, force: true });
	}
});
