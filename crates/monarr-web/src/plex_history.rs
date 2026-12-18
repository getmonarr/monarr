//! Private admin-only Plex history aggregate and export routes.

use crate::auth::{extract_bearer_token, require_admin_with_cfg, AuthPrincipal};
use crate::middleware::{json_err, monarr_err_response, EffectiveWebConfig};
use crate::WebAppState;
use axum::extract::{Extension, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_core::config::WebConfig;
use monarr_core::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;

const API_TOKEN_PRINCIPAL_ID: &str = "api-token";
const MAX_QUERY_PARAM_LEN: usize = 128;
#[cfg_attr(not(test), allow(dead_code))]
pub const DEFAULT_STOP_DEDUP_BUCKET_SECS: i64 = 60;

/// Canonical idempotency scope for watch-stop ingestion.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StopEventScope {
    Session(String),
    TimeBucket(i64),
}

/// Canonical deduplication key across simultaneous webhook and polling stop events:
/// `(user_id, media_key, session_key_or_time_bucket)`.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StopEventKey {
    pub user_id: String,
    pub media_key: String,
    pub scope: StopEventScope,
}

/// Inbound watch-stop observation normalized for idempotent P16-A ingestion.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopEventRecord {
    pub user_id: String,
    pub media_key: String,
    pub session_key: Option<String>,
    pub stopped_at_epoch: i64,
    pub watched_secs: u64,
    #[serde(default)]
    pub restricted: bool,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopIngestOutcome {
    Inserted,
    Deduplicated,
    RejectedRestricted,
    RejectedInvalid,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct CommittedStopEntry {
    stopped_at_epoch: i64,
    watched_secs: u64,
}

/// Idempotent watch-stop ledger preventing double-counting of play counts or watched duration
/// when simultaneous webhook callbacks and polling syncs report the same stop event.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone)]
pub struct SimultaneousStopLedger {
    bucket_secs: i64,
    entries: HashMap<StopEventKey, CommittedStopEntry>,
}

impl Default for SimultaneousStopLedger {
    fn default() -> Self {
        Self::new(DEFAULT_STOP_DEDUP_BUCKET_SECS)
    }
}

#[cfg_attr(not(test), allow(dead_code))]
impl SimultaneousStopLedger {
    pub fn new(bucket_secs: i64) -> Self {
        Self {
            bucket_secs: bucket_secs.max(1),
            entries: HashMap::new(),
        }
    }

    pub fn canonical_key(&self, event: &StopEventRecord) -> Option<StopEventKey> {
        let user_id = event.user_id.trim();
        let media_key = event.media_key.trim();
        if user_id.is_empty() || media_key.is_empty() || event.stopped_at_epoch < 0 {
            return None;
        }
        let scope = match event
            .session_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(session) => StopEventScope::Session(session.to_string()),
            None => StopEventScope::TimeBucket(event.stopped_at_epoch.div_euclid(self.bucket_secs)),
        };
        Some(StopEventKey {
            user_id: user_id.to_string(),
            media_key: media_key.to_string(),
            scope,
        })
    }

    /// Ingest a single stop event idempotently. Duplicate stops for the same canonical key
    /// never increment play count and take `max(existing, incoming)` watched duration instead
    /// of summing duplicate deltas.
    pub fn ingest_stop(&mut self, event: &StopEventRecord) -> StopIngestOutcome {
        if event.restricted {
            return StopIngestOutcome::RejectedRestricted;
        }
        let Some(key) = self.canonical_key(event) else {
            return StopIngestOutcome::RejectedInvalid;
        };
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.watched_secs = existing.watched_secs.max(event.watched_secs);
            existing.stopped_at_epoch = existing.stopped_at_epoch.max(event.stopped_at_epoch);
            StopIngestOutcome::Deduplicated
        } else {
            self.entries.insert(
                key,
                CommittedStopEntry {
                    stopped_at_epoch: event.stopped_at_epoch,
                    watched_secs: event.watched_secs,
                },
            );
            StopIngestOutcome::Inserted
        }
    }

    pub fn play_count(&self) -> u64 {
        self.entries.len() as u64
    }

    pub fn total_watched_secs(&self) -> u64 {
        self.entries
            .values()
            .fold(0u64, |acc, e| acc.saturating_add(e.watched_secs))
    }

    pub fn play_count_for_user(&self, user_id: &str) -> u64 {
        let uid = user_id.trim();
        self.entries.keys().filter(|k| k.user_id == uid).count() as u64
    }

    pub fn watched_secs_for_user(&self, user_id: &str) -> u64 {
        let uid = user_id.trim();
        self.entries
            .iter()
            .filter(|(k, _)| k.user_id == uid)
            .fold(0u64, |acc, (_, v)| acc.saturating_add(v.watched_secs))
    }

    pub fn high_water_epoch(&self) -> Option<i64> {
        self.entries.values().map(|e| e.stopped_at_epoch).max()
    }
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistorySyncCompleteness {
    Complete,
    Unknown,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone)]
pub struct HistoryPageBatch {
    pub raw_fetched_count: u64,
    pub events: Vec<StopEventRecord>,
    pub is_final_page: bool,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageSyncOutcome {
    pub committed_new: u64,
    pub deduplicated: u64,
    pub rejected_restricted: u64,
    pub cursor_offset: u64,
    pub high_water_epoch: Option<i64>,
    pub completeness: HistorySyncCompleteness,
}

/// Atomic page-checkpointed history sync cursor. Failed or truncated upstream pages never
/// discard already committed rows or advance the pagination cursor/watermark past the fault,
/// allowing idempotent retry from the exact failing offset.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone)]
pub struct HistorySyncCursor {
    ledger: SimultaneousStopLedger,
    next_offset: u64,
    high_water_epoch: Option<i64>,
    completeness: HistorySyncCompleteness,
    had_incomplete_page: bool,
    last_error: Option<String>,
}

impl Default for HistorySyncCursor {
    fn default() -> Self {
        Self::new(DEFAULT_STOP_DEDUP_BUCKET_SECS)
    }
}

#[cfg_attr(not(test), allow(dead_code))]
impl HistorySyncCursor {
    pub fn new(bucket_secs: i64) -> Self {
        Self {
            ledger: SimultaneousStopLedger::new(bucket_secs),
            next_offset: 0,
            high_water_epoch: None,
            completeness: HistorySyncCompleteness::Unknown,
            had_incomplete_page: false,
            last_error: None,
        }
    }

    pub fn next_offset(&self) -> u64 {
        self.next_offset
    }

    pub fn high_water_epoch(&self) -> Option<i64> {
        self.high_water_epoch
    }

    pub fn completeness(&self) -> HistorySyncCompleteness {
        self.completeness
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn ledger(&self) -> &SimultaneousStopLedger {
        &self.ledger
    }

    /// Apply one fetched page at `page_offset`.
    /// - Mismatched `page_offset != next_offset` fails closed without modifying state.
    /// - `Err(reason)` preserves all previously committed rows, keeps `next_offset` pinned at the
    ///   failing page, leaves `high_water_epoch` untouched, and marks completeness `Unknown`.
    /// - `Ok(batch)` commits rows atomically through `SimultaneousStopLedger`, updates
    ///   `high_water_epoch` monotonically from committed rows, and advances `next_offset`.
    pub fn apply_page(
        &mut self,
        page_offset: u64,
        page: std::result::Result<HistoryPageBatch, String>,
    ) -> std::result::Result<PageSyncOutcome, String> {
        if page_offset != self.next_offset {
            return Err(format!(
                "out-of-order history page offset {page_offset} (expected {})",
                self.next_offset
            ));
        }

        let batch = match page {
            Ok(b) => b,
            Err(err) => {
                self.completeness = HistorySyncCompleteness::Unknown;
                self.had_incomplete_page = true;
                self.last_error = Some(err.clone());
                return Err(err);
            }
        };

        let mut committed_new = 0u64;
        let mut deduplicated = 0u64;
        let mut rejected_restricted = 0u64;
        for ev in &batch.events {
            match self.ledger.ingest_stop(ev) {
                StopIngestOutcome::Inserted => committed_new += 1,
                StopIngestOutcome::Deduplicated => deduplicated += 1,
                StopIngestOutcome::RejectedRestricted => rejected_restricted += 1,
                StopIngestOutcome::RejectedInvalid => {}
            }
        }

        self.next_offset = self.next_offset.saturating_add(batch.raw_fetched_count);
        if let Some(hw) = self.ledger.high_water_epoch() {
            self.high_water_epoch = Some(self.high_water_epoch.map_or(hw, |prev| prev.max(hw)));
        }
        self.last_error = None;
        if batch.is_final_page {
            // Completing the resumable retry from the pinned failing offset closes the gap.
            self.had_incomplete_page = false;
            self.completeness = HistorySyncCompleteness::Complete;
        } else {
            self.completeness = HistorySyncCompleteness::Unknown;
        }

        Ok(PageSyncOutcome {
            committed_new,
            deduplicated,
            rejected_restricted,
            cursor_offset: self.next_offset,
            high_water_epoch: self.high_water_epoch,
            completeness: self.completeness,
        })
    }

    /// Render a grounded `SanitizedHistoryAggregate`-compatible JSON projection.
    pub fn to_aggregate_json(&self, section_key: &str) -> Value {
        let observed = self.ledger.play_count();
        let (completeness, total_count) = match self.completeness {
            HistorySyncCompleteness::Complete if !self.had_incomplete_page => {
                ("complete", Some(observed))
            }
            _ => ("unknown", None),
        };
        let mut by_library = Map::new();
        if observed > 0 {
            by_library.insert(section_key.to_string(), Value::from(observed));
        }
        SanitizedHistoryAggregate {
            completeness,
            observed_count: observed,
            total_count,
            by_library,
            watermark_epoch: self.high_water_epoch,
        }
        .into_json()
    }
}

pub(crate) fn with_no_store(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub(crate) fn authorize_admin_principal(
    cfg: &WebConfig,
    headers: &HeaderMap,
    principal: Option<&AuthPrincipal>,
) -> std::result::Result<String, Response> {
    require_admin_with_cfg(cfg, headers, principal).map_err(with_no_store)?;
    let Some(p) = principal else {
        return Err(with_no_store(json_err(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        )));
    };
    if !p.role.eq_ignore_ascii_case("admin") {
        return Err(with_no_store(json_err(
            StatusCode::FORBIDDEN,
            "forbidden: admin role required",
        )));
    }
    match p.kind.as_str() {
        "session" => {
            let Some(uid) = p
                .user_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err(with_no_store(json_err(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                )));
            };
            Ok(uid.to_string())
        }
        "admin_token" => {
            let configured = cfg.auth_token.as_ref().filter(|t| !t.is_empty());
            let presented = extract_bearer_token(headers).filter(|t| !t.is_empty());
            match (configured, presented) {
                (Some(expected), Some(tok)) if SecretString::new(tok.as_str()) == *expected => {
                    Ok(API_TOKEN_PRINCIPAL_ID.to_string())
                }
                _ => Err(with_no_store(json_err(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                ))),
            }
        }
        _ => Err(with_no_store(json_err(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        ))),
    }
}

fn is_valid_query_param_value(val: &str) -> bool {
    !val.is_empty()
        && val.len() <= MAX_QUERY_PARAM_LEN
        && !val.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn parse_strict_aggregate_query(
    raw_query: Option<&str>,
) -> std::result::Result<(String, String), Response> {
    let Some(q) = raw_query.filter(|s| !s.is_empty()) else {
        return Err(with_no_store(json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameters: account_id and section_key",
        )));
    };

    let mut account_id: Option<String> = None;
    let mut section_key: Option<String> = None;

    for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
        match k.as_ref() {
            "account_id" => {
                if account_id.is_some() || !is_valid_query_param_value(&v) {
                    return Err(with_no_store(json_err(
                        StatusCode::BAD_REQUEST,
                        "invalid query parameter 'account_id'",
                    )));
                }
                account_id = Some(v.into_owned());
            }
            "section_key" => {
                if section_key.is_some() || !is_valid_query_param_value(&v) {
                    return Err(with_no_store(json_err(
                        StatusCode::BAD_REQUEST,
                        "invalid query parameter 'section_key'",
                    )));
                }
                section_key = Some(v.into_owned());
            }
            _ => {
                return Err(with_no_store(json_err(
                    StatusCode::BAD_REQUEST,
                    "unknown query parameter",
                )));
            }
        }
    }

    match (account_id, section_key) {
        (Some(a), Some(s)) => Ok((a, s)),
        _ => Err(with_no_store(json_err(
            StatusCode::BAD_REQUEST,
            "missing required query parameters: account_id and section_key",
        ))),
    }
}

fn invalid_aggregate_payload() -> Response {
    with_no_store(json_err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "invalid aggregate payload",
    ))
}

struct SanitizedHistoryAggregate {
    completeness: &'static str,
    observed_count: u64,
    total_count: Option<u64>,
    by_library: Map<String, Value>,
    watermark_epoch: Option<i64>,
}

impl SanitizedHistoryAggregate {
    fn into_json(self) -> Value {
        let mut out = Map::new();
        out.insert(
            "completeness".to_string(),
            Value::String(self.completeness.to_string()),
        );
        out.insert(
            "observed_count".to_string(),
            Value::from(self.observed_count),
        );
        out.insert(
            "total_count".to_string(),
            self.total_count.map_or(Value::Null, Value::from),
        );
        out.insert("by_library".to_string(), Value::Object(self.by_library));
        out.insert(
            "watermark_epoch".to_string(),
            self.watermark_epoch.map_or(Value::Null, Value::from),
        );
        Value::Object(out)
    }

    fn to_csv(&self) -> String {
        let total = self.total_count.map_or_else(String::new, |n| n.to_string());
        let watermark = self
            .watermark_epoch
            .map_or_else(String::new, |e| e.to_string());
        format!(
            "observed_count,completeness,total_count,watermark_epoch\n{},{},{},{}\n",
            self.observed_count, self.completeness, total, watermark
        )
    }
}

fn sanitize_aggregate_response(
    val: Value,
    expected_section_key: &str,
) -> std::result::Result<SanitizedHistoryAggregate, Response> {
    let Value::Object(map) = val else {
        return Err(invalid_aggregate_payload());
    };

    let completeness = match map.get("completeness").and_then(Value::as_str) {
        Some("unknown") => "unknown",
        Some("complete") => "complete",
        _ => return Err(invalid_aggregate_payload()),
    };

    let Some(observed_count) = map.get("observed_count").and_then(Value::as_u64) else {
        return Err(invalid_aggregate_payload());
    };

    let total_count = match (completeness, map.get("total_count")) {
        ("unknown", Some(Value::Null)) => None,
        ("complete", Some(v)) => {
            let Some(total) = v.as_u64() else {
                return Err(invalid_aggregate_payload());
            };
            if total != observed_count {
                return Err(invalid_aggregate_payload());
            }
            Some(total)
        }
        _ => return Err(invalid_aggregate_payload()),
    };

    let Some(by_library_obj) = map.get("by_library").and_then(Value::as_object) else {
        return Err(invalid_aggregate_payload());
    };
    let mut safe_by_library = Map::new();
    for (k, v) in by_library_obj {
        if k != expected_section_key {
            return Err(invalid_aggregate_payload());
        }
        let Some(count) = v.as_u64() else {
            return Err(invalid_aggregate_payload());
        };
        if count != observed_count {
            return Err(invalid_aggregate_payload());
        }
        safe_by_library.insert(k.clone(), Value::from(count));
    }
    if safe_by_library.is_empty() && observed_count != 0 {
        return Err(invalid_aggregate_payload());
    }

    let watermark_epoch = match map.get("watermark_epoch") {
        Some(Value::Null) => None,
        Some(v) => {
            let Some(epoch) = v.as_i64() else {
                return Err(invalid_aggregate_payload());
            };
            Some(epoch)
        }
        None => return Err(invalid_aggregate_payload()),
    };

    Ok(SanitizedHistoryAggregate {
        completeness,
        observed_count,
        total_count,
        by_library: safe_by_library,
        watermark_epoch,
    })
}

async fn fetch_sanitized_aggregate(
    st: &WebAppState,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: &HeaderMap,
    raw_query: Option<&str>,
) -> std::result::Result<SanitizedHistoryAggregate, Response> {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let principal = principal_ext.and_then(|Extension(p)| p);

    let principal_id = authorize_admin_principal(eff_cfg, headers, principal.as_ref())?;
    let (account_id, section_key) = parse_strict_aggregate_query(raw_query)?;

    match st
        .control
        .plex_history_aggregate(&principal_id, &account_id, &section_key)
        .await
    {
        Ok(val) => sanitize_aggregate_response(val, &section_key),
        Err(e) => Err(with_no_store(monarr_err_response(&e))),
    }
}

/// `GET /api/v1/plex/history/aggregate`
///
/// Strictly admin-only private aggregate endpoint returning grounded
/// `HistoryAggregateProjection` fields (`completeness`, `observed_count`,
/// `total_count`, `by_library`, `watermark_epoch`) without leaking titles,
/// account identifiers, fingerprints, or raw activity items.
pub(crate) async fn api_plex_history_aggregate(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    match fetch_sanitized_aggregate(
        &st,
        eff_cfg_ext,
        principal_ext,
        &headers,
        raw_query.as_deref(),
    )
    .await
    {
        Ok(agg) => with_no_store(Json(agg.into_json()).into_response()),
        Err(resp) => resp,
    }
}

fn invalid_combined_payload() -> Response {
    with_no_store(json_err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "invalid combined history payload",
    ))
}

struct SanitizedCombinedHistory {
    plex_observed: u64,
    local_stops: u64,
    observed_count: u64,
    completeness: &'static str,
    total_count: Option<u64>,
    watermark_epoch: Option<i64>,
}

impl SanitizedCombinedHistory {
    fn into_json(self) -> Value {
        let mut out = Map::new();
        out.insert("plex_observed".to_string(), Value::from(self.plex_observed));
        out.insert("local_stops".to_string(), Value::from(self.local_stops));
        out.insert(
            "observed_count".to_string(),
            Value::from(self.observed_count),
        );
        out.insert(
            "completeness".to_string(),
            Value::String(self.completeness.to_string()),
        );
        out.insert(
            "total_count".to_string(),
            self.total_count.map_or(Value::Null, Value::from),
        );
        out.insert(
            "watermark_epoch".to_string(),
            self.watermark_epoch.map_or(Value::Null, Value::from),
        );
        Value::Object(out)
    }

    fn to_csv(&self) -> String {
        let total = self.total_count.map_or_else(String::new, |n| n.to_string());
        let watermark = self
            .watermark_epoch
            .map_or_else(String::new, |e| e.to_string());
        format!(
            "plex_observed,local_stops,observed_count,completeness,total_count,watermark_epoch\n{},{},{},{},{},{}\n",
            self.plex_observed,
            self.local_stops,
            self.observed_count,
            self.completeness,
            total,
            watermark
        )
    }
}

fn sanitize_combined_response(
    val: Value,
) -> std::result::Result<SanitizedCombinedHistory, Response> {
    let Value::Object(map) = val else {
        return Err(invalid_combined_payload());
    };

    let Some(plex_observed) = map.get("plex_observed").and_then(Value::as_u64) else {
        return Err(invalid_combined_payload());
    };
    let Some(local_stops) = map.get("local_stops").and_then(Value::as_u64) else {
        return Err(invalid_combined_payload());
    };
    let Some(observed_count) = map.get("observed_count").and_then(Value::as_u64) else {
        return Err(invalid_combined_payload());
    };
    if plex_observed.checked_add(local_stops) != Some(observed_count) {
        return Err(invalid_combined_payload());
    }

    let completeness = match map.get("completeness").and_then(Value::as_str) {
        Some("unknown") => "unknown",
        Some("complete") => "complete",
        _ => return Err(invalid_combined_payload()),
    };

    let total_count = match (completeness, map.get("total_count")) {
        ("unknown", Some(Value::Null)) => None,
        ("complete", Some(v)) => {
            let Some(total) = v.as_u64() else {
                return Err(invalid_combined_payload());
            };
            if total != observed_count {
                return Err(invalid_combined_payload());
            }
            Some(total)
        }
        _ => return Err(invalid_combined_payload()),
    };

    let watermark_epoch = match map.get("watermark_epoch") {
        Some(Value::Null) => None,
        Some(v) => {
            let Some(epoch) = v.as_i64() else {
                return Err(invalid_combined_payload());
            };
            Some(epoch)
        }
        None => return Err(invalid_combined_payload()),
    };

    Ok(SanitizedCombinedHistory {
        plex_observed,
        local_stops,
        observed_count,
        completeness,
        total_count,
        watermark_epoch,
    })
}

async fn fetch_sanitized_combined(
    st: &WebAppState,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: &HeaderMap,
    raw_query: Option<&str>,
) -> std::result::Result<SanitizedCombinedHistory, Response> {
    let eff_cfg = eff_cfg_ext
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let principal = principal_ext.and_then(|Extension(p)| p);

    let principal_id = authorize_admin_principal(eff_cfg, headers, principal.as_ref())?;
    let (account_id, section_key) = parse_strict_aggregate_query(raw_query)?;

    match st
        .control
        .plex_combined_history(&principal_id, &account_id, &section_key)
        .await
    {
        Ok(val) => sanitize_combined_response(val),
        Err(e) => Err(with_no_store(monarr_err_response(&e))),
    }
}

/// `GET /api/v1/plex/history/combined`
///
/// Strictly admin-only opt-in scoped combined history endpoint returning
/// grounded two-source counts (`plex_observed`, `local_stops`, `observed_count`,
/// `completeness`, `total_count`, `watermark_epoch`) with `Cache-Control: no-store`
/// and all unapproved fields stripped.
pub(crate) async fn api_plex_history_combined(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    match fetch_sanitized_combined(
        &st,
        eff_cfg_ext,
        principal_ext,
        &headers,
        raw_query.as_deref(),
    )
    .await
    {
        Ok(combined) => with_no_store(Json(combined.into_json()).into_response()),
        Err(resp) => resp,
    }
}

fn csv_export_response(csv: String, content_disposition: &'static str) -> Response {
    let mut resp = (StatusCode::OK, csv).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static(content_disposition),
    );
    with_no_store(resp)
}

/// `GET /api/v1/plex/history/combined/export`
///
/// Strictly admin-only private CSV export of the sanitized combined playback
/// history projection (`plex_observed`, `local_stops`, `observed_count`,
/// `completeness`, `total_count`, `watermark_epoch`) with
/// `Cache-Control: no-store` and no additional origin identifiers.
pub(crate) async fn api_plex_history_combined_export(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    match fetch_sanitized_combined(
        &st,
        eff_cfg_ext,
        principal_ext,
        &headers,
        raw_query.as_deref(),
    )
    .await
    {
        Ok(combined) => csv_export_response(
            combined.to_csv(),
            "attachment; filename=\"plex-history-combined.csv\"",
        ),
        Err(resp) => resp,
    }
}

/// `GET /api/v1/plex/history/export`
///
/// Strictly admin-only private CSV export of the same sanitized single-library
/// aggregate projection (`observed_count`, `completeness`, `total_count`,
/// `watermark_epoch`) with `Cache-Control: no-store` and no dynamic strings.
pub(crate) async fn api_plex_history_export(
    State(st): State<WebAppState>,
    eff_cfg_ext: Option<Extension<EffectiveWebConfig>>,
    principal_ext: Option<Extension<Option<AuthPrincipal>>>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    match fetch_sanitized_aggregate(
        &st,
        eff_cfg_ext,
        principal_ext,
        &headers,
        raw_query.as_deref(),
    )
    .await
    {
        Ok(agg) => csv_export_response(
            agg.to_csv(),
            "attachment; filename=\"plex-history-aggregate.csv\"",
        ),
        Err(resp) => resp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_router;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use monarr_core::config::WebConfig;
    use monarr_core::{
        EventBus, ModuleDescriptor, ModuleId, MonarrConfig, MonarrError, Result, SecretString,
    };
    use monarr_kernel::ControlPlane;
    use serde_json::json;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[derive(Clone)]
    enum MockCombinedError {
        Internal(String),
        Database(String),
        Config(String),
    }

    impl MockCombinedError {
        fn into_monarr_error(self) -> MonarrError {
            match self {
                Self::Internal(msg) => MonarrError::Internal(msg),
                Self::Database(msg) => MonarrError::Database(msg),
                Self::Config(msg) => MonarrError::Config(msg),
            }
        }
    }

    struct MockPlexHistoryControl {
        users_total: u64,
        session_user: Option<(String, String, bool)>,
        session_revoked: Mutex<bool>,
        calls: Mutex<Vec<(String, String, String)>>,
        override_aggregate: Mutex<Option<Value>>,
        combined_calls: Mutex<Vec<(String, String, String)>>,
        override_combined: Mutex<Option<Value>>,
        override_combined_error: Mutex<Option<MockCombinedError>>,
    }

    impl MockPlexHistoryControl {
        fn new(users_total: u64, session_user: Option<(&str, &str, bool)>) -> Self {
            Self {
                users_total,
                session_user: session_user
                    .map(|(id, role, is_admin)| (id.to_string(), role.to_string(), is_admin)),
                session_revoked: Mutex::new(false),
                calls: Mutex::new(Vec::new()),
                override_aggregate: Mutex::new(None),
                combined_calls: Mutex::new(Vec::new()),
                override_combined: Mutex::new(None),
                override_combined_error: Mutex::new(None),
            }
        }

        fn revoke_session(&self) {
            *self.session_revoked.lock().unwrap() = true;
        }

        fn set_aggregate_override(&self, val: Option<Value>) {
            *self.override_aggregate.lock().unwrap() = val;
        }

        fn set_combined_override(&self, val: Option<Value>) {
            *self.override_combined.lock().unwrap() = val;
        }

        fn set_combined_error(&self, err: Option<&str>) {
            *self.override_combined_error.lock().unwrap() =
                err.map(|msg| MockCombinedError::Internal(msg.to_string()));
        }

        fn set_combined_mock_error(&self, err: Option<MockCombinedError>) {
            *self.override_combined_error.lock().unwrap() = err;
        }
    }

    #[async_trait]
    impl ControlPlane for MockPlexHistoryControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            Vec::new()
        }
        async fn toggle_module(&self, id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::ModuleNotCompiled(id))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, _patch: Value) -> Result<Value> {
            Ok(json!({}))
        }
        async fn seerr_auth_check(&self) -> Result<Value> {
            Ok(json!({
                "users_total": self.users_total,
                "setup_required": self.users_total == 0,
            }))
        }
        async fn seerr_validate_session(&self, token: &str) -> Result<Value> {
            if token == "valid-session-token" && !*self.session_revoked.lock().unwrap() {
                if let Some((ref id, ref role, is_admin)) = self.session_user {
                    return Ok(json!({
                        "valid": true,
                        "user": {
                            "id": id,
                            "username": "tester",
                            "role": role,
                            "is_admin": is_admin,
                        }
                    }));
                }
            }
            Ok(json!({ "valid": false }))
        }
        async fn plex_history_aggregate(
            &self,
            principal_id: &str,
            account_id: &str,
            section_key: &str,
        ) -> Result<Value> {
            self.calls.lock().unwrap().push((
                principal_id.to_string(),
                account_id.to_string(),
                section_key.to_string(),
            ));
            if let Some(custom) = self.override_aggregate.lock().unwrap().clone() {
                return Ok(custom);
            }
            Ok(json!({
                "server_scope_fp": "fp-server-secret",
                "account_scope_fp": "fp-account-secret",
                "completeness": "complete",
                "observed_count": 18,
                "total_count": 18,
                "by_library": {
                    section_key: 18
                },
                "watermark_epoch": 1734000000_i64,
                "principal_id": principal_id,
                "title": "Secret Movie Title",
                "titles": ["Secret Show"],
                "account_id": account_id,
                "username": "leaked-user",
                "raw_activity": [{ "title": "Another Secret", "rating_key": "123" }],
                "items": [{ "title": "Should Not Leak" }]
            }))
        }
        async fn plex_combined_history(
            &self,
            principal_id: &str,
            account_id: &str,
            section_key: &str,
        ) -> Result<Value> {
            self.combined_calls.lock().unwrap().push((
                principal_id.to_string(),
                account_id.to_string(),
                section_key.to_string(),
            ));
            if let Some(err) = self.override_combined_error.lock().unwrap().clone() {
                return Err(err.into_monarr_error());
            }
            if let Some(custom) = self.override_combined.lock().unwrap().clone() {
                return Ok(custom);
            }
            Ok(json!({
                "plex_observed": 12,
                "local_stops": 6,
                "observed_count": 18,
                "completeness": "complete",
                "total_count": 18,
                "watermark_epoch": 1734000000_i64,
                "principal_id": principal_id,
                "account_id": account_id,
                "local_profile": "alice-local",
                "machine_id": "machine-secret",
                "section_uuid": "uuid-secret",
                "server_scope": "machine:machine-secret",
                "title": "Secret Movie Title",
                "titles": ["Secret Show"],
                "username": "leaked-user",
                "device": "Apple TV",
                "ip": "10.0.0.5",
                "path": "/media/movies/secret.mkv",
                "watched_at": 1734000000_i64,
                "raw_activity": [{ "title": "Another Secret", "rating_key": "123" }],
                "items": [{ "title": "Should Not Leak" }],
                "by_library": { section_key: 18 }
            }))
        }
    }

    fn test_state(auth_token: Option<&str>, control: Arc<MockPlexHistoryControl>) -> WebAppState {
        let cfg = WebConfig {
            auth_token: auth_token.map(|t| SecretString::new(t.to_string())),
            auth_bypass_local_lan: false,
            ..Default::default()
        };
        let _ = MonarrConfig::default();
        WebAppState {
            cfg,
            control,
            mcp: None,
            events: EventBus::new(16),
        }
    }

    #[tokio::test]
    async fn plex_history_aggregate_denies_unauthorized_and_unconfigured_admin() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(1, None));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/aggregate?account_id=acct1&section_key=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(ctrl.calls.lock().unwrap().is_empty());

        // No auth_token and no users configured: must still deny (no unsafe bypass).
        let unconfigured_ctrl = Arc::new(MockPlexHistoryControl::new(0, None));
        let unconfigured_app = build_router(test_state(None, unconfigured_ctrl.clone()), None);
        let resp = unconfigured_app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/aggregate?account_id=acct1&section_key=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(unconfigured_ctrl.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn plex_history_aggregate_rejects_empty_and_mismatched_admin_tokens() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(1, None));

        // Configured empty auth_token must reject even if a bearer token is presented.
        let empty_cfg_app = build_router(test_state(Some(""), ctrl.clone()), None);
        for auth_header in ["Bearer ", "Bearer any-token"] {
            let resp = empty_cfg_app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/plex/history/aggregate?account_id=acct1&section_key=1")
                        .header(header::AUTHORIZATION, auth_header)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        // Unconfigured auth_token must reject even if a bearer token is presented.
        let unconfigured_app = build_router(test_state(None, ctrl.clone()), None);
        let resp = unconfigured_app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/aggregate?account_id=acct1&section_key=1")
                    .header(header::AUTHORIZATION, "Bearer any-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Configured non-empty auth_token must reject empty or mismatched bearer tokens.
        let configured_app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);
        for auth_header in ["Bearer ", "Bearer wrong-token"] {
            let resp = configured_app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/plex/history/aggregate?account_id=acct1&section_key=1")
                        .header(header::AUTHORIZATION, auth_header)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        assert!(ctrl.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn plex_history_aggregate_denies_non_admin_session() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("user-42", "requester", false)),
        ));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/aggregate?account_id=acct1&section_key=1")
                    .header(header::COOKIE, "monarr_session=valid-session-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(ctrl.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn plex_history_aggregate_denies_supplied_principal_injection() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(1, None));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/aggregate?account_id=acct1&section_key=1")
                    .header("x-monarr-internal-session-ok", "spoofed")
                    .header("x-monarr-internal-lan-bypass", "spoofed")
                    .header("x-principal-id", "admin-1")
                    .header("x-admin", "true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(ctrl.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn plex_history_aggregate_rejects_invalid_and_unknown_query_params() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-1", "admin", true)),
        ));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

        for uri in [
            "/api/v1/plex/history/aggregate",
            "/api/v1/plex/history/aggregate?account_id=acct1",
            "/api/v1/plex/history/aggregate?account_id=acct1&section_key=1&extra=bad",
            "/api/v1/plex/history/aggregate?account_id=acct%201&section_key=1",
            "/api/v1/plex/history/aggregate?account_id=acct1&section_key=%0a",
            "/api/v1/plex/history/aggregate?account_id=acct1&section_key=",
            "/api/v1/plex/history/aggregate?account_id=acct1&account_id=acct2&section_key=1",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer secret-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "uri={uri}");
        }
        assert!(ctrl.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn plex_history_aggregate_authorized_single_section_no_leaked_titles() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-77", "admin", true)),
        ));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/aggregate?account_id=acct-99&section_key=sec-2")
                    .header(header::COOKIE, "monarr_session=valid-session-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let body_bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body_bytes).unwrap();
        let parsed: Value = serde_json::from_slice(&body_bytes).unwrap();

        assert_eq!(parsed["completeness"], "complete");
        assert_eq!(parsed["observed_count"], 18);
        assert_eq!(parsed["total_count"], 18);
        assert_eq!(parsed["by_library"], json!({ "sec-2": 18 }));
        assert_eq!(parsed["watermark_epoch"], 1734000000_i64);
        assert_eq!(parsed.as_object().unwrap().len(), 5);

        assert!(parsed.get("server_scope_fp").is_none());
        assert!(parsed.get("account_scope_fp").is_none());
        assert!(parsed.get("principal_id").is_none());
        assert!(parsed.get("title").is_none());
        assert!(parsed.get("titles").is_none());
        assert!(parsed.get("account_id").is_none());
        assert!(parsed.get("username").is_none());
        assert!(parsed.get("raw_activity").is_none());
        assert!(parsed.get("items").is_none());
        assert!(!body_str.contains("fp-server-secret"));
        assert!(!body_str.contains("fp-account-secret"));
        assert!(!body_str.contains("Secret Movie Title"));
        assert!(!body_str.contains("Another Secret"));
        assert!(!body_str.contains("Should Not Leak"));
        assert!(!body_str.contains("acct-99"));
        assert!(!body_str.contains("leaked-user"));

        // Also verify fixed principal_id when authenticated via existing API token.
        let token_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/aggregate?account_id=acct-99&section_key=sec-2")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(token_resp.status(), StatusCode::OK);

        let recorded = ctrl.calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                (
                    "admin-77".to_string(),
                    "acct-99".to_string(),
                    "sec-2".to_string()
                ),
                (
                    API_TOKEN_PRINCIPAL_ID.to_string(),
                    "acct-99".to_string(),
                    "sec-2".to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn plex_history_aggregate_denies_local_lan_bypass() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(1, None));
        let mut st = test_state(Some("secret-token"), ctrl.clone());
        st.cfg.auth_bypass_local_lan = true;
        let app = build_router(st, None);

        let mut req = Request::builder()
            .uri("/api/v1/plex/history/aggregate?account_id=acct1&section_key=1")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert!(ctrl.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn plex_history_aggregate_allows_unknown_completeness_with_null_total_count() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-77", "admin", true)),
        ));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

        // Case 1: Empty unknown state (no events observed yet)
        ctrl.set_aggregate_override(Some(json!({
            "server_scope_fp": "fp-server-secret",
            "account_scope_fp": "fp-account-secret",
            "completeness": "unknown",
            "observed_count": 0,
            "total_count": null,
            "by_library": {},
            "watermark_epoch": null,
            "title": "Secret Title"
        })));
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/aggregate?account_id=acct-99&section_key=sec-2")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body_bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(
            parsed,
            json!({
                "completeness": "unknown",
                "observed_count": 0,
                "total_count": null,
                "by_library": {},
                "watermark_epoch": null
            })
        );

        // Case 2: Unknown state with observed events
        ctrl.set_aggregate_override(Some(json!({
            "server_scope_fp": "fp-server-secret",
            "account_scope_fp": "fp-account-secret",
            "completeness": "unknown",
            "observed_count": 4,
            "total_count": null,
            "by_library": { "sec-2": 4 },
            "watermark_epoch": 1734000123_i64,
            "account_id": "acct-99"
        })));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/aggregate?account_id=acct-99&section_key=sec-2")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body_bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(
            parsed,
            json!({
                "completeness": "unknown",
                "observed_count": 4,
                "total_count": null,
                "by_library": { "sec-2": 4 },
                "watermark_epoch": 1734000123_i64
            })
        );
    }

    #[tokio::test]
    async fn plex_history_aggregate_rejects_untrusted_partial_forged_section_and_inconsistent_counts(
    ) {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-77", "admin", true)),
        ));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

        let invalid_payloads = [
            // Untrusted / partial completeness status
            json!({
                "completeness": "partial",
                "observed_count": 4,
                "total_count": null,
                "by_library": { "sec-2": 4 },
                "watermark_epoch": null
            }),
            json!({
                "completeness": "ok",
                "observed_count": 4,
                "total_count": 4,
                "by_library": { "sec-2": 4 },
                "watermark_epoch": null
            }),
            // Forged / other section key in by_library
            json!({
                "completeness": "complete",
                "observed_count": 4,
                "total_count": 4,
                "by_library": { "sec-other": 4 },
                "watermark_epoch": null
            }),
            json!({
                "completeness": "complete",
                "observed_count": 4,
                "total_count": 4,
                "by_library": { "sec-2": 4, "sec-other": 1 },
                "watermark_epoch": null
            }),
            // Inconsistent counts: complete with null or mismatched total_count
            json!({
                "completeness": "complete",
                "observed_count": 4,
                "total_count": null,
                "by_library": { "sec-2": 4 },
                "watermark_epoch": null
            }),
            json!({
                "completeness": "complete",
                "observed_count": 4,
                "total_count": 5,
                "by_library": { "sec-2": 4 },
                "watermark_epoch": null
            }),
            // Inconsistent counts: unknown with non-null total_count
            json!({
                "completeness": "unknown",
                "observed_count": 4,
                "total_count": 4,
                "by_library": { "sec-2": 4 },
                "watermark_epoch": null
            }),
            // Inconsistent by_library vs observed_count
            json!({
                "completeness": "complete",
                "observed_count": 4,
                "total_count": 4,
                "by_library": { "sec-2": 3 },
                "watermark_epoch": null
            }),
            json!({
                "completeness": "complete",
                "observed_count": 4,
                "total_count": 4,
                "by_library": {},
                "watermark_epoch": null
            }),
            // Malformed negative / float counts
            json!({
                "completeness": "complete",
                "observed_count": -1,
                "total_count": -1,
                "by_library": { "sec-2": -1 },
                "watermark_epoch": null
            }),
            json!({
                "completeness": "complete",
                "observed_count": 4.5,
                "total_count": 4.5,
                "by_library": { "sec-2": 4.5 },
                "watermark_epoch": null
            }),
        ];

        for (idx, payload) in invalid_payloads.into_iter().enumerate() {
            ctrl.set_aggregate_override(Some(payload));
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/plex/history/aggregate?account_id=acct-99&section_key=sec-2")
                        .header(header::AUTHORIZATION, "Bearer secret-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "payload idx={idx}"
            );
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "payload idx={idx}"
            );
        }
    }

    #[tokio::test]
    async fn plex_history_export_denies_unauthorized_non_admin_and_local_lan_bypass() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("user-42", "requester", false)),
        ));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

        let unauth_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/export?account_id=acct1&section_key=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            unauth_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let non_admin_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/export?account_id=acct1&section_key=1")
                    .header(header::COOKIE, "monarr_session=valid-session-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(non_admin_resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            non_admin_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let mut lan_st = test_state(Some("secret-token"), ctrl.clone());
        lan_st.cfg.auth_bypass_local_lan = true;
        let lan_app = build_router(lan_st, None);
        let mut lan_req = Request::builder()
            .uri("/api/v1/plex/history/export?account_id=acct1&section_key=1")
            .body(Body::empty())
            .unwrap();
        lan_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
        let lan_resp = lan_app.oneshot(lan_req).await.unwrap();
        assert_eq!(lan_resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            lan_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        assert!(ctrl.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn plex_history_export_rejects_duplicate_unknown_and_invalid_query_params() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-1", "admin", true)),
        ));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

        for uri in [
            "/api/v1/plex/history/export",
            "/api/v1/plex/history/export?account_id=acct1",
            "/api/v1/plex/history/export?account_id=acct1&section_key=1&extra=bad",
            "/api/v1/plex/history/export?account_id=acct%201&section_key=1",
            "/api/v1/plex/history/export?account_id=acct1&section_key=%0a",
            "/api/v1/plex/history/export?account_id=acct1&section_key=",
            "/api/v1/plex/history/export?account_id=acct1&account_id=acct2&section_key=1",
            "/api/v1/plex/history/export?account_id=acct1&section_key=1&section_key=2",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer secret-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "uri={uri}");
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "uri={uri}"
            );
        }
        assert!(ctrl.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn plex_history_export_rejects_invalid_and_forged_section_payloads() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-77", "admin", true)),
        ));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

        for payload in [
            json!({
                "completeness": "complete",
                "observed_count": 4,
                "total_count": 4,
                "by_library": { "sec-other": 4 },
                "watermark_epoch": null
            }),
            json!({
                "completeness": "complete",
                "observed_count": 4,
                "total_count": 4,
                "by_library": { "sec-2": 4, "sec-other": 1 },
                "watermark_epoch": null
            }),
            json!({
                "completeness": "partial",
                "observed_count": 4,
                "total_count": null,
                "by_library": { "sec-2": 4 },
                "watermark_epoch": null
            }),
        ] {
            ctrl.set_aggregate_override(Some(payload));
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/plex/history/export?account_id=acct-99&section_key=sec-2")
                        .header(header::AUTHORIZATION, "Bearer secret-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store")
            );
        }
    }

    #[tokio::test]
    async fn plex_history_export_complete_and_unknown_csv_no_leaked_canaries() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-77", "admin", true)),
        ));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

        // Complete aggregate with canary fields in mock payload
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/export?account_id=acct-99&section_key=sec-2")
                    .header(header::COOKIE, "monarr_session=valid-session-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/csv; charset=utf-8")
        );
        let content_disp = resp
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert_eq!(
            content_disp,
            "attachment; filename=\"plex-history-aggregate.csv\""
        );
        let body_bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body_bytes).unwrap();
        assert_eq!(
            body_str,
            "observed_count,completeness,total_count,watermark_epoch\n18,complete,18,1734000000\n"
        );
        for canary in [
            "fp-server-secret",
            "fp-account-secret",
            "Secret Movie Title",
            "Another Secret",
            "Should Not Leak",
            "acct-99",
            "sec-2",
            "leaked-user",
            "admin-77",
        ] {
            assert!(!body_str.contains(canary), "leaked canary: {canary}");
        }

        // Unknown completeness with null total_count and null watermark_epoch (blank cells)
        ctrl.set_aggregate_override(Some(json!({
            "completeness": "unknown",
            "observed_count": 0,
            "total_count": null,
            "by_library": {},
            "watermark_epoch": null,
            "title": "=CMD|'/C calc'!A0"
        })));
        let unknown_empty_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/export?account_id=acct-99&section_key=sec-2")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown_empty_resp.status(), StatusCode::OK);
        assert_eq!(
            unknown_empty_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let unknown_empty_bytes = axum::body::to_bytes(unknown_empty_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let unknown_empty_str = std::str::from_utf8(&unknown_empty_bytes).unwrap();
        assert_eq!(
            unknown_empty_str,
            "observed_count,completeness,total_count,watermark_epoch\n0,unknown,,\n"
        );
        assert!(!unknown_empty_str.contains("null"));
        assert!(!unknown_empty_str.contains("=CMD"));

        // Unknown completeness with observed events and watermark_epoch
        ctrl.set_aggregate_override(Some(json!({
            "completeness": "unknown",
            "observed_count": 4,
            "total_count": null,
            "by_library": { "sec-2": 4 },
            "watermark_epoch": 1734000123_i64,
            "account_id": "acct-99"
        })));
        let unknown_obs_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/export?account_id=acct-99&section_key=sec-2")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown_obs_resp.status(), StatusCode::OK);
        let unknown_obs_bytes = axum::body::to_bytes(unknown_obs_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert_eq!(
            std::str::from_utf8(&unknown_obs_bytes).unwrap(),
            "observed_count,completeness,total_count,watermark_epoch\n4,unknown,,1734000123\n"
        );
    }

    #[tokio::test]
    async fn combined_history_route_denies_unauthorized_dashboard_and_reader_access() {
        use sha2::{Digest as _, Sha256};
        use std::fmt::Write as _;

        let ctrl = Arc::new(MockPlexHistoryControl::new(1, None));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/combined?account_id=acct1&section_key=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        // No auth_token and no users configured: must still deny.
        let unconfigured_ctrl = Arc::new(MockPlexHistoryControl::new(0, None));
        let unconfigured_app = build_router(test_state(None, unconfigured_ctrl.clone()), None);
        let unconfigured_resp = unconfigured_app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/combined?account_id=acct1&section_key=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unconfigured_resp.status(), StatusCode::UNAUTHORIZED);
        assert!(unconfigured_ctrl.combined_calls.lock().unwrap().is_empty());

        // Local LAN bypass must not grant access.
        let mut lan_st = test_state(Some("secret-token"), ctrl.clone());
        lan_st.cfg.auth_bypass_local_lan = true;
        let lan_app = build_router(lan_st, None);
        let mut lan_req = Request::builder()
            .uri("/api/v1/plex/history/combined?account_id=acct1&section_key=1")
            .body(Body::empty())
            .unwrap();
        lan_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
        let lan_resp = lan_app.oneshot(lan_req).await.unwrap();
        assert_eq!(lan_resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            lan_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        // Spoofed internal headers must not grant access.
        let spoof_app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);
        let spoof_resp = spoof_app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/combined?account_id=acct1&section_key=1")
                    .header("x-monarr-internal-session-ok", "spoofed")
                    .header("x-monarr-internal-lan-bypass", "spoofed")
                    .header("x-principal-id", "admin-1")
                    .header("x-admin", "true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(spoof_resp.status(), StatusCode::UNAUTHORIZED);

        // Non-admin requester and reader sessions must be denied.
        for role in ["requester", "reader"] {
            let non_admin_ctrl = Arc::new(MockPlexHistoryControl::new(
                1,
                Some(("user-42", role, false)),
            ));
            let non_admin_app = build_router(
                test_state(Some("secret-token"), non_admin_ctrl.clone()),
                None,
            );
            let non_admin_resp = non_admin_app
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/plex/history/combined?account_id=acct1&section_key=1")
                        .header(header::COOKIE, "monarr_session=valid-session-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                non_admin_resp.status(),
                StatusCode::FORBIDDEN,
                "role={role}"
            );
            assert!(non_admin_ctrl.combined_calls.lock().unwrap().is_empty());
        }

        // Dashboard bearer token must never grant access.
        let dash_tok = format!("monarr_dash_{}", "a".repeat(64));
        let mut dash_digest = String::with_capacity(64);
        for byte in Sha256::digest(dash_tok.as_bytes()) {
            let _ = write!(dash_digest, "{byte:02x}");
        }
        let mut dash_st = test_state(Some("secret-token"), ctrl.clone());
        dash_st.cfg.dashboard_token_sha256 = Some(dash_digest);
        let dash_app = build_router(dash_st, None);
        let dash_resp = dash_app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/combined?account_id=acct1&section_key=1")
                    .header(header::AUTHORIZATION, format!("Bearer {dash_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dash_resp.status(), StatusCode::FORBIDDEN);

        assert!(ctrl.combined_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn combined_history_route_rejects_malformed_and_identity_query_params() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-1", "admin", true)),
        ));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);
        let overlong = "a".repeat(MAX_QUERY_PARAM_LEN + 1);
        let overlong_uri =
            format!("/api/v1/plex/history/combined?account_id={overlong}&section_key=1");

        for uri in [
            "/api/v1/plex/history/combined",
            "/api/v1/plex/history/combined?account_id=acct1",
            "/api/v1/plex/history/combined?section_key=1",
            "/api/v1/plex/history/combined?account_id=acct1&section_key=1&extra=bad",
            "/api/v1/plex/history/combined?account_id=acct1&section_key=1&local_profile=alice",
            "/api/v1/plex/history/combined?account_id=acct1&section_key=1&principal_id=admin-1",
            "/api/v1/plex/history/combined?account_id=acct1&section_key=1&user_id=1",
            "/api/v1/plex/history/combined?account_id=acct%201&section_key=1",
            "/api/v1/plex/history/combined?account_id=acct1&section_key=%0a",
            "/api/v1/plex/history/combined?account_id=acct1&section_key=",
            "/api/v1/plex/history/combined?account_id=acct1&account_id=acct2&section_key=1",
            "/api/v1/plex/history/combined?account_id=acct1&section_key=1&section_key=2",
            overlong_uri.as_str(),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer secret-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "uri={uri}");
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "uri={uri}"
            );
        }
        assert!(ctrl.combined_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn combined_history_route_authorized_complete_and_no_leaked_extras() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-77", "admin", true)),
        ));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/combined?account_id=acct-99&section_key=sec-2")
                    .header(header::COOKIE, "monarr_session=valid-session-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let body_bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body_bytes).unwrap();
        let parsed: Value = serde_json::from_slice(&body_bytes).unwrap();

        assert_eq!(
            parsed,
            json!({
                "plex_observed": 12,
                "local_stops": 6,
                "observed_count": 18,
                "completeness": "complete",
                "total_count": 18,
                "watermark_epoch": 1734000000_i64
            })
        );
        assert_eq!(parsed.as_object().unwrap().len(), 6);

        for canary in [
            "principal_id",
            "account_id",
            "local_profile",
            "machine_id",
            "section_uuid",
            "server_scope",
            "Secret Movie Title",
            "Another Secret",
            "Should Not Leak",
            "acct-99",
            "sec-2",
            "alice-local",
            "leaked-user",
            "Apple TV",
            "10.0.0.5",
            "/media/movies/secret.mkv",
            "watched_at",
            "by_library",
        ] {
            assert!(!body_str.contains(canary), "leaked canary: {canary}");
        }

        let token_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/combined?account_id=acct-99&section_key=sec-2")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(token_resp.status(), StatusCode::OK);

        let recorded = ctrl.combined_calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                (
                    "admin-77".to_string(),
                    "acct-99".to_string(),
                    "sec-2".to_string()
                ),
                (
                    API_TOKEN_PRINCIPAL_ID.to_string(),
                    "acct-99".to_string(),
                    "sec-2".to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn combined_history_route_allows_unknown_completeness_with_null_total_count() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-77", "admin", true)),
        ));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

        ctrl.set_combined_override(Some(json!({
            "plex_observed": 0,
            "local_stops": 0,
            "observed_count": 0,
            "completeness": "unknown",
            "total_count": null,
            "watermark_epoch": null,
            "title": "Secret Title",
            "local_profile": "alice-local"
        })));
        let empty_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/combined?account_id=acct-99&section_key=sec-2")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(empty_resp.status(), StatusCode::OK);
        let empty_bytes = axum::body::to_bytes(empty_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let empty_parsed: Value = serde_json::from_slice(&empty_bytes).unwrap();
        assert_eq!(
            empty_parsed,
            json!({
                "plex_observed": 0,
                "local_stops": 0,
                "observed_count": 0,
                "completeness": "unknown",
                "total_count": null,
                "watermark_epoch": null
            })
        );

        ctrl.set_combined_override(Some(json!({
            "plex_observed": 4,
            "local_stops": 3,
            "observed_count": 7,
            "completeness": "unknown",
            "total_count": null,
            "watermark_epoch": 1734000123_i64,
            "account_id": "acct-99"
        })));
        let obs_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/combined?account_id=acct-99&section_key=sec-2")
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(obs_resp.status(), StatusCode::OK);
        let obs_bytes = axum::body::to_bytes(obs_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let obs_parsed: Value = serde_json::from_slice(&obs_bytes).unwrap();
        assert_eq!(
            obs_parsed,
            json!({
                "plex_observed": 4,
                "local_stops": 3,
                "observed_count": 7,
                "completeness": "unknown",
                "total_count": null,
                "watermark_epoch": 1734000123_i64
            })
        );
    }

    #[tokio::test]
    async fn combined_history_route_rejects_count_inconsistencies_and_invalid_completeness() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-77", "admin", true)),
        ));
        let app = build_router(test_state(Some("secret-token"), ctrl.clone()), None);

        let invalid_payloads = [
            // Invalid completeness
            json!({
                "plex_observed": 2,
                "local_stops": 2,
                "observed_count": 4,
                "completeness": "partial",
                "total_count": null,
                "watermark_epoch": null
            }),
            json!({
                "plex_observed": 2,
                "local_stops": 2,
                "observed_count": 4,
                "completeness": "ok",
                "total_count": 4,
                "watermark_epoch": null
            }),
            // Mismatched observed_count addition
            json!({
                "plex_observed": 4,
                "local_stops": 3,
                "observed_count": 6,
                "completeness": "complete",
                "total_count": 6,
                "watermark_epoch": null
            }),
            // Overflowing checked addition
            json!({
                "plex_observed": u64::MAX,
                "local_stops": 1,
                "observed_count": u64::MAX,
                "completeness": "unknown",
                "total_count": null,
                "watermark_epoch": null
            }),
            // Complete with null or mismatched total_count
            json!({
                "plex_observed": 2,
                "local_stops": 2,
                "observed_count": 4,
                "completeness": "complete",
                "total_count": null,
                "watermark_epoch": null
            }),
            json!({
                "plex_observed": 2,
                "local_stops": 2,
                "observed_count": 4,
                "completeness": "complete",
                "total_count": 5,
                "watermark_epoch": null
            }),
            // Unknown with non-null total_count
            json!({
                "plex_observed": 2,
                "local_stops": 2,
                "observed_count": 4,
                "completeness": "unknown",
                "total_count": 4,
                "watermark_epoch": null
            }),
            // Missing watermark_epoch
            json!({
                "plex_observed": 2,
                "local_stops": 2,
                "observed_count": 4,
                "completeness": "complete",
                "total_count": 4
            }),
            // Negative / float counts
            json!({
                "plex_observed": -1,
                "local_stops": 2,
                "observed_count": 1,
                "completeness": "complete",
                "total_count": 1,
                "watermark_epoch": null
            }),
            json!({
                "plex_observed": 2.5,
                "local_stops": 1.5,
                "observed_count": 4.0,
                "completeness": "complete",
                "total_count": 4.0,
                "watermark_epoch": null
            }),
            // Non-object payload
            json!([]),
        ];

        for (idx, payload) in invalid_payloads.into_iter().enumerate() {
            ctrl.set_combined_override(Some(payload));
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/plex/history/combined?account_id=acct-99&section_key=sec-2")
                        .header(header::AUTHORIZATION, "Bearer secret-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "payload idx={idx}"
            );
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "payload idx={idx}"
            );
        }
    }

    fn build_combined_export_test_router(state: WebAppState) -> axum::Router {
        use crate::auth;
        use crate::middleware::{
            local_lan_auth_middleware, security_headers_middleware, AuthRateLimiter,
        };
        use axum::routing::get;
        use axum::Router;

        let auth_limiter = Arc::new(AuthRateLimiter::new(
            state.cfg.auth_max_failures,
            state.cfg.auth_ban_secs,
        ));
        let auth_ip_limiter = Arc::new(auth::AuthIpLimiter::new());
        let live_web_cfg: Option<Arc<tokio::sync::RwLock<WebConfig>>> = None;

        Router::new()
            .route(
                "/api/v1/plex/history/combined/export",
                get(api_plex_history_combined_export),
            )
            .with_state(state.clone())
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                auth::session_rbac_middleware,
            ))
            .layer(axum::middleware::from_fn_with_state(
                (state, live_web_cfg),
                local_lan_auth_middleware,
            ))
            .layer(Extension(auth_limiter))
            .layer(Extension(auth_ip_limiter))
            .layer(axum::middleware::from_fn(security_headers_middleware))
    }

    #[tokio::test]
    async fn combined_history_export_denies_unauthorized_forbidden_revoked_and_lan_bypass() {
        use sha2::{Digest as _, Sha256};
        use std::fmt::Write as _;

        let ctrl = Arc::new(MockPlexHistoryControl::new(1, None));
        let app = build_combined_export_test_router(test_state(Some("secret-token"), ctrl.clone()));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/combined/export?account_id=acct1&section_key=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let unconfigured_ctrl = Arc::new(MockPlexHistoryControl::new(0, None));
        let unconfigured_app =
            build_combined_export_test_router(test_state(None, unconfigured_ctrl.clone()));
        let unconfigured_resp = unconfigured_app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/combined/export?account_id=acct1&section_key=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unconfigured_resp.status(), StatusCode::UNAUTHORIZED);
        assert!(unconfigured_ctrl.combined_calls.lock().unwrap().is_empty());

        let mut lan_st = test_state(Some("secret-token"), ctrl.clone());
        lan_st.cfg.auth_bypass_local_lan = true;
        let lan_app = build_combined_export_test_router(lan_st);
        let mut lan_req = Request::builder()
            .uri("/api/v1/plex/history/combined/export?account_id=acct1&section_key=1")
            .body(Body::empty())
            .unwrap();
        lan_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
        let lan_resp = lan_app.oneshot(lan_req).await.unwrap();
        assert_eq!(lan_resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            lan_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let spoof_app =
            build_combined_export_test_router(test_state(Some("secret-token"), ctrl.clone()));
        let spoof_resp = spoof_app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/combined/export?account_id=acct1&section_key=1")
                    .header("x-monarr-internal-session-ok", "spoofed")
                    .header("x-monarr-internal-lan-bypass", "spoofed")
                    .header("x-principal-id", "admin-1")
                    .header("x-admin", "true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(spoof_resp.status(), StatusCode::UNAUTHORIZED);

        for role in ["requester", "reader"] {
            let non_admin_ctrl = Arc::new(MockPlexHistoryControl::new(
                1,
                Some(("user-42", role, false)),
            ));
            let non_admin_app = build_combined_export_test_router(test_state(
                Some("secret-token"),
                non_admin_ctrl.clone(),
            ));
            let non_admin_resp = non_admin_app
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/plex/history/combined/export?account_id=acct1&section_key=1")
                        .header(header::COOKIE, "monarr_session=valid-session-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                non_admin_resp.status(),
                StatusCode::FORBIDDEN,
                "role={role}"
            );
            assert_eq!(
                non_admin_resp
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store")
            );
            assert!(non_admin_ctrl.combined_calls.lock().unwrap().is_empty());
        }

        let dash_tok = format!("monarr_dash_{}", "a".repeat(64));
        let mut dash_digest = String::with_capacity(64);
        for byte in Sha256::digest(dash_tok.as_bytes()) {
            let _ = write!(dash_digest, "{byte:02x}");
        }
        let mut dash_st = test_state(Some("secret-token"), ctrl.clone());
        dash_st.cfg.dashboard_token_sha256 = Some(dash_digest);
        let dash_app = build_combined_export_test_router(dash_st);
        let dash_resp = dash_app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/combined/export?account_id=acct1&section_key=1")
                    .header(header::AUTHORIZATION, format!("Bearer {dash_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dash_resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            dash_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let revocable_ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-77", "admin", true)),
        ));
        revocable_ctrl.revoke_session();
        let revocable_app = build_combined_export_test_router(test_state(
            Some("secret-token"),
            revocable_ctrl.clone(),
        ));
        let revoked_resp = revocable_app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/plex/history/combined/export?account_id=acct1&section_key=1")
                    .header(header::COOKIE, "monarr_session=valid-session-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoked_resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            revoked_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert!(revocable_ctrl.combined_calls.lock().unwrap().is_empty());
        assert!(ctrl.combined_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn combined_history_export_rejects_malformed_and_identity_query_params() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-1", "admin", true)),
        ));
        let app = build_combined_export_test_router(test_state(Some("secret-token"), ctrl.clone()));
        let overlong = "a".repeat(MAX_QUERY_PARAM_LEN + 1);
        let overlong_uri =
            format!("/api/v1/plex/history/combined/export?account_id={overlong}&section_key=1");

        for uri in [
            "/api/v1/plex/history/combined/export",
            "/api/v1/plex/history/combined/export?account_id=acct1",
            "/api/v1/plex/history/combined/export?section_key=1",
            "/api/v1/plex/history/combined/export?account_id=acct1&section_key=1&extra=bad",
            "/api/v1/plex/history/combined/export?account_id=acct1&section_key=1&local_profile=alice",
            "/api/v1/plex/history/combined/export?account_id=acct1&section_key=1&principal_id=admin-1",
            "/api/v1/plex/history/combined/export?account_id=acct1&section_key=1&user_id=1",
            "/api/v1/plex/history/combined/export?account_id=acct%201&section_key=1",
            "/api/v1/plex/history/combined/export?account_id=acct1&section_key=%0a",
            "/api/v1/plex/history/combined/export?account_id=acct1&section_key=",
            "/api/v1/plex/history/combined/export?account_id=acct1&account_id=acct2&section_key=1",
            "/api/v1/plex/history/combined/export?account_id=acct1&section_key=1&section_key=2",
            overlong_uri.as_str(),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer secret-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "uri={uri}");
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "uri={uri}"
            );
        }
        assert!(ctrl.combined_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn combined_history_export_active_replay_complete_and_unknown_csv_no_leaks() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-77", "admin", true)),
        ));
        let app = build_combined_export_test_router(test_state(Some("secret-token"), ctrl.clone()));

        // Active admin session export
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(
                        "/api/v1/plex/history/combined/export?account_id=acct-99&section_key=sec-2",
                    )
                    .header(header::COOKIE, "monarr_session=valid-session-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/csv; charset=utf-8")
        );
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok()),
            Some("attachment; filename=\"plex-history-combined.csv\"")
        );
        let body_bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let body_str = std::str::from_utf8(&body_bytes).unwrap();
        assert_eq!(
            body_str,
            "plex_observed,local_stops,observed_count,completeness,total_count,watermark_epoch\n12,6,18,complete,18,1734000000\n"
        );
        for canary in [
            "principal_id",
            "account_id",
            "local_profile",
            "machine_id",
            "section_uuid",
            "server_scope",
            "Secret Movie Title",
            "Another Secret",
            "Should Not Leak",
            "acct-99",
            "sec-2",
            "alice-local",
            "leaked-user",
            "admin-77",
            "Apple TV",
            "10.0.0.5",
            "/media/movies/secret.mkv",
            "watched_at",
            "by_library",
        ] {
            assert!(!body_str.contains(canary), "leaked canary: {canary}");
        }

        // Replay with admin bearer token
        let replay_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(
                        "/api/v1/plex/history/combined/export?account_id=acct-99&section_key=sec-2",
                    )
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replay_resp.status(), StatusCode::OK);
        let replay_bytes = axum::body::to_bytes(replay_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert_eq!(std::str::from_utf8(&replay_bytes).unwrap(), body_str);

        let recorded = ctrl.combined_calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                (
                    "admin-77".to_string(),
                    "acct-99".to_string(),
                    "sec-2".to_string()
                ),
                (
                    API_TOKEN_PRINCIPAL_ID.to_string(),
                    "acct-99".to_string(),
                    "sec-2".to_string()
                ),
            ]
        );

        // Unknown completeness with null total_count and null watermark_epoch (empty cells)
        ctrl.set_combined_override(Some(json!({
            "plex_observed": 0,
            "local_stops": 0,
            "observed_count": 0,
            "completeness": "unknown",
            "total_count": null,
            "watermark_epoch": null,
            "title": "=CMD|'/C calc'!A0",
            "local_profile": "alice-local"
        })));
        let unknown_empty_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(
                        "/api/v1/plex/history/combined/export?account_id=acct-99&section_key=sec-2",
                    )
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown_empty_resp.status(), StatusCode::OK);
        assert_eq!(
            unknown_empty_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let unknown_empty_bytes = axum::body::to_bytes(unknown_empty_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let unknown_empty_str = std::str::from_utf8(&unknown_empty_bytes).unwrap();
        assert_eq!(
            unknown_empty_str,
            "plex_observed,local_stops,observed_count,completeness,total_count,watermark_epoch\n0,0,0,unknown,,\n"
        );
        assert!(!unknown_empty_str.contains("null"));
        assert!(!unknown_empty_str.contains("=CMD"));
        assert!(!unknown_empty_str.contains("alice-local"));

        // Unknown completeness with observed counts and watermark_epoch
        ctrl.set_combined_override(Some(json!({
            "plex_observed": 4,
            "local_stops": 3,
            "observed_count": 7,
            "completeness": "unknown",
            "total_count": null,
            "watermark_epoch": 1734000123_i64,
            "account_id": "acct-99"
        })));
        let unknown_obs_resp = app
            .oneshot(
                Request::builder()
                    .uri(
                        "/api/v1/plex/history/combined/export?account_id=acct-99&section_key=sec-2",
                    )
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown_obs_resp.status(), StatusCode::OK);
        let unknown_obs_bytes = axum::body::to_bytes(unknown_obs_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        assert_eq!(
            std::str::from_utf8(&unknown_obs_bytes).unwrap(),
            "plex_observed,local_stops,observed_count,completeness,total_count,watermark_epoch\n4,3,7,unknown,,1734000123\n"
        );
    }

    #[tokio::test]
    async fn combined_history_export_rejects_malformed_results_and_control_faults() {
        let ctrl = Arc::new(MockPlexHistoryControl::new(
            1,
            Some(("admin-77", "admin", true)),
        ));
        let app = build_combined_export_test_router(test_state(Some("secret-token"), ctrl.clone()));

        let invalid_payloads = [
            json!({
                "plex_observed": 2,
                "local_stops": 2,
                "observed_count": 4,
                "completeness": "partial",
                "total_count": null,
                "watermark_epoch": null
            }),
            json!({
                "plex_observed": 4,
                "local_stops": 3,
                "observed_count": 6,
                "completeness": "complete",
                "total_count": 6,
                "watermark_epoch": null
            }),
            json!({
                "plex_observed": u64::MAX,
                "local_stops": 1,
                "observed_count": u64::MAX,
                "completeness": "unknown",
                "total_count": null,
                "watermark_epoch": null
            }),
            json!({
                "plex_observed": 2,
                "local_stops": 2,
                "observed_count": 4,
                "completeness": "complete",
                "total_count": null,
                "watermark_epoch": null
            }),
            json!({
                "plex_observed": 2,
                "local_stops": 2,
                "observed_count": 4,
                "completeness": "unknown",
                "total_count": 4,
                "watermark_epoch": null
            }),
            json!({
                "plex_observed": -1,
                "local_stops": 2,
                "observed_count": 1,
                "completeness": "complete",
                "total_count": 1,
                "watermark_epoch": null
            }),
            json!([]),
        ];

        for (idx, payload) in invalid_payloads.into_iter().enumerate() {
            ctrl.set_combined_override(Some(payload));
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/plex/history/combined/export?account_id=acct-99&section_key=sec-2")
                        .header(header::AUTHORIZATION, "Bearer secret-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "payload idx={idx}"
            );
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store"),
                "payload idx={idx}"
            );
        }

        // Control-plane fault scenarios map to 500 Internal Server Error with no-store.
        ctrl.set_combined_override(None);
        ctrl.set_combined_error(Some("combined backend fault"));
        let fault_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(
                        "/api/v1/plex/history/combined/export?account_id=acct-99&section_key=sec-2",
                    )
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fault_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            fault_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        ctrl.set_combined_mock_error(Some(MockCombinedError::Database(
            "sqlite busy reading history".into(),
        )));
        let db_fault_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(
                        "/api/v1/plex/history/combined/export?account_id=acct-99&section_key=sec-2",
                    )
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(db_fault_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            db_fault_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        // Real configuration errors stay 400 Bad Request with no-store.
        ctrl.set_combined_mock_error(Some(MockCombinedError::Config(
            "Plex server is not configured".into(),
        )));
        let cfg_err_resp = app
            .oneshot(
                Request::builder()
                    .uri(
                        "/api/v1/plex/history/combined/export?account_id=acct-99&section_key=sec-2",
                    )
                    .header(header::AUTHORIZATION, "Bearer secret-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cfg_err_resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            cfg_err_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
    }

    #[test]
    fn p16a_simultaneous_stops_dedup_by_session_and_time_bucket_without_double_counting() {
        let mut ledger = SimultaneousStopLedger::default();

        // Simultaneous webhook + polling stop with the same session_key (even with timestamp jitter).
        let webhook_stop = StopEventRecord {
            user_id: "alice".into(),
            media_key: "rating:101".into(),
            session_key: Some("sess-abc".into()),
            stopped_at_epoch: 1_734_000_010,
            watched_secs: 1800,
            restricted: false,
        };
        let poll_retry_stop = StopEventRecord {
            user_id: "alice".into(),
            media_key: "rating:101".into(),
            session_key: Some("sess-abc".into()),
            stopped_at_epoch: 1_734_000_014,
            watched_secs: 1815,
            restricted: false,
        };
        assert_eq!(
            ledger.ingest_stop(&webhook_stop),
            StopIngestOutcome::Inserted
        );
        assert_eq!(
            ledger.ingest_stop(&poll_retry_stop),
            StopIngestOutcome::Deduplicated
        );
        assert_eq!(ledger.play_count(), 1);
        assert_eq!(ledger.total_watched_secs(), 1815);

        // Simultaneous stops without session_key within the same 60s time bucket deduplicate.
        let bucket_stop_1 = StopEventRecord {
            user_id: "alice".into(),
            media_key: "rating:202".into(),
            session_key: None,
            stopped_at_epoch: 1_734_000_120,
            watched_secs: 900,
            restricted: false,
        };
        let bucket_stop_2 = StopEventRecord {
            user_id: "alice".into(),
            media_key: "rating:202".into(),
            session_key: None,
            stopped_at_epoch: 1_734_000_155,
            watched_secs: 900,
            restricted: false,
        };
        assert_eq!(
            ledger.ingest_stop(&bucket_stop_1),
            StopIngestOutcome::Inserted
        );
        assert_eq!(
            ledger.ingest_stop(&bucket_stop_2),
            StopIngestOutcome::Deduplicated
        );
        assert_eq!(ledger.play_count(), 2);
        assert_eq!(ledger.total_watched_secs(), 1815 + 900);

        // Distinct user watching the same media in the same time bucket counts independently.
        let bob_stop = StopEventRecord {
            user_id: "bob".into(),
            media_key: "rating:202".into(),
            session_key: None,
            stopped_at_epoch: 1_734_000_130,
            watched_secs: 600,
            restricted: false,
        };
        assert_eq!(ledger.ingest_stop(&bob_stop), StopIngestOutcome::Inserted);
        assert_eq!(ledger.play_count(), 3);
        assert_eq!(ledger.play_count_for_user("alice"), 2);
        assert_eq!(ledger.watched_secs_for_user("alice"), 2715);
        assert_eq!(ledger.play_count_for_user("bob"), 1);
        assert_eq!(ledger.watched_secs_for_user("bob"), 600);

        // Restricted stop events are rejected fail-closed.
        let restricted_stop = StopEventRecord {
            user_id: "alice".into(),
            media_key: "rating:999".into(),
            session_key: Some("sess-r".into()),
            stopped_at_epoch: 1_734_000_200,
            watched_secs: 300,
            restricted: true,
        };
        assert_eq!(
            ledger.ingest_stop(&restricted_stop),
            StopIngestOutcome::RejectedRestricted
        );
        assert_eq!(ledger.play_count(), 3);
        assert_eq!(ledger.total_watched_secs(), 3315);
    }

    #[test]
    fn p16a_failed_or_truncated_history_page_preserves_committed_rows_and_cursor_across_retry() {
        let mut cursor = HistorySyncCursor::default();

        // Page 0 succeeds with 2 raw rows (2 distinct plays).
        let p0 = cursor
            .apply_page(
                0,
                Ok(HistoryPageBatch {
                    raw_fetched_count: 2,
                    events: vec![
                        StopEventRecord {
                            user_id: "alice".into(),
                            media_key: "m-1".into(),
                            session_key: Some("s-1".into()),
                            stopped_at_epoch: 1_734_000_100,
                            watched_secs: 1000,
                            restricted: false,
                        },
                        StopEventRecord {
                            user_id: "alice".into(),
                            media_key: "m-2".into(),
                            session_key: Some("s-2".into()),
                            stopped_at_epoch: 1_734_000_200,
                            watched_secs: 1200,
                            restricted: false,
                        },
                    ],
                    is_final_page: false,
                }),
            )
            .expect("page 0 should commit");
        assert_eq!(p0.committed_new, 2);
        assert_eq!(p0.cursor_offset, 2);
        assert_eq!(p0.high_water_epoch, Some(1_734_000_200));
        assert_eq!(p0.completeness, HistorySyncCompleteness::Unknown);

        // Page 1 fails upstream -> committed rows, cursor offset=2, and watermark stay intact; total_count withheld.
        let err = cursor
            .apply_page(2, Err("upstream 502 bad gateway".into()))
            .unwrap_err();
        assert!(err.contains("502"));
        assert_eq!(cursor.next_offset(), 2);
        assert_eq!(cursor.high_water_epoch(), Some(1_734_000_200));
        assert_eq!(cursor.ledger().play_count(), 2);
        assert_eq!(cursor.completeness(), HistorySyncCompleteness::Unknown);
        assert_eq!(cursor.last_error(), Some("upstream 502 bad gateway"));
        let partial_agg = cursor.to_aggregate_json("sec-1");
        let sanitized_partial = sanitize_aggregate_response(partial_agg, "sec-1")
            .expect("partial aggregate must satisfy sanitizer");
        assert_eq!(sanitized_partial.completeness, "unknown");
        assert_eq!(sanitized_partial.observed_count, 2);
        assert_eq!(sanitized_partial.total_count, None);
        assert_eq!(
            sanitized_partial.to_csv(),
            "observed_count,completeness,total_count,watermark_epoch\n2,unknown,,1734000200\n"
        );

        // Out-of-order page skipping offset 2 fails closed without mutating state.
        assert!(cursor
            .apply_page(
                4,
                Ok(HistoryPageBatch {
                    raw_fetched_count: 1,
                    events: vec![],
                    is_final_page: true,
                }),
            )
            .is_err());
        assert_eq!(cursor.next_offset(), 2);

        // Resumed retry at exact offset 2 includes one duplicate stop from page 0 + one new stop + final flag.
        let p1 = cursor
            .apply_page(
                2,
                Ok(HistoryPageBatch {
                    raw_fetched_count: 2,
                    events: vec![
                        StopEventRecord {
                            user_id: "alice".into(),
                            media_key: "m-2".into(),
                            session_key: Some("s-2".into()),
                            stopped_at_epoch: 1_734_000_200,
                            watched_secs: 1200,
                            restricted: false,
                        },
                        StopEventRecord {
                            user_id: "alice".into(),
                            media_key: "m-3".into(),
                            session_key: Some("s-3".into()),
                            stopped_at_epoch: 1_734_000_300,
                            watched_secs: 1500,
                            restricted: false,
                        },
                    ],
                    is_final_page: true,
                }),
            )
            .expect("resumed page 1 should commit cleanly");
        assert_eq!(p1.committed_new, 1);
        assert_eq!(p1.deduplicated, 1);
        assert_eq!(p1.cursor_offset, 4);
        assert_eq!(p1.high_water_epoch, Some(1_734_000_300));
        assert_eq!(p1.completeness, HistorySyncCompleteness::Complete);
        assert_eq!(cursor.last_error(), None);
        assert_eq!(cursor.ledger().play_count(), 3);
        assert_eq!(cursor.ledger().total_watched_secs(), 3700);

        let complete_agg = cursor.to_aggregate_json("sec-1");
        let sanitized_complete = sanitize_aggregate_response(complete_agg, "sec-1")
            .expect("complete aggregate must satisfy sanitizer");
        assert_eq!(sanitized_complete.completeness, "complete");
        assert_eq!(sanitized_complete.observed_count, 3);
        assert_eq!(sanitized_complete.total_count, Some(3));
        assert_eq!(
            sanitized_complete.to_csv(),
            "observed_count,completeness,total_count,watermark_epoch\n3,complete,3,1734000300\n"
        );
    }
}
