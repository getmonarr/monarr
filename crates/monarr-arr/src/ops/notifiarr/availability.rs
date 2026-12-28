use super::{DurableEffectClaim, NotificationsEngine, ResolvedChannel};
use chrono::{DateTime, Utc};
use monarr_core::{MediaKind, MonarrError, MonarrEvent, Result};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::Semaphore;
use tracing::warn;

fn db_error(e: monarr_db::rusqlite::Error) -> MonarrError {
    MonarrError::Database(e.to_string())
}

async fn due_availability_effects(db: &Database) -> Result<Vec<String>> {
    db.with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id FROM request_availability_effects
                 WHERE state = 'pending' AND next_attempt <= unixepoch()
                 ORDER BY next_attempt, id LIMIT 16",
            )
            .map_err(db_error)?;
        let rows = stmt.query_map([], |r| r.get(0)).map_err(db_error)?;
        rows.collect::<monarr_db::rusqlite::Result<Vec<_>>>()
            .map_err(db_error)
    })
    .await
}

pub(super) fn availability_owner_digest(
    user_id: Option<&str>,
    requested_by: &str,
    created_at: DateTime<Utc>,
) -> Result<[u8; 32]> {
    let key = serde_json::to_vec(&(
        "availability-owner-v1",
        user_id,
        requested_by,
        created_at.timestamp(),
        created_at.timestamp_subsec_nanos(),
    ))
    .map_err(|e| MonarrError::Internal(e.to_string()))?;
    Ok(Sha256::digest(key).into())
}

pub(super) fn query_eligible_availability_event(
    conn: &monarr_db::rusqlite::Connection,
    id: &str,
    require_policy_digest: bool,
) -> Result<Option<MonarrEvent>> {
    let row = conn
        .query_row(
            "SELECT mr.id, mr.kind, mr.title, mr.status, mr.requested_by, mr.updated_at,
                    mr.user_id, mr.created_at, e.owner_digest
             FROM request_availability_effects e
             JOIN media_requests mr ON mr.id = e.request_id
                AND mr.updated_at = e.revision
                AND mr.status = e.status
                AND mr.catalog_item_id = e.catalog_item_id
                AND mr.kind = e.kind
                AND mr.is_4k = e.is_4k
                AND mr.season_numbers_json IS e.season_numbers_json
             JOIN catalog_items c ON c.id = mr.catalog_item_id AND c.kind = mr.kind
             WHERE e.id = ?1
               AND e.state = 'pending'
               AND (?2 = 0 OR e.policy_digest IS NOT NULL)
               AND NOT monarr_restricted_kind(mr.kind)
               AND mr.status IN ('approved', 'processing', 'partially_available', 'available')
               AND (
                   mr.user_id IS NULL
                   OR EXISTS (
                       SELECT 1 FROM users u
                       WHERE u.id = mr.user_id AND u.enabled = 1
                   )
               )
               AND NOT EXISTS (
                   SELECT 1 FROM request_reservations rr
                   WHERE rr.request_id = mr.id AND rr.provision IN ('pending', 'blocked')
               )",
            params![id, i64::from(require_policy_digest)],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, Vec<u8>>(8)?,
                ))
            },
        )
        .optional()
        .map_err(db_error)?;
    let Some((
        request_id,
        kind_raw,
        title,
        status,
        requested_by,
        updated_at_raw,
        user_id,
        created_at_raw,
        owner_digest_raw,
    )) = row
    else {
        return Ok(None);
    };
    let Some(kind) = MediaKind::parse(&kind_raw).filter(|k| !k.is_restricted()) else {
        return Ok(None);
    };
    let Ok(at) = DateTime::parse_from_rfc3339(&updated_at_raw).map(|d| d.with_timezone(&Utc))
    else {
        return Ok(None);
    };
    let Ok(created_at) =
        DateTime::parse_from_rfc3339(&created_at_raw).map(|d| d.with_timezone(&Utc))
    else {
        return Ok(None);
    };
    let Ok(expected_digest): std::result::Result<[u8; 32], _> = owner_digest_raw.try_into() else {
        return Ok(None);
    };
    if availability_owner_digest(user_id.as_deref(), &requested_by, created_at)? != expected_digest
    {
        return Ok(None);
    }
    if let Some(ref uid) = user_id {
        if is_external_account_revoked_tx(conn, uid)? {
            return Ok(None);
        }
    }
    Ok(Some(MonarrEvent::MediaRequestUpdated {
        request_id,
        kind,
        title,
        status,
        requested_by,
        actor: Some("availability_sync".to_string()),
        reason: None,
        at,
    }))
}

#[derive(Debug, Clone)]
struct RecipientSnapshot {
    user_id: Option<String>,
    enabled: bool,
    revoked: bool,
    email: Option<String>,
    notify_prefs: Value,
    canonical_digest: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RecipientChannelCheck {
    Eligible,
    SuppressedOptOut(&'static str),
    Revoked(&'static str),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct AvailabilityRecipientOutcome {
    recipient_user_id: Option<String>,
    channel_id: String,
    channel_kind: String,
    route: String,
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    updated_at: String,
}

fn recipient_ledger_kv_key(effect_id: &str) -> String {
    format!("notifiarr.availability.recipients.{effect_id}")
}

fn canonicalize_json_for_digest(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> = map
                .iter()
                .map(|(k, val)| (k.clone(), canonicalize_json_for_digest(val)))
                .collect();
            let mut out = serde_json::Map::new();
            for (k, val) in sorted {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_json_for_digest).collect()),
        other => other.clone(),
    }
}

fn is_external_account_revoked_tx(
    conn: &monarr_db::rusqlite::Connection,
    user_id: &str,
) -> Result<bool> {
    let row: Option<(i64, String, bool, Option<String>)> = conn
        .query_row(
            "SELECT enabled, COALESCE(auth_provider, 'local'), password_hash IS NOT NULL, plex_user_id
             FROM users WHERE id = ?1",
            params![user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(db_error)?;
    let Some((enabled, auth_provider, has_password, plex_user_id)) = row else {
        return Ok(true);
    };
    if enabled != 1 {
        return Ok(true);
    }
    if !has_password && !auth_provider.eq_ignore_ascii_case("local") {
        let has_native_plex = (auth_provider.eq_ignore_ascii_case("plex")
            || auth_provider.eq_ignore_ascii_case("both"))
            && plex_user_id
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        if has_native_plex {
            return Ok(false);
        }
        let ext_key = format!("seerr.user_ext_ids.v1.{user_id}");
        let raw_ext: Option<String> = conn
            .query_row(
                "SELECT value_json FROM kv_settings WHERE key = ?1",
                params![ext_key],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_error)?;
        let active_bindings = raw_ext
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.as_array().map(|a| !a.is_empty()))
            .unwrap_or(false);
        return Ok(!active_bindings);
    }
    Ok(false)
}

fn load_recipient_snapshot_tx(
    conn: &monarr_db::rusqlite::Connection,
    effect_id: &str,
) -> Result<Option<RecipientSnapshot>> {
    let user_id_opt: Option<Option<String>> = conn
        .query_row(
            "SELECT mr.user_id
             FROM request_availability_effects e
             JOIN media_requests mr ON mr.id = e.request_id
             WHERE e.id = ?1",
            params![effect_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let Some(user_id) = user_id_opt else {
        return Ok(None);
    };

    let (enabled, revoked, email, notify_prefs) = match user_id {
        None => (true, false, None, json!({})),
        Some(ref uid) => {
            let urow: Option<(i64, Option<String>, String)> = conn
                .query_row(
                    "SELECT enabled, email, COALESCE(notify_prefs_json, '{}')
                     FROM users WHERE id = ?1",
                    params![uid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(db_error)?;
            let Some((enabled_i, email, prefs_raw)) = urow else {
                let digest: [u8; 32] = Sha256::digest(format!("revoked:{uid}").as_bytes()).into();
                return Ok(Some(RecipientSnapshot {
                    user_id: Some(uid.clone()),
                    enabled: false,
                    revoked: true,
                    email: None,
                    notify_prefs: json!({}),
                    canonical_digest: digest,
                }));
            };
            let ext_revoked = is_external_account_revoked_tx(conn, uid)?;
            let enabled = enabled_i == 1;
            let revoked = !enabled || ext_revoked;
            let prefs = serde_json::from_str::<Value>(&prefs_raw).unwrap_or_else(|_| json!({}));
            (enabled, revoked, email, prefs)
        }
    };

    let canon_prefs = canonicalize_json_for_digest(&notify_prefs);
    let digest_bytes = serde_json::to_vec(&(
        "availability-recipient-v1",
        &user_id,
        enabled,
        revoked,
        &email,
        &canon_prefs,
    ))
    .map_err(|e| MonarrError::Internal(e.to_string()))?;
    let canonical_digest: [u8; 32] = Sha256::digest(digest_bytes).into();
    Ok(Some(RecipientSnapshot {
        user_id,
        enabled,
        revoked,
        email,
        notify_prefs,
        canonical_digest,
    }))
}

fn evaluate_channel_for_recipient(
    snap: &RecipientSnapshot,
    ch: &ResolvedChannel,
) -> RecipientChannelCheck {
    if snap.revoked || !snap.enabled {
        return RecipientChannelCheck::Revoked("account_revoked");
    }

    for key in ["owner_user_id", "user_id"] {
        if let Some(owner) = ch.config_json.get(key) {
            if !owner.as_str().is_some_and(|uid| {
                !uid.trim().is_empty() && snap.user_id.as_deref() == Some(uid.trim())
            }) {
                return RecipientChannelCheck::SuppressedOptOut("channel_owner_mismatch");
            }
        }
    }
    if ch.kind == "email" && snap.user_id.is_some() {
        let owner = snap.email.as_deref().map(str::trim).unwrap_or_default();
        if !owner.contains('@')
            || owner.contains(',')
            || !ch
                .email_recipients()
                .is_some_and(|to| to.eq_ignore_ascii_case(owner))
        {
            return RecipientChannelCheck::SuppressedOptOut("email_recipient_mismatch");
        }
    }

    let prefs = &snap.notify_prefs;
    if prefs.get("enabled").and_then(Value::as_bool) == Some(false)
        || prefs
            .get("optOut")
            .or_else(|| prefs.get("opt_out"))
            .or_else(|| prefs.get("muted"))
            .and_then(Value::as_bool)
            == Some(true)
    {
        return RecipientChannelCheck::SuppressedOptOut("global_opt_out");
    }

    // Overseerr notification bitmask constant: MEDIA_AVAILABLE = 4 (1 << 2).
    const OVERSEERR_MEDIA_AVAILABLE_BIT: u64 = 4;
    let avail_flag = match prefs.get("notificationTypes") {
        Some(Value::Number(n)) => n
            .as_u64()
            .map(|mask| (mask & OVERSEERR_MEDIA_AVAILABLE_BIT) != 0),
        Some(t) => t
            .get("mediaAvailable")
            .or_else(|| t.get("available"))
            .or_else(|| t.get("media_available"))
            .and_then(Value::as_bool),
        None => None,
    }
    .or_else(|| {
        prefs
            .get("mediaAvailable")
            .or_else(|| prefs.get("media_available"))
            .and_then(Value::as_bool)
    });
    if avail_flag == Some(false) {
        return RecipientChannelCheck::SuppressedOptOut("availability_opt_out");
    }

    let kind_lc = ch.kind.to_ascii_lowercase();
    let per_kind_key = format!("{kind_lc}Enabled");
    if prefs.get(&per_kind_key).and_then(Value::as_bool) == Some(false) {
        return RecipientChannelCheck::SuppressedOptOut("channel_opt_out");
    }
    if let Some(ch_map) = prefs.get("channels").and_then(Value::as_object) {
        if ch_map.get(&kind_lc).and_then(Value::as_bool) == Some(false)
            || ch_map.get(&ch.id).and_then(Value::as_bool) == Some(false)
        {
            return RecipientChannelCheck::SuppressedOptOut("channel_opt_out");
        }
    }
    if let Some(muted_arr) = prefs.get("mutedChannels").and_then(Value::as_array) {
        if muted_arr
            .iter()
            .filter_map(Value::as_str)
            .any(|m| m.eq_ignore_ascii_case(&ch.kind) || m == ch.id)
        {
            return RecipientChannelCheck::SuppressedOptOut("channel_opt_out");
        }
    }

    RecipientChannelCheck::Eligible
}

fn combine_availability_policy_digest(
    base_digest: [u8; 32],
    snap: &RecipientSnapshot,
    eligible_routes: &[&str],
) -> Result<[u8; 32]> {
    let payload = serde_json::to_vec(&(
        "availability-policy-v2",
        base_digest.as_slice(),
        snap.canonical_digest.as_slice(),
        eligible_routes,
    ))
    .map_err(|e| MonarrError::Internal(e.to_string()))?;
    Ok(Sha256::digest(payload).into())
}

fn load_recipient_ledger_tx(
    conn: &monarr_db::rusqlite::Connection,
    effect_id: &str,
) -> Result<Vec<AvailabilityRecipientOutcome>> {
    let key = recipient_ledger_kv_key(effect_id);
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

async fn record_recipient_outcomes(
    db: &Database,
    effect_id: &str,
    updates: Vec<AvailabilityRecipientOutcome>,
) -> Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let id = effect_id.to_owned();
    db.with_conn(move |conn| {
        let tx = conn.transaction().map_err(db_error)?;
        let mut ledger = load_recipient_ledger_tx(&tx, &id)?;
        for item in updates {
            if let Some(existing) = ledger.iter_mut().find(|e| e.route == item.route) {
                // Preserve prior "uncertain" acknowledgement unless confirmed "sent".
                if existing.status == "uncertain" && item.status != "sent" {
                    continue;
                }
                *existing = item;
            } else {
                ledger.push(item);
            }
        }
        let key = recipient_ledger_kv_key(&id);
        let serialized = serde_json::to_string(&ledger)
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
        let now_s = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO kv_settings (key, value_json, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            params![key, serialized, now_s],
        )
        .map_err(db_error)?;
        tx.commit().map_err(db_error)?;
        Ok(())
    })
    .await
}

async fn has_uncertain_ledger_entry(db: &Database, effect_id: &str) -> Result<bool> {
    let id = effect_id.to_owned();
    db.with_conn(move |conn| {
        let ledger = load_recipient_ledger_tx(conn, &id)?;
        Ok(ledger.iter().any(|e| e.status == "uncertain"))
    })
    .await
}

async fn load_availability_event(db: &Database, id: &str) -> Result<Option<MonarrEvent>> {
    let id = id.to_owned();
    db.with_conn(move |conn| query_eligible_availability_event(conn, &id, false))
        .await
}

async fn bind_availability_policy(db: &Database, id: &str, digest: [u8; 32]) -> Result<bool> {
    let id = id.to_owned();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE request_availability_effects SET policy_digest = ?2, updated_at = unixepoch()
             WHERE id = ?1 AND state = 'pending'
               AND (policy_digest IS NULL OR policy_digest = ?2)",
            params![id, digest.as_slice()],
        )
        .map(|n| n == 1)
        .map_err(db_error)
    })
    .await
}

async fn defer_availability_effect(db: &Database, id: &str) -> Result<()> {
    let id = id.to_owned();
    db.with_conn(move |conn| {
        conn.execute(
            "UPDATE request_availability_effects
             SET attempts = attempts + 1, reason = 'retry',
                 next_attempt = unixepoch() + min(300, 5 << min(6, attempts)),
                 updated_at = unixepoch()
             WHERE id = ?1 AND state = 'pending'",
            [id],
        )
        .map_err(db_error)?;
        Ok(())
    })
    .await
}

async fn finish_availability_effect(
    db: &Database,
    id: &str,
    state: &'static str,
    reason: Option<&'static str>,
) -> Result<bool> {
    let id = id.to_owned();
    db.with_conn(move |conn| {
        let tx = conn.transaction().map_err(db_error)?;
        let changed = tx
            .execute(
                "UPDATE request_availability_effects SET state = ?2, reason = ?3, updated_at = unixepoch()
                 WHERE id = ?1 AND state = 'pending' AND ?2 IN ('done', 'held', 'suppressed', 'preview')",
                params![id, state, reason],
            )
            .map_err(db_error)?;
        if changed == 1 && state != "held" {
            tx.execute(
                "DELETE FROM request_availability_notification_claims WHERE effect_id = ?1",
                [&id],
            )
            .map_err(db_error)?;
        }
        tx.commit().map_err(db_error)?;
        Ok(changed == 1)
    })
    .await
}

async fn hold_revoked_recipient(db: &Database, id: &str, user_id: Option<String>) -> Result<()> {
    let _ = record_recipient_outcomes(
        db,
        id,
        vec![AvailabilityRecipientOutcome {
            recipient_user_id: user_id,
            channel_id: String::new(),
            channel_kind: String::new(),
            route: "__account__".to_string(),
            status: "revoked".to_string(),
            detail: Some("account_revoked".to_string()),
            updated_at: Utc::now().to_rfc3339(),
        }],
    )
    .await;
    let uncertain = has_uncertain_ledger_entry(db, id).await.unwrap_or(false);
    let reason = if uncertain {
        "check_delivery_history"
    } else {
        "owner_changed"
    };
    finish_availability_effect(db, id, "held", Some(reason)).await?;
    Ok(())
}

impl NotificationsEngine {
    /// A retryable refusal leaves time for both the channel and the user's
    /// permissions to change. Never redirect an existing claim to a new owner.
    pub(super) async fn availability_send_hold(
        &self,
        id: &str,
        route: &str,
        channel: &ResolvedChannel,
        notif: &super::OutboundNotification,
    ) -> Result<Option<(&'static str, &'static str)>> {
        let (channels, routes, _) = self
            .resolve_routes_and_policy(notif, self.cfg().dry_run)
            .await?;
        let Some((live, _)) = channels.into_iter().zip(routes).find(|(_, r)| r == route) else {
            return Ok(Some(("revoked", "channel_changed")));
        };
        if live.secret.as_ref().map(|s| s.expose_secret())
            != channel.secret.as_ref().map(|s| s.expose_secret())
        {
            return Ok(Some(("revoked", "channel_changed")));
        }
        let id = id.to_owned();
        self.db
            .with_conn(move |conn| {
                if query_eligible_availability_event(conn, &id, true)?.is_none() {
                    return Ok(Some(("revoked", "owner_changed")));
                }
                let Some(snap) = load_recipient_snapshot_tx(conn, &id)? else {
                    return Ok(Some(("revoked", "owner_changed")));
                };
                Ok(match evaluate_channel_for_recipient(&snap, &live) {
                    RecipientChannelCheck::Eligible => None,
                    RecipientChannelCheck::Revoked(reason) => Some(("revoked", reason)),
                    RecipientChannelCheck::SuppressedOptOut(reason) => {
                        Some(("suppressed_opt_out", reason))
                    }
                })
            })
            .await
    }

    pub(super) async fn availability_worker(
        &self,
        wake: &tokio::sync::Notify,
        permits: &Semaphore,
    ) {
        let mut poll = tokio::time::interval(Duration::from_secs(5));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = wake.notified() => {},
                _ = poll.tick() => {},
            }
            let ids = match due_availability_effects(&self.db).await {
                Ok(ids) => ids,
                Err(_) => {
                    warn!("could not load pending request availability notifications");
                    continue;
                }
            };
            if ids.len() == 16 {
                wake.notify_one();
            }
            for id in ids {
                let Ok(_permit) = permits.acquire().await else {
                    return;
                };
                if self.dispatch_availability(&id).await.is_err() {
                    warn!("request availability notification deferred");
                    if defer_availability_effect(&self.db, &id).await.is_err() {
                        break;
                    }
                }
            }
        }
    }

    pub(super) async fn dispatch_availability(&self, id: &str) -> Result<()> {
        let snap_opt = {
            let id_c = id.to_owned();
            self.db
                .with_conn(move |conn| load_recipient_snapshot_tx(conn, &id_c))
                .await?
        };
        let Some(event) = load_availability_event(&self.db, id).await? else {
            if let Some(ref snap) = snap_opt {
                if snap.revoked || !snap.enabled {
                    return hold_revoked_recipient(&self.db, id, snap.user_id.clone()).await;
                }
            }
            let uncertain = has_uncertain_ledger_entry(&self.db, id)
                .await
                .unwrap_or(false);
            let reason = if uncertain {
                "check_delivery_history"
            } else {
                "owner_changed"
            };
            finish_availability_effect(&self.db, id, "held", Some(reason)).await?;
            return Ok(());
        };
        let Some(mut notif) = Self::format_structured_event(&event) else {
            finish_availability_effect(&self.db, id, "held", Some("unsupported")).await?;
            return Ok(());
        };
        notif.dedup_key = Some(format!("availability:{id}"));

        let Some(snap) = snap_opt else {
            finish_availability_effect(&self.db, id, "held", Some("owner_changed")).await?;
            return Ok(());
        };
        if snap.revoked || !snap.enabled {
            return hold_revoked_recipient(&self.db, id, snap.user_id.clone()).await;
        }

        let dry_run = self.cfg().dry_run;
        let (channels, routes, base_policy_digest) =
            self.resolve_routes_and_policy(&notif, dry_run).await?;
        let now_s = Utc::now().to_rfc3339();
        let mut eligible: Vec<(&ResolvedChannel, &str)> = Vec::with_capacity(channels.len());
        let mut pre_outcomes: Vec<AvailabilityRecipientOutcome> = Vec::new();
        for (ch, route) in channels.iter().zip(&routes) {
            match evaluate_channel_for_recipient(&snap, ch) {
                RecipientChannelCheck::Eligible => eligible.push((ch, route.as_str())),
                RecipientChannelCheck::SuppressedOptOut(why) => {
                    pre_outcomes.push(AvailabilityRecipientOutcome {
                        recipient_user_id: snap.user_id.clone(),
                        channel_id: ch.id.clone(),
                        channel_kind: ch.kind.clone(),
                        route: route.clone(),
                        status: "suppressed_opt_out".to_string(),
                        detail: Some(why.to_string()),
                        updated_at: now_s.clone(),
                    });
                }
                RecipientChannelCheck::Revoked(why) => {
                    pre_outcomes.push(AvailabilityRecipientOutcome {
                        recipient_user_id: snap.user_id.clone(),
                        channel_id: ch.id.clone(),
                        channel_kind: ch.kind.clone(),
                        route: route.clone(),
                        status: "revoked".to_string(),
                        detail: Some(why.to_string()),
                        updated_at: now_s.clone(),
                    });
                }
            }
        }
        let eligible_routes: Vec<&str> = eligible.iter().map(|(_, r)| *r).collect();
        let policy_digest =
            combine_availability_policy_digest(base_policy_digest, &snap, &eligible_routes)?;
        if !bind_availability_policy(&self.db, id, policy_digest).await? {
            finish_availability_effect(&self.db, id, "held", Some("policy_changed")).await?;
            return Ok(());
        }
        record_recipient_outcomes(&self.db, id, pre_outcomes).await?;

        if eligible.is_empty() {
            if has_uncertain_ledger_entry(&self.db, id).await? {
                finish_availability_effect(&self.db, id, "held", Some("check_delivery_history"))
                    .await?;
            } else {
                let reason = if channels.is_empty() {
                    "no_matching_channel"
                } else {
                    "recipient_opt_out"
                };
                finish_availability_effect(&self.db, id, "suppressed", Some(reason)).await?;
            }
            return Ok(());
        }

        let mut deliveries = Vec::with_capacity(eligible.len());
        let mut halted_reason: Option<&'static str> = None;
        for (ch, route) in eligible {
            // Re-verify live eligibility, prefs opt-out, channel ownership, and revocation right
            // before dispatching each pending channel.
            let live_check = {
                let id_c = id.to_owned();
                let ch_clone = ch.clone();
                self.db
                    .with_conn(move |conn| {
                        let still_valid = query_eligible_availability_event(conn, &id_c, true)?;
                        if still_valid.is_none() {
                            return Ok(RecipientChannelCheck::Revoked("owner_changed"));
                        }
                        let Some(live_snap) = load_recipient_snapshot_tx(conn, &id_c)? else {
                            return Ok(RecipientChannelCheck::Revoked("owner_changed"));
                        };
                        Ok(evaluate_channel_for_recipient(&live_snap, &ch_clone))
                    })
                    .await?
            };
            match live_check {
                RecipientChannelCheck::Eligible => {}
                RecipientChannelCheck::Revoked(why) => {
                    record_recipient_outcomes(
                        &self.db,
                        id,
                        vec![AvailabilityRecipientOutcome {
                            recipient_user_id: snap.user_id.clone(),
                            channel_id: ch.id.clone(),
                            channel_kind: ch.kind.clone(),
                            route: route.to_string(),
                            status: "revoked".to_string(),
                            detail: Some(why.to_string()),
                            updated_at: Utc::now().to_rfc3339(),
                        }],
                    )
                    .await?;
                    halted_reason = Some("owner_changed");
                    break;
                }
                RecipientChannelCheck::SuppressedOptOut(why) => {
                    record_recipient_outcomes(
                        &self.db,
                        id,
                        vec![AvailabilityRecipientOutcome {
                            recipient_user_id: snap.user_id.clone(),
                            channel_id: ch.id.clone(),
                            channel_kind: ch.kind.clone(),
                            route: route.to_string(),
                            status: "suppressed_opt_out".to_string(),
                            detail: Some(why.to_string()),
                            updated_at: Utc::now().to_rfc3339(),
                        }],
                    )
                    .await?;
                    if matches!(why, "global_opt_out" | "availability_opt_out") {
                        halted_reason = Some("recipient_opt_out");
                        break;
                    }
                    continue;
                }
            }

            let delivery = match self
                .deliver_one_channel(
                    ch,
                    &notif,
                    dry_run,
                    Some(DurableEffectClaim::Availability(id, route)),
                )
                .await
            {
                Ok(d) => d,
                Err(MonarrError::Policy(_)) => {
                    finish_availability_effect(&self.db, id, "held", Some("owner_changed")).await?;
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            // A prior worker scheduled this retry before interruption.
            // The transaction already set the next wake. Keep it pending.
            if delivery.status == "retrying" {
                return Ok(());
            }
            let ledger_status = match delivery.status.as_str() {
                "sent" => "sent",
                "uncertain" => "uncertain",
                "revoked" => "revoked",
                "suppressed_opt_out" => "suppressed_opt_out",
                _ => "failed",
            };
            record_recipient_outcomes(
                &self.db,
                id,
                vec![AvailabilityRecipientOutcome {
                    recipient_user_id: snap.user_id.clone(),
                    channel_id: ch.id.clone(),
                    channel_kind: ch.kind.clone(),
                    route: route.to_string(),
                    status: ledger_status.to_string(),
                    detail: delivery.error_detail.clone(),
                    updated_at: Utc::now().to_rfc3339(),
                }],
            )
            .await?;
            if ledger_status == "revoked" {
                halted_reason = Some("owner_changed");
                break;
            }
            if ledger_status == "suppressed_opt_out" {
                if matches!(
                    delivery.error_detail.as_deref(),
                    Some("global_opt_out" | "availability_opt_out")
                ) {
                    halted_reason = Some("recipient_opt_out");
                    break;
                }
                continue;
            }
            deliveries.push(delivery);
        }

        let ledger_has_uncertain = has_uncertain_ledger_entry(&self.db, id).await?;
        if let Some(halt) = halted_reason {
            if ledger_has_uncertain || deliveries.iter().any(|d| d.status == "uncertain") {
                finish_availability_effect(&self.db, id, "held", Some("check_delivery_history"))
                    .await?;
            } else if halt == "recipient_opt_out" && deliveries.is_empty() {
                finish_availability_effect(&self.db, id, "suppressed", Some("recipient_opt_out"))
                    .await?;
            } else {
                finish_availability_effect(&self.db, id, "held", Some(halt)).await?;
            }
            return Ok(());
        }

        if deliveries.is_empty() && !ledger_has_uncertain {
            finish_availability_effect(&self.db, id, "suppressed", Some("recipient_opt_out"))
                .await?;
            return Ok(());
        }

        let Some((state, reason)) = self.classify_durable_deliveries(&deliveries, dry_run) else {
            return defer_availability_effect(&self.db, id).await;
        };
        let (final_state, final_reason) = if ledger_has_uncertain && state != "held" {
            ("held", Some("check_delivery_history"))
        } else {
            (state, reason)
        };
        if finish_availability_effect(&self.db, id, final_state, final_reason).await? {
            self.publish_dispatched_deliveries(deliveries, dry_run);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{import_channels, spawn_mock_receiver};
    use super::*;
    use crate::ops::seerr::{upsert_full_media_request, RequestsEngine};
    use monarr_core::{CatalogItem, EventBus, MediaRequestRecord, Module};
    use monarr_db::MediaFileEntry;
    use serde_json::json;
    use std::path::Path;
    use tempfile::tempdir;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn availability_email_checks_the_complete_smtp_override() {
        let mut recipient = RecipientSnapshot {
            user_id: Some("alice".into()),
            enabled: true,
            revoked: false,
            email: Some("alice@example.invalid".into()),
            notify_prefs: json!({}),
            canonical_digest: [0; 32],
        };
        let mut channel = ResolvedChannel {
            id: "mail".into(),
            name: "mail".into(),
            kind: "email".into(),
            target: "alice@example.invalid".into(),
            secret: None,
            config_json: json!({"owner_user_id": "alice"}),
            rate_limit_rpm: 1,
            allow_local: false,
            redacted_payload_mode: false,
            from_db: true,
        };
        assert_eq!(
            evaluate_channel_for_recipient(&recipient, &channel),
            RecipientChannelCheck::Eligible
        );
        for to in [
            "bob@example.invalid",
            "alice@example.invalid,bob@example.invalid",
        ] {
            channel.config_json["to"] = json!(to);
            assert_eq!(
                evaluate_channel_for_recipient(&recipient, &channel),
                RecipientChannelCheck::SuppressedOptOut("email_recipient_mismatch")
            );
        }
        channel.config_json = json!({"owner_user_id":"alice"});
        channel.target.push_str(",bob@example.invalid");
        assert_ne!(
            evaluate_channel_for_recipient(&recipient, &channel),
            RecipientChannelCheck::Eligible
        );
        channel.target = "alice@example.invalid".into();
        recipient.email = None;
        assert_ne!(
            evaluate_channel_for_recipient(&recipient, &channel),
            RecipientChannelCheck::Eligible
        );
    }

    #[tokio::test]
    async fn availability_backoff_rechecks_opt_out_revocation_and_channel_owner() {
        use crate::ops::seerr::{
            AuthService, ExternalAuthProvider, ExternalIdentityInput, UserRole,
        };
        use std::sync::atomic::Ordering;
        for (change, expected) in [
            (
                "UPDATE users SET notify_prefs_json='{\"optOut\":true}'",
                "suppressed_opt_out",
            ),
            ("UPDATE users SET enabled=0", "revoked"),
            (
                "UPDATE notification_channels SET config_json='{\"owner_user_id\":\"other\"}'",
                "revoked",
            ),
            ("SELECT 1", "sent"),
        ] {
            let (addr, _, calls) = spawn_mock_receiver().await;
            let dir = tempdir().unwrap();
            let db = Database::open(&dir.path().join("backoff.db")).unwrap();
            let bus = EventBus::new(32);
            let auth = AuthService::new(db.clone(), monarr_core::SecretVault::ephemeral());
            let (user, _) = auth
                .authenticate_external(
                    ExternalIdentityInput {
                        provider: ExternalAuthProvider::Jellyfin,
                        server_instance: "local".into(),
                        remote_user_id: "1".into(),
                        remote_username: "alice".into(),
                        email: None,
                        display_name: None,
                        thumb_url: None,
                        access_token: None,
                    },
                    true,
                    UserRole::Requester,
                    None,
                    None,
                )
                .await
                .unwrap();
            setup_available_movie(&db, dir.path(), "movie", "file", "req").await;
            let uid = user.id.clone();
            db.with_conn(move |conn| {
                conn.execute("UPDATE media_requests SET user_id=?1 WHERE id='req'", [uid])
                    .map_err(db_error)?;
                // Change the policy exactly when the first 503 enters backoff.
                conn.execute_batch(&format!(
                    "CREATE TEMP TRIGGER change_while_retrying
                    AFTER UPDATE ON notification_deliveries WHEN NEW.status='retrying'
                    BEGIN {change}; END;"
                ))
                .map_err(db_error)
            })
            .await
            .unwrap();
            let seerr = RequestsEngine::new(Default::default(), db.clone(), bus.clone());
            seerr.reconcile_availability(Some("movie")).await.unwrap();
            let (id, _, _) = availability_state(&db, "req").await;
            let mut cfg = import_channels(addr);
            cfg.channels.clear();
            cfg.allow_private_targets = true;
            cfg.max_retries = 2;
            let engine = NotificationsEngine::new(cfg, db.clone(), bus)
                .with_retry_base_delay(Duration::from_millis(1));
            engine
                .upsert_db_channel(
                    serde_json::from_value(json!({
                        "name":"retry", "kind":"webhook", "target":format!("http://{addr}/flaky"),
                        "config_json":{"owner_user_id":user.id}
                    }))
                    .unwrap(),
                )
                .await
                .unwrap();
            engine.dispatch_availability(&id).await.unwrap();
            let ledger = db
                .get_kv(&recipient_ledger_kv_key(&id))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ledger[0]["status"], expected, "{change}");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                if expected == "sent" { 2 } else { 1 }
            );
        }
    }

    async fn setup_available_movie(
        db: &Database,
        dir: &Path,
        cid: &str,
        file_id: &str,
        req_id: &str,
    ) {
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: cid.into(),
            kind: MediaKind::Movie,
            title: format!("Title {cid}"),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.into(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let path = dir.join(format!("{file_id}.mkv"));
        std::fs::write(&path, b"verified-bytes").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let mut entry = MediaFileEntry::discovered(cid, path.clone(), &meta);
        entry.id = file_id.to_string();
        entry.quality_label = "WEBDL-1080p".to_string();
        db.insert_media_file(&entry).await.unwrap();
        assert!(db.verified_media_file(file_id).await.unwrap().is_some());

        upsert_full_media_request(
            db,
            &MediaRequestRecord {
                id: req_id.into(),
                kind: MediaKind::Movie,
                title: format!("Movie {req_id}"),
                external_id: None,
                requested_by: "alice".into(),
                status: "approved".into(),
                catalog_item_id: Some(cid.into()),
                created_at: now,
                updated_at: now,
                tmdb_id: None,
                tvdb_id: None,
                season_numbers: None,
                seasons_available: Vec::new(),
                quality_profile: None,
                root_path: None,
                note: None,
                user_id: None,
                is_4k: false,
                approved_by: Some("mod".into()),
                declined_reason: None,
                media_status: "processing".into(),
                plex_rating_key: None,
                poster_url: None,
                year: Some(2024),
            },
        )
        .await
        .unwrap();
    }

    async fn availability_state(
        db: &Database,
        request_id: &str,
    ) -> (String, String, Option<String>) {
        let req_id = request_id.to_owned();
        db.with_conn(move |conn| {
            conn.query_row(
                "SELECT id, state, reason FROM request_availability_effects WHERE request_id = ?1",
                [req_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(db_error)
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn availability_effect_recovers_after_restart_and_suppresses_duplicate_eventbus_send() {
        let (addr, received, _) = spawn_mock_receiver().await;
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("avail-restart.db");
        let db = Database::open(&db_path).unwrap();
        let bus = EventBus::new(64);

        setup_available_movie(&db, dir.path(), "cid-1", "f-1", "req-1").await;
        let seerr = RequestsEngine::new(Default::default(), db.clone(), bus.clone());
        let engine = NotificationsEngine::new(import_channels(addr), db.clone(), bus.clone());

        let cancel = CancellationToken::new();
        let worker = {
            let cancel = cancel.clone();
            let engine = engine.clone();
            tokio::spawn(async move { engine.run(cancel).await })
        };

        let report = seerr.reconcile_availability(Some("cid-1")).await.unwrap();
        assert_eq!(report.transitioned_available, 1);

        tokio::time::timeout(Duration::from_secs(3), async {
            while availability_state(&db, "req-1").await.1 != "done" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        cancel.cancel();
        worker.await.unwrap().unwrap();

        // Only 2 deliveries (one per channel), never a second nondurable EventBus send.
        assert_eq!(received.lock().await.len(), 2);

        // Transition a second request while NotificationsEngine is stopped (missed broadcast),
        // then restart against the same DB and verify durable recovery.
        setup_available_movie(&db, dir.path(), "cid-2", "f-2", "req-2").await;
        let report2 = seerr.reconcile_availability(Some("cid-2")).await.unwrap();
        assert_eq!(report2.transitioned_available, 1);
        assert_eq!(availability_state(&db, "req-2").await.1, "pending");
        drop((seerr, engine, db));

        let db = Database::open(&db_path).unwrap();
        let engine = NotificationsEngine::new(import_channels(addr), db.clone(), EventBus::new(64));
        let cancel2 = CancellationToken::new();
        let worker2 = {
            let cancel2 = cancel2.clone();
            tokio::spawn(async move { engine.run(cancel2).await })
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            while availability_state(&db, "req-2").await.1 != "done" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        cancel2.cancel();
        worker2.await.unwrap().unwrap();

        assert_eq!(received.lock().await.len(), 4);
    }

    #[tokio::test]
    async fn availability_effect_two_channel_receipts_hold_uncertain_across_restart_and_policy_change(
    ) {
        let (addr, received, _) = spawn_mock_receiver().await;
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("avail-uncertain.db");
        let db = Database::open(&db_path).unwrap();
        let bus = EventBus::new(64);

        setup_available_movie(&db, dir.path(), "cid-u", "f-u", "req-u").await;
        let seerr = RequestsEngine::new(Default::default(), db.clone(), bus.clone());
        assert_eq!(
            seerr
                .reconcile_availability(Some("cid-u"))
                .await
                .unwrap()
                .transitioned_available,
            1
        );
        let (effect_id, _, _) = availability_state(&db, "req-u").await;

        let mut cfg = import_channels(addr);
        cfg.channels[1].name = "lost-import".into();
        cfg.channels[1].target = format!("http://{addr}/lost-import");
        cfg.max_retries = 3;
        cfg.request_timeout_secs = 2;

        let engine = NotificationsEngine::new(cfg.clone(), db.clone(), bus.clone());
        db.with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER interrupt_avail_hold BEFORE UPDATE OF state ON request_availability_effects
                 WHEN NEW.state = 'held' BEGIN SELECT RAISE(ABORT, 'lost finalization'); END;",
            )
            .map_err(db_error)
        })
        .await
        .unwrap();

        assert!(matches!(
            engine.dispatch_availability(&effect_id).await,
            Err(MonarrError::Database(e)) if e.contains("lost finalization")
        ));
        assert_eq!(availability_state(&db, "req-u").await.1, "pending");
        assert_eq!(received.lock().await.len(), 2);

        let initial = engine.list_deliveries(None, 10).await.unwrap();
        let sent_receipt = initial
            .iter()
            .find(|d| d.channel_name == "first")
            .unwrap()
            .clone();
        let lost_receipt = initial
            .iter()
            .find(|d| d.channel_name == "lost-import")
            .unwrap()
            .clone();
        assert_eq!(sent_receipt.status, "sent");
        assert_eq!(lost_receipt.status, "uncertain");
        drop((seerr, engine, db));

        // Restart: redispatch must hold without resending to either channel, and pruning
        // must preserve both receipts while held.
        let db = Database::open(&db_path).unwrap();
        let engine = NotificationsEngine::new(cfg, db.clone(), EventBus::new(64));
        let cancel = CancellationToken::new();
        let worker = {
            let cancel = cancel.clone();
            let engine = engine.clone();
            tokio::spawn(async move { engine.run(cancel).await })
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            while availability_state(&db, "req-u").await.1 != "held" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        worker.await.unwrap().unwrap();
        assert_eq!(received.lock().await.len(), 2);

        db.with_conn(|c| {
            c.execute_batch(
                "UPDATE notification_deliveries SET created_at='2001-01-01T00:00:00Z',
                    delivered_at='2001-01-01T00:00:00Z';",
            )
            .map_err(db_error)
        })
        .await
        .unwrap();
        engine
            .dispatch("default", "fixture", "newer", "prune", Some(true))
            .await
            .unwrap();
        engine.prune_deliveries(1).await.unwrap();
        let after_prune = engine.list_deliveries(None, 10).await.unwrap();
        assert!(after_prune
            .iter()
            .any(|d| d.id == sent_receipt.id && d.status == "sent"));
        assert!(after_prune
            .iter()
            .any(|d| d.id == lost_receipt.id && d.status == "uncertain"));

        // Policy change holds without sending.
        setup_available_movie(&db, dir.path(), "cid-p", "f-p", "req-p").await;
        let seerr = RequestsEngine::new(Default::default(), db.clone(), EventBus::new(64));
        seerr.reconcile_availability(Some("cid-p")).await.unwrap();
        let (policy_effect_id, _, _) = availability_state(&db, "req-p").await;
        assert!(bind_availability_policy(&db, &policy_effect_id, [9; 32])
            .await
            .unwrap());
        engine
            .dispatch_availability(&policy_effect_id)
            .await
            .unwrap();
        assert_eq!(
            availability_state(&db, "req-p").await,
            (
                policy_effect_id,
                "held".into(),
                Some("policy_changed".into())
            )
        );

        // Stale identity / owner change holds without sending.
        setup_available_movie(&db, dir.path(), "cid-s", "f-s", "req-s").await;
        seerr.reconcile_availability(Some("cid-s")).await.unwrap();
        let (stale_effect_id, _, _) = availability_state(&db, "req-s").await;
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE media_requests SET status = 'declined' WHERE id = 'req-s'",
                [],
            )
            .map_err(db_error)
        })
        .await
        .unwrap();
        engine
            .dispatch_availability(&stale_effect_id)
            .await
            .unwrap();
        assert_eq!(
            availability_state(&db, "req-s").await,
            (stale_effect_id, "held".into(), Some("owner_changed".into()))
        );
        assert_eq!(received.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn availability_effect_holds_owner_swap_and_disabled_user_across_reopen_without_affecting_sibling(
    ) {
        use crate::ops::seerr::{AuthService, CreateUserInput, Pbkdf2PasswordHasher, UserRole};
        use monarr_core::SecretVault;
        use std::sync::Arc;

        let (addr, received, _) = spawn_mock_receiver().await;
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("avail-owner.db");
        let db = Database::open(&db_path).unwrap();
        let bus = EventBus::new(64);

        let auth = AuthService::new(db.clone(), SecretVault::ephemeral())
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()));
        let u1 = auth
            .create_user(CreateUserInput {
                username: "alice-user".into(),
                email: None,
                display_name: None,
                password: None,
                role: UserRole::Requester,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await
            .unwrap();
        let u2 = auth
            .create_user(CreateUserInput {
                username: "bob-user".into(),
                email: None,
                display_name: None,
                password: None,
                role: UserRole::Requester,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await
            .unwrap();

        setup_available_movie(&db, dir.path(), "cid-swap", "f-swap", "req-swap").await;
        setup_available_movie(&db, dir.path(), "cid-dis", "f-dis", "req-dis").await;
        setup_available_movie(&db, dir.path(), "cid-sib", "f-sib", "req-sib").await;
        setup_available_movie(&db, dir.path(), "cid-ts", "f-ts", "req-ts").await;

        db.with_conn({
            let u1_id = u1.id.clone();
            let u2_id = u2.id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE media_requests SET user_id = ?1, requested_by = 'alice-user' WHERE id IN ('req-swap', 'req-sib')",
                    [&u1_id],
                )
                .map_err(db_error)?;
                conn.execute(
                    "UPDATE media_requests SET user_id = ?1, requested_by = 'bob-user' WHERE id = 'req-dis'",
                    [&u2_id],
                )
                .map_err(db_error)?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let seerr = RequestsEngine::new(Default::default(), db.clone(), bus.clone());
        for cid in ["cid-swap", "cid-dis", "cid-sib", "cid-ts"] {
            assert_eq!(
                seerr
                    .reconcile_availability(Some(cid))
                    .await
                    .unwrap()
                    .transitioned_available,
                1
            );
        }

        // Mutate owner with same revision, disable u2, and corrupt timestamp on req-ts before reopen.
        db.with_conn({
            let u2_id = u2.id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE media_requests SET user_id = ?1, requested_by = 'bob-user' WHERE id = 'req-swap'",
                    [&u2_id],
                )
                .map_err(db_error)?;
                conn.execute("UPDATE users SET enabled = 0 WHERE id = ?1", [&u2_id])
                    .map_err(db_error)?;
                conn.execute(
                    "UPDATE media_requests SET created_at = 'not-a-timestamp' WHERE id = 'req-ts'",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            }
        })
        .await
        .unwrap();
        drop((auth, seerr, db));

        let db = Database::open(&db_path).unwrap();
        let engine = NotificationsEngine::new(import_channels(addr), db.clone(), EventBus::new(64));
        let cancel = CancellationToken::new();
        let worker = {
            let cancel = cancel.clone();
            let engine = engine.clone();
            tokio::spawn(async move { engine.run(cancel).await })
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            while availability_state(&db, "req-sib").await.1 == "pending"
                || availability_state(&db, "req-swap").await.1 == "pending"
                || availability_state(&db, "req-dis").await.1 == "pending"
                || availability_state(&db, "req-ts").await.1 == "pending"
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        worker.await.unwrap().unwrap();

        assert_eq!(availability_state(&db, "req-swap").await.1, "held");
        assert_eq!(
            availability_state(&db, "req-swap").await.2.as_deref(),
            Some("owner_changed")
        );
        assert_eq!(availability_state(&db, "req-dis").await.1, "held");
        assert_eq!(
            availability_state(&db, "req-dis").await.2.as_deref(),
            Some("owner_changed")
        );
        assert_eq!(availability_state(&db, "req-ts").await.1, "held");
        assert_eq!(
            availability_state(&db, "req-ts").await.2.as_deref(),
            Some("owner_changed")
        );
        assert_eq!(availability_state(&db, "req-sib").await.1, "done");
        assert_eq!(received.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn p08_availability_reconciles_opt_outs_channel_ownership_external_revocation_and_uncertain_preservation(
    ) {
        use crate::ops::seerr::{
            AuthService, CreateUserInput, ExternalAuthProvider, ExternalIdentityInput,
            Pbkdf2PasswordHasher, UserRole,
        };
        use monarr_core::SecretVault;
        use std::sync::Arc;

        let (addr, received, _) = spawn_mock_receiver().await;
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("avail-reconcile.db")).unwrap();
        let bus = EventBus::new(64);
        let auth = AuthService::new(db.clone(), SecretVault::ephemeral())
            .with_password_hasher(Arc::new(Pbkdf2PasswordHasher::for_tests()));

        // User 1: opted out of availability notifications.
        let opted_out = auth
            .create_user(CreateUserInput {
                username: "avail-optout".into(),
                email: Some("avail-optout@example.test".into()),
                display_name: None,
                password: Some(monarr_core::SecretString::new("AvailOptOut#1")),
                role: UserRole::Requester,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await
            .unwrap();
        db.with_conn({
            let uid = opted_out.id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE users SET notify_prefs_json = ?2 WHERE id = ?1",
                    params![
                        uid,
                        serde_json::json!({
                            "notificationTypes": { "mediaAvailable": false }
                        })
                        .to_string()
                    ],
                )
                .map_err(db_error)?;
                Ok(())
            }
        })
        .await
        .unwrap();

        // User 2: external-only user (no password_hash) with bound Jellyfin identity, later unlinked/revoked.
        let (ext_user, _) = auth
            .authenticate_external(
                ExternalIdentityInput {
                    provider: ExternalAuthProvider::Jellyfin,
                    server_instance: "jf-avail".into(),
                    remote_user_id: "jf-avail-9".into(),
                    remote_username: "avail-ext".into(),
                    email: Some("avail-ext@example.test".into()),
                    display_name: None,
                    thumb_url: None,
                    access_token: None,
                },
                true,
                UserRole::Requester,
                None,
                None,
            )
            .await
            .unwrap();

        // User 3: active user with explicit owner-scoped channel + uncertain second channel.
        let owner_u = auth
            .create_user(CreateUserInput {
                username: "avail-owner".into(),
                email: Some("avail-owner@example.test".into()),
                display_name: None,
                password: Some(monarr_core::SecretString::new("AvailOwner#1")),
                role: UserRole::Requester,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await
            .unwrap();

        setup_available_movie(&db, dir.path(), "cid-opt", "f-opt", "req-opt").await;
        setup_available_movie(&db, dir.path(), "cid-ext", "f-ext", "req-ext").await;
        setup_available_movie(&db, dir.path(), "cid-own", "f-own", "req-own").await;
        db.with_conn({
            let u_opt = opted_out.id.clone();
            let u_ext = ext_user.id.clone();
            let u_own = owner_u.id.clone();
            move |conn| {
                conn.execute(
                    "UPDATE media_requests SET user_id = ?1, requested_by = 'avail-optout' WHERE id = 'req-opt'",
                    [&u_opt],
                )
                .map_err(db_error)?;
                conn.execute(
                    "UPDATE media_requests SET user_id = ?1, requested_by = 'avail-ext' WHERE id = 'req-ext'",
                    [&u_ext],
                )
                .map_err(db_error)?;
                conn.execute(
                    "UPDATE media_requests SET user_id = ?1, requested_by = 'avail-owner' WHERE id = 'req-own'",
                    [&u_own],
                )
                .map_err(db_error)?;
                Ok(())
            }
        })
        .await
        .unwrap();

        let seerr = RequestsEngine::new(Default::default(), db.clone(), bus.clone());
        for cid in ["cid-opt", "cid-ext", "cid-own"] {
            seerr.reconcile_availability(Some(cid)).await.unwrap();
        }
        let (eff_opt, _, _) = availability_state(&db, "req-opt").await;
        let (eff_ext, _, _) = availability_state(&db, "req-ext").await;
        let (eff_own, _, _) = availability_state(&db, "req-own").await;

        let mut cfg = import_channels(addr);
        cfg.channels.clear();
        cfg.allow_private_targets = true;
        cfg.max_retries = 1;
        cfg.request_timeout_secs = 2;
        let engine = NotificationsEngine::new(cfg.clone(), db.clone(), bus.clone());

        use super::super::UpsertNotificationChannelInput;
        use monarr_core::NotificationSeverity;
        engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: Some("ch-own-1".into()),
                name: "first".into(),
                kind: "webhook".into(),
                target: format!("http://{addr}/first"),
                enabled: true,
                events: vec!["all".into()],
                secret: None,
                config_json: serde_json::json!({
                    "owner_user_id": owner_u.id
                }),
                rate_limit_rpm: 60,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
                redacted_payload_mode: None,
            })
            .await
            .unwrap();
        engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: Some("ch-own-2".into()),
                name: "lost-import".into(),
                kind: "webhook".into(),
                target: format!("http://{addr}/lost-import"),
                enabled: true,
                events: vec!["all".into()],
                secret: None,
                config_json: serde_json::json!({
                    "owner_user_id": owner_u.id
                }),
                rate_limit_rpm: 60,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
                redacted_payload_mode: None,
            })
            .await
            .unwrap();
        engine
            .upsert_db_channel(UpsertNotificationChannelInput {
                id: Some("ch-foreign".into()),
                name: "foreign".into(),
                kind: "webhook".into(),
                target: format!("http://{addr}/foreign"),
                enabled: true,
                events: vec!["all".into()],
                secret: None,
                config_json: serde_json::json!({
                    "owner_user_id": "someone-else"
                }),
                rate_limit_rpm: 60,
                min_severity: NotificationSeverity::Info,
                include_tags: vec![],
                redacted_payload_mode: None,
            })
            .await
            .unwrap();

        // 1) Opted-out user sends zero deliveries and persists "suppressed_opt_out" in kv_settings.
        engine.dispatch_availability(&eff_opt).await.unwrap();
        assert_eq!(availability_state(&db, "req-opt").await.1, "suppressed");
        assert_eq!(received.lock().await.len(), 0);
        let opt_ledger = db
            .get_kv(&recipient_ledger_kv_key(&eff_opt))
            .await
            .unwrap()
            .expect("opt-out ledger persisted");
        assert!(opt_ledger
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["status"] == json!("suppressed_opt_out")));

        // 2) Unlinking external-only user's last identity marks account revoked -> zero deliveries, held, ledger='revoked'.
        assert!(auth
            .unlink_external_identity(
                &ext_user.id,
                ExternalAuthProvider::Jellyfin,
                "jf-avail",
                "jf-avail-9"
            )
            .await
            .unwrap());
        engine.dispatch_availability(&eff_ext).await.unwrap();
        assert_eq!(availability_state(&db, "req-ext").await.1, "held");
        assert_eq!(received.lock().await.len(), 0);
        let ext_ledger = db
            .get_kv(&recipient_ledger_kv_key(&eff_ext))
            .await
            .unwrap()
            .expect("revoked ledger persisted");
        assert_eq!(ext_ledger[0]["status"], json!("revoked"));

        // 3) owner_u dispatches channel 0 (sent) + channel 1 (uncertain), then opts out later:
        //    persisted ledger preserves BOTH "sent" and "uncertain", and re-reconciling after opt-out
        //    must NEVER falsely transition effect to "done" while uncertain ack remains.
        engine.dispatch_availability(&eff_own).await.unwrap();
        assert_eq!(availability_state(&db, "req-own").await.1, "held");
        assert_eq!(received.lock().await.len(), 2);
        let own_ledger = db
            .get_kv(&recipient_ledger_kv_key(&eff_own))
            .await
            .unwrap()
            .expect("owner ledger persisted");
        let entries = own_ledger.as_array().unwrap();
        assert!(entries.iter().any(|e| e["status"] == json!("sent")));
        assert!(entries.iter().any(|e| e["status"] == json!("uncertain")));

        // Simulate re-pending after owner opts out: held with uncertain preserved (never "done"!).
        db.with_conn({
            let uid = owner_u.id.clone();
            let eid = eff_own.clone();
            move |conn| {
                conn.execute(
                    "UPDATE users SET notify_prefs_json = ?2 WHERE id = ?1",
                    params![
                        uid,
                        serde_json::json!({ "enabled": false }).to_string()
                    ],
                )
                .map_err(db_error)?;
                conn.execute(
                    "UPDATE request_availability_effects SET state = 'pending', policy_digest = NULL WHERE id = ?1",
                    [eid],
                )
                .map_err(db_error)?;
                Ok(())
            }
        })
        .await
        .unwrap();
        engine.dispatch_availability(&eff_own).await.unwrap();
        assert_eq!(availability_state(&db, "req-own").await.1, "held");
        assert_eq!(received.lock().await.len(), 2);
        let own_ledger_after = db
            .get_kv(&recipient_ledger_kv_key(&eff_own))
            .await
            .unwrap()
            .unwrap();
        assert!(
            own_ledger_after
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["status"] == json!("uncertain")),
            "uncertain acknowledgement must survive subsequent opt-out reconciliation"
        );
    }

    #[tokio::test]
    async fn as13_as62_native_plex_user_not_revoked_and_overseer_bitmask_respected() {
        let db = Database::open_in_memory().unwrap();
        let now = Utc::now().to_rfc3339();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO users (id, username, role, auth_provider, password_hash, plex_user_id, enabled, notify_prefs_json, created_at, updated_at)
                 VALUES ('u-plex', 'plexuser', 'requester', 'plex', NULL, '123456', 1, '{\"notificationTypes\":4}', ?1, ?1)",
                [&now],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();

        let revoked = db
            .with_conn(|conn| is_external_account_revoked_tx(conn, "u-plex"))
            .await
            .unwrap();
        assert!(
            !revoked,
            "native Plex user with plex_user_id must not be revoked"
        );

        let ch = ResolvedChannel {
            id: "ch1".into(),
            name: "ch1".into(),
            kind: "webhook".into(),
            target: "https://example.com/hook".into(),
            secret: None,
            config_json: json!({"owner_user_id": "u-plex"}),
            rate_limit_rpm: 10,
            allow_local: false,
            redacted_payload_mode: true,
            from_db: true,
        };
        let enabled_snap = RecipientSnapshot {
            user_id: Some("u-plex".into()),
            enabled: true,
            revoked: false,
            email: None,
            notify_prefs: json!({"notificationTypes": 4}),
            canonical_digest: [0; 32],
        };
        assert_eq!(
            evaluate_channel_for_recipient(&enabled_snap, &ch),
            RecipientChannelCheck::Eligible
        );
        let opt_out_snap = RecipientSnapshot {
            notify_prefs: json!({"notificationTypes": 0}),
            ..enabled_snap
        };
        assert_eq!(
            evaluate_channel_for_recipient(&opt_out_snap, &ch),
            RecipientChannelCheck::SuppressedOptOut("availability_opt_out")
        );
    }
}
