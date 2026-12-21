import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test, { type TestContext } from "node:test";
import plugin, { createContextClipExtension, register } from "./index.ts";
import { resolveLibraryRoot } from "./library.ts";
import { resolveAppExecutable, resolveControlEndpoint, type RequestRecordingOptions } from "./pipe.ts";

const recordingId = "0123456789abcdef0123456789abcdef";
const PNG_1X1 = Buffer.from(
	"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=",
	"base64",
);

function tempRoot(t: TestContext): string {
	const root = fs.mkdtempSync(path.join(os.tmpdir(), "contextclip-openclaw-test-"));
	t.after(() => fs.rmSync(root, { recursive: true, force: true }));
	return root;
}

function writeRecording(
	root: string,
	id = recordingId,
	options: { title?: string; transcript?: boolean; screenshot?: boolean; events?: boolean; narration?: boolean } = {},
) {
	const dir = path.join(root, id);
	fs.mkdirSync(dir, { recursive: true });
	fs.writeFileSync(path.join(dir, "metadata.json"), JSON.stringify({
		id,
		title: options.title ?? "Checkout demo",
		source: "monitor 1",
		audio: ["microphone"],
		state: "finalized",
		created_at_ms: 1_000,
		finalized_at_ms: 16_000,
		duration_ms: 15_000,
		encoder: "test",
		keyframes: { status: "skipped" },
	}));
	fs.writeFileSync(path.join(dir, "video.mp4"), "mp4");
	if (options.narration !== false) fs.writeFileSync(path.join(dir, "narration.wav"), "RIFF....WAVE");
	if (options.transcript) {
		fs.writeFileSync(path.join(dir, "transcript.json"), JSON.stringify({
			language: "en",
			segments: [{ start_ms: 1_000, end_ms: 2_000, source: "microphone", text: "Review the checkout failure" }],
		}));
	}
	if (options.events) {
		fs.writeFileSync(path.join(dir, "events.json"), JSON.stringify({
			events: [
				{ at_ms: 1_200, type: "click", button: "left", x: 300, y: 200 },
				{ at_ms: 2_400, type: "key", label: "Ctrl+S", is_chord: true },
			],
		}));
	}
	if (options.screenshot) {
		const screenshots = path.join(dir, "screenshots");
		fs.mkdirSync(screenshots, { recursive: true });
		fs.writeFileSync(path.join(screenshots, "1.png"), PNG_1X1);
		fs.writeFileSync(path.join(screenshots, "1.json"), JSON.stringify({
			number: 1,
			media_time_ms: 15_000,
			region: { x: 10, y: 20, width: 100, height: 80 },
		}));
	}
}

interface CommandDefinition {
	name: string;
	description: string;
	acceptsArgs: boolean;
	handler: (ctx: { args?: string }) => Promise<{ text: string } | undefined>;
}

function mount(
	t: TestContext,
	deps: NonNullable<Parameters<typeof createContextClipExtension>[0]> = {},
) {
	const root = tempRoot(t);
	const commands = new Map<string, CommandDefinition>();
	const hooks = new Map<string, (event: { prompt: string }, ctx: unknown) => unknown>();
	createContextClipExtension({ libraryRoot: () => root, ...deps })({
		registerCommand(definition: CommandDefinition) {
			assert.equal(commands.has(definition.name), false);
			commands.set(definition.name, definition);
		},
		on(event: string, handler: (event: { prompt: string }, ctx: unknown) => unknown) {
			hooks.set(event, handler);
			return () => {};
		},
	});
	return {
		root,
		commands,
		run: async (args = "") => commands.get("rec")!.handler({ args }),
		prompt: async (prompt = "Explain this recording") => hooks.get("before_prompt_build")!({ prompt }, {}),
		shutdown: async () => hooks.get("session_shutdown")?.({ prompt: "" }, {}),
	};
}

test("manifest, package, and entry point satisfy the zero-dependency OpenClaw contract", () => {
	const manifest = JSON.parse(fs.readFileSync(new URL("./openclaw.plugin.json", import.meta.url), "utf8"));
	assert.deepEqual(manifest, {
		id: "contextclip",
		name: "ContextClip",
		description: manifest.description,
		configSchema: { type: "object", additionalProperties: false, properties: {} },
	});
	assert.equal(typeof manifest.description, "string");
	assert.ok(manifest.description.length > 0);
	const packageJson = JSON.parse(fs.readFileSync(new URL("./package.json", import.meta.url), "utf8"));
	assert.deepEqual(packageJson, {
		name: "@contextclip/openclaw-contextclip",
		private: true,
		type: "module",
		openclaw: { extensions: ["./index.ts"] },
	});
	assert.equal(plugin.id, "contextclip");
	assert.equal(plugin.name, "ContextClip");
	assert.equal(plugin.description, manifest.description);
	assert.equal(plugin.register, register);
	assert.equal(packageJson.openclaw.extensions.includes("./extension.test.ts"), false);
});

test("registers only /rec with arguments and the prompt lifecycle hooks, never /narrate", (t) => {
	const app = mount(t);
	assert.deepEqual(Array.from(app.commands.keys()), ["rec"]);
	assert.equal(app.commands.has("narrate"), false);
	assert.equal(app.commands.get("rec")!.acceptsArgs, true);
	assert.match(app.commands.get("rec")!.description, /recording/i);
	assert.equal(typeof app.prompt, "function");
});

test("default, video, audio, mic, audio+sys, and system requests preserve Pi modes with OpenClaw identity", async (t) => {
	const requests: RequestRecordingOptions[] = [];
	const app = mount(t, {
		requestRecording: async (request) => {
			requests.push(request);
			return { id: "request", approved: false };
		},
	});
	for (const [args, mode, description] of [
		["", "setup", "Recording for chat"],
		["video", "selected", "Screen recording for chat"],
		["audio", "audio_mic", "Audio voice note for chat"],
		["mic", "audio_mic", "Audio voice note for chat"],
		["audio+sys", "audio_mic_and_system", "Audio recording (mic + system) for chat"],
		["system", "audio_system", "System audio recording for chat"],
	] as const) {
		const result = await app.run(args);
		assert.match(result!.text, /declined|canceled/i);
		assert.deepEqual(requests.splice(0), [{ mode, description, client: "openclaw" }]);
	}
	const invalid = await app.run("narrate");
	assert.match(invalid!.text, /^Usage: \/rec/);
	assert.deepEqual(requests, []);
});

test("attach, show, clear/cancel, ready, and prune retain their recording behavior", async (t) => {
	let pruneCalls = 0;
	const app = mount(t, {
		requestPrune: async () => {
			pruneCalls++;
			return { id: "prune", approved: true, prune: { removed: 1, skipped: 0, failed: 0 } };
		},
	});
	assert.match((await app.run("show"))!.text, /No staged/);
	assert.match((await app.run("ready"))!.text, /No pending/);
	assert.match((await app.run("attach"))!.text, /No finalized/);
	writeRecording(app.root, recordingId, { transcript: true });
	assert.match((await app.run(`attach ${recordingId}`))!.text, /Attached "Checkout demo"/);
	assert.match((await app.run("show"))!.text, /<contextclip-recording/);
	assert.match((await app.run("prune"))!.text, /Send or detach/);
	assert.equal(pruneCalls, 0);
	assert.match((await app.run("clear"))!.text, /Detached/);
	assert.equal(await app.prompt(), undefined);
	assert.match((await app.run("attach"))!.text, /Attached/);
	assert.match((await app.run("cancel"))!.text, /Detached/);
	assert.match((await app.run("prune extra"))!.text, /Usage: \/rec prune/);
	assert.match((await app.run("prune"))!.text, /1 removed/);
	assert.equal(pruneCalls, 1);
	assert.equal(fs.existsSync(path.join(app.root, recordingId, "metadata.json")), true);
});

test("before_prompt_build prepends recording context and image data exactly once", async (t) => {
	const app = mount(t);
	writeRecording(app.root, recordingId, { transcript: true, screenshot: true, events: true });
	await app.run(`attach ${recordingId}`);
	const first = await app.prompt("Investigate the failure") as {
		prependContext: string;
		images?: Array<{ type: string; data: string; mimeType: string }>;
	};
	assert.match(first.prependContext, /^<contextclip-recording id="0123456789abcdef0123456789abcdef"/);
	assert.match(first.prependContext, /Interpret this recording with the interpret-recordings skill\./);
	assert.match(first.prependContext, /\[00:01 microphone\] Review the checkout failure/);
	assert.match(first.prependContext, /click\(left @ 300,200\)/);
	assert.match(first.prependContext, /key\(Ctrl\+S\)/);
	assert.match(first.prependContext, /screenshot_paths:/);
	assert.match(first.prependContext, /screenshots[\\/]1\.png/);
	assert.doesNotMatch(first.prependContext, /Investigate the failure/);
	assert.deepEqual(first.images, [{ type: "image", data: PNG_1X1.toString("base64"), mimeType: "image/png" }]);
	assert.equal(await app.prompt("second turn"), undefined);
});

test("an approved recording stages finalized results for the next prompt without auto-sending", async (t) => {
	const app = mount(t, {
		requestRecording: async () => ({ id: "recording", approved: true }),
		waitForNewRecording: async (root) => {
			const { loadRecording } = await import("./library.ts");
			return loadRecording(root, recordingId);
		},
	});
	writeRecording(app.root, recordingId, { transcript: true, narration: false });
	const started = await app.run("video");
	assert.match(started!.text, /Recording started/);
	assert.equal(await app.prompt("too early"), undefined);
	for (let attempt = 0; attempt < 20; attempt++) await new Promise((resolve) => setImmediate(resolve));
	const injected = await app.prompt("review") as { prependContext: string };
	assert.match(injected.prependContext, /<contextclip-recording/);
	assert.equal(await app.prompt(), undefined);
	await app.shutdown();
});

test("Windows and POSIX library paths honor explicit and platform defaults", () => {
	assert.equal(
		resolveLibraryRoot({ CONTEXTCLIP_LIBRARY: "D:\\recordings" }, "win32"),
		"D:\\recordings",
	);
	assert.equal(
		resolveLibraryRoot({ USERPROFILE: "C:\\Users\\alice" }, "win32"),
		path.join("C:\\Users\\alice", "Videos", "ContextClip"),
	);
	assert.equal(
		resolveLibraryRoot({ XDG_DATA_HOME: "/run/user/1000/data", HOME: "/home/alice" }, "linux"),
		path.join("/run/user/1000/data", "contextclip", "recordings"),
	);
	assert.equal(
		resolveLibraryRoot({ HOME: "/home/alice" }, "linux"),
		path.join("/home/alice", ".local", "share", "contextclip", "recordings"),
	);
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
		const root = tempRoot(t);
		const extDir = path.join(root, "extensions", "openclaw-contextclip");
		const executable = path.join(root, "target", "release", platform === "win32" ? "contextclip.exe" : "contextclip");
		fs.mkdirSync(path.dirname(executable), { recursive: true });
		fs.writeFileSync(executable, "binary");
		assert.equal(resolveAppExecutable({}, extDir, platform), executable);
	}
});
