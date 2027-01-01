use super::*;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Quote {
    pub target: Member,
    /// Earliest qualification and hard latest end. The final reviewed grant
    /// can narrow this window, never extend it or change another field.
    pub grant: Grant,
    pub latest_qualification: i64,
    pub valid_until: i64,
    pub rate_mbp_per_hour: i64,
    /// Binds fresh signatures to the full distribution and its durable round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_plan_sha256: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub quote: Quote,
    pub issuer_signature: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Acceptance {
    pub offer: Offer,
    pub member_signature: String,
    /// Local consent signs the exact authority pins as well as the offer.
    /// Omit on historical v1 inputs so their signatures still replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_sha256: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Commitment {
    pub acceptance_sha256: String,
    pub scope_sha256: String,
    pub committed_at: i64,
    pub maximum_mbp: i64,
    pub signature: String,
}

impl Quote {
    fn bytes(&self) -> Result<Vec<u8>> {
        canonical(&("monarr.mycelium.rescue-quote.v1", self))
    }

    pub fn issue(self, issuer: &SwarmSigningKey) -> Result<Offer> {
        if issuer.public_key_b64() != self.target.issuer_key {
            return Err(UNFUNDED);
        }
        self.maximum()?;
        let issuer_signature = issuer.sign_b64(&self.bytes()?);
        Ok(Offer {
            quote: self,
            issuer_signature,
        })
    }

    fn maximum(&self) -> Result<i64> {
        let g = &self.grant;
        let m = &self.target;
        let uuid = |v: &str| uuid::Uuid::parse_str(v).is_ok_and(|u| u.to_string() == v);
        if g.member_id != m.member_id
            || g.member_key != m.member_key
            || g.swarm_id != m.swarm_id
            || !uuid(&m.lease_id)
            || !uuid(&m.member_id)
            || !valid_hex(&g.reservation_id, 32)
            || !valid_hex(&g.edition_id, 64)
            || !valid_hex(&g.info_hash_v1, 40)
            || !valid_hex(&g.subnet_tag, 64)
            || g.size_bytes > 2 * 1024 * 1024 * 1024 * 1024
            || u64::from(g.piece_bytes) > MAX_PIECE_LENGTH
            || g.accepted_at <= 0
            || g.qualified_at < g.accepted_at
            || self.latest_qualification < g.qualified_at
            || self.latest_qualification - g.accepted_at > 72 * HOUR
            || g.term_end <= self.latest_qualification
            || g.term_end - self.latest_qualification > WEEK
            // Grouped claims require a common end, even if two episodes
            // qualify at different times. Never promise divergent cutoffs.
            || (g.coverage_v1.is_some() && g.term_end-g.qualified_at>WEEK)
            || self.valid_until <= g.accepted_at
            || self.valid_until - g.accepted_at > 900
            || g.verified_at_acceptance >= 5
            || self.rate_mbp_per_hour <= 0
            || (g.pack.is_some() && g.coverage_v1.is_none())
            || g.supplement_mbp_per_hour()? != self.rate_mbp_per_hour
        {
            return Err(UNFUNDED);
        }
        let manifest = PosFileManifest {
            info_hash: hash(&g.generation)?,
            file_index: g.pack.map_or(0, |p| p.file_index),
            file_length: g.size_bytes,
            piece_length: g.piece_bytes,
            pieces_root: hash(&g.pieces_root)?,
        };
        let (_, _, pieces) = manifest.validate().map_err(|_| INVALID)?;
        if pieces < POS_BURST_BLOCK_COUNT as u64 || pieces > MAX_TORRENT_PIECES as u64 {
            return Err(INVALID);
        }
        if let Some(pack) = g.pack {
            pack.validate(g, pieces)?;
        }
        let cost = (g.term_end - g.qualified_at).min(WEEK) * self.rate_mbp_per_hour / HOUR;
        if cost == 0
            || self
                .batch_plan_sha256
                .as_ref()
                .is_some_and(|id| !valid_hex(id, 64))
            || g.bonus_limit_mbp
                .is_some_and(|cap| cap <= 0 || cap >= cost || self.batch_plan_sha256.is_none())
        {
            return Err(UNFUNDED);
        }
        Ok(g.bonus_limit_mbp.unwrap_or(cost))
    }

    pub(super) fn validate(&self, trust: &Trust, policy: &Policy) -> Result<i64> {
        trust.check_recipient(&self.target, policy)?;
        let g = &self.grant;
        // Check at the quoted time so an expired policy never erases a debt.
        policy.verify(&self.target, true, g.accepted_at)?;
        if g.policy_digest != policy.terms.commitment()?
            || policy.terms.require_coverage && g.coverage_v1.is_none()
            || g.term_end > policy.terms.expires_at - REVIEW_WINDOW
        {
            return Err(UNFUNDED);
        }
        self.maximum()
    }

    /// Validate live terms before the issuer signs a nomination or final
    /// quote. A batch nomination is never sufficient for member consent.
    pub fn preview(&self, trust: &Trust, policy: &Policy, now: i64) -> Result<i64> {
        if trust.funded_mbp.is_none() || (self.batch_plan_sha256.is_some() && !trust.batch_only) {
            return Err(UNFUNDED);
        }
        if !(self.grant.accepted_at..self.valid_until.min(self.grant.term_end)).contains(&now) {
            return Err("reward_expired");
        }
        self.validate(trust, policy)
    }

    pub(super) fn matches(&self, a: &Award) -> Result<()> {
        self.matches_service(&a.grant, &a.profile_id)
    }

    pub(in crate::rewards) fn matches_service(&self, grant: &Grant, profile: &str) -> Result<()> {
        let mut actual = grant.clone();
        let quoted = &self.grant;
        // Grants can qualify later. Enforce the new seven-day stop, with the
        // advertised end as a hard cap, then compare all other signed fields.
        if !(quoted.qualified_at..=self.latest_qualification).contains(&actual.qualified_at)
            || actual.term_end
                != quoted
                    .term_end
                    .min(actual.qualified_at.saturating_add(WEEK))
            || self.target.profile_id != profile
        {
            return Err(UNFUNDED);
        }
        actual.qualified_at = quoted.qualified_at;
        actual.term_end = quoted.term_end;
        if digest(&actual)? != digest(quoted)? {
            return Err(UNFUNDED);
        }
        Ok(())
    }
}

impl Offer {
    fn bytes(&self) -> Result<Vec<u8>> {
        canonical(&("monarr.mycelium.rescue-consent.v1", self))
    }
    pub fn verify(&self) -> Result<()> {
        self.quote.maximum()?;
        verify(
            &self.quote.target.issuer_key,
            &self.quote.bytes()?,
            &self.issuer_signature,
        )
    }
    fn scoped_bytes(&self, scope: &str) -> Result<Vec<u8>> {
        if !valid_hex(scope, 64) {
            return Err(UNFUNDED);
        }
        canonical(&("monarr.mycelium.rescue-consent.v2", self, scope))
    }

    /// A volunteer may accept only the final issuer-approved quote.
    pub fn preview(&self, trust: &Trust, policy: &Policy, now: i64) -> Result<i64> {
        if trust.batch_only != self.quote.batch_plan_sha256.is_some() {
            return Err(UNFUNDED);
        }
        self.verify()?;
        self.quote.preview(trust, policy, now)
    }

    /// Bind new local consents to the pinned authority and its operating mode.
    /// Call only inside the authenticated user's explicit confirmation.
    pub fn accept_for(
        self,
        member: &SwarmSigningKey,
        trust: &Trust,
        policy: &Policy,
    ) -> Result<Acceptance> {
        self.preview(trust, policy, Utc::now().timestamp())?;
        if member.public_key_b64() != self.quote.target.member_key {
            return Err(UNFUNDED);
        }
        let scope = digest(trust)?;
        let member_signature = member.sign_b64(&self.scoped_bytes(&scope)?);
        Ok(Acceptance {
            offer: self,
            member_signature,
            scope_sha256: Some(scope),
        })
    }

    /// Invoke only after displaying the exact issuer-approved terms and
    /// receiving the member's consent. A transport probe cannot stand in for it.
    pub fn accept(self, member: &SwarmSigningKey) -> Result<Acceptance> {
        self.verify()?;
        if member.public_key_b64() != self.quote.target.member_key {
            return Err(UNFUNDED);
        }
        let member_signature = member.sign_b64(&self.bytes()?);
        Ok(Acceptance {
            offer: self,
            member_signature,
            scope_sha256: None,
        })
    }
}

impl Acceptance {
    pub fn verify(&self) -> Result<()> {
        self.offer.verify()?;
        let signed = match &self.scope_sha256 {
            Some(scope) => self.offer.scoped_bytes(scope)?,
            None => self.offer.bytes()?,
        };
        verify(
            &self.offer.quote.target.member_key,
            &signed,
            &self.member_signature,
        )
    }
}

impl Commitment {
    fn bytes(&self) -> Result<Vec<u8>> {
        canonical(&(
            "monarr.mycelium.rescue-commitment.v1",
            &self.acceptance_sha256,
            &self.scope_sha256,
            self.committed_at,
            self.maximum_mbp,
        ))
    }
    pub(super) fn new(
        trust: &Trust,
        a: &Acceptance,
        now: i64,
        maximum_mbp: i64,
        signer: Option<&SwarmSigningKey>,
    ) -> Result<Self> {
        let scope_sha256 = digest(trust)?;
        if a.scope_sha256
            .as_ref()
            .is_some_and(|scope| scope != &scope_sha256)
        {
            return Err(UNFUNDED);
        }
        let mut record = Self {
            acceptance_sha256: digest(a)?,
            scope_sha256,
            committed_at: now,
            maximum_mbp,
            signature: String::new(),
        };
        if let Some(sk) = signer {
            record.signature = sk.sign_b64(&record.bytes()?);
        }
        Ok(record)
    }
    /// Verify a historical commitment. An active offer also needs the current
    /// authority statement, valid membership and an unexpired term.
    pub fn verify(&self, authority_key: &str, a: &Acceptance) -> Result<()> {
        a.verify()?;
        let q = &a.offer.quote;
        if !valid_hex(&self.scope_sha256, 64)
            || a.scope_sha256
                .as_ref()
                .is_some_and(|scope| scope != &self.scope_sha256)
            || self.acceptance_sha256 != digest(a)?
            || !(q.grant.accepted_at..q.valid_until.min(q.grant.term_end))
                .contains(&self.committed_at)
            || self.maximum_mbp != q.maximum()?
        {
            return Err(UNFUNDED);
        }
        verify(authority_key, &self.bytes()?, &self.signature)
    }
}
