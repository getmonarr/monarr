//! Opt-in, one-item projection of the local proof. A Plex label is never
//! evidence for Monarr, and a matching name is never evidence of ownership.
use super::{
    normalized_origin, sha256_hex, snapshot_kv_key, ServerLibrarySnapshot, KV_ACTIVE_SERVER_SCOPE,
};
use crate::{PathMapper, PlexClient, PlexEngine};
use monarr_core::{MediaKind, MonarrError, PlexConfig, Result};
use monarr_db::{plex::PlexItemRow, rusqlite::params, MediaFileEntry};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

mod metadata;
use metadata::{key, valid_path, Item};

#[cfg(test)]
mod tests;

const LABEL: &str = "✓ Monarr Verified";

fn hold() -> MonarrError {
    hold_code("verification_held")
}
fn hold_code(reason: &'static str) -> MonarrError {
    MonarrError::Policy(format!(
        "Plex verification label held [{reason}]. Check server, library sync, item and file ownership."
    ))
}
fn require(ok: bool) -> Result<()> {
    ok.then_some(()).ok_or_else(hold)
}
fn require_code(ok: bool, reason: &'static str) -> Result<()> {
    ok.then_some(()).ok_or_else(|| hold_code(reason))
}

fn same_file(a: &MediaFileEntry, b: &MediaFileEntry) -> bool {
    a.id == b.id
        && a.catalog_item_id == b.catalog_item_id
        && a.path == b.path
        && a.dev == b.dev
        && a.ino == b.ino
        && a.size_bytes == b.size_bytes
        && a.imported_at == b.imported_at
}

fn mapped_path(cfg: &PlexConfig, path: &str) -> Result<PathBuf> {
    require(valid_path(path))?;
    let mapper = PathMapper::new(cfg.path_mappings.clone());
    let local = PathBuf::from(mapper.map_to_monarr(path));
    require(local.to_str().is_some_and(valid_path) && mapper.map_to_plex(&local) == path)?;
    // Do not resolve conflicting prefixes by insertion order.
    for m in &cfg.path_mappings {
        let src = Path::new(m.monarr_prefix.trim_end_matches('/'));
        let dst = Path::new(m.plex_prefix.trim_end_matches('/'));
        if let Ok(tail) = Path::new(path).strip_prefix(dst) {
            require(src.join(tail) == local)?;
        }
        if let Ok(tail) = local.strip_prefix(src) {
            require(dst.join(tail) == Path::new(path))?;
        }
    }
    Ok(local)
}

struct Scope {
    client: PlexClient,
    cfg: PlexConfig,
    generation: u64,
    machine: String,
    snapshot: ServerLibrarySnapshot,
}

impl Scope {
    async fn load(engine: &PlexEngine) -> Result<Self> {
        let (cfg, generation, _) = engine.scan_snapshot();
        require(cfg.enabled)?;
        let client = engine.client_for(&cfg)?;
        let url = url::Url::parse(client.base_url()).map_err(|_| hold())?;
        require(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
        )?;
        // A missing machine pin in the config is acceptable only when the
        // existing completed sync pinned an exact machine, never an origin.
        let active = engine
            .db
            .get_kv(KV_ACTIVE_SERVER_SCOPE)
            .await?
            .ok_or_else(|| hold_code("server_scope_missing"))?;
        let scope = active
            .as_str()
            .ok_or_else(|| hold_code("server_scope_invalid"))?;
        let machine = scope
            .strip_prefix("machine:")
            .filter(|s| !s.is_empty() && s.trim() == *s)
            .ok_or_else(|| hold_code("machine_scope_required"))?;
        require_code(
            cfg.machine_id.as_deref().is_none_or(|m| m == machine),
            "machine_pin_mismatch",
        )?;
        let snap_key = snapshot_kv_key(&sha256_hex(scope.as_bytes()));
        let snapshot: ServerLibrarySnapshot = serde_json::from_value(
            engine
                .db
                .get_kv(&snap_key)
                .await?
                .ok_or_else(|| hold_code("snapshot_missing"))?,
        )
        .map_err(|_| hold_code("snapshot_invalid"))?;
        require_code(
            snapshot.server_scope == scope
                && snapshot.origin == normalized_origin(client.base_url()),
            "snapshot_scope_mismatch",
        )?;
        Ok(Self {
            client,
            cfg,
            generation,
            machine: machine.into(),
            snapshot,
        })
    }

    fn current(&self, engine: &PlexEngine) -> Result<()> {
        let cfg = engine.current_config();
        require(
            engine.reader_generation.load(Ordering::Acquire) == self.generation
                && crate::same_reader(&cfg, &self.cfg)
                && cfg.sections == self.cfg.sections
                && cfg.path_mappings == self.cfg.path_mappings,
        )
    }

    async fn confirm(&self, engine: &PlexEngine) -> Result<()> {
        require(self.client.identity().await?.machine_identifier == self.machine)?;
        self.current(engine)
    }

    fn anchor(&self, row: &PlexItemRow, owner: &str) -> Result<&str> {
        let section = self
            .snapshot
            .sections
            .get(&row.section_key)
            .ok_or_else(|| hold_code("section_snapshot_missing"))?;
        let id = key(&row.section_key)?
            .parse::<u32>()
            .map_err(|_| hold_code("section_key_invalid"))?;
        require_code(
            self.cfg.sections.is_empty() || self.cfg.sections.contains(&id),
            "section_not_allowed",
        )?;
        require_code(
            row.catalog_item_id.as_deref() == Some(owner),
            "owner_mismatch",
        )?;
        require_code(
            matches!(row.match_confidence.as_deref(), Some("path" | "exact_guid")),
            "match_confidence_insufficient",
        )?;
        require_code(
            section.section_key == row.section_key
                && section.last_complete_sync_at == self.snapshot.updated_at
                && section.item_count == section.rating_keys.len()
                && section
                    .rating_keys
                    .iter()
                    .filter(|v| *v == &row.rating_key)
                    .count()
                    == 1,
            "section_snapshot_incomplete",
        )?;
        section
            .uuid
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| hold_code("section_uuid_missing"))
    }
}

fn receipt_key(scope: &Scope, item: &Item) -> String {
    format!(
        "plex.monarr_verified.v1.{}.{}",
        sha256_hex(scope.snapshot.server_scope.as_bytes()),
        item.rating
    )
}

// Bind acknowledgment to the exact Plex object, observed tag and edit version.
// Losing the response, a manual edit or rating-key reuse cannot adopt a user tag.
fn receipt(scope: &Scope, item: &Item, owner: &str, uuid: &str) -> Value {
    let id = json!([
        scope.snapshot.server_scope,
        scope.snapshot.origin,
        uuid,
        item.section,
        item.rating,
        item.guid,
        item.episode,
        owner,
        item.label_id,
        item.updated,
        LABEL
    ]);
    json!({"binding":sha256_hex(id.to_string().as_bytes())})
}

fn readable(files: &[MediaFileEntry]) -> bool {
    files.iter().all(|file| {
        if !file.path.canonicalize().is_ok_and(|p| p == file.path)
            || !file.path.symlink_metadata().is_ok_and(|m| m.is_file())
        {
            return false;
        }
        let Ok(meta) = std::fs::File::open(&file.path).and_then(|f| f.metadata()) else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (meta.dev(), meta.ino()) != (file.dev, file.ino) {
                return false;
            }
        }
        meta.is_file() && meta.len() == file.size_bytes && meta.len() > 0
    })
}

impl PlexEngine {
    /// Find a unique rating key for this file. A show is only a lookup anchor,
    /// never a target. Avoid loading the full television or movie catalog.
    pub async fn verified_label_targets(&self, file: &MediaFileEntry) -> Result<Vec<String>> {
        let owner = file.catalog_item_id.clone();
        let target_path = file.path.to_string_lossy().into_owned();
        let rows = self.db.with_conn(move |conn| {
            let db_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
            let mut s = conn.prepare_cached(
                "SELECT rating_key FROM plex_items WHERE catalog_item_id=?1
                AND item_type IN ('movie','show','episode') AND match_confidence IN ('path','exact_guid')
                AND (item_type!='episode' OR file_path=?2) LIMIT 17"
            ).map_err(db_err)?;
            let r = s.query_map(params![owner, target_path], |r|r.get::<_,String>(0)).map_err(db_err)?;
            r.collect::<std::result::Result<Vec<_>,_>>().map_err(db_err)
        }).await?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        require(rows.len() <= 16)?;
        let scope = Scope::load(self).await?;
        scope.confirm(self).await?;
        let target = PathMapper::new(scope.cfg.path_mappings.clone()).map_to_plex(&file.path);
        require(mapped_path(&scope.cfg, &target)? == file.path)?;
        let mut found = BTreeSet::new();
        for rating in rows {
            let row = self
                .db
                .get_plex_item_by_rating_key(&rating)
                .await?
                .ok_or_else(hold)?;
            scope.anchor(&row, &file.catalog_item_id)?;
            if row.item_type == "show" {
                if let Some(id) = scope.client.episode_target(&rating, &target).await? {
                    found.insert(id);
                }
            } else if scope
                .client
                .label_item(&rating)
                .await?
                .parts
                .contains(&target)
            {
                found.insert(rating);
            }
        }
        scope.current(self)?;
        require(found.len() <= 1)?;
        Ok(found.into_iter().collect())
    }

    async fn label_proof(
        &self,
        scope: &Scope,
        file: &MediaFileEntry,
        item: &Item,
    ) -> Result<(bool, String)> {
        let owner = &file.catalog_item_id;
        let catalog = self.db.get_catalog_item(owner).await?.ok_or_else(hold)?;
        let row = self.db.get_plex_item_by_rating_key(&item.rating).await?;
        let anchor = match (catalog.kind, &item.episode, row) {
            (MediaKind::Movie, None, Some(row)) if row.item_type == "movie" => row,
            (MediaKind::Tv, Some(_), Some(row)) if row.item_type == "episode" => row,
            (MediaKind::Tv, Some((show, _, _)), None) => {
                let row = self
                    .db
                    .get_plex_item_by_rating_key(show)
                    .await?
                    .ok_or_else(hold)?;
                require(row.item_type == "show")?;
                row
            }
            _ => return Err(hold()),
        };
        let uuid = scope.anchor(&anchor, owner)?;
        require(anchor.section_key == item.section)?;
        let sections = self.db.list_plex_sections().await?;
        let section = sections
            .iter()
            .find(|s| s.section_key == item.section)
            .ok_or_else(hold)?;
        require(
            section.uuid.as_deref() == Some(uuid)
                && section.section_type
                    == if item.episode.is_some() {
                        "show"
                    } else {
                        "movie"
                    },
        )?;
        let files = self.db.list_media_files(Some(owner.clone())).await?;
        let mut matches = Vec::new();
        for path in &item.parts {
            require(
                section
                    .locations
                    .iter()
                    .any(|r| !r.is_empty() && Path::new(path).starts_with(r)),
            )?;
            let local = mapped_path(&scope.cfg, path)?;
            require(local.starts_with(&catalog.root_path) && catalog.root_path.is_absolute())?;
            let current = files.iter().find(|f| f.path == local).ok_or_else(hold)?;
            matches.push(current.clone());
        }
        require(matches.iter().any(|f| same_file(f, file)))?;
        if anchor.item_type != "show" {
            require(anchor.guids.contains(&item.guid))?;
            require(
                matches
                    .iter()
                    .any(|f| f.path.to_str() == anchor.file_path.as_deref()),
            )?;
        }
        if let Some((_, season, episode)) = &item.episode {
            let nodes = self.db.list_catalog_nodes(owner).await?;
            let mut nodes = nodes.iter().filter(|n| {
                n.node_kind.as_str() == "episode"
                    && n.index_number == Some(*season)
                    && n.secondary_index == Some(*episode)
            });
            let node = nodes.next().ok_or_else(hold)?;
            require(
                nodes.next().is_none()
                    && anchor
                        .catalog_node_id
                        .as_ref()
                        .is_none_or(|n| n == &node.id),
            )?;
            for f in &matches {
                let direct = ["episode_file_id", "media_file_id"]
                    .iter()
                    .any(|k| node.domain_meta[*k] == f.id);
                require(
                    direct
                        || self
                            .db
                            .get_media_file_details(&f.id)
                            .await?
                            .is_some_and(|d| d.node_ids.contains(&node.id)),
                )?;
            }
        }
        let ids: Vec<_> = matches.iter().map(|f| f.id.clone()).collect();
        let proof = self.db.monarr_revision_badges(&ids).await?;
        let verified = matches
            .iter()
            .all(|f| proof.get(&f.id).is_some_and(|live| same_file(live, f)));
        // A missing proof could instead mean an offline mount. Never remove
        // a label in that case, nor read through an alias outside the owner.
        require(
            tokio::task::spawn_blocking(move || readable(&matches))
                .await
                .map_err(|_| hold())?,
        )?;
        Ok((verified, uuid.to_owned()))
    }

    /// Reconcile only this explicitly selected file and rating key. Preview
    /// does not change Plex, claim labels, populate a cache, or record a job.
    pub async fn sync_verified_label(
        &self,
        file: &MediaFileEntry,
        rating: &str,
        dry_run: bool,
    ) -> Result<Value> {
        key(rating)?;
        let _writer = self.settings_writer.lock().await;
        let scope = Scope::load(self).await?;
        scope.confirm(self).await?;
        let before = scope.client.label_item(rating).await?;
        let (verified, uuid) = self.label_proof(&scope, file, &before).await?;
        let owner = &file.catalog_item_id;
        let store = receipt_key(&scope, &before);
        let recorded = self.db.get_kv(&store).await?;
        let present = before.label_id.is_some();
        let managed = present && recorded == Some(receipt(&scope, &before, owner, &uuid));
        let change = (verified && !present) || (!verified && managed);
        let action = if change {
            require(!before.locked)?;
            if verified {
                "add"
            } else {
                "remove"
            }
        } else if present && !managed {
            "unmanaged"
        } else {
            "unchanged"
        };
        scope.current(self)?;
        if !dry_run && change {
            // Repeat the bindings immediately before touching the single label.
            let fresh = Scope::load(self).await?;
            require(fresh.machine == scope.machine && fresh.generation == scope.generation)?;
            fresh.confirm(self).await?;
            let sections = fresh.client.sections().await?;
            let mut sections = sections.iter().filter(|s| s.key == before.section);
            let section = sections.next().ok_or_else(hold)?;
            require(
                sections.next().is_none()
                    && section.uuid.as_deref() == Some(uuid.as_str())
                    && section.section_type
                        == if before.episode.is_some() {
                            "show"
                        } else {
                            "movie"
                        }
                    && before.parts.iter().all(|p| {
                        section
                            .locations
                            .iter()
                            .any(|r| !r.is_empty() && Path::new(p).starts_with(r))
                    }),
            )?;
            require(fresh.client.label_item(rating).await? == before)?;
            require(self.label_proof(&fresh, file, &before).await? == (verified, uuid.clone()))?;
            require(self.db.get_kv(&store).await? == recorded)?;
            scope.current(self)?;
            fresh.client.edit_verified_label(&before, verified).await?;
            let after = fresh.client.label_item(rating).await?;
            fresh.confirm(self).await?;
            require(before.confirms(&after, verified))?;
            if verified {
                self.db
                    .set_kv(&store, &receipt(&scope, &after, owner, &uuid))
                    .await?;
            } else {
                self.db.delete_kv(&store).await?;
            }
            require(self.label_proof(&fresh, file, &after).await? == (verified, uuid))?;
        } else if !dry_run && !present && recorded.is_some() {
            // A user removed our tag. Do not later adopt a same-named tag.
            self.db.delete_kv(&store).await?;
        }
        Ok(
            json!({"rating_key":rating,"monarr_verified":verified,"parts":before.parts.len(),
            "action":action,"dry_run":dry_run,"would_change":change,"changed":!dry_run && change,
            "label_present":if !dry_run && change {verified} else {present},
            "managed":if !dry_run && change {verified} else {managed}}),
        )
    }
}
