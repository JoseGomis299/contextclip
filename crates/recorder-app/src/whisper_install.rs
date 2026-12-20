//! Whisper availability detection and background installation for Capture Setup.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

pub const EMBEDDED_INSTALL_SCRIPT: &str = include_str!("../../../scripts/install-whisper.ps1");

// Model names match the install script's -Model ValidateSet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WhisperModel {
    Tiny,
    Small,
    #[default]
    Turbo,
}

impl WhisperModel {
    pub const ALL: [Self; 3] = [Self::Tiny, Self::Small, Self::Turbo];

    const fn argument(self) -> &'static str {
        match self {
            Self::Tiny => "tiny",
            Self::Small => "small",
            Self::Turbo => "turbo",
        }
    }
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_ERROR_CHARS: usize = 220;

static TEMP_SCRIPT_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallUpdate {
    Status(String),
    Finished(Result<(), String>),
}

pub fn is_whisper_installed() -> bool {
    recorder_transcribe::WhisperConfig::from_env().is_ok()
}

pub fn check_whisper_installed() -> Result<(), String> {
    recorder_transcribe::WhisperConfig::from_env()
        .map(|_| ())
        .map_err(|why| crate::transcription::unavailable_reason(&why))
}

pub fn resolve_install_script(exe_dir: Option<&Path>, local_appdata: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = exe_dir {
        if let Some(parent) = dir.parent() {
            let installed = parent.join("scripts").join("install-whisper.ps1");
            if installed.is_file() {
                return Some(installed);
            }
            if let Some(grandparent) = parent.parent() {
                let repo = grandparent.join("scripts").join("install-whisper.ps1");
                if repo.is_file() {
                    return Some(repo);
                }
            }
        }
    }
    if let Some(local) = local_appdata {
        let appdata = local.join("contextclip").join("scripts").join("install-whisper.ps1");
        if appdata.is_file() {
            return Some(appdata);
        }
    }
    None
}

pub fn summarize_installer_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("Whisper installer (")
        || trimmed.starts_with("Backend")
        || trimmed.starts_with("Archive")
        || trimmed.starts_with("Model")
        || trimmed.starts_with("VAD model")
        || trimmed.starts_with("Destination")
    {
        return None;
    }
    if trimmed.starts_with("Running staging smoke test") {
        return Some("Verifying Whisper binaries...".into());
    }
    let without_url = if trimmed.starts_with("Downloading ") {
        if let Some(idx) = trimmed.find(" from http") {
            format!("{}...", trimmed[..idx].trim_end())
        } else {
            trimmed.to_owned()
        }
    } else {
        trimmed.to_owned()
    };
    let normalized = if let Some(prefix) = without_url.strip_suffix(" ...") {
        format!("{prefix}...")
    } else {
        without_url
    };
    Some(normalized)
}

pub fn extract_error_summary(stderr: &str, stdout: &str, code: Option<i32>) -> String {
    let pick = |text: &str| {
        text.lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .map(|line| truncate_chars(line, MAX_ERROR_CHARS))
    };
    pick(stderr)
        .or_else(|| pick(stdout))
        .unwrap_or_else(|| format!("Whisper installer exited with code {code:?}"))
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

fn powershell_executable() -> PathBuf {
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        let candidate = PathBuf::from(root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("powershell.exe")
}

struct TempScriptGuard(Option<PathBuf>);

impl Drop for TempScriptGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn install_command(script_path: &Path, model: WhisperModel) -> Command {
    let mut command = Command::new(powershell_executable());
    command.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"]);
    command.arg(script_path).args(["-Model", model.argument()]);
    command
}

pub struct WhisperInstaller {
    rx: mpsc::Receiver<InstallUpdate>,
    cancel: Arc<AtomicBool>,
}

impl WhisperInstaller {
    pub fn start(model: WhisperModel) -> Self {
        let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
        let local_appdata = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let (script_path, temp_script) =
            if let Some(existing) = resolve_install_script(exe_dir.as_deref(), local_appdata.as_deref()) {
                (existing, None)
            } else {
                let seq = TEMP_SCRIPT_SEQ.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("vp-install-whisper-{}-{seq}.ps1", std::process::id()));
                match std::fs::write(&path, EMBEDDED_INSTALL_SCRIPT) {
                    Ok(()) => (path.clone(), Some(path)),
                    Err(error) => {
                        let (tx, rx) = mpsc::channel();
                        let _ = tx.send(InstallUpdate::Finished(Err(format!(
                            "Cannot write temporary Whisper installer: {error}"
                        ))));
                        return Self { rx, cancel: Arc::new(AtomicBool::new(false)) };
                    }
                }
            };

        Self::start_with(install_command(&script_path, model), temp_script, check_whisper_installed)
    }

    pub(crate) fn start_with<F>(mut command: Command, temp_script: Option<PathBuf>, verify: F) -> Self
    where
        F: FnOnce() -> Result<(), String> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);

        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let guard = TempScriptGuard(temp_script);
        let spawn_error_tx = tx.clone();
        let worker = std::thread::Builder::new().name("whisper-install".into()).spawn(move || {
            let _guard = guard;
            if cancel_worker.load(Ordering::Relaxed) {
                return;
            }
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    if !cancel_worker.load(Ordering::Relaxed) {
                        let _ = tx.send(InstallUpdate::Finished(Err(format!(
                            "Cannot start Whisper installer: {error}"
                        ))));
                    }
                    return;
                }
            };

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let tx_out = tx.clone();
            let out_handle = std::thread::spawn(move || {
                let mut collected = String::new();
                if let Some(stdout) = stdout {
                    let reader = BufReader::new(stdout);
                    for line in reader.lines().map_while(Result::ok) {
                        if let Some(summary) = summarize_installer_line(&line) {
                            let _ = tx_out.send(InstallUpdate::Status(summary));
                        }
                        collected.push_str(&line);
                        collected.push('\n');
                    }
                }
                collected
            });
            let err_handle = std::thread::spawn(move || {
                let mut collected = String::new();
                if let Some(mut stderr) = stderr {
                    let _ = stderr.read_to_string(&mut collected);
                }
                collected
            });

            loop {
                if cancel_worker.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return;
                }
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let out = out_handle.join().unwrap_or_default();
                        let err = err_handle.join().unwrap_or_default();
                        if cancel_worker.load(Ordering::Relaxed) {
                            return;
                        }
                        let result = if status.success() {
                            verify()
                        } else {
                            Err(extract_error_summary(&err, &out, status.code()))
                        };
                        let _ = tx.send(InstallUpdate::Finished(result));
                        return;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                    Err(error) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = out_handle.join();
                        let _ = err_handle.join();
                        if !cancel_worker.load(Ordering::Relaxed) {
                            let _ = tx.send(InstallUpdate::Finished(Err(format!(
                                "Whisper installer failed: {error}"
                            ))));
                        }
                        return;
                    }
                }
            }
        });
        if let Err(error) = worker {
            let _ = spawn_error_tx.send(InstallUpdate::Finished(Err(format!(
                "Cannot start Whisper installer: {error}"
            ))));
        }

        Self { rx, cancel }
    }

    pub fn poll(&self) -> Vec<InstallUpdate> {
        let mut updates = Vec::new();
        while let Ok(update) = self.rx.try_recv() {
            updates.push(update);
        }
        updates
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn wait_for_updates(installer: &WhisperInstaller, timeout: Duration) -> Vec<InstallUpdate> {
        let deadline = Instant::now() + timeout;
        let mut all = Vec::new();
        while Instant::now() < deadline {
            let batch = installer.poll();
            let done = batch.iter().any(|u| matches!(u, InstallUpdate::Finished(_)));
            all.extend(batch);
            if done {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        all
    }

    #[test]
    fn resolve_install_script_prefers_installed_then_repo_then_local_appdata() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let installed_bin = root.join("installed").join("bin");
        let installed_script = root.join("installed").join("scripts").join("install-whisper.ps1");
        std::fs::create_dir_all(&installed_bin).unwrap();
        std::fs::create_dir_all(installed_script.parent().unwrap()).unwrap();
        std::fs::write(&installed_script, "# installed").unwrap();

        let repo_bin = root.join("repo").join("target").join("release");
        let repo_script = root.join("repo").join("scripts").join("install-whisper.ps1");
        std::fs::create_dir_all(&repo_bin).unwrap();
        std::fs::create_dir_all(repo_script.parent().unwrap()).unwrap();
        std::fs::write(&repo_script, "# repo").unwrap();

        let local_app = root.join("localapp");
        let app_script = local_app.join("contextclip").join("scripts").join("install-whisper.ps1");
        std::fs::create_dir_all(app_script.parent().unwrap()).unwrap();
        std::fs::write(&app_script, "# appdata").unwrap();

        assert_eq!(
            resolve_install_script(Some(&installed_bin), Some(&local_app)),
            Some(installed_script)
        );
        assert_eq!(
            resolve_install_script(Some(&repo_bin), Some(&local_app)),
            Some(repo_script)
        );
        assert_eq!(
            resolve_install_script(Some(&root.join("missing")), Some(&local_app)),
            Some(app_script)
        );
        assert_eq!(
            resolve_install_script(Some(&root.join("missing")), Some(&root.join("empty"))),
            None
        );
    }

    #[test]
    fn summarize_installer_line_formats_progress_and_skips_metadata() {
        assert_eq!(summarize_installer_line(""), None);
        assert_eq!(summarize_installer_line("   "), None);
        assert_eq!(summarize_installer_line("Whisper installer (v1.9.2)"), None);
        assert_eq!(summarize_installer_line("  Backend     : cpu (fallback)"), None);
        assert_eq!(summarize_installer_line("  Archive     : whisper-bin-x64.zip"), None);
        assert_eq!(summarize_installer_line("  Model       : tiny"), None);
        assert_eq!(summarize_installer_line("  VAD model   : ggml-silero-v6.2.0.bin"), None);
        assert_eq!(summarize_installer_line("  Destination : C:\\Users\\test\\whisper"), None);
        assert_eq!(
            summarize_installer_line(
                "Downloading whisper-bin-x64.zip (~8 MB) from https://github.com/ggml-org/whisper.cpp/releases/download/v1.9.2/whisper-bin-x64.zip ..."
            ),
            Some("Downloading whisper-bin-x64.zip (~8 MB)...".into())
        );
        assert_eq!(
            summarize_installer_line("Verifying SHA-256 for ggml-tiny-q5_1.bin ..."),
            Some("Verifying SHA-256 for ggml-tiny-q5_1.bin...".into())
        );
        assert_eq!(
            summarize_installer_line("Running staging smoke test before updating 'C:\\foo' ..."),
            Some("Verifying Whisper binaries...".into())
        );
    }

    #[test]
    fn extract_error_summary_prefers_stderr_then_stdout_then_exit_code() {
        assert_eq!(
            extract_error_summary("line one\nSHA-256 verification failed\n", "stdout line", Some(1)),
            "SHA-256 verification failed"
        );
        assert_eq!(
            extract_error_summary("   \n", "Download failed\n", Some(1)),
            "Download failed"
        );
        assert_eq!(
            extract_error_summary("", "", Some(42)),
            "Whisper installer exited with code Some(42)"
        );
    }

    #[test]
    fn whisper_install_command_passes_each_supported_model_after_the_script_path() {
        let script = Path::new("path with spaces/install-whisper.ps1");
        assert!(EMBEDDED_INSTALL_SCRIPT.contains("[ValidateSet('tiny', 'small', 'turbo')]"));
        for (model, expected) in WhisperModel::ALL.into_iter().zip(["tiny", "small", "turbo"]) {
            let command = install_command(script, model);
            let args = command.get_args().collect::<Vec<_>>();
            assert_eq!(args[4], "-File");
            assert_eq!(args[5], script.as_os_str());
            assert_eq!(args[6..], ["-Model", expected]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn installer_streams_status_and_reports_success_and_verify_failure() {
        let mut ok_cmd = Command::new("powershell.exe");
        ok_cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Write-Host 'Downloading ggml-tiny-q5_1.bin (~32 MB) from https://example.invalid/model.bin ...'",
        ]);
        let installer = WhisperInstaller::start_with(ok_cmd, None, || Ok(()));
        let updates = wait_for_updates(&installer, Duration::from_secs(10));
        assert!(updates.contains(&InstallUpdate::Status("Downloading ggml-tiny-q5_1.bin (~32 MB)...".into())));
        assert_eq!(updates.last(), Some(&InstallUpdate::Finished(Ok(()))));

        let mut fail_verify_cmd = Command::new("powershell.exe");
        fail_verify_cmd.args(["-NoProfile", "-NonInteractive", "-Command", "Write-Host 'Done'"]);
        let installer = WhisperInstaller::start_with(fail_verify_cmd, None, || Err("missing model".into()));
        let updates = wait_for_updates(&installer, Duration::from_secs(10));
        assert_eq!(updates.last(), Some(&InstallUpdate::Finished(Err("missing model".into()))));
    }

    #[cfg(windows)]
    #[test]
    fn installer_reports_nonzero_exit_error_and_cancel_aborts_without_finished() {
        let mut err_cmd = Command::new("powershell.exe");
        err_cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::Error.WriteLine('boom from stderr'); exit 3",
        ]);
        let installer = WhisperInstaller::start_with(err_cmd, None, || Ok(()));
        let updates = wait_for_updates(&installer, Duration::from_secs(10));
        assert_eq!(updates.last(), Some(&InstallUpdate::Finished(Err("boom from stderr".into()))));

        let mut slow_cmd = Command::new("powershell.exe");
        slow_cmd.args(["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 30"]);
        let installer = WhisperInstaller::start_with(slow_cmd, None, || Ok(()));
        std::thread::sleep(Duration::from_millis(100));
        installer.cancel();
        let updates = wait_for_updates(&installer, Duration::from_secs(2));
        assert!(!updates.iter().any(|u| matches!(u, InstallUpdate::Finished(_))));
    }
}
