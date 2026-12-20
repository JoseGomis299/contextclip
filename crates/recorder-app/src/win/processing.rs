//! A non-activating status overlay for the recorder's post-stop processing.

use std::time::{Duration, Instant};

use recorder_transcribe::TranscriptionStep;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DC_BRUSH, DEFAULT_GUI_FONT, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DrawTextW,
    EndPaint, FillRect, GetStockObject, HBRUSH, InvalidateRect, PAINTSTRUCT, SelectObject,
    SetBkMode, SetDCBrushColor, SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, PCWSTR, Result, w};

use recorder_library::RecordingId;

use crate::session::{ProcessingStage, ProcessingUpdate};
use crate::theme;

use super::{instance, log, wide};

const RESULT_DISPLAY: Duration = Duration::from_secs(5);
// STATIC control styles SS_CENTER and SS_CENTERIMAGE (WinUser.h).
const CENTERED_STATIC: WINDOW_STYLE = WINDOW_STYLE(0x0001 | 0x0200);

/// One processing track of a recording: `Active` while it runs, `Done` with
/// its outcome label once it ended.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Track {
    Idle,
    Active(ProcessingStage),
    Done(&'static str),
}

/// A recording whose transcription or key-frame extraction still runs.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Pending {
    id: RecordingId,
    transcription: Track,
    keyframes: Track,
}

impl Pending {
    fn running(&self) -> bool {
        matches!(self.transcription, Track::Active(_)) || matches!(self.keyframes, Track::Active(_))
    }

    /// Media is already saved; these labels describe only optional work.
    fn label(&self) -> String {
        let transcription = match &self.transcription {
            Track::Active(stage) => active_label(stage),
            _ => "",
        };
        let keyframes = if matches!(self.keyframes, Track::Active(_)) {
            " Finding key frames."
        } else {
            ""
        };
        format!("Recording saved.{transcription}{keyframes}")
    }

    /// Both optional outcomes once neither runs.
    fn result(&self) -> String {
        let transcription = match self.transcription {
            Track::Done(label) => label,
            _ => "",
        };
        let keyframes = match self.keyframes {
            Track::Done(label) => label,
            _ => "",
        };
        format!("Recording saved.{transcription}{keyframes}")
    }
}

#[derive(Default)]
pub(super) struct ProcessingOverlay {
    pending: Vec<Pending>,
    result: Option<(Instant, String)>,
    window: Option<StatusWindow>,
    shown: Option<String>,
}

impl ProcessingOverlay {
    pub(super) fn update(&mut self, update: ProcessingUpdate, now: Instant) {
        // Finalization failure cannot have any optional tracks.
        if update.stage == ProcessingStage::FinalizeFailed {
            self.result = Some((now + RESULT_DISPLAY, "Recording not saved.".into()));
            return;
        }
        let mut item = match self.pending.iter().position(|item| item.id == update.id) {
            Some(index) => self.pending.remove(index),
            None => Pending { id: update.id, transcription: Track::Idle, keyframes: Track::Idle },
        };
        let track = match update.stage {
            ProcessingStage::ExtractingKeyframes
            | ProcessingStage::KeyframesReady { .. }
            | ProcessingStage::KeyframesFailed(_) => &mut item.keyframes,
            _ => &mut item.transcription,
        };
        *track = match terminal_label(&update.stage) {
            Some(label) => Track::Done(label),
            None => Track::Active(update.stage),
        };
        if item.running() {
            self.pending.push(item);
        } else {
            self.result = Some((now + RESULT_DISPLAY, item.result()));
        }
    }

    pub(super) fn last_result(&self) -> Option<&str> {
        self.result.as_ref().map(|(_, message)| message.as_str())
    }

    fn label(&self, now: Instant) -> Option<String> {
        self.pending.last().map(Pending::label).or_else(|| {
            self.result.as_ref().filter(|(expiry, _)| now < *expiry).map(|(_, message)| message.clone())
        })
    }

    pub(super) fn sync(&mut self, owner: HWND, now: Instant) {
        let next = self.label(now);
        if next == self.shown {
            return;
        }
        self.shown = next;
        let Some(message) = self.shown.as_deref() else {
            self.window = None;
            return;
        };
        let shown = match &self.window {
            Some(window) => window.set_text(message),
            None => StatusWindow::open(owner, message).map(|window| self.window = Some(window)),
        };
        if let Err(error) = shown {
            log(&format!("Cannot show recording processing status: {error}"));
        }
    }
}

fn terminal_label(stage: &ProcessingStage) -> Option<&'static str> {
    match stage {
        ProcessingStage::Completed { has_segments: true } => Some(" Transcript ready."),
        ProcessingStage::Completed { has_segments: false } => Some(" No transcript text found."),
        ProcessingStage::SkippedNoAudio => Some(" No audio to transcribe."),
        ProcessingStage::TranscriptOff => Some(" Transcript off."),
        ProcessingStage::Unavailable(_) => Some(" Transcript not saved: Whisper unavailable."),
        ProcessingStage::Failed(_) => Some(" Transcript not saved."),
        ProcessingStage::KeyframesReady { .. } => Some(" Key frames ready."),
        ProcessingStage::KeyframesFailed(_) => Some(" Key frames not saved."),
        _ => None,
    }
}

fn active_label(stage: &ProcessingStage) -> &'static str {
    match stage {
        ProcessingStage::Finalized => "",
        ProcessingStage::Transcribing { step, .. } => match step {
            TranscriptionStep::CheckingInstallation => " Checking Whisper.",
            TranscriptionStep::NormalizingAudio => " Preparing audio.",
            TranscriptionStep::RunningWhisper => " Transcribing with Whisper.",
            TranscriptionStep::ReadingOutput => " Reading transcript.",
        },
        ProcessingStage::SavingTranscript => " Saving transcript.",
        _ => unreachable!("terminal stages are not queued"),
    }
}

struct StatusWindow(HWND);

impl StatusWindow {
    fn open(owner: HWND, message: &str) -> Result<Self> {
        let mut work = RECT::default();
        let title = wide(message);
        // SAFETY: the work area is an out parameter; the OS copies the title
        // and owns the built-in STATIC class and the stock UI font.
        unsafe {
            SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(std::ptr::from_mut(&mut work).cast()), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))?;
            let width = 640.min(work.right - work.left);
            let height = 42.min(work.bottom - work.top);
            let window = Self(CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                w!("STATIC"), PCWSTR(title.as_ptr()),
                WS_POPUP | WS_BORDER | CENTERED_STATIC,
                work.left + (work.right - work.left - width) / 2,
                (work.bottom - height - 20).max(work.top), width, height,
                Some(owner), None, Some(instance()), None,
            )?);
            SetWindowDisplayAffinity(window.0, WDA_EXCLUDEFROMCAPTURE)?;
            if !SetWindowSubclass(window.0, Some(paint_status), 1, 0).as_bool() {
                return Err(Error::from_win32());
            }
            let _ = ShowWindow(window.0, SW_SHOWNOACTIVATE);
            Ok(window)
        }
    }

    fn set_text(&self, message: &str) -> Result<()> {
        let title = wide(message);
        // SAFETY: this is our window; SetWindowText copies the text synchronously.
        unsafe {
            SetWindowTextW(self.0, PCWSTR(title.as_ptr()))?;
            let _ = InvalidateRect(Some(self.0), None, false);
        }
        Ok(())
    }
}

// Keep the native STATIC's text, window styles and accessibility; only its
// client paint is ours. Default text storage avoids STATIC painting in WM_SETTEXT.
unsafe extern "system" fn paint_status(
    hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _: usize, _: usize,
) -> LRESULT {
    // SAFETY: the subclass runs on the window thread; paint and text buffers
    // are valid for their synchronous Win32 calls.
    unsafe {
        match msg {
            WM_SETTEXT => DefWindowProcW(hwnd, msg, wparam, lparam),
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                let mut rect = RECT::default();
                if !dc.is_invalid() && GetClientRect(hwnd, &mut rect).is_ok() {
                    let _ = SetDCBrushColor(dc, theme::colorref(theme::SHELL));
                    FillRect(dc, &rect, HBRUSH(GetStockObject(DC_BRUSH).0));
                    let mut text = vec![0; GetWindowTextLengthW(hwnd).max(0) as usize + 1];
                    let len = GetWindowTextW(hwnd, &mut text) as usize;
                    let previous_font = SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
                    let _ = SetBkMode(dc, TRANSPARENT);
                    let _ = SetTextColor(dc, theme::colorref(theme::TEXT));
                    DrawTextW(dc, &mut text[..len], &mut rect, DT_CENTER | DT_SINGLELINE | DT_VCENTER);
                    SelectObject(dc, previous_font);
                }
                let _ = EndPaint(hwnd, &paint);
                LRESULT(0)
            }
            _ => DefSubclassProc(hwnd, msg, wparam, lparam),
        }
    }
}

impl Drop for StatusWindow {
    fn drop(&mut self) {
        // SAFETY: the overlay is created and destroyed on the UI thread.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use recorder_library::AudioSource;

    #[test]
    fn an_overlapping_terminal_update_does_not_discard_pending_work() {
        let now = Instant::now();
        let first = "00000000000000000000000000000001".parse().unwrap();
        let second = "00000000000000000000000000000002".parse().unwrap();
        let mut overlay = ProcessingOverlay::default();
        overlay.update(ProcessingUpdate { id: first, stage: ProcessingStage::Finalized }, now);
        overlay.update(ProcessingUpdate {
            id: second,
            stage: ProcessingStage::Transcribing {
                source: AudioSource::System, step: TranscriptionStep::RunningWhisper,
            },
        }, now);
        overlay.update(ProcessingUpdate { id: first, stage: ProcessingStage::Completed { has_segments: false } }, now);
        assert_eq!(overlay.pending.len(), 1);
        assert_eq!(overlay.pending[0].id, second);
        assert_eq!(overlay.last_result(), Some("Recording saved. No transcript text found."));
        assert_eq!(overlay.label(now).as_deref(), Some("Recording saved. Transcribing with Whisper."));
        assert_eq!(ProcessingOverlay::default().label(now), None);
    }

    #[test]
    fn key_frames_show_alongside_transcription_and_finish_the_recording_last() {
        let now = Instant::now();
        let id = "00000000000000000000000000000004".parse().unwrap();
        let mut overlay = ProcessingOverlay::default();
        let mut update = |stage| overlay.update(ProcessingUpdate { id, stage }, now);
        update(ProcessingStage::Finalized);
        update(ProcessingStage::ExtractingKeyframes);
        update(ProcessingStage::Transcribing {
            source: AudioSource::Microphone, step: TranscriptionStep::RunningWhisper,
        });
        assert_eq!(
            overlay.label(now).as_deref(),
            Some("Recording saved. Transcribing with Whisper. Finding key frames."),
        );
        overlay.update(ProcessingUpdate { id, stage: ProcessingStage::Completed { has_segments: true } }, now);
        assert_eq!(overlay.last_result(), None, "not done while key frames run");
        assert_eq!(overlay.label(now).as_deref(), Some("Recording saved. Finding key frames."));
        overlay.update(ProcessingUpdate { id, stage: ProcessingStage::KeyframesFailed("x".into()) }, now);
        assert!(overlay.pending.is_empty());
        assert_eq!(
            overlay.label(now).as_deref(),
            Some("Recording saved. Transcript ready. Key frames not saved."),
        );

        // Key frames finishing first leave transcription on its own.
        let mut overlay = ProcessingOverlay::default();
        for stage in [ProcessingStage::Finalized, ProcessingStage::ExtractingKeyframes,
            ProcessingStage::KeyframesReady { count: 3, pages: 1 }] {
            overlay.update(ProcessingUpdate { id, stage }, now);
        }
        assert_eq!(overlay.label(now).as_deref(), Some("Recording saved."));
        overlay.update(ProcessingUpdate { id, stage: ProcessingStage::SkippedNoAudio }, now);
        assert_eq!(overlay.label(now).as_deref(), Some("Recording saved. No audio to transcribe. Key frames ready."));
    }

    #[test]
    fn transcript_off_is_a_terminal_outcome_not_pending_work() {
        let now = Instant::now();
        let id = "00000000000000000000000000000003".parse().unwrap();
        let mut overlay = ProcessingOverlay::default();
        overlay.update(ProcessingUpdate { id, stage: ProcessingStage::Finalized }, now);
        overlay.update(ProcessingUpdate { id, stage: ProcessingStage::TranscriptOff }, now);
        assert!(overlay.pending.is_empty());
        assert_eq!(overlay.last_result(), Some("Recording saved. Transcript off."));
        assert_eq!(overlay.label(now).as_deref(), Some("Recording saved. Transcript off."));
    }

    #[test]
    fn expired_popup_keeps_the_last_result() {
        let now = Instant::now();
        let id = "00000000000000000000000000000005".parse().unwrap();
        let mut overlay = ProcessingOverlay::default();
        assert_eq!(overlay.last_result(), None);
        overlay.update(ProcessingUpdate { id, stage: ProcessingStage::FinalizeFailed }, now);
        assert_eq!(overlay.label(now).as_deref(), Some("Recording not saved."));
        let expired = now + RESULT_DISPLAY;
        assert_eq!(overlay.label(expired), None);
        assert_eq!(overlay.last_result(), Some("Recording not saved."));
        // A later result replaces it; this is not a history.
        let next = "00000000000000000000000000000006".parse().unwrap();
        overlay.update(ProcessingUpdate { id: next, stage: ProcessingStage::Finalized }, expired);
        overlay.update(ProcessingUpdate { id: next, stage: ProcessingStage::Failed("test".into()) }, expired);
        assert_eq!(overlay.last_result(), Some("Recording saved. Transcript not saved."));
    }

    #[test]
    #[ignore = "opens a real Win32 status window without recording"]
    fn desktop_status_is_visible_updated_and_excluded_from_capture() {
        let window = StatusWindow::open(HWND::default(), "Processing recording — preparing audio").unwrap();
        window.set_text("Processing recording — saving transcript").unwrap();
        let mut label = [0; 128];
        let mut affinity = 0;
        // SAFETY: this test owns a live window; buffers are valid out parameters.
        unsafe {
            assert!(IsWindowVisible(window.0).as_bool());
            GetWindowDisplayAffinity(window.0, &mut affinity).unwrap();
            assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0);
            let len = GetWindowTextW(window.0, &mut label) as usize;
            assert_eq!(String::from_utf16_lossy(&label[..len]), "Processing recording — saving transcript");
        }
    }
}
