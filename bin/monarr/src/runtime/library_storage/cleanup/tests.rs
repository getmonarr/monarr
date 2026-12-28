//! Guardian's own tests cover the files on disk. These cover what may be
//! offered, what an approval is worth, and how a long run behaves.
use super::*;
use monarr_core::ReviewReceiptStore;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const FAST: Duration = Duration::from_millis(2);

fn seed(hash: &str) -> SeedStatus {
    SeedStatus {
        transfer_id: 1,
        info_hash: hash.into(),
        instance_id: "home".into(),
        name: "Pack".into(),
        tracker_domain: "tracker.example".into(),
        seed_hours: 100.0,
        ratio: 2.0,
        min_seed_hours: 72.0,
        min_ratio: 1.0,
        mode: monarr_guardian::seeding::SeedMode::Both,
        age_days: None,
        age_source: "client",
        seeders: Some(8),
        other_seeders: Some(7),
        minimum_other_seeders: 5,
        seeding: true,
        rare: false,
        sole_seeder: false,
        bonus_multiplier: None,
        bonus_per_day: None,
        satisfied: true,
        reason: "Goals met".into(),
    }
}

fn check(linked: bool, released: bool) -> ReviewedOriginal {
    ReviewedOriginal {
        fingerprint: "seen".into(),
        linked,
        released,
        subtitles: Vec::new(),
    }
}

fn step(id: &str) -> Step {
    Step {
        id: id.into(),
        keep: format!("{id}-720"),
        name: format!("Example {id}"),
        fingerprint: "seen".into(),
        same_resolution: false,
        bytes: 10,
        subtitles: 0,
    }
}

#[test]
fn only_one_cleared_torrent_or_no_torrent_makes_a_file_ready() {
    let ready = |seeds: &[SeedStatus], c| place(seeds, &c).map(|(p, _)| p);
    assert_eq!(ready(&[], check(false, false)), Ok(Place::Alone));
    // A stopped torrent leaves its download name behind until deletion.
    assert_eq!(ready(&[], check(true, true)), Ok(Place::Alone));
    assert!(ready(&[], check(true, false)).is_err());
    assert_eq!(
        ready(&[seed("a"), seed("a")], check(true, false)),
        Ok(Place::Torrent("a".into()))
    );
    assert!(ready(&[seed("a"), seed("b")], check(true, false)).is_err());
    assert!(ready(&[seed("a")], check(false, false)).is_err());
    let unmet = SeedStatus {
        satisfied: false,
        reason: "Needs 20 more hours".into(),
        ..seed("a")
    };
    assert_eq!(
        ready(&[seed("a"), unmet], check(true, false)),
        Err("Needs 20 more hours".into())
    );
    for other_seeders in [None, Some(4)] {
        let few = SeedStatus {
            other_seeders,
            ..seed("a")
        };
        assert!(ready(&[few], check(true, false)).is_err());
    }
}

#[test]
fn approval_covers_one_exact_list_for_one_person_once() {
    let store = ReviewReceiptStore::default();
    let policy = StoragePolicy::default();
    let plan = Plan(vec![
        (None, vec![step("a")]),
        (Some("hash".into()), vec![step("b"), step("c")]),
    ]);
    let issue = || {
        let now = Utc::now();
        let digest = plan.digest(&policy, now, &[]);
        let receipt = BatchReviewReceipt::from_decisions_for_principal(&digest, "A", &[], now, 900);
        store.issue(SCOPE, "A", receipt, now).review_digest
    };
    let apply = |who: &str, token: &str, plan: &Plan, policy: &StoragePolicy| -> Result<()> {
        let seen = store.peek_for_apply(SCOPE, who, token, Utc::now())?;
        let current = plan.digest(policy, seen.reviewed_at, &[]);
        store
            .validate_and_consume(
                SCOPE,
                who,
                token,
                &seen.policy_digest,
                &[],
                &current,
                Utc::now(),
            )
            .map(|_| ())
    };
    let now = Utc::now();
    assert_ne!(
        plan.digest(&policy, now, &[json!(["hash", "client", ["episode-1"]])]),
        plan.digest(
            &policy,
            now,
            &[json!(["hash", "client", ["episode-1", "episode-2"]])]
        )
    );
    let token = issue();
    assert!(apply("B", &token, &plan, &policy).is_err());
    apply("A", &token, &plan, &policy).unwrap();
    assert!(apply("A", &token, &plan, &policy).is_err());

    let mut changes = vec![plan.clone(); 5];
    changes[0].0[1].1.pop();
    changes[1].0[1].0 = Some("other".into());
    changes[2].0[0].1[0].fingerprint = "changed".into();
    changes[3].0[0].1[0].keep = "another copy".into();
    changes[4].0[0].1.push(step("d"));
    for changed in changes {
        assert!(apply("A", &issue(), &changed, &policy).is_err());
    }
    let stricter = StoragePolicy {
        enabled: !policy.enabled,
        ..policy.clone()
    };
    assert!(apply("A", &issue(), &plan, &stricter).is_err());
}

#[derive(Clone, Default)]
struct Fake {
    playing: Arc<AtomicBool>,
    changed: Arc<AtomicBool>,
    refuse: Vec<&'static str>,
    interrupted_at: Option<usize>,
    calls: Arc<Mutex<Vec<String>>>,
    // Request a stop from inside this many deletions.
    stop_at: Option<(usize, Job)>,
    seen: Arc<AtomicUsize>,
}

impl Fake {
    fn call(&self, kind: &str, id: &str) -> Result<()> {
        self.calls.lock().unwrap().push(format!("{kind} {id}"));
        if self.refuse.contains(&id) {
            return Err(MonarrError::Policy("Protected.".into()));
        }
        Ok(())
    }
}

impl Effects for Fake {
    fn playing(&self) -> bool {
        self.playing.load(Ordering::SeqCst)
    }
    async fn unchanged(&self) -> bool {
        !self.changed.load(Ordering::SeqCst)
    }
    async fn release(&self, hash: &str, _: &[Step]) -> Result<()> {
        self.call("release", hash)
    }
    async fn delete(&self, step: &Step) -> std::result::Result<u64, StepError> {
        let n = self.seen.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some((_, job)) = self.stop_at.as_ref().filter(|(at, _)| *at == n) {
            job.request_stop(None);
        }
        if Some(n) == self.interrupted_at {
            return Err(StepError::OutcomeUnknown);
        }
        self.call("delete", &step.id)
            .map(|_| step.bytes)
            .map_err(|e| StepError::FileKept(explain(&e)))
    }
}

fn plan() -> Plan {
    Plan(vec![
        (None, vec![step("a"), step("b")]),
        (Some("one".into()), vec![step("c")]),
        (Some("two".into()), vec![step("d"), step("e")]),
    ])
}

#[tokio::test]
async fn interrupted_cleanup_neither_reports_kept_nor_admits_more_work() {
    let job = Job::default();
    let parent = CancellationToken::new();
    let checking = job.reconciling.try_lock().unwrap();
    assert!(job.begin(&plan(), &parent).is_none());
    drop(checking);
    let fx = Fake {
        interrupted_at: Some(1),
        ..Default::default()
    };
    let seen = fx.seen.clone();
    let slot = job.begin(&plan(), &parent).unwrap();
    run(fx, plan(), slot, FAST).await;
    let report = job.snapshot();
    assert_eq!(seen.load(Ordering::SeqCst), 1);
    assert_eq!(report["uncertain"], 1);
    assert_eq!(report["logical_removed_bytes"], 0);
    assert_eq!(report.get("physical_reclaimed_bytes"), Some(&Value::Null));
    assert_eq!(report["kept"], 0);
    assert_eq!(report["deleted"], 0);
    assert_eq!(report["state"], "stopped");
}

#[tokio::test]
async fn a_failure_keeps_its_own_files_and_the_run_goes_on() {
    let job = Job::default();
    assert_eq!(job.snapshot(), Value::Null);
    let fx = Fake {
        refuse: vec!["b", "one"],
        ..Default::default()
    };
    let calls = fx.calls.clone();
    let slot = job.begin(&plan(), &CancellationToken::new()).unwrap();
    // One run at a time.
    assert!(job.begin(&plan(), &CancellationToken::new()).is_none());
    run(fx, plan(), slot, FAST).await;
    // Nothing from a torrent that stayed.
    assert_eq!(
        *calls.lock().unwrap(),
        [
            "delete a",
            "delete b",
            "release one",
            "release two",
            "delete d",
            "delete e"
        ]
    );
    let v = job.snapshot();
    assert_eq!(v["state"], "done");
    assert_eq!((&v["files"], &v["bytes"]), (&json!(5), &json!(50)));
    assert_eq!((&v["deleted"], &v["freed_bytes"]), (&json!(3), &json!(30)));
    assert_eq!((&v["kept"], &v["torrents_stopped"]), (&json!(2), &json!(1)));
    assert_eq!(v["problems"][0]["reason"], "Protected.");
    assert_eq!(
        v["problems"][1]["reason"],
        "Its torrent could not be stopped safely. Protected."
    );
    assert!(job.begin(&plan(), &CancellationToken::new()).is_some());
}

#[tokio::test]
async fn a_run_waits_for_playback_and_stops_between_files() {
    let job = Job::default();
    let fx = Fake::default();
    fx.playing.store(true, Ordering::SeqCst);
    let (playing, calls) = (fx.playing.clone(), fx.calls.clone());
    let slot = job.begin(&plan(), &CancellationToken::new()).unwrap();
    let task = tokio::spawn(run(fx, plan(), slot, FAST));
    let wait = async {
        while job.snapshot()["state"] != "waiting" {
            tokio::time::sleep(FAST).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap();
    assert!(calls.lock().unwrap().is_empty());
    playing.store(false, Ordering::SeqCst);
    task.await.unwrap();
    assert_eq!(job.snapshot()["state"], "done");
    assert_eq!(job.snapshot()["deleted"], 5);

    // The file in hand finishes. The next torrent keeps seeding.
    let job = Job::default();
    let fx = Fake {
        stop_at: Some((3, job.clone())),
        ..Default::default()
    };
    let calls = fx.calls.clone();
    let slot = job.begin(&plan(), &CancellationToken::new()).unwrap();
    run(fx, plan(), slot, FAST).await;
    assert_eq!(
        *calls.lock().unwrap(),
        ["delete a", "delete b", "release one", "delete c"]
    );
    let v = job.snapshot();
    assert_eq!((&v["state"], &v["deleted"]), (&json!("stopped"), &json!(3)));
    assert!(!v["finished_at"].is_null());

    // Shutdown and a changed setting both end it before any effect.
    for shutdown in [true, false] {
        let (job, fx, parent) = (Job::default(), Fake::default(), CancellationToken::new());
        fx.changed.store(!shutdown, Ordering::SeqCst);
        let calls = fx.calls.clone();
        let slot = job.begin(&plan(), &parent).unwrap();
        if shutdown {
            parent.cancel();
        }
        run(fx, plan(), slot, FAST).await;
        assert!(calls.lock().unwrap().is_empty());
        assert_eq!(job.snapshot()["state"], "stopped");
        assert_eq!(
            job.snapshot()["problems"].as_array().unwrap().len(),
            usize::from(!shutdown)
        );
    }
}

#[tokio::test]
async fn cleanup_lists_every_match_with_its_reason_and_takes_no_shortcuts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.path().to_owned();
    cfg.general.db_path = Some(tmp.path().join("test.db"));
    cfg.modules.media_tv = true;
    cfg.modules.media_movies = cfg!(feature = "media-movies");
    cfg.modules.bt_external = false;
    let rt = MonarrRuntime::build_for_inspection(cfg).await?;
    rt.db.with_conn(|c| c.execute_batch(r#"
        INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at) VALUES
            ('tv','tv','Example','/tv','1','1'),('m','movie','Movie','/movies','1','1');
        INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,secondary_index,title,created_at,updated_at) VALUES
            ('ep1','tv','episode',1,1,'One','1','1'),('ep2','tv','episode',1,2,'Two','1','1');
        INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,imported_at,quality_label) VALUES
            ('new','tv','/tv/1.720p.mkv',10,1,1,'2020-01-01','720p'),
            ('old','tv','/tv/1.1080p.mkv',20,1,2,'2020-01-01','1080p'),
            ('only','tv','/tv/2.1080p.mkv',20,1,3,'2020-01-01','1080p'),
            ('m1','m','/movies/1080p.mkv',40,1,4,'2020-01-01','1080p'),
            ('m2','m','/movies/720p.mkv',10,1,5,'2020-01-01','720p');
        INSERT INTO media_file_details(media_file_id,node_ids_json,languages_json,updated_at) VALUES
            ('new','["ep1"]','["English"]','1'),('old','["ep1"]','["English"]','1'),
            ('only','["ep2"]','["English"]','1');
    "#).map_err(db_err)).await?;
    let v = rt.library_cleanup("A", None).await?;
    assert!(v["hold"].is_string() && v["job"].is_null());
    let files = v["files"].as_array().unwrap();
    // An episode with no second copy is never a candidate.
    let old = files.iter().find(|f| f["id"] == "old").unwrap();
    assert!(!files.iter().any(|f| f["id"] == "only" || f["id"] == "new"));
    assert_eq!(old["keep"]["id"], "new");
    assert_eq!(
        (&old["ready"], &old["verified"]),
        (&json!(false), &json!(false))
    );
    assert_eq!(old["reason"], "The 720p copy is not verified yet.");
    if cfg!(feature = "media-movies") {
        let movie = files.iter().find(|f| f["id"] == "m1").unwrap();
        assert!(movie["reason"].as_str().unwrap().starts_with("Movies"));
    }
    let review = json!({"action":"review","file_ids":["old","gone"]});
    let v = rt.library_cleanup("A", Some(review)).await?;
    assert_eq!((&v["files"], &v["bytes"]), (&json!(0), &json!(0)));
    assert_eq!(v["skipped"].as_array().unwrap().len(), 2);
    assert!(v["review_digest"].is_null());
    assert!(v.get("reviewed_files").is_none());
    for invalid in [
        json!({"action":"review","file_ids":[]}),
        json!({"action":"review","file_ids":["old"],"force":true}),
        json!({"action":"delete","file_ids":["old"],"review_digest":"x"}),
        json!({"action":"delete","file_ids":["old"],"review_digest":"x","confirm_permanent":false}),
    ] {
        assert!(matches!(
            rt.library_cleanup("A", Some(invalid)).await,
            Err(MonarrError::Parse(_))
        ));
    }
    let forged =
        json!({"action":"delete","file_ids":["old"],"review_digest":"x","confirm_permanent":true});
    assert!(rt.library_cleanup("A", Some(forged)).await.is_err());
    for action in ["status", "stop"] {
        let v = rt
            .library_cleanup("A", Some(json!({"action":action})))
            .await?;
        assert!(v["job"].is_null());
    }
    Ok(())
}

#[tokio::test]
async fn same_resolution_tv_pairs_pick_smaller_exclude_triples_and_bind_digest() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.path().to_owned();
    cfg.general.db_path = Some(tmp.path().join("test.db"));
    cfg.modules.media_tv = true;
    cfg.modules.media_movies = false;
    cfg.modules.bt_external = false;
    let rt = MonarrRuntime::build_for_inspection(cfg).await?;
    rt.db.with_conn(|c| c.execute_batch(r#"
        INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at) VALUES
            ('tv','tv','Example','/tv','1','1');
        INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,secondary_index,title,created_at,updated_at) VALUES
            ('ep1','tv','episode',1,1,'One','1','1'),
            ('ep2','tv','episode',1,2,'Two','1','1'),
            ('ep3','tv','episode',1,3,'Three','1','1');
        INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,imported_at,quality_label) VALUES
            ('b720','tv','/tv/1.bluray.720p.mkv',200,1,1,'2020-01-01','720p'),
            ('s720','tv','/tv/1.web.720p.mkv',100,1,2,'2020-01-01','720p'),
            ('b1080','tv','/tv/2.bluray.1080p.mkv',400,1,3,'2020-01-01','1080p'),
            ('s1080','tv','/tv/2.web.1080p.mkv',250,1,4,'2020-01-01','1080p'),
            ('t1','tv','/tv/3a.720p.mkv',300,1,5,'2020-01-01','720p'),
            ('t2','tv','/tv/3b.720p.mkv',200,1,6,'2020-01-01','720p'),
            ('t3','tv','/tv/3c.480p.mkv',100,1,7,'2020-01-01','480p');
        INSERT INTO media_file_details(media_file_id,node_ids_json,languages_json,updated_at) VALUES
            ('b720','["ep1"]','["English"]','1'),('s720','["ep1"]','["English"]','1'),
            ('b1080','["ep2"]','["English"]','1'),('s1080','["ep2"]','["English"]','1'),
            ('t1','["ep3"]','["English"]','1'),('t2','["ep3"]','["English"]','1'),
            ('t3','["ep3"]','["English"]','1');
    "#).map_err(db_err)).await?;

    let v = rt.library_cleanup("A", None).await?;
    let files = v["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    let p720 = files.iter().find(|f| f["id"] == "b720").unwrap();
    assert_eq!(p720["keep"]["id"], "s720");
    assert_eq!(p720["match_kind"], "same_resolution");
    let p1080 = files.iter().find(|f| f["id"] == "b1080").unwrap();
    assert_eq!(p1080["keep"]["id"], "s1080");
    assert_eq!(p1080["match_kind"], "same_resolution");
    assert!(!files.iter().any(|f| matches!(
        f["id"].as_str(),
        Some("s720" | "s1080" | "t1" | "t2" | "t3")
    )));

    // Trying to review the smaller copy must be skipped.
    let swap = rt
        .library_cleanup("A", Some(json!({"action":"review","file_ids":["s720"]})))
        .await?;
    assert_eq!(swap["files"], 0);
    assert_eq!(swap["skipped"][0]["id"], "s720");
    assert_eq!(swap["skipped"][0]["reason"], "No longer in this list.");

    // Digest must bind `same_resolution` so target and same-res plans cannot swap.
    let policy = StoragePolicy::default();
    let now = Utc::now();
    let p_target = Plan(vec![(None, vec![step("b720")])]);
    let mut s_same = step("b720");
    s_same.same_resolution = true;
    let p_same = Plan(vec![(None, vec![s_same])]);
    assert_ne!(
        p_target.digest(&policy, now, &[]),
        p_same.digest(&policy, now, &[])
    );
    Ok(())
}

fn missing_file_blocker() -> StepError {
    StepError::FleetBlocker(Box::new(FleetPayloadBlocker {
        code: "missing_file",
        instance_id: "qb-1".into(),
        torrent_name: "Broken".into(),
        info_hash: "a".repeat(40),
        state: "missingFiles".into(),
        path: Some("ep.mkv".into()),
        message: "Torrent 'Broken' is missing file 'ep.mkv'.".into(),
    }))
}

#[tokio::test]
async fn blocked_cleanup_holds_slot_until_workers_drain() {
    use tokio::sync::Notify;

    struct Draining {
        started: Notify,
        finish: Arc<Notify>,
    }
    impl Effects for Draining {
        fn playing(&self) -> bool {
            false
        }
        async fn unchanged(&self) -> bool {
            true
        }
        async fn release(&self, _: &str, _: &[Step]) -> Result<()> {
            unreachable!()
        }
        async fn delete(&self, step: &Step) -> std::result::Result<u64, StepError> {
            match step.id.as_str() {
                "active" => {
                    self.started.notify_one();
                    self.finish.notified().await;
                    Ok(step.bytes)
                }
                "blocker" => {
                    self.started.notified().await;
                    Err(missing_file_blocker())
                }
                _ => panic!("queued file was started after the blocker"),
            }
        }
    }

    let job = Job::default();
    let parent = CancellationToken::new();
    let p = Plan(vec![(
        None,
        vec![step("active"), step("blocker"), step("queued")],
    )]);
    let slot = job.begin(&p, &parent).unwrap();
    let stop = slot.stop.clone();
    let finish = Arc::new(Notify::new());
    let fx = Draining {
        started: Notify::new(),
        finish: finish.clone(),
    };
    let task = tokio::spawn(run_with_concurrency(fx, p, slot, FAST, 2));
    tokio::time::timeout(Duration::from_secs(10), stop.cancelled())
        .await
        .unwrap();
    assert!(job.dismiss().is_err());
    assert!(job.begin(&plan(), &parent).is_none());
    // A task that passed the last policy check just before Stop cannot enter.
    assert!(ActiveFileGuard::enter(&job, "late", "verifying").is_none());
    assert!(ActiveFileGuard::enter(&job, "late", "releasing").is_none());
    let draining = job.snapshot();
    assert_eq!(draining["state"], "stopping");
    assert_eq!(draining["stage"], "stopping");
    assert_eq!(draining["current_files"], json!(["Example active"]));
    assert!(draining["finished_at"].is_null());
    job.request_stop(None);
    finish.notify_one();
    task.await.unwrap();

    let end = job.snapshot();
    assert_eq!(end["state"], "blocked");
    assert_eq!(end["fleet_blocker"]["code"], "missing_file");
    assert_eq!(end["deleted"], 1);
    assert_eq!(end["current_files"], json!([]));
    assert!(!end["finished_at"].is_null());
    job.dismiss().unwrap();
    let next = job.begin(&plan(), &parent).unwrap();
    assert_eq!(job.snapshot()["deleted"], 0);
    drop(next);
    assert_eq!(job.snapshot()["state"], "stopped");
}

#[tokio::test]
async fn concurrent_run_groups_problems_past_cap_fail_fasts_on_blocker_and_dismisses() {
    struct ConcurrentFake {
        active: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        blocker_at: Option<String>,
        calls: Arc<AtomicUsize>,
    }
    impl Effects for ConcurrentFake {
        fn playing(&self) -> bool {
            false
        }
        async fn unchanged(&self) -> bool {
            true
        }
        async fn release(&self, _: &str, _: &[Step]) -> Result<()> {
            Ok(())
        }
        async fn delete(&self, step: &Step) -> std::result::Result<u64, StepError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(15)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            if self.blocker_at.as_deref() == Some(step.id.as_str()) {
                return Err(missing_file_blocker());
            }
            if step.id.starts_with("fail-") {
                return Err(StepError::FileKept("Same reason".into()));
            }
            Ok(step.bytes)
        }
    }

    // 1. Concurrent standalone deletes + accurate problem_groups past MAX_PROBLEMS (200).
    let mut steps: Vec<Step> = (0..6).map(|i| step(&format!("ok-{i}"))).collect();
    steps.extend((0..210).map(|i| step(&format!("fail-{i}"))));
    let p = Plan(vec![(None, steps)]);
    let job = Job::default();
    let fx = ConcurrentFake {
        active: Arc::new(AtomicUsize::new(0)),
        peak: Arc::new(AtomicUsize::new(0)),
        blocker_at: None,
        calls: Arc::new(AtomicUsize::new(0)),
    };
    let peak = fx.peak.clone();
    let slot = job.begin(&p, &CancellationToken::new()).unwrap();
    // Cannot dismiss while running.
    assert!(job.dismiss().is_err());
    run_with_concurrency(fx, p, slot, FAST, 3).await;
    assert!(
        peak.load(Ordering::SeqCst) >= 2,
        "expected concurrent execution"
    );
    let snap = job.snapshot();
    assert_eq!(snap["state"], "done");
    assert_eq!(snap["deleted"], 6);
    assert_eq!(snap["kept"], 210);
    assert_eq!(snap["workers"], 3);
    assert_eq!(snap["problems"].as_array().unwrap().len(), MAX_PROBLEMS);
    assert_eq!(snap["problem_groups"][0]["reason"], "Same reason");
    assert_eq!(snap["problem_groups"][0]["count"], 210);
    assert_eq!(
        snap["problem_groups"][0]["files"].as_array().unwrap().len(),
        MAX_FILES_PER_GROUP
    );
    assert_eq!(
        snap["problem_groups"][0]["truncated"],
        210 - MAX_FILES_PER_GROUP
    );
    assert!(snap["elapsed_secs"].is_number());
    job.dismiss().unwrap();
    assert_eq!(job.snapshot(), Value::Null);

    // 2. FleetBlocker fails fast without draining remaining queued steps.
    let block_plan = Plan(vec![(
        None,
        (0..20).map(|i| step(&format!("b-{i}"))).collect(),
    )]);
    let job2 = Job::default();
    let fx2 = ConcurrentFake {
        active: Arc::new(AtomicUsize::new(0)),
        peak: Arc::new(AtomicUsize::new(0)),
        blocker_at: Some("b-0".into()),
        calls: Arc::new(AtomicUsize::new(0)),
    };
    let calls = fx2.calls.clone();
    let slot2 = job2.begin(&block_plan, &CancellationToken::new()).unwrap();
    run_with_concurrency(fx2, block_plan, slot2, FAST, 3).await;
    let snap2 = job2.snapshot();
    assert_eq!(snap2["state"], "blocked");
    assert_eq!(snap2["stage"], "blocked");
    assert_eq!(snap2["fleet_blocker"]["code"], "missing_file");
    assert_eq!(snap2["fleet_blocker"]["torrent_name"], "Broken");
    assert!(
        calls.load(Ordering::SeqCst) <= 3,
        "expected fail-fast <= 3 in-flight calls, got {}",
        calls.load(Ordering::SeqCst)
    );
    // Blocked is terminal so dismiss succeeds cleanly.
    job2.dismiss().unwrap();
    assert_eq!(job2.snapshot(), Value::Null);
}
