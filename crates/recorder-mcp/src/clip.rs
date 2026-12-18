//! Bounded MP4 video clips for `get_clip`.
//!
//! A clip is remuxed, not re-encoded: sample tables of the recording's classic
//! (non-fragmented) `video.mp4` are read, a keyframe-aligned range is selected
//! for every track, the selected samples are copied verbatim into a new
//! `mdat`, and a fresh `moov` with rewritten tables is appended.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};

/// Longest clip one `get_clip` call may return.
pub(crate) const MAX_CLIP_MS: u64 = 60_000;

const MAX_MOOV_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FTYP_BYTES: u64 = 1024 * 1024;
const MAX_SAMPLES: usize = 10_000_000;

pub(crate) struct ClipPlan {
    source: PathBuf,
    ftyp: Vec<u8>,
    moov: Vec<u8>,
    tracks: Vec<Track>,
    selections: Vec<Option<Range<usize>>>,
    mdat_data_size: u64,
    mdat_header_size: usize,
    /// Media time of the selected keyframe the clip starts at.
    pub from_ms: u64,
    /// End of the requested (and keyframe-aligned, at most 60 s) range.
    pub to_ms: u64,
    /// Actual duration of the generated MP4.
    pub duration_ms: u64,
    /// Exact size of the generated MP4 in bytes.
    pub bytes: u64,
}

#[derive(Clone, Copy)]
struct Sample {
    dts: u64,
    duration: u32,
    size: u32,
    offset: u64,
    comp: i64,
    desc: u32,
    sync: bool,
}

struct Track {
    handler: [u8; 4],
    timescale: u32,
    samples: Vec<Sample>,
    had_stss: bool,
    ctts_header: Option<[u8; 4]>,
}

struct Movie {
    timescale: u32,
    tracks: Vec<Track>,
}

struct BoxRef<'a> {
    kind: [u8; 4],
    payload: &'a [u8],
    raw: &'a [u8],
}

fn parse_boxes(data: &[u8]) -> Result<Vec<BoxRef<'_>>, String> {
    let mut boxes = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if data.len() - pos < 8 {
            return Err("truncated MP4 box header".into());
        }
        let size32 = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap());
        let kind: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
        let (size, header) = match size32 {
            0 => (data.len() - pos, 8usize),
            1 => {
                if data.len() - pos < 16 {
                    return Err("truncated MP4 box size".into());
                }
                let size = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().unwrap());
                (usize::try_from(size).map_err(|_| "MP4 box is too large")?, 16usize)
            }
            n => (n as usize, 8usize),
        };
        if size < header {
            return Err("invalid MP4 box size".into());
        }
        let end = pos.checked_add(size).ok_or("MP4 box size overflow")?;
        if end > data.len() {
            return Err("MP4 box exceeds its container".into());
        }
        boxes.push(BoxRef {
            kind,
            payload: &data[pos + header..end],
            raw: &data[pos..end],
        });
        pos = end;
    }
    Ok(boxes)
}

fn single_box(data: &[u8]) -> Result<BoxRef<'_>, String> {
    let mut boxes = parse_boxes(data)?;
    if boxes.len() != 1 {
        return Err("expected exactly one MP4 box".into());
    }
    Ok(boxes.remove(0))
}

fn child<'a>(boxes: &'a [BoxRef<'a>], kind: &[u8; 4]) -> Option<&'a BoxRef<'a>> {
    boxes.iter().find(|b| &b.kind == kind)
}

fn required<'a>(boxes: &'a [BoxRef<'a>], kind: &[u8; 4]) -> Result<&'a BoxRef<'a>, String> {
    child(boxes, kind).ok_or_else(|| format!("MP4 box is missing {}", String::from_utf8_lossy(kind)))
}

fn io_error(context: &str, error: std::io::Error) -> String {
    format!("{context}: {error}")
}

fn box_bytes(kind: &[u8; 4], payload: &[u8]) -> Result<Vec<u8>, String> {
    let size = u64::try_from(payload.len()).map_err(|_| "MP4 box is too large")? + 8;
    let size = u32::try_from(size).map_err(|_| "MP4 box exceeds 4 GB")?;
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    Ok(out)
}

fn read_box(file: &mut File, pos: u64, size: u64, limit: u64, what: &str) -> Result<Vec<u8>, String> {
    if size > limit {
        return Err(format!("{what} box is too large"));
    }
    let mut bytes = vec![0u8; usize::try_from(size).map_err(|_| format!("{what} box is too large"))?];
    file.seek(SeekFrom::Start(pos)).map_err(|e| io_error("cannot seek in MP4", e))?;
    file.read_exact(&mut bytes).map_err(|e| io_error("cannot read MP4", e))?;
    Ok(bytes)
}

fn scan_top_level(file: &mut File, file_len: u64) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut pos = 0u64;
    let mut ftyp = None;
    let mut moov = None;
    while pos < file_len {
        if file_len - pos < 8 {
            return Err("truncated MP4 box header".into());
        }
        let mut head = [0u8; 8];
        file.seek(SeekFrom::Start(pos)).map_err(|e| io_error("cannot seek in MP4", e))?;
        file.read_exact(&mut head).map_err(|e| io_error("cannot read MP4", e))?;
        let size32 = u32::from_be_bytes(head[0..4].try_into().unwrap());
        let kind: [u8; 4] = head[4..8].try_into().unwrap();
        let (size, header) = match size32 {
            0 => (file_len - pos, 8u64),
            1 => {
                if file_len - pos < 16 {
                    return Err("truncated MP4 box size".into());
                }
                let mut large = [0u8; 8];
                file.seek(SeekFrom::Start(pos + 8)).map_err(|e| io_error("cannot seek in MP4", e))?;
                file.read_exact(&mut large).map_err(|e| io_error("cannot read MP4", e))?;
                (u64::from_be_bytes(large), 16u64)
            }
            n => (u64::from(n), 8u64),
        };
        if size < header || size > file_len - pos {
            return Err("invalid MP4 box size".into());
        }
        match &kind {
            b"ftyp" => ftyp = Some(read_box(file, pos, size, MAX_FTYP_BYTES, "ftyp")?),
            b"moov" => moov = Some(read_box(file, pos, size, MAX_MOOV_BYTES, "moov")?),
            _ => {}
        }
        pos += size;
    }
    let moov = moov.ok_or("MP4 has no moov box")?;
    let ftyp = match ftyp {
        Some(ftyp) => ftyp,
        None => box_bytes(b"ftyp", b"isom\0\0\x02\0isomiso2mp41")?,
    };
    Ok((ftyp, moov))
}

fn parse_mvhd_timescale(payload: &[u8]) -> Result<u32, String> {
    if payload.len() < 4 {
        return Err("invalid mvhd box".into());
    }
    let timescale = match payload[0] {
        0 if payload.len() >= 16 => u32::from_be_bytes(payload[12..16].try_into().unwrap()),
        1 if payload.len() >= 24 => u32::from_be_bytes(payload[20..24].try_into().unwrap()),
        _ => return Err("invalid mvhd box".into()),
    };
    if timescale == 0 {
        return Err("MP4 movie timescale is zero".into());
    }
    Ok(timescale)
}

fn parse_mdhd_timescale(payload: &[u8]) -> Result<u32, String> {
    if payload.len() < 4 {
        return Err("invalid mdhd box".into());
    }
    let timescale = match payload[0] {
        0 if payload.len() >= 24 => u32::from_be_bytes(payload[12..16].try_into().unwrap()),
        1 if payload.len() >= 36 => u32::from_be_bytes(payload[20..24].try_into().unwrap()),
        _ => return Err("invalid mdhd box".into()),
    };
    if timescale == 0 {
        return Err("MP4 track timescale is zero".into());
    }
    Ok(timescale)
}

fn table_entries<'a>(payload: &'a [u8], entry_size: usize) -> Result<Vec<&'a [u8]>, String> {
    if payload.len() < 8 {
        return Err("truncated MP4 sample table".into());
    }
    let count = u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
    let body = count.checked_mul(entry_size).ok_or("MP4 sample table too large")?;
    let end = 8usize.checked_add(body).ok_or("MP4 sample table too large")?;
    if end > payload.len() {
        return Err("truncated MP4 sample table".into());
    }
    Ok((0..count).map(|i| &payload[8 + i * entry_size..8 + (i + 1) * entry_size]).collect())
}

fn parse_track(payload: &[u8], file_len: u64) -> Result<Track, String> {
    let children = parse_boxes(payload)?;
    let mdia = required(&children, b"mdia")?;
    let mdia_children = parse_boxes(mdia.payload)?;
    let mdhd = required(&mdia_children, b"mdhd")?;
    let timescale = parse_mdhd_timescale(mdhd.payload)?;
    let hdlr = required(&mdia_children, b"hdlr")?;
    if hdlr.payload.len() < 12 {
        return Err("invalid hdlr box".into());
    }
    let handler: [u8; 4] = hdlr.payload[8..12].try_into().unwrap();
    let minf = required(&mdia_children, b"minf")?;
    let minf_children = parse_boxes(minf.payload)?;
    let stbl = required(&minf_children, b"stbl")?;
    let stbl_children = parse_boxes(stbl.payload)?;
    required(&stbl_children, b"stsd")?;
    let stts = required(&stbl_children, b"stts")?;
    let stsc = required(&stbl_children, b"stsc")?;
    let stsz = required(&stbl_children, b"stsz")?;

    if stsz.payload.len() < 12 {
        return Err("invalid stsz box".into());
    }
    let constant_size = u32::from_be_bytes(stsz.payload[4..8].try_into().unwrap());
    let sample_count = u32::from_be_bytes(stsz.payload[8..12].try_into().unwrap()) as usize;
    if sample_count > MAX_SAMPLES {
        return Err("MP4 track has too many samples".into());
    }
    if sample_count == 0 {
        return Ok(Track { handler, timescale, samples: Vec::new(), had_stss: false, ctts_header: None });
    }
    let sizes: Vec<u32> = if constant_size != 0 {
        vec![constant_size; sample_count]
    } else {
        let body = sample_count.checked_mul(4).ok_or("stsz box too large")?;
        let end = 12usize.checked_add(body).ok_or("stsz box too large")?;
        if end > stsz.payload.len() {
            return Err("truncated stsz box".into());
        }
        (0..sample_count)
            .map(|i| u32::from_be_bytes(stsz.payload[12 + i * 4..16 + i * 4].try_into().unwrap()))
            .collect()
    };

    let mut durations = Vec::with_capacity(sample_count);
    for entry in table_entries(stts.payload, 8)? {
        let count = u32::from_be_bytes(entry[0..4].try_into().unwrap()) as usize;
        let delta = u32::from_be_bytes(entry[4..8].try_into().unwrap());
        if durations.len() + count > sample_count {
            return Err("stts sample count mismatch".into());
        }
        durations.extend(std::iter::repeat_n(delta, count));
    }
    if durations.len() != sample_count {
        return Err("stts sample count mismatch".into());
    }

    let mut comp = vec![0i64; sample_count];
    let ctts_header = match child(&stbl_children, b"ctts") {
        Some(box_) => {
            if box_.payload.len() < 4 {
                return Err("invalid ctts box".into());
            }
            let header: [u8; 4] = box_.payload[0..4].try_into().unwrap();
            let version = header[0];
            if version > 1 {
                return Err("unsupported ctts version".into());
            }
            let mut at = 0usize;
            for entry in table_entries(box_.payload, 8)? {
                let count = u32::from_be_bytes(entry[0..4].try_into().unwrap()) as usize;
                let raw = u32::from_be_bytes(entry[4..8].try_into().unwrap());
                let offset = if version == 0 { i64::from(raw) } else { i64::from(raw as i32) };
                if at + count > sample_count {
                    return Err("ctts sample count mismatch".into());
                }
                for slot in &mut comp[at..at + count] {
                    *slot = offset;
                }
                at += count;
            }
            if at != sample_count {
                return Err("ctts sample count mismatch".into());
            }
            Some(header)
        }
        None => None,
    };

    let stss = child(&stbl_children, b"stss");
    let had_stss = stss.is_some();
    let mut sync = vec![true; sample_count];
    if let Some(stss) = stss {
        sync.fill(false);
        for entry in table_entries(stss.payload, 4)? {
            let number = u32::from_be_bytes(entry[0..4].try_into().unwrap()) as usize;
            if number == 0 || number > sample_count {
                return Err("stss references a missing sample".into());
            }
            sync[number - 1] = true;
        }
    }

    let stsc_entries: Vec<(usize, u32, u32)> = table_entries(stsc.payload, 12)?
        .into_iter()
        .map(|entry| {
            (
                u32::from_be_bytes(entry[0..4].try_into().unwrap()) as usize,
                u32::from_be_bytes(entry[4..8].try_into().unwrap()),
                u32::from_be_bytes(entry[8..12].try_into().unwrap()),
            )
        })
        .collect();
    if stsc_entries.is_empty() || stsc_entries[0].0 != 1 {
        return Err("invalid stsc box".into());
    }
    let chunk_offsets: Vec<u64> = if let Some(stco) = child(&stbl_children, b"stco") {
        table_entries(stco.payload, 4)?
            .into_iter()
            .map(|entry| u64::from(u32::from_be_bytes(entry[0..4].try_into().unwrap())))
            .collect()
    } else if let Some(co64) = child(&stbl_children, b"co64") {
        table_entries(co64.payload, 8)?
            .into_iter()
            .map(|entry| u64::from_be_bytes(entry[0..8].try_into().unwrap()))
            .collect()
    } else {
        return Err("MP4 track has no chunk offset table".into());
    };
    let chunk_count = chunk_offsets.len();
    if chunk_count == 0 {
        return Err("MP4 track has no chunks".into());
    }

    let mut per_chunk = vec![0u32; chunk_count];
    let mut chunk_desc = vec![0u32; chunk_count];
    for (i, &(first, samples_per_chunk, desc)) in stsc_entries.iter().enumerate() {
        if first == 0 || first > chunk_count || samples_per_chunk == 0 {
            return Err("invalid stsc entry".into());
        }
        let end = stsc_entries.get(i + 1).map_or(chunk_count + 1, |entry| entry.0);
        if end <= first {
            return Err("stsc entries are not increasing".into());
        }
        let end = end.min(chunk_count + 1);
        for chunk in first..end {
            per_chunk[chunk - 1] = samples_per_chunk;
            chunk_desc[chunk - 1] = desc;
        }
    }
    if per_chunk.iter().any(|&count| count == 0) {
        return Err("stsc table does not cover every chunk".into());
    }

    let mut offsets = Vec::with_capacity(sample_count);
    let mut descs = Vec::with_capacity(sample_count);
    let mut sample_index = 0usize;
    for chunk in 0..chunk_count {
        let mut offset = chunk_offsets[chunk];
        for _ in 0..per_chunk[chunk] {
            if sample_index >= sample_count {
                return Err("chunk tables have more samples than stsz".into());
            }
            let size = u64::from(sizes[sample_index]);
            let end = offset.checked_add(size).ok_or("MP4 sample offset overflow")?;
            if end > file_len {
                return Err("MP4 sample points past the end of the file".into());
            }
            offsets.push(offset);
            descs.push(chunk_desc[chunk]);
            offset = end;
            sample_index += 1;
        }
    }
    if sample_index != sample_count {
        return Err("chunk tables have fewer samples than stsz".into());
    }

    let mut samples = Vec::with_capacity(sample_count);
    let mut dts = 0u64;
    for i in 0..sample_count {
        samples.push(Sample {
            dts,
            duration: durations[i],
            size: sizes[i],
            offset: offsets[i],
            comp: comp[i],
            desc: descs[i],
            sync: sync[i],
        });
        dts = dts.checked_add(u64::from(durations[i])).ok_or("MP4 sample time overflow")?;
    }
    Ok(Track { handler, timescale, samples, had_stss, ctts_header })
}

fn parse_movie(moov_raw: &[u8], file_len: u64) -> Result<Movie, String> {
    let moov = single_box(moov_raw)?;
    if &moov.kind != b"moov" {
        return Err("expected moov box".into());
    }
    let children = parse_boxes(moov.payload)?;
    if child(&children, b"mvex").is_some() {
        return Err("fragmented MP4 is not supported".into());
    }
    let mvhd = required(&children, b"mvhd")?;
    let timescale = parse_mvhd_timescale(mvhd.payload)?;
    let tracks = children
        .iter()
        .filter(|b| &b.kind == b"trak")
        .map(|trak| parse_track(trak.payload, file_len))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Movie { timescale, tracks })
}

fn select_video(track: &Track, start: usize, clip_start_ms: u64, clip_end_ms: u64) -> Result<Range<usize>, String> {
    let timescale = u128::from(track.timescale);
    let start_limit = u128::from(clip_start_ms) * timescale;
    let end_limit = u128::from(clip_end_ms) * timescale;
    let max_units = 60u128 * timescale;
    let mut end = start;
    let mut total = 0u128;
    for (i, sample) in track.samples.iter().enumerate().skip(start) {
        let duration = u128::from(sample.duration);
        if total + duration > max_units {
            break;
        }
        let sample_start = u128::from(sample.dts) * 1000;
        if i > start && (sample_start < start_limit || sample_start >= end_limit) {
            break;
        }
        if i == start && sample_start >= end_limit {
            break;
        }
        total += duration;
        end = i + 1;
    }
    if end == start {
        return Err("requested range has no decodable video frames".into());
    }
    Ok(start..end)
}

fn select_other(track: &Track, clip_start_ms: u64, clip_end_ms: u64) -> Option<Range<usize>> {
    let timescale = u128::from(track.timescale);
    let start_limit = u128::from(clip_start_ms) * timescale;
    let end_limit = u128::from(clip_end_ms) * timescale;
    let max_units = 60u128 * timescale;
    let mut start = None;
    let mut end = 0usize;
    let mut total = 0u128;
    for (i, sample) in track.samples.iter().enumerate() {
        if start.is_none() {
            if u128::from(sample.dts) * 1000 < start_limit {
                continue;
            }
            start = Some(i);
        }
        let duration = u128::from(sample.duration);
        if total + duration > max_units {
            break;
        }
        if u128::from(sample.dts) * 1000 >= end_limit {
            break;
        }
        total += duration;
        end = i + 1;
    }
    match start {
        Some(first) if end > first => Some(first..end),
        _ => None,
    }
}

impl ClipPlan {
    /// Validates the source, chooses the keyframe-aligned range and prepares
    /// the rewritten `moov`; sample bytes are read only when building.
    pub(crate) fn plan(video: &Path, from_ms: u64, to_ms: u64) -> Result<Self, String> {
        let mut file = File::open(video).map_err(|e| io_error("cannot open MP4", e))?;
        let file_len = file.metadata().map_err(|e| io_error("cannot stat MP4", e))?.len();
        let (ftyp, moov_raw) = scan_top_level(&mut file, file_len)?;
        let Movie { timescale: movie_timescale, tracks } = parse_movie(&moov_raw, file_len)?;
        let video_track = tracks
            .iter()
            .position(|track| &track.handler == b"vide")
            .ok_or("MP4 has no video track")?;
        let track = &tracks[video_track];
        if track.samples.is_empty() {
            return Err("MP4 video track is empty".into());
        }
        let video_timescale = u128::from(track.timescale);
        let mut start = None;
        for (i, sample) in track.samples.iter().enumerate() {
            if sample.sync && u128::from(sample.dts) * 1000 <= u128::from(from_ms) * video_timescale {
                start = Some(i);
            }
        }
        let start = start
            .or_else(|| track.samples.iter().position(|sample| sample.sync))
            .ok_or("MP4 video track has no keyframes")?;
        let clip_start_ms = (u128::from(track.samples[start].dts) * 1000 / video_timescale) as u64;
        if clip_start_ms >= to_ms {
            return Err("requested range has no decodable video frames".into());
        }
        let clip_end_ms = to_ms.min(clip_start_ms.saturating_add(MAX_CLIP_MS));
        if clip_end_ms <= clip_start_ms {
            return Err("requested range has no decodable video frames".into());
        }

        let mut selections: Vec<Option<Range<usize>>> = Vec::with_capacity(tracks.len());
        for (index, track) in tracks.iter().enumerate() {
            let selection = if index == video_track {
                Some(select_video(track, start, clip_start_ms, clip_end_ms)?)
            } else {
                select_other(track, clip_start_ms, clip_end_ms)
            };
            selections.push(selection);
        }

        let mut movie_duration = 0u64;
        let mut mdat_data_size = 0u64;
        let mut track_sizes = vec![0u64; tracks.len()];
        for (index, (track, selection)) in tracks.iter().zip(&selections).enumerate() {
            let Some(range) = selection else { continue };
            let samples = &track.samples[range.clone()];
            let total_units = samples
                .iter()
                .try_fold(0u128, |sum, sample| sum.checked_add(u128::from(sample.duration)))
                .ok_or("MP4 sample duration overflow")?;
            let converted = total_units
                .checked_mul(u128::from(movie_timescale))
                .ok_or("MP4 duration overflow")?
                / u128::from(track.timescale);
            let converted = u64::try_from(converted).map_err(|_| "MP4 duration overflow")?;
            movie_duration = movie_duration.max(converted);
            for sample in samples {
                track_sizes[index] = track_sizes[index]
                    .checked_add(u64::from(sample.size))
                    .ok_or("MP4 clip size overflow")?;
            }
            mdat_data_size = mdat_data_size
                .checked_add(track_sizes[index])
                .ok_or("MP4 clip size overflow")?;
        }
        if movie_duration == 0 {
            return Err("selected clip is empty".into());
        }

        let mdat_header_size = if mdat_data_size + 8 <= u64::from(u32::MAX) { 8 } else { 16 };
        let mut chunk_offsets = vec![None; tracks.len()];
        let mut offset = u64::try_from(ftyp.len()).map_err(|_| "MP4 clip size overflow")?
            .checked_add(mdat_header_size as u64)
            .ok_or("MP4 clip size overflow")?;
        for (index, selection) in selections.iter().enumerate() {
            if selection.is_some() {
                chunk_offsets[index] = Some(offset);
                offset = offset.checked_add(track_sizes[index]).ok_or("MP4 clip size overflow")?;
            }
        }
        let moov = rebuild_moov(
            &moov_raw,
            &tracks,
            &selections,
            &chunk_offsets,
            movie_timescale,
            movie_duration,
        )?;
        let mdat_total = u64::from(mdat_header_size as u32)
            .checked_add(mdat_data_size)
            .ok_or("MP4 clip size overflow")?;
        let bytes = u64::try_from(ftyp.len())
            .map_err(|_| "MP4 clip size overflow")?
            .checked_add(mdat_total)
            .and_then(|size| size.checked_add(u64::try_from(moov.len()).ok()?))
            .ok_or("MP4 clip size overflow")?;
        let duration_ms = (u128::from(movie_duration) * 1000 / u128::from(movie_timescale)) as u64;
        Ok(ClipPlan {
            source: video.to_path_buf(),
            ftyp,
            moov,
            tracks,
            selections,
            mdat_data_size,
            mdat_header_size,
            from_ms: clip_start_ms,
            to_ms: clip_end_ms,
            duration_ms,
            bytes,
        })
    }

    /// Builds the MP4 bytes (sample data copied verbatim from the source).
    pub(crate) fn build(&self) -> Result<Vec<u8>, String> {
        let data_start = self
            .ftyp
            .len()
            .checked_add(self.mdat_header_size)
            .ok_or("MP4 clip size overflow")?;
        let data_size = usize::try_from(self.mdat_data_size).map_err(|_| "MP4 clip is too large")?;
        let total = data_start
            .checked_add(data_size)
            .and_then(|len| len.checked_add(self.moov.len()))
            .ok_or("MP4 clip size overflow")?;
        if u64::try_from(total).ok() != Some(self.bytes) {
            return Err("MP4 clip size mismatch".into());
        }
        let mut out = Vec::new();
        out.try_reserve_exact(total).map_err(|_| "MP4 clip is too large")?;
        out.extend_from_slice(&self.ftyp);
        if self.mdat_header_size == 8 {
            out.extend_from_slice(&((8u64 + self.mdat_data_size) as u32).to_be_bytes());
        } else {
            out.extend_from_slice(&1u32.to_be_bytes());
        }
        out.extend_from_slice(b"mdat");
        if self.mdat_header_size == 16 {
            out.extend_from_slice(&(16u64 + self.mdat_data_size).to_be_bytes());
        }
        out.resize(data_start + data_size, 0);
        let mut file = File::open(&self.source).map_err(|e| io_error("cannot open MP4", e))?;
        let mut pos = data_start;
        for (track, selection) in self.tracks.iter().zip(&self.selections) {
            let Some(range) = selection else { continue };
            for sample in &track.samples[range.clone()] {
                let size = sample.size as usize;
                file.seek(SeekFrom::Start(sample.offset)).map_err(|e| io_error("cannot seek in MP4", e))?;
                file.read_exact(&mut out[pos..pos + size]).map_err(|e| io_error("cannot read MP4", e))?;
                pos += size;
            }
        }
        if pos != data_start + data_size {
            return Err("MP4 clip sample size mismatch".into());
        }
        out.extend_from_slice(&self.moov);
        if out.len() != total {
            return Err("MP4 clip size mismatch".into());
        }
        Ok(out)
    }
}

fn patch_duration(box_: &BoxRef<'_>, v0_offset: usize, v1_offset: usize, duration: u64) -> Result<Vec<u8>, String> {
    let mut payload = box_.payload.to_vec();
    if payload.len() < 4 {
        return Err("invalid MP4 header box".into());
    }
    match payload[0] {
        0 => {
            let duration = u32::try_from(duration).map_err(|_| "MP4 duration exceeds version 0 field")?;
            if payload.len() < v0_offset + 4 {
                return Err("invalid MP4 header box".into());
            }
            payload[v0_offset..v0_offset + 4].copy_from_slice(&duration.to_be_bytes());
        }
        1 => {
            if payload.len() < v1_offset + 8 {
                return Err("invalid MP4 header box".into());
            }
            payload[v1_offset..v1_offset + 8].copy_from_slice(&duration.to_be_bytes());
        }
        _ => return Err("unsupported MP4 header box version".into()),
    }
    box_bytes(&box_.kind, &payload)
}

fn rebuild_moov(
    moov_raw: &[u8],
    tracks: &[Track],
    selections: &[Option<Range<usize>>],
    chunk_offsets: &[Option<u64>],
    movie_timescale: u32,
    movie_duration: u64,
) -> Result<Vec<u8>, String> {
    let moov = single_box(moov_raw)?;
    if &moov.kind != b"moov" {
        return Err("expected moov box".into());
    }
    let children = parse_boxes(moov.payload)?;
    let mut payload = Vec::new();
    let mut track_index = 0usize;
    for child in &children {
        match &child.kind {
            b"mvhd" => payload.extend_from_slice(&patch_duration(child, 16, 24, movie_duration)?),
            b"trak" => {
                let track = tracks.get(track_index).ok_or("MP4 track count mismatch")?;
                let selection = selections.get(track_index).ok_or("MP4 track count mismatch")?;
                if let Some(range) = selection {
                    let offset = chunk_offsets[track_index].ok_or("MP4 track has no chunk offset")?;
                    payload.extend_from_slice(&rebuild_trak(
                        child,
                        track,
                        range,
                        offset,
                        movie_timescale,
                    )?);
                }
                track_index += 1;
            }
            _ => payload.extend_from_slice(child.raw),
        }
    }
    if track_index != tracks.len() {
        return Err("MP4 track count mismatch".into());
    }
    box_bytes(&moov.kind, &payload)
}

fn rebuild_trak(
    trak: &BoxRef<'_>,
    track: &Track,
    selection: &Range<usize>,
    chunk_offset: u64,
    movie_timescale: u32,
) -> Result<Vec<u8>, String> {
    let children = parse_boxes(trak.payload)?;
    let samples = &track.samples[selection.clone()];
    let total_units = samples
        .iter()
        .try_fold(0u128, |sum, sample| sum.checked_add(u128::from(sample.duration)))
        .ok_or("MP4 sample duration overflow")?;
    let tkhd_duration = total_units
        .checked_mul(u128::from(movie_timescale))
        .ok_or("MP4 duration overflow")?
        / u128::from(track.timescale);
    let tkhd_duration = u64::try_from(tkhd_duration).map_err(|_| "MP4 duration overflow")?;
    let mut payload = Vec::new();
    for child in &children {
        match &child.kind {
            b"tkhd" => payload.extend_from_slice(&patch_duration(child, 20, 28, tkhd_duration)?),
            // An edit list refers to the original media times; the clip starts
            // at a sync sample of the selected range, so it is dropped.
            b"edts" => {}
            b"mdia" => payload.extend_from_slice(&rebuild_mdia(
                child,
                track,
                selection,
                u64::try_from(total_units).map_err(|_| "MP4 duration overflow")?,
                chunk_offset,
            )?),
            _ => payload.extend_from_slice(child.raw),
        }
    }
    box_bytes(&trak.kind, &payload)
}

fn rebuild_mdia(
    mdia: &BoxRef<'_>,
    track: &Track,
    selection: &Range<usize>,
    duration_units: u64,
    chunk_offset: u64,
) -> Result<Vec<u8>, String> {
    let children = parse_boxes(mdia.payload)?;
    let mut payload = Vec::new();
    for child in &children {
        match &child.kind {
            b"mdhd" => payload.extend_from_slice(&patch_duration(child, 16, 24, duration_units)?),
            b"minf" => payload.extend_from_slice(&rebuild_minf(child, track, selection, chunk_offset)?),
            _ => payload.extend_from_slice(child.raw),
        }
    }
    box_bytes(&mdia.kind, &payload)
}

fn rebuild_minf(
    minf: &BoxRef<'_>,
    track: &Track,
    selection: &Range<usize>,
    chunk_offset: u64,
) -> Result<Vec<u8>, String> {
    let children = parse_boxes(minf.payload)?;
    let mut payload = Vec::new();
    for child in &children {
        match &child.kind {
            b"stbl" => payload.extend_from_slice(&rebuild_stbl(child, track, selection, chunk_offset)?),
            _ => payload.extend_from_slice(child.raw),
        }
    }
    box_bytes(&minf.kind, &payload)
}

fn rebuild_stbl(
    stbl: &BoxRef<'_>,
    track: &Track,
    selection: &Range<usize>,
    chunk_offset: u64,
) -> Result<Vec<u8>, String> {
    let children = parse_boxes(stbl.payload)?;
    let samples = &track.samples[selection.clone()];
    let mut payload = Vec::new();
    for child in &children {
        let replacement = match &child.kind {
            b"stts" => build_stts(samples)?,
            b"ctts" if track.ctts_header.is_some() => build_ctts(track.ctts_header.unwrap(), samples)?,
            b"stss" if track.had_stss => build_stss(samples)?,
            b"stsc" => build_stsc(samples)?,
            b"stsz" => build_stsz(samples)?,
            b"stco" | b"co64" => build_chunk_offset(chunk_offset)?,
            _ => child.raw.to_vec(),
        };
        payload.extend_from_slice(&replacement);
    }
    box_bytes(&stbl.kind, &payload)
}

fn build_stts(samples: &[Sample]) -> Result<Vec<u8>, String> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for sample in samples {
        match runs.last_mut() {
            Some((count, delta)) if *delta == sample.duration => {
                *count = count.checked_add(1).ok_or("stts run too long")?;
            }
            _ => runs.push((1, sample.duration)),
        }
    }
    let count = u32::try_from(runs.len()).map_err(|_| "too many stts entries")?;
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(&count.to_be_bytes());
    for (run, delta) in runs {
        payload.extend_from_slice(&run.to_be_bytes());
        payload.extend_from_slice(&delta.to_be_bytes());
    }
    box_bytes(b"stts", &payload)
}

fn build_ctts(header: [u8; 4], samples: &[Sample]) -> Result<Vec<u8>, String> {
    let version = header[0];
    if version > 1 {
        return Err("unsupported ctts version".into());
    }
    let mut runs: Vec<(u32, i64)> = Vec::new();
    for sample in samples {
        match runs.last_mut() {
            Some((count, offset)) if *offset == sample.comp => {
                *count = count.checked_add(1).ok_or("ctts run too long")?;
            }
            _ => runs.push((1, sample.comp)),
        }
    }
    let count = u32::try_from(runs.len()).map_err(|_| "too many ctts entries")?;
    let mut payload = header.to_vec();
    payload.extend_from_slice(&count.to_be_bytes());
    for (run, offset) in runs {
        payload.extend_from_slice(&run.to_be_bytes());
        let raw: u32 = if version == 0 {
            u32::try_from(offset).map_err(|_| "negative ctts offset in version 0")?
        } else {
            i32::try_from(offset).map_err(|_| "ctts offset out of range")? as u32
        };
        payload.extend_from_slice(&raw.to_be_bytes());
    }
    box_bytes(b"ctts", &payload)
}

fn build_stss(samples: &[Sample]) -> Result<Vec<u8>, String> {
    let sync: Vec<u32> = samples
        .iter()
        .enumerate()
        .filter(|(_, sample)| sample.sync)
        .map(|(index, _)| u32::try_from(index + 1).map_err(|_| "too many samples"))
        .collect::<Result<_, _>>()?;
    let count = u32::try_from(sync.len()).map_err(|_| "too many sync samples")?;
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(&count.to_be_bytes());
    for number in sync {
        payload.extend_from_slice(&number.to_be_bytes());
    }
    box_bytes(b"stss", &payload)
}

fn build_stsc(samples: &[Sample]) -> Result<Vec<u8>, String> {
    let first = samples.first().ok_or("empty sample selection")?;
    if samples.iter().any(|sample| sample.desc != first.desc) {
        return Err("MP4 track uses multiple sample descriptions".into());
    }
    let count = u32::try_from(samples.len()).map_err(|_| "too many samples")?;
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(&1u32.to_be_bytes());
    payload.extend_from_slice(&1u32.to_be_bytes());
    payload.extend_from_slice(&count.to_be_bytes());
    payload.extend_from_slice(&first.desc.to_be_bytes());
    box_bytes(b"stsc", &payload)
}

fn build_stsz(samples: &[Sample]) -> Result<Vec<u8>, String> {
    let count = u32::try_from(samples.len()).map_err(|_| "too many samples")?;
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(&count.to_be_bytes());
    for sample in samples {
        payload.extend_from_slice(&sample.size.to_be_bytes());
    }
    box_bytes(b"stsz", &payload)
}

fn build_chunk_offset(offset: u64) -> Result<Vec<u8>, String> {
    let mut payload = vec![0u8; 4];
    payload.extend_from_slice(&1u32.to_be_bytes());
    match u32::try_from(offset) {
        Ok(offset) => {
            payload.extend_from_slice(&offset.to_be_bytes());
            box_bytes(b"stco", &payload)
        }
        Err(_) => {
            payload.extend_from_slice(&offset.to_be_bytes());
            box_bytes(b"co64", &payload)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "recorder-mcp-clip-{}-{}-{name}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const VIDEO_TAG: u8 = 0x40;
    const AUDIO_TAG: u8 = 0x80;

    fn wrap(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        box_bytes(kind, payload).unwrap()
    }

    fn mvhd(timescale: u32, duration: u32) -> Vec<u8> {
        let mut payload = vec![0u8; 100];
        payload[12..16].copy_from_slice(&timescale.to_be_bytes());
        payload[16..20].copy_from_slice(&duration.to_be_bytes());
        payload[20..24].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        wrap(b"mvhd", &payload)
    }

    fn tkhd(track_id: u32, duration: u32) -> Vec<u8> {
        let mut payload = vec![0u8; 84];
        payload[12..16].copy_from_slice(&track_id.to_be_bytes());
        payload[20..24].copy_from_slice(&duration.to_be_bytes());
        wrap(b"tkhd", &payload)
    }

    fn mdhd(timescale: u32, duration: u32) -> Vec<u8> {
        let mut payload = vec![0u8; 32];
        payload[12..16].copy_from_slice(&timescale.to_be_bytes());
        payload[16..20].copy_from_slice(&duration.to_be_bytes());
        wrap(b"mdhd", &payload)
    }

    fn hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut payload = vec![0u8; 24];
        payload[8..12].copy_from_slice(handler);
        wrap(b"hdlr", &payload)
    }

    fn stts(durations: &[u32]) -> Vec<u8> {
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for &duration in durations {
            match runs.last_mut() {
                Some((count, delta)) if *delta == duration => *count += 1,
                _ => runs.push((1, duration)),
            }
        }
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for (count, delta) in runs {
            payload.extend_from_slice(&count.to_be_bytes());
            payload.extend_from_slice(&delta.to_be_bytes());
        }
        wrap(b"stts", &payload)
    }

    fn stss(numbers: &[u32]) -> Vec<u8> {
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&(numbers.len() as u32).to_be_bytes());
        for number in numbers {
            payload.extend_from_slice(&number.to_be_bytes());
        }
        wrap(b"stss", &payload)
    }

    fn ctts(version: u8, count: u32, offset: i32) -> Vec<u8> {
        let mut payload = vec![version, 0, 0, 0];
        payload.extend_from_slice(&1u32.to_be_bytes());
        payload.extend_from_slice(&count.to_be_bytes());
        payload.extend_from_slice(&(offset as u32).to_be_bytes());
        wrap(b"ctts", &payload)
    }

    fn stsc(chunks: &[u32]) -> Vec<u8> {
        let mut entries: Vec<(u32, u32, u32)> = Vec::new();
        for (index, &count) in chunks.iter().enumerate() {
            if entries.last().is_none_or(|last| last.1 != count) {
                entries.push((index as u32 + 1, count, 1));
            }
        }
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for (first, count, desc) in entries {
            payload.extend_from_slice(&first.to_be_bytes());
            payload.extend_from_slice(&count.to_be_bytes());
            payload.extend_from_slice(&desc.to_be_bytes());
        }
        wrap(b"stsc", &payload)
    }

    fn stsz(sizes: &[u32]) -> Vec<u8> {
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
        for size in sizes {
            payload.extend_from_slice(&size.to_be_bytes());
        }
        wrap(b"stsz", &payload)
    }

    fn stco(offsets: &[u32]) -> Vec<u8> {
        let mut payload = vec![0u8; 4];
        payload.extend_from_slice(&(offsets.len() as u32).to_be_bytes());
        for offset in offsets {
            payload.extend_from_slice(&offset.to_be_bytes());
        }
        wrap(b"stco", &payload)
    }

    fn chunk_counts(samples: usize, per_chunk: usize) -> Vec<u32> {
        let mut counts = Vec::new();
        let mut left = samples;
        while left > 0 {
            let count = left.min(per_chunk);
            counts.push(count as u32);
            left -= count;
        }
        counts
    }

    fn chunk_offsets(start: usize, counts: &[u32], sizes: &[u32]) -> Vec<u32> {
        let mut offsets = Vec::new();
        let mut at = start;
        let mut index = 0usize;
        for &count in counts {
            offsets.push(u32::try_from(at).unwrap());
            for _ in 0..count {
                at += sizes[index] as usize;
                index += 1;
            }
        }
        assert_eq!(index, sizes.len());
        offsets
    }

    fn sample_bytes(tag: u8, index: usize, size: u32) -> Vec<u8> {
        (0..size)
            .map(|byte| tag.wrapping_add((index as u8).wrapping_add(byte as u8)))
            .collect()
    }

    struct TrackSpec<'a> {
        handler: [u8; 4],
        track_id: u32,
        timescale: u32,
        durations: &'a [u32],
        sizes: &'a [u32],
        chunks: &'a [u32],
        chunk_offsets: &'a [u32],
        stss: Option<&'a [u32]>,
        ctts: Option<(u8, i32)>,
    }

    fn trak(spec: &TrackSpec<'_>) -> Vec<u8> {
        let duration: u32 = spec.durations.iter().sum();
        let mut stbl_payload = Vec::new();
        stbl_payload.extend_from_slice(&wrap(b"stsd", &[0u8; 8]));
        stbl_payload.extend_from_slice(&stts(spec.durations));
        if let Some(numbers) = spec.stss {
            stbl_payload.extend_from_slice(&stss(numbers));
        }
        if let Some((version, offset)) = spec.ctts {
            stbl_payload.extend_from_slice(&ctts(version, spec.durations.len() as u32, offset));
        }
        stbl_payload.extend_from_slice(&stsc(spec.chunks));
        stbl_payload.extend_from_slice(&stsz(spec.sizes));
        stbl_payload.extend_from_slice(&stco(spec.chunk_offsets));
        let stbl = wrap(b"stbl", &stbl_payload);
        let minf = wrap(b"minf", &stbl);
        let mut mdia_payload = mdhd(spec.timescale, duration);
        mdia_payload.extend_from_slice(&hdlr(&spec.handler));
        mdia_payload.extend_from_slice(&minf);
        let mdia = wrap(b"mdia", &mdia_payload);
        let mut trak_payload = tkhd(spec.track_id, duration * 1000 / spec.timescale);
        trak_payload.extend_from_slice(&mdia);
        wrap(b"trak", &trak_payload)
    }

    /// 10 fps video (100 ms frames, keyframe every 10 samples = 1 s) and
    /// 10 ms audio samples at 48 kHz, with the recorder's box layout.
    fn synthetic_mp4(
        video_samples: usize,
        audio_samples: usize,
        audio_ctts_version: u8,
        audio_ctts_offset: i32,
    ) -> Vec<u8> {
        let ftyp = wrap(b"ftyp", b"isom\0\0\0\0isomiso2mp41");
        let video_durations = vec![100u32; video_samples];
        let video_sizes: Vec<u32> = (0..video_samples).map(|i| 7 + (i % 5) as u32).collect();
        let audio_durations = vec![480u32; audio_samples];
        let audio_sizes: Vec<u32> = (0..audio_samples).map(|i| 5 + (i % 3) as u32).collect();
        let video_chunks = chunk_counts(video_samples, 10);
        let audio_chunks = chunk_counts(audio_samples, 100);
        let video_bytes: Vec<u8> =
            (0..video_samples).flat_map(|i| sample_bytes(VIDEO_TAG, i, video_sizes[i])).collect();
        let audio_bytes: Vec<u8> =
            (0..audio_samples).flat_map(|i| sample_bytes(AUDIO_TAG, i, audio_sizes[i])).collect();
        let data_start = ftyp.len() + 8;
        let video_offsets = chunk_offsets(data_start, &video_chunks, &video_sizes);
        let audio_offsets = chunk_offsets(data_start + video_bytes.len(), &audio_chunks, &audio_sizes);
        let sync: Vec<u32> = (0..video_samples).step_by(10).map(|i| i as u32 + 1).collect();
        let video_trak = trak(&TrackSpec {
            handler: *b"vide",
            track_id: 1,
            timescale: 1000,
            durations: &video_durations,
            sizes: &video_sizes,
            chunks: &video_chunks,
            chunk_offsets: &video_offsets,
            stss: Some(&sync),
            ctts: None,
        });
        let audio_trak = trak(&TrackSpec {
            handler: *b"soun",
            track_id: 2,
            timescale: 48_000,
            durations: &audio_durations,
            sizes: &audio_sizes,
            chunks: &audio_chunks,
            chunk_offsets: &audio_offsets,
            stss: None,
            ctts: Some((audio_ctts_version, audio_ctts_offset)),
        });
        let movie_duration = (video_samples as u32) * 100;
        let mut moov_payload = mvhd(1000, movie_duration);
        moov_payload.extend_from_slice(&video_trak);
        moov_payload.extend_from_slice(&audio_trak);
        let moov = wrap(b"moov", &moov_payload);
        let mdat_size = u32::try_from(8 + video_bytes.len() + audio_bytes.len()).unwrap();
        let mut file = ftyp;
        file.extend_from_slice(&mdat_size.to_be_bytes());
        file.extend_from_slice(b"mdat");
        file.extend_from_slice(&video_bytes);
        file.extend_from_slice(&audio_bytes);
        file.extend_from_slice(&moov);
        file
    }

    fn duration_at(box_: &BoxRef<'_>, offset: usize) -> u64 {
        assert_eq!(box_.payload[0], 0, "test reads version 0 headers");
        u32::from_be_bytes(box_.payload[offset..offset + 4].try_into().unwrap()) as u64
    }

    fn parse_output(path: &Path) -> (Vec<u8>, Movie) {
        let mut file = File::open(path).unwrap();
        let len = file.metadata().unwrap().len();
        let (_, moov_raw) = scan_top_level(&mut file, len).unwrap();
        let movie = parse_movie(&moov_raw, len).unwrap();
        (moov_raw, movie)
    }

    #[test]
    fn clip_selects_keyframe_aligned_video_and_matching_audio() {
        let dir = TempDir::new("aligned");
        let source = dir.0.join("source.mp4");
        fs::write(&source, synthetic_mp4(650, 6500, 0, 224)).unwrap();

        let plan = ClipPlan::plan(&source, 1500, 3500).unwrap();
        assert_eq!((plan.from_ms, plan.to_ms, plan.duration_ms), (1000, 3500, 2500));
        let clip = plan.build().unwrap();
        assert_eq!(clip.len() as u64, plan.bytes);
        let out = dir.0.join("clip.mp4");
        fs::write(&out, &clip).unwrap();

        let (moov_raw, movie) = parse_output(&out);
        assert_eq!(movie.timescale, 1000);
        assert_eq!(movie.tracks.len(), 2);
        let video = &movie.tracks[0];
        assert_eq!(video.handler, *b"vide");
        assert_eq!(video.samples.len(), 25);
        assert!(video.samples[0].sync);
        assert_eq!(video.samples.iter().filter(|sample| sample.sync).count(), 3);
        assert_eq!(video.samples.iter().map(|sample| sample.duration).sum::<u32>(), 2500);
        let audio = &movie.tracks[1];
        assert_eq!(audio.handler, *b"soun");
        assert_eq!(audio.samples.len(), 250);
        assert_eq!(audio.ctts_header.map(|header| header[0]), Some(0));
        assert!(audio.samples.iter().all(|sample| sample.comp == 224));
        assert_eq!(audio.samples.iter().map(|sample| sample.duration).sum::<u32>(), 120_000);

        let moov = single_box(&moov_raw).unwrap();
        let moov_children = parse_boxes(moov.payload).unwrap();
        assert_eq!(duration_at(required(&moov_children, b"mvhd").unwrap(), 16), 2500);
        let traks: Vec<_> = moov_children.iter().filter(|child| &child.kind == b"trak").collect();
        assert_eq!(traks.len(), 2);
        for (index, trak) in traks.iter().enumerate() {
            let children = parse_boxes(trak.payload).unwrap();
            assert_eq!(duration_at(required(&children, b"tkhd").unwrap(), 20), 2500);
            let mdia = required(&children, b"mdia").unwrap();
            let mdia_children = parse_boxes(mdia.payload).unwrap();
            let expected = if index == 0 { 2500 } else { 120_000 };
            assert_eq!(duration_at(required(&mdia_children, b"mdhd").unwrap(), 16), expected);
        }

        let ftyp_size = u32::from_be_bytes(clip[0..4].try_into().unwrap()) as usize;
        assert_eq!(&clip[4..8], b"ftyp");
        let mdat_data = &clip[ftyp_size + 8..];
        let video_sizes: Vec<u32> = (0..650).map(|i| 7 + (i % 5) as u32).collect();
        let expected_video: Vec<u8> =
            (10..35).flat_map(|i| sample_bytes(VIDEO_TAG, i, video_sizes[i])).collect();
        assert!(mdat_data.starts_with(&expected_video));
        let audio_sizes: Vec<u32> = (0..6500).map(|i| 5 + (i % 3) as u32).collect();
        let expected_audio: Vec<u8> =
            (100..350).flat_map(|i| sample_bytes(AUDIO_TAG, i, audio_sizes[i])).collect();
        let audio_start = expected_video.len();
        assert_eq!(&mdat_data[audio_start..audio_start + expected_audio.len()], &expected_audio[..]);

        let again = ClipPlan::plan(&out, 0, 2500).unwrap();
        assert_eq!((again.from_ms, again.to_ms, again.duration_ms), (0, 2500, 2500));
    }

    #[test]
    fn clip_caps_duration_at_sixty_seconds_and_keeps_signed_ctts() {
        let dir = TempDir::new("cap");
        let source = dir.0.join("source.mp4");
        fs::write(&source, synthetic_mp4(650, 6500, 1, -100)).unwrap();

        let plan = ClipPlan::plan(&source, 1000, 65000).unwrap();
        assert_eq!((plan.from_ms, plan.to_ms, plan.duration_ms), (1000, 61000, 60000));
        let clip = plan.build().unwrap();
        let out = dir.0.join("clip.mp4");
        fs::write(&out, &clip).unwrap();

        let (moov_raw, movie) = parse_output(&out);
        assert_eq!(movie.tracks[0].samples.len(), 600);
        assert_eq!(movie.tracks[0].samples.iter().filter(|sample| sample.sync).count(), 60);
        assert_eq!(movie.tracks[1].samples.len(), 6000);
        assert_eq!(movie.tracks[1].ctts_header.map(|header| header[0]), Some(1));
        assert!(movie.tracks[1].samples.iter().all(|sample| sample.comp == -100));
        let moov = single_box(&moov_raw).unwrap();
        let children = parse_boxes(moov.payload).unwrap();
        assert_eq!(duration_at(required(&children, b"mvhd").unwrap(), 16), 60_000);
    }

    #[test]
    fn malformed_sources_are_rejected_without_panicking() {
        let dir = TempDir::new("bad");
        let bad = dir.0.join("bad.mp4");
        fs::write(&bad, b"not an mp4").unwrap();
        assert!(ClipPlan::plan(&bad, 0, 1000).is_err());
        let missing = dir.0.join("missing.mp4");
        assert!(ClipPlan::plan(&missing, 0, 1000).is_err());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "needs VIDEO_PROMPTING_SAMPLE_MP4 pointing at a real MP4"]
    fn cuts_a_clip_from_a_real_mp4() {
        let source = PathBuf::from(
            std::env::var_os("VIDEO_PROMPTING_SAMPLE_MP4").expect("set VIDEO_PROMPTING_SAMPLE_MP4"),
        );
        let dir = TempDir::new("real");
        let plan = ClipPlan::plan(&source, 0, 1000).unwrap();
        assert!(plan.duration_ms > 0 && plan.duration_ms <= 60_000);
        let out = dir.0.join("clip.mp4");
        fs::write(&out, plan.build().unwrap()).unwrap();
        let pngs = recorder_frames::extract_frames(&out, &[200]).unwrap();
        assert_eq!(pngs.len(), 1);
        assert!(pngs[0].starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}
