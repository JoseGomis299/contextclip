//! Key frames, overview grids and their readiness in `metadata.json`,
//! through the library's public interface and the files it writes.

use recorder_library::{
    AudioSource, Finalization, KeyframeReason, KeyframesState, KeyframesStatus, Library, LibraryError, NewKeyframe,
    NewKeyframes, NewOverviewPage, NewRecording, RecordingId, RecordingPackage,
};
use serde_json::{Value, json};
use std::time::Duration;

const JPEG: &[u8] = b"\xFF\xD8\xFFnot-really-pixels";

/// A library root under the system temp directory, removed on drop.
struct TempRoot(std::path::PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn library() -> (TempRoot, Library) {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let path = std::env::temp_dir().join(format!(
        "recorder-library-keyframes-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
    ));
    let _ = std::fs::remove_dir_all(&path);
    let library = Library::open(&path).unwrap();
    (TempRoot(path), library)
}

fn finalization() -> Finalization {
    Finalization { duration: Duration::from_secs(61), encoder: "test".into(), frames_written: 1830, frames_dropped: 0 }
}

fn recording(library: &Library, keyframes: Option<KeyframesStatus>) -> RecordingId {
    let id = library
        .create_recording(NewRecording { title: "t".into(), source: "Monitor 1".into(), audio: vec![AudioSource::Microphone] })
        .unwrap()
        .id();
    library.finalize_with_keyframes(id, finalization(), keyframes).unwrap();
    id
}

fn read(path: std::path::PathBuf) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn frame(media_time_ms: u64, reasons: &[KeyframeReason], tag: &str) -> NewKeyframe {
    let mut jpeg = JPEG.to_vec();
    jpeg.extend_from_slice(tag.as_bytes());
    NewKeyframe { media_time_ms, reasons: reasons.to_vec(), width: 768, height: 432, jpeg }
}

fn sample() -> NewKeyframes {
    use KeyframeReason::*;
    NewKeyframes {
        frames: vec![frame(0, &[Gap], "a"), frame(1_234, &[Click, Screenshot], "b"), frame(40_000, &[Narration], "c")],
        dropped_near_duplicates: 3,
        pages: vec![NewOverviewPage { keyframes: vec![1, 2, 3], from_ms: 0, to_ms: 61_000, jpeg: JPEG.to_vec() }],
    }
}

#[test]
fn metadata_without_keyframes_keeps_its_old_shape_and_pending_is_written_at_finalize() {
    let (_dir, library) = library();
    let old = recording(&library, None);
    let package = RecordingPackage::new(library.root(), old);
    assert!(read(package.metadata()).get("keyframes").is_none(), "older shape: field absent");
    assert_eq!(library.get(old).unwrap().metadata.keyframes, None);

    let id = recording(&library, Some(KeyframesStatus::pending()));
    let metadata = read(RecordingPackage::new(library.root(), id).metadata());
    assert_eq!(metadata["keyframes"], json!({"status": "pending", "count": 0, "pages": 0}));
    assert_eq!(metadata["state"], "finalized");
    let skipped = recording(&library, Some(KeyframesStatus::skipped()));
    assert_eq!(
        read(RecordingPackage::new(library.root(), skipped).metadata())["keyframes"],
        json!({"status": "skipped", "count": 0, "pages": 0}),
    );
}

#[test]
fn written_keyframes_match_the_contract_files_and_mark_metadata_ready() {
    let (_dir, library) = library();
    let id = recording(&library, Some(KeyframesStatus::pending()));
    let status = library.write_keyframes(id, &sample()).unwrap();
    assert_eq!(status, KeyframesStatus { status: KeyframesState::Ready, count: 3, pages: 1, error: None });

    let package = RecordingPackage::new(library.root(), id);
    let dir = package.directory();
    assert_eq!(
        read(dir.join("keyframes").join("index.json")),
        json!({
            "version": 1,
            "frames": [
                {"number": 1, "media_time_ms": 0, "reasons": ["gap"], "file": "keyframes/1.jpg", "width": 768, "height": 432},
                {"number": 2, "media_time_ms": 1234, "reasons": ["click", "screenshot"], "file": "keyframes/2.jpg", "width": 768, "height": 432},
                {"number": 3, "media_time_ms": 40000, "reasons": ["narration"], "file": "keyframes/3.jpg", "width": 768, "height": 432},
            ],
            "dropped_near_duplicates": 3,
        }),
    );
    assert_eq!(
        read(dir.join("overview").join("index.json")),
        json!({"version": 1, "pages": [{"page": 1, "file": "overview/1.jpg", "keyframes": [1, 2, 3], "from_ms": 0, "to_ms": 61000}]}),
    );
    assert_eq!(std::fs::read(dir.join("keyframes").join("2.jpg")).unwrap(), b"\xFF\xD8\xFFnot-really-pixelsb");
    assert_eq!(std::fs::read(dir.join("overview").join("1.jpg")).unwrap(), JPEG);
    assert_eq!(read(package.metadata())["keyframes"], json!({"status": "ready", "count": 3, "pages": 1}));

    // Round trip through the accessors.
    let index = library.keyframes(id).unwrap().unwrap();
    assert_eq!(index.version, 1);
    assert_eq!(index.frames.len(), 3);
    assert_eq!(index.frames[1].reasons, [KeyframeReason::Click, KeyframeReason::Screenshot]);
    assert_eq!(index.dropped_near_duplicates, 3);
    let overview = library.overview(id).unwrap().unwrap();
    assert_eq!(overview.pages[0].keyframes, [1, 2, 3]);
    assert_eq!(library.keyframe_jpeg(id, 3).unwrap(), b"\xFF\xD8\xFFnot-really-pixelsc");
    assert_eq!(library.overview_jpeg(id, 1).unwrap(), JPEG);
    assert_eq!(library.get(id).unwrap().metadata.keyframes, Some(status));
}

#[test]
fn accessors_only_serve_indexed_numbers_from_derived_paths() {
    let (_dir, library) = library();
    let id = recording(&library, Some(KeyframesStatus::pending()));
    assert_eq!(library.keyframes(id).unwrap(), None);
    assert_eq!(library.overview(id).unwrap(), None);
    assert!(matches!(library.keyframe_jpeg(id, 1), Err(LibraryError::InvalidInput(_))));

    library.write_keyframes(id, &sample()).unwrap();
    // A tampered `file` field never redirects a read.
    let package = RecordingPackage::new(library.root(), id);
    let index_path = package.directory().join("keyframes").join("index.json");
    let mut index = read(index_path.clone());
    index["frames"][0]["file"] = json!("../metadata.json");
    std::fs::write(&index_path, serde_json::to_vec(&index).unwrap()).unwrap();
    assert_eq!(library.keyframe_jpeg(id, 1).unwrap(), b"\xFF\xD8\xFFnot-really-pixelsa");

    for missing in [0, 4] {
        let error = library.keyframe_jpeg(id, missing).unwrap_err();
        assert_eq!(error.to_string(), format!("invalid input: recording {id} has no key frame {missing} (it has 3)"));
    }
    let error = library.overview_jpeg(id, 2).unwrap_err();
    assert_eq!(error.to_string(), format!("invalid input: recording {id} has no overview page 2 (it has 1)"));

    // Unfinalized recordings stay invisible.
    let active = library
        .create_recording(NewRecording { title: "t".into(), source: "s".into(), audio: vec![] })
        .unwrap()
        .id();
    assert!(matches!(library.keyframes(active), Err(LibraryError::NotFound(_))));
}

#[test]
fn invalid_keyframes_are_rejected_without_writing_anything() {
    let (_dir, library) = library();
    let id = recording(&library, Some(KeyframesStatus::pending()));
    let package = RecordingPackage::new(library.root(), id);
    let before = std::fs::read(package.metadata()).unwrap();

    let mut not_jpeg = sample();
    not_jpeg.frames[1].jpeg = b"\x89PNG".to_vec();
    let mut bad_page = sample();
    bad_page.pages[0].keyframes = vec![1, 4];
    let mut bad_grid = sample();
    bad_grid.pages[0].jpeg = b"GIF89a".to_vec();
    for (invalid, message) in [
        (not_jpeg, "key frame 2 is not a JPEG image"),
        (bad_page, "overview page 1 lists key frame 4, which does not exist"),
        (bad_grid, "overview page 1 is not a JPEG image"),
    ] {
        let error = library.write_keyframes(id, &invalid).unwrap_err();
        assert_eq!(error.to_string(), format!("invalid input: {message}"));
        assert!(!package.directory().join("keyframes").exists());
        assert!(!package.directory().join("overview").exists());
        assert_eq!(std::fs::read(package.metadata()).unwrap(), before, "metadata unchanged");
    }
}

#[test]
fn a_failure_is_recorded_with_its_error() {
    let (_dir, library) = library();
    let id = recording(&library, Some(KeyframesStatus::pending()));
    library.set_keyframes_status(id, KeyframesStatus::failed("decoder crashed")).unwrap();
    let package = RecordingPackage::new(library.root(), id);
    assert_eq!(
        read(package.metadata())["keyframes"],
        json!({"status": "failed", "count": 0, "pages": 0, "error": "decoder crashed"}),
    );
    // Everything else in metadata.json is preserved.
    assert_eq!(read(package.metadata())["duration_ms"], 61_000);
}

#[test]
fn pending_left_by_an_interrupted_run_is_resolved_as_failed() {
    let (_dir, library) = library();
    let pending = recording(&library, Some(KeyframesStatus::pending()));
    let ready = recording(&library, Some(KeyframesStatus::pending()));
    library.write_keyframes(ready, &sample()).unwrap();
    let older = recording(&library, None);

    assert_eq!(library.resolve_interrupted_keyframes().unwrap(), [pending]);
    let status = library.get(pending).unwrap().metadata.keyframes.unwrap();
    assert_eq!(status.status, KeyframesState::Failed);
    assert_eq!(status.error.as_deref(), Some("key frame extraction was interrupted (the app closed before it finished)"));
    assert_eq!(library.get(ready).unwrap().metadata.keyframes.unwrap().status, KeyframesState::Ready);
    assert_eq!(library.get(older).unwrap().metadata.keyframes, None);
    assert!(library.resolve_interrupted_keyframes().unwrap().is_empty());
}
