import {
	latestFinalizedRecording,
	listFinalizedIds,
	loadRecording,
	resolveLibraryRoot,
	shouldWaitForTranscript,
	waitForNewRecording,
	type LoadedRecording,
} from "./library.ts";
import { readAppStatus, waitForProcessing } from "./status.ts";
import { requestPrune, requestRecording, type ControlReply, type RecordingMode } from "./pipe.ts";
import {
	buildStagedRecording,
	stagedPreviewFor,
	transformPromptWithStaged,
	widgetLinesFor,
	type ImageAttachment,
	type StagedRecording,
} from "./staging.ts";

const PLUGIN_ID = "contextclip";
const PLUGIN_NAME = "ContextClip";
const PLUGIN_DESCRIPTION = "Record screens or audio with ContextClip and attach transcripts, events, and images to OpenClaw prompts.";
const DEFAULT_TRANSCRIPT_WAIT_MS = 60_000;
const STATUS_POLL_MS = 250;

export interface PluginDeps {
	libraryRoot?: () => string;
	requestRecording?: typeof requestRecording;
	requestPrune?: typeof requestPrune;
	waitForNewRecording?: typeof waitForNewRecording;
	transcriptWaitMs?: number;
}

interface CommandContext {
	args?: string;
}

interface CommandResult {
	text: string;
}

interface OpenClawCommand {
	name: string;
	description: string;
	acceptsArgs: boolean;
	handler: (ctx: CommandContext) => Promise<CommandResult | undefined>;
}

interface PromptBuildResult {
	prependContext: string;
	images?: ImageAttachment[];
}

interface OpenClawApi {
	registerCommand: (command: OpenClawCommand) => void;
	on: (event: string, handler: (event: { prompt: string }, ctx: unknown) => unknown) => unknown;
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
	const waitNew = deps.waitForNewRecording ?? waitForNewRecording;
	const transcriptWaitMs = deps.transcriptWaitMs ?? DEFAULT_TRANSCRIPT_WAIT_MS;

	return function registerContextClip(api: OpenClawApi): void {
		let staged: StagedRecording | undefined;
		let activeWatch: AbortController | undefined;
		let processingSkip: AbortController | undefined;
		let requesting: AbortController | undefined;
		let pruning: AbortController | undefined;

		function cancelWatch(): void {
			requesting?.abort();
			activeWatch?.abort();
			activeWatch = undefined;
			processingSkip?.abort();
			processingSkip = undefined;
		}

		function detachRecording(): CommandResult {
			cancelWatch();
			staged = undefined;
			return result("Detached staged ContextClip recording.");
		}

		function stageRecording(rec: LoadedRecording): void {
			staged = buildStagedRecording(rec);
		}

		async function pruneFlow(): Promise<CommandResult> {
			if (staged) return result("Send or detach the staged recording with /rec clear before pruning.");
			if (requesting || activeWatch) return result("Finish the recording or run /rec clear before pruning.");
			const pending = new AbortController();
			pruning = pending;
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
				pruning = undefined;
			}
		}

		async function startFlow(argText: string): Promise<CommandResult> {
			const trimmed = argText.trim();
			const [sub, ...rest] = trimmed ? trimmed.split(/\s+/) : [];
			if (pruning) return result("Finish or cancel the prune confirmation in ContextClip first.");
			if (sub === "prune") {
				return rest.length ? result("Usage: /rec prune (no arguments)") : pruneFlow();
			}
			if (sub === "clear" || sub === "cancel") return detachRecording();
			if (sub === "show") {
				if (rest.length) return result("Usage: /rec show (no arguments)");
				return result(staged ? `${widgetLinesFor(staged).join("\n")}\n\n${stagedPreviewFor(staged)}` : "No staged ContextClip recording.");
			}
			if (sub === "ready") {
				if (processingSkip) {
					processingSkip.abort();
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
				stageRecording(rec);
				return result(`Attached "${rec.metadata.title}" — the next prompt includes it; /rec clear detaches.`);
			}
			if (requesting || activeWatch) {
				return result(requesting
					? "A recording setup or request is already open in ContextClip."
					: "Already waiting for an active recording. Stop it in ContextClip, or run /rec clear.");
			}

			const chosen = sub ? parseModeArg(sub) : { mode: "setup" as const, description: "Recording for chat" };
			if (!chosen) return result("Usage: /rec [video|audio|mic|audio+sys|system|attach [id]|show|clear|ready|prune]");
			const root = getRoot();
			const baselineIds = new Set(listFinalizedIds(root).map((metadata) => metadata.id));
			const request = new AbortController();
			requesting = request;
			let reply: ControlReply;
			try {
				reply = await reqRec({ ...chosen, client: "openclaw" });
			} catch (error) {
				reply = { id: null, approved: false, error: error instanceof Error ? error.message : String(error) };
			} finally {
				requesting = undefined;
			}
			if (request.signal.aborted) return result("Recording request canceled.");
			if (!reply.approved) {
				if (reply.error) return result(`Recording not started: ${reply.error}`);
				return result(chosen.mode === "setup" ? "Capture setup canceled." : "Recording request declined.");
			}

			const watchController = new AbortController();
			activeWatch = watchController;
			void (async () => {
				try {
					const finished = await waitNew(root, baselineIds, { signal: watchController.signal });
					if (!finished || watchController.signal.aborted) return;
					let finalRec = finished;
					const appStatus = readAppStatus(root);
					const processing = appStatus?.recordingId === finished.id && appStatus.state === "processing";
					if (processing || finished.metadata.keyframes?.status === "pending" || shouldWaitForTranscript(finished, transcriptWaitMs)) {
						const skipCtrl = new AbortController();
						processingSkip = skipCtrl;
						const combined = AbortSignal.any([watchController.signal, skipCtrl.signal]);
						finalRec = await waitForProcessing(root, finished, transcriptWaitMs, {
							signal: combined,
							detachSignal: watchController.signal,
							pollMs: STATUS_POLL_MS,
						});
					}
					if (!watchController.signal.aborted) stageRecording(finalRec);
				} catch {
					// A failed watcher must not produce an unhandled rejection in OpenClaw.
				} finally {
					if (activeWatch === watchController) {
						activeWatch = undefined;
						processingSkip = undefined;
					}
				}
			})();
			return result("Recording started — stop it in ContextClip; results will be staged for the next prompt.");
		}

		api.registerCommand({
			name: "rec",
			description: "Open ContextClip recording setup, or attach and manage recordings: /rec [video|audio|mic|audio+sys|system|attach [id]|show|clear|ready|prune].",
			acceptsArgs: true,
			handler: async (ctx) => startFlow(ctx.args ?? ""),
		});

		api.on("before_prompt_build", () => {
			if (!staged) return undefined;
			const current = staged;
			staged = undefined;
			return transformPromptWithStaged(current);
		});

		api.on("session_shutdown", async () => {
			pruning?.abort();
			cancelWatch();
			staged = undefined;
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
