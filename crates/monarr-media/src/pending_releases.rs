//! RSS can forget a release before its minimum-age delay elapses. Store
//! only delayed candidates, under the existing vault key, and route them back
//! through the same evaluator on each cycle. A stored row is never an approval.
use super::*;
use monarr_scoring::{DelayProfile, DownloadDecision, DownloadRejectionReason};

const MAX_PENDING: usize = 512;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const REFERENCE_LIFETIME_HOURS: i64 = 24;

#[derive(Clone, Serialize, Deserialize)]
struct Held {
    item: String,
    nodes: Vec<String>,
    source: Value,
    candidate: ReleaseCandidate,
    due: DateTime<Utc>,
    expires: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policy_revision: Option<String>,
}

fn normalized_hash(candidate: &ReleaseCandidate) -> Option<&str> {
    candidate
        .info_hash
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
}

fn same(a: &ReleaseCandidate, b: &ReleaseCandidate) -> bool {
    if a.indexer_id != b.indexer_id || a.protocol != b.protocol {
        return false;
    }
    if let (Some(ha), Some(hb)) = (normalized_hash(a), normalized_hash(b)) {
        if !ha.eq_ignore_ascii_case(hb) {
            return false;
        }
    }
    let a_id = a.id.trim();
    let b_id = b.id.trim();
    if !a_id.is_empty() || !b_id.is_empty() {
        return a_id == b_id && a.title == b.title;
    }
    if normalized_hash(a).is_some() && normalized_hash(b).is_some() {
        return true;
    }
    let a_url = a.download_url.trim();
    let b_url = b.download_url.trim();
    !a_url.is_empty() && a_url == b_url && a.title == b.title
}

pub(super) struct Pending {
    key: String,
    before: Vec<Held>,
    next: Vec<Held>,
    sources: HashMap<String, Value>,
    now: DateTime<Utc>,
    expected_stored: Option<Value>,
    needs_vault: bool,
    orig_len: usize,
}

impl MediaManager {
    pub(super) async fn rss_sources(&self) -> Result<HashMap<String, Value>> {
        match self.pending_vault.get() {
            Some(vault) => self.indexers.rss_source_scopes(vault).await,
            None => Ok(HashMap::new()),
        }
    }

    pub(super) async fn pending_releases(
        &self,
        kind: MediaKind,
        original: HashMap<String, Value>,
        queried: &[String],
        errors: &BTreeMap<String, String>,
    ) -> Result<Pending> {
        let key = format!("rss.pending.v1.{}", kind.as_str());
        let now = Utc::now();
        let current = self.rss_sources().await?;
        if original != current {
            return Err(MonarrError::Policy(
                "RSS source changed during search, retry required".into(),
            ));
        }
        let sources = queried
            .iter()
            .filter(|id| !errors.contains_key(*id))
            .filter_map(|id| current.get(id).map(|scope| (id.clone(), scope.clone())))
            .collect();
        let stored = self.db.get_kv(&key).await?;
        let mut pending = Pending {
            key,
            before: Vec::new(),
            next: Vec::new(),
            sources,
            now,
            expected_stored: stored.clone(),
            needs_vault: false,
            orig_len: 0,
        };
        if let Some(stored) = stored {
            let invalid =
                || MonarrError::Policy("pending RSS state unavailable, check the vault".into());
            let (bytes, nonce): (Vec<u8>, Vec<u8>) =
                serde_json::from_value(stored).map_err(|_| invalid())?;
            if bytes.len() > MAX_BYTES + 32 {
                return Err(invalid());
            }
            let raw =
                self.pending_vault
                    .get()
                    .ok_or_else(invalid)?
                    .open(&pending.key, &bytes, &nonce)?;
            let rows: Vec<Held> =
                serde_json::from_str(raw.expose_secret()).map_err(|_| invalid())?;
            if rows.len() > MAX_PENDING {
                return Err(invalid());
            }
            pending.orig_len = rows.len();
            for row in rows {
                if row.expires <= now {
                    continue;
                }
                let id = &row.candidate.indexer_id;
                if current.get(id) != Some(&row.source) {
                    continue;
                }
                if pending.sources.contains_key(id) {
                    pending.before.push(row);
                } else {
                    // Retain through a temporary outage only with the same credentials and route.
                    pending.next.push(row);
                }
            }
        }
        Ok(pending)
    }
}

impl Pending {
    pub(super) fn set_now(&mut self, now: DateTime<Utc>) {
        self.now = now;
    }

    pub(super) fn has_matured_for_target(
        &self,
        item: &str,
        nodes: &[String],
        at: DateTime<Utc>,
    ) -> bool {
        self.before
            .iter()
            .any(|row| row.item == item && row.nodes == nodes && row.expires > at && row.due <= at)
    }

    pub(super) fn matured_for_target(
        &self,
        item: &str,
        nodes: &[String],
        at: DateTime<Utc>,
    ) -> Vec<ReleaseCandidate> {
        self.before
            .iter()
            .filter(|row| {
                row.item == item && row.nodes == nodes && row.expires > at && row.due <= at
            })
            .map(|row| row.candidate.clone())
            .collect()
    }

    pub(super) fn all_active_for_target(
        &self,
        item: &str,
        nodes: &[String],
        at: DateTime<Utc>,
    ) -> Vec<ReleaseCandidate> {
        self.before
            .iter()
            .filter(|row| row.item == item && row.nodes == nodes && row.expires > at)
            .map(|row| row.candidate.clone())
            .collect()
    }

    /// Preserve still-valid held rows whose targets were skipped/deferred this pass
    /// (for example due to cooldown or per-cycle occurrence caps).
    pub(super) fn retain_unevaluated(
        &mut self,
        evaluated: &HashSet<(String, Vec<String>)>,
        at: DateTime<Utc>,
    ) {
        for row in self.before.clone() {
            if row.expires <= at || evaluated.contains(&(row.item.clone(), row.nodes.clone())) {
                continue;
            }
            if !self.next.iter().any(|existing| {
                existing.item == row.item
                    && existing.nodes == row.nodes
                    && same(&existing.candidate, &row.candidate)
            }) {
                self.next.push(row);
            }
        }
    }

    pub(super) async fn ensure_source(&self, manager: &MediaManager, id: &str) -> Result<()> {
        if let Some(scope) = self.sources.get(id) {
            if manager.rss_sources().await?.get(id) != Some(scope) {
                return Err(MonarrError::Policy(
                    "RSS source changed before dispatch".into(),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn merge(&self, item: &str, live: &mut Vec<ReleaseCandidate>) {
        for held in self.before.iter().filter(|p| p.item == item) {
            if !live.iter().any(|other| same(&held.candidate, other)) {
                live.push(held.candidate.clone());
            }
        }
    }

    fn upsert_next(&mut self, item: &str, held: Held) {
        if let Some(existing) = self
            .next
            .iter_mut()
            .find(|p| p.item == item && same(&held.candidate, &p.candidate))
        {
            *existing = held;
        } else {
            self.next.push(held);
        }
    }

    pub(super) fn consider(
        &mut self,
        item: &str,
        nodes: &[String],
        candidate: &ReleaseCandidate,
        decision: &DownloadDecision,
        profile: &DelayProfile,
    ) -> bool {
        let old = self
            .before
            .iter()
            .find(|p| p.item == item && same(candidate, &p.candidate));
        if old.is_some_and(|row| row.nodes != nodes) {
            return false;
        }
        if decision.temporarily_rejected
            && decision
                .rejections
                .iter()
                .any(|r| r.reason == DownloadRejectionReason::MinimumAgeDelay)
        {
            if !self.sources.contains_key(&candidate.indexer_id)
                && candidate.published_at.is_some()
                && self.sources.is_empty()
            {
                // save() still rejects a delayed live result without a configured vault.
                self.needs_vault = true;
            }
            if let (Some(source), Some(published)) = (
                self.sources.get(&candidate.indexer_id),
                candidate.published_at,
            ) {
                let due = published.checked_add_signed(chrono::Duration::minutes(i64::from(
                    profile.delay_minutes(&candidate.protocol),
                )));
                if let Some(due) = due {
                    let held = Held {
                        item: item.to_owned(),
                        nodes: nodes.to_vec(),
                        source: source.clone(),
                        candidate: candidate.clone(),
                        due,
                        expires: old.map_or(
                            self.now + chrono::Duration::hours(REFERENCE_LIFETIME_HOURS),
                            |r| r.expires,
                        ),
                        policy_revision: decision.policy_revision.clone(),
                    };
                    self.upsert_next(item, held);
                }
            }
        } else if let Some(row) =
            old.filter(|_| decision.approved && !decision.temporarily_rejected)
        {
            // Keep an already-held eligible candidate until fulfilled() confirms a grab.
            let mut held = row.clone();
            held.policy_revision = decision.policy_revision.clone();
            self.upsert_next(item, held);
        }
        true
    }

    pub(super) fn fulfilled(&mut self, item: &str, nodes: &[String]) {
        self.next.retain(|p| {
            p.item != item || (!nodes.is_empty() && !p.nodes.iter().any(|id| nodes.contains(id)))
        });
    }

    pub(super) async fn save(mut self, manager: &MediaManager, dry_run: bool) -> Result<()> {
        use monarr_db::rusqlite::{params, OptionalExtension, TransactionBehavior};

        if !dry_run && self.needs_vault && manager.pending_vault.get().is_none() {
            return Err(MonarrError::Policy(
                "RSS delay requires the persistent vault".into(),
            ));
        }
        if dry_run || (self.expected_stored.is_none() && self.next.is_empty()) {
            return Ok(());
        }
        self.next.sort_by_key(|row| row.due);
        if self.next.len() > MAX_PENDING && self.next.len() >= self.orig_len {
            return Err(MonarrError::Policy("pending RSS capacity exceeded".into()));
        }
        let raw = serde_json::to_string(&self.next)
            .map_err(|_| MonarrError::Parse("invalid pending RSS state".into()))?;
        if raw.len() > MAX_BYTES && self.next.len() >= self.orig_len {
            return Err(MonarrError::Policy(
                "pending RSS payload limit exceeded".into(),
            ));
        }
        let vault = manager
            .pending_vault
            .get()
            .ok_or_else(|| MonarrError::Policy("RSS delay requires the persistent vault".into()))?;
        let encrypted = vault.seal(&self.key, &raw)?;
        let encoded = serde_json::to_string(&serde_json::json!(encrypted))
            .map_err(|_| MonarrError::Parse("invalid pending RSS state".into()))?;
        let key = self.key;
        let expected_stored = self.expected_stored;

        manager
            .db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let current_raw: Option<String> = tx
                    .query_row(
                        "SELECT value_json FROM kv_settings WHERE key = ?1",
                        params![&key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let current = current_raw
                    .map(|raw_json| serde_json::from_str::<Value>(&raw_json).map_err(|_| ()));
                let expected = expected_stored.map(Ok);
                if current != expected {
                    return Err(MonarrError::Policy(
                        "pending RSS state changed concurrently, retry required".into(),
                    ));
                }
                let updated_at = Utc::now().to_rfc3339();
                tx.execute(
                    "INSERT INTO kv_settings (key, value_json, updated_at)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                       value_json = excluded.value_json,
                       updated_at = excluded.updated_at",
                    params![&key, &encoded, &updated_at],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::config::{ExternalClientsConfig, IndexerConfig, IndexerKind};
    use monarr_core::SecretVault;
    use monarr_scoring::{DownloadRejection, QualityModel};

    fn test_candidate(
        indexer_id: &str,
        id: &str,
        title: &str,
        info_hash: Option<&str>,
        download_url: &str,
        published_at: DateTime<Utc>,
    ) -> ReleaseCandidate {
        ReleaseCandidate {
            id: id.into(),
            indexer_id: indexer_id.into(),
            indexer_name: indexer_id.into(),
            title: title.into(),
            download_url: download_url.into(),
            info_hash: info_hash.map(str::to_owned),
            size_bytes: 1_000_000,
            seeders: Some(10),
            leechers: Some(1),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: Some(published_at),
            categories: vec![2000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        }
    }

    fn delayed_decision(title: &str) -> DownloadDecision {
        delayed_decision_with_revision(title, None)
    }

    fn delayed_decision_with_revision(
        title: &str,
        policy_revision: Option<&str>,
    ) -> DownloadDecision {
        DownloadDecision {
            release_title: title.into(),
            approved: false,
            temporarily_rejected: true,
            quality: QualityModel::default(),
            custom_format_score: 0,
            matched_custom_formats: Vec::new(),
            indexer_flags: 0,
            rejections: vec![DownloadRejection::temporary(
                DownloadRejectionReason::MinimumAgeDelay,
                "minimum age delay",
            )],
            policy_revision: policy_revision.map(str::to_owned),
        }
    }

    fn test_manager_with_db(
        db: Database,
        indexers: Vec<IndexerConfig>,
        vault: Option<SecretVault>,
    ) -> MediaManager {
        let events = EventBus::default();
        let hub = IndexerHub::from_configs(&indexers, db.clone(), events.clone()).unwrap();
        let storage = StorageEngine::new(db.clone());
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let mgr = MediaManager::new(
            MediaConfig::default(),
            ImportMode::Hardlink,
            db,
            storage,
            hub,
            router,
            events,
        );
        if let Some(v) = vault {
            mgr.set_pending_release_vault(v);
        }
        mgr
    }

    fn test_manager(indexers: Vec<IndexerConfig>, vault: Option<SecretVault>) -> MediaManager {
        test_manager_with_db(Database::open_in_memory().unwrap(), indexers, vault)
    }

    #[test]
    fn stale_or_ambiguous_identities_do_not_collide_or_shadow_held_candidates() {
        let now = Utc::now();
        let empty_a = test_candidate("idx-a", "", "Film.A.1080p", None, "", now);
        let empty_b = test_candidate("idx-a", "", "Film.B.1080p", None, "", now);
        assert!(
            !same(&empty_a, &empty_b),
            "empty id/hash/url must not collide"
        );

        let empty_hash_a = test_candidate("idx-a", "", "Film.A.1080p", Some(""), "", now);
        let empty_hash_b = test_candidate("idx-a", "", "Film.B.1080p", Some("  "), "", now);
        assert!(
            !same(&empty_hash_a, &empty_hash_b),
            "blank info_hash must not collide"
        );

        let reused_id_a = test_candidate(
            "idx-a",
            "feed-slot-1",
            "Show.S01E01.1080p",
            Some("aaaa1111"),
            "https://idx-a.test/dl/1",
            now,
        );
        let reused_id_b = test_candidate(
            "idx-a",
            "feed-slot-1",
            "Show.S01E02.1080p",
            Some("bbbb2222"),
            "https://idx-a.test/dl/1",
            now,
        );
        assert!(
            !same(&reused_id_a, &reused_id_b),
            "reused id with different title/hash must not collide"
        );

        let same_hash_case_a = test_candidate(
            "idx-a",
            "",
            "Film.A.1080p",
            Some("deadbeef"),
            "https://idx-a.test/dl/1",
            now,
        );
        let same_hash_case_b = test_candidate(
            "idx-a",
            "",
            "Film.A.1080p",
            Some("DEADBEEF"),
            "https://idx-a.test/dl/2",
            now,
        );
        assert!(
            same(&same_hash_case_a, &same_hash_case_b),
            "case-only info_hash difference should still match"
        );

        let mut pending = Pending {
            key: "rss.pending.v1.tv".into(),
            before: vec![Held {
                item: "show-1".into(),
                nodes: vec!["ep-1".into()],
                source: serde_json::json!({"scope": "a"}),
                candidate: reused_id_a.clone(),
                due: now,
                expires: now + chrono::Duration::hours(12),
                policy_revision: None,
            }],
            next: Vec::new(),
            sources: HashMap::from([("idx-a".into(), serde_json::json!({"scope": "a"}))]),
            now,
            expected_stored: None,
            needs_vault: false,
            orig_len: 1,
        };
        let mut live = vec![reused_id_b.clone()];
        pending.merge("show-1", &mut live);
        assert_eq!(
            live.len(),
            2,
            "held candidate must not be shadowed by stale/reused id"
        );
        assert!(pending.consider(
            "show-1",
            &["ep-2".into()],
            &reused_id_b,
            &delayed_decision(&reused_id_b.title),
            &DelayProfile::default(),
        ));
    }

    #[tokio::test]
    async fn delayed_candidate_survives_failed_source_query_and_policy_change() {
        let vault = SecretVault::from_raw_key([7u8; 32]);
        let indexers = vec![
            IndexerConfig {
                id: "idx-a".into(),
                name: "Indexer A".into(),
                kind: IndexerKind::Torznab,
                url: "https://a.example/torznab".into(),
                enabled: true,
                ..Default::default()
            },
            IndexerConfig {
                id: "idx-b".into(),
                name: "Indexer B".into(),
                kind: IndexerKind::Torznab,
                url: "https://b.example/torznab".into(),
                enabled: true,
                ..Default::default()
            },
        ];
        let mgr = test_manager(indexers.clone(), Some(vault));
        let published = Utc::now() - chrono::Duration::minutes(5);
        let cand = test_candidate(
            "idx-a",
            "rel-1",
            "Delayed.Film.2025.1080p.WEB-DL",
            Some("cafebabe1234"),
            "https://a.example/dl/1",
            published,
        );

        // Cycle 1: hold delayed candidate under 30m torrent delay.
        let orig1 = mgr.rss_sources().await.unwrap();
        let mut p1 = mgr
            .pending_releases(
                MediaKind::Movie,
                orig1,
                &["idx-a".into(), "idx-b".into()],
                &BTreeMap::new(),
            )
            .await
            .unwrap();
        let profile_30 = DelayProfile {
            torrent_delay_mins: 30,
            ..Default::default()
        };
        assert!(p1.consider(
            "movie-1",
            &[],
            &cand,
            &delayed_decision_with_revision(&cand.title, Some("rev-1")),
            &profile_30,
        ));
        p1.save(&mgr, false).await.unwrap();

        let stored = mgr
            .db
            .get_kv("rss.pending.v1.movie")
            .await
            .unwrap()
            .unwrap();
        assert!(
            !stored.to_string().contains(&cand.title),
            "pending queue must remain encrypted at rest"
        );

        // Cycle 2: idx-a query fails; held candidate must be retained in next without merging.
        let orig2 = mgr.rss_sources().await.unwrap();
        let errors = BTreeMap::from([("idx-a".into(), "timeout".into())]);
        let p2 = mgr
            .pending_releases(
                MediaKind::Movie,
                orig2,
                &["idx-a".into(), "idx-b".into()],
                &errors,
            )
            .await
            .unwrap();
        let mut live2 = Vec::new();
        p2.merge("movie-1", &mut live2);
        assert!(
            live2.is_empty(),
            "candidate from errored source must not be evaluated during outage"
        );
        assert_eq!(p2.next.len(), 1);
        assert_eq!(p2.next[0].policy_revision.as_deref(), Some("rev-1"));
        let first_expires = p2.next[0].expires;
        p2.save(&mgr, false).await.unwrap();

        // Cycle 3: reopen vault, idx-a recovers, and policy delay/revision change.
        let reopened_mgr = test_manager_with_db(
            mgr.db.clone(),
            indexers,
            Some(SecretVault::from_raw_key([7u8; 32])),
        );
        let orig3 = reopened_mgr.rss_sources().await.unwrap();
        let mut p3 = reopened_mgr
            .pending_releases(
                MediaKind::Movie,
                orig3,
                &["idx-a".into(), "idx-b".into()],
                &BTreeMap::new(),
            )
            .await
            .unwrap();
        assert!(
            p3.next.is_empty(),
            "stored held row must not carry stale authority before re-evaluation"
        );
        let mut live3 = Vec::new();
        p3.merge("movie-1", &mut live3);
        assert_eq!(
            live3.len(),
            1,
            "recovered source must surface held candidate"
        );

        let profile_90 = DelayProfile {
            torrent_delay_mins: 90,
            ..Default::default()
        };
        assert!(p3.consider(
            "movie-1",
            &[],
            &live3[0],
            &delayed_decision_with_revision(&cand.title, Some("rev-2")),
            &profile_90,
        ));
        // Calling consider twice for the same candidate must not duplicate entries in next.
        assert!(p3.consider(
            "movie-1",
            &[],
            &live3[0],
            &delayed_decision_with_revision(&cand.title, Some("rev-2")),
            &profile_90,
        ));
        assert_eq!(p3.next.len(), 1);
        assert_eq!(p3.next[0].expires, first_expires);
        assert_eq!(p3.next[0].due, published + chrono::Duration::minutes(90));
        assert_eq!(p3.next[0].policy_revision.as_deref(), Some("rev-2"));
        p3.save(&reopened_mgr, false).await.unwrap();

        // Cycle 4: verify persisted revision after reopen without stale authority.
        let orig4 = reopened_mgr.rss_sources().await.unwrap();
        let mut p4 = reopened_mgr
            .pending_releases(
                MediaKind::Movie,
                orig4,
                &["idx-a".into(), "idx-b".into()],
                &BTreeMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(p4.before.len(), 1);
        assert_eq!(p4.before[0].policy_revision.as_deref(), Some("rev-2"));
        assert_eq!(p4.before[0].expires, first_expires);
        assert!(
            p4.next.is_empty(),
            "reloaded held row must not carry stale authority"
        );
        assert!(p4.consider(
            "movie-1",
            &[],
            &cand,
            &delayed_decision_with_revision(&cand.title, Some("rev-2")),
            &profile_90,
        ));
        assert_eq!(p4.next.len(), 1);

        p4.fulfilled("movie-1", &[]);
        assert!(p4.next.is_empty());
        p4.save(&reopened_mgr, false).await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_pending_saves_preserve_newer_rows_and_reject_stale_writer() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("pending_cas.db")).unwrap();
        let vault = SecretVault::from_raw_key([31u8; 32]);
        let key = "rss.pending.v1.movie";
        let indexers = vec![IndexerConfig {
            id: "idx-a".into(),
            name: "Indexer A".into(),
            kind: IndexerKind::Torznab,
            url: "https://a.example/torznab".into(),
            enabled: true,
            ..Default::default()
        }];
        let mgr_a = test_manager_with_db(db.clone(), indexers.clone(), Some(vault.clone()));
        let mgr_b = test_manager_with_db(db.clone(), indexers, Some(vault.clone()));

        let published = Utc::now() - chrono::Duration::minutes(5);
        let cand_a = test_candidate(
            "idx-a",
            "rel-a",
            "Alpha.2025.1080p.WEB-DL",
            Some("aaaa1111aaaa1111"),
            "https://a.example/dl/a",
            published,
        );
        let cand_b = test_candidate(
            "idx-a",
            "rel-b",
            "Bravo.2025.1080p.WEB-DL",
            Some("bbbb2222bbbb2222"),
            "https://a.example/dl/b",
            published,
        );
        let cand_c = test_candidate(
            "idx-a",
            "rel-c",
            "Charlie.2025.1080p.WEB-DL",
            Some("cccc3333cccc3333"),
            "https://a.example/dl/c",
            published,
        );
        let cand_d = test_candidate(
            "idx-a",
            "rel-d",
            "Delta.2025.1080p.WEB-DL",
            Some("dddd4444dddd4444"),
            "https://a.example/dl/d",
            published,
        );
        let profile = DelayProfile {
            torrent_delay_mins: 30,
            ..Default::default()
        };

        // Interleave two independent readers when no pending row exists yet.
        let orig_a = mgr_a.rss_sources().await.unwrap();
        let orig_b = mgr_b.rss_sources().await.unwrap();
        let mut p_a = mgr_a
            .pending_releases(
                MediaKind::Movie,
                orig_a,
                &["idx-a".into()],
                &BTreeMap::new(),
            )
            .await
            .unwrap();
        let mut p_b = mgr_b
            .pending_releases(
                MediaKind::Movie,
                orig_b,
                &["idx-a".into()],
                &BTreeMap::new(),
            )
            .await
            .unwrap();

        assert!(p_a.consider(
            "movie-a",
            &[],
            &cand_a,
            &delayed_decision(&cand_a.title),
            &profile,
        ));
        assert!(p_b.consider(
            "movie-b",
            &[],
            &cand_b,
            &delayed_decision(&cand_b.title),
            &profile,
        ));

        p_a.save(&mgr_a, false).await.unwrap();
        let conflict_initial = p_b.save(&mgr_b, false).await.unwrap_err();
        assert!(
            matches!(conflict_initial, MonarrError::Policy(_))
                && conflict_initial
                    .to_string()
                    .contains("changed concurrently"),
            "unexpected initial conflict error: {conflict_initial}"
        );
        assert!(!conflict_initial.to_string().contains(&cand_a.title));
        assert!(!conflict_initial.to_string().contains(&cand_b.title));

        let stored_after_first = db.get_kv(key).await.unwrap().unwrap();
        assert!(!stored_after_first.to_string().contains(&cand_a.title));
        assert!(!stored_after_first.to_string().contains(&cand_b.title));
        let (bytes_1, nonce_1): (Vec<u8>, Vec<u8>) =
            serde_json::from_value(stored_after_first).unwrap();
        let raw_1 = vault.open(key, &bytes_1, &nonce_1).unwrap();
        let rows_1: Vec<Held> = serde_json::from_str(raw_1.expose_secret()).unwrap();
        assert_eq!(rows_1.len(), 1);
        assert_eq!(rows_1[0].candidate.id, "rel-a");

        // Interleave two independent readers against an existing encrypted row.
        let orig_a2 = mgr_a.rss_sources().await.unwrap();
        let orig_b2 = mgr_b.rss_sources().await.unwrap();
        let mut p_a2 = mgr_a
            .pending_releases(
                MediaKind::Movie,
                orig_a2,
                &["idx-a".into()],
                &BTreeMap::new(),
            )
            .await
            .unwrap();
        let mut p_b2 = mgr_b
            .pending_releases(
                MediaKind::Movie,
                orig_b2,
                &["idx-a".into()],
                &BTreeMap::new(),
            )
            .await
            .unwrap();

        assert!(p_a2.consider(
            "movie-a",
            &[],
            &cand_a,
            &delayed_decision(&cand_a.title),
            &profile,
        ));
        assert!(p_a2.consider(
            "movie-c",
            &[],
            &cand_c,
            &delayed_decision(&cand_c.title),
            &profile,
        ));
        assert!(p_b2.consider(
            "movie-d",
            &[],
            &cand_d,
            &delayed_decision(&cand_d.title),
            &profile,
        ));

        p_a2.save(&mgr_a, false).await.unwrap();
        let conflict_update = p_b2.save(&mgr_b, false).await.unwrap_err();
        assert!(
            matches!(conflict_update, MonarrError::Policy(_))
                && conflict_update.to_string().contains("changed concurrently"),
            "unexpected update conflict error: {conflict_update}"
        );
        assert!(!conflict_update.to_string().contains(&cand_c.title));
        assert!(!conflict_update.to_string().contains(&cand_d.title));

        let stored_after_second = db.get_kv(key).await.unwrap().unwrap();
        assert!(!stored_after_second.to_string().contains(&cand_a.title));
        assert!(!stored_after_second.to_string().contains(&cand_c.title));
        assert!(!stored_after_second.to_string().contains(&cand_d.title));
        let (bytes_2, nonce_2): (Vec<u8>, Vec<u8>) =
            serde_json::from_value(stored_after_second).unwrap();
        let raw_2 = vault.open(key, &bytes_2, &nonce_2).unwrap();
        let rows_2: Vec<Held> = serde_json::from_str(raw_2.expose_secret()).unwrap();
        let ids: Vec<&str> = rows_2.iter().map(|r| r.candidate.id.as_str()).collect();
        assert_eq!(ids, vec!["rel-a", "rel-c"]);
    }

    #[test]
    fn approved_held_candidate_survives_until_fulfilled_while_rejected_is_dropped() {
        let now = Utc::now();
        let approved_cand = test_candidate(
            "idx-a",
            "rel-ok",
            "Film.2025.IMAX.1080p.WEB-DL",
            Some("1111aaaa"),
            "https://a.example/dl/ok",
            now - chrono::Duration::hours(2),
        );
        let rejected_cand = test_candidate(
            "idx-a",
            "rel-bad",
            "Film.2025.Theatrical.1080p.WEB-DL",
            Some("2222bbbb"),
            "https://a.example/dl/bad",
            now - chrono::Duration::hours(2),
        );
        let source = serde_json::json!({"scope": "a"});
        let mut pending = Pending {
            key: "rss.pending.v1.movie".into(),
            before: vec![
                Held {
                    item: "movie-1".into(),
                    nodes: Vec::new(),
                    source: source.clone(),
                    candidate: approved_cand.clone(),
                    due: now - chrono::Duration::hours(1),
                    expires: now + chrono::Duration::hours(12),
                    policy_revision: Some("rev-1".into()),
                },
                Held {
                    item: "movie-1".into(),
                    nodes: Vec::new(),
                    source: source.clone(),
                    candidate: rejected_cand.clone(),
                    due: now - chrono::Duration::hours(1),
                    expires: now + chrono::Duration::hours(12),
                    policy_revision: Some("rev-1".into()),
                },
            ],
            next: Vec::new(),
            sources: HashMap::from([("idx-a".into(), source)]),
            now,
            expected_stored: None,
            needs_vault: false,
            orig_len: 2,
        };
        let approved_decision = DownloadDecision {
            release_title: approved_cand.title.clone(),
            approved: true,
            temporarily_rejected: false,
            quality: QualityModel::default(),
            custom_format_score: 200,
            matched_custom_formats: Vec::new(),
            indexer_flags: 0,
            rejections: Vec::new(),
            policy_revision: Some("rev-2".into()),
        };
        let rejected_decision = DownloadDecision {
            release_title: rejected_cand.title.clone(),
            approved: false,
            temporarily_rejected: false,
            quality: QualityModel::default(),
            custom_format_score: -100,
            matched_custom_formats: Vec::new(),
            indexer_flags: 0,
            rejections: vec![DownloadRejection::permanent(
                DownloadRejectionReason::CustomFormatMinimumScore,
                "below minimum score",
            )],
            policy_revision: Some("rev-2".into()),
        };

        assert!(pending.consider(
            "movie-1",
            &[],
            &approved_cand,
            &approved_decision,
            &DelayProfile::default(),
        ));
        assert!(pending.consider(
            "movie-1",
            &[],
            &rejected_cand,
            &rejected_decision,
            &DelayProfile::default(),
        ));
        assert_eq!(pending.next.len(), 1);
        assert_eq!(pending.next[0].candidate.id, "rel-ok");
        assert_eq!(pending.next[0].policy_revision.as_deref(), Some("rev-2"));

        pending.fulfilled("movie-1", &[]);
        assert!(pending.next.is_empty());
    }

    #[cfg(any(feature = "movies", feature = "tv"))]
    struct DelayTestBackend {
        transfers: std::sync::Mutex<Vec<monarr_core::TransferInfo>>,
        save_root: PathBuf,
        reject_next: std::sync::atomic::AtomicBool,
        add_calls: std::sync::atomic::AtomicUsize,
    }

    #[cfg(any(feature = "movies", feature = "tv"))]
    impl DelayTestBackend {
        fn new(save_root: PathBuf) -> Self {
            Self {
                transfers: std::sync::Mutex::new(Vec::new()),
                save_root,
                reject_next: std::sync::atomic::AtomicBool::new(false),
                add_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[cfg(any(feature = "movies", feature = "tv"))]
    #[async_trait]
    impl monarr_core::TransferBackend for DelayTestBackend {
        fn kind(&self) -> monarr_core::TransferBackendKind {
            monarr_core::TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "delay-test-qbit"
        }
        async fn list_transfers(&self) -> Result<Vec<monarr_core::TransferInfo>> {
            Ok(self.transfers.lock().unwrap().clone())
        }
        async fn get_transfer(&self, info_hash: &str) -> Result<Option<monarr_core::TransferInfo>> {
            Ok(self
                .transfers
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .cloned())
        }
        async fn add_transfer(&self, req: AddTransferRequest) -> Result<monarr_core::TransferInfo> {
            let idx = self.transfers.lock().unwrap().len() + 1;
            let ih = TransferRouter::extract_info_hash_from_request(&req).unwrap();
            let info = monarr_core::TransferInfo {
                id: format!("dl-{idx}"),
                info_hash: ih,
                name: format!("release-{idx}"),
                backend: monarr_core::TransferBackendKind::Qbittorrent,
                state: monarr_core::TransferState::Downloading,
                category: req.category,
                tags: req.tags,
                save_path: self.save_root.clone(),
                added_at: Utc::now(),
                ..monarr_core::TransferInfo::default()
            };
            self.transfers.lock().unwrap().push(info.clone());
            Ok(info)
        }
        async fn add_bound_transfer(
            &self,
            req: AddTransferRequest,
        ) -> std::result::Result<
            monarr_core::TransferInfo,
            monarr_core::traits::TransferSubmissionError,
        > {
            self.add_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self
                .reject_next
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(monarr_core::traits::TransferSubmissionError::Rejected(
                    MonarrError::Transfer {
                        backend: self.name().into(),
                        message: "simulated client rejection".into(),
                    },
                ));
            }
            self.add_transfer(req)
                .await
                .map_err(monarr_core::traits::TransferSubmissionError::Unknown)
        }
        async fn control_transfer(
            &self,
            _info_hash: &str,
            _action: monarr_core::TransferAction,
            _delete_policy: monarr_core::DeletePolicy,
        ) -> Result<()> {
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    #[cfg(any(feature = "movies", feature = "tv"))]
    async fn seed_bundle_cf(
        db: &Database,
        id: &str,
        name: &str,
        kind: MediaKind,
        trash_id: &str,
        pattern: &str,
        score: i32,
    ) -> Result<()> {
        let row = monarr_scoring::CanonicalCustomFormatRow {
            id: id.into(),
            name: name.into(),
            kind,
            include_when_renaming: false,
            specifications: monarr_scoring::CustomFormat::parse_specifications_canonical_or_arr(
                &serde_json::json!([{
                    "name": name,
                    "implementation": "ReleaseTitleSpecification",
                    "fields": { "value": pattern }
                }]),
                kind,
            )
            .unwrap(),
            trash_id: Some(trash_id.into()),
            default_score: Some(score),
            managed_by: "user".into(),
            trash_scores: BTreeMap::new(),
            updated_at: Utc::now(),
        };
        monarr_scoring::upsert_canonical_custom_format(db, &row).await
    }

    #[cfg(any(feature = "movies", feature = "tv"))]
    async fn apply_imported_profile_revision(
        db: &Database,
        (source, instance, revision): (&'static str, &str, &str),
        kind: MediaKind,
        profile_name: &str,
        min_format_score: i32,
        make_formats: impl Fn() -> Vec<monarr_scoring::trash_sync::BundleFormat>,
    ) -> Result<()> {
        let make_drafts = || {
            let mut profile = monarr_scoring::ArrQualityProfile::preset("HD-1080p", kind);
            profile.name = profile_name.into();
            profile.min_format_score = min_format_score;
            vec![monarr_scoring::trash_sync::BundleProfile {
                profile,
                formats: make_formats(),
                reset_unmatched: true,
                preserve_increment: false,
            }]
        };
        let preview = monarr_scoring::trash_sync::apply_profile_bundle(
            db,
            source,
            instance.to_string(),
            revision.to_string(),
            make_drafts(),
            None,
            true,
        )
        .await?;
        assert_eq!(preview["ready"], true, "{preview}");
        let plan_id = preview["plan_id"].as_str().unwrap().to_string();
        let applied = monarr_scoring::trash_sync::apply_profile_bundle(
            db,
            source,
            instance.to_string(),
            revision.to_string(),
            make_drafts(),
            Some(plan_id),
            false,
        )
        .await?;
        assert_eq!(applied["applied"], 1, "{applied}");
        Ok(())
    }

    #[cfg(any(feature = "movies", feature = "tv"))]
    async fn spawn_torznab_feed(
        feed: std::sync::Arc<std::sync::Mutex<String>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let app = axum::Router::new().route(
            "/api",
            axum::routing::get(move || {
                let body = feed.lock().unwrap().clone();
                async move { body }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (url, handle)
    }

    #[cfg(any(feature = "movies", feature = "tv"))]
    fn decrypt_pending_rows(vault: &SecretVault, key: &str, stored: Value) -> Result<Value> {
        let (bytes, nonce): (Vec<u8>, Vec<u8>) = serde_json::from_value(stored).unwrap();
        let raw = vault.open(key, &bytes, &nonce)?;
        Ok(serde_json::from_str(raw.expose_secret()).unwrap())
    }

    #[cfg(any(feature = "movies", feature = "tv"))]
    fn assert_totals_redacted(
        totals: &HashMap<String, monarr_db::IndexerEventTotals>,
        forbidden: &[&str],
    ) {
        let debug_repr = format!("{totals:?}");
        for token in forbidden {
            assert!(
                !debug_repr.contains(token),
                "aggregate stats leaked forbidden token: {token}"
            );
        }
    }

    #[cfg(any(feature = "movies", feature = "tv"))]
    async fn age_all_pending_rows(
        db: &Database,
        vault: &SecretVault,
        key: &str,
        delta: chrono::Duration,
    ) -> Result<Value> {
        let mut held = decrypt_pending_rows(vault, key, db.get_kv(key).await?.unwrap())?;
        for row in held.as_array_mut().unwrap() {
            for path in ["/candidate/published_at", "/due", "/expires"] {
                let stamp = row.pointer_mut(path).expect("held release timestamp");
                let time: DateTime<Utc> = serde_json::from_value(stamp.clone()).unwrap();
                *stamp = serde_json::json!(time - delta);
            }
        }
        db.set_kv(key, &serde_json::json!(vault.seal(key, &held.to_string())?))
            .await?;
        Ok(held)
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn movie_delayed_editions_rescore_after_imported_profile_revision_and_failure_does_not_grab(
    ) -> Result<()> {
        let now = Utc::now();
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("movie_delay_cf.db");
        let vault = SecretVault::from_raw_key([21; 32]);
        let key = "rss.pending.v1.movie";

        let theat_hash = "1111222233334444111122223333444411112222";
        let imax_hash = "5555666677778888555566667777888855556666";
        let pub_date = (now - chrono::Duration::minutes(10)).to_rfc2822();
        let initial_rss = format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
                <item>
                    <title>Arrival.2016.Theatrical.1080p.WEB-DL.DDP5.1.H.264-GRP1</title>
                    <guid>rel-theatrical</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{theat_hash}</link>
                    <enclosure url="magnet:?xt=urn:btih:{theat_hash}" length="2500000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
                </item>
                <item>
                    <title>Arrival.2016.IMAX.1080p.WEB-DL.DDP5.1.H.264-GRP2</title>
                    <guid>rel-imax</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{imax_hash}</link>
                    <enclosure url="magnet:?xt=urn:btih:{imax_hash}" length="2600000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
                </item>
            </channel></rss>"#
        );
        let feed = std::sync::Arc::new(std::sync::Mutex::new(initial_rss));
        let (url, server) = spawn_torznab_feed(feed.clone()).await;

        let backend = std::sync::Arc::new(DelayTestBackend::new(dir.path().join("downloads")));
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let reopen = || -> Result<(Database, MediaManager)> {
            let db = Database::open(&db_path)?;
            let events = EventBus::default();
            let idx = IndexerConfig {
                id: "ptp".into(),
                name: "PTP".into(),
                kind: IndexerKind::Torznab,
                url: url.clone(),
                api_key: Some(monarr_core::SecretString::new("ptp-key")),
                enabled: true,
                requests_per_minute: 60,
                burst: 10,
                priority: 1,
                categories: vec![2000],
                hunt_enabled: true,
                ignore_env_proxy: Some(true),
                ..Default::default()
            };
            let mgr = MediaManager::new(
                MediaConfig {
                    movie_root: dir.path().join("library"),
                    movie_automation_enabled: true,
                    movie_automation_dry_run: false,
                    movie_download_category: "movies".into(),
                    ..Default::default()
                },
                ImportMode::Copy,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[idx], db.clone(), events.clone())?,
                router.clone(),
                events,
            );
            mgr.set_pending_release_vault(vault.clone());
            Ok((db, mgr))
        };

        let (db, mgr) = reopen()?;
        seed_bundle_cf(
            &db,
            "cf:movie:theatrical",
            "Theatrical",
            MediaKind::Movie,
            "cf-theatrical",
            "Theatrical",
            100,
        )
        .await?;
        seed_bundle_cf(
            &db,
            "cf:movie:imax",
            "IMAX",
            MediaKind::Movie,
            "cf-imax",
            "IMAX",
            50,
        )
        .await?;
        apply_imported_profile_revision(
            &db,
            ("profilarr", "movies", "v1"),
            MediaKind::Movie,
            "Imported Films",
            0,
            || {
                vec![
                    monarr_scoring::trash_sync::BundleFormat::TrashId(
                        "cf-theatrical".into(),
                        Some(100),
                    ),
                    monarr_scoring::trash_sync::BundleFormat::TrashId("cf-imax".into(), Some(50)),
                ]
            },
        )
        .await?;

        db.upsert_catalog_item(&CatalogItem {
            id: "arrival".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "Imported Films".into(),
            root_path: dir.path().join("library/Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({
                "tmdb_id": 329865,
                "imdb_id": "tt2543164",
                "minimum_availability": "released",
                "digital_release": (now - chrono::Duration::days(30)).to_rfc3339(),
                "runtime": 116
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_delay_profile(&monarr_db::DelayProfileRow {
            id: "wait-movie".into(),
            name: "wait-movie".into(),
            kind: MediaKind::Movie,
            order_index: 0,
            profile_json: serde_json::json!(DelayProfile {
                kind: MediaKind::Movie,
                torrent_delay_mins: 60,
                bypass_if_highest_quality: false,
                ..Default::default()
            }),
            updated_at: now,
        })
        .await?;

        // Cycle 1: both competing editions are delayed and held in encrypted pending state.
        let c1 = mgr.run_movie_rss_sync_cycle(Some(false)).await?;
        assert!(c1.grabbed.is_empty(), "{c1:?}");
        let stored_v1 = db.get_kv(key).await?.expect("pending editions stored");
        let held_v1 = decrypt_pending_rows(&vault, key, stored_v1)?;
        assert_eq!(held_v1.as_array().unwrap().len(), 2);
        let orig_rev = held_v1[0]["policy_revision"].as_str().unwrap().to_string();
        assert!(!orig_rev.is_empty());

        // Reopen across restart, clear live feed, and import updated profile revision v2.
        drop((db, mgr));
        let (db, mgr) = reopen()?;
        *feed.lock().unwrap() = "<rss><channel></channel></rss>".into();
        apply_imported_profile_revision(
            &db,
            ("profilarr", "movies", "v2"),
            MediaKind::Movie,
            "Imported Films",
            0,
            || {
                vec![
                    monarr_scoring::trash_sync::BundleFormat::TrashId(
                        "cf-theatrical".into(),
                        Some(-100),
                    ),
                    monarr_scoring::trash_sync::BundleFormat::TrashId("cf-imax".into(), Some(200)),
                ]
            },
        )
        .await?;
        age_all_pending_rows(&db, &vault, key, chrono::Duration::hours(1)).await?;

        // Compare public interactive review against delayed evaluation after reopening under v2.
        let aged_pub_date = (now - chrono::Duration::minutes(70)).to_rfc2822();
        *feed.lock().unwrap() = format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
                <item>
                    <title>Arrival.2016.Theatrical.1080p.WEB-DL.DDP5.1.H.264-GRP1</title>
                    <guid>rel-theatrical</guid><pubDate>{aged_pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{theat_hash}</link>
                    <enclosure url="magnet:?xt=urn:btih:{theat_hash}" length="2500000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
                </item>
                <item>
                    <title>Arrival.2016.IMAX.1080p.WEB-DL.DDP5.1.H.264-GRP2</title>
                    <guid>rel-imax</guid><pubDate>{aged_pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{imax_hash}</link>
                    <enclosure url="magnet:?xt=urn:btih:{imax_hash}" length="2600000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
                </item>
            </channel></rss>"#
        );
        let interactive_v2 = mgr
            .interactive_search(
                "arrival",
                crate::sonarr_radarr::InteractiveSearchRequest {
                    user_invoked: Some(false),
                    ..Default::default()
                },
            )
            .await?;
        *feed.lock().unwrap() = "<rss><channel></channel></rss>".into();
        assert_eq!(interactive_v2.approved_count, 1);
        let imax_review = interactive_v2
            .results
            .iter()
            .find(|r| r.candidate.title.contains("IMAX"))
            .expect("IMAX interactive review result");
        let theat_review = interactive_v2
            .results
            .iter()
            .find(|r| r.candidate.title.contains("Theatrical"))
            .expect("Theatrical interactive review result");
        assert!(imax_review.approved);
        assert!(!imax_review.temporarily_rejected);
        assert!(imax_review.rejections.is_empty());
        assert_eq!(imax_review.custom_format_score, 200);
        let interactive_rev_v2 = imax_review
            .policy_revision
            .as_deref()
            .expect("interactive policy_revision")
            .to_string();
        assert!(!theat_review.approved);
        assert!(!theat_review.temporarily_rejected);
        assert_eq!(theat_review.custom_format_score, -100);
        assert_eq!(
            theat_review.policy_revision.as_deref(),
            Some(interactive_rev_v2.as_str())
        );
        assert!(theat_review
            .rejections
            .iter()
            .any(|r| r.reason == DownloadRejectionReason::CustomFormatMinimumScore));
        let (_, manual_ok) = mgr
            .review_manual_grab("arrival", &imax_review.candidate, None, Vec::new(), false)
            .await?;
        assert!(manual_ok.accepted);
        assert!(manual_ok.reject_reasons.is_empty());
        assert_eq!(manual_ok.custom_format_score, 200);
        assert_eq!(
            manual_ok.policy_revision.as_deref(),
            Some(interactive_rev_v2.as_str())
        );
        let manual_err = mgr
            .review_manual_grab("arrival", &theat_review.candidate, None, Vec::new(), false)
            .await
            .unwrap_err();
        assert!(matches!(manual_err, MonarrError::Policy(_)));

        // Preview rescores held editions under v2: IMAX (+200) wins, Theatrical (-100) is ineligible.
        let stored_before_preview = db.get_kv(key).await?;
        let preview = mgr.run_movie_rss_sync_cycle(Some(true)).await?;
        assert!(preview.errors.is_empty(), "{preview:?}");
        assert_eq!(preview.would_grab.len(), 1, "{preview:?}");
        assert!(preview.would_grab[0]["release_title"]
            .as_str()
            .unwrap()
            .contains("IMAX"));
        assert_eq!(preview.would_grab[0]["custom_format_score"], 200);
        let rev_v2 = preview.would_grab[0]["policy_revision"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(rev_v2, interactive_rev_v2);
        assert_ne!(rev_v2, orig_rev);
        assert_eq!(db.get_kv(key).await?, stored_before_preview);
        assert_eq!(db.count_grab_history_for_kind(MediaKind::Movie).await?, 0);

        // Failed submission must never count as a snatch or create bindings/active attempts,
        // and records an audited failed grab_history entry while preserving the eligible held row.
        backend
            .reject_next
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let failed_cycle = mgr.run_movie_rss_sync_cycle(Some(false)).await?;
        assert!(failed_cycle.grabbed.is_empty(), "{failed_cycle:?}");
        assert_eq!(failed_cycle.skipped.len(), 1, "{failed_cycle:?}");
        assert!(
            failed_cycle.skipped[0]["reason"]
                .as_str()
                .is_some_and(|r| r.contains("simulated client rejection")),
            "{failed_cycle:?}"
        );
        assert_eq!(
            backend.add_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(backend.list_transfers().await?.is_empty());
        assert!(db.list_all_transfer_bindings().await?.is_empty());
        assert!(db.torrent_attempts_for_hash(imax_hash).await?.is_empty());
        assert!(db.pending_torrent_attempts().await?.is_empty());
        assert_eq!(db.count_grab_history_for_kind(MediaKind::Movie).await?, 1);
        let failed_history = db.list_grab_history_for_item("arrival").await?;
        assert_eq!(failed_history.len(), 1);
        assert_eq!(failed_history[0].outcome, "failed");
        assert_eq!(
            failed_history[0].reason.as_deref(),
            Some("submission rejected")
        );
        assert_eq!(failed_history[0].info_hash.as_deref(), Some(imax_hash));
        let held_after_failure = decrypt_pending_rows(&vault, key, db.get_kv(key).await?.unwrap())?;
        assert_eq!(held_after_failure.as_array().unwrap().len(), 1);
        assert_eq!(held_after_failure[0]["candidate"]["indexer_id"], "ptp");
        assert_eq!(
            held_after_failure[0]["candidate"]["title"],
            "Arrival.2016.IMAX.1080p.WEB-DL.DDP5.1.H.264-GRP2"
        );
        assert_eq!(
            held_after_failure[0]["candidate"]["download_url"],
            format!("magnet:?xt=urn:btih:{imax_hash}")
        );
        let held_hash = &held_after_failure[0]["candidate"]["info_hash"];
        assert!(
            held_hash.is_null()
                || held_hash
                    .as_str()
                    .is_some_and(|h| h.eq_ignore_ascii_case(imax_hash)),
            "{held_after_failure}"
        );

        // Competing live cycles after recovery produce one accepted intent and drop stale ineligible.
        let (a, b) = tokio::join!(
            mgr.run_movie_rss_sync_cycle(Some(false)),
            mgr.run_movie_rss_sync_cycle(Some(false))
        );
        let (a, b) = (a?, b?);
        let grabs: Vec<_> = a.grabbed.iter().chain(&b.grabbed).collect();
        assert_eq!(grabs.len(), 1, "{a:?} {b:?}");
        assert_eq!(grabs[0]["info_hash"], imax_hash);
        assert_eq!(grabs[0]["custom_format_score"], 200);
        assert_eq!(grabs[0]["policy_revision"], rev_v2);
        assert_eq!(
            backend.add_calls.load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        assert_eq!(backend.list_transfers().await?.len(), 1);
        let bindings = db.list_all_transfer_bindings().await?;
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].grab_cf_score, 200);
        assert_eq!(bindings[0].grab_explanation["policy_revision"], rev_v2);
        assert_eq!(db.count_grab_history_for_kind(MediaKind::Movie).await?, 2);
        let history = db.list_grab_history_for_item("arrival").await?;
        assert_eq!(history.len(), 2);
        let snatched: Vec<_> = history.iter().filter(|h| h.outcome == "snatched").collect();
        let failed: Vec<_> = history.iter().filter(|h| h.outcome == "failed").collect();
        assert_eq!(snatched.len(), 1);
        assert_eq!(failed.len(), 1);
        assert_eq!(snatched[0].id, bindings[0].id);
        assert_eq!(snatched[0].info_hash.as_deref(), Some(imax_hash));
        assert_eq!(snatched[0].reason, None);
        assert_eq!(failed[0].reason.as_deref(), Some("submission rejected"));
        assert_eq!(failed[0].info_hash.as_deref(), Some(imax_hash));
        assert_ne!(failed[0].id, snatched[0].id);
        let attempts = db.torrent_attempts_for_hash(imax_hash).await?;
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].job_id, bindings[0].id);
        assert_eq!(attempts[0].generation, 2);
        assert!(attempts[0].remote_id.is_some());
        assert!(db.pending_torrent_attempts().await?.is_empty());
        let totals = db
            .indexer_event_totals(
                vec!["ptp".into(), "other-provider".into()],
                None,
                Utc::now(),
            )
            .await?;
        assert_eq!(totals.len(), 1);
        assert!(!totals.contains_key("other-provider"));
        assert_eq!(db.indexer_history_providers().await?, ["ptp"]);
        let ptp_totals = &totals["ptp"];
        assert_eq!(ptp_totals.grabs, 2);
        assert_eq!(ptp_totals.failed_grabs, 1);
        assert_eq!(
            ptp_totals.grabs - ptp_totals.failed_grabs,
            snatched.len() as u64
        );
        assert_eq!(ptp_totals.failed_grabs, failed.len() as u64);
        assert!(ptp_totals.has_non_auth);
        assert_eq!((ptp_totals.auth, ptp_totals.failed_auth), (0, 0));
        assert_totals_redacted(
            &totals,
            &[
                "Arrival.2016.IMAX",
                "Arrival.2016.Theatrical",
                "Arrival",
                imax_hash,
                theat_hash,
                &url,
                "http://",
                "https://",
                "magnet:?",
                "ptp-key",
                "tmdbid",
                "other-provider",
            ],
        );
        let (hist_total, hist_rows) = db
            .indexer_history(monarr_core::IndexerHistoryQuery {
                indexer_ids: vec!["ptp".into()],
                event_types: vec![1],
                ..Default::default()
            })
            .await?;
        assert_eq!(hist_total, 2);
        assert!(hist_rows
            .iter()
            .all(|r| r.indexer_id == "ptp" && r.event_type == 1));
        let hist_ok: Vec<_> = hist_rows.iter().filter(|r| r.successful).collect();
        let hist_fail: Vec<_> = hist_rows.iter().filter(|r| !r.successful).collect();
        assert_eq!(hist_ok.len(), 1);
        assert_eq!(hist_fail.len(), 1);
        assert_ne!(hist_ok[0].id, hist_fail[0].id);
        assert_eq!(hist_ok[0].download_id.as_deref(), Some(imax_hash));
        assert_eq!(hist_fail[0].download_id.as_deref(), Some(imax_hash));
        let remaining = decrypt_pending_rows(&vault, key, db.get_kv(key).await?.unwrap())?;
        assert_eq!(remaining, serde_json::json!([]));

        // Stale-only ineligible held candidate is suppressed when profile v3 raises min_format_score.
        db.with_conn(|conn| {
            conn.execute("DELETE FROM transfer_bindings", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute("DELETE FROM torrent_attempts", [])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await?;
        *feed.lock().unwrap() = format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
                <item>
                    <title>Arrival.2016.IMAX.1080p.WEB-DL.DDP5.1.H.264-GRP3</title>
                    <guid>rel-imax-3</guid><pubDate>{}</pubDate>
                    <link>magnet:?xt=urn:btih:9999000011112222999900001111222299990000</link>
                    <enclosure url="magnet:?xt=urn:btih:9999000011112222999900001111222299990000" length="2600000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
                </item>
            </channel></rss>"#,
            (Utc::now() - chrono::Duration::minutes(10)).to_rfc2822()
        );
        assert!(mgr
            .run_movie_rss_sync_cycle(Some(false))
            .await?
            .grabbed
            .is_empty());
        drop((db, mgr));
        let (db, mgr) = reopen()?;
        *feed.lock().unwrap() = "<rss><channel></channel></rss>".into();
        apply_imported_profile_revision(
            &db,
            ("profilarr", "movies", "v3"),
            MediaKind::Movie,
            "Imported Films",
            500,
            || {
                vec![monarr_scoring::trash_sync::BundleFormat::TrashId(
                    "cf-imax".into(),
                    Some(200),
                )]
            },
        )
        .await?;
        age_all_pending_rows(&db, &vault, key, chrono::Duration::hours(1)).await?;
        *feed.lock().unwrap() = format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
                <item>
                    <title>Arrival.2016.IMAX.1080p.WEB-DL.DDP5.1.H.264-GRP3</title>
                    <guid>rel-imax-3</guid><pubDate>{}</pubDate>
                    <link>magnet:?xt=urn:btih:9999000011112222999900001111222299990000</link>
                    <enclosure url="magnet:?xt=urn:btih:9999000011112222999900001111222299990000" length="2600000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="329865"/>
                </item>
            </channel></rss>"#,
            (Utc::now() - chrono::Duration::minutes(70)).to_rfc2822()
        );
        let interactive_v3 = mgr
            .interactive_search(
                "arrival",
                crate::sonarr_radarr::InteractiveSearchRequest {
                    user_invoked: Some(false),
                    ..Default::default()
                },
            )
            .await?;
        *feed.lock().unwrap() = "<rss><channel></channel></rss>".into();
        assert_eq!(interactive_v3.approved_count, 0);
        assert_eq!(interactive_v3.results.len(), 1);
        assert!(!interactive_v3.results[0].approved);
        assert!(!interactive_v3.results[0].temporarily_rejected);
        assert_eq!(interactive_v3.results[0].custom_format_score, 200);
        assert!(interactive_v3.results[0]
            .rejections
            .iter()
            .any(|r| r.reason == DownloadRejectionReason::CustomFormatMinimumScore));
        let rev_v3 = interactive_v3.results[0]
            .policy_revision
            .as_deref()
            .expect("v3 policy_revision");
        assert_ne!(rev_v3, rev_v2);
        assert!(matches!(
            mgr.review_manual_grab(
                "arrival",
                &interactive_v3.results[0].candidate,
                None,
                Vec::new(),
                false,
            )
            .await,
            Err(MonarrError::Policy(_))
        ));
        let stale_preview = mgr.run_movie_rss_sync_cycle(Some(true)).await?;
        assert!(stale_preview.would_grab.is_empty(), "{stale_preview:?}");
        let stale_live = mgr.run_movie_rss_sync_cycle(Some(false)).await?;
        assert!(stale_live.grabbed.is_empty(), "{stale_live:?}");
        assert_eq!(backend.list_transfers().await?.len(), 1);
        assert_eq!(db.count_grab_history_for_kind(MediaKind::Movie).await?, 2);
        let cleared = decrypt_pending_rows(&vault, key, db.get_kv(key).await?.unwrap())?;
        assert_eq!(cleared, serde_json::json!([]));
        let totals_after_reopen = db
            .indexer_event_totals(vec!["ptp".into()], None, Utc::now())
            .await?;
        assert_eq!(totals_after_reopen.len(), 1);
        assert_eq!(
            (
                totals_after_reopen["ptp"].grabs,
                totals_after_reopen["ptp"].failed_grabs
            ),
            (2, 1)
        );
        assert_eq!(
            db.indexer_history(monarr_core::IndexerHistoryQuery {
                indexer_ids: vec!["ptp".into()],
                event_types: vec![1],
                ..Default::default()
            })
            .await?
            .0,
            2
        );

        server.abort();
        Ok(())
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn tv_delayed_pack_and_episode_rescore_after_imported_profile_revision() -> Result<()> {
        let now = Utc::now();
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("tv_delay_cf.db");
        let vault = SecretVault::from_raw_key([22; 32]);
        let key = "rss.pending.v1.tv";

        let ep_hash = "aaaa1111bbbb2222aaaa1111bbbb2222aaaa1111";
        let pack_hash = "cccc3333dddd4444cccc3333dddd4444cccc3333";
        let pub_date = (now - chrono::Duration::minutes(10)).to_rfc2822();
        let initial_rss = format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
                <item>
                    <title>Severance.S02E01.1080p.WEB-DL.DDP5.1.H.264-GRPA</title>
                    <guid>tv-ep-1</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{ep_hash}</link>
                    <enclosure url="magnet:?xt=urn:btih:{ep_hash}" length="1500000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="20"/><torznab:attr name="tvdbid" value="371980"/>
                </item>
                <item>
                    <title>Severance.S02.1080p.WEB-DL.DDP5.1.H.264-GRPB</title>
                    <guid>tv-pack-1</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{pack_hash}</link>
                    <enclosure url="magnet:?xt=urn:btih:{pack_hash}" length="6000000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="20"/><torznab:attr name="tvdbid" value="371980"/>
                </item>
            </channel></rss>"#
        );
        let feed = std::sync::Arc::new(std::sync::Mutex::new(initial_rss));
        let (url, server) = spawn_torznab_feed(feed.clone()).await;

        let backend = std::sync::Arc::new(DelayTestBackend::new(dir.path().join("downloads")));
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let reopen = || -> Result<(Database, MediaManager)> {
            let db = Database::open(&db_path)?;
            let events = EventBus::default();
            let idx = IndexerConfig {
                id: "btn".into(),
                name: "BTN".into(),
                kind: IndexerKind::Torznab,
                url: url.clone(),
                api_key: Some(monarr_core::SecretString::new("btn-key")),
                enabled: true,
                requests_per_minute: 60,
                burst: 10,
                priority: 1,
                categories: vec![5000],
                hunt_enabled: true,
                ignore_env_proxy: Some(true),
                ..Default::default()
            };
            let mgr = MediaManager::new(
                MediaConfig {
                    tv_root: dir.path().join("tv"),
                    tv_automation_enabled: true,
                    tv_automation_dry_run: false,
                    tv_download_category: "tv-sonarr".into(),
                    ..Default::default()
                },
                ImportMode::Copy,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[idx], db.clone(), events.clone())?,
                router.clone(),
                events,
            );
            mgr.set_pending_release_vault(vault.clone());
            Ok((db, mgr))
        };

        let (db, mgr) = reopen()?;
        seed_bundle_cf(
            &db,
            "cf:tv:grpa",
            "GRPA",
            MediaKind::Tv,
            "cf-grpa",
            "GRPA",
            100,
        )
        .await?;
        seed_bundle_cf(
            &db,
            "cf:tv:grpb",
            "GRPB",
            MediaKind::Tv,
            "cf-grpb",
            "GRPB",
            50,
        )
        .await?;
        apply_imported_profile_revision(
            &db,
            ("configarr", "shows", "v1"),
            MediaKind::Tv,
            "Imported Series",
            0,
            || {
                vec![
                    monarr_scoring::trash_sync::BundleFormat::TrashId("cf-grpa".into(), Some(100)),
                    monarr_scoring::trash_sync::BundleFormat::TrashId("cf-grpb".into(), Some(50)),
                ]
            },
        )
        .await?;

        db.upsert_catalog_item(&CatalogItem {
            id: "sonarr:371980".into(),
            kind: MediaKind::Tv,
            title: "Severance".into(),
            year: Some(2022),
            external_id: Some("tvdb:371980".into()),
            monitored: true,
            quality_profile: "Imported Series".into(),
            root_path: dir.path().join("tv/Severance"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({ "sonarr_id": 15, "tvdb_id": 371980 }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_catalog_nodes_batch(&[
            CatalogNode {
                id: "sonarr:371980:s02e01".into(),
                catalog_item_id: "sonarr:371980".into(),
                parent_node_id: Some("sonarr:371980:s02".into()),
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(2),
                secondary_index: Some(1),
                title: "Ep 1".into(),
                monitored: true,
                air_or_release_at: Some(now - chrono::Duration::days(10)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({ "sonarr_episode_id": 101 }),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "sonarr:371980:s02e02".into(),
                catalog_item_id: "sonarr:371980".into(),
                parent_node_id: Some("sonarr:371980:s02".into()),
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(2),
                secondary_index: Some(2),
                title: "Ep 2".into(),
                monitored: true,
                air_or_release_at: Some(now - chrono::Duration::days(3)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({ "sonarr_episode_id": 102 }),
                created_at: now,
                updated_at: now,
            },
        ])
        .await?;
        db.upsert_delay_profile(&monarr_db::DelayProfileRow {
            id: "wait-tv".into(),
            name: "wait-tv".into(),
            kind: MediaKind::Tv,
            order_index: 0,
            profile_json: serde_json::json!(DelayProfile {
                kind: MediaKind::Tv,
                torrent_delay_mins: 60,
                bypass_if_highest_quality: false,
                ..Default::default()
            }),
            updated_at: now,
        })
        .await?;

        // Cycle 1: both delayed episode and season pack are held.
        let c1 = mgr.run_tv_rss_sync_cycle(Some(false)).await?;
        assert!(c1.grabbed.is_empty(), "{c1:?}");
        let held_v1 = decrypt_pending_rows(&vault, key, db.get_kv(key).await?.unwrap())?;
        assert_eq!(held_v1.as_array().unwrap().len(), 2);
        let orig_rev = held_v1[0]["policy_revision"].as_str().unwrap().to_string();

        // Reopen, clear live feed, and import profile revision v2 boosting pack GRPB (+250) and
        // making single-episode GRPA (-100) stale ineligible.
        drop((db, mgr));
        let (db, mgr) = reopen()?;
        *feed.lock().unwrap() = "<rss><channel></channel></rss>".into();
        apply_imported_profile_revision(
            &db,
            ("configarr", "shows", "v2"),
            MediaKind::Tv,
            "Imported Series",
            0,
            || {
                vec![
                    monarr_scoring::trash_sync::BundleFormat::TrashId("cf-grpa".into(), Some(-100)),
                    monarr_scoring::trash_sync::BundleFormat::TrashId("cf-grpb".into(), Some(250)),
                ]
            },
        )
        .await?;
        age_all_pending_rows(&db, &vault, key, chrono::Duration::hours(1)).await?;

        // Compare public interactive review against delayed evaluation after reopening under v2.
        let aged_pub_date = (now - chrono::Duration::minutes(70)).to_rfc2822();
        *feed.lock().unwrap() = format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
                <item>
                    <title>Severance.S02E01.1080p.WEB-DL.DDP5.1.H.264-GRPA</title>
                    <guid>tv-ep-1</guid><pubDate>{aged_pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{ep_hash}</link>
                    <enclosure url="magnet:?xt=urn:btih:{ep_hash}" length="1500000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="20"/><torznab:attr name="tvdbid" value="371980"/>
                </item>
                <item>
                    <title>Severance.S02.1080p.WEB-DL.DDP5.1.H.264-GRPB</title>
                    <guid>tv-pack-1</guid><pubDate>{aged_pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{pack_hash}</link>
                    <enclosure url="magnet:?xt=urn:btih:{pack_hash}" length="6000000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="20"/><torznab:attr name="tvdbid" value="371980"/>
                </item>
            </channel></rss>"#
        );
        let interactive_v2 = mgr
            .interactive_search(
                "sonarr:371980",
                crate::sonarr_radarr::InteractiveSearchRequest {
                    user_invoked: Some(false),
                    ..Default::default()
                },
            )
            .await?;
        *feed.lock().unwrap() = "<rss><channel></channel></rss>".into();
        assert_eq!(interactive_v2.approved_count, 1);
        let pack_review = interactive_v2
            .results
            .iter()
            .find(|r| r.candidate.title.contains("GRPB"))
            .expect("GRPB pack interactive review result");
        let ep_review = interactive_v2
            .results
            .iter()
            .find(|r| r.candidate.title.contains("GRPA"))
            .expect("GRPA episode interactive review result");
        assert!(pack_review.approved);
        assert!(!pack_review.temporarily_rejected);
        assert!(pack_review.rejections.is_empty());
        assert_eq!(pack_review.custom_format_score, 250);
        let interactive_rev_v2 = pack_review
            .policy_revision
            .as_deref()
            .expect("interactive TV policy_revision")
            .to_string();
        assert!(!ep_review.approved);
        assert!(!ep_review.temporarily_rejected);
        assert_eq!(ep_review.custom_format_score, -100);
        assert_eq!(
            ep_review.policy_revision.as_deref(),
            Some(interactive_rev_v2.as_str())
        );
        assert!(ep_review
            .rejections
            .iter()
            .any(|r| r.reason == DownloadRejectionReason::CustomFormatMinimumScore));
        let (_, manual_pack_ok) = mgr
            .review_manual_grab(
                "sonarr:371980",
                &pack_review.candidate,
                None,
                vec!["sonarr:371980:s02e01".into(), "sonarr:371980:s02e02".into()],
                false,
            )
            .await?;
        assert!(manual_pack_ok.accepted);
        assert!(manual_pack_ok.reject_reasons.is_empty());
        assert_eq!(manual_pack_ok.custom_format_score, 250);
        assert_eq!(
            manual_pack_ok.policy_revision.as_deref(),
            Some(interactive_rev_v2.as_str())
        );
        let manual_ep_err = mgr
            .review_manual_grab(
                "sonarr:371980",
                &ep_review.candidate,
                None,
                vec!["sonarr:371980:s02e01".into()],
                false,
            )
            .await
            .unwrap_err();
        assert!(matches!(manual_ep_err, MonarrError::Policy(_)));

        let preview = mgr.run_tv_rss_sync_cycle(Some(true)).await?;
        assert!(preview.errors.is_empty(), "{preview:?}");
        assert_eq!(preview.would_grab.len(), 1, "{preview:?}");
        assert!(preview.would_grab[0]["release_title"]
            .as_str()
            .unwrap()
            .contains("GRPB"));
        assert_eq!(preview.would_grab[0]["custom_format_score"], 250);
        let rev_v2 = preview.would_grab[0]["policy_revision"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(rev_v2, interactive_rev_v2);
        assert_ne!(rev_v2, orig_rev);

        // Competing live cycles yield a single accepted pack intent and clear held rows.
        let (a, b) = tokio::join!(
            mgr.run_tv_rss_sync_cycle(Some(false)),
            mgr.run_tv_rss_sync_cycle(Some(false))
        );
        let (a, b) = (a?, b?);
        let grabs: Vec<_> = a.grabbed.iter().chain(&b.grabbed).collect();
        assert_eq!(grabs.len(), 1, "{a:?} {b:?}");
        assert_eq!(grabs[0]["info_hash"], pack_hash);
        assert_eq!(grabs[0]["custom_format_score"], 250);
        assert_eq!(grabs[0]["policy_revision"], rev_v2);
        assert_eq!(
            backend.add_calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(backend.list_transfers().await?.len(), 1);
        let bindings = db.list_all_transfer_bindings().await?;
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].grab_cf_score, 250);
        assert_eq!(bindings[0].grab_explanation["policy_revision"], rev_v2);
        let attempts = db.torrent_attempts_for_hash(pack_hash).await?;
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].job_id, bindings[0].id);
        assert_eq!(attempts[0].generation, 1);
        assert!(attempts[0].remote_id.is_some());
        assert!(db.pending_torrent_attempts().await?.is_empty());
        assert_eq!(db.count_grab_history_for_kind(MediaKind::Tv).await?, 1);
        let history = db.list_grab_history_for_item("sonarr:371980").await?;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, bindings[0].id);
        assert_eq!(history[0].outcome, "snatched");
        assert_eq!(history[0].info_hash.as_deref(), Some(pack_hash));
        let totals = db
            .indexer_event_totals(
                vec!["btn".into(), "other-provider".into()],
                None,
                Utc::now(),
            )
            .await?;
        assert_eq!(totals.len(), 1);
        assert!(!totals.contains_key("other-provider"));
        assert_eq!(db.indexer_history_providers().await?, ["btn"]);
        let btn_totals = &totals["btn"];
        assert_eq!(btn_totals.grabs, 1);
        assert_eq!(btn_totals.failed_grabs, 0);
        assert_eq!(
            btn_totals.grabs - btn_totals.failed_grabs,
            history.len() as u64
        );
        assert!(btn_totals.has_non_auth);
        assert_eq!((btn_totals.auth, btn_totals.failed_auth), (0, 0));
        assert_totals_redacted(
            &totals,
            &[
                "Severance.S02",
                "Severance.S02E01",
                "Severance",
                pack_hash,
                ep_hash,
                &url,
                "http://",
                "https://",
                "magnet:?",
                "btn-key",
                "tvdbid",
                "other-provider",
            ],
        );
        let (hist_total, hist_rows) = db
            .indexer_history(monarr_core::IndexerHistoryQuery {
                indexer_ids: vec!["btn".into()],
                event_types: vec![1],
                ..Default::default()
            })
            .await?;
        assert_eq!(hist_total, 1);
        assert_eq!(hist_rows[0].indexer_id, "btn");
        assert_eq!(hist_rows[0].event_type, 1);
        assert!(hist_rows[0].successful);
        assert_eq!(hist_rows[0].download_id.as_deref(), Some(pack_hash));
        let remaining = decrypt_pending_rows(&vault, key, db.get_kv(key).await?.unwrap())?;
        assert_eq!(remaining, serde_json::json!([]));

        drop((db, mgr));
        let (db, _mgr) = reopen()?;
        let totals_after_reopen = db
            .indexer_event_totals(vec!["btn".into()], None, Utc::now())
            .await?;
        assert_eq!(totals_after_reopen.len(), 1);
        assert_eq!(
            (
                totals_after_reopen["btn"].grabs,
                totals_after_reopen["btn"].failed_grabs
            ),
            (1, 0)
        );
        assert_eq!(db.indexer_history_providers().await?, ["btn"]);
        assert_eq!(
            db.indexer_history(monarr_core::IndexerHistoryQuery {
                indexer_ids: vec!["btn".into()],
                event_types: vec![1],
                ..Default::default()
            })
            .await?
            .0,
            1
        );

        server.abort();
        Ok(())
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn score_change_during_delay_and_between_preview_and_submission_forces_revalidation(
    ) -> Result<()> {
        let now = Utc::now();
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("delay_reval.db");
        let vault = SecretVault::from_raw_key([29; 32]);
        let key = "rss.pending.v1.movie";

        let hash_a = "1212121212121212121212121212121212121212";
        let hash_b = "3434343434343434343434343434343434343434";
        let pub_date = (now - chrono::Duration::minutes(10)).to_rfc2822();
        let initial_rss = format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
                <item>
                    <title>Heat.1995.Theatrical.1080p.WEB-DL.DDP5.1.H.264-GRPA</title>
                    <guid>heat-a</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{hash_a}</link>
                    <enclosure url="magnet:?xt=urn:btih:{hash_a}" length="2500000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="949"/>
                </item>
                <item>
                    <title>Heat.1995.IMAX.1080p.WEB-DL.DDP5.1.H.264-GRPB</title>
                    <guid>heat-b</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{hash_b}</link>
                    <enclosure url="magnet:?xt=urn:btih:{hash_b}" length="2600000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="949"/>
                </item>
            </channel></rss>"#
        );
        let feed = std::sync::Arc::new(std::sync::Mutex::new(initial_rss));
        let (url, server) = spawn_torznab_feed(feed.clone()).await;

        let backend = std::sync::Arc::new(DelayTestBackend::new(dir.path().join("downloads")));
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let reopen = || -> Result<(Database, MediaManager)> {
            let db = Database::open(&db_path)?;
            let events = EventBus::default();
            let idx = IndexerConfig {
                id: "ptp".into(),
                name: "PTP".into(),
                kind: IndexerKind::Torznab,
                url: url.clone(),
                api_key: Some(monarr_core::SecretString::new("ptp-key")),
                enabled: true,
                requests_per_minute: 60,
                burst: 10,
                priority: 1,
                categories: vec![2000],
                hunt_enabled: true,
                ignore_env_proxy: Some(true),
                ..Default::default()
            };
            let mgr = MediaManager::new(
                MediaConfig {
                    movie_root: dir.path().join("library"),
                    movie_automation_enabled: true,
                    movie_automation_dry_run: false,
                    movie_download_category: "movies".into(),
                    ..Default::default()
                },
                ImportMode::Copy,
                db.clone(),
                StorageEngine::new(db.clone()),
                IndexerHub::from_configs(&[idx], db.clone(), events.clone())?,
                router.clone(),
                events,
            );
            mgr.set_pending_release_vault(vault.clone());
            Ok((db, mgr))
        };

        let (db, mgr) = reopen()?;
        seed_bundle_cf(
            &db,
            "cf:movie:theatrical",
            "Theatrical",
            MediaKind::Movie,
            "cf-theatrical",
            "Theatrical",
            100,
        )
        .await?;
        seed_bundle_cf(
            &db,
            "cf:movie:imax",
            "IMAX",
            MediaKind::Movie,
            "cf-imax",
            "IMAX",
            50,
        )
        .await?;
        apply_imported_profile_revision(
            &db,
            ("profilarr", "movies", "v1"),
            MediaKind::Movie,
            "Reval Films",
            0,
            || {
                vec![
                    monarr_scoring::trash_sync::BundleFormat::TrashId(
                        "cf-theatrical".into(),
                        Some(100),
                    ),
                    monarr_scoring::trash_sync::BundleFormat::TrashId("cf-imax".into(), Some(50)),
                ]
            },
        )
        .await?;
        db.upsert_catalog_item(&CatalogItem {
            id: "heat".into(),
            kind: MediaKind::Movie,
            title: "Heat".into(),
            year: Some(1995),
            external_id: Some("tt0113277".into()),
            monitored: true,
            quality_profile: "Reval Films".into(),
            root_path: dir.path().join("library/Heat (1995)"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({
                "tmdb_id": 949,
                "imdb_id": "tt0113277",
                "minimum_availability": "released",
                "digital_release": (now - chrono::Duration::days(30)).to_rfc3339(),
                "runtime": 170
            }),
            created_at: now,
            updated_at: now,
        })
        .await?;
        db.upsert_delay_profile(&monarr_db::DelayProfileRow {
            id: "wait-movie".into(),
            name: "wait-movie".into(),
            kind: MediaKind::Movie,
            order_index: 0,
            profile_json: serde_json::json!(DelayProfile {
                kind: MediaKind::Movie,
                torrent_delay_mins: 60,
                bypass_if_highest_quality: false,
                ..Default::default()
            }),
            updated_at: now,
        })
        .await?;

        // Cycle 1: Theatrical (+100) and IMAX (+50) are both delayed.
        let c1 = mgr.run_movie_rss_sync_cycle(Some(false)).await?;
        assert!(c1.grabbed.is_empty(), "{c1:?}");

        // Alter IMAX score to +300 (both remain approved >= 0) during delay and restart evaluator.
        drop((db, mgr));
        let (db, mgr) = reopen()?;
        *feed.lock().unwrap() = "<rss><channel></channel></rss>".into();
        apply_imported_profile_revision(
            &db,
            ("profilarr", "movies", "v2"),
            MediaKind::Movie,
            "Reval Films",
            0,
            || {
                vec![
                    monarr_scoring::trash_sync::BundleFormat::TrashId(
                        "cf-theatrical".into(),
                        Some(100),
                    ),
                    monarr_scoring::trash_sync::BundleFormat::TrashId("cf-imax".into(), Some(300)),
                ]
            },
        )
        .await?;
        age_all_pending_rows(&db, &vault, key, chrono::Duration::hours(1)).await?;

        let preview_v2 = mgr.run_movie_rss_sync_cycle(Some(true)).await?;
        assert_eq!(preview_v2.would_grab.len(), 1, "{preview_v2:?}");
        assert!(preview_v2.would_grab[0]["release_title"]
            .as_str()
            .unwrap()
            .contains("IMAX"));
        assert_eq!(preview_v2.would_grab[0]["custom_format_score"], 300);
        let rev_v2 = preview_v2.would_grab[0]["policy_revision"]
            .as_str()
            .unwrap()
            .to_string();

        // Now simulate interactive preview at v2, followed by a rule change to v3 BEFORE submission:
        // review_manual_grab must recompute rev_v3 != rev_v2 so stale preview submission is rejected.
        let aged_pub_date = (now - chrono::Duration::minutes(70)).to_rfc2822();
        *feed.lock().unwrap() = format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
                <item>
                    <title>Heat.1995.IMAX.1080p.WEB-DL.DDP5.1.H.264-GRPB</title>
                    <guid>heat-b</guid><pubDate>{aged_pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{hash_b}</link>
                    <enclosure url="magnet:?xt=urn:btih:{hash_b}" length="2600000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="25"/><torznab:attr name="tmdbid" value="949"/>
                </item>
            </channel></rss>"#
        );
        let interactive_preview = mgr
            .interactive_search(
                "heat",
                crate::sonarr_radarr::InteractiveSearchRequest {
                    user_invoked: Some(false),
                    ..Default::default()
                },
            )
            .await?;
        *feed.lock().unwrap() = "<rss><channel></channel></rss>".into();
        let preview_row = &interactive_preview.results[0];
        assert_eq!(
            preview_row.policy_revision.as_deref(),
            Some(rev_v2.as_str())
        );

        // Rule change between preview and submission: raise IMAX score to +350 (v3).
        apply_imported_profile_revision(
            &db,
            ("profilarr", "movies", "v3"),
            MediaKind::Movie,
            "Reval Films",
            0,
            || {
                vec![
                    monarr_scoring::trash_sync::BundleFormat::TrashId(
                        "cf-theatrical".into(),
                        Some(100),
                    ),
                    monarr_scoring::trash_sync::BundleFormat::TrashId("cf-imax".into(), Some(350)),
                ]
            },
        )
        .await?;
        let (_, revalidated) = mgr
            .review_manual_grab("heat", &preview_row.candidate, None, Vec::new(), false)
            .await?;
        assert_eq!(revalidated.custom_format_score, 350);
        assert_ne!(
            revalidated.policy_revision.as_deref(),
            Some(rev_v2.as_str()),
            "rule/score change between preview and submission must invalidate stale policy_revision"
        );

        server.abort();
        Ok(())
    }

    #[cfg(all(feature = "tv", feature = "movies"))]
    #[tokio::test]
    async fn w08_forced_selection_blocks_minimum_requirements_across_tv_and_movies() -> Result<()> {
        use monarr_core::CatalogNodeKind;
        use monarr_scoring::{
            upsert_canonical_quality_profile, ArrQualityProfile, CanonicalQualityProfileRow,
        };

        let dir = tempfile::tempdir()?;
        let db = Database::open(&dir.path().join("force_reqs.db"))?;
        let now = Utc::now();
        let tv_item = CatalogItem {
            id: "tv-force".into(),
            kind: MediaKind::Tv,
            title: "Force Test Show".into(),
            year: Some(2025),
            external_id: Some("tvdb:555001".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("tv/Force Test Show"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({
                "tvdb_id": 555001,
                "runtime": 45
            }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&tv_item).await?;
        db.upsert_catalog_nodes_batch(&[
            CatalogNode {
                id: "tv-force:s1e1".into(),
                catalog_item_id: tv_item.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(1),
                title: "Pilot".into(),
                monitored: true,
                air_or_release_at: Some(now - chrono::Duration::days(1)),
                status: NodeStatus::Missing,
                cutoff_met: false,
                domain_meta: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "tv-force:s1e2".into(),
                catalog_item_id: tv_item.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(2),
                secondary_index: Some(2),
                title: "Unreleased Ep".into(),
                monitored: false,
                air_or_release_at: Some(now + chrono::Duration::days(10)),
                status: NodeStatus::Unmonitored,
                cutoff_met: false,
                domain_meta: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            },
        ])
        .await?;

        let mut profile = ArrQualityProfile::preset("HD-1080p", MediaKind::Tv);
        profile.id = "tv:hd1080".into();
        profile.name = "HD-1080p".into();
        profile.min_format_score = 100;
        profile.upgrade_allowed = false;
        upsert_canonical_quality_profile(
            &db,
            &CanonicalQualityProfileRow {
                id: profile.id.clone(),
                name: profile.name.clone(),
                kind: MediaKind::Tv,
                source_app: None,
                profile,
                trash_id: None,
                score_set: None,
                managed_by: "user".into(),
                updated_at: now,
            },
        )
        .await?;

        let mgr = test_manager_with_db(db.clone(), Vec::new(), None);
        let below_min_score = ReleaseCandidate {
            id: "r1".into(),
            indexer_id: "idx-1".into(),
            indexer_name: "IDX".into(),
            title: "Force.Test.Show.S01E01.1080p.WEB-DL-GRP".into(),
            download_url: "https://idx.test/1.torrent".into(),
            info_hash: Some("11".repeat(20)),
            size_bytes: 1_500_000_000,
            seeders: Some(10),
            leechers: Some(1),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: Some(now - chrono::Duration::hours(2)),
            categories: vec![5040],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: Some(555001),
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        };
        let err_score = mgr
            .review_manual_grab(
                &tv_item.id,
                &below_min_score,
                None,
                vec!["tv-force:s1e1".into()],
                true,
            )
            .await
            .expect_err("force=true must refuse CustomFormatMinimumScore");
        assert!(err_score.to_string().contains("minimum"), "{err_score}");

        let err_unavail = mgr
            .review_manual_grab(
                &tv_item.id,
                &ReleaseCandidate {
                    title: "Force.Test.Show.S01E02.1080p.WEB-DL-GRP".into(),
                    ..below_min_score.clone()
                },
                None,
                vec!["tv-force:s1e2".into()],
                true,
            )
            .await
            .expect_err("force=true must refuse unreleased/unmonitored availability");
        assert!(
            err_unavail.to_string().contains("rejected"),
            "{err_unavail}"
        );

        // Lower min_format_score to 0 and enforce min_size so BelowMinimumSize fails cleanly on forced selection.
        let mut prof0 = ArrQualityProfile::preset("HD-1080p", MediaKind::Tv);
        prof0.id = "tv:hd1080".into();
        prof0.name = "HD-1080p".into();
        prof0.min_format_score = 0;
        prof0.upgrade_allowed = false;
        for entry in &mut prof0.items {
            entry.min_size = Some(50.0);
        }
        upsert_canonical_quality_profile(
            &db,
            &CanonicalQualityProfileRow {
                id: prof0.id.clone(),
                name: prof0.name.clone(),
                kind: MediaKind::Tv,
                source_app: None,
                profile: prof0.clone(),
                trash_id: None,
                score_set: None,
                managed_by: "user".into(),
                updated_at: Utc::now(),
            },
        )
        .await?;

        let undersized = ReleaseCandidate {
            size_bytes: 1_000_000,
            ..below_min_score.clone()
        };
        let err_size = mgr
            .review_manual_grab(
                &tv_item.id,
                &undersized,
                None,
                vec!["tv-force:s1e1".into()],
                true,
            )
            .await
            .expect_err("force=true must refuse BelowMinimumSize");
        assert!(err_size.to_string().contains("minimum"), "{err_size}");

        for entry in &mut prof0.items {
            entry.min_size = None;
        }
        upsert_canonical_quality_profile(
            &db,
            &CanonicalQualityProfileRow {
                id: prof0.id.clone(),
                name: prof0.name.clone(),
                kind: MediaKind::Tv,
                source_app: None,
                profile: prof0,
                trash_id: None,
                score_set: None,
                managed_by: "user".into(),
                updated_at: Utc::now(),
            },
        )
        .await?;

        // Cutoff-only rejection (UpgradesNotAllowed when episode is Available) IS overridable when force=true.
        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: "tv-force:s1e1".into(),
            catalog_item_id: tv_item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Pilot".into(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(1)),
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await?;
        let forced_ok = mgr
            .review_manual_grab(
                &tv_item.id,
                &below_min_score,
                None,
                vec!["tv-force:s1e1".into()],
                true,
            )
            .await;
        assert!(
            forced_ok.is_ok(),
            "cutoff override must remain allowed: {forced_ok:?}"
        );

        let movie_item = CatalogItem {
            id: "movie-force".into(),
            kind: MediaKind::Movie,
            title: "Force Test Film".into(),
            year: Some(2025),
            external_id: Some("tmdb:777001".into()),
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: dir.path().join("movies/Force Test Film"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({
                "tmdb_id": 777001,
                "runtime": 110
            }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&movie_item).await?;
        let mut movie_prof = ArrQualityProfile::preset("HD-1080p", MediaKind::Movie);
        movie_prof.id = "movie:hd1080".into();
        movie_prof.name = "HD-1080p".into();
        movie_prof.min_format_score = 100;
        upsert_canonical_quality_profile(
            &db,
            &CanonicalQualityProfileRow {
                id: movie_prof.id.clone(),
                name: movie_prof.name.clone(),
                kind: MediaKind::Movie,
                source_app: None,
                profile: movie_prof,
                trash_id: None,
                score_set: None,
                managed_by: "user".into(),
                updated_at: Utc::now(),
            },
        )
        .await?;
        let movie_err = mgr
            .review_manual_grab(
                &movie_item.id,
                &ReleaseCandidate {
                    title: "Force.Test.Film.2025.1080p.WEB-DL-GRP".into(),
                    tmdb_id: Some(777001),
                    tvdb_id: None,
                    categories: vec![2040],
                    ..below_min_score
                },
                None,
                Vec::new(),
                true,
            )
            .await
            .expect_err("force=true must refuse Movie CustomFormatMinimumScore");
        assert!(movie_err.to_string().contains("minimum"), "{movie_err}");

        Ok(())
    }

    #[tokio::test]
    async fn w08_music_and_book_delayed_delivery_holds_and_rechecks_on_maturation() -> Result<()> {
        use monarr_core::CatalogNodeKind;

        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("catalog_delay.db");
        let vault = SecretVault::from_raw_key([41; 32]);
        let now = Utc::now();
        let pub_date = (now - chrono::Duration::minutes(10)).to_rfc2822();
        let hash_music = "55".repeat(20);
        let hash_book = "66".repeat(20);
        let feed = std::sync::Arc::new(std::sync::Mutex::new(format!(
            r#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
                <item>
                    <title>Tagged Artist Neon Dawn English FLAC-GOOD</title>
                    <guid>mus-1</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{hash_music}</link>
                    <enclosure url="magnet:?xt=urn:btih:{hash_music}" length="300000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="15"/>
                </item>
                <item>
                    <title>Solar Almanac First Edition English EPUB</title>
                    <guid>bk-1</guid><pubDate>{pub_date}</pubDate>
                    <link>magnet:?xt=urn:btih:{hash_book}</link>
                    <enclosure url="magnet:?xt=urn:btih:{hash_book}" length="4000000" type="application/x-bittorrent" />
                    <torznab:attr name="seeders" value="15"/>
                </item>
            </channel></rss>"#
        )));
        let (url, server) = spawn_torznab_feed(feed.clone()).await;
        let backend = std::sync::Arc::new(DelayTestBackend::new(dir.path().join("downloads")));
        let router = TransferRouter::new(ExternalClientsConfig::default());
        router.register_backend(backend.clone()).await;

        let db = Database::open(&db_path)?;
        let events = EventBus::default();
        let idx = IndexerConfig {
            id: "idx-cat".into(),
            name: "CatalogIdx".into(),
            kind: IndexerKind::Torznab,
            url: url.clone(),
            api_key: Some(monarr_core::SecretString::new("cat-key")),
            enabled: true,
            requests_per_minute: 60,
            burst: 10,
            priority: 1,
            categories: vec![3000, 7000],
            hunt_enabled: true,
            ignore_env_proxy: Some(true),
            ..Default::default()
        };
        let music_item = CatalogItem {
            id: "w08-mus".into(),
            kind: MediaKind::Music,
            title: "Tagged Artist".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "lossless-flac".into(),
            root_path: dir.path().join("music"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let book_item = CatalogItem {
            id: "w08-bk".into(),
            kind: MediaKind::Book,
            title: "Solar Almanac".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("books"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({"language": "English"}),
            created_at: now,
            updated_at: now,
        };
        std::fs::create_dir_all(&music_item.root_path)?;
        std::fs::create_dir_all(&book_item.root_path)?;
        db.upsert_catalog_item(&music_item).await?;
        db.upsert_catalog_item(&book_item).await?;
        db.upsert_catalog_nodes_batch(&[
            CatalogNode {
                id: "w08-mus:tr".into(),
                catalog_item_id: music_item.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Track,
                index_number: Some(1),
                secondary_index: None,
                title: "Neon Dawn".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            },
            CatalogNode {
                id: "w08-bk:ed".into(),
                catalog_item_id: book_item.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Edition,
                index_number: Some(1),
                secondary_index: None,
                title: "First Edition".into(),
                monitored: true,
                air_or_release_at: None,
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: serde_json::json!({"language": "en"}),
                created_at: now,
                updated_at: now,
            },
        ])
        .await?;

        for kind in [MediaKind::Music, MediaKind::Book] {
            db.upsert_delay_profile(&monarr_db::DelayProfileRow {
                id: format!("dp:{}:delay", kind.as_str()),
                name: "Delay 60".into(),
                kind,
                order_index: 0,
                profile_json: serde_json::json!(DelayProfile {
                    id: format!("dp:{}:delay", kind.as_str()),
                    name: "Delay 60".into(),
                    kind,
                    enable_usenet: true,
                    enable_torrent: true,
                    preferred_protocol: "usenet".into(),
                    usenet_delay_mins: 0,
                    torrent_delay_mins: 60,
                    order: 0,
                    bypass_if_highest_quality: false,
                    bypass_if_above_custom_format_score: false,
                    minimum_custom_format_score: 0,
                    tags: Vec::new(),
                }),
                updated_at: now,
            })
            .await?;
        }

        let cfg = MediaConfig {
            music_root: music_item.root_path.clone(),
            music_automation_enabled: true,
            music_automation_dry_run: false,
            music_download_category: "music".into(),
            music_canary_item_ids: vec![music_item.id.clone()],
            book_root: book_item.root_path.clone(),
            reader_automation: monarr_core::config::ReaderAutomationConfig {
                book: monarr_core::config::ReaderDomainAutomationConfig {
                    enabled: true,
                    dry_run: false,
                    download_category: "books".into(),
                    canary_item_ids: vec![book_item.id.clone()],
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Copy,
            db.clone(),
            StorageEngine::new(db.clone()),
            IndexerHub::from_configs(&[idx], db.clone(), events.clone())?,
            router.clone(),
            events,
        );
        mgr.set_pending_release_vault(vault.clone());

        let cancel = CancellationToken::new();
        mgr.run_music_missing_cycle(&cancel).await?;
        mgr.run_catalog_missing_cycle(MediaKind::Book, &cancel)
            .await?;
        assert_eq!(backend.transfers.lock().unwrap().len(), 0);
        assert!(db.get_kv("rss.pending.v1.music").await?.is_some());
        assert!(db.get_kv("rss.pending.v1.book").await?.is_some());

        // Clear RSS feed so only held encrypted pending rows remain, then age both rows past due.
        *feed.lock().unwrap() = "<rss><channel></channel></rss>".into();
        age_all_pending_rows(
            &db,
            &vault,
            "rss.pending.v1.music",
            chrono::Duration::hours(2),
        )
        .await?;
        age_all_pending_rows(
            &db,
            &vault,
            "rss.pending.v1.book",
            chrono::Duration::hours(2),
        )
        .await?;

        // Blocklist music hash right before maturation so delayed music candidate MUST be rejected!
        db.insert_blocklist_entry(&monarr_db::BlocklistEntryRow {
            id: "w08-bl-music".into(),
            catalog_item_id: Some(music_item.id.clone()),
            node_ids: vec!["w08-mus:tr".into()],
            source_title: "Tagged Artist Neon Dawn English FLAC-GOOD".into(),
            info_hash: Some(hash_music.clone()),
            protocol: "torrent".into(),
            indexer: Some("idx-cat".into()),
            quality_json: serde_json::json!({}),
            languages_json: serde_json::json!([]),
            message: Some("w08 blocklist".into()),
            created_at: Utc::now(),
        })
        .await?;

        mgr.run_music_missing_cycle(&cancel).await?;
        mgr.run_catalog_missing_cycle(MediaKind::Book, &cancel)
            .await?;

        let subs = backend.transfers.lock().unwrap().clone();
        assert_eq!(
            subs.len(),
            1,
            "only un-blocklisted book should dispatch: {subs:?}"
        );
        assert!(subs[0].category.as_deref().is_some_and(|c| c == "books"));

        server.abort();
        Ok(())
    }
}
