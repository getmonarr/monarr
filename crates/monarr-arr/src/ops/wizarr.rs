use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::config::InvitesModuleConfig;
use monarr_core::{
    ArrModuleMeta, InviteRecord, LifecycleCoordinator, Module, ModuleId, MonarrError, Result,
};
use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};
use monarr_db::Database;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InviteRedemptionResult {
    pub invite: InviteRecord,
    pub username: String,
    pub email: String,
    pub redeemed_at: DateTime<Utc>,
    pub remaining_uses: u32,
}

fn parse_dt(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn map_user_invite_row(row: &monarr_db::rusqlite::Row<'_>) -> monarr_db::rusqlite::Result<InviteRecord> {
    let exp_s: Option<String> = row.get(3)?;
    Ok(InviteRecord {
        id: row.get(0)?,
        code: row.get(1)?,
        created_by: row.get(2)?,
        expires_at: exp_s.as_deref().map(parse_dt),
        max_uses: u32::try_from(row.get::<_, i64>(4)?.max(1)).unwrap_or(1),
        uses: u32::try_from(row.get::<_, i64>(5)?.max(0)).unwrap_or(0),
    })
}

/// User onboarding & expiring invite manager (Wizarr) backed by `0022` `user_invites` and
/// `user_invite_redemptions` SQLite tables.
#[derive(Clone)]
pub struct InvitesEngine {
    cfg: InvitesModuleConfig,
    db: Database,
    lock: Arc<Mutex<()>>,
}

impl InvitesEngine {
    pub fn new(cfg: InvitesModuleConfig, db: Database) -> Self {
        Self {
            cfg,
            db,
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub async fn list_invites(&self) -> Result<Vec<InviteRecord>> {
        self.db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, code, created_by_label, expires_at, max_uses, uses
                         FROM user_invites
                         ORDER BY created_at DESC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], map_user_invite_row)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn list_redemptions(&self) -> Result<Vec<InviteRedemptionResult>> {
        self.db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT i.id, i.code, i.created_by_label, i.expires_at, i.max_uses, i.uses,
                                u.username, COALESCE(u.email, ''), r.redeemed_at
                         FROM user_invite_redemptions r
                         INNER JOIN user_invites i ON i.id = r.invite_id
                         INNER JOIN users u ON u.id = r.user_id
                         ORDER BY r.redeemed_at DESC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |row| {
                        let exp_s: Option<String> = row.get(3)?;
                        let max_uses = u32::try_from(row.get::<_, i64>(4)?.max(1)).unwrap_or(1);
                        let uses = u32::try_from(row.get::<_, i64>(5)?.max(0)).unwrap_or(0);
                        let redeemed_s: String = row.get(8)?;
                        Ok(InviteRedemptionResult {
                            invite: InviteRecord {
                                id: row.get(0)?,
                                code: row.get(1)?,
                                created_by: row.get(2)?,
                                expires_at: exp_s.as_deref().map(parse_dt),
                                max_uses,
                                uses,
                            },
                            username: row.get(6)?,
                            email: row.get(7)?,
                            redeemed_at: parse_dt(&redeemed_s),
                            remaining_uses: max_uses.saturating_sub(uses),
                        })
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn create_invite(
        &self,
        created_by: &str,
        max_uses: Option<u32>,
        expiry_hours: Option<u64>,
    ) -> Result<InviteRecord> {
        let _guard = self.lock.lock().await;
        let now = Utc::now();
        let code = generate_invite_code();
        let hrs = i64::try_from(expiry_hours.unwrap_or(self.cfg.default_expiry_hours).max(1))
            .unwrap_or(72);
        let rec = InviteRecord {
            id: Uuid::new_v4().to_string(),
            code,
            created_by: if created_by.trim().is_empty() {
                "admin".to_string()
            } else {
                created_by.trim().to_string()
            },
            expires_at: Some(now + ChronoDuration::hours(hrs)),
            max_uses: max_uses.unwrap_or(1).max(1),
            uses: 0,
        };
        let r = rec.clone();
        let now_s = now.to_rfc3339();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO user_invites (
                        id, code, created_by_user_id, created_by_label, assigned_role,
                        max_uses, uses, expires_at, created_at
                     ) VALUES (?1, ?2, NULL, ?3, 'requester', ?4, 0, ?5, ?6)",
                    params![
                        r.id,
                        r.code,
                        r.created_by,
                        i64::from(r.max_uses),
                        r.expires_at.map(|d| d.to_rfc3339()),
                        now_s,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;
        Ok(rec)
    }

    /// Redeem an onboarding invite code without user metadata (preserves existing control-plane API).
    pub async fn redeem_invite(&self, code: &str) -> Result<InviteRecord> {
        self.redeem_invite_core(code, None)
            .await
            .map(|res| res.invite)
    }

    /// Redeem an onboarding invite code for a specific `username` and `email`, enforcing
    /// `expires_at` and `max_uses` atomically in SQLite and recording `user_invite_redemptions`.
    pub async fn redeem_invite_for_user(
        &self,
        code: &str,
        username: &str,
        email: &str,
    ) -> Result<InviteRedemptionResult> {
        self.redeem_invite_core(code, Some((username, email))).await
    }

    async fn redeem_invite_core(
        &self,
        code: &str,
        user_info: Option<(&str, &str)>,
    ) -> Result<InviteRedemptionResult> {
        let trimmed_code = code.trim().to_string();
        if trimmed_code.is_empty() {
            return Err(MonarrError::Parse("invite code must not be empty".into()));
        }

        let user_pair = match user_info {
            Some((u, e)) => {
                let ut = u.trim();
                let et = e.trim();
                if ut.is_empty() {
                    return Err(MonarrError::Parse("username must not be empty".into()));
                }
                if et.is_empty() || !et.contains('@') {
                    return Err(MonarrError::Parse(
                        "email must be a valid address".into(),
                    ));
                }
                Some((ut.to_string(), et.to_string()))
            }
            None => None,
        };

        let _guard = self.lock.lock().await;
        let now = Utc::now();
        let now_s = now.to_rfc3339();
        let legacy_kv = self.db.get_kv("wizarr_invites").await.ok().flatten();

        let code_for_tx = trimmed_code.clone();
        let user_pair_tx = user_pair.clone();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let changed = tx
                    .execute(
                        "UPDATE user_invites
                         SET uses = uses + 1
                         WHERE code = ?1
                           AND uses < max_uses
                           AND (expires_at IS NULL OR expires_at > ?2)",
                        params![code_for_tx, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                if changed == 0 {
                    let existing = tx
                        .query_row(
                            "SELECT id, code, created_by_label, expires_at, max_uses, uses
                             FROM user_invites WHERE code = ?1",
                            params![code_for_tx],
                            map_user_invite_row,
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    if let Some(inv) = existing {
                        if inv.expires_at.is_some_and(|e| e <= now) {
                            return Err(MonarrError::Policy("invite code has expired".into()));
                        }
                        return Err(MonarrError::Policy("invite code max uses exhausted".into()));
                    }
                    // Compatibility check for legacy `kv_settings` (`wizarr_invites`) entries.
                    if let Some(val) = legacy_kv {
                        if let Ok(legacy_list) = serde_json::from_value::<Vec<InviteRecord>>(val) {
                            if let Some(inv) = legacy_list
                                .into_iter()
                                .find(|i| i.code.eq_ignore_ascii_case(&code_for_tx))
                            {
                                if inv.expires_at.is_some_and(|e| e <= now) {
                                    return Err(MonarrError::Policy(
                                        "invite code has expired".into(),
                                    ));
                                }
                                if inv.uses >= inv.max_uses {
                                    return Err(MonarrError::Policy(
                                        "invite code max uses exhausted".into(),
                                    ));
                                }
                            }
                        }
                    }
                    return Err(MonarrError::NotFound(format!(
                        "invite code '{code_for_tx}' not found"
                    )));
                }

                let inv = tx
                    .query_row(
                        "SELECT id, code, created_by_label, expires_at, max_uses, uses
                         FROM user_invites WHERE code = ?1",
                        params![code_for_tx],
                        map_user_invite_row,
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let (username, email) = if let Some((uname, uemail)) = user_pair_tx {
                    let existing_uid: Option<String> = tx
                        .query_row(
                            "SELECT id FROM users WHERE username = ?1 OR email = ?2 LIMIT 1",
                            params![uname, uemail],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let uid = if let Some(id) = existing_uid {
                        id
                    } else {
                        let new_uid = Uuid::new_v4().to_string();
                        tx.execute(
                            "INSERT INTO users (
                                id, username, email, role, auth_provider, enabled, created_at, updated_at
                             ) VALUES (?1, ?2, ?3, 'requester', 'local', 1, ?4, ?4)",
                            params![new_uid, uname, uemail, now_s],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        new_uid
                    };
                    tx.execute(
                        "INSERT INTO user_invite_redemptions (id, invite_id, user_id, redeemed_at)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![Uuid::new_v4().to_string(), inv.id, uid, now_s],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    (uname, uemail)
                } else {
                    (String::new(), String::new())
                };

                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;

                let remaining_uses = inv.max_uses.saturating_sub(inv.uses);
                Ok(InviteRedemptionResult {
                    invite: inv,
                    username,
                    email,
                    redeemed_at: now,
                    remaining_uses,
                })
            })
            .await
    }
}

fn generate_invite_code() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = rand::thread_rng();
    (0..8)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect()
}

#[async_trait]
impl LifecycleCoordinator for InvitesEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::Invites)
            .expect("wizarr metadata registered")
    }

    async fn evaluate_dry_run(&self) -> Result<Value> {
        let list = self.list_invites().await?;
        Ok(json!({ "invites": list }))
    }
}

#[async_trait]
impl Module for InvitesEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Invites
    }

    fn display_name(&self) -> &'static str {
        "User Onboarding & Invites (Wizarr)"
    }

    fn description(&self) -> &'static str {
        "Expiring multi-use onboarding invite token generator and redemption ledger"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(
            default_expiry_hours = self.cfg.default_expiry_hours,
            "wizarr invites module active"
        );
        cancel.cancelled().await;
        Ok(())
    }
}
