use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, Result};
use monarr_db::rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use monarr_db::{Database, WatchProgressRow};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub mod http;

#[cfg(test)]
mod tests;

pub const PAGE_SIZE: usize = 100;
pub const MAX_PAGES: usize = 100;
pub const MAX_TOTAL: usize = 10_000;

const MAX_IDENT_BYTES: usize = 128;
const MAX_REVISION_BYTES: usize = 256;
const KV_SNAPSHOT_PREFIX: &str = "mediaserver.external.snapshot.v1:";
const KV_REFRESH_PREFIX: &str = "mediaserver.external.refresh.v1:";
const KV_RECONCILE_PREFIX: &str = "mediaserver.external.reconcile.v1:";
const JELLYFIN_TICKS_PER_SEC: f64 = 10_000_000.0;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Provider {
    Jellyfin,
    Emby,
}

impl Provider {
    fn as_str(self) -> &'static str {
        match self {
            Self::Jellyfin => "jellyfin",
            Self::Emby => "emby",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Scope {
    pub provider: Provider,
    pub server: String,
    pub library: String,
    pub viewer: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Edition {
    pub item: String,
    pub source: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ObservedPlayback {
    pub edition: Edition,
    pub played: Option<bool>,
    pub play_count: Option<u32>,
    pub position_ticks: Option<u64>,
    pub last_played_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Page {
    pub start: usize,
    pub total: usize,
    pub items: Vec<Edition>,
    #[serde(default)]
    pub observed: Vec<ObservedPlayback>,
    /// Raw API record count on this page when multi-source items emit >1 `Edition` per item.
    #[serde(default)]
    pub record_count: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub generation: u64,
    pub complete: bool,
    pub items: Vec<Edition>,
    #[serde(default)]
    pub observed: Vec<ObservedPlayback>,
}

#[async_trait::async_trait]
pub(crate) trait Library: Send + Sync {
    async fn identify(&self, scope: &Scope) -> Result<String>;
    async fn page(&self, scope: &Scope, start: usize, limit: usize) -> Result<Page>;
    async fn refresh(&self, scope: &Scope, edition: &Edition) -> Result<()>;
    fn allows_refresh(&self) -> bool {
        true
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RefreshReceipt {
    status: RefreshStatus,
    generation: u64,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RefreshStatus {
    Claimed,
    Delivered,
}

enum ClaimOutcome {
    AlreadyRecorded,
    Claimed,
}

pub(crate) fn validate_ident(field: &str, raw: &str) -> Result<()> {
    if raw.is_empty() || raw.len() > MAX_IDENT_BYTES {
        return Err(MonarrError::Policy(format!(
            "invalid {field} identifier length"
        )));
    }
    if raw == "." || raw == ".." || raw.contains("..") {
        return Err(MonarrError::Policy(format!(
            "invalid {field} identifier dot segment"
        )));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(MonarrError::Policy(format!(
            "invalid {field} identifier characters"
        )));
    }
    Ok(())
}

fn validate_scope(scope: &Scope) -> Result<()> {
    validate_ident("scope.server", &scope.server)?;
    validate_ident("scope.library", &scope.library)?;
    validate_ident("scope.viewer", &scope.viewer)?;
    Ok(())
}

fn validate_revision(revision: &str) -> Result<()> {
    if revision.trim().is_empty()
        || revision.len() > MAX_REVISION_BYTES
        || revision.bytes().any(|b| b.is_ascii_control())
    {
        return Err(MonarrError::Policy("invalid refresh revision".into()));
    }
    Ok(())
}

fn snapshot_kv_key(scope: &Scope) -> String {
    format!(
        "{KV_SNAPSHOT_PREFIX}{}:{}:{}:{}",
        scope.provider.as_str(),
        scope.server,
        scope.library,
        scope.viewer
    )
}

fn refresh_kv_key(scope: &Scope, edition: &Edition, revision: &str) -> String {
    let mut rev_hex = String::with_capacity(revision.len() * 2);
    for b in revision.as_bytes() {
        use std::fmt::Write as _;
        let _ = write!(&mut rev_hex, "{b:02x}");
    }
    format!(
        "{KV_REFRESH_PREFIX}{}:{}:{}:{}:{}:{}:{}",
        scope.provider.as_str(),
        scope.server,
        scope.library,
        scope.viewer,
        edition.item,
        edition.source,
        rev_hex
    )
}

fn db_err(e: impl std::fmt::Display) -> MonarrError {
    MonarrError::Database(e.to_string())
}

fn load_kv_json<T: for<'de> Deserialize<'de>>(conn: &Connection, key: &str) -> Result<Option<T>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM kv_settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_err)?;
    raw.map(|s| serde_json::from_str(&s).map_err(|e| MonarrError::Parse(e.to_string())))
        .transpose()
}

fn store_kv_json<T: Serialize>(conn: &Connection, key: &str, value: &T) -> Result<()> {
    let json_str =
        serde_json::to_string(value).map_err(|e| MonarrError::Internal(e.to_string()))?;
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO kv_settings (key, value_json, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
           value_json = excluded.value_json,
           updated_at = excluded.updated_at",
        params![key, json_str, now],
    )
    .map_err(db_err)?;
    Ok(())
}

async fn begin_scan_generation(db: &Database, snap_key: String) -> Result<u64> {
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let prev: Option<Snapshot> = load_kv_json(&tx, &snap_key)?;
        let next_gen = prev
            .as_ref()
            .and_then(|s| s.generation.checked_add(1))
            .unwrap_or(1);
        let retained_items = prev.map(|s| s.items).unwrap_or_default();
        let stale = Snapshot {
            generation: next_gen,
            complete: false,
            items: retained_items,
            observed: Vec::new(),
        };
        store_kv_json(&tx, &snap_key, &stale)?;
        tx.commit().map_err(db_err)?;
        Ok(next_gen)
    })
    .await
}

async fn publish_scan_snapshot(
    db: &Database,
    snap_key: String,
    expected_gen: u64,
    items: Vec<Edition>,
    observed: Vec<ObservedPlayback>,
) -> Result<Snapshot> {
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;
        let current: Option<Snapshot> = load_kv_json(&tx, &snap_key)?;
        let Some(cur) = current else {
            return Err(MonarrError::Policy(
                "scan snapshot missing before publish".into(),
            ));
        };
        if cur.generation != expected_gen {
            return Err(MonarrError::Policy(
                "scan generation superseded before publish".into(),
            ));
        }
        let published = Snapshot {
            generation: expected_gen,
            complete: true,
            items,
            observed,
        };
        store_kv_json(&tx, &snap_key, &published)?;
        tx.commit().map_err(db_err)?;
        Ok(published)
    })
    .await
}

async fn verify_pinned_server(scope: &Scope, library: &dyn Library) -> Result<()> {
    let actual = library.identify(scope).await?;
    validate_ident("server.identify", &actual)?;
    if actual != scope.server {
        return Err(MonarrError::Policy(
            "external media server identity mismatch".into(),
        ));
    }
    Ok(())
}

fn has_reported_facts(obs: &ObservedPlayback) -> bool {
    obs.played.is_some()
        || obs.play_count.is_some()
        || obs.position_ticks.is_some()
        || obs.last_played_at.is_some()
}

/// Scan an external Jellyfin or Emby library scope and durably persist a complete snapshot.
/// Failed scans leave the durable snapshot marked incomplete while retaining the last complete items.
pub(crate) async fn scan(db: &Database, scope: &Scope, library: &dyn Library) -> Result<Snapshot> {
    validate_scope(scope)?;
    let snap_key = snapshot_kv_key(scope);
    let generation = begin_scan_generation(db, snap_key.clone()).await?;

    verify_pinned_server(scope, library).await?;

    let mut start: usize = 0;
    let mut page_count: usize = 0;
    let mut expected_total: Option<usize> = None;
    let mut collected: Vec<Edition> = Vec::new();
    let mut collected_observed: Vec<ObservedPlayback> = Vec::new();
    let mut collected_records: usize = 0;
    let mut seen_editions: HashSet<(String, String)> = HashSet::new();
    let mut seen_items_prev_pages: HashSet<String> = HashSet::new();
    let mut seen_observed: HashSet<(String, String)> = HashSet::new();

    loop {
        if page_count >= MAX_PAGES {
            return Err(MonarrError::Policy(
                "external library scan exceeded maximum page count".into(),
            ));
        }
        let page = library.page(scope, start, PAGE_SIZE).await?;
        page_count += 1;

        if page.start != start {
            return Err(MonarrError::Policy(
                "external library page start index mismatch".into(),
            ));
        }
        if page.total > MAX_TOTAL {
            return Err(MonarrError::Policy(
                "external library total exceeds maximum".into(),
            ));
        }
        if let Some(prev_total) = expected_total {
            if page.total != prev_total {
                return Err(MonarrError::Policy(
                    "external library total changed during scan".into(),
                ));
            }
        } else {
            expected_total = Some(page.total);
        }
        let page_records = page.record_count.unwrap_or(page.items.len());
        if page_records > PAGE_SIZE {
            return Err(MonarrError::Policy(
                "external library page exceeded page size".into(),
            ));
        }
        if page.record_count.is_none() && page.items.len() > PAGE_SIZE {
            return Err(MonarrError::Policy(
                "external library page exceeded page size".into(),
            ));
        }
        let Some(next_start) = start.checked_add(page_records) else {
            return Err(MonarrError::Policy("page offset overflow".into()));
        };
        if next_start > page.total {
            return Err(MonarrError::Policy(
                "external library page exceeded declared total".into(),
            ));
        }
        if page.total == 0 {
            if !page.observed.is_empty() {
                return Err(MonarrError::Policy(
                    "observed playback edition does not match page edition".into(),
                ));
            }
            break;
        }
        if page.items.is_empty() {
            return Err(MonarrError::Policy(
                "external library page truncated with empty items".into(),
            ));
        }
        if page_records < PAGE_SIZE && next_start < page.total {
            return Err(MonarrError::Policy(
                "external library page truncated before total".into(),
            ));
        }

        let mut page_editions: HashSet<(String, String)> = HashSet::with_capacity(page.items.len());
        let mut page_items: HashSet<String> = HashSet::with_capacity(page.items.len());
        for ed in page.items {
            validate_ident("edition.item", &ed.item)?;
            validate_ident("edition.source", &ed.source)?;
            let key = (ed.item.clone(), ed.source.clone());
            if !seen_editions.insert(key.clone()) {
                return Err(MonarrError::Policy(
                    "duplicate item across external library pages".into(),
                ));
            }
            if seen_items_prev_pages.contains(&ed.item) {
                return Err(MonarrError::Policy(
                    "duplicate item across external library pages".into(),
                ));
            }
            if page.record_count.is_none() && !page_items.insert(ed.item.clone()) {
                return Err(MonarrError::Policy(
                    "duplicate item across external library pages".into(),
                ));
            } else if page.record_count.is_some() {
                page_items.insert(ed.item.clone());
            }
            page_editions.insert(key);
            collected.push(ed);
        }
        seen_items_prev_pages.extend(page_items);
        collected_records = collected_records
            .checked_add(page_records)
            .ok_or_else(|| MonarrError::Policy("external library record count overflow".into()))?;

        for obs in page.observed {
            validate_ident("observed.edition.item", &obs.edition.item)?;
            validate_ident("observed.edition.source", &obs.edition.source)?;
            if !has_reported_facts(&obs) {
                return Err(MonarrError::Policy(
                    "observed playback must include at least one reported fact".into(),
                ));
            }
            let key = (obs.edition.item.clone(), obs.edition.source.clone());
            if !page_editions.contains(&key) {
                return Err(MonarrError::Policy(
                    "observed playback edition does not match page edition".into(),
                ));
            }
            if !seen_observed.insert(key) {
                return Err(MonarrError::Policy(
                    "duplicate observed playback for edition".into(),
                ));
            }
            collected_observed.push(obs);
        }

        start = next_start;
        if start == page.total {
            break;
        }
    }

    if collected_records != expected_total.unwrap_or(0) {
        return Err(MonarrError::Policy(
            "external library collected item count mismatch".into(),
        ));
    }

    verify_pinned_server(scope, library).await?;
    publish_scan_snapshot(db, snap_key, generation, collected, collected_observed).await
}

/// Read the durable snapshot for `scope`, if any.
pub async fn snapshot(db: &Database, scope: &Scope) -> Result<Option<Snapshot>> {
    validate_scope(scope)?;
    let snap_key = snapshot_kv_key(scope);
    let mut snap: Option<Snapshot> = db
        .with_conn(move |conn| load_kv_json(conn, &snap_key))
        .await?;
    if let Some(s) = &mut snap {
        if !s.complete {
            s.observed.clear();
        }
    }
    Ok(snap)
}

/// Trigger a targeted refresh for `edition` at most once per `(scope, edition, revision)`.
/// Returns `Ok(true)` iff newly delivered; duplicates and uncertain held claims return `Ok(false)`
/// without resending.
pub(crate) async fn refresh_once(
    db: &Database,
    scope: &Scope,
    edition: &Edition,
    revision: &str,
    library: &dyn Library,
) -> Result<bool> {
    if !library.allows_refresh() {
        return Err(MonarrError::Policy(
            "external library refresh is disabled for this client".into(),
        ));
    }
    validate_scope(scope)?;
    validate_ident("edition.item", &edition.item)?;
    validate_ident("edition.source", &edition.source)?;
    validate_revision(revision)?;

    let snap_key = snapshot_kv_key(scope);
    let receipt_key = refresh_kv_key(scope, edition, revision);

    let ed_check = edition.clone();
    let precheck_gen: Option<u64> = db
        .with_conn({
            let snap_key = snap_key.clone();
            let receipt_key = receipt_key.clone();
            move |conn| {
                if load_kv_json::<RefreshReceipt>(conn, &receipt_key)?.is_some() {
                    return Ok(None);
                }
                let snap: Snapshot = load_kv_json(conn, &snap_key)?.ok_or_else(|| {
                    MonarrError::Policy("no snapshot available for targeted refresh".into())
                })?;
                if !snap.complete {
                    return Err(MonarrError::Policy(
                        "snapshot is incomplete; targeted refresh refused".into(),
                    ));
                }
                if !snap.items.contains(&ed_check) {
                    return Err(MonarrError::Policy(
                        "edition not found in fresh complete snapshot".into(),
                    ));
                }
                Ok(Some(snap.generation))
            }
        })
        .await?;

    let Some(expected_gen) = precheck_gen else {
        return Ok(false);
    };

    verify_pinned_server(scope, library).await?;

    let ed_claim = edition.clone();
    let claim = db
        .with_conn({
            let snap_key = snap_key.clone();
            let receipt_key = receipt_key.clone();
            move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                if load_kv_json::<RefreshReceipt>(&tx, &receipt_key)?.is_some() {
                    return Ok(ClaimOutcome::AlreadyRecorded);
                }
                let snap: Snapshot = load_kv_json(&tx, &snap_key)?.ok_or_else(|| {
                    MonarrError::Policy("no snapshot available for targeted refresh".into())
                })?;
                if !snap.complete || snap.generation != expected_gen {
                    return Err(MonarrError::Policy(
                        "snapshot generation or completeness changed before refresh claim".into(),
                    ));
                }
                if !snap.items.contains(&ed_claim) {
                    return Err(MonarrError::Policy(
                        "edition not found in fresh complete snapshot".into(),
                    ));
                }
                let receipt = RefreshReceipt {
                    status: RefreshStatus::Claimed,
                    generation: expected_gen,
                };
                store_kv_json(&tx, &receipt_key, &receipt)?;
                tx.commit().map_err(db_err)?;
                Ok(ClaimOutcome::Claimed)
            }
        })
        .await?;

    if matches!(claim, ClaimOutcome::AlreadyRecorded) {
        return Ok(false);
    }

    library.refresh(scope, edition).await?;

    db.with_conn(move |conn| {
        let receipt = RefreshReceipt {
            status: RefreshStatus::Delivered,
            generation: expected_gen,
        };
        store_kv_json(conn, &receipt_key, &receipt)
    })
    .await?;

    Ok(true)
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExternalMediaBinding {
    pub edition: Edition,
    pub media_file_id: String,
    pub duration_secs: f64,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressResolution {
    InsertedRemote,
    UpdatedFromRemoteNewer,
    KeptLocalNewer,
    TieBrokenMonotonic,
    Unchanged,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconciledProgressReport {
    pub revision: u64,
    pub snapshot_generation: u64,
    pub applied: usize,
    pub kept_local: usize,
    pub unchanged: usize,
    pub already_applied: bool,
    pub resolutions: Vec<(String, ProgressResolution)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ExternalReconcileCursor {
    last_revision: u64,
    snapshot_generation: u64,
    last_report: ReconciledProgressReport,
}

fn reconcile_kv_key(scope: &Scope, local_profile: &str) -> String {
    format!(
        "{KV_RECONCILE_PREFIX}{}:{}:{}:{}:{}",
        scope.provider.as_str(),
        scope.server,
        scope.library,
        scope.viewer,
        local_profile
    )
}

pub(crate) fn resolve_progress_conflict(
    local: Option<&WatchProgressRow>,
    remote_pos_secs: f64,
    duration_secs: f64,
    remote_completed: bool,
    remote_ts: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> (Option<WatchProgressRow>, ProgressResolution) {
    let clamped_dur = if duration_secs.is_finite() && duration_secs > 0.0 {
        duration_secs
    } else {
        local.map_or(0.0, |r| r.duration_secs.max(0.0))
    };
    let clamped_pos = if remote_pos_secs.is_finite() && remote_pos_secs > 0.0 {
        if clamped_dur > 0.0 {
            remote_pos_secs.min(clamped_dur)
        } else {
            remote_pos_secs
        }
    } else {
        0.0
    };

    let Some(cur) = local else {
        if !remote_completed && clamped_pos <= 0.0 && remote_ts.is_none() {
            return (None, ProgressResolution::Unchanged);
        }
        return (
            Some(WatchProgressRow {
                media_file_id: String::new(),
                profile_name: String::new(),
                position_secs: clamped_pos,
                duration_secs: clamped_dur,
                completed: remote_completed,
                updated_at: remote_ts.unwrap_or(now),
            }),
            ProgressResolution::InsertedRemote,
        );
    };

    match remote_ts {
        Some(rt) if rt > cur.updated_at => {
            let changed = (clamped_pos - cur.position_secs).abs() > 0.5
                || remote_completed != cur.completed
                || (clamped_dur - cur.duration_secs).abs() > 0.5;
            if !changed {
                return (None, ProgressResolution::Unchanged);
            }
            (
                Some(WatchProgressRow {
                    media_file_id: cur.media_file_id.clone(),
                    profile_name: cur.profile_name.clone(),
                    position_secs: clamped_pos,
                    duration_secs: clamped_dur,
                    completed: remote_completed,
                    updated_at: rt,
                }),
                ProgressResolution::UpdatedFromRemoteNewer,
            )
        }
        Some(rt) if rt < cur.updated_at => (None, ProgressResolution::KeptLocalNewer),
        Some(rt) => {
            let eff_completed = cur.completed || remote_completed;
            let eff_pos = cur.position_secs.max(clamped_pos);
            let eff_dur = cur.duration_secs.max(clamped_dur);
            if eff_completed == cur.completed && (eff_pos - cur.position_secs).abs() <= 0.5 {
                return (None, ProgressResolution::Unchanged);
            }
            (
                Some(WatchProgressRow {
                    media_file_id: cur.media_file_id.clone(),
                    profile_name: cur.profile_name.clone(),
                    position_secs: eff_pos,
                    duration_secs: eff_dur,
                    completed: eff_completed,
                    updated_at: rt,
                }),
                ProgressResolution::TieBrokenMonotonic,
            )
        }
        None => {
            if cur.completed || (!remote_completed && clamped_pos <= cur.position_secs + 0.5) {
                return (None, ProgressResolution::KeptLocalNewer);
            }
            (
                Some(WatchProgressRow {
                    media_file_id: cur.media_file_id.clone(),
                    profile_name: cur.profile_name.clone(),
                    position_secs: clamped_pos.max(cur.position_secs),
                    duration_secs: cur.duration_secs.max(clamped_dur),
                    completed: remote_completed,
                    updated_at: now,
                }),
                ProgressResolution::UpdatedFromRemoteNewer,
            )
        }
    }
}

/// Reconcile observed Jellyfin/Emby playback state from the latest complete snapshot
/// for `(scope, local_profile, revision)` into local `watch_progress`.
pub async fn reconcile_progress(
    db: &Database,
    scope: &Scope,
    local_profile: &str,
    revision: u64,
    bindings: &[ExternalMediaBinding],
) -> Result<ReconciledProgressReport> {
    validate_scope(scope)?;
    let profile = local_profile.trim();
    validate_ident("local_profile", profile)?;
    if revision == 0 {
        return Err(MonarrError::Policy(
            "external reconciliation revision must be positive".into(),
        ));
    }
    for b in bindings {
        validate_ident("edition.item", &b.edition.item)?;
        validate_ident("edition.source", &b.edition.source)?;
        if b.media_file_id.trim().is_empty()
            || !b.duration_secs.is_finite()
            || b.duration_secs < 0.0
        {
            return Err(MonarrError::Policy("invalid external media binding".into()));
        }
    }

    let snap_key = snapshot_kv_key(scope);
    let cursor_key = reconcile_kv_key(scope, profile);
    let bindings_owned = bindings.to_vec();
    let profile_owned = profile.to_string();

    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_err)?;

        if let Some(prev) = load_kv_json::<ExternalReconcileCursor>(&tx, &cursor_key)? {
            if prev.last_revision > revision {
                return Err(MonarrError::Policy(
                    "stale external reconciliation revision rejected".into(),
                ));
            }
            if prev.last_revision == revision {
                let mut replay = prev.last_report;
                replay.already_applied = true;
                return Ok(replay);
            }
        }

        let snap: Snapshot = load_kv_json(&tx, &snap_key)?.ok_or_else(|| {
            MonarrError::Policy("no external snapshot available for progress reconciliation".into())
        })?;
        if !snap.complete {
            return Err(MonarrError::Policy(
                "external snapshot is incomplete; progress reconciliation refused".into(),
            ));
        }

        let mut observed_by_edition: HashMap<(&str, &str), &ObservedPlayback> =
            HashMap::with_capacity(snap.observed.len());
        for obs in &snap.observed {
            observed_by_edition.insert((&obs.edition.item, &obs.edition.source), obs);
        }

        let now = Utc::now();
        let mut applied = 0usize;
        let mut kept_local = 0usize;
        let mut unchanged = 0usize;
        let mut resolutions = Vec::with_capacity(bindings_owned.len());

        for b in &bindings_owned {
            let Some(obs) =
                observed_by_edition.get(&(b.edition.item.as_str(), b.edition.source.as_str()))
            else {
                unchanged += 1;
                resolutions.push((b.media_file_id.clone(), ProgressResolution::Unchanged));
                continue;
            };

            let active_allowed: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM media_files f
                     JOIN catalog_items c ON c.id = f.catalog_item_id
                     WHERE f.id = ?1 AND f.superseded IN (0, 1) AND NOT monarr_restricted_kind(c.kind)",
                    params![b.media_file_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if active_allowed.is_none() {
                return Err(MonarrError::NotFound(format!(
                    "media file '{}' unavailable for progress reconciliation",
                    b.media_file_id
                )));
            }

            let existing = tx
                .query_row(
                    "SELECT media_file_id, profile_name, position_secs, duration_secs, completed, updated_at
                     FROM watch_progress WHERE media_file_id = ?1 AND profile_name = ?2",
                    params![b.media_file_id, profile_owned],
                    |row| {
                        let updated: String = row.get(5)?;
                        Ok(WatchProgressRow {
                            media_file_id: row.get(0)?,
                            profile_name: row.get(1)?,
                            position_secs: row.get(2)?,
                            duration_secs: row.get(3)?,
                            completed: row.get::<_, i64>(4)? != 0,
                            updated_at: DateTime::parse_from_rfc3339(&updated)
                                .map(|d| d.with_timezone(&Utc))
                                .unwrap_or(now),
                        })
                    },
                )
                .optional()
                .map_err(db_err)?;

            let remote_pos = obs
                .position_ticks
                .map_or(0.0, |t| (t as f64) / JELLYFIN_TICKS_PER_SEC);
            let remote_completed =
                obs.played.unwrap_or(false) || obs.play_count.is_some_and(|c| c > 0);

            let (next_row, outcome) = resolve_progress_conflict(
                existing.as_ref(),
                remote_pos,
                b.duration_secs,
                remote_completed,
                obs.last_played_at,
                now,
            );
            if let Some(mut row) = next_row {
                row.media_file_id = b.media_file_id.clone();
                row.profile_name = profile_owned.clone();
                tx.execute(
                    "INSERT INTO watch_progress (media_file_id, profile_name, position_secs, duration_secs, completed, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(media_file_id, profile_name) DO UPDATE SET
                       position_secs = excluded.position_secs,
                       duration_secs = excluded.duration_secs,
                       completed = excluded.completed,
                       updated_at = excluded.updated_at",
                    params![
                        row.media_file_id,
                        row.profile_name,
                        row.position_secs,
                        row.duration_secs,
                        i64::from(row.completed),
                        row.updated_at.to_rfc3339(),
                    ],
                )
                .map_err(db_err)?;
                applied += 1;
            } else if matches!(outcome, ProgressResolution::KeptLocalNewer) {
                kept_local += 1;
            } else {
                unchanged += 1;
            }
            resolutions.push((b.media_file_id.clone(), outcome));
        }

        let report = ReconciledProgressReport {
            revision,
            snapshot_generation: snap.generation,
            applied,
            kept_local,
            unchanged,
            already_applied: false,
            resolutions,
        };
        store_kv_json(
            &tx,
            &cursor_key,
            &ExternalReconcileCursor {
                last_revision: revision,
                snapshot_generation: snap.generation,
                last_report: report.clone(),
            },
        )?;
        tx.commit().map_err(db_err)?;
        Ok(report)
    })
    .await
}

#[cfg(test)]
mod observed_tests {
    use super::*;
    use std::sync::Mutex;

    struct StubObservedLibrary {
        server: String,
        pages: Mutex<Vec<Result<Page>>>,
    }

    impl StubObservedLibrary {
        fn new(server: &str, pages: Vec<Result<Page>>) -> Self {
            Self {
                server: server.to_string(),
                pages: Mutex::new(pages),
            }
        }
    }

    #[async_trait::async_trait]
    impl Library for StubObservedLibrary {
        async fn identify(&self, _scope: &Scope) -> Result<String> {
            Ok(self.server.clone())
        }

        async fn page(&self, _scope: &Scope, _start: usize, _limit: usize) -> Result<Page> {
            let mut guard = self.pages.lock().unwrap();
            if guard.is_empty() {
                Err(MonarrError::Network("unexpected page request".into()))
            } else {
                guard.remove(0)
            }
        }

        async fn refresh(&self, _scope: &Scope, _edition: &Edition) -> Result<()> {
            Ok(())
        }
    }

    fn test_scope() -> Scope {
        Scope {
            provider: Provider::Jellyfin,
            server: "srv-obs".to_string(),
            library: "lib-obs".to_string(),
            viewer: "viewer-obs".to_string(),
        }
    }

    #[test]
    fn observed_playback_serde_compat_defaults_empty_and_roundtrips() {
        let legacy_snap: Snapshot =
            serde_json::from_str(r#"{"generation":1,"complete":true,"items":[]}"#).unwrap();
        assert!(legacy_snap.observed.is_empty());

        let legacy_page: Page =
            serde_json::from_str(r#"{"start":0,"total":0,"items":[]}"#).unwrap();
        assert!(legacy_page.observed.is_empty());

        let ts = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let snap = Snapshot {
            generation: 2,
            complete: true,
            items: vec![Edition {
                item: "item-1".to_string(),
                source: "src-1".to_string(),
            }],
            observed: vec![ObservedPlayback {
                edition: Edition {
                    item: "item-1".to_string(),
                    source: "src-1".to_string(),
                },
                played: Some(true),
                play_count: Some(3),
                position_ticks: Some(42_000),
                last_played_at: Some(ts),
            }],
        };
        let encoded = serde_json::to_string(&snap).unwrap();
        let decoded: Snapshot = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, snap);
    }

    #[tokio::test]
    async fn scan_persists_observed_playback_and_hides_observations_when_incomplete() {
        let db = Database::open_in_memory().unwrap();
        let scope = test_scope();
        let ed1 = Edition {
            item: "item-1".to_string(),
            source: "src-1".to_string(),
        };
        let ed2 = Edition {
            item: "item-2".to_string(),
            source: "src-2".to_string(),
        };
        let obs1 = ObservedPlayback {
            edition: ed1.clone(),
            played: Some(true),
            play_count: Some(1),
            position_ticks: None,
            last_played_at: None,
        };

        let lib_ok = StubObservedLibrary::new(
            "srv-obs",
            vec![Ok(Page {
                start: 0,
                total: 2,
                items: vec![ed1.clone(), ed2.clone()],
                observed: vec![obs1.clone()],
                record_count: None,
            })],
        );
        let snap = scan(&db, &scope, &lib_ok).await.unwrap();
        assert!(snap.complete);
        assert_eq!(snap.generation, 1);
        assert_eq!(snap.items, vec![ed1.clone(), ed2.clone()]);
        assert_eq!(snap.observed, vec![obs1.clone()]);

        let loaded = snapshot(&db, &scope).await.unwrap().unwrap();
        assert_eq!(loaded, snap);

        // Failing subsequent scan increments generation, marks incomplete, retains prior items, and hides observations.
        let lib_fail = StubObservedLibrary::new(
            "srv-obs",
            vec![Err(MonarrError::Network("upstream failure".into()))],
        );
        assert!(scan(&db, &scope, &lib_fail).await.is_err());

        let after_fail = snapshot(&db, &scope).await.unwrap().unwrap();
        assert!(!after_fail.complete);
        assert_eq!(after_fail.generation, 2);
        assert_eq!(after_fail.items, vec![ed1.clone(), ed2.clone()]);
        assert!(after_fail.observed.is_empty());

        // Even if an incomplete snapshot in storage has observations, snapshot() hides them on read.
        let snap_key = snapshot_kv_key(&scope);
        let polluted = Snapshot {
            generation: 2,
            complete: false,
            items: vec![ed1],
            observed: vec![obs1],
        };
        db.with_conn(move |conn| store_kv_json(conn, &snap_key, &polluted))
            .await
            .unwrap();
        let sanitized = snapshot(&db, &scope).await.unwrap().unwrap();
        assert!(!sanitized.complete);
        assert!(sanitized.observed.is_empty());
    }

    #[tokio::test]
    async fn scan_rejects_empty_mismatched_and_duplicate_observations() {
        let db = Database::open_in_memory().unwrap();
        let scope = test_scope();
        let ed1 = Edition {
            item: "item-1".to_string(),
            source: "src-1".to_string(),
        };

        // Empty reported facts rejected.
        let lib_empty = StubObservedLibrary::new(
            "srv-obs",
            vec![Ok(Page {
                start: 0,
                total: 1,
                items: vec![ed1.clone()],
                observed: vec![ObservedPlayback {
                    edition: ed1.clone(),
                    played: None,
                    play_count: None,
                    position_ticks: None,
                    last_played_at: None,
                }],
                record_count: None,
            })],
        );
        assert!(scan(&db, &scope, &lib_empty).await.is_err());

        // Mismatched source on edition rejected.
        let lib_mismatch = StubObservedLibrary::new(
            "srv-obs",
            vec![Ok(Page {
                start: 0,
                total: 1,
                items: vec![ed1.clone()],
                observed: vec![ObservedPlayback {
                    edition: Edition {
                        item: "item-1".to_string(),
                        source: "src-other".to_string(),
                    },
                    played: Some(false),
                    play_count: None,
                    position_ticks: None,
                    last_played_at: None,
                }],
                record_count: None,
            })],
        );
        assert!(scan(&db, &scope, &lib_mismatch).await.is_err());

        // Duplicate observation for exact edition rejected.
        let lib_dup = StubObservedLibrary::new(
            "srv-obs",
            vec![Ok(Page {
                start: 0,
                total: 1,
                items: vec![ed1.clone()],
                observed: vec![
                    ObservedPlayback {
                        edition: ed1.clone(),
                        played: Some(true),
                        play_count: None,
                        position_ticks: None,
                        last_played_at: None,
                    },
                    ObservedPlayback {
                        edition: ed1,
                        played: Some(false),
                        play_count: None,
                        position_ticks: None,
                        last_played_at: None,
                    },
                ],
                record_count: None,
            })],
        );
        assert!(scan(&db, &scope, &lib_dup).await.is_err());
    }
}
