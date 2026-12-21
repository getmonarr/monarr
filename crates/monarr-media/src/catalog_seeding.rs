//! Catalog deletion has no authority to retire a torrent. A missing transfer
//! cannot establish the number of other seeders, and a live payload must stay
//! in place even when its swarm is healthy. Guardian owns that separate review.
use crate::{build_safety_verdict, MediaManager};
use monarr_core::{
    MonarrError, Result, SafetyVerdict, TransferBackendKind, TransferInfo, MIN_OTHER_SEEDERS,
};
use monarr_db::MediaFileEntry;
use std::collections::{HashMap, HashSet};
use std::path::{Component, PathBuf};

#[derive(Default)]
pub(crate) struct CatalogDeleteGuard {
    pub available: bool,
    pub inventory: HashMap<String, TransferInfo>,
    payloads: HashSet<PathBuf>,
    sources: HashMap<String, Vec<String>>,
    protected: HashSet<String>,
    locked: HashSet<String>,
}

impl CatalogDeleteGuard {
    /// One client snapshot and one set query for the entire selection, including
    /// alternate hashes, orphaned bindings and imported files with no source tag.
    pub async fn load(manager: &MediaManager, items: &[String]) -> Result<Self> {
        let mut guard = Self::default();
        let router = &manager.transfers;
        let cfg = router.cfg_snapshot();
        let mut clients = HashMap::new();
        for kind in [
            TransferBackendKind::Qbittorrent,
            TransferBackendKind::Transmission,
        ] {
            for client in router.backends_for_kind(kind).await {
                clients.insert(client.instance_id().to_ascii_lowercase(), client);
            }
        }
        let registered = |id: &str, kind| {
            clients
                .get(&id.to_ascii_lowercase())
                .is_some_and(|c| c.kind() == kind)
        };
        let configured = cfg
            .all_qbittorrent_configs()
            .iter()
            .all(|c| registered(&c.effective_instance_id(), TransferBackendKind::Qbittorrent))
            && cfg
                .transmission_configs()
                .all(|(id, _)| registered(id, TransferBackendKind::Transmission));
        if let Ok(inventory) = router.list_transfers_for_prune(true).await {
            guard.available = configured;
            let mut seen = HashSet::new();
            for t in inventory {
                if t.backend != TransferBackendKind::Usenet {
                    // A missing file list or failed mapping could conceal a
                    // payload imported without a source tag, even at nlink=1.
                    let Some(client) = clients.get(&t.instance_id.to_ascii_lowercase()) else {
                        guard.available = false;
                        continue;
                    };
                    let total = t
                        .files
                        .iter()
                        .try_fold(0u64, |sum, f| sum.checked_add(f.size_bytes));
                    if client.kind() != t.backend
                        || t.files.is_empty()
                        || total.is_none_or(|bytes| bytes < t.total_bytes)
                    {
                        guard.available = false;
                    }
                    let mut indices = HashSet::new();
                    for f in &t.files {
                        if !indices.insert(f.index) {
                            guard.available = false;
                        }
                        match client.translate_remote_to_local(&f.path) {
                            Ok(local)
                                if local.is_absolute()
                                    && !local.components().any(|c| c == Component::ParentDir) =>
                            {
                                guard.payloads.insert(local);
                            }
                            _ => guard.available = false,
                        }
                    }
                }
                let hash = t.info_hash.to_ascii_lowercase();
                if seen.insert(hash.clone()) {
                    guard.inventory.insert(hash, t);
                } else {
                    guard.inventory.remove(&hash);
                }
            }
        }
        let ids = serde_json::json!(items).to_string();
        let claims = manager.db.with_conn(move |conn| {
            let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
            // Usenet uses a synthetic forty-character hash too. Its persistent
            // job marker is distinct from a BitTorrent submission.
            let mut stmt = conn.prepare_cached(
                "WITH selected AS (
                    SELECT id,dev,ino,path,source_info_hash FROM media_files
                    WHERE catalog_item_id IN (SELECT value FROM json_each(?1)) AND superseded=0
                 ), claims(id,h) AS (
                    SELECT id,source_info_hash FROM selected
                    UNION ALL SELECT s.id,b.info_hash FROM selected s JOIN transfer_file_bindings b ON b.media_file_id=s.id
                    UNION ALL SELECT s.id,b.info_hash FROM selected s JOIN transfer_file_bindings b ON s.ino!=0 AND b.dev=s.dev AND b.ino=s.ino
                    UNION ALL SELECT s.id,i.source_transfer_hash FROM selected s JOIN inode_index i ON s.ino!=0 AND i.dev=s.dev AND i.ino=s.ino
                    UNION ALL SELECT s.id,m.source_info_hash FROM selected s JOIN media_files m ON s.ino!=0 AND m.dev=s.dev AND m.ino=s.ino
                    UNION ALL SELECT s.id,c.candidate_info_hash FROM selected s JOIN crossseed_records c ON c.link_path=s.path
                 )
                 SELECT DISTINCT id,lower(trim(h)),
                    (NOT EXISTS (SELECT 1 FROM usenet_jobs u WHERE u.info_hash=lower(trim(h)))
                     OR EXISTS (SELECT 1 FROM torrent_attempts a WHERE a.info_hash=trim(h))),
                    EXISTS (SELECT 1 FROM transfer_bindings b WHERE b.info_hash=lower(trim(h)) AND b.hnr_protected=1)
                 FROM claims WHERE trim(h)!='' ORDER BY 1,2"
            ).map_err(err)?;
            let rows = stmt.query_map([ids], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?, r.get::<_, bool>(3)?))
            }).map_err(err)?;
            rows.collect::<std::result::Result<Vec<_>,_>>().map_err(err)
        }).await?;
        for (id, hash, torrent, locked) in claims {
            if torrent
                || guard
                    .inventory
                    .get(&hash)
                    .is_some_and(|t| t.backend != TransferBackendKind::Usenet)
            {
                guard.protected.insert(id.clone());
            }
            if locked {
                guard.locked.insert(id.clone());
            }
            guard.sources.entry(id).or_default().push(hash);
        }
        Ok(guard)
    }

    /// A failed inventory must not turn a file delete into removal of the
    /// catalog record. The caller may still request an explicit DB-only action.
    pub fn require_complete(&self) -> Result<&Self> {
        if !self.available {
            return Err(MonarrError::Policy("Transfer file inventory or path mapping is incomplete. Files and catalog entries were kept.".into()));
        }
        Ok(self)
    }

    pub fn hashes(&self, file: &MediaFileEntry) -> &[String] {
        self.sources
            .get(&file.id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub fn hnr_locked(&self, file: &MediaFileEntry) -> bool {
        self.locked.contains(&file.id)
    }

    pub fn verdict(&self, file: &MediaFileEntry, nlink: u64) -> SafetyVerdict {
        let mut verdict = build_safety_verdict(nlink, self.hnr_locked(file));
        let unreviewed = file.source_info_hash.as_deref().is_some_and(|h| {
            !h.trim().is_empty()
                && !self
                    .hashes(file)
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(h.trim()))
        });
        if self.protected.contains(&file.id) || unreviewed || self.payloads.contains(&file.path) {
            verdict.safe_to_delete_file = false;
            verdict.reasons.push(format!(
                "Torrent file protected. Guardian must verify at least {MIN_OTHER_SEEDERS} other seeders and that no transfer needs this file."
            ));
        }
        if !self.available {
            crate::hold_unverified_provenance(&mut verdict);
        }
        verdict
    }
}
