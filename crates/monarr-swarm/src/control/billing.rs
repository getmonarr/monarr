//! Only detached vouchers, activation proofs, and mailbox authorization cross this boundary.
//! Neither the endpoint nor the mailbox credential can be specified by a caller.
use super::*;
use monarr_capmail::client::PublicOnlyDnsResolver;
use monarr_swarm_crypto::voucher::{
    ActivationProofToken, CohortLaunchTicket, SwarmVoucher, VoucherKind,
};
use reqwest::{Client, StatusCode, Url};
use rusqlite::TransactionBehavior;
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};

const VOUCHER_NULLIFIER_DOMAIN: &[u8] = b"muddle.billing.voucher_nullifier.v1\0";

#[cfg(test)]
tokio::task_local! {
    static TEST_BILLING_ORIGIN: String;
}

fn voucher_nullifier_hex(voucher_id: Uuid) -> String {
    let mut hasher = Sha256::new();
    hasher.update(VOUCHER_NULLIFIER_DOMAIN);
    hasher.update(voucher_id.to_string().as_bytes());
    hex::encode(hasher.finalize())
}

fn is_opaque_seat_id(raw: &str) -> bool {
    raw.strip_prefix("seat_").is_some_and(|s| {
        s.len() == 32
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

fn is_valid_cohort_tier(raw: &str) -> bool {
    matches!(raw, "$0" | "$5" | "$10" | "$20")
}

fn is_valid_hosting_mode(raw: &str) -> bool {
    matches!(raw, "hosted" | "self_hosted")
}

fn is_valid_mbx_token(auth: &str) -> bool {
    auth.strip_prefix("mbx_")
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn require_mbx_token(key: Option<&SecretString>) -> Result<&str> {
    let auth = key
        .ok_or_else(|| policy("billing mailbox credential missing from vault"))?
        .expose_secret();
    if !is_valid_mbx_token(auth) {
        return Err(policy("invalid billing mailbox credential"));
    }
    Ok(auth)
}

fn endpoint(path: &str) -> Result<(Client, Url)> {
    #[cfg(test)]
    if let Ok(raw) = TEST_BILLING_ORIGIN.try_with(Clone::clone) {
        let mut url = Url::parse(&raw).map_err(|_| policy("invalid test billing origin"))?;
        if url.scheme() != "http"
            || url.host_str() != Some("127.0.0.1")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(policy(
                "test billing override must be http://127.0.0.1:<port>",
            ));
        }
        url.set_path(path);
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build()
            .map_err(|_| policy("billing transport unavailable"))?;
        return Ok((client, url));
    }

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

async fn billing_json_status(
    mut response: reqwest::Response,
    allowed: &[StatusCode],
) -> Result<Value> {
    let json_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"));
    if !allowed.contains(&response.status()) || !json_type {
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

async fn billing_json(response: reqwest::Response) -> Result<Value> {
    billing_json_status(response, &[StatusCode::OK]).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RedeemReceipt {
    seat_id: String,
    voucher_kind: VoucherKind,
    #[serde(default)]
    cohort_tier: Option<String>,
    expires_at: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReconcileReceipt {
    status: String,
    seat_id: Option<String>,
    voucher_kind: Option<VoucherKind>,
    #[serde(default)]
    cohort_tier: Option<String>,
    expires_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivatedSeatReceipt {
    seat_id: String,
    cohort_tier: String,
    hosting_mode: String,
    expires_at: Option<String>,
    activation_deadline: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmActivationReceipt {
    seat_id: String,
    activation_proof_claimed: bool,
    activated_at: String,
    expires_at: Option<String>,
}

fn check_receipt(body: &Value, kind: VoucherKind, now: DateTime<Utc>) -> Result<RedeemReceipt> {
    let receipt: RedeemReceipt = serde_json::from_value(body.clone())
        .map_err(|_| policy("unconfirmed voucher redemption; reconcile before retrying"))?;
    let future = DateTime::parse_from_rfc3339(&receipt.expires_at)
        .ok()
        .is_some_and(|exp| exp > now);
    let tier_ok = receipt
        .cohort_tier
        .as_deref()
        .is_none_or(is_valid_cohort_tier);
    if !is_opaque_seat_id(&receipt.seat_id) || !future || !tier_ok || receipt.voucher_kind != kind {
        return Err(policy(
            "unconfirmed voucher redemption; reconcile before retrying",
        ));
    }
    Ok(receipt)
}

fn check_reconcile_receipt(body: &Value, now: DateTime<Utc>) -> Result<ReconcileReceipt> {
    let receipt: ReconcileReceipt =
        serde_json::from_value(body.clone()).map_err(|_| policy("invalid reconcile response"))?;
    match receipt.status.as_str() {
        "redeemed" => {
            let seat_id = receipt
                .seat_id
                .as_deref()
                .ok_or_else(|| policy("reconcile redeemed receipt missing seat_id"))?;
            let _kind = receipt
                .voucher_kind
                .ok_or_else(|| policy("reconcile redeemed receipt missing voucher_kind"))?;
            let exp_raw = receipt
                .expires_at
                .as_deref()
                .ok_or_else(|| policy("reconcile redeemed receipt missing expires_at"))?;
            let future = DateTime::parse_from_rfc3339(exp_raw)
                .ok()
                .is_some_and(|exp| exp > now);
            let tier_ok = receipt
                .cohort_tier
                .as_deref()
                .is_none_or(is_valid_cohort_tier);
            if !is_opaque_seat_id(seat_id) || !future || !tier_ok {
                return Err(policy("invalid reconcile redeemed receipt"));
            }
            Ok(receipt)
        }
        "not_redeemed" => {
            if receipt.seat_id.is_some()
                || receipt.voucher_kind.is_some()
                || receipt.cohort_tier.is_some()
                || receipt.expires_at.is_some()
            {
                return Err(policy("invalid reconcile not_redeemed receipt"));
            }
            Ok(receipt)
        }
        _ => Err(policy("invalid reconcile status")),
    }
}

fn billing_configured() -> bool {
    #[cfg(test)]
    if TEST_BILLING_ORIGIN.try_with(|_| ()).is_ok() {
        return true;
    }
    std::env::var_os("MONARR_SWARM_BILLING_ORIGIN").is_some()
}

impl SwarmModule {
    pub(super) async fn ignition(&self) -> Result<Value> {
        if !billing_configured() {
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
        let precheck_id = id.clone();
        let (has_pending, within_annual_cap) = db
            .call_conn(move |c| {
                let row: Option<(Option<String>, Option<String>)> = c
                    .query_row(
                        "SELECT pending_voucher_nullifier, free_year_last_claimed_at \
                         FROM swarm_member_state WHERE member_id=?1",
                        [&precheck_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(db_err)?;
                let pending = row.as_ref().is_some_and(|(p, _)| p.is_some());
                let capped = row
                    .and_then(|(_, last)| last)
                    .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                    .is_some_and(|dt| dt.timestamp() > now.timestamp() - 365 * 86400);
                Ok((pending, capped))
            })
            .await?;
        if has_pending {
            return Err(policy(
                "pending voucher redemption must be reconciled before retrying",
            ));
        }
        if earned && within_annual_cap {
            return Err(policy("annual voucher limit reached"));
        }
        if dry {
            return Ok(json!({"dry_run":true,"kind":voucher.kind,"expires_at":voucher.expires_at}));
        }
        let auth = require_mbx_token(key)?;
        let (client, url) = endpoint("/api/v1/billing/redeem-voucher")?;
        let nullifier = voucher_nullifier_hex(voucher.voucher_id);
        let stamp = now.to_rfc3339();
        let reserve_id = id.clone();
        let reserve_nullifier = nullifier.clone();
        let reserve_stamp = stamp.clone();
        db.call_conn(move |c| {
            let tx = c
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let existing: Option<(Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT pending_voucher_nullifier, free_year_last_claimed_at \
                     FROM swarm_member_state WHERE member_id=?1",
                    [&reserve_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db_err)?;
            if existing.as_ref().is_some_and(|(p, _)| p.is_some()) {
                return Err(policy(
                    "pending voucher redemption must be reconciled before retrying",
                ));
            }
            let prev_claimed_at = existing.and_then(|(_, last)| last);
            if earned
                && prev_claimed_at
                    .as_deref()
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .is_some_and(|dt| dt.timestamp() > now.timestamp() - 365 * 86400)
            {
                return Err(policy("annual voucher limit reached"));
            }
            let new_claimed_at = if earned {
                Some(reserve_stamp.clone())
            } else {
                prev_claimed_at.clone()
            };
            tx.execute(
                "INSERT INTO swarm_member_state(member_id,free_year_last_claimed_at,pending_voucher_nullifier,pending_voucher_prev_claimed_at,updated_at) \
                 VALUES(?1,?2,?3,?4,?5) \
                 ON CONFLICT(member_id) DO UPDATE SET \
                   free_year_last_claimed_at=excluded.free_year_last_claimed_at, \
                   pending_voucher_nullifier=excluded.pending_voucher_nullifier, \
                   pending_voucher_prev_claimed_at=excluded.pending_voucher_prev_claimed_at, \
                   updated_at=excluded.updated_at",
                params![
                    reserve_id,
                    new_claimed_at,
                    reserve_nullifier,
                    prev_claimed_at,
                    reserve_stamp,
                ],
            )
            .map_err(db_err)?;
            tx.commit().map_err(db_err)?;
            Ok(())
        })
        .await?;

        // A lost response may follow a successful remote commit. Retain the
        // pending reservation until reconciliation instead of retrying automatically.
        let res = client
            .post(url)
            .bearer_auth(auth)
            .json(&json!({"voucher_token":token}))
            .send()
            .await
            .map_err(|_| policy("billing outcome unknown; reconcile before retrying"))?;
        if !res.status().is_success() {
            if res.status().is_client_error() && res.status().as_u16() != 408 {
                let clear_id = id.clone();
                let clear_nullifier = nullifier.clone();
                let clear_stamp = stamp.clone();
                db.call_conn(move |c| {
                    c.execute(
                        "UPDATE swarm_member_state \
                         SET free_year_last_claimed_at=pending_voucher_prev_claimed_at, \
                             pending_voucher_nullifier=NULL, \
                             pending_voucher_prev_claimed_at=NULL, \
                             updated_at=?3 \
                         WHERE member_id=?1 AND pending_voucher_nullifier=?2",
                        params![clear_id, clear_nullifier, clear_stamp],
                    )
                    .map(|_| ())
                    .map_err(db_err)
                })
                .await?;
            }
            return Err(policy(if res.status().as_u16() == 409 {
                "voucher already redeemed or ineligible"
            } else if res.status().as_u16() == 408 || res.status().is_server_error() {
                "billing outcome unknown; reconcile before retrying"
            } else {
                "billing redemption failed; check mailbox status"
            }));
        }
        let receipt_val = billing_json(res).await?;
        let receipt = check_receipt(&receipt_val, voucher.kind, now)?;
        let done_id = id;
        let done_nullifier = nullifier;
        let done_seat = receipt.seat_id.clone();
        let is_earned = i64::from(earned);
        let done_stamp = stamp;
        db.call_conn(move |c| {
            c.execute(
                "UPDATE swarm_member_state \
                 SET pending_voucher_nullifier=NULL, \
                     pending_voucher_prev_claimed_at=NULL, \
                     hosted_seat_id=CASE WHEN ?4=1 THEN ?3 ELSE COALESCE(hosted_seat_id, ?3) END, \
                     updated_at=?5 \
                 WHERE member_id=?1 AND pending_voucher_nullifier=?2",
                params![done_id, done_nullifier, done_seat, is_earned, done_stamp],
            )
            .map(|_| ())
            .map_err(db_err)
        })
        .await?;
        Ok(json!({
            "dry_run": false,
            "redeemed": true,
            "kind": voucher.kind,
            "seat_id": receipt.seat_id,
            "expires_at": receipt.expires_at,
        }))
    }

    pub(super) async fn voucher_reconcile(
        &self,
        db: &SwarmDb,
        key: Option<&SecretString>,
        dry: bool,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        let member = db
            .member()
            .await?
            .ok_or_else(|| policy("enrollment required"))?;
        let id = member.id;
        let q_id = id.clone();
        let pending = db
            .call_conn(move |c| {
                c.query_row(
                    "SELECT pending_voucher_nullifier FROM swarm_member_state WHERE member_id=?1",
                    [&q_id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()
                .map(|o| o.flatten())
                .map_err(db_err)
            })
            .await?
            .ok_or_else(|| policy("no pending voucher redemption to reconcile"))?;
        if dry {
            return Ok(json!({
                "dry_run": true,
                "has_pending_voucher": true,
                "pending_voucher_nullifier": pending,
            }));
        }
        let auth = require_mbx_token(key)?;
        let (client, url) = endpoint("/api/v1/billing/reconcile-voucher")?;
        let res = client
            .post(url)
            .bearer_auth(auth)
            .json(&json!({"voucher_nullifier": pending}))
            .send()
            .await
            .map_err(|_| policy("billing reconcile unavailable; retry later"))?;
        let body = billing_json(res).await?;
        let receipt = check_reconcile_receipt(&body, now)?;
        let stamp = now.to_rfc3339();
        let upd_id = id;
        let upd_nullifier = pending;
        if receipt.status == "redeemed" {
            let seat_id = receipt.seat_id.clone();
            let is_earned = i64::from(receipt.voucher_kind == Some(VoucherKind::EarnedFreeYear));
            let upd_seat = seat_id.clone();
            db.call_conn(move |c| {
                c.execute(
                    "UPDATE swarm_member_state \
                     SET pending_voucher_nullifier=NULL, \
                         pending_voucher_prev_claimed_at=NULL, \
                         hosted_seat_id=CASE WHEN ?4=1 THEN ?3 ELSE COALESCE(hosted_seat_id, ?3) END, \
                         updated_at=?5 \
                     WHERE member_id=?1 AND pending_voucher_nullifier=?2",
                    params![upd_id, upd_nullifier, upd_seat, is_earned, stamp],
                )
                .map(|_| ())
                .map_err(db_err)
            })
            .await?;
            Ok(json!({
                "dry_run": false,
                "status": "redeemed",
                "seat_id": seat_id,
                "voucher_kind": receipt.voucher_kind,
                "expires_at": receipt.expires_at,
            }))
        } else {
            db.call_conn(move |c| {
                c.execute(
                    "UPDATE swarm_member_state \
                     SET free_year_last_claimed_at=pending_voucher_prev_claimed_at, \
                         pending_voucher_nullifier=NULL, \
                         pending_voucher_prev_claimed_at=NULL, \
                         updated_at=?3 \
                     WHERE member_id=?1 AND pending_voucher_nullifier=?2",
                    params![upd_id, upd_nullifier, stamp],
                )
                .map(|_| ())
                .map_err(db_err)
            })
            .await?;
            Ok(json!({
                "dry_run": false,
                "status": "not_redeemed",
                "claim_window_restored": true,
            }))
        }
    }

    pub(super) async fn billing_activate_seat(
        &self,
        db: &SwarmDb,
        secret: Option<&SecretString>,
        key: Option<&SecretString>,
        dry: bool,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        let token = secret
            .ok_or_else(|| policy("cohort launch ticket required via stdin"))?
            .expose_secret();
        let ticket = CohortLaunchTicket::decode(token)
            .map_err(|_| policy("invalid cohort launch ticket"))?;
        let member = db
            .member()
            .await?
            .ok_or_else(|| policy("enrollment required"))?;
        ticket
            .verify(&member.swarm, member.roster(), now)
            .map_err(|_| policy("cohort launch ticket verification failed"))?;
        if member.roster().len() < 4 || ticket.expires_at <= now {
            return Err(policy("cohort launch ticket outside validity window"));
        }
        if dry {
            return Ok(json!({
                "dry_run": true,
                "cohort_tier_index": ticket.cohort_tier,
                "expires_at": ticket.expires_at,
            }));
        }
        let auth = require_mbx_token(key)?;
        let (client, url) = endpoint("/api/v1/billing/activate-seat")?;
        let res = client
            .post(url)
            .bearer_auth(auth)
            .json(&json!({"invite_token": token}))
            .send()
            .await
            .map_err(|_| policy("billing seat activation unavailable"))?;
        let body = billing_json_status(res, &[StatusCode::CREATED, StatusCode::OK]).await?;
        let receipt: ActivatedSeatReceipt =
            serde_json::from_value(body).map_err(|_| policy("invalid seat activation receipt"))?;
        if !is_opaque_seat_id(&receipt.seat_id)
            || !is_valid_cohort_tier(&receipt.cohort_tier)
            || !is_valid_hosting_mode(&receipt.hosting_mode)
        {
            return Err(policy("invalid seat activation receipt"));
        }
        let member_id = member.id;
        let seat_id = receipt.seat_id.clone();
        let stamp = now.to_rfc3339();
        db.call_conn(move |c| {
            c.execute(
                "INSERT INTO swarm_member_state(member_id,hosted_seat_id,updated_at) \
                 VALUES(?1,?2,?3) \
                 ON CONFLICT(member_id) DO UPDATE SET hosted_seat_id=excluded.hosted_seat_id, updated_at=excluded.updated_at",
                params![member_id, seat_id, stamp],
            )
            .map(|_| ())
            .map_err(db_err)
        })
        .await?;
        Ok(json!({
            "dry_run": false,
            "activated": true,
            "seat_id": receipt.seat_id,
            "cohort_tier": receipt.cohort_tier,
            "hosting_mode": receipt.hosting_mode,
            "expires_at": receipt.expires_at,
            "activation_deadline": receipt.activation_deadline,
        }))
    }

    pub(super) async fn billing_confirm_activation(
        &self,
        db: &SwarmDb,
        secret: Option<&SecretString>,
        key: Option<&SecretString>,
        dry: bool,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        let token = secret
            .ok_or_else(|| policy("activation proof required via stdin"))?
            .expose_secret();
        let proof =
            ActivationProofToken::decode(token).map_err(|_| policy("invalid activation proof"))?;
        let member = db
            .member()
            .await?
            .ok_or_else(|| policy("enrollment required"))?;
        proof
            .verify(&member.swarm, member.roster(), now)
            .map_err(|_| policy("activation proof verification failed"))?;
        if member.roster().len() < 4 || proof.expires_at <= now {
            return Err(policy("activation proof outside validity window"));
        }
        let q_id = member.id.clone();
        let (seat_id, claimed) = db
            .call_conn(move |c| {
                c.query_row(
                    "SELECT hosted_seat_id, activation_proof_claimed \
                     FROM swarm_member_state WHERE member_id=?1",
                    [&q_id],
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(db_err)
            })
            .await?
            .ok_or_else(|| policy("no activated hosted seat recorded"))?;
        if claimed != 0 {
            return Err(policy("activation proof already claimed"));
        }
        let hosted_seat_id = seat_id.ok_or_else(|| policy("no activated hosted seat recorded"))?;
        if !is_opaque_seat_id(&hosted_seat_id) {
            return Err(policy("invalid stored hosted seat identifier"));
        }
        if dry {
            return Ok(json!({
                "dry_run": true,
                "seat_id": hosted_seat_id,
                "expires_at": proof.expires_at,
            }));
        }
        let auth = require_mbx_token(key)?;
        let (client, url) = endpoint("/api/v1/billing/confirm-activation")?;
        let res = client
            .post(url)
            .bearer_auth(auth)
            .json(&json!({"proof_token": token, "seat_id": hosted_seat_id}))
            .send()
            .await
            .map_err(|_| policy("billing activation confirmation unavailable"))?;
        let body = billing_json(res).await?;
        let receipt: ConfirmActivationReceipt = serde_json::from_value(body)
            .map_err(|_| policy("invalid activation confirmation receipt"))?;
        if receipt.seat_id != hosted_seat_id || !receipt.activation_proof_claimed {
            return Err(policy("invalid activation confirmation receipt"));
        }
        let claimed_now = db.claim_activation_proof_once(member.id).await?;
        Ok(json!({
            "dry_run": false,
            "confirmed": true,
            "activation_proof_claimed": true,
            "newly_claimed": claimed_now,
            "seat_id": receipt.seat_id,
            "activated_at": receipt.activated_at,
            "expires_at": receipt.expires_at,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SwarmConfig;
    use axum::{extract::State, routing::post, Json, Router};
    use base64::{engine::general_purpose::STANDARD, Engine};
    use chrono::Duration;
    use monarr_core::EventBus;
    use monarr_swarm_crypto::{
        certs::{StandingState, SwarmMemberCert, SwarmStandingLease, SwarmSupernodeCert},
        generate_x25519_pubkey_b64,
        genesis::{GenesisSupernode, SwarmGenesis},
        AlgId, SigEnvelope,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn enroll_test_member(
        tmp: &tempfile::TempDir,
        now: DateTime<Utc>,
    ) -> (
        SwarmModule,
        SwarmDb,
        String,
        Vec<(SwarmSigningKey, SwarmSupernodeCert)>,
        String,
    ) {
        let start = DateTime::from_timestamp(now.timestamp() / 3600 * 3600, 0).unwrap();
        let root = SwarmSigningKey::generate().unwrap();
        let node = SwarmSigningKey::generate().unwrap();
        let mut seeds = Vec::new();
        let mut witnesses = Vec::new();
        for _ in 0..4 {
            let k = SwarmSigningKey::generate().unwrap();
            let n = GenesisSupernode {
                cert_id: Uuid::new_v4(),
                ed25519_pubkey_b64: k.public_key_b64(),
                x25519_pubkey_b64: generate_x25519_pubkey_b64().unwrap(),
                capmail_commitment: "ab".repeat(32),
                invite_quota: 5,
            };
            witnesses.push((
                k,
                SwarmSupernodeCert::new_uniform(
                    n.cert_id,
                    n.ed25519_pubkey_b64.clone(),
                    n.x25519_pubkey_b64.clone(),
                    n.capmail_commitment.clone(),
                    5,
                    start,
                ),
            ));
            seeds.push(n);
        }
        let anchor = seeds[0].cert_id;
        let g = SwarmGenesis::new(root.public_key_b64(), "ab".repeat(32), start, seeds, vec![])
            .unwrap();
        let swarm = g.swarm_id_hex().unwrap();
        let id = Uuid::new_v4();
        let mut cert = SwarmMemberCert {
            cert_id: id,
            tree_depth: 1,
            cluster_anchor_cert_id: anchor,
            parent_id: anchor,
            lineage_path: vec![anchor],
            member_ed25519_pubkey_b64: node.public_key_b64(),
            capmail_commitment: "cd".repeat(32),
            can_invite: true,
            invite_quota: 1,
            issued_at: now,
            expires_at: now + Duration::days(30),
            witness_sigs: vec![],
        };
        cert.sign_witnesses(&swarm, &witnesses[1..3]).unwrap();
        let mut lease = SwarmStandingLease {
            proto_epoch: 1,
            alg: AlgId::Ed25519V1,
            swarm_id_hex: swarm.clone(),
            lease_id: Uuid::new_v4(),
            member_cert_id: id,
            cluster_anchor_cert_id: anchor,
            sponsor_cert_id: Some(anchor),
            standing_state: StandingState::Active,
            issued_at: now,
            expires_at: now + Duration::hours(3),
            operational_epoch_day: (now.timestamp() / 86400) as u64,
            operational_epoch_rev: 0,
            sealed_epoch_psk_b64: None,
            witness_sigs: vec![],
        };
        lease
            .sign_witnesses(&[&witnesses[1], &witnesses[2]])
            .unwrap();
        let module = SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: tmp.path().to_owned(),
                ..Default::default()
            },
            EventBus::new(8),
        );
        let key = SecretString::new(STANDARD.encode(node.pkcs8_der()));
        let tok = SecretString::new(lease.encode().unwrap());
        let a = SigEnvelope::sign(
            &witnesses[1].0,
            "monarr.swarm.subnet_attestation.v1",
            &swarm,
            json!({"member_cert_id":id,"lease_id":lease.lease_id,"subnet":{"V4":[8,8,8]}}),
        )
        .unwrap();
        let b = SigEnvelope::sign(
            &witnesses[2].0,
            "monarr.swarm.subnet_attestation.v1",
            &swarm,
            json!({"member_cert_id":id,"lease_id":lease.lease_id,"subnet":{"V4":[8,8,8]}}),
        )
        .unwrap();
        let enrollment = json!({
            "dry_run": false,
            "membership": {"genesis": g.sign_genesis(&root).unwrap(), "certificate": cert, "subnet_attestations": [a, b]},
            "swarm_id": swarm
        });
        module
            .dispatch("invites", enrollment, Some(&tok), Some(&key))
            .await
            .unwrap();
        let db = module.ensure_opened().await.unwrap().swarm_db().clone();
        (module, db, swarm, witnesses, id.to_string())
    }

    #[test]
    fn acknowledgement_requires_matching_kind_expiry_and_opaque_reference() {
        let now = Utc::now();
        let mut body = json!({"voucher_kind":"earned_free_year","seat_id":format!("seat_{}","a".repeat(32)),"expires_at":now+chrono::Duration::days(365)});
        check_receipt(&body, VoucherKind::EarnedFreeYear, now).unwrap();
        assert!(check_receipt(&body, VoucherKind::GiftASeat, now).is_err());
        body["expires_at"] = json!(now);
        assert!(check_receipt(&body, VoucherKind::EarnedFreeYear, now).is_err());
        assert!(check_receipt(&json!({"ok":true}), VoucherKind::GiftASeat, now).is_err());
        let mut extra = json!({"voucher_kind":"earned_free_year","seat_id":format!("seat_{}","a".repeat(32)),"expires_at":now+chrono::Duration::days(365),"seat_number":1});
        assert!(check_receipt(&extra, VoucherKind::EarnedFreeYear, now).is_err());
        extra.as_object_mut().unwrap().remove("seat_number");
        extra["cohort_tier"] = json!("$5");
        check_receipt(&extra, VoucherKind::EarnedFreeYear, now).unwrap();
    }

    #[tokio::test]
    async fn voucher_timeout_reconcile_not_redeemed_and_redeemed_plus_activation_roundtrip() {
        #[derive(Clone)]
        struct SimState {
            mode: Arc<AtomicUsize>, // 0 = timeout, 1 = not_redeemed, 2 = redeemed
            seat_id: String,
        }
        let seat_id = format!("seat_{}", "b".repeat(32));
        let st = SimState {
            mode: Arc::new(AtomicUsize::new(0)),
            seat_id: seat_id.clone(),
        };
        let app = Router::new()
            .route(
                "/api/v1/billing/redeem-voucher",
                post(|State(st): State<SimState>, Json(_body): Json<Value>| async move {
                    let mode = st.mode.load(Ordering::SeqCst);
                    if mode == 0 {
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "seat_id": st.seat_id,
                            "voucher_kind": "earned_free_year",
                            "cohort_tier": "$5",
                            "expires_at": (Utc::now() + Duration::days(365)).to_rfc3339(),
                        })),
                    )
                }),
            )
            .route(
                "/api/v1/billing/reconcile-voucher",
                post(|State(st): State<SimState>, Json(body): Json<Value>| async move {
                    let n = body["voucher_nullifier"].as_str().unwrap();
                    assert_eq!(n.len(), 64);
                    if st.mode.load(Ordering::SeqCst) == 2 {
                        Json(json!({
                            "status": "redeemed",
                            "seat_id": st.seat_id,
                            "voucher_kind": "earned_free_year",
                            "cohort_tier": "$5",
                            "expires_at": (Utc::now() + Duration::days(365)).to_rfc3339(),
                        }))
                    } else {
                        Json(json!({
                            "status": "not_redeemed",
                            "seat_id": null,
                            "voucher_kind": null,
                            "cohort_tier": null,
                            "expires_at": null,
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/billing/activate-seat",
                post(|State(st): State<SimState>, Json(_body): Json<Value>| async move {
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "seat_id": st.seat_id,
                            "cohort_tier": "$5",
                            "hosting_mode": "hosted",
                            "expires_at": (Utc::now() + Duration::days(30)).to_rfc3339(),
                            "activation_deadline": (Utc::now() + Duration::days(30)).to_rfc3339(),
                        })),
                    )
                }),
            )
            .route(
                "/api/v1/billing/confirm-activation",
                post(|State(st): State<SimState>, Json(body): Json<Value>| async move {
                    assert_eq!(body["seat_id"], st.seat_id);
                    Json(json!({
                        "seat_id": st.seat_id,
                        "activation_proof_claimed": true,
                        "activated_at": Utc::now().to_rfc3339(),
                        "expires_at": (Utc::now() + Duration::days(30)).to_rfc3339(),
                    }))
                }),
            )
            .with_state(st.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let origin = format!("http://127.0.0.1:{}", addr.port());

        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now() - Duration::seconds(2);
        let (module, db, swarm, witnesses, member_id) = enroll_test_member(&tmp, now).await;
        let mbx = SecretString::new(format!("mbx_{}", "a".repeat(64)));
        let month = now.format("%Y-%m").to_string();

        let make_voucher = || {
            let mut v = SwarmVoucher::new(
                swarm.clone(),
                VoucherKind::EarnedFreeYear,
                month.clone(),
                now + Duration::days(90),
            )
            .unwrap();
            v.sign_witnesses(&witnesses[1..3]).unwrap();
            let expected_nullifier = voucher_nullifier_hex(v.voucher_id);
            (SecretString::new(v.encode().unwrap()), expected_nullifier)
        };

        TEST_BILLING_ORIGIN
            .scope(origin, async {
                // 1. Timeout keeps pending_* and blocks a second redeem until reconciled.
                let (v1, n1) = make_voucher();
                assert!(module
                    .redeem(&db, Some(&v1), Some(&mbx), false, now)
                    .await
                    .is_err());
                let (pending, prev): (Option<String>, Option<String>) = db
                    .call_conn({
                        let mid = member_id.clone();
                        move |c| {
                            c.query_row(
                                "SELECT pending_voucher_nullifier, pending_voucher_prev_claimed_at FROM swarm_member_state WHERE member_id=?1",
                                [mid],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )
                            .map_err(db_err)
                        }
                    })
                    .await
                    .unwrap();
                assert_eq!(pending.as_deref(), Some(n1.as_str()));
                assert!(prev.is_none());
                assert!(module
                    .redeem(&db, Some(&v1), Some(&mbx), false, now)
                    .await
                    .is_err());

                // 2. reconcile("not_redeemed") restores claim window and clears pending_*.
                st.mode.store(1, Ordering::SeqCst);
                let rec1 = module
                    .voucher_reconcile(&db, Some(&mbx), false, now)
                    .await
                    .unwrap();
                assert_eq!(rec1["status"], "not_redeemed");
                let (p1, c1): (Option<String>, Option<String>) = db
                    .call_conn({
                        let mid = member_id.clone();
                        move |c| {
                            c.query_row(
                                "SELECT pending_voucher_nullifier, free_year_last_claimed_at FROM swarm_member_state WHERE member_id=?1",
                                [mid],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )
                            .map_err(db_err)
                        }
                    })
                    .await
                    .unwrap();
                assert!(p1.is_none() && c1.is_none());

                // 3. Timeout again -> reconcile("redeemed") finalizes claim and stores hosted_seat_id.
                st.mode.store(0, Ordering::SeqCst);
                let (v2, _) = make_voucher();
                assert!(module
                    .redeem(&db, Some(&v2), Some(&mbx), false, now)
                    .await
                    .is_err());
                st.mode.store(2, Ordering::SeqCst);
                let rec2 = module
                    .voucher_reconcile(&db, Some(&mbx), false, now)
                    .await
                    .unwrap();
                assert_eq!(rec2["status"], "redeemed");
                assert_eq!(rec2["seat_id"], seat_id);
                let (p2, c2, h2): (Option<String>, Option<String>, Option<String>) = db
                    .call_conn({
                        let mid = member_id.clone();
                        move |c| {
                            c.query_row(
                                "SELECT pending_voucher_nullifier, free_year_last_claimed_at, hosted_seat_id FROM swarm_member_state WHERE member_id=?1",
                                [mid],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                            )
                            .map_err(db_err)
                        }
                    })
                    .await
                    .unwrap();
                assert!(p2.is_none() && c2.is_some());
                assert_eq!(h2.as_deref(), Some(seat_id.as_str()));

                // 4. activate-seat + confirm-activation round-trip.
                let mut ticket =
                    CohortLaunchTicket::new(swarm.clone(), 2, month.clone(), now + Duration::days(30))
                        .unwrap();
                ticket.sign_witnesses(&witnesses[1..3]).unwrap();
                let ticket_sec = SecretString::new(ticket.encode().unwrap());
                let act = module
                    .billing_activate_seat(&db, Some(&ticket_sec), Some(&mbx), false, now)
                    .await
                    .unwrap();
                assert_eq!(act["activated"], true);
                assert_eq!(act["seat_id"], seat_id);

                let mut claim_store =
                    monarr_swarm_crypto::voucher::InMemoryActivationClaimStore::default();
                let proof = ActivationProofToken::mint_once(
                    &mut claim_store,
                    Uuid::new_v4(),
                    swarm.clone(),
                    month.clone(),
                    now + Duration::days(30),
                    &witnesses[1..3],
                )
                .unwrap();
                let proof_sec = SecretString::new(proof.encode().unwrap());
                let conf = module
                    .billing_confirm_activation(&db, Some(&proof_sec), Some(&mbx), false, now)
                    .await
                    .unwrap();
                assert_eq!(conf["confirmed"], true);
                assert_eq!(conf["activation_proof_claimed"], true);
                assert!(module
                    .billing_confirm_activation(&db, Some(&proof_sec), Some(&mbx), false, now)
                    .await
                    .is_err());
            })
            .await;

        server.abort();
    }
}
