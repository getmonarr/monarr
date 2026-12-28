//! Reconcile an approved deletion that did not commit. No code in this module
//! can unlink, move a file, stop a transfer or replay the original request.
use super::*;

pub(super) const UNKNOWN: &str =
    "A previous deletion was interrupted. Check the files in Duplicate cleanup before trying again.";

type Directory = (u64, u64);

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Evidence {
    catalog: String,
    root: Directory,
    source: Directory,
    kept_parent: Directory,
    kept_path: PathBuf,
    kept: FileIdentity,
    download_parent: Option<Directory>,
    subtitle_files: Vec<FileIdentity>,
}

fn directory_of(path: &Path) -> Result<Directory> {
    StorageEngine::reviewed_directory(path.parent().ok_or_else(held)?)
}

fn revision(pair: &LocalPair) -> String {
    monarr_core::compute_policy_digest(&json!(pair).to_string(), None)
}

#[derive(PartialEq, Debug)]
struct Observation {
    original: bool,
    download: bool,
    subtitles: Vec<bool>,
}

/// Only report the check that stopped. Raw I/O and database errors may
/// contain private paths or credentials, and clients need a stable next step.
#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Check {
    Receipt,
    Catalog,
    Download,
    Permission,
    Playback,
    Paths,
    Replacement,
    Original,
    Commit,
}

impl Evidence {
    pub(super) fn capture(
        pair: &LocalPair,
        files: &[FileIdentity; 2],
        released: Option<&Released>,
        subs: &Subtitles,
        subtitle_files: &[FileIdentity],
    ) -> Result<Self> {
        let evidence = Self {
            catalog: revision(pair),
            root: StorageEngine::reviewed_directory(&pair.root)?,
            source: directory_of(&pair.original)?,
            kept_parent: directory_of(&pair.kept)?,
            kept_path: pair.kept.clone(),
            kept: files[1].clone(),
            download_parent: released.map(|r| directory_of(&r.download)).transpose()?,
            subtitle_files: subtitle_files.to_vec(),
        };
        let observed = evidence.observe(pair, &files[0], released, subs)?;
        if !observed.original
            || observed.download != released.is_some()
            || observed.subtitles.contains(&false)
        {
            return Err(held());
        }
        Ok(evidence)
    }

    fn observe(
        &self,
        p: &LocalPair,
        original: &FileIdentity,
        released: Option<&Released>,
        subs: &Subtitles,
    ) -> Result<Observation> {
        if self.catalog != revision(p)
            || self.kept_path != p.kept
            || !p.original.starts_with(&p.root)
            || !p.kept.starts_with(&p.root)
            || self.root != StorageEngine::reviewed_directory(&p.root)?
            || self.subtitle_files.len() != subs.own.len()
            || StorageEngine::reviewed_name(&p.kept, self.kept_parent)?.as_ref() != Some(&self.kept)
            || p.mapping != [original, &self.kept].map(|id| (id.dev, id.ino, id.size_bytes))
        {
            return Err(held());
        }
        let download = match (released, self.download_parent) {
            (Some(r), Some(dir))
                if r.library == p.original && r.identity == *original && original.nlink == 2 =>
            {
                match StorageEngine::reviewed_name(&r.download, dir)? {
                    Some(id) if id == *original => true,
                    None => false,
                    _ => return Err(held()),
                }
            }
            (None, None) if original.nlink == 1 => false,
            _ => return Err(held()),
        };
        // For a released hardlink the download is removed first. A crash
        // between unlinks leaves the same original with a single link.
        let mut expected = original.clone();
        expected.nlink = if download { 2 } else { 1 };
        let present = match StorageEngine::reviewed_name(&p.original, self.source)? {
            Some(id) if id == expected => true,
            None if !download => false,
            _ => return Err(held()),
        };
        let mut subtitles = Vec::with_capacity(subs.own.len());
        for (s, expected) in subs.own.iter().zip(&self.subtitle_files) {
            if s.path.parent() != p.original.parent() {
                return Err(held());
            }
            subtitles.push(match StorageEngine::reviewed_name(&s.path, self.source)? {
                Some(id) if id == *expected => true,
                None if !present => false,
                _ => return Err(held()),
            });
        }
        Ok(Observation {
            original: present,
            download,
            subtitles,
        })
    }
}

// Match migration 80. Every candidate checks only the unresolved set.
// Decode each record separately so a damaged entry cannot hide its neighbors.
// A null entry means we cannot even identify the pair. Never expose its data.
fn visit_unresolved(c: &Connection, mut stop: impl FnMut(&str, Value) -> bool) -> Result<bool> {
    let mut statement = c
        .prepare_cached(
            "SELECT key, value_json FROM kv_settings INDEXED BY idx_pending_reviewed_cleanup
             WHERE key GLOB 'library.storage.reviewed.v1.*'
               AND CASE WHEN json_valid(value_json)
                        THEN coalesce(json_extract(value_json, '$.state') IN ('deleted', 'retained'), 0)
                        ELSE 0 END = 0
             ORDER BY updated_at, key",
        )
        .map_err(db_error)?;
    let mut rows = statement.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let key: String = row.get(0).map_err(db_error)?;
        let receipt = row
            .get_ref(1)
            .map_err(db_error)?
            .as_str()
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .filter(|v| {
                let Some(old) = v["old"].as_str() else {
                    return false;
                };
                v["state"] == "pending"
                    && !old.trim().is_empty()
                    && key.strip_prefix(DELETED) == Some(old)
                    && v["replacement"]
                        .as_str()
                        .is_some_and(|new| !new.trim().is_empty() && new != old)
            })
            .unwrap_or(Value::Null);
        if stop(&key, receipt) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Reuse the protected IDs for one review batch on the same connection.
/// Committing a deletion always reads the current holds again in begin().
#[derive(Default)]
pub(super) struct Holds {
    unidentified: bool,
    files: std::collections::HashSet<String>,
}

impl Holds {
    pub(super) fn load(c: &Connection) -> Result<Self> {
        let mut holds = Self::default();
        holds.unidentified = visit_unresolved(c, |_, receipt| {
            let (Some(old), Some(kept)) =
                (receipt["old"].as_str(), receipt["replacement"].as_str())
            else {
                return true;
            };
            holds.files.insert(old.to_owned());
            holds.files.insert(kept.to_owned());
            false
        })?;
        Ok(holds)
    }

    pub(super) fn protects(&self, old: &str, new: &str) -> bool {
        self.unidentified || self.files.contains(old) || self.files.contains(new)
    }
}

pub(in crate::withdrawal::local) fn pending(c: &Connection, old: &str, new: &str) -> Result<bool> {
    Ok(Holds::load(c)?.protects(old, new))
}

pub(super) async fn begin(db: &Database, mut receipt: Value) -> Result<Value> {
    db.with_conn(move |c| {
        let tx = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let old = receipt["old"].as_str().ok_or_else(held)?;
        let new = receipt["replacement"].as_str().ok_or_else(held)?;
        if pending(&tx, old, new)? {
            return Err(MonarrError::Policy(UNKNOWN.into()));
        }
        let key = format!("{DELETED}{old}");
        let id: String = tx
            .query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))
            .map_err(db_error)?;
        receipt["operation"] = json!(id);
        Database::set_kv_tx(&tx, &key, &receipt)?;
        tx.commit().map_err(db_error)?;
        Ok(receipt)
    })
    .await
}

fn read(c: &Connection, key: &str) -> Result<Option<Value>> {
    let raw = c
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key=?1",
            [key],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(db_error)?;
    raw.map(|v| serde_json::from_str(&v).map_err(|_| held()))
        .transpose()
}

pub(super) fn require_current(c: &Connection, key: &str, receipt: &Value) -> Result<()> {
    if receipt["state"] != "pending" || read(c, key)?.as_ref() != Some(receipt) {
        return Err(held());
    }
    Ok(())
}

impl GuardianEngine {
    async fn interrupted_reviews(&self) -> Result<Vec<(String, Value)>> {
        self.db
            .with_conn_background(|c| {
                let mut reviews = Vec::new();
                visit_unresolved(c, |key, value| {
                    reviews.push((key.to_owned(), value));
                    false
                })?;
                Ok(reviews)
            })
            .await
    }

    /// A transient in-flight intent is not a problem. The caller suppresses
    /// this section while a job owns the cleanup slot.
    pub async fn interrupted_cleanup_files(&self) -> Result<Vec<Value>> {
        let mut files = Vec::new();
        for (_, receipt) in self.interrupted_reviews().await? {
            if receipt.is_null() {
                files.push(json!({"unreadable":true, "check":"receipt"}));
                continue;
            }
            let mut entry = json!({
                "id":receipt["old"], "keep_id":receipt["replacement"], "at":receipt["at"],
                "operation":receipt["operation"], "legacy":receipt["evidence"].is_null()
            });
            let paths = [
                &receipt["original"],
                &receipt["evidence"]["kept_path"],
                &receipt["download"],
            ];
            let check: Vec<_> = paths
                .iter()
                .filter_map(|v| v.as_str().map(Path::new))
                .collect();
            if StorageEngine::new(self.db.clone())
                .ensure_public_paths(&check)
                .await
                .is_ok()
            {
                entry["original"] = receipt["original"].clone();
                entry["keep_path"] = receipt["evidence"]["kept_path"].clone();
                entry["download"] = receipt["download"].clone();
            }
            files.push(entry);
        }
        Ok(files)
    }

    /// Safe to repeat after restart. Unknown or old-format attempts remain
    /// pending. An unrelated blocked episode must not stop other repairs.
    pub async fn reconcile_reviewed_cleanup(&self) -> Result<Value> {
        let mut repaired = 0;
        let mut retained = 0;
        let mut uncertain = 0;
        let mut leftovers = 0;
        let mut checks = std::collections::BTreeMap::new();
        let mut detached = std::collections::HashSet::new();
        let mut download_files = 0;
        for (key, receipt) in self.interrupted_reviews().await? {
            let operation = receipt["operation"].as_str().map(str::to_owned);
            let hash = receipt["hash"].as_str().map(str::to_owned);
            let mut stage = Check::Receipt;
            match self.reconcile_one_review(key, receipt, &mut stage).await {
                Ok(obs) => {
                    if let Some(hash) = hash {
                        detached.insert(hash);
                        download_files += usize::from(obs.download);
                    }
                    if obs.original {
                        retained += 1;
                    } else {
                        repaired += 1;
                        leftovers += obs.subtitles.iter().filter(|present| **present).count();
                    }
                }
                Err(_) => {
                    uncertain += 1;
                    if let Some(operation) = operation {
                        checks.insert(operation, stage);
                    }
                }
            }
        }
        Ok(json!({
            "repaired":repaired, "retained":retained, "uncertain":uncertain,
            "remaining_subtitles":leftovers, "detached_transfers":detached.len(),
            "remaining_download_files":download_files, "checks":checks
        }))
    }

    async fn reconcile_one_review(
        &self,
        key: String,
        receipt: Value,
        stage: &mut Check,
    ) -> Result<Observation> {
        let old = receipt["old"].as_str().ok_or_else(held)?.to_owned();
        let new = receipt["replacement"].as_str().ok_or_else(held)?.to_owned();
        if key != format!("{DELETED}{old}")
            || receipt["operation"].as_str().is_none_or(str::is_empty)
        {
            return Err(held());
        }
        let same = receipt["same_resolution"] == true;
        let evidence: Evidence =
            serde_json::from_value(receipt["evidence"].clone()).map_err(|_| held())?;
        let identity: FileIdentity =
            serde_json::from_value(receipt["identity"].clone()).map_err(|_| held())?;
        *stage = Check::Catalog;
        let (a, b) = (old.clone(), new.clone());
        let (p, subs, released) = self
            .db
            .with_conn_background(move |c| {
                let p = if same {
                    lookup_same_resolution_bound(c, &a, &b)?
                } else {
                    lookup_bound(c, &a, &b, Original::Reviewed)?
                }
                .ok_or_else(held)?;
                monarr_db::video_reservations::ensure_catalog_acquisition_allowed(c, &p.item)?;
                let release = read(c, &format!("{RELEASED}{a}"))?;
                Ok((p, subtitles::load(c, &a, &b)?, release))
            })
            .await?;
        *stage = Check::Download;
        let link: Option<Released> = if evidence.download_parent.is_some() {
            let r: Released =
                serde_json::from_value(released.clone().ok_or_else(held)?).map_err(|_| held())?;
            if receipt["download"] != json!(r.download)
                || receipt["hash"] != r.info_hash
                || !self
                    .download_roots
                    .iter()
                    .any(|root| r.download.starts_with(root))
            {
                return Err(held());
            }
            Some(r)
        } else if receipt["download"].is_null() && receipt["hash"].is_null() {
            None
        } else {
            return Err(held());
        };
        *stage = Check::Catalog;
        if json!(p.original) != receipt["original"] || json!(subs.own) != receipt["subtitles"] {
            return Err(held());
        }
        *stage = Check::Permission;
        let gate = self.scheduled_write_gate().ok_or_else(held)?;
        let policy = StoragePolicy::load(&self.db).await?;
        *stage = Check::Playback;
        if self.playback_hold().is_none_or(|check| check()) {
            return Err(held());
        }
        *stage = Check::Permission;
        self.check_recycle_authority(&gate, p.kind, &policy).await?;
        *stage = Check::Paths;
        let paths = [p.original.as_path(), &p.kept]
            .into_iter()
            .chain(link.iter().map(|r| r.download.as_path()))
            .chain(subs.own.iter().map(|s| s.path.as_path()))
            .collect::<Vec<_>>();
        StorageEngine::new(self.db.clone())
            .ensure_public_paths(&paths)
            .await?;
        let observed = evidence.observe(&p, &identity, link.as_ref(), &subs)?;
        *stage = Check::Replacement;
        let keeper = self.db.get_media_file(&new).await?.ok_or_else(held)?;
        if keeper.path != p.kept {
            return Err(held());
        }
        let rb = self
            .db
            .verify_kept_file_revision(&keeper, &p.kept_sha256)
            .await?;
        let saved = if observed.original {
            *stage = Check::Original;
            let source = self.db.get_media_file(&old).await?.ok_or_else(held)?;
            if source.path != p.original {
                return Err(held());
            }
            let ra = self
                .db
                .verify_kept_file_revision(&source, &p.original_digest)
                .await?;
            Some((source, ra))
        } else {
            None
        };

        // Keep the hash reads outside the lock. Locks, latest permissions,
        // receipt equality and the final descriptor checks fence the commit.
        *stage = Check::Permission;
        let _audit = self.audit_lock.lock().await;
        let _permit =
            ScheduledWritePermit::acquire(Some(gate.as_ref()), "library_storage", Some(p.kind))
                .await?;
        let _policy = self.lock_storage_policy().await;
        *stage = Check::Playback;
        if self.playback_hold().is_none_or(|check| check()) {
            return Err(held());
        }
        *stage = Check::Permission;
        self.check_recycle_authority(&gate, p.kind, &policy).await?;
        *stage = Check::Commit;
        self.db
            .with_conn(move |c| {
                let tx = c
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_error)?;
                require_current(&tx, &key, &receipt)?;
                let release_key = format!("{RELEASED}{old}");
                if read(&tx, &release_key)? != released {
                    return Err(held());
                }
                monarr_db::video_reservations::ensure_catalog_acquisition_allowed(&tx, &p.item)?;
                let mut result = receipt;
                result["reconciled_at"] = json!(Utc::now());
                result["download_name_present"] = json!(observed.download);
                if let Some((source, ra)) = saved {
                    let current = if same {
                        lookup_same_resolution_bound(&tx, &old, &new)?
                    } else {
                        lookup_bound(&tx, &old, &new, Original::Reviewed)?
                    };
                    if current.as_ref() != Some(&p) || subtitles::load(&tx, &old, &new)? != subs {
                        return Err(held());
                    }
                    ra.check_current(&source)?;
                    if !observed.download {
                        tx.execute("DELETE FROM kv_settings WHERE key=?1", [release_key])
                            .map_err(db_error)?;
                    }
                    result["state"] = json!("retained");
                } else {
                    record_retirement(&tx, &old, &new, &p, &subs, same)?;
                    let mut remaining = Vec::new();
                    for (s, present) in subs.own.iter().zip(&observed.subtitles) {
                        if *present {
                            remaining.push(&s.path);
                        } else {
                            subtitles::forget(&tx, &old, s)?;
                        }
                    }
                    result["remaining_subtitles"] = json!(remaining);
                    result["state"] = json!("deleted");
                    result["freed_bytes"] = json!(identity.size_bytes);
                }
                Database::set_kv_tx(&tx, &key, &accounting::annotate(result))?;
                if evidence.observe(&p, &identity, link.as_ref(), &subs)? != observed {
                    return Err(held());
                }
                rb.check_current(&keeper)?;
                tx.commit().map_err(db_error)?;
                Ok(observed)
            })
            .await
    }
}
