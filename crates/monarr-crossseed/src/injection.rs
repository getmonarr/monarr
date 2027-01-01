//! A link tree may already be in use after a lost client reply. Only a
//! definitive refusal permits rollback, and only of links we still own.
use super::*;
use monarr_core::traits::TransferSubmissionError;
use monarr_core::{
    redact_audit_detail, redact_embedded_urls, DeletePolicy, TransferAction, TransferBackendKind,
    TransferFilePriority, TransferInfo, TransferState, DEFAULT_MAX_TORRENT_BYTES,
};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_storage::FileIdentity;
use std::io::{Read, Write};
use std::path::Path;

fn hold(why: &str) -> MonarrError {
    MonarrError::Policy(format!("cross-seed held: {why}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecheckPollPolicy {
    pub poll_interval: Duration,
    /// Maximum wait for the client to enter active piece verification (`TransferState::Checking`)
    /// after a single `Recheck` command before holding the receipt in `rechecking`.
    pub max_wait_before_checking: Duration,
    /// Maximum wait while active piece verification (`checking_seen`) is progressing before
    /// retaining the receipt in `checking_seen` for later durable reconciliation.
    pub max_wait_while_checking: Duration,
}

impl Default for RecheckPollPolicy {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(50),
            max_wait_before_checking: Duration::from_secs(15),
            max_wait_while_checking: Duration::from_secs(300),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossSeedSourceOwner {
    pub info_hash: String,
    pub instance_id: String,
    pub driver: TransferBackendKind,
    pub remote_id: String,
    pub added_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CrossSeedReceipt {
    pub stage: String,
    pub instance_id: String,
    pub driver: TransferBackendKind,
    pub hash: String,
    #[serde(default)]
    pub info_hash_v2: Option<String>,
    pub marker: String,
    pub root: PathBuf,
    #[serde(default)]
    pub remote_root: Option<PathBuf>,
    pub sources: Vec<Option<PathBuf>>,
    #[serde(default)]
    pub created_links: Vec<PathBuf>,
    #[serde(default)]
    pub preexisting_links: Vec<PathBuf>,
    #[serde(default)]
    pub partial: bool,
    #[serde(default)]
    pub resume_requested: bool,
    #[serde(default)]
    pub link_type: CrossSeedLinkType,
    #[serde(default)]
    pub remote_id: Option<String>,
    #[serde(default)]
    pub target_added_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub link_proof: Option<Vec<Option<FileIdentity>>>,
    #[serde(default)]
    pub recheck_started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub poll_attempts: u32,
    #[serde(default)]
    pub torrent_sha256: Option<String>,
    #[serde(default)]
    pub staged_torrent_path: Option<PathBuf>,
    #[serde(default)]
    pub is_private: bool,
    #[serde(default)]
    pub tracker_domain: String,
    #[serde(default)]
    pub source_owner: Option<CrossSeedSourceOwner>,
    #[serde(default)]
    pub source_info_hash: Option<String>,
    #[serde(default)]
    pub source_category: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub hold_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct InjectionOutcome {
    pub stage: String,
    pub link_root: PathBuf,
    pub sources: Vec<Option<PathBuf>>,
    pub link_type: CrossSeedLinkType,
    pub partial: bool,
    pub resumed: bool,
    pub source_info_hash: Option<String>,
}

fn receipt_key(hash: &str) -> String {
    format!("bt.crossseed.v1.{}", hash.trim().to_ascii_lowercase())
}

impl CrossSeedReceipt {
    async fn reserve_fresh(db: &Database, receipt: &Self) -> Result<()> {
        let key = receipt_key(&receipt.hash);
        let hash = receipt.hash.trim().to_ascii_lowercase();
        let encoded =
            serde_json::to_string(receipt).map_err(|_| hold("invalid cross-seed receipt"))?;
        db.with_conn(move |conn| {
            let count = conn
                .execute(
                    "INSERT INTO kv_settings(key,value_json,updated_at)
                SELECT ?1,?2,?3
                WHERE NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash=?4)
                  AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?4 COLLATE NOCASE)
                  AND NOT EXISTS(SELECT 1 FROM usenet_jobs WHERE info_hash=?4 COLLATE NOCASE)
                  AND NOT EXISTS(SELECT 1 FROM transfer_resolution_holds
                    WHERE source='snapshot' AND row_key=?4 COLLATE NOCASE)
                  AND NOT EXISTS(SELECT 1 FROM torrent_attempts_v41 v JOIN transfer_resolution_holds h
                    ON h.source='attempt' AND h.row_key=v.job_id WHERE v.info_hash=?4 COLLATE NOCASE)
                  AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key='bt.handoff.v1.' || ?4)
                ON CONFLICT(key) DO NOTHING",
                    params![key, encoded, Utc::now().to_rfc3339(), hash],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if count != 1 {
                return Err(hold("existing submission or transfer ownership"));
            }
            Ok(())
        })
        .await
    }

    async fn load(db: &Database, hash: &str) -> Result<Option<Self>> {
        let key = receipt_key(hash);
        let raw = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT value_json FROM kv_settings WHERE key=?1",
                    params![key],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        match raw {
            Some(json) => serde_json::from_str(&json)
                .map(Some)
                .map_err(|_| hold("invalid cross-seed receipt")),
            None => Ok(None),
        }
    }

    async fn check_no_conflicting_ownership(db: &Database, hash: &str) -> Result<()> {
        let hash_low = hash.trim().to_ascii_lowercase();
        let conflict: bool = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash=?1)
                       OR EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?1 COLLATE NOCASE)
                       OR EXISTS(SELECT 1 FROM usenet_jobs WHERE info_hash=?1 COLLATE NOCASE)
                       OR EXISTS(SELECT 1 FROM transfer_resolution_holds
                           WHERE source='snapshot' AND row_key=?1 COLLATE NOCASE)
                       OR EXISTS(SELECT 1 FROM torrent_attempts_v41 v JOIN transfer_resolution_holds h
                           ON h.source='attempt' AND h.row_key=v.job_id WHERE v.info_hash=?1 COLLATE NOCASE)
                       OR EXISTS(SELECT 1 FROM kv_settings WHERE key='bt.handoff.v1.' || ?1)",
                    params![hash_low],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        if conflict {
            return Err(hold("existing submission or transfer ownership"));
        }
        Ok(())
    }

    async fn cas_update(&mut self, db: &Database, next: Self) -> Result<()> {
        let key = receipt_key(&self.hash);
        let marker = self.marker.clone();
        let expected_stage = self.stage.clone();
        let encoded =
            serde_json::to_string(&next).map_err(|_| hold("invalid cross-seed receipt"))?;
        db.with_conn(move |conn| {
            let count = conn
                .execute(
                    "UPDATE kv_settings SET value_json=?3, updated_at=?4
                     WHERE key=?1
                       AND json_extract(value_json,'$.marker')=?2
                       AND json_extract(value_json,'$.stage')=?5",
                    params![
                        key,
                        marker,
                        encoded,
                        Utc::now().to_rfc3339(),
                        expected_stage
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            if count != 1 {
                return Err(hold("submission journal changed"));
            }
            Ok(())
        })
        .await?;
        *self = next;
        Ok(())
    }

    async fn advance_stage(&mut self, db: &Database, stage: &'static str) -> Result<()> {
        let mut next = self.clone();
        next.stage = stage.to_owned();
        if stage != "held" {
            next.hold_reason = None;
        }
        self.cas_update(db, next).await?;
        if matches!(
            stage,
            "seeding" | "verified_stopped" | "partial_stopped" | "rejected"
        ) {
            cleanup_staged_torrent_file(self.staged_torrent_path.as_ref());
        }
        Ok(())
    }

    async fn mark_held(&mut self, db: &Database, reason: &str) -> Result<()> {
        let mut next = self.clone();
        next.stage = "held".to_owned();
        next.hold_reason = Some(redact_reason(reason));
        self.cas_update(db, next).await
    }
}

pub(crate) const PENDING_RECEIPT_STAGES: [&str; 5] = [
    "linking",
    "submitting",
    "rechecking",
    "checking_seen",
    "resuming",
];

pub(crate) fn is_pending_stage(stage: &str) -> bool {
    PENDING_RECEIPT_STAGES.contains(&stage)
}

pub(crate) fn is_terminal_stage(stage: &str) -> bool {
    matches!(
        stage,
        "seeding" | "verified_stopped" | "partial_stopped" | "rejected"
    )
}

pub(crate) fn redact_reason(raw: &str) -> String {
    redact_embedded_urls(&redact_audit_detail(raw))
}

pub(crate) fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (input.len() as u64) * 8;
    let mut padded = Vec::with_capacity(input.len() + 72);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (acc, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *acc = acc.wrapping_add(v);
        }
    }

    let mut out = String::with_capacity(64);
    for word in h {
        for b in word.to_be_bytes() {
            use std::fmt::Write as _;
            let _ = write!(out, "{b:02x}");
        }
    }
    out
}

fn validate_pending_path_component(value: &str, role: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(hold(&format!("invalid {role} for staged torrent")));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn ensure_no_symlink_ancestors(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(hold("staged torrent path must be clean and absolute"));
    }
    for ancestor in path.ancestors() {
        match std::fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(hold("staged torrent path traverses a symbolic link"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(hold(&format!(
                    "failed inspecting staged torrent ancestor: {e}"
                )));
            }
        }
    }
    Ok(())
}

fn stage_pending_torrent(
    link_dir: &Path,
    hash: &str,
    marker: &str,
    torrent_bytes: &[u8],
) -> Result<(PathBuf, String)> {
    if torrent_bytes.is_empty() || torrent_bytes.len() > DEFAULT_MAX_TORRENT_BYTES {
        return Err(hold("candidate torrent exceeds size bounds for staging"));
    }
    ensure_no_symlink_ancestors(link_dir)?;
    let hash_clean = validate_pending_path_component(hash, "hash")?;
    if hash_clean.len() != 40 || !hash_clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(hold("invalid infohash for staged torrent"));
    }
    let marker_clean = marker.trim();
    if marker_clean.is_empty()
        || !marker_clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(hold("invalid marker for staged torrent"));
    }
    let pending_dir = link_dir.join(".monarr-crossseed-pending");
    ensure_no_symlink_ancestors(&pending_dir)?;
    std::fs::create_dir_all(link_dir)?;
    if std::fs::symlink_metadata(link_dir)?
        .file_type()
        .is_symlink()
        || !std::fs::symlink_metadata(link_dir)?.file_type().is_dir()
    {
        return Err(hold("cross-seed link_dir is not a real directory"));
    }
    if !pending_dir.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&pending_dir)?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(&pending_dir)?;
        }
    }
    let dir_meta = std::fs::symlink_metadata(&pending_dir)?;
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Err(hold("cross-seed pending directory is not a real directory"));
    }

    let staged_path = pending_dir.join(format!("{hash_clean}-{marker_clean}.torrent"));
    if std::fs::symlink_metadata(&staged_path).is_ok() {
        return Err(hold("staged torrent path already occupied"));
    }
    let tmp_path = pending_dir.join(format!(
        ".{hash_clean}-{marker_clean}.{}.tmp",
        store::next_record_id()
    ));

    let write_res = (|| -> Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(torrent_bytes)?;
        f.sync_all()?;
        drop(f);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp_path, &staged_path)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok((staged_path, sha256_hex(torrent_bytes)))
}

pub(crate) fn cleanup_staged_torrent_file(path: Option<&PathBuf>) {
    let Some(path) = path else {
        return;
    };
    if ensure_no_symlink_ancestors(path).is_err() {
        return;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_symlink() && meta.file_type().is_file() {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub(crate) fn load_verified_staged_torrent(
    receipt: &CrossSeedReceipt,
) -> Result<(TorrentMetainfo, Vec<u8>)> {
    let expected_sha = receipt
        .torrent_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| hold("missing or invalid staged torrent sha256 on pending receipt"))?
        .to_ascii_lowercase();
    let staged_path = receipt
        .staged_torrent_path
        .as_ref()
        .ok_or_else(|| hold("missing staged torrent path on pending receipt"))?;
    ensure_no_symlink_ancestors(staged_path)?;
    if staged_path
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        != Some(".monarr-crossseed-pending")
    {
        return Err(hold("staged torrent path outside pending directory"));
    }
    let meta_fs =
        std::fs::symlink_metadata(staged_path).map_err(|_| hold("staged torrent file missing"))?;
    if meta_fs.file_type().is_symlink() || !meta_fs.file_type().is_file() {
        return Err(hold(
            "staged torrent path is not a non-symlink regular file",
        ));
    }
    if meta_fs.len() == 0 || meta_fs.len() > DEFAULT_MAX_TORRENT_BYTES as u64 {
        return Err(hold("staged torrent exceeds size limit"));
    }
    monarr_clients::qbit_supervisor::verify_file_sha256(staged_path, &expected_sha)
        .map_err(|_| hold("staged torrent sha256 verification failed"))?;

    let mut file = std::fs::File::open(staged_path)
        .map_err(|_| hold("staged torrent unreadable during recovery"))?;
    let mut bytes = Vec::with_capacity((meta_fs.len() as usize).min(DEFAULT_MAX_TORRENT_BYTES));
    std::io::Read::by_ref(&mut file)
        .take((DEFAULT_MAX_TORRENT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| hold("staged torrent read failed during recovery"))?;
    if bytes.is_empty() || bytes.len() > DEFAULT_MAX_TORRENT_BYTES {
        return Err(hold("staged torrent length invalid after read"));
    }
    if sha256_hex(&bytes) != expected_sha {
        return Err(hold("staged torrent changed after sha256 verification"));
    }

    let parsed =
        TorrentMetainfo::from_bytes(&bytes).map_err(|_| hold("staged torrent metainfo corrupt"))?;
    if !parsed.info_hash_v1_hex.eq_ignore_ascii_case(&receipt.hash) {
        return Err(hold("staged torrent v1 hash does not match receipt"));
    }
    let saved_v2 = receipt.info_hash_v2.as_deref().map(str::to_ascii_lowercase);
    let parsed_v2 = parsed
        .info_hash_v2_hex
        .as_deref()
        .map(str::to_ascii_lowercase);
    if saved_v2 != parsed_v2 {
        return Err(hold("staged torrent v2 hash does not match receipt"));
    }
    if parsed.is_private != receipt.is_private {
        return Err(hold("staged torrent privacy flag changed"));
    }
    Ok((parsed, bytes))
}

pub(crate) async fn list_receipt_entries(
    db: &Database,
) -> Result<Vec<(String, std::result::Result<CrossSeedReceipt, String>)>> {
    let rows: Vec<(String, String)> = db
        .with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT key, value_json FROM kv_settings
                     WHERE key LIKE 'bt.crossseed.v1.%'
                     ORDER BY updated_at ASC, key ASC",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let iter = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for row in iter {
                out.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
            }
            Ok(out)
        })
        .await?;

    Ok(rows
        .into_iter()
        .map(
            |(k, json)| match serde_json::from_str::<CrossSeedReceipt>(&json) {
                Ok(r) => (k, Ok(r)),
                Err(e) => (k, Err(redact_reason(&e.to_string()))),
            },
        )
        .collect())
}

pub(crate) async fn load_receipt(db: &Database, hash: &str) -> Result<Option<CrossSeedReceipt>> {
    CrossSeedReceipt::load(db, hash).await
}

pub(crate) async fn mark_receipt_held(
    db: &Database,
    receipt: &mut CrossSeedReceipt,
    reason: &str,
) -> Result<()> {
    receipt.mark_held(db, reason).await
}

pub(crate) async fn resolve_source_owner(
    transfers: &TransferRouter,
    source_hash: Option<&str>,
    primary_source_path: Option<&Path>,
) -> Result<(Option<String>, Option<CrossSeedSourceOwner>)> {
    let Some(sh) = source_hash.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((None, None));
    };
    let mut matches: Vec<TransferInfo> = transfers
        .list_transfers()
        .await?
        .into_iter()
        .filter(|row| !row.id.trim().is_empty() && row.info_hash.eq_ignore_ascii_case(sh))
        .collect();
    if matches.is_empty() {
        return Ok((None, None));
    }
    if matches.len() > 1 {
        if let Some(src_path) = primary_source_path {
            let mut narrowed = Vec::new();
            for m in &matches {
                if let Some(backend) = transfers.backend_for_instance(&m.instance_id).await {
                    if let Ok(local_root) = backend.translate_remote_to_local(&m.save_path) {
                        if src_path.starts_with(&local_root) {
                            narrowed.push(m.clone());
                        }
                    }
                }
            }
            if narrowed.len() == 1 {
                matches = narrowed;
            }
        }
    }
    if matches.len() != 1 {
        return Err(hold(
            "source transfer owner is ambiguous across multiple client instances",
        ));
    }
    let src = matches.remove(0);
    let owner = CrossSeedSourceOwner {
        info_hash: src.info_hash.clone(),
        instance_id: src.instance_id.clone(),
        driver: src.backend,
        remote_id: src.id.clone(),
        added_at: src.added_at,
    };
    Ok((src.category, Some(owner)))
}

async fn verify_source_owner(
    transfers: &TransferRouter,
    expected: &CrossSeedSourceOwner,
) -> Result<()> {
    let backend = transfers
        .backend_for_instance(&expected.instance_id)
        .await
        .ok_or_else(|| hold("source owner instance unavailable"))?;
    if backend.kind() != expected.driver
        || !backend
            .instance_id()
            .eq_ignore_ascii_case(&expected.instance_id)
    {
        return Err(hold("source owner instance identity changed"));
    }
    let mut rows = backend
        .removal_inventory(false)
        .await?
        .into_iter()
        .filter(|t| t.info_hash.eq_ignore_ascii_case(&expected.info_hash));
    let row = rows
        .next()
        .ok_or_else(|| hold("source owner transfer missing"))?;
    if rows.next().is_some()
        || row.backend != expected.driver
        || !row.instance_id.eq_ignore_ascii_case(&expected.instance_id)
        || row.id != expected.remote_id
        || row.added_at != expected.added_at
    {
        return Err(hold(
            "source owner identity or generation drifted before cross-seed write",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ReversibleBoundary {
    Add,
    Recheck,
    Resume,
}

impl ReversibleBoundary {
    fn gate_action(self) -> &'static str {
        match self {
            Self::Add => "crossseed_add_transfer",
            Self::Recheck => "crossseed_recheck_transfer",
            Self::Resume => "crossseed_resume_transfer",
        }
    }
}

async fn revalidate_boundary_or_hold(
    engine: &CrossSeedEngine,
    receipt: &mut CrossSeedReceipt,
    boundary: ReversibleBoundary,
    persisted: bool,
) -> Result<(
    monarr_core::config::CrossSeedConfig,
    monarr_core::ScheduledWritePermit,
)> {
    let live_cfg = engine.config_snapshot().await;
    let check_res: Result<_> = async {
        if live_cfg.dry_run {
            return Err(hold("dry_run enabled before cross-seed client write"));
        }
        let permit = engine.acquire_write(boundary.gate_action()).await?;
        CrossSeedReceipt::check_no_conflicting_ownership(&engine.db, &receipt.hash).await?;
        if let Some(ref expected_owner) = receipt.source_owner {
            verify_source_owner(&engine.transfers, expected_owner).await?;
        }
        Ok(permit)
    }
    .await;
    match check_res {
        Ok(permit) => Ok((live_cfg, permit)),
        Err(err) => {
            let safe_msg = redact_reason(&err.to_string());
            if persisted && is_pending_stage(&receipt.stage) {
                let _ = receipt.mark_held(&engine.db, &safe_msg).await;
            }
            Err(hold(&safe_msg))
        }
    }
}

fn is_strict_or_private_meta(
    meta: &TorrentMetainfo,
    tracker_domain: &str,
    is_private: bool,
) -> bool {
    is_private
        || meta.is_private
        || (!tracker_domain.trim().is_empty()
            && monarr_clients::is_strict_whitelist_tracker_domain(tracker_domain))
        || meta
            .tracker_domain()
            .as_deref()
            .is_some_and(monarr_clients::is_strict_whitelist_tracker_domain)
        || meta.all_announce_urls().iter().any(|url| {
            reqwest::Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
                .is_some_and(|host| monarr_clients::is_strict_whitelist_tracker_domain(&host))
        })
}

fn extract_semver_triple(raw: &str) -> Option<(u64, u64, u64)> {
    let start = raw.find(|c: char| c.is_ascii_digit())?;
    let token: String = raw[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let mut parts = token.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts
        .next()
        .and_then(|s| (!s.is_empty()).then(|| s.parse::<u64>().ok()).flatten())
        .unwrap_or(0);
    let patch = parts
        .next()
        .and_then(|s| (!s.is_empty()).then(|| s.parse::<u64>().ok()).flatten())
        .unwrap_or(0);
    Some((major, minor, patch))
}

fn transfer_matches_meta(t: &TransferInfo, meta: &TorrentMetainfo) -> bool {
    t.info_hash.eq_ignore_ascii_case(&meta.info_hash_v1_hex)
        || meta.info_hash_v2_hex.as_ref().is_some_and(|v2| {
            t.info_hash.eq_ignore_ascii_case(v2)
                || t.info_hash_v2
                    .as_deref()
                    .is_some_and(|tv2| tv2.eq_ignore_ascii_case(v2))
        })
}

fn has_partial_missing_content(meta: &TorrentMetainfo, sources: &[Option<PathBuf>]) -> bool {
    meta.files
        .iter()
        .zip(sources)
        .any(|(f, s)| !f.is_padding && s.is_none())
}

fn validate_metainfo_and_link_type(
    meta: &TorrentMetainfo,
    sources: &[Option<PathBuf>],
    link_type: CrossSeedLinkType,
) -> Result<()> {
    if link_type == CrossSeedLinkType::Symlink {
        return Err(hold("unsupported layout or shared symbolic link"));
    }
    if meta.files.is_empty() || sources.len() != meta.files.len() {
        return Err(hold("source mapping length mismatch"));
    }
    for (mf, src_opt) in meta.files.iter().zip(sources) {
        if mf.is_padding && src_opt.is_some() {
            return Err(hold(
                "BEP-47 padding file must not map to a physical source",
            ));
        }
    }
    if !meta
        .files
        .iter()
        .zip(sources)
        .any(|(mf, src_opt)| !mf.is_padding && src_opt.is_some())
    {
        return Err(hold("no content files mapped for injection"));
    }

    let partial = has_partial_missing_content(meta, sources);
    let has_padding = meta.files.iter().any(|f| f.is_padding);
    match meta.protocol_version {
        TorrentVersion::V1 => {
            if meta.pieces_v1.is_empty()
                || meta.info_hash_v2.is_some()
                || meta.info_hash_v2_hex.is_some()
            {
                return Err(hold("unsupported layout or shared symbolic link"));
            }
            if partial && has_padding {
                return Err(hold(
                    "padded torrents require complete non-partial file mapping",
                ));
            }
        }
        TorrentVersion::V2 | TorrentVersion::Hybrid => {
            if partial {
                return Err(hold(
                    "v2 and hybrid torrents require complete non-partial file mapping",
                ));
            }
            if meta.info_hash_v2.is_none() || meta.info_hash_v2_hex.is_none() {
                return Err(hold("v2/hybrid torrent missing canonical SHA-256 infohash"));
            }
            if meta.protocol_version == TorrentVersion::Hybrid && meta.pieces_v1.is_empty() {
                return Err(hold("hybrid torrent missing SHA-1 pieces"));
            }
            for f in meta.files.iter().filter(|f| !f.is_padding && f.length > 0) {
                let Some(root) = f.pieces_root else {
                    return Err(hold("v2/hybrid content file missing BEP-52 pieces root"));
                };
                if f.length > meta.piece_length && !meta.piece_layers.contains_key(&root) {
                    return Err(hold(
                        "v2/hybrid multi-piece file missing BEP-52 piece layer",
                    ));
                }
            }
        }
    }
    Ok(())
}

async fn verify_client_support(owner: &dyn TransferBackend, meta: &TorrentMetainfo) -> Result<()> {
    let has_padding = meta.files.iter().any(|f| f.is_padding);
    let requires_v2 = matches!(
        meta.protocol_version,
        TorrentVersion::V2 | TorrentVersion::Hybrid
    );
    if !requires_v2 && !has_padding {
        return Ok(());
    }

    let ver = owner
        .client_version()
        .await
        .ok_or_else(|| hold("client capability unavailable for v2/hybrid/padded cross-seed"))?;
    if !ver.reachable {
        return Err(hold(
            "target client unreachable for v2/hybrid/padded capability check",
        ));
    }

    match owner.kind() {
        TransferBackendKind::Qbittorrent => {
            let engine = ver
                .engine_version
                .as_deref()
                .and_then(extract_semver_triple);
            let app = extract_semver_triple(&ver.app_version);
            if requires_v2 {
                if engine.is_none_or(|v| v < (2, 0, 0)) {
                    return Err(hold(
                        "qBittorrent requires libtorrent >= 2.0.0 for v2/hybrid torrents",
                    ));
                }
            } else if !(engine.is_some_and(|v| v >= (1, 2, 0))
                || app.is_some_and(|v| v >= (4, 2, 0)))
            {
                return Err(hold(
                    "qBittorrent client version too old for BEP-47 padded torrents",
                ));
            }
            Ok(())
        }
        TransferBackendKind::Transmission => {
            let app = extract_semver_triple(&ver.app_version);
            if requires_v2 {
                if app.is_none_or(|v| v < (4, 0, 0)) {
                    return Err(hold(
                        "Transmission >= 4.0.0 required for v2/hybrid torrents",
                    ));
                }
            } else if app.is_none_or(|v| v < (3, 0, 0)) {
                return Err(hold(
                    "Transmission >= 3.0.0 required for BEP-47 padded torrents",
                ));
            }
            Ok(())
        }
        _ => Err(hold(
            "target client backend does not support v2/hybrid/padded torrents",
        )),
    }
}

async fn verify_proven_pieces(
    meta: &TorrentMetainfo,
    sources: &[Option<PathBuf>],
    partial: bool,
) -> Result<()> {
    let payload = meta.clone();
    let paths: Vec<PathBuf> = sources.iter().flatten().cloned().collect();
    let check_v2 = matches!(
        meta.protocol_version,
        TorrentVersion::V2 | TorrentVersion::Hybrid
    );
    let check_v1 = !meta.pieces_v1.is_empty() && !partial;
    if !check_v1 && !check_v2 {
        return Ok(());
    }
    tokio::task::spawn_blocking(move || -> Result<()> {
        if check_v1 {
            let (ok, total) = payload.verify_pieces_against_paths(&paths)?;
            if total == 0 || ok != total {
                return Err(hold("piece verification failed before handoff"));
            }
        }
        if check_v2 {
            let (ok2, total2) = payload.verify_v2_merkle_against_paths(&paths)?;
            if total2 == 0 || ok2 != total2 {
                return Err(hold(
                    "BEP-52 Merkle piece root verification failed before handoff",
                ));
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| hold("verification interrupted"))?
}

// Linking can change the original movie's inode before any submission to
// qBittorrent. Check both sides before staging or recovering even one link.
fn check_movie_scope(
    scope: &monarr_core::movie_owner::MovieOwner,
    category: Option<&str>,
    link_root: &Path,
    remote: &Path,
    sources: &[Option<PathBuf>],
) -> Result<()> {
    if category.is_some_and(|c| scope.reserved(c))
        || scope.overlaps(link_root)
        || scope.overlaps(remote)
        || sources.iter().flatten().any(|path| scope.overlaps(path))
    {
        return Err(hold("reserved movie route or files"));
    }
    Ok(())
}

fn validate_paths_common(
    owner: &dyn TransferBackend,
    category: Option<&str>,
    link_root: &Path,
    remote: &Path,
    sources: &[Option<PathBuf>],
) -> Result<()> {
    if let Some(scope) = monarr_core::movie_owner::current()? {
        check_movie_scope(scope, category, link_root, remote, sources)?;
    }
    // An external client could write, relocate or detach the chosen files.
    // Use the managed, read-only seeder for these paths instead.
    for path in std::iter::once(link_root).chain(sources.iter().flatten().map(PathBuf::as_path)) {
        monarr_storage::payload::guard_legacy_path(path)
            .map_err(|_| hold("storage requires a managed binding"))?;
    }
    if !link_root.is_absolute()
        || !remote.is_absolute()
        || link_root
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        || link_root.ancestors().any(Path::is_symlink)
        || owner.translate_remote_to_local(remote)? != link_root
        || sources
            .iter()
            .flatten()
            .any(|path| path.ancestors().any(Path::is_symlink) || !path.is_file())
    {
        return Err(hold("link root occupied or unsafe source mapping"));
    }
    Ok(())
}

async fn observation(
    owner: &dyn TransferBackend,
    meta: &TorrentMetainfo,
    root: &Path,
    marker: &str,
) -> Result<TransferInfo> {
    let mut rows = owner
        .removal_inventory(false)
        .await?
        .into_iter()
        .filter(|t| transfer_matches_meta(t, meta));
    let row = rows.next().ok_or_else(|| hold("submission not visible"))?;
    if rows.next().is_some()
        || row.backend != owner.kind()
        || !owner.instance_id().eq_ignore_ascii_case(&row.instance_id)
        || row.id.trim().is_empty()
        || !row.tags.iter().any(|t| t == marker)
        || row.save_path != root
    {
        return Err(hold("owner marker, instance or save path changed"));
    }
    Ok(row)
}

fn snapshot(paths: &[Option<PathBuf>]) -> Result<Vec<Option<FileIdentity>>> {
    paths
        .iter()
        .map(|p| p.as_deref().map(StorageEngine::inspect_file).transpose())
        .collect()
}

fn verify_no_stray_files_in_root(
    link_root: &Path,
    expected_files: &HashSet<PathBuf>,
) -> Result<()> {
    if !link_root.try_exists()? {
        return Ok(());
    }
    let mut stack = vec![link_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let meta = std::fs::symlink_metadata(&dir)?;
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(hold("interrupted link tree contains symlink or non-dir"));
        }
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_symlink() {
                return Err(hold("interrupted link tree contains symbolic link"));
            }
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                if !expected_files.contains(&path) {
                    return Err(hold(
                        "interrupted link tree contains unexpected or skipped file",
                    ));
                }
            } else {
                return Err(hold("interrupted link tree contains unsupported entry"));
            }
        }
    }
    Ok(())
}

fn recover_interrupted_links(
    link_root: &Path,
    sources: &[Option<PathBuf>],
    targets: &[(PathBuf, u64)],
    link_type: CrossSeedLinkType,
) -> Result<(matcher::LinkedFileSet, Vec<Option<FileIdentity>>)> {
    let expected_present: HashSet<PathBuf> = targets
        .iter()
        .zip(sources)
        .filter_map(|((dest, _), src)| src.as_ref().map(|_| dest.clone()))
        .collect();
    verify_no_stray_files_in_root(link_root, &expected_present)?;

    for src in sources.iter().flatten() {
        if !StorageEngine::same_filesystem(src, link_root)? {
            return Err(hold("interrupted link recovery crosses filesystems"));
        }
    }

    let linked_set =
        matcher::link_matched_files_preserving_existing(link_root, sources, targets, link_type)?;
    let root_existed = link_root.try_exists()?;
    let created_set: HashSet<&PathBuf> = linked_set.created.iter().collect();
    let linked: Vec<_> = targets
        .iter()
        .zip(sources)
        .map(|((dest, _), src)| src.as_ref().map(|_| dest.clone()))
        .collect();
    for ((src_opt, (dest, expected_len)), link_dest_opt) in sources.iter().zip(targets).zip(&linked)
    {
        let (Some(src), Some(link_dest)) = (src_opt, link_dest_opt) else {
            continue;
        };
        let src_id = StorageEngine::inspect_file(src)?;
        let dest_id = StorageEngine::inspect_file(link_dest)?;
        if src_id.size_bytes != *expected_len || dest_id.size_bytes != *expected_len {
            matcher::rollback_links(
                &linked_set.created,
                link_root,
                !root_existed && linked_set.preexisting.is_empty(),
            );
            return Err(hold(
                "source or destination changed during interrupted link recovery",
            ));
        }
        if created_set.contains(dest)
            && link_type == CrossSeedLinkType::HardlinkStrict
            && (dest_id.dev != src_id.dev || dest_id.ino != src_id.ino || dest_id.nlink < 2)
        {
            matcher::rollback_links(
                &linked_set.created,
                link_root,
                !root_existed && linked_set.preexisting.is_empty(),
            );
            return Err(hold(
                "link identity changed during interrupted link recovery",
            ));
        }
    }
    let proof = snapshot(&linked)?;
    Ok((linked_set, proof))
}

pub(crate) fn expected_min_verified_bytes_for_v1_partial(
    meta: &TorrentMetainfo,
    sources: &[Option<PathBuf>],
) -> Vec<u64> {
    let mut min_verified = vec![0u64; meta.files.len()];
    if meta.files.len() != sources.len() || meta.pieces_v1.is_empty() || meta.piece_length == 0 {
        return min_verified;
    }
    let mut spans = Vec::with_capacity(meta.files.len());
    let mut cursor = 0u64;
    for (mf, src_opt) in meta.files.iter().zip(sources.iter()) {
        let end = cursor.saturating_add(mf.length);
        spans.push((cursor, end, mf.is_padding, src_opt.is_some()));
        cursor = end;
    }
    for piece_idx in 0..meta.pieces_v1.len() {
        let p_start = (piece_idx as u64).saturating_mul(meta.piece_length);
        let p_end = ((piece_idx as u64).saturating_add(1))
            .saturating_mul(meta.piece_length)
            .min(meta.total_size);
        if p_start >= p_end {
            continue;
        }
        let mut touches_skipped_content = false;
        for &(f_start, f_end, is_padding, present) in &spans {
            if f_end <= p_start {
                continue;
            }
            if f_start >= p_end {
                break;
            }
            if !is_padding && !present {
                touches_skipped_content = true;
                break;
            }
        }
        if touches_skipped_content {
            continue;
        }
        for (i, &(f_start, f_end, is_padding, present)) in spans.iter().enumerate() {
            if f_end <= p_start {
                continue;
            }
            if f_start >= p_end {
                break;
            }
            if !is_padding && present {
                let o_start = p_start.max(f_start);
                let o_end = p_end.min(f_end);
                min_verified[i] = min_verified[i].saturating_add(o_end - o_start);
            }
        }
    }
    min_verified
}

pub(crate) fn check_slots_valid(
    checked: &TransferInfo,
    meta: &TorrentMetainfo,
    receipt: &CrossSeedReceipt,
    expected: &[(PathBuf, u64)],
    remote: &Path,
    link_root: &Path,
) -> bool {
    let partial = receipt.partial;
    let has_padding = meta.files.iter().any(|f| f.is_padding);
    for (i, (mf, (exp_path, _))) in meta.files.iter().zip(expected).enumerate() {
        if mf.is_padding || receipt.sources[i].is_none() {
            let rel = exp_path.strip_prefix(remote).unwrap_or(exp_path);
            if link_root.join(rel).try_exists().unwrap_or(true) {
                return false;
            }
        }
    }
    let min_v1_partial = (partial
        && meta.protocol_version == TorrentVersion::V1
        && !meta.pieces_v1.is_empty()
        && meta.piece_length > 0)
        .then(|| expected_min_verified_bytes_for_v1_partial(meta, &receipt.sources));

    if checked.files.len() == expected.len() {
        checked.files.iter().enumerate().all(|(i, f)| {
            let mf = &meta.files[i];
            let pad = mf.is_padding;
            let skip = receipt.sources[i].is_none() && !pad;
            f.index == i
                && f.path == expected[i].0
                && f.size_bytes == expected[i].1
                && if pad {
                    f.priority == TransferFilePriority::DoNotDownload
                        || (f.progress == 1.0 && f.verified_bytes == f.size_bytes)
                } else if skip {
                    f.priority == TransferFilePriority::DoNotDownload
                } else if let Some(ref mins) = min_v1_partial {
                    let expected_min = mins[i];
                    if expected_min >= f.size_bytes {
                        f.priority != TransferFilePriority::DoNotDownload
                            && f.progress == 1.0
                            && f.verified_bytes == f.size_bytes
                    } else {
                        f.priority != TransferFilePriority::DoNotDownload
                            && f.verified_bytes >= expected_min
                            && f.verified_bytes <= f.size_bytes
                            && expected_min > 0
                            && f.progress > 0.0
                    }
                } else {
                    f.priority != TransferFilePriority::DoNotDownload
                        && f.progress == 1.0
                        && f.verified_bytes == f.size_bytes
                }
        })
    } else if has_padding && !partial {
        let content_expected: Vec<_> = expected
            .iter()
            .enumerate()
            .filter(|(i, _)| !meta.files[*i].is_padding)
            .map(|(_, exp)| exp)
            .collect();
        checked.files.len() == content_expected.len()
            && checked.files.iter().zip(content_expected).all(|(f, exp)| {
                f.path == exp.0
                    && f.size_bytes == exp.1
                    && f.priority != TransferFilePriority::DoNotDownload
                    && f.progress == 1.0
                    && f.verified_bytes == f.size_bytes
            })
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
async fn poll_and_finalize(
    engine: &CrossSeedEngine,
    owner: &dyn TransferBackend,
    meta: &TorrentMetainfo,
    receipt: &mut CrossSeedReceipt,
    link_root: &Path,
    remote: &Path,
    linked: &[Option<PathBuf>],
    proof: &[Option<FileIdentity>],
) -> Result<InjectionOutcome> {
    let partial = receipt.partial;
    let policy = engine.recheck_policy();
    let expected = meta.resolved_file_paths(remote);
    let mut wait_started = tokio::time::Instant::now();
    let mut checking_started = tokio::time::Instant::now();
    let mut recheck_issued = receipt.stage == "rechecking";

    // Handle crash/restart recovery when receipt was orphaned in `"resuming"`.
    if receipt.stage == "resuming" {
        let grace = policy
            .poll_interval
            .saturating_mul(4)
            .clamp(Duration::from_millis(50), Duration::from_millis(500));
        let poll_step = policy
            .poll_interval
            .clamp(Duration::from_millis(20), Duration::from_millis(250));
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            let t = observation(owner, meta, remote, &receipt.marker).await?;
            if receipt.remote_id.as_ref().is_some_and(|id| t.id != *id)
                || receipt.target_added_at.is_some_and(|at| t.added_at != at)
                || t.is_private != meta.is_private
                || snapshot(linked)? != proof
            {
                let _ = owner
                    .control_transfer(
                        &t.info_hash,
                        TransferAction::Pause,
                        DeletePolicy::TorrentOnly,
                    )
                    .await;
                let msg = "resuming transfer identity or link proof changed";
                let _ = receipt.mark_held(&engine.db, msg).await;
                cleanup_staged_torrent_file(receipt.staged_torrent_path.as_ref());
                return Err(hold(msg));
            }
            if t.state == TransferState::Seeding && t.progress == 1.0 && !partial {
                receipt.advance_stage(&engine.db, "seeding").await?;
                return Ok(InjectionOutcome {
                    stage: receipt.stage.clone(),
                    link_root: link_root.to_path_buf(),
                    sources: receipt.sources.clone(),
                    link_type: receipt.link_type,
                    partial,
                    resumed: true,
                    source_info_hash: receipt.source_info_hash.clone(),
                });
            }
            if t.state == TransferState::Paused {
                if tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(poll_step).await;
                    continue;
                }
                let inspected = owner.inspect_transfer(&t.info_hash).await?.info;
                if !partial
                    && inspected.state == TransferState::Paused
                    && inspected.progress == 1.0
                    && inspected.amount_left.is_none_or(|n| n == 0)
                    && inspected.save_path == remote
                    && inspected.is_private == meta.is_private
                    && transfer_matches_meta(&inspected, meta)
                    && inspected.tags.contains(&receipt.marker)
                    && check_slots_valid(&inspected, meta, receipt, &expected, remote, link_root)
                    && snapshot(linked)? == proof
                {
                    receipt
                        .advance_stage(&engine.db, "verified_stopped")
                        .await?;
                    return Ok(InjectionOutcome {
                        stage: receipt.stage.clone(),
                        link_root: link_root.to_path_buf(),
                        sources: receipt.sources.clone(),
                        link_type: receipt.link_type,
                        partial,
                        resumed: false,
                        source_info_hash: receipt.source_info_hash.clone(),
                    });
                }
                let msg = "seeding unconfirmed during resuming recovery";
                let _ = receipt.mark_held(&engine.db, msg).await;
                cleanup_staged_torrent_file(receipt.staged_torrent_path.as_ref());
                return Err(hold(msg));
            }
            let _ = owner
                .control_transfer(
                    &t.info_hash,
                    TransferAction::Pause,
                    DeletePolicy::TorrentOnly,
                )
                .await;
            let msg = "resuming transfer entered unexpected state";
            let _ = receipt.mark_held(&engine.db, msg).await;
            cleanup_staged_torrent_file(receipt.staged_torrent_path.as_ref());
            return Err(hold(msg));
        }
    }

    let row = loop {
        let t = observation(owner, meta, remote, &receipt.marker).await?;
        if let Some(ref expected_id) = receipt.remote_id {
            if t.id != *expected_id {
                return Err(hold("target remote id changed during recheck"));
            }
        }
        if let Some(expected_added_at) = receipt.target_added_at {
            if t.added_at != expected_added_at {
                return Err(hold("target creation timestamp changed during recheck"));
            }
        }

        match (receipt.stage.as_str(), t.state) {
            ("checking_seen", TransferState::Paused) => break t,
            ("submitting", TransferState::Paused) => {
                let _recheck =
                    revalidate_boundary_or_hold(engine, receipt, ReversibleBoundary::Recheck, true)
                        .await?;
                if t.is_private != meta.is_private
                    || meta.info_hash_v2_hex.as_ref().is_some_and(|expected_v2| {
                        t.info_hash_v2
                            .as_deref()
                            .is_some_and(|obs_v2| !obs_v2.eq_ignore_ascii_case(expected_v2))
                    })
                {
                    let msg = "target identity or privacy mismatched before recheck";
                    let _ = receipt.mark_held(&engine.db, msg).await;
                    return Err(hold(msg));
                }
                let mut next = receipt.clone();
                next.stage = "rechecking".into();
                next.remote_id = Some(t.id.clone());
                next.target_added_at = Some(t.added_at);
                next.recheck_started_at = Some(Utc::now());
                next.poll_attempts = next.poll_attempts.saturating_add(1);
                receipt.cas_update(&engine.db, next).await?;
                wait_started = tokio::time::Instant::now();
                owner
                    .control_transfer(
                        &t.info_hash,
                        TransferAction::Recheck,
                        DeletePolicy::TorrentOnly,
                    )
                    .await?;
                recheck_issued = true;
                continue;
            }
            ("rechecking", TransferState::Checking)
                if monarr_clients::observed_piece_recheck(&t) =>
            {
                let mut next = receipt.clone();
                next.stage = "checking_seen".into();
                next.poll_attempts = next.poll_attempts.saturating_add(1);
                receipt.cas_update(&engine.db, next).await?;
                checking_started = tokio::time::Instant::now();
            }
            ("rechecking", TransferState::Paused) if recheck_issued => {
                // Fast NVMe/cached torrents can complete `ForceRecheck` before our first poll
                // observes transient `TransferState::Checking`. Accept only when inspection +
                // slot check + cryptographic piece verification all pass.
                if let Ok(detail) = owner.inspect_transfer(&t.info_hash).await {
                    let cand = detail.info;
                    let base_ok = cand.state == TransferState::Paused
                        && cand.save_path == remote
                        && cand.id == t.id
                        && cand.added_at == t.added_at
                        && cand.is_private == meta.is_private
                        && transfer_matches_meta(&cand, meta)
                        && cand.tags.contains(&receipt.marker)
                        && (partial
                            || (cand.progress == 1.0 && cand.amount_left.is_none_or(|n| n == 0)))
                        && check_slots_valid(&cand, meta, receipt, &expected, remote, link_root)
                        && snapshot(linked)? == proof;
                    if base_ok && verify_proven_pieces(meta, linked, partial).await.is_ok() {
                        let mut next = receipt.clone();
                        next.stage = "checking_seen".into();
                        next.poll_attempts = next.poll_attempts.saturating_add(1);
                        receipt.cas_update(&engine.db, next).await?;
                        break t;
                    }
                }
                if wait_started.elapsed() >= policy.max_wait_before_checking {
                    return Err(hold("no completed recheck observed"));
                }
            }
            ("checking_seen", TransferState::Checking) => {
                if checking_started.elapsed() >= policy.max_wait_while_checking {
                    let mut next = receipt.clone();
                    next.poll_attempts = next.poll_attempts.saturating_add(1);
                    let _ = receipt.cas_update(&engine.db, next).await;
                    return Err(hold(
                        "recheck still in progress, receipt retained for reconciliation",
                    ));
                }
            }
            ("submitting" | "rechecking", TransferState::Paused | TransferState::Checking) => {
                if wait_started.elapsed() >= policy.max_wait_before_checking {
                    return Err(hold("no completed recheck observed"));
                }
            }
            _ => {
                let _ = owner
                    .control_transfer(
                        &t.info_hash,
                        TransferAction::Pause,
                        DeletePolicy::TorrentOnly,
                    )
                    .await;
                return Err(hold("client did not stay stopped during submission"));
            }
        }
        tokio::time::sleep(policy.poll_interval).await;
    };

    let checked = owner.inspect_transfer(&row.info_hash).await?.info;
    if checked.state != TransferState::Paused
        || checked.save_path != remote
        || checked.id != row.id
        || checked.added_at != row.added_at
        || checked.is_private != meta.is_private
        || !transfer_matches_meta(&checked, meta)
        || meta.info_hash_v2_hex.as_ref().is_some_and(|expected_v2| {
            checked
                .info_hash_v2
                .as_deref()
                .is_some_and(|obs_v2| !obs_v2.eq_ignore_ascii_case(expected_v2))
        })
        || !checked.tags.contains(&receipt.marker)
        || (!partial && (checked.progress != 1.0 || checked.amount_left.is_some_and(|n| n != 0)))
        || snapshot(linked)? != proof
    {
        return Err(hold("recheck left incomplete or mismatched slots"));
    }

    if !check_slots_valid(&checked, meta, receipt, &expected, remote, link_root) {
        return Err(hold("recheck left incomplete or mismatched slots"));
    }

    let resumed = if !receipt.resume_requested || partial {
        receipt
            .advance_stage(
                &engine.db,
                if partial {
                    "partial_stopped"
                } else {
                    "verified_stopped"
                },
            )
            .await?;
        false
    } else {
        let (live_cfg, _) =
            revalidate_boundary_or_hold(engine, receipt, ReversibleBoundary::Resume, true).await?;
        let is_strict_or_priv =
            is_strict_or_private_meta(meta, &receipt.tracker_domain, receipt.is_private);
        let live_resume_permitted = receipt.resume_requested
            && !partial
            && !live_cfg.dry_run
            && !live_cfg.inject_paused
            && (!is_strict_or_priv || live_cfg.strict_tracker_auto_resume_verified);

        verify_proven_pieces(meta, linked, false).await?;
        let paused = match observation(owner, meta, remote, &receipt.marker).await {
            Ok(p) => p,
            Err(err) => {
                let safe = redact_reason(&err.to_string());
                let _ = receipt.mark_held(&engine.db, &safe).await;
                return Err(hold(&safe));
            }
        };
        if snapshot(linked)? != proof
            || paused.id != row.id
            || paused.added_at != row.added_at
            || receipt
                .remote_id
                .as_ref()
                .is_some_and(|id| *id != paused.id)
            || receipt
                .target_added_at
                .is_some_and(|at| at != paused.added_at)
            || paused.state != TransferState::Paused
            || paused.progress != 1.0
            || paused.is_private != meta.is_private
        {
            let msg = "source or destination changed before resume";
            let _ = receipt.mark_held(&engine.db, msg).await;
            return Err(hold(msg));
        }

        let (cfg, _resume) =
            revalidate_boundary_or_hold(engine, receipt, ReversibleBoundary::Resume, true).await?;
        if !live_resume_permitted
            || cfg.inject_paused
            || (is_strict_or_priv && !cfg.strict_tracker_auto_resume_verified)
        {
            receipt
                .advance_stage(&engine.db, "verified_stopped")
                .await?;
            false
        } else {
            receipt.advance_stage(&engine.db, "resuming").await?;
            if let Err(err) = owner
                .control_transfer(
                    &row.info_hash,
                    TransferAction::Resume,
                    DeletePolicy::TorrentOnly,
                )
                .await
            {
                let _ = owner
                    .control_transfer(
                        &row.info_hash,
                        TransferAction::Pause,
                        DeletePolicy::TorrentOnly,
                    )
                    .await;
                if !matches!(err, MonarrError::Network(_)) {
                    let safe = redact_reason(&err.to_string());
                    let _ = receipt.mark_held(&engine.db, &safe).await;
                    cleanup_staged_torrent_file(receipt.staged_torrent_path.as_ref());
                }
                return Err(err);
            }
            let resume_wait = policy
                .max_wait_before_checking
                .clamp(Duration::from_millis(500), Duration::from_secs(10));
            let poll_step = policy
                .poll_interval
                .clamp(Duration::from_millis(20), Duration::from_millis(250));
            let resume_deadline = tokio::time::Instant::now() + resume_wait;
            loop {
                let active = observation(owner, meta, remote, &receipt.marker).await?;
                if active.id != row.id
                    || active.added_at != row.added_at
                    || active.is_private != meta.is_private
                {
                    let _ = owner
                        .control_transfer(
                            &row.info_hash,
                            TransferAction::Pause,
                            DeletePolicy::TorrentOnly,
                        )
                        .await;
                    let msg = "transfer identity changed during resume";
                    let _ = receipt.mark_held(&engine.db, msg).await;
                    cleanup_staged_torrent_file(receipt.staged_torrent_path.as_ref());
                    return Err(hold(msg));
                }
                if active.state == TransferState::Seeding && active.progress == 1.0 {
                    receipt.advance_stage(&engine.db, "seeding").await?;
                    break true;
                }
                if active.state == TransferState::Paused
                    && tokio::time::Instant::now() < resume_deadline
                {
                    tokio::time::sleep(poll_step).await;
                    continue;
                }
                let _ = owner
                    .control_transfer(
                        &row.info_hash,
                        TransferAction::Pause,
                        DeletePolicy::TorrentOnly,
                    )
                    .await;
                let msg = "seeding unconfirmed";
                let _ = receipt.mark_held(&engine.db, msg).await;
                cleanup_staged_torrent_file(receipt.staged_torrent_path.as_ref());
                return Err(hold(msg));
            }
        }
    };

    Ok(InjectionOutcome {
        stage: receipt.stage.clone(),
        link_root: link_root.to_path_buf(),
        sources: receipt.sources.clone(),
        link_type: receipt.link_type,
        partial,
        resumed,
        source_info_hash: receipt.source_info_hash.clone(),
    })
}

#[cfg(test)]
pub(super) async fn inject(
    engine: &CrossSeedEngine,
    meta: &TorrentMetainfo,
    req: AddTransferRequest,
    link_root: &Path,
    sources: &[Option<PathBuf>],
    link_type: CrossSeedLinkType,
    resume: bool,
) -> Result<InjectionOutcome> {
    inject_with_source_owner(
        engine, meta, req, link_root, sources, link_type, resume, None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn inject_with_source_owner(
    engine: &CrossSeedEngine,
    meta: &TorrentMetainfo,
    mut req: AddTransferRequest,
    link_root: &Path,
    sources: &[Option<PathBuf>],
    link_type: CrossSeedLinkType,
    resume: bool,
    source_owner: Option<CrossSeedSourceOwner>,
) -> Result<InjectionOutcome> {
    validate_metainfo_and_link_type(meta, sources, link_type)?;
    let owner = engine.transfers.prepare_transfer(&req).await?;
    let owner = owner.as_ref();
    verify_client_support(owner, meta).await?;
    let remote = owner.translate_local_to_remote(link_root)?;
    let hash = &meta.info_hash_v1_hex;
    validate_paths_common(owner, req.category.as_deref(), link_root, &remote, sources)?;

    let targets = meta.resolved_file_paths(link_root);
    let expected_present: HashSet<PathBuf> = targets
        .iter()
        .zip(sources)
        .filter_map(|((dest, _), src)| src.as_ref().map(|_| dest.clone()))
        .collect();
    if expected_present.is_empty() {
        return Err(hold("no physical file targets resolved"));
    }
    let root_existed = link_root.try_exists()?;
    if root_existed {
        verify_no_stray_files_in_root(link_root, &expected_present)?;
    }

    let partial = has_partial_missing_content(meta, sources);
    if !partial
        || meta.protocol_version != TorrentVersion::V1
        || meta.files.iter().any(|f| f.is_padding)
    {
        verify_proven_pieces(meta, sources, partial).await?;
    }

    if owner
        .removal_inventory(false)
        .await?
        .iter()
        .any(|t| transfer_matches_meta(t, meta))
    {
        return Err(hold("target already owns this hash"));
    }

    let preflight_cfg = engine.config_snapshot().await;
    if preflight_cfg.dry_run {
        return Err(hold("dry_run enabled before cross-seed injection"));
    }
    let preparation = Arc::new(engine.acquire_write("crossseed_prepare_inject").await?);
    CrossSeedReceipt::check_no_conflicting_ownership(&engine.db, hash).await?;
    if let Some(ref so) = source_owner {
        verify_source_owner(&engine.transfers, so).await?;
    }

    let torrent_bytes = match &req.source {
        TransferSource::TorrentBytes(b) => b.as_slice(),
        _ => return Err(hold("cross-seed injection requires torrent metainfo bytes")),
    };
    let tracker_domain = req
        .tracker_hint
        .clone()
        .or_else(|| meta.tracker_domain())
        .unwrap_or_else(|| "unknown-tracker".to_string());

    let linked: Vec<_> = targets
        .iter()
        .zip(sources)
        .map(|((dest, _), src)| src.as_ref().map(|_| dest.clone()))
        .collect();
    let marker = format!("monarr-{}", store::next_record_id());
    let pending_parent = link_root.parent().unwrap_or(link_root);
    let (staged_torrent_path, torrent_sha256) =
        stage_pending_torrent(pending_parent, hash, &marker, torrent_bytes)?;
    let source_info_hash = source_owner.as_ref().map(|so| so.info_hash.clone());
    let mut receipt = CrossSeedReceipt {
        stage: "linking".into(),
        instance_id: owner.instance_id().into(),
        driver: owner.kind(),
        hash: hash.clone(),
        info_hash_v2: meta.info_hash_v2_hex.clone(),
        marker,
        root: link_root.to_path_buf(),
        remote_root: Some(remote.clone()),
        sources: sources.to_vec(),
        created_links: Vec::new(),
        preexisting_links: Vec::new(),
        partial,
        resume_requested: resume && !partial,
        link_type,
        remote_id: None,
        target_added_at: None,
        link_proof: None,
        recheck_started_at: None,
        poll_attempts: 0,
        torrent_sha256: Some(torrent_sha256),
        staged_torrent_path: Some(staged_torrent_path.clone()),
        is_private: meta.is_private,
        tracker_domain,
        source_owner,
        source_info_hash,
        source_category: None,
        category: req.category.clone(),
        hold_reason: None,
    };
    if let Err(err) = CrossSeedReceipt::reserve_fresh(&engine.db, &receipt).await {
        cleanup_staged_torrent_file(Some(&staged_torrent_path));
        return Err(err);
    }

    let before = snapshot(sources)?;
    let root = link_root.to_owned();
    let chosen = sources.to_vec();
    let targets_c = targets.clone();
    let worker_permit = Arc::clone(&preparation);
    let linked_set = match tokio::task::spawn_blocking(move || {
        let _permit = worker_permit;
        matcher::link_matched_files_preserving_existing(&root, &chosen, &targets_c, link_type)
    })
    .await
    {
        Ok(Ok(set)) => set,
        Ok(Err(err)) => {
            let _ = receipt.advance_stage(&engine.db, "rejected").await;
            return Err(err);
        }
        Err(_) => {
            let _ = receipt.advance_stage(&engine.db, "rejected").await;
            return Err(hold("link task interrupted"));
        }
    };
    let remove_root_on_rollback = !root_existed && linked_set.preexisting.is_empty();
    let created_set: HashSet<&PathBuf> = linked_set.created.iter().collect();

    let proof = match snapshot(&linked) {
        Ok(p) => p,
        Err(err) => {
            matcher::rollback_links(&linked_set.created, link_root, remove_root_on_rollback);
            let _ = receipt.advance_stage(&engine.db, "rejected").await;
            return Err(err);
        }
    };
    let live_sources = match snapshot(sources) {
        Ok(l) => l,
        Err(err) => {
            matcher::rollback_links(&linked_set.created, link_root, remove_root_on_rollback);
            let _ = receipt.advance_stage(&engine.db, "rejected").await;
            return Err(err);
        }
    };

    for (((source, linked_id), live), dest_opt) in
        before.iter().zip(&proof).zip(&live_sources).zip(&linked)
    {
        if let (Some(source), Some(dest)) = (source, dest_opt) {
            let mut original = source.clone();
            if created_set.contains(dest) && link_type == CrossSeedLinkType::HardlinkStrict {
                original.nlink += 1;
            }
            if link_type == CrossSeedLinkType::HardlinkStrict
                && linked_id.as_ref() != Some(&original)
            {
                matcher::rollback_links(&linked_set.created, link_root, remove_root_on_rollback);
                let _ = receipt.advance_stage(&engine.db, "rejected").await;
                return Err(hold("link identity changed"));
            }
            if live.as_ref() != Some(&original) {
                matcher::rollback_links(&linked_set.created, link_root, remove_root_on_rollback);
                let _ = receipt.advance_stage(&engine.db, "rejected").await;
                return Err(hold("source changed while linking"));
            }
        }
    }

    req.instance_id = Some(owner.instance_id().into());
    req.save_path = Some(remote.clone());
    req.tags.push(receipt.marker.clone());
    req.paused = true;
    req.skip_hash_check = false;
    let mut submitting = receipt.clone();
    submitting.stage = "submitting".into();
    submitting.created_links = linked_set.created.clone();
    submitting.preexisting_links = linked_set.preexisting.clone();
    submitting.link_proof = Some(proof.clone());

    // Hold preserving already-created links and staged torrent when the gate refuses or owner drifts.
    let submission =
        revalidate_boundary_or_hold(engine, &mut receipt, ReversibleBoundary::Add, true).await?;
    if owner
        .removal_inventory(false)
        .await?
        .iter()
        .any(|t| transfer_matches_meta(t, meta))
    {
        let msg = "target already owns this hash before submission";
        let _ = receipt.mark_held(&engine.db, msg).await;
        return Err(hold(msg));
    }

    if let Err(err) = receipt.cas_update(&engine.db, submitting).await {
        matcher::rollback_links(&linked_set.created, link_root, remove_root_on_rollback);
        return Err(err);
    }

    if let Err(TransferSubmissionError::Rejected(_)) = owner.add_bound_transfer(req).await {
        if snapshot(&linked)? == proof
            && owner
                .removal_inventory(false)
                .await?
                .iter()
                .all(|t| !transfer_matches_meta(t, meta))
        {
            matcher::rollback_links(&linked_set.created, link_root, remove_root_on_rollback);
            receipt.advance_stage(&engine.db, "rejected").await?;
        }
        return Err(hold("client rejected submission"));
    }

    drop(submission);
    drop(preparation);
    poll_and_finalize(
        engine,
        owner,
        meta,
        &mut receipt,
        link_root,
        &remote,
        &linked,
        &proof,
    )
    .await
}

/// Reconcile an interrupted or long-running cross-seed receipt (`linking`, `submitting`,
/// `rechecking`, or `checking_seen`) without duplicating adds or recheck commands.
pub(super) async fn reconcile(
    engine: &CrossSeedEngine,
    meta: &TorrentMetainfo,
    torrent_bytes: &[u8],
    category: String,
    tracker: String,
) -> Result<InjectionOutcome> {
    let hash = &meta.info_hash_v1_hex;
    let mut receipt = CrossSeedReceipt::load(&engine.db, hash)
        .await?
        .ok_or_else(|| hold("no pending cross-seed receipt for hash"))?;
    if !receipt.hash.eq_ignore_ascii_case(hash)
        || receipt.info_hash_v2.as_ref().is_some_and(|saved_v2| {
            meta.info_hash_v2_hex
                .as_ref()
                .is_none_or(|v2| !saved_v2.eq_ignore_ascii_case(v2))
        })
    {
        return Err(hold("cross-seed receipt hash mismatch"));
    }
    if !is_pending_stage(&receipt.stage) {
        return Err(hold(
            "cross-seed receipt is terminal or requires inspection",
        ));
    }
    let tracker = if receipt.tracker_domain.trim().is_empty() {
        tracker
    } else {
        receipt.tracker_domain.clone()
    };
    let category = receipt
        .category
        .clone()
        .filter(|c| !c.trim().is_empty())
        .unwrap_or(category);

    let entry_boundary = match receipt.stage.as_str() {
        "linking" => ReversibleBoundary::Add,
        "submitting" => ReversibleBoundary::Recheck,
        _ => ReversibleBoundary::Resume,
    };
    let (_, permit) =
        revalidate_boundary_or_hold(engine, &mut receipt, entry_boundary, true).await?;
    let recovery = Arc::new(permit);
    validate_metainfo_and_link_type(meta, &receipt.sources, receipt.link_type)?;

    let owner = engine
        .transfers
        .backend_for_instance(&receipt.instance_id)
        .await
        .ok_or_else(|| hold("cross-seed target instance unavailable"))?;
    let owner = owner.as_ref();
    if owner.kind() != receipt.driver
        || !owner
            .instance_id()
            .eq_ignore_ascii_case(&receipt.instance_id)
    {
        return Err(hold("cross-seed target instance identity changed"));
    }
    verify_client_support(owner, meta).await?;

    let link_root = receipt.root.clone();
    let remote = owner.translate_local_to_remote(&link_root)?;
    if receipt
        .remote_root
        .as_ref()
        .is_some_and(|saved| saved != &remote)
    {
        return Err(hold("cross-seed remote mapping changed"));
    }
    validate_paths_common(
        owner,
        Some(&category),
        &link_root,
        &remote,
        &receipt.sources,
    )?;

    let targets = meta.resolved_file_paths(&link_root);
    let linked: Vec<_> = targets
        .iter()
        .zip(&receipt.sources)
        .map(|((dest, _), src)| src.as_ref().map(|_| dest.clone()))
        .collect();
    let partial = has_partial_missing_content(meta, &receipt.sources);
    if partial != receipt.partial {
        return Err(hold("cross-seed partial state changed"));
    }

    let proof = if receipt.stage == "linking" {
        if owner
            .removal_inventory(false)
            .await?
            .iter()
            .any(|t| transfer_matches_meta(t, meta))
        {
            return Err(hold("target already owns this hash"));
        }
        let root_existed = link_root.try_exists()?;
        let root_clone = link_root.clone();
        let sources_clone = receipt.sources.clone();
        let link_type = receipt.link_type;
        let worker_permit = Arc::clone(&recovery);
        let (linked_set, recovered_proof) = tokio::task::spawn_blocking(move || {
            let _permit = worker_permit;
            recover_interrupted_links(&root_clone, &sources_clone, &targets, link_type)
        })
        .await
        .map_err(|_| hold("link recovery interrupted"))??;
        let remove_root_on_rollback = !root_existed && linked_set.preexisting.is_empty();

        let _submission =
            revalidate_boundary_or_hold(engine, &mut receipt, ReversibleBoundary::Add, true)
                .await?;

        let mut tags = vec!["cross-seed".to_string(), tracker.clone()];
        if partial {
            tags.push("cross-seed-partial".to_string());
        }
        tags.push(receipt.marker.clone());
        let initial_file_priorities = if partial {
            Some(build_partial_file_priorities(&receipt.sources))
        } else {
            None
        };
        let mut req =
            AddTransferRequest::from_source(TransferSource::TorrentBytes(torrent_bytes.to_vec()));
        req.instance_id = Some(owner.instance_id().into());
        req.preferred_backend_name = Some(owner.instance_id().into());
        req.save_path = Some(remote.clone());
        req.category = Some(category);
        req.tags = tags;
        req.paused = true;
        req.skip_hash_check = false;
        req.tracker_hint = Some(tracker);
        req.auto_tmm = Some(false);
        req.content_layout = Some(TransferContentLayout::Original);
        req.initial_file_priorities = initial_file_priorities;

        let prepared = match engine.transfers.prepare_transfer(&req).await {
            Ok(p) => p,
            Err(err) => {
                matcher::rollback_links(&linked_set.created, &link_root, remove_root_on_rollback);
                return Err(err);
            }
        };
        if prepared.kind() != receipt.driver
            || !prepared
                .instance_id()
                .eq_ignore_ascii_case(&receipt.instance_id)
        {
            matcher::rollback_links(&linked_set.created, &link_root, remove_root_on_rollback);
            return Err(hold(
                "prepare_transfer selected a different instance during recovery",
            ));
        }

        let mut submitting = receipt.clone();
        submitting.stage = "submitting".into();
        submitting.remote_root = Some(remote.clone());
        submitting.created_links = linked_set.created.clone();
        submitting.preexisting_links = linked_set.preexisting.clone();
        submitting.link_proof = Some(recovered_proof.clone());
        if let Err(err) = receipt.cas_update(&engine.db, submitting).await {
            matcher::rollback_links(&linked_set.created, &link_root, remove_root_on_rollback);
            return Err(err);
        }

        if let Err(TransferSubmissionError::Rejected(_)) = owner.add_bound_transfer(req).await {
            if snapshot(&linked)? == recovered_proof
                && owner
                    .removal_inventory(false)
                    .await?
                    .iter()
                    .all(|t| !transfer_matches_meta(t, meta))
            {
                matcher::rollback_links(&linked_set.created, &link_root, remove_root_on_rollback);
                receipt.advance_stage(&engine.db, "rejected").await?;
            }
            return Err(hold("client rejected submission"));
        }
        recovered_proof
    } else {
        let saved_proof = receipt
            .link_proof
            .clone()
            .ok_or_else(|| hold("missing link proof on receipt"))?;
        if saved_proof.len() != linked.len() || snapshot(&linked)? != saved_proof {
            return Err(hold("link tree changed before reconciliation"));
        }
        saved_proof
    };

    drop(recovery);
    poll_and_finalize(
        engine,
        owner,
        meta,
        &mut receipt,
        &link_root,
        &remote,
        &linked,
        &proof,
    )
    .await
}

#[test]
fn movie_owner_blocks_reserved_crossseed_links_and_category() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let scope = monarr_core::movie_owner::MovieOwner {
        selection: monarr_core::movie_owner::MovieSelection::Cutoff,
        item_id: "movie".into(),
        root: base.join("library/movie"),
        save_path: base.join("downloads/pilot"),
        category: "reserved".into(),
        instance_id: "client".into(),
        generation: "a".repeat(32),
    };
    let links = base.join("links/hash");
    let files = [Some(base.join("library/other/video.mkv")), None];
    check_movie_scope(&scope, Some("cross-seed"), &links, &links, &files)?;
    assert!(check_movie_scope(&scope, Some("reserved/sub"), &links, &links, &files).is_err());
    for dir in [&scope.root, &scope.save_path] {
        assert!(check_movie_scope(&scope, None, &dir.join("hash"), &links, &files).is_err());
        assert!(check_movie_scope(&scope, None, &links, &dir.join("hash"), &files).is_err());
        let sources = [None, Some(dir.join("video.mkv"))];
        assert!(check_movie_scope(&scope, None, &links, &links, &sources).is_err());
    }
    Ok(())
}
