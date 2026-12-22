//! Operator-reviewed recovery of a retired private season pack. A catalog
//! mapping is never evidence about a swarm. No transfer mutation is allowed.
use super::*;
use monarr_core::{compute_policy_digest, MediaKind};
use monarr_db::{MediaFileEntry, MediaRevision};
use monarr_storage::FileIdentity;
use serde_json::Value;
use std::{collections::HashSet, fs, path::PathBuf, time::Instant};
mod evidence;
mod tracker;
use evidence::Archive;

const STATUS: &str = "library.storage.archive_review.v1";
const MAX_ROWS: usize = 64;
type Reader = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    // A new review ID is required after a terminal hold. An applied review
    // cannot resume itself, even across a process restart.
    review_id: String,
    hash: String,
    files: Vec<Slot>,
}
#[derive(serde::Deserialize, serde::Serialize, Clone)]
#[serde(deny_unknown_fields)]
struct Slot {
    original: String,
    replacement: String,
}
struct Candidate {
    slot: Slot,
    pair: local::LocalPair,
    source: MediaFileEntry,
    identity: FileIdentity,
    kept: MediaFileEntry,
    digest: String,
}
struct Plan {
    digest: String,
    candidates: Vec<Candidate>,
}
fn policy_error(message: &str) -> MonarrError {
    MonarrError::Policy(format!("archive review held ({message})"))
}
fn require(ok: bool, reason: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(policy_error(reason))
    }
}

// Private administrator inputs only, never a torrent path, web parameter
// or public media directory. No credential-bearing metainfo is persisted.
#[cfg(unix)]
fn read(dir: &Path, name: &str, limit: u64) -> Result<Vec<u8>> {
    use std::{io::Read, os::unix::fs::MetadataExt};
    let root = dir.symlink_metadata()?;
    let parent = dir.parent().ok_or_else(held)?.symlink_metadata()?;
    let file = dir.join(name);
    let st = file.symlink_metadata()?;
    require(
        root.is_dir()
            && parent.is_dir()
            && parent.uid() == root.uid()
            && dir.is_absolute()
            && dir.canonicalize()? == dir
            && root.mode() & 0o077 == 0
            && st.is_file()
            && st.uid() == root.uid()
            && st.nlink() == 1
            && st.mode() & 0o077 == 0
            && st.len() <= limit,
        "private input",
    )?;
    let f = fs::File::open(file)?;
    let opened = f.metadata()?;
    require(
        st.dev() == opened.dev() && st.ino() == opened.ino(),
        "changed input",
    )?;
    let mut buf = Vec::new();
    f.take(limit + 1).read_to_end(&mut buf)?;
    require(buf.len() as u64 == st.len(), "input length")?;
    Ok(buf)
}
#[cfg(not(unix))]
fn read(_: &Path, _: &str, _: u64) -> Result<Vec<u8>> {
    Err(held())
}

fn request(dir: &Path) -> Result<Request> {
    let r: Request =
        serde_json::from_slice(&read(dir, "request.json", 65536)?).map_err(|_| held())?;
    let mut seen = HashSet::new();
    require(
        (16..=64).contains(&r.review_id.len())
            && r.review_id.bytes().all(|c| c.is_ascii_hexdigit())
            && (2..=MAX_ROWS).contains(&r.files.len())
            && r.hash.len() == 40
            && r.hash.bytes().all(|c| c.is_ascii_hexdigit())
            && r.files.iter().all(|s| {
                [&s.original, &s.replacement]
                    .into_iter()
                    .all(|id| !id.trim().is_empty() && seen.insert(id))
            }),
        "request",
    )?;
    Ok(r)
}

fn matching_slot(file: &MediaFileEntry, slot: &monarr_metainfo::metainfo::MetainfoFile) -> bool {
    file.source_info_hash.is_none()
        && file.size_bytes > 0
        && file.size_bytes == slot.length
        && file.ino != 0
        && file.dev != 0
        && !slot.is_padding
        && file.path.file_name().is_some()
        && file.path.file_name() == slot.relative_path.file_name()
}

fn permitted(dir: &Path, digest: &str) -> bool {
    read(dir, "approve", 128).is_ok_and(|v| v == digest.as_bytes())
}

impl GuardianEngine {
    pub async fn archive_cleanup_report(&self) -> Result<Option<Value>> {
        self.db.get_kv(STATUS).await
    }

    async fn verify_pack(
        &self,
        r: &Request,
        archive: &Archive,
        reader: &Reader,
    ) -> Result<Vec<(MediaFileEntry, MediaRevision)>> {
        let meta = &archive.meta;
        require(
            meta.info_hash_v1_hex == r.hash && meta.files.len() == r.files.len(),
            "manifest",
        )?;
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        for (s, slot) in r.files.iter().zip(&meta.files) {
            require(!reader(), "reader")?;
            let file = self
                .db
                .get_media_file(&s.original)
                .await?
                .ok_or_else(held)?;
            require(
                matching_slot(&file, slot)
                    && seen.insert((file.dev, file.ino))
                    && StorageEngine::inspect_file(&file.path)?.nlink == 1
                    && file.path.canonicalize()? == file.path,
                "pack slot",
            )?;
            StorageEngine::new(self.db.clone())
                .ensure_public_paths(&[&file.path])
                .await?;
            let rev = self
                .db
                .verified_media_file_revision(&file.id)
                .await?
                .ok_or_else(held)?;
            require(
                rev.0.path == file.path && rev.0.catalog_item_id == file.catalog_item_id,
                "pack owner",
            )?;
            rev.1.check_current(&file)?;
            entries.push((file, rev.1));
        }
        require(
            entries
                .iter()
                .all(|(f, _)| f.catalog_item_id == entries[0].0.catalog_item_id),
            "multiple owners",
        )?;
        let paths: Vec<_> = entries.iter().map(|(f, _)| f.path.clone()).collect();
        let meta = meta.clone();
        let (verified, total) =
            tokio::task::spawn_blocking(move || meta.verify_pieces_against_paths(&paths))
                .await
                .map_err(|_| held())??;
        require(
            verified > 0 && verified == total && total == archive.meta.pieces_v1.len(),
            "incomplete pack",
        )?;
        for (file, proof) in &entries {
            proof.check_current(file)?;
        }
        Ok(entries)
    }

    async fn plan(
        &self,
        r: &Request,
        archive: &Archive,
        policy: &StoragePolicy,
        bin: &Path,
        reader: &Reader,
    ) -> Result<Plan> {
        let entries = self.verify_pack(r, archive, reader).await?;
        let prefs = self
            .db
            .verified_episode_preferences(Some(entries[0].0.catalog_item_id.clone()))
            .await?;
        let mut candidates = Vec::new();
        let mut evidence = vec![json!([
            r,
            policy,
            archive.seed_secs,
            archive.uploaded,
            archive.downloaded,
            archive.category
        ])];
        for ((source, rev), s) in entries.into_iter().zip(&r.files) {
            require(!reader(), "reader")?;
            evidence.push(json!([
                source.id,
                source.path,
                source.dev,
                source.ino,
                source.size_bytes,
                rev.sha256()
            ]));
            let Some(pair) = local::archive_pair(&self.db, &s.original, &s.replacement).await?
            else {
                continue;
            };
            let Some(identity) = pair.inspect() else {
                continue;
            };
            if !prefs.values().any(|v| v == &s.replacement)
                || pair.original != source.path
                || pair.original_digest != rev.sha256()
            {
                continue;
            }
            let Some((kept, proof)) = self.db.verified_media_file_revision(&s.replacement).await?
            else {
                continue;
            };
            if kept.path != pair.kept
                || kept.catalog_item_id != pair.item
                || !crate::withdrawal_proof::streams_match(
                    bin,
                    &source.path,
                    &kept.path,
                    policy.target_resolution,
                )
                .await
            {
                continue;
            }
            proof.check_current(&kept)?;
            rev.check_current(&source)?;
            self.db
                .ensure_catalog_acquisition_allowed(&pair.item)
                .await?;
            self.transfers
                .verify_archived_payload(&r.hash, &identity, &source.path, &source.path)
                .await?;
            evidence.push(json!([s, pair.revision, identity, proof.sha256()]));
            candidates.push(Candidate {
                slot: s.clone(),
                pair,
                source,
                identity,
                kept,
                digest: proof.sha256(),
            });
        }
        require(!candidates.is_empty(), "no eligible originals")?;
        Ok(Plan {
            digest: compute_policy_digest(&json!(evidence).to_string(), None),
            candidates,
        })
    }
}

mod apply;

// An administrator must supply both the original metainfo AND its paired
// completion record. Only a separate, later approval of this exact dry run
// can authorize a write. An old file left in the inbox cannot auto-approve.
fn permit_for(last: &Value, dir: &Path, r: &Request) -> Result<Option<String>> {
    if last["review_id"] != r.review_id {
        require(!dir.join("approve").try_exists()?, "stale approval")?;
        return Ok(None);
    }
    let digest = last["digest"].as_str().ok_or_else(held)?;
    require(
        last["state"] == "preview"
            && digest.len() == 64
            && permitted(dir, digest)
            && last["reviewed_at"].as_i64().is_some_and(|then| {
                (0..3600).contains(&Utc::now().timestamp().saturating_sub(then))
            }),
        "expired or unmatched approval",
    )?;
    Ok(Some(digest.to_owned()))
}

impl GuardianEngine {
    pub async fn review_archive(&self, dir: &Path, bin: &Path, stop: Reader) -> Result<()> {
        let r = request(dir)?;
        let last = self.archive_cleanup_report().await?.unwrap_or(Value::Null);
        if last["review_id"] == r.review_id
            && (last["state"] != "preview" || !dir.join("approve").try_exists()?)
        {
            return Ok(());
        }
        let approval = permit_for(&last, dir, &r)?;
        let playback = self.playback_hold().ok_or_else(held)?;
        let reader: Reader = Arc::new(move || stop() || playback());
        if reader() {
            return Ok(());
        }
        let mut report = json!({"review_id":r.review_id, "state":if approval.is_some(){"applying"}else{"checking"},
            "deleted":[],"freed_bytes":0,"step":"archive"});
        self.db.set_kv(STATUS, &report).await?;
        let result = async {
            let archive = evidence::parse(
                &read(dir, "source.torrent", 4 << 20)?,
                &read(dir, "source.fastresume", 4 << 20)?,
            )
            .ok_or_else(|| policy_error("archive format"))?;
            let policy = StoragePolicy::load(&self.db).await?;
            let gate = self.scheduled_write_gate().ok_or_else(held)?;
            require(
                policy.cleanup_replaced && policy.permanent_delete && self.category_clear(&archive),
                "storage settings",
            )?;
            self.check_storage_authority(&gate, MediaKind::Tv, &policy)
                .await?;
            report["step"] = json!("verify files and clients");
            let plan = self.plan(&r, &archive, &policy, bin, &reader).await?;
            require(
                approval.as_ref().is_none_or(|d| *d == plan.digest),
                "changed preview",
            )?;
            report["digest"] = json!(plan.digest);
            report["eligible"] = json!(plan
                .candidates
                .iter()
                .map(|c| &c.slot.original)
                .collect::<Vec<_>>());
            report["eligible_bytes"] = json!(plan
                .candidates
                .iter()
                .map(|c| c.identity.size_bytes)
                .sum::<u64>());
            report["verified_pieces"] = json!(archive.meta.pieces_v1.len());
            report["step"] = json!("tracker");
            let mut clearance = self.clearance(&policy, &archive).await?;
            report["other_seeders"] = json!(clearance.others);
            report["reviewed_at"] = json!(Utc::now().timestamp());
            if let Some(digest) = approval {
                report["step"] = json!("recheck and retire");
                self.db.set_kv(STATUS, &report).await?;
                for c in plan.candidates {
                    let next = apply::progress(&report, &c)?;
                    self.retire_archived(
                        c,
                        apply::Review {
                            dir,
                            reader: &reader,
                            policy: &policy,
                            archive: &archive,
                            digest: &digest,
                            clearance: &mut clearance,
                        },
                        next.clone(),
                    )
                    .await?;
                    report = next;
                }
                report["state"] = json!("done");
            } else {
                report["state"] = json!("preview");
            }
            report["step"] = Value::Null;
            Ok::<(), MonarrError>(())
        }
        .await;
        if let Err(e) = &result {
            report["state"] = json!("held");
            if let MonarrError::Policy(reason) = e {
                if reason.starts_with("archive review held (") {
                    report["reason"] = json!(reason);
                }
            }
        }
        self.db.set_kv(STATUS, &report).await?;
        result
    }

    fn category_clear(&self, archive: &Archive) -> bool {
        !self
            .config()
            .protected_categories
            .iter()
            .any(|c| c.trim().eq_ignore_ascii_case(&archive.category))
    }
}

#[cfg(all(test, unix))]
#[test]
fn archive_approval_requires_distinct_private_inputs_and_fresh_matching_preview() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir()?;
    let dir = &temp.path().canonicalize()?.join("archive-review");
    fs::create_dir(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    let private = |key: &str, data: &[u8]| -> Result<()> {
        fs::write(dir.join(key), data)?;
        fs::set_permissions(dir.join(key), fs::Permissions::from_mode(0o600))?;
        Ok(())
    };
    let mut spec = json!({"review_id":"f".repeat(32),"hash":"e".repeat(40),"files":[
        {"original":"o","replacement":"n"},{"original":"p","replacement":"n"}]});
    private("request.json", spec.to_string().as_bytes())?;
    assert!(request(dir).is_err());
    spec["files"][1]["replacement"] = json!("m");
    private("request.json", spec.to_string().as_bytes())?;
    let r = request(dir)?;
    assert!(permit_for(&Value::Null, dir, &r)?.is_none());
    let digest = "f".repeat(64);
    let mut last = json!({"state":"preview","review_id":r.review_id,"digest":digest,"reviewed_at":Utc::now().timestamp()});
    assert!(permit_for(&last, dir, &r).is_err());
    private("approve", "a".repeat(64).as_bytes())?;
    assert!(permit_for(&last, dir, &r).is_err());
    private("approve", digest.as_bytes())?;
    assert_eq!(permit_for(&last, dir, &r)?, Some(digest));
    assert!(permit_for(&Value::Null, dir, &r).is_err());
    last["state"] = json!("applying");
    assert!(permit_for(&last, dir, &r).is_err());
    last["state"] = json!("preview");
    last["reviewed_at"] = json!(Utc::now().timestamp() - 3600);
    assert!(permit_for(&last, dir, &r).is_err());
    fs::hard_link(dir.join("approve"), dir.join("alias"))?;
    assert!(read(dir, "approve", 128).is_err());
    Ok(())
}
