import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import {
	latestFinalizedRecording,
	listFinalizedIds,
	loadRecording,
	resolveLibraryRoot,
	waitForNewRecording,
	waitForTranscript,
	type LoadedRecording,
} from "./library.ts";
import { requestRecording, type RecordingMode } from "./pipe.ts";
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
const DEFAULT_TRANSCRIPT_WAIT_MS = 12_000;

export interface PluginDeps {
	libraryRoot?: () => string;
	requestRecording?: typeof requestRecording;
	waitForNewRecording?: typeof waitForNewRecording;
	waitForTranscript?: typeof waitForTranscript;
	transcriptWaitMs?: number;
}

const MODE_CHOICES: Array<{ label: string; mode: RecordingMode; description: string }> = [
	{ label: "Audio only (microphone) — voice prompt", mode: "audio_mic", description: "Audio voice note for chat" },
	{ label: "Audio only (microphone + system)", mode: "audio_mic_and_system", description: "Audio recording (mic + system) for chat" },
	{ label: "Audio only (system)", mode: "audio_system", description: "System audio recording for chat" },
	{ label: "Screen / window (current app source)", mode: "selected", description: "Screen recording for chat" },
];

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
	const waitNew = deps.waitForNewRecording ?? waitForNewRecording;
	const waitTr = deps.waitForTranscript ?? waitForTranscript;
	const transcriptWaitMs = deps.transcriptWaitMs ?? DEFAULT_TRANSCRIPT_WAIT_MS;

	return function videoPromptingExtension(pi: ExtensionAPI) {
		let staged: StagedRecording | undefined;
		let activeWatch: AbortController | undefined;
		let transcriptSkip: AbortController | undefined;
		let requesting = false;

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

			// Paste spoken transcript into the editor WITHOUT submitting (Codex-style).
			const prefill = editorPrefillFor(staged);
			if (prefill) {
				const existing = ctx.ui.getEditorText?.() ?? "";
				const separator = existing.length > 0 && !/\s$/.test(existing) ? " " : "";
				ctx.ui.pasteToEditor(`${separator}${prefill}`);
			}
			ctx.ui.notify(
				staged.transcriptText
					? `Attached "${rec.metadata.title}" — transcript pasted into chat (not sent).`
					: `Attached "${rec.metadata.title}" — press Enter to send or /rec clear to detach.`,
				"info",
			);
		}

		function cancelWatch(ctx?: ExtensionContext) {
			activeWatch?.abort();
			activeWatch = undefined;
			transcriptSkip?.abort();
			transcriptSkip = undefined;
			if (ctx?.hasUI) {
				ctx.ui.setStatus(STATUS_KEY, undefined);
			}
		}

		async function startFlow(ctx: ExtensionContext, argText: string) {
			if (!ctx.hasUI) {
				throw new Error("Video Prompting recording requires an interactive Pi session.");
			}
			const trimmed = argText.trim();
			const [sub, ...rest] = trimmed ? trimmed.split(/\s+/) : [];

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
						? "A recording confirmation dialog is already open in Video Prompting."
						: "Already waiting for an active recording. Stop it in Video Prompting, or run /rec clear.",
					"warning",
				);
				return;
			}

			let chosen = sub ? parseModeArg(sub) : undefined;
			if (!chosen) {
				if (sub) {
					ctx.ui.notify("Usage: /rec [video|audio|mic|audio+sys|system|attach [id]|clear|ready]", "warning");
					return;
				}
				const picked = await ctx.ui.select(
					"Record with Video Prompting (added to chat without sending)",
					MODE_CHOICES.map((c) => c.label),
				);
				if (!picked) return;
				const match = MODE_CHOICES.find((c) => c.label === picked);
				if (!match) return;
				if (requesting || activeWatch) {
					ctx.ui.notify(
						requesting
							? "A recording confirmation dialog is already open in Video Prompting."
							: "Already waiting for an active recording. Stop it in Video Prompting, or run /rec clear.",
						"warning",
					);
					return;
				}
				chosen = { mode: match.mode, description: match.description };
			}

			const root = getRoot();
			const baselineIds = new Set(listFinalizedIds(root).map((m) => m.id));

			ctx.ui.setStatus(STATUS_KEY, "⏳ Confirm recording in Video Prompting…");
			requesting = true;
			let reply;
			try {
				reply = await reqRec({ mode: chosen.mode, description: chosen.description, client: "pi" });
			} finally {
				requesting = false;
			}
			if (!reply.approved) {
				ctx.ui.setStatus(STATUS_KEY, undefined);
				ctx.ui.notify(reply.error ? `Recording not started: ${reply.error}` : "Recording request declined.", "warning");
				return;
			}

			const watchController = new AbortController();
			activeWatch = watchController;
			ctx.ui.setStatus(STATUS_KEY, "● REC (stop in Video Prompting to attach to chat)");
			ctx.ui.notify("Recording started — stop it when ready and results will be staged into your chat box.", "info");

			// Watch asynchronously in the background so the user can keep using Pi while recording.
			void (async () => {
				try {
					const finished = await waitNew(root, baselineIds, { signal: watchController.signal });
					if (!finished || watchController.signal.aborted) return;

					let finalRec = finished;
					if (finished.narrationPath && !finished.transcript && transcriptWaitMs > 0) {
						ctx.ui.setStatus(STATUS_KEY, "⏳ Waiting for Whisper transcript (/rec ready to skip)…");
						const skipCtrl = new AbortController();
						transcriptSkip = skipCtrl;
						const combined = AbortSignal.any([watchController.signal, skipCtrl.signal]);
						finalRec = await waitTr(root, finished, transcriptWaitMs, { signal: combined });
						transcriptSkip = undefined;
					}
					if (watchController.signal.aborted) return;
					stageRecording(ctx, finalRec);
				} finally {
					if (activeWatch === watchController) {
						activeWatch = undefined;
					}
					transcriptSkip = undefined;
				}
			})();
		}

		pi.registerCommand("rec", {
			description: "Record audio or video with Video Prompting and stage results into the chat without sending.",
			handler: async (args, ctx) => {
				await startFlow(ctx, args);
			},
		});

		pi.registerShortcut("alt+r", {
			description: "Record audio or video with Video Prompting (stages into chat without sending)",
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
			cancelWatch();
			staged = undefined;
		});
	};
}

export default createVideoPromptingExtension();
