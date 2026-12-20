//! `AnnounceDownloadResolver` implementation on `IndexerHub` for secret-free `irc://` locators.

use crate::btn_rpc::BtnSearchFilter;
use crate::download::{
    managed_requires_no_proxy, TorrentDownloadRequest, DEFAULT_MAX_TORRENT_BYTES,
};
use crate::gate::{ActiveSendGate, ProviderGateCore, ACTIVE_SEND_GATE};
use crate::{telemetry, IndexerHub, ManagedIndexer};
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::IndexerKind;
use monarr_core::irc_locator::{
    AnnounceDownloadResolver, IrcAnnounceLocator, ResolvedDownloadSpec, ResolvedTorrentBytes,
};
use monarr_core::{
    redact_embedded_urls, IndexerClient, IndexerSearchIntent, MonarrError, Result, SearchQuery,
    SecretString,
};
use std::sync::Arc;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

fn matches_tracker_key(m: &ManagedIndexer, tracker: &str) -> bool {
    let key = tracker.trim().to_ascii_lowercase();
    if key.is_empty() {
        return false;
    }
    if m.cfg.id.eq_ignore_ascii_case(&key) || m.cfg.name.eq_ignore_ascii_case(&key) {
        return true;
    }
    let url_l = m.cfg.url.to_ascii_lowercase();
    let impl_l = m
        .implementation
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match key.as_str() {
        "btn" | "broadcasthenet" | "broadcasthe.net" | "landof.tv" => {
            m.cfg.kind == IndexerKind::BtnJsonRpc || crate::is_btn_domain(&m.cfg.url)
        }
        "ptp" | "passthepopcorn" | "passthepopcorn.me" => {
            m.cfg.kind == IndexerKind::Ptp || url_l.contains("passthepopcorn.me")
        }
        "hdb" | "hdbits" | "hdbits.org" => {
            m.cfg.kind == IndexerKind::Hdbits || url_l.contains("hdbits.org")
        }
        "bhd" | "beyondhd" | "beyond-hd" | "beyond-hd.me" => {
            m.cfg.kind == IndexerKind::BeyondHd || url_l.contains("beyond-hd.me")
        }
        "fl" | "filelist" | "filelist.io" => {
            m.cfg.kind == IndexerKind::FileList || url_l.contains("filelist.io")
        }
        "avistaz" | "cinemaz" | "privatehd" | "exoticaz" | "animez" => {
            m.cfg.kind == IndexerKind::Avistaz
                || url_l.contains(&key)
                || m.cfg.name.to_ascii_lowercase().contains(&key)
        }
        "red" | "redacted" | "redacted.sh" | "redacted.ch" => {
            let id_l = m.cfg.id.to_ascii_lowercase();
            url_l.contains("redacted.sh")
                || url_l.contains("redacted.ch")
                || id_l
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|tok| matches!(tok, "red" | "redacted"))
        }
        "ops" | "orpheus" => url_l.contains("orpheus.network"),
        "ggn" | "gazellegames" => url_l.contains("gazellegames.net"),
        _ => {
            url_l.contains(&key)
                || impl_l.contains(&key)
                || m.cfg.id.to_ascii_lowercase().contains(&key)
        }
    }
}

#[async_trait]
impl AnnounceDownloadResolver for IndexerHub {
    async fn resolve_announced_download_url(
        &self,
        announce_url: &str,
    ) -> Result<ResolvedDownloadSpec> {
        self.hydrate_provider_quotas_if_needed().await;
        let locator = IrcAnnounceLocator::parse(announce_url).ok_or_else(|| {
            MonarrError::Policy(format!(
                "invalid or secret-bearing irc:// announce locator: '{}'",
                monarr_core::redact_url_secrets(announce_url)
            ))
        })?;

        match locator {
            IrcAnnounceLocator::TorrentId {
                tracker,
                torrent_id,
                slug: _,
            } => {
                let tid = torrent_id.trim();
                if tid.is_empty() || !tid.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(MonarrError::Policy(format!(
                        "invalid IRC torrent_id for tracker '{tracker}'"
                    )));
                }
                let (indexer_id, client, no_proxy, gate, revision): (
                    String,
                    Arc<dyn IndexerClient>,
                    bool,
                    ProviderGateCore,
                    u64,
                ) = {
                    let revision = self.routing_revision();
                    let guard = self.indexers.read().await;
                    let m = guard
                        .iter()
                        .find(|m| m.cfg.enabled && matches_tracker_key(m, &tracker))
                        .ok_or_else(|| {
                            MonarrError::NotFound(format!(
                                "no enabled indexer registered for IRC tracker '{tracker}'"
                            ))
                        })?;
                    let core = m.gate_core(Arc::clone(&self.clock));
                    (
                        m.cfg.id.clone(),
                        Arc::clone(&m.client),
                        managed_requires_no_proxy(m),
                        core,
                        revision,
                    )
                };
                self.db.ensure_indexer_revision(revision).await?;
                if let Err(until) = gate.breaker.check_ready() {
                    return Err(MonarrError::Indexer {
                        indexer: indexer_id,
                        message: format!("circuit open until {}", until.format("%H:%M:%S UTC")),
                    });
                }

                let active_gate = ActiveSendGate::new(
                    gate.clone(),
                    IndexerSearchIntent::RacerAnnounce,
                    CancellationToken::new(),
                );
                let spec = ACTIVE_SEND_GATE
                    .scope(active_gate, client.resolve_torrent_download(&torrent_id))
                    .await?;
                Ok(ResolvedDownloadSpec {
                    indexer_id: Some(indexer_id),
                    tracker_key: tracker,
                    download_url: spec.url,
                    extra_headers: spec.headers,
                    no_proxy: spec.no_proxy || no_proxy,
                })
            }
            IrcAnnounceLocator::InfoHash { tracker, info_hash } => {
                let trimmed_hash = info_hash.trim();
                let valid_hex_len = matches!(trimmed_hash.len(), 40 | 64)
                    && trimmed_hash.bytes().all(|b| b.is_ascii_hexdigit());
                if !valid_hex_len {
                    return Err(MonarrError::Policy(format!(
                        "invalid IRC info_hash for tracker '{tracker}' (expected 40 or 64 hex chars)"
                    )));
                }
                let norm_hash = trimmed_hash.to_ascii_lowercase();
                if matches!(
                    tracker.as_str(),
                    "btn" | "broadcasthenet" | "broadcasthe.net" | "landof.tv"
                ) || crate::is_btn_domain(&tracker)
                {
                    let Some(sha1_hash) = crate::btn_rpc::validate_sha1_infohash(&norm_hash) else {
                        return Err(MonarrError::Policy(
                            "BTN info_hash must be a valid 40-char SHA-1 hex string".into(),
                        ));
                    };
                    let btn = self.btn_rpc_client().ok_or_else(|| {
                        MonarrError::NotFound(
                            "no enabled BTN JSON-RPC client registered for IRC hash lookup".into(),
                        )
                    })?;
                    let filter = BtnSearchFilter {
                        hash: Some(serde_json::Value::String(sha1_hash.clone())),
                        ..Default::default()
                    };
                    let resp = btn
                        .get_torrents(&filter, 1, 0, IndexerSearchIntent::RacerAnnounce)
                        .await?;
                    if let Some((_, t)) = resp.torrents.into_iter().next() {
                        crate::btn_rpc::assert_safe_btn_download_url(
                            t.download_url.expose_secret(),
                        )?;
                        return Ok(ResolvedDownloadSpec {
                            indexer_id: Some(btn.id().to_string()),
                            tracker_key: tracker,
                            download_url: t.download_url,
                            extra_headers: Vec::new(),
                            no_proxy: true,
                        });
                    }
                    // Never fall through to a second BTN text search for a missing hash (avoids 2x quota burn).
                    return Err(MonarrError::NotFound(format!(
                        "no BTN torrent found for info_hash '{sha1_hash}'"
                    )));
                }
                let info_hash = norm_hash;

                let (indexer_id, client, no_proxy, gate): (
                    String,
                    Arc<dyn IndexerClient>,
                    bool,
                    ProviderGateCore,
                ) = {
                    let guard = self.indexers.read().await;
                    let m = guard
                        .iter()
                        .find(|m| m.cfg.enabled && matches_tracker_key(m, &tracker))
                        .ok_or_else(|| {
                            MonarrError::NotFound(format!(
                                "no enabled indexer registered for IRC tracker '{tracker}'"
                            ))
                        })?;
                    let core = m.gate_core(Arc::clone(&self.clock));
                    (
                        m.cfg.id.clone(),
                        Arc::clone(&m.client),
                        managed_requires_no_proxy(m),
                        core,
                    )
                };
                self.db
                    .ensure_indexer_revision(self.routing_revision())
                    .await?;
                if let Err(until) = gate.breaker.check_ready() {
                    return Err(MonarrError::Indexer {
                        indexer: indexer_id,
                        message: format!("circuit open until {}", until.format("%H:%M:%S UTC")),
                    });
                }

                let active_gate = ActiveSendGate::new(
                    gate.clone(),
                    IndexerSearchIntent::RacerAnnounce,
                    CancellationToken::new(),
                );
                let started = Instant::now();
                let res = ACTIVE_SEND_GATE
                    .scope(
                        active_gate.clone(),
                        client.search(&SearchQuery {
                            text: Some(info_hash.clone()),
                            limit: Some(5),
                            ..Default::default()
                        }),
                    )
                    .await;
                let elapsed_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;

                let items = match res {
                    Ok(items) => {
                        let recovered = gate.breaker.record_success_changed();
                        let _ = telemetry::record_activity(
                            &self.db,
                            &indexer_id,
                            true,
                            Some(elapsed_ms),
                            None,
                            None,
                            telemetry::Activity::Search {
                                intent: IndexerSearchIntent::RacerAnnounce,
                                results: Some(items.len()),
                            },
                        )
                        .await;
                        if recovered {
                            self.events
                                .publish(monarr_core::MonarrEvent::IndexerHealthChanged {
                                    indexer_id: indexer_id.clone(),
                                    healthy: true,
                                    reason: None,
                                    at: Utc::now(),
                                });
                        }
                        items
                    }
                    Err(e) => {
                        if let Some(rej) = active_gate.take_rejection() {
                            return Err(MonarrError::Indexer {
                                indexer: indexer_id,
                                message: rej.message(),
                            });
                        }
                        let msg = redact_embedded_urls(&e.to_string());
                        let (backoff, became_unhealthy) = if crate::is_permanent_auth_error(&msg) {
                            let (until, tr) = gate.breaker.record_permanent_failure_transition(
                                msg.clone(),
                                crate::PERMANENT_AUTH_BACKOFF_SECS,
                            );
                            (Some(until), tr)
                        } else if let MonarrError::RateLimited { retry_after_ms } = &e {
                            let secs = ((*retry_after_ms).div_ceil(1000) as i64).max(1);
                            let (until, tr) = gate
                                .breaker
                                .record_permanent_failure_transition(msg.clone(), secs);
                            (Some(until), tr)
                        } else {
                            gate.breaker.record_failure_transition(msg.clone())
                        };
                        let _ = telemetry::record_activity(
                            &self.db,
                            &indexer_id,
                            false,
                            Some(elapsed_ms),
                            Some(msg.clone()),
                            backoff,
                            telemetry::Activity::Search {
                                intent: IndexerSearchIntent::RacerAnnounce,
                                results: None,
                            },
                        )
                        .await;
                        if became_unhealthy {
                            self.events
                                .publish(monarr_core::MonarrEvent::IndexerHealthChanged {
                                    indexer_id: indexer_id.clone(),
                                    healthy: false,
                                    reason: Some(msg),
                                    at: Utc::now(),
                                });
                        }
                        return Err(e);
                    }
                };
                let matched = items
                    .into_iter()
                    .find(|c| {
                        c.info_hash
                            .as_deref()
                            .is_some_and(|h| h.eq_ignore_ascii_case(&info_hash))
                    })
                    .ok_or_else(|| {
                        MonarrError::NotFound(format!(
                            "no torrent found for info_hash '{info_hash}' on '{tracker}'"
                        ))
                    })?;
                Ok(ResolvedDownloadSpec {
                    indexer_id: Some(indexer_id),
                    tracker_key: tracker,
                    download_url: SecretString::new(matched.download_url),
                    extra_headers: client.download_auth_headers(),
                    no_proxy,
                })
            }
            IrcAnnounceLocator::Staged { announce_id } => Err(MonarrError::NotFound(format!(
                "staged IRC announce '{announce_id}' must be resolved via racer AnnounceSecretCache"
            ))),
        }
    }

    async fn fetch_announced_torrent_bytes(
        &self,
        announce_url: &str,
        max_bytes: usize,
    ) -> Result<ResolvedTorrentBytes> {
        let spec = self.resolve_announced_download_url(announce_url).await?;
        let cap = if max_bytes == 0 {
            DEFAULT_MAX_TORRENT_BYTES
        } else {
            max_bytes.min(DEFAULT_MAX_TORRENT_BYTES)
        };
        let payload = self
            .download_release_payload(TorrentDownloadRequest {
                indexer_id: spec.indexer_id.as_deref(),
                url: spec.download_url.expose_secret(),
                max_bytes: cap,
                intent: IndexerSearchIntent::RacerAnnounce,
                extra_headers: &spec.extra_headers,
                timeout_override: None,
            })
            .await?;

        Ok(ResolvedTorrentBytes {
            bytes: payload.bytes,
            indexer_id: payload.resolved_indexer_id.or(spec.indexer_id),
            tracker_key: spec.tracker_key,
            filename: payload.filename,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IndexerMeta;
    use monarr_core::config::IndexerConfig;
    use monarr_core::EventBus;
    use monarr_db::Database;

    #[test]
    fn idx18_red_tracker_key_does_not_match_substring_ids() {
        let http = reqwest::Client::new();
        let clock: Arc<dyn crate::IndexerClock> = Arc::new(crate::SystemIndexerClock);
        let m = IndexerHub::build_managed_indexer(
            &http,
            &http,
            IndexerConfig {
                id: "featured-torznab".into(),
                name: "Featured Torznab".into(),
                kind: IndexerKind::Torznab,
                url: "https://featured.example/api".into(),
                enabled: true,
                ..Default::default()
            },
            IndexerMeta {
                source_app: "config".into(),
                protocol: "torrent".into(),
                privacy: None,
                implementation: None,
                preset_id: None,
                categories_count: 0,
                stats: None,
                searchable: true,
                supported_id_schemes: Vec::new(),
            },
            None,
            &clock,
        );
        assert!(!matches_tracker_key(&m, "red"));
    }

    #[tokio::test]
    async fn idx04_btn_hash_rejects_wildcards_and_does_not_burn_double_quota() {
        let rpc_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rpc_clone = Arc::clone(&rpc_calls);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let app = axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                rpc_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {
                    axum::Json(serde_json::json!({
                        "result": { "results": 0, "torrents": {} },
                        "error": null,
                        "id": "1"
                    }))
                }
            }),
        );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Database::open_in_memory().unwrap();
        let hub = IndexerHub::from_configs(
            &[IndexerConfig {
                id: "btn".into(),
                name: "BTN".into(),
                kind: IndexerKind::BtnJsonRpc,
                url: base,
                api_key: Some(SecretString::new("btn_secret_key")),
                enabled: true,
                requests_per_minute: 60,
                burst: 10,
                max_queries_per_hour: Some(150),
                interactive_reserve: Some(30),
                ..Default::default()
            }],
            db,
            EventBus::default(),
        )
        .unwrap();

        assert!(hub
            .resolve_announced_download_url("irc://btn/hash/%")
            .await
            .is_err());
        assert_eq!(rpc_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        let missing_hash = "a".repeat(40);
        let err = hub
            .resolve_announced_download_url(&format!("irc://landof.tv/hash/{missing_hash}"))
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::NotFound(_)), "got: {err:?}");
        assert_eq!(
            rpc_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "missing BTN hash must burn at most 1 RPC call"
        );

        srv.abort();
    }
}
