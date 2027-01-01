use axum::body::Bytes;
use axum::extract::Query;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use flate2::read::GzDecoder;
use serde::Deserialize;
use std::io::Read as _;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct AssetVersionQuery {
    pub(crate) v: Option<String>,
}

pub(crate) fn serve_versioned_asset(
    headers: &HeaderMap,
    q: &AssetVersionQuery,
    gz_bytes: &'static [u8],
    content_type: &'static str,
    etag: &'static str,
) -> Response {
    let expected_v = etag.trim_matches('"');
    let cache_control = if q.v.as_deref().map(str::trim) == Some(expected_v) {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=300, must-revalidate"
    };
    serve_precompressed_asset(headers, gz_bytes, content_type, etag, cache_control)
}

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
pub(crate) const MONARR_SETTINGS_WASM_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/monarr_settings.wasm.gz"));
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
pub(crate) const MONARR_SWARM_CSS_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/monarr_swarm.css.gz"));
pub(crate) const MONARR_SWARM_JS_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/monarr_swarm.js.gz"));
pub(crate) const MONARR_SWARM_WASM_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/monarr_swarm_bg.wasm.gz"));
pub(crate) const WORLD_LAND_BIN_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/world_land.bin.gz"));
pub(crate) const WORLD_BORDERS_BIN_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/world_borders.bin.gz"));
pub(crate) const WORLD_FIBER_BIN_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/world_fiber.bin.gz"));

pub(crate) async fn player_js(headers: HeaderMap, Query(q): Query<AssetVersionQuery>) -> Response {
    serve_versioned_asset(
        &headers,
        &q,
        PLAYER_JS_GZ,
        "application/javascript; charset=utf-8",
        PLAYER_JS_ETAG,
    )
}

pub(crate) async fn reader_js(headers: HeaderMap, Query(q): Query<AssetVersionQuery>) -> Response {
    serve_versioned_asset(
        &headers,
        &q,
        READER_JS_GZ,
        "application/javascript; charset=utf-8",
        READER_JS_ETAG,
    )
}

pub(crate) async fn backlog_js(headers: HeaderMap, Query(q): Query<AssetVersionQuery>) -> Response {
    serve_versioned_asset(
        &headers,
        &q,
        BACKLOG_JS_GZ,
        "application/javascript; charset=utf-8",
        BACKLOG_JS_ETAG,
    )
}

pub(crate) async fn workflows_js(
    headers: HeaderMap,
    Query(q): Query<AssetVersionQuery>,
) -> Response {
    serve_versioned_asset(
        &headers,
        &q,
        WORKFLOWS_JS_GZ,
        "application/javascript; charset=utf-8",
        WORKFLOWS_JS_ETAG,
    )
}

pub(crate) async fn swarm_css(headers: HeaderMap, Query(q): Query<AssetVersionQuery>) -> Response {
    serve_versioned_asset(
        &headers,
        &q,
        MONARR_SWARM_CSS_GZ,
        "text/css; charset=utf-8",
        MONARR_SWARM_CSS_ETAG,
    )
}

pub(crate) async fn swarm_js(headers: HeaderMap, Query(q): Query<AssetVersionQuery>) -> Response {
    serve_versioned_asset(
        &headers,
        &q,
        MONARR_SWARM_JS_GZ,
        "application/javascript; charset=utf-8",
        MONARR_SWARM_JS_ETAG,
    )
}

pub(crate) async fn swarm_wasm(headers: HeaderMap, Query(q): Query<AssetVersionQuery>) -> Response {
    serve_versioned_asset(
        &headers,
        &q,
        MONARR_SWARM_WASM_GZ,
        "application/wasm",
        MONARR_SWARM_WASM_ETAG,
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
                "reader" => reader_js(gzip_headers, Query(AssetVersionQuery::default())).await,
                "workflows" => {
                    workflows_js(gzip_headers, Query(AssetVersionQuery::default())).await
                }
                _ => backlog_js(gzip_headers, Query(AssetVersionQuery::default())).await,
            };
            assert_eq!(gz_resp.status(), StatusCode::OK);
            assert_eq!(
                gz_resp
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("public, max-age=300, must-revalidate")
            );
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
                "reader" => reader_js(HeaderMap::new(), Query(AssetVersionQuery::default())).await,
                "workflows" => {
                    workflows_js(HeaderMap::new(), Query(AssetVersionQuery::default())).await
                }
                _ => backlog_js(HeaderMap::new(), Query(AssetVersionQuery::default())).await,
            };
            assert_eq!(plain_resp.status(), StatusCode::OK);
            assert!(plain_resp.headers().get(header::CONTENT_ENCODING).is_none());
            let plain_body = axum::body::to_bytes(plain_resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let plain_str = std::str::from_utf8(&plain_body).unwrap();
            assert!(plain_str.contains(expected_symbol));

            let versioned_q = Query(AssetVersionQuery {
                v: Some(expected_etag.trim_matches('"').to_string()),
            });
            let ver_resp = match handler_kind {
                "reader" => reader_js(HeaderMap::new(), versioned_q).await,
                "workflows" => workflows_js(HeaderMap::new(), versioned_q).await,
                _ => backlog_js(HeaderMap::new(), versioned_q).await,
            };
            assert_eq!(
                ver_resp
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("public, max-age=31536000, immutable")
            );

            let mut etag_headers = HeaderMap::new();
            etag_headers.insert(
                header::IF_NONE_MATCH,
                HeaderValue::from_str(expected_etag).unwrap(),
            );
            let not_mod = match handler_kind {
                "reader" => reader_js(etag_headers, Query(AssetVersionQuery::default())).await,
                "workflows" => {
                    workflows_js(etag_headers, Query(AssetVersionQuery::default())).await
                }
                _ => backlog_js(etag_headers, Query(AssetVersionQuery::default())).await,
            };
            assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
        }
    }

    #[tokio::test]
    async fn on_demand_swarm_assets_serve_gzip_plain_immutable_and_not_modified() {
        for (kind, expected_etag, expected_gz, expected_ct) in [
            (
                "css",
                MONARR_SWARM_CSS_ETAG,
                MONARR_SWARM_CSS_GZ,
                "text/css; charset=utf-8",
            ),
            (
                "js",
                MONARR_SWARM_JS_ETAG,
                MONARR_SWARM_JS_GZ,
                "application/javascript; charset=utf-8",
            ),
            (
                "wasm",
                MONARR_SWARM_WASM_ETAG,
                MONARR_SWARM_WASM_GZ,
                "application/wasm",
            ),
        ] {
            let mut gzip_headers = HeaderMap::new();
            gzip_headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
            let gz_resp = match kind {
                "css" => swarm_css(gzip_headers, Query(AssetVersionQuery::default())).await,
                "wasm" => swarm_wasm(gzip_headers, Query(AssetVersionQuery::default())).await,
                _ => swarm_js(gzip_headers, Query(AssetVersionQuery::default())).await,
            };
            assert_eq!(gz_resp.status(), StatusCode::OK);
            assert_eq!(
                gz_resp
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some(expected_ct)
            );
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

            let plain_resp = match kind {
                "css" => swarm_css(HeaderMap::new(), Query(AssetVersionQuery::default())).await,
                "wasm" => swarm_wasm(HeaderMap::new(), Query(AssetVersionQuery::default())).await,
                _ => swarm_js(HeaderMap::new(), Query(AssetVersionQuery::default())).await,
            };
            assert_eq!(plain_resp.status(), StatusCode::OK);
            assert!(plain_resp.headers().get(header::CONTENT_ENCODING).is_none());
            let plain_body = axum::body::to_bytes(plain_resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            if kind == "wasm" {
                assert!(plain_body.starts_with(b"\0asm"));
            } else if kind == "css" {
                let s = std::str::from_utf8(&plain_body).unwrap();
                assert!(s.contains(".swarm-shell"));
            } else {
                let s = std::str::from_utf8(&plain_body).unwrap();
                assert!(s.contains("mount_swarm"));
            }

            let ver_q = Query(AssetVersionQuery {
                v: Some(expected_etag.trim_matches('"').to_string()),
            });
            let ver_resp = match kind {
                "css" => swarm_css(HeaderMap::new(), ver_q).await,
                "wasm" => swarm_wasm(HeaderMap::new(), ver_q).await,
                _ => swarm_js(HeaderMap::new(), ver_q).await,
            };
            assert_eq!(
                ver_resp
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("public, max-age=31536000, immutable")
            );

            let mut etag_headers = HeaderMap::new();
            etag_headers.insert(
                header::IF_NONE_MATCH,
                HeaderValue::from_str(expected_etag).unwrap(),
            );
            let not_mod = match kind {
                "css" => swarm_css(etag_headers, Query(AssetVersionQuery::default())).await,
                "wasm" => swarm_wasm(etag_headers, Query(AssetVersionQuery::default())).await,
                _ => swarm_js(etag_headers, Query(AssetVersionQuery::default())).await,
            };
            assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
        }
    }

    #[tokio::test]
    async fn boot_js_decouples_split_wasm_loaders_with_weak_etag_and_sha256_fallback() {
        let plain_boot =
            crate::handlers_core::asset_monarr_boot_js(HeaderMap::new(), Query(Default::default()))
                .await;
        assert_eq!(plain_boot.status(), StatusCode::OK);
        let boot_bytes = axum::body::to_bytes(plain_boot.into_body(), 512 * 1024)
            .await
            .unwrap();
        let boot = std::str::from_utf8(&boot_bytes).unwrap();

        // Separate loaders exist for admin and settings split WASM modules.
        let admin_pos = boot
            .find("monarrLoadAdmin")
            .expect("monarrLoadAdmin defined");
        let settings_pos = boot
            .find("monarrLoadSettings")
            .expect("monarrLoadSettings defined");
        let admin_slice = &boot[admin_pos..settings_pos];
        assert!(
            admin_slice.contains("/assets/monarr-admin.wasm?v=")
                && !admin_slice.contains("/assets/monarr-settings.wasm"),
            "monarrLoadAdmin must not eagerly pull monarr-settings.wasm"
        );
        let settings_slice = &boot[settings_pos..];
        let settings_end = settings_slice
            .find("monarrLoadSwarm")
            .unwrap_or(settings_slice.len());
        assert!(
            settings_slice[..settings_end].contains("/assets/monarr-settings.wasm?v=")
                && !settings_slice[..settings_end].contains("/assets/monarr-admin.wasm"),
            "monarrLoadSettings must not pull monarr-admin.wasm"
        );

        // Integrity guardrail: weak W/ normalization, instantiateStreaming fast path, and SHA-256 fallback.
        assert!(boot.contains("/^[Ww][/]/"));
        assert!(boot.contains("instantiateStreaming"));
        assert!(boot.contains("SHA-256"));
        assert!(boot.contains("crypto"));

        // Weak ETag If-None-Match from Cloudflare/Nginx rewrites hits 304 on split WASM routes.
        for (weak_etag, is_admin_mod) in [
            (format!("W/{MONARR_ADMIN_WASM_ETAG}"), true),
            (format!("W/{MONARR_SETTINGS_WASM_ETAG}"), false),
        ] {
            let mut hdrs = HeaderMap::new();
            hdrs.insert(
                header::IF_NONE_MATCH,
                HeaderValue::from_str(&weak_etag).unwrap(),
            );
            let resp = if is_admin_mod {
                crate::handlers_core::asset_monarr_admin_wasm(hdrs, Query(Default::default())).await
            } else {
                crate::handlers_core::asset_monarr_settings_wasm(hdrs, Query(Default::default()))
                    .await
            };
            assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        }

        // Player JS includes actual_start_secs keyframe pre-roll sync.
        let plain_player = player_js(HeaderMap::new(), Query(Default::default())).await;
        assert_eq!(plain_player.status(), StatusCode::OK);
        let player_bytes = axum::body::to_bytes(plain_player.into_body(), 512 * 1024)
            .await
            .unwrap();
        let player_src = std::str::from_utf8(&player_bytes).unwrap();
        assert!(player_src.contains("actual_start_secs"));
    }
}
