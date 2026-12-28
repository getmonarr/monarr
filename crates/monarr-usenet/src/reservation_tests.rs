use crate::{tests::make_nzb, UsenetEngine};
use monarr_core::{
    config::{UsenetCompatConfig, UsenetConfig, UsenetQueueDriver::Nzbget},
    usenet_job_id, AddTransferRequest, MonarrError, Result, TransferBackend, TransferBinding,
    TransferBindingState, TransferSource, TransferState, UsenetQueueCommand,
};
use monarr_db::Database;

async fn change_one(db: &Database, sql: &'static str) -> Result<()> {
    let changed = db
        .with_conn(move |conn| {
            conn.execute(sql, [])
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;
    assert_eq!(changed, 1);
    Ok(())
}

#[tokio::test]
async fn native_usenet_replay_requires_the_exact_live_catalog_reservation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("queue.db");
    let cfg = UsenetConfig {
        download_dir: dir.path().join("raw"),
        ..Default::default()
    };
    let mut db = Database::open(&path)?;
    let bytes = make_nzb("Fixture.mkv", &[(1, 4, "clip@test")]);
    let hash = usenet_job_id("usenet", &bytes);
    let owner = format!("nzb-{hash}");
    change_one(
        &db,
        "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                     VALUES('series','series','Fixture','/tv','now','now')",
    )
    .await?;
    let now = chrono::Utc::now();
    db.bind_usenet_intent(
        "usenet",
        &TransferBinding {
            id: owner.clone(),
            info_hash: hash.clone(),
            catalog_item_id: "series".into(),
            node_ids: vec![],
            indexer_id: None,
            release_title: "Fixture".into(),
            grab_score: None,
            grab_cf_score: 0,
            grab_explanation: serde_json::json!({}),
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        },
    )
    .await?;

    let request = |binding: Option<&str>| {
        let mut req = AddTransferRequest::from_source(TransferSource::NzbBytes(bytes.clone()));
        req.category = Some("tv".into());
        req.paused = true;
        req.usenet_binding_id = binding.map(str::to_owned);
        req
    };
    let mut engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
    // Forced reconciliation cannot steal a binding from a live submission.
    assert!(db.transfer_work(true).await?.is_empty());
    let original = engine.add_transfer(request(Some(&owner))).await?;
    let due = db.transfer_work(false).await?;
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, owner);
    assert_eq!(original.info_hash, hash);
    assert_eq!(original.state, TransferState::Paused);
    for reopen in [false, true] {
        if reopen {
            drop((engine, db));
            db = Database::open(&path)?;
            engine = UsenetEngine::new_with_db(cfg.clone(), db.clone());
        }
        let replay = engine.add_transfer(request(Some(&owner))).await?;
        assert_eq!(replay.info_hash, original.info_hash);
        assert_eq!(replay.added_at, original.added_at);
        assert_eq!(replay.save_path, original.save_path);
        assert_eq!(replay.state, TransferState::Paused);
        for binding in [None, Some("nzb-wrong")] {
            assert!(matches!(
                engine.add_transfer(request(binding)).await,
                Err(MonarrError::Policy(_))
            ));
        }

        // No marker, duplicate policy or consumer ticket distinguishes this
        // upload. Only ownership prevents disclosing the catalog's queue ID.
        let upload = UsenetQueueCommand::Append {
            bytes: bytes.clone(),
            category: "tv".into(),
            paused: true,
            marker: None,
            verified_handoff: false,
            duplicate: None,
        };
        let grant = UsenetCompatConfig {
            enabled: true,
            writable: true,
            categories: vec!["tv".into()],
            ..Default::default()
        };
        let reply = engine.queue_command(Nzbget, upload, &grant).await?;
        assert_eq!(reply["result"], 0);
    }

    change_one(&db, "UPDATE transfer_bindings SET blocklisted=1").await?;
    assert!(matches!(
        engine.add_transfer(request(Some(&owner))).await,
        Err(MonarrError::Policy(_))
    ));
    change_one(
        &db,
        "UPDATE transfer_bindings SET blocklisted=0, id='nzb-replacement'",
    )
    .await?;
    assert!(matches!(
        engine.add_transfer(request(Some(&owner))).await,
        Err(MonarrError::Policy(_))
    ));
    change_one(&db, "DELETE FROM transfer_bindings").await?;
    assert!(matches!(
        engine.add_transfer(request(None)).await,
        Err(MonarrError::Policy(_))
    ));
    let remaining = engine.list_transfers().await?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].added_at, original.added_at);
    Ok(())
}
