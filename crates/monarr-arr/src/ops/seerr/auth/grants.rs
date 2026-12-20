use super::AuthService;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::sync::OnceLock;
use uuid::Uuid;

const GRANT_LOCK_STRIPES: usize = 256;
const CLAIM_LEASE_SECS: i64 = 300;
static GRANT_SLOT_LOCKS: OnceLock<Box<[tokio::sync::Mutex<()>]>> = OnceLock::new();

fn grant_slot_lock(spec: &InviteGrantSpec) -> &'static tokio::sync::Mutex<()> {
    let stripes = GRANT_SLOT_LOCKS.get_or_init(|| {
        (0..GRANT_LOCK_STRIPES)
            .map(|_| tokio::sync::Mutex::new(()))
            .collect::<Vec<_>>()
            .into_boxed_slice()
    });
    let idx = slot_stripe_index(spec) % stripes.len();
    &stripes[idx]
}

fn slot_stripe_index(spec: &InviteGrantSpec) -> usize {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in [
        spec.server_id.as_bytes(),
        spec.remote_user_id.as_bytes(),
        spec.library_id.as_bytes(),
    ] {
        for &b in part {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash as usize
}

/// Explicit, resolved remote access grant target for an invite redemption.
#[derive(Clone, Debug)]
pub struct InviteGrantSpec {
    pub redemption_id: String,
    pub invite_id: String,
    pub user_id: String,
    pub server_id: String,
    pub remote_user_id: String,
    pub library_id: String,
    pub expires_at: DateTime<Utc>,
}

/// Durable lifecycle state for an invitation library grant.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum InviteGrantState {
    Pending,
    Claimed,
    Preexisting,
    Owned,
    Revoking,
    Revoked,
}

impl InviteGrantState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Claimed => "claimed",
            Self::Preexisting => "preexisting",
            Self::Owned => "owned",
            Self::Revoking => "revoking",
            Self::Revoked => "revoked",
        }
    }

    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "pending" => Ok(Self::Pending),
            "claimed" => Ok(Self::Claimed),
            "preexisting" => Ok(Self::Preexisting),
            "owned" => Ok(Self::Owned),
            "revoking" => Ok(Self::Revoking),
            "revoked" => Ok(Self::Revoked),
            other => Err(MonarrError::Database(format!(
                "invalid invitation_grants state '{other}'"
            ))),
        }
    }
}

/// Remote membership observation scoped to server, principal, library, and grant receipt.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MembershipObservation {
    Absent,
    Other,
    Owned,
    Unknown,
}

/// Transport adapter for observing, ensuring, and removing scoped remote library membership.
#[async_trait]
pub trait InviteGrantTransport: Send + Sync {
    async fn observe(&self, spec: &InviteGrantSpec, receipt: &str)
        -> Result<MembershipObservation>;
    async fn ensure(&self, spec: &InviteGrantSpec, receipt: &str) -> Result<()>;
    async fn remove(&self, spec: &InviteGrantSpec, receipt: &str) -> Result<()>;
}

struct GrantRow {
    id: String,
    invite_id: String,
    user_id: String,
    expires_at: DateTime<Utc>,
    state: InviteGrantState,
    updated_at: DateTime<Utc>,
}

enum InitOutcome {
    Existing { row: GrantRow, should_revoke: bool },
    AlreadyRevoked,
}

enum ClaimOutcome {
    Claimed,
    Revoked,
    StalePending,
}

impl AuthService {
    /// Reconcile a durable invitation grant against local validity and remote membership state.
    pub async fn reconcile_invite_grant(
        &self,
        spec: &InviteGrantSpec,
        revoke: bool,
        transport: &dyn InviteGrantTransport,
    ) -> Result<InviteGrantState> {
        validate_spec(spec)?;
        let _slot_guard = grant_slot_lock(spec).lock().await;

        let (row, should_revoke) = match self.load_or_init_grant(spec, revoke).await? {
            InitOutcome::AlreadyRevoked => return Ok(InviteGrantState::Revoked),
            InitOutcome::Existing { row, should_revoke } => (row, should_revoke),
        };

        if row.state == InviteGrantState::Revoked {
            return Ok(InviteGrantState::Revoked);
        }

        if should_revoke || row.state == InviteGrantState::Revoking {
            return self.reconcile_revoke(spec, &row, transport).await;
        }

        match row.state {
            InviteGrantState::Preexisting => Ok(InviteGrantState::Preexisting),
            InviteGrantState::Owned => Ok(InviteGrantState::Owned),
            InviteGrantState::Pending => self.reconcile_pending(spec, &row, transport).await,
            InviteGrantState::Claimed => self.recover_claimed(spec, &row, transport).await,
            InviteGrantState::Revoking | InviteGrantState::Revoked => unreachable!(),
        }
    }

    async fn reconcile_pending(
        &self,
        spec: &InviteGrantSpec,
        row: &GrantRow,
        transport: &dyn InviteGrantTransport,
    ) -> Result<InviteGrantState> {
        let obs = transport.observe(spec, &row.id).await?;
        match obs {
            MembershipObservation::Owned => {
                if !self
                    .try_cas_state(&row.id, InviteGrantState::Pending, InviteGrantState::Owned)
                    .await?
                {
                    return self
                        .converge_after_stale_pending(spec, &row.id, transport)
                        .await;
                }
                Ok(InviteGrantState::Owned)
            }
            MembershipObservation::Other => {
                if !self
                    .try_cas_state(
                        &row.id,
                        InviteGrantState::Pending,
                        InviteGrantState::Preexisting,
                    )
                    .await?
                {
                    return self
                        .converge_after_stale_pending(spec, &row.id, transport)
                        .await;
                }
                Ok(InviteGrantState::Preexisting)
            }
            MembershipObservation::Unknown => Err(MonarrError::Policy(
                "remote membership state is unknown; holding pending grant".into(),
            )),
            MembershipObservation::Absent => {
                match self.claim_pending_grant(&row.id, spec).await? {
                    ClaimOutcome::Revoked => return Ok(InviteGrantState::Revoked),
                    ClaimOutcome::StalePending => {
                        return self
                            .converge_after_stale_pending(spec, &row.id, transport)
                            .await;
                    }
                    ClaimOutcome::Claimed => {}
                }
                transport.ensure(spec, &row.id).await?;
                match transport.observe(spec, &row.id).await? {
                    MembershipObservation::Owned => {
                        self.cas_state(&row.id, InviteGrantState::Claimed, InviteGrantState::Owned)
                            .await?;
                        Ok(InviteGrantState::Owned)
                    }
                    MembershipObservation::Absent
                    | MembershipObservation::Other
                    | MembershipObservation::Unknown => Err(MonarrError::Policy(
                        "post-ensure grant readback not owned; holding claimed".into(),
                    )),
                }
            }
        }
    }

    async fn recover_claimed(
        &self,
        spec: &InviteGrantSpec,
        row: &GrantRow,
        transport: &dyn InviteGrantTransport,
    ) -> Result<InviteGrantState> {
        let obs = transport.observe(spec, &row.id).await?;
        match obs {
            MembershipObservation::Owned => {
                self.cas_state(&row.id, InviteGrantState::Claimed, InviteGrantState::Owned)
                    .await?;
                Ok(InviteGrantState::Owned)
            }
            MembershipObservation::Absent => {
                let lease_expired = (Utc::now() - row.updated_at).num_seconds() >= CLAIM_LEASE_SECS;
                if lease_expired {
                    self.cas_state(
                        &row.id,
                        InviteGrantState::Claimed,
                        InviteGrantState::Pending,
                    )
                    .await?;
                    Box::pin(self.reconcile_pending(spec, row, transport)).await
                } else {
                    Err(MonarrError::Policy(
                        "claimed grant readback not owned; holding without blind retry".into(),
                    ))
                }
            }
            MembershipObservation::Other | MembershipObservation::Unknown => {
                Err(MonarrError::Policy(
                    "claimed grant readback not owned; holding without blind retry".into(),
                ))
            }
        }
    }

    async fn reconcile_revoke(
        &self,
        spec: &InviteGrantSpec,
        row: &GrantRow,
        transport: &dyn InviteGrantTransport,
    ) -> Result<InviteGrantState> {
        match row.state {
            InviteGrantState::Pending | InviteGrantState::Preexisting => {
                self.cas_state(&row.id, row.state, InviteGrantState::Revoked)
                    .await?;
                Ok(InviteGrantState::Revoked)
            }
            InviteGrantState::Revoked => Ok(InviteGrantState::Revoked),
            InviteGrantState::Claimed => {
                let obs = transport.observe(spec, &row.id).await?;
                match obs {
                    MembershipObservation::Absent => {
                        let lease_expired =
                            (Utc::now() - row.updated_at).num_seconds() >= CLAIM_LEASE_SECS;
                        if lease_expired {
                            // Claim lease expired and remote membership is absent:
                            // converge to Revoked so the active-scope unique index cannot deadlock.
                            self.cas_state(
                                &row.id,
                                InviteGrantState::Claimed,
                                InviteGrantState::Revoked,
                            )
                            .await?;
                            Ok(InviteGrantState::Revoked)
                        } else {
                            Err(MonarrError::Policy(
                                "claimed grant readback is absent during revocation; may still be in flight, holding"
                                    .into(),
                            ))
                        }
                    }
                    MembershipObservation::Owned => {
                        self.cas_state(
                            &row.id,
                            InviteGrantState::Claimed,
                            InviteGrantState::Revoking,
                        )
                        .await?;
                        self.finish_revoking(spec, &row.id, transport).await
                    }
                    MembershipObservation::Other | MembershipObservation::Unknown => {
                        Err(MonarrError::Policy(
                            "claimed grant revocation readback unavailable or conflicting; holding"
                                .into(),
                        ))
                    }
                }
            }
            InviteGrantState::Owned => {
                self.cas_state(&row.id, InviteGrantState::Owned, InviteGrantState::Revoking)
                    .await?;
                self.finish_revoking(spec, &row.id, transport).await
            }
            InviteGrantState::Revoking => self.finish_revoking(spec, &row.id, transport).await,
        }
    }

    async fn finish_revoking(
        &self,
        spec: &InviteGrantSpec,
        grant_id: &str,
        transport: &dyn InviteGrantTransport,
    ) -> Result<InviteGrantState> {
        match transport.observe(spec, grant_id).await? {
            MembershipObservation::Absent => {
                self.cas_state(
                    grant_id,
                    InviteGrantState::Revoking,
                    InviteGrantState::Revoked,
                )
                .await?;
                return Ok(InviteGrantState::Revoked);
            }
            MembershipObservation::Owned => {}
            MembershipObservation::Other | MembershipObservation::Unknown => {
                return Err(MonarrError::Policy(
                    "revoking grant readback unavailable or conflicting; holding".into(),
                ));
            }
        }

        transport.remove(spec, grant_id).await?;

        match transport.observe(spec, grant_id).await? {
            MembershipObservation::Absent => {
                self.cas_state(
                    grant_id,
                    InviteGrantState::Revoking,
                    InviteGrantState::Revoked,
                )
                .await?;
                Ok(InviteGrantState::Revoked)
            }
            MembershipObservation::Owned
            | MembershipObservation::Other
            | MembershipObservation::Unknown => Err(MonarrError::Policy(
                "grant removal not confirmed absent on readback; holding revoking".into(),
            )),
        }
    }

    async fn load_or_init_grant(
        &self,
        spec: &InviteGrantSpec,
        revoke: bool,
    ) -> Result<InitOutcome> {
        let spec = spec.clone();
        self.db
            .with_conn(move |conn| {
                let now = Utc::now();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let existing = query_grant_row(&tx, &spec)?;
                let local_valid = is_redemption_active(&tx, &spec, now)?;

                if let Some(row) = existing {
                    if row.invite_id != spec.invite_id || row.user_id != spec.user_id {
                        return Err(MonarrError::Policy(
                            "grant identity mismatch: rebind is forbidden".into(),
                        ));
                    }
                    if row.state == InviteGrantState::Revoked {
                        return Ok(InitOutcome::AlreadyRevoked);
                    }
                    let should_revoke = revoke
                        || !local_valid
                        || row.expires_at <= now
                        || spec.expires_at <= now;
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    return Ok(InitOutcome::Existing { row, should_revoke });
                }

                if revoke {
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    return Ok(InitOutcome::AlreadyRevoked);
                }

                if !local_valid || spec.expires_at <= now {
                    return Err(MonarrError::Policy(
                        "redemption, user, or invite is invalid or expired".into(),
                    ));
                }

                let active_conflict: Option<String> = tx
                    .query_row(
                        "SELECT id FROM invitation_grants
                         WHERE server_id = ?1 AND remote_user_id = ?2 AND library_id = ?3
                           AND state != 'revoked'",
                        params![spec.server_id, spec.remote_user_id, spec.library_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if active_conflict.is_some() {
                    return Err(MonarrError::Policy(
                        "target already has an active non-revoked invite grant".into(),
                    ));
                }

                let alt_remote_conflict: Option<String> = tx
                    .query_row(
                        "SELECT id FROM invitation_grants
                         WHERE redemption_id = ?1 AND server_id = ?2 AND library_id = ?3
                           AND remote_user_id != ?4 AND state != 'revoked'",
                        params![
                            spec.redemption_id,
                            spec.server_id,
                            spec.library_id,
                            spec.remote_user_id,
                        ],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if alt_remote_conflict.is_some() {
                    return Err(MonarrError::Policy(
                        "redemption already has an active invite grant for an alternate remote user on this server and library"
                            .into(),
                    ));
                }

                let id = Uuid::new_v4().to_string();
                let now_s = now.to_rfc3339();
                let exp_s = spec.expires_at.to_rfc3339();
                tx.execute(
                    "INSERT INTO invitation_grants (
                        id, redemption_id, invite_id, user_id, server_id,
                        remote_user_id, library_id, expires_at, state, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?10)",
                    params![
                        id,
                        spec.redemption_id,
                        spec.invite_id,
                        spec.user_id,
                        spec.server_id,
                        spec.remote_user_id,
                        spec.library_id,
                        exp_s,
                        now_s,
                        now_s,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;

                let row = GrantRow {
                    id,
                    invite_id: spec.invite_id,
                    user_id: spec.user_id,
                    expires_at: spec.expires_at,
                    state: InviteGrantState::Pending,
                    updated_at: now,
                };
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(InitOutcome::Existing {
                    row,
                    should_revoke: false,
                })
            })
            .await
    }

    async fn claim_pending_grant(
        &self,
        grant_id: &str,
        spec: &InviteGrantSpec,
    ) -> Result<ClaimOutcome> {
        let id = grant_id.to_string();
        let spec = spec.clone();
        self.db
            .with_conn(move |conn| {
                let now = Utc::now();
                let now_s = now.to_rfc3339();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let row = query_grant_row_by_id(&tx, &id)?;
                if row.invite_id != spec.invite_id || row.user_id != spec.user_id {
                    return Err(MonarrError::Policy(
                        "grant identity mismatch: rebind is forbidden".into(),
                    ));
                }

                let local_valid = is_redemption_active(&tx, &spec, now)?;
                let expired = row.expires_at <= now || spec.expires_at <= now;
                let (next_state, outcome) = if !local_valid || expired {
                    (InviteGrantState::Revoked, ClaimOutcome::Revoked)
                } else {
                    (InviteGrantState::Claimed, ClaimOutcome::Claimed)
                };

                let n = tx
                    .execute(
                        "UPDATE invitation_grants
                         SET state = ?2, updated_at = ?3
                         WHERE id = ?1 AND state = 'pending'",
                        params![id, next_state.as_str(), now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if n != 1 {
                    tx.commit()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    return Ok(ClaimOutcome::StalePending);
                }

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(outcome)
            })
            .await
    }

    async fn converge_after_stale_pending(
        &self,
        spec: &InviteGrantSpec,
        grant_id: &str,
        transport: &dyn InviteGrantTransport,
    ) -> Result<InviteGrantState> {
        let id = grant_id.to_string();
        let spec_c = spec.clone();
        let (row, should_revoke) = self
            .db
            .with_conn(move |conn| {
                let now = Utc::now();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let row = query_grant_row_by_id(&tx, &id)?;
                if row.invite_id != spec_c.invite_id || row.user_id != spec_c.user_id {
                    return Err(MonarrError::Policy(
                        "grant identity mismatch: rebind is forbidden".into(),
                    ));
                }
                let local_valid = is_redemption_active(&tx, &spec_c, now)?;
                let should_revoke =
                    !local_valid || row.expires_at <= now || spec_c.expires_at <= now;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((row, should_revoke))
            })
            .await?;

        if row.state == InviteGrantState::Revoked {
            return Ok(InviteGrantState::Revoked);
        }
        if should_revoke || row.state == InviteGrantState::Revoking {
            return self.reconcile_revoke(spec, &row, transport).await;
        }

        match row.state {
            InviteGrantState::Preexisting => Ok(InviteGrantState::Preexisting),
            InviteGrantState::Owned => Ok(InviteGrantState::Owned),
            InviteGrantState::Claimed => self.recover_claimed(spec, &row, transport).await,
            InviteGrantState::Pending => Err(MonarrError::Policy(
                "concurrent state change on pending invite grant".into(),
            )),
            InviteGrantState::Revoking | InviteGrantState::Revoked => unreachable!(),
        }
    }

    async fn try_cas_state(
        &self,
        grant_id: &str,
        expected: InviteGrantState,
        next: InviteGrantState,
    ) -> Result<bool> {
        let id = grant_id.to_string();
        let now_s = Utc::now().to_rfc3339();
        let changed = self
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let n = tx
                    .execute(
                        "UPDATE invitation_grants
                         SET state = ?3, updated_at = ?4
                         WHERE id = ?1 AND state = ?2",
                        params![id, expected.as_str(), next.as_str(), now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(n)
            })
            .await?;
        Ok(changed == 1)
    }

    async fn cas_state(
        &self,
        grant_id: &str,
        expected: InviteGrantState,
        next: InviteGrantState,
    ) -> Result<()> {
        if !self.try_cas_state(grant_id, expected, next).await? {
            return Err(MonarrError::Policy(format!(
                "concurrent state change on invite grant '{grant_id}' (expected {})",
                expected.as_str()
            )));
        }
        Ok(())
    }
}

fn validate_spec(spec: &InviteGrantSpec) -> Result<()> {
    let fields = [
        ("redemption_id", spec.redemption_id.as_str()),
        ("invite_id", spec.invite_id.as_str()),
        ("user_id", spec.user_id.as_str()),
        ("server_id", spec.server_id.as_str()),
        ("remote_user_id", spec.remote_user_id.as_str()),
        ("library_id", spec.library_id.as_str()),
    ];
    for (name, val) in fields {
        if val.trim().is_empty() {
            return Err(MonarrError::Policy(format!(
                "invite grant field '{name}' must not be blank"
            )));
        }
    }
    Ok(())
}

fn parse_utc_rfc3339(raw: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| MonarrError::Database(format!("invalid RFC3339 timestamp '{raw}': {e}")))
}

fn query_grant_row(conn: &Connection, spec: &InviteGrantSpec) -> Result<Option<GrantRow>> {
    let row = conn
        .query_row(
            "SELECT id, invite_id, user_id, expires_at, state, updated_at
             FROM invitation_grants
             WHERE redemption_id = ?1 AND server_id = ?2 AND remote_user_id = ?3 AND library_id = ?4",
            params![
                spec.redemption_id,
                spec.server_id,
                spec.remote_user_id,
                spec.library_id,
            ],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;

    match row {
        Some((id, invite_id, user_id, expires_at_s, state_s, updated_at_s)) => Ok(Some(GrantRow {
            id,
            invite_id,
            user_id,
            expires_at: parse_utc_rfc3339(&expires_at_s)?,
            state: InviteGrantState::parse(&state_s)?,
            updated_at: parse_utc_rfc3339(&updated_at_s)?,
        })),
        None => Ok(None),
    }
}

fn query_grant_row_by_id(conn: &Connection, id: &str) -> Result<GrantRow> {
    let (invite_id, user_id, expires_at_s, state_s, updated_at_s) = conn
        .query_row(
            "SELECT invite_id, user_id, expires_at, state, updated_at
             FROM invitation_grants
             WHERE id = ?1",
            params![id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        )
        .map_err(|e| MonarrError::Database(e.to_string()))?;

    Ok(GrantRow {
        id: id.to_string(),
        invite_id,
        user_id,
        expires_at: parse_utc_rfc3339(&expires_at_s)?,
        state: InviteGrantState::parse(&state_s)?,
        updated_at: parse_utc_rfc3339(&updated_at_s)?,
    })
}

fn is_redemption_active(
    conn: &Connection,
    spec: &InviteGrantSpec,
    now: DateTime<Utc>,
) -> Result<bool> {
    let row = conn
        .query_row(
            "SELECT u.enabled, i.expires_at
             FROM user_invite_redemptions r
             JOIN users u ON u.id = r.user_id
             JOIN user_invites i ON i.id = r.invite_id
             WHERE r.id = ?1 AND r.invite_id = ?2 AND r.user_id = ?3",
            params![spec.redemption_id, spec.invite_id, spec.user_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))?;

    let Some((enabled, invite_expires_s)) = row else {
        return Ok(false);
    };
    if enabled == 0 {
        return Ok(false);
    }
    if let Some(exp_s) = invite_expires_s {
        match DateTime::parse_from_rfc3339(&exp_s) {
            Ok(dt) if dt.with_timezone(&Utc) > now => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}
