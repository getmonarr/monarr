//! Tracker retention for library optimization. Client counters are estimates,
//! not tracker account credit. A preview never grants permission to detach.
use super::{
    btn_bonus_points_per_day, btn_rarity_multiplier, canonical_tracker_group,
    is_hnr_satisfied_with_rules, share_limits, tracker_domains_equivalent, GuardianEngine,
    GuardianRuleSet, StoragePolicy,
};
use chrono::{DateTime, Utc};
use monarr_clients::TransferRouter;
use monarr_core::{
    config::GuardianConfig, is_immutable_btn_tracker_domain, is_restricted_catalog_path,
    MonarrError, Result, TransferDetailView, TransferInfo, TransferState, TransferTrackerInfo,
};
use monarr_db::Database;
use monarr_storage::StorageEngine;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedMode {
    Both,
    Either,
    Time,
    Ratio,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedRule {
    pub tracker_domain: String,
    pub min_seed_hours: f64,
    pub min_ratio: f64,
    pub mode: SeedMode,
    /// Optional estimate for trackers with a custom sole-seeder reward.
    pub bonus_multiplier: Option<f64>,
    /// Optional stricter minimum number of other seeders. The global floor always applies.
    pub protect_below: Option<u32>,
}

fn domain(value: &str) -> Option<String> {
    let host = value.trim().trim_end_matches('.');
    (host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }))
    .then(|| canonical_tracker_group(host))
}

impl SeedRule {
    pub fn canonicalize(&mut self) {
        if let Some(host) = domain(&self.tracker_domain) {
            self.tracker_domain = host;
        }
    }

    pub fn validate(&self) -> Result<()> {
        if domain(&self.tracker_domain).is_none() {
            return Err(MonarrError::Config(
                "Enter a tracker hostname without an announce URL or passkey.".into(),
            ));
        }
        if !self.min_seed_hours.is_finite()
            || self.min_seed_hours < 0.
            || !self.min_ratio.is_finite()
            || self.min_ratio < 0.
            || (self.mode != SeedMode::Ratio && self.min_seed_hours == 0.)
            || (self.mode != SeedMode::Time && self.min_ratio == 0.)
        {
            return Err(MonarrError::Config(
                "Each enabled seed time or ratio goal must be positive.".into(),
            ));
        }
        if self.protect_below == Some(0)
            || self
                .bonus_multiplier
                .is_some_and(|m| !m.is_finite() || m < 1.)
        {
            return Err(MonarrError::Config(
                "The seeder threshold and bonus multiplier must be at least one when set.".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn met(&self, hours: f64, ratio: f64) -> bool {
        let time_ok = hours >= self.min_seed_hours;
        let ratio_ok = ratio >= self.min_ratio;
        match self.mode {
            SeedMode::Both => time_ok && ratio_ok,
            SeedMode::Either => time_ok || ratio_ok,
            SeedMode::Time => time_ok,
            SeedMode::Ratio => ratio_ok,
        }
    }
}

pub fn validate_rules(rules: &mut [SeedRule]) -> Result<()> {
    let mut domains = HashSet::new();
    for rule in rules {
        rule.validate()?;
        rule.canonicalize();
        if !domains.insert(rule.tracker_domain.clone()) {
            return Err(MonarrError::Config(
                "Only one rule is allowed per tracker, including aliases.".into(),
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SeedStatus {
    /// Local to the inventory response, groups tracker rows without exposing hashes.
    pub transfer_id: usize,
    #[serde(skip)]
    pub info_hash: String,
    #[serde(skip)]
    pub instance_id: String,
    pub name: String,
    pub tracker_domain: String,
    pub seed_hours: f64,
    pub ratio: f64,
    pub min_seed_hours: f64,
    pub min_ratio: f64,
    pub mode: SeedMode,
    pub age_days: Option<i64>,
    pub age_source: &'static str,
    pub seeders: Option<u32>,
    pub other_seeders: Option<u32>,
    pub minimum_other_seeders: u32,
    pub seeding: bool,
    pub rare: bool,
    pub sole_seeder: bool,
    pub bonus_multiplier: Option<f64>,
    pub bonus_per_day: Option<f64>,
    pub satisfied: bool,
    pub reason: String,
}

impl SeedStatus {
    pub fn storage_hold(&self, permanent_delete: bool) -> Option<&str> {
        if !self.satisfied {
            return Some(&self.reason);
        }
        (permanent_delete
            && self
                .other_seeders
                .is_none_or(|n| n < self.minimum_other_seeders))
        .then_some(
            "Permanent deletion requires confirmed seeder counts meeting every tracker minimum",
        )
    }
}

#[derive(Default)]
struct Swarm {
    working: bool,
    uncertain: bool,
    seeders: Option<u32>,
}

fn swarm_size(count: Option<i64>) -> Option<u32> {
    count.and_then(|n| n.try_into().ok())
}

fn matching_rule<'a>(host: &str, rules: &'a [SeedRule]) -> Option<&'a SeedRule> {
    rules
        .iter()
        .filter(|r| tracker_domains_equivalent(host, &r.tracker_domain))
        .max_by_key(|r| r.tracker_domain.len())
}

fn minimum_others(rule: Option<&SeedRule>) -> u32 {
    rule.and_then(|r| r.protect_below)
        .unwrap_or_default()
        .max(monarr_core::MIN_OTHER_SEEDERS)
}

impl Swarm {
    fn confirmed(&self, t: &TransferInfo) -> bool {
        self.working
            && !self.uncertain
            && t.has_tracker_error != Some(true)
            && t.has_tracker_warning != Some(true)
            && t.has_other_announce_error != Some(true)
    }

    fn hold(
        &self,
        t: &TransferInfo,
        shared: bool,
        rule: Option<&SeedRule>,
        minimum: u32,
    ) -> Option<&'static str> {
        if shared {
            return Some("Multiple trackers share counters. Individual credit is unverified");
        }
        if !self.confirmed(t) {
            return Some("Tracker confirmation unavailable");
        }
        if t.state != TransferState::Seeding
            || t.progress != 1.
            || !t.ratio.is_finite()
            || t.ratio < 0.
        {
            return Some("A complete, active seed and valid counters are required");
        }
        match self.seeders.map(monarr_core::other_seeders) {
            None => return Some("Other seeder count unknown. Keep this torrent"),
            Some(n) if n < minimum => return Some("Protected by the low seeder rule"),
            _ => {}
        }
        let rule = rule?;
        if rule.validate().is_err() {
            return Some("Invalid seed rule");
        }
        (!rule.met(t.seed_time_secs as f64 / 3600., t.ratio))
            .then_some("Seed time or ratio goal pending")
    }
}

fn swarms(t: &TransferInfo, trackers: &[TransferTrackerInfo]) -> BTreeMap<String, Swarm> {
    // Never return URLs, passkeys or error strings. Account for a primary host
    // missing from /trackers and collapse only known aliases and exact mirrors.
    let mut by_host = BTreeMap::<String, Swarm>::new();
    if let Some(host) = t.tracker_domain.as_deref() {
        by_host.entry(domain(host).unwrap_or_default()).or_default();
    }
    for tracker in trackers {
        let host = url::Url::parse(&tracker.url)
            .ok()
            .filter(|u| matches!(u.scheme(), "https" | "http" | "udp"))
            .and_then(|u| domain(u.host_str()?))
            .unwrap_or_default();
        let swarm = by_host.entry(host).or_default();
        if tracker.status != "working"
            || !matches!(
                tracker.msg.trim().to_ascii_lowercase().as_str(),
                "" | "ok" | "success" | "working"
            )
        {
            swarm.uncertain = true;
            continue;
        }
        swarm.working = true;
        if let Some(count) = swarm_size(tracker.num_seeds) {
            // Mirrors sometimes report different totals. Use the smaller one
            // for protection, never add them together.
            swarm.seeders = Some(swarm.seeders.map_or(count, |n| n.min(count)));
        } else {
            // A missing count on any mirror cannot be cleared by a healthier mirror.
            swarm.uncertain = true;
        }
    }
    if by_host.is_empty() {
        by_host.insert(String::new(), Swarm::default());
    }
    // Aggregate client counts can be stale or refer to another tracker.
    by_host
}

fn assess(
    detail: &TransferDetailView,
    storage: &StoragePolicy,
    cfg: &GuardianConfig,
    guardian: &GuardianRuleSet,
    now: DateTime<Utc>,
) -> Vec<SeedStatus> {
    let t = &detail.info;
    let hours = t.seed_time_secs as f64 / 3600.;
    let seeding = t.state == TransferState::Seeding && t.progress == 1.;
    let (start, age_source) = if let Some(created) = t
        .creation_date
        .filter(|n| *n > 0 && *n <= now.timestamp())
        .and_then(|n| DateTime::from_timestamp(n, 0))
    {
        (Some(created), "created")
    } else if t.added_at.timestamp() > 0 && t.added_at <= now {
        (Some(t.added_at), "added")
    } else {
        (None, "unknown")
    };
    let swarms = swarms(t, &detail.trackers);
    let shared = swarms.len() > 1;
    let mut out = Vec::new();
    for (host, swarm) in swarms {
        let rule = matching_rule(&host, &storage.rules);
        let mut scoped = t.clone();
        scoped.tracker_domain = Some(host.clone());
        let policy = share_limits::resolve_tracker_policy(&scoped, cfg, guardian);
        let known = policy.rule_name.is_some() && policy.enforce_hnr;
        let is_btn = is_immutable_btn_tracker_domain(&host);
        let seeders = swarm.seeders;
        let healthy = swarm.confirmed(t);
        let other_seeders = seeders
            .filter(|_| healthy && !shared)
            .map(monarr_core::other_seeders);
        let minimum_other_seeders = minimum_others(rule).max(storage.minimum_other_seeders);
        let sole_seeder = healthy && seeding && seeders == Some(1);
        let mut bonus_multiplier = None;
        let mut bonus_per_day = None;
        if healthy && seeding && !shared {
            if let Some(count) = seeders.filter(|&n| n > 0 && is_btn) {
                // Existing BTN estimate uses actual time spent seeding. Never
                // infer Internal membership or double-count a user multiplier.
                bonus_multiplier = Some(btn_rarity_multiplier(count));
                if t.total_bytes > 0 {
                    bonus_per_day = Some(
                        btn_bonus_points_per_day(
                            t.total_bytes,
                            count,
                            hours / 24.,
                            false,
                            sole_seeder,
                        )
                        .0,
                    );
                }
            }
            if sole_seeder {
                if let Some(custom) = rule.and_then(|r| r.bonus_multiplier) {
                    if bonus_multiplier != Some(custom) {
                        bonus_per_day = None;
                    }
                    bonus_multiplier = Some(custom);
                }
            }
        }
        let reason = if host.is_empty() {
            "Unknown tracker"
        } else if let Some(reason) = swarm.hold(t, shared, rule, minimum_other_seeders) {
            reason
        } else if rule.is_none() && !known {
            "Set a seed rule for this tracker"
        } else if share_limits::has_protected_tag_or_category(t, cfg).is_some() {
            "Guardian protects this tag or category"
        } else if policy.effective_bonus_protection(&scoped) && !storage.ignore_tracker_bonus() {
            "Guardian protects this tracker's bonus"
        } else if (policy.effective_bonus_protection(&scoped) && !known)
            || !is_hnr_satisfied_with_rules(&scoped, cfg, guardian, now)
        {
            "Guardian hit-and-run requirements pending"
        } else if policy.effective_bonus_protection(&scoped)
            && policy.waiting_for_max_limit(&scoped, now)
        {
            "Tracker retention limit not reached"
        } else {
            ""
        };
        out.push(SeedStatus {
            transfer_id: 0,
            info_hash: t.info_hash.to_ascii_lowercase(),
            instance_id: t.instance_id.clone(),
            name: monarr_core::redact_embedded_urls(&t.name),
            tracker_domain: host,
            seed_hours: hours,
            ratio: t.ratio,
            seeding,
            seeders,
            min_seed_hours: rule.map_or(policy.min_seed_hours, |r| r.min_seed_hours),
            min_ratio: rule.map_or(policy.min_ratio, |r| r.min_ratio),
            mode: rule.map_or(SeedMode::Either, |r| r.mode),
            age_days: start.map(|d| (now - d).num_days()),
            age_source,
            other_seeders,
            minimum_other_seeders,
            rare: other_seeders.is_some_and(|n| n < minimum_other_seeders),
            sole_seeder,
            bonus_multiplier,
            bonus_per_day,
            satisfied: reason.is_empty(),
            reason: if reason.is_empty() {
                "Seed requirements met"
            } else {
                reason
            }
            .into(),
        });
    }
    out
}

/// Snapshot indexes keep multiple transfers for the same file, including
/// cross-seeds that use different names for one inode.
#[derive(Debug, Default)]
pub struct SeedInventory {
    statuses: Vec<SeedStatus>,
    hashes: HashMap<String, Vec<usize>>,
    paths: HashMap<PathBuf, Vec<usize>>,
    identities: HashMap<(u64, u64), Vec<usize>>,
}

impl SeedInventory {
    pub fn all(&self) -> &[SeedStatus] {
        &self.statuses
    }

    fn select(&self, indices: Option<&Vec<usize>>) -> Vec<SeedStatus> {
        indices
            .into_iter()
            .flatten()
            .map(|&index| self.statuses[index].clone())
            .collect()
    }

    pub fn by_hash(&self, hash: &str) -> Vec<SeedStatus> {
        self.select(self.hashes.get(&hash.trim().to_ascii_lowercase()))
    }

    pub fn for_identity(&self, dev: u64, ino: u64) -> Vec<SeedStatus> {
        self.select(self.identities.get(&(dev, ino)))
    }

    pub fn for_file(&self, path: &Path) -> Vec<SeedStatus> {
        let mut rows = self.select(self.paths.get(path));
        if let Ok(id) = StorageEngine::inspect_file(path) {
            for row in self.for_identity(id.dev, id.ino) {
                if !rows.contains(&row) {
                    rows.push(row);
                }
            }
        }
        rows
    }

    fn index(&mut self, detail: &TransferDetailView, statuses: Vec<SeedStatus>, roots: &[PathBuf]) {
        let t = &detail.info;
        let first = self.statuses.len();
        self.statuses.extend(statuses.into_iter().map(|mut status| {
            status.transfer_id = first + 1;
            status
        }));
        let indices = first..self.statuses.len();
        self.hashes
            .entry(t.info_hash.trim().to_ascii_lowercase())
            .or_default()
            .extend(indices.clone());
        let mut indexed = HashSet::new();
        for file in &t.files {
            if !file.path.is_absolute() || !roots.iter().any(|r| file.path.starts_with(r)) {
                continue;
            }
            let Ok(id) = StorageEngine::catalog_source_identity(&file.path, roots) else {
                continue;
            };
            self.paths
                .entry(file.path.clone())
                .or_default()
                .extend(indices.clone());
            let key = (id.dev, id.ino);
            if id.ino != 0 && indexed.insert(key) {
                self.identities
                    .entry(key)
                    .or_default()
                    .extend(indices.clone());
            }
        }
    }
}

impl GuardianEngine {
    /// Re-evaluate a freshly inspected transfer just before cleanup. Callers
    /// must independently verify ownership, siblings and the replacement.
    pub fn seed_status(&self, detail: &TransferDetailView, rules: &[SeedRule]) -> Vec<SeedStatus> {
        self.storage_seed_status(
            detail,
            &StoragePolicy {
                rules: rules.to_vec(),
                ..Default::default()
            },
        )
    }

    pub(crate) fn storage_seed_status(
        &self,
        detail: &TransferDetailView,
        policy: &StoragePolicy,
    ) -> Vec<SeedStatus> {
        assess(detail, policy, &self.config(), &self.rule_set(), Utc::now())
    }

    pub async fn seed_inventory(&self, rules: &[SeedRule]) -> Result<SeedInventory> {
        self.storage_seed_inventory(&StoragePolicy {
            rules: rules.to_vec(),
            ..Default::default()
        })
        .await
    }

    /// Only the reviewed replacement policy may ignore tracker bonuses.
    pub async fn storage_seed_inventory(&self, policy: &StoragePolicy) -> Result<SeedInventory> {
        let mut policy = policy.clone();
        policy.validate()?;
        let cfg = self.config();
        let guardian = self.store().load_rule_set().await?;
        let details = self.transfers.list_seed_details().await?;
        let restricted = self.db.restricted_transfer_hashes().await?;
        let protected = self.db.with_conn_background(|conn| {
            // Match the exact receipt required by withdrawal_proof::published.
            // A client's counters alone cannot clear a protected private seed.
            let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
            let mut query = conn.prepare_cached(
                "SELECT lower(b.info_hash), CASE WHEN count(*)=1 AND min(s.satisfied)=1
                     AND max(s.hnr_active)=0 AND min(s.size_bytes)=m.size_bytes
                     AND min(s.release_title)=b.release_title THEN min(s.tracker_domain) END
                 FROM transfer_bindings b
                 LEFT JOIN media_files m ON m.source_info_hash=b.info_hash AND m.catalog_item_id=b.catalog_item_id
                 LEFT JOIN tracker_snatches s ON s.info_hash=b.info_hash
                 WHERE b.hnr_protected=1 AND b.state='seeding'
                 GROUP BY lower(b.info_hash)"
            ).map_err(err)?;
            let rows = query.query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?))).map_err(err)?;
            rows.collect::<std::result::Result<HashMap<_,_>,_>>().map_err(err)
        }).await?;
        let roots = self.download_roots.clone();
        tokio::task::spawn_blocking(move || {
            let now = Utc::now();
            let mut inventory = SeedInventory::default();
            let duplicate =
                super::duplicate_hashes(details.iter().map(|d| d.info.info_hash.as_str()));
            for detail in details {
                let t = &detail.info;
                let hash = t.info_hash.trim().to_ascii_lowercase();
                if restricted.contains(&hash)
                    || is_restricted_catalog_path(&t.save_path)
                    || t.category
                        .as_deref()
                        .is_some_and(|s| is_restricted_catalog_path(Path::new(s)))
                    || t.files.iter().any(|f| is_restricted_catalog_path(&f.path))
                {
                    continue;
                }
                let mut statuses = assess(&detail, &policy, &cfg, &guardian, now);
                if let Some(receipt) = protected.get(&hash) {
                    for status in &mut statuses {
                        if status.satisfied && receipt.as_deref().is_none_or(|d| d.is_empty() || !tracker_domains_equivalent(&status.tracker_domain,d)) {
                            status.satisfied = false;
                            status.reason = "Private seed requires matching tracker confirmation. Client goals alone cannot clear it.".into();
                        }
                    }
                }
                if duplicate.contains(&hash) {
                    for status in &mut statuses {
                        status.satisfied = false;
                        status.reason = "Ambiguous transfer identity".into();
                    }
                }
                inventory.index(&detail, statuses, &roots);
            }
            inventory
        })
        .await
        .map_err(|_| MonarrError::Storage("Seeding preview interrupted".into()))
    }
}

// Storage goals are an extra veto. Do not replace Guardian's original HnR,
// tag, reader, writer and ownership checks or mandate a resolution on other
// trackers. A mixed-tracker torrent can hide a protected secondary tracker.
fn configured_hold(detail: &TransferDetailView, rules: &[SeedRule]) -> Option<&'static str> {
    let t = &detail.info;
    if t.backend == monarr_core::TransferBackendKind::Usenet
        || (t.progress < 1. && t.state != TransferState::Seeding)
    {
        return None;
    }
    let hosts = swarms(t, &detail.trackers);
    hosts.iter().find_map(|(host, swarm)| {
        if host.is_empty() {
            return Some("Unknown tracker");
        }
        let rule = matching_rule(host, rules);
        swarm.hold(t, hosts.len() > 1, rule, minimum_others(rule))
    })
}

/// Use one bulk snapshot for the whole preview. Never reuse it on apply.
#[derive(Default)]
pub(super) struct SeedHolds(HashMap<String, &'static str>);

impl SeedHolds {
    pub(super) async fn load<'a>(
        db: &Database,
        clients: &TransferRouter,
        rows: impl Iterator<Item = &'a TransferInfo>,
    ) -> Result<Self> {
        use monarr_core::{TransferBackend, TransferBackendKind};
        let policy = super::StoragePolicy::load(db).await?;
        let mut holds = Self::default();
        let rows: Vec<_> = rows
            .filter(|t| {
                t.backend != TransferBackendKind::Usenet
                    && (t.progress >= 1. || t.state == TransferState::Seeding)
            })
            .collect();
        // Native clients expose every tracker's counters in one call. Do not
        // hydrate files again or fall back to per-hash requests for missing rows.
        let mut native = HashMap::new();
        for qb in clients.qbit_backends().await {
            if !rows.iter().any(|t| t.instance_id == qb.instance_id()) {
                continue;
            }
            let mut listing = HashMap::new();
            for detail in qb.seed_listing(false).await? {
                listing.insert(detail.info.info_hash.to_ascii_lowercase(), detail);
            }
            native.insert(qb.instance_id().to_owned(), listing);
        }
        for tr in clients.transmission_backends().await {
            if !rows.iter().any(|t| t.instance_id == tr.instance_id()) {
                continue;
            }
            let mut listing = HashMap::new();
            for detail in tr.seed_listing(false).await? {
                listing.insert(detail.info.info_hash.to_ascii_lowercase(), detail);
            }
            native.insert(tr.instance_id().to_owned(), listing);
        }
        for t in rows {
            let hash = t.info_hash.to_ascii_lowercase();
            let detail = if let Some(listing) = native.get_mut(&t.instance_id) {
                listing.remove(&hash)
            } else if let Some(owner) =
                clients
                    .backend_for_instance(&t.instance_id)
                    .await
                    .filter(|b| {
                        matches!(
                            b.kind(),
                            TransferBackendKind::Qbittorrent | TransferBackendKind::Transmission
                        )
                    })
            {
                // Independently registered adapters may only support single inspection.
                owner.inspect_transfer(&hash).await.ok()
            } else {
                None
            };
            let reason = match detail {
                Some(d)
                    if super::tagging::same_observation(t, &d.info).is_ok()
                        && t.state == d.info.state
                        && t.progress == d.info.progress =>
                {
                    configured_hold(&d, &policy.rules)
                }
                _ => Some("Tracker confirmation unavailable"),
            };
            if let Some(reason) = reason {
                holds.0.insert(hash, reason);
            }
        }
        Ok(holds)
    }

    pub(super) fn reason(&self, hash: &str) -> Option<&'static str> {
        self.0.get(&hash.to_ascii_lowercase()).copied()
    }
}

/// Called inside the router's last authority check, including for an existing
/// automatic prune, share-limit cleanup or Cleanuperr detach.
pub(super) async fn recheck_detach(
    db: &Database,
    clients: &TransferRouter,
    current: &TransferInfo,
) -> Result<()> {
    if current.backend == monarr_core::TransferBackendKind::Usenet
        || (current.progress < 1. && current.state != TransferState::Seeding)
    {
        return Ok(());
    }
    let policy = super::StoragePolicy::load(db).await?;
    let changed = || MonarrError::Policy("Seed evidence or retention settings changed".into());
    let owner = clients
        .backend_for_instance(&current.instance_id)
        .await
        .ok_or_else(changed)?;
    if !owner
        .instance_id()
        .eq_ignore_ascii_case(&current.instance_id)
        || owner.kind() != current.backend
    {
        return Err(changed());
    }
    let live = owner.inspect_transfer(&current.info_hash).await?;
    super::tagging::same_observation(current, &live.info)?;
    if current.tracker_domain != live.info.tracker_domain
        || current.progress != live.info.progress
        || current.state != live.info.state
        || current.ratio > live.info.ratio
        || current.seed_time_secs > live.info.seed_time_secs
        || super::StoragePolicy::load(db).await? != policy
    {
        return Err(changed());
    }
    if let Some(reason) = configured_hold(&live, &policy.rules) {
        return Err(MonarrError::Policy(reason.into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
