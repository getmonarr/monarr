//! `ControlPlane`-backed `QbitCompatBridge` and `/api/v1/bt/*` + `/api/v1/transfers/{id}/*`
//! parity routes (Parity 11).

use crate::qbit_compat::{QbitCategoryDto, QbitCompatBridge, QbitQueueOp};
use crate::{
    check_auth, err_status, json_control_result, json_err, parse_optional_json_body, WebAppState,
    WebReadCache,
};
use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{Extension, Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use monarr_core::{MonarrError, Result};
use monarr_kernel::ControlPlane;
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

/// Bridges `qbit_compat::router_with_bridge` directly to `ControlPlane::bt_*` methods.
#[derive(Clone)]
pub struct ControlPlaneQbitBridge {
    pub control: Arc<dyn ControlPlane>,
}

impl ControlPlaneQbitBridge {
    pub fn new(control: Arc<dyn ControlPlane>) -> Self {
        Self { control }
    }
}

#[async_trait]
impl QbitCompatBridge for ControlPlaneQbitBridge {
    async fn export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
        self.control.bt_export_torrent(info_hash).await
    }

    async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
        self.control.bt_reannounce(info_hash).await?;
        Ok(())
    }

    async fn piece_states(&self, info_hash: &str) -> Result<Vec<u8>> {
        let val = self.control.bt_piece_states(info_hash).await?;
        let arr = val
            .get("pieces")
            .and_then(Value::as_array)
            .or_else(|| val.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .into_iter()
            .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
            .collect())
    }

    async fn list_categories(&self) -> Result<Vec<QbitCategoryDto>> {
        let val = self.control.bt_list_categories().await?;
        let arr = val
            .get("categories")
            .and_then(Value::as_array)
            .or_else(|| val.as_array())
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(name) = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let save_path = item
                .get("save_path")
                .or_else(|| item.get("savePath"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let download_path = item
                .get("download_path")
                .or_else(|| item.get("downloadPath"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned);
            out.push(QbitCategoryDto {
                name: name.to_string(),
                save_path,
                download_path,
            });
        }
        Ok(out)
    }

    async fn upsert_category(&self, category: QbitCategoryDto) -> Result<()> {
        self.control
            .bt_upsert_category(
                &category.name,
                &category.save_path,
                category.download_path.as_deref(),
            )
            .await?;
        Ok(())
    }

    async fn remove_categories(&self, names: Vec<String>) -> Result<()> {
        self.control.bt_remove_categories(names).await?;
        Ok(())
    }

    async fn list_tags(&self) -> Result<Vec<String>> {
        let val = self.control.bt_list_tags().await?;
        let arr = val
            .get("tags")
            .and_then(Value::as_array)
            .or_else(|| val.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .into_iter()
            .filter_map(|v| {
                v.as_str()
                    .map(ToOwned::to_owned)
                    .or_else(|| v.get("name").and_then(Value::as_str).map(ToOwned::to_owned))
                    .or_else(|| v.get("tag").and_then(Value::as_str).map(ToOwned::to_owned))
            })
            .collect())
    }

    async fn create_tags(&self, tags: Vec<String>) -> Result<()> {
        self.control.bt_create_tags(tags).await?;
        Ok(())
    }

    async fn delete_tags(&self, tags: Vec<String>) -> Result<()> {
        self.control.bt_delete_tags(tags).await?;
        Ok(())
    }

    async fn set_queue_priority(&self, hashes: Vec<String>, op: QbitQueueOp) -> Result<()> {
        let op_str = match op {
            QbitQueueOp::Top => "top",
            QbitQueueOp::Bottom => "bottom",
            QbitQueueOp::Increase => "increase",
            QbitQueueOp::Decrease => "decrease",
        };
        for h in hashes {
            self.control.bt_set_queue_priority(&h, op_str).await?;
        }
        Ok(())
    }

    async fn rename_file(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        self.control
            .bt_rename_file(info_hash, old_path, new_path)
            .await?;
        Ok(())
    }

    async fn rename_folder(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        self.control
            .bt_rename_folder(info_hash, old_path, new_path)
            .await?;
        Ok(())
    }
}

pub fn router() -> Router<WebAppState> {
    Router::new()
        .route(
            "/api/v1/bt/categories",
            get(api_bt_categories_list).post(api_bt_category_upsert),
        )
        .route(
            "/api/v1/bt/categories/{name}",
            delete(api_bt_category_delete),
        )
        .route(
            "/api/v1/bt/tags",
            get(api_bt_tags_list).post(api_bt_tags_create),
        )
        .route("/api/v1/bt/tags/{tag}", delete(api_bt_tag_delete))
        .route(
            "/api/v1/bt/queue-prefs",
            get(api_bt_queue_prefs_get)
                .put(api_bt_queue_prefs_save)
                .post(api_bt_queue_prefs_save),
        )
        .route("/api/v1/transfers/{id}/pieces", get(api_transfer_pieces))
        .route(
            "/api/v1/transfers/{id}/file-prio",
            post(api_transfer_file_prio),
        )
        .route(
            "/api/v1/transfers/{id}/sequential",
            post(api_transfer_sequential),
        )
        .route(
            "/api/v1/transfers/{id}/first-last",
            post(api_transfer_first_last),
        )
        .route(
            "/api/v1/transfers/{id}/share-limits",
            post(api_transfer_share_limits),
        )
        .route(
            "/api/v1/transfers/{id}/reannounce",
            post(api_transfer_reannounce),
        )
        .route(
            "/api/v1/transfers/{id}/priority",
            post(api_transfer_priority),
        )
}

async fn api_bt_categories_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.bt_list_categories().await)
}

#[derive(Debug, Deserialize)]
struct UpsertCategoryReq {
    name: String,
    #[serde(default)]
    save_path: String,
    download_path: Option<String>,
}

async fn api_bt_category_upsert(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<UpsertCategoryReq>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let name = body.name.trim();
    if name.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing category 'name'");
    }
    json_control_result(
        st.control
            .bt_upsert_category(name, body.save_path.trim(), body.download_path.as_deref())
            .await,
    )
}

async fn api_bt_category_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.bt_remove_categories(vec![name]).await)
}

async fn api_bt_tags_list(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.bt_list_tags().await)
}

async fn api_bt_tags_create(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let tags: Vec<String> = if let Some(arr) = body.get("tags").and_then(Value::as_array) {
        arr.iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    } else if let Some(s) = body
        .get("tags")
        .or_else(|| body.get("tag"))
        .or_else(|| body.get("name"))
        .and_then(Value::as_str)
    {
        s.split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect()
    } else {
        Vec::new()
    };
    if tags.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "missing 'tags'");
    }
    json_control_result(st.control.bt_create_tags(tags).await)
}

async fn api_bt_tag_delete(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(tag): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.bt_delete_tags(vec![tag]).await)
}

async fn api_bt_queue_prefs_get(State(st): State<WebAppState>, headers: HeaderMap) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.bt_queue_prefs_get().await)
}

async fn api_bt_queue_prefs_save(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.bt_queue_prefs_save(body).await)
}

async fn api_transfer_pieces(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.bt_piece_states(&id).await)
}

async fn api_transfer_file_prio(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let indices: Vec<usize> = body
        .get("file_indices")
        .or_else(|| body.get("file_ids"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_u64)
                .filter_map(|n| usize::try_from(n).ok())
                .collect()
        })
        .unwrap_or_default();
    let prio = body
        .get("priority")
        .and_then(Value::as_u64)
        .and_then(|n| u8::try_from(n).ok())
        .unwrap_or(1);
    match st.control.bt_set_file_priority(&id, indices, prio).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_transfer_sequential(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.bt_toggle_sequential(&id).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_transfer_first_last(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match st.control.bt_toggle_first_last(&id).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_transfer_share_limits(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let ratio_limit = body.get("ratio_limit").and_then(Value::as_f64);
    let seed_time_mins = body
        .get("seeding_time_limit_mins")
        .or_else(|| body.get("seed_time_mins"))
        .and_then(Value::as_i64);
    match st
        .control
        .bt_set_share_limits(&id, ratio_limit, seed_time_mins)
        .await
    {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}

async fn api_transfer_reannounce(
    State(st): State<WebAppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    json_control_result(st.control.bt_reannounce(&id).await)
}

async fn api_transfer_priority(
    State(st): State<WebAppState>,
    Extension(cache): Extension<Arc<WebReadCache>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !check_auth(&st.cfg, &headers) {
        return json_err(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let payload = match parse_optional_json_body(&body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let op = payload
        .get("op")
        .or_else(|| payload.get("queue_op"))
        .and_then(Value::as_str)
        .unwrap_or("increase");
    match st.control.bt_set_queue_priority(&id, op).await {
        Ok(v) => {
            cache.invalidate_transfers().await;
            Json(v).into_response()
        }
        Err(MonarrError::Parse(msg)) => json_err(StatusCode::BAD_REQUEST, msg),
        Err(e) => json_err(err_status(&e), e.to_string()),
    }
}
