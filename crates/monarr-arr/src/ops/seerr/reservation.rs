//! Atomic request reservation on the database actor.
//!
//! One immediate transaction resolves the principal by stable ID, replays an
//! idempotency key before charging quota, charges the quota, filters duplicate
//! slots and TV seasons, and persists the request with its reservation. No
//! external call runs inside it. Provisioning happens after commit and settles
//! the reservation once. A failed or interrupted provision leaves the
//! reservation pending so neither replay nor a duplicate submission grabs again.

use super::{
    count_user_requests_for_kind_since_tx, find_matching_requests_for_slot_tx,
    map_full_request_row, normalize_requested_seasons, upsert_full_media_request_tx,
    validate_request_override_scope, ApproveRequestOptions, DeleteRequestOutcome, EditRequestInput,
    SubmitRichRequestInput, FULL_REQUEST_SELECT_SQL,
};
use chrono::{DateTime, Utc};
use monarr_core::{MediaKind, MediaRequestRecord, MonarrError, Result};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use monarr_db::Database;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

mod approval;
pub(super) use approval::claim_dispatch;
#[cfg(test)]
mod job_tests;
mod receipts;
pub(super) use receipts::{record_provision_receipt, recover_provision_receipts};

const MAX_KEY_BYTES: usize = 255;

fn db_err(e: monarr_db::rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

/// Watchlist list-and-item authorization rechecked inside the reservation transaction.
#[derive(Debug, Clone)]
pub(super) struct WatchlistPrincipal {
    pub list_id: String,
    pub list_updated_at: DateTime<Utc>,
    pub kind: MediaKind,
    pub scheme: &'static str,
    pub external_id: String,
}

/// Who is charged for and owns a request.
#[derive(Debug, Clone)]
pub(super) enum Principal {
    /// Authenticated account. Owns rows by stable ID. A display label never grants account ownership.
    User {
        id: String,
        updated_at: DateTime<Utc>,
        watchlist: Option<WatchlistPrincipal>,
    },
    /// Token caller without an account. Only rows without an account ID match.
    Label(String),
}

impl Principal {
    fn kind(&self) -> &'static str {
        match self {
            Self::User { .. } => "user",
            Self::Label(_) => "label",
        }
    }

    fn value(&self) -> &str {
        match self {
            Self::User { id, .. } => id,
            Self::Label(label) => label,
        }
    }
}

/// Reject malformed keys instead of silently dropping idempotency.
pub(super) fn validate_key(key: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = key else {
        return Ok(None);
    };
    let key = raw.trim();
    if key.is_empty() || key.len() > MAX_KEY_BYTES || key.chars().any(char::is_control) {
        return Err(MonarrError::Parse(format!(
            "idempotency key must be 1 to {MAX_KEY_BYTES} printable bytes"
        )));
    }
    Ok(Some(key.to_owned()))
}

/// Stable digest of the caller-visible input, normalized the same way the
/// request is. Equal payloads replay, different payloads under one key conflict.
pub(super) fn fingerprint(input: &SubmitRichRequestInput) -> String {
    let text = |v: &Option<String>| {
        v.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let seasons = input
        .season_numbers
        .as_ref()
        .filter(|v| !v.is_empty())
        .map(|v| {
            let mut s = v.clone();
            s.sort_unstable();
            s.dedup();
            s
        });
    let canonical = json!({
        "v": 1,
        "kind": input.kind.as_str(),
        "title": input.title.trim(),
        "year": input.year,
        "tmdb_id": input.tmdb_id,
        "tvdb_id": input.tvdb_id,
        "external_id": text(&input.external_id),
        "season_numbers": seasons,
        "quality_profile": text(&input.quality_profile),
        "root_path": text(&input.root_path),
        "is_4k": input.is_4k,
        "note": text(&input.note),
        "poster_url": text(&input.poster_url),
    });
    hex::encode(Sha256::digest(canonical.to_string().as_bytes()))
}

/// Sliding quota window evaluated inside the reservation transaction.
pub(super) struct QuotaRule {
    /// `None` charges every kind, as the token path always has.
    pub kind: Option<MediaKind>,
    pub since: DateTime<Utc>,
    pub limit: usize,
    pub exhausted: Box<dyn FnOnce(usize) -> String + Send>,
}

/// Duplicate policy, with library evidence gathered before the transaction.
pub(super) enum SlotRule {
    /// Token path rejects any active request on the same slot.
    Labeled,
    /// Account TV path keeps only seasons nobody requested and the library lacks.
    UserTv { library_seasons: Vec<i32> },
    /// Account single-item path rejects active or available duplicates and
    /// a verified library copy, named by its catalog title.
    UserSingle { library_title: Option<String> },
}

pub(super) struct ReservationPlan {
    pub principal: Principal,
    pub key: Option<String>,
    pub fingerprint: String,
    pub quota: Option<QuotaRule>,
    pub slot: SlotRule,
    /// TMDB ID used for slot matching. The token path matches the raw input.
    pub slot_tmdb_id: Option<u64>,
    pub record: MediaRequestRecord,
    /// Whether the record must be provisioned after commit.
    pub provision: bool,
}

pub(super) enum Reserved {
    New(MediaRequestRecord),
    Replay(MediaRequestRecord),
}

pub(super) struct Approved {
    pub record: MediaRequestRecord,
    pub provision: bool,
}

pub(super) enum Settlement {
    Linked {
        catalog_item_id: String,
        expected_updated_at: String,
        expected_catalog_item_id: Option<String>,
    },
    Blocked {
        note: Option<String>,
        expected_updated_at: String,
        expected_catalog_item_id: Option<String>,
    },
}

/// Read-only replay probe. Skips catalog and filesystem work on a retry.
pub(super) async fn replay(
    db: &Database,
    principal: &Principal,
    key: Option<&str>,
    fingerprint: &str,
) -> Result<Option<MediaRequestRecord>> {
    let Some(key) = key.map(str::to_owned) else {
        return Ok(None);
    };
    let principal = principal.clone();
    let fingerprint = fingerprint.to_owned();
    db.with_conn(move |conn| {
        check_principal_tx(conn, &principal)?;
        replay_tx(conn, &principal, &key, &fingerprint)
    })
    .await
}

/// Reserve the request in one immediate transaction.
pub(super) async fn reserve(db: &Database, plan: ReservationPlan) -> Result<Reserved> {
    plan.record.kind.ensure_public_catalog()?;
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let reserved = reserve_tx(&tx, plan)?;
        tx.commit().map_err(db_err)?;
        Ok(reserved)
    })
    .await
}

fn reserve_tx(conn: &Connection, plan: ReservationPlan) -> Result<Reserved> {
    let ReservationPlan {
        principal,
        key,
        fingerprint,
        quota,
        slot,
        slot_tmdb_id,
        mut record,
        provision,
    } = plan;
    check_principal_tx(conn, &principal)?;

    if let Some(key) = key.as_deref() {
        if let Some(existing) = replay_tx(conn, &principal, key, &fingerprint)? {
            return Ok(Reserved::Replay(existing));
        }
    }

    if let Some(rule) = quota {
        let used = charged_requests_tx(conn, &principal, rule.kind, rule.since)?;
        if used >= rule.limit {
            return Err(MonarrError::Policy((rule.exhausted)(used)));
        }
    }

    let matching = find_matching_requests_for_slot_tx(
        conn,
        record.kind,
        &record.title,
        slot_tmdb_id,
        record.external_id.as_deref(),
        record.is_4k,
    )?;
    apply_slot_rule(&mut record, &matching, slot)?;

    upsert_full_media_request_tx(conn, &record)?;
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO request_reservations (
            request_id, principal_kind, principal, idempotency_key, fingerprint,
            provision, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![
            record.id,
            principal.kind(),
            principal.value(),
            key,
            fingerprint,
            if provision { "pending" } else { "none" },
            now,
        ],
    )
    .map_err(db_err)?;
    if record.status == "approved" {
        approval::record(
            conn,
            &record,
            provision,
            approval::Decision::Automatic(&principal),
        )?;
    }
    Ok(Reserved::New(record))
}

/// The caller's record may be stale. Only the stored account decides.
fn check_principal_tx(conn: &Connection, principal: &Principal) -> Result<()> {
    let Principal::User {
        id,
        updated_at,
        watchlist,
    } = principal
    else {
        return Ok(());
    };
    let account: Option<(bool, String)> = conn
        .query_row(
            "SELECT enabled, updated_at FROM users WHERE id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db_err)?;
    match account {
        Some((true, revision)) if revision.parse::<DateTime<Utc>>().ok() == Some(*updated_at) => {}
        _ => {
            return Err(MonarrError::Policy(
                "request account unavailable or changed".into(),
            ));
        }
    }
    if let Some(wl) = watchlist {
        check_watchlist_tx(conn, id, wl)?;
    }
    Ok(())
}

fn check_watchlist_tx(conn: &Connection, user_id: &str, wl: &WatchlistPrincipal) -> Result<()> {
    let list_row: Option<(String, String, i64, i64, String, String)> = conn
        .query_row(
            "SELECT kind, provider, enabled, enable_auto_add, config_json, updated_at
             FROM import_lists
             WHERE id = ?1",
            params![wl.list_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(db_err)?;

    let Some((list_kind, provider, enabled, enable_auto_add, config_json, updated_at_raw)) =
        list_row
    else {
        return Err(MonarrError::Policy(
            "watchlist import list not found".into(),
        ));
    };
    if enabled != 1 {
        return Err(MonarrError::Policy(
            "watchlist import list is disabled".into(),
        ));
    }
    if provider != "plex_watchlist" {
        return Err(MonarrError::Policy(
            "import list provider is not eligible for watchlist requests".into(),
        ));
    }
    if enable_auto_add != 0 {
        return Err(MonarrError::Policy(
            "watchlist import list has auto-add enabled".into(),
        ));
    }
    let eligible_source_scheme = matches!(
        (wl.kind, wl.scheme),
        (MediaKind::Movie, "tmdb") | (MediaKind::Tv, "tvdb")
    );
    if !eligible_source_scheme {
        return Err(MonarrError::Policy(
            "watchlist request kind and scheme are not eligible".into(),
        ));
    }
    if list_kind != wl.kind.as_str() && list_kind != "any" {
        return Err(MonarrError::Policy(
            "watchlist import list kind is not eligible for request".into(),
        ));
    }
    if updated_at_raw.parse::<DateTime<Utc>>().ok() != Some(wl.list_updated_at) {
        return Err(MonarrError::Policy(
            "watchlist import list revision changed".into(),
        ));
    }
    super::watchlist::validate_request_user_id_from_config(&config_json, user_id)?;

    let item_exists: bool = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM import_list_items
                WHERE list_id = ?1
                  AND scheme = ?2
                  AND external_id = ?3
                  AND kind = ?4
            )",
            params![wl.list_id, wl.scheme, wl.external_id, wl.kind.as_str()],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    if !item_exists {
        return Err(MonarrError::Policy(
            "watchlist item is not active on the authorized import list".into(),
        ));
    }
    Ok(())
}

fn replay_tx(
    conn: &Connection,
    principal: &Principal,
    key: &str,
    fingerprint: &str,
) -> Result<Option<MediaRequestRecord>> {
    let found: Option<(String, String)> = conn
        .query_row(
            "SELECT request_id, fingerprint FROM request_reservations
             WHERE principal_kind = ?1 AND principal = ?2 AND idempotency_key = ?3",
            params![principal.kind(), principal.value(), key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db_err)?;
    let Some((request_id, stored)) = found else {
        return Ok(None);
    };
    if stored != fingerprint {
        return Err(MonarrError::Policy(
            "idempotency key was already used for a different request".into(),
        ));
    }
    conn.query_row(
        &format!("{FULL_REQUEST_SELECT_SQL} WHERE id = ?1"),
        params![request_id],
        map_full_request_row,
    )
    .optional()
    .map_err(db_err)?
    .map(Some)
    .ok_or_else(|| {
        MonarrError::NotFound("the request reserved by this idempotency key was removed".into())
    })
}

fn charged_requests_tx(
    conn: &Connection,
    principal: &Principal,
    kind: Option<MediaKind>,
    since: DateTime<Utc>,
) -> Result<usize> {
    match (principal, kind) {
        (Principal::User { id, .. }, Some(kind)) => {
            count_user_requests_for_kind_since_tx(conn, id, kind, since)
        }
        (Principal::User { .. }, None) => Err(MonarrError::Internal(
            "account quota requires a media kind".into(),
        )),
        (Principal::Label(label), _) => {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM media_requests
                     WHERE user_id IS NULL AND requested_by = ?1
                       AND (?2 IS NULL OR kind = ?2)
                       AND created_at >= ?3 AND status != 'declined'
                       AND NOT monarr_restricted_kind(kind)",
                    params![label, kind.map(|k| k.as_str()), since.to_rfc3339()],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            Ok(usize::try_from(count).unwrap_or(0))
        }
    }
}

fn apply_slot_rule(
    record: &mut MediaRequestRecord,
    matching: &[MediaRequestRecord],
    slot: SlotRule,
) -> Result<()> {
    match slot {
        SlotRule::Labeled => {
            if let Some(dup) = matching.iter().find(|r| {
                matches!(
                    r.status.as_str(),
                    "pending" | "approved" | "processing" | "partially_available"
                )
            }) {
                return Err(MonarrError::Policy(format!(
                    "duplicate active request '{}' (status: {})",
                    dup.title, dup.status
                )));
            }
        }
        SlotRule::UserTv { library_seasons } => {
            let mut covered: BTreeSet<i32> = BTreeSet::new();
            for prev in matching {
                if matches!(
                    prev.status.as_str(),
                    "pending" | "approved" | "processing" | "partially_available" | "available"
                ) {
                    if let Some(ref seasons) = prev.season_numbers {
                        covered.extend(seasons.iter().copied());
                    } else if record.season_numbers.is_none() {
                        return Err(MonarrError::Policy(format!(
                            "TV show '{}' already has an active or available request (status: {})",
                            prev.title, prev.status
                        )));
                    }
                    covered.extend(prev.seasons_available.iter().copied());
                }
            }
            covered.extend(library_seasons);
            if let Some(ref wanted) = record.season_numbers {
                let remaining: Vec<i32> = wanted
                    .iter()
                    .copied()
                    .filter(|s| !covered.contains(s))
                    .collect();
                if remaining.is_empty() {
                    return Err(MonarrError::Policy(format!(
                        "all requested seasons for '{}' are already requested or available",
                        record.title
                    )));
                }
                record.season_numbers = Some(remaining);
            } else if !matching
                .iter()
                .all(|r| matches!(r.status.as_str(), "declined" | "failed"))
            {
                return Err(MonarrError::Policy(format!(
                    "duplicate active or available request for '{}'",
                    record.title
                )));
            }
        }
        SlotRule::UserSingle { library_title } => {
            if let Some(prev) = matching.iter().find(|r| {
                matches!(
                    r.status.as_str(),
                    "pending" | "approved" | "processing" | "available"
                )
            }) {
                return Err(MonarrError::Policy(format!(
                    "request for '{}' ({}) already exists with status '{}'",
                    prev.title,
                    if record.is_4k { "4K" } else { "HD" },
                    prev.status
                )));
            }
            if let Some(title) = library_title {
                return Err(MonarrError::Policy(format!(
                    "'{title}' is already available in library"
                )));
            }
        }
    }
    Ok(())
}

/// Record the provisioning outcome once. A blocked outcome downgrades only a
/// request that is still at the expected revision, so a concurrent decision wins.
pub(super) async fn settle(
    db: &Database,
    request_id: &str,
    outcome: Settlement,
) -> Result<MediaRequestRecord> {
    let id = request_id.to_owned();
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let rec = settle_tx(&tx, &id, outcome)?;
        tx.commit().map_err(db_err)?;
        Ok(rec)
    })
    .await
}

pub(super) fn settle_tx(
    tx: &Connection,
    id: &str,
    outcome: Settlement,
) -> Result<MediaRequestRecord> {
    let revision = match &outcome {
        Settlement::Linked {
            expected_updated_at,
            ..
        } => expected_updated_at,
        Settlement::Blocked {
            expected_updated_at,
            ..
        } => expected_updated_at,
    };
    let revision = revision.clone();
    let approved_at = revision
        .parse()
        .map_err(|_| MonarrError::Policy("invalid approval revision".into()))?;
    let now = approval::next_revision(approved_at)?.to_rfc3339();
    let state = match outcome {
        Settlement::Linked {
            catalog_item_id,
            expected_updated_at,
            expected_catalog_item_id,
        } => {
            let current = tx
                .query_row(
                    &format!(
                        "{FULL_REQUEST_SELECT_SQL}
                         WHERE id = ?1
                           AND status = 'approved'
                           AND updated_at = ?2
                           AND catalog_item_id IS ?3
                           AND NOT monarr_restricted_kind(kind)"
                    ),
                    params![id, expected_updated_at, expected_catalog_item_id],
                    map_full_request_row,
                )
                .optional()
                .map_err(db_err)?;
            if current.is_none() {
                if let Some(reused) = receipts::reuse_recovered_link_tx(
                    tx,
                    id,
                    &expected_updated_at,
                    &catalog_item_id,
                    &expected_catalog_item_id,
                )? {
                    return Ok(reused);
                }
                let exists: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM media_requests WHERE id = ?1)",
                        params![id],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                if !exists {
                    return Err(MonarrError::NotFound(format!(
                        "request '{id}' was removed during provisioning"
                    )));
                }
                return Err(MonarrError::Policy(format!(
                    "request '{id}' changed concurrently during provisioning"
                )));
            }
            if let Some(ref current) = current {
                receipts::verify_live_receipt_tx(
                    tx,
                    current,
                    &expected_updated_at,
                    &catalog_item_id,
                )?;
            }
            let updated = tx
                .execute(
                    "UPDATE media_requests
                     SET catalog_item_id = ?2, updated_at = ?3
                     WHERE id = ?1
                       AND status = 'approved'
                       AND updated_at = ?4
                       AND catalog_item_id IS ?5
                       AND NOT monarr_restricted_kind(kind)",
                    params![
                        id,
                        catalog_item_id,
                        now,
                        expected_updated_at,
                        expected_catalog_item_id,
                    ],
                )
                .map_err(db_err)?;
            if updated != 1 {
                return Err(MonarrError::Policy(format!(
                    "request '{id}' changed concurrently during provisioning"
                )));
            }
            let res_updated = tx
                .execute(
                    "UPDATE request_reservations SET provision = 'done', updated_at = ?2
                     WHERE request_id = ?1 AND provision = 'pending'",
                    params![id, now],
                )
                .map_err(db_err)?;
            if res_updated != 1 {
                return Err(MonarrError::Policy(format!(
                    "request '{id}' reservation changed concurrently during provisioning"
                )));
            }
            "linked"
        }
        Settlement::Blocked {
            note,
            expected_updated_at,
            expected_catalog_item_id,
        } => {
            // A stale exclusion must not make an ambiguous request retryable.
            let updated = tx
                .execute(
                    "UPDATE media_requests
                 SET status = 'pending', media_status = 'pending', approved_by = NULL,
                     note = ?2, updated_at = ?3,
                     (quality_profile,root_path) = (SELECT prior_profile,prior_root
                      FROM request_approvals WHERE request_id=?1 AND revision=?4 AND state='dispatched')
                 WHERE id = ?1 AND status = 'approved' AND updated_at = ?4
                   AND catalog_item_id IS ?5 AND NOT monarr_restricted_kind(kind)",
                    params![id, note, now, expected_updated_at, expected_catalog_item_id],
                )
                .map_err(db_err)?;
            if updated != 1 {
                let exists: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM media_requests WHERE id = ?1)",
                        params![id],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                if !exists {
                    return Err(MonarrError::NotFound(format!(
                        "request '{id}' was removed during provisioning"
                    )));
                }
                return Err(MonarrError::Policy(format!(
                    "request '{id}' changed concurrently during exclusion"
                )));
            }
            if tx
                .execute(
                    "UPDATE request_reservations SET provision = 'blocked', updated_at = ?2
                 WHERE request_id = ?1 AND provision = 'pending'",
                    params![id, now],
                )
                .map_err(db_err)?
                != 1
            {
                return Err(MonarrError::Policy(format!(
                    "request '{id}' changed concurrently during exclusion"
                )));
            }
            "blocked"
        }
    };
    if tx
        .execute(
            "UPDATE request_approvals SET state=?3,updated_at=?4,prior_profile=NULL,prior_root=NULL
         WHERE request_id=?1 AND revision=?2 AND state='dispatched'",
            params![id, revision, state, now],
        )
        .map_err(db_err)?
        != 1
    {
        return Err(MonarrError::Policy(
            "request has no matching dispatch".into(),
        ));
    }
    tx.query_row(
        &format!("{FULL_REQUEST_SELECT_SQL} WHERE id = ?1"),
        params![id],
        map_full_request_row,
    )
    .optional()
    .map_err(db_err)?
    .ok_or_else(|| MonarrError::NotFound(format!("request '{id}' was removed during provisioning")))
}

/// Commit a manual approval and claim its provisioning slot in one immediate
/// transaction, checking the stored request revision and 0053 reservation state.
pub(super) async fn approve(
    db: &Database,
    request_id: &str,
    opts: ApproveRequestOptions,
    has_custom_provisioner: bool,
) -> Result<Approved> {
    let id = request_id.to_owned();
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let approved = approve_tx(&tx, &id, opts, has_custom_provisioner)?;
        tx.commit().map_err(db_err)?;
        Ok(approved)
    })
    .await
}

/// Commit a manual decline in one immediate transaction, checking the stored
/// request revision and reservation state so it cannot overwrite an active
/// approval, provisioning, fulfillment, or removed row.
pub(super) async fn decline(
    db: &Database,
    request_id: &str,
    reason: Option<&str>,
) -> Result<MediaRequestRecord> {
    let id = request_id.to_owned();
    let reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let declined = decline_tx(&tx, &id, reason)?;
        tx.commit().map_err(db_err)?;
        Ok(declined)
    })
    .await
}

fn load_pending_for_moderation_tx(
    conn: &Connection,
    request_id: &str,
    action: &str,
) -> Result<(MediaRequestRecord, String, Option<String>)> {
    let req = conn
        .query_row(
            &format!("{FULL_REQUEST_SELECT_SQL} WHERE id = ?1"),
            params![request_id],
            map_full_request_row,
        )
        .optional()
        .map_err(db_err)?
        .ok_or_else(|| MonarrError::NotFound(format!("request '{request_id}' not found")))?;

    if req.status != "pending" {
        return Err(MonarrError::Policy(format!(
            "request '{}' cannot be {action} from status '{}'",
            req.id, req.status
        )));
    }

    let expected_updated_at: String = conn
        .query_row(
            "SELECT updated_at FROM media_requests
             WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
            params![request_id],
            |r| r.get(0),
        )
        .map_err(db_err)?;

    let existing_res: Option<String> = conn
        .query_row(
            "SELECT provision FROM request_reservations WHERE request_id = ?1",
            params![request_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;

    Ok((req, expected_updated_at, existing_res))
}

fn approve_tx(
    conn: &Connection,
    request_id: &str,
    opts: ApproveRequestOptions,
    has_custom_provisioner: bool,
) -> Result<Approved> {
    let (mut req, expected_updated_at, existing_res) =
        load_pending_for_moderation_tx(conn, request_id, "approved")?;

    if opts.expected_revision.is_some_and(|v| v != req.updated_at) {
        return Err(MonarrError::Policy("request changed since review".into()));
    }
    let previous = req.clone();
    match existing_res.as_deref() {
        None | Some("none") => {}
        Some("blocked") if opts.override_exclusion => {}
        Some("blocked") => {
            return Err(MonarrError::Policy(
                "blocked by import exclusion; pass override_exclusion=true to approve".into(),
            ));
        }
        Some(state) => {
            return Err(MonarrError::Policy(format!(
                "request '{}' already has provisioning state '{state}'",
                req.id
            )));
        }
    }

    if let Some(qp) = opts
        .quality_profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req.quality_profile = Some(qp.to_string());
    }
    if let Some(rp) = opts
        .root_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req.root_path = Some(rp.to_string());
    }

    let provision = req.catalog_item_id.is_none()
        || opts.override_exclusion
        || ((req.kind == MediaKind::Tv || req.is_4k) && has_custom_provisioner);

    let now = approval::next_revision(req.updated_at)?;
    let now_s = now.to_rfc3339();
    req.status = "approved".to_string();
    req.media_status = "processing".to_string();
    req.approved_by = opts
        .moderator_user_id
        .as_deref()
        .or(opts.approved_by.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| Some("admin".to_string()));
    req.declined_reason = None;
    req.updated_at = now;

    let updated = conn
        .execute(
            "UPDATE media_requests
             SET status = ?3,
                 media_status = ?4,
                 approved_by = ?5,
                 declined_reason = NULL,
                 quality_profile = ?6,
                 root_path = ?7,
                 updated_at = ?8
             WHERE id = ?1 AND status = 'pending' AND updated_at = ?2
               AND NOT monarr_restricted_kind(kind)",
            params![
                req.id,
                expected_updated_at,
                req.status,
                req.media_status,
                req.approved_by,
                req.quality_profile,
                req.root_path,
                now_s,
            ],
        )
        .map_err(db_err)?;
    if updated != 1 {
        return Err(MonarrError::Policy(format!(
            "request '{}' changed concurrently before approval",
            req.id
        )));
    }

    let target_provision = if provision { "pending" } else { "none" };
    if existing_res.is_some() {
        let res_updated = conn
            .execute(
                "UPDATE request_reservations
                 SET provision = ?2, updated_at = ?3
                 WHERE request_id = ?1 AND provision IN ('none', 'blocked')",
                params![req.id, target_provision, now_s],
            )
            .map_err(db_err)?;
        if res_updated != 1 {
            return Err(MonarrError::Policy(format!(
                "request '{}' reservation changed concurrently before approval",
                req.id
            )));
        }
    } else {
        // Preserve old or synthetic records' ownership without assigning an account.
        let (principal_kind, principal) = match req
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(uid) => ("user", uid),
            None => ("label", req.requested_by.as_str()),
        };
        conn.execute(
            "INSERT INTO request_reservations (
                request_id, principal_kind, principal, idempotency_key, fingerprint,
                provision, created_at, updated_at
             ) VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?6)",
            params![
                req.id,
                principal_kind,
                principal,
                format!("manual-approve:{}", req.id),
                target_provision,
                now_s,
            ],
        )
        .map_err(db_err)?;
    }

    approval::record(
        conn,
        &req,
        provision,
        approval::Decision::Manual {
            options: &opts,
            previous: &previous,
            prior_provision: existing_res.as_deref(),
        },
    )?;
    Ok(Approved {
        record: req,
        provision,
    })
}

fn decline_tx(
    conn: &Connection,
    request_id: &str,
    reason: Option<String>,
) -> Result<MediaRequestRecord> {
    let (mut req, expected_updated_at, existing_res) =
        load_pending_for_moderation_tx(conn, request_id, "declined")?;

    match existing_res.as_deref() {
        None | Some("none") | Some("blocked") => {}
        Some(state) => {
            return Err(MonarrError::Policy(format!(
                "request '{}' already has provisioning state '{state}'",
                req.id
            )));
        }
    }

    let now = Utc::now();
    let now_s = now.to_rfc3339();
    req.status = "declined".to_string();
    req.media_status = "declined".to_string();
    req.declined_reason = reason;
    req.updated_at = now;

    let updated = conn
        .execute(
            "UPDATE media_requests
             SET status = 'declined',
                 media_status = 'declined',
                 declined_reason = ?3,
                 updated_at = ?4
             WHERE id = ?1 AND status = 'pending' AND updated_at = ?2
               AND NOT monarr_restricted_kind(kind)",
            params![req.id, expected_updated_at, req.declined_reason, now_s],
        )
        .map_err(db_err)?;
    if updated != 1 {
        return Err(MonarrError::Policy(format!(
            "request '{}' changed concurrently before decline",
            req.id
        )));
    }

    if existing_res.is_some() {
        let res_updated = conn
            .execute(
                "UPDATE request_reservations
                 SET provision = 'none', updated_at = ?2
                 WHERE request_id = ?1 AND provision IN ('none', 'blocked')",
                params![req.id, now_s],
            )
            .map_err(db_err)?;
        if res_updated != 1 {
            return Err(MonarrError::Policy(format!(
                "request '{}' reservation changed concurrently before decline",
                req.id
            )));
        }
    }

    Ok(req)
}

/// Mark a request failed in one immediate transaction, checking the stored
/// request revision, status, and reservation state so it cannot clobber a
/// declined, fulfilled, failed, or in-flight/ambiguous-dispatch request.
pub(super) async fn mark_failed(
    db: &Database,
    request_id: &str,
    reason: Option<&str>,
) -> Result<MediaRequestRecord> {
    let id = request_id.to_owned();
    let reason = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let failed = mark_failed_tx(&tx, &id, reason)?;
        tx.commit().map_err(db_err)?;
        Ok(failed)
    })
    .await
}

fn mark_failed_tx(
    conn: &Connection,
    request_id: &str,
    reason: Option<String>,
) -> Result<MediaRequestRecord> {
    let mut req = conn
        .query_row(
            &format!("{FULL_REQUEST_SELECT_SQL} WHERE id = ?1"),
            params![request_id],
            map_full_request_row,
        )
        .optional()
        .map_err(db_err)?
        .ok_or_else(|| MonarrError::NotFound(format!("request '{request_id}' not found")))?;

    if !matches!(req.status.as_str(), "pending" | "approved" | "processing") {
        return Err(MonarrError::Policy(format!(
            "request '{}' cannot be marked failed from status '{}'",
            req.id, req.status
        )));
    }

    let expected_updated_at: String = conn
        .query_row(
            "SELECT updated_at FROM media_requests
             WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
            params![request_id],
            |r| r.get(0),
        )
        .map_err(db_err)?;

    let existing_res: Option<String> = conn
        .query_row(
            "SELECT provision FROM request_reservations WHERE request_id = ?1",
            params![request_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;

    if existing_res.as_deref() == Some("pending") {
        return Err(MonarrError::Policy(format!(
            "request '{}' has pending provisioning state",
            req.id
        )));
    }

    let previous_status = req.status.clone();
    let now = Utc::now();
    let now_s = now.to_rfc3339();
    req.status = "failed".to_string();
    req.media_status = "failed".to_string();
    req.declined_reason = reason;
    req.updated_at = now;

    let updated = conn
        .execute(
            "UPDATE media_requests
             SET status = 'failed',
                 media_status = 'failed',
                 declined_reason = ?3,
                 updated_at = ?4
             WHERE id = ?1
               AND status = ?5
               AND updated_at = ?2
               AND NOT monarr_restricted_kind(kind)
               AND NOT EXISTS (
                   SELECT 1 FROM request_reservations
                   WHERE request_id = ?1 AND provision = 'pending'
               )",
            params![
                req.id,
                expected_updated_at,
                req.declined_reason,
                now_s,
                previous_status,
            ],
        )
        .map_err(db_err)?;
    if updated != 1 {
        return Err(MonarrError::Policy(format!(
            "request '{}' changed concurrently before failure",
            req.id
        )));
    }

    if let Some(state) = existing_res.as_deref() {
        if state != "done" {
            let res_updated = conn
                .execute(
                    "UPDATE request_reservations
                     SET provision = 'none', updated_at = ?2
                     WHERE request_id = ?1 AND provision = ?3",
                    params![req.id, now_s, state],
                )
                .map_err(db_err)?;
            if res_updated != 1 {
                return Err(MonarrError::Policy(format!(
                    "request '{}' reservation changed concurrently before failure",
                    req.id
                )));
            }
        }
    }

    Ok(req)
}

/// Edit a pending request with optimistic `expected_revision` CAS, scope validation,
/// and 4K/HD slot conflict checking.
pub(super) async fn edit_pending(
    db: &Database,
    request_id: &str,
    input: EditRequestInput,
) -> Result<MediaRequestRecord> {
    let id = request_id.to_owned();
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let updated = edit_pending_tx(&tx, &id, input)?;
        tx.commit().map_err(db_err)?;
        Ok(updated)
    })
    .await
}

fn edit_pending_tx(
    conn: &Connection,
    request_id: &str,
    input: EditRequestInput,
) -> Result<MediaRequestRecord> {
    let (mut req, expected_updated_at, existing_res) =
        load_pending_for_moderation_tx(conn, request_id, "edited")?;

    if input.expected_revision != req.updated_at {
        return Err(MonarrError::Policy("request changed since review".into()));
    }
    match existing_res.as_deref() {
        None | Some("none") | Some("blocked") => {}
        Some(state) => {
            return Err(MonarrError::Policy(format!(
                "request '{}' cannot be edited while provisioning state is '{state}'",
                req.id
            )));
        }
    }

    if !input.is_privileged_editor {
        let editor_uid = input
            .editor_user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if editor_uid.is_none() || editor_uid != req.user_id.as_deref() {
            return Err(MonarrError::Policy(
                "only the request owner or a moderator can edit a pending request".into(),
            ));
        }
    }

    let candidate_profile = input
        .quality_profile
        .as_ref()
        .and_then(|opt| opt.as_deref());
    let candidate_root = input.root_path.as_ref().and_then(|opt| opt.as_deref());
    validate_request_override_scope(
        input.is_privileged_editor,
        candidate_profile,
        candidate_root,
    )?;

    let mut slot_changed = false;
    if let Some(target_4k) = input.is_4k {
        if target_4k && !req.is_4k && !input.is_privileged_editor {
            let uid = req.user_id.as_deref().ok_or_else(|| {
                MonarrError::Policy("4K requests require an enabled account".into())
            })?;
            let allowed_4k: Option<(i64, i64, String, Option<String>)> = conn
                .query_row(
                    "SELECT enabled, allow_4k_requests, role, notify_prefs_json FROM users WHERE id = ?1",
                    params![uid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(db_err)?;
            let can_4k = match allowed_4k {
                Some((1, allow_4k, ref role_s, ref prefs_s)) => {
                    let role = super::auth::UserRole::parse(role_s);
                    let bits = prefs_s
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                        .and_then(|v| v.get("permissions").and_then(serde_json::Value::as_u64))
                        .and_then(|n| u32::try_from(n).ok())
                        .map(super::auth::PermissionFlags::from_bits);
                    let perms = bits
                        .unwrap_or_else(|| super::auth::PermissionFlags::default_for_role(role));
                    role != super::auth::UserRole::Viewer
                        && (role == super::auth::UserRole::Admin
                            || perms.has_raw_bit(super::auth::Permission::Admin)
                            || allow_4k == 1
                            || perms.contains(super::auth::Permission::Request4k))
                }
                _ => false,
            };
            if !can_4k {
                return Err(MonarrError::Policy(
                    "4K requests are not enabled for this account".into(),
                ));
            }
        }
        if req.is_4k != target_4k {
            req.is_4k = target_4k;
            slot_changed = true;
        }
    }

    if let Some(seasons_patch) = input.season_numbers {
        let normalized = normalize_requested_seasons(req.kind, seasons_patch)?;
        if req.season_numbers != normalized {
            req.season_numbers = normalized;
            slot_changed = true;
        }
    }

    if let Some(qp_patch) = input.quality_profile {
        req.quality_profile = qp_patch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
    }
    if let Some(rp_patch) = input.root_path {
        req.root_path = rp_patch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
    }
    if let Some(note_patch) = input.note {
        req.note = note_patch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
    }

    if slot_changed {
        let matching: Vec<MediaRequestRecord> = find_matching_requests_for_slot_tx(
            conn,
            req.kind,
            &req.title,
            req.tmdb_id,
            req.external_id.as_deref(),
            req.is_4k,
        )?
        .into_iter()
        .filter(|m| m.id != req.id)
        .collect();
        let (library_title, library_seasons) = if let Some(cid) = req.catalog_item_id.as_deref() {
            if req.kind == MediaKind::Tv {
                let mut stmt = conn
                    .prepare(
                        "SELECT DISTINCT s.index_number
                         FROM catalog_nodes n
                         JOIN catalog_nodes s ON s.id = n.parent_node_id
                         WHERE n.catalog_item_id = ?1
                           AND n.node_kind = 'episode'
                           AND lower(n.status) = 'available'
                           AND s.index_number IS NOT NULL
                           AND s.index_number > 0
                         ORDER BY s.index_number ASC",
                    )
                    .map_err(db_err)?;
                let seasons: Vec<i32> = stmt
                    .query_map(params![cid], |r| r.get::<_, i64>(0))
                    .map_err(db_err)?
                    .flatten()
                    .filter_map(|v| i32::try_from(v).ok())
                    .collect();
                (None, seasons)
            } else {
                let has_matching_file: bool = conn
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM media_files
                            WHERE catalog_item_id = ?1 AND superseded = 0
                              AND (?2 = 0 OR lower(quality_label) LIKE '%2160%' OR lower(quality_label) LIKE '%4k%')
                        )",
                        params![cid, i64::from(req.is_4k)],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                let title_opt = if has_matching_file {
                    Some(req.title.clone())
                } else {
                    None
                };
                (title_opt, Vec::new())
            }
        } else {
            (None, Vec::new())
        };
        let rule = if req.kind == MediaKind::Tv {
            SlotRule::UserTv { library_seasons }
        } else {
            SlotRule::UserSingle { library_title }
        };
        apply_slot_rule(&mut req, &matching, rule)?;
    }

    let now = approval::next_revision(req.updated_at)?;
    let now_s = now.to_rfc3339();
    let seasons_json = req.season_numbers.as_ref().map(|v| json!(v).to_string());
    req.updated_at = now;

    let changed = conn
        .execute(
            "UPDATE media_requests
             SET is_4k = ?3,
                 season_numbers_json = ?4,
                 quality_profile = ?5,
                 root_path = ?6,
                 note = ?7,
                 updated_at = ?8
             WHERE id = ?1 AND status = 'pending' AND updated_at = ?2
               AND NOT monarr_restricted_kind(kind)",
            params![
                req.id,
                expected_updated_at,
                i64::from(req.is_4k),
                seasons_json,
                req.quality_profile,
                req.root_path,
                req.note,
                now_s,
            ],
        )
        .map_err(db_err)?;
    if changed != 1 {
        return Err(MonarrError::Policy(format!(
            "request '{}' changed concurrently before edit",
            req.id
        )));
    }
    Ok(req)
}

/// Transition a `failed` request back into `approved` with a fresh dispatch reservation
/// and audit record in one immediate transaction.
pub(super) async fn retry_failed(
    db: &Database,
    request_id: &str,
    opts: ApproveRequestOptions,
) -> Result<Approved> {
    let id = request_id.to_owned();
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let approved = retry_failed_tx(&tx, &id, opts)?;
        tx.commit().map_err(db_err)?;
        Ok(approved)
    })
    .await
}

fn retry_failed_tx(
    conn: &Connection,
    request_id: &str,
    opts: ApproveRequestOptions,
) -> Result<Approved> {
    let mut req = conn
        .query_row(
            &format!("{FULL_REQUEST_SELECT_SQL} WHERE id = ?1"),
            params![request_id],
            map_full_request_row,
        )
        .optional()
        .map_err(db_err)?
        .ok_or_else(|| MonarrError::NotFound(format!("request '{request_id}' not found")))?;

    if req.status != "failed" {
        return Err(MonarrError::Policy(format!(
            "request '{}' cannot be retried from status '{}'",
            req.id, req.status
        )));
    }
    if opts.expected_revision.is_some_and(|v| v != req.updated_at) {
        return Err(MonarrError::Policy("request changed since review".into()));
    }

    let expected_updated_at: String = conn
        .query_row(
            "SELECT updated_at FROM media_requests
             WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
            params![request_id],
            |r| r.get(0),
        )
        .map_err(db_err)?;

    let existing_res: Option<String> = conn
        .query_row(
            "SELECT provision FROM request_reservations WHERE request_id = ?1",
            params![request_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;

    if existing_res.as_deref() == Some("pending") {
        return Err(MonarrError::Policy(format!(
            "request '{}' already has pending provisioning state",
            req.id
        )));
    }

    // AS-60: Re-check blocklist (unless override_exclusion) and duplicate active requests before retry.
    if !opts.override_exclusion {
        if let Some(tid) = req.tmdb_id {
            let bl_raw: Option<String> = conn
                .query_row(
                    "SELECT value_json FROM kv_settings WHERE key = 'seerr.blocklist.v1'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            let is_blocked = bl_raw
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| {
                    v.get("items")
                        .and_then(serde_json::Value::as_array)
                        .cloned()
                })
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        item.get("tmdbId").and_then(serde_json::Value::as_u64) == Some(tid)
                            && item
                                .get("mediaType")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|mt| mt.eq_ignore_ascii_case(req.kind.as_str()))
                    })
                });
            if is_blocked {
                return Err(MonarrError::Policy(
                    "requested media is blocklisted; pass override_exclusion=true to retry".into(),
                ));
            }
        }
    }
    let matching_active: Vec<MediaRequestRecord> = find_matching_requests_for_slot_tx(
        conn,
        req.kind,
        &req.title,
        req.tmdb_id,
        req.external_id.as_deref(),
        req.is_4k,
    )?
    .into_iter()
    .filter(|m| m.id != req.id && !matches!(m.status.as_str(), "declined" | "failed"))
    .collect();
    if !matching_active.is_empty() {
        let rule = if req.kind == MediaKind::Tv {
            SlotRule::UserTv {
                library_seasons: Vec::new(),
            }
        } else {
            SlotRule::UserSingle {
                library_title: None,
            }
        };
        apply_slot_rule(&mut req, &matching_active, rule)?;
    }

    let previous = req.clone();
    if let Some(qp) = opts
        .quality_profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req.quality_profile = Some(qp.to_string());
    }
    if let Some(rp) = opts
        .root_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req.root_path = Some(rp.to_string());
    }

    let now = approval::next_revision(req.updated_at)?;
    let now_s = now.to_rfc3339();
    req.status = "approved".to_string();
    req.media_status = "processing".to_string();
    req.approved_by = opts
        .moderator_user_id
        .as_deref()
        .or(opts.approved_by.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| Some("admin".to_string()));
    req.declined_reason = None;
    req.updated_at = now;

    let updated = conn
        .execute(
            "UPDATE media_requests
             SET status = 'approved',
                 media_status = 'processing',
                 approved_by = ?3,
                 declined_reason = NULL,
                 quality_profile = ?4,
                 root_path = ?5,
                 updated_at = ?6
             WHERE id = ?1 AND status = 'failed' AND updated_at = ?2
               AND NOT monarr_restricted_kind(kind)",
            params![
                req.id,
                expected_updated_at,
                req.approved_by,
                req.quality_profile,
                req.root_path,
                now_s,
            ],
        )
        .map_err(db_err)?;
    if updated != 1 {
        return Err(MonarrError::Policy(format!(
            "request '{}' changed concurrently before retry",
            req.id
        )));
    }

    if existing_res.is_some() {
        let res_updated = conn
            .execute(
                "UPDATE request_reservations
                 SET provision = 'pending', updated_at = ?2
                 WHERE request_id = ?1 AND provision != 'pending'",
                params![req.id, now_s],
            )
            .map_err(db_err)?;
        if res_updated != 1 {
            return Err(MonarrError::Policy(format!(
                "request '{}' reservation changed concurrently before retry",
                req.id
            )));
        }
    } else {
        let (principal_kind, principal) = match req
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(uid) => ("user", uid),
            None => ("label", req.requested_by.as_str()),
        };
        conn.execute(
            "INSERT INTO request_reservations (
                request_id, principal_kind, principal, idempotency_key, fingerprint,
                provision, created_at, updated_at
             ) VALUES (?1, ?2, ?3, NULL, ?4, 'pending', ?5, ?5)",
            params![
                req.id,
                principal_kind,
                principal,
                format!("retry-approve:{}", req.id),
                now_s,
            ],
        )
        .map_err(db_err)?;
    }

    let prior_provision = match existing_res.as_deref() {
        Some("blocked") => Some("blocked"),
        _ => Some("none"),
    };
    approval::record(
        conn,
        &req,
        true,
        approval::Decision::Manual {
            options: &opts,
            previous: &previous,
            prior_provision,
        },
    )?;

    Ok(Approved {
        record: req,
        provision: true,
    })
}

/// Delete a request while preserving any downstream provisioning job (`protocol`,
/// `instance_id`, `info_hash`) still referenced by another request.
pub(super) async fn delete_preserving_shared_jobs(
    db: &Database,
    request_id: &str,
) -> Result<DeleteRequestOutcome> {
    let id = request_id.to_owned();
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;

        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM media_requests WHERE id = ?1 AND NOT monarr_restricted_kind(kind))",
                params![id],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if !exists {
            return Ok(DeleteRequestOutcome {
                deleted: false,
                preserved_shared_jobs: Vec::new(),
                releasable_jobs: Vec::new(),
            });
        }

        let mut stmt = tx
            .prepare(
                "SELECT protocol, instance_id, info_hash
                 FROM request_provision_jobs
                 WHERE request_id = ?1",
            )
            .map_err(db_err)?;
        let jobs: Vec<(String, String, String)> = stmt
            .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(db_err)?
            .collect::<monarr_db::rusqlite::Result<Vec<_>>>()
            .map_err(db_err)?;
        drop(stmt);

        let mut preserved_shared_jobs = Vec::new();
        let mut releasable_jobs = Vec::new();
        for (protocol, instance_id, info_hash) in jobs {
            let shared: bool = tx
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM request_provision_jobs
                        WHERE request_id != ?1
                          AND protocol = ?2
                          AND instance_id = ?3
                          AND info_hash = ?4
                    )",
                    params![id, protocol, instance_id, info_hash],
                    |r| r.get(0),
                )
                .map_err(db_err)?;
            let job_key = format!("{protocol}:{instance_id}:{info_hash}");
            if shared {
                if !preserved_shared_jobs.contains(&job_key) {
                    preserved_shared_jobs.push(job_key);
                }
            } else if !releasable_jobs.contains(&job_key) {
                releasable_jobs.push(job_key);
            }
        }

        // Remove only this request's provision-job bindings and media_requests row;
        // preserve sibling requests' shared jobs, approval audit trail, and idempotency reservation.
        tx.execute(
            "DELETE FROM request_provision_jobs WHERE request_id = ?1",
            params![id],
        )
        .map_err(db_err)?;
        let deleted = tx
            .execute(
                "DELETE FROM media_requests WHERE id = ?1 AND NOT monarr_restricted_kind(kind)",
                params![id],
            )
            .map_err(db_err)?
            > 0;

        tx.commit().map_err(db_err)?;
        Ok(DeleteRequestOutcome {
            deleted,
            preserved_shared_jobs,
            releasable_jobs,
        })
    })
    .await
}
