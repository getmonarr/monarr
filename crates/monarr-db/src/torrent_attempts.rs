//! Durable dispatch fence for catalog and manual torrents. Never persist the magnet,
//! authenticated fetch URL or metainfo. An absent receipt is an unknown outcome.
use crate::transfers::is_release_blocked_in_tx;
use crate::Database;
use chrono::Utc;
use monarr_core::{
    MonarrError, Result, TransferAttemptRef, TransferBackendKind, TransferBinding, TransferInfo,
};
use rusqlite::{params, OptionalExtension, Transaction};
use std::collections::{BTreeMap, BTreeSet};

fn db_err(err: impl std::fmt::Display) -> MonarrError {
    MonarrError::Database(err.to_string())
}

const PRE_SUBMIT_RESERVATION_LEASE_MS: i64 = 90_000;

pub(crate) fn next_attempt_revision_tx(tx: &Transaction<'_>) -> Result<i64> {
    tx.query_row(
        "INSERT INTO kv_settings (key, value_json, updated_at)
         VALUES ('claim_revision_clock:v1', '1', strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
         ON CONFLICT(key) DO UPDATE SET
             value_json = CAST(CAST(value_json AS INTEGER) + 1 AS TEXT),
             updated_at = excluded.updated_at
         RETURNING CAST(value_json AS INTEGER)",
        [],
        |r| r.get(0),
    )
    .map_err(db_err)
}

fn decode_base32_btih(raw: &str) -> Option<String> {
    if raw.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 20];
    let mut bit_buf: u32 = 0;
    let mut bits: u8 = 0;
    let mut out_idx = 0usize;
    for b in raw.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a',
            b'2'..=b'7' => 26 + (b - b'2'),
            _ => return None,
        };
        bit_buf = (bit_buf << 5) | u32::from(val);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            if out_idx < 20 {
                bytes[out_idx] = ((bit_buf >> bits) & 0xff) as u8;
                out_idx += 1;
            }
        }
    }
    if out_idx != 20 {
        return None;
    }
    let mut hex = String::with_capacity(40);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Some(hex)
}

fn extract_magnet_btih(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if !lower.starts_with("magnet:") {
        return None;
    }
    let query = lower.split_once('?')?.1;
    for part in query.split('&') {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        if k == "xt" {
            if let Some(h) = v.strip_prefix("urn:btih:") {
                let h = h.split('&').next().unwrap_or("").trim();
                if h.len() == 40 && h.bytes().all(|c| c.is_ascii_hexdigit()) {
                    return Some(h.to_ascii_lowercase());
                }
                if let Some(decoded) = decode_base32_btih(h) {
                    return Some(decoded);
                }
            }
        }
    }
    None
}

fn normalize_tracker_hint(raw: Option<&str>, host: Option<&str>) -> Option<String> {
    let cleaned = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let low = s.to_ascii_lowercase();
            low.strip_prefix("irc:")
                .or_else(|| low.strip_prefix("prowlarr:"))
                .or_else(|| low.strip_prefix("torznab:"))
                .unwrap_or(&low)
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty());
    let from_host = host.and_then(|h| {
        let low = h.trim().to_ascii_lowercase();
        if low.contains("passthepopcorn") {
            Some("ptp")
        } else if low.contains("broadcasthe.net") {
            Some("btn")
        } else if low.contains("alpharatio") {
            Some("ar")
        } else if low.contains("morethan.tv") {
            Some("mtv")
        } else if low.contains("hdbits.org") {
            Some("hdbits")
        } else if low.contains("redacted.") {
            Some("red")
        } else if low.contains("orpheus.network") {
            Some("ops")
        } else if low.contains("anthelion") {
            Some("ant")
        } else if low.contains("blutopia") {
            Some("blu")
        } else if low.contains("aither") {
            Some("aither")
        } else if low.contains("torrentleech") {
            Some("tl")
        } else if low.contains("gazellegames") {
            Some("ggn")
        } else if low.contains("animebytes") {
            Some("ab")
        } else if low.contains("myanonamouse") {
            Some("mam")
        } else if low.contains("bibliotik") {
            Some("bib")
        } else if low.contains("filelist") {
            Some("fl")
        } else {
            None
        }
        .map(ToOwned::to_owned)
    });
    from_host.or(cleaned)
}

fn is_secret_query_param(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "authkey"
            | "passkey"
            | "torrent_pass"
            | "apikey"
            | "api_key"
            | "token"
            | "pass"
            | "sig"
            | "expires"
            | "h"
            | "auth"
            | "secret"
            | "uid"
    )
}

pub(crate) fn canonical_locator_key(
    tracker_or_indexer: Option<&str>,
    download_url: Option<&str>,
) -> Option<String> {
    let raw = download_url?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(btih) = extract_magnet_btih(raw) {
        return Some(format!("hash:{btih}"));
    }
    if let Some(rest) = raw.strip_prefix("irc://") {
        let mut parts = rest.split('/').filter(|p| !p.is_empty());
        let tracker = parts.next()?.trim().to_ascii_lowercase();
        let segs: Vec<&str> = parts.collect();
        let tid = match segs.as_slice() {
            ["torrent", id] | [id] => id.trim(),
            _ => segs.last().copied().unwrap_or("").trim(),
        };
        if !tracker.is_empty() && !tid.is_empty() {
            let norm_t = normalize_tracker_hint(Some(&tracker), None).unwrap_or(tracker);
            return Some(format!("tid:{norm_t}:{}", tid.to_ascii_lowercase()));
        }
        return None;
    }
    if let Ok((scheme, host, port, path, query)) = reqwest_free_url_parts(raw) {
        let tracker_norm = normalize_tracker_hint(tracker_or_indexer, Some(&host));
        let mut qp: BTreeMap<String, String> = BTreeMap::new();
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if !is_secret_query_param(k) {
                qp.insert(k.to_ascii_lowercase(), v.to_string());
            }
        }
        let id_from_query = qp
            .get("id")
            .or_else(|| qp.get("torrentid"))
            .or_else(|| qp.get("torrent_id"))
            .map(|s| s.trim())
            .filter(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            });
        let id_from_path = {
            let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
            match segs.as_slice() {
                ["torrent", id]
                | ["torrents", id, "download"]
                | ["download", id]
                | ["torrents", "download", id]
                    if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    Some(*id)
                }
                _ => None,
            }
        };
        if let (Some(tr), Some(tid)) = (tracker_norm, id_from_query.or(id_from_path)) {
            return Some(format!("tid:{tr}:{}", tid.to_ascii_lowercase()));
        }
        let port_str = port.map(|p| format!(":{p}")).unwrap_or_default();
        let qs = if qp.is_empty() {
            String::new()
        } else {
            let joined: Vec<String> = qp
                .iter()
                .map(|(k, v)| {
                    if v.is_empty() {
                        k.clone()
                    } else {
                        format!("{k}={v}")
                    }
                })
                .collect();
            format!("?{}", joined.join("&"))
        };
        let canonical = format!("{scheme}://{host}{port_str}{path}{qs}");
        let digest = ring::digest::digest(&ring::digest::SHA256, canonical.as_bytes());
        let mut hex = String::with_capacity(64);
        for byte in digest.as_ref() {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        return Some(format!("urlsha256:{hex}"));
    }
    None
}

fn reqwest_free_url_parts(
    raw: &str,
) -> std::result::Result<(String, String, Option<u16>, String, String), ()> {
    let (scheme, rest) = raw.split_once("://").ok_or(())?;
    let scheme = scheme.trim().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(());
    }
    let (authority_and_path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let query = query.split('#').next().unwrap_or("");
    let (authority, path) = match authority_and_path.find('/') {
        Some(idx) => (&authority_and_path[..idx], &authority_and_path[idx..]),
        None => (authority_and_path, "/"),
    };
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    let (host, port) = if host_port.starts_with('[') {
        if let Some(end) = host_port.find(']') {
            let h = &host_port[..=end];
            let p = host_port[end + 1..]
                .strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok());
            (h.to_ascii_lowercase(), p)
        } else {
            return Err(());
        }
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        (h.to_ascii_lowercase(), p.parse::<u16>().ok())
    } else {
        (host_port.to_ascii_lowercase(), None)
    };
    if host.is_empty() {
        return Err(());
    }
    Ok((scheme, host, port, path.to_string(), query.to_string()))
}

pub(crate) fn canonical_title_key(
    tracker_or_indexer: Option<&str>,
    title: Option<&str>,
) -> Option<String> {
    let raw = title?.trim();
    if raw.is_empty() {
        return None;
    }
    let norm_title: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if norm_title.is_empty() {
        return None;
    }
    let tr = normalize_tracker_hint(tracker_or_indexer, None).unwrap_or_default();
    if tr.is_empty() {
        Some(norm_title)
    } else {
        Some(format!("{tr}:{norm_title}"))
    }
}

pub(crate) fn canonical_release_identity(
    info_hash: Option<&str>,
    v2_hash: Option<&str>,
    tracker_or_indexer: Option<&str>,
    download_url: Option<&str>,
    release_title: Option<&str>,
) -> (String, Option<String>, Option<String>, Option<String>) {
    let from_param = info_hash
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let from_magnet = download_url.and_then(extract_magnet_btih);
    let norm_ih = from_param.or(from_magnet);
    let locator = canonical_locator_key(tracker_or_indexer, download_url);
    let title_key = canonical_title_key(tracker_or_indexer, release_title);
    let norm_v2 = v2_hash
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let canonical_key = if let Some(ref ih) = norm_ih {
        format!("hash:{ih}")
    } else if let Some(ref v2) = norm_v2 {
        format!("v2:{v2}")
    } else if let Some(ref lk) = locator {
        lk.clone()
    } else if let Some(ref tk) = title_key {
        format!("rel:{tk}")
    } else {
        String::new()
    };
    (canonical_key, locator, norm_ih, title_key)
}

#[derive(Debug, Clone)]
pub struct TorrentAttempt {
    pub job_id: String,
    pub driver: String,
    pub instance_id: String,
    pub info_hash: String,
    pub remote_id: Option<String>,
    pub generation: u64,
    pub explicit_owner: bool,
    pub v2_hash: Option<String>,
}

impl TorrentAttempt {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            job_id: row.get(0)?,
            driver: row.get(1)?,
            instance_id: row.get(2)?,
            info_hash: row.get(3)?,
            remote_id: row.get(4)?,
            generation: row.get(5)?,
            explicit_owner: row.get(6)?,
            v2_hash: row.get(7)?,
        })
    }

    pub fn reference(&self) -> Result<TransferAttemptRef> {
        let driver = match self.driver.as_str() {
            "qbittorrent" => TransferBackendKind::Qbittorrent,
            "transmission" => TransferBackendKind::Transmission,
            "monarr_swarm" if self.instance_id == "monarr_swarm" => {
                TransferBackendKind::MonarrSwarm
            }
            _ => return Err(MonarrError::Policy("unrecognized torrent driver".into())),
        };
        Ok(TransferAttemptRef {
            driver,
            job_id: self.job_id.clone(),
            generation: self.generation,
            info_hash: self.info_hash.clone(),
            instance_id: self.instance_id.clone(),
        })
    }

    pub fn marker(&self) -> String {
        format!("monarr-{}", self.job_id)
    }

    /// A remote ID may be the content hash and get reused even before
    /// Monarr observes an external deletion. Require the submission marker
    /// on every later observation, including the first generation.
    pub fn owns_live_row(&self, info: &TransferInfo) -> bool {
        self.remote_id.is_some() && self.matches(info) && info.tags.contains(&self.marker())
    }

    pub fn matches(&self, info: &TransferInfo) -> bool {
        !info.id.trim().is_empty()
            && self.driver == info.backend.to_string()
            && self.instance_id.eq_ignore_ascii_case(&info.instance_id)
            && self.info_hash.eq_ignore_ascii_case(&info.info_hash)
            && self.v2_hash.as_ref().is_none_or(|v2| {
                info.info_hash_v2
                    .as_ref()
                    .is_some_and(|other| other.eq_ignore_ascii_case(v2))
            })
            && self.remote_id.as_ref().is_none_or(|id| id == &info.id)
    }
}

const ATTEMPT_COLUMNS: &str =
    "job_id,driver,instance_id,info_hash,remote_id,generation,explicit_owner,v2_hash";
const UNIQUE_OWNER_SQL: &str =
    "SELECT job_id,driver,instance_id,info_hash,remote_id,generation,explicit_owner,v2_hash \
     FROM torrent_attempts WHERE info_hash=?1 AND ended_at IS NULL LIMIT 2";
const UNIQUE_OWNERS_BATCH_SQL: &str =
    "SELECT a.job_id,a.driver,a.instance_id,a.info_hash,a.remote_id,a.generation,a.explicit_owner,a.v2_hash \
     FROM json_each(?1) q \
     JOIN torrent_attempts a ON a.info_hash = q.value \
     WHERE a.ended_at IS NULL";

pub(crate) fn unique_owner(
    conn: &rusqlite::Connection,
    hash: &str,
) -> Result<Option<TorrentAttempt>> {
    let mut stmt = conn.prepare_cached(UNIQUE_OWNER_SQL).map_err(db_err)?;
    let mut rows = stmt
        .query_map([hash], TorrentAttempt::read)
        .map_err(db_err)?;
    let first = rows.next().transpose().map_err(db_err)?;
    if rows.next().transpose().map_err(db_err)?.is_some() {
        return Err(MonarrError::Policy(
            "ambiguous transfer hash, select a job and instance".into(),
        ));
    }
    Ok(first)
}

/// Resolve unique live owners for a JSON array of info_hashes in one query.
/// Hashes with zero live attempts are absent; ambiguous hashes (>1 live attempt) map to `None`.
pub(crate) fn unique_owners_batch(
    conn: &rusqlite::Connection,
    hashes_json: &str,
) -> Result<std::collections::HashMap<String, Option<TorrentAttempt>>> {
    let mut stmt = conn
        .prepare_cached(UNIQUE_OWNERS_BATCH_SQL)
        .map_err(db_err)?;
    let rows = stmt
        .query_map([hashes_json], TorrentAttempt::read)
        .map_err(db_err)?;
    let mut out = std::collections::HashMap::new();
    for row in rows {
        let attempt = row.map_err(db_err)?;
        let key = attempt.info_hash.clone();
        match out.get_mut(&key) {
            None => {
                out.insert(key, Some(attempt));
            }
            Some(slot) => {
                *slot = None;
            }
        }
    }
    Ok(out)
}

/// SQLite can check JSON syntax but cannot check all typed target fields.
/// Validate before the migration marker or any recovery row is committed.
pub(crate) fn validate_migrated_targets(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    {
        let mut stmt = tx
            .prepare("SELECT job_id,target_json FROM torrent_attempts")
            .map_err(db_err)?;
        let mut rows = stmt.query([]).map_err(db_err)?;
        while let Some(row) = rows.next().map_err(db_err)? {
            let id: String = row.get(0).map_err(db_err)?;
            let raw: String = row.get(1).map_err(db_err)?;
            if serde_json::from_str::<TransferBinding>(&raw).is_err() {
                tx.execute("INSERT INTO transfer_resolution_holds VALUES ('attempt',?1,'invalid typed catalog target')",[id]).map_err(db_err)?;
            }
        }
    }
    tx.execute_batch(
        "INSERT OR IGNORE INTO transfer_resolution_holds
             SELECT 'binding',id,'unverified submission target' FROM transfer_bindings
             WHERE attempt_id IN (SELECT row_key FROM transfer_resolution_holds WHERE source='attempt');
         INSERT OR IGNORE INTO transfer_resolution_holds
             SELECT 'slot',info_hash||':'||file_index,'unverified submission target' FROM transfer_file_bindings
             WHERE binding_id IN (SELECT row_key FROM transfer_resolution_holds WHERE source='binding');
         UPDATE transfer_bindings SET state='held',attempt_id=''
             WHERE attempt_id IN (SELECT row_key FROM transfer_resolution_holds WHERE source='attempt');
         DELETE FROM torrent_attempts WHERE job_id IN (SELECT row_key FROM transfer_resolution_holds WHERE source='attempt');"
    ).map_err(db_err)
}

#[derive(Clone, Copy)]
enum TorrentOwnerMode {
    Automatic,
    Pinned,
    ExplicitTarget,
    Replacement,
}

enum ReplacementSource {
    Exact(String),
    StalledTv(Box<TransferBinding>),
}

impl TorrentOwnerMode {
    fn explicit_owner(self) -> bool {
        match self {
            Self::Automatic | Self::Replacement => false,
            Self::Pinned | Self::ExplicitTarget => true,
        }
    }

    fn allow_active_duplicate(self) -> bool {
        match self {
            Self::Automatic | Self::Pinned | Self::Replacement => false,
            Self::ExplicitTarget => true,
        }
    }
}

fn is_valid_btih_hex(hash: &str) -> bool {
    let trimmed = hash.trim();
    trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

// Migration 43 preserves seeding states even on held bindings. Slot holds
// carry their own hash:index key and can outlive their parent binding.
pub(crate) fn has_resolution_hold(conn: &rusqlite::Connection, hash: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM transfer_bindings b JOIN transfer_resolution_holds h
            ON h.source='binding' AND h.row_key=b.id WHERE b.info_hash=?1 COLLATE NOCASE)
         OR EXISTS(SELECT 1 FROM transfer_resolution_holds WHERE source='slot'
            AND substr(row_key,1,length(?1)+1)=(?1||':') COLLATE NOCASE
            AND instr(substr(row_key,length(?1)+2),':')=0)
         OR EXISTS(SELECT 1 FROM torrent_attempts_v41 v JOIN transfer_resolution_holds h
            ON h.source='attempt' AND h.row_key=v.job_id WHERE v.info_hash=?1 COLLATE NOCASE)
         OR EXISTS(SELECT 1 FROM transfer_resolution_holds
            WHERE source='snapshot' AND row_key=?1 COLLATE NOCASE)",
        [hash],
        |r| r.get(0),
    )
    .map_err(db_err)
}

fn check_reservation_ownership(tx: &Transaction<'_>, hash: &str) -> Result<()> {
    let unowned: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM transfer_bindings
                WHERE info_hash=?1 COLLATE NOCASE AND attempt_id='')",
            [hash],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    if unowned || has_resolution_hold(tx, hash)? {
        return Err(MonarrError::Policy(
            "torrent ownership must be resolved before reservation".into(),
        ));
    }
    Ok(())
}

fn parse_canonical_node_set(raw_nodes: &[String]) -> Option<BTreeSet<String>> {
    if raw_nodes.iter().any(|id| id.trim().is_empty()) {
        return None;
    }
    Some(raw_nodes.iter().cloned().collect())
}

fn parse_json_node_set(raw_json: Option<&str>) -> Option<BTreeSet<String>> {
    let ids = serde_json::from_str::<Vec<String>>(raw_json?).ok()?;
    parse_canonical_node_set(&ids)
}

fn replacement_nodes_conflict(
    expected_nodes: &BTreeSet<String>,
    actual_nodes: Option<&BTreeSet<String>>,
) -> bool {
    match actual_nodes {
        // Missing or unparseable scope must fail closed on replacement checks.
        None => true,
        Some(actual_set) if expected_nodes.is_empty() => actual_set.is_empty(),
        Some(actual_set) => actual_set.is_empty() || !actual_set.is_disjoint(expected_nodes),
    }
}

fn validate_replacement_target_tx(
    tx: &Transaction<'_>,
    source_info_hash: &str,
    alt_info_hash: &str,
    binding: &TransferBinding,
) -> Result<()> {
    let expected_nodes = parse_canonical_node_set(&binding.node_ids)
        .ok_or_else(|| MonarrError::Policy("replacement target contains empty node id".into()))?;

    let catalog_allowed: bool = tx
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM catalog_items
                 WHERE id = ?1 AND NOT monarr_restricted_kind(kind)
             )",
            [&binding.catalog_item_id],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    if !catalog_allowed {
        return Err(MonarrError::Policy(
            "replacement catalog target missing or unavailable".into(),
        ));
    }

    let alt_busy_or_unlinked_binding: bool = tx
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM transfer_bindings
                 WHERE lower(info_hash) = ?1
                   AND (
                       blocklisted = 1
                       OR attempt_id = ''
                       OR (state = 'held' AND NOT (
                           attempt_id <> ''
                           AND EXISTS (
                               SELECT 1 FROM torrent_attempts a
                               WHERE a.job_id = transfer_bindings.attempt_id
                                 AND lower(a.info_hash) = lower(transfer_bindings.info_hash)
                                 AND a.ended_at IS NOT NULL
                           )
                       ))
                       OR state IN ('snatched', 'downloading', 'ready_to_import', 'stalled', 'pending_unpack', 'seeding', 'imported')
                   )
             )",
            [alt_info_hash],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    if alt_busy_or_unlinked_binding {
        return Err(MonarrError::Policy(
            "replacement info_hash already owns an active, imported, or blocked binding".into(),
        ));
    }

    // 1. Source hash must own a live non-ended attempt AND non-blocklisted active transfer binding
    // for the exact same (catalog_item_id, node_ids).
    let mut src_stmt = tx
        .prepare(
            "SELECT b.node_ids_json
             FROM torrent_attempts a
             JOIN transfer_bindings b
               ON b.attempt_id = a.job_id
              AND lower(b.info_hash) = lower(a.info_hash)
             WHERE lower(a.info_hash) = ?1
               AND a.ended_at IS NULL
               AND b.catalog_item_id = ?2
               AND b.blocklisted = 0
               AND b.state IN ('snatched', 'downloading', 'stalled')",
        )
        .map_err(db_err)?;
    let mut src_rows = src_stmt
        .query(params![source_info_hash, &binding.catalog_item_id])
        .map_err(db_err)?;
    let mut backed_exact_source = false;
    while let Some(row) = src_rows.next().map_err(db_err)? {
        let raw_nodes: String = row.get(0).map_err(db_err)?;
        if let Some(src_nodes) = parse_json_node_set(Some(&raw_nodes)) {
            if src_nodes == expected_nodes {
                backed_exact_source = true;
                break;
            }
        }
    }
    if !backed_exact_source {
        return Err(MonarrError::Policy(
            "replacement requires an active backed source attempt for the exact target".into(),
        ));
    }

    // 2. Reject any second active attempt on the same (catalog_item_id, node_ids) other than source.
    let mut att_stmt = tx
        .prepare(
            "SELECT target_json
             FROM torrent_attempts
             WHERE ended_at IS NULL
               AND lower(info_hash) <> ?1
               AND json_valid(target_json)
               AND json_extract(target_json, '$.catalog_item_id') = ?2",
        )
        .map_err(db_err)?;
    let mut att_rows = att_stmt
        .query(params![source_info_hash, &binding.catalog_item_id])
        .map_err(db_err)?;
    while let Some(row) = att_rows.next().map_err(db_err)? {
        let target_raw: String = row.get(0).map_err(db_err)?;
        let actual_nodes = serde_json::from_str::<serde_json::Value>(&target_raw)
            .ok()
            .and_then(|v| v.get("node_ids").cloned())
            .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
            .and_then(|ids| parse_canonical_node_set(&ids));
        if replacement_nodes_conflict(&expected_nodes, actual_nodes.as_ref()) {
            return Err(MonarrError::Policy(
                "replacement target already has an active alternate attempt".into(),
            ));
        }
    }

    // 3. Reject any other non-ended / held transfer binding (including active Usenet jobs) on the target.
    let mut bind_stmt = tx
        .prepare(
            "SELECT b.node_ids_json
             FROM transfer_bindings b
             WHERE b.catalog_item_id = ?2
               AND lower(b.info_hash) <> ?1
               AND (
                   (b.state = 'held' AND NOT (
                       b.attempt_id <> ''
                       AND EXISTS (
                           SELECT 1 FROM torrent_attempts a
                           WHERE a.job_id = b.attempt_id
                             AND lower(a.info_hash) = lower(b.info_hash)
                             AND a.ended_at IS NOT NULL
                       )
                   ))
                   OR (
                       b.blocklisted = 0
                       AND b.state IN ('snatched', 'downloading', 'ready_to_import', 'stalled', 'pending_unpack')
                       AND (
                           (b.attempt_id <> '' AND EXISTS (
                               SELECT 1 FROM torrent_attempts a
                               WHERE a.job_id = b.attempt_id
                                 AND a.ended_at IS NULL
                           ))
                           OR (b.attempt_id = '' AND NOT EXISTS (
                               SELECT 1 FROM usenet_jobs u
                               WHERE lower(u.info_hash) = lower(b.info_hash)
                                 AND u.removed = 1
                           ))
                       )
                   )
               )",
        )
        .map_err(db_err)?;
    let mut bind_rows = bind_stmt
        .query(params![source_info_hash, &binding.catalog_item_id])
        .map_err(db_err)?;
    while let Some(row) = bind_rows.next().map_err(db_err)? {
        let raw_nodes: String = row.get(0).map_err(db_err)?;
        let actual_nodes = parse_json_node_set(Some(&raw_nodes));
        if replacement_nodes_conflict(&expected_nodes, actual_nodes.as_ref()) {
            return Err(MonarrError::Policy(
                "replacement target already has an active alternate binding".into(),
            ));
        }
    }

    // 4. Reject any in-flight pre-submission release reservation targeting the same item/nodes.
    let mut res_stmt = tx
        .prepare(
            "SELECT target_scope_key
             FROM release_reservations
             WHERE ended_at IS NULL
               AND attempt_job_id IS NULL
               AND state IN ('reserved', 'fetching')
               AND target_scope_key <> ''",
        )
        .map_err(db_err)?;
    let mut res_rows = res_stmt.query([]).map_err(db_err)?;
    while let Some(row) = res_rows.next().map_err(db_err)? {
        let scope_key: String = row.get(0).map_err(db_err)?;
        let Some((scope_item, scope_nodes_raw)) = scope_key.split_once(':') else {
            continue;
        };
        if scope_item != binding.catalog_item_id {
            continue;
        }
        let scope_nodes: BTreeSet<String> = if scope_nodes_raw.is_empty() {
            BTreeSet::new()
        } else {
            scope_nodes_raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        };
        if replacement_nodes_conflict(&expected_nodes, Some(&scope_nodes)) {
            return Err(MonarrError::Policy(
                "replacement target already has an in-flight release reservation".into(),
            ));
        }
    }

    Ok(())
}

impl Database {
    /// Automatic selection keeps a cross-instance duplicate fence. An
    /// explicitly selected instance may own the same content independently.
    pub async fn reserve_torrent(
        &self,
        driver: TransferBackendKind,
        instance: &str,
        category: Option<String>,
        binding: &TransferBinding,
    ) -> Result<TorrentAttempt> {
        self.reserve_torrent_target(driver, instance, category, binding, false)
            .await
    }

    pub async fn reserve_torrent_target(
        &self,
        driver: TransferBackendKind,
        instance: &str,
        category: Option<String>,
        binding: &TransferBinding,
        explicit_owner: bool,
    ) -> Result<TorrentAttempt> {
        let mode = if explicit_owner {
            TorrentOwnerMode::ExplicitTarget
        } else {
            TorrentOwnerMode::Automatic
        };
        self.reserve_validated_torrent_target(
            driver, instance, category, binding, mode, None, None, None, None, None,
        )
        .await
        .map(|(a, _)| a)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn reserve_torrent_target_with_context(
        &self,
        driver: TransferBackendKind,
        instance: &str,
        category: Option<String>,
        binding: &TransferBinding,
        explicit_owner: bool,
        pinned: bool,
        source_kind: &str,
        tracker_or_indexer: Option<&str>,
        download_url: Option<&str>,
    ) -> Result<(TorrentAttempt, i64)> {
        let mode = if explicit_owner {
            TorrentOwnerMode::ExplicitTarget
        } else if pinned {
            TorrentOwnerMode::Pinned
        } else {
            TorrentOwnerMode::Automatic
        };
        let (_, locator, _, title_key) = canonical_release_identity(
            Some(&binding.info_hash),
            None,
            tracker_or_indexer.or(binding.indexer_id.as_deref()),
            download_url,
            Some(&binding.release_title),
        );
        self.reserve_validated_torrent_target(
            driver,
            instance,
            category,
            binding,
            mode,
            Some(source_kind),
            locator.as_deref(),
            title_key.as_deref(),
            Some(&binding.release_title),
            None,
        )
        .await
    }

    /// Pinned automation records explicit ownership while preserving the
    /// cross-instance active duplicate fence.
    pub async fn reserve_pinned_torrent_target(
        &self,
        driver: TransferBackendKind,
        instance: &str,
        category: Option<String>,
        binding: &TransferBinding,
    ) -> Result<TorrentAttempt> {
        self.reserve_validated_torrent_target(
            driver,
            instance,
            category,
            binding,
            TorrentOwnerMode::Pinned,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .map(|(a, _)| a)
    }

    /// Reserve a paired replacement torrent against a currently active backed source transfer
    /// on the exact same `(catalog_item_id, node_ids)`. Never relaxes ordinary reservation fences.
    pub async fn reserve_replacement_torrent(
        &self,
        driver: TransferBackendKind,
        instance: &str,
        category: Option<String>,
        source_info_hash: &str,
        binding: &TransferBinding,
    ) -> Result<TorrentAttempt> {
        let src_hash = source_info_hash.trim().to_ascii_lowercase();
        let alt_hash = binding.info_hash.trim().to_ascii_lowercase();
        if instance.trim().is_empty()
            || !matches!(
                driver,
                TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission
            )
            || binding.id.trim().is_empty()
            || binding.catalog_item_id.trim().is_empty()
            || binding.blocklisted
            || !is_valid_btih_hex(&src_hash)
            || !is_valid_btih_hex(&alt_hash)
            || src_hash == alt_hash
        {
            return Err(MonarrError::Policy(
                "invalid replacement torrent source, target, or info_hash".into(),
            ));
        }
        let (_, locator, _, title_key) = canonical_release_identity(
            Some(&alt_hash),
            None,
            binding.indexer_id.as_deref(),
            None,
            Some(&binding.release_title),
        );
        self.reserve_validated_torrent_target(
            driver,
            instance,
            category,
            binding,
            TorrentOwnerMode::Replacement,
            Some("replacement"),
            locator.as_deref(),
            title_key.as_deref(),
            Some(&binding.release_title),
            Some(&src_hash),
        )
        .await
        .map(|(a, _)| a)
    }

    /// Only the scoped TV recovery path may pair individual episodes with an
    /// incumbent pack. Normal reservations retain the incumbent's entire scope.
    pub async fn reserve_stall_recovery_torrent(
        &self,
        source: &TransferBinding,
        instance: &str,
        category: Option<String>,
        binding: &TransferBinding,
        tracker_or_indexer: Option<&str>,
        download_url: Option<&str>,
    ) -> Result<(TorrentAttempt, i64)> {
        if instance.trim().is_empty()
            || category.as_deref().is_none_or(|s| s.trim().is_empty())
            || binding.id.trim().is_empty()
            || binding.blocklisted
            || !is_valid_btih_hex(&source.info_hash)
            || !is_valid_btih_hex(&binding.info_hash)
            || source.info_hash.eq_ignore_ascii_case(&binding.info_hash)
            || source.catalog_item_id != binding.catalog_item_id
            || binding.grab_explanation["cleanuperr_recovery_v1"].as_str() != Some(&source.id)
        {
            return Err(MonarrError::Policy("invalid stalled TV replacement".into()));
        }
        let (_, locator, _, title_key) = canonical_release_identity(
            Some(&binding.info_hash),
            None,
            tracker_or_indexer.or(binding.indexer_id.as_deref()),
            download_url,
            Some(&binding.release_title),
        );
        self.reserve_torrent_dispatch(
            None,
            None,
            "stall_recovery",
            TransferBackendKind::Qbittorrent,
            instance,
            category,
            &binding.info_hash,
            None,
            None,
            locator.as_deref(),
            title_key.as_deref(),
            Some(&binding.release_title),
            Some(binding),
            TorrentOwnerMode::Pinned,
            Some(ReplacementSource::StalledTv(Box::new(source.clone()))),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn reserve_validated_torrent_target(
        &self,
        driver: TransferBackendKind,
        instance: &str,
        category: Option<String>,
        binding: &TransferBinding,
        mode: TorrentOwnerMode,
        source_kind: Option<&str>,
        source_locator_key: Option<&str>,
        release_title_key: Option<&str>,
        release_title: Option<&str>,
        replacement_source_hash: Option<&str>,
    ) -> Result<(TorrentAttempt, i64)> {
        if instance.trim().is_empty()
            || binding.id.trim().is_empty()
            || binding.info_hash.trim().is_empty()
            || driver == TransferBackendKind::Usenet
            || binding.blocklisted
        {
            return Err(MonarrError::Policy(
                "missing or blocked torrent identity".into(),
            ));
        }
        self.reserve_torrent_dispatch(
            None,
            None,
            source_kind.unwrap_or("catalog"),
            driver,
            instance,
            category,
            &binding.info_hash,
            None,
            None,
            source_locator_key,
            release_title_key,
            release_title.or(Some(binding.release_title.as_str())),
            Some(binding),
            mode,
            replacement_source_hash
                .map(|h| ReplacementSource::Exact(h.trim().to_ascii_lowercase())),
        )
        .await
    }

    /// Use the same admission transaction, receipt recovery and tombstones as
    /// catalog grabs. JSON null represents zero targets, never a synthetic item.
    pub async fn reserve_manual_torrent(
        &self,
        driver: TransferBackendKind,
        instance: &str,
        category: Option<String>,
        hash: &str,
    ) -> Result<TorrentAttempt> {
        if instance.trim().is_empty()
            || !matches!(
                driver,
                TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission
            )
            || hash.len() != 40
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(MonarrError::Policy(
                "invalid manual torrent owner or BTIH".into(),
            ));
        }
        self.reserve_torrent_dispatch(
            None,
            None,
            "manual",
            driver,
            instance,
            category,
            hash,
            None,
            None,
            None,
            None,
            None,
            None,
            TorrentOwnerMode::Automatic,
            None,
        )
        .await
        .map(|(a, _)| a)
    }

    pub fn canonical_release_identity(
        info_hash: Option<&str>,
        v2_hash: Option<&str>,
        tracker_or_indexer: Option<&str>,
        download_url: Option<&str>,
        release_title: Option<&str>,
    ) -> (String, Option<String>, Option<String>) {
        let (ck, lk, ih, _) = canonical_release_identity(
            info_hash,
            v2_hash,
            tracker_or_indexer,
            download_url,
            release_title,
        );
        (ck, lk, ih)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn reserve_canonical_release(
        &self,
        source_kind: &str,
        tracker_or_indexer: Option<&str>,
        download_url: Option<&str>,
        release_title: &str,
        info_hash: Option<&str>,
        target_scope_key: Option<&str>,
        explicit_owner: bool,
        catalog_item_id: Option<&str>,
    ) -> Result<(String, i64, String, Option<String>)> {
        let (canonical_key, locator_key, norm_ih, title_key) = canonical_release_identity(
            info_hash,
            None,
            tracker_or_indexer,
            download_url,
            Some(release_title),
        );
        if canonical_key.is_empty() {
            return Err(MonarrError::Policy(
                "cannot reserve release: empty canonical identity".into(),
            ));
        }
        let source_kind = source_kind.trim().to_string();
        let target_scope_key = target_scope_key.map(str::trim).unwrap_or("").to_string();
        let title_owned = release_title.trim().to_string();
        let item_owned = catalog_item_id.map(ToOwned::to_owned);
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_err)?;
            if let Some(item) = item_owned.as_deref() {
                crate::video_reservations::ensure_catalog_acquisition_allowed(&tx, item)?;
            }
            if is_release_blocked_in_tx(
                &tx,
                norm_ih.as_deref(),
                Some(&canonical_key),
                locator_key.as_deref(),
                &title_owned,
                item_owned.as_deref(),
                None,
                None,
            )? {
                return Err(MonarrError::Policy(
                    "release is blocklisted in durable scope".into(),
                ));
            }
            if let Some(hash) = norm_ih.as_deref() {
                check_reservation_ownership(&tx, hash)?;
            }
            let now = Utc::now();
            let now_rfc = now.to_rfc3339();
            let now_ms = now.timestamp_millis();

            // Expire only stale pre-submission reservations (attempt_job_id IS NULL);
            // never assume failure on a submitted attempt after lease expiry.
            tx.execute(
                "UPDATE release_reservations
                 SET state = 'released', ended_at = ?1, updated_at = ?1
                 WHERE ended_at IS NULL
                   AND attempt_job_id IS NULL
                   AND state IN ('reserved', 'fetching')
                   AND lease_until_ms > 0
                   AND lease_until_ms <= ?2",
                params![&now_rfc, now_ms],
            )
            .map_err(db_err)?;

            if !explicit_owner {
                let conflict: bool = tx
                    .query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM release_reservations
                             WHERE ended_at IS NULL
                               AND (
                                   canonical_release_key = ?1
                                   OR (?2 IS NOT NULL AND source_locator_key = ?2)
                                   OR (?2 IS NOT NULL AND canonical_release_key = ?2)
                                   OR (?3 IS NOT NULL AND lower(info_hash) = ?3)
                               )
                         ) OR EXISTS(
                             SELECT 1 FROM torrent_attempts
                             WHERE ended_at IS NULL
                               AND (
                                   canonical_release_key = ?1
                                   OR (?3 IS NOT NULL AND lower(info_hash) = ?3)
                               )
                         )",
                        params![&canonical_key, locator_key.as_deref(), norm_ih.as_deref()],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                if conflict {
                    return Err(MonarrError::Policy(
                        "duplicate reservation: release already active".into(),
                    ));
                }
            }

            let rev = next_attempt_revision_tx(&tx)?;
            let reservation_id = format!("relres-{}", uuid::Uuid::new_v4());
            let lease_until_ms = now_ms + PRE_SUBMIT_RESERVATION_LEASE_MS;
            tx.execute(
                "INSERT INTO release_reservations(
                     reservation_id, canonical_release_key, source_locator_key, release_title_key,
                     source_kind, target_scope_key, explicit_owner, info_hash, claim_revision,
                     state, lease_until_ms, created_at, updated_at, ended_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'fetching', ?10, ?11, ?11, NULL)",
                params![
                    &reservation_id,
                    &canonical_key,
                    locator_key.as_deref(),
                    title_key.as_deref(),
                    &source_kind,
                    &target_scope_key,
                    i64::from(explicit_owner),
                    norm_ih.as_deref(),
                    rev,
                    lease_until_ms,
                    &now_rfc,
                ],
            )
            .map_err(db_err)?;
            tx.commit().map_err(db_err)?;
            Ok((reservation_id, rev, canonical_key, locator_key))
        })
        .await
    }

    pub async fn release_canonical_reservation(
        &self,
        reservation_id: &str,
        expected_claim_revision: Option<i64>,
        outcome_state: &str,
    ) -> Result<bool> {
        let rid = reservation_id.trim().to_string();
        if rid.is_empty() {
            return Ok(false);
        }
        let next_state = match outcome_state {
            "held" | "rejected" | "released" => outcome_state.to_string(),
            _ => "released".to_string(),
        };
        self.with_conn(move |conn| {
            let now = Utc::now().to_rfc3339();
            let changed = conn
                .execute(
                    "UPDATE release_reservations
                     SET state = ?1, ended_at = ?2, updated_at = ?2
                     WHERE reservation_id = ?3
                       AND ended_at IS NULL
                       AND attempt_job_id IS NULL
                       AND state IN ('reserved', 'fetching', 'held')
                       AND (?4 IS NULL OR claim_revision = ?4)",
                    params![next_state, now, rid, expected_claim_revision],
                )
                .map_err(db_err)?;
            Ok(changed == 1)
        })
        .await
    }

    pub async fn check_canonical_reservation_active(
        &self,
        reservation_id: &str,
        expected_claim_revision: Option<i64>,
    ) -> Result<bool> {
        let rid = reservation_id.trim().to_string();
        if rid.is_empty() {
            return Ok(false);
        }
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM release_reservations
                     WHERE reservation_id = ?1
                       AND ended_at IS NULL
                       AND attempt_job_id IS NULL
                       AND state IN ('reserved', 'fetching')
                       AND (?2 IS NULL OR claim_revision = ?2)
                 )",
                params![rid, expected_claim_revision],
                |r| r.get(0),
            )
            .map_err(db_err)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn reconcile_and_reserve_torrent_attempt(
        &self,
        reservation_id: Option<&str>,
        expected_reservation_revision: Option<i64>,
        source_kind: &str,
        driver: TransferBackendKind,
        instance: &str,
        category: Option<String>,
        info_hash: &str,
        v2_hash: Option<&str>,
        tracker_or_indexer: Option<&str>,
        download_url: Option<&str>,
        release_title: Option<&str>,
        binding: Option<&TransferBinding>,
        explicit_owner: bool,
    ) -> Result<(TorrentAttempt, i64)> {
        let norm_ih = info_hash.trim().to_ascii_lowercase();
        if instance.trim().is_empty()
            || !matches!(
                driver,
                TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission
            )
            || (binding.is_none()
                && (norm_ih.len() != 40 || !norm_ih.bytes().all(|b| b.is_ascii_hexdigit())))
        {
            return Err(MonarrError::Policy(
                "invalid torrent owner or resolved info_hash".into(),
            ));
        }
        let (_, locator, _, title_key) = canonical_release_identity(
            Some(&norm_ih),
            v2_hash,
            tracker_or_indexer.or_else(|| binding.and_then(|b| b.indexer_id.as_deref())),
            download_url,
            release_title.or_else(|| binding.map(|b| b.release_title.as_str())),
        );
        let mode = if explicit_owner {
            TorrentOwnerMode::ExplicitTarget
        } else {
            TorrentOwnerMode::Automatic
        };
        self.reserve_torrent_dispatch(
            reservation_id,
            expected_reservation_revision,
            source_kind,
            driver,
            instance,
            category,
            &norm_ih,
            v2_hash,
            None,
            locator.as_deref(),
            title_key.as_deref(),
            release_title.or_else(|| binding.map(|b| b.release_title.as_str())),
            binding,
            mode,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn reserve_torrent_dispatch(
        &self,
        reservation_id: Option<&str>,
        expected_reservation_revision: Option<i64>,
        source_kind: &str,
        driver: TransferBackendKind,
        instance: &str,
        category: Option<String>,
        hash: &str,
        v2_hash: Option<&str>,
        explicit_canonical_key: Option<&str>,
        source_locator_key: Option<&str>,
        release_title_key: Option<&str>,
        release_title: Option<&str>,
        binding: Option<&TransferBinding>,
        mode: TorrentOwnerMode,
        replacement: Option<ReplacementSource>,
    ) -> Result<(TorrentAttempt, i64)> {
        let explicit_owner = mode.explicit_owner();
        let allow_active_duplicate = mode.allow_active_duplicate();
        let hash = hash.trim().to_ascii_lowercase();
        let v2_hash_norm = v2_hash
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let instance = instance.to_owned();
        let driver = driver.to_string();
        let target = serde_json::to_string(&binding).map_err(db_err)?;
        let item = binding.map(|b| b.catalog_item_id.clone());
        let node_ids = binding.map(|b| b.node_ids.clone()).unwrap_or_default();
        let id = binding
            .map(|b| b.id.clone())
            .unwrap_or_else(|| format!("manual-{}", uuid::Uuid::new_v4()));
        let canonical_key = explicit_canonical_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("hash:{hash}"));
        let reservation_id = reservation_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let locator_owned = source_locator_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let title_key_owned = release_title_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let title_owned = release_title.map(str::trim).unwrap_or("").to_string();
        let source_kind = source_kind.trim().to_string();
        let target_scope_key = binding
            .map(|b| {
                let mut sorted_nodes = b.node_ids.clone();
                sorted_nodes.sort();
                sorted_nodes.dedup();
                format!("{}:{}", b.catalog_item_id, sorted_nodes.join(","))
            })
            .unwrap_or_default();
        let request_scope = self.request_scope.clone();
        let provision_session = self.provision_session;
        let binding = binding.cloned();
        let repair = crate::TorrentRepairClaim::current();
        if let Some(ref claim) = repair {
            claim.check_withdrawal_current_off_lock().await?;
        }
        let owner = monarr_core::movie_owner::current()?;
        let permit = monarr_core::movie_owner::permitted(&id);
        Box::pin(self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_err)?;
            // Replacement dispatch skips ordinary video reservation checks.
            if let Some(item) = item.as_deref() {
                crate::video_reservations::ensure_catalog_acquisition_allowed(&tx, item)?;
            }
            let now = Utc::now();
            let now_rfc = now.to_rfc3339();
            let now_ms = now.timestamp_millis();

            if let Some(o) = owner {
                if item.as_ref() == Some(&o.item_id) {
                    if !permit || !matches!(mode, TorrentOwnerMode::Pinned)
                        || !node_ids.is_empty() || driver != "qbittorrent"
                        || instance != o.instance_id || category.as_ref() != Some(&o.category)
                        || replacement.is_some()
                    {
                        return Err(monarr_core::movie_owner::denied());
                    }
                    crate::movie_owner::claim(&tx, o, &id, &hash)?;
                } else if category.as_deref().is_some_and(|c| o.reserved(c)) {
                    return Err(monarr_core::movie_owner::denied());
                }
            }

            // Expire only stale pre-submission reservations (attempt_job_id IS NULL).
            tx.execute(
                "UPDATE release_reservations
                 SET state = 'released', ended_at = ?1, updated_at = ?1
                 WHERE ended_at IS NULL
                   AND attempt_job_id IS NULL
                   AND state IN ('reserved', 'fetching')
                   AND lease_until_ms > 0
                   AND lease_until_ms <= ?2
                   AND (?3 IS NULL OR reservation_id != ?3)",
                params![&now_rfc, now_ms, reservation_id.as_deref()],
            )
            .map_err(db_err)?;

            let mut retained_locator = locator_owned.clone();
            if let Some(ref rid) = reservation_id {
                let row: Option<(Option<String>, String, i64, Option<String>)> = tx
                    .query_row(
                        "SELECT source_locator_key, state, claim_revision, ended_at
                         FROM release_reservations
                         WHERE reservation_id = ?1 AND attempt_job_id IS NULL",
                        params![rid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()
                    .map_err(db_err)?;
                let Some((existing_lk, st, rev_found, ended)) = row else {
                    return Err(MonarrError::Policy(
                        "release reservation missing or already committed".into(),
                    ));
                };
                if ended.is_some()
                    || !matches!(st.as_str(), "reserved" | "fetching")
                    || expected_reservation_revision.is_some_and(|exp| rev_found != exp)
                {
                    return Err(MonarrError::Policy(
                        "release reservation superseded, blocklisted, or cancelled".into(),
                    ));
                }
                if retained_locator.is_none() {
                    retained_locator = existing_lk;
                }
            }

            if is_release_blocked_in_tx(
                &tx,
                Some(&hash),
                Some(&canonical_key),
                retained_locator.as_deref(),
                &title_owned,
                item.as_deref(),
                Some(&driver),
                Some(&instance),
            )? {
                return Err(MonarrError::Policy(
                    "release is blocklisted".into(),
                ));
            }

            check_reservation_ownership(&tx, &hash)?;
            if !allow_active_duplicate {
                let res_conflict: bool = tx
                    .query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM release_reservations
                             WHERE ended_at IS NULL
                               AND (?1 IS NULL OR reservation_id != ?1)
                               AND (
                                   lower(info_hash) = ?2
                                   OR canonical_release_key = ?3
                                   OR (?4 IS NOT NULL AND (source_locator_key = ?4 OR canonical_release_key = ?4))
                               )
                         )",
                        params![
                            reservation_id.as_deref(),
                            &hash,
                            &canonical_key,
                            retained_locator.as_deref(),
                        ],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                if res_conflict {
                    return Err(MonarrError::Policy(
                        "conflicting active release reservation".into(),
                    ));
                }
            }

            if let Some(ref source) = replacement {
                let Some(ref target_binding) = binding else {
                    return Err(MonarrError::Policy(
                        "replacement torrent reservation requires a catalog target binding".into(),
                    ));
                };
                match source {
                    ReplacementSource::Exact(src_hash) => {
                        check_reservation_ownership(&tx, src_hash)?;
                        validate_replacement_target_tx(&tx, src_hash, &hash, target_binding)?;
                    }
                    ReplacementSource::StalledTv(source) => {
                        crate::video_reservations::stall_recovery::validate(
                            &tx, source, target_binding, &instance, category.as_deref(),
                        )?;
                    }
                }
                // Replacement intentionally ignores its own incumbent, but
                // never another catalog owner of the same series.
                if crate::video_reservations::tv_acquisition_blocked(
                    &tx, &target_binding.catalog_item_id, &target_binding.node_ids,
                )? {
                    return Err(MonarrError::Policy("Conflicting TV series ownership".into()));
                }
            } else {
                if let Some(catalog_item_id) = item.as_deref() {
                    if crate::CatalogCoverage::pending_overlap(&tx, catalog_item_id, &node_ids)? {
                        return Err(MonarrError::Policy(
                            "conflicting active or pending reservation for catalog occurrence"
                                .into(),
                        ));
                    }
                }
                if let Some(binding) = binding.as_ref() {
                    if crate::video_reservations::conflicts(&tx, binding, allow_active_duplicate)? {
                        return Err(MonarrError::Policy(
                            "conflicting active or pending video reservation".into(),
                        ));
                    }
                }
            }

            let claim_rev = next_attempt_revision_tx(&tx)?;
            let lease_until_ms = now_ms + PRE_SUBMIT_RESERVATION_LEASE_MS;
            let attempt=tx.query_row(
                &format!("INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,category,target_json,created_at,generation,explicit_owner,v2_hash,canonical_release_key,submission_state,claim_revision,lease_until_ms)
                  SELECT ?1,?2,?3,?4,?5,?6,?7,1+coalesce((SELECT max(generation) FROM torrent_attempts
                    WHERE driver=?2 AND instance_id=?3 AND info_hash=?4),0),?9,?11,?12,'submitting',?13,?14
                  WHERE (?8 IS NULL OR EXISTS(SELECT 1 FROM catalog_items WHERE id=?8))
                    AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?4 COLLATE NOCASE AND (?8 IS NULL OR blocklisted=1))
                    AND (?8 IS NOT NULL OR NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash=?4
                       AND (target_json<>'null'
                            OR (ended_at IS NOT NULL AND coalesce(end_reason,'') NOT IN ('removed','rejected'))
                            OR (NOT ?10 AND ended_at IS NULL))))
                    AND NOT EXISTS(SELECT 1 FROM usenet_jobs WHERE info_hash=?4)
                    AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key IN
                        ('bt.crossseed.v1.'||?4,'bt.handoff.v1.'||?4))
                    AND (?10 OR NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash=?4 AND ended_at IS NULL))
                    AND NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE driver=?2 AND instance_id=?3 AND info_hash=?4 AND ended_at IS NULL)
                  ON CONFLICT DO NOTHING RETURNING {ATTEMPT_COLUMNS}"),
                params![
                    id,
                    driver,
                    instance,
                    hash,
                    category,
                    target,
                    &now_rfc,
                    item,
                    explicit_owner,
                    allow_active_duplicate,
                    v2_hash_norm,
                    &canonical_key,
                    claim_rev,
                    lease_until_ms,
                ],
                TorrentAttempt::read
            ).optional().map_err(db_err)?.ok_or_else(||MonarrError::Policy("torrent target missing or already claimed. Inspect the existing submission before retrying".into()))?;

            if let Some(ref rid) = reservation_id {
                let updated = tx
                    .execute(
                        "UPDATE release_reservations
                         SET canonical_release_key = ?1,
                             source_locator_key = coalesce(?2, source_locator_key),
                             release_title_key = coalesce(?3, release_title_key),
                             target_scope_key = CASE WHEN ?4 <> '' THEN ?4 ELSE target_scope_key END,
                             explicit_owner = ?5,
                             driver = ?6,
                             instance_id = ?7,
                             info_hash = ?8,
                             generation = ?9,
                             attempt_job_id = ?10,
                             claim_revision = ?11,
                             state = 'submitting',
                             lease_until_ms = ?12,
                             updated_at = ?13
                         WHERE reservation_id = ?14 AND ended_at IS NULL AND attempt_job_id IS NULL",
                        params![
                            &canonical_key,
                            retained_locator.as_deref(),
                            title_key_owned.as_deref(),
                            &target_scope_key,
                            i64::from(explicit_owner),
                            &driver,
                            &instance,
                            &hash,
                            attempt.generation as i64,
                            &attempt.job_id,
                            claim_rev,
                            lease_until_ms,
                            &now_rfc,
                            rid,
                        ],
                    )
                    .map_err(db_err)?;
                if updated != 1 {
                    return Err(MonarrError::Policy(
                        "failed binding release reservation to torrent attempt".into(),
                    ));
                }
            } else {
                let res_id = format!("relres-{}", attempt.job_id);
                tx.execute(
                    "INSERT INTO release_reservations(
                         reservation_id, canonical_release_key, source_locator_key, release_title_key,
                         source_kind, target_scope_key, explicit_owner, driver, instance_id, info_hash,
                         generation, attempt_job_id, claim_revision, state, lease_until_ms,
                         created_at, updated_at, ended_at
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,'submitting',?14,?15,?15,NULL)",
                    params![
                        &res_id,
                        &canonical_key,
                        retained_locator.as_deref(),
                        title_key_owned.as_deref(),
                        &source_kind,
                        &target_scope_key,
                        i64::from(explicit_owner),
                        &driver,
                        &instance,
                        &hash,
                        attempt.generation as i64,
                        &attempt.job_id,
                        claim_rev,
                        lease_until_ms,
                        &now_rfc,
                    ],
                )
                .map_err(db_err)?;
            }

            if let Some(repair) = repair {
                let bound = binding.as_ref().ok_or_else(|| {
                    MonarrError::Policy("torrent repair lost its catalog target".into())
                })?;
                repair.consume_tx(&tx, bound)?;
            }
            if let (Some(scope), Some(catalog_item_id)) =
                (request_scope.as_deref(), item.as_deref())
            {
                let generation = attempt.generation.to_string();
                crate::request_jobs::link_tx(
                    &tx,
                    scope,
                    provision_session,
                    "torrent",
                    &attempt.job_id,
                    catalog_item_id,
                    &attempt.instance_id,
                    &attempt.info_hash,
                    Some(&generation),
                )?;
            }
            tx.commit().map_err(db_err)?;
            Ok((attempt, claim_rev))
        }))
        .await
    }

    pub async fn attempt_claim_revision(&self, job_id: &str) -> Result<Option<(i64, String)>> {
        let id = job_id.to_owned();
        self.with_conn(move |conn| {
            conn.query_row(
                "SELECT claim_revision, submission_state FROM torrent_attempts WHERE job_id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(db_err)
        })
        .await
    }

    pub async fn mark_attempt_unknown_fenced(
        &self,
        owner: &TransferAttemptRef,
        expected_claim_revision: i64,
    ) -> Result<Option<i64>> {
        let owner = owner.clone();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let new_rev = next_attempt_revision_tx(&tx)?;
            let now = Utc::now().to_rfc3339();
            let changed = tx
                .execute(
                    "UPDATE torrent_attempts
                     SET submission_state = 'unknown',
                         lease_until_ms = 0,
                         claim_revision = ?7
                     WHERE job_id = ?1 AND generation = ?2 AND instance_id = ?3
                       AND info_hash = ?4 AND driver = ?5
                       AND ended_at IS NULL AND remote_id IS NULL
                       AND claim_revision = ?6",
                    params![
                        owner.job_id,
                        owner.generation,
                        owner.instance_id,
                        owner.info_hash,
                        owner.driver.to_string(),
                        expected_claim_revision,
                        new_rev,
                    ],
                )
                .map_err(db_err)?;
            if changed != 1 {
                return Ok(None);
            }
            tx.execute(
                "UPDATE release_reservations
                 SET state = 'unknown', lease_until_ms = 0, claim_revision = ?2, updated_at = ?3
                 WHERE attempt_job_id = ?1 AND ended_at IS NULL",
                params![owner.job_id, new_rev, now],
            )
            .map_err(db_err)?;
            tx.commit().map_err(db_err)?;
            Ok(Some(new_rev))
        })
        .await
    }

    /// Only the submitting adapter can classify a definitive refusal. A
    /// delayed refusal must never overwrite a recovered receipt.
    pub async fn reject_torrent(&self, owner: &TransferAttemptRef) -> Result<bool> {
        self.reject_torrent_fenced(owner, None).await
    }

    pub async fn reject_torrent_fenced(
        &self,
        owner: &TransferAttemptRef,
        expected_claim_revision: Option<i64>,
    ) -> Result<bool> {
        let owner = owner.clone();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let now = Utc::now().to_rfc3339();
            let new_rev = next_attempt_revision_tx(&tx)?;
            let target: Option<String> = tx.query_row(
                "UPDATE torrent_attempts
                 SET ended_at=?6, end_reason='rejected', submission_state='rejected',
                     lease_until_ms=0, claim_revision=?8
                 WHERE job_id=?1 AND generation=?2 AND instance_id=?3 AND info_hash=?4 AND driver=?5
                   AND ended_at IS NULL AND remote_id IS NULL
                   AND (?7 IS NULL OR claim_revision=?7)
                 RETURNING target_json",
                params![
                    owner.job_id,
                    owner.generation,
                    owner.instance_id,
                    owner.info_hash,
                    owner.driver.to_string(),
                    now,
                    expected_claim_revision,
                    new_rev,
                ],
                |r| r.get(0),
            ).optional().map_err(db_err)?;
            let Some(target) = target else { return Ok(false) };
            tx.execute(
                "UPDATE release_reservations
                 SET state = 'rejected', ended_at = ?2, lease_until_ms = 0,
                     claim_revision = ?3, updated_at = ?2
                 WHERE attempt_job_id = ?1 AND ended_at IS NULL",
                params![owner.job_id, &now, new_rev],
            )
            .map_err(db_err)?;
            if target == "null" && owner.job_id.starts_with("manual-") {
                tx.commit().map_err(db_err)?;
                return Ok(true);
            }
            let binding: TransferBinding = serde_json::from_str(&target).map_err(db_err)?;
            tx.execute(
                "INSERT INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,reason,created_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,'failed','submission rejected',?8)",
                params![owner.job_id,binding.indexer_id.unwrap_or_default(),binding.catalog_item_id,binding.node_ids.first(),
                        owner.info_hash,binding.release_title,binding.grab_score.unwrap_or_default(),now],
            ).map_err(db_err)?;
            tx.commit().map_err(db_err)?;
            Ok(true)
        }).await
    }

    pub async fn torrent_attempt(&self, hash: &str) -> Result<Option<TorrentAttempt>> {
        let hash = hash.to_owned();
        self.with_conn(move |conn| unique_owner(conn, &hash)).await
    }

    /// Hash-only mutation is valid only when it has never named another
    /// generation. Read-only lookups may still show the unique current owner.
    pub async fn legacy_transfer_write(&self, hash: &str) -> Result<Option<TorrentAttempt>> {
        self.check_transfer_owner(hash, false).await
    }

    /// Only the handoff reconciler may interpret an existing handoff receipt.
    /// Its own fingerprint and stage checks must still precede each mutation.
    pub async fn handoff_preflight(&self, hash: &str) -> Result<Option<TorrentAttempt>> {
        self.check_transfer_owner(hash, true).await
    }

    async fn check_transfer_owner(
        &self,
        hash: &str,
        handoff: bool,
    ) -> Result<Option<TorrentAttempt>> {
        if hash.trim().is_empty()
            || hash.trim() != hash
            || hash.eq_ignore_ascii_case("all")
            || hash.contains(['|', ',', '\n', '\r'])
        {
            return Err(MonarrError::Policy("expected one transfer identity".into()));
        }
        let hash = hash.to_ascii_lowercase();
        self.with_conn(move |conn| {
            let owner=unique_owner(conn,&hash)?;
            let conflict: bool=conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash=?1 AND ended_at IS NOT NULL)
                     OR EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?1 COLLATE NOCASE AND state='held')
                     OR EXISTS(SELECT 1 FROM kv_settings WHERE key='bt.crossseed.v1.'||?1
                             OR (?2=0 AND key='bt.handoff.v1.'||?1))",
                params![hash,handoff],|r|r.get(0)).map_err(db_err)?;
            if conflict || has_resolution_hold(conn, &hash)? || owner.as_ref().is_some_and(|a|a.generation!=1 || a.remote_id.is_none()) {
                return Err(MonarrError::Policy("current attempt reference required".into()));
            }
            Ok(owner)
        }).await
    }

    pub async fn torrent_attempts_for_hash(&self, hash: &str) -> Result<Vec<TorrentAttempt>> {
        let hash = hash.to_owned();
        self.with_conn(move |conn| {
            let mut stmt=conn.prepare(&format!("SELECT {ATTEMPT_COLUMNS} FROM torrent_attempts WHERE info_hash=?1 AND ended_at IS NULL ORDER BY instance_id,job_id")).map_err(db_err)?;
            let rows=stmt.query_map([hash],TorrentAttempt::read).map_err(db_err)?;
            rows.collect::<rusqlite::Result<_>>().map_err(db_err)
        }).await
    }

    pub async fn active_attempt(&self, reference: &TransferAttemptRef) -> Result<TorrentAttempt> {
        let reference = reference.clone();
        self.with_conn(move |conn| {
            let job=conn.query_row(&format!("SELECT {ATTEMPT_COLUMNS} FROM torrent_attempts WHERE job_id=?1 AND ended_at IS NULL"),
                [&reference.job_id], TorrentAttempt::read).optional().map_err(db_err)?
                .ok_or_else(||MonarrError::Policy("ended or unknown transfer attempt".into()))?;
            if job.reference()?!=reference {
                return Err(MonarrError::Policy("transfer generation changed".into()));
            }
            Ok(job)
        }).await
    }

    /// The client removal must be independently confirmed. Preserve the
    /// reservation, history and completed file receipts as a tombstone.
    pub async fn confirm_torrent_removal(&self, reference: &TransferAttemptRef) -> Result<()> {
        let owner = reference.clone();
        self.with_conn(move |conn| {
            let tx=conn.transaction().map_err(db_err)?;
            let now = Utc::now().to_rfc3339();
            let count=tx.execute(
                "UPDATE torrent_attempts SET ended_at=?6,end_reason='removed',submission_state='ended',lease_until_ms=0
                 WHERE job_id=?1 AND generation=?2 AND instance_id=?3 AND info_hash=?4 AND driver=?5
                 AND ended_at IS NULL AND remote_id IS NOT NULL",
                 params![owner.job_id,owner.generation,owner.instance_id,owner.info_hash,owner.driver.to_string(),&now]).map_err(db_err)?;
            if count!=1 { return Err(MonarrError::Policy("stale or unconfirmed torrent removal".into())); }
            tx.execute(
                "UPDATE release_reservations SET state='released',ended_at=?2,lease_until_ms=0,updated_at=?2 WHERE attempt_job_id=?1 AND ended_at IS NULL",
                params![owner.job_id,&now]).map_err(db_err)?;
            tx.execute("UPDATE transfer_bindings SET state='held',updated_at=?2 WHERE attempt_id=?1 AND blocklisted=0",
                params![owner.job_id,&now]).map_err(db_err)?;
            tx.execute("DELETE FROM transfers WHERE instance_id=?1 AND backend=?2 AND info_hash=?3",
                params![owner.instance_id,owner.driver.to_string(),owner.info_hash]).map_err(db_err)?;
            tx.commit().map_err(db_err)
        })
        .await
    }

    pub async fn pending_torrent_attempts(&self) -> Result<Vec<TorrentAttempt>> {
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {ATTEMPT_COLUMNS} FROM torrent_attempts
                WHERE remote_id IS NULL AND ended_at IS NULL ORDER BY created_at,job_id"
                ))
                .map_err(db_err)?;
            let rows = stmt.query_map([], TorrentAttempt::read).map_err(db_err)?;
            rows.collect::<rusqlite::Result<_>>().map_err(db_err)
        })
        .await
    }

    /// The receipt and both legacy projections must appear together, including
    /// after a restart. Replaying a receipt cannot reset a later binding state.
    pub async fn accept_torrent(&self, job_id: &str, info: &TransferInfo) -> Result<()> {
        self.accept_torrent_fenced(job_id, info, None).await
    }

    pub async fn accept_torrent_fenced(
        &self,
        job_id: &str,
        info: &TransferInfo,
        expected_claim_revision: Option<i64>,
    ) -> Result<()> {
        let id = job_id.to_owned();
        let handoff = match &self.recovery_claim {
            None => None,
            Some(lease) if lease.receipt && lease.id == id => Some(lease.clone()),
            Some(_) => return Err(MonarrError::Policy("transfer receipt owner changed".into())),
        };
        let info = info.clone();
        Box::pin(self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(db_err)?;
            if let Some(ref lease) = handoff {
                lease.verify_claim(&tx)?;
            }
            let (attempt, target, current_rev): (TorrentAttempt, String, i64) = tx.query_row(
                &format!("SELECT {ATTEMPT_COLUMNS},target_json,claim_revision FROM torrent_attempts WHERE job_id=?1 AND ended_at IS NULL"),
                [&id], |row| Ok((TorrentAttempt::read(row)?,row.get(8)?,row.get(9)?))
            ).map_err(db_err)?;
            if !attempt.matches(&info) {
                return Err(MonarrError::Policy("torrent receipt identity changed".into()));
            }
            crate::movie_owner::receipt(&tx, &attempt, &info)?;
            if expected_claim_revision.is_some_and(|exp| current_rev != exp) {
                return Err(MonarrError::Policy("stale worker claim revision on torrent acceptance".into()));
            }
            if attempt.remote_id.is_some() {
                if expected_claim_revision.is_some() {
                    return Err(MonarrError::Policy("stale worker claim revision: attempt already accepted".into()));
                }
                return Ok(());
            }
            let now = Utc::now().to_rfc3339();
            let new_rev = next_attempt_revision_tx(&tx)?;
            let updated_attempt = tx.execute(
                "UPDATE torrent_attempts
                 SET remote_id=?1,accepted_at=?2,v2_hash=?4,submission_state='accepted',lease_until_ms=0,claim_revision=?5
                 WHERE job_id=?3 AND ended_at IS NULL AND remote_id IS NULL AND claim_revision=?6",
                params![info.id,&now,&id,info.info_hash_v2,new_rev,current_rev],
            ).map_err(db_err)?;
            if updated_attempt != 1 {
                return Err(MonarrError::Policy("stale worker commit during torrent acceptance".into()));
            }
            tx.execute(
                "UPDATE release_reservations
                 SET state='accepted',lease_until_ms=0,claim_revision=?3,updated_at=?2
                 WHERE attempt_job_id=?1 AND ended_at IS NULL",
                params![&id,&now,new_rev],
            ).map_err(db_err)?;
            if target == "null" && id.starts_with("manual-") {
                return tx.commit().map_err(db_err);
            }
            let b: TransferBinding = serde_json::from_str(&target).map_err(db_err)?;
            if b.id != id || !b.info_hash.eq_ignore_ascii_case(&attempt.info_hash) || b.blocklisted {
                return Err(MonarrError::Policy("torrent target does not match its reservation".into()));
            }
            // A block may have arrived after dispatch, while there was no binding to
            // update. Keep the verified receipt, but never arm an import for it.
            // The legacy history and title indexes discard attempt identity and
            // would incorrectly block an independently reviewed mirror.
            let block_reason: Option<String> = tx.query_row(
                "SELECT reason FROM release_blocklist
                 WHERE active=1 AND (
                   (scope_kind='attempt_scoped' AND attempt_id=?1 AND info_hash=?2)
                   OR (scope_kind='catalog_binding' AND catalog_item_id=?3 AND info_hash=?2)
                   OR (scope_kind='unbound_hash' AND info_hash=?2)
                   OR (scope_kind='instance_generation' AND info_hash=?2
                       AND driver=?4 AND instance_id=?5 AND generation=?6)
                   OR (scope_kind='canonical_release' AND (
                       info_hash=?2 OR EXISTS (
                           SELECT 1 FROM release_reservations r WHERE r.attempt_job_id=?1
                           AND (r.canonical_release_key=release_blocklist.canonical_release_key
                               OR r.source_locator_key=release_blocklist.source_locator_key))))
                 ) ORDER BY claim_revision DESC LIMIT 1",
                params![id,attempt.info_hash,b.catalog_item_id,attempt.driver,
                    attempt.instance_id,attempt.generation as i64], |row| row.get(0)
            ).optional().map_err(db_err)?;
            let count = tx.execute(
                "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,node_ids_json,indexer_id,release_title,
                  grab_score,grab_cf_score,grab_explanation_json,state,created_at,updated_at,hnr_protected,attempt_id,
                  blocklisted,blocklist_reason)
                 SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,
                   CASE WHEN ?13 IS NULL THEN 'snatched' ELSE 'blocklisted' END,
                   ?10,?11,?12,?1,?13 IS NOT NULL,?13
                 WHERE NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?2 COLLATE NOCASE AND attempt_id='')",
                params![id,attempt.info_hash,b.catalog_item_id,serde_json::to_string(&b.node_ids).map_err(db_err)?,
                        b.indexer_id,b.release_title,b.grab_score,b.grab_cf_score,b.grab_explanation.to_string(),
                        b.created_at.to_rfc3339(),now,info.is_private,block_reason],
            ).map_err(db_err)?;
            if count != 1 {
                return Err(MonarrError::Policy("conflicting legacy torrent binding".into()));
            }
            if block_reason.is_some() {
                // The block transaction owns history. A blocked row has no import
                // claim to hand off, and a late receipt is not a new grab.
                return tx.commit().map_err(db_err);
            }
            // Only the receipt worker that accepted this attempt can claim
            // the immediate handoff. A hold drops this mark with the row.
            if let Some(ref lease) = handoff {
                let stamped = tx.execute(
                    "UPDATE transfer_recovery SET revision=?1
                     WHERE kind='import' AND id=?2 AND attempt_id=?2 AND revision=0 AND lease_until_ms=0",
                    params![lease.revision,id],
                ).map_err(db_err)?;
                if stamped != 1 {
                    return Err(MonarrError::Policy("transfer import handoff changed".into()));
                }
            }
            tx.execute(
                "INSERT INTO grab_history(id,indexer_id,catalog_item_id,node_id,info_hash,release_title,score,outcome,created_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,'snatched',?8)",
                params![id,b.indexer_id.unwrap_or_default(),b.catalog_item_id,b.node_ids.first(),
                        attempt.info_hash,b.release_title,b.grab_score.unwrap_or_default(),now],
            ).map_err(db_err)?;
            tx.commit().map_err(db_err)
        }))
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::{CatalogItem, MediaKind, TransferBindingState};

    #[tokio::test]
    async fn manual_torrent_receipt_survives_restart_without_catalog_effects() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("manual.db");
        let hash = "abc9".repeat(10);
        let driver = TransferBackendKind::Transmission;
        let db = Database::open(&path)?;
        let first = db
            .reserve_manual_torrent(driver, "one", None, &hash)
            .await?;
        let original = first.reference()?;
        drop(db);
        let db = Database::open(&path)?;
        assert_eq!(db.pending_torrent_attempts().await?.len(), 1);
        assert_eq!(db.transfer_work(true).await?.len(), 1);
        assert!(db
            .reserve_manual_torrent(driver, "two", None, &hash)
            .await
            .is_err());
        let mut observed = TransferInfo {
            id: "opaque".into(),
            backend: driver,
            info_hash: hash.clone(),
            instance_id: "two".into(),
            tags: vec![first.marker()],
            ..Default::default()
        };
        assert!(db.accept_torrent(&first.job_id, &observed).await.is_err());
        observed.instance_id = "one".into();
        db.accept_torrent(&first.job_id, &observed).await?;
        db.accept_torrent(&first.job_id, &observed).await?;
        assert!(db.transfer_work(true).await?.is_empty());
        assert!(!db.reject_torrent(&original).await?);
        assert!(db.active_attempt(&original).await?.owns_live_row(&observed));
        db.confirm_torrent_removal(&original).await?;
        let next = db
            .reserve_manual_torrent(driver, "one", None, &hash)
            .await?;
        assert_eq!(next.generation, 2);
        assert_ne!(next.marker(), first.marker());
        assert!(db.accept_torrent(&first.job_id, &observed).await.is_err());
        assert!(db.reject_torrent(&next.reference()?).await?);
        let current = db
            .reserve_manual_torrent(driver, "one", None, &hash)
            .await?;
        observed.tags = vec![current.marker()];
        db.accept_torrent(&current.job_id, &observed).await?;
        assert_eq!(current.generation, 3);
        assert!(db.legacy_transfer_write(&hash).await.is_err());
        assert!(db
            .active_attempt(&current.reference()?)
            .await?
            .owns_live_row(&observed));
        assert!(db.find_transfer_bindings_by_hash(&hash).await?.is_empty());
        assert!(db.transfer_work(true).await?.is_empty());
        let count: i64 = db
            .with_conn(|conn| {
                conn.query_row("SELECT count(*) FROM grab_history", [], |row| row.get(0))
                    .map_err(db_err)
            })
            .await?;
        assert_eq!(count, 0);
        Ok(())
    }

    #[tokio::test]
    async fn torrent_receipt_survives_restart_and_rolls_back_both_projections() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("queue.db");
        let hash = "abcd".repeat(10);
        let now = Utc::now();
        let target = TransferBinding {
            id: "first".into(),
            info_hash: hash.clone(),
            catalog_item_id: "movie".into(),
            node_ids: Vec::new(),
            indexer_id: Some("source".into()),
            release_title: "Example".into(),
            grab_score: Some(100),
            grab_cf_score: 5,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        {
            let mut conn = rusqlite::Connection::open(&path).map_err(db_err)?;
            Database::run_migrations_up_to(&mut conn, 35)?;
        }
        let driver = TransferBackendKind::Qbittorrent;
        {
            let db = Database::open(&path)?;
            db.upsert_catalog_item(&CatalogItem {
                id: "movie".into(),
                kind: MediaKind::Movie,
                title: "Example".into(),
                year: None,
                external_id: None,
                monitored: true,
                quality_profile: "HD".into(),
                root_path: dir.path().into(),
                status: "wanted".into(),
                metadata_json: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            })
            .await?;
            db.reserve_torrent(driver, "one", None, &target).await?;
        }
        let db = Database::open(&path)?;
        let attempts = db.pending_torrent_attempts().await?;
        assert_eq!(attempts.len(), 1);
        let attempt = &attempts[0];
        let mut other = target.clone();
        other.id = "second".into();
        assert!(db
            .reserve_torrent(driver, "one", None, &other)
            .await
            .is_err());
        assert!(db
            .reserve_torrent(driver, "two", None, &other)
            .await
            .is_err());
        let mut info = TransferInfo {
            id: "1234".into(),
            info_hash: hash.clone(),
            backend: driver,
            instance_id: "two".into(),
            is_private: true,
            ..Default::default()
        };
        assert!(db.accept_torrent(&attempt.job_id, &info).await.is_err());
        info.instance_id = "one".into();
        assert!(db.accept_torrent("second", &info).await.is_err());
        db.with_conn(|conn| conn.execute_batch(
            "CREATE TRIGGER fail_receipt BEFORE INSERT ON grab_history BEGIN SELECT RAISE(ABORT,'injected'); END;"
        ).map_err(db_err)).await?;
        assert!(db.accept_torrent(&attempt.job_id, &info).await.is_err());
        assert!(db.find_transfer_bindings_by_hash(&hash).await?.is_empty());
        assert_eq!(db.pending_torrent_attempts().await?.len(), 1);
        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_receipt")
                .map_err(db_err)
        })
        .await?;
        db.accept_torrent(&attempt.job_id, &info).await?;
        drop(db);
        let db = Database::open(&path)?;
        db.accept_torrent(&attempt.job_id, &info).await?;
        info.id = "different".into();
        assert!(db.accept_torrent(&attempt.job_id, &info).await.is_err());
        assert!(db.pending_torrent_attempts().await?.is_empty());
        let stored = db.find_transfer_bindings_by_hash(&hash).await?;
        assert_eq!(stored.len(), 1);
        assert!(stored[0].hnr_protected);
        assert_eq!(db.list_grab_history_for_item("movie").await?.len(), 1);
        Ok(())
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use monarr_core::{
        BindingMatchSource, TransferBindingState, TransferFileBinding, TransferState,
    };
    use rusqlite::Connection;

    fn target(id: &str) -> TransferBinding {
        let now = Utc::now();
        TransferBinding {
            id: id.into(),
            info_hash: "ab".repeat(20),
            catalog_item_id: "movie".into(),
            node_ids: vec!["edition".into()],
            indexer_id: None,
            release_title: "release".into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        }
    }

    const ITEM:&str="INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at) VALUES('movie','movie','Test','/library','now','now')";

    #[tokio::test]
    async fn w06_late_block_survives_receipt_recovery_without_marking_pending_mirror() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("late-block.db");
        let db = Database::open(&path)?;
        db.with_conn(|c| c.execute_batch(ITEM).map_err(db_err))
            .await?;
        let driver = TransferBackendKind::Qbittorrent;
        let primary = db
            .reserve_torrent_target(driver, "one", None, &target("a"), true)
            .await?;
        let mirror = db
            .reserve_torrent_target(driver, "two", None, &target("b"), true)
            .await?;
        let (rev, _) = db.attempt_claim_revision("a").await?.unwrap();
        db.mark_attempt_unknown_fenced(&primary.reference()?, rev)
            .await?
            .unwrap();
        let hash = &primary.info_hash;
        let block = db
            .commit_blocklist_decision(
                hash,
                "bad pack",
                Some(driver),
                Some("one"),
                Some(primary.generation),
                Some("a"),
                None,
                None,
                None,
                false,
            )
            .await?;
        assert!(block.2);
        drop(db);
        let db = Database::open(&path)?;
        let observed = |a: &TorrentAttempt| TransferInfo {
            id: format!("remote-{}", a.job_id),
            info_hash: a.info_hash.clone(),
            backend: driver,
            instance_id: a.instance_id.clone(),
            tags: vec![a.marker()],
            ..Default::default()
        };
        let receipt = db
            .transfer_work(true)
            .await?
            .into_iter()
            .find(|w| w.id == "a")
            .unwrap();
        let claim = db.claim_transfer_work(receipt).await?.unwrap();
        assert!(db
            .accept_torrent_fenced("a", &observed(&primary), Some(rev))
            .await
            .is_err());
        db.for_recovery(&claim)
            .accept_torrent("a", &observed(&primary))
            .await?;
        assert!(db.claim_receipted_import(&claim).await?.is_none());
        db.accept_torrent("b", &observed(&mirror)).await?;
        drop(db);
        let db = Database::open(&path)?;
        db.accept_torrent("a", &observed(&primary)).await?;
        assert!(db
            .active_attempt(&primary.reference()?)
            .await?
            .owns_live_row(&observed(&primary)));
        let blocked = db.bindings_for_attempt(hash, Some("a")).await?.remove(0);
        assert!(blocked.blocklisted);
        assert_eq!(blocked.state, TransferBindingState::Blocklisted);
        assert_eq!(blocked.blocklist_reason.as_deref(), Some("bad pack"));
        let work = db.transfer_work(true).await?;
        assert_eq!(work.len(), 1);
        assert_eq!(work[0].id, "b");
        assert!(!work[0].receipt);
        let history = db.list_grab_history_for_item("movie").await?;
        assert_eq!(history.len(), 2);
        assert_eq!(
            history
                .iter()
                .filter(|e| e.outcome == "blocklisted")
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn ownership_upgrade_preserves_verified_links_and_holds_legacy_collisions() -> Result<()> {
        let mut c = Connection::open_in_memory().map_err(db_err)?;
        c.execute_batch("PRAGMA foreign_keys=ON").map_err(db_err)?;
        Database::run_migrations_up_to(&mut c, 41)?;
        c.execute_batch(ITEM).map_err(db_err)?;
        let b = target("original");
        c.execute("INSERT INTO torrent_attempts VALUES('original','qbittorrent','A',?1,NULL,?2,'opaque','now','now')",
            params![b.info_hash,serde_json::to_string(&b).map_err(db_err)?]).map_err(db_err)?;
        c.execute("INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at) VALUES ('original',?1,'movie','same','now','now')",[&b.info_hash]).map_err(db_err)?;
        c.execute("INSERT INTO transfer_file_bindings(info_hash,file_index,relative_path,size_bytes,catalog_item_id,media_file_id,match_source,confidence,updated_at) VALUES(?1,0,'a',2,'movie','file','manual_override',1,'now')",[&b.info_hash]).map_err(db_err)?;
        c.execute_batch("INSERT INTO torrent_attempts VALUES('bad','qbittorrent','B','missing',NULL,'malformed',NULL,'now',NULL);
            INSERT INTO torrent_attempts VALUES('partial','transmission','C','partial',NULL,json_object('id','partial','info_hash','partial','node_ids',json_array(),'catalog_item_id','movie'),NULL,'now',NULL);
            INSERT INTO transfers(info_hash,name,backend,state,save_path,added_at,updated_at) VALUES('old','same','qbittorrent','Paused','/old','now','now');
            INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at) VALUES ('old','old','movie','same','now','now');
            CREATE TABLE transfer_resolution_holds(test INTEGER);").map_err(db_err)?;
        assert!(Database::run_migrations_up_to(&mut c, 43).is_err());
        assert!(!crate::schema::migration_applied(&c, 43)?);
        assert_eq!(
            c.query_row("SELECT count(*) FROM torrent_attempts", [], |r| r
                .get::<_, i64>(0))
                .map_err(db_err)?,
            3
        );
        c.execute_batch("DROP TABLE transfer_resolution_holds")
            .map_err(db_err)?;
        for _ in 0..2 {
            Database::run_migrations_up_to(&mut c, 43)?;
            let count = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0)).map_err(db_err);
            assert_eq!(count("SELECT count(*) FROM pragma_foreign_key_check")?, 0);
            assert_eq!(count("SELECT count(*) FROM transfer_resolution_holds")?, 4);
            assert_eq!(count("SELECT count(*) FROM transfers WHERE state='Paused' AND save_path='/old' AND instance_id=''")?,1);
            assert_eq!(
                count("SELECT count(*) FROM transfer_bindings WHERE id='old' AND state='held'")?,
                1
            );
            assert_eq!(count("SELECT count(*) FROM transfer_file_bindings f JOIN transfer_bindings b ON b.id=f.binding_id JOIN torrent_attempts t ON b.attempt_id=t.job_id WHERE t.instance_id='A' AND t.generation=1 AND t.remote_id='opaque' AND f.media_file_id='file'")?,1);
            assert_eq!(count("SELECT count(*) FROM torrent_attempts_v41")?, 3);
        }
        Ok(())
    }

    #[tokio::test]
    async fn ownership_holds_block_hash_writes_and_reservations_for_seeds_and_orphan_slots(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("legacy.db");
        let seed = "AbCd".repeat(10);
        let slot = "Ef01".repeat(10);
        {
            let mut conn = Connection::open(&path).map_err(db_err)?;
            Database::run_migrations_up_to(&mut conn, 41)?;
            conn.execute_batch(ITEM).map_err(db_err)?;
            conn.execute(
                "INSERT INTO transfer_bindings
                    (id,info_hash,catalog_item_id,release_title,state,created_at,updated_at)
                 VALUES ('seed',?1,'movie','seeding release','seeding','now','now')",
                [&seed],
            )
            .map_err(db_err)?;
            conn.execute(
                "INSERT INTO transfer_file_bindings
                    (info_hash,file_index,relative_path,size_bytes,catalog_item_id,match_source,confidence,updated_at)
                 VALUES (?1,12,'orphan',2,'movie','manual_override',1,'now')",
                [&slot],
            )
            .map_err(db_err)?;
        }
        let db = Database::open(&path)?;
        let driver = TransferBackendKind::Qbittorrent;
        for hash in [seed.to_ascii_uppercase(), slot.to_ascii_uppercase()] {
            assert!(matches!(
                db.legacy_transfer_write(&hash).await,
                Err(MonarrError::Policy(_))
            ));
            assert!(matches!(
                db.handoff_preflight(&hash).await,
                Err(MonarrError::Policy(_))
            ));
            assert!(matches!(
                db.reserve_manual_torrent(driver, "one", None, &hash).await,
                Err(MonarrError::Policy(_))
            ));
            let mut binding = target("new-owner");
            binding.info_hash = hash.clone();
            assert!(matches!(
                db.reserve_torrent_target(driver, "two", None, &binding, true)
                    .await,
                Err(MonarrError::Policy(_))
            ));
            let magnet = format!("magnet:?xt=urn:btih:{hash}");
            assert!(matches!(
                db.reserve_canonical_release(
                    "irc",
                    None,
                    Some(&magnet),
                    "release",
                    None,
                    None,
                    true,
                    None
                )
                .await,
                Err(MonarrError::Policy(_))
            ));
        }
        // A fetch can start before the hash is known. Discovering a held
        // slot must leave the original lease intact for its caller to release.
        let (rid, rev, _, _) = db
            .reserve_canonical_release(
                "rss",
                Some("test"),
                None,
                "release",
                None,
                None,
                false,
                None,
            )
            .await?;
        assert!(matches!(
            db.reconcile_and_reserve_torrent_attempt(
                Some(&rid),
                Some(rev),
                "rss",
                driver,
                "one",
                None,
                &slot,
                None,
                Some("test"),
                None,
                Some("release"),
                None,
                false,
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(
            db.release_canonical_reservation(&rid, Some(rev), "held")
                .await?
        );
        assert!(db.pending_torrent_attempts().await?.is_empty());
        // A shorter identity sharing the slot's prefix is unrelated.
        assert!(db.legacy_transfer_write("ef01").await?.is_none());
        assert!(db.handoff_preflight("ef01").await?.is_none());
        db.reserve_manual_torrent(driver, "one", None, &"ef02".repeat(10))
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn ownership_keeps_independent_slots_and_tombstones_old_receipts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("claims.db");
        let db = Database::open(&path)?;
        db.with_conn(|c| c.execute_batch(ITEM).map_err(db_err))
            .await?;
        let driver = TransferBackendKind::Qbittorrent;
        let t = target("one");
        for prefix in ["bt.crossseed.v1.", "bt.handoff.v1."] {
            let key = format!("{prefix}{}", t.info_hash);
            db.set_kv(&key, &serde_json::json!({"state":"pending"}))
                .await?;
            assert!(db.legacy_transfer_write(&t.info_hash).await.is_err());
            assert_eq!(
                db.handoff_preflight(&t.info_hash).await.is_ok(),
                prefix == "bt.handoff.v1."
            );
            assert!(db
                .reserve_torrent_target(driver, "one", None, &t, true)
                .await
                .is_err());
            db.with_conn(move |conn| {
                conn.execute("DELETE FROM kv_settings WHERE key=?1", [key])
                    .map_err(db_err)?;
                Ok(())
            })
            .await?;
        }
        let mut recorded = Vec::new();
        for (index, name) in ["one", "two"].into_iter().enumerate() {
            let b = target(name);
            let owner = db
                .reserve_torrent_target(driver, name, None, &b, true)
                .await?;
            let info = TransferInfo {
                id: "remote-1".into(),
                info_hash: b.info_hash.clone(),
                instance_id: name.into(),
                name: "same".into(),
                backend: driver,
                state: TransferState::Paused,
                save_path: dir.path().join(name),
                tags: vec![owner.marker()],
                ..Default::default()
            };
            db.accept_torrent(&b.id, &info).await?;
            db.upsert_transfer(&info).await?;
            let file = TransferFileBinding {
                info_hash: b.info_hash.clone(),
                file_index: 0,
                relative_path: "same.mkv".into(),
                size_bytes: 9,
                catalog_item_id: b.catalog_item_id.clone(),
                catalog_node_id: Some("edition".into()),
                media_file_id: Some(format!("file-{name}")),
                dev: Some(1),
                ino: Some(index as u64 + 12),
                match_source: BindingMatchSource::GrabExact,
                confidence: 1.0,
                imported_at: Some(Utc::now()),
                updated_at: Utc::now(),
            };
            db.upsert_target_slots(Some(&b.id), std::slice::from_ref(&file))
                .await?;
            recorded.push((owner, info, file));
        }
        let snapshot = dir.path().join("recovery.db");
        db.backup_into(&snapshot).await?;
        let restored = Database::open(&snapshot)?;
        assert_eq!(
            restored
                .torrent_attempts_for_hash(&t.info_hash)
                .await?
                .len(),
            2
        );
        assert_eq!(restored.list_grab_history_for_item("movie").await?.len(), 2);
        assert!(restored.pending_torrent_attempts().await?.is_empty());
        assert_eq!(restored.transfer_work(false).await?.len(), 2);
        drop(restored);
        drop(db);
        let db = Database::open(&path)?;
        assert_eq!(db.list_persisted_transfers().await?.len(), 2);
        assert!(db.torrent_attempt(&t.info_hash).await.is_err());
        assert!(db
            .find_transfer_bindings_by_hash(&t.info_hash)
            .await
            .is_err());
        assert!(db
            .list_transfer_file_bindings_by_hash(&t.info_hash)
            .await
            .is_err());
        assert!(db
            .mark_transfer_binding_blocklisted(&t.info_hash, "ambiguous")
            .await
            .is_err());
        for (a, _, f) in &recorded {
            let slots = db.target_slots(&t.info_hash, Some(&a.job_id)).await?;
            assert_eq!(slots.len(), 1);
            assert_eq!(
                (slots[0].ino, &slots[0].media_file_id),
                (f.ino, &f.media_file_id)
            );
        }
        let (a, info, file) = &recorded[0];
        let token = a.reference()?;
        db.confirm_torrent_removal(&token).await?;
        let newer = db
            .reserve_torrent_target(driver, "ONE", None, &target("three"), true)
            .await?;
        assert_eq!(newer.generation, 2);
        assert!(db.accept_torrent(&a.job_id, info).await.is_err());
        assert!(db.confirm_torrent_removal(&token).await.is_err());
        assert!(db
            .upsert_target_slots(Some("one"), std::slice::from_ref(file))
            .await
            .is_err());
        assert!(db.active_attempt(&token).await.is_err());
        assert_eq!(db.list_persisted_transfers().await?[0].instance_id, "two");
        assert_eq!(db.list_grab_history_for_item("movie").await?.len(), 2);
        assert!(db
            .target_slots(&t.info_hash, Some("three"))
            .await?
            .is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn pinned_target_race_across_instances_has_single_winner_and_persists_explicit_owner(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("pinned-race.db");
        let db = Database::open(&path)?;
        db.with_conn(|c| c.execute_batch(ITEM).map_err(db_err))
            .await?;
        let driver = TransferBackendKind::Qbittorrent;
        let b1 = target("pin-one");
        let b2 = target("pin-two");
        let (first, second) = tokio::join!(
            db.reserve_pinned_torrent_target(driver, "one", None, &b1),
            db.reserve_pinned_torrent_target(driver, "two", None, &b2),
        );
        let winner = match (first, second) {
            (Ok(attempt), Err(_)) | (Err(_), Ok(attempt)) => attempt,
            other => panic!("expected exactly one pinned winner, got {other:?}"),
        };
        assert!(winner.explicit_owner);
        drop(db);

        let db = Database::open(&path)?;
        let active = db.torrent_attempts_for_hash(&b1.info_hash).await?;
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].job_id, winner.job_id);
        assert_eq!(active[0].instance_id, winner.instance_id);
        assert!(active[0].explicit_owner);
        assert!(db
            .reserve_pinned_torrent_target(driver, "other", None, &target("pin-three"))
            .await
            .is_err());

        assert!(db.reject_torrent(&winner.reference()?).await?);
        let retried = db
            .reserve_pinned_torrent_target(driver, &winner.instance_id, None, &target("pin-retry"))
            .await?;
        assert_eq!(retried.generation, 2);
        assert!(retried.explicit_owner);
        Ok(())
    }

    #[tokio::test]
    async fn canonical_locator_dedup_redacts_secrets_and_fences_stale_revisions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("w06-fence.db");
        let db = Database::open(&path)?;

        // Canonical identity normalizes IRC torrent-id and Torznab/HTTP secret URLs to identical key without passkeys.
        let secret_url = "https://broadcasthe.net/torrents.php?action=download&id=4242&authkey=SECRET_AUTH&torrent_pass=SECRET_PASS";
        let (ck_irc, lk_irc, _) = Database::canonical_release_identity(
            None,
            None,
            Some("btn"),
            Some("irc://btn/torrent/4242"),
            Some("Show.S01E01.1080p.WEB-DL"),
        );
        let (ck_http, lk_http, _) = Database::canonical_release_identity(
            None,
            None,
            Some("btn"),
            Some(secret_url),
            Some("Show.S01E01.1080p.WEB-DL"),
        );
        assert_eq!(ck_irc, ck_http);
        assert_eq!(lk_irc.as_deref(), Some("tid:btn:4242"));
        assert_eq!(lk_http, lk_irc);
        assert!(!ck_http.contains("SECRET_AUTH"));
        assert!(!ck_http.contains("SECRET_PASS"));

        // Concurrent source-level canonical reservation allows exactly one winner and blocks the second.
        let (rid, res_rev, _, _) = db
            .reserve_canonical_release(
                "irc",
                Some("btn"),
                Some("irc://btn/torrent/4242"),
                "Show.S01E01.1080p.WEB-DL",
                None,
                None,
                false,
                None,
            )
            .await?;
        assert!(db
            .reserve_canonical_release(
                "rss",
                Some("btn"),
                Some(secret_url),
                "Show.S01E01.1080p.WEB-DL",
                None,
                None,
                false,
                None,
            )
            .await
            .is_err());

        // Atomic reconciliation promotes canonical reservation -> pre-committed torrent_attempt with claim_rev.
        let hash = "12ab".repeat(10);
        let driver = TransferBackendKind::Qbittorrent;
        let (attempt, rev1) = db
            .reconcile_and_reserve_torrent_attempt(
                Some(&rid),
                Some(res_rev),
                "irc",
                driver,
                "qbit-a",
                Some("tv".into()),
                &hash,
                None,
                Some("btn"),
                Some(secret_url),
                Some("Show.S01E01.1080p.WEB-DL"),
                None,
                false,
            )
            .await?;
        assert_eq!(attempt.generation, 1);
        let rid_q = rid.clone();
        let stored_res: (Option<String>, String) = db
            .with_conn(move |c| {
                c.query_row(
                    "SELECT source_locator_key, canonical_release_key FROM release_reservations WHERE reservation_id = ?1",
                    [&rid_q],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(db_err)
            })
            .await?;
        assert!(!stored_res.0.as_deref().unwrap_or("").contains("SECRET_"));
        assert!(!stored_res.1.contains("SECRET_"));

        // Stale claim revision cannot accept or reject after unknown escalation advances claim_revision.
        let owner_ref = attempt.reference()?;
        let rev2 = db
            .mark_attempt_unknown_fenced(&owner_ref, rev1)
            .await?
            .expect("first unknown transition succeeds");
        assert!(rev2 > rev1);
        assert!(!db.reject_torrent_fenced(&owner_ref, Some(rev1)).await?);

        let wrong_instance = TransferInfo {
            id: "rem-1".into(),
            info_hash: hash.clone(),
            backend: driver,
            instance_id: "qbit-b".into(),
            ..Default::default()
        };
        assert!(db
            .accept_torrent_fenced(&attempt.job_id, &wrong_instance, Some(rev2))
            .await
            .is_err());

        let verified = TransferInfo {
            id: "rem-1".into(),
            info_hash: hash.clone(),
            backend: driver,
            instance_id: "qbit-a".into(),
            tags: vec![attempt.marker()],
            ..Default::default()
        };
        assert!(db
            .accept_torrent_fenced(&attempt.job_id, &verified, Some(rev1))
            .await
            .is_err());
        db.accept_torrent_fenced(&attempt.job_id, &verified, Some(rev2))
            .await?;

        // Replaying stale commit or paused explicit mirror separation preserves independent explicit owner.
        assert!(db
            .accept_torrent_fenced(&attempt.job_id, &verified, Some(rev2))
            .await
            .is_err());
        let (mirror, mirror_rev) = db
            .reconcile_and_reserve_torrent_attempt(
                None,
                None,
                "manual",
                driver,
                "qbit-mirror",
                None,
                &hash,
                None,
                None,
                None,
                Some("Show.S01E01.1080p.WEB-DL"),
                None,
                true,
            )
            .await?;
        let mirror_info = TransferInfo {
            id: "rem-mirror".into(),
            info_hash: hash.clone(),
            backend: driver,
            instance_id: "qbit-mirror".into(),
            tags: vec![mirror.marker()],
            ..Default::default()
        };
        db.accept_torrent_fenced(&mirror.job_id, &mirror_info, Some(mirror_rev))
            .await?;
        db.confirm_torrent_removal(&owner_ref).await?;
        let remaining = db.torrent_attempts_for_hash(&hash).await?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].instance_id, "qbit-mirror");
        Ok(())
    }

    #[tokio::test]
    async fn replacement_reservation_pairs_with_active_source_and_fences_unbacked_and_third_attempt(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("w06-replacement.db");
        let db = Database::open(&path)?;
        db.with_conn(|c| {
            c.execute(ITEM, []).map_err(db_err)?;
            c.execute(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('show','tv','Show','/library/tv','now','now')",
                [],
            )
            .map_err(db_err)?;
            c.execute(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('restricted-item','adult','Secret','/library/adult','now','now')",
                [],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;

        let driver = TransferBackendKind::Qbittorrent;
        let mk_binding = |id: &str, hash: &str, item: &str, nodes: Vec<&str>| {
            let mut b = target(id);
            b.id = id.into();
            b.info_hash = hash.into();
            b.catalog_item_id = item.into();
            b.node_ids = nodes.into_iter().map(str::to_owned).collect();
            b.release_title = format!("Example.2024.1080p.WEB-DL-{id}");
            b
        };
        let mk_info = |hash: &str, tag: &str| TransferInfo {
            id: format!("rem-{tag}"),
            info_hash: hash.into(),
            backend: driver,
            instance_id: "qbit-1".into(),
            tags: vec![tag.into()],
            ..Default::default()
        };

        let src_hash = "11".repeat(20);
        let alt_hash = "22".repeat(20);
        let third_hash = "33".repeat(20);
        let missing_src = "99".repeat(20);

        // 1. Unbacked source (does not exist / missing transfer_bindings / restricted / same hash) fails closed.
        let unbacked_alt = mk_binding("alt-unbacked", &alt_hash, "movie", vec![]);
        assert!(matches!(
            db.reserve_replacement_torrent(driver, "qbit-1", None, &missing_src, &unbacked_alt)
                .await,
            Err(MonarrError::Policy(_))
        ));
        let unaccepted_src = mk_binding("src-unaccepted", &src_hash, "movie", vec![]);
        let unaccepted_attempt = db
            .reserve_torrent(driver, "qbit-1", None, &unaccepted_src)
            .await?;
        assert!(matches!(
            db.reserve_replacement_torrent(driver, "qbit-1", None, &src_hash, &unbacked_alt)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(db.reject_torrent(&unaccepted_attempt.reference()?).await?);

        // Restricted catalog target fails closed even when forced into replacement API.
        let restricted_b = mk_binding("alt-restricted", &alt_hash, "restricted-item", vec![]);
        assert!(matches!(
            db.reserve_replacement_torrent(driver, "qbit-1", None, &src_hash, &restricted_b)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // 2. Reserve + accept active movie source; ordinary gates must still block duplicates.
        let src_b = mk_binding("src-movie", &src_hash, "movie", vec![]);
        let src_attempt = db.reserve_torrent(driver, "qbit-1", None, &src_b).await?;
        db.accept_torrent(
            &src_attempt.job_id,
            &mk_info(&src_hash, &src_attempt.marker()),
        )
        .await?;

        let alt_b = mk_binding("alt-movie", &alt_hash, "movie", vec![]);
        assert!(matches!(
            db.reserve_torrent(driver, "qbit-1", None, &alt_b).await,
            Err(MonarrError::Policy(ref m)) if m.contains("video reservation")
        ));
        assert!(matches!(
            db.reserve_torrent_target(driver, "qbit-2", None, &alt_b, true)
                .await,
            Err(MonarrError::Policy(ref m)) if m.contains("video reservation")
        ));
        // Same source/alt hash or wrong node scope fails closed.
        let same_hash_b = mk_binding("alt-same", &src_hash, "movie", vec![]);
        assert!(matches!(
            db.reserve_replacement_torrent(driver, "qbit-1", None, &src_hash, &same_hash_b)
                .await,
            Err(MonarrError::Policy(_))
        ));
        let wrong_nodes_b = mk_binding("alt-wrong-nodes", &alt_hash, "movie", vec!["extra"]);
        assert!(matches!(
            db.reserve_replacement_torrent(driver, "qbit-1", None, &src_hash, &wrong_nodes_b)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // A valid live source cannot authorize a replacement while an
        // unresolved legacy file slot also claims that hash.
        let slot = format!("{src_hash}:0");
        let held = slot.clone();
        db.with_conn(move |c| {
            c.execute(
                "INSERT INTO transfer_resolution_holds VALUES ('slot',?1,'unresolved')",
                [held],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;
        assert!(matches!(
            db.reserve_replacement_torrent(driver, "qbit-1", None, &src_hash, &alt_b)
                .await,
            Err(MonarrError::Policy(_))
        ));
        db.active_attempt(&src_attempt.reference()?).await?;
        db.with_conn(move |c| {
            c.execute(
                "DELETE FROM transfer_resolution_holds WHERE source='slot' AND row_key=?1",
                [slot],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;

        // 3. Valid paired replacement succeeds while pending and after acceptance, and blocks a 3rd attempt.
        let alt_attempt = db
            .reserve_replacement_torrent(driver, "qbit-1", None, &src_hash, &alt_b)
            .await?;
        let third_b = mk_binding("third-movie", &third_hash, "movie", vec![]);
        assert!(matches!(
            db.reserve_replacement_torrent(driver, "qbit-1", None, &src_hash, &third_b)
                .await,
            Err(MonarrError::Policy(_))
        ));
        db.accept_torrent(
            &alt_attempt.job_id,
            &mk_info(&alt_hash, &alt_attempt.marker()),
        )
        .await?;
        assert!(matches!(
            db.reserve_replacement_torrent(driver, "qbit-1", None, &src_hash, &third_b)
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(matches!(
            db.reserve_torrent(driver, "qbit-1", None, &third_b).await,
            Err(MonarrError::Policy(_))
        ));

        // 4. Confirming removal on source OR source transitioning to imported prevents further pairing unless replaced after alt removal.
        db.confirm_torrent_removal(&alt_attempt.reference()?)
            .await?;
        let third_after_alt_removed = db
            .reserve_replacement_torrent(driver, "qbit-1", None, &src_hash, &third_b)
            .await?;
        db.accept_torrent(
            &third_after_alt_removed.job_id,
            &mk_info(&third_hash, &third_after_alt_removed.marker()),
        )
        .await?;
        let stored_src = db
            .bindings_for_attempt(&src_hash, Some(&src_attempt.job_id))
            .await?
            .remove(0);
        db.update_transfer_import_state(&stored_src, TransferBindingState::Imported)
            .await?;
        let fourth_b = mk_binding("fourth-movie", &"44".repeat(20), "movie", vec![]);
        db.confirm_torrent_removal(&third_after_alt_removed.reference()?)
            .await?;
        // Source is now `imported` (not snatched/downloading/stalled), so pairing fails closed.
        assert!(matches!(
            db.reserve_replacement_torrent(driver, "qbit-1", None, &src_hash, &fourth_b)
                .await,
            Err(MonarrError::Policy(_))
        ));

        // 5. TV episode node exact pairing + disjoint episode isolation + pack overlap fencing.
        let ep1_src_h = "51".repeat(20);
        let ep1_alt_h = "52".repeat(20);
        let ep1_third_h = "53".repeat(20);
        let ep2_src_h = "61".repeat(20);
        let ep2_alt_h = "62".repeat(20);
        let ep1_src_a = db
            .reserve_torrent(
                driver,
                "qbit-1",
                None,
                &mk_binding("ep1-src", &ep1_src_h, "show", vec!["ep-1"]),
            )
            .await?;
        db.accept_torrent(&ep1_src_a.job_id, &mk_info(&ep1_src_h, &ep1_src_a.marker()))
            .await?;
        let ep2_src_a = db
            .reserve_torrent(
                driver,
                "qbit-1",
                None,
                &mk_binding("ep2-src", &ep2_src_h, "show", vec!["ep-2"]),
            )
            .await?;
        db.accept_torrent(&ep2_src_a.job_id, &mk_info(&ep2_src_h, &ep2_src_a.marker()))
            .await?;

        // Wrong episode pairing fails closed.
        assert!(matches!(
            db.reserve_replacement_torrent(
                driver,
                "qbit-1",
                None,
                &ep1_src_h,
                &mk_binding("ep-mismatch", &ep1_alt_h, "show", vec!["ep-2"]),
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        // Valid ep-1 replacement succeeds and blocks 3rd on ep-1, without blocking disjoint ep-2 replacement.
        db.reserve_replacement_torrent(
            driver,
            "qbit-1",
            None,
            &ep1_src_h,
            &mk_binding("ep1-alt", &ep1_alt_h, "show", vec!["ep-1"]),
        )
        .await?;
        assert!(matches!(
            db.reserve_replacement_torrent(
                driver,
                "qbit-1",
                None,
                &ep1_src_h,
                &mk_binding("ep1-third", &ep1_third_h, "show", vec!["ep-1"]),
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        db.reserve_replacement_torrent(
            driver,
            "qbit-1",
            None,
            &ep2_src_h,
            &mk_binding("ep2-alt", &ep2_alt_h, "show", vec!["ep-2"]),
        )
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn accept_torrent_fenced_keeps_reservation_open_until_removal_and_hashes_fallback_url(
    ) -> Result<()> {
        let key = canonical_locator_key(
            None,
            Some("https://t.invalid/dl/123/SECRET_PK.torrent?rsskey=RSS_SEC"),
        )
        .expect("fallback locator key");
        assert!(key.starts_with("urlsha256:"));
        assert!(!key.contains("SECRET_PK"));
        assert!(!key.contains("RSS_SEC"));

        let db = Database::open_in_memory()?;
        let now = Utc::now();
        let hash = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2";
        db.upsert_catalog_item(&monarr_core::CatalogItem {
            id: "mv-cds07".into(),
            kind: monarr_core::MediaKind::Movie,
            title: "Reservation Test".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: std::path::PathBuf::from("/movies"),
            status: "missing".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await?;
        let (res_id, res_rev, _, _) = db
            .reserve_canonical_release(
                "catalog",
                Some("ar"),
                Some("https://alpharatio.cc/torrents.php?id=123"),
                "Reservation.Test.2026.1080p",
                None,
                Some("mv-cds07:"),
                false,
                Some("mv-cds07"),
            )
            .await?;
        let binding = TransferBinding {
            id: "job-cds07".into(),
            info_hash: hash.into(),
            catalog_item_id: "mv-cds07".into(),
            node_ids: Vec::new(),
            indexer_id: Some("ar".into()),
            release_title: "Reservation.Test.2026.1080p".into(),
            grab_score: Some(10),
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let (attempt, _) = db
            .reconcile_and_reserve_torrent_attempt(
                Some(&res_id),
                Some(res_rev),
                "catalog",
                TransferBackendKind::Qbittorrent,
                "qbit-1",
                None,
                hash,
                None,
                Some("ar"),
                Some("https://alpharatio.cc/torrents.php?id=123"),
                Some("Reservation.Test.2026.1080p"),
                Some(&binding),
                false,
            )
            .await?;
        let info = TransferInfo {
            info_hash: hash.into(),
            name: "Reservation.Test.2026.1080p".into(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "qbit-1".into(),
            id: "remote-1".into(),
            state: monarr_core::TransferState::Downloading,
            save_path: std::path::PathBuf::from("/downloads"),
            total_bytes: 1000,
            added_at: now,
            tags: vec![attempt.marker()],
            ..Default::default()
        };
        db.accept_torrent_fenced(&attempt.job_id, &info, None)
            .await?;

        // Re-reserving active source_locator_key MUST fail with conflict.
        assert!(db
            .reserve_canonical_release(
                "catalog",
                Some("ar"),
                Some("https://alpharatio.cc/torrents.php?id=123"),
                "Reservation.Test.2026.1080p.Alt",
                None,
                Some("mv-cds07:"),
                false,
                Some("mv-cds07"),
            )
            .await
            .is_err());

        // confirm_torrent_removal must transition reservation out of 'accepted' and set ended_at.
        let reference = attempt.reference()?;
        db.confirm_torrent_removal(&reference).await?;
        let (state, ended_at): (String, Option<String>) = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT state, ended_at FROM release_reservations WHERE attempt_job_id = ?1",
                    [&attempt.job_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(db_err)
            })
            .await?;
        assert_eq!(state, "released");
        assert!(ended_at.is_some());
        Ok(())
    }
}
