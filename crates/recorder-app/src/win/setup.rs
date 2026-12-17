//! Native capture picker for the control pipe's setup mode.

mod preview;

use std::cell::{Cell, RefCell};
use std::time::Instant;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::Controls::{BST_CHECKED, BST_UNCHECKED, DRAWITEMSTRUCT};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use recorder_audio::CaptureSource;

use crate::control::{Decision, shown};
use crate::remote_setup::{SetupAnswer, SetupChecks, SetupOptions, VideoQuality};
use crate::sources::{AudioSettings, Source, SourceKind, audio_plan};

use super::{instance, wide};

const SOURCE: i32 = 100;
const MIC: i32 = 101;
const APP_AUDIO: i32 = 102;
const SYSTEM_AUDIO: i32 = 103;
const CAMERA: i32 = 104;
const LIVE: i32 = 105;
const QUALITY: i32 = 106;
const PREVIEW: i32 = 107;
const SAVE_TRANSCRIPT: i32 = 108;
const SS_OWNERDRAW: u32 = 0x000D;
const QUALITIES: [(PCWSTR, VideoQuality); 3] = [
    (w!("Original"), VideoQuality::Original),
    (w!("1080p"), VideoQuality::P1080),
    (w!("720p"), VideoQuality::P720),
];
const TIMEOUT: isize = 3;
const TIMER: usize = 1;

struct Dialog<'a> {
    /// The control-pipe client that opened setup, shown in the title.
    client: &'a str,
    sources: &'a [Source],
    initial: Option<usize>,
    checks: SetupChecks,
    /// Each video option's own check while a choice disables it, so switching
    /// display / window / audio-only never drops the defaults or the user's ticks.
    remembered: Cell<SetupChecks>,
    deadline: Instant,
    choice: Cell<Option<SetupAnswer>>,
    preview: RefCell<Option<preview::Preview>>,
    picker_excluded: Cell<bool>,
}

pub(super) fn ask(
    owner: HWND, client: &str, sources: &[Source], initial: Option<usize>, checks: SetupChecks, deadline: Instant,
) -> Result<SetupAnswer, Decision> {
    // Win32's standard dialog template starts on a DWORD boundary; its
    // variable-length menu, class, caption and font follow the packed header.
    #[repr(C, align(4))]
    struct Template {
        dialog: DLGTEMPLATE,
        menu: u16,
        class: u16,
        caption: u16,
        point_size: u16,
        font: [u16; 9],
    }
    let template = Template {
        dialog: DLGTEMPLATE {
            style: WS_POPUP.0 | WS_CAPTION.0 | WS_SYSMENU.0 | (DS_SETFONT | DS_MODALFRAME | DS_CENTER) as u32,
            dwExtendedStyle: WS_EX_TOPMOST.0,
            cdit: 0,
            x: 0,
            y: 0,
            cx: 404,
            cy: 272,
        },
        menu: 0,
        class: 0,
        caption: 0,
        point_size: 9,
        font: [83, 101, 103, 111, 101, 32, 85, 73, 0], // Segoe UI
    };
    let dialog = Dialog {
        client, sources, initial, checks, remembered: Cell::new(checks), deadline, choice: Cell::new(None),
        preview: RefCell::new(None), picker_excluded: Cell::new(false),
    };
    // SAFETY: the aligned template and dialog state stay alive throughout this
    // modal call; it owns and destroys the dialog window and all children.
    let result = unsafe {
        DialogBoxIndirectParamW(
            Some(instance()), &template.dialog, Some(owner), Some(dialog_proc), LPARAM(&dialog as *const _ as isize),
        )
    };
    match result {
        TIMEOUT => Err(Decision::TimedOut),
        result if result == IDCANCEL.0 as isize => Err(Decision::Declined),
        result if result == IDOK.0 as isize => dialog.choice.take().ok_or_else(setup_failed),
        _ => Err(setup_failed()),
    }
}

/// Every exit (Start, Cancel, close, timeout, failure) revokes preview admission
/// before ending the dialog, so no capture starts or pixels return afterwards.
fn end(hwnd: HWND, dialog: &Dialog<'_>, result: isize) {
    // No preview borrow is held across message dispatch, so this borrow succeeds.
    if let Ok(preview) = dialog.preview.try_borrow()
        && let Some(preview) = preview.as_ref()
    {
        preview.revoke();
    }
    // SAFETY: `hwnd` is this modal dialog.
    let _ = unsafe { EndDialog(hwnd, result) };
}

fn setup_failed() -> Decision {
    Decision::Failed("cannot open capture setup".into())
}

unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> isize {
    // SAFETY: only this procedure stores the modal state's pointer in the
    // dialog's user data. The pointer is valid until DialogBox returns.
    unsafe {
        if msg == WM_INITDIALOG {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, lparam.0);
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Dialog<'_>;
        let Some(dialog) = state.as_ref() else { return 0 };
        match msg {
            WM_INITDIALOG => {
                if Instant::now() >= dialog.deadline {
                    end(hwnd, dialog, TIMEOUT);
                } else if initialize(hwnd, dialog).is_err() || SetTimer(Some(hwnd), TIMER, preview::TICK_MS, None) == 0 {
                    end(hwnd, dialog, -1);
                } else if Instant::now() >= dialog.deadline {
                    end(hwnd, dialog, TIMEOUT);
                } else {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    // Never feed the picker back into its display preview.
                    // If exclusion fails, window previews remain available.
                    dialog.picker_excluded.set(SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok());
                    select_preview(hwnd, dialog);
                    let _ = SetForegroundWindow(hwnd);
                    if let Ok(cancel) = GetDlgItem(Some(hwnd), IDCANCEL.0) {
                        let _ = SetFocus(Some(cancel));
                    }
                }
                0 // We set focus, with Cancel as the default button.
            }
            WM_COMMAND => {
                match i32::from(wparam.0 as u16) {
                    id if id == IDOK.0 => {
                        if Instant::now() >= dialog.deadline {
                            end(hwnd, dialog, TIMEOUT);
                        } else if let Some((index, source)) = selection(hwnd, dialog.sources) {
                            let checked = |id| item_message(hwnd, id, BM_GETCHECK, 0).0 == BST_CHECKED.0 as isize;
                            let options = (!source.is_audio_only()).then(|| SetupOptions {
                                audio: AudioSettings {
                                    microphone: checked(MIC),
                                    application: matches!(source.kind, SourceKind::Window { .. }) && checked(APP_AUDIO),
                                    system: matches!(source.kind, SourceKind::Monitor { .. }) && checked(SYSTEM_AUDIO),
                                },
                                camera: checked(CAMERA),
                                quality: QUALITIES.get(item_message(hwnd, QUALITY, CB_GETCURSEL, 0).0 as usize)
                                    .map_or(VideoQuality::Original, |(_, quality)| *quality),
                            });
                            dialog.choice.set(Some(SetupAnswer {
                                index, video: options, live_transcription: checked(LIVE),
                                save_transcript: checked(SAVE_TRANSCRIPT),
                            }));
                            end(hwnd, dialog, IDOK.0 as isize);
                        }
                    }
                    id if id == IDCANCEL.0 => {
                        end(hwnd, dialog, IDCANCEL.0 as isize);
                    }
                    SOURCE if (wparam.0 >> 16) as u32 == LBN_SELCHANGE => {
                        sync_options(hwnd, dialog);
                        select_preview(hwnd, dialog);
                    }
                    _ => return 0,
                }
                1
            }
            WM_CLOSE => {
                end(hwnd, dialog, IDCANCEL.0 as isize);
                1
            }
            WM_TIMER if wparam.0 == TIMER => {
                if Instant::now() >= dialog.deadline {
                    end(hwnd, dialog, TIMEOUT);
                } else {
                    let label = dialog.preview.borrow_mut().as_mut().and_then(preview::Preview::tick);
                    if let Some(label) = label {
                        set_preview_text(hwnd, label);
                    }
                }
                1
            }
            WM_DRAWITEM if wparam.0 == PREVIEW as usize => {
                if let Ok(preview) = dialog.preview.try_borrow()
                    && let Some(preview) = preview.as_ref()
                    && let Some(item) = (lparam.0 as *const DRAWITEMSTRUCT).as_ref()
                {
                    preview.draw(item);
                    return 1;
                }
                0
            }
            WM_DESTROY => {
                // Backstop: revoke and disconnect the worker without joining it.
                dialog.preview.take();
                0
            }
            _ => 0,
        }
    }
}

fn initialize(hwnd: HWND, dialog: &Dialog<'_>) -> windows::core::Result<()> {
    // SAFETY: live dialog; Win32 copies title and control labels on creation.
    unsafe {
        let title = wide(&format!("Video Prompting — Capture setup (requested by {})", shown(dialog.client, false)));
        SetWindowTextW(hwnd, PCWSTR(title.as_ptr()))?;
        let control = |class, text, id, style: WINDOW_STYLE, [x, y, width, height]: [i32; 4]| {
            let mut r = RECT { left: x, top: y, right: x + width, bottom: y + height };
            MapDialogRect(hwnd, &mut r)?;
            let child = CreateWindowExW(WINDOW_EX_STYLE(0), class, text, WS_CHILD | WS_VISIBLE | style,
                r.left, r.top, r.right - r.left, r.bottom - r.top, Some(hwnd), Some(HMENU(id as usize as _)), Some(instance()), None)?;
            let font = SendMessageW(hwnd, WM_GETFONT, None, None);
            SendMessageW(child, WM_SETFONT, Some(WPARAM(font.0 as usize)), None);
            Ok::<_, windows::core::Error>(child)
        };
        control(w!("STATIC"), w!("Choose a display, window, or audio-only mode:"), 0, WINDOW_STYLE(0), [8, 8, 284, 10])?;
        let list = control(w!("LISTBOX"), w!(""), SOURCE,
            WS_BORDER | WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE((LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32), [8, 20, 210, 122])?;
        control(w!("STATIC"), w!("Live preview (local only)"), 0, WINDOW_STYLE(0), [224, 8, 172, 10])?;
        control(w!("STATIC"), w!(""), PREVIEW, WS_BORDER | WINDOW_STYLE(SS_OWNERDRAW), [224, 20, 172, 122])?;
        for source in dialog.sources {
            let prefix = match source.kind {
                SourceKind::Window { .. } => "Window: ",
                SourceKind::Monitor { .. } => "Display: ",
                SourceKind::AudioOnly { .. } => "",
            };
            let label = wide(&format!("{prefix}{}", shown(&source.label(), false)));
            if SendMessageW(list, LB_ADDSTRING, None, Some(LPARAM(label.as_ptr() as isize))).0 < 0 {
                return Err(windows::core::Error::from_win32());
            }
        }
        if let Some(initial) = dialog.initial {
            SendMessageW(list, LB_SETCURSEL, Some(WPARAM(initial)), None);
        }
        control(w!("STATIC"), w!("Video &quality:"), 0, WINDOW_STYLE(0), [8, 149, 62, 12])?;
        let quality = control(w!("COMBOBOX"), w!(""), QUALITY,
            WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(CBS_DROPDOWNLIST as u32), [74, 146, 80, 72])?;
        for (label, _) in QUALITIES {
            if SendMessageW(quality, CB_ADDSTRING, None, Some(LPARAM(label.as_ptr() as isize))).0 < 0 {
                return Err(windows::core::Error::from_win32());
            }
        }
        item_message(hwnd, QUALITY, CB_SETCURSEL, 0);
        for (id, label, y, checked) in [
            (MIC, w!("&Microphone (voice)"), 166, dialog.checks.microphone),
            (APP_AUDIO, w!("&Application audio (selected window only)"), 179, dialog.checks.application),
            (SYSTEM_AUDIO, w!("&System audio (everything playing)"), 192, dialog.checks.system),
            (CAMERA, w!("&Camera overlay"), 205, dialog.checks.camera),
        ] {
            let checkbox = control(w!("BUTTON"), label, id, WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32), [8, y, 284, 12])?;
            if checked {
                SendMessageW(checkbox, BM_SETCHECK, Some(WPARAM(BST_CHECKED.0 as usize)), None);
            }
        }
        // Available for every choice; defaults to checked when no prior choice was saved.
        let live = control(w!("BUTTON"), w!("&Live transcription (local Whisper)"), LIVE,
            WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32), [8, 218, 284, 12])?;
        if dialog.checks.live_transcription {
            SendMessageW(live, BM_SETCHECK, Some(WPARAM(BST_CHECKED.0 as usize)), None);
        }
        // Also every choice: unchecked runs no final Whisper pass and writes no
        // transcript.json; audio is still saved and live captions are never saved.
        let save = control(w!("BUTTON"), w!("Sa&ve transcript after recording (local Whisper)"), SAVE_TRANSCRIPT,
            WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32), [8, 231, 284, 12])?;
        if dialog.checks.save_transcript {
            SendMessageW(save, BM_SETCHECK, Some(WPARAM(BST_CHECKED.0 as usize)), None);
        }
        control(w!("BUTTON"), w!("S&tart"), IDOK.0, WS_TABSTOP, [284, 248, 52, 16])?;
        control(w!("BUTTON"), w!("Cancel"), IDCANCEL.0, WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32), [344, 248, 52, 16])?;
        SendMessageW(hwnd, DM_SETDEFID, Some(WPARAM(IDCANCEL.0 as usize)), None);
        sync_options(hwnd, dialog);
        dialog.preview.replace(Some(preview::Preview::new(dialog.deadline)));
    }
    Ok(())
}

fn select_preview(hwnd: HWND, dialog: &Dialog<'_>) {
    let source = selection(hwnd, dialog.sources).map(|(_, source)| source);
    let label = dialog.preview.borrow_mut().as_mut().map(|preview| preview.select(source, dialog.picker_excluded.get()));
    if let Some(label) = label {
        set_preview_text(hwnd, label);
    }
}

fn set_preview_text(hwnd: HWND, label: PCWSTR) {
    // SAFETY: updates only our preview static; labels are null-terminated literals.
    unsafe {
        if let Ok(pane) = GetDlgItem(Some(hwnd), PREVIEW) {
            let _ = SetWindowTextW(pane, label);
            let _ = InvalidateRect(Some(pane), None, false);
        }
    }
}

fn item_message(hwnd: HWND, id: i32, msg: u32, value: usize) -> LRESULT {
    // SAFETY: synchronous numeric messages to this dialog's child controls.
    unsafe { GetDlgItem(Some(hwnd), id).map_or(LRESULT(-1), |item| SendMessageW(item, msg, Some(WPARAM(value)), None)) }
}

fn selection(hwnd: HWND, sources: &[Source]) -> Option<(usize, &Source)> {
    let index = item_message(hwnd, SOURCE, LB_GETCURSEL, 0).0 as usize;
    sources.get(index).map(|source| (index, source))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::sources::AudioOnlyMode;

    use super::*;

    #[test]
    #[ignore = "opens the native picker with synthetic targets without starting capture"]
    fn native_setup_preview_is_checked_for_video_and_each_audio_only_choice() {
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use crate::sources::ScreenRect;

        thread_local! {
            static QUALITY_UI: Cell<Option<(bool, isize, bool, bool)>> = const { Cell::new(None) };
            static PREVIEW_TEXT: RefCell<String> = const { RefCell::new(String::new()) };
        }

        unsafe extern "system" fn choose(hwnd: HWND, opt_out: LPARAM) -> windows::core::BOOL {
            unsafe {
                let Ok(list) = GetDlgItem(Some(hwnd), SOURCE) else { return true.into() };
                for id in [LIVE, SAVE_TRANSCRIPT] {
                    if opt_out.0 != 0
                        && let Ok(check) = GetDlgItem(Some(hwnd), id)
                        && IsWindowEnabled(check).as_bool()
                    {
                        SendMessageW(check, BM_CLICK, None, None);
                    }
                }
                if let Ok(quality) = GetDlgItem(Some(hwnd), QUALITY) {
                    let enabled = IsWindowEnabled(quality).as_bool();
                    let initial = item_message(hwnd, QUALITY, CB_GETCURSEL, 0).0;
                    let labels_ok = item_message(hwnd, QUALITY, CB_GETCOUNT, 0).0 == 3
                        && ["Original", "1080p", "720p"].into_iter().enumerate().all(|(index, expected)| {
                            let mut text = [0; 16];
                            if !(0..16).contains(&item_message(hwnd, QUALITY, CB_GETLBTEXTLEN, index).0) {
                                return false;
                            }
                            let len = SendMessageW(quality, CB_GETLBTEXT, Some(WPARAM(index)), Some(LPARAM(text.as_mut_ptr() as isize))).0;
                            len >= 0 && String::from_utf16_lossy(&text[..len as usize]) == expected
                        });
                    if enabled {
                        item_message(hwnd, QUALITY, CB_SETCURSEL, if opt_out.0 != 0 { 2 } else { 1 });
                    }
                    // The native tab order includes quality for video and skips it for audio-only.
                    let next = GetDlgItem(Some(hwnd), if enabled { QUALITY } else { LIVE }).ok();
                    // Save transcript follows Live, then Start and Cancel.
                    let after = |id: i32| GetDlgItem(Some(hwnd), id).ok()
                        .and_then(|item| GetNextDlgTabItem(hwnd, Some(item), false).ok());
                    let tab_ok = next.is_some() && GetNextDlgTabItem(hwnd, Some(list), false).ok() == next
                        && after(LIVE) == GetDlgItem(Some(hwnd), SAVE_TRANSCRIPT).ok()
                        && after(SAVE_TRANSCRIPT) == GetDlgItem(Some(hwnd), IDOK.0).ok()
                        && after(IDOK.0) == GetDlgItem(Some(hwnd), IDCANCEL.0).ok();
                    QUALITY_UI.set(Some((enabled, initial, labels_ok, tab_ok)));
                }
                if let Ok(pane) = GetDlgItem(Some(hwnd), PREVIEW) {
                    let mut text = [0; 96];
                    let len = GetWindowTextW(pane, &mut text) as usize;
                    PREVIEW_TEXT.replace(String::from_utf16_lossy(&text[..len]));
                }
                let _ = PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(IDOK.0 as usize), LPARAM(0));
                false.into()
            }
        }

        thread_local! { static OPT_OUT: Cell<bool> = const { Cell::new(false) }; }
        unsafe extern "system" fn start(_hwnd: HWND, _msg: u32, timer: usize, _time: u32) {
            unsafe {
                let _ = EnumThreadWindows(GetCurrentThreadId(), Some(choose), LPARAM(usize::from(OPT_OUT.get()) as isize));
                let _ = KillTimer(None, timer);
            }
        }

        let video = Source {
            handle: 0,
            name: "Synthetic display".into(),
            kind: SourceKind::Monitor { primary: true },
            bounds: ScreenRect { x: 0, y: 0, width: 100, height: 100 },
        };
        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                // SAFETY: this test owns the synthetic source window.
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }
        // SAFETY: create a synthetic minimized window on this test thread.
        let minimized = TestWindow(unsafe {
            CreateWindowExW(WS_EX_TOOLWINDOW, w!("STATIC"), w!("Synthetic minimized window"),
                WS_POPUP | WS_MINIMIZE, 0, 0, 100, 100, None, None, Some(instance()), None).unwrap()
        });
        assert!(unsafe { IsIconic(minimized.0) }.as_bool());
        let synthetic_window = Source {
            handle: minimized.0.0 as isize, name: "Synthetic minimized window".into(),
            kind: SourceKind::Window { process_id: std::process::id(), process_name: None }, bounds: video.bounds,
        };
        let sources: Vec<_> = [video, synthetic_window].into_iter()
            .chain(AudioOnlyMode::ALL.map(Source::audio_only))
            .collect();
        // Reopening after opting out restores the defaults. No valid live pixels
        // are requested: the monitor is synthetic and the real test HWND is minimized.
        for (index, opt_out) in [(0, true), (0, false), (1, false), (2, false), (3, true), (3, false), (4, false)] {
            OPT_OUT.set(opt_out);
            QUALITY_UI.set(None);
            PREVIEW_TEXT.take();
            // Allow two preview ticks only for the minimized-window fallback.
            // SAFETY: this test runs a UI timer on this test thread only.
            let timer = unsafe { SetTimer(None, 0, if index == 1 { 3 * preview::TICK_MS } else { 100 }, Some(start)) };
            assert_ne!(timer, 0);
            let result = ask(
                HWND::default(), "test", &sources, Some(index), SetupChecks::default(), Instant::now() + Duration::from_secs(2),
            );
            let _ = unsafe { KillTimer(None, timer) };
            let selected = result.unwrap();
            assert_eq!(selected.index, index);
            assert_eq!(QUALITY_UI.take(), Some((index < 2, 0, true, true)));
            assert_eq!(
                selected.video.map(|video| video.quality),
                (index < 2).then_some(if opt_out { VideoQuality::P720 } else { VideoQuality::P1080 }),
            );
            assert_eq!(PREVIEW_TEXT.take(), match index {
                0 => "Preview unavailable",
                1 => "Preview unavailable: window is minimized",
                _ => "No preview for audio-only recording",
            });
            assert_eq!(selected.live_transcription, !opt_out, "source {index}");
            assert_eq!(selected.save_transcript, !opt_out, "source {index}");
            // First-run defaults: every applicable option but the camera is checked.
            assert_eq!(selected.video.map(|video| (video.audio, video.camera)), match index {
                0 => Some((AudioSettings { microphone: true, application: false, system: true }, false)),
                1 => Some((AudioSettings { microphone: true, application: true, system: false }, false)),
                _ => None,
            }, "source {index}");
        }
    }

    #[test]
    #[ignore = "shows the real Win32 capture setup dialog for about two seconds"]
    fn capture_setup_dialog_times_out_without_capture() {
        let source = Source::audio_only(AudioOnlyMode::MicrophoneAndSystem);
        let timeout = Duration::from_secs(2);
        let started = Instant::now();
        let result = ask(HWND::default(), "test", &[source], Some(0), SetupChecks::default(), started + timeout);
        assert_eq!(result.err(), Some(Decision::TimedOut));
        let elapsed = started.elapsed();
        assert!(elapsed >= timeout && elapsed < Duration::from_secs(10), "{elapsed:?}");
    }
}

fn sync_options(hwnd: HWND, dialog: &Dialog<'_>) {
    let selected = selection(hwnd, dialog.sources).map(|(_, source)| source);
    let kind = selected.map(|source| &source.kind);
    let video = matches!(kind, Some(SourceKind::Monitor { .. } | SourceKind::Window { .. }));
    // The existing plan ignores configurable settings for fixed audio-only modes.
    let fixed = selected.filter(|source| source.is_audio_only())
        .map_or_else(Vec::new, |source| audio_plan(source, &AudioSettings::default()));
    for (id, enabled, fixed_on) in [
        (IDOK.0, kind.is_some(), false),
        (MIC, video, fixed.contains(&CaptureSource::Microphone)),
        (APP_AUDIO, matches!(kind, Some(SourceKind::Window { .. })), false),
        (SYSTEM_AUDIO, matches!(kind, Some(SourceKind::Monitor { .. })), fixed.contains(&CaptureSource::SystemMix)),
        (CAMERA, video, false),
        (QUALITY, video, false),
    ] {
        // SAFETY: only acts on existing child controls of this dialog.
        unsafe {
            if let Ok(item) = GetDlgItem(Some(hwnd), id) {
                if let Some(remembered) = remembered_check(id) {
                    let was_enabled = IsWindowEnabled(item).as_bool();
                    let mut checks = dialog.remembered.get();
                    let check = if enabled && !was_enabled {
                        // Back to the user's own check (or the default), never a fixed
                        // audio-only checkmark: that must not opt in to a video recording.
                        Some(*remembered(&mut checks))
                    } else if !enabled {
                        if was_enabled {
                            *remembered(&mut checks) =
                                SendMessageW(item, BM_GETCHECK, None, None).0 == BST_CHECKED.0 as isize;
                            dialog.remembered.set(checks);
                        }
                        Some(fixed_on)
                    } else {
                        None
                    };
                    if let Some(check) = check {
                        let state = if check { BST_CHECKED } else { BST_UNCHECKED };
                        SendMessageW(item, BM_SETCHECK, Some(WPARAM(state.0 as usize)), None);
                    }
                }
                let _ = EnableWindow(item, enabled);
            }
        }
    }
}

/// The remembered check of a video-only option; `None` for other controls.
fn remembered_check(id: i32) -> Option<fn(&mut SetupChecks) -> &mut bool> {
    match id {
        MIC => Some(|checks| &mut checks.microphone),
        APP_AUDIO => Some(|checks| &mut checks.application),
        SYSTEM_AUDIO => Some(|checks| &mut checks.system),
        CAMERA => Some(|checks| &mut checks.camera),
        _ => None,
    }
}
