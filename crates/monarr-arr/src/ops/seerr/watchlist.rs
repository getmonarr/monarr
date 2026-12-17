//! Watchlist request authorization, validation, and key derivation.

use super::SubmitRichRequestInput;
use monarr_core::{MediaKind, MonarrError, Result};
use serde_json::Value;
use uuid::Uuid;

pub(super) struct ValidatedWatchlistInput {
    pub kind: MediaKind,
    pub scheme: &'static str,
    pub external_id: String,
    pub idempotency_key: String,
}

pub(super) fn validate_list_id(list_id: &str) -> Result<String> {
    if list_id.is_empty() || list_id.trim() != list_id || list_id.chars().any(char::is_control) {
        return Err(MonarrError::Parse(
            "list_id must be a non-empty exact identifier".into(),
        ));
    }
    Ok(list_id.to_owned())
}

fn parse_positive_decimal_i64(raw: &str) -> Option<u64> {
    if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let parsed = raw.parse::<i64>().ok()?;
    (parsed > 0).then_some(parsed as u64)
}

fn validate_external_provider_id(
    external_id: Option<&str>,
    expected_prefix: &str,
    forbidden_prefix: &str,
    kind_label: &str,
) -> Result<Option<u64>> {
    let Some(raw) = external_id else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Parse(
            "watchlist external_id cannot be empty".into(),
        ));
    }
    if trimmed.starts_with(forbidden_prefix) {
        return Err(MonarrError::Policy(format!(
            "{kind_label} watchlist request cannot include {forbidden_prefix} external_id"
        )));
    }
    let digits = trimmed.strip_prefix(expected_prefix).ok_or_else(|| {
        MonarrError::Policy(format!(
            "{kind_label} watchlist external_id must use {expected_prefix}<id>"
        ))
    })?;
    let parsed = parse_positive_decimal_i64(digits).ok_or_else(|| {
        MonarrError::Policy(format!(
            "{kind_label} watchlist external_id must be a positive decimal <= i64::MAX"
        ))
    })?;
    Ok(Some(parsed))
}

pub(super) fn validate_watchlist_input(
    input: &SubmitRichRequestInput,
) -> Result<ValidatedWatchlistInput> {
    input.kind.ensure_public_catalog()?;
    if !matches!(input.kind, MediaKind::Movie | MediaKind::Tv) {
        return Err(MonarrError::Policy(
            "watchlist requests only support movie and tv media".into(),
        ));
    }
    if input.title.trim().is_empty() {
        return Err(MonarrError::Parse("request title cannot be empty".into()));
    }
    if input.is_4k {
        return Err(MonarrError::Policy(
            "watchlist requests cannot request 4K slots".into(),
        ));
    }
    if input.season_numbers.is_some() {
        return Err(MonarrError::Policy(
            "watchlist requests cannot specify season_numbers".into(),
        ));
    }
    if input.quality_profile.is_some() {
        return Err(MonarrError::Policy(
            "watchlist requests cannot override quality_profile".into(),
        ));
    }
    if input.root_path.is_some() {
        return Err(MonarrError::Policy(
            "watchlist requests cannot override root_path".into(),
        ));
    }

    let (scheme, id) = match input.kind {
        MediaKind::Movie => {
            if input.tvdb_id.is_some() {
                return Err(MonarrError::Policy(
                    "movie watchlist request cannot include tvdb_id".into(),
                ));
            }
            let from_field = match input.tmdb_id {
                Some(id) if id >= 1 && id <= i64::MAX as u64 => Some(id),
                Some(_) => {
                    return Err(MonarrError::Policy(
                        "movie watchlist tmdb_id must be a positive integer <= i64::MAX".into(),
                    ))
                }
                None => None,
            };
            let from_ext = validate_external_provider_id(
                input.external_id.as_deref(),
                "tmdb:",
                "tvdb:",
                "movie",
            )?;
            let id = match (from_field, from_ext) {
                (Some(a), Some(b)) if a != b => {
                    return Err(MonarrError::Policy(
                        "mismatched tmdb_id and external_id in movie watchlist request".into(),
                    ))
                }
                (Some(id), _) | (_, Some(id)) => id,
                (None, None) => {
                    return Err(MonarrError::Policy(
                        "title-only movie watchlist requests are not allowed".into(),
                    ))
                }
            };
            ("tmdb", id)
        }
        MediaKind::Tv => {
            if input.tmdb_id.is_some() {
                return Err(MonarrError::Policy(
                    "tv watchlist request cannot include tmdb_id".into(),
                ));
            }
            let from_field = match input.tvdb_id {
                Some(id) if id >= 1 && id <= i64::MAX as u64 => Some(id),
                Some(_) => {
                    return Err(MonarrError::Policy(
                        "tv watchlist tvdb_id must be a positive integer <= i64::MAX".into(),
                    ))
                }
                None => None,
            };
            let from_ext = validate_external_provider_id(
                input.external_id.as_deref(),
                "tvdb:",
                "tmdb:",
                "tv",
            )?;
            let id = match (from_field, from_ext) {
                (Some(a), Some(b)) if a != b => {
                    return Err(MonarrError::Policy(
                        "mismatched tvdb_id and external_id in tv watchlist request".into(),
                    ))
                }
                (Some(id), _) | (_, Some(id)) => id,
                (None, None) => {
                    return Err(MonarrError::Policy(
                        "title-only tv watchlist requests are not allowed".into(),
                    ))
                }
            };
            ("tvdb", id)
        }
        _ => unreachable!("checked above"),
    };

    let external_id = id.to_string();
    let idempotency_key = format!("watchlist:{}:{scheme}:{external_id}", input.kind.as_str());
    Ok(ValidatedWatchlistInput {
        kind: input.kind,
        scheme,
        external_id,
        idempotency_key,
    })
}

pub(super) fn validate_request_user_id_from_config(
    config_json: &str,
    expected_user_id: &str,
) -> Result<()> {
    let parsed: Value = serde_json::from_str(config_json).map_err(|_| {
        MonarrError::Policy("watchlist import list config_json is invalid JSON".into())
    })?;
    let Some(obj) = parsed.as_object() else {
        return Err(MonarrError::Policy(
            "watchlist import list config_json must be an object".into(),
        ));
    };
    let Some(Value::String(uid)) = obj.get("request_user_id") else {
        return Err(MonarrError::Policy(
            "watchlist import list request_user_id is missing or not a string".into(),
        ));
    };
    if uid.is_empty()
        || uid.trim() != uid
        || uid.chars().any(char::is_control)
        || Uuid::parse_str(uid).is_err()
    {
        return Err(MonarrError::Policy(
            "watchlist import list request_user_id must be an exact user UUID".into(),
        ));
    }
    if uid != expected_user_id {
        return Err(MonarrError::Policy(
            "watchlist import list request_user_id does not match request principal".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{
        AuthService, CreateUserInput, Pbkdf2PasswordHasher, RequestListFilter, RequestsEngine,
        SeerrUserRecord, SubmitRichRequestInput, UpdateUserInput, UserRole,
    };
    use chrono::{DateTime, Duration as ChronoDuration, Utc};
    use monarr_core::{
        EventBus, MediaRequestRecord, MonarrError, RequestsModuleConfig, Result, SecretVault,
    };
    use monarr_db::rusqlite::params;
    use monarr_db::Database;
    use serde_json::json;
    use std::sync::Arc;
    use tempfile::tempdir;
    use uuid::Uuid;

    fn auth_for(db: &Database) -> AuthService {
        AuthService::new(db.clone(), SecretVault::ephemeral())
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()))
    }

    async fn create_user(
        db: &Database,
        username: &str,
        role: UserRole,
        movie_limit: Option<u32>,
        tv_limit: Option<u32>,
    ) -> SeerrUserRecord {
        auth_for(db)
            .create_user(CreateUserInput {
                username: username.into(),
                email: None,
                display_name: None,
                password: None,
                role,
                permissions: None,
                movie_quota_limit: movie_limit,
                movie_quota_days: Some(7),
                tv_quota_limit: tv_limit,
                tv_quota_days: Some(7),
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await
            .unwrap()
    }

    async fn insert_import_list(
        db: &Database,
        list_id: &str,
        kind: &str,
        provider: &str,
        enabled: bool,
        enable_auto_add: bool,
        config_json: serde_json::Value,
        updated_at: DateTime<Utc>,
    ) {
        let id = list_id.to_owned();
        let kind = kind.to_owned();
        let provider = provider.to_owned();
        let cfg = config_json.to_string();
        let ts = updated_at.to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO import_lists (
                    id, name, kind, provider, enabled, enable_auto_add,
                    config_json, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
                params![
                    id,
                    format!("List {id}"),
                    kind,
                    provider,
                    i64::from(enabled),
                    i64::from(enable_auto_add),
                    cfg,
                    ts,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn insert_import_list_item(
        db: &Database,
        list_id: &str,
        scheme: &str,
        external_id: &str,
        kind: &str,
        title: &str,
        year: Option<u16>,
    ) {
        let list_id = list_id.to_owned();
        let scheme = scheme.to_owned();
        let external_id = external_id.to_owned();
        let kind = kind.to_owned();
        let title = title.to_owned();
        let now = Utc::now().to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO import_list_items (
                    list_id, scheme, external_id, kind, title, year, rank, fetched_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)",
                params![
                    list_id,
                    scheme,
                    external_id,
                    kind,
                    title,
                    year.map(i64::from),
                    now,
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    }

    fn movie_input(title: &str, tmdb_id: u64) -> SubmitRichRequestInput {
        serde_json::from_value(json!({
            "kind": "movie",
            "title": title,
            "tmdb_id": tmdb_id,
            "year": 1999
        }))
        .unwrap()
    }

    fn tv_input(title: &str, tvdb_id: u64) -> SubmitRichRequestInput {
        serde_json::from_value(json!({
            "kind": "tv",
            "title": title,
            "tvdb_id": tvdb_id,
            "year": 2008
        }))
        .unwrap()
    }

    fn assert_policy(res: Result<MediaRequestRecord>, context: &str) {
        match res {
            Err(MonarrError::Policy(_)) => {}
            other => panic!(
                "{context}: expected policy error, got {:?}",
                other.map(|r| r.id)
            ),
        }
    }

    #[tokio::test]
    async fn watchlist_exact_list_account_and_idempotent_repeat() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("watchlist_ok.db")).unwrap();
        let engine = RequestsEngine::new(
            RequestsModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let user = create_user(&db, "plex_requester", UserRole::Requester, Some(1), Some(1)).await;

        let movie_list_id = Uuid::new_v4().to_string();
        let tv_list_id = Uuid::new_v4().to_string();
        let list_updated_at = Utc::now();

        insert_import_list(
            &db,
            &movie_list_id,
            "movie",
            "plex_watchlist",
            true,
            false,
            json!({ "request_user_id": user.id }),
            list_updated_at,
        )
        .await;
        insert_import_list_item(
            &db,
            &movie_list_id,
            "tmdb",
            "550",
            "movie",
            "Fight Club",
            Some(1999),
        )
        .await;

        insert_import_list(
            &db,
            &tv_list_id,
            "tv",
            "plex_watchlist",
            true,
            false,
            json!({ "request_user_id": user.id }),
            list_updated_at,
        )
        .await;
        insert_import_list_item(
            &db,
            &tv_list_id,
            "tvdb",
            "81189",
            "tv",
            "Breaking Bad",
            Some(2008),
        )
        .await;

        let movie_req = engine
            .submit_watchlist_request(
                &user,
                &movie_list_id,
                list_updated_at,
                movie_input("Fight Club", 550),
            )
            .await
            .unwrap();
        assert_eq!(movie_req.user_id.as_deref(), Some(user.id.as_str()));
        assert_eq!(movie_req.tmdb_id, Some(550));
        assert_eq!(movie_req.status, "pending");

        let tv_req = engine
            .submit_watchlist_request(
                &user,
                &tv_list_id,
                list_updated_at,
                tv_input("Breaking Bad", 81189),
            )
            .await
            .unwrap();
        assert_eq!(tv_req.user_id.as_deref(), Some(user.id.as_str()));
        assert_eq!(tv_req.tvdb_id, Some(81189));

        // Verify stored idempotency keys do not expose raw user or list IDs.
        let stored_keys: Vec<String> = db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT idempotency_key FROM request_reservations ORDER BY created_at")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                rows.collect::<monarr_db::rusqlite::Result<Vec<_>>>()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert_eq!(
            stored_keys,
            vec!["watchlist:movie:tmdb:550", "watchlist:tv:tvdb:81189"]
        );
        for key in &stored_keys {
            assert!(!key.contains(&user.id));
            assert!(!key.contains(&movie_list_id));
            assert!(!key.contains(&tv_list_id));
        }

        // Repeat succeeds idempotently even though movie quota (1) is now full.
        let repeat = engine
            .submit_watchlist_request(
                &user,
                &movie_list_id,
                list_updated_at,
                movie_input("Fight Club", 550),
            )
            .await
            .unwrap();
        assert_eq!(repeat.id, movie_req.id);

        // Repeat with altered trusted/input field conflicts.
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &movie_list_id,
                    list_updated_at,
                    movie_input("Different Title", 550),
                )
                .await,
            "changed title on watchlist replay",
        );

        // Second distinct movie hits the user's quota.
        insert_import_list_item(
            &db,
            &movie_list_id,
            "tmdb",
            "603",
            "movie",
            "The Matrix",
            Some(1999),
        )
        .await;
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &movie_list_id,
                    list_updated_at,
                    movie_input("The Matrix", 603),
                )
                .await,
            "quota exhausted for second watchlist movie",
        );

        assert_eq!(
            engine
                .list_requests_filtered(RequestListFilter {
                    user_id: Some(user.id.clone()),
                    ..Default::default()
                })
                .await
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn watchlist_denies_title_only_mixed_ids_unsupported_and_extras() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("watchlist_invalid.db")).unwrap();
        let engine = RequestsEngine::new(
            RequestsModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let user = create_user(&db, "requester", UserRole::Requester, Some(10), Some(10)).await;
        let list_id = Uuid::new_v4().to_string();
        let list_updated_at = Utc::now();
        insert_import_list(
            &db,
            &list_id,
            "movie",
            "plex_watchlist",
            true,
            false,
            json!({ "request_user_id": user.id }),
            list_updated_at,
        )
        .await;
        insert_import_list_item(&db, &list_id, "tmdb", "550", "movie", "Fight Club", None).await;

        // Title-only denied.
        let title_only: SubmitRichRequestInput =
            serde_json::from_value(json!({ "kind": "movie", "title": "Fight Club" })).unwrap();
        assert_policy(
            engine
                .submit_watchlist_request(&user, &list_id, list_updated_at, title_only)
                .await,
            "title-only",
        );

        // Unsupported kind denied.
        let music: SubmitRichRequestInput = serde_json::from_value(json!({
            "kind": "music", "title": "Album", "tmdb_id": 550
        }))
        .unwrap();
        assert_policy(
            engine
                .submit_watchlist_request(&user, &list_id, list_updated_at, music)
                .await,
            "unsupported kind",
        );

        // Mixed IDs denied.
        let mixed: SubmitRichRequestInput = serde_json::from_value(json!({
            "kind": "movie", "title": "Fight Club", "tmdb_id": 550, "tvdb_id": 100
        }))
        .unwrap();
        assert_policy(
            engine
                .submit_watchlist_request(&user, &list_id, list_updated_at, mixed)
                .await,
            "mixed ids",
        );

        // Extras & trusted field overrides denied.
        for extra in [
            json!({ "kind": "movie", "title": "Fight Club", "tmdb_id": 550, "is_4k": true }),
            json!({ "kind": "movie", "title": "Fight Club", "tmdb_id": 550, "quality_profile": "UHD" }),
            json!({ "kind": "movie", "title": "Fight Club", "tmdb_id": 550, "root_path": "/arbitrary" }),
            json!({ "kind": "tv", "title": "Show", "tvdb_id": 81189, "season_numbers": [1] }),
            json!({ "kind": "movie", "title": "Fight Club", "tmdb_id": (i64::MAX as u64) + 1 }),
        ] {
            let input: SubmitRichRequestInput = serde_json::from_value(extra).unwrap();
            assert_policy(
                engine
                    .submit_watchlist_request(&user, &list_id, list_updated_at, input)
                    .await,
                "extra or out-of-range field",
            );
        }
    }

    #[tokio::test]
    async fn watchlist_fails_closed_on_revoked_list_revoked_account_and_removal_while_manual_stays_intact(
    ) {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("watchlist_revoked.db")).unwrap();
        let engine = RequestsEngine::new(
            RequestsModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let auth = auth_for(&db);
        let user = create_user(&db, "wl_user", UserRole::Requester, Some(5), Some(5)).await;
        let other_user =
            create_user(&db, "manual_user", UserRole::Requester, Some(5), Some(5)).await;

        let list_id = Uuid::new_v4().to_string();
        let list_updated_at = Utc::now();
        insert_import_list(
            &db,
            &list_id,
            "movie",
            "plex_watchlist",
            true,
            false,
            json!({ "request_user_id": user.id }),
            list_updated_at,
        )
        .await;
        insert_import_list_item(
            &db,
            &list_id,
            "tmdb",
            "550",
            "movie",
            "Fight Club",
            Some(1999),
        )
        .await;

        // Initial submission succeeds.
        let initial = engine
            .submit_watchlist_request(
                &user,
                &list_id,
                list_updated_at,
                movie_input("Fight Club", 550),
            )
            .await
            .unwrap();

        // 1. Disabling list revokes even repeat replay.
        db.with_conn({
            let lid = list_id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE import_lists SET enabled = 0 WHERE id = ?1",
                    params![lid],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &list_id,
                    list_updated_at,
                    movie_input("Fight Club", 550),
                )
                .await,
            "disabled list on replay",
        );

        // Re-enable list, but flip enable_auto_add=1 -> fails closed.
        db.with_conn({
            let lid = list_id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE import_lists SET enabled = 1, enable_auto_add = 1 WHERE id = ?1",
                    params![lid],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &list_id,
                    list_updated_at,
                    movie_input("Fight Club", 550),
                )
                .await,
            "enable_auto_add=1",
        );

        // Restore enable_auto_add=0, change list updated_at -> stale revision fails closed.
        let new_rev = (list_updated_at + ChronoDuration::seconds(5)).to_rfc3339();
        db.with_conn({
            let lid = list_id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE import_lists SET enable_auto_add = 0, updated_at = ?2 WHERE id = ?1",
                    params![lid, new_rev],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &list_id,
                    list_updated_at,
                    movie_input("Fight Club", 550),
                )
                .await,
            "stale list revision",
        );

        // Restore list revision, remove active import_list_items row -> fails closed.
        db.with_conn({
            let lid = list_id.clone();
            let orig_rev = list_updated_at.to_rfc3339();
            move |conn| {
                conn.execute(
                    "UPDATE import_lists SET updated_at = ?2 WHERE id = ?1",
                    params![lid, orig_rev],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "DELETE FROM import_list_items WHERE list_id = ?1",
                    params![lid],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &list_id,
                    list_updated_at,
                    movie_input("Fight Club", 550),
                )
                .await,
            "removed import_list_items row",
        );

        // Re-insert item, change request_user_id to another user -> fails closed.
        insert_import_list_item(
            &db,
            &list_id,
            "tmdb",
            "550",
            "movie",
            "Fight Club",
            Some(1999),
        )
        .await;
        db.with_conn({
            let lid = list_id.clone();
            let other_cfg = json!({ "request_user_id": other_user.id }).to_string();
            move |conn| {
                conn.execute(
                    "UPDATE import_lists SET config_json = ?2 WHERE id = ?1",
                    params![lid, other_cfg],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &list_id,
                    list_updated_at,
                    movie_input("Fight Club", 550),
                )
                .await,
            "mismatched request_user_id",
        );

        // Restore request_user_id, disable user account -> fails closed.
        db.with_conn({
            let lid = list_id.clone();
            let cfg = json!({ "request_user_id": user.id }).to_string();
            move |conn| {
                conn.execute(
                    "UPDATE import_lists SET config_json = ?2 WHERE id = ?1",
                    params![lid, cfg],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        auth.update_user(
            &user.id,
            UpdateUserInput {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &list_id,
                    list_updated_at,
                    movie_input("Fight Club", 550),
                )
                .await,
            "revoked user account",
        );

        // Delete import_lists row completely -> fails closed.
        db.with_conn({
            let lid = list_id.clone();
            move |conn| {
                conn.execute("DELETE FROM import_lists WHERE id = ?1", params![lid])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &list_id,
                    list_updated_at,
                    movie_input("Fight Club", 550),
                )
                .await,
            "deleted import list",
        );

        // Unrelated manual request remains completely intact!
        let manual = engine
            .submit_user_request(&other_user, movie_input("Inception", 27205))
            .await
            .unwrap();
        assert_eq!(manual.user_id.as_deref(), Some(other_user.id.as_str()));
        assert_ne!(manual.id, initial.id);
    }

    #[tokio::test]
    async fn watchlist_any_list_allows_eligible_items_and_rejects_wrong_kind_or_safeguard_bypass() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("watchlist_any.db")).unwrap();
        let engine = RequestsEngine::new(
            RequestsModuleConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let user = create_user(&db, "any_wl_user", UserRole::Requester, Some(5), Some(5)).await;

        let any_list_id = Uuid::new_v4().to_string();
        let fixed_movie_list_id = Uuid::new_v4().to_string();
        let non_plex_any_list_id = Uuid::new_v4().to_string();
        let list_updated_at = Utc::now();

        insert_import_list(
            &db,
            &any_list_id,
            "any",
            "plex_watchlist",
            true,
            false,
            json!({ "request_user_id": user.id }),
            list_updated_at,
        )
        .await;
        insert_import_list_item(
            &db,
            &any_list_id,
            "tmdb",
            "550",
            "movie",
            "Fight Club",
            Some(1999),
        )
        .await;
        insert_import_list_item(
            &db,
            &any_list_id,
            "tvdb",
            "81189",
            "tv",
            "Breaking Bad",
            Some(2008),
        )
        .await;
        // Mismatched item kind+scheme on the 'any' list must never authorize a request.
        insert_import_list_item(
            &db,
            &any_list_id,
            "tmdb",
            "603",
            "tv",
            "The Matrix",
            Some(1999),
        )
        .await;

        // Valid movie and tv requests on the 'any' list succeed.
        let movie_req = engine
            .submit_watchlist_request(
                &user,
                &any_list_id,
                list_updated_at,
                movie_input("Fight Club", 550),
            )
            .await
            .unwrap();
        assert_eq!(movie_req.user_id.as_deref(), Some(user.id.as_str()));
        assert_eq!(movie_req.tmdb_id, Some(550));

        let tv_req = engine
            .submit_watchlist_request(
                &user,
                &any_list_id,
                list_updated_at,
                tv_input("Breaking Bad", 81189),
            )
            .await
            .unwrap();
        assert_eq!(tv_req.user_id.as_deref(), Some(user.id.as_str()));
        assert_eq!(tv_req.tvdb_id, Some(81189));

        // Idempotent replay on the 'any' list returns the existing request.
        let repeat = engine
            .submit_watchlist_request(
                &user,
                &any_list_id,
                list_updated_at,
                movie_input("Fight Club", 550),
            )
            .await
            .unwrap();
        assert_eq!(repeat.id, movie_req.id);

        // Wrong-kind requests against items on the 'any' list are refused.
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &any_list_id,
                    list_updated_at,
                    tv_input("Fight Club", 550),
                )
                .await,
            "tv request for movie item on any list",
        );
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &any_list_id,
                    list_updated_at,
                    movie_input("Breaking Bad", 81189),
                )
                .await,
            "movie request for tv item on any list",
        );
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &any_list_id,
                    list_updated_at,
                    movie_input("The Matrix", 603),
                )
                .await,
            "movie request for item stored with kind=tv on any list",
        );

        // Unsupported kind and mixed extra identities remain refused on 'any' list.
        let unsupported: SubmitRichRequestInput = serde_json::from_value(json!({
            "kind": "music", "title": "Album", "tmdb_id": 550
        }))
        .unwrap();
        assert_policy(
            engine
                .submit_watchlist_request(&user, &any_list_id, list_updated_at, unsupported)
                .await,
            "unsupported kind on any list",
        );

        let mixed: SubmitRichRequestInput = serde_json::from_value(json!({
            "kind": "movie", "title": "Fight Club", "tmdb_id": 550, "tvdb_id": 81189
        }))
        .unwrap();
        assert_policy(
            engine
                .submit_watchlist_request(&user, &any_list_id, list_updated_at, mixed)
                .await,
            "mixed ids on any list",
        );

        // Fixed-kind list still refuses mismatched kind even if item exists.
        insert_import_list(
            &db,
            &fixed_movie_list_id,
            "movie",
            "plex_watchlist",
            true,
            false,
            json!({ "request_user_id": user.id }),
            list_updated_at,
        )
        .await;
        insert_import_list_item(
            &db,
            &fixed_movie_list_id,
            "tvdb",
            "81189",
            "tv",
            "Breaking Bad",
            Some(2008),
        )
        .await;
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &fixed_movie_list_id,
                    list_updated_at,
                    tv_input("Breaking Bad", 81189),
                )
                .await,
            "tv request on fixed movie list",
        );

        // Non-plex_watchlist provider with kind='any' is refused.
        insert_import_list(
            &db,
            &non_plex_any_list_id,
            "any",
            "trakt",
            true,
            false,
            json!({ "request_user_id": user.id }),
            list_updated_at,
        )
        .await;
        insert_import_list_item(
            &db,
            &non_plex_any_list_id,
            "tmdb",
            "550",
            "movie",
            "Fight Club",
            Some(1999),
        )
        .await;
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &non_plex_any_list_id,
                    list_updated_at,
                    movie_input("Fight Club", 550),
                )
                .await,
            "non-plex provider with kind=any",
        );

        // Disabling the 'any' list revokes even idempotent replay.
        db.with_conn({
            let lid = any_list_id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE import_lists SET enabled = 0 WHERE id = ?1",
                    params![lid],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();
        assert_policy(
            engine
                .submit_watchlist_request(
                    &user,
                    &any_list_id,
                    list_updated_at,
                    movie_input("Fight Club", 550),
                )
                .await,
            "disabled any list on replay",
        );
    }
}
