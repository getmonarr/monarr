//! Narrow read-only BTN API clearance check for a complete, independently verified
//! BTN archive season pack (never used for generic non-BTN trackers, which rely on
//! live client tracker confirmation and the `>= 5` other-seeders floor).
//! No client or transfer is created. The caller still owns custody,
//! tags, playback, all-client absence and the final file rechecks.
use super::super::*;
use super::{policy_error, require, Archive};
use monarr_indexers::btn_rpc::BtnJsonRpcClient;
use std::time::Instant;

use crate::{tracker_domains_equivalent, BtnTorrentKind, GuardianRuleSet};
use monarr_core::{config::GuardianConfig, other_seeders, IndexerSearchIntent, MIN_OTHER_SEEDERS};
use monarr_db::{rusqlite::params, Database};
use monarr_indexers::btn_rpc::{validate_sha1_infohash, BtnGetTorrentsResult, BtnSearchFilter};
use std::time::Duration;

pub(super) struct Clearance {
    pub others: u32,
    pub until: Instant,
    tid: u64,
    transfer: TransferInfo,
    client: Arc<BtnJsonRpcClient>,
}
impl Clearance {
    pub fn fresh(&self) -> bool {
        Instant::now() < self.until
    }
}
const BTN: &str = "broadcasthe.net";

// Never persist provider error bodies, credentials or URLs in the review.
fn provider_error(e: MonarrError, fallback: &str) -> MonarrError {
    policy_error(match e {
        MonarrError::Policy(ref s) if s == "BTN response freshness is unverified" => {
            "response freshness"
        }
        MonarrError::Indexer { ref message, .. } if message.starts_with("rate limited") => {
            "rate window changed"
        }
        _ => fallback,
    })
}

fn same_release(a: &str, b: &str) -> bool {
    let normalize = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let key = normalize(a);
    !key.is_empty() && key == normalize(b)
}

// The tracker counts the original pack. Ignore replacement counts and never
// infer an omitted response hash from a single result or from its map key.
fn confirmed_swarm(
    t: &TransferInfo,
    response: &BtnGetTorrentsResult,
    minimum: u32,
) -> Option<(u64, u32)> {
    if response.results != 1 || response.torrents.len() != 1 {
        return None;
    }
    let (key, row) = response.torrents.iter().next()?;
    let id = row.torrent_id.filter(|&n| n > 0)?;
    let others = other_seeders(row.seeders?);
    if validate_sha1_infohash(row.info_hash.as_deref()?)? != t.info_hash
        || row.size != t.total_bytes
        || !same_release(&row.release_name, &t.name)
        || (!row.category.is_empty() && !row.category.eq_ignore_ascii_case("season"))
        || validate_sha1_infohash(key).is_some_and(|hash| hash != t.info_hash)
        || (key.len() < 40 && key.parse::<u64>().is_ok_and(|n| n != id))
        || others < minimum.max(MIN_OTHER_SEEDERS)
    {
        return None;
    }
    Some((id, others))
}

// Historical snatches can veto a retirement but cannot establish that an
// obligation is met. The tracker may have aged the pack out of its ledger.
async fn ledger_clear(db: &Database, t: &TransferInfo, tid: Option<u64>) -> Result<bool> {
    let t = t.clone();
    db.with_conn_background(move |conn| {
        let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
        let mut stmt = conn
            .prepare_cached(
                "SELECT tracker_domain,info_hash,torrent_id,size_bytes,release_kind,
                    release_title,origin,hnr_active,satisfied
             FROM tracker_snatches
             WHERE lower(trim(info_hash))=?1 OR trim(torrent_id)=?2
                OR lower(trim(info_hash))='btn-tid-'||?2",
            )
            .map_err(err)?;
        let mut rows = stmt
            .query(params![t.info_hash, tid.map(|id| id.to_string())])
            .map_err(err)?;
        let mut matched = false;
        while let Some(row) = rows.next().map_err(err)? {
            let domain: String = row.get(0).map_err(err)?;
            let hash: String = row.get(1).map_err(err)?;
            let btn = monarr_core::is_immutable_btn_tracker_domain(&domain);
            let same_hash = hash.trim().eq_ignore_ascii_case(&t.info_hash);
            // Torrent IDs are local to a tracker. A hash match on another
            // tracker contradicts the single-route provenance, so must hold.
            if !btn && !same_hash {
                continue;
            }
            let id: Option<String> = row.get(2).map_err(err)?;
            let size: u64 = row.get(3).map_err(err)?;
            let kind: String = row.get(4).map_err(err)?;
            let title: String = row.get(5).map_err(err)?;
            let origin: String = row.get(6).map_err(err)?;
            if matched
                || !btn
                || !same_hash
                || tid.is_some_and(|n| id.as_deref().and_then(|v| v.trim().parse().ok()) != Some(n))
                || size != t.total_bytes
                || !kind.eq_ignore_ascii_case("season")
                || !same_release(&title, &t.name)
                || origin.ends_with("_unverified")
                || row.get::<_, i64>(7).map_err(err)? != 0
                || row.get::<_, i64>(8).map_err(err)? != 1
            {
                return Ok(false);
            }
            matched = true;
        }
        Ok(true)
    })
    .await
}

// The caller established completion from all pieces. Archived counters are
// used for policy math only. This must never look like a live seeding client.
fn required_others(
    t: &TransferInfo,
    policy: &StoragePolicy,
    cfg: &GuardianConfig,
    rules: &GuardianRuleSet,
) -> Option<u32> {
    let tracker = share_limits::resolve_tracker_policy(t, cfg, rules);
    let hours = t.seed_time_secs as f64 / 3600.;
    if !policy.enabled
        || !policy.cleanup_replaced
        || !policy.permanent_delete
        || !cfg.enforce_hnr
        || !cfg.exhaustive_client_audit
        || !tracker.enforce_hnr
        || tracker.rule_name.is_none()
        || tracker.delete_policy != DeletePolicy::SafeHardlink
        || (tracker.protect_bonus_points
            && (!policy.ignore_tracker_bonus() || tracker.waiting_for_max_limit(t, Utc::now())))
        || (hours < BtnTorrentKind::SeasonPack.required_seed_hours()
            && t.uploaded_bytes < t.downloaded_bytes)
        || !crate::is_hnr_satisfied_with_rules(t, cfg, rules, Utc::now())
        || cfg
            .tracker_rules
            .iter()
            .any(|r| !r.categories.is_empty() && tracker_domains_equivalent(BTN, &r.tracker_domain))
    {
        return None;
    }
    let mut floor = policy.minimum_other_seeders.max(MIN_OTHER_SEEDERS);
    for r in policy
        .rules
        .iter()
        .filter(|r| tracker_domains_equivalent(BTN, &r.tracker_domain))
    {
        if !r.met(hours, t.ratio) {
            return None;
        }
        floor = floor.max(r.protect_below.unwrap_or_default());
    }
    Some(floor)
}

impl GuardianEngine {
    pub(super) async fn validate_clearance(
        &self,
        policy: &StoragePolicy,
        a: &Archive,
        c: &Clearance,
    ) -> Result<()> {
        require(
            c.transfer.info_hash == a.meta.info_hash_v1_hex
                && c.fresh()
                && self
                    .archive_seed_floor(policy, &c.transfer)
                    .await?
                    .is_some_and(|m| m <= c.others)
                && ledger_clear(&self.db, &c.transfer, Some(c.tid)).await?
                && self
                    .btn_rpc
                    .read()
                    .await
                    .as_ref()
                    .is_some_and(|live| Arc::ptr_eq(live, &c.client)),
            "tracker changed",
        )
    }
    pub(super) async fn refresh_clearance(
        &self,
        policy: &StoragePolicy,
        a: &Archive,
        c: &mut Clearance,
    ) -> Result<()> {
        if c.until.saturating_duration_since(Instant::now()) < Duration::from_secs(14) {
            *c = self.clearance(policy, a).await?;
        }
        self.validate_clearance(policy, a, c).await
    }
    pub(super) async fn clearance(&self, policy: &StoragePolicy, a: &Archive) -> Result<Clearance> {
        let hash = &a.meta.info_hash_v1_hex;
        let pack = &a.meta.name;
        let (total, seed_secs, uploaded, downloaded) =
            (a.meta.total_size, a.seed_secs, a.uploaded, a.downloaded);
        let Some(hash) = validate_sha1_infohash(hash) else {
            return Err(policy_error("invalid hash"));
        };
        if total == 0 || downloaded < total || pack.trim().is_empty() {
            return Err(policy_error("pack totals"));
        }
        let t = TransferInfo {
            info_hash: hash,
            name: pack.clone(),
            is_private: true,
            tracker_domain: Some("landof.tv".into()),
            total_bytes: total,
            downloaded_bytes: downloaded,
            uploaded_bytes: uploaded,
            progress: 1.,
            seed_time_secs: seed_secs,
            ratio: uploaded as f64 / downloaded as f64,
            ..Default::default()
        };
        let Some(client) = self.btn_rpc.read().await.clone() else {
            return Err(policy_error("tracker client"));
        };
        let Some(reader) = client.for_archive_review() else {
            return Err(policy_error("provider configuration"));
        };
        let Some(minimum) = self.archive_seed_floor(policy, &t).await? else {
            return Err(policy_error("seeding rule"));
        };
        if !ledger_clear(&self.db, &t, None).await? {
            return Err(policy_error("conflicting history"));
        }

        // Keep quota, cancellation and provider isolation. One account check
        // and one exact query, no snatchlist scan, retries or metadata download.
        reader
            .wait_archive_capacity(true)
            .await
            .map_err(|_| policy_error("tracker busy"))?;
        let review = async {
            let until = Instant::now() + Duration::from_secs(50);
            let intent = IndexerSearchIntent::BacklogHunt;
            let account = reader
                .user_info_with_intent(intent)
                .await
                .map_err(|e| provider_error(e, "account unavailable"))?;
            if account.hn_r != Some(0) {
                return Err(policy_error("account obligation"));
            }
            let filter = BtnSearchFilter {
                hash: Some(json!([t.info_hash])),
                ..Default::default()
            };
            reader
                .wait_archive_capacity(false)
                .await
                .map_err(|_| policy_error("swarm check busy"))?;
            let result = reader
                .get_torrents(&filter, 2, 0, intent)
                .await
                .map_err(|e| provider_error(e, "swarm unavailable"))?;
            let Some((tid, others)) = confirmed_swarm(&t, &result, minimum) else {
                return Err(policy_error("original swarm"));
            };
            if !ledger_clear(&self.db, &t, Some(tid)).await?
                || self.archive_seed_floor(policy, &t).await? != Some(minimum)
                || self
                    .btn_rpc
                    .read()
                    .await
                    .as_ref()
                    .is_none_or(|live| !Arc::ptr_eq(live, &client))
            {
                return Err(policy_error("ledger or settings changed"));
            }
            require(Instant::now() < until, "expired evidence")?;
            Ok(Clearance {
                others,
                until,
                tid,
                transfer: t,
                client,
            })
        };
        tokio::time::timeout(Duration::from_secs(60), review)
            .await
            .map_err(|_| policy_error("tracker timeout"))?
    }

    async fn archive_seed_floor(
        &self,
        policy: &StoragePolicy,
        t: &TransferInfo,
    ) -> Result<Option<u32>> {
        if !self.storage_recycling_allowed(policy)
            || StoragePolicy::load(&self.db).await? != *policy
        {
            return Ok(None);
        }
        let rules = self.store().load_rule_set().await?;
        Ok(required_others(t, policy, &self.config(), &rules))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seeding::SeedMode;

    fn pack() -> TransferInfo {
        TransferInfo {
            name: "Example Show S01 1080p-GRP".into(),
            info_hash: "a".repeat(40),
            tracker_domain: Some("landof.tv".into()),
            total_bytes: 4_659_722_863,
            downloaded_bytes: 4_661_168_895,
            seed_time_secs: 285 * 24 * 3600,
            is_private: true,
            progress: 1.,
            ..Default::default()
        }
    }

    #[test]
    fn archive_tracker_requires_explicit_original_hash_size_id_release_and_count() {
        let t = pack();
        let response: BtnGetTorrentsResult = serde_json::from_value(json!({
            "results":"1","torrents": { t.info_hash.clone(): {
                "TorrentID":"27", "Size":"4659722863", "Seeders":"6",
                "ReleaseName":"Example.Show.S01.1080p-GRP","InfoHash":t.info_hash.to_uppercase()
            }}
        }))
        .unwrap();
        assert_eq!(confirmed_swarm(&t, &response, 5), Some((27, 5)));
        assert!(confirmed_swarm(&t, &response, 6).is_none());
        // The map key alone must never suffice.
        for bad in [None, Some("b".repeat(40))] {
            let mut changed = response.clone();
            changed.torrents.get_mut(&t.info_hash).unwrap().info_hash = bad;
            assert!(confirmed_swarm(&t, &changed, 5).is_none());
        }
        let mut changed = response.clone();
        changed.torrents.get_mut(&t.info_hash).unwrap().size += 1;
        assert!(confirmed_swarm(&t, &changed, 5).is_none());
        let mut changed = response.clone();
        changed.torrents.get_mut(&t.info_hash).unwrap().torrent_id = None;
        assert!(confirmed_swarm(&t, &changed, 5).is_none());
        let mut changed = response.clone();
        changed.torrents.get_mut(&t.info_hash).unwrap().release_name =
            "Example.Show.S02.1080p-GRP".into();
        assert!(confirmed_swarm(&t, &changed, 5).is_none());
        for count in [None, Some(5)] {
            let mut changed = response.clone();
            changed.torrents.get_mut(&t.info_hash).unwrap().seeders = count;
            assert!(confirmed_swarm(&t, &changed, 1).is_none());
        }
    }

    #[test]
    fn archive_tracker_respects_pack_duties_bonus_and_stricter_rules() {
        let mut t = pack();
        let cfg = GuardianConfig {
            exhaustive_client_audit: true,
            dry_run: false,
            ..Default::default()
        };
        let mut rules = GuardianRuleSet {
            tracker_rules: crate::builtin_tracker_presets(),
            ..Default::default()
        };
        let mut policy = StoragePolicy {
            enabled: true,
            cleanup_replaced: true,
            permanent_delete: true,
            minimum_other_seeders: 6,
            rules: vec![SeedRule {
                tracker_domain: "landof.tv".into(),
                min_seed_hours: 24.,
                min_ratio: 0.,
                mode: SeedMode::Time,
                bonus_multiplier: None,
                protect_below: Some(8),
            }],
            ..Default::default()
        };
        assert_eq!(required_others(&t, &policy, &cfg, &rules), Some(8));
        t.seed_time_secs = 119 * 3600;
        assert!(required_others(&t, &policy, &cfg, &rules).is_none());
        t.seed_time_secs = 120 * 3600;
        let pos = rules
            .tracker_rules
            .iter()
            .position(|r| r.tracker_domain == BTN)
            .unwrap();
        rules.tracker_rules[pos].protect_bonus_points = true;
        assert!(required_others(&t, &policy, &cfg, &rules).is_none());
        policy.ignore_bonus_points = true;
        assert_eq!(required_others(&t, &policy, &cfg, &rules), Some(8));
        rules.tracker_rules[pos].max_seed_days = Some(90.);
        assert!(required_others(&t, &policy, &cfg, &rules).is_none());
        rules.tracker_rules[pos].enforce_hnr = false;
        assert!(required_others(&pack(), &policy, &cfg, &rules).is_none());
    }

    #[tokio::test]
    async fn archive_tracker_holds_conflicting_hash_id_or_unsatisfied_ledger() -> Result<()> {
        let db = Database::open_in_memory()?;
        let t = pack();
        assert!(ledger_clear(&db, &t, Some(27)).await?);
        db.with_conn(|conn| {
            let t = pack();
            conn.execute(
                "INSERT INTO tracker_snatches(tracker_domain,info_hash,torrent_id,
                size_bytes,release_title,release_kind,origin,snatched_at,hnr_active,satisfied)
                VALUES ('landof.tv',?1,'27',?2,?3,'season','btn_snatchlist','1',0,1)",
                params![t.info_hash, t.total_bytes, t.name],
            )
            .unwrap();
            Ok(())
        })
        .await?;
        assert!(ledger_clear(&db, &t, Some(27)).await?);
        assert!(!ledger_clear(&db, &t, Some(28)).await?);
        let mut different = t.clone();
        different.info_hash = "b".repeat(40);
        assert!(!ledger_clear(&db, &different, Some(27)).await?);
        db.with_conn(|conn| {
            conn.execute("UPDATE tracker_snatches SET hnr_active=1", [])
                .unwrap();
            Ok(())
        })
        .await?;
        assert!(!ledger_clear(&db, &t, None).await?);
        Ok(())
    }
}
