//! Start/stop/finalize/screenshot/transcription orchestration of the real
//! backend, with fake media and transcription behind its two seams and a
//! real library in a temp folder.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use recorder_app::backend::{BackendError, Frame, RecorderBackend};
use recorder_app::session::{
    LibraryBackend, library_root, Media, MediaSession, ProcessingStage, StartRequest, Started, TranscriptOutcome,
    Transcriber, TranscriptionStep,
};
use recorder_app::sources::{AudioSettings, ScreenRect, Source, SourceKind};
use recorder_audio::CaptureSource;
use recorder_interaction::{ComposedFrame, PixelRect, RegionCapture, RgbaLayer, Size};
use recorder_library::{
    AudioSource, Finalization, Library, RecordingPackage, RecordingState, Transcript, TranscriptSegment,
};

type Calls = Rc<RefCell<Vec<String>>>;

#[derive(Default, Clone)]
struct Script {
    /// Audio the media layer ends up recording (after its own fallbacks).
    recorded: Vec<AudioSource>,
    notices: Vec<String>,
    fail_start: bool,
    fail_stop: bool,
    narration: bool,
    loopback_wav: Option<recorder_audio::AudioSource>,
    /// Raised by the running session, e.g. a device unplugged mid-recording.
    runtime_notice: Option<String>,
    /// A summary the session reports only when the recording ends.
    closing_notice: Option<String>,
    /// Overrides the live preview's caption while it runs (shared with the test).
    caption: Rc<RefCell<Option<String>>>,
}

struct FakeMedia {
    calls: Calls,
    script: Script,
    requests: Rc<RefCell<Vec<Vec<CaptureSource>>>>,
}

struct FakeSession {
    calls: Calls,
    package: RecordingPackage,
    audio_only: bool,
    script: Script,
    live_transcription: bool,
}

impl Media for FakeMedia {
    type Session = FakeSession;

    fn start(
        &mut self,
        request: StartRequest<'_>,
        create: &mut dyn FnMut(&[AudioSource]) -> Result<RecordingPackage, String>,
    ) -> Result<Started<FakeSession>, String> {
        self.requests.borrow_mut().push(request.audio.clone());
        self.calls.borrow_mut().push(format!("start {}", request.source.name));
        if request.live_transcription {
            self.calls.borrow_mut().push("preview requested".into());
        }
        if std::mem::take(&mut self.script.fail_start) {
            return Err("no capture device".into());
        }
        let package = create(&self.script.recorded)?;
        let session = FakeSession {
            calls: self.calls.clone(), package, audio_only: request.source.is_audio_only(), script: self.script.clone(),
            live_transcription: request.live_transcription,
        };
        Ok(Started { session, notices: self.script.notices.clone() })
    }

    fn encode_png(&self, width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>, String> {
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
    fn set_overlay(&mut self, overlay: Option<RgbaLayer>) {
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
    fn live_caption(&mut self) -> Option<String> {
        let caption = self.script.caption.borrow().clone();
        self.live_transcription.then(|| caption.unwrap_or_else(|| "local provisional text".into()))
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
    transcriber: Arc<FakeTranscriber>,
    backend: LibraryBackend<FakeMedia>,
    script_caption: Rc<RefCell<Option<String>>>,
}

fn rig(script: Script, outcome: TranscriptOutcome) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let calls = Calls::default();
    let requests = Rc::default();
    let script_caption = Rc::clone(&script.caption);
    let media = FakeMedia { calls: calls.clone(), script, requests: Rc::clone(&requests) };
    let transcriber = Arc::new(FakeTranscriber { outcome, seen: Mutex::default(), gate: Mutex::default() });
    let mut backend = LibraryBackend::new(library.clone(), media, transcriber.clone());
    backend.select_source(window()).unwrap();
    Rig { _dir: dir, library, calls, requests, transcriber, backend, script_caption }
}

fn recorded_mic() -> Script {
    Script { recorded: vec![AudioSource::Microphone], narration: true, ..Script::default() }
}

#[test]
fn setup_preview_is_local_and_one_shot_while_both_modes_get_final_transcripts() {
    // The Windows shell holds a boxed backend; exercise that forwarding too.
    let Rig { _dir, library, transcriber, calls, backend, .. } =
        rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
    let mut backend: Box<dyn RecorderBackend> = Box::new(backend);

    for setup in [Some(true), None, Some(false)] {
        if let Some(enabled) = setup {
            backend.select_source_for_setup(window(), enabled).unwrap();
        }
        assert_eq!(backend.start(), Ok(()));
        assert_eq!(backend.live_caption().as_deref(), (setup == Some(true)).then_some("local provisional text"));
        assert!(backend.take_notices().is_empty());
        assert_eq!(backend.select_source_for_setup(window(), true),
            Err(BackendError("the source cannot change while recording".into())));
        assert_eq!(backend.stop(), Ok(()));
        assert_eq!(backend.live_caption(), None);
        backend.finish_background_work();
        let latest = library.latest().unwrap().unwrap();
        assert_eq!(latest.state, RecordingState::Finalized);
        assert_eq!(library.transcript(latest.id).unwrap(), Some(transcript()));
        assert!(backend.take_notices().is_empty());
    }
    assert_eq!(library.list().unwrap().recordings.len(), 3);
    assert_eq!(*transcriber.seen.lock().unwrap(), ["narration.wav"; 3]);
    assert_eq!(calls.borrow().iter().filter(|call| *call == "preview requested").count(), 1);
}

#[test]
fn failed_setup_start_consumes_preview_and_new_source_selection_supersedes_it() {
    let script = Script { fail_start: true, ..recorded_mic() };
    let mut rig = rig(script, TranscriptOutcome::Completed(transcript()));
    rig.backend.select_source_for_setup(window(), true).unwrap();
    assert_eq!(rig.backend.start(), Err(BackendError("cannot start recording: no capture device".into())));
    assert_eq!(*rig.calls.borrow(), ["start Bug report - Firefox", "preview requested"]);
    assert_eq!(rig.backend.live_caption(), None);
    assert_eq!(rig.backend.stop(), Err(BackendError("not recording".into())));
    assert!(rig.library.list().unwrap().recordings.is_empty());
    assert!(rig.backend.take_notices().is_empty());
    assert!(rig.transcriber.seen.lock().unwrap().is_empty());

    rig.backend.start().unwrap();
    assert_eq!(rig.backend.live_caption(), None);
    rig.backend.stop().unwrap();
    rig.backend.select_source_for_setup(window(), true).unwrap();
    rig.backend.select_source(window()).unwrap();
    rig.backend.start().unwrap();
    assert_eq!(rig.backend.live_caption(), None);
    rig.backend.stop().unwrap();
    rig.backend.wait_for_transcriptions();
    assert_eq!(rig.library.list().unwrap().recordings.len(), 2);
    assert_eq!(*rig.transcriber.seen.lock().unwrap(), ["narration.wav"; 2]);
    assert_eq!(rig.calls.borrow().iter().filter(|call| *call == "preview requested").count(), 1);
}

#[test]
fn start_records_the_selected_source_with_its_planned_audio_and_stays_invisible_until_stop() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.start().unwrap();
    assert_eq!(
        *rig.requests.borrow(),
        [vec![CaptureSource::Microphone, CaptureSource::Application { process_id: 4242 }]]
    );
    assert_eq!(rig.backend.frame_size(), Some(Size::new(4, 2).unwrap()));
    // Recording, not finalized: nothing visible yet.
    assert!(rig.library.list().unwrap().recordings.is_empty());
    assert!(rig.library.latest().unwrap().is_none());

    rig.backend.stop().unwrap();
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
    rig.backend.start().unwrap();
    assert_eq!(*rig.requests.borrow(), [vec![CaptureSource::Application { process_id: 4242 }]]);
}

#[test]
fn start_needs_a_source_and_the_source_is_fixed_while_recording() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path()).unwrap();
    let media = FakeMedia { calls: Calls::default(), script: recorded_mic(), requests: Rc::default() };
    let transcriber = Arc::new(FakeTranscriber {
        outcome: TranscriptOutcome::Failed("x".into()),
        seen: Mutex::default(),
        gate: Mutex::default(),
    });
    let mut backend = LibraryBackend::new(library, media, transcriber);
    assert_eq!(backend.start(), Err(BackendError("no recording source selected".into())));

    backend.select_source(window()).unwrap();
    assert_eq!(backend.selected_source(), Some(&window()));
    backend.start().unwrap();
    assert_eq!(
        backend.select_source(window()),
        Err(BackendError("the source cannot change while recording".into()))
    );
}

#[test]
fn start_failure_creates_nothing_visible_and_leaves_the_backend_idle() {
    let script = Script { fail_start: true, ..recorded_mic() };
    let mut rig = rig(script, TranscriptOutcome::Unavailable("no whisper".into()));
    assert_eq!(rig.backend.start(), Err(BackendError("cannot start recording: no capture device".into())));
    assert!(rig.library.list().unwrap().recordings.is_empty());
    assert_eq!(rig.backend.stop(), Err(BackendError("not recording".into())));
}

#[test]
fn media_notices_from_start_reach_the_shell() {
    let script = Script { notices: vec!["Application audio is not available (x); recording without it.".into()], ..recorded_mic() };
    let mut rig = rig(script, TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.start().unwrap();
    assert_eq!(rig.backend.take_notices(), ["Application audio is not available (x); recording without it."]);
    assert!(rig.backend.take_notices().is_empty());
}

#[test]
fn notices_raised_while_recording_reach_the_shell() {
    let script = Script { runtime_notice: Some("Microphone stopped: audio device for Microphone was lost".into()), ..recorded_mic() };
    let mut rig = rig(script, TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.start().unwrap();
    assert_eq!(rig.backend.take_notices(), ["Microphone stopped: audio device for Microphone was lost"]);
    assert!(rig.backend.take_notices().is_empty());
}

#[test]
fn closing_summaries_reach_the_shell_once_the_recording_stops() {
    let script = Script { closing_notice: Some("video.mp4 is missing 1.5 s of audio because the encoder fell behind.".into()), ..recorded_mic() };
    let mut rig = rig(script, TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.start().unwrap();
    assert!(rig.backend.take_notices().is_empty(), "nothing is summarized while recording");
    rig.backend.stop().unwrap();
    rig.backend.wait_for_transcriptions();
    let notices = rig.backend.take_notices();
    assert_eq!(notices.first().map(String::as_str), Some("video.mp4 is missing 1.5 s of audio because the encoder fell behind."));
    assert_eq!(notices.iter().filter(|n| n.contains("missing")).count(), 1);
}

#[test]
fn pause_freeze_and_overlay_calls_reach_the_session_and_stop_works_while_paused() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.start().unwrap();
    rig.backend.freeze().unwrap();
    rig.backend.set_overlay(Some(RgbaLayer::new(Size::new(4, 2).unwrap())));
    rig.backend.unfreeze().unwrap();
    rig.backend.set_overlay(None);
    rig.backend.pause().unwrap();
    rig.backend.stop().unwrap();
    assert_eq!(
        *rig.calls.borrow(),
        ["start Bug report - Firefox", "freeze", "overlay true", "unfreeze", "overlay false", "pause", "stop"]
    );
    assert!(rig.library.latest().unwrap().is_some());
}

#[test]
fn screenshot_saves_the_cropped_region_at_the_invocation_media_time() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.start().unwrap();
    let frame = rig.backend.latest_composed_frame().unwrap();
    let region = PixelRect { x: 1, y: 0, width: 2, height: 2 };
    rig.backend.screenshot(RegionCapture { frame, region }).unwrap();
    rig.backend.stop().unwrap();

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
fn screenshot_of_a_frame_without_pixels_is_refused() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Unavailable("no whisper".into()));
    rig.backend.start().unwrap();
    let mut frame = frame();
    frame.image.clear();
    let capture = RegionCapture { frame, region: PixelRect { x: 0, y: 0, width: 1, height: 1 } };
    assert_eq!(rig.backend.screenshot(capture), Err(BackendError("screenshot not saved: the frame has no pixels".into())));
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
    rig.backend.start().unwrap();
    assert_eq!(rig.backend.stop(), Ok(()));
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
        rig.backend.start().unwrap();
        assert_eq!(rig.backend.stop(), Ok(()));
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
    rig.backend.start().unwrap();
    rig.backend.stop().unwrap();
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
    let mut backend = LibraryBackend::new(
        library.clone(),
        FakeMedia {
            calls: Calls::default(),
            requests: Rc::default(),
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
    backend.start().unwrap();
    assert_eq!(backend.stop(), Ok(()));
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
    rig.backend.start().unwrap();
    assert_eq!(rig.backend.stop(), Ok(()));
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
    rig.backend.start().unwrap();
    assert_eq!(rig.backend.stop(), Ok(()));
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
    let script = Script { fail_stop: true, ..recorded_mic() };
    let mut rig = rig(script, TranscriptOutcome::Completed(transcript()));
    rig.backend.start().unwrap();
    // The session is gone either way, so the shell returns to idle.
    rig.backend.stop().unwrap();
    assert!(rig.library.latest().unwrap().is_none());
    assert_eq!(rig.backend.take_notices(), ["Recording could not be finalized: sink writer failed"]);
    assert!(rig.transcriber.seen.lock().unwrap().is_empty());
    assert_eq!(rig.backend.stop(), Err(BackendError("not recording".into())));
}

#[test]
fn library_root_is_the_environment_override_else_the_users_videos_folder() {
    use std::ffi::OsString;
    use std::path::PathBuf;
    let home = Some(OsString::from(r"C:\Users\ana"));
    assert_eq!(library_root(Some(OsString::from(r"D:\clips")), home.clone()), PathBuf::from(r"D:\clips"));
    assert_eq!(library_root(None, home.clone()), PathBuf::from(r"C:\Users\ana\Videos\VideoPrompting"));
    assert_eq!(library_root(Some(OsString::new()), home), PathBuf::from(r"C:\Users\ana\Videos\VideoPrompting"));
}

#[test]
fn start_failure_after_package_creation_cleans_up_orphan_directory() {
    let mut script = recorded_mic();
    script.fail_start = true;
    let mut rig = rig(script, TranscriptOutcome::Completed(transcript()));
    assert!(rig.backend.start().is_err());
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

fn expected_status(id: Option<&str>, state: &str, step: Option<&str>, live_text: Option<&str>) -> serde_json::Value {
    serde_json::json!({ "version": 1, "recording_id": id, "state": state, "step": step, "live_text": live_text })
}

#[test]
fn status_file_follows_a_recording_from_idle_through_live_text_to_done() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
    let caption = Rc::clone(&rig.script_caption);
    let (release, gate) = mpsc::channel();
    *rig.transcriber.gate.lock().unwrap() = Some(gate);
    assert!(!rig.library.root().join(".status").exists(), "nothing is written before the shell asks");
    rig.backend.publish_idle_status();
    assert_eq!(status(&rig.library), expected_status(None, "idle", None, None));

    rig.backend.select_source_for_setup(window(), true).unwrap();
    rig.backend.start().unwrap();
    let started = status(&rig.library);
    let id = started["recording_id"].as_str().unwrap().to_owned();
    assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{id}");
    assert_eq!(started, expected_status(Some(&id), "recording", None, None));

    *caption.borrow_mut() = Some("Live: hola".into());
    assert_eq!(rig.backend.live_caption().as_deref(), Some("Live: hola"));
    assert_eq!(status(&rig.library), expected_status(Some(&id), "recording", None, Some("hola")));
    // A newer caption within the throttle window waits for a later poll.
    *caption.borrow_mut() = Some("Live: hola mundo".into());
    rig.backend.live_caption();
    assert_eq!(status(&rig.library), expected_status(Some(&id), "recording", None, Some("hola")));
    std::thread::sleep(Duration::from_millis(550));
    rig.backend.live_caption();
    assert_eq!(status(&rig.library), expected_status(Some(&id), "recording", None, Some("hola mundo")));

    rig.backend.stop().unwrap();
    assert_eq!(rig.library.latest().unwrap().unwrap().id.to_string(), id);
    assert_eq!(status(&rig.library), expected_status(Some(&id), "processing", Some("recording_saved"), None));
    release.send(()).unwrap();
    rig.backend.wait_for_transcriptions();
    assert_eq!(status(&rig.library), expected_status(Some(&id), "done", Some("transcript_ready"), None));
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
        rig.backend.start().unwrap();
        let id = status(&rig.library)["recording_id"].as_str().unwrap().to_owned();
        rig.backend.stop().unwrap();
        rig.backend.wait_for_transcriptions();
        assert_eq!(status(&rig.library), expected_status(Some(&id), state, Some(step), None), "{step}");
    }
}

#[test]
fn an_older_recordings_processing_never_overwrites_a_newer_recordings_status() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
    let (release, gate) = mpsc::channel();
    *rig.transcriber.gate.lock().unwrap() = Some(gate);
    rig.backend.start().unwrap();
    rig.backend.stop().unwrap();
    rig.backend.start().unwrap();
    let newer = status(&rig.library);
    assert_eq!(newer["state"], "recording");
    release.send(()).unwrap();
    // Joins the older recording's transcription only (the newer one is still recording).
    rig.backend.wait_for_transcriptions();
    assert_eq!(status(&rig.library), newer);
    rig.backend.stop().unwrap();
    rig.backend.wait_for_transcriptions();
    assert_eq!(status(&rig.library), expected_status(newer["recording_id"].as_str(), "done", Some("transcript_ready"), None));
}

#[test]
fn a_status_write_failure_is_reported_once_and_never_affects_recording() {
    let mut rig = rig(recorded_mic(), TranscriptOutcome::Completed(transcript()));
    // A plain file where the status folder belongs makes every write fail.
    std::fs::write(rig.library.root().join(".status"), b"not a folder").unwrap();
    rig.backend.publish_idle_status();
    rig.backend.select_source_for_setup(window(), true).unwrap();
    rig.backend.start().unwrap();
    assert_eq!(rig.backend.live_caption().as_deref(), Some("local provisional text"));
    rig.backend.stop().unwrap();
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
    rig1.backend.start().unwrap();
    rig1.backend.record_input_event(InputEventKind::Click { button: MouseButtonKind::Left, x: 40, y: 50 });
    rig1.backend.record_input_event(InputEventKind::Key { label: "Ctrl+K".into(), is_chord: true });
    rig1.backend.stop().unwrap();
    rig1.backend.wait_for_transcriptions();

    let id = rig1.library.latest().unwrap().unwrap().id;
    let saved = rig1.library.events(id).unwrap().expect("events.json must be written");
    assert_eq!(saved.events.len(), 2);
    assert_eq!(saved.events[0].kind, InputEventKind::Click { button: MouseButtonKind::Left, x: 40, y: 50 });
    assert_eq!(saved.events[1].kind, InputEventKind::Key { label: "Ctrl+K".into(), is_chord: true });

    // A second recording with no events writes no events.json.
    let mut rig2 = rig(recorded_mic(), TranscriptOutcome::Unavailable("none".into()));
    rig2.backend.start().unwrap();
    rig2.backend.stop().unwrap();
    rig2.backend.wait_for_transcriptions();
    let id2 = rig2.library.latest().unwrap().unwrap().id;
    assert_eq!(rig2.library.events(id2).unwrap(), None);
}
