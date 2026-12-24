//! One title per review, one receipt per action. No client-supplied paths,
//! keeper IDs, policy overrides or batch wildcards.
use super::*;
use chrono::{DateTime, Utc};
use monarr_core::{compute_policy_digest, BatchReviewReceipt, ReviewReceiptStore, ReviewScopeKind};
use monarr_guardian::StoragePolicy;

const SCOPE: ReviewScopeKind = ReviewScopeKind::LibraryDuplicates;

#[derive(serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Review {
        item_id: String,
        #[serde(default)]
        page: usize,
    },
    Move {
        item_id: String,
        file_id: String,
        review_digest: String,
    },
    Restore {
        item_id: String,
        file_id: String,
        review_digest: String,
    },
    Delete {
        item_id: String,
        file_id: String,
        review_digest: String,
        confirm_permanent: bool,
    },
}

fn stale() -> MonarrError {
    MonarrError::Policy("The file or its protection changed. New preview required.".into())
}

impl Video {
    fn description(&self) -> Value {
        json!({"id":self.id,"path":self.path,"bytes":self.bytes,"resolution":resolution(self.px)})
    }
}

struct Pair<'a> {
    old: &'a Video,
    keep: &'a Video,
    identical: bool,
}

impl<'a> Pair<'a> {
    fn choose(files: &[&'a Video]) -> std::result::Result<Self, &'static str> {
        let [a, b] = *files else {
            return Err("More than two files or shared paths. Compare all copies manually.");
        };
        if a.edition.is_some() || a.episode.as_deref().is_some_and(|e| e.starts_with("S00")) {
            return Err("Special episodes and named editions are protected.");
        }
        if files
            .iter()
            .any(|f| !f.counted || !f.exact || f.superseded || f.bytes == 0 || !f.monitored)
        {
            return Err("Shared, unmonitored or superseded files are protected.");
        }
        if a.px == 0 || b.px == 0 {
            return Err("The resolution of at least one file is unknown.");
        }
        let identical =
            a.checksum.is_some() && a.checksum == b.checksum && a.bytes == b.bytes && a.px == b.px;
        let (old, keep) = if identical {
            // Prefer a transfer-backed keeper. Otherwise keep the first file
            // in stable catalog order and show both full paths.
            if b.episode_reference || (b.hash.is_some() && !a.episode_reference) {
                (a, b)
            } else {
                (b, a)
            }
        } else if a.replacement.as_ref() == Some(&b.id) {
            (a, b)
        } else if b.replacement.as_ref() == Some(&a.id) {
            (b, a)
        } else if a.px == b.px {
            return Err(
                "Same resolution, but no matching checksums. These may be different versions.",
            );
        } else {
            return Err("Neither copy matches your saved resolution target.");
        };
        if old.episode_reference {
            return Err("The episode still points to this file. Verify the replacement in Storage & seeding.");
        }
        if old.hash.is_some() {
            return Err("Linked to a torrent. Check its obligations in Storage & seeding.");
        }
        if files.iter().any(|f| f.checksum.is_none()) {
            return Err("A recorded checksum is missing. Monarr cannot verify both copies.");
        }
        if files.iter().any(|f| !f.has_languages) {
            return Err("Missing language details. Monarr cannot compare the audio tracks.");
        }
        Ok(Self {
            old,
            keep,
            identical,
        })
    }
}

fn groups(files: &[Video]) -> Vec<Vec<&Video>> {
    let mut map = BTreeMap::new();
    for f in files.iter().filter(|f| f.duplicate) {
        map.entry((&f.episode, &f.node, &f.edition))
            .or_insert_with(Vec::new)
            .push(f);
    }
    map.into_values().collect()
}

enum Operation<'a> {
    Move(&'a Video),
    Restore,
    Delete(&'a Video),
}

struct Plan<'a> {
    file: &'a Video,
    operation: Operation<'a>,
    fingerprint: String,
}

impl Plan<'_> {
    fn action(&self) -> &'static str {
        match self.operation {
            Operation::Move(_) => "move",
            Operation::Restore => "restore",
            Operation::Delete(_) => "delete",
        }
    }

    fn keeper(&self) -> Option<Value> {
        match self.operation {
            Operation::Move(keep) | Operation::Delete(keep) => Some(keep.description()),
            Operation::Restore => None,
        }
    }

    // A new review of an unchanged pair must not reauthorize an old token.
    fn digest(&self, policy: &StoragePolicy, issued: DateTime<Utc>) -> String {
        compute_policy_digest(
            &json!([
                "library.duplicates.v1",
                self.action(),
                issued,
                policy,
                self.fingerprint,
                self.file.item,
                self.file.title,
                self.file.node,
                self.file.episode,
                self.file.edition,
                self.file.description(),
                self.keeper()
            ])
            .to_string(),
            None,
        )
    }

    fn issue(&self, store: &ReviewReceiptStore, principal: &str, policy: &StoragePolicy) -> String {
        let now = Utc::now();
        let receipt = BatchReviewReceipt::from_decisions_for_principal(
            &self.digest(policy, now),
            principal,
            &[],
            now,
            900,
        );
        store.issue(SCOPE, principal, receipt, now).review_digest
    }

    fn consume(
        &self,
        store: &ReviewReceiptStore,
        principal: &str,
        policy: &StoragePolicy,
        token: &str,
    ) -> Result<()> {
        let current = store.peek_for_apply(SCOPE, principal, token, Utc::now())?;
        let digest = self.digest(policy, current.reviewed_at);
        store.validate_and_consume(
            SCOPE,
            principal,
            token,
            &current.policy_digest,
            &[],
            &digest,
            Utc::now(),
        )?;
        Ok(())
    }
}

impl MonarrRuntime {
    // Rebuild this plan on apply. A restore receipt can never authorize
    // deletion, even for the same file and the same user.
    async fn deletion_plan<'a>(
        &self,
        file: &'a Video,
        files: &'a [Video],
    ) -> Result<Option<Plan<'a>>> {
        if file.recovery_state.as_deref() != Some("recycled")
            || !file.superseded
            || !file.has_keeper_proof
        {
            return Ok(None);
        }
        let Some((id, fingerprint)) = self.guardian.delete_duplicate_review(&file.id).await? else {
            return Ok(None);
        };
        let keep = files.iter().find(|f| {
            f.id == id
                && f.id != file.id
                && f.item == file.item
                && f.node == file.node
                && f.edition == file.edition
                && f.recovery_at.is_none()
                && !f.superseded
                && f.monitored
                && f.exact
                && f.counted
        });
        Ok(keep.map(|k| Plan {
            file,
            operation: Operation::Delete(k),
            fingerprint,
        }))
    }

    async fn duplicate_hold(
        &self,
        kind: MediaKind,
        policy: &StoragePolicy,
    ) -> Option<&'static str> {
        if let Some(hold) = self.library_hold(kind, policy).await {
            return Some(hold);
        }
        self.guardian
            .playback_hold()
            .is_none_or(|check| check())
            .then_some("Playback is active or cannot be checked. Try again when playback is idle.")
    }

    /// Everything that blocks a reviewed change except playback, which passes.
    pub(super) async fn library_hold(
        &self,
        kind: MediaKind,
        policy: &StoragePolicy,
    ) -> Option<&'static str> {
        let config = self.guardian.config();
        if self
            .config
            .read()
            .await
            .general
            .mutation_policy()
            .ensure_allowed(kind, "library_duplicates")
            .is_err()
        {
            Some("Changes to this library are locked.")
        } else if !self.registry.is_enabled_sync(ModuleId::Guardian) {
            Some("Guardian is off. File ownership cannot be verified.")
        } else if config.dry_run || config.lock_dry_run {
            Some("Guardian is in dry run. You can compare files only.")
        } else if !config.enforce_hnr
            || !config.automation_enabled
            || !self.guardian.storage_recycling_allowed(policy)
        {
            Some("Guardian has locked cleanup. Check withdrawal and tracker protections.")
        } else if !self.registry.is_enabled_sync(ModuleId::BtExternal)
            || self.transfers.qbit_backends().await.is_empty()
        {
            Some("No connected qBittorrent client. Monarr cannot rule out active transfers.")
        } else {
            None
        }
    }

    async fn duplicate_preview(
        &self,
        principal: &str,
        policy: &StoragePolicy,
        files: &[Video],
        hold: Option<&str>,
        page: usize,
    ) -> Result<Value> {
        // Keep one episode together and issue at most two receipts per row.
        // Without paging a long series can evict its own first approvals.
        const PAGE_SIZE: usize = 64;
        let mut entries = groups(files);
        entries.extend(
            files
                .iter()
                .filter(|f| f.recovery_at.is_some())
                .map(|f| vec![f]),
        );
        entries.sort_by_key(|g| &g[0].episode);
        let pages = entries.len().div_ceil(PAGE_SIZE).max(1);
        let page = page.min(pages - 1);
        let entries = &entries[page * PAGE_SIZE..entries.len().min((page + 1) * PAGE_SIZE)];
        let store = &self.transfers.review_store;
        let mut rows = Vec::new();
        for group in entries.iter().filter(|g| g[0].recovery_at.is_none()) {
            let mut row = json!({"episode":group[0].episode,"edition":group[0].edition,
                "files":group.iter().map(|f|f.description()).collect::<Vec<_>>(),
                "reason":"","lower_resolution":false});
            match Pair::choose(group) {
                Err(reason) => row["reason"] = json!(reason),
                Ok(pair) => {
                    row["keep_id"] = json!(pair.keep.id);
                    row["move_id"] = json!(pair.old.id);
                    row["match_kind"] = json!(if pair.identical {
                        "identical"
                    } else {
                        "target"
                    });
                    row["lower_resolution"] = json!(pair.old.px > pair.keep.px);
                    if let Some(reason) = hold {
                        row["reason"] = json!(reason);
                    } else if let Some(fingerprint) = self
                        .guardian
                        .local_duplicate_review(&pair.old.id, &pair.keep.id)
                        .await?
                    {
                        let plan = Plan {
                            file: pair.old,
                            operation: Operation::Move(pair.keep),
                            fingerprint,
                        };
                        row["review_digest"] = json!(plan.issue(store, principal, policy));
                    } else {
                        row["reason"]=json!("Cannot verify a standalone pair. Check the import record, episode match, ownership, hard links and sidecar files.");
                    }
                }
            }
            rows.push(row);
        }
        let mut recycled = Vec::new();
        for file in entries
            .iter()
            .map(|g| g[0])
            .filter(|f| f.recovery_at.is_some())
        {
            let mut row = json!({"episode":file.episode,"file":file.description(),"at":file.recovery_at,
                "reason":"","delete_reason":""});
            if let Some(reason) = hold {
                row["reason"] = json!(reason);
                row["delete_reason"] = json!(reason);
            } else if let Some(fingerprint) =
                self.guardian.restore_duplicate_review(&file.id).await?
            {
                let plan = Plan {
                    file,
                    operation: Operation::Restore,
                    fingerprint,
                };
                row["review_digest"] = json!(plan.issue(store, principal, policy));
            } else {
                row["reason"] = json!(
                    "Restore blocked. Check the original path and recovery entry for changes."
                );
            }
            if file.recovery_state.as_deref() == Some("delete_pending") {
                row["delete_reason"] = json!("Deletion was interrupted. The result is unknown. Check recovery before making further changes.");
            } else if hold.is_none() {
                if let Some(plan) = self.deletion_plan(file, files).await? {
                    row["keep"] = json!(plan.keeper());
                    row["lower_resolution"] =
                        json!(matches!(plan.operation, Operation::Delete(k) if file.px > k.px));
                    row["delete_digest"] = json!(plan.issue(store, principal, policy));
                } else if !file.has_keeper_proof && row["review_digest"].is_string() {
                    row["delete_reason"] = json!("This older entry lacks a record of the kept copy. Restore it and review the pair again before deleting.");
                } else {
                    row["delete_reason"] = json!("Deletion blocked. Monarr can’t verify the recovery file and the copy to keep.");
                }
            }
            recycled.push(row);
        }
        Ok(
            json!({"item_id":files[0].item,"title":files[0].title,"target_resolution":policy.target_resolution,
            "page":page,"pages":pages,"groups":rows,"recycled":recycled}),
        )
    }

    pub(in crate::runtime) async fn review_duplicates(
        &self,
        principal: &str,
        request: Value,
    ) -> Result<Value> {
        let request: Request = serde_json::from_value(request).map_err(|_| {
            MonarrError::Parse(
                "Expected a title review or a single reviewed move, restore or deletion.".into(),
            )
        })?;
        let item = match &request {
            Request::Review { item_id, .. }
            | Request::Move { item_id, .. }
            | Request::Restore { item_id, .. }
            | Request::Delete {
                item_id,
                confirm_permanent: true,
                ..
            } => item_id,
            Request::Delete {
                confirm_permanent: false,
                ..
            } => {
                return Err(MonarrError::Parse(
                    "Permanent deletion requires explicit confirmation.".into(),
                ))
            }
        };
        let policy = StoragePolicy::load(&self.db).await?;
        let files = self
            .catalog_videos(policy.target_resolution, Some(item.clone()))
            .await?;
        let first = files.first().ok_or_else(|| {
            MonarrError::NotFound("No visible video files for this title.".into())
        })?;
        let hold = self.duplicate_hold(first.kind, &policy).await;
        let store = &self.transfers.review_store;
        let (file_id, token) = match &request {
            Request::Move {
                file_id,
                review_digest,
                ..
            }
            | Request::Restore {
                file_id,
                review_digest,
                ..
            }
            | Request::Delete {
                file_id,
                review_digest,
                ..
            } => (file_id, review_digest),
            Request::Review { page, .. } => {
                return self
                    .duplicate_preview(principal, &policy, &files, hold, *page)
                    .await
            }
        };
        store.peek_for_apply(SCOPE, principal, token, Utc::now())?;
        if hold.is_some() {
            return Err(stale());
        }
        self.gate(ModuleId::Guardian)?;
        self.gate(ModuleId::BtExternal)?;
        self.gate_media_kind(Some(first.kind))?;
        let plan = if matches!(request, Request::Restore { .. } | Request::Delete { .. }) {
            let file = files
                .iter()
                .find(|f| &f.id == file_id && f.recovery_at.is_some())
                .ok_or_else(stale)?;
            if matches!(request, Request::Delete { .. }) {
                self.deletion_plan(file, &files).await?.ok_or_else(stale)?
            } else {
                let fingerprint = self
                    .guardian
                    .restore_duplicate_review(file_id)
                    .await?
                    .ok_or_else(stale)?;
                Plan {
                    file,
                    operation: Operation::Restore,
                    fingerprint,
                }
            }
        } else {
            let pair = groups(&files)
                .iter()
                .filter_map(|g| Pair::choose(g).ok())
                .find(|p| &p.old.id == file_id)
                .ok_or_else(stale)?;
            let fingerprint = self
                .guardian
                .local_duplicate_review(file_id, &pair.keep.id)
                .await?
                .ok_or_else(stale)?;
            Plan {
                file: pair.old,
                operation: Operation::Move(pair.keep),
                fingerprint,
            }
        };
        plan.consume(store, principal, &policy, token)?;
        self.ensure_mutations_allowed_for_kind(first.kind, "library_duplicates")
            .await?;
        let completed = match plan.operation {
            Operation::Move(keep) => {
                let bin = self.config.read().await.media.ffprobe_bin.clone();
                self.guardian
                    .recycle_duplicate(
                        &policy,
                        file_id,
                        &keep.id,
                        Path::new(&bin),
                        &plan.fingerprint,
                    )
                    .await?
            }
            Operation::Delete(_) => {
                let bin = self.config.read().await.media.ffprobe_bin.clone();
                self.guardian
                    .delete_duplicate(&policy, file_id, Path::new(&bin), &plan.fingerprint)
                    .await?
            }
            Operation::Restore => {
                self.guardian
                    .restore_duplicate(&policy, file_id, &plan.fingerprint)
                    .await?
            }
        };
        let mut response =
            json!({"action":plan.action(),"item_id":item,"file_id":file_id,"completed":completed});
        if matches!(plan.operation, Operation::Delete(_)) {
            response["deleted_bytes"] = json!(if completed { plan.file.bytes } else { 0 });
        }
        Ok(response)
    }
}

#[cfg(all(test, unix, feature = "media-tv"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn duplicate_reviews_isolate_episodes_and_reject_replay_and_drift() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.path().to_owned();
        cfg.general.db_path = Some(tmp.path().join("test.db"));
        cfg.modules.media_tv = true;
        cfg.modules.bt_external = false;
        let rt = MonarrRuntime::build_for_inspection(cfg).await?;
        rt.db.with_conn(|c| c.execute_batch(r#"
            INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at) VALUES
                ('tv','tv','Example','/tv','1','1');
            INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,secondary_index,title,created_at,updated_at)
                VALUES ('ep','tv','episode',1,3,'Three','1','1');
            INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,imported_at,quality_label) VALUES
              ('a','tv','/tv/a.mkv',10,1,1,'2020-01-01','720p'),
              ('b','tv','/tv/b.mkv',20,1,2,'2020-01-01','1080p');
            INSERT INTO media_file_details(media_file_id,node_ids_json,languages_json,updated_at)
                VALUES ('a','["ep"]','["English"]','1'),('b','["ep"]','["English"]','1');
            INSERT INTO media_file_revisions(media_file_id,sha256,stat_token) VALUES
                ('a',zeroblob(32),'a'),('b',randomblob(32),'b');
        "#).map_err(db_err)).await?;
        let review = json!({"item_id":"tv","action":"review"});
        let v = rt.library_duplicates("A", review.clone()).await?;
        let row = &v["groups"][0];
        assert_eq!(row["episode"], "S01E03");
        assert_eq!(row["keep_id"], "a");
        assert_eq!(row["lower_resolution"], true);
        assert!(row["review_digest"].is_null());
        assert!(!row["reason"].as_str().unwrap().is_empty());
        for invalid in [
            json!({"action":"move","item_id":"tv","file_id":"b"}),
            json!({"action":"review","item_id":"tv","permanent_delete":true}),
            json!({"action":"move","item_id":"tv","file_id":"b","review_digest":"invalid"}),
            json!({"action":"delete","item_id":"tv","file_id":"b","review_digest":"invalid","confirm_permanent":true}),
        ] {
            assert!(rt.library_duplicates("A", invalid).await.is_err());
        }
        for invalid in [
            json!({"action":"delete","item_id":"tv","file_id":"b","review_digest":"token"}),
            json!({"confirm_permanent":false,"action":"delete","item_id":"tv","file_id":"b","review_digest":"token"}),
            json!({"confirm_permanent":true,"action":"delete","item_id":"tv","file_id":"b","review_digest":"token","path":"/tv/b.mkv"}),
        ] {
            assert!(matches!(
                rt.library_duplicates("A", invalid).await,
                Err(MonarrError::Parse(_))
            ));
        }
        let policy = StoragePolicy::default();
        let mut files = rt
            .catalog_videos(policy.target_resolution, Some("tv".into()))
            .await?;
        let store = &rt.transfers.review_store;
        {
            let pair = Pair::choose(&groups(&files)[0]).unwrap();
            let mut plan = Plan {
                file: pair.old,
                operation: Operation::Move(pair.keep),
                fingerprint: "both files".into(),
            };
            let issue = || plan.issue(store, "A", &policy);
            let token = issue();
            assert!(plan.consume(store, "B", &policy, &token).is_err());
            plan.consume(store, "A", &policy, &token)?;
            let changed = issue();
            assert!(plan.consume(store, "A", &policy, &token).is_err());
            let switched = issue();
            plan.operation = Operation::Restore;
            assert!(plan.consume(store, "A", &policy, &switched).is_err());
            let restore = plan.issue(store, "A", &policy);
            plan.operation = Operation::Delete(pair.keep);
            assert!(plan.consume(store, "A", &policy, &restore).is_err());
            assert!(plan.consume(store, "A", &policy, &switched).is_err());
            let purge = plan.issue(store, "A", &policy);
            assert!(plan.consume(store, "B", &policy, &purge).is_err());
            plan.consume(store, "A", &policy, &purge)?;
            assert!(plan.consume(store, "A", &policy, &purge).is_err());
            plan.operation = Operation::Move(pair.keep);
            plan.fingerprint.push('!');
            assert!(plan.consume(store, "A", &policy, &changed).is_err());
        }
        files[1].px = 720;
        files[1].replacement = None;
        assert!(Pair::choose(&groups(&files)[0]).is_err());
        files[1].checksum = files[0].checksum.clone();
        files[1].bytes = files[0].bytes;
        assert!(Pair::choose(&groups(&files)[0]).unwrap().identical);
        files[0].hash = Some("seed-a".into());
        files[1].hash = Some("seed-b".into());
        assert!(Pair::choose(&groups(&files)[0]).is_err());
        rt.db
            .with_conn(|c| {
                c.execute("UPDATE media_files SET superseded=1 WHERE id='b'", [])
                    .map_err(db_err)
            })
            .await?;
        rt.db
            .set_kv(
                "library.duplicates.v1.b",
                &json!({"state":"recycled","item_id":"tv","at":"today"}),
            )
            .await?;
        for scope in [Inventory::Full, Inventory::Replaced] {
            assert!(!rt
                .video_inventory(scope, policy.target_resolution)
                .await?
                .iter()
                .any(|f| f.id == "b"));
        }
        let q = rt.library_quality().await?;
        assert_eq!(q["items"][0]["recycled_count"], 1);
        assert_eq!(q["items"][0]["duplicate_count"], 0);
        assert_eq!(q["items"][0]["resolution"], "720p");
        let v = rt.library_duplicates("A", review.clone()).await?;
        assert_eq!(v["groups"], json!([]));
        assert_eq!(v["recycled"][0]["file"]["id"], "b");
        assert!(v["recycled"][0]["review_digest"].is_null());
        assert!(v["recycled"][0]["delete_digest"].is_null());
        for state in ["delete_pending", "deleted"] {
            rt.db
                .set_kv(
                    "library.duplicates.v1.b",
                    &json!({"state":state,"item_id":"tv","at":"today"}),
                )
                .await?;
            let v = rt.library_duplicates("A", review.clone()).await?;
            let q = rt.library_quality().await?;
            if state == "delete_pending" {
                assert_eq!(q["items"][0]["recycled_count"], 1);
                assert!(v["recycled"][0]["delete_digest"].is_null());
                assert!(v["recycled"][0]["delete_reason"]
                    .as_str()
                    .unwrap()
                    .contains("interrupted"));
            } else {
                assert_eq!(q["items"][0]["recycled_count"], 0);
                assert_eq!(v["recycled"], json!([]));
            }
        }
        // Large recovery lists must not exhaust the shared receipt store,
        // and a disappearing last page must fall back to the last live one.
        rt.db.with_conn(|c| c.execute_batch(r#"
            WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i < 65)
            INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,imported_at,quality_label,superseded)
            SELECT printf('r%02d',i),'tv','/tv/'||i||'.mkv',20,1,i+10,'2020-01-01','1080p',1 FROM seq;
            INSERT INTO kv_settings(key,value_json,updated_at)
            SELECT 'library.duplicates.v1.'||id,json_object('state','recycled','item_id','tv','at','today'),'1'
            FROM media_files WHERE id LIKE 'r%';
        "#).map_err(db_err)).await?;
        let first = rt.library_duplicates("A", review.clone()).await?;
        assert_eq!(first["pages"], 2);
        assert_eq!(first["recycled"].as_array().unwrap().len(), 64);
        let last = rt
            .library_duplicates("A", json!({"action":"review","item_id":"tv","page":99}))
            .await?;
        assert_eq!(last["page"], 1);
        assert_eq!(last["recycled"].as_array().unwrap().len(), 1);
        assert_eq!(last["recycled"][0]["file"]["id"], "r65");
        Ok(())
    }
}
