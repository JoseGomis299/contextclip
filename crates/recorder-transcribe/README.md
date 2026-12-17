# recorder-transcribe

Local Whisper transcription for recordings, using the
[whisper.cpp](https://github.com/ggml-org/whisper.cpp) command-line tool
(`whisper-cli`). Audio never leaves the machine; no network service is used.

## Setup

1. Get `whisper-cli`:
   - download a Windows build from the whisper.cpp GitHub releases page
     (`whisper-bin-x64.zip`, or the BLAS/CUDA variants), or
   - build it: `cmake -B build && cmake --build build --config Release`
     (produces `build/bin/Release/whisper-cli.exe`).
2. Get a ggml model, for example with whisper.cpp's
   `models/download-ggml-model.cmd base` (or `.sh`), or from the
   `ggerganov/whisper.cpp` repository on Hugging Face. Multilingual models
   (`ggml-base.bin`, `ggml-small.bin`, ...) support language auto-detection;
   `.en` models are English-only.
3. Point the recorder at both files:

   ```powershell
   setx VIDEO_PROMPTING_WHISPER_CLI   "C:\tools\whisper\whisper-cli.exe"
   setx VIDEO_PROMPTING_WHISPER_MODEL "C:\tools\whisper\ggml-base.bin"
   ```

   or pass an explicit `WhisperConfig`. If either is missing,
   `transcribe` returns `TranscriptionStatus::Unavailable`; the recording is
   still finalized and simply has no transcript.

## How it works

`transcribe` reads the narration WAV (any rate, int or float, mono or
stereo), downmixes it to mono and resamples it to 16 kHz with a band-limited
windowed-sinc filter, writes a temporary 16-bit WAV and runs:

```text
whisper-cli -m <model> -f <tmp.wav> -oj -of <tmp/whisper> -l auto
```

The JSON output becomes a `Transcript` (the `recorder-library` type, re-exported
with `TranscriptSegment` and `AudioSource`, so it is stored with
`Library::write_transcript` as is) whose segment times are shifted by the
request's media-time origin; text is trimmed and empty segments are dropped.
A non-zero exit or exceeding `WhisperConfig::timeout` is a typed error with
the tail of whisper's stderr. Temporary files are removed afterwards.

## Tests

```sh
cargo test --manifest-path crates/recorder-transcribe/Cargo.toml
# real whisper.cpp run (skips when the env vars are unset):
cargo test --manifest-path crates/recorder-transcribe/Cargo.toml -- --ignored
```
