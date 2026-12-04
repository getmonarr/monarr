use crate::{parse_tracker_tier, QbitTorrentJson, QbittorrentBackend};
use monarr_core::{
    GlobalSpeedLimits, MonarrError, Result, TransferBackend, TransferDeltaCompletion, TransferInfo,
};
use reqwest::StatusCode;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub(crate) struct QbitSyncState {
    pub rid: i64,
    pub initialized: bool,
    pub last_sync: Option<Instant>,
    pub torrents: HashMap<String, QbitTorrentJson>,
    pub completed_emitted: HashSet<String>,
    pub server_state: GlobalSpeedLimits,
}

pub(crate) fn apply_qbit_torrent_patch(
    dst: &mut QbitTorrentJson,
    hash: &str,
    patch: &serde_json::Map<String, serde_json::Value>,
) {
    if dst.hash.is_empty() {
        dst.hash = hash.to_string();
    }
    for (k, v) in patch {
        match k.as_str() {
            "hash" => {
                if let Some(s) = v.as_str() {
                    if !s.is_empty() {
                        dst.hash = s.to_string();
                    }
                }
            }
            "name" => {
                if let Some(s) = v.as_str() {
                    dst.name = s.to_string();
                }
            }
            "state" => {
                if let Some(s) = v.as_str() {
                    dst.state = s.to_string();
                }
            }
            "category" => {
                if let Some(s) = v.as_str() {
                    dst.category = s.to_string();
                }
            }
            "tags" => {
                if let Some(s) = v.as_str() {
                    dst.tags = s.to_string();
                }
            }
            "save_path" => {
                if let Some(s) = v.as_str() {
                    dst.save_path = s.to_string();
                }
            }
            "content_path" => {
                if let Some(s) = v.as_str() {
                    dst.content_path = s.to_string();
                }
            }
            "size" => {
                if let Some(n) = v.as_u64() {
                    dst.size = n;
                }
            }
            "downloaded" => {
                if let Some(n) = v.as_u64() {
                    dst.downloaded = n;
                }
            }
            "uploaded" => {
                if let Some(n) = v.as_u64() {
                    dst.uploaded = n;
                }
            }
            "dlspeed" => {
                if let Some(n) = v.as_u64() {
                    dst.dlspeed = n;
                }
            }
            "upspeed" => {
                if let Some(n) = v.as_u64() {
                    dst.upspeed = n;
                }
            }
            "progress" => {
                if let Some(n) = v.as_f64() {
                    dst.progress = n;
                }
            }
            "ratio" => {
                if let Some(n) = v.as_f64() {
                    dst.ratio = n;
                }
            }
            "seeding_time" => {
                if let Some(n) = v.as_u64() {
                    dst.seeding_time = n;
                }
            }
            "added_on" => {
                if let Some(n) = v.as_i64() {
                    dst.added_on = n;
                }
            }
            "completion_on" => {
                if let Some(n) = v.as_i64() {
                    dst.completion_on = n;
                }
            }
            "tracker" => {
                if let Some(s) = v.as_str() {
                    dst.tracker = s.to_string();
                }
            }
            "last_activity" => {
                if let Some(n) = v.as_i64() {
                    dst.last_activity = n;
                }
            }
            "ratio_limit" => {
                if let Some(n) = v.as_f64() {
                    dst.ratio_limit = Some(n);
                }
            }
            "seeding_time_limit" => {
                if let Some(n) = v.as_i64() {
                    dst.seeding_time_limit = Some(n);
                }
            }
            "inactive_seeding_time_limit" => {
                if let Some(n) = v.as_i64() {
                    dst.inactive_seeding_time_limit = Some(n);
                }
            }
            "infohash_v2" => {
                if let Some(s) = v.as_str() {
                    if !s.is_empty() {
                        dst.infohash_v2 = Some(s.to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

#[derive(Debug, Deserialize)]
struct MaindataResponse {
    #[serde(default)]
    rid: i64,
    #[serde(default)]
    full_update: bool,
    #[serde(default)]
    torrents: HashMap<String, serde_json::Value>,
    #[serde(default)]
    torrents_removed: Vec<String>,
    #[serde(default)]
    server_state: Option<MaindataServerState>,
}

#[derive(Debug, Deserialize)]
struct MaindataServerState {
    #[serde(default)]
    dl_rate_limit: Option<u64>,
    #[serde(default)]
    up_rate_limit: Option<u64>,
    #[serde(default)]
    use_alt_speed_limits: Option<bool>,
    #[serde(default)]
    dl_info_speed: Option<u64>,
    #[serde(default)]
    up_info_speed: Option<u64>,
}

impl QbittorrentBackend {
    pub(crate) async fn get_bytes_with_retry(&self, path: &str) -> Result<Vec<u8>> {
        let url = self.endpoint(path);
        for attempt in 0..2 {
            let resp = self
                .http
                .get(&url)
                .send()
                .await
                .map_err(|e| MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: e.to_string(),
                })?;
            if resp.status() == StatusCode::FORBIDDEN && attempt == 0 {
                self.authenticated
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                self.login().await?;
                continue;
            }
            if !resp.status().is_success() {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("{path} HTTP {}", resp.status()),
                });
            }
            let bytes = resp.bytes().await.map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("{path} body read failed: {e}"),
            })?;
            return Ok(bytes.to_vec());
        }
        Err(MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: format!("{path} failed after auth retry"),
        })
    }

    pub(crate) async fn sync_maindata(&self) -> Result<Vec<TransferDeltaCompletion>> {
        self.ensure_auth().await?;
        let rid = self.sync_state.read().await.rid;
        let body = self
            .get_json_or_text_with_retry(&format!("/api/v2/sync/maindata?rid={rid}"))
            .await?;
        let parsed: MaindataResponse =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /sync/maindata JSON: {e}"),
            })?;

        let mut completions = Vec::new();
        let mut removed_hashes: HashSet<String> = HashSet::new();
        {
            let mut st = self.sync_state.write().await;
            if parsed.full_update {
                st.torrents.clear();
            }

            for (raw_hash, patch_val) in parsed.torrents {
                let Some(patch_obj) = patch_val.as_object() else {
                    continue;
                };
                let hash = raw_hash.to_ascii_lowercase();
                let prev_progress = st.torrents.get(&hash).map(|t| t.progress).unwrap_or(0.0);

                let entry = st.torrents.entry(hash.clone()).or_default();
                apply_qbit_torrent_patch(entry, &hash, patch_obj);

                let new_progress = entry.progress;
                let name = if entry.name.is_empty() {
                    hash.clone()
                } else {
                    entry.name.clone()
                };
                let resolved_save_path = resolve_qbit_completion_path(entry);

                let state_ready = !matches!(
                    entry.state.as_str(),
                    "checkingDL" | "checkingUP" | "checkingResumeData" | "moving" | "allocating"
                );
                if !st.initialized {
                    if new_progress >= 1.0 && state_ready {
                        st.completed_emitted.insert(hash);
                    }
                } else if new_progress >= 1.0
                    && state_ready
                    && !st.completed_emitted.contains(&hash)
                {
                    if let Some(save_path) = resolved_save_path {
                        st.completed_emitted.insert(hash.clone());
                        completions.push(TransferDeltaCompletion {
                            info_hash: hash,
                            name,
                            backend: self.kind(),
                            save_path,
                        });
                    } else {
                        tracing::warn!(
                            hash = %hash,
                            "skipping qBit completion emit: empty content_path and save_path/name"
                        );
                    }
                }
                let _ = prev_progress;
            }

            for removed in parsed.torrents_removed {
                let h = removed.to_ascii_lowercase();
                st.torrents.remove(&h);
                st.completed_emitted.remove(&h);
                removed_hashes.insert(h);
            }

            if let Some(srv) = parsed.server_state {
                if let Some(v) = srv.dl_rate_limit {
                    st.server_state.download_limit_bps = v;
                }
                if let Some(v) = srv.up_rate_limit {
                    st.server_state.upload_limit_bps = v;
                }
                if let Some(v) = srv.use_alt_speed_limits {
                    st.server_state.alt_speed_enabled = v;
                }
                if let Some(v) = srv.dl_info_speed {
                    st.server_state.current_dl_rate_bps = v;
                }
                if let Some(v) = srv.up_info_speed {
                    st.server_state.current_ul_rate_bps = v;
                }
            }

            st.rid = parsed.rid;
            st.initialized = true;
            st.last_sync = Some(Instant::now());
        }

        if !removed_hashes.is_empty() {
            self.file_cache
                .write()
                .await
                .retain(|(h, _), _| !removed_hashes.contains(h));
        }

        if let Some(snapshot) = self.cached_transfers(Duration::from_secs(15)).await {
            *self.last_known_transfers.write().await = Some((Instant::now(), snapshot));
            *self.transfer_refresh_cooldown.write().await = None;
        }

        Ok(completions)
    }

    pub(crate) async fn cached_transfers(&self, max_age: Duration) -> Option<Vec<TransferInfo>> {
        let st = self.sync_state.read().await;
        if !st.initialized {
            return None;
        }
        let last = st.last_sync?;
        if last.elapsed() > max_age {
            return None;
        }
        let mut out = Vec::with_capacity(st.torrents.len());
        for q in st.torrents.values() {
            out.push(Self::to_transfer_info(q.clone()));
        }
        out.sort_by(|a, b| a.info_hash.cmp(&b.info_hash));
        Some(out)
    }

    pub(crate) async fn cached_global_limits(
        &self,
        max_age: Duration,
    ) -> Option<GlobalSpeedLimits> {
        let st = self.sync_state.read().await;
        if !st.initialized {
            return None;
        }
        let last = st.last_sync?;
        if last.elapsed() <= max_age {
            Some(st.server_state.clone())
        } else {
            None
        }
    }
}

pub(crate) fn resolve_qbit_completion_path(entry: &QbitTorrentJson) -> Option<PathBuf> {
    let cp = entry.content_path.trim();
    if !cp.is_empty() {
        return Some(PathBuf::from(cp));
    }
    let sp = entry.save_path.trim();
    let name = entry.name.trim();
    if !sp.is_empty() && !name.is_empty() {
        return Some(PathBuf::from(sp).join(name));
    }
    None
}

pub(crate) fn map_qbit_tracker_status(status: i64) -> String {
    match status {
        0 => "disabled".to_string(),
        1 => "not_contacted".to_string(),
        2 => "working".to_string(),
        3 => "updating".to_string(),
        4 => "error".to_string(),
        other => format!("unknown({other})"),
    }
}

pub(crate) fn parse_qbit_tracker_rows(
    rows: Vec<crate::QbitTrackerJson>,
) -> Vec<monarr_core::TransferTrackerInfo> {
    rows.into_iter()
        .filter(|tr| {
            !tr.url.starts_with("**[") && parse_tracker_tier(&tr.tier).is_none_or(|tier| tier >= 0)
        })
        .map(|tr| monarr_core::TransferTrackerInfo {
            url: monarr_core::redact_url_secrets(&tr.url),
            tier: parse_tracker_tier(&tr.tier),
            status: map_qbit_tracker_status(tr.status),
            num_peers: tr.num_peers,
            num_seeds: tr.num_seeds,
            num_leeches: tr.num_leeches,
            msg: tr.msg,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn apply_qbit_patch_updates_typed_fields_and_ignores_unknown_keys() {
        let mut t = QbitTorrentJson::default();
        let initial = json!({
            "name": "Example.Show.S01E01",
            "state": "downloading",
            "progress": 0.45,
            "size": 1024,
            "magnet_uri": "magnet:?xt=urn:btih:very_long_unused_payload",
            "trackers_count": 3
        })
        .as_object()
        .unwrap()
        .clone();
        apply_qbit_torrent_patch(&mut t, "abc123", &initial);
        assert_eq!(t.hash, "abc123");
        assert_eq!(t.name, "Example.Show.S01E01");
        assert_eq!(t.state, "downloading");
        assert!((t.progress - 0.45).abs() < f64::EPSILON);
        assert_eq!(t.size, 1024);

        let delta = json!({
            "state": "uploading",
            "progress": 1.0,
            "upspeed": 50000
        })
        .as_object()
        .unwrap()
        .clone();
        apply_qbit_torrent_patch(&mut t, "abc123", &delta);
        assert_eq!(t.name, "Example.Show.S01E01");
        assert_eq!(t.state, "uploading");
        assert!((t.progress - 1.0).abs() < f64::EPSILON);
        assert_eq!(t.upspeed, 50000);
    }

    #[test]
    fn resolve_qbit_completion_path_avoids_bare_parent_directory_fallback() {
        let with_cp = QbitTorrentJson {
            name: "Show.S01E01".into(),
            save_path: "/downloads/tv".into(),
            content_path: "/downloads/tv/Show.S01E01.mkv".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_qbit_completion_path(&with_cp),
            Some(PathBuf::from("/downloads/tv/Show.S01E01.mkv"))
        );

        let missing_cp = QbitTorrentJson {
            name: "Show.S01E02".into(),
            save_path: "/downloads/tv".into(),
            content_path: "".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_qbit_completion_path(&missing_cp),
            Some(PathBuf::from("/downloads/tv/Show.S01E02"))
        );

        let ambiguous = QbitTorrentJson {
            name: "".into(),
            save_path: "/downloads/tv".into(),
            content_path: "".into(),
            ..Default::default()
        };
        assert_eq!(resolve_qbit_completion_path(&ambiguous), None);
    }
}
