# Recorder frames

Extracts PNG and JPEG frames from a recording's `video.mp4`, decodes BGR pixels for frame comparison and overview grids, and encodes BGR images as JPEG.

Windows uses Media Foundation and WIC. On Linux, put `ffmpeg` on `PATH` for frame extraction and JPEG encoding. The backend accepts a local MP4, not a URL or playlist, and disables external MOV/MP4 data references. Missing FFmpeg and failed extracts return errors rather than placeholder images.

`cargo test --locked -p recorder-frames` on Linux requires FFmpeg on `PATH`. The integration tests generate a synthetic MP4 and do not capture the desktop.
