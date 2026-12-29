//! Originals a person chose to delete because a verified copy replaced them.
//! Automation cannot retire these: they came from an earlier manager, and most
//! are one file of a larger torrent. The review only lifts the rule against
//! stopping an active seed. Tracker, seeder, reader and file checks all stay.
use super::*;
use crate::{tagging, ProtectedInodeContext};
#[cfg(test)]
use monarr_clients::QbittorrentBackend;
use monarr_clients::{FleetPayloadBlocker, FleetPayloadSnapshot, PayloadCheckFailure};
use monarr_core::{
    SafetyDecision, ScheduledWriteGate, TransferBackend, TransferFilePriority, TransferInfo,
};
use monarr_db::rusqlite::{Connection, TransactionBehavior};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod interrupted;
mod subtitles;
pub(super) use interrupted::pending as pending_review;
use subtitles::Subtitles;

const DELETED: &str = "library.storage.reviewed.v1.";
const RELEASED: &str = "library.storage.released.v1.";
const PROTECTED_CONTEXT_TTL: Duration = Duration::from_secs(5);

type CachedProtectedContext = (Instant, Arc<ProtectedInodeContext>);

/// Reusable session caches scoped to one cleanup job so concurrent workers
/// share a fingerprint-validated fleet snapshot and short-TTL inode context.
#[derive(Clone, Default)]
pub struct CleanupSession {
    fleet: Arc<tokio::sync::Mutex<Option<FleetPayloadSnapshot>>>,
    protected: Arc<tokio::sync::Mutex<Option<CachedProtectedContext>>>,
}

impl CleanupSession {
    pub async fn invalidate_fleet(&self) {
        *self.fleet.lock().await = None;
    }

    pub async fn invalidate_protected(&self) {
        *self.protected.lock().await = None;
    }

    async fn load_protected(&self, engine: &GuardianEngine) -> Result<Arc<ProtectedInodeContext>> {
        {
            let guard = self.protected.lock().await;
            if let Some((at, ref ctx)) = *guard {
                if at.elapsed() < PROTECTED_CONTEXT_TTL {
                    return Ok(Arc::clone(ctx));
                }
            }
        }
        let fresh = Arc::new(engine.store().load_protected_inode_context().await?);
        *self.protected.lock().await = Some((Instant::now(), Arc::clone(&fresh)));
        Ok(fresh)
    }
}

/// Distinguishes fleet-wide client blockers (fail-fast) from per-file holds.
#[derive(Debug)]
pub enum ReviewedDeleteError {
    FleetBlocker(Box<FleetPayloadBlocker>),
    Held(MonarrError),
    /// The operation reached the commit phase. Only reconciliation can say
    /// whether a failed purge actually removed the file.
    OutcomeUnknown,
}

impl ReviewedDeleteError {
    pub fn into_monarr_error(self) -> MonarrError {
        match self {
            Self::FleetBlocker(b) => MonarrError::Policy(b.message),
            Self::Held(err) => err,
            Self::OutcomeUnknown => MonarrError::Policy(interrupted::UNKNOWN.into()),
        }
    }
}

impl From<MonarrError> for ReviewedDeleteError {
    fn from(err: MonarrError) -> Self {
        Self::Held(err)
    }
}

/// Request for mixed reviewed cleanup (off-target and same-resolution pairs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewedRequest {
    pub old: String,
    pub keep: String,
    pub same_resolution: bool,
}

/// Evidence for the review screen. It authorizes nothing by itself.
#[derive(Clone, Debug, PartialEq)]
pub struct ReviewedOriginal {
    pub fingerprint: String,
    /// The library name shares its data with a download.
    pub linked: bool,
    /// That download's torrent was already removed by an earlier review.
    pub released: bool,
    /// Its own subtitle files, which are deleted with it.
    pub subtitles: Vec<PathBuf>,
}

/// Where the second name of a library file is, once no client can say so.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Released {
    info_hash: String,
    library: PathBuf,
    download: PathBuf,
    identity: FileIdentity,
}

struct Verified {
    pair: LocalPair,
    files: [FileIdentity; 2],
    released: Option<Released>,
    subtitles: Subtitles,
    subtitle_files: Vec<FileIdentity>,
    same_resolution: bool,
}

type Held = Cow<'static, str>;
type Row = (LocalPair, Option<Released>, Subtitles, bool);
type Rows = Result<Vec<std::result::Result<Row, Held>>>;

const CHUNK: usize = 16;

// Shown to a person in the result of a run, unlike automation's own holds.
fn held() -> MonarrError {
    MonarrError::Policy("A last check of the files, torrent or playback did not pass.".into())
}

fn db_error(e: monarr_db::rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn diagnose_pair_hold(
    c: &Connection,
    old: &str,
    new: &str,
    same_res: bool,
) -> Result<Option<Held>> {
    struct Flags {
        unmonitored: bool,
        keep_versions: bool,
        cross_seed_or_shared: bool,
        active_transfer_hold: bool,
        missing_kept_import: bool,
        not_sonarr_or_pref: bool,
        old_p: String,
        new_p: String,
        old_l: String,
        new_l: String,
        season: Option<i64>,
        number: Option<i64>,
        title: String,
        series: String,
    }
    let flags: Option<Flags> = c
        .prepare_cached(
            "SELECT
              (c.monitored=0 OR c.status IN ('retired','unmonitored')
                OR coalesce(n.monitored,1)=0
                OR (n.parent_node_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM catalog_nodes p
                    WHERE p.id=n.parent_node_id AND p.catalog_item_id=c.id AND p.monitored=1 AND p.node_kind='season'))),
              ((json_valid(c.metadata_json) AND json_type(c.metadata_json)='object'
                  AND EXISTS(SELECT 1 FROM json_each(c.metadata_json)
                    WHERE key IN ('keep_original','keep_existing','keep_versions','allow_dual_version') AND type<>'false'))
                OR (json_valid(n.domain_meta_json) AND json_type(n.domain_meta_json)='object'
                  AND EXISTS(SELECT 1 FROM json_each(n.domain_meta_json)
                    WHERE key IN ('keep_original','keep_existing','keep_versions','allow_dual_version') AND type<>'false'))),
              (EXISTS(SELECT 1 FROM crossseed_records x WHERE x.link_path=f.path
                  OR (f.source_info_hash IS NOT NULL AND (x.source_info_hash=f.source_info_hash COLLATE NOCASE
                      OR x.candidate_info_hash=f.source_info_hash COLLATE NOCASE)))
                OR EXISTS(SELECT 1 FROM transfer_file_bindings tfb
                  WHERE (tfb.media_file_id=f.id OR tfb.relative_path=f.path OR (tfb.dev=f.dev AND tfb.ino=f.ino))
                    AND (f.source_info_hash IS NULL OR tfb.info_hash<>f.source_info_hash COLLATE NOCASE))
                OR EXISTS(SELECT 1 FROM inode_index i
                  WHERE i.dev=f.dev AND i.ino=f.ino AND coalesce(i.source_transfer_hash,'')<>''
                    AND (f.source_info_hash IS NULL OR i.source_transfer_hash<>f.source_info_hash COLLATE NOCASE))),
              (EXISTS(SELECT 1 FROM transfer_bindings b
                  WHERE b.catalog_item_id=c.id
                    AND b.state NOT IN ('removed','deleted','failed')
                    AND (k.source_info_hash IS NULL OR b.info_hash<>k.source_info_hash COLLATE NOCASE)
                    AND (f.source_info_hash IS NULL OR b.info_hash<>f.source_info_hash COLLATE NOCASE)
                    AND (n.id IS NULL OR NOT json_valid(b.node_ids_json) OR json_array_length(b.node_ids_json)=0
                         OR EXISTS(SELECT 1 FROM json_each(b.node_ids_json) WHERE value=n.id)))
                OR (f.source_info_hash IS NOT NULL AND EXISTS(SELECT 1 FROM transfer_resolution_holds h
                    WHERE (h.source='snapshot' AND h.row_key=f.source_info_hash COLLATE NOCASE)
                       OR (h.source='slot' AND lower(h.row_key)>=lower(f.source_info_hash)||':' AND lower(h.row_key)<lower(f.source_info_hash)||';')))),
              NOT EXISTS(SELECT 1 FROM import_effects e JOIN media_file_revisions s ON s.media_file_id=k.id
                  WHERE e.media_file_id=k.id AND e.catalog_item_id=c.id AND e.kind=c.kind
                    AND e.revision=s.sha256 AND e.imported_at=k.imported_at),
              (f.id NOT LIKE 'sonarr:ef:%'
                OR NOT EXISTS(SELECT 1 FROM kv_settings a WHERE n.id IS NOT NULL
                    AND a.key='library.storage.episode_preference.v1.'||n.id)),
              f.path, k.path, d.languages_json, j.languages_json,
              n.index_number, n.secondary_index, n.title, c.title
             FROM media_files f
             JOIN catalog_items c ON c.id=f.catalog_item_id
             JOIN media_files k ON k.id=?2
             LEFT JOIN media_file_details d ON d.media_file_id=f.id
             LEFT JOIN media_file_details j ON j.media_file_id=k.id
             LEFT JOIN catalog_nodes n ON n.catalog_item_id=c.id AND n.id=json_extract(d.node_ids_json,'$[0]')
             WHERE f.id=?1",
        )
        .and_then(|mut q| {
            q.query_row([old, new], |r| {
                Ok(Flags {
                    unmonitored: r.get(0)?,
                    keep_versions: r.get(1)?,
                    cross_seed_or_shared: r.get(2)?,
                    active_transfer_hold: r.get(3)?,
                    missing_kept_import: r.get(4)?,
                    not_sonarr_or_pref: r.get(5)?,
                    old_p: r.get(6)?,
                    new_p: r.get(7)?,
                    old_l: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                    new_l: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                    season: r.get(10)?,
                    number: r.get(11)?,
                    title: r.get::<_, Option<String>>(12)?.unwrap_or_default(),
                    series: r.get(13)?,
                })
            })
            .optional()
        })
        .map_err(db_error)?;
    let Some(f) = flags else {
        return Ok(None);
    };
    if f.unmonitored {
        return Ok(Some("Show, season, or episode is unmonitored.".into()));
    }
    if f.keep_versions {
        return Ok(Some(
            "Show or episode is marked to keep multiple versions.".into(),
        ));
    }
    if f.cross_seed_or_shared {
        return Ok(Some(
            "File is linked to a cross-seed or another tracked transfer.".into(),
        ));
    }
    if f.active_transfer_hold {
        return Ok(Some(
            "An active download or transfer hold exists for this episode.".into(),
        ));
    }
    if let (Some(season), Some(number)) = (f.season, f.number) {
        let ep = episode::Episode {
            series: f.series,
            season,
            number,
            title: f.title,
        };
        if !ep.can_retire(Path::new(&f.old_p), Path::new(&f.new_p)) {
            return Ok(Some(
                "Episode labels in the filenames do not match clearly.".into(),
            ));
        }
        match (languages(&f.old_l), languages(&f.new_l)) {
            (None, _) | (_, None) => {
                return Ok(Some(
                    "Missing audio language details for one of the copies.".into(),
                ));
            }
            (Some(old_set), Some(new_set)) if !same_res && old_set != new_set => {
                return Ok(Some(
                    "The two copies have different audio languages.".into(),
                ));
            }
            (Some(old_set), Some(new_set)) if same_res && !old_set.is_subset(&new_set) => {
                return Ok(Some(
                    "The smaller copy lacks one of its audio languages.".into(),
                ));
            }
            _ => {}
        }
    }
    if !same_res {
        if f.missing_kept_import {
            return Ok(Some(
                "The kept copy does not have a verified import record yet.".into(),
            ));
        }
        if f.not_sonarr_or_pref {
            return Ok(Some(
                "This original was not imported by Sonarr or is missing its episode preference receipt.".into(),
            ));
        }
    }
    Ok(None)
}

// The pair query is one strict yes or no. Name the causes a person can act on.
fn hold_reason(c: &Connection, old: &str, new: &str) -> Result<Held> {
    let [unhashed, recovery, busy]: [bool; 3] = c
        .prepare_cached(
            "SELECT NOT EXISTS(SELECT 1 FROM media_file_revisions WHERE media_file_id=?1),
              EXISTS(SELECT 1 FROM kv_settings WHERE key='library.duplicates.v1.'||?1),
              EXISTS(SELECT 1 FROM media_files f JOIN postprocess_jobs j ON j.catalog_item_id=f.catalog_item_id
                WHERE f.id=?1 AND j.status IN ('queued','pending','running','retry_wait'))",
        )
        .and_then(|mut q| q.query_row([old], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?])))
        .map_err(db_error)?;
    if unhashed {
        return Ok("No recorded checksum for this file yet.".into());
    }
    if recovery {
        return Ok("Already handled in the title's duplicate review.".into());
    }
    if busy {
        return Ok("Work is still queued for this title.".into());
    }
    match unmatched_videos(c, old, new)?.as_slice() {
        [] => {}
        [name] => {
            return Ok(format!(
                "This video has no episode in Monarr and could be the same one: {name}"
            )
            .into());
        }
        [name, rest @ ..] => {
            return Ok(format!(
                "These videos have no episode in Monarr and could be the same one: {name} and {} more",
                rest.len()
            )
            .into());
        }
    }
    if let Some(specific) = diagnose_pair_hold(c, old, new, false)? {
        return Ok(specific);
    }
    Ok("Monarr can’t confirm its import record, episode match or languages.".into())
}

fn hold_reason_same_resolution(c: &Connection, old: &str, new: &str) -> Result<Held> {
    let [old_unhashed, new_unhashed, recovery, busy, same_size_diff_hash, same_torrent]: [bool; 6] =
        c.prepare_cached(
            "SELECT
              NOT EXISTS(SELECT 1 FROM media_file_revisions WHERE media_file_id=?1 AND length(sha256)=32),
              NOT EXISTS(SELECT 1 FROM media_file_revisions WHERE media_file_id=?2 AND length(sha256)=32),
              EXISTS(SELECT 1 FROM kv_settings WHERE key IN ('library.duplicates.v1.'||?1,'library.duplicates.v1.'||?2)),
              EXISTS(SELECT 1 FROM media_files f JOIN postprocess_jobs j ON j.catalog_item_id=f.catalog_item_id
                WHERE f.id=?1 AND j.status IN ('queued','pending','running','retry_wait')),
              EXISTS(SELECT 1 FROM media_files f JOIN media_files k ON k.id=?2
                JOIN media_file_revisions r ON r.media_file_id=f.id
                JOIN media_file_revisions s ON s.media_file_id=k.id
                WHERE f.id=?1 AND f.size_bytes=k.size_bytes AND r.sha256<>s.sha256),
              EXISTS(SELECT 1 FROM media_files f JOIN media_files k ON k.id=?2
                WHERE f.id=?1 AND f.source_info_hash IS NOT NULL
                  AND lower(f.source_info_hash)=lower(k.source_info_hash))",
        )
        .and_then(|mut q| {
            q.query_row([old, new], |r| {
                Ok([
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ])
            })
        })
        .map_err(db_error)?;
    if old_unhashed {
        return Ok("No recorded checksum for this file yet.".into());
    }
    if new_unhashed {
        return Ok("No recorded checksum for the smaller copy yet.".into());
    }
    if recovery {
        return Ok("Already handled in the title's duplicate review.".into());
    }
    if busy {
        return Ok("Work is still queued for this title.".into());
    }
    if same_size_diff_hash {
        return Ok("Same size, but different checksums. Keep both copies.".into());
    }
    if same_torrent {
        return Ok("Both copies belong to the same torrent.".into());
    }
    let unmatched = unmatched_videos(c, old, new)?;
    match unmatched.as_slice() {
        [] => {}
        [name] => {
            return Ok(format!(
                "This video has no episode in Monarr and could be the same one: {name}"
            )
            .into());
        }
        [name, rest @ ..] => {
            return Ok(format!(
                "These videos have no episode in Monarr and could be the same one: {name} and {} more",
                rest.len()
            )
            .into());
        }
    }
    if let Some(specific) = diagnose_pair_hold(c, old, new, true)? {
        return Ok(specific);
    }
    Ok(
        "Monarr can’t confirm this same-resolution pair, its transfer holds, or its file safety."
            .into(),
    )
}

impl LocalPair {
    fn verified(
        self,
        released: Option<Released>,
        subtitles: Subtitles,
        same_resolution: bool,
    ) -> std::result::Result<Verified, Held> {
        let files = self
            .inspect_videos(&self.original)
            .ok_or("One of the two files is missing or out of place.")?;
        if self.mapping != files.each_ref().map(|f| (f.dev, f.ino, f.size_bytes)) {
            return Err("A file changed on disk after it was verified.".into());
        }
        let released = released.filter(|r| {
            r.library == self.original
                && r.identity == files[0]
                && StorageEngine::inspect_file(&r.download).is_ok_and(|id| id == files[0])
        });
        if files[0].nlink > 2 {
            return Err("More than one other file shares its data.".into());
        }
        Ok(Verified {
            subtitle_files: subtitles.inspect(&self, &files[1], None)?,
            subtitles,
            released: released.filter(|_| files[0].nlink == 2),
            pair: self,
            files,
            same_resolution,
        })
    }
}

impl Verified {
    // Leaves out catalog timestamps. A metadata refresh during a long run must
    // not void the review. Every deletion repeats the full pair query anyway.
    fn fingerprint(&self, old: &str, new: &str) -> String {
        let p = &self.pair;
        let domain = if self.same_resolution {
            "reviewed.same_res.v1"
        } else {
            "reviewed.v2"
        };
        monarr_core::compute_policy_digest(
            &json!([
                domain,
                old,
                new,
                p.item,
                p.episode,
                p.original,
                p.kept,
                p.original_digest,
                p.kept_sha256,
                p.dimensions,
                self.files,
                self.subtitles.own,
                self.subtitle_files
            ])
            .to_string(),
            None,
        )
    }
}

/// Re-reads everything the review relied on just before the client is told to
/// drop the torrent.
pub(crate) struct PackGuard {
    engine: GuardianEngine,
    gate: Arc<dyn ScheduledWriteGate>,
    client: Arc<dyn TransferBackend>,
    policy: StoragePolicy,
    original: TransferInfo,
    decision: SafetyDecision,
    files: Vec<(String, String, String, bool)>,
}

fn same_pack(a: &TransferInfo, b: &TransferInfo) -> bool {
    tagging::same_observation(a, b).is_ok()
        && a.save_path == b.save_path
        && a.category == b.category
        && a.tags == b.tags
        && a.state == b.state
        && a.is_private == b.is_private
        && a.tracker_domain == b.tracker_domain
        && a.total_bytes == b.total_bytes
        && b.progress == 1.0
        && b.ratio >= a.ratio
        && b.seed_time_secs >= a.seed_time_secs
        && a.files.len() == b.files.len()
        && a.files.iter().zip(&b.files).all(|(x, y)| {
            x.path == y.path
                && x.index == y.index
                && x.size_bytes == y.size_bytes
                && x.priority == y.priority
        })
}

impl PackGuard {
    pub(crate) async fn before_detach(&self, current: &TransferInfo) -> Result<()> {
        tagging::same_observation(&self.original, current)?;
        let e = &self.engine;
        let hash = &self.original.info_hash;
        let fresh = e
            .inspect_cleared_seed(self.client.as_ref(), hash, &self.policy, true)
            .await?;
        self.client.validate_removal(&fresh)?;
        e.check_recycle_authority(&self.gate, MediaKind::Tv, &self.policy)
            .await?;
        let local_original =
            crate::withdrawal::localize_transfer(self.client.as_ref(), &self.original)?;
        let decision = e.seed_decision(&local_original, &self.policy)?;
        let clients = e.transfers.bt_backends().await;
        for other in clients.iter().filter(|c| !Arc::ptr_eq(c, &self.client)) {
            if other.get_transfer(hash).await?.is_some() {
                return Err(held());
            }
        }
        if !same_pack(&self.original, &fresh)
            || decision.policy_digest != self.decision.policy_digest
            || !clients.iter().any(|c| Arc::ptr_eq(c, &self.client))
            || e.db.transfer_hash_is_restricted(hash).await?
            || !e.reviewed_unchanged(&self.files).await?
            || e.playback_hold().is_none_or(|check| check())
        {
            return Err(held());
        }
        Ok(())
    }
}

/// Both the original commit and a later catalog-only repair must prove the
/// same ownership, pairing, subtitle rows and current episode pointer.
fn record_retirement(
    tx: &monarr_db::rusqlite::Transaction<'_>,
    old: &str,
    new: &str,
    p: &LocalPair,
    subtitles: &Subtitles,
    verified_same_res: bool,
) -> Result<()> {
    let pair_ok = if verified_same_res {
        lookup_same_resolution_bound(tx, old, new)?.as_ref() == Some(p)
    } else {
        lookup_bound(tx, old, new, Original::Reviewed)?.as_ref() == Some(p)
    };
    if !pair_ok
        || &subtitles::load(tx, old, new)? != subtitles
        || tx
            .execute(
                "UPDATE media_files SET superseded=1 WHERE id=?1 AND superseded=0",
                [old],
            )
            .map_err(db_error)?
            != 1
    {
        return Err(held());
    }
    if verified_same_res {
        if let Some(node_id) = &p.node_id {
            let now = Utc::now().to_rfc3339();
            let updated = tx
            .execute(
                "UPDATE catalog_nodes
                 SET domain_meta_json = json_set(
                         json_remove(
                             CASE WHEN json_valid(domain_meta_json) AND json_type(domain_meta_json)='object'
                                  THEN domain_meta_json ELSE '{}' END,
                             '$.dated_tv_file_id', '$.dated_tv_observation'
                         ),
                         '$.episode_file_id', ?2
                     ),
                     updated_at = ?3
                 WHERE id = ?1 AND catalog_item_id = ?4
                   AND (domain_meta_json IS NULL OR (
                       json_valid(domain_meta_json) AND json_type(domain_meta_json)='object'
                       AND (json_extract(domain_meta_json,'$.episode_file_id') IS NULL
                            OR json_extract(domain_meta_json,'$.episode_file_id') IN (?5,?2))
                       AND (json_extract(domain_meta_json,'$.dated_tv_file_id') IS NULL
                            OR json_extract(domain_meta_json,'$.dated_tv_file_id') IN (?5,?2))))",
                params![node_id, new, &now, &p.item, old],
            )
            .map_err(db_error)?;
            let pointed: Option<String> = tx
            .query_row(
                "SELECT json_extract(domain_meta_json,'$.episode_file_id') FROM catalog_nodes WHERE id=?1",
                [node_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_error)?
            .flatten();
            if updated != 1 || pointed.as_deref() != Some(new) {
                return Err(held());
            }
        }
    }
    tx.execute(
        "DELETE FROM kv_settings WHERE key=?1",
        [format!("{RELEASED}{old}")],
    )
    .map_err(db_error)?;
    Ok(())
}

impl GuardianEngine {
    async fn verified_originals(
        &self,
        pairs: Vec<ReviewedRequest>,
    ) -> Result<Vec<std::result::Result<Verified, Held>>> {
        let target = StoragePolicy::load(&self.db).await?.target_resolution;
        // One connection serves the whole app. Give it back between chunks so a
        // library of candidates cannot hold up everything else.
        let mut rows = Vec::with_capacity(pairs.len());
        for chunk in pairs.chunks(CHUNK) {
            rows.extend(self.pair_rows(chunk.to_vec(), target).await?);
        }
        tokio::task::spawn_blocking(move || {
            rows.into_iter()
                .map(|row| {
                    row.and_then(|(pair, released, subs, same_resolution)| {
                        pair.verified(released, subs, same_resolution)
                    })
                })
                .collect()
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))
    }

    async fn pair_rows(&self, pairs: Vec<ReviewedRequest>, target: StorageResolution) -> Rows {
        self.db
            .with_conn_background(move |c| {
                let holds = interrupted::Holds::load(c)?;
                pairs
                    .iter()
                    .map(|req| {
                        let (old, new) = (req.old.as_str(), req.keep.as_str());
                        if holds.protects(old, new) {
                            return Ok(Err(interrupted::UNKNOWN.into()));
                        }
                        let pair = if req.same_resolution {
                            let Some(pair) = lookup_same_resolution_bound(c, old, new)? else {
                                return Ok(Err(hold_reason_same_resolution(c, old, new)?));
                            };
                            pair
                        } else {
                            let Some(pair) = lookup_bound(c, old, new, Original::Reviewed)? else {
                                return Ok(Err(hold_reason(c, old, new)?));
                            };
                            if pair.identical || !pair.manual_match(target) {
                                return Ok(Err(
                                    "Your saved resolution no longer matches this pair.".into(),
                                ));
                            }
                            pair
                        };
                        if monarr_db::video_reservations::ensure_catalog_acquisition_allowed(
                            c, &pair.item,
                        )
                        .is_err()
                        {
                            return Ok(Err("Paused until a kept download is reviewed.".into()));
                        }
                        let released = c
                            .prepare_cached("SELECT value_json FROM kv_settings WHERE key=?1")
                            .and_then(|mut q| {
                                q.query_row([format!("{RELEASED}{old}")], |r| r.get::<_, String>(0))
                                    .optional()
                            })
                            .map_err(db_error)?
                            .and_then(|raw| serde_json::from_str(&raw).ok());
                        Ok(Ok((
                            pair,
                            released,
                            subtitles::load(c, old, new)?,
                            req.same_resolution,
                        )))
                    })
                    .collect()
            })
            .await
    }

    /// One answer per `(original, keeper)` pair, in order. Reads the catalog
    /// and file names only. No hashing and no client requests.
    pub async fn reviewed_originals(
        &self,
        pairs: Vec<(String, String)>,
    ) -> Result<Vec<std::result::Result<ReviewedOriginal, Held>>> {
        let requests = pairs
            .into_iter()
            .map(|(old, keep)| ReviewedRequest {
                old,
                keep,
                same_resolution: false,
            })
            .collect();
        self.reviewed_originals_mixed(requests).await
    }

    /// Same as `reviewed_originals`, supporting both off-target and
    /// same-resolution TV duplicate requests in one batched lookup.
    pub async fn reviewed_originals_mixed(
        &self,
        pairs: Vec<ReviewedRequest>,
    ) -> Result<Vec<std::result::Result<ReviewedOriginal, Held>>> {
        let rows = self.verified_originals(pairs.clone()).await?;
        Ok(rows
            .into_iter()
            .zip(&pairs)
            .map(|(row, req)| {
                row.map(|v| ReviewedOriginal {
                    fingerprint: v.fingerprint(&req.old, &req.keep),
                    linked: v.files[0].nlink == 2,
                    released: v.released.is_some(),
                    subtitles: v.subtitles.own.into_iter().map(|s| s.path).collect(),
                })
            })
            .collect())
    }

    async fn reviewed_unchanged(&self, files: &[(String, String, String, bool)]) -> Result<bool> {
        let pairs = files
            .iter()
            .map(|(old, keep, _, same_resolution)| ReviewedRequest {
                old: old.clone(),
                keep: keep.clone(),
                same_resolution: *same_resolution,
            })
            .collect();
        let rows = self.verified_originals(pairs).await?;
        Ok(!files.is_empty()
            && rows
                .iter()
                .zip(files)
                .all(|(row, (old, new, expected, same_res))| {
                    row.as_ref().is_ok_and(|v| {
                        v.same_resolution == *same_res && v.fingerprint(old, new) == *expected
                    })
                }))
    }

    // Written before the detach. Once the torrent is gone nothing else knows
    // the download name, and files the person kept need it for a later review.
    async fn record_download_names(
        &self,
        client: &dyn TransferBackend,
        t: &TransferInfo,
        required: &[(String, String, String, bool)],
    ) -> Result<()> {
        let mut paths = Vec::new();
        for f in &t.files {
            if f.priority == TransferFilePriority::DoNotDownload {
                continue;
            }
            paths.push(client.translate_remote_to_local(&f.path)?);
        }
        let roots = self.download_roots.clone();
        let names = tokio::task::spawn_blocking(move || {
            let mut names = HashMap::new();
            for path in paths {
                let id = StorageEngine::inspect_file(&path)?;
                let safe = roots.iter().any(|r| path.starts_with(r))
                    && path.canonicalize()? == path
                    && id.ino != 0;
                if !safe || names.insert((id.dev, id.ino), (path, id)).is_some() {
                    return Err(held());
                }
            }
            Ok(names)
        })
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))??;
        let hash = t.info_hash.clone();
        let receipts = self
            .db
            .with_conn(move |c| {
                let mut query = c
                    .prepare_cached(
                        "SELECT id,path FROM media_files WHERE dev=?1 AND ino=?2 AND superseded=0",
                    )
                    .map_err(db_error)?;
                let mut out = Vec::new();
                for ((dev, ino), (download, identity)) in names {
                    let rows = query
                        .query_map(params![dev as i64, ino as i64], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .and_then(|rows| rows.collect::<monarr_db::rusqlite::Result<Vec<_>>>())
                        .map_err(db_error)?;
                    // Two catalog rows for one file leave no single owner.
                    if let [(id, library)] = rows.as_slice() {
                        if identity.nlink == 2 && Path::new(library) != download {
                            out.push((
                                id.clone(),
                                json!(Released {
                                    info_hash: hash.clone(),
                                    library: library.into(),
                                    download,
                                    identity,
                                }),
                            ));
                        }
                    }
                }
                Ok(out)
            })
            .await?;
        if !required
            .iter()
            .all(|(old, ..)| receipts.iter().any(|(id, _)| id == old))
        {
            return Err(held());
        }
        let receipts: Vec<_> = receipts
            .iter()
            .map(|(id, v)| (format!("{RELEASED}{id}"), v))
            .collect();
        let batch: Vec<_> = receipts.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        self.db.set_kv_batch(&batch).await
    }

    pub async fn saved_storage_policy(&self) -> Result<StoragePolicy> {
        StoragePolicy::load(&self.db).await
    }

    /// Say now, in the review, if this torrent could not be stopped anyway.
    pub async fn release_allowed(&self, policy: &StoragePolicy, hash: &str) -> bool {
        let Ok(client) = self.resolve_unique_bt_owner(hash).await else {
            return false;
        };
        let Ok(seed) = self
            .inspect_cleared_seed(client.as_ref(), hash, policy, true)
            .await
        else {
            return false;
        };
        let Ok(local_seed) = crate::withdrawal::localize_transfer(client.as_ref(), &seed) else {
            return false;
        };
        client.validate_removal(&seed).is_ok()
            && self.seed_decision(&local_seed, policy).is_ok()
            && !self
                .db
                .transfer_hash_is_restricted(hash)
                .await
                .unwrap_or(true)
    }

    /// Stop one torrent that holds reviewed originals. Its data stays on disk.
    /// `files` lists `(original, keeper, fingerprint)` exactly as reviewed.
    pub async fn release_reviewed(
        &self,
        policy: &StoragePolicy,
        hash: &str,
        files: &[(String, String, String)],
    ) -> Result<()> {
        let mixed: Vec<_> = files
            .iter()
            .map(|(old, keep, fp)| (old.clone(), keep.clone(), fp.clone(), false))
            .collect();
        self.release_reviewed_mixed(policy, hash, &mixed).await
    }

    /// Stop one torrent holding off-target and/or same-resolution reviewed originals.
    /// Each tuple is `(original, keeper, fingerprint, same_resolution)`.
    pub async fn release_reviewed_mixed(
        &self,
        policy: &StoragePolicy,
        hash: &str,
        files: &[(String, String, String, bool)],
    ) -> Result<()> {
        let _lock = self.audit_lock.lock().await;
        let client = self.resolve_unique_bt_owner(hash).await?;
        let gate = self.scheduled_write_gate().ok_or_else(held)?;
        let _permit = ScheduledWritePermit::acquire(
            Some(gate.as_ref()),
            "library_storage",
            Some(MediaKind::Tv),
        )
        .await?;
        self.check_recycle_authority(&gate, MediaKind::Tv, policy)
            .await?;
        let (audit, rows) = self.audit_with_policies(false).await?;
        if audit.hydration_degraded
            || audit.fleet_ip_limit_exceeded
            || rows
                .iter()
                .filter(|(t, _)| t.info_hash.eq_ignore_ascii_case(hash))
                .count()
                != 1
        {
            return Err(held());
        }
        let original = self
            .inspect_cleared_seed(client.as_ref(), hash, policy, true)
            .await?;
        let local_original = crate::withdrawal::localize_transfer(client.as_ref(), &original)?;
        let decision = self.seed_decision(&local_original, policy)?;
        let guard = PackGuard {
            engine: self.clone(),
            gate,
            client: client.clone(),
            policy: policy.clone(),
            original: original.clone(),
            decision: decision.clone(),
            files: files.to_vec(),
        };
        guard.before_detach(&original).await?;
        self.record_download_names(client.as_ref(), &original, files)
            .await?;
        let (deleted, owner) = Box::pin(tagging::detach_with_final_check(
            &self.transfers,
            &self.db,
            &original,
            DeletePolicy::TorrentOnly,
            false,
            self.active_reader_check(),
            Some(decision.facts),
            Some(Arc::new(DetachGuard::Pack(Box::new(guard)))),
        ))
        .await?;
        if let Some(owner) = &owner {
            self.db.confirm_torrent_removal(owner).await?;
        }
        self.withdrawal_event(&original, "released", Some(policy.target_resolution))
            .await?;
        if deleted != 0 {
            return Err(held());
        }
        Ok(())
    }

    /// Permanently delete one reviewed original with its own subtitles, and
    /// return the video's size. Verify both video revisions and the subtitle
    /// contents. Leave the kept copy and its subtitles untouched.
    pub async fn delete_reviewed(
        &self,
        policy: &StoragePolicy,
        old: &str,
        new: &str,
        bin: &Path,
        expected: &str,
    ) -> Result<u64> {
        self.delete_reviewed_mixed(policy, old, new, bin, expected, false)
            .await
    }

    /// Preflights the download-client fleet for any issue that would block every
    /// cleanup deletion (missing file on disk, unreadable path, empty file list).
    pub async fn preflight_cleanup_fleet(&self) -> Result<Option<FleetPayloadBlocker>> {
        self.transfers.preflight_fleet_payloads().await
    }

    /// Same as `delete_reviewed`, supporting same-resolution TV duplicate pairs
    /// (`same_resolution = true`) with atomic `episode_file_id` repointing.
    pub async fn delete_reviewed_mixed(
        &self,
        policy: &StoragePolicy,
        old: &str,
        new: &str,
        bin: &Path,
        expected: &str,
        same_resolution: bool,
    ) -> Result<u64> {
        let session = CleanupSession::default();
        self.delete_reviewed_mixed_with_session(
            &session,
            policy,
            old,
            new,
            bin,
            expected,
            same_resolution,
        )
        .await
        .map_err(ReviewedDeleteError::into_monarr_error)
    }

    /// Two-phase reviewed deletion optimized for batch runs:
    /// - Phase 1 (lock-free, concurrent across workers): verifies metadata,
    ///   original/kept revisions, live ffprobe streams, subtitles, and ONE
    ///   batched fleet payload snapshot check (video + all subtitles).
    /// - Phase 2 (brief `audit_lock` commit): acquires write/file locks,
    ///   rechecks authority/playback/protected-inodes/snapshot, enters SQLite
    ///   `IMMEDIATE` tx, rechecks `ra.check_current`/`rb.check_current`, and purges.
    #[allow(clippy::too_many_arguments)]
    pub async fn delete_reviewed_mixed_with_session(
        &self,
        session: &CleanupSession,
        policy: &StoragePolicy,
        old: &str,
        new: &str,
        bin: &Path,
        expected: &str,
        same_resolution: bool,
    ) -> std::result::Result<u64, ReviewedDeleteError> {
        // ---- Phase 1: lock-free concurrent verification ----
        let gate = self.scheduled_write_gate().ok_or_else(held)?;
        let idle = || self.playback_hold().is_some_and(|playing| !playing());
        let Verified {
            pair: p,
            files,
            released,
            subtitles,
            subtitle_files,
            same_resolution: verified_same_res,
        } = self
            .verified_originals(vec![ReviewedRequest {
                old: old.into(),
                keep: new.into(),
                same_resolution,
            }])
            .await?
            .pop()
            .ok_or_else(held)?
            .and_then(|v| {
                (v.same_resolution == same_resolution && v.fingerprint(old, new) == expected)
                    .then_some(v)
                    .ok_or("The file or its copy changed after the review.".into())
            })
            .map_err(|reason| MonarrError::Policy(reason.into()))?;
        let identity = &files[0];
        if !idle() || (identity.nlink == 2) != released.is_some() {
            return Err(held().into());
        }
        let (Some(a), Some(b)) = (
            self.db.get_media_file(old).await?,
            self.db.get_media_file(new).await?,
        ) else {
            return Err(held().into());
        };
        if a.path != p.original || b.path != p.kept {
            return Err(held().into());
        }
        StorageEngine::new(self.db.clone())
            .ensure_public_paths(
                &[a.path.as_path(), &b.path]
                    .into_iter()
                    .chain(subtitles.own.iter().map(|s| s.path.as_path()))
                    .collect::<Vec<_>>(),
            )
            .await?;

        let (pair_sub, subs_clone, kept) = (p.clone(), subtitles.clone(), files[1].clone());
        let streams_fut = async {
            if verified_same_res {
                same_resolution_streams_match(
                    bin,
                    &a.path,
                    &b.path,
                    p.dimensions[0],
                    &p.languages.0,
                    &p.languages.1,
                )
                .await
            } else {
                streams_match(bin, &a.path, &b.path, policy.target_resolution).await
            }
        };
        let (ra_res, rb_res, streams_ok, sub_read) = tokio::join!(
            self.db.verify_original_for_deletion(&a, &p.original_digest),
            self.db.verify_kept_file_revision(&b, &p.kept_sha256),
            streams_fut,
            tokio::task::spawn_blocking(move || {
                let mut checks = Vec::new();
                let read = subs_clone.inspect(&pair_sub, &kept, Some(&mut checks));
                (read, checks)
            }),
        );
        let ra = ra_res?;
        let rb = rb_res?;
        if ra.sha256() != p.original_digest || rb.sha256() != p.kept_sha256 {
            return Err(MonarrError::Policy(
                "The file contents no longer match their recorded checksums.".into(),
            )
            .into());
        }
        if !streams_ok {
            return Err(MonarrError::Policy(
                if verified_same_res {
                    "Could not verify matching resolution, duration, audio and subtitle tracks. Compare both copies before trying again."
                } else {
                    "The two files no longer have the same length or expected resolution."
                }
                .into(),
            )
            .into());
        }
        let (read, subtitle_checks) = sub_read.map_err(|e| MonarrError::Internal(e.to_string()))?;
        if read.as_ref() != Ok(&subtitle_files) || subtitle_checks.len() != subtitles.own.len() {
            return Err(
                MonarrError::Policy("Its subtitles changed after the review.".into()).into(),
            );
        }

        let mut targets = Vec::with_capacity(1 + subtitles.own.len());
        targets.push((identity.clone(), a.path.clone(), a.path.clone()));
        for (s, id) in subtitles.own.iter().zip(&subtitle_files) {
            targets.push((id.clone(), s.path.clone(), s.path.clone()));
        }
        let released_hash = released.as_ref().map(|r| r.info_hash.as_str());
        let map_payload_err = |err: PayloadCheckFailure| match err {
            PayloadCheckFailure::FleetBlocker(b) => ReviewedDeleteError::FleetBlocker(b),
            other => ReviewedDeleteError::Held(other.into_monarr_error()),
        };
        self.transfers
            .verify_batch_payloads_with_snapshot(&session.fleet, released_hash, &targets)
            .await
            .map_err(map_payload_err)?;

        // ---- Phase 2: brief atomic commit under audit_lock ----
        let _lock = self.audit_lock.lock().await;
        let _permit =
            ScheduledWritePermit::acquire(Some(gate.as_ref()), "library_storage", Some(p.kind))
                .await?;
        let _commit = self.lock_storage_policy().await;
        self.check_recycle_authority(&gate, p.kind, policy).await?;
        if !idle() || self.transfers.bt_backends().await.is_empty() {
            return Err(held().into());
        }
        // An opaque name for the single-link purge to prove unused. This path
        // never moves a file into recovery.
        let recovery = a
            .path
            .parent()
            .ok_or_else(held)?
            .join(".monarr-recycle")
            .join(monarr_core::compute_policy_digest(expected, None));
        let file_lock = match &released {
            Some(r) => StorageEngine::lock_released_pair(&a.path, &r.download, identity)?,
            None => StorageEngine::lock_recycle_pair(&a.path, &recovery, identity)?,
        };
        let subtitle_locks = subtitles
            .own
            .iter()
            .zip(&subtitle_files)
            .map(|(s, id)| StorageEngine::lock_recycle_pair(&s.path, &recovery, id))
            .collect::<Result<Vec<_>>>()?;
        let ctx = session.load_protected(self).await?;
        if ctx.crossseed_paths.contains(&a.path)
            || subtitles.own.iter().any(|s| {
                ctx.crossseed_paths.contains(&s.path) || ctx.library_paths.contains(&s.path)
            })
            || !ctx.library_paths.contains(&a.path)
            || !ctx.library_paths.contains(&b.path)
            || released.as_ref().is_some_and(|r| {
                ctx.crossseed_paths.contains(&r.download)
                    || ctx.library_paths.contains(&r.download)
                    || ctx.crossseed_hashes.contains(&r.info_hash)
            })
        {
            return Err(held().into());
        }
        self.transfers
            .verify_batch_payloads_with_snapshot(&session.fleet, released_hash, &targets)
            .await
            .map_err(map_payload_err)?;
        let playing = self.playback_hold().ok_or_else(held)?;
        let key = format!("{DELETED}{old}");
        let evidence = interrupted::Evidence::capture(
            &p,
            &files,
            released.as_ref(),
            &subtitles,
            &subtitle_files,
        )?;
        let mut receipt = accounting::annotate(json!({
            "state":"pending","old":old,"replacement":new,"original":a.path,"identity":identity,
            "download":released.as_ref().map(|r| &r.download),
            "hash":released.as_ref().map(|r| &r.info_hash),"subtitles":subtitles.own,
            "target_resolution":policy.target_resolution,"review":expected,"at":Utc::now(),
            "evidence": evidence,
        }));
        if verified_same_res {
            receipt["same_resolution"] = json!(true);
        }
        // Publish before unlink, without ever overwriting a previous uncertain outcome.
        let pending = interrupted::begin(&self.db, receipt).await?;
        let mut receipt = pending.clone();
        receipt["state"] = json!("deleted");
        receipt["freed_bytes"] = json!(identity.size_bytes);
        let receipt = accounting::annotate(receipt);
        let (old, new, identity) = (old.to_owned(), new.to_owned(), identity.clone());
        let bytes = identity.size_bytes;
        let outcome = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_error)?;
                interrupted::require_current(&tx, &key, &pending)?;
                record_retirement(&tx, &old, &new, &p, &subtitles, verified_same_res)?;
                Database::set_kv_tx(&tx, &key, &receipt)?;
                let last = || {
                    // Downloads and the write lock can take time. A replacement
                    // with the same length and timestamps still needs proof.
                    for check in &subtitle_checks {
                        check.check_current()?;
                    }
                    if playing()
                        || p.inspect_videos(&a.path).as_ref() != Some(&files)
                        || subtitles.inspect(&p, &files[1], None).as_ref() != Ok(&subtitle_files)
                    {
                        return Err(held());
                    }
                    rb.check_current(&b)?;
                    ra.check_current(&a)
                };
                match &released {
                    Some(r) => StorageEngine::purge_released_pair(
                        &a.path,
                        &r.download,
                        &identity,
                        &file_lock,
                        last,
                    )?,
                    None => StorageEngine::purge_archived_original(
                        &a.path, &recovery, &identity, &file_lock, last,
                    )?,
                }
                // Keep the pending evidence on any sidecar failure too. Recovery
                // retires only names proven absent, without retrying a purge.
                for (((s, id), lock), check) in subtitles
                    .own
                    .iter()
                    .zip(&subtitle_files)
                    .zip(&subtitle_locks)
                    .zip(&subtitle_checks)
                {
                    StorageEngine::purge_archived_original(&s.path, &recovery, id, lock, || {
                        // Earlier names are already gone. Check this pair only.
                        check.check_current()?;
                        if playing() {
                            return Err(held());
                        }
                        rb.check_current(&b)
                    })?;
                    subtitles::forget(&tx, &old, s)?;
                }
                tx.commit().map_err(db_error)
            })
            .await;
        session.invalidate_protected().await;
        if outcome.is_err() {
            tracing::warn!("reviewed deletion interrupted, awaiting file check");
            return Err(ReviewedDeleteError::OutcomeUnknown);
        }
        Ok(bytes)
    }
}

#[cfg(all(test, unix))]
mod tests;
