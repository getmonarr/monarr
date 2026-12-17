use crate::Database;
use monarr_core::{MediaRequestRecord, MonarrError, Result};
use rusqlite::{params, Connection};
use std::sync::Arc;
use uuid::Uuid;

impl Database {
    /// Scope this handle to a single approved media request revision for provisioning,
    /// preserving any active recovery claim and the database provision session.
    pub fn for_request_provision(&self, req: &MediaRequestRecord) -> Self {
        Self {
            actor: self.actor.clone(),
            recovery_claim: self.recovery_claim.clone(),
            request_scope: Some(Arc::new((req.id.clone(), req.updated_at.to_rfc3339()))),
            provision_session: self.provision_session,
        }
    }
}

/// Link a newly created transfer job to an approved, dispatched, pending request revision.
/// Fails closed if any precondition is stale or invalid.
#[allow(clippy::too_many_arguments)]
pub(crate) fn link_tx(
    conn: &Connection,
    scope: &(String, String),
    session: Uuid,
    protocol: &str,
    binding_id: &str,
    catalog_item_id: &str,
    instance: &str,
    hash: &str,
    generation: Option<&str>,
) -> Result<()> {
    let (request_id, revision) = scope;
    if request_id.trim().is_empty()
        || revision.trim().is_empty()
        || binding_id.trim().is_empty()
        || catalog_item_id.trim().is_empty()
        || instance.trim().is_empty()
        || hash.trim().is_empty()
        || !matches!(protocol, "torrent" | "usenet")
        || generation.is_some_and(|g| g.trim().is_empty())
    {
        return Err(MonarrError::Policy(
            "invalid request provision job link parameters".into(),
        ));
    }

    let session_id = session.to_string();
    let changed = conn
        .execute(
            "INSERT INTO request_provision_jobs (
                binding_id,
                request_id,
                revision,
                protocol,
                instance_id,
                info_hash,
                catalog_item_id,
                catalog_created_at,
                session_id,
                generation
            )
            SELECT
                ?1,
                mr.id,
                mr.updated_at,
                ?4,
                ?5,
                ?6,
                c.id,
                c.created_at,
                ?8,
                ?9
            FROM media_requests mr
            JOIN request_approvals ra
                ON ra.request_id = mr.id
               AND ra.revision = mr.updated_at
            JOIN request_reservations rr
                ON rr.request_id = mr.id
            JOIN catalog_items c
                ON c.id = ?7
            WHERE mr.id = ?2
              AND mr.updated_at = ?3
              AND mr.status = 'approved'
              AND ra.state = 'dispatched'
              AND rr.provision = 'pending'
              AND lower(trim(mr.kind)) = lower(trim(c.kind))
              AND NOT monarr_restricted_kind(c.kind)
              AND (mr.catalog_item_id IS NULL OR mr.catalog_item_id = c.id)
              AND NOT EXISTS (
                  SELECT 1
                  FROM request_provision_jobs prev
                  WHERE prev.request_id = mr.id
                    AND prev.revision = mr.updated_at
                    AND (prev.catalog_item_id != c.id OR prev.catalog_created_at != c.created_at)
              )",
            params![
                binding_id,
                request_id,
                revision,
                protocol,
                instance,
                hash,
                catalog_item_id,
                session_id,
                generation,
            ],
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

    if changed == 0 {
        return Err(MonarrError::Policy(
            "request provision job preconditions not met (stale or invalid)".into(),
        ));
    }
    Ok(())
}
