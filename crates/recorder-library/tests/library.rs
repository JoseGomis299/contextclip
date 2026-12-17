use recorder_library::{
    AudioSource, Finalization, HitKind, KeyMoment, Library, LibraryError, NewRecording, NewReview,
    PixelRegion, PruneOutcome, PrunePlan, RecordingId, RecordingPackage, Transcript, TranscriptSegment,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, UNIX_EPOCH};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nnot-really-pixels";

/// An isolated library root under the system temp directory, removed on drop.
struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "recorder-library-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn new_recording(title: &str) -> NewRecording {
    NewRecording {
        title: title.to_string(),
        source: "Monitor 1".to_string(),
        audio: vec![AudioSource::Microphone, AudioSource::System],
    }
}

fn finalization(seconds: u64) -> Finalization {
    Finalization {
        duration: Duration::from_secs(seconds),
        encoder: "test".to_string(),
        frames_written: 30 * seconds,
        frames_dropped: 0,
    }
}

fn finalized(library: &Library, title: &str) -> RecordingId {
    let id = library.create_recording(new_recording(title)).unwrap().id();
    library.finalize(id, finalization(5)).unwrap();
    id
}

fn review(summary: &str) -> NewReview {
    NewReview {
        summary: summary.to_string(),
        key_moments: vec![KeyMoment {
            at_ms: 4_000,
            note: "the dialog opens".to_string(),
        }],
        reviewer: "pi".to_string(),
    }
}

const CUTOFF_MS: u64 = 10_000;

fn age(library: &Library, id: RecordingId, finalized_at_ms: u64) -> RecordingPackage {
    let package = RecordingPackage::new(library.root(), id);
    let mut metadata = library.get(id).unwrap().metadata;
    metadata.created_at_ms = 1;
    metadata.finalized_at_ms = Some(finalized_at_ms);
    fs::write(package.metadata(), serde_json::to_vec(&metadata).unwrap()).unwrap();
    fs::write(package.video(), b"fixture media").unwrap();
    package
}

fn preview(root: &Path, protected: &[RecordingId]) -> std::io::Result<PrunePlan> {
    PrunePlan::preview(root, UNIX_EPOCH + Duration::from_millis(CUTOFF_MS), protected)
}

#[test]
fn prune_previews_only_valid_finalized_packages_strictly_before_cutoff() {
    let root = TempRoot::new();
    let lib = Library::open(root.path()).unwrap();
    let old = age(&lib, finalized(&lib, "old"), CUTOFF_MS - 1);
    let boundary = age(&lib, finalized(&lib, "boundary"), CUTOFF_MS);
    let young = age(&lib, finalized(&lib, "young"), CUTOFF_MS + 1);
    let active = age(&lib, finalized(&lib, "background processing"), 2);
    let notes = age(&lib, finalized(&lib, "notes"), 3);
    let reviewed = age(&lib, finalized(&lib, "reviewed"), 4);
    let invalid = age(&lib, finalized(&lib, "invalid"), 5);
    let sidecar = age(&lib, finalized(&lib, "invalid transcript"), 6);
    let unknown = lib.create_recording(new_recording("not finalized yet")).unwrap();
    let invalid_id = root.path().join("not-a-package");
    fs::create_dir(&invalid_id).unwrap();
    fs::write(invalid_id.join("metadata.json"), fs::read(old.metadata()).unwrap()).unwrap();
    fs::write(notes.directory().join("notes.txt"), b"keep me").unwrap();
    lib.append_review(reviewed.id(), review("keep review notes")).unwrap();
    fs::write(invalid.metadata(), fs::read(old.metadata()).unwrap()).unwrap();
    fs::write(sidecar.transcript(), b"not a recorder transcript").unwrap();

    let plan = preview(root.path(), &[active.id()]).unwrap();
    assert_eq!(plan.candidates().map(|m| (m.id, m.finalized_at_ms)).collect::<Vec<_>>(),
        [(old.id(), Some(CUTOFF_MS - 1))]);
    assert_eq!(fs::read(old.video()).unwrap(), b"fixture media");
    assert!(matches!(plan.apply(&[active.id()]).unwrap().as_slice(), [PruneOutcome::Removed(id)] if *id == old.id()));
    assert!(matches!(lib.get(old.id()), Err(LibraryError::NotFound(_))));
    assert!(!old.directory().exists());
    for retained in [boundary, young, active, notes.clone(), reviewed.clone(), invalid, sidecar.clone(), unknown] {
        assert!(retained.metadata().is_file(), "{}", retained.id());
    }
    assert_eq!(fs::read(notes.directory().join("notes.txt")).unwrap(), b"keep me");
    assert_eq!(lib.reviews(reviewed.id()).unwrap()[0].summary, "keep review notes");
    assert_eq!(fs::read(sidecar.transcript()).unwrap(), b"not a recorder transcript");
    assert!(invalid_id.is_dir());
}

#[test]
fn prune_rechecks_changes_and_never_adds_unpreviewed_packages() {
    let root = TempRoot::new();
    let lib = Library::open(root.path()).unwrap();
    let apply = age(&lib, finalized(&lib, "unchanged"), 2);
    let updated = age(&lib, finalized(&lib, "updated media"), 3);
    let noted = age(&lib, finalized(&lib, "new note"), 4);
    let active = age(&lib, finalized(&lib, "now protected"), 5);
    let plan = preview(root.path(), &[]).unwrap();
    assert_eq!(plan.candidates().map(|m| m.id).collect::<Vec<_>>(), [apply.id(), updated.id(), noted.id(), active.id()]);

    fs::write(updated.video(), b"new media after preview").unwrap();
    fs::write(noted.directory().join("note.txt"), b"new note after preview").unwrap();
    let unpreviewed = age(&lib, finalized(&lib, "not approved"), 6);
    assert!(matches!(plan.apply(&[active.id()]).unwrap().as_slice(), [
        PruneOutcome::Removed(a), PruneOutcome::Skipped(b), PruneOutcome::Skipped(c), PruneOutcome::Skipped(d)
    ] if (*a, *b, *c, *d) == (apply.id(), updated.id(), noted.id(), active.id())));
    assert_eq!(fs::read(updated.video()).unwrap(), b"new media after preview");
    assert_eq!(fs::read(noted.directory().join("note.txt")).unwrap(), b"new note after preview");
    assert_eq!(fs::read(active.video()).unwrap(), b"fixture media");
    assert_eq!(fs::read(unpreviewed.video()).unwrap(), b"fixture media");
}

#[cfg(any(windows, unix))]
#[test]
fn prune_never_traverses_a_linked_package_or_root() {
    fn link(target: &Path, name: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, name).unwrap();
        #[cfg(windows)]
        {
            let result = std::process::Command::new("cmd.exe")
                .args(["/C", "mklink", "/J"])
                .arg(name).arg(target).output().unwrap();
            assert!(result.status.success(), "{:?}", result);
        }
    }

    let temp = TempRoot::new();
    let root = temp.path().join("library");
    let outside = temp.path().join("outside");
    let lib = Library::open(&root).unwrap();
    let external = Library::open(&outside).unwrap();
    let linked = age(&external, finalized(&external, "outside"), 2);
    link(linked.directory(), &root.join(linked.id().to_string()));
    let old = age(&lib, finalized(&lib, "old"), 3);
    let alias = temp.path().join("alias");
    link(&root, &alias);
    assert!(preview(&alias, &[]).is_err());
    assert!(preview(&temp.path().join("missing"), &[]).is_err());
    assert!(!temp.path().join("missing").exists());
    let plan = preview(&root, &[]).unwrap();
    assert_eq!(plan.candidates().map(|m| m.id).collect::<Vec<_>>(), [old.id()]);

    let moved = temp.path().join("moved");
    fs::rename(old.directory(), &moved).unwrap();
    link(&moved, old.directory());
    assert!(matches!(plan.apply(&[]).unwrap().as_slice(), [PruneOutcome::Skipped(id)] if *id == old.id()));
    assert_eq!(fs::read(moved.join("video.mp4")).unwrap(), b"fixture media");
    assert_eq!(fs::read(linked.video()).unwrap(), b"fixture media");
}

#[test]
fn a_recording_still_in_progress_is_invisible() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let done = finalized(&library, "Finished demo");
    let in_progress = library
        .create_recording(new_recording("Ongoing capture"))
        .unwrap()
        .id();

    let listing = library.list().unwrap();
    let ids: Vec<_> = listing.recordings.iter().map(|r| r.id).collect();
    assert_eq!(ids, vec![done]);
    assert!(listing.warnings.is_empty(), "{:?}", listing.warnings);
    assert_eq!(library.latest().unwrap().map(|r| r.id), Some(done));
    assert!(matches!(
        library.get(in_progress),
        Err(LibraryError::NotFound(id)) if id == in_progress
    ));
    assert!(library.search("Ongoing", 10).unwrap().is_empty());
}

#[test]
fn latest_is_the_last_finalized_not_the_last_created_or_transcribed() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let first = library.create_recording(new_recording("first")).unwrap().id();
    let second = library.create_recording(new_recording("second")).unwrap().id();
    library.finalize(second, finalization(3)).unwrap();
    library.finalize(first, finalization(4)).unwrap();
    library
        .write_transcript(
            second,
            &Transcript {
                language: Some("es".to_string()),
                segments: vec![],
            },
        )
        .unwrap();
    let ongoing = library.create_recording(new_recording("third")).unwrap().id();

    let latest = library.latest().unwrap().unwrap();
    assert_eq!(latest.id, first);
    assert_eq!(latest.duration_ms, Some(4_000));
    let order: Vec<_> = library.list().unwrap().recordings.iter().map(|r| r.id).collect();
    assert_eq!(order, vec![first, second]);
    assert!(!order.contains(&ongoing));
}

#[test]
fn finalizing_twice_or_an_unknown_recording_is_rejected() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let id = finalized(&library, "once");
    assert!(matches!(
        library.finalize(id, finalization(1)),
        Err(LibraryError::AlreadyFinalized(other)) if other == id
    ));
    let unknown: RecordingId = "0123456789abcdef0123456789abcdef".parse().unwrap();
    assert!(matches!(
        library.finalize(unknown, finalization(1)),
        Err(LibraryError::NotFound(_))
    ));
    assert!(!root.path().join(unknown.to_string()).exists());
}

#[test]
fn reviews_append_in_order_and_survive_reopening() {
    let root = TempRoot::new();
    let id = {
        let library = Library::open(root.path()).unwrap();
        let id = finalized(&library, "review me");
        let first = library.append_review(id, review("first look")).unwrap();
        let second = library.append_review(id, review("second look")).unwrap();
        assert_eq!((first.number, second.number), (1, 2));
        id
    };

    let reopened = Library::open(root.path()).unwrap();
    let reviews = reopened.reviews(id).unwrap();
    let summaries: Vec<_> = reviews.iter().map(|r| r.summary.as_str()).collect();
    assert_eq!(summaries, vec!["first look", "second look"]);
    assert_eq!(reviews[0].key_moments[0].at_ms, 4_000);
    assert_eq!(reviews[0].reviewer, "pi");
    assert!(reviews[0].created_at_ms <= reviews[1].created_at_ms);

    let third = reopened.append_review(id, review("third look")).unwrap();
    assert_eq!(third.number, 3);
    assert_eq!(reopened.reviews(id).unwrap()[0].summary, "first look");
}

#[test]
fn a_recording_still_in_progress_cannot_be_reviewed() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let id = library.create_recording(new_recording("busy")).unwrap().id();
    assert!(matches!(
        library.append_review(id, review("too early")),
        Err(LibraryError::NotFound(_))
    ));
    library.finalize(id, finalization(2)).unwrap();
    assert!(library.reviews(id).unwrap().is_empty());
}

#[test]
fn reading_and_listing_never_create_a_review() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let id = finalized(&library, "quiet");

    library.get(id).unwrap();
    library.list().unwrap();
    library.latest().unwrap();
    library.transcript(id).unwrap();
    library.search("quiet", 10).unwrap();
    library.reviews(id).unwrap();

    assert!(library.reviews(id).unwrap().is_empty());
}

#[test]
fn search_finds_review_summaries_key_moments_transcripts_and_titles() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let id = finalized(&library, "Checkout walkthrough");
    library.append_review(id, review("Shows the Payment form failing")).unwrap();
    library
        .write_transcript(
            id,
            &Transcript {
                language: Some("en".to_string()),
                segments: vec![
                    TranscriptSegment {
                        start_ms: 1_000,
                        end_ms: 2_500,
                        source: AudioSource::Microphone,
                        text: "first we open the cart".to_string(),
                    },
                    TranscriptSegment {
                        start_ms: 7_250,
                        end_ms: 9_000,
                        source: AudioSource::System,
                        text: "the error toast appears".to_string(),
                    },
                ],
            },
        )
        .unwrap();

    let summary = library.search("payment", 10).unwrap();
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0].recording_id, id);
    assert_eq!(summary[0].kind, HitKind::ReviewSummary);
    assert_eq!(summary[0].media_time_ms, None);

    let spoken = library.search("ERROR toast", 10).unwrap();
    assert_eq!(spoken.len(), 1);
    assert_eq!(spoken[0].recording_id, id);
    assert_eq!(spoken[0].kind, HitKind::Transcript);
    assert_eq!(spoken[0].media_time_ms, Some(7_250));
    assert_eq!(spoken[0].text, "the error toast appears");

    let moment = library.search("dialog opens", 10).unwrap();
    assert_eq!(moment.len(), 1);
    assert_eq!(moment[0].kind, HitKind::KeyMoment);
    assert_eq!(moment[0].media_time_ms, Some(4_000));

    let title = library.search("walkthrough", 10).unwrap();
    assert_eq!(title.len(), 1);
    assert_eq!(title[0].kind, HitKind::Title);

    assert!(library.search("absent-term", 10).unwrap().is_empty());
    assert!(library.search("   ", 10).unwrap().is_empty());
    assert_eq!(library.search("e", 2).unwrap().len(), 2);
}

#[test]
fn search_limits_preserve_the_prefix_across_sources_and_recordings() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let older = finalized(&library, "match older");
    let newer = finalized(&library, "match newer");
    for (summary, notes) in [
        ("match first review", ["match first note", "match second note"]),
        ("match second review", ["unrelated note", "match third note"]),
    ] {
        library.append_review(newer, NewReview {
            summary: summary.into(),
            key_moments: notes.into_iter().zip([900, 600])
                .map(|(note, at_ms)| KeyMoment { at_ms, note: note.into() })
                .collect(),
            reviewer: "pi".into(),
        }).unwrap();
    }
    library.write_transcript(newer, &Transcript {
        language: None,
        segments: [(800, "match first spoken"), (200, "match second spoken")]
            .into_iter()
            .map(|(start_ms, text)| TranscriptSegment {
                start_ms, end_ms: start_ms + 100, source: AudioSource::Microphone, text: text.into(),
            })
            .collect(),
    }).unwrap();

    let expected = [
        (newer, HitKind::Title, None, None, "match newer"),
        (newer, HitKind::ReviewSummary, None, Some(1), "match first review"),
        (newer, HitKind::KeyMoment, Some(900), Some(1), "match first note"),
        (newer, HitKind::KeyMoment, Some(600), Some(1), "match second note"),
        (newer, HitKind::ReviewSummary, None, Some(2), "match second review"),
        (newer, HitKind::KeyMoment, Some(600), Some(2), "match third note"),
        (newer, HitKind::Transcript, Some(800), None, "match first spoken"),
        (newer, HitKind::Transcript, Some(200), None, "match second spoken"),
        (older, HitKind::Title, None, None, "match older"),
    ];
    for limit in 0..=expected.len() + 1 {
        let hits = library.search("MATCH", limit).unwrap();
        let actual: Vec<_> = hits.iter().map(|h| {
            (h.recording_id, h.kind, h.media_time_ms, h.review_number, h.text.as_str())
        }).collect();
        assert_eq!(actual, expected[..limit.min(expected.len())], "limit {limit}");
    }
}

#[test]
fn transcript_round_trips_and_is_absent_until_written() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let id = finalized(&library, "talk");
    assert_eq!(library.transcript(id).unwrap(), None);
    let transcript = Transcript {
        language: None,
        segments: vec![TranscriptSegment {
            start_ms: 0,
            end_ms: 900,
            source: AudioSource::Application,
            text: "hola".to_string(),
        }],
    };
    library.write_transcript(id, &transcript).unwrap();
    assert_eq!(library.transcript(id).unwrap(), Some(transcript));
}

#[test]
fn a_screenshot_keeps_its_media_time_and_region() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let id = library.create_recording(new_recording("shots")).unwrap().id();
    let region = PixelRegion {
        x: 10,
        y: 20,
        width: 300,
        height: 200,
    };

    let shot = library
        .add_screenshot(id, Duration::from_millis(15_000), region, PNG)
        .unwrap();
    assert_eq!(shot.number, 1);
    assert_eq!(shot.media_time_ms, 15_000);
    assert_eq!(shot.region, region);
    library.finalize(id, finalization(20)).unwrap();

    let details = library.get(id).unwrap();
    assert_eq!(details.screenshots, vec![shot.clone()]);
    assert_eq!(std::fs::read(&shot.image).unwrap(), PNG);
    assert!(shot.image.starts_with(root.path().join(id.to_string()).join("screenshots")));

    let second = library
        .add_screenshot(id, Duration::from_millis(18_000), region, PNG)
        .unwrap();
    assert_eq!(second.number, 2);
}

#[test]
fn a_screenshot_must_be_png_with_a_non_empty_region() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let id = library.create_recording(new_recording("bad shots")).unwrap().id();
    let region = PixelRegion {
        x: 0,
        y: 0,
        width: 0,
        height: 10,
    };
    assert!(matches!(
        library.add_screenshot(id, Duration::ZERO, region, PNG),
        Err(LibraryError::InvalidInput(_))
    ));
    let region = PixelRegion { width: 10, ..region };
    assert!(matches!(
        library.add_screenshot(id, Duration::ZERO, region, b"GIF89a"),
        Err(LibraryError::InvalidInput(_))
    ));
    library.finalize(id, finalization(1)).unwrap();
    assert!(library.get(id).unwrap().screenshots.is_empty());
}

#[test]
fn existing_screenshot_sidecar_does_not_acquire_new_pixels() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let package = library.create_recording(new_recording("stale")).unwrap();
    let shots = package.screenshots();
    std::fs::create_dir_all(&shots).unwrap();
    let stale = br#"{"number":1,"media_time_ms":99,"region":{"x":0,"y":0,"width":1,"height":1}}"#;
    std::fs::write(shots.join("1.json"), stale).unwrap();
    let region = PixelRegion {
        x: 1,
        y: 2,
        width: 3,
        height: 4,
    };

    let added = library.add_screenshot(package.id(), Duration::from_millis(500), region, PNG);

    assert_eq!(std::fs::read(shots.join("1.json")).unwrap(), stale);
    assert!(!shots.join("1.png").exists());
    let added = added.unwrap();
    assert_eq!(added.number, 2);
    assert_eq!(std::fs::read(&added.image).unwrap(), PNG);
}

#[test]
fn corrupt_review_does_not_hide_intact_summary() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let id = finalized(&library, "history");
    library.append_review(id, review("unique-summary here")).unwrap();
    let reviews_dir = root.path().join(id.to_string()).join("reviews");
    std::fs::write(reviews_dir.join("2.json"), b"{ truncated").unwrap();

    let hits = library.search("unique-summary", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].review_number, Some(1));
    assert!(matches!(library.reviews(id), Err(LibraryError::Corrupt { .. })));
}

#[cfg(windows)]
#[test]
fn windows_review_case_alias_does_not_stall_append() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let id = finalized(&library, "aliases");
    let reviews_dir = root.path().join(id.to_string()).join("reviews");
    std::fs::create_dir_all(&reviews_dir).unwrap();
    std::fs::write(reviews_dir.join("1.JSON"), b"alias bytes").unwrap();

    let (sender, receiver) = std::sync::mpsc::channel();
    let worker = library.clone();
    std::thread::spawn(move || {
        let _ = sender.send(worker.append_review(id, review("after alias")));
    });
    let appended = receiver
        .recv_timeout(Duration::from_secs(3))
        .expect("append_review stalled")
        .unwrap();

    assert_eq!(appended.number, 2);
    assert_eq!(std::fs::read(reviews_dir.join("1.JSON")).unwrap(), b"alias bytes");
}

#[test]
fn path_like_ids_are_rejected_before_reaching_the_library() {
    for invalid in [
        "../0123456789abcdef0123456789abcd",
        "0123456789ABCDEF0123456789ABCDEF",
        "0123456789abcdef0123456789abcdef/..",
        r"C:\0123456789abcdef0123456789abc",
    ] {
        assert!(invalid.parse::<RecordingId>().is_err(), "{invalid:?}");
    }
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let unknown: RecordingId = "ffffffffffffffffffffffffffffffff".parse().unwrap();
    assert!(matches!(library.get(unknown), Err(LibraryError::NotFound(_))));
    assert!(matches!(
        library.append_review(unknown, review("nothing")),
        Err(LibraryError::NotFound(_))
    ));
    assert!(!root.path().join(unknown.to_string()).exists());
}

#[test]
fn generated_ids_are_32_lowercase_hex_and_distinct() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let a = library.create_recording(new_recording("a")).unwrap();
    let b = library.create_recording(new_recording("b")).unwrap();
    assert_ne!(a.id(), b.id());
    let text = a.id().to_string();
    assert_eq!(text.len(), 32);
    assert_eq!(text.parse::<RecordingId>().unwrap(), a.id());
    assert_eq!(a.video(), root.path().join(&text).join("video.mp4"));
}

#[test]
fn a_corrupt_recording_is_reported_without_hiding_the_others() {
    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let older = finalized(&library, "older");
    let broken = library.create_recording(new_recording("broken")).unwrap();
    std::fs::write(broken.metadata(), b"{ not json").unwrap();
    let newer = finalized(&library, "newer");
    std::fs::create_dir(root.path().join("not-a-recording")).unwrap();

    let listing = library.list().unwrap();
    let ids: Vec<_> = listing.recordings.iter().map(|r| r.id).collect();
    assert_eq!(ids, vec![newer, older]);
    let flagged: Vec<_> = listing.warnings.iter().map(|w| w.entry.as_str()).collect();
    assert!(flagged.contains(&broken.id().to_string().as_str()), "{flagged:?}");
    assert!(flagged.contains(&"not-a-recording"), "{flagged:?}");
    assert_eq!(library.latest().unwrap().map(|r| r.id), Some(newer));
    assert_eq!(library.search("older", 10).unwrap().len(), 1);
}

#[test]
fn input_events_round_trip_and_stay_hidden_until_finalized() {
    use recorder_library::{InputEvent, InputEventKind, InputLog, MouseButtonKind};

    let root = TempRoot::new();
    let library = Library::open(root.path()).unwrap();
    let pkg = library.create_recording(new_recording("clicks and keys")).unwrap();
    let log = InputLog {
        events: vec![
            InputEvent { at_ms: 500, kind: InputEventKind::Click { button: MouseButtonKind::Left, x: 120, y: 240 } },
            InputEvent { at_ms: 900, kind: InputEventKind::Key { label: "Ctrl+S".into(), is_chord: true } },
        ],
    };
    library.write_events(pkg.id(), &log).unwrap();
    assert!(matches!(library.events(pkg.id()), Err(LibraryError::NotFound(_))));

    library.finalize(pkg.id(), finalization(10)).unwrap();
    let details = library.get(pkg.id()).unwrap();
    assert!(details.events_available);
    assert_eq!(library.events(pkg.id()).unwrap(), Some(log));
}
