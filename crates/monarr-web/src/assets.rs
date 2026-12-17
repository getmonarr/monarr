use axum::body::Bytes;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use flate2::read::GzDecoder;
use std::io::Read as _;

include!(concat!(env!("OUT_DIR"), "/ui_assets_meta.rs"));

pub(crate) const DASHBOARD_HTML_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/dashboard.html.gz"));
pub(crate) const MONARR_UI_CSS_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/monarr_ui.css.gz"));
pub(crate) const MONARR_UI_JS_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/monarr_ui.js.gz"));
pub(crate) const MONARR_UI_WASM_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/monarr_ui_bg.wasm.gz"));
pub(crate) const MONARR_ADMIN_WASM_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/monarr_admin.wasm.gz"));
pub(crate) const MONARR_BOOT_JS_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/monarr_boot.js.gz"));
const PLAYER_JS_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/player.js.gz"));
const READER_JS_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/reader.js.gz"));
const BACKLOG_JS_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/backlog.js.gz"));
pub(crate) const WORKFLOWS_JS_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/workflows.js.gz"));
pub(crate) const GLOBE_JS_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/globe.js.gz"));
pub(crate) const GEOMETRY_JS_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/monarr_globe.js.gz"));
pub(crate) const GEOMETRY_WASM_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/monarr_globe_bg.wasm.gz"));
pub(crate) const WORLD_LAND_BIN_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/world_land.bin.gz"));
pub(crate) const WORLD_BORDERS_BIN_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/world_borders.bin.gz"));
pub(crate) const WORLD_FIBER_BIN_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/world_fiber.bin.gz"));

pub(crate) async fn player_js(headers: HeaderMap) -> Response {
    serve_precompressed_asset(
        &headers,
        PLAYER_JS_GZ,
        "application/javascript; charset=utf-8",
        PLAYER_JS_ETAG,
        "public, max-age=31536000, immutable",
    )
}

pub(crate) async fn reader_js(headers: HeaderMap) -> Response {
    serve_precompressed_asset(
        &headers,
        READER_JS_GZ,
        "application/javascript; charset=utf-8",
        READER_JS_ETAG,
        "public, max-age=31536000, immutable",
    )
}

pub(crate) async fn backlog_js(headers: HeaderMap) -> Response {
    serve_precompressed_asset(
        &headers,
        BACKLOG_JS_GZ,
        "application/javascript; charset=utf-8",
        BACKLOG_JS_ETAG,
        "public, max-age=31536000, immutable",
    )
}

pub(crate) async fn workflows_js(headers: HeaderMap) -> Response {
    serve_precompressed_asset(
        &headers,
        WORKFLOWS_JS_GZ,
        "application/javascript; charset=utf-8",
        WORKFLOWS_JS_ETAG,
        "public, max-age=31536000, immutable",
    )
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|enc| {
            enc.split(',').any(|part| {
                part.split(';')
                    .next()
                    .is_some_and(|t| t.trim().eq_ignore_ascii_case("gzip"))
            })
        })
}

fn if_none_match_hits(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|val| {
            let trimmed = val.trim();
            trimmed == "*"
                || trimmed.split(',').any(|candidate| {
                    let c = candidate.trim();
                    c == etag || c.strip_prefix("W/") == Some(etag)
                })
        })
}

pub(crate) fn serve_precompressed_asset(
    headers: &HeaderMap,
    gz_bytes: &'static [u8],
    content_type: &'static str,
    etag: &'static str,
    cache_control: &'static str,
) -> Response {
    if if_none_match_hits(headers, etag) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::VARY, "Accept-Encoding"),
                (header::CACHE_CONTROL, cache_control),
            ],
        )
            .into_response();
    }

    if accepts_gzip(headers) {
        return (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, content_type),
                (header::CONTENT_ENCODING, "gzip"),
                (header::VARY, "Accept-Encoding"),
                (header::ETAG, etag),
                (header::CACHE_CONTROL, cache_control),
            ],
            Bytes::from_static(gz_bytes),
        )
            .into_response();
    }

    let mut decoder = GzDecoder::new(gz_bytes);
    let mut plain = Vec::with_capacity(gz_bytes.len().saturating_mul(3));
    if decoder.read_to_end(&mut plain).is_err() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "asset decode error").into_response();
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::VARY, "Accept-Encoding"),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, cache_control),
        ],
        Bytes::from(plain),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[tokio::test]
    async fn on_demand_reader_and_backlog_js_serve_gzip_plain_and_not_modified() {
        for (handler_kind, expected_etag, expected_gz, expected_symbol) in [
            ("reader", READER_JS_ETAG, READER_JS_GZ, "openReader"),
            ("backlog", BACKLOG_JS_ETAG, BACKLOG_JS_GZ, "openBacklog"),
            (
                "workflows",
                WORKFLOWS_JS_ETAG,
                WORKFLOWS_JS_GZ,
                "openWorkflow",
            ),
        ] {
            let mut gzip_headers = HeaderMap::new();
            gzip_headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
            let gz_resp = match handler_kind {
                "reader" => reader_js(gzip_headers).await,
                "workflows" => workflows_js(gzip_headers).await,
                _ => backlog_js(gzip_headers).await,
            };
            assert_eq!(gz_resp.status(), StatusCode::OK);
            assert_eq!(
                gz_resp
                    .headers()
                    .get(header::CONTENT_ENCODING)
                    .and_then(|v| v.to_str().ok()),
                Some("gzip")
            );
            assert_eq!(
                gz_resp
                    .headers()
                    .get(header::ETAG)
                    .and_then(|v| v.to_str().ok()),
                Some(expected_etag)
            );
            let gz_body = axum::body::to_bytes(gz_resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            assert_eq!(gz_body.as_ref(), expected_gz);

            let plain_resp = match handler_kind {
                "reader" => reader_js(HeaderMap::new()).await,
                "workflows" => workflows_js(HeaderMap::new()).await,
                _ => backlog_js(HeaderMap::new()).await,
            };
            assert_eq!(plain_resp.status(), StatusCode::OK);
            assert!(plain_resp.headers().get(header::CONTENT_ENCODING).is_none());
            let plain_body = axum::body::to_bytes(plain_resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let plain_str = std::str::from_utf8(&plain_body).unwrap();
            assert!(plain_str.contains(expected_symbol));

            let mut etag_headers = HeaderMap::new();
            etag_headers.insert(
                header::IF_NONE_MATCH,
                HeaderValue::from_str(expected_etag).unwrap(),
            );
            let not_mod = match handler_kind {
                "reader" => reader_js(etag_headers).await,
                "workflows" => workflows_js(etag_headers).await,
                _ => backlog_js(etag_headers).await,
            };
            assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
        }
    }
}
