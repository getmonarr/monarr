//! Standalone membership renewal. A quorum can supply standing and an
//! operational key. It cannot select a profile, mailbox or transfer peer.
//! Only send the separately configured issuer a signed enrollment request.
use super::*;
use renewal::governance::Checkpoint;

/// Where a standalone renewal stopped. Never include an endpoint, a
/// credential, a peer identifier, or the remote response in the status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileRenewalStage {
    Enrollment,
    Configuration,
    GovernanceRequest,
    GovernanceCheck,
    QuorumRequest,
    QuorumCheck,
    IssuerRequest,
    IssuerCheck,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoints<'a> {
    #[serde(borrow)]
    coordinator: Source<'a>,
    #[serde(borrow)]
    issuer: Source<'a>,
}

impl<'a> Endpoints<'a> {
    fn parse(raw: &'a SecretString, protected: &[&SecretString]) -> Result<Self> {
        let bad = || denied("private renewal endpoints required");
        let endpoints: Self = serde_json::from_str(raw.expose_secret()).map_err(|_| bad())?;
        let coordinator = &endpoints.coordinator;
        let issuer = &endpoints.issuer;
        let mut origins = vec![];
        for (source, path) in [(coordinator, "/renew"), (issuer, "/profile")] {
            source.validate()?;
            let url = url::Url::parse(source.url).map_err(|_| bad())?;
            if url.path() != path
                || !source.url.ends_with(path)
                || source.tls_root_der.is_none_or(str::is_empty)
                || source.token.starts_with("mbx_")
                || protected.iter().any(|p| p.expose_secret() == source.token)
                || origins.contains(&url.origin())
            {
                return Err(bad());
            }
            origins.push(url.origin());
        }
        if !coordinator.sync_governance
            || issuer.sync_governance
            || issuer.token == coordinator.token
        {
            return Err(bad());
        }
        Ok(endpoints)
    }
}

impl SwarmDb {
    /// Confirm the exact installed enrollment before reading the mailbox
    /// token for the local credential-reuse check. Expiry is allowed here
    /// because this path can request a successor. It authorizes no access.
    pub async fn check_profile_renewal_source(
        &self,
        swarm: &str,
        member: &str,
        node_key: &str,
        issuer: &str,
        lease: &SecretString,
        predecessor: Option<&str>,
    ) -> Result<String> {
        let predecessor = predecessor.map(str::to_owned);
        let swarm = swarm.to_owned();
        let member = member.to_owned();
        let node_key = node_key.to_owned();
        let issuer = issuer.to_owned();
        let fingerprint = blake3::hash(lease.expose_secret().as_bytes())
            .to_hex()
            .to_string();
        self.call_conn(move |c| {
            let matched: Option<String> = c.query_row(
                "WITH roster AS (SELECT value FROM json_each(
                    (SELECT supernode_roster_json FROM swarm_governance_epochs ORDER BY epoch_num DESC LIMIT 1)))
                 SELECT l.raw_token FROM swarm_identity i
                    JOIN swarm_controls c USING(singleton)
                    JOIN swarm_standing_leases l ON l.member_id=i.member_id
                    WHERE i.swarm_id=?1 AND i.member_id=?2 AND i.node_pubkey_b64=?3 AND c.cryo=0
                      AND (l.raw_token=?4 OR l.raw_token=?6) AND l.revoked_at IS NULL
                      AND EXISTS(SELECT 1 FROM roster WHERE json_extract(value,'$.ed25519_pubkey_b64')=?5)
                      AND NOT EXISTS(SELECT 1 FROM swarm_revocation_deltas
                          WHERE target_id IN (?2,?3,?5,l.lease_id,i.cluster_supernode_id,i.sponsor_cert_id)
                            OR target_id IN (SELECT json_extract(value,'$.cert_id') FROM roster
                                WHERE json_extract(value,'$.ed25519_pubkey_b64')=?5))",
                rusqlite::params![swarm,member,node_key,fingerprint,issuer,predecessor],|r|r.get(0)
            ).optional().map_err(database)?;
            matched.ok_or_else(||denied("renewal source not enrolled"))
        }).await
    }

    /// Retrieve a candidate for an already enrolled profile. This can
    /// advance signed governance removals, even if issuance subsequently
    /// fails. It never activates the candidate or handles a mailbox token
    /// outside the local check for credential reuse.
    pub async fn fetch_profile_successor(
        &self,
        source: &SecretString,
        node: &SecretString,
        mailbox: &SecretString,
        current: (&SecretString, Option<&SecretString>),
        due: bool,
        withdraw: impl FnOnce(),
    ) -> Result<Option<(SecretString, SecretString, Vec<Checkpoint>)>> {
        let mut stage = ProfileRenewalStage::Enrollment;
        self.fetch_profile_successor_observed(
            source,
            node,
            mailbox,
            current,
            due,
            (withdraw, &mut stage),
        )
        .await
    }

    /// Track the current step even if a timeout cancels an HTTP request.
    /// The caller should report this only if the attempt did not finish.
    pub async fn fetch_profile_successor_observed(
        &self,
        source: &SecretString,
        node: &SecretString,
        mailbox: &SecretString,
        current: (&SecretString, Option<&SecretString>),
        due: bool,
        (withdraw, stage): (impl FnOnce(), &mut ProfileRenewalStage),
    ) -> Result<Option<(SecretString, SecretString, Vec<Checkpoint>)>> {
        let (current_lease, current_psk) = current;
        let held = || denied("profile renewal held");
        let mut protected = vec![node, mailbox, current_lease];
        protected.extend(current_psk);
        *stage = ProfileRenewalStage::Configuration;
        let endpoints = Endpoints::parse(source, &protected)?;
        *stage = ProfileRenewalStage::Enrollment;
        let poll = self
            .signed_request(node, renewal::POLL_DOMAIN)
            .await?
            .ok_or_else(held)?;
        let swarm = poll["payload"]["swarm_id"]
            .as_str()
            .ok_or_else(held)?
            .to_owned();
        let member = poll["payload"]["member_id"]
            .as_str()
            .ok_or_else(held)?
            .to_owned();
        let generation = poll["payload"]["governance_generation"]
            .as_u64()
            .ok_or_else(held)?;
        let coordinator = endpoints.coordinator;
        let url = format!(
            "{}/governance",
            coordinator.url.strip_suffix("/renew").ok_or_else(held)?
        );
        *stage = ProfileRenewalStage::GovernanceRequest;
        let (response, hint) = Source {
            url: &url,
            ..coordinator
        }
        .request_with_hint(poll)
        .await?;
        *stage = ProfileRenewalStage::GovernanceCheck;
        let chain: Vec<Checkpoint> =
            serde_json::from_str(response.expose_secret()).map_err(|_| held())?;
        // Drop cached grants before advancing a head. Never let an
        // outstanding /renew or /profile call postpone a signed removal.
        if chain.len() as u64 > generation {
            withdraw();
        }
        let advanced = self
            .sync_renewal_history(&swarm, &chain, Utc::now())
            .await?;
        if !due
            && !advanced
            && generation == chain.len() as u64
            && !hint.is_some_and(|h| h.advances(Some(current_lease), Utc::now()))
        {
            return Ok(None);
        }
        *stage = ProfileRenewalStage::Enrollment;
        let request = self.renewal_request(node).await?.ok_or_else(held)?;
        if request["payload"]["swarm_id"] != swarm
            || request["payload"]["member_id"] != member
            || request["payload"]["governance_generation"] != chain.len() as u64
        {
            return Err(held());
        }
        *stage = ProfileRenewalStage::QuorumRequest;
        let requested_day = request["payload"]["epoch_day"].as_u64();
        let package = coordinator.request(request).await?;
        *stage = ProfileRenewalStage::QuorumCheck;
        let body: Value = serde_json::from_str(package.expose_secret()).map_err(|_| held())?;
        if body.as_object().map(|m| m.len()) != Some(6)
            || body["swarm_id"] != swarm
            || body["membership"].as_object().map(|m| m.len()) != Some(3)
            || body["membership"].get("subnet_attestations").is_none()
            || body["membership"].get("genesis").is_none()
            || body["membership"].get("certificate").is_none()
            || !timing::await_lease(&package, requested_day).await
        {
            return Err(held());
        }
        self.install_renewal(&body, node, Utc::now(), true).await?;
        let der = base64::engine::general_purpose::STANDARD
            .decode(node.expose_secret())
            .map_err(|_| held())?;
        let signer = SwarmSigningKey::from_pkcs8_der(Zeroizing::new(der)).map_err(|_| held())?;
        let lease = body["lease"].as_str().ok_or_else(held)?;
        if lease == current_lease.expose_secret() {
            return Err(held());
        }
        let request = crate::profile_issue::sign_request(
            &signer,
            &swarm,
            &member,
            chain.len() as u64,
            lease,
            &body["membership"],
            Utc::now(),
        )
        .ok_or_else(held)?;
        *stage = ProfileRenewalStage::IssuerRequest;
        let approval = endpoints.issuer.request(request).await?;
        *stage = ProfileRenewalStage::IssuerCheck;
        if approval.expose_secret().len() > 131072 {
            return Err(held());
        }
        Ok(Some((package, approval, chain)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_sources_reject_mixed_credentials_and_unsafe_transport() {
        let coordinator = json!({"url":"https://quorum.test/renew","token":"x".repeat(40),
            "tls_root_der":"AQ==", "sync_governance":true});
        let issuer = json!({"url":"https://issuer.test/profile","token":"y".repeat(40),"tls_root_der":"Ag=="});
        let config = json!({"coordinator":coordinator,"issuer":issuer});
        let valid = |config: &Value, protected: &[&SecretString]| {
            Endpoints::parse(&SecretString::new(config.to_string()), protected).is_ok()
        };
        assert!(valid(&config, &[]));
        for role in ["issuer", "coordinator"] {
            let token = SecretString::new(config[role]["token"].as_str().unwrap());
            assert!(!valid(&config, &[&token]));
            let mut missing = config.clone();
            missing[role]["tls_root_der"] = Value::Null;
            assert!(!valid(&missing, &[]));
        }
        for (field, value) in [
            ("token", coordinator["token"].clone()),
            ("token", json!(format!("mbx_{}", "p".repeat(40)))),
            ("url", json!("https://quorum.test/profile")),
            ("url", json!("http://issuer.test/profile")),
            ("url", json!("https://issuer.test/renew")),
            ("url", json!("https://issuer.test/profile?x")),
            ("sync_governance", json!(true)),
        ] {
            let mut changed = config.clone();
            changed["issuer"][field] = value;
            assert!(!valid(&changed, &[]));
        }
    }
}
