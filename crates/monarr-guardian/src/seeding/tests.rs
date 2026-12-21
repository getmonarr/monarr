use super::*;
use monarr_core::TransferFile;

fn rule(host: &str) -> SeedRule {
    SeedRule {
        tracker_domain: host.into(),
        min_seed_hours: 120.,
        min_ratio: 2.,
        mode: SeedMode::Both,
        protect_below: None,
        bonus_multiplier: None,
    }
}

fn tracker(host: &str, count: Option<i64>) -> TransferTrackerInfo {
    TransferTrackerInfo {
        url: format!("https://{host}/announce?passkey=never-display"),
        status: "working".into(),
        num_seeds: count,
        ..Default::default()
    }
}

fn detail(host: &str) -> TransferDetailView {
    TransferDetailView {
        info: TransferInfo {
            name: "Series.S01E01".into(),
            info_hash: "a".repeat(40),
            instance_id: "qb".into(),
            is_private: true,
            state: TransferState::Seeding,
            progress: 1.,
            seed_time_secs: 120 * 3600,
            ratio: 1.,
            tracker_domain: Some(host.into()),
            total_bytes: 1 << 30,
            ..Default::default()
        },
        trackers: vec![tracker(host, Some(1))],
        ..Default::default()
    }
}

fn statuses(d: &TransferDetailView, rules: &[SeedRule]) -> Vec<SeedStatus> {
    assess(
        d,
        &StoragePolicy {
            rules: rules.to_vec(),
            ..Default::default()
        },
        &GuardianConfig::default(),
        &GuardianRuleSet::default(),
        Utc::now(),
    )
}

#[test]
fn goals_require_positive_thresholds_and_unambiguous_domains() {
    let mut duplicate = [rule("announce.LANDOF.TV."), rule("broadcasthe.net")];
    assert!(validate_rules(&mut duplicate).is_err());
    assert_eq!(duplicate[0].tracker_domain, "broadcasthe.net");
    assert!(rule("https://tracker.example/key").validate().is_err());
    let mut r = rule("tracker.example");
    r.min_ratio = 0.;
    assert!(r.validate().is_err());
    r.mode = SeedMode::Time;
    assert!(r.validate().is_ok());
    r.protect_below = Some(0);
    assert!(r.validate().is_err());
}

#[test]
fn time_ratio_and_existing_guardian_are_separate_requirements() {
    let mut d = detail("announce.tracker.example");
    d.trackers[0].num_seeds = Some(6);
    let mut rule = rule("tracker.example");
    let allows =
        |d: &TransferDetailView, r: &SeedRule| statuses(d, std::slice::from_ref(r))[0].satisfied;
    assert!(!statuses(&d, &[])[0].satisfied);
    assert!(!allows(&d, &rule));
    rule.mode = SeedMode::Either;
    assert!(allows(&d, &rule));
    rule.mode = SeedMode::Ratio;
    assert!(!allows(&d, &rule));
    d.info.ratio = 2.;
    assert!(allows(&d, &rule));
    d.info.seed_time_secs -= 1;
    rule.mode = SeedMode::Time;
    assert!(!allows(&d, &rule));
    d.info.seed_time_secs += 1;
    d.info.ratio = 0.;
    assert!(allows(&d, &rule));
    d.info.tags.push("keep".into());
    assert!(!allows(&d, &rule));
    d.info.tags.clear();
    rule.min_seed_hours = 2.;
    d.info.seed_time_secs = 3 * 3600;
    assert!(
        !allows(&d, &rule),
        "the existing 72 h Guardian floor must still apply"
    );
}

#[test]
fn estimates_use_seed_time_and_reported_swarm_not_connected_peers_or_age() {
    let now = Utc::now();
    let mut d = detail("tracker.landof.tv");
    d.info.seed_time_secs = 30 * 86400;
    d.info.creation_date = Some((now - chrono::Duration::days(500)).timestamp());
    d.info.num_seeds = Some(0);
    let rows = statuses(&d, &[]);
    let s = &rows[0];
    assert!(!s.satisfied && s.rare && s.sole_seeder);
    assert_eq!(s.age_days, Some(500));
    assert_eq!(s.age_source, "created");
    assert_eq!(s.bonus_multiplier, Some(5.));
    assert_eq!(s.bonus_per_day, Some(75.));
    let output = serde_json::to_string(&rows).unwrap();
    assert!(!output.contains("passkey") && !output.contains(&d.info.info_hash));
    d.trackers[0].num_seeds = Some(10);
    assert_eq!(statuses(&d, &[])[0].bonus_per_day, Some(15.));
    d.trackers[0].num_seeds = Some(-1);
    d.info.num_seeds = Some(1);
    let s = &statuses(&d, &[])[0];
    assert!(s.seeders.is_none() && s.bonus_per_day.is_none() && !s.sole_seeder);
    d.info.num_complete = Some(1);
    d.info.state = TransferState::Paused;
    let s = &statuses(&d, &[])[0];
    assert!(
        s.other_seeders.is_none() && !s.sole_seeder && !s.satisfied && s.bonus_multiplier.is_none()
    );
}

#[test]
fn resolution_bonus_opt_in_cannot_clear_duties_or_scarcity() {
    let mut d = detail("tracker.example");
    let mut cfg = GuardianConfig::default();
    cfg.tracker_rules.insert(
        0,
        monarr_core::config::TrackerGuardianRule {
            tracker_domain: "tracker.example".into(),
            min_seed_hours: 120.,
            min_ratio: 2.,
            bonus_point_keep: true,
            max_seed_days: None,
            delete_policy: None,
            categories: vec![],
        },
    );
    let mut policy = StoragePolicy {
        enabled: true,
        permanent_delete: true,
        ..Default::default()
    };
    let guardian = GuardianRuleSet::default();
    let evaluate = |detail: &TransferDetailView, policy: &StoragePolicy| {
        assess(detail, policy, &cfg, &guardian, Utc::now()).remove(0)
    };
    d.trackers[0].num_seeds = Some(6);
    assert!(evaluate(&d, &policy).reason.contains("bonus"));
    policy.ignore_bonus_points = true;
    assert!(evaluate(&d, &policy).satisfied);
    d.info.seed_time_secs -= 1;
    assert!(evaluate(&d, &policy).reason.contains("hit-and-run"));
    d.info.seed_time_secs += 1;
    d.info.tags.push("keep".into());
    assert!(!evaluate(&d, &policy).satisfied);
    d.info.tags.clear();
    d.info.num_complete = Some(500);
    for n in [None, Some(-1), Some(5)] {
        d.trackers[0].num_seeds = n;
        assert!(!evaluate(&d, &policy).satisfied);
    }
    d.trackers[0].num_seeds = Some(6);
    policy.minimum_other_seeders = 7;
    let row = evaluate(&d, &policy);
    assert_eq!(row.other_seeders, Some(5));
    assert_eq!(row.minimum_other_seeders, 7);
    assert!(!row.satisfied && row.rare);
    d.trackers[0].num_seeds = Some(8);
    assert!(evaluate(&d, &policy).satisfied);
    policy.rules.push(rule("tracker.example"));
    assert!(
        !evaluate(&d, &policy).satisfied,
        "custom ratio still applies"
    );
    d.info.ratio = 2.;
    policy.rules[0].protect_below = Some(9);
    assert_eq!(evaluate(&d, &policy).minimum_other_seeders, 9);
    assert!(!evaluate(&d, &policy).satisfied);
    d.trackers[0].num_seeds = Some(10);
    assert!(evaluate(&d, &policy).satisfied);
    policy.permanent_delete = false;
    assert!(!evaluate(&d, &policy).satisfied);
    assert!(policy.validate().is_err());
}

#[test]
fn permanent_removal_requires_confirmed_other_seeders_on_every_mirror() {
    let mut d = detail("tracker.example");
    let mut r = rule("tracker.example");
    r.mode = SeedMode::Time;
    let rules = [r];
    d.info.num_complete = Some(100);
    d.trackers[0].num_seeds = Some(6);
    assert!(statuses(&d, &rules)[0].storage_hold(true).is_none());
    for count in [None, Some(-1), Some(5)] {
        d.trackers.push(tracker("tracker.example", count));
        let row = &statuses(&d, &rules)[0];
        assert!(row.storage_hold(false).is_some());
        assert!(row.storage_hold(true).is_some());
        d.trackers.pop();
    }
}

#[test]
fn unknown_swarm_and_shared_counters_never_waive_protection() {
    let mut d = detail("tracker.example");
    let mut r = rule("tracker.example");
    r.mode = SeedMode::Time;
    r.protect_below = Some(3);
    r.bonus_multiplier = Some(4.);
    let rules = [r];
    let s = &statuses(&d, &rules)[0];
    assert!(!s.satisfied && s.sole_seeder && s.bonus_multiplier == Some(4.));
    for count in [None, Some(-1), Some(0), Some(3), Some(4), Some(5)] {
        d.trackers[0].num_seeds = count;
        assert!(!statuses(&d, &rules)[0].satisfied);
    }
    d.trackers[0].num_seeds = Some(6);
    assert!(statuses(&d, &rules)[0].satisfied);
    d.trackers.push(tracker("other.example", Some(1)));
    let rows = statuses(&d, &rules);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|s| !s.satisfied));
    d.trackers.clear();
    assert!(!statuses(&d, &rules)[0].satisfied);
    d.info.tracker_domain = None;
    assert!(!statuses(&d, &rules)[0].satisfied);
}

#[cfg(unix)]
#[test]
fn inventory_exposes_all_obligations_on_a_hardlinked_library_file() {
    let tmp = tempfile::tempdir().unwrap();
    let library = tmp.path().join("movie.mkv");
    std::fs::write(&library, [1u8]).unwrap();
    let mut inv = SeedInventory::default();
    for (host, hash) in [("tracker.landof.tv", "a"), ("other.example", "b")] {
        let mut d = detail(host);
        d.info.info_hash = hash.repeat(40);
        if hash == "a" {
            d.trackers[0].num_seeds = Some(6);
        }
        let path = tmp.path().join(hash);
        std::fs::hard_link(&library, &path).unwrap();
        d.info.files.push(TransferFile {
            path,
            size_bytes: 1,
            ..Default::default()
        });
        inv.index(&d, statuses(&d, &[]), &[tmp.path().into()]);
    }
    assert_eq!(inv.by_hash(&"A".repeat(40)).len(), 1);
    let rows = inv.for_file(&library);
    assert_eq!(rows.len(), 2);
    assert!(rows[0].satisfied && !rows[1].satisfied);
}

#[tokio::test]
async fn tracker_scrape_drives_preview_and_fresh_guardian_recheck() -> Result<()> {
    use axum::{routing::get, Json, Router};
    use monarr_clients::QbittorrentBackend;
    use monarr_core::{config::QbittorrentConfig, EventBus, TransferBackend};
    use serde_json::json;
    use std::sync::Arc;

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let movie = root.join("movie.mkv");
    std::fs::write(&movie, b"movie")?;
    let hash = "b".repeat(40);
    let files = json!([{"name":"movie.mkv","size":5,"progress":1.0}]);
    let tracker = json!({"url":"https://announce.tracker.example/announce?passkey=hidden","tier":0,"status":2,"num_seeds":1});
    let listing = json!([{
        "hash":hash,"name":"movie","state":"stalledUP","progress":1.0,
        "private":true,"save_path":root,"ratio":3.0,"seeding_time":500000,
        "size":5,"files":files,"tracker":tracker["url"],"trackers":[tracker],
        "added_on":Utc::now().timestamp()-86400*600,"num_complete":30,"num_seeds":0
    }]);
    // The swarm changes after the bulk preview. Only a fresh check may
    // release the low-seeder hold, even if the torrent's total is stale.
    let mut live = tracker;
    live["num_seeds"] = json!(6);
    let app = Router::new()
        .route(
            "/api/v2/torrents/info",
            get(move || async { Json(listing) }),
        )
        .route("/api/v2/torrents/files", get(move || async { Json(files) }))
        .route(
            "/api/v2/torrents/trackers",
            get(move || async move { Json(json!([live])) }),
        )
        .fallback(|| async { Json(json!({})) });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let qb = Arc::new(QbittorrentBackend::new(QbittorrentConfig {
        url,
        ..Default::default()
    })?);
    let clients = TransferRouter::new(Default::default());
    clients.register_qbit_backend(qb.clone()).await;
    let db = Database::open_in_memory()?;
    let guardian = GuardianEngine::new(
        GuardianConfig::default(),
        vec![root],
        db.clone(),
        clients.clone(),
        EventBus::default(),
    );
    let mut goal = rule("tracker.example");
    goal.protect_below = Some(3);
    goal.bonus_multiplier = Some(5.);
    let mut policy = crate::StoragePolicy {
        rules: vec![goal],
        ..Default::default()
    };
    db.set_kv(crate::STORAGE_POLICY_KEY, &json!(policy)).await?;
    let preview = guardian.seed_inventory(&policy.rules).await?;
    let row = &preview.by_hash(&hash)[0];
    assert_eq!(row.age_days, Some(600));
    assert_eq!(row.age_source, "added");
    assert_eq!(row.seeders, Some(1));
    assert_eq!(row.bonus_multiplier, Some(5.));
    assert!(row.sole_seeder && !row.satisfied);
    assert_eq!(preview.for_file(&movie), preview.by_hash(&hash));
    let (audit, _) = guardian.audit_with_policies(false).await?;
    assert_eq!(audit.eligible_prune_count, 0);
    assert!(audit.entries[0].reason.contains("low seeder"));
    let detail = qb.inspect_transfer(&hash).await?;
    assert_eq!(
        detail.info.tracker_domain.as_deref(),
        Some("announce.tracker.example")
    );
    let actual = guardian.seed_status(&detail, &policy.rules);
    assert!(actual[0].satisfied && !actual[0].sole_seeder);
    assert_eq!(actual[0].seeders, Some(6));
    recheck_detach(&db, &clients, &detail.info).await?;
    policy.rules[0].min_ratio = 4.;
    db.set_kv(crate::STORAGE_POLICY_KEY, &json!(policy)).await?;
    assert!(recheck_detach(&db, &clients, &detail.info).await.is_err());
    server.abort();
    Ok(())
}

#[test]
fn floor_is_mandatory_even_without_rules_and_never_counts_us_or_unknown_mirrors() {
    let mut d = detail("tracker.example");
    d.info.num_complete = Some(100);
    for count in [None, Some(-1), Some(0), Some(5)] {
        d.trackers[0].num_seeds = count;
        assert!(configured_hold(&d, &[]).is_some());
        assert!(!statuses(&d, &[])[0].satisfied);
    }
    d.trackers[0].num_seeds = Some(6);
    assert_eq!(statuses(&d, &[])[0].other_seeders, Some(5));
    assert!(configured_hold(&d, &[]).is_none());
    let mut stricter = rule("tracker.example");
    stricter.mode = SeedMode::Time;
    stricter.protect_below = Some(7);
    assert!(configured_hold(&d, &[stricter]).is_some());
    d.trackers.push(tracker("tracker.example", None));
    assert!(configured_hold(&d, &[]).is_some());
    assert!(statuses(&d, &[])[0].other_seeders.is_none());
    d.trackers.clear();
    assert!(configured_hold(&d, &[]).is_some());
}
