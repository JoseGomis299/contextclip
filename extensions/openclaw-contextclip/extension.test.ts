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

// Relevant fields from OpenClaw's PluginCommandContext and PluginHookAgentContext.
const owner = {
	channel: "discord",
	accountId: "work",
	senderId: "alice",
	sessionKey: "agent:main:discord:channel:team",
	sessionId: "team-session",
};
const otherChat = { ...owner, sessionKey: "agent:main:discord:channel:other", sessionId: "other-session" };
const unrelated = [
	otherChat,
	{ ...owner, senderId: "bob" },
	{ ...owner, sessionKey: otherChat.sessionKey },
	{ ...owner, sessionId: "after-reset" },
	{ ...owner, channel: "telegram" },
	{ ...owner, accountId: "another-account" },
];

type Identity = Partial<typeof owner>;
type HookContext = Identity & { trigger?: string; inputProvenance?: { kind: string } };
type TestCommand = Parameters<Parameters<ReturnType<typeof createContextClipExtension>>[0]["registerCommand"]>[0];

function writeStatus(root: string, id: string, state: "recording" | "processing" | "done") {
	const dir = path.join(root, ".status");
	fs.mkdirSync(dir, { recursive: true });
	fs.writeFileSync(path.join(dir, "current.json"), JSON.stringify({ version: 1, recording_id: id, state }));
}

function turn() {
	return new Promise<void>((resolve) => setImmediate(resolve));
}

function mount(
	t: TestContext,
	deps: NonNullable<Parameters<typeof createContextClipExtension>[0]> = {},
) {
	const root = tempRoot(t);
	const commands = new Map<string, TestCommand>();
	const hooks = new Map<string, (event: never, ctx: never) => unknown>();
	createContextClipExtension({ libraryRoot: () => root, ...deps })({
		registerCommand(definition) {
			assert.equal(commands.has(definition.name), false);
			commands.set(definition.name, definition);
		},
		on(event, handler) {
			hooks.set(event, handler);
		},
	});
	function emit(name: string, event: unknown, ctx: unknown) {
		assert.ok(hooks.has(name), `Hook ${name} must be registered`);
		return hooks.get(name)!(event as never, ctx as never);
	}
	const run = (args = "", identity: Identity = owner, isAuthorizedSender: boolean | null = true) =>
		commands.get("rec")!.handler({ ...identity, args, isAuthorizedSender } as Parameters<TestCommand["handler"]>[0]);
	t.after(async () => { await run("clear"); });
	return {
		root,
		commands,
		hookNames: [...hooks.keys()],
		run,
		prompt: (prompt = "Explain this recording", identity: HookContext = owner, origin: string | null = "external_user") =>
			emit("before_prompt_build", { prompt, messages: [] }, {
				trigger: "user", inputProvenance: origin ? { kind: origin } : undefined, ...identity,
			}),
		end: (identity: Identity) =>
			emit("session_end", { sessionId: identity.sessionId, sessionKey: identity.sessionKey, messageCount: 0 }, identity),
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
	assert.equal(app.commands.get("rec")!.requireAuth, true);
	assert.deepEqual(app.hookNames.sort(), ["before_prompt_build", "gateway_stop", "session_end"]);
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

test("before_prompt_build prepends text and ContextClip MCP retrieval guidance exactly once", async (t) => {
	const app = mount(t);
	writeRecording(app.root, recordingId, { transcript: true, screenshot: true, events: true });
	await app.run(`attach ${recordingId}`);
	const first = await app.prompt("Investigate the failure") as { prependContext: string };
	assert.match(first.prependContext, /^<contextclip-recording id="0123456789abcdef0123456789abcdef"/);
	assert.match(first.prependContext, /Interpret this recording with the interpret-recordings skill\./);
	assert.match(first.prependContext, /\[00:01 microphone\] Review the checkout failure/);
	assert.match(first.prependContext, /click\(left @ 300,200\)/);
	assert.match(first.prependContext, /key\(Ctrl\+S\)/);
	assert.match(first.prependContext, /ContextClip MCP/);
	assert.ok(first.prependContext.includes(`get_screenshot(id="${recordingId}", number=1)`));
	assert.ok(first.prependContext.includes(`get_overview(id="${recordingId}", page=1)`));
	assert.doesNotMatch(first.prependContext, /Investigate the failure|screenshot_paths:|screenshots_attached_as_images:/);
	assert.deepEqual(Object.keys(first), ["prependContext"]);
	assert.equal(await app.prompt("second turn"), undefined);
});

test("authorization and all scope fields are required before commands cause side effects", async (t) => {
	let requests = 0;
	let prunes = 0;
	const app = mount(t, {
		requestRecording: async () => { requests++; return { id: null, approved: false }; },
		requestPrune: async () => { prunes++; return { id: null, approved: false }; },
	});
	writeRecording(app.root);
	assert.match((await app.run("attach"))!.text, /Attached/);
	for (const args of ["video", "prune", "show", "clear", "ready", "attach"]) {
		for (const authorized of [false, null]) {
			assert.deepEqual(await app.run(args, owner, authorized), { text: "/rec requires an authorized OpenClaw sender." });
		}
	}
	for (const field of Object.keys(owner) as Array<keyof typeof owner>) {
		for (const value of [undefined, "  "]) {
			const incomplete = { ...owner, [field]: value };
			assert.deepEqual(await app.run("clear", incomplete), { text: "/rec requires an identifiable OpenClaw sender and session." });
			assert.equal(await app.prompt("unidentified", incomplete), undefined);
		}
	}
	assert.equal(requests, 0);
	assert.equal(prunes, 0);
	assert.match((await app.run("show"))!.text, /Checkout demo/);
	assert.equal(fs.existsSync(path.join(app.root, recordingId, "metadata.json")), true);
});

test("only the owner's external user turn in the same live session consumes a stage", async (t) => {
	const app = mount(t);
	const otherId = "1".repeat(32);
	writeRecording(app.root, recordingId, { title: "Alice capture" });
	writeRecording(app.root, otherId, { title: "Other capture" });
	await app.run(`attach ${recordingId}`);
	for (const identity of unrelated) {
		assert.deepEqual(await app.run("show", identity), { text: "No staged ContextClip recording." });
		assert.deepEqual(await app.run("ready", identity), { text: "No pending recording processing wait." });
		assert.deepEqual(await app.run("clear", identity), { text: "Detached staged ContextClip recording." });
		assert.equal(await app.prompt("unrelated", identity), undefined);
	}
	await app.run(`attach ${otherId}`, otherChat);
	for (const origin of ["inter_session", "internal_system", null]) {
		assert.equal(await app.prompt("not a verified external turn", owner, origin), undefined);
	}
	assert.equal(await app.prompt("heartbeat", { ...owner, trigger: "heartbeat" }), undefined);
	assert.equal(await app.prompt("/rec show"), undefined);
	assert.match((await app.run("show"))!.text, /Alice capture/);
	assert.match((await app.prompt("review", otherChat) as { prependContext: string }).prependContext, /Other capture/);
	assert.match((await app.prompt("review") as { prependContext: string }).prependContext, /Alice capture/);
	assert.equal(await app.prompt(), undefined);
	assert.equal(await app.prompt("review", otherChat), undefined);
});

test("session_end clears only the ended session, including another sender in that session", async (t) => {
	const app = mount(t);
	writeRecording(app.root);
	for (const identity of [owner, unrelated[1], otherChat]) await app.run("attach", identity);
	await app.end({ sessionId: owner.sessionId });
	assert.match((await app.run("show"))!.text, /Checkout demo/);
	await app.end(owner);
	for (const identity of [owner, unrelated[1]]) {
		assert.deepEqual(await app.run("show", identity), { text: "No staged ContextClip recording." });
		assert.equal(await app.prompt("review", identity), undefined);
	}
	assert.match((await app.run("show", otherChat))!.text, /Checkout demo/);
});

test("an approved capture watches its pinned ID, and only its owner can ready or consume it", async (t) => {
	const otherId = "1".repeat(32);
	const app = mount(t, {
		requestRecording: async () => {
			writeStatus(app.root, recordingId, "recording");
			return { id: "request-id-not-recording-id", approved: true };
		},
	});
	assert.match((await app.run("video"))!.text, /Recording started/);
	assert.equal(await app.prompt("too early"), undefined);
	writeRecording(app.root, otherId, { title: "Unrelated finalized first" });
	await new Promise((resolve) => setTimeout(resolve, 325));
	assert.deepEqual(await app.run("show"), { text: "No staged ContextClip recording." });
	writeStatus(app.root, recordingId, "processing");
	writeRecording(app.root, recordingId, { title: "Owner capture" });
	await new Promise((resolve) => setTimeout(resolve, 325));
	assert.deepEqual(await app.run("ready", otherChat), { text: "No pending recording processing wait." });
	await app.run("clear", otherChat);
	assert.equal(await app.prompt("unrelated", otherChat), undefined);
	assert.equal(await app.prompt("still processing"), undefined);
	assert.deepEqual(await app.run("ready"), { text: "Attaching the recording with available results." });
	await turn();
	assert.equal(await app.prompt("unrelated", otherChat), undefined);
	assert.match((await app.prompt("review") as { prependContext: string }).prependContext, /Owner capture/);
	assert.equal(await app.prompt("again"), undefined);
});

test("canceling a pending app request prevents any later completion from staging", async (t) => {
	let resolveRequest!: (reply: { id: string; approved: boolean }) => void;
	const app = mount(t, {
		requestRecording: () => new Promise((resolve) => { resolveRequest = resolve; }),
	});
	const pending = app.run("video");
	await app.run("clear", otherChat);
	await app.run("clear");
	writeStatus(app.root, recordingId, "recording");
	writeRecording(app.root);
	resolveRequest({ id: "request", approved: true });
	assert.deepEqual(await pending, { text: "Recording request canceled." });
	await turn();
	assert.equal(await app.prompt(), undefined);
});

test("approval without an attributable recording ID never watches the shared library", async (t) => {
	const app = mount(t, { requestRecording: async () => ({ id: "request", approved: true }) });
	assert.deepEqual(await app.run("video"), {
		text: "Recording started, but its ID could not be verified. When it finishes, use /rec attach <id>.",
	});
	writeRecording(app.root);
	await turn();
	assert.equal(await app.prompt(), undefined);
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
