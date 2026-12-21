//! Non-Windows `ffmpeg` frame decoding and image encoding.
//!
//! The Windows Media Foundation implementation is intentionally independent;
//! this backend uses one short-lived subprocess per requested frame so no
//! ffmpeg libraries or platform codecs are linked into the workspace.

#![cfg_attr(all(windows, test), allow(dead_code))]

use crate::{FrameFormat, Image, MAX_FRAME_WIDTH};
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

// Resolve the caller's path as a regular local file, not as FFmpeg URL syntax.
fn local_video(video: &Path) -> Result<PathBuf, String> {
    let path = fs::canonicalize(video)
        .map_err(|error| format!("cannot resolve local recording {}: {error}", video.display()))?;
    if !path.is_file() {
        return Err(format!("recording is not a regular file: {}", path.display()));
    }
    Ok(path)
}

/// Extracts one PNG or JPEG per requested media time, in request order.
pub fn extract(video: &Path, times_ms: &[u64], format: FrameFormat) -> Result<Vec<Vec<u8>>, String> {
    let video = local_video(video)?;
    times_ms.iter().map(|&time| extract_one(&video, time, format)).collect()
}

/// Decodes full-resolution top-down BGR images in request order.
pub fn decode<T: Clone + Send>(
    video: &Path,
    times_ms: &[u64],
    map: &(dyn Fn(Image) -> T + Sync),
) -> Result<Vec<T>, String> {
    let video = local_video(video)?;
    times_ms
        .iter()
        .map(|&time| {
            let args = decode_args(&video, time);
            let output = run_ffmpeg(&args, None)?;
            let (width, height) = parse_showinfo_size(&String::from_utf8_lossy(&output.stderr))?;
            image_from_raw(width, height, output.stdout).map(|image| map(image))
        })
        .collect()
}

/// JPEG of a tightly packed BGR image at its own size.
pub fn encode_jpeg(image: &Image, quality: f32) -> Result<Vec<u8>, String> {
    let args = encode_args(image, quality)?;
    let output = run_ffmpeg(&args, Some(&image.bgr))?;
    if output.stdout.is_empty() {
        return Err("ffmpeg produced no JPEG data".into());
    }
    Ok(output.stdout)
}

fn extract_one(video: &Path, time_ms: u64, format: FrameFormat) -> Result<Vec<u8>, String> {
    let output = run_ffmpeg(&extract_args(video, time_ms, format), None)?;
    if output.stdout.is_empty() {
        return Err(format!("ffmpeg produced no {:?} frame at {time_ms} ms", format));
    }
    Ok(output.stdout)
}

// With a keyframe seek that retains preroll, round presentation timestamps up
// to the next millisecond. At t=0 (the requested time after seeking) this
// selects the frame already on screen rather than the next one.
const ON_SCREEN_FRAME: &str = "fps=fps=1000:start_time=0:round=up";

fn base_args(video: &Path, time_ms: u64) -> Vec<OsString> {
    vec![
        OsString::from("-hide_banner"),
        OsString::from("-loglevel"),
        OsString::from("info"),
        OsString::from("-ss"),
        OsString::from(timestamp_seconds(time_ms)),
        OsString::from("-noaccurate_seek"),
        // Force the MP4 demuxer (not playlists) and disable external MOV data refs.
        OsString::from("-f"),
        OsString::from("mov"),
        OsString::from("-protocol_whitelist"),
        OsString::from("file"),
        OsString::from("-enable_drefs"),
        OsString::from("0"),
        OsString::from("-i"),
        video.as_os_str().to_owned(),
        OsString::from("-map"),
        OsString::from("0:v:0"),
        OsString::from("-frames:v"),
        OsString::from("1"),
    ]
}

fn decode_args(video: &Path, time_ms: u64) -> Vec<OsString> {
    let mut args = base_args(video, time_ms);
    args.extend([
        OsString::from("-vf"),
        OsString::from(format!("{ON_SCREEN_FRAME},showinfo")),
        OsString::from("-pix_fmt"),
        OsString::from("bgr24"),
        OsString::from("-f"),
        OsString::from("rawvideo"),
        OsString::from("pipe:1"),
    ]);
    args
}

fn extract_args(video: &Path, time_ms: u64, format: FrameFormat) -> Vec<OsString> {
    let mut args = base_args(video, time_ms);
    args.extend([
        OsString::from("-vf"),
        OsString::from(format!(
            "{ON_SCREEN_FRAME},scale=w='min({MAX_FRAME_WIDTH},iw)':h='max(1,trunc(ih*ow/iw))':flags=area"
        )),
        OsString::from("-f"),
        OsString::from("image2pipe"),
        OsString::from("-vcodec"),
        OsString::from(match format {
            FrameFormat::Png => "png",
            FrameFormat::Jpeg => "mjpeg",
        }),
    ]);
    if format == FrameFormat::Jpeg {
        args.extend([OsString::from("-q:v"), OsString::from("6")]);
    }
    args.push(OsString::from("pipe:1"));
    args
}

fn encode_args(image: &Image, quality: f32) -> Result<Vec<OsString>, String> {
    let quality = jpeg_quality(quality)?;
    let expected = frame_len(image.width, image.height)?;
    if image.bgr.len() != expected {
        return Err(format!(
            "BGR image has {} bytes, expected {expected} for {}x{}",
            image.bgr.len(), image.width, image.height
        ));
    }
    Ok(vec![
        OsString::from("-hide_banner"),
        OsString::from("-loglevel"),
        OsString::from("error"),
        OsString::from("-f"),
        OsString::from("rawvideo"),
        OsString::from("-pixel_format"),
        OsString::from("bgr24"),
        OsString::from("-video_size"),
        OsString::from(format!("{}x{}", image.width, image.height)),
        OsString::from("-i"),
        OsString::from("pipe:0"),
        OsString::from("-frames:v"),
        OsString::from("1"),
        OsString::from("-f"),
        OsString::from("image2pipe"),
        OsString::from("-vcodec"),
        OsString::from("mjpeg"),
        OsString::from("-q:v"),
        OsString::from(quality.to_string()),
        OsString::from("pipe:1"),
    ])
}

fn timestamp_seconds(ms: u64) -> String {
    let seconds = ms / 1_000;
    let millis = ms % 1_000;
    if millis == 0 {
        seconds.to_string()
    } else {
        format!("{seconds}.{millis:03}")
    }
}

/// ffmpeg's MJPEG scale runs from 2 (best) through 31 (worst).
fn jpeg_quality(quality: f32) -> Result<i32, String> {
    if !quality.is_finite() || !(0.0..=1.0).contains(&quality) {
        return Err("JPEG quality must be a finite number from 0.0 to 1.0".into());
    }
    Ok((31.0 - quality * 29.0).round().clamp(2.0, 31.0) as i32)
}

fn parse_showinfo_size(stderr: &str) -> Result<(u32, u32), String> {
    for line in stderr.lines().filter(|line| line.contains("showinfo")) {
        for token in line.split_whitespace() {
            let Some(size) = token.strip_prefix("s:") else { continue };
            let Some((width, height)) = size.split_once('x') else { continue };
            if let (Ok(width), Ok(height)) = (width.parse::<u32>(), height.parse::<u32>()) {
                if width > 0 && height > 0 {
                    return Ok((width, height));
                }
            }
        }
    }
    Err("ffmpeg did not report valid decoded frame dimensions".into())
}

fn frame_len(width: u32, height: u32) -> Result<usize, String> {
    if width == 0 || height == 0 {
        return Err("video frame has zero dimensions".into());
    }
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(3))
        .ok_or_else(|| "video frame dimensions are too large".to_string())
}

fn image_from_raw(width: u32, height: u32, bgr: Vec<u8>) -> Result<Image, String> {
    let expected = frame_len(width, height)?;
    if bgr.len() != expected {
        return Err(format!(
            "ffmpeg returned {} BGR bytes, expected {expected} for {width}x{height}",
            bgr.len()
        ));
    }
    Ok(Image { width, height, bgr })
}

fn run_ffmpeg(args: &[OsString], input: Option<&[u8]>) -> Result<Output, String> {
    run_ffmpeg_with(Path::new("ffmpeg"), args, input)
}

fn run_ffmpeg_with(program: &Path, args: &[OsString], input: Option<&[u8]>) -> Result<Output, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| spawn_error(program, error))?;
    if let Some(bytes) = input {
        let write = child.stdin.take().expect("piped ffmpeg stdin").write_all(bytes);
        if let Err(error) = write {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("cannot send raw frame to {}: {error}", program.display()));
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("cannot wait for {}: {error}", program.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{} exited with {}: {}",
            program.display(),
            output.status,
            stderr_tail(&output.stderr)
        ));
    }
    Ok(output)
}

fn spawn_error(program: &Path, error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::NotFound {
        format!(
            "ffmpeg is required for frame extraction on this platform; install ffmpeg and ensure it is on PATH ({}: {error})",
            program.display()
        )
    } else {
        format!("cannot start {}: {error}", program.display())
    }
}

fn stderr_tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "no diagnostics".into();
    }
    trimmed.chars().rev().take(4_000).collect::<Vec<_>>().into_iter().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameFormat, Image};
    use std::ffi::OsString;
    use std::path::Path;

    fn rendered(args: &[OsString]) -> String {
        args.iter().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn timestamps_are_exact_decimal_seconds_without_float_rounding() {
        assert_eq!(timestamp_seconds(0), "0");
        assert_eq!(timestamp_seconds(1), "0.001");
        assert_eq!(timestamp_seconds(1_500), "1.500");
        assert_eq!(timestamp_seconds(u64::MAX), "18446744073709551.615");
    }

    #[test]
    fn decode_and_extract_commands_select_one_video_frame_in_the_expected_format() {
        let video = Path::new("recording video.mp4");
        let decode = rendered(&decode_args(video, 1_500));
        assert!(decode.contains("-ss 1.500 -noaccurate_seek"), "{decode}");
        assert!(decode.contains("-f mov -protocol_whitelist file -enable_drefs 0 -i recording video.mp4"), "{decode}");
        assert!(decode.contains("showinfo"), "{decode}");
        assert!(decode.contains("-pix_fmt bgr24 -f rawvideo pipe:1"), "{decode}");
        assert!(decode.contains("-frames:v 1"), "{decode}");

        let png = rendered(&extract_args(video, 250, FrameFormat::Png));
        assert!(png.contains("-ss 0.250"), "{png}");
        assert!(png.contains("-f mov -protocol_whitelist file -enable_drefs 0 -i recording video.mp4"), "{png}");
        assert!(png.contains("min(1280,iw)"), "{png}");
        assert!(png.contains("-vcodec png"), "{png}");
        let jpeg = rendered(&extract_args(video, 250, FrameFormat::Jpeg));
        assert!(jpeg.contains("-vcodec mjpeg"), "{jpeg}");
        assert!(jpeg.contains("-q:v 6"), "{jpeg}");
    }

    #[test]
    fn jpeg_encoding_validates_quality_geometry_and_raw_bgr_input() {
        assert_eq!(jpeg_quality(0.0), Ok(31));
        assert_eq!(jpeg_quality(0.85), Ok(6));
        assert_eq!(jpeg_quality(1.0), Ok(2));
        assert!(jpeg_quality(-0.1).is_err());
        assert!(jpeg_quality(1.1).is_err());
        assert!(jpeg_quality(f32::NAN).is_err());

        let image = Image { width: 2, height: 1, bgr: vec![1, 2, 3, 4, 5, 6] };
        let args = rendered(&encode_args(&image, 0.85).unwrap());
        assert!(args.contains("-pixel_format bgr24"), "{args}");
        assert!(args.contains("-video_size 2x1"), "{args}");
        assert!(args.contains("-i pipe:0"), "{args}");
        let invalid = Image { width: 2, height: 2, bgr: vec![0; 3] };
        assert!(encode_args(&invalid, 0.85).is_err());
    }

    #[test]
    fn showinfo_dimensions_and_raw_frame_lengths_are_validated() {
        let log = concat!(
            "[Parsed_showinfo_0 @ 0x1] n:   0 pts:      0 pts_time:0       ",
            "fmt:bgr24 sar:1/1 s:1920x1080 i:P iskey:1 type:I checksum:ABC\n"
        );
        assert_eq!(parse_showinfo_size(log), Ok((1920, 1080)));
        assert!(parse_showinfo_size("ffmpeg produced no showinfo dimensions").is_err());
        assert!(parse_showinfo_size("s:0x1080").is_err());
        assert_eq!(
            image_from_raw(2, 1, vec![1, 2, 3, 4, 5, 6]).unwrap(),
            Image { width: 2, height: 1, bgr: vec![1, 2, 3, 4, 5, 6] }
        );
        assert!(image_from_raw(2, 2, vec![0; 6]).is_err());
    }

    #[test]
    fn a_missing_ffmpeg_reports_a_clear_install_error() {
        let missing = std::env::temp_dir().join(format!(
            "contextclip-no-ffmpeg-{}-definitely-missing",
            std::process::id()
        ));
        let error = run_ffmpeg_with(&missing, &[], None).unwrap_err();
        assert!(error.contains("ffmpeg is required"), "{error}");
        assert!(error.contains("install ffmpeg"), "{error}");
        assert!(error.contains("PATH"), "{error}");
    }
}
