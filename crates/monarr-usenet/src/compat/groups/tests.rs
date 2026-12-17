use crate::{tests::make_nzb, UsenetEngine};
use monarr_core::{
    config::{UsenetCompatConfig, UsenetConfig, UsenetQueueDriver::Nzbget},
    MonarrError, UsenetDuplicateMode, UsenetDuplicatePolicy, UsenetQueueCommand as Cmd,
    UsenetQueueMove::{self as Move, Bottom, Offset, Reorder, Top},
};
use monarr_db::Database;
use serde_json::Value;
use std::num::NonZeroI32;
use tempfile::tempdir;

fn scope(categories: &[&str]) -> UsenetCompatConfig {
    UsenetCompatConfig {
        enabled: true,
        writable: true,
        categories: categories.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

fn upload(name: &str, category: &str, priority: i32, top: bool) -> Cmd {
    Cmd::Append {
        bytes: make_nzb(name, &[(1, 4, &format!("{name}@test"))]),
        category: category.into(),
        paused: true,
        marker: None,
        verified_handoff: false,
        duplicate: Some(UsenetDuplicatePolicy {
            name: name.into(),
            key: name.into(),
            score: 9,
            mode: UsenetDuplicateMode::Score,
            initial_priority: NonZeroI32::new(priority),
            initial_top: top,
        }),
    }
}

fn movement(ids: &[i32], movement: Move) -> Cmd {
    Cmd::MoveGroups {
        ids: ids.to_vec(),
        movement,
    }
}

async fn rpc(engine: &UsenetEngine, grant: &UsenetCompatConfig, cmd: Cmd) -> Value {
    engine.queue_command(Nzbget, cmd, grant).await.unwrap()["result"].take()
}

#[derive(Clone, Copy)]
struct Group {
    id: i32,
    file: i32,
    priority: i32,
}

async fn append(
    engine: &UsenetEngine,
    grant: &UsenetCompatConfig,
    name: &str,
    category: &str,
    priority: i32,
    top: bool,
) -> Group {
    let accepted = rpc(engine, grant, upload(name, category, priority, top)).await;
    let id = accepted.as_i64().unwrap() as i32;
    assert!(id > 0);
    let files = rpc(
        engine,
        grant,
        Cmd::Files {
            group: Some(id),
            range: None,
        },
    )
    .await;
    let file = files[0]["ID"].as_i64().unwrap() as i32;
    assert!(file > 0);
    Group { id, file, priority }
}

async fn check(engine: &UsenetEngine, grant: &UsenetCompatConfig, expected: &[Group]) {
    let groups = rpc(
        engine,
        grant,
        Cmd::List {
            history: false,
            start: 0,
            limit: 20,
            filters: Default::default(),
        },
    )
    .await;
    let files = rpc(
        engine,
        grant,
        Cmd::Files {
            group: None,
            range: None,
        },
    )
    .await;
    assert_eq!(groups.as_array().unwrap().len(), expected.len());
    assert_eq!(files.as_array().unwrap().len(), expected.len());
    for (i, job) in expected.iter().enumerate() {
        assert_eq!(groups[i]["NZBID"], job.id);
        assert_eq!(groups[i]["Status"], "PAUSED");
        assert_eq!(groups[i]["MinPriority"], job.priority);
        assert_eq!(groups[i]["MaxPriority"], job.priority);
        assert_eq!(files[i]["NZBID"], job.id);
        assert_eq!(files[i]["ID"], job.file);
        assert_eq!(files[i]["Paused"], true);
        assert_eq!(files[i]["Priority"], job.priority);
    }
}

#[tokio::test]
async fn usenet_group_order_offsets_priority_and_top_replay_survive_reopen() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        ..Default::default()
    };
    let grant = scope(&["movies"]);
    let engine = UsenetEngine::new_with_db(cfg.clone(), Database::open(&path).unwrap());
    let a = append(&engine, &grant, "A", "movies", 0, false).await;
    let b = append(&engine, &grant, "B", "movies", 50, false).await;
    let c = append(&engine, &grant, "C", "movies", -50, false).await;
    let d = append(&engine, &grant, "D", "movies", 100, false).await;
    let e = append(&engine, &grant, "E", "movies", -100, false).await;
    let mut f = append(&engine, &grant, "F", "movies", 17, false).await;
    let g = append(&engine, &grant, "G", "movies", -17, true).await;
    check(&engine, &grant, &[g, a, b, c, d, e, f]).await;
    assert_eq!(rpc(&engine, &grant, movement(&[g.id], Bottom)).await, true);
    f.priority = -75;
    let edit = Cmd::GroupSetPriority {
        id: f.id,
        priority: f.priority,
    };
    assert_eq!(rpc(&engine, &grant, edit).await, true);
    check(&engine, &grant, &[a, b, c, d, e, f, g]).await;

    // NZBGet 26.3 keeps the two selected groups in queue order and moves
    // each past two unselected groups, even when supplied in reverse.
    let offset = |delta| movement(&[f.id, d.id], Offset(delta));
    assert_eq!(rpc(&engine, &grant, offset(-2)).await, true);
    check(&engine, &grant, &[a, d, b, f, c, e, g]).await;
    assert_eq!(rpc(&engine, &grant, offset(2)).await, true);
    check(&engine, &grant, &[a, b, c, d, e, f, g]).await;
    assert_eq!(
        rpc(&engine, &grant, movement(&[f.id, b.id], Offset(-9999))).await,
        true
    );
    let moved = [b, f, a, c, d, e, g];
    check(&engine, &grant, &moved).await;
    drop(engine);

    let engine = UsenetEngine::new_with_db(cfg, Database::open(&path).unwrap());
    check(&engine, &grant, &moved).await;
    assert_eq!(
        rpc(&engine, &grant, upload("G", "movies", -17, true)).await,
        g.id
    );
    assert_eq!(
        rpc(&engine, &grant, upload("G", "movies", -17, false)).await,
        0
    );
    check(&engine, &grant, &moved).await;
}

#[tokio::test]
async fn usenet_group_order_preserves_other_categories_and_rejects_mixed_selections_atomically() {
    let dir = tempdir().unwrap();
    let cfg = UsenetConfig {
        download_dir: dir.path().into(),
        ..Default::default()
    };
    let engine = UsenetEngine::new_with_db(cfg, Database::open_in_memory().unwrap());
    let all = scope(&["movies", "tv"]);
    let tv = scope(&["tv"]);
    let a = append(&engine, &all, "A", "tv", 0, false).await;
    let x = append(&engine, &all, "X", "movies", 5, false).await;
    let b = append(&engine, &all, "B", "tv", 2, false).await;
    let y = append(&engine, &all, "Y", "movies", 9, false).await;
    let c = append(&engine, &all, "C", "tv", -1, false).await;
    let up = movement(&[c.id], Offset(-1));
    assert_eq!(rpc(&engine, &tv, up).await, true);
    check(&engine, &all, &[a, x, c, y, b]).await;
    assert_eq!(rpc(&engine, &tv, movement(&[c.id], Top)).await, true);
    check(&engine, &tv, &[c, a, b]).await;
    let moved = [c, x, a, y, b];
    check(&engine, &all, &moved).await;
    for invalid in [
        movement(&[b.id, i32::MAX], Top),
        movement(&[b.id, b.id], Top),
        movement(&[b.id, x.id], Top),
        movement(&[b.id, a.id], Reorder),
    ] {
        assert_eq!(rpc(&engine, &tv, invalid).await, false);
        check(&engine, &all, &moved).await;
    }
    let read_only = UsenetCompatConfig {
        writable: false,
        ..tv
    };
    assert!(engine
        .queue_command(Nzbget, movement(&[b.id], Top), &read_only)
        .await
        .is_err());
    check(&engine, &all, &moved).await;
}

#[tokio::test]
async fn usenet_group_order_rolls_back_a_partial_slot_write() {
    let dir = tempdir().unwrap();
    let cfg = UsenetConfig {
        download_dir: dir.path().into(),
        ..Default::default()
    };
    let db = Database::open_in_memory().unwrap();
    let engine = UsenetEngine::new_with_db(cfg, db.clone());
    let grant = scope(&["tv"]);
    let a = append(&engine, &grant, "A", "tv", 0, false).await;
    let b = append(&engine, &grant, "B", "tv", 0, false).await;
    let c = append(&engine, &grant, "C", "tv", 0, false).await;
    // All overrides start NULL. Let the first update through and reject
    // the second one, which must also undo the first in the transaction.
    db.with_conn(|conn| {
        conn.execute_batch(
            "CREATE TRIGGER reject_second BEFORE UPDATE OF group_slot ON usenet_queue_ids
             WHEN EXISTS (SELECT 1 FROM usenet_queue_ids WHERE group_slot IS NOT NULL)
             BEGIN SELECT RAISE(ABORT, 'second slot denied'); END;",
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    let command = || movement(&[c.id], Top);
    let error = engine
        .queue_command(Nzbget, command(), &grant)
        .await
        .unwrap_err();
    assert!(matches!(error, MonarrError::Database(msg) if msg.contains("second slot denied")));
    check(&engine, &grant, &[a, b, c]).await;
    db.with_conn(|conn| {
        let changed: i64 = conn
            .query_row(
                "SELECT count(*) FROM usenet_queue_ids WHERE group_slot IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        assert_eq!(changed, 0);
        conn.execute_batch("DROP TRIGGER reject_second")
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
    .unwrap();
    assert_eq!(rpc(&engine, &grant, command()).await, true);
    check(&engine, &grant, &[c, a, b]).await;
}
