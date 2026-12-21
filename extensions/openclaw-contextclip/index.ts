import {
	latestFinalizedRecording,
	loadRecording,
	resolveLibraryRoot,
	shouldWaitForTranscript,
	sleep,
	type LoadedRecording,
} from "./library.ts";
import { readAppStatus, waitForProcessing } from "./status.ts";
import { requestPrune, requestRecording, type ControlReply, type RecordingMode } from "./pipe.ts";
import {
	buildStagedRecording,
	stagedPreviewFor,
	transformPromptWithStaged,
	widgetLinesFor,
	type StagedRecording,
} from "./staging.ts";

const PLUGIN_ID = "contextclip";
const PLUGIN_NAME = "ContextClip";
const PLUGIN_DESCRIPTION = "Record screens or audio with ContextClip and stage recording context for OpenClaw prompts.";
const DEFAULT_TRANSCRIPT_WAIT_MS = 60_000;
const STATUS_POLL_MS = 250;

export interface PluginDeps {
	libraryRoot?: () => string;
	requestRecording?: typeof requestRecording;
	requestPrune?: typeof requestPrune;
	transcriptWaitMs?: number;
}

// Structural subsets of OpenClaw's plugin-command.types.ts and hook-* types:
// the packaged plugin has no OpenClaw runtime dependency.
interface SessionIdentity {
	sessionKey?: string;
	sessionId?: string;
}

interface ScopeIdentity extends SessionIdentity {
	channel?: string;
	accountId?: string;
	senderId?: string;
}

interface CommandContext extends ScopeIdentity {
	channel: string;
	isAuthorizedSender: boolean;
	args?: string;
}

interface CommandResult {
	text: string;
}

interface OpenClawCommand {
	name: string;
	description: string;
	acceptsArgs: boolean;
	requireAuth: boolean;
	handler: (ctx: CommandContext) => Promise<CommandResult>;
}

interface OpenClawHooks {
	before_prompt_build: (
		event: { prompt: string; currentUserMessage?: string; messages: unknown[] },
		ctx: ScopeIdentity & { trigger?: string; inputProvenance?: { kind: string } },
	) => { prependContext: string } | void;
	session_end: (event: SessionIdentity & { sessionId: string }, ctx: SessionIdentity & { sessionId: string }) => void;
	gateway_stop: () => void;
}

interface OpenClawApi {
	registerCommand: (command: OpenClawCommand) => void;
	on: <K extends keyof OpenClawHooks>(event: K, handler: OpenClawHooks[K]) => void;
}

interface ScopeState {
	identity: SessionIdentity;
	staged?: StagedRecording;
	activeWatch?: AbortController;
	processingSkip?: AbortController;
	requesting?: AbortController;
	pruning?: AbortController;
}

function isIdentityPart(value: unknown): value is string {
	return typeof value === "string" && value.length > 0 && value === value.trim();
}

function scopeKey({ channel, accountId, senderId, sessionKey, sessionId }: ScopeIdentity): string | undefined {
	const parts = [channel, accountId, senderId, sessionKey, sessionId];
	return parts.every(isIdentityPart) ? JSON.stringify(parts) : undefined;
}

async function waitForFinalizedRecording(root: string, id: string, signal: AbortSignal): Promise<LoadedRecording | undefined> {
	while (!signal.aborted) {
		const rec = loadRecording(root, id);
		if (rec) return rec;
		const status = readAppStatus(root);
		if (status?.recordingId !== id || status.state === "failed") return undefined;
		await sleep(STATUS_POLL_MS, signal);
	}
}

function parseModeArg(raw: string): { mode: RecordingMode; description: string } | undefined {
	switch (raw.toLowerCase()) {
		case "video":
		case "screen":
			return { mode: "selected", description: "Screen recording for chat" };
		case "audio":
		case "mic":
		case "voice":
			return { mode: "audio_mic", description: "Audio voice note for chat" };
		case "audio+sys":
		case "both":
		case "meeting":
			return { mode: "audio_mic_and_system", description: "Audio recording (mic + system) for chat" };
		case "system":
		case "sys":
			return { mode: "audio_system", description: "System audio recording for chat" };
		default:
			return undefined;
	}
}

function result(text: string): CommandResult {
	return { text };
}

/** Creates an isolated plugin registration, useful for tests and multiple agent instances. */
export function createContextClipExtension(deps: PluginDeps = {}) {
	const getRoot = deps.libraryRoot ?? (() => resolveLibraryRoot());
	const reqRec = deps.requestRecording ?? requestRecording;
	const reqPrune = deps.requestPrune ?? requestPrune;
	const transcriptWaitMs = deps.transcriptWaitMs ?? DEFAULT_TRANSCRIPT_WAIT_MS;

	return function registerContextClip(api: OpenClawApi): void {
		const scopes = new Map<string, ScopeState>();
		// The desktop app publishes one current recording. Serialize capture starts
		// until the acknowledgement's status snapshot has been taken.
		let captureRequestInFlight = false;

		function forgetIfEmpty(key: string, state: ScopeState): void {
			if (scopes.get(key) === state && !state.staged && !state.activeWatch && !state.requesting && !state.pruning) {
				scopes.delete(key);
			}
		}

		function detach(state: ScopeState): void {
			state.requesting?.abort();
			state.activeWatch?.abort();
			state.activeWatch = undefined;
			state.processingSkip = undefined;
			state.staged = undefined;
		}

		function dispose(key: string, state: ScopeState): void {
			state.pruning?.abort();
			detach(state);
			scopes.delete(key);
		}

		async function pruneFlow(state: ScopeState): Promise<CommandResult> {
			if (state.staged) return result("Send or detach the staged recording with /rec clear before pruning.");
			if (state.requesting || state.activeWatch) return result("Finish the recording or run /rec clear before pruning.");
			const pending = new AbortController();
			state.pruning = pending;
			try {
				const reply = await reqPrune();
				if (pending.signal.aborted) return result("Prune canceled.");
				if (!reply.approved) {
					return result(reply.error ? `Prune not completed: ${reply.error}` : "Prune canceled or timed out. No recordings were deleted.");
				}
				const { removed, skipped, failed } = reply.prune!;
				if (removed + skipped + failed === 0) return result("No finalized recordings qualify for retention pruning.");
				const detail = failed ? " (may be partially deleted). Check ContextClip." : ".";
				return result(`Prune: ${removed} removed, ${skipped} skipped, ${failed} failed${detail}`);
			} catch {
				return result("No prune result. Check ContextClip before retrying.");
			} finally {
				state.pruning = undefined;
			}
		}

		async function startFlow(key: string, state: ScopeState, argText: string): Promise<CommandResult> {
			const trimmed = argText.trim();
			const [sub, ...rest] = trimmed ? trimmed.split(/\s+/) : [];
			if (state.pruning) return result("Finish or cancel the prune confirmation in ContextClip first.");
			if (sub === "prune") {
				return rest.length ? result("Usage: /rec prune (no arguments)") : pruneFlow(state);
			}
			if (sub === "clear" || sub === "cancel") {
				detach(state);
				return result("Detached staged ContextClip recording.");
			}
			if (sub === "show") {
				if (rest.length) return result("Usage: /rec show (no arguments)");
				const { staged } = state;
				return result(staged ? `${widgetLinesFor(staged).join("\n")}\n\n${stagedPreviewFor(staged)}` : "No staged ContextClip recording.");
			}
			if (sub === "ready") {
				if (state.processingSkip) {
					state.processingSkip.abort();
					return result("Attaching the recording with available results.");
				}
				return result("No pending recording processing wait.");
			}
			if (sub === "attach") {
				const root = getRoot();
				const targetId = rest[0]?.trim();
				const rec = targetId ? loadRecording(root, targetId) : latestFinalizedRecording(root);
				if (!rec) {
					return result(targetId ? `Recording ${targetId} not found or not finalized.` : "No finalized recordings found.");
				}
				// Explicit attachment supersedes any automatic completion in this scope.
				detach(state);
				state.staged = buildStagedRecording(rec);
				return result(`Attached "${rec.metadata.title}" — the next prompt from you in this session includes it; /rec clear detaches.`);
			}
			if (state.requesting || state.activeWatch) {
				return result(state.requesting
					? "A recording setup or request is already open in ContextClip."
					: "Already waiting for an active recording. Stop it in ContextClip, or run /rec clear.");
			}

			const chosen = sub ? parseModeArg(sub) : { mode: "setup" as const, description: "Recording for chat" };
			if (!chosen) return result("Usage: /rec [video|audio|mic|audio+sys|system|attach [id]|show|clear|ready|prune]");
			if (captureRequestInFlight) return result("ContextClip is busy handling a recording request. Try again shortly.");
			const root = getRoot();
			const previousId = readAppStatus(root)?.recordingId;
			const request = new AbortController();
			state.requesting = request;
			captureRequestInFlight = true;
			let reply: ControlReply;
			let recordingId: string | undefined;
			try {
				reply = await reqRec({ ...chosen, client: "openclaw" });
				if (reply.approved && !request.signal.aborted) {
					// The reply ID is a request ID, not a recording ID. Never fall
					// back to the next finalized item from the shared library.
					const status = readAppStatus(root);
					if (status?.state === "recording" && status.recordingId && status.recordingId !== previousId &&
						!loadRecording(root, status.recordingId)) {
						recordingId = status.recordingId;
					}
				}
			} catch (error) {
				reply = { id: null, approved: false, error: error instanceof Error ? error.message : String(error) };
			} finally {
				state.requesting = undefined;
				captureRequestInFlight = false;
			}
			if (request.signal.aborted) return result("Recording request canceled.");
			if (!reply.approved) {
				if (reply.error) return result(`Recording not started: ${reply.error}`);
				return result(chosen.mode === "setup" ? "Capture setup canceled." : "Recording request declined.");
			}
			if (!recordingId) return result("Recording started, but its ID could not be verified. When it finishes, use /rec attach <id>.");

			const watchController = new AbortController();
			state.activeWatch = watchController;
			void (async (id: string) => {
				try {
					const finished = await waitForFinalizedRecording(root, id, watchController.signal);
					if (!finished || watchController.signal.aborted) return;
					let finalRec = finished;
					const appStatus = readAppStatus(root);
					const processing = appStatus?.recordingId === finished.id && appStatus.state === "processing";
					if (processing || finished.metadata.keyframes?.status === "pending" || shouldWaitForTranscript(finished, transcriptWaitMs)) {
						const skipCtrl = new AbortController();
						state.processingSkip = skipCtrl;
						const combined = AbortSignal.any([watchController.signal, skipCtrl.signal]);
						finalRec = await waitForProcessing(root, finished, transcriptWaitMs, {
							signal: combined,
							detachSignal: watchController.signal,
							pollMs: STATUS_POLL_MS,
						});
					}
					if (!watchController.signal.aborted) state.staged = buildStagedRecording(finalRec);
				} catch {
					// A failed watcher must not produce an unhandled rejection in OpenClaw.
				} finally {
					if (state.activeWatch === watchController) {
						state.activeWatch = undefined;
						state.processingSkip = undefined;
						forgetIfEmpty(key, state);
					}
				}
			})(recordingId);
			return result("Recording started — stop it in ContextClip; results will be staged for your next prompt in this session.");
		}

		api.registerCommand({
			name: "rec",
			description: "Open ContextClip recording setup, or attach and manage recordings for this sender and session: /rec [video|audio|mic|audio+sys|system|attach [id]|show|clear|ready|prune].",
			acceptsArgs: true,
			requireAuth: true,
			handler: async (ctx) => {
				if (ctx.isAuthorizedSender !== true) return result("/rec requires an authorized OpenClaw sender.");
				const key = scopeKey(ctx);
				if (!key) return result("/rec requires an identifiable OpenClaw sender and session.");
				const state = scopes.get(key) ?? { identity: { sessionKey: ctx.sessionKey, sessionId: ctx.sessionId } };
				scopes.set(key, state);
				try {
					return await startFlow(key, state, ctx.args ?? "");
				} finally {
					forgetIfEmpty(key, state);
				}
			},
		});

		api.on("before_prompt_build", (event, ctx) => {
			if (ctx.trigger !== "user" || ctx.inputProvenance?.kind !== "external_user") return;
			// A command routed to the model instead of the native handler must not
			// consume a stage. Origin and identity still come only from the host.
			if (/^\/rec(?:\s|$)/i.test((event.currentUserMessage ?? event.prompt).trimStart())) return;
			const key = scopeKey(ctx);
			if (!key) return;
			const state = scopes.get(key);
			if (!state?.staged) return;
			const prompt = transformPromptWithStaged(state.staged);
			state.staged = undefined;
			forgetIfEmpty(key, state);
			return prompt;
		});

		api.on("session_end", (event, ctx) => {
			const sessionKey = event.sessionKey ?? ctx.sessionKey;
			const { sessionId } = event;
			if (!isIdentityPart(sessionKey) || !isIdentityPart(sessionId) || sessionId !== ctx.sessionId ||
				(ctx.sessionKey !== undefined && sessionKey !== ctx.sessionKey)) return;
			for (const [key, state] of scopes) {
				if (state.identity.sessionId === sessionId && state.identity.sessionKey === sessionKey) dispose(key, state);
			}
		});

		api.on("gateway_stop", () => {
			for (const [key, state] of scopes) dispose(key, state);
		});
	};
}

export const register = createContextClipExtension();

const plugin = {
	id: PLUGIN_ID,
	name: PLUGIN_NAME,
	description: PLUGIN_DESCRIPTION,
	register,
};

export default plugin;
