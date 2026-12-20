//! A stalled source and an already published alternative. This proof is
//! advisory only and never grants permission to detach or retire either job.
use super::*;
use monarr_core::{TransferAttemptRef, TransferFilePriority};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_storage::{FileIdentity, PreparedFile};
use serde_json::{json, Value};

const MAX_VIDEO_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_NODES: usize = 32;

#[derive(Clone, PartialEq, Eq)]
struct Owner {
    attempt: TransferAttemptRef,
    remote: String,
    added_at: DateTime<Utc>,
    category: String,
    root: PathBuf,
    file: PathBuf,
    index: usize,
    bytes: u64,
    downloaded: u64,
    progress: u64,
}

impl Owner {
    fn summary(&self) -> Value {
        json!({"attempt":self.attempt,"remote_id":self.remote,"added_at":self.added_at,
            "file_index":self.index,"downloaded_bytes":self.downloaded})
    }
}

#[derive(PartialEq, Eq)]
struct Evidence {
    source: Owner,
    alternate: Owner,
    item: String,
    nodes: Vec<String>,
    media_id: String,
    library: PathBuf,
    video: PreparedFile,
    quality: String,
    revision: String,
}

impl CleanuperrRunner {
    /// Explicit pair only. No search, spot adoption, strike increment or client edit.
    pub async fn review_replacement(
        &self,
        source_hash: &str,
        alternate_hash: &str,
    ) -> Result<Value> {
        if source_hash.eq_ignore_ascii_case(alternate_hash)
            || [source_hash, alternate_hash]
                .iter()
                .any(|h| h.len() != 40 || !h.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(MonarrError::Parse(
                "select two different v1 torrent hashes".into(),
            ));
        }
        let _reader = self
            .guardian
            .duplicate_review_lock
            .try_lock()
            .map_err(|_| MonarrError::Policy("library verification busy".into()))?;
        let held = |reason: &str| {
            json!({"review_only":true,"verified":false,"can_switch":false,
            "reason":reason,"source":null,"alternate":null,"files":[]})
        };
        let snapshot = || {
            tokio::time::timeout(
                self.hydrate_timeout,
                self.replacement_evidence(source_hash, alternate_hash),
            )
        };
        let before = match snapshot().await {
            Ok(Ok(evidence)) => evidence,
            Ok(Err(reason)) => return Ok(held(reason)),
            Err(_) => return Ok(held("inventory_timeout")),
        };
        let Some(start) = before.stamps().await else {
            return Ok(held("file_identity_unconfirmed"));
        };
        // The ordinary catalog verifier can write a hold. Use the read-only
        // publication verifier and compare the exact receipt again after I/O.
        let video = before.video.clone();
        if !tokio::task::spawn_blocking(move || video.verify_bytes())
            .await
            .is_ok_and(|r| r.is_ok())
        {
            return Ok(held("published_bytes_changed"));
        }
        if !matches!(snapshot().await,Ok(Ok(current)) if current==before)
            || before.stamps().await != Some(start)
        {
            return Ok(held("evidence_changed"));
        }
        Ok(
            json!({"review_only":true,"verified":true,"can_switch":false,
            "reason":"verified_alternate_source_retained","source":before.source.summary(),
            "alternate":before.alternate.summary(),"catalog_item_id":before.item,"node_ids":before.nodes,
            "files":[{"media_file_id":before.media_id,"quality":before.quality,
                "size_bytes":before.alternate.bytes,"sha256":before.video.sha256}]}),
        )
    }

    async fn replacement_evidence(
        &self,
        src: &str,
        dst: &str,
    ) -> std::result::Result<Evidence, &'static str> {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner()).clone();
        let policy = self
            .policy_cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let guardian = self.guardian.config();
        let rules = self.guardian.rule_set();
        let rows = self
            .transfers
            .list_transfers_fresh(false)
            .await
            .map_err(|_| "inventory_unavailable")?;
        let mut owners = Vec::with_capacity(2);
        for hash in [src, dst] {
            let mut matches = rows
                .iter()
                .filter(|r| r.info_hash.eq_ignore_ascii_case(hash));
            let observed = matches.next().ok_or("job_missing")?;
            if matches.next().is_some() {
                return Err("ambiguous_owner");
            }
            let attempt = if owners.is_empty() {
                self.store.cleanup_attempt(observed).await
            } else {
                self.store.verify_transfer(observed).await
            }
            .ok()
            .flatten()
            .ok_or("unconfirmed_owner")?;
            let backend = self
                .transfers
                .backend_for_instance(&attempt.instance_id)
                .await
                .filter(|b| b.owns_attempt(&attempt))
                .ok_or("owner_unavailable")?;
            let mut t = observed.clone();
            backend
                .hydrate_transfer_details(std::slice::from_mut(&mut t))
                .await
                .map_err(|_| "missing_manifest")?;
            crate::tagging::same_observation(observed, &t).map_err(|_| "owner_changed")?;
            if t.tags != observed.tags
                || t.category != observed.category
                || t.is_private
                || observed.is_private
                || has_protected_tag_or_category(&t, &guardian).is_some()
                || !category_allowed(&t, &cfg)
                || !crate::is_hnr_satisfied_with_rules(&t, &guardian, &rules, Utc::now())
                || t.tracker_status.as_ref().is_some_and(|s| {
                    matches_unregistered_status(s, &guardian)
                        || is_transient_tracker_outage_status(s)
                })
                || t.tags
                    .iter()
                    .filter(|tag| monarr_core::contains_ownership_tag(tag))
                    .count()
                    != 1
            {
                return Err("protected_or_changed_job");
            }
            // Only a single selected, mapped video is in scope. Packs with
            // multiple writers and unknown or skipped slots stay on hold.
            let [file] = t.files.as_slice() else {
                return Err("unsupported_manifest");
            };
            if file.priority == TransferFilePriority::DoNotDownload
                || file.size_bytes == 0
                || file.size_bytes != t.total_bytes
                || file.size_bytes > MAX_VIDEO_BYTES
                || match_malware_pattern(&t, &policy).is_some()
            {
                return Err("unsupported_manifest");
            }
            if owners.is_empty() {
                let key = format!("{}:{}", attempt.job_id, attempt.generation).to_lowercase();
                let mut strikes = self
                    .store
                    .load_cleanuperr_strikes()
                    .await
                    .map_err(|_| "missing_strikes")?;
                let entry = strikes.entries.get(&key).ok_or("missing_strikes")?;
                if entry.stalled_strikes < policy.stalled_max_strikes.max(1)
                    || entry.downloaded_bytes != Some(t.downloaded_bytes)
                    || entry.progress_bits != Some(t.progress.to_bits())
                    || t.download_rate_bps > policy.stalled_min_speed_bps
                    || file.progress >= 1.0
                    || !evaluate_cleanuperr_candidates_with_hydration(
                        std::slice::from_ref(&t),
                        &cfg,
                        &policy,
                        &guardian,
                        &ProtectedInodeContext::default(),
                        &mut strikes,
                        &mut BTreeMap::new(),
                        Utc::now(),
                        false,
                        Some(&HashMap::from([(t.info_hash.to_lowercase(), key)])),
                    )
                    .iter()
                    .any(|c| c.verdict == "stalled_candidate_for_swap")
                {
                    return Err("source_not_stalled");
                }
            } else if !matches!(t.state, TransferState::Completed | TransferState::Seeding)
                || t.progress != 1.0
                || file.progress != 1.0
                || file.verified_bytes != file.size_bytes
            {
                return Err("alternate_incomplete");
            }
            owners.push(Owner {
                attempt,
                remote: t.id,
                added_at: t.added_at,
                category: t.category.unwrap_or_default(),
                root: backend
                    .translate_remote_to_local(&t.save_path)
                    .map_err(|_| "unmapped_path")?,
                file: backend
                    .translate_remote_to_local(&file.path)
                    .map_err(|_| "unmapped_path")?,
                index: file.index,
                bytes: file.size_bytes,
                downloaded: t.downloaded_bytes,
                progress: t.progress.to_bits(),
            });
        }
        let [source, alternate]: [Owner; 2] = owners.try_into().map_err(|_| "missing_pair")?;
        if source.category != alternate.category || source.file == alternate.file {
            return Err("conflicting_destinations");
        }
        self.db
            .with_conn(move |conn| evidence(conn, source, alternate))
            .await
            .map_err(|_| "catalog_unavailable")?
            .ok_or("target_or_publication_unconfirmed")
    }
}

// Tie both binding projections back to the original immutable target, including
// grade and episode set. A path, digest or another binding's slot cannot grant
// an alternate credit for someone else's import.
fn evidence(
    conn: &monarr_db::rusqlite::Connection,
    source: Owner,
    alternate: Owner,
) -> Result<Option<Evidence>> {
    let row=conn.query_row(
        "WITH target AS (
            SELECT b.*,
              json_extract(b.grab_explanation_json,'$.parsed.quality_label') AS quality,
              json_extract(b.grab_explanation_json,'$.parsed.edition') AS edition
            FROM transfer_bindings b JOIN torrent_attempts t ON t.job_id=b.attempt_id
            WHERE b.id=b.attempt_id AND b.id IN (?1,?2)
              AND t.ended_at IS NULL AND t.generation=1 AND t.remote_id IS NOT NULL
              AND t.info_hash=b.info_hash AND t.category=?3 AND b.blocklisted=0 AND b.hnr_protected=0
              AND json_extract(t.target_json,'$.catalog_item_id')=b.catalog_item_id
              AND json_extract(t.target_json,'$.node_ids')=b.node_ids_json
              AND json_extract(t.target_json,'$.grab_explanation')=b.grab_explanation_json
              AND json_extract(t.target_json,'$.grab_cf_score')=b.grab_cf_score
              AND json_extract(t.target_json,'$.grab_score')=b.grab_score
              AND json_extract(b.grab_explanation_json,'$.accepted')=1
         )
         SELECT c.id,c.root_path,a.node_ids_json,f.id,f.quality_label,
                json_extract(k.value_json,'$.video'),
                json_array(c.updated_at,s.updated_at,a.updated_at,f.imported_at,
                           d.updated_at,slot.updated_at,k.updated_at,hex(r.sha256))
         FROM target s JOIN target a ON a.catalog_item_id=s.catalog_item_id
         JOIN catalog_items c ON c.id=s.catalog_item_id
         JOIN transfer_file_bindings slot ON slot.binding_id=a.id AND slot.info_hash=a.info_hash
         JOIN media_files f ON f.id=slot.media_file_id AND f.catalog_item_id=c.id
         JOIN media_file_revisions r ON r.media_file_id=f.id
         JOIN media_file_details d ON d.media_file_id=f.id
         JOIN kv_settings k ON k.key='publication.import.v1.'||json_array(c.id,a.id,a.info_hash,?4)
         WHERE s.id=?1 AND a.id=?2 AND s.state IN ('snatched','downloading','stalled')
           AND a.state='seeding' AND c.kind IN ('tv','movie') AND c.monitored=1
           AND s.node_ids_json=a.node_ids_json AND a.node_ids_json=d.node_ids_json
           AND (c.kind='movie' OR json_array_length(a.node_ids_json)>0)
           AND NOT EXISTS(SELECT 1 FROM json_each(a.node_ids_json) n
                 WHERE NOT EXISTS(SELECT 1 FROM catalog_nodes cn WHERE cn.id=n.value AND cn.catalog_item_id=c.id
                      AND cn.status IN ('available','upgradeable')
                      AND ((c.kind='tv' AND cn.node_kind IN ('episode','special'))
                        OR (c.kind='movie' AND cn.node_kind IN ('edition','root')))))
           AND s.quality=a.quality AND a.quality=f.quality_label AND lower(trim(f.quality_label)) NOT IN ('','unknown')
           AND s.edition IS a.edition AND d.edition IS a.edition
           AND a.grab_cf_score>=s.grab_cf_score AND a.grab_score>=s.grab_score
           AND slot.catalog_item_id=c.id AND slot.file_index=?5 AND slot.imported_at IS NOT NULL
           AND slot.dev=f.dev AND slot.ino=f.ino AND slot.size_bytes=f.size_bytes AND f.size_bytes=?6
           AND (SELECT count(*) FROM transfer_file_bindings WHERE binding_id=a.id)=1
           AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings WHERE binding_id=s.id AND media_file_id IS NOT NULL)
           AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings WHERE media_file_id=f.id AND binding_id<>a.id)
           AND f.superseded=0 AND f.source_info_hash=a.info_hash AND d.original_file_path=?4
           AND json_extract(k.value_json,'$.committed')=1 AND json_extract(k.value_json,'$.rename')=0
           AND json_extract(k.value_json,'$.binding')=a.id AND json_extract(k.value_json,'$.root')=c.root_path
           AND json_extract(k.value_json,'$.file.id')=f.id AND json_extract(k.value_json,'$.file.catalog_item_id')=c.id
           AND json_extract(k.value_json,'$.file.source_info_hash')=a.info_hash
           AND json_extract(k.value_json,'$.video.destination')=f.path
           AND json_extract(k.value_json,'$.video.staged.dev')=f.dev
           AND json_extract(k.value_json,'$.video.staged.ino')=f.ino
           AND json_extract(k.value_json,'$.video.sha256')=lower(hex(r.sha256))
           AND NOT EXISTS(SELECT 1 FROM import_effects e WHERE e.media_file_id=f.id
                           AND (e.state IN ('held','reserved') OR e.revision<>r.sha256))
           AND NOT EXISTS(SELECT 1 FROM retention_queue WHERE catalog_item_id=c.id AND status IN ('staging','restoring'))
           AND NOT EXISTS(SELECT 1 FROM postprocess_jobs WHERE catalog_item_id=c.id AND status='running')
           AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key='publication.rename.v1.'||f.id
                           AND coalesce(json_extract(value_json,'$.committed'),0)=0)",
        params![source.attempt.job_id,alternate.attempt.job_id,source.category,alternate.file.to_str(),alternate.index,alternate.bytes],
        |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,
            r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,String>(5)?,r.get::<_,String>(6)?))
    ).optional().map_err(|e|MonarrError::Database(e.to_string()))?;
    let Some((item, root, nodes, media_id, quality, raw, revision)) = row else {
        return Ok(None);
    };
    let Ok(video) = serde_json::from_str::<PreparedFile>(&raw) else {
        return Ok(None);
    };
    let Ok(nodes) = serde_json::from_str::<Vec<String>>(&nodes) else {
        return Ok(None);
    };
    if nodes.len() > MAX_NODES
        || nodes.iter().collect::<HashSet<_>>().len() != nodes.len()
        || video.source != alternate.file
        || video.staged.size_bytes != alternate.bytes
        || !video.original.same_revision(&video.staged)
    {
        return Ok(None);
    }
    Ok(Some(Evidence {
        source,
        alternate,
        item,
        nodes,
        media_id,
        library: root.into(),
        video,
        quality,
        revision,
    }))
}

impl Evidence {
    // Only the normal single hardlink pair is proven here. A copy needs a second
    // independent digest. Additional links may represent other active writers.
    async fn stamps(&self) -> Option<(FileIdentity, FileIdentity)> {
        let src = self.source.clone();
        let alt = self.alternate.clone();
        let video = self.video.clone();
        let library = self.library.clone();
        tokio::task::spawn_blocking(move || {
            if [&src.root, &alt.root, &library]
                .iter()
                .any(|p| !p.is_absolute() || p.parent().is_none())
            {
                return None;
            }
            let partial = StorageEngine::catalog_source_identity(&src.file, &[src.root]).ok()?;
            video.validate(&[alt.root], &[library]).ok()?;
            video.check_source().ok()?;
            let output = video.installed().ok()?;
            (partial.nlink == 1
                && partial.size_bytes <= src.bytes
                && output.nlink == 2
                && (partial.dev, partial.ino) != (output.dev, output.ino))
                .then_some((partial, output))
        })
        .await
        .ok()?
    }
}
