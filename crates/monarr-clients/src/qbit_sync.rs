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
    pub torrents: HashMap<String, serde_json::Map<String, serde_json::Value>>,
    pub completed_emitted: HashSet<String>,
    pub server_state: GlobalSpeedLimits,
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
        let mut st = self.sync_state.write().await;
        if parsed.full_update {
            st.torrents.clear();
        }

        for (raw_hash, patch_val) in parsed.torrents {
            let Some(patch_obj) = patch_val.as_object() else {
                continue;
            };
            let hash = raw_hash.to_ascii_lowercase();
            let prev_progress = st
                .torrents
                .get(&hash)
                .and_then(|m| m.get("progress"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);

            let entry = st.torrents.entry(hash.clone()).or_insert_with(|| {
                let mut base = serde_json::Map::new();
                base.insert("hash".to_string(), serde_json::Value::String(hash.clone()));
                base
            });
            for (k, v) in patch_obj {
                entry.insert(k.clone(), v.clone());
            }
            entry
                .entry("hash".to_string())
                .or_insert_with(|| serde_json::Value::String(hash.clone()));

            let new_progress = entry
                .get("progress")
                .and_then(|v| v.as_f64())
                .unwrap_or(prev_progress);
            let name = entry
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(&hash)
                .to_string();
            let save_path = entry
                .get("content_path")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| entry.get("save_path").and_then(|v| v.as_str()))
                .map(PathBuf::from)
                .unwrap_or_default();

            if !st.initialized {
                if new_progress >= 1.0 {
                    st.completed_emitted.insert(hash);
                }
            } else if new_progress >= 1.0
                && prev_progress < 1.0
                && !st.completed_emitted.contains(&hash)
            {
                st.completed_emitted.insert(hash.clone());
                completions.push(TransferDeltaCompletion {
                    info_hash: hash,
                    name,
                    backend: self.kind(),
                    save_path,
                });
            }
        }

        for removed in parsed.torrents_removed {
            let h = removed.to_ascii_lowercase();
            st.torrents.remove(&h);
            st.completed_emitted.remove(&h);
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
        for (hash, map) in &st.torrents {
            let mut obj = map.clone();
            obj.entry("hash".to_string())
                .or_insert_with(|| serde_json::Value::String(hash.clone()));
            if let Ok(q) = serde_json::from_value::<QbitTorrentJson>(serde_json::Value::Object(obj))
            {
                out.push(Self::to_transfer_info(q));
            }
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
