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
	transformInputWithStaged,
	widgetLinesFor,
	type ImageAttachment,
	type StagedRecording,
} from "./staging.ts";

const STATUS_KEY = "video-prompting";
const WIDGET_KEY = "video-prompting";
const REC_WIDGET_KEY = "video-prompting-rec";
const LIVE_WIDGET_KEY = "video-prompting-live";
const WHISPER_STATUS = "⏳ Waiting for Whisper transcript (/rec ready to skip)…";
/** Safety timeout used only while the app status file does not describe the recording (older app). */
const DEFAULT_TRANSCRIPT_WAIT_MS = 60_000;
const STATUS_POLL_MS = 250;
const LIVE_TEXT_MAX_CHARS = 160;
const STEP_MAX_CHARS = 120;

export interface PluginDeps {
	libraryRoot?: () => string;
	requestRecording?: typeof requestRecording;
	requestPrune?: typeof requestPrune;
	waitForNewRecording?: typeof waitForNewRecording;
	/** Safety timeout for the transcript fallback when no status file reports this recording. */
	transcriptWaitMs?: number;
	/** Whether the extension runs inside Gentle Shell; plain Pi hides the Rec button. */
	isGentleShell?: () => boolean;
}

function processingStatus(step: string | null, canSkip: boolean): string {
	const label = displayText(step, STEP_MAX_CHARS) ?? "Processing recording";
	return `⏳ Video Prompting: ${label}${canSkip ? " (/rec ready to skip)" : ""}…`;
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

export function createVideoPromptingExtension(deps: PluginDeps = {}) {
	const getRoot = deps.libraryRoot ?? (() => resolveLibraryRoot());
	const reqRec = deps.requestRecording ?? requestRecording;
	const reqPrune = deps.requestPrune ?? requestPrune;
	const waitNew = deps.waitForNewRecording ?? waitForNewRecording;
	const transcriptWaitMs = deps.transcriptWaitMs ?? DEFAULT_TRANSCRIPT_WAIT_MS;
	const gentleShell = deps.isGentleShell ?? (() => process.env.PI_PROGRAM_STATUS_APP === "gentle-shell");

	return function videoPromptingExtension(pi: ExtensionAPI) {
		let staged: StagedRecording | undefined;
		let activeWatch: AbortController | undefined;
		let transcriptSkip: AbortController | undefined;
		let requesting: AbortController | undefined;
		let pruning: AbortController | undefined;
		let liveText: string | undefined;

		function showLiveText(ctx: ExtensionContext, text: string | undefined) {
			if (text === liveText) return;
			liveText = text;
			ctx.ui.setWidget(
				LIVE_WIDGET_KEY,
				text === undefined ? undefined : [`🎙 Live (provisional, not sent): ${text}`],
				{ placement: "aboveEditor" },
			);
		}

		/**
		 * Follows `<root>/.status/current.json` while a /rec recording runs: shows the
		 * provisional live text (never in the editor) and the app's processing step.
		 * Only a recording that was not finalized before /rec started is followed.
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
					showLiveText(ctx, status.state === "recording" ? displayText(status.liveText, LIVE_TEXT_MAX_CHARS) : undefined);
					const text = status.state === "processing" ? processingStatus(status.step, false) : undefined;
					if (text && text !== shownStatus) {
						shownStatus = text;
						ctx.ui.setStatus(STATUS_KEY, text);
					}
				}
				await sleep(STATUS_POLL_MS, signal);
			}
		}

		function clearUi(ctx: ExtensionContext) {
			if (!ctx.hasUI) return;
			ctx.ui.setStatus(STATUS_KEY, undefined);
			ctx.ui.setWidget(WIDGET_KEY, undefined);
		}

		function stageRecording(ctx: ExtensionContext, rec: LoadedRecording) {
			staged = buildStagedRecording(rec);
			if (!ctx.hasUI) return;
			ctx.ui.setStatus(STATUS_KEY, undefined);
			ctx.ui.setWidget(WIDGET_KEY, widgetLinesFor(staged), { placement: "aboveEditor" });

			// Paste microphone dictation into the editor WITHOUT submitting (Codex-style).
			const prefill = editorPrefillFor(staged);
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

		function cancelWatch(ctx?: ExtensionContext) {
			// The desktop still owns its dialog. Ignore late replies, but keep the request guard until it settles.
			requesting?.abort();
			activeWatch?.abort();
			activeWatch = undefined;
			transcriptSkip?.abort();
			transcriptSkip = undefined;
			if (ctx?.hasUI) {
				ctx.ui.setStatus(STATUS_KEY, undefined);
				showLiveText(ctx, undefined);
			} else {
				// Session ended: the old context is stale, so only forget the widget state.
				liveText = undefined;
			}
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
			ctx.ui.setStatus(STATUS_KEY, "⏳ Review permanent deletion in Video Prompting…");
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
					const detail = failed ? " (may be partially deleted). Check Video Prompting." : ".";
					ctx.ui.notify(`Prune: ${removed} removed, ${skipped} skipped, ${failed} failed${detail}`, failed || skipped ? "warning" : "info");
				}
			} catch {
				if (!pending.signal.aborted) ctx.ui.notify("No prune result. Check Video Prompting before retrying.", "warning");
			} finally {
				pruning = undefined;
				if (!pending.signal.aborted) ctx.ui.setStatus(STATUS_KEY, undefined);
			}
		}

		async function startFlow(ctx: ExtensionContext, argText: string) {
			if (!ctx.hasUI) {
				throw new Error("Video Prompting recording requires an interactive Pi session.");
			}
			const trimmed = argText.trim();
			const [sub, ...rest] = trimmed ? trimmed.split(/\s+/) : [];

			if (pruning) {
				ctx.ui.notify("Finish or cancel the prune confirmation in Video Prompting first.", "warning");
				return;
			}
			if (sub === "prune") {
				if (rest.length) ctx.ui.notify("Usage: /rec prune (no arguments)", "warning");
				else await pruneFlow(ctx);
				return;
			}
			if (sub === "clear" || sub === "cancel") {
				cancelWatch(ctx);
				staged = undefined;
				clearUi(ctx);
				ctx.ui.notify("Detached staged Video Prompting recording.", "info");
				return;
			}

			if (sub === "ready") {
				if (transcriptSkip) {
					transcriptSkip.abort();
					ctx.ui.notify("Attaching recording immediately without waiting longer for Whisper.", "info");
				} else {
					ctx.ui.notify("No pending Whisper wait.", "info");
				}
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
						? "A recording setup or request is already open in Video Prompting."
						: "Already waiting for an active recording. Stop it in Video Prompting, or run /rec clear.",
					"warning",
				);
				return;
			}

			const chosen = sub ? parseModeArg(sub) : { mode: "setup" as const, description: "Recording for chat" };
			if (!chosen) {
				ctx.ui.notify("Usage: /rec [video|audio|mic|audio+sys|system|attach [id]|clear|ready|prune]", "warning");
				return;
			}

			const root = getRoot();
			const baselineIds = new Set(listFinalizedIds(root).map((m) => m.id));

			const request = new AbortController();
			requesting = request;
			ctx.ui.setStatus(
				STATUS_KEY,
				chosen.mode === "setup" ? "⏳ Choose what to record in Video Prompting…" : "⏳ Confirm recording in Video Prompting…",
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
			ctx.ui.setStatus(STATUS_KEY, "● REC (stop in Video Prompting to attach to chat)");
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
					showLiveText(ctx, undefined);

					let finalRec = finished;
					const current = readAppStatus(root);
					const processing = current?.recordingId === finished.id && current.state === "processing";
					if (processing || shouldWaitForTranscript(finished, transcriptWaitMs)) {
						let shownStatus = processing ? processingStatus(current?.step ?? null, true) : WHISPER_STATUS;
						ctx.ui.setStatus(STATUS_KEY, shownStatus);
						const skipCtrl = new AbortController();
						transcriptSkip = skipCtrl;
						const combined = AbortSignal.any([watchController.signal, skipCtrl.signal]);
						finalRec = await waitForProcessing(root, finished, transcriptWaitMs, {
							signal: combined,
							detachSignal: watchController.signal,
							pollMs: STATUS_POLL_MS,
							onProcessing: (status) => {
								const text = processingStatus(status.step, true);
								if (combined.aborted || text === shownStatus) return;
								shownStatus = text;
								ctx.ui.setStatus(STATUS_KEY, text);
							},
						});
						transcriptSkip = undefined;
					}
					if (watchController.signal.aborted) return;
					stageRecording(ctx, finalRec);
				} finally {
					follow.abort();
					if (activeWatch === watchController) {
						activeWatch = undefined;
					}
					transcriptSkip = undefined;
				}
			})();
		}

		pi.on("session_start", (_event, ctx) => {
			if (!ctx.hasUI || ctx.mode !== "tui" || !gentleShell()) return;
			ctx.ui.setWidget(REC_WIDGET_KEY, (tui, theme) => {
				const button = "[ Rec ]";
				const hint = "  Alt+R";
				let disposed = false;
				const visible = () => !disposed && !tui.hasOverlay();
				return {
					render(width) {
						if (!visible()) return [];
						const fullscreen = tui.mode === "fullscreen";
						const label = fullscreen ? button : "Rec";
						if (width >= label.length + hint.length) {
							return [theme.fg(fullscreen ? "accent" : "dim", label) + theme.fg("dim", hint)];
						}
						return fullscreen && width >= button.length ? [theme.fg("accent", button)] : [];
					},
					invalidate() {},
					dispose() { disposed = true; },
					handleMouse(event) {
						if (!visible() || tui.mode !== "fullscreen" || event.width < button.length) return;
						if (
							event.button !== "left" || event.shift || event.alt || event.ctrl ||
							event.y !== 0 || event.x < 0 || event.x >= button.length
						) return;
						// Pi sends `click` only after a handled press and a release without a drag.
						if (event.type === "press") return { handled: true };
						if (event.type !== "click") return;
						void startFlow(ctx, "").catch((error) => ctx.ui.notify(String(error), "error"));
						return { handled: true };
					},
				};
			}, { placement: "belowEditor" });
		});

		pi.registerCommand("rec", {
			description: "Open Video Prompting recording setup, or use /rec with a direct mode, attach, ready, clear, or prune (with desktop confirmation).",
			handler: async (args, ctx) => {
				await startFlow(ctx, args);
			},
		});

		pi.registerShortcut("alt+r", {
			description: "Open Video Prompting recording setup (stages results without sending)",
			handler: async (ctx) => {
				await startFlow(ctx, "");
			},
		});

		pi.on("input", (event, ctx) => {
			if (!staged) return { action: "continue" as const };
			// Let slash commands (like `/rec clear`) run untouched without consuming the staged recording.
			if (event.text.trimStart().startsWith("/")) {
				return { action: "continue" as const };
			}
			const current = staged;
			staged = undefined;
			if (ctx.hasUI) {
				ctx.ui.setWidget(WIDGET_KEY, undefined);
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

		pi.on("session_shutdown", () => {
			pruning?.abort();
			cancelWatch();
			staged = undefined;
		});
	};
}

export default createVideoPromptingExtension();
