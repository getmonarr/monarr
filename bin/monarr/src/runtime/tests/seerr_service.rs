//! Request identity and quota boundaries for native and compatibility service callers.
use super::*;
use monarr_arr::ops::seerr::{
    auth::{CreateUserInput, UserRole},
    SubmitRichRequestInput,
};
use monarr_core::{config::RequestsModuleConfig, MediaRequestRecord};

fn compat_movie(tmdb_id: u64, title: &str, is_4k: bool) -> SubmitRichRequestInput {
    SubmitRichRequestInput {
        kind: MediaKind::Movie,
        title: title.to_string(),
        year: Some(2024),
        tmdb_id: Some(tmdb_id),
        tvdb_id: None,
        external_id: Some(format!("tmdb:{tmdb_id}")),
        season_numbers: None,
        quality_profile: None,
        root_path: None,
        is_4k,
        note: None,
        poster_url: None,
    }
}

#[tokio::test]
async fn seerr_compat_shared_key_never_spends_admin_identity_or_approval() -> Result<()> {
    let tmp = TempDirGuard::new("monarr-seerr-compat-principal");
    let rt = build_test_runtime(&tmp.0).await;

    // An enabled admin whose own rights would auto-approve both requests below.
    let admin = rt
        .auth_service
        .create_user(CreateUserInput {
            username: "owner".into(),
            email: None,
            display_name: None,
            password: None,
            role: UserRole::Admin,
            permissions: None,
            movie_quota_limit: None,
            movie_quota_days: None,
            tv_quota_limit: None,
            tv_quota_days: None,
            auto_approve_movies: true,
            auto_approve_tv: true,
            auto_approve_4k: true,
            allow_4k_requests: true,
            enabled: true,
        })
        .await?;

    let assert_held = |rec: &MediaRequestRecord| {
        assert_eq!(rec.status, "pending", "global policy must hold the request");
        assert_eq!(rec.media_status, "pending");
        assert_eq!(
            rec.requested_by,
            super::super::control_media::SEERR_COMPAT_PRINCIPAL
        );
        assert_eq!(rec.user_id, None, "shared key must not bind a user account");
        assert_eq!(rec.approved_by, None, "no approval may be recorded");
    };

    // Auto-approval disabled globally keeps a shared-key request pending.
    rt.seerr.update_config(RequestsModuleConfig::default());
    let held = rt
        .seerr_compat_submit(compat_movie(9101, "Compat Hold", false))
        .await?;
    assert_held(&held);

    // Movie auto-approval without 4K auto-approval does not borrow the admin's 4K right.
    rt.seerr.update_config(RequestsModuleConfig {
        auto_approve_movies: true,
        auto_approve_4k: false,
        ..RequestsModuleConfig::default()
    });
    let held_4k = rt
        .seerr_compat_submit(compat_movie(9102, "Compat Hold 4K", true))
        .await?;
    assert!(held_4k.is_4k);
    assert_held(&held_4k);

    // The returned records are the persisted ones.
    for rec in [&held, &held_4k] {
        let stored = rt
            .seerr
            .get_request(&rec.id)
            .await?
            .expect("compat request persisted");
        assert_held(&stored);
        assert_eq!(stored.tmdb_id, rec.tmdb_id);
    }

    // Nothing was attributed to, or counted against, the admin.
    let all = rt.seerr.list_requests().await?;
    assert_eq!(all.len(), 2);
    assert!(all.iter().all(|r| {
        r.user_id.as_deref() != Some(admin.id.as_str()) && r.requested_by != admin.username
    }));
    Ok(())
}

#[tokio::test]
async fn native_admin_request_bypasses_only_the_quota_after_lan_limit() -> Result<()> {
    let tmp = TempDirGuard::new("monarr-service-admin-quota");
    let rt = build_test_runtime(&tmp.0).await;
    rt.toggle_module(ModuleId::Requests, true).await?;
    rt.seerr.update_config(RequestsModuleConfig {
        default_weekly_quota: 1,
        ..Default::default()
    });
    let label = "service:lan_bypass";
    rt.submit_request(json!({
        "kind": "movie", "title": "First", "tmdb_id": 9301, "requested_by": label
    }))
    .await?;
    let request = json!({
        "kind": "movie", "title": "Second", "tmdb_id": 9302, "requested_by": label,
        "is_admin": true, "role": "admin", "idempotency_key": "second"
    });
    // A generic caller cannot opt into the exemption by choosing the same label or role.
    assert!(matches!(
        rt.submit_request(request.clone()).await,
        Err(MonarrError::Policy(message)) if message.contains("weekly request quota")
    ));
    let accepted = rt.submit_admin_request(request.clone()).await?;
    assert_eq!(accepted["requested_by"], label);
    assert_eq!(accepted["status"], "pending");
    assert!(accepted["user_id"].is_null());
    let replay = rt.submit_admin_request(request.clone()).await?;
    assert_eq!(accepted["id"], replay["id"]);
    let mut duplicate = request;
    duplicate["idempotency_key"] = json!("second-again");
    assert!(matches!(
        rt.submit_admin_request(duplicate).await,
        Err(MonarrError::Policy(message)) if message.contains("duplicate active request")
    ));
    assert_eq!(rt.seerr.list_requests().await?.len(), 2);
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    Ok(())
}

#[tokio::test]
async fn native_service_replays_a_persisted_key_without_a_second_request() -> Result<()> {
    let tmp = TempDirGuard::new("monarr-keyed-service");
    let rt = build_test_runtime(&tmp.0).await;
    rt.toggle_module(ModuleId::Requests, true).await?;
    rt.seerr.update_config(RequestsModuleConfig::default());
    let mut payload = json!({
        "kind": "movie", "title": "Example", "tmdb_id": 9201,
        "requested_by": "service:api_token", "idempotency_key": "operation-1"
    });
    let first = rt.cp_submit_request(payload.clone()).await?;
    let replay = rt.cp_submit_request(payload.clone()).await?;
    assert!(first["id"].as_str().is_some_and(|id| !id.is_empty()));
    assert_eq!(first["id"], replay["id"]);
    payload["tmdb_id"] = json!(9202);
    assert!(rt.cp_submit_request(payload).await.is_err());
    assert_eq!(rt.seerr.list_requests().await?.len(), 1);
    rt.shutdown(std::time::Duration::from_secs(5)).await;
    Ok(())
}
