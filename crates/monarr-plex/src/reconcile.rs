//! Scoped `(server, account, revision)` Plex watch-progress reconciliation and
//! conflict resolution against local `watch_progress`.

use crate::client::PlexClient;
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use monarr_db::{Database, WatchProgressRow};
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::Write as _;

const KV_PLEX_RECONCILE_PREFIX: &str = "plex.reconcile_cursor.v1.";
const KV_SERVER_SNAPSHOT_PREFIX: &str = "plex.sync_snapshot.v1.";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlexProgressObservation {
    pub rating_key: String,
    pub view_offset_ms: u64,
    pub duration_ms: u64,
    pub view_count: i64,
    pub last_viewed_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlexProgressBinding {
    pub rating_key: String,
    pub media_file_id: String,
    pub duration_secs: f64,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlexConflictResolution {
    InsertedRemote,
    UpdatedFromRemoteNewer,
    KeptLocalNewer,
    TieBrokenMonotonic,
    Unchanged,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlexReconcileReport {
    pub machine_id: String,
    pub account_id: String,
    pub local_profile: String,
    pub revision: u64,
    pub applied: usize,
    pub kept_local: usize,
    pub unchanged: usize,
    pub already_applied: bool,
    pub resolutions: Vec<(String, PlexConflictResolution)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PlexReconcileCursor {
    last_revision: u64,
    last_report: PlexReconcileReport,
}

#[derive(Clone, Debug, Deserialize)]
struct SyncSectionRecord {
    #[serde(default)]
    last_complete_sync_at: String,
}

#[derive(Clone, Debug, Deserialize)]
struct SyncSnapshotRecord {
    #[serde(default)]
    sections: std::collections::BTreeMap<String, SyncSectionRecord>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let sum = digest(&SHA256, bytes);
    let mut hex = String::with_capacity(sum.as_ref().len() * 2);
    for b in sum.as_ref() {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn db_err(e: impl std::fmt::Display) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn validate_scope_token(field: &str, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.contains("..")
        || trimmed.bytes().any(|b| b.is_ascii_control())
    {
        return Err(MonarrError::Policy(format!(
            "invalid {field} scope identifier"
        )));
    }
    Ok(trimmed.to_string())
}

fn reconcile_cursor_key(machine_id: &str, account_id: &str, local_profile: &str) -> String {
    let fp = sha256_hex(format!("{machine_id}\n{account_id}\n{local_profile}").as_bytes());
    format!("{KV_PLEX_RECONCILE_PREFIX}{fp}")
}

fn snapshot_kv_key(machine_id: &str) -> String {
    let server_scope = format!("machine:{machine_id}");
    format!(
        "{KV_SERVER_SNAPSHOT_PREFIX}{}",
        sha256_hex(server_scope.as_bytes())
    )
}

fn load_kv_json<T: for<'de> Deserialize<'de>>(conn: &Connection, key: &str) -> Result<Option<T>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_err)?;
    raw.map(|s| serde_json::from_str(&s).map_err(|e| MonarrError::Parse(e.to_string())))
        .transpose()
}

fn store_kv_json<T: Serialize>(conn: &Connection, key: &str, value: &T) -> Result<()> {
    let json_str =
        serde_json::to_string(value).map_err(|e| MonarrError::Internal(e.to_string()))?;
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO kv_settings (key, value_json, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
           value_json = excluded.value_json,
           updated_at = excluded.updated_at",
        params![key, json_str, now],
    )
    .map_err(db_err)?;
    Ok(())
}

pub(crate) fn resolve_plex_progress_conflict(
    local: Option<&WatchProgressRow>,
    obs: &PlexProgressObservation,
    fallback_duration_secs: f64,
    now: DateTime<Utc>,
) -> (Option<WatchProgressRow>, PlexConflictResolution) {
    let obs_dur = if obs.duration_ms > 0 {
        (obs.duration_ms as f64) / 1000.0
    } else {
        fallback_duration_secs
    };
    let eff_dur = if obs_dur.is_finite() && obs_dur > 0.0 {
        obs_dur
    } else {
        local.map_or(0.0, |r| r.duration_secs.max(0.0))
    };
    let raw_pos = (obs.view_offset_ms as f64) / 1000.0;
    let clamped_pos = if raw_pos.is_finite() && raw_pos > 0.0 {
        if eff_dur > 0.0 {
            raw_pos.min(eff_dur)
        } else {
            raw_pos
        }
    } else {
        0.0
    };
    let remote_completed = obs.view_count > 0;

    let Some(cur) = local else {
        if !remote_completed && clamped_pos <= 0.0 && obs.last_viewed_at.is_none() {
            return (None, PlexConflictResolution::Unchanged);
        }
        return (
            Some(WatchProgressRow {
                media_file_id: String::new(),
                profile_name: String::new(),
                position_secs: clamped_pos,
                duration_secs: eff_dur,
                completed: remote_completed,
                updated_at: obs.last_viewed_at.unwrap_or(now),
            }),
            PlexConflictResolution::InsertedRemote,
        );
    };

    match obs.last_viewed_at {
        Some(rt) if rt > cur.updated_at => {
            let changed = (clamped_pos - cur.position_secs).abs() > 0.5
                || remote_completed != cur.completed
                || (eff_dur - cur.duration_secs).abs() > 0.5;
            if !changed {
                return (None, PlexConflictResolution::Unchanged);
            }
            (
                Some(WatchProgressRow {
                    media_file_id: cur.media_file_id.clone(),
                    profile_name: cur.profile_name.clone(),
                    position_secs: clamped_pos,
                    duration_secs: eff_dur,
                    completed: remote_completed,
                    updated_at: rt,
                }),
                PlexConflictResolution::UpdatedFromRemoteNewer,
            )
        }
        Some(rt) if rt < cur.updated_at => (None, PlexConflictResolution::KeptLocalNewer),
        Some(rt) => {
            let eff_completed = cur.completed || remote_completed;
            let eff_pos = cur.position_secs.max(clamped_pos);
            let max_dur = cur.duration_secs.max(eff_dur);
            if eff_completed == cur.completed && (eff_pos - cur.position_secs).abs() <= 0.5 {
                return (None, PlexConflictResolution::Unchanged);
            }
            (
                Some(WatchProgressRow {
                    media_file_id: cur.media_file_id.clone(),
                    profile_name: cur.profile_name.clone(),
                    position_secs: eff_pos,
                    duration_secs: max_dur,
                    completed: eff_completed,
                    updated_at: rt,
                }),
                PlexConflictResolution::TieBrokenMonotonic,
            )
        }
        None => {
            if cur.completed || (!remote_completed && clamped_pos <= cur.position_secs + 0.5) {
                return (None, PlexConflictResolution::KeptLocalNewer);
            }
            (
                Some(WatchProgressRow {
                    media_file_id: cur.media_file_id.clone(),
                    profile_name: cur.profile_name.clone(),
                    position_secs: clamped_pos.max(cur.position_secs),
                    duration_secs: cur.duration_secs.max(eff_dur),
                    completed: remote_completed,
                    updated_at: now,
                }),
                PlexConflictResolution::UpdatedFromRemoteNewer,
            )
        }
    }
}

/// Reconcile Plex playback progress strictly scoped by `(machine_id, account_id, local_profile, revision)`
/// after pinning `client.identity().machine_identifier` and rejecting stale revisions or incomplete snapshots.
#[allow(clippy::too_many_arguments)]
pub async fn reconcile_plex_progress_verified(
    client: &PlexClient,
    expected_machine_id: &str,
    db: &Database,
    account_id: &str,
    local_profile: &str,
    revision: u64,
    bindings: &[PlexProgressBinding],
    observations: &[PlexProgressObservation],
    require_complete_library_snapshot: bool,
) -> Result<PlexReconcileReport> {
    let machine_id = validate_scope_token("machine_id", expected_machine_id)?;
    let account = validate_scope_token("account_id", account_id)?;
    let profile = validate_scope_token("local_profile", local_profile)?;
    if revision == 0 {
        return Err(MonarrError::Policy(
            "Plex reconciliation revision must be positive".into(),
        ));
    }
    for b in bindings {
        let _ = validate_scope_token("rating_key", &b.rating_key)?;
        if b.media_file_id.trim().is_empty()
            || !b.duration_secs.is_finite()
            || b.duration_secs < 0.0
        {
            return Err(MonarrError::Policy("invalid Plex progress binding".into()));
        }
    }

    let identity = client.identity().await?;
    if identity.machine_identifier.trim() != machine_id {
        return Err(MonarrError::Policy(format!(
            "refusing Plex progress reconciliation: server machine_id '{}' does not match pinned '{}'",
            identity.machine_identifier.trim(),
            machine_id
        )));
    }

    let cursor_key = reconcile_cursor_key(&machine_id, &account, &profile);
    let snap_key = snapshot_kv_key(&machine_id);
    let bindings_owned = bindings.to_vec();
    let obs_owned = observations.to_vec();

    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;

        if let Some(prev) = load_kv_json::<PlexReconcileCursor>(&tx, &cursor_key)? {
            if prev.last_revision > revision {
                return Err(MonarrError::Policy(
                    "stale Plex reconciliation revision rejected".into(),
                ));
            }
            if prev.last_revision == revision {
                let mut replay = prev.last_report;
                replay.already_applied = true;
                return Ok(replay);
            }
        }

        if require_complete_library_snapshot {
            let snap: SyncSnapshotRecord = load_kv_json(&tx, &snap_key)?.ok_or_else(|| {
                MonarrError::Policy(
                    "Plex library snapshot missing; refusing incomplete reconciliation".into(),
                )
            })?;
            if snap.sections.is_empty()
                || snap
                    .sections
                    .values()
                    .any(|s| s.last_complete_sync_at.trim().is_empty())
            {
                return Err(MonarrError::Policy(
                    "Plex library snapshot incomplete; refusing reconciliation".into(),
                ));
            }
        }

        let mut by_rk: HashMap<&str, &PlexProgressObservation> =
            HashMap::with_capacity(obs_owned.len());
        for obs in &obs_owned {
            by_rk.insert(obs.rating_key.trim(), obs);
        }

        let now = Utc::now();
        let mut applied = 0usize;
        let mut kept_local = 0usize;
        let mut unchanged = 0usize;
        let mut resolutions = Vec::with_capacity(bindings_owned.len());

        for b in &bindings_owned {
            let Some(obs) = by_rk.get(b.rating_key.trim()) else {
                unchanged += 1;
                resolutions.push((b.media_file_id.clone(), PlexConflictResolution::Unchanged));
                continue;
            };

            let active_allowed: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM media_files f
                     JOIN catalog_items c ON c.id = f.catalog_item_id
                     WHERE f.id = ?1 AND f.superseded IN (0, 1) AND NOT monarr_restricted_kind(c.kind)",
                    params![b.media_file_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if active_allowed.is_none() {
                return Err(MonarrError::NotFound(format!(
                    "media file '{}' unavailable for Plex reconciliation",
                    b.media_file_id
                )));
            }

            let existing = tx
                .query_row(
                    "SELECT media_file_id, profile_name, position_secs, duration_secs, completed, updated_at
                     FROM watch_progress WHERE media_file_id = ?1 AND profile_name = ?2",
                    params![b.media_file_id, profile],
                    |row| {
                        let updated: String = row.get(5)?;
                        Ok(WatchProgressRow {
                            media_file_id: row.get(0)?,
                            profile_name: row.get(1)?,
                            position_secs: row.get(2)?,
                            duration_secs: row.get(3)?,
                            completed: row.get::<_, i64>(4)? != 0,
                            updated_at: DateTime::parse_from_rfc3339(&updated)
                                .map(|d| d.with_timezone(&Utc))
                                .unwrap_or(now),
                        })
                    },
                )
                .optional()
                .map_err(db_err)?;

            let (next_row, outcome) =
                resolve_plex_progress_conflict(existing.as_ref(), obs, b.duration_secs, now);
            if let Some(mut row) = next_row {
                row.media_file_id = b.media_file_id.clone();
                row.profile_name = profile.clone();
                tx.execute(
                    "INSERT INTO watch_progress (media_file_id, profile_name, position_secs, duration_secs, completed, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(media_file_id, profile_name) DO UPDATE SET
                       position_secs = excluded.position_secs,
                       duration_secs = excluded.duration_secs,
                       completed = excluded.completed,
                       updated_at = excluded.updated_at",
                    params![
                        row.media_file_id,
                        row.profile_name,
                        row.position_secs,
                        row.duration_secs,
                        i64::from(row.completed),
                        row.updated_at.to_rfc3339(),
                    ],
                )
                .map_err(db_err)?;
                applied += 1;
            } else if matches!(outcome, PlexConflictResolution::KeptLocalNewer) {
                kept_local += 1;
            } else {
                unchanged += 1;
            }
            resolutions.push((b.media_file_id.clone(), outcome));
        }

        let report = PlexReconcileReport {
            machine_id: machine_id.clone(),
            account_id: account.clone(),
            local_profile: profile.clone(),
            revision,
            applied,
            kept_local,
            unchanged,
            already_applied: false,
            resolutions,
        };
        store_kv_json(
            &tx,
            &cursor_key,
            &PlexReconcileCursor {
                last_revision: revision,
                last_report: report.clone(),
            },
        )?;
        tx.commit().map_err(db_err)?;
        Ok(report)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::PathMapper;
    use crate::sync::sync_library;
    use axum::extract::Path as AxumPath;
    use axum::{routing::get, Json, Router};
    use monarr_core::{CatalogItem, MediaKind, SecretString};
    use monarr_db::MediaFileEntry;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    async fn seed_movie_with_file(
        db: &Database,
        cat_id: &str,
        mf_id: &str,
        title: &str,
        path: PathBuf,
    ) {
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: cat_id.into(),
            kind: MediaKind::Movie,
            title: title.into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "hd".into(),
            root_path: PathBuf::from("/media/movies"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        db.insert_media_file(&MediaFileEntry {
            id: mf_id.into(),
            catalog_item_id: cat_id.into(),
            path,
            size_bytes: 1_000_000,
            dev: 1,
            ino: 100,
            quality_label: "1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();
    }

    async fn spawn_mock_plex(
        machine_id: &'static str,
        truncate_mode: Arc<AtomicUsize>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let hits = Arc::new(Mutex::new(0usize));
        let _ = hits;
        let app = Router::new()
            .route(
                "/identity",
                get(move || async move {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": machine_id,
                            "version": "1.41.0",
                            "friendlyName": format!("Plex-{machine_id}")
                        }
                    }))
                }),
            )
            .route(
                "/library/sections",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "Directory": [{
                                "key": "1",
                                "title": "Movies",
                                "type": "movie",
                                "uuid": "sec-movies-uuid"
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{sec}/all",
                get(move |AxumPath(_sec): AxumPath<String>| {
                    let truncate_mode = Arc::clone(&truncate_mode);
                    async move {
                        if truncate_mode.load(Ordering::SeqCst) == 1 {
                            return Json(json!({
                                "MediaContainer": {
                                    "totalSize": 10,
                                    "Metadata": []
                                }
                            }));
                        }
                        Json(json!({
                            "MediaContainer": {
                                "totalSize": 1,
                                "Metadata": [{
                                    "ratingKey": "500",
                                    "type": "movie",
                                    "title": "Equal Key Movie",
                                    "year": 2025,
                                    "Media": [{ "Part": [{ "file": "/media/movies/MovieA.mkv" }] }]
                                }]
                            }
                        }))
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), task)
    }

    #[tokio::test]
    async fn p15c_plex_reconciles_equal_rating_keys_by_server_account_revision_and_resolves_conflicts(
    ) {
        let db = Database::open_in_memory().unwrap();
        seed_movie_with_file(
            &db,
            "cat-srv1",
            "mf-srv1",
            "Server 1 Film",
            PathBuf::from("/media/movies/MovieA.mkv"),
        )
        .await;
        seed_movie_with_file(
            &db,
            "cat-srv2",
            "mf-srv2",
            "Server 2 Film",
            PathBuf::from("/media/movies/MovieB.mkv"),
        )
        .await;

        let trunc_a = Arc::new(AtomicUsize::new(0));
        let trunc_b = Arc::new(AtomicUsize::new(0));
        let (url_a, srv_a) = spawn_mock_plex("machine-alpha", Arc::clone(&trunc_a)).await;
        let (url_b, srv_b) = spawn_mock_plex("machine-beta", Arc::clone(&trunc_b)).await;
        let client_a =
            PlexClient::new(&url_a, SecretString::new("tok-a"), "monarr-test-a".into()).unwrap();
        let client_b =
            PlexClient::new(&url_b, SecretString::new("tok-b"), "monarr-test-b".into()).unwrap();

        // Seed newer local progress on mf-srv1 for alice; remote older update must NOT overwrite it.
        let t1 = DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t2 = DateTime::parse_from_rfc3339("2026-12-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t3 = DateTime::parse_from_rfc3339("2026-12-01T14:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        db.upsert_watch_progress(&WatchProgressRow {
            media_file_id: "mf-srv1".into(),
            profile_name: "alice".into(),
            position_secs: 900.0,
            duration_secs: 1800.0,
            completed: false,
            updated_at: t2,
        })
        .await
        .unwrap();

        // Mismatched server identity fails closed before DB changes.
        let spoof = reconcile_plex_progress_verified(
            &client_a,
            "machine-beta",
            &db,
            "acct-1",
            "alice",
            1,
            &[PlexProgressBinding {
                rating_key: "500".into(),
                media_file_id: "mf-srv1".into(),
                duration_secs: 1800.0,
            }],
            &[],
            false,
        )
        .await;
        assert!(matches!(spoof, Err(MonarrError::Policy(_))));

        // Truncated scan refuses snapshot-gated reconciliation cleanly.
        trunc_a.store(1, Ordering::SeqCst);
        let mapper = PathMapper::new(vec![]);
        let trunc_rep = sync_library(&client_a, &db, &mapper, &[]).await.unwrap();
        assert!(!trunc_rep.complete);
        let denied_trunc = reconcile_plex_progress_verified(
            &client_a,
            "machine-alpha",
            &db,
            "acct-1",
            "alice",
            1,
            &[],
            &[],
            true,
        )
        .await;
        assert!(matches!(denied_trunc, Err(MonarrError::Policy(_))));

        // Complete scan enables snapshot-gated reconciliation.
        trunc_a.store(0, Ordering::SeqCst);
        let ok_rep = sync_library(&client_a, &db, &mapper, &[]).await.unwrap();
        assert!(ok_rep.complete);

        // Older remote event (t1 < t2) keeps local 900s on mf-srv1; replay is idempotent.
        let r1 = reconcile_plex_progress_verified(
            &client_a,
            "machine-alpha",
            &db,
            "acct-1",
            "alice",
            1,
            &[PlexProgressBinding {
                rating_key: "500".into(),
                media_file_id: "mf-srv1".into(),
                duration_secs: 1800.0,
            }],
            &[PlexProgressObservation {
                rating_key: "500".into(),
                view_offset_ms: 300_000,
                duration_ms: 1_800_000,
                view_count: 0,
                last_viewed_at: Some(t1),
            }],
            true,
        )
        .await
        .unwrap();
        assert_eq!(r1.kept_local, 1);
        assert_eq!(
            db.get_watch_progress("mf-srv1", "alice")
                .await
                .unwrap()
                .unwrap()
                .position_secs,
            900.0
        );

        let r1_replay = reconcile_plex_progress_verified(
            &client_a,
            "machine-alpha",
            &db,
            "acct-1",
            "alice",
            1,
            &[PlexProgressBinding {
                rating_key: "500".into(),
                media_file_id: "mf-srv1".into(),
                duration_secs: 1800.0,
            }],
            &[],
            true,
        )
        .await
        .unwrap();
        assert!(r1_replay.already_applied);

        // Equal ratingKey "500" on second server machine-beta and second account acct-2 reconciles independently.
        let r_beta = reconcile_plex_progress_verified(
            &client_b,
            "machine-beta",
            &db,
            "acct-2",
            "bob",
            1,
            &[PlexProgressBinding {
                rating_key: "500".into(),
                media_file_id: "mf-srv2".into(),
                duration_secs: 1800.0,
            }],
            &[PlexProgressObservation {
                rating_key: "500".into(),
                view_offset_ms: 1_500_000,
                duration_ms: 1_800_000,
                view_count: 1,
                last_viewed_at: Some(t3),
            }],
            false,
        )
        .await
        .unwrap();
        assert_eq!(r_beta.applied, 1);
        let bob_row = db
            .get_watch_progress("mf-srv2", "bob")
            .await
            .unwrap()
            .unwrap();
        assert!(bob_row.completed);
        assert_eq!(bob_row.position_secs, 1500.0);
        // Alice on machine-alpha stayed isolated from Bob's progress!
        assert!(db
            .get_watch_progress("mf-srv1", "bob")
            .await
            .unwrap()
            .is_none());

        // Newer revision (rev=2 at t3) advances alice on mf-srv1; stale rev=1 afterward is rejected.
        let r2 = reconcile_plex_progress_verified(
            &client_a,
            "machine-alpha",
            &db,
            "acct-1",
            "alice",
            2,
            &[PlexProgressBinding {
                rating_key: "500".into(),
                media_file_id: "mf-srv1".into(),
                duration_secs: 1800.0,
            }],
            &[PlexProgressObservation {
                rating_key: "500".into(),
                view_offset_ms: 1_200_000,
                duration_ms: 1_800_000,
                view_count: 0,
                last_viewed_at: Some(t3),
            }],
            true,
        )
        .await
        .unwrap();
        assert_eq!(r2.applied, 1);
        assert_eq!(
            db.get_watch_progress("mf-srv1", "alice")
                .await
                .unwrap()
                .unwrap()
                .position_secs,
            1200.0
        );
        assert!(matches!(
            reconcile_plex_progress_verified(
                &client_a,
                "machine-alpha",
                &db,
                "acct-1",
                "alice",
                1,
                &[],
                &[],
                true,
            )
            .await,
            Err(MonarrError::Policy(_))
        ));

        srv_a.abort();
        srv_b.abort();
    }
}
