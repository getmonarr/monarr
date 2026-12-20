//! Resolve flat PAR2 payload names before invoking the isolated verifier.
//! Only private copies move. A fingerprint is a candidate for verification,
//! never permission to publish a file.
use super::{policy, rename_exclusive, Inputs};
use monarr_archive::Par2Fingerprint;
use monarr_core::config::UsenetConfig;
use monarr_core::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct Plan {
    sizes: BTreeMap<String, u64>,
    lengths: BTreeSet<u64>,
    targets: BTreeMap<(u64, Par2Fingerprint), Option<String>>,
    needed: usize,
    claimed: BTreeSet<String>,
    aliases: BTreeMap<String, String>,
}

impl Plan {
    pub(super) fn new(cfg: &UsenetConfig, inputs: &Inputs) -> Result<Self> {
        if inputs.sets.is_empty() {
            return Err(policy("empty PAR2 set"));
        }
        let mut plan = Self::default();
        let mut total = 0u64;
        let mut folded = BTreeSet::new();
        let mut absent = 0usize;
        for set in inputs.sets.values() {
            if set.protected.is_empty() {
                return Err(policy("missing PAR2 Main packet"));
            }
            for key in &set.protected {
                let desc = set
                    .members
                    .get(key)
                    .ok_or_else(|| policy("missing PAR2 file descriptor"))?;
                let name = &desc.name;
                if !folded.insert(name.to_lowercase()) {
                    return Err(policy("overlapping PAR2 sets"));
                }
                plan.sizes.insert(name.clone(), desc.size);
                total = total
                    .checked_add(desc.size)
                    .ok_or_else(|| policy("PAR2 recovery size exceeds configured limit"))?;
                if plan.sizes.len() > cfg.processing.max_files
                    || total > cfg.processing.max_output_bytes
                {
                    return Err(policy("PAR2 recovery size exceeds configured limit"));
                }
                if !inputs.names.contains(name) {
                    absent += 1;
                    plan.lengths.insert(desc.size);
                    // Remember collisions across all sets. Do not let insertion
                    // order decide between equally plausible destinations.
                    plan.targets
                        .entry((desc.size, desc.fingerprint))
                        .and_modify(|target| *target = None)
                        .or_insert_with(|| Some(name.clone()));
                }
            }
        }
        let mut case_aliases = BTreeMap::new();
        let mut by_folded: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for name in plan.sizes.keys() {
            by_folded
                .entry(name.to_lowercase())
                .or_default()
                .push(name.clone());
        }
        // Track inputs that are unambiguously absent from plan.sizes only by ASCII case
        // or damaged obfuscated payloads eligible for PAR2 verification/repair.
        for name in &inputs.names {
            if !plan.sizes.contains_key(name) {
                let low = name.to_lowercase();
                if let Some(targets) = by_folded.get(&low) {
                    if targets.len() == 1 && !inputs.names.contains(&targets[0]) {
                        case_aliases.insert(name.clone(), targets[0].clone());
                        continue;
                    }
                    return Err(policy("damaged inputs are not uniquely covered by PAR2"));
                }
            }
        }
        // Unmapped damaged obfuscated inputs remain fail-closed (see
        // native_par2_alias_requires_an_intact_source_and_a_matching_tail): only
        // names present in plan.sizes or unambiguously matching by ASCII case pass.
        if !inputs
            .damaged
            .iter()
            .all(|name| plan.sizes.contains_key(name) || case_aliases.contains_key(name))
        {
            return Err(policy("damaged inputs are not uniquely covered by PAR2"));
        }
        plan.claimed.extend(case_aliases.values().cloned());
        plan.aliases.extend(case_aliases);
        // Entirely missing NNTP files have no staged bytes. Leave precisely
        // those slots open for ordinary recovery by the worker.
        plan.needed = absent
            .checked_sub(inputs.missing)
            .ok_or_else(|| policy("damaged inputs are not uniquely covered by PAR2"))?;
        Ok(plan)
    }

    pub(super) fn candidate(&self, name: &str, size: u64) -> bool {
        self.needed != 0
            && self.lengths.contains(&size)
            && !self.sizes.contains_key(name)
            && !self.aliases.contains_key(name)
    }

    pub(super) fn observe(&mut self, name: &str, size: u64, hash: Par2Fingerprint) -> Result<()> {
        if self.aliases.contains_key(name) {
            return Ok(());
        }
        if let Some(target) = self.targets.get(&(size, hash)) {
            let target = target
                .as_ref()
                .ok_or_else(|| policy("ambiguous PAR2 payload name"))?;
            if !self.claimed.insert(target.clone()) {
                return Err(policy("ambiguous PAR2 payload source"));
            }
            self.aliases.insert(name.to_owned(), target.clone());
        }
        Ok(())
    }

    pub(super) async fn apply(
        self,
        work: &Path,
        inputs: &mut Inputs,
        group_volumes: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if self.aliases.len() != self.needed {
            return Err(policy("damaged inputs are not uniquely covered by PAR2"));
        }
        // External par2 discovers siblings by their common stem. The native
        // worker already scans every volume using the packet's recovery ID.
        let mut volumes = BTreeMap::new();
        if group_volumes {
            inputs.parity.clear();
            for set in inputs.sets.values_mut() {
                let stem = format!("monarr-{:016x}", rand::random::<u64>());
                for (position, source) in set.volumes.iter_mut().enumerate() {
                    let name = if position == 0 {
                        set.seed = format!("{stem}.par2");
                        set.seed.clone()
                    } else {
                        format!("{stem}.vol{:05}+01.par2", position - 1)
                    };
                    inputs.parity.push(name.clone());
                    volumes.insert(std::mem::replace(source, name.clone()), name);
                }
            }
        }
        let mut aliases = self.aliases;
        if !aliases.is_empty() || !volumes.is_empty() {
            let dir = work.to_owned();
            let token = cancel.clone();
            aliases = tokio::task::spawn_blocking(move || {
                for (old, new) in aliases.iter().chain(&volumes) {
                    if token.is_cancelled() {
                        return Err(policy("Usenet processing cancelled"));
                    }
                    let from = dir.join(old);
                    let to = dir.join(new);
                    if old.eq_ignore_ascii_case(new) && old != new {
                        // Two-step hop handles case-only renames on case-insensitive filesystems.
                        let tmp = dir.join(format!(".case-{:016x}", rand::random::<u64>()));
                        std::fs::rename(&from, &tmp)?;
                        std::fs::rename(&tmp, &to)?;
                        continue;
                    }
                    if !rename_exclusive(&from, &to)? {
                        // The private directory is disposable. No durability
                        // barrier is needed until final publication.
                        std::fs::hard_link(&from, &to)?;
                        std::fs::remove_file(&from)?;
                    }
                }
                Ok(aliases)
            })
            .await
            .map_err(|_| policy("PAR2 payload staging failed"))??;
        }
        for original in aliases.keys() {
            inputs.names.remove(original);
        }
        inputs.names.extend(self.sizes.keys().cloned());
        inputs.sizes = self.sizes;
        inputs.aliases = aliases;
        Ok(())
    }
}
