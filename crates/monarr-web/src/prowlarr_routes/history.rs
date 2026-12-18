//! Prowlarr's history views share the same receipt and observation stream.
use super::*;
use axum::extract::OriginalUri;
use monarr_core::{IndexerHistoryQuery, IndexerHistoryRow};

const EVENTS: [&str; 6] = [
    "unknown",
    "releaseGrabbed",
    "indexerQuery",
    "indexerRss",
    "indexerAuth",
    "indexerInfo",
];

#[derive(Default)]
struct Filters {
    query: IndexerHistoryQuery,
    providers: Vec<i64>,
    page: Option<usize>,
}

fn event(value: &str) -> Option<i64> {
    EVENTS
        .iter()
        .position(|name| value.eq_ignore_ascii_case(name))
        .map(|i| i as i64)
        .or_else(|| {
            value
                .parse::<i64>()
                .ok()
                .filter(|v| (0..EVENTS.len() as i64).contains(v))
        })
}

pub(super) fn provider(value: &str) -> Option<i64> {
    value
        .parse::<i32>()
        .ok()
        .filter(|id| *id > 0)
        .map(i64::from)
}

fn parse(view: &str, raw: &str) -> Option<Filters> {
    let mut f = Filters::default();
    let mut seen = std::collections::HashSet::new();
    for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
        let key = key.to_ascii_lowercase();
        let value = value.trim();
        let list = view == "history"
            && matches!(
                key.as_str(),
                "eventtype" | "eventtype[]" | "indexerids" | "indexerids[]"
            );
        if value.is_empty() || (!list && !seen.insert(key.clone())) {
            return None;
        }
        match (view, key.as_str()) {
            (_, "apikey") => {}
            ("history", "page") => {
                f.page = Some(value.parse::<u32>().ok().filter(|n| *n > 0)? as usize)
            }
            ("history", "pagesize") => {
                f.query.limit = Some(
                    value
                        .parse::<usize>()
                        .ok()
                        .filter(|n| (1..=1000).contains(n))?,
                )
            }
            ("history", "sortkey") if value.eq_ignore_ascii_case("date") => {}
            ("history", "sortdirection") => {
                f.query.ascending = match value.to_ascii_lowercase().as_str() {
                    "ascending" => true,
                    "descending" => false,
                    _ => return None,
                }
            }
            ("history", "successful") => {
                f.query.successful = Some(value.to_ascii_lowercase().parse().ok()?)
            }
            ("history", "downloadid") => f.query.download_id = Some(value.to_owned()),
            ("history", "indexerids" | "indexerids[]") => {
                for id in value.split(',') {
                    f.providers.push(provider(id.trim())?);
                }
            }
            ("history", "eventtype" | "eventtype[]") => {
                for ty in value.split(',') {
                    f.query.event_types.push(event(ty.trim())?);
                }
            }
            ("indexer" | "since", "eventtype") => f.query.event_types.push(event(value)?),
            ("indexer", "indexerid") => f.providers.push(provider(value)?),
            ("indexer", "limit") => f.query.limit = Some(value.parse::<u32>().ok()? as usize),
            ("since", "date") => {
                f.query.since = Some(chrono::DateTime::parse_from_rfc3339(value).ok()?.to_utc())
            }
            _ => return None,
        }
    }
    match view {
        "history" => {
            let page = *f.page.get_or_insert(1);
            let size = *f.query.limit.get_or_insert(10);
            f.query.offset = (page - 1).checked_mul(size)?;
        }
        "since" if f.query.since.is_some() => f.query.ascending = true,
        "indexer" if !f.providers.is_empty() => {}
        _ => return None,
    }
    Some(f)
}

fn resource(row: IndexerHistoryRow) -> Value {
    let mut data = BTreeMap::new();
    if let Some(ms) = row.elapsed_ms {
        data.insert("elapsedTime", ms.to_string());
    }
    if let Some(count) = row.result_count {
        data.insert("queryResults", count.to_string());
    }
    // Old installations may have stored a URL, path or credential as a title.
    if let Some(title) = row.title.filter(|s| {
        let lower = s.to_ascii_lowercase();
        !s.contains(['/', '\\', '?', '=', '@', '#', '%', ':'])
            && !s.chars().any(char::is_control)
            && ![
                "apikey", "api_key", "password", "passkey", "secret", "token", "bearer", "redacted",
            ]
            .iter()
            .any(|k| lower.contains(k))
    }) {
        data.insert("grabTitle", title);
    }
    let download = row
        .download_id
        .filter(|id| matches!(id.len(), 32 | 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit()));
    json!({"id":row.id,"indexerId":prowlarr_stable_id(&row.indexer_id),"date":row.date,
        "downloadId":download, "successful":row.successful,
        "eventType":EVENTS.get(row.event_type as usize).unwrap_or(&"unknown"),"data":data})
}

pub(super) async fn get_history(
    State(st): State<WebAppState>,
    Extension(crate::EffectiveWebConfig(live)): Extension<crate::EffectiveWebConfig>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if prowlarr_principal(&live, &headers, q.apikey.as_deref()).is_none() {
        return prowlarr_unauth();
    }
    let view = uri.path().rsplit('/').next().unwrap_or_default();
    let Some(Filters {
        query,
        providers,
        page,
    }) = parse(view, uri.query().unwrap_or_default())
    else {
        return json_err(StatusCode::BAD_REQUEST, "invalid history filters");
    };
    let size = query.limit;
    let direction = if query.ascending {
        "ascending"
    } else {
        "descending"
    };
    let (total, rows) = match st.control.prowlarr_history(query, providers).await {
        Ok(result) => result,
        Err(e) => return monarr_err_response(&e),
    };
    let records: Vec<_> = rows.into_iter().map(resource).collect();
    if let Some(page) = page {
        Json(
            json!({"page":page,"pageSize":size,"sortKey":"date","sortDirection":direction,
          "totalRecords":total,"records":records}),
        )
        .into_response()
    } else {
        Json(records).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use chrono::Utc;
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, MonarrError, Result};
    use monarr_kernel::ControlPlane;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    #[derive(Default)]
    struct MockHistoryControl {
        calls: Mutex<Vec<(IndexerHistoryQuery, Vec<i64>)>>,
        response: Mutex<Option<(usize, Vec<IndexerHistoryRow>)>>,
    }

    #[async_trait]
    impl ControlPlane for MockHistoryControl {
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::ModuleDisabled(id))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({}))
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            Ok(patch)
        }
        async fn prowlarr_history(
            &self,
            query: IndexerHistoryQuery,
            providers: Vec<i64>,
        ) -> Result<(usize, Vec<IndexerHistoryRow>)> {
            self.calls.lock().unwrap().push((query, providers));
            Ok(self.response.lock().unwrap().clone().unwrap_or_default())
        }
    }

    fn test_app(control: Arc<MockHistoryControl>) -> Router {
        let cfg = WebConfig {
            auth_token: Some(SecretString::new("test-prowlarr-key")),
            ..Default::default()
        };
        let state = WebAppState {
            cfg: cfg.clone(),
            control,
            mcp: None,
            events: EventBus::new(16),
        };
        prowlarr_router()
            .with_state(state)
            .layer(Extension(crate::EffectiveWebConfig(cfg.into())))
    }

    async fn get_json(app: Router, uri: &str, api_key: Option<&str>) -> (StatusCode, Value) {
        let mut builder = Request::builder().method("GET").uri(uri);
        if let Some(key) = api_key {
            builder = builder.header("x-api-key", key);
        }
        let resp = app
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    #[tokio::test]
    async fn prowlarr_history_rejects_unauth_and_invalid_filters_without_calling_control() {
        let ctrl = Arc::new(MockHistoryControl::default());

        let (unauth_status, _) = get_json(
            test_app(Arc::clone(&ctrl)),
            "/prowlarr/api/v1/history",
            None,
        )
        .await;
        assert_eq!(unauth_status, StatusCode::UNAUTHORIZED);

        let invalid_uris = [
            "/prowlarr/api/v1/history?page=0",
            "/prowlarr/api/v1/history?pageSize=1001",
            "/prowlarr/api/v1/history?sortKey=title",
            "/prowlarr/api/v1/history?sortDirection=sideways",
            "/prowlarr/api/v1/history?indexerIds=0",
            "/prowlarr/api/v1/history?eventType=bogus",
            "/prowlarr/api/v1/history/since",
            "/prowlarr/api/v1/history/indexer",
            "/prowlarr/api/v1/history/indexer?indexerId=0",
        ];

        for uri in invalid_uris {
            let (status, _) =
                get_json(test_app(Arc::clone(&ctrl)), uri, Some("test-prowlarr-key")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "expected 400 for {uri}");
        }
        assert!(ctrl.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn prowlarr_history_preserves_pagination_provider_scoping_and_redacts_titles() {
        let now = Utc::now();
        let valid_hash = "a".repeat(40);
        let ctrl = Arc::new(MockHistoryControl {
            calls: Mutex::new(Vec::new()),
            response: Mutex::new(Some((
                3,
                vec![
                    IndexerHistoryRow {
                        id: 11,
                        indexer_id: "alpha".into(),
                        event_type: 1,
                        successful: true,
                        date: now,
                        download_id: Some(valid_hash.clone()),
                        title: Some("Safe.Release.1080p".into()),
                        elapsed_ms: Some(15),
                        result_count: None,
                    },
                    IndexerHistoryRow {
                        id: 12,
                        indexer_id: "alpha".into(),
                        event_type: 1,
                        successful: false,
                        date: now,
                        download_id: Some("not-a-hex-hash".into()),
                        title: Some("Title https://feed.invalid/?apikey=secret".into()),
                        elapsed_ms: None,
                        result_count: None,
                    },
                    IndexerHistoryRow {
                        id: 13,
                        indexer_id: "alpha".into(),
                        event_type: 2,
                        successful: true,
                        date: now,
                        download_id: None,
                        title: None,
                        elapsed_ms: Some(42),
                        result_count: Some(7),
                    },
                ],
            ))),
        });

        let (status, body) = get_json(
            test_app(Arc::clone(&ctrl)),
            "/prowlarr/api/v1/history?page=2&pageSize=5&sortKey=date&sortDirection=ascending&successful=true&indexerIds=10,20&eventType=releaseGrabbed,2&downloadId=deadbeef",
            Some("test-prowlarr-key"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["page"], 2);
        assert_eq!(body["pageSize"], 5);
        assert_eq!(body["sortKey"], "date");
        assert_eq!(body["sortDirection"], "ascending");
        assert_eq!(body["totalRecords"], 3);

        let calls = ctrl.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (query, providers) = &calls[0];
        assert_eq!(query.offset, 5);
        assert_eq!(query.limit, Some(5));
        assert!(query.ascending);
        assert_eq!(query.successful, Some(true));
        assert_eq!(query.event_types, vec![1, 2]);
        assert_eq!(query.download_id.as_deref(), Some("deadbeef"));
        assert_eq!(providers, &vec![10, 20]);

        let records = body["records"].as_array().unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!(records[0]["indexerId"], prowlarr_stable_id("alpha"));
        assert_eq!(records[0]["eventType"], "releaseGrabbed");
        assert_eq!(records[0]["downloadId"], valid_hash);
        assert_eq!(records[0]["data"]["grabTitle"], "Safe.Release.1080p");
        assert_eq!(records[0]["data"]["elapsedTime"], "15");

        assert!(records[1]["downloadId"].is_null());
        assert!(records[1]["data"].get("grabTitle").is_none());

        assert_eq!(records[2]["eventType"], "indexerQuery");
        assert_eq!(records[2]["data"]["elapsedTime"], "42");
        assert_eq!(records[2]["data"]["queryResults"], "7");
    }

    #[tokio::test]
    async fn prowlarr_history_since_and_indexer_views_return_arrays_with_expected_filters() {
        let ctrl = Arc::new(MockHistoryControl::default());

        let (since_status, since_body) = get_json(
            test_app(Arc::clone(&ctrl)),
            "/prowlarr/api/v1/history/since?date=2025-01-01T00:00:00Z&eventType=indexerRss",
            Some("test-prowlarr-key"),
        )
        .await;
        assert_eq!(since_status, StatusCode::OK);
        assert!(since_body.is_array());

        let (indexer_status, indexer_body) = get_json(
            test_app(Arc::clone(&ctrl)),
            "/prowlarr/api/v1/history/indexer?indexerId=7&limit=3",
            Some("test-prowlarr-key"),
        )
        .await;
        assert_eq!(indexer_status, StatusCode::OK);
        assert!(indexer_body.is_array());

        let calls = ctrl.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].0.ascending);
        assert!(calls[0].0.since.is_some());
        assert_eq!(calls[0].0.event_types, vec![3]);
        assert_eq!(calls[1].1, vec![7]);
        assert_eq!(calls[1].0.limit, Some(3));
    }
}
