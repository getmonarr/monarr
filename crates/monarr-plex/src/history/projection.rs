use crate::history::{resolve_server_scope, sha256_hex};
use crate::PlexClient;
use monarr_core::{MonarrError, Result};
use monarr_db::rusqlite::{params, OptionalExtension, Transaction};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const KV_SCOPED_PROJECTION_PREFIX: &str = "plex.history_projection.v1.";
const KV_SCOPED_PROJECTION_ACCOUNTS_PREFIX: &str = "plex.history_projection_accounts.v1.";
const MAX_PROJECTED_EVENTS_PER_ACCOUNT: usize = 10_000;
const KV_SELECT_SQL: &str = "SELECT value_json FROM kv_settings WHERE key = ?1";
const KV_UPSERT_SQL: &str =
    "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
     ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryCompleteness {
    Unknown,
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPrincipal {
    pub principal_id: String,
    pub server_scope: String,
    pub allowed_libraries: Vec<String>,
    pub account_scope: String,
    pub allow_titles: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryProjectionQuery {
    pub target_principal_id: String,
    pub server_scope: String,
    pub section_key: Option<String>,
    pub account_scope: String,
    pub include_titles: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectedHistoryEntry {
    pub dedup_key: String,
    pub rating_key: String,
    pub section_key: String,
    pub catalog_item_id: String,
    pub account_id: String,
    pub viewed_at_epoch: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryProjection {
    pub server_scope_fp: String,
    pub account_scope_fp: String,
    pub completeness: HistoryCompleteness,
    pub observed_count: usize,
    pub total_count: Option<usize>,
    pub watermark_epoch: Option<i64>,
    pub entries: Vec<ProjectedHistoryEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryAggregateProjection {
    pub server_scope_fp: String,
    pub account_scope_fp: String,
    pub completeness: HistoryCompleteness,
    pub observed_count: usize,
    pub total_count: Option<usize>,
    pub by_library: BTreeMap<String, usize>,
    pub watermark_epoch: Option<i64>,
}

#[derive(Debug, Clone)]
pub(crate) struct ProjectionIngestEvent {
    pub dedup_key: String,
    pub rating_key: String,
    pub section_key: String,
    pub catalog_item_id: String,
    pub title: String,
    pub account_id: String,
    pub viewed_at_epoch: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredProjectedEvent {
    rating_key: String,
    section_key: String,
    catalog_item_id: String,
    title: String,
    account_id: String,
    viewed_at_epoch: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScopedHistoryProjectionState {
    server_scope_fp: String,
    account_scope_fp: String,
    completeness: HistoryCompleteness,
    watermark_epoch: Option<i64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    per_library_watermarks: BTreeMap<String, i64>,
    #[serde(default)]
    events: BTreeMap<String, StoredProjectedEvent>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ServerProjectionAccounts {
    server_scope_fp: String,
    #[serde(default)]
    accounts: BTreeSet<String>,
}

fn projection_kv_key(server_scope: &str, account_scope: Option<&str>) -> String {
    let canonical = serde_json::json!({
        "server": server_scope,
        "account": account_scope,
    });
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    format!("{KV_SCOPED_PROJECTION_PREFIX}{}", sha256_hex(&bytes))
}

fn projection_accounts_kv_key(server_scope: &str) -> String {
    format!(
        "{KV_SCOPED_PROJECTION_ACCOUNTS_PREFIX}{}",
        sha256_hex(server_scope.as_bytes())
    )
}

fn account_scope_fingerprint(account_scope: Option<&str>) -> String {
    let canonical = serde_json::json!({ "account": account_scope });
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    sha256_hex(&bytes)
}

pub async fn server_scope_for_client(client: &PlexClient) -> Result<String> {
    resolve_server_scope(client).await
}

fn get_kv_tx(tx: &Transaction<'_>, key: &str) -> Result<Option<String>> {
    let mut stmt = tx
        .prepare_cached(KV_SELECT_SQL)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    stmt.query_row(params![key], |row| row.get::<_, String>(0))
        .optional()
        .map_err(|e| MonarrError::Database(e.to_string()))
}

fn set_kv_tx(tx: &Transaction<'_>, key: &str, value_json: &str, updated_at: &str) -> Result<()> {
    let mut stmt = tx
        .prepare_cached(KV_UPSERT_SQL)
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    stmt.execute(params![key, value_json, updated_at])
        .map_err(|e| MonarrError::Database(e.to_string()))?;
    Ok(())
}

fn per_library_watermarks_for_events(events: &[&ProjectionIngestEvent]) -> BTreeMap<String, i64> {
    let mut per_library: BTreeMap<String, i64> = BTreeMap::new();
    for ev in events {
        let normalized_account = ev.account_id.trim();
        let normalized_section = ev.section_key.trim();
        if normalized_account.is_empty() || normalized_section.is_empty() {
            continue;
        }
        per_library
            .entry(normalized_section.to_string())
            .and_modify(|prev| *prev = (*prev).max(ev.viewed_at_epoch))
            .or_insert(ev.viewed_at_epoch);
    }
    per_library
}

#[allow(clippy::too_many_arguments)]
fn upsert_account_projection_tx(
    tx: &Transaction<'_>,
    server_scope: &str,
    server_scope_fp: &str,
    account_scope: &str,
    complete: bool,
    watermark_epoch: Option<i64>,
    ingested_events: &[&ProjectionIngestEvent],
    per_library_watermarks: &BTreeMap<String, i64>,
    updated_at: &str,
) -> Result<()> {
    let key = projection_kv_key(server_scope, Some(account_scope));
    let account_scope_fp = account_scope_fingerprint(Some(account_scope));

    let mut state = match get_kv_tx(tx, &key)? {
        Some(raw) => {
            let parsed: ScopedHistoryProjectionState = serde_json::from_str(&raw).map_err(|e| {
                MonarrError::Parse(format!("invalid persisted history projection state: {e}"))
            })?;
            if parsed.server_scope_fp != server_scope_fp
                || parsed.account_scope_fp != account_scope_fp
            {
                return Err(MonarrError::Policy(
                    "history projection scope fingerprint mismatch".into(),
                ));
            }
            parsed
        }
        None => ScopedHistoryProjectionState {
            server_scope_fp: server_scope_fp.to_string(),
            account_scope_fp,
            completeness: HistoryCompleteness::Unknown,
            watermark_epoch: None,
            per_library_watermarks: BTreeMap::new(),
            events: BTreeMap::new(),
        },
    };

    let mut changed = false;
    let mut cap_exceeded = state.events.len() > MAX_PROJECTED_EVENTS_PER_ACCOUNT;
    for ev in ingested_events {
        let normalized_account = ev.account_id.trim();
        let normalized_section = ev.section_key.trim();
        if normalized_account.is_empty()
            || normalized_account != account_scope
            || normalized_section.is_empty()
        {
            continue;
        }
        if state.events.contains_key(&ev.dedup_key) {
            continue;
        }
        if state.events.len() >= MAX_PROJECTED_EVENTS_PER_ACCOUNT {
            cap_exceeded = true;
            continue;
        }
        state.events.insert(
            ev.dedup_key.clone(),
            StoredProjectedEvent {
                rating_key: ev.rating_key.clone(),
                section_key: normalized_section.to_string(),
                catalog_item_id: ev.catalog_item_id.clone(),
                title: ev.title.clone(),
                account_id: normalized_account.to_string(),
                viewed_at_epoch: ev.viewed_at_epoch,
            },
        );
        changed = true;
    }

    let next_completeness = if complete && !cap_exceeded {
        HistoryCompleteness::Complete
    } else {
        HistoryCompleteness::Unknown
    };
    if state.completeness != next_completeness {
        state.completeness = next_completeness;
        changed = true;
    }
    if let Some(wm) = watermark_epoch {
        let next_wm = Some(state.watermark_epoch.map_or(wm, |prev| prev.max(wm)));
        if state.watermark_epoch != next_wm {
            state.watermark_epoch = next_wm;
            changed = true;
        }
    }
    for (sec, wm) in per_library_watermarks {
        let normalized_section = sec.trim();
        if normalized_section.is_empty() {
            continue;
        }
        let next_sec_wm = state
            .per_library_watermarks
            .get(normalized_section)
            .map_or(*wm, |prev| (*prev).max(*wm));
        if state.per_library_watermarks.get(normalized_section) != Some(&next_sec_wm) {
            state
                .per_library_watermarks
                .insert(normalized_section.to_string(), next_sec_wm);
            changed = true;
        }
    }

    if !changed {
        return Ok(());
    }
    let val = serde_json::to_string(&state)
        .map_err(|e| MonarrError::Parse(format!("failed to serialize history projection: {e}")))?;
    set_kv_tx(tx, &key, &val, updated_at)
}

fn ensure_tracked_accounts_tx(
    tx: &Transaction<'_>,
    server_scope: &str,
    server_scope_fp: &str,
    add_accounts: impl IntoIterator<Item = String>,
    updated_at: &str,
) -> Result<ServerProjectionAccounts> {
    let accounts_key = projection_accounts_kv_key(server_scope);
    let mut tracked = match get_kv_tx(tx, &accounts_key)? {
        Some(raw) => {
            let parsed: ServerProjectionAccounts = serde_json::from_str(&raw).map_err(|e| {
                MonarrError::Parse(format!("invalid persisted projection account index: {e}"))
            })?;
            if parsed.server_scope_fp != server_scope_fp {
                return Err(MonarrError::Policy(
                    "projection account index scope mismatch".into(),
                ));
            }
            parsed
        }
        None => ServerProjectionAccounts {
            server_scope_fp: server_scope_fp.to_string(),
            accounts: BTreeSet::new(),
        },
    };
    let prev_len = tracked.accounts.len();
    tracked.accounts.extend(add_accounts);
    if tracked.accounts.len() != prev_len {
        let val = serde_json::to_string(&tracked).map_err(|e| {
            MonarrError::Parse(format!("failed to serialize projection account index: {e}"))
        })?;
        set_kv_tx(tx, &accounts_key, &val, updated_at)?;
    }
    Ok(tracked)
}

pub(crate) fn record_sync_projection_tx(
    tx: &Transaction<'_>,
    server_scope: &str,
    account_scope: Option<&str>,
    complete: bool,
    watermark_epoch: Option<i64>,
    ingested_events: &[ProjectionIngestEvent],
) -> Result<()> {
    let clean_server = server_scope.trim();
    if clean_server.is_empty() {
        return Err(MonarrError::Policy(
            "server scope is required for history projection".into(),
        ));
    }
    let clean_account = account_scope.map(str::trim).filter(|s| !s.is_empty());
    let updated_at = chrono::Utc::now().to_rfc3339();
    let server_scope_fp = sha256_hex(clean_server.as_bytes());

    if let Some(clean_account) = clean_account {
        let _ = ensure_tracked_accounts_tx(
            tx,
            clean_server,
            &server_scope_fp,
            std::iter::once(clean_account.to_string()),
            &updated_at,
        )?;
        let scoped_events: Vec<&ProjectionIngestEvent> = ingested_events
            .iter()
            .filter(|ev| ev.account_id.trim() == clean_account)
            .collect();
        let scoped_per_library = per_library_watermarks_for_events(&scoped_events);
        return upsert_account_projection_tx(
            tx,
            clean_server,
            &server_scope_fp,
            clean_account,
            complete,
            watermark_epoch,
            &scoped_events,
            &scoped_per_library,
            &updated_at,
        );
    }

    let mut by_account: BTreeMap<String, Vec<&ProjectionIngestEvent>> = BTreeMap::new();
    for ev in ingested_events {
        let normalized_account = ev.account_id.trim();
        if normalized_account.is_empty() {
            continue;
        }
        by_account
            .entry(normalized_account.to_string())
            .or_default()
            .push(ev);
    }

    let tracked = ensure_tracked_accounts_tx(
        tx,
        clean_server,
        &server_scope_fp,
        by_account.keys().cloned(),
        &updated_at,
    )?;

    for account in &tracked.accounts {
        let acct_events = by_account.get(account).map(Vec::as_slice).unwrap_or(&[]);
        let acct_per_library = per_library_watermarks_for_events(acct_events);
        upsert_account_projection_tx(
            tx,
            clean_server,
            &server_scope_fp,
            account,
            complete,
            watermark_epoch,
            acct_events,
            &acct_per_library,
            &updated_at,
        )?;
    }

    Ok(())
}

#[cfg(test)]
pub(crate) async fn record_sync_projection(
    db: &Database,
    server_scope: &str,
    account_scope: Option<&str>,
    complete: bool,
    watermark_epoch: Option<i64>,
    ingested_events: &[ProjectionIngestEvent],
) -> Result<()> {
    let clean_server = server_scope.trim();
    if clean_server.is_empty() {
        return Err(MonarrError::Policy(
            "server scope is required for history projection".into(),
        ));
    }
    let server_scope = clean_server.to_string();
    let account_scope = account_scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let events = ingested_events.to_vec();

    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        record_sync_projection_tx(
            &tx,
            &server_scope,
            account_scope.as_deref(),
            complete,
            watermark_epoch,
            &events,
        )?;
        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

struct AuthorizedScope {
    server_scope: String,
    account_scope: String,
    allowed_libraries: BTreeSet<String>,
    include_titles: bool,
}

fn authorize_query(
    principal: &HistoryPrincipal,
    query: &HistoryProjectionQuery,
    allow_titles_in_output: bool,
) -> Result<AuthorizedScope> {
    let caller_id = principal.principal_id.trim();
    let target_id = query.target_principal_id.trim();
    if caller_id.is_empty() || target_id.is_empty() {
        return Err(MonarrError::Policy(
            "principal identity is required for history projection".into(),
        ));
    }
    if caller_id != target_id {
        return Err(MonarrError::Policy(
            "cannot query another principal's viewing history".into(),
        ));
    }

    let caller_server = principal.server_scope.trim();
    let target_server = query.server_scope.trim();
    if caller_server.is_empty() || target_server.is_empty() || caller_server != target_server {
        return Err(MonarrError::Policy(
            "unauthorized server scope for history projection".into(),
        ));
    }

    let caller_account = principal.account_scope.trim();
    let target_account = query.account_scope.trim();
    if caller_account.is_empty() || target_account.is_empty() || caller_account != target_account {
        return Err(MonarrError::Policy(
            "unauthorized account scope for history projection".into(),
        ));
    }

    let mut allowed: BTreeSet<String> = principal
        .allowed_libraries
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if allowed.is_empty() {
        return Err(MonarrError::Policy(
            "principal has no authorized library scopes".into(),
        ));
    }

    if let Some(ref requested_section) = query.section_key {
        let sec = requested_section.trim();
        if sec.is_empty() || !allowed.contains(sec) {
            return Err(MonarrError::Policy(
                "unauthorized library section for history projection".into(),
            ));
        }
        allowed.clear();
        allowed.insert(sec.to_string());
    }

    Ok(AuthorizedScope {
        server_scope: caller_server.to_string(),
        account_scope: caller_account.to_string(),
        allowed_libraries: allowed,
        include_titles: allow_titles_in_output && principal.allow_titles && query.include_titles,
    })
}

async fn load_authorized_state(
    db: &Database,
    scope: &AuthorizedScope,
) -> Result<(String, String, Option<ScopedHistoryProjectionState>)> {
    let key = projection_kv_key(&scope.server_scope, Some(&scope.account_scope));
    let server_scope_fp = sha256_hex(scope.server_scope.as_bytes());
    let account_scope_fp = account_scope_fingerprint(Some(&scope.account_scope));
    let state = match db.get_kv(&key).await? {
        Some(v) => {
            let parsed: ScopedHistoryProjectionState = serde_json::from_value(v).map_err(|e| {
                MonarrError::Parse(format!("invalid persisted history projection state: {e}"))
            })?;
            if parsed.server_scope_fp != server_scope_fp
                || parsed.account_scope_fp != account_scope_fp
            {
                return Err(MonarrError::Policy(
                    "history projection scope fingerprint mismatch".into(),
                ));
            }
            Some(parsed)
        }
        None => None,
    };
    Ok((server_scope_fp, account_scope_fp, state))
}

fn authorized_watermark_epoch(
    state: &ScopedHistoryProjectionState,
    account_scope: &str,
    allowed_libraries: &BTreeSet<String>,
) -> Option<i64> {
    let from_events = state
        .events
        .values()
        .filter(|ev| {
            ev.account_id.trim() == account_scope && allowed_libraries.contains(&ev.section_key)
        })
        .map(|ev| ev.viewed_at_epoch)
        .max();
    // Older mixed persisted states may carry foreign-account events or tainted
    // per_library_watermarks; only trust per_library_watermarks when all stored
    // events belong to the requested account_scope.
    let has_foreign_events = state
        .events
        .values()
        .any(|ev| ev.account_id.trim() != account_scope);
    let from_per_library = if !state.events.is_empty() && !has_foreign_events {
        allowed_libraries
            .iter()
            .filter_map(|lib| state.per_library_watermarks.get(lib).copied())
            .max()
    } else {
        None
    };
    match (from_events, from_per_library) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

pub async fn read_history_projection(
    db: &Database,
    principal: &HistoryPrincipal,
    query: &HistoryProjectionQuery,
) -> Result<HistoryProjection> {
    let scope = authorize_query(principal, query, true)?;
    let (server_scope_fp, account_scope_fp, state_opt) = load_authorized_state(db, &scope).await?;

    let Some(state) = state_opt else {
        return Ok(HistoryProjection {
            server_scope_fp,
            account_scope_fp,
            completeness: HistoryCompleteness::Unknown,
            observed_count: 0,
            total_count: None,
            watermark_epoch: None,
            entries: Vec::new(),
        });
    };

    let watermark_epoch =
        authorized_watermark_epoch(&state, &scope.account_scope, &scope.allowed_libraries);
    let mut entries: Vec<ProjectedHistoryEntry> = state
        .events
        .into_iter()
        .filter(|(_, ev)| {
            ev.account_id.trim() == scope.account_scope
                && scope.allowed_libraries.contains(&ev.section_key)
        })
        .map(|(dedup_key, ev)| ProjectedHistoryEntry {
            dedup_key,
            rating_key: ev.rating_key,
            section_key: ev.section_key,
            catalog_item_id: ev.catalog_item_id,
            account_id: ev.account_id,
            viewed_at_epoch: ev.viewed_at_epoch,
            title: scope.include_titles.then_some(ev.title),
        })
        .collect();
    entries.sort_by(|a, b| {
        a.viewed_at_epoch
            .cmp(&b.viewed_at_epoch)
            .then_with(|| a.dedup_key.cmp(&b.dedup_key))
    });

    let observed_count = entries.len();
    let total_count = match state.completeness {
        HistoryCompleteness::Complete => Some(observed_count),
        HistoryCompleteness::Unknown => None,
    };

    Ok(HistoryProjection {
        server_scope_fp,
        account_scope_fp,
        completeness: state.completeness,
        observed_count,
        total_count,
        watermark_epoch,
        entries,
    })
}

pub async fn read_history_aggregate(
    db: &Database,
    principal: &HistoryPrincipal,
    query: &HistoryProjectionQuery,
) -> Result<HistoryAggregateProjection> {
    let scope = authorize_query(principal, query, false)?;
    let (server_scope_fp, account_scope_fp, state_opt) = load_authorized_state(db, &scope).await?;

    let Some(state) = state_opt else {
        return Ok(HistoryAggregateProjection {
            server_scope_fp,
            account_scope_fp,
            completeness: HistoryCompleteness::Unknown,
            observed_count: 0,
            total_count: None,
            by_library: BTreeMap::new(),
            watermark_epoch: None,
        });
    };

    let watermark_epoch =
        authorized_watermark_epoch(&state, &scope.account_scope, &scope.allowed_libraries);
    let mut by_library: BTreeMap<String, usize> = BTreeMap::new();
    let mut observed_count = 0usize;
    for ev in state.events.values() {
        if ev.account_id.trim() == scope.account_scope
            && scope.allowed_libraries.contains(&ev.section_key)
        {
            *by_library.entry(ev.section_key.clone()).or_insert(0) += 1;
            observed_count += 1;
        }
    }

    let total_count = match state.completeness {
        HistoryCompleteness::Complete => Some(observed_count),
        HistoryCompleteness::Unknown => None,
    };

    Ok(HistoryAggregateProjection {
        server_scope_fp,
        account_scope_fp,
        completeness: state.completeness,
        observed_count,
        total_count,
        by_library,
        watermark_epoch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::tests::{seed_linked_movie, spawn_scoped_history_fixture, BASE_TS};
    use crate::history::{sync_watch_history, sync_watch_history_scoped};
    use axum::{
        extract::Query,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::get,
        Json, Router,
    };
    use chrono::Utc;
    use monarr_core::{CatalogItem, EventBus, MediaKind, SecretString};
    use monarr_db::plex::{PlexItemRow, PlexSectionRow};
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn projection_separates_same_external_session_ids_across_servers_and_accounts() {
        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;
        let bus = EventBus::default();

        let (client_a, server_a) =
            spawn_scoped_history_fixture("srv-a", "rk-1", vec![(5, 1)]).await;
        let (client_b, server_b) =
            spawn_scoped_history_fixture("srv-b", "rk-1", vec![(5, 1)]).await;

        let rep_a = sync_watch_history_scoped(&client_a, &db, &bus, false, Some("1"))
            .await
            .unwrap();
        assert!(rep_a.complete);
        assert_eq!(rep_a.ingested, 1);

        let rep_b = sync_watch_history_scoped(&client_b, &db, &bus, false, Some("1"))
            .await
            .unwrap();
        assert!(rep_b.complete);
        assert_eq!(rep_b.ingested, 1);

        let scope_a = server_scope_for_client(&client_a).await.unwrap();
        let scope_b = server_scope_for_client(&client_b).await.unwrap();

        let principal_a = HistoryPrincipal {
            principal_id: "user-1".into(),
            server_scope: scope_a.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "1".into(),
            allow_titles: true,
        };
        let proj_a = read_history_projection(
            &db,
            &principal_a,
            &HistoryProjectionQuery {
                target_principal_id: "user-1".into(),
                server_scope: scope_a.clone(),
                section_key: None,
                account_scope: "1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_a.completeness, HistoryCompleteness::Complete);
        assert_eq!(proj_a.observed_count, 1);
        assert_eq!(proj_a.total_count, Some(1));
        assert_eq!(proj_a.entries[0].title.as_deref(), Some("Arrival"));

        let principal_b = HistoryPrincipal {
            principal_id: "user-1".into(),
            server_scope: scope_b.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "1".into(),
            allow_titles: true,
        };
        let proj_b = read_history_projection(
            &db,
            &principal_b,
            &HistoryProjectionQuery {
                target_principal_id: "user-1".into(),
                server_scope: scope_b.clone(),
                section_key: None,
                account_scope: "1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_b.completeness, HistoryCompleteness::Complete);
        assert_eq!(proj_b.observed_count, 1);
        assert_eq!(proj_b.total_count, Some(1));
        assert_ne!(proj_a.entries[0].dedup_key, proj_b.entries[0].dedup_key);

        // Wrong alias-like account distinct from provider ID "1" must not match.
        let wrong_alias_principal = HistoryPrincipal {
            principal_id: "user-1".into(),
            server_scope: scope_a.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "acct-1".into(),
            allow_titles: true,
        };
        let proj_wrong_alias = read_history_projection(
            &db,
            &wrong_alias_principal,
            &HistoryProjectionQuery {
                target_principal_id: "user-1".into(),
                server_scope: scope_a.clone(),
                section_key: None,
                account_scope: "acct-1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_wrong_alias.observed_count, 0);
        assert!(proj_wrong_alias.entries.is_empty());
        assert_eq!(proj_wrong_alias.watermark_epoch, None);

        // Principal authorized only for server A cannot query server B.
        let cross_server = read_history_projection(
            &db,
            &principal_a,
            &HistoryProjectionQuery {
                target_principal_id: "user-1".into(),
                server_scope: scope_b,
                section_key: None,
                account_scope: "1".into(),
                include_titles: false,
            },
        )
        .await;
        assert!(matches!(cross_server, Err(MonarrError::Policy(_))));

        server_a.abort();
        server_b.abort();
    }

    #[tokio::test]
    async fn projection_partial_final_page_reports_unknown_completeness_and_completes_on_replay() {
        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;

        let mut plays: Vec<(i64, i64)> = (0..399).map(|i| (i, 1)).collect();
        // Duplicate stop on page 0 at offset 50 for account 1.
        plays.push((50, 1));
        // Page 2 (final partial page) has 50 new plays.
        for i in 399..449 {
            plays.push((i, 1));
        }

        let plays = Arc::new(plays);
        let truncate_final = Arc::new(AtomicBool::new(true));
        let truncate_ref = truncate_final.clone();
        let app = Router::new()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "srv-proj-partial",
                            "friendlyName": "Fixture",
                            "version": "1.0"
                        }
                    }))
                }),
            )
            .route(
                "/status/sessions/history/all",
                get(
                    move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                        let plays = plays.clone();
                        let truncate_final = truncate_ref.clone();
                        async move {
                            let start: usize = headers
                                .get("X-Plex-Container-Start")
                                .and_then(|v| v.to_str().ok())
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(0);
                            let size: usize = headers
                                .get("X-Plex-Container-Size")
                                .and_then(|v| v.to_str().ok())
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(200);
                            if truncate_final.load(Ordering::SeqCst) && start >= 400 {
                                return (StatusCode::OK, "{\"MediaContainer\":").into_response();
                            }
                            let since = q.get("viewedAt>").and_then(|s| s.parse::<i64>().ok());
                            let mut rows: Vec<(i64, i64)> = plays
                                .iter()
                                .map(|(offset, acct)| (BASE_TS + offset, *acct))
                                .filter(|(ts, _)| since.is_none_or(|s| *ts > s))
                                .collect();
                            rows.sort_by_key(|(ts, _)| *ts);
                            let items: Vec<Value> = rows
                                .into_iter()
                                .skip(start)
                                .take(size)
                                .map(|(ts, acct)| {
                                    json!({
                                        "ratingKey": "rk-1",
                                        "title": "Arrival",
                                        "type": "movie",
                                        "accountID": acct,
                                        "account": format!("User{acct}"),
                                        "viewedAt": ts
                                    })
                                })
                                .collect();
                            Json(json!({ "MediaContainer": { "Metadata": items } })).into_response()
                        }
                    },
                ),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        let bus = EventBus::default();

        let rep1 = sync_watch_history_scoped(&client, &db, &bus, false, Some("1"))
            .await
            .unwrap();
        assert!(!rep1.complete);

        let scope = server_scope_for_client(&client).await.unwrap();
        let principal = HistoryPrincipal {
            principal_id: "viewer-1".into(),
            server_scope: scope.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "1".into(),
            allow_titles: true,
        };
        let query = HistoryProjectionQuery {
            target_principal_id: "viewer-1".into(),
            server_scope: scope.clone(),
            section_key: None,
            account_scope: "1".into(),
            include_titles: true,
        };

        // Partial page must report Unknown completeness, never Complete and never 0.
        let partial_proj = read_history_projection(&db, &principal, &query)
            .await
            .unwrap();
        assert_eq!(partial_proj.completeness, HistoryCompleteness::Unknown);
        assert_eq!(partial_proj.total_count, None);
        assert_eq!(partial_proj.observed_count, 399);

        // Replay after recovery completes and deduplicates overlapping/duplicate events.
        truncate_final.store(false, Ordering::SeqCst);
        let rep2 = sync_watch_history_scoped(&client, &db, &bus, false, Some("1"))
            .await
            .unwrap();
        assert!(rep2.complete);

        let complete_proj = read_history_projection(&db, &principal, &query)
            .await
            .unwrap();
        assert_eq!(complete_proj.completeness, HistoryCompleteness::Complete);
        assert_eq!(complete_proj.observed_count, 449);
        assert_eq!(complete_proj.total_count, Some(449));

        // Wrong alias-like account distinct from provider ID "1" must not match.
        let wrong_alias_principal = HistoryPrincipal {
            principal_id: "viewer-1".into(),
            server_scope: scope.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "acct-partial".into(),
            allow_titles: true,
        };
        let wrong_alias_proj = read_history_projection(
            &db,
            &wrong_alias_principal,
            &HistoryProjectionQuery {
                target_principal_id: "viewer-1".into(),
                server_scope: scope,
                section_key: None,
                account_scope: "acct-partial".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(wrong_alias_proj.observed_count, 0);
        assert!(wrong_alias_proj.entries.is_empty());
        assert_eq!(wrong_alias_proj.watermark_epoch, None);

        server.abort();
    }

    #[tokio::test]
    async fn projection_enforces_restricted_viewer_and_no_private_titles_in_aggregate() {
        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "cat-private".into(),
            kind: MediaKind::Movie,
            title: "Private Secret Film".into(),
            year: Some(2024),
            external_id: Some("tmdb:999999".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/private"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_plex_sections_batch(&[PlexSectionRow {
            section_key: "2".into(),
            title: "Private Library".into(),
            section_type: "movie".into(),
            uuid: Some("sec-private".into()),
            locations: vec!["/private".into()],
            item_count: 1,
            last_synced_at: now,
        }])
        .await
        .unwrap();
        db.upsert_plex_items_batch(&[PlexItemRow {
            rating_key: "rk-private".into(),
            section_key: "2".into(),
            item_type: "movie".into(),
            parent_rating_key: None,
            title: "Private Secret Film".into(),
            year: Some(2024),
            catalog_item_id: Some("cat-private".into()),
            catalog_node_id: None,
            match_confidence: Some("exact_guid".into()),
            file_path: None,
            guids: vec![],
            thumb_path: None,
            art_path: None,
            view_count: 1,
            last_viewed_at: Some(now),
            added_at: Some(now),
            updated_at: now,
        }])
        .await
        .unwrap();

        let (client_1, server_1) =
            spawn_scoped_history_fixture("srv-restricted", "rk-1", vec![(1, 1), (2, 1)]).await;
        let (client_2, server_2) =
            spawn_scoped_history_fixture("srv-restricted", "rk-private", vec![(3, 1)]).await;
        let bus = EventBus::default();

        sync_watch_history_scoped(&client_1, &db, &bus, false, Some("1"))
            .await
            .unwrap();
        sync_watch_history_scoped(&client_2, &db, &bus, false, Some("1"))
            .await
            .unwrap();

        let scope = server_scope_for_client(&client_1).await.unwrap();
        let restricted = HistoryPrincipal {
            principal_id: "restricted-viewer".into(),
            server_scope: scope.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "1".into(),
            allow_titles: false,
        };

        // Querying another principal fails closed.
        let err_other = read_history_projection(
            &db,
            &restricted,
            &HistoryProjectionQuery {
                target_principal_id: "other-viewer".into(),
                server_scope: scope.clone(),
                section_key: None,
                account_scope: "1".into(),
                include_titles: true,
            },
        )
        .await;
        assert!(matches!(err_other, Err(MonarrError::Policy(_))));

        // Querying an unauthorized library fails closed.
        let err_lib = read_history_projection(
            &db,
            &restricted,
            &HistoryProjectionQuery {
                target_principal_id: "restricted-viewer".into(),
                server_scope: scope.clone(),
                section_key: Some("2".into()),
                account_scope: "1".into(),
                include_titles: false,
            },
        )
        .await;
        assert!(matches!(err_lib, Err(MonarrError::Policy(_))));

        // Authorized query returns only library 1 and redacts titles.
        let proj = read_history_projection(
            &db,
            &restricted,
            &HistoryProjectionQuery {
                target_principal_id: "restricted-viewer".into(),
                server_scope: scope.clone(),
                section_key: None,
                account_scope: "1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj.completeness, HistoryCompleteness::Complete);
        assert_eq!(proj.observed_count, 2);
        assert!(proj
            .entries
            .iter()
            .all(|e| e.section_key == "1" && e.title.is_none()));

        // Aggregate never includes private titles or unauthorized libraries.
        let agg = read_history_aggregate(
            &db,
            &restricted,
            &HistoryProjectionQuery {
                target_principal_id: "restricted-viewer".into(),
                server_scope: scope.clone(),
                section_key: None,
                account_scope: "1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(agg.completeness, HistoryCompleteness::Complete);
        assert_eq!(agg.observed_count, 2);
        assert_eq!(agg.total_count, Some(2));
        assert_eq!(agg.by_library.get("1").copied(), Some(2));
        assert!(!agg.by_library.contains_key("2"));
        let serialized_agg = serde_json::to_string(&agg).unwrap();
        assert!(!serialized_agg.contains("Private Secret Film"));
        assert!(!serialized_agg.contains("Arrival"));

        // Wrong alias-like account distinct from provider ID "1" must not match.
        let wrong_alias_principal = HistoryPrincipal {
            principal_id: "restricted-viewer".into(),
            server_scope: scope.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "acct-main".into(),
            allow_titles: false,
        };
        let wrong_alias_query = HistoryProjectionQuery {
            target_principal_id: "restricted-viewer".into(),
            server_scope: scope,
            section_key: None,
            account_scope: "acct-main".into(),
            include_titles: true,
        };
        let wrong_alias_proj =
            read_history_projection(&db, &wrong_alias_principal, &wrong_alias_query)
                .await
                .unwrap();
        assert_eq!(wrong_alias_proj.observed_count, 0);
        assert!(wrong_alias_proj.entries.is_empty());
        assert_eq!(wrong_alias_proj.watermark_epoch, None);
        let wrong_alias_agg =
            read_history_aggregate(&db, &wrong_alias_principal, &wrong_alias_query)
                .await
                .unwrap();
        assert_eq!(wrong_alias_agg.observed_count, 0);
        assert!(wrong_alias_agg.by_library.is_empty());
        assert_eq!(wrong_alias_agg.watermark_epoch, None);

        server_1.abort();
        server_2.abort();
    }

    #[tokio::test]
    async fn default_sync_partitions_mixed_accounts_with_colliding_ids_and_excludes_absent_accounts(
    ) {
        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;
        let bus = EventBus::default();

        async fn spawn_mixed_fixture(
            machine_id: &str,
            rows: Vec<(&'static str, &'static str, i64)>,
        ) -> (PlexClient, tokio::task::JoinHandle<()>) {
            let rows = Arc::new(rows);
            let mid = machine_id.to_string();
            let app = Router::new()
                .route(
                    "/identity",
                    get(move || {
                        let mid = mid.clone();
                        async move {
                            Json(json!({
                                "MediaContainer": {
                                    "machineIdentifier": mid,
                                    "friendlyName": "Fixture",
                                    "version": "1.0"
                                }
                            }))
                        }
                    }),
                )
                .route(
                    "/status/sessions/history/all",
                    get(
                        move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                            let rows = rows.clone();
                            async move {
                                let start: usize = headers
                                    .get("X-Plex-Container-Start")
                                    .and_then(|v| v.to_str().ok())
                                    .and_then(|s| s.parse().ok())
                                    .unwrap_or(0);
                                let size: usize = headers
                                    .get("X-Plex-Container-Size")
                                    .and_then(|v| v.to_str().ok())
                                    .and_then(|s| s.parse().ok())
                                    .unwrap_or(200);
                                let since = q.get("viewedAt>").and_then(|s| s.parse::<i64>().ok());
                                let mut filtered: Vec<(&'static str, &'static str, i64)> = rows
                                    .iter()
                                    .map(|(rk, acct, offset)| (*rk, *acct, BASE_TS + *offset))
                                    .filter(|(_, _, ts)| since.is_none_or(|s| *ts > s))
                                    .collect();
                                filtered.sort_by_key(|(_, _, ts)| *ts);
                                let items: Vec<Value> = filtered
                                    .into_iter()
                                    .skip(start)
                                    .take(size)
                                    .map(|(rk, acct, ts)| {
                                        json!({
                                            "ratingKey": rk,
                                            "title": "Arrival",
                                            "type": "movie",
                                            "accountID": acct,
                                            "account": format!("User{}", acct.trim()),
                                            "viewedAt": ts
                                        })
                                    })
                                    .collect();
                                Json(json!({ "MediaContainer": { "Metadata": items } }))
                            }
                        },
                    ),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let client = PlexClient::new(
                &format!("http://{addr}"),
                SecretString::new("tok"),
                "cid".into(),
            )
            .unwrap();
            (client, server)
        }

        // Server A: mixed accounts "1", " 1 " (normalizes to "1"), "2" with colliding ratingKey and
        // timestamp, plus an absent accountID ("   ") that must be excluded from projections.
        let (client_a, server_a) = spawn_mixed_fixture(
            "srv-mix-a",
            vec![
                ("rk-1", "1", 5),
                ("rk-1", "2", 5),
                ("rk-1", " 1 ", 6),
                ("rk-1", "   ", 7),
            ],
        )
        .await;
        // Server B: colliding ratingKey, account "1", and timestamp BASE_TS + 5.
        let (client_b, server_b) = spawn_mixed_fixture("srv-mix-b", vec![("rk-1", "1", 5)]).await;

        let rep_a = sync_watch_history(&client_a, &db, &bus, false)
            .await
            .unwrap();
        assert!(rep_a.complete);
        assert_eq!(rep_a.ingested, 4);

        let rep_b = sync_watch_history(&client_b, &db, &bus, false)
            .await
            .unwrap();
        assert!(rep_b.complete);
        assert_eq!(rep_b.ingested, 1);

        let scope_a = server_scope_for_client(&client_a).await.unwrap();
        let scope_b = server_scope_for_client(&client_b).await.unwrap();

        let p_a1 = HistoryPrincipal {
            principal_id: "u-a1".into(),
            server_scope: scope_a.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "1".into(),
            allow_titles: true,
        };
        let proj_a1 = read_history_projection(
            &db,
            &p_a1,
            &HistoryProjectionQuery {
                target_principal_id: "u-a1".into(),
                server_scope: scope_a.clone(),
                section_key: None,
                account_scope: "1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_a1.completeness, HistoryCompleteness::Complete);
        assert_eq!(proj_a1.observed_count, 2);
        assert_eq!(proj_a1.total_count, Some(2));
        assert!(proj_a1.entries.iter().all(|e| e.account_id == "1"));

        let p_a2 = HistoryPrincipal {
            principal_id: "u-a2".into(),
            server_scope: scope_a.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "2".into(),
            allow_titles: true,
        };
        let proj_a2 = read_history_projection(
            &db,
            &p_a2,
            &HistoryProjectionQuery {
                target_principal_id: "u-a2".into(),
                server_scope: scope_a.clone(),
                section_key: None,
                account_scope: "2".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_a2.completeness, HistoryCompleteness::Complete);
        assert_eq!(proj_a2.observed_count, 1);
        assert_eq!(proj_a2.total_count, Some(1));
        assert_eq!(proj_a2.entries[0].account_id, "2");

        let p_b1 = HistoryPrincipal {
            principal_id: "u-b1".into(),
            server_scope: scope_b.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "1".into(),
            allow_titles: true,
        };
        let proj_b1 = read_history_projection(
            &db,
            &p_b1,
            &HistoryProjectionQuery {
                target_principal_id: "u-b1".into(),
                server_scope: scope_b.clone(),
                section_key: None,
                account_scope: "1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_b1.completeness, HistoryCompleteness::Complete);
        assert_eq!(proj_b1.observed_count, 1);
        assert_ne!(proj_a1.entries[0].dedup_key, proj_b1.entries[0].dedup_key);

        // Absent account IDs cannot be queried and have no unscoped fallback.
        let empty_acct_err = read_history_projection(
            &db,
            &HistoryPrincipal {
                principal_id: "u-empty".into(),
                server_scope: scope_a.clone(),
                allowed_libraries: vec!["1".into()],
                account_scope: "".into(),
                allow_titles: true,
            },
            &HistoryProjectionQuery {
                target_principal_id: "u-empty".into(),
                server_scope: scope_a.clone(),
                section_key: None,
                account_scope: "".into(),
                include_titles: true,
            },
        )
        .await;
        assert!(matches!(empty_acct_err, Err(MonarrError::Policy(_))));
        assert!(db
            .get_kv(&projection_kv_key(&scope_a, None))
            .await
            .unwrap()
            .is_none());

        // Cross-account and cross-server reads fail closed.
        let cross_acct = read_history_projection(
            &db,
            &p_a1,
            &HistoryProjectionQuery {
                target_principal_id: "u-a1".into(),
                server_scope: scope_a.clone(),
                section_key: None,
                account_scope: "2".into(),
                include_titles: false,
            },
        )
        .await;
        assert!(matches!(cross_acct, Err(MonarrError::Policy(_))));

        // Library fingerprint change (adding section 2) cannot revive invisible records into
        // principal p_a1 (authorized only for section 1).
        let now = Utc::now();
        db.upsert_plex_sections_batch(&[PlexSectionRow {
            section_key: "2".into(),
            title: "Restricted".into(),
            section_type: "movie".into(),
            uuid: Some("sec-2-fp".into()),
            locations: vec!["/restricted".into()],
            item_count: 1,
            last_synced_at: now,
        }])
        .await
        .unwrap();
        let rep_a_recheck = sync_watch_history(&client_a, &db, &bus, false)
            .await
            .unwrap();
        assert!(rep_a_recheck.complete);
        assert_eq!(rep_a_recheck.ingested, 0);
        let proj_a1_after = read_history_projection(
            &db,
            &p_a1,
            &HistoryProjectionQuery {
                target_principal_id: "u-a1".into(),
                server_scope: scope_a,
                section_key: None,
                account_scope: "1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_a1_after.observed_count, 2);
        assert_eq!(proj_a1_after.total_count, Some(2));

        server_a.abort();
        server_b.abort();
    }

    #[tokio::test]
    async fn default_sync_paged_partial_keeps_unknown_across_restart_for_earlier_page_accounts_until_final_replay(
    ) {
        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;

        // Page 0 (0..200): Account 2 appears ONLY on page 0 (offsets 10 and 20); rest are Account 1.
        // Page 1 (200..400): Only Account 1.
        // Page 2 (400..450): Only Account 1.
        let mut plays: Vec<(i64, i64)> = (0..450)
            .map(|i| if i == 10 || i == 20 { (i, 2) } else { (i, 1) })
            .collect();
        plays.sort_by_key(|(ts, _)| *ts);

        let plays = Arc::new(plays);
        let truncate_final = Arc::new(AtomicBool::new(true));
        let truncate_ref = truncate_final.clone();
        let app = Router::new()
            .route(
                "/identity",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "machineIdentifier": "srv-default-partial",
                            "friendlyName": "Fixture",
                            "version": "1.0"
                        }
                    }))
                }),
            )
            .route(
                "/status/sessions/history/all",
                get(
                    move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                        let plays = plays.clone();
                        let truncate_final = truncate_ref.clone();
                        async move {
                            let start: usize = headers
                                .get("X-Plex-Container-Start")
                                .and_then(|v| v.to_str().ok())
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(0);
                            let size: usize = headers
                                .get("X-Plex-Container-Size")
                                .and_then(|v| v.to_str().ok())
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(200);
                            let since = q.get("viewedAt>").and_then(|s| s.parse::<i64>().ok());
                            let mut rows: Vec<(i64, i64)> = plays
                                .iter()
                                .map(|(offset, acct)| (BASE_TS + offset, *acct))
                                .filter(|(ts, _)| since.is_none_or(|s| *ts > s))
                                .collect();
                            rows.sort_by_key(|(ts, _)| *ts);
                            let page_items: Vec<(i64, i64)> =
                                rows.into_iter().skip(start).take(size).collect();
                            // Fail when reading the final slice (past offset 399).
                            if truncate_final.load(Ordering::SeqCst)
                                && page_items
                                    .last()
                                    .is_some_and(|(ts, _)| *ts >= BASE_TS + 400)
                            {
                                return (StatusCode::OK, "{\"MediaContainer\":").into_response();
                            }
                            let items: Vec<Value> = page_items
                                .into_iter()
                                .map(|(ts, acct)| {
                                    json!({
                                        "ratingKey": "rk-1",
                                        "title": "Arrival",
                                        "type": "movie",
                                        "accountID": acct,
                                        "account": format!("User{acct}"),
                                        "viewedAt": ts
                                    })
                                })
                                .collect();
                            Json(json!({ "MediaContainer": { "Metadata": items } })).into_response()
                        }
                    },
                ),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = PlexClient::new(
            &format!("http://{addr}"),
            SecretString::new("tok"),
            "cid".into(),
        )
        .unwrap();
        let scope = server_scope_for_client(&client).await.unwrap();

        let p1 = HistoryPrincipal {
            principal_id: "v1".into(),
            server_scope: scope.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "1".into(),
            allow_titles: true,
        };
        let q1 = HistoryProjectionQuery {
            target_principal_id: "v1".into(),
            server_scope: scope.clone(),
            section_key: None,
            account_scope: "1".into(),
            include_titles: true,
        };
        let p2 = HistoryPrincipal {
            principal_id: "v2".into(),
            server_scope: scope.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "2".into(),
            allow_titles: true,
        };
        let q2 = HistoryProjectionQuery {
            target_principal_id: "v2".into(),
            server_scope: scope.clone(),
            section_key: None,
            account_scope: "2".into(),
            include_titles: true,
        };

        // 1. Interrupted partial-page run: both Account 1 and Account 2 (only on page 0) must be Unknown.
        let rep1 = sync_watch_history(&client, &db, &EventBus::default(), false)
            .await
            .unwrap();
        assert!(!rep1.complete);
        assert_eq!(rep1.ingested, 400);

        let proj1_partial = read_history_projection(&db, &p1, &q1).await.unwrap();
        assert_eq!(proj1_partial.completeness, HistoryCompleteness::Unknown);
        assert_eq!(proj1_partial.observed_count, 398);
        assert_eq!(proj1_partial.total_count, None);
        assert_eq!(proj1_partial.watermark_epoch, Some(BASE_TS + 399));

        let proj2_partial = read_history_projection(&db, &p2, &q2).await.unwrap();
        assert_eq!(proj2_partial.completeness, HistoryCompleteness::Unknown);
        assert_eq!(proj2_partial.observed_count, 2);
        assert_eq!(proj2_partial.total_count, None);
        assert_eq!(proj2_partial.watermark_epoch, Some(BASE_TS + 20));

        // 2. Restart / retry while final page still fails: Account 2 is absent from resumed pages,
        //    so it must remain Unknown (never prematurely marked Complete).
        //    Note: since start=0 on the resumed query fails immediately, simulate partial progress
        //    by adding one more page-0 item at BASE_TS + 399 or testing recovery after restart.
        //    Here we recover on Run 2 where resumed query only returns Account 1 (offsets 399..450).
        truncate_final.store(false, Ordering::SeqCst);
        let rep2 = sync_watch_history(&client, &db, &EventBus::default(), false)
            .await
            .unwrap();
        assert!(rep2.complete);
        assert_eq!(rep2.ingested, 50);
        assert_eq!(rep2.skipped_duplicates, 1);

        let proj1_complete = read_history_projection(&db, &p1, &q1).await.unwrap();
        assert_eq!(proj1_complete.completeness, HistoryCompleteness::Complete);
        assert_eq!(proj1_complete.observed_count, 448);
        assert_eq!(proj1_complete.total_count, Some(448));
        assert_eq!(proj1_complete.watermark_epoch, Some(BASE_TS + 449));

        let proj2_complete = read_history_projection(&db, &p2, &q2).await.unwrap();
        assert_eq!(proj2_complete.completeness, HistoryCompleteness::Complete);
        assert_eq!(proj2_complete.observed_count, 2);
        assert_eq!(proj2_complete.total_count, Some(2));
        assert_eq!(proj2_complete.watermark_epoch, Some(BASE_TS + 20));

        // 3. Fresh replay is a clean no-op and preserves completeness and counts.
        let rep3 = sync_watch_history(&client, &db, &EventBus::default(), false)
            .await
            .unwrap();
        assert!(rep3.complete);
        assert_eq!(rep3.ingested, 0);
        let proj2_replay = read_history_projection(&db, &p2, &q2).await.unwrap();
        assert_eq!(proj2_replay.completeness, HistoryCompleteness::Complete);
        assert_eq!(proj2_replay.observed_count, 2);
        assert_eq!(proj2_replay.total_count, Some(2));

        server.abort();
    }

    #[tokio::test]
    async fn per_library_watermark_isolates_forbidden_later_view_zero_allowed_and_cross_server_same_id(
    ) {
        let db = Database::open_in_memory().unwrap();
        seed_linked_movie(&db).await;
        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: "cat-private".into(),
            kind: MediaKind::Movie,
            title: "Private Secret Film".into(),
            year: Some(2024),
            external_id: Some("tmdb:999999".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/private"),
            status: "available".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.upsert_plex_sections_batch(&[
            PlexSectionRow {
                section_key: "2".into(),
                title: "Private Library".into(),
                section_type: "movie".into(),
                uuid: Some("sec-private".into()),
                locations: vec!["/private".into()],
                item_count: 1,
                last_synced_at: now,
            },
            PlexSectionRow {
                section_key: "3".into(),
                title: "Empty Library".into(),
                section_type: "movie".into(),
                uuid: Some("sec-empty".into()),
                locations: vec!["/empty".into()],
                item_count: 0,
                last_synced_at: now,
            },
        ])
        .await
        .unwrap();
        db.upsert_plex_items_batch(&[PlexItemRow {
            rating_key: "rk-private".into(),
            section_key: "2".into(),
            item_type: "movie".into(),
            parent_rating_key: None,
            title: "Private Secret Film".into(),
            year: Some(2024),
            catalog_item_id: Some("cat-private".into()),
            catalog_node_id: None,
            match_confidence: Some("exact_guid".into()),
            file_path: None,
            guids: vec![],
            thumb_path: None,
            art_path: None,
            view_count: 1,
            last_viewed_at: Some(now),
            added_at: Some(now),
            updated_at: now,
        }])
        .await
        .unwrap();

        let (client_a1, server_a1) =
            spawn_scoped_history_fixture("srv-p16a-a", "rk-1", vec![(1, 1), (2, 1)]).await;
        let (client_a2, server_a2) =
            spawn_scoped_history_fixture("srv-p16a-a", "rk-private", vec![(50, 1)]).await;
        let (client_b1, server_b1) =
            spawn_scoped_history_fixture("srv-p16a-b", "rk-1", vec![(90, 1)]).await;
        let bus = EventBus::default();

        sync_watch_history_scoped(&client_a1, &db, &bus, false, Some("1"))
            .await
            .unwrap();
        sync_watch_history_scoped(&client_a2, &db, &bus, false, Some("1"))
            .await
            .unwrap();
        sync_watch_history_scoped(&client_b1, &db, &bus, false, Some("1"))
            .await
            .unwrap();

        let scope_a = server_scope_for_client(&client_a1).await.unwrap();
        let scope_b = server_scope_for_client(&client_b1).await.unwrap();

        // 1. Restricted principal allowed only section "1" must not infer section "2"'s later view (+50).
        let restricted = HistoryPrincipal {
            principal_id: "viewer-restricted".into(),
            server_scope: scope_a.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "1".into(),
            allow_titles: false,
        };
        let proj_a_restricted = read_history_projection(
            &db,
            &restricted,
            &HistoryProjectionQuery {
                target_principal_id: "viewer-restricted".into(),
                server_scope: scope_a.clone(),
                section_key: None,
                account_scope: "1".into(),
                include_titles: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            proj_a_restricted.completeness,
            HistoryCompleteness::Complete
        );
        assert_eq!(proj_a_restricted.observed_count, 2);
        assert_eq!(proj_a_restricted.total_count, Some(2));
        assert_eq!(proj_a_restricted.watermark_epoch, Some(BASE_TS + 2));

        let agg_a_restricted = read_history_aggregate(
            &db,
            &restricted,
            &HistoryProjectionQuery {
                target_principal_id: "viewer-restricted".into(),
                server_scope: scope_a.clone(),
                section_key: Some("1".into()),
                account_scope: "1".into(),
                include_titles: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(agg_a_restricted.completeness, HistoryCompleteness::Complete);
        assert_eq!(agg_a_restricted.observed_count, 2);
        assert_eq!(agg_a_restricted.by_library.get("1").copied(), Some(2));
        assert_eq!(agg_a_restricted.watermark_epoch, Some(BASE_TS + 2));

        let err_forbidden_agg = read_history_aggregate(
            &db,
            &restricted,
            &HistoryProjectionQuery {
                target_principal_id: "viewer-restricted".into(),
                server_scope: scope_a.clone(),
                section_key: Some("2".into()),
                account_scope: "1".into(),
                include_titles: false,
            },
        )
        .await;
        assert!(matches!(err_forbidden_agg, Err(MonarrError::Policy(_))));

        // 2. Principal with zero allowed records must see watermark_epoch == None.
        let zero_allowed = HistoryPrincipal {
            principal_id: "viewer-empty".into(),
            server_scope: scope_a.clone(),
            allowed_libraries: vec!["3".into()],
            account_scope: "1".into(),
            allow_titles: false,
        };
        let proj_zero = read_history_projection(
            &db,
            &zero_allowed,
            &HistoryProjectionQuery {
                target_principal_id: "viewer-empty".into(),
                server_scope: scope_a.clone(),
                section_key: None,
                account_scope: "1".into(),
                include_titles: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_zero.completeness, HistoryCompleteness::Complete);
        assert_eq!(proj_zero.observed_count, 0);
        assert_eq!(proj_zero.total_count, Some(0));
        assert_eq!(proj_zero.watermark_epoch, None);
        assert!(proj_zero.entries.is_empty());

        let agg_zero = read_history_aggregate(
            &db,
            &zero_allowed,
            &HistoryProjectionQuery {
                target_principal_id: "viewer-empty".into(),
                server_scope: scope_a.clone(),
                section_key: None,
                account_scope: "1".into(),
                include_titles: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(agg_zero.completeness, HistoryCompleteness::Complete);
        assert_eq!(agg_zero.observed_count, 0);
        assert_eq!(agg_zero.total_count, Some(0));
        assert!(agg_zero.by_library.is_empty());
        assert_eq!(agg_zero.watermark_epoch, None);

        // 3. Mixed sections: single-library query narrows watermark_epoch to that section,
        //    while multi-library query aggregates across authorized sections.
        let mixed = HistoryPrincipal {
            principal_id: "viewer-mixed".into(),
            server_scope: scope_a.clone(),
            allowed_libraries: vec!["1".into(), "2".into()],
            account_scope: "1".into(),
            allow_titles: true,
        };
        let proj_mixed_all = read_history_projection(
            &db,
            &mixed,
            &HistoryProjectionQuery {
                target_principal_id: "viewer-mixed".into(),
                server_scope: scope_a.clone(),
                section_key: None,
                account_scope: "1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_mixed_all.observed_count, 3);
        assert_eq!(proj_mixed_all.watermark_epoch, Some(BASE_TS + 50));

        let proj_mixed_sec1 = read_history_projection(
            &db,
            &mixed,
            &HistoryProjectionQuery {
                target_principal_id: "viewer-mixed".into(),
                server_scope: scope_a.clone(),
                section_key: Some("1".into()),
                account_scope: "1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_mixed_sec1.observed_count, 2);
        assert_eq!(proj_mixed_sec1.watermark_epoch, Some(BASE_TS + 2));

        let agg_mixed_sec1 = read_history_aggregate(
            &db,
            &mixed,
            &HistoryProjectionQuery {
                target_principal_id: "viewer-mixed".into(),
                server_scope: scope_a.clone(),
                section_key: Some("1".into()),
                account_scope: "1".into(),
                include_titles: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(agg_mixed_sec1.observed_count, 2);
        assert_eq!(agg_mixed_sec1.by_library.get("1").copied(), Some(2));
        assert!(!agg_mixed_sec1.by_library.contains_key("2"));
        assert_eq!(agg_mixed_sec1.watermark_epoch, Some(BASE_TS + 2));

        // 4. Same external ratingKey ("rk-1") on Server B (+90) stays isolated from Server A (+2).
        let server_b_principal = HistoryPrincipal {
            principal_id: "viewer-b".into(),
            server_scope: scope_b.clone(),
            allowed_libraries: vec!["1".into()],
            account_scope: "1".into(),
            allow_titles: true,
        };
        let proj_b = read_history_projection(
            &db,
            &server_b_principal,
            &HistoryProjectionQuery {
                target_principal_id: "viewer-b".into(),
                server_scope: scope_b,
                section_key: None,
                account_scope: "1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_b.observed_count, 1);
        assert_eq!(proj_b.watermark_epoch, Some(BASE_TS + 90));
        assert_ne!(
            proj_a_restricted.entries[0].dedup_key,
            proj_b.entries[0].dedup_key
        );

        // Wrong alias-like account distinct from provider ID "1" must not match.
        let wrong_alias_principal = HistoryPrincipal {
            principal_id: "viewer-wrong".into(),
            server_scope: scope_a.clone(),
            allowed_libraries: vec!["1".into(), "2".into()],
            account_scope: "acct-p16a".into(),
            allow_titles: false,
        };
        let wrong_alias_query = HistoryProjectionQuery {
            target_principal_id: "viewer-wrong".into(),
            server_scope: scope_a.clone(),
            section_key: None,
            account_scope: "acct-p16a".into(),
            include_titles: false,
        };
        let wrong_alias_proj =
            read_history_projection(&db, &wrong_alias_principal, &wrong_alias_query)
                .await
                .unwrap();
        assert_eq!(wrong_alias_proj.observed_count, 0);
        assert_eq!(wrong_alias_proj.watermark_epoch, None);
        assert!(wrong_alias_proj.entries.is_empty());
        let wrong_alias_agg =
            read_history_aggregate(&db, &wrong_alias_principal, &wrong_alias_query)
                .await
                .unwrap();
        assert_eq!(wrong_alias_agg.observed_count, 0);
        assert_eq!(wrong_alias_agg.watermark_epoch, None);
        assert!(wrong_alias_agg.by_library.is_empty());

        // 5. Legacy persisted state without per_library_watermarks still derives per-library
        //    watermarks from authorized events and never leaks global state.watermark_epoch.
        let legacy_json = json!({
            "server_scope_fp": sha256_hex(scope_a.as_bytes()),
            "account_scope_fp": account_scope_fingerprint(Some("acct-legacy")),
            "completeness": "unknown",
            "watermark_epoch": BASE_TS + 50,
            "events": {
                "ev-1": {
                    "rating_key": "rk-1",
                    "section_key": "1",
                    "catalog_item_id": "cat-1",
                    "title": "Arrival",
                    "account_id": "acct-legacy",
                    "viewed_at_epoch": BASE_TS + 2
                },
                "ev-2": {
                    "rating_key": "rk-private",
                    "section_key": "2",
                    "catalog_item_id": "cat-private",
                    "title": "Private Secret Film",
                    "account_id": "acct-legacy",
                    "viewed_at_epoch": BASE_TS + 50
                }
            }
        });
        let legacy_state: ScopedHistoryProjectionState =
            serde_json::from_value(legacy_json).unwrap();
        assert_eq!(
            authorized_watermark_epoch(
                &legacy_state,
                "acct-legacy",
                &BTreeSet::from(["1".to_string()])
            ),
            Some(BASE_TS + 2)
        );
        assert_eq!(
            authorized_watermark_epoch(
                &legacy_state,
                "acct-legacy",
                &BTreeSet::from(["3".to_string()])
            ),
            None
        );
        assert_eq!(
            authorized_watermark_epoch(
                &legacy_state,
                "acct-other",
                &BTreeSet::from(["1".to_string(), "2".to_string()])
            ),
            None
        );

        server_a1.abort();
        server_a2.abort();
        server_b1.abort();
    }

    fn make_ingest_event(
        dedup_key: &str,
        section_key: &str,
        account_id: &str,
        viewed_at_epoch: i64,
    ) -> ProjectionIngestEvent {
        ProjectionIngestEvent {
            dedup_key: dedup_key.to_string(),
            rating_key: "rk-1".to_string(),
            section_key: section_key.to_string(),
            catalog_item_id: "cat-1".to_string(),
            title: "Arrival".to_string(),
            account_id: account_id.to_string(),
            viewed_at_epoch,
        }
    }

    #[tokio::test]
    async fn scoped_sync_filters_foreign_accounts_and_bulk_sync_isolates_per_account_library_watermarks(
    ) {
        let db = Database::open_in_memory().unwrap();
        let server_scope = "machine:srv-iso";

        // Scoped sync for acct-1 must ignore foreign events before accounting watermarks or events.
        record_sync_projection(
            &db,
            server_scope,
            Some("acct-1"),
            true,
            Some(BASE_TS + 99),
            &[
                make_ingest_event("ev-1", "1", "acct-1", BASE_TS + 10),
                make_ingest_event("ev-foreign", "1", "acct-2", BASE_TS + 99),
            ],
        )
        .await
        .unwrap();

        let p1 = HistoryPrincipal {
            principal_id: "u-1".into(),
            server_scope: server_scope.into(),
            allowed_libraries: vec!["1".into()],
            account_scope: "acct-1".into(),
            allow_titles: true,
        };
        let q1 = HistoryProjectionQuery {
            target_principal_id: "u-1".into(),
            server_scope: server_scope.into(),
            section_key: None,
            account_scope: "acct-1".into(),
            include_titles: true,
        };
        let proj1 = read_history_projection(&db, &p1, &q1).await.unwrap();
        assert_eq!(proj1.observed_count, 1);
        assert_eq!(proj1.watermark_epoch, Some(BASE_TS + 10));
        assert!(db
            .get_kv(&projection_kv_key(server_scope, Some("acct-2")))
            .await
            .unwrap()
            .is_none());

        // Bulk sync across acct-a and acct-b on the same section must not derive acct-a's
        // per-library watermark from acct-b's later event.
        record_sync_projection(
            &db,
            server_scope,
            None,
            true,
            Some(BASE_TS + 80),
            &[
                make_ingest_event("ev-a1", "1", "acct-a", BASE_TS + 5),
                make_ingest_event("ev-b1", "1", "acct-b", BASE_TS + 80),
            ],
        )
        .await
        .unwrap();

        // Follow-up bulk sync with only acct-b must leave acct-a's watermark untouched.
        record_sync_projection(
            &db,
            server_scope,
            None,
            true,
            Some(BASE_TS + 120),
            &[make_ingest_event("ev-b2", "1", "acct-b", BASE_TS + 120)],
        )
        .await
        .unwrap();

        let pa = HistoryPrincipal {
            principal_id: "u-a".into(),
            server_scope: server_scope.into(),
            allowed_libraries: vec!["1".into()],
            account_scope: "acct-a".into(),
            allow_titles: true,
        };
        let qa = HistoryProjectionQuery {
            target_principal_id: "u-a".into(),
            server_scope: server_scope.into(),
            section_key: None,
            account_scope: "acct-a".into(),
            include_titles: true,
        };
        let proj_a = read_history_projection(&db, &pa, &qa).await.unwrap();
        assert_eq!(proj_a.observed_count, 1);
        assert_eq!(proj_a.watermark_epoch, Some(BASE_TS + 5));

        let pb = HistoryPrincipal {
            principal_id: "u-b".into(),
            server_scope: server_scope.into(),
            allowed_libraries: vec!["1".into()],
            account_scope: "acct-b".into(),
            allow_titles: true,
        };
        let qb = HistoryProjectionQuery {
            target_principal_id: "u-b".into(),
            server_scope: server_scope.into(),
            section_key: None,
            account_scope: "acct-b".into(),
            include_titles: true,
        };
        let proj_b = read_history_projection(&db, &pb, &qb).await.unwrap();
        assert_eq!(proj_b.observed_count, 2);
        assert_eq!(proj_b.watermark_epoch, Some(BASE_TS + 120));
    }

    #[tokio::test]
    async fn concurrent_projection_ingests_preserve_distinct_events_deduplicate_and_isolate_accounts(
    ) {
        let db = Database::open_in_memory().unwrap();
        let server_scope = "machine:srv-concurrent";

        let batch_1 = vec![
            make_ingest_event("dup-a", "1", "acct-1", BASE_TS + 10),
            make_ingest_event("uniq-a1", "1", "acct-1", BASE_TS + 11),
            make_ingest_event("uniq-b1", "1", "acct-2", BASE_TS + 30),
        ];
        let batch_2 = vec![
            make_ingest_event("dup-a", "1", "acct-1", BASE_TS + 10),
            make_ingest_event("uniq-a2", "1", "acct-1", BASE_TS + 12),
        ];
        let batch_3 = vec![
            make_ingest_event("uniq-b2", "1", "acct-2", BASE_TS + 35),
            make_ingest_event("uniq-b1", "1", "acct-2", BASE_TS + 30),
        ];
        let batch_4 = vec![
            make_ingest_event("uniq-a3", "1", "acct-1", BASE_TS + 13),
            make_ingest_event("uniq-b3", "1", "acct-2", BASE_TS + 40),
        ];

        let (r1, r2, r3, r4) = tokio::join!(
            record_sync_projection(&db, server_scope, None, true, Some(BASE_TS + 30), &batch_1),
            record_sync_projection(
                &db,
                server_scope,
                Some("acct-1"),
                true,
                Some(BASE_TS + 12),
                &batch_2,
            ),
            record_sync_projection(
                &db,
                server_scope,
                Some("acct-2"),
                true,
                Some(BASE_TS + 35),
                &batch_3,
            ),
            record_sync_projection(&db, server_scope, None, true, Some(BASE_TS + 40), &batch_4),
        );
        r1.unwrap();
        r2.unwrap();
        r3.unwrap();
        r4.unwrap();

        let p1 = HistoryPrincipal {
            principal_id: "u-1".into(),
            server_scope: server_scope.into(),
            allowed_libraries: vec!["1".into()],
            account_scope: "acct-1".into(),
            allow_titles: true,
        };
        let proj_1 = read_history_projection(
            &db,
            &p1,
            &HistoryProjectionQuery {
                target_principal_id: "u-1".into(),
                server_scope: server_scope.into(),
                section_key: Some("1".into()),
                account_scope: "acct-1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_1.observed_count, 4);
        assert_eq!(proj_1.total_count, Some(4));
        assert_eq!(proj_1.watermark_epoch, Some(BASE_TS + 13));
        assert!(proj_1.entries.iter().all(|e| e.account_id == "acct-1"));

        let p2 = HistoryPrincipal {
            principal_id: "u-2".into(),
            server_scope: server_scope.into(),
            allowed_libraries: vec!["1".into()],
            account_scope: "acct-2".into(),
            allow_titles: true,
        };
        let proj_2 = read_history_projection(
            &db,
            &p2,
            &HistoryProjectionQuery {
                target_principal_id: "u-2".into(),
                server_scope: server_scope.into(),
                section_key: Some("1".into()),
                account_scope: "acct-2".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_2.observed_count, 3);
        assert_eq!(proj_2.total_count, Some(3));
        assert_eq!(proj_2.watermark_epoch, Some(BASE_TS + 40));
        assert!(proj_2.entries.iter().all(|e| e.account_id == "acct-2"));
    }

    #[tokio::test]
    async fn invalid_projection_state_fails_closed_and_rolls_back_atomically() {
        let db = Database::open_in_memory().unwrap();
        let server_scope = "machine:srv-rollback";

        // Seed acct-1 and acct-2 in the server account index.
        record_sync_projection(
            &db,
            server_scope,
            None,
            true,
            Some(BASE_TS + 20),
            &[
                make_ingest_event("ev-1", "1", "acct-1", BASE_TS + 10),
                make_ingest_event("ev-2", "1", "acct-2", BASE_TS + 20),
            ],
        )
        .await
        .unwrap();

        // Corrupt acct-2's projection state in kv_settings.
        let acct2_key = projection_kv_key(server_scope, Some("acct-2"));
        let acct2_key_write = acct2_key.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "UPDATE kv_settings SET value_json = ?1 WHERE key = ?2",
                params!["{not-valid-json", acct2_key_write],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        // Bulk sync touching acct-3 (new), acct-1 (updated), and acct-2 (corrupt) must fail closed
        // and roll back both the account index addition and acct-1's mutation.
        let err = record_sync_projection(
            &db,
            server_scope,
            None,
            true,
            Some(BASE_TS + 99),
            &[
                make_ingest_event("ev-1-new", "1", "acct-1", BASE_TS + 50),
                make_ingest_event("ev-3", "1", "acct-3", BASE_TS + 99),
            ],
        )
        .await
        .unwrap_err();
        assert!(matches!(err, MonarrError::Parse(_)));

        let p1 = HistoryPrincipal {
            principal_id: "u-1".into(),
            server_scope: server_scope.into(),
            allowed_libraries: vec!["1".into()],
            account_scope: "acct-1".into(),
            allow_titles: true,
        };
        let proj_1 = read_history_projection(
            &db,
            &p1,
            &HistoryProjectionQuery {
                target_principal_id: "u-1".into(),
                server_scope: server_scope.into(),
                section_key: None,
                account_scope: "acct-1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_1.observed_count, 1);
        assert_eq!(proj_1.watermark_epoch, Some(BASE_TS + 10));

        assert!(db
            .get_kv(&projection_kv_key(server_scope, Some("acct-3")))
            .await
            .unwrap()
            .is_none());

        let accounts_val = db
            .get_kv(&projection_accounts_kv_key(server_scope))
            .await
            .unwrap()
            .unwrap();
        let tracked: ServerProjectionAccounts = serde_json::from_value(accounts_val).unwrap();
        assert_eq!(
            tracked.accounts,
            BTreeSet::from(["acct-1".to_string(), "acct-2".to_string()])
        );

        // Reading corrupt acct-2 fails closed instead of returning empty projection.
        let p2 = HistoryPrincipal {
            principal_id: "u-2".into(),
            server_scope: server_scope.into(),
            allowed_libraries: vec!["1".into()],
            account_scope: "acct-2".into(),
            allow_titles: true,
        };
        let read_err = read_history_projection(
            &db,
            &p2,
            &HistoryProjectionQuery {
                target_principal_id: "u-2".into(),
                server_scope: server_scope.into(),
                section_key: None,
                account_scope: "acct-2".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            read_err,
            MonarrError::Database(_) | MonarrError::Parse(_)
        ));

        // Mismatched scope fingerprint also fails closed on both write and read.
        db.set_kv(
            &acct2_key,
            &json!({
                "server_scope_fp": "wrong-server-fp",
                "account_scope_fp": account_scope_fingerprint(Some("acct-2")),
                "completeness": "complete",
                "watermark_epoch": null,
                "per_library_watermarks": {},
                "events": {}
            }),
        )
        .await
        .unwrap();
        let write_fp_err = record_sync_projection(
            &db,
            server_scope,
            Some("acct-2"),
            true,
            Some(BASE_TS + 25),
            &[make_ingest_event("ev-2-new", "1", "acct-2", BASE_TS + 25)],
        )
        .await
        .unwrap_err();
        assert!(matches!(write_fp_err, MonarrError::Policy(_)));
        let read_fp_err = read_history_projection(
            &db,
            &p2,
            &HistoryProjectionQuery {
                target_principal_id: "u-2".into(),
                server_scope: server_scope.into(),
                section_key: None,
                account_scope: "acct-2".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(read_fp_err, MonarrError::Policy(_)));
    }

    #[tokio::test]
    async fn scoped_query_and_aggregate_never_expose_foreign_watermark_from_mixed_persisted_state()
    {
        let db = Database::open_in_memory().unwrap();
        let server_scope = "machine:srv-mixed-legacy";
        let server_scope_fp = sha256_hex(server_scope.as_bytes());

        // Older mixed persisted state under account "1" containing foreign account "2" events
        // and a tainted per_library_watermarks entry for section "1".
        db.set_kv(
            &projection_kv_key(server_scope, Some("1")),
            &json!({
                "server_scope_fp": server_scope_fp,
                "account_scope_fp": account_scope_fingerprint(Some("1")),
                "completeness": "complete",
                "watermark_epoch": BASE_TS + 99,
                "per_library_watermarks": {
                    "1": BASE_TS + 99
                },
                "events": {
                    "ev-own": {
                        "rating_key": "rk-1",
                        "section_key": "1",
                        "catalog_item_id": "cat-1",
                        "title": "Arrival",
                        "account_id": "1",
                        "viewed_at_epoch": BASE_TS + 10
                    },
                    "ev-foreign": {
                        "rating_key": "rk-1",
                        "section_key": "1",
                        "catalog_item_id": "cat-1",
                        "title": "Arrival",
                        "account_id": "2",
                        "viewed_at_epoch": BASE_TS + 99
                    }
                }
            }),
        )
        .await
        .unwrap();

        let p1 = HistoryPrincipal {
            principal_id: "u-1".into(),
            server_scope: server_scope.into(),
            allowed_libraries: vec!["1".into()],
            account_scope: "1".into(),
            allow_titles: true,
        };
        let q1 = HistoryProjectionQuery {
            target_principal_id: "u-1".into(),
            server_scope: server_scope.into(),
            section_key: None,
            account_scope: "1".into(),
            include_titles: true,
        };
        let proj1 = read_history_projection(&db, &p1, &q1).await.unwrap();
        assert_eq!(proj1.observed_count, 1);
        assert_eq!(proj1.total_count, Some(1));
        assert_eq!(proj1.watermark_epoch, Some(BASE_TS + 10));
        assert!(proj1.entries.iter().all(|e| e.account_id == "1"));

        let agg1 = read_history_aggregate(&db, &p1, &q1).await.unwrap();
        assert_eq!(agg1.observed_count, 1);
        assert_eq!(agg1.total_count, Some(1));
        assert_eq!(agg1.watermark_epoch, Some(BASE_TS + 10));

        // Mixed persisted state with only foreign events must expose watermark_epoch == None.
        db.set_kv(
            &projection_kv_key(server_scope, Some("3")),
            &json!({
                "server_scope_fp": server_scope_fp,
                "account_scope_fp": account_scope_fingerprint(Some("3")),
                "completeness": "complete",
                "watermark_epoch": BASE_TS + 99,
                "per_library_watermarks": {
                    "1": BASE_TS + 99
                },
                "events": {
                    "ev-foreign-only": {
                        "rating_key": "rk-1",
                        "section_key": "1",
                        "catalog_item_id": "cat-1",
                        "title": "Arrival",
                        "account_id": "2",
                        "viewed_at_epoch": BASE_TS + 99
                    }
                }
            }),
        )
        .await
        .unwrap();

        let p3 = HistoryPrincipal {
            principal_id: "u-3".into(),
            server_scope: server_scope.into(),
            allowed_libraries: vec!["1".into()],
            account_scope: "3".into(),
            allow_titles: false,
        };
        let q3 = HistoryProjectionQuery {
            target_principal_id: "u-3".into(),
            server_scope: server_scope.into(),
            section_key: None,
            account_scope: "3".into(),
            include_titles: false,
        };
        let proj3 = read_history_projection(&db, &p3, &q3).await.unwrap();
        assert_eq!(proj3.observed_count, 0);
        assert_eq!(proj3.watermark_epoch, None);
        assert!(proj3.entries.is_empty());

        let agg3 = read_history_aggregate(&db, &p3, &q3).await.unwrap();
        assert_eq!(agg3.observed_count, 0);
        assert_eq!(agg3.watermark_epoch, None);
        assert!(agg3.by_library.is_empty());
    }

    #[tokio::test]
    async fn record_sync_projection_tx_participates_in_caller_tx_and_deduplicates_repeated_rows() {
        let db = Database::open_in_memory().unwrap();
        let server_scope = "machine:srv-tx";

        // 1. Uncommitted caller transaction must not persist projection or account index.
        db.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let empty_err = record_sync_projection_tx(&tx, "   ", None, true, None, &[]);
            assert!(matches!(empty_err, Err(MonarrError::Policy(_))));

            record_sync_projection_tx(
                &tx,
                server_scope,
                None,
                true,
                Some(BASE_TS + 20),
                &[
                    make_ingest_event("dup-1", "1", "acct-1", BASE_TS + 10),
                    make_ingest_event("dup-1", "1", "acct-1", BASE_TS + 10),
                    make_ingest_event("ev-2", "1", "acct-2", BASE_TS + 20),
                ],
            )?;
            tx.rollback()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        assert!(db
            .get_kv(&projection_accounts_kv_key(server_scope))
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_kv(&projection_kv_key(server_scope, Some("acct-1")))
            .await
            .unwrap()
            .is_none());

        // 2. Committed caller transaction persists deduplicated events and account index,
        //    and scoped tx call filters foreign accounts and deduplicates repeated rows.
        db.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            record_sync_projection_tx(
                &tx,
                server_scope,
                None,
                true,
                Some(BASE_TS + 20),
                &[
                    make_ingest_event("dup-1", "1", "acct-1", BASE_TS + 10),
                    make_ingest_event("dup-1", "1", "acct-1", BASE_TS + 10),
                    make_ingest_event("ev-2", "1", "acct-2", BASE_TS + 20),
                ],
            )?;
            record_sync_projection_tx(
                &tx,
                server_scope,
                Some("acct-1"),
                true,
                Some(BASE_TS + 30),
                &[
                    make_ingest_event("dup-1", "1", "acct-1", BASE_TS + 10),
                    make_ingest_event("ev-1b", "1", "acct-1", BASE_TS + 15),
                    make_ingest_event("ev-foreign", "1", "acct-2", BASE_TS + 30),
                ],
            )?;
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();

        let p1 = HistoryPrincipal {
            principal_id: "u-1".into(),
            server_scope: server_scope.into(),
            allowed_libraries: vec!["1".into()],
            account_scope: "acct-1".into(),
            allow_titles: true,
        };
        let proj_1 = read_history_projection(
            &db,
            &p1,
            &HistoryProjectionQuery {
                target_principal_id: "u-1".into(),
                server_scope: server_scope.into(),
                section_key: None,
                account_scope: "acct-1".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_1.observed_count, 2);
        assert_eq!(proj_1.watermark_epoch, Some(BASE_TS + 15));
        assert!(proj_1.entries.iter().all(|e| e.account_id == "acct-1"));

        let p2 = HistoryPrincipal {
            principal_id: "u-2".into(),
            server_scope: server_scope.into(),
            allowed_libraries: vec!["1".into()],
            account_scope: "acct-2".into(),
            allow_titles: true,
        };
        let proj_2 = read_history_projection(
            &db,
            &p2,
            &HistoryProjectionQuery {
                target_principal_id: "u-2".into(),
                server_scope: server_scope.into(),
                section_key: None,
                account_scope: "acct-2".into(),
                include_titles: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(proj_2.observed_count, 1);
        assert_eq!(proj_2.watermark_epoch, Some(BASE_TS + 20));
    }

    #[tokio::test]
    async fn scoped_sync_registers_account_and_caps_projected_events() {
        let db = Database::open_in_memory().unwrap();
        let scope = "machine:cap-srv";
        record_sync_projection(
            &db,
            scope,
            Some("acct-scoped"),
            true,
            Some(BASE_TS + 1),
            &[ProjectionIngestEvent {
                dedup_key: "k-init".into(),
                rating_key: "1".into(),
                section_key: "1".into(),
                catalog_item_id: "cat-1".into(),
                title: "Init".into(),
                account_id: "acct-scoped".into(),
                viewed_at_epoch: BASE_TS + 1,
            }],
        )
        .await
        .unwrap();

        let accounts_raw = db
            .get_kv(&projection_accounts_kv_key(scope))
            .await
            .unwrap()
            .expect("scoped sync must register account in ServerProjectionAccounts");
        let tracked: ServerProjectionAccounts = serde_json::from_value(accounts_raw).unwrap();
        assert!(tracked.accounts.contains("acct-scoped"));

        // Over-cap ingest bounds stored events and drops completeness to Unknown.
        let batch: Vec<ProjectionIngestEvent> = (0..(MAX_PROJECTED_EVENTS_PER_ACCOUNT + 5))
            .map(|i| ProjectionIngestEvent {
                dedup_key: format!("cap-{i}"),
                rating_key: "1".into(),
                section_key: "1".into(),
                catalog_item_id: "cat-1".into(),
                title: "T".into(),
                account_id: "acct-cap".into(),
                viewed_at_epoch: BASE_TS + i as i64,
            })
            .collect();
        record_sync_projection(
            &db,
            scope,
            Some("acct-cap"),
            true,
            Some(BASE_TS + MAX_PROJECTED_EVENTS_PER_ACCOUNT as i64),
            &batch,
        )
        .await
        .unwrap();
        let p = HistoryPrincipal {
            principal_id: "u".into(),
            server_scope: scope.into(),
            allowed_libraries: vec!["1".into()],
            account_scope: "acct-cap".into(),
            allow_titles: false,
        };
        let agg = read_history_aggregate(
            &db,
            &p,
            &HistoryProjectionQuery {
                target_principal_id: "u".into(),
                server_scope: scope.into(),
                section_key: None,
                account_scope: "acct-cap".into(),
                include_titles: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(agg.observed_count, MAX_PROJECTED_EVENTS_PER_ACCOUNT);
        assert_eq!(agg.completeness, HistoryCompleteness::Unknown);
        assert_eq!(agg.total_count, None);
    }
}
