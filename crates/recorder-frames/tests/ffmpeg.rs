//! Real FFmpeg smoke tests using only synthetic local recordings.
#![cfg(target_os = "linux")]

use recorder_frames::{FrameFormat, Image, decode_frames, encode_jpeg, extract_frames, extract_frames_with_format};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let output = Command::new("mktemp").arg("-d").output().expect("run mktemp");
        assert!(output.status.success());
        Self(PathBuf::from(String::from_utf8(output.stdout).unwrap().trim_end()))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("remove test scratch");
    }
}

fn synthetic_video(path: &Path) {
    let output = Command::new("ffmpeg")
        .args([
            "-nostdin", "-v", "error", "-f", "lavfi", "-i", "color=red:s=1360x34:r=2:d=0.5",
            "-f", "lavfi", "-i", "color=blue:s=1360x34:r=2:d=0.5", "-filter_complex_threads", "1",
            "-filter_complex", "[0:v][1:v]concat=n=2:v=1:a=0", "-r", "2", "-c:v", "mpeg4",
            "-threads", "1", "-f", "mp4",
        ])
        .arg(path)
        .output()
        .expect("these tests require ffmpeg on PATH");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

fn png_size(png: &[u8]) -> (u32, u32) {
    assert_eq!(&png[..16], b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR");
    (
        u32::from_be_bytes(png[16..20].try_into().unwrap()),
        u32::from_be_bytes(png[20..24].try_into().unwrap()),
    )
}

fn assert_jpeg(bytes: &[u8]) {
    assert!(bytes.len() > 4 && bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9]));
}

#[test]
fn decodes_the_frame_on_screen_and_extracts_scaled_png_and_jpeg_in_order() {
    let scratch = Scratch::new();
    let video = scratch.0.join("synthetic recording.mp4");
    synthetic_video(&video);

    let times = [750, 250, 500, 250];
    let bgr = decode_frames(&video, &times, &|image| {
        assert_eq!((image.width, image.height, image.bgr.len()), (1360, 34, 1360 * 34 * 3));
        <[u8; 3]>::try_from(&image.bgr[..3]).unwrap()
    })
    .unwrap();
    let [blue, red, blue_at_boundary, red_again] = bgr.as_slice() else {
        panic!("expected four images");
    };
    assert!(blue[0] > 240 && blue[2] < 10, "{blue:?}");
    assert!(red[2] > 240 && red[0] < 10, "{red:?}");
    assert_eq!(blue, blue_at_boundary);
    assert_eq!(red, red_again);

    let pngs = extract_frames(&video, &times).unwrap();
    assert_eq!(pngs.len(), times.len());
    for png in &pngs {
        assert_eq!(png_size(png), (1280, 32));
    }
    assert_eq!(pngs[0], pngs[2]);
    assert_eq!(pngs[1], pngs[3]);
    assert_ne!(pngs[0], pngs[1]);

    let jpegs = extract_frames_with_format(&video, &times, FrameFormat::Jpeg).unwrap();
    assert_eq!(jpegs.len(), times.len());
    for jpeg in &jpegs {
        assert_jpeg(jpeg);
    }
    assert_eq!(jpegs[0], jpegs[2]);
    assert_eq!(jpegs[1], jpegs[3]);
    assert_ne!(jpegs[0], jpegs[1]);
    assert!(extract_frames(&video, &[1000]).is_err());
}

#[test]
fn encodes_a_bgr_image_as_jpeg() {
    let encoded = encode_jpeg(&Image::filled(17, 9, [40, 100, 200]), 0.85).unwrap();
    assert_jpeg(&encoded);
}

#[test]
fn only_accepts_the_local_recording_not_a_playlist_or_protocol_url() {
    let scratch = Scratch::new();
    let video = scratch.0.join("synthetic.mp4");
    synthetic_video(&video);
    let playlist = scratch.0.join("not-a-recording.mp4");
    let contents = b"ffconcat version 1.0\nfile 'synthetic.mp4'\n";
    fs::write(&playlist, contents).unwrap();
    let url = PathBuf::from(format!("file:{}", video.display()));

    for (input, message) in [(&playlist, "ffmpeg exited with"), (&url, "cannot resolve local recording")] {
        let expected = format!("frame extraction failed: {message}");
        let error = extract_frames(input, &[0]).unwrap_err();
        assert!(error.starts_with(&expected), "{error}");
        let error = decode_frames(input, &[0], &|_| panic!("unexpected referenced frame")).unwrap_err();
        assert!(error.starts_with(&expected), "{error}");
    }
    assert_eq!(fs::read(&playlist).unwrap(), contents);
}

#[test]
fn empty_requests_do_not_need_a_video() {
    let missing = Path::new("no recording supplied.mp4");
    assert_eq!(extract_frames(missing, &[]), Ok(Vec::new()));
    assert_eq!(decode_frames(missing, &[], &|_| panic!("unexpected frame")), Ok(Vec::<()>::new()));
}
