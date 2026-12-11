//! IPTV VOD & Series explorer, lazy Xtream episode lookup, and sequential background download queue.

use crate::dvr::{
    allowed_livetv_media_roots, move_file_into_place, remove_contained_file,
    sanitize_media_component,
};
use crate::ingest::load_source_secret;
use crate::ingest::xtream::fetch_xc_series_info_json;
use crate::proxy::web_player::resolve_vod_media;
use crate::proxy::ClientConnectMeta;
use crate::{opt_nonempty_str, LiveTvEngine};
use chrono::Utc;
use monarr_core::{MonarrError, MonarrEvent, Result};
use monarr_db::livetv::LiveTvVodDownloadRow;
use monarr_kernel::{send_with_ssrf_redirects_with_policy, IpScopePolicy, MAX_SSRF_REDIRECT_HOPS};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

static ACTIVE_VOD_DOWNLOADS: LazyLock<Mutex<HashMap<String, (String, CancellationToken)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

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
    let candidate = dir.join(format!("{stem}.{ext}"));
    if !candidate.exists() {
        return candidate;
    }
    let short_id = &dl_id[..dl_id.len().min(6)];
    dir.join(format!("{stem} [{short_id}].{ext}"))
}

impl LiveTvEngine {
    pub async fn livetv_vod_categories(&self, query: Value) -> Result<Value> {
        let source_id = opt_nonempty_str(query.get("source_id"));
        let vod_kind = opt_nonempty_str(query.get("vod_kind"));
        let items = self
            .db
            .list_livetv_vod_categories(source_id.as_deref(), vod_kind.as_deref())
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
        let episodes = raw.get("episodes").cloned().unwrap_or_else(|| json!({}));

        Ok(json!({
            "vod": mapping,
            "info": info,
            "seasons": seasons,
            "episodes": episodes,
        }))
    }

    pub async fn livetv_vod_queue_download(&self, req: Value) -> Result<Value> {
        let vod_id = opt_nonempty_str(req.get("vod_id"))
            .or_else(|| opt_nonempty_str(req.get("mapping_id")))
            .ok_or_else(|| MonarrError::Parse("missing vod_id".into()))?;
        let episode_id = opt_nonempty_str(req.get("episode_id"));
        let resolved = resolve_vod_media(self, &vod_id, episode_id.as_deref()).await?;

        let external_id = episode_id
            .clone()
            .unwrap_or_else(|| resolved.mapping.external_id.clone());
        let title = opt_nonempty_str(req.get("title")).unwrap_or(resolved.title);
        let season_num = req.get("season_num").and_then(Value::as_i64);
        let episode_num = req.get("episode_num").and_then(Value::as_i64);

        let existing = self.db.list_livetv_vod_downloads(None).await?;
        if let Some(dup) = existing.into_iter().find(|d| {
            d.mapping_id == resolved.mapping.id
                && d.external_id == external_id
                && matches!(d.status.as_str(), "queued" | "downloading")
        }) {
            return serde_json::to_value(dup).map_err(|e| MonarrError::Internal(e.to_string()));
        }

        let now = Utc::now().to_rfc3339();
        let row = LiveTvVodDownloadRow {
            id: format!("vdl-{}", &Uuid::new_v4().simple().to_string()[..12]),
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
        self.db.insert_livetv_vod_download(&row).await?;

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
        let dl = self
            .db
            .get_livetv_vod_download(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("VOD download '{id}' not found")))?;

        let tok_opt = ACTIVE_VOD_DOWNLOADS
            .lock()
            .ok()
            .and_then(|g| g.get(id).map(|(_, t)| t.clone()));
        if let Some(tok) = tok_opt {
            tok.cancel();
            return Ok(json!({ "cancelled": true, "id": id, "was_active": true }));
        }
        if matches!(dl.status.as_str(), "queued" | "downloading") {
            self.db
                .update_livetv_vod_download_progress(
                    id,
                    "cancelled",
                    dl.bytes_downloaded,
                    dl.total_bytes,
                    None,
                    None,
                )
                .await?;
            return Ok(json!({ "cancelled": true, "id": id, "was_active": false }));
        }
        Ok(json!({ "cancelled": false, "id": id, "status": dl.status }))
    }

    pub async fn livetv_vod_delete_download(&self, id: &str, delete_file: bool) -> Result<Value> {
        let dl = self
            .db
            .get_livetv_vod_download(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("VOD download '{id}' not found")))?;

        if let Some((_, tok)) = ACTIVE_VOD_DOWNLOADS
            .lock()
            .ok()
            .and_then(|g| g.get(id).cloned())
        {
            tok.cancel();
        }

        let allowed = allowed_livetv_media_roots(self);
        let mut deleted_file = false;
        if delete_file {
            if let Some(ref p) = dl.output_path {
                deleted_file = remove_contained_file(p, &allowed).await?;
            }
        }
        let part_path = staging_vod_dir(self).join(format!("{}.part", dl.id));
        if let Some(p_str) = part_path.to_str() {
            let _ = remove_contained_file(p_str, &allowed).await;
        }
        let deleted = self.db.delete_livetv_vod_download(id).await?;
        Ok(json!({ "deleted": deleted, "deleted_file": deleted_file }))
    }

    /// Periodic 5-second worker: runs at most 1 active VOD download per `source_id`.
    pub(crate) async fn run_vod_download_tick(&self, app_cancel: &CancellationToken) {
        let Ok(queued) = self.db.list_livetv_vod_downloads(Some("queued")).await else {
            return;
        };
        if queued.is_empty() {
            return;
        }

        let mut started_this_tick: HashSet<String> = HashSet::new();
        for dl in queued.into_iter().rev() {
            if started_this_tick.contains(&dl.source_id) {
                continue;
            }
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
            started_this_tick.insert(dl.source_id.clone());

            let _ = self
                .db
                .update_livetv_vod_download_progress(
                    &dl.id,
                    "downloading",
                    0,
                    dl.total_bytes,
                    None,
                    None,
                )
                .await;

            let eng = self.clone();
            let app_tok = app_cancel.child_token();
            tokio::spawn(async move {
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
    let _guard = ActiveVodDownloadGuard(row.id.clone());
    let part_path = staging_vod_dir(&engine).join(format!("{}.part", row.id));

    let res = run_vod_download_transfer(&engine, &row, &part_path, &user_cancel, &app_cancel).await;

    match res {
        Ok((final_path, bytes, total_bytes)) => {
            let final_str = final_path.to_string_lossy().into_owned();
            let _ = engine
                .db()
                .update_livetv_vod_download_progress(
                    &row.id,
                    "completed",
                    bytes,
                    total_bytes.or(Some(bytes)),
                    Some(final_str.clone()),
                    None,
                )
                .await;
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
        Err(VodDownloadOutcome::Failed(msg, bytes)) => {
            let _ = tokio::fs::remove_file(&part_path).await;
            warn!(download_id = %row.id, title = %row.title, error = %msg, "IPTV VOD download failed");
            let _ = engine
                .db()
                .update_livetv_vod_download_progress(
                    &row.id,
                    "failed",
                    bytes,
                    row.total_bytes,
                    None,
                    Some(msg),
                )
                .await;
        }
    }
}

enum VodDownloadOutcome {
    Cancelled(i64),
    Failed(String, i64),
}

async fn run_vod_download_transfer(
    engine: &LiveTvEngine,
    row: &LiveTvVodDownloadRow,
    part_path: &Path,
    user_cancel: &CancellationToken,
    app_cancel: &CancellationToken,
) -> std::result::Result<(PathBuf, i64, Option<i64>), VodDownloadOutcome> {
    let ep_opt = if row.vod_kind.eq_ignore_ascii_case("series") {
        Some(row.external_id.as_str())
    } else {
        None
    };

    let resolved = resolve_vod_media(engine, &row.mapping_id, ep_opt)
        .await
        .map_err(|e| VodDownloadOutcome::Failed(e.to_string(), 0))?;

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
        .map_err(|e| VodDownloadOutcome::Failed(e.to_string(), 0))?;

    let policy = if resolved.allow_private_ip {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    let ua = resolved.user_agent.clone();
    let mut resp = send_with_ssrf_redirects_with_policy(
        engine.http(),
        reqwest::Method::GET,
        resolved.upstream_url.as_str(),
        policy,
        true,
        MAX_SSRF_REDIRECT_HOPS,
        move |mut rb, _| {
            if let Some(ref u) = ua {
                rb = rb.header(reqwest::header::USER_AGENT, u.as_str());
            }
            rb
        },
    )
    .await
    .map_err(|e| VodDownloadOutcome::Failed(e.to_string(), 0))?;

    if !resp.status().is_success() {
        return Err(VodDownloadOutcome::Failed(
            format!("upstream returned HTTP {}", resp.status().as_u16()),
            0,
        ));
    }

    let total_bytes = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|n| *n > 0);

    if let Some(parent) = part_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| VodDownloadOutcome::Failed(format!("create staging vod dir: {e}"), 0))?;
    }
    let mut file = tokio::fs::File::create(part_path)
        .await
        .map_err(|e| VodDownloadOutcome::Failed(format!("create staging part file: {e}"), 0))?;

    let kick = guard.kick_token();
    let mut bytes_downloaded: i64 = 0;
    let mut last_sync = Instant::now();

    loop {
        tokio::select! {
            biased;
            _ = app_cancel.cancelled() => {
                return Err(VodDownloadOutcome::Failed("interrupted by shutdown".into(), bytes_downloaded));
            }
            _ = user_cancel.cancelled() => {
                return Err(VodDownloadOutcome::Cancelled(bytes_downloaded));
            }
            _ = kick.cancelled() => {
                return Err(VodDownloadOutcome::Failed("preempted or kicked by StreamHub".into(), bytes_downloaded));
            }
            chunk = resp.chunk() => {
                match chunk {
                    Ok(Some(bytes)) => {
                        file.write_all(&bytes).await.map_err(|e| {
                            VodDownloadOutcome::Failed(format!("write part file: {e}"), bytes_downloaded)
                        })?;
                        let len = bytes.len() as u64;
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
                    Ok(None) => break,
                    Err(e) => {
                        return Err(VodDownloadOutcome::Failed(format!("stream read error: {e}"), bytes_downloaded));
                    }
                }
            }
        }
    }

    file.flush().await.map_err(|e| {
        VodDownloadOutcome::Failed(format!("flush part file: {e}"), bytes_downloaded)
    })?;
    drop(file);
    drop(guard);

    let final_path = resolve_vod_destination_path(
        engine,
        row,
        &resolved.mapping.title,
        resolved.mapping.year,
        &resolved.container_ext,
    );
    move_file_into_place(part_path, &final_path)
        .await
        .map_err(|e| VodDownloadOutcome::Failed(e.to_string(), bytes_downloaded))?;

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
