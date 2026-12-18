//! Private, transient microphone dictation over a child's inherited pipes.

use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock, Weak};
use std::thread::{self, JoinHandle};

use recorder_audio::{AudioChunk, AudioEvent, AudioSource};
use serde::{Deserialize, Serialize};

const MAX_REQUEST: usize = 1024;
const MAX_PACKET_SAMPLES: usize = 32_768;
const MAX_SAMPLE_RATE: u32 = 384_000;
// Match the existing preview profile's ~4 s windows (5.12 s audio context).
const MAX_CHUNK_SECONDS: usize = 4;
// While one window is decoding, queue another. Keep the old 16 MiB PCM
// allocation ceiling and independently cap records (room for 1 ms packets).
const PCM_PACKETS: usize = 4096;
const PCM_SAMPLE_CAPACITY: u64 = 16 * 1024 * 1024 / size_of::<f32>() as u64;
const QUIET_MS: usize = 300;
const QUIET_PEAK: f32 = 0.008;
const MIC_ERROR: &str = "Microphone capture failed.";
const PCM_OVERFLOW: &str = "Dictation audio could not keep up.";
const DECODE_ERROR: &str = "Local dictation failed.";

#[derive(Deserialize)]
struct Request {
    action: Action,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Start,
    Pause,
    Close,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Record {
    Ready,
    Listening,
    Text { text: String },
    Paused,
    Error { message: &'static str },
    Closed,
}

impl Record {
    fn write(&self, out: &mut impl Write) -> io::Result<()> {
        serde_json::to_writer(&mut *out, self)?;
        out.write_all(b"\n")?;
        out.flush()
    }
}

enum Event {
    Action(Action),
    Text(String),
    Drained(Result<(), &'static str>),
    Fault,
}

// Capture callbacks and a failing writer must wake the controller without
// blocking. If the inbox is full it is already awake; it checks the fault
// before handling each queued event.
#[derive(Clone)]
struct Fault {
    message: Arc<OnceLock<&'static str>>,
    inbox: SyncSender<Event>,
}

impl Fault {
    fn signal(&self, message: &'static str) {
        if self.message.set(message).is_ok() {
            let _ = self.inbox.try_send(Event::Fault);
        }
    }
}

fn read_actions(mut input: impl BufRead, inbox: SyncSender<Event>) {
    let mut line = Vec::new();
    let mut oversized = false;
    while let Ok(bytes) = input.fill_buf() {
        if bytes.is_empty() {
            break;
        }
        let newline = bytes.iter().position(|&b| b == b'\n');
        let len = newline.unwrap_or(bytes.len());
        oversized |= len > MAX_REQUEST - line.len();
        if !oversized {
            line.extend_from_slice(&bytes[..len]);
        }
        input.consume(len + usize::from(newline.is_some()));
        if newline.is_some() {
            // Serde structs also accept positional arrays; only objects are commands.
            if !oversized
                && line.trim_ascii_start().starts_with(b"{")
                && let Ok(Request { action }) = serde_json::from_slice(&line)
            {
                let closed = matches!(action, Action::Close);
                if inbox.send(Event::Action(action)).is_err() || closed {
                    return;
                }
            }
            line.clear();
            oversized = false;
        }
    }
    let _ = inbox.send(Event::Action(Action::Close));
}

pub type AudioSink = Box<dyn Fn(AudioEvent) + Send + Sync>;
type PcmSender = SyncSender<Option<AudioChunk>>;

#[derive(Default)]
struct PcmBudget {
    sample_rate: AtomicU32,
    pending_frames: AtomicU64,
    sample_capacity: AtomicU64,
}

impl PcmBudget {
    fn reserve(&self, chunk: &AudioChunk) -> Result<(), &'static str> {
        // WASAPI fixes the mix format for one capture. Check the rate before
        // reserving so all pending frames are measured in the same units.
        let rate = chunk.sample_rate;
        if self.sample_rate.compare_exchange(0, rate, Ordering::Relaxed, Ordering::Relaxed)
            .is_err_and(|current| current != rate)
        {
            return Err(MIC_ERROR);
        }
        let frames = chunk.frames() as u64;
        if !try_charge(&self.pending_frames, frames, u64::from(rate) * MAX_CHUNK_SECONDS as u64) {
            return Err(PCM_OVERFLOW);
        }
        if !try_charge(&self.sample_capacity, chunk.samples.capacity() as u64, PCM_SAMPLE_CAPACITY) {
            self.pending_frames.fetch_sub(frames, Ordering::Relaxed);
            return Err(PCM_OVERFLOW);
        }
        Ok(())
    }

    fn release(&self, chunk: &AudioChunk) {
        self.pending_frames.fetch_sub(chunk.frames() as u64, Ordering::Relaxed);
        self.sample_capacity.fetch_sub(chunk.samples.capacity() as u64, Ordering::Relaxed);
    }
}

fn try_charge(counter: &AtomicU64, amount: u64, limit: u64) -> bool {
    let mut used = counter.load(Ordering::Relaxed);
    while amount <= limit.saturating_sub(used) {
        match counter.compare_exchange_weak(used, used + amount, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(current) => used = current,
        }
    }
    false
}

struct Turn<M> {
    mic: Option<M>,
    // Only the capture callback owns the sender. Pause drains until it has
    // been dropped, even if WASAPI's stop wait timed out before it retired.
    pcm: Weak<PcmSender>,
    decoder: JoinHandle<()>,
}

impl<M> Turn<M> {
    fn stop_capture(&mut self) {
        drop(self.mic.take());
    }
}

fn enqueue_pcm(event: AudioEvent, pcm: &PcmSender, budget: &PcmBudget, fault: &Fault) {
    if fault.message.get().is_some() {
        return;
    }
    let AudioEvent::Chunk(chunk) = event else {
        fault.signal(MIC_ERROR);
        return;
    };
    if chunk.source != AudioSource::Microphone
        || !(1..=MAX_SAMPLE_RATE).contains(&chunk.sample_rate)
        || chunk.channels == 0
        || !chunk.samples.len().is_multiple_of(usize::from(chunk.channels))
        || chunk.samples.len() > MAX_PACKET_SAMPLES
    {
        fault.signal(MIC_ERROR);
        return;
    }
    if chunk.samples.is_empty() {
        return;
    }
    // Never block a WASAPI callback on inference. A live source cannot wait
    // for the decoder without risking loss in the driver; fail visibly instead.
    if let Err(message) = budget.reserve(&chunk) {
        fault.signal(message);
        return;
    }
    match pcm.try_send(Some(chunk)) {
        Ok(()) => {}
        Err(TrySendError::Full(Some(packet))) => {
            budget.release(&packet);
            fault.signal(PCM_OVERFLOW);
        }
        Err(TrySendError::Disconnected(Some(packet))) => budget.release(&packet),
        Err(_) => unreachable!("capture sends only PCM packets"),
    }
}

/// Serve one child session. The injected microphone handle stops on Drop;
/// the decoder is prepared only on the first successful start and reused.
pub fn serve<M, D>(
    input: impl BufRead + Send + 'static,
    mut output: impl Write + Send + 'static,
    mut open_mic: impl FnMut(AudioSink) -> Result<M, ()>,
    mut prepare: impl FnMut() -> Result<D, ()>,
) -> io::Result<()>
where
    D: Fn(&[f32], u32, &AtomicBool) -> Result<String, ()> + Send + Sync + 'static,
{
    Record::Ready.write(&mut output)?;
    let (inbox, events) = mpsc::sync_channel(16);
    let (out, records) = mpsc::sync_channel::<Record>(16);
    let fault = Fault { message: Arc::new(OnceLock::new()), inbox: inbox.clone() };
    let writer_fault = fault.clone();
    let writer = thread::spawn(move || {
        for record in records {
            if let Err(error) = record.write(&mut output) {
                writer_fault.signal("Dictation output failed.");
                return Err(error);
            }
        }
        Ok(())
    });
    let actions = inbox.clone();
    // Explicit close must not wait for the owner to also close its stdin pipe.
    thread::spawn(move || read_actions(input, actions));

    let cancel = Arc::new(AtomicBool::new(false));
    let mut decoder = None;
    let mut turn: Option<Turn<M>> = None;
    let terminal_error = loop {
        let event = events.recv().expect("controller owns an inbox sender");
        if let Some(&error) = fault.message.get() {
            break Some(error);
        }
        let record = match event {
            Event::Action(Action::Close) => break None,
            Event::Action(Action::Start) if turn.is_none() => {
                if decoder.is_none() {
                    decoder = prepare().ok().map(Arc::new);
                }
                if let Some(decode) = decoder.clone() {
                    let (tx, rx) = mpsc::sync_channel(PCM_PACKETS);
                    let callback_pcm = Arc::new(tx);
                    let pcm = Arc::downgrade(&callback_pcm);
                    let callback_fault = fault.clone();
                    let budget = Arc::new(PcmBudget::default());
                    let callback_budget = budget.clone();
                    match open_mic(Box::new(move |event| {
                        enqueue_pcm(event, &callback_pcm, &callback_budget, &callback_fault);
                    })) {
                        Ok(mic) => {
                            let (tx, cancel) = (inbox.clone(), cancel.clone());
                            let worker = thread::spawn(move || {
                                let drained = transcribe(rx, &budget, &*decode, &cancel, &tx);
                                let _ = tx.send(Event::Drained(drained));
                            });
                            turn = Some(Turn { mic: Some(mic), pcm, decoder: worker });
                            Record::Listening
                        }
                        Err(()) => Record::Error { message: MIC_ERROR },
                    }
                } else {
                    Record::Error { message: "Local Whisper is unavailable." }
                }
            }
            Event::Action(Action::Pause) => {
                if let Some(turn) = &mut turn {
                    turn.stop_capture();
                }
                continue;
            }
            Event::Text(text) => Record::Text { text },
            Event::Drained(Err(error)) => break Some(error),
            Event::Drained(Ok(())) => {
                if let Some(turn) = turn.take() {
                    let _ = turn.decoder.join();
                }
                Record::Paused
            }
            Event::Action(Action::Start) | Event::Fault => continue,
        };
        match out.try_send(record) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => break Some("Dictation output could not keep up."),
            Err(TrySendError::Disconnected(_)) => break None,
        }
    };
    cancel.store(true, Ordering::Release);
    drop(events); // unblock a decoder or reader waiting to send
    if let Some(mut turn) = turn {
        // Wake a decoder waiting for PCM even if the capture callback is
        // still alive. A full queue or a disconnected sender already wakes it.
        if let Some(pcm) = turn.pcm.upgrade() {
            let _ = pcm.try_send(None);
        }
        turn.stop_capture();
        let _ = turn.decoder.join();
    }
    drop(decoder); // the model/server is gone before a terminal record is sent
    if let Some(message) = terminal_error {
        let _ = out.send(Record::Error { message });
    }
    let _ = out.send(Record::Closed);
    drop(out);
    writer.join().map_err(|_| io::Error::other("Dictation writer stopped."))?
}

fn transcribe(
    pcm: Receiver<Option<AudioChunk>>,
    budget: &PcmBudget,
    decode: &impl Fn(&[f32], u32, &AtomicBool) -> Result<String, ()>,
    cancel: &AtomicBool,
    events: &SyncSender<Event>,
) -> Result<(), &'static str> {
    let mut mono = Vec::new();
    let mut rate = 0;
    let mut heard_speech = false;
    let mut quiet = 0;
    let commit = |mono: &mut Vec<f32>, rate, heard_speech| {
        if heard_speech && !cancel.load(Ordering::Acquire) {
            let text = decode(mono, rate, cancel).map_err(|()| DECODE_ERROR)?;
            let text = text.trim();
            if !text.is_empty() && !cancel.load(Ordering::Acquire) {
                let _ = events.send(Event::Text(text.to_owned()));
            }
        }
        mono.clear();
        Ok(())
    };
    for packet in pcm {
        let Some(packet) = packet else { return Ok(()) };
        // The worker now owns this packet, even if it stalls decoding some of it.
        budget.release(&packet);
        if cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        rate = packet.sample_rate;
        let cap = rate as usize * MAX_CHUNK_SECONDS;
        let silence = (rate as usize * QUIET_MS).div_ceil(1000);
        let channels = usize::from(packet.channels);
        for frame in packet.samples.chunks_exact(channels) {
            let sample = frame.iter().sum::<f32>() / channels as f32;
            mono.push(sample);
            if sample.abs() > QUIET_PEAK {
                heard_speech = true;
                quiet = 0;
            } else {
                quiet += 1;
            }
            if quiet == silence || mono.len() == cap {
                commit(&mut mono, rate, heard_speech)?;
                if cancel.load(Ordering::Acquire) {
                    return Ok(());
                }
                heard_speech = false;
                quiet = 0;
            }
        }
    }
    commit(&mut mono, rate, heard_speech)
}

#[cfg(windows)]
pub fn run_stdio() {
    use std::time::{Duration, Instant};

    use recorder_audio::{AudioCapture, CaptureSource, shared_clock};
    use recorder_transcribe::{EngineProfile, WhisperEngine};

    let _ = serve(io::BufReader::new(io::stdin()), io::stdout(), |callback| {
        AudioCapture::start(&[CaptureSource::Microphone], shared_clock(Instant::now()), callback)
            .map_err(|_| ())
    }, || {
        let engine = WhisperEngine::from_env().map_err(|_| ())?;
        engine.config().check().map_err(|_| ())?;
        Ok(move |mono: &[f32], rate, cancel: &AtomicBool| {
            let transcript = engine.transcribe_pcm(
                mono, 1, rate, recorder_library::AudioSource::Microphone, Duration::ZERO,
                EngineProfile::Preview, Some(cancel),
            ).map_err(|_| ())?;
            Ok(transcript.into_iter().flat_map(|t| t.segments)
                .map(|s| s.text).collect::<Vec<_>>().join(" "))
        })
    });
}
