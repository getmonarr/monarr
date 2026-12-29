//! IPTV VOD & Series explorer, lazy Xtream episode lookup, and sequential background download queue.

use crate::dvr::{
    allowed_livetv_media_roots, move_file_into_place_under_roots, register_livetv_output,
    remove_registered_output, sanitize_media_component,
};
use crate::ingest::xtream::{fetch_xc_series_info_json, parse_json_i64, parse_json_string_id};
use crate::ingest::{load_source_secret, sanitize_container_ext};
use crate::proxy::ingest_pipe::add_source_headers;
use crate::proxy::web_player::resolve_vod_media;
use crate::proxy::ClientConnectMeta;
use crate::{opt_nonempty_str, LiveTvEngine};
use chrono::Utc;
use monarr_core::{MediaKind, MonarrError, MonarrEvent, Result};
use monarr_db::livetv::LiveTvVodDownloadRow;
use monarr_db::MediaFileEntry;
use monarr_kernel::{send_with_ssrf_redirects_with_policy, IpScopePolicy, MAX_SSRF_REDIRECT_HOPS};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

static ACTIVE_VOD_DOWNLOADS: LazyLock<Mutex<HashMap<String, (String, CancellationToken)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// One daemon owns the queue. A fixed set of locks keeps simultaneous saves
// of the same movie or episode together without storing a lock per title.
static VOD_QUEUE_LOCKS: [tokio::sync::Mutex<()>; 64] =
    [const { tokio::sync::Mutex::const_new(()) }; 64];

fn vod_queue_lock(mapping_id: &str, external_id: &str) -> &'static tokio::sync::Mutex<()> {
    let mut key = DefaultHasher::new();
    (mapping_id, external_id).hash(&mut key);
    &VOD_QUEUE_LOCKS[key.finish() as usize % VOD_QUEUE_LOCKS.len()]
}

async fn require_missing_vod_output(path: &Path) -> Result<()> {
    match tokio::fs::symlink_metadata(path).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => Err(MonarrError::Policy(
            "This entry is needed for recovery. Check the saved file before removing it.".into(),
        )),
    }
}

struct ActiveVodDownloadGuard(String);

impl Drop for ActiveVodDownloadGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = ACTIVE_VOD_DOWNLOADS.lock() {
            g.remove(&self.0);
        }
    }
}

fn staging_vod_dir(engine: &LiveTvEngine) -> PathBuf {
    engine.staging_dir().join("vod")
}

fn unique_dest_file(dir: &Path, stem: &str, ext: &str, dl_id: &str) -> PathBuf {
    let safe_ext = sanitize_container_ext(Some(ext), "mp4");
    let candidate = dir.join(format!("{stem}.{safe_ext}"));
    if !candidate.exists() {
        return candidate;
    }
    let short_id = &dl_id[..dl_id.len().min(6)];
    dir.join(format!("{stem} [{short_id}].{safe_ext}"))
}

fn matches_vod_file_identity(meta: &std::fs::Metadata, file: &MediaFileEntry) -> bool {
    if !meta.is_file() || meta.len() == 0 || meta.len() != file.size_bytes {
        return false;
    }
    #[cfg(unix)]
    {
        meta.dev() == file.dev && meta.ino() == file.ino
    }
    #[cfg(not(unix))]
    {
        true
    }
}

async fn verify_vod_registration_intact(
    engine: &LiveTvEngine,
    dl: &LiveTvVodDownloadRow,
) -> Result<bool> {
    if dl.status != "completed" {
        return Ok(false);
    }
    let Some(ref out_str) = dl.output_path else {
        return Ok(false);
    };
    let final_path = Path::new(out_str);
    let owner = format!("livetv:{}", dl.id);
    let Some(item) = engine.db().get_catalog_item(&owner).await? else {
        return Ok(false);
    };
    if item.metadata_json["source_app"] != "livetv"
        || item.metadata_json["job_id"] != dl.id
        || item.root_path != final_path
        || engine.db().catalog_item_has_identity_hold(&owner).await?
    {
        return Ok(false);
    }
    let files = engine.db().list_media_files(Some(owner)).await?;
    let [file] = files.as_slice() else {
        return Ok(false);
    };
    if file.path != final_path {
        return Ok(false);
    }
    let meta = match tokio::fs::symlink_metadata(final_path).await {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    Ok(matches_vod_file_identity(&meta, file))
}

/// The dashboard expects season keys, string IDs and numeric episode numbers.
/// Xtream providers also return flat lists and arrays indexed by season.
pub(crate) fn normalize_episodes(raw: Option<&Value>) -> BTreeMap<i64, Vec<Value>> {
    let mut seasons = BTreeMap::<i64, Vec<Value>>::new();
    let mut add = |ep: &Value, fallback: i64| {
        let Some(id) = parse_json_string_id(ep.get("id")) else {
            return;
        };
        let season = parse_json_i64(ep.get("season"))
            .or_else(|| parse_json_i64(ep.get("season_number")))
            .unwrap_or(fallback);
        let mut row = ep.clone();
        row["id"] = Value::String(id);
        row["season"] = Value::from(season);
        if let Some(num) = parse_json_i64(ep.get("episode_num"))
            .or_else(|| parse_json_i64(ep.get("episode_number")))
        {
            row["episode_num"] = Value::from(num);
        }
        seasons.entry(season).or_default().push(row);
    };
    match raw {
        Some(Value::Object(map)) => {
            for (key, rows) in map {
                if let Some(rows) = rows.as_array() {
                    for row in rows {
                        add(row, key.parse().unwrap_or(1));
                    }
                }
            }
        }
        Some(Value::Array(rows)) => {
            for (index, row) in rows.iter().enumerate() {
                if let Some(nested) = row.as_array() {
                    for ep in nested {
                        add(ep, index as i64);
                    }
                } else {
                    add(row, 1);
                }
            }
        }
        _ => {}
    }
    seasons
}

impl LiveTvEngine {
    pub async fn livetv_vod_categories(&self, query: Value) -> Result<Value> {
        let source_id = opt_nonempty_str(query.get("source_id"));
        let vod_kind = opt_nonempty_str(query.get("vod_kind"));
        let include_adult = query
            .get("include_adult")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let items = self
            .db
            .list_livetv_vod_categories_filtered(
                source_id.as_deref(),
                vod_kind.as_deref(),
                include_adult,
            )
            .await?;
        Ok(json!({ "items": items }))
    }

    /// Lazy-fetch Xtream `get_series_info` seasons + episodes for a cataloged series mapping.
    pub async fn livetv_vod_series_info(&self, vod_id: &str) -> Result<Value> {
        let mapping = self
            .db
            .get_livetv_vod_mapping(vod_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("VOD item '{vod_id}' not found")))?;
        if !mapping.vod_kind.eq_ignore_ascii_case("series") {
            return Err(MonarrError::Parse(format!(
                "VOD item '{}' is '{}', not 'series'",
                vod_id, mapping.vod_kind
            )));
        }
        let source = self
            .db
            .get_livetv_source(&mapping.source_id)
            .await?
            .ok_or_else(|| MonarrError::Config("VOD source missing".into()))?;
        if !source.kind.eq_ignore_ascii_case("xtream") {
            return Err(MonarrError::Config(
                "series episode listing is only supported for Xtream Codes sources".into(),
            ));
        }
        let vk = source
            .vault_secret_key
            .as_deref()
            .ok_or_else(|| MonarrError::Config("source credentials missing".into()))?;
        let creds = load_source_secret(&self.db, &self.vault, vk)
            .await?
            .ok_or_else(|| MonarrError::Config("source vault payload missing".into()))?;

        let raw =
            fetch_xc_series_info_json(&self.http, &source, &creds, &mapping.external_id).await?;
        let info = raw.get("info").cloned().unwrap_or_else(|| json!({}));
        let seasons = raw.get("seasons").cloned().unwrap_or_else(|| json!([]));
        let episodes = normalize_episodes(raw.get("episodes"));
        let poster_url = crate::protocols::m3u_out::extract_vod_poster_url(&mapping.metadata_json)
            .map(|_| self.logos.signed_logo_path(&format!("vod_{}", mapping.id)));
        let downloads = self
            .db
            .list_livetv_vod_downloads_for_mappings(std::slice::from_ref(&mapping.id))
            .await?;

        Ok(json!({
            "vod": mapping,
            "info": info,
            "seasons": seasons,
            "episodes": episodes,
            "poster_url": poster_url,
            "downloads": downloads,
        }))
    }

    pub async fn livetv_vod_queue_download(&self, req: Value) -> Result<Value> {
        let vod_id = opt_nonempty_str(req.get("vod_id"))
            .or_else(|| opt_nonempty_str(req.get("mapping_id")))
            .ok_or_else(|| MonarrError::Parse("missing vod_id".into()))?;
        let episode_id = parse_json_string_id(req.get("episode_id"));
        let resolved = resolve_vod_media(self, &vod_id, episode_id.as_deref()).await?;

        let external_id = episode_id
            .filter(|_| resolved.mapping.vod_kind.eq_ignore_ascii_case("series"))
            .unwrap_or_else(|| resolved.mapping.external_id.clone());
        let title = opt_nonempty_str(req.get("title")).unwrap_or(resolved.title);
        let season_num = req.get("season_num").and_then(Value::as_i64);
        let episode_num = req.get("episode_num").and_then(Value::as_i64);

        let queue_lock = vod_queue_lock(&resolved.mapping.id, &external_id)
            .lock()
            .await;
        let existing = self
            .db
            .list_livetv_vod_downloads_for_item(&resolved.mapping.id, &external_id)
            .await?;
        let mut retry_failed_row: Option<LiveTvVodDownloadRow> = None;
        for dup in existing {
            if matches!(dup.status.as_str(), "queued" | "downloading" | "importing")
                || (dup.status == "completed" && verify_vod_registration_intact(self, &dup).await?)
            {
                return serde_json::to_value(dup).map_err(|e| MonarrError::Internal(e.to_string()));
            }
            if dup.status == "failed" && retry_failed_row.is_none() {
                retry_failed_row = Some(dup);
            }
        }

        let job_id = if let Some(ref failed) = retry_failed_row {
            let active = ACTIVE_VOD_DOWNLOADS
                .lock()
                .map_err(|_| MonarrError::Internal("active VOD lock poisoned".into()))?
                .contains_key(&failed.id);
            if active {
                return serde_json::to_value(failed)
                    .map_err(|e| MonarrError::Internal(e.to_string()));
            }
            if failed.output_path.is_some() {
                return self.livetv_vod_recover_download(&failed.id).await;
            }
            // A failed publication can leave the entire movie in staging.
            // Retry is never permission to discard or publish unknown bytes.
            let part = staging_vod_dir(self).join(format!("{}.part", failed.id));
            match tokio::fs::symlink_metadata(&part).await {
                Ok(meta) if meta.is_file()
                    && failed.bytes_downloaded > 0
                    && failed.total_bytes.map_or_else(
                        || failed.error_msg.as_deref().is_some_and(|msg| msg.starts_with("VOD publication failed,")),
                        |total| total == failed.bytes_downloaded,
                    )
                    && u64::try_from(failed.bytes_downloaded) == Ok(meta.len()) =>
                {
                    return self.livetv_vod_recover_download(&failed.id).await;
                }
                Ok(_) => return Err(MonarrError::Policy(
                    "The saved download could not be verified. Check the staged file before trying again.".into(),
                )),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            failed.id.clone()
        } else {
            format!("vdl-{}", &Uuid::new_v4().simple().to_string()[..12])
        };

        let now = Utc::now().to_rfc3339();
        let row = LiveTvVodDownloadRow {
            id: job_id,
            mapping_id: resolved.mapping.id.clone(),
            source_id: resolved.source_id.clone(),
            vod_kind: resolved.mapping.vod_kind.clone(),
            external_id,
            title,
            season_num,
            episode_num,
            container_ext: Some(resolved.container_ext),
            status: "queued".into(),
            bytes_downloaded: 0,
            total_bytes: None,
            output_path: None,
            error_msg: None,
            created_at: now.clone(),
            updated_at: now,
        };
        if let Some(failed) = retry_failed_row {
            // Keep the original row if another action changed it or the
            // retry fails. A delete followed by an insert can lose it.
            let retry = row.clone();
            self.db
                .with_conn(move |conn| {
                    let updated = conn
                        .execute(
                            "UPDATE livetv_vod_downloads
                     SET status='queued', bytes_downloaded=0, total_bytes=NULL, error_msg=NULL,
                         title=?2, season_num=?3, episode_num=?4, container_ext=?5,
                         created_at=?6, updated_at=?6
                     WHERE id=?1 AND status='failed' AND output_path IS NULL
                       AND updated_at=?7 AND source_id=?8",
                            monarr_db::rusqlite::params![
                                retry.id,
                                retry.title,
                                retry.season_num,
                                retry.episode_num,
                                retry.container_ext,
                                retry.created_at,
                                failed.updated_at,
                                retry.source_id,
                            ],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if updated != 1 {
                        return Err(MonarrError::Policy(
                            "This download changed. Refresh the list before trying again.".into(),
                        ));
                    }
                    Ok(())
                })
                .await?;
        } else {
            self.db.insert_livetv_vod_download(&row).await?;
        }
        drop(queue_lock);

        let dummy = CancellationToken::new();
        self.run_vod_download_tick(&dummy).await;

        let refreshed = self
            .db
            .get_livetv_vod_download(&row.id)
            .await?
            .unwrap_or(row);
        serde_json::to_value(refreshed).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub async fn livetv_vod_list_downloads(&self, query: Value) -> Result<Value> {
        let status = opt_nonempty_str(query.get("status"));
        let items = self.db.list_livetv_vod_downloads(status.as_deref()).await?;
        Ok(json!({ "items": items }))
    }

    pub async fn livetv_vod_cancel_download(&self, id: &str) -> Result<Value> {
        let before = self
            .db
            .get_livetv_vod_download(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("VOD download '{id}' not found")))?;
        let _queue_lock = vod_queue_lock(&before.mapping_id, &before.external_id)
            .lock()
            .await;
        let dl = self
            .db
            .get_livetv_vod_download(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("VOD download '{id}' not found")))?;

        if !matches!(dl.status.as_str(), "queued" | "downloading")
            || dl.mapping_id != before.mapping_id
            || dl.external_id != before.external_id
        {
            return Ok(json!({ "cancelled": false, "id": id, "status": dl.status }));
        }
        let tok_opt = ACTIVE_VOD_DOWNLOADS
            .lock()
            .map_err(|_| MonarrError::Internal("active VOD lock poisoned".into()))?
            .get(id)
            .map(|(_, t)| t.clone());
        if let Some(tok) = tok_opt {
            tok.cancel();
            return Ok(json!({ "cancelled": true, "id": id, "was_active": true }));
        }
        // A worker might have finished after the read and before the active
        // registry check. Never overwrite its terminal result.
        let id = id.to_owned();
        let cancelled = self
            .db
            .with_conn(move |conn| {
                let count = conn.execute(
                "UPDATE livetv_vod_downloads SET status='cancelled', error_msg=NULL, updated_at=?2
                 WHERE id=?1 AND status IN ('queued', 'downloading') AND updated_at=?3",
                monarr_db::rusqlite::params![dl.id, Utc::now().to_rfc3339(), dl.updated_at],
            ).map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(count == 1)
            })
            .await?;
        Ok(json!({ "cancelled": cancelled, "id": id, "was_active": false }))
    }

    pub async fn livetv_vod_delete_download(&self, id: &str, delete_file: bool) -> Result<Value> {
        self.livetv_vod_delete_download_with_options(id, delete_file, false)
            .await
    }

    pub async fn livetv_vod_delete_download_with_options(
        &self,
        id: &str,
        delete_file: bool,
        discard_partial: bool,
    ) -> Result<Value> {
        let before = self
            .db
            .get_livetv_vod_download(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("VOD download '{id}' not found")))?;
        // A retry can reuse this ID while deletion is waiting for the lock.
        let _queue_lock = vod_queue_lock(&before.mapping_id, &before.external_id)
            .lock()
            .await;
        let dl = self
            .db
            .get_livetv_vod_download(id)
            .await?
            .filter(|current| {
                current.status == before.status
                    && current.updated_at == before.updated_at
                    && current.mapping_id == before.mapping_id
                    && current.external_id == before.external_id
            })
            .ok_or_else(|| {
                MonarrError::Policy(
                    "This download changed. Refresh the list before trying again.".into(),
                )
            })?;

        if ACTIVE_VOD_DOWNLOADS
            .lock()
            .map_err(|_| MonarrError::Internal("active VOD lock poisoned".into()))?
            .contains_key(id)
        {
            return Err(MonarrError::Policy(
                "cancel the download and wait for it to stop before deleting it".into(),
            ));
        }

        // Removing the only record for an unregistered file would orphan it.
        if !delete_file && dl.status != "completed" && dl.output_path.is_some() {
            return Err(MonarrError::Policy(
                "This file still needs recovery. Check the destination drive and retry the download.".into(),
            ));
        }

        // Never unlink a .part derived from an ID unless caller explicitly passes `discard_partial`
        // for a non-completed row and canonical path containment inside staging holds.
        let part_path = staging_vod_dir(self).join(format!("{id}.part"));
        let deleted_file = if delete_file && (dl.output_path.is_some() || dl.status == "completed")
        {
            remove_registered_output(self, id, &dl.status, dl.output_path.as_deref()).await?
        } else if discard_partial && dl.status != "completed" {
            let allowed = match (
                std::fs::canonicalize(staging_vod_dir(self)),
                std::fs::canonicalize(&part_path),
            ) {
                (Ok(cs), Ok(cp)) => cp.starts_with(&cs) && cp.is_file(),
                _ => false,
            };
            if allowed {
                tokio::fs::remove_file(&part_path).await.is_ok()
            } else {
                false
            }
        } else {
            false
        };
        if !deleted_file && dl.status != "completed" {
            require_missing_vod_output(&part_path).await?;
        }
        let deleted = self.db.delete_livetv_vod_download(id).await?;
        Ok(json!({ "deleted": deleted, "deleted_file": deleted_file }))
    }

    /// Reconcile and publish a failed VOD download only when its provider identity and bytes are verified.
    pub async fn livetv_vod_recover_download(&self, id: &str) -> Result<Value> {
        let dl = self
            .db
            .get_livetv_vod_download(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("VOD download '{id}' not found")))?;

        if dl.status == "completed" {
            if verify_vod_registration_intact(self, &dl).await? {
                return serde_json::to_value(&dl).map_err(|e| MonarrError::Internal(e.to_string()));
            }
            return Err(MonarrError::Storage(
                "completed VOD output is missing or mismatched".into(),
            ));
        }
        if dl.status != "failed" {
            return Err(MonarrError::Policy(format!(
                "VOD download '{id}' in status '{}' cannot be recovered",
                dl.status
            )));
        }

        {
            let mut g = ACTIVE_VOD_DOWNLOADS
                .lock()
                .map_err(|_| MonarrError::Internal("active VOD lock poisoned".into()))?;
            if g.contains_key(id) || g.values().any(|(sid, _)| sid == &dl.source_id) {
                return Err(MonarrError::Policy(
                    "VOD download is already active for this source".into(),
                ));
            }
            g.insert(
                id.to_string(),
                (dl.source_id.clone(), CancellationToken::new()),
            );
        }
        let _guard = ActiveVodDownloadGuard(id.to_string());

        let ep_opt = if dl.vod_kind.eq_ignore_ascii_case("series") {
            Some(dl.external_id.as_str())
        } else {
            None
        };
        let resolved = resolve_vod_media(self, &dl.mapping_id, ep_opt).await?;
        if resolved.source_id != dl.source_id || resolved.mapping.id != dl.mapping_id {
            return Err(MonarrError::Policy(
                "VOD provider identity mismatch during recovery".into(),
            ));
        }

        let kind = if dl.vod_kind.eq_ignore_ascii_case("series") {
            MediaKind::Tv
        } else {
            MediaKind::Movie
        };

        let (final_path, bytes) = if let Some(ref out_str) = dl.output_path {
            let existing_path = PathBuf::from(out_str);
            let meta = tokio::fs::symlink_metadata(&existing_path)
                .await
                .map_err(|e| MonarrError::Storage(format!("VOD output unavailable: {e}")))?;
            if !meta.is_file() || meta.len() == 0 {
                return Err(MonarrError::Storage(
                    "VOD output is missing or empty".into(),
                ));
            }
            let len = i64::try_from(meta.len()).unwrap_or(i64::MAX);
            if dl.total_bytes.is_some_and(|expected| expected != len)
                || (dl.bytes_downloaded > 0 && len != dl.bytes_downloaded)
            {
                return Err(MonarrError::Storage(
                    "VOD output byte count mismatch".into(),
                ));
            }
            if let Err(e) =
                register_livetv_output(self, &dl.id, &dl.title, kind, &existing_path).await
            {
                let _ = self
                    .db
                    .update_livetv_vod_download_progress(
                        &dl.id,
                        "failed",
                        len,
                        dl.total_bytes.or(Some(len)),
                        Some(out_str.clone()),
                        Some(e.to_string()),
                    )
                    .await;
                return Err(e);
            }
            (existing_path, len)
        } else {
            let part_path = staging_vod_dir(self).join(format!("{}.part", dl.id));
            let meta = tokio::fs::symlink_metadata(&part_path)
                .await
                .map_err(|e| MonarrError::Storage(format!("staged VOD part unavailable: {e}")))?;
            if !meta.is_file() || meta.len() == 0 {
                return Err(MonarrError::Storage(
                    "staged VOD part file is missing or empty".into(),
                ));
            }
            let len = i64::try_from(meta.len()).unwrap_or(i64::MAX);
            if let Some(expected) = dl.total_bytes {
                if len != expected {
                    return Err(MonarrError::Storage(
                        "staged VOD part file is incomplete or mismatched".into(),
                    ));
                }
            } else if dl.bytes_downloaded <= 0
                || len != dl.bytes_downloaded
                || dl.error_msg.as_deref().is_some_and(|m| {
                    m.contains("interrupted")
                        || m.contains("stream read error")
                        || m.contains("incomplete")
                        || m.contains("preempted")
                })
            {
                return Err(MonarrError::Storage(
                    "cannot verify completeness of interrupted VOD download".into(),
                ));
            }

            let dest = resolve_vod_destination_path(
                self,
                &dl,
                &resolved.mapping.title,
                resolved.mapping.year,
                &resolved.container_ext,
            );
            let roots = allowed_livetv_media_roots(self);
            move_file_into_place_under_roots(&part_path, &dest, &roots).await?;
            let dest_str = dest.to_string_lossy().into_owned();
            if let Err(e) = register_livetv_output(self, &dl.id, &dl.title, kind, &dest).await {
                let _ = self
                    .db
                    .update_livetv_vod_download_progress(
                        &dl.id,
                        "failed",
                        len,
                        dl.total_bytes.or(Some(len)),
                        Some(dest_str),
                        Some(e.to_string()),
                    )
                    .await;
                return Err(e);
            }
            (dest, len)
        };

        let final_str = final_path.to_string_lossy().into_owned();
        self.db
            .update_livetv_vod_download_progress(
                &dl.id,
                "completed",
                bytes,
                dl.total_bytes.or(Some(bytes)),
                Some(final_str.clone()),
                None,
            )
            .await?;
        self.events.publish(MonarrEvent::LiveTvVodDownloaded {
            download_id: dl.id.clone(),
            title: dl.title.clone(),
            vod_kind: dl.vod_kind.clone(),
            output_path: final_str,
            at: Utc::now(),
        });
        let updated = self.db.get_livetv_vod_download(&dl.id).await?.unwrap_or(dl);
        serde_json::to_value(&updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    // A snapshot from a previous tick can outlive a cancel, deletion, retry or completion.
    async fn claim_queued_download(&self, dl: &LiveTvVodDownloadRow) -> Result<bool> {
        let id = dl.id.clone();
        let seen = dl.updated_at.clone();
        self.db
            .with_conn(move |conn| {
                let count = conn
                    .execute(
                        "UPDATE livetv_vod_downloads
                 SET status='downloading', bytes_downloaded=0, error_msg=NULL, updated_at=?2
                 WHERE id=?1 AND status='queued' AND updated_at=?3",
                        monarr_db::rusqlite::params![id, Utc::now().to_rfc3339(), seen],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(count == 1)
            })
            .await
    }

    /// Periodic 5-second worker: runs at most 1 active VOD download per `source_id`.
    pub(crate) async fn run_vod_download_tick(&self, app_cancel: &CancellationToken) {
        let Ok(queued) = self.db.list_queued_livetv_vod_downloads().await else {
            return;
        };
        if queued.is_empty() {
            return;
        }

        let mut started_this_tick: HashSet<String> = HashSet::new();
        for dl in queued {
            if started_this_tick.contains(&dl.source_id) {
                continue;
            }
            let _queue_lock = vod_queue_lock(&dl.mapping_id, &dl.external_id).lock().await;
            let user_cancel = {
                let Ok(mut g) = ACTIVE_VOD_DOWNLOADS.lock() else {
                    continue;
                };
                if g.contains_key(&dl.id) || g.values().any(|(sid, _)| sid == &dl.source_id) {
                    continue;
                }
                let tok = CancellationToken::new();
                g.insert(dl.id.clone(), (dl.source_id.clone(), tok.clone()));
                tok
            };
            // Reserve the source only while a claim or transfer actually owns it.
            let active = ActiveVodDownloadGuard(dl.id.clone());
            match self.claim_queued_download(&dl).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    warn!(download_id = %dl.id, error = %e, "could not claim queued VOD download");
                    continue;
                }
            }
            started_this_tick.insert(dl.source_id.clone());

            let eng = self.clone();
            let app_tok = app_cancel.child_token();
            tokio::spawn(async move {
                let _guard = active;
                execute_vod_download(eng, dl, user_cancel, app_tok).await;
            });
        }
    }
}

async fn execute_vod_download(
    engine: LiveTvEngine,
    row: LiveTvVodDownloadRow,
    user_cancel: CancellationToken,
    app_cancel: CancellationToken,
) {
    let part_path = staging_vod_dir(&engine).join(format!("{}.part", row.id));

    let res = run_vod_download_transfer(&engine, &row, &part_path, &user_cancel, &app_cancel).await;

    match res {
        Ok((final_path, bytes, total_bytes)) => {
            let final_str = final_path.to_string_lossy().into_owned();
            let kind = if row.vod_kind.eq_ignore_ascii_case("series") {
                MediaKind::Tv
            } else {
                MediaKind::Movie
            };
            let registered =
                register_livetv_output(&engine, &row.id, &row.title, kind, &final_path).await;
            if let Err(e) = engine
                .db()
                .update_livetv_vod_download_progress(
                    &row.id,
                    if registered.is_ok() {
                        "completed"
                    } else {
                        "failed"
                    },
                    bytes,
                    total_bytes.or(Some(bytes)),
                    Some(final_str.clone()),
                    registered.as_ref().err().map(ToString::to_string),
                )
                .await
            {
                warn!(download_id = %row.id, error = %e, "could not save VOD result");
                return;
            }
            if let Err(e) = registered {
                warn!(download_id = %row.id, error = %e, "VOD saved but library registration failed");
                return;
            }
            engine.events().publish(MonarrEvent::LiveTvVodDownloaded {
                download_id: row.id.clone(),
                title: row.title.clone(),
                vod_kind: row.vod_kind.clone(),
                output_path: final_str,
                at: Utc::now(),
            });
            info!(
                download_id = %row.id,
                title = %row.title,
                bytes,
                "IPTV VOD download completed"
            );
        }
        Err(VodDownloadOutcome::Cancelled(bytes)) => {
            let _ = tokio::fs::remove_file(&part_path).await;
            let _ = engine
                .db()
                .update_livetv_vod_download_progress(
                    &row.id,
                    "cancelled",
                    bytes,
                    row.total_bytes,
                    None,
                    None,
                )
                .await;
        }
        Err(VodDownloadOutcome::Failed(msg, bytes, total_bytes)) => {
            // Incomplete or aborted transfers unlink `part_path` via `PartFileCleanupGuard`;
            // verified complete downloads whose destination publication failed retain `part_path`
            // for `livetv_vod_recover_download`, and pre-existing files rejected by `create_new`
            // are left untouched.
            warn!(download_id = %row.id, title = %row.title, error = %msg, "IPTV VOD download failed");
            let _ = engine
                .db()
                .update_livetv_vod_download_progress(
                    &row.id,
                    "failed",
                    bytes,
                    total_bytes.or(row.total_bytes),
                    None,
                    Some(msg),
                )
                .await;
        }
    }
}

pub const DEFAULT_MAX_VOD_BYTES: u64 = 32 * 1024 * 1024 * 1024;
pub const MIN_VOD_FREE_DISK_BYTES: u64 = 1024 * 1024 * 1024;
const VOD_DISK_CHECK_STRIDE_BYTES: u64 = 64 * 1024 * 1024;

struct PartFileCleanupGuard(Option<PathBuf>);

impl PartFileCleanupGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PartFileCleanupGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn ensure_vod_free_disk_reserve(
    dir: &Path,
    min_free_bytes: u64,
) -> std::result::Result<(), String> {
    if min_free_bytes == 0 {
        return Ok(());
    }
    let info = monarr_storage::StorageEngine::disk_space(dir);
    if info.free_space_bytes < min_free_bytes {
        return Err(format!(
            "insufficient free disk space for VOD download ({} B free < {} B required reserve)",
            info.free_space_bytes, min_free_bytes
        ));
    }
    Ok(())
}

enum VodDownloadOutcome {
    Cancelled(i64),
    Failed(String, i64, Option<i64>),
}

async fn run_vod_download_transfer(
    engine: &LiveTvEngine,
    row: &LiveTvVodDownloadRow,
    part_path: &Path,
    user_cancel: &CancellationToken,
    app_cancel: &CancellationToken,
) -> std::result::Result<(PathBuf, i64, Option<i64>), VodDownloadOutcome> {
    run_vod_download_transfer_with_limits(
        engine,
        row,
        part_path,
        user_cancel,
        app_cancel,
        DEFAULT_MAX_VOD_BYTES,
        MIN_VOD_FREE_DISK_BYTES,
    )
    .await
}

async fn run_vod_download_transfer_with_limits(
    engine: &LiveTvEngine,
    row: &LiveTvVodDownloadRow,
    part_path: &Path,
    user_cancel: &CancellationToken,
    app_cancel: &CancellationToken,
    max_vod_bytes: u64,
    min_free_bytes: u64,
) -> std::result::Result<(PathBuf, i64, Option<i64>), VodDownloadOutcome> {
    let ep_opt = if row.vod_kind.eq_ignore_ascii_case("series") {
        Some(row.external_id.as_str())
    } else {
        None
    };

    let resolved = resolve_vod_media(engine, &row.mapping_id, ep_opt)
        .await
        .map_err(|e| VodDownloadOutcome::Failed(monarr_kernel::redact_error(&e), 0, None))?;

    let guard = engine
        .hub()
        .acquire_passthrough_guard(
            &resolved.source_id,
            resolved.max_connections,
            &format!("vod-queue:{}", row.id),
            &row.title,
            ClientConnectMeta {
                token_id: None,
                client_name: format!("VOD Queue: {}", row.title),
                client_ip: "127.0.0.1".into(),
                protocol: "vod-queue".into(),
                max_concurrent_streams: 8,
                is_admin: true,
                requested_session_id: None,
                owner_key: Some(format!("voddl:{}", row.id)),
                priority: 0,
            },
        )
        .await
        .map_err(|e| VodDownloadOutcome::Failed(monarr_kernel::redact_error(&e), 0, None))?;

    let policy = if resolved.allow_private_ip {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    let ua = resolved.user_agent.clone();
    let headers = resolved.headers.clone();
    let mut resp = send_with_ssrf_redirects_with_policy(
        engine.http(),
        reqwest::Method::GET,
        resolved.upstream_url.as_str(),
        policy,
        true,
        MAX_SSRF_REDIRECT_HOPS,
        move |rb, same_origin| add_source_headers(rb, ua.as_deref(), &headers, same_origin),
    )
    .await
    .map_err(|e| VodDownloadOutcome::Failed(monarr_kernel::redact_error(&e), 0, None))?;

    if !resp.status().is_success() {
        return Err(VodDownloadOutcome::Failed(
            format!("upstream returned HTTP {}", resp.status().as_u16()),
            0,
            None,
        ));
    }

    let total_bytes = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|n| *n > 0);

    if let Some(expected) = total_bytes {
        if u64::try_from(expected).unwrap_or(u64::MAX) > max_vod_bytes {
            return Err(VodDownloadOutcome::Failed(
                format!(
                    "VOD Content-Length {expected} B exceeds max_vod_bytes ({max_vod_bytes} B)"
                ),
                0,
                total_bytes,
            ));
        }
    }

    if let Some(parent) = part_path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            VodDownloadOutcome::Failed(format!("create staging vod dir: {e}"), 0, total_bytes)
        })?;
        ensure_vod_free_disk_reserve(parent, min_free_bytes)
            .map_err(|msg| VodDownloadOutcome::Failed(msg, 0, total_bytes))?;
    }
    let mut file = tokio::fs::File::create_new(part_path).await.map_err(|e| {
        VodDownloadOutcome::Failed(format!("create staging part file: {e}"), 0, total_bytes)
    })?;
    let mut part_guard = PartFileCleanupGuard(Some(part_path.to_path_buf()));

    let kick = guard.kick_token();
    let mut bytes_downloaded: i64 = 0;
    let mut since_last_disk_check: u64 = 0;
    let mut last_sync = Instant::now();

    loop {
        tokio::select! {
            biased;
            _ = app_cancel.cancelled() => {
                return Err(VodDownloadOutcome::Failed("interrupted by shutdown".into(), bytes_downloaded, total_bytes));
            }
            _ = user_cancel.cancelled() => {
                return Err(VodDownloadOutcome::Cancelled(bytes_downloaded));
            }
            _ = kick.cancelled() => {
                return Err(VodDownloadOutcome::Failed("preempted or kicked by StreamHub".into(), bytes_downloaded, total_bytes));
            }
            chunk = tokio::time::timeout(Duration::from_secs(30), resp.chunk()) => {
                match chunk {
                    Ok(Ok(Some(bytes))) => {
                        let len = bytes.len() as u64;
                        let next_total = u64::try_from(bytes_downloaded)
                            .unwrap_or(0)
                            .saturating_add(len);
                        if next_total > max_vod_bytes {
                            return Err(VodDownloadOutcome::Failed(
                                format!("VOD stream exceeded max_vod_bytes ({max_vod_bytes} B)"),
                                bytes_downloaded,
                                total_bytes,
                            ));
                        }
                        since_last_disk_check = since_last_disk_check.saturating_add(len);
                        if since_last_disk_check >= VOD_DISK_CHECK_STRIDE_BYTES {
                            since_last_disk_check = 0;
                            if let Some(parent) = part_path.parent() {
                                ensure_vod_free_disk_reserve(parent, min_free_bytes).map_err(|msg| {
                                    VodDownloadOutcome::Failed(msg, bytes_downloaded, total_bytes)
                                })?;
                            }
                        }
                        file.write_all(&bytes).await.map_err(|e| {
                            VodDownloadOutcome::Failed(format!("write part file: {e}"), bytes_downloaded, total_bytes)
                        })?;
                        guard.record_bytes(len);
                        bytes_downloaded = bytes_downloaded.saturating_add(i64::try_from(len).unwrap_or(0));
                        if last_sync.elapsed() >= Duration::from_secs(2) {
                            last_sync = Instant::now();
                            let _ = engine
                                .db()
                                .update_livetv_vod_download_progress(
                                    &row.id,
                                    "downloading",
                                    bytes_downloaded,
                                    total_bytes,
                                    None,
                                    None,
                                )
                                .await;
                        }
                    }
                    Ok(Ok(None)) => break,
                    Ok(Err(e)) => {
                        let msg = monarr_kernel::redact_error(&MonarrError::Network(e.to_string()));
                        return Err(VodDownloadOutcome::Failed(format!("stream read error: {msg}"), bytes_downloaded, total_bytes));
                    }
                    Err(_) => {
                        return Err(VodDownloadOutcome::Failed("stream read timed out (stalled)".into(), bytes_downloaded, total_bytes));
                    }
                }
            }
        }
    }

    file.flush().await.map_err(|e| {
        VodDownloadOutcome::Failed(
            format!("flush part file: {e}"),
            bytes_downloaded,
            total_bytes,
        )
    })?;
    file.sync_all().await.map_err(|e| {
        VodDownloadOutcome::Failed(
            format!("sync part file: {e}"),
            bytes_downloaded,
            total_bytes,
        )
    })?;
    drop(file);
    drop(guard);

    if bytes_downloaded == 0 || total_bytes.is_some_and(|expected| expected != bytes_downloaded) {
        return Err(VodDownloadOutcome::Failed(
            "empty or incomplete VOD download".into(),
            bytes_downloaded,
            total_bytes,
        ));
    }
    // Disarm cleanup once byte completeness is verified so destination-only publication
    // failures retain the complete staged `.part` file for `livetv_vod_recover_download`.
    part_guard.disarm();
    let final_path = resolve_vod_destination_path(
        engine,
        row,
        &resolved.mapping.title,
        resolved.mapping.year,
        &resolved.container_ext,
    );
    let roots = allowed_livetv_media_roots(engine);
    move_file_into_place_under_roots(part_path, &final_path, &roots)
        .await
        .map_err(|e| {
            VodDownloadOutcome::Failed(
                format!(
                    "VOD publication failed, check staged output '{}': {e}",
                    part_path.display()
                ),
                bytes_downloaded,
                // A clean EOF and sync establish the final size even for a chunked stream.
                Some(bytes_downloaded),
            )
        })?;

    Ok((final_path, bytes_downloaded, total_bytes))
}

fn resolve_vod_destination_path(
    engine: &LiveTvEngine,
    row: &LiveTvVodDownloadRow,
    mapping_title: &str,
    year: Option<i64>,
    ext: &str,
) -> PathBuf {
    if let Some(ref custom_root) = engine.config().vod_download_dir {
        let dir = if row.vod_kind.eq_ignore_ascii_case("series") {
            custom_root
                .join(sanitize_media_component(mapping_title, "Series"))
                .join(format!(
                    "Season {:02}",
                    row.season_num.unwrap_or(1).clamp(0, 99)
                ))
        } else {
            custom_root.clone()
        };
        let stem = build_vod_stem(row, mapping_title, year);
        return unique_dest_file(&dir, &stem, ext, &row.id);
    }

    if row.vod_kind.eq_ignore_ascii_case("series") {
        let dir = engine
            .tv_root()
            .join(sanitize_media_component(mapping_title, "Series"))
            .join(format!(
                "Season {:02}",
                row.season_num.unwrap_or(1).clamp(0, 99)
            ));
        let stem = build_vod_stem(row, mapping_title, year);
        return unique_dest_file(&dir, &stem, ext, &row.id);
    }

    let safe_title = sanitize_media_component(&row.title, "Movie");
    let folder = match year {
        Some(y) if (1900..=2100).contains(&y) => format!("{safe_title} ({y})"),
        _ => safe_title.clone(),
    };
    let dir = engine.movie_root().join(&folder);
    unique_dest_file(&dir, &folder, ext, &row.id)
}

fn build_vod_stem(row: &LiveTvVodDownloadRow, mapping_title: &str, year: Option<i64>) -> String {
    if row.vod_kind.eq_ignore_ascii_case("series") {
        if let (Some(s), Some(e)) = (row.season_num, row.episode_num) {
            return sanitize_media_component(
                &format!(
                    "{mapping_title} - S{:02}E{:02} - {}",
                    s.clamp(0, 99),
                    e.clamp(0, 999),
                    row.title
                ),
                "Episode",
            );
        }
        return sanitize_media_component(&row.title, "Episode");
    }
    let safe = sanitize_media_component(&row.title, "Movie");
    match year {
        Some(y) if (1900..=2100).contains(&y) => format!("{safe} ({y})"),
        _ => safe,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::store_source_secret;
    use axum::http::header;
    use monarr_core::{EventBus, LiveTvModuleConfig, SecretVault};
    use monarr_db::livetv::{LiveTvSourceRow, LiveTvVodMappingRow};
    use monarr_db::Database;
    use monarr_kernel::{
        ContainerMemoryBudget, HttpClientPool, MemoryPressureMonitor, SharedAdmissionController,
        MIB,
    };
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    fn test_engine(dir: &Path) -> LiveTvEngine {
        let db = Database::open(&dir.join("monarr.db")).unwrap();
        let vault = SecretVault::from_raw_key([0x42; 32]);
        let http = HttpClientPool::new().unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
        let admission = SharedAdmissionController::new(&budget);
        let memory = Arc::new(MemoryPressureMonitor::new(budget));
        let events = EventBus::default();
        LiveTvEngine::new(
            LiveTvModuleConfig::default(),
            dir.to_path_buf(),
            db,
            vault,
            http,
            admission,
            memory,
            events,
        )
    }

    #[tokio::test]
    async fn vod_repeated_import_keeps_single_registration_and_recovery_rejects_partial_part() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/movie/u1/p1/888.mp4",
                axum::routing::get(|| async {
                    (
                        [
                            (header::CONTENT_TYPE, "video/mp4"),
                            (header::CONTENT_LENGTH, "11"),
                        ],
                        b"VODBYTES123".as_slice(),
                    )
                }),
            );
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let movie_root = dir.path().join("movies");
        let tv_root = dir.path().join("tv");
        let staging = dir.path().join("staging");
        let engine = test_engine(dir.path()).with_media_roots(movie_root, tv_root, staging.clone());
        let mut ev_rx = engine.events().subscribe();

        let now = Utc::now().to_rfc3339();
        engine
            .db()
            .upsert_livetv_source(&LiveTvSourceRow {
                id: "xc-rep".into(),
                name: "XC Repeat".into(),
                kind: "xtream".into(),
                enabled: true,
                priority: 1,
                host_hint: Some("127.0.0.1".into()),
                vault_secret_key: Some("livetv.source.xc-rep".into()),
                user_agent: None,
                max_connections: 1,
                allow_private_ip: true,
                refresh_interval_secs: 3600,
                filter_groups_json: "[]".into(),
                max_streams_cap: 100,
                account_status: None,
                account_expires_at: None,
                upstream_max_conns: None,
                last_sync_at: None,
                last_sync_streams: 0,
                last_error: None,
                sync_vod: true,
                sync_series: true,
                filter_vod_categories_json: "[]".into(),
                filter_series_categories_json: "[]".into(),
                dvr_preempt_live: true,
                default_stream_format: "ts".into(),
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .await
            .unwrap();
        store_source_secret(
            engine.db(),
            engine.vault(),
            "xc-rep",
            "XC Repeat",
            &crate::ingest::SourceSecretPayload {
                url: None,
                file_path: None,
                server_url: Some(format!("http://{addr}")),
                username: Some("u1".into()),
                password: Some("p1".into()),
                headers: Default::default(),
            },
        )
        .await
        .unwrap();
        engine
            .db()
            .upsert_livetv_vod_mappings_batch(&[LiveTvVodMappingRow {
                id: "vod-rep-1".into(),
                source_id: "xc-rep".into(),
                stream_id: None,
                vod_kind: "movie".into(),
                external_id: "888".into(),
                title: "Repeat Film".into(),
                year: Some(2024),
                tmdb_id: None,
                catalog_item_id: None,
                category_name: None,
                container_ext: Some("mp4".into()),
                metadata_json: "{}".into(),
                enabled: true,
                created_at: now.clone(),
                updated_at: now.clone(),
            }])
            .await
            .unwrap();

        let save = || engine.livetv_vod_queue_download(json!({ "vod_id": "vod-rep-1" }));
        let (first, simultaneous) = tokio::join!(save(), save());
        let first = first.unwrap();
        let first_id = first["id"].as_str().unwrap().to_string();
        assert_eq!(simultaneous.unwrap()["id"], first_id);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(
                    ev_rx.recv().await,
                    Ok(MonarrEvent::LiveTvVodDownloaded { ref download_id, .. }) if download_id == &first_id
                ) {
                    break;
                }
            }
        })
        .await
        .expect("first VOD download timed out");

        // Repeat import must reuse the intact completed registration instead of creating a duplicate.
        let second = engine
            .livetv_vod_queue_download(json!({ "vod_id": "vod-rep-1" }))
            .await
            .unwrap();
        assert_eq!(second["id"], first_id);
        assert_eq!(second["status"], "completed");
        assert_eq!(engine.db().list_media_files(None).await.unwrap().len(), 1);
        assert_eq!(
            engine
                .db()
                .list_livetv_vod_downloads(None)
                .await
                .unwrap()
                .len(),
            1
        );

        // A second client can arrive while a completed transfer is being registered.
        engine
            .db()
            .update_livetv_vod_download_progress(&first_id, "importing", 11, Some(11), None, None)
            .await
            .unwrap();
        let importing = engine
            .livetv_vod_queue_download(json!({
                "vod_id": "vod-rep-1", "episode_id": "ignored-for-movies"
            }))
            .await
            .unwrap();
        assert_eq!(importing["id"], first_id);
        assert_eq!(importing["status"], "importing");

        // A registration retry must keep its saved file and row on a byte mismatch.
        engine
            .db()
            .update_livetv_vod_download_progress(&first_id, "failed", 11, Some(12), None, None)
            .await
            .unwrap();
        assert!(matches!(save().await, Err(MonarrError::Storage(_))));
        assert!(matches!(
            engine.livetv_vod_delete_download(&first_id, false).await,
            Err(MonarrError::Policy(_))
        ));
        let retained = engine
            .db()
            .get_livetv_vod_download(&first_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retained.status, "failed");
        assert!(!engine.claim_queued_download(&retained).await.unwrap());
        assert_eq!(
            std::fs::read(retained.output_path.unwrap()).unwrap(),
            b"VODBYTES123"
        );

        // Partial .part file must be rejected on recovery and retained on disk.
        let vod_staging = staging.join("vod");
        std::fs::create_dir_all(&vod_staging).unwrap();
        let partial_id = "vdl-partial1";
        let partial_path = vod_staging.join(format!("{partial_id}.part"));
        std::fs::write(&partial_path, b"PART").unwrap();
        engine
            .db()
            .insert_livetv_vod_download(&LiveTvVodDownloadRow {
                id: partial_id.into(),
                mapping_id: "vod-rep-1".into(),
                source_id: "xc-rep".into(),
                vod_kind: "movie".into(),
                external_id: "888".into(),
                title: "Repeat Film".into(),
                season_num: None,
                episode_num: None,
                container_ext: Some("mp4".into()),
                status: "failed".into(),
                bytes_downloaded: 4,
                total_bytes: Some(11),
                output_path: None,
                error_msg: Some("interrupted by shutdown".into()),
                created_at: now.clone(),
                updated_at: now,
            })
            .await
            .unwrap();
        assert!(engine
            .livetv_vod_recover_download(partial_id)
            .await
            .is_err());
        assert_eq!(std::fs::read(&partial_path).unwrap(), b"PART");
        assert_eq!(engine.db().list_media_files(None).await.unwrap().len(), 1);

        srv.abort();
    }

    #[tokio::test]
    async fn p15d_vod_failed_transfer_retries_with_idempotent_registration() {
        use reqwest::StatusCode;
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_srv = Arc::clone(&attempts);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/movie/u1/p1/999.mp4",
                axum::routing::get(move || {
                    let n = attempts_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move {
                        if n == 0 {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                [(header::CONTENT_TYPE, "text/plain")],
                                b"".as_slice(),
                            )
                        } else {
                            (
                                StatusCode::OK,
                                [(header::CONTENT_TYPE, "video/mp4")],
                                b"RETRY_OK_VOD".as_slice(),
                            )
                        }
                    }
                }),
            );
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let movie_root = dir.path().join("movies");
        let tv_root = dir.path().join("tv");
        let staging = dir.path().join("staging");
        let engine = test_engine(dir.path()).with_media_roots(movie_root, tv_root, staging.clone());
        let mut ev_rx = engine.events().subscribe();

        let now = Utc::now().to_rfc3339();
        engine
            .db()
            .upsert_livetv_source(&LiveTvSourceRow {
                id: "xc-retry".into(),
                name: "XC Retry".into(),
                kind: "xtream".into(),
                enabled: true,
                priority: 1,
                host_hint: Some("127.0.0.1".into()),
                vault_secret_key: Some("livetv.source.xc-retry".into()),
                user_agent: None,
                max_connections: 1,
                allow_private_ip: true,
                refresh_interval_secs: 3600,
                filter_groups_json: "[]".into(),
                max_streams_cap: 100,
                account_status: None,
                account_expires_at: None,
                upstream_max_conns: None,
                last_sync_at: None,
                last_sync_streams: 0,
                last_error: None,
                sync_vod: true,
                sync_series: true,
                filter_vod_categories_json: "[]".into(),
                filter_series_categories_json: "[]".into(),
                dvr_preempt_live: true,
                default_stream_format: "ts".into(),
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .await
            .unwrap();
        store_source_secret(
            engine.db(),
            engine.vault(),
            "xc-retry",
            "XC Retry",
            &crate::ingest::SourceSecretPayload {
                url: None,
                file_path: None,
                server_url: Some(format!("http://{addr}")),
                username: Some("u1".into()),
                password: Some("p1".into()),
                headers: Default::default(),
            },
        )
        .await
        .unwrap();
        engine
            .db()
            .upsert_livetv_vod_mappings_batch(&[LiveTvVodMappingRow {
                id: "vod-retry-1".into(),
                source_id: "xc-retry".into(),
                stream_id: None,
                vod_kind: "movie".into(),
                external_id: "999".into(),
                title: "Retry Movie".into(),
                year: Some(2026),
                tmdb_id: None,
                catalog_item_id: None,
                category_name: None,
                container_ext: Some("mp4".into()),
                metadata_json: "{}".into(),
                enabled: true,
                created_at: now.clone(),
                updated_at: now,
            }])
            .await
            .unwrap();

        let first = engine
            .livetv_vod_queue_download(json!({ "vod_id": "vod-retry-1" }))
            .await
            .unwrap();
        let job_id = first["id"].as_str().unwrap().to_string();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(row) = engine.db().get_livetv_vod_download(&job_id).await.unwrap() {
                    if row.status == "failed" {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("expected failed first VOD download");
        assert!(engine.db().list_media_files(None).await.unwrap().is_empty());

        // Retry cannot discard unknown bytes left in staging.
        let save = || engine.livetv_vod_queue_download(json!({ "vod_id": "vod-retry-1" }));
        let part = staging.join("vod").join(format!("{job_id}.part"));
        std::fs::create_dir_all(part.parent().unwrap()).unwrap();
        std::fs::write(&part, b"PART").unwrap();
        assert!(matches!(save().await, Err(MonarrError::Policy(_))));
        assert_eq!(std::fs::read(&part).unwrap(), b"PART");
        std::fs::remove_file(part).unwrap();

        // Concurrent clean retries reuse the same row and transfer only once.
        let (retried, simultaneous) = tokio::join!(save(), save());
        assert_eq!(retried.unwrap()["id"], job_id);
        assert_eq!(simultaneous.unwrap()["id"], job_id);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(
                    ev_rx.recv().await,
                    Ok(MonarrEvent::LiveTvVodDownloaded { ref download_id, .. }) if download_id == &job_id
                ) {
                    break;
                }
            }
        })
        .await
        .expect("retried VOD download timed out");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);

        let repeated = engine
            .livetv_vod_queue_download(json!({ "vod_id": "vod-retry-1" }))
            .await
            .unwrap();
        assert_eq!(repeated["id"], job_id);
        assert_eq!(repeated["status"], "completed");
        assert_eq!(engine.db().list_media_files(None).await.unwrap().len(), 1);
        assert_eq!(
            engine
                .db()
                .list_livetv_vod_downloads(None)
                .await
                .unwrap()
                .len(),
            1
        );

        srv.abort();
    }

    #[test]
    fn p1_14_part_file_cleanup_guard_and_free_disk_reserve_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("vod-cap-test.part");
        std::fs::write(&part, b"partial-vod-bytes").unwrap();
        assert!(part.exists());
        {
            let _guard = PartFileCleanupGuard(Some(part.clone()));
        }
        assert!(
            !part.exists(),
            "RAII PartFileCleanupGuard must unlink leftover .part file on error/abort"
        );

        let err = ensure_vod_free_disk_reserve(dir.path(), u64::MAX)
            .expect_err("impossible reserve must fail closed");
        assert!(err.contains("insufficient free disk space"));
        assert!(ensure_vod_free_disk_reserve(dir.path(), 1024).is_ok());
    }
}
