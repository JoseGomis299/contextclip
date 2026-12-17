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
3. Point the recorder at the files (and optionally a Silero VAD model):

   ```powershell
   setx VIDEO_PROMPTING_WHISPER_CLI       "C:\tools\whisper\whisper-cli.exe"
   setx VIDEO_PROMPTING_WHISPER_MODEL     "C:\tools\whisper\ggml-base.bin"
   setx VIDEO_PROMPTING_WHISPER_VAD_MODEL "C:\tools\whisper\ggml-silero-v6.2.0.bin"
   ```

   Restart the tray recorder after changing its environment (an already running
   process won't see variables set by `setx`). For variables left unset the
   recorder also looks in `%LOCALAPPDATA%\video-prompting\whisper\`. A
   `ggml-silero-*.bin` file in the same directory as the Whisper model is
   discovered automatically (and never chosen as the Whisper model); setting
   `VIDEO_PROMPTING_WHISPER_VAD_MODEL` overrides it. When `whisper-server.exe`
   is present next to `whisper-cli.exe` (as in official whisper.cpp releases),
   `WhisperEngine` keeps the model loaded across requests; otherwise it falls
   back transparently to `whisper-cli.exe`.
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
whisper-cli -m <model> -f <tmp.wav> -oj -of <tmp/whisper> -l auto -t <threads>
```

`<threads>` is half the logical CPUs, at least 4 (whisper-cli's own default)
and at most 12, never more than the machine has. Decoding is otherwise
whisper-cli's default (beam search 5, temperature fallback, flash attention,
which v1.9.2 already enables), so the text is unchanged.

Measured on this development machine (28 logical CPUs, whisper.cpp v1.9.2
CPU build, `ggml-tiny-q5_1.bin`, a 6.52 s synthetic Spanish sentence repeated
to 195.6 s; identical 450-word output in every run):

| whisper-cli on the 16 kHz WAV | wall time (3 runs) |
| --- | --- |
| default (`-t 4`) | 13.8, 11.9, 11.4 s |
| `-t 6` | 11.8, 10.7, 10.0 s |
| `-t 8` | 10.1, 10.3, 9.9 s |
| `-t 12` | 9.2, 9.4, 9.4 s |

`-t 16` was no faster than 12 (3.7/4.1 s vs 3.7/3.9 s on 65 s), and
`-nfa` was slower than the default flash attention (5.0/5.3 s vs 5.2/4.3 s).
`-p` (parallel processors) splits the audio and can change text at the
splits, so it is not used.

Normalization was roughly 8% of post-Stop time for a long recording
(extrapolating the default-thread whisper time above to 10 minutes): a 10-minute
48 kHz stereo WAV took 2.9–3.2 s (16-bit) and 3.1–3.7 s (float), about half in
hound's per-sample reader and half in the resampler's bounds-checked serial
sum. It now bulk-decodes packed 16-bit and float data (other formats still use
hound) and runs the in-range filter taps as an 8-lane dot product: 0.72–0.74 s
(16-bit) and 0.75–0.84 s (float); resampling alone fell from 1.41–1.45 s to
0.47–0.50 s (release builds). End to end, `transcribe` on the 195.6 s speech
as a 48 kHz stereo 16-bit WAV went from 13.9/13.8 s (and one 24.1 s outlier
under other load) to 11.2/10.8/10.5 s with the same text.

The JSON output becomes a `Transcript` (the `recorder-library` type, re-exported
with `TranscriptSegment` and `AudioSource`, so it is stored with
`Library::write_transcript` as is) whose segment times are shifted by the
request's media-time origin; text is trimmed and empty segments are dropped.
A missing output, non-zero exit, or exceeding `WhisperConfig::timeout` is a typed
error with the tail of whisper's stderr. Temporary files are removed afterwards.

## Persistent server, CUDA, and VAD

`WhisperEngine` keeps the model loaded across preview windows and the final
archive pass by launching the sibling `whisper-server` bound exclusively to
`127.0.0.1` on an OS-chosen ephemeral port behind a fresh 128-bit random
`--inference-path` per session. Requests are sent over loopback HTTP/1.1
`multipart/form-data` using `std::net::TcpStream` (no extra HTTP crate, no
external network calls). Per-request fields switch between `EngineProfile::Preview`
(`beam_size=1`, `best_of=1`, `temperature_inc=0.0`, `audio_ctx=256`) and
`EngineProfile::Final` (`beam_size=5`, `best_of=5`, `temperature_inc=0.2`,
`audio_ctx=0`) without reloading the model. If `whisper-server` is missing,
exits, times out, or returns an error, `WhisperEngine` reaps it, emits a
one-time `EngineNotice`, and transparently serves the request via `whisper-cli`.
Dropping `WhisperEngine` kills and reaps the server before returning.

When a Silero VAD model (`ggml-silero-*.bin`) is configured or discovered next
to the Whisper model, both `whisper-server` and `whisper-cli` receive
`--vad -vm <model>`, skipping silence while preserving input-relative segment
timestamps.

Measured on this development machine (28 logical CPUs, NVIDIA GeForce RTX 4070
Laptop GPU 8 GiB, driver 621.47, no system CUDA Toolkit installed; official
whisper.cpp v1.9.2 CPU and self-contained `cublas-12.4.0` builds,
`ggml-tiny-q5_1.bin`, `ggml-silero-v6.2.0.bin`, synthetic 16 kHz Spanish SAPI
WAVs: `4.5 s` speech and `57.47 s` audio with `13.48 s` speech / `43.99 s`
silence):

| Mode | Startup | 4.5 s Preview (3 runs) | 57.5 s Final (3 runs) |
| --- | --- | --- | --- |
| CPU `whisper-cli` (no VAD) | per run | 1003, 975, 965 ms | 1408, 1429, 1407 ms |
| CPU `whisper-cli` (Silero VAD) | per run | — | 1275, 1293, 1326 ms |
| CPU `whisper-server` (no VAD) | 607 ms | 341, 157, 170 ms | 1117, 1332, 1285 ms |
| CPU `whisper-server` (Silero VAD) | 540 ms | 364, 200, 181 ms | 977, 1169, 1151 ms |
| CUDA `whisper-cli` (no VAD) | per run | 855, 786, 824 ms | 1263, 1278, 1185 ms |
| CUDA `whisper-cli` (Silero VAD) | per run | — | 1134, 1127, 1083 ms |
| CUDA `whisper-server` (no VAD) | 584 ms | 286, 116, 100 ms | 1843, 731, 682 ms |
| CUDA `whisper-server` (Silero VAD) | 547 ms | 236, 179, 207 ms | 1174, 605, 759 ms |

`whisper-cublas-12.4.0-bin-x64.zip` bundles `ggml-cuda.dll`, `cublas64_12.dll`,
`cublasLt64_12.dll`, `cudart64_12.dll`, `nvblas64_12.dll`, and `nvrtc*.dll`
self-contained; verified with `PATH=C:\Windows\System32` only.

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
`LiveWhisper::start` uses an internal `WhisperEngine` (keeping `whisper-server`
loaded across windows when present, or falling back to `whisper-cli`), and
`LiveWhisper::start_with_engine` shares a caller-owned `Arc<WhisperEngine>` so
preview and post-Stop final transcription reuse one loaded model. Stop cancels
preview and its in-flight request; normal full-archive transcription runs
independently with its existing settings and can recover words dropped or split
by preview. `cancel` returns immediately; dropping the `LiveWhisper` handle
also waits for the worker, reaping any active subprocess and scratch directory
before the drop returns.

## Tests

```sh
cargo test --manifest-path crates/recorder-transcribe/Cargo.toml
# real whisper.cpp run (skips when the required env vars are unset):
cargo test --manifest-path crates/recorder-transcribe/Cargo.toml -- --ignored
```

To include the speech tests, also set `VIDEO_PROMPTING_TEST_SPEECH_WAV`
to a synthetic 16 kHz, 16-bit mono WAV containing at least four seconds of
speech. The preview test feeds PCM without opening a device and waits up to
60 s for real text, failing with the update it got instead (or a timeout
message); the final-path test prints its wall time and text (it accepts any
WAV, which is how the end-to-end numbers above were taken).

The normalization timing above comes from
`cargo test --release -p recorder-transcribe --test transcribe -- --ignored --nocapture times_normalizing`.
