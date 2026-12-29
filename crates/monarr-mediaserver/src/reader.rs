use crate::{
    build_response, extract_peer_ip, open_playback_source, playback_revision, resolve_reader_uid,
    MediaServerEngine,
};
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Extension, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use monarr_core::{MediaKind, MonarrError, ReaderValidationProof, VerifiedReaderPage};
use monarr_kernel::admission::AdmissionPermit;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::OwnedSemaphorePermit;

const MAX_PAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_PROGRESS_BODY_BYTES: usize = 16 * 1024;

pub(crate) type ReaderAccessFn = Arc<dyn Fn() -> bool + Send + Sync>;
pub(crate) type ReaderExtractFn = Arc<
    dyn Fn(std::fs::File, &str, &VerifiedReaderPage) -> monarr_core::Result<Vec<u8>> + Send + Sync,
>;

#[derive(Clone)]
pub(crate) struct ReaderPagesConfig {
    pub(crate) access: ReaderAccessFn,
    pub(crate) extract: ReaderExtractFn,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PageQuery {
    revision: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveReaderProgressRequest {
    revision: String,
    page_index: u32,
}

#[derive(Debug, Serialize)]
struct ReaderManifestPage {
    page_index: u32,
    width: u32,
    height: u32,
}

#[derive(Debug, Serialize)]
struct ReaderProgressView {
    page_index: u32,
    completed: bool,
}

#[derive(Debug, Serialize)]
struct ReaderManifestResponse {
    media_file_id: String,
    revision: String,
    page_count: u32,
    pages: Vec<ReaderManifestPage>,
    progress: Option<ReaderProgressView>,
}

#[derive(Debug, Serialize)]
struct SaveReaderProgressResponse {
    page_index: u32,
    completed: bool,
}

struct VerifiedCbzPublication {
    handle: std::fs::File,
    proof: ReaderValidationProof,
    pages: Vec<VerifiedReaderPage>,
    page_count: u32,
}

enum ReaderWorkerPermit {
    Admission { _permit: AdmissionPermit },
    Fallback { _permit: OwnedSemaphorePermit },
}

fn no_store_json<T: Serialize>(status: StatusCode, payload: &T) -> Response {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    build_response(
        Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        Body::from(body),
    )
}

fn error_response(status: StatusCode, msg: &'static str) -> Response {
    no_store_json(status, &serde_json::json!({ "error": msg }))
}

fn not_found() -> Response {
    error_response(StatusCode::NOT_FOUND, "reader publication not found")
}

fn bad_request(msg: &'static str) -> Response {
    error_response(StatusCode::BAD_REQUEST, msg)
}

fn conflict(msg: &'static str) -> Response {
    error_response(StatusCode::CONFLICT, msg)
}

fn service_unavailable() -> Response {
    let body = serde_json::to_vec(&serde_json::json!({
        "error": "reader worker capacity exceeded"
    }))
    .unwrap_or_else(|_| b"{}".to_vec());
    build_response(
        Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header(header::RETRY_AFTER, "1")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        Body::from(body),
    )
}

fn require_reader_enabled(
    srv: &MediaServerEngine,
) -> std::result::Result<&ReaderPagesConfig, Response> {
    let Some(cfg) = srv.reader_pages.as_ref() else {
        return Err(not_found());
    };
    if !(cfg.access)() {
        return Err(not_found());
    }
    Ok(cfg)
}

async fn open_verified_cbz(
    srv: &MediaServerEngine,
    id: &str,
) -> std::result::Result<VerifiedCbzPublication, Response> {
    let (entry, _path, handle) = open_playback_source(srv, id).await?;
    if playback_revision(&entry, &handle).is_none() {
        return Err(not_found());
    }

    let Ok(Some(parent)) = srv.db.get_catalog_item(&entry.catalog_item_id).await else {
        return Err(not_found());
    };
    if parent.kind.is_restricted() || !matches!(parent.kind, MediaKind::Comic | MediaKind::Manga) {
        return Err(not_found());
    }
    let is_cbz = entry
        .path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("cbz"));
    if !is_cbz {
        return Err(not_found());
    }

    let proof = match srv.db.verified_reader_pages(id).await {
        Ok(Some(proof)) => proof,
        Ok(None) => return Err(not_found()),
        Err(_) => {
            return Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "reader verification failed",
            ));
        }
    };
    if proof.validate().is_err() {
        return Err(not_found());
    }
    let Some(pages) = proof.pages.clone().filter(|p| !p.is_empty()) else {
        return Err(not_found());
    };
    let Ok(page_count) = u32::try_from(pages.len()) else {
        return Err(not_found());
    };

    Ok(VerifiedCbzPublication {
        handle,
        proof,
        pages,
        page_count,
    })
}

async fn acquire_worker_permit(
    srv: &MediaServerEngine,
) -> std::result::Result<ReaderWorkerPermit, Response> {
    if let Some(admission) = &srv.admission {
        match admission.acquire_image_decode().await {
            Ok(permit) => Ok(ReaderWorkerPermit::Admission { _permit: permit }),
            Err(MonarrError::RateLimited { .. }) => Err(service_unavailable()),
            Err(_) => Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "reader worker unavailable",
            )),
        }
    } else {
        let permit = srv
            .reader_fallback_sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| {
                error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "reader worker unavailable",
                )
            })?;
        Ok(ReaderWorkerPermit::Fallback { _permit: permit })
    }
}

fn detect_image_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else {
        "application/octet-stream"
    }
}

pub(crate) async fn manifest_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let uid = match resolve_reader_uid(&srv, &headers, extract_peer_ip(peer)) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let reader_cfg = match require_reader_enabled(&srv) {
        Ok(cfg) => cfg,
        Err(resp) => return resp,
    };
    let pub_doc = match open_verified_cbz(&srv, &id).await {
        Ok(doc) => doc,
        Err(resp) => return resp,
    };

    let progress_page = match srv
        .db
        .reader_progress(&id, &uid, &pub_doc.proof.source_sha256)
        .await
    {
        Ok(p) => p,
        Err(_) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to load reader progress",
            );
        }
    };

    if !(reader_cfg.access)() {
        return not_found();
    }

    let pages = pub_doc
        .pages
        .into_iter()
        .map(|p| ReaderManifestPage {
            page_index: p.page_index,
            width: p.width,
            height: p.height,
        })
        .collect();

    let progress = progress_page.map(|page_index| ReaderProgressView {
        page_index,
        completed: pub_doc.page_count == page_index,
    });

    no_store_json(
        StatusCode::OK,
        &ReaderManifestResponse {
            media_file_id: id,
            revision: pub_doc.proof.source_sha256,
            page_count: pub_doc.page_count,
            pages,
            progress,
        },
    )
}

pub(crate) async fn page_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath((id, page_raw)): AxumPath<(String, String)>,
    Query(query): Query<PageQuery>,
) -> Response {
    if let Err(resp) = resolve_reader_uid(&srv, &headers, extract_peer_ip(peer)) {
        return resp;
    }
    let reader_cfg = match require_reader_enabled(&srv) {
        Ok(cfg) => cfg,
        Err(resp) => return resp,
    };
    let pub_doc = match open_verified_cbz(&srv, &id).await {
        Ok(doc) => doc,
        Err(resp) => return resp,
    };

    let Some(requested_rev) = query.revision.as_deref().filter(|s| !s.trim().is_empty()) else {
        return bad_request("revision query parameter required");
    };
    if requested_rev != pub_doc.proof.source_sha256 {
        return conflict("reader revision mismatch");
    }

    let Ok(page_index) = page_raw.parse::<u32>() else {
        return not_found();
    };
    if page_index == 0 {
        return not_found();
    }
    let Some(verified_page) = pub_doc
        .pages
        .get(page_index.saturating_sub(1) as usize)
        .filter(|p| p.page_index == page_index)
        .cloned()
    else {
        return not_found();
    };

    if !(reader_cfg.access)() {
        return not_found();
    }

    let permit = match acquire_worker_permit(&srv).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let extract = Arc::clone(&reader_cfg.extract);
    let mut handle = pub_doc.handle;
    let expected_rev = pub_doc.proof.source_sha256.clone();

    let extracted = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        std::io::Seek::rewind(&mut handle)
            .map_err(|_| MonarrError::NotFound("reader source unavailable".into()))?;
        (extract)(handle, &expected_rev, &verified_page)
    })
    .await;

    let bytes = match extracted {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => return not_found(),
        Err(_) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "reader worker execution failed",
            );
        }
    };

    if bytes.is_empty() || bytes.len() > MAX_PAGE_BYTES {
        return not_found();
    }

    // Recheck access and publication revision after worker extraction completes.
    if !(reader_cfg.access)() {
        return not_found();
    }
    let post_pub = match open_verified_cbz(&srv, &id).await {
        Ok(doc) => doc,
        Err(resp) => return resp,
    };
    if post_pub.proof.source_sha256 != pub_doc.proof.source_sha256 {
        return conflict("reader revision mismatch");
    }

    let mime = detect_image_mime(&bytes);
    let len = bytes.len();
    build_response(
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header(header::CONTENT_LENGTH, len.to_string()),
        Body::from(bytes),
    )
}

pub(crate) async fn progress_handler(
    State(srv): State<MediaServerEngine>,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    let uid = match resolve_reader_uid(&srv, &headers, extract_peer_ip(peer)) {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let reader_cfg = match require_reader_enabled(&srv) {
        Ok(cfg) => cfg,
        Err(resp) => return resp,
    };
    if body.len() > MAX_PROGRESS_BODY_BYTES {
        return bad_request("reader progress payload too large");
    }
    let req: SaveReaderProgressRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => return bad_request("invalid reader progress payload"),
    };
    if req.revision.trim().is_empty() {
        return bad_request("reader revision is required");
    }
    if req.page_index == 0 {
        return bad_request("invalid reader page index");
    }

    let pub_doc = match open_verified_cbz(&srv, &id).await {
        Ok(doc) => doc,
        Err(resp) => return resp,
    };
    if req.revision != pub_doc.proof.source_sha256 {
        return conflict("stale reader revision");
    }
    if req.page_index > pub_doc.page_count {
        return bad_request("reader page index out of bounds");
    }

    if let Err(err) = srv
        .db
        .save_reader_progress(&id, &uid, &pub_doc.proof.source_sha256, req.page_index)
        .await
    {
        return match err {
            MonarrError::Policy(_) => match open_verified_cbz(&srv, &id).await {
                Ok(doc) if doc.proof.source_sha256 != req.revision => {
                    conflict("stale reader revision")
                }
                Ok(_) => conflict("reader progress rejected"),
                Err(resp) => resp,
            },
            _ => error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to save reader progress",
            ),
        };
    }

    if !(reader_cfg.access)() {
        return not_found();
    }

    let completed = pub_doc.page_count == req.page_index;
    no_store_json(
        StatusCode::OK,
        &SaveReaderProgressResponse {
            page_index: req.page_index,
            completed,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use chrono::Utc;
    use monarr_core::config::MediaServerConfig;
    use monarr_core::CatalogItem;
    use monarr_db::{Database, MediaFileEntry};
    use monarr_kernel::admission::SharedAdmissionController;
    use monarr_kernel::memory::ContainerMemoryBudget;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tempfile::tempdir;
    use tower::ServiceExt;

    fn with_loopback(mut req: Request<Body>) -> Request<Body> {
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
        req
    }

    fn sample_page(page_index: u32, fill: u8) -> VerifiedReaderPage {
        let hex: String = std::iter::repeat_n(format!("{fill:02x}"), 32).collect();
        VerifiedReaderPage {
            page_index,
            width: 800,
            height: 1200,
            encoded_sha256: hex.clone(),
            rgba_sha256: hex,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_cbz_publication(
        db: &Database,
        root: &Path,
        kind: MediaKind,
        item_id: &str,
        file_id: &str,
        filename: &str,
        bytes: &[u8],
        page_count: u32,
    ) -> (MediaFileEntry, String) {
        let item_root = root.join(item_id);
        std::fs::create_dir_all(&item_root).unwrap();
        let path = item_root.join(filename);
        std::fs::write(&path, bytes).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let mut entry = MediaFileEntry::discovered(item_id, path, &meta);
        entry.id = file_id.to_owned();

        let now = Utc::now();
        db.upsert_catalog_item(&CatalogItem {
            id: item_id.to_owned(),
            kind,
            title: format!("Title {item_id}"),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: item_root,
            status: "available".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
        db.insert_media_file(&entry).await.unwrap();

        let rev = Database::capture_media_revision(&entry).await.unwrap();
        let rev_hex = rev.sha256();
        let pages: Vec<VerifiedReaderPage> = (1..=page_count)
            .map(|idx| sample_page(idx, idx as u8))
            .collect();
        let proof = ReaderValidationProof {
            source_sha256: rev_hex.clone(),
            pages: Some(pages),
            comic_info: None,
        };
        if matches!(kind, MediaKind::Comic | MediaKind::Manga) && !kind.is_restricted() {
            let fid = entry.id.clone();
            db.with_conn(move |conn| {
                let tx = conn
                    .transaction()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Database::record_reader_pages(&tx, &fid, &proof)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        }
        (entry, rev_hex)
    }

    #[tokio::test]
    async fn reader_manifest_and_page_enforce_auth_access_and_no_store() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let (_entry, rev_hex) = seed_cbz_publication(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-1",
            "mf-comic-1",
            "issue1.cbz",
            b"PK\x03\x04dummy-cbz",
            2,
        )
        .await;

        let access_enabled = Arc::new(AtomicBool::new(true));
        let access_flag = Arc::clone(&access_enabled);
        let png_bytes = b"\x89PNG\r\n\x1a\npage-1-data".to_vec();
        let extract_bytes = png_bytes.clone();

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_allow_anonymous(true)
            .with_auth_token("shared-tok")
            .with_user_token("alice", "alice-tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .with_reader_pages(
                Arc::new(move || access_flag.load(Ordering::Acquire)),
                Arc::new(move |_file, _rev, _page| Ok(extract_bytes.clone())),
            );
        let app = srv.router();

        // Anonymous request rejected even with allow_anonymous=true.
        let anon_res = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/reader/items/mf-comic-1/manifest")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(anon_res.status(), StatusCode::UNAUTHORIZED);

        // Shared token without user identity rejected (no global/default user).
        let shared_res = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/reader/items/mf-comic-1/manifest")
                    .header("x-emby-token", "shared-tok")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(shared_res.status(), StatusCode::UNAUTHORIZED);

        // Authenticated viewer receives manifest with no-store and nosniff.
        let manifest_res = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/reader/items/mf-comic-1/manifest")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(manifest_res.status(), StatusCode::OK);
        assert_eq!(
            manifest_res.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(
            manifest_res
                .headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .unwrap(),
            "nosniff"
        );
        let manifest_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(manifest_res.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(manifest_json["media_file_id"], "mf-comic-1");
        assert_eq!(manifest_json["revision"], rev_hex);
        assert_eq!(manifest_json["page_count"], 2);
        assert_eq!(manifest_json["pages"].as_array().unwrap().len(), 2);
        assert!(manifest_json["progress"].is_null());

        // Page 1 returns verified PNG bytes with no-store & nosniff.
        let page_res = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri(format!(
                        "/reader/items/mf-comic-1/pages/1?revision={rev_hex}"
                    ))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(page_res.status(), StatusCode::OK);
        assert_eq!(
            page_res.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/png"
        );
        assert_eq!(
            page_res.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert_eq!(
            page_res
                .headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .unwrap(),
            "nosniff"
        );
        let body = axum::body::to_bytes(page_res.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], &png_bytes[..]);

        // Invalid page indices return 404.
        for bad_page in ["0", "3", "abc"] {
            let bad_res = app
                .clone()
                .oneshot(with_loopback(
                    Request::builder()
                        .uri(format!(
                            "/reader/items/mf-comic-1/pages/{bad_page}?revision={rev_hex}"
                        ))
                        .header("x-emby-token", "alice-tok")
                        .body(Body::empty())
                        .unwrap(),
                ))
                .await
                .unwrap();
            assert_eq!(bad_res.status(), StatusCode::NOT_FOUND);
        }

        // Disabling illustrated module access returns 404.
        access_enabled.store(false, Ordering::Release);
        let disabled_res = app
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/reader/items/mf-comic-1/manifest")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(disabled_res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn reader_rejects_tamper_and_stale_revision() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let (entry, rev_hex) = seed_cbz_publication(
            &db,
            dir.path(),
            MediaKind::Manga,
            "manga-1",
            "mf-manga-1",
            "ch1.cbz",
            b"PK\x03\x04original-cbz",
            2,
        )
        .await;

        let extract_calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&extract_calls);
        let srv = MediaServerEngine::new(MediaServerConfig::default(), db)
            .with_user_token("alice", "alice-tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .with_reader_pages(
                Arc::new(|| true),
                Arc::new(move |_file, _rev, _page| {
                    calls_clone.fetch_add(1, Ordering::AcqRel);
                    Ok(b"\x89PNG\r\n\x1a\nok".to_vec())
                }),
            );
        let app = srv.router();

        // Stale revision on page GET returns 409 without invoking extractor.
        let stale_rev = "0".repeat(64);
        let stale_page = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri(format!(
                        "/reader/items/mf-manga-1/pages/1?revision={stale_rev}"
                    ))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(stale_page.status(), StatusCode::CONFLICT);
        assert_eq!(extract_calls.load(Ordering::Acquire), 0);

        // Stale revision on progress POST returns 409.
        let stale_progress = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/reader/items/mf-manga-1/progress")
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(
                        r#"{{"revision":"{stale_rev}","page_index":1}}"#
                    )))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(stale_progress.status(), StatusCode::CONFLICT);

        // Unknown fields and bad page on progress POST return 400.
        let unknown_field = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/reader/items/mf-manga-1/progress")
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(
                        r#"{{"revision":"{rev_hex}","page_index":1,"extra":true}}"#
                    )))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(unknown_field.status(), StatusCode::BAD_REQUEST);

        for bad_page in [0u32, 3u32] {
            let bad_progress = app
                .clone()
                .oneshot(with_loopback(
                    Request::builder()
                        .method("POST")
                        .uri("/reader/items/mf-manga-1/progress")
                        .header("x-emby-token", "alice-tok")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(format!(
                            r#"{{"revision":"{rev_hex}","page_index":{bad_page}}}"#
                        )))
                        .unwrap(),
                ))
                .await
                .unwrap();
            assert_eq!(bad_progress.status(), StatusCode::BAD_REQUEST);
        }

        // Tamper file on disk -> manifest, page, and progress all return 404.
        std::fs::write(&entry.path, b"PK\x03\x04tampered-cbz").unwrap();

        let tampered_manifest = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/reader/items/mf-manga-1/manifest")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(tampered_manifest.status(), StatusCode::NOT_FOUND);

        let tampered_page = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri(format!(
                        "/reader/items/mf-manga-1/pages/1?revision={rev_hex}"
                    ))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(tampered_page.status(), StatusCode::NOT_FOUND);

        let tampered_progress = app
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/reader/items/mf-manga-1/progress")
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(
                        r#"{{"revision":"{rev_hex}","page_index":1}}"#
                    )))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(tampered_progress.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn reader_isolates_two_viewers_and_does_not_share_watch_seconds() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let (_entry, rev_hex) = seed_cbz_publication(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-2",
            "mf-comic-2",
            "issue2.cbz",
            b"PK\x03\x04two-viewers",
            2,
        )
        .await;

        let srv = MediaServerEngine::new(MediaServerConfig::default(), db.clone())
            .with_user_token("alice", "alice-tok")
            .with_user_token("bob", "bob-tok")
            .with_allowed_media_roots(vec![dir.path().to_path_buf()])
            .with_reader_pages(
                Arc::new(|| true),
                Arc::new(|_file, _rev, _page| Ok(b"\x89PNG\r\n\x1a\nok".to_vec())),
            );
        let app = srv.router();

        // Alice saves page 1 (not completed).
        let alice_save = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/reader/items/mf-comic-2/progress")
                    .header("x-emby-token", "alice-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(
                        r#"{{"revision":"{rev_hex}","page_index":1}}"#
                    )))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(alice_save.status(), StatusCode::OK);
        let alice_save_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(alice_save.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(alice_save_json["page_index"], 1);
        assert_eq!(alice_save_json["completed"], false);

        // Bob still sees null progress on manifest.
        let bob_manifest_before = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/reader/items/mf-comic-2/manifest")
                    .header("x-emby-token", "bob-tok")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(bob_manifest_before.status(), StatusCode::OK);
        let bob_before_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(bob_manifest_before.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(bob_before_json["progress"].is_null());

        // Bob saves page 2 (completed iff page_count == page_index).
        let bob_save = app
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .method("POST")
                    .uri("/reader/items/mf-comic-2/progress")
                    .header("x-emby-token", "bob-tok")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(
                        r#"{{"revision":"{rev_hex}","page_index":2}}"#
                    )))
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(bob_save.status(), StatusCode::OK);
        let bob_save_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(bob_save.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(bob_save_json["page_index"], 2);
        assert_eq!(bob_save_json["completed"], true);

        // Alice still sees page 1 / completed: false on her manifest.
        let alice_manifest_after = app
            .oneshot(with_loopback(
                Request::builder()
                    .uri("/reader/items/mf-comic-2/manifest")
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        let alice_after_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(alice_manifest_after.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(alice_after_json["progress"]["page_index"], 1);
        assert_eq!(alice_after_json["progress"]["completed"], false);

        // No watch_progress seconds were written for either viewer.
        assert!(db
            .get_watch_progress("mf-comic-2", "alice")
            .await
            .unwrap()
            .is_none());
        assert!(db
            .get_watch_progress("mf-comic-2", "bob")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn reader_bounds_worker_concurrency_with_shared_admission() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let (_entry, rev_hex) = seed_cbz_publication(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-3",
            "mf-comic-3",
            "issue3.cbz",
            b"PK\x03\x04admission-cbz",
            2,
        )
        .await;

        let admission = SharedAdmissionController::new(&ContainerMemoryBudget {
            limit_bytes: None,
            constrained_256m: false,
            allow_audio_sync: true,
            soft_rss_bytes: u64::MAX / 2,
            hard_rss_bytes: u64::MAX,
            heavy_slot_permits: 1,
            medium_slot_permits: 1,
        });

        let active_workers = Arc::new(AtomicUsize::new(0));
        let max_observed_workers = Arc::new(AtomicUsize::new(0));
        let active_clone = Arc::clone(&active_workers);
        let max_clone = Arc::clone(&max_observed_workers);

        let srv =
            MediaServerEngine::new_with_admission(MediaServerConfig::default(), db, admission)
                .with_user_token("alice", "alice-tok")
                .with_allowed_media_roots(vec![dir.path().to_path_buf()])
                .with_reader_pages(
                    Arc::new(|| true),
                    Arc::new(move |_file, _rev, _page| {
                        let current = active_clone.fetch_add(1, Ordering::AcqRel) + 1;
                        max_clone.fetch_max(current, Ordering::AcqRel);
                        std::thread::sleep(std::time::Duration::from_millis(40));
                        active_clone.fetch_sub(1, Ordering::AcqRel);
                        Ok(b"\x89PNG\r\n\x1a\nok".to_vec())
                    }),
                );
        let app = srv.router();

        let req1 = app.clone().oneshot(with_loopback(
            Request::builder()
                .uri(format!(
                    "/reader/items/mf-comic-3/pages/1?revision={rev_hex}"
                ))
                .header("x-emby-token", "alice-tok")
                .body(Body::empty())
                .unwrap(),
        ));
        let req2 = app.oneshot(with_loopback(
            Request::builder()
                .uri(format!(
                    "/reader/items/mf-comic-3/pages/2?revision={rev_hex}"
                ))
                .header("x-emby-token", "alice-tok")
                .body(Body::empty())
                .unwrap(),
        ));

        let (r1, r2) = tokio::join!(req1, req2);
        assert_eq!(r1.unwrap().status(), StatusCode::OK);
        assert_eq!(r2.unwrap().status(), StatusCode::OK);
        assert_eq!(max_observed_workers.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn reader_retains_worker_permit_across_request_cancellation() {
        let dir = tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let (_entry, rev_hex) = seed_cbz_publication(
            &db,
            dir.path(),
            MediaKind::Comic,
            "comic-4",
            "mf-comic-4",
            "issue4.cbz",
            b"PK\x03\x04cancel-cbz",
            2,
        )
        .await;

        let admission = SharedAdmissionController::new(&ContainerMemoryBudget {
            limit_bytes: None,
            constrained_256m: false,
            allow_audio_sync: true,
            soft_rss_bytes: u64::MAX / 2,
            hard_rss_bytes: u64::MAX,
            heavy_slot_permits: 1,
            medium_slot_permits: 1,
        });

        let active_workers = Arc::new(AtomicUsize::new(0));
        let max_observed_workers = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(AtomicBool::new(false));

        let active_clone = Arc::clone(&active_workers);
        let max_clone = Arc::clone(&max_observed_workers);
        let started_tx = Arc::clone(&started);
        let release_flag = Arc::clone(&release);

        let srv =
            MediaServerEngine::new_with_admission(MediaServerConfig::default(), db, admission)
                .with_user_token("alice", "alice-tok")
                .with_allowed_media_roots(vec![dir.path().to_path_buf()])
                .with_reader_pages(
                    Arc::new(|| true),
                    Arc::new(move |_file, _rev, _page| {
                        let current = active_clone.fetch_add(1, Ordering::AcqRel) + 1;
                        max_clone.fetch_max(current, Ordering::AcqRel);
                        if current == 1 && !release_flag.load(Ordering::Acquire) {
                            started_tx.notify_one();
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(5);
                            while !release_flag.load(Ordering::Acquire)
                                && std::time::Instant::now() < deadline
                            {
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                        }
                        active_clone.fetch_sub(1, Ordering::AcqRel);
                        Ok(b"\x89PNG\r\n\x1a\nok".to_vec())
                    }),
                );
        let app = srv.router();

        let req1_handle = tokio::spawn(
            app.clone().oneshot(with_loopback(
                Request::builder()
                    .uri(format!(
                        "/reader/items/mf-comic-4/pages/1?revision={rev_hex}"
                    ))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )),
        );
        started.notified().await;

        req1_handle.abort();
        let _ = req1_handle.await;

        for _ in 0..10 {
            tokio::task::yield_now().await;
        }

        let req2_handle = tokio::spawn(
            app.oneshot(with_loopback(
                Request::builder()
                    .uri(format!(
                        "/reader/items/mf-comic-4/pages/2?revision={rev_hex}"
                    ))
                    .header("x-emby-token", "alice-tok")
                    .body(Body::empty())
                    .unwrap(),
            )),
        );
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(active_workers.load(Ordering::Acquire), 1);
        assert_eq!(max_observed_workers.load(Ordering::Acquire), 1);

        release.store(true, Ordering::Release);
        let r2 = req2_handle.await.unwrap().unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
        assert_eq!(max_observed_workers.load(Ordering::Acquire), 1);
    }
}
