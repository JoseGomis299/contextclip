//! Parsers for whisper.cpp JSON outputs:
//! - `whisper-cli -oj` (`parse_whisper_json`):
//!   `{ "params": { "language" }, "result": { "language" }, "transcription": [{ "offsets": { "from", "to" }, "text" }] }`
//!   with offsets in milliseconds relative to the start of the input file.
//! - `whisper-server` `verbose_json` / `json` (`parse_server_json`):
//!   `{ "language", "detected_language", "duration", "text", "segments": [{ "start", "end", "text" }] }`
//!   with segment timestamps in floating-point seconds.

use std::time::Duration;

use serde::Deserialize;

use crate::{AudioSource, TranscribeError, Transcript, TranscriptSegment};

#[derive(Deserialize)]
struct Output {
    #[serde(default)]
    params: Option<Language>,
    #[serde(default)]
    result: Option<Language>,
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

#[derive(Deserialize)]
struct RawServerOutput {
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    detected_language: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    segments: Option<Vec<ServerSegment>>,
}

#[derive(Deserialize)]
struct ServerSegment {
    start: f64,
    end: f64,
    text: String,
}

#[derive(Deserialize)]
#[serde(try_from = "RawServerOutput")]
struct ServerOutput {
    language: Option<String>,
    duration: Option<f64>,
    text: Option<String>,
    segments: Option<Vec<ServerSegment>>,
}

impl TryFrom<RawServerOutput> for ServerOutput {
    type Error = &'static str;

    fn try_from(raw: RawServerOutput) -> Result<Self, Self::Error> {
        if raw.segments.is_none() && raw.text.is_none() {
            return Err("missing field `segments` or `text`");
        }
        let detected = clean_language(raw.detected_language);
        let declared = clean_language(raw.language);
        Ok(Self {
            language: detected.or(declared),
            duration: raw.duration,
            text: raw.text,
            segments: raw.segments,
        })
    }
}

fn clean_language(lang: Option<String>) -> Option<String> {
    lang.and_then(|l| {
        let trimmed = l.trim();
        (!trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto")).then(|| trimmed.to_owned())
    })
}

fn secs_to_ms(secs: f64) -> u64 {
    if !secs.is_finite() || secs <= 0.0 {
        0
    } else {
        (secs * 1000.0).round() as u64
    }
}

/// Parses whisper.cpp CLI JSON, shifting segments by `media_origin`, trimming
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

/// Parses the JSON returned by `whisper-server` (`verbose_json` or `json`),
/// shifting segments by `media_origin`, trimming text and dropping empty
/// segments.
pub fn parse_server_json(
    json: &[u8],
    source: AudioSource,
    media_origin: Duration,
) -> Result<Transcript, TranscribeError> {
    let output: ServerOutput = serde_json::from_str(&String::from_utf8_lossy(json))?;
    let origin = u64::try_from(media_origin.as_millis()).unwrap_or(u64::MAX);
    let at = |secs: f64| origin.saturating_add(secs_to_ms(secs));

    let segments = match output.segments {
        Some(raw_segments) => raw_segments
            .into_iter()
            .filter_map(|segment| {
                let text = segment.text.trim();
                (!text.is_empty()).then(|| {
                    let start_ms = at(segment.start);
                    let end_ms = at(segment.end).max(start_ms);
                    TranscriptSegment { start_ms, end_ms, source, text: text.to_owned() }
                })
            })
            .collect(),
        None => {
            let text = output.text.as_deref().unwrap_or("").trim();
            if text.is_empty() {
                Vec::new()
            } else {
                let end_ms = origin.saturating_add(output.duration.map_or(0, secs_to_ms));
                vec![TranscriptSegment {
                    start_ms: origin,
                    end_ms,
                    source,
                    text: text.to_owned(),
                }]
            }
        }
    };
    Ok(Transcript { language: output.language, segments })
}
