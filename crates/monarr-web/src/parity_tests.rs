//! Comprehensive integration tests for Stage 3C parity REST routes, compat shims,
//! Argon2id/RBAC session middleware, qBit ControlPlane bridge, and live WebSocket parity events.

use crate::auth::Argon2idPasswordHasher;
use crate::{build_router, WebAppState};
use async_trait::async_trait;
use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use chrono::Utc;
use monarr_core::config::WebConfig;
use monarr_core::{
    EventBus, MediaKind, ModuleDescriptor, ModuleId, ModuleState, MonarrError, MonarrEvent, Result,
    SecretString, TransferBackendKind,
};
use monarr_kernel::ControlPlane;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

struct ParityMockControl;

#[async_trait]
impl ControlPlane for ParityMockControl {
    async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
        Ok(())
    }
    async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
        Ok(())
    }
    async fn status_json(&self) -> Result<Value> {
        Ok(json!({ "ok": true }))
    }

    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        vec![]
    }

    async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
        Ok(ModuleDescriptor {
            id,
            display_name: "mock".to_string(),
            description: "mock".to_string(),
            compiled: true,
            enabled,
            state: ModuleState::Running,
            last_error: None,
        })
    }

    async fn get_redacted_config(&self) -> Result<Value> {
        Ok(json!({ "crossseed": { "enabled": true, "webhook_secret": "***" } }))
    }

    async fn patch_config(&self, patch: Value) -> Result<Value> {
        Ok(patch)
    }

    async fn list_indexers(&self) -> Result<Value> {
        Ok(json!([{ "id": "idx1", "name": "MockIndexer", "protocol": "torznab", "enabled": true }]))
    }

    async fn upsert_native_indexer(&self, req: Value) -> Result<Value> {
        Ok(req)
    }

    async fn delete_native_indexer(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn test_indexer(&self, id: &str) -> Result<String> {
        Ok(format!("ok:{id}"))
    }

    async fn search_indexers(&self, _q: monarr_core::SearchQuery) -> Result<Value> {
        Ok(json!({
            "results": [{
                "title": "Dune.2021.1080p.BluRay",
                "guid": "guid-1",
                "indexer": "idx1",
                "size_bytes": 1024_u64 * 1024 * 1024,
                "seeders": 50,
                "leechers": 2,
                "download_url": "https://example.invalid/dl/1.torrent"
            }]
        }))
    }

    // Wave 01 & 02: Library Wall, Delete, TV/Movie Edit, Import Lists, Exclusions, Profiles, Discover
    async fn list_catalog_wall_items(&self, kind: MediaKind) -> Result<Value> {
        Ok(
            json!({ "kind": format!("{kind:?}"), "items": [{ "id": "tv-1", "title": "Show" }], "total": 1 }),
        )
    }

    async fn catalog_delete_preview(&self, id: &str) -> Result<Value> {
        Ok(json!({ "id": id, "files": 2, "hardlink_safe": true }))
    }

    async fn delete_catalog_item(&self, id: &str, opts: Value) -> Result<Value> {
        Ok(json!({ "deleted": id, "opts": opts }))
    }

    async fn bulk_delete_catalog_items(&self, req: Value) -> Result<Value> {
        Ok(json!({ "bulk_deleted": req }))
    }

    async fn delete_media_file(&self, id: &str, file_id: &str, opts: Value) -> Result<Value> {
        Ok(json!({ "item_id": id, "file_id": file_id, "opts": opts }))
    }

    async fn probe_media_file(&self, id: &str, file_id: &str) -> Result<Value> {
        Ok(json!({ "item_id": id, "file_id": file_id, "codec": "hevc" }))
    }

    async fn update_tv_series(&self, id: &str, patch: Value) -> Result<Value> {
        Ok(json!({ "id": id, "patched": patch }))
    }

    async fn bulk_edit_tv_series(&self, req: Value) -> Result<Value> {
        Ok(json!({ "edited": req }))
    }

    async fn set_tv_season_monitored(
        &self,
        id: &str,
        season: i32,
        monitored: bool,
    ) -> Result<Value> {
        Ok(json!({ "id": id, "season": season, "monitored": monitored }))
    }

    async fn movie_update_patch(&self, id: &str, patch: Value) -> Result<Value> {
        Ok(json!({ "id": id, "patched": patch }))
    }

    async fn list_import_lists(&self, kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!([{ "id": "1", "name": "Trakt Popular", "kind": kind.map(|k| format!("{k:?}")) }]))
    }

    async fn upsert_import_list(&self, cfg: Value) -> Result<Value> {
        Ok(json!({ "saved": cfg }))
    }

    async fn delete_import_list(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn sync_import_list(&self, id: &str) -> Result<Value> {
        Ok(json!({ "synced": id }))
    }

    async fn list_import_exclusions(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!([{ "id": "1", "tmdb_id": 603, "title": "The Matrix" }]))
    }

    async fn add_import_exclusion(&self, req: Value) -> Result<Value> {
        Ok(json!({ "added": req }))
    }

    async fn delete_import_exclusion(&self, id: &str) -> Result<Value> {
        Ok(json!({ "removed": id }))
    }

    async fn delay_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!([{ "id": "1", "preferred_protocol": "torrent" }]))
    }

    async fn upsert_delay_profile(&self, profile: Value) -> Result<Value> {
        Ok(profile)
    }

    async fn delete_delay_profile(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn release_profiles_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!([{ "id": "1", "required": ["x265"] }]))
    }

    async fn upsert_release_profile(&self, profile: Value) -> Result<Value> {
        Ok(profile)
    }

    async fn delete_release_profile(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn movie_discover_recommendations(&self) -> Result<Value> {
        Ok(json!({ "results": [{ "title": "Discover Film", "tmdb_id": 123 }] }))
    }

    async fn movie_collections_list(&self) -> Result<Value> {
        Ok(json!([{ "id": "col-1", "title": "Dune Collection" }]))
    }

    async fn get_movie_collection_detail(&self, id: &str) -> Result<Value> {
        Ok(json!({ "id": id, "title": "Dune Collection" }))
    }

    async fn update_movie_collection(&self, id: &str, patch: Value) -> Result<Value> {
        Ok(json!({ "id": id, "patch": patch }))
    }

    async fn movie_collection_delete(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn sync_movie_collections(&self, id: Option<&str>, force: bool) -> Result<Value> {
        Ok(json!({ "synced": id.unwrap_or("all"), "force": force }))
    }

    async fn retention_queue_execute(&self, dry_run: Option<bool>) -> Result<Value> {
        Ok(json!({ "executed": true, "dry_run": dry_run.unwrap_or(true) }))
    }

    // Wave 03: Indexers / Prowlarr / Torznab
    async fn indexer_telemetry_summary(&self) -> Result<Value> {
        Ok(json!({ "indexers": [{ "id": "idx1", "health": "healthy", "avg_latency_ms": 42 }] }))
    }

    async fn patch_runtime_indexer(&self, id: &str, patch: Value) -> Result<Value> {
        Ok(json!({ "id": id, "updated": patch }))
    }

    async fn reset_indexer_circuit(&self, id: &str) -> Result<Value> {
        Ok(json!({ "id": id, "circuit": "closed" }))
    }

    async fn torznab_proxy_request(
        &self,
        indexer_id: Option<&str>,
        query_params: BTreeMap<String, String>,
    ) -> Result<Value> {
        let t = query_params
            .get("t")
            .map(String::as_str)
            .unwrap_or("search");
        let xml = if t == "caps" {
            r#"<?xml version="1.0" encoding="UTF-8"?><caps><searching><search available="yes"/></searching></caps>"#.to_string()
        } else {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel><title>{}</title><item><title>Dune.2021.1080p.BluRay</title><guid>guid-1</guid></item></channel></rss>"#,
                indexer_id.unwrap_or("all")
            )
        };
        Ok(json!({
            "status_code": 200,
            "content_type": "application/xml; charset=utf-8",
            "body": xml
        }))
    }

    async fn torznab_download_request(
        &self,
        indexer_id: &str,
        token: &str,
    ) -> Result<(Vec<u8>, String, String)> {
        Ok((
            format!("d8:announce10:http://t/ee-{indexer_id}-{token}").into_bytes(),
            "application/x-bittorrent".to_string(),
            "test.torrent".to_string(),
        ))
    }

    // Wave 04: Recyclarr
    async fn delete_quality_profile(&self, id: &str, reassign_to: Option<&str>) -> Result<Value> {
        if reassign_to.is_none() && id == "1" {
            return Err(MonarrError::Policy(
                "conflict: quality profile 1 is in use by 2 library items".into(),
            ));
        }
        Ok(json!({ "deleted": id, "reassigned_to": reassign_to }))
    }

    async fn delete_custom_format(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn preview_naming(&self, kind: MediaKind, patch: Value) -> Result<Value> {
        Ok(
            json!({ "kind": format!("{kind:?}"), "preview": "Movie Title (2024)/Movie Title (2024).mkv", "patch": patch }),
        )
    }

    async fn list_policy_configs(&self) -> Result<Value> {
        Ok(json!([{ "id": "rec-1", "name": "TRaSH-1080p" }]))
    }

    async fn upsert_policy_config(&self, cfg: Value) -> Result<Value> {
        Ok(cfg)
    }

    async fn delete_policy_config(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn import_recyclarr_yaml(&self, yaml: &str, dry_run: bool) -> Result<Value> {
        Ok(json!({ "imported_bytes": yaml.len(), "dry_run": dry_run }))
    }

    async fn sync_policy_bundle(&self, bundle_id: &str, dry_run: Option<bool>) -> Result<Value> {
        Ok(json!({ "synced": bundle_id, "dry_run": dry_run.unwrap_or(false) }))
    }

    // Wave 05: Racer / Autobrr
    async fn racer_status(&self) -> Result<Value> {
        Ok(json!({ "enabled": true, "networks": 1, "listen_only": false }))
    }

    async fn racer_set_listen_only(&self, listen_only: bool) -> Result<Value> {
        Ok(json!({ "listen_only": listen_only }))
    }

    async fn racer_definitions(&self) -> Result<Value> {
        Ok(json!([{ "id": "def-btn", "name": "BTN" }]))
    }

    async fn racer_list_networks(&self) -> Result<Value> {
        Ok(json!([{ "id": "net-1", "server": "irc.example.invalid" }]))
    }

    async fn racer_upsert_network(&self, net: Value) -> Result<Value> {
        Ok(net)
    }

    async fn racer_delete_network(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn racer_reconnect_network(&self, id: &str, ack_kill_switch: bool) -> Result<Value> {
        Ok(json!({ "reconnecting": id, "ack_kill_switch": ack_kill_switch }))
    }

    async fn list_racer_filters(&self) -> Result<Value> {
        Ok(json!({ "filters": [{ "id": "flt-1" }] }))
    }

    async fn upsert_racer_filter(&self, body: Value) -> Result<Value> {
        Ok(body)
    }

    async fn delete_racer_filter(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn racer_test_filter(&self, req: Value) -> Result<Value> {
        Ok(json!({ "matched": true, "req": req }))
    }

    async fn racer_list_actions(&self) -> Result<Value> {
        Ok(json!({ "actions": [{ "id": "act-1", "kind": "qbittorrent" }] }))
    }

    async fn racer_upsert_action(&self, action: Value) -> Result<Value> {
        Ok(action)
    }

    async fn racer_delete_action(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn racer_query_announces(&self, query: Value) -> Result<Value> {
        Ok(json!({ "query": query, "items": [{ "id": "ann-1" }] }))
    }

    async fn racer_replay_announce(&self, id: &str) -> Result<Value> {
        Ok(json!({ "id": id, "replayed": true }))
    }

    // Wave 06: ytdl-sub / Feeds
    async fn youtube_channels_list(&self, _q: Value) -> Result<Value> {
        Ok(json!({ "channels": [{ "id": "PL1", "kind": "playlist", "title": "Tech Talks" }] }))
    }

    async fn youtube_list_presets(&self) -> Result<Value> {
        Ok(json!([{ "id": "yt-4k", "name": "Plex TV Date" }]))
    }

    async fn youtube_upsert_preset(&self, preset: Value) -> Result<Value> {
        Ok(preset)
    }

    async fn youtube_delete_preset(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn youtube_preview_preset(&self, req: Value) -> Result<Value> {
        Ok(json!({ "path": "Shows/Channel/S2026E01.mkv", "req": req }))
    }

    async fn youtube_save_cookies(&self, cookies_txt: &str) -> Result<Value> {
        Ok(json!({ "saved_bytes": cookies_txt.len() }))
    }

    async fn youtube_clear_cookies(&self) -> Result<Value> {
        Ok(json!({ "cleared": true }))
    }

    async fn youtube_import_takeout(&self, req: Value) -> Result<Value> {
        Ok(json!({
            "source": "takeout_csv",
            "summary": { "total_fetched": 2, "added": 2, "updated": 0, "marked_unsubscribed": 0 },
            "req": req
        }))
    }

    async fn youtube_sync_cookies_subscriptions(&self, req: Value) -> Result<Value> {
        Ok(json!({
            "source": "cookies_sync",
            "summary": { "total_fetched": 3, "added": 3, "updated": 0, "marked_unsubscribed": 0 },
            "req": req
        }))
    }

    async fn youtube_import_ytdl_sub(&self, req: Value) -> Result<Value> {
        Ok(json!({ "imported": true, "req": req }))
    }

    async fn youtube_progress(&self) -> Result<Value> {
        Ok(json!({ "active": [] }))
    }

    async fn rss_list_feeds(&self) -> Result<Value> {
        Ok(json!([{ "id": "rss-1", "title": "Show RSS" }]))
    }

    async fn rss_add_feed(&self, req: Value) -> Result<Value> {
        Ok(req)
    }

    async fn rss_update_feed(&self, id: &str, patch: Value) -> Result<Value> {
        Ok(json!({ "id": id, "patch": patch }))
    }

    async fn rss_delete_feed(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn rss_poll_feed(&self, id: &str) -> Result<Value> {
        Ok(json!({ "polled": id }))
    }

    async fn rss_list_items(&self, feed_id: &str, status: Option<&str>) -> Result<Value> {
        Ok(json!({ "feed_id": feed_id, "status": status, "items": [] }))
    }

    async fn rss_item_action(&self, id: &str, action: &str) -> Result<Value> {
        Ok(json!({ "id": id, "action": action }))
    }

    // Wave 07: Cross-Seed
    async fn crossseed_status(&self) -> Result<Value> {
        Ok(json!({ "enabled": true, "matches": 4 }))
    }

    async fn crossseed_diagnose_links(&self) -> Result<Value> {
        Ok(json!({ "hardlink_ok": true }))
    }

    async fn crossseed_matches(&self, filter: Value) -> Result<Value> {
        Ok(json!({ "filter": filter, "matches": [{ "id": "xm-1" }] }))
    }

    async fn crossseed_search_scan(&self, req: Value) -> Result<Value> {
        Ok(json!({ "queued": true, "req": req }))
    }

    async fn crossseed_scan(&self, torrent_bytes: Vec<u8>, dry_run: bool) -> Result<Value> {
        Ok(json!({ "bytes": torrent_bytes.len(), "dry_run": dry_run }))
    }

    async fn crossseed_webhook(&self, req: Value) -> Result<Value> {
        Ok(json!({ "webhook_ok": true, "req": req }))
    }

    async fn crossseed_announce(&self, req: Value) -> Result<Value> {
        Ok(json!({ "announce_ok": true, "req": req }))
    }

    async fn crossseed_plan_season_pack(&self, req: Value) -> Result<Value> {
        Ok(json!({ "planned": true, "req": req }))
    }

    // Wave 08: Guardian / Orphans / Hygiene
    async fn guardian_rules_list(&self) -> Result<Value> {
        Ok(json!([{ "id": "gr-1", "kind": "automation" }]))
    }

    async fn guardian_upsert_rule(&self, kind: &str, rule: Value) -> Result<Value> {
        Ok(json!({ "kind": kind, "rule": rule }))
    }

    async fn guardian_delete_rule(&self, kind: &str, id: &str) -> Result<Value> {
        Ok(json!({ "kind": kind, "deleted": id }))
    }

    async fn guardian_run_automation(&self, dry_run: Option<bool>) -> Result<Value> {
        Ok(json!({ "dry_run": dry_run.unwrap_or(true), "tags_added": 2 }))
    }

    async fn guardian_list_orphans(
        &self,
        state: Option<String>,
        limit: usize,
        offset: usize,
    ) -> Result<Value> {
        let mut items = vec![json!({
            "id": "orp-1",
            "original_path": "/data/orphans/foo.mkv",
            "state": "detected"
        })];
        if let Some(want) = state.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            items.retain(|o| {
                o.get("state")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case(want))
            });
        }
        let total = items.len();
        let page: Vec<Value> = items.into_iter().skip(offset).take(limit).collect();
        Ok(json!({ "total": total, "limit": limit, "offset": offset, "items": page }))
    }

    async fn guardian_scan_orphans(&self) -> Result<Value> {
        Ok(json!({ "found": 1, "orphans": [{ "id": "orp-1", "path": "/data/orphans/foo.mkv" }] }))
    }

    async fn guardian_stage_orphans(
        &self,
        ids: Option<Vec<String>>,
        dry_run: Option<bool>,
    ) -> Result<Value> {
        Ok(json!({ "staged": ids, "dry_run": dry_run.unwrap_or(true) }))
    }

    async fn guardian_restore_orphan(&self, id: &str) -> Result<Value> {
        Ok(json!({ "restored": id }))
    }

    async fn guardian_purge_orphans(&self, dry_run: Option<bool>) -> Result<Value> {
        Ok(json!({ "purged": 1, "dry_run": dry_run.unwrap_or(true) }))
    }

    async fn cleanuperr_history(&self, limit: usize) -> Result<Value> {
        Ok(json!({ "limit": limit, "events": [] }))
    }

    async fn cleanuperr_execute(&self, dry_run: Option<bool>) -> Result<Value> {
        Ok(json!({ "dry_run": dry_run.unwrap_or(true), "strikes": 0 }))
    }

    // Wave 09: Bazarr Subtitles & PostProcess
    async fn wanted_missing(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!({ "items": [] }))
    }

    async fn subtitles_list_profiles(&self) -> Result<Value> {
        Ok(json!([{ "id": "sp-en", "languages": ["en"] }]))
    }

    async fn subtitles_upsert_profile(&self, profile: Value) -> Result<Value> {
        Ok(profile)
    }

    async fn subtitles_delete_profile(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn subtitles_set_item_profile(&self, item_id: &str, profile_id: &str) -> Result<Value> {
        Ok(json!({ "item_id": item_id, "profile_id": profile_id }))
    }

    async fn subtitles_item_tracks(&self, item_id: &str) -> Result<Value> {
        Ok(json!({ "item_id": item_id, "tracks": [{ "id": "trk-1", "lang": "en" }] }))
    }

    async fn subtitles_search_item(&self, item_id: &str, file_id: Option<&str>) -> Result<Value> {
        Ok(json!({ "item_id": item_id, "file_id": file_id, "hits": [] }))
    }

    async fn subtitles_download(&self, req: Value) -> Result<Value> {
        Ok(json!({ "downloaded": true, "req": req }))
    }

    async fn subtitles_sync(&self, req: Value) -> Result<Value> {
        Ok(json!({ "synced": true, "req": req }))
    }

    async fn subtitles_blacklist(&self, item_id: Option<&str>) -> Result<Value> {
        Ok(json!({ "item_id": item_id, "blacklisted": [] }))
    }

    async fn subtitles_history(&self, limit: usize) -> Result<Value> {
        Ok(json!({ "limit": limit, "items": [] }))
    }

    async fn postprocess_list_jobs(&self, _status: Option<&str>, limit: usize) -> Result<Value> {
        Ok(json!({ "limit": limit, "jobs": [{ "id": "job-1", "state": "queued" }] }))
    }

    async fn postprocess_enqueue_job(&self, req: Value) -> Result<Value> {
        Ok(json!({ "enqueued": true, "req": req }))
    }

    async fn postprocess_retry_job(&self, id: &str) -> Result<Value> {
        Ok(json!({ "retried": id }))
    }

    async fn postprocess_cancel_job(&self, id: &str) -> Result<Value> {
        Ok(json!({ "cancelled": id }))
    }

    // Wave 10: Seerr / Auth / Issues / Notifications
    async fn seerr_auth_check(&self) -> Result<Value> {
        Ok(json!({ "setup_required": false }))
    }

    async fn seerr_authenticate_local(&self, username: &str, password: &str) -> Result<Value> {
        if username == "alice" && password == "secret-pw" {
            return Ok(json!({
                "token": "tok-requester-1",
                "user": { "id": "u-req", "username": "alice", "role": "requester" }
            }));
        }
        Err(MonarrError::Policy("invalid credentials".into()))
    }

    async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
        match token {
            "tok-requester-1" => Ok(json!({
                "valid": true,
                "user": {
                    "id": "u-req",
                    "username": "alice",
                    "role": "requester",
                    "movie_quota_limit": 5,
                    "tv_quota_limit": 3
                }
            })),
            "tok-admin-1" => Ok(json!({
                "valid": true,
                "user": { "id": "u-admin", "username": "root", "role": "admin" }
            })),
            _ => Ok(json!({ "valid": false })),
        }
    }

    async fn seerr_logout_session(&self, _token: &str) -> Result<Value> {
        Ok(json!({ "revoked": true }))
    }

    async fn seerr_list_users(&self) -> Result<Value> {
        Ok(json!([{ "id": "u-req", "username": "alice", "role": "requester" }]))
    }

    async fn seerr_create_user(&self, req: Value) -> Result<Value> {
        Ok(req)
    }

    async fn seerr_update_user(&self, id: &str, patch: Value) -> Result<Value> {
        Ok(json!({ "id": id, "patch": patch }))
    }

    async fn seerr_delete_user(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn seerr_list_invites(&self) -> Result<Value> {
        Ok(json!([{ "code": "INV-1" }]))
    }

    async fn seerr_create_invite(&self, req: Value) -> Result<Value> {
        Ok(json!({ "code": "INV-NEW", "req": req }))
    }

    async fn seerr_delete_invite(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn seerr_redeem_invite(&self, req: Value) -> Result<Value> {
        Ok(json!({ "token": "tok-requester-1", "req": req }))
    }

    async fn seerr_user_quota(&self, user_id: &str) -> Result<Value> {
        Ok(json!({ "user_id": user_id, "movie_used": 1, "movie_limit": 5 }))
    }

    async fn list_requests(&self) -> Result<Value> {
        Ok(json!([{ "id": "req-1", "title": "Dune" }]))
    }

    async fn seerr_submit_rich_request(&self, req: Value) -> Result<Value> {
        Ok(json!({ "id": "req-99", "status": "pending", "req": req }))
    }

    async fn seerr_approve_request_rich(&self, id: &str, opts: Value) -> Result<Value> {
        Ok(json!({ "id": id, "status": "approved", "opts": opts }))
    }

    async fn seerr_list_issues(&self, _filter: Value) -> Result<Value> {
        Ok(json!([{ "id": "iss-1", "title": "Audio out of sync", "status": "open" }]))
    }

    async fn seerr_report_issue(&self, req: Value) -> Result<Value> {
        Ok(json!({ "id": "iss-2", "req": req }))
    }

    async fn seerr_add_issue_comment(&self, issue_id: &str, req: Value) -> Result<Value> {
        Ok(json!({ "issue_id": issue_id, "comment": req }))
    }

    async fn seerr_resolve_issue(&self, issue_id: &str, resolved_by: &str) -> Result<Value> {
        Ok(json!({ "issue_id": issue_id, "status": "resolved", "resolved_by": resolved_by }))
    }

    async fn notification_list_channels(&self) -> Result<Value> {
        Ok(json!([{ "id": "ch-discord", "kind": "discord" }]))
    }

    async fn notification_upsert_channel(&self, ch: Value) -> Result<Value> {
        Ok(ch)
    }

    async fn notification_delete_channel(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn notification_test_channel(&self, id: &str) -> Result<Value> {
        Ok(json!({ "tested": id, "ok": true }))
    }

    async fn notification_list_deliveries(&self, limit: usize) -> Result<Value> {
        Ok(json!({ "limit": limit, "deliveries": [] }))
    }

    async fn metadata_lookup(&self, kind: &str, query: &str, _year: Option<i32>) -> Result<Value> {
        Ok(json!({ "kind": kind, "query": query, "results": [] }))
    }

    // Wave 11: qBittorrent Bridge / BT Extensions
    async fn bt_export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
        Ok(format!("d8:infohash{}:{info_hash}e", info_hash.len()).into_bytes())
    }

    async fn bt_reannounce(&self, info_hash: &str) -> Result<Value> {
        Ok(json!({ "reannounced": info_hash }))
    }

    async fn bt_piece_states(&self, _info_hash: &str) -> Result<Value> {
        Ok(json!({ "pieces": [2, 1, 0, 2] }))
    }

    async fn bt_list_categories(&self, _instance_id: Option<&str>) -> Result<Value> {
        Ok(json!({ "categories": [{ "name": "tv", "save_path": "/data/tv" }] }))
    }

    async fn bt_upsert_category(
        &self,
        _instance_id: Option<&str>,
        name: &str,
        save_path: &str,
        download_path: Option<&str>,
    ) -> Result<Value> {
        Ok(json!({ "name": name, "save_path": save_path, "download_path": download_path }))
    }

    async fn bt_remove_categories(
        &self,
        _instance_id: Option<&str>,
        names: Vec<String>,
    ) -> Result<Value> {
        Ok(json!({ "removed": names }))
    }

    async fn bt_list_tags(&self, _instance_id: Option<&str>) -> Result<Value> {
        Ok(json!({ "tags": ["cross-seed", "4k"] }))
    }

    async fn bt_create_tags(&self, _instance_id: Option<&str>, tags: Vec<String>) -> Result<Value> {
        Ok(json!({ "created": tags }))
    }

    async fn bt_delete_tags(&self, _instance_id: Option<&str>, tags: Vec<String>) -> Result<Value> {
        Ok(json!({ "deleted": tags }))
    }

    async fn bt_set_queue_priority(&self, info_hash: &str, op: &str) -> Result<Value> {
        Ok(json!({ "hash": info_hash, "op": op }))
    }

    async fn bt_rename_file(
        &self,
        info_hash: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<Value> {
        Ok(json!({ "hash": info_hash, "old": old_path, "new": new_path }))
    }

    async fn bt_rename_folder(
        &self,
        info_hash: &str,
        old_path: &str,
        new_path: &str,
    ) -> Result<Value> {
        Ok(json!({ "hash": info_hash, "old": old_path, "new": new_path }))
    }

    async fn bt_set_file_priority(
        &self,
        info_hash: &str,
        file_indices: Vec<usize>,
        priority: u8,
    ) -> Result<Value> {
        Ok(json!({ "hash": info_hash, "files": file_indices, "priority": priority }))
    }

    async fn bt_toggle_sequential(&self, info_hash: &str) -> Result<Value> {
        Ok(json!({ "hash": info_hash, "sequential": true }))
    }

    async fn bt_toggle_first_last(&self, info_hash: &str) -> Result<Value> {
        Ok(json!({ "hash": info_hash, "first_last": true }))
    }

    async fn bt_set_share_limits(
        &self,
        info_hash: &str,
        ratio_limit: Option<f64>,
        seed_time_mins: Option<i64>,
    ) -> Result<Value> {
        Ok(json!({ "hash": info_hash, "ratio": ratio_limit, "seed_time_mins": seed_time_mins }))
    }

    // Wave 12: Kometa Collections & Overlays
    async fn kometa_list_rules(&self) -> Result<Value> {
        Ok(json!([{ "id": "km-1", "name": "IMDb Top 250" }]))
    }

    async fn kometa_upsert_rule(&self, rule: Value) -> Result<Value> {
        Ok(rule)
    }

    async fn kometa_delete_rule(&self, id: &str) -> Result<Value> {
        Ok(json!({ "deleted": id }))
    }

    async fn kometa_import_yaml(&self, yaml: &str, dry_run: bool) -> Result<Value> {
        Ok(json!({ "imported_bytes": yaml.len(), "dry_run": dry_run }))
    }

    async fn kometa_dry_run(&self, rule_ids: Option<Vec<String>>) -> Result<Value> {
        Ok(json!({ "dry_run": true, "rule_ids": rule_ids }))
    }

    async fn kometa_sync_plex(&self, req: Value) -> Result<Value> {
        Ok(json!({ "synced": true, "req": req }))
    }

    async fn kometa_overlay_status(&self) -> Result<Value> {
        Ok(json!({ "applied": 4 }))
    }

    async fn kometa_overlay_preview(&self, item_id: &str, req: Value) -> Result<Value> {
        Ok(json!({ "item_id": item_id, "preview": true, "req": req }))
    }

    async fn kometa_overlay_apply(&self, req: Value) -> Result<Value> {
        Ok(json!({ "applied": true, "req": req }))
    }

    async fn kometa_overlay_reset(&self, item_id: Option<&str>) -> Result<Value> {
        Ok(json!({ "reset": item_id.unwrap_or("all") }))
    }

    async fn plex_artwork_signed(
        &self,
        _item_id: &str,
        _exp: i64,
        _sig: &str,
    ) -> Result<(Vec<u8>, String)> {
        Ok((
            b"\xff\xd8\xff\xe0MOCKJPEG".to_vec(),
            "image/jpeg".to_string(),
        ))
    }
}

fn parity_state(token: Option<&str>) -> (WebAppState, EventBus) {
    let cfg = WebConfig {
        auth_token: token.map(|s| SecretString::new(s.to_string())),
        auth_bypass_local_lan: false,
        enable_sonarr_compat: true,
        enable_radarr_compat: true,
        enable_torznab_proxy: true,
        enable_requests_portal: true,
        torznab_api_key: Some(SecretString::new("tz-secret-key".to_string())),
        ..Default::default()
    };
    let events = EventBus::default();
    let state = WebAppState {
        cfg,
        control: Arc::new(ParityMockControl),
        mcp: None,
        events: events.clone(),
    };
    (state, events)
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    auth: Option<&str>,
    cookie: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = auth {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    if let Some(c) = cookie {
        builder = builder.header(header::COOKIE, c);
    }
    let req_body = if let Some(v) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        Body::from(v.to_string())
    } else {
        Body::empty()
    };
    let resp = app
        .clone()
        .oneshot(builder.body(req_body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 2 * 1024 * 1024).await.unwrap();
    let parsed = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes).to_string() }));
    (status, parsed)
}

#[tokio::test]
async fn parity_01_02_library_tv_movies_import_profiles_and_retention() {
    let (st, _) = parity_state(Some("adm-tok"));
    let app = build_router(st, None);

    let (s, v) = send(
        &app,
        "GET",
        "/api/v1/library/wall",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["total"], 1);

    let (s, _) = send(
        &app,
        "GET",
        "/api/v1/library/tv-1/delete-preview",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, v) = send(
        &app,
        "DELETE",
        "/api/v1/library/tv-1",
        Some("adm-tok"),
        None,
        Some(json!({"delete_files": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["deleted"], "tv-1");

    let (s, _) = send(
        &app,
        "DELETE",
        "/api/v1/tv/tv-1",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(
        &app,
        "DELETE",
        "/api/v1/movies/mv-1",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/library/bulk-delete",
        Some("adm-tok"),
        None,
        Some(json!({"ids": ["tv-1", "mv-1"]})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, _) = send(
        &app,
        "DELETE",
        "/api/v1/library/tv-1/files/f-1",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/library/tv-1/files/f-1/probe",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["codec"], "hevc");

    let (s, v) = send(
        &app,
        "PATCH",
        "/api/v1/tv/tv-1",
        Some("adm-tok"),
        None,
        Some(json!({"monitored": true})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["patched"]["monitored"], true);

    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/tv/bulk-edit",
        Some("adm-tok"),
        None,
        Some(json!({"ids": ["tv-1"], "monitored": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/tv/tv-1/seasons/2/monitored",
        Some("adm-tok"),
        None,
        Some(json!({"monitored": true})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, v) = send(
        &app,
        "PATCH",
        "/api/v1/movies/mv-1",
        Some("adm-tok"),
        None,
        Some(json!({"minimum_availability": "released", "tags": ["4k"]})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["patched"]["minimum_availability"], "released");

    let (s, _) = send(
        &app,
        "GET",
        "/api/v1/movies/discover",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(
        &app,
        "GET",
        "/api/v1/movies/collections/col-1",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/movies/collections/sync",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    for (m, u, b) in [
        ("GET", "/api/v1/import-lists", None),
        (
            "POST",
            "/api/v1/import-lists",
            Some(json!({"name": "IMDb"})),
        ),
        (
            "PUT",
            "/api/v1/import-lists/il-1",
            Some(json!({"name": "IMDb"})),
        ),
        ("POST", "/api/v1/import-lists/il-1/sync", None),
        ("DELETE", "/api/v1/import-lists/il-1", None),
        ("GET", "/api/v1/import-exclusions", None),
        (
            "POST",
            "/api/v1/import-exclusions",
            Some(json!({"tmdb_id": 603})),
        ),
        ("DELETE", "/api/v1/import-exclusions/ex-1", None),
        (
            "POST",
            "/api/v1/profiles/delay",
            Some(json!({"preferred_protocol": "usenet"})),
        ),
        (
            "PUT",
            "/api/v1/profiles/delay/1",
            Some(json!({"preferred_protocol": "torrent"})),
        ),
        ("DELETE", "/api/v1/profiles/delay/1", None),
        (
            "POST",
            "/api/v1/profiles/release",
            Some(json!({"required": ["hdr"]})),
        ),
        (
            "PUT",
            "/api/v1/profiles/release/1",
            Some(json!({"required": ["dv"]})),
        ),
        ("DELETE", "/api/v1/profiles/release/1", None),
        (
            "POST",
            "/api/v1/retention/execute",
            Some(json!({"dry_run": true})),
        ),
        (
            "POST",
            "/api/v1/retention/items/mv-1/exempt",
            Some(json!({"exempt": true})),
        ),
    ] {
        let (st_code, _) = send(&app, m, u, Some("adm-tok"), None, b).await;
        assert!(st_code.is_success(), "{m} {u} returned {st_code}");
    }
}

#[tokio::test]
async fn parity_03_04_prowlarr_torznab_and_recyclarr_409_conflict() {
    let (st, _) = parity_state(Some("adm-tok"));
    let app = build_router(st, None);

    let (s, _) = send(
        &app,
        "GET",
        "/api/v1/indexers/telemetry",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(
        &app,
        "PATCH",
        "/api/v1/indexers/idx1",
        Some("adm-tok"),
        None,
        Some(json!({"enabled": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/indexers/idx1/reset-circuit",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let resp_bad = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/torznab/all/api?t=caps&apikey=wrong")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_bad.status(), StatusCode::UNAUTHORIZED);

    let resp_caps = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/torznab/idx1/api?t=search&q=dune&apikey=tz-secret-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_caps.status(), StatusCode::OK);
    let xml = String::from_utf8(
        to_bytes(resp_caps.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(xml.contains("Dune.2021.1080p.BluRay"));

    let resp_dl = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/torznab/idx1/download?token=guid-1&apikey=tz-secret-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_dl.status(), StatusCode::OK);

    for (m, u, b) in [
        ("GET", "/prowlarr/api/v1/system/status", None),
        ("GET", "/prowlarr/api/v1/health", None),
        ("GET", "/prowlarr/api/v1/indexer", None),
        ("GET", "/prowlarr/api/v1/indexerstatus", None),
        ("GET", "/prowlarr/api/v1/indexerstats", None),
        ("GET", "/prowlarr/api/v1/search?query=dune", None),
        ("POST", "/prowlarr/api/v1/tag", Some(json!({"label": "hd"}))),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(m)
                    .uri(u)
                    .header("x-api-key", "adm-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(
                        b.map(|v| Body::from(v.to_string()))
                            .unwrap_or_else(Body::empty),
                    )
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            resp.status().is_success(),
            "prowlarr {m} {u} returned {}",
            resp.status()
        );
    }

    // Recyclarr 04: 409 Conflict vs reassign_to=2 -> 200 OK
    let (s, _) = send(
        &app,
        "DELETE",
        "/api/v1/profiles/quality/1",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, v) = send(
        &app,
        "DELETE",
        "/api/v1/profiles/quality/1?reassign_to=2",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["reassigned_to"], "2");
    let (s, _) = send(
        &app,
        "DELETE",
        "/api/v1/profiles/custom-formats/9",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/naming/movie/preview",
        Some("adm-tok"),
        None,
        Some(json!({"format": "{Movie Title}"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(
        &app,
        "GET",
        "/api/v1/policy/configs",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/policy/import-yaml",
        Some("adm-tok"),
        None,
        Some(json!({"yaml": "sonarr: {}"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/policy/bundles/trakt/sync",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn parity_05_06_07_08_09_12_routes_and_crossseed_webhook_secret() {
    let (st, _) = parity_state(Some("adm-tok"));
    let app = build_router(st, None);

    // Cross-Seed webhook secret enforcement (rejects wrong/missing token, accepts valid token)
    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/crossseed/webhook",
        None,
        None,
        Some(json!({"name": "X"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/crossseed/webhook?apikey=adm-tok",
        None,
        None,
        Some(json!({"name": "X"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["webhook_ok"], true);
    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/crossseed/announce?apikey=adm-tok",
        None,
        None,
        Some(json!({"name": "X"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    for (m, u, b) in [
        // 05 Racer
        ("GET", "/api/v1/racer/settings", None),
        (
            "PATCH",
            "/api/v1/racer/settings",
            Some(json!({"listen_only": true})),
        ),
        ("GET", "/api/v1/racer/definitions", None),
        ("GET", "/api/v1/racer/networks", None),
        (
            "POST",
            "/api/v1/racer/networks",
            Some(json!({"server": "irc.test"})),
        ),
        ("POST", "/api/v1/racer/networks/net-1/reconnect", None),
        (
            "POST",
            "/api/v1/racer/filters/test",
            Some(json!({"title": "Show.S01E01"})),
        ),
        ("GET", "/api/v1/racer/actions", None),
        ("POST", "/api/v1/racer/actions/act-1/test", None),
        ("GET", "/api/v1/racer/announces", None),
        (
            "POST",
            "/api/v1/racer/announces/ann-1/replay",
            Some(json!({"dry_run": true})),
        ),
        // 06 ytdl-sub & Feeds
        ("GET", "/api/v1/youtube/playlists", None),
        ("GET", "/api/v1/youtube/presets", None),
        (
            "POST",
            "/api/v1/youtube/presets",
            Some(json!({"name": "4k"})),
        ),
        (
            "POST",
            "/api/v1/youtube/presets/preview",
            Some(json!({"preset": "4k"})),
        ),
        (
            "POST",
            "/api/v1/youtube/cookies",
            Some(json!({"cookies_txt": "# Netscape"})),
        ),
        ("DELETE", "/api/v1/youtube/cookies", None),
        (
            "POST",
            "/api/v1/youtube/import-ytdl-sub",
            Some(json!({"yaml": "presets: {}"})),
        ),
        ("GET", "/api/v1/youtube/progress", None),
        ("GET", "/api/v1/feeds/presets", None),
        ("GET", "/api/v1/feeds/rss", None),
        (
            "POST",
            "/api/v1/feeds/rss",
            Some(json!({"url": "https://example.invalid/rss"})),
        ),
        ("POST", "/api/v1/feeds/rss/rss-1/poll", None),
        ("GET", "/api/v1/feeds/rss/items", None),
        // 07 Cross-Seed
        ("GET", "/api/v1/crossseed/status", None),
        ("GET", "/api/v1/crossseed/link-diagnostics", None),
        ("GET", "/api/v1/crossseed/matches", None),
        (
            "POST",
            "/api/v1/crossseed/search",
            Some(json!({"dry_run": true})),
        ),
        ("GET", "/api/v1/crossseed/season-packs", None),
        (
            "POST",
            "/api/v1/crossseed/season-packs/plan",
            Some(json!({"series_id": "tv-1"})),
        ),
        ("GET", "/api/v1/crossseed/config", None),
        // 08 Guardian & Hygiene
        ("GET", "/api/v1/guardian/rules", None),
        (
            "POST",
            "/api/v1/guardian/rules/automation",
            Some(json!({"id": "r1"})),
        ),
        ("DELETE", "/api/v1/guardian/rules/automation/r1", None),
        (
            "POST",
            "/api/v1/guardian/automation/run",
            Some(json!({"dry_run": true})),
        ),
        ("GET", "/api/v1/guardian/orphans", None),
        ("POST", "/api/v1/guardian/orphans/scan", None),
        (
            "POST",
            "/api/v1/guardian/orphans/stage",
            Some(json!({"ids": ["orp-1"]})),
        ),
        (
            "POST",
            "/api/v1/guardian/orphans/purge",
            Some(json!({"dry_run": true})),
        ),
        ("POST", "/api/v1/guardian/orphans/orp-1/restore", None),
        ("GET", "/api/v1/hygiene/rules", None),
        ("GET", "/api/v1/hygiene/events", None),
        ("GET", "/api/v1/hygiene/history", None),
        (
            "POST",
            "/api/v1/hygiene/execute",
            Some(json!({"dry_run": true})),
        ),
        // 09 Bazarr & PostProcess
        ("GET", "/api/v1/subtitles/wanted", None),
        ("GET", "/api/v1/subtitles/profiles", None),
        (
            "POST",
            "/api/v1/subtitles/profiles",
            Some(json!({"name": "English"})),
        ),
        ("GET", "/api/v1/subtitles/providers", None),
        (
            "PUT",
            "/api/v1/subtitles/items/mv-1/profile",
            Some(json!({"profile_id": "sp-en"})),
        ),
        ("GET", "/api/v1/subtitles/items/mv-1/tracks", None),
        (
            "POST",
            "/api/v1/subtitles/items/mv-1/search",
            Some(json!({"lang": "en"})),
        ),
        (
            "POST",
            "/api/v1/subtitles/download",
            Some(json!({"id": "hit-1"})),
        ),
        (
            "POST",
            "/api/v1/subtitles/sync",
            Some(json!({"track_id": "trk-1"})),
        ),
        ("GET", "/api/v1/subtitles/blacklist", None),
        ("GET", "/api/v1/subtitles/history", None),
        ("GET", "/api/v1/postprocess/jobs", None),
        ("POST", "/api/v1/postprocess/jobs/job-1/retry", None),
        ("POST", "/api/v1/postprocess/jobs/job-1/cancel", None),
        // 12 Kometa
        ("GET", "/api/v1/collections/rules", None),
        (
            "POST",
            "/api/v1/collections/rules",
            Some(json!({"name": "Top 250"})),
        ),
        (
            "POST",
            "/api/v1/collections/import-yaml",
            Some(json!({"yaml": "collections: {}"})),
        ),
        ("POST", "/api/v1/collections/dry-run", None),
        ("POST", "/api/v1/collections/sync", None),
        ("POST", "/api/v1/collections/sync-plex", None),
        ("GET", "/api/v1/collections/overlays/status", None),
        (
            "POST",
            "/api/v1/collections/overlays/preview",
            Some(json!({"item_id": "mv-1"})),
        ),
        (
            "POST",
            "/api/v1/collections/overlays/apply",
            Some(json!({"item_id": "mv-1"})),
        ),
        (
            "POST",
            "/api/v1/collections/overlays/reset",
            Some(json!({"item_id": "mv-1"})),
        ),
    ] {
        let (st_code, _) = send(&app, m, u, Some("adm-tok"), None, b).await;
        assert!(st_code.is_success(), "{m} {u} returned {st_code}");
    }
}

#[tokio::test]
async fn parity_10_argon2id_rbac_sessions_requests_issues_and_notifications() {
    let hasher = Argon2idPasswordHasher::new();
    let hash = hasher.hash_password("hunter2-nas").await.unwrap();
    assert!(hasher.verify_password("hunter2-nas", &hash).await.unwrap());
    assert!(!hasher.verify_password("wrong-pass", &hash).await.unwrap());

    let (st, _) = parity_state(Some("adm-tok"));
    let app = build_router(st, None);

    let login_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"username": "alice", "password": "secret-pw"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login_resp.status(), StatusCode::OK);
    let set_cookie = login_resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(set_cookie.contains("monarr_session=tok-requester-1"));
    assert!(set_cookie.contains("HttpOnly"));

    let cookie = "monarr_session=tok-requester-1";

    let (s, me) = send(&app, "GET", "/api/v1/auth/me", None, Some(cookie), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(me["role"], "requester");
    assert_eq!(me["is_admin"], false);

    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/request",
        None,
        Some(cookie),
        Some(json!({"kind": "movie", "title": "Dune", "tmdb_id": 438631})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, _) = send(&app, "GET", "/api/v1/requests", None, Some(cookie), None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/issues",
        None,
        Some(cookie),
        Some(json!({"kind": "movie", "title": "Dune", "issue_type": "audio"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    // Portal form body: title + message only.
    let (s, iss) = send(
        &app,
        "POST",
        "/api/v1/issues",
        None,
        Some(cookie),
        Some(json!({"title": "Dune", "message": "no audio"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(iss["req"]["issue_type"], "other");
    assert_eq!(iss["req"]["kind"], "movie");
    // Issue category sent in `kind` is moved to issue_type.
    let (s, iss) = send(
        &app,
        "POST",
        "/api/v1/issues",
        None,
        Some(cookie),
        Some(json!({"kind": "video", "title": "Dune"})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(iss["req"]["issue_type"], "video");
    assert_eq!(iss["req"]["kind"], "movie");
    let (s, _) = send(
        &app,
        "GET",
        "/api/v1/discover/trending",
        None,
        Some(cookie),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    for admin_path in [
        "/api/v1/config",
        "/api/v1/secrets",
        "/api/v1/transfers",
        "/api/v1/auth/users",
        "/sonarr/api/v3/system/status",
        "/radarr/api/v3/system/status",
        "/qbit/api/v2/app/version",
    ] {
        let (s, _) = send(&app, "GET", admin_path, None, Some(cookie), None).await;
        assert_eq!(
            s,
            StatusCode::FORBIDDEN,
            "expected 403 for requester on {admin_path}"
        );
    }
    // Admin SPA URLs serve the static shell so the client can route a
    // requester to /requests; the data behind them stays admin-only.
    for shell_path in ["/overview", "/settings/indexers", "/ops/guardian"] {
        let (s, _) = send(&app, "GET", shell_path, None, Some(cookie), None).await;
        assert_ne!(
            s,
            StatusCode::FORBIDDEN,
            "requester should get the SPA shell for {shell_path}"
        );
    }
    let (s, _) = send(&app, "GET", "/api/v1/status", None, Some(cookie), None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = send(
        &app,
        "POST",
        "/mcp",
        None,
        Some(cookie),
        Some(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    for (m, u, b) in [
        ("GET", "/api/v1/auth/users", None),
        (
            "POST",
            "/api/v1/auth/users",
            Some(json!({"username": "bob"})),
        ),
        ("GET", "/api/v1/auth/invites", None),
        (
            "POST",
            "/api/v1/requests/req-1/approve",
            Some(json!({"quality_profile_id": 1})),
        ),
        (
            "POST",
            "/api/v1/issues/iss-1/resolve",
            Some(json!({"note": "fixed"})),
        ),
        ("GET", "/api/v1/notifications/channels", None),
        (
            "POST",
            "/api/v1/notifications/channels",
            Some(json!({"name": "Discord", "kind": "discord"})),
        ),
        ("GET", "/api/v1/notifications/deliveries", None),
    ] {
        let (s, _) = send(&app, m, u, Some("adm-tok"), None, b).await;
        assert!(s.is_success(), "admin {m} {u} returned {s}");
    }
}

#[tokio::test]
async fn parity_11_and_cleared_sonarr_radarr_compat_routes() {
    let (st, _) = parity_state(Some("adm-tok"));
    let app = build_router(st, None);

    for (m, u, b) in [
        ("GET", "/api/v1/transfers/categories", None),
        (
            "POST",
            "/api/v1/transfers/categories",
            Some(json!({"name": "movies", "save_path": "/data/movies"})),
        ),
        ("GET", "/api/v1/transfers/tags", None),
        (
            "POST",
            "/api/v1/transfers/tags",
            Some(json!({"tags": ["4k"]})),
        ),
        ("GET", "/api/v1/bt/categories", None),
        (
            "POST",
            "/api/v1/bt/categories",
            Some(json!({"name": "movies", "save_path": "/data/movies"})),
        ),
        ("GET", "/api/v1/bt/tags", None),
        ("POST", "/api/v1/bt/tags", Some(json!({"tags": ["4k"]}))),
        ("GET", "/api/v1/transfers/abc123/pieces", None),
        ("GET", "/api/v1/transfers/abc123/export", None),
        (
            "POST",
            "/api/v1/transfers/abc123/file-prio",
            Some(json!({"indices": [0], "priority": 7})),
        ),
        (
            "POST",
            "/api/v1/transfers/abc123/sequential",
            Some(json!({"enabled": true})),
        ),
        (
            "POST",
            "/api/v1/transfers/abc123/first-last",
            Some(json!({"enabled": true})),
        ),
        (
            "POST",
            "/api/v1/transfers/abc123/share-limits",
            Some(json!({"ratio_limit": 2.0})),
        ),
        ("POST", "/api/v1/transfers/abc123/reannounce", None),
        (
            "POST",
            "/api/v1/transfers/abc123/priority",
            Some(json!({"op": "top"})),
        ),
    ] {
        let (s, _) = send(&app, m, u, Some("adm-tok"), None, b).await;
        assert!(s.is_success(), "qbit/bt {m} {u} returned {s}");
    }

    for (m, u, b) in [
        (
            "POST",
            "/sonarr/api/v3/delayprofile",
            Some(json!({"preferredProtocol": "torrent"})),
        ),
        (
            "PUT",
            "/sonarr/api/v3/delayprofile/1",
            Some(json!({"preferredProtocol": "usenet"})),
        ),
        ("DELETE", "/sonarr/api/v3/delayprofile/1", None),
        (
            "POST",
            "/sonarr/api/v3/releaseprofile",
            Some(json!({"required": ["x265"]})),
        ),
        (
            "PUT",
            "/sonarr/api/v3/releaseprofile/1",
            Some(json!({"required": ["hdr"]})),
        ),
        ("DELETE", "/sonarr/api/v3/releaseprofile/1", None),
        ("GET", "/sonarr/api/v3/importlist", None),
        (
            "POST",
            "/sonarr/api/v3/importlist",
            Some(json!({"name": "Trakt"})),
        ),
        (
            "PUT",
            "/sonarr/api/v3/importlist/1",
            Some(json!({"name": "Trakt"})),
        ),
        ("DELETE", "/sonarr/api/v3/importlist/1", None),
        ("GET", "/sonarr/api/v3/importlistexclusion", None),
        (
            "POST",
            "/sonarr/api/v3/importlistexclusion",
            Some(json!({"tvdbId": 81189})),
        ),
        ("DELETE", "/sonarr/api/v3/importlistexclusion/1", None),
        (
            "DELETE",
            "/sonarr/api/v3/qualityprofile/1?reassign_to=2",
            None,
        ),
        ("DELETE", "/sonarr/api/v3/customformat/3", None),
        ("DELETE", "/radarr/api/v3/customformat/3", None),
        ("GET", "/radarr/api/v3/importlist", None),
        (
            "POST",
            "/radarr/api/v3/importlist",
            Some(json!({"name": "IMDb"})),
        ),
        (
            "PUT",
            "/radarr/api/v3/importlist/1",
            Some(json!({"name": "IMDb"})),
        ),
        ("DELETE", "/radarr/api/v3/importlist/1", None),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(m)
                    .uri(u)
                    .header("x-api-key", "adm-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(
                        b.map(|v| Body::from(v.to_string()))
                            .unwrap_or_else(Body::empty),
                    )
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(
            resp.status(),
            StatusCode::NOT_IMPLEMENTED,
            "{m} {u} still 501"
        );
        assert!(
            resp.status().is_success(),
            "{m} {u} returned {}",
            resp.status()
        );
    }

    let resp_409 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/sonarr/api/v3/qualityprofile/1")
                .header("x-api-key", "adm-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_409.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn websocket_forwards_all_11_parity_events() {
    let (st, events) = parity_state(Some("ws-tok"));
    let app = build_router(st, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET /ws/events?token=ws-tok HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();

    // Read until end of HTTP 101 headers; save any trailing bytes already received.
    let mut rx_buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 1024];
    let hdr_end = loop {
        let n = stream.read(&mut tmp).await.unwrap();
        assert!(n > 0, "eof before HTTP 101");
        rx_buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = rx_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&rx_buf[..hdr_end]).to_string();
    assert!(
        head.starts_with("HTTP/1.1 101"),
        "unexpected WS status: {head}"
    );
    rx_buf.drain(..hdr_end);

    let now = Utc::now();
    let parity_events = vec![
        MonarrEvent::FeedDownloadProgress {
            source_kind: "youtube".into(),
            item_id: "vid1".into(),
            channel_id: Some("ch1".into()),
            title: "Demo".into(),
            stage: "downloading".into(),
            percent: Some(50.0),
            downloaded_bytes: 512,
            total_bytes: Some(1024),
            speed_bps: Some(100),
            eta_secs: Some(5),
            at: now,
        },
        MonarrEvent::CrossSeedMatched {
            source_info_hash: "h1".into(),
            candidate_info_hash: "h2".into(),
            tracker: "btn".into(),
            injected: true,
            at: now,
        },
        MonarrEvent::PostProcessCompleted {
            module: ModuleId::MediaSubtitles,
            catalog_item_id: "mv-1".into(),
            media_file_id: "f-1".into(),
            dry_run: false,
            summary: "ok".into(),
            at: now,
        },
        MonarrEvent::MediaRequestUpdated {
            request_id: "req-1".into(),
            kind: MediaKind::Movie,
            title: "Dune".into(),
            status: "approved".into(),
            requested_by: "alice".into(),
            actor: Some("admin".into()),
            reason: None,
            at: now,
        },
        MonarrEvent::MediaIssueReported {
            issue_id: "iss-1".into(),
            kind: MediaKind::Movie,
            title: "Dune".into(),
            issue_type: "audio".into(),
            reported_by: "alice".into(),
            message: "desync".into(),
            at: now,
        },
        MonarrEvent::MediaIssueResolved {
            issue_id: "iss-1".into(),
            kind: MediaKind::Movie,
            title: "Dune".into(),
            resolved_by: "admin".into(),
            resolution_note: Some("resynced".into()),
            at: now,
        },
        MonarrEvent::GuardianAutomationCompleted {
            tags_added: 1,
            tags_removed: 0,
            categories_updated: 1,
            share_limits_updated: 1,
            dry_run: false,
            at: now,
        },
        MonarrEvent::RacerActionExecuted {
            announce_id: "a1".into(),
            filter_id: "f1".into(),
            filter_name: "4K".into(),
            action_type: "qbittorrent".into(),
            tracker: "ptp".into(),
            title: "Movie".into(),
            status: "ok".into(),
            detail: None,
            at: now,
        },
        MonarrEvent::PlexLibrarySynced {
            sections_synced: 2,
            items_synced: 100,
            matched_count: 98,
            at: now,
        },
        MonarrEvent::TransferShareLimitReached {
            info_hash: "h1".into(),
            name: "Movie".into(),
            backend: TransferBackendKind::Qbittorrent,
            reason: "ratio".into(),
            ratio: 2.0,
            seed_time_secs: 3600,
            inactive_secs: 0,
            at: now,
        },
        MonarrEvent::TransferDelta {
            instance_id: "qbit-main".into(),
            updated: vec![],
            removed: vec!["h2".into()],
            server_state: None,
            at: now,
        },
        MonarrEvent::ClientHealthChanged {
            instance_id: "qbit-main".into(),
            backend: TransferBackendKind::Qbittorrent,
            state: monarr_core::QbitSyncStateKind::Fresh,
            vpn_health: Some(monarr_core::QbitVpnHealth::BoundConnected),
            detail: None,
            at: now,
        },
        MonarrEvent::TransferFailed {
            info_hash: "h3".into(),
            catalog_item_id: Some("mv-1".into()),
            node_ids: vec![],
            kind: Some(MediaKind::Movie),
            release_title: "Bad.Release".into(),
            category: Some("movies".into()),
            verdict: "stalled".into(),
            reason: "dead".into(),
            should_blocklist: true,
            already_blocklisted: false,
            auto_retry: true,
            at: now,
        },
    ];

    for ev in &parity_events {
        events.publish(ev.clone());
    }

    // Parse unmasked RFC6455 server text frames until all 11 event types are seen.
    let mut received_types = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while received_types.len() < parity_events.len() {
        while rx_buf.len() < 2 {
            let n = tokio::time::timeout_at(deadline, stream.read(&mut tmp))
                .await
                .expect("ws frame timeout")
                .unwrap();
            assert!(n > 0, "ws eof");
            rx_buf.extend_from_slice(&tmp[..n]);
        }
        let b1 = rx_buf[1];
        let mut idx = 2;
        let len: usize = match b1 & 0x7f {
            126 => {
                while rx_buf.len() < 4 {
                    let n = stream.read(&mut tmp).await.unwrap();
                    rx_buf.extend_from_slice(&tmp[..n]);
                }
                idx = 4;
                u16::from_be_bytes([rx_buf[2], rx_buf[3]]) as usize
            }
            n => n as usize,
        };
        while rx_buf.len() < idx + len {
            let n = stream.read(&mut tmp).await.unwrap();
            rx_buf.extend_from_slice(&tmp[..n]);
        }
        let opcode = rx_buf[0] & 0x0f;
        let payload = rx_buf[idx..idx + len].to_vec();
        rx_buf.drain(..idx + len);
        if opcode == 0x01 {
            let v: Value = serde_json::from_slice(&payload).unwrap();
            if let Some(t) = v.get("type").and_then(Value::as_str) {
                received_types.push(t.to_string());
            }
        }
    }

    for expected in [
        "feed_download_progress",
        "cross_seed_matched",
        "post_process_completed",
        "media_request_updated",
        "media_issue_reported",
        "media_issue_resolved",
        "guardian_automation_completed",
        "racer_action_executed",
        "plex_library_synced",
        "transfer_share_limit_reached",
        "transfer_delta",
        "client_health_changed",
        "transfer_failed",
    ] {
        assert!(
            received_types.iter().any(|t| t == expected),
            "missing WS event type {expected} in {received_types:?}"
        );
    }

    srv.abort();
}

struct Fix01MockControl;

#[async_trait]
impl ControlPlane for Fix01MockControl {
    async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
        Ok(())
    }
    async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
        Ok(())
    }
    async fn status_json(&self) -> Result<Value> {
        Ok(json!({ "ok": true }))
    }

    async fn list_modules(&self) -> Vec<ModuleDescriptor> {
        vec![]
    }

    async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
        Ok(ModuleDescriptor {
            id,
            display_name: "mock".to_string(),
            description: "mock".to_string(),
            compiled: true,
            enabled,
            state: ModuleState::Running,
            last_error: None,
        })
    }

    async fn get_redacted_config(&self) -> Result<Value> {
        Ok(json!({
            "crossseed": { "enabled": true, "webhook_secret": "***" },
            "subtitles": { "providers": { "gestdown": { "enabled": true } } }
        }))
    }

    async fn patch_config(&self, patch: Value) -> Result<Value> {
        Ok(patch)
    }

    async fn list_library(
        &self,
        _kind: Option<MediaKind>,
    ) -> Result<Vec<monarr_core::CatalogItem>> {
        Ok(vec![monarr_core::CatalogItem {
            id: "lib-dune".into(),
            kind: MediaKind::Movie,
            title: "Dune".into(),
            year: Some(2021),
            external_id: Some("438631".into()),
            monitored: true,
            quality_profile: "UHD".into(),
            root_path: std::path::PathBuf::from("/movies/Dune (2021)"),
            status: "released".into(),
            metadata_json: json!({ "tmdb_id": 438631 }),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }])
    }

    async fn list_catalog_wall_items(&self, kind: MediaKind) -> Result<Value> {
        let items = match kind {
            MediaKind::Movie => json!([
                { "id": "mv-a", "title": "The Matrix", "kind": "movie" },
                { "id": "mv-b", "title": "A Quiet Place", "kind": "movie" },
            ]),
            MediaKind::Tv => json!([
                { "id": "tv-z", "title": "Zebra Show", "kind": "tv" },
            ]),
            MediaKind::Manga => json!([
                { "id": "mg-1", "title": "Berserk", "kind": "manga" },
            ]),
            _ => json!([]),
        };
        Ok(json!({ "kind": kind.as_str(), "items": items }))
    }

    async fn movie_update_patch(&self, id: &str, patch: Value) -> Result<Value> {
        Ok(json!({ "id": id, "patched": patch }))
    }

    async fn sync_policy_bundle(&self, bundle_id: &str, dry_run: Option<bool>) -> Result<Value> {
        Ok(json!({ "synced": bundle_id, "dry_run": dry_run }))
    }

    async fn racer_list_actions(&self) -> Result<Value> {
        Ok(
            json!({ "actions": [{ "id": "act-live", "name": "qbit", "action_type": "qbittorrent" }] }),
        )
    }

    async fn racer_upsert_action(&self, req: Value) -> Result<Value> {
        Ok(req)
    }

    async fn racer_test_filter(&self, req: Value) -> Result<Value> {
        Ok(json!({ "probed": true, "req": req }))
    }

    async fn crossseed_scan(&self, torrent_bytes: Vec<u8>, dry_run: bool) -> Result<Value> {
        Ok(json!({ "bytes": torrent_bytes.len(), "dry_run": dry_run }))
    }

    async fn crossseed_webhook(&self, payload: Value) -> Result<Value> {
        if payload.get("_auth_token").and_then(Value::as_str) == Some("wrong-secret") {
            return Err(MonarrError::Policy("unauthorized webhook secret".into()));
        }
        Ok(json!({ "webhook_ok": true, "payload": payload }))
    }

    async fn crossseed_plan_season_pack(&self, req: Value) -> Result<Value> {
        Ok(json!({ "migrated": true, "req": req }))
    }

    async fn subtitles_item_tracks(&self, item_id: &str) -> Result<Value> {
        if item_id.starts_with("__wanted__") {
            Ok(json!({
                "total": 2,
                "items": [
                    { "item_id": "mv-1", "lang": "en" },
                    { "item_id": "tv-1", "lang": "es" },
                ]
            }))
        } else {
            Ok(json!({ "item_id": item_id, "tracks": [] }))
        }
    }

    async fn subtitles_set_item_profile(&self, item_id: &str, profile_id: &str) -> Result<Value> {
        Ok(json!({ "item_id": item_id, "profile_id": profile_id }))
    }

    async fn subtitles_search_item(&self, item_id: &str, file_id: Option<&str>) -> Result<Value> {
        Ok(json!({ "item_id": item_id, "file_id": file_id, "candidates": [] }))
    }

    async fn subtitles_download(&self, req: Value) -> Result<Value> {
        Ok(json!({ "ok": true, "req": req }))
    }

    async fn subtitles_sync(&self, req: Value) -> Result<Value> {
        Ok(json!({ "synced": true, "req": req }))
    }

    async fn secrets_set(&self, key: &str, _req: Value) -> Result<Value> {
        Ok(json!({ "key": key, "saved": true }))
    }

    async fn secrets_list(&self) -> Result<Value> {
        Ok(json!({ "secrets": [{ "key": "media.opensubtitles_api_key", "configured": true }] }))
    }

    async fn kometa_overlay_preview(&self, item_id: &str, req: Value) -> Result<Value> {
        if req.get("__fetch_original").and_then(Value::as_bool) == Some(true) {
            use base64::Engine as _;
            return Ok(json!({
                "item_id": item_id,
                "bytes_base64": base64::engine::general_purpose::STANDARD.encode(b"ORIG_JPEG"),
                "content_type": "image/jpeg",
            }));
        }
        Ok(json!({ "item_id": item_id }))
    }

    async fn quality_profiles_list(&self, kind: Option<MediaKind>) -> Result<Value> {
        match kind {
            Some(MediaKind::Movie) => Ok(json!([
                { "id": "monarr:movie:uhd", "name": "UHD-2160p", "kind": "movie" }
            ])),
            _ => Ok(json!([
                { "id": "monarr:tv:hd", "name": "HD-1080p", "kind": "tv" }
            ])),
        }
    }

    async fn quality_profile_upsert(&self, req: Value) -> Result<Value> {
        Ok(json!({
            "id": req.get("id").cloned().unwrap_or_else(|| json!("monarr:movie:uhd")),
            "name": req.get("name").cloned().unwrap_or_else(|| json!("UHD-2160p")),
            "kind": req.get("kind").cloned().unwrap_or_else(|| json!("movie")),
            "profile_json": req.get("profile_json").cloned().unwrap_or(req),
        }))
    }

    async fn sonarr_compat_quality_profiles(&self) -> Result<Value> {
        Ok(json!([{ "id": 1, "name": "HD-1080p" }]))
    }

    async fn radarr_compat_quality_profiles(&self) -> Result<Value> {
        Ok(json!([{ "id": 1, "name": "UHD-2160p" }]))
    }

    async fn custom_formats_list(&self, _kind: Option<MediaKind>) -> Result<Value> {
        Ok(json!([
            { "id": "monarr:cf:movie:7", "name": "x265-HD", "specifications": [] }
        ]))
    }

    async fn arr_compat_custom_formats(&self, _kind: MediaKind) -> Result<Value> {
        Ok(json!([
            { "id": 7, "name": "x265-HD", "includeCustomFormatWhenRenaming": false, "specifications": [] }
        ]))
    }

    async fn custom_format_upsert(&self, req: Value) -> Result<Value> {
        Ok(req)
    }

    async fn seerr_auth_check(&self) -> Result<Value> {
        Ok(json!({ "users_total": 2, "admins_total": 1, "setup_required": false }))
    }

    async fn seerr_authenticate_local(&self, username: &str, password: &str) -> Result<Value> {
        if username == "__plex_pin__" {
            return Ok(json!({
                "session_id": "sess-plex-1",
                "token": format!("plex-sess-{password}"),
                "user": { "id": "u-plex", "username": "plexuser", "role": "requester" },
            }));
        }
        Err(MonarrError::Policy("invalid credentials".into()))
    }

    async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
        if token == "tok-req-a" {
            Ok(json!({
                "valid": true,
                "user": { "id": "u-a", "username": "alice", "role": "requester" }
            }))
        } else if token == "tok-mgr" {
            Ok(json!({
                "valid": true,
                "user": { "id": "u-m", "username": "mgr", "role": "manager" }
            }))
        } else {
            Ok(json!({ "valid": false }))
        }
    }

    async fn seerr_create_user(&self, req: Value) -> Result<Value> {
        Ok(json!({ "imported_count": 3, "req": req }))
    }

    async fn seerr_redeem_invite(&self, req: Value) -> Result<Value> {
        Ok(json!({
            "user": { "id": "u-inv", "username": req["username"], "role": "requester" },
            "token": "tok-invited-1",
        }))
    }

    async fn plex_auth_pin_check(
        &self,
        pin_id: u64,
        _apply: bool,
        _server_url: Option<String>,
    ) -> Result<Value> {
        Ok(json!({
            "authenticated": true,
            "pin_id": pin_id,
            "servers": [],
        }))
    }

    async fn plex_library_enrichment(&self) -> Result<Value> {
        Ok(json!({ "items": [{ "tmdb_id": 157336, "title": "Interstellar" }] }))
    }

    async fn list_requests(&self) -> Result<Value> {
        Ok(json!([
            { "id": "req-own-pending", "user_id": "u-a", "requested_by": "alice", "status": "pending", "tmdb_id": 999, "title": "Arrival" },
            { "id": "req-own-approved", "user_id": "u-a", "requested_by": "alice", "status": "approved", "tmdb_id": 157336, "title": "Interstellar" },
            { "id": "req-other-pending", "user_id": "u-b", "requested_by": "bob", "status": "pending", "tmdb_id": 27205, "title": "Inception" },
        ]))
    }

    async fn submit_request(&self, req: Value) -> Result<Value> {
        Ok(json!({ "handled": true, "req": req }))
    }

    async fn decline_request(&self, request_id: &str) -> Result<Value> {
        Ok(json!({ "id": request_id, "status": "declined" }))
    }

    async fn delete_request(&self, request_id: &str) -> Result<Value> {
        Ok(json!({ "deleted": true, "id": request_id }))
    }

    async fn movie_discover_recommendations(&self) -> Result<Value> {
        Ok(json!({
            "results": [
                { "id": 438631, "tmdb_id": 438631, "title": "Dune", "year": 2021, "genres": ["Science Fiction"] },
                { "id": 157336, "tmdb_id": 157336, "title": "Interstellar", "year": 2014, "genres": ["Science Fiction"] },
                { "id": 27205, "tmdb_id": 27205, "title": "Inception", "year": 2010, "genres": ["Action"] },
            ]
        }))
    }
}

fn fix01_state(
    token: Option<&str>,
    sonarr_key: Option<&str>,
    radarr_key: Option<&str>,
) -> WebAppState {
    let cfg = WebConfig {
        auth_token: token.map(|s| SecretString::new(s.to_string())),
        auth_bypass_local_lan: false,
        enable_sonarr_compat: true,
        enable_radarr_compat: true,
        sonarr_compat_api_key: sonarr_key.map(|s| SecretString::new(s.to_string())),
        radarr_compat_api_key: radarr_key.map(|s| SecretString::new(s.to_string())),
        enable_requests_portal: true,
        ..Default::default()
    };
    WebAppState {
        cfg,
        control: Arc::new(Fix01MockControl),
        events: EventBus::default(),
        mcp: None,
    }
}

#[tokio::test]
async fn fix01_web_api_parity_fixes_verified() {
    let app = build_router(
        fix01_state(Some("adm-tok"), Some("sk-1"), Some("rk-1")),
        None,
    );

    // 1. All-media catalog wall merges all 11 MediaKinds and strips leading articles
    let (s, v) = send(
        &app,
        "GET",
        "/api/v1/library/wall",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["kind"], "all");
    assert_eq!(v["total"], 4);
    let titles: Vec<&str> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap())
        .collect();
    assert_eq!(
        titles,
        vec!["Berserk", "The Matrix", "A Quiet Place", "Zebra Show"]
    );

    // 2. Policy config sync route delegates cleanly
    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/policy/configs/cfg-1/sync",
        Some("adm-tok"),
        None,
        Some(json!({ "dry_run": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["synced"], "cfg-1");
    assert_eq!(v["dry_run"], true);

    // 3. Bazarr fixes: delete track, upload multipart, blacklist, sync, file search, item profile null/disabled, wanted, providers
    let (s, v) = send(
        &app,
        "DELETE",
        "/api/v1/subtitles/tracks/trk-9",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["req"]["action"], "delete_track");
    assert_eq!(v["req"]["track_id"], "trk-9");

    let boundary = "----monarrsub";
    let mp_body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"lang\"\r\n\r\nfr\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"forced\"\r\n\r\ntrue\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"movie.fr.srt\"\r\nContent-Type: text/plain\r\n\r\n1\n00:00:01,000 --> 00:00:02,000\nBonjour\n\r\n--{boundary}--\r\n"
    );
    let upload_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/subtitles/files/mf-1/upload")
                .header(header::AUTHORIZATION, "Bearer adm-tok")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(mp_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(upload_resp.status(), StatusCode::OK);
    let upload_v: Value =
        serde_json::from_slice(&to_bytes(upload_resp.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(upload_v["req"]["action"], "manual_upload");
    assert_eq!(upload_v["req"]["lang"], "fr");
    assert_eq!(upload_v["req"]["forced"], true);
    assert_eq!(upload_v["req"]["filename"], "movie.fr.srt");
    assert!(!upload_v["req"]["content_base64"]
        .as_str()
        .unwrap()
        .is_empty());

    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/subtitles/tracks/trk-2/blacklist",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["req"]["action"], "blacklist_track");
    assert_eq!(v["req"]["track_id"], "trk-2");

    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/subtitles/tracks/trk-2/sync",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["synced"], true);
    assert_eq!(v["req"]["track_id"], "trk-2");

    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/subtitles/files/mf-42/search",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["item_id"], "");
    assert_eq!(v["file_id"], "mf-42");

    let (s, v) = send(
        &app,
        "PUT",
        "/api/v1/subtitles/items/mv-1/profile",
        Some("adm-tok"),
        None,
        Some(json!({ "profile_id": null, "disabled": true })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let encoded_arg: Value = serde_json::from_str(v["profile_id"].as_str().unwrap()).unwrap();
    assert_eq!(encoded_arg["profile_id"], Value::Null);
    assert_eq!(encoded_arg["disabled"], true);

    let (s, v) = send(
        &app,
        "GET",
        "/api/v1/subtitles/wanted?offset=1&limit=1",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["total"], 2);
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    assert_eq!(v["items"][0]["lang"], "es");

    let (s, v) = send(
        &app,
        "GET",
        "/api/v1/subtitles/providers",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["providers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["provider"] == "gestdown" && p["enabled"] == true));
    let (s, _) = send(
        &app,
        "PUT",
        "/api/v1/subtitles/providers/opensubtitles",
        Some("adm-tok"),
        None,
        Some(json!({"api_key": "os-key"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/subtitles/providers/gestdown/test",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["req"]["action"], "test_provider");
    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/subtitles/providers/unknown/test",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // 4. Cross-Seed upload ?dry_run=false, multipart, webhook secret delegation, season-pack migrate
    let up_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/crossseed/upload?dry_run=false")
                .header(header::AUTHORIZATION, "Bearer adm-tok")
                .body(Body::from(b"d4:infode".to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(up_resp.status(), StatusCode::OK);
    let up_v: Value =
        serde_json::from_slice(&to_bytes(up_resp.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(up_v["dry_run"], false);

    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/crossseed/webhook?apikey=wrong-secret",
        None,
        None,
        Some(json!({"name": "R"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/crossseed/webhook?apikey=wh-secret-ok",
        None,
        None,
        Some(json!({"name": "R"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["payload"]["_auth_token"], "wh-secret-ok");
    assert_eq!(v["payload"]["payload"]["name"], "R");

    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/crossseed/season-packs/migrate",
        Some("adm-tok"),
        None,
        Some(json!({ "hash": "abc123" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["req"]["info_hash"], "abc123");
    assert_eq!(v["req"]["dry_run"], false);

    // 5. Racer action normalization & live test probe
    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/racer/actions",
        Some("adm-tok"),
        None,
        Some(json!({ "filter_id": "f1", "action_type": "qbittorrent", "category": "tv", "max_ratio": 2.0 })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["config_json"]["category"], "tv");
    assert_eq!(v["config_json"]["max_ratio"], 2.0);

    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/racer/actions/act-live/test",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["probed"], true);
    assert_eq!(v["req"]["__probe_action_id"], "act-live");
    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/racer/actions/missing/test",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // 6. ytdl-sub body limit (>1 MiB rejected) & Kometa original poster
    let oversized = vec![b'a'; 1024 * 1024 + 64];
    let yt_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/youtube/import-ytdl-sub")
                .header(header::AUTHORIZATION, "Bearer adm-tok")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(oversized))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(yt_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let poster_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/posters/mv-1?original=1")
                .header(header::AUTHORIZATION, "Bearer adm-tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(poster_resp.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(poster_resp.into_body(), 1024)
            .await
            .unwrap()
            .as_ref(),
        b"ORIG_JPEG"
    );

    // 7. Movie update forwards full MovieUpdatePatch fields
    let (s, v) = send(
        &app,
        "PATCH",
        "/api/v1/movies/mv-1",
        Some("adm-tok"),
        None,
        Some(json!({
            "qualityProfile": "UHD",
            "qualityProfileId": "radarr:4",
            "rootPath": "/movies/mv-1",
            "moveFiles": true,
            "availabilityDelayDays": 7,
            "edition": "Director's Cut",
            "allowHardcodedSubs": true,
            "tags": [1, "4k"]
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["patched"]["quality_profile"], "UHD");
    assert_eq!(v["patched"]["quality_profile_id"], "radarr:4");
    assert_eq!(v["patched"]["root_path"], "/movies/mv-1");
    assert_eq!(v["patched"]["move_files"], true);
    assert_eq!(v["patched"]["availability_delay_days"], 7);
    assert_eq!(v["patched"]["edition"], "Director's Cut");
    assert_eq!(v["patched"]["allow_hardcoded_subs"], true);
    assert_eq!(v["patched"]["tags"], json!(["1", "4k"]));

    // 8. Sonarr & Radarr v3 qualityprofile & customformat normalization and ID resolution
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sonarr/api/v3/qualityprofile")
                .header("x-api-key", "sk-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let qps: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), 65536).await.unwrap()).unwrap();
    assert!(qps[0]["cutoff"].is_number());
    assert!(qps[0]["formatItems"].is_array());

    let cf_put_missing = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/radarr/api/v3/customformat/999")
                .header("x-api-key", "rk-1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"name":"MissingCF","specifications":[]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cf_put_missing.status(), StatusCode::NOT_FOUND);

    let cf_put_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/radarr/api/v3/customformat/7")
                .header("x-api-key", "rk-1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"name":"x265-HD","includeCustomFormatWhenRenaming":true,"specifications":[]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cf_put_ok.status(), StatusCode::OK);
    let cf_v3: Value =
        serde_json::from_slice(&to_bytes(cf_put_ok.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(cf_v3["id"], 7);
    assert_eq!(cf_v3["includeCustomFormatWhenRenaming"], true);

    // 9. Unauthenticated invite redeem sets session cookie; Plex PIN sets session cookie; Plex import friends
    let inv_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/invites/redeem")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"code":"INV-1","username":"newuser"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inv_resp.status(), StatusCode::OK);
    assert!(inv_resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("monarr_session=tok-invited-1"));

    let pin_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/plex/pin/777")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pin_resp.status(), StatusCode::OK);
    assert!(pin_resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("monarr_session=plex-sess-777"));

    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/auth/plex/import-friends",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["imported_count"], 3);

    // 10. Request delete owner/pending RBAC, decline reason, sync-availability, discover enrichment, scoring explain
    let req_cookie = "monarr_session=tok-req-a";
    let (s, _) = send(
        &app,
        "DELETE",
        "/api/v1/requests/req-other-pending",
        None,
        Some(req_cookie),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = send(
        &app,
        "DELETE",
        "/api/v1/requests/req-own-approved",
        None,
        Some(req_cookie),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _) = send(
        &app,
        "DELETE",
        "/api/v1/requests/req-own-pending",
        None,
        Some(req_cookie),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/requests/req-other-pending/decline",
        Some("adm-tok"),
        None,
        Some(json!({ "reason": "Already exists in 4K" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["req"]["reason"], "Already exists in 4K");

    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/requests/sync-availability",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["req"]["__action"], "sync_availability");

    let (s, g) = send(
        &app,
        "GET",
        "/api/v1/discover/genres?kind=movie",
        None,
        Some(req_cookie),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(!g["genres"].as_array().unwrap().is_empty());

    let (s, d) = send(
        &app,
        "GET",
        "/api/v1/discover/trending?genre=Science%20Fiction&sort=year",
        None,
        Some(req_cookie),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let disc = d["results"].as_array().unwrap();
    assert_eq!(disc.len(), 2);
    assert_eq!(disc[0]["title"], "Dune");
    assert_eq!(disc[0]["in_library"], true);
    assert_eq!(disc[0]["availability_status"], "available");
    assert_eq!(disc[1]["title"], "Interstellar");
    assert_eq!(disc[1]["available_on_plex"], true);
    assert_eq!(disc[1]["request_status"], "approved");

    let (s, exp) = send(
        &app,
        "GET",
        "/api/v1/scoring/explain?title=Dune.2021.2160p.WEB-DL.H.265-NTb&profile=UHD-2160p&kind=movie",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(exp["canonical"], true);
    assert_eq!(exp["profile"], "UHD-2160p");
    assert!(exp["decision"].is_object());

    // 11. RBAC bypass closed when auth_token is None, auth_bypass_local_lan=false, and users exist
    let app_no_token = build_router(fix01_state(None, None, None), None);
    let (s, _) = send(&app_no_token, "GET", "/api/v1/config", None, None, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = send(&app_no_token, "GET", "/api/v1/requests", None, None, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = send(
        &app_no_token,
        "GET",
        "/sonarr/api/v3/system/status",
        None,
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, me) = send(&app_no_token, "GET", "/api/v1/auth/me", None, None, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(me["authenticated"], false);
    // The SPA unlocks the admin shell when auth_required is false/absent.
    assert_eq!(me["auth_required"], true);
    let (s, _) = send(
        &app_no_token,
        "GET",
        "/api/v1/requests",
        None,
        Some(req_cookie),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn youtube_takeout_and_cookies_sync_routes_enforce_auth_and_succeed() {
    let (st, _) = parity_state(Some("adm-tok"));
    let app = build_router(st, None);

    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/youtube/subscriptions/import-takeout",
        None,
        None,
        Some(json!({ "content": "Channel Id,Channel Url,Channel Title\n" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/youtube/subscriptions/sync-cookies",
        None,
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/youtube/subscriptions/import-takeout",
        Some("adm-tok"),
        None,
        Some(json!({ "content": "UC_x5XG1OV2P6uZZ5FSM9Ttw,https://www.youtube.com/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw,Google" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["source"], "takeout_csv");
    assert_eq!(v["summary"]["added"], 2);

    let (s, v) = send(
        &app,
        "POST",
        "/api/v1/youtube/subscriptions/sync-cookies",
        Some("adm-tok"),
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["source"], "cookies_sync");
    assert_eq!(v["summary"]["added"], 3);
}

#[tokio::test]
async fn guardian_orphans_get_uses_fast_db_list_and_supports_refresh_and_pagination() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;

    struct CountingOrphansControl {
        list_calls: AtomicUsize,
        scan_calls: AtomicUsize,
        last_query: StdMutex<Option<(Option<String>, usize, usize)>>,
    }

    #[async_trait]
    impl ControlPlane for CountingOrphansControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "mock".to_string(),
                description: "mock".to_string(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            Ok(patch)
        }
        async fn guardian_list_orphans(
            &self,
            state: Option<String>,
            limit: usize,
            offset: usize,
        ) -> Result<Value> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            *self.last_query.lock().unwrap() = Some((state.clone(), limit, offset));
            let mut items = vec![
                json!({
                    "id": "orp-1",
                    "original_path": "/data/orphans/a.mkv",
                    "state": "detected"
                }),
                json!({
                    "id": "orp-2",
                    "original_path": "/data/orphans/b.mkv",
                    "state": "staged"
                }),
                json!({
                    "id": "orp-3",
                    "original_path": "/data/orphans/c.mkv",
                    "state": "detected"
                }),
            ];
            if let Some(want) = state.as_deref() {
                items.retain(|o| {
                    o.get("state")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.eq_ignore_ascii_case(want))
                });
            }
            let total = items.len();
            let page: Vec<Value> = items.into_iter().skip(offset).take(limit).collect();
            Ok(json!({ "total": total, "limit": limit, "offset": offset, "items": page }))
        }
        async fn guardian_scan_orphans(&self) -> Result<Value> {
            self.scan_calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({
                "found": 2,
                "orphans": [
                    { "id": "orp-scan-1", "path": "/data/orphans/new.mkv", "state": "detected" },
                    { "id": "orp-scan-2", "path": "/data/orphans/old.mkv", "state": "staged" }
                ]
            }))
        }
    }

    let ctrl = Arc::new(CountingOrphansControl {
        list_calls: AtomicUsize::new(0),
        scan_calls: AtomicUsize::new(0),
        last_query: StdMutex::new(None),
    });
    let st = WebAppState {
        cfg: WebConfig {
            auth_token: Some(SecretString::new("adm-tok")),
            auth_bypass_local_lan: false,
            ..WebConfig::default()
        },
        control: ctrl.clone(),
        mcp: None,
        events: EventBus::default(),
    };
    let app = build_router(st, None);

    let (s, _) = send(&app, "GET", "/api/v1/guardian/orphans", None, None, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), 0);
    assert_eq!(ctrl.scan_calls.load(Ordering::SeqCst), 0);

    // Default GET uses fast DB-backed list and never calls guardian_scan_orphans.
    let (s, body) = send(
        &app,
        "GET",
        "/api/v1/guardian/orphans",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), 1);
    assert_eq!(ctrl.scan_calls.load(Ordering::SeqCst), 0);
    assert_eq!(*ctrl.last_query.lock().unwrap(), Some((None, 200, 0)));
    assert_eq!(body["total"], 3);
    assert_eq!(body["items"].as_array().unwrap().len(), 3);

    // Query filters + pagination clamping work without scanning.
    let (s, body) = send(
        &app,
        "GET",
        "/api/v1/guardian/orphans?state=%20DETECTED%20&limit=1&offset=1",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), 2);
    assert_eq!(ctrl.scan_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        *ctrl.last_query.lock().unwrap(),
        Some((Some("DETECTED".to_string()), 1, 1))
    );
    assert_eq!(body["total"], 2);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    assert_eq!(body["items"][0]["id"], "orp-3");

    // Extreme limits are clamped to 1..=1000 and refresh=false stays on DB list.
    let (s, _) = send(
        &app,
        "GET",
        "/api/v1/guardian/orphans?refresh=false&limit=0&offset=0",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), 3);
    assert_eq!(ctrl.scan_calls.load(Ordering::SeqCst), 0);
    assert_eq!(*ctrl.last_query.lock().unwrap(), Some((None, 1, 0)));

    let (s, _) = send(
        &app,
        "GET",
        "/api/v1/guardian/orphans?limit=9999",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(*ctrl.last_query.lock().unwrap(), Some((None, 1000, 0)));

    // Explicit ?refresh=true triggers synchronous guardian_scan_orphans and preserves normalization.
    let (s, body) = send(
        &app,
        "GET",
        "/api/v1/guardian/orphans?refresh=true",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ctrl.scan_calls.load(Ordering::SeqCst), 1);
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
    assert_eq!(body["orphans"].as_array().unwrap().len(), 2);

    let (s, body) = send(
        &app,
        "GET",
        "/api/v1/guardian/orphans?refresh=true&state=staged",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ctrl.scan_calls.load(Ordering::SeqCst), 2);
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["id"], "orp-scan-2");

    // POST /api/v1/guardian/orphans/scan still triggers guardian_scan_orphans directly.
    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/guardian/orphans/scan",
        Some("adm-tok"),
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ctrl.scan_calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn kometa_rule_partial_update_preserves_existing_fields_and_falls_back_for_new_id() {
    use std::sync::Mutex as StdMutex;

    struct KometaRuleMockControl {
        rules: StdMutex<Vec<Value>>,
        array_shape: bool,
    }

    #[async_trait]
    impl ControlPlane for KometaRuleMockControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, enabled: bool) -> Result<ModuleDescriptor> {
            Ok(ModuleDescriptor {
                id,
                display_name: "mock".to_string(),
                description: "mock".to_string(),
                compiled: true,
                enabled,
                state: ModuleState::Running,
                last_error: None,
            })
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            Ok(patch)
        }
        async fn kometa_list_rules(&self) -> Result<Value> {
            let guard = self.rules.lock().unwrap();
            if self.array_shape {
                Ok(Value::Array(guard.clone()))
            } else {
                Ok(json!({ "count": guard.len(), "rules": guard.clone() }))
            }
        }
        async fn kometa_upsert_rule(&self, rule: Value) -> Result<Value> {
            let mut guard = self.rules.lock().unwrap();
            let id = rule
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if let Some(pos) = guard
                .iter()
                .position(|r| r.get("id").and_then(Value::as_str) == Some(id.as_str()))
            {
                guard[pos] = rule.clone();
            } else {
                guard.push(rule.clone());
            }
            Ok(rule)
        }
    }

    let initial_rule = json!({
        "id": "rule-imdb",
        "name": "IMDb Top 250",
        "rule_kind": "collection",
        "media_kind": "movie",
        "enabled": true,
        "priority": 20,
        "plex_section_keys": ["1"],
        "include_channel_feeds": false,
        "builder_type": "tmdb_chart",
        "builder_config_json": { "chart": "top_250", "limit": 250 },
        "presentation_json": { "sync_mode": "sync" },
        "overlay_style_json": {},
        "schedule_cron": null,
        "source_yaml_hash": null,
        "created_at": "2026-12-01T00:00:00Z",
        "updated_at": "2026-12-01T00:00:00Z"
    });

    let ctrl = Arc::new(KometaRuleMockControl {
        rules: StdMutex::new(vec![initial_rule]),
        array_shape: false,
    });
    let cfg = WebConfig {
        auth_token: Some(SecretString::new("adm-tok".to_string())),
        auth_bypass_local_lan: false,
        ..Default::default()
    };
    let app = build_router(
        WebAppState {
            cfg,
            control: ctrl.clone(),
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );

    // 1. Partial PUT toggle preserves name, builder_config_json, priority, and created_at.
    let (s, body) = send(
        &app,
        "PUT",
        "/api/v1/collections/rules/rule-imdb",
        Some("adm-tok"),
        None,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["id"], "rule-imdb");
    assert_eq!(body["enabled"], false);
    assert_eq!(body["name"], "IMDb Top 250");
    assert_eq!(body["priority"], 20);
    assert_eq!(body["builder_type"], "tmdb_chart");
    assert_eq!(
        body["builder_config_json"],
        json!({ "chart": "top_250", "limit": 250 })
    );
    assert_eq!(body["presentation_json"], json!({ "sync_mode": "sync" }));
    assert_eq!(body["created_at"], "2026-12-01T00:00:00Z");
    assert_ne!(body["updated_at"], "2026-12-01T00:00:00Z");

    // 2. Partial PATCH preserves previous toggle state while updating priority.
    let (s, body) = send(
        &app,
        "PATCH",
        "/api/v1/collections/rules/rule-imdb",
        Some("adm-tok"),
        None,
        Some(json!({ "priority": 42 })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["enabled"], false);
    assert_eq!(body["name"], "IMDb Top 250");
    assert_eq!(body["priority"], 42);
    assert_eq!(
        body["builder_config_json"],
        json!({ "chart": "top_250", "limit": 250 })
    );

    // 3. Unknown ID falls back to normalized defaults cleanly.
    let (s, body) = send(
        &app,
        "PUT",
        "/api/v1/collections/rules/rule-new",
        Some("adm-tok"),
        None,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["id"], "rule-new");
    assert_eq!(body["enabled"], false);
    assert_eq!(body["name"], "Collection Rule");
    assert_eq!(body["builder_config_json"], json!({}));

    // 4. Non-object payload returns 400 Bad Request.
    let (s, _) = send(
        &app,
        "PUT",
        "/api/v1/collections/rules/rule-imdb",
        Some("adm-tok"),
        None,
        Some(json!(["bad"])),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // 5. Legacy bare array response from kometa_list_rules also merges safely.
    let ctrl_arr = Arc::new(KometaRuleMockControl {
        rules: StdMutex::new(vec![json!({
            "id": "km-arr",
            "name": "4K HDR Showcase",
            "enabled": true,
            "builder_config_json": { "resolution": "4k" }
        })]),
        array_shape: true,
    });
    let app_arr = build_router(
        WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("adm-tok".to_string())),
                auth_bypass_local_lan: false,
                ..Default::default()
            },
            control: ctrl_arr,
            mcp: None,
            events: EventBus::default(),
        },
        None,
    );
    let (s, body) = send(
        &app_arr,
        "PUT",
        "/api/v1/collections/rules/km-arr",
        Some("adm-tok"),
        None,
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["name"], "4K HDR Showcase");
    assert_eq!(body["enabled"], false);
    assert_eq!(body["builder_config_json"], json!({ "resolution": "4k" }));
}
