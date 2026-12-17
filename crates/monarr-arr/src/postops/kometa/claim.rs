use chrono::Utc;
use monarr_core::{MonarrError, Result};
use monarr_db::rusqlite::{params, Connection, Transaction, TransactionBehavior};
use monarr_db::Database;
use tokio_util::sync::CancellationToken;

const CLAIM_LOST_MSG: &str = "postprocess job lost its claim";

#[derive(Debug, Clone)]
pub struct KometaClaim {
    pub job_id: String,
    pub lease_owner: String,
    pub cancel: CancellationToken,
}

impl KometaClaim {
    /// Verify that cancellation was not requested and that `postprocess_jobs`
    /// still holds a live, non-dry-run `collections` lease for this owner.
    pub fn check(&self, conn: &Connection) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(MonarrError::Policy(CLAIM_LOST_MSG.into()));
        }
        let live: bool = conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM postprocess_jobs
                    WHERE id = ?1
                      AND module_id = 'collections'
                      AND status = 'running'
                      AND dry_run = 0
                      AND lease_owner = ?2
                      AND lease_expires_at IS NOT NULL
                      AND julianday(lease_expires_at) > julianday('now')
                )",
                params![self.job_id, self.lease_owner],
                |row| row.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if !live {
            return Err(MonarrError::Policy(CLAIM_LOST_MSG.into()));
        }
        Ok(())
    }
}

/// Run a database write inside an `IMMEDIATE` transaction, checking `claim`
/// under the write lock before executing `action` and committing.
pub(super) async fn guarded_write<T: Send + 'static>(
    db: &Database,
    claim: Option<KometaClaim>,
    action: impl FnOnce(&Transaction<'_>) -> Result<T> + Send + 'static,
) -> Result<T> {
    if let Some(ref c) = claim {
        if c.cancel.is_cancelled() {
            return Err(MonarrError::Policy(CLAIM_LOST_MSG.into()));
        }
    }
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        if let Some(ref c) = claim {
            c.check(&tx)?;
        }
        let out = action(&tx)?;
        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(out)
    })
    .await
}

/// Persist a `kv_settings` entry, enforcing `claim` in the same `IMMEDIATE`
/// transaction when present or delegating to `Database::set_kv` when absent.
pub(super) async fn set_kv(
    db: &Database,
    claim: Option<KometaClaim>,
    key: &str,
    value: &serde_json::Value,
) -> Result<()> {
    let Some(claim) = claim else {
        return db.set_kv(key, value).await;
    };
    let key = key.to_string();
    let value_json =
        serde_json::to_string(value).map_err(|e| MonarrError::Database(e.to_string()))?;
    guarded_write(db, Some(claim), move |tx| {
        let now = Utc::now().to_rfc3339();
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        stmt.execute(params![key, value_json, now])
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use monarr_db::PostprocessJobV2Row;
    use serde_json::json;

    async fn seed_running_kometa_job(
        db: &Database,
        job_id: &str,
        owner: &str,
        expires_delta: Duration,
    ) {
        let now = Utc::now();
        let row = PostprocessJobV2Row {
            id: job_id.to_string(),
            module_id: "collections".to_string(),
            catalog_item_id: None,
            media_file_id: None,
            job_kind: "sync".to_string(),
            status: "running".to_string(),
            priority: 50,
            attempts: 1,
            max_attempts: 5,
            next_run_at: now,
            started_at: Some(now),
            finished_at: None,
            lease_owner: Some(owner.to_string()),
            lease_expires_at: Some(now + expires_delta),
            last_error: None,
            inode_lock_checked: true,
            dry_run: false,
            detail_json: json!({}),
            result_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.insert_postprocess_job_v2(&row).await.unwrap();
    }

    fn assert_claim_lost(err: MonarrError) {
        match err {
            MonarrError::Policy(msg) => assert_eq!(msg, CLAIM_LOST_MSG),
            other => panic!("expected Policy claim-lost error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn claim_check_and_guarded_write_succeed_for_live_claim() {
        let db = Database::open_in_memory().unwrap();
        seed_running_kometa_job(&db, "kometa-live", "worker-a", Duration::minutes(5)).await;
        let claim = KometaClaim {
            job_id: "kometa-live".to_string(),
            lease_owner: "worker-a".to_string(),
            cancel: CancellationToken::new(),
        };

        let check_claim = claim.clone();
        db.with_conn(move |conn| check_claim.check(conn))
            .await
            .unwrap();

        set_kv(
            &db,
            Some(claim.clone()),
            "kometa.live",
            &json!({"ok": true}),
        )
        .await
        .unwrap();
        assert_eq!(
            db.get_kv("kometa.live").await.unwrap(),
            Some(json!({"ok": true}))
        );

        set_kv(&db, None, "kometa.unclaimed", &json!(42))
            .await
            .unwrap();
        assert_eq!(
            db.get_kv("kometa.unclaimed").await.unwrap(),
            Some(json!(42))
        );
    }

    #[tokio::test]
    async fn cancelled_claim_rejects_without_post_claim_write() {
        let db = Database::open_in_memory().unwrap();
        seed_running_kometa_job(&db, "kometa-cancel", "worker-a", Duration::minutes(5)).await;
        db.set_kv("kometa.cancel", &json!("before")).await.unwrap();

        let claim = KometaClaim {
            job_id: "kometa-cancel".to_string(),
            lease_owner: "worker-a".to_string(),
            cancel: CancellationToken::new(),
        };
        claim.cancel.cancel();

        let err = set_kv(&db, Some(claim.clone()), "kometa.cancel", &json!("after"))
            .await
            .unwrap_err();
        assert_claim_lost(err);

        let err = guarded_write(&db, Some(claim), |tx| {
            tx.execute(
                "UPDATE kv_settings SET value_json = '\"mutated\"' WHERE key = 'kometa.cancel'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap_err();
        assert_claim_lost(err);

        assert_eq!(
            db.get_kv("kometa.cancel").await.unwrap(),
            Some(json!("before"))
        );
    }

    #[tokio::test]
    async fn reassigned_claim_rejects_without_post_claim_write() {
        let db = Database::open_in_memory().unwrap();
        seed_running_kometa_job(&db, "kometa-reassign", "worker-a", Duration::minutes(5)).await;
        db.set_kv("kometa.reassign", &json!("before"))
            .await
            .unwrap();

        db.with_conn(|conn| {
            conn.execute(
                "UPDATE postprocess_jobs SET lease_owner = 'worker-b' WHERE id = 'kometa-reassign'",
                [],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let claim = KometaClaim {
            job_id: "kometa-reassign".to_string(),
            lease_owner: "worker-a".to_string(),
            cancel: CancellationToken::new(),
        };
        let err = set_kv(&db, Some(claim), "kometa.reassign", &json!("after"))
            .await
            .unwrap_err();
        assert_claim_lost(err);

        assert_eq!(
            db.get_kv("kometa.reassign").await.unwrap(),
            Some(json!("before"))
        );
    }

    #[tokio::test]
    async fn expired_claim_rejects_without_post_claim_write() {
        let db = Database::open_in_memory().unwrap();
        seed_running_kometa_job(&db, "kometa-expired", "worker-a", Duration::minutes(-5)).await;
        db.set_kv("kometa.expired", &json!("before")).await.unwrap();

        let claim = KometaClaim {
            job_id: "kometa-expired".to_string(),
            lease_owner: "worker-a".to_string(),
            cancel: CancellationToken::new(),
        };
        let err = set_kv(&db, Some(claim), "kometa.expired", &json!("after"))
            .await
            .unwrap_err();
        assert_claim_lost(err);

        assert_eq!(
            db.get_kv("kometa.expired").await.unwrap(),
            Some(json!("before"))
        );
    }
}
