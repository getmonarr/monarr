use crate::qbit_sync::parse_qbit_tracker_rows;
use crate::{QbitFileJson, QbitTorrentJson, QbitTrackerJson, QbittorrentBackend};
use futures::stream::{self, StreamExt};
use monarr_core::{
    GlobalSpeedLimits, MonarrError, Result, TorrentPeerBatch, TransferBackendKind,
    TransferDetailView, TransferFile, TransferFilePriority, TransferPeerInfo, TransferTuningPatch,
};
use monarr_metainfo::metainfo::TorrentMetainfo;
use reqwest::StatusCode;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

const QBIT_GLOBE_PEERS_FRESH_TTL: std::time::Duration = std::time::Duration::from_secs(4);
const QBIT_GLOBE_INFO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const QBIT_GLOBE_PER_TORRENT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(750);
const QBIT_GLOBE_FANOUT_BUDGET: std::time::Duration = std::time::Duration::from_millis(1200);
const MAX_GLOBE_PEER_TORRENTS: usize = 24;
const GLOBE_PEER_FETCH_CONCURRENCY: usize = 12;

#[derive(Debug, Default, Deserialize)]
struct QbitPropertiesJson {
    #[serde(default)]
    dl_limit: i64,
    #[serde(default)]
    up_limit: i64,
    #[serde(default)]
    share_ratio: f64,
    #[serde(default)]
    seeding_time: u64,
    #[serde(default)]
    is_private: bool,
}

#[derive(Debug, Default, Deserialize)]
struct QbitFilePrioCheckJson {
    #[serde(default)]
    size: u64,
    #[serde(default)]
    priority: i64,
}

#[derive(Debug, Default, Deserialize)]
struct QbitRawTorrentFlags {
    #[serde(default)]
    dl_limit: i64,
    #[serde(default)]
    up_limit: i64,
    #[serde(default)]
    ratio_limit: f64,
    #[serde(default)]
    seeding_time_limit: i64,
    #[serde(default)]
    inactive_seeding_time_limit: i64,
    #[serde(default)]
    force_start: bool,
    #[serde(default)]
    seq_dl: bool,
    #[serde(default)]
    f_l_piece_prio: bool,
    #[serde(default)]
    super_seeding: bool,
    #[serde(default)]
    auto_tmm: bool,
    #[serde(default)]
    last_activity: i64,
    #[serde(default)]
    time_active: u64,
}

#[derive(Debug, Default, Deserialize)]
struct QbitPeerCandidateJson {
    hash: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    dlspeed: u64,
    #[serde(default)]
    upspeed: u64,
    #[serde(default)]
    num_seeds: i64,
    #[serde(default)]
    num_leechs: i64,
    #[serde(default)]
    connections_count: i64,
    #[serde(default)]
    last_activity: i64,
}

#[derive(Debug, Default, Deserialize)]
struct QbitPeersResponse {
    #[serde(default)]
    peers: HashMap<String, QbitPeerJson>,
}

#[derive(Debug, Default, Deserialize)]
struct QbitPeerJson {
    #[serde(default)]
    ip: String,
    #[serde(default)]
    port: u16,
    #[serde(default)]
    client: String,
    #[serde(default)]
    progress: f64,
    #[serde(default)]
    dl_speed: u64,
    #[serde(default)]
    up_speed: u64,
    #[serde(default)]
    downloaded: u64,
    #[serde(default)]
    uploaded: u64,
    #[serde(default)]
    flags: String,
    #[serde(default)]
    connection: String,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    country_code: Option<String>,
}

fn map_qbit_peer_country(p: &QbitPeerJson) -> Option<String> {
    p.country_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            p.country
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
}

impl QbittorrentBackend {
    pub(crate) async fn post_form_with_retry(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<String> {
        if self.cfg().read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
        self.post_form_with_retry_checked(path, params).await
    }

    pub(crate) async fn post_form_with_retry_checked(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<String> {
        self.ensure_auth().await?;
        for attempt in 0..2 {
            let resp = self
                .http
                .post(self.endpoint(path))
                .form(params)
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
            return resp.text().await.map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("{path} body read failed: {e}"),
            });
        }
        Err(MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: format!("{path} failed after auth retry"),
        })
    }

    pub(crate) async fn post_form_with_404_fallback_checked(
        &self,
        primary: &str,
        fallback: &str,
        params: &[(&str, &str)],
    ) -> Result<()> {
        match self.post_form_with_retry_checked(primary, params).await {
            Ok(_) => Ok(()),
            Err(MonarrError::Transfer { message, .. }) if message.contains("HTTP 404") => self
                .post_form_with_retry_checked(fallback, params)
                .await
                .map(|_| ()),
            Err(e) => Err(e),
        }
    }

    pub(crate) async fn export_torrent_impl(&self, info_hash: &str) -> Result<Vec<u8>> {
        self.ensure_auth().await?;
        let raw = self
            .get_bytes_with_retry(&format!("/api/v2/torrents/export?hash={info_hash}"))
            .await?;
        let _ = TorrentMetainfo::from_bytes(&raw)?;
        Ok(raw)
    }

    async fn fetch_torrent_raw(
        &self,
        info_hash: &str,
    ) -> Result<(QbitTorrentJson, QbitRawTorrentFlags)> {
        let body = self
            .get_json_or_text_with_retry(&format!("/api/v2/torrents/info?hashes={info_hash}"))
            .await?;
        let mut infos: Vec<QbitTorrentJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid JSON from /torrents/info: {e}"),
            })?;
        let flags: Vec<QbitRawTorrentFlags> = serde_json::from_str(&body).unwrap_or_default();
        if infos.is_empty() {
            return Err(MonarrError::NotFound(format!(
                "transfer '{info_hash}' not found on qBittorrent"
            )));
        }
        let flag_item = flags.into_iter().next().unwrap_or_default();
        Ok((infos.remove(0), flag_item))
    }

    pub(crate) async fn inspect_transfer_impl(
        &self,
        info_hash: &str,
    ) -> Result<TransferDetailView> {
        self.ensure_auth().await?;
        let (raw_info, flags) = self.fetch_torrent_raw(info_hash).await?;
        let mut info = Self::to_transfer_info(raw_info.clone());

        if let Ok(files_body) = self
            .get_json_or_text_with_retry(&format!("/api/v2/torrents/files?hash={info_hash}"))
            .await
        {
            if let Ok(rows) = serde_json::from_str::<Vec<QbitFileJson>>(&files_body) {
                let files: Vec<TransferFile> = rows
                    .into_iter()
                    .enumerate()
                    .map(|(i, f)| TransferFile {
                        index: f.index.unwrap_or(i),
                        path: info.save_path.join(&f.name),
                        size_bytes: f.size,
                        verified_bytes: ((f.size as f64) * f.progress.clamp(0.0, 1.0)).round()
                            as u64,
                        progress: f.progress,
                        priority: TransferFilePriority::from_u8(f.priority)
                            .unwrap_or(TransferFilePriority::Normal),
                    })
                    .collect();
                if !files.is_empty() {
                    info.files = files;
                }
            }
        }

        let trackers = match self
            .get_json_or_text_with_retry(&format!("/api/v2/torrents/trackers?hash={info_hash}"))
            .await
        {
            Ok(body) => serde_json::from_str::<Vec<QbitTrackerJson>>(&body)
                .map(parse_qbit_tracker_rows)
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };

        let peers = match self
            .get_json_or_text_with_retry(&format!(
                "/api/v2/sync/torrentPeers?hash={info_hash}&rid=0"
            ))
            .await
        {
            Ok(body) => serde_json::from_str::<QbitPeersResponse>(&body)
                .map(|r| {
                    r.peers
                        .into_values()
                        .map(|p| TransferPeerInfo {
                            ip: p.ip,
                            port: p.port,
                            client: p.client,
                            progress: p.progress,
                            download_rate_bps: p.dl_speed,
                            upload_rate_bps: p.up_speed,
                            downloaded_bytes: p.downloaded,
                            uploaded_bytes: p.uploaded,
                            flags: p.flags,
                            connection: p.connection,
                            country: p.country,
                            rtt_ms: None,
                            is_inbound: None,
                            have_rx_count: 0,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };

        let props = match self
            .get_json_or_text_with_retry(&format!("/api/v2/torrents/properties?hash={info_hash}"))
            .await
        {
            Ok(body) => serde_json::from_str::<QbitPropertiesJson>(&body).unwrap_or_default(),
            Err(_) => QbitPropertiesJson::default(),
        };

        let dl_limit = if flags.dl_limit > 0 {
            flags.dl_limit
        } else {
            props.dl_limit
        };
        let ul_limit = if flags.up_limit > 0 {
            flags.up_limit
        } else {
            props.up_limit
        };
        if info.ratio == 0.0 && props.share_ratio > 0.0 {
            info.ratio = props.share_ratio;
        }
        if info.seed_time_secs == 0 && props.seeding_time > 0 {
            info.seed_time_secs = props.seeding_time;
        }

        let ratio_limit = if flags.ratio_limit >= -1.0 {
            Some(flags.ratio_limit)
        } else {
            None
        };
        let seeding_time_limit_mins = if flags.seeding_time_limit >= -1 {
            Some(flags.seeding_time_limit)
        } else {
            None
        };
        let inactive_seeding_time_limit_mins = if flags.inactive_seeding_time_limit >= -1 {
            Some(flags.inactive_seeding_time_limit)
        } else {
            None
        };
        let last_activity_at = (flags.last_activity > 0)
            .then(|| chrono::DateTime::from_timestamp(flags.last_activity, 0))
            .flatten();
        let content_path = if raw_info.content_path.is_empty() {
            None
        } else {
            Some(std::path::PathBuf::from(&raw_info.content_path))
        };
        let info_hash_v2 = raw_info.infohash_v2.clone();

        Ok(TransferDetailView {
            info,
            trackers,
            peers,
            download_limit_bps: dl_limit,
            upload_limit_bps: ul_limit,
            ratio_limit,
            seeding_time_limit_mins,
            force_start: flags.force_start,
            sequential_download: flags.seq_dl,
            first_last_piece_prio: flags.f_l_piece_prio,
            super_seeding: flags.super_seeding,
            auto_tmm: flags.auto_tmm,
            inactive_seeding_time_limit_mins,
            inactive_seeding_secs: flags.time_active,
            last_activity_at,
            queue_position: None,
            content_path,
            info_hash_v2,
        })
    }

    pub(crate) async fn tune_transfer_impl(
        &self,
        info_hash: &str,
        patch: &TransferTuningPatch,
    ) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        let cfg = self.cfg();
        if cfg.read_only {
            if let Some(ref category) = patch.category {
                let cat_allowed = cfg
                    .allowed_write_categories
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(category));
                if !cat_allowed {
                    return Err(MonarrError::Policy(
                        "backend is configured read_only; target category is not in allowed_write_categories".into(),
                    ));
                }
            }
        }

        let need_existing_flags = patch.ratio_limit.is_some()
            || patch.seeding_time_limit_mins.is_some()
            || patch.inactive_seeding_time_limit_mins.is_some()
            || patch.sequential_download.is_some()
            || patch.first_last_piece_prio.is_some();

        let existing = if need_existing_flags {
            Some(self.fetch_torrent_raw(info_hash).await?.1)
        } else {
            None
        };

        if let Some(ref category) = patch.category {
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setCategory",
                &[("hashes", info_hash), ("category", category.as_str())],
            )
            .await?;
        }
        if !patch.add_tags.is_empty() {
            let joined = patch.add_tags.join(",");
            self.post_form_with_retry_checked(
                "/api/v2/torrents/addTags",
                &[("hashes", info_hash), ("tags", joined.as_str())],
            )
            .await?;
        }
        if !patch.remove_tags.is_empty() {
            let joined = patch.remove_tags.join(",");
            self.post_form_with_retry_checked(
                "/api/v2/torrents/removeTags",
                &[("hashes", info_hash), ("tags", joined.as_str())],
            )
            .await?;
        }
        if let Some(dl) = patch.download_limit_bps {
            let v = dl.to_string();
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setDownloadLimit",
                &[("hashes", info_hash), ("limit", v.as_str())],
            )
            .await?;
        }
        if let Some(ul) = patch.upload_limit_bps {
            let v = ul.to_string();
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setUploadLimit",
                &[("hashes", info_hash), ("limit", v.as_str())],
            )
            .await?;
        }
        if patch.ratio_limit.is_some()
            || patch.seeding_time_limit_mins.is_some()
            || patch.inactive_seeding_time_limit_mins.is_some()
        {
            let ex = existing.as_ref();
            let ratio_s = match patch.ratio_limit {
                Some(r) => r.to_string(),
                None => ex
                    .map(|f| f.ratio_limit.to_string())
                    .unwrap_or_else(|| "-2".to_string()),
            };
            let seed_s = match patch.seeding_time_limit_mins {
                Some(m) => m.to_string(),
                None => ex
                    .map(|f| f.seeding_time_limit.to_string())
                    .unwrap_or_else(|| "-2".to_string()),
            };
            let inact_s = match patch.inactive_seeding_time_limit_mins {
                Some(m) => m.to_string(),
                None => ex
                    .map(|f| f.inactive_seeding_time_limit.to_string())
                    .unwrap_or_else(|| "-2".to_string()),
            };
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setShareLimits",
                &[
                    ("hashes", info_hash),
                    ("ratioLimit", ratio_s.as_str()),
                    ("seedingTimeLimit", seed_s.as_str()),
                    ("inactiveSeedingTimeLimit", inact_s.as_str()),
                ],
            )
            .await?;
        }
        if let Some(force) = patch.force_start {
            let v = if force { "true" } else { "false" };
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setForceStart",
                &[("hashes", info_hash), ("value", v)],
            )
            .await?;
        }
        if let Some(super_seed) = patch.super_seeding {
            let v = if super_seed { "true" } else { "false" };
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setSuperSeeding",
                &[("hashes", info_hash), ("value", v)],
            )
            .await?;
        }
        if let Some(auto_tmm) = patch.auto_tmm {
            let v = if auto_tmm { "true" } else { "false" };
            self.post_form_with_retry_checked(
                "/api/v2/torrents/setAutoManagement",
                &[("hashes", info_hash), ("enable", v)],
            )
            .await?;
        }
        if let Some(want_seq) = patch.sequential_download {
            if want_seq && self.is_torrent_private_impl(info_hash).await {
                return Err(MonarrError::Policy(
                    "refusing to enable sequential download on a private torrent".into(),
                ));
            }
            if existing.as_ref().is_none_or(|f| f.seq_dl != want_seq) {
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/toggleSequentialDownload",
                    &[("hashes", info_hash)],
                )
                .await?;
            }
        }
        if let Some(want_flp) = patch.first_last_piece_prio {
            if existing
                .as_ref()
                .is_none_or(|f| f.f_l_piece_prio != want_flp)
            {
                self.post_form_with_retry_checked(
                    "/api/v2/torrents/toggleFirstLastPiecePrio",
                    &[("hashes", info_hash)],
                )
                .await?;
            }
        }

        Ok(())
    }

    pub(crate) async fn is_torrent_private_impl(&self, info_hash: &str) -> bool {
        if let Ok(body) = self
            .get_json_or_text_with_retry(&format!("/api/v2/torrents/properties?hash={info_hash}"))
            .await
        {
            if let Ok(props) = serde_json::from_str::<QbitPropertiesJson>(&body) {
                if props.is_private {
                    return true;
                }
            }
        }
        false
    }

    pub(crate) async fn set_location_impl(&self, info_hash: &str, new_path: &Path) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        let loc = new_path.to_string_lossy();
        self.post_form_with_retry_checked(
            "/api/v2/torrents/setLocation",
            &[("hashes", info_hash), ("location", loc.as_ref())],
        )
        .await
        .map(|_| ())
    }

    pub(crate) async fn set_file_priority_impl(
        &self,
        info_hash: &str,
        file_ids: &[usize],
        priority: TransferFilePriority,
    ) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        if file_ids.is_empty() {
            return Err(MonarrError::Config(
                "file_ids cannot be empty when setting file priority".into(),
            ));
        }
        if priority == TransferFilePriority::DoNotDownload
            && self.is_torrent_private_impl(info_hash).await
        {
            if let Ok(body) = self
                .get_json_or_text_with_retry(&format!("/api/v2/torrents/files?hash={info_hash}"))
                .await
            {
                if let Ok(files) = serde_json::from_str::<Vec<QbitFilePrioCheckJson>>(&body) {
                    if files.len() > 1 {
                        let total_bytes: u64 = files.iter().map(|f| f.size).sum();
                        let selected_bytes: u64 = files
                            .iter()
                            .enumerate()
                            .filter(|(idx, f)| !file_ids.contains(idx) && f.priority > 0)
                            .map(|(_, f)| f.size)
                            .sum();
                        if total_bytes > 0 && selected_bytes > 0 && selected_bytes < total_bytes {
                            let ratio = selected_bytes as f64 / total_bytes as f64;
                            if (0.10..1.0).contains(&ratio) {
                                return Err(MonarrError::Policy(format!(
                                    "refusing partial file deselection ({:.1}% selected) on private multi-file torrent '{}': BTN requires 100% seeding (>=10% and <100% accrues zero seed time)",
                                    ratio * 100.0,
                                    info_hash
                                )));
                            }
                        }
                    }
                }
            }
        }
        let ids: String = file_ids
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join("|");
        let prio = priority.as_u8().to_string();
        self.post_form_with_retry_checked(
            "/api/v2/torrents/filePrio",
            &[
                ("hash", info_hash),
                ("id", ids.as_str()),
                ("priority", prio.as_str()),
            ],
        )
        .await
        .map(|_| ())
    }

    pub(crate) async fn edit_trackers_impl(
        &self,
        info_hash: &str,
        add: &[String],
        remove: &[String],
        replace: Option<(&str, &str)>,
    ) -> Result<()> {
        self.ensure_hash_mutation_allowed(info_hash).await?;
        if !add.is_empty() {
            if self.is_torrent_private_impl(info_hash).await {
                return Err(MonarrError::Policy(format!(
                    "refusing to merge/add tracker URLs onto private torrent '{info_hash}' (BEP-27 / BTN isolation)"
                )));
            }
            let urls = add.join("\n");
            self.post_form_with_retry_checked(
                "/api/v2/torrents/addTrackers",
                &[("hash", info_hash), ("urls", urls.as_str())],
            )
            .await?;
        }
        if !remove.is_empty() {
            let urls = remove.join("|");
            self.post_form_with_retry_checked(
                "/api/v2/torrents/removeTrackers",
                &[("hash", info_hash), ("urls", urls.as_str())],
            )
            .await?;
        }
        if let Some((orig_url, new_url)) = replace {
            self.post_form_with_retry_checked(
                "/api/v2/torrents/editTracker",
                &[
                    ("hash", info_hash),
                    ("origUrl", orig_url),
                    ("newUrl", new_url),
                ],
            )
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn ban_peers_impl(&self, peers: &[String]) -> Result<()> {
        if peers.is_empty() {
            return Ok(());
        }
        let joined = peers.join("|");
        self.post_form_with_retry("/api/v2/transfer/banPeers", &[("peers", joined.as_str())])
            .await?;
        *self.globe_peers_cache.lock().await = None;
        Ok(())
    }

    pub(crate) async fn get_global_limits_impl(&self) -> Result<GlobalSpeedLimits> {
        self.ensure_auth().await?;
        let dl_str = self
            .get_json_or_text_with_retry("/api/v2/transfer/downloadLimit")
            .await?;
        let ul_str = self
            .get_json_or_text_with_retry("/api/v2/transfer/uploadLimit")
            .await?;
        let alt_str = self
            .get_json_or_text_with_retry("/api/v2/transfer/speedLimitsMode")
            .await
            .unwrap_or_else(|_| "0".to_string());
        let cached = self
            .cached_global_limits(std::time::Duration::from_secs(60))
            .await;

        Ok(GlobalSpeedLimits {
            download_limit_bps: dl_str.trim().parse::<u64>().unwrap_or(0),
            upload_limit_bps: ul_str.trim().parse::<u64>().unwrap_or(0),
            alt_speed_enabled: alt_str.trim() == "1",
            current_dl_rate_bps: cached.as_ref().map_or(0, |c| c.current_dl_rate_bps),
            current_ul_rate_bps: cached.as_ref().map_or(0, |c| c.current_ul_rate_bps),
        })
    }

    pub(crate) async fn set_global_limits_impl(
        &self,
        dl_bps: Option<u64>,
        ul_bps: Option<u64>,
        toggle_alt: Option<bool>,
    ) -> Result<GlobalSpeedLimits> {
        if self.cfg().read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
        if let Some(dl) = dl_bps {
            let s = dl.to_string();
            self.post_form_with_retry(
                "/api/v2/transfer/setDownloadLimit",
                &[("limit", s.as_str())],
            )
            .await?;
        }
        if let Some(ul) = ul_bps {
            let s = ul.to_string();
            self.post_form_with_retry("/api/v2/transfer/setUploadLimit", &[("limit", s.as_str())])
                .await?;
        }
        if let Some(want_alt) = toggle_alt {
            let cur = self
                .get_json_or_text_with_retry("/api/v2/transfer/speedLimitsMode")
                .await
                .map(|s| s.trim() == "1")
                .unwrap_or(false);
            if cur != want_alt {
                self.post_form_with_retry("/api/v2/transfer/toggleSpeedLimitsMode", &[])
                    .await?;
            }
        }
        self.get_global_limits_impl().await
    }

    pub(crate) async fn list_all_peers_impl(&self) -> Result<Vec<TorrentPeerBatch>> {
        {
            let guard = self.globe_peers_cache.lock().await;
            if let Some((at, ref cached)) = *guard {
                if at.elapsed() < QBIT_GLOBE_PEERS_FRESH_TTL {
                    return Ok(cached.clone());
                }
            }
        }

        let body = tokio::time::timeout(QBIT_GLOBE_INFO_TIMEOUT, async {
            self.ensure_auth().await?;
            self.get_json_or_text_with_retry("/api/v2/torrents/info?filter=active")
                .await
        })
        .await
        .map_err(|_| MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: "timed out fetching /api/v2/torrents/info?filter=active for globe peers"
                .into(),
        })??;
        let mut candidates: Vec<QbitPeerCandidateJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("invalid /api/v2/torrents/info response: {e}"),
            })?;

        // Skip dormant/zero-peer torrents so large seeding libraries avoid redundant peer RPCs.
        candidates.retain(|t| {
            t.dlspeed > 0
                || t.upspeed > 0
                || t.connections_count > 0
                || t.num_seeds > 0
                || t.num_leechs > 0
        });
        candidates.sort_by(|a, b| {
            let active_a = u8::from(a.dlspeed > 0 || a.upspeed > 0);
            let active_b = u8::from(b.dlspeed > 0 || b.upspeed > 0);
            let ra = a.dlspeed.saturating_add(a.upspeed);
            let rb = b.dlspeed.saturating_add(b.upspeed);
            let swa = a.num_seeds.max(0).saturating_add(a.num_leechs.max(0));
            let swb = b.num_seeds.max(0).saturating_add(b.num_leechs.max(0));
            active_b
                .cmp(&active_a)
                .then_with(|| rb.cmp(&ra))
                .then_with(|| b.connections_count.max(0).cmp(&a.connections_count.max(0)))
                .then_with(|| swb.cmp(&swa))
                .then_with(|| b.last_activity.cmp(&a.last_activity))
        });
        candidates.truncate(MAX_GLOBE_PEER_TORRENTS);

        let mut out = Vec::with_capacity(candidates.len());
        if !candidates.is_empty() {
            let mut peer_stream = stream::iter(candidates)
                .map(|t| async move {
                    let path = format!("/api/v2/sync/torrentPeers?hash={}&rid=0", t.hash);
                    let body = tokio::time::timeout(
                        QBIT_GLOBE_PER_TORRENT_TIMEOUT,
                        self.get_json_or_text_with_retry(&path),
                    )
                    .await
                    .ok()?
                    .ok()?;
                    let parsed: QbitPeersResponse = serde_json::from_str(&body).ok()?;
                    let peers: Vec<TransferPeerInfo> = parsed
                        .peers
                        .into_values()
                        .map(|p| {
                            let country = map_qbit_peer_country(&p);
                            TransferPeerInfo {
                                ip: p.ip,
                                port: p.port,
                                client: p.client,
                                progress: p.progress,
                                download_rate_bps: p.dl_speed,
                                upload_rate_bps: p.up_speed,
                                downloaded_bytes: p.downloaded,
                                uploaded_bytes: p.uploaded,
                                flags: p.flags,
                                connection: p.connection,
                                country,
                                rtt_ms: None,
                                is_inbound: None,
                                have_rx_count: 0,
                            }
                        })
                        .collect();
                    if peers.is_empty() {
                        return None;
                    }
                    let candidate_peers = usize::try_from(
                        t.num_seeds
                            .max(0)
                            .saturating_add(t.num_leechs.max(0))
                            .max(t.connections_count.max(0)),
                    )
                    .unwrap_or(0)
                    .max(peers.len());
                    Some(TorrentPeerBatch {
                        info_hash: t.hash,
                        name: t.name,
                        backend: TransferBackendKind::Qbittorrent,
                        state: Self::map_state(&t.state),
                        candidate_peers,
                        peers,
                    })
                })
                .buffer_unordered(GLOBE_PEER_FETCH_CONCURRENCY);

            let deadline = tokio::time::Instant::now() + QBIT_GLOBE_FANOUT_BUDGET;
            loop {
                tokio::select! {
                    biased;
                    next = peer_stream.next() => {
                        match next {
                            Some(Some(batch)) => out.push(batch),
                            Some(None) => {}
                            None => break,
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        tracing::debug!(
                            collected = out.len(),
                            budget_ms = QBIT_GLOBE_FANOUT_BUDGET.as_millis() as u64,
                            "qBittorrent globe peer fan-out hit budget; returning collected batches"
                        );
                        break;
                    }
                }
            }
        }

        let mut guard = self.globe_peers_cache.lock().await;
        *guard = Some((std::time::Instant::now(), out.clone()));
        Ok(out)
    }

    pub async fn disable_default_share_limits_impl(&self) -> Result<()> {
        if self.cfg().read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
        self.ensure_auth().await?;
        let prefs = serde_json::json!({
            "max_ratio_enabled": false,
            "max_seeding_time_enabled": false,
            "max_inactive_seeding_time_enabled": false,
        })
        .to_string();
        self.post_form_with_retry_checked("/api/v2/app/setPreferences", &[("json", prefs.as_str())])
            .await
            .map(|_| ())
    }

    pub async fn create_category(&self, category: &str, save_path: &str) -> Result<()> {
        self.ensure_auth().await?;
        self.post_form_with_retry_checked(
            "/api/v2/torrents/createCategory",
            &[("category", category), ("savePath", save_path)],
        )
        .await
        .map(|_| ())
    }

    pub async fn edit_category(&self, category: &str, save_path: &str) -> Result<()> {
        self.ensure_auth().await?;
        self.post_form_with_retry_checked(
            "/api/v2/torrents/editCategory",
            &[("category", category), ("savePath", save_path)],
        )
        .await
        .map(|_| ())
    }

    pub async fn remove_categories(&self, categories: &[String]) -> Result<()> {
        self.ensure_auth().await?;
        let joined = categories.join("\n");
        self.post_form_with_retry_checked(
            "/api/v2/torrents/removeCategories",
            &[("categories", joined.as_str())],
        )
        .await
        .map(|_| ())
    }

    pub async fn create_tags(&self, tags: &[String]) -> Result<()> {
        self.ensure_auth().await?;
        let joined = tags.join(",");
        self.post_form_with_retry_checked(
            "/api/v2/torrents/createTags",
            &[("tags", joined.as_str())],
        )
        .await
        .map(|_| ())
    }

    pub async fn delete_tags(&self, tags: &[String]) -> Result<()> {
        self.ensure_auth().await?;
        let joined = tags.join(",");
        self.post_form_with_retry_checked(
            "/api/v2/torrents/deleteTags",
            &[("tags", joined.as_str())],
        )
        .await
        .map(|_| ())
    }

    pub async fn rename_file(&self, hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        self.ensure_hash_mutation_allowed(hash).await?;
        self.ensure_auth().await?;
        self.post_form_with_retry_checked(
            "/api/v2/torrents/renameFile",
            &[("hash", hash), ("oldPath", old_path), ("newPath", new_path)],
        )
        .await
        .map(|_| ())
    }

    pub async fn rename_folder(&self, hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        self.ensure_hash_mutation_allowed(hash).await?;
        self.ensure_auth().await?;
        self.post_form_with_retry_checked(
            "/api/v2/torrents/renameFolder",
            &[("hash", hash), ("oldPath", old_path), ("newPath", new_path)],
        )
        .await
        .map(|_| ())
    }

    pub async fn set_queue_priority(&self, hash: &str, op: &str) -> Result<()> {
        self.ensure_hash_mutation_allowed(hash).await?;
        self.ensure_auth().await?;
        let path = match op {
            "top" | "topPrio" => "/api/v2/torrents/topPrio",
            "bottom" | "bottomPrio" => "/api/v2/torrents/bottomPrio",
            "increase" | "increasePrio" => "/api/v2/torrents/increasePrio",
            "decrease" | "decreasePrio" => "/api/v2/torrents/decreasePrio",
            _ => {
                return Err(MonarrError::Config(format!(
                    "invalid qBittorrent queue priority op '{op}'"
                )))
            }
        };
        self.post_form_with_retry_checked(path, &[("hashes", hash)])
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qbit_peer_json_prefers_country_code_over_full_country_name() {
        let with_both: QbitPeerJson = serde_json::from_str(
            r#"{"ip":"1.2.3.4","port":51413,"country":"United States","country_code":"us"}"#,
        )
        .unwrap();
        assert_eq!(map_qbit_peer_country(&with_both).as_deref(), Some("us"));

        let empty_code: QbitPeerJson = serde_json::from_str(
            r#"{"ip":"1.2.3.4","port":51413,"country":"Netherlands","country_code":"  "}"#,
        )
        .unwrap();
        assert_eq!(
            map_qbit_peer_country(&empty_code).as_deref(),
            Some("Netherlands")
        );
    }

    #[tokio::test]
    async fn list_all_peers_skips_dormant_caps_candidates_and_respects_budget() {
        use axum::extract::Query;
        use axum::routing::get;
        use axum::{Json, Router};
        use monarr_core::config::QbittorrentConfig;
        use monarr_core::SecretString;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let queried_hashes = Arc::new(Mutex::new(Vec::<String>::new()));
        let queried_c = Arc::clone(&queried_hashes);

        let mut torrents = Vec::new();
        // 30 dormant torrents (must be skipped completely).
        for i in 0..30 {
            torrents.push(serde_json::json!({
                "hash": format!("dormant{i:033}"),
                "name": format!("Dormant {i}"),
                "state": "stalledUP",
                "dlspeed": 0,
                "upspeed": 0,
                "num_seeds": 0,
                "num_leechs": 0,
                "connections_count": 0,
                "last_activity": 100
            }));
        }
        // 28 active torrents + 4 idle torrents with connected peers (only top 24 active must run).
        for i in 0..28 {
            torrents.push(serde_json::json!({
                "hash": format!("active{i:034}"),
                "name": format!("Active {i}"),
                "state": "uploading",
                "dlspeed": 0,
                "upspeed": (1000 + i) as u64,
                "num_seeds": 0,
                "num_leechs": 1,
                "connections_count": 1,
                "last_activity": 200
            }));
        }
        for i in 0..4 {
            torrents.push(serde_json::json!({
                "hash": format!("idlepeer{i:032}"),
                "name": format!("IdlePeer {i}"),
                "state": "stalledUP",
                "dlspeed": 0,
                "upspeed": 0,
                "num_seeds": 1,
                "num_leechs": 0,
                "connections_count": 1,
                "last_activity": 150
            }));
        }
        let info_payload = Arc::new(torrents);
        let slow_hash = format!("active{:034}", 27);

        let app = Router::new()
            .route(
                "/api/v2/torrents/info",
                get({
                    let info = Arc::clone(&info_payload);
                    move || {
                        let info = Arc::clone(&info);
                        async move { Json((*info).clone()) }
                    }
                }),
            )
            .route(
                "/api/v2/sync/torrentPeers",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let queried_c = Arc::clone(&queried_c);
                    let slow_hash = slow_hash.clone();
                    async move {
                        let h = q.get("hash").cloned().unwrap_or_default();
                        queried_c.lock().unwrap().push(h.clone());
                        if h == slow_hash {
                            // Exceeds per-torrent 750ms timeout so it must not stall fan-out.
                            tokio::time::sleep(std::time::Duration::from_millis(900)).await;
                        }
                        Json(serde_json::json!({
                            "peers": {
                                "8.8.8.8:51413": {
                                    "ip": "8.8.8.8",
                                    "port": 51413,
                                    "client": "qBittorrent/5.0.0",
                                    "progress": 1.0,
                                    "dl_speed": 0,
                                    "up_speed": 1000,
                                    "downloaded": 0,
                                    "uploaded": 100,
                                    "flags": "U",
                                    "connection": "BT",
                                    "country_code": "US"
                                }
                            }
                        }))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 4,
        })
        .unwrap();

        let started = std::time::Instant::now();
        let batches = client.list_all_peers_impl().await.unwrap();
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_millis(2000),
            "list_all_peers_impl took too long: {elapsed:?}"
        );
        let queried = queried_hashes.lock().unwrap().clone();
        assert_eq!(queried.len(), MAX_GLOBE_PEER_TORRENTS);
        assert!(queried.iter().all(|h| h.starts_with("active")));
        assert!(!queried.iter().any(|h| h.starts_with("dormant")));
        assert!(!queried.iter().any(|h| h.starts_with("idlepeer")));
        // The 23 fast active torrents completed within budget even while one timed out.
        assert_eq!(batches.len(), MAX_GLOBE_PEER_TORRENTS - 1);

        // Second call within TTL hits cache with zero extra HTTP requests.
        let cached = client.list_all_peers_impl().await.unwrap();
        assert_eq!(cached.len(), batches.len());
        assert_eq!(
            queried_hashes.lock().unwrap().len(),
            MAX_GLOBE_PEER_TORRENTS
        );
    }

    #[tokio::test]
    async fn list_all_peers_queries_active_filter_and_respects_5s_info_timeout() {
        use axum::extract::Query;
        use axum::routing::get;
        use axum::{Json, Router};
        use monarr_core::config::QbittorrentConfig;
        use monarr_core::SecretString;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        assert_eq!(QBIT_GLOBE_INFO_TIMEOUT, std::time::Duration::from_secs(5));

        let seen_filters = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let seen_filters_srv = Arc::clone(&seen_filters);

        let app = Router::new()
            .route(
                "/api/v2/torrents/info",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let seen_filters_srv = Arc::clone(&seen_filters_srv);
                    async move {
                        seen_filters_srv
                            .lock()
                            .unwrap()
                            .push(q.get("filter").cloned());
                        Json(serde_json::json!([{
                            "hash": "active0000000000000000000000000000000001",
                            "name": "Active.Release",
                            "state": "uploading",
                            "dlspeed": 0,
                            "upspeed": 4096,
                            "num_seeds": 0,
                            "num_leechs": 1,
                            "connections_count": 1,
                            "last_activity": 200
                        }]))
                    }
                }),
            )
            .route(
                "/api/v2/sync/torrentPeers",
                get(|| async {
                    Json(serde_json::json!({
                        "peers": {
                            "1.1.1.1:51413": {
                                "ip": "1.1.1.1",
                                "port": 51413,
                                "client": "qBittorrent/5.0.0",
                                "progress": 1.0,
                                "dl_speed": 0,
                                "up_speed": 4096,
                                "downloaded": 0,
                                "uploaded": 4096,
                                "flags": "U",
                                "connection": "BT",
                                "country_code": "AU"
                            }
                        }
                    }))
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            allowed_write_categories: Vec::new(),
            audit_concurrency: 4,
        })
        .unwrap();

        let batches = client.list_all_peers_impl().await.unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(
            seen_filters.lock().unwrap().as_slice(),
            &[Some("active".to_string())]
        );
    }
}
