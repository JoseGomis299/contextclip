use recorder_library::{RecordingId, RecordingPackage};
use std::path::Path;

#[test]
fn artifacts_live_together_under_the_recording_id() {
    let root = Path::new("library");
    let id: RecordingId = "0123456789abcdef0123456789abcdef".parse().unwrap();
    let package = RecordingPackage::new(root, id);
    let folder = root.join(id.to_string());

    assert_eq!(package.video(), folder.join("video.mp4"));
    assert_eq!(package.metadata(), folder.join("metadata.json"));
    assert_eq!(package.transcript(), folder.join("transcript.json"));
    assert_eq!(package.screenshots(), folder.join("screenshots"));
    assert_eq!(package.reviews(), folder.join("reviews"));
}

#[test]
fn a_client_cannot_supply_a_path_instead_of_a_recording_id() {
    for invalid in [
        "../private",
        r"..\private",
        r"C:\private",
        "0123456789abcdef0123456789abcdef:stream",
        "",
    ] {
        assert!(invalid.parse::<RecordingId>().is_err(), "{invalid:?}");
    }
}
