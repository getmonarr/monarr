//! Provisioning receipt recording and bounded crash recovery.
//!
//! Records live catalog evidence for a dispatched request and recovers
//! un-settled links atomically when the original request, approval revision,
//! target hash, and catalog generation still match.

use super::{
    approval, db_err, map_full_request_row, settle_tx, Settlement, FULL_REQUEST_SELECT_SQL,
};
use chrono::Utc;
use monarr_core::{MediaRequestRecord, MonarrError, Result};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use monarr_db::Database;

const RECOVERY_PAGE_SIZE: i64 = 64;

struct ReceiptRow {
    request_id: String,
    revision: String,
    target_hash: String,
    catalog_item_id: String,
    catalog_created_at: String,
}

/// Record provisioning evidence for a dispatched request if `catalog_item_id`
/// resolves to a live `catalog_items` row of the same media kind.
pub(in crate::ops::seerr) async fn record_provision_receipt(
    db: &Database,
    rec: &MediaRequestRecord,
    catalog_item_id: &str,
) -> Result<()> {
    rec.kind.ensure_public_catalog()?;
    let id = rec.id.clone();
    let kind_s = rec.kind.as_str().to_owned();
    let revision = rec.updated_at.to_rfc3339();
    let expected_hash = approval::target_hash(rec)?;
    let expected_catalog_id = rec.catalog_item_id.clone();
    let cat_id = catalog_item_id.to_owned();

    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;

        let current = tx
            .query_row(
                &format!(
                    "{FULL_REQUEST_SELECT_SQL}
                     WHERE id = ?1 AND status = 'approved' AND updated_at = ?2 AND catalog_item_id IS ?3"
                ),
                params![id, revision, expected_catalog_id],
                map_full_request_row,
            )
            .optional()
            .map_err(db_err)?;

        let Some(current) = current else {
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM media_requests WHERE id = ?1)",
                    params![id],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if !exists {
                return Err(MonarrError::NotFound(format!(
                    "request '{id}' not found while recording provision receipt"
                )));
            }
            return Err(MonarrError::Policy(format!(
                "request '{id}' is not an active approved target for receipt"
            )));
        };

        if approval::target_hash(&current)? != expected_hash {
            return Err(MonarrError::Policy(format!(
                "request '{id}' target changed before recording provision receipt"
            )));
        }

        let dispatched: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1
                    FROM request_approvals a
                    JOIN request_reservations r ON r.request_id = a.request_id
                    WHERE a.request_id = ?1
                      AND a.revision = ?2
                      AND a.target_hash = ?3
                      AND a.state = 'dispatched'
                      AND r.provision = 'pending'
                )",
                params![id, revision, expected_hash],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if !dispatched {
            return Err(MonarrError::Policy(format!(
                "request '{id}' has no matching dispatched pending approval"
            )));
        }

        // Mock provisioners may return an ID without inserting a catalog row;
        // only record evidence when a live row of the request kind exists.
        let catalog_created_at: Option<String> = tx
            .query_row(
                "SELECT c.created_at
                 FROM catalog_items c
                 WHERE c.id = ?1
                   AND c.kind = ?2
                   AND NOT monarr_restricted_kind(c.kind)",
                params![cat_id, kind_s],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;

        if let Some(created_at) = catalog_created_at {
            let linked_conflict: bool = tx
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM request_provision_jobs
                        WHERE request_id = ?1
                          AND revision = ?2
                          AND (catalog_item_id != ?3 OR catalog_created_at != ?4)
                    )",
                    params![id, revision, cat_id, created_at],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            if linked_conflict {
                return Err(MonarrError::Policy(format!(
                    "provision receipt for request '{id}' disagrees with linked provision job"
                )));
            }
            if let Some(existing) = load_receipt_tx(&tx, &id, &revision)? {
                if existing.target_hash != expected_hash
                    || existing.catalog_item_id != cat_id
                    || existing.catalog_created_at != created_at
                {
                    return Err(MonarrError::Policy(format!(
                        "conflicting provision receipt already recorded for request '{id}'"
                    )));
                }
            } else {
                let recorded_at = Utc::now().to_rfc3339();
                tx.execute(
                    "INSERT INTO request_provision_receipts (
                        request_id, revision, target_hash, catalog_item_id, catalog_created_at, recorded_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![id, revision, expected_hash, cat_id, created_at, recorded_at],
                )
                .map_err(db_err)?;
            }
        }

        tx.commit().map_err(db_err)
    })
    .await
}

/// Recover unsettled provision receipts in bounded pages, linking only when
/// the request, approval, reservation, and live catalog generation still match.
pub(in crate::ops::seerr) async fn recover_provision_receipts(db: &Database) -> Result<usize> {
    db.recover_accepted_request_jobs().await?;
    let mut recovered = 0usize;
    let mut cursor: Option<(String, String)> = None;

    loop {
        let cur = cursor.clone();
        let (page_len, next_cursor, page_recovered) = db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;

                let rows = load_receipt_page_tx(&tx, cur.as_ref())?;
                let page_len = rows.len();
                let next_cursor = rows
                    .last()
                    .map(|r| (r.request_id.clone(), r.revision.clone()));

                let mut count = 0usize;
                for row in rows {
                    if try_recover_receipt_tx(&tx, &row)? {
                        count += 1;
                    }
                }

                tx.commit().map_err(db_err)?;
                Ok((page_len, next_cursor, count))
            })
            .await?;

        recovered += page_recovered;
        if page_len < RECOVERY_PAGE_SIZE as usize {
            break;
        }
        cursor = next_cursor;
    }

    Ok(recovered)
}

/// Verify any stored provision receipt for a live `Settlement::Linked` in the
/// same transaction before mutating the request.
pub(super) fn verify_live_receipt_tx(
    tx: &Connection,
    current: &MediaRequestRecord,
    revision: &str,
    catalog_item_id: &str,
) -> Result<()> {
    let Some(receipt) = load_receipt_tx(tx, &current.id, revision)? else {
        return Ok(());
    };
    if receipt.catalog_item_id != catalog_item_id {
        return Err(MonarrError::Policy(format!(
            "request '{}' provision receipt catalog item mismatch",
            current.id
        )));
    }
    if !verify_receipt_evidence_tx(tx, &receipt, current, None, "dispatched", "pending")? {
        return Err(MonarrError::Policy(format!(
            "request '{}' provision receipt evidence no longer matches",
            current.id
        )));
    }
    Ok(())
}

/// Reuse an already-recovered link if the recovery sweep settled this exact
/// approval revision, target evidence, and live catalog generation before
/// synchronous `settle` ran.
pub(super) fn reuse_recovered_link_tx(
    tx: &Connection,
    request_id: &str,
    expected_updated_at: &str,
    catalog_item_id: &str,
    expected_catalog_item_id: &Option<String>,
) -> Result<Option<MediaRequestRecord>> {
    let Some(receipt) = load_receipt_tx(tx, request_id, expected_updated_at)? else {
        return Ok(None);
    };
    if receipt.catalog_item_id != catalog_item_id {
        return Ok(None);
    }

    let Some(req) = tx
        .query_row(
            &format!(
                "{FULL_REQUEST_SELECT_SQL}
                 WHERE id = ?1
                   AND catalog_item_id = ?2
                   AND status IN ('approved', 'processing', 'partially_available', 'available')
                   AND NOT monarr_restricted_kind(kind)"
            ),
            params![request_id, catalog_item_id],
            map_full_request_row,
        )
        .optional()
        .map_err(db_err)?
    else {
        return Ok(None);
    };

    if !verify_receipt_evidence_tx(
        tx,
        &receipt,
        &req,
        Some(expected_catalog_item_id),
        "linked",
        "done",
    )? {
        return Ok(None);
    }

    Ok(Some(req))
}

fn load_receipt_tx(
    conn: &Connection,
    request_id: &str,
    revision: &str,
) -> Result<Option<ReceiptRow>> {
    conn.query_row(
        "SELECT request_id, revision, target_hash, catalog_item_id, catalog_created_at
         FROM request_provision_receipts
         WHERE request_id = ?1 AND revision = ?2",
        params![request_id, revision],
        |r| {
            Ok(ReceiptRow {
                request_id: r.get(0)?,
                revision: r.get(1)?,
                target_hash: r.get(2)?,
                catalog_item_id: r.get(3)?,
                catalog_created_at: r.get(4)?,
            })
        },
    )
    .optional()
    .map_err(db_err)
}

fn verify_receipt_evidence_tx(
    tx: &Connection,
    receipt: &ReceiptRow,
    req: &MediaRequestRecord,
    pre_link_catalog_item_id: Option<&Option<String>>,
    approval_state: &str,
    provision_state: &str,
) -> Result<bool> {
    let actual_hash = match pre_link_catalog_item_id {
        Some(expected_cat_id) => {
            let mut pre_link = req.clone();
            pre_link.catalog_item_id = expected_cat_id.clone();
            approval::target_hash(&pre_link)?
        }
        None => approval::target_hash(req)?,
    };
    if actual_hash != receipt.target_hash {
        return Ok(false);
    }

    tx.query_row(
        "SELECT EXISTS(
            SELECT 1
            FROM request_approvals a
            JOIN request_reservations r ON r.request_id = a.request_id
            JOIN catalog_items c ON c.id = ?4
            WHERE a.request_id = ?1
              AND a.revision = ?2
              AND a.target_hash = ?3
              AND a.state = ?7
              AND r.provision = ?8
              AND c.kind = ?5
              AND c.created_at = ?6
              AND NOT monarr_restricted_kind(c.kind)
        )",
        params![
            receipt.request_id,
            receipt.revision,
            receipt.target_hash,
            receipt.catalog_item_id,
            req.kind.as_str(),
            receipt.catalog_created_at,
            approval_state,
            provision_state,
        ],
        |r| r.get(0),
    )
    .map_err(db_err)
}

fn load_receipt_page_tx(
    conn: &Connection,
    cursor: Option<&(String, String)>,
) -> Result<Vec<ReceiptRow>> {
    let (cur_req_id, cur_rev) = match cursor {
        Some((req_id, rev)) => (Some(req_id.as_str()), Some(rev.as_str())),
        None => (None, None),
    };
    let mut stmt = conn
        .prepare_cached(
            "SELECT p.request_id, p.revision, p.target_hash, p.catalog_item_id, p.catalog_created_at
             FROM request_provision_receipts p
             JOIN request_approvals a
               ON a.request_id = p.request_id AND a.revision = p.revision
             JOIN request_reservations r
               ON r.request_id = p.request_id
             WHERE a.state = 'dispatched'
               AND r.provision = 'pending'
               AND (?1 IS NULL OR (p.request_id, p.revision) > (?1, ?2))
             ORDER BY p.request_id ASC, p.revision ASC
             LIMIT ?3",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map(params![cur_req_id, cur_rev, RECOVERY_PAGE_SIZE], |r| {
            Ok(ReceiptRow {
                request_id: r.get(0)?,
                revision: r.get(1)?,
                target_hash: r.get(2)?,
                catalog_item_id: r.get(3)?,
                catalog_created_at: r.get(4)?,
            })
        })
        .map_err(db_err)?
        .collect::<monarr_db::rusqlite::Result<Vec<_>>>()
        .map_err(db_err)?;
    Ok(rows)
}

fn try_recover_receipt_tx(tx: &Connection, row: &ReceiptRow) -> Result<bool> {
    let Some(req) = tx
        .query_row(
            &format!(
                "{FULL_REQUEST_SELECT_SQL}
                 WHERE id = ?1
                   AND status = 'approved'
                   AND updated_at = ?2
                   AND NOT monarr_restricted_kind(kind)"
            ),
            params![row.request_id, row.revision],
            map_full_request_row,
        )
        .optional()
        .map_err(db_err)?
    else {
        return Ok(false);
    };

    if !verify_receipt_evidence_tx(tx, row, &req, None, "dispatched", "pending")? {
        return Ok(false);
    }

    settle_tx(
        tx,
        &row.request_id,
        Settlement::Linked {
            catalog_item_id: row.catalog_item_id.clone(),
            expected_updated_at: row.revision.clone(),
            expected_catalog_item_id: req.catalog_item_id.clone(),
        },
    )?;
    Ok(true)
}
