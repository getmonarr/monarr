use crate::ops::seerr::auth::{
    AuthService, CreateUserInput, Pbkdf2PasswordHasher, PermissionFlags, SeerrUserRecord,
    UpdateUserInput, UserRole,
};
use crate::ops::seerr::{upsert_full_media_request, RequestsEngine, SubmitRichRequestInput};
use chrono::Utc;
use monarr_core::{
    CatalogItem, EventBus, MediaKind, MediaRequestRecord, MonarrError, Result, SecretVault,
};
use monarr_db::horizon::HorizonTitleRow;
use monarr_db::rusqlite::params;
use monarr_db::{Database, MediaFileEntry};
use serde_json::{json, Value};
use std::path::Path;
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
    display_name: Option<&str>,
    role: UserRole,
    permissions: Option<PermissionFlags>,
) -> SeerrUserRecord {
    auth_for(db)
        .create_user(CreateUserInput {
            username: username.into(),
            email: None,
            display_name: display_name.map(str::to_string),
            password: None,
            role,
            permissions,
            movie_quota_limit: None,
            movie_quota_days: Some(7),
            tv_quota_limit: None,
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

async fn seed_active_native_movie(
    db: &Database,
    dir: &Path,
    catalog_id: &str,
    title: &str,
    year: Option<u16>,
    tmdb_id: u64,
) {
    let now = Utc::now();
    db.upsert_catalog_item(&CatalogItem {
        id: catalog_id.into(),
        kind: MediaKind::Movie,
        title: title.into(),
        year,
        external_id: Some(format!("tmdb:{tmdb_id}")),
        monitored: true,
        quality_profile: "default".into(),
        root_path: dir.to_path_buf(),
        status: "available".into(),
        metadata_json: json!({ "tmdb_id": tmdb_id }),
        created_at: now,
        updated_at: now,
    })
    .await
    .unwrap();

    let file_path = dir.join(format!("{catalog_id}.mkv"));
    std::fs::write(&file_path, b"verified-movie-bytes").unwrap();
    let identity = monarr_storage::StorageEngine::inspect_file(&file_path).unwrap();
    db.insert_media_file(&MediaFileEntry {
        id: format!("mf-{catalog_id}"),
        catalog_item_id: catalog_id.into(),
        path: file_path,
        dev: identity.dev,
        ino: identity.ino,
        size_bytes: identity.size_bytes,
        quality_label: "WEBDL-1080p".into(),
        score: 1000,
        source_info_hash: None,
        imported_at: now,
    })
    .await
    .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn seed_horizon_title(
    db: &Database,
    id: &str,
    kind: &str,
    title: &str,
    year: Option<u16>,
    tmdb_id: Option<u64>,
    tvdb_id: Option<u64>,
    genre: Option<&str>,
    catalog_item_id: Option<&str>,
    curation_state: &str,
) {
    let now = Utc::now();
    db.horizon_upsert_title(&HorizonTitleRow {
        id: id.into(),
        kind: kind.into(),
        title: title.into(),
        normalized_title: title.to_ascii_lowercase(),
        year,
        imdb_id: None,
        tmdb_id,
        tvdb_id,
        tvmaze_id: None,
        network: None,
        genre: genre.map(str::to_string),
        overview: None,
        poster_url: None,
        backdrop_url: None,
        popularity_users: 100,
        heat_score: 50,
        heat_signals: json!({}),
        show_type: None,
        language: None,
        rating: None,
        series_status: None,
        is_streaming: false,
        air_schedule: None,
        is_new_series: false,
        first_seen_at: now,
        source_added_at: None,
        status: "active".into(),
        curation_state: curation_state.into(),
        catalog_item_id: catalog_item_id.map(str::to_string),
        updated_at: now,
    })
    .await
    .unwrap();
}

async fn submit_movie_request(
    eng: &RequestsEngine,
    user: &SeerrUserRecord,
    title: &str,
    year: Option<u16>,
    tmdb_id: u64,
) -> MediaRequestRecord {
    eng.submit_user_request(
        user,
        SubmitRichRequestInput {
            kind: MediaKind::Movie,
            title: title.into(),
            year,
            tmdb_id: Some(tmdb_id),
            tvdb_id: None,
            external_id: None,
            season_numbers: None,
            quality_profile: None,
            root_path: None,
            is_4k: false,
            note: None,
            poster_url: None,
        },
    )
    .await
    .unwrap()
}

async fn fulfill_movie_request(
    db: &Database,
    eng: &RequestsEngine,
    request_id: &str,
    catalog_item_id: &str,
) -> MediaRequestRecord {
    let req_id = request_id.to_string();
    let cid = catalog_item_id.to_string();
    let now_s = Utc::now().to_rfc3339();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE media_requests
             SET status = 'available',
                 media_status = 'available',
                 catalog_item_id = ?2,
                 updated_at = ?3
             WHERE id = ?1",
            params![req_id, cid, now_s],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();
    eng.get_request(request_id).await.unwrap().unwrap()
}

async fn seed_historical_available_movie_request(
    db: &Database,
    requested_by: &str,
    user_id: Option<&str>,
    title: &str,
    year: Option<u16>,
    tmdb_id: u64,
    catalog_item_id: &str,
) -> MediaRequestRecord {
    let now = Utc::now();
    let rec = MediaRequestRecord {
        id: Uuid::new_v4().to_string(),
        kind: MediaKind::Movie,
        title: title.into(),
        external_id: Some(format!("tmdb:{tmdb_id}")),
        requested_by: requested_by.into(),
        status: "available".into(),
        catalog_item_id: Some(catalog_item_id.into()),
        created_at: now,
        updated_at: now,
        user_id: user_id.map(str::to_string),
        tmdb_id: Some(tmdb_id),
        tvdb_id: None,
        season_numbers: None,
        seasons_available: Vec::new(),
        quality_profile: None,
        root_path: None,
        is_4k: false,
        note: None,
        approved_by: Some("auto".into()),
        declined_reason: None,
        media_status: "available".into(),
        plex_rating_key: None,
        poster_url: None,
        year,
    };
    upsert_full_media_request(db, &rec).await.unwrap();
    rec
}

fn assert_policy_or_parse_err(res: Result<Value>, context: &str) {
    match res {
        Err(MonarrError::Policy(_) | MonarrError::Parse(_)) => {}
        other => panic!("{context}: expected Policy or Parse error, got {other:?}"),
    }
}

async fn table_count_for_user(db: &Database, table: &str, user_id: &str) -> i64 {
    let sql = format!("SELECT COUNT(*) FROM {table} WHERE user_id = ?1");
    let uid = user_id.to_string();
    db.with_conn(move |conn| {
        conn.query_row(&sql, params![uid], |r| r.get(0))
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn suggestions_defaults_empty_and_consent_alone_does_not_infer_from_names() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    let user = create_user(
        &db,
        "alice",
        Some("Alice Display"),
        UserRole::Requester,
        None,
    )
    .await;

    let owned_pending = submit_movie_request(&eng, &user, "Dune", Some(2021), 438631).await;
    seed_active_native_movie(&db, dir.path(), "cat-dune", "Dune", Some(2021), 438631).await;
    seed_horizon_title(
        &db,
        "hz-dune",
        "movie",
        "Dune",
        Some(2021),
        Some(438631),
        None,
        Some("Sci-Fi"),
        Some("cat-dune"),
        "active",
    )
    .await;
    seed_horizon_title(
        &db,
        "hz-arrival",
        "movie",
        "Arrival",
        Some(2016),
        Some(329865),
        None,
        Some("Sci-Fi"),
        None,
        "active",
    )
    .await;

    // Owned available request not yet marked watched, plus legacy label matching username/display_name.
    let owned_avail = fulfill_movie_request(&db, &eng, &owned_pending.id, "cat-dune").await;
    assert_eq!(owned_avail.user_id.as_deref(), Some(user.id.as_str()));
    let _legacy = seed_historical_available_movie_request(
        &db,
        "Alice Display",
        None,
        "Dune",
        Some(2021),
        438631,
        "cat-dune",
    )
    .await;

    // Default GET is disabled and empty.
    let initial = eng.requester_suggestions(&user, None).await.unwrap();
    assert_eq!(initial, json!({ "enabled": false, "results": [] }));
    assert_eq!(
        table_count_for_user(&db, "requester_suggestion_prefs", &user.id).await,
        0
    );

    // Explicit consent alone enables suggestions without inferring genres from owned/named requests.
    let consented = eng
        .requester_suggestions(&user, Some(json!({ "op": "consent", "enabled": true })))
        .await
        .unwrap();
    assert_eq!(consented, json!({ "enabled": true, "results": [] }));
    assert_eq!(
        table_count_for_user(&db, "requester_suggestion_prefs", &user.id).await,
        1
    );
    assert_eq!(
        table_count_for_user(&db, "requester_watched_requests", &user.id).await,
        0
    );

    let after_get = eng.requester_suggestions(&user, None).await.unwrap();
    assert_eq!(after_get, json!({ "enabled": true, "results": [] }));
}

#[tokio::test]
async fn suggestions_watched_action_personalizes_and_limits_to_twelve() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    let user = create_user(&db, "watcher", None, UserRole::Requester, None).await;

    let pending_req =
        submit_movie_request(&eng, &user, "Blade Runner 2049", Some(2017), 335984).await;
    seed_active_native_movie(
        &db,
        dir.path(),
        "cat-blade",
        "Blade Runner 2049",
        Some(2017),
        335984,
    )
    .await;
    seed_horizon_title(
        &db,
        "hz-blade",
        "movie",
        "Blade Runner 2049",
        Some(2017),
        Some(335984),
        None,
        Some("Sci-Fi"),
        Some("cat-blade"),
        "active",
    )
    .await;
    let req = fulfill_movie_request(&db, &eng, &pending_req.id, "cat-blade").await;
    assert_eq!(req.user_id.as_deref(), Some(user.id.as_str()));

    // Seed 14 unowned Sci-Fi recommendations (movies & TV) and 1 unrelated Comedy title.
    for idx in 1..=14u64 {
        if idx % 2 == 0 {
            seed_horizon_title(
                &db,
                &format!("hz-scifi-tv-{idx}"),
                "tv",
                &format!("SciFi Show {idx}"),
                Some(2024),
                None,
                Some(70_000 + idx),
                Some("Sci-Fi"),
                None,
                "active",
            )
            .await;
        } else {
            seed_horizon_title(
                &db,
                &format!("hz-scifi-mov-{idx}"),
                "movie",
                &format!("SciFi Movie {idx}"),
                Some(2023),
                Some(80_000 + idx),
                None,
                Some("Sci-Fi"),
                None,
                "active",
            )
            .await;
        }
    }
    seed_horizon_title(
        &db,
        "hz-comedy",
        "movie",
        "Pure Comedy",
        Some(2022),
        Some(99_001),
        None,
        Some("Comedy"),
        None,
        "active",
    )
    .await;

    // Marking watched before consent is denied.
    assert_policy_or_parse_err(
        eng.requester_suggestions(
            &user,
            Some(json!({ "op": "watched", "request_id": req.id })),
        )
        .await,
        "watched before consent",
    );

    eng.requester_suggestions(&user, Some(json!({ "op": "consent", "enabled": true })))
        .await
        .unwrap();
    let res = eng
        .requester_suggestions(
            &user,
            Some(json!({ "op": "watched", "request_id": req.id })),
        )
        .await
        .unwrap();

    assert_eq!(res["enabled"], json!(true));
    let items = res["results"].as_array().expect("results array");
    assert_eq!(items.len(), 12, "suggestions must be capped at 12");
    for item in items {
        let kind = item["kind"].as_str().unwrap();
        assert!(kind == "movie" || kind == "tv");
        assert!(item["provider_id"].as_u64().unwrap() > 0);
        let title = item["title"].as_str().unwrap();
        assert_ne!(title, "Blade Runner 2049");
        assert_ne!(title, "Pure Comedy");
        assert_eq!(item["reason"], json!("Matches your watched genres"));
    }
}

#[tokio::test]
async fn suggestions_denies_spoofed_unowned_and_unavailable_requests() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    let alice = create_user(&db, "alice", Some("Shared Name"), UserRole::Requester, None).await;
    let bob = create_user(&db, "bob", None, UserRole::Requester, None).await;

    eng.requester_suggestions(&alice, Some(json!({ "op": "consent", "enabled": true })))
        .await
        .unwrap();

    let bob_pending = submit_movie_request(&eng, &bob, "Owned Movie", Some(2020), 1001).await;
    seed_active_native_movie(
        &db,
        dir.path(),
        "cat-owned",
        "Owned Movie",
        Some(2020),
        1001,
    )
    .await;
    seed_horizon_title(
        &db,
        "hz-owned",
        "movie",
        "Owned Movie",
        Some(2020),
        Some(1001),
        None,
        Some("Drama"),
        Some("cat-owned"),
        "active",
    )
    .await;
    seed_horizon_title(
        &db,
        "hz-rec",
        "movie",
        "Drama Rec",
        Some(2021),
        Some(1002),
        None,
        Some("Drama"),
        None,
        "active",
    )
    .await;

    // Bob's available request.
    let bob_req = fulfill_movie_request(&db, &eng, &bob_pending.id, "cat-owned").await;
    assert_eq!(bob_req.user_id.as_deref(), Some(bob.id.as_str()));

    // Legacy unowned request with requested_by matching Alice's display_name.
    let legacy_req = seed_historical_available_movie_request(
        &db,
        "Shared Name",
        None,
        "Owned Movie",
        Some(2020),
        1001,
        "cat-owned",
    )
    .await;

    // Alice's pending request (unavailable).
    let pending_req = eng
        .submit_user_request(
            &alice,
            SubmitRichRequestInput {
                kind: MediaKind::Movie,
                title: "Pending Movie".into(),
                year: Some(2024),
                tmdb_id: Some(1003),
                tvdb_id: None,
                external_id: None,
                season_numbers: None,
                quality_profile: None,
                root_path: None,
                is_4k: false,
                note: None,
                poster_url: None,
            },
        )
        .await
        .unwrap();

    // Alice's request marked available in table, but pointing to a catalog item with NO verified file.
    let unverified_pending =
        submit_movie_request(&eng, &alice, "Unverified Movie", Some(2023), 1004).await;
    db.upsert_catalog_item(&CatalogItem {
        id: "cat-unverified".into(),
        kind: MediaKind::Movie,
        title: "Unverified Movie".into(),
        year: Some(2023),
        external_id: Some("tmdb:1004".into()),
        monitored: true,
        quality_profile: "default".into(),
        root_path: dir.path().to_path_buf(),
        status: "wanted".into(),
        metadata_json: json!({ "tmdb_id": 1004 }),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    })
    .await
    .unwrap();
    seed_horizon_title(
        &db,
        "hz-unverified",
        "movie",
        "Unverified Movie",
        Some(2023),
        Some(1004),
        None,
        Some("Drama"),
        Some("cat-unverified"),
        "active",
    )
    .await;
    let unverified_req =
        fulfill_movie_request(&db, &eng, &unverified_pending.id, "cat-unverified").await;

    for bad_id in [
        "",
        "   ",
        "spoofed-nonexistent-id",
        bob_req.id.as_str(),
        legacy_req.id.as_str(),
        pending_req.id.as_str(),
        unverified_req.id.as_str(),
    ] {
        let res = eng
            .requester_suggestions(
                &alice,
                Some(json!({ "op": "watched", "request_id": bad_id })),
            )
            .await;
        assert_policy_or_parse_err(res, &format!("watched request_id={bad_id:?}"));
    }

    assert_eq!(
        table_count_for_user(&db, "requester_watched_requests", &alice.id).await,
        0
    );
    assert_eq!(
        eng.requester_suggestions(&alice, None).await.unwrap(),
        json!({ "enabled": true, "results": [] })
    );
}

#[tokio::test]
async fn suggestions_two_accounts_remain_private() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    let alice = create_user(&db, "alice", None, UserRole::Requester, None).await;
    let bob = create_user(&db, "bob", None, UserRole::Requester, None).await;

    let pending_alice = submit_movie_request(&eng, &alice, "SciFi Seed", Some(2021), 2001).await;
    let pending_bob = submit_movie_request(&eng, &bob, "Comedy Seed", Some(2021), 2002).await;

    seed_active_native_movie(&db, dir.path(), "cat-scifi", "SciFi Seed", Some(2021), 2001).await;
    seed_active_native_movie(
        &db,
        dir.path(),
        "cat-comedy",
        "Comedy Seed",
        Some(2021),
        2002,
    )
    .await;

    seed_horizon_title(
        &db,
        "hz-scifi-seed",
        "movie",
        "SciFi Seed",
        Some(2021),
        Some(2001),
        None,
        Some("Sci-Fi"),
        Some("cat-scifi"),
        "active",
    )
    .await;
    seed_horizon_title(
        &db,
        "hz-comedy-seed",
        "movie",
        "Comedy Seed",
        Some(2021),
        Some(2002),
        None,
        Some("Comedy"),
        Some("cat-comedy"),
        "active",
    )
    .await;
    seed_horizon_title(
        &db,
        "hz-scifi-rec",
        "movie",
        "SciFi Rec",
        Some(2024),
        Some(2003),
        None,
        Some("Sci-Fi"),
        None,
        "active",
    )
    .await;
    seed_horizon_title(
        &db,
        "hz-comedy-rec",
        "movie",
        "Comedy Rec",
        Some(2024),
        Some(2004),
        None,
        Some("Comedy"),
        None,
        "active",
    )
    .await;

    let req_alice = fulfill_movie_request(&db, &eng, &pending_alice.id, "cat-scifi").await;
    let req_bob = fulfill_movie_request(&db, &eng, &pending_bob.id, "cat-comedy").await;
    assert_eq!(req_alice.user_id.as_deref(), Some(alice.id.as_str()));
    assert_eq!(req_bob.user_id.as_deref(), Some(bob.id.as_str()));

    eng.requester_suggestions(&alice, Some(json!({ "op": "consent", "enabled": true })))
        .await
        .unwrap();
    eng.requester_suggestions(&bob, Some(json!({ "op": "consent", "enabled": true })))
        .await
        .unwrap();

    eng.requester_suggestions(
        &alice,
        Some(json!({ "op": "watched", "request_id": req_alice.id })),
    )
    .await
    .unwrap();

    // Bob has watched nothing yet -> empty, no leakage from Alice.
    let bob_before = eng.requester_suggestions(&bob, None).await.unwrap();
    assert_eq!(bob_before, json!({ "enabled": true, "results": [] }));

    eng.requester_suggestions(
        &bob,
        Some(json!({ "op": "watched", "request_id": req_bob.id })),
    )
    .await
    .unwrap();

    let alice_view = eng.requester_suggestions(&alice, None).await.unwrap();
    let bob_view = eng.requester_suggestions(&bob, None).await.unwrap();
    assert_eq!(alice_view["results"].as_array().unwrap().len(), 1);
    assert_eq!(alice_view["results"][0]["provider_id"], json!(2003));
    assert_eq!(bob_view["results"].as_array().unwrap().len(), 1);
    assert_eq!(bob_view["results"][0]["provider_id"], json!(2004));

    // Alice dismissing Comedy Rec (or SciFi Rec) does not affect Bob.
    eng.requester_suggestions(
        &alice,
        Some(json!({ "op": "dismiss", "kind": "movie", "provider_id": 2004 })),
    )
    .await
    .unwrap();
    let bob_after_alice_dismiss = eng.requester_suggestions(&bob, None).await.unwrap();
    assert_eq!(
        bob_after_alice_dismiss["results"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        bob_after_alice_dismiss["results"][0]["provider_id"],
        json!(2004)
    );
}

#[tokio::test]
async fn suggestions_filters_excluded_duplicates_dismissed_restricted_and_owned() {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    let user = create_user(&db, "filter_user", None, UserRole::Requester, None).await;

    let pending = submit_movie_request(&eng, &user, "Seed Action", Some(2020), 3001).await;
    seed_active_native_movie(&db, dir.path(), "cat-seed", "Seed Action", Some(2020), 3001).await;
    seed_horizon_title(
        &db,
        "hz-seed",
        "movie",
        "Seed Action",
        Some(2020),
        Some(3001),
        None,
        Some("Action"),
        Some("cat-seed"),
        "active",
    )
    .await;
    let req = fulfill_movie_request(&db, &eng, &pending.id, "cat-seed").await;
    assert_eq!(req.user_id.as_deref(), Some(user.id.as_str()));

    // Own library movie not linked via horizon_titles.catalog_item_id, but matching tmdb_id in catalog_items.
    seed_active_native_movie(
        &db,
        dir.path(),
        "cat-lib-only",
        "Already Owned",
        Some(2022),
        3002,
    )
    .await;
    seed_horizon_title(
        &db,
        "hz-lib-unlinked",
        "movie",
        "Already Owned",
        Some(2022),
        Some(3002),
        None,
        Some("Action"),
        None,
        "active",
    )
    .await;

    // Ignored / excluded curation_state.
    seed_horizon_title(
        &db,
        "hz-ignored",
        "movie",
        "Ignored Action",
        Some(2022),
        Some(3003),
        None,
        Some("Action"),
        None,
        "ignored",
    )
    .await;

    // Restricted kind.
    seed_horizon_title(
        &db,
        "hz-restricted",
        "adult",
        "Restricted Title",
        Some(2022),
        Some(3004),
        None,
        Some("Action"),
        None,
        "active",
    )
    .await;

    // Duplicate (movie, tmdb_id=3005).
    seed_horizon_title(
        &db,
        "hz-dup-1",
        "movie",
        "Valid Action",
        Some(2024),
        Some(3005),
        None,
        Some("Action"),
        None,
        "active",
    )
    .await;
    seed_horizon_title(
        &db,
        "hz-dup-2",
        "movie",
        "Valid Action Duplicate",
        Some(2024),
        Some(3005),
        None,
        Some("Action"),
        None,
        "active",
    )
    .await;

    // Valid title to be dismissed.
    seed_horizon_title(
        &db,
        "hz-dismiss-me",
        "movie",
        "Dismissible Action",
        Some(2024),
        Some(3006),
        None,
        Some("Action"),
        None,
        "active",
    )
    .await;

    eng.requester_suggestions(&user, Some(json!({ "op": "consent", "enabled": true })))
        .await
        .unwrap();
    let after_watch = eng
        .requester_suggestions(
            &user,
            Some(json!({ "op": "watched", "request_id": req.id })),
        )
        .await
        .unwrap();
    let provider_ids: Vec<u64> = after_watch["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["provider_id"].as_u64().unwrap())
        .collect();
    assert_eq!(provider_ids.len(), 2);
    assert!(provider_ids.contains(&3005));
    assert!(provider_ids.contains(&3006));

    // Invalid dismiss payloads rejected.
    assert_policy_or_parse_err(
        eng.requester_suggestions(
            &user,
            Some(json!({ "op": "dismiss", "kind": "movie", "provider_id": 0 })),
        )
        .await,
        "zero provider_id",
    );
    assert_policy_or_parse_err(
        eng.requester_suggestions(
            &user,
            Some(json!({ "op": "dismiss", "kind": "adult", "provider_id": 3006 })),
        )
        .await,
        "restricted kind",
    );

    // Dismiss 3006 and verify it disappears.
    let after_dismiss = eng
        .requester_suggestions(
            &user,
            Some(json!({ "op": "dismiss", "kind": "movie", "provider_id": 3006 })),
        )
        .await
        .unwrap();
    let remaining: Vec<u64> = after_dismiss["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["provider_id"].as_u64().unwrap())
        .collect();
    assert_eq!(remaining, vec![3005]);
    assert_eq!(
        table_count_for_user(&db, "requester_dismissed_titles", &user.id).await,
        1
    );
}

#[tokio::test]
async fn suggestions_disable_opt_out_erases_data_across_reopen_and_reenable() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("suggestions_opt_out.db");
    let db = Database::open(&db_path).unwrap();
    let auth = auth_for(&db);
    let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    let user = create_user(&db, "optout", None, UserRole::Requester, None).await;

    let pending = submit_movie_request(&eng, &user, "Opt Seed", Some(2020), 4001).await;
    seed_active_native_movie(&db, dir.path(), "cat-opt", "Opt Seed", Some(2020), 4001).await;
    seed_horizon_title(
        &db,
        "hz-opt-seed",
        "movie",
        "Opt Seed",
        Some(2020),
        Some(4001),
        None,
        Some("Thriller"),
        Some("cat-opt"),
        "active",
    )
    .await;
    seed_horizon_title(
        &db,
        "hz-opt-rec1",
        "movie",
        "Thriller Rec 1",
        Some(2023),
        Some(4002),
        None,
        Some("Thriller"),
        None,
        "active",
    )
    .await;
    seed_horizon_title(
        &db,
        "hz-opt-rec2",
        "movie",
        "Thriller Rec 2",
        Some(2023),
        Some(4003),
        None,
        Some("Thriller"),
        None,
        "active",
    )
    .await;
    let req = fulfill_movie_request(&db, &eng, &pending.id, "cat-opt").await;
    assert_eq!(req.user_id.as_deref(), Some(user.id.as_str()));

    eng.requester_suggestions(&user, Some(json!({ "op": "consent", "enabled": true })))
        .await
        .unwrap();
    eng.requester_suggestions(
        &user,
        Some(json!({ "op": "watched", "request_id": req.id })),
    )
    .await
    .unwrap();
    eng.requester_suggestions(
        &user,
        Some(json!({ "op": "dismiss", "kind": "movie", "provider_id": 4002 })),
    )
    .await
    .unwrap();

    assert_eq!(
        table_count_for_user(&db, "requester_suggestion_prefs", &user.id).await,
        1
    );
    assert_eq!(
        table_count_for_user(&db, "requester_watched_requests", &user.id).await,
        1
    );
    assert_eq!(
        table_count_for_user(&db, "requester_dismissed_titles", &user.id).await,
        1
    );

    // Revoke request permissions while keeping account enabled: opt-out must still erase all private data.
    let revoked_user = auth
        .update_user(
            &user.id,
            UpdateUserInput {
                role: Some(UserRole::Viewer),
                permissions: Some(PermissionFlags::NONE),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let disabled = eng
        .requester_suggestions(
            &revoked_user,
            Some(json!({ "op": "consent", "enabled": false })),
        )
        .await
        .unwrap();
    assert_eq!(disabled, json!({ "enabled": false, "results": [] }));
    assert_eq!(
        table_count_for_user(&db, "requester_suggestion_prefs", &user.id).await,
        0
    );
    assert_eq!(
        table_count_for_user(&db, "requester_watched_requests", &user.id).await,
        0
    );
    assert_eq!(
        table_count_for_user(&db, "requester_dismissed_titles", &user.id).await,
        0
    );

    // Reopen DB and restore requester permission, then re-enable consent: no prior signal may leak.
    drop(eng);
    drop(auth);
    drop(db);

    let db = Database::open(&db_path).unwrap();
    let auth = auth_for(&db);
    let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    let restored_user = auth
        .update_user(
            &user.id,
            UpdateUserInput {
                role: Some(UserRole::Requester),
                permissions: Some(PermissionFlags::REQUEST),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(
        eng.requester_suggestions(&restored_user, None)
            .await
            .unwrap(),
        json!({ "enabled": false, "results": [] })
    );
    let reenabled = eng
        .requester_suggestions(
            &restored_user,
            Some(json!({ "op": "consent", "enabled": true })),
        )
        .await
        .unwrap();
    assert_eq!(reenabled, json!({ "enabled": true, "results": [] }));
}

#[tokio::test]
async fn suggestions_stale_account_revision_and_invalid_actions_denied() {
    let db = Database::open_in_memory().unwrap();
    let auth = auth_for(&db);
    let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    let stale_user = create_user(&db, "stale", None, UserRole::Requester, None).await;

    // Bump account revision via update_user so `stale_user` has an outdated `updated_at`.
    let fresh_user = auth
        .update_user(
            &stale_user.id,
            UpdateUserInput {
                display_name: Some(Some("New Display".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_ne!(stale_user.updated_at, fresh_user.updated_at);

    assert_policy_or_parse_err(
        eng.requester_suggestions(&stale_user, None).await,
        "stale GET",
    );
    assert_policy_or_parse_err(
        eng.requester_suggestions(
            &stale_user,
            Some(json!({ "op": "consent", "enabled": true })),
        )
        .await,
        "stale PUT consent",
    );

    // Malformed / non-strict JSON actions are denied on the fresh user.
    for bad_action in [
        json!("not-an-object"),
        json!({}),
        json!({ "op": "unknown" }),
        json!({ "op": "consent", "enabled": "yes" }),
        json!({ "op": "consent", "enabled": true, "extra": 1 }),
        json!({ "op": "dismiss", "kind": "movie", "provider_id": -5 }),
    ] {
        assert_policy_or_parse_err(
            eng.requester_suggestions(&fresh_user, Some(bad_action.clone()))
                .await,
            &format!("bad action {bad_action}"),
        );
    }

    // Disabled account is denied even for consent disable.
    let disabled_user = auth
        .update_user(
            &fresh_user.id,
            UpdateUserInput {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_policy_or_parse_err(
        eng.requester_suggestions(
            &disabled_user,
            Some(json!({ "op": "consent", "enabled": false })),
        )
        .await,
        "disabled user opt-out",
    );
}

#[tokio::test]
async fn suggestions_request_before_availability_fulfills_and_blocks_duplicate_after_library_import(
) {
    let dir = tempdir().unwrap();
    let db = Database::open_in_memory().unwrap();
    let eng = RequestsEngine::new(Default::default(), db.clone(), EventBus::default());
    let requester = create_user(&db, "req_owner", None, UserRole::Requester, None).await;
    let other = create_user(&db, "other_user", None, UserRole::Requester, None).await;

    let pending = submit_movie_request(&eng, &requester, "Lifecycle Movie", Some(2022), 5001).await;
    assert_eq!(pending.user_id.as_deref(), Some(requester.id.as_str()));

    seed_active_native_movie(
        &db,
        dir.path(),
        "cat-lifecycle",
        "Lifecycle Movie",
        Some(2022),
        5001,
    )
    .await;
    seed_horizon_title(
        &db,
        "hz-lifecycle-seed",
        "movie",
        "Lifecycle Movie",
        Some(2022),
        Some(5001),
        None,
        Some("Sci-Fi"),
        Some("cat-lifecycle"),
        "active",
    )
    .await;
    seed_horizon_title(
        &db,
        "hz-lifecycle-rec",
        "movie",
        "Lifecycle Rec",
        Some(2024),
        Some(5002),
        None,
        Some("Sci-Fi"),
        None,
        "active",
    )
    .await;

    let fulfilled = fulfill_movie_request(&db, &eng, &pending.id, "cat-lifecycle").await;
    assert_eq!(fulfilled.user_id.as_deref(), Some(requester.id.as_str()));
    assert_eq!(fulfilled.status, "available");

    // Once the title is available in the library, a new request is rejected by policy.
    let dup_res = eng
        .submit_user_request(
            &other,
            SubmitRichRequestInput {
                kind: MediaKind::Movie,
                title: "Lifecycle Movie".into(),
                year: Some(2022),
                tmdb_id: Some(5001),
                tvdb_id: None,
                external_id: None,
                season_numbers: None,
                quality_profile: None,
                root_path: None,
                is_4k: false,
                note: None,
                poster_url: None,
            },
        )
        .await;
    assert!(
        matches!(dup_res, Err(MonarrError::Policy(_))),
        "expected policy error for already-available library title, got {dup_res:?}"
    );

    eng.requester_suggestions(
        &requester,
        Some(json!({ "op": "consent", "enabled": true })),
    )
    .await
    .unwrap();
    let watched = eng
        .requester_suggestions(
            &requester,
            Some(json!({ "op": "watched", "request_id": fulfilled.id })),
        )
        .await
        .unwrap();
    assert_eq!(watched["results"].as_array().unwrap().len(), 1);
    assert_eq!(watched["results"][0]["provider_id"], json!(5002));
}
