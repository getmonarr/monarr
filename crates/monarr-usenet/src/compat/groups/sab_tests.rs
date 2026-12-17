use crate::{tests::make_nzb, UsenetEngine};
use chrono::{TimeDelta, Utc};
use monarr_core::{
    config::{UsenetCompatConfig, UsenetConfig, UsenetQueueDriver::Sabnzbd},
    MonarrError, UsenetQueueCommand as Cmd,
    UsenetSabDestination::{self as Destination, Id, Index},
};
use monarr_db::Database;
use serde_json::{json, Value};
use tempfile::tempdir;

fn scope() -> UsenetCompatConfig {
    UsenetCompatConfig {
        enabled: true,
        writable: true,
        categories: vec!["tv".into()],
        ..Default::default()
    }
}

fn nzb(name: &str) -> Vec<u8> {
    make_nzb(name, &[(1, 12, &format!("{name}@test"))])
}

fn upload(name: &str, category: &str, priority: i32, paused: bool) -> Cmd {
    Cmd::AppendSab {
        bytes: nzb(name),
        category: category.into(),
        paused,
        priority,
    }
}

fn switch(id: i32, destination: Destination) -> Cmd {
    Cmd::SabSwitch { id, destination }
}

fn rank(id: i32, priority: i32) -> Cmd {
    Cmd::SabPriority { id, priority }
}

fn switched(position: i32, priority: i32) -> Value {
    json!({"result":{"position":position,"priority":priority}})
}

async fn sab(engine: &UsenetEngine, grant: &UsenetCompatConfig, cmd: Cmd) -> Value {
    engine.queue_command(Sabnzbd, cmd, grant).await.unwrap()
}

async fn append(engine: &UsenetEngine, grant: &UsenetCompatConfig, cmd: Cmd) -> i32 {
    let reply = sab(engine, grant, cmd).await;
    assert_eq!(reply["status"], true);
    let id: i32 = reply["nzo_ids"][0]
        .as_str()
        .unwrap()
        .strip_prefix("SABnzbd_nzo_")
        .unwrap()
        .parse()
        .unwrap();
    assert!(id > 0);
    id
}

async fn check(engine: &UsenetEngine, grant: &UsenetCompatConfig, expected: &[(i32, &str, &str)]) {
    let list = Cmd::List {
        history: false,
        start: 0,
        limit: 20,
        filters: Default::default(),
    };
    let data = sab(engine, grant, list).await;
    let rows = data["queue"]["slots"].as_array().unwrap();
    assert_eq!(rows.len(), expected.len());
    for (row, &(id, priority, status)) in rows.iter().zip(expected) {
        assert_eq!(row["nzo_id"], format!("SABnzbd_nzo_{id}"));
        assert_eq!(row["priority"], priority);
        assert_eq!(row["status"], status);
    }
}

#[tokio::test]
async fn usenet_group_order_sab_switch_priority_holds_and_replay_survive_reopen() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("sab.db");
    let cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        ..Default::default()
    };
    let grant = scope();
    let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
    let a = append(&engine, &grant, upload("A", "tv", 1, false)).await;
    let b = append(&engine, &grant, upload("B", "tv", 0, true)).await;
    let c = append(&engine, &grant, upload("C", "tv", -1, false)).await;
    let hash = monarr_core::usenet_job_id("usenet", &nzb("B"));
    let added = engine.group_schedule(&hash).await.unwrap().added_at;
    let deadline = Utc::now() + TimeDelta::hours(1);
    engine
        .set_group_schedule(&hash, added, 0, Some(deadline))
        .await
        .unwrap();
    let files = || Cmd::Files {
        group: Some(b),
        range: None,
    };
    let original = sab(&engine, &grant, files()).await;
    assert_eq!(original["files"].as_array().unwrap().len(), 1);
    let file_id = original["files"][0]["nzf_id"].as_str().unwrap();
    let high = (a, "High", "Queued");
    let low = (c, "Low", "Queued");
    check(&engine, &grant, &[high, (b, "Normal", "Paused"), low]).await;

    // SAB 5.1.3 returns (-1, 0) for a same-position switch even when the
    // group has a nonzero priority. Its actual priority remains unchanged.
    let front = [(b, "High", "Paused"), high, low];
    assert_eq!(
        sab(&engine, &grant, switch(b, Index(0))).await,
        switched(0, 1)
    );
    assert_eq!(
        sab(&engine, &grant, switch(b, Index(0))).await,
        switched(-1, 0)
    );
    check(&engine, &grant, &front).await;
    assert_eq!(
        sab(&engine, &grant, switch(b, Id(c))).await,
        switched(2, -1)
    );
    check(&engine, &grant, &[high, low, (b, "Low", "Paused")]).await;
    assert_eq!(
        sab(&engine, &grant, rank(b, 2)).await,
        json!({"position":0})
    );
    check(&engine, &grant, &[(b, "Force", "Paused"), high, low]).await;
    assert_eq!(
        sab(&engine, &grant, rank(b, 1)).await,
        json!({"position":1})
    );
    check(&engine, &grant, &[high, (b, "High", "Paused"), low]).await;
    assert_eq!(sab(&engine, &grant, switch(b, Id(a))).await, switched(0, 1));
    assert_eq!(
        sab(&engine, &grant, rank(b, 1)).await,
        json!({"position":0})
    );
    check(&engine, &grant, &front).await;
    drop(engine);

    let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
    check(&engine, &grant, &front).await;
    // The original upload must still resolve to B. An upload claiming the
    // operator's newer priority as its initial value must be rejected.
    assert_eq!(append(&engine, &grant, upload("B", "tv", 0, true)).await, b);
    assert_eq!(
        sab(&engine, &grant, upload("B", "tv", 1, true)).await,
        json!({"status":false, "nzo_ids":[]})
    );
    check(&engine, &grant, &front).await;
    let schedule = engine.group_schedule(&hash).await.unwrap();
    assert_eq!(
        (schedule.added_at, schedule.priority, schedule.resume_at),
        (added, 1, Some(deadline))
    );
    assert_eq!(
        sab(&engine, &grant, files()).await["files"][0]["nzf_id"],
        file_id
    );
}

#[tokio::test]
async fn usenet_group_order_sab_counts_visible_peers_but_rejects_edits_to_them() {
    let dir = tempdir().unwrap();
    let cfg = UsenetConfig {
        download_dir: dir.path().into(),
        ..Default::default()
    };
    let db = Database::open_in_memory().unwrap();
    let engine = UsenetEngine::new_with_db(cfg, db.clone());
    let tv = scope();
    let all = UsenetCompatConfig {
        categories: vec!["tv".into(), "movies".into()],
        verified_handoff: true,
        ..tv.clone()
    };
    let peer = Cmd::Append {
        bytes: nzb("peer"),
        category: "tv".into(),
        paused: true,
        marker: Some("f".repeat(32)),
        verified_handoff: true,
        duplicate: None,
    };
    let p = append(&engine, &all, peer).await;
    let a = append(&engine, &all, upload("A", "tv", 0, true)).await;
    let x = append(&engine, &all, upload("X", "movies", 0, true)).await;
    let b = append(&engine, &all, upload("B", "tv", 0, true)).await;
    // A peer occupies visible slot zero. X contributes no slot in TV.
    let held = |id| (id, "Normal", "Paused");
    check(&engine, &tv, &[p, a, b].map(held)).await;
    assert_eq!(sab(&engine, &tv, switch(b, Index(1))).await, switched(1, 0));
    let moved = [p, b, x, a].map(held);
    check(&engine, &all, &moved).await;
    let before = db.usenet_checkpoints("usenet").await.unwrap();
    for cmd in [
        switch(p, Id(a)),
        switch(a, Id(p)),
        switch(a, Index(0)),
        switch(a, Id(x)),
        switch(x, Id(a)),
        switch(a, Index(3)),
    ] {
        assert_eq!(sab(&engine, &tv, cmd).await, switched(-1, 0));
    }
    for cmd in [rank(p, 1), rank(x, 1), rank(a, -2), rank(a, 3)] {
        assert_eq!(sab(&engine, &tv, cmd).await, json!({"position":-1}));
    }
    let read_only = UsenetCompatConfig {
        writable: false,
        ..tv
    };
    for cmd in [switch(a, Id(b)), rank(a, 1), upload("new", "tv", 0, false)] {
        assert!(engine
            .queue_command(Sabnzbd, cmd, &read_only)
            .await
            .is_err());
    }
    check(&engine, &all, &moved).await;
    assert_eq!(db.usenet_checkpoints("usenet").await.unwrap(), before);
}

#[tokio::test]
async fn usenet_group_order_sab_rolls_back_rank_and_slots_on_late_failure() {
    let dir = tempdir().unwrap();
    let cfg = UsenetConfig {
        download_dir: dir.path().into(),
        ..Default::default()
    };
    let db = Database::open_in_memory().unwrap();
    let engine = UsenetEngine::new_with_db(cfg, db.clone());
    let grant = scope();
    let a = append(&engine, &grant, upload("A", "tv", 1, true)).await;
    let b = append(&engine, &grant, upload("B", "tv", 0, true)).await;
    let before = db.usenet_checkpoints("usenet").await.unwrap();
    db.with_conn(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER abort_sab BEFORE UPDATE OF group_slot ON usenet_queue_ids
             WHEN EXISTS (SELECT 1 FROM usenet_queue_ids WHERE group_slot IS NOT NULL)
              AND EXISTS (SELECT 1 FROM usenet_jobs
                          WHERE json_extract(checkpoint,'$.initial_sab_priority')=0
                            AND json_extract(checkpoint,'$.schedule.priority')=1)
             BEGIN SELECT RAISE(ABORT,'late SAB failure'); END;",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    let cmd = || switch(b, Index(0));
    let error = engine
        .queue_command(Sabnzbd, cmd(), &grant)
        .await
        .unwrap_err();
    assert!(
        matches!(error, MonarrError::Database(message) if message.contains("late SAB failure"))
    );
    check(
        &engine,
        &grant,
        &[(a, "High", "Paused"), (b, "Normal", "Paused")],
    )
    .await;
    assert_eq!(db.usenet_checkpoints("usenet").await.unwrap(), before);
    db.with_conn(|conn| {
        conn.execute_batch("DROP TRIGGER abort_sab")
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    assert_eq!(sab(&engine, &grant, cmd()).await, switched(0, 1));
    check(
        &engine,
        &grant,
        &[(b, "High", "Paused"), (a, "High", "Paused")],
    )
    .await;
}

#[tokio::test]
async fn usenet_group_order_sab_sort_is_stable_within_rank_and_scope() {
    use monarr_core::UsenetSabSort::{RemainingBytes, RemainingFraction, Size};
    let dir = tempdir().unwrap();
    let cfg = UsenetConfig {
        download_dir: dir.path().into(),
        ..Default::default()
    };
    let db = Database::open_in_memory().unwrap();
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let tv = scope();
    let all = UsenetCompatConfig {
        categories: vec!["tv".into(), "movies".into()],
        ..tv.clone()
    };
    let add = |name: &str, bytes, category: &str, priority| Cmd::AppendSab {
        bytes: make_nzb(name, &[(1, bytes, &format!("{name}@test"))]),
        category: category.into(),
        priority,
        paused: true,
    };
    let a = append(&engine, &all, add("a", 70, "tv", 0)).await;
    let x = append(&engine, &all, add("x", 1, "movies", 0)).await;
    let b = append(&engine, &all, add("b", 20, "tv", 0)).await;
    let c = append(&engine, &all, add("c", 20, "tv", 0)).await;
    let d = append(&engine, &all, add("d", 80, "tv", 1)).await;
    // C now wins a tie with B. Sorting by remaining fraction on untouched
    // jobs must preserve their order even when their byte counts differ.
    assert_eq!(sab(&engine, &tv, switch(c, Id(b))).await, switched(2, 0));
    let ordered =
        |ids: [i32; 5]| ids.map(|id| (id, if id == d { "High" } else { "Normal" }, "Paused"));
    let sort = |field, descending| Cmd::SabSort { field, descending };
    for (field, desc, ids) in [
        (RemainingFraction, false, [d, a, x, c, b]),
        (Size, false, [d, c, x, b, a]),
        (RemainingBytes, true, [d, a, x, c, b]),
        (RemainingFraction, true, [d, a, x, c, b]),
        (Size, false, [d, c, x, b, a]),
    ] {
        assert_eq!(
            sab(&engine, &tv, sort(field, desc)).await,
            json!({"status":true})
        );
        check(&engine, &all, &ordered(ids)).await;
    }
    drop(engine);
    let reopened = UsenetEngine::new_with_db(cfg, db);
    check(&reopened, &all, &ordered([d, c, x, b, a])).await;
}

#[tokio::test]
async fn usenet_group_order_sab_equal_priority_edits_recheck_persisted_rank() {
    let dir = tempdir().unwrap();
    let cfg = UsenetConfig {
        download_dir: dir.path().into(),
        ..Default::default()
    };
    let db = Database::open_in_memory().unwrap();
    let engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    let grant = scope();
    let a = append(&engine, &grant, upload("A", "tv", 0, true)).await;
    let b = append(&engine, &grant, upload("B", "tv", 0, true)).await;
    // Model a second writer changing rank without changing the queue slot.
    db.with_conn(move |conn| {
        let changed = conn
            .execute(
                "UPDATE usenet_jobs SET checkpoint=json_replace(checkpoint,'$.schedule.priority',1)
             WHERE info_hash=(SELECT info_hash FROM usenet_queue_ids WHERE id=?1)",
                [b],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(changed, 1);
        Ok(())
    })
    .await
    .unwrap();
    let durable = db.usenet_checkpoints("usenet").await.unwrap();
    assert_eq!(
        sab(&engine, &grant, rank(b, 0)).await,
        json!({"position":-1})
    );
    assert_eq!(
        sab(&engine, &grant, switch(b, Id(a))).await,
        switched(-1, 0)
    );
    check(
        &engine,
        &grant,
        &[(a, "Normal", "Paused"), (b, "Normal", "Paused")],
    )
    .await;
    assert_eq!(db.usenet_checkpoints("usenet").await.unwrap(), durable);
    drop(engine);
    let reopened = UsenetEngine::new_with_db(cfg, db);
    check(
        &reopened,
        &grant,
        &[(b, "High", "Paused"), (a, "Normal", "Paused")],
    )
    .await;
}
