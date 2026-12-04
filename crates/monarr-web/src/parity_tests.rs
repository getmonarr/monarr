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
    EventBus, MediaKind, ModuleDescriptor, ModuleId, ModuleState, MonarrError, MonarrEvent,
    Result, SecretString, TransferBackendKind,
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
        Ok(json!({ "kind": format!("{kind:?}"), "items": [{ "id": "tv-1", "title": "Show" }], "total": 1 }))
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

    async fn set_tv_season_monitored(&self, id: &str, season: i32, monitored: bool) -> Result<Value> {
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
        let t = query_params.get("t").map(String::as_str).unwrap_or("search");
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

    async fn torznab_download_request(&self, indexer_id: &str, token: &str) -> Result<(Vec<u8>, String, String)> {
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
        Ok(json!({ "kind": format!("{kind:?}"), "preview": "Movie Title (2024)/Movie Title (2024).mkv", "patch": patch }))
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

    async fn bt_list_categories(&self) -> Result<Value> {
        Ok(json!({ "categories": [{ "name": "tv", "save_path": "/data/tv" }] }))
    }

    async fn bt_upsert_category(
        &self,
        name: &str,
        save_path: &str,
        download_path: Option<&str>,
    ) -> Result<Value> {
        Ok(json!({ "name": name, "save_path": save_path, "download_path": download_path }))
    }

    async fn bt_remove_categories(&self, names: Vec<String>) -> Result<Value> {
        Ok(json!({ "removed": names }))
    }

    async fn bt_list_tags(&self) -> Result<Value> {
        Ok(json!({ "tags": ["cross-seed", "4k"] }))
    }

    async fn bt_create_tags(&self, tags: Vec<String>) -> Result<Value> {
        Ok(json!({ "created": tags }))
    }

    async fn bt_delete_tags(&self, tags: Vec<String>) -> Result<Value> {
        Ok(json!({ "deleted": tags }))
    }

    async fn bt_set_queue_priority(&self, info_hash: &str, op: &str) -> Result<Value> {
        Ok(json!({ "hash": info_hash, "op": op }))
    }

    async fn bt_rename_file(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<Value> {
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

    async fn bt_queue_prefs_get(&self) -> Result<Value> {
        Ok(json!({ "queueing_enabled": true }))
    }

    async fn bt_queue_prefs_save(&self, prefs: Value) -> Result<Value> {
        Ok(prefs)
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
        Ok((b"\xff\xd8\xff\xe0MOCKJPEG".to_vec(), "image/jpeg".to_string()))
    }
}

fn parity_state(token: Option<&str>) -> (WebAppState, EventBus) {
    let mut cfg = WebConfig::default();
    cfg.auth_token = token.map(|s| SecretString::new(s.to_string()));
    cfg.auth_bypass_local_lan = false;
    cfg.enable_qbit_compat = true;
    cfg.enable_sonarr_compat = true;
    cfg.enable_radarr_compat = true;
    cfg.enable_torznab_proxy = true;
    cfg.enable_requests_portal = true;
    cfg.torznab_api_key = Some(SecretString::new("tz-secret-key".to_string()));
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

    let (s, v) = send(&app, "GET", "/api/v1/library/wall", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["total"], 1);

    let (s, _) = send(&app, "GET", "/api/v1/library/tv-1/delete-preview", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);

    let (s, v) = send(&app, "DELETE", "/api/v1/library/tv-1", Some("adm-tok"), None, Some(json!({"delete_files": false}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["deleted"], "tv-1");

    let (s, _) = send(&app, "DELETE", "/api/v1/tv/tv-1", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(&app, "DELETE", "/api/v1/movies/mv-1", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);

    let (s, _) = send(&app, "POST", "/api/v1/library/bulk-delete", Some("adm-tok"), None, Some(json!({"ids": ["tv-1", "mv-1"]}))).await;
    assert_eq!(s, StatusCode::OK);

    let (s, _) = send(&app, "DELETE", "/api/v1/library/tv-1/files/f-1", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = send(&app, "POST", "/api/v1/library/tv-1/files/f-1/probe", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["codec"], "hevc");

    let (s, v) = send(&app, "PATCH", "/api/v1/tv/tv-1", Some("adm-tok"), None, Some(json!({"monitored": true}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["patched"]["monitored"], true);

    let (s, _) = send(&app, "POST", "/api/v1/tv/bulk-edit", Some("adm-tok"), None, Some(json!({"ids": ["tv-1"], "monitored": false}))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(&app, "POST", "/api/v1/tv/tv-1/seasons/2/monitored", Some("adm-tok"), None, Some(json!({"monitored": true}))).await;
    assert_eq!(s, StatusCode::OK);

    let (s, v) = send(&app, "PATCH", "/api/v1/movies/mv-1", Some("adm-tok"), None, Some(json!({"minimum_availability": "released", "tags": ["4k"]}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["patched"]["minimum_availability"], "released");

    let (s, _) = send(&app, "GET", "/api/v1/movies/discover", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(&app, "GET", "/api/v1/movies/collections/col-1", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(&app, "POST", "/api/v1/movies/collections/sync", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);

    for (m, u, b) in [
        ("GET", "/api/v1/import-lists", None),
        ("POST", "/api/v1/import-lists", Some(json!({"name": "IMDb"}))),
        ("PUT", "/api/v1/import-lists/il-1", Some(json!({"name": "IMDb"}))),
        ("POST", "/api/v1/import-lists/il-1/sync", None),
        ("DELETE", "/api/v1/import-lists/il-1", None),
        ("GET", "/api/v1/import-exclusions", None),
        ("POST", "/api/v1/import-exclusions", Some(json!({"tmdb_id": 603}))),
        ("DELETE", "/api/v1/import-exclusions/ex-1", None),
        ("POST", "/api/v1/profiles/delay", Some(json!({"preferred_protocol": "usenet"}))),
        ("PUT", "/api/v1/profiles/delay/1", Some(json!({"preferred_protocol": "torrent"}))),
        ("DELETE", "/api/v1/profiles/delay/1", None),
        ("POST", "/api/v1/profiles/release", Some(json!({"required": ["hdr"]}))),
        ("PUT", "/api/v1/profiles/release/1", Some(json!({"required": ["dv"]}))),
        ("DELETE", "/api/v1/profiles/release/1", None),
        ("POST", "/api/v1/retention/execute", Some(json!({"dry_run": true}))),
        ("POST", "/api/v1/retention/items/mv-1/exempt", Some(json!({"exempt": true}))),
    ] {
        let (st_code, _) = send(&app, m, u, Some("adm-tok"), None, b).await;
        assert!(st_code.is_success(), "{m} {u} returned {st_code}");
    }
}

#[tokio::test]
async fn parity_03_04_prowlarr_torznab_and_recyclarr_409_conflict() {
    let (st, _) = parity_state(Some("adm-tok"));
    let app = build_router(st, None);

    let (s, _) = send(&app, "GET", "/api/v1/indexers/telemetry", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(&app, "PATCH", "/api/v1/indexers/idx1", Some("adm-tok"), None, Some(json!({"enabled": false}))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(&app, "POST", "/api/v1/indexers/idx1/reset-circuit", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);

    let resp_bad = app
        .clone()
        .oneshot(Request::builder().uri("/torznab/all/api?t=caps&apikey=wrong").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp_bad.status(), StatusCode::UNAUTHORIZED);

    let resp_caps = app
        .clone()
        .oneshot(Request::builder().uri("/torznab/idx1/api?t=search&q=dune&apikey=tz-secret-key").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp_caps.status(), StatusCode::OK);
    let xml = String::from_utf8(to_bytes(resp_caps.into_body(), 1024 * 1024).await.unwrap().to_vec()).unwrap();
    assert!(xml.contains("Dune.2021.1080p.BluRay"));

    let resp_dl = app
        .clone()
        .oneshot(Request::builder().uri("/torznab/idx1/download?token=guid-1&apikey=tz-secret-key").body(Body::empty()).unwrap())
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
                    .body(b.map(|v| Body::from(v.to_string())).unwrap_or_else(Body::empty))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(resp.status().is_success(), "prowlarr {m} {u} returned {}", resp.status());
    }

    // Recyclarr 04: 409 Conflict vs reassign_to=2 -> 200 OK
    let (s, _) = send(&app, "DELETE", "/api/v1/profiles/quality/1", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, v) = send(&app, "DELETE", "/api/v1/profiles/quality/1?reassign_to=2", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["reassigned_to"], "2");
    let (s, _) = send(&app, "DELETE", "/api/v1/profiles/custom-formats/9", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(&app, "POST", "/api/v1/naming/movie/preview", Some("adm-tok"), None, Some(json!({"format": "{Movie Title}"}))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(&app, "GET", "/api/v1/policy/configs", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(&app, "POST", "/api/v1/policy/import-yaml", Some("adm-tok"), None, Some(json!({"yaml": "sonarr: {}"}))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(&app, "POST", "/api/v1/policy/bundles/trakt/sync", Some("adm-tok"), None, None).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn parity_05_06_07_08_09_12_routes_and_crossseed_webhook_secret() {
    let (st, _) = parity_state(Some("adm-tok"));
    let app = build_router(st, None);

    // Cross-Seed webhook secret enforcement (rejects wrong/missing token, accepts valid token)
    let (s, _) = send(&app, "POST", "/api/v1/crossseed/webhook", None, None, Some(json!({"name": "X"}))).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, v) = send(&app, "POST", "/api/v1/crossseed/webhook?apikey=adm-tok", None, None, Some(json!({"name": "X"}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["webhook_ok"], true);
    let (s, _) = send(&app, "POST", "/api/v1/crossseed/announce?apikey=adm-tok", None, None, Some(json!({"name": "X"}))).await;
    assert_eq!(s, StatusCode::OK);

    for (m, u, b) in [
        // 05 Racer
        ("GET", "/api/v1/racer/settings", None),
        ("PATCH", "/api/v1/racer/settings", Some(json!({"listen_only": true}))),
        ("GET", "/api/v1/racer/definitions", None),
        ("GET", "/api/v1/racer/networks", None),
        ("POST", "/api/v1/racer/networks", Some(json!({"server": "irc.test"}))),
        ("POST", "/api/v1/racer/networks/net-1/reconnect", None),
        ("POST", "/api/v1/racer/filters/test", Some(json!({"title": "Show.S01E01"}))),
        ("GET", "/api/v1/racer/actions", None),
        ("POST", "/api/v1/racer/actions/act-1/test", None),
        ("GET", "/api/v1/racer/announces", None),
        ("POST", "/api/v1/racer/announces/ann-1/replay", Some(json!({"dry_run": true}))),
        // 06 ytdl-sub & Feeds
        ("GET", "/api/v1/youtube/playlists", None),
        ("GET", "/api/v1/youtube/presets", None),
        ("POST", "/api/v1/youtube/presets", Some(json!({"name": "4k"}))),
        ("POST", "/api/v1/youtube/presets/preview", Some(json!({"preset": "4k"}))),
        ("POST", "/api/v1/youtube/cookies", Some(json!({"cookies_txt": "# Netscape"}))),
        ("DELETE", "/api/v1/youtube/cookies", None),
        ("POST", "/api/v1/youtube/import-ytdl-sub", Some(json!({"yaml": "presets: {}"}))),
        ("GET", "/api/v1/youtube/progress", None),
        ("GET", "/api/v1/feeds/presets", None),
        ("GET", "/api/v1/feeds/rss", None),
        ("POST", "/api/v1/feeds/rss", Some(json!({"url": "https://example.invalid/rss"}))),
        ("POST", "/api/v1/feeds/rss/rss-1/poll", None),
        ("GET", "/api/v1/feeds/rss/items", None),
        // 07 Cross-Seed
        ("GET", "/api/v1/crossseed/status", None),
        ("GET", "/api/v1/crossseed/link-diagnostics", None),
        ("GET", "/api/v1/crossseed/matches", None),
        ("POST", "/api/v1/crossseed/search", Some(json!({"dry_run": true}))),
        ("GET", "/api/v1/crossseed/season-packs", None),
        ("POST", "/api/v1/crossseed/season-packs/plan", Some(json!({"series_id": "tv-1"}))),
        ("GET", "/api/v1/crossseed/config", None),
        // 08 Guardian & Hygiene
        ("GET", "/api/v1/guardian/rules", None),
        ("POST", "/api/v1/guardian/rules/automation", Some(json!({"id": "r1"}))),
        ("DELETE", "/api/v1/guardian/rules/automation/r1", None),
        ("POST", "/api/v1/guardian/automation/run", Some(json!({"dry_run": true}))),
        ("GET", "/api/v1/guardian/orphans", None),
        ("POST", "/api/v1/guardian/orphans/scan", None),
        ("POST", "/api/v1/guardian/orphans/stage", Some(json!({"ids": ["orp-1"]}))),
        ("POST", "/api/v1/guardian/orphans/purge", Some(json!({"dry_run": true}))),
        ("POST", "/api/v1/guardian/orphans/orp-1/restore", None),
        ("GET", "/api/v1/hygiene/rules", None),
        ("GET", "/api/v1/hygiene/events", None),
        ("GET", "/api/v1/hygiene/history", None),
        ("POST", "/api/v1/hygiene/execute", Some(json!({"dry_run": true}))),
        // 09 Bazarr & PostProcess
        ("GET", "/api/v1/subtitles/wanted", None),
        ("GET", "/api/v1/subtitles/profiles", None),
        ("POST", "/api/v1/subtitles/profiles", Some(json!({"name": "English"}))),
        ("GET", "/api/v1/subtitles/providers", None),
        ("PUT", "/api/v1/subtitles/items/mv-1/profile", Some(json!({"profile_id": "sp-en"}))),
        ("GET", "/api/v1/subtitles/items/mv-1/tracks", None),
        ("POST", "/api/v1/subtitles/items/mv-1/search", Some(json!({"lang": "en"}))),
        ("POST", "/api/v1/subtitles/download", Some(json!({"id": "hit-1"}))),
        ("POST", "/api/v1/subtitles/sync", Some(json!({"track_id": "trk-1"}))),
        ("GET", "/api/v1/subtitles/blacklist", None),
        ("GET", "/api/v1/subtitles/history", None),
        ("GET", "/api/v1/postprocess/jobs", None),
        ("POST", "/api/v1/postprocess/jobs/job-1/retry", None),
        ("POST", "/api/v1/postprocess/jobs/job-1/cancel", None),
        // 12 Kometa
        ("GET", "/api/v1/collections/rules", None),
        ("POST", "/api/v1/collections/rules", Some(json!({"name": "Top 250"}))),
        ("POST", "/api/v1/collections/import-yaml", Some(json!({"yaml": "collections: {}"}))),
        ("POST", "/api/v1/collections/dry-run", None),
        ("POST", "/api/v1/collections/sync", None),
        ("POST", "/api/v1/collections/sync-plex", None),
        ("GET", "/api/v1/collections/overlays/status", None),
        ("POST", "/api/v1/collections/overlays/preview", Some(json!({"item_id": "mv-1"}))),
        ("POST", "/api/v1/collections/overlays/apply", Some(json!({"item_id": "mv-1"}))),
        ("POST", "/api/v1/collections/overlays/reset", Some(json!({"item_id": "mv-1"}))),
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
                .body(Body::from(json!({"username": "alice", "password": "secret-pw"}).to_string()))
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

    let (s, _) = send(&app, "POST", "/api/v1/request", None, Some(cookie), Some(json!({"kind": "movie", "title": "Dune", "tmdb_id": 438631}))).await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, _) = send(&app, "GET", "/api/v1/requests", None, Some(cookie), None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(&app, "POST", "/api/v1/issues", None, Some(cookie), Some(json!({"kind": "movie", "title": "Dune", "issue_type": "audio"}))).await;
    assert_eq!(s, StatusCode::CREATED);
    let (s, _) = send(&app, "GET", "/api/v1/discover/trending", None, Some(cookie), None).await;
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
        assert_eq!(s, StatusCode::FORBIDDEN, "expected 403 for requester on {admin_path}");
    }
    let (s, _) = send(&app, "POST", "/mcp", None, Some(cookie), Some(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    for (m, u, b) in [
        ("GET", "/api/v1/auth/users", None),
        ("POST", "/api/v1/auth/users", Some(json!({"username": "bob"}))),
        ("GET", "/api/v1/auth/invites", None),
        ("POST", "/api/v1/requests/req-1/approve", Some(json!({"quality_profile_id": 1}))),
        ("POST", "/api/v1/issues/iss-1/resolve", Some(json!({"note": "fixed"}))),
        ("GET", "/api/v1/notifications/channels", None),
        ("POST", "/api/v1/notifications/channels", Some(json!({"name": "Discord", "kind": "discord"}))),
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
        ("GET", "/qbit/api/v2/torrents/categories", None),
        ("GET", "/qbit/api/v2/torrents/tags", None),
        ("GET", "/qbit/api/v2/torrents/export?hash=abc123", None),
        ("GET", "/qbit/api/v2/torrents/pieceStates?hash=abc123", None),
        ("GET", "/api/v1/bt/categories", None),
        ("POST", "/api/v1/bt/categories", Some(json!({"name": "movies", "save_path": "/data/movies"}))),
        ("GET", "/api/v1/bt/tags", None),
        ("POST", "/api/v1/bt/tags", Some(json!({"tags": ["4k"]}))),
        ("GET", "/api/v1/transfers/abc123/pieces", None),
        ("POST", "/api/v1/transfers/abc123/file-prio", Some(json!({"indices": [0], "priority": 7}))),
        ("POST", "/api/v1/transfers/abc123/sequential", Some(json!({"enabled": true}))),
        ("POST", "/api/v1/transfers/abc123/first-last", Some(json!({"enabled": true}))),
        ("POST", "/api/v1/transfers/abc123/share-limits", Some(json!({"ratio_limit": 2.0}))),
        ("POST", "/api/v1/transfers/abc123/reannounce", None),
        ("POST", "/api/v1/transfers/abc123/priority", Some(json!({"op": "top"}))),
    ] {
        let (s, _) = send(&app, m, u, Some("adm-tok"), None, b).await;
        assert!(s.is_success(), "qbit/bt {m} {u} returned {s}");
    }

    for (m, u, b) in [
        ("POST", "/sonarr/api/v3/delayprofile", Some(json!({"preferredProtocol": "torrent"}))),
        ("PUT", "/sonarr/api/v3/delayprofile/1", Some(json!({"preferredProtocol": "usenet"}))),
        ("DELETE", "/sonarr/api/v3/delayprofile/1", None),
        ("POST", "/sonarr/api/v3/releaseprofile", Some(json!({"required": ["x265"]}))),
        ("PUT", "/sonarr/api/v3/releaseprofile/1", Some(json!({"required": ["hdr"]}))),
        ("DELETE", "/sonarr/api/v3/releaseprofile/1", None),
        ("GET", "/sonarr/api/v3/importlist", None),
        ("POST", "/sonarr/api/v3/importlist", Some(json!({"name": "Trakt"}))),
        ("PUT", "/sonarr/api/v3/importlist/1", Some(json!({"name": "Trakt"}))),
        ("DELETE", "/sonarr/api/v3/importlist/1", None),
        ("GET", "/sonarr/api/v3/importlistexclusion", None),
        ("POST", "/sonarr/api/v3/importlistexclusion", Some(json!({"tvdbId": 81189}))),
        ("DELETE", "/sonarr/api/v3/importlistexclusion/1", None),
        ("DELETE", "/sonarr/api/v3/qualityprofile/1?reassign_to=2", None),
        ("DELETE", "/sonarr/api/v3/customformat/3", None),
        ("DELETE", "/radarr/api/v3/customformat/3", None),
        ("GET", "/radarr/api/v3/importlist", None),
        ("POST", "/radarr/api/v3/importlist", Some(json!({"name": "IMDb"}))),
        ("PUT", "/radarr/api/v3/importlist/1", Some(json!({"name": "IMDb"}))),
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
                    .body(b.map(|v| Body::from(v.to_string())).unwrap_or_else(Body::empty))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::NOT_IMPLEMENTED, "{m} {u} still 501");
        assert!(resp.status().is_success(), "{m} {u} returned {}", resp.status());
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
    assert!(head.starts_with("HTTP/1.1 101"), "unexpected WS status: {head}");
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
            backend: TransferBackendKind::NativeBt,
            reason: "ratio".into(),
            ratio: 2.0,
            seed_time_secs: 3600,
            inactive_secs: 0,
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
        "transfer_failed",
    ] {
        assert!(
            received_types.iter().any(|t| t == expected),
            "missing WS event type {expected} in {received_types:?}"
        );
    }

    srv.abort();
}
