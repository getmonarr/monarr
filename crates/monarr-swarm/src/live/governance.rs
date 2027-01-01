use super::*;

const EPOCH_HEADER: &str = "x-mycelium-epoch";

// Advisory only. Never retain the hint as a floor or supply it to a verifier.
// The signed renewal package is the sole source of epoch and key material.
#[derive(Clone, Copy)]
pub(super) struct EpochHint {
    day: u64,
    revision: u32,
}

impl EpochHint {
    pub(super) fn advances(self, lease: Option<&SecretString>, now: DateTime<Utc>) -> bool {
        if u64::try_from(now.timestamp().div_euclid(86_400)).ok() != Some(self.day) {
            return false;
        }
        lease
            .and_then(|v| SwarmStandingLease::decode(v.expose_secret().trim()).ok())
            .is_some_and(|token| {
                self.day == token.operational_epoch_day
                    && self.revision > token.operational_epoch_rev
            })
    }
}

type Poll = std::result::Result<Option<EpochHint>, &'static str>;

impl Source<'_> {
    pub(super) fn epoch_hint(&self, headers: &reqwest::header::HeaderMap) -> Option<EpochHint> {
        if !self.sync_governance
            || self.tls_root_der.is_none_or(str::is_empty)
            || !self.url.ends_with("/governance")
        {
            return None;
        }
        let mut values = headers.get_all(EPOCH_HEADER).iter();
        let raw = values.next()?.to_str().ok()?;
        if values.next().is_some() || raw.len() > 31 {
            return None;
        }
        let (day, revision) = raw.split_once('.')?;
        let day = day.parse::<u64>().ok()?;
        let revision = revision.parse::<u32>().ok()?;
        (raw == format!("{day}.{revision}")).then_some(EpochHint { day, revision })
    }

    pub(super) fn reused(
        &self,
        node: &SecretString,
        mailbox: Option<&SecretString>,
        key: Option<&SecretString>,
    ) -> bool {
        [Some(node), mailbox, key]
            .into_iter()
            .flatten()
            .any(|s| s.expose_secret() == self.token)
    }
}

impl Store<'_> {
    // Use the member key only for a separate, non-issuing request. Preserve
    // the same TLS pin, origin, timeouts and response size limit as /renew.
    pub(super) async fn poll_governance(
        &self,
        node: &SecretString,
        mailbox: Option<&SecretString>,
        expected: &Snapshot,
        cancel: &CancellationToken,
        status: &mut RenewalStatus,
    ) -> Result<Poll> {
        let raw = expected.open(self.vault, SOURCE).ok().flatten();
        let Some(source) = raw
            .as_ref()
            .and_then(|v| Source::parse(v).ok())
            .filter(|s| s.sync_governance)
        else {
            status.last_governance_sync = None;
            return Ok(Ok(None));
        };
        let key = expected.open(self.vault, PSK).ok().flatten();
        if source.reused(node, mailbox, key.as_ref()) {
            return Ok(Err("source_invalid"));
        }
        let Some(request) = self
            .swarm
            .signed_request(node, renewal::POLL_DOMAIN)
            .await?
        else {
            return Ok(Err("not_enrolled_or_held"));
        };
        let swarm = request["payload"]["swarm_id"]
            .as_str()
            .ok_or_else(|| denied("missing enrollment"))?
            .to_owned();
        let base = source
            .url
            .strip_suffix("/renew")
            .ok_or_else(|| denied("invalid issuer path"))?;
        let url = format!("{base}/governance");
        let endpoint = Source {
            url: &url,
            ..source
        };
        let response = endpoint.request_with_hint(request).await;
        if cancel.is_cancelled() || self.snapshot().await?.stamp != expected.stamp {
            return Ok(Err("configuration_changed"));
        }
        let Ok((raw, hint)) = response else {
            return Ok(Err("governance_unavailable"));
        };
        let Ok(chain) =
            serde_json::from_str::<Vec<renewal::governance::Checkpoint>>(raw.expose_secret())
        else {
            return Ok(Err("governance_rejected"));
        };
        if self
            .swarm
            .sync_renewal_history(&swarm, &chain, Utc::now())
            .await
            .is_err()
        {
            return Ok(Err("governance_rejected"));
        }
        status.last_governance_sync = Some(Utc::now());
        Ok(Ok(hint))
    }
}
