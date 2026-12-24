use crate::epg::matcher::normalize_callsign;
use chrono::{NaiveDateTime, TimeZone, Utc};
use flate2::read::GzDecoder;
use monarr_core::{MonarrError, Result};
use monarr_db::livetv::{
    LiveTvEpgChannelRow, LiveTvEpgProgrammeRow, LiveTvEpgSourceRow, EPG_UPSERT_CHUNK_SIZE,
};
use monarr_db::Database;
use monarr_kernel::{
    send_with_ssrf_redirects_with_policy, HttpClientPool, IpScopePolicy, MAX_SSRF_REDIRECT_HOPS,
};
use quick_xml::events::Event as XmlEvent;
use quick_xml::{Reader as XmlReader, XmlVersion};
use reqwest::Method;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use tracing::warn;

/// Hard size cap (`256 MiB`) for temporary downloaded XMLTV payloads.
pub const MAX_EPG_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;
/// Hard decompressed byte cap (`512 MiB`) for `.xml.gz` XMLTV streams (gzip-bomb guard).
pub const MAX_XMLTV_DECOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
const XML_BUF_CAPACITY: usize = 64 * 1024;

/// Streaming `Read` wrapper enforcing a strict upper bound on decompressed bytes.
struct CappedReader<R> {
    inner: R,
    read_so_far: u64,
    limit: u64,
}

impl<R> CappedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            read_so_far: 0,
            limit,
        }
    }
}

impl<R: Read> Read for CappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining_plus_one = self
            .limit
            .saturating_add(1)
            .saturating_sub(self.read_so_far);
        if remaining_plus_one == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                format!(
                    "XMLTV decompressed payload exceeds {} byte gzip-bomb cap",
                    self.limit
                ),
            ));
        }
        let max_chunk = (buf.len() as u64).min(remaining_plus_one) as usize;
        let n = self.inner.read(&mut buf[..max_chunk])?;
        self.read_so_far = self.read_so_far.saturating_add(n as u64);
        if self.read_so_far > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                format!(
                    "XMLTV decompressed payload exceeds {} byte gzip-bomb cap",
                    self.limit
                ),
            ));
        }
        Ok(n)
    }
}

fn sanitize_tmp_source_id(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    if cleaned.is_empty() {
        "epg".to_string()
    } else {
        cleaned
    }
}

fn unique_epg_tmp_path(tmp_dir: &Path, source_id: &str) -> PathBuf {
    let safe = sanitize_tmp_source_id(source_id);
    tmp_dir.join(format!(
        "{safe}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ))
}

#[derive(Debug, Clone)]
pub struct XmltvIngestOutcome {
    pub not_modified: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub channels_seen: usize,
    pub programmes_upserted: usize,
    pub pruned: usize,
}

/// What one pass over an XMLTV document found.
#[derive(Debug, Default)]
struct XmltvParseStats {
    channels_seen: usize,
    programmes_seen: usize,
    /// The closing `</tv>` was read. A document cut off in between ends without a parse error.
    complete: bool,
    /// EPG channel IDs with at least one programme whose time could not be read.
    channels_with_rejects: HashSet<String>,
    programmes_rejected: usize,
}

enum EpgBatchMsg {
    Channels(Vec<LiveTvEpgChannelRow>),
    Programmes(Vec<LiveTvEpgProgrammeRow>),
}

/// RAII temp file cleanup under `<data_dir>/cache/epg-tmp/<source_id>.tmp`.
struct EpgTmpGuard(PathBuf);

impl Drop for EpgTmpGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Stable deterministic ID for `(epg_source_id, xmltv_id)` so re-syncs keep FK integrity
/// across `livetv_epg_channels`, `livetv_channels`, and `livetv_epg_programmes`.
pub fn deterministic_epg_channel_id(epg_source_id: &str, xmltv_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"monarr-livetv-epg-ch-v1:");
    hasher.update(epg_source_id.as_bytes());
    hasher.update(b":");
    hasher.update(xmltv_id.to_ascii_lowercase().as_bytes());
    format!("ec-{}", &hex::encode(hasher.finalize())[..24])
}

/// Parse an XMLTV timestamp into UTC epoch seconds.
///
/// Supports:
/// - `YYYYMMDDHHMMSS +HHMM` / `YYYYMMDDHHMMSS -HHMM` / `YYYYMMDDHHMMSS+HHMM`
/// - `YYYYMMDDHHMMSS +H:MM` and `YYYYMMDDHHMMSS +HH`
/// - `YYYYMMDDHHMMSS Z` / `YYYYMMDDHHMMSS UTC` and the zone names in [`named_zone_offset_mins`]
/// - Bare `YYYYMMDDHHMMSS` or `YYYYMMDDHHMM` -> **strictly UTC** (never host local TZ).
///
/// Any other zone text returns `None`: a wrong guess would shift every recording by hours.
pub fn parse_xmltv_timestamp(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 12 {
        return None;
    }
    let digits_end = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    let date_part = &s[..digits_end];
    let naive = match date_part.len() {
        14 => NaiveDateTime::parse_from_str(date_part, "%Y%m%d%H%M%S").ok()?,
        12 => NaiveDateTime::parse_from_str(date_part, "%Y%m%d%H%M").ok()?,
        8 => NaiveDateTime::parse_from_str(&format!("{date_part}000000"), "%Y%m%d%H%M%S").ok()?,
        _ => return None,
    };

    // Local wall time = UTC + offset => UTC = local - offset.
    let offset_mins = parse_zone_offset_mins(s[digits_end..].trim())?;
    Some(
        Utc.from_utc_datetime(&naive)
            .timestamp()
            .saturating_sub(offset_mins * 60),
    )
}

fn parse_zone_offset_mins(zone: &str) -> Option<i64> {
    if zone.is_empty() {
        return Some(0);
    }
    let sign = match zone.as_bytes()[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return named_zone_offset_mins(zone),
    };
    let digits = zone[1..].split_whitespace().next()?;
    let (hours, mins) = match digits.split_once(':') {
        Some((h, m)) if m.len() == 2 => (h, m),
        Some(_) => return None,
        None if digits.len() == 3 || digits.len() == 4 => {
            digits.split_at_checked(digits.len() - 2)?
        }
        None => (digits, "0"),
    };
    let is_number = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    if hours.len() > 2 || !is_number(hours) || !is_number(mins) {
        return None;
    }
    let (hours, mins) = (hours.parse::<i64>().ok()?, mins.parse::<i64>().ok()?);
    (hours <= 14 && mins < 60).then_some(sign * (hours * 60 + mins))
}

/// Offsets of the zone abbreviations seen in XMLTV feeds. Names that mean different offsets in
/// different regions (such as `IST`) are left out on purpose, except the North American ones.
fn named_zone_offset_mins(name: &str) -> Option<i64> {
    let mins = match name.to_ascii_uppercase().as_str() {
        "Z" | "UTC" | "UT" | "GMT" | "WET" => 0,
        "BST" | "WEST" | "CET" | "MEZ" => 60,
        "CEST" | "MESZ" | "EET" | "SAST" => 2 * 60,
        "EEST" | "MSK" => 3 * 60,
        "AWST" => 8 * 60,
        "JST" | "KST" => 9 * 60,
        "ACST" => 9 * 60 + 30,
        "AEST" => 10 * 60,
        "ACDT" => 10 * 60 + 30,
        "AEDT" => 11 * 60,
        "NZST" => 12 * 60,
        "NZDT" => 13 * 60,
        "NST" => -(3 * 60 + 30),
        "NDT" => -(2 * 60 + 30),
        "ADT" => -3 * 60,
        "AST" | "EDT" => -4 * 60,
        "EST" | "CDT" => -5 * 60,
        "CST" | "MDT" => -6 * 60,
        "MST" | "PDT" => -7 * 60,
        "PST" | "AKDT" => -8 * 60,
        "AKST" => -9 * 60,
        "HST" => -10 * 60,
        _ => return None,
    };
    Some(mins)
}

/// Parse `xmltv_ns` episode numbering (`season.episode.part`, 0-indexed -> 1-indexed)
/// or `onscreen` (`S01E02`) into `(season_num, episode_num)`.
pub fn parse_episode_num(system: &str, text: &str) -> (Option<i64>, Option<i64>) {
    let t = text.trim();
    if t.is_empty() {
        return (None, None);
    }
    if system.eq_ignore_ascii_case("xmltv_ns") {
        let mut parts = t.split('.');
        let s = parts
            .next()
            .and_then(|p| p.split('/').next())
            .and_then(|p| p.trim().parse::<i64>().ok())
            .map(|n| n + 1);
        let e = parts
            .next()
            .and_then(|p| p.split('/').next())
            .and_then(|p| p.trim().parse::<i64>().ok())
            .map(|n| n + 1);
        return (s, e);
    }
    // Fallback: SxxEyy
    let upper = t.to_ascii_uppercase();
    if let Some(s_pos) = upper.find('S') {
        let rest = &upper[s_pos + 1..];
        if let Some(e_pos) = rest.find('E') {
            let s = rest[..e_pos].trim().parse::<i64>().ok();
            let e_digits: String = rest[e_pos + 1..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            let e = e_digits.parse::<i64>().ok();
            if s.is_some() || e.is_some() {
                return (s, e);
            }
        }
    }
    (None, None)
}

/// Download a remote XMLTV (`.xml` or `.xml.gz`) source with conditional `ETag`/`If-Modified-Since`
/// via SSRF-safe redirects into `<data_dir>/cache/epg-tmp/<source_id>.tmp`, then stream-parse and
/// commit into SQLite in bounded 500-row batches.
pub async fn sync_xmltv_url(
    db: &Database,
    http: &HttpClientPool,
    data_dir: &Path,
    source: &LiveTvEpgSourceRow,
    download_url: &str,
    headers: &HashMap<String, String>,
) -> Result<XmltvIngestOutcome> {
    let etag_hdr = source.etag.clone();
    let lm_hdr = source.last_modified.clone();
    let extra_headers = headers.clone();

    let policy = if source.allow_private_ip {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    let mut resp = send_with_ssrf_redirects_with_policy(
        http,
        Method::GET,
        download_url,
        policy,
        true,
        MAX_SSRF_REDIRECT_HOPS,
        move |mut rb, is_same_origin| {
            if let Some(ref e) = etag_hdr {
                if !e.trim().is_empty() {
                    rb = rb.header(reqwest::header::IF_NONE_MATCH, e.as_str());
                }
            }
            if let Some(ref lm) = lm_hdr {
                if !lm.trim().is_empty() {
                    rb = rb.header(reqwest::header::IF_MODIFIED_SINCE, lm.as_str());
                }
            }
            if is_same_origin {
                for (k, v) in &extra_headers {
                    rb = rb.header(k.as_str(), v.as_str());
                }
            }
            rb
        },
    )
    .await?;

    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(XmltvIngestOutcome {
            not_modified: true,
            etag: source.etag.clone(),
            last_modified: source.last_modified.clone(),
            channels_seen: usize::try_from(source.last_channel_count).unwrap_or(0),
            programmes_upserted: 0,
            pruned: 0,
        });
    }

    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "XMLTV source '{}' returned HTTP {}",
            source.name,
            resp.status().as_u16()
        )));
    }

    let new_etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let new_lm = resp
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let tmp_dir = data_dir.join("cache").join("epg-tmp");
    tokio::fs::create_dir_all(&tmp_dir).await?;
    let tmp_path = unique_epg_tmp_path(&tmp_dir, &source.id);
    let _guard = EpgTmpGuard(tmp_path.clone());

    let mut file = tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp_path)
        .await?;
    let mut written: u64 = 0;
    loop {
        let chunk_opt = tokio::time::timeout(std::time::Duration::from_secs(30), resp.chunk())
            .await
            .map_err(|_| MonarrError::Network("XMLTV download stalled (idle timeout)".into()))?
            .map_err(|e| {
                let msg = monarr_kernel::redact_error(&MonarrError::Network(e.to_string()));
                MonarrError::Network(format!("XMLTV download error: {msg}"))
            })?;
        let Some(chunk) = chunk_opt else {
            break;
        };
        written = written.saturating_add(chunk.len() as u64);
        if written > MAX_EPG_DOWNLOAD_BYTES {
            return Err(MonarrError::Policy(format!(
                "XMLTV payload exceeds {MAX_EPG_DOWNLOAD_BYTES} byte safety cap"
            )));
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);

    let mut outcome = ingest_xmltv_file(db, source, &tmp_path).await?;
    outcome.etag = new_etag;
    outcome.last_modified = new_lm;
    Ok(outcome)
}

/// Stream-parse a local `.xml` or `.xml.gz` file on `spawn_blocking` with O(1) RAM (`BufReader(64 KiB)`
/// + auto-detected `GzDecoder` on `0x1f 0x8b`), filtering out-of-window and unmatched channels.
///
/// Commits in 500-row SQLite transactions and prunes expired programmes in `LIMIT 2000` batches.
pub async fn ingest_xmltv_file(
    db: &Database,
    source: &LiveTvEpgSourceRow,
    path: &Path,
) -> Result<XmltvIngestOutcome> {
    let now_utc = Utc::now().timestamp();
    let past_cutoff = now_utc.saturating_sub(source.retention_past_hours.max(1) * 3600);
    let future_cutoff = now_utc.saturating_add(source.retention_future_hours.max(1) * 3600);

    // Build matched channel filter set when `ingest_matched_only == true`.
    let matched_filter: Option<HashSet<String>> = if source.ingest_matched_only {
        let mut allowed = HashSet::new();
        let channels = db.list_livetv_channels_all().await?;
        let existing_epg = db.list_livetv_epg_channels(Some(&source.id)).await?;
        let epg_id_to_xmltv: HashMap<String, String> = existing_epg
            .into_iter()
            .map(|ec| (ec.id, ec.xmltv_id.to_ascii_lowercase()))
            .collect();
        for ch in &channels {
            if let Some(ec_id) = &ch.epg_channel_id {
                if let Some(xid) = epg_id_to_xmltv.get(ec_id) {
                    allowed.insert(xid.clone());
                }
            }
            // Also include slug so newly created channels get programmes immediately.
            allowed.insert(ch.slug.to_ascii_lowercase());
        }
        // Single bulk SQL query for all bound stream tvg_ids (avoids N+1 query per channel).
        if let Ok(tvg_ids) = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT DISTINCT LOWER(TRIM(s.tvg_id))
                         FROM livetv_channel_streams cs
                         INNER JOIN livetv_streams s ON s.id = cs.stream_id
                         WHERE s.tvg_id IS NOT NULL AND TRIM(s.tvg_id) != ''",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
        {
            for tid in tvg_ids {
                if !tid.is_empty() {
                    allowed.insert(tid);
                }
            }
        }
        Some(allowed)
    } else {
        None
    };

    let file_path = path.to_path_buf();
    let epg_source_id = source.id.clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<EpgBatchMsg>(4);

    let parse_handle = tokio::task::spawn_blocking(move || -> Result<XmltvParseStats> {
        let mut file = File::open(&file_path).map_err(|e| {
            MonarrError::Storage(format!(
                "failed opening XMLTV file '{}': {e}",
                file_path.display()
            ))
        })?;
        let mut magic = [0u8; 2];
        let n = file.read(&mut magic)?;
        file.seek(SeekFrom::Start(0))?;

        if n == 2 && magic == [0x1f, 0x8b] {
            let gz = GzDecoder::new(BufReader::with_capacity(XML_BUF_CAPACITY, file));
            let capped = CappedReader::new(gz, MAX_XMLTV_DECOMPRESSED_BYTES);
            let reader = BufReader::with_capacity(XML_BUF_CAPACITY, capped);
            stream_parse_xmltv(
                reader,
                &epg_source_id,
                past_cutoff,
                future_cutoff,
                matched_filter.as_ref(),
                &tx,
            )
        } else {
            let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
            if file_len > MAX_XMLTV_DECOMPRESSED_BYTES {
                return Err(MonarrError::Policy(format!(
                    "XMLTV file exceeds {MAX_XMLTV_DECOMPRESSED_BYTES} byte safety cap"
                )));
            }
            let reader = BufReader::with_capacity(XML_BUF_CAPACITY, file);
            stream_parse_xmltv(
                reader,
                &epg_source_id,
                past_cutoff,
                future_cutoff,
                matched_filter.as_ref(),
                &tx,
            )
        }
    });

    let mut channels_upserted = 0usize;
    let mut programmes_upserted = 0usize;
    let mut seen_starts: HashMap<String, HashSet<i64>> = HashMap::new();
    while let Some(msg) = rx.recv().await {
        match msg {
            EpgBatchMsg::Channels(batch) => {
                channels_upserted += db.upsert_livetv_epg_channels_batch(&batch).await?;
            }
            EpgBatchMsg::Programmes(batch) => {
                programmes_upserted += db.upsert_livetv_epg_programmes_chunked(&batch).await?;
                for p in batch {
                    seen_starts
                        .entry(p.epg_channel_id)
                        .or_default()
                        .insert(p.start_utc);
                }
            }
        }
    }

    let stats = parse_handle
        .await
        .map_err(|e| MonarrError::Internal(format!("XMLTV blocking parser panicked: {e}")))??;

    if stats.programmes_rejected > 0 {
        warn!(
            epg_source_id = %source.id,
            rejected = stats.programmes_rejected,
            channels = stats.channels_with_rejects.len(),
            "skipped XMLTV programmes with an unreadable time or unknown time zone"
        );
    }
    let mut pruned = db.prune_livetv_epg_programmes(past_cutoff).await?;
    if stats.complete {
        seen_starts.retain(|ec_id, _| !stats.channels_with_rejects.contains(ec_id));
        pruned += delete_unseen_programmes(db, seen_starts, future_cutoff).await?;
    }

    Ok(XmltvIngestOutcome {
        not_modified: false,
        etag: source.etag.clone(),
        last_modified: source.last_modified.clone(),
        channels_seen: stats.channels_seen.max(channels_upserted),
        programmes_upserted,
        pruned,
    })
}

/// After a complete ingest, delete the future programmes the guide no longer lists on the
/// channels it did list. Otherwise a programme that moved stays at its old time as well.
pub(super) async fn delete_unseen_programmes(
    db: &Database,
    seen_starts: HashMap<String, HashSet<i64>>,
    future_cutoff: i64,
) -> Result<usize> {
    let now_utc = Utc::now().timestamp();
    let mut deleted = 0usize;
    for (epg_channel_id, starts) in seen_starts {
        deleted += db
            .delete_unseen_livetv_epg_programmes(&epg_channel_id, starts, now_utc, future_cutoff)
            .await?;
    }
    Ok(deleted)
}

fn stream_parse_xmltv<R: BufRead>(
    reader: R,
    epg_source_id: &str,
    past_cutoff: i64,
    future_cutoff: i64,
    matched_filter: Option<&HashSet<String>>,
    tx: &tokio::sync::mpsc::Sender<EpgBatchMsg>,
) -> Result<XmltvParseStats> {
    let mut xml = XmlReader::from_reader(reader);
    xml.config_mut().trim_text(false);

    let mut buf = Vec::with_capacity(4096);
    let mut chan_batch: Vec<LiveTvEpgChannelRow> = Vec::with_capacity(EPG_UPSERT_CHUNK_SIZE);
    let mut prog_batch: Vec<LiveTvEpgProgrammeRow> = Vec::with_capacity(EPG_UPSERT_CHUNK_SIZE);
    let mut seen_channel_ids: HashSet<String> = HashSet::new();
    let mut stats = XmltvParseStats::default();

    // Active element state
    let mut cur_chan_id: Option<String> = None;
    let mut cur_chan_display: Option<String> = None;
    let mut cur_chan_icon: Option<String> = None;

    let mut cur_prog: Option<LiveTvEpgProgrammeRow> = None;
    let mut cur_prog_ep_system: Option<String> = None;
    let mut active_text_tag: Option<String> = None;
    let mut text_buf = String::with_capacity(256);

    loop {
        buf.clear();
        match xml.read_event_into(&mut buf) {
            Ok(XmlEvent::Eof) => break,
            Ok(XmlEvent::Start(ref e)) => {
                let tag = local_tag_name(e.name().as_ref());
                match tag.as_str() {
                    "channel" => {
                        let mut id = None;
                        for attr in e.attributes().flatten() {
                            if local_tag_name(attr.key.as_ref()) == "id" {
                                id = Some(attr_val(&attr));
                            }
                        }
                        cur_chan_id = id.filter(|s| !s.trim().is_empty());
                        cur_chan_display = None;
                        cur_chan_icon = None;
                    }
                    "icon" => {
                        let mut src = None;
                        for attr in e.attributes().flatten() {
                            if local_tag_name(attr.key.as_ref()) == "src" {
                                src = Some(attr_val(&attr));
                            }
                        }
                        if let Some(u) =
                            src.filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                        {
                            if cur_prog.is_some() {
                                if let Some(p) = cur_prog.as_mut() {
                                    if p.icon_url_hint.is_none() {
                                        p.icon_url_hint = Some(u);
                                    }
                                }
                            } else if cur_chan_id.is_some() && cur_chan_icon.is_none() {
                                cur_chan_icon = Some(u);
                            }
                        }
                    }
                    "programme" => {
                        let mut start_s = None;
                        let mut stop_s = None;
                        let mut chan_s = None;
                        let mut catchup_s = None;
                        for attr in e.attributes().flatten() {
                            match local_tag_name(attr.key.as_ref()).as_str() {
                                "start" => start_s = Some(attr_val(&attr)),
                                "stop" => stop_s = Some(attr_val(&attr)),
                                "channel" => chan_s = Some(attr_val(&attr)),
                                "catchup-id" => catchup_s = Some(attr_val(&attr)),
                                _ => {}
                            }
                        }
                        if let Some(ch_xmltv) = chan_s.filter(|s| !s.trim().is_empty()) {
                            let allowed = matched_filter.is_none_or(|set| {
                                !set.is_empty() && set.contains(&ch_xmltv.to_ascii_lowercase())
                            });
                            // A missing stop time gets a default length; an unreadable one does not.
                            let times = start_s
                                .as_deref()
                                .and_then(parse_xmltv_timestamp)
                                .and_then(|start| match stop_s.as_deref().map(str::trim) {
                                    None | Some("") => Some((start, start + 1800)),
                                    Some(stop) => parse_xmltv_timestamp(stop).map(|t| (start, t)),
                                });
                            let Some((start_ts, stop_ts)) = times else {
                                if allowed {
                                    stats.programmes_rejected += 1;
                                    stats.channels_with_rejects.insert(
                                        deterministic_epg_channel_id(epg_source_id, &ch_xmltv),
                                    );
                                }
                                continue;
                            };
                            let in_window = stop_ts > past_cutoff
                                && start_ts < future_cutoff
                                && stop_ts > start_ts;
                            if in_window && allowed {
                                let ec_id = deterministic_epg_channel_id(epg_source_id, &ch_xmltv);
                                // Ensure parent epg_channel exists before inserting programmes (FK safety).
                                if seen_channel_ids.insert(ec_id.clone()) {
                                    chan_batch.push(LiveTvEpgChannelRow {
                                        id: ec_id.clone(),
                                        epg_source_id: epg_source_id.to_string(),
                                        xmltv_id: ch_xmltv.clone(),
                                        display_name: ch_xmltv.clone(),
                                        normalized_name: normalize_callsign(&ch_xmltv),
                                        icon_url_hint: None,
                                    });
                                    stats.channels_seen += 1;
                                }
                                // Flush pending channels before sending any programmes so FKs are always satisfied.
                                if !chan_batch.is_empty() {
                                    let send_ch = std::mem::take(&mut chan_batch);
                                    tx.blocking_send(EpgBatchMsg::Channels(send_ch)).map_err(
                                        |_| MonarrError::Internal("EPG consumer dropped".into()),
                                    )?;
                                }
                                cur_prog = Some(LiveTvEpgProgrammeRow {
                                    id: 0,
                                    epg_channel_id: ec_id,
                                    start_utc: start_ts,
                                    stop_utc: stop_ts,
                                    title: String::new(),
                                    subtitle: None,
                                    description: None,
                                    category: None,
                                    icon_url_hint: None,
                                    season_num: None,
                                    episode_num: None,
                                    catchup_id: catchup_s.filter(|s| !s.trim().is_empty()),
                                    flags: 0,
                                });
                            }
                        }
                    }
                    "display-name" if cur_chan_id.is_some() => {
                        active_text_tag = Some(tag);
                        text_buf.clear();
                    }
                    "title" | "sub-title" | "desc" | "category" if cur_prog.is_some() => {
                        active_text_tag = Some(tag);
                        text_buf.clear();
                    }
                    "episode-num" if cur_prog.is_some() => {
                        let mut sys = String::new();
                        for attr in e.attributes().flatten() {
                            if local_tag_name(attr.key.as_ref()) == "system" {
                                sys = attr_val(&attr);
                            }
                        }
                        cur_prog_ep_system = Some(sys);
                        active_text_tag = Some(tag);
                        text_buf.clear();
                    }
                    "new" | "premiere" | "live" if cur_prog.is_some() => {
                        if let Some(p) = cur_prog.as_mut() {
                            p.flags |= match tag.as_str() {
                                "new" => 1,
                                "premiere" => 2,
                                "live" => 4,
                                _ => 0,
                            };
                        }
                    }
                    _ => {}
                }
            }
            Ok(XmlEvent::Empty(ref e)) => {
                let tag = local_tag_name(e.name().as_ref());
                match tag.as_str() {
                    "icon" => {
                        let mut src = None;
                        for attr in e.attributes().flatten() {
                            if local_tag_name(attr.key.as_ref()) == "src" {
                                src = Some(attr_val(&attr));
                            }
                        }
                        if let Some(u) =
                            src.filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                        {
                            if let Some(p) = cur_prog.as_mut() {
                                if p.icon_url_hint.is_none() {
                                    p.icon_url_hint = Some(u);
                                }
                            } else if cur_chan_id.is_some() && cur_chan_icon.is_none() {
                                cur_chan_icon = Some(u);
                            }
                        }
                    }
                    "new" | "premiere" | "live" if cur_prog.is_some() => {
                        if let Some(p) = cur_prog.as_mut() {
                            p.flags |= match tag.as_str() {
                                "new" => 1,
                                "premiere" => 2,
                                "live" => 4,
                                _ => 0,
                            };
                        }
                    }
                    _ => {}
                }
            }
            Ok(XmlEvent::Text(ref e)) if active_text_tag.is_some() => {
                if text_buf.len() < XML_BUF_CAPACITY {
                    let txt = e
                        .decode()
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).to_string());
                    push_capped_utf8(&mut text_buf, &txt, XML_BUF_CAPACITY);
                }
            }
            Ok(XmlEvent::GeneralRef(ref e)) if active_text_tag.is_some() => {
                if text_buf.len() < XML_BUF_CAPACITY {
                    let resolved = if let Ok(Some(ch)) = e.resolve_char_ref() {
                        ch.to_string()
                    } else {
                        let raw = e.decode().unwrap_or_default();
                        quick_xml::escape::resolve_xml_entity(&raw)
                            .unwrap_or_default()
                            .to_string()
                    };
                    push_capped_utf8(&mut text_buf, &resolved, XML_BUF_CAPACITY);
                }
            }
            Ok(XmlEvent::CData(ref e)) if active_text_tag.is_some() => {
                if text_buf.len() < XML_BUF_CAPACITY {
                    let txt = String::from_utf8_lossy(e.as_ref());
                    push_capped_utf8(&mut text_buf, &txt, XML_BUF_CAPACITY);
                }
            }
            Ok(XmlEvent::End(ref e)) => {
                let tag = local_tag_name(e.name().as_ref());
                if active_text_tag.as_deref() == Some(tag.as_str()) {
                    let val = text_buf.trim().to_string();
                    match tag.as_str() {
                        "display-name" => {
                            if cur_chan_display.is_none() && !val.is_empty() {
                                cur_chan_display = Some(val);
                            }
                        }
                        "title" => {
                            if let Some(p) = cur_prog.as_mut() {
                                if p.title.is_empty() && !val.is_empty() {
                                    p.title = val;
                                }
                            }
                        }
                        "sub-title" => {
                            if let Some(p) = cur_prog.as_mut() {
                                if p.subtitle.is_none() && !val.is_empty() {
                                    p.subtitle = Some(val);
                                }
                            }
                        }
                        "desc" => {
                            if let Some(p) = cur_prog.as_mut() {
                                if p.description.is_none() && !val.is_empty() {
                                    p.description = Some(val);
                                }
                            }
                        }
                        "category" => {
                            if let Some(p) = cur_prog.as_mut() {
                                if p.category.is_none() && !val.is_empty() {
                                    p.category = Some(val);
                                }
                            }
                        }
                        "episode-num" => {
                            if let Some(p) = cur_prog.as_mut() {
                                let sys = cur_prog_ep_system.take().unwrap_or_default();
                                let (s, ep) = parse_episode_num(&sys, &val);
                                if p.season_num.is_none() {
                                    p.season_num = s;
                                }
                                if p.episode_num.is_none() {
                                    p.episode_num = ep;
                                }
                            }
                        }
                        _ => {}
                    }
                    active_text_tag = None;
                    text_buf.clear();
                } else if tag == "channel" {
                    if let Some(xid) = cur_chan_id.take() {
                        let ec_id = deterministic_epg_channel_id(epg_source_id, &xid);
                        let disp = cur_chan_display.take().unwrap_or_else(|| xid.clone());
                        let icon = cur_chan_icon.take();
                        if seen_channel_ids.insert(ec_id.clone()) {
                            let norm = normalize_callsign(&disp);
                            chan_batch.push(LiveTvEpgChannelRow {
                                id: ec_id,
                                epg_source_id: epg_source_id.to_string(),
                                xmltv_id: xid,
                                display_name: disp,
                                normalized_name: norm,
                                icon_url_hint: icon,
                            });
                            stats.channels_seen += 1;
                            if chan_batch.len() >= EPG_UPSERT_CHUNK_SIZE {
                                let send_ch = std::mem::take(&mut chan_batch);
                                tx.blocking_send(EpgBatchMsg::Channels(send_ch))
                                    .map_err(|_| {
                                        MonarrError::Internal("EPG consumer dropped".into())
                                    })?;
                            }
                        }
                    }
                } else if tag == "tv" {
                    stats.complete = true;
                } else if tag == "programme" {
                    if let Some(mut prog) = cur_prog.take() {
                        if prog.title.is_empty() {
                            prog.title = "Untitled Programme".into();
                        }
                        prog_batch.push(prog);
                        stats.programmes_seen += 1;
                        if prog_batch.len() >= EPG_UPSERT_CHUNK_SIZE {
                            let send_p = std::mem::take(&mut prog_batch);
                            tx.blocking_send(EpgBatchMsg::Programmes(send_p))
                                .map_err(|_| {
                                    MonarrError::Internal("EPG consumer dropped".into())
                                })?;
                        }
                    }
                }
            }
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("gzip-bomb cap") {
                    return Err(MonarrError::Policy(msg));
                }
                return Err(MonarrError::Parse(format!(
                    "XMLTV parse error at byte {}: {e}",
                    xml.buffer_position()
                )));
            }
            _ => {}
        }
    }

    if !chan_batch.is_empty() {
        let _ = tx.blocking_send(EpgBatchMsg::Channels(chan_batch));
    }
    if !prog_batch.is_empty() {
        let _ = tx.blocking_send(EpgBatchMsg::Programmes(prog_batch));
    }

    Ok(stats)
}

fn push_capped_utf8(dst: &mut String, src: &str, max_bytes: usize) {
    let rem = max_bytes.saturating_sub(dst.len());
    if rem == 0 {
        return;
    }
    if src.len() <= rem {
        dst.push_str(src);
        return;
    }
    let mut end = rem;
    while end > 0 && !src.is_char_boundary(end) {
        end -= 1;
    }
    dst.push_str(&src[..end]);
}

fn local_tag_name(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    match s.rsplit_once(':') {
        Some((_, local)) => local.to_ascii_lowercase(),
        None => s.to_ascii_lowercase(),
    }
}

fn attr_val(attr: &quick_xml::events::attributes::Attribute<'_>) -> String {
    attr.normalized_value(XmlVersion::Implicit1_0)
        .map(|s| s.into_owned())
        .unwrap_or_else(|_| String::from_utf8_lossy(attr.value.as_ref()).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::{Cursor, Write};

    #[test]
    fn capped_xmltv_gz_reader_blocks_gzip_bomb_and_unique_tmp_paths_never_collide() {
        let mut enc = GzEncoder::new(Vec::new(), Compression::best());
        enc.write_all(b"<tv>").unwrap();
        let pad = vec![b' '; 8192];
        for _ in 0..32 {
            enc.write_all(&pad).unwrap();
        }
        enc.write_all(b"</tv>").unwrap();
        let gz_bytes = enc.finish().unwrap();
        assert!(gz_bytes.len() < 4096, "payload should compress tightly");

        let gz = GzDecoder::new(Cursor::new(gz_bytes));
        let capped = CappedReader::new(gz, 64 * 1024);
        let reader = BufReader::with_capacity(8192, capped);
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let err = stream_parse_xmltv(reader, "src-bomb", 0, i64::MAX, None, &tx)
            .expect_err("gzip bomb exceeding decompressed limit must fail closed");
        assert!(
            matches!(err, MonarrError::Policy(_)),
            "expected Policy error for gzip bomb, got {err:?}"
        );

        let dir = Path::new("/tmp/epg-test");
        let p1 = unique_epg_tmp_path(dir, "../evil/src");
        let p2 = unique_epg_tmp_path(dir, "../evil/src");
        assert_ne!(p1, p2);
        assert_eq!(p1.parent(), Some(dir));
        assert!(!p1.file_name().unwrap().to_string_lossy().contains(".."));
    }

    #[test]
    fn ingest_matched_only_with_empty_channel_filter_catalogs_channels_and_skips_programmes() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<tv>
  <channel id="ESPN.us"><display-name>ESPN</display-name></channel>
  <channel id="CNN.us"><display-name>CNN</display-name></channel>
  <programme start="20261211120000 +0000" stop="20261211130000 +0000" channel="ESPN.us">
    <title>SportsCenter</title>
  </programme>
  <programme start="20261211120000 +0000" stop="20261211130000 +0000" channel="CNN.us">
    <title>Newsroom</title>
  </programme>
</tv>"#;
        let empty_filter = HashSet::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let stats = stream_parse_xmltv(
            BufReader::new(Cursor::new(xml.as_bytes())),
            "epg-1",
            0,
            i64::MAX,
            Some(&empty_filter),
            &tx,
        )
        .unwrap();
        drop(tx);
        let mut ch_count = 0usize;
        let mut prog_count = 0usize;
        while let Ok(msg) = rx.try_recv() {
            match msg {
                EpgBatchMsg::Channels(v) => ch_count += v.len(),
                EpgBatchMsg::Programmes(v) => prog_count += v.len(),
            }
        }
        assert_eq!(stats.channels_seen, 2);
        assert_eq!(ch_count, 2);
        assert_eq!(stats.programmes_seen, 0);
        assert_eq!(prog_count, 0);
    }

    #[tokio::test]
    async fn xmltv_ingest_handles_case_variant_duplicate_channels_and_resync_casing() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("epg.db")).unwrap();
        let now = Utc::now().to_rfc3339();
        db.upsert_livetv_epg_source(&LiveTvEpgSourceRow {
            id: "epg-dup".into(),
            name: "Dup EPG".into(),
            kind: "xmltv_file".into(),
            source_id: None,
            vault_secret_key: None,
            url_hint: None,
            etag: None,
            last_modified: None,
            ingest_matched_only: false,
            allow_private_ip: false,
            refresh_interval_secs: 21600,
            retention_future_hours: 168,
            retention_past_hours: 4,
            priority: 100,
            enabled: true,
            last_sync_at: None,
            last_channel_count: 0,
            last_programme_count: 0,
            last_error: None,
            created_at: now.clone(),
            updated_at: now,
        })
        .await
        .unwrap();

        let p = dir.path().join("guide.xml");
        let xml1 = format!(
            "<?xml version=\"1.0\"?><tv>\
             <channel id=\"FOX.us\"><display-name>FOX</display-name></channel>\
             <channel id=\"fox.us\"><display-name>fox</display-name></channel>\
             <programme start=\"{start}\" stop=\"{stop}\" channel=\"FOX.us\"><title>Show A</title></programme>\
             </tv>",
            start = (Utc::now() - chrono::Duration::minutes(10)).format("%Y%m%d%H%M%S +0000"),
            stop = (Utc::now() + chrono::Duration::minutes(50)).format("%Y%m%d%H%M%S +0000"),
        );
        std::fs::write(&p, xml1).unwrap();
        let src = db.get_livetv_epg_source("epg-dup").await.unwrap().unwrap();
        let res1 = ingest_xmltv_file(&db, &src, &p).await.unwrap();
        assert_eq!(res1.channels_seen, 1);
        assert_eq!(res1.programmes_upserted, 1);

        // Re-sync with swapped casing across syncs (`fox.us` -> `FOX.us` collision on primary key `id`).
        let xml2 = format!(
            "<?xml version=\"1.0\"?><tv>\
             <channel id=\"fox.us\"><display-name>FOX Renamed</display-name></channel>\
             <programme start=\"{start}\" stop=\"{stop}\" channel=\"fox.us\"><title>Show B</title></programme>\
             </tv>",
            start = (Utc::now() - chrono::Duration::minutes(10)).format("%Y%m%d%H%M%S +0000"),
            stop = (Utc::now() + chrono::Duration::minutes(50)).format("%Y%m%d%H%M%S +0000"),
        );
        std::fs::write(&p, xml2).unwrap();
        let res2 = ingest_xmltv_file(&db, &src, &p).await.unwrap();
        assert_eq!(res2.channels_seen, 1);
        assert_eq!(res2.programmes_upserted, 1);
    }
}
