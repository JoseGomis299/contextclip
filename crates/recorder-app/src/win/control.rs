//! Win32 glue for the MCP control channel: the named-pipe server and the
//! local confirmation dialogs. Every protocol decision lives in
//! [`crate::control`]; this file only moves bytes and shows message boxes.

use std::cell::RefCell;
use std::fmt;
use std::fs::File;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE, HINSTANCE, HLOCAL, HWND, LPARAM, LRESULT,
    LocalFree, WPARAM,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, FlushFileBuffers, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId, OpenProcessToken};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, EnumThreadWindows, GetClassNameW, HCBT_ACTIVATE, HHOOK, IDCANCEL, IDOK, IsWindowVisible,
    MB_DEFBUTTON2, MB_ICONQUESTION, MB_OKCANCEL, MB_SETFOREGROUND, MB_TOPMOST, MessageBoxW, PostMessageW,
    SetDlgItemTextW, SetWindowsHookExW, UnhookWindowsHookEx, WH_CBT, WM_COMMAND,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use crate::control::{ANSWER_TIMEOUT, CaptureCommand, Decider, Decision, Question, RecordingRequest, share_prompt};

use super::{WM_REMOTE, log, wide};

/// Why the control pipe could not be served.
#[derive(Debug)]
pub enum BindError {
    /// Another process (normally a running app) already owns the pipe name.
    AlreadyRunning,
    Os(windows::core::Error),
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("another process already serves the control pipe"),
            Self::Os(error) => write!(f, "cannot create the control pipe: {error}"),
        }
    }
}

impl From<windows::core::Error> for BindError {
    fn from(error: windows::core::Error) -> Self {
        Self::Os(error)
    }
}

/// A `LocalAlloc`ed security descriptor granting the current user only.
struct Security(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is immutable after creation and freed once, in `drop`.
unsafe impl Send for Security {}

impl Drop for Security {
    fn drop(&mut self) {
        // SAFETY: allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
        let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// `D:P(A;;GA;;;<current user SID>)`: a protected DACL with one entry, so
/// no other account (not even administrators or SYSTEM) may open the pipe.
fn current_user_only() -> windows::core::Result<Security> {
    // SAFETY: every out-pointer refers to a live local; the token buffer is
    // sized by the first call and 8-byte aligned for `TOKEN_USER`; strings
    // returned by the system are freed with `LocalFree` exactly once.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let token = OwnedHandle::from_raw_handle(token.0 as RawHandle);
        let token = HANDLE(token.as_raw_handle());
        let mut size = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr().cast()), size, &mut size)?;
        let user = &*(buffer.as_ptr() as *const TOKEN_USER);
        let mut sid = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid)?;
        let text = sid.to_string();
        let _ = LocalFree(Some(HLOCAL(sid.0.cast())));
        let text = text.map_err(|_| windows::core::Error::from_win32())?;
        let sddl = wide(&format!("D:P(A;;GA;;;{text})"));
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut descriptor, None)?;
        Ok(Security(descriptor))
    }
}

/// The app's end of the control pipe. Binding claims the name; serving
/// happens on background threads after [`ControlPipe::spawn`].
pub struct ControlPipe {
    name: Vec<u16>,
    security: Security,
    first: Option<OwnedHandle>,
}

impl ControlPipe {
    /// Creates the first pipe instance. Fails with
    /// [`BindError::AlreadyRunning`] when another process owns `name`, so a
    /// second app instance never serves (or answers) in place of the first.
    pub fn bind(name: &str) -> Result<Self, BindError> {
        let security = current_user_only()?;
        let name = wide(name);
        let first = instance(&name, &security, true)?;
        Ok(Self { name, security, first: Some(first) })
    }

    /// Serves clients until the process exits: one thread accepts
    /// connections and each connection gets its own short-lived thread, so
    /// a request arriving while a dialog is open can be refused right away
    /// (see [`crate::control::OneAtATime`]).
    pub fn spawn<D: Decider + 'static>(self, decider: D) -> JoinHandle<()> {
        let decider: Arc<dyn Decider> = Arc::new(decider);
        thread::Builder::new()
            .name("control-pipe".into())
            .spawn(move || self.accept(decider))
            .expect("spawn the control pipe thread")
    }

    fn accept(mut self, decider: Arc<dyn Decider>) {
        let mut listening = self.first.take();
        loop {
            let pipe = match listening.take() {
                Some(pipe) => pipe,
                None => match instance(&self.name, &self.security, false) {
                    Ok(pipe) => pipe,
                    Err(error) => {
                        log(&format!("control pipe: {error}"));
                        thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                },
            };
            // SAFETY: `pipe` is a live pipe handle owned by this loop.
            let connected = unsafe { ConnectNamedPipe(HANDLE(pipe.as_raw_handle()), None) };
            if let Err(error) = connected
                && error.code() != ERROR_PIPE_CONNECTED.to_hresult()
            {
                log(&format!("control pipe: connect failed: {error}"));
                // Keep at least one live pipe handle open so another process
                // cannot claim the pipe name with FILE_FLAG_FIRST_PIPE_INSTANCE
                // when a client disconnects before ConnectNamedPipe completes.
                // SAFETY: `pipe` is still exclusively owned by this loop.
                if unsafe { DisconnectNamedPipe(HANDLE(pipe.as_raw_handle())) }.is_ok() {
                    listening = Some(pipe);
                } else {
                    // Create a replacement instance before dropping `pipe`.
                    listening = instance(&self.name, &self.security, false).ok();
                }
                continue;
            }
            // Listen again before serving, so the next client finds the pipe.
            listening = instance(&self.name, &self.security, false).ok();
            let decider = Arc::clone(&decider);
            let spawned = thread::Builder::new().name("control-client".into()).spawn(move || answer(pipe, &*decider));
            if let Err(error) = spawned {
                log(&format!("control pipe: cannot serve a client: {error}"));
            }
        }
    }
}

fn instance(name: &[u16], security: &Security, first: bool) -> Result<OwnedHandle, BindError> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: security.0.0,
        bInheritHandle: BOOL::from(false),
    };
    let mut open_mode = PIPE_ACCESS_DUPLEX;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: `name` is NUL-terminated and `attributes` outlives the call.
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            4096,
            4096,
            0,
            Some(&attributes),
        )
    };
    if handle.is_invalid() {
        let error = windows::core::Error::from_win32();
        let taken = [ERROR_ACCESS_DENIED, ERROR_PIPE_BUSY].iter().any(|code| error.code() == code.to_hresult());
        return Err(if first && taken { BindError::AlreadyRunning } else { BindError::Os(error) });
    }
    // SAFETY: a valid handle we now own exclusively.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0 as RawHandle) })
}

/// One request, one reply, then disconnect.
fn answer(pipe: OwnedHandle, decider: &dyn Decider) {
    let file = File::from(pipe);
    if let Err(error) = crate::control::serve(&file, &file, decider) {
        log(&format!("control pipe: {error}"));
    }
    let handle = HANDLE(file.as_raw_handle());
    // SAFETY: `file` still owns the handle; it is closed when `file` drops.
    unsafe {
        let _ = FlushFileBuffers(handle);
        let _ = DisconnectNamedPipe(handle);
    }
}

/// How a confirmation dialog ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    /// Closed automatically after its timeout.
    TimedOut,
}

thread_local! {
    /// Button captions for the next message box shown on this thread.
    static CAPTIONS: RefCell<Option<[Vec<u16>; 2]>> = const { RefCell::new(None) };
}

/// Relabels the OK/Cancel buttons of the message box being activated so
/// `Esc` and the title-bar close button cleanly cancel (decline).
unsafe extern "system" fn caption_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HCBT_ACTIVATE as i32 {
        let dialog = HWND(wparam.0 as *mut std::ffi::c_void);
        if is_dialog(dialog) {
            CAPTIONS.with(|captions| {
                if let Some([yes, no]) = captions.borrow_mut().take() {
                    // SAFETY: `dialog` is the message box being activated; captions are NUL-terminated.
                    unsafe {
                        let _ = SetDlgItemTextW(dialog, IDOK.0, PCWSTR(yes.as_ptr()));
                        let _ = SetDlgItemTextW(dialog, IDCANCEL.0, PCWSTR(no.as_ptr()));
                    }
                }
            });
        }
    }
    // SAFETY: forwarding the hook arguments unchanged.
    unsafe { CallNextHookEx(Some(HHOOK::default()), code, wparam, lparam) }
}

fn is_dialog(window: HWND) -> bool {
    let mut class = [0u16; 16];
    // SAFETY: writes at most `class.len()` characters.
    let length = unsafe { GetClassNameW(window, &mut class) };
    String::from_utf16_lossy(&class[..length.max(0) as usize]) == "#32770"
}

unsafe extern "system" fn find_dialog(window: HWND, found: LPARAM) -> BOOL {
    // SAFETY: `found` points at the caller's `HWND`, alive during enumeration.
    if unsafe { IsWindowVisible(window) }.as_bool() && is_dialog(window) {
        unsafe { *(found.0 as *mut HWND) = window };
        return BOOL::from(false);
    }
    BOOL::from(true)
}

/// A topmost confirmation box with Cancel/Deny as the default button.
/// Uses `MB_OKCANCEL` relabeled via `captions` (default `Yes`/`No`, e.g.
/// `Allow`/`Deny`), so `Esc`, the title-bar `X`, `Enter`, and timeout all fail
/// closed as decline. After `timeout` it closes itself and reports
/// [`Answer::TimedOut`]. Blocks the calling thread, which must not hold another
/// message box open.
pub fn ask(title: &str, text: &str, captions: Option<[&str; 2]>, timeout: Duration) -> Answer {
    // SAFETY: no preconditions.
    let thread_id = unsafe { GetCurrentThreadId() };
    let timed_out = Arc::new(AtomicBool::new(false));
    let (closed, closed_rx) = mpsc::channel::<()>();
    let watchdog = {
        let timed_out = Arc::clone(&timed_out);
        thread::spawn(move || {
            let mut wait = timeout;
            while let Err(mpsc::RecvTimeoutError::Timeout) = closed_rx.recv_timeout(wait) {
                let mut dialog = HWND::default();
                // SAFETY: the callback writes through a pointer to `dialog`, alive for the call.
                unsafe {
                    let _ = EnumThreadWindows(thread_id, Some(find_dialog), LPARAM(&mut dialog as *mut HWND as isize));
                }
                if !dialog.is_invalid() {
                    timed_out.store(true, Ordering::SeqCst);
                    // SAFETY: posting a cancel command to a window of this process.
                    let _ = unsafe { PostMessageW(Some(dialog), WM_COMMAND, WPARAM(IDCANCEL.0 as usize), LPARAM(0)) };
                }
                // The box may not exist yet, or may not have closed: retry shortly.
                wait = Duration::from_millis(250);
            }
        })
    };
    let [yes, no] = captions.unwrap_or(["&Yes", "&No"]);
    CAPTIONS.with(|slot| *slot.borrow_mut() = Some([wide(yes), wide(no)]));
    let (title, text) = (wide(title), wide(text));
    // SAFETY: a thread-local CBT hook removed below; strings outlive the modal call.
    let answer = unsafe {
        let hook = SetWindowsHookExW(WH_CBT, Some(caption_hook), Some(HINSTANCE::default()), thread_id).ok();
        let answer = MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OKCANCEL | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
        );
        if let Some(hook) = hook {
            let _ = UnhookWindowsHookEx(hook);
        }
        answer
    };
    CAPTIONS.with(|slot| slot.borrow_mut().take());
    drop(closed);
    let _ = watchdog.join();
    // A click racing the timeout still counts as unanswered (fail closed).
    if timed_out.load(Ordering::SeqCst) {
        Answer::TimedOut
    } else if answer == IDOK {
        Answer::Yes
    } else {
        Answer::No
    }
}

/// A recording request handed to the UI thread, which owns the controller.
pub(crate) struct RemoteStart {
    pub request: RecordingRequest,
    /// After this the dialog is not shown (or is closed) and the reply is
    /// [`Decision::TimedOut`].
    pub deadline: Instant,
}

pub(crate) enum RemoteRequest {
    Start(RemoteStart),
    Capture(CaptureCommand, Instant),
    Prune(Instant),
}

pub(crate) struct RemoteJob {
    pub request: RemoteRequest,
    pub reply: mpsc::Sender<Decision>,
}

/// Answers questions with local dialogs: shares on the connection thread,
/// recording and retention on the UI thread that owns the library backend.
pub(crate) struct AppDecider {
    pub shell: isize,
    pub jobs: mpsc::Sender<RemoteJob>,
}

impl Decider for AppDecider {
    fn decide(&self, question: &Question) -> Decision {
        let deadline = Instant::now() + ANSWER_TIMEOUT;
        let request = match question {
            Question::Share(request) => {
                let title = "Video Prompting: share with an AI assistant?";
                return match ask(title, &share_prompt(request), Some(["&Allow", "&Deny"]), ANSWER_TIMEOUT) {
                    Answer::Yes => Decision::Approved,
                    Answer::No => Decision::Declined,
                    Answer::TimedOut => Decision::TimedOut,
                };
            }
            Question::Recording(request) => RemoteRequest::Start(RemoteStart { request: request.clone(), deadline }),
            Question::Capture(command) => RemoteRequest::Capture(command.clone(), deadline),
            Question::Prune => RemoteRequest::Prune(deadline),
        };
        let (reply, decision) = mpsc::channel();
        if self.jobs.send(RemoteJob { request, reply }).is_err() {
            return Decision::Failed("the app is shutting down".into());
        }
        // SAFETY: posting to the shell window; a failure leaves the job
        // for the UI thread's periodic poll.
        let _ = unsafe { PostMessageW(Some(HWND(self.shell as *mut std::ffi::c_void)), WM_REMOTE, WPARAM(0), LPARAM(0)) };
        // Margin for starting capture or applying retention after approval.
        decision
            .recv_timeout(ANSWER_TIMEOUT + Duration::from_secs(30))
            .unwrap_or_else(|_| Decision::Failed("the app did not answer".into()))
    }
}
