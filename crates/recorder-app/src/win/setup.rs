//! Native capture picker for the control pipe's setup mode.

use std::cell::Cell;
use std::time::Instant;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::UI::Controls::{BST_CHECKED, BST_UNCHECKED};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use recorder_audio::CaptureSource;

use crate::control::{Decision, shown};
use crate::remote_setup::{SetupAnswer, SetupChecks, SetupOptions};
use crate::sources::{AudioSettings, Source, SourceKind, audio_plan};

use super::{instance, wide};

const SOURCE: i32 = 100;
const MIC: i32 = 101;
const APP_AUDIO: i32 = 102;
const SYSTEM_AUDIO: i32 = 103;
const CAMERA: i32 = 104;
const LIVE: i32 = 105;
const TIMEOUT: isize = 3;
const TIMER: usize = 1;

struct Dialog<'a> {
    /// The control-pipe client that opened setup, shown in the title.
    client: &'a str,
    sources: &'a [Source],
    initial: Option<usize>,
    checks: SetupChecks,
    deadline: Instant,
    choice: Cell<Option<SetupAnswer>>,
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
            cx: 300,
            cy: 246,
        },
        menu: 0,
        class: 0,
        caption: 0,
        point_size: 9,
        font: [83, 101, 103, 111, 101, 32, 85, 73, 0], // Segoe UI
    };
    let dialog = Dialog { client, sources, initial, checks, deadline, choice: Cell::new(None) };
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
                    let _ = EndDialog(hwnd, TIMEOUT);
                } else if initialize(hwnd, dialog).is_err() || SetTimer(Some(hwnd), TIMER, 250, None) == 0 {
                    let _ = EndDialog(hwnd, -1);
                } else if Instant::now() >= dialog.deadline {
                    let _ = EndDialog(hwnd, TIMEOUT);
                } else {
                    let _ = ShowWindow(hwnd, SW_SHOW);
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
                            let _ = EndDialog(hwnd, TIMEOUT);
                        } else if let Some((index, source)) = selection(hwnd, dialog.sources) {
                            let checked = |id| item_message(hwnd, id, BM_GETCHECK, 0).0 == BST_CHECKED.0 as isize;
                            let options = (!source.is_audio_only()).then(|| SetupOptions {
                                audio: AudioSettings {
                                    microphone: checked(MIC),
                                    application: matches!(source.kind, SourceKind::Window { .. }) && checked(APP_AUDIO),
                                    system: matches!(source.kind, SourceKind::Monitor { .. }) && checked(SYSTEM_AUDIO),
                                },
                                camera: checked(CAMERA),
                            });
                            dialog.choice.set(Some(SetupAnswer { index, video: options, live_transcription: checked(LIVE) }));
                            let _ = EndDialog(hwnd, IDOK.0 as isize);
                        }
                    }
                    id if id == IDCANCEL.0 => {
                        let _ = EndDialog(hwnd, IDCANCEL.0 as isize);
                    }
                    SOURCE if (wparam.0 >> 16) as u32 == LBN_SELCHANGE => sync_options(hwnd, dialog.sources),
                    _ => return 0,
                }
                1
            }
            WM_CLOSE => {
                let _ = EndDialog(hwnd, IDCANCEL.0 as isize);
                1
            }
            WM_TIMER if wparam.0 == TIMER && Instant::now() >= dialog.deadline => {
                let _ = EndDialog(hwnd, TIMEOUT);
                1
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
            WS_BORDER | WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE((LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32), [8, 20, 284, 122])?;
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
        for (id, label, y, checked) in [
            (MIC, w!("&Microphone (voice)"), 148, dialog.checks.microphone),
            (APP_AUDIO, w!("&Application audio (selected window only)"), 161, dialog.checks.application),
            (SYSTEM_AUDIO, w!("&System audio (everything playing)"), 174, dialog.checks.system),
            (CAMERA, w!("&Camera overlay"), 187, dialog.checks.camera),
        ] {
            let checkbox = control(w!("BUTTON"), label, id, WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32), [8, y, 284, 12])?;
            if checked {
                SendMessageW(checkbox, BM_SETCHECK, Some(WPARAM(BST_CHECKED.0 as usize)), None);
            }
        }
        // Available for every choice; defaults to checked when no prior choice was saved.
        let live = control(w!("BUTTON"), w!("&Live transcription (local Whisper)"), LIVE,
            WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32), [8, 200, 284, 12])?;
        if dialog.checks.live_transcription {
            SendMessageW(live, BM_SETCHECK, Some(WPARAM(BST_CHECKED.0 as usize)), None);
        }
        control(w!("BUTTON"), w!("S&tart"), IDOK.0, WS_TABSTOP, [180, 222, 52, 16])?;
        control(w!("BUTTON"), w!("Cancel"), IDCANCEL.0, WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32), [240, 222, 52, 16])?;
        SendMessageW(hwnd, DM_SETDEFID, Some(WPARAM(IDCANCEL.0 as usize)), None);
        sync_options(hwnd, dialog.sources);
    }
    Ok(())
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

        unsafe extern "system" fn choose(hwnd: HWND, opt_out: LPARAM) -> windows::core::BOOL {
            unsafe {
                if GetDlgItem(Some(hwnd), SOURCE).is_err() {
                    return true.into();
                }
                if opt_out.0 != 0
                    && let Ok(check) = GetDlgItem(Some(hwnd), LIVE)
                    && IsWindowEnabled(check).as_bool()
                {
                    SendMessageW(check, BM_CLICK, None, None);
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
            handle: 1,
            name: "Synthetic display".into(),
            kind: SourceKind::Monitor { primary: true },
            bounds: ScreenRect { x: 0, y: 0, width: 100, height: 100 },
        };
        let sources: Vec<_> = std::iter::once(video)
            .chain(AudioOnlyMode::ALL.map(Source::audio_only))
            .collect();
        // Reopening the dialog after opting out must restore the default.
        for (index, opt_out) in [(0, true), (0, false), (1, false), (2, true), (2, false), (3, false)] {
            OPT_OUT.set(opt_out);
            // SAFETY: this test runs a UI timer on this test thread only.
            let timer = unsafe { SetTimer(None, 0, 100, Some(start)) };
            assert_ne!(timer, 0);
            let result = ask(
                HWND::default(), "test", &sources, Some(index), SetupChecks::default(), Instant::now() + Duration::from_secs(2),
            );
            let _ = unsafe { KillTimer(None, timer) };
            let selected = result.unwrap();
            assert_eq!(selected.index, index);
            assert_eq!(selected.video.is_some(), index == 0);
            assert_eq!(selected.live_transcription, !opt_out, "source {index}");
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

fn sync_options(hwnd: HWND, sources: &[Source]) {
    let selected = selection(hwnd, sources).map(|(_, source)| source);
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
    ] {
        // SAFETY: only acts on existing child controls of this dialog.
        unsafe {
            if let Ok(item) = GetDlgItem(Some(hwnd), id) {
                // A fixed audio-only checkmark must not opt in to a later video recording.
                if id != IDOK.0 && (!enabled || !IsWindowEnabled(item).as_bool()) {
                    let check = if fixed_on { BST_CHECKED } else { BST_UNCHECKED };
                    SendMessageW(item, BM_SETCHECK, Some(WPARAM(check.0 as usize)), None);
                }
                let _ = EnableWindow(item, enabled);
            }
        }
    }
}
