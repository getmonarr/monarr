//! Scoped read-only dashboard marker and narrow health endpoint.

use crate::auth::AuthPrincipal;
use crate::{json_err, WebAppState, WebReadCache};
use axum::extract::{Extension, State};
use axum::http::{header, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_core::MediaKind;
use monarr_kernel::control::JobMetrics;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const FRESHNESS_HEADER: HeaderName = HeaderName::from_static("x-monarr-freshness-epoch");

/// Scoped request extension marker attached only after exact dashboard Bearer token validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DashboardRead;

/// Server-side fail-closed viewer scope derived strictly from validated `AuthPrincipal`.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DashboardViewerScope {
    Admin { viewer_id: String },
    Member { viewer_id: String },
}

#[cfg_attr(not(test), allow(dead_code))]
impl DashboardViewerScope {
    pub fn from_principal(
        principal: Option<&AuthPrincipal>,
    ) -> std::result::Result<Self, Response> {
        let Some(p) = principal else {
            return Err(with_no_store(json_err(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
            )));
        };
        let is_admin =
            (p.role.eq_ignore_ascii_case("admin") && p.is_admin) || p.kind == "admin_token";
        if is_admin {
            let viewer_id = p
                .user_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("admin")
                .to_string();
            return Ok(Self::Admin { viewer_id });
        }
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
        Ok(Self::Member {
            viewer_id: uid.to_string(),
        })
    }

    pub fn is_admin(&self) -> bool {
        matches!(self, Self::Admin { .. })
    }

    pub fn viewer_id(&self) -> &str {
        match self {
            Self::Admin { viewer_id } | Self::Member { viewer_id } => viewer_id,
        }
    }
}

/// Raw shelf item before fail-closed server-side role & restriction projection.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardShelfItem {
    pub id: String,
    pub shelf: String,
    pub title: String,
    pub filename: String,
    pub kind: MediaKind,
    pub admin_only: bool,
}

/// Safe projected shelf item (never includes raw filenames, filesystem paths, or restricted kinds).
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedShelfItem {
    pub id: String,
    pub shelf: String,
    pub title: String,
    pub kind: String,
}

/// Per-user playback and request counters before role scoping.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserActivityCounter {
    pub user_id: String,
    pub watch_count: u64,
    pub watched_secs: u64,
    pub request_count: u64,
    pub restricted: bool,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardFreshness {
    pub generated_at_epoch: i64,
    pub status_fresh_at_epoch: Option<i64>,
    pub history_watermark_epoch: Option<i64>,
    pub stale: bool,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedDashboardCounters {
    pub scope: String,
    pub watch_count: u64,
    pub watched_secs: u64,
    pub request_count: u64,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedDashboardView {
    pub role: String,
    pub items: Vec<ScopedShelfItem>,
    pub counters: ScopedDashboardCounters,
    pub freshness: DashboardFreshness,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone)]
pub struct DashboardSnapshotInput {
    pub items: Vec<DashboardShelfItem>,
    pub user_counters: Vec<UserActivityCounter>,
    pub status_fresh_at_epoch: Option<i64>,
    pub history_watermark_epoch: Option<i64>,
}

/// Fail-closed server-side dashboard projection:
/// - Rejects unauthenticated/missing principal with 401 `no-store`.
/// - Always strips restricted catalog kinds (`MediaKind::is_restricted()`) and raw filenames/paths.
/// - Non-admin sessions see only non-admin shelves and strictly their own watch/request counters.
/// - Surfaces explicit freshness timestamps and computes fail-closed `stale` status.
#[cfg_attr(not(test), allow(dead_code))]
pub fn project_role_scoped_dashboard(
    principal: Option<&AuthPrincipal>,
    input: &DashboardSnapshotInput,
    now_epoch: i64,
    max_stale_secs: i64,
) -> std::result::Result<ScopedDashboardView, Response> {
    let scope = DashboardViewerScope::from_principal(principal)?;
    let is_admin = scope.is_admin();

    let items: Vec<ScopedShelfItem> = input
        .items
        .iter()
        .filter(|item| !item.kind.is_restricted() && (is_admin || !item.admin_only))
        .map(|item| ScopedShelfItem {
            id: item.id.clone(),
            shelf: item.shelf.clone(),
            title: item.title.clone(),
            kind: item.kind.as_str().to_string(),
        })
        .collect();

    let (mut watch_count, mut watched_secs, mut request_count) = (0u64, 0u64, 0u64);
    for row in &input.user_counters {
        if row.restricted {
            continue;
        }
        if !is_admin && row.user_id.trim() != scope.viewer_id() {
            continue;
        }
        watch_count = watch_count.saturating_add(row.watch_count);
        watched_secs = watched_secs.saturating_add(row.watched_secs);
        request_count = request_count.saturating_add(row.request_count);
    }

    let stale_limit = max_stale_secs.max(1);
    let stale = match input.status_fresh_at_epoch {
        None => true,
        Some(ts) => {
            let age = now_epoch.saturating_sub(ts);
            age < 0 || age > stale_limit
        }
    };

    Ok(ScopedDashboardView {
        role: if is_admin { "admin" } else { "member" }.to_string(),
        items,
        counters: ScopedDashboardCounters {
            scope: if is_admin { "aggregate" } else { "self" }.to_string(),
            watch_count,
            watched_secs,
            request_count,
        },
        freshness: DashboardFreshness {
            generated_at_epoch: now_epoch,
            status_fresh_at_epoch: input.status_fresh_at_epoch,
            history_watermark_epoch: input.history_watermark_epoch,
            stale,
        },
    })
}

fn current_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn with_no_store(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn with_freshness_header(mut resp: Response, epoch_secs: i64) -> Response {
    if let Ok(val) = HeaderValue::from_str(&epoch_secs.to_string()) {
        resp.headers_mut().insert(FRESHNESS_HEADER, val);
    }
    resp
}

pub(crate) async fn health(
    State(st): State<WebAppState>,
    Extension(read_cache): Extension<Arc<WebReadCache>>,
    dashboard_read: Option<Extension<DashboardRead>>,
) -> Response {
    if dashboard_read.is_none() {
        return with_no_store(json_err(StatusCode::UNAUTHORIZED, "unauthorized"));
    }

    let (status_res, jobs_res) = tokio::join!(
        tokio::time::timeout(PROBE_TIMEOUT, read_cache.get_status_json(&st)),
        tokio::time::timeout(PROBE_TIMEOUT, st.control.job_metrics()),
    );

    let healthy = match status_res {
        Ok(Ok(bytes)) => {
            let db_unknown = serde_json::from_slice::<Value>(bytes.as_ref())
                .ok()
                .and_then(|v| {
                    v.get("db_journal_mode")
                        .and_then(Value::as_str)
                        .map(|m| m.eq_ignore_ascii_case("unknown"))
                })
                .unwrap_or(false);
            if db_unknown {
                read_cache.invalidate_status().await;
                false
            } else {
                true
            }
        }
        Ok(Err(_)) | Err(_) => false,
    };

    let jobs = match jobs_res {
        Ok(Ok(JobMetrics { active, held })) => json!({
            "known": true,
            "active": active,
            "held": held,
        }),
        Ok(Err(_)) | Err(_) => json!({
            "known": false,
        }),
    };

    let status_code = if healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let status_label = if healthy { "ok" } else { "unhealthy" };

    let now_epoch = current_epoch_secs();
    with_freshness_header(
        with_no_store(
            (
                status_code,
                Json(json!({
                    "status": status_label,
                    "service": "monarr",
                    "jobs": jobs,
                })),
            )
                .into_response(),
        ),
        now_epoch,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, MonarrError, Result};
    use monarr_kernel::ControlPlane;

    struct MockDashboardControl {
        status: Option<Value>,
        jobs: Option<JobMetrics>,
    }

    #[async_trait]
    impl ControlPlane for MockDashboardControl {
        async fn status_json(&self) -> Result<Value> {
            self.status
                .clone()
                .ok_or_else(|| MonarrError::Internal("/var/lib/monarr/secret.db failed".into()))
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

        async fn job_metrics(&self) -> Result<JobMetrics> {
            self.jobs
                .ok_or_else(|| MonarrError::Internal("/var/lib/monarr/secret.db failed".into()))
        }
    }

    fn test_state(control: Arc<dyn ControlPlane>) -> WebAppState {
        WebAppState {
            cfg: WebConfig::default(),
            control,
            mcp: None,
            events: EventBus::new(8),
        }
    }

    async fn read_json_body(resp: Response) -> (StatusCode, Option<String>, Value) {
        let status = resp.status();
        let cache_control = resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap();
        (status, cache_control, json)
    }

    #[tokio::test]
    async fn dashboard_health_requires_dashboard_read_marker() {
        let st = test_state(Arc::new(MockDashboardControl {
            status: Some(json!({ "db_journal_mode": "wal" })),
            jobs: Some(JobMetrics { active: 1, held: 2 }),
        }));
        let cache = Arc::new(WebReadCache::new());
        let resp = health(State(st), Extension(cache), None).await;
        let (status, cache_control, _) = read_json_body(resp).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(cache_control.as_deref(), Some("no-store"));
    }

    #[tokio::test]
    async fn dashboard_health_returns_static_health_and_jobs_without_internal_metadata() {
        let st = test_state(Arc::new(MockDashboardControl {
            status: Some(json!({
                "db_journal_mode": "wal",
                "version": "9.9.9",
                "db_path": "/secret/path/monarr.db",
                "instance_id": "secret-id"
            })),
            jobs: Some(JobMetrics { active: 4, held: 1 }),
        }));
        let cache = Arc::new(WebReadCache::new());
        let resp = health(State(st), Extension(cache), Some(Extension(DashboardRead))).await;
        let (status, cache_control, body) = read_json_body(resp).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache_control.as_deref(), Some("no-store"));
        assert_eq!(
            body,
            json!({
                "status": "ok",
                "service": "monarr",
                "jobs": {
                    "known": true,
                    "active": 4,
                    "held": 1
                }
            })
        );
    }

    #[tokio::test]
    async fn dashboard_health_omits_job_counts_when_unavailable_and_hides_raw_errors() {
        let st = test_state(Arc::new(MockDashboardControl {
            status: Some(json!({ "db_journal_mode": "unknown" })),
            jobs: None,
        }));
        let cache = Arc::new(WebReadCache::new());
        let resp = health(State(st), Extension(cache), Some(Extension(DashboardRead))).await;
        let (status, cache_control, body) = read_json_body(resp).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(cache_control.as_deref(), Some("no-store"));
        assert_eq!(
            body,
            json!({
                "status": "unhealthy",
                "service": "monarr",
                "jobs": {
                    "known": false
                }
            })
        );
    }

    #[test]
    fn p16a_dashboard_role_scoping_isolates_non_admin_counters_blocks_restricted_items_and_reports_freshness(
    ) {
        let input = DashboardSnapshotInput {
            items: vec![
                DashboardShelfItem {
                    id: "item-pub".into(),
                    shelf: "movies".into(),
                    title: "Arrival".into(),
                    filename: "/share/ZFS/Movies/Arrival.mkv".into(),
                    kind: MediaKind::Movie,
                    admin_only: false,
                },
                DashboardShelfItem {
                    id: "item-admin-ops".into(),
                    shelf: "ops-hold".into(),
                    title: "Quarantine Hold".into(),
                    filename: "/share/ZFS/Quarantine/hold.mkv".into(),
                    kind: MediaKind::Tv,
                    admin_only: true,
                },
                DashboardShelfItem {
                    id: "item-restricted".into(),
                    shelf: "private".into(),
                    title: "SECRET_RESTRICTED_TITLE".into(),
                    filename: "/share/ZFS/Adult/secret.mkv".into(),
                    kind: MediaKind::Adult,
                    admin_only: false,
                },
            ],
            user_counters: vec![
                UserActivityCounter {
                    user_id: "alice".into(),
                    watch_count: 5,
                    watched_secs: 5000,
                    request_count: 2,
                    restricted: false,
                },
                UserActivityCounter {
                    user_id: "bob".into(),
                    watch_count: 99,
                    watched_secs: 99_000,
                    request_count: 40,
                    restricted: false,
                },
                UserActivityCounter {
                    user_id: "alice".into(),
                    watch_count: 7,
                    watched_secs: 7000,
                    request_count: 3,
                    restricted: true,
                },
            ],
            status_fresh_at_epoch: Some(1_734_000_500),
            history_watermark_epoch: Some(1_734_000_400),
        };

        // Unauthenticated principal fails closed with 401 no-store.
        let anon_err = project_role_scoped_dashboard(None, &input, 1_734_000_530, 120)
            .expect_err("anonymous viewer must be denied");
        assert_eq!(anon_err.status(), StatusCode::UNAUTHORIZED);

        // Non-admin member sees only permitted non-restricted shelves, zero raw filenames,
        // and strictly their own non-restricted counters (never bob's metrics).
        let alice = AuthPrincipal {
            kind: "session".into(),
            user_id: Some("alice".into()),
            username: "alice".into(),
            role: "user".into(),
            is_admin: false,
            movie_quota_limit: None,
            tv_quota_limit: None,
            raw_user: None,
        };
        let member_view =
            project_role_scoped_dashboard(Some(&alice), &input, 1_734_000_530, 120).unwrap();
        assert_eq!(member_view.role, "member");
        assert_eq!(member_view.items.len(), 1);
        assert_eq!(member_view.items[0].id, "item-pub");
        assert_eq!(member_view.counters.scope, "self");
        assert_eq!(member_view.counters.watch_count, 5);
        assert_eq!(member_view.counters.watched_secs, 5000);
        assert_eq!(member_view.counters.request_count, 2);
        assert!(!member_view.freshness.stale);
        assert_eq!(member_view.freshness.generated_at_epoch, 1_734_000_530);
        assert_eq!(
            member_view.freshness.status_fresh_at_epoch,
            Some(1_734_000_500)
        );
        assert_eq!(
            member_view.freshness.history_watermark_epoch,
            Some(1_734_000_400)
        );
        let serialized = serde_json::to_string(&member_view).unwrap();
        assert!(!serialized.contains("SECRET_RESTRICTED_TITLE"));
        assert!(!serialized.contains("/share/ZFS"));
        assert!(!serialized.contains("Quarantine Hold"));

        // Admin sees non-restricted operational shelves + aggregate non-restricted counters,
        // still never restricted items, and stale freshness flips true past max_stale_secs.
        let admin = AuthPrincipal {
            kind: "session".into(),
            user_id: Some("admin-1".into()),
            username: "admin".into(),
            role: "admin".into(),
            is_admin: true,
            movie_quota_limit: None,
            tv_quota_limit: None,
            raw_user: None,
        };
        let admin_view =
            project_role_scoped_dashboard(Some(&admin), &input, 1_734_000_900, 120).unwrap();
        assert_eq!(admin_view.role, "admin");
        assert_eq!(admin_view.items.len(), 2);
        assert_eq!(admin_view.counters.scope, "aggregate");
        assert_eq!(admin_view.counters.watch_count, 104);
        assert_eq!(admin_view.counters.request_count, 42);
        assert!(admin_view.freshness.stale);

        // Missing/unknown freshness and history watermark fail closed as stale with None preserved.
        let mut unknown_input = input.clone();
        unknown_input.status_fresh_at_epoch = None;
        unknown_input.history_watermark_epoch = None;
        let unknown_view =
            project_role_scoped_dashboard(Some(&admin), &unknown_input, 1_734_000_530, 120)
                .unwrap();
        assert!(unknown_view.freshness.stale);
        assert_eq!(unknown_view.freshness.status_fresh_at_epoch, None);
        assert_eq!(unknown_view.freshness.history_watermark_epoch, None);

        // Member with missing/blank user_id fails closed with 401 no-store.
        let blank_member = AuthPrincipal {
            kind: "session".into(),
            user_id: Some("   ".into()),
            username: "ghost".into(),
            role: "user".into(),
            is_admin: false,
            movie_quota_limit: None,
            tv_quota_limit: None,
            raw_user: None,
        };
        let blank_err =
            project_role_scoped_dashboard(Some(&blank_member), &input, 1_734_000_530, 120)
                .expect_err("member without valid user_id must be denied");
        assert_eq!(blank_err.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            blank_err
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
    }

    #[tokio::test]
    async fn p16a_dashboard_health_emits_freshness_header_while_preserving_minimal_schema() {
        let st = test_state(Arc::new(MockDashboardControl {
            status: Some(json!({ "db_journal_mode": "wal" })),
            jobs: Some(JobMetrics { active: 2, held: 0 }),
        }));
        let cache = Arc::new(WebReadCache::new());
        let resp = health(State(st), Extension(cache), Some(Extension(DashboardRead))).await;
        let freshness = resp
            .headers()
            .get(&FRESHNESS_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<i64>().ok());
        assert!(
            freshness.is_some_and(|ts| ts > 0),
            "expected positive x-monarr-freshness-epoch header"
        );
        let (status, cache_control, body) = read_json_body(resp).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache_control.as_deref(), Some("no-store"));
        assert_eq!(
            body,
            json!({
                "status": "ok",
                "service": "monarr",
                "jobs": {
                    "known": true,
                    "active": 2,
                    "held": 0
                }
            })
        );
    }
}
