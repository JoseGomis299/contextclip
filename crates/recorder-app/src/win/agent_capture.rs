use std::time::Instant;

use recorder_capture::{CaptureTarget, ComposedFrame, blend_over_bgra};
use recorder_interaction::{RgbaLayer, Size};
use recorder_interaction::annotation::{Annotation, CaptureKind};
use recorder_library::RecordingId;

use crate::config::Config;
use crate::control::{CaptureCommand, CaptureResult, Decision, shown};
use crate::remote_setup::{same_target, time_left};
use crate::session::{Frame, Phase};
use crate::sources::{Source, SourceKind};

use super::{Answer, App, agent_annotation::render, control, desktop_sources, log};

pub(super) struct AgentCapture {
    token: RecordingId,
    target: Target,
}

enum Target {
    Screenshot { source: Source, frame: ComposedFrame },
    Video { recording: RecordingId },
}

impl App {
    pub(super) fn remote_capture(&mut self, command: CaptureCommand, deadline: Instant) -> Decision {
        if Instant::now() >= deadline {
            return Decision::TimedOut;
        }
        self.sync_agent_capture();
        let result = match command {
            CaptureCommand::Start { client, description, kind, .. } => {
                self.start_agent_capture(&client, &description, kind, deadline)
            }
            CaptureCommand::Add { session_id, annotation, .. } => self.add_agent_annotation(session_id, &annotation),
            CaptureCommand::Finish { session_id, .. } => self.finish_agent_capture(session_id),
        };
        self.sync_overlays();
        self.tray.update(self.session.state().phase, &self.session.tooltip());
        self.poll_notices();
        match result {
            Ok(result) => Decision::Capture(result),
            Err(decision) => decision,
        }
    }

    fn start_agent_capture(
        &mut self, client: &str, description: &str, kind: CaptureKind, deadline: Instant,
    ) -> Result<CaptureResult, Decision> {
        let remaining = time_left(deadline, Instant::now(), self.session.state().phase)?;
        if self.agent_capture.is_some() {
            return Err(Decision::Failed("an annotated capture is already in progress".into()));
        }
        let selected = self.session.selected_source().filter(|source| !source.is_audio_only())
            .ok_or_else(|| Decision::Failed("choose a display or window in the app's Source menu".into()))?;
        authorize_start(&self.config, || {
            let action = match kind {
                CaptureKind::Screenshot => "take one screenshot",
                CaptureKind::Video => "record a video without audio",
            };
            let prompt = format!(
                "{} asks to {action} of {}.\n\nPurpose: {}\n\nAllow this assistant to add drawings and text and save this capture? Sharing the saved capture requires a separate approval.",
                shown(client, false), shown(&selected.label(), false), shown(description, false),
            );
            control::ask("ContextClip: allow annotated capture?", &prompt, Some(["&Allow", "&Deny"]), remaining)
        })?;
        let source = desktop_sources().into_iter().find(|source| same_target(selected, source))
            .ok_or_else(|| Decision::Failed("the selected display or window is no longer available".into()))?;
        let token = RecordingId::generate().map_err(|error| failed("cannot create an annotated capture session", error))?;
        time_left(deadline, Instant::now(), self.session.state().phase)?;
        let target = match kind {
            CaptureKind::Video => Target::Video {
                recording: self.session.start_agent_video(source)
                    .map_err(|error| failed("cannot start the annotated video", error))?,
            },
            CaptureKind::Screenshot => {
                let target = match source.kind {
                    SourceKind::Monitor { .. } => CaptureTarget::for_monitor(source.handle),
                    SourceKind::Window { .. } => CaptureTarget::for_window(source.handle),
                    SourceKind::AudioOnly { .. } => return Err(Decision::Failed("not a visual capture source".into())),
                };
                let frame = target.and_then(CaptureTarget::capture_frame)
                    .map_err(|error| failed("cannot take the annotated screenshot", error))?;
                Target::Screenshot { source, frame }
            }
        };
        self.agent_capture = Some(AgentCapture { token, target });
        Ok(CaptureResult::Started { session_id: token })
    }

    fn add_agent_annotation(&mut self, token: RecordingId, annotation: &Annotation) -> Result<CaptureResult, Decision> {
        let active = self.agent_capture.as_mut().filter(|active| active.token == token).ok_or_else(no_session)?;
        match &mut active.target {
            Target::Screenshot { frame, .. } => {
                let layer = render(frame.size.width, frame.size.height, std::slice::from_ref(annotation))
                    .map_err(|error| failed("cannot render the annotation", error))?;
                blend_over_bgra(&mut frame.bgra, frame.size, &layer)
                    .map_err(|error| failed("cannot draw on the screenshot", error))?;
            }
            Target::Video { recording } => {
                if self.session.state().phase != Phase::Recording {
                    return Err(Decision::Failed("resume the video in the app before adding an annotation".into()));
                }
                let size = self.session.frame_size().ok_or_else(no_session)?;
                let layer = render(size.width(), size.height(), std::slice::from_ref(annotation))
                    .map_err(|error| failed("cannot render the annotation", error))?;
                let layer = RgbaLayer::from_pixels(size, layer.pixels().to_vec())
                    .ok_or_else(|| Decision::Failed("invalid annotation layer".into()))?;
                self.session.append_agent_mark(*recording, layer)
                    .map_err(|error| failed("cannot draw on the video", error))?;
            }
        }
        Ok(CaptureResult::Added {})
    }

    fn finish_agent_capture(&mut self, token: RecordingId) -> Result<CaptureResult, Decision> {
        if self.agent_capture.as_ref().is_none_or(|active| active.token != token) {
            return Err(no_session());
        }
        match self.agent_capture.take().expect("validated session").target {
            Target::Video { recording } => {
                self.flush_canvas_marks();
                let recording_id = self.session.finish_agent_video(recording)
                    .map_err(|error| failed("cannot save the annotated video", error))?;
                Ok(CaptureResult::Finished { recording_id, screenshot_number: None })
            }
            Target::Screenshot { source, frame } => {
                let size = Size::new(frame.size.width, frame.size.height).expect("capture dimensions were validated");
                let frame = Frame { id: 0, media_time: frame.media_time, size, image: frame.bgra };
                let (recording_id, number) = self.session.save_agent_screenshot(&source, frame)
                    .map_err(|error| failed("cannot save the annotated screenshot", error))?;
                Ok(CaptureResult::Finished { recording_id, screenshot_number: Some(number) })
            }
        }
    }

    pub(super) fn pending_agent_screenshot(&self) -> bool {
        matches!(self.agent_capture.as_ref().map(|active| &active.target), Some(Target::Screenshot { .. }))
    }

    pub(super) fn sync_agent_capture(&mut self) {
        let stale = match self.agent_capture.as_ref().map(|active| &active.target) {
            Some(Target::Screenshot { .. }) => self.session.state().phase != Phase::Idle,
            Some(Target::Video { recording }) => self.session.active_id() != Some(*recording),
            None => false,
        };
        if stale {
            self.agent_capture = None;
        }
    }
}

fn authorize_start(config: &Config, confirm: impl FnOnce() -> Answer) -> Result<(), Decision> {
    if config.unattended_annotated_capture() {
        return Ok(());
    }
    match confirm() {
        Answer::Yes => Ok(()),
        Answer::No => Err(Decision::Declined),
        Answer::TimedOut => Err(Decision::TimedOut),
    }
}

fn no_session() -> Decision {
    Decision::Failed("no active annotated capture matches that session".into())
}

fn failed(message: &str, error: impl std::fmt::Display) -> Decision {
    log(&format!("{message}: {error}"));
    Decision::Failed(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unattended_capture_does_not_open_confirmation() {
        let config = Config::parse("[mcp]\nunattended_annotated_capture = true\n").unwrap();
        assert_eq!(authorize_start(&config, || panic!("must not open confirmation")), Ok(()));
    }

    #[test]
    fn absent_or_disabled_switch_still_requires_confirmation() {
        for config in [Config::default(), Config::parse("[mcp]\nunattended_annotated_capture = false\n").unwrap()] {
            assert_eq!(authorize_start(&config, || Answer::Yes), Ok(()));
            assert_eq!(authorize_start(&config, || Answer::No), Err(Decision::Declined));
            assert_eq!(authorize_start(&config, || Answer::TimedOut), Err(Decision::TimedOut));
        }
    }
}
