//! A reviewed edition has one hourly rate. Each separately proven real file
//! receives only its byte share. No credit is inferred from a neighboring file.
use super::*;
use monarr_swarm_econ::mint::rescue_edition_shares_mbp_per_hour;

const OVERLAP: &str = "reward_overlap";
const TAG: &str = "coverage-v1:";
// Keep room for the policy, signed job and target in a 16 KiB envelope.
// The envelope size check is still authoritative.
const MAX_FILES: usize = 48;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoverageFile {
    pub edition_id: String,
    pub pieces_root: String,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditionCoverage {
    /// Versioned identifier assigned by independent review. Comparable
    /// wrappers of this edition must carry the same identifier and file set.
    pub budget_id: String,
    /// Real-file order in the pack. A single uses the same reviewed set.
    pub files: Vec<CoverageFile>,
}

impl EditionCoverage {
    // Stable across differently ordered wrappers, members, terms and tiers.
    // Layout revisions and a different media floor need independent review.
    pub(super) fn layout_key(&self, audio_or_ebook: bool) -> Result<String> {
        let mut files: Vec<_> = self.files.iter().collect();
        files.sort_unstable_by_key(|f| &f.edition_id);
        digest(&("monarr.mycelium.edition-budget.v1", audio_or_ebook, files))
    }

    fn selected_rate(&self, g: &Grant) -> Result<i64> {
        if !(2..=MAX_FILES).contains(&self.files.len())
            || !valid_hex(&self.budget_id, 64)
            || !g.piece_bytes.is_power_of_two()
            || g.piece_bytes < MERKLE_BLOCK_SIZE
            || u64::from(g.piece_bytes) > MAX_PIECE_LENGTH
        {
            return Err(INVALID);
        }
        let mut roots = BTreeSet::new();
        let mut weights = Vec::with_capacity(self.files.len());
        let mut selected = None;
        let mut bytes = 0u64;
        let mut pieces = 0u64;
        for (i, f) in self.files.iter().enumerate() {
            if !valid_hex(&f.edition_id, 64)
                || f.edition_id == self.budget_id
                || !valid_hex(&f.pieces_root, 64)
                || !roots.insert(&f.pieces_root)
            {
                return Err(INVALID);
            }
            if f.edition_id == g.edition_id {
                if g.pieces_root != f.pieces_root
                    || g.size_bytes != f.size_bytes
                    || g.pack.is_some_and(|p| {
                        p.file_index as usize != i || u64::from(p.first_piece) != pieces
                    })
                {
                    return Err(INVALID);
                }
                selected = Some(i);
            }
            weights.push((f.edition_id.as_str(), f.size_bytes));
            bytes = bytes.checked_add(f.size_bytes).ok_or(INVALID)?;
            pieces = pieces
                .checked_add(f.size_bytes.div_ceil(u64::from(g.piece_bytes)))
                .ok_or(INVALID)?;
        }
        if g.pack.is_some_and(|p| {
            p.file_count as usize != self.files.len()
                || p.total_bytes != bytes
                || pieces > MAX_TORRENT_PIECES as u64
        }) {
            return Err(INVALID);
        }
        let index = selected.ok_or(INVALID)?;
        let rates = rescue_edition_shares_mbp_per_hour(
            &weights,
            g.audio_or_ebook,
            g.verified_at_acceptance,
        )
        .ok_or(INVALID)?;
        Ok(rates[index])
    }

    fn contains(&self, id: &str, root: &str) -> bool {
        self.budget_id == id
            || self
                .files
                .iter()
                .any(|f| f.edition_id == id || f.pieces_root == root)
    }
}

impl Grant {
    /// Compute the supplement for just this proven file. Never quote the
    /// entire group for one of its shares, including in a single-file wrapper.
    pub fn supplement_mbp_per_hour(&self) -> Result<i64> {
        let rate = match &self.coverage_v1 {
            Some(map) => map.selected_rate(self)?,
            None => rescue_supplement_mbp_per_hour(
                self.size_bytes,
                self.audio_or_ebook,
                self.verified_at_acceptance,
            ),
        };
        validate_bonus_limit(rate, self.bonus_limit_mbp)?;
        Ok(rate)
    }

    pub(crate) fn validate_coverage(&self) -> Result<()> {
        if (self.coverage_v1.is_some() || self.bonus_limit_mbp.is_some())
            && self.supplement_mbp_per_hour()? == 0
        {
            return Err("no_rescue_supplement");
        }
        Ok(())
    }

    // Tag new keys so losing the mapping cannot turn a grouped award into a
    // legacy claim. Existing commitments and signed documents stay unchanged.
    pub(super) fn journal_key(&self) -> Result<String> {
        let hash = digest(self)?;
        Ok(if self.coverage_v1.is_some() {
            format!("{TAG}{hash}")
        } else {
            hash
        })
    }
}

// Store one map per grant, not one per service observation. These rows
// contain metadata only. The first grouped issue upgrades either journal
// atomically. A preview always rolls back, including any table creation.
const MAPPINGS: &str = "
CREATE TABLE IF NOT EXISTS swarm_rescue_coverage_v1(
    grant_hash TEXT PRIMARY KEY, terms BLOB NOT NULL, budget TEXT NOT NULL, layout TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS rescue_coverage_budget_v1 ON swarm_rescue_coverage_v1(budget,layout);";

fn check_budget(tx: &Connection, g: &Grant, key: &str) -> Result<()> {
    let Some(map) = &g.coverage_v1 else {
        return Ok(());
    };
    tx.execute_batch(MAPPINGS).map_err(|_| DB)?;
    // Even a different member or later term cannot change the reviewed
    // file set for this version. Pricing tiers can change between terms.
    let conflict: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM swarm_rescue_coverage_v1 WHERE budget=?1 AND layout!=?2)",
            params![map.budget_id, map.layout_key(g.audio_or_ebook)?],
            |r| r.get(0),
        )
        .map_err(|_| DB)?;
    if conflict {
        return Err(OVERLAP);
    }
    let continued: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM swarm_rescue_issued_v1 WHERE slot=?1 AND grant_hash=?2)",
            params![g.reservation_id, key],
            |r| r.get(0),
        )
        .map_err(|_| DB)?;
    if continued {
        check_record(tx, g)?;
    }
    Ok(())
}

pub(super) fn save(tx: &Connection, g: &Grant, key: &str) -> Result<()> {
    if let Some(map) = &g.coverage_v1 {
        tx.execute(
            "INSERT INTO swarm_rescue_coverage_v1(grant_hash,terms,budget,layout)
             VALUES(?1,?2,?3,?4) ON CONFLICT(grant_hash) DO NOTHING",
            params![
                key,
                canonical(g)?,
                map.budget_id,
                map.layout_key(g.audio_or_ebook)?
            ],
        )
        .map_err(|_| DB)?;
        check_record(tx, g)?;
    }
    Ok(())
}

fn load(db: &Connection, key: &str) -> Result<Grant> {
    let (bytes, budget, layout): (Vec<u8>, String, String) = db
        .query_row(
            "SELECT terms,budget,layout FROM swarm_rescue_coverage_v1 WHERE grant_hash=?1
         AND length(terms)<=16384",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|_| DB)?;
    let g: Grant = serde_json::from_slice(&bytes).map_err(|_| DB)?;
    let map = g.coverage_v1.as_ref().ok_or(DB)?;
    if map.budget_id != budget
        || map.layout_key(g.audio_or_ebook)? != layout
        || g.journal_key()? != key
        || canonical(&g)? != bytes
    {
        return Err(DB);
    }
    Ok(g)
}

pub(super) fn check_record(db: &Connection, g: &Grant) -> Result<()> {
    if g.coverage_v1.is_some() {
        load(db, &g.journal_key()?)?;
    }
    Ok(())
}

// Terms with no shared file or wrapper are independent. Within one reviewed
// edition, an overlapping second term is safe only for a distinct file with
// the same frozen price and exact canonical set. Changing the torrent order
// never changes a file's share. A single matching hash is ambiguous.
pub(super) fn compatible(g: &Grant, prior: &Grant) -> bool {
    let Some(previous) = &prior.coverage_v1 else {
        return false;
    };
    let same_v1 = g.info_hash_v1 == prior.info_hash_v1;
    let same_v2 = g.generation == prior.generation;
    let Some(map) = &g.coverage_v1 else {
        return !same_v1 && !same_v2 && !previous.contains(&g.edition_id, &g.pieces_root);
    };
    if same_v1 != same_v2 {
        return false;
    }
    if map.budget_id != previous.budget_id {
        return !same_v1
            && !previous.files.iter().any(|f| f.edition_id == map.budget_id)
            && !map
                .files
                .iter()
                .any(|f| previous.contains(&f.edition_id, &f.pieces_root));
    }
    if same_v1
        && (map != previous
            || g.piece_bytes != prior.piece_bytes
            || g.pack.is_none()
            || prior.pack.is_none())
    {
        return false;
    }
    g.edition_id != prior.edition_id
        && g.pieces_root != prior.pieces_root
        && g.policy_digest == prior.policy_digest
        && g.subnet_tag == prior.subnet_tag
        && g.verified_at_acceptance == prior.verified_at_acceptance
        && g.audio_or_ebook == prior.audio_or_ebook
        && g.accepted_at == prior.accepted_at
        && g.term_end == prior.term_end
        && map.files.len() == previous.files.len()
        && map.files.iter().all(|f| previous.files.contains(f))
}

/// Called by the allocator and the member under their respective writer locks.
/// Check every overlapping term, including zero payments and other wrappers.
pub(super) fn check_overlap(db: &Connection, a: &Award, key: &str) -> Result<()> {
    let g = &a.grant;
    check_budget(db, g, key)?;
    let mut stmt = db
        .prepare(
            "SELECT DISTINCT grant_hash,slot,edition,root,ih,generation,member,qualified,term_end
         FROM swarm_rescue_issued_v1
         WHERE (slot=?1 AND grant_hash!=?2)
            OR (member=?3 AND ((start<?4 AND finish>?5)
                 OR (slot!=?1 AND qualified<?6 AND term_end>?7)))",
        )
        .map_err(|_| DB)?;
    let mut rows = stmt
        .query(params![
            g.reservation_id,
            key,
            g.member_id,
            a.closing.observation.at,
            a.opening.observation.at,
            g.term_end,
            g.qualified_at
        ])
        .map_err(|_| DB)?;
    while let Some(row) = rows.next().map_err(|_| DB)? {
        let text = |i: usize| row.get::<_, String>(i).map_err(|_| DB);
        let prior_key = text(0)?;
        let slot = text(1)?;
        if slot == g.reservation_id {
            return Err(OVERLAP);
        }
        let (id, root, ih, generation) = (text(2)?, text(3)?, text(4)?, text(5)?);
        if prior_key.starts_with(TAG) {
            let prior = load(db, &prior_key)?;
            if prior.reservation_id != slot
                || prior.edition_id != id
                || prior.pieces_root != root
                || prior.info_hash_v1 != ih
                || prior.generation != generation
                || prior.member_id != text(6)?
                || prior.qualified_at != row.get::<_, i64>(7).map_err(|_| DB)?
                || prior.term_end != row.get::<_, i64>(8).map_err(|_| DB)?
            {
                return Err(DB);
            }
            if !compatible(g, &prior) {
                return Err(OVERLAP);
            }
        } else if !valid_hex(&prior_key, 64)
            || id == g.edition_id
            || root == g.pieces_root
            || ih == g.info_hash_v1
            || generation == g.generation
            || g.coverage_v1
                .as_ref()
                .is_some_and(|map| map.contains(&id, &root))
        {
            return Err(OVERLAP);
        }
    }
    Ok(())
}
