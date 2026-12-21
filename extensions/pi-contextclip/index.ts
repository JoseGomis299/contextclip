import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import {
	latestFinalizedRecording,
	listFinalizedIds,
	loadRecording,
	resolveLibraryRoot,
	shouldWaitForTranscript,
	sleep,
	waitForNewRecording,
	type LoadedRecording,
} from "./library.ts";
import { displayText, readAppStatus, waitForProcessing } from "./status.ts";
import { requestPrune, requestRecording, type ControlReply, type RecordingMode } from "./pipe.ts";
import {
	buildStagedRecording,
	editorPrefillFor,
	stagedPreviewFor,
	transformInputWithStaged,
	type ImageAttachment,
	type StagedRecording,
} from "./staging.ts";
import { clearAttachmentWidget, setAttachmentWidget } from "./widget.ts";
import { spawnNarrationChild, watchNarration, type NarrationState } from "./narrate.ts";

const NARRATE_STATUS_KEY = "contextclip-narrate";
const NARRATE_STATUS: Record<NarrationState, string> = {
	starting: "Starting (Alt+N pause, Alt+J close)",
	listening: "Listening (Enter or Alt+N pauses; Alt+J closes)",
	draining: "Finishing speech (Alt+J to close)",
	paused: "Paused (Enter sends, Alt+N resumes, Alt+J closes)",
};
const STATUS_KEY = "contextclip";
const WHISPER_STATUS = "⏳ Waiting for Whisper transcript (/rec ready to skip)…";
/** Safety timeout for legacy transcript waiting without a matching app status. */
const DEFAULT_TRANSCRIPT_WAIT_MS = 60_000;
const STATUS_POLL_MS = 250;
const STEP_MAX_CHARS = 120;

export interface PluginDeps {
	libraryRoot?: () => string;
	requestRecording?: typeof requestRecording;
	requestPrune?: typeof requestPrune;
	spawnNarration?: typeof spawnNarrationChild;
	waitForNewRecording?: typeof waitForNewRecording;
	/** Safety timeout for the transcript fallback when no status file reports this recording. */
	transcriptWaitMs?: number;
}

function processingStatus(step: string | null, canSkip: boolean): string {
	const label = displayText(step, STEP_MAX_CHARS) ?? "Processing recording";
	return `⏳ ContextClip: ${label}${canSkip ? " (/rec ready to skip)" : ""}…`;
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

export function createContextClipExtension(deps: PluginDeps = {}) {
	const getRoot = deps.libraryRoot ?? (() => resolveLibraryRoot());
	const reqRec = deps.requestRecording ?? requestRecording;
	const reqPrune = deps.requestPrune ?? requestPrune;
	const waitNew = deps.waitForNewRecording ?? waitForNewRecording;
	const transcriptWaitMs = deps.transcriptWaitMs ?? DEFAULT_TRANSCRIPT_WAIT_MS;

	return function contextClipExtension(pi: ExtensionAPI) {
		let staged: StagedRecording | undefined;
		let activeWatch: AbortController | undefined;
		let processingSkip: AbortController | undefined;
		let requesting: AbortController | undefined;
		let pruning: AbortController | undefined;
		let narration: ReturnType<typeof watchNarration> | undefined;
		let consent: AbortController | undefined;

		/**
		 * Shows the app's processing step for a /rec recording that was not
		 * finalized before /rec started.
		 */
		async function followRecordingStatus(
			ctx: ExtensionContext,
			root: string,
			baselineIds: Set<string>,
			signal: AbortSignal,
		) {
			let followedId: string | undefined;
			let shownStatus: string | undefined;
			while (!signal.aborted) {
				const status = readAppStatus(root);
				const id = status?.recordingId;
				if (status && id && !baselineIds.has(id) && (followedId ? id === followedId : status.state === "recording")) {
					followedId = id;
					const text = status.state === "processing" ? processingStatus(status.step, false) : undefined;
					if (text && text !== shownStatus) {
						shownStatus = text;
						ctx.ui.setStatus(STATUS_KEY, text);
					}
				}
				await sleep(STATUS_POLL_MS, signal);
			}
		}

		function detachRecording(ctx: ExtensionContext) {
			cancelWatch();
			staged = undefined;
			if (!ctx.hasUI) return;
			ctx.ui.setStatus(STATUS_KEY, undefined);
			clearAttachmentWidget(ctx);
			ctx.ui.notify("Detached staged ContextClip recording.", "info");
		}

		async function showRecording(ctx: ExtensionContext) {
			if (!ctx.hasUI) return;
			if (!staged) {
				ctx.ui.notify("No staged ContextClip recording.", "info");
				return;
			}
			try {
				await ctx.ui.editor("Attached ContextClip recording (preview only; edits are discarded)", stagedPreviewFor(staged));
			} catch {
				ctx.ui.notify("Could not open the staged ContextClip recording preview.", "warning");
			}
		}

		function stageRecording(ctx: ExtensionContext, rec: LoadedRecording, skippedWait = false) {
			const current = buildStagedRecording(rec);
			staged = current;
			if (!ctx.hasUI) return;
			if (skippedWait) {
				const missing: string[] = [];
				if (!rec.transcript) missing.push("transcript");
				if (rec.media === "video" && current.overviewPages.length === 0) missing.push("overview grids");
				ctx.ui.notify(
					missing.length ? `Attaching recording immediately. Missing: ${missing.join(" and ")}.`
						: "Attaching recording immediately with available results.",
					"info",
				);
			}
			ctx.ui.setStatus(STATUS_KEY, undefined);
			setAttachmentWidget(ctx, current, {
				detach: () => { if (staged === current) detachRecording(ctx); },
				view: () => { if (staged === current) void showRecording(ctx); },
			});

			// Paste microphone dictation into the editor WITHOUT submitting (Codex-style).
			const prefill = editorPrefillFor(current);
			if (prefill) {
				const existing = ctx.ui.getEditorText?.() ?? "";
				const separator = existing.length > 0 && !/\s$/.test(existing) ? " " : "";
				ctx.ui.pasteToEditor(`${separator}${prefill}`);
			}
			ctx.ui.notify(
				prefill
					? `Attached "${rec.metadata.title}" — transcript pasted into chat (not sent).`
					: `Attached "${rec.metadata.title}" — press Enter to send or /rec clear to detach.`,
				"info",
			);
		}

		function cancelWatch() {
			// The desktop still owns its dialog. Ignore late replies, but keep the request guard until it settles.
			requesting?.abort();
			activeWatch?.abort();
			activeWatch = undefined;
			processingSkip?.abort();
			processingSkip = undefined;
		}

		async function pruneFlow(ctx: ExtensionContext) {
			if (staged) {
				ctx.ui.notify("Send or detach the staged recording with /rec clear before pruning.", "warning");
				return;
			}
			if (requesting || activeWatch) {
				ctx.ui.notify("Finish the recording or run /rec clear before pruning.", "warning");
				return;
			}
			const pending = new AbortController();
			pruning = pending;
			ctx.ui.setStatus(STATUS_KEY, "⏳ Review permanent deletion in ContextClip…");
			try {
				const reply = await reqPrune();
				if (pending.signal.aborted) return;
				if (!reply.approved) {
					if (reply.error) ctx.ui.notify(`Prune not completed: ${reply.error}`, "warning");
					else ctx.ui.notify("Prune canceled or timed out. No recordings were deleted.", "info");
					return;
				}
				const { removed, skipped, failed } = reply.prune!;
				if (removed + skipped + failed === 0) {
					ctx.ui.notify("No finalized recordings qualify for retention pruning.", "info");
				} else {
					const detail = failed ? " (may be partially deleted). Check ContextClip." : ".";
					ctx.ui.notify(`Prune: ${removed} removed, ${skipped} skipped, ${failed} failed${detail}`, failed || skipped ? "warning" : "info");
				}
			} catch {
				if (!pending.signal.aborted) ctx.ui.notify("No prune result. Check ContextClip before retrying.", "warning");
			} finally {
				pruning = undefined;
				if (!pending.signal.aborted) ctx.ui.setStatus(STATUS_KEY, undefined);
			}
		}

		async function startFlow(ctx: ExtensionContext, argText: string) {
			if (!ctx.hasUI) {
				throw new Error("ContextClip recording requires an interactive Pi session.");
			}
			const trimmed = argText.trim();
			const [sub, ...rest] = trimmed ? trimmed.split(/\s+/) : [];

			if (pruning) {
				ctx.ui.notify("Finish or cancel the prune confirmation in ContextClip first.", "warning");
				return;
			}
			if (sub === "prune") {
				if (rest.length) ctx.ui.notify("Usage: /rec prune (no arguments)", "warning");
				else await pruneFlow(ctx);
				return;
			}
			if (sub === "clear" || sub === "cancel") {
				detachRecording(ctx);
				return;
			}
			if (sub === "show") {
				if (rest.length) ctx.ui.notify("Usage: /rec show (no arguments)", "warning");
				else await showRecording(ctx);
				return;
			}

			if (sub === "ready") {
				if (processingSkip) processingSkip.abort();
				else ctx.ui.notify("No pending recording processing wait.", "info");
				return;
			}

			if (sub === "attach") {
				const root = getRoot();
				const targetId = rest[0]?.trim();
				const rec = targetId ? loadRecording(root, targetId) : latestFinalizedRecording(root);
				if (!rec) {
					ctx.ui.notify(
						targetId ? `Recording ${targetId} not found or not finalized.` : "No finalized recordings found.",
						"warning",
					);
					return;
				}
				stageRecording(ctx, rec);
				return;
			}

			if (requesting || activeWatch) {
				ctx.ui.notify(
					requesting
						? "A recording setup or request is already open in ContextClip."
						: "Already waiting for an active recording. Stop it in ContextClip, or run /rec clear.",
					"warning",
				);
				return;
			}

			const chosen = sub ? parseModeArg(sub) : { mode: "setup" as const, description: "Recording for chat" };
			if (!chosen) {
				ctx.ui.notify("Usage: /rec [video|audio|mic|audio+sys|system|attach [id]|show|clear|ready|prune]", "warning");
				return;
			}

			const root = getRoot();
			const baselineIds = new Set(listFinalizedIds(root).map((m) => m.id));

			const request = new AbortController();
			requesting = request;
			ctx.ui.setStatus(
				STATUS_KEY,
				chosen.mode === "setup" ? "⏳ Choose what to record in ContextClip…" : "⏳ Starting recording in ContextClip…",
			);
			let reply: ControlReply;
			try {
				reply = await reqRec({ ...chosen, client: "pi" });
			} catch (error) {
				reply = { id: null, approved: false, error: error instanceof Error ? error.message : String(error) };
			} finally {
				requesting = undefined;
			}
			if (request.signal.aborted) return;
			if (!reply.approved) {
				ctx.ui.setStatus(STATUS_KEY, undefined);
				if (reply.error) ctx.ui.notify(`Recording not started: ${reply.error}`, "warning");
				else if (chosen.mode === "setup") ctx.ui.notify("Capture setup canceled.", "info");
				else ctx.ui.notify("Recording request declined.", "warning");
				return;
			}

			const watchController = new AbortController();
			activeWatch = watchController;
			ctx.ui.setStatus(STATUS_KEY, "● REC (stop in ContextClip to attach to chat)");
			ctx.ui.notify("Recording started — stop it when ready and results will be staged into your chat box.", "info");

			// Watch asynchronously in the background so the user can keep using Pi while recording.
			const follow = new AbortController();
			void followRecordingStatus(ctx, root, baselineIds, AbortSignal.any([watchController.signal, follow.signal]))
				.catch(() => {});
			void (async () => {
				try {
					const finished = await waitNew(root, baselineIds, { signal: watchController.signal });
					follow.abort();
					if (!finished || watchController.signal.aborted) return;

					let finalRec = finished;
					let skippedWait = false;
					const current = readAppStatus(root);
					const processing = current?.recordingId === finished.id && current.state === "processing";
					if (processing || finished.metadata.keyframes?.status === "pending" || shouldWaitForTranscript(finished, transcriptWaitMs)) {
						let shownStatus: string | undefined;
						const skipCtrl = new AbortController();
						processingSkip = skipCtrl;
						const combined = AbortSignal.any([watchController.signal, skipCtrl.signal]);
						finalRec = await waitForProcessing(root, finished, transcriptWaitMs, {
							signal: combined,
							detachSignal: watchController.signal,
							pollMs: STATUS_POLL_MS,
							onWait: (status) => {
								const text = status === "transcript" ? WHISPER_STATUS
									: processingStatus(status === "overview" ? "Waiting for overview grids" : status.step, true);
								if (combined.aborted || text === shownStatus) return;
								shownStatus = text;
								ctx.ui.setStatus(STATUS_KEY, text);
							},
						});
						skippedWait = skipCtrl.signal.aborted;
					}
					if (watchController.signal.aborted) return;
					stageRecording(ctx, finalRec, skippedWait);
				} finally {
					follow.abort();
					if (activeWatch === watchController) {
						activeWatch = undefined;
						processingSkip = undefined;
					}
				}
			})();
		}

		pi.registerCommand("rec", {
			description: "Open ContextClip recording setup, or use /rec with a direct mode, attach, show (preview), ready (attach without waiting for processing), clear, or prune (with desktop confirmation).",
			handler: async (args, ctx) => {
				await startFlow(ctx, args);
			},
		});

		pi.registerShortcut("alt+r", {
			description: "Open ContextClip recording setup (stages results without sending)",
			handler: async (ctx) => {
				await startFlow(ctx, "");
			},
		});

		pi.registerShortcut("alt+x", {
			description: "Detach the staged ContextClip recording",
			handler: async (ctx) => {
				if (staged && ctx.hasUI) detachRecording(ctx);
			},
		});

		pi.registerShortcut("alt+w", {
			description: "View the staged ContextClip recording",
			handler: async (ctx) => {
				if (staged) await showRecording(ctx);
			},
		});

		pi.registerCommand("narrate", {
			description: "Dictate into your draft with local Whisper (Alt+N pauses/resumes; Alt+J closes)",
			handler: async (args, ctx) => {
				if (ctx.mode !== "tui") return;
				if (args.trim()) {
					ctx.ui.notify("Usage: /narrate (no arguments)", "warning");
					return;
				}
				if (consent || narration) {
					ctx.ui.notify("A dictation session is already opening, active, or closing.", "info");
					return;
				}
				// Extension commands can also be triggered by injected messages.
				// Require a local choice before launching a microphone-capable child.
				const prompt = consent = new AbortController();
				const allow = "Start microphone dictation";
				try {
					const choice = await ctx.ui.select("Use the default microphone and local Whisper to dictate into the draft?", ["Cancel", allow], { signal: prompt.signal });
					if (choice !== allow || prompt.signal.aborted) return;
				} finally {
					consent = undefined;
				}
				let child: ReturnType<typeof spawnNarrationChild>;
				try {
					child = (deps.spawnNarration ?? spawnNarrationChild)();
				} catch {
					ctx.ui.notify("Could not launch ContextClip dictation.", "warning");
					return;
				}
				if (!child) {
					ctx.ui.notify("ContextClip was not found. Install it or set CONTEXTCLIP_APP.", "warning");
					return;
				}
				const showState = (state: NarrationState | undefined) => ctx.ui.setStatus(NARRATE_STATUS_KEY, state ? `Dictation: ${NARRATE_STATUS[state]}` : undefined);
				const session = narration = watchNarration(child, showState, (text) => {
					ctx.ui.pasteToEditor((ctx.ui.getEditorText() ? " " : "") + text);
				}, (message) => ctx.ui.notify(message, "warning"));
				showState(session.state);
				void session.done.then(() => { narration = undefined; });
			},
		});

		pi.registerShortcut("alt+n", {
			description: "Pause or resume /narrate dictation",
			handler: async (ctx) => {
				if (ctx.mode !== "tui") return;
				if (narration?.state === "paused") narration.resume();
				else narration?.pause();
			},
		});

		pi.registerShortcut("alt+j", {
			description: "Close /narrate dictation without sending",
			handler: async (ctx) => {
				if (ctx.mode === "tui") narration?.close();
			},
		});

		pi.on("input", (event, ctx) => {
			// Slash commands neither pause dictation nor consume the staged recording.
			if (event.text.trimStart().startsWith("/")) return { action: "continue" as const };
			const session = narration;
			if (session?.state && ctx.mode === "tui" && event.source === "interactive" &&
				event.streamingBehavior !== "followUp" && event.text.trim()) {
				if (session.state === "paused") session.close();
				else {
					// Pi clears the editor before input. Never restore over a newer edit,
					// or wait for the child before restoring the submitted draft.
					if (ctx.ui.getEditorText() === "") ctx.ui.setEditorText(event.text);
					session.pause();
					return { action: "handled" as const };
				}
			}
			if (!staged) return { action: "continue" as const };
			const current = staged;
			staged = undefined;
			if (ctx.hasUI) {
				clearAttachmentWidget(ctx);
			}
			const transformed = transformInputWithStaged(
				event.text,
				event.images as ImageAttachment[] | undefined,
				current,
			);
			return {
				action: "transform" as const,
				text: transformed.text,
				images: transformed.images,
			};
		});

		pi.on("session_shutdown", async () => {
			pruning?.abort();
			cancelWatch();
			staged = undefined;
			consent?.abort();
			narration?.close();
			await narration?.done;
		});
	};
}

export default createContextClipExtension();
