//! Replacement receipts record the length of each retired original. Neither
//! unlinking the last name nor a pool free-space delta proves bytes released.
use super::{GuardianEngine, MonarrError, Result};
use serde_json::{json, Value};
use std::collections::HashSet;

// Keep the v1 field intact, including on historical reports read by the API.
pub(super) fn annotate(mut receipt: Value) -> Value {
    if receipt.is_object() {
        receipt["logical_removed_bytes"] = json!(receipt["freed_bytes"].as_u64().unwrap_or(0));
        receipt["physical_reclaimed_bytes"] = Value::Null;
    }
    receipt
}

impl GuardianEngine {
    /// Count only committed original-file removals. Review progress, prior
    /// attempts and staged or detached files are not removal receipts.
    pub async fn replacement_removal_totals(&self) -> Result<Value> {
        self.db
            .with_conn_background(|conn| {
                let db_error = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT value_json, 'deleted' FROM kv_settings
                         WHERE key GLOB 'guardian.withdrawal.v1.?*'
                            OR key GLOB 'library.storage.recycle.v1.?*'
                            OR key GLOB 'library.storage.reviewed.v1.?*'
                            OR (key GLOB 'library.storage.archive.v1.?*'
                                AND key NOT GLOB 'library.storage.archive.v1.*.prior.*')
                         UNION ALL
                         SELECT value_json, 'reclaimed' FROM kv_settings
                         WHERE key GLOB 'library.storage.obsolete.v1.?*'",
                    )
                    .map_err(db_error)?;
                let mut rows = stmt.query([]).map_err(db_error)?;
                let mut originals = HashSet::new();
                let mut total = 0_u64;
                while let Some(row) = rows.next().map_err(db_error)? {
                    let raw: String = row.get(0).map_err(db_error)?;
                    let committed: String = row.get(1).map_err(db_error)?;
                    let Ok(r) = serde_json::from_str::<Value>(&raw) else {
                        continue;
                    };
                    let Some(old) = r["old"].as_str().filter(|id| !id.is_empty()) else {
                        continue;
                    };
                    let Some(bytes) = r
                        .get("logical_removed_bytes")
                        .unwrap_or(&r["freed_bytes"])
                        .as_u64()
                    else {
                        continue;
                    };
                    if r["state"] != committed
                        || r["permanent_delete"] == false
                        || bytes == 0
                        || r.get("freed_bytes")
                            .is_some_and(|v| v.as_u64() != Some(bytes))
                        || r["identity"]
                            .get("size_bytes")
                            .is_some_and(|v| v.as_u64() != Some(bytes))
                    {
                        continue;
                    }
                    // A paired hardlink withdrawal represents one original. A
                    // later import can reuse a catalog ID with a new revision.
                    let identity = &r["identity"];
                    let revision = (
                        identity["dev"].as_u64(),
                        identity["ino"].as_u64(),
                        identity["modified_at"].as_str().map(str::to_owned),
                    );
                    if originals.insert((old.to_owned(), revision)) {
                        total = total.checked_add(bytes).ok_or_else(|| {
                            MonarrError::Database("replacement removal total overflow".into())
                        })?;
                    }
                }
                Ok(json!({
                    "files": originals.len(),
                    "logical_removed_bytes": total,
                    "physical_reclaimed_bytes": null,
                }))
            })
            .await
    }
}

#[tokio::test]
async fn replacement_totals_count_committed_revisions_once() -> Result<()> {
    use monarr_clients::TransferRouter;
    use monarr_core::{config::ExternalClientsConfig, EventBus};
    use monarr_db::Database;

    let db = Database::open_in_memory()?;
    let guardian = GuardianEngine::new(
        Default::default(),
        vec![],
        db.clone(),
        TransferRouter::new(ExternalClientsConfig::default()),
        EventBus::default(),
    );
    let expected = |files, bytes| {
        json!({
            "files":files,"logical_removed_bytes":bytes,"physical_reclaimed_bytes":null
        })
    };
    assert_eq!(guardian.replacement_removal_totals().await?, expected(0, 0));

    let legacy = |state: &str, old: &str, bytes: u64| {
        json!({"state":state,"old":old,"freed_bytes":bytes,
               "identity":{"dev":1,"ino":bytes,"size_bytes":bytes}})
    };
    let hardlinks = legacy("deleted", "a", 1);
    let archive = annotate(legacy("deleted", "b", 2));
    let local = legacy("deleted", "c", 4);
    let obsolete = annotate(legacy("reclaimed", "d", 8));
    let reviewed = annotate(legacy("deleted", "e", 64));
    db.set_kv_batch(&[
        ("guardian.withdrawal.v1.pair.1", &hardlinks),
        ("library.storage.archive.v1.pack", &archive),
        ("library.storage.recycle.v1.local", &local),
        ("library.storage.reviewed.v1.e", &reviewed),
        ("library.storage.obsolete.v1.old", &obsolete),
        ("library.storage.obsolete.v1.copy", &obsolete),
    ])
    .await?;
    for (key, state) in [
        ("library.storage.archive.v1.pack.prior.attempt", "deleted"),
        ("library.storage.archive.v1.pending", "pending"),
        ("library.storage.reviewed.v1.pending", "pending"),
        ("library.storage.obsolete.v1.staged", "deleted"),
        ("library.storage.recycle.v1.bin", "recycled"),
        ("library.storage.recycle.v1.staged", "delete_pending"),
        ("guardian.withdrawal.v1.active.1", "seeding"),
        ("guardian.withdrawal.v1.done.1", "detached"),
        ("guardian.withdrawal.v1.uncertain.1", "review_after_staging"),
    ] {
        db.set_kv(key, &legacy(state, key, 32)).await?;
    }
    let status = "library.storage.archive_review.v1";
    let report = json!({"state":"done","deleted":["b"],"freed_bytes":2});
    db.set_kv(status, &report).await?;
    assert_eq!(
        guardian.replacement_removal_totals().await?,
        expected(5, 79)
    );
    db.set_kv("guardian.withdrawal.v1.pair.2", &legacy("deleted", "a", 16))
        .await?;
    assert_eq!(
        guardian.replacement_removal_totals().await?,
        expected(6, 95)
    );
    let review = guardian.archive_cleanup_report().await?.unwrap();
    assert_eq!(review["logical_removed_bytes"], 2);
    assert_eq!(review.get("physical_reclaimed_bytes"), Some(&Value::Null));
    assert_eq!(db.get_kv(status).await?.unwrap(), report);
    Ok(())
}
