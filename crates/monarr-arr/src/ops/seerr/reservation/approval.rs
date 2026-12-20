//! Audit and single-use permission to dispatch a reserved request. No network
//! calls run on the database actor. An unacknowledged dispatch stays fenced.
use super::{
    db_err, map_full_request_row, ApproveRequestOptions, Principal, FULL_REQUEST_SELECT_SQL,
};
use chrono::{DateTime, Utc};
use monarr_core::{MediaRequestRecord, MonarrError, Result};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use monarr_db::Database;
use sha2::{Digest, Sha256};

pub(super) enum Decision<'a> {
    Automatic(&'a Principal),
    Manual {
        options: &'a ApproveRequestOptions,
        previous: &'a MediaRequestRecord,
        prior_provision: Option<&'a str>,
    },
}

pub(super) fn target_hash(record: &MediaRequestRecord) -> Result<String> {
    // Legacy rows can carry date-only creation stamps which are normalized
    // on read. Bind provisioning inputs, with the revision checked separately.
    let bytes = serde_json::to_vec(&(
        "request.target.v1",
        &record.id,
        record.kind,
        &record.title,
        &record.external_id,
        record.tmdb_id,
        record.tvdb_id,
        record.year,
        &record.season_numbers,
        record.is_4k,
        &record.quality_profile,
        &record.root_path,
        &record.catalog_item_id,
        &record.user_id,
        &record.requested_by,
        &record.approved_by,
    ))
    .map_err(|e| MonarrError::Internal(e.to_string()))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn account_revision(conn: &Connection, id: &str, moderator: bool) -> Result<Option<DateTime<Utc>>> {
    let row: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT updated_at, role, notify_prefs_json FROM users WHERE id=?1 AND enabled=1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(db_err)?;
    let Some((raw_updated, role_s, prefs_s)) = row else {
        return Ok(None);
    };
    if moderator {
        let role = crate::ops::seerr::auth::UserRole::parse(&role_s);
        let raw_bits = prefs_s
            .as_deref()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .and_then(|v| v.get("permissions").and_then(serde_json::Value::as_u64))
            .and_then(|n| u32::try_from(n).ok())
            .map(crate::ops::seerr::auth::PermissionFlags::from_bits);
        let perms = raw_bits
            .unwrap_or_else(|| crate::ops::seerr::auth::PermissionFlags::default_for_role(role));
        let is_mod = role == crate::ops::seerr::auth::UserRole::Admin
            || role == crate::ops::seerr::auth::UserRole::Manager
            || perms.has_raw_bit(crate::ops::seerr::auth::Permission::Admin)
            || perms.contains(crate::ops::seerr::auth::Permission::ManageRequests);
        if !is_mod {
            return Ok(None);
        }
    }
    Ok(raw_updated.parse().ok())
}

pub(super) fn record(
    conn: &Connection,
    req: &MediaRequestRecord,
    provision: bool,
    decision: Decision<'_>,
) -> Result<()> {
    let (kind, actor, revision, previous, prior, override_exclusion) = match decision {
        Decision::Automatic(Principal::User { id, updated_at, .. }) => (
            "auto_user",
            id.as_str(),
            Some(*updated_at),
            None,
            "none",
            false,
        ),
        Decision::Automatic(Principal::Label(label)) => {
            ("auto_label", label.as_str(), None, None, "none", false)
        }
        Decision::Manual {
            options,
            previous,
            prior_provision,
        } => {
            let (kind, actor, revision) = if let Some(uid) = options.moderator_user_id.as_deref() {
                if uid.is_empty() || uid != uid.trim() {
                    return Err(MonarrError::Policy("invalid moderator identity".into()));
                }
                let revision = account_revision(conn, uid, true)?.ok_or_else(|| {
                    MonarrError::Policy(
                        "moderator account unavailable or no longer authorized".into(),
                    )
                })?;
                ("moderator", uid, Some(revision))
            } else {
                (
                    "service",
                    req.approved_by.as_deref().unwrap_or("admin"),
                    None,
                )
            };
            (
                kind,
                actor,
                revision,
                Some(previous),
                prior_provision.unwrap_or("none"),
                options.override_exclusion,
            )
        }
    };
    // Retain the previous settings only until the outcome is known. An
    // exclusion must not apply an unfulfilled moderator override.
    let restore = provision.then_some(previous.unwrap_or(req));
    conn.execute(
        "INSERT INTO request_approvals
         (request_id, revision, previous_revision, actor_kind, actor_id, account_revision,
          target_hash, override_exclusion, state, prior_provision, prior_profile, prior_root, updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?2)",
        params![req.id, req.updated_at.to_rfc3339(), previous.map(|v| v.updated_at.to_rfc3339()),
            kind, actor, revision.map(|v| v.to_rfc3339()), target_hash(req)?, override_exclusion,
            if provision { "ready" } else { "recorded" }, prior,
            restore.and_then(|v| v.quality_profile.as_deref()), restore.and_then(|v| v.root_path.as_deref())],
    ).map_err(db_err)?;
    Ok(())
}

pub(super) fn next_revision(previous: DateTime<Utc>) -> Result<DateTime<Utc>> {
    // A fast reapproval or a wall clock adjustment must not reuse a revision.
    let next = previous
        .checked_add_signed(chrono::Duration::nanoseconds(1))
        .ok_or_else(|| MonarrError::Policy("invalid previous approval revision".into()))?;
    Ok(Utc::now().max(next))
}

fn stale() -> MonarrError {
    MonarrError::Policy("request approval changed or was already dispatched".into())
}

/// This transaction is the dispatch boundary. Only the winner may call the
/// provisioner. If permission disappeared while waiting, no call has escaped,
/// so it is safe to restore the prior moderation state without another charge.
pub(in crate::ops::seerr) async fn claim_dispatch(
    db: &Database,
    rec: &MediaRequestRecord,
    override_exclusion: bool,
) -> Result<()> {
    let id = rec.id.clone();
    let approved_at = rec.updated_at;
    let revision = approved_at.to_rfc3339();
    let expected = target_hash(rec)?;
    db.with_conn(move |conn| {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
        let current = tx.query_row(
            &format!("{FULL_REQUEST_SELECT_SQL} WHERE id=?1 AND status='approved' AND updated_at=?2"),
            params![id,revision], map_full_request_row
        ).optional().map_err(db_err)?.ok_or_else(stale)?;
        if target_hash(&current)? != expected {
            return Err(stale());
        }
        let (kind, actor, account, prior, profile, root) = tx.query_row(
            "SELECT a.actor_kind,a.actor_id,a.account_revision,a.prior_provision,a.prior_profile,a.prior_root
             FROM request_approvals a JOIN request_reservations r ON r.request_id=a.request_id
             WHERE a.request_id=?1 AND a.revision=?2 AND a.target_hash=?3 AND a.override_exclusion=?4
               AND a.state='ready' AND r.provision='pending'",
            params![id,revision,expected,override_exclusion],
            |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?,
                     r.get::<_,String>(3)?,r.get::<_,Option<String>>(4)?,r.get::<_,Option<String>>(5)?))
        ).optional().map_err(db_err)?.ok_or_else(stale)?;
        let allowed = match account {
            None => matches!(kind.as_str(), "auto_label" | "service"),
            Some(saved) => account_revision(&tx, &actor, kind=="moderator")?
                .is_some_and(|v| v.to_rfc3339()==saved),
        };
        let now = next_revision(approved_at)?.to_rfc3339();
        if tx.execute(
            "UPDATE request_approvals SET state=?3,updated_at=?4,
                prior_profile=CASE WHEN ?3='dispatched' THEN prior_profile END,
                prior_root=CASE WHEN ?3='dispatched' THEN prior_root END
             WHERE request_id=?1 AND revision=?2 AND state='ready'",
            params![id,revision,if allowed { "dispatched" } else { "revoked" },now],
        ).map_err(db_err)? != 1 { return Err(stale()); }
        if !allowed {
            let manual = kind=="moderator";
            if tx.execute(
                "UPDATE media_requests SET status='pending',media_status='pending',approved_by=NULL,
                    quality_profile=CASE WHEN ?3 THEN ?4 ELSE quality_profile END,
                    root_path=CASE WHEN ?3 THEN ?5 ELSE root_path END,updated_at=?6
                 WHERE id=?1 AND updated_at=?2 AND status='approved'",
                params![id,revision,manual,profile,root,now],
            ).map_err(db_err)? != 1 || tx.execute(
                "UPDATE request_reservations SET provision=?2,updated_at=?3
                 WHERE request_id=?1 AND provision='pending'", params![id,prior,now],
            ).map_err(db_err)? != 1 { return Err(stale()); }
            tx.commit().map_err(db_err)?;
            return Err(MonarrError::Policy("approval authority changed before dispatch".into()));
        }
        tx.commit().map_err(db_err)
    }).await
}
