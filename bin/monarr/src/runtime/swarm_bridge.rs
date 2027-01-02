//! Runtime bridge binding `monarr_swarm::SwarmModule` to `monarr-indexers`,
//! `monarr-web` Torznab routes, and the `CancellationToken`-scoped `FileImported`
//! auto-ingest listener.

#[path = "swarm_bridge/backfill.rs"]
pub(crate) mod backfill;
#[path = "swarm_bridge/season.rs"]
mod season;

#[cfg(feature = "indexers")]
use chrono::DateTime;
use chrono::Utc;
use monarr_core::arr::NotificationSeverity;
use monarr_core::events::SwarmAlertTier;
use monarr_core::{EventBus, MonarrError, MonarrEvent, Result, SecretString, SecretVault};
use monarr_db::Database;
#[cfg(any(feature = "indexers", feature = "web"))]
use monarr_swarm::catalog::CatalogSearchHit;
#[cfg(any(test, feature = "indexers", feature = "web"))]
use monarr_swarm::catalog::{CatalogQuery, SwarmCatalogEngine};
use monarr_swarm::SwarmModule;
#[cfg(any(feature = "indexers", feature = "web"))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(any(feature = "indexers", feature = "web"))]
use std::sync::Mutex as StdMutex;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

#[cfg(any(feature = "indexers", feature = "web"))]
const MAX_CATALOG_QUERY_LIMIT: usize = 250;
const NODE_KEY_VAULT_SLOT: &str = "swarm.node_ed25519_pkcs8";

#[cfg(any(feature = "indexers", feature = "web"))]
#[derive(Debug, Clone)]
struct ActiveReleaseRow {
    info_hash_v1: String,
    #[cfg(feature = "indexers")]
    info_hash_v2: Option<String>,
    raw_info_sha256: String,
    title: String,
    #[cfg(feature = "indexers")]
    category: u32,
    total_bytes: u64,
    seeders: u32,
    leechers: u32,
    is_freeleech: bool,
    bounty_multiplier: f64,
    published_at: String,
    #[cfg(feature = "indexers")]
    imdb_id: Option<String>,
    #[cfg(feature = "indexers")]
    tmdb_id: Option<u64>,
    #[cfg(feature = "indexers")]
    tvdb_id: Option<u64>,
    #[cfg(feature = "indexers")]
    uploader_id: Option<String>,
}

#[cfg(any(feature = "indexers", feature = "web"))]
#[derive(Debug, Clone, Default)]
struct ActiveReleaseFilter {
    q: Option<String>,
    imdb_id: Option<String>,
    tmdb_id: Option<u64>,
    tvdb_id: Option<u64>,
    season: Option<u32>,
    episode: Option<u32>,
    prefer_season_pack: bool,
    categories: Vec<u32>,
    limit: usize,
    offset: usize,
}

/// Concrete runtime adapter implementing both `SwarmCatalogProvider` (for `IndexerHub`)
/// and `SwarmTorznabProvider` (for `/torznab/swarm/api` and `/torznab/swarm/download/{token}`).
///
/// Fails closed whenever `!module.config().enabled` or the isolated `swarm-data/`
/// backend is not open. Queries strictly return `quarantined_state = 'active'` rows
/// with zero tracker passkeys or external URLs.
#[cfg(any(feature = "indexers", feature = "web"))]
pub(crate) struct SwarmCatalogRuntimeAdapter {
    module: Arc<SwarmModule>,
    open_flag: AtomicBool,
    last_log_seq: AtomicU64,
    last_synced_at: StdMutex<Option<String>>,
}

#[cfg(any(feature = "indexers", feature = "web"))]
impl SwarmCatalogRuntimeAdapter {
    pub(crate) fn new(module: Arc<SwarmModule>, initially_open: bool) -> Self {
        let enabled_open = module.config().enabled && initially_open;
        Self {
            module,
            open_flag: AtomicBool::new(enabled_open),
            last_log_seq: AtomicU64::new(0),
            last_synced_at: StdMutex::new(None),
        }
    }

    pub(crate) async fn refresh_status(&self) {
        match self.module.catalog_status().await {
            Ok((open, log_seq, synced_at)) => {
                self.open_flag
                    .store(self.module.config().enabled && open, Ordering::Release);
                self.last_log_seq.store(log_seq, Ordering::Release);
                *self
                    .last_synced_at
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = synced_at;
            }
            Err(err) => {
                self.open_flag.store(false, Ordering::Release);
                debug!(error = %err, "swarm catalog status refresh failed; staying fail-closed");
            }
        }
    }

    fn enabled_cached(&self) -> bool {
        self.module.config().enabled && self.open_flag.load(Ordering::Acquire)
    }

    async fn query_active_releases(
        &self,
        filter: ActiveReleaseFilter,
    ) -> Result<Vec<ActiveReleaseRow>> {
        if !self.module.config().enabled {
            self.open_flag.store(false, Ordering::Release);
            return Err(MonarrError::ModuleUnavailable(
                "Monarr Mycelium swarm catalog is disabled".into(),
            ));
        }
        let Some(backend) = self.module.backend_if_open().await else {
            self.open_flag.store(false, Ordering::Release);
            return Err(MonarrError::ModuleUnavailable(
                "Monarr Mycelium swarm catalog is not open".into(),
            ));
        };
        self.open_flag.store(true, Ordering::Release);

        let limit = filter.limit.clamp(1, MAX_CATALOG_QUERY_LIMIT);
        let offset = filter.offset.min(100_000);
        let catalog = SwarmCatalogEngine::from_db_with_cache_limit(
            backend.catalog_db().clone(),
            self.module.config().catalog_cache_max_bytes,
        );

        let single_cat = if filter.categories.len() == 1 {
            Some(filter.categories[0])
        } else {
            None
        };
        let fetch_limit = if filter.categories.len() > 1 {
            MAX_CATALOG_QUERY_LIMIT
        } else {
            limit
        };
        let fetch_offset = if filter.categories.len() > 1 {
            0
        } else {
            offset
        };

        let hits: Vec<CatalogSearchHit> = catalog
            .search(CatalogQuery {
                fts: filter
                    .q
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                imdb_id: filter.imdb_id.clone(),
                tmdb_id: filter.tmdb_id,
                tvdb_id: filter.tvdb_id,
                season: filter.season,
                episode: filter.episode,
                prefer_season_pack: filter.prefer_season_pack,
                category: single_cat,
                media_kind: None,
                resolution: None,
                hdr_format: None,
                video_codec: None,
                audio_codec: None,
                rescue_only: false,
                min_bounty: None,
                include_quarantined: false,
                limit: fetch_limit,
                offset: fetch_offset,
            })
            .await?;

        let mut rows: Vec<ActiveReleaseRow> = hits
            .into_iter()
            .filter(|h| h.quarantined_state == "active" && is_valid_sha256_hex(&h.raw_info_sha256))
            .filter(|h| {
                filter.categories.len() <= 1
                    || filter.categories.iter().any(|&cat| {
                        if cat % 1000 == 0 {
                            h.category >= cat && h.category < cat.saturating_add(1000)
                        } else {
                            h.category == cat
                        }
                    })
            })
            .map(|h| ActiveReleaseRow {
                info_hash_v1: h.info_hash_v1,
                #[cfg(feature = "indexers")]
                info_hash_v2: (!h.info_hash_v2.is_empty()).then_some(h.info_hash_v2),
                raw_info_sha256: h.raw_info_sha256,
                title: h.title,
                #[cfg(feature = "indexers")]
                category: h.category,
                total_bytes: h.total_bytes,
                seeders: h.seeders_est,
                leechers: h.leechers_est,
                is_freeleech: h.is_freeleech,
                bounty_multiplier: h.bounty_multiplier,
                published_at: h.published_at,
                #[cfg(feature = "indexers")]
                imdb_id: h.imdb_id,
                #[cfg(feature = "indexers")]
                tmdb_id: h.tmdb_id,
                #[cfg(feature = "indexers")]
                tvdb_id: h.tvdb_id,
                #[cfg(feature = "indexers")]
                uploader_id: (!h.uploader_id.is_empty()).then_some(h.uploader_id),
            })
            .collect();

        if filter.categories.len() > 1 {
            if offset >= rows.len() {
                return Ok(Vec::new());
            }
            rows = rows.into_iter().skip(offset).take(limit).collect();
        }
        Ok(rows)
    }

    async fn fetch_active_torrent_checked(&self, raw_info_sha256: &str) -> Result<Vec<u8>> {
        if !self.module.config().enabled {
            self.open_flag.store(false, Ordering::Release);
            return Err(MonarrError::ModuleUnavailable(
                "Monarr Mycelium swarm catalog is disabled".into(),
            ));
        }
        if self.module.backend_if_open().await.is_none() {
            self.open_flag.store(false, Ordering::Release);
            return Err(MonarrError::ModuleUnavailable(
                "Monarr Mycelium swarm catalog is not open".into(),
            ));
        }
        self.open_flag.store(true, Ordering::Release);
        self.module.fetch_active_torrent(raw_info_sha256).await
    }
}

#[cfg(any(feature = "indexers", feature = "web"))]
fn is_valid_sha256_hex(raw: &str) -> bool {
    raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(feature = "indexers")]
#[async_trait::async_trait]
impl monarr_indexers::swarm::SwarmCatalogProvider for SwarmCatalogRuntimeAdapter {
    async fn search(
        &self,
        query: &monarr_core::SearchQuery,
    ) -> Result<Vec<monarr_indexers::swarm::SwarmCatalogEntry>> {
        let rows = self
            .query_active_releases(ActiveReleaseFilter {
                q: query.text.clone(),
                imdb_id: query.imdb_id.clone(),
                tmdb_id: query.tmdb_id,
                tvdb_id: query.tvdb_id,
                season: query.season,
                episode: query.episode,
                prefer_season_pack: query.season_pack == Some(true),
                categories: query.categories.clone(),
                limit: query.limit.unwrap_or(100),
                offset: 0,
            })
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let published_at = DateTime::parse_from_rfc3339(&r.published_at)
                    .ok()
                    .map(|dt| dt.with_timezone(&Utc));
                let upload_factor = if r.bounty_multiplier.is_finite() && r.bounty_multiplier > 0.0
                {
                    r.bounty_multiplier
                } else {
                    1.0
                };
                monarr_indexers::swarm::SwarmCatalogEntry {
                    info_hash_v1: r.info_hash_v1,
                    info_hash_v2: r.info_hash_v2,
                    raw_info_sha256: r.raw_info_sha256,
                    title: r.title,
                    size_bytes: r.total_bytes,
                    seeders: Some(r.seeders),
                    leechers: Some(r.leechers),
                    is_freeleech: r.is_freeleech,
                    bounty_multiplier: upload_factor,
                    published_at,
                    categories: if r.category > 0 {
                        vec![r.category]
                    } else {
                        Vec::new()
                    },
                    imdb_id: r.imdb_id,
                    tmdb_id: r.tmdb_id,
                    tvdb_id: r.tvdb_id,
                    quarantined_state: "active".to_string(),
                    uploader_id: r.uploader_id,
                }
            })
            .collect())
    }

    async fn fetch_torrent(&self, raw_info_sha256: &str) -> Result<Vec<u8>> {
        self.fetch_active_torrent_checked(raw_info_sha256).await
    }

    fn status(&self) -> monarr_indexers::swarm::SwarmCatalogStatus {
        let enabled = self.enabled_cached();
        let last_synced_at = self
            .last_synced_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        monarr_indexers::swarm::SwarmCatalogStatus {
            enabled,
            log_seq: self.last_log_seq.load(Ordering::Acquire),
            last_synced_at,
            detail: if enabled { "ok" } else { "disabled" }.to_string(),
        }
    }
}

#[cfg(feature = "web")]
#[async_trait::async_trait]
impl monarr_web::prowlarr_routes::parity_ext::SwarmTorznabProvider for SwarmCatalogRuntimeAdapter {
    fn is_enabled(&self) -> bool {
        self.enabled_cached()
    }

    async fn search(
        &self,
        query: &monarr_web::prowlarr_routes::parity_ext::SwarmTorznabQuery,
    ) -> Result<Vec<monarr_web::prowlarr_routes::parity_ext::SwarmTorznabItem>> {
        let rows = self
            .query_active_releases(ActiveReleaseFilter {
                q: query.q.clone(),
                imdb_id: query.imdb_id.clone(),
                tmdb_id: query.tmdb_id,
                tvdb_id: query.tvdb_id,
                season: query.season,
                episode: query.episode,
                prefer_season_pack: false,
                categories: query.categories.clone(),
                limit: query.limit,
                offset: query.offset,
            })
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let upload_factor = if r.bounty_multiplier.is_finite() && r.bounty_multiplier > 0.0
                {
                    r.bounty_multiplier
                } else {
                    1.0
                };
                monarr_web::prowlarr_routes::parity_ext::SwarmTorznabItem {
                    info_hash_v1: r.info_hash_v1,
                    raw_info_sha256: r.raw_info_sha256,
                    title: r.title,
                    size_bytes: r.total_bytes,
                    seeders: Some(r.seeders),
                    leechers: Some(r.leechers),
                    is_freeleech: r.is_freeleech,
                    upload_volume_factor: upload_factor,
                    published_at: Some(r.published_at),
                    quarantined_state: "active".to_string(),
                }
            })
            .collect())
    }

    async fn fetch_torrent(&self, raw_info_sha256: &str) -> Result<Vec<u8>> {
        self.fetch_active_torrent_checked(raw_info_sha256).await
    }
}

fn is_circuit_breaker_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("circuit breaker")
        || lower.contains("circuit_breaker")
        || lower.contains("paused")
        || lower.contains("tripped")
}

fn sanitize_swarm_alert_summary(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let lower = cleaned.to_ascii_lowercase();
    for secret_marker in [
        "svch1.", "cap1.", "scap1.", "mbx1.", "passkey", "apikey", "bearer ",
    ] {
        if lower.contains(secret_marker) {
            return "Mycelium auto-ingest paused by circuit breaker; review the Mycelium Ingest Policy panel.".to_string();
        }
    }
    let compact = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        "Mycelium auto-ingest paused by circuit breaker.".to_string()
    } else {
        compact.chars().take(240).collect()
    }
}

async fn handle_imported_file(
    swarm: &SwarmModule,
    db: &Database,
    vault: &SecretVault,
    events: &EventBus,
    media_file_id: &str,
) {
    if !swarm.config().enabled {
        return;
    }
    let candidates = match db
        .ingest_preview_candidates(Some(media_file_id.to_string()))
        .await
    {
        Ok(c) => c,
        Err(err) => {
            warn!(error = %err, "failed loading ingest candidate provenance for auto-ingest");
            return;
        }
    };
    if candidates.is_empty() {
        return;
    }
    let node_key: Option<SecretString> = match db.get_vault_secret_blob(NODE_KEY_VAULT_SLOT).await {
        Ok(Some(blob)) => match vault.open(NODE_KEY_VAULT_SLOT, &blob.ciphertext, &blob.nonce) {
            Ok(secret) => Some(secret),
            Err(err) => {
                warn!(error = %err, "failed opening swarm node key from vault");
                None
            }
        },
        Ok(None) => None,
        Err(err) => {
            warn!(error = %err, "failed reading swarm node key from vault");
            None
        }
    };
    for candidate in candidates {
        let candidate = match season::group(db, candidate).await {
            Ok(Some(row)) => row,
            Ok(None) => continue,
            Err(err) => {
                warn!(error = %err, "Mycelium season lookup deferred");
                continue;
            }
        };
        match swarm
            .auto_ingest_candidate(candidate, node_key.as_ref())
            .await
        {
            Ok(Some(info_hash)) => {
                debug!(info_hash = %info_hash, "swarm auto-ingest completed");
            }
            Ok(None) => {}
            Err(err) => {
                let msg = err.to_string();
                if is_circuit_breaker_error(&msg) {
                    let summary = sanitize_swarm_alert_summary(&msg);
                    warn!(summary = %summary, "swarm auto-ingest circuit breaker active");
                    events.publish(MonarrEvent::SwarmAlert {
                        tier: SwarmAlertTier::Urgent,
                        severity: NotificationSeverity::Warning,
                        category: "auto_ingest_circuit_breaker".to_string(),
                        title: "Mycelium auto-ingest paused".to_string(),
                        message: summary,
                        info_hash: None,
                        dedup_key: Some("swarm:auto_ingest:circuit_breaker".to_string()),
                        at: Utc::now(),
                    });
                } else {
                    debug!(error = %sanitize_swarm_alert_summary(&msg), "swarm auto-ingest skipped");
                }
            }
        }
    }
}

/// Spawn the `CancellationToken`-scoped listener forwarding `FileImported` events
/// into `SwarmModule::auto_ingest_candidate`. Default policy is fail-closed (`auto_publish_enabled = false`).
pub(crate) fn spawn_auto_ingest_listener(
    swarm: Arc<SwarmModule>,
    db: Database,
    vault: SecretVault,
    events: EventBus,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut rx = events.subscribe();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                recv = rx.recv() => {
                    match recv {
                        Ok(MonarrEvent::FileImported { media_file_id: Some(id), .. }) => {
                            handle_imported_file(&swarm, &db, &vault, &events, &id).await;
                        }
                        Ok(_) => {}
                        Err(RecvError::Lagged(skipped)) => {
                            warn!(skipped, "swarm auto-ingest listener lagged on EventBus");
                        }
                        Err(RecvError::Closed) => break,
                    }
                }
            }
        }
    })
}

#[cfg(all(test, feature = "indexers", feature = "media-tv"))]
async fn open_vault_slot(db: &Database, vault: &SecretVault, slot: &str) -> Option<SecretString> {
    match db.get_vault_secret_blob(slot).await {
        Ok(Some(blob)) => match vault.open(slot, &blob.ciphertext, &blob.nonce) {
            Ok(secret) => Some(secret),
            Err(err) => {
                warn!(slot, error = %err, "failed opening swarm secret from vault");
                None
            }
        },
        Ok(None) => None,
        Err(err) => {
            warn!(slot, error = %err, "failed reading swarm secret from vault");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "indexers")]
    mod library_backfill;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine as _};
    use chrono::Duration as ChronoDuration;
    use monarr_core::MediaKind;
    #[cfg(feature = "indexers")]
    use monarr_core::SearchQuery;
    use monarr_swarm::SwarmConfig;
    #[cfg(all(feature = "indexers", feature = "web"))]
    use monarr_swarm::{CatalogFileInput, CatalogReleaseInput};
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::json;
    use std::path::Path;
    use std::time::Duration;
    use tempfile::TempDir;
    use uuid::Uuid;

    #[cfg(all(feature = "indexers", feature = "web"))]
    fn sample_release(
        seq: i64,
        byte: u8,
        title: &str,
        quarantined: &str,
    ) -> (CatalogReleaseInput, String) {
        let h1 = hex::encode([byte; 20]);
        let h2 = hex::encode([byte; 32]);
        let raw_sha = hex::encode([byte.wrapping_add(0x11); 32]);
        let input = CatalogReleaseInput {
            info_hash_v1: h1,
            info_hash_v2: h2,
            raw_info_sha256: raw_sha.clone(),
            log_seq: seq,
            title: title.to_string(),
            clean_title: title.to_lowercase(),
            category: 2040,
            media_kind: "movie".to_string(),
            imdb_id: Some("tt1234567".to_string()),
            tmdb_id: Some(42),
            tvdb_id: None,
            season: None,
            episode: None,
            year: Some(2026),
            resolution: Some("2160p".to_string()),
            video_codec: Some("hevc".to_string()),
            hdr_format: Some("dv".to_string()),
            audio_codec: Some("truehd".to_string()),
            audio_channels: Some("7.1".to_string()),
            edition: None,
            release_group: Some("MYC".to_string()),
            tags_text: quarantined.to_string(),
            total_bytes: 1_048_576,
            piece_length: 16_384,
            file_count: 1,
            uploader_id: "member-test".to_string(),
            published_at: "2026-12-20T00:00:00Z".to_string(),
            manifest_json: "{}".to_string(),
            publisher_sig_b64: "sig".to_string(),
            files: vec![CatalogFileInput {
                pieces_root_hex: hex::encode([byte.wrapping_add(0x22); 32]),
                file_index: 0,
                rel_path: "movie.mkv".to_string(),
                length_bytes: 1_048_576,
            }],
        };
        (input, raw_sha)
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_imported_movie(
        db: &Database,
        catalog_id: &str,
        file_id: &str,
        movie_path: &Path,
        size_bytes: i64,
        info_hash: &str,
        backend: &str,
        is_private: bool,
        tracker_domain: Option<&str>,
    ) {
        let now = Utc::now().to_rfc3339();
        let catalog_id_s = catalog_id.to_string();
        let file_id_s = file_id.to_string();
        let path_s = movie_path.to_string_lossy().into_owned();
        let root_s = movie_path.parent().unwrap().to_string_lossy().into_owned();
        let hash_s = info_hash.to_ascii_lowercase();
        let backend_s = backend.to_string();
        let domain_s = tracker_domain.map(str::to_string);
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items(id, kind, title, year, root_path, status, metadata_json, created_at, updated_at) \
                 VALUES (?1, 'movie', 'Harbor Drift', 2026, ?2, 'available', '{}', ?3, ?3)",
                monarr_db::rusqlite::params![catalog_id_s, root_s, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO transfers(info_hash, name, backend, state, is_private, tracker_domain, save_path, total_bytes, tags_json, added_at, updated_at) \
                 VALUES (?1, 'Harbor.Drift.2026', ?2, 'seeding', ?3, ?4, ?5, ?6, '[\"secret-tag-canary\"]', ?7, ?7)",
                monarr_db::rusqlite::params![
                    hash_s,
                    backend_s,
                    i64::from(is_private),
                    domain_s,
                    root_s,
                    size_bytes,
                    now
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files(id, catalog_item_id, path, size_bytes, source_info_hash, imported_at, superseded) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
                monarr_db::rusqlite::params![file_id_s, catalog_id_s, path_s, size_bytes, hash_s, now],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    }

    fn gen_ed25519() -> (Ed25519KeyPair, Vec<u8>, String) {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let der = pkcs8.as_ref().to_vec();
        let kp = Ed25519KeyPair::from_pkcs8(&der).unwrap();
        let pub_b64 = B64URL.encode(kp.public_key().as_ref());
        (kp, der, pub_b64)
    }

    fn sign_envelope(
        kp: &Ed25519KeyPair,
        pub_b64: &str,
        domain_tag: &str,
        swarm_id_hex: &str,
        payload: serde_json::Value,
    ) -> serde_json::Value {
        let transcript = serde_json::to_vec(&json!([
            "monarr.swarm.sig.v1",
            1u32,
            "ed25519-v1",
            domain_tag,
            swarm_id_hex,
            payload
        ]))
        .unwrap();
        let sig_b64 = B64URL.encode(kp.sign(&transcript).as_ref());
        json!({
            "proto_epoch": 1u32,
            "alg": "ed25519-v1",
            "domain_tag": domain_tag,
            "swarm_id_hex": swarm_id_hex,
            "signer_pubkey_b64": pub_b64,
            "payload": payload,
            "signature_b64": sig_b64,
        })
    }

    async fn enroll_active_member_and_enable_policy(
        swarm: &SwarmModule,
        db: &Database,
        vault: &SecretVault,
    ) -> (Uuid, monarr_swarm_crypto::SwarmSigningKey) {
        let _backend = swarm.ensure_opened().await.unwrap();
        drop(_backend);
        let swarm_id = hex::encode([0x42u8; 32]);
        let now = Utc::now();
        let sn_issued = now - ChronoDuration::hours(1);
        let sn_expires = sn_issued + ChronoDuration::days(180);
        let commit = hex::encode([0x11u8; 32]);
        let x25519_b64 = B64URL.encode([0x55u8; 32]);

        let mut sn_kps = Vec::new();
        let mut sn_certs = Vec::new();
        for _ in 0..4 {
            let (kp, _der, pub_b64) = gen_ed25519();
            let cert_id = Uuid::new_v4();
            let cert = json!({
                "cert_id": cert_id,
                "tree_depth": 0,
                "cluster_anchor_cert_id": cert_id,
                "lineage_path": [],
                "ed25519_pubkey_b64": pub_b64,
                "sn_x25519_pubkey_b64": x25519_b64,
                "capmail_commitment": commit,
                "invite_quota": 5,
                "issued_at": sn_issued,
                "expires_at": sn_expires,
            });
            sn_kps.push((kp, pub_b64, cert_id));
            sn_certs.push(cert);
        }

        let (member_kp, member_der, member_pub) = gen_ed25519();
        let member_id = Uuid::new_v4();
        let anchor_id = sn_kps[0].2;
        let lease_id = Uuid::new_v4();
        let m_issued = now - ChronoDuration::minutes(5);
        let m_expires = m_issued + ChronoDuration::days(30);
        let l_expires = now + ChronoDuration::hours(6);

        let member_signing_bytes = serde_json::to_vec(&json!([
            "monarr.swarm.sig.v1",
            1u32,
            "ed25519-v1",
            "monarr.swarm.member_cert.v1",
            swarm_id,
            member_id,
            1u8,
            anchor_id,
            anchor_id,
            [anchor_id],
            member_pub,
            commit,
            true,
            2u32,
            m_issued,
            m_expires
        ]))
        .unwrap();
        let witness_sigs: Vec<serde_json::Value> = sn_kps[1..4]
            .iter()
            .map(|(kp, _pk, sid)| {
                json!({
                    "signer_cert_id": sid,
                    "alg": "ed25519-v1",
                    "signature_b64": B64URL.encode(kp.sign(&member_signing_bytes).as_ref()),
                })
            })
            .collect();
        let member_cert = json!({
            "cert_id": member_id,
            "tree_depth": 1,
            "cluster_anchor_cert_id": anchor_id,
            "parent_id": anchor_id,
            "lineage_path": [anchor_id],
            "member_ed25519_pubkey_b64": member_pub,
            "capmail_commitment": commit,
            "can_invite": true,
            "invite_quota": 2,
            "issued_at": m_issued,
            "expires_at": m_expires,
            "witness_sigs": witness_sigs,
        });

        let subnet = json!({ "V4": [1, 2, 3] });
        let att_payload = json!({
            "lease_id": lease_id,
            "member_cert_id": member_id,
            "subnet": subnet,
        });
        let attestations: Vec<serde_json::Value> = sn_kps[1..3]
            .iter()
            .map(|(kp, pk, _)| {
                sign_envelope(
                    kp,
                    pk,
                    "monarr.swarm.subnet_attestation.v1",
                    &swarm_id,
                    att_payload.clone(),
                )
            })
            .collect();

        let policy_json = json!({
            "auto_publish_enabled": true,
            "auto_cross_seed_enabled": true,
            "allowed_source_backends": ["usenet","qbittorrent"],
            "allowed_media_kinds": ["movie", "tv"],
            "require_probe_ok": false,
            "min_height_px": null,
            "allowed_tags": null,
            "max_auto_publishes_per_hour": 10,
            "circuit_breaker_paused_reason": null
        })
        .to_string();

        let member_cert_s = member_cert.to_string();
        let subnet_s = subnet.to_string();
        let roster_s = serde_json::to_string(&sn_certs).unwrap();
        let caps_s = json!({ "subnet_attestations": attestations }).to_string();
        let member_id_s = member_id.to_string();
        let anchor_id_s = anchor_id.to_string();
        let lease_id_s = lease_id.to_string();
        let now_s = now.to_rfc3339();
        let m_issued_s = m_issued.to_rfc3339();
        let l_expires_s = l_expires.to_rfc3339();
        let root_pub = sn_kps[0].1.clone();
        let swarm_id_c = swarm_id.clone();
        let member_pub_c = member_pub.clone();

        let _ = swarm.ensure_opened().await.unwrap();
        swarm.shutdown_graceful(Duration::from_secs(2)).await;
        {
            let conn =
                monarr_db::rusqlite::Connection::open(swarm.paths().swarm_db_path()).unwrap();
            conn.busy_timeout(Duration::from_secs(5)).unwrap();
            conn.execute(
                "UPDATE swarm_controls SET cryo = 0, policy_json = ?1, member_cert_json = ?2, subnet_json = ?3 WHERE singleton = 1",
                monarr_db::rusqlite::params![policy_json, member_cert_s, subnet_s],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO swarm_identity(singleton, swarm_id, member_id, node_pubkey_b64, role, sponsor_cert_id, tree_depth, cluster_supernode_id, min_protocol_version, updated_at) \
                 VALUES (1, ?1, ?2, ?3, 'member', ?4, 1, ?4, '1.0', ?5)",
                monarr_db::rusqlite::params![swarm_id_c, member_id_s, member_pub_c, anchor_id_s, now_s],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO swarm_governance_epochs(epoch_num, checkpoint_sha256, root_pubkey_b64, min_protocol_version, supernode_roster_json, signed_blob, verified_at) \
                 VALUES (1, ?1, ?2, '1.0', ?3, X'00', ?4)",
                monarr_db::rusqlite::params![hex::encode([0x99u8; 32]), root_pub, roster_s, now_s],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO swarm_standing_leases(lease_id, member_id, standing, capabilities_json, witness_sigs_json, raw_token, issued_at, expires_at) \
                 VALUES (?1, ?2, 'ACTIVE', ?3, '[]', 'scap1.test', ?4, ?5)",
                monarr_db::rusqlite::params![lease_id_s, member_id_s, caps_s, m_issued_s, l_expires_s],
            )
            .unwrap();
        }
        let _ = swarm.ensure_opened().await.unwrap();

        let _ = member_kp;
        let encoded_key = base64::engine::general_purpose::STANDARD.encode(&member_der);
        let (ciphertext, nonce) = vault.seal(NODE_KEY_VAULT_SLOT, &encoded_key).unwrap();
        db.upsert_vault_secret(
            NODE_KEY_VAULT_SLOT,
            &ciphertext,
            &nonce,
            "Swarm Node Ed25519 Key",
            "ed25519",
        )
        .await
        .unwrap();
        (
            member_id,
            monarr_swarm_crypto::SwarmSigningKey::from_pkcs8_der(member_der.into()).unwrap(),
        )
    }

    #[cfg(all(feature = "indexers", feature = "web"))]
    #[tokio::test]
    async fn enabled_search_torznab_xml_download_excludes_quarantined_and_disabled_returns_503() {
        use monarr_core::IndexerClient;
        use monarr_indexers::swarm::SwarmIndexer;
        use monarr_web::prowlarr_routes::parity_ext::SwarmTorznabProvider;
        use monarr_web::{WebAppState, WebServerModule};

        let tmp = TempDir::new().unwrap();
        let events = EventBus::default();

        // 1. Disabled adapter fails closed (503 on Torznab + ModuleUnavailable on SwarmIndexer).
        let disabled_mod = Arc::new(SwarmModule::new(
            SwarmConfig {
                enabled: false,
                data_dir: tmp.path().join("disabled-swarm"),
                ..SwarmConfig::default()
            },
            events.clone(),
        ));
        let disabled_adapter = Arc::new(SwarmCatalogRuntimeAdapter::new(disabled_mod, false));
        assert!(!disabled_adapter.is_enabled());
        let disabled_idx = SwarmIndexer::new(
            "swarm",
            "Mycelium",
            Arc::clone(&disabled_adapter) as Arc<dyn monarr_indexers::swarm::SwarmCatalogProvider>,
        );
        assert!(disabled_idx.search(&SearchQuery::default()).await.is_err());

        let mut rt_cfg = monarr_core::MonarrConfig::default();
        rt_cfg.general.data_dir = tmp.path().to_path_buf();
        rt_cfg.general.db_path = Some(tmp.path().join("monarr.db"));
        rt_cfg.web.auth_token = Some(SecretString::new("e2e-swarm-key"));
        rt_cfg.web.enable_torznab_proxy = true;
        let rt = crate::runtime::MonarrRuntime::build(rt_cfg.clone())
            .await
            .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let port_off = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut cfg_off = rt_cfg.web.clone();
        cfg_off.bind_addr = format!("127.0.0.1:{port_off}");
        let web_off = WebServerModule::with_live_config(
            WebAppState {
                cfg: cfg_off,
                control: rt.clone(),
                mcp: None,
                events: events.clone(),
            },
            None,
            Arc::clone(&rt.live_web_cfg),
        )
        .with_swarm_torznab_provider(Some(
            Arc::clone(&disabled_adapter) as Arc<dyn SwarmTorznabProvider>
        ));
        let cancel_off = CancellationToken::new();
        let c_off = cancel_off.clone();
        let srv_off = tokio::spawn(async move {
            let _ = monarr_core::Module::run(&web_off, c_off).await;
        });
        for _ in 0..40 {
            if client
                .get(format!("http://127.0.0.1:{port_off}/healthz"))
                .send()
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let resp_503 = client
            .get(format!(
                "http://127.0.0.1:{port_off}/torznab/swarm/api?t=search&q=Release&apikey=e2e-swarm-key"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(resp_503.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
        cancel_off.cancel();
        let _ = srv_off.await;

        // 2. Enabled adapter returns active release only, excludes quarantined/tombstoned, serves torrent bytes.
        let enabled_mod = Arc::new(SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().join("enabled-swarm"),
                ..SwarmConfig::default()
            },
            events.clone(),
        ));
        let backend = enabled_mod.ensure_opened().await.unwrap();
        let (mut active_in, _) = sample_release(1, 0xA1, "Clean Release 2026 2160p", "active");
        let (quar_in, quar_sha) =
            sample_release(2, 0xB2, "Quarantined Release 2026", "soft_quarantined");
        let (tomb_in, _tomb_sha) = sample_release(3, 0xC3, "Tombstoned Release 2026", "tombstoned");
        let video = tmp.path().join("clean.mkv");
        std::fs::write(&video, vec![0x77; 32768]).unwrap();
        let built =
            monarr_maker::build_swarm_torrent(video, "1234567890abcdef", "Monarr-Swarm/1.0".into())
                .unwrap();
        let torrent_bytes = built.bytes;
        let active_sha = built.metainfo.info_hash_v2_hex.unwrap();
        active_in.info_hash_v1 = built.metainfo.info_hash_v1_hex;
        active_in.info_hash_v2 = active_sha.clone();
        active_in.raw_info_sha256 = active_sha.clone();
        let active_h1 = active_in.info_hash_v1.clone();
        let quar_h1 = quar_in.info_hash_v1.clone();
        let tomb_h1 = tomb_in.info_hash_v1.clone();
        backend
            .catalog_db()
            .upsert_release(active_in)
            .await
            .unwrap();
        backend.catalog_db().upsert_release(quar_in).await.unwrap();
        backend.catalog_db().upsert_release(tomb_in).await.unwrap();

        backend
            .catalog_db()
            .put_cached_torrent(active_sha.clone(), torrent_bytes.clone(), None)
            .await
            .unwrap();
        drop(backend);
        enabled_mod.shutdown_graceful(Duration::from_secs(2)).await;
        {
            let conn = monarr_db::rusqlite::Connection::open(enabled_mod.paths().catalog_db_path())
                .unwrap();
            conn.busy_timeout(Duration::from_secs(5)).unwrap();
            conn.execute(
                "UPDATE catalog_releases SET quarantined_state = 'soft_quarantined' WHERE info_hash_v1 = ?1",
                [quar_h1],
            )
            .unwrap();
            conn.execute(
                "UPDATE catalog_releases SET quarantined_state = 'tombstoned' WHERE info_hash_v1 = ?1",
                [tomb_h1],
            )
            .unwrap();
        }
        let _ = enabled_mod.ensure_opened().await.unwrap();

        let adapter = Arc::new(SwarmCatalogRuntimeAdapter::new(enabled_mod, true));
        adapter.refresh_status().await;
        assert!(adapter.is_enabled());

        let idx = SwarmIndexer::new(
            "swarm",
            "Mycelium",
            Arc::clone(&adapter) as Arc<dyn monarr_indexers::swarm::SwarmCatalogProvider>,
        );
        let hits = idx
            .search(&SearchQuery {
                text: Some("Release".into()),
                ..SearchQuery::default()
            })
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].info_hash.as_deref(), Some(active_h1.as_str()));
        assert!(hits[0]
            .download_url
            .starts_with("monarr-swarm+https://swarm.local/manifests/"));
        assert!(!hits[0].download_url.contains("passkey"));
        assert!(adapter
            .fetch_active_torrent_checked(&quar_sha)
            .await
            .is_err());

        let port_on = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut cfg_on = rt_cfg.web.clone();
        cfg_on.bind_addr = format!("127.0.0.1:{port_on}");
        let web_on = WebServerModule::with_live_config(
            WebAppState {
                cfg: cfg_on,
                control: rt,
                mcp: None,
                events,
            },
            None,
            Arc::new(tokio::sync::RwLock::new(rt_cfg.web)),
        )
        .with_swarm_torznab_provider(Some(Arc::clone(&adapter) as Arc<dyn SwarmTorznabProvider>));
        let cancel_on = CancellationToken::new();
        let c_on = cancel_on.clone();
        let srv_on = tokio::spawn(async move {
            let _ = monarr_core::Module::run(&web_on, c_on).await;
        });
        for _ in 0..40 {
            if client
                .get(format!("http://127.0.0.1:{port_on}/healthz"))
                .send()
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let xml_resp = client
            .get(format!(
                "http://127.0.0.1:{port_on}/torznab/swarm/api?t=search&q=Release&apikey=e2e-swarm-key"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(xml_resp.status(), reqwest::StatusCode::OK);
        let xml = xml_resp.text().await.unwrap();
        assert!(xml.contains("Clean Release 2026 2160p"), "{xml}");
        assert!(!xml.contains("Quarantined"));
        assert!(!xml.contains("Tombstoned"));
        assert!(!xml.contains("passkey"));
        assert!(!xml.contains("apikey"));

        let tok = xml
            .split_once("/torznab/swarm/download/")
            .unwrap()
            .1
            .split(['<', '"'])
            .next()
            .unwrap();
        let dl_resp = client
            .get(format!(
                "http://127.0.0.1:{port_on}/torznab/swarm/download/{tok}?apikey=e2e-swarm-key"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(dl_resp.status(), reqwest::StatusCode::OK);
        assert_eq!(
            dl_resp.bytes().await.unwrap().as_ref(),
            torrent_bytes.as_slice()
        );

        cancel_on.cancel();
        let _ = srv_on.await;
    }

    #[tokio::test]
    async fn file_imported_with_default_off_policy_is_noop() {
        let tmp = TempDir::new().unwrap();
        let db = Database::open(&tmp.path().join("monarr.db")).unwrap();
        let vault = SecretVault::ephemeral();
        let events = EventBus::default();
        let swarm = Arc::new(SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().join("swarm-data"),
                ..SwarmConfig::default()
            },
            events.clone(),
        ));
        let backend = swarm.ensure_opened().await.unwrap();

        let lib_dir = tmp.path().join("library");
        std::fs::create_dir_all(&lib_dir).unwrap();
        let movie = lib_dir.join("harbor.mkv");
        std::fs::write(&movie, vec![0x5Au8; 32 * 1024]).unwrap();
        seed_imported_movie(
            &db,
            "cat-1",
            "mf-1",
            &movie,
            32 * 1024,
            &"a".repeat(40),
            "usenet",
            false,
            None,
        )
        .await;

        let cancel = CancellationToken::new();
        let listener = spawn_auto_ingest_listener(
            Arc::clone(&swarm),
            db.clone(),
            vault.clone(),
            events.clone(),
            cancel.clone(),
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        events.publish(MonarrEvent::FileImported {
            catalog_item_id: "cat-1".into(),
            kind: MediaKind::Movie,
            source_path: movie.clone(),
            dest_path: movie,
            hardlinked: true,
            media_file_id: Some("mf-1".into()),
            is_upgrade: false,
            quality_label: None,
            release_group: None,
            custom_format_score: None,
            season: None,
            episode: None,
            at: Utc::now(),
        });
        tokio::time::sleep(Duration::from_millis(120)).await;
        let hits = SwarmCatalogEngine::from_db_with_cache_limit(
            backend.catalog_db().clone(),
            swarm.config().catalog_cache_max_bytes,
        )
        .search(CatalogQuery {
            fts: None,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            season: None,
            episode: None,
            prefer_season_pack: false,
            category: None,
            media_kind: None,
            resolution: None,
            hdr_format: None,
            video_codec: None,
            audio_codec: None,
            rescue_only: false,
            min_bounty: None,
            include_quarantined: true,
            limit: 10,
            offset: 0,
        })
        .await
        .unwrap();
        assert_eq!(
            hits.len(),
            0,
            "default OFF auto-ingest policy must remain a strict no-op"
        );
        cancel.cancel();
        let _ = listener.await;
    }

    #[tokio::test]
    async fn btn_source_is_blocked_from_auto_ingest() {
        let tmp = TempDir::new().unwrap();
        let db = Database::open(&tmp.path().join("monarr.db")).unwrap();
        let vault = SecretVault::ephemeral();
        let events = EventBus::default();
        let swarm = Arc::new(SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().join("swarm-data"),
                ..SwarmConfig::default()
            },
            events.clone(),
        ));
        enroll_active_member_and_enable_policy(&swarm, &db, &vault).await;
        let backend = swarm.backend_if_open().await.unwrap();

        let lib_dir = tmp.path().join("library");
        std::fs::create_dir_all(&lib_dir).unwrap();
        let movie = lib_dir.join("btn-show.mkv");
        std::fs::write(&movie, vec![0x33u8; 32 * 1024]).unwrap();
        seed_imported_movie(
            &db,
            "cat-btn",
            "mf-btn",
            &movie,
            32 * 1024,
            &"b".repeat(40),
            "qbittorrent",
            true,
            Some("broadcasthe.net"),
        )
        .await;

        let cands = db
            .ingest_preview_candidates(Some("mf-btn".into()))
            .await
            .unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0]["exclusive"], serde_json::json!(true));
        let blob = db
            .get_vault_secret_blob(NODE_KEY_VAULT_SLOT)
            .await
            .unwrap()
            .unwrap();
        let node_key = vault
            .open(NODE_KEY_VAULT_SLOT, &blob.ciphertext, &blob.nonce)
            .unwrap();
        let btn_res = swarm
            .auto_ingest_candidate(cands[0].clone(), Some(&node_key))
            .await
            .expect("valid enrolled member must hit BTN guardrail, not enrollment error");
        assert!(btn_res.is_none(), "BTN-sourced candidate must be blocked");
        handle_imported_file(&swarm, &db, &vault, &events, "mf-btn").await;
        let hits = SwarmCatalogEngine::from_db_with_cache_limit(
            backend.catalog_db().clone(),
            swarm.config().catalog_cache_max_bytes,
        )
        .search(CatalogQuery {
            fts: None,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            season: None,
            episode: None,
            prefer_season_pack: false,
            category: None,
            media_kind: None,
            resolution: None,
            hdr_format: None,
            video_codec: None,
            audio_codec: None,
            rescue_only: false,
            min_bounty: None,
            include_quarantined: true,
            limit: 10,
            offset: 0,
        })
        .await
        .unwrap();
        assert_eq!(
            hits.len(),
            0,
            "BTN-sourced media must never publish to Mycelium"
        );
    }

    #[tokio::test]
    async fn eligible_media_with_policy_on_publishes_and_preserves_original_hardlink() {
        check_import("usenet").await;
    }

    #[cfg(feature = "indexers")]
    #[tokio::test]
    async fn private_qbit_import_seeds_clean_mycelium_release_and_is_searchable() {
        check_import("qbittorrent").await;
    }

    async fn check_import(source: &str) {
        use std::os::unix::fs::MetadataExt;

        let tmp = TempDir::new().unwrap();
        let db = Database::open(&tmp.path().join("monarr.db")).unwrap();
        let vault = SecretVault::ephemeral();
        let events = EventBus::default();
        let swarm = Arc::new(SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().join("swarm-data"),
                ..SwarmConfig::default()
            },
            events.clone(),
        ));
        enroll_active_member_and_enable_policy(&swarm, &db, &vault).await;
        let backend = swarm.backend_if_open().await.unwrap();

        let lib_dir = tmp.path().join("library");
        std::fs::create_dir_all(&lib_dir).unwrap();
        let movie = lib_dir.join("private-canary.mkv");
        let mut payload=hex::decode("1a45dfa38b4282886d6174726f736b6118538067ff1654ae6b96ae948381018685565f565039e088b0820500ba8202d0").unwrap();
        payload.resize(32768, 0);
        std::fs::write(&movie, &payload).unwrap();
        let before_meta = std::fs::metadata(&movie).unwrap();
        let before_ino = before_meta.ino();

        seed_imported_movie(
            &db,
            "cat-ok",
            "mf-ok",
            &movie,
            payload.len() as i64,
            &"c".repeat(40),
            source,
            source == "qbittorrent",
            (source == "qbittorrent").then_some("private.example"),
        )
        .await;

        let cancel = CancellationToken::new();
        let listener = spawn_auto_ingest_listener(
            Arc::clone(&swarm),
            db.clone(),
            vault.clone(),
            events.clone(),
            cancel.clone(),
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        events.publish(MonarrEvent::FileImported {
            catalog_item_id: "cat-ok".into(),
            kind: MediaKind::Movie,
            source_path: movie.clone(),
            dest_path: movie.clone(),
            hardlinked: true,
            media_file_id: Some("mf-ok".into()),
            is_upgrade: false,
            quality_label: None,
            release_group: None,
            custom_format_score: None,
            season: None,
            episode: None,
            at: Utc::now(),
        });

        let mut published = 0usize;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            published = SwarmCatalogEngine::from_db_with_cache_limit(
                backend.catalog_db().clone(),
                swarm.config().catalog_cache_max_bytes,
            )
            .search(CatalogQuery {
                fts: None,
                imdb_id: None,
                tmdb_id: None,
                tvdb_id: None,
                season: None,
                episode: None,
                prefer_season_pack: false,
                category: None,
                media_kind: None,
                resolution: None,
                hdr_format: None,
                video_codec: None,
                audio_codec: None,
                rescue_only: false,
                min_bounty: None,
                include_quarantined: false,
                limit: 10,
                offset: 0,
            })
            .await
            .unwrap()
            .len();
            if published > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            published, 1,
            "eligible media with policy ON must publish to swarm_catalog.db"
        );
        let after_meta = std::fs::metadata(&movie).unwrap();
        assert_eq!(
            after_meta.ino(),
            before_ino,
            "original library inode must remain intact"
        );
        assert_eq!(
            std::fs::read(&movie).unwrap(),
            payload,
            "original library file bytes must remain untouched"
        );
        #[cfg(feature = "indexers")]
        if source == "qbittorrent" {
            use monarr_core::{IndexerSearchIntent, TransferBackend};
            use monarr_indexers::IndexerHub;
            while backend.list_transfers().await.unwrap().is_empty()
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let rows = backend.list_transfers().await.unwrap();
            assert_eq!(rows.len(), 1);
            let hash = &rows[0].info_hash;
            assert_ne!(hash, &"c".repeat(40));
            let pieces = backend.piece_states(hash).await.unwrap();
            assert!(!pieces.is_empty() && pieces.iter().all(|n| *n == 2));
            let cfg=serde_json::from_value(serde_json::json!({"id":"monarr_swarm","name":"Mycelium","kind":"monarr_swarm","url":"monarr-swarm+https://swarm.local/","categories":[2000,5000],"hunt_enabled":true})).unwrap();
            let hub = IndexerHub::from_configs(&[cfg], db.clone(), events.clone()).unwrap();
            hub.set_swarm_catalog_provider(Some(Arc::new(SwarmCatalogRuntimeAdapter::new(
                swarm.clone(),
                true,
            ))))
            .await;
            let report = hub
                .search_with_intent(
                    &SearchQuery {
                        text: Some("Harbor Drift".into()),
                        ..Default::default()
                    },
                    IndexerSearchIntent::BacklogHunt,
                )
                .await;
            assert_eq!(
                report.results.len(),
                1,
                "{:?} {:?}",
                report.errors,
                report.queried_indexers
            );
            let hit = &report.results[0];
            let bytes = hub
                .download_torrent_bytes(Some("monarr_swarm"), &hit.download_url, 8388608)
                .await
                .unwrap();
            let torrent = String::from_utf8_lossy(&bytes);
            assert!(torrent.contains("media.mkv"));
            // A second tracker owns another name for the same physical movie.
            // The first queue row remains a publish for hourly quota accounting.
            let alias = lib_dir.join("other-private-name.mkv");
            std::fs::hard_link(&movie, &alias).unwrap();
            seed_imported_movie(
                &db,
                "cat-match",
                "mf-match",
                &alias,
                payload.len() as i64,
                &"d".repeat(40),
                "qbittorrent",
                true,
                Some("other.example"),
            )
            .await;
            handle_imported_file(&swarm, &db, &vault, &events, "mf-match").await;
            assert_eq!(backend.list_transfers().await.unwrap().len(), 1);
            for path in [&movie, &alias] {
                let meta = std::fs::symlink_metadata(path).unwrap();
                assert_eq!((meta.dev(), meta.ino()), (before_meta.dev(), before_ino));
                assert_eq!(std::fs::read(path).unwrap(), payload);
            }
            drop(hub);
            drop(backend);
            swarm.shutdown_graceful(Duration::from_secs(2)).await;
            let manifest: String =
                monarr_db::rusqlite::Connection::open(swarm.paths().catalog_db_path())
                    .unwrap()
                    .query_row("SELECT manifest_json FROM catalog_releases", [], |r| {
                        r.get(0)
                    })
                    .unwrap();
            for marker in [
                "private-canary",
                "secret-tag-canary",
                "private.example",
                "announce",
                "cccccccccccccccccccccccccccccccccccccccc",
            ] {
                assert!(
                    !manifest.contains(marker)
                        && !torrent.contains(marker)
                        && !format!("{hit:?}").contains(marker)
                );
            }
            let n: i64 = monarr_db::rusqlite::Connection::open(swarm.paths().swarm_db_path())
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM swarm_ingest_queue WHERE decision='cross_seed'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1);
        }
        cancel.cancel();
        let _ = listener.await;
    }
}
