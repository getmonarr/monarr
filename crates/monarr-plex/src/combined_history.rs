use crate::history::HistoryCompleteness;
use crate::{redact_scoped_history_error, sessions, PlexEngine, PlexHealth};
use chrono::Utc;
use monarr_core::config::PlexHistoryLink;
use monarr_core::{MonarrError, Result};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering as AtomicOrdering;

#[derive(Debug, Clone, PartialEq, Eq)]
struct NormalizedHistoryLink {
    machine_id: String,
    section_key: String,
    section_uuid: String,
    account_id: String,
    local_profile: String,
    principal_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct CombinedScopedHistory {
    plex_observed: u64,
    local_stops: u64,
    observed_count: u64,
    completeness: HistoryCompleteness,
    total_count: Option<u64>,
    watermark_epoch: Option<i64>,
}

fn normalize_link(link: &PlexHistoryLink) -> Result<NormalizedHistoryLink> {
    let machine_id = link.machine_id.trim();
    let section_key = link.section_key.trim();
    let section_uuid = link.section_uuid.trim();
    let account_id = link.account_id.trim();
    let local_profile = link.local_profile.trim();
    let principal_id = link.principal_id.trim();

    if machine_id.is_empty()
        || section_key.is_empty()
        || section_uuid.is_empty()
        || account_id.is_empty()
        || local_profile.is_empty()
        || principal_id.is_empty()
    {
        return Err(MonarrError::Policy(
            "malformed Plex history link configuration".into(),
        ));
    }

    Ok(NormalizedHistoryLink {
        machine_id: machine_id.to_string(),
        section_key: section_key.to_string(),
        section_uuid: section_uuid.to_string(),
        account_id: account_id.to_string(),
        local_profile: local_profile.to_string(),
        principal_id: principal_id.to_string(),
    })
}

fn resolve_exact_history_link(
    cfg: &monarr_core::PlexConfig,
    expected_machine: &str,
    clean_principal: &str,
    clean_account: &str,
    clean_section: &str,
) -> Result<NormalizedHistoryLink> {
    let mut uuid_by_key: HashMap<(String, String), String> = HashMap::new();
    let mut key_by_uuid: HashMap<(String, String), String> = HashMap::new();
    let mut seen_account_links: HashSet<(String, String, String)> = HashSet::new();
    let mut seen_profile_links: HashSet<(String, String, String)> = HashSet::new();
    let mut matched: Option<NormalizedHistoryLink> = None;

    for raw in &cfg.history_links {
        let link = normalize_link(raw)?;

        if let Some(prev_uuid) = uuid_by_key.insert(
            (link.machine_id.clone(), link.section_key.clone()),
            link.section_uuid.clone(),
        ) {
            if prev_uuid != link.section_uuid {
                return Err(MonarrError::Policy(
                    "conflicting Plex history links for section_key".into(),
                ));
            }
        }
        if let Some(prev_key) = key_by_uuid.insert(
            (link.machine_id.clone(), link.section_uuid.clone()),
            link.section_key.clone(),
        ) {
            if prev_key != link.section_key {
                return Err(MonarrError::Policy(
                    "conflicting Plex history links for section_uuid".into(),
                ));
            }
        }
        if !seen_account_links.insert((
            link.machine_id.clone(),
            link.section_key.clone(),
            link.account_id.clone(),
        )) {
            return Err(MonarrError::Policy(
                "duplicate or conflicting Plex history links for account".into(),
            ));
        }
        if !seen_profile_links.insert((
            link.machine_id.clone(),
            link.section_uuid.clone(),
            link.local_profile.clone(),
        )) {
            return Err(MonarrError::Policy(
                "duplicate or conflicting Plex history links for local profile".into(),
            ));
        }

        if link.machine_id == expected_machine
            && link.section_key == clean_section
            && link.account_id == clean_account
            && link.principal_id == clean_principal
        {
            if matched.is_some() {
                return Err(MonarrError::Policy(
                    "ambiguous duplicate Plex history links".into(),
                ));
            }
            matched = Some(link);
        }
    }

    matched.ok_or_else(|| {
        MonarrError::Policy(
            "no matching Plex history link for principal, server, section, and account".into(),
        )
    })
}

fn is_configured_with_pinned_machine(cfg: &monarr_core::PlexConfig) -> Result<String> {
    let configured = cfg.enabled
        && cfg.url.as_deref().is_some_and(|u| !u.trim().is_empty())
        && cfg.token.as_ref().is_some_and(|t| !t.is_empty());
    if !configured {
        return Err(MonarrError::Config("Plex server is not configured".into()));
    }
    cfg.machine_id
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            MonarrError::Policy(
                "Plex server machine_id must be pinned for scoped combined history".into(),
            )
        })
}

fn is_section_allowed_by_cfg(cfg: &monarr_core::PlexConfig, clean_section: &str) -> bool {
    cfg.sections.is_empty()
        || clean_section
            .parse::<u32>()
            .is_ok_and(|k| cfg.sections.contains(&k))
}

impl PlexEngine {
    fn verify_live_machine_fresh(&self, expected_machine: &str) -> Result<()> {
        let since = self.session_observer_since.load(AtomicOrdering::Acquire);
        let g = self.live.read().unwrap_or_else(|e| e.into_inner());
        let PlexHealth::Connected { machine_id, .. } = &g.health else {
            return Err(MonarrError::Policy("Plex server is not connected".into()));
        };
        if machine_id.trim() != expected_machine {
            return Err(MonarrError::Policy(
                "Plex live connection does not match configured server".into(),
            ));
        }
        let Some(at) = g.last_sessions_at else {
            return Err(MonarrError::Policy(
                "Plex live connection state is stale".into(),
            ));
        };
        let age = Utc::now().signed_duration_since(at);
        if age < chrono::Duration::zero()
            || age > chrono::Duration::seconds(sessions::PLEX_SESSIONS_STALE_SECS)
            || (since > 0 && at.timestamp_micros() < since)
        {
            return Err(MonarrError::Policy(
                "Plex live connection state is stale".into(),
            ));
        }
        Ok(())
    }

    pub async fn scoped_combined_history(
        &self,
        principal_id: &str,
        account_id: &str,
        section_key: &str,
    ) -> Result<Value> {
        let clean_principal = principal_id.trim();
        if clean_principal.is_empty() {
            return Err(MonarrError::Policy(
                "principal identity is required for scoped combined history".into(),
            ));
        }
        let clean_account = account_id.trim();
        if clean_account.is_empty() {
            return Err(MonarrError::Policy(
                "account scope is required for scoped combined history".into(),
            ));
        }
        let clean_section = section_key.trim();
        if clean_section.is_empty() {
            return Err(MonarrError::Policy(
                "library section_key is required for scoped combined history".into(),
            ));
        }

        let initial_generation = self.reader_generation.load(AtomicOrdering::Acquire);
        let cfg = self.current_config();
        let expected_machine = is_configured_with_pinned_machine(&cfg)?;
        if !is_section_allowed_by_cfg(&cfg, clean_section) {
            return Err(MonarrError::Policy(
                "unauthorized library section for scoped combined history".into(),
            ));
        }
        let link = resolve_exact_history_link(
            &cfg,
            &expected_machine,
            clean_principal,
            clean_account,
            clean_section,
        )?;
        self.verify_live_machine_fresh(&expected_machine)?;

        let server_scope = format!("machine:{expected_machine}");
        let complete_before = self.history_complete();
        let snapshot = self
            .db
            .scoped_combined_history_snapshot(
                &server_scope,
                clean_account,
                clean_section,
                &link.section_uuid,
                &link.local_profile,
            )
            .await
            .map_err(redact_scoped_history_error)?;
        let complete_after = self.history_complete();

        // Re-verify authorization and live server freshness on final read to refuse stale grants.
        if self.reader_generation.load(AtomicOrdering::Acquire) != initial_generation {
            return Err(MonarrError::Policy(
                "Plex server configuration changed during combined history read".into(),
            ));
        }
        let final_cfg = self.current_config();
        let final_machine = is_configured_with_pinned_machine(&final_cfg)?;
        if final_machine != expected_machine
            || !is_section_allowed_by_cfg(&final_cfg, clean_section)
        {
            return Err(MonarrError::Policy(
                "Plex authorization changed during combined history read".into(),
            ));
        }
        let final_link = resolve_exact_history_link(
            &final_cfg,
            &expected_machine,
            clean_principal,
            clean_account,
            clean_section,
        )?;
        if final_link != link {
            return Err(MonarrError::Policy(
                "Plex history link authorization changed during combined history read".into(),
            ));
        }
        self.verify_live_machine_fresh(&expected_machine)?;

        let observed_count = snapshot
            .plex_observed
            .checked_add(snapshot.local_stops)
            .ok_or_else(|| MonarrError::Parse("combined history count overflow".into()))?;
        let completeness = if snapshot.projection_complete && complete_before && complete_after {
            HistoryCompleteness::Complete
        } else {
            HistoryCompleteness::Unknown
        };
        let total_count = match completeness {
            HistoryCompleteness::Complete => Some(observed_count),
            HistoryCompleteness::Unknown => None,
        };

        let out = CombinedScopedHistory {
            plex_observed: snapshot.plex_observed,
            local_stops: snapshot.local_stops,
            observed_count,
            completeness,
            total_count,
            watermark_epoch: snapshot.watermark_epoch,
        };
        serde_json::to_value(&out).map_err(|e| {
            MonarrError::Parse(monarr_core::redact_audit_detail(&format!(
                "failed to serialize scoped combined history: {e}"
            )))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history;
    use crate::PlexHistorySyncReport;
    use monarr_core::{
        CatalogItem, EventBus, MediaKind, MonarrConfig, SecretString, WatchTelemetryEvent,
    };
    use monarr_db::Database;
    use ring::digest::{digest, SHA256};
    use serde_json::json;
    use std::path::PathBuf;
    use tempfile::tempdir;

    const KV_ACTIVE_SERVER_SCOPE: &str = "plex.active_server_scope.v1";
    const KV_SERVER_SNAPSHOT_PREFIX: &str = "plex.sync_snapshot.v1.";

    fn sha256_hex(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        let sum = digest(&SHA256, bytes);
        let mut hex = String::with_capacity(sum.as_ref().len() * 2);
        for b in sum.as_ref() {
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }

    async fn setup_combined_fixture(
        links: Vec<PlexHistoryLink>,
    ) -> (tempfile::TempDir, Database, MonarrConfig, PlexEngine) {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now();
        let now_str = now.to_rfc3339();

        db.upsert_plex_sections_batch(&[monarr_db::plex::PlexSectionRow {
            section_key: "1".into(),
            title: "Movies".into(),
            section_type: "movie".into(),
            uuid: Some("sec-uuid-1".into()),
            locations: vec!["/media/movies".into()],
            item_count: 1,
            last_synced_at: now,
        }])
        .await
        .unwrap();

        let server_scope = "machine:m-1";
        let snap_key = format!(
            "{KV_SERVER_SNAPSHOT_PREFIX}{}",
            sha256_hex(server_scope.as_bytes())
        );
        let snap_val = json!({
            "server_scope": server_scope,
            "origin": "http://127.0.0.1:32400",
            "updated_at": now_str,
            "sections": {
                "1": {
                    "section_key": "1",
                    "uuid": "sec-uuid-1",
                    "item_count": 1,
                    "rating_keys": ["rk-1"],
                    "last_complete_sync_at": now_str,
                }
            }
        });
        db.set_kv(
            KV_ACTIVE_SERVER_SCOPE,
            &Value::String(server_scope.to_string()),
        )
        .await
        .unwrap();
        db.set_kv(&snap_key, &snap_val).await.unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "cat-1".into(),
            kind: MediaKind::Movie,
            title: "Secret Local Film".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/media/movies/Secret Local Film"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        db.with_conn({
            let now_str = now.to_rfc3339();
            move |conn| {
                conn.execute(
                    "INSERT INTO media_files (
                        id, catalog_item_id, path, size_bytes, dev, ino,
                        quality_label, score, source_info_hash, imported_at
                     ) VALUES (?1, ?2, ?3, 1024, 1, 1, '1080p', 100, NULL, ?4)",
                    monarr_db::rusqlite::params![
                        "file-1",
                        "cat-1",
                        "/media/movies/Secret Local Film/film.mkv",
                        now_str,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

        db.upsert_plex_items_batch(&[monarr_db::plex::PlexItemRow {
            rating_key: "rk-1".into(),
            section_key: "1".into(),
            item_type: "movie".into(),
            parent_rating_key: None,
            title: "Secret Local Film".into(),
            year: Some(2024),
            catalog_item_id: Some("cat-1".into()),
            catalog_node_id: None,
            match_confidence: Some("exact_guid".into()),
            file_path: Some("/media/movies/Secret Local Film/film.mkv".into()),
            guids: vec![],
            thumb_path: None,
            art_path: None,
            view_count: 2,
            last_viewed_at: Some(now),
            added_at: Some(now),
            updated_at: now,
        }])
        .await
        .unwrap();

        history::projection::record_sync_projection(
            &db,
            "machine:m-1",
            Some("acct-1"),
            true,
            Some(1_700_000_002),
            &[
                history::projection::ProjectionIngestEvent {
                    dedup_key: "d1".into(),
                    rating_key: "rk-1".into(),
                    section_key: "1".into(),
                    catalog_item_id: "cat-1".into(),
                    title: "Secret Local Film".into(),
                    account_id: "acct-1".into(),
                    viewed_at_epoch: 1_700_000_001,
                },
                history::projection::ProjectionIngestEvent {
                    dedup_key: "d2".into(),
                    rating_key: "rk-1".into(),
                    section_key: "1".into(),
                    catalog_item_id: "cat-1".into(),
                    title: "Secret Local Film".into(),
                    account_id: "acct-1".into(),
                    viewed_at_epoch: 1_700_000_002,
                },
            ],
        )
        .await
        .unwrap();

        // One verified local stop tagged in local_playback_stops, and one untagged legacy watch_event.
        let verified_ev = WatchTelemetryEvent {
            id: "local-stop-1".into(),
            catalog_item_id: "cat-1".into(),
            media_file_id: "file-1".into(),
            profile_name: "alice-local".into(),
            position_secs: 1800.0,
            duration_secs: 3600.0,
            completed: true,
            watched_at: now,
        };
        let legacy_ev = WatchTelemetryEvent {
            id: "legacy-watch-1".into(),
            catalog_item_id: "cat-1".into(),
            media_file_id: "file-1".into(),
            profile_name: "alice-local".into(),
            position_secs: 100.0,
            duration_secs: 3600.0,
            completed: false,
            watched_at: now,
        };
        db.record_playback_stop_once(&verified_ev).await.unwrap();
        db.record_local_watch_once(&legacy_ev, true).await.unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.path().to_path_buf();
        cfg.plex.enabled = true;
        cfg.plex.url = Some("http://127.0.0.1:32400".into());
        cfg.plex.token = Some(SecretString::new("plex-secret-tok"));
        cfg.plex.machine_id = Some("m-1".into());
        cfg.plex.sections = vec![1];
        cfg.plex.history_links = links;

        let engine = PlexEngine::new(&cfg, db.clone(), EventBus::new(8), vec![9u8; 32])
            .await
            .unwrap();
        let _observer = engine.observe_sessions(&engine.current_config());
        {
            let mut g = engine.live.write().unwrap();
            g.health = PlexHealth::Connected {
                machine_id: "m-1".into(),
                version: None,
                friendly_name: None,
                latency_ms: 1,
            };
            g.last_sessions_at = Some(Utc::now());
        }
        let cfg_snapshot = engine.current_config();
        let sync_epoch = engine.begin_history_sync();
        engine.finish_history_sync(
            sync_epoch,
            &cfg_snapshot,
            &PlexHistorySyncReport {
                complete: true,
                unlinked: 0,
                held_ambiguous_legacy: 0,
                ..Default::default()
            },
        );

        (dir, db, cfg, engine)
    }

    fn valid_link() -> PlexHistoryLink {
        PlexHistoryLink {
            machine_id: "m-1".into(),
            section_key: "1".into(),
            section_uuid: "sec-uuid-1".into(),
            account_id: "acct-1".into(),
            local_profile: "alice-local".into(),
            principal_id: "admin-1".into(),
        }
    }

    #[tokio::test]
    async fn scoped_combined_history_combines_plex_and_verified_local_stops_strict_output() {
        let (_dir, _db, _cfg, engine) = setup_combined_fixture(vec![valid_link()]).await;

        let out = engine
            .scoped_combined_history("admin-1", "acct-1", "1")
            .await
            .unwrap();
        let obj = out.as_object().unwrap();
        assert_eq!(obj.len(), 6);
        assert_eq!(obj.get("plex_observed"), Some(&json!(2)));
        assert_eq!(obj.get("local_stops"), Some(&json!(1)));
        assert_eq!(obj.get("observed_count"), Some(&json!(3)));
        assert_eq!(obj.get("completeness"), Some(&json!("complete")));
        assert_eq!(obj.get("total_count"), Some(&json!(3)));
        assert_eq!(obj.get("watermark_epoch"), Some(&json!(1_700_000_002)));

        let serialized = out.to_string();
        for forbidden in [
            "Secret Local Film",
            "admin-1",
            "acct-1",
            "alice-local",
            "m-1",
            "sec-uuid-1",
            "/media/movies",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }

        // Invalidated completeness downgrades completeness to unknown and total_count to null.
        engine.invalidate_history_sync();
        let out_unknown = engine
            .scoped_combined_history("admin-1", "acct-1", "1")
            .await
            .unwrap();
        assert_eq!(out_unknown["plex_observed"], json!(2));
        assert_eq!(out_unknown["local_stops"], json!(1));
        assert_eq!(out_unknown["observed_count"], json!(3));
        assert_eq!(out_unknown["completeness"], json!("unknown"));
        assert_eq!(out_unknown["total_count"], Value::Null);
    }

    #[tokio::test]
    async fn scoped_combined_history_rejects_missing_malformed_duplicate_conflicting_and_wrong_user(
    ) {
        let (_dir, _db, mut cfg, engine) = setup_combined_fixture(vec![]).await;

        // Missing link -> Policy error.
        assert!(matches!(
            engine
                .scoped_combined_history("admin-1", "acct-1", "1")
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Wrong user -> Policy error.
        cfg.plex.history_links = vec![valid_link()];
        engine.update_config(&cfg);
        assert!(matches!(
            engine
                .scoped_combined_history("wrong-user", "acct-1", "1")
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Malformed link -> Policy error.
        let mut malformed = valid_link();
        malformed.local_profile = "   ".into();
        cfg.plex.history_links = vec![malformed];
        engine.update_config(&cfg);
        assert!(matches!(
            engine
                .scoped_combined_history("admin-1", "acct-1", "1")
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Duplicate identical links -> Policy error.
        cfg.plex.history_links = vec![valid_link(), valid_link()];
        engine.update_config(&cfg);
        assert!(matches!(
            engine
                .scoped_combined_history("admin-1", "acct-1", "1")
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Conflicting links -> Policy error.
        let mut conflicting = valid_link();
        conflicting.local_profile = "bob-local".into();
        cfg.plex.history_links = vec![valid_link(), conflicting];
        engine.update_config(&cfg);
        assert!(matches!(
            engine
                .scoped_combined_history("admin-1", "acct-1", "1")
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Section UUID mismatch -> Policy error.
        let mut wrong_uuid = valid_link();
        wrong_uuid.section_uuid = "wrong-uuid".into();
        cfg.plex.history_links = vec![wrong_uuid];
        engine.update_config(&cfg);
        assert!(matches!(
            engine
                .scoped_combined_history("admin-1", "acct-1", "1")
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Unpinned machine_id -> Policy error.
        cfg.plex.history_links = vec![valid_link()];
        cfg.plex.machine_id = None;
        engine.update_config(&cfg);
        assert!(matches!(
            engine
                .scoped_combined_history("admin-1", "acct-1", "1")
                .await,
            Err(MonarrError::Policy(_))
        ));
    }

    #[tokio::test]
    async fn scoped_combined_history_refuses_disconnected_and_changed_authorization() {
        let (_dir, _db, mut cfg, engine) = setup_combined_fixture(vec![valid_link()]).await;

        // Disconnected state fails closed.
        sessions::mark_client_error(&engine.live, &MonarrError::Network("down".into()));
        assert!(matches!(
            engine
                .scoped_combined_history("admin-1", "acct-1", "1")
                .await,
            Err(MonarrError::Policy(_))
        ));

        // Reconnect, then revoke section authorization via config update.
        {
            let mut g = engine.live.write().unwrap();
            g.health = PlexHealth::Connected {
                machine_id: "m-1".into(),
                version: None,
                friendly_name: None,
                latency_ms: 1,
            };
            g.last_sessions_at = Some(Utc::now());
        }
        cfg.plex.sections = vec![2];
        engine.update_config(&cfg);
        assert!(matches!(
            engine
                .scoped_combined_history("admin-1", "acct-1", "1")
                .await,
            Err(MonarrError::Policy(_))
        ));
    }

    #[tokio::test]
    async fn scoped_combined_history_excludes_foreign_stops_and_rejects_foreign_active_scope() {
        let (_dir, db, _cfg, engine) = setup_combined_fixture(vec![valid_link()]).await;
        let now = Utc::now();

        // Seed a second movie in another section and a verified stop for a foreign profile.
        db.upsert_catalog_item(&CatalogItem {
            id: "cat-2".into(),
            kind: MediaKind::Movie,
            title: "Foreign Section Film".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/media/movies/Foreign Section Film"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        db.with_conn({
            let now_str = now.to_rfc3339();
            move |conn| {
                conn.execute(
                    "INSERT INTO media_files (
                        id, catalog_item_id, path, size_bytes, dev, ino,
                        quality_label, score, source_info_hash, imported_at
                     ) VALUES (?1, ?2, ?3, 1024, 1, 2, '1080p', 100, NULL, ?4)",
                    monarr_db::rusqlite::params![
                        "file-2",
                        "cat-2",
                        "/media/movies/Foreign Section Film/film.mkv",
                        now_str,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

        db.upsert_plex_items_batch(&[monarr_db::plex::PlexItemRow {
            rating_key: "rk-2".into(),
            section_key: "2".into(),
            item_type: "movie".into(),
            parent_rating_key: None,
            title: "Foreign Section Film".into(),
            year: Some(2024),
            catalog_item_id: Some("cat-2".into()),
            catalog_node_id: None,
            match_confidence: Some("exact_guid".into()),
            file_path: Some("/media/movies/Foreign Section Film/film.mkv".into()),
            guids: vec![],
            thumb_path: None,
            art_path: None,
            view_count: 0,
            last_viewed_at: None,
            added_at: Some(now),
            updated_at: now,
        }])
        .await
        .unwrap();

        db.record_playback_stop_once(&WatchTelemetryEvent {
            id: "foreign-profile-stop-1".into(),
            catalog_item_id: "cat-1".into(),
            media_file_id: "file-1".into(),
            profile_name: "bob-local".into(),
            position_secs: 900.0,
            duration_secs: 3600.0,
            completed: false,
            watched_at: now,
        })
        .await
        .unwrap();
        db.record_playback_stop_once(&WatchTelemetryEvent {
            id: "foreign-section-stop-1".into(),
            catalog_item_id: "cat-2".into(),
            media_file_id: "file-2".into(),
            profile_name: "alice-local".into(),
            position_secs: 900.0,
            duration_secs: 3600.0,
            completed: false,
            watched_at: now,
        })
        .await
        .unwrap();

        let out = engine
            .scoped_combined_history("admin-1", "acct-1", "1")
            .await
            .unwrap();
        assert_eq!(out["plex_observed"], json!(2));
        assert_eq!(out["local_stops"], json!(1));
        assert_eq!(out["observed_count"], json!(3));

        // Foreign active server scope in KV must fail closed with Policy error.
        db.set_kv(
            KV_ACTIVE_SERVER_SCOPE,
            &Value::String("machine:foreign-m-2".into()),
        )
        .await
        .unwrap();
        let err = engine
            .scoped_combined_history("admin-1", "acct-1", "1")
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        let msg = err.to_string();
        assert!(!msg.contains("foreign-m-2"));
        assert!(!msg.contains("admin-1"));
        assert!(!msg.contains("alice-local"));
    }

    #[tokio::test]
    async fn combined_history_snapshot_coherent_old_vs_new_under_concurrent_sync() {
        let (_dir, db, _cfg, engine) = setup_combined_fixture(vec![valid_link()]).await;
        let now = Utc::now();

        // Seed a second item and local stop that only becomes visible once the
        // atomic sync transaction updates snapshot membership, section count,
        // and history projection together.
        db.upsert_catalog_item(&CatalogItem {
            id: "cat-2".into(),
            kind: MediaKind::Movie,
            title: "Second Film".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/media/movies/Second Film"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        db.with_conn({
            let now_str = now.to_rfc3339();
            move |conn| {
                conn.execute(
                    "INSERT INTO media_files (
                        id, catalog_item_id, path, size_bytes, dev, ino,
                        quality_label, score, source_info_hash, imported_at
                     ) VALUES (?1, ?2, ?3, 1024, 1, 2, '1080p', 100, NULL, ?4)",
                    monarr_db::rusqlite::params![
                        "file-2",
                        "cat-2",
                        "/media/movies/Second Film/film.mkv",
                        now_str,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

        db.upsert_plex_items_batch(&[monarr_db::plex::PlexItemRow {
            rating_key: "rk-2".into(),
            section_key: "1".into(),
            item_type: "movie".into(),
            parent_rating_key: None,
            title: "Second Film".into(),
            year: Some(2024),
            catalog_item_id: Some("cat-2".into()),
            catalog_node_id: None,
            match_confidence: Some("exact_guid".into()),
            file_path: Some("/media/movies/Second Film/film.mkv".into()),
            guids: vec![],
            thumb_path: None,
            art_path: None,
            view_count: 1,
            last_viewed_at: Some(now),
            added_at: Some(now),
            updated_at: now,
        }])
        .await
        .unwrap();

        db.record_playback_stop_once(&WatchTelemetryEvent {
            id: "local-stop-2".into(),
            catalog_item_id: "cat-2".into(),
            media_file_id: "file-2".into(),
            profile_name: "alice-local".into(),
            position_secs: 1800.0,
            duration_secs: 3600.0,
            completed: true,
            watched_at: now,
        })
        .await
        .unwrap();

        let sync2_ts = now + chrono::Duration::seconds(10);
        let sync2_str = sync2_ts.to_rfc3339();
        let snap_key = format!(
            "{KV_SERVER_SNAPSHOT_PREFIX}{}",
            sha256_hex("machine:m-1".as_bytes())
        );
        let snap_val = json!({
            "server_scope": "machine:m-1",
            "origin": "http://127.0.0.1:32400",
            "updated_at": sync2_str,
            "sections": {
                "1": {
                    "section_key": "1",
                    "uuid": "sec-uuid-1",
                    "item_count": 2,
                    "rating_keys": ["rk-1", "rk-2"],
                    "last_complete_sync_at": sync2_str,
                }
            }
        })
        .to_string();

        let writer = tokio::spawn({
            let db = db.clone();
            let sync2_str = sync2_str.clone();
            async move {
                db.with_conn(move |conn| {
                    let tx = conn
                        .unchecked_transaction()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.execute(
                        "UPDATE plex_sections SET item_count = 2, last_synced_at = ?1 WHERE section_key = '1'",
                        monarr_db::rusqlite::params![sync2_str],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    tx.execute(
                        "UPDATE kv_settings SET value_json = ?2, updated_at = ?3 WHERE key = ?1",
                        monarr_db::rusqlite::params![snap_key, snap_val, sync2_str],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    history::projection::record_sync_projection_tx(
                        &tx,
                        "machine:m-1",
                        Some("acct-1"),
                        true,
                        Some(1_700_000_010),
                        &[history::projection::ProjectionIngestEvent {
                            dedup_key: "d3".into(),
                            rating_key: "rk-2".into(),
                            section_key: "1".into(),
                            catalog_item_id: "cat-2".into(),
                            title: "Second Film".into(),
                            account_id: "acct-1".into(),
                            viewed_at_epoch: 1_700_000_010,
                        }],
                    )?;
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                })
                .await
                .unwrap();
            }
        });

        let mut readers = Vec::new();
        for _ in 0..8 {
            let eng = engine.clone();
            readers.push(tokio::spawn(async move {
                eng.scoped_combined_history("admin-1", "acct-1", "1")
                    .await
                    .unwrap()
            }));
        }

        writer.await.unwrap();
        for reader in readers {
            let out = reader.await.unwrap();
            let tuple = (
                out["plex_observed"].as_u64().unwrap(),
                out["local_stops"].as_u64().unwrap(),
                out["observed_count"].as_u64().unwrap(),
                out["watermark_epoch"].as_i64().unwrap(),
            );
            assert!(
                tuple == (2, 1, 3, 1_700_000_002) || tuple == (3, 2, 5, 1_700_000_010),
                "observed torn combined history snapshot: {tuple:?}"
            );
        }

        let after = engine
            .scoped_combined_history("admin-1", "acct-1", "1")
            .await
            .unwrap();
        assert_eq!(after["plex_observed"], json!(3));
        assert_eq!(after["local_stops"], json!(2));
        assert_eq!(after["observed_count"], json!(5));
        assert_eq!(after["completeness"], json!("complete"));
        assert_eq!(after["total_count"], json!(5));
        assert_eq!(after["watermark_epoch"], json!(1_700_000_010));
    }

    #[tokio::test]
    async fn combined_history_snapshot_cross_server_isolation() {
        let (_dir, db, mut cfg, engine) = setup_combined_fixture(vec![valid_link()]).await;

        // Seed projection data for a second Plex server ("machine:m-2") with the same
        // account and section key; it must never bleed into "machine:m-1".
        history::projection::record_sync_projection(
            &db,
            "machine:m-2",
            Some("acct-1"),
            true,
            Some(1_800_000_000),
            &[history::projection::ProjectionIngestEvent {
                dedup_key: "d-m2".into(),
                rating_key: "rk-1".into(),
                section_key: "1".into(),
                catalog_item_id: "cat-1".into(),
                title: "Foreign Server Film".into(),
                account_id: "acct-1".into(),
                viewed_at_epoch: 1_800_000_000,
            }],
        )
        .await
        .unwrap();

        let out = engine
            .scoped_combined_history("admin-1", "acct-1", "1")
            .await
            .unwrap();
        assert_eq!(out["plex_observed"], json!(2));
        assert_eq!(out["local_stops"], json!(1));
        assert_eq!(out["observed_count"], json!(3));
        assert_eq!(out["watermark_epoch"], json!(1_700_000_002));

        // Switching active server scope to m-2 while pinned to m-1 must fail closed.
        db.set_kv(KV_ACTIVE_SERVER_SCOPE, &Value::String("machine:m-2".into()))
            .await
            .unwrap();
        let err = engine
            .scoped_combined_history("admin-1", "acct-1", "1")
            .await
            .unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(!err.to_string().contains("m-2"));

        // Re-pinning config to m-2 without matching active scope/snapshot also fails closed.
        let mut m2_link = valid_link();
        m2_link.machine_id = "m-2".into();
        cfg.plex.machine_id = Some("m-2".into());
        cfg.plex.history_links = vec![m2_link];
        engine.update_config(&cfg);
        {
            let mut g = engine.live.write().unwrap();
            g.health = PlexHealth::Connected {
                machine_id: "m-2".into(),
                version: None,
                friendly_name: None,
                latency_ms: 1,
            };
            g.last_sessions_at = Some(Utc::now());
        }
        let err_m2 = engine
            .scoped_combined_history("admin-1", "acct-1", "1")
            .await
            .unwrap_err();
        assert!(matches!(err_m2, MonarrError::Policy(_)));
        assert!(!err_m2.to_string().contains("m-2"));
    }
}
