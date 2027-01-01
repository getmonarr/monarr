//! Discover signed terms already delivered to this member. The seeder
//! count belongs to the quote, never to a live census. This path neither
//! creates a consent preview nor touches the transfer or spending journals.

use super::{check_dir, report, valid_id, Auth, Inputs, Result, Rewards, SettlementAccess, HELD};
use chrono::Utc;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

const PAGE: usize = 20;
const MAX_DOCUMENTS: usize = 4096;

// Only canonical IDs may become lookup keys. An unrelated profile entry,
// an invalid offer or a hidden member must never leak through the cursor.
fn candidates(dir: &Path, after: &str) -> Result<Vec<String>> {
    check_dir(dir)?;
    let mut ids = Vec::new();
    for entry in fs::read_dir(dir).map_err(|_| HELD)? {
        let name = entry.map_err(|_| HELD)?.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_prefix("offer-"))
            .and_then(|n| n.strip_suffix(".json"))
            .filter(|id| valid_id(id) && *id > after)
        else {
            continue;
        };
        if ids.len() == MAX_DOCUMENTS {
            return Err("reward_inbox_limit");
        }
        ids.push(id.to_owned());
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

impl Rewards {
    pub(in crate::rewards) async fn offers(
        &self,
        auth: &Auth,
        after: Option<String>,
    ) -> Result<Value> {
        if after.as_deref().is_some_and(|s| !valid_id(s)) {
            return Err("invalid_cursor");
        }
        let (member, access) = auth.reward_access()?;
        let root = self.profile.clone();
        let ids =
            tokio::task::spawn_blocking(move || candidates(&root, &after.unwrap_or_default()))
                .await
                .map_err(|_| HELD)??;
        let mut rows = Vec::with_capacity(PAGE);
        let mut next = None;
        let mut latest_start = i64::MIN;
        let mut earliest_end = i64::MAX;
        for id in ids {
            let dir = self.profile.clone();
            let Ok(inputs) = Inputs::open(&dir, &id) else {
                continue;
            };
            let q = &inputs.offer.quote;
            let start = q.grant.accepted_at;
            let end = q.valid_until.min(q.grant.term_end);
            // Do not let a malformed, expired or foreign delivery shadow
            // another valid offer, or create a preview just by inspecting it.
            if q.target != member
                || !(start..end).contains(&Utc::now().timestamp())
                || inputs
                    .offer
                    .preview(&inputs.trust, &inputs.policy, Utc::now().timestamp())
                    .is_err()
            {
                continue;
            }
            // Reuse the exact consent gates for the local issuer, current
            // lease, verified network and active release. Never use the signer.
            let grant = q.grant.clone();
            let policy = inputs.policy.clone();
            let key = inputs.key()?;
            let result = auth
                .with_reward_signer(&member, &grant, &policy, move |_, _| {
                    let maximum = inputs.check(&dir, &key)?;
                    let accepted = inputs.accepted(&dir, &format!("acceptance-{id}.json"))?;
                    Ok(report(&inputs.offer.quote, maximum, accepted, None, false))
                })
                .await;
            let Ok(row) = result else { continue };
            latest_start = latest_start.max(start);
            earliest_end = earliest_end.min(end);
            if rows.len() == PAGE {
                next = rows.last().map(|r: &Value| r["offer"]["id"].clone());
                break;
            }
            rows.push(row);
        }
        // One response cannot bridge a logout, renewed lease or expired
        // offer. Require a fresh page instead of returning stale terms.
        access.with_session(&member, || {
            if !(latest_start..earliest_end).contains(&Utc::now().timestamp()) {
                return Err("reward_expired");
            }
            Ok(json!({"ok":true,"offers":rows,"next":next,"posted":false,"transfer_started":false}))
        })
    }
}
