//! Gated per-indexer Newznab/Torznab compatibility endpoints and category hierarchy.

use super::{prowlarr_principal, prowlarr_unauth, torznab_proxy_result_response};
use crate::{json_err, WebAppState};
use axum::extract::{Extension, Path as AxumPath, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use monarr_core::config::WebConfig;
use monarr_core::{prowlarr_stable_id, standard_newznab_categories};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

enum AuthOutcome {
    Ok(String),
    Unauthorized,
    BadQuery(&'static str),
}

fn xml_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn torznab_xml_error(status: StatusCode, code: u16, description: &str) -> Response {
    let safe = xml_escape(description);
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<error code=\"{code}\" description=\"{safe}\"/>"
    );
    (
        status,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        body,
    )
        .into_response()
}

fn authenticate_prowlarr_request(
    cfg: &WebConfig,
    headers: &HeaderMap,
    raw_query: &str,
) -> AuthOutcome {
    let mut query_apikeys = Vec::new();
    for (k, v) in url::form_urlencoded::parse(raw_query.as_bytes()) {
        if k.eq_ignore_ascii_case("apikey") {
            query_apikeys.push(v.into_owned());
        }
    }
    if query_apikeys.len() > 1 {
        return if prowlarr_principal(cfg, headers, None).is_some() {
            AuthOutcome::BadQuery("duplicate parameter 'apikey'")
        } else {
            AuthOutcome::Unauthorized
        };
    }
    let query_apikey = query_apikeys.pop();
    if let Some(ref qk) = query_apikey {
        // Never ignore an invalid query credential even if a header credential is also present.
        if qk.trim().is_empty()
            || prowlarr_principal(cfg, &HeaderMap::new(), Some(qk.as_str())).is_none()
        {
            return AuthOutcome::Unauthorized;
        }
    }
    let Some(principal) = prowlarr_principal(cfg, headers, query_apikey.as_deref()) else {
        return AuthOutcome::Unauthorized;
    };
    AuthOutcome::Ok(principal)
}

pub(super) async fn get_categories(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let raw = raw_query.as_deref().unwrap_or_default();
    match authenticate_prowlarr_request(cfg, &headers, raw) {
        AuthOutcome::Ok(_) => {}
        AuthOutcome::Unauthorized => return prowlarr_unauth(),
        AuthOutcome::BadQuery(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    }

    for (k, _) in url::form_urlencoded::parse(raw.as_bytes()) {
        if !k.eq_ignore_ascii_case("apikey") {
            return json_err(StatusCode::BAD_REQUEST, "unsupported query parameter");
        }
    }

    let standard_categories = standard_newznab_categories();
    let categories: Vec<Value> = standard_categories
        .iter()
        .filter(|(id, _)| id % 1000 == 0)
        .map(|&(parent_id, parent_name)| {
            let sub_categories: Vec<Value> = standard_categories
                .iter()
                .filter(|&&(sub_id, _)| sub_id != parent_id && sub_id / 1000 == parent_id / 1000)
                .map(|&(sub_id, sub_name)| {
                    json!({
                        "id": sub_id,
                        "name": sub_name,
                        "subCategories": []
                    })
                })
                .collect();
            json!({
                "id": parent_id,
                "name": parent_name,
                "subCategories": sub_categories
            })
        })
        .collect();

    Json(Value::Array(categories)).into_response()
}

fn parse_positive_numeric_id(raw: &str) -> Option<i64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<i64>().ok().filter(|&n| n > 0)
}

fn validate_param_value(key: &str, value: &str) -> std::result::Result<(), String> {
    let trimmed = value.trim();
    match key {
        "q" => Ok(()),
        "cat" => {
            if trimmed.is_empty() {
                return Err("Invalid categories".to_string());
            }
            for part in trimmed.split(',') {
                let valid = part
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .is_some_and(|n| n > 0 && !(6000..7000).contains(&n));
                if !valid {
                    return Err("Invalid categories".to_string());
                }
            }
            Ok(())
        }
        "season" | "ep" => trimmed
            .parse::<u32>()
            .map(|_| ())
            .map_err(|_| format!("Invalid integer parameter '{key}'")),
        "tvdbid" | "tmdbid" | "rid" => trimmed
            .parse::<u64>()
            .ok()
            .filter(|&n| n > 0)
            .map(|_| ())
            .ok_or_else(|| format!("Invalid positive integer parameter '{key}'")),
        "year" => trimmed
            .parse::<u16>()
            .ok()
            .filter(|&n| n > 0)
            .map(|_| ())
            .ok_or_else(|| "Invalid parameter 'year'".to_string()),
        "limit" => trimmed
            .parse::<usize>()
            .ok()
            .filter(|&n| n > 0)
            .map(|_| ())
            .ok_or_else(|| "Invalid positive integer parameter 'limit'".to_string()),
        "offset" => trimmed
            .parse::<usize>()
            .map(|_| ())
            .map_err(|_| "Invalid integer parameter 'offset'".to_string()),
        "extended" => trimmed
            .parse::<u8>()
            .ok()
            .filter(|&n| n <= 1)
            .map(|_| ())
            .ok_or_else(|| "Invalid parameter 'extended'".to_string()),
        "imdbid" => {
            let digits = trimmed.strip_prefix("tt").unwrap_or(trimmed);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err("Invalid parameter 'imdbid'".to_string());
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn parse_newznab_query(
    raw: &str,
) -> std::result::Result<(bool, BTreeMap<String, String>), Response> {
    let mut seen = HashSet::new();
    let mut parsed = BTreeMap::new();
    for (k, v) in url::form_urlencoded::parse(raw.as_bytes()) {
        let lower = k.to_ascii_lowercase();
        if !seen.insert(lower.clone()) {
            return Err(torznab_xml_error(
                StatusCode::BAD_REQUEST,
                201,
                "Duplicate query parameter",
            ));
        }
        parsed.insert(lower, v.into_owned());
    }

    let Some(func) = parsed
        .get("t")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    else {
        return Err(torznab_xml_error(
            StatusCode::BAD_REQUEST,
            200,
            "Missing required parameter 't'",
        ));
    };

    let is_caps = match func.as_str() {
        "caps" => true,
        "search" | "tvsearch" | "movie" | "music" | "book" => false,
        _ => {
            return Err(torznab_xml_error(
                StatusCode::BAD_REQUEST,
                202,
                "Unsupported Torznab function",
            ));
        }
    };

    for (k, v) in &parsed {
        let allowed = if is_caps {
            matches!(k.as_str(), "t" | "apikey" | "extended")
        } else {
            matches!(
                k.as_str(),
                "t" | "q"
                    | "cat"
                    | "season"
                    | "ep"
                    | "tvdbid"
                    | "tmdbid"
                    | "imdbid"
                    | "rid"
                    | "year"
                    | "limit"
                    | "offset"
                    | "extended"
                    | "apikey"
            )
        };
        if !allowed {
            return Err(torznab_xml_error(
                StatusCode::BAD_REQUEST,
                201,
                "Unsupported query parameter",
            ));
        }
        if let Err(msg) = validate_param_value(k, v) {
            return Err(torznab_xml_error(StatusCode::BAD_REQUEST, 201, &msg));
        }
    }

    Ok((is_caps, parsed))
}

pub(super) async fn get_newznab(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let cfg = live
        .as_ref()
        .map(|Extension(c)| c.0.as_ref())
        .unwrap_or(&st.cfg);
    let raw = raw_query.as_deref().unwrap_or_default();
    let principal = match authenticate_prowlarr_request(cfg, &headers, raw) {
        AuthOutcome::Ok(principal) => principal,
        AuthOutcome::Unauthorized => return prowlarr_unauth(),
        AuthOutcome::BadQuery(msg) => return torznab_xml_error(StatusCode::BAD_REQUEST, 201, msg),
    };

    let Some(numeric_id) = parse_positive_numeric_id(&id) else {
        return torznab_xml_error(
            StatusCode::BAD_REQUEST,
            201,
            "Invalid indexer ID: positive integer required",
        );
    };

    let (is_caps, mut params) = match parse_newznab_query(raw) {
        Ok(res) => res,
        Err(resp) => return resp,
    };

    if !is_caps && !cfg.enable_torznab_proxy {
        return torznab_xml_error(
            StatusCode::FORBIDDEN,
            203,
            "Torznab download proxy is disabled; search links would be unusable",
        );
    }

    let list_raw = match st.control.list_indexers().await {
        Ok(v) => v,
        Err(e) => return torznab_proxy_result_response(Err(e)),
    };
    let Some(arr) = list_raw
        .get("indexers")
        .and_then(Value::as_array)
        .or_else(|| list_raw.as_array())
    else {
        return torznab_xml_error(StatusCode::NOT_FOUND, 203, "Unknown indexer");
    };

    let mut matches = arr.iter().filter(|ix| {
        ix.get("id")
            .and_then(Value::as_str)
            .is_some_and(|mid| prowlarr_stable_id(mid) == numeric_id)
    });
    let Some(matched) = matches.next() else {
        return torznab_xml_error(StatusCode::NOT_FOUND, 203, "Unknown indexer");
    };
    if matches.next().is_some() {
        return torznab_xml_error(StatusCode::CONFLICT, 203, "Ambiguous indexer ID");
    }
    if matched.get("enabled").and_then(Value::as_bool) == Some(false) {
        return torznab_xml_error(StatusCode::NOT_FOUND, 203, "Indexer is disabled");
    }
    let Some(provider_id) = matched.get("id").and_then(Value::as_str) else {
        return torznab_xml_error(StatusCode::NOT_FOUND, 203, "Unknown indexer");
    };
    if provider_id.trim().is_empty()
        || provider_id.eq_ignore_ascii_case("all")
        || provider_id.contains(':')
    {
        return torznab_xml_error(StatusCode::CONFLICT, 203, "Invalid provider identity");
    }

    params.remove("apikey");

    torznab_proxy_result_response(
        st.control
            .torznab_proxy_request_scoped(Some(provider_id), params, Some(&principal))
            .await,
    )
}

#[cfg(test)]
mod tests {
    use super::super::prowlarr_router;
    use super::*;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use axum::Router;
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, MonarrError, Result, SecretString};
    use monarr_kernel::ControlPlane;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    type NewznabTorznabCall = (Option<String>, BTreeMap<String, String>, Option<String>);

    #[derive(Default)]
    struct MockNewznabControl {
        list_calls: AtomicUsize,
        indexers: Mutex<Value>,
        torznab_calls: Mutex<Vec<NewznabTorznabCall>>,
        torznab_result: Mutex<Option<Result<Value>>>,
    }

    impl MockNewznabControl {
        fn with_indexers(indexers: Value) -> Arc<Self> {
            Arc::new(Self {
                indexers: Mutex::new(indexers),
                ..Default::default()
            })
        }
    }

    #[async_trait]
    impl ControlPlane for MockNewznabControl {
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
        async fn list_indexers(&self) -> Result<Value> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.indexers.lock().unwrap().clone())
        }
        async fn torznab_proxy_request_scoped(
            &self,
            indexer_id: Option<&str>,
            query_params: BTreeMap<String, String>,
            principal: Option<&str>,
        ) -> Result<Value> {
            self.torznab_calls.lock().unwrap().push((
                indexer_id.map(str::to_owned),
                query_params.clone(),
                principal.map(str::to_owned),
            ));
            if let Some(res) = self.torznab_result.lock().unwrap().take() {
                return res;
            }
            let body = if query_params.get("t").map(String::as_str) == Some("caps") {
                "<caps><server title=\"Mock\"/></caps>"
            } else {
                "<rss version=\"2.0\"/>"
            };
            Ok(json!({
                "status_code": 200,
                "content_type": "application/xml; charset=utf-8",
                "body": body
            }))
        }
    }

    fn newznab_test_app(cfg: WebConfig, control: Arc<MockNewznabControl>) -> Router {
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

    fn base_cfg(enable_torznab_proxy: bool) -> WebConfig {
        WebConfig {
            auth_token: Some(SecretString::new("test-prowlarr-key")),
            enable_torznab_proxy,
            ..Default::default()
        }
    }

    async fn read_body(resp: Response) -> (StatusCode, String) {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn newznab_auth_rejects_missing_wrong_query_and_unconfigured_token() {
        let ctrl = MockNewznabControl::with_indexers(json!([
            { "id": "idx1", "name": "Mock", "enabled": true }
        ]));
        let id = prowlarr_stable_id("idx1");

        // Missing auth -> 401 on both endpoints.
        for uri in [
            "/prowlarr/api/v1/indexer/categories".to_string(),
            format!("/prowlarr/api/v1/indexer/{id}/newznab?t=caps"),
        ] {
            let resp = newznab_test_app(base_cfg(true), Arc::clone(&ctrl))
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        // Wrong query apikey even with valid x-api-key header -> 401 (no query credential bypass).
        for uri in [
            "/prowlarr/api/v1/indexer/categories?apikey=wrong".to_string(),
            format!("/prowlarr/api/v1/indexer/{id}/newznab?t=caps&apikey=wrong"),
        ] {
            let resp = newznab_test_app(base_cfg(true), Arc::clone(&ctrl))
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("x-api-key", "test-prowlarr-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        // Unconfigured auth_token even with auth_bypass_local_lan=true -> 401 fail closed.
        let open_cfg = WebConfig {
            auth_token: None,
            auth_bypass_local_lan: true,
            ..Default::default()
        };
        let resp = newznab_test_app(open_cfg, Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri(format!("/prowlarr/api/v1/indexer/{id}/newznab?t=caps"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), 0);
        assert!(ctrl.torznab_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn newznab_categories_returns_standard_hierarchy_and_rejects_extra_params() {
        let ctrl = MockNewznabControl::with_indexers(json!([]));
        let app = newznab_test_app(base_cfg(false), Arc::clone(&ctrl));

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/api/v1/indexer/categories")
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = read_body(resp).await;
        assert_eq!(status, StatusCode::OK);
        let cats: Vec<Value> = serde_json::from_str(&body).unwrap();
        let movies = cats.iter().find(|c| c["id"] == 2000).unwrap();
        assert_eq!(movies["name"], "Movies");
        let movie_subs = movies["subCategories"].as_array().unwrap();
        assert!(movie_subs.iter().any(|s| s["id"] == 2045
            && s["name"] == "Movies/UHD"
            && s["subCategories"] == json!([])));

        // Unsupported query param on /categories -> 400.
        let bad_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/api/v1/indexer/categories?foo=bar")
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);

        // Mutation method rejected -> 405.
        let post_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/prowlarr/api/v1/indexer/categories")
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn newznab_caps_works_when_torznab_proxy_disabled_and_search_is_rejected() {
        let ctrl = MockNewznabControl::with_indexers(json!([
            { "id": "idx1", "name": "Mock", "enabled": true }
        ]));
        let id = prowlarr_stable_id("idx1");

        // Disabled torznab download gate: caps succeeds, search returns 403 without calling proxy.
        let disabled_app = newznab_test_app(base_cfg(false), Arc::clone(&ctrl));
        let (caps_status, caps_body) = read_body(
            disabled_app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/prowlarr/api/v1/indexer/{id}/newznab?t=caps"))
                        .header("x-api-key", "test-prowlarr-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(caps_status, StatusCode::OK);
        assert!(caps_body.contains("<caps>"));

        let (search_status, search_body) = read_body(
            disabled_app
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/prowlarr/api/v1/indexer/{id}/newznab?t=search&q=dune"
                        ))
                        .header("x-api-key", "test-prowlarr-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(search_status, StatusCode::FORBIDDEN);
        assert!(search_body.contains("code=\"203\""));
        assert_eq!(ctrl.torznab_calls.lock().unwrap().len(), 1);

        // Enabled torznab download gate: scoped search forwards params & strips auth_token if torznab_api_key differs.
        let separate_key_cfg = WebConfig {
            torznab_api_key: Some(SecretString::new("separate-torznab-key")),
            ..base_cfg(true)
        };
        let enabled_app = newznab_test_app(separate_key_cfg, Arc::clone(&ctrl));
        let (ok_status, _) = read_body(
            enabled_app
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/prowlarr/api/v1/indexer/{id}/newznab?t=tvsearch&q=dune&cat=5000,5040&tvdbid=123&season=1&ep=2&limit=25&offset=5&apikey=test-prowlarr-key"
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(ok_status, StatusCode::OK);
        let calls = ctrl.torznab_calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].0.as_deref(), Some("idx1"));
        assert_eq!(calls[1].1.get("q").map(String::as_str), Some("dune"));
        assert_eq!(calls[1].1.get("cat").map(String::as_str), Some("5000,5040"));
        assert_eq!(calls[1].1.get("tvdbid").map(String::as_str), Some("123"));
        assert_eq!(calls[1].1.get("season").map(String::as_str), Some("1"));
        assert_eq!(calls[1].1.get("ep").map(String::as_str), Some("2"));
        assert_eq!(calls[1].1.get("limit").map(String::as_str), Some("25"));
        assert_eq!(calls[1].1.get("offset").map(String::as_str), Some("5"));
        assert!(!calls[1].1.contains_key("apikey"));
        assert!(calls[1].2.is_some());
    }

    #[tokio::test]
    async fn newznab_rejects_invalid_ambiguous_unknown_and_disabled_ids() {
        let ctrl = MockNewznabControl::with_indexers(json!([
            { "id": "idx1", "name": "Enabled", "enabled": true },
            { "id": "idx_off", "name": "Disabled", "enabled": false }
        ]));
        let app = newznab_test_app(base_cfg(true), Arc::clone(&ctrl));

        for bad_id in ["all", "ALL", "tag:private", "0", "-1", "+1", "idx1", "abc"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/prowlarr/api/v1/indexer/{bad_id}/newznab?t=caps"))
                        .header("x-api-key", "test-prowlarr-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "id={bad_id}");
        }
        assert_eq!(ctrl.list_calls.load(Ordering::SeqCst), 0);

        // Unknown positive numeric ID -> 404.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/prowlarr/api/v1/indexer/999999/newznab?t=caps")
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Disabled provider -> 404.
        let disabled_id = prowlarr_stable_id("idx_off");
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/prowlarr/api/v1/indexer/{disabled_id}/newznab?t=caps"
                    ))
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Ambiguous duplicate ID -> 409.
        let dup_ctrl = MockNewznabControl::with_indexers(json!([
            { "id": "idx1", "name": "One", "enabled": true },
            { "id": "idx1", "name": "Two", "enabled": true }
        ]));
        let dup_id = prowlarr_stable_id("idx1");
        let resp = newznab_test_app(base_cfg(true), Arc::clone(&dup_ctrl))
            .oneshot(
                Request::builder()
                    .uri(format!("/prowlarr/api/v1/indexer/{dup_id}/newznab?t=caps"))
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(dup_ctrl.torznab_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn newznab_rejects_unsupported_filters_invalid_values_and_duplicate_params() {
        let ctrl = MockNewznabControl::with_indexers(json!([
            { "id": "idx1", "name": "Enabled", "enabled": true }
        ]));
        let id = prowlarr_stable_id("idx1");
        let app = newznab_test_app(base_cfg(true), Arc::clone(&ctrl));

        let bad_queries = [
            "q=dune",
            "t=invalid",
            "t=caps&q=dune",
            "t=search&genre=scifi",
            "t=search&walkId=w1",
            "t=search&indexerIds=1",
            "t=search&q=a&q=b",
            "t=search&q=a&Q=b",
            "t=search&cat=2000&cat=5000",
            "t=search&cat=6000",
            "t=search&cat=abc",
            "t=search&limit=0",
            "t=search&tvdbid=0",
            "t=search&imdbid=bad",
        ];

        for qs in bad_queries {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/prowlarr/api/v1/indexer/{id}/newznab?{qs}"))
                        .header("x-api-key", "test-prowlarr-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "qs={qs}");
        }
        assert!(ctrl.torznab_calls.lock().unwrap().is_empty());

        // Mutation method rejected -> 405.
        let post_resp = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/prowlarr/api/v1/indexer/{id}/newznab?t=caps"))
                    .header("x-api-key", "test-prowlarr-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test]
    async fn newznab_strips_query_apikey_without_separate_key_and_avoids_error_reflection() {
        let ctrl = MockNewznabControl::with_indexers(json!([
            { "id": "idx1", "name": "Enabled", "enabled": true }
        ]));
        let id = prowlarr_stable_id("idx1");

        // Query-only auth with no dedicated torznab_api_key must still strip apikey.
        let no_torznab_key_app = newznab_test_app(base_cfg(true), Arc::clone(&ctrl));
        let (status, _) = read_body(
            no_torznab_key_app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/prowlarr/api/v1/indexer/{id}/newznab?t=search&q=dune&apikey=test-prowlarr-key"
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Query-only auth with identical torznab_api_key must still strip apikey.
        let identical_key_cfg = WebConfig {
            torznab_api_key: Some(SecretString::new("test-prowlarr-key")),
            ..base_cfg(true)
        };
        let identical_key_app = newznab_test_app(identical_key_cfg, Arc::clone(&ctrl));
        let (status, _) = read_body(
            identical_key_app
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/prowlarr/api/v1/indexer/{id}/newznab?t=search&q=dune&apikey=test-prowlarr-key"
                        ))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        {
            let calls = ctrl.torznab_calls.lock().unwrap();
            assert_eq!(calls.len(), 2);
            for call in calls.iter() {
                assert_eq!(call.0.as_deref(), Some("idx1"));
                assert!(!call.1.contains_key("apikey"));
                assert!(call.2.is_some());
            }
        }

        // Error responses must not reflect malformed `t` or unknown query parameter names.
        let (fn_status, fn_body) = read_body(
            no_torznab_key_app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/prowlarr/api/v1/indexer/{id}/newznab?t=secret-bad-fn"
                        ))
                        .header("x-api-key", "test-prowlarr-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(fn_status, StatusCode::BAD_REQUEST);
        assert!(fn_body.contains("code=\"202\""));
        assert!(!fn_body.contains("secret-bad-fn"));

        let (param_status, param_body) = read_body(
            no_torznab_key_app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/prowlarr/api/v1/indexer/{id}/newznab?t=search&secret_unknown_param=1"
                        ))
                        .header("x-api-key", "test-prowlarr-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(param_status, StatusCode::BAD_REQUEST);
        assert!(param_body.contains("code=\"201\""));
        assert!(!param_body.contains("secret_unknown_param"));

        let (dup_status, dup_body) = read_body(
            no_torznab_key_app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/prowlarr/api/v1/indexer/{id}/newznab?t=search&secret_dup_param=1&secret_dup_param=2"
                        ))
                        .header("x-api-key", "test-prowlarr-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(dup_status, StatusCode::BAD_REQUEST);
        assert!(dup_body.contains("code=\"201\""));
        assert!(!dup_body.contains("secret_dup_param"));

        let (cat_status, cat_body) = read_body(
            no_torznab_key_app
                .oneshot(
                    Request::builder()
                        .uri("/prowlarr/api/v1/indexer/categories?secret_cat_param=1")
                        .header("x-api-key", "test-prowlarr-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(cat_status, StatusCode::BAD_REQUEST);
        assert!(!cat_body.contains("secret_cat_param"));
    }
}
