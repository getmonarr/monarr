//! Stage a stopped, independently checked copy. A transfer add never confers
//! permission to change the live owner, flip routes or retire the source.
use crate::{TransferRouter, TransferSubmissionError};
use monarr_core::{
    AddTransferRequest, DeletePolicy, MonarrError, Result, TransferAction, TransferBackend,
    TransferBackendKind, TransferContentLayout, TransferFilePriority, TransferInfo,
    TransferMigrationItem, TransferMigrationReport, TransferMigrationRequest,
    TransferMigrationStatus, TransferSource, TransferState,
};
use monarr_db::Database;
use monarr_metainfo::metainfo::{TorrentMetainfo, TorrentVersion};
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

fn hold(reason: &str) -> MonarrError {
    MonarrError::Policy(reason.into())
}

// qBittorrent 5.0.4 can synthesize a fresh creation date on every export.
// Normalize only the top-level timestamp in the proof. The original export
// goes to the destination, and every byte of info and every tracker still count.
const QBIT_EXPORT_V2: &str = "qbt-export-v2:";

fn export_digest(
    source: TransferBackendKind,
    raw: &[u8],
    prior: Option<&str>,
) -> Result<(&'static str, String)> {
    use monarr_metainfo::bencode::{decode_strict, BencodeValue};

    // Unversioned receipts were made over the complete wire bytes. Never
    // reinterpret them under a more permissive comparison after upgrade.
    if source != TransferBackendKind::Qbittorrent
        || prior.is_some_and(|fp| !fp.starts_with(QBIT_EXPORT_V2))
    {
        return Ok(("", hex::encode(Sha256::digest(raw))));
    }
    let invalid = || hold("invalid qBittorrent export envelope");
    let mut envelope = decode_strict(raw).map_err(|_| invalid())?;
    let BencodeValue::Dict(fields) = &mut envelope else {
        return Err(invalid());
    };
    // Strict decoding enforces sorted, unique keys and canonical lengths and
    // integers, but the parser also tolerates trailing whitespace.
    if raw.last() != Some(&b'e')
        || !matches!(fields.get(b"info".as_slice()), Some(BencodeValue::Dict(_)))
    {
        return Err(invalid());
    }
    let digest = match fields.get_mut(b"creation date".as_slice()) {
        Some(BencodeValue::Int(date)) if *date >= 0 => {
            *date = 0;
            Sha256::digest(envelope.encode())
        }
        None => Sha256::digest(raw),
        _ => return Err(invalid()),
    };
    Ok((QBIT_EXPORT_V2, hex::encode(digest)))
}

async fn instance(
    router: &TransferRouter,
    driver: TransferBackendKind,
    id: Option<&str>,
    dry_run: bool,
) -> Result<Arc<dyn TransferBackend>> {
    let id = id.map(str::trim).filter(|v| !v.is_empty());
    if driver == TransferBackendKind::Usenet || (!dry_run && id.is_none()) {
        return Err(hold("handoff requires named torrent instances"));
    }
    let mut matches = router.active_backends().await.into_iter().filter(|b| {
        id.map_or_else(
            || b.kind() == driver,
            |id| id.eq_ignore_ascii_case(b.instance_id()),
        )
    });
    let first = matches
        .next()
        .ok_or_else(|| hold("handoff instance unavailable"))?;
    if matches.next().is_some() || first.kind() != driver || first.instance_id().trim().is_empty() {
        return Err(hold("ambiguous or mismatched handoff instance"));
    }
    Ok(first)
}

// Always bypass dashboard caches. A second row for this key makes ownership
// ambiguous, even if one of the rows has our marker.
async fn observe(client: &dyn TransferBackend, hash: &str) -> Result<Option<TransferInfo>> {
    let mut rows = client
        .removal_inventory(false)
        .await?
        .into_iter()
        .filter(|t| t.info_hash.eq_ignore_ascii_case(hash));
    let row = rows.next();
    if rows.next().is_some()
        || row.as_ref().is_some_and(|t| {
            t.backend != client.kind()
                || !t.instance_id.eq_ignore_ascii_case(client.instance_id())
                || t.id.trim().is_empty()
        })
    {
        return Err(hold("ambiguous or mismatched handoff observation"));
    }
    Ok(row)
}

fn same_source(original: &TransferInfo, current: &TransferInfo) -> bool {
    original.id == current.id
        && original
            .instance_id
            .eq_ignore_ascii_case(&current.instance_id)
        && original.backend == current.backend
        && original.info_hash.eq_ignore_ascii_case(&current.info_hash)
        && original.added_at == current.added_at
        && original.save_path == current.save_path
        && original.tags == current.tags
        && original.category == current.category
        && original.info_hash_v2 == current.info_hash_v2
        && original.is_private == current.is_private
        && original.ratio_limit == current.ratio_limit
        && original.seeding_time_limit_mins == current.seeding_time_limit_mins
        && original.inactive_seeding_time_limit_mins == current.inactive_seeding_time_limit_mins
}

fn local_root(client: &dyn TransferBackend, root: &Path) -> Result<PathBuf> {
    let path = client.translate_remote_to_local(root)?;
    if !path.is_absolute() || !path.is_dir() || path.canonicalize()? != path {
        return Err(hold("missing, aliased or invalid download root"));
    }
    Ok(path)
}

fn is_hex_of_len(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn classify_v2_hint(hash: &str, info_hash_v2: Option<&str>) -> Option<&'static str> {
    let v2 = info_hash_v2?;
    if is_hex_of_len(v2, 64) {
        if v2.to_ascii_lowercase().starts_with(hash) {
            Some("pure v2 torrent handoff is unsupported")
        } else {
            Some("hybrid v1/v2 torrent handoff is unsupported")
        }
    } else {
        Some("pure v2 or malformed v2 metadata handoff is unsupported")
    }
}

fn classify_source_row(source: &dyn TransferBackend, row: &TransferInfo) -> Result<String> {
    if row.backend != source.kind()
        || !row.instance_id.eq_ignore_ascii_case(source.instance_id())
        || row.id.trim().is_empty()
    {
        return Err(hold("source is not uniquely identified"));
    }
    if row
        .tags
        .iter()
        .any(|t| monarr_core::contains_ownership_tag(t))
    {
        return Err(hold("source is managed by Monarr"));
    }
    let hash = row.info_hash.to_ascii_lowercase();
    if is_hex_of_len(&hash, 64) {
        return Err(hold("pure v2 torrent handoff is unsupported"));
    }
    if !is_hex_of_len(&hash, 40) {
        return Err(hold("source info hash is invalid"));
    }
    if let Some(reason) = classify_v2_hint(&hash, row.info_hash_v2.as_deref()) {
        return Err(hold(reason));
    }
    if row.state == TransferState::FetchingMetadata || row.has_metadata == Some(false) {
        return Err(hold(
            "magnet-only torrent without resolved metainfo cannot be handed off",
        ));
    }
    if row.is_private
        || row
            .tracker_domain
            .as_deref()
            .is_some_and(crate::is_strict_whitelist_tracker_domain)
    {
        return Err(hold(
            "private tracker obligations require separate approval",
        ));
    }
    if matches!(
        row.state,
        TransferState::Downloading
            | TransferState::Queued
            | TransferState::Checking
            | TransferState::Error
    ) || !row.progress.is_finite()
        || row.progress < 1.0
        || row.amount_left.is_some_and(|n| n != 0)
    {
        return Err(hold("incomplete transfer cannot be handed off"));
    }
    if !matches!(row.state, TransferState::Seeding | TransferState::Paused) {
        return Err(hold("source transfer state is not eligible for handoff"));
    }
    Ok(hash)
}

// Restrict staging to fully selected, original-layout payloads. No guessed
// renames, partial packs, pad-file writes or lossy priority conversions.
fn check_manifest(meta: &TorrentMetainfo, transfer: &TransferInfo) -> Result<()> {
    if transfer.has_metadata == Some(false) {
        return Err(hold(
            "magnet-only torrent without resolved metainfo cannot be handed off",
        ));
    }
    if !transfer.progress.is_finite()
        || transfer.progress != 1.0
        || transfer.amount_left.is_some_and(|n| n != 0)
    {
        return Err(hold("incomplete transfer cannot be handed off"));
    }
    let expected = meta.resolved_file_paths(&transfer.save_path);
    if expected.is_empty()
        || expected.len() != meta.files.len()
        || expected.len() != transfer.files.len()
        || transfer.files.iter().enumerate().any(|(i, f)| {
            f.index != i
                || f.path != expected[i].0
                || f.size_bytes != expected[i].1
                || f.priority != TransferFilePriority::Normal
        })
    {
        return Err(hold("renamed, unselected or unsupported file manifest"));
    }
    if transfer
        .files
        .iter()
        .any(|f| !f.progress.is_finite() || f.progress != 1.0 || f.verified_bytes != f.size_bytes)
    {
        return Err(hold("incomplete transfer cannot be handed off"));
    }
    Ok(())
}

async fn verify_bytes(meta: Arc<TorrentMetainfo>, root: PathBuf) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let paths = meta.resolved_file_paths(&root);
        let snapshot = || -> Result<String> {
            let mut digest = Sha256::new();
            let mut seen = HashSet::new();
            let dir = StorageEngine::inspect_file(&root)?;
            digest.update(dir.dev.to_be_bytes());
            digest.update(dir.ino.to_be_bytes());
            for (path, length) in &paths {
                let id = StorageEngine::inspect_file(path)?;
                if path.canonicalize()? != *path
                    || !path.starts_with(&root)
                    || !path.is_file()
                    || id.ino == 0
                    || id.size_bytes != *length
                    || !seen.insert((id.dev, id.ino))
                {
                    return Err(hold("payload path, identity or length mismatch"));
                }
                digest.update(serde_json::to_vec(&id).map_err(|_| hold("invalid file identity"))?);
            }
            Ok(hex::encode(digest.finalize()))
        };
        let before = snapshot()?;
        let physical: Vec<_> = paths.iter().map(|(path, _)| path.clone()).collect();
        let (good, total) = meta.verify_pieces_against_paths(&physical)?;
        if total == 0 || good != total || before != snapshot()? {
            return Err(hold("payload changed or failed piece verification"));
        }
        Ok(before)
    })
    .await
    .map_err(|_| hold("verification worker interrupted"))?
}

// A durable fence for the content key spans both endpoints. Never store raw
// metainfo, credentials, tracker URLs or error bodies in the receipt.
#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    fingerprint: String,
    marker: String,
    remote_id: Option<String>,
    target_added_at: Option<chrono::DateTime<chrono::Utc>>,
    originally_active: bool,
    stage: String,
    uploaded_bytes: u64,
    seed_time_secs: u64,
    ratio: f64,
}

impl Receipt {
    async fn record(&self, db: &Database, key: &str, before: Option<&str>) -> Result<()> {
        let key = key.to_owned();
        let before = before.map(str::to_owned);
        let encoded = serde_json::to_string(self).map_err(|_| hold("invalid handoff receipt"))?;
        let marker = self.marker.clone();
        db.with_conn(move |conn| {
            let rows = if let Some(before) = before {
                conn.execute("UPDATE kv_settings SET value_json=?2,updated_at=?3 WHERE key=?1
                      AND json_extract(value_json,'$.marker')=?4 AND json_extract(value_json,'$.stage')=?5",
                    rusqlite::params![key,encoded,chrono::Utc::now().to_rfc3339(),marker,before])
            } else {
                let hash=key.strip_prefix("bt.handoff.v1.").ok_or_else(||hold("invalid handoff key"))?;
                conn.execute("INSERT INTO kv_settings(key,value_json,updated_at)
                    SELECT ?1,?2,?3
                    WHERE NOT EXISTS(SELECT 1 FROM kv_settings WHERE key='bt.crossseed.v1.' || ?4)
                      AND NOT EXISTS(SELECT 1 FROM torrent_attempts WHERE info_hash=?4)
                      AND NOT EXISTS(SELECT 1 FROM transfer_bindings WHERE info_hash=?4)
                      AND NOT EXISTS(SELECT 1 FROM usenet_jobs WHERE info_hash=?4)
                    ON CONFLICT(key) DO NOTHING",
                    rusqlite::params![key,encoded,chrono::Utc::now().to_rfc3339(),hash])
            }.map_err(|e| MonarrError::Database(e.to_string()))?;
            if rows != 1 {return Err(hold("handoff already reserved or changed"));}
            Ok(())
        }).await
    }

    async fn advance(&mut self, db: &Database, key: &str, next: &str) -> Result<()> {
        // A losing writer must never try to restore from the winner's stage.
        let pending = Self {
            stage: next.to_owned(),
            ..self.clone()
        };
        pending.record(db, key, Some(&self.stage)).await?;
        self.stage = pending.stage;
        Ok(())
    }

    fn matches_target(&self, target: &TransferInfo, source: &TransferInfo, remote: &Path) -> bool {
        let identity = match (&self.remote_id, self.target_added_at.as_ref()) {
            (Some(id), Some(at)) => id == &target.id && at == &target.added_at,
            (None, None) => self.stage == "submitting",
            _ => false,
        };
        identity
            && target.info_hash.eq_ignore_ascii_case(&source.info_hash)
            && target.total_bytes == source.total_bytes
            && target.is_private == source.is_private
            && target.tags.contains(&self.marker)
            && target.save_path == remote
            && source.tags.iter().all(|tag| target.tags.contains(tag))
            && target.category == source.category
    }
}

pub(super) fn route_identity<T: Serialize>(
    identity: &T,
    writable: bool,
) -> Option<([u8; 32], bool)> {
    let encoded = serde_json::to_vec(identity).ok()?;
    Some((Sha256::digest(encoded).into(), writable))
}

/// Check the object as well as its name. A removed route must not be
/// contacted, even for a version or permission probe.
async fn current_route(
    router: &TransferRouter,
    client: &dyn TransferBackend,
    category: Option<&str>,
) -> Result<([u8; 32], bool)> {
    let active = instance(router, client.kind(), Some(client.instance_id()), false).await?;
    if !std::ptr::addr_eq(Arc::as_ptr(&active), std::ptr::from_ref(client)) {
        return Err(hold("handoff endpoint was replaced"));
    }
    client.prepare_handoff_route().await?;
    client
        .handoff_route(category)
        .ok_or_else(|| hold("cannot verify handoff endpoint"))
}

async fn command(client: &dyn TransferBackend, hash: &str, action: TransferAction) -> Result<()> {
    client
        .control_transfer(hash, action, DeletePolicy::TorrentOnly)
        .await
}

async fn handoff(
    router: &TransferRouter,
    db: Option<&Database>,
    source: &dyn TransferBackend,
    target: &dyn TransferBackend,
    row: &TransferInfo,
    req: &TransferMigrationRequest,
) -> Result<String> {
    let hash = classify_source_row(source, row)?;
    let category = row.category.as_deref();
    let routes = || async {
        let source_route = current_route(router, source, category).await?;
        let target_route = current_route(router, target, category).await?;
        Ok::<_, MonarrError>((source_route, target_route))
    };
    let reviewed = if req.dry_run {
        None
    } else {
        Some(routes().await?)
    };
    let ensure_current = || async {
        if let Some(expected) = reviewed {
            if routes().await? != expected {
                return Err(hold("handoff endpoint or permission changed"));
            }
        }
        Ok::<_, MonarrError>(())
    };
    let raw = match source.export_torrent(&hash).await {
        Ok(raw) => raw,
        Err(_) => {
            if let Ok(detail) = source.inspect_transfer(&hash).await {
                if detail.info.state == TransferState::FetchingMetadata
                    || detail.info.has_metadata == Some(false)
                {
                    return Err(hold(
                        "magnet-only torrent without resolved metainfo cannot be handed off",
                    ));
                }
            }
            return Err(hold(
                "source export unavailable (magnet-only or unsupported export)",
            ));
        }
    };
    let meta =
        Arc::new(TorrentMetainfo::from_bytes(&raw).map_err(|_| hold("invalid source export"))?);
    match meta.protocol_version {
        TorrentVersion::V2 => return Err(hold("pure v2 torrent handoff is unsupported")),
        TorrentVersion::Hybrid => return Err(hold("hybrid v1/v2 torrent handoff is unsupported")),
        TorrentVersion::V1 => {}
    }
    if let Some(reason) = classify_v2_hint(&hash, row.info_hash_v2.as_deref()) {
        return Err(hold(reason));
    }
    if meta.info_hash_v1_hex != hash {
        return Err(hold(
            "exported metainfo identity does not match source hash",
        ));
    }
    if meta.files.iter().any(|f| f.is_padding) {
        return Err(hold("padded torrent layout is unsupported"));
    }
    if meta.is_private
        || row.is_private
        || meta.all_announce_urls().iter().any(|url| {
            crate::extract_tracker_host(url)
                .is_none_or(|host| crate::is_strict_whitelist_tracker_domain(&host))
        })
    {
        return Err(hold(
            "private tracker obligations require separate approval",
        ));
    }
    let root = local_root(source, &row.save_path)?;
    let remote = target.translate_local_to_remote(&root)?;
    if local_root(target, &remote)? != root {
        return Err(hold("destination mapping does not round-trip"));
    }
    let detail = source.inspect_transfer(&hash).await?.info;
    let _ = classify_source_row(source, &detail)?;
    if !same_source(row, &detail)
        || !detail.info_hash.eq_ignore_ascii_case(&hash)
        || detail.state != row.state
    {
        return Err(hold("source changed during inspection"));
    }
    check_manifest(&meta, &detail)?;
    let proof = verify_bytes(meta.clone(), root.clone()).await?;
    let key = format!("bt.handoff.v1.{hash}");
    let prior = match db {
        Some(db) => db.get_kv(&key).await?,
        None => None,
    };
    if let Some(db) = db {
        if db.handoff_preflight(&hash).await?.is_some()
            || !db.find_transfer_bindings_by_hash(&hash).await?.is_empty()
            || db.usenet_job_instance(&hash).await?.is_some()
            || db
                .get_kv(&format!("bt.crossseed.v1.{hash}"))
                .await?
                .is_some()
        {
            return Err(hold("active or unresolved ownership prevents staging"));
        }
    }
    ensure_current().await?;
    if prior.is_none() && observe(target, &hash).await?.is_some() {
        return Err(hold("destination already contains this torrent"));
    }
    let (version, export) = export_digest(
        source.kind(),
        &raw,
        prior.as_ref().and_then(|r| r["fingerprint"].as_str()),
    )?;
    if req.dry_run {
        let live = observe(source, &hash)
            .await?
            .ok_or_else(|| hold("source disappeared during preview"))?;
        if !same_source(row, &live) || live.state != row.state || live.progress != row.progress {
            return Err(hold("source changed during preview"));
        }
        if prior.is_some() {
            return Err(hold("existing handoff receipt requires reconciliation"));
        }
        return Ok(format!("{} → {}. Verified {} bytes, file slots and {} tracker tiers. Destination recheck, owner switch and retirement remain pending.",
            source.instance_id(), target.instance_id(), meta.total_size, meta.announce_tiers().len()));
    }

    let db = db.ok_or_else(|| hold("live handoff requires a durable database"))?;
    let (origin, destination) = reviewed.ok_or_else(|| hold("missing route proof"))?;
    let fingerprint = hex::encode(Sha256::digest(
        serde_json::to_vec(&(
            (origin.0, destination.0),
            source.kind(),
            source.instance_id(),
            target.kind(),
            target.instance_id(),
            &row.id,
            row.added_at,
            &row.save_path,
            &remote,
            &row.category,
            &row.tags,
            row.ratio_limit,
            row.seeding_time_limit_mins,
            row.inactive_seeding_time_limit_mins,
            export,
            &proof,
        ))
        .map_err(|_| hold("invalid handoff snapshot"))?,
    ));
    let fingerprint = format!("{version}{fingerprint}");
    let fresh = prior.is_none();
    let mut receipt: Receipt = match prior {
        Some(value) => {
            serde_json::from_value(value).map_err(|_| hold("invalid handoff receipt"))?
        }
        None => Receipt {
            fingerprint: fingerprint.clone(),
            marker: format!("monarr-handoff-{:032x}", rand::random::<u128>()),
            remote_id: None,
            target_added_at: None,
            originally_active: row.state == TransferState::Seeding,
            stage: "reserved".into(),
            uploaded_bytes: row.uploaded_bytes,
            seed_time_secs: row.seed_time_secs,
            ratio: row.ratio,
        },
    };
    if receipt.fingerprint != fingerprint
        || (!fresh
            && (row.state != TransferState::Paused
                || !matches!(
                    receipt.stage.as_str(),
                    "reserved" | "submitting" | "rechecking" | "checking_seen" | "verified"
                )))
    {
        return Err(hold(
            "existing handoff fenced, inspect both clients before changing ownership",
        ));
    }
    // A refused command after the pause would strand an active seed behind a
    // reservation. The source is only commanded when this run pauses it.
    if !destination.1 || (fresh && receipt.originally_active && !origin.1) {
        return Err(hold("read-only endpoint cannot accept handoff commands"));
    }
    if fresh {
        receipt.record(db, &key, None).await?;
    }
    let observed_source = || async {
        ensure_current().await?;
        observe(source, &hash)
            .await?
            .filter(|r| same_source(row, r))
            .ok_or_else(|| hold("source identity changed"))
    };
    let wait = Duration::from_millis(req.settle_ms.min(30_000));
    if fresh {
        if observed_source().await?.state != row.state {
            return Err(hold("source activity changed"));
        }
        if receipt.originally_active {
            // A lost pause reply is reconciled from the exact owner.
            ensure_current().await?;
            let _ = command(source, &hash, TransferAction::Pause).await;
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
    }
    if observed_source().await?.state != TransferState::Paused {
        return Err(hold("source pause was not confirmed"));
    }

    let mut rejected = false;
    let result: Result<()> = async {
        // Only the winner of the reserved → submitting CAS can send an add.
        // A crash after the pause and before this CAS is therefore resumable.
        if receipt.stage == "reserved" {
            ensure_current().await?;
            let paused = source.inspect_transfer(&hash).await?.info;
            if !same_source(row, &paused)
                || paused.state != TransferState::Paused
                || observe(target, &hash).await?.is_some()
            {
                return Err(hold(
                    "source changed or destination appeared before submission",
                ));
            }
            check_manifest(&meta, &paused)?;
            if verify_bytes(meta.clone(), root.clone()).await? != proof {
                return Err(hold("payload changed during source pause"));
            }
            receipt.advance(db, &key, "submitting").await?;
            let mut tags = row.tags.clone();
            tags.push(receipt.marker.clone());
            let add = AddTransferRequest {
                save_path: Some(remote.clone()),
                category: row.category.clone(),
                tags,
                paused: true,
                skip_hash_check: false,
                auto_tmm: Some(false),
                content_layout: Some(TransferContentLayout::Original),
                instance_id: Some(target.instance_id().into()),
                preferred_backend: Some(target.kind()),
                tracker_hint: meta.tracker_domain(),
                ratio_limit: row.ratio_limit,
                seeding_time_limit_mins: row.seeding_time_limit_mins,
                inactive_seeding_time_limit_mins: row.inactive_seeding_time_limit_mins,
                ..AddTransferRequest::from_source(TransferSource::TorrentBytes(raw))
            };
            ensure_current().await?;
            // Never retry an uncertain add or use its response as ownership proof.
            if matches!(
                target.add_bound_transfer(add).await,
                Err(TransferSubmissionError::Rejected(_))
            ) {
                rejected = true;
                return Err(hold("destination rejected stopped add"));
            }
        }

        let deadline = tokio::time::Instant::now() + wait.max(Duration::from_millis(500));
        loop {
            ensure_current().await?;
            let current = observe(target, &hash).await?;
            if let Some(t) = current {
                if !receipt.matches_target(&t, row, &remote) {
                    return Err(hold("destination ownership, labels or path not confirmed"));
                }
                match (receipt.stage.as_str(), t.state) {
                    ("submitting", TransferState::Paused) => {
                        receipt.remote_id = Some(t.id);
                        receipt.target_added_at = Some(t.added_at);
                        receipt.advance(db, &key, "rechecking").await?;
                        ensure_current().await?;
                        let _ = command(target, &hash, TransferAction::Recheck).await;
                        continue;
                    }
                    ("rechecking", TransferState::Checking)
                        if crate::observed_piece_recheck(&t) =>
                    {
                        receipt.advance(db, &key, "checking_seen").await?;
                    }
                    ("checking_seen" | "verified", TransferState::Paused) => {
                        let checked = target.inspect_transfer(&hash).await?.info;
                        if !same_source(&t, &checked)
                            || checked.state != TransferState::Paused
                            || !checked.info_hash.eq_ignore_ascii_case(&hash)
                            || local_root(target, &checked.save_path)? != root
                        {
                            return Err(hold("destination identity changed during recheck"));
                        }
                        check_manifest(&meta, &checked)?;
                        if verify_bytes(meta.clone(), root.clone()).await? != proof
                            || observed_source().await?.state != TransferState::Paused
                            || !observe(target, &hash).await?.is_some_and(|latest| {
                                latest.state == TransferState::Paused
                                    && same_source(&checked, &latest)
                            })
                        {
                            return Err(hold("payload or source changed during recheck"));
                        }
                        if receipt.stage != "verified" {
                            receipt.advance(db, &key, "verified").await?;
                        }
                        return Ok(());
                    }
                    (_, TransferState::Paused | TransferState::Checking) => {}
                    _ => {
                        ensure_current().await?;
                        let _ = command(target, &hash, TransferAction::Pause).await;
                        return Err(hold("destination not stopped"));
                    }
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(hold(
                    "stopped recheck incomplete, receipt retained for reconciliation",
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    .await;
    if let Err(error) = result {
        // Restore activity only with a confirmed stopped, owned target or
        // definitive refusal. An uncertain dispatch remains durably fenced.
        ensure_current().await?;
        let safe = match observe(target, &hash).await {
            Ok(Some(t)) => {
                receipt.remote_id.is_some()
                    && t.state == TransferState::Paused
                    && receipt.matches_target(&t, row, &remote)
            }
            Ok(None) => rejected || receipt.stage == "reserved",
            Err(_) => false,
        };
        if safe
            && receipt.originally_active
            && fresh
            && observed_source().await?.state == TransferState::Paused
            && verify_bytes(meta.clone(), root).await? == proof
        {
            receipt.advance(db, &key, "restoring").await?;
            ensure_current().await?;
            let _ = command(source, &hash, TransferAction::Resume).await;
            // qBittorrent can acknowledge start while the inventory still says
            // stopped. Observe only, even if the resume response was lost.
            let confirmation = async {
                loop {
                    match observed_source().await?.state {
                        TransferState::Seeding => break,
                        TransferState::Paused | TransferState::Checking | TransferState::Queued => {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                        _ => return Ok::<_, MonarrError>(false),
                    }
                }
                // A delayed observation must not certify an activated or
                // replaced destination. A definite refusal left no owner.
                ensure_current().await?;
                Ok(match observe(target, &hash).await? {
                    Some(t) => {
                        receipt.remote_id.is_some()
                            && t.state == TransferState::Paused
                            && receipt.matches_target(&t, row, &remote)
                    }
                    None => receipt.remote_id.is_none(),
                })
            };
            let timeout = wait.max(Duration::from_millis(500));
            if matches!(
                tokio::time::timeout(timeout, confirmation).await,
                Ok(Ok(true))
            ) {
                receipt.advance(db, &key, "rolled_back").await?;
                return Err(hold("handoff failed, source activity rolled back"));
            }
            return Err(hold(
                "handoff failed, rollback unconfirmed, inspect both clients",
            ));
        }
        return Err(error);
    }
    Ok(format!("{} → {}. Verified stopped copy, source retained. Ownership, tracker obligations and routing unchanged.",
        source.instance_id(),target.instance_id()))
}

impl TransferRouter {
    pub async fn migrate_transfers_durable(
        &self,
        db: &Database,
        req: &TransferMigrationRequest,
    ) -> Result<TransferMigrationReport> {
        run(self, Some(db), req).await
    }
}

pub async fn migrate_transfers(
    router: &TransferRouter,
    req: &TransferMigrationRequest,
) -> Result<TransferMigrationReport> {
    run(router, None, req).await
}

async fn run(
    router: &TransferRouter,
    db: Option<&Database>,
    req: &TransferMigrationRequest,
) -> Result<TransferMigrationReport> {
    if req.remove_source
        || req.skip_hash_check
        || req.flip_tracker_route
        || !req.start_paused
        || (!req.dry_run && db.is_none())
    {
        return Err(hold("live handoff requires durable stopped staging, checking, original routing and source retention"));
    }
    let source = instance(
        router,
        req.source_backend,
        req.source_instance_id.as_deref(),
        req.dry_run,
    )
    .await?;
    let target = instance(
        router,
        req.target_backend,
        req.target_instance_id.as_deref(),
        req.dry_run,
    )
    .await?;
    if source
        .instance_id()
        .eq_ignore_ascii_case(target.instance_id())
    {
        return Err(hold("handoff endpoints must differ"));
    }
    let mut pending: HashSet<_> = req
        .info_hashes
        .iter()
        .map(|v| v.trim().to_ascii_lowercase())
        .collect();
    if pending.contains("") || (!req.dry_run && pending.is_empty()) {
        return Err(hold("live handoff requires explicit torrent hashes"));
    }
    let all = pending.is_empty();
    let filter = req
        .tracker_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut report = TransferMigrationReport {
        source_backend: req.source_backend,
        target_backend: req.target_backend,
        dry_run: req.dry_run,
        total_candidates: 0,
        migrated: 0,
        planned: 0,
        skipped: 0,
        failed: 0,
        flipped_routes: vec![],
        items: vec![],
    };
    let rows = source.removal_inventory(false).await?;
    let mut seen = HashSet::new();
    if rows
        .iter()
        .any(|row| !seen.insert(row.info_hash.to_ascii_lowercase()))
    {
        return Err(hold("ambiguous source inventory"));
    }
    for row in rows {
        let hash = row.info_hash.to_ascii_lowercase();
        if filter.is_some_and(|domain| {
            !row.tracker_domain
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case(domain))
        }) || (!all && !pending.remove(&hash))
        {
            continue;
        }
        let (status, detail) =
            match handoff(router, db, source.as_ref(), target.as_ref(), &row, req).await {
                Ok(detail) if req.dry_run => {
                    report.planned += 1;
                    (TransferMigrationStatus::Planned, detail)
                }
                Ok(detail) => {
                    report.migrated += 1;
                    (TransferMigrationStatus::Migrated, detail)
                }
                Err(e) => {
                    report.failed += 1;
                    let detail = match e {
                        MonarrError::Policy(msg) if !msg.contains("://") => msg,
                        _ => "handoff could not be verified, inspect both clients".into(),
                    };
                    (TransferMigrationStatus::Failed, detail)
                }
            };
        report.items.push(TransferMigrationItem {
            info_hash: hash,
            name: row.name,
            tracker_domain: row.tracker_domain,
            save_path: row.save_path,
            status,
            detail,
        });
    }
    for hash in pending {
        report.failed += 1;
        report.items.push(TransferMigrationItem {
            info_hash: hash,
            name: String::new(),
            tracker_domain: None,
            save_path: PathBuf::new(),
            status: TransferMigrationStatus::Failed,
            detail: "source transfer absent or excluded".into(),
        });
    }
    report.total_candidates = report.items.len();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::QbittorrentConfig;

    #[tokio::test]
    async fn handoff_writability_follows_the_bound_endpoint_policy() -> Result<()> {
        use axum::{
            routing::{get, post},
            Router,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        // Nothing listens at 127.0.0.1:9: configuration writability still follows category rules,
        // while `current_route` fails closed when the live probe cannot reach the endpoint.
        let offline = Arc::new(crate::QbittorrentBackend::new(QbittorrentConfig {
            id: Some("offline".into()),
            url: "http://127.0.0.1:9".into(),
            read_only: true,
            allowed_write_categories: vec!["tv".into()],
            ..Default::default()
        })?);
        assert!(offline.handoff_route(Some("TV")).unwrap().1);
        for category in [None, Some("movies")] {
            assert!(!offline.handoff_route(category).unwrap().1);
        }
        let offline_router = TransferRouter::new(Default::default());
        offline_router.register_qbit_backend(offline.clone()).await;
        assert!(current_route(&offline_router, offline.as_ref(), Some("TV"))
            .await
            .is_err());

        // Live loopback endpoints prove `current_route` probes capabilities, enforces writability,
        // changes route digest on endpoint change, and rejects unregistered backends before probing.
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let spawn_probe = |calls: Arc<AtomicUsize>| async move {
            let calls_login = Arc::clone(&calls);
            let app = Router::new()
                .route(
                    "/api/v2/auth/login",
                    post(move || {
                        let c = Arc::clone(&calls_login);
                        async move {
                            c.fetch_add(1, Ordering::SeqCst);
                            (
                                axum::http::StatusCode::OK,
                                [("set-cookie", "SID=probe; HttpOnly; Path=/")],
                                "Ok.",
                            )
                        }
                    }),
                )
                .route("/api/v2/app/version", get(|| async { "v5.0.4" }))
                .route("/api/v2/app/webapiVersion", get(|| async { "2.11.4" }))
                .route(
                    "/api/v2/app/buildInfo",
                    get(|| async { r#"{"libtorrent":"2.0.10"}"# }),
                );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            (format!("http://{addr}"), handle)
        };

        let (url1, h1) = spawn_probe(Arc::clone(&probe_calls)).await;
        let (url2, h2) = spawn_probe(Arc::clone(&probe_calls)).await;
        let qbit = Arc::new(crate::QbittorrentBackend::new(QbittorrentConfig {
            id: Some("origin".into()),
            url: url1,
            read_only: true,
            allowed_write_categories: vec!["tv".into()],
            ..Default::default()
        })?);
        let router = TransferRouter::new(Default::default());
        router.register_qbit_backend(qbit.clone()).await;

        let grant = current_route(&router, qbit.as_ref(), Some("TV")).await?;
        assert!(grant.1);
        for category in [None, Some("movies")] {
            assert!(!current_route(&router, qbit.as_ref(), category).await?.1);
        }

        let mut changed = qbit.cfg();
        changed.url = url2;
        qbit.update_config(changed);
        assert_ne!(
            current_route(&router, qbit.as_ref(), Some("TV")).await?.0,
            grant.0
        );

        let hits_before_unregister = probe_calls.load(Ordering::SeqCst);
        router
            .unregister_backend_kind(TransferBackendKind::Qbittorrent)
            .await;
        assert!(current_route(&router, qbit.as_ref(), Some("TV"))
            .await
            .is_err());
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            hits_before_unregister,
            "removed route must not be contacted even for a capability probe"
        );
        h1.abort();
        h2.abort();
        Ok(())
    }

    #[test]
    fn handoff_export_identity_preserves_every_field_except_qbit_creation_time() {
        let qbit = TransferBackendKind::Qbittorrent;
        let original = b"d8:announce1:a13:announce-listll1:ael1:bee13:creation datei1e4:infod4:name1:xe8:url-listl1:ue1:z1:ve";
        let proof = export_digest(qbit, original, None).unwrap();
        assert_eq!(proof.0, QBIT_EXPORT_V2);
        let updated =
            |from: &str, to: &str| std::str::from_utf8(original).unwrap().replace(from, to);
        let later = updated("datei1e", "datei1797064017e");
        assert_eq!(
            proof,
            export_digest(qbit, later.as_bytes(), Some(proof.0)).unwrap()
        );
        for changed in [
            updated("announce1:a", "announce1:b"),
            updated("l1:ael1:be", "l1:bel1:ae"),
            updated("4:name1:x", "4:name1:y"),
            updated("4:name1:x", "13:creation datei2e4:name1:x"),
            updated("url-listl1:u", "url-listl1:v"),
            updated("1:z1:v", "1:z1:w"),
            updated("13:creation datei1e", ""),
        ] {
            assert_ne!(
                proof,
                export_digest(qbit, changed.as_bytes(), Some(proof.0)).unwrap()
            );
        }
        for malformed in [
            updated("datei1e", "datei01e"),
            updated("datei1e", "datei-1e"),
            updated("datei1e", "date1:1"),
            updated("datei1e", "datei1e13:creation datei1e"),
            updated("1:z1:ve", "1:z1:ve "),
            updated("1:z1:ve", "1:z1:ve4:junk"),
        ] {
            assert!(export_digest(qbit, malformed.as_bytes(), None).is_err());
        }
        let exact = ("", hex::encode(Sha256::digest(original)));
        for (driver, prior) in [
            (qbit, Some("legacy")),
            (TransferBackendKind::Transmission, None),
        ] {
            assert_eq!(export_digest(driver, original, prior).unwrap(), exact);
            assert_ne!(
                export_digest(driver, later.as_bytes(), prior).unwrap(),
                exact
            );
        }
    }

    fn build_v1_torrent(
        name: &str,
        payload: &[u8],
        private: bool,
        announce: Option<&str>,
    ) -> (String, Vec<u8>) {
        use monarr_metainfo::bencode::BencodeValue;
        use sha1::{Digest as _, Sha1};
        use std::collections::BTreeMap;

        let piece_hash = Sha1::digest(payload).to_vec();
        let mut info = BTreeMap::new();
        info.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(piece_hash));
        if private {
            info.insert(b"private".to_vec(), BencodeValue::Int(1));
        }
        let info_bytes = BencodeValue::Dict(info.clone()).encode();
        let hash = hex::encode(Sha1::digest(&info_bytes));
        let mut root = BTreeMap::new();
        if let Some(url) = announce {
            root.insert(
                b"announce".to_vec(),
                BencodeValue::Bytes(url.as_bytes().to_vec()),
            );
        }
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        (hash, BencodeValue::Dict(root).encode())
    }

    fn build_pure_v2_torrent(name: &str, payload: &[u8]) -> (String, String, Vec<u8>) {
        use monarr_metainfo::bencode::BencodeValue;
        use std::collections::BTreeMap;

        let root_hash: [u8; 32] = Sha256::digest(payload).into();
        let mut leaf = BTreeMap::new();
        leaf.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        leaf.insert(
            b"pieces root".to_vec(),
            BencodeValue::Bytes(root_hash.to_vec()),
        );
        let mut file_node = BTreeMap::new();
        file_node.insert(b"".to_vec(), BencodeValue::Dict(leaf));
        let mut tree = BTreeMap::new();
        tree.insert(name.as_bytes().to_vec(), BencodeValue::Dict(file_node));

        let mut info = BTreeMap::new();
        info.insert(b"file tree".to_vec(), BencodeValue::Dict(tree));
        info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));

        let mut root = BTreeMap::new();
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let raw = BencodeValue::Dict(root).encode();
        let meta = TorrentMetainfo::from_bytes(&raw).expect("valid pure v2 metainfo");
        assert_eq!(meta.protocol_version, TorrentVersion::V2);
        let v2_hex = meta.info_hash_v2_hex.expect("v2 hash");
        (meta.info_hash_v1_hex, v2_hex, raw)
    }

    fn build_hybrid_torrent(name: &str, payload: &[u8]) -> (String, String, Vec<u8>) {
        use monarr_metainfo::bencode::BencodeValue;
        use sha1::{Digest as _, Sha1};
        use std::collections::BTreeMap;

        let piece_hash = Sha1::digest(payload).to_vec();
        let root_hash: [u8; 32] = Sha256::digest(payload).into();

        let mut v1_file = BTreeMap::new();
        v1_file.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        v1_file.insert(
            b"path".to_vec(),
            BencodeValue::List(vec![BencodeValue::Bytes(name.as_bytes().to_vec())]),
        );

        let mut leaf = BTreeMap::new();
        leaf.insert(b"length".to_vec(), BencodeValue::Int(payload.len() as i64));
        leaf.insert(
            b"pieces root".to_vec(),
            BencodeValue::Bytes(root_hash.to_vec()),
        );
        let mut file_node = BTreeMap::new();
        file_node.insert(b"".to_vec(), BencodeValue::Dict(leaf));
        let mut tree = BTreeMap::new();
        tree.insert(name.as_bytes().to_vec(), BencodeValue::Dict(file_node));

        let mut info = BTreeMap::new();
        info.insert(b"file tree".to_vec(), BencodeValue::Dict(tree));
        info.insert(
            b"files".to_vec(),
            BencodeValue::List(vec![BencodeValue::Dict(v1_file)]),
        );
        info.insert(b"meta version".to_vec(), BencodeValue::Int(2));
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(b"HybridPack".to_vec()),
        );
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(piece_hash));

        let mut root = BTreeMap::new();
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let raw = BencodeValue::Dict(root).encode();
        let meta = TorrentMetainfo::from_bytes(&raw).expect("valid hybrid metainfo");
        assert_eq!(meta.protocol_version, TorrentVersion::Hybrid);
        let v2_hex = meta.info_hash_v2_hex.expect("hybrid v2 hash");
        (meta.info_hash_v1_hex, v2_hex, raw)
    }

    struct MockHandoffBackend {
        driver: TransferBackendKind,
        instance: String,
        endpoint_gen: std::sync::atomic::AtomicUsize,
        writable: std::sync::atomic::AtomicBool,
        rows: std::sync::Mutex<Vec<TransferInfo>>,
        export_bytes: std::sync::Mutex<Option<Vec<u8>>>,
        pauses: std::sync::atomic::AtomicUsize,
        resumes: std::sync::atomic::AtomicUsize,
        adds: std::sync::atomic::AtomicUsize,
        rechecks: std::sync::atomic::AtomicUsize,
        removals: std::sync::atomic::AtomicUsize,
        recheck_client_state: std::sync::Mutex<Option<String>>,
        miss_check_window: std::sync::atomic::AtomicBool,
        complete_checking_after_poll: std::sync::atomic::AtomicBool,
        added_torrents: std::sync::Mutex<Vec<Vec<u8>>>,
    }

    impl MockHandoffBackend {
        fn new(
            driver: TransferBackendKind,
            instance: &str,
            writable: bool,
            rows: Vec<TransferInfo>,
            export_bytes: Option<Vec<u8>>,
        ) -> Self {
            Self {
                driver,
                instance: instance.to_string(),
                endpoint_gen: std::sync::atomic::AtomicUsize::new(0),
                writable: std::sync::atomic::AtomicBool::new(writable),
                rows: std::sync::Mutex::new(rows),
                export_bytes: std::sync::Mutex::new(export_bytes),
                pauses: std::sync::atomic::AtomicUsize::new(0),
                resumes: std::sync::atomic::AtomicUsize::new(0),
                adds: std::sync::atomic::AtomicUsize::new(0),
                rechecks: std::sync::atomic::AtomicUsize::new(0),
                removals: std::sync::atomic::AtomicUsize::new(0),
                recheck_client_state: std::sync::Mutex::new(None),
                miss_check_window: std::sync::atomic::AtomicBool::new(false),
                complete_checking_after_poll: std::sync::atomic::AtomicBool::new(false),
                added_torrents: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl TransferBackend for MockHandoffBackend {
        fn kind(&self) -> TransferBackendKind {
            self.driver
        }

        fn name(&self) -> &str {
            &self.instance
        }

        fn handoff_route(&self, _category: Option<&str>) -> Option<([u8; 32], bool)> {
            route_identity(
                &(
                    self.driver,
                    &self.instance,
                    self.endpoint_gen.load(std::sync::atomic::Ordering::SeqCst),
                ),
                self.writable.load(std::sync::atomic::Ordering::SeqCst),
            )
        }

        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            let mut rows = self.rows.lock().unwrap();
            let snap = rows.clone();
            if self
                .complete_checking_after_poll
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                for r in rows.iter_mut() {
                    if r.state == TransferState::Checking {
                        r.state = TransferState::Paused;
                        r.client_state = Some("stoppedUP".into());
                    }
                }
            }
            Ok(snap)
        }

        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|r| r.info_hash.eq_ignore_ascii_case(info_hash))
                .cloned())
        }

        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            self.adds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let raw = match &req.source {
                TransferSource::TorrentBytes(b) => b,
                _ => return Err(hold("expected torrent bytes")),
            };
            self.added_torrents.lock().unwrap().push(raw.clone());
            let meta = TorrentMetainfo::from_bytes(raw)?;
            let save_path = req.save_path.clone().unwrap_or_default();
            let files = meta
                .resolved_file_paths(&save_path)
                .into_iter()
                .enumerate()
                .map(|(index, (path, size_bytes))| monarr_core::TransferFile {
                    index,
                    path,
                    size_bytes,
                    verified_bytes: size_bytes,
                    progress: 1.0,
                    priority: TransferFilePriority::Normal,
                })
                .collect();
            let info = TransferInfo {
                id: meta.info_hash_v1_hex.clone(),
                info_hash: meta.info_hash_v1_hex,
                name: meta.name,
                backend: self.driver,
                instance_id: self.instance.clone(),
                state: TransferState::Paused,
                category: req.category,
                tags: req.tags,
                save_path,
                total_bytes: meta.total_size,
                progress: 1.0,
                amount_left: Some(0),
                has_metadata: Some(true),
                added_at: chrono::Utc::now(),
                files,
                ..Default::default()
            };
            self.rows.lock().unwrap().push(info.clone());
            Ok(info)
        }

        async fn add_bound_transfer(
            &self,
            req: AddTransferRequest,
        ) -> std::result::Result<TransferInfo, TransferSubmissionError> {
            self.add_transfer(req)
                .await
                .map_err(TransferSubmissionError::Rejected)
        }

        async fn control_transfer(
            &self,
            info_hash: &str,
            action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            let mut rows = self.rows.lock().unwrap();
            let row = rows
                .iter_mut()
                .find(|r| r.info_hash.eq_ignore_ascii_case(info_hash))
                .ok_or_else(|| hold("missing mock transfer"))?;
            match action {
                TransferAction::Pause => {
                    self.pauses
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    row.state = TransferState::Paused;
                }
                TransferAction::Resume => {
                    self.resumes
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    row.state = TransferState::Seeding;
                }
                TransferAction::Recheck => {
                    self.rechecks
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if self
                        .miss_check_window
                        .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        if let Some(cs) = self.recheck_client_state.lock().unwrap().clone() {
                            row.state = TransferState::Checking;
                            row.client_state = Some(cs);
                        } else {
                            // Recheck finishes before any checking state is observed.
                            row.state = TransferState::Paused;
                            row.client_state = Some("stoppedUP".into());
                        }
                    } else {
                        row.state = TransferState::Checking;
                        row.client_state = Some("checkingUP".into());
                    }
                }
                TransferAction::Remove => {
                    self.removals
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
            Ok(())
        }

        async fn health_check(&self) -> Result<()> {
            Ok(())
        }

        async fn export_torrent(&self, _info_hash: &str) -> Result<Vec<u8>> {
            self.export_bytes
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| hold("export unavailable"))
        }
    }

    fn base_row(
        instance: &str,
        hash: &str,
        root: &Path,
        file_name: &str,
        payload_len: u64,
    ) -> TransferInfo {
        TransferInfo {
            id: hash.to_string(),
            info_hash: hash.to_string(),
            name: file_name.to_string(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: instance.to_string(),
            state: TransferState::Seeding,
            save_path: root.to_path_buf(),
            total_bytes: payload_len,
            progress: 1.0,
            amount_left: Some(0),
            has_metadata: Some(true),
            added_at: chrono::Utc::now(),
            files: vec![monarr_core::TransferFile {
                index: 0,
                path: root.join(file_name),
                size_bytes: payload_len,
                verified_bytes: payload_len,
                progress: 1.0,
                priority: TransferFilePriority::Normal,
            }],
            ..Default::default()
        }
    }

    fn migration_req(hash: &str, dry_run: bool) -> TransferMigrationRequest {
        TransferMigrationRequest {
            source_backend: TransferBackendKind::Qbittorrent,
            target_backend: TransferBackendKind::Qbittorrent,
            source_instance_id: Some("origin".into()),
            target_instance_id: Some("destination".into()),
            tracker_filter: None,
            info_hashes: vec![hash.to_string()],
            dry_run,
            remove_source: false,
            skip_hash_check: false,
            start_paused: true,
            flip_tracker_route: false,
            settle_ms: 0,
        }
    }

    #[tokio::test]
    async fn handoff_classifies_pure_v2_hybrid_magnet_private_and_incomplete_fail_closed(
    ) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let payload = b"p04-handoff-classification-payload";
        let file_name = "sample.bin";
        std::fs::write(root.join(file_name), payload)?;
        let len = payload.len() as u64;

        let (v1_hash, v1_raw) = build_v1_torrent(file_name, payload, false, None);
        let (priv_hash, priv_raw) = build_v1_torrent(
            file_name,
            payload,
            true,
            Some("https://tracker.landof.tv/secret-passkey-123/announce"),
        );
        let (v2_trunc, v2_full, v2_raw) = build_pure_v2_torrent(file_name, payload);
        let (hyb_v1, hyb_v2, hyb_raw) = build_hybrid_torrent(file_name, payload);

        let cases: Vec<(&str, TransferInfo, Option<Vec<u8>>, &str)> = vec![
            (
                "pure_v2_full_hash",
                base_row("origin", &v2_full, &root, file_name, len),
                Some(v2_raw.clone()),
                "pure v2",
            ),
            (
                "pure_v2_export_without_hint",
                base_row("origin", &v2_trunc, &root, file_name, len),
                Some(v2_raw.clone()),
                "pure v2",
            ),
            (
                "pure_v2_truncated_hint",
                {
                    let mut r = base_row("origin", &v2_trunc, &root, file_name, len);
                    r.info_hash_v2 = Some(v2_full.clone());
                    r
                },
                None,
                "pure v2",
            ),
            (
                "hybrid_export_without_hint",
                base_row("origin", &hyb_v1, &root, file_name, len),
                Some(hyb_raw),
                "hybrid",
            ),
            (
                "hybrid_v2_hint",
                {
                    let mut r = base_row("origin", &hyb_v1, &root, file_name, len);
                    r.info_hash_v2 = Some(hyb_v2);
                    r
                },
                None,
                "hybrid",
            ),
            (
                "magnet_fetching_metadata",
                {
                    let mut r = base_row("origin", &v1_hash, &root, file_name, len);
                    r.state = TransferState::FetchingMetadata;
                    r.has_metadata = Some(false);
                    r
                },
                None,
                "magnet-only",
            ),
            (
                "magnet_paused_no_metadata",
                {
                    let mut r = base_row("origin", &v1_hash, &root, file_name, len);
                    r.state = TransferState::Paused;
                    r.has_metadata = Some(false);
                    r
                },
                None,
                "magnet-only",
            ),
            (
                "private_flag_and_strict_tracker",
                base_row("origin", &priv_hash, &root, file_name, len),
                Some(priv_raw),
                "private tracker",
            ),
            (
                "private_row_flag",
                {
                    let mut r = base_row("origin", &v1_hash, &root, file_name, len);
                    r.is_private = true;
                    r
                },
                Some(v1_raw.clone()),
                "private tracker",
            ),
            (
                "incomplete_downloading_state",
                {
                    let mut r = base_row("origin", &v1_hash, &root, file_name, len);
                    r.state = TransferState::Downloading;
                    r.progress = 0.5;
                    r.amount_left = Some(len / 2);
                    r
                },
                Some(v1_raw.clone()),
                "incomplete",
            ),
            (
                "incomplete_paused_partial_bytes",
                {
                    let mut r = base_row("origin", &v1_hash, &root, file_name, len);
                    r.state = TransferState::Paused;
                    r.files[0].verified_bytes = len - 1;
                    r
                },
                Some(v1_raw),
                "incomplete",
            ),
        ];

        for (label, row, export, expected_substr) in cases {
            let hash = row.info_hash.clone();
            let db = Database::open_in_memory()?;
            let source = Arc::new(MockHandoffBackend::new(
                TransferBackendKind::Qbittorrent,
                "origin",
                true,
                vec![row],
                export,
            ));
            let target = Arc::new(MockHandoffBackend::new(
                TransferBackendKind::Qbittorrent,
                "destination",
                true,
                vec![],
                None,
            ));
            let router = TransferRouter::new(Default::default());
            router.register_backend(source.clone()).await;
            router.register_backend(target.clone()).await;

            for dry_run in [true, false] {
                let report = router
                    .migrate_transfers_durable(&db, &migration_req(&hash, dry_run))
                    .await?;
                assert_eq!(report.failed, 1, "{label} dry_run={dry_run}: {report:?}");
                assert_eq!(report.migrated, 0, "{label} dry_run={dry_run}");
                assert_eq!(report.planned, 0, "{label} dry_run={dry_run}");
                assert!(
                    report.items[0].detail.contains(expected_substr),
                    "{label} dry_run={dry_run}: expected {expected_substr:?} in {:?}",
                    report.items[0].detail
                );
                assert!(
                    !report.items[0].detail.contains("secret-passkey-123"),
                    "{label}: passkey leaked"
                );
            }
            assert_eq!(
                source.pauses.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{label}: source must never pause"
            );
            assert_eq!(
                source.removals.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{label}: source must never remove"
            );
            assert_eq!(
                target.adds.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{label}: target must never receive add"
            );
            assert_eq!(
                target.removals.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "{label}: target must never remove"
            );
            assert!(
                db.get_kv(&format!("bt.handoff.v1.{}", hash.to_ascii_lowercase()))
                    .await?
                    .is_none(),
                "{label}: receipt must not be recorded"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn handoff_unwritable_target_prevents_pause_and_endpoint_change_blocks_replay(
    ) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let payload = b"p04-unwritable-and-endpoint-change-payload";
        let file_name = "movie.mkv";
        std::fs::write(root.join(file_name), payload)?;
        let (hash, raw) = build_v1_torrent(file_name, payload, false, None);

        // 1. Unwritable target prevents pausing an active source and writes no receipt.
        let db = Database::open_in_memory()?;
        let source = Arc::new(MockHandoffBackend::new(
            TransferBackendKind::Qbittorrent,
            "origin",
            true,
            vec![base_row(
                "origin",
                &hash,
                &root,
                file_name,
                payload.len() as u64,
            )],
            Some(raw.clone()),
        ));
        let target = Arc::new(MockHandoffBackend::new(
            TransferBackendKind::Qbittorrent,
            "destination",
            false,
            vec![],
            None,
        ));
        let router = TransferRouter::new(Default::default());
        router.register_backend(source.clone()).await;
        router.register_backend(target.clone()).await;

        let req = migration_req(&hash, false);
        let held = router.migrate_transfers_durable(&db, &req).await?;
        assert_eq!((held.failed, held.migrated), (1, 0));
        assert_eq!(
            held.items[0].detail,
            "read-only endpoint cannot accept handoff commands"
        );
        assert_eq!(source.pauses.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(target.adds.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            source.get_transfer(&hash).await?.unwrap().state,
            TransferState::Seeding
        );
        assert!(db.get_kv(&format!("bt.handoff.v1.{hash}")).await?.is_none());

        // 2. After source is paused with a durable reserved receipt, changing target endpoint
        //    under the same instance name blocks replay with zero writes.
        target
            .writable
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let key = format!("bt.handoff.v1.{hash}");
        let origin_route = current_route(&router, source.as_ref(), None).await?;
        let target_route = current_route(&router, target.as_ref(), None).await?;
        let meta = Arc::new(TorrentMetainfo::from_bytes(&raw)?);
        let proof = verify_bytes(meta, root.clone()).await?;
        let (version, export) = export_digest(TransferBackendKind::Qbittorrent, &raw, None)?;
        let row = source.get_transfer(&hash).await?.unwrap();
        let fingerprint = format!(
            "{version}{}",
            hex::encode(Sha256::digest(
                serde_json::to_vec(&(
                    (origin_route.0, target_route.0),
                    source.kind(),
                    source.instance_id(),
                    target.kind(),
                    target.instance_id(),
                    &row.id,
                    row.added_at,
                    &row.save_path,
                    &root,
                    &row.category,
                    &row.tags,
                    row.ratio_limit,
                    row.seeding_time_limit_mins,
                    row.inactive_seeding_time_limit_mins,
                    export,
                    &proof,
                ))
                .unwrap()
            ))
        );
        source
            .control_transfer(&hash, TransferAction::Pause, DeletePolicy::TorrentOnly)
            .await?;
        let reserved = Receipt {
            fingerprint,
            marker: "monarr-handoff-0123456789abcdef0123456789abcdef".into(),
            remote_id: None,
            target_added_at: None,
            originally_active: true,
            stage: "reserved".into(),
            uploaded_bytes: 0,
            seed_time_secs: 0,
            ratio: 0.0,
        };
        reserved.record(&db, &key, None).await?;

        // Mutate destination endpoint identity under the same instance name.
        target
            .endpoint_gen
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let blocked = router.migrate_transfers_durable(&db, &req).await?;
        assert_eq!((blocked.failed, blocked.migrated), (1, 0));
        assert!(
            blocked.items[0].detail.contains("existing handoff fenced"),
            "{:?}",
            blocked.items[0].detail
        );
        assert_eq!(source.pauses.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(source.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(source.removals.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(target.adds.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(target.rechecks.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(target.removals.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(db.get_kv(&key).await?.unwrap()["stage"], "reserved");
        Ok(())
    }

    #[tokio::test]
    async fn handoff_missed_verification_window_retains_rechecking_across_restart_without_resume(
    ) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let db_path = root.join("handoff.sqlite");
        let payload = b"p04-missed-recheck-window-payload";
        let file_name = "episode.mkv";
        std::fs::write(root.join(file_name), payload)?;
        let (hash, raw) = build_v1_torrent(file_name, payload, false, None);

        // Start with a stopped source so missed verification cannot roll back to active.
        let mut row = base_row("origin", &hash, &root, file_name, payload.len() as u64);
        row.state = TransferState::Paused;
        let source = Arc::new(MockHandoffBackend::new(
            TransferBackendKind::Qbittorrent,
            "origin",
            true,
            vec![row],
            Some(raw),
        ));
        let target = Arc::new(MockHandoffBackend::new(
            TransferBackendKind::Qbittorrent,
            "destination",
            true,
            vec![],
            None,
        ));
        // Destination misses the piece-check window: reports queuedForChecking or settles Paused
        // without ever presenting checkingUP / checkingDL.
        target
            .miss_check_window
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *target.recheck_client_state.lock().unwrap() = Some("queuedForChecking".into());

        let router = TransferRouter::new(Default::default());
        router.register_backend(source.clone()).await;
        router.register_backend(target.clone()).await;

        let req = migration_req(&hash, false);
        let key = format!("bt.handoff.v1.{hash}");

        // First attempt: adds once, triggers recheck once, never observes real piece checking.
        let db = Database::open(&db_path)?;
        let first = router.migrate_transfers_durable(&db, &req).await?;
        assert_eq!((first.failed, first.migrated), (1, 0), "{first:?}");
        assert_eq!(
            first.items[0].detail,
            "stopped recheck incomplete, receipt retained for reconciliation"
        );
        let receipt_after_first = db.get_kv(&key).await?.unwrap();
        assert_eq!(receipt_after_first["stage"], "rechecking");
        assert_eq!(target.adds.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(target.rechecks.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(source.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(target.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(db);

        // Simulate destination already showing stoppedUP (100% complete) before restart replay.
        {
            let mut rows = target.rows.lock().unwrap();
            rows[0].state = TransferState::Paused;
            rows[0].client_state = Some("stoppedUP".into());
        }

        // Reopen database (process restart) and replay: must stay held at `rechecking`,
        // must NOT repeat add/recheck, and must NEVER authorize resume on source or target.
        let db = Database::open(&db_path)?;
        let second = router.migrate_transfers_durable(&db, &req).await?;
        assert_eq!((second.failed, second.migrated), (1, 0), "{second:?}");
        assert_eq!(
            second.items[0].detail,
            "stopped recheck incomplete, receipt retained for reconciliation"
        );
        assert_eq!(db.get_kv(&key).await?.unwrap(), receipt_after_first);
        assert_eq!(target.adds.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(target.rechecks.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(source.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(target.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            source.get_transfer(&hash).await?.unwrap().state,
            TransferState::Paused
        );
        assert_eq!(
            target.get_transfer(&hash).await?.unwrap().state,
            TransferState::Paused
        );
        Ok(())
    }

    #[tokio::test]
    async fn handoff_holds_target_size_or_privacy_drift_without_resuming() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let db = Database::open(&root.join("handoff-drift.sqlite"))?;
        let payload = b"p04-readback-drift-payload";
        let file_name = "drift.mkv";
        std::fs::write(root.join(file_name), payload)?;
        let (hash, raw) = build_v1_torrent(file_name, payload, false, None);

        let mut row = base_row("origin", &hash, &root, file_name, payload.len() as u64);
        row.state = TransferState::Paused;
        let source = Arc::new(MockHandoffBackend::new(
            TransferBackendKind::Qbittorrent,
            "origin",
            true,
            vec![row],
            Some(raw),
        ));
        let target = Arc::new(MockHandoffBackend::new(
            TransferBackendKind::Qbittorrent,
            "destination",
            true,
            vec![],
            None,
        ));
        target
            .complete_checking_after_poll
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let router = TransferRouter::new(Default::default());
        router.register_backend(source.clone()).await;
        router.register_backend(target.clone()).await;

        let req = migration_req(&hash, false);
        let first = router.migrate_transfers_durable(&db, &req).await?;
        assert_eq!((first.migrated, first.failed), (1, 0), "{first:?}");

        // Simulate destination size drift after recheck -> replay refuses completion and never resumes.
        {
            let mut rows = target.rows.lock().unwrap();
            rows[0].total_bytes += 1;
        }
        let drifted = router.migrate_transfers_durable(&db, &req).await?;
        assert_eq!((drifted.migrated, drifted.failed), (0, 1));

        // Simulate privacy drift with restored size -> replay still refuses completion and never resumes.
        {
            let mut rows = target.rows.lock().unwrap();
            rows[0].total_bytes -= 1;
            rows[0].is_private = true;
        }
        let priv_drifted = router.migrate_transfers_durable(&db, &req).await?;
        assert_eq!((priv_drifted.migrated, priv_drifted.failed), (0, 1));
        assert_eq!(target.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(source.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);
        Ok(())
    }

    fn build_multifile_v1_with_tiers(
        name: &str,
        files: &[(&[&str], &[u8])],
        private: bool,
        tiers: &[&[&str]],
    ) -> (String, Vec<u8>) {
        use monarr_metainfo::bencode::BencodeValue;
        use sha1::{Digest as _, Sha1};
        use std::collections::BTreeMap;

        const PIECE_LEN: usize = 16_384;
        let mut combined = Vec::new();
        let mut file_dicts = Vec::with_capacity(files.len());
        for (segments, data) in files {
            combined.extend_from_slice(data);
            let path_list = segments
                .iter()
                .map(|s| BencodeValue::Bytes(s.as_bytes().to_vec()))
                .collect();
            file_dicts.push(BencodeValue::Dict(BTreeMap::from([
                (b"length".to_vec(), BencodeValue::Int(data.len() as i64)),
                (b"path".to_vec(), BencodeValue::List(path_list)),
            ])));
        }
        let mut pieces = Vec::new();
        for chunk in combined.chunks(PIECE_LEN) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }
        let mut info = BTreeMap::new();
        info.insert(b"files".to_vec(), BencodeValue::List(file_dicts));
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(
            b"piece length".to_vec(),
            BencodeValue::Int(PIECE_LEN as i64),
        );
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
        if private {
            info.insert(b"private".to_vec(), BencodeValue::Int(1));
        }
        let info_bytes = BencodeValue::Dict(info.clone()).encode();
        let hash = hex::encode(Sha1::digest(&info_bytes));

        let mut root = BTreeMap::new();
        if let Some(primary) = tiers.first().and_then(|t| t.first()) {
            root.insert(
                b"announce".to_vec(),
                BencodeValue::Bytes(primary.as_bytes().to_vec()),
            );
        }
        if !tiers.is_empty() {
            let tier_list = tiers
                .iter()
                .map(|tier| {
                    BencodeValue::List(
                        tier.iter()
                            .map(|u| BencodeValue::Bytes(u.as_bytes().to_vec()))
                            .collect(),
                    )
                })
                .collect();
            root.insert(b"announce-list".to_vec(), BencodeValue::List(tier_list));
        }
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        (hash, BencodeValue::Dict(root).encode())
    }

    #[tokio::test]
    async fn handoff_multifile_selective_priority_rejected_and_tracker_tiers_preserved_across_two_reopens(
    ) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let db_path = root.join("handoff-multifile-tiers.sqlite");
        let pack_name = "Series.S01.MultiFile";
        let ep1 = vec![0x41u8; 20_000];
        let note = vec![0x42u8; 512];
        let srt = vec![0x43u8; 1_024];

        let pack_dir = root.join(pack_name);
        std::fs::create_dir_all(pack_dir.join("Extras"))?;
        std::fs::create_dir_all(pack_dir.join("Sub"))?;
        std::fs::write(pack_dir.join("Episode.01.mkv"), &ep1)?;
        std::fs::write(pack_dir.join("Extras/Note.nfo"), &note)?;
        std::fs::write(pack_dir.join("Sub/Track.srt"), &srt)?;

        let leak_secret = "handoff_pk_secret_9911";
        let tiers: &[&[&str]] = &[
            &[
                "https://tier1-a.example/announce?passkey=handoff_pk_secret_9911",
                "https://tier1-b.example/announce",
            ],
            &["https://tier2.example/announce"],
        ];
        let (hash, raw) = build_multifile_v1_with_tiers(
            pack_name,
            &[
                (&["Episode.01.mkv"], &ep1),
                (&["Extras", "Note.nfo"], &note),
                (&["Sub", "Track.srt"], &srt),
            ],
            false,
            tiers,
        );
        let meta = TorrentMetainfo::from_bytes(&raw)?;
        assert_eq!(meta.announce_tiers().len(), 2);

        let build_multi_row = |prio1: TransferFilePriority| {
            let mut row = TransferInfo {
                id: hash.clone(),
                info_hash: hash.clone(),
                name: pack_name.to_string(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "origin".to_string(),
                state: TransferState::Seeding,
                save_path: root.clone(),
                total_bytes: meta.total_size,
                progress: 1.0,
                amount_left: Some(0),
                has_metadata: Some(true),
                added_at: chrono::Utc::now(),
                tracker_domain: Some("tier1-a.example".to_string()),
                ..Default::default()
            };
            row.files = meta
                .resolved_file_paths(&root)
                .into_iter()
                .enumerate()
                .map(|(index, (path, size_bytes))| monarr_core::TransferFile {
                    index,
                    path,
                    size_bytes,
                    verified_bytes: size_bytes,
                    progress: 1.0,
                    priority: if index == 1 {
                        prio1
                    } else {
                        TransferFilePriority::Normal
                    },
                })
                .collect();
            row
        };

        // 1. Selective-priority source rows (DoNotDownload and High) MUST fail closed before pausing or writing.
        for bad_prio in [
            TransferFilePriority::DoNotDownload,
            TransferFilePriority::High,
        ] {
            let db = Database::open_in_memory()?;
            let source = Arc::new(MockHandoffBackend::new(
                TransferBackendKind::Qbittorrent,
                "origin",
                true,
                vec![build_multi_row(bad_prio)],
                Some(raw.clone()),
            ));
            let target = Arc::new(MockHandoffBackend::new(
                TransferBackendKind::Qbittorrent,
                "destination",
                true,
                vec![],
                None,
            ));
            let router = TransferRouter::new(Default::default());
            router.register_backend(source.clone()).await;
            router.register_backend(target.clone()).await;
            for dry_run in [true, false] {
                let rep = router
                    .migrate_transfers_durable(&db, &migration_req(&hash, dry_run))
                    .await?;
                assert_eq!((rep.failed, rep.migrated, rep.planned), (1, 0, 0));
                assert!(
                    rep.items[0]
                        .detail
                        .contains("renamed, unselected or unsupported file manifest"),
                    "{:?}",
                    rep.items[0].detail
                );
                assert!(!rep.items[0].detail.contains(leak_secret));
            }
            assert_eq!(source.pauses.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(target.adds.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(db.get_kv(&format!("bt.handoff.v1.{hash}")).await?.is_none());
        }

        // 2. Valid all-Normal multi-file + 2-tier announce-list across two genuine SQLite reopenings.
        let source = Arc::new(MockHandoffBackend::new(
            TransferBackendKind::Qbittorrent,
            "origin",
            true,
            vec![build_multi_row(TransferFilePriority::Normal)],
            Some(raw),
        ));
        let target = Arc::new(MockHandoffBackend::new(
            TransferBackendKind::Qbittorrent,
            "destination",
            true,
            vec![],
            None,
        ));
        let router = TransferRouter::new(Default::default());
        router.register_backend(source.clone()).await;
        router.register_backend(target.clone()).await;

        let req = migration_req(&hash, false);
        let key = format!("bt.handoff.v1.{hash}");

        // Preview proves file count & tracker tier count without side effects.
        let db = Database::open(&db_path)?;
        let preview = router
            .migrate_transfers_durable(&db, &migration_req(&hash, true))
            .await?;
        assert_eq!((preview.planned, preview.failed), (1, 0));
        assert!(
            preview.items[0].detail.contains("2 tracker tiers"),
            "{}",
            preview.items[0].detail
        );
        assert!(!preview.items[0].detail.contains(leak_secret));

        // Open #1: pauses source, adds destination once with exact multi-tier metainfo, sends 1 recheck,
        // observes checking (`checking_seen`), then times out pending client completion.
        let pass1 = router.migrate_transfers_durable(&db, &req).await?;
        assert_eq!((pass1.failed, pass1.migrated), (1, 0));
        assert_eq!(
            pass1.items[0].detail,
            "stopped recheck incomplete, receipt retained for reconciliation"
        );
        let receipt_1 = db.get_kv(&key).await?.unwrap();
        assert_eq!(receipt_1["stage"], "checking_seen");
        assert!(!receipt_1.to_string().contains(leak_secret));
        assert_eq!(source.pauses.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(source.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(target.adds.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(target.rechecks.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(target.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);

        let sent_torrents = target.added_torrents.lock().unwrap().clone();
        assert_eq!(sent_torrents.len(), 1);
        let sent_meta = TorrentMetainfo::from_bytes(&sent_torrents[0])?;
        assert_eq!(sent_meta.announce_tiers(), meta.announce_tiers());
        assert_eq!(
            sent_meta.resolved_file_paths(&root),
            meta.resolved_file_paths(&root)
        );
        drop(db);

        // Simulate destination finishing verification as Paused (`stoppedUP`), keeping source Paused.
        {
            let mut rows = target.rows.lock().unwrap();
            rows[0].state = TransferState::Paused;
            rows[0].client_state = Some("stoppedUP".into());
        }
        {
            let mut s_rows = source.rows.lock().unwrap();
            s_rows[0].state = TransferState::Paused;
        }
        target
            .complete_checking_after_poll
            .store(true, std::sync::atomic::Ordering::SeqCst);

        // Open #2 (Reopen #1): reconciles to `verified` with 0 duplicate add/recheck and 0 resume.
        {
            let db = Database::open(&db_path)?;
            let pass2 = router.migrate_transfers_durable(&db, &req).await?;
            assert_eq!((pass2.migrated, pass2.failed), (1, 0), "{pass2:?}");
            assert_eq!(db.get_kv(&key).await?.unwrap()["stage"], "verified");
            assert_eq!(source.pauses.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(source.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(target.adds.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(target.rechecks.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(target.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);
            drop(db);
        }

        // Open #3 (Reopen #2): idempotent verified replay, then selective-priority drift on target fails closed.
        {
            let db = Database::open(&db_path)?;
            let pass3 = router.migrate_transfers_durable(&db, &req).await?;
            assert_eq!((pass3.migrated, pass3.failed), (1, 0), "{pass3:?}");
            assert_eq!(target.adds.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(target.rechecks.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(target.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);

            {
                let mut rows = target.rows.lock().unwrap();
                rows[0].files[1].priority = TransferFilePriority::High;
            }
            let drifted = router.migrate_transfers_durable(&db, &req).await?;
            assert_eq!((drifted.migrated, drifted.failed), (0, 1));
            assert_eq!(source.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(target.resumes.load(std::sync::atomic::Ordering::SeqCst), 0);
        }
        Ok(())
    }

    struct LiveQbitMock {
        app_version: std::sync::Mutex<String>,
        save_root: PathBuf,
        torrents: std::sync::Mutex<std::collections::HashMap<String, serde_json::Value>>,
        export_raw: Option<Vec<u8>>,
        adds: std::sync::atomic::AtomicUsize,
        rechecks: std::sync::atomic::AtomicUsize,
        resumes: std::sync::atomic::AtomicUsize,
    }

    async fn spawn_live_qbit_mock(
        app_version: &str,
        save_root: PathBuf,
        initial: Option<(String, serde_json::Value)>,
        export_raw: Option<Vec<u8>>,
        file_name: &str,
        payload_len: u64,
    ) -> (String, Arc<LiveQbitMock>, tokio::task::JoinHandle<()>) {
        use axum::{
            body::Bytes,
            extract::Query,
            http::{HeaderMap, StatusCode},
            routing::{get, post},
            Router,
        };
        use std::sync::atomic::Ordering;

        let mut map = std::collections::HashMap::new();
        if let Some((h, v)) = initial {
            map.insert(h, v);
        }
        let state = Arc::new(LiveQbitMock {
            app_version: std::sync::Mutex::new(app_version.to_string()),
            save_root,
            torrents: std::sync::Mutex::new(map),
            export_raw,
            adds: std::sync::atomic::AtomicUsize::new(0),
            rechecks: std::sync::atomic::AtomicUsize::new(0),
            resumes: std::sync::atomic::AtomicUsize::new(0),
        });
        let fname = file_name.to_string();

        let st_ver = Arc::clone(&state);
        let st_info = Arc::clone(&state);
        let st_files = Arc::clone(&state);
        let st_props = Arc::clone(&state);
        let st_exp = Arc::clone(&state);
        let st_stop = Arc::clone(&state);
        let st_add = Arc::clone(&state);
        let st_recheck = Arc::clone(&state);
        let st_start = Arc::clone(&state);
        let fname_files = fname.clone();

        let app = Router::new()
            .route(
                "/api/v2/auth/login",
                post(|| async {
                    (
                        StatusCode::OK,
                        [("set-cookie", "SID=w10live; HttpOnly; Path=/")],
                        "Ok.",
                    )
                }),
            )
            .route(
                "/api/v2/app/version",
                get(move || {
                    let s = Arc::clone(&st_ver);
                    async move { s.app_version.lock().unwrap().clone() }
                }),
            )
            .route("/api/v2/app/webapiVersion", get(|| async { "2.11.4" }))
            .route(
                "/api/v2/app/buildInfo",
                get(|| async { r#"{"libtorrent":"2.0.10"}"# }),
            )
            .route("/api/v2/app/preferences", get(|| async { "{}" }))
            .route(
                "/api/v2/torrents/info",
                get(move |Query(q): Query<std::collections::HashMap<String, String>>| {
                    let s = Arc::clone(&st_info);
                    async move {
                        let wanted = q.get("hashes").map(|v| v.to_ascii_lowercase());
                        let mut guard = s.torrents.lock().unwrap();
                        let rows: Vec<serde_json::Value> = guard
                            .iter()
                            .filter(|(k, _)| wanted.as_deref().is_none_or(|w| w == k.as_str()))
                            .map(|(_, v)| v.clone())
                            .collect();
                        for v in guard.values_mut() {
                            if v.get("state").and_then(|x| x.as_str()) == Some("checkingUP") {
                                v["state"] = serde_json::json!("stoppedUP");
                            }
                        }
                        (StatusCode::OK, serde_json::json!(rows).to_string())
                    }
                }),
            )
            .route(
                "/api/v2/torrents/files",
                get(move |Query(q): Query<std::collections::HashMap<String, String>>| {
                    let s = Arc::clone(&st_files);
                    let f = fname_files.clone();
                    async move {
                        let has_row = q.get("hash").is_some_and(|h| {
                            s.torrents
                                .lock()
                                .unwrap()
                                .contains_key(&h.to_ascii_lowercase())
                        });
                        let body = if has_row {
                            serde_json::json!([{
                                "index": 0,
                                "name": f,
                                "size": payload_len,
                                "progress": 1.0,
                                "priority": 1
                            }])
                        } else {
                            serde_json::json!([])
                        };
                        (StatusCode::OK, body.to_string())
                    }
                }),
            )
            .route(
                "/api/v2/torrents/properties",
                get(move |Query(q): Query<std::collections::HashMap<String, String>>| {
                    let s = Arc::clone(&st_props);
                    async move {
                        let h = q.get("hash").map(|v| v.to_ascii_lowercase()).unwrap_or_default();
                        let guard = s.torrents.lock().unwrap();
                        let val = guard.get(&h).cloned().unwrap_or_else(|| serde_json::json!({}));
                        (
                            StatusCode::OK,
                            serde_json::json!({
                                "save_path": val.get("save_path").cloned().unwrap_or_else(|| serde_json::json!(s.save_root.to_string_lossy())),
                                "addition_date": val.get("added_on").cloned().unwrap_or_else(|| serde_json::json!(1_700_000_000)),
                                "total_size": payload_len,
                                "is_private": false,
                            })
                            .to_string(),
                        )
                    }
                }),
            )
            .route("/api/v2/torrents/trackers", get(|| async { "[]" }))
            .route("/api/v2/torrents/webseeds", get(|| async { "[]" }))
            .route(
                "/api/v2/sync/torrentPeers",
                get(|| async { r#"{"peers":{},"rid":1,"full_update":true}"# }),
            )
            .route(
                "/api/v2/torrents/export",
                get(move || {
                    let s = Arc::clone(&st_exp);
                    async move {
                        (
                            StatusCode::OK,
                            s.export_raw.clone().unwrap_or_default(),
                        )
                    }
                }),
            )
            .route(
                "/api/v2/torrents/stop",
                post(move |body: Bytes| {
                    let s = Arc::clone(&st_stop);
                    async move {
                        let raw = String::from_utf8_lossy(&body);
                        let h = raw
                            .strip_prefix("hashes=")
                            .unwrap_or("")
                            .trim()
                            .to_ascii_lowercase();
                        if let Some(row) = s.torrents.lock().unwrap().get_mut(&h) {
                            row["state"] = serde_json::json!("stoppedUP");
                        }
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/api/v2/torrents/add",
                post(move |headers: HeaderMap, body: Bytes| {
                    let s = Arc::clone(&st_add);
                    async move {
                        s.adds.fetch_add(1, Ordering::SeqCst);
                        let boundary = headers
                            .get("content-type")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|ct| ct.split("boundary=").nth(1))
                            .unwrap_or("")
                            .trim();
                        let delim = format!("--{boundary}").into_bytes();
                        let mut tags = String::new();
                        let mut hash = String::new();
                        let mut name = String::new();
                        let mut pos = 0usize;
                        while let Some(rel) = body[pos..].windows(delim.len()).position(|w| w == delim)
                        {
                            let after = pos + rel + delim.len();
                            if after + 2 <= body.len() && &body[after..after + 2] == b"--" {
                                break;
                            }
                            let after = if after + 2 <= body.len()
                                && &body[after..after + 2] == b"\r\n"
                            {
                                after + 2
                            } else {
                                after
                            };
                            let Some(next_rel) =
                                body[after..].windows(delim.len()).position(|w| w == delim)
                            else {
                                break;
                            };
                            let mut part = &body[after..after + next_rel];
                            if part.ends_with(b"\r\n") {
                                part = &part[..part.len() - 2];
                            }
                            if let Some(hdr_end) = part.windows(4).position(|w| w == b"\r\n\r\n") {
                                let hdr = String::from_utf8_lossy(&part[..hdr_end]);
                                let val = &part[hdr_end + 4..];
                                if hdr.contains("name=\"torrents\"") {
                                    if let Ok(m) = TorrentMetainfo::from_bytes(val) {
                                        hash = m.info_hash_v1_hex;
                                        name = m.name;
                                    }
                                } else if hdr.contains("name=\"tags\"") {
                                    tags = String::from_utf8_lossy(val).trim().to_string();
                                }
                            }
                            pos = after + next_rel;
                        }
                        if !hash.is_empty() {
                            let sp = s.save_root.to_string_lossy().into_owned();
                            let cp = s.save_root.join(&name).to_string_lossy().into_owned();
                            s.torrents.lock().unwrap().insert(
                                hash.clone(),
                                serde_json::json!({
                                    "hash": hash,
                                    "name": name,
                                    "save_path": sp,
                                    "content_path": cp,
                                    "state": "stoppedDL",
                                    "progress": 1.0,
                                    "size": payload_len,
                                    "total_size": payload_len,
                                    "amount_left": 0,
                                    "added_on": 1_700_000_123,
                                    "completion_on": 1_700_000_200,
                                    "tags": tags,
                                    "category": "",
                                    "tracker": "",
                                    "is_private": false,
                                }),
                            );
                        }
                        (StatusCode::OK, "Ok.")
                    }
                }),
            )
            .route(
                "/api/v2/torrents/recheck",
                post(move |body: Bytes| {
                    let s = Arc::clone(&st_recheck);
                    async move {
                        s.rechecks.fetch_add(1, Ordering::SeqCst);
                        let raw = String::from_utf8_lossy(&body);
                        let h = raw
                            .strip_prefix("hashes=")
                            .unwrap_or("")
                            .trim()
                            .to_ascii_lowercase();
                        if let Some(row) = s.torrents.lock().unwrap().get_mut(&h) {
                            row["state"] = serde_json::json!("checkingUP");
                        }
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/api/v2/torrents/start",
                post(move || {
                    let s = Arc::clone(&st_start);
                    async move {
                        s.resumes.fetch_add(1, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            );

        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (url, state, handle)
    }

    #[tokio::test]
    async fn handoff_qbit_pair_cold_restart_preserves_fingerprint_and_holds_version_drift(
    ) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let payload = b"qbit-pair-cold-restart-route-caps-tag-proof";
        let file_name = "ColdRestart.mkv";
        std::fs::write(root.join(file_name), payload)?;
        let (hash, raw) = build_v1_torrent(file_name, payload, false, None);
        let len = payload.len() as u64;

        let initial_origin = serde_json::json!({
            "hash": hash,
            "name": file_name,
            "save_path": root.to_string_lossy(),
            "content_path": root.join(file_name).to_string_lossy(),
            "state": "uploading",
            "progress": 1.0,
            "size": len,
            "total_size": len,
            "amount_left": 0,
            "added_on": 1_700_000_000,
            "completion_on": 1_700_000_050,
            "tags": "",
            "category": "",
            "tracker": "",
            "is_private": false,
        });

        let (origin_url, origin_srv, h_orig) = spawn_live_qbit_mock(
            "v5.0.4",
            root.clone(),
            Some((hash.clone(), initial_origin)),
            Some(raw.clone()),
            file_name,
            len,
        )
        .await;
        let (dest_url, dest_srv, h_dest) =
            spawn_live_qbit_mock("v5.0.4", root.clone(), None, None, file_name, len).await;

        let make_backends = |origin_u: String, dest_u: String| -> Result<_> {
            let o = Arc::new(crate::QbittorrentBackend::new(QbittorrentConfig {
                id: Some("origin".into()),
                url: origin_u,
                read_only: false,
                ..Default::default()
            })?);
            let d = Arc::new(crate::QbittorrentBackend::new(QbittorrentConfig {
                id: Some("destination".into()),
                url: dest_u,
                read_only: false,
                ..Default::default()
            })?);
            Ok((o, d))
        };

        let db_path = root.join("qbit_pair_cold.sqlite");
        let key = format!("bt.handoff.v1.{hash}");

        // (a) Boot #1: run dry-run preview (warming destination's `route_caps_tag`), pause origin,
        //     and persist the `reserved` receipt from Boot #1's warmed `current_route`.
        {
            let db = Database::open(&db_path)?;
            let router1 = TransferRouter::new(Default::default());
            let (origin1, dest1) = make_backends(origin_url.clone(), dest_url.clone())?;
            router1.register_qbit_backend(origin1.clone()).await;
            router1.register_qbit_backend(dest1.clone()).await;

            let preview = router1
                .migrate_transfers_durable(&db, &migration_req(&hash, true))
                .await?;
            assert_eq!((preview.planned, preview.failed), (1, 0), "{preview:?}");

            let o_route = current_route(&router1, origin1.as_ref(), None).await?;
            let d_route = current_route(&router1, dest1.as_ref(), None).await?;
            let meta = Arc::new(TorrentMetainfo::from_bytes(&raw)?);
            let proof = verify_bytes(meta, root.clone()).await?;
            let (ver, exp) = export_digest(TransferBackendKind::Qbittorrent, &raw, None)?;
            let row = origin1.get_transfer(&hash).await?.unwrap();
            let fp = format!(
                "{ver}{}",
                hex::encode(Sha256::digest(
                    serde_json::to_vec(&(
                        (o_route.0, d_route.0),
                        origin1.kind(),
                        origin1.instance_id(),
                        dest1.kind(),
                        dest1.instance_id(),
                        &row.id,
                        row.added_at,
                        &row.save_path,
                        &root,
                        &row.category,
                        &row.tags,
                        row.ratio_limit,
                        row.seeding_time_limit_mins,
                        row.inactive_seeding_time_limit_mins,
                        exp,
                        &proof,
                    ))
                    .unwrap()
                ))
            );
            origin1
                .control_transfer(&hash, TransferAction::Pause, DeletePolicy::TorrentOnly)
                .await?;
            let reserved = Receipt {
                fingerprint: fp,
                marker: format!("monarr-handoff-{:032x}", 0x1234_u128),
                remote_id: None,
                target_added_at: None,
                originally_active: true,
                stage: "reserved".into(),
                uploaded_bytes: row.uploaded_bytes,
                seed_time_secs: row.seed_time_secs,
                ratio: row.ratio,
            };
            reserved.record(&db, &key, None).await?;
            drop(db);
        }

        // (b) Boot #2 (drift case first, while still at `reserved` and dest has 0 adds):
        //     genuine daemon version upgrade/drift (v5.0.4 -> v5.0.5) MUST be caught and fenced!
        {
            *dest_srv.app_version.lock().unwrap() = "v5.0.5".to_string();
            let db = Database::open(&db_path)?;
            let router_drift = TransferRouter::new(Default::default());
            let (origin_drift, dest_drift) = make_backends(origin_url.clone(), dest_url.clone())?;
            router_drift.register_qbit_backend(origin_drift).await;
            router_drift.register_qbit_backend(dest_drift).await;

            let fenced = router_drift
                .migrate_transfers_durable(&db, &migration_req(&hash, false))
                .await?;
            assert_eq!((fenced.failed, fenced.migrated), (1, 0), "{fenced:?}");
            assert!(
                fenced.items[0].detail.contains("existing handoff fenced"),
                "{:?}",
                fenced.items[0].detail
            );
            assert_eq!(dest_srv.adds.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(
                dest_srv.rechecks.load(std::sync::atomic::Ordering::SeqCst),
                0
            );
            assert_eq!(
                dest_srv.resumes.load(std::sync::atomic::Ordering::SeqCst),
                0
            );
            assert_eq!(db.get_kv(&key).await?.unwrap()["stage"], "reserved");
            drop(db);
        }

        // (c) Boot #3 (cold restart with original unchanged capability version v5.0.4, NO prior preview):
        //     fresh backends start with cold capability caches, probe consistently via `prepare_handoff_route`,
        //     match Boot #1's route fingerprint, and complete verification stopped (`adds=1, checks=1, resumes=0`).
        {
            *dest_srv.app_version.lock().unwrap() = "v5.0.4".to_string();
            let db = Database::open(&db_path)?;
            let router2 = TransferRouter::new(Default::default());
            let (origin2, dest2) = make_backends(origin_url, dest_url)?;
            router2.register_qbit_backend(origin2).await;
            router2.register_qbit_backend(dest2).await;

            let recovered = router2
                .migrate_transfers_durable(&db, &migration_req(&hash, false))
                .await?;
            assert_eq!(
                (recovered.migrated, recovered.failed),
                (1, 0),
                "{recovered:?}"
            );
            assert_eq!(db.get_kv(&key).await?.unwrap()["stage"], "verified");
            assert_eq!(dest_srv.adds.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(
                dest_srv.rechecks.load(std::sync::atomic::Ordering::SeqCst),
                1
            );
            assert_eq!(
                dest_srv.resumes.load(std::sync::atomic::Ordering::SeqCst),
                0
            );
            assert_eq!(
                origin_srv.resumes.load(std::sync::atomic::Ordering::SeqCst),
                0
            );
        }

        h_orig.abort();
        h_dest.abort();
        Ok(())
    }
}
