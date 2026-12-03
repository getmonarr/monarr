use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::config::InvitesModuleConfig;
use monarr_core::{
    ArrModuleMeta, InviteRecord, LifecycleCoordinator, Module, ModuleId, MonarrError, Result,
};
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

/// User onboarding & expiring invite manager (Wizarr).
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
        let v = self.db.get_kv("wizarr_invites").await?;
        Ok(v.and_then(|x| serde_json::from_value(x).ok())
            .unwrap_or_default())
    }

    pub async fn list_redemptions(&self) -> Result<Vec<InviteRedemptionResult>> {
        let v = self.db.get_kv("wizarr_redemptions").await?;
        Ok(v.and_then(|x| serde_json::from_value(x).ok())
            .unwrap_or_default())
    }

    pub async fn create_invite(
        &self,
        created_by: &str,
        max_uses: Option<u32>,
        expiry_hours: Option<u64>,
    ) -> Result<InviteRecord> {
        let _guard = self.lock.lock().await;
        let mut list = self.list_invites().await?;
        let code = generate_invite_code();
        let hrs = i64::try_from(expiry_hours.unwrap_or(self.cfg.default_expiry_hours).max(1))
            .unwrap_or(72);
        let rec = InviteRecord {
            id: Uuid::new_v4().to_string(),
            code,
            created_by: created_by.to_string(),
            expires_at: Some(Utc::now() + ChronoDuration::hours(hrs)),
            max_uses: max_uses.unwrap_or(1).max(1),
            uses: 0,
        };
        list.insert(0, rec.clone());
        let val = serde_json::to_value(&list).map_err(|e| MonarrError::Internal(e.to_string()))?;
        self.db.set_kv("wizarr_invites", &val).await?;
        Ok(rec)
    }

    /// Redeem an onboarding invite code without user metadata (preserves existing control-plane API).
    pub async fn redeem_invite(&self, code: &str) -> Result<InviteRecord> {
        self.redeem_invite_core(code, None)
            .await
            .map(|res| res.invite)
    }

    /// Redeem an onboarding invite code for a specific `username` and `email`, enforcing
    /// `expires_at` and `max_uses` atomically under the engine lock and recording the redemption.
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
        let trimmed_code = code.trim();
        if trimmed_code.is_empty() {
            return Err(MonarrError::Parse("invite code must not be empty".into()));
        }

        let (username, email) = match user_info {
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
                (ut.to_string(), et.to_string())
            }
            None => (String::new(), String::new()),
        };

        let _guard = self.lock.lock().await;
        let mut list = self.list_invites().await?;
        let now = Utc::now();
        let target = list
            .iter_mut()
            .find(|i| i.code.eq_ignore_ascii_case(trimmed_code))
            .ok_or_else(|| MonarrError::NotFound(format!("invite code '{trimmed_code}' not found")))?;
        if target.expires_at.is_some_and(|exp| exp <= now) {
            return Err(MonarrError::Policy("invite code has expired".into()));
        }
        if target.uses >= target.max_uses {
            return Err(MonarrError::Policy("invite code max uses exhausted".into()));
        }
        target.uses += 1;
        let remaining_uses = target.max_uses.saturating_sub(target.uses);
        let updated = target.clone();
        let val = serde_json::to_value(&list).map_err(|e| MonarrError::Internal(e.to_string()))?;
        self.db.set_kv("wizarr_invites", &val).await?;

        let result = InviteRedemptionResult {
            invite: updated,
            username,
            email,
            redeemed_at: now,
            remaining_uses,
        };

        if user_info.is_some() {
            let mut redemptions = self.list_redemptions().await?;
            redemptions.push(result.clone());
            let r_val = serde_json::to_value(&redemptions)
                .map_err(|e| MonarrError::Internal(e.to_string()))?;
            self.db.set_kv("wizarr_redemptions", &r_val).await?;
        }

        Ok(result)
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
