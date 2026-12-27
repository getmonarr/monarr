//! Reconstruct the exact publication behind a single seeding transfer. This
//! evidence grants neither tracker clearance nor permission to move a file.
//! Re-read it before every irreversible step, including after client detach.
use monarr_core::{
    contains_ownership_tag, is_restricted_catalog_path, MediaKind, MonarrError, Result,
    StorageResolution, TransferBackendKind, TransferFilePriority, TransferInfo, TransferState,
};
use monarr_db::rusqlite::{self, Connection, OptionalExtension};
use monarr_db::Database;
use monarr_scoring::{
    list_canonical_custom_formats, resolve_quality_profile_identifier, ArrQualityProfile, Language,
    ProperDownloadTypes, QualityModel, UpgradableSpecification,
};
use monarr_storage::{FileIdentity, PreparedFile, StorageEngine};
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WithdrawalProof {
    pub(super) binding_id: String,
    pub(super) generation: u64,
    pub(super) media_file_id: String,
    pub(super) replacement_id: Option<String>,
    pub(super) old_library: Option<PathBuf>,
    pub(super) old_identity: FileIdentity,
    evidence: Evidence,
    policy: Value,
    replacement_identity: Option<FileIdentity>,
    changes: Changes,
}

// Keep an in-memory digest reusable only within this withdrawal. On filesystems
// without precise Unix change times, re-read the replacement at each boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Changes {
    old: Option<(i64, i64)>,
    replacement: Option<(i64, i64)>,
}

#[cfg(unix)]
pub(super) fn change_time(path: &Path) -> Option<(i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let m = path.symlink_metadata().ok()?;
    (m.is_file() && m.ctime() > 0 && m.ctime_nsec() > 0).then(|| (m.ctime(), m.ctime_nsec()))
}

#[cfg(not(unix))]
pub(super) fn change_time(_: &Path) -> Option<(i64, i64)> {
    None
}

impl WithdrawalProof {
    pub(super) async fn recheck(&self, db: &Database, t: &TransferInfo) -> Result<bool> {
        Ok(inspect(db, t, Some(self), self.evidence.target)
            .await?
            .as_ref()
            == Some(self))
    }

    // After staging, the original is no longer at its published path. Only
    // the superseded bit may change in the catalog before the final unlink.
    pub(super) async fn staged_catalog_matches(&self, db: &Database) -> Result<bool> {
        let Some(target) = self.evidence.target else {
            return Ok(false);
        };
        let mut expected = self.evidence.clone();
        expected.old.superseded = true;
        if self.changes.replacement.is_none() {
            let Some(new) = expected.replacement.clone() else {
                return Ok(false);
            };
            tokio::task::spawn_blocking(move || new.video.verify_bytes())
                .await
                .map_err(|e| MonarrError::Internal(e.to_string()))??;
        }
        let hash = expected.old.hash.clone();
        let actual = db
            .with_conn_background(move |conn| evidence(conn, &hash, Some(target)))
            .await?;
        Ok(actual.as_ref() == Some(&expected)
            && expected.policy(db).await?.as_ref() == Some(&self.policy))
    }

    pub(super) fn replacement_unchanged(&self) -> bool {
        let Some(new) = &self.evidence.replacement else {
            return false;
        };
        let old = &self.evidence.old.video;
        self.replacement_identity.is_some()
            && no_sidecars(&old.destination) == Some(true)
            && no_sidecars(&old.source) == Some(true)
            && new.identity() == self.replacement_identity
            && change_time(&new.video.destination) == self.changes.replacement
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Evidence {
    target: Option<StorageResolution>,
    old: Published,
    replacement: Option<Published>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
struct Published {
    binding: String,
    generation: u64,
    protected: bool,
    satisfied_domain: Option<String>,
    hash: String,
    instance: String,
    v2: Option<String>,
    category: String,
    item: String,
    kind: MediaKind,
    episode: Option<crate::withdrawal::episode::Episode>,
    nodes: Vec<String>,
    root: PathBuf,
    profile: String,
    file: String,
    relative: PathBuf,
    video: PreparedFile,
    quality: QualityModel,
    label: String,
    edition: Option<String>,
    languages: HashSet<Language>,
    formats: Vec<String>,
    superseded: bool,
    upgrade: bool,
    revision: Value,
}

fn db_error(e: rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 40 && hash.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
}

// A superseded row is historical evidence of the old inode. It is the ONLY
// mapping allowed to refer to that inode. Check both sides of a replacement
// through this same query so that a held import cannot authorize retirement.
fn published(conn: &Connection, hash: &str) -> Result<Option<Published>> {
    if !valid_hash(hash) {
        return Ok(None);
    }
    let raw = conn.query_row(
        "SELECT json_object(
           'binding',b.id,'generation',t.generation,'hash',b.info_hash,
           'protected',json(iif(b.hnr_protected=1,'true','false')),
           'satisfied_domain',(SELECT min(tracker_domain) FROM tracker_snatches WHERE info_hash=b.info_hash
              HAVING count(*)=1 AND min(satisfied)=1 AND max(hnr_active)=0 AND min(size_bytes)=m.size_bytes
                AND min(release_title)=b.release_title),
           'instance',t.instance_id,'category',t.category,'v2',t.v2_hash,
           'item',c.id,'kind',c.kind,'nodes',json(d.node_ids_json),'root',c.root_path,
           'episode',iif(c.kind='tv', json_object('series',c.title,'season',n.index_number,
               'number',n.secondary_index,'title',n.title), NULL),
           'profile',c.quality_profile,'file',m.id,'relative',s.relative_path,
           'video',json_extract(k.value_json,'$.video'),'quality',json(d.quality_json),
           'label',m.quality_label,'edition',d.edition,'languages',json(d.languages_json),
           'formats',json(d.custom_formats_json),
           'superseded',json(iif(m.superseded=1,'true','false')),
           'upgrade',json(iif(e.is_upgrade=1,'true','false')),
           'revision',json_array(t.claim_revision,t.accepted_at,t.target_json,b.updated_at,
              c.updated_at,c.metadata_json,n.updated_at,n.domain_meta_json,s.updated_at,
              m.imported_at,d.updated_at,r.stat_token,e.state,e.updated_at,k.updated_at))
         FROM transfer_bindings b
         JOIN torrent_attempts t ON t.job_id=b.id AND b.attempt_id=t.job_id AND t.info_hash=b.info_hash
         JOIN catalog_items c ON c.id=b.catalog_item_id
         JOIN transfer_file_bindings s ON s.binding_id=b.id AND s.info_hash=b.info_hash
             AND s.catalog_item_id=c.id AND s.file_index=0 AND s.imported_at IS NOT NULL
         JOIN media_files m ON m.id=s.media_file_id AND m.catalog_item_id=c.id
             AND m.source_info_hash=b.info_hash AND m.dev=s.dev AND m.ino=s.ino AND m.size_bytes=s.size_bytes
         JOIN media_file_details d ON d.media_file_id=m.id AND d.node_ids_json=b.node_ids_json
         LEFT JOIN catalog_nodes n ON n.id=json_extract(b.node_ids_json,'$[0]') AND n.catalog_item_id=c.id
         JOIN media_file_revisions r ON r.media_file_id=m.id
         JOIN import_effects e ON e.media_file_id=m.id AND e.catalog_item_id=c.id AND e.revision=r.sha256
         JOIN kv_settings k ON k.key='publication.import.v1.'||json_array(c.id,b.id,b.info_hash,d.original_file_path)
         WHERE b.info_hash=?1 AND trim(b.id)<>'' AND trim(c.id)<>'' AND trim(m.id)<>''
           AND b.state='seeding' AND b.hnr_protected IN (0,1) AND b.blocklisted=0 AND b.blocklist_reason IS NULL
           AND trim(b.release_title)<>''
           AND t.driver='qbittorrent' AND trim(t.instance_id)<>'' AND t.remote_id=b.info_hash
           AND t.ended_at IS NULL AND t.submission_state='accepted' AND trim(t.accepted_at)<>''
           AND t.generation>0 AND t.lease_until_ms=0 AND trim(t.category)<>''
           AND json_extract(t.target_json,'$.id')=b.id AND json_extract(t.target_json,'$.info_hash')=b.info_hash
           AND json_extract(t.target_json,'$.catalog_item_id')=c.id
           AND json_extract(t.target_json,'$.node_ids')=b.node_ids_json
           AND json_extract(t.target_json,'$.release_title')=b.release_title
           AND json_extract(t.target_json,'$.grab_explanation')=b.grab_explanation_json
           AND json_extract(t.target_json,'$.grab_cf_score')=b.grab_cf_score
           AND json_extract(t.target_json,'$.grab_score')=b.grab_score
           AND json_extract(b.grab_explanation_json,'$.accepted')=1
           AND json_extract(b.grab_explanation_json,'$.parsed.quality_label')=m.quality_label
           AND json_extract(b.grab_explanation_json,'$.parsed.edition') IS d.edition
           AND c.monitored=1 AND c.status NOT IN ('retired','unmonitored')
           AND c.kind IN ('tv','movie') AND NOT monarr_restricted_kind(c.kind)
           AND json_type(c.metadata_json)='object'
           AND NOT EXISTS(SELECT 1 FROM json_each(c.metadata_json)
               WHERE key IN ('keep_original','keep_existing','keep_versions') AND type<>'false')
           AND ((c.kind='movie' AND b.node_ids_json='[]' AND s.catalog_node_id IS NULL)
              OR (b.node_ids_json=json_array(n.id) AND s.catalog_node_id=n.id AND trim(n.id)<>''
                  AND n.monitored=1 AND n.status IN ('available','upgradeable')
                  AND json_type(n.domain_meta_json)='object'
                  AND NOT EXISTS(SELECT 1 FROM json_each(n.domain_meta_json)
                     WHERE key IN ('keep_original','keep_existing','keep_versions') AND type<>'false')
                  AND c.kind='tv' AND n.node_kind='episode' AND n.index_number>=0 AND n.secondary_index>0
                          AND (n.parent_node_id IS NULL OR EXISTS(SELECT 1 FROM catalog_nodes parent
                          WHERE parent.id=n.parent_node_id AND parent.catalog_item_id=c.id AND parent.monitored=1
                          AND parent.status NOT IN ('retired','unmonitored') AND parent.node_kind='season'))
                          AND NOT EXISTS(SELECT 1 FROM catalog_nodes other WHERE other.catalog_item_id=c.id
                          AND other.node_kind='episode' AND other.index_number=n.index_number
                          AND other.secondary_index=n.secondary_index AND other.id<>n.id)))
           AND m.superseded IN (0,1) AND m.dev>0 AND m.ino>0 AND m.size_bytes>0
           AND e.state IN ('done','suppressed') AND e.hardlinked=1
           AND json_extract(k.value_json,'$.committed')=1 AND json_extract(k.value_json,'$.rename')=0
           AND json_extract(k.value_json,'$.retire')=0 AND json_extract(k.value_json,'$.binding')=b.id
           AND json_extract(k.value_json,'$.root')=c.root_path AND json_extract(k.value_json,'$.kind')=c.kind
           AND json_extract(k.value_json,'$.file.id')=m.id AND json_extract(k.value_json,'$.file.catalog_item_id')=c.id
           AND json_extract(k.value_json,'$.file.source_info_hash')=b.info_hash
           AND json_extract(k.value_json,'$.video.source')=d.original_file_path
           AND json_extract(k.value_json,'$.video.destination')=m.path
           AND json_extract(k.value_json,'$.video.staged.dev')=m.dev
           AND json_extract(k.value_json,'$.video.staged.ino')=m.ino
           AND json_extract(k.value_json,'$.video.staged.size_bytes')=m.size_bytes
           AND json_extract(k.value_json,'$.video.sha256')=lower(hex(r.sha256))
           AND (m.superseded=0 OR (json_extract(k.value_json,'$.companions')='[]'
               AND NOT EXISTS(SELECT 1 FROM subtitle_tracks WHERE media_file_id=m.id)))
           AND NOT EXISTS(SELECT 1 FROM media_files WHERE path=d.original_file_path)
           AND NOT EXISTS(SELECT 1 FROM media_files WHERE dev=m.dev AND ino=m.ino AND id<>m.id)
           AND NOT EXISTS(SELECT 1 FROM media_files WHERE source_info_hash=?1 AND id<>m.id)
           AND NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash=?1 AND ended_at IS NULL AND job_id<>b.id)
           AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?1 AND id<>b.id)
           AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings x WHERE
                (x.info_hash=?1 OR x.binding_id=b.id OR x.media_file_id=m.id OR (x.dev=m.dev AND x.ino=m.ino))
                AND x.rowid<>s.rowid)
           AND NOT EXISTS(SELECT 1 FROM transfer_resolution_holds WHERE
               (source IN ('binding','attempt') AND row_key=b.id)
               OR (source='snapshot' AND row_key=?1)
               OR (source='slot' AND row_key>=?1||':' AND row_key<?1||';'))
           AND NOT EXISTS(SELECT 1 FROM release_reservations WHERE ended_at IS NULL AND info_hash=?1
                AND (state<>'accepted' OR attempt_job_id IS NOT b.id OR generation IS NOT t.generation
                    OR driver IS NOT t.driver OR instance_id IS NOT t.instance_id))
           AND NOT EXISTS(SELECT 1 FROM release_reservations WHERE ended_at IS NULL AND attempt_job_id=b.id
                AND info_hash IS NOT ?1)
           AND NOT EXISTS(SELECT 1 FROM release_blocklist WHERE active=1 AND info_hash=?1)
           AND NOT EXISTS(SELECT 1 FROM release_blocklist WHERE active=1 AND canonical_release_key=t.canonical_release_key)
           AND NOT EXISTS(SELECT 1 FROM usenet_jobs WHERE info_hash=?1)
           AND NOT EXISTS(SELECT 1 FROM transfer_recovery WHERE kind IN ('import','receipt') AND id=b.id)
           AND NOT EXISTS(SELECT 1 FROM torrent_repair_intents WHERE catalog_item_id=c.id
                          AND failed_info_hash=?1 AND state IN ('pending','dispatched'))
           AND NOT EXISTS(SELECT 1 FROM crossseed_records WHERE source_info_hash=?1 OR candidate_info_hash=?1)
           AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key IN
               ('bt.handoff.v1.'||?1,'bt.crossseed.v1.'||?1,'publication.rename.v1.'||m.id))
           AND NOT EXISTS(SELECT 1 FROM reader_deliveries WHERE media_file_id=m.id)
           AND NOT EXISTS(SELECT 1 FROM postprocess_jobs WHERE catalog_item_id=c.id AND status IN ('running','pending','queued'))
           AND NOT EXISTS(SELECT 1 FROM retention_queue WHERE catalog_item_id=c.id AND status IN ('staging','restoring'))",
        [hash], |r| r.get::<_,String>(0)
    ).optional().map_err(db_error)?;
    Ok(raw.and_then(|raw| serde_json::from_str(&raw).ok()))
}

// Select the only active movie or overlapping episode BEFORE filtering on
// eligibility. A second, incomplete row must not silently disappear.
fn evidence(
    conn: &Connection,
    hash: &str,
    target: Option<StorageResolution>,
) -> Result<Option<Evidence>> {
    let Some(old) = published(conn, hash)? else {
        return Ok(None);
    };
    let mut stmt = conn
        .prepare_cached(
            "SELECT m.id,m.source_info_hash FROM media_files m
         LEFT JOIN media_file_details d ON d.media_file_id=m.id
         WHERE m.catalog_item_id=?1 AND m.superseded<>1 AND (?3 IS NULL OR m.id<>?3)
           AND (?2 IS NULL OR CASE WHEN json_valid(d.node_ids_json) THEN
               json_type(d.node_ids_json)<>'array' OR json_array_length(d.node_ids_json)=0
               OR EXISTS(SELECT 1 FROM json_each(d.node_ids_json) WHERE value=?2) ELSE 1 END)
         LIMIT 2",
        )
        .map_err(db_error)?;
    let node = (old.kind == MediaKind::Tv)
        .then(|| old.nodes.first())
        .flatten();
    let mut rows = stmt
        .query(rusqlite::params![old.item, node, target.map(|_| &old.file)])
        .map_err(db_error)?;
    let Some(row) = rows.next().map_err(db_error)? else {
        return Ok(None);
    };
    let id: String = row.get(0).map_err(db_error)?;
    let Some(active) = row.get::<_, Option<String>>(1).map_err(db_error)? else {
        return Ok(None);
    };
    if rows.next().map_err(db_error)?.is_some() {
        return Ok(None);
    }
    let replacement = if old.superseded || target.is_some() {
        if active == hash {
            return Ok(None);
        }
        let Some(new) = published(conn, &active)? else {
            return Ok(None);
        };
        if new.file != id
            || new.superseded
            || (target.is_none() && !new.upgrade)
            || new.item != old.item
            || new.nodes != old.nodes
            || new.episode != old.episode
            || (old.kind == MediaKind::Tv
                && old.episode.as_ref().is_none_or(|e| {
                    !e.can_retire(&old.video.destination, &new.video.destination)
                        || !e.can_retire(&old.video.source, &new.video.source)
                }))
            || new.edition != old.edition
            || new.languages != old.languages
            || new.root != old.root
            || new.kind != old.kind
            || new.profile != old.profile
            || new.video.source == old.video.source
            || new.video.destination == old.video.destination
            || (new.video.original.dev, new.video.original.ino)
                == (old.video.original.dev, old.video.original.ino)
        {
            return Ok(None);
        }
        Some(new)
    } else {
        if active != hash || id != old.file {
            return Ok(None);
        }
        None
    };
    if let Some(target) = target {
        if !storage_eligible(conn, &old)?
            || replacement
                .as_ref()
                .is_none_or(|new| new.quality.quality.resolution_px() != target.px())
            || !target.is_mismatch(old.quality.quality.resolution_px())
        {
            return Ok(None);
        }
    }
    Ok(Some(Evidence {
        target,
        old,
        replacement,
    }))
}

// For a quality change, the original may still be actively published.
// Respect keep-both flags and subtitle files even in that case.
fn storage_eligible(conn: &Connection, old: &Published) -> Result<bool> {
    conn.query_row("SELECT NOT EXISTS(SELECT 1 FROM subtitle_tracks WHERE media_file_id=?1)
        AND NOT EXISTS(SELECT 1 FROM catalog_items WHERE id=?2 AND
              coalesce(json_type(metadata_json,'$.allow_dual_version'),'false')<>'false')
        AND NOT EXISTS(SELECT 1 FROM catalog_nodes WHERE id=?3 AND
              coalesce(json_type(domain_meta_json,'$.allow_dual_version'),'false')<>'false')
        AND NOT EXISTS(SELECT 1 FROM tracker_snatches WHERE info_hash=?4 AND (hnr_active<>0 OR satisfied<>1))
        AND EXISTS(SELECT 1 FROM kv_settings WHERE key='publication.import.v1.'||json_array(?2,?5,?4,?6)
              AND json_extract(value_json,'$.companions')='[]')",
        rusqlite::params![old.file,old.item,old.nodes.first(),old.hash,old.binding,old.video.source.to_str()],
        |r| r.get(0)).map_err(db_error)
}

impl Published {
    fn source_root(&self) -> Option<PathBuf> {
        if !self
            .relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
            || self.relative.as_os_str().is_empty()
            || !self.video.source.ends_with(&self.relative)
            || !self.video.original.same_revision(&self.video.staged)
            || self.edition.as_ref().is_some_and(|v| v.trim().is_empty())
            || self.languages.is_empty()
            || self.languages.iter().any(|lang| {
                matches!(
                    lang,
                    Language::Unknown | Language::Any | Language::Multi | Language::Original
                )
            })
            || self.quality.quality.title() != self.label
            || self.quality.quality.resolution_px() == 0
        {
            return None;
        }
        let root = self
            .video
            .source
            .ancestors()
            .nth(self.relative.components().count())?;
        if !root.is_absolute()
            || root.parent().is_none()
            || !self.root.is_absolute()
            || self.root.parent().is_none()
            || root.starts_with(&self.root)
            || self.root.starts_with(root)
            || !self.video.destination.starts_with(&self.root)
            || [&self.video.source, &self.video.destination]
                .iter()
                .any(|p| {
                    is_restricted_catalog_path(p)
                        || p.components()
                            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
                        || !p.extension().and_then(|v| v.to_str()).is_some_and(|ext| {
                            matches!(
                                ext.to_ascii_lowercase().as_str(),
                                "mkv" | "mp4" | "avi" | "m4v" | "ts" | "m2ts" | "webm" | "mov"
                            )
                        })
                })
        {
            return None;
        }
        Some(root.to_owned())
    }

    fn matches_transfer(&self, t: &TransferInfo) -> bool {
        let [f] = t.files.as_slice() else {
            return false;
        };
        self.source_root().as_ref() == Some(&t.save_path)
            // A protected private seed needs both an exact tracker receipt
            // and the fresh Guardian duty check. A replacement keeps its
            // own seeding obligations unchanged.
            && (!self.protected || (t.is_private && self.satisfied_domain.as_ref().is_some_and(|d|
                !d.is_empty() && t.tracker_domain.as_ref().is_some_and(|h| crate::tracker_domains_equivalent(h, d)))))
            && self.instance == t.instance_id
            && (self.hash == t.id
                || (t.backend == TransferBackendKind::Transmission
                    && self.hash.eq_ignore_ascii_case(&t.info_hash)))
            && self
                .v2
                .as_ref()
                .is_none_or(|v| t.info_hash_v2.as_ref() == Some(v))
            && t.tags.contains(&format!("monarr-{}", self.binding))
            && t.category.as_deref() == Some(self.category.as_str())
            && f.size_bytes == self.video.original.size_bytes
            && (f.path == self.video.source || f.path == self.relative)
            && t.content_path
                .as_ref()
                .is_none_or(|p| *p == self.video.source || *p == self.relative)
    }

    fn identity(&self) -> Option<FileIdentity> {
        let downloads = self.source_root()?;
        let library = std::slice::from_ref(&self.root);
        let roots = std::slice::from_ref(&downloads);
        self.video.validate(roots, library).ok()?;
        self.video.check_source().ok()?;
        let file = StorageEngine::catalog_source_identity(&self.video.source, roots).ok()?;
        if !file.same_revision(&self.video.original)
            || self.video.source.canonicalize().ok()? != self.video.source
            || self.video.destination.parent()?.canonicalize().ok()?
                != self.video.destination.parent()?
        {
            return None;
        }
        match fs::symlink_metadata(&self.video.destination) {
            Ok(_) if file.nlink == 2 && self.video.installed().ok()? == file => {}
            Err(e)
                if self.superseded
                    && e.kind() == std::io::ErrorKind::NotFound
                    && file.nlink == 1 => {}
            _ => return None,
        }
        Some(file)
    }
}

impl Evidence {
    async fn policy(&self, db: &Database) -> Result<Option<Value>> {
        let item = &self.old;
        if db
            .ensure_catalog_acquisition_allowed(&item.item)
            .await
            .is_err()
        {
            return Ok(None);
        }
        let profile = match resolve_quality_profile_identifier(db, item.kind, &item.profile).await?
        {
            Some(row) => row.profile,
            None if matches!(
                item.profile.trim().to_ascii_lowercase().as_str(),
                "default" | "uhd-remux" | "2160p" | "uhd" | "hd-bluray-web" | "hd-1080p"
            ) =>
            {
                ArrQualityProfile::preset(&item.profile, item.kind)
            }
            _ => return Ok(None),
        };
        // The old copy can predate a stricter profile. Storage still requires
        // the retained release to satisfy the current profile below.
        if !profile.upgrade_allowed
            || (self.target.is_none() && !profile.is_quality_allowed(item.quality.quality))
            || profile
                .language
                .as_ref()
                .is_some_and(|l| *l != Language::Any && !item.languages.contains(l))
        {
            return Ok(None);
        }
        let formats = if item.formats.is_empty()
            && self
                .replacement
                .as_ref()
                .is_none_or(|p| p.formats.is_empty())
        {
            Vec::new()
        } else {
            list_canonical_custom_formats(db, Some(item.kind)).await?
        };
        let score = |p: &Published| {
            let mut names = HashSet::new();
            p.formats.iter().try_fold(0_i32, |total, name| {
                let mut matches = formats.iter().filter(|f| f.name == *name);
                let first = matches.next()?;
                if !names.insert(name) || matches.next().is_some() {
                    return None;
                }
                total.checked_add(profile.score_for_custom_format(&first.to_custom_format(), None))
            })
        };
        let Some(old_score) = score(item) else {
            return Ok(None);
        };
        let mut next_score = None;
        if let Some(other) = &self.replacement {
            let Some(new_score) = score(other) else {
                return Ok(None);
            };
            let current = &item.quality;
            let next = &other.quality;
            let old_px = current.quality.resolution_px();
            let px = next.quality.resolution_px();
            if (self.target.is_none() && ((px >= 2160) != (old_px >= 2160) || px < old_px))
                || !profile.is_quality_allowed(next.quality)
                || (current.quality == next.quality && next.revision < current.revision)
                || new_score < profile.min_format_score
                || (self.target.is_none()
                    && UpgradableSpecification::is_upgradable(
                        &profile,
                        ProperDownloadTypes::PreferAndUpgrade,
                        current,
                        old_score,
                        next,
                        new_score,
                    )
                    .is_err())
            {
                return Ok(None);
            }
            next_score = Some(new_score);
        }
        Ok(Some(serde_json::json!([profile, old_score, next_score])))
    }

    fn stamps(&self) -> Option<(FileIdentity, Option<FileIdentity>, Changes)> {
        let old = self.old.identity()?;
        let replacement = if let Some(replacement) = &self.replacement {
            if !no_sidecars(&self.old.video.destination)? || !no_sidecars(&self.old.video.source)? {
                return None;
            }
            Some(replacement.identity()?)
        } else {
            None
        };
        let changes = Changes {
            old: change_time(&self.old.video.source),
            replacement: self
                .replacement
                .as_ref()
                .and_then(|p| change_time(&p.video.destination)),
        };
        Some((old, replacement, changes))
    }
}

// The sibling check is deliberately non-recursive. Reject an
// oversized/unreadable directory rather than assuming a sidecar is absent.
pub(super) fn no_sidecars(video: &Path) -> Option<bool> {
    let prefix = format!("{}.", video.file_stem()?.to_str()?.to_lowercase());
    for (i, entry) in fs::read_dir(video.parent()?).ok()?.enumerate() {
        let entry = entry.ok()?;
        if i >= 4096
            || (entry.path() != video
                && entry
                    .file_name()
                    .to_str()?
                    .to_lowercase()
                    .starts_with(&prefix))
        {
            return Some(false);
        }
    }
    Some(true)
}

pub(super) async fn proof(db: &Database, t: &TransferInfo) -> Result<Option<WithdrawalProof>> {
    inspect(db, t, None, None).await
}

pub(super) async fn storage_proof(
    db: &Database,
    t: &TransferInfo,
    bin: &Path,
    target: StorageResolution,
) -> Result<Option<WithdrawalProof>> {
    let Some(proof) = inspect(db, t, None, Some(target)).await? else {
        return Ok(None);
    };
    let Some(new) = &proof.evidence.replacement else {
        return Ok(None);
    };
    let verified = streams_match(
        bin,
        &proof.evidence.old.video.source,
        &new.video.destination,
        target,
    )
    .await;
    Ok(verified.then_some(proof))
}

// Reject incomplete, mislabelled or wrong-cut replacements, even if the
// release name and the downloaded bytes agree. No transcoder is involved.
pub(super) async fn streams_match(
    bin: &Path,
    old: &Path,
    new: &Path,
    target: StorageResolution,
) -> bool {
    let (old_res, new_res) = tokio::join!(stream(bin, old), stream(bin, new));
    let (Some((old_px, old_duration)), Some((px, duration))) = (old_res, new_res) else {
        return false;
    };
    target.is_mismatch(old_px) && px == target.px() && (duration / old_duration - 1.).abs() <= 0.02
}

/// Reviewed same-resolution duplicate check: both live streams must match the
/// expected resolution, stay within 2% duration, and preserve embedded tracks
/// as well as the audio languages recorded in the catalog.
pub(super) async fn same_resolution_streams_match(
    bin: &Path,
    old: &Path,
    kept: &Path,
    expected_px: u32,
    old_langs: &str,
    kept_langs: &str,
) -> bool {
    if expected_px == 0 {
        return false;
    }
    let (old_res, kept_res) = tokio::join!(probed_stream(bin, old), probed_stream(bin, kept));
    let (Some((old_px, old_duration, old_report)), Some((kept_px, kept_duration, kept_report))) =
        (old_res, kept_res)
    else {
        return false;
    };
    if old_px != expected_px
        || kept_px != expected_px
        || (kept_duration / old_duration - 1.).abs() > 0.02
        || !preserves_embedded_tracks(&old_report, &kept_report)
    {
        return false;
    }
    crate::withdrawal::preference::audio_languages(&old_report, old_langs)
        .zip(crate::withdrawal::preference::audio_languages(
            &kept_report,
            kept_langs,
        ))
        .is_some_and(|(prior, retained)| prior.is_subset(&retained))
}

/// Manual duplicate review compares the displayed resolutions to both live
/// streams. Preserve each audio and subtitle track by role and language,
/// including the count of untagged tracks.
pub(super) async fn duplicate_streams_match(
    bin: &Path,
    old: &Path,
    kept: &Path,
    expected: [u32; 2],
) -> bool {
    let Some((a, before, original)) = probed_stream(bin, old).await else {
        return false;
    };
    let Some((b, after, replacement)) = probed_stream(bin, kept).await else {
        return false;
    };
    if a == 0 || b == 0 || [a, b] != expected || (after / before - 1.).abs() > 0.02 {
        return false;
    }
    preserves_embedded_tracks(&original, &replacement)
}

// Both paths have already required a live probe with a video and audio track.
// Count each role separately. One untagged stream cannot stand in for two.
fn preserves_embedded_tracks(original: &Value, replacement: &Value) -> bool {
    let tracks = |report: &Value| {
        let mut counts = std::collections::HashMap::new();
        for stream in report["streams"].as_array().into_iter().flatten() {
            if !matches!(stream["codec_type"].as_str(), Some("audio" | "subtitle")) {
                continue;
            }
            let key = serde_json::json!([
                stream["codec_type"],
                stream["tags"]["language"],
                stream["disposition"]["forced"],
                stream["disposition"]["hearing_impaired"],
                stream["disposition"]["visual_impaired"],
                stream["disposition"]["comment"]
            ]);
            *counts.entry(key.to_string()).or_insert(0usize) += 1;
        }
        counts
    };
    let kept = tracks(replacement);
    tracks(original)
        .iter()
        .all(|(track, count)| kept.get(track).is_some_and(|n| n >= count))
}

pub(super) async fn stream(bin: &Path, path: &Path) -> Option<(u32, f64)> {
    let (px, duration, _) = probed_stream(bin, path).await?;
    Some((px, duration))
}

// Keep the same integrity checks for episode selection and file retirement.
// Selection additionally compares the audio streams in each probe.
pub(super) async fn probed_stream(bin: &Path, path: &Path) -> Option<(u32, f64, Value)> {
    let output = monarr_probe::ffprobe(bin, path, monarr_probe::Profile::Integrity)
        .await
        .ok()?;
    if !output.status.success() || !output.stderr.is_empty() {
        return None;
    }
    let report: Value = serde_json::from_slice(&output.stdout).ok()?;
    let streams = report["streams"].as_array()?;
    let mut videos = streams
        .iter()
        .filter(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1);
    let video = videos.next()?;
    if videos.next().is_some() || !streams.iter().any(|s| s["codec_type"] == "audio") {
        return None;
    }
    let width = video["width"].as_u64()?;
    let height = video["height"].as_u64()?;
    if width == 0 || height == 0 {
        return None;
    }
    let px = monarr_scoring::library_resolution(
        Some(&serde_json::json!({
            "video_width":width, "video_height":height
        })),
        &Value::Null,
        "",
        Path::new(""),
    );
    let duration = report["format"]["duration"].as_str()?.parse::<f64>().ok()?;
    (duration.is_finite() && duration > 0.).then_some((px, duration, report))
}

impl WithdrawalProof {
    pub(super) fn kind(&self) -> MediaKind {
        self.evidence.old.kind
    }
}

/// A read-only estimate. A background pass repeats all evidence checks and
/// additionally verifies the replacement digest, both streams and the client.
pub(super) async fn storage_pair(
    db: &Database,
    hash: &str,
    old: &str,
    replacement: &str,
    target: StorageResolution,
) -> Result<bool> {
    let hash = hash.to_owned();
    let Some(pair) = db
        .with_conn_background(move |conn| evidence(conn, &hash, Some(target)))
        .await?
    else {
        return Ok(false);
    };
    if (pair.old.protected
        && pair
            .old
            .satisfied_domain
            .as_deref()
            .is_none_or(str::is_empty))
        || pair.old.file != old
        || pair
            .replacement
            .as_ref()
            .is_none_or(|p| p.file != replacement)
        || pair.policy(db).await?.is_none()
    {
        return Ok(false);
    }
    tokio::task::spawn_blocking(move || pair.stamps().is_some())
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))
}

async fn inspect(
    db: &Database,
    t: &TransferInfo,
    previous: Option<&WithdrawalProof>,
    target: Option<StorageResolution>,
) -> Result<Option<WithdrawalProof>> {
    let [f] = t.files.as_slice() else {
        return Ok(None);
    };
    if !matches!(
        t.backend,
        TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission
    ) || t.state != TransferState::Seeding
        || !valid_hash(&t.info_hash)
        || (t.backend == TransferBackendKind::Qbittorrent && t.id != t.info_hash)
        || t.id.trim().is_empty()
        || t.instance_id.trim().is_empty()
        || t.progress != 1.0
        || t.has_metadata == Some(false)
        || t.amount_left != Some(0)
        || t.total_bytes == 0
        || t.tags
            .iter()
            .filter(|tag| contains_ownership_tag(tag))
            .count()
            != 1
        || f.index != 0
        || f.progress != 1.0
        || f.priority == TransferFilePriority::DoNotDownload
        || f.size_bytes != t.total_bytes
        || f.verified_bytes != f.size_bytes
    {
        return Ok(None);
    }
    let read = || {
        let hash = t.info_hash.clone();
        db.with_conn_background(move |conn| evidence(conn, &hash, target))
    };
    let Some(before) = read().await? else {
        return Ok(None);
    };
    if !before.old.matches_transfer(t) || previous.is_some_and(|prev| prev.evidence != before) {
        return Ok(None);
    }
    let Some(policy) = before.policy(db).await? else {
        return Ok(None);
    };
    // No file I/O while holding a SQLite connection. Only a fully published
    // replacement justifies a fresh digest of the single surviving video.
    let work = before.clone();
    let reuse = previous.is_some_and(|prev| prev.changes.replacement.is_some());
    let stamps = tokio::task::spawn_blocking(move || {
        let stamps = work.stamps()?;
        if let Some(new) = work.replacement.as_ref().filter(|_| !reuse) {
            new.video.verify_bytes().ok()?;
            if stamps != work.stamps()? {
                return None;
            }
        }
        Some(stamps)
    })
    .await
    .map_err(|e| MonarrError::Internal(e.to_string()))?;
    let Some((old_identity, replacement_identity, changes)) = stamps else {
        return Ok(None);
    };
    if before.policy(db).await?.as_ref() != Some(&policy) || read().await?.as_ref() != Some(&before)
    {
        return Ok(None);
    }
    Ok(Some(WithdrawalProof {
        binding_id: before.old.binding.clone(),
        generation: before.old.generation,
        media_file_id: before.old.file.clone(),
        replacement_id: before.replacement.as_ref().map(|p| p.file.clone()),
        old_library: ((before.old.superseded || target.is_some()) && old_identity.nlink == 2)
            .then(|| before.old.video.destination.clone()),
        old_identity,
        evidence: before,
        policy,
        replacement_identity,
        changes,
    }))
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use monarr_core::{ImportMode, TransferFile};
    use monarr_scoring::ArrQuality;
    use rusqlite::params;
    use serde_json::json;

    async fn update(db: &Database, sql: &'static str) -> Result<()> {
        db.with_conn(move |c| c.execute_batch(sql).map_err(db_error))
            .await
    }

    pub(crate) async fn publish(db: &Database, base: &Path, upgrade: bool) -> Result<TransferInfo> {
        let (id, quality) = if upgrade {
            ("new", ArrQuality::Bluray1080p)
        } else {
            ("old", ArrQuality::Webdl1080p)
        };
        publish_quality(db, base, id, quality, upgrade).await
    }

    pub(crate) async fn publish_quality(
        db: &Database,
        base: &Path,
        id: &'static str,
        quality: ArrQuality,
        upgrade: bool,
    ) -> Result<TransferInfo> {
        let (hash, bytes) = match (id, quality) {
            ("old", _) => ("a".repeat(40), "original"),
            ("new", ArrQuality::Webdl720p) => ("b".repeat(40), "small"),
            ("new", _) => ("b".repeat(40), "larger replacement"),
            _ => unreachable!(),
        };
        let library = base.join("library");
        let downloads = base.join("downloads");
        fs::create_dir_all(&library)?;
        fs::create_dir_all(&downloads)?;
        let name = format!("{id}.mkv");
        let seed = downloads.join(&name);
        let output = library.join(&name);
        fs::write(&seed, bytes)?;
        let roots = std::slice::from_ref(&downloads);
        let dest = std::slice::from_ref(&library);
        let input = StorageEngine::catalog_source_identity(&seed, roots)?;
        let video =
            PreparedFile::prepare(&seed, &output, &input, ImportMode::Hardlink, roots, dest)?;
        video.publish(roots, dest)?;
        let t = TransferInfo {
            id: hash.clone(),
            info_hash: hash.clone(),
            instance_id: "home".into(),
            save_path: downloads.clone(),
            category: Some("movies".into()),
            tags: vec![format!("monarr-{id}")],
            progress: 1.0,
            amount_left: Some(0),
            total_bytes: input.size_bytes,
            state: TransferState::Seeding,
            files: vec![TransferFile {
                path: seed.clone(),
                progress: 1.0,
                size_bytes: input.size_bytes,
                verified_bytes: input.size_bytes,
                ..Default::default()
            }],
            ..Default::default()
        };
        let label = quality.title();
        let model = QualityModel {
            quality,
            ..Default::default()
        };
        let explanation = json!({"accepted":true,"parsed":{"quality_label":label}});
        let target = json!({"id":id,"info_hash":hash,"catalog_item_id":"movie","release_title":id,"node_ids":[],
            "grab_explanation":explanation,"grab_score":1,"grab_cf_score":0});
        let receipt = json!({"committed":true,"rename":false,"retire":false,"binding":id,"root":library,"kind":"movie",
            "file":{"id":id,"catalog_item_id":"movie","source_info_hash":hash},"video":video,"companions":[]});
        let digest = (0..32)
            .map(|i| u8::from_str_radix(&video.sha256[2 * i..2 * i + 2], 16).unwrap())
            .collect::<Vec<_>>();
        db.with_conn(move|c|{
            c.execute("INSERT OR IGNORE INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                VALUES('movie','movie','Movie',?1,'1','1')",[library.to_str()]).map_err(db_error)?;
            c.execute("INSERT INTO torrent_attempts(job_id,driver,instance_id,info_hash,category,target_json,
                remote_id,created_at,accepted_at,generation,submission_state)
                VALUES(?1,'qbittorrent','home',?2,'movies',?3,?2,'1','1',1,'accepted')",
                params![id,hash,target.to_string()]).map_err(db_error)?;
            c.execute("INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,grab_score,
                grab_explanation_json,state,created_at,updated_at,attempt_id)
                VALUES(?1,?2,'movie',?1,1,?3,'seeding','1','1',?1)",
                params![id,hash,explanation.to_string()]).map_err(db_error)?;
            c.execute("INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,quality_label,
                source_info_hash,imported_at) VALUES(?1,'movie',?2,?3,?4,?5,?6,?7,'1')",
                params![id,output.to_str(),input.size_bytes,input.dev,input.ino,label,hash]).map_err(db_error)?;
            c.execute("INSERT INTO transfer_file_bindings(info_hash,file_index,relative_path,size_bytes,
                catalog_item_id,media_file_id,dev,ino,match_source,confidence,imported_at,updated_at,binding_id)
                VALUES(?1,0,?2,?3,'movie',?4,?5,?6,'metainfo_slot',1,'1','1',?4)",
                params![hash,name,input.size_bytes,id,input.dev,input.ino]).map_err(db_error)?;
            c.execute("INSERT INTO media_file_details(media_file_id,quality_json,languages_json,original_file_path,
                updated_at) VALUES(?1,?2,json_array('english'),?3,'1')",
                params![id,json!(model).to_string(),seed.to_str()]).map_err(db_error)?;
            c.execute("INSERT INTO media_file_revisions VALUES(?1,?2,'stamp')",params![id,digest]).map_err(db_error)?;
            c.execute("INSERT INTO import_effects(media_file_id,catalog_item_id,kind,revision,imported_at,state,
                hardlinked,is_upgrade) VALUES(?1,'movie','movie',?2,'1','done',1,?3)",
                params![id,digest,upgrade]).map_err(db_error)?;
            c.execute("INSERT INTO kv_settings VALUES('publication.import.v1.'||json_array('movie',?1,?2,?3),?4,'1')",
                params![id,hash,seed.to_str(),receipt.to_string()]).map_err(db_error)?;
            Ok(())
        }).await?;
        Ok(t)
    }

    #[tokio::test]
    async fn search_needs_one_current_exact_owner_and_no_hold() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path().canonicalize()?;
        let db = Database::open_in_memory()?;
        let t = publish(&db, &base, false).await?;
        let request = proof(&db, &t).await?.unwrap();
        assert!(request.replacement_id.is_none() && request.old_library.is_none());
        let mut other = t.clone();
        other.instance_id = "different".into();
        assert!(proof(&db, &other).await?.is_none());
        other = t.clone();
        other.files.push(t.files[0].clone());
        assert!(proof(&db, &other).await?.is_none());
        update(&db,"INSERT INTO transfer_resolution_holds SELECT 'slot',info_hash||':0','hold' FROM transfer_bindings").await?;
        assert!(proof(&db, &t).await?.is_none());
        update(
            &db,
            "DELETE FROM transfer_resolution_holds; UPDATE torrent_attempts SET generation=2",
        )
        .await?;
        assert_ne!(proof(&db, &t).await?, Some(request));
        update(&db, "UPDATE transfer_bindings SET hnr_protected=1").await?;
        let mut protected = t;
        protected.is_private = true;
        protected.tracker_domain = Some("tracker.example".into());
        assert!(proof(&db, &protected).await?.is_none());
        update(&db,"INSERT INTO tracker_snatches(tracker_domain,info_hash,release_title,size_bytes,release_kind,origin,snatched_at,
                    seed_time_secs,uploaded_bytes,downloaded_bytes,hnr_active,satisfied)
                SELECT 'tracker.example',info_hash,release_title,8,'movie','tracker','1',100,100,8,0,1 FROM transfer_bindings").await?;
        assert!(proof(&db, &protected).await?.is_some());
        update(&db, "UPDATE tracker_snatches SET hnr_active=1").await?;
        assert!(proof(&db, &protected).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn retirement_needs_an_independent_upgrade_and_exact_old_links() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path().canonicalize()?;
        let db = Database::open_in_memory()?;
        let t = publish(&db, &base, false).await?;
        publish(&db, &base, true).await?;
        assert!(proof(&db, &t).await?.is_none());
        update(&db, "UPDATE media_files SET superseded=1 WHERE id='old'").await?;
        let library = base.join("library/old.mkv");
        let pair = proof(&db, &t).await?.unwrap();
        assert!(pair.recheck(&db, &t).await?);
        assert_eq!(pair.replacement_id.as_deref(), Some("new"));
        assert_eq!(pair.old_library.as_ref(), Some(&library));
        assert_eq!(pair.old_identity.nlink, 2);
        let extra = base.join("other");
        fs::hard_link(&library, &extra)?;
        assert!(!pair.recheck(&db, &t).await?);
        assert!(proof(&db, &t).await?.is_none());
        fs::remove_file(extra)?;
        let sidecar = library.with_extension("es.srt");
        fs::write(&sidecar, "subtitle")?;
        assert!(proof(&db, &t).await?.is_none());
        fs::remove_file(sidecar)?;
        update(&db,"UPDATE media_file_details SET languages_json=json_array('russian') WHERE media_file_id='new'").await?;
        assert!(proof(&db, &t).await?.is_none());
        update(&db,"UPDATE media_file_details SET languages_json=json_array('english') WHERE media_file_id='new'").await?;
        fs::remove_file(library)?;
        let one = proof(&db, &t).await?.unwrap();
        assert_eq!(one.old_identity.nlink, 1);
        assert!(one.old_library.is_none() && one.replacement_id.is_some());
        assert!(one.replacement_unchanged());
        fs::write(base.join("library/new.mkv"), "damaged")?;
        assert!(!one.replacement_unchanged());
        assert!(!one.recheck(&db, &t).await?);
        assert!(proof(&db, &t).await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn auto022_withdrawal_proof_matches_landof_tv_against_broadcasthe_net() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let base = tmp.path().canonicalize()?;
        let db = Database::open_in_memory()?;
        let mut t = publish(&db, &base, false).await?;
        update(&db, "UPDATE transfer_bindings SET hnr_protected=1").await?;
        update(&db,"INSERT INTO tracker_snatches(tracker_domain,info_hash,release_title,size_bytes,release_kind,origin,snatched_at,
                    seed_time_secs,uploaded_bytes,downloaded_bytes,hnr_active,satisfied)
                SELECT 'broadcasthe.net',info_hash,release_title,8,'movie','btn_snatchlist','1',100,100,8,0,1 FROM transfer_bindings").await?;
        t.is_private = true;
        t.tracker_domain = Some("landof.tv".into());
        assert!(proof(&db, &t).await?.is_some());
        Ok(())
    }
}
