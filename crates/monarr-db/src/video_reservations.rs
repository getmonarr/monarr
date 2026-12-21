//! Shared video reservation reads for TV and movie preflight and transaction admission.
pub use crate::catalog::tv_identity::acquisition_blocked as tv_acquisition_blocked;
use monarr_core::edition::{movie_release_edition, normalize_movie_edition};
use monarr_core::{MediaKind, MonarrError, Result, TransferBinding};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeSet, HashMap, HashSet};

fn db_err(err: impl std::fmt::Display) -> MonarrError {
    MonarrError::Database(err.to_string())
}

#[path = "reviewed_episodes.rs"]
mod reviewed_episodes;
pub(crate) mod stall_recovery;
pub use reviewed_episodes::pinned_episode_orders;

// Preflight and admission share one decision. An unresolved file selection
// holds the series unless a pinned review can reserve the exact episodes.
fn retained_nodes(conn: &Connection, item: &str) -> Result<Option<HashSet<String>>> {
    let pin = std::env::var("MONARR_EPISODE_SCOPE_SHA256").ok();
    let Some(mut nodes) = reviewed_episodes::reserved(conn, item, pin.as_deref())? else {
        return Ok(None);
    };
    let Some(order_nodes) = crate::episode_orders::reserved(conn, item)? else {
        return Ok(None);
    };
    nodes.extend(order_nodes);
    Ok(Some(nodes))
}

fn quarantined(conn: &Connection, item: &str) -> Result<bool> {
    Ok(retained_nodes(conn, item)?.is_none())
}

/// Read-only preflight for callers that already hold a database snapshot.
/// Writers must still check the selected episodes in their own transaction.
pub fn ensure_catalog_acquisition_allowed(conn: &Connection, item: &str) -> Result<()> {
    if quarantined(conn, item)? {
        return Err(MonarrError::Policy(
            "Acquisition paused for this item pending retained download review".into(),
        ));
    }
    Ok(())
}

impl crate::Database {
    /// Preflight only. Reservation writers recheck the item in their transaction.
    pub async fn ensure_catalog_acquisition_allowed(&self, item: &str) -> Result<()> {
        let item = item.to_owned();
        self.with_conn(move |conn| ensure_catalog_acquisition_allowed(conn, &item))
            .await
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct VersionBands {
    hd: bool,
    uhd: bool,
    unknown: bool,
}

impl VersionBands {
    fn record(&mut self, is_uhd: Option<bool>) {
        match is_uhd {
            Some(false) => self.hd = true,
            Some(true) => self.uhd = true,
            None => self.unknown = true,
        }
    }

    fn any(self) -> bool {
        self.hd || self.uhd || self.unknown
    }

    fn conflicts(self, allow_dual_version: bool, incoming_uhd: Option<bool>) -> bool {
        if !self.any() {
            return false;
        }
        if !allow_dual_version || self.unknown {
            return true;
        }
        match incoming_uhd {
            Some(false) => self.hd,
            Some(true) => self.uhd,
            None => true,
        }
    }
}

fn resolution_is_uhd(raw: Option<&str>) -> Option<bool> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "r2160p" => Some(true),
        "r1080p" | "r720p" | "r576p" | "r480p" => Some(false),
        _ => None,
    }
}

fn parse_node_ids(raw: Option<&str>) -> Option<Vec<String>> {
    let raw = raw?;
    let ids = serde_json::from_str::<Vec<String>>(raw).ok()?;
    if ids.iter().any(|id| id.trim().is_empty()) {
        return None;
    }
    Some(ids)
}

#[derive(Debug, Clone, Default)]
pub struct VideoReservations {
    tv_hold_all: bool,
    movie_hold_all: bool,
    allow_dual_version: bool,
    reserved_nodes: HashSet<String>,
    reserved_standard: VersionBands,
    reserved_editions: HashMap<String, VersionBands>,
}

impl VideoReservations {
    /// Load active, held, unreceipted, and `superseded = 2` reservations for a catalog item.
    pub fn read(conn: &Connection, item_id: &str) -> Result<Self> {
        let (kind, allow_dual_version) = read_item_policy(conn, item_id)?;
        let mut held = read_with_policy(conn, item_id, allow_dual_version, None)?;
        if kind == Some(MediaKind::Tv) {
            held.resolve_tv_scope(conn, item_id, &[])?;
        }
        Ok(held)
    }

    // A season blocks its episodes, and an episode blocks a whole-season grab.
    // Only expand the original claims. Expanding a derived parent again would
    // make a single episode unnecessarily block every sibling.
    fn resolve_tv_scope(
        &mut self,
        conn: &Connection,
        item: &str,
        incoming: &[String],
    ) -> Result<()> {
        if self.tv_hold_all || self.reserved_nodes.is_empty() {
            return Ok(());
        }
        let mut unresolved: HashSet<&str> = self
            .reserved_nodes
            .iter()
            .chain(incoming)
            .map(String::as_str)
            .collect();
        let mut seasons = Vec::new();
        let mut episodes = Vec::new();
        let mut claimed_seasons = HashSet::new();
        let mut child_seasons = HashSet::new();
        let mut derived = HashSet::new();
        let mut stmt = conn
            .prepare_cached(
                "SELECT id, node_kind, index_number, parent_node_id
                 FROM catalog_nodes WHERE catalog_item_id=?1",
            )
            .map_err(db_err)?;
        let mut rows = stmt.query([item]).map_err(db_err)?;
        let mut has_nodes = false;
        while let Some(row) = rows.next().map_err(db_err)? {
            has_nodes = true;
            let id: String = row.get(0).map_err(db_err)?;
            let number: Option<i64> = row.get(2).map_err(db_err)?;
            match row.get::<_, String>(1).map_err(db_err)?.as_str() {
                "season" | "special" => {
                    if number.is_some() {
                        unresolved.remove(id.as_str());
                    }
                    if self.reserved_nodes.contains(&id) {
                        claimed_seasons.extend(number);
                    }
                    seasons.push((id, number));
                }
                "episode" => {
                    let parent = row
                        .get::<_, Option<String>>(3)
                        .map_err(db_err)?
                        .filter(|p| !p.trim().is_empty());
                    if let Some(parent) = &parent {
                        // Some legacy imports only recorded the parent on the child.
                        unresolved.remove(parent.as_str());
                    }
                    if number.is_some() || parent.is_some() {
                        unresolved.remove(id.as_str());
                    }
                    if self.reserved_nodes.contains(&id) {
                        child_seasons.extend(number);
                        derived.extend(parent.iter().cloned());
                    }
                    episodes.push((id, number, parent));
                }
                _ => {}
            }
        }
        // Old, unpopulated catalogs can only compare opaque IDs. Once a tree
        // exists, stale or invalid IDs cannot prove that two scopes are disjoint.
        if has_nodes && !unresolved.is_empty() {
            self.tv_hold_all = true;
            return Ok(());
        }
        for (id, number) in seasons {
            if number.is_some_and(|n| claimed_seasons.contains(&n) || child_seasons.contains(&n)) {
                derived.insert(id);
            }
        }
        for (id, number, parent) in episodes {
            if parent.is_some_and(|p| self.reserved_nodes.contains(&p))
                || number.is_some_and(|n| claimed_seasons.contains(&n))
            {
                derived.insert(id);
            }
        }
        self.reserved_nodes.extend(derived);
        Ok(())
    }

    /// Return blocked TV episode and season IDs, or `None` for an unknown scope.
    pub fn tv_nodes(self) -> Option<HashSet<String>> {
        if self.tv_hold_all {
            None
        } else {
            Some(self.reserved_nodes)
        }
    }

    /// Return `true` if an existing reservation blocks grabbing or admitting this movie target.
    pub fn blocks_movie(
        &self,
        release_title: &str,
        target_node_ids: &[String],
        incoming_uhd: Option<bool>,
    ) -> bool {
        if self.movie_hold_all
            || release_title.trim().is_empty()
            || target_node_ids
                .iter()
                .any(|id| id.trim().is_empty() || self.reserved_nodes.contains(id))
        {
            return true;
        }
        match movie_release_edition(release_title) {
            Some(ed) => self
                .reserved_editions
                .get(&ed)
                .is_some_and(|bands| bands.conflicts(self.allow_dual_version, incoming_uhd)),
            None => self
                .reserved_standard
                .conflicts(self.allow_dual_version, incoming_uhd),
        }
    }
}

fn read_item_policy(conn: &Connection, item_id: &str) -> Result<(Option<MediaKind>, bool)> {
    let row: Option<(String, bool)> = conn
        .query_row(
            "SELECT kind,
                    coalesce(
                        json_valid(metadata_json)
                        AND json_type(metadata_json, '$.allow_dual_version') = 'true',
                        0
                    )
             FROM catalog_items
             WHERE id = ?1",
            [item_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db_err)?;
    match row {
        Some((kind_raw, allow_dual)) => Ok((MediaKind::parse(&kind_raw), allow_dual)),
        None => Ok((None, false)),
    }
}

fn canonical_node_set(node_ids: &[String]) -> Option<BTreeSet<String>> {
    if node_ids.iter().any(|id| id.trim().is_empty()) {
        return None;
    }
    Some(node_ids.iter().cloned().collect())
}

fn target_values_match(
    kind: MediaKind,
    expected_item_id: &str,
    expected_nodes: &BTreeSet<String>,
    expected_edition: &Option<String>,
    actual_item_id: &str,
    actual_nodes: Option<Vec<String>>,
    actual_title: Option<&str>,
) -> bool {
    if actual_item_id != expected_item_id {
        return false;
    }
    let Some(actual_nodes) = actual_nodes else {
        return false;
    };
    let Some(actual_node_set) = canonical_node_set(&actual_nodes) else {
        return false;
    };
    if &actual_node_set != expected_nodes {
        return false;
    }
    if kind == MediaKind::Movie {
        let Some(title) = actual_title.filter(|t| !t.trim().is_empty()) else {
            return false;
        };
        if &movie_release_edition(title) != expected_edition {
            return false;
        }
    }
    true
}

fn can_ignore_same_hash(
    conn: &Connection,
    binding: &TransferBinding,
    kind: MediaKind,
    hash: &str,
) -> Result<bool> {
    let Some(expected_nodes) = canonical_node_set(&binding.node_ids) else {
        return Ok(false);
    };
    let expected_edition = if kind == MediaKind::Movie {
        if binding.release_title.trim().is_empty() {
            return Ok(false);
        }
        movie_release_edition(&binding.release_title)
    } else {
        None
    };

    let mut active_explicit_jobs = HashSet::new();
    let mut attempt_stmt = conn
        .prepare_cached(
            "SELECT job_id, explicit_owner, target_json
             FROM torrent_attempts
             WHERE lower(info_hash) = lower(?1)
               AND ended_at IS NULL",
        )
        .map_err(db_err)?;
    let attempt_rows = attempt_stmt
        .query_map([hash], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(db_err)?;
    for row in attempt_rows {
        let (job_id, explicit_owner, target_json) = row.map_err(db_err)?;
        if !explicit_owner {
            return Ok(false);
        }
        let Ok(serde_json::Value::Object(obj)) =
            serde_json::from_str::<serde_json::Value>(&target_json)
        else {
            return Ok(false);
        };
        let Some(actual_item_id) = obj.get("catalog_item_id").and_then(|v| v.as_str()) else {
            return Ok(false);
        };
        let actual_nodes = obj
            .get("node_ids")
            .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok());
        let actual_title = obj.get("release_title").and_then(|v| v.as_str());
        if !target_values_match(
            kind,
            &binding.catalog_item_id,
            &expected_nodes,
            &expected_edition,
            actual_item_id,
            actual_nodes,
            actual_title,
        ) {
            return Ok(false);
        }
        active_explicit_jobs.insert(job_id);
    }

    let mut binding_stmt = conn
        .prepare_cached(
            "SELECT b.attempt_id, b.state, b.catalog_item_id, b.node_ids_json, b.release_title
             FROM transfer_bindings b
             WHERE lower(b.info_hash) = lower(?1)
               AND (
                   (b.state = 'held' AND NOT (
                       b.attempt_id <> ''
                       AND EXISTS (
                           SELECT 1 FROM torrent_attempts a
                           WHERE a.job_id = b.attempt_id
                             AND a.info_hash = b.info_hash COLLATE NOCASE
                             AND a.ended_at IS NOT NULL
                       )
                   ))
                   OR (
                       b.blocklisted = 0
                       AND b.state IN ('snatched', 'downloading', 'ready_to_import', 'stalled', 'pending_unpack')
                   )
               )",
        )
        .map_err(db_err)?;
    let binding_rows = binding_stmt
        .query_map([hash], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(db_err)?;
    for row in binding_rows {
        let (attempt_id, state, actual_item_id, node_ids_raw, actual_title) =
            row.map_err(db_err)?;
        if state == "held"
            || attempt_id.trim().is_empty()
            || !active_explicit_jobs.contains(&attempt_id)
        {
            return Ok(false);
        }
        let actual_nodes = parse_node_ids(Some(&node_ids_raw));
        if !target_values_match(
            kind,
            &binding.catalog_item_id,
            &expected_nodes,
            &expected_edition,
            &actual_item_id,
            actual_nodes,
            Some(&actual_title),
        ) {
            return Ok(false);
        }
    }

    Ok(true)
}

fn read_with_policy(
    conn: &Connection,
    item_id: &str,
    allow_dual_version: bool,
    ignore_same_hash: Option<&str>,
) -> Result<VideoReservations> {
    let Some(reserved_nodes) = retained_nodes(conn, item_id)? else {
        return Ok(VideoReservations {
            tv_hold_all: true,
            movie_hold_all: true,
            ..Default::default()
        });
    };
    let mut reservations = VideoReservations {
        allow_dual_version,
        reserved_nodes,
        ..Default::default()
    };

    let mut stmt = conn
        .prepare_cached(
            "SELECT b.node_ids_json,
                    b.release_title,
                    NULL,
                    CASE WHEN json_valid(b.grab_explanation_json)
                              AND json_type(b.grab_explanation_json, '$.parsed.resolution') = 'text'
                         THEN json_extract(b.grab_explanation_json, '$.parsed.resolution')
                         ELSE NULL END
             FROM transfer_bindings b
             WHERE b.catalog_item_id = ?1
               AND (
                   (b.state = 'held' AND NOT (
                       b.attempt_id <> ''
                       AND EXISTS (
                           SELECT 1 FROM torrent_attempts a
                           WHERE a.job_id = b.attempt_id
                             AND a.info_hash = b.info_hash COLLATE NOCASE
                             AND a.ended_at IS NOT NULL
                       )
                   ))
                   OR (
                       b.blocklisted = 0
                       AND b.state IN ('snatched', 'downloading', 'ready_to_import', 'stalled', 'pending_unpack')
                       AND (?2 IS NULL OR lower(b.info_hash) <> lower(?2))
                   )
               )
             UNION ALL
             SELECT CASE WHEN json_valid(a.target_json)
                              AND json_type(a.target_json, '$.node_ids') = 'array'
                         THEN json_extract(a.target_json, '$.node_ids')
                         ELSE NULL END,
                    CASE WHEN json_valid(a.target_json)
                              AND json_type(a.target_json, '$.release_title') = 'text'
                         THEN json_extract(a.target_json, '$.release_title')
                         ELSE NULL END,
                    NULL,
                    CASE WHEN json_valid(a.target_json)
                              AND json_type(a.target_json, '$.grab_explanation.parsed.resolution') = 'text'
                         THEN json_extract(a.target_json, '$.grab_explanation.parsed.resolution')
                         ELSE NULL END
             FROM torrent_attempts a
             WHERE a.ended_at IS NULL
               AND a.remote_id IS NULL
               AND (?2 IS NULL OR lower(a.info_hash) <> lower(?2))
               AND CASE WHEN json_valid(a.target_json)
                        THEN json_extract(a.target_json, '$.catalog_item_id') = ?1
                        ELSE 1 END
             UNION ALL
             SELECT d.node_ids_json,
                    coalesce(d.scene_name, f.path),
                    d.edition,
                    NULL
             FROM media_files f
             LEFT JOIN media_file_details d ON d.media_file_id = f.id
             WHERE f.catalog_item_id = ?1
               AND f.superseded = 2",
        )
        .map_err(db_err)?;

    let rows = stmt
        .query_map(params![item_id, ignore_same_hash], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(db_err)?;

    for row in rows {
        let (node_ids_raw, title_hint, explicit_edition, res_raw) = row.map_err(db_err)?;
        let parsed_nodes = parse_node_ids(node_ids_raw.as_deref());
        match parsed_nodes.as_ref() {
            Some(ids) if !ids.is_empty() => {
                reservations.reserved_nodes.extend(ids.iter().cloned());
            }
            _ => {
                reservations.tv_hold_all = true;
            }
        }

        // For movies, NULL node_ids_json is valid (e.g. superseded=2 without details),
        // whereas non-NULL malformed JSON or empty node IDs fail closed.
        let movie_nodes = match node_ids_raw.as_deref() {
            None => Some(Vec::new()),
            Some(_) => parsed_nodes,
        };
        let Some(_) = movie_nodes else {
            reservations.movie_hold_all = true;
            continue;
        };

        let band = resolution_is_uhd(res_raw.as_deref());
        let edition = normalize_movie_edition(explicit_edition.as_deref()).or_else(|| {
            title_hint
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .and_then(movie_release_edition)
        });

        if let Some(ed) = edition {
            reservations
                .reserved_editions
                .entry(ed)
                .or_default()
                .record(band);
        } else if title_hint.as_deref().is_some_and(|t| !t.trim().is_empty()) {
            reservations.reserved_standard.record(band);
        } else {
            reservations.movie_hold_all = true;
        }
    }

    Ok(reservations)
}

/// Check whether admitting `binding` conflicts with existing durable video reservations.
pub(crate) fn conflicts(
    conn: &Connection,
    binding: &TransferBinding,
    allow_same_hash: bool,
) -> Result<bool> {
    let (Some(kind), allow_dual_version) = read_item_policy(conn, &binding.catalog_item_id)? else {
        return Ok(false);
    };
    if !matches!(kind, MediaKind::Tv | MediaKind::Movie) {
        return Ok(false);
    }
    let same_hash = allow_same_hash
        .then_some(binding.info_hash.trim())
        .filter(|h| !h.is_empty());
    if let Some(hash) = same_hash {
        if !can_ignore_same_hash(conn, binding, kind, hash)? {
            return Ok(true);
        }
    }
    let mut reservations = read_with_policy(
        conn,
        &binding.catalog_item_id,
        allow_dual_version,
        same_hash,
    )?;
    match kind {
        MediaKind::Tv => {
            reservations.resolve_tv_scope(conn, &binding.catalog_item_id, &binding.node_ids)?;
            let Some(reserved) = reservations.tv_nodes() else {
                return Ok(true);
            };
            // The target may have gained coverage under another series or
            // episode while we fetched the release. Recheck inside the claim.
            if crate::catalog::tv_identity::acquisition_blocked(
                conn,
                &binding.catalog_item_id,
                &binding.node_ids,
            )? {
                return Ok(true);
            }
            if binding.node_ids.is_empty() || binding.node_ids.iter().any(|id| id.trim().is_empty())
            {
                return Ok(!reserved.is_empty());
            }
            Ok(binding.node_ids.iter().any(|id| reserved.contains(id)))
        }
        MediaKind::Movie => {
            if binding.release_title.trim().is_empty() {
                return Ok(true);
            }
            let incoming_uhd = resolution_is_uhd(
                binding
                    .grab_explanation
                    .get("parsed")
                    .and_then(|p| p.get("resolution"))
                    .and_then(|r| r.as_str()),
            );
            Ok(reservations.blocks_movie(&binding.release_title, &binding.node_ids, incoming_uhd))
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod regression_tests {
    use super::*;
    use crate::Database;
    use chrono::Utc;
    use monarr_core::{
        CatalogItem, CatalogNode, CatalogNodeKind, NodeStatus, TransferBackendKind,
        TransferBindingState,
    };
    use serde_json::json;
    use std::path::Path;
    use tempfile::tempdir;

    fn movie(id: &str, root: &Path, metadata_json: serde_json::Value) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.into(),
            kind: MediaKind::Movie,
            title: "Fixture Movie".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: root.to_path_buf(),
            status: "wanted".into(),
            metadata_json,
            created_at: now,
            updated_at: now,
        }
    }

    fn tv(id: &str, root: &Path) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: id.into(),
            kind: MediaKind::Tv,
            title: "Fixture Show".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: root.to_path_buf(),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn ep_node(id: &str, item_id: &str, ep: i32) -> CatalogNode {
        let now = Utc::now();
        CatalogNode {
            id: id.into(),
            catalog_item_id: item_id.into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(ep),
            title: format!("S01E{ep:02}"),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn binding(
        id: &str,
        info_hash: &str,
        item_id: &str,
        node_ids: Vec<String>,
        release_title: &str,
        resolution: Option<&str>,
    ) -> TransferBinding {
        let now = Utc::now();
        let grab_explanation = match resolution {
            Some(res) => json!({ "parsed": { "resolution": res } }),
            None => json!({}),
        };
        TransferBinding {
            id: id.into(),
            info_hash: info_hash.into(),
            catalog_item_id: item_id.into(),
            node_ids,
            indexer_id: Some("idx-1".into()),
            release_title: release_title.into(),
            grab_score: Some(100),
            grab_cf_score: 0,
            grab_explanation,
            state: TransferBindingState::Snatched,
            hnr_protected: false,
            blocklisted: false,
            blocklist_reason: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn movie_with_nodes_records_standard_and_absent_title_is_conservative() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("movie-nodes.db"))?;
        db.upsert_catalog_item(&movie("mv-std", dir.path(), json!({})))
            .await?;
        db.upsert_catalog_item(&movie("mv-blank", dir.path(), json!({})))
            .await?;

        let with_nodes_std = binding(
            "bt-nodes-std",
            &"10".repeat(20),
            "mv-std",
            vec!["node-1".into()],
            "Fixture.Movie.2024.1080p.BluRay-GRP",
            Some("r1080p"),
        );
        db.reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "qbit-1",
            None,
            &with_nodes_std,
            false,
        )
        .await?;

        let nodeless_std = binding(
            "bt-nodeless-std",
            &"11".repeat(20),
            "mv-std",
            Vec::new(),
            "Fixture.Movie.2024.1080p.WEB-DL-ALT",
            Some("r1080p"),
        );
        assert!(db
            .reserve_torrent_target(
                TransferBackendKind::Qbittorrent,
                "qbit-2",
                None,
                &nodeless_std,
                false
            )
            .await
            .is_err());

        let with_nodes_blank = binding(
            "bt-nodes-blank",
            &"12".repeat(20),
            "mv-blank",
            vec!["node-2".into()],
            "   ",
            Some("r1080p"),
        );
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,node_ids_json,release_title,grab_explanation_json,state,created_at,updated_at)
                 VALUES('legacy-blank',?1,'mv-blank','[\"node-2\"]','', '{}','snatched','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                [&"13".repeat(20)],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            let res = VideoReservations::read(conn, "mv-blank")?;
            assert!(res.blocks_movie("Fixture.Movie.2024.Directors.Cut.1080p", &[], Some(false)));
            assert!(res.blocks_movie("", &["node-3".into()], Some(false)));
            assert!(conflicts(conn, &with_nodes_blank, false)?);
            Ok(())
        })
        .await?;

        Ok(())
    }

    #[tokio::test]
    async fn allow_dual_version_requires_true_boolean_and_explicit_resolution() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("dual-bool.db"))?;
        db.upsert_catalog_item(&movie(
            "mv-int",
            dir.path(),
            json!({ "allow_dual_version": 1 }),
        ))
        .await?;
        db.upsert_catalog_item(&movie(
            "mv-bool",
            dir.path(),
            json!({ "allow_dual_version": true }),
        ))
        .await?;

        let int_hd = binding(
            "bt-int-hd",
            &"20".repeat(20),
            "mv-int",
            Vec::new(),
            "Fixture.Movie.2024.1080p.BluRay-GRP",
            Some("r1080p"),
        );
        db.reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "qbit-1",
            None,
            &int_hd,
            false,
        )
        .await?;
        let int_uhd = binding(
            "bt-int-uhd",
            &"21".repeat(20),
            "mv-int",
            Vec::new(),
            "Fixture.Movie.2024.2160p.UHD.BluRay-GRP",
            Some("r2160p"),
        );
        assert!(db
            .reserve_torrent_target(
                TransferBackendKind::Qbittorrent,
                "qbit-2",
                None,
                &int_uhd,
                false
            )
            .await
            .is_err());

        let bool_hd = binding(
            "bt-bool-hd",
            &"22".repeat(20),
            "mv-bool",
            Vec::new(),
            "Fixture.Movie.2024.1080p.BluRay-GRP",
            Some("r1080p"),
        );
        db.reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "qbit-1",
            None,
            &bool_hd,
            false,
        )
        .await?;
        let bool_uhd_unparsed = binding(
            "bt-bool-uhd-none",
            &"23".repeat(20),
            "mv-bool",
            Vec::new(),
            "Fixture.Movie.2024.2160p.UHD.BluRay-GRP",
            None,
        );
        assert!(db
            .reserve_torrent_target(
                TransferBackendKind::Qbittorrent,
                "qbit-2",
                None,
                &bool_uhd_unparsed,
                false
            )
            .await
            .is_err());
        let bool_uhd = binding(
            "bt-bool-uhd",
            &"24".repeat(20),
            "mv-bool",
            Vec::new(),
            "Fixture.Movie.2024.2160p.UHD.BluRay-GRP",
            Some("r2160p"),
        );
        db.reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "qbit-2",
            None,
            &bool_uhd,
            false,
        )
        .await?;

        Ok(())
    }

    #[tokio::test]
    async fn retained_missing_selection_quarantines_only_its_catalog_item() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("quarantine.db"))?;
        db.upsert_catalog_item(&tv("show", dir.path())).await?;
        db.upsert_catalog_node(&ep_node("other-episode", "show", 2))
            .await?;
        db.upsert_catalog_item(&movie("pilot", dir.path(), json!({})))
            .await?;
        db.with_conn(|conn| {
            conn.execute_batch(
                "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,node_ids_json,
                    release_title,state,created_at,updated_at)
                 VALUES ('old','old-hash','show','[\"episode-1\"]','Old','seeding','1','1');
                 INSERT INTO transfer_resolution_holds VALUES ('binding','old','unresolved');",
            )
            .map_err(db_err)
        })
        .await?;
        // A database without retained custody keeps its original behavior.
        db.ensure_catalog_acquisition_allowed("show").await?;
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO kv_settings VALUES ('guardian.pack_conflict.v1.old','{}','1')",
                [],
            )
            .map_err(db_err)?;
            assert!(quarantined(conn, "show")?);
            assert!(!quarantined(conn, "pilot")?);
            conn.execute(
                "DELETE FROM kv_settings WHERE key='guardian.pack_conflict.v1.old'",
                [],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO kv_settings VALUES ('bt.retained.v1','{}','1')",
                [],
            )
            .map_err(db_err)?;
            assert!(VideoReservations::read(conn, "show")?.tv_nodes().is_none());
            Ok(())
        })
        .await?;
        db.ensure_catalog_acquisition_allowed("pilot").await?;
        let incoming = binding(
            "new",
            &"ab".repeat(20),
            "show",
            vec!["other-episode".into()],
            "Show.S01E02",
            None,
        );
        let client = TransferBackendKind::Qbittorrent;
        let denied = |error: MonarrError| {
            assert!(matches!(error, MonarrError::Policy(s) if s.contains("retained download")));
        };
        denied(
            db.ensure_catalog_acquisition_allowed("show")
                .await
                .unwrap_err(),
        );
        denied(
            db.reserve_canonical_release(
                "rss",
                None,
                None,
                "Show.S01E02",
                Some(&incoming.info_hash),
                None,
                false,
                Some("show"),
            )
            .await
            .unwrap_err(),
        );
        denied(
            db.reserve_torrent_target(client, "qbit", None, &incoming, true)
                .await
                .unwrap_err(),
        );
        denied(
            db.reserve_replacement_torrent(client, "qbit", None, &"cd".repeat(20), &incoming)
                .await
                .unwrap_err(),
        );
        denied(
            db.bind_usenet_intent("usenet", &incoming)
                .await
                .unwrap_err(),
        );
        db.with_conn(|conn| {
            let clean: bool = conn
                .query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM release_reservations)
                     AND NOT EXISTS(SELECT 1 FROM torrent_attempts)
                     AND NOT EXISTS(SELECT 1 FROM usenet_jobs)
                     AND (SELECT count(*) FROM transfer_bindings)=1
                     AND (SELECT count(*) FROM transfer_resolution_holds)=1",
                    [],
                    |row| row.get(0),
                )
                .map_err(db_err)?;
            assert!(clean);
            conn.execute(
                "INSERT INTO transfer_file_bindings(info_hash,file_index,relative_path,
                         size_bytes,catalog_item_id,match_source,confidence,updated_at,binding_id)
                         VALUES ('old-hash',0,'episode.mkv',1,'show','metainfo_slot',1,'1','old')",
                [],
            )
            .map_err(db_err)?;
            Ok(())
        })
        .await?;
        db.ensure_catalog_acquisition_allowed("show").await
    }

    #[tokio::test]
    async fn same_hash_explicit_fences_conflicts_manual_legacy_and_held() -> Result<()> {
        let dir = tempdir()?;
        let db = Database::open(&dir.path().join("same-hash.db"))?;
        db.upsert_catalog_item(&tv("tv-1", dir.path())).await?;
        db.upsert_catalog_item(&tv("tv-2", dir.path())).await?;
        db.upsert_catalog_node(&ep_node("ep-1", "tv-1", 1)).await?;
        db.upsert_catalog_node(&ep_node("ep-2", "tv-1", 2)).await?;
        db.upsert_catalog_node(&ep_node("ep-3", "tv-2", 1)).await?;
        db.upsert_catalog_item(&movie("mv-1", dir.path(), json!({})))
            .await?;

        // Canonical node set equivalence across independent explicit clients.
        let exp_hash = "30".repeat(20);
        let b1 = binding(
            "bt-exp-1",
            &exp_hash,
            "tv-1",
            vec!["ep-1".into(), "ep-2".into()],
            "Show.S01.1080p-GRP",
            Some("r1080p"),
        );
        let b2 = binding(
            "bt-exp-2",
            &exp_hash,
            "tv-1",
            vec!["ep-2".into(), "ep-1".into()],
            "Show.S01.1080p-GRP",
            Some("r1080p"),
        );
        db.reserve_torrent_target(TransferBackendKind::Qbittorrent, "qbit-1", None, &b1, true)
            .await?;
        db.reserve_torrent_target(TransferBackendKind::Qbittorrent, "qbit-2", None, &b2, true)
            .await?;

        // Conflicting catalog item or movie edition on same explicit hash is fenced.
        let b_other_item = binding(
            "bt-exp-other-item",
            &exp_hash,
            "tv-2",
            vec!["ep-3".into()],
            "Show2.S01E01.1080p-GRP",
            Some("r1080p"),
        );
        assert!(db
            .reserve_torrent_target(
                TransferBackendKind::Qbittorrent,
                "qbit-3",
                None,
                &b_other_item,
                true
            )
            .await
            .is_err());

        let mv_hash = "31".repeat(20);
        let mv_std = binding(
            "bt-mv-std",
            &mv_hash,
            "mv-1",
            Vec::new(),
            "Fixture.Movie.2024.1080p.BluRay-GRP",
            Some("r1080p"),
        );
        let mv_dc = binding(
            "bt-mv-dc",
            &mv_hash,
            "mv-1",
            Vec::new(),
            "Fixture.Movie.2024.Directors.Cut.1080p.BluRay-GRP",
            Some("r1080p"),
        );
        db.reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "qbit-1",
            None,
            &mv_std,
            true,
        )
        .await?;
        assert!(db
            .reserve_torrent_target(
                TransferBackendKind::Qbittorrent,
                "qbit-2",
                None,
                &mv_dc,
                true
            )
            .await
            .is_err());

        // Manual active owner fences explicit same-hash admission.
        let manual_hash = "32".repeat(20);
        db.reserve_manual_torrent(
            TransferBackendKind::Qbittorrent,
            "qbit-1",
            None,
            &manual_hash,
        )
        .await?;
        let mv_manual = binding(
            "bt-mv-manual",
            &manual_hash,
            "mv-1",
            Vec::new(),
            "Fixture.Movie.2024.Extended.1080p-GRP",
            Some("r1080p"),
        );
        assert!(db
            .reserve_torrent_target(
                TransferBackendKind::Qbittorrent,
                "qbit-2",
                None,
                &mv_manual,
                true
            )
            .await
            .is_err());

        // Active legacy binding without attempt proof fences explicit same-hash admission.
        let legacy_hash = "33".repeat(20);
        let mv_legacy = binding(
            "bt-mv-legacy",
            &legacy_hash,
            "mv-1",
            Vec::new(),
            "Fixture.Movie.2024.Unrated.1080p-GRP",
            Some("r1080p"),
        );
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,node_ids_json,release_title,grab_explanation_json,state,attempt_id,created_at,updated_at)
                 VALUES('legacy-1',?1,'mv-1','[]','Fixture.Movie.2024.Unrated.1080p-GRP','{}','snatched','','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
                [&legacy_hash],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            assert!(conflicts(conn, &mv_legacy, true)?);
            Ok(())
        })
        .await?;

        Ok(())
    }
}
