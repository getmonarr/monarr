//! Member confirmation and offline settlement on the private control socket.
//! The transfer endpoint cannot call this handler. A payment authority key
//! never lives on the recipient. Only the local profile can acknowledge.
mod consent;
use crate::auth::Auth;
use crate::journal::Result;
use crate::local::private_file;
use clap::Subcommand;
use monarr_storage::payload::guard_legacy_path;
use monarr_swarm::rewards::correction::{Action, Adjustment, Order};
use monarr_swarm::rewards::{Claim, Member, Policy, SettlementAccess};
use monarr_swarm::SwarmModule;
use monarr_swarm_econ::mint::rescue_supplement_mbp_per_hour;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(crate) fn parse_action(raw: &str) -> std::result::Result<Action, &'static str> {
    match raw {
        "reverse" => Ok(Action::Reverse),
        "restore" => Ok(Action::Restore),
        _ => Err("expected reverse or restore"),
    }
}

#[derive(Subcommand, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Show availability. Settlement never runs in the background.
    Status {},
    /// Show your signed private service totals and ribbon progress.
    Progress {},
    /// Compare your rescue ledger to the private progress card. Only --execute signs a report.
    AuditWallet {
        #[arg(long)]
        #[serde(default)]
        execute: bool,
    },
    /// Browse current signed offers for this membership without preparing consent.
    Offers {
        /// Continue after the last visible offer on the previous page.
        #[arg(long)]
        after: Option<String>,
    },
    /// Verify a private offer and display the exact terms before consent.
    Offer {
        #[arg(long)]
        id: String,
    },
    /// Sign the offer just previewed in this session. No transfer or payment.
    Accept {
        #[arg(long)]
        id: String,
        /// Exact confirmation_sha256 from the current offer preview.
        #[arg(long)]
        confirm: String,
    },
    /// Verify the private authority's historical receipt against your consent.
    Commitment {
        #[arg(long)]
        id: String,
    },
    /// Check a signed correction. Apply and acknowledge only with --post.
    Correct {
        #[arg(long)]
        id: String,
        #[arg(long, value_parser=parse_action)]
        action: Action,
        #[arg(long)]
        #[serde(default)]
        post: bool,
    },
    /// Audit a prior posting and write its private signed acknowledgment.
    Acknowledge {
        #[arg(long)]
        id: String,
    },
    /// Recover the signed receipt of a recorded correction without posting.
    AcknowledgeCorrection {
        #[arg(long)]
        id: String,
        #[arg(long, value_parser=parse_action)]
        action: Action,
    },
    /// Estimate a full-edition supplement. Always non-posting.
    Quote {
        #[arg(long)]
        size_bytes: u64,
        #[arg(long)]
        seeds: u32,
        #[arg(long)]
        #[serde(default)]
        audio_or_ebook: bool,
    },
    /// Verify a private, independently signed award file. Shadow by default.
    Settle {
        #[arg(long)]
        id: String,
        /// Request posting. A separately signed policy must permit this.
        #[arg(long)]
        #[serde(default)]
        post: bool,
    },
}

pub struct Rewards {
    profile: PathBuf,
    previews: consent::Previews,
}

fn document<T: serde::de::DeserializeOwned>(path: &Path, max: u64) -> Result<T> {
    guard_legacy_path(path).map_err(|_| "reward_document_held")?;
    let mut raw = Vec::new();
    private_file(path, false)
        .map_err(|_| "reward_document_unavailable")?
        .take(max + 1)
        .read_to_end(&mut raw)
        .map_err(|_| "reward_document_unavailable")?;
    if raw.len() as u64 > max {
        return Err("reward_document_oversized");
    }
    serde_json::from_slice(&raw).map_err(|_| "invalid_reward_document")
}

impl Rewards {
    pub fn open(profile: &Path) -> io::Result<Self> {
        Ok(Self {
            profile: profile.canonicalize()?,
            previews: Default::default(),
        })
    }

    fn confirm_correction(
        &self,
        adjustment: &Adjustment,
        member: &Member,
        access: impl SettlementAccess,
        journal: &Mutex<crate::journal::Journal>,
    ) -> Result<()> {
        let ack = {
            let guard = journal.lock().map_err(|_| "journal_unavailable")?;
            access.with_session(member, || adjustment.acknowledge(&guard.signer))?
        };
        let bytes = serde_json::to_vec(&ack).map_err(|_| "reward_document_held")?;
        crate::allocation::write_document(
            &self.profile,
            &format!("correction-ack-{}-{}.json", ack.action.as_str(), ack.id),
            &bytes,
            true,
        )
        .map_err(|_| "reward_document_held")
    }

    pub async fn execute(
        &self,
        command: Command,
        auth: &Auth,
        swarm: &SwarmModule,
        journal: &Mutex<crate::journal::Journal>,
    ) -> Result<Value> {
        let policy_path = self.profile.join("rewards-policy.json");
        match command {
            Command::Progress {} | Command::AuditWallet { .. } => {
                let (member, access) = auth.reward_access()?;
                let held = if matches!(command, Command::Progress {}) {
                    "service_progress_held"
                } else {
                    "reward_wallet_audit_held"
                };
                let policy = document(&policy_path, 16 * 1024).map_err(|_| held)?;
                let trust =
                    document(&self.profile.join("reward-trust.json"), 4096).map_err(|_| held)?;
                let card = document(&self.profile.join("service-progress.json"), 32 * 1024)
                    .map_err(|_| held)?;
                if let Command::AuditWallet { execute } = command {
                    use sha2::{Digest, Sha256};
                    let audit = swarm
                        .audit_rescue_wallet(member.clone(), trust, policy, card, access.clone())
                        .await
                        .map_err(|_| held)?;
                    let document = if execute {
                        let report = {
                            let guard = journal.lock().map_err(|_| held)?;
                            access
                                .with_session(&member, || audit.sign(&guard.signer))
                                .map_err(|_| held)?
                        };
                        let bytes = serde_json::to_vec(&report).map_err(|_| held)?;
                        let name =
                            format!("wallet-audit-{}.json", hex::encode(Sha256::digest(&bytes)));
                        crate::allocation::batch::publish(&self.profile, &name, &report)
                            .map_err(|_| held)?;
                        Some(name)
                    } else {
                        None
                    };
                    return Ok(json!({"ok":true, "preview":!execute, "document":document,
                        "posted":false,"totals":audit.totals()}));
                }
                let view = swarm
                    .private_progress(member, trust, policy, card, access)
                    .await
                    .map_err(|_| held)?;
                Ok(json!({"ok":true,"private":true,"progress":view}))
            }
            Command::Offers { after } => self.offers(auth, after).await,
            Command::Offer { id } => self.consent(auth, id, None).await,
            Command::Accept { id, confirm } => self.consent(auth, id, Some(confirm)).await,
            Command::Commitment { id } => self.commitment(auth, &id),
            Command::Status {} => Ok(json!({
                "ok":true,"default":"shadow","automatic":false,
                "policy_present":policy_path.try_exists().unwrap_or(false)
            })),
            Command::Quote {
                size_bytes,
                seeds,
                audio_or_ebook,
            } => Ok(json!({
                "ok":true,"posted":false,"estimate_only":true,
                "supplement_mbp_per_hour":rescue_supplement_mbp_per_hour(size_bytes,audio_or_ebook,seeds)
            })),
            Command::Settle { ref id, .. }
            | Command::Correct { ref id, .. }
            | Command::AcknowledgeCorrection { ref id, .. }
            | Command::Acknowledge { ref id } => {
                if !crate::control::valid_id(id) {
                    return Err("invalid_reward_id");
                }
                let (member, access) = auth.reward_access()?;
                let claim: Claim =
                    document(&self.profile.join(format!("reward-{id}.json")), 96 * 1024)?;
                if &claim.award.id != id {
                    return Err("wrong_reward_id");
                }
                if let Command::AcknowledgeCorrection { action, .. } = command {
                    let recorded = swarm
                        .rescue_correction_posting(member.clone(), claim, action)
                        .await?;
                    self.confirm_correction(&recorded, &member, access, journal)?;
                    return Ok(json!({"ok":true,"id":id,"action":action,
                        "acknowledged":true,"amount_mbp":recorded.amount_mbp}));
                }
                if let Command::Correct { action, post, .. } = command {
                    let label = action.as_str();
                    let order: Order = document(
                        &self.profile.join(format!("correction-{label}-{id}.json")),
                        16 * 1024,
                    )?;
                    if order.action() != action || &order.review.decision.id != id {
                        return Err("reward_correction_held");
                    }
                    let policy: Policy = document(&policy_path, 16 * 1024)?;
                    let adjustment = swarm
                        .correct_rescue(member.clone(), policy, claim, order, post, access)
                        .await?;
                    let reply = json!({"ok":true,"id":id,"action":action,"posted":adjustment.posted,
                        "replayed":adjustment.replayed,"shortfall_mbp":adjustment.shortfall_mbp,
                        "amount_mbp":adjustment.amount_mbp});
                    // A preview never creates or repairs a receipt, including
                    // after an earlier successful posting.
                    if post && adjustment.posted {
                        let (current, access) = auth.reward_access()?;
                        if current != member {
                            return Err("reward_authority_held");
                        }
                        self.confirm_correction(&adjustment, &member, access, journal)?;
                    }
                    return Ok(reply);
                }
                let Command::Settle { post, .. } = command else {
                    let posting = swarm.rescue_posting(member.clone(), claim).await?;
                    let ack = {
                        let guard = journal.lock().map_err(|_| "journal_unavailable")?;
                        access.with_session(&member, || posting.acknowledge(&guard.signer))?
                    };
                    let bytes = serde_json::to_vec(&ack).map_err(|_| "reward_document_held")?;
                    crate::allocation::write_document(
                        &self.profile,
                        &format!("ack-{id}.json"),
                        &bytes,
                        true,
                    )
                    .map_err(|_| "reward_document_held")?;
                    return Ok(
                        json!({"ok":true,"id":id,"acknowledged":true,"amount_mbp":ack.amount_mbp}),
                    );
                };
                let policy: Policy = document(&policy_path, 16 * 1024)?;
                let receipt = swarm
                    .settle_rescue(member, policy, claim, post, access)
                    .await?;
                Ok(json!({"ok":true,"receipt":receipt}))
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/reward_checks/mod.rs"]
mod tests;
