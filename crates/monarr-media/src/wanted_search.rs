#[cfg(feature = "tv")]
pub(crate) mod recovery_manifest;
mod repair;
#[cfg(feature = "tv")]
pub(crate) mod stall;
#[cfg(any(feature = "tv", feature = "movies"))]
pub(crate) mod storage;

#[cfg(any(feature = "tv", feature = "movies"))]
use crate::sonarr_radarr::InteractiveSearchRequest;
use crate::MediaManager;
#[cfg(any(feature = "tv", feature = "movies"))]
use chrono::{DateTime, Duration as ChronoDuration, Utc};
#[cfg(feature = "movies")]
use monarr_arr::domains::radarr::{RadarrDomain, RadarrMovieMeta};
#[cfg(any(feature = "tv", feature = "movies"))]
use monarr_core::config::DomainAutomationConfig;
#[cfg(feature = "tv")]
use monarr_core::CatalogNodeKind;
#[cfg(any(feature = "tv", feature = "movies"))]
use monarr_core::IndexerSearchIntent;
#[cfg(any(feature = "tv", feature = "movies"))]
use monarr_core::{CatalogItem, CatalogNode, NodeStatus};
use monarr_core::{MediaKind, MonarrError, Result, StorageResolution, STORAGE_POLICY_KEY};
#[cfg(any(feature = "tv", feature = "movies"))]
use monarr_db::rusqlite::params;
#[cfg(any(feature = "tv", feature = "movies"))]
use monarr_db::video_reservations::VideoReservations;
#[cfg(feature = "movies")]
use monarr_scoring::{parse_movie_title, ArrQuality};
use serde::Serialize;
use serde_json::{json, Value};
#[cfg(any(feature = "tv", feature = "movies"))]
use sha2::{Digest, Sha256};
#[cfg(feature = "tv")]
use std::collections::HashSet;
#[cfg(feature = "movies")]
use tokio_util::sync::CancellationToken;

const MIN_LIMIT: usize = 1;
const MAX_LIMIT: usize = 25;
const CURSOR_PREFIX: &str = "ws1:";
const CURSOR_V2_PREFIX: &str = "ws2:";

#[derive(Debug, Clone, PartialEq, Eq)]
enum WantedCursor {
    Deferred(usize),
    Main {
        catalog_item_id: String,
        node_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WantedTarget {
    catalog_item_id: String,
    node_id: Option<String>,
}

impl WantedTarget {
    fn sort_key(&self) -> (&str, &str) {
        (
            self.catalog_item_id.as_str(),
            self.node_id.as_deref().unwrap_or(""),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum WantedOutcome {
    Preview,
    Grabbed,
    NoMatch,
    Held,
    Deferred,
}

#[derive(Debug, Clone, Serialize)]
struct WantedSearchItemResult {
    catalog_item_id: String,
    node_id: Option<String>,
    outcome: WantedOutcome,
}

fn encode_cursor_v2(kind: MediaKind, cursor: &WantedCursor) -> String {
    let raw = match cursor {
        WantedCursor::Deferred(idx) => format!("{}\0d\0{idx}", kind.as_str()),
        WantedCursor::Main {
            catalog_item_id,
            node_id,
        } => format!(
            "{}\0m\0{}\0{}",
            kind.as_str(),
            catalog_item_id,
            node_id.as_deref().unwrap_or("")
        ),
    };
    let mut out = String::with_capacity(CURSOR_V2_PREFIX.len() + raw.len() * 2);
    out.push_str(CURSOR_V2_PREFIX);
    for byte in raw.as_bytes() {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
fn encode_cursor(kind: MediaKind, catalog_item_id: &str, node_id: Option<&str>) -> String {
    encode_cursor_v2(
        kind,
        &WantedCursor::Main {
            catalog_item_id: catalog_item_id.to_string(),
            node_id: node_id.map(str::to_owned),
        },
    )
}

fn decode_cursor(kind: MediaKind, raw: &str) -> Result<WantedCursor> {
    if let Some(hex) = raw.strip_prefix(CURSOR_V2_PREFIX) {
        if hex.is_empty() || !hex.len().is_multiple_of(2) {
            return Err(MonarrError::Parse("invalid 'after' cursor".into()));
        }
        let mut bytes = Vec::with_capacity(hex.len() / 2);
        for pair in hex.as_bytes().as_chunks::<2>().0 {
            let s = std::str::from_utf8(pair)
                .map_err(|_| MonarrError::Parse("invalid 'after' cursor".into()))?;
            let b = u8::from_str_radix(s, 16)
                .map_err(|_| MonarrError::Parse("invalid 'after' cursor".into()))?;
            bytes.push(b);
        }
        let decoded = String::from_utf8(bytes)
            .map_err(|_| MonarrError::Parse("invalid 'after' cursor".into()))?;
        let mut parts = decoded.split('\0');
        let cursor_kind = parts
            .next()
            .ok_or_else(|| MonarrError::Parse("invalid 'after' cursor".into()))?;
        let phase = parts
            .next()
            .ok_or_else(|| MonarrError::Parse("invalid 'after' cursor".into()))?;
        if cursor_kind != kind.as_str() {
            return Err(MonarrError::Parse("invalid 'after' cursor".into()));
        }
        return match phase {
            "d" => {
                let idx_s = parts
                    .next()
                    .ok_or_else(|| MonarrError::Parse("invalid 'after' cursor".into()))?;
                if parts.next().is_some() {
                    return Err(MonarrError::Parse("invalid 'after' cursor".into()));
                }
                let idx = idx_s
                    .parse::<usize>()
                    .map_err(|_| MonarrError::Parse("invalid 'after' cursor".into()))?;
                Ok(WantedCursor::Deferred(idx))
            }
            "m" => {
                let item_id = parts
                    .next()
                    .ok_or_else(|| MonarrError::Parse("invalid 'after' cursor".into()))?;
                let node_id = parts
                    .next()
                    .ok_or_else(|| MonarrError::Parse("invalid 'after' cursor".into()))?;
                if parts.next().is_some() || item_id.trim().is_empty() {
                    return Err(MonarrError::Parse("invalid 'after' cursor".into()));
                }
                let node_opt = if node_id.is_empty() {
                    None
                } else {
                    if kind == MediaKind::Movie {
                        return Err(MonarrError::Parse("invalid 'after' cursor".into()));
                    }
                    Some(node_id.to_string())
                };
                Ok(WantedCursor::Main {
                    catalog_item_id: item_id.to_string(),
                    node_id: node_opt,
                })
            }
            _ => Err(MonarrError::Parse("invalid 'after' cursor".into())),
        };
    }

    let hex = raw
        .strip_prefix(CURSOR_PREFIX)
        .ok_or_else(|| MonarrError::Parse("invalid 'after' cursor".into()))?;
    if hex.is_empty() || !hex.len().is_multiple_of(2) {
        return Err(MonarrError::Parse("invalid 'after' cursor".into()));
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().as_chunks::<2>().0 {
        let s = std::str::from_utf8(pair)
            .map_err(|_| MonarrError::Parse("invalid 'after' cursor".into()))?;
        let b = u8::from_str_radix(s, 16)
            .map_err(|_| MonarrError::Parse("invalid 'after' cursor".into()))?;
        bytes.push(b);
    }
    let decoded = String::from_utf8(bytes)
        .map_err(|_| MonarrError::Parse("invalid 'after' cursor".into()))?;
    let mut parts = decoded.split('\0');
    let cursor_kind = parts
        .next()
        .ok_or_else(|| MonarrError::Parse("invalid 'after' cursor".into()))?;
    let item_id = parts
        .next()
        .ok_or_else(|| MonarrError::Parse("invalid 'after' cursor".into()))?;
    let node_id = parts
        .next()
        .ok_or_else(|| MonarrError::Parse("invalid 'after' cursor".into()))?;
    if parts.next().is_some() || cursor_kind != kind.as_str() || item_id.trim().is_empty() {
        return Err(MonarrError::Parse("invalid 'after' cursor".into()));
    }
    let node_opt = if node_id.is_empty() {
        None
    } else {
        if kind == MediaKind::Movie {
            return Err(MonarrError::Parse("invalid 'after' cursor".into()));
        }
        Some(node_id.to_string())
    };
    Ok(WantedCursor::Main {
        catalog_item_id: item_id.to_string(),
        node_id: node_opt,
    })
}

#[cfg(any(feature = "tv", feature = "movies"))]
const SELECTION_REVISION_DOMAIN: &[u8] = b"monarr.wanted_search.selection.v1";

#[cfg(any(feature = "tv", feature = "movies"))]
fn is_valid_selection_revision(rev: &str) -> bool {
    rev.len() == 64 && rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(any(feature = "tv", feature = "movies"))]
fn update_len_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

#[cfg(any(feature = "tv", feature = "movies"))]
fn update_opt_str(hasher: &mut Sha256, opt: Option<&str>) {
    match opt {
        Some(s) => {
            hasher.update([1u8]);
            update_len_bytes(hasher, s.as_bytes());
        }
        None => {
            hasher.update([0u8]);
        }
    }
}

#[cfg(any(feature = "tv", feature = "movies"))]
fn compute_selection_revision(
    kind: MediaKind,
    cutoff: bool,
    limit: usize,
    after: Option<&str>,
    targets: &[WantedTarget],
) -> String {
    let mut hasher = Sha256::new();
    update_len_bytes(&mut hasher, SELECTION_REVISION_DOMAIN);
    update_len_bytes(&mut hasher, kind.as_str().as_bytes());
    hasher.update([u8::from(cutoff)]);
    hasher.update((limit as u64).to_le_bytes());
    update_opt_str(&mut hasher, after);
    hasher.update((targets.len() as u64).to_le_bytes());
    for target in targets {
        update_len_bytes(&mut hasher, target.catalog_item_id.as_bytes());
        update_opt_str(&mut hasher, target.node_id.as_deref());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(crate) fn normalized_canary_ids(raw: &[String]) -> Vec<String> {
    raw.iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(any(feature = "tv", feature = "movies"))]
fn item_is_active_monitored(item: &CatalogItem) -> bool {
    item.monitored
        && !item.status.eq_ignore_ascii_case("unmonitored")
        && !item.status.eq_ignore_ascii_case("retired")
}

#[cfg(any(feature = "tv", feature = "movies"))]
fn wanted_targets(listed: &Value, canary_ids: &[String]) -> Vec<WantedTarget> {
    let mut targets: Vec<WantedTarget> = listed
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let catalog_item_id = row
                .get("catalog_item_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?
                .to_string();
            if !canary_ids.is_empty() && !canary_ids.contains(&catalog_item_id) {
                return None;
            }
            let node_id = row
                .get("node_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            Some(WantedTarget {
                catalog_item_id,
                node_id,
            })
        })
        .collect();

    targets.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    targets.dedup();
    targets
}

impl MediaManager {
    // Read only the acquisition settings. Guardian owns tracker policy validation.
    pub(crate) async fn storage_resolution(&self) -> Result<Option<StorageResolution>> {
        #[derive(serde::Deserialize)]
        struct Settings {
            enabled: bool,
            #[serde(default)]
            target_resolution: StorageResolution,
        }
        let Some(value) = self.db.get_kv(STORAGE_POLICY_KEY).await? else {
            return Ok(None);
        };
        let settings: Settings = serde_json::from_value(value)
            .map_err(|_| MonarrError::Config("Invalid saved storage policy".into()))?;
        Ok(settings.enabled.then_some(settings.target_resolution))
    }

    #[cfg(not(any(feature = "tv", feature = "movies")))]
    pub async fn search_resolution_replacement(
        &self,
        _item_id: &str,
        _node_id: Option<&str>,
        _resolution: StorageResolution,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Rotate through released, missing movies. The cursor is independent of explicit
    /// Wanted previews, but both paths share the atomic 24-hour claim and dispatch lock.
    #[cfg(feature = "movies")]
    pub(crate) async fn run_movie_backlog_cycle(&self, cancel: &CancellationToken) -> Result<()> {
        const CURSOR: &str = "movie.hunt.cursor.v1";
        const SEARCH_LIMIT: usize = 3;
        let kind = MediaKind::Movie;
        if cancel.is_cancelled() || self.is_stream_deferred() {
            return Ok(());
        }
        let guard = self.automation_guard(kind);
        let Ok(cfg) = self.ensure_live_wanted_domain_allowed(kind) else {
            return Ok(());
        };
        let owner = monarr_core::movie_owner::current()?;
        let listed = self.list_wanted_missing(Some(kind)).await?;
        let mut targets = wanted_targets(&listed, &normalized_canary_ids(&cfg.canary_item_ids));
        let cursor = self.db.get_kv(CURSOR).await?;
        let after = cursor.as_ref().and_then(Value::as_str).unwrap_or_default();
        let split = targets.partition_point(|t| t.catalog_item_id.as_str() <= after);
        targets.rotate_left(split);

        let mut last = after;
        let mut searched = 0;
        let mut grabbed = 0;
        let mut deferred = 0;
        // Bound local rechecks too, even if the whole page is cooling down.
        for target in targets.iter().take(MAX_LIMIT) {
            if searched >= SEARCH_LIMIT
                || cancel.is_cancelled()
                || self.is_stream_deferred()
                || *self.cfg_watch.borrow() != guard.cfg_generation
                || !self.mutation_policy().allows_kind(kind)
            {
                break;
            }
            last = &target.catalog_item_id;
            if owner.is_some_and(|o| o.item_id == target.catalog_item_id) {
                continue;
            }
            match self
                .execute_movie_wanted_target(
                    false,
                    guard,
                    &cfg.download_category,
                    target,
                    Some(cancel),
                )
                .await
            {
                Ok(None) => continue,
                Ok(Some(WantedOutcome::Grabbed)) => grabbed += 1,
                Ok(Some(WantedOutcome::Deferred)) => deferred += 1,
                Ok(Some(_)) => {}
                Err(err) => {
                    // A bad target must not pin the rest of the queue behind it.
                    self.db.set_kv(CURSOR, &json!(last)).await?;
                    return Err(err);
                }
            }
            searched += 1;
        }
        if last != after {
            self.db.set_kv(CURSOR, &json!(last)).await?;
        }
        tracing::info!(
            searched,
            grabbed,
            deferred,
            "periodic movie backlog search completed"
        );
        Ok(())
    }

    /// Bounded, explicit native backlog search for missing or cutoff-unmet TV/Movie targets.
    ///
    /// When `preview_only` is `true`, returns the bounded target slice without performing
    /// any indexer network requests, grabs, or state mutations.
    pub async fn wanted_search(
        &self,
        kind: MediaKind,
        cutoff: bool,
        limit: usize,
        preview_only: bool,
        after: Option<String>,
    ) -> Result<Value> {
        self.wanted_search_with_selection(kind, cutoff, limit, preview_only, after, None)
            .await
    }

    /// Bounded, explicit native backlog search with optional `expected_selection_revision`
    /// guard for live execution against a prior preview selection.
    pub async fn wanted_search_with_selection(
        &self,
        kind: MediaKind,
        cutoff: bool,
        limit: usize,
        preview_only: bool,
        after: Option<String>,
        expected_selection_revision: Option<String>,
    ) -> Result<Value> {
        match kind {
            MediaKind::Tv => {
                #[cfg(not(feature = "tv"))]
                {
                    let _ = (
                        cutoff,
                        limit,
                        preview_only,
                        after,
                        expected_selection_revision,
                    );
                    return Err(MonarrError::ModuleUnavailable("media-tv".into()));
                }
            }
            MediaKind::Movie => {
                #[cfg(not(feature = "movies"))]
                {
                    let _ = (
                        cutoff,
                        limit,
                        preview_only,
                        after,
                        expected_selection_revision,
                    );
                    return Err(MonarrError::ModuleUnavailable("media-movies".into()));
                }
            }
            other => {
                let _ = expected_selection_revision;
                return Err(MonarrError::Parse(format!(
                    "wanted_search only supports tv or movie, got '{}'",
                    other.as_str()
                )));
            }
        }

        #[cfg(any(feature = "tv", feature = "movies"))]
        {
            if !(MIN_LIMIT..=MAX_LIMIT).contains(&limit) {
                return Err(MonarrError::Parse(format!(
                    "limit must be between {MIN_LIMIT} and {MAX_LIMIT}"
                )));
            }
            if preview_only && expected_selection_revision.is_some() {
                return Err(MonarrError::Parse(
                    "expected_selection_revision is only valid when preview_only is false".into(),
                ));
            }
            if let Some(ref expected) = expected_selection_revision {
                if !is_valid_selection_revision(expected) {
                    return Err(MonarrError::Parse(
                        "expected_selection_revision must be 64 lowercase hex characters".into(),
                    ));
                }
            }
            let after_key = after
                .as_deref()
                .map(|raw| decode_cursor(kind, raw))
                .transpose()?;

            let guard = if preview_only {
                None
            } else {
                let _ = self.ensure_live_wanted_domain_allowed(kind)?;
                Some(self.automation_guard(kind))
            };

            let listed = if cutoff {
                self.list_wanted_cutoff(Some(kind)).await?
            } else {
                self.list_wanted_missing(Some(kind)).await?
            };

            let canary_ids =
                normalized_canary_ids(&self.media_cfg().domain_automation(kind).canary_item_ids);
            let all_targets = wanted_targets(&listed, &canary_ids);
            let deferred_list = self.load_wanted_deferred(kind, cutoff).await?;
            let deferred_pos: std::collections::HashMap<(String, Option<String>), usize> =
                deferred_list
                    .iter()
                    .enumerate()
                    .map(|(idx, pair)| (pair.clone(), idx))
                    .collect();
            let mut prioritized: Vec<(usize, WantedTarget)> = Vec::new();
            let mut rest: Vec<WantedTarget> = Vec::new();
            for t in all_targets {
                if let Some(&idx) =
                    deferred_pos.get(&(t.catalog_item_id.clone(), t.node_id.clone()))
                {
                    prioritized.push((idx, t));
                } else {
                    rest.push(t);
                }
            }
            prioritized.sort_by_key(|(idx, _)| *idx);

            let ordered: Vec<(WantedCursor, WantedTarget)> = match after_key {
                None => prioritized
                    .into_iter()
                    .map(|(idx, t)| (WantedCursor::Deferred(idx), t))
                    .chain(rest.into_iter().map(|t| {
                        let c = WantedCursor::Main {
                            catalog_item_id: t.catalog_item_id.clone(),
                            node_id: t.node_id.clone(),
                        };
                        (c, t)
                    }))
                    .collect(),
                Some(WantedCursor::Deferred(prev_idx)) => prioritized
                    .into_iter()
                    .filter(|(idx, _)| *idx > prev_idx)
                    .map(|(idx, t)| (WantedCursor::Deferred(idx), t))
                    .chain(rest.into_iter().map(|t| {
                        let c = WantedCursor::Main {
                            catalog_item_id: t.catalog_item_id.clone(),
                            node_id: t.node_id.clone(),
                        };
                        (c, t)
                    }))
                    .collect(),
                Some(WantedCursor::Main {
                    ref catalog_item_id,
                    ref node_id,
                }) => {
                    let after_pair = (catalog_item_id.as_str(), node_id.as_deref().unwrap_or(""));
                    rest.into_iter()
                        .filter(|t| t.sort_key() > after_pair)
                        .map(|t| {
                            let c = WantedCursor::Main {
                                catalog_item_id: t.catalog_item_id.clone(),
                                node_id: t.node_id.clone(),
                            };
                            (c, t)
                        })
                        .collect()
                }
            };

            let has_more = ordered.len() > limit;
            let mut page: Vec<(WantedCursor, WantedTarget)> = ordered;
            page.truncate(limit);
            let next_after = if has_more {
                page.last().map(|(c, _)| encode_cursor_v2(kind, c))
            } else {
                None
            };
            let targets: Vec<WantedTarget> = page.into_iter().map(|(_, t)| t).collect();

            let pilot = monarr_core::movie_owner::current()?.filter(|o| {
                kind == MediaKind::Movie && targets.iter().any(|t| t.catalog_item_id == o.item_id)
            });
            let mut selection_revision =
                compute_selection_revision(kind, cutoff, limit, after.as_deref(), &targets);
            if let Some(o) = pilot {
                // Old previews cannot authorize a change of owner or route.
                let mut hash = Sha256::new();
                update_len_bytes(&mut hash, selection_revision.as_bytes());
                update_len_bytes(
                    &mut hash,
                    &serde_json::to_vec(o).map_err(|_| monarr_core::movie_owner::denied())?,
                );
                selection_revision = hex::encode(hash.finalize());
            }
            if !preview_only {
                if let Some(ref expected) = expected_selection_revision {
                    if expected != &selection_revision {
                        return Err(MonarrError::Policy("wanted selection changed".into()));
                    }
                }
            }

            let mut items = Vec::with_capacity(targets.len());
            if preview_only {
                for t in targets {
                    items.push(WantedSearchItemResult {
                        catalog_item_id: t.catalog_item_id,
                        node_id: t.node_id,
                        outcome: WantedOutcome::Preview,
                    });
                }
            } else {
                let mut guard = guard.expect("live wanted_search requires automation guard");
                if let Some(o) = pilot {
                    guard.reviewed_movie = (cutoff
                        == (o.selection == monarr_core::movie_owner::MovieSelection::Cutoff))
                        && limit == 1
                        && targets.len() == 1
                        && expected_selection_revision.is_some();
                }
                for t in targets {
                    let outcome = if pilot.is_some_and(|o| o.item_id == t.catalog_item_id)
                        && (!guard.reviewed_movie
                            || self
                                .db
                                .get_kv(monarr_core::movie_owner::CLAIM_KEY)
                                .await?
                                .is_some())
                    {
                        WantedOutcome::Held
                    } else {
                        self.execute_wanted_target(kind, cutoff, guard, &t).await?
                    };
                    items.push(WantedSearchItemResult {
                        catalog_item_id: t.catalog_item_id,
                        node_id: t.node_id,
                        outcome,
                    });
                }
            }

            Ok(json!({
                "kind": kind.as_str(),
                "cutoff": cutoff,
                "preview_only": preview_only,
                "count": items.len(),
                "has_more": has_more,
                "next_after": next_after,
                "selection_revision": selection_revision,
                "items": items,
            }))
        }
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    fn ensure_live_wanted_domain_allowed(&self, kind: MediaKind) -> Result<DomainAutomationConfig> {
        self.ensure_domain_mutation_allowed(kind, "wanted_search")?;
        let domain_cfg = self.media_cfg().domain_automation(kind);
        if !domain_cfg.enabled {
            return Err(MonarrError::Policy(format!(
                "{} automation is disabled; live wanted_search refused",
                kind.as_str()
            )));
        }
        if domain_cfg.dry_run {
            return Err(MonarrError::Policy(format!(
                "{} automation is in dry_run mode; live wanted_search refused",
                kind.as_str()
            )));
        }
        Ok(domain_cfg)
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    fn wanted_cooldown_kv_key(kind: MediaKind, cutoff: bool, target: &WantedTarget) -> String {
        format!(
            "wanted.hunt.cooldown.v1.{}.{cutoff}.{}:{}",
            kind.as_str(),
            target.catalog_item_id,
            target.node_id.as_deref().unwrap_or("*")
        )
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    fn wanted_deferred_kv_key(kind: MediaKind, cutoff: bool) -> String {
        format!("wanted.hunt.deferred.v1.{}.{cutoff}", kind.as_str())
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    async fn load_wanted_deferred(
        &self,
        kind: MediaKind,
        cutoff: bool,
    ) -> Result<Vec<(String, Option<String>)>> {
        let key = Self::wanted_deferred_kv_key(kind, cutoff);
        Ok(self
            .db
            .get_kv(&key)
            .await?
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    async fn begin_wanted_target_cooldown(
        &self,
        kind: MediaKind,
        cutoff: bool,
        target: &WantedTarget,
    ) -> Result<Option<(String, String)>> {
        let now = Utc::now();
        let key = Self::wanted_cooldown_kv_key(kind, cutoff, target);
        let key_db = key.clone();
        let claim_ts = now.to_rfc3339();
        let claim_ts_db = claim_ts.clone();
        let cutoff_iso = (now - ChronoDuration::hours(24)).to_rfc3339();
        let claimed = self
            .db
            .with_conn(move |conn| {
                conn.execute(
                    "INSERT INTO kv_settings(key, value_json, updated_at) VALUES (?1, 'true', ?2)
                     ON CONFLICT(key) DO UPDATE SET updated_at = excluded.updated_at
                     WHERE kv_settings.updated_at <= ?3",
                    params![key_db, claim_ts_db, cutoff_iso],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await?;
        Ok((claimed > 0).then_some((key, claim_ts)))
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    async fn release_wanted_target_cooldown(&self, claim: &(String, String)) {
        let key_del = claim.0.clone();
        let ts_del = claim.1.clone();
        let _ = self
            .db
            .with_conn(move |conn| {
                conn.execute(
                    "DELETE FROM kv_settings WHERE key = ?1 AND updated_at = ?2",
                    params![key_del, ts_del],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await;
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    async fn finalize_wanted_target_outcome(
        &self,
        kind: MediaKind,
        cutoff: bool,
        target: &WantedTarget,
        claim: (String, String),
        outcome: WantedOutcome,
    ) -> Result<WantedOutcome> {
        use monarr_db::rusqlite::{OptionalExtension, TransactionBehavior};
        let pair = (target.catalog_item_id.clone(), target.node_id.clone());
        let deferred_key = Self::wanted_deferred_kv_key(kind, cutoff);
        let (key_del, ts_del) = claim;
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if matches!(outcome, WantedOutcome::Deferred | WantedOutcome::Held) {
                    tx.execute(
                        "DELETE FROM kv_settings WHERE key = ?1 AND updated_at = ?2",
                        params![key_del, ts_del],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                }
                let current_raw: Option<String> = tx
                    .query_row(
                        "SELECT value_json FROM kv_settings WHERE key = ?1",
                        params![&deferred_key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut deferred: Vec<(String, Option<String>)> = current_raw
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                let orig_len = deferred.len();
                match outcome {
                    WantedOutcome::Deferred => {
                        if !deferred.contains(&pair) {
                            deferred.push(pair);
                        }
                    }
                    WantedOutcome::Held
                    | WantedOutcome::Grabbed
                    | WantedOutcome::NoMatch => {
                        deferred.retain(|p| p != &pair);
                    }
                    WantedOutcome::Preview => {}
                }
                if deferred.len() != orig_len {
                    if deferred.is_empty() {
                        tx.execute(
                            "DELETE FROM kv_settings WHERE key = ?1",
                            params![&deferred_key],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    } else {
                        let encoded = serde_json::to_string(&deferred)
                            .map_err(|e| MonarrError::Parse(e.to_string()))?;
                        let updated_at = Utc::now().to_rfc3339();
                        tx.execute(
                            "INSERT INTO kv_settings(key, value_json, updated_at) VALUES (?1, ?2, ?3)
                             ON CONFLICT(key) DO UPDATE SET
                               value_json = excluded.value_json,
                               updated_at = excluded.updated_at",
                            params![&deferred_key, encoded, updated_at],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    }
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await?;
        Ok(outcome)
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    async fn read_video_reservations(&self, item_id: &str) -> Result<VideoReservations> {
        let item_id = item_id.to_owned();
        self.db
            .with_conn(move |conn| VideoReservations::read(conn, &item_id))
            .await
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    async fn execute_wanted_target(
        &self,
        kind: MediaKind,
        cutoff: bool,
        guard: crate::AutomationGuard,
        target: &WantedTarget,
    ) -> Result<WantedOutcome> {
        let domain_cfg = self.ensure_live_wanted_domain_allowed(kind)?;
        // The storage worker shares the cutoff cooldown. Do not use up its
        // daily search on a grab that cannot replace the existing file.
        if cutoff && self.storage_resolution().await?.is_some() {
            return Ok(WantedOutcome::Held);
        }
        let canary_ids = normalized_canary_ids(&domain_cfg.canary_item_ids);
        if !canary_ids.is_empty() && !canary_ids.contains(&target.catalog_item_id) {
            return Ok(WantedOutcome::Held);
        }

        match kind {
            #[cfg(feature = "tv")]
            MediaKind::Tv => {
                self.execute_tv_wanted_target(cutoff, guard, &domain_cfg.download_category, target)
                    .await
            }
            #[cfg(feature = "movies")]
            MediaKind::Movie => Ok(self
                .execute_movie_wanted_target(
                    cutoff,
                    guard,
                    &domain_cfg.download_category,
                    target,
                    None,
                )
                .await?
                .unwrap_or(WantedOutcome::Held)),
            _ => unreachable!(),
        }
    }

    #[cfg(feature = "tv")]
    fn tv_pack_targets_eligible(
        node_id: &str,
        target_node_ids: &[String],
        nodes: &[CatalogNode],
        reserved: &HashSet<String>,
        cutoff: bool,
        now: DateTime<Utc>,
    ) -> bool {
        if target_node_ids.is_empty() || !target_node_ids.iter().any(|id| id == node_id) {
            return false;
        }
        target_node_ids.iter().all(|tid| {
            if reserved.contains(tid) {
                return false;
            }
            let Some(node) = nodes.iter().find(|n| n.id == *tid) else {
                return false;
            };
            if node.node_kind != CatalogNodeKind::Episode
                || !node.monitored
                || node.status == NodeStatus::Unmonitored
            {
                return false;
            }
            if cutoff {
                node.status == NodeStatus::Available && !node.cutoff_met
            } else {
                node.status != NodeStatus::Available
                    && node.air_or_release_at.is_some_and(|air| air <= now)
            }
        })
    }

    #[cfg(feature = "tv")]
    async fn revalidate_tv_wanted_target(
        &self,
        item_id: &str,
        node_id: &str,
        cutoff: bool,
    ) -> Result<Option<(CatalogItem, Vec<CatalogNode>, HashSet<String>)>> {
        let Some(item) = self.db.get_catalog_item(item_id).await? else {
            return Ok(None);
        };
        if item.kind != MediaKind::Tv
            || !item_is_active_monitored(&item)
            || (self.media_cfg().youtube_tv_auto_download && Self::youtube_series(&item))
        {
            return Ok(None);
        }
        let nodes = self.db.list_catalog_nodes(&item.id).await?;
        let Some(node) = nodes.iter().find(|n| n.id == node_id) else {
            return Ok(None);
        };
        if node.node_kind != CatalogNodeKind::Episode
            || !node.monitored
            || node.status == NodeStatus::Unmonitored
        {
            return Ok(None);
        }
        let now = Utc::now();
        if cutoff {
            if node.status != NodeStatus::Available || node.cutoff_met {
                return Ok(None);
            }
            let profile = self
                .resolve_arr_quality_profile(MediaKind::Tv, &item.quality_profile)
                .await;
            if !profile.upgrade_allowed {
                return Ok(None);
            }
        } else {
            if node.status == NodeStatus::Available {
                return Ok(None);
            }
            if node.air_or_release_at.is_none_or(|air| air > now) {
                return Ok(None);
            }
        }
        let Some(reserved) = self.read_video_reservations(&item.id).await?.tv_nodes() else {
            return Ok(None);
        };
        if reserved.contains(node_id) {
            return Ok(None);
        }
        Ok(Some((item, nodes, reserved)))
    }

    #[cfg(feature = "tv")]
    async fn execute_tv_wanted_target(
        &self,
        cutoff: bool,
        guard: crate::AutomationGuard,
        download_category: &str,
        target: &WantedTarget,
    ) -> Result<WantedOutcome> {
        let Some(node_id) = target.node_id.as_deref() else {
            return Ok(WantedOutcome::Held);
        };
        let Some((item, nodes, reserved)) = self
            .revalidate_tv_wanted_target(&target.catalog_item_id, node_id, cutoff)
            .await?
        else {
            return Ok(WantedOutcome::Held);
        };
        let Some(claim) = self
            .begin_wanted_target_cooldown(MediaKind::Tv, cutoff, target)
            .await?
        else {
            return Ok(WantedOutcome::Held);
        };

        let rep = match self
            .backlog_search(
                &item.id,
                InteractiveSearchRequest {
                    node_id: Some(node_id.to_string()),
                    season: None,
                    profile: None,
                    user_invoked: Some(false),
                    ..Default::default()
                },
            )
            .await
        {
            Ok(rep) => rep,
            Err(err) => {
                self.release_wanted_target_cooldown(&claim).await;
                return Err(err);
            }
        };

        if crate::sonarr_radarr::catalog_review::search_report_deferred_all(
            &rep.queried_indexers,
            &rep.errors,
            rep.results.is_empty(),
        ) {
            return self
                .finalize_wanted_target_outcome(
                    MediaKind::Tv,
                    cutoff,
                    target,
                    claim,
                    WantedOutcome::Deferred,
                )
                .await;
        }

        let now = Utc::now();
        let best_idx = rep.results.iter().position(|r| {
            r.approved
                && !r.temporarily_rejected
                && Self::tv_pack_targets_eligible(
                    node_id,
                    &r.target_node_ids,
                    &nodes,
                    &reserved,
                    cutoff,
                    now,
                )
        });
        let Some(best_idx) = best_idx else {
            return self
                .finalize_wanted_target_outcome(
                    MediaKind::Tv,
                    cutoff,
                    target,
                    claim,
                    WantedOutcome::NoMatch,
                )
                .await;
        };
        let best = rep.results.into_iter().nth(best_idx).expect("valid index");

        let Ok((targets, eval)) = self
            .review_manual_grab(&item.id, &best.candidate, None, best.target_node_ids, false)
            .await
        else {
            return self
                .finalize_wanted_target_outcome(
                    MediaKind::Tv,
                    cutoff,
                    target,
                    claim,
                    WantedOutcome::NoMatch,
                )
                .await;
        };
        if !Self::tv_pack_targets_eligible(node_id, &targets, &nodes, &reserved, cutoff, now) {
            return self
                .finalize_wanted_target_outcome(
                    MediaKind::Tv,
                    cutoff,
                    target,
                    claim,
                    WantedOutcome::NoMatch,
                )
                .await;
        }

        let _dispatch_guard = self.lock_item_dispatch(&item.id).await;
        // A channel may have been linked while the indexer search was running.
        let fresh = match self
            .revalidate_tv_wanted_target(&item.id, node_id, cutoff)
            .await
        {
            Ok(target) => target,
            Err(err) => {
                self.release_wanted_target_cooldown(&claim).await;
                return Err(err);
            }
        };
        let Some((_, fresh_nodes, fresh_reserved)) = fresh else {
            return self
                .finalize_wanted_target_outcome(
                    MediaKind::Tv,
                    cutoff,
                    target,
                    claim,
                    WantedOutcome::Held,
                )
                .await;
        };
        if !Self::tv_pack_targets_eligible(
            node_id,
            &targets,
            &fresh_nodes,
            &fresh_reserved,
            cutoff,
            Utc::now(),
        ) {
            return self
                .finalize_wanted_target_outcome(
                    MediaKind::Tv,
                    cutoff,
                    target,
                    claim,
                    WantedOutcome::Held,
                )
                .await;
        }

        let outcome = match crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
            .scope(
                IndexerSearchIntent::BacklogHunt,
                self.grab_automated_candidate(
                    guard,
                    &item.id,
                    targets,
                    &best.candidate,
                    &eval,
                    Some(download_category.to_string()),
                ),
            )
            .await
        {
            Ok(_) => WantedOutcome::Grabbed,
            Err(MonarrError::Policy(_)) => WantedOutcome::Held,
            Err(err) => {
                let _ = self
                    .finalize_wanted_target_outcome(
                        MediaKind::Tv,
                        cutoff,
                        target,
                        claim,
                        WantedOutcome::Held,
                    )
                    .await;
                return Err(err);
            }
        };
        self.finalize_wanted_target_outcome(MediaKind::Tv, cutoff, target, claim, outcome)
            .await
    }

    #[cfg(feature = "movies")]
    async fn revalidate_movie_wanted_target(
        &self,
        item_id: &str,
        cutoff: bool,
    ) -> Result<Option<(CatalogItem, VideoReservations)>> {
        let Some(item) = self.db.get_catalog_item(item_id).await? else {
            return Ok(None);
        };
        if item.kind != MediaKind::Movie || !item_is_active_monitored(&item) {
            return Ok(None);
        }
        let files = self.db.list_media_files(Some(item.id.clone())).await?;
        let now = Utc::now();
        if cutoff {
            if files.is_empty() {
                return Ok(None);
            }
            let profile = self
                .resolve_arr_quality_profile(MediaKind::Movie, &item.quality_profile)
                .await;
            if !profile.upgrade_allowed {
                return Ok(None);
            }
            let details = self.db.list_media_file_details_for_item(&item.id).await?;
            if !crate::sonarr_radarr::movie_files_have_unmet_cutoff(
                &item, &files, &details, &profile,
            ) {
                return Ok(None);
            }
        } else {
            if !files.is_empty() || item.status == "available" {
                return Ok(None);
            }
            let meta = RadarrMovieMeta::from_catalog_item(&item);
            if !RadarrDomain::can_search_missing_item(&item, &meta, now) {
                return Ok(None);
            }
        }

        let reserved = self.read_video_reservations(&item.id).await?;
        let allow_dual = item
            .metadata_json
            .get("allow_dual_version")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !allow_dual && reserved.blocks_movie(&item.title, &[], None) {
            return Ok(None);
        }
        Ok(Some((item, reserved)))
    }

    #[cfg(feature = "movies")]
    fn movie_candidate_incoming_uhd(title: &str) -> Option<bool> {
        let quality = parse_movie_title(title).quality.quality;
        (quality != ArrQuality::Unknown).then(|| quality.resolution_px() >= 2160)
    }

    /// Return None when no search was attempted (ineligible, reserved or cooling down).
    /// Such rows must not consume the scheduler's indexer budget.
    #[cfg(feature = "movies")]
    async fn execute_movie_wanted_target(
        &self,
        cutoff: bool,
        guard: crate::AutomationGuard,
        download_category: &str,
        target: &WantedTarget,
        scheduled: Option<&CancellationToken>,
    ) -> Result<Option<WantedOutcome>> {
        if target.node_id.is_some() {
            return Ok(None);
        }
        let Some((item, reserved)) = self
            .revalidate_movie_wanted_target(&target.catalog_item_id, cutoff)
            .await?
        else {
            return Ok(None);
        };
        let Some(claim) = self
            .begin_wanted_target_cooldown(MediaKind::Movie, cutoff, target)
            .await?
        else {
            return Ok(None);
        };

        let rep = match self
            .backlog_search(
                &item.id,
                InteractiveSearchRequest {
                    node_id: None,
                    season: None,
                    profile: None,
                    user_invoked: Some(false),
                    ..Default::default()
                },
            )
            .await
        {
            Ok(rep) => rep,
            Err(err) => {
                self.release_wanted_target_cooldown(&claim).await;
                return Err(err);
            }
        };

        if crate::sonarr_radarr::catalog_review::search_report_deferred_all(
            &rep.queried_indexers,
            &rep.errors,
            rep.results.is_empty(),
        ) {
            return self
                .finalize_wanted_target_outcome(
                    MediaKind::Movie,
                    cutoff,
                    target,
                    claim,
                    WantedOutcome::Deferred,
                )
                .await
                .map(Some);
        }

        let best_idx = rep.results.iter().position(|r| {
            r.approved
                && !r.temporarily_rejected
                && !reserved.blocks_movie(
                    &r.candidate.title,
                    &[],
                    Self::movie_candidate_incoming_uhd(&r.candidate.title),
                )
        });
        let Some(best_idx) = best_idx else {
            return self
                .finalize_wanted_target_outcome(
                    MediaKind::Movie,
                    cutoff,
                    target,
                    claim,
                    WantedOutcome::NoMatch,
                )
                .await
                .map(Some);
        };
        let best = rep.results.into_iter().nth(best_idx).expect("valid index");

        let Ok((_, eval)) = self
            .review_manual_grab(&item.id, &best.candidate, None, Vec::new(), false)
            .await
        else {
            return self
                .finalize_wanted_target_outcome(
                    MediaKind::Movie,
                    cutoff,
                    target,
                    claim,
                    WantedOutcome::NoMatch,
                )
                .await
                .map(Some);
        };

        let _dispatch_guard = self.lock_item_dispatch(&item.id).await;
        // The search may have outlived a module stop or a concurrent library import.
        let fresh = match self.revalidate_movie_wanted_target(&item.id, cutoff).await {
            Ok(f) => f,
            Err(err) => {
                self.release_wanted_target_cooldown(&claim).await;
                return Err(err);
            }
        };
        if scheduled.is_some_and(|stop| stop.is_cancelled() || self.is_stream_deferred())
            || fresh.is_none_or(|(_, reserved)| {
                reserved.blocks_movie(
                    &best.candidate.title,
                    &[],
                    Self::movie_candidate_incoming_uhd(&best.candidate.title),
                )
            })
        {
            return self
                .finalize_wanted_target_outcome(
                    MediaKind::Movie,
                    cutoff,
                    target,
                    claim,
                    WantedOutcome::Held,
                )
                .await
                .map(Some);
        }

        let outcome = match crate::sonarr_radarr::catalog_review::ACTIVE_GRAB_SEARCH_INTENT
            .scope(
                IndexerSearchIntent::BacklogHunt,
                self.grab_automated_candidate(
                    guard,
                    &item.id,
                    Vec::new(),
                    &best.candidate,
                    &eval,
                    Some(download_category.to_string()),
                ),
            )
            .await
        {
            Ok(_) => WantedOutcome::Grabbed,
            Err(MonarrError::Policy(_)) => WantedOutcome::Held,
            Err(err) => {
                let _ = self
                    .finalize_wanted_target_outcome(
                        MediaKind::Movie,
                        cutoff,
                        target,
                        claim,
                        WantedOutcome::Held,
                    )
                    .await;
                return Err(err);
            }
        };
        self.finalize_wanted_target_outcome(MediaKind::Movie, cutoff, target, claim, outcome)
            .await
            .map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::{routing::get, Router};
    use chrono::Duration as ChronoDuration;
    use monarr_clients::TransferRouter;
    #[cfg(feature = "movies")]
    use monarr_core::config::MutationPolicy;
    use monarr_core::config::{ExternalClientsConfig, IndexerConfig, IndexerKind, MediaConfig};
    use monarr_core::{
        AddTransferRequest, CatalogNode, DeletePolicy, EventBus, ImportMode, ReleaseCandidate,
        TransferAction, TransferBackend, TransferBackendKind, TransferInfo, TransferState,
    };
    use monarr_db::Database;
    use monarr_indexers::IndexerHub;
    use monarr_storage::StorageEngine;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use tempfile::tempdir;
    use tokio::net::TcpListener;

    struct MockTransferBackend {
        dispatched: AtomicUsize,
        controls: AtomicUsize,
        transfers: Mutex<Vec<TransferInfo>>,
    }

    impl MockTransferBackend {
        fn new() -> Self {
            Self {
                dispatched: AtomicUsize::new(0),
                controls: AtomicUsize::new(0),
                transfers: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl TransferBackend for MockTransferBackend {
        fn kind(&self) -> TransferBackendKind {
            TransferBackendKind::Qbittorrent
        }
        fn name(&self) -> &str {
            "mock-qb"
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.lock().unwrap().clone())
        }
        async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
            Ok(self
                .transfers
                .lock()
                .unwrap()
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .cloned())
        }
        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            let idx = self.dispatched.fetch_add(1, Ordering::SeqCst) + 1;
            let info_hash = match req.source {
                monarr_core::TransferSource::TorrentBytes(_) => {
                    TransferRouter::verified_release_hash(&req, None)?
                }
                monarr_core::TransferSource::Magnet(ref m) => m
                    .split("btih:")
                    .nth(1)
                    .and_then(|s| s.split('&').next())
                    .unwrap_or("0123456789abcdef0123456789abcdef01234567")
                    .to_ascii_lowercase(),
                _ => format!("{idx:040x}"),
            };
            let info = TransferInfo {
                id: info_hash.clone(),
                info_hash,
                name: "Mock.Transfer".into(),
                backend: TransferBackendKind::Qbittorrent,
                instance_id: "mock-qb".into(),
                state: TransferState::Downloading,
                progress: 0.5,
                save_path: req.save_path.unwrap_or_default(),
                category: req.category,
                tags: req.tags,
                added_at: Utc::now(),
                ..Default::default()
            };
            self.transfers.lock().unwrap().push(info.clone());
            Ok(info)
        }
        async fn control_transfer(
            &self,
            _info_hash: &str,
            _action: TransferAction,
            _delete_policy: DeletePolicy,
        ) -> Result<()> {
            self.controls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    async fn setup_manager(
        cfg: MediaConfig,
        indexer_base: Option<String>,
    ) -> (MediaManager, Database, Arc<MockTransferBackend>) {
        setup_manager_with_hunt(cfg, indexer_base, true).await
    }

    async fn setup_manager_with_hunt(
        cfg: MediaConfig,
        indexer_base: Option<String>,
        hunt_enabled: bool,
    ) -> (MediaManager, Database, Arc<MockTransferBackend>) {
        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let events = EventBus::default();
        let idx_cfgs: Vec<IndexerConfig> = indexer_base
            .into_iter()
            .map(|url| IndexerConfig {
                id: "mock-torznab".into(),
                name: "Mock Torznab".into(),
                kind: IndexerKind::Torznab,
                url,
                enabled: true,
                categories: vec![2000, 5000],
                priority: 1,
                hunt_enabled,
                ..Default::default()
            })
            .collect();
        let indexers = IndexerHub::from_configs(&idx_cfgs, db.clone(), events.clone()).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());
        let backend = Arc::new(MockTransferBackend::new());
        router.register_backend(backend.clone()).await;
        let mgr = MediaManager::new(
            cfg,
            ImportMode::Hardlink,
            db.clone(),
            storage,
            indexers,
            router,
            events,
        );
        (mgr, db, backend)
    }

    #[cfg(all(feature = "tv", feature = "movies"))]
    mod repair_tests {
        include!("wanted_search/repair_tests.rs");
    }

    #[cfg(all(feature = "tv", feature = "movies"))]
    mod storage_tests {
        include!("wanted_search/storage_tests.rs");
    }

    #[cfg(all(feature = "tv", feature = "movies"))]
    mod stall_tests {
        include!("wanted_search/stall_tests.rs");
    }

    #[tokio::test]
    async fn wanted_search_rejects_invalid_kind_limit_and_cursor() {
        let (mgr, _, _) = setup_manager(MediaConfig::default(), None).await;

        let wrong_kind = mgr
            .wanted_search(MediaKind::Music, false, 5, true, None)
            .await
            .unwrap_err();
        assert!(matches!(wrong_kind, MonarrError::Parse(_)));

        #[cfg(any(feature = "tv", feature = "movies"))]
        {
            let target_kind = if cfg!(feature = "tv") {
                MediaKind::Tv
            } else {
                MediaKind::Movie
            };
            let zero_limit = mgr
                .wanted_search(target_kind, false, 0, true, None)
                .await
                .unwrap_err();
            assert!(matches!(zero_limit, MonarrError::Parse(_)));

            let over_limit = mgr
                .wanted_search(target_kind, false, 26, true, None)
                .await
                .unwrap_err();
            assert!(matches!(over_limit, MonarrError::Parse(_)));

            let bad_cursor = mgr
                .wanted_search(target_kind, false, 5, true, Some("bad-cursor".into()))
                .await
                .unwrap_err();
            assert!(matches!(bad_cursor, MonarrError::Parse(_)));

            let other_kind = if target_kind == MediaKind::Tv {
                MediaKind::Movie
            } else {
                MediaKind::Tv
            };
            let wrong_cursor_kind = encode_cursor(other_kind, "item-1", None);
            let mismatched = mgr
                .wanted_search(target_kind, false, 5, true, Some(wrong_cursor_kind))
                .await
                .unwrap_err();
            assert!(matches!(mismatched, MonarrError::Parse(_)));
        }
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn wanted_search_preview_bounded_sorted_exclusive_cursor_and_no_network_or_state_change()
    {
        let dir = tempdir().unwrap();
        let indexer_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = indexer_calls.clone();
        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                async { r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel></channel></rss>"# }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mgr, db, backend) = setup_manager(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                ..Default::default()
            },
            Some(format!("http://{addr}/api")),
        )
        .await;

        let now = Utc::now();
        let show = CatalogItem {
            id: "show-a".into(),
            kind: MediaKind::Tv,
            title: "Show Alpha".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("tv/Show Alpha"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&show).await.unwrap();

        for (ep_id, ep_num) in [("ep-3", 3), ("ep-1", 1), ("ep-2", 2), ("ep-4", 4)] {
            db.upsert_catalog_node(&CatalogNode {
                id: ep_id.into(),
                catalog_item_id: show.id.clone(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(ep_num),
                title: format!("Episode {ep_num}"),
                monitored: true,
                air_or_release_at: Some(now - ChronoDuration::days(1)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }

        let page1 = mgr
            .wanted_search(MediaKind::Tv, false, 2, true, None)
            .await
            .unwrap();
        assert_eq!(page1["kind"], "tv");
        assert_eq!(page1["cutoff"], false);
        assert_eq!(page1["preview_only"], true);
        assert_eq!(page1["count"], 2);
        assert_eq!(page1["has_more"], true);
        let cursor = page1["next_after"].as_str().unwrap().to_string();
        assert!(!cursor.contains("Show Alpha"));
        assert!(!cursor.contains('/'));
        assert_eq!(page1["items"][0]["node_id"], "ep-1");
        assert_eq!(page1["items"][0]["outcome"], "preview");
        assert_eq!(page1["items"][1]["node_id"], "ep-2");
        assert_eq!(page1["items"][1]["outcome"], "preview");
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);

        // Complete an earlier row (ep-1) before requesting page 2; keyset cursor must
        // remain exclusive and start at ep-3 without skipping or duplicating.
        let mut ep1 = db
            .list_catalog_nodes(&show.id)
            .await
            .unwrap()
            .into_iter()
            .find(|n| n.id == "ep-1")
            .unwrap();
        ep1.status = NodeStatus::Available;
        db.upsert_catalog_node(&ep1).await.unwrap();

        let page2 = mgr
            .wanted_search(MediaKind::Tv, false, 2, true, Some(cursor))
            .await
            .unwrap();
        assert_eq!(page2["count"], 2);
        assert_eq!(page2["has_more"], false);
        assert!(page2["next_after"].is_null());
        assert_eq!(page2["items"][0]["node_id"], "ep-3");
        assert_eq!(page2["items"][1]["node_id"], "ep-4");
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn wanted_search_live_tv_grabs_exact_episode_and_respects_reservations_and_canary() {
        let dir = tempdir().unwrap();
        let indexer_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = indexer_calls.clone();
        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                async {
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Show.Alpha.S01E01.1080p.WEB-DL-GRP</title>
      <guid>guid-ep1</guid>
      <link>magnet:?xt=urn:btih:1111111111111111111111111111111111111111</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mgr, db, backend) = setup_manager(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                tv_canary_item_ids: vec!["show-canary".into()],
                ..Default::default()
            },
            Some(format!("http://{addr}/api")),
        )
        .await;

        let now = Utc::now();
        for (id, title) in [("show-canary", "Show Alpha"), ("show-other", "Show Beta")] {
            db.upsert_catalog_item(&CatalogItem {
                id: id.into(),
                kind: MediaKind::Tv,
                title: title.into(),
                year: Some(2024),
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: dir.path().join("tv").join(title),
                status: "wanted".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }

        // ep-1: eligible & matches indexer release; ep-2: eligible but indexer only has S01E01
        // (must NOT grab S01E01 for ep-2); ep-3: reserved (must be held without searching).
        for (ep_id, ep_num) in [("ep-1", 1), ("ep-2", 2), ("ep-3", 3)] {
            db.upsert_catalog_node(&CatalogNode {
                id: ep_id.into(),
                catalog_item_id: "show-canary".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(ep_num),
                title: format!("Episode {ep_num}"),
                monitored: true,
                air_or_release_at: Some(now - ChronoDuration::days(1)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }
        db.upsert_catalog_node(&CatalogNode {
            id: "other-ep-1".into(),
            catalog_item_id: "show-other".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Other Ep 1".into(),
            monitored: true,
            air_or_release_at: Some(now - ChronoDuration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let reserve_cand = ReleaseCandidate {
            id: "cand-ep3".into(),
            indexer_id: "mock-torznab".into(),
            indexer_name: "Mock Torznab".into(),
            title: "Show.Alpha.S01E03.1080p.WEB-DL-GRP".into(),
            download_url: "magnet:?xt=urn:btih:2222222222222222222222222222222222222222".into(),
            info_hash: Some("2222222222222222222222222222222222222222".into()),
            size_bytes: 1_048_576_000,
            seeders: Some(25),
            leechers: Some(1),
            is_freeleech: false,
            download_volume_factor: 1.0,
            upload_volume_factor: 1.0,
            published_at: Some(now),
            categories: vec![5000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            protocol: "torrent".into(),
            extra: std::collections::BTreeMap::new(),
        };
        let canary_item = db.get_catalog_item("show-canary").await.unwrap().unwrap();
        let (_, reserve_eval) = monarr_scoring::evaluate_candidate_canonical(
            &db,
            &canary_item,
            &reserve_cand.title,
            reserve_cand.size_bytes,
        )
        .await
        .unwrap();
        mgr.grab_candidate_for_item(
            "show-canary",
            vec!["ep-3".into()],
            &reserve_cand,
            &reserve_eval,
            Some("tv".into()),
        )
        .await
        .unwrap();
        let dispatched_before = backend.dispatched.load(Ordering::SeqCst);

        // Official-channel automation owns this series even in a live Wanted
        // batch. Disabling that mode preserves normal indexer eligibility.
        let mut linked = canary_item;
        linked.metadata_json["network"] = json!("YouTube Premium");
        db.upsert_catalog_item(&linked).await.unwrap();
        let mut cfg = mgr.media_cfg();
        cfg.youtube_tv_auto_download = true;
        mgr.update_media_config(cfg.clone());
        let held = mgr
            .wanted_search(MediaKind::Tv, false, 5, false, None)
            .await
            .unwrap();
        assert_eq!(held["count"], 3);
        assert!(held["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["outcome"] == "held"));
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), dispatched_before);
        cfg.youtube_tv_auto_download = false;
        mgr.update_media_config(cfg);

        let res = mgr
            .wanted_search(MediaKind::Tv, false, 5, false, None)
            .await
            .unwrap();
        assert_eq!(res["count"], 3);
        assert_eq!(res["has_more"], false);
        assert_eq!(res["items"][0]["node_id"], "ep-1");
        assert_eq!(res["items"][0]["outcome"], "grabbed");
        assert_eq!(res["items"][1]["node_id"], "ep-2");
        assert_eq!(res["items"][1]["outcome"], "no_match");
        assert_eq!(res["items"][2]["node_id"], "ep-3");
        assert_eq!(res["items"][2]["outcome"], "held");
        assert!(indexer_calls.load(Ordering::SeqCst) >= 2);
        assert_eq!(
            backend.dispatched.load(Ordering::SeqCst),
            dispatched_before + 1
        );
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn wanted_search_live_movie_cutoff_respects_upgrade_gate_and_mutation_lock() {
        let dir = tempdir().unwrap();
        let indexer_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = indexer_calls.clone();
        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                async {
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Arrival.2016.2160p.UHD.BluRay.REMUX-GRP</title>
      <guid>guid-uhd</guid>
      <link>magnet:?xt=urn:btih:3333333333333333333333333333333333333333</link>
      <size>20485760000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mgr, db, backend) = setup_manager(
            MediaConfig {
                movie_root: dir.path().join("movies"),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                ..Default::default()
            },
            Some(format!("http://{addr}/api")),
        )
        .await;

        let now = Utc::now();
        let movie_dir = dir.path().join("movies/Arrival (2016)");
        std::fs::create_dir_all(&movie_dir).unwrap();
        let movie_file = movie_dir.join("Arrival.2016.720p.WEB-DL-GRP.mkv");
        std::fs::write(&movie_file, b"video").unwrap();
        let arrival_file_id = StorageEngine::inspect_file(&movie_file).unwrap();

        let no_upgrade_dir = dir.path().join("movies/Dune (2021)");
        std::fs::create_dir_all(&no_upgrade_dir).unwrap();
        let no_upgrade_file = no_upgrade_dir.join("Dune.2021.720p.WEB-DL-GRP.mkv");
        std::fs::write(&no_upgrade_file, b"video").unwrap();
        let dune_file_id = StorageEngine::inspect_file(&no_upgrade_file).unwrap();

        // Profile with upgrade_allowed = false must hold without searching.
        db.upsert_quality_profile(&monarr_db::QualityProfileRow {
            compat_id: 0,
            id: "no-upgrade".into(),
            kind: MediaKind::Movie,
            name: "NoUpgrade".into(),
            source_app: None,
            profile_json: json!({
                "name": "NoUpgrade",
                "upgradeAllowed": false,
                "cutoff": { "id": 7, "name": "Bluray-1080p" },
                "items": [
                    { "allowed": true, "quality": { "id": 5, "name": "WEBDL-720p" } },
                    { "allowed": true, "quality": { "id": 7, "name": "Bluray-1080p" } }
                ]
            }),
            updated_at: now,
        })
        .await
        .unwrap();

        let movie = CatalogItem {
            id: "mov-arrival".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "uhd-remux".into(),
            root_path: movie_dir,
            status: "available".into(),
            metadata_json: json!({
                "imdb_id": "tt2543164",
                "digital_release": (now - ChronoDuration::days(30)).to_rfc3339(),
            }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&movie).await.unwrap();
        db.insert_media_file(&monarr_db::MediaFileEntry {
            id: "mf-arrival".into(),
            catalog_item_id: movie.id.clone(),
            path: movie_file,
            size_bytes: arrival_file_id.size_bytes,
            dev: arrival_file_id.dev,
            ino: arrival_file_id.ino,
            quality_label: "WEBDL-720p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        let no_upgrade_movie = CatalogItem {
            id: "mov-no-upgrade".into(),
            kind: MediaKind::Movie,
            title: "Dune".into(),
            year: Some(2021),
            external_id: Some("tt1160419".into()),
            monitored: true,
            quality_profile: "NoUpgrade".into(),
            root_path: no_upgrade_dir,
            status: "available".into(),
            metadata_json: json!({
                "imdb_id": "tt1160419",
                "digital_release": (now - ChronoDuration::days(30)).to_rfc3339(),
            }),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&no_upgrade_movie).await.unwrap();
        db.insert_media_file(&monarr_db::MediaFileEntry {
            id: "mf-no-upgrade".into(),
            catalog_item_id: no_upgrade_movie.id.clone(),
            path: no_upgrade_file,
            size_bytes: dune_file_id.size_bytes,
            dev: dune_file_id.dev,
            ino: dune_file_id.ino,
            quality_label: "WEBDL-720p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        })
        .await
        .unwrap();

        // Mutation lock blocks live wanted_search, while preview_only still works and
        // excludes the NoUpgrade control item.
        mgr.set_mutation_policy(MutationPolicy {
            lock_runtime_mutations: true,
            ..Default::default()
        });
        let locked = mgr
            .wanted_search(MediaKind::Movie, true, 5, false, None)
            .await
            .unwrap_err();
        assert!(matches!(locked, MonarrError::Policy(_)));
        let preview = mgr
            .wanted_search(MediaKind::Movie, true, 5, true, None)
            .await
            .unwrap();
        assert_eq!(preview["count"], 1);
        assert_eq!(preview["items"][0]["catalog_item_id"], "mov-arrival");
        assert_eq!(preview["items"][0]["outcome"], "preview");
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);

        mgr.set_mutation_policy(MutationPolicy::default());

        // Disabled movie automation fails closed with zero network calls or grabs.
        mgr.update_media_config(MediaConfig {
            movie_root: dir.path().join("movies"),
            movie_automation_enabled: false,
            movie_automation_dry_run: false,
            ..Default::default()
        });
        let disabled = mgr
            .wanted_search(MediaKind::Movie, true, 5, false, None)
            .await
            .unwrap_err();
        assert!(matches!(disabled, MonarrError::Policy(_)));
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);

        mgr.update_media_config(MediaConfig {
            movie_root: dir.path().join("movies"),
            movie_automation_enabled: true,
            movie_automation_dry_run: false,
            ..Default::default()
        });

        // Negative control: NoUpgrade target is held without searching or grabbing.
        let held_outcome = mgr
            .execute_wanted_target(
                MediaKind::Movie,
                true,
                mgr.automation_guard(MediaKind::Movie),
                &WantedTarget {
                    catalog_item_id: no_upgrade_movie.id.clone(),
                    node_id: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(held_outcome, WantedOutcome::Held);
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);

        // Positive control: upgrade-allowed profile reaches mock and grabs the 2160p upgrade.
        let grabbed_res = mgr
            .wanted_search(MediaKind::Movie, true, 5, false, None)
            .await
            .unwrap();
        assert_eq!(grabbed_res["count"], 1);
        assert_eq!(grabbed_res["items"][0]["catalog_item_id"], "mov-arrival");
        assert_eq!(grabbed_res["items"][0]["outcome"], "grabbed");
        assert!(indexer_calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn wanted_search_live_fails_closed_when_domain_disabled_or_dry_run_while_preview_works() {
        let dir = tempdir().unwrap();
        let indexer_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = indexer_calls.clone();
        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                async {
                    r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel></channel></rss>"#
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mgr, db, backend) = setup_manager(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                tv_automation_enabled: false,
                tv_automation_dry_run: true,
                ..Default::default()
            },
            Some(format!("http://{addr}/api")),
        )
        .await;

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "show-dry".into(),
            kind: MediaKind::Tv,
            title: "Dry Show".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("tv/Dry Show"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_catalog_node(&CatalogNode {
            id: "dry-ep-1".into(),
            catalog_item_id: "show-dry".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Ep 1".into(),
            monitored: true,
            air_or_release_at: Some(now - ChronoDuration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let disabled_err = mgr
            .wanted_search(MediaKind::Tv, false, 5, false, None)
            .await
            .unwrap_err();
        assert!(matches!(disabled_err, MonarrError::Policy(_)));

        mgr.update_media_config(MediaConfig {
            tv_root: dir.path().join("tv"),
            tv_automation_enabled: true,
            tv_automation_dry_run: true,
            ..Default::default()
        });
        let dry_err = mgr
            .wanted_search(MediaKind::Tv, false, 5, false, None)
            .await
            .unwrap_err();
        assert!(matches!(dry_err, MonarrError::Policy(_)));

        let preview = mgr
            .wanted_search(MediaKind::Tv, false, 5, true, None)
            .await
            .unwrap();
        assert_eq!(preview["count"], 1);
        assert_eq!(preview["items"][0]["outcome"], "preview");
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn wanted_search_live_skips_hunt_disabled_indexer_with_zero_hits_and_no_grabs() {
        let dir = tempdir().unwrap();
        let indexer_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = indexer_calls.clone();
        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                async {
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Show.Alpha.S01E01.1080p.WEB-DL-GRP</title>
      <guid>guid-ep1</guid>
      <link>magnet:?xt=urn:btih:1111111111111111111111111111111111111111</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mgr, db, backend) = setup_manager_with_hunt(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                ..Default::default()
            },
            Some(format!("http://{addr}/api")),
            false,
        )
        .await;

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "show-no-hunt".into(),
            kind: MediaKind::Tv,
            title: "Show Alpha".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("tv/Show Alpha"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_catalog_node(&CatalogNode {
            id: "ep-1".into(),
            catalog_item_id: "show-no-hunt".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Episode 1".into(),
            monitored: true,
            air_or_release_at: Some(now - ChronoDuration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let res = mgr
            .wanted_search(MediaKind::Tv, false, 5, false, None)
            .await
            .unwrap();
        assert_eq!(res["count"], 1);
        assert_eq!(res["items"][0]["outcome"], "no_match");
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn wanted_search_live_tv_protects_packs_from_unmonitored_and_reserved_nodes() {
        let dir = tempdir().unwrap();
        let indexer_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = indexer_calls.clone();
        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                async {
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Show.Pack.S01.1080p.WEB-DL-GRP</title>
      <guid>guid-s01-pack</guid>
      <link>magnet:?xt=urn:btih:4444444444444444444444444444444444444444</link>
      <size>4048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mgr, db, backend) = setup_manager(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                tv_canary_item_ids: vec!["show-pack".into()],
                ..Default::default()
            },
            Some(format!("http://{addr}/api")),
        )
        .await;

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "show-pack".into(),
            kind: MediaKind::Tv,
            title: "Show Pack".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("tv/Show Pack"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_catalog_node(&CatalogNode {
            id: "pack-ep-1".into(),
            catalog_item_id: "show-pack".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Ep 1".into(),
            monitored: true,
            air_or_release_at: Some(now - ChronoDuration::days(2)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_catalog_node(&CatalogNode {
            id: "pack-ep-2".into(),
            catalog_item_id: "show-pack".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(2),
            title: "Ep 2".into(),
            monitored: false,
            air_or_release_at: Some(now - ChronoDuration::days(1)),
            status: NodeStatus::Unmonitored,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let res = mgr
            .wanted_search(MediaKind::Tv, false, 5, false, None)
            .await
            .unwrap();
        assert_eq!(res["count"], 1);
        assert_eq!(res["items"][0]["outcome"], "no_match");
        assert!(indexer_calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn wanted_search_live_skips_temporarily_rejected_delay_candidate() {
        let dir = tempdir().unwrap();
        let indexer_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = indexer_calls.clone();
        let pub_date = Utc::now().to_rfc2822();
        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Show.Delay.S01E01.1080p.WEB-DL-GRP</title>
      <guid>guid-delay-ep1</guid>
      <pubDate>{pub_date}</pubDate>
      <link>magnet:?xt=urn:btih:5555555555555555555555555555555555555555</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
        );
        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                let body = body.clone();
                async move { body }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mgr, db, backend) = setup_manager(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                ..Default::default()
            },
            Some(format!("http://{addr}/api")),
        )
        .await;

        let now = Utc::now();
        let delay = monarr_scoring::DelayProfile {
            id: "delay-tv".into(),
            name: "Delay TV".into(),
            kind: MediaKind::Tv,
            enable_usenet: true,
            enable_torrent: true,
            preferred_protocol: "torrent".into(),
            usenet_delay_mins: 0,
            torrent_delay_mins: 60,
            order: 1,
            bypass_if_highest_quality: false,
            bypass_if_above_custom_format_score: false,
            minimum_custom_format_score: 0,
            tags: Vec::new(),
        };
        db.upsert_delay_profiles_batch(&[monarr_db::DelayProfileRow {
            id: delay.id.clone(),
            name: delay.name.clone(),
            kind: MediaKind::Tv,
            order_index: delay.order,
            profile_json: serde_json::to_value(&delay).unwrap(),
            updated_at: now,
        }])
        .await
        .unwrap();

        db.upsert_catalog_item(&CatalogItem {
            id: "show-delay".into(),
            kind: MediaKind::Tv,
            title: "Show Delay".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("tv/Show Delay"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_catalog_node(&CatalogNode {
            id: "delay-ep-1".into(),
            catalog_item_id: "show-delay".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Ep 1".into(),
            monitored: true,
            air_or_release_at: Some(now - ChronoDuration::days(1)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        let res = mgr
            .wanted_search(MediaKind::Tv, false, 5, false, None)
            .await
            .unwrap();
        assert_eq!(res["count"], 1);
        assert_eq!(res["items"][0]["outcome"], "no_match");
        assert!(indexer_calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
    }

    #[cfg(any(feature = "tv", feature = "movies"))]
    #[tokio::test]
    async fn wanted_search_with_selection_rejects_preview_token_and_malformed_revision() {
        let (mgr, _, _) = setup_manager(MediaConfig::default(), None).await;
        let target_kind = if cfg!(feature = "tv") {
            MediaKind::Tv
        } else {
            MediaKind::Movie
        };

        let preview_with_token = mgr
            .wanted_search_with_selection(target_kind, false, 5, true, None, Some("a".repeat(64)))
            .await
            .unwrap_err();
        assert!(matches!(preview_with_token, MonarrError::Parse(_)));

        for bad in [
            "",
            &"a".repeat(63),
            &"a".repeat(65),
            &"A".repeat(64),
            &"g".repeat(64),
        ] {
            let err = mgr
                .wanted_search_with_selection(
                    target_kind,
                    false,
                    5,
                    false,
                    None,
                    Some((*bad).to_string()),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Parse(_)),
                "expected Parse error for revision '{bad}', got {err:?}"
            );
        }
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn wanted_search_preview_selection_revision_is_stable_and_sensitive_to_page_inputs() {
        let dir = tempdir().unwrap();
        let (mgr, db, backend) = setup_manager(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                ..Default::default()
            },
            None,
        )
        .await;

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "show-rev".into(),
            kind: MediaKind::Tv,
            title: "Show Rev".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("tv/Show Rev"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        for (ep_id, ep_num) in [("ep-1", 1), ("ep-2", 2), ("ep-3", 3)] {
            db.upsert_catalog_node(&CatalogNode {
                id: ep_id.into(),
                catalog_item_id: "show-rev".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(ep_num),
                title: format!("Episode {ep_num}"),
                monitored: true,
                air_or_release_at: Some(now - ChronoDuration::days(1)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }

        let p1 = mgr
            .wanted_search(MediaKind::Tv, false, 2, true, None)
            .await
            .unwrap();
        let p2 = mgr
            .wanted_search_with_selection(MediaKind::Tv, false, 2, true, None, None)
            .await
            .unwrap();
        let rev1 = p1["selection_revision"].as_str().unwrap().to_string();
        assert!(is_valid_selection_revision(&rev1));
        assert_eq!(rev1, p2["selection_revision"].as_str().unwrap());

        let diff_limit = mgr
            .wanted_search(MediaKind::Tv, false, 1, true, None)
            .await
            .unwrap();
        assert_ne!(rev1, diff_limit["selection_revision"].as_str().unwrap());

        let cursor = p1["next_after"].as_str().unwrap().to_string();
        let diff_after = mgr
            .wanted_search(MediaKind::Tv, false, 2, true, Some(cursor))
            .await
            .unwrap();
        assert_ne!(rev1, diff_after["selection_revision"].as_str().unwrap());

        let diff_cutoff = mgr
            .wanted_search(MediaKind::Tv, true, 2, true, None)
            .await
            .unwrap();
        assert_ne!(rev1, diff_cutoff["selection_revision"].as_str().unwrap());
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn wanted_search_live_rejects_stale_or_mismatched_revision_and_accepts_current_revision()
    {
        let dir = tempdir().unwrap();
        let indexer_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = indexer_calls.clone();
        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                async {
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Show.Alpha.S01E02.1080p.WEB-DL-GRP</title>
      <guid>guid-ep2</guid>
      <link>magnet:?xt=urn:btih:6666666666666666666666666666666666666666</link>
      <size>1048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mgr, db, backend) = setup_manager(
            MediaConfig {
                tv_root: dir.path().join("tv"),
                tv_automation_enabled: true,
                tv_automation_dry_run: false,
                ..Default::default()
            },
            Some(format!("http://{addr}/api")),
        )
        .await;

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "show-drift".into(),
            kind: MediaKind::Tv,
            title: "Show Alpha".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("tv/Show Alpha"),
            status: "wanted".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        for (ep_id, ep_num) in [("ep-1", 1), ("ep-2", 2)] {
            db.upsert_catalog_node(&CatalogNode {
                id: ep_id.into(),
                catalog_item_id: "show-drift".into(),
                parent_node_id: None,
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(1),
                secondary_index: Some(ep_num),
                title: format!("Episode {ep_num}"),
                monitored: true,
                air_or_release_at: Some(now - ChronoDuration::days(1)),
                status: NodeStatus::Wanted,
                cutoff_met: false,
                domain_meta: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        }

        let preview1 = mgr
            .wanted_search(MediaKind::Tv, false, 1, true, None)
            .await
            .unwrap();
        let rev1 = preview1["selection_revision"].as_str().unwrap().to_string();
        assert_eq!(preview1["items"][0]["node_id"], "ep-1");
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);

        let mismatch_err = mgr
            .wanted_search_with_selection(
                MediaKind::Tv,
                false,
                1,
                false,
                None,
                Some("0".repeat(64)),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(mismatch_err, MonarrError::Policy(ref m) if m == "wanted selection changed")
        );
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);

        // Target drift: ep-1 becomes available before live dispatch using rev1.
        let mut ep1 = db
            .list_catalog_nodes("show-drift")
            .await
            .unwrap()
            .into_iter()
            .find(|n| n.id == "ep-1")
            .unwrap();
        ep1.status = NodeStatus::Available;
        db.upsert_catalog_node(&ep1).await.unwrap();

        let stale_err = mgr
            .wanted_search_with_selection(MediaKind::Tv, false, 1, false, None, Some(rev1.clone()))
            .await
            .unwrap_err();
        assert!(matches!(stale_err, MonarrError::Policy(ref m) if m == "wanted selection changed"));
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);

        // Re-preview reflects ep-2 and its current selection_revision succeeds with one grab.
        let preview2 = mgr
            .wanted_search(MediaKind::Tv, false, 1, true, None)
            .await
            .unwrap();
        let rev2 = preview2["selection_revision"].as_str().unwrap().to_string();
        assert_ne!(rev1, rev2);
        assert_eq!(preview2["items"][0]["node_id"], "ep-2");

        let live_ok = mgr
            .wanted_search_with_selection(MediaKind::Tv, false, 1, false, None, Some(rev2.clone()))
            .await
            .unwrap();
        assert_eq!(live_ok["selection_revision"], rev2);
        assert_eq!(live_ok["count"], 1);
        assert_eq!(live_ok["items"][0]["node_id"], "ep-2");
        assert_eq!(live_ok["items"][0]["outcome"], "grabbed");
        assert!(indexer_calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);
    }

    #[cfg(feature = "movies")]
    async fn movie_search_fixture(
        dir: &tempfile::TempDir,
        cancel_on_search: Option<CancellationToken>,
    ) -> (
        MediaManager,
        Database,
        Arc<MockTransferBackend>,
        Arc<AtomicUsize>,
    ) {
        let indexer_calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = indexer_calls.clone();
        let app = Router::new().route(
            "/api",
            get(move || {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                if let Some(stop) = &cancel_on_search {
                    stop.cancel();
                }
                async {
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
  <channel>
    <item>
      <title>Arrival.2016.1080p.WEB-DL-GRP</title>
      <guid>guid-mov-1</guid>
      <link>magnet:?xt=urn:btih:7777777777777777777777777777777777777777</link>
      <size>4048576000</size>
      <torznab:attr name="seeders" value="25" />
    </item>
  </channel>
</rss>"#
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mgr, db, backend) = setup_manager(
            MediaConfig {
                movie_root: dir.path().join("movies"),
                movie_automation_enabled: true,
                movie_automation_dry_run: false,
                ..Default::default()
            },
            Some(format!("http://{addr}/api")),
        )
        .await;

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "mov-arrival-rev".into(),
            kind: MediaKind::Movie,
            title: "Arrival".into(),
            year: Some(2016),
            external_id: Some("tt2543164".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: dir.path().join("movies/Arrival (2016)"),
            status: "wanted".into(),
            metadata_json: json!({
                "imdb_id": "tt2543164",
                "digital_release": (now - ChronoDuration::days(30)).to_rfc3339(),
            }),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

        (mgr, db, backend, indexer_calls)
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn movie_backlog_cancelled_during_search_releases_claim_without_dispatch() {
        let dir = tempdir().unwrap();
        let stop = CancellationToken::new();
        let (mgr, _, backend, _) = movie_search_fixture(&dir, Some(stop.clone())).await;
        mgr.run_movie_backlog_cycle(&stop).await.unwrap();
        assert!(stop.is_cancelled());
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
        mgr.run_movie_backlog_cycle(&CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn movie_backlog_respects_runtime_gates_and_active_transfers() {
        let dir = tempdir().unwrap();
        let (mgr, db, backend, calls) = movie_search_fixture(&dir, None).await;
        let stop = CancellationToken::new();
        let cfg = mgr.media_cfg();
        for blocked in [
            MediaConfig {
                movie_automation_enabled: false,
                ..cfg.clone()
            },
            MediaConfig {
                movie_automation_dry_run: true,
                ..cfg.clone()
            },
            MediaConfig {
                movie_canary_item_ids: vec!["other".into()],
                ..cfg.clone()
            },
        ] {
            mgr.update_media_config(blocked);
            mgr.run_movie_backlog_cycle(&stop).await.unwrap();
        }
        mgr.update_media_config(cfg);
        let cancelled = stop.child_token();
        cancelled.cancel();
        mgr.run_movie_backlog_cycle(&cancelled).await.unwrap();
        let streaming = Arc::new(std::sync::atomic::AtomicBool::new(true));
        mgr.set_stream_deferral_flag(streaming.clone());
        mgr.run_movie_backlog_cycle(&stop).await.unwrap();
        streaming.store(false, Ordering::SeqCst);
        let policy = mgr.mutation_policy();
        mgr.set_mutation_policy(MutationPolicy {
            lock_runtime_mutations: true,
            allow_movies_in_shadow: false,
            ..policy.clone()
        });
        mgr.run_movie_backlog_cycle(&stop).await.unwrap();
        mgr.set_mutation_policy(policy);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        mgr.run_movie_backlog_cycle(&stop).await.unwrap();
        let first_calls = calls.load(Ordering::SeqCst);
        assert!(first_calls > 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);
        // Even after the search cooldown expires, the outstanding transfer owns the movie.
        db.delete_kv("wanted.hunt.cooldown.v1.movie.false.mov-arrival-rev:*")
            .await
            .unwrap();
        mgr.run_movie_backlog_cycle(&stop).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), first_calls);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn movie_backlog_pages_past_misses_and_skips_ineligible_movies() {
        let dir = tempdir().unwrap();
        let (mgr, db, backend, calls) = movie_search_fixture(&dir, None).await;
        let stop = CancellationToken::new();
        let arrival = db
            .get_catalog_item("mov-arrival-rev")
            .await
            .unwrap()
            .unwrap();
        for id in [
            "available",
            "future",
            "ignored",
            "miss-1",
            "miss-2",
            "miss-3",
        ] {
            let mut movie = arrival.clone();
            movie.id = id.into();
            movie.title = format!("Unrelated {id}");
            movie.root_path = dir.path().join(id);
            movie.external_id = None;
            movie.metadata_json = json!({"digital_release": if id == "future" {
                Utc::now() + ChronoDuration::days(30)
            } else {
                Utc::now() - ChronoDuration::days(30)
            }});
            movie.monitored = id != "ignored";
            if id == "available" {
                movie.status = "available".into();
            }
            db.upsert_catalog_item(&movie).await.unwrap();
        }

        mgr.run_movie_backlog_cycle(&stop).await.unwrap();
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);
        assert_eq!(
            db.get_kv("movie.hunt.cursor.v1").await.unwrap(),
            Some(json!("miss-3"))
        );
        assert!(calls.load(Ordering::SeqCst) >= 3);
        mgr.run_movie_backlog_cycle(&stop).await.unwrap();
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);
        let after_wrap = calls.load(Ordering::SeqCst);
        mgr.run_movie_backlog_cycle(&stop).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), after_wrap);
    }

    #[cfg(feature = "movies")]
    #[tokio::test]
    async fn wanted_search_movie_live_rejects_mismatched_revision_and_accepts_current_revision() {
        let dir = tempdir().unwrap();
        let (mgr, _db, backend, indexer_calls) = movie_search_fixture(&dir, None).await;
        let preview = mgr
            .wanted_search(MediaKind::Movie, false, 5, true, None)
            .await
            .unwrap();
        let rev = preview["selection_revision"].as_str().unwrap().to_string();
        assert!(is_valid_selection_revision(&rev));
        assert_eq!(preview["count"], 1);
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);

        let mismatch = mgr
            .wanted_search_with_selection(
                MediaKind::Movie,
                false,
                5,
                false,
                None,
                Some("f".repeat(64)),
            )
            .await
            .unwrap_err();
        assert!(matches!(mismatch, MonarrError::Policy(ref m) if m == "wanted selection changed"));
        assert_eq!(indexer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 0);

        let live = mgr
            .wanted_search_with_selection(
                MediaKind::Movie,
                false,
                5,
                false,
                None,
                Some(rev.clone()),
            )
            .await
            .unwrap();
        assert_eq!(live["selection_revision"], rev);
        assert_eq!(live["count"], 1);
        assert_eq!(live["items"][0]["catalog_item_id"], "mov-arrival-rev");
        assert_eq!(live["items"][0]["outcome"], "grabbed");
        assert!(indexer_calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(backend.dispatched.load(Ordering::SeqCst), 1);
    }

    #[cfg(feature = "tv")]
    #[tokio::test]
    async fn w07_exit_wanted_search_defers_quota_yield_without_cooldown_and_resumes_fairly() {
        let queried_tvdb = Arc::new(Mutex::new(Vec::<String>::new()));
        let queried_r = Arc::clone(&queried_tvdb);
        let app = Router::new().route(
            "/api",
            get(
                move |axum::extract::Query(q): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    let log = Arc::clone(&queried_r);
                    async move {
                        if let Some(id) = q.get("tvdbid") {
                            log.lock().unwrap().push(id.clone());
                        }
                        r#"<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel></channel></rss>"#
                    }
                },
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("wanted_w07.db");
        let tv_root = dir.path().join("tv");
        std::fs::create_dir_all(&tv_root).unwrap();
        let router = TransferRouter::new(ExternalClientsConfig::default());

        let build_mgr = || -> (Database, MediaManager) {
            let db = Database::open(&db_path).unwrap();
            let events = EventBus::default();
            let indexers = IndexerHub::from_configs(
                &[IndexerConfig {
                    id: "wanted-w07-idx".into(),
                    name: "Wanted W07".into(),
                    kind: IndexerKind::Torznab,
                    url: url.clone(),
                    enabled: true,
                    categories: vec![5000],
                    requests_per_minute: 600,
                    burst: 20,
                    max_queries_per_hour: Some(4),
                    interactive_reserve: Some(2),
                    hunt_enabled: true,
                    ..Default::default()
                }],
                db.clone(),
                events.clone(),
            )
            .unwrap();
            let mgr = MediaManager::new(
                MediaConfig {
                    tv_root: tv_root.clone(),
                    tv_automation_enabled: true,
                    tv_automation_dry_run: false,
                    ..Default::default()
                },
                ImportMode::Hardlink,
                db.clone(),
                StorageEngine::new(db.clone()),
                indexers,
                router.clone(),
                events,
            );
            (db, mgr)
        };

        let now = Utc::now();
        {
            let (db, mgr) = build_mgr();
            for (item_id, ep_id, tvdb) in [
                ("show-1", "ep-1", 9101u64),
                ("show-2", "ep-2", 9102u64),
                ("show-3", "ep-3", 9103u64),
            ] {
                db.upsert_catalog_item(&CatalogItem {
                    id: item_id.into(),
                    kind: MediaKind::Tv,
                    title: format!("Show {item_id}"),
                    year: Some(2024),
                    external_id: Some(format!("tvdb:{tvdb}")),
                    monitored: true,
                    quality_profile: "default".into(),
                    root_path: tv_root.join(item_id),
                    status: "wanted".into(),
                    metadata_json: json!({ "tvdb_id": tvdb }),
                    created_at: now,
                    updated_at: now,
                })
                .await
                .unwrap();
                db.upsert_catalog_node(&CatalogNode {
                    id: ep_id.into(),
                    catalog_item_id: item_id.into(),
                    parent_node_id: None,
                    node_kind: CatalogNodeKind::Episode,
                    index_number: Some(1),
                    secondary_index: Some(1),
                    title: "Ep 1".into(),
                    monitored: true,
                    air_or_release_at: Some(now - ChronoDuration::days(1)),
                    status: NodeStatus::Wanted,
                    cutoff_met: false,
                    domain_meta: json!({}),
                    created_at: now,
                    updated_at: now,
                })
                .await
                .unwrap();
            }

            // Cycle 1: show-1 consumes non-reserved slot -> no_match + 24h cooldown;
            // show-2 and show-3 yield cleanly -> deferred without burning cooldown!
            let r1 = mgr
                .wanted_search(MediaKind::Tv, false, 5, false, None)
                .await
                .unwrap();
            assert_eq!(r1["items"][0]["outcome"], "no_match");
            assert_eq!(r1["items"][1]["outcome"], "deferred");
            assert_eq!(r1["items"][2]["outcome"], "deferred");
            assert_eq!(*queried_tvdb.lock().unwrap(), vec!["9101".to_string()]);
            assert!(db
                .get_kv("wanted.hunt.cooldown.v1.tv.false.show-1:ep-1")
                .await
                .unwrap()
                .is_some());
            assert!(db
                .get_kv("wanted.hunt.cooldown.v1.tv.false.show-2:ep-2")
                .await
                .unwrap()
                .is_none());

            // Clear quota window before reopen -> simulate next cycle after quota recovery.
            db.with_conn(|conn| {
                conn.execute(
                    "DELETE FROM kv_settings WHERE key LIKE 'quota.hourly.%'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
        }

        // Cycle 2: deferred targets show-2 & show-3 are prioritized first before show-1,
        // show-2 runs first, show-3 yields again -> deferred, and show-1 is held by 24h cooldown!
        queried_tvdb.lock().unwrap().clear();
        let (_db2, mgr2) = build_mgr();
        let r2 = mgr2
            .wanted_search(MediaKind::Tv, false, 5, false, None)
            .await
            .unwrap();
        assert_eq!(r2["items"][0]["catalog_item_id"], "show-2");
        assert_eq!(r2["items"][0]["outcome"], "no_match");
        assert_eq!(r2["items"][1]["catalog_item_id"], "show-3");
        assert_eq!(r2["items"][1]["outcome"], "deferred");
        assert_eq!(r2["items"][2]["catalog_item_id"], "show-1");
        assert_eq!(r2["items"][2]["outcome"], "held");
        assert_eq!(*queried_tvdb.lock().unwrap(), vec!["9102".to_string()]);
    }
}
