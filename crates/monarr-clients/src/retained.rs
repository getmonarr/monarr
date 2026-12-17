//! Prospective responsibility for inherited torrents. A pinned manifest can
//! only *remove* write authority. It never represents an accepted submission.
use crate::TransferRouter;
use monarr_core::{
    MonarrError, QbitSyncStateKind, Result, TransferBackend, TransferBackendKind, TransferInfo,
    TransferState,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, path::Path, sync::OnceLock, time::Duration};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub info_hash: String,
    pub binding_id: String,
    pub catalog_item_id: String,
    pub slot_count: usize,
    generation: Option<String>,
    group: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retained {
    #[serde(skip)]
    pub digest: String,
    version: u32,
    instance_id: String,
    endpoint_sha256: String,
    evidence_sha256: String,
    pub records: Vec<Record>,
}

fn sha(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn valid_hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}
fn invalid() -> MonarrError {
    MonarrError::Config("cannot verify retained transfer manifest".into())
}

fn parse(bytes: &[u8], pin: &str) -> Result<Retained> {
    if sha(bytes) != pin {
        return Err(invalid());
    }
    let mut p: Retained = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let mut hashes = HashSet::new();
    let mut bindings = HashSet::new();
    if p.version != 1
        || p.instance_id.trim().is_empty()
        || !valid_hex(&p.endpoint_sha256, 64)
        || !valid_hex(&p.evidence_sha256, 64)
        || p.records.is_empty()
        || !p.records.iter().all(|r| {
            valid_hex(&r.info_hash, 40)
                && hashes.insert(&r.info_hash)
                && !r.binding_id.trim().is_empty()
                && bindings.insert(&r.binding_id)
                && !r.catalog_item_id.trim().is_empty()
                && match r.generation.as_deref() {
                    Some(g) => {
                        valid_hex(g, 64)
                            && match r.group.as_str() {
                                "single_match" => r.slot_count == 1,
                                "slot_review" => r.slot_count > 0,
                                "no_slots" => r.slot_count == 0,
                                _ => false,
                            }
                    }
                    None => r.group == "absent" && r.slot_count == 0,
                }
        })
    {
        return Err(invalid());
    }
    p.digest = pin.to_owned();
    Ok(p)
}

pub fn current() -> Result<Option<&'static Retained>> {
    static PLAN: OnceLock<Result<Option<Retained>>> = OnceLock::new();
    PLAN.get_or_init(|| {
        let path = Path::new("/run/monarr-retained.json");
        let pin = match std::env::var("MONARR_RETAINED_SHA256") {
            Ok(pin) => pin,
            Err(std::env::VarError::NotPresent) if matches!(path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound) => return Ok(None),
            _ => return Err(invalid()),
        };
        let meta = path.symlink_metadata().map_err(|_| invalid())?;
        if !meta.is_file() || meta.len() > 8*1024*1024 {
            return Err(invalid());
        }
        let bytes = std::fs::read(path).map_err(|_| invalid())?;
        parse(&bytes, &pin).map(Some)
    }).as_ref().map(Option::as_ref).map_err(|_| invalid())
}

fn generation(t: &TransferInfo) -> Option<String> {
    let mut tags = t.tags.clone();
    tags.sort();
    Some(sha(serde_json::to_vec(&(
        t.instance_id.as_str(),
        t.info_hash.as_str(),
        t.name.as_str(),
        &t.category,
        &t.save_path,
        &t.content_path,
        t.total_bytes,
        t.added_at.timestamp(),
        &t.info_hash_v2,
        tags,
    ))
    .ok()?))
}

impl Retained {
    fn allows(&self, hash: &str) -> bool {
        matches!(hash.len(), 40 | 64)
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && !self
                .records
                .iter()
                .any(|r| r.info_hash.eq_ignore_ascii_case(hash))
    }

    fn summary(&self, inventory: &[TransferInfo]) -> Value {
        let mut seeding = 0;
        let mut missing = 0;
        for row in &self.records {
            let mut matches = inventory
                .iter()
                .filter(|t| t.info_hash.eq_ignore_ascii_case(&row.info_hash));
            match (matches.next(), matches.next(), row.generation.as_ref()) {
                (None, None, None) => missing += 1,
                (Some(t), None, Some(g))
                    if t.backend == TransferBackendKind::Qbittorrent
                        && t.instance_id == self.instance_id
                        && t.id == row.info_hash
                        && matches!(t.state, TransferState::Seeding)
                        && t.progress == 1.0
                        && t.amount_left == Some(0)
                        && generation(t).as_ref() == Some(g) =>
                {
                    seeding += 1
                }
                _ => (),
            }
        }
        let drift = self.records.len() - seeding - missing;
        json!({"status":if drift==0 {"matched"} else {"review"},"seeding":seeding,
            "missing_protected":missing,"drift":drift,"write_access":false})
    }
}

// Deny even if the hash reappears on another route. A new generation must
// be reviewed independently. Reject wildcards and compound selectors too.
pub(crate) fn check_write(hash: &str) -> Result<()> {
    if current()?.is_some_and(|p| !p.allows(hash)) {
        return Err(MonarrError::Policy(
            "retained transfer is protected against changes".into(),
        ));
    }
    Ok(())
}

fn touches(row: &TransferInfo, names: &[String], tags: bool) -> bool {
    names.iter().any(|name| {
        if tags {
            name.split(',')
                .any(|n| row.tags.iter().any(|t| t.eq_ignore_ascii_case(n.trim())))
        } else {
            name.lines().any(|n| {
                row.category.as_deref().is_some_and(|c| {
                    let path = c.to_lowercase();
                    let parent = n.trim().trim_end_matches('/').to_lowercase();
                    parent.is_empty() || path == parent || path.starts_with(&(parent + "/"))
                })
            })
        }
    })
}

impl crate::QbittorrentBackend {
    // Bulk edits of existing categories and tags can affect seeds without
    // including a single hash. Require intact assignments before editing.
    pub(crate) async fn check_retained_labels(&self, names: &[String], tags: bool) -> Result<()> {
        let Some(p) = current()? else { return Ok(()) };
        let snapshot = self
            .cached_transfers(Duration::from_secs(15))
            .await
            .ok_or_else(invalid)?;
        if self.instance_id() != p.instance_id
            || self.sync_freshness().await.consecutive_failures != 0
            || sha(self.cfg().url.trim_end_matches('/')) != p.endpoint_sha256
            || p.summary(&snapshot)["drift"] != 0
            || snapshot
                .iter()
                .any(|t| !p.allows(&t.info_hash) && touches(t, names, tags))
        {
            return Err(MonarrError::Policy(
                "cannot modify protected transfer labels".into(),
            ));
        }
        Ok(())
    }
}

impl TransferRouter {
    /// Never trigger network I/O from cutover readiness. Missing or stale
    /// inventory does not count as evidence that a transfer is absent.
    pub async fn retained_status(&self) -> Result<Option<Value>> {
        let Some(p) = current()? else { return Ok(None) };
        let clients = self.qbit_backends().await;
        let [qb] = clients.as_slice() else {
            return Err(invalid());
        };
        let cfg = qb.cfg();
        let fresh = qb.sync_freshness().await;
        if qb.instance_id() != p.instance_id
            || sha(cfg.url.trim_end_matches('/')) != p.endpoint_sha256
            || !cfg.path_mappings.is_empty()
            || !matches!(fresh.state, QbitSyncStateKind::Fresh)
            || fresh.consecutive_failures != 0
        {
            return Err(invalid());
        }
        let snapshot = qb
            .cached_transfers(Duration::from_secs(15))
            .await
            .ok_or_else(invalid)?;
        if snapshot.is_empty() {
            return Err(invalid());
        }
        Ok(Some(p.summary(&snapshot)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn indirect_changes_respect_category_ancestry_and_tag_batches() {
        let t = TransferInfo {
            category: Some("tv/show".into()),
            tags: vec!["keep".into()],
            ..Default::default()
        };
        assert!(touches(&t, &["TV".into()], false));
        assert!(touches(&t, &["other\ntv/show".into()], false));
        assert!(touches(&t, &["other, KEEP".into()], true));
        assert!(!touches(&t, &["tv2".into()], false));
        assert!(!touches(&t, &["keeper".into()], true));
    }

    #[test]
    fn generation_drift_and_absent_return_never_grant_authority() {
        let mut t = TransferInfo {
            backend: TransferBackendKind::Qbittorrent,
            instance_id: "client".into(),
            info_hash: "a".repeat(40),
            id: "a".repeat(40),
            amount_left: Some(0),
            state: TransferState::Seeding,
            progress: 1.0,
            ..Default::default()
        };
        let mut value = json!({"version":1,"instance_id":"client","endpoint_sha256":sha("test"),"evidence_sha256":sha("proof"),
          "records":[{"binding_id":"one","catalog_item_id":"i","info_hash":t.id,"group":"single_match","slot_count":1,"generation":generation(&t)},
                     {"binding_id":"two","catalog_item_id":"i","info_hash":"b".repeat(40),"group":"absent","slot_count":0,"generation":null}]});
        let bytes = serde_json::to_vec(&value).unwrap();
        let p = parse(&bytes, &sha(&bytes)).unwrap();
        assert!(parse(&bytes, &sha("another")).is_err());
        assert!(p.allows(&"c".repeat(40)));
        for h in [&"A".repeat(40)[..], &"b".repeat(40), "all", "a|b"] {
            assert!(!p.allows(h))
        }
        let matched = p.summary(&[t.clone()]);
        assert_eq!(matched["seeding"], 1);
        assert_eq!(matched["missing_protected"], 1);
        assert_eq!(p.summary(&[t.clone(), t.clone()])["drift"], 1);
        t.added_at += chrono::Duration::seconds(1);
        assert_eq!(p.summary(&[t.clone()])["drift"], 1);
        t.info_hash = "b".repeat(40);
        assert_eq!(p.summary(&[t])["drift"], 2);
        value["records"][1]["info_hash"] = json!("a".repeat(40));
        let bad = serde_json::to_vec(&value).unwrap();
        assert!(parse(&bad, &sha(&bad)).is_err());
    }
}
