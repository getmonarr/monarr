//! Shared staging for explicit RSS and YouTube removal. Timers only preview.
//! The original bytes stay on-device. No purge is authorized by a receipt.
use chrono::Utc;
use monarr_core::{MonarrError, Result};
use monarr_db::{
    rusqlite::{self, params, Connection, OptionalExtension},
    Database,
};
use monarr_storage::{FileIdentity, RecycleLocation, StorageEngine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Seek},
    path::{Component, Path, PathBuf},
};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FeedSource {
    Rss,
    YouTube,
}

impl FeedSource {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Rss => "rss",
            Self::YouTube => "youtube",
        }
    }
    fn key(self, id: &str) -> String {
        format!("feed.recycle.intent.v1.{}.{id}", self.as_str())
    }
}

pub(super) fn canonical_receipt_id(
    source: FeedSource,
    item_id: &str,
    file_path: &str,
    media_file_id: Option<&str>,
) -> String {
    let media = media_file_id.unwrap_or("legacy");
    match source {
        FeedSource::Rss => format!("publication.rss.v1.{item_id}:{media}"),
        FeedSource::YouTube => {
            let hash = hex::encode(Sha256::digest(file_path.as_bytes()));
            format!("publication.youtube.v1.{hash}:{media}")
        }
    }
}

pub(super) fn format_revision_id(
    media_file_id: Option<&str>,
    sha256_hex: Option<&str>,
) -> Option<String> {
    match (media_file_id, sha256_hex) {
        (Some(mf), Some(sha)) => Some(format!("{mf}:{sha}")),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BoundRestoreParams {
    pub(super) operation: String,
    pub(super) occurrence_id: String,
    pub(super) receipt_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ParsedFeedAction {
    Simple(String),
    Provenance,
    RestorePreview(BoundRestoreParams),
    Restore(BoundRestoreParams),
}

/// Parses plain feed actions (`download`, `retry`, `queue`, `skip`, `delete_file`, `provenance`)
/// as well as bound restore JSON payloads produced by web/control callers without altering
/// `ControlPlane` trait signatures.
pub(super) fn parse_bound_feed_action(raw: &str) -> Result<ParsedFeedAction> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(MonarrError::Config("feed action cannot be empty".into()));
    }
    if trimmed.starts_with('{') {
        let val: Value = serde_json::from_str(trimmed)
            .map_err(|e| MonarrError::Config(format!("invalid feed action JSON: {e}")))?;
        let obj = val.as_object().ok_or_else(|| {
            MonarrError::Config("feed action JSON payload must be an object".into())
        })?;
        for key in obj.keys() {
            if !matches!(
                key.as_str(),
                "action"
                    | "operation"
                    | "recycle_operation_id"
                    | "occurrence_id"
                    | "expected_occurrence_id"
                    | "receipt_id"
                    | "expected_receipt_id"
            ) {
                return Err(MonarrError::Config(format!(
                    "unexpected field '{key}' in feed action payload"
                )));
            }
        }
        let action = obj
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            .ok_or_else(|| MonarrError::Config("missing 'action' in feed action payload".into()))?
            .to_ascii_lowercase();

        if matches!(action.as_str(), "restore_preview" | "restore") {
            let field = |k1: &str, k2: &str, label: &str| -> Result<String> {
                obj.get(k1)
                    .or_else(|| obj.get(k2))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                    .map(ToOwned::to_owned)
                    .ok_or_else(|| {
                        MonarrError::Config(format!("'{action}' requires non-empty '{label}'"))
                    })
            };
            let params = BoundRestoreParams {
                operation: field("operation", "recycle_operation_id", "operation")?,
                occurrence_id: field("occurrence_id", "expected_occurrence_id", "occurrence_id")?,
                receipt_id: field("receipt_id", "expected_receipt_id", "receipt_id")?,
            };
            return Ok(if action == "restore_preview" {
                ParsedFeedAction::RestorePreview(params)
            } else {
                ParsedFeedAction::Restore(params)
            });
        }
        if obj.keys().any(|k| k != "action") {
            return Err(MonarrError::Config(format!(
                "unexpected restore fields for '{action}' action"
            )));
        }
        if action == "provenance" {
            return Ok(ParsedFeedAction::Provenance);
        }
        return Ok(ParsedFeedAction::Simple(action));
    }

    let action = trimmed.to_ascii_lowercase();
    match action.as_str() {
        "provenance" => Ok(ParsedFeedAction::Provenance),
        "restore_preview" | "restore" => Err(MonarrError::Config(format!(
            "'{action}' requires bound operation, occurrence_id, and receipt_id"
        ))),
        _ => Ok(ParsedFeedAction::Simple(action)),
    }
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct RecycleCommitSummary {
    pub(super) operation: String,
    pub(super) recycle_operation_id: String,
    pub(super) source: String,
    pub(super) item_id: String,
    pub(super) occurrence_id: String,
    pub(super) receipt_id: String,
    pub(super) catalog_item_id: Option<String>,
    pub(super) media_file_id: Option<String>,
    pub(super) revision_id: Option<String>,
    pub(super) sha256_hex: String,
    pub(super) stat_token: Option<String>,
    pub(super) path: String,
    pub(super) files: Vec<String>,
}

#[derive(Clone, Debug)]
pub(super) struct RecycleProvenanceRecord {
    pub(super) committed_operation_id: Option<String>,
    pub(super) restored_operation_id: Option<String>,
    pub(super) occurrence_id: Option<String>,
    pub(super) receipt_id: Option<String>,
    pub(super) catalog_item_id: Option<String>,
    pub(super) media_file_id: Option<String>,
    pub(super) revision_id: Option<String>,
    pub(super) sha256_hex: Option<String>,
    pub(super) stat_token: Option<String>,
    pub(super) file_path: Option<String>,
}

#[derive(Clone, Debug)]
pub(super) struct RestoreBinding<'a> {
    pub(super) expected_source: FeedSource,
    pub(super) expected_item_id: &'a str,
    pub(super) expected_occurrence_id: &'a str,
    pub(super) expected_receipt_id: &'a str,
    pub(super) allowed_roots: &'a [PathBuf],
}

#[derive(Debug)]
pub(super) enum FeedRemovalError {
    Skipped(MonarrError),
    CommitFailed(MonarrError),
}

impl FeedRemovalError {
    pub(super) fn into_error(self) -> MonarrError {
        match self {
            Self::Skipped(e) | Self::CommitFailed(e) => e,
        }
    }
}

fn sql(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}
fn held() -> MonarrError {
    MonarrError::Policy("feed owner, path or revision changed or shared".into())
}
fn unavailable() -> MonarrError {
    MonarrError::Storage("feed output or root unavailable, row retained".into())
}

#[derive(Clone, Serialize, Deserialize)]
struct Movement {
    original: PathBuf,
    staged: PathBuf,
    identity: FileIdentity,
    sha256: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PlaylistOccurrenceRef {
    account: String,
    provider: String,
    source: String,
    occurrence_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    source: FeedSource,
    item: String,
    path: String,
    media: Option<String>,
    owner: Option<String>,
    reason: String,
    operation: Uuid,
    parent: (u64, u64),
    files: Vec<Movement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    occurrence_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    receipt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revision_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stat_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rss_feed_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    youtube_channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    youtube_playlist_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    playlist_occurrence: Option<PlaylistOccurrenceRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quality_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    score: Option<i64>,
}

fn digest(mut file: &File, size: u64) -> Result<Vec<u8>> {
    file.rewind()?;
    let mut hash = Sha256::new();
    let mut reader = file.take(size.saturating_add(1));
    let mut copied = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        copied = copied.saturating_add(n as u64);
    }
    if copied != size {
        return Err(held());
    }
    Ok(hash.finalize().to_vec())
}

fn resolve(root: &Path, path: &Path) -> Result<(PathBuf, PathBuf, (u64, u64))> {
    if !root.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err(unavailable());
    }
    let canonical = root.canonicalize().map_err(|_| unavailable())?;
    let rel = path
        .strip_prefix(root)
        .or_else(|_| path.strip_prefix(&canonical))
        .map_err(|_| held())?;
    if rel.file_name().is_none()
        || rel
            .components()
            .any(|c| !matches!(c,Component::Normal(p) if p!=".monarr-recycle"))
    {
        return Err(held());
    }
    let name = canonical.join(rel);
    let parent = name.parent().ok_or_else(held)?;
    // Storage reopens each component without following links at every move.
    if parent.canonicalize().map_err(|_| unavailable())? != parent {
        return Err(held());
    }
    let meta = parent.symlink_metadata().map_err(|_| unavailable())?;
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let identity = (0, 0);
    Ok((canonical, name, identity))
}

fn companion(stem: &str, name: &str) -> bool {
    let Some(rest) = name.strip_prefix(stem) else {
        return false;
    };
    if matches!(rest, ".nfo" | "-thumb.jpg") {
        return true;
    }
    let Some((lang, ext)) = rest.strip_prefix('.').and_then(|r| r.split_once('.')) else {
        return false;
    };
    matches!(ext, "vtt" | "srt")
        && (1..=5).contains(&lang.len())
        && lang
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

fn lock_file(original: PathBuf, staged: PathBuf) -> Result<(Movement, File)> {
    if !original.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err(unavailable());
    }
    let identity = StorageEngine::inspect_file(&original)?;
    if identity.nlink != 1 || identity.ino == 0 {
        return Err(held());
    }
    let lock = StorageEngine::lock_recycle_pair(&original, &staged, &identity)?;
    let sha256 = digest(&lock, identity.size_bytes)?;
    Ok((
        Movement {
            original,
            staged,
            identity,
            sha256,
        },
        lock,
    ))
}

impl Receipt {
    fn new(
        source: FeedSource,
        item: String,
        path: String,
        media: Option<String>,
        owner: Option<String>,
        reason: String,
        parent: (u64, u64),
    ) -> Self {
        Self {
            source,
            item,
            path,
            media,
            owner,
            reason,
            operation: Uuid::new_v4(),
            parent,
            files: Vec::new(),
            occurrence_id: None,
            receipt_id: None,
            revision_id: None,
            stat_token: None,
            rss_feed_id: None,
            youtube_channel_id: None,
            youtube_playlist_id: None,
            playlist_occurrence: None,
            quality_label: None,
            score: None,
        }
    }
    fn key(&self) -> String {
        self.source.key(&self.item)
    }
    fn json(&self) -> Result<String> {
        serde_json::to_string(self).map_err(|e| MonarrError::Internal(e.to_string()))
    }
    fn destination(&self, root: &Path, index: usize) -> PathBuf {
        root.join(".monarr-recycle")
            .join(format!("{}-{index}", self.operation))
    }
    fn collect(&mut self, root: &Path, original: PathBuf) -> Result<Vec<File>> {
        let (main, lock) = lock_file(original.clone(), self.destination(root, 0))?;
        self.files.push(main);
        let mut locks = vec![lock];
        if let Some(stem) = original.file_stem().and_then(|s| s.to_str()) {
            for entry in fs::read_dir(original.parent().ok_or_else(held)?)? {
                let entry = entry?;
                if entry.path() != original
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(|n| companion(stem, n))
                {
                    if self.files.len() >= 128 {
                        return Err(held());
                    }
                    if let Ok((side, lock)) =
                        lock_file(entry.path(), self.destination(root, self.files.len()))
                    {
                        self.files.push(side);
                        locks.push(lock);
                    }
                }
            }
        }
        Ok(locks)
    }

    // Recheck all rows at the transaction boundary. The path supplied by the
    // feed may use a platform alias for the canonical library root.
    fn check_owner(&self, conn: &Connection) -> Result<()> {
        let main = &self.files[0];
        let ident = &main.identity;
        let resolved = main.original.to_string_lossy();
        let ok: bool = conn.query_row(
            "WITH refs(kind,id,status,path,media) AS (
              SELECT 'rss',id,status,file_path,media_file_id FROM rss_feed_items
               WHERE status!='deleted' AND (file_path IN (?1,?2) OR media_file_id=?3)
              UNION ALL
              SELECT 'youtube',video_id,status,file_path,media_file_id FROM youtube_videos
               WHERE status!='deleted' AND (file_path IN (?1,?2) OR media_file_id=?3)
             )
             SELECT count(*)=1 AND count(CASE WHEN kind=?4 AND id=?5 AND status='downloaded'
                       AND path=?1 AND media IS ?3 THEN 1 END)=1
                AND NOT EXISTS(SELECT 1 FROM media_files WHERE id IS NOT ?3 AND (path IN (?1,?2) OR (dev=?6 AND ino=?7)))
                AND NOT EXISTS(SELECT 1 FROM subtitle_tracks WHERE path IN (?1,?2))
                AND NOT EXISTS(SELECT 1 FROM catalog_artwork WHERE source='sidecar' AND source_ref IN (?1,?2))
                AND NOT EXISTS(SELECT 1 FROM inode_index WHERE (dev=?6 AND ino=?7 AND path NOT IN (?1,?2))
                    OR (path IN (?1,?2) AND (dev!=?6 OR ino!=?7 OR nlink!=1)))
                AND (?3 IS NULL OR EXISTS (
                    SELECT 1 FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
                     JOIN media_file_revisions r ON f.id=r.media_file_id
                     WHERE f.id=?3 AND f.path=?1 AND c.id=?8 AND f.superseded=0
                      AND lower(trim(c.kind))='channel_feed'
                      AND ((?4='rss' AND EXISTS(
                        SELECT 1 FROM rss_feed_items i JOIN rss_feeds a ON a.id=i.feed_id
                         WHERE i.id=?5 AND a.catalog_item_id=c.id))
                      OR (?4='youtube' AND EXISTS(
                        SELECT 1 FROM youtube_videos v LEFT JOIN youtube_channels a ON a.channel_id=v.channel_id
                         WHERE v.video_id=?5 AND (a.catalog_item_id=c.id OR (v.channel_id IS NULL AND c.id='yt-adhoc')))))
                      AND f.dev=?6 AND f.ino=?7 AND f.size_bytes=?9 AND r.sha256=?10))
             FROM refs",
            params![self.path,resolved,self.media,self.source.as_str(),self.item,ident.dev as i64,ident.ino as i64,self.owner,ident.size_bytes,main.sha256],|r|r.get(0)).map_err(sql)?;
        if !ok {
            return Err(held());
        }
        Ok(())
    }

    fn companion_free(&self, conn: &Connection, side: &Movement) -> Result<bool> {
        let raw = Path::new(&self.path);
        let canonical = &self.files[0].original;
        let mut roots = vec![raw];
        if raw != canonical {
            roots.push(canonical);
        }
        for main in roots {
            let candidate = main.with_file_name(side.original.file_name().ok_or_else(held)?);
            let stem = main.with_extension("");
            // Match the exact path and any other media file with this stem.
            // A registered subtitle or artwork remains owned by its catalog.
            let occupied: bool = conn
                .query_row(
                    "WITH live(path) AS (
                    SELECT path FROM media_files
                    UNION ALL SELECT file_path FROM rss_feed_items WHERE status!='deleted'
                    UNION ALL SELECT file_path FROM youtube_videos WHERE status!='deleted'
                )
                SELECT EXISTS(SELECT 1 FROM live WHERE path=?1 OR
                    (path NOT IN (?2,?3) AND substr(path,1,length(?4)+1)=?4||'.'
                     AND instr(substr(path,length(?4)+2),'.')=0))
                OR EXISTS(SELECT 1 FROM subtitle_tracks WHERE path=?1)
                OR EXISTS(SELECT 1 FROM catalog_artwork WHERE source='sidecar' AND source_ref=?1)
                OR EXISTS(SELECT 1 FROM inode_index WHERE path=?1 OR (dev=?5 AND ino=?6))",
                    params![
                        candidate.to_string_lossy(),
                        self.path,
                        canonical.to_string_lossy(),
                        stem.to_string_lossy(),
                        side.identity.dev as i64,
                        side.identity.ino as i64
                    ],
                    |r| r.get(0),
                )
                .map_err(sql)?;
            if occupied {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn capture_provenance(&mut self, conn: &Connection) -> Result<()> {
        let sha_hex = hex::encode(&self.files[0].sha256);
        self.receipt_id = Some(canonical_receipt_id(
            self.source,
            &self.item,
            &self.path,
            self.media.as_deref(),
        ));
        if let Some(mid) = &self.media {
            let rev: Option<(String, String)> = conn
                .query_row(
                    "SELECT lower(hex(sha256)), stat_token FROM media_file_revisions WHERE media_file_id = ?1",
                    params![mid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(sql)?;
            let (rev_sha, stat_tok) = rev.unwrap_or_else(|| (sha_hex.clone(), String::new()));
            self.revision_id = format_revision_id(Some(mid.as_str()), Some(&rev_sha));
            self.stat_token = Some(stat_tok);
            if let Ok(Some((ql, sc))) = conn
                .query_row(
                    "SELECT quality_label, score FROM media_files WHERE id = ?1",
                    params![mid],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
            {
                if !ql.is_empty() {
                    self.quality_label = Some(ql);
                }
                self.score = Some(sc);
            }
        } else {
            self.revision_id = format_revision_id(Some("legacy"), Some(&sha_hex));
            self.stat_token = None;
        }

        match self.source {
            FeedSource::Rss => {
                let feed_id: String = conn
                    .query_row(
                        "SELECT feed_id FROM rss_feed_items WHERE id = ?1",
                        params![self.item],
                        |r| r.get(0),
                    )
                    .map_err(sql)?;
                self.occurrence_id = Some(format!("{feed_id}:{}", self.item));
                self.rss_feed_id = Some(feed_id);
                self.youtube_channel_id = None;
                self.youtube_playlist_id = None;
                self.playlist_occurrence = None;
            }
            FeedSource::YouTube => {
                let (channel_id, playlist_id): (Option<String>, Option<String>) = conn
                    .query_row(
                        "SELECT v.channel_id, c.playlist_id
                         FROM youtube_videos v
                         LEFT JOIN youtube_channels c ON c.channel_id = v.channel_id
                         WHERE v.video_id = ?1",
                        params![self.item],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(sql)?;
                let occ: Option<PlaylistOccurrenceRef> = conn
                    .query_row(
                        "SELECT account, provider, source, occurrence_id
                         FROM playlist_occurrences
                         WHERE video_id = ?1
                           AND position IS NOT NULL
                           AND (?2 IS NULL OR source = ?2)
                         ORDER BY position ASC, occurrence_id ASC
                         LIMIT 1",
                        params![self.item, playlist_id],
                        |r| {
                            Ok(PlaylistOccurrenceRef {
                                account: r.get(0)?,
                                provider: r.get(1)?,
                                source: r.get(2)?,
                                occurrence_id: r.get(3)?,
                            })
                        },
                    )
                    .optional()
                    .map_err(sql)?;
                self.occurrence_id = Some(
                    occ.as_ref()
                        .map(|o| o.occurrence_id.clone())
                        .unwrap_or_else(|| {
                            format!(
                                "youtube:{}:{}",
                                channel_id.as_deref().unwrap_or("adhoc"),
                                self.item
                            )
                        }),
                );
                self.rss_feed_id = None;
                self.youtube_channel_id = channel_id;
                self.youtube_playlist_id = playlist_id;
                self.playlist_occurrence = occ;
            }
        }
        Ok(())
    }

    fn effective_occurrence_id(&self) -> Option<String> {
        if let Some(ref occ) = self.occurrence_id {
            return Some(occ.clone());
        }
        if let Some(ref pl_occ) = self.playlist_occurrence {
            return Some(pl_occ.occurrence_id.clone());
        }
        match self.source {
            FeedSource::Rss => self
                .rss_feed_id
                .as_ref()
                .map(|fid| format!("{fid}:{}", self.item)),
            FeedSource::YouTube => Some(format!(
                "youtube:{}:{}",
                self.youtube_channel_id.as_deref().unwrap_or("adhoc"),
                self.item
            )),
        }
    }

    fn effective_receipt_id(&self) -> String {
        self.receipt_id.clone().unwrap_or_else(|| {
            canonical_receipt_id(self.source, &self.item, &self.path, self.media.as_deref())
        })
    }

    fn effective_sha256_hex(&self) -> String {
        self.files
            .first()
            .map(|m| hex::encode(&m.sha256))
            .unwrap_or_default()
    }

    fn effective_revision_id(&self) -> Option<String> {
        if let Some(ref rev) = self.revision_id {
            return Some(rev.clone());
        }
        let sha = self.effective_sha256_hex();
        (!sha.is_empty()).then(|| format!("{}:{sha}", self.media.as_deref().unwrap_or("legacy")))
    }

    fn summary(&self) -> RecycleCommitSummary {
        let op = self.operation.to_string();
        RecycleCommitSummary {
            operation: op.clone(),
            recycle_operation_id: op,
            source: self.source.as_str().to_string(),
            item_id: self.item.clone(),
            occurrence_id: self.effective_occurrence_id().unwrap_or_default(),
            receipt_id: self.effective_receipt_id(),
            catalog_item_id: self.owner.clone(),
            media_file_id: self.media.clone(),
            revision_id: self.effective_revision_id(),
            sha256_hex: self.effective_sha256_hex(),
            stat_token: self.stat_token.clone(),
            path: self.path.clone(),
            files: self
                .files
                .iter()
                .map(|m| m.original.to_string_lossy().to_string())
                .collect(),
        }
    }

    fn reserve(mut self, conn: &mut Connection) -> Result<Self> {
        let tx = conn.transaction().map_err(sql)?;
        self.check_owner(&tx)?;
        self.capture_provenance(&tx)?;
        for i in (1..self.files.len()).rev() {
            if !self.companion_free(&tx, &self.files[i])? {
                self.files.remove(i);
            }
        }
        let changed=tx.execute(
            "INSERT INTO kv_settings(key,value_json,updated_at) VALUES (?1,?2,?3) ON CONFLICT(key) DO NOTHING",
            params![self.key(),self.json()?,Utc::now().to_rfc3339()]).map_err(sql)?;
        if changed != 1 {
            return Err(held());
        }
        tx.commit().map_err(sql)?;
        Ok(self)
    }

    fn settle(&self, conn: &mut Connection, committed: bool) -> Result<()> {
        let tx = conn.transaction().map_err(sql)?;
        let state = if committed { "committed" } else { "restored" };
        let changed = tx
            .execute(
                "UPDATE kv_settings SET key=?1,updated_at=?2 WHERE key=?3 AND value_json=?4",
                params![
                    format!("feed.recycle.{state}.v1.{}", self.operation),
                    Utc::now().to_rfc3339(),
                    self.key(),
                    self.json()?
                ],
            )
            .map_err(sql)?;
        if changed != 1 {
            return Err(held());
        }
        if committed {
            self.check_owner(&tx)?;
            for side in self.files.iter().skip(1) {
                if !self.companion_free(&tx, side)? {
                    return Err(held());
                }
            }
            let update = match self.source {
                FeedSource::Rss => "UPDATE rss_feed_items SET status='deleted', skip_reason=?2, error_message=NULL,
                  file_path=NULL,media_file_id=NULL,updated_at=?3 WHERE id=?1 AND status='downloaded' AND file_path=?4 AND media_file_id IS ?5",
                FeedSource::YouTube => "UPDATE youtube_videos SET status='deleted', skip_reason=?2, error_message=NULL,
                  file_path=NULL,media_file_id=NULL,updated_at=?3 WHERE video_id=?1 AND status='downloaded' AND file_path=?4 AND media_file_id IS ?5",
            };
            if tx
                .execute(
                    update,
                    params![
                        self.item,
                        self.reason,
                        Utc::now().to_rfc3339(),
                        self.path,
                        self.media
                    ],
                )
                .map_err(sql)?
                != 1
            {
                return Err(held());
            }
            if let Some(mid) = &self.media {
                if tx
                    .execute(
                        "DELETE FROM media_files WHERE id=?1 AND path=?2 AND superseded=0",
                        params![mid, self.path],
                    )
                    .map_err(sql)?
                    != 1
                {
                    return Err(held());
                }
            }
            let main = &self.files[0];
            tx.execute(
                "DELETE FROM inode_index WHERE path IN (?1,?2) AND dev=?3 AND ino=?4",
                params![
                    self.path,
                    main.original.to_string_lossy(),
                    main.identity.dev as i64,
                    main.identity.ino as i64
                ],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)
    }

    fn move_files(&self, restore: bool) -> Result<()> {
        for i in 0..self.files.len() {
            let m = &self.files[if restore { self.files.len() - 1 - i } else { i }];
            let location = if restore {
                StorageEngine::restore_recycled_file(
                    &m.original,
                    &m.staged,
                    &m.identity,
                    Some(self.parent),
                )?
            } else {
                StorageEngine::recycle_file_under_parent(
                    &m.original,
                    &m.staged,
                    &m.identity,
                    Some(self.parent),
                    true,
                )?
            };
            if (location == RecycleLocation::Original) != restore {
                return Err(held());
            }
        }
        Ok(())
    }

    fn relock(&self, root: &Path, main: &Path) -> Result<Vec<File>> {
        if self.files.is_empty() || self.files.len() > 128 || self.files[0].original != main {
            return Err(held());
        }
        let stem = main.file_stem().and_then(|n| n.to_str()).ok_or_else(held)?;
        let mut locks = Vec::new();
        for (i, m) in self.files.iter().enumerate() {
            if m.original.parent() != main.parent()
                || m.identity.nlink != 1
                || (i > 0
                    && !m
                        .original
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| companion(stem, n)))
                || !(i..128).any(|k| m.staged == self.destination(root, k))
            {
                return Err(held());
            }
            let lock = StorageEngine::lock_recycle_pair(&m.original, &m.staged, &m.identity)?;
            if digest(&lock, m.identity.size_bytes)? != m.sha256 {
                return Err(held());
            }
            locks.push(lock);
        }
        Ok(locks)
    }

    fn check_restore_ready(&self, conn: &Connection, resolved_original: &Path) -> Result<()> {
        if self.files.is_empty()
            || (self.media.is_some()
                && self
                    .owner
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty))
        {
            return Err(held());
        }
        let main = &self.files[0];
        let ident = &main.identity;
        let resolved = resolved_original.to_string_lossy();
        let committed_key = format!("feed.recycle.committed.v1.{}", self.operation);
        let restored_key = format!("feed.recycle.restored.v1.{}", self.operation);
        let expected_json = self.json()?;

        let state_ok: bool = conn
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1)
                    AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key=?2)
                    AND EXISTS(SELECT 1 FROM kv_settings WHERE key=?3 AND value_json=?4)",
                params![self.key(), restored_key, committed_key, expected_json],
                |r| r.get(0),
            )
            .map_err(sql)?;
        if !state_ok {
            return Err(held());
        }

        let owner_deleted_ok: bool = match self.source {
            FeedSource::Rss => conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM rss_feed_items i
                    JOIN rss_feeds a ON a.id = i.feed_id
                    LEFT JOIN catalog_items c ON c.id = a.catalog_item_id
                    WHERE i.id = ?1 AND i.status = 'deleted'
                      AND i.file_path IS NULL AND i.media_file_id IS NULL
                      AND (?2 IS NULL OR (c.id = ?2 AND lower(trim(c.kind)) = 'channel_feed'))
                      AND (?3 IS NULL OR i.feed_id = ?3)
                      AND NOT EXISTS (
                          SELECT 1 FROM rss_feed_items sib
                          WHERE sib.feed_id = i.feed_id
                            AND sib.id != i.id
                            AND length(trim(i.item_guid)) > 0
                            AND sib.item_guid = i.item_guid
                            AND sib.status != 'deleted'
                      )
                )",
                params![self.item, self.owner, self.rss_feed_id],
                |r| r.get(0),
            ),
            FeedSource::YouTube => {
                let video_row_ok: bool = conn.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM youtube_videos v
                        LEFT JOIN youtube_channels a ON a.channel_id = v.channel_id
                        LEFT JOIN catalog_items c ON c.id = ?2
                        WHERE v.video_id = ?1 AND v.status = 'deleted'
                          AND v.file_path IS NULL AND v.media_file_id IS NULL
                          AND (?3 IS NULL OR v.channel_id IS ?3)
                          AND (?4 IS NULL OR (a.playlist_id = ?4))
                          AND (?2 IS NULL OR (
                              c.id IS NOT NULL AND lower(trim(c.kind)) = 'channel_feed'
                              AND (a.catalog_item_id = c.id OR (v.channel_id IS NULL AND c.id = 'yt-adhoc'))
                          ))
                    )",
                    params![
                        self.item,
                        self.owner,
                        self.youtube_channel_id,
                        self.youtube_playlist_id
                    ],
                    |r| r.get(0),
                ).map_err(sql)?;
                let occ_ok: bool = if let Some(ref occ) = self.playlist_occurrence {
                    conn.query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM playlist_occurrences
                            WHERE account = ?1 AND provider = ?2 AND source = ?3
                              AND occurrence_id = ?4 AND video_id = ?5 AND position IS NOT NULL
                        )",
                        params![
                            occ.account,
                            occ.provider,
                            occ.source,
                            occ.occurrence_id,
                            self.item
                        ],
                        |r| r.get(0),
                    )
                    .map_err(sql)?
                } else {
                    true
                };
                Ok(video_row_ok && occ_ok)
            }
        }
        .map_err(sql)?;
        if !owner_deleted_ok {
            return Err(held());
        }

        let rss_pub_key = super::feeds::rss_publication_key(&self.item);
        let yt_pub_raw_key = format!(
            "publication.youtube.v1.{}",
            hex::encode(Sha256::digest(self.path.as_bytes()))
        );
        let yt_pub_res_key = format!(
            "publication.youtube.v1.{}",
            hex::encode(Sha256::digest(resolved.as_bytes()))
        );

        let conflict_free: bool = conn
            .query_row(
                "SELECT
                    NOT EXISTS(
                        SELECT 1 FROM rss_feed_items
                        WHERE status != 'deleted' AND (file_path IN (?1,?2) OR media_file_id = ?3)
                    )
                    AND NOT EXISTS(
                        SELECT 1 FROM youtube_videos
                        WHERE status != 'deleted' AND (file_path IN (?1,?2) OR media_file_id = ?3)
                    )
                    AND NOT EXISTS(
                        SELECT 1 FROM media_files
                        WHERE id = ?3 OR path IN (?1,?2) OR (dev = ?4 AND ino = ?5)
                    )
                    AND (?3 IS NULL OR NOT EXISTS(
                        SELECT 1 FROM media_file_revisions WHERE media_file_id = ?3
                    ))
                    AND NOT EXISTS(
                        SELECT 1 FROM kv_settings WHERE key IN (?6, ?7, ?8)
                    )
                    AND NOT EXISTS(
                        SELECT 1 FROM kv_settings
                        WHERE key LIKE 'publication.youtube.v1.%'
                          AND json_extract(value_json, '$.video_id') = ?9
                    )
                    AND NOT EXISTS(
                        SELECT 1 FROM subtitle_tracks WHERE path IN (?1,?2)
                    )
                    AND NOT EXISTS(
                        SELECT 1 FROM catalog_artwork WHERE source = 'sidecar' AND source_ref IN (?1,?2)
                    )
                    AND NOT EXISTS(
                        SELECT 1 FROM inode_index WHERE path IN (?1,?2) OR (dev = ?4 AND ino = ?5)
                    )",
                params![
                    self.path,
                    resolved,
                    self.media,
                    ident.dev as i64,
                    ident.ino as i64,
                    rss_pub_key,
                    yt_pub_raw_key,
                    yt_pub_res_key,
                    self.item,
                ],
                |r| r.get(0),
            )
            .map_err(sql)?;
        if !conflict_free {
            return Err(held());
        }

        for side in self.files.iter().skip(1) {
            if !self.companion_free(conn, side)? {
                return Err(held());
            }
        }
        Ok(())
    }

    fn commit_restore(
        &self,
        conn: &mut Connection,
        resolved_original: &Path,
        stat_token: &str,
    ) -> Result<()> {
        let tx = conn.transaction().map_err(sql)?;
        check_writer_fence_tx(&tx)?;
        self.check_restore_ready(&tx, resolved_original)?;

        let now = Utc::now().to_rfc3339();
        let committed_key = format!("feed.recycle.committed.v1.{}", self.operation);
        let restoring_key = format!("feed.recycle.restoring.v1.{}", self.operation);
        let restored_key = format!("feed.recycle.restored.v1.{}", self.operation);
        let changed = tx
            .execute(
                "UPDATE kv_settings SET key=?1, updated_at=?2 WHERE key=?3 AND value_json=?4",
                params![restored_key, now, committed_key, self.json()?],
            )
            .map_err(sql)?;
        if changed != 1 {
            return Err(held());
        }
        tx.execute(
            "DELETE FROM kv_settings WHERE key=?1",
            params![restoring_key],
        )
        .map_err(sql)?;

        let main = &self.files[0];
        if let Some(mid) = &self.media {
            let (db_quality_label, downloaded_at): (String, Option<String>) = match self.source {
                FeedSource::Rss => {
                    let dl: Option<String> = tx
                        .query_row(
                            "SELECT downloaded_at FROM rss_feed_items WHERE id = ?1",
                            params![self.item],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(sql)?
                        .flatten();
                    (String::new(), dl)
                }
                FeedSource::YouTube => tx
                    .query_row(
                        "SELECT COALESCE(quality_label, ''), downloaded_at FROM youtube_videos WHERE video_id = ?1",
                        params![self.item],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(sql)?
                    .unwrap_or((String::new(), None)),
            };
            let quality_label = self
                .quality_label
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or(db_quality_label);
            let score = self.score.unwrap_or(0);
            let imported_at = downloaded_at.as_deref().unwrap_or(&now);
            tx.execute(
                "INSERT INTO media_files (
                    id, catalog_item_id, path, size_bytes, dev, ino,
                    quality_label, score, source_info_hash, imported_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9)",
                params![
                    mid,
                    self.owner,
                    self.path,
                    main.identity.size_bytes as i64,
                    main.identity.dev as i64,
                    main.identity.ino as i64,
                    quality_label,
                    score,
                    imported_at,
                ],
            )
            .map_err(sql)?;
            tx.execute(
                "INSERT INTO media_file_revisions (media_file_id, sha256, stat_token)
                 VALUES (?1, ?2, ?3)",
                params![mid, main.sha256, stat_token],
            )
            .map_err(sql)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO inode_index (
                path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at
             ) VALUES (?1, ?2, ?3, 1, ?4, NULL, NULL, ?5)",
            params![
                self.path,
                main.identity.dev as i64,
                main.identity.ino as i64,
                main.identity.size_bytes as i64,
                now,
            ],
        )
        .map_err(sql)?;

        let update = match self.source {
            FeedSource::Rss => "UPDATE rss_feed_items
              SET status='downloaded', skip_reason=NULL, error_message=NULL,
                  media_file_id=?2, file_path=?3, file_size_bytes=?4,
                  downloaded_at=COALESCE(downloaded_at, ?5), updated_at=?5
              WHERE id=?1 AND status='deleted' AND file_path IS NULL AND media_file_id IS NULL",
            FeedSource::YouTube => "UPDATE youtube_videos
              SET status='downloaded', skip_reason=NULL, error_message=NULL,
                  media_file_id=?2, file_path=?3, file_size_bytes=?4,
                  downloaded_at=COALESCE(downloaded_at, ?5), updated_at=?5
              WHERE video_id=?1 AND status='deleted' AND file_path IS NULL AND media_file_id IS NULL",
        };
        if tx
            .execute(
                update,
                params![
                    self.item,
                    self.media,
                    self.path,
                    main.identity.size_bytes as i64,
                    now
                ],
            )
            .map_err(sql)?
            != 1
        {
            return Err(held());
        }

        tx.commit().map_err(sql)
    }
}

fn check_writer_fence_tx(conn: &Connection) -> Result<()> {
    let strict: bool = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = 'transition:require_fence'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(sql)?
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let journal_raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = 'transition:writer_fence_journal'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql)?;

    if let Some(raw) = journal_raw {
        let j: Value = serde_json::from_str(&raw)
            .map_err(|e| MonarrError::Parse(format!("corrupt writer fence journal: {e}")))?;
        let state = j.get("ownership_state").and_then(Value::as_str);
        if state != Some("successor_active") {
            return Err(MonarrError::Policy(format!(
                "feed restore blocked: writer fence state is '{}'",
                state.unwrap_or("unknown")
            )));
        }
        return Ok(());
    }

    if strict {
        return Err(MonarrError::Policy(
            "feed restore blocked: writer fence required without active successor journal".into(),
        ));
    }

    let active_sess: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM transition_sessions WHERE phase NOT IN ('idle', 'discovered'))",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if active_sess {
        return Err(MonarrError::Policy(
            "feed restore blocked: transition session active without committed writer fence".into(),
        ));
    }
    Ok(())
}

pub(super) fn lookup_recycle_provenance_tx(
    conn: &Connection,
    source: FeedSource,
    item_id: &str,
) -> Result<Option<RecycleProvenanceRecord>> {
    let source_str = source.as_str();
    let legacy_source_str = match source {
        FeedSource::Rss => "rss",
        FeedSource::YouTube => "you_tube",
    };
    let committed_row: Option<(String, String)> = conn
        .query_row(
            "SELECT substr(key, length('feed.recycle.committed.v1.') + 1), value_json
             FROM kv_settings
             WHERE key LIKE 'feed.recycle.committed.v1.%'
               AND json_extract(value_json, '$.source') IN (?1, ?2)
               AND json_extract(value_json, '$.item') = ?3
             ORDER BY updated_at DESC, key DESC
             LIMIT 1",
            params![source_str, legacy_source_str, item_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(sql)?;
    let restored_row: Option<(String, String)> = conn
        .query_row(
            "SELECT substr(key, length('feed.recycle.restored.v1.') + 1), value_json
             FROM kv_settings
             WHERE key LIKE 'feed.recycle.restored.v1.%'
               AND json_extract(value_json, '$.source') IN (?1, ?2)
               AND json_extract(value_json, '$.item') = ?3
             ORDER BY updated_at DESC, key DESC
             LIMIT 1",
            params![source_str, legacy_source_str, item_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(sql)?;

    if committed_row.is_none() && restored_row.is_none() {
        return Ok(None);
    }
    let receipt: Option<Receipt> = committed_row
        .as_ref()
        .or(restored_row.as_ref())
        .and_then(|(_, raw)| serde_json::from_str(raw).ok());
    Ok(Some(RecycleProvenanceRecord {
        committed_operation_id: committed_row.map(|(op, _)| op),
        restored_operation_id: restored_row.map(|(op, _)| op),
        occurrence_id: receipt.as_ref().and_then(Receipt::effective_occurrence_id),
        receipt_id: receipt.as_ref().map(Receipt::effective_receipt_id),
        catalog_item_id: receipt.as_ref().and_then(|r| r.owner.clone()),
        media_file_id: receipt.as_ref().and_then(|r| r.media.clone()),
        revision_id: receipt.as_ref().and_then(Receipt::effective_revision_id),
        sha256_hex: receipt.as_ref().map(Receipt::effective_sha256_hex),
        stat_token: receipt.as_ref().and_then(|r| r.stat_token.clone()),
        file_path: receipt.as_ref().map(|r| r.path.clone()),
    }))
}

fn validate_staged_for_restore_in_allowed_roots(
    receipt: &Receipt,
    allowed_roots: &[PathBuf],
    allow_already_original: bool,
) -> Result<(PathBuf, Vec<File>)> {
    if receipt.files.is_empty() || allowed_roots.is_empty() {
        return Err(held());
    }
    let mut last_err = None;
    for candidate_root in allowed_roots {
        let Ok((canonical_root, original, parent)) =
            resolve(candidate_root, Path::new(&receipt.path))
        else {
            continue;
        };
        if receipt.parent != parent || receipt.files[0].original != original {
            continue;
        }
        let recycle_dir = canonical_root.join(".monarr-recycle");
        if !recycle_dir.symlink_metadata().is_ok_and(|md| md.is_dir()) {
            continue;
        }
        if recycle_dir.canonicalize().ok().as_ref() != Some(&recycle_dir) {
            last_err = Some(held());
            continue;
        }
        let mut path_ok = true;
        for m in &receipt.files {
            let orig_meta = fs::symlink_metadata(&m.original);
            let staged_meta = fs::symlink_metadata(&m.staged);
            let orig_absent =
                matches!(&orig_meta, Err(err) if err.kind() == std::io::ErrorKind::NotFound);
            let staged_absent =
                matches!(&staged_meta, Err(err) if err.kind() == std::io::ErrorKind::NotFound);
            let orig_is_file = orig_meta.as_ref().is_ok_and(|md| md.is_file());
            let staged_is_file = staged_meta.as_ref().is_ok_and(|md| md.is_file());

            if orig_absent && staged_is_file {
                continue;
            }
            if allow_already_original && orig_is_file && staged_absent {
                continue;
            }
            if orig_is_file {
                last_err = Some(held());
            } else {
                last_err = Some(unavailable());
            }
            path_ok = false;
            break;
        }
        if !path_ok {
            continue;
        }
        match receipt.relock(&canonical_root, &original) {
            Ok(locks) => return Ok((original, locks)),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(held))
}

#[cfg(unix)]
fn format_stat_token(meta: &fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt as _;
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.ctime(),
        meta.ctime_nsec(),
        meta.mtime(),
        meta.mtime_nsec()
    )
}

#[cfg(not(unix))]
fn format_stat_token(meta: &fs::Metadata) -> String {
    format!("{}:{:?}", meta.len(), meta.modified().ok())
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| MonarrError::Storage(e.to_string()))?
}

async fn restore(db: &Database, receipt: Receipt) -> Result<()> {
    // A dropped waiter can outlive a DB commit. Only the exact pending
    // receipt authorizes restoration, even with the file locks held.
    let key = receipt.key();
    let json = receipt.json()?;
    let pending: bool = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1 AND value_json=?2)",
                params![key, json],
                |r| r.get(0),
            )
            .map_err(sql)
        })
        .await?;
    if !pending {
        return Err(held());
    }
    let retry = receipt.clone();
    blocking(move || retry.move_files(true)).await?;
    db.with_conn(move |conn| receipt.settle(conn, false)).await
}

pub(super) async fn recycle_and_commit_feed_output(
    db: &Database,
    root: &Path,
    source: FeedSource,
    id: &str,
    path: &str,
    media_id: Option<&str>,
    reason: &str,
) -> std::result::Result<RecycleCommitSummary, FeedRemovalError> {
    use FeedRemovalError::{CommitFailed, Skipped};
    let root = root.to_path_buf();
    let target = PathBuf::from(path);
    let (root, original, parent) = blocking(move || resolve(&root, &target))
        .await
        .map_err(Skipped)?;
    if let Some(pending) = db.get_kv(&source.key(id)).await.map_err(Skipped)? {
        // After a crash an explicit retry restores only. It never silently
        // turns an interrupted deletion into a fresh approval.
        let receipt: Receipt = serde_json::from_value(pending).map_err(|_| Skipped(held()))?;
        if receipt.source != source
            || receipt.item != id
            || receipt.path != path
            || receipt.media.as_deref() != media_id
            || receipt.parent != parent
        {
            return Err(Skipped(held()));
        }
        let checking = receipt.clone();
        let _locks = blocking(move || checking.relock(&root, &original))
            .await
            .map_err(Skipped)?;
        restore(db, receipt).await.map_err(CommitFailed)?;
        return Err(Skipped(MonarrError::Policy(
            "interrupted feed removal restored for review".into(),
        )));
    }
    let owner = if let Some(mid) = media_id {
        let file = db
            .verified_media_file(mid)
            .await
            .map_err(Skipped)?
            .filter(|f| f.path == Path::new(path))
            .ok_or_else(|| Skipped(held()))?;
        Some(file.catalog_item_id)
    } else {
        None
    };
    let mut receipt = Receipt::new(
        source,
        id.to_owned(),
        path.to_owned(),
        media_id.map(str::to_owned),
        owner,
        reason.to_owned(),
        parent,
    );
    let (receipt, locks) = blocking(move || {
        let locks = receipt.collect(&root, original)?;
        Ok((receipt, locks))
    })
    .await
    .map_err(Skipped)?;
    let receipt = db
        .with_conn(move |conn| receipt.reserve(conn))
        .await
        .map_err(Skipped)?;
    let stage = receipt.clone();
    let (result, held_files) = blocking(move || {
        let result = stage.move_files(false).and_then(|_| {
            // Locks include the unselected companions. Match by identity
            // after the DB has excluded files owned by another record.
            for m in &stage.files {
                let handle = locks
                    .iter()
                    .find(|file| {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::MetadataExt;
                            file.metadata().is_ok_and(|md| {
                                md.dev() == m.identity.dev && md.ino() == m.identity.ino
                            })
                        }
                        #[cfg(not(unix))]
                        {
                            let _ = file;
                            false
                        }
                    })
                    .ok_or_else(held)?;
                if digest(handle, m.identity.size_bytes)? != m.sha256 {
                    return Err(held());
                }
            }
            Ok(())
        });
        Ok((result, locks))
    })
    .await
    .map_err(CommitFailed)?;
    if let Err(e) = result {
        restore(db, receipt).await.map_err(CommitFailed)?;
        return Err(Skipped(e));
    }
    let summary = receipt.summary();
    let commit = receipt.clone();
    if let Err(e) = db.with_conn(move |conn| commit.settle(conn, true)).await {
        restore(db, receipt).await.map_err(CommitFailed)?;
        return Err(CommitFailed(e));
    }
    drop(held_files);
    Ok(summary)
}

#[allow(dead_code)]
pub(super) async fn restore_staged_feed_output(
    db: &Database,
    operation: &str,
    dry_run: bool,
    binding: RestoreBinding<'_>,
) -> Result<Value> {
    restore_staged_feed_output_with_auth(db, operation, dry_run, binding, || {
        std::future::ready(Ok(()))
    })
    .await
}

/// Preview or restore a previously committed `feed.recycle.committed.v1.<operation>` staged removal.
/// Binds source, item, occurrence, receipt, and shared-root containment; verifies non-superseded
/// revisions/receipts and active playlist occurrences; and revalidates writer authority via
/// `authorize_commit` + SQLite fence/claim checks at the last reversible commit point.
/// Startup reconciliation for interrupted `feed.recycle.intent.v1.<source>.*` removals
/// (restored for review) and `feed.recycle.restoring.v1.*` restores (completed atomically).
/// Errors on individual receipts are isolated so one bad receipt never blocks others.
pub(super) async fn reconcile_recycle_intents(
    db: &Database,
    source: FeedSource,
    allowed_roots: &[PathBuf],
) -> Result<usize> {
    if allowed_roots.is_empty() {
        return Ok(0);
    }
    let intent_prefix = format!("feed.recycle.intent.v1.{}.", source.as_str());
    let restoring_prefix = "feed.recycle.restoring.v1.";
    type KvPairRows = Vec<(String, String)>;
    let (intents, restorings): (KvPairRows, KvPairRows) = db
        .with_conn(move |conn| {
            let load_prefix = |prefix: &str| -> Result<Vec<(String, String)>> {
                let mut stmt = conn
                    .prepare(
                        "SELECT key, value_json FROM kv_settings
                         WHERE substr(key, 1, length(?1)) = ?1
                         ORDER BY key ASC",
                    )
                    .map_err(sql)?;
                let rows = stmt
                    .query_map(params![prefix], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(sql)?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(sql)?);
                }
                Ok(out)
            };
            Ok((load_prefix(&intent_prefix)?, load_prefix(restoring_prefix)?))
        })
        .await?;

    let mut reconciled = 0usize;
    for (key, raw) in intents {
        let receipt: Receipt = match serde_json::from_str(&raw) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(key = %key, error = %e, "skipping corrupt feed recycle intent");
                continue;
            }
        };
        if receipt.source != source || receipt.key() != key {
            tracing::warn!(key = %key, "skipping mismatched feed recycle intent");
            continue;
        }
        let roots = allowed_roots.to_vec();
        let relock_res = blocking({
            let r = receipt.clone();
            move || {
                let mut last_err = None;
                for cand in &roots {
                    let Ok((canonical_root, original, parent)) = resolve(cand, Path::new(&r.path))
                    else {
                        continue;
                    };
                    if r.parent != parent || r.files.first().is_none_or(|f| f.original != original)
                    {
                        continue;
                    }
                    match r.relock(&canonical_root, &original) {
                        Ok(locks) => return Ok(locks),
                        Err(e) => last_err = Some(e),
                    }
                }
                Err(last_err.unwrap_or_else(held))
            }
        })
        .await;
        let _locks = match relock_res {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(key = %key, error = %e, "unable to lock interrupted feed recycle intent");
                continue;
            }
        };
        match restore(db, receipt).await {
            Ok(()) => reconciled += 1,
            Err(e) => {
                tracing::warn!(key = %key, error = %e, "failed restoring interrupted feed recycle intent");
            }
        }
    }

    for (key, raw) in restorings {
        let receipt: Receipt = match serde_json::from_str(&raw) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(key = %key, error = %e, "skipping corrupt feed restoring intent");
                continue;
            }
        };
        if receipt.source != source {
            continue;
        }
        let expected_key = format!("feed.recycle.restoring.v1.{}", receipt.operation);
        if key != expected_key {
            tracing::warn!(key = %key, "skipping mismatched feed restoring intent key");
            continue;
        }
        let roots = allowed_roots.to_vec();
        let check_receipt = receipt.clone();
        let (original, locks) = match blocking(move || {
            validate_staged_for_restore_in_allowed_roots(&check_receipt, &roots, true)
        })
        .await
        {
            Ok(pair) => pair,
            Err(e) => {
                tracing::warn!(key = %key, error = %e, "unable to validate feed restoring intent on startup");
                continue;
            }
        };
        let db_check_receipt = receipt.clone();
        let orig_check = original.clone();
        if let Err(e) = db
            .with_conn(move |conn| {
                check_writer_fence_tx(conn)?;
                db_check_receipt.check_restore_ready(conn, &orig_check)
            })
            .await
        {
            tracing::warn!(key = %key, error = %e, "deferring feed restoring intent until DB/fence ready");
            drop(locks);
            continue;
        }
        let move_receipt = receipt.clone();
        let stat_res = blocking(move || -> Result<(String, Vec<File>)> {
            move_receipt.move_files(true)?;
            let meta = locks[0].metadata()?;
            Ok((format_stat_token(&meta), locks))
        })
        .await;
        let (stat_token, locks) = match stat_res {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(key = %key, error = %e, "failed finishing feed restore file move on startup");
                continue;
            }
        };
        let commit_receipt = receipt.clone();
        match db
            .with_conn(move |conn| commit_receipt.commit_restore(conn, &original, &stat_token))
            .await
        {
            Ok(()) => reconciled += 1,
            Err(e) => {
                tracing::warn!(key = %key, error = %e, "failed committing feed restoring intent on startup");
            }
        }
        drop(locks);
    }

    Ok(reconciled)
}

pub(super) async fn restore_staged_feed_output_with_auth<F, Fut>(
    db: &Database,
    operation: &str,
    dry_run: bool,
    binding: RestoreBinding<'_>,
    mut authorize_commit: F,
) -> Result<Value>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    db.check_recovery_claim().await?;

    let op_trimmed = operation.trim();
    let op_uuid = Uuid::parse_str(op_trimmed)
        .ok()
        .filter(|u| u.to_string() == op_trimmed)
        .ok_or_else(|| MonarrError::Config("invalid feed recycle operation UUID".into()))?;
    let op_str = op_uuid.to_string();
    let committed_key = format!("feed.recycle.committed.v1.{op_str}");
    let restoring_key = format!("feed.recycle.restoring.v1.{op_str}");
    let restored_key = format!("feed.recycle.restored.v1.{op_str}");

    let Some(raw_receipt) = db.get_kv(&committed_key).await? else {
        if db.get_kv(&restored_key).await?.is_some() {
            return Err(MonarrError::Policy(format!(
                "feed recycle operation '{op_str}' was already restored"
            )));
        }
        return Err(MonarrError::NotFound(format!(
            "unknown feed recycle operation '{op_str}'"
        )));
    };
    let receipt: Receipt = serde_json::from_value(raw_receipt).map_err(|_| held())?;
    if receipt.operation != op_uuid {
        return Err(held());
    }
    let resuming_restore = if let Some(restoring_val) = db.get_kv(&restoring_key).await? {
        let restoring_receipt: Receipt =
            serde_json::from_value(restoring_val).map_err(|_| held())?;
        if restoring_receipt.json()? != receipt.json()? {
            return Err(held());
        }
        true
    } else {
        false
    };

    if receipt.source != binding.expected_source
        || receipt.item != binding.expected_item_id
        || receipt.effective_occurrence_id().as_deref() != Some(binding.expected_occurrence_id)
        || receipt.effective_receipt_id() != binding.expected_receipt_id
    {
        return Err(held());
    }

    let roots_owned: Vec<PathBuf> = binding.allowed_roots.to_vec();
    let check_receipt = receipt.clone();
    let (original, locks) = blocking(move || {
        validate_staged_for_restore_in_allowed_roots(&check_receipt, &roots_owned, resuming_restore)
    })
    .await?;

    let db_check_receipt = receipt.clone();
    let orig_for_db = original.clone();
    let db_fence_err: Option<String> = db
        .with_conn(move |conn| {
            db_check_receipt.check_restore_ready(conn, &orig_for_db)?;
            Ok(check_writer_fence_tx(conn).err().map(|e| e.to_string()))
        })
        .await?;

    let ext_auth_res = authorize_commit().await;
    let claim_err = db.check_recovery_claim().await.err().map(|e| e.to_string());
    let writer_block_reason = db_fence_err
        .or_else(|| ext_auth_res.err().map(|e| e.to_string()))
        .or(claim_err);
    let writer_authorized = writer_block_reason.is_none();

    let restored_files: Vec<String> = receipt
        .files
        .iter()
        .map(|m| m.original.to_string_lossy().to_string())
        .collect();
    let eff_occ = receipt.effective_occurrence_id().unwrap_or_default();
    let eff_rid = receipt.effective_receipt_id();
    let sha_hex = receipt.effective_sha256_hex();
    let eff_rev = receipt.effective_revision_id();

    if dry_run {
        drop(locks);
        return Ok(json!({
            "ok": true,
            "operation": op_str,
            "recycle_operation_id": op_str,
            "source": receipt.source.as_str(),
            "item_id": receipt.item,
            "occurrence_id": eff_occ,
            "receipt_id": eff_rid,
            "catalog_item_id": receipt.owner,
            "media_file_id": receipt.media,
            "revision_id": eff_rev,
            "sha256_hex": sha_hex,
            "stat_token": receipt.stat_token,
            "path": receipt.path,
            "files": restored_files,
            "dry_run": true,
            "restored": false,
            "storage_ready": true,
            "writer_authorized": writer_authorized,
            "writer_block_reason": writer_block_reason,
            "restorable": writer_authorized,
        }));
    }

    if let Some(reason) = writer_block_reason {
        drop(locks);
        return Err(MonarrError::Policy(reason));
    }

    // Persist durable restoring intent before moving any files back to m.original so a
    // crash between file restore and commit_restore can finish idempotently on retry/startup.
    let intent_receipt = receipt.clone();
    let intent_op = op_str.clone();
    db.with_conn(move |conn| {
        let tx = conn.transaction().map_err(sql)?;
        let expected_json = intent_receipt.json()?;
        let committed_ok: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM kv_settings WHERE key=?1 AND value_json=?2)
                    AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key=?3)
                    AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key=?4)",
                params![
                    format!("feed.recycle.committed.v1.{intent_op}"),
                    expected_json,
                    format!("feed.recycle.restored.v1.{intent_op}"),
                    intent_receipt.key(),
                ],
                |r| r.get(0),
            )
            .map_err(sql)?;
        if !committed_ok {
            return Err(held());
        }
        let restoring_key = format!("feed.recycle.restoring.v1.{intent_op}");
        let existing: Option<String> = tx
            .query_row(
                "SELECT value_json FROM kv_settings WHERE key=?1",
                params![restoring_key],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql)?;
        match existing {
            Some(prev) if prev == expected_json => {}
            Some(_) => return Err(held()),
            None => {
                tx.execute(
                    "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)",
                    params![restoring_key, expected_json, Utc::now().to_rfc3339()],
                )
                .map_err(sql)?;
            }
        }
        tx.commit().map_err(sql)
    })
    .await?;

    let clear_restoring_intent = |db: Database, op: String| async move {
        let _ = db
            .with_conn(move |conn| {
                conn.execute(
                    "DELETE FROM kv_settings WHERE key=?1",
                    params![format!("feed.recycle.restoring.v1.{op}")],
                )
                .map_err(sql)?;
                Ok(())
            })
            .await;
    };

    type RestoreMoveOutcome = std::result::Result<(String, Vec<File>), (MonarrError, bool)>;
    let move_receipt = receipt.clone();
    let move_res = blocking(move || -> Result<RestoreMoveOutcome> {
        let mut restored_count = 0usize;
        let mut move_err = None;
        for m in move_receipt.files.iter().rev() {
            match StorageEngine::restore_recycled_file(
                &m.original,
                &m.staged,
                &m.identity,
                Some(move_receipt.parent),
            ) {
                Ok(RecycleLocation::Original) => restored_count += 1,
                Ok(_) => {
                    move_err = Some(held());
                    break;
                }
                Err(e) => {
                    move_err = Some(e);
                    break;
                }
            }
        }
        if let Some(err) = move_err {
            let mut rollback_ok = true;
            for m in move_receipt.files.iter().rev().take(restored_count) {
                if StorageEngine::recycle_file_under_parent(
                    &m.original,
                    &m.staged,
                    &m.identity,
                    Some(move_receipt.parent),
                    true,
                )
                .is_err()
                {
                    rollback_ok = false;
                }
            }
            return Ok(Err((err, rollback_ok && !resuming_restore)));
        }
        let meta = locks[0].metadata()?;
        Ok(Ok((format_stat_token(&meta), locks)))
    })
    .await?;
    let (stat_token, locks) = match move_res {
        Ok(v) => v,
        Err((err, can_clear)) => {
            if can_clear {
                clear_restoring_intent(db.clone(), op_str.clone()).await;
            }
            return Err(err);
        }
    };

    // Revalidate caller/writer authority and DB claim at the last reversible commit point.
    if let Err(err) = authorize_commit().await {
        let rollback = receipt.clone();
        if blocking(move || rollback.move_files(false)).await.is_ok() {
            clear_restoring_intent(db.clone(), op_str.clone()).await;
        }
        drop(locks);
        return Err(err);
    }
    if let Err(err) = db.check_recovery_claim().await {
        let rollback = receipt.clone();
        if blocking(move || rollback.move_files(false)).await.is_ok() {
            clear_restoring_intent(db.clone(), op_str.clone()).await;
        }
        drop(locks);
        return Err(err);
    }

    let db_commit_receipt = receipt.clone();
    let orig_for_commit = original.clone();
    let token_for_commit = stat_token.clone();
    if let Err(err) = db
        .with_conn(move |conn| {
            db_commit_receipt.commit_restore(conn, &orig_for_commit, &token_for_commit)
        })
        .await
    {
        let rollback = receipt.clone();
        if blocking(move || rollback.move_files(false)).await.is_ok() {
            clear_restoring_intent(db.clone(), op_str.clone()).await;
        }
        drop(locks);
        return Err(err);
    }
    drop(locks);

    Ok(json!({
        "ok": true,
        "operation": op_str,
        "recycle_operation_id": op_str,
        "source": receipt.source.as_str(),
        "item_id": receipt.item,
        "occurrence_id": eff_occ,
        "receipt_id": eff_rid,
        "catalog_item_id": receipt.owner,
        "media_file_id": receipt.media,
        "revision_id": eff_rev,
        "sha256_hex": sha_hex,
        "stat_token": stat_token,
        "path": receipt.path,
        "files": restored_files,
        "dry_run": false,
        "restored": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql_esc(p: &Path) -> String {
        p.to_string_lossy().replace('\'', "''")
    }

    async fn stage_rss(db: &Database, mounted: &Path, file: &Path, id: &str) -> Receipt {
        let (root, original, parent) = resolve(mounted, file).unwrap();
        let mut receipt = Receipt::new(
            FeedSource::Rss,
            id.into(),
            file.to_string_lossy().into_owned(),
            None,
            None,
            "retention_pruned".into(),
            parent,
        );
        let locks = receipt.collect(&root, original).unwrap();
        let receipt = db.with_conn(move |c| receipt.reserve(c)).await.unwrap();
        receipt.move_files(false).unwrap();
        drop(locks);
        receipt
    }

    #[tokio::test]
    async fn crash_after_staging_refuses_occupant_then_restores_original_and_companion() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("recovery.db");
        let db = Database::open(&db_path).unwrap();
        let mounted = tmp.path().join("mounted");
        std::fs::create_dir_all(&mounted).unwrap();
        let main_file = mounted.join("present.mp3");
        let comp_file = mounted.join("present.nfo");
        std::fs::write(&main_file, b"present-audio").unwrap();
        std::fs::write(&comp_file, b"<nfo/>").unwrap();
        let path_str = main_file.to_string_lossy().into_owned();
        let seed = format!(
            "INSERT INTO rss_feeds(id,title,feed_url,enabled,output_root,retention_days,created_at,updated_at)
             VALUES ('mounted','m','https://example.org/m',1,'{m}',30,'','');
             INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,file_path,created_at,updated_at)
             VALUES ('present','mounted','a','old','https://example.org/a','2020-01-01T00:00:00Z','downloaded','{p}','','');",
            m = sql_esc(&mounted),
            p = sql_esc(&main_file),
        );
        db.with_conn(move |c| c.execute_batch(&seed).map_err(sql))
            .await
            .unwrap();

        let receipt = stage_rss(&db, &mounted, &main_file, "present").await;
        assert_eq!(receipt.files.len(), 2);
        assert!(!main_file.exists() && !comp_file.exists());
        drop(db);

        let db = Database::open(&db_path).unwrap();
        std::fs::write(&main_file, b"occupant").unwrap();
        assert!(recycle_and_commit_feed_output(
            &db,
            &mounted,
            FeedSource::Rss,
            "present",
            &path_str,
            None,
            "retention_pruned"
        )
        .await
        .is_err());
        assert!(db
            .get_kv("feed.recycle.intent.v1.rss.present")
            .await
            .unwrap()
            .is_some());
        assert!(receipt.files.iter().all(|f| f.staged.exists()));
        assert_eq!(std::fs::read(&main_file).unwrap(), b"occupant");

        std::fs::remove_file(&main_file).unwrap();
        let res = recycle_and_commit_feed_output(
            &db,
            &mounted,
            FeedSource::Rss,
            "present",
            &path_str,
            None,
            "retention_pruned",
        )
        .await;
        assert!(matches!(res, Err(FeedRemovalError::Skipped(_))));
        assert_eq!(std::fs::read(&main_file).unwrap(), b"present-audio");
        assert_eq!(std::fs::read(&comp_file).unwrap(), b"<nfo/>");
        assert!(receipt.files.iter().all(|f| !f.staged.exists()));
        let row = db.get_rss_feed_item("present").await.unwrap().unwrap();
        assert_eq!(row.status, "downloaded");
        assert!(row.skip_reason.is_none());
        assert_eq!(row.file_path.as_deref(), Some(path_str.as_str()));
        assert!(db
            .get_kv("feed.recycle.intent.v1.rss.present")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_kv(&format!("feed.recycle.restored.v1.{}", receipt.operation))
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn shared_second_feed_owner_after_reservation_blocks_commit_and_restores_both() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let mounted = tmp.path().join("mounted");
        std::fs::create_dir_all(&mounted).unwrap();
        let shared = mounted.join("shared.mp3");
        std::fs::write(&shared, b"shared-audio").unwrap();
        let path_str = shared.to_string_lossy().into_owned();
        let (m_sql, p_sql) = (sql_esc(&mounted), sql_esc(&shared));
        let seed = format!(
            "INSERT INTO rss_feeds(id,title,feed_url,enabled,output_root,retention_days,created_at,updated_at)
             VALUES ('f1','m1','https://example.org/1',1,'{m_sql}',30,'',''),('f2','m2','https://example.org/2',1,'{m_sql}',30,'','');
             INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,file_path,created_at,updated_at)
             VALUES ('i1','f1','g1','old','https://example.org/a','2020-01-01T00:00:00Z','downloaded','{p_sql}','','');"
        );
        db.with_conn(move |c| c.execute_batch(&seed).map_err(sql))
            .await
            .unwrap();

        let receipt = stage_rss(&db, &mounted, &shared, "i1").await;
        let seed2 = format!(
            "INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,file_path,created_at,updated_at)
             VALUES ('i2','f2','g2','new','https://example.org/b','2026-01-01T00:00:00Z','downloaded','{p_sql}','','');"
        );
        db.with_conn(move |c| c.execute_batch(&seed2).map_err(sql))
            .await
            .unwrap();

        let commit = receipt.clone();
        assert!(db.with_conn(move |c| commit.settle(c, true)).await.is_err());
        restore(&db, receipt.clone()).await.unwrap();
        assert_eq!(std::fs::read(&shared).unwrap(), b"shared-audio");
        for id in ["i1", "i2"] {
            let row = db.get_rss_feed_item(id).await.unwrap().unwrap();
            assert_eq!(row.status, "downloaded");
            assert_eq!(row.file_path.as_deref(), Some(path_str.as_str()));
        }
        assert!(db
            .get_kv(&format!("feed.recycle.restored.v1.{}", receipt.operation))
            .await
            .unwrap()
            .is_some());
    }

    fn disk_stamp(path: &Path) -> (u64, u64, u64) {
        let id = StorageEngine::inspect_file(path).unwrap();
        (id.dev, id.ino, id.size_bytes)
    }

    async fn seed_materialized_rss(
        db: &Database,
        mounted: &Path,
        main_file: &Path,
        feed_id: &str,
        item_id: &str,
        catalog_id: &str,
        media_id: &str,
    ) -> (u64, u64, u64) {
        let ident = StorageEngine::inspect_file(main_file).unwrap();
        let digest = Sha256::digest(std::fs::read(main_file).unwrap()).to_vec();
        let m_sql = sql_esc(mounted);
        let p_sql = sql_esc(main_file);
        let feed_id = feed_id.to_owned();
        let item_id = item_id.to_owned();
        let catalog_id = catalog_id.to_owned();
        let media_id = media_id.to_owned();
        db.with_conn(move |c| {
            c.execute(
                "INSERT INTO catalog_items(id,kind,title,monitored,quality_profile,root_path,status,metadata_json,created_at,updated_at)
                 VALUES (?1,'channel_feed','Feed',1,'default',?2,'continuing','{}','','')",
                params![catalog_id, m_sql],
            )
            .map_err(sql)?;
            c.execute(
                "INSERT INTO rss_feeds(id,title,feed_url,enabled,output_root,retention_days,catalog_item_id,created_at,updated_at)
                 VALUES (?1,'m','https://example.org/m',1,?2,30,?3,'','')",
                params![feed_id, m_sql, catalog_id],
            )
            .map_err(sql)?;
            c.execute(
                "INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,quality_label,score,imported_at,superseded)
                 VALUES (?1,?2,?3,?4,?5,?6,'',0,'',0)",
                params![
                    media_id,
                    catalog_id,
                    p_sql,
                    ident.size_bytes as i64,
                    ident.dev as i64,
                    ident.ino as i64,
                ],
            )
            .map_err(sql)?;
            c.execute(
                "INSERT INTO media_file_revisions(media_file_id,sha256,stat_token) VALUES (?1,?2,'')",
                params![media_id, digest],
            )
            .map_err(sql)?;
            c.execute(
                "INSERT INTO inode_index(path,dev,ino,nlink,size_bytes,modified_at) VALUES (?1,?2,?3,1,?4,'')",
                params![
                    p_sql,
                    ident.dev as i64,
                    ident.ino as i64,
                    ident.size_bytes as i64,
                ],
            )
            .map_err(sql)?;
            c.execute(
                "INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,file_path,media_file_id,created_at,updated_at)
                 VALUES (?1,?2,?1,'ep','https://example.org/ep','2020-01-01T00:00:00Z','downloaded',?3,?4,'','')",
                params![item_id, feed_id, p_sql, media_id],
            )
            .map_err(sql)?;
            Ok(())
        })
        .await
        .unwrap();
        (ident.dev, ident.ino, ident.size_bytes)
    }

    async fn assert_materialized_catalog_intact(
        db: &Database,
        item_id: &str,
        media_id: &str,
        catalog_id: &str,
        path_str: &str,
    ) {
        let row = db.get_rss_feed_item(item_id).await.unwrap().unwrap();
        assert_eq!(row.status, "downloaded");
        assert!(row.skip_reason.is_none());
        assert_eq!(row.file_path.as_deref(), Some(path_str));
        assert_eq!(row.media_file_id.as_deref(), Some(media_id));

        let media_id = media_id.to_owned();
        let catalog_id = catalog_id.to_owned();
        let path_str = path_str.to_owned();
        let (mf_cnt, rev_cnt, ino_cnt, cat_cnt): (i64, i64, i64, i64) = db
            .with_conn(move |c| {
                let mf = c
                    .query_row(
                        "SELECT count(*) FROM media_files WHERE id=?1 AND path=?2 AND superseded=0",
                        params![media_id, path_str],
                        |r| r.get(0),
                    )
                    .map_err(sql)?;
                let rev = c
                    .query_row(
                        "SELECT count(*) FROM media_file_revisions WHERE media_file_id=?1",
                        params![media_id],
                        |r| r.get(0),
                    )
                    .map_err(sql)?;
                let ino = c
                    .query_row(
                        "SELECT count(*) FROM inode_index WHERE path=?1",
                        params![path_str],
                        |r| r.get(0),
                    )
                    .map_err(sql)?;
                let cat = c
                    .query_row(
                        "SELECT count(*) FROM catalog_items WHERE id=?1",
                        params![catalog_id],
                        |r| r.get(0),
                    )
                    .map_err(sql)?;
                Ok((mf, rev, ino, cat))
            })
            .await
            .unwrap();
        assert_eq!((mf_cnt, rev_cnt, ino_cnt, cat_cnt), (1, 1, 1, 1));
    }

    #[tokio::test]
    async fn db_abort_after_stage_restores_materialized_media_and_companion_then_retries_once() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("abort-recovery.db");
        let db = Database::open(&db_path).unwrap();
        let mounted = tmp.path().join("mounted");
        std::fs::create_dir_all(&mounted).unwrap();
        let main_file = mounted.join("ep1.mp3");
        let comp_file = mounted.join("ep1.nfo");
        let sub_file = mounted.join("ep1.en.srt");
        let art_file = mounted.join("ep1-thumb.jpg");
        let neighbor_file = mounted.join("ep1-bonus.mp3");
        std::fs::write(&main_file, b"ep1-audio").unwrap();
        std::fs::write(&comp_file, b"<nfo>ep1</nfo>").unwrap();
        std::fs::write(&sub_file, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();
        std::fs::write(&art_file, b"thumb-bytes").unwrap();
        std::fs::write(&neighbor_file, b"neighbor-audio").unwrap();
        let path_str = main_file.to_string_lossy().into_owned();
        let orig_digest = Sha256::digest(std::fs::read(&main_file).unwrap()).to_vec();

        let main_stamp =
            seed_materialized_rss(&db, &mounted, &main_file, "f1", "item-1", "cat-1", "mf-1").await;
        let comp_stamp = disk_stamp(&comp_file);
        let sub_stamp = disk_stamp(&sub_file);
        let art_stamp = disk_stamp(&art_file);
        let neighbor_stamp = disk_stamp(&neighbor_file);

        // A YouTube video sharing the same file and active media_files row must hold removal.
        db.with_conn({
            let path_str = path_str.clone();
            let size = main_stamp.2 as i64;
            move |c| {
                c.execute(
                    "INSERT INTO youtube_videos(video_id,channel_id,extractor,title,webpage_url,status,media_file_id,file_path,file_size_bytes,created_at,updated_at)
                     VALUES ('yt-shared-1',NULL,'youtube','Shared YT','https://example.org/yt','downloaded','mf-1',?1,?2,'','')",
                    params![path_str, size],
                )
                .map_err(sql)?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let held_res = recycle_and_commit_feed_output(
            &db,
            &mounted,
            FeedSource::Rss,
            "item-1",
            &path_str,
            Some("mf-1"),
            "retention_pruned",
        )
        .await;
        assert!(matches!(held_res, Err(FeedRemovalError::Skipped(_))));
        let recycle_dir = mounted.join(".monarr-recycle");
        assert!(!recycle_dir.exists() || std::fs::read_dir(&recycle_dir).unwrap().next().is_none());
        assert_eq!(disk_stamp(&main_file), main_stamp);
        assert_eq!(
            Sha256::digest(std::fs::read(&main_file).unwrap()).as_slice(),
            orig_digest.as_slice()
        );
        assert_eq!(disk_stamp(&comp_file), comp_stamp);
        assert_eq!(disk_stamp(&sub_file), sub_stamp);
        assert_eq!(disk_stamp(&art_file), art_stamp);
        assert_eq!(disk_stamp(&neighbor_file), neighbor_stamp);
        assert_materialized_catalog_intact(&db, "item-1", "mf-1", "cat-1", &path_str).await;
        let yt_status: (String, Option<String>, Option<String>) = db
            .with_conn(|c| {
                c.query_row(
                    "SELECT status, file_path, media_file_id FROM youtube_videos WHERE video_id='yt-shared-1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .map_err(sql)
            })
            .await
            .unwrap();
        assert_eq!(
            yt_status,
            (
                "downloaded".to_owned(),
                Some(path_str.clone()),
                Some("mf-1".to_owned())
            )
        );

        // Remove the second reference, then simulate a DB abort after staging.
        db.with_conn(|c| {
            c.execute(
                "DELETE FROM youtube_videos WHERE video_id='yt-shared-1'",
                [],
            )
            .map_err(sql)?;
            c.execute_batch(
                "CREATE TRIGGER abort_media_delete BEFORE DELETE ON media_files
                 BEGIN
                     SELECT RAISE(ABORT, 'abort after stage');
                 END;",
            )
            .map_err(sql)
        })
        .await
        .unwrap();

        let res = recycle_and_commit_feed_output(
            &db,
            &mounted,
            FeedSource::Rss,
            "item-1",
            &path_str,
            Some("mf-1"),
            "retention_pruned",
        )
        .await;
        assert!(matches!(res, Err(FeedRemovalError::CommitFailed(_))));

        drop(db);
        let db = Database::open(&db_path).unwrap();

        assert!(!recycle_dir.exists() || std::fs::read_dir(&recycle_dir).unwrap().next().is_none());
        assert_eq!(disk_stamp(&main_file), main_stamp);
        assert_eq!(
            Sha256::digest(std::fs::read(&main_file).unwrap()).as_slice(),
            orig_digest.as_slice()
        );
        assert_eq!(std::fs::read(&main_file).unwrap(), b"ep1-audio");
        assert_eq!(disk_stamp(&comp_file), comp_stamp);
        assert_eq!(std::fs::read(&comp_file).unwrap(), b"<nfo>ep1</nfo>");
        assert_eq!(disk_stamp(&sub_file), sub_stamp);
        assert_eq!(disk_stamp(&art_file), art_stamp);
        assert_eq!(disk_stamp(&neighbor_file), neighbor_stamp);
        assert_eq!(std::fs::read(&neighbor_file).unwrap(), b"neighbor-audio");
        assert_materialized_catalog_intact(&db, "item-1", "mf-1", "cat-1", &path_str).await;
        let (committed_cnt, restored_cnt, cat_meta): (i64, i64, String) = db
            .with_conn(|c| {
                let committed = c
                    .query_row(
                        "SELECT count(*) FROM kv_settings WHERE key LIKE 'feed.recycle.committed.v1.%'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(sql)?;
                let restored = c
                    .query_row(
                        "SELECT count(*) FROM kv_settings WHERE key LIKE 'feed.recycle.restored.v1.%'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(sql)?;
                let meta = c
                    .query_row(
                        "SELECT metadata_json FROM catalog_items WHERE id='cat-1'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(sql)?;
                Ok((committed, restored, meta))
            })
            .await
            .unwrap();
        assert_eq!((committed_cnt, restored_cnt), (0, 1));
        assert_eq!(cat_meta, "{}");
        assert!(db
            .get_kv("feed.recycle.intent.v1.rss.item-1")
            .await
            .unwrap()
            .is_none());

        db.with_conn(|c| {
            c.execute_batch("DROP TRIGGER abort_media_delete;")
                .map_err(sql)
        })
        .await
        .unwrap();

        let retry = recycle_and_commit_feed_output(
            &db,
            &mounted,
            FeedSource::Rss,
            "item-1",
            &path_str,
            Some("mf-1"),
            "retention_pruned",
        )
        .await;
        assert!(retry.is_ok());
        assert!(
            !main_file.exists() && !comp_file.exists() && !sub_file.exists() && !art_file.exists()
        );
        assert_eq!(disk_stamp(&neighbor_file), neighbor_stamp);
        assert_eq!(std::fs::read(&neighbor_file).unwrap(), b"neighbor-audio");

        let row = db.get_rss_feed_item("item-1").await.unwrap().unwrap();
        assert_eq!(row.status, "deleted");
        assert_eq!(row.skip_reason.as_deref(), Some("retention_pruned"));
        assert!(row.file_path.is_none());
        assert!(row.media_file_id.is_none());
        let (mf_cnt, ino_cnt, committed_cnt, restored_cnt): (i64, i64, i64, i64) = db
            .with_conn({
                let path_str = path_str.clone();
                move |c| {
                    let mf = c
                        .query_row(
                            "SELECT count(*) FROM media_files WHERE id='mf-1'",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(sql)?;
                    let ino = c
                        .query_row(
                            "SELECT count(*) FROM inode_index WHERE path=?1",
                            params![path_str],
                            |r| r.get(0),
                        )
                        .map_err(sql)?;
                    let committed = c
                        .query_row(
                            "SELECT count(*) FROM kv_settings WHERE key LIKE 'feed.recycle.committed.v1.%'",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(sql)?;
                    let restored = c
                        .query_row(
                            "SELECT count(*) FROM kv_settings WHERE key LIKE 'feed.recycle.restored.v1.%'",
                            [],
                            |r| r.get(0),
                        )
                        .map_err(sql)?;
                    Ok((mf, ino, committed, restored))
                }
            })
            .await
            .unwrap();
        assert_eq!((mf_cnt, ino_cnt, committed_cnt, restored_cnt), (0, 0, 1, 1));
    }

    #[tokio::test]
    async fn restart_recovery_protects_unavailable_mount_and_occupant_then_restores_and_retries_once(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("restart-recovery.db");
        let db = Database::open(&db_path).unwrap();
        let mounted = tmp.path().join("mounted");
        let mounted_offline = tmp.path().join("mounted-offline");
        std::fs::create_dir_all(&mounted).unwrap();
        let main_file = mounted.join("ep2.mp3");
        let comp_file = mounted.join("ep2.nfo");
        let neighbor_file = mounted.join("neighbor.mp3");
        std::fs::write(&main_file, b"ep2-audio").unwrap();
        std::fs::write(&comp_file, b"<nfo>ep2</nfo>").unwrap();
        std::fs::write(&neighbor_file, b"neighbor-audio").unwrap();
        let path_str = main_file.to_string_lossy().into_owned();

        let main_stamp =
            seed_materialized_rss(&db, &mounted, &main_file, "f2", "item-2", "cat-2", "mf-2").await;
        let comp_stamp = disk_stamp(&comp_file);
        let neighbor_stamp = disk_stamp(&neighbor_file);

        let (root, original, parent) = resolve(&mounted, &main_file).unwrap();
        let mut receipt = Receipt::new(
            FeedSource::Rss,
            "item-2".into(),
            path_str.clone(),
            Some("mf-2".into()),
            Some("cat-2".into()),
            "retention_pruned".into(),
            parent,
        );
        let locks = receipt.collect(&root, original).unwrap();
        let receipt = db.with_conn(move |c| receipt.reserve(c)).await.unwrap();
        assert_eq!(receipt.files.len(), 2);
        receipt.move_files(false).unwrap();
        drop(locks);
        assert!(!main_file.exists() && !comp_file.exists());
        assert_eq!(disk_stamp(&neighbor_file), neighbor_stamp);
        drop(db);

        let db = Database::open(&db_path).unwrap();

        std::fs::rename(&mounted, &mounted_offline).unwrap();
        let unmounted = recycle_and_commit_feed_output(
            &db,
            &mounted,
            FeedSource::Rss,
            "item-2",
            &path_str,
            Some("mf-2"),
            "retention_pruned",
        )
        .await;
        assert!(matches!(unmounted, Err(FeedRemovalError::Skipped(_))));
        assert!(db
            .get_kv("feed.recycle.intent.v1.rss.item-2")
            .await
            .unwrap()
            .is_some());
        assert_materialized_catalog_intact(&db, "item-2", "mf-2", "cat-2", &path_str).await;
        std::fs::rename(&mounted_offline, &mounted).unwrap();

        std::fs::write(&main_file, b"occupant").unwrap();
        let occupied = recycle_and_commit_feed_output(
            &db,
            &mounted,
            FeedSource::Rss,
            "item-2",
            &path_str,
            Some("mf-2"),
            "retention_pruned",
        )
        .await;
        assert!(matches!(occupied, Err(FeedRemovalError::Skipped(_))));
        assert!(db
            .get_kv("feed.recycle.intent.v1.rss.item-2")
            .await
            .unwrap()
            .is_some());
        assert!(receipt.files.iter().all(|f| f.staged.exists()));
        assert_eq!(std::fs::read(&main_file).unwrap(), b"occupant");
        assert_materialized_catalog_intact(&db, "item-2", "mf-2", "cat-2", &path_str).await;

        std::fs::remove_file(&main_file).unwrap();
        let recovered = recycle_and_commit_feed_output(
            &db,
            &mounted,
            FeedSource::Rss,
            "item-2",
            &path_str,
            Some("mf-2"),
            "retention_pruned",
        )
        .await;
        assert!(matches!(recovered, Err(FeedRemovalError::Skipped(_))));
        assert_eq!(disk_stamp(&main_file), main_stamp);
        assert_eq!(std::fs::read(&main_file).unwrap(), b"ep2-audio");
        assert_eq!(disk_stamp(&comp_file), comp_stamp);
        assert_eq!(std::fs::read(&comp_file).unwrap(), b"<nfo>ep2</nfo>");
        assert_eq!(disk_stamp(&neighbor_file), neighbor_stamp);
        assert_eq!(std::fs::read(&neighbor_file).unwrap(), b"neighbor-audio");
        assert!(receipt.files.iter().all(|f| !f.staged.exists()));
        assert_materialized_catalog_intact(&db, "item-2", "mf-2", "cat-2", &path_str).await;
        assert!(db
            .get_kv("feed.recycle.intent.v1.rss.item-2")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_kv(&format!("feed.recycle.restored.v1.{}", receipt.operation))
            .await
            .unwrap()
            .is_some());

        let retried = recycle_and_commit_feed_output(
            &db,
            &mounted,
            FeedSource::Rss,
            "item-2",
            &path_str,
            Some("mf-2"),
            "retention_pruned",
        )
        .await;
        assert!(retried.is_ok());
        assert!(!main_file.exists() && !comp_file.exists());
        assert_eq!(disk_stamp(&neighbor_file), neighbor_stamp);
        assert_eq!(std::fs::read(&neighbor_file).unwrap(), b"neighbor-audio");
        let row = db.get_rss_feed_item("item-2").await.unwrap().unwrap();
        assert_eq!(row.status, "deleted");
        assert!(row.file_path.is_none());
        assert!(row.media_file_id.is_none());
    }

    #[tokio::test]
    async fn committed_staged_restore_recovers_media_and_replay_or_playlist_change_cannot_delete_other_occurrence(
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("yt-root");
        std::fs::create_dir_all(root.join("Playlist")).unwrap();
        let mounted = root.canonicalize().unwrap();

        let file_a = mounted.join("Playlist/ep-a.mp4");
        let comp_a = mounted.join("Playlist/ep-a.en.vtt");
        let file_b = mounted.join("Playlist/ep-b.mp4");
        let bytes_a = b"episode-a-media-bytes";
        let bytes_b = b"episode-b-media-bytes";
        std::fs::write(&file_a, bytes_a).unwrap();
        std::fs::write(&comp_a, b"WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHi\n").unwrap();
        std::fs::write(&file_b, bytes_b).unwrap();

        let db_path = tmp.path().join("restore-playlist.db");
        let db = Database::open(&db_path).unwrap();
        let path_a = file_a.to_string_lossy().to_string();
        let path_a_sql = path_a.clone();
        let path_b = file_b.to_string_lossy().to_string();
        let root_str = mounted.to_string_lossy().to_string();
        let sha_a: Vec<u8> = Sha256::digest(bytes_a).to_vec();
        let sha_b: Vec<u8> = Sha256::digest(bytes_b).to_vec();
        let stamp_b = disk_stamp(&file_b);
        let id_a = StorageEngine::inspect_file(&file_a).unwrap();
        let id_b = StorageEngine::inspect_file(&file_b).unwrap();

        db.with_conn(move |conn| {
            conn.execute_batch(&format!(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('cat-pl','channel_feed','Playlist','{root_s}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
                 INSERT INTO youtube_channels(channel_id,title,channel_url,source_kind,playlist_id,catalog_item_id,created_at,updated_at)
                 VALUES('ch-pl','Playlist','https://youtube.com/playlist?list=PL1','playlist','PL1','cat-pl','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
                 INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,imported_at)
                 VALUES('mf-a','cat-pl','{pa}',{sa},{da},{ia},'2026-01-01T00:00:00Z'),
                       ('mf-b','cat-pl','{pb}',{sb},{db_},{ib},'2026-01-01T00:00:00Z');
                 INSERT INTO youtube_videos(video_id,channel_id,title,webpage_url,status,media_file_id,file_path,file_size_bytes,downloaded_at,created_at,updated_at)
                 VALUES('vid-a','ch-pl','Ep A','https://youtube.com/watch?v=vid-a','downloaded','mf-a','{pa}',{sa},'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
                       ('vid-b','ch-pl','Ep B','https://youtube.com/watch?v=vid-b','downloaded','mf-b','{pb}',{sb},'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
                 INSERT INTO playlist_occurrences(account,provider,source,occurrence_id,video_id,position)
                 VALUES('','ytdlp','PL1','occ-a1','vid-a',0),
                       ('','ytdlp','PL1','occ-b1','vid-b',1);",
                root_s = sql_esc(Path::new(&root_str)),
                pa = sql_esc(Path::new(&path_a_sql)),
                pb = sql_esc(Path::new(&path_b)),
                sa = bytes_a.len(),
                sb = bytes_b.len(),
                da = id_a.dev,
                ia = id_a.ino,
                db_ = id_b.dev,
                ib = id_b.ino,
            ))
            .map_err(sql)?;
            conn.execute(
                "INSERT INTO media_file_revisions(media_file_id,sha256,stat_token) VALUES (?1,?2,'')",
                params!["mf-a", sha_a],
            )
            .map_err(sql)?;
            conn.execute(
                "INSERT INTO media_file_revisions(media_file_id,sha256,stat_token) VALUES (?1,?2,'')",
                params!["mf-b", sha_b],
            )
            .map_err(sql)?;
            Ok(())
        })
        .await
        .unwrap();

        let summary_a = recycle_and_commit_feed_output(
            &db,
            &mounted,
            FeedSource::YouTube,
            "vid-a",
            &path_a,
            Some("mf-a"),
            "manual_delete",
        )
        .await
        .unwrap();
        assert!(!file_a.exists() && !comp_a.exists());
        assert!(file_b.exists());
        let deleted_a = db.get_youtube_video("vid-a").await.unwrap().unwrap();
        assert_eq!(deleted_a.status, "deleted");
        assert!(db.get_media_file("mf-a").await.unwrap().is_none());

        let op_id = summary_a.recycle_operation_id.clone();
        assert_eq!(summary_a.occurrence_id, "occ-a1");
        let roots = [mounted.clone()];
        let binding_a = RestoreBinding {
            expected_source: FeedSource::YouTube,
            expected_item_id: "vid-a",
            expected_occurrence_id: &summary_a.occurrence_id,
            expected_receipt_id: &summary_a.receipt_id,
            allowed_roots: &roots,
        };

        // Preview succeeds without moving files or altering DB.
        let preview = restore_staged_feed_output(&db, &op_id, true, binding_a.clone())
            .await
            .unwrap();
        assert_eq!(preview["dry_run"], true);
        assert_eq!(preview["restorable"], true);
        assert_eq!(preview["writer_authorized"], true);
        assert!(!file_a.exists());

        // Cross-source / cross-item / wrong-occurrence / wrong-receipt binding fails closed on shared root.
        assert!(restore_staged_feed_output(
            &db,
            &op_id,
            true,
            RestoreBinding {
                expected_source: FeedSource::Rss,
                ..binding_a.clone()
            },
        )
        .await
        .is_err());
        assert!(restore_staged_feed_output(
            &db,
            &op_id,
            false,
            RestoreBinding {
                expected_item_id: "vid-b",
                ..binding_a.clone()
            },
        )
        .await
        .is_err());
        assert!(restore_staged_feed_output(
            &db,
            &op_id,
            false,
            RestoreBinding {
                expected_occurrence_id: "occ-b1",
                ..binding_a.clone()
            },
        )
        .await
        .is_err());
        assert!(restore_staged_feed_output(
            &db,
            &op_id,
            false,
            RestoreBinding {
                expected_receipt_id: "publication.youtube.v1.wrong:mf-a",
                ..binding_a.clone()
            },
        )
        .await
        .is_err());

        // If an occupant occupies the path, restore refuses fail-closed without disturbing staged bytes or vid-b.
        std::fs::write(&file_a, b"intruder-bytes").unwrap();
        assert!(
            restore_staged_feed_output(&db, &op_id, false, binding_a.clone())
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&file_a).unwrap(), b"intruder-bytes");
        std::fs::remove_file(&file_a).unwrap();

        // Strict writer fence blocks execution AND rolls back if triggered at the commit boundary.
        let mut commit_fenced = 0usize;
        let fenced_err =
            restore_staged_feed_output_with_auth(&db, &op_id, false, binding_a.clone(), || {
                commit_fenced += 1;
                async move {
                    if commit_fenced == 1 {
                        Ok(())
                    } else {
                        Err(MonarrError::Policy("fenced at commit point".into()))
                    }
                }
            })
            .await
            .expect_err("writer fence failure at commit boundary must fail and roll back");
        assert!(matches!(fenced_err, MonarrError::Policy(_)));
        assert!(
            !file_a.exists(),
            "rollback must move file_a back into recycle staging"
        );
        assert!(!comp_a.exists());

        // Reopen DB and apply restore; verify vid-a + companion + media_files + revision return.
        drop(db);
        let db = Database::open(&db_path).unwrap();
        let restored = restore_staged_feed_output(&db, &op_id, false, binding_a.clone())
            .await
            .unwrap();
        assert_eq!(restored["restored"], true);
        assert_eq!(std::fs::read(&file_a).unwrap(), bytes_a);
        assert!(comp_a.exists());
        let row_a = db.get_youtube_video("vid-a").await.unwrap().unwrap();
        assert_eq!(row_a.status, "downloaded");
        assert_eq!(row_a.media_file_id.as_deref(), Some("mf-a"));
        assert_eq!(row_a.file_path.as_deref(), Some(path_a.as_str()));
        assert!(db.get_media_file("mf-a").await.unwrap().is_some());

        // Replaying restore for the same operation fails closed as already restored.
        let replay_err = restore_staged_feed_output(&db, &op_id, false, binding_a.clone())
            .await
            .expect_err("restore replay must fail closed");
        assert!(matches!(replay_err, MonarrError::Policy(_)));

        // Simulate changed playlist: occ-a1 dropped (position=NULL), occ-b2 reordered; vid-b must remain untouched.
        db.with_conn(|conn| {
            conn.execute_batch(
                "UPDATE playlist_occurrences SET position = NULL WHERE occurrence_id = 'occ-a1';
                 UPDATE playlist_occurrences SET position = 0 WHERE occurrence_id = 'occ-b1';
                 INSERT INTO playlist_occurrences(account,provider,source,occurrence_id,video_id,position)
                 VALUES('','ytdlp','PL1','occ-b2','vid-b',1);",
            )
            .map_err(sql)
        })
        .await
        .unwrap();

        // Replaying the committed operation or removing vid-a again cannot touch vid-b.
        assert!(restore_staged_feed_output(&db, &op_id, false, binding_a)
            .await
            .is_err());
        assert_eq!(disk_stamp(&file_b), stamp_b);
        assert_eq!(std::fs::read(&file_b).unwrap(), bytes_b);
        let row_b = db.get_youtube_video("vid-b").await.unwrap().unwrap();
        assert_eq!(row_b.status, "downloaded");
        assert_eq!(row_b.media_file_id.as_deref(), Some("mf-b"));
    }

    #[tokio::test]
    async fn bound_restore_rejects_dropped_playlist_outside_roots_and_sqlite_writer_fence() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("yt-root-fence");
        let other_root = tmp.path().join("other-root");
        std::fs::create_dir_all(root.join("Playlist")).unwrap();
        std::fs::create_dir_all(&other_root).unwrap();
        let mounted = root.canonicalize().unwrap();
        let other_mounted = other_root.canonicalize().unwrap();

        let file_a = mounted.join("Playlist/ep-a.mp4");
        let bytes_a = b"fence-playlist-bytes";
        std::fs::write(&file_a, bytes_a).unwrap();
        let path_a = file_a.to_string_lossy().to_string();
        let root_str = mounted.to_string_lossy().to_string();
        let sha_a: Vec<u8> = Sha256::digest(bytes_a).to_vec();
        let id_a = StorageEngine::inspect_file(&file_a).unwrap();

        let db = Database::open(&tmp.path().join("fence-restore.db")).unwrap();
        let pa_sql = path_a.clone();
        db.with_conn(move |conn| {
            conn.execute_batch(&format!(
                "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                 VALUES('cat-pl2','channel_feed','Playlist2','{root_s}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
                 INSERT INTO youtube_channels(channel_id,title,channel_url,source_kind,playlist_id,catalog_item_id,created_at,updated_at)
                 VALUES('ch-pl2','Playlist2','https://youtube.com/playlist?list=PL2','playlist','PL2','cat-pl2','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
                 INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,imported_at)
                 VALUES('mf-2a','cat-pl2','{pa}',{sa},{da},{ia},'2026-01-01T00:00:00Z');
                 INSERT INTO youtube_videos(video_id,channel_id,title,webpage_url,status,media_file_id,file_path,file_size_bytes,downloaded_at,created_at,updated_at)
                 VALUES('vid-2a','ch-pl2','Ep 2A','https://youtube.com/watch?v=vid-2a','downloaded','mf-2a','{pa}',{sa},'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
                 INSERT INTO playlist_occurrences(account,provider,source,occurrence_id,video_id,position)
                 VALUES('','ytdlp','PL2','occ-2a','vid-2a',0);",
                root_s = sql_esc(Path::new(&root_str)),
                pa = sql_esc(Path::new(&pa_sql)),
                sa = bytes_a.len(),
                da = id_a.dev,
                ia = id_a.ino,
            ))
            .map_err(sql)?;
            conn.execute(
                "INSERT INTO media_file_revisions(media_file_id,sha256,stat_token) VALUES (?1,?2,'')",
                params!["mf-2a", sha_a],
            )
            .map_err(sql)?;
            Ok(())
        })
        .await
        .unwrap();

        let summary = recycle_and_commit_feed_output(
            &db,
            &mounted,
            FeedSource::YouTube,
            "vid-2a",
            &path_a,
            Some("mf-2a"),
            "manual_delete",
        )
        .await
        .unwrap();

        // Out-of-root boundary fails closed.
        let wrong_roots = [other_mounted];
        assert!(restore_staged_feed_output(
            &db,
            &summary.recycle_operation_id,
            true,
            RestoreBinding {
                expected_source: FeedSource::YouTube,
                expected_item_id: "vid-2a",
                expected_occurrence_id: &summary.occurrence_id,
                expected_receipt_id: &summary.receipt_id,
                allowed_roots: &wrong_roots,
            },
        )
        .await
        .is_err());

        let right_roots = [mounted.clone()];
        let binding = RestoreBinding {
            expected_source: FeedSource::YouTube,
            expected_item_id: "vid-2a",
            expected_occurrence_id: &summary.occurrence_id,
            expected_receipt_id: &summary.receipt_id,
            allowed_roots: &right_roots,
        };

        // Active SQLite writer fence without successor_active marks preview unauthorized & rejects commit.
        db.set_kv("transition:require_fence", &json!(true))
            .await
            .unwrap();
        let preview_fenced =
            restore_staged_feed_output(&db, &summary.recycle_operation_id, true, binding.clone())
                .await
                .unwrap();
        assert_eq!(preview_fenced["writer_authorized"], false);
        assert_eq!(preview_fenced["restorable"], false);
        assert!(restore_staged_feed_output(
            &db,
            &summary.recycle_operation_id,
            false,
            binding.clone(),
        )
        .await
        .is_err());
        assert!(!file_a.exists());

        // Clear strict fence, then drop playlist occurrence (position = NULL) -> fails closed.
        db.delete_kv("transition:require_fence").await.unwrap();
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE playlist_occurrences SET position = NULL WHERE occurrence_id = 'occ-2a'",
                [],
            )
            .map_err(sql)?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(restore_staged_feed_output(
            &db,
            &summary.recycle_operation_id,
            true,
            binding.clone(),
        )
        .await
        .is_err());

        // Restore occurrence position -> succeeds cleanly.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE playlist_occurrences SET position = 0 WHERE occurrence_id = 'occ-2a'",
                [],
            )
            .map_err(sql)?;
            Ok(())
        })
        .await
        .unwrap();
        let restored =
            restore_staged_feed_output(&db, &summary.recycle_operation_id, false, binding)
                .await
                .unwrap();
        assert_eq!(restored["restored"], true);
        assert_eq!(std::fs::read(&file_a).unwrap(), bytes_a);
    }

    #[tokio::test]
    async fn as26_restore_rejects_active_hashed_rss_publication_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let root = tmp.path().join("rss");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("ep.mp3");
        std::fs::write(&file, b"audio-bytes").unwrap();
        let p_str = file.to_string_lossy().into_owned();
        let seed = format!(
            "INSERT INTO rss_feeds(id,title,feed_url,enabled,output_root,retention_days,created_at,updated_at)
             VALUES ('f1','Show','https://example.org/rss',1,'{r}',30,'','');
             INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,file_path,created_at,updated_at)
             VALUES ('item-1','f1','g1','Ep 1','https://example.org/ep1.mp3','2026-01-01T00:00:00Z','downloaded','{p}','','');",
            r = sql_esc(&root),
            p = sql_esc(&file),
        );
        db.with_conn(move |c| c.execute_batch(&seed).map_err(sql))
            .await
            .unwrap();

        let summary = recycle_and_commit_feed_output(
            &db,
            &root,
            FeedSource::Rss,
            "item-1",
            &p_str,
            None,
            "manual_delete",
        )
        .await
        .unwrap();

        let hashed_key = super::super::feeds::rss_publication_key("item-1");
        db.set_kv(&hashed_key, &json!({ "committed": false }))
            .await
            .unwrap();

        let binding = RestoreBinding {
            expected_source: FeedSource::Rss,
            expected_item_id: "item-1",
            expected_occurrence_id: &summary.occurrence_id,
            expected_receipt_id: &summary.receipt_id,
            allowed_roots: std::slice::from_ref(&root),
        };
        assert!(matches!(
            restore_staged_feed_output(&db, &summary.recycle_operation_id, true, binding).await,
            Err(MonarrError::Policy(_))
        ));
    }

    #[tokio::test]
    async fn as28_reconcile_restoring_intent_completes_after_simulated_crash() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("restore_crash.db");
        let db = Database::open(&db_path).unwrap();
        let root = tmp.path().join("rss");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("ep.mp3");
        std::fs::write(&file, b"restore-me-bytes").unwrap();
        let p_str = file.to_string_lossy().into_owned();
        let seed = format!(
            "INSERT INTO rss_feeds(id,title,feed_url,enabled,output_root,retention_days,created_at,updated_at)
             VALUES ('f1','Show','https://example.org/rss',1,'{r}',30,'','');
             INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,file_path,created_at,updated_at)
             VALUES ('item-r','f1','gr','Ep R','https://example.org/epr.mp3','2026-01-01T00:00:00Z','downloaded','{p}','','');",
            r = sql_esc(&root),
            p = sql_esc(&file),
        );
        db.with_conn(move |c| c.execute_batch(&seed).map_err(sql))
            .await
            .unwrap();

        let summary = recycle_and_commit_feed_output(
            &db,
            &root,
            FeedSource::Rss,
            "item-r",
            &p_str,
            None,
            "manual_delete",
        )
        .await
        .unwrap();
        let op = summary.recycle_operation_id.clone();
        let committed_key = format!("feed.recycle.committed.v1.{op}");
        let raw_receipt = db.get_kv(&committed_key).await.unwrap().unwrap();
        let receipt: Receipt = serde_json::from_value(raw_receipt.clone()).unwrap();
        // Simulate crash: restoring intent written AND file moved back to original before commit_restore.
        db.set_kv(&format!("feed.recycle.restoring.v1.{op}"), &raw_receipt)
            .await
            .unwrap();
        receipt.move_files(true).unwrap();
        assert!(file.exists());
        drop(db);

        let db = Database::open(&db_path).unwrap();
        let reconciled =
            reconcile_recycle_intents(&db, FeedSource::Rss, std::slice::from_ref(&root))
                .await
                .unwrap();
        assert_eq!(reconciled, 1);
        let row = db.get_rss_feed_item("item-r").await.unwrap().unwrap();
        assert_eq!(row.status, "downloaded");
        assert!(db
            .get_kv(&format!("feed.recycle.restoring.v1.{op}"))
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_kv(&format!("feed.recycle.restored.v1.{op}"))
            .await
            .unwrap()
            .is_some());
    }
}
