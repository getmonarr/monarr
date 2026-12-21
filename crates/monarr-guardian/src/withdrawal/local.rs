//! Standalone library files can predate Monarr. A missing source hash is
//! insufficient proof. Require unambiguous catalog ownership, a baseline
//! digest for each copy, a single original link, and a complete client check.
use super::*;
use crate::withdrawal_proof::{no_sidecars, stream};
use monarr_core::MediaKind;
use monarr_db::{
    rusqlite::{params, OptionalExtension},
    Database,
};
use monarr_scoring::Language;
use monarr_storage::FileIdentity;
use std::path::PathBuf;

#[derive(Debug, PartialEq)]
struct LocalPair {
    item: String,
    kind: MediaKind,
    root: PathBuf,
    original: PathBuf,
    kept: PathBuf,
    languages: (String, String),
    revision: String,
}

// Sonarr and Radarr persist {id,name} objects. Native imports use names.
fn languages(raw: &str) -> Option<std::collections::HashSet<Language>> {
    let values = serde_json::from_str::<Vec<serde_json::Value>>(raw).ok()?;
    if values.is_empty() {
        return None;
    }
    values
        .into_iter()
        .map(|v| {
            let lang = Language::from_name(v.as_str().or_else(|| v["name"].as_str())?);
            if let Some(id) = v.get("id") {
                if Language::from_arr_id(id.as_i64()?.try_into().ok()?) != lang {
                    return None;
                }
            }
            (!matches!(
                lang,
                Language::Unknown | Language::Any | Language::Multi | Language::Original
            ))
            .then_some(lang)
        })
        .collect()
}

async fn pair(db: &Database, old: &str, new: &str) -> Result<Option<LocalPair>> {
    let owner = monarr_core::movie_owner::current()?;
    let (old, new) = (old.to_owned(), new.to_owned());
    db.with_conn_background(move |c| {
        c.query_row("SELECT c.id,c.kind,c.root_path,f.path,k.path,
            json_array(c.metadata_json,c.updated_at,c.quality_profile,n.updated_at,n.domain_meta_json,
               f.imported_at,f.dev,f.ino,f.size_bytes,hex(r.sha256),d.updated_at,
               k.imported_at,k.dev,k.ino,k.size_bytes,hex(s.sha256),j.updated_at,d.node_ids_json),d.languages_json,j.languages_json
         FROM media_files f JOIN catalog_items c ON c.id=f.catalog_item_id
         JOIN media_files k ON k.catalog_item_id=c.id AND k.id=?2
         JOIN media_file_revisions r ON r.media_file_id=f.id
         JOIN media_file_revisions s ON s.media_file_id=k.id
         JOIN media_file_details d ON d.media_file_id=f.id
         JOIN media_file_details j ON j.media_file_id=k.id AND j.node_ids_json=d.node_ids_json
         LEFT JOIN catalog_nodes n ON n.catalog_item_id=c.id AND n.id=json_extract(d.node_ids_json,'$[0]')
         WHERE f.id=?1 AND f.id<>k.id AND f.superseded=0 AND k.superseded=0
           AND f.source_info_hash IS NULL AND f.dev>0 AND f.ino>0 AND f.size_bytes>0 AND k.size_bytes>0
           AND c.monitored=1 AND c.status NOT IN ('retired','unmonitored')
           AND c.kind IN ('movie','tv') AND NOT monarr_restricted_kind(c.kind)
           AND ((c.kind='movie' AND d.node_ids_json='[]')
               OR (c.kind='tv' AND n.node_kind='episode' AND d.node_ids_json=json_array(n.id)
                 AND n.monitored=1 AND n.index_number>0 AND n.secondary_index>0
                 AND n.status IN ('available','upgradeable')
                 AND (n.parent_node_id IS NULL OR EXISTS(SELECT 1 FROM catalog_nodes p
                   WHERE p.id=n.parent_node_id AND p.catalog_item_id=c.id AND p.monitored=1 AND p.node_kind='season'))))
           AND d.edition IS NULL AND j.edition IS NULL
           AND json_type(c.metadata_json)='object'
           AND NOT EXISTS(SELECT 1 FROM json_each(c.metadata_json)
                WHERE key IN ('keep_original','keep_existing','keep_versions','allow_dual_version') AND type<>'false')
           AND NOT EXISTS(SELECT 1 FROM json_each(n.domain_meta_json)
                WHERE key IN ('keep_original','keep_existing','keep_versions','allow_dual_version') AND type<>'false')
           AND NOT EXISTS(SELECT 1 FROM media_files a LEFT JOIN media_file_details b ON b.media_file_id=a.id
                WHERE (a.id<>f.id AND a.dev=f.dev AND a.ino=f.ino) OR
                  (a.catalog_item_id=c.id AND a.id NOT IN (f.id,k.id) AND a.superseded<>1 AND
                    (c.kind='movie' OR b.media_file_id IS NULL OR json_array_length(b.node_ids_json)=0
                    OR EXISTS(SELECT 1 FROM json_each(b.node_ids_json) WHERE value=n.id))))
           AND NOT EXISTS(SELECT 1 FROM transfer_file_bindings WHERE media_file_id=f.id OR (dev=f.dev AND ino=f.ino))
           AND NOT EXISTS(SELECT 1 FROM transfer_bindings b WHERE b.catalog_item_id=c.id
              AND b.info_hash IS NOT k.source_info_hash AND (n.id IS NULL OR json_array_length(b.node_ids_json)=0
                   OR EXISTS(SELECT 1 FROM json_each(b.node_ids_json) WHERE value=n.id)))
           AND NOT EXISTS(SELECT 1 FROM subtitle_tracks WHERE media_file_id=f.id)
           AND NOT EXISTS(SELECT 1 FROM reader_deliveries WHERE media_file_id=f.id)
           AND NOT EXISTS(SELECT 1 FROM retention_queue WHERE catalog_item_id=c.id AND status IN ('staging','restoring','queued'))
           AND NOT EXISTS(SELECT 1 FROM postprocess_jobs WHERE catalog_item_id=c.id AND status IN ('queued','pending','running','retry_wait'))
           AND NOT EXISTS(SELECT 1 FROM import_effects WHERE catalog_item_id=c.id AND state NOT IN ('suppressed','done'))
           AND NOT EXISTS(SELECT 1 FROM kv_settings WHERE key IN ('publication.rename.v1.'||f.id,'publication.rename.v1.'||k.id))",
         params![old,new], |r| Ok(LocalPair {
            item:r.get(0)?,kind:if r.get::<_,String>(1)?=="movie" {MediaKind::Movie} else {MediaKind::Tv},
            root:PathBuf::from(r.get::<_,String>(2)?),original:PathBuf::from(r.get::<_,String>(3)?),
            kept:PathBuf::from(r.get::<_,String>(4)?),revision:r.get(5)?,languages:(r.get(6)?,r.get(7)?)
         })).optional().map_err(|e| MonarrError::Database(e.to_string()))
    }).await.map(|p| p.filter(|item| {
        owner.is_none_or(|o|o.item_id!=item.item)
            && languages(&item.languages.0).is_some_and(|old| Some(old)==languages(&item.languages.1))
    }))
}

impl LocalPair {
    fn inspect(&self) -> Option<FileIdentity> {
        let roots = std::slice::from_ref(&self.root);
        if self.root.parent().is_none() || !self.root.is_absolute() {
            return None;
        }
        for p in [&self.original, &self.kept] {
            if p.canonicalize().ok()? != *p
                || monarr_core::is_restricted_catalog_path(p)
                || (self.kind == MediaKind::Movie
                    && monarr_core::edition::movie_release_edition(p.file_name()?.to_str()?)
                        .is_some())
            {
                return None;
            }
        }
        let original = StorageEngine::catalog_source_identity(&self.original, roots).ok()?;
        let new = StorageEngine::catalog_source_identity(&self.kept, roots).ok()?;
        (no_sidecars(&self.original)?
            && original.nlink == 1
            && original.ino != 0
            && new.ino != 0
            && (original.dev, original.ino) != (new.dev, new.ino))
            .then_some(original)
    }
}

impl GuardianEngine {
    pub async fn local_pair_eligible(&self, old: &str, new: &str) -> Result<bool> {
        let Some(pair) = pair(&self.db, old, new).await? else {
            return Ok(false);
        };
        if self
            .db
            .ensure_catalog_acquisition_allowed(&pair.item)
            .await
            .is_err()
        {
            return Ok(false);
        }
        tokio::task::spawn_blocking(move || pair.inspect().is_some())
            .await
            .map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub async fn recycle_local_720p(
        &self,
        policy: &StoragePolicy,
        old: &str,
        new: &str,
        bin: &Path,
    ) -> Result<bool> {
        let _lock = self.audit_lock.lock().await;
        let Some(p) = pair(&self.db, old, new).await? else {
            return Ok(false);
        };
        if !policy.enabled
            || !self.storage_recycling_allowed()
            || StoragePolicy::load(&self.db).await? != *policy
            || self.playback_hold().is_none_or(|check| check())
            || self.transfers.qbit_backends().await.is_empty()
        {
            return Ok(false);
        }
        let gate = self.scheduled_write_gate().ok_or_else(held)?;
        let _permit =
            ScheduledWritePermit::acquire(Some(gate.as_ref()), "library_storage", Some(p.kind))
                .await?;
        self.db.ensure_catalog_acquisition_allowed(&p.item).await?;
        StorageEngine::new(self.db.clone())
            .ensure_public_paths(&[&p.original, &p.kept])
            .await?;
        let Some(identity) = p.inspect() else {
            return Ok(false);
        };
        let (Some((a, ra)), Some((b, rb))) = (
            self.db.verified_media_file_revision(old).await?,
            self.db.verified_media_file_revision(new).await?,
        ) else {
            return Ok(false);
        };
        if a.path != p.original || b.path != p.kept {
            return Ok(false);
        }
        let Some((old_px, old_duration)) = stream(bin, &a.path).await else {
            return Ok(false);
        };
        let Some((px, duration)) = stream(bin, &b.path).await else {
            return Ok(false);
        };
        if old_px < 1080 || px != 720 || (duration / old_duration - 1.).abs() > 0.02 {
            return Ok(false);
        }
        let token =
            monarr_core::compute_policy_digest(&json!([old, new, p.revision]).to_string(), None);
        let key = format!("library.storage.recycle.v1.{token}");
        let dest = a
            .path
            .parent()
            .ok_or_else(held)?
            .join(".monarr-recycle")
            .join(&token);
        if self.db.get_kv(&key).await?.is_some()
            || StorageEngine::recycle_file(&a.path, &dest, &identity, false)?
                != RecycleLocation::Original
        {
            return Ok(false);
        }
        let ctx = self.store().load_protected_inode_context().await?;
        if ctx.shared_inodes.contains(&(identity.dev, identity.ino))
            || ctx.crossseed_paths.contains(&a.path)
            || !ctx.library_paths.contains(&a.path)
        {
            return Ok(false);
        }
        let receipt = |state: &str| {
            json!({"state":state,"old":old,"replacement":new,"original":a.path,
            "destination":dest,"identity":identity,"at":Utc::now()})
        };
        self.transfers.verify_unseeded_payload(&identity).await?;
        gate.check_write_authority("library_storage", Some(p.kind))
            .await?;
        self.db.ensure_catalog_acquisition_allowed(&p.item).await?;
        if !self.storage_recycling_allowed()
            || self.transfers.qbit_backends().await.is_empty()
            || self
                .scheduled_write_gate()
                .is_none_or(|g| !Arc::ptr_eq(&g, &gate))
            || StoragePolicy::load(&self.db).await? != *policy
            || pair(&self.db, old, new).await?.as_ref() != Some(&p)
            || p.inspect().as_ref() != Some(&identity)
            || self.playback_hold().is_none_or(|check| check())
        {
            return Err(held());
        }
        self.db.set_kv(&key, &receipt("pending")).await?;
        ra.check_current(&a)?;
        rb.check_current(&b)?;
        if StorageEngine::recycle_file(&a.path, &dest, &identity, true)? != RecycleLocation::Staged
        {
            return Err(held());
        }
        rb.check_current(&b)?;
        if pair(&self.db, old, new).await?.as_ref() != Some(&p)
            || self.db.mark_media_file_superseded(old).await? != 1
        {
            return Err(held());
        }
        self.db.set_kv(&key, &receipt("recycled")).await?;
        Ok(true)
    }
}
