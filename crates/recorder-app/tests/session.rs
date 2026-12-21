//! Start/stop/finalize/screenshot/transcription orchestration of the real
//! backend, with fake media and transcription behind its two seams and a
//! real library in a temp folder.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use recorder_app::config::{Config, VideoSettings};
use recorder_app::control::{Decision, PruneResult};
use recorder_app::session::{
    Frame, Media, MediaSession, Outcome, ProcessingStage, RecordingSession, Refusal, Request, SessionError,
    StartPlan, StartRequest, Started, TranscriptOutcome, Transcriber, TranscriptionStep,
};
#[cfg(windows)]
use recorder_app::session::library_root;
use recorder_app::sources::{AudioSettings, ScreenRect, Source, SourceKind};
use recorder_app::transcription::WhisperTranscriber;
use recorder_audio::CaptureSource;
use recorder_frames::Image;
use recorder_frames::similarity::Fingerprint;
use recorder_interaction::{ComposedFrame, PixelRect, RegionCapture, RgbaLayer, Size};
use recorder_library::{
    AudioSource, Finalization, Library, NewRecording, RecordingPackage, RecordingState, Transcript, TranscriptSegment,
};

type Calls = Rc<RefCell<Vec<String>>>;

#[derive(Default, Clone)]
struct Script {
    /// Audio the media layer ends up recording (after its own fallbacks).
    recorded: Vec<AudioSource>,
    notices: Vec<String>,
    fail_start: bool,
    fail_stop: bool,
    reject_next_screenshot: Cell<bool>,
    narration: bool,
    loopback_wav: Option<recorder_audio::AudioSource>,
    /// Raised by the running session, e.g. a device unplugged mid-recording.
    runtime_notice: Option<String>,
    /// A summary the session reports only when the recording ends.
    closing_notice: Option<String>,
}

struct FakeMedia {
    calls: Calls,
    script: Script,
    requests: Rc<RefCell<Vec<Vec<CaptureSource>>>>,
    video_requests: Rc<RefCell<Vec<VideoSettings>>>,
    overlay_ptrs: Rc<RefCell<Vec<Option<usize>>>>,
}

struct FakeSession {
    calls: Calls,
    package: RecordingPackage,
    audio_only: bool,
    script: Script,
    overlay_ptrs: Rc<RefCell<Vec<Option<usize>>>>,
}

impl Media for FakeMedia {
    type Session = FakeSession;

    fn start(
        &mut self,
        request: StartRequest<'_>,
        create: &mut dyn FnMut(&[AudioSource]) -> Result<RecordingPackage, String>,
    ) -> Result<Started<FakeSession>, String> {
        self.requests.borrow_mut().push(request.audio.clone());
        self.video_requests.borrow_mut().push(request.video);
        self.calls.borrow_mut().push(format!("start {}", request.source.name));
        if std::mem::take(&mut self.script.fail_start) {
            return Err("no capture device".into());
        }
        let package = create(&self.script.recorded)?;
        let session = FakeSession {
            calls: self.calls.clone(),
            package,
            audio_only: request.source.is_audio_only(),
            script: self.script.clone(),
            overlay_ptrs: Rc::clone(&self.overlay_ptrs),
        };
        Ok(Started { session, notices: self.script.notices.clone() })
    }

    fn encode_png(&self, width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>, String> {
        self.calls.borrow_mut().push(format!("encode:{width}x{height}"));
        if self.script.reject_next_screenshot.replace(false) {
            return Ok(b"not a PNG".to_vec());
        }
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(format!("{width}x{height}:").bytes());
        png.extend_from_slice(bgra);
        Ok(png)
    }
}

impl MediaSession for FakeSession {
    fn pause(&mut self) -> Result<(), String> {
        self.calls.borrow_mut().push("pause".into());
        Ok(())
    }
    fn resume(&mut self) -> Result<(), String> {
        self.calls.borrow_mut().push("resume".into());
        Ok(())
    }
    fn freeze(&mut self) -> Result<(), String> {
        self.calls.borrow_mut().push("freeze".into());
        Ok(())
    }
    fn unfreeze(&mut self) {
        self.calls.borrow_mut().push("unfreeze".into());
    }
    fn set_overlay(&mut self, overlay: Option<Arc<RgbaLayer>>) {
        self.overlay_ptrs.borrow_mut().push(overlay.as_ref().map(|layer| layer.pixels().as_ptr() as usize));
        self.calls.borrow_mut().push(format!("overlay {}", overlay.is_some()));
    }
    fn latest_frame(&mut self) -> Option<Frame> {
        Some(frame())
    }
    fn frame_size(&self) -> Size {
        Size::new(4, 2).unwrap()
    }
    fn take_notices(&mut self) -> Vec<String> {
        self.script.runtime_notice.take().into_iter().collect()
    }
    fn closing_notices(&mut self) -> Vec<String> {
        self.script.closing_notice.take().into_iter().collect()
    }
    fn stop(self) -> Result<Finalization, String> {
        self.calls.borrow_mut().push("stop".into());
        if self.script.fail_stop {
            return Err("sink writer failed".into());
        }
        if !self.audio_only {
            std::fs::write(self.package.video(), b"mp4").unwrap();
        }
        if self.script.narration {
            std::fs::write(self.package.narration(), b"wav").unwrap();
        }
        if let Some(source) = self.script.loopback_wav {
            let path = if self.audio_only {
                self.package.system_audio()
            } else {
                self.package.directory().join("loopback.wav")
            };
            let mut wav = recorder_audio::WavWriter::create(
                path, 16_000, 1, recorder_audio::WavSampleFormat::Pcm16,
            ).unwrap();
            wav.write_chunk(&recorder_audio::AudioChunk {
                source, sample_rate: 16_000, channels: 1,
                samples: vec![0.1; 16_000], media_time: Duration::ZERO,
            }).unwrap();
            wav.finalize().unwrap();
        }
        Ok(Finalization {
            duration: Duration::from_millis(15_000),
            encoder: "hardware H.264 encoder (fake)".into(),
            frames_written: 450,
            frames_dropped: 2,
        })
    }
}

/// 4x2 BGRA where pixel (x, y) is [x, y, 9, 255].
fn frame() -> Frame {
    let image = (0..2u8).flat_map(|y| (0..4u8).flat_map(move |x| [x, y, 9, 255])).collect();
    ComposedFrame { id: 1, media_time: Duration::from_millis(15_000), size: Size::new(4, 2).unwrap(), image }
}

struct FakeTranscriber {
    outcome: TranscriptOutcome,
    seen: Mutex<Vec<String>>,
    gate: Mutex<Option<Receiver<()>>>,
}

impl Transcriber for FakeTranscriber {
    fn transcribe(&self, narration: &Path) -> TranscriptOutcome {
        let name = narration.file_name().unwrap().to_string_lossy().into_owned();
        self.seen.lock().unwrap().push(name);
        if let Some(gate) = self.gate.lock().unwrap().take() {
            gate.recv_timeout(Duration::from_secs(3)).expect("Stop waited for Whisper");
        }
        self.outcome.clone()
    }

}

fn window() -> Source {
    Source {
        handle: 7,
        name: "Bug report - Firefox".into(),
        kind: SourceKind::Window { process_id: 4242, process_name: Some("firefox.exe".into()) },
        bounds: ScreenRect { x: 0, y: 0, width: 4, height: 2 },
    }
}

fn transcript() -> Transcript {
    Transcript {
        language: Some("es".into()),
        segments: vec![TranscriptSegment {
            start_ms: 1_000,
            end_ms: 2_000,
            source: AudioSource::Microphone,
            text: "hola".into(),
        }],
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    library: Library,
    calls: Calls,
    requests: Rc<RefCell<Vec<Vec<CaptureSource>>>>,
    video_requests: Rc<RefCell<Vec<VideoSettings>>>,
    overlay_ptrs: Rc<RefCell<Vec<Option<usize>>>>,
    transcriber: Arc<FakeTranscriber>,
    backend: RecordingSession<FakeMedia>,
}

fn rig(script: Script, outcome: TranscriptOutcome) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let calls = Calls::default();
    let requests = Rc::default();
    let video_requests = Rc::default();
    let overlay_ptrs = Rc::default();
    let media = FakeMedia {
        calls: calls.clone(),
        script,
        requests: Rc::clone(&requests),
        video_requests: Rc::clone(&video_requests),
        overlay_ptrs: Rc::clone(&overlay_ptrs),
    };
    let transcriber = Arc::new(FakeTranscriber {
        outcome,
        seen: Mutex::default(),
        gate: Mutex::default(),
    });
    let mut backend = RecordingSession::new(library.clone(), media, transcriber.clone());
    backend.select_source(window()).unwrap();
    Rig { _dir: dir, library, calls, requests, video_requests, overlay_ptrs, transcriber, backend }
}

// Backdate only the synthetic finalized metadata: retention uses finalize
// time, not the age of the files.
fn old_recording(library: &Library, finalized_at_ms: u64) -> RecordingPackage {
    let package = library.create_recording(NewRecording {
        title: "Synthetic retention fixture".into(),
        source: "Test audio".into(),
        audio: vec![],
    }).unwrap();
    let mut metadata = library.finalize(package.id(), Finalization {
        duration: Duration::from_secs(1), encoder: "fake".into(), frames_written: 1, frames_dropped: 0,
    }).unwrap();
    metadata.created_at_ms = 1;
    metadata.finalized_at_ms = Some(finalized_at_ms);
    std::fs::write(package.metadata(), serde_json::to_vec(&metadata).unwrap()).unwrap();
    std::fs::write(package.video(), b"fake bytes").unwrap();
    package
}

#[test]
fn prune_requires_policy_and_a_timely_confirmation_of_the_unchanged_plan() {
    let rig = rig(Script::default(), TranscriptOutcome::Completed(transcript()));
    let first = old_recording(&rig.library, 2);
    let second = old_recording(&rig.library, 3);
    let deadline = Instant::now() + Duration::from_secs(30);
    let days = Config::parse("[library]\nretention_days = 7").unwrap().retention_days();
    let not_asked = |_: &str, _: Duration| panic!("should not open a confirmation");
    assert_eq!(
        rig.backend.prune_recordings(None, deadline, not_asked),
        Decision::Failed("Retention is off. Set [library] retention_days in config.toml and restart ContextClip.".into())
    );
    assert_eq!(rig.backend.prune_recordings(days, Instant::now(), not_asked), Decision::TimedOut);
    for refused in [Decision::Declined, Decision::TimedOut] {
        assert_eq!(rig.backend.prune_recordings(days, deadline, |_, _| Err(refused.clone())), refused);
        assert_eq!(std::fs::read(first.video()).unwrap(), b"fake bytes");
        assert_eq!(std::fs::read(second.video()).unwrap(), b"fake bytes");
        assert_eq!(rig.library.list().unwrap().recordings.len(), 2);
    }

    let mut newcomer = None;
    let result = rig.backend.prune_recordings(days, deadline, |prompt, remaining| {
        assert!(remaining <= Duration::from_secs(30));
        assert_eq!(
            prompt,
            format!(
                "Permanently delete these 2 finalized recordings from this app's library?\n\n{}\n{}\n\nOnly the listed recordings are eligible. Cancel keeps all files.",
                first.id(), second.id()
            )
        );
        std::fs::write(second.video(), b"edited fixture bytes").unwrap();
        newcomer = Some(old_recording(&rig.library, 4));
        Ok(())
    });
    assert_eq!(result, Decision::Pruned(PruneResult { removed: 1, skipped: 1, failed: 0 }));
    assert!(!first.directory().exists());
    assert_eq!(std::fs::read(second.video()).unwrap(), b"edited fixture bytes");
    assert_eq!(std::fs::read(newcomer.unwrap().video()).unwrap(), b"fake bytes");
    assert_eq!(rig.library.list().unwrap().recordings.len(), 2);
}

#[test]
fn prune_refuses_active_capture_and_any_running_transcription_without_asking() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
    let old = old_recording(&rig.library, 2);
    let days = Config::parse("[library]\nretention_days = 1").unwrap().retention_days();
    let deadline = Instant::now() + Duration::from_secs(30);
    let not_asked = |_: &str, _: Duration| panic!("should not open a confirmation during processing");
    let refused = Decision::Failed("Wait for recording and transcription to finish, then run /rec prune again.".into());
    let (release, gate) = mpsc::channel();
    *rig.transcriber.gate.lock().unwrap() = Some(gate);

    rig.backend.handle(Request::ToggleRecording).unwrap();
    assert_eq!(rig.backend.prune_recordings(days, deadline, not_asked), refused);
    assert_eq!(std::fs::read(old.video()).unwrap(), b"fake bytes");
    rig.backend.handle(Request::ToggleRecording).unwrap();
    assert_eq!(rig.backend.prune_recordings(days, deadline, not_asked), refused);
    assert_eq!(std::fs::read(old.video()).unwrap(), b"fake bytes");
    release.send(()).unwrap();
    rig.backend.wait_for_transcriptions();
    assert_eq!(
        rig.backend.prune_recordings(days, deadline, |_, _| Ok(())),
        Decision::Pruned(PruneResult { removed: 1, skipped: 0, failed: 0 })
    );
    assert!(!old.directory().exists());
    let newest = rig.library.latest().unwrap().unwrap();
    assert!(rig.library.get(newest.id).unwrap().transcript_available);
}

#[test]
fn prune_does_not_confirm_a_partial_display_or_an_empty_list() {
    let rig = rig(Script::default(), TranscriptOutcome::Completed(transcript()));
    let days = Config::parse("[library]\nretention_days = 1").unwrap().retention_days();
    let deadline = Instant::now() + Duration::from_secs(30);
    let not_asked = |_: &str, _: Duration| panic!("no safely displayable candidate list");
    assert_eq!(rig.backend.prune_recordings(days, deadline, not_asked), Decision::Pruned(PruneResult::default()));
    let packages: Vec<_> = (2..11).map(|time| old_recording(&rig.library, time)).collect();
    assert_eq!(
        rig.backend.prune_recordings(days, deadline, not_asked),
        Decision::Failed("Too many candidates to display safely. Increase retention_days, restart ContextClip, and try again.".into())
    );
    assert!(packages.iter().all(|package| std::fs::read(package.video()).unwrap() == b"fake bytes"));
    assert_eq!(rig.library.list().unwrap().recordings.len(), packages.len());
}

fn recorded_mic() -> Script {
    Script { recorded: vec![AudioSource::Microphone], narration: true, ..Script::default() }
}

#[test]
fn setup_and_hotkey_both_get_final_transcripts() {
    let Rig { _dir, library, transcriber, mut backend, .. } =
        rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));

    for setup in [true, false] {
        if setup {
            assert!(matches!(
                backend.start_with_plan(StartPlan {
                    source: Some(window()),
                    ..StartPlan::default()
                }),
                Ok(Outcome::Started),
            ));
        } else {
            assert!(matches!(backend.handle(Request::ToggleRecording), Ok(Outcome::Started)));
        }
        assert!(backend.take_notices().is_empty());
        assert_eq!(
            backend.select_source(window()),
            Err(SessionError("the source cannot change while recording".into())),
        );
        assert!(matches!(backend.handle(Request::ToggleRecording), Ok(Outcome::Stopped)));
        backend.wait_for_transcriptions();
        let latest = library.latest().unwrap().unwrap();
        assert_eq!(latest.state, RecordingState::Finalized);
        assert_eq!(library.transcript(latest.id).unwrap(), Some(transcript()));
        assert!(backend.take_notices().is_empty());
    }
    assert_eq!(library.list().unwrap().recordings.len(), 2);
    assert_eq!(*transcriber.seen.lock().unwrap(), ["narration.wav"; 2]);
}

#[test]
fn failed_setup_start_leaves_the_session_idle_and_usable() {
    let script = Script { fail_start: true, ..recorded_mic() };
    let mut rig = rig(script, TranscriptOutcome::Completed(transcript()));
    let refusal = rig
        .backend
        .start_with_plan(StartPlan { source: Some(window()), ..StartPlan::default() })
        .unwrap_err();
    assert_eq!(refusal, Refusal::Failed("cannot start recording: no capture device".into()));
    assert_eq!(*rig.calls.borrow(), ["start Bug report - Firefox"]);
    assert_eq!(rig.backend.handle(Request::TogglePause).unwrap_err(), Refusal::NotRecording);
    assert!(rig.library.list().unwrap().recordings.is_empty());
    assert!(rig.backend.take_notices().is_empty());
    assert!(rig.transcriber.seen.lock().unwrap().is_empty());

    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.select_source(window()).unwrap();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.wait_for_transcriptions();
    assert_eq!(rig.library.list().unwrap().recordings.len(), 2);
    assert_eq!(*rig.transcriber.seen.lock().unwrap(), ["narration.wav"; 2]);
}

#[test]
fn start_records_the_selected_source_with_its_planned_audio_and_stays_invisible_until_stop() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.handle(Request::ToggleRecording).unwrap();
    assert_eq!(
        *rig.requests.borrow(),
        [vec![CaptureSource::Microphone, CaptureSource::Application { process_id: 4242 }]]
    );
    assert_eq!(rig.backend.frame_size(), Some(Size::new(4, 2).unwrap()));
    // Recording, not finalized: nothing visible yet.
    assert!(rig.library.list().unwrap().recordings.is_empty());
    assert!(rig.library.latest().unwrap().is_none());

    rig.backend.handle(Request::ToggleRecording).unwrap();
    let latest = rig.library.latest().unwrap().expect("finalized recording");
    assert_eq!(latest.title, "Bug report - Firefox");
    assert_eq!(latest.source, "window \"Bug report - Firefox\" (firefox.exe, pid 4242)");
    assert_eq!(latest.audio, [AudioSource::Microphone], "only audio actually recorded is listed");
    assert_eq!(latest.state, RecordingState::Finalized);
    assert_eq!(latest.duration_ms, Some(15_000));
    assert_eq!(latest.encoder.as_deref(), Some("hardware H.264 encoder (fake)"));
    assert_eq!((latest.frames_written, latest.frames_dropped), (Some(450), Some(2)));
    assert_eq!(*rig.calls.borrow(), ["start Bug report - Firefox", "stop"]);
}

#[test]
fn audio_settings_change_the_plan() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.set_audio_settings(AudioSettings { microphone: false, application: true, system: true });
    rig.backend.handle(Request::ToggleRecording).unwrap();
    assert_eq!(*rig.requests.borrow(), [vec![CaptureSource::Application { process_id: 4242 }]]);
}

#[test]
fn start_needs_a_source_and_the_source_is_fixed_while_recording() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let media = FakeMedia {
        calls: Calls::default(),
        script: recorded_mic(),
        requests: Rc::default(),
        video_requests: Rc::default(),
        overlay_ptrs: Rc::default(),
    };
    let transcriber = Arc::new(FakeTranscriber {
        outcome: TranscriptOutcome::Failed("x".into()),
        seen: Mutex::default(),
        gate: Mutex::default(),
    });
    let mut backend = RecordingSession::new(library, media, transcriber);
    assert_eq!(
        backend.handle(Request::ToggleRecording).unwrap_err(),
        Refusal::Failed("no recording source selected".into()),
    );

    backend.select_source(window()).unwrap();
    assert_eq!(backend.selected_source(), Some(&window()));
    backend.handle(Request::ToggleRecording).unwrap();
    assert_eq!(
        backend.select_source(window()),
        Err(SessionError("the source cannot change while recording".into()))
    );
}

#[test]
fn start_failure_creates_nothing_visible_and_leaves_the_backend_idle() {
    let script = Script { fail_start: true, ..recorded_mic() };
    let mut rig = rig(script, TranscriptOutcome::Unavailable("no whisper".into()));
    assert_eq!(
        rig.backend.handle(Request::ToggleRecording).unwrap_err(),
        Refusal::Failed("cannot start recording: no capture device".into()),
    );
    assert!(rig.library.list().unwrap().recordings.is_empty());
    assert_eq!(rig.backend.handle(Request::TogglePause).unwrap_err(), Refusal::NotRecording);
}

#[test]
fn media_notices_from_start_reach_the_shell() {
    let script = Script { notices: vec!["Application audio is not available (x); recording without it.".into()], ..recorded_mic() };
    let mut rig = rig(script, TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.handle(Request::ToggleRecording).unwrap();
    assert_eq!(rig.backend.take_notices(), ["Application audio is not available (x); recording without it."]);
    assert!(rig.backend.take_notices().is_empty());
}

#[test]
fn notices_raised_while_recording_reach_the_shell() {
    let script = Script { runtime_notice: Some("Microphone stopped: audio device for Microphone was lost".into()), ..recorded_mic() };
    let mut rig = rig(script, TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.handle(Request::ToggleRecording).unwrap();
    assert_eq!(rig.backend.take_notices(), ["Microphone stopped: audio device for Microphone was lost"]);
    assert!(rig.backend.take_notices().is_empty());
}

#[test]
fn closing_summaries_reach_the_shell_once_the_recording_stops() {
    let script = Script { closing_notice: Some("video.mp4 is missing 1.5 s of audio because the encoder fell behind.".into()), ..recorded_mic() };
    let mut rig = rig(script, TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.handle(Request::ToggleRecording).unwrap();
    assert!(rig.backend.take_notices().is_empty(), "nothing is summarized while recording");
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.wait_for_transcriptions();
    let notices = rig.backend.take_notices();
    assert_eq!(notices.first().map(String::as_str), Some("video.mp4 is missing 1.5 s of audio because the encoder fell behind."));
    assert_eq!(notices.iter().filter(|n| n.contains("missing")).count(), 1);
}

#[test]
fn pause_freeze_and_overlay_calls_reach_the_session_and_stop_works_while_paused() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.handle(Request::ToggleFreeze).unwrap();
    let layer = RgbaLayer::new(Size::new(4, 2).unwrap());
    let expected_ptr = layer.pixels().as_ptr() as usize;
    rig.backend.update_marks(Some(layer));
    rig.backend.handle(Request::ToggleFreeze).unwrap();
    rig.backend.handle(Request::TogglePause).unwrap();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    assert_eq!(*rig.overlay_ptrs.borrow(), [Some(expected_ptr), None]);
    assert_eq!(
        *rig.calls.borrow(),
        ["start Bug report - Firefox", "freeze", "overlay true", "unfreeze", "overlay false", "pause", "stop"]
    );
    assert!(rig.library.latest().unwrap().is_some());
}

#[test]
fn annotated_video_is_silent_and_bound_to_its_own_recording() {
    let mut rig = rig(Script::default(), TranscriptOutcome::Unavailable("no whisper".into()));
    let updates = rig.backend.subscribe_to_processing();
    let id = rig.backend.start_agent_video(window()).unwrap();
    assert!(rig.requests.borrow()[0].is_empty());
    assert!(!rig.backend.state().input_overlay);
    let layer = RgbaLayer::new(Size::new(4, 2).unwrap());
    let wrong = "0123456789abcdef0123456789abcdef".parse().unwrap();
    assert_eq!(rig.backend.append_agent_mark(wrong, layer.clone()), Err(Refusal::NotRecording));
    assert_eq!(rig.backend.finish_agent_video(wrong), Err(Refusal::NotRecording));
    assert!(rig.overlay_ptrs.borrow().is_empty());
    assert!(rig.library.latest().unwrap().is_none());
    rig.backend.append_agent_mark(id, layer.clone()).unwrap();
    assert_eq!(rig.overlay_ptrs.borrow().len(), 1);
    assert!(rig.overlay_ptrs.borrow()[0].is_some());
    assert_eq!(rig.backend.finish_agent_video(id), Ok(id));
    assert_eq!(
        updates.try_iter().map(|update| (update.id, update.stage)).collect::<Vec<_>>(),
        [(id, ProcessingStage::Finalized), (id, ProcessingStage::SkippedNoAudio)],
    );
    assert!(rig.library.get(id).unwrap().has_video);
    assert!(rig.backend.state().input_overlay);
    assert_eq!(rig.backend.finish_agent_video(id), Err(Refusal::NotRecording));
    rig.backend.handle(Request::ToggleRecording).unwrap();
    assert_eq!(rig.backend.append_agent_mark(id, layer), Err(Refusal::NotRecording));
    assert_eq!(rig.overlay_ptrs.borrow().len(), 1);
}

#[test]
fn annotated_screenshot_finalizes_only_a_png() {
    let rig = rig(
        Script { reject_next_screenshot: Cell::new(true), ..Script::default() },
        TranscriptOutcome::Unavailable("no whisper".into()),
    );
    let source = window();
    let mut frame = frame();
    frame.image[0..4].copy_from_slice(&[0, 0, 255, 255]);
    assert_eq!(rig.backend.save_agent_screenshot(&source, frame.clone()),
        Err(Refusal::Failed("invalid input: screenshot is not a PNG image".into())));
    assert!(rig.library.list().unwrap().recordings.is_empty());
    let mut expected = b"\x89PNG\r\n\x1a\n4x2:".to_vec();
    expected.extend(&frame.image);
    let (id, number) = rig.backend.save_agent_screenshot(&source, frame).unwrap();
    assert_eq!(number, 1);
    let details = rig.library.get(id).unwrap();
    assert!(!details.has_video);
    let [shot] = details.screenshots.as_slice() else { panic!("expected one screenshot") };
    assert_eq!(shot.media_time_ms, 0);
    assert_eq!(std::fs::read(&shot.image).unwrap(), expected);
    assert_eq!(*rig.calls.borrow(), ["encode:4x2", "encode:4x2"]);
}

#[test]
fn screenshot_saves_the_cropped_region_at_the_invocation_media_time() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.handle(Request::ToggleRecording).unwrap();
    let Ok(Outcome::PickRegion(frame)) = rig.backend.handle(Request::Screenshot) else { panic!("no frame") };
    let region = PixelRect { x: 1, y: 0, width: 2, height: 2 };
    rig.backend.save_screenshot(RegionCapture { frame, region }).unwrap();
    rig.backend.handle(Request::ToggleRecording).unwrap();

    let id = rig.library.latest().unwrap().unwrap().id;
    let details = rig.library.get(id).unwrap();
    assert_eq!(details.screenshots.len(), 1);
    let shot = &details.screenshots[0];
    assert_eq!(shot.media_time_ms, 15_000);
    assert_eq!((shot.region.x, shot.region.y, shot.region.width, shot.region.height), (1, 0, 2, 2));
    let png = std::fs::read(&shot.image).unwrap();
    let mut expected = b"\x89PNG\r\n\x1a\n2x2:".to_vec();
    expected.extend([1, 0, 9, 255, 2, 0, 9, 255, 1, 1, 9, 255, 2, 1, 9, 255]);
    assert_eq!(png, expected);
}

#[test]
fn screenshot_preview_exposes_the_single_saved_crop() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.handle(Request::ToggleRecording).unwrap();
    let Ok(Outcome::PickRegion(frame)) = rig.backend.handle(Request::Screenshot) else { panic!("no frame") };
    let region = PixelRect { x: 1, y: 0, width: 3, height: 2 };
    let (size, pixels, number) = rig.backend.save_screenshot_with_pixels(RegionCapture { frame, region }).unwrap();
    assert_eq!(number, 1);
    assert_eq!(size, Size::new(3, 2).unwrap());
    assert_eq!(pixels, [1, 0, 9, 255, 2, 0, 9, 255, 3, 0, 9, 255, 1, 1, 9, 255, 2, 1, 9, 255, 3, 1, 9, 255]);
    rig.backend.handle(Request::ToggleRecording).unwrap();

    let id = rig.library.latest().unwrap().unwrap().id;
    let details = rig.library.get(id).unwrap();
    let [shot] = details.screenshots.as_slice() else { panic!("expected one saved screenshot") };
    assert_eq!(shot.number, 1);
    assert_eq!(shot.media_time_ms, 15_000);
    assert_eq!((shot.region.x, shot.region.y, shot.region.width, shot.region.height), (1, 0, 3, 2));
    let mut expected = b"\x89PNG\r\n\x1a\n3x2:".to_vec();
    expected.extend(pixels);
    assert_eq!(std::fs::read(&shot.image).unwrap(), expected);
    assert_eq!(*rig.calls.borrow(), ["start Bug report - Firefox", "encode:3x2", "stop"]);
}

#[test]
fn screenshot_preview_is_not_returned_when_storage_rejects_the_image() {
    let mut rig = rig(
        Script { reject_next_screenshot: Cell::new(true), ..recorded_mic() },
        TranscriptOutcome::Unavailable("no whisper".into()),
    );
    rig.backend.handle(Request::ToggleRecording).unwrap();
    let Ok(Outcome::PickRegion(frame)) = rig.backend.handle(Request::Screenshot) else { panic!("no frame") };
    let region = PixelRect { x: 0, y: 0, width: 2, height: 2 };
    assert_eq!(
        rig.backend.save_screenshot_with_pixels(RegionCapture { frame: frame.clone(), region }),
        Err(Refusal::Failed("screenshot not saved: invalid input: screenshot is not a PNG image".into())),
    );
    rig.backend.save_screenshot_with_pixels(RegionCapture { frame, region }).unwrap();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    let id = rig.library.latest().unwrap().unwrap().id;
    let details = rig.library.get(id).unwrap();
    let [shot] = details.screenshots.as_slice() else { panic!("expected only the successful screenshot") };
    assert_eq!(shot.number, 1);
    assert_eq!(*rig.calls.borrow(), ["start Bug report - Firefox", "encode:2x2", "encode:2x2", "stop"]);
}

#[test]
fn screenshot_of_a_frame_without_pixels_is_refused() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.handle(Request::ToggleRecording).unwrap();
    let mut frame = frame();
    frame.image.clear();
    let capture = RegionCapture { frame, region: PixelRect { x: 0, y: 0, width: 1, height: 1 } };
    assert_eq!(
        rig.backend.save_screenshot(capture),
        Err(Refusal::Failed("screenshot not saved: the frame has no pixels".into())),
    );
}

#[test]
fn completed_transcription_is_stored_after_the_video_is_already_visible() {
    let mut rig = rig(Script {
        recorded: vec![AudioSource::Microphone, AudioSource::Application],
        loopback_wav: Some(recorder_audio::AudioSource::Application),
        ..recorded_mic()
    }, TranscriptOutcome::Completed(transcript()));
    let (release, gate) = mpsc::channel();
    *rig.transcriber.gate.lock().unwrap() = Some(gate);
    let updates = rig.backend.subscribe_to_processing();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    assert!(matches!(rig.backend.handle(Request::ToggleRecording), Ok(Outcome::Stopped)));
    let id = rig.library.latest().unwrap().expect("visible before transcription").id;
    assert_eq!(rig.library.transcript(id).unwrap(), None);
    assert_eq!(updates.try_recv().unwrap().stage, ProcessingStage::Finalized);
    assert!(updates.try_recv().is_err());

    release.send(()).unwrap();
    rig.backend.wait_for_transcriptions();
    assert_eq!(
        updates.try_iter().map(|event| event.stage).collect::<Vec<_>>(),
        [ProcessingStage::SavingTranscript, ProcessingStage::Completed { has_segments: true }],
    );
    assert_eq!(*rig.transcriber.seen.lock().unwrap(), ["narration.wav"]);
    assert_eq!(rig.library.transcript(id).unwrap(), Some(transcript()));
    assert!(rig.backend.take_notices().is_empty());
}

#[test]
fn unavailable_or_failed_transcription_keeps_the_recording_and_tells_the_user() {
    for (outcome, notice) in [
        (TranscriptOutcome::Unavailable("whisper-cli not configured".into()), "Transcription unavailable: whisper-cli not configured"),
        (TranscriptOutcome::Failed("whisper exited with 3".into()), "Transcription failed: whisper exited with 3"),
    ] {
        let terminal = match &outcome {
            TranscriptOutcome::Unavailable(_) => ProcessingStage::Unavailable(notice.into()),
            _ => ProcessingStage::Failed(notice.into()),
        };
        let mut rig = rig(recorded_mic(), outcome);
        let updates = rig.backend.subscribe_to_processing();
        rig.backend.handle(Request::ToggleRecording).unwrap();
        assert!(matches!(rig.backend.handle(Request::ToggleRecording), Ok(Outcome::Stopped)));
        rig.backend.wait_for_transcriptions();
        let latest = rig.library.latest().unwrap().unwrap();
        assert_eq!(latest.state, RecordingState::Finalized);
        assert_eq!(rig.library.list().unwrap().recordings.len(), 1);
        assert_eq!(rig.library.transcript(latest.id).unwrap(), None);
        let files = rig.library.get(latest.id).unwrap();
        assert_eq!(std::fs::read(files.narration.unwrap()).unwrap(), b"wav");
        assert_eq!(std::fs::read(files.video).unwrap(), b"mp4");
        assert_eq!(rig.backend.take_notices(), [notice]);
        assert_eq!(
            updates.try_iter().map(|event| (event.id, event.stage)).collect::<Vec<_>>(),
            [(latest.id, ProcessingStage::Finalized), (latest.id, terminal)],
        );
    }
}

#[test]
fn without_narration_there_is_nothing_to_transcribe() {
    let script = Script { narration: false, recorded: vec![], ..Script::default() };
    let mut rig = rig(script, TranscriptOutcome::Completed(transcript()));
    let updates = rig.backend.subscribe_to_processing();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.wait_for_transcriptions();
    assert!(rig.transcriber.seen.lock().unwrap().is_empty());
    let latest = rig.library.latest().unwrap().unwrap();
    assert_eq!(rig.library.transcript(latest.id).unwrap(), None);
    assert!(rig.backend.take_notices().is_empty());
    assert_eq!(
        updates.try_iter().map(|event| event.stage).collect::<Vec<_>>(),
        [ProcessingStage::Finalized, ProcessingStage::SkippedNoAudio],
    );
}

#[test]
fn transcript_off_skips_the_final_pass_keeps_audio_and_reaches_done_at_stop() {
    use recorder_app::sources::AudioOnlyMode;

    // Cover audio-only (system loopback) and a window with narration + loopback.
    let audio_only = Source::audio_only(AudioOnlyMode::System);
    let cases = [
        (audio_only.clone(), Script {
            recorded: vec![AudioSource::System],
            loopback_wav: Some(recorder_audio::AudioSource::System),
            ..Script::default()
        }),
        (window(), Script {
            recorded: vec![AudioSource::Microphone, AudioSource::Application],
            loopback_wav: Some(recorder_audio::AudioSource::Application),
            ..recorded_mic()
        }),
    ];
    for (source, script) in cases {
        let Rig { _dir, library, transcriber, mut backend, .. } =
            rig(script, TranscriptOutcome::Completed(transcript()));
        let updates = backend.subscribe_to_processing();
        backend.publish_idle_status();
        backend
            .start_with_plan(StartPlan {
                source: Some(source.clone()),
                save_transcript: false,
                ..StartPlan::default()
            })
            .unwrap();
        backend.handle(Request::ToggleRecording).unwrap();

        // Done right at Stop: no background pass, so nothing to wait for.
        let latest = library.latest().unwrap().unwrap();
        let id = latest.id.to_string();
        assert_eq!(status(&library), expected_status(Some(&id), "done", Some("transcript_off")));
        assert_eq!(
            updates.try_iter().map(|event| (event.id, event.stage)).collect::<Vec<_>>(),
            [(latest.id, ProcessingStage::Finalized), (latest.id, ProcessingStage::TranscriptOff)],
        );
        backend.wait_for_transcriptions();
        assert!(transcriber.seen.lock().unwrap().is_empty(), "no Whisper pass was attempted");
        assert_eq!(library.transcript(latest.id).unwrap(), None);
        let files = library.get(latest.id).unwrap();
        assert!(!files.transcript_available);
        assert!(!library.root().join(&id).join("transcript.json").exists());
        if source.is_audio_only() {
            assert!(files.system_audio.is_some_and(|wav| wav.is_file()), "audio is still saved");
        } else {
            assert_eq!(std::fs::read(files.narration.unwrap()).unwrap(), b"wav", "audio is still saved");
            assert_eq!(std::fs::read(&files.video).unwrap(), b"mp4");
        }
        assert!(backend.take_notices().is_empty());

        // One-shot: the next start transcribes and saves again.
        backend.select_source(source).unwrap();
        backend.handle(Request::ToggleRecording).unwrap();
        backend.handle(Request::ToggleRecording).unwrap();
        backend.wait_for_transcriptions();
        let next = library.latest().unwrap().unwrap();
        assert_ne!(next.id, latest.id);
        assert_eq!(transcriber.seen.lock().unwrap().len(), 1, "the final pass runs when saving is on");
        assert!(library.transcript(next.id).unwrap().is_some());
        assert_eq!(status(&library)["state"], "done");
        assert_eq!(status(&library)["step"], "transcript_ready");
    }
}

#[test]
fn transcript_opt_out_is_consumed_by_a_failed_start_and_reset_by_a_new_selection() {
    let script = Script { fail_start: true, ..recorded_mic() };
    let mut rig = rig(script, TranscriptOutcome::Completed(transcript()));
    assert!(
        rig.backend
            .start_with_plan(StartPlan { save_transcript: false, ..StartPlan::default() })
            .is_err()
    );
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.wait_for_transcriptions();
    assert_eq!(*rig.transcriber.seen.lock().unwrap(), ["narration.wav"]);

    rig.backend.select_source(window()).unwrap();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.wait_for_transcriptions();
    assert_eq!(*rig.transcriber.seen.lock().unwrap(), ["narration.wav"; 2]);
    let latest = rig.library.latest().unwrap().unwrap();
    assert_eq!(rig.library.transcript(latest.id).unwrap(), Some(transcript()));
}

#[test]
fn stopping_system_audio_launches_local_whisper_and_publishes_system_segments() {
    use recorder_app::sources::AudioOnlyMode;
    use recorder_app::transcription::WhisperTranscriber;
    use recorder_transcribe::WhisperConfig;

    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("model.bin");
    std::fs::write(&model, b"fixture").unwrap();
    let json = r#"{"result":{"language":"es"},"transcription":[{"offsets":{"from":100,"to":500},"text":" audio del sistema "}]}"#;
    let cli = if cfg!(windows) {
        let path = dir.path().join("whisper.cmd");
        std::fs::write(&path, format!(
            "@echo off\r\nif not exist \"%~2\" exit /b 2\r\nif not exist \"%~4\" exit /b 3\r\n> \"%~7.json\" echo {json}\r\n"
        )).unwrap();
        path
    } else {
        let path = dir.path().join("whisper-cli");
        std::fs::write(&path, format!(
            "#!/bin/sh\n[ -f \"$2\" ] && [ -f \"$4\" ] && printf '%s' '{json}' > \"$7.json\"\n"
        )).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    };
    let library = Library::open(dir.path().join("library")).unwrap();
    let mut backend = RecordingSession::new(
        library.clone(),
        FakeMedia {
            calls: Calls::default(),
            requests: Rc::default(),
            video_requests: Rc::default(),
            overlay_ptrs: Rc::default(),
            script: Script {
                recorded: vec![AudioSource::System],
                loopback_wav: Some(recorder_audio::AudioSource::System),
                ..Script::default()
            },
        },
        Arc::new(WhisperTranscriber::with_config(WhisperConfig::new(cli, model))),
    );
    backend.select_source(Source::audio_only(AudioOnlyMode::System)).unwrap();
    let updates = backend.subscribe_to_processing();
    backend.handle(Request::ToggleRecording).unwrap();
    assert!(matches!(backend.handle(Request::ToggleRecording), Ok(Outcome::Stopped)));
    let latest = library.latest().unwrap().unwrap();
    assert_eq!(latest.state, RecordingState::Finalized);
    assert_eq!(latest.audio, [AudioSource::System]);
    let details = library.get(latest.id).unwrap();
    let wav = details.system_audio.unwrap();
    let raw = std::fs::read(&wav).unwrap();
    assert!(details.narration.is_none());
    assert!(!details.has_video);

    backend.wait_for_transcriptions();
    use ProcessingStage::*;
    use TranscriptionStep::*;
    let system = |step| Transcribing { source: AudioSource::System, step };
    assert_eq!(
        updates.try_iter().map(|event| (event.id, event.stage)).collect::<Vec<_>>(),
        [
            Finalized, system(CheckingInstallation), system(NormalizingAudio), system(RunningWhisper),
            system(ReadingOutput), SavingTranscript, Completed { has_segments: true },
        ].map(|stage| (latest.id, stage)),
    );
    assert_eq!(backend.take_notices(), Vec::<String>::new());
    assert_eq!(std::fs::read(wav).unwrap(), raw);
    assert_eq!(library.transcript(latest.id).unwrap(), Some(Transcript {
        language: Some("es".into()),
        segments: vec![TranscriptSegment {
            start_ms: 100,
            end_ms: 500,
            source: AudioSource::System,
            text: "audio del sistema".into(),
        }],
    }));
}

#[test]
fn window_loopback_without_a_narration_file_is_application_audio_not_system_audio() {
    let mut rig = rig(Script {
        recorded: vec![AudioSource::Microphone, AudioSource::Application],
        loopback_wav: Some(recorder_audio::AudioSource::Application),
        ..Script::default()
    }, TranscriptOutcome::Completed(transcript()));
    rig.backend.handle(Request::ToggleRecording).unwrap();
    assert!(matches!(rig.backend.handle(Request::ToggleRecording), Ok(Outcome::Stopped)));
    rig.backend.wait_for_transcriptions();
    let latest = rig.library.latest().unwrap().unwrap();
    let files = rig.library.get(latest.id).unwrap();
    assert!(files.has_video);
    assert!(files.narration.is_none() && files.system_audio.is_none());
    assert_eq!(*rig.transcriber.seen.lock().unwrap(), ["loopback.wav"]);
    let mut expected = transcript();
    expected.segments[0].source = AudioSource::Application;
    assert_eq!(rig.library.transcript(latest.id).unwrap(), Some(expected));
    assert!(rig.backend.take_notices().is_empty());
}

#[test]
fn empty_narration_tries_loopback_and_an_empty_result_is_not_reported_as_speech() {
    let empty = Transcript { language: Some("es".into()), segments: Vec::new() };
    let mut rig = rig(Script {
        recorded: vec![AudioSource::Microphone, AudioSource::Application],
        loopback_wav: Some(recorder_audio::AudioSource::Application),
        ..recorded_mic()
    }, TranscriptOutcome::Completed(empty.clone()));
    let updates = rig.backend.subscribe_to_processing();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    assert!(matches!(rig.backend.handle(Request::ToggleRecording), Ok(Outcome::Stopped)));
    rig.backend.wait_for_transcriptions();
    let latest = rig.library.latest().unwrap().unwrap();
    assert_eq!(*rig.transcriber.seen.lock().unwrap(), ["narration.wav", "loopback.wav"]);
    assert_eq!(rig.library.transcript(latest.id).unwrap(), Some(empty));
    assert!(rig.backend.take_notices().is_empty());
    assert_eq!(
        updates.try_iter().last().unwrap().stage,
        ProcessingStage::Completed { has_segments: false },
    );
}

#[test]
fn a_failed_stop_is_reported_and_never_finalized() {
    for agent_video in [false, true] {
        let script = Script { fail_stop: true, ..recorded_mic() };
        let mut rig = rig(script, TranscriptOutcome::Completed(transcript()));
        let updates = rig.backend.subscribe_to_processing();
        let id = if agent_video {
            let id = rig.backend.start_agent_video(window()).unwrap();
            assert_eq!(rig.backend.finish_agent_video(id), Err(Refusal::Failed("recording could not be finalized".into())));
            id
        } else {
            rig.backend.handle(Request::ToggleRecording).unwrap();
            let id = status(&rig.library)["recording_id"].as_str().unwrap().parse().unwrap();
            assert!(matches!(rig.backend.handle(Request::ToggleRecording), Ok(Outcome::Stopped)));
            id
        };
        assert!(rig.library.latest().unwrap().is_none());
        assert_eq!(status(&rig.library), expected_status(Some(&id.to_string()), "failed", Some("finalize_failed")));
        assert_eq!(rig.backend.take_notices(), ["Recording could not be finalized: sink writer failed"]);
        assert_eq!(
            updates.try_iter().map(|update| (update.id, update.stage)).collect::<Vec<_>>(),
            [(id, ProcessingStage::FinalizeFailed)],
        );
        assert!(rig.transcriber.seen.lock().unwrap().is_empty());
        assert_eq!(rig.backend.handle(Request::TogglePause).unwrap_err(), Refusal::NotRecording);
    }
}

#[cfg(windows)]
#[test]
fn library_root_is_the_environment_override_else_the_users_videos_folder() {
    use std::ffi::OsString;
    use std::path::PathBuf;
    let home = Some(OsString::from(r"C:\Users\ana"));
    assert_eq!(library_root(Some(OsString::from(r"D:\clips")), home.clone()), PathBuf::from(r"D:\clips"));
    assert_eq!(library_root(None, home.clone()), PathBuf::from(r"C:\Users\ana\Videos\ContextClip"));
    assert_eq!(library_root(Some(OsString::new()), home), PathBuf::from(r"C:\Users\ana\Videos\ContextClip"));
}

#[cfg(not(windows))]
#[test]
fn unix_library_root_prefers_the_override_then_xdg_data_home() {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use recorder_app::session::library_root_with_xdg;

    let home = Some(OsString::from("/home/ana"));
    let xdg = Some(OsString::from("/run/user/1000/data"));
    assert_eq!(
        library_root_with_xdg(Some(OsString::from("/mnt/clips")), home.clone(), xdg.clone()),
        PathBuf::from("/mnt/clips")
    );
    assert_eq!(
        library_root_with_xdg(None, home.clone(), xdg),
        PathBuf::from("/run/user/1000/data/contextclip/recordings")
    );
    assert_eq!(
        library_root_with_xdg(None, home.clone(), None),
        PathBuf::from("/home/ana/.local/share/contextclip/recordings")
    );
    assert_eq!(
        library_root_with_xdg(None, home, Some(OsString::from("relative"))),
        PathBuf::from("/home/ana/.local/share/contextclip/recordings")
    );
}

#[test]
fn start_failure_after_package_creation_cleans_up_orphan_directory() {
    let mut script = recorded_mic();
    script.fail_start = true;
    let mut rig = rig(script, TranscriptOutcome::Completed(transcript()));
    assert!(rig.backend.handle(Request::ToggleRecording).is_err());
    let entries: Vec<_> = std::fs::read_dir(rig.library.root()).unwrap().collect();
    assert!(entries.is_empty(), "orphan recording folder must be cleaned up on start failure");
}

/// `<library>/.status/current.json` without its timestamp, which must be a
/// positive integer; also checks that nothing else is left in `.status`.
fn status(library: &Library) -> serde_json::Value {
    let dir = library.root().join(".status");
    let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["current.json"], "only the published status file remains");
    let mut value: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("current.json")).unwrap()).unwrap();
    let object = value.as_object_mut().unwrap();
    let updated = object.remove("updated_unix_ms").expect("updated_unix_ms");
    assert!(updated.as_u64().is_some_and(|ms| ms > 1_600_000_000_000), "{updated}");
    value
}

fn expected_status(id: Option<&str>, state: &str, step: Option<&str>) -> serde_json::Value {
    serde_json::json!({ "version": 1, "recording_id": id, "state": state, "step": step })
}

#[test]
fn status_file_follows_a_recording_from_idle_to_done_without_caption_data() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
    let (release, gate) = mpsc::channel();
    *rig.transcriber.gate.lock().unwrap() = Some(gate);
    assert!(!rig.library.root().join(".status").exists(), "nothing is written before the shell asks");
    rig.backend.publish_idle_status();
    assert_eq!(status(&rig.library), expected_status(None, "idle", None));

    rig.backend
        .start_with_plan(StartPlan { source: Some(window()), ..StartPlan::default() })
        .unwrap();
    let started = status(&rig.library);
    let id = started["recording_id"].as_str().unwrap().to_owned();
    assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{id}");
    assert_eq!(started, expected_status(Some(&id), "recording", None));

    rig.backend.handle(Request::ToggleRecording).unwrap();
    assert_eq!(rig.library.latest().unwrap().unwrap().id.to_string(), id);
    assert_eq!(status(&rig.library), expected_status(Some(&id), "processing", Some("recording_saved")));
    release.send(()).unwrap();
    rig.backend.wait_for_transcriptions();
    assert_eq!(status(&rig.library), expected_status(Some(&id), "done", Some("transcript_ready")));
    assert!(rig.backend.take_notices().is_empty());
}

#[test]
fn status_file_reports_each_terminal_outcome() {
    for (script, outcome, state, step) in [
        (recorded_mic(), TranscriptOutcome::Failed("exit 3".into()), "failed", "transcription_failed"),
        (recorded_mic(), TranscriptOutcome::Unavailable("no whisper".into()), "failed", "whisper_unavailable"),
        (Script::default(), TranscriptOutcome::Completed(transcript()), "done", "no_audio"),
        (Script { fail_stop: true, ..recorded_mic() }, TranscriptOutcome::Completed(transcript()), "failed", "finalize_failed"),
        (recorded_mic(), TranscriptOutcome::Completed(Transcript { language: None, segments: vec![] }), "done", "no_transcript_text"),
    ] {
        let mut rig = rig(script, outcome);
        rig.backend.handle(Request::ToggleRecording).unwrap();
        let id = status(&rig.library)["recording_id"].as_str().unwrap().to_owned();
        rig.backend.handle(Request::ToggleRecording).unwrap();
        rig.backend.wait_for_transcriptions();
        assert_eq!(status(&rig.library), expected_status(Some(&id), state, Some(step)), "{step}");
    }
}

#[test]
fn an_older_recordings_processing_never_overwrites_a_newer_recordings_status() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
    let (release, gate) = mpsc::channel();
    *rig.transcriber.gate.lock().unwrap() = Some(gate);
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    let newer = status(&rig.library);
    assert_eq!(newer["state"], "recording");
    release.send(()).unwrap();
    // Joins the older recording's transcription only (the newer one is still recording).
    rig.backend.wait_for_transcriptions();
    assert_eq!(status(&rig.library), newer);
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.wait_for_transcriptions();
    assert_eq!(status(&rig.library), expected_status(newer["recording_id"].as_str(), "done", Some("transcript_ready")));
}

#[test]
fn a_status_write_failure_is_reported_once_and_never_affects_recording() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
    // A plain file where the status folder belongs makes every write fail.
    std::fs::write(rig.library.root().join(".status"), b"not a folder").unwrap();
    rig.backend.publish_idle_status();
    rig.backend
        .start_with_plan(StartPlan { source: Some(window()), ..StartPlan::default() })
        .unwrap();
    rig.backend.handle(Request::ToggleRecording).unwrap();
    rig.backend.wait_for_transcriptions();
    let latest = rig.library.latest().unwrap().unwrap();
    assert_eq!(latest.state, RecordingState::Finalized);
    assert_eq!(rig.library.transcript(latest.id).unwrap(), Some(transcript()));
    let notices = rig.backend.take_notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].starts_with("Recording status for Pi not saved: "), "{notices:?}");
    assert_eq!(std::fs::read(rig.library.root().join(".status")).unwrap(), b"not a folder");
}

#[test]
fn recorded_input_events_are_saved_on_finalize_and_omitted_when_empty() {
    use recorder_library::{InputEventKind, MouseButtonKind};

    let mut rig1 = rig(recorded_mic(), TranscriptOutcome::Unavailable("none".into()));
    rig1.backend.handle(Request::ToggleRecording).unwrap();
    rig1.backend.record_input_event(InputEventKind::Click { button: MouseButtonKind::Left, x: 40, y: 50 });
    rig1.backend.record_input_event(InputEventKind::Key { label: "Ctrl+K".into(), is_chord: true });
    rig1.backend.handle(Request::ToggleRecording).unwrap();
    rig1.backend.wait_for_transcriptions();

    let id = rig1.library.latest().unwrap().unwrap().id;
    let saved = rig1.library.events(id).unwrap().expect("events.json must be written");
    assert_eq!(saved.events.len(), 2);
    assert_eq!(saved.events[0].kind, InputEventKind::Click { button: MouseButtonKind::Left, x: 40, y: 50 });
    assert_eq!(saved.events[1].kind, InputEventKind::Key { label: "Ctrl+K".into(), is_chord: true });

    // A second recording with no events writes no events.json.
    let mut rig2 = rig(recorded_mic(), TranscriptOutcome::Unavailable("none".into()));
    rig2.backend.handle(Request::ToggleRecording).unwrap();
    rig2.backend.handle(Request::ToggleRecording).unwrap();
    rig2.backend.wait_for_transcriptions();
    let id2 = rig2.library.latest().unwrap().unwrap().id;
    assert_eq!(rig2.library.events(id2).unwrap(), None);
}

const SESSION_FAKE_SERVER_SRC: &str = r##"
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

fn append_line(path: &PathBuf, line: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_str.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_len);
    Some((method, path, headers, body))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let mut i = 0;
    let end = haystack.len() - needle.len();
    while i <= end {
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_multipart(content_type: &str, body: &[u8]) -> (HashMap<String, String>, Vec<u8>) {
    let mut fields = HashMap::new();
    let mut file_bytes = Vec::new();
    let boundary = match content_type.split("boundary=").nth(1) {
        Some(b) => b.trim().trim_matches('"').to_string(),
        None => return (fields, file_bytes),
    };
    let delim = format!("--{boundary}").into_bytes();
    let mut pos = 0;
    while let Some(rel) = find_subslice(&body[pos..], &delim) {
        let start = pos + rel + delim.len();
        if body[start..].starts_with(b"--") {
            break;
        }
        let part_start = if body[start..].starts_with(b"\r\n") { start + 2 } else { start };
        let next = match find_subslice(&body[part_start..], &delim) {
            Some(p) => part_start + p,
            None => body.len(),
        };
        let mut part = &body[part_start..next];
        if part.ends_with(b"\r\n") {
            part = &part[..part.len() - 2];
        }
        if let Some(hdr_end) = find_subslice(part, b"\r\n\r\n") {
            let hdr = String::from_utf8_lossy(&part[..hdr_end]);
            let val = &part[hdr_end + 4..];
            if let Some(name_part) = hdr.split("name=\"").nth(1) {
                if let Some(name) = name_part.split('"').next() {
                    if name == "file" {
                        file_bytes = val.to_vec();
                    } else {
                        fields.insert(name.to_string(), String::from_utf8_lossy(val).to_string());
                    }
                }
            }
        }
        pos = next;
    }
    (fields, file_bytes)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 8080;
    let mut inference_path = "/inference".to_string();
    let mut model_path = PathBuf::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--host" if i + 1 < args.len() => { host = args[i + 1].clone(); i += 2; }
            "--port" if i + 1 < args.len() => { port = args[i + 1].parse().unwrap_or(8080); i += 2; }
            "--inference-path" if i + 1 < args.len() => { inference_path = args[i + 1].clone(); i += 2; }
            "-m" if i + 1 < args.len() => { model_path = PathBuf::from(&args[i + 1]); i += 2; }
            _ => { i += 1; }
        }
    }
    let dir = model_path.parent().map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let mut mode = String::from("heartbeat");
    let mut gate_req: usize = 0;
    if let Ok(cfg) = fs::read_to_string(&model_path) {
        for line in cfg.lines() {
            if let Some(m) = line.strip_prefix("mode=") {
                mode = m.trim().to_string();
            } else if let Some(g) = line.strip_prefix("gate_req=") {
                gate_req = g.trim().parse().unwrap_or(0);
            }
        }
    }
    append_line(&dir.join("server-spawns.log"), &args[1..].join(" "));

    if mode == "exit_on_start" {
        eprintln!("simulated server start failure");
        std::process::exit(42);
    }

    let listener = TcpListener::bind(format!("{host}:{port}")).expect("bind failed");
    let alive_path = dir.join("server-alive.log");
    thread::spawn(move || loop {
        append_line(&alive_path, "x");
        thread::sleep(Duration::from_millis(20));
    });

    let mut req_count: usize = 0;
    for incoming in listener.incoming() {
        let Ok(mut stream) = incoming else { continue };
        let Some((method, path, headers, body)) = read_http_request(&mut stream) else { continue };
        if method == "GET" && path == "/health" {
            let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}";
            let _ = stream.write_all(resp);
            continue;
        }
        if method == "POST" && path == inference_path {
            req_count += 1;
            let ct = headers.get("content-type").cloned().unwrap_or_default();
            let (fields, _wav) = parse_multipart(&ct, &body);
            let mut summary: Vec<String> = fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
            summary.sort();
            append_line(
                &dir.join("server-requests.log"),
                &format!("req={req_count} {}", summary.join(" ")),
            );
            if gate_req != 0 && req_count == gate_req {
                let _ = fs::write(dir.join("gate-entered.flag"), b"1");
                while !dir.join("gate-release.flag").exists() {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            let payload = format!(
                r#"{{"task":"transcribe","language":"auto","detected_language":"es","duration":1.5,"text":"server req {req_count}","segments":[{{"id":0,"start":0.25,"end":1.25,"text":" server req {req_count} "}}]}}"#
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            continue;
        }
        let resp = b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found";
        let _ = stream.write_all(resp);
    }
}
"##;

fn compiled_session_fake_server() -> &'static Path {
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::OnceLock;
    use recorder_transcribe::SERVER_FILE_NAME;

    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        std::fs::create_dir_all(&tmp).unwrap();
        let src = tmp.join("session_fake_whisper_server.rs");
        let bin = tmp.join(format!("session_fake_{SERVER_FILE_NAME}"));
        let up_to_date = bin.is_file()
            && std::fs::read_to_string(&src).ok().as_deref() == Some(SESSION_FAKE_SERVER_SRC);
        if !up_to_date {
            std::fs::write(&src, SESSION_FAKE_SERVER_SRC).unwrap();
            let rustc = Path::new(env!("CARGO"))
                .with_file_name(if cfg!(windows) { "rustc.exe" } else { "rustc" });
            let out = Command::new(&rustc)
                .args(["--edition", "2021", "-C", "opt-level=0", "-o"])
                .arg(&bin)
                .arg(&src)
                .output()
                .unwrap_or_else(|e| panic!("failed to invoke {rustc:?}: {e}"));
            assert!(
                out.status.success(),
                "compiling session fake server failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        bin
    })
}

fn write_session_fake_cli(dir: &Path) -> std::path::PathBuf {
    let here = dir.display().to_string();
    let (name, body) = if cfg!(windows) {
        (
            "whisper-cli.cmd",
            format!(
                "@echo off\r\nset \"OUT=%~7\"\r\n>> \"{here}\\cli-calls.log\" echo called\r\n\
                 > \"%OUT%.json\" echo {{\"result\":{{\"language\":\"es\"}},\"transcription\":[{{\"offsets\":{{\"from\":100,\"to\":900}},\"text\":\" cli fallback \"}}]}}\r\nexit /b 0\r\n"
            ),
        )
    } else {
        (
            "whisper-cli",
            format!(
                "#!/bin/sh\necho called >> \"{here}/cli-calls.log\"\n\
                 printf '%s' '{{\"result\":{{\"language\":\"es\"}},\"transcription\":[{{\"offsets\":{{\"from\":100,\"to\":900}},\"text\":\" cli fallback \"}}]}}' > \"$7.json\"\n"
            ),
        )
    };
    let cli = dir.join(name);
    std::fs::write(&cli, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    cli
}

/// Media double that writes a real narration WAV at Stop for the engine tests.
#[derive(Default)]
struct FinalPassMedia {
    fail_start: bool,
    fail_stop: bool,
    recorded_empty: bool,
}

struct FinalPassSession {
    package: RecordingPackage,
    fail_stop: bool,
}

impl Media for FinalPassMedia {
    type Session = FinalPassSession;

    fn start(
        &mut self,
        _request: StartRequest<'_>,
        create: &mut dyn FnMut(&[AudioSource]) -> Result<RecordingPackage, String>,
    ) -> Result<Started<FinalPassSession>, String> {
        if self.fail_start {
            return Err("simulated start failure".into());
        }
        let recorded: &[AudioSource] = if self.recorded_empty { &[] } else { &[AudioSource::Microphone] };
        let package = create(recorded)?;
        Ok(Started {
            session: FinalPassSession { package, fail_stop: self.fail_stop },
            notices: Vec::new(),
        })
    }

    fn encode_png(&self, _width: u32, _height: u32, _bgra: &[u8]) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }
}

impl MediaSession for FinalPassSession {
    fn pause(&mut self) -> Result<(), String> { Ok(()) }
    fn resume(&mut self) -> Result<(), String> { Ok(()) }
    fn freeze(&mut self) -> Result<(), String> { Ok(()) }
    fn unfreeze(&mut self) {}
    fn set_overlay(&mut self, _overlay: Option<Arc<RgbaLayer>>) {}
    fn latest_frame(&mut self) -> Option<Frame> { None }
    fn frame_size(&self) -> Size { Size::new(4, 2).unwrap() }
    fn stop(self) -> Result<Finalization, String> {
        if self.fail_stop {
            return Err("simulated stop failure".into());
        }
        std::fs::write(self.package.video(), b"mp4").unwrap();
        let mut wav = recorder_audio::WavWriter::create(
            self.package.narration(),
            16_000,
            1,
            recorder_audio::WavSampleFormat::Pcm16,
        ).unwrap();
        wav.write_chunk(&recorder_audio::AudioChunk {
            source: recorder_audio::AudioSource::Microphone,
            sample_rate: 16_000,
            channels: 1,
            samples: vec![0.2; 16_000],
            media_time: Duration::ZERO,
        }).unwrap();
        wav.finalize().unwrap();
        Ok(Finalization {
            duration: Duration::from_secs(4),
            encoder: "fake".into(),
            frames_written: 120,
            frames_dropped: 0,
        })
    }
}

fn wait_until(why: &str, mut cond: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !cond() {
        assert!(start.elapsed() < Duration::from_secs(10), "{why}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn only_the_final_pass_starts_the_server_and_reaps_it_on_idle() {
    use recorder_transcribe::{SERVER_FILE_NAME, WhisperConfig};

    let dir = tempfile::tempdir().unwrap();
    let cli = write_session_fake_cli(dir.path());
    std::fs::copy(compiled_session_fake_server(), dir.path().join(SERVER_FILE_NAME)).unwrap();
    let model = dir.path().join("ggml-tiny-q5_1.bin");
    std::fs::write(&model, "mode=heartbeat\n").unwrap();
    let mut cfg = WhisperConfig::new(cli, model);
    cfg.timeout = Duration::from_secs(5);

    let library = Library::open(dir.path().join("library")).unwrap();
    let transcriber = Arc::new(WhisperTranscriber::with_config(cfg));
    let mut backend = RecordingSession::new(library.clone(), FinalPassMedia::default(), Arc::clone(&transcriber) as _);

    backend
        .start_with_plan(StartPlan { source: Some(window()), ..StartPlan::default() })
        .unwrap();
    assert!(!transcriber.has_active_engine(), "no Whisper session during capture");
    assert!(!dir.path().join("server-spawns.log").exists());

    backend.handle(Request::ToggleRecording).unwrap();
    backend.wait_for_transcriptions();

    let latest = library.latest().unwrap().unwrap();
    let saved = library.transcript(latest.id).unwrap().expect("final transcript saved");
    assert_eq!(saved.segments[0].text, "server req 1");
    assert!(backend.take_notices().is_empty());

    let spawns = std::fs::read_to_string(dir.path().join("server-spawns.log")).unwrap();
    assert_eq!(spawns.lines().count(), 1, "expected 1 server spawn: {spawns}");
    let reqs = std::fs::read_to_string(dir.path().join("server-requests.log")).unwrap();
    let req_lines: Vec<_> = reqs.lines().collect();
    assert_eq!(req_lines.len(), 1, "{req_lines:?}");
    assert!(req_lines[0].contains("beam_size=5") && req_lines[0].contains("audio_ctx=0"), "{}", req_lines[0]);

    // Idle server was shut down and reaped cleanly.
    assert!(!transcriber.has_active_engine());
    assert_eq!(transcriber.active_leases(), 0);
    let alive = dir.path().join("server-alive.log");
    let len_after = std::fs::metadata(&alive).unwrap().len();
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(std::fs::metadata(&alive).unwrap().len(), len_after);
}

#[test]
fn server_fallback_in_session_surfaces_notice_without_failing_recording() {
    use recorder_transcribe::{SERVER_FILE_NAME, WhisperConfig};

    let dir = tempfile::tempdir().unwrap();
    let cli = write_session_fake_cli(dir.path());
    std::fs::copy(compiled_session_fake_server(), dir.path().join(SERVER_FILE_NAME)).unwrap();
    let model = dir.path().join("ggml-tiny-q5_1.bin");
    std::fs::write(&model, "mode=exit_on_start\n").unwrap();
    let mut cfg = WhisperConfig::new(cli, model);
    cfg.timeout = Duration::from_secs(5);

    let library = Library::open(dir.path().join("library")).unwrap();
    let transcriber = Arc::new(WhisperTranscriber::with_config(cfg));
    let mut backend = RecordingSession::new(library.clone(), FinalPassMedia::default(), Arc::clone(&transcriber) as _);

    backend.select_source(window()).unwrap();
    backend.handle(Request::ToggleRecording).unwrap();
    backend.handle(Request::ToggleRecording).unwrap();
    backend.wait_for_transcriptions();

    let latest = library.latest().unwrap().unwrap();
    assert_eq!(latest.state, RecordingState::Finalized);
    assert_eq!(library.transcript(latest.id).unwrap().unwrap().segments[0].text, "cli fallback");
    let notices = backend.take_notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("whisper-server") && notices[0].contains("whisper-cli"), "{notices:?}");
}

fn setup_session_server_dir(model_cfg: &str) -> (tempfile::TempDir, recorder_transcribe::WhisperConfig) {
    use recorder_transcribe::{SERVER_FILE_NAME, WhisperConfig};
    let dir = tempfile::tempdir().unwrap();
    let cli = write_session_fake_cli(dir.path());
    std::fs::copy(compiled_session_fake_server(), dir.path().join(SERVER_FILE_NAME)).unwrap();
    let model = dir.path().join("ggml-tiny-q5_1.bin");
    std::fs::write(&model, model_cfg).unwrap();
    let mut cfg = WhisperConfig::new(cli, model);
    cfg.timeout = Duration::from_secs(5);
    (dir, cfg)
}

fn assert_server_halted(dir: &Path) {
    let alive = dir.join("server-alive.log");
    let len_after = std::fs::metadata(&alive).unwrap().len();
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(
        std::fs::metadata(&alive).unwrap().len(),
        len_after,
        "whisper-server kept running after cleanup"
    );
}

#[test]
fn dropping_backend_while_transcribing_joins_the_worker_and_reaps_server() {
    let (dir, cfg) = setup_session_server_dir("mode=heartbeat\ngate_req=1\n");
    let library = Library::open(dir.path().join("library")).unwrap();
    let transcriber = Arc::new(WhisperTranscriber::with_config(cfg));
    let mut backend = RecordingSession::new(library.clone(), FinalPassMedia::default(), Arc::clone(&transcriber) as _);
    backend
        .start_with_plan(StartPlan { source: Some(window()), ..StartPlan::default() })
        .unwrap();
    backend.handle(Request::ToggleRecording).unwrap();
    let id = library.latest().unwrap().unwrap().id;
    wait_until("final pass entered gate", || dir.path().join("gate-entered.flag").exists());

    // Release the gate from another thread while `drop(backend)` is blocked joining.
    let release_path = dir.path().join("gate-release.flag");
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        std::fs::write(release_path, b"1").unwrap();
    });
    let drop_start = std::time::Instant::now();
    drop(backend);
    let drop_elapsed = drop_start.elapsed();
    releaser.join().unwrap();

    assert!(
        drop_elapsed >= Duration::from_millis(100),
        "Drop must join in-flight transcription thread instead of detaching (elapsed={drop_elapsed:?})"
    );
    assert_eq!(library.transcript(id).unwrap().unwrap().segments[0].text, "server req 1");
    assert_eq!(transcriber.active_leases(), 0);
    assert!(!transcriber.has_active_engine());
    assert_server_halted(dir.path());
}

#[test]
fn early_exit_paths_do_not_start_the_engine() {
    // A failed start must not open the engine.
    {
        let (dir, cfg) = setup_session_server_dir("mode=heartbeat\n");
        let library = Library::open(dir.path().join("library")).unwrap();
        let transcriber = Arc::new(WhisperTranscriber::with_config(cfg));
        let mut backend = RecordingSession::new(
            library,
            FinalPassMedia { fail_start: true, ..FinalPassMedia::default() },
            Arc::clone(&transcriber) as _,
        );
        assert!(
            backend
                .start_with_plan(StartPlan { source: Some(window()), ..StartPlan::default() })
                .is_err()
        );
        assert_eq!(transcriber.active_leases(), 0);
        assert!(!transcriber.has_active_engine());
    }

    // A failed Stop must not open the engine.
    {
        let (dir, cfg) = setup_session_server_dir("mode=heartbeat\n");
        let library = Library::open(dir.path().join("library")).unwrap();
        let transcriber = Arc::new(WhisperTranscriber::with_config(cfg));
        let mut backend = RecordingSession::new(
            library,
            FinalPassMedia { fail_stop: true, ..FinalPassMedia::default() },
            Arc::clone(&transcriber) as _,
        );
        backend
            .start_with_plan(StartPlan { source: Some(window()), ..StartPlan::default() })
            .unwrap();
        backend.handle(Request::ToggleRecording).unwrap();
        backend.wait_for_transcriptions();
        assert_eq!(transcriber.active_leases(), 0);
        assert!(!transcriber.has_active_engine());
        assert!(!dir.path().join("server-spawns.log").exists());
    }

    // With no recorded audio, Stop has nothing to transcribe.
    {
        let (dir, cfg) = setup_session_server_dir("mode=heartbeat\n");
        let library = Library::open(dir.path().join("library")).unwrap();
        let transcriber = Arc::new(WhisperTranscriber::with_config(cfg));
        let mut backend = RecordingSession::new(
            library,
            FinalPassMedia { recorded_empty: true, ..FinalPassMedia::default() },
            Arc::clone(&transcriber) as _,
        );
        backend
            .start_with_plan(StartPlan { source: Some(window()), ..StartPlan::default() })
            .unwrap();
        assert_eq!(transcriber.active_leases(), 0);
        assert!(!transcriber.has_active_engine());
        backend.handle(Request::ToggleRecording).unwrap();
        backend.wait_for_transcriptions();
        assert_eq!(transcriber.active_leases(), 0);
        assert!(!transcriber.has_active_engine());
    }
}

#[test]
fn stopping_second_recording_does_not_block_ui_behind_overlapping_final_pass() {
    let (dir, cfg) = setup_session_server_dir("mode=heartbeat\ngate_req=1\n");
    let library = Library::open(dir.path().join("library")).unwrap();
    let transcriber = Arc::new(WhisperTranscriber::with_config(cfg));
    let mut backend = RecordingSession::new(library.clone(), FinalPassMedia::default(), Arc::clone(&transcriber) as _);

    // Recording 1 stops and its final pass blocks in the fake server.
    backend
        .start_with_plan(StartPlan { source: Some(window()), ..StartPlan::default() })
        .unwrap();
    backend.handle(Request::ToggleRecording).unwrap();
    let rec1_id = library.latest().unwrap().unwrap().id;
    wait_until("rec 1 final entered gate", || dir.path().join("gate-entered.flag").exists());

    // Start the second recording while the first final pass still holds the engine.
    backend
        .start_with_plan(StartPlan { source: Some(window()), ..StartPlan::default() })
        .unwrap();

    // Stopping Recording 2 on the UI thread MUST return promptly WITHOUT blocking
    // behind Recording 1's gated Final pass!
    let stop_start = std::time::Instant::now();
    backend.handle(Request::ToggleRecording).unwrap();
    let stop_elapsed = stop_start.elapsed();
    assert!(
        stop_elapsed < Duration::from_millis(500),
        "Recording 2 stop() blocked UI thread behind Recording 1's Final pass ({stop_elapsed:?})"
    );
    let rec2_id = library.latest().unwrap().unwrap().id;
    assert_ne!(rec1_id, rec2_id);

    // Wait for the second final pass to lease the same engine before releasing the first.
    wait_until("rec 2 did not lease the engine", || transcriber.active_leases() >= 3);
    std::fs::write(dir.path().join("gate-release.flag"), b"1").unwrap();
    backend.wait_for_transcriptions();
    assert_eq!(library.transcript(rec1_id).unwrap().unwrap().segments[0].text, "server req 1");
    assert_eq!(library.transcript(rec2_id).unwrap().unwrap().segments[0].text, "server req 2");
    let spawns = std::fs::read_to_string(dir.path().join("server-spawns.log")).unwrap();
    assert_eq!(spawns.lines().count(), 1, "overlapping final passes share a warm server");
    assert_eq!(transcriber.active_leases(), 0);
    assert!(!transcriber.has_active_engine());
    assert_server_halted(dir.path());
}

#[test]
fn video_settings_are_forwarded_into_media_start_requests() {
    let Rig { _dir, video_requests, mut backend, .. } =
        rig(Script::default(), TranscriptOutcome::Unavailable("no whisper".into()));

    backend.handle(Request::ToggleRecording).unwrap();
    backend.handle(Request::ToggleRecording).unwrap();

    let custom = VideoSettings { max_width: Some(1920), max_height: Some(1080), bitrate_kbps: Some(4500) };
    backend.set_video_settings(custom);
    backend.handle(Request::ToggleRecording).unwrap();
    backend.handle(Request::ToggleRecording).unwrap();

    assert_eq!(*video_requests.borrow(), [VideoSettings::default(), custom]);
}

/// Frame backend that can signal when the scene fingerprints are computed,
/// wait on a gate, fail, or panic.
#[derive(Default)]
struct FakeFrames {
    gate: Mutex<Option<Receiver<()>>>,
    scene_scanned: Option<Sender<()>>,
    fail: Option<String>,
    panic: bool,
}

impl recorder_app::keyframes::FrameBackend for FakeFrames {
    fn fingerprints(&self, _: &Path, times: &[u64]) -> Result<Vec<Fingerprint>, String> {
        if let Some(gate) = self.gate.lock().unwrap().take() {
            gate.recv_timeout(Duration::from_secs(10)).expect("extraction released");
        }
        let fingerprints = times.iter().map(|_| Fingerprint::of(&Image::filled(64, 36, [0; 3]))).collect();
        if let Some(scene_scanned) = &self.scene_scanned {
            scene_scanned.send(()).unwrap();
        }
        Ok(fingerprints)
    }
    fn frames(&self, _: &Path, times: &[u64], _: u32) -> Result<Vec<Image>, String> {
        if self.panic {
            panic!("decoder bug");
        }
        if let Some(why) = &self.fail {
            return Err(why.clone());
        }
        Ok(times.iter().map(|&t| Image::filled(768, 432, [(t / 100 % 256) as u8; 3])).collect())
    }
    fn encode_jpeg(&self, _: &Image, _: f32) -> Result<Vec<u8>, String> {
        Ok(b"\xFF\xD8\xFF".to_vec())
    }
}

fn keyframes_of(library: &Library, id: recorder_library::RecordingId) -> serde_json::Value {
    let metadata = library.root().join(id.to_string()).join("metadata.json");
    serde_json::from_slice::<serde_json::Value>(&std::fs::read(metadata).unwrap()).unwrap()["keyframes"].clone()
}

#[test]
fn video_recordings_get_keyframes_in_parallel_and_finish_when_both_tracks_end() {
    use recorder_library::{InputEventKind, KeyframeReason, MouseButtonKind};

    let Rig { _dir, library, transcriber, backend, .. } =
        rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
    let frames = Arc::new(FakeFrames::default());
    let (release_frames, frames_gate) = mpsc::channel();
    *frames.gate.lock().unwrap() = Some(frames_gate);
    let (release_whisper, whisper_gate) = mpsc::channel();
    *transcriber.gate.lock().unwrap() = Some(whisper_gate);
    let mut backend = backend.with_frame_backend(frames);
    let updates = backend.subscribe_to_processing();
    backend.publish_idle_status();

    backend.handle(Request::ToggleRecording).unwrap();
    backend.record_input_event(InputEventKind::Click { button: MouseButtonKind::Left, x: 1, y: 1 });
    backend.handle(Request::ToggleFreeze).unwrap();
    backend.update_marks(Some(RgbaLayer::new(Size::new(4, 2).unwrap())));
    backend.handle(Request::ToggleRecording).unwrap();

    let id = library.latest().unwrap().expect("visible before processing").id;
    let text = id.to_string();
    assert_eq!(keyframes_of(&library, id), serde_json::json!({"status": "pending", "count": 0, "pages": 0}));
    assert_eq!(status(&library), expected_status(Some(&text), "processing", Some("recording_saved, extracting_keyframes")));

    release_whisper.send(()).unwrap();
    let step = || {
        // Read without `status`'s temp-file check: the app may be mid-replace.
        std::fs::read(library.root().join(".status").join("current.json")).ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .map(|value| value["step"].clone())
    };
    wait_until("transcription ends first", || step() == Some(serde_json::json!("extracting_keyframes")));
    assert_eq!(status(&library)["state"], "processing", "not done while key frames run");
    assert_eq!(library.transcript(id).unwrap(), Some(transcript()));

    release_frames.send(()).unwrap();
    backend.wait_for_transcriptions();
    assert_eq!(status(&library), expected_status(Some(&text), "done", Some("transcript_ready")));
    let index = library.keyframes(id).unwrap().expect("keyframes/index.json");
    assert!(index.frames[0].reasons.contains(&KeyframeReason::Canvas), "{:?}", index.frames[0]);
    assert!(index.frames[0].reasons.contains(&KeyframeReason::Click), "events.json clicks are moments");
    let pages = library.overview(id).unwrap().unwrap().pages.len();
    assert_eq!(
        keyframes_of(&library, id),
        serde_json::json!({"status": "ready", "count": index.frames.len(), "pages": pages}),
    );
    let stages: Vec<ProcessingStage> = updates.try_iter().map(|update| update.stage).collect();
    assert_eq!(&stages[..2], [ProcessingStage::Finalized, ProcessingStage::ExtractingKeyframes]);
    assert_eq!(
        stages.last(),
        Some(&ProcessingStage::KeyframesReady { count: index.frames.len() as u32, pages: pages as u32 }),
    );
    assert!(stages.contains(&ProcessingStage::Completed { has_segments: true }));
    assert!(backend.take_notices().is_empty());
}

#[test]
fn keyframes_include_narration_when_scene_scan_finishes_before_whisper() {
    use recorder_library::KeyframeReason;

    let Rig { _dir, library, transcriber, backend, .. } =
        rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
    let (scene_scanned, scan) = mpsc::channel();
    let (release_whisper, whisper_gate) = mpsc::channel();
    *transcriber.gate.lock().unwrap() = Some(whisper_gate);
    let mut backend = backend.with_frame_backend(Arc::new(FakeFrames {
        scene_scanned: Some(scene_scanned),
        ..FakeFrames::default()
    }));
    let updates = backend.subscribe_to_processing();
    backend.handle(Request::ToggleRecording).unwrap();
    backend.handle(Request::ToggleRecording).unwrap();

    scan.recv_timeout(Duration::from_secs(2)).expect("scene scan runs with Whisper held");
    let id = library.latest().unwrap().unwrap().id;
    assert_eq!(library.transcript(id).unwrap(), None);
    for stage in [ProcessingStage::Finalized, ProcessingStage::ExtractingKeyframes] {
        assert_eq!(updates.try_recv().unwrap().stage, stage);
    }
    // Give an incorrectly ungated worker a chance to publish. The gate, not
    // timing, ensures any stage received here is definitely before Whisper.
    let premature = updates.recv_timeout(Duration::from_secs(1));
    let pending = keyframes_of(&library, id);
    release_whisper.send(()).unwrap();
    backend.wait_for_transcriptions();

    assert_eq!(library.transcript(id).unwrap(), Some(transcript()));
    let index = library.keyframes(id).unwrap().unwrap();
    assert_eq!(index.frames[0].media_time_ms, 1_000, "the late narration provides the first moment");
    assert_eq!(index.frames[0].reasons, [KeyframeReason::Narration]);
    assert!(matches!(premature, Err(mpsc::RecvTimeoutError::Timeout)), "premature: {premature:?}");
    assert_eq!(pending, serde_json::json!({"status": "pending", "count": 0, "pages": 0}));
    let pages = library.overview(id).unwrap().unwrap().pages;
    assert_eq!(pages[0].keyframes[0], index.frames[0].number);
    assert_eq!(keyframes_of(&library, id), serde_json::json!({"status": "ready", "count": index.frames.len(), "pages": pages.len()}));
    let stages: Vec<_> = updates.try_iter().map(|update| update.stage).collect();
    assert_eq!(stages[0], ProcessingStage::SavingTranscript);
    assert_eq!(stages[1], ProcessingStage::Completed { has_segments: true });
    assert_eq!(stages[2], ProcessingStage::KeyframesReady { count: index.frames.len() as u32, pages: pages.len() as u32 });
    assert_eq!(status(&library), expected_status(Some(&id.to_string()), "done", Some("transcript_ready")));
}

#[test]
fn keyframes_finish_without_a_transcript_when_whisper_is_skipped_or_fails() {
    for (script, save_transcript, outcome, state, step) in [
        (Script::default(), true, TranscriptOutcome::Completed(transcript()), "done", "no_audio"),
        (recorded_mic(), false, TranscriptOutcome::Completed(transcript()), "done", "transcript_off"),
        (recorded_mic(), true, TranscriptOutcome::Unavailable("no whisper".into()), "failed", "whisper_unavailable"),
        (recorded_mic(), true, TranscriptOutcome::Failed("exit 3".into()), "failed", "transcription_failed"),
    ] {
        let Rig { _dir, library, transcriber, backend, .. } = rig(script, outcome);
        let mut backend = backend.with_frame_backend(Arc::new(FakeFrames::default()));
        backend.start_with_plan(StartPlan { save_transcript, ..StartPlan::default() }).unwrap();
        backend.handle(Request::ToggleRecording).unwrap();
        backend.wait_for_transcriptions();

        let id = library.latest().unwrap().unwrap().id;
        let index = library.keyframes(id).unwrap().unwrap();
        let pages = library.overview(id).unwrap().unwrap().pages;
        assert_eq!(keyframes_of(&library, id), serde_json::json!({"status": "ready", "count": index.frames.len(), "pages": pages.len()}));
        assert_eq!(library.transcript(id).unwrap(), None);
        assert_eq!(status(&library), expected_status(Some(&id.to_string()), state, Some(step)));
        assert_eq!(*transcriber.seen.lock().unwrap(), if state == "done" { &[][..] } else { &["narration.wav"][..] });
    }
}

#[test]
fn keyframes_finish_if_the_transcription_worker_unwinds() {
    let Rig { _dir, library, transcriber, backend, .. } =
        rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
    let (release_whisper, whisper_gate) = mpsc::channel();
    *transcriber.gate.lock().unwrap() = Some(whisper_gate);
    drop(release_whisper); // The fake transcriber unwinds on a disconnected gate.
    let mut backend = backend.with_frame_backend(Arc::new(FakeFrames::default()));
    backend.handle(Request::ToggleRecording).unwrap();
    backend.handle(Request::ToggleRecording).unwrap();
    backend.wait_for_transcriptions();

    let id = library.latest().unwrap().unwrap().id;
    assert_eq!(*transcriber.seen.lock().unwrap(), ["narration.wav"]);
    assert_eq!(library.transcript(id).unwrap(), None);
    assert_eq!(keyframes_of(&library, id)["status"], "ready");
    assert!(library.keyframes(id).unwrap().is_some());
    assert!(library.overview(id).unwrap().is_some());
}

#[test]
fn a_failed_or_panicking_extraction_is_non_fatal_and_never_left_pending() {
    for (frames, error) in [
        (FakeFrames { fail: Some("no decoder".into()), ..FakeFrames::default() }, "no decoder"),
        (FakeFrames { panic: true, ..FakeFrames::default() }, "extraction stopped unexpectedly: decoder bug"),
    ] {
        let Rig { _dir, library, backend, .. } = rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
        let mut backend = backend.with_frame_backend(Arc::new(frames));
        let updates = backend.subscribe_to_processing();
        backend.handle(Request::ToggleRecording).unwrap();
        backend.handle(Request::ToggleRecording).unwrap();
        backend.wait_for_transcriptions();

        let id = library.latest().unwrap().unwrap().id;
        assert_eq!(
            keyframes_of(&library, id),
            serde_json::json!({"status": "failed", "count": 0, "pages": 0, "error": error}),
        );
        assert_eq!(library.keyframes(id).unwrap(), None);
        let files = library.get(id).unwrap();
        assert_eq!(std::fs::read(&files.video).unwrap(), b"mp4", "the video is untouched");
        assert_eq!(library.transcript(id).unwrap(), Some(transcript()));
        assert_eq!(status(&library), expected_status(Some(&id.to_string()), "done", Some("transcript_ready")));
        let message = format!("Key frames not extracted: {error}");
        assert_eq!(backend.take_notices(), [message.clone()]);
        assert!(updates.try_iter().any(|update| update.stage == ProcessingStage::KeyframesFailed(message.clone())));
    }
}

#[test]
fn audio_only_recordings_skip_keyframes_and_no_backend_keeps_the_old_metadata() {
    use recorder_app::sources::AudioOnlyMode;

    let Rig { _dir, library, backend, .. } = rig(
        Script { recorded: vec![AudioSource::System], loopback_wav: Some(recorder_audio::AudioSource::System), ..Script::default() },
        TranscriptOutcome::Completed(transcript()),
    );
    let mut backend = backend.with_frame_backend(Arc::new(FakeFrames::default()));
    let updates = backend.subscribe_to_processing();
    backend.select_source(Source::audio_only(AudioOnlyMode::System)).unwrap();
    backend.handle(Request::ToggleRecording).unwrap();
    backend.handle(Request::ToggleRecording).unwrap();
    backend.wait_for_transcriptions();
    let id = library.latest().unwrap().unwrap().id;
    assert_eq!(keyframes_of(&library, id), serde_json::json!({"status": "skipped", "count": 0, "pages": 0}));
    assert!(!updates.try_iter().any(|update| update.stage == ProcessingStage::ExtractingKeyframes));
    assert!(!library.root().join(id.to_string()).join("keyframes").exists());

    // Without a frame backend nothing changes: no `keyframes` field at all.
    let mut plain = rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
    plain.backend.handle(Request::ToggleRecording).unwrap();
    plain.backend.handle(Request::ToggleRecording).unwrap();
    plain.backend.wait_for_transcriptions();
    let id = plain.library.latest().unwrap().unwrap().id;
    assert_eq!(keyframes_of(&plain.library, id), serde_json::Value::Null);
}

#[test]
fn keyframes_left_pending_by_a_previous_run_are_marked_failed_at_start_up() {
    let Rig { _dir, library, backend, .. } = rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
    let stale = library.create_recording(NewRecording { title: "t".into(), source: "s".into(), audio: vec![] }).unwrap().id();
    library
        .finalize_with_keyframes(
            stale,
            Finalization { duration: Duration::from_secs(1), encoder: "fake".into(), frames_written: 1, frames_dropped: 0 },
            Some(recorder_library::KeyframesStatus::pending()),
        )
        .unwrap();
    let mut backend = backend.with_frame_backend(Arc::new(FakeFrames::default()));
    backend.recover_interrupted_keyframes();
    assert_eq!(keyframes_of(&library, stale)["status"], "failed");
    assert!(backend.take_notices().is_empty());
}
