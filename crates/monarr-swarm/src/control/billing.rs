//! Only detached vouchers and mailbox authorization cross this boundary.
//! Neither the endpoint nor the mailbox credential can be specified by a caller.
use super::*;
use monarr_capmail::client::PublicOnlyDnsResolver;
use monarr_swarm_crypto::voucher::{SwarmVoucher, VoucherKind};
use reqwest::{Client, Url};
use std::{sync::Arc, time::Duration};

fn endpoint(path: &str) -> Result<(Client, Url)> {
    let raw = std::env::var("MONARR_SWARM_BILLING_ORIGIN")
        .map_err(|_| policy("hosted billing is not configured"))?;
    let mut url = Url::parse(&raw).map_err(|_| policy("invalid billing origin"))?;
    if url.scheme() != "https"
        || url.domain().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(policy(
            "billing requires an HTTPS DNS origin without credentials",
        ));
    }
    url.set_path(path);
    let client = Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(PublicOnlyDnsResolver))
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|_| policy("billing transport unavailable"))?;
    Ok((client, url))
}

async fn billing_json(mut response: reqwest::Response) -> Result<Value> {
    let json_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"));
    if response.status() != reqwest::StatusCode::OK || !json_type {
        return Err(policy("unexpected hosted billing response"));
    }
    let mut data = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| policy("incomplete billing response"))?
    {
        if data.len() + chunk.len() > 4096 {
            return Err(policy("oversized billing response"));
        }
        data.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&data).map_err(|_| policy("invalid billing response"))
}

fn check_receipt(body: &Value, kind: VoucherKind, now: DateTime<Utc>) -> Result<()> {
    let opaque = body["seat_id"]
        .as_str()
        .and_then(|s| s.strip_prefix("seat_"))
        .is_some_and(|s| {
            s.len() == 32
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        });
    let future = body["expires_at"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .is_some_and(|exp| exp > now);
    if !opaque || !future || body["voucher_kind"] != json!(kind) {
        return Err(policy(
            "unconfirmed voucher redemption; reconcile before retrying",
        ));
    }
    Ok(())
}

impl SwarmModule {
    pub(super) async fn ignition(&self) -> Result<Value> {
        if std::env::var_os("MONARR_SWARM_BILLING_ORIGIN").is_none() {
            return Ok(json!({"ignition_bucket":null,"strikes_paused":true}));
        }
        let (client, url) = endpoint("/api/v1/billing/ignition-status")?;
        let r = client
            .get(url)
            .send()
            .await
            .map_err(|_| policy("billing status unavailable"))?;
        let body = billing_json(r).await?;
        let bucket = required(&body, "bucket")?;
        if !matches!(bucket, "Ignited" | "495-499 (<5 left)" | "<5 left")
            && !(0..450)
                .step_by(25)
                .any(|i| bucket == format!("{i}-{}", i + 24))
            && !(450..495)
                .step_by(5)
                .any(|i| bucket == format!("{i}-{}", i + 4))
        {
            return Err(policy("invalid billing bucket"));
        }
        Ok(json!({"ignition_bucket":bucket,"strikes_paused":bucket!="Ignited"}))
    }
    pub(super) async fn redeem(
        &self,
        db: &SwarmDb,
        secret: Option<&SecretString>,
        key: Option<&SecretString>,
        dry: bool,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        let token = secret
            .ok_or_else(|| policy("voucher required via stdin or masked operator input"))?
            .expose_secret();
        let voucher = SwarmVoucher::decode(token).map_err(|_| policy("invalid voucher"))?;
        let member = db
            .member()
            .await?
            .ok_or_else(|| policy("enrollment required"))?;
        voucher
            .verify(&member.swarm, member.roster(), now)
            .map_err(|_| policy("voucher verification failed"))?;
        let first = DateTime::parse_from_rfc3339(&format!("{}-01T00:00:00Z", voucher.issued_month))
            .map_err(|_| policy("invalid voucher month"))?;
        if member.roster().len() < 4
            || first > now
            || voucher.expires_at <= now
            || voucher.expires_at > now + chrono::Duration::days(180)
            || voucher.expires_at.timestamp() > first.timestamp() + 211 * 86400
        {
            return Err(policy("voucher outside validity window"));
        }
        let earned = voucher.kind == VoucherKind::EarnedFreeYear;
        let id = member.id;
        let eligible = move |c: &mut rusqlite::Connection| {
            c.query_row("SELECT NOT EXISTS(SELECT 1 FROM swarm_member_state WHERE member_id=?1 AND unixepoch(free_year_last_claimed_at)>?2)",params![id,now.timestamp()-365*86400],|r|r.get::<_,bool>(0)).map_err(db_err)
        };
        if earned && !db.call_conn(eligible).await? {
            return Err(policy("annual voucher limit reached"));
        }
        if dry {
            return Ok(json!({"dry_run":true,"kind":voucher.kind,"expires_at":voucher.expires_at}));
        }
        let auth = key
            .ok_or_else(|| policy("billing mailbox credential missing from vault"))?
            .expose_secret();
        if !auth
            .strip_prefix("mbx_")
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(policy("invalid billing mailbox credential"));
        }
        let (client, url) = endpoint("/api/v1/billing/redeem-voucher")?;
        let stamp = now.to_rfc3339();
        if earned {
            let at = stamp.clone();
            let reserved=db.call_conn(move |c|c.execute("INSERT INTO swarm_member_state(member_id,free_year_last_claimed_at,updated_at)
                SELECT member_id,?1,?1 FROM swarm_identity WHERE singleton=1
                ON CONFLICT(member_id) DO UPDATE SET free_year_last_claimed_at=?1,updated_at=?1
                WHERE free_year_last_claimed_at IS NULL OR unixepoch(free_year_last_claimed_at)<=?2",
                params![at,now.timestamp()-365*86400]).map_err(db_err)).await?;
            if reserved != 1 {
                return Err(policy("annual voucher limit reached"));
            }
        }
        // A lost response may follow a successful remote commit. Retain the
        // reservation until reconciliation instead of retrying automatically.
        let res = client
            .post(url)
            .bearer_auth(auth)
            .json(&json!({"voucher_token":token}))
            .send()
            .await
            .map_err(|_| policy("billing outcome unknown; reconcile before retrying"))?;
        if !res.status().is_success() {
            if earned && res.status().is_client_error() && res.status().as_u16() != 408 {
                db.call_conn(move |c|c.execute("UPDATE swarm_member_state SET free_year_last_claimed_at=NULL WHERE member_id=(SELECT member_id FROM swarm_identity) AND free_year_last_claimed_at=?1",[stamp]).map(|_|()).map_err(db_err)).await?;
            }
            return Err(policy(if res.status().as_u16() == 409 {
                "voucher already redeemed or ineligible"
            } else {
                "billing redemption failed; check mailbox status"
            }));
        }
        let receipt = billing_json(res).await?;
        check_receipt(&receipt, voucher.kind, now)?;
        Ok(json!({"dry_run":false,"redeemed":true,"kind":voucher.kind}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn acknowledgement_requires_matching_kind_expiry_and_opaque_reference() {
        let now = Utc::now();
        let mut body = json!({"voucher_kind":"earned_free_year","seat_id":format!("seat_{}","a".repeat(32)),"expires_at":now+chrono::Duration::days(365)});
        check_receipt(&body, VoucherKind::EarnedFreeYear, now).unwrap();
        assert!(check_receipt(&body, VoucherKind::GiftASeat, now).is_err());
        body["expires_at"] = json!(now);
        assert!(check_receipt(&body, VoucherKind::EarnedFreeYear, now).is_err());
        assert!(check_receipt(&json!({"ok":true}), VoucherKind::GiftASeat, now).is_err());
    }
}
