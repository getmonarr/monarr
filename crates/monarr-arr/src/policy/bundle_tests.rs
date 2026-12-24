use super::super::recyclarr::PolicySyncEngine;
use super::*;
use monarr_core::EventBus;
use monarr_scoring::{
    list_canonical_quality_profiles, resolve_quality_profile_identifier,
    upsert_canonical_custom_format, upsert_canonical_quality_profile, CanonicalCustomFormatRow,
    CustomFormat,
};
use serde_json::json;

fn engine(db: &Database) -> PolicySyncEngine {
    PolicySyncEngine::new(Default::default(), db.clone(), EventBus::default())
}

async fn seed(db: &Database, kind: MediaKind, score: i32) -> Result<()> {
    let row = CanonicalCustomFormatRow {
        id: format!("cf:{}", kind.as_str()),
        name: "Source preference".into(),
        kind,
        include_when_renaming: false,
        specifications: CustomFormat::parse_specifications_canonical_or_arr(
            &json!([{"name":"Source","implementation":"ReleaseTitleSpecification",
            "fields":{"value":"preferred"}}]),
            kind,
        )
        .unwrap(),
        trash_id: Some("source-id".into()),
        default_score: Some(score),
        managed_by: "user".into(),
        trash_scores: BTreeMap::new(),
        updated_at: chrono::Utc::now(),
    };
    upsert_canonical_custom_format(db, &row).await
}

fn configarr_input() -> Value {
    json!({"source":"configarr","instance":"shows","application":"sonarr","revision":"v1",
        "document":r#"sonarr:
  shows:
    api_key: synthetic-private-key
    base_url: http://private.invalid
    include:
      - template: shows-quality
    custom_formats:
      - trash_ids: [source-id]
        assign_scores_to:
          - name: Series
"#,
        "templates":{"shows-quality":r#"quality_profiles:
  - name: Series
    reset_unmatched_scores: {enabled: true}
    upgrade: {allowed: true, until_quality: WEB, until_score: 700}
    qualities:
      - name: WEB
        qualities: [WEBDL-1080p, WEBRip-1080p]
      - name: HDTV-1080p
  - name: Secondary
    qualities: [{name: WEBDL-720p}]
"#}})
}

fn pcd_input() -> Value {
    json!({"source":"profilarr","instance":"movies","application":"radarr","revision":"db-11",
    "document":{"id":11,"name":"Films","upgradesAllowed":true,"minimumCustomFormatScore":-10,
      "upgradeUntilScore":200,"upgradeScoreIncrement":0,
      "qualities":[{"type":"group","referenceId":1,"name":"WEB","position":1,"enabled":true,
        "upgradeUntil":true,"members":[{"id":1,"name":"WEBRip-1080p"},{"id":2,"name":"WEBDL-1080p"}]},
        {"type":"quality","referenceId":4,"name":"HDTV-1080p","position":2,"enabled":true,"upgradeUntil":false}],
      "language":{"id":1,"type":"simple","name":"English"},
      "customFormats":[{"formatId":1,"formatName":"Source preference","score":125}]}})
}

#[tokio::test]
async fn configarr_policy_local_templates_atomic_preview_preserves_manual_edits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("profiles.db");
    let db = Database::open(&path)?;
    seed(&db, MediaKind::Tv, 75).await?;
    let service = engine(&db);
    let mut input = configarr_input();
    let preview = service.import_policy_profiles(input.clone(), true).await?;
    assert_eq!(preview["ready"], true, "{preview}");
    assert_eq!(preview["profiles"].as_array().unwrap().len(), 2);
    assert_eq!(
        preview["profiles"][0]["after"]["format_scores"]["cf:tv"],
        75
    );
    assert_eq!(preview["profiles"][1]["after"]["format_scores"]["cf:tv"], 0);
    assert!(!preview.to_string().contains("private"));
    assert!(list_canonical_quality_profiles(&db, None).await?.is_empty());
    assert!(service
        .import_policy_profiles(input.clone(), false)
        .await
        .is_err());
    input["plan_id"] = preview["plan_id"].clone();
    let applied = service.import_policy_profiles(input.clone(), false).await?;
    assert_eq!(applied["applied"], 2);
    assert_eq!(applied["profiles"], preview["profiles"]);
    assert!(service
        .import_policy_profiles(input.clone(), false)
        .await
        .is_err());
    drop(service);
    drop(db);
    let db = Database::open(&path)?;
    let service = engine(&db);
    let replay = service.import_policy_profiles(input.clone(), true).await?;
    assert_eq!(replay["profiles"][0]["status"], "unchanged");
    input["plan_id"] = replay["plan_id"].clone();
    assert_eq!(
        service.import_policy_profiles(input.clone(), false).await?["applied"],
        0
    );
    let mut series = list_canonical_quality_profiles(&db, None)
        .await?
        .into_iter()
        .find(|p| p.name == "Series")
        .unwrap();
    assert_eq!(
        series.profile.items[1].items,
        [ArrQuality::Webrip1080p, ArrQuality::Webdl1080p]
    );
    assert_eq!(series.profile.cutoff_id, series.profile.items[1].id);
    assert!(series
        .profile
        .compare_quality(ArrQuality::Webdl1080p, ArrQuality::Hdtv1080p)
        .is_gt());
    series.profile.min_format_score = 22;
    upsert_canonical_quality_profile(&db, &series).await?;
    let dirty = service.import_policy_profiles(input.clone(), true).await?;
    assert_eq!(dirty["profiles"][0]["status"], "blocked");
    assert_eq!(dirty["profiles"][0]["before"]["min_format_score"], 22);
    input["plan_id"] = dirty["plan_id"].clone();
    assert!(service.import_policy_profiles(input, false).await.is_err());
    Ok(())
}

#[tokio::test]
async fn profilarr_policy_resolves_scoped_formats_and_refuses_stale_revision() -> Result<()> {
    let db = Database::open_in_memory()?;
    let service = engine(&db);
    let mut req = pcd_input();
    seed(&db, MediaKind::Tv, 100).await?;
    let missing = service.import_policy_profiles(req.clone(), true).await?;
    assert_eq!(missing["ready"], false);
    assert!(missing["profiles"][0]["problems"][0]
        .as_str()
        .unwrap()
        .contains("missing format"));
    req["plan_id"] = missing["plan_id"].clone();
    assert!(service
        .import_policy_profiles(req.clone(), false)
        .await
        .is_err());
    seed(&db, MediaKind::Movie, 5).await?;
    let plan = service.import_policy_profiles(req.clone(), true).await?;
    assert_eq!(plan["ready"], true, "{plan}");
    req["plan_id"] = plan["plan_id"].clone();
    req["revision"] = json!("db-12");
    assert!(service
        .import_policy_profiles(req.clone(), false)
        .await
        .is_err());
    req["revision"] = json!("db-11");
    seed(&db, MediaKind::Movie, 15).await?;
    assert!(service
        .import_policy_profiles(req.clone(), false)
        .await
        .is_err());
    assert!(list_canonical_quality_profiles(&db, None).await?.is_empty());
    req["plan_id"] = service.import_policy_profiles(req.clone(), true).await?["plan_id"].clone();
    service.import_policy_profiles(req.clone(), false).await?;
    let profiles = list_canonical_quality_profiles(&db, None).await?;
    let p = &profiles[0].profile;
    assert_eq!(p.cutoff_id, 1001);
    assert_eq!(p.language, Some(Language::English));
    assert_eq!(p.format_scores["cf:movie"], 125);
    assert_eq!(p.min_upgrade_format_score, 1);
    req["document"]["customFormats"][0]["score"] = json!(-25);
    req["revision"] = json!("db-12");
    let update = service.import_policy_profiles(req.clone(), true).await?;
    assert_eq!(
        update["profiles"][0]["before"]["format_scores"]["cf:movie"],
        125
    );
    assert_eq!(
        update["profiles"][0]["after"]["format_scores"]["cf:movie"],
        -25
    );
    req["plan_id"] = update["plan_id"].clone();
    assert_eq!(
        service.import_policy_profiles(req.clone(), false).await?["applied"],
        1
    );
    req["instance"] = json!("another");
    assert_eq!(
        service.import_policy_profiles(req, true).await?["ready"],
        false
    );
    Ok(())
}

#[tokio::test]
async fn configarr_policy_blocks_partial_apply_and_unsupported_references() -> Result<()> {
    let db = Database::open_in_memory()?;
    let service = engine(&db);
    let mut req = configarr_input();
    let preview = service.import_policy_profiles(req.clone(), true).await?;
    assert_eq!(preview["profiles"][0]["status"], "blocked");
    assert_eq!(preview["profiles"][1]["status"], "create");
    req["plan_id"] = preview["plan_id"].clone();
    assert!(service
        .import_policy_profiles(req.clone(), false)
        .await
        .is_err());
    assert!(list_canonical_quality_profiles(&db, None).await?.is_empty());
    for bad in [
        "include: [{template: https://private.invalid/input}]",
        "include: [{template: ../secrets}]",
        "api_key: private\nexecute: true",
        "quality_profiles: [{name: x, qualities: [{name: mystery}]}]",
        "quality_profiles: [{name: x, qualities: [{name: WEBDL-1080p}, {name: WEBDL-1080p}]}]",
    ] {
        req["document"] = json!(bad);
        req["templates"] = json!({});
        let err = service
            .import_policy_profiles(req.clone(), true)
            .await
            .unwrap_err();
        assert!(!err.to_string().contains("private"));
    }
    let mut pcd = pcd_input();
    pcd["document"] = json!("DROP TABLE quality_profiles");
    assert!(service.import_policy_profiles(pcd, true).await.is_err());
    Ok(())
}

#[tokio::test]
async fn configarr_policy_refuses_alias_disclosure_score_overflow_and_implicit_rebinding(
) -> Result<()> {
    let db = Database::open_in_memory()?;
    let service = engine(&db);
    let mut input = configarr_input();
    let yaml="api_key: &hidden synthetic-private-key\nquality_profiles: [{name: *hidden, qualities: [{name: HDTV-1080p}]}]";
    input["document"] = json!(yaml);
    input["templates"] = json!({});
    let e = service
        .import_policy_profiles(input.clone(), true)
        .await
        .unwrap_err();
    assert!(!e.to_string().contains("synthetic-private-key"));
    let raw = format!("sonarr:\n  shows:\n    {}", yaml.replace('\n', "\n    "));
    assert!(service.import_recyclarr_yaml(&raw, true).await.is_err());
    seed(&db, MediaKind::Tv, i32::MAX).await?;
    let unsafe_input = service
        .import_policy_profiles(configarr_input(), true)
        .await?;
    assert_eq!(unsafe_input["ready"], false);
    let now = chrono::Utc::now();
    let mut item = monarr_core::CatalogItem {
        id: "tv:1".into(),
        kind: MediaKind::Tv,
        title: "Show".into(),
        year: None,
        external_id: None,
        monitored: true,
        quality_profile: "Alpha".into(),
        root_path: "/library/test".into(),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    };
    db.upsert_catalog_item(&item).await?;
    input["document"] = json!("quality_profiles: [{name: Alpha, qualities: [{name: HDTV-1080p}]}]");
    let blocked = service.import_policy_profiles(input.clone(), true).await?;
    assert_eq!(blocked["would_reassign_profile"], true);
    assert_eq!(blocked["ready"], false);
    let mut zulu = input.clone();
    zulu["document"] = json!("quality_profiles: [{name: Zulu, qualities: [{name: HDTV-1080p}]}]");
    zulu["plan_id"] = service.import_policy_profiles(zulu.clone(), true).await?["plan_id"].clone();
    service.import_policy_profiles(zulu, false).await?;
    item.quality_profile = "100".into();
    db.upsert_catalog_item(&item).await?;
    // The show names its profile by number. A profile that sorts first must not take that number.
    let preview = service.import_policy_profiles(input.clone(), true).await?;
    assert_eq!(preview["would_reassign_profile"], false);
    input["plan_id"] = preview["plan_id"].clone();
    assert_eq!(
        service.import_policy_profiles(input, false).await?["applied"],
        1
    );
    let bound = resolve_quality_profile_identifier(&db, MediaKind::Tv, "100").await?;
    assert_eq!(bound.unwrap().name, "Zulu");
    Ok(())
}

#[tokio::test]
async fn configarr_policy_unlisted_formats_and_omitted_upgrade_increment_stay_stable() -> Result<()>
{
    let db = Database::open_in_memory()?;
    let service = engine(&db);
    let mut req = configarr_input();
    let template = req["templates"]["shows-quality"]
        .as_str()
        .unwrap()
        .to_owned();
    req["templates"]["shows-quality"] =
        json!(template.replace("until_score: 700", "until_score: 700, min_format_score: 50"));
    seed(&db, MediaKind::Tv, 5).await?;
    let mut cf = monarr_scoring::list_canonical_custom_formats(&db, None)
        .await?
        .remove(0);
    cf.trash_scores.insert("default".into(), 33);
    upsert_canonical_custom_format(&db, &cf).await?;
    let preview = service.import_policy_profiles(req.clone(), true).await?;
    assert_eq!(
        preview["profiles"][0]["after"]["format_scores"]["cf:tv"],
        33
    );
    req["plan_id"] = preview["plan_id"].clone();
    service.import_policy_profiles(req, false).await?;
    let again = service
        .import_policy_profiles(configarr_input(), true)
        .await?;
    assert_eq!(
        again["profiles"][0]["after"]["min_upgrade_format_score"],
        50
    );
    let profiles = list_canonical_quality_profiles(&db, None).await?;
    cf.id = "new".into();
    cf.default_score = Some(-500);
    let p = &profiles
        .iter()
        .find(|r| r.name == "Series")
        .unwrap()
        .profile;
    assert_eq!(
        p.score_for_custom_format(&cf.to_custom_format(), Some("source-id")),
        0
    );
    Ok(())
}

#[tokio::test]
async fn dictionarry_non_video_bundles_report_unrepresentable_pin_revisions_and_protect_user_cfs(
) -> Result<()> {
    let db = Database::open_in_memory()?;
    let service = engine(&db);

    let bad_music = json!({
        "source": "dictionarry",
        "instance": "music-lib",
        "application": "music",
        "revision": "dict-1",
        "document": {
            "profiles": [{
                "name": "Lossless",
                "qualities": [{"name": "mystery"}]
            }]
        }
    });
    assert!(service
        .import_policy_profiles(bad_music, true)
        .await
        .is_err());

    let req = json!({
        "source": "dictionarry",
        "instance": "music-lib",
        "application": "music",
        "revision": "dict-v1",
        "target_tags": ["lossless-only"],
        "document": {
            "media_management": {"chmod": "0755"},
            "profiles": [{
                "name": "Lossless FLAC",
                "tags": ["slow-seed"],
                "upgrade": {"allowed": true, "until_quality": "FLAC-24", "until_score": 500},
                "qualities": [
                    {"name": "FLAC-24"},
                    {"name": "FLAC"},
                    {"name": "MP3-320", "enabled": false}
                ]
            }],
            "custom_format_definitions": [{
                "name": "WEB FLAC Boost",
                "trash_id": "web-flac-boost",
                "default_score": 250,
                "specifications": [{
                    "name": "WEB",
                    "implementation": "ReleaseTitleSpecification",
                    "fields": {"value": "WEB"}
                }]
            }],
            "custom_formats": [{
                "trash_ids": ["web-flac-boost"],
                "assign_scores_to": [{"name": "Lossless FLAC", "score": 250}]
            }],
            "delay_profiles": [{
                "name": "Music Slow Seed",
                "preferred_protocol": "torrent",
                "torrent_delay_mins": 120,
                "bypass_if_lowest_quality": true,
                "tags": ["slow-seed"]
            }],
            "release_profiles": [{
                "name": "Clean Audio",
                "required": ["FLAC"],
                "ignored": ["Live"],
                "preferred": [{"term": "WEB", "score": 50}],
                "tags": ["lossless-only"]
            }]
        }
    });

    let preview = service.import_policy_profiles(req.clone(), true).await?;
    assert_eq!(preview["ready"], true, "{preview}");
    assert_eq!(preview["kind"], "music");
    assert_eq!(preview["applied"], 0);
    assert!(!preview["content_digest"].as_str().unwrap().is_empty());
    assert!(!preview["local_preview_revision"]
        .as_str()
        .unwrap()
        .is_empty());
    let unrep = preview["unrepresentable_fields"].as_array().unwrap();
    assert!(unrep.iter().any(|u| u["path"] == "media_management"));
    assert!(unrep
        .iter()
        .any(|u| u["path"] == "delay_profiles[0].bypass_if_lowest_quality"));
    assert!(unrep
        .iter()
        .any(|u| u["path"] == "release_profiles[0].preferred"));

    // Preview must only pin upstream without mutating active tables.
    assert!(list_canonical_quality_profiles(&db, Some(MediaKind::Music))
        .await?
        .is_empty());
    assert!(db
        .get_policy_sync_pin("bundle:dictionarry:music:music-lib")
        .await?
        .is_some());

    let mut apply_req = req.clone();
    apply_req["plan_id"] = preview["plan_id"].clone();
    apply_req["expected_preview_revision"] = preview["local_preview_revision"].clone();
    let applied = service.import_policy_profiles(apply_req, false).await?;
    assert_eq!(applied["applied"], 1);
    assert_eq!(
        db.list_delay_profiles(Some(MediaKind::Music)).await?.len(),
        1
    );
    assert_eq!(
        db.list_release_profiles(Some(MediaKind::Music))
            .await?
            .len(),
        1
    );
    assert!(!db
        .list_policy_revision_history("bundle:dictionarry:music:music-lib", 10)
        .await?
        .is_empty());

    // User-owned custom format collision blocks subsequent bundle import instead of overwriting.
    upsert_canonical_custom_format(
        &db,
        &CanonicalCustomFormatRow {
            id: "cf:user:web-flac-boost".into(),
            name: "WEB FLAC Boost".into(),
            kind: MediaKind::Music,
            include_when_renaming: false,
            specifications: Vec::new(),
            trash_id: None,
            default_score: Some(999),
            managed_by: "user".into(),
            trash_scores: BTreeMap::new(),
            updated_at: chrono::Utc::now(),
        },
    )
    .await?;
    let mut blocked_req = req;
    blocked_req["revision"] = json!("dict-v2");
    let blocked = service.import_policy_profiles(blocked_req, true).await?;
    assert_eq!(blocked["ready"], false, "{blocked}");
    Ok(())
}

#[tokio::test]
async fn w08_codex_bundle_import_displaced_previews_and_kv_invalidation_across_restart(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("bundle_codex.db");
    let db = monarr_db::Database::open(&db_path)?;
    let service = engine(&db);

    let doc = r#"
quality_profiles:
  - name: Configarr 4K
    qualities:
      - name: WEBDL-2160p
        enabled: true
      - name: Bluray-1080p
        enabled: true
    upgrade:
      allowed: true
      until_quality: WEBDL-2160p
      until_score: 500
custom_format_definitions:
  - name: UHD Bluray
    trash_id: uhd-bluray-codex
    include_when_renaming: false
    specifications:
      - name: Source
        implementation: SourceSpecification
        fields:
          value: Bluray
custom_formats:
  - trash_ids:
      - uhd-bluray-codex
    assign_scores_to:
      - name: Configarr 4K
        score: 250
"#;
    let req = json!({
        "source": "configarr",
        "application": "radarr",
        "instance": "movies",
        "revision": "cfgarr-v1",
        "document": doc,
    });

    let t1 = service.import_policy_profiles(req.clone(), true).await?;
    assert_eq!(t1["ready"], true, "{t1}");
    assert_eq!(t1["dry_run"], true);
    assert_eq!(t1["applied"], 0);
    let t1_rev = t1["review_id"].as_str().unwrap().to_string();
    let t1_prev = t1["local_preview_revision"].as_str().unwrap().to_string();
    let t1_dig = t1["content_digest"].as_str().unwrap().to_string();
    let t1_plan = t1["plan_id"].as_str().unwrap().to_string();
    assert!(monarr_scoring::is_hex64(&t1_rev));
    assert!(monarr_scoring::is_hex64(&t1_prev));
    assert!(monarr_scoring::is_hex64(&t1_dig));

    let t2 = service.import_policy_profiles(req.clone(), true).await?;
    assert_ne!(t1["review_id"], t2["review_id"]);
    let pin_t2 = db
        .get_policy_sync_pin("bundle:configarr:movie:movies")
        .await?
        .expect("unapplied bundle pin persisted");
    assert_eq!(pin_t2["snapshot_json"]["review_id"], t2["review_id"]);
    assert!(pin_t2["applied_revision"].is_null());

    // Displaced T1 must fail closed without mutating canonical policy tables.
    let mut apply_t1 = req.clone();
    apply_t1["plan_id"] = json!(t1_plan);
    apply_t1["expected_review_id"] = json!(t1_rev);
    apply_t1["expected_preview_revision"] = json!(t1_prev);
    apply_t1["expected_content_digest"] = json!(t1_dig);
    assert!(service
        .import_policy_profiles(apply_t1, false)
        .await
        .is_err());
    assert!(
        monarr_scoring::list_canonical_quality_profiles(&db, Some(MediaKind::Movie))
            .await?
            .is_empty()
    );

    // Intervening kv_settings policy_profile:* mutation invalidates T2.
    db.set_kv("policy_profile:movie:custom", &json!({ "override": 1 }))
        .await?;
    let mut apply_t2 = req.clone();
    apply_t2["plan_id"] = t2["plan_id"].clone();
    apply_t2["expected_review_id"] = t2["review_id"].clone();
    apply_t2["expected_preview_revision"] = t2["local_preview_revision"].clone();
    apply_t2["expected_content_digest"] = t2["content_digest"].clone();
    assert!(service
        .import_policy_profiles(apply_t2, false)
        .await
        .is_err());
    assert!(
        monarr_scoring::list_canonical_quality_profiles(&db, Some(MediaKind::Movie))
            .await?
            .is_empty()
    );

    // Re-preview after local kv edit and apply cleanly.
    let t3 = service.import_policy_profiles(req.clone(), true).await?;
    let mut apply_t3 = req.clone();
    apply_t3["plan_id"] = t3["plan_id"].clone();
    apply_t3["expected_review_id"] = t3["review_id"].clone();
    apply_t3["expected_preview_revision"] = t3["local_preview_revision"].clone();
    apply_t3["expected_content_digest"] = t3["content_digest"].clone();
    let applied = service
        .import_policy_profiles(apply_t3.clone(), false)
        .await?;
    assert_eq!(applied["applied"], 1, "{applied}");
    assert_eq!(applied["review_id"], t3["review_id"]);

    // Reusing already-applied T3 tokens must fail closed.
    assert!(service
        .import_policy_profiles(apply_t3, false)
        .await
        .is_err());

    drop(service);
    drop(db);

    let reopened = monarr_db::Database::open(&db_path)?;
    let reopened_qps =
        monarr_scoring::list_canonical_quality_profiles(&reopened, Some(MediaKind::Movie)).await?;
    assert_eq!(reopened_qps.len(), 1);
    assert_eq!(reopened_qps[0].profile.name, "Configarr 4K");
    assert_eq!(
        reopened_qps[0]
            .profile
            .format_scores
            .get("bundle:configarr:movie:uhd-bluray-codex"),
        Some(&250)
    );
    let reopened_cfs =
        monarr_scoring::list_canonical_custom_formats(&reopened, Some(MediaKind::Movie)).await?;
    assert!(reopened_cfs.iter().any(|c| c.name == "UHD Bluray"));
    assert_eq!(
        reopened.get_kv("policy_profile:movie:custom").await?,
        Some(json!({ "override": 1 }))
    );
    let pin_after = reopened
        .get_policy_sync_pin("bundle:configarr:movie:movies")
        .await?
        .expect("applied pin survives reopen");
    assert_eq!(pin_after["applied_revision"], "cfgarr-v1");
    assert_eq!(
        pin_after["local_preview_revision"],
        t3["local_preview_revision"]
    );
    assert_eq!(pin_after["applied_digest"], t3["content_digest"]);
    assert_eq!(pin_after["snapshot_json"]["review_id"], t3["review_id"]);
    assert!(!reopened
        .list_policy_revision_history("bundle:configarr:movie:movies", 10)
        .await?
        .is_empty());

    // Subsequent re-preview must reset applied_revision back to NULL while preserving active DB policy.
    let svc2 = engine(&reopened);
    let t4 = svc2.import_policy_profiles(req, true).await?;
    assert_ne!(t4["review_id"], t3["review_id"]);
    let pin_repreview = reopened
        .get_policy_sync_pin("bundle:configarr:movie:movies")
        .await?
        .unwrap();
    assert!(pin_repreview["applied_revision"].is_null());
    assert_eq!(pin_repreview["snapshot_json"]["review_id"], t4["review_id"]);
    Ok(())
}
