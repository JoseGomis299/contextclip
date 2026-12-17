//! Local Whisper transcription behind the backend's [`Transcriber`] seam.
//!
//! [`WhisperTranscriber`] owns a refcounted persistent [`WhisperEngine`] pool
//! so a recording's live preview (`LiveWhisper::start_with_engine`) and its
//! post-Stop final pass share one warm `whisper-server` (zero model reload).
//! When the last active lease drops (no active recording and no in-flight
//! background transcription), the server is shut down immediately so VRAM and
//! RAM are not held idle between recordings.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use recorder_library::{AudioSource, Transcript};
use recorder_transcribe::{
    EngineNotice, EngineProfile, TranscriptionRequest, TranscriptionStatus, Unavailable,
    WhisperConfig, WhisperEngine,
};

use crate::session::{TranscriptOutcome, Transcriber, TranscriberSession, TranscriptionStep};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Default)]
struct EnginePool {
    engine: Option<Arc<WhisperEngine>>,
    active_leases: usize,
}

/// Refcounted lease keeping [`WhisperTranscriber`]'s shared [`WhisperEngine`]
/// warm while a recording (live preview) and/or post-Stop final transcription
/// is active.
///
/// Dropping the last lease removes the engine from the pool, drains any
/// pending fallback notice (safe because no active recording or final pass
/// holds a lease), and calls [`WhisperEngine::shutdown`] outside the pool lock.
pub struct EngineLease {
    pool: Arc<Mutex<EnginePool>>,
    notices: Arc<Mutex<Vec<String>>>,
    engine: Arc<WhisperEngine>,
}

impl EngineLease {
    /// Returns the shared [`WhisperEngine`] backed by this lease.
    pub fn engine(&self) -> Arc<WhisperEngine> {
        Arc::clone(&self.engine)
    }
}

impl Drop for EngineLease {
    fn drop(&mut self) {
        let to_shutdown = {
            let mut state = lock(&self.pool);
            state.active_leases = state.active_leases.saturating_sub(1);
            if state.active_leases == 0 {
                state.engine.take()
            } else {
                None
            }
        };
        if let Some(engine) = to_shutdown {
            drain_engine_notice(&engine, &self.notices);
            engine.shutdown();
        }
    }
}

fn drain_engine_notice(engine: &WhisperEngine, notices: &Mutex<Vec<String>>) {
    if let Some(notice @ EngineNotice::ServerFallback { .. }) = engine.take_notice() {
        lock(notices).push(notice.to_string());
    }
}

/// Transcribes captured audio with whisper.cpp via a session-scoped persistent
/// [`WhisperEngine`], configured by `VIDEO_PROMPTING_WHISPER_CLI` /
/// `VIDEO_PROMPTING_WHISPER_MODEL` (or `%LOCALAPPDATA%\video-prompting\whisper\`)
/// unless an explicit [`WhisperConfig`] is provided.
#[derive(Default)]
pub struct WhisperTranscriber {
    config: Option<WhisperConfig>,
    pool: Arc<Mutex<EnginePool>>,
    notices: Arc<Mutex<Vec<String>>>,
}

impl WhisperTranscriber {
    /// Resolves the installation from the environment when starting a session.
    pub fn from_env() -> Self {
        Self::default()
    }

    pub fn with_config(config: WhisperConfig) -> Self {
        Self { config: Some(config), pool: Arc::default(), notices: Arc::default() }
    }

    /// Acquires a refcounted lease on the shared [`WhisperEngine`], creating
    /// one if idle or reusing the currently active one across overlapping
    /// preview and final transcription work.
    pub fn acquire_lease(&self) -> Result<EngineLease, Unavailable> {
        {
            let mut state = lock(&self.pool);
            if let Some(engine) = state.engine.clone() {
                state.active_leases += 1;
                return Ok(EngineLease {
                    pool: Arc::clone(&self.pool),
                    notices: Arc::clone(&self.notices),
                    engine,
                });
            }
        }
        // Resolve and verify config outside the pool lock.
        let config = match &self.config {
            Some(config) => {
                config.check()?;
                config.clone()
            }
            None => WhisperConfig::from_env()?,
        };
        let mut state = lock(&self.pool);
        let engine = match &state.engine {
            Some(existing) => Arc::clone(existing),
            None => {
                let created = Arc::new(WhisperEngine::new(config));
                state.engine = Some(Arc::clone(&created));
                created
            }
        };
        state.active_leases += 1;
        Ok(EngineLease {
            pool: Arc::clone(&self.pool),
            notices: Arc::clone(&self.notices),
            engine,
        })
    }

    /// Returns whether a persistent [`WhisperEngine`] is currently held in the pool.
    /// Does not touch `WhisperEngine`'s inference lock.
    pub fn has_active_engine(&self) -> bool {
        lock(&self.pool).engine.is_some()
    }

    /// Returns the number of currently active leases on the shared engine.
    pub fn active_leases(&self) -> usize {
        lock(&self.pool).active_leases
    }
}

impl Transcriber for WhisperTranscriber {
    fn transcribe(&self, narration: &Path) -> TranscriptOutcome {
        self.transcribe_audio(narration, AudioSource::Microphone, &mut |_| {})
    }

    fn transcribe_audio(
        &self,
        wav: &Path,
        source: AudioSource,
        step: &mut dyn FnMut(TranscriptionStep),
    ) -> TranscriptOutcome {
        let lease = match self.acquire_lease() {
            Ok(lease) => lease,
            Err(why) => {
                step(TranscriptionStep::CheckingInstallation);
                return TranscriptOutcome::Unavailable(unavailable_reason(&why));
            }
        };
        // Captured WAVs start at media time zero (gaps are silence).
        let request =
            TranscriptionRequest { wav: wav.to_path_buf(), source, media_origin: Duration::ZERO };
        let engine = lease.engine();
        let outcome = match engine.transcribe_with_steps(&request, step) {
            Ok(TranscriptionStatus::Completed(transcript)) => {
                TranscriptOutcome::Completed(transcript)
            }
            Ok(TranscriptionStatus::Unavailable(why)) => {
                TranscriptOutcome::Unavailable(unavailable_reason(&why))
            }
            Err(error) => TranscriptOutcome::Failed(error.to_string()),
        };
        // Safe on the background transcription thread right after inference finishes.
        drain_engine_notice(&engine, &self.notices);
        drop(lease);
        outcome
    }

    fn begin_session(&self) -> Option<TranscriberSession> {
        let lease = self.acquire_lease().ok()?;
        let engine = lease.engine();
        Some(TranscriberSession::new(Some(engine), Box::new(lease)))
    }

    fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.notices))
    }
}

/// Summary of what the live preview observed during a recording, evaluated at
/// Stop to decide whether preview text can be reused without losing quality
/// relative to an [`EngineProfile::Final`] pass over the finalized WAV.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewSummary {
    /// Decoding profile used during live preview (`EngineProfile::Preview` for
    /// `LiveWhisper`'s 4-second greedy windows).
    pub profile: EngineProfile,
    /// The single audio source live preview listened to.
    pub source: AudioSource,
    /// Number of separate decode windows emitted by preview.
    pub window_count: usize,
    /// Number of captured source frames decoded by preview.
    pub decoded_frames: u64,
    /// Total source frames captured for the previewed source before Stop.
    pub total_frames: u64,
    /// Packets rejected/skipped before reaching preview (`try_push == false`).
    pub dropped_packets: u64,
    /// Timeline discontinuities (pause/resume, format change, timestamp gap).
    pub discontinuities: u64,
    /// Preview was cancelled (e.g. encoder overrun) or stopped with an error.
    pub interrupted: bool,
    /// Completed transcript when preview decoded a single contiguous pass.
    pub transcript: Option<Transcript>,
}

/// Why live preview text cannot replace the [`EngineProfile::Final`] pass
/// without risking quality degradation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewReuseRejection {
    /// Preview ran degraded decoding (`EngineProfile::Preview`: greedy
    /// `beam_size=1`, `best_of=1`, `audio_ctx=256`, `temperature_inc=0.0`).
    DegradedProfile,
    /// Recording captured multiple audio tracks (or a track different from
    /// preview's source), so the final pass must evaluate the finalized WAVs.
    SourceMismatchOrMultiTrack,
    /// Preview was interrupted by encoder overrun, cancellation, or error.
    Interrupted,
    /// Timeline had pauses, format changes, or timestamp discontinuities.
    Discontinuity,
    /// One or more audio packets were dropped before reaching preview.
    DroppedPackets,
    /// Preview split audio across multiple independent windows (risking split
    /// words and missing cross-window decoder context) or decoded zero windows.
    NotSingleWindow,
    /// Preview did not decode 100% of captured frames (e.g. undecoded tail).
    IncompleteCoverage,
    /// Preview produced no completed transcript to reuse.
    NoTranscript,
}

/// Decision of the lossless preview-reuse gate at Stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewReuseDecision {
    /// Provably lossless: preview decoded 100% of the exact single recorded
    /// audio track in one contiguous [`EngineProfile::Final`] pass with zero
    /// dropped packets, zero discontinuities, and zero interruption.
    ReuseTranscript(Transcript),
    /// Cannot reuse preview text without risking quality loss; run the full
    /// [`EngineProfile::Final`] pass on the finalized WAV while reusing the
    /// already-warm [`WhisperEngine`] server (100% lossless, zero model reload).
    RunFinalWithWarmEngine(PreviewReuseRejection),
}

/// Decides whether a recording's live preview transcript is provably lossless
/// compared to running [`EngineProfile::Final`] on the finalized WAV.
///
/// Proof invariant — preview text may replace the final pass **only** when all
/// eight conditions hold simultaneously:
/// 1. `summary.profile == EngineProfile::Final` (identical beam/context params).
/// 2. `recorded_audio == [summary.source]` (single track matching preview).
/// 3. `!summary.interrupted` (no overrun cancellation or runtime error).
/// 4. `summary.discontinuities == 0` (no pause/resume or format breaks).
/// 5. `summary.dropped_packets == 0` (no skipped audio packets).
/// 6. `summary.window_count == 1` (single contiguous decode, no window cuts).
/// 7. `summary.total_frames > 0 && summary.decoded_frames == summary.total_frames`
///    (100% exact frame coverage with no undecoded tail).
/// 8. `summary.transcript.is_some()` (a completed transcript exists).
///
/// Because `LiveWhisper` uses `EngineProfile::Preview` over 4-second windows,
/// live recordings always take [`PreviewReuseDecision::RunFinalWithWarmEngine`]:
/// full beam-search quality is preserved while reusing the warm `whisper-server`.
pub fn evaluate_preview_reuse(
    summary: &PreviewSummary,
    recorded_audio: &[AudioSource],
) -> PreviewReuseDecision {
    if summary.profile != EngineProfile::Final {
        return PreviewReuseDecision::RunFinalWithWarmEngine(
            PreviewReuseRejection::DegradedProfile,
        );
    }
    if recorded_audio != [summary.source] {
        return PreviewReuseDecision::RunFinalWithWarmEngine(
            PreviewReuseRejection::SourceMismatchOrMultiTrack,
        );
    }
    if summary.interrupted {
        return PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::Interrupted);
    }
    if summary.discontinuities > 0 {
        return PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::Discontinuity);
    }
    if summary.dropped_packets > 0 {
        return PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::DroppedPackets);
    }
    if summary.window_count != 1 {
        return PreviewReuseDecision::RunFinalWithWarmEngine(
            PreviewReuseRejection::NotSingleWindow,
        );
    }
    if summary.total_frames == 0 || summary.decoded_frames != summary.total_frames {
        return PreviewReuseDecision::RunFinalWithWarmEngine(
            PreviewReuseRejection::IncompleteCoverage,
        );
    }
    match &summary.transcript {
        Some(transcript) => {
            if !transcript.segments.iter().all(|segment| segment.source == summary.source) {
                return PreviewReuseDecision::RunFinalWithWarmEngine(
                    PreviewReuseRejection::SourceMismatchOrMultiTrack,
                );
            }
            PreviewReuseDecision::ReuseTranscript(transcript.clone())
        }
        None => PreviewReuseDecision::RunFinalWithWarmEngine(PreviewReuseRejection::NoTranscript),
    }
}

/// The one recorded source the live preview follows: the microphone when it
/// really opened (the user's voice), otherwise the single recorded loopback.
pub(crate) fn preview_source(recorded: &[AudioSource]) -> Option<AudioSource> {
    recorded.iter().copied().find(|&source| source == AudioSource::Microphone).or_else(|| recorded.first().copied())
}

/// Longest live caption shown on screen; older words scroll off the left.
pub(crate) const LIVE_CAPTION_CHARS: usize = 120;

/// The on-screen caption for one preview window: trimmed segment text without
/// control characters, keeping the newest `LIVE_CAPTION_CHARS` characters.
/// `None` when the window produced no text.
pub(crate) fn live_caption_text(transcript: &recorder_library::Transcript) -> Option<String> {
    let text: String = transcript.segments.iter().map(|s| s.text.trim()).filter(|t| !t.is_empty())
        .collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).collect();
    if text.is_empty() {
        return None;
    }
    let skip = text.chars().count().saturating_sub(LIVE_CAPTION_CHARS);
    let tail: String = text.chars().skip(skip).collect();
    Some(if skip > 0 { format!("Live: …{tail}") } else { format!("Live: {tail}") })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(texts: &[&str]) -> recorder_library::Transcript {
        recorder_library::Transcript {
            language: None,
            segments: texts.iter().enumerate().map(|(i, text)| recorder_library::TranscriptSegment {
                start_ms: i as u64 * 1_000,
                end_ms: i as u64 * 1_000 + 900,
                source: AudioSource::Microphone,
                text: (*text).into(),
            }).collect(),
        }
    }

    #[test]
    fn live_caption_joins_trims_strips_controls_and_keeps_the_newest_text() {
        assert_eq!(live_caption_text(&window(&[" hola ", "", "mundo\u{7}\n"])).as_deref(), Some("Live: hola mundo"));
        assert_eq!(live_caption_text(&window(&["  ", ""])), None);
        let long = "a".repeat(LIVE_CAPTION_CHARS) + "XYZ";
        let caption = live_caption_text(&window(&[&long])).unwrap();
        assert_eq!(caption.chars().count(), "Live: …".chars().count() + LIVE_CAPTION_CHARS);
        assert!(caption.starts_with("Live: …") && caption.ends_with("XYZ"), "{caption}");
    }

    #[test]
    fn preview_prefers_the_negotiated_microphone_otherwise_the_recorded_loopback() {
        use AudioSource::*;
        for (recorded, expected) in [
            (&[Application, Microphone][..], Some(Microphone)),
            (&[Microphone, System][..], Some(Microphone)),
            (&[Microphone][..], Some(Microphone)),
            (&[Application][..], Some(Application)),
            (&[System][..], Some(System)),
            (&[][..], None),
        ] {
            assert_eq!(preview_source(recorded), expected, "{recorded:?}");
        }
    }
}

pub fn unavailable_reason(why: &Unavailable) -> String {
    match why {
        Unavailable::CliNotConfigured => "set VIDEO_PROMPTING_WHISPER_CLI to the whisper-cli executable".into(),
        Unavailable::ModelNotConfigured => "set VIDEO_PROMPTING_WHISPER_MODEL to a ggml model file".into(),
        Unavailable::CliNotFound(path) => format!("whisper-cli not found at {}", path.display()),
        Unavailable::ModelNotFound(path) => format!("Whisper model not found at {}", path.display()),
    }
}
