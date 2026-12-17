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

   Restart the tray recorder after changing its environment (an already running
   process won't see variables set by `setx`). For variables left unset the
   recorder also looks in `%LOCALAPPDATA%\video-prompting\whisper\`.
   Library callers may pass an explicit `WhisperConfig`. If either file is missing,
   `transcribe` returns `TranscriptionStatus::Unavailable`; the recording is
   still finalized and simply has no transcript.

## How it works

After Stop the recorder finalizes the archive before transcription. It
tries the microphone narration first; without a narration WAV or if Whisper
returns no narration segments, it tries recorded loopback if available.
Audio-only system capture uses `system.wav`. Video's `loopback.wav` is a local
sidecar whose transcript source is Application for a selected window's
process tree or System for enabled monitor loopback. Loopback is never
labeled as microphone. Original recording and WAVs are retained even on failure.

`transcribe` reads the selected WAV (any rate, int or float, mono or
stereo), downmixes it to mono and resamples it to 16 kHz with a band-limited
windowed-sinc filter, writes a temporary 16-bit WAV and runs:

```text
whisper-cli -m <model> -f <tmp.wav> -oj -of <tmp/whisper> -l auto
```

The JSON output becomes a `Transcript` (the `recorder-library` type, re-exported
with `TranscriptSegment` and `AudioSource`, so it is stored with
`Library::write_transcript` as is) whose segment times are shifted by the
request's media-time origin; text is trimmed and empty segments are dropped.
A missing output, non-zero exit, or exceeding `WhisperConfig::timeout` is a typed
error with the tail of whisper's stderr. Temporary files are removed afterwards.

## Live preview

`LiveWhisper` takes borrowed PCM from the recorder's already selected audio
source. It does not open another audio device, upload anything, or write a
transcript into the archive. `try_push` never waits: it copies into a single
pending window while at most one other window is processed. If the worker
falls behind, preview drops incoming packets; recording audio is unaffected.
A gap, audio format change, or explicit pause boundary starts a fresh window.
Exactly silent windows are skipped, and incomplete windows are not flushed
on Stop. The latest result carries the original source and recording timestamps.
A missing installation or failed attempt ends preview for that session rather
than repeatedly relaunching the CLI.

This is best-effort partial text during capture, **not native streaming**.
The configured `whisper-cli` reloads the same local model for each roughly
four-second window; model and hardware determine the delay. Preview limits
Whisper to two threads and runs it at below-normal process priority on Windows.
No alternate engine or new service is required. Stop cancels preview and its
in-flight process; normal full-archive transcription runs independently with
its existing settings and can recover words dropped or split by preview.

## Tests

```sh
cargo test --manifest-path crates/recorder-transcribe/Cargo.toml
# real whisper.cpp run (skips when the required env vars are unset):
cargo test --manifest-path crates/recorder-transcribe/Cargo.toml -- --ignored
```

To include the preview smoke test, also set `VIDEO_PROMPTING_TEST_SPEECH_WAV`
to a synthetic 16 kHz, 16-bit mono WAV containing at least four seconds of
speech. This test feeds PCM without opening a device and requires real text
before cancelling the preview.
