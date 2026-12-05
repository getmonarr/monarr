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
pub(crate) const MONARR_BOOT_JS_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/monarr_boot.js.gz"));
pub(crate) const GLOBE_JS_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/globe.js.gz"));
pub(crate) const WORLD_LAND_BIN_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/world_land.bin.gz"));
pub(crate) const WORLD_BORDERS_BIN_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/world_borders.bin.gz"));
pub(crate) const WORLD_FIBER_BIN_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/world_fiber.bin.gz"));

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
