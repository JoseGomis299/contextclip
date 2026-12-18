use recorder_capture::{pick_target, Recorder, RecordingOptions};
use std::{env, thread, time::Duration};

const USAGE: &str = "usage: recorder-capture [record <out.mp4> [seconds]]";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.as_slice() {
        [] => probe(),
        [mode, output, rest @ ..] if mode == "record" && rest.len() <= 1 => {
            let seconds = rest.first().map(|s| s.parse::<u64>()).transpose()?.unwrap_or(5);
            record(output, Duration::from_secs(seconds))
        }
        _ => Err(USAGE.into()),
    }
}

fn probe() -> Result<(), Box<dyn std::error::Error>> {
    match recorder_capture::pick_first_frame()? {
        None => println!("Cancelled; nothing captured."),
        Some(frame) => println!(
            "{}x{}: {} PNG bytes in memory; no file saved.",
            frame.width, frame.height, frame.png.len()
        ),
    }
    Ok(())
}

fn record(output: &str, length: Duration) -> Result<(), Box<dyn std::error::Error>> {
    let Some(target) = pick_target()? else {
        println!("Cancelled; nothing recorded.");
        return Ok(());
    };
    let recorder = Recorder::start(target, RecordingOptions::new(output))?;
    thread::sleep(length);
    let report = recorder.stop()?;
    println!(
        "{output}: {:?}, {} frames written, {} dropped, {}",
        report.duration, report.frames_written, report.frames_dropped, report.encoder
    );
    Ok(())
}
