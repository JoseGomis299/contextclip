//! Parser for the JSON written by `whisper-cli -oj`.
//!
//! Shape: `{ "params": { "language" }, "result": { "language" },
//! "transcription": [{ "offsets": { "from", "to" }, "text" }] }` with
//! offsets in milliseconds relative to the start of the input file.

use std::time::Duration;

use serde::Deserialize;

use crate::{AudioSource, TranscribeError, Transcript, TranscriptSegment};

#[derive(Deserialize)]
struct Output {
    #[serde(default)]
    params: Option<Language>,
    #[serde(default)]
    result: Option<Language>,
    #[serde(default)]
    transcription: Vec<Segment>,
}

#[derive(Deserialize)]
struct Language {
    #[serde(default)]
    language: Option<String>,
}

#[derive(Deserialize)]
struct Segment {
    offsets: Offsets,
    text: String,
}

#[derive(Deserialize)]
struct Offsets {
    from: i64,
    to: i64,
}

/// Parses whisper.cpp JSON, shifting segments by `media_origin`, trimming
/// text and dropping segments left empty.
pub fn parse_whisper_json(
    json: &[u8],
    source: AudioSource,
    media_origin: Duration,
) -> Result<Transcript, TranscribeError> {
    // whisper.cpp can split multi-byte characters across tokens.
    let output: Output = serde_json::from_str(&String::from_utf8_lossy(json))?;
    let detected = output.result.and_then(|r| r.language);
    let requested = output.params.and_then(|p| p.language).filter(|l| l != "auto");
    let language = detected.or(requested).filter(|l| !l.trim().is_empty());

    let origin = u64::try_from(media_origin.as_millis()).unwrap_or(u64::MAX);
    let at = |offset: i64| origin.saturating_add(offset.max(0) as u64);
    let segments = output
        .transcription
        .into_iter()
        .filter_map(|segment| {
            let text = segment.text.trim();
            (!text.is_empty()).then(|| TranscriptSegment {
                start_ms: at(segment.offsets.from),
                end_ms: at(segment.offsets.to),
                source,
                text: text.to_owned(),
            })
        })
        .collect();
    Ok(Transcript { language, segments })
}
