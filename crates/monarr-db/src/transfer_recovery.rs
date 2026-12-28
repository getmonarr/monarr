//! Bounded observation of unfinished effects. A lease fences writes. It never
//! authorizes sending a second remote request after an uncertain outcome.
use crate::Database;
use chrono::Utc;
use monarr_core::{MonarrError, Result, TransferFilePriority, TransferInfo};
use ring::digest::{Context as Sha256Context, SHA256};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};

const LEASE_MS: i64 = 90_000;
pub const RECOVERY_BATCH: usize = 32;
const TRANSFER_HOLD_PREFIX: &str = "transfer.hold.v1.";
const MAX_TRANSFER_HOLD_REASON_LEN: usize = 240;
const FINGERPRINT_SAMPLE_BYTES: usize = 4096;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct StoredTransferHold {
    code: String,
    reason: String,
    source_fingerprint: String,
    recorded_at_ms: i64,
    attempts: u32,
}

fn sanitize_hold_code(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.trim().chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "archive_rejected".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn token_looks_sensitive_or_path(token: &str) -> bool {
    let stripped = token.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':' | '.'
        )
    });
    if stripped.is_empty() {
        return false;
    }
    let lower = stripped.to_ascii_lowercase();
    if stripped.starts_with('/')
        || stripped.starts_with('\\')
        || stripped.starts_with("~/")
        || lower.contains("://")
        || (stripped.len() >= 3
            && stripped.as_bytes()[0].is_ascii_alphabetic()
            && stripped.as_bytes()[1] == b':'
            && (stripped.as_bytes()[2] == b'\\' || stripped.as_bytes()[2] == b'/'))
    {
        return true;
    }
    [
        "passkey=",
        "apikey=",
        "api_key=",
        "token=",
        "password=",
        "passwd=",
        "secret=",
        "auth=",
        "authorization=",
        "bearer",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn sanitize_hold_reason_inner(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut parts: Vec<String> = Vec::new();
    let mut last_redacted = false;
    for tok in cleaned.split_whitespace() {
        if token_looks_sensitive_or_path(tok) {
            if !last_redacted {
                parts.push("[redacted]".to_owned());
                last_redacted = true;
            }
        } else {
            parts.push(tok.to_owned());
            last_redacted = false;
        }
    }
    let joined = parts.join(" ");
    let trimmed = joined.trim();
    if trimmed.is_empty() || trimmed == "[redacted]" {
        return "Archive rejected by safety validation.".to_owned();
    }
    if trimmed.len() <= MAX_TRANSFER_HOLD_REASON_LEN {
        return trimmed.to_owned();
    }
    let mut cut = MAX_TRANSFER_HOLD_REASON_LEN.saturating_sub(3);
    while cut > 0 && !trimmed.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}...", trimmed[..cut].trim_end())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn feed_str(ctx: &mut Sha256Context, s: &str) {
    ctx.update(&(s.len() as u64).to_be_bytes());
    ctx.update(s.as_bytes());
}

fn feed_file_sample(ctx: &mut Sha256Context, path: &std::path::Path) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        ctx.update(&[0u8]);
        return;
    };
    if !meta.file_type().is_file() {
        ctx.update(&[2u8]);
        return;
    }
    ctx.update(&[1u8]);
    let len = meta.len();
    ctx.update(&len.to_be_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ctx.update(&meta.dev().to_be_bytes());
        ctx.update(&meta.ino().to_be_bytes());
        ctx.update(&meta.mtime().to_be_bytes());
        ctx.update(&meta.mtime_nsec().to_be_bytes());
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return;
    };
    let head_len = len.min(FINGERPRINT_SAMPLE_BYTES as u64) as usize;
    let mut head = vec![0u8; head_len];
    if f.read_exact(&mut head).is_ok() {
        ctx.update(&(head.len() as u64).to_be_bytes());
        ctx.update(&head);
    }
    if len > FINGERPRINT_SAMPLE_BYTES as u64 {
        let tail_len =
            (len - FINGERPRINT_SAMPLE_BYTES as u64).min(FINGERPRINT_SAMPLE_BYTES as u64) as usize;
        if f.seek(SeekFrom::End(-(tail_len as i64))).is_ok() {
            let mut tail = vec![0u8; tail_len];
            if f.read_exact(&mut tail).is_ok() {
                ctx.update(&(tail.len() as u64).to_be_bytes());
                ctx.update(&tail);
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct RecoveryWork {
    pub id: String,
    pub info_hash: String,
    pub attempt_id: Option<String>,
    pub receipt: bool,
    pub created_at: String,
    pub(crate) revision: i64,
}

impl RecoveryWork {
    fn kind(&self) -> &'static str {
        if self.receipt {
            "receipt"
        } else {
            "import"
        }
    }

    /// Called on the database actor immediately before scoped work runs.
    pub(crate) fn verify_claim(&self, conn: &Connection) -> Result<()> {
        let live: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM transfer_recovery
             WHERE kind=?1 AND id=?2 AND info_hash=?3 AND attempt_id=?4 AND created_at=?5
               AND revision=?6 AND revision>0 AND lease_until_ms>?7)",
                params![
                    self.kind(),
                    self.id,
                    self.info_hash,
                    self.attempt_id.as_deref().unwrap_or(""),
                    self.created_at,
                    self.revision,
                    Utc::now().timestamp_millis()
                ],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if !live {
            return Err(MonarrError::Policy(
                "transfer recovery lease expired or changed".into(),
            ));
        }
        Ok(())
    }
}

// A live row protects its binding from every handle except the exact claim
// that leased it. A handle scoped to another binding or to an earlier revision
// of this one gets no exception.
fn foreign_claim(conn: &Connection, binding_id: &str, own: Option<&RecoveryWork>) -> Result<bool> {
    let own = own.filter(|w| w.id == binding_id && w.revision > 0);
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM transfer_recovery
         WHERE kind IN ('import','receipt') AND id=?1 AND lease_until_ms>?2
           AND NOT (kind IS ?3 AND info_hash IS ?4 AND attempt_id IS ?5
                    AND created_at IS ?6 AND revision IS ?7))",
        params![
            binding_id,
            Utc::now().timestamp_millis(),
            own.map(RecoveryWork::kind),
            own.map(|w| w.info_hash.as_str()),
            own.map(|w| w.attempt_id.as_deref().unwrap_or("")),
            own.map(|w| w.created_at.as_str()),
            own.map(|w| w.revision)
        ],
        |r| r.get(0),
    )
    .map_err(db_error)
}

#[derive(Clone, Copy, Debug)]
pub enum RecoveryOutcome {
    InProgress,
    ClientUnavailable,
    Unconfirmed,
    Blocked,
    Failed,
}

fn db_error(error: rusqlite::Error) -> MonarrError {
    MonarrError::Database(error.to_string())
}

// Both claim paths allocate in the row's write transaction. A lost race,
// missing counter or integer overflow cannot issue a usable claim.
fn next_revision(tx: &Transaction<'_>) -> Result<i64> {
    tx.query_row(
        "UPDATE transfer_claim_clock SET revision=revision+1 WHERE singleton=1 RETURNING revision",
        [],
        |r| r.get(0),
    )
    .map_err(db_error)
}

/// Protect the gap between reserving the catalog target and storing the
/// first native checkpoint. Even an explicit retry respects a live lease.
pub(crate) fn lease_native_producer(tx: &Transaction<'_>, id: &str, hash: &str) -> Result<()> {
    let revision = next_revision(tx)?;
    let expires = Utc::now().timestamp_millis() + LEASE_MS;
    let changed = tx.execute(
        "UPDATE transfer_recovery SET revision=?3,due_ms=?4,lease_until_ms=?4,last_outcome='submitting'
         WHERE kind='import' AND id=?1 AND info_hash=?2 AND attempt_id='' AND revision=0",
        params![id,hash,revision,expires],
    ).map_err(db_error)?;
    if changed != 1 {
        return Err(MonarrError::Policy(
            "Missing native submission reservation".into(),
        ));
    }
    Ok(())
}

/// The first checkpoint and the producer hand-off must commit together.
/// An expired or superseded producer can never finish a later binding.
/// Permit a legacy binding only if no producer or recovery worker ever claimed it.
pub(crate) fn release_native_producer(tx: &Transaction<'_>, id: &str, hash: &str) -> Result<bool> {
    let revision = next_revision(tx)?;
    Ok(tx
        .execute(
            "UPDATE transfer_recovery SET revision=?3,due_ms=0,lease_until_ms=0,last_outcome=NULL
         WHERE kind='import' AND id=?1 AND info_hash=?2 AND attempt_id=''
           AND ((last_outcome='submitting' AND lease_until_ms>?4)
             OR (revision=0 AND last_outcome IS NULL AND lease_until_ms=0))",
            params![id, hash, revision, Utc::now().timestamp_millis()],
        )
        .map_err(db_error)?
        == 1)
}

/// Inventory-dependent rows must not occupy all the slots for imports
/// that already have an authoritative client or a native manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryLane {
    Scoped,
    Inventory,
}

const DUE: &str =
    "SELECT kind,id,info_hash,attempt_id,revision,created_at,due_ms FROM transfer_recovery r
                 WHERE due_ms<=?1 AND lease_until_ms<=?2
                 AND (?4 IS NULL OR kind='receipt' OR attempt_id='' OR NOT EXISTS(
                     SELECT 1 FROM transfer_recovery pending WHERE pending.kind='receipt' AND pending.id=r.attempt_id))
                 AND (?4 IS NULL OR ?4 = (kind='import' AND (attempt_id<>'' OR EXISTS(
                     SELECT 1 FROM usenet_jobs j WHERE j.info_hash=r.info_hash))))
                 ORDER BY due_ms,kind,id LIMIT ?3";

impl Database {
    /// Run inside the publication transaction immediately before its durable
    /// write. `own` is the claim of the handle that opened the transaction.
    pub fn verify_binding_claim(
        conn: &Connection,
        binding_id: &str,
        own: Option<&RecoveryWork>,
    ) -> Result<()> {
        if foreign_claim(conn, binding_id, own)? {
            return Err(MonarrError::Policy(
                "transfer binding is claimed by another worker".into(),
            ));
        }
        Ok(())
    }

    /// True while a different live claim protects the binding. A scoped
    /// handle also fails here once its own claim has ended or changed.
    pub async fn binding_claimed_elsewhere(&self, binding_id: &str) -> Result<bool> {
        let id = binding_id.to_owned();
        let own = self.recovery_claim.clone();
        self.with_conn(move |conn| foreign_claim(conn, &id, own.as_deref()))
            .await
    }

    /// An explicit retry can bypass a delay, but cannot take a live lease.
    pub async fn transfer_work(&self, retry_now: bool) -> Result<Vec<RecoveryWork>> {
        let through = if retry_now {
            i64::MAX
        } else {
            Utc::now().timestamp_millis()
        };
        self.transfer_work_page(None, through)
            .await
            .map(|(page, _)| page)
    }

    /// Use one cutoff throughout a sweep. Deferrals made while handling a
    /// page belong to a future sweep, even if the current one runs slowly.
    pub async fn transfer_work_page(
        &self,
        lane: Option<RecoveryLane>,
        through: i64,
    ) -> Result<(Vec<RecoveryWork>, i64)> {
        self.with_conn(move |conn| {
            let now = Utc::now().timestamp_millis();
            let mut st = conn.prepare_cached(DUE).map_err(db_error)?;
            let mut oldest_due_ms = now;
            let rows = st
                .query_map(
                    params![
                        through,
                        now,
                        RECOVERY_BATCH,
                        lane.map(|l| l == RecoveryLane::Scoped)
                    ],
                    |row| {
                        let due = row.get::<_, i64>(6)?;
                        let due = if due == 0 {
                            chrono::DateTime::parse_from_rfc3339(&row.get::<_, String>(5)?)
                                .map(|d| d.timestamp_millis())
                                .unwrap_or(now)
                        } else {
                            due
                        };
                        oldest_due_ms = oldest_due_ms.min(due);
                        let owner: String = row.get(3)?;
                        Ok(RecoveryWork {
                            id: row.get(1)?,
                            info_hash: row.get(2)?,
                            attempt_id: (!owner.is_empty()).then_some(owner),
                            receipt: row.get::<_, String>(0)? == "receipt",
                            revision: row.get(4)?,
                            created_at: row.get(5)?,
                        })
                    },
                )
                .map_err(db_error)?;
            let page = rows
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(db_error)?;
            Ok((page, now.saturating_sub(oldest_due_ms)))
        })
        .await
    }

    pub async fn claim_transfer_work(
        &self,
        mut work: RecoveryWork,
    ) -> Result<Option<RecoveryWork>> {
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let revision = next_revision(&tx)?;
            let now = Utc::now().timestamp_millis();
            let changed = tx
                .execute(
                    "UPDATE transfer_recovery SET revision=?9,due_ms=?1,lease_until_ms=?1,
                      last_outcome=CASE WHEN last_outcome='submitting' THEN 'checking_submission' ELSE last_outcome END
                 WHERE kind=?2 AND id=?3 AND revision=?4 AND lease_until_ms<=?5 AND info_hash=?6
                    AND attempt_id=?7 AND created_at=?8",
                    params![
                        now + LEASE_MS,
                        work.kind(),
                        work.id,
                        work.revision,
                        now,
                        work.info_hash,
                        work.attempt_id.as_deref().unwrap_or(""),
                        work.created_at,
                        revision
                    ],
                )
                .map_err(db_error)?;
            if changed == 0 {
                tx.rollback().map_err(db_error)?;
                return Ok(None);
            }
            tx.commit().map_err(db_error)?;
            work.revision = revision;
            Ok(Some(work))
        })
        .await
    }

    /// A receipt commits a new import row and consumes the receipt lease.
    /// Follow only the exact fresh target. A concurrent claimant wins.
    pub async fn claim_receipted_import(
        &self,
        receipt: &RecoveryWork,
    ) -> Result<Option<RecoveryWork>> {
        if !receipt.receipt
            || receipt.revision <= 0
            || receipt.attempt_id.as_deref() != Some(receipt.id.as_str())
        {
            return Ok(None);
        }
        let mut work = receipt.clone();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let receipt_revision = work.revision;
            let revision = next_revision(&tx)?;
            let now = Utc::now().timestamp_millis();
            let row = tx
                .query_row(
                    "UPDATE transfer_recovery SET revision=?4,due_ms=?1,lease_until_ms=?1
                 WHERE kind='import' AND id=?2 AND info_hash=?3 AND attempt_id=?2
                   AND revision=?5 AND lease_until_ms=0 RETURNING created_at",
                    params![
                        now + LEASE_MS,
                        work.id,
                        work.info_hash,
                        revision,
                        receipt_revision
                    ],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(db_error)?;
            let Some(created) = row else {
                tx.rollback().map_err(db_error)?;
                return Ok(None);
            };
            tx.commit().map_err(db_error)?;
            work.receipt = false;
            work.created_at = created;
            work.revision = revision;
            Ok(Some(work))
        })
        .await
    }

    pub async fn renew_transfer_work(&self, work: &RecoveryWork) -> Result<bool> {
        let work = work.clone();
        self.with_conn(move |conn| {
            let now = Utc::now().timestamp_millis();
            let n = conn
                .execute(
                    "UPDATE transfer_recovery SET due_ms=?1,lease_until_ms=?1
                 WHERE kind=?2 AND id=?3 AND revision=?4 AND lease_until_ms>?5
                   AND info_hash=?6 AND attempt_id=?7 AND created_at=?8",
                    params![
                        now + LEASE_MS,
                        work.kind(),
                        work.id,
                        work.revision,
                        now,
                        work.info_hash,
                        work.attempt_id.as_deref().unwrap_or(""),
                        work.created_at
                    ],
                )
                .map_err(db_error)?;
            Ok(n == 1)
        })
        .await
    }

    /// The state transition removes completed work transactionally. Remaining
    /// work gets a bounded retry time, with no stored client error strings.
    pub async fn defer_transfer_work(
        &self,
        work: &RecoveryWork,
        outcome: RecoveryOutcome,
    ) -> Result<bool> {
        let work = work.clone();
        self.with_conn(move |conn|{
            let now=Utc::now().timestamp_millis();
            let (label,delay)=match outcome{
                RecoveryOutcome::InProgress=>("waiting",30_000),
                RecoveryOutcome::ClientUnavailable=>("offline",10_000),
                RecoveryOutcome::Unconfirmed=>("check_submission",30_000),
                RecoveryOutcome::Blocked=>("check_files",15_000),
                RecoveryOutcome::Failed=>("check_ownership",60_000)
            };
            let changed=conn.execute(
                "UPDATE transfer_recovery SET lease_until_ms=0,last_outcome=?1,
                   due_ms=?2+CASE WHEN ?1='waiting' THEN ?3 ELSE min(900000,?3 << min(failures,6)) END,
                   failures=CASE WHEN ?1='waiting' THEN 0 ELSE min(failures+1,30) END
                   WHERE kind=?4 AND id=?5 AND revision=?6 AND lease_until_ms>?2
                     AND info_hash=?7 AND attempt_id=?8 AND created_at=?9",
                 params![label,now,delay,work.kind(),work.id,work.revision,work.info_hash,
                    work.attempt_id.as_deref().unwrap_or(""),work.created_at]).map_err(db_error)?;
            Ok(changed==1)
        }).await
    }

    /// Canonical `kv_settings` key storing a durable operator-visible hold for `binding_id`.
    pub fn transfer_hold_key(binding_id: &str) -> String {
        format!("{TRANSFER_HOLD_PREFIX}{}", binding_id.trim())
    }

    /// Sanitize an operator-facing transfer hold reason so local staging paths, URLs, and
    /// credentials/passkeys are never persisted into `kv_settings` or API responses.
    pub fn sanitize_transfer_hold_reason(raw: &str) -> String {
        sanitize_hold_reason_inner(raw)
    }

    /// Deterministic SHA-256 fingerprint of a completed torrent archive's source manifest
    /// and bounded on-disk volume samples (O(1) head+tail per volume).
    pub fn compute_archive_source_fingerprint(info: &TransferInfo) -> String {
        let mut ctx = Sha256Context::new(&SHA256);
        ctx.update(b"monarr.transfer_archive_source_fp.v1");
        feed_str(&mut ctx, &info.info_hash.trim().to_ascii_lowercase());
        feed_str(&mut ctx, &info.instance_id.trim().to_ascii_lowercase());
        feed_str(&mut ctx, &info.save_path.to_string_lossy());
        let mut files: Vec<_> = info
            .files
            .iter()
            .filter(|f| f.priority != TransferFilePriority::DoNotDownload)
            .collect();
        files.sort_by(|a, b| a.index.cmp(&b.index).then_with(|| a.path.cmp(&b.path)));
        ctx.update(&(files.len() as u64).to_be_bytes());
        for f in files {
            ctx.update(&(f.index as u64).to_be_bytes());
            feed_str(&mut ctx, &f.path.to_string_lossy());
            ctx.update(&f.size_bytes.to_be_bytes());
            ctx.update(&f.verified_bytes.to_be_bytes());
            ctx.update(&[f.priority.as_u8()]);
            feed_file_sample(&mut ctx, &f.path);
        }
        hex_lower(ctx.finish().as_ref())
    }

    /// Persist (or bump attempts on) a redacted durable hold record in `kv_settings` under
    /// `transfer.hold.v1.<binding_id>`. No schema migration beyond `0067` is required.
    pub async fn record_transfer_hold(
        &self,
        binding_id: &str,
        code: &str,
        reason: &str,
        source_fingerprint: &str,
    ) -> Result<serde_json::Value> {
        let binding_id = binding_id.trim().to_owned();
        if binding_id.is_empty() {
            return Err(MonarrError::Parse(
                "transfer hold requires binding_id".into(),
            ));
        }
        let key = Self::transfer_hold_key(&binding_id);
        let code = sanitize_hold_code(code);
        let reason = Self::sanitize_transfer_hold_reason(reason);
        let fp = source_fingerprint.trim().to_ascii_lowercase();
        let now = Utc::now();
        let now_ms = now.timestamp_millis();
        let now_s = now.to_rfc3339();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let existing: Option<StoredTransferHold> = tx
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![&key],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(db_error)?
                .and_then(|raw| serde_json::from_str(&raw).ok());
            let attempts = match existing {
                Some(prev) if prev.source_fingerprint == fp => {
                    prev.attempts.saturating_add(1).max(1)
                }
                _ => 1,
            };
            let stored = StoredTransferHold {
                code,
                reason,
                source_fingerprint: fp,
                recorded_at_ms: now_ms,
                attempts,
            };
            let val =
                serde_json::to_value(&stored).map_err(|e| MonarrError::Database(e.to_string()))?;
            let raw =
                serde_json::to_string(&val).map_err(|e| MonarrError::Database(e.to_string()))?;
            tx.execute(
                "INSERT INTO kv_settings (key, value_json, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET
                   value_json = excluded.value_json,
                   updated_at = excluded.updated_at",
                params![&key, raw, now_s],
            )
            .map_err(db_error)?;
            tx.commit().map_err(db_error)?;
            Ok(val)
        })
        .await
    }

    /// Read the durable hold record for `binding_id`, if present.
    pub async fn get_transfer_hold(&self, binding_id: &str) -> Result<Option<serde_json::Value>> {
        let trimmed = binding_id.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let key = Self::transfer_hold_key(trimmed);
        self.with_conn(move |conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_error)?;
            Ok(raw.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()))
        })
        .await
    }

    /// List all active durable transfer hold records keyed by `binding_id`.
    pub async fn list_transfer_holds(&self) -> Result<HashMap<String, serde_json::Value>> {
        let like_pattern = format!("{TRANSFER_HOLD_PREFIX}%");
        self.with_conn(move |conn| {
            let mut stmt = conn
                .prepare_cached("SELECT key, value_json FROM kv_settings WHERE key LIKE ?1")
                .map_err(db_error)?;
            let rows = stmt
                .query_map(params![like_pattern], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(db_error)?;
            let mut out = HashMap::new();
            for row in rows {
                let (key, raw) = row.map_err(db_error)?;
                if let Some(binding_id) = key.strip_prefix(TRANSFER_HOLD_PREFIX) {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                        out.insert(binding_id.to_owned(), val);
                    }
                }
            }
            Ok(out)
        })
        .await
    }

    /// Explicitly clear any durable hold record for `binding_id` (e.g., on operator retry,
    /// removal, blocklist, or successful import).
    pub async fn clear_transfer_hold(&self, binding_id: &str) -> Result<bool> {
        let trimmed = binding_id.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let key = Self::transfer_hold_key(trimmed);
        self.with_conn(move |conn| {
            let deleted = conn
                .execute("DELETE FROM kv_settings WHERE key = ?1", params![key])
                .map_err(db_error)?;
            Ok(deleted > 0)
        })
        .await
    }

    /// Automatically clear a durable hold ONLY if `source_fingerprint` has changed.
    pub async fn clear_transfer_hold_if_fingerprint_changed(
        &self,
        binding_id: &str,
        current_fingerprint: &str,
    ) -> Result<bool> {
        let trimmed = binding_id.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let key = Self::transfer_hold_key(trimmed);
        let fp = current_fingerprint.trim().to_ascii_lowercase();
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let existing: Option<StoredTransferHold> = tx
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = ?1",
                    params![&key],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(db_error)?
                .and_then(|raw| serde_json::from_str(&raw).ok());
            let changed = match existing {
                Some(prev) if prev.source_fingerprint != fp => {
                    tx.execute("DELETE FROM kv_settings WHERE key = ?1", params![&key])
                        .map_err(db_error)?
                        > 0
                }
                _ => false,
            };
            tx.commit().map_err(db_error)?;
            Ok(changed)
        })
        .await
    }

    /// Record a definitive `Blocked` (`last_outcome = 'check_files'`, `failures >= 1`)
    /// transition on an unleased `transfer_recovery` import row during live completion
    /// processing. When a recovery lease is active (`self.recovery_claim.is_some()` or
    /// `lease_until_ms > now`), this is a no-op so `defer_transfer_work` owns the update.
    pub async fn record_transfer_recovery_blocked(
        &self,
        binding_id: &str,
        info_hash: &str,
    ) -> Result<bool> {
        if self.recovery_claim.is_some() {
            return Ok(false);
        }
        let binding_id = binding_id.trim().to_owned();
        let info_hash = info_hash.trim().to_ascii_lowercase();
        if binding_id.is_empty() || info_hash.is_empty() {
            return Ok(false);
        }
        self.with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let now = Utc::now().timestamp_millis();
            let exists_unleased: bool = tx
                .query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM transfer_recovery
                         WHERE kind = 'import'
                           AND id = ?1
                           AND lower(info_hash) = ?2
                           AND lease_until_ms <= ?3
                     )",
                    params![&binding_id, &info_hash, now],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            if !exists_unleased {
                tx.commit().map_err(db_error)?;
                return Ok(false);
            }
            let rev = next_revision(&tx)?;
            let changed = tx
                .execute(
                    "UPDATE transfer_recovery
                     SET revision = ?1,
                         lease_until_ms = 0,
                         last_outcome = 'check_files',
                         due_ms = ?2 + min(900000, 15000 << min(failures, 6)),
                         failures = min(failures + 1, 30)
                     WHERE kind = 'import'
                       AND id = ?3
                       AND lower(info_hash) = ?4
                       AND lease_until_ms <= ?2",
                    params![rev, now, &binding_id, &info_hash],
                )
                .map_err(db_error)?;
            tx.commit().map_err(db_error)?;
            Ok(changed == 1)
        })
        .await
    }

    /// Enforce both a caller's own active recovery claim and absence of any foreign
    /// live lease on `binding_id` inside a commit transaction.
    pub fn verify_claim_and_fence(
        conn: &Connection,
        binding_id: &str,
        own: Option<&RecoveryWork>,
    ) -> Result<()> {
        if let Some(work) = own {
            work.verify_claim(conn)?;
        }
        Self::verify_binding_claim(conn, binding_id, own)
    }

    /// Discover unleased due receipt/import recovery work directly from SQLite so
    /// accepted recovery items remain discoverable across broadcast lag or restart.
    pub async fn reconcile_stalled_receipt_work(&self) -> Result<Vec<RecoveryWork>> {
        self.with_conn(|conn| {
            let now = Utc::now().timestamp_millis();
            let mut stmt = conn
                .prepare(
                    "SELECT kind, id, info_hash, attempt_id, revision, created_at
                     FROM transfer_recovery
                     WHERE lease_until_ms <= ?1
                       AND due_ms <= ?1
                     ORDER BY due_ms ASC, kind ASC, id ASC
                     LIMIT ?2",
                )
                .map_err(db_error)?;
            let rows = stmt
                .query_map(params![now, RECOVERY_BATCH as i64], |row| {
                    let kind: String = row.get(0)?;
                    let attempt: String = row.get(3)?;
                    Ok(RecoveryWork {
                        id: row.get(1)?,
                        info_hash: row.get(2)?,
                        attempt_id: (!attempt.is_empty()).then_some(attempt),
                        receipt: kind == "receipt",
                        created_at: row.get(5)?,
                        revision: row.get(4)?,
                    })
                })
                .map_err(db_error)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_error)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recovery_work_hold_reactivation_and_restart_never_reissue_a_lease() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("claims.db");
        {
            let mut conn = Connection::open(&path).map_err(db_error)?;
            Database::run_migrations_up_to(&mut conn, 50)?;
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('a','movie','Example','/tmp','now','now');
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at)
                 VALUES('prior','old','a','Old','reserved','now');
                 UPDATE transfer_recovery SET revision=41 WHERE id='prior';
                 CREATE TRIGGER fail_migration BEFORE INSERT ON schema_migrations
                 WHEN NEW.version=51 BEGIN SELECT RAISE(ABORT,'injected'); END;"
            ).map_err(db_error)?;
            let err = Database::run_migrations_up_to(&mut conn, 51).unwrap_err();
            assert!(err.to_string().contains("injected"));
            assert!(!crate::schema::migration_applied(&conn, 51)?);
            let leftovers: usize = conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name='transfer_claim_clock'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            assert_eq!(leftovers, 0);
            conn.execute_batch("DROP TRIGGER fail_migration")
                .map_err(db_error)?;
        }

        let db = Database::open(&path)?;
        let prior = db.transfer_work(false).await?.remove(0);
        let leased = db.claim_transfer_work(prior.clone()).await?.unwrap();
        assert_eq!(leased.revision, 42);
        assert!(db.claim_transfer_work(prior).await?.is_none());
        db.for_recovery(&leased)
            .with_conn(|conn| {
                conn.execute_batch("UPDATE transfer_bindings SET state='imported' WHERE id='prior'")
                    .map_err(db_error)
            })
            .await?;

        let now = Utc::now();
        let target = monarr_core::TransferBinding {
            id: "job".into(),
            info_hash: "abcd".repeat(10),
            catalog_item_id: "a".into(),
            node_ids: vec![],
            indexer_id: Some("local".into()),
            release_title: "Example".into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: monarr_core::TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        };
        let driver = monarr_core::TransferBackendKind::Qbittorrent;
        let attempt = db.reserve_torrent(driver, "q", None, &target).await?;
        let observed = monarr_core::TransferInfo {
            id: "remote".into(),
            backend: driver,
            info_hash: target.info_hash.clone(),
            instance_id: "q".into(),
            tags: vec![attempt.marker()],
            ..Default::default()
        };
        let receipt = db
            .claim_transfer_work(db.transfer_work(false).await?.remove(0))
            .await?
            .unwrap();
        assert!(receipt.receipt);
        assert_eq!(receipt.revision, 43);
        db.for_recovery(&receipt)
            .accept_torrent(&receipt.id, &observed)
            .await?;
        let original = db.claim_receipted_import(&receipt).await?.unwrap();
        assert!(!original.receipt);
        assert_eq!(original.revision, 44);
        assert!(db.claim_receipted_import(&receipt).await?.is_none());
        db.for_recovery(&original).with_conn(|_| Ok(())).await?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "UPDATE transfer_bindings SET state='held' WHERE id='job';
             UPDATE transfer_bindings SET state='ready_to_import' WHERE id='job';
             CREATE TRIGGER fail_claim BEFORE UPDATE OF revision ON transfer_recovery
             BEGIN SELECT RAISE(ABORT,'failed claim'); END;",
            )
            .map_err(db_error)
        })
        .await?;
        assert!(db.claim_receipted_import(&receipt).await?.is_none());
        let fresh = db.transfer_work(false).await?.remove(0);
        assert_eq!(fresh.revision, 0);
        assert!(db
            .claim_transfer_work(fresh)
            .await
            .unwrap_err()
            .to_string()
            .contains("failed claim"));
        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER fail_claim")
                .map_err(db_error)
        })
        .await?;
        drop(db);

        let db = Database::open(&path)?;
        let current = db
            .claim_transfer_work(db.transfer_work(false).await?.remove(0))
            .await?
            .unwrap();
        assert_eq!(current.revision, 45);
        assert_eq!(current.id, original.id);
        assert_eq!(current.attempt_id, original.attempt_id);
        assert_eq!(current.created_at, original.created_at);
        assert!(!db.renew_transfer_work(&original).await?);
        assert!(
            !db.defer_transfer_work(&original, RecoveryOutcome::Failed)
                .await?
        );
        let stale = db.for_recovery(&original);
        assert!(matches!(
            stale
                .with_conn(|conn| conn
                    .execute_batch("UPDATE transfer_bindings SET state='imported'")
                    .map_err(db_error))
                .await,
            Err(MonarrError::Policy(_))
        ));
        let mut altered = current.clone();
        altered.attempt_id = None;
        assert!(matches!(
            db.for_recovery(&altered).with_conn(|_| Ok(())).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(db.renew_transfer_work(&current).await?);
        db.for_recovery(&current)
            .with_conn(|conn| {
                let state: String = conn
                    .query_row(
                        "SELECT state FROM transfer_bindings WHERE id='job'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(db_error)?;
                assert_eq!(state, "ready_to_import");
                conn.execute_batch("UPDATE transfer_bindings SET state='imported' WHERE id='job'")
                    .map_err(db_error)
            })
            .await?;
        assert!(matches!(
            db.for_recovery(&current).with_conn(|_| Ok(())).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(db.transfer_work(true).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn binding_claim_fences_ordinary_sibling_and_stale_handles_until_release() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fence.db");
        let db = Database::open(&path)?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('a','movie','m','/tmp','now','now');
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at)
                 VALUES('one','aaaa','a','m','now','now'),('two','bbbb','a','m','now','now');",
            )
            .map_err(db_error)
        })
        .await?;
        let work = db.transfer_work(false).await?;
        let pick = |id: &str| work.iter().find(|w| w.id == id).cloned().unwrap();
        assert!(!db.binding_claimed_elsewhere("one").await?);
        let lease = db.claim_transfer_work(pick("one")).await?.unwrap();
        let sibling = db.claim_transfer_work(pick("two")).await?.unwrap();
        drop(db);

        // The lease survives a reopen. Only its exact holder may publish.
        let db = Database::open(&path)?;
        assert!(db.binding_claimed_elsewhere("one").await?);
        assert!(
            db.for_recovery(&sibling)
                .binding_claimed_elsewhere("one")
                .await?
        );
        assert!(
            !db.for_recovery(&lease)
                .binding_claimed_elsewhere("one")
                .await?
        );
        assert!(matches!(
            db.check_publication_claim(Some("one")).await,
            Err(MonarrError::Policy(_))
        ));
        db.for_recovery(&lease)
            .check_publication_claim(Some("one"))
            .await?;
        let (own, other) = (lease.clone(), sibling.clone());
        db.with_conn(move |conn| {
            let tx = conn.transaction().map_err(db_error)?;
            let mut stale = own.clone();
            stale.revision -= 1;
            for claim in [None, Some(&other), Some(&stale)] {
                assert!(matches!(
                    Database::verify_binding_claim(&tx, "one", claim),
                    Err(MonarrError::Policy(_))
                ));
            }
            Database::verify_binding_claim(&tx, "one", Some(&own))?;
            Database::verify_binding_claim(&tx, "two", Some(&other))?;
            Ok(())
        })
        .await?;

        // Release returns the binding to ordinary handles. A hold and
        // reactivation cannot restore the released worker's authority.
        assert!(
            db.defer_transfer_work(&lease, RecoveryOutcome::InProgress)
                .await?
        );
        assert!(!db.binding_claimed_elsewhere("one").await?);
        db.check_publication_claim(Some("one")).await?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "UPDATE transfer_bindings SET state='held' WHERE id='one';
                 UPDATE transfer_bindings SET state='ready_to_import' WHERE id='one';",
            )
            .map_err(db_error)
        })
        .await?;
        assert!(!db.binding_claimed_elsewhere("one").await?);
        assert!(matches!(
            db.for_recovery(&lease)
                .binding_claimed_elsewhere("one")
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(db.binding_claimed_elsewhere("two").await?);
        Ok(())
    }

    #[tokio::test]
    async fn recovery_work_is_bounded_fair_and_revision_fenced_after_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("recovery.db");
        let db = Database::open(&path)?;
        db.with_conn(|conn|{
        conn.execute_batch("INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at) VALUES('a','movie','m','/tmp','now','now');
        WITH RECURSIVE n(v) AS(VALUES(1) UNION ALL SELECT v+1 FROM n WHERE v<5000)
          INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at)
          SELECT printf('%05d',v),printf('%040x',v),'a','m','now','now' FROM n;").map_err(db_error)?;
        let mut st=conn.prepare(&format!("EXPLAIN QUERY PLAN {DUE}")).map_err(db_error)?;
        let plan=st.query_map(params![1,1,32,true],|r|r.get::<_,String>(3)).map_err(db_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db_error)?;
        assert!(plan.iter().any(|v|v.contains("transfer_recovery_due")) && !plan.iter().any(|v|v.contains("TEMP B-TREE")),"{plan:?}");
        Ok(())
    }).await?;
        let batch = db.transfer_work(false).await?;
        assert_eq!(batch.len(), RECOVERY_BATCH);
        let (a, b) = tokio::join!(
            db.claim_transfer_work(batch[0].clone()),
            db.claim_transfer_work(batch[0].clone())
        );
        let (a, b) = (a?, b?);
        assert_ne!(a.is_some(), b.is_some());
        let original = a.or(b).unwrap();
        assert!(db.renew_transfer_work(&original).await?);
        drop(db);
        let db = Database::open(&path)?;
        assert!(db.claim_transfer_work(original.clone()).await?.is_none());
        assert_eq!(db.transfer_work(true).await?[0].id, batch[1].id);
        db.with_conn(|conn|conn.execute_batch("UPDATE transfer_recovery SET lease_until_ms=0,due_ms=0,failures=28 WHERE id='00001';").map_err(db_error)).await?;
        let next = db
            .claim_transfer_work(db.transfer_work(false).await?[0].clone())
            .await?
            .unwrap();
        assert!(!db.renew_transfer_work(&original).await?);
        assert!(
            !db.defer_transfer_work(&original, RecoveryOutcome::Failed)
                .await?
        );
        assert!(
            db.defer_transfer_work(&next, RecoveryOutcome::Blocked)
                .await?
        );
        assert_eq!(db.transfer_work(false).await?[0].id, batch[1].id);
        db.with_conn(|conn|{
        let due=conn.query_row("SELECT due_ms FROM transfer_recovery WHERE id='00001'",[],|r|r.get::<_,i64>(0)).map_err(db_error)?;
        assert!((890_000..=900_000).contains(&(due-Utc::now().timestamp_millis())));
        conn.execute_batch("UPDATE transfer_bindings SET state='imported' WHERE id='00001';UPDATE transfer_bindings SET blocklisted=1 WHERE id='00002'").map_err(db_error)?;
        assert_eq!(conn.query_row("SELECT count(*) FROM transfer_recovery",[],|r|r.get::<_,i64>(0)).map_err(db_error)?,4998);
        Ok(())
    }).await?;
        Ok(())
    }

    #[tokio::test]
    async fn transfer_hold_persists_sanitizes_increments_and_clears_on_fingerprint_change(
    ) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("holds.db");
        let zip_path = dir.path().join("hostile.zip");
        std::fs::write(&zip_path, b"PK\x03\x04hostile-payload-v1")?;

        let sanitized = Database::sanitize_transfer_hold_reason(
            "Archive rejected:\n/tmp/secret/staging/hostile.zip C:\\Users\\admin\\evil.rar https://tracker.example/dl?passkey=supersecret123 apikey=abc123\tpath traversal",
        );
        assert!(!sanitized.contains("/tmp/secret"));
        assert!(!sanitized.contains("C:\\Users"));
        assert!(!sanitized.contains("tracker.example"));
        assert!(!sanitized.contains("supersecret123"));
        assert!(!sanitized.contains("abc123"));
        assert!(!sanitized.contains('\n'));
        assert!(sanitized.contains("path traversal"));

        let long_raw = format!("Archive rejected: {}", "x".repeat(400));
        let truncated = Database::sanitize_transfer_hold_reason(&long_raw);
        assert!(truncated.len() <= MAX_TRANSFER_HOLD_REASON_LEN);
        assert!(truncated.ends_with("..."));

        let mut info = TransferInfo {
            info_hash: "aa".repeat(20),
            instance_id: "qbit-main".into(),
            save_path: dir.path().to_path_buf(),
            files: vec![monarr_core::TransferFile {
                index: 0,
                path: zip_path.clone(),
                size_bytes: std::fs::metadata(&zip_path)?.len(),
                verified_bytes: std::fs::metadata(&zip_path)?.len(),
                progress: 1.0,
                priority: TransferFilePriority::Normal,
            }],
            ..Default::default()
        };
        let fp1 = Database::compute_archive_source_fingerprint(&info);
        assert_eq!(fp1.len(), 64);
        assert!(fp1.bytes().all(|b| b.is_ascii_hexdigit()));

        let db = Database::open(&db_path)?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('show-1','tv','Hostile Show','/tmp','now','now');
                 INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,state,created_at,updated_at)
                 VALUES('bind-hostile','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','show-1','Hostile.S01E01','ready_to_import','now','now');",
            )
            .map_err(db_error)
        })
        .await?;

        let first = db
            .record_transfer_hold(
                "bind-hostile",
                "archive_hostile_traversal",
                "Hostile entry in /tmp/staging/hostile.zip?passkey=leak",
                &fp1,
            )
            .await?;
        assert_eq!(first["code"], "archive_hostile_traversal");
        assert_eq!(first["attempts"], 1);
        assert_eq!(first["source_fingerprint"], fp1);
        assert!(first["recorded_at_ms"].as_i64().unwrap_or(0) > 0);
        let reason_str = first["reason"].as_str().unwrap();
        assert!(!reason_str.contains("/tmp/staging"));
        assert!(!reason_str.contains("passkey="));

        assert!(
            db.record_transfer_recovery_blocked("bind-hostile", &"aa".repeat(20))
                .await?
        );
        let (outcome, failures, rev, lease_until): (Option<String>, i64, i64, i64) = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT last_outcome, failures, revision, lease_until_ms
                     FROM transfer_recovery WHERE kind='import' AND id='bind-hostile'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .map_err(db_error)
            })
            .await?;
        assert_eq!(outcome.as_deref(), Some("check_files"));
        assert_eq!(failures, 1);
        assert!(rev >= 1);
        assert_eq!(lease_until, 0);

        // Same fingerprint increments attempts instead of resetting.
        let second = db
            .record_transfer_hold(
                "bind-hostile",
                "archive_hostile_traversal",
                "Hostile entry in /tmp/staging/hostile.zip?passkey=leak",
                &fp1,
            )
            .await?;
        assert_eq!(second["attempts"], 2);
        drop(db);

        // Reopen database and confirm hold + blocked transfer_recovery state survive restart.
        let db = Database::open(&db_path)?;
        let reloaded = db
            .get_transfer_hold("bind-hostile")
            .await?
            .expect("durable hold must survive restart");
        assert_eq!(reloaded["code"], "archive_hostile_traversal");
        assert_eq!(reloaded["attempts"], 2);
        assert_eq!(reloaded["source_fingerprint"], fp1);
        let all_holds = db.list_transfer_holds().await?;
        assert!(all_holds.contains_key("bind-hostile"));

        // Leased recovery handle must NOT let record_transfer_recovery_blocked clobber the lease.
        let work = db.transfer_work(true).await?.remove(0);
        let leased = db.claim_transfer_work(work).await?.unwrap();
        assert!(
            !db.for_recovery(&leased)
                .record_transfer_recovery_blocked("bind-hostile", &"aa".repeat(20))
                .await?
        );
        assert!(
            db.defer_transfer_work(&leased, RecoveryOutcome::Blocked)
                .await?
        );
        let (outcome2, failures2): (Option<String>, i64) = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT last_outcome, failures FROM transfer_recovery
                     WHERE kind='import' AND id='bind-hostile'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(db_error)
            })
            .await?;
        assert_eq!(outcome2.as_deref(), Some("check_files"));
        assert_eq!(failures2, 2);

        // Unchanged fingerprint keeps the hold intact.
        assert!(
            !db.clear_transfer_hold_if_fingerprint_changed("bind-hostile", &fp1)
                .await?
        );
        assert!(db.get_transfer_hold("bind-hostile").await?.is_some());

        // Modifying source archive bytes changes fingerprint and clears the hold automatically.
        std::fs::write(&zip_path, b"PK\x03\x04clean-replacement-v2-bytes")?;
        let new_len = std::fs::metadata(&zip_path)?.len();
        info.files[0].size_bytes = new_len;
        info.files[0].verified_bytes = new_len;
        let fp2 = Database::compute_archive_source_fingerprint(&info);
        assert_ne!(fp1, fp2);
        assert!(
            db.clear_transfer_hold_if_fingerprint_changed("bind-hostile", &fp2)
                .await?
        );
        assert!(db.get_transfer_hold("bind-hostile").await?.is_none());

        // Explicit clear and blocklist cleanup also remove holds.
        let _ = db
            .record_transfer_hold("bind-hostile", "archive_rejected", "Retry hold", &fp2)
            .await?;
        assert!(db.clear_transfer_hold("bind-hostile").await?);
        assert!(db.get_transfer_hold("bind-hostile").await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn verify_claim_and_fence_rejects_expired_lease_and_discovers_stalled_work() -> Result<()>
    {
        let db = Database::open_in_memory()?;
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO transfer_recovery(kind, id, info_hash, attempt_id, revision, due_ms, lease_until_ms, created_at)
                 VALUES('receipt', 'bind-exp', '00112233445566778899aabbccddeeff00112233', 'att-1', 1, 0, 0, '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;

        let stalled = db.reconcile_stalled_receipt_work().await?;
        assert_eq!(stalled.len(), 1);
        let work = stalled.into_iter().next().unwrap();
        let claimed = db.claim_transfer_work(work).await?.unwrap();
        db.with_conn({
            let c = claimed.clone();
            move |conn| Database::verify_claim_and_fence(conn, "bind-exp", Some(&c))
        })
        .await?;

        // Simulate lease expiration on DB row -> verify_claim_and_fence fails closed.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE transfer_recovery SET lease_until_ms = 1 WHERE id = 'bind-exp'",
                [],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await?;
        let err = db
            .with_conn(move |conn| {
                Database::verify_claim_and_fence(conn, "bind-exp", Some(&claimed))
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        Ok(())
    }
}
