pub mod dummy;
pub mod matcher;
pub mod sd;
pub mod xmltv;

use crate::ingest::xtream::build_xc_xmltv_url;
use crate::ingest::{
    load_json_vault_secret, load_source_secret, validate_contained_local_source_path,
};
use chrono::Utc;
use monarr_core::{EventBus, MonarrError, MonarrEvent, Result, SecretVault};
use monarr_db::livetv::{LiveTvChannelRow, LiveTvEpgProgrammeRow, LiveTvEpgSourceRow};
use monarr_db::Database;
use monarr_kernel::{
    HttpClientPool, MemoryPressureLevel, MemoryPressureMonitor, SharedAdmissionController,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;
use zeroize::Zeroize;

/// Vault secret payload for `xmltv_url` / `xmltv_file` EPG sources (`livetv.epg.<id>`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EpgSecretPayload {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub file_path: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

impl Drop for EpgSecretPayload {
    fn drop(&mut self) {
        if let Some(s) = &mut self.url {
            s.zeroize();
        }
        if let Some(s) = &mut self.file_path {
            s.zeroize();
        }
        for v in self.headers.values_mut() {
            v.zeroize();
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpgSyncSummary {
    pub epg_source_id: String,
    pub source_name: String,
    pub kind: String,
    pub not_modified: bool,
    pub channels_seen: usize,
    pub programmes_upserted: usize,
    pub pruned: usize,
    pub duration_ms: u64,
}

/// Sync an EPG source while holding `AdmissionKind::LiveTvEpgImport` (`MediumSlot`) and respecting
/// `MemoryPressureMonitor` (`Soft`/`Hard` defers non-forced background syncs).
#[allow(clippy::too_many_arguments)]
pub async fn sync_epg_source(
    db: &Database,
    vault: &SecretVault,
    http: &HttpClientPool,
    admission: &SharedAdmissionController,
    memory: &MemoryPressureMonitor,
    events: &EventBus,
    data_dir: &Path,
    source: &LiveTvEpgSourceRow,
    force: bool,
) -> Result<EpgSyncSummary> {
    sync_epg_source_with_allowed_roots(
        db,
        vault,
        http,
        admission,
        memory,
        events,
        data_dir,
        &[],
        source,
        force,
    )
    .await
}

/// Sync an EPG source while enforcing `allowed_local_roots` containment for `xmltv_file` paths.
#[allow(clippy::too_many_arguments)]
pub async fn sync_epg_source_with_allowed_roots(
    db: &Database,
    vault: &SecretVault,
    http: &HttpClientPool,
    admission: &SharedAdmissionController,
    memory: &MemoryPressureMonitor,
    events: &EventBus,
    data_dir: &Path,
    allowed_local_roots: &[PathBuf],
    source: &LiveTvEpgSourceRow,
    force: bool,
) -> Result<EpgSyncSummary> {
    if !force && memory.pressure_level() != MemoryPressureLevel::Normal {
        return Err(MonarrError::Policy(
            "deferring EPG sync due to container memory pressure".into(),
        ));
    }

    let _permit = admission.acquire_livetv_epg_import().await?;
    let started = Instant::now();

    // A forced refresh must download the guide even if the server would answer "not modified".
    let mut source = source.clone();
    if force {
        source.etag = None;
        source.last_modified = None;
    }
    let source = &source;

    let res = match source.kind.trim().to_ascii_lowercase().as_str() {
        "xmltv_url" => {
            let (url, headers) = resolve_xmltv_url_and_headers(db, vault, source).await?;
            xmltv::sync_xmltv_url(db, http, data_dir, source, &url, &headers).await
        }
        "xmltv_file" => {
            let path =
                resolve_xmltv_file_path(db, vault, source, data_dir, allowed_local_roots).await?;
            xmltv::ingest_xmltv_file(db, source, &path).await
        }
        "xtream_epg" => {
            let parent_id = source.source_id.as_deref().ok_or_else(|| {
                MonarrError::Config(format!(
                    "xtream_epg source '{}' must reference a parent source_id",
                    source.id
                ))
            })?;
            let parent = db
                .get_livetv_source(parent_id)
                .await?
                .ok_or_else(|| MonarrError::NotFound(format!("source '{parent_id}' not found")))?;
            let secret_key = parent.vault_secret_key.as_deref().ok_or_else(|| {
                MonarrError::Config(format!("parent source '{parent_id}' missing vault secret"))
            })?;
            let creds = load_source_secret(db, vault, secret_key)
                .await?
                .ok_or_else(|| {
                    MonarrError::Config(format!("parent source '{parent_id}' vault secret empty"))
                })?;
            let xmltv_url = build_xc_xmltv_url(&creds)?;
            xmltv::sync_xmltv_url(
                db,
                http,
                data_dir,
                source,
                xmltv_url.as_str(),
                &creds.headers,
            )
            .await
        }
        "schedules_direct" => sd::sync_schedules_direct(db, vault, http, source).await,
        other => Err(MonarrError::Parse(format!(
            "unsupported EPG source kind '{other}'"
        ))),
    };

    match res {
        Ok(outcome) => {
            let duration_ms = started.elapsed().as_millis() as u64;
            db.update_livetv_epg_source_sync_status(
                &source.id,
                &source.updated_at,
                outcome.etag,
                outcome.last_modified,
                outcome.channels_seen as i64,
                if outcome.not_modified {
                    source.last_programme_count
                } else {
                    outcome.programmes_upserted as i64
                },
                None,
            )
            .await?;

            events.publish(MonarrEvent::LiveTvEpgSynced {
                epg_source_id: source.id.clone(),
                source_name: source.name.clone(),
                channels_seen: outcome.channels_seen,
                programmes_upserted: outcome.programmes_upserted,
                pruned: outcome.pruned,
                duration_ms,
                at: Utc::now(),
            });

            Ok(EpgSyncSummary {
                epg_source_id: source.id.clone(),
                source_name: source.name.clone(),
                kind: source.kind.clone(),
                not_modified: outcome.not_modified,
                channels_seen: outcome.channels_seen,
                programmes_upserted: outcome.programmes_upserted,
                pruned: outcome.pruned,
                duration_ms,
            })
        }
        Err(err) => {
            let redacted = monarr_kernel::redact_error(&err);
            let _ = db
                .update_livetv_epg_source_sync_status(
                    &source.id,
                    &source.updated_at,
                    None,
                    None,
                    source.last_channel_count,
                    source.last_programme_count,
                    Some(redacted),
                )
                .await;
            Err(err)
        }
    }
}

/// Resolve programmes for a set of channels over `[window_start_utc, window_end_utc]`,
/// applying `timeshift_mins` purely in UTC arithmetic and generating on-the-fly Dummy EPG
/// blocks for channels in `dummy` mode (zero DB writes).
pub async fn resolve_programmes_for_channels(
    db: &Database,
    channels: &[LiveTvChannelRow],
    window_start_utc: i64,
    window_end_utc: i64,
    limit: usize,
) -> Result<HashMap<String, Vec<LiveTvEpgProgrammeRow>>> {
    let mut out: HashMap<String, Vec<LiveTvEpgProgrammeRow>> = HashMap::new();
    let mut epg_ids: Vec<String> = Vec::new();
    let mut max_shift_secs: i64 = 0;

    for ch in channels {
        if ch.epg_match_mode.eq_ignore_ascii_case("dummy") {
            let blocks = dummy::generate_dummy_programmes(ch, window_start_utc, window_end_utc);
            out.insert(ch.id.clone(), blocks);
        } else if !ch.epg_match_mode.eq_ignore_ascii_case("none") {
            if let Some(ec_id) = &ch.epg_channel_id {
                epg_ids.push(ec_id.clone());
                max_shift_secs = max_shift_secs.max(ch.timeshift_mins.abs() * 60);
            }
        }
    }

    if !epg_ids.is_empty() {
        epg_ids.sort();
        epg_ids.dedup();
        let raw = db
            .query_livetv_epg_guide(
                &epg_ids,
                window_start_utc.saturating_sub(max_shift_secs),
                window_end_utc.saturating_add(max_shift_secs),
                limit,
            )
            .await?;

        let mut by_ec: HashMap<String, Vec<LiveTvEpgProgrammeRow>> = HashMap::new();
        for p in raw {
            by_ec.entry(p.epg_channel_id.clone()).or_default().push(p);
        }

        for ch in channels {
            if ch.epg_match_mode.eq_ignore_ascii_case("dummy")
                || ch.epg_match_mode.eq_ignore_ascii_case("none")
            {
                continue;
            }
            if let Some(ec_id) = &ch.epg_channel_id {
                if let Some(progs) = by_ec.get(ec_id) {
                    let shifted: Vec<LiveTvEpgProgrammeRow> = progs
                        .iter()
                        .cloned()
                        .map(|p| dummy::shift_programme(p, ch.timeshift_mins))
                        .filter(|p| p.stop_utc > window_start_utc && p.start_utc < window_end_utc)
                        .collect();
                    out.insert(ch.id.clone(), shifted);
                }
            }
        }
    }

    Ok(out)
}

async fn resolve_xmltv_url_and_headers(
    db: &Database,
    vault: &SecretVault,
    source: &LiveTvEpgSourceRow,
) -> Result<(String, HashMap<String, String>)> {
    if let Some(vk) = source.vault_secret_key.as_deref() {
        if let Some(payload) = load_json_vault_secret::<EpgSecretPayload>(db, vault, vk).await? {
            if let Some(u) = payload
                .url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Ok((u.to_string(), payload.headers.clone()));
            }
        }
    }
    if let Some(hint) = source
        .url_hint
        .as_deref()
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
    {
        return Ok((hint.to_string(), HashMap::new()));
    }
    Err(MonarrError::Config(format!(
        "EPG source '{}' has no XMLTV URL configured",
        source.id
    )))
}

async fn resolve_xmltv_file_path(
    db: &Database,
    vault: &SecretVault,
    source: &LiveTvEpgSourceRow,
    data_dir: &Path,
    allowed_local_roots: &[PathBuf],
) -> Result<PathBuf> {
    let raw_opt = if let Some(vk) = source.vault_secret_key.as_deref() {
        load_json_vault_secret::<EpgSecretPayload>(db, vault, vk)
            .await?
            .and_then(|p| p.file_path.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    }
    .or_else(|| {
        source
            .url_hint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });

    let Some(raw) = raw_opt else {
        return Err(MonarrError::Config(format!(
            "EPG source '{}' has no local XMLTV file path configured",
            source.id
        )));
    };
    let data_dir_owned = data_dir.to_path_buf();
    let roots_owned = allowed_local_roots.to_vec();
    tokio::task::spawn_blocking(move || {
        validate_contained_local_source_path(&raw, &data_dir_owned, &roots_owned)
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("local XMLTV path check panicked: {e}")))?
}
