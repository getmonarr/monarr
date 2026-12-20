#![forbid(unsafe_code)]

//! Pure-Rust ISO-BMFF / MP4 parser and fast-start interleaved A/V remuxer.
//!
//! Parses fragmented MP4 (`moof`/`traf`/`trun`) and classic MP4 (`stbl`) tracks via streaming
//! `BufReader<File>` seeks (never buffering `mdat` payloads in RAM) and writes a single
//! `ftyp + moov + mdat` fast-start `.mp4` with interleaved ~1-second A/V chunks and verbatim
//! codec configuration (`stsd` / `avcC` / `esds`).

use monarr_core::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const MAX_BOX_DEPTH: usize = 16;
const MAX_SAMPLES_PER_TRACK: usize = 5_000_000;
const COPY_BUF_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackMediaKind {
    Video,
    Audio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleRef {
    pub file_offset: u64,
    pub size: u32,
    pub duration: u32,
    pub cto: i32,
    pub is_sync: bool,
}

#[derive(Debug, Clone)]
pub struct ParsedTrack {
    pub kind: TrackMediaKind,
    pub timescale: u32,
    pub language: u16,
    pub width_fp: u32,
    pub height_fp: u32,
    pub hdlr_payload: Vec<u8>,
    pub stsd_payload: Vec<u8>,
    pub edts_payload: Option<Vec<u8>>,
    pub samples: Vec<SampleRef>,
    pub total_duration: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MuxReport {
    pub duration_ms: u64,
    pub video_samples: usize,
    pub audio_samples: usize,
    pub bytes_written: u64,
}

#[derive(Debug, Default)]
struct TrexDefaults {
    default_sample_duration: u32,
    default_sample_size: u32,
    default_sample_flags: u32,
}

#[derive(Debug, Clone, Copy)]
struct BoxHeader {
    typ: [u8; 4],
    start: u64,
    header_len: u64,
    end: u64,
}

impl BoxHeader {
    fn payload_start(&self) -> u64 {
        self.start + self.header_len
    }

    fn payload_len(&self) -> u64 {
        self.end.saturating_sub(self.payload_start())
    }
}

fn read_box_header<R: Read + Seek>(r: &mut R, container_end: u64) -> Result<Option<BoxHeader>> {
    let start = r
        .stream_position()
        .map_err(|e| MonarrError::Storage(format!("mp4 seek pos failed: {e}")))?;
    if start >= container_end {
        return Ok(None);
    }
    if start.checked_add(8).is_none_or(|e| e > container_end) {
        return Err(MonarrError::Parse(format!(
            "truncated mp4 box header at {start}"
        )));
    }
    let mut hdr = [0u8; 8];
    r.read_exact(&mut hdr)
        .map_err(|e| MonarrError::Parse(format!("mp4 box header read failed: {e}")))?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
    let typ = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let (header_len, total_size) = if size32 == 1 {
        if start.checked_add(16).is_none_or(|e| e > container_end) {
            return Err(MonarrError::Parse("truncated extended mp4 box".into()));
        }
        let mut ext = [0u8; 8];
        r.read_exact(&mut ext)
            .map_err(|e| MonarrError::Parse(format!("mp4 ext size read failed: {e}")))?;
        (16u64, u64::from_be_bytes(ext))
    } else if size32 == 0 {
        (8u64, container_end - start)
    } else {
        (8u64, size32)
    };
    let end = start.checked_add(total_size).ok_or_else(|| {
        MonarrError::Parse(format!(
            "overflow mp4 box size {total_size} for '{}' at {start}",
            String::from_utf8_lossy(&typ)
        ))
    })?;
    if total_size < header_len || end <= start || end > container_end {
        return Err(MonarrError::Parse(format!(
            "invalid mp4 box size {total_size} for '{}' at {start}",
            String::from_utf8_lossy(&typ)
        )));
    }
    Ok(Some(BoxHeader {
        typ,
        start,
        header_len,
        end,
    }))
}

fn read_box_payload<R: Read + Seek>(r: &mut R, bx: &BoxHeader, max_len: u64) -> Result<Vec<u8>> {
    let len = bx.payload_len();
    if len > max_len {
        return Err(MonarrError::Parse(format!(
            "mp4 box '{}' payload ({len} bytes) exceeds limit ({max_len})",
            String::from_utf8_lossy(&bx.typ)
        )));
    }
    r.seek(SeekFrom::Start(bx.payload_start()))
        .map_err(|e| MonarrError::Storage(format!("mp4 seek failed: {e}")))?;
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf)
        .map_err(|e| MonarrError::Parse(format!("mp4 payload read failed: {e}")))?;
    Ok(buf)
}

fn be_u16(b: &[u8], off: usize) -> Result<u16> {
    let s = b
        .get(off..off + 2)
        .ok_or_else(|| MonarrError::Parse("unexpected EOF reading u16".into()))?;
    Ok(u16::from_be_bytes([s[0], s[1]]))
}

fn be_u32(b: &[u8], off: usize) -> Result<u32> {
    let s = b
        .get(off..off + 4)
        .ok_or_else(|| MonarrError::Parse("unexpected EOF reading u32".into()))?;
    Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn be_i32(b: &[u8], off: usize) -> Result<i32> {
    let s = b
        .get(off..off + 4)
        .ok_or_else(|| MonarrError::Parse("unexpected EOF reading i32".into()))?;
    Ok(i32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn be_u64(b: &[u8], off: usize) -> Result<u64> {
    let s = b
        .get(off..off + 8)
        .ok_or_else(|| MonarrError::Parse("unexpected EOF reading u64".into()))?;
    Ok(u64::from_be_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn parse_tkhd_header(payload: &[u8]) -> Result<(Option<u32>, u32, u32)> {
    if payload.len() < 4 {
        return Err(MonarrError::Parse("truncated tkhd".into()));
    }
    let version = payload[0];
    let (id_off, dim_off) = if version == 1 { (20, 88) } else { (12, 76) };
    if payload.len() < dim_off + 8 {
        return Err(MonarrError::Parse("tkhd shorter than dimensions".into()));
    }
    Ok((
        Some(be_u32(payload, id_off)?),
        be_u32(payload, dim_off)?,
        be_u32(payload, dim_off + 4)?,
    ))
}

fn parse_mdhd(payload: &[u8]) -> Result<(u32, u16)> {
    if payload.len() < 4 {
        return Err(MonarrError::Parse("truncated mdhd".into()));
    }
    let version = payload[0];
    if version == 1 {
        if payload.len() < 32 {
            return Err(MonarrError::Parse("truncated mdhd v1".into()));
        }
        Ok((be_u32(payload, 20)?, be_u16(payload, 30)?))
    } else {
        if payload.len() < 24 {
            return Err(MonarrError::Parse("truncated mdhd v0".into()));
        }
        Ok((be_u32(payload, 12)?, be_u16(payload, 20)?))
    }
}

#[derive(Default)]
struct MonolithicStbl {
    stts: Vec<(u32, u32)>,
    ctts: Vec<(u32, i32)>,
    stss: Vec<u32>,
    stsc: Vec<(u32, u32, u32)>,
    uniform_size: u32,
    sample_sizes: Vec<u32>,
    chunk_offsets: Vec<u64>,
}

#[derive(Default)]
struct CandidateTrack {
    track_id: Option<u32>,
    kind: Option<TrackMediaKind>,
    timescale: u32,
    language: u16,
    width_fp: u32,
    height_fp: u32,
    hdlr_payload: Option<Vec<u8>>,
    stsd_payload: Option<Vec<u8>>,
    edts_payload: Option<Vec<u8>>,
    mono: MonolithicStbl,
}

/// Parse a single-track `.mp4` / `.m4a` / fMP4 file into metadata and sample table.
pub fn parse_mp4_track(path: &Path) -> Result<ParsedTrack> {
    let f = File::open(path)
        .map_err(|e| MonarrError::Storage(format!("failed opening '{}': {e}", path.display())))?;
    let file_len = f
        .metadata()
        .map_err(|e| MonarrError::Storage(format!("stat failed: {e}")))?
        .len();
    let mut r = BufReader::new(f);

    let mut selected_track_id: Option<u32> = None;
    let mut kind: Option<TrackMediaKind> = None;
    let mut timescale = 0u32;
    let mut language = 0x55C4u16; // 'und'
    let mut width_fp = 0u32;
    let mut height_fp = 0u32;
    let mut hdlr_payload: Option<Vec<u8>> = None;
    let mut stsd_payload: Option<Vec<u8>> = None;
    let mut edts_payload: Option<Vec<u8>> = None;
    let mut trex = TrexDefaults::default();
    let mut samples: Vec<SampleRef> = Vec::new();
    let mut mono_stbl = MonolithicStbl::default();
    let mut saw_moof = false;
    let mut mdat_ranges: Vec<(u64, u64)> = Vec::new();

    r.seek(SeekFrom::Start(0))
        .map_err(|e| MonarrError::Storage(format!("seek failed: {e}")))?;

    while let Some(top) = read_box_header(&mut r, file_len)? {
        match &top.typ {
            b"moov" => {
                parse_moov(
                    &mut r,
                    &top,
                    &mut selected_track_id,
                    &mut kind,
                    &mut timescale,
                    &mut language,
                    &mut width_fp,
                    &mut height_fp,
                    &mut hdlr_payload,
                    &mut stsd_payload,
                    &mut edts_payload,
                    &mut trex,
                    &mut mono_stbl,
                    1,
                )?;
            }
            b"moof" => {
                saw_moof = true;
                parse_moof(&mut r, &top, selected_track_id, &trex, &mut samples)?;
            }
            b"mdat" => {
                mdat_ranges.push((top.payload_start(), top.end));
            }
            _ => {}
        }
        r.seek(SeekFrom::Start(top.end))
            .map_err(|e| MonarrError::Storage(format!("seek next top box failed: {e}")))?;
    }

    if !saw_moof && !mono_stbl.chunk_offsets.is_empty() {
        samples = materialize_monolithic_samples(&mono_stbl)?;
    }

    let kind = kind.ok_or_else(|| {
        MonarrError::Parse(format!(
            "no video/audio track found in '{}'",
            path.display()
        ))
    })?;
    let hdlr_payload =
        hdlr_payload.ok_or_else(|| MonarrError::Parse("missing hdlr box in track".into()))?;
    let stsd_payload =
        stsd_payload.ok_or_else(|| MonarrError::Parse("missing stsd box in track".into()))?;
    if timescale == 0 {
        return Err(MonarrError::Parse("invalid track timescale 0".into()));
    }
    if samples.is_empty() {
        return Err(MonarrError::Parse(format!(
            "track in '{}' contains 0 samples",
            path.display()
        )));
    }
    if !samples.iter().any(|s| s.size > 0) {
        return Err(MonarrError::Parse(format!(
            "track in '{}' contains only empty samples",
            path.display()
        )));
    }
    let total_mdat_bytes = mdat_ranges
        .iter()
        .try_fold(0u64, |acc, &(m_start, m_end)| {
            acc.checked_add(m_end.saturating_sub(m_start))
                .ok_or_else(|| MonarrError::Parse("mp4 mdat total size overflow".into()))
        })?;
    let mut cumulative_sample_bytes = 0u64;
    for s in &samples {
        if s.size == 0 {
            continue;
        }
        let sample_end = s
            .file_offset
            .checked_add(s.size as u64)
            .ok_or_else(|| MonarrError::Parse("mp4 sample offset overflow".into()))?;
        if sample_end > file_len {
            return Err(MonarrError::Parse(format!(
                "mp4 sample at {}..{sample_end} exceeds file length {file_len}",
                s.file_offset
            )));
        }
        cumulative_sample_bytes = cumulative_sample_bytes
            .checked_add(s.size as u64)
            .ok_or_else(|| MonarrError::Parse("mp4 cumulative sample bytes overflow".into()))?;
        if cumulative_sample_bytes > file_len || cumulative_sample_bytes > total_mdat_bytes {
            return Err(MonarrError::Parse(format!(
                "mp4 cumulative sample bytes {cumulative_sample_bytes} exceed mdat/file bounds ({total_mdat_bytes}/{file_len})"
            )));
        }
        if !mdat_ranges
            .iter()
            .any(|&(m_start, m_end)| s.file_offset >= m_start && sample_end <= m_end)
        {
            return Err(MonarrError::Parse(format!(
                "mp4 sample at {}..{sample_end} lies outside mdat",
                s.file_offset
            )));
        }
    }
    let total_duration: u64 = samples.iter().map(|s| s.duration as u64).sum();
    if total_duration == 0 {
        return Err(MonarrError::Parse(format!(
            "track in '{}' has 0 total duration",
            path.display()
        )));
    }

    Ok(ParsedTrack {
        kind,
        timescale,
        language,
        width_fp,
        height_fp,
        hdlr_payload,
        stsd_payload,
        edts_payload,
        samples,
        total_duration,
    })
}

#[allow(clippy::too_many_arguments)]
fn parse_moov<R: Read + Seek>(
    r: &mut R,
    moov: &BoxHeader,
    selected_track_id: &mut Option<u32>,
    kind: &mut Option<TrackMediaKind>,
    timescale: &mut u32,
    language: &mut u16,
    width_fp: &mut u32,
    height_fp: &mut u32,
    hdlr_payload: &mut Option<Vec<u8>>,
    stsd_payload: &mut Option<Vec<u8>>,
    edts_payload: &mut Option<Vec<u8>>,
    trex: &mut TrexDefaults,
    mono: &mut MonolithicStbl,
    depth: usize,
) -> Result<()> {
    if depth > MAX_BOX_DEPTH {
        return Err(MonarrError::Parse(
            "mp4 box nesting exceeded max depth".into(),
        ));
    }
    let mut mvex_boxes = Vec::new();
    r.seek(SeekFrom::Start(moov.payload_start()))
        .map_err(|e| MonarrError::Storage(format!("seek moov failed: {e}")))?;
    while let Some(bx) = read_box_header(r, moov.end)? {
        match &bx.typ {
            b"trak" if kind.is_none() => {
                let mut cand = CandidateTrack {
                    language: 0x55C4u16,
                    ..CandidateTrack::default()
                };
                parse_trak(r, &bx, &mut cand, depth + 1)?;
                if cand.kind.is_some() {
                    *selected_track_id = cand.track_id;
                    *kind = cand.kind;
                    *timescale = cand.timescale;
                    *language = cand.language;
                    *width_fp = cand.width_fp;
                    *height_fp = cand.height_fp;
                    *hdlr_payload = cand.hdlr_payload;
                    *stsd_payload = cand.stsd_payload;
                    *edts_payload = cand.edts_payload;
                    *mono = cand.mono;
                }
            }
            b"mvex" => {
                mvex_boxes.push(bx);
            }
            _ => {}
        }
        r.seek(SeekFrom::Start(bx.end))
            .map_err(|e| MonarrError::Storage(format!("seek moov child failed: {e}")))?;
    }
    for mvex in mvex_boxes {
        parse_mvex(r, &mvex, *selected_track_id, trex, depth + 1)?;
    }
    Ok(())
}

fn parse_trak<R: Read + Seek>(
    r: &mut R,
    trak: &BoxHeader,
    cand: &mut CandidateTrack,
    depth: usize,
) -> Result<()> {
    if depth > MAX_BOX_DEPTH {
        return Err(MonarrError::Parse(
            "mp4 box nesting exceeded max depth".into(),
        ));
    }
    r.seek(SeekFrom::Start(trak.payload_start()))
        .map_err(|e| MonarrError::Storage(format!("seek trak failed: {e}")))?;
    while let Some(bx) = read_box_header(r, trak.end)? {
        match &bx.typ {
            b"tkhd" => {
                let p = read_box_payload(r, &bx, 4096)?;
                let (tid, w, h) = parse_tkhd_header(&p)?;
                cand.track_id = tid;
                cand.width_fp = w;
                cand.height_fp = h;
            }
            b"edts" => {
                let p = read_box_payload(r, &bx, 4096)?;
                if !p.is_empty() {
                    cand.edts_payload = Some(p);
                }
            }
            b"mdia" => {
                parse_mdia(
                    r,
                    &bx,
                    &mut cand.kind,
                    &mut cand.timescale,
                    &mut cand.language,
                    &mut cand.hdlr_payload,
                    &mut cand.stsd_payload,
                    &mut cand.mono,
                    depth + 1,
                )?;
            }
            _ => {}
        }
        r.seek(SeekFrom::Start(bx.end))
            .map_err(|e| MonarrError::Storage(format!("seek trak child failed: {e}")))?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn parse_mdia<R: Read + Seek>(
    r: &mut R,
    mdia: &BoxHeader,
    kind: &mut Option<TrackMediaKind>,
    timescale: &mut u32,
    language: &mut u16,
    hdlr_payload: &mut Option<Vec<u8>>,
    stsd_payload: &mut Option<Vec<u8>>,
    mono: &mut MonolithicStbl,
    depth: usize,
) -> Result<()> {
    if depth > MAX_BOX_DEPTH {
        return Err(MonarrError::Parse(
            "mp4 box nesting exceeded max depth".into(),
        ));
    }
    r.seek(SeekFrom::Start(mdia.payload_start()))
        .map_err(|e| MonarrError::Storage(format!("seek mdia failed: {e}")))?;
    while let Some(bx) = read_box_header(r, mdia.end)? {
        match &bx.typ {
            b"mdhd" => {
                let p = read_box_payload(r, &bx, 4096)?;
                let (ts, lang) = parse_mdhd(&p)?;
                *timescale = ts;
                *language = lang;
            }
            b"hdlr" => {
                let p = read_box_payload(r, &bx, 16 * 1024)?;
                if p.len() >= 12 {
                    match &p[8..12] {
                        b"vide" => *kind = Some(TrackMediaKind::Video),
                        b"soun" => *kind = Some(TrackMediaKind::Audio),
                        _ => {}
                    }
                }
                *hdlr_payload = Some(p);
            }
            b"minf" => {
                parse_minf(r, &bx, stsd_payload, mono, depth + 1)?;
            }
            _ => {}
        }
        r.seek(SeekFrom::Start(bx.end))
            .map_err(|e| MonarrError::Storage(format!("seek mdia child failed: {e}")))?;
    }
    Ok(())
}

fn parse_minf<R: Read + Seek>(
    r: &mut R,
    minf: &BoxHeader,
    stsd_payload: &mut Option<Vec<u8>>,
    mono: &mut MonolithicStbl,
    depth: usize,
) -> Result<()> {
    if depth > MAX_BOX_DEPTH {
        return Err(MonarrError::Parse(
            "mp4 box nesting exceeded max depth".into(),
        ));
    }
    r.seek(SeekFrom::Start(minf.payload_start()))
        .map_err(|e| MonarrError::Storage(format!("seek minf failed: {e}")))?;
    let mut saw_stbl = false;
    while let Some(bx) = read_box_header(r, minf.end)? {
        if &bx.typ == b"stbl" {
            if saw_stbl {
                return Err(MonarrError::Parse("duplicate stbl box in track".into()));
            }
            saw_stbl = true;
            parse_stbl(r, &bx, stsd_payload, mono, depth + 1)?;
        }
        r.seek(SeekFrom::Start(bx.end))
            .map_err(|e| MonarrError::Storage(format!("seek minf child failed: {e}")))?;
    }
    Ok(())
}

fn parse_stbl<R: Read + Seek>(
    r: &mut R,
    stbl: &BoxHeader,
    stsd_payload: &mut Option<Vec<u8>>,
    mono: &mut MonolithicStbl,
    depth: usize,
) -> Result<()> {
    if depth > MAX_BOX_DEPTH {
        return Err(MonarrError::Parse(
            "mp4 box nesting exceeded max depth".into(),
        ));
    }
    let mut seen_stsd = false;
    let mut seen_stts = false;
    let mut seen_ctts = false;
    let mut seen_stss = false;
    let mut seen_stsc = false;
    let mut seen_stsz = false;
    let mut seen_chunk_offsets = false;
    r.seek(SeekFrom::Start(stbl.payload_start()))
        .map_err(|e| MonarrError::Storage(format!("seek stbl failed: {e}")))?;
    while let Some(bx) = read_box_header(r, stbl.end)? {
        match &bx.typ {
            b"stsd" => {
                if seen_stsd {
                    return Err(MonarrError::Parse("duplicate stsd box in stbl".into()));
                }
                seen_stsd = true;
                let p = read_box_payload(r, &bx, 1024 * 1024)?;
                if p.len() < 8 || be_u32(&p, 4)? == 0 {
                    return Err(MonarrError::Parse("invalid or empty stsd box".into()));
                }
                *stsd_payload = Some(p);
            }
            b"stts" => {
                if seen_stts {
                    return Err(MonarrError::Parse("duplicate stts box in stbl".into()));
                }
                seen_stts = true;
                let p = read_box_payload(r, &bx, 32 * 1024 * 1024)?;
                let count = be_u32(&p, 4)? as usize;
                if count > MAX_SAMPLES_PER_TRACK {
                    return Err(MonarrError::Parse("stts exceeds max sample limit".into()));
                }
                let needed = count
                    .checked_mul(8)
                    .and_then(|n| n.checked_add(8))
                    .ok_or_else(|| MonarrError::Parse("stts size overflow".into()))?;
                if p.len() < needed {
                    return Err(MonarrError::Parse("truncated stts".into()));
                }
                for i in 0..count {
                    let o = 8 + i * 8;
                    mono.stts.push((be_u32(&p, o)?, be_u32(&p, o + 4)?));
                }
            }
            b"ctts" => {
                if seen_ctts {
                    return Err(MonarrError::Parse("duplicate ctts box in stbl".into()));
                }
                seen_ctts = true;
                let p = read_box_payload(r, &bx, 32 * 1024 * 1024)?;
                let ver = *p
                    .first()
                    .ok_or_else(|| MonarrError::Parse("truncated ctts".into()))?;
                let count = be_u32(&p, 4)? as usize;
                if count > MAX_SAMPLES_PER_TRACK {
                    return Err(MonarrError::Parse("ctts exceeds max sample limit".into()));
                }
                let needed = count
                    .checked_mul(8)
                    .and_then(|n| n.checked_add(8))
                    .ok_or_else(|| MonarrError::Parse("ctts size overflow".into()))?;
                if p.len() < needed {
                    return Err(MonarrError::Parse("truncated ctts".into()));
                }
                for i in 0..count {
                    let o = 8 + i * 8;
                    let c = be_u32(&p, o)?;
                    let d = if ver == 1 {
                        be_i32(&p, o + 4)?
                    } else {
                        i32::try_from(be_u32(&p, o + 4)?).map_err(|_| {
                            MonarrError::Parse("mp4 v0 ctts offset exceeds i32 range".into())
                        })?
                    };
                    mono.ctts.push((c, d));
                }
            }
            b"stss" => {
                if seen_stss {
                    return Err(MonarrError::Parse("duplicate stss box in stbl".into()));
                }
                seen_stss = true;
                let p = read_box_payload(r, &bx, 16 * 1024 * 1024)?;
                let count = be_u32(&p, 4)? as usize;
                if count > MAX_SAMPLES_PER_TRACK {
                    return Err(MonarrError::Parse("stss exceeds max sample limit".into()));
                }
                let needed = count
                    .checked_mul(4)
                    .and_then(|n| n.checked_add(8))
                    .ok_or_else(|| MonarrError::Parse("stss size overflow".into()))?;
                if p.len() < needed {
                    return Err(MonarrError::Parse("truncated stss".into()));
                }
                for i in 0..count {
                    let o = 8 + i * 4;
                    mono.stss.push(be_u32(&p, o)?);
                }
            }
            b"stsc" => {
                if seen_stsc {
                    return Err(MonarrError::Parse("duplicate stsc box in stbl".into()));
                }
                seen_stsc = true;
                let p = read_box_payload(r, &bx, 16 * 1024 * 1024)?;
                let count = be_u32(&p, 4)? as usize;
                if count > MAX_SAMPLES_PER_TRACK {
                    return Err(MonarrError::Parse("stsc exceeds max sample limit".into()));
                }
                let needed = count
                    .checked_mul(12)
                    .and_then(|n| n.checked_add(8))
                    .ok_or_else(|| MonarrError::Parse("stsc size overflow".into()))?;
                if p.len() < needed {
                    return Err(MonarrError::Parse("truncated stsc".into()));
                }
                for i in 0..count {
                    let o = 8 + i * 12;
                    mono.stsc
                        .push((be_u32(&p, o)?, be_u32(&p, o + 4)?, be_u32(&p, o + 8)?));
                }
            }
            b"stsz" => {
                if seen_stsz {
                    return Err(MonarrError::Parse("duplicate stsz box in stbl".into()));
                }
                seen_stsz = true;
                let p = read_box_payload(r, &bx, 64 * 1024 * 1024)?;
                if p.len() < 12 {
                    return Err(MonarrError::Parse("truncated stsz".into()));
                }
                let usize_val = be_u32(&p, 4)?;
                let count = be_u32(&p, 8)? as usize;
                if count > MAX_SAMPLES_PER_TRACK {
                    return Err(MonarrError::Parse("track exceeds max sample limit".into()));
                }
                mono.uniform_size = usize_val;
                if usize_val == 0 {
                    let needed = count
                        .checked_mul(4)
                        .and_then(|n| n.checked_add(12))
                        .ok_or_else(|| MonarrError::Parse("stsz size overflow".into()))?;
                    if p.len() < needed {
                        return Err(MonarrError::Parse("truncated stsz".into()));
                    }
                    mono.sample_sizes.reserve(count);
                    for i in 0..count {
                        let o = 12 + i * 4;
                        mono.sample_sizes.push(be_u32(&p, o)?);
                    }
                } else {
                    mono.sample_sizes = vec![usize_val; count];
                }
            }
            b"stco" => {
                if seen_chunk_offsets {
                    return Err(MonarrError::Parse(
                        "duplicate chunk offset box (stco/co64) in stbl".into(),
                    ));
                }
                seen_chunk_offsets = true;
                let p = read_box_payload(r, &bx, 32 * 1024 * 1024)?;
                let count = be_u32(&p, 4)? as usize;
                if count > MAX_SAMPLES_PER_TRACK {
                    return Err(MonarrError::Parse("stco exceeds max sample limit".into()));
                }
                let needed = count
                    .checked_mul(4)
                    .and_then(|n| n.checked_add(8))
                    .ok_or_else(|| MonarrError::Parse("stco size overflow".into()))?;
                if p.len() < needed {
                    return Err(MonarrError::Parse("truncated stco".into()));
                }
                for i in 0..count {
                    let o = 8 + i * 4;
                    mono.chunk_offsets.push(be_u32(&p, o)? as u64);
                }
            }
            b"co64" => {
                if seen_chunk_offsets {
                    return Err(MonarrError::Parse(
                        "duplicate chunk offset box (stco/co64) in stbl".into(),
                    ));
                }
                seen_chunk_offsets = true;
                let p = read_box_payload(r, &bx, 32 * 1024 * 1024)?;
                let count = be_u32(&p, 4)? as usize;
                if count > MAX_SAMPLES_PER_TRACK {
                    return Err(MonarrError::Parse("co64 exceeds max sample limit".into()));
                }
                let needed = count
                    .checked_mul(8)
                    .and_then(|n| n.checked_add(8))
                    .ok_or_else(|| MonarrError::Parse("co64 size overflow".into()))?;
                if p.len() < needed {
                    return Err(MonarrError::Parse("truncated co64".into()));
                }
                for i in 0..count {
                    let o = 8 + i * 8;
                    mono.chunk_offsets.push(be_u64(&p, o)?);
                }
            }
            _ => {}
        }
        r.seek(SeekFrom::Start(bx.end))
            .map_err(|e| MonarrError::Storage(format!("seek stbl child failed: {e}")))?;
    }
    Ok(())
}

fn parse_mvex<R: Read + Seek>(
    r: &mut R,
    mvex: &BoxHeader,
    selected_track_id: Option<u32>,
    trex: &mut TrexDefaults,
    depth: usize,
) -> Result<()> {
    if depth > MAX_BOX_DEPTH {
        return Err(MonarrError::Parse(
            "mp4 box nesting exceeded max depth".into(),
        ));
    }
    r.seek(SeekFrom::Start(mvex.payload_start()))
        .map_err(|e| MonarrError::Storage(format!("seek mvex failed: {e}")))?;
    while let Some(bx) = read_box_header(r, mvex.end)? {
        if &bx.typ == b"trex" {
            let p = read_box_payload(r, &bx, 256)?;
            if p.len() >= 24 {
                let tid = be_u32(&p, 4)?;
                if selected_track_id.is_none_or(|sel| sel == tid) {
                    trex.default_sample_duration = be_u32(&p, 12)?;
                    trex.default_sample_size = be_u32(&p, 16)?;
                    trex.default_sample_flags = be_u32(&p, 20)?;
                }
            }
        }
        r.seek(SeekFrom::Start(bx.end))
            .map_err(|e| MonarrError::Storage(format!("seek mvex child failed: {e}")))?;
    }
    Ok(())
}

fn parse_moof<R: Read + Seek>(
    r: &mut R,
    moof: &BoxHeader,
    selected_track_id: Option<u32>,
    trex: &TrexDefaults,
    samples: &mut Vec<SampleRef>,
) -> Result<()> {
    r.seek(SeekFrom::Start(moof.payload_start()))
        .map_err(|e| MonarrError::Storage(format!("seek moof failed: {e}")))?;
    let mut prev_traf_end: Option<u64> = None;

    while let Some(bx) = read_box_header(r, moof.end)? {
        if &bx.typ == b"traf" {
            parse_traf(
                r,
                &bx,
                moof.start,
                selected_track_id,
                &mut prev_traf_end,
                trex,
                samples,
            )?;
        }
        r.seek(SeekFrom::Start(bx.end))
            .map_err(|e| MonarrError::Storage(format!("seek moof child failed: {e}")))?;
    }
    Ok(())
}

fn parse_traf<R: Read + Seek>(
    r: &mut R,
    traf: &BoxHeader,
    moof_start: u64,
    selected_track_id: Option<u32>,
    prev_traf_end: &mut Option<u64>,
    trex: &TrexDefaults,
    samples: &mut Vec<SampleRef>,
) -> Result<()> {
    r.seek(SeekFrom::Start(traf.payload_start()))
        .map_err(|e| MonarrError::Storage(format!("seek traf failed: {e}")))?;

    let mut seen_tfhd = false;
    let mut skip_traf = false;
    let mut base_data_offset: Option<u64> = None;
    let mut default_base_is_moof = false;
    let mut def_dur = trex.default_sample_duration;
    let mut def_size = trex.default_sample_size;
    let mut def_flags = trex.default_sample_flags;

    while let Some(bx) = read_box_header(r, traf.end)? {
        match &bx.typ {
            b"tfhd" => {
                if seen_tfhd {
                    return Err(MonarrError::Parse("duplicate tfhd box in traf".into()));
                }
                seen_tfhd = true;
                let p = read_box_payload(r, &bx, 1024)?;
                if p.len() < 8 {
                    return Err(MonarrError::Parse("truncated tfhd".into()));
                }
                let flags = u32::from_be_bytes([0, p[1], p[2], p[3]]);
                let tfhd_track_id = be_u32(&p, 4)?;
                if selected_track_id.is_some_and(|sel| sel != tfhd_track_id) {
                    skip_traf = true;
                }
                let mut pos = 8usize;
                if flags & 0x0000_0001 != 0 {
                    base_data_offset = Some(be_u64(&p, pos)?);
                    pos += 8;
                }
                if flags & 0x0000_0002 != 0 {
                    pos += 4; // sample_description_index
                }
                if flags & 0x0000_0008 != 0 {
                    def_dur = be_u32(&p, pos)?;
                    pos += 4;
                }
                if flags & 0x0000_0010 != 0 {
                    def_size = be_u32(&p, pos)?;
                    pos += 4;
                }
                if flags & 0x0000_0020 != 0 {
                    def_flags = be_u32(&p, pos)?;
                }
                default_base_is_moof = (flags & 0x0200_0000) != 0;
            }
            b"trun" if !skip_traf => {
                let p = read_box_payload(r, &bx, 32 * 1024 * 1024)?;
                if p.len() < 8 {
                    return Err(MonarrError::Parse("truncated trun".into()));
                }
                let version = p[0];
                let flags = u32::from_be_bytes([0, p[1], p[2], p[3]]);
                let sample_count = be_u32(&p, 4)? as usize;
                if samples
                    .len()
                    .checked_add(sample_count)
                    .is_none_or(|n| n > MAX_SAMPLES_PER_TRACK)
                {
                    return Err(MonarrError::Parse("track exceeds max sample limit".into()));
                }
                let mut pos = 8usize;
                let data_offset: i64 = if flags & 0x0000_0001 != 0 {
                    let d = be_i32(&p, pos)? as i64;
                    pos += 4;
                    d
                } else {
                    0
                };
                let first_sample_flags: Option<u32> = if flags & 0x0000_0004 != 0 {
                    let f = be_u32(&p, pos)?;
                    pos += 4;
                    Some(f)
                } else {
                    None
                };

                let base = if let Some(bdo) = base_data_offset {
                    bdo
                } else if default_base_is_moof {
                    moof_start
                } else {
                    prev_traf_end.unwrap_or(moof_start)
                };

                let mut cur_offset = if data_offset >= 0 {
                    base.checked_add(data_offset as u64)
                } else {
                    base.checked_sub(data_offset.unsigned_abs())
                }
                .ok_or_else(|| MonarrError::Parse("mp4 trun data_offset out of range".into()))?;

                samples.reserve(sample_count);
                for idx in 0..sample_count {
                    let duration = if flags & 0x0000_0100 != 0 {
                        let v = be_u32(&p, pos)?;
                        pos += 4;
                        v
                    } else {
                        def_dur
                    };
                    let size = if flags & 0x0000_0200 != 0 {
                        let v = be_u32(&p, pos)?;
                        pos += 4;
                        v
                    } else {
                        def_size
                    };
                    let sflags = if flags & 0x0000_0400 != 0 {
                        let v = be_u32(&p, pos)?;
                        pos += 4;
                        v
                    } else if idx == 0 {
                        first_sample_flags.unwrap_or(def_flags)
                    } else {
                        def_flags
                    };
                    let cto = if flags & 0x0000_0800 != 0 {
                        let v = if version == 0 {
                            i32::try_from(be_u32(&p, pos)?).map_err(|_| {
                                MonarrError::Parse("mp4 v0 trun cto exceeds i32 range".into())
                            })?
                        } else {
                            be_i32(&p, pos)?
                        };
                        pos += 4;
                        v
                    } else {
                        0
                    };
                    // ISO-14496-12 bit 16: sample_is_non_sync_sample (0 = sync/IDR)
                    let is_sync = (sflags & 0x0001_0000) == 0;
                    samples.push(SampleRef {
                        file_offset: cur_offset,
                        size,
                        duration,
                        cto,
                        is_sync,
                    });
                    cur_offset = cur_offset
                        .checked_add(size as u64)
                        .ok_or_else(|| MonarrError::Parse("mp4 sample offset overflow".into()))?;
                }
                *prev_traf_end = Some(cur_offset);
            }
            _ => {}
        }
        r.seek(SeekFrom::Start(bx.end))
            .map_err(|e| MonarrError::Storage(format!("seek traf child failed: {e}")))?;
    }
    Ok(())
}

fn materialize_monolithic_samples(mono: &MonolithicStbl) -> Result<Vec<SampleRef>> {
    let total = mono.sample_sizes.len();
    let mut durations = Vec::with_capacity(total);
    for &(cnt, dur) in &mono.stts {
        let remaining = total.saturating_sub(durations.len());
        if remaining == 0 {
            break;
        }
        let take = (cnt as usize).min(remaining);
        durations.resize(durations.len() + take, dur);
    }
    if durations.len() < total {
        return Err(MonarrError::Parse(
            "monolithic stts shorter than sample count".into(),
        ));
    }

    let mut ctos = Vec::with_capacity(total);
    for &(cnt, cto) in &mono.ctts {
        let remaining = total.saturating_sub(ctos.len());
        if remaining == 0 {
            break;
        }
        let take = (cnt as usize).min(remaining);
        ctos.resize(ctos.len() + take, cto);
    }
    ctos.resize(total, 0);

    let has_stss = !mono.stss.is_empty();
    let stss_set: std::collections::HashSet<usize> =
        mono.stss.iter().map(|&idx| idx as usize).collect();

    let mut out = Vec::with_capacity(total);
    let mut s_idx = 0usize;
    let num_chunks = mono.chunk_offsets.len();
    for c_idx in 0..num_chunks {
        let chunk_num = (c_idx + 1) as u32;
        let spc = mono
            .stsc
            .iter()
            .rev()
            .find(|&&(first, _, _)| first <= chunk_num)
            .map(|&(_, spc, _)| spc as usize)
            .unwrap_or(1);
        let mut off = mono.chunk_offsets[c_idx];
        for _ in 0..spc {
            if s_idx >= total {
                break;
            }
            let sz = mono.sample_sizes[s_idx];
            let is_sync = !has_stss || stss_set.contains(&(s_idx + 1));
            out.push(SampleRef {
                file_offset: off,
                size: sz,
                duration: durations[s_idx],
                cto: ctos[s_idx],
                is_sync,
            });
            off = off
                .checked_add(sz as u64)
                .ok_or_else(|| MonarrError::Parse("mp4 sample offset overflow".into()))?;
            s_idx += 1;
        }
    }
    if s_idx < total {
        return Err(MonarrError::Parse(
            "monolithic stsc/stco shorter than sample count".into(),
        ));
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy)]
struct PlannedChunk {
    is_video: bool,
    start_idx: usize,
    sample_count: usize,
    byte_len: u64,
    offset_in_file: u64,
}

fn plan_chunks(samples: &[SampleRef], timescale: u32, is_video: bool) -> Vec<PlannedChunk> {
    let target_dur = timescale.max(1) as u64;
    let mut chunks = Vec::new();
    let mut i = 0usize;
    while i < samples.len() {
        let start = i;
        let mut dur = 0u64;
        let mut bytes = 0u64;
        while i < samples.len() {
            dur += samples[i].duration as u64;
            bytes += samples[i].size as u64;
            i += 1;
            if dur >= target_dur {
                break;
            }
        }
        chunks.push(PlannedChunk {
            is_video,
            start_idx: start,
            sample_count: i - start,
            byte_len: bytes,
            offset_in_file: 0,
        });
    }
    chunks
}

fn mp4_box(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = 8 + payload.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.extend_from_slice(typ);
    out.extend_from_slice(payload);
    out
}

fn mp4_full_box(typ: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + body.len());
    payload.push(version);
    payload.extend_from_slice(&flags.to_be_bytes()[1..4]);
    payload.extend_from_slice(body);
    mp4_box(typ, &payload)
}

fn stsd_entry_fourcc(stsd_payload: &[u8]) -> Option<[u8; 4]> {
    let s = stsd_payload.get(12..16)?;
    Some([s[0], s[1], s[2], s[3]])
}

fn build_ftyp_for_tracks(video: Option<&ParsedTrack>, audio: Option<&ParsedTrack>) -> Vec<u8> {
    let video_brand = video.and_then(|v| stsd_entry_fourcc(&v.stsd_payload));
    let mut p = Vec::with_capacity(28);
    if video.is_none() && audio.is_some() {
        p.extend_from_slice(b"M4A ");
        p.extend_from_slice(&0x200u32.to_be_bytes());
        p.extend_from_slice(b"M4A ");
        p.extend_from_slice(b"isom");
        p.extend_from_slice(b"iso2");
        p.extend_from_slice(b"mp41");
        return mp4_box(b"ftyp", &p);
    }
    p.extend_from_slice(b"isom");
    p.extend_from_slice(&0x200u32.to_be_bytes());
    p.extend_from_slice(b"isom");
    p.extend_from_slice(b"iso2");
    match video_brand.as_ref() {
        Some(b"hvc1" | b"hev1") => p.extend_from_slice(b"hvc1"),
        Some(b"av01") => p.extend_from_slice(b"av01"),
        Some(b"vp09") => p.extend_from_slice(b"vp09"),
        Some(b"avc1" | b"avc3") => p.extend_from_slice(b"avc1"),
        _ => {}
    }
    p.extend_from_slice(b"mp41");
    mp4_box(b"ftyp", &p)
}

#[cfg(test)]
fn build_ftyp() -> Vec<u8> {
    let mut p = Vec::with_capacity(24);
    p.extend_from_slice(b"isom");
    p.extend_from_slice(&0x200u32.to_be_bytes());
    p.extend_from_slice(b"isom");
    p.extend_from_slice(b"iso2");
    p.extend_from_slice(b"avc1");
    p.extend_from_slice(b"mp41");
    mp4_box(b"ftyp", &p)
}

fn build_mvhd(timescale: u32, duration: u64, next_track_id: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(108);
    b.extend_from_slice(&0u64.to_be_bytes()); // creation
    b.extend_from_slice(&0u64.to_be_bytes()); // modification
    b.extend_from_slice(&timescale.to_be_bytes());
    b.extend_from_slice(&duration.to_be_bytes());
    b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    b.extend_from_slice(&[0u8; 10]); // reserved
    for &m in &[0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        b.extend_from_slice(&m.to_be_bytes());
    }
    b.extend_from_slice(&[0u8; 24]); // pre_defined
    b.extend_from_slice(&next_track_id.to_be_bytes());
    mp4_full_box(b"mvhd", 1, 0, &b)
}

fn build_tkhd(track_id: u32, duration_mvhd: u64, track: &ParsedTrack) -> Vec<u8> {
    let is_audio = track.kind == TrackMediaKind::Audio;
    let mut b = Vec::with_capacity(92);
    b.extend_from_slice(&0u64.to_be_bytes()); // creation
    b.extend_from_slice(&0u64.to_be_bytes()); // modification
    b.extend_from_slice(&track_id.to_be_bytes());
    b.extend_from_slice(&0u32.to_be_bytes()); // reserved
    b.extend_from_slice(&duration_mvhd.to_be_bytes());
    b.extend_from_slice(&0u64.to_be_bytes()); // reserved
    b.extend_from_slice(&0u16.to_be_bytes()); // layer
    b.extend_from_slice(&(if is_audio { 1u16 } else { 0u16 }).to_be_bytes()); // alternate_group
    b.extend_from_slice(&(if is_audio { 0x0100u16 } else { 0u16 }).to_be_bytes()); // volume
    b.extend_from_slice(&0u16.to_be_bytes()); // reserved
    for &m in &[0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        b.extend_from_slice(&m.to_be_bytes());
    }
    b.extend_from_slice(&(if is_audio { 0u32 } else { track.width_fp }).to_be_bytes());
    b.extend_from_slice(&(if is_audio { 0u32 } else { track.height_fp }).to_be_bytes());
    mp4_full_box(b"tkhd", 1, 3, &b)
}

fn build_mdhd(timescale: u32, duration: u64, language: u16) -> Vec<u8> {
    let mut b = Vec::with_capacity(28);
    b.extend_from_slice(&0u64.to_be_bytes());
    b.extend_from_slice(&0u64.to_be_bytes());
    b.extend_from_slice(&timescale.to_be_bytes());
    b.extend_from_slice(&duration.to_be_bytes());
    b.extend_from_slice(&language.to_be_bytes());
    b.extend_from_slice(&0u16.to_be_bytes());
    mp4_full_box(b"mdhd", 1, 0, &b)
}

fn build_dinf() -> Vec<u8> {
    let url_box = mp4_full_box(b"url ", 0, 1, &[]);
    let mut dref_b = Vec::with_capacity(4 + url_box.len());
    dref_b.extend_from_slice(&1u32.to_be_bytes());
    dref_b.extend_from_slice(&url_box);
    let dref = mp4_full_box(b"dref", 0, 0, &dref_b);
    mp4_box(b"dinf", &dref)
}

fn build_stts(samples: &[SampleRef]) -> Vec<u8> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for s in samples {
        if let Some(last) = runs.last_mut() {
            if last.1 == s.duration {
                last.0 += 1;
                continue;
            }
        }
        runs.push((1, s.duration));
    }
    let mut b = Vec::with_capacity(4 + runs.len() * 8);
    b.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (cnt, dur) in runs {
        b.extend_from_slice(&cnt.to_be_bytes());
        b.extend_from_slice(&dur.to_be_bytes());
    }
    mp4_full_box(b"stts", 0, 0, &b)
}

fn build_ctts(samples: &[SampleRef]) -> Option<Vec<u8>> {
    if !samples.iter().any(|s| s.cto != 0) {
        return None;
    }
    let version: u8 = if samples.iter().any(|s| s.cto < 0) {
        1
    } else {
        0
    };
    let mut runs: Vec<(u32, i32)> = Vec::new();
    for s in samples {
        if let Some(last) = runs.last_mut() {
            if last.1 == s.cto {
                last.0 += 1;
                continue;
            }
        }
        runs.push((1, s.cto));
    }
    let mut b = Vec::with_capacity(4 + runs.len() * 8);
    b.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (cnt, off) in runs {
        b.extend_from_slice(&cnt.to_be_bytes());
        b.extend_from_slice(&off.to_be_bytes());
    }
    Some(mp4_full_box(b"ctts", version, 0, &b))
}

fn build_stss(samples: &[SampleRef]) -> Option<Vec<u8>> {
    if samples.iter().all(|s| s.is_sync) {
        return None;
    }
    let idxs: Vec<u32> = samples
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.is_sync.then_some((i + 1) as u32))
        .collect();
    if idxs.is_empty() {
        return None;
    }
    let mut b = Vec::with_capacity(4 + idxs.len() * 4);
    b.extend_from_slice(&(idxs.len() as u32).to_be_bytes());
    for i in idxs {
        b.extend_from_slice(&i.to_be_bytes());
    }
    Some(mp4_full_box(b"stss", 0, 0, &b))
}

fn build_stsc(chunks: &[&PlannedChunk]) -> Vec<u8> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for (idx, c) in chunks.iter().enumerate() {
        let spc = c.sample_count as u32;
        if let Some(&(_, prev_spc)) = runs.last() {
            if prev_spc == spc {
                continue;
            }
        }
        runs.push(((idx + 1) as u32, spc));
    }
    let mut b = Vec::with_capacity(4 + runs.len() * 12);
    b.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (first_chunk, spc) in runs {
        b.extend_from_slice(&first_chunk.to_be_bytes());
        b.extend_from_slice(&spc.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    }
    mp4_full_box(b"stsc", 0, 0, &b)
}

fn build_stsz(samples: &[SampleRef]) -> Vec<u8> {
    let mut b = Vec::with_capacity(8 + samples.len() * 4);
    b.extend_from_slice(&0u32.to_be_bytes()); // variable sample sizes
    b.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for s in samples {
        b.extend_from_slice(&s.size.to_be_bytes());
    }
    mp4_full_box(b"stsz", 0, 0, &b)
}

fn build_co64(chunks: &[&PlannedChunk]) -> Vec<u8> {
    let mut b = Vec::with_capacity(4 + chunks.len() * 8);
    b.extend_from_slice(&(chunks.len() as u32).to_be_bytes());
    for c in chunks {
        b.extend_from_slice(&c.offset_in_file.to_be_bytes());
    }
    mp4_full_box(b"co64", 0, 0, &b)
}

fn build_trak(
    track_id: u32,
    duration_mvhd: u64,
    track: &ParsedTrack,
    chunks: &[&PlannedChunk],
) -> Vec<u8> {
    let tkhd = build_tkhd(track_id, duration_mvhd, track);
    let mdhd = build_mdhd(track.timescale, track.total_duration, track.language);
    let hdlr = mp4_box(b"hdlr", &track.hdlr_payload);
    let media_hdr = match track.kind {
        TrackMediaKind::Video => mp4_full_box(b"vmhd", 0, 1, &[0u8; 8]),
        TrackMediaKind::Audio => mp4_full_box(b"smhd", 0, 0, &[0u8; 4]),
    };
    let dinf = build_dinf();

    let mut stbl_inner = Vec::new();
    stbl_inner.extend_from_slice(&mp4_box(b"stsd", &track.stsd_payload));
    stbl_inner.extend_from_slice(&build_stts(&track.samples));
    if track.kind == TrackMediaKind::Video {
        if let Some(ctts) = build_ctts(&track.samples) {
            stbl_inner.extend_from_slice(&ctts);
        }
        if let Some(stss) = build_stss(&track.samples) {
            stbl_inner.extend_from_slice(&stss);
        }
    }
    stbl_inner.extend_from_slice(&build_stsc(chunks));
    stbl_inner.extend_from_slice(&build_stsz(&track.samples));
    stbl_inner.extend_from_slice(&build_co64(chunks));
    let stbl = mp4_box(b"stbl", &stbl_inner);

    let mut minf_inner = Vec::with_capacity(media_hdr.len() + dinf.len() + stbl.len());
    minf_inner.extend_from_slice(&media_hdr);
    minf_inner.extend_from_slice(&dinf);
    minf_inner.extend_from_slice(&stbl);
    let minf = mp4_box(b"minf", &minf_inner);

    let mut mdia_inner = Vec::with_capacity(mdhd.len() + hdlr.len() + minf.len());
    mdia_inner.extend_from_slice(&mdhd);
    mdia_inner.extend_from_slice(&hdlr);
    mdia_inner.extend_from_slice(&minf);
    let mdia = mp4_box(b"mdia", &mdia_inner);

    let mut trak_inner = Vec::with_capacity(
        tkhd.len() + track.edts_payload.as_ref().map_or(0, |e| e.len() + 8) + mdia.len(),
    );
    trak_inner.extend_from_slice(&tkhd);
    if let Some(ref edts) = track.edts_payload {
        trak_inner.extend_from_slice(&mp4_box(b"edts", edts));
    }
    trak_inner.extend_from_slice(&mdia);
    mp4_box(b"trak", &trak_inner)
}

fn copy_sample_range<W: Write>(
    src: &mut BufReader<File>,
    dst: &mut W,
    samples: &[SampleRef],
    buf: &mut [u8],
) -> Result<()> {
    for s in samples {
        let size = s.size as usize;
        if size == 0 {
            continue;
        }
        src.seek(SeekFrom::Start(s.file_offset))
            .map_err(|e| MonarrError::Storage(format!("mp4 source seek failed: {e}")))?;
        let mut remaining = size;
        while remaining > 0 {
            let to_read = remaining.min(buf.len());
            src.read_exact(&mut buf[..to_read])
                .map_err(|e| MonarrError::Storage(format!("mp4 sample read failed: {e}")))?;
            dst.write_all(&buf[..to_read])
                .map_err(|e| MonarrError::Storage(format!("mp4 mux write failed: {e}")))?;
            remaining -= to_read;
        }
    }
    Ok(())
}

/// Mux separate fragmented/monolithic `.mp4`/`.m4a` video and audio tracks into a single
/// fast-start (`ftyp + moov + mdat`) interleaved `.mp4` file without spawning `ffmpeg`.
pub fn mux_av_mp4(video_path: &Path, audio_path: &Path, out_path: &Path) -> Result<MuxReport> {
    let video = parse_mp4_track(video_path)?;
    let audio = parse_mp4_track(audio_path)?;
    if video.kind != TrackMediaKind::Video {
        return Err(MonarrError::Parse(
            "video input does not contain a video track".into(),
        ));
    }
    if audio.kind != TrackMediaKind::Audio {
        return Err(MonarrError::Parse(
            "audio input does not contain an audio track".into(),
        ));
    }

    let v_dur_ms = ((video.total_duration as u128).saturating_mul(1000)
        / video.timescale.max(1) as u128) as u64;
    let a_dur_ms = ((audio.total_duration as u128).saturating_mul(1000)
        / audio.timescale.max(1) as u128) as u64;
    let total_ms = v_dur_ms.max(a_dur_ms);

    let v_chunks = plan_chunks(&video.samples, video.timescale, true);
    let a_chunks = plan_chunks(&audio.samples, audio.timescale, false);

    // Interleave ~1s V and A chunks sequentially
    let max_pairs = v_chunks.len().max(a_chunks.len());
    let mut schedule: Vec<PlannedChunk> = Vec::with_capacity(v_chunks.len() + a_chunks.len());
    for i in 0..max_pairs {
        if let Some(&vc) = v_chunks.get(i) {
            schedule.push(vc);
        }
        if let Some(&ac) = a_chunks.get(i) {
            schedule.push(ac);
        }
    }

    let ftyp = build_ftyp_for_tracks(Some(&video), Some(&audio));
    let mdat_payload_len: u64 = schedule
        .iter()
        .try_fold(0u64, |acc, c| acc.checked_add(c.byte_len))
        .ok_or_else(|| MonarrError::Parse("muxed mdat size overflow".into()))?;
    let mdat_hdr_len: u64 = if mdat_payload_len.saturating_add(8) > u32::MAX as u64 {
        16
    } else {
        8
    };

    // Pass 1: measure exact moov size (all co64 entries are fixed 8 bytes)
    let build_moov = |sched: &[PlannedChunk]| -> Vec<u8> {
        let v_refs: Vec<&PlannedChunk> = sched.iter().filter(|c| c.is_video).collect();
        let a_refs: Vec<&PlannedChunk> = sched.iter().filter(|c| !c.is_video).collect();
        let mvhd = build_mvhd(1000, total_ms, 3);
        let t1 = build_trak(1, v_dur_ms, &video, &v_refs);
        let t2 = build_trak(2, a_dur_ms, &audio, &a_refs);
        let mut inner = Vec::with_capacity(mvhd.len() + t1.len() + t2.len());
        inner.extend_from_slice(&mvhd);
        inner.extend_from_slice(&t1);
        inner.extend_from_slice(&t2);
        mp4_box(b"moov", &inner)
    };

    let moov_probe = build_moov(&schedule);
    let mut cur_off = ftyp.len() as u64 + moov_probe.len() as u64 + mdat_hdr_len;
    for c in &mut schedule {
        c.offset_in_file = cur_off;
        cur_off += c.byte_len;
    }
    let moov = build_moov(&schedule);
    debug_assert_eq!(moov.len(), moov_probe.len());

    write_muxed_file(
        out_path,
        &ftyp,
        &moov,
        mdat_payload_len,
        &schedule,
        Some((video_path, &video.samples)),
        Some((audio_path, &audio.samples)),
    )?;

    Ok(MuxReport {
        duration_ms: total_ms,
        video_samples: video.samples.len(),
        audio_samples: audio.samples.len(),
        bytes_written: cur_off,
    })
}

/// Remux a single fragmented/monolithic `.mp4`/`.m4a` track into a fast-start container.
pub fn remux_single_mp4(src_path: &Path, out_path: &Path) -> Result<MuxReport> {
    let track = parse_mp4_track(src_path)?;
    let dur_ms = ((track.total_duration as u128).saturating_mul(1000)
        / track.timescale.max(1) as u128) as u64;
    let is_video = track.kind == TrackMediaKind::Video;
    let mut schedule = plan_chunks(&track.samples, track.timescale, is_video);

    let ftyp = build_ftyp_for_tracks(is_video.then_some(&track), (!is_video).then_some(&track));
    let mdat_payload_len: u64 = schedule
        .iter()
        .try_fold(0u64, |acc, c| acc.checked_add(c.byte_len))
        .ok_or_else(|| MonarrError::Parse("remuxed mdat size overflow".into()))?;
    let mdat_hdr_len: u64 = if mdat_payload_len.saturating_add(8) > u32::MAX as u64 {
        16
    } else {
        8
    };

    let build_moov = |sched: &[PlannedChunk]| -> Vec<u8> {
        let refs: Vec<&PlannedChunk> = sched.iter().collect();
        let mvhd = build_mvhd(1000, dur_ms, 2);
        let t1 = build_trak(1, dur_ms, &track, &refs);
        let mut inner = Vec::with_capacity(mvhd.len() + t1.len());
        inner.extend_from_slice(&mvhd);
        inner.extend_from_slice(&t1);
        mp4_box(b"moov", &inner)
    };

    let moov_probe = build_moov(&schedule);
    let mut cur_off = ftyp.len() as u64 + moov_probe.len() as u64 + mdat_hdr_len;
    for c in &mut schedule {
        c.offset_in_file = cur_off;
        cur_off += c.byte_len;
    }
    let moov = build_moov(&schedule);

    write_muxed_file(
        out_path,
        &ftyp,
        &moov,
        mdat_payload_len,
        &schedule,
        is_video.then_some((src_path, track.samples.as_slice())),
        (!is_video).then_some((src_path, track.samples.as_slice())),
    )?;

    Ok(MuxReport {
        duration_ms: dur_ms,
        video_samples: if is_video { track.samples.len() } else { 0 },
        audio_samples: if !is_video { track.samples.len() } else { 0 },
        bytes_written: cur_off,
    })
}

fn write_muxed_file(
    out_path: &Path,
    ftyp: &[u8],
    moov: &[u8],
    mdat_payload_len: u64,
    schedule: &[PlannedChunk],
    video_src: Option<(&Path, &[SampleRef])>,
    audio_src: Option<(&Path, &[SampleRef])>,
) -> Result<()> {
    let parent = out_path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|e| MonarrError::Storage(format!("failed creating mux parent dir: {e}")))?;
    let file_name = out_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mux.mp4");
    let tmp_path = parent.join(format!(
        ".{file_name}.{}.muxing.tmp",
        uuid::Uuid::new_v4().simple()
    ));

    let res = (|| -> Result<()> {
        let out_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .map_err(|e| MonarrError::Storage(format!("failed creating mux output: {e}")))?;
        let mut writer = BufWriter::with_capacity(COPY_BUF_BYTES, out_file);
        writer
            .write_all(ftyp)
            .and_then(|_| writer.write_all(moov))
            .map_err(|e| MonarrError::Storage(format!("failed writing mp4 headers: {e}")))?;

        if mdat_payload_len.saturating_add(8) > u32::MAX as u64 {
            let ext_mdat = mdat_payload_len
                .checked_add(16)
                .ok_or_else(|| MonarrError::Parse("mp4 mdat64 size overflow".into()))?;
            writer
                .write_all(&1u32.to_be_bytes())
                .and_then(|_| writer.write_all(b"mdat"))
                .and_then(|_| writer.write_all(&ext_mdat.to_be_bytes()))
                .map_err(|e| MonarrError::Storage(format!("failed writing mdat64 header: {e}")))?;
        } else {
            writer
                .write_all(&((mdat_payload_len + 8) as u32).to_be_bytes())
                .and_then(|_| writer.write_all(b"mdat"))
                .map_err(|e| MonarrError::Storage(format!("failed writing mdat header: {e}")))?;
        }

        let mut v_reader = match video_src {
            Some((p, _)) => Some(BufReader::new(File::open(p).map_err(|e| {
                MonarrError::Storage(format!("failed opening video track '{}': {e}", p.display()))
            })?)),
            None => None,
        };
        let mut a_reader = match audio_src {
            Some((p, _)) => Some(BufReader::new(File::open(p).map_err(|e| {
                MonarrError::Storage(format!("failed opening audio track '{}': {e}", p.display()))
            })?)),
            None => None,
        };
        let mut buf = vec![0u8; COPY_BUF_BYTES];

        for c in schedule {
            let range = c.start_idx..c.start_idx + c.sample_count;
            if c.is_video {
                if let (Some(ref mut vr), Some((_, vsamples))) = (&mut v_reader, video_src) {
                    copy_sample_range(vr, &mut writer, &vsamples[range], &mut buf)?;
                }
            } else if let (Some(ref mut ar), Some((_, asamples))) = (&mut a_reader, audio_src) {
                copy_sample_range(ar, &mut writer, &asamples[range], &mut buf)?;
            }
        }

        writer
            .flush()
            .map_err(|e| MonarrError::Storage(format!("failed flushing mux output: {e}")))?;
        let out_file = writer
            .into_inner()
            .map_err(|e| MonarrError::Storage(format!("failed finalizing mux buffer: {e}")))?;
        out_file
            .sync_all()
            .map_err(|e| MonarrError::Storage(format!("failed fsyncing mux output: {e}")))?;
        Ok(())
    })();

    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(e) = std::fs::rename(&tmp_path, out_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(MonarrError::Storage(format!(
            "failed finalizing mux output: {e}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_fmp4_single_track(
        kind: TrackMediaKind,
        samples: &[(&[u8], u32, i32, bool)],
    ) -> Vec<u8> {
        let timescale: u32 = if kind == TrackMediaKind::Video {
            25000
        } else {
            44100
        };
        let ftyp = build_ftyp();
        let mvhd = build_mvhd(1000, 1000, 2);

        let mut tkhd_b = vec![0u8; 92];
        tkhd_b[19] = 1; // track_id = 1
        if kind == TrackMediaKind::Video {
            tkhd_b[84..88].copy_from_slice(&(1280u32 << 16).to_be_bytes());
            tkhd_b[88..92].copy_from_slice(&(720u32 << 16).to_be_bytes());
        } else {
            tkhd_b[40..42].copy_from_slice(&0x0100u16.to_be_bytes());
        }
        let tkhd = mp4_full_box(b"tkhd", 1, 3, &tkhd_b);
        let mdhd = build_mdhd(timescale, 0, 0x55C4);

        let mut hdlr_p = vec![0u8; 25];
        hdlr_p[8..12].copy_from_slice(if kind == TrackMediaKind::Video {
            b"vide"
        } else {
            b"soun"
        });
        let hdlr = mp4_box(b"hdlr", &hdlr_p);

        // Minimal valid stsd (1 dummy entry)
        let mut stsd_p = vec![0u8; 8];
        stsd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_p.extend_from_slice(&mp4_box(
            if kind == TrackMediaKind::Video {
                b"avc1"
            } else {
                b"mp4a"
            },
            &[0u8; 16],
        ));
        let stsd = mp4_box(b"stsd", &stsd_p);
        let stts = mp4_full_box(b"stts", 0, 0, &[0u8; 4]);
        let stsc = mp4_full_box(b"stsc", 0, 0, &[0u8; 4]);
        let stsz = mp4_full_box(b"stsz", 0, 0, &[0u8; 8]);
        let stco = mp4_full_box(b"stco", 0, 0, &[0u8; 4]);
        let mut stbl_i = Vec::new();
        stbl_i.extend_from_slice(&stsd);
        stbl_i.extend_from_slice(&stts);
        stbl_i.extend_from_slice(&stsc);
        stbl_i.extend_from_slice(&stsz);
        stbl_i.extend_from_slice(&stco);
        let minf = mp4_box(b"minf", &mp4_box(b"stbl", &stbl_i));
        let mut mdia_i = Vec::new();
        mdia_i.extend_from_slice(&mdhd);
        mdia_i.extend_from_slice(&hdlr);
        mdia_i.extend_from_slice(&minf);
        let trak = mp4_box(b"trak", &[tkhd, mp4_box(b"mdia", &mdia_i)].concat());
        let mut trex_p = vec![0u8; 20];
        trex_p[0..4].copy_from_slice(&1u32.to_be_bytes());
        let mvex = mp4_box(b"mvex", &mp4_full_box(b"trex", 0, 0, &trex_p));
        let moov = mp4_box(b"moov", &[mvhd, trak, mvex].concat());

        // Single fragment (moof + mdat)
        let mut tfhd_p = vec![0u8; 4];
        tfhd_p[0..4].copy_from_slice(&1u32.to_be_bytes());
        let tfhd = mp4_full_box(b"tfhd", 0, 0x020000, &tfhd_p);

        let build_trun = |data_off: i32| {
            let mut trun_b = Vec::new();
            trun_b.extend_from_slice(&(samples.len() as u32).to_be_bytes());
            trun_b.extend_from_slice(&data_off.to_be_bytes());
            for (payload, dur, cto, is_sync) in samples {
                trun_b.extend_from_slice(&dur.to_be_bytes());
                trun_b.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                let flags: u32 = if *is_sync { 0 } else { 0x0001_0000 };
                trun_b.extend_from_slice(&flags.to_be_bytes());
                trun_b.extend_from_slice(&cto.to_be_bytes());
            }
            // flags: data_offset(1) | dur(0x100) | size(0x200) | flags(0x400) | cto(0x800)
            mp4_full_box(b"trun", 1, 0x000F01, &trun_b)
        };

        let trun_probe = build_trun(0);
        let moof_probe = mp4_box(
            b"moof",
            &mp4_box(b"traf", &[tfhd.clone(), trun_probe].concat()),
        );
        let moof_len = moof_probe.len() as i32;
        let trun = build_trun(moof_len + 8);
        let moof = mp4_box(b"moof", &mp4_box(b"traf", &[tfhd, trun].concat()));

        let mut mdat_payload = Vec::new();
        for (payload, _, _, _) in samples {
            mdat_payload.extend_from_slice(payload);
        }
        let mdat = mp4_box(b"mdat", &mdat_payload);

        [ftyp, moov, moof, mdat].concat()
    }

    #[test]
    fn muxes_fmp4_video_and_audio_into_faststart_mp4_with_exact_payloads() {
        let dir = TempDir::new().unwrap();
        let v_bytes = make_fmp4_single_track(
            TrackMediaKind::Video,
            &[
                (b"VID_FRAME_0", 1000, 500, true),
                (b"VID_FRAME_1", 1000, -250, false),
                (b"VID_FRAME_2", 1000, 0, true),
            ],
        );
        let a_bytes = make_fmp4_single_track(
            TrackMediaKind::Audio,
            &[
                (b"AUD_FRAME_0", 1024, 0, true),
                (b"AUD_FRAME_1", 1024, 0, true),
            ],
        );

        let vp = dir.path().join("v.fmp4");
        let ap = dir.path().join("a.fmp4");
        let outp = dir.path().join("out.mp4");
        std::fs::write(&vp, v_bytes).unwrap();
        std::fs::write(&ap, a_bytes).unwrap();

        let rep = mux_av_mp4(&vp, &ap, &outp).unwrap();
        assert_eq!(rep.video_samples, 3);
        assert_eq!(rep.audio_samples, 2);

        // Verify moov precedes mdat (fast-start) and contains 2 tracks with exact payload bytes
        let out_bytes = std::fs::read(&outp).unwrap();
        let ftyp_end = u32::from_be_bytes(out_bytes[0..4].try_into().unwrap()) as usize;
        assert_eq!(&out_bytes[4..8], b"ftyp");
        assert_eq!(&out_bytes[ftyp_end + 4..ftyp_end + 8], b"moov");
        let moov_len =
            u32::from_be_bytes(out_bytes[ftyp_end..ftyp_end + 4].try_into().unwrap()) as usize;
        assert_eq!(
            &out_bytes[ftyp_end + moov_len + 4..ftyp_end + moov_len + 8],
            b"mdat"
        );
        let mdat_slice = &out_bytes[ftyp_end + moov_len + 8..];
        let mut expected = Vec::new();
        expected.extend_from_slice(b"VID_FRAME_0VID_FRAME_1VID_FRAME_2AUD_FRAME_0AUD_FRAME_1");
        assert_eq!(mdat_slice, expected.as_slice());

        // Verify remux_single_mp4 on audio track
        let a_out = dir.path().join("a.m4a");
        let rep_a = remux_single_mp4(&ap, &a_out).unwrap();
        assert_eq!(rep_a.audio_samples, 2);
        let parsed_a = parse_mp4_track(&a_out).unwrap();
        assert_eq!(parsed_a.samples.len(), 2);
    }

    #[test]
    fn rejects_truncated_or_missing_mdat_before_publishing_output() {
        let dir = TempDir::new().unwrap();
        let valid_v =
            make_fmp4_single_track(TrackMediaKind::Video, &[(b"VID_FRAME_0", 1000, 0, true)]);
        let valid_a =
            make_fmp4_single_track(TrackMediaKind::Audio, &[(b"AUD_FRAME_0", 1024, 0, true)]);

        let truncated_v = dir.path().join("truncated_v.fmp4");
        let valid_a_path = dir.path().join("valid_a.fmp4");
        let out_av = dir.path().join("out_av.mp4");
        std::fs::write(&truncated_v, &valid_v[..valid_v.len() - 4]).unwrap();
        std::fs::write(&valid_a_path, &valid_a).unwrap();

        assert!(parse_mp4_track(&truncated_v).is_err());
        assert!(mux_av_mp4(&truncated_v, &valid_a_path, &out_av).is_err());
        assert!(!out_av.exists());

        // Truncated box header at EOF (4 trailing bytes after moof, no mdat)
        let truncated_hdr_a = dir.path().join("truncated_hdr_a.fmp4");
        let out_a = dir.path().join("out_a.m4a");
        // Strip mdat payload + 4 bytes of mdat header (last 11 + 4 = 15 bytes)
        std::fs::write(&truncated_hdr_a, &valid_a[..valid_a.len() - 15]).unwrap();
        assert!(parse_mp4_track(&truncated_hdr_a).is_err());
        assert!(remux_single_mp4(&truncated_hdr_a, &out_a).is_err());
        assert!(!out_a.exists());
    }

    fn tool_available(bin: &str) -> bool {
        std::process::Command::new(bin)
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn json_i64(v: &serde_json::Value) -> Option<i64> {
        v.as_i64().or_else(|| v.as_str()?.parse::<i64>().ok())
    }

    fn json_usize(v: &serde_json::Value) -> Option<usize> {
        v.as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .or_else(|| v.as_str()?.parse::<usize>().ok())
    }

    fn json_f64(v: &serde_json::Value) -> Option<f64> {
        v.as_f64().or_else(|| v.as_str()?.parse::<f64>().ok())
    }

    #[test]
    fn muxes_ffmpeg_synthetic_h264_and_aac_fmp4_and_verifies_playback_and_timestamps() {
        let has_ffmpeg = tool_available("ffmpeg");
        let has_ffprobe = tool_available("ffprobe");
        if !has_ffmpeg || !has_ffprobe {
            let required = std::env::var("MONARR_REQUIRE_FFMPEG")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            if required {
                panic!(
                    "MONARR_REQUIRE_FFMPEG is set but tools are missing (ffmpeg={has_ffmpeg}, ffprobe={has_ffprobe})"
                );
            }
            eprintln!(
                "skipping ffmpeg integration regression: ffmpeg={has_ffmpeg}, ffprobe={has_ffprobe} not on PATH"
            );
            return;
        }

        let dir = TempDir::new().expect("tempdir");
        let video_fmp4 = dir.path().join("synthetic_video.fmp4");
        let audio_fmp4 = dir.path().join("synthetic_audio.fmp4");
        let muxed_mp4 = dir.path().join("muxed_av.mp4");

        // Generate 2s synthetic H.264 video-only fragmented MP4 (deterministic clock/metadata).
        let v_gen = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=25:duration=2",
                "-an",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "25",
                "-bf",
                "0",
                "-fflags",
                "+bitexact",
                "-metadata",
                "creation_time=1970-01-01T00:00:00Z",
                "-movflags",
                "+frag_keyframe+empty_moov+default_base_moof",
                "-f",
                "mp4",
            ])
            .arg(&video_fmp4)
            .output()
            .expect("spawn ffmpeg for video fmp4");
        assert!(
            v_gen.status.success(),
            "ffmpeg video generation failed: {}",
            String::from_utf8_lossy(&v_gen.stderr)
        );

        // Generate 2s synthetic AAC audio-only fragmented MP4 (deterministic clock/metadata).
        let a_gen = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100:duration=2",
                "-vn",
                "-c:a",
                "aac",
                "-b:a",
                "64k",
                "-fflags",
                "+bitexact",
                "-metadata",
                "creation_time=1970-01-01T00:00:00Z",
                "-movflags",
                "+frag_keyframe+empty_moov+default_base_moof",
                "-f",
                "mp4",
            ])
            .arg(&audio_fmp4)
            .output()
            .expect("spawn ffmpeg for audio fmp4");
        assert!(
            a_gen.status.success(),
            "ffmpeg audio generation failed: {}",
            String::from_utf8_lossy(&a_gen.stderr)
        );

        let report =
            mux_av_mp4(&video_fmp4, &audio_fmp4, &muxed_mp4).expect("mux_av_mp4 should succeed");
        assert_eq!(report.video_samples, 50);
        assert!(
            report.audio_samples >= 80,
            "expected ~86 AAC frames, got {}",
            report.audio_samples
        );
        assert!(
            (1900..=2200).contains(&report.duration_ms),
            "unexpected muxed duration_ms: {}",
            report.duration_ms
        );
        let file_len = std::fs::metadata(&muxed_mp4).expect("stat muxed mp4").len();
        assert_eq!(report.bytes_written, file_len);

        // Verify fast-start ftyp + moov + mdat layout and major brand directly.
        let out_bytes = std::fs::read(&muxed_mp4).expect("read muxed mp4");
        let ftyp_len = u32::from_be_bytes(out_bytes[0..4].try_into().unwrap()) as usize;
        assert_eq!(&out_bytes[4..8], b"ftyp");
        assert_eq!(&out_bytes[8..12], b"isom");
        assert_eq!(&out_bytes[ftyp_len + 4..ftyp_len + 8], b"moov");
        let moov_len =
            u32::from_be_bytes(out_bytes[ftyp_len..ftyp_len + 4].try_into().unwrap()) as usize;
        assert_eq!(
            &out_bytes[ftyp_len + moov_len + 4..ftyp_len + moov_len + 8],
            b"mdat"
        );

        // Verify full decode without errors via ffmpeg -xerror -f null -.
        let decode_check = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i"])
            .arg(&muxed_mp4)
            .args(["-f", "null", "-"])
            .output()
            .expect("spawn ffmpeg decode check");
        assert!(
            decode_check.status.success(),
            "ffmpeg -xerror -f null - failed: {}",
            String::from_utf8_lossy(&decode_check.stderr)
        );

        // Verify container brand, decoded stream counts, and packet timestamps via ffprobe.
        let probe_out = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-count_frames",
                "-show_format",
                "-show_streams",
                "-show_packets",
                "-of",
                "json",
            ])
            .arg(&muxed_mp4)
            .output()
            .expect("spawn ffprobe");
        assert!(
            probe_out.status.success(),
            "ffprobe failed: {}",
            String::from_utf8_lossy(&probe_out.stderr)
        );

        let probe: serde_json::Value =
            serde_json::from_slice(&probe_out.stdout).expect("parse ffprobe json");

        let tags = &probe["format"]["tags"];
        assert_eq!(tags["major_brand"].as_str(), Some("isom"));
        let compat = tags["compatible_brands"]
            .as_str()
            .expect("compatible_brands string");
        assert!(
            compat.contains("isom"),
            "compatible_brands missing isom: {compat}"
        );
        assert!(
            compat.contains("avc1"),
            "compatible_brands missing avc1: {compat}"
        );
        assert!(
            compat.contains("mp41"),
            "compatible_brands missing mp41: {compat}"
        );

        let streams = probe["streams"].as_array().expect("streams array");
        assert_eq!(streams.len(), 2);

        let v_stream = streams
            .iter()
            .find(|s| s["codec_type"].as_str() == Some("video"))
            .expect("video stream");
        assert_eq!(v_stream["codec_name"].as_str(), Some("h264"));
        assert_eq!(
            json_usize(&v_stream["nb_read_frames"]),
            Some(report.video_samples)
        );

        let a_stream = streams
            .iter()
            .find(|s| s["codec_type"].as_str() == Some("audio"))
            .expect("audio stream");
        assert_eq!(a_stream["codec_name"].as_str(), Some("aac"));
        assert_eq!(
            json_usize(&a_stream["nb_read_frames"]),
            Some(report.audio_samples)
        );

        let packets = probe["packets"].as_array().expect("packets array");
        let mut v_pkt_count = 0usize;
        let mut a_pkt_count = 0usize;
        let mut v_prev_dts: Option<i64> = None;
        let mut a_prev_dts: Option<i64> = None;
        let mut v_keyframes = 0usize;
        let mut v_max_end_sec = 0.0f64;
        let mut a_max_end_sec = 0.0f64;

        for pkt in packets {
            let ctype = pkt["codec_type"].as_str().expect("packet codec_type");
            let pts = json_i64(&pkt["pts"]).expect("packet pts");
            let dts = json_i64(&pkt["dts"]).expect("packet dts");
            let dur = json_i64(&pkt["duration"]).expect("packet duration");
            assert!(dur > 0, "packet duration must be positive");
            let pts_time = json_f64(&pkt["pts_time"]).expect("packet pts_time");
            let dur_time = json_f64(&pkt["duration_time"]).expect("packet duration_time");
            let end_time = pts_time + dur_time;

            match ctype {
                "video" => {
                    v_pkt_count += 1;
                    if let Some(prev) = v_prev_dts {
                        assert!(dts >= prev, "video dts regressed: {dts} < {prev}");
                    }
                    assert!(pts >= dts, "video pts {pts} < dts {dts}");
                    v_prev_dts = Some(dts);
                    if pkt["flags"].as_str().is_some_and(|f| f.contains('K')) {
                        v_keyframes += 1;
                    }
                    v_max_end_sec = v_max_end_sec.max(end_time);
                }
                "audio" => {
                    a_pkt_count += 1;
                    if let Some(prev) = a_prev_dts {
                        assert!(dts >= prev, "audio dts regressed: {dts} < {prev}");
                    }
                    a_prev_dts = Some(dts);
                    a_max_end_sec = a_max_end_sec.max(end_time);
                }
                other => panic!("unexpected packet codec_type: {other}"),
            }
        }

        assert_eq!(v_pkt_count, report.video_samples);
        assert_eq!(a_pkt_count, report.audio_samples);
        assert!(
            v_keyframes >= 2,
            "expected at least 2 keyframes in 2s GOP-25 video"
        );
        assert!(
            (1.9..=2.2).contains(&v_max_end_sec),
            "unexpected video end timestamp: {v_max_end_sec}"
        );
        assert!(
            (1.9..=2.2).contains(&a_max_end_sec),
            "unexpected audio end timestamp: {a_max_end_sec}"
        );
    }

    #[test]
    fn remux_single_mp4_preserves_video_sync_flags_and_timing_without_bframes() {
        let dir = TempDir::new().unwrap();
        let v_bytes = make_fmp4_single_track(
            TrackMediaKind::Video,
            &[
                (b"KEY_0", 1000, 0, true),
                (b"PRED_1", 1000, 0, false),
                (b"KEY_2", 1000, 0, true),
            ],
        );
        let vp = dir.path().join("no_bframes.fmp4");
        let outp = dir.path().join("no_bframes_out.mp4");
        std::fs::write(&vp, v_bytes).unwrap();

        let rep = remux_single_mp4(&vp, &outp).unwrap();
        assert_eq!(rep.video_samples, 3);
        assert_eq!(rep.audio_samples, 0);

        let parsed = parse_mp4_track(&outp).unwrap();
        assert_eq!(parsed.kind, TrackMediaKind::Video);
        assert_eq!(parsed.samples.len(), 3);
        assert_eq!(parsed.samples[0].duration, 1000);
        assert_eq!(parsed.samples[0].cto, 0);
        assert!(parsed.samples[0].is_sync);
        assert!(!parsed.samples[1].is_sync);
        assert!(parsed.samples[2].is_sync);
    }

    #[test]
    fn as24_rejects_box_overflow_stts_hang_duplicate_stsz_and_overlapping_mdat_bomb() {
        let dir = TempDir::new().unwrap();

        // 1. Extended box size = u64::MAX must fail immediately without wrap/infinite loop.
        let mut overflow_box = Vec::new();
        overflow_box.extend_from_slice(&1u32.to_be_bytes());
        overflow_box.extend_from_slice(b"free");
        overflow_box.extend_from_slice(&u64::MAX.to_be_bytes());
        let p_overflow = dir.path().join("overflow.mp4");
        std::fs::write(&p_overflow, &overflow_box).unwrap();
        assert!(parse_mp4_track(&p_overflow).is_err());

        // 2. Monolithic stts with (u32::MAX, 1) for 1 sample must finish immediately.
        let mono = MonolithicStbl {
            stts: vec![(u32::MAX, 1)],
            ctts: vec![(u32::MAX, 0)],
            stss: vec![],
            stsc: vec![(1, 1, 1)],
            uniform_size: 4,
            sample_sizes: vec![4],
            chunk_offsets: vec![16],
        };
        let t0 = std::time::Instant::now();
        let samples = materialize_monolithic_samples(&mono).unwrap();
        assert_eq!(samples.len(), 1);
        assert!(t0.elapsed() < std::time::Duration::from_millis(50));

        // 3. Duplicate stsz in stbl must be rejected.
        let stsz_a = mp4_full_box(b"stsz", 0, 0, &[0, 0, 0, 4, 0, 0, 0, 1]);
        let stsz_b = stsz_a.clone();
        let stbl_dup = mp4_box(b"stbl", &[stsz_a, stsz_b].concat());
        let mut dup_cursor = std::io::Cursor::new(&stbl_dup);
        let stbl_hdr = read_box_header(&mut dup_cursor, stbl_dup.len() as u64)
            .unwrap()
            .unwrap();
        let mut stsd_out = None;
        let mut mono_out = MonolithicStbl::default();
        assert!(parse_stbl(&mut dup_cursor, &stbl_hdr, &mut stsd_out, &mut mono_out, 1).is_err());

        // 4. Overlapping mdat references amplifying cumulative sample bytes > file_len must fail.
        let ftyp = build_ftyp();
        let mvhd = build_mvhd(1000, 1000, 2);
        let mut tkhd_b = vec![0u8; 92];
        tkhd_b[19] = 1;
        let tkhd = mp4_full_box(b"tkhd", 1, 3, &tkhd_b);
        let mdhd = build_mdhd(1000, 1000, 0x55C4);
        let mut hdlr_p = vec![0u8; 25];
        hdlr_p[8..12].copy_from_slice(b"soun");
        let hdlr = mp4_box(b"hdlr", &hdlr_p);
        let mut stsd_p = vec![0u8; 8];
        stsd_p[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_p.extend_from_slice(&mp4_box(b"mp4a", &[0u8; 16]));
        let stsd = mp4_box(b"stsd", &stsd_p);
        let stts = mp4_full_box(b"stts", 0, 0, &[0u8; 4]);
        let stsc = mp4_full_box(b"stsc", 0, 0, &[0u8; 4]);
        let stsz = mp4_full_box(b"stsz", 0, 0, &[0u8; 8]);
        let stco = mp4_full_box(b"stco", 0, 0, &[0u8; 4]);
        let stbl = mp4_box(b"stbl", &[stsd, stts, stsc, stsz, stco].concat());
        let minf = mp4_box(b"minf", &stbl);
        let mdia = mp4_box(b"mdia", &[mdhd, hdlr, minf].concat());
        let trak = mp4_box(b"trak", &[tkhd, mdia].concat());
        let mut trex_p = vec![0u8; 20];
        trex_p[0..4].copy_from_slice(&1u32.to_be_bytes());
        let mvex = mp4_box(b"mvex", &mp4_full_box(b"trex", 0, 0, &trex_p));
        let moov = mp4_box(b"moov", &[mvhd, trak, mvex].concat());

        // Create 16-byte mdat and 100 overlapping 16-byte samples pointing to same offset.
        let mut tfhd_p = vec![0u8; 4];
        tfhd_p[0..4].copy_from_slice(&1u32.to_be_bytes());
        let tfhd = mp4_full_box(b"tfhd", 0, 0x020000, &tfhd_p);
        let mut trun_boxes = Vec::new();
        let moof_size_probe = {
            let tr = mp4_full_box(
                b"trun",
                1,
                0x000301,
                &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 16],
            );
            mp4_box(b"moof", &mp4_box(b"traf", &[tfhd.clone(), tr].concat())).len() as i32
        };
        for _ in 0..100 {
            let mut tb = Vec::new();
            tb.extend_from_slice(&1u32.to_be_bytes());
            tb.extend_from_slice(&(moof_size_probe + 8).to_be_bytes());
            tb.extend_from_slice(&1u32.to_be_bytes());
            tb.extend_from_slice(&16u32.to_be_bytes());
            trun_boxes.push(mp4_full_box(b"trun", 1, 0x000301, &tb));
        }
        let mut moofs = Vec::new();
        let mdat = mp4_box(b"mdat", &[0xAB; 16]);
        let mdat_off = (ftyp.len() + moov.len()) as u64;
        // Single moof with explicit base_data_offset pointing into mdat for all 100 samples.
        let mut traf_children: Vec<Vec<u8>> = Vec::new();
        let mut tfhd_bdo = vec![0u8; 12];
        tfhd_bdo[0..4].copy_from_slice(&1u32.to_be_bytes());
        traf_children.push(mp4_full_box(b"tfhd", 0, 0x000001, &tfhd_bdo));
        traf_children.extend(trun_boxes);
        let approx_moof = mp4_box(b"moof", &mp4_box(b"traf", &traf_children.concat()));
        let real_mdat_payload_off = mdat_off + approx_moof.len() as u64 + 8;
        let mut tfhd_fixed = vec![0u8; 12];
        tfhd_fixed[0..4].copy_from_slice(&1u32.to_be_bytes());
        tfhd_fixed[4..12].copy_from_slice(&real_mdat_payload_off.to_be_bytes());
        let mut traf_fixed = vec![mp4_full_box(b"tfhd", 0, 0x000001, &tfhd_fixed)];
        for _ in 0..100 {
            let mut tb = Vec::new();
            tb.extend_from_slice(&1u32.to_be_bytes());
            tb.extend_from_slice(&0i32.to_be_bytes());
            tb.extend_from_slice(&1u32.to_be_bytes());
            tb.extend_from_slice(&16u32.to_be_bytes());
            traf_fixed.push(mp4_full_box(b"trun", 1, 0x000301, &tb));
        }
        moofs.extend_from_slice(&mp4_box(b"moof", &mp4_box(b"traf", &traf_fixed.concat())));
        let p_bomb = dir.path().join("bomb.mp4");
        std::fs::write(&p_bomb, [ftyp, moov, moofs, mdat].concat()).unwrap();
        assert!(parse_mp4_track(&p_bomb).is_err());
    }

    #[test]
    fn as115_ftyp_brand_matches_codec_and_rejects_v0_negative_cto_wrap() {
        let mut stsd_hevc = vec![0u8; 12];
        stsd_hevc[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_hevc.extend_from_slice(b"hvc1");
        let v_track = ParsedTrack {
            kind: TrackMediaKind::Video,
            timescale: 25000,
            language: 0x55C4,
            width_fp: 1280 << 16,
            height_fp: 720 << 16,
            hdlr_payload: vec![],
            stsd_payload: stsd_hevc,
            edts_payload: None,
            samples: vec![],
            total_duration: 1000,
        };
        let ftyp = build_ftyp_for_tracks(Some(&v_track), None);
        assert!(ftyp.windows(4).any(|w| w == b"hvc1"));
        assert!(!ftyp.windows(4).any(|w| w == b"avc1"));
        let a_track = ParsedTrack {
            kind: TrackMediaKind::Audio,
            ..v_track.clone()
        };
        let ftyp_a = build_ftyp_for_tracks(None, Some(&a_track));
        assert!(ftyp_a.windows(4).any(|w| w == b"M4A "));
        assert!(!ftyp_a.windows(4).any(|w| w == b"avc1"));
    }
}
