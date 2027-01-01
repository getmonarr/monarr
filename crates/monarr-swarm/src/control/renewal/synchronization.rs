//! Synchronize root-signed checkpoints without giving the coordinator root authority.
use super::governance::{Checkpoint, VerifiedRoster, MAX_CHECKPOINTS};
use super::*;
use monarr_swarm_crypto::{genesis::SwarmGenesis, SigEnvelope};

impl SwarmDb {
    async fn pinned_history(&self) -> Result<(SigEnvelope<SwarmGenesis>, Vec<Checkpoint>)> {
        self.call_conn(|c| {
            let bad = || policy("invalid pinned governance history");
            let mut query = c
                .prepare(
                    "SELECT epoch_num, signed_blob FROM swarm_governance_epochs
                 ORDER BY epoch_num LIMIT ?1",
                )
                .map_err(db_err)?;
            let mut rows = query.query([MAX_CHECKPOINTS + 2]).map_err(db_err)?;
            let first = rows.next().map_err(db_err)?.ok_or_else(bad)?;
            if first.get::<_, u64>(0).map_err(db_err)? != 0 {
                return Err(bad());
            }
            let bytes = first.get::<_, Vec<u8>>(1).map_err(db_err)?;
            let genesis =
                SigEnvelope::<SwarmGenesis>::from_bounded_json(&bytes).map_err(|_| bad())?;
            let mut chain = Vec::new();
            while let Some(row) = rows.next().map_err(db_err)? {
                let number = row.get::<_, usize>(0).map_err(db_err)?;
                if chain.len() >= MAX_CHECKPOINTS || number != chain.len() + 1 {
                    return Err(bad());
                }
                let blob = row.get::<_, Vec<u8>>(1).map_err(db_err)?;
                chain.push(Checkpoint::from_bounded_json(&blob).map_err(|_| bad())?);
            }
            Ok((genesis, chain))
        })
        .await
    }

    pub(in crate::control) async fn renewal_head(
        &self,
        swarm: &str,
        generation: i64,
        roster: &[SwarmSupernodeCert],
        now: DateTime<Utc>,
    ) -> Result<Option<VerifiedRoster>> {
        if generation == 0 {
            return Ok(None);
        }
        let (genesis, chain) = self.pinned_history().await?;
        let verified = VerifiedRoster::verify(&genesis, swarm, generation as u64, &chain, now)?;
        if verified.roster().len() != roster.len()
            || !verified.roster().iter().all(|sn| roster.contains(sn))
        {
            return Err(policy(
                "pinned roster disagrees with signed governance history",
            ));
        }
        Ok(Some(verified))
    }

    /// Check the entire response before advancing. Each durable append also
    /// checks its predecessor, so an interrupted sync resumes at a valid prefix.
    pub async fn sync_renewal_history(
        &self,
        swarm: &str,
        chain: &[Checkpoint],
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let (genesis, old) = self.pinned_history().await?;
        if !chain.starts_with(&old) {
            return Err(policy("governance history changed or regressed"));
        }
        VerifiedRoster::verify_for_sync(&genesis, swarm, chain.len() as u64, chain, now)?;
        for update in &chain[old.len()..] {
            self.sync_profile_governance(swarm, Some(update), now)
                .await?;
        }
        if self.sync_profile_governance(swarm, None, now).await? != Some(chain.len() as u64) {
            return Err(policy("governance changed during synchronization"));
        }
        Ok(chain.len() > old.len())
    }
}
