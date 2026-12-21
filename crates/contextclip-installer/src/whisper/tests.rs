use super::*;
use sha2::{Digest, Sha256};
use serde_json::{Value, json};
use std::{fs, io::Write, path::PathBuf};

const OLD_MODEL: &str = "ggml-tiny-q5_1.bin";
const NEW_MODEL: &str = "ggml-small-q5_1.bin";
const VAD: &str = "ggml-silero-v6.2.0.bin";
const LEGACY_VAD: &str = "ggml-silero-v5.bin";
const CLI: &str = "whisper-cli.exe";
const SERVER: &str = "whisper-server.exe";

struct Fixture {
    root: tempfile::TempDir,
    dest: PathBuf,
    zip: Vec<u8>,
}

impl Fixture {
    fn new(layout: &str, include_server: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("whisper");
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, bytes) in [(CLI, "cli"), (SERVER, "server"), ("ggml.dll", "runtime")] {
            if name == SERVER && !include_server {
                continue;
            }
            zip.start_file(format!("{layout}{name}"), zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(bytes.as_bytes()).unwrap();
        }
        let zip = zip.finish().unwrap().into_inner();
        Self { root, dest, zip }
    }

    fn populate(&self) {
        fs::create_dir(&self.dest).unwrap();
        let prior = serde_json::json!({"dllHashes": {"cudart64_12.dll": format!("{:x}", Sha256::digest(b"old CUDA DLL"))}});
        fs::write(self.dest.join(INSTALL_RECORD), prior.to_string()).unwrap();
        for (name, contents) in [
            (OLD_MODEL, "old model"),
            (LEGACY_VAD, "old VAD"),
            ("ggml-custom.bin", "user model"),
            ("custom.dll", "user DLL"),
            ("cudart64_12.dll", "old CUDA DLL"),
            (CLI, "old binary"),
        ] {
            fs::write(self.dest.join(name), contents).unwrap();
        }
    }

    fn install(
        &self,
        mut download: impl FnMut(&str, &[u8], &Path) -> Result<(), String>,
        smoke: impl FnMut(&Path) -> Result<(), String>,
    ) -> Result<(), String> {
        fn pin(bytes: &[u8]) -> String {
            format!("{:x}", Sha256::digest(bytes))
        }
        let selection = Selection {
            backend: "cpu",
            binary: Artifact { name: "cpu.zip", url: "zip", sha256: &pin(&self.zip) },
            model: Artifact { name: NEW_MODEL, url: "model", sha256: &pin(b"model") },
            vad: Artifact { name: VAD, url: "vad", sha256: &pin(b"vad") },
        };
        install_with(
            &self.dest,
            &selection,
            |url, path| {
                let bytes = if url == "zip" { &self.zip } else { url.as_bytes() };
                download(url, bytes, path)
            },
            archive::extract,
            smoke,
        )
    }

    fn assert_no_staging(&self) {
        let entries: Vec<_> = fs::read_dir(self.root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.file_name().is_none_or(|name| name != LOCK))
            .collect();
        assert_eq!(entries, if self.dest.exists() { vec![self.dest.clone()] } else { vec![] });
    }
}

fn download(_: &str, bytes: &[u8], path: &Path) -> Result<(), String> {
    fs::write(path, bytes).map_err(|error| error.to_string())
}

fn snapshot(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (entry.file_name().into_string().unwrap(), fs::read(entry.path()).unwrap())
        })
        .collect()
}

#[test]
fn invalid_choices_do_not_create_the_destination() {
    let fixture = Fixture::new("Release/", true);
    assert_eq!(
        install(&fixture.dest, "../tiny", "cpu"),
        Err("Unknown Whisper model '../tiny'; expected tiny, small, or turbo".into())
    );
    assert_eq!(
        install(&fixture.dest, "tiny", "auto"),
        Err("Unknown Whisper backend 'auto'; expected cpu or cuda".into())
    );
    assert!(!fixture.dest.exists());
}

#[test]
fn verified_staged_runtime_switches_only_managed_files() {
    let fixture = Fixture::new("Release/", true);
    fixture.populate();
    let before = snapshot(&fixture.dest);
    fixture.install(download, |dir| {
        assert_eq!(snapshot(&fixture.dest), before);
        for (name, expected) in [(CLI, b"cli".as_slice()), (SERVER, b"server"), ("ggml.dll", b"runtime")] {
            assert_eq!(fs::read(dir.join(name)).unwrap(), expected);
        }
        Ok(())
    }).unwrap();
    let after = snapshot(&fixture.dest);
    for (name, bytes) in [(CLI, b"cli".as_slice()), (SERVER, b"server"), (NEW_MODEL, b"model"), (VAD, b"vad")] {
        assert_eq!(after[name], bytes);
    }
    for name in [OLD_MODEL, "cudart64_12.dll"] {
        assert!(!after.contains_key(name), "stale file {name}");
    }
    for name in [LEGACY_VAD, "ggml-custom.bin", "custom.dll"] {
        assert_eq!(after[name], before[name]);
    }
    fixture.assert_no_staging();
}

#[test]
fn existing_installation_is_detected_without_downloads_and_tampering_invalidates_it() {
    let fixture = Fixture::new("Release/", true);
    assert!(!is_installed(&fixture.dest, "small", "cpu"));
    fixture.install(download, |_| Ok(())).unwrap();
    assert!(is_installed(&fixture.dest, "small", "cpu"));
    assert!(!is_installed(&fixture.dest, "small", "cuda"));
    assert!(!is_installed(&fixture.dest, "turbo", "cpu"));
    fs::write(fixture.dest.join(CLI), b"changed").unwrap();
    assert!(!is_installed(&fixture.dest, "small", "cpu"));
    fs::write(fixture.dest.join(CLI), b"cli").unwrap();
    fs::write(fixture.dest.join(NEW_MODEL), b"changed").unwrap();
    assert!(!is_installed(&fixture.dest, "small", "cpu"));
}

#[test]
fn a_corrupt_download_keeps_the_previous_install() {
    let fixture = Fixture::new("Release/", true);
    fixture.populate();
    let before = snapshot(&fixture.dest);
    let error = fixture.install(|url, bytes, path| {
        download(url, if url == "model" { b"corrupt" } else { bytes }, path)
    }, |_| panic!("a corrupt download must not reach smoke testing")).unwrap_err();
    assert!(error.contains(NEW_MODEL) && error.contains("SHA-256 mismatch"), "{error}");
    assert_eq!(snapshot(&fixture.dest), before);
    fixture.assert_no_staging();
}

#[test]
fn a_failed_smoke_test_keeps_the_previous_install() {
    let fixture = Fixture::new("Release/", true);
    fixture.populate();
    let before = snapshot(&fixture.dest);
    assert_eq!(fixture.install(download, |_| Err("simulated smoke failure".into())),
        Err("simulated smoke failure".into()));
    assert_eq!(snapshot(&fixture.dest), before);
    fixture.assert_no_staging();
}

#[test]
fn a_missing_server_is_rejected_before_destination_changes() {
    let fixture = Fixture::new("Release/", false);
    let error = fixture.install(download, |_| panic!("missing server must fail before smoke testing"))
        .unwrap_err();
    assert!(error.contains(SERVER), "{error}");
    assert!(!fixture.dest.exists());
    fixture.assert_no_staging();
}

#[test]
fn reinstall_always_uses_the_pinned_archive_not_local_runtime() {
    let fixture = Fixture::new("nested/bin/", true);
    fixture.install(download, |_| Ok(())).unwrap();
    let installed = snapshot(&fixture.dest);
    let forged = fixture.dest.join(CLI);
    fs::write(&forged, b"replacement").unwrap();
    let mut record: Value = serde_json::from_slice(&fs::read(fixture.dest.join(INSTALL_RECORD)).unwrap()).unwrap();
    record["exeHashes"][CLI] = json!(format!("{:x}", Sha256::digest(b"replacement")));
    fs::write(fixture.dest.join(INSTALL_RECORD), record.to_string()).unwrap();
    let mut downloads = Vec::new();
    fixture.install(|url, bytes, path| {
        downloads.push(url.to_owned());
        if url == "zip" {
            let error = fixture.install(download, |_| Ok(())).unwrap_err();
            assert!(error.contains("lock"));
        }
        download(url, bytes, path)
    }, |dir| {
        assert_eq!(fs::read(dir.join(CLI)).unwrap(), b"cli");
        Ok(())
    }).unwrap();
    assert!(downloads.contains(&"zip".to_owned()));
    assert_eq!(snapshot(&fixture.dest), installed);
    fixture.assert_no_staging();
}

#[test]
fn non_file_occupant_is_not_replaced() {
    let fixture = Fixture::new("", true);
    fixture.populate();
    let before = snapshot(&fixture.dest);
    let occupant = fixture.dest.join(NEW_MODEL);
    fs::create_dir(&occupant).unwrap();
    let error = fixture.install(download, |_| Ok(())).unwrap_err();
    assert!(error.contains(NEW_MODEL) && error.contains("not a regular file"), "{error}");
    assert!(occupant.is_dir());
    for (name, bytes) in before {
        assert_eq!(fs::read(fixture.dest.join(name)).unwrap(), bytes);
    }
    fixture.assert_no_staging();
}

#[cfg(windows)]
#[test]
fn failed_retirement_restores_files_deleted_earlier() {
    use std::os::windows::fs::OpenOptionsExt;
    let fixture = Fixture::new("Release/", true);
    fixture.populate();
    let before = snapshot(&fixture.dest);
    let old = fixture.dest.join(OLD_MODEL);
    let lock = fs::OpenOptions::new().read(true).share_mode(0).open(&old).unwrap();
    let error = fixture.install(download, |_| Ok(())).unwrap_err();
    drop(lock);
    assert!(error.contains(OLD_MODEL), "{error}");
    assert!(fixture.dest.join(OLD_MODEL).exists());
    assert_eq!(snapshot(&fixture.dest), before);
    fixture.assert_no_staging();
}

#[cfg(windows)]
#[test]
fn a_locked_file_never_disappears_and_retry_finishes_atomically() {
    use std::os::windows::fs::OpenOptionsExt;
    let fixture = Fixture::new("Release/", true);
    fixture.populate();
    let server = fixture.dest.join(SERVER);
    fs::write(&server, b"old server").unwrap();
    let before = snapshot(&fixture.dest);
    let lock = fs::OpenOptions::new().read(true).share_mode(0).open(&server).unwrap();
    let error = fixture.install(download, |_| Ok(())).unwrap_err();
    drop(lock);
    assert!(error.contains(SERVER), "{error}");
    assert_eq!(fs::read(&server).unwrap(), b"old server");
    assert_eq!(snapshot(&fixture.dest), before);
    fixture.install(download, |_| Ok(())).unwrap();
    assert_eq!(snapshot(&fixture.dest)[SERVER], b"server");
    fixture.assert_no_staging();
}
