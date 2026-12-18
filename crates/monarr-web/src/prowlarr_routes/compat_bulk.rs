//! Prowlarr v1 direct indexer download, bulk/test/action parity endpoints,
//! custom filters CRUD, command cancellation, and scheduled system tasks.

use super::*;
use axum::extract::RawQuery;
use base64::Engine;
use monarr_core::config::WebConfig;
use monarr_kernel::http::{
    read_bounded_bytes, validate_http_url_with_policy, HttpClientPool, IpScopePolicy,
};
use std::time::{Duration, Instant};
use url::Url;

const MAX_PROWLARR_DOWNLOAD_BYTES: usize = 8 * 1024 * 1024;
const MAX_PROWLARR_REDIRECT_HOPS: usize = 3;
const PROWLARR_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BULK_INDEXER_IDS: usize = 100;

// ---------------------------------------------------------------------------
// Shared auth & validation helpers
// ---------------------------------------------------------------------------

enum DownloadAuthOutcome {
    Ok(String),
    Unauthorized,
    BadQuery(&'static str),
}

fn authenticate_prowlarr_raw_query(
    cfg: &WebConfig,
    headers: &HeaderMap,
    raw_query: &str,
) -> DownloadAuthOutcome {
    let mut query_apikeys = Vec::new();
    for (k, v) in url::form_urlencoded::parse(raw_query.as_bytes()) {
        if k.eq_ignore_ascii_case("apikey") {
            query_apikeys.push(v.into_owned());
        }
    }
    if query_apikeys.len() > 1 {
        return if prowlarr_principal(cfg, headers, None).is_some() {
            DownloadAuthOutcome::BadQuery("duplicate parameter 'apikey'")
        } else {
            DownloadAuthOutcome::Unauthorized
        };
    }
    let query_apikey = query_apikeys.pop();
    if let Some(ref qk) = query_apikey {
        if qk.trim().is_empty()
            || prowlarr_principal(cfg, &HeaderMap::new(), Some(qk.as_str())).is_none()
        {
            return DownloadAuthOutcome::Unauthorized;
        }
    }
    match prowlarr_principal(cfg, headers, query_apikey.as_deref()) {
        Some(principal) => DownloadAuthOutcome::Ok(principal),
        None => DownloadAuthOutcome::Unauthorized,
    }
}

fn prowlarr_principal_for_request(
    st: &WebAppState,
    live: Option<&Extension<crate::EffectiveWebConfig>>,
    headers: &HeaderMap,
    query_apikey: Option<&str>,
) -> Option<String> {
    let cfg = live.map(|Extension(c)| c.0.as_ref()).unwrap_or(&st.cfg);
    if query_apikey.is_some_and(|qk| prowlarr_principal(cfg, &HeaderMap::new(), Some(qk)).is_none())
    {
        return None;
    }
    prowlarr_principal(cfg, headers, query_apikey)
}

pub(super) fn extract_indexers_array(raw: &Value) -> Vec<Value> {
    raw.get("indexers")
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .cloned()
        .unwrap_or_default()
}

fn validation_failure(property: &str, message: impl Into<String>) -> Value {
    json!({
        "propertyName": property,
        "errorMessage": redact_url_secrets(&message.into()),
        "severity": "error"
    })
}

fn field_value<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
    body.get("fields")
        .and_then(Value::as_array)
        .and_then(|fields| {
            fields.iter().find_map(|f| {
                f.get("name")
                    .and_then(Value::as_str)
                    .filter(|n| n.eq_ignore_ascii_case(name))
                    .and_then(|_| f.get("value"))
            })
        })
        .or_else(|| body.get(name))
}

fn host_port_key(url: &Url) -> Option<(String, u16)> {
    let host = url
        .host_str()?
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some((host, url.port_or_known_default().unwrap_or(0)))
}

fn sanitize_hint_filename(hint: Option<&str>, fallback: &str, content_type: &str) -> String {
    let is_nzb = content_type
        .split(';')
        .next()
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/x-nzb"));
    let ext = if is_nzb { ".nzb" } else { ".torrent" };
    let candidate = hint
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback);
    let safe: String = candidate
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let trimmed = safe.trim_matches('.');
    if trimmed.is_empty() {
        return format!("release{ext}");
    }
    let lowered = trimmed.to_ascii_lowercase();
    if lowered.ends_with(".torrent") || lowered.ends_with(".nzb") {
        let stem = trimmed
            .rsplit_once('.')
            .map(|(s, _)| s)
            .unwrap_or(trimmed)
            .trim_matches('.');
        if stem.is_empty() {
            format!("release{ext}")
        } else {
            format!("{stem}{ext}")
        }
    } else {
        format!("{trimmed}{ext}")
    }
}

fn is_valid_file_hint(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 255
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && !trimmed.contains("..")
        && !trimmed.chars().any(char::is_control)
}

fn looks_like_html_or_challenge(bytes: &[u8]) -> bool {
    let sample = String::from_utf8_lossy(&bytes[..bytes.len().min(2048)]);
    let trimmed = sample.trim_start().to_ascii_lowercase();
    trimmed.starts_with("<!doctype")
        || trimmed.starts_with("<html")
        || trimmed.starts_with("<head")
        || trimmed.starts_with("<script")
        || trimmed.contains("just a moment...")
        || trimmed.contains("cf_chl_opt")
}

fn validate_binary_release_payload(bytes: &[u8]) -> std::result::Result<bool, &'static str> {
    if bytes.is_empty() {
        return Err("downloaded payload is empty");
    }
    if looks_like_html_or_challenge(bytes) {
        return Err("upstream returned HTML interstitial instead of torrent/NZB payload");
    }
    if bytes.first() == Some(&b'd')
        && bytes.get(1).is_some_and(u8::is_ascii_digit)
        && bytes.last() == Some(&b'e')
    {
        return Ok(true);
    }
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    let mut trimmed = text.trim_start();
    while trimmed.starts_with("<?") || trimmed.starts_with("<!") {
        if let Some(end) = trimmed.find('>') {
            trimmed = trimmed[end + 1..].trim_start();
        } else {
            break;
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("<nzb")
        && lower
            .as_bytes()
            .get(4)
            .is_some_and(|b| matches!(b, b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n'))
    {
        return Ok(false);
    }
    Err("downloaded payload is neither a bencoded torrent nor an NZB document")
}

fn has_uri_scheme(s: &str) -> bool {
    if s.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, _)) = s.split_once("://") else {
        return false;
    };
    let bytes = scheme.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_alphabetic()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn decode_prowlarr_link_param(raw: &str) -> String {
    let trimmed = raw.trim();
    if has_uri_scheme(trimmed)
        || trimmed.starts_with('/')
        || trimmed
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
        || (trimmed.len() == 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return trimmed.to_string();
    }
    for engine in [
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        &base64::engine::general_purpose::URL_SAFE,
        &base64::engine::general_purpose::STANDARD_NO_PAD,
        &base64::engine::general_purpose::STANDARD,
    ] {
        if let Ok(decoded) = engine.decode(trimmed) {
            if let Ok(text) = String::from_utf8(decoded) {
                let candidate = text.trim();
                if has_uri_scheme(candidate)
                    || candidate.starts_with('/')
                    || candidate
                        .get(..7)
                        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
                {
                    return candidate.to_string();
                }
            }
        }
    }
    trimmed.to_string()
}

fn parse_content_disposition_filename(header_val: Option<&str>) -> Option<String> {
    let raw = header_val?;
    for part in raw.split(';') {
        let trimmed = part.trim();
        if let Some(rest) = trimmed
            .strip_prefix("filename=")
            .or_else(|| trimmed.strip_prefix("FILENAME="))
        {
            let cleaned = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

fn path_segment_matches_indexer(segment: &str, raw_id: &str, resolved_id: &str) -> bool {
    let seg = segment.trim();
    seg.eq_ignore_ascii_case(resolved_id)
        || seg.eq_ignore_ascii_case(raw_id.trim())
        || seg
            .parse::<i64>()
            .ok()
            .is_some_and(|n| n > 0 && prowlarr_stable_id(resolved_id) == n)
}

// ---------------------------------------------------------------------------
// 1. GET /prowlarr/api/v1/indexer/{id}/download
// ---------------------------------------------------------------------------

pub(super) async fn prowlarr_indexer_download(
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
    let raw_q = raw_query.as_deref().unwrap_or_default();
    let principal = match authenticate_prowlarr_raw_query(cfg, &headers, raw_q) {
        DownloadAuthOutcome::Ok(p) => p,
        DownloadAuthOutcome::Unauthorized => return prowlarr_unauth(),
        DownloadAuthOutcome::BadQuery(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };

    let mut link_param: Option<String> = None;
    let mut file_param: Option<String> = None;
    let mut guid_param: Option<String> = None;
    let mut token_param: Option<String> = None;
    for (k, v) in url::form_urlencoded::parse(raw_q.as_bytes()) {
        match k.to_ascii_lowercase().as_str() {
            "apikey" => {}
            "link" => {
                if link_param.is_some() {
                    return json_err(StatusCode::BAD_REQUEST, "duplicate parameter 'link'");
                }
                link_param = Some(v.into_owned());
            }
            "file" => {
                if file_param.is_some() {
                    return json_err(StatusCode::BAD_REQUEST, "duplicate parameter 'file'");
                }
                file_param = Some(v.into_owned());
            }
            "guid" => {
                if guid_param.is_some() {
                    return json_err(StatusCode::BAD_REQUEST, "duplicate parameter 'guid'");
                }
                guid_param = Some(v.into_owned());
            }
            "token" => {
                if token_param.is_some() {
                    return json_err(StatusCode::BAD_REQUEST, "duplicate parameter 'token'");
                }
                token_param = Some(v.into_owned());
            }
            _ => return json_err(StatusCode::BAD_REQUEST, "unsupported query parameter"),
        }
    }

    if file_param
        .as_deref()
        .is_some_and(|f| !is_valid_file_hint(f))
    {
        return json_err(StatusCode::BAD_REQUEST, "invalid file parameter");
    }

    let raw_indexers = match st.control.list_indexers().await {
        Ok(v) => v,
        Err(e) => return monarr_err_response(&e),
    };
    let Some(resolved_id) = unique_prowlarr_id(&raw_indexers, &id) else {
        return json_err(StatusCode::NOT_FOUND, "unknown indexer");
    };
    let owner_ix = extract_indexers_array(&raw_indexers)
        .into_iter()
        .find(|ix| ix.get("id").and_then(Value::as_str) == Some(resolved_id.as_str()));
    if owner_ix
        .as_ref()
        .and_then(|ix| ix.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return json_err(StatusCode::NOT_FOUND, "indexer is disabled");
    }

    let started = Instant::now();

    // Path A: explicit opaque `guid`
    if let Some(guid) = guid_param
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return match st
            .control
            .prowlarr_download(&principal, &resolved_id, guid)
            .await
        {
            Ok((bytes, mime, filename)) => {
                let final_name = sanitize_hint_filename(file_param.as_deref(), &filename, &mime);
                tracing::info!(
                    target: "monarr::prowlarr_download",
                    indexer = %resolved_id,
                    via = "guid",
                    bytes = bytes.len(),
                    mime = %mime,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "prowlarr indexer download served"
                );
                attachment_response(bytes, mime, final_name)
            }
            Err(e) => {
                tracing::warn!(
                    target: "monarr::prowlarr_download",
                    indexer = %resolved_id,
                    via = "guid",
                    status = err_status(&e).as_u16(),
                    "prowlarr indexer download failed"
                );
                json_err(err_status(&e), "release unavailable")
            }
        };
    }

    // Path B: explicit opaque Torznab `token`
    if let Some(token) = token_param
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return match st
            .control
            .torznab_download_request(&resolved_id, token)
            .await
        {
            Ok((bytes, mime, filename)) => {
                let final_name = sanitize_hint_filename(file_param.as_deref(), &filename, &mime);
                tracing::info!(
                    target: "monarr::prowlarr_download",
                    indexer = %resolved_id,
                    via = "token",
                    bytes = bytes.len(),
                    mime = %mime,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "prowlarr indexer download served"
                );
                attachment_response(bytes, mime, final_name)
            }
            Err(e) => {
                tracing::warn!(
                    target: "monarr::prowlarr_download",
                    indexer = %resolved_id,
                    via = "token",
                    status = err_status(&e).as_u16(),
                    "prowlarr indexer download failed"
                );
                json_err(err_status(&e), "release unavailable")
            }
        };
    }

    // Path C: `link` parameter (opaque GUID, internal download path, or direct/base64 URL)
    let Some(raw_link) = link_param
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "missing required parameter 'link', 'guid', or 'token'",
        );
    };
    let decoded_link = decode_prowlarr_link_param(raw_link);
    if decoded_link.chars().any(char::is_control) {
        return json_err(StatusCode::BAD_REQUEST, "invalid download link");
    }

    // 32-char hex GUID passed via `link`
    if decoded_link.len() == 32 && decoded_link.bytes().all(|b| b.is_ascii_hexdigit()) {
        return match st
            .control
            .prowlarr_download(&principal, &resolved_id, &decoded_link)
            .await
        {
            Ok((bytes, mime, filename)) => {
                let final_name = sanitize_hint_filename(file_param.as_deref(), &filename, &mime);
                attachment_response(bytes, mime, final_name)
            }
            Err(e) => json_err(err_status(&e), "release unavailable"),
        };
    }

    // Internal Monarr Prowlarr/Torznab path passed via `link`
    if let Some(rest) = decoded_link.strip_prefix("/prowlarr/api/v1/download/") {
        let Some((seg_ix, seg_guid)) = rest.split_once('/') else {
            return json_err(StatusCode::BAD_REQUEST, "invalid internal download link");
        };
        let seg_guid = seg_guid.split('?').next().unwrap_or(seg_guid);
        if !path_segment_matches_indexer(seg_ix, &id, &resolved_id) {
            return json_err(StatusCode::FORBIDDEN, "download link indexer mismatch");
        }
        return match st
            .control
            .prowlarr_download(&principal, &resolved_id, seg_guid)
            .await
        {
            Ok((bytes, mime, filename)) => {
                let final_name = sanitize_hint_filename(file_param.as_deref(), &filename, &mime);
                attachment_response(bytes, mime, final_name)
            }
            Err(e) => json_err(err_status(&e), "release unavailable"),
        };
    }
    if let Some(rest) = decoded_link
        .strip_prefix("/torznab/")
        .or_else(|| decoded_link.strip_prefix("/prowlarr/"))
    {
        if let Some((seg_ix, tail)) = rest.split_once("/download") {
            if !path_segment_matches_indexer(seg_ix, &id, &resolved_id) {
                return json_err(StatusCode::FORBIDDEN, "download link indexer mismatch");
            }
            let query_part = tail.strip_prefix('?').unwrap_or_default();
            let tok = url::form_urlencoded::parse(query_part.as_bytes())
                .find(|(k, _)| k.eq_ignore_ascii_case("token"))
                .map(|(_, v)| v.into_owned())
                .filter(|s| !s.trim().is_empty());
            let Some(tok) = tok else {
                return json_err(StatusCode::BAD_REQUEST, "missing download token");
            };
            return match st
                .control
                .torznab_download_request(&resolved_id, &tok)
                .await
            {
                Ok((bytes, mime, filename)) => {
                    let final_name =
                        sanitize_hint_filename(file_param.as_deref(), &filename, &mime);
                    attachment_response(bytes, mime, final_name)
                }
                Err(e) => json_err(err_status(&e), "release unavailable"),
            };
        }
    }

    if decoded_link
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "magnet URI is not supported for binary download",
        );
    }

    let owner_origin = owner_ix
        .as_ref()
        .and_then(|ix| {
            ix.get("redacted_url")
                .or_else(|| ix.get("url"))
                .and_then(Value::as_str)
        })
        .and_then(|raw| Url::parse(raw.trim()).ok())
        .and_then(|u| host_port_key(&u));

    let validate_hop = |raw_url: &str,
                        allow_owner_private: bool|
     -> std::result::Result<(Url, bool), (StatusCode, &'static str)> {
        let parsed_pre = Url::parse(raw_url.trim())
            .map_err(|_| (StatusCode::BAD_REQUEST, "invalid download URL"))?;
        if !matches!(parsed_pre.scheme(), "http" | "https") {
            return Err((StatusCode::FORBIDDEN, "download URL scheme not permitted"));
        }
        if !parsed_pre.username().is_empty() || parsed_pre.password().is_some() {
            return Err((
                StatusCode::FORBIDDEN,
                "download URL contains embedded credentials",
            ));
        }
        let target_origin = host_port_key(&parsed_pre);
        let matches_owner_private =
            allow_owner_private && owner_origin.is_some() && target_origin == owner_origin;
        let policy = if matches_owner_private {
            IpScopePolicy::AllowPrivateButBlockMetadata
        } else {
            IpScopePolicy::PublicOnly
        };
        let validated = validate_http_url_with_policy(raw_url.trim(), policy).map_err(|_| {
            (
                StatusCode::FORBIDDEN,
                "download target blocked by SSRF policy",
            )
        })?;
        Ok((validated, matches_owner_private))
    };

    let (mut current_url, mut allow_private_hop) = match validate_hop(&decoded_link, true) {
        Ok(pair) => pair,
        Err((status, msg)) => {
            tracing::warn!(
                target: "monarr::prowlarr_download",
                indexer = %resolved_id,
                reason = msg,
                "prowlarr indexer download blocked"
            );
            return json_err(status, msg);
        }
    };

    let pool = match HttpClientPool::try_shared() {
        Ok(p) => p,
        Err(_) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, "http client unavailable"),
    };

    let mut final_resp = None;
    for hop in 0..=MAX_PROWLARR_REDIRECT_HOPS {
        let client = if allow_private_hop {
            pool.no_redirect()
        } else {
            pool.no_redirect_ssrf()
        };
        let resp = match client
            .get(current_url.as_str())
            .timeout(PROWLARR_DOWNLOAD_TIMEOUT)
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => {
                tracing::warn!(
                    target: "monarr::prowlarr_download",
                    indexer = %resolved_id,
                    hop,
                    "prowlarr indexer download network failure"
                );
                return json_err(StatusCode::BAD_GATEWAY, "upstream download request failed");
            }
        };

        let status = resp.status();
        if status.is_redirection() {
            if hop >= MAX_PROWLARR_REDIRECT_HOPS {
                return json_err(StatusCode::BAD_GATEWAY, "too many download redirects");
            }
            let Some(loc) = resp
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return json_err(StatusCode::BAD_GATEWAY, "redirect missing Location header");
            };
            let next_url = match current_url.join(loc.trim()) {
                Ok(u) => u,
                Err(_) => return json_err(StatusCode::FORBIDDEN, "invalid redirect target"),
            };
            match validate_hop(next_url.as_str(), allow_private_hop) {
                Ok((validated, next_allow_private)) => {
                    current_url = validated;
                    allow_private_hop = next_allow_private;
                    continue;
                }
                Err((err_status, msg)) => {
                    tracing::warn!(
                        target: "monarr::prowlarr_download",
                        indexer = %resolved_id,
                        hop,
                        reason = msg,
                        "prowlarr indexer download redirect blocked"
                    );
                    return json_err(err_status, msg);
                }
            }
        }

        final_resp = Some(resp);
        break;
    }

    let Some(resp) = final_resp else {
        return json_err(StatusCode::BAD_GATEWAY, "download redirect loop terminated");
    };
    if !resp.status().is_success() {
        return json_err(
            StatusCode::BAD_GATEWAY,
            format!(
                "upstream download failed with HTTP {}",
                resp.status().as_u16()
            ),
        );
    }

    let upstream_filename = parse_content_disposition_filename(
        resp.headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok()),
    );
    let bytes = match read_bounded_bytes(resp, MAX_PROWLARR_DOWNLOAD_BYTES).await {
        Ok(b) => b,
        Err(e) => return json_err(err_status(&e), "download payload rejected"),
    };
    let is_torrent = match validate_binary_release_payload(&bytes) {
        Ok(is_t) => is_t,
        Err(reason) => return json_err(StatusCode::BAD_GATEWAY, reason),
    };
    let mime = if is_torrent {
        "application/x-bittorrent".to_string()
    } else {
        "application/x-nzb".to_string()
    };
    let fallback_name = upstream_filename.as_deref().unwrap_or(if is_torrent {
        "release.torrent"
    } else {
        "release.nzb"
    });
    let final_name = sanitize_hint_filename(file_param.as_deref(), fallback_name, &mime);
    tracing::info!(
        target: "monarr::prowlarr_download",
        indexer = %resolved_id,
        via = "link",
        bytes = bytes.len(),
        mime = %mime,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "prowlarr indexer download served"
    );
    attachment_response(bytes, mime, final_name)
}

// ---------------------------------------------------------------------------
// 2. Indexer Bulk, TestAll & Action Endpoints
// ---------------------------------------------------------------------------

pub(super) async fn prowlarr_indexer_test_all(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let raw = match st.control.list_indexers().await {
        Ok(v) if v.is_array() || v.get("indexers").is_some_and(Value::is_array) => v,
        Ok(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "malformed indexer inventory from control plane",
            )
        }
        Err(e) => return monarr_err_response(&e),
    };
    let indexers = extract_indexers_array(&raw);
    let mut results = Vec::with_capacity(indexers.len());
    for ix in indexers {
        let Some(mid) = ix.get("id").and_then(Value::as_str) else {
            continue;
        };
        let pid = prowlarr_stable_id(mid);
        match st.control.test_indexer(mid).await {
            Ok(_) => results.push(json!({
                "id": pid,
                "monarrId": mid,
                "isValid": true,
                "validationFailures": []
            })),
            Err(e) => results.push(json!({
                "id": pid,
                "monarrId": mid,
                "isValid": false,
                "validationFailures": [validation_failure("baseUrl", e.to_string())]
            })),
        }
    }
    Json(Value::Array(results)).into_response()
}

pub(super) fn parse_optional_json_object(body: &[u8]) -> std::result::Result<Value, &'static str> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    let parsed: Value = serde_json::from_slice(body).map_err(|_| "invalid JSON body")?;
    if parsed.is_null() {
        Ok(json!({}))
    } else if parsed.is_object() {
        Ok(parsed)
    } else {
        Err("expected a JSON object body")
    }
}

pub(super) async fn prowlarr_indexer_action(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    body: axum::body::Bytes,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let payload = match parse_optional_json_object(&body) {
        Ok(v) => v,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    match name.trim().to_ascii_lowercase().as_str() {
        "resetcircuit" | "reset-circuit" => {
            let raw = match st.control.list_indexers().await {
                Ok(v) => v,
                Err(e) => return monarr_err_response(&e),
            };
            let target_ids = match resolve_optional_indexer_targets(&raw, &payload) {
                Ok(ids) => ids,
                Err((status, msg)) => return json_err(status, msg),
            };
            let mut reset_ids = Vec::with_capacity(target_ids.len());
            for mid in target_ids {
                if let Err(e) = st.control.reset_indexer_circuit(&mid).await {
                    return monarr_err_response(&e);
                }
                reset_ids.push(prowlarr_stable_id(&mid));
            }
            Json(json!({
                "action": "resetCircuit",
                "ok": true,
                "resetCount": reset_ids.len(),
                "indexerIds": reset_ids
            }))
            .into_response()
        }
        "geturls" => {
            let raw = match st.control.list_indexers().await {
                Ok(v) => v,
                Err(e) => return monarr_err_response(&e),
            };
            let options: Vec<Value> = extract_indexers_array(&raw)
                .into_iter()
                .filter_map(|ix| {
                    let url = ix
                        .get("redacted_url")
                        .or_else(|| ix.get("url"))
                        .and_then(Value::as_str)?;
                    let label = ix.get("name").and_then(Value::as_str).unwrap_or(url);
                    Some(json!({
                        "value": redact_url_secrets(url),
                        "name": label
                    }))
                })
                .collect();
            Json(json!({ "options": options })).into_response()
        }
        "checkhealth" => {
            let raw = match st.control.list_indexers().await {
                Ok(v) => v,
                Err(e) => return monarr_err_response(&e),
            };
            let indexers = extract_indexers_array(&raw);
            let unhealthy = indexers
                .iter()
                .filter(|ix| {
                    ix.get("consecutive_failures")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        > 0
                        || ix.get("circuit_open_until").is_some_and(|v| !v.is_null())
                })
                .count();
            Json(json!({
                "action": "checkHealth",
                "ok": true,
                "totalIndexers": indexers.len(),
                "unhealthyIndexers": unhealthy
            }))
            .into_response()
        }
        _ => json_err(StatusCode::BAD_REQUEST, "unsupported indexer action"),
    }
}

fn parse_bulk_id_list(body: &Value) -> std::result::Result<Vec<String>, (StatusCode, String)> {
    let Some(arr) = body.get("ids").and_then(Value::as_array) else {
        return Err((
            StatusCode::BAD_REQUEST,
            "ids must be a non-empty array".to_string(),
        ));
    };
    if arr.is_empty() || arr.len() > MAX_BULK_INDEXER_IDS {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("ids must contain 1 to {MAX_BULK_INDEXER_IDS} items"),
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let token = if let Some(n) = item.as_i64() {
            if n <= 0 {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "numeric indexer IDs must be positive".to_string(),
                ));
            }
            n.to_string()
        } else if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            s.to_string()
        } else {
            return Err((
                StatusCode::BAD_REQUEST,
                "ids must contain positive integers or non-empty strings".to_string(),
            ));
        };
        if !out.contains(&token) {
            out.push(token);
        }
    }
    Ok(out)
}

fn resolve_optional_indexer_targets(
    raw: &Value,
    payload: &Value,
) -> std::result::Result<Vec<String>, (StatusCode, String)> {
    if payload.get("ids").is_some() {
        let tokens = parse_bulk_id_list(payload)?;
        let mut resolved = Vec::with_capacity(tokens.len());
        for tok in tokens {
            let Some(mid) = unique_prowlarr_id(raw, &tok) else {
                return Err((StatusCode::NOT_FOUND, format!("indexer '{tok}' not found")));
            };
            if !resolved.contains(&mid) {
                resolved.push(mid);
            }
        }
        return Ok(resolved);
    }
    let single = payload
        .get("monarrId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            payload
                .get("indexerId")
                .or_else(|| payload.get("id"))
                .and_then(|v| {
                    v.as_i64()
                        .filter(|&n| n > 0)
                        .map(|n| n.to_string())
                        .or_else(|| {
                            v.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                        })
                })
        });
    if let Some(tok) = single {
        let Some(mid) = unique_prowlarr_id(raw, &tok) else {
            return Err((StatusCode::NOT_FOUND, format!("indexer '{tok}' not found")));
        };
        return Ok(vec![mid]);
    }
    Ok(extract_indexers_array(raw)
        .into_iter()
        .filter_map(|ix| ix.get("id").and_then(Value::as_str).map(ToOwned::to_owned))
        .collect())
}

pub(super) async fn prowlarr_indexer_bulk_update(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if !body.is_object() {
        return json_err(StatusCode::BAD_REQUEST, "expected a JSON object body");
    }
    let id_tokens = match parse_bulk_id_list(&body) {
        Ok(ids) => ids,
        Err((status, msg)) => return json_err(status, msg),
    };

    let mut patch = serde_json::Map::new();
    if let Some(en) = body
        .get("enable")
        .or_else(|| body.get("enabled"))
        .filter(|v| !v.is_null())
    {
        let Some(b) = en.as_bool() else {
            return json_err(StatusCode::BAD_REQUEST, "enable must be a boolean");
        };
        patch.insert("enabled".to_string(), json!(b));
    }
    if let Some(prio) = body.get("priority").filter(|v| !v.is_null()) {
        let Some(p) = prio.as_i64().filter(|p| (1..=50).contains(p)) else {
            return json_err(
                StatusCode::BAD_REQUEST,
                "priority must be an integer between 1 and 50",
            );
        };
        patch.insert("priority".to_string(), json!(p));
    }
    if let Some(cats) = body.get("categories").filter(|v| !v.is_null()) {
        let Some(arr) = cats.as_array() else {
            return json_err(StatusCode::BAD_REQUEST, "categories must be an array");
        };
        let mut parsed = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(c) = item.as_u64().filter(|&n| n > 0 && n <= u32::MAX as u64) else {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "categories must contain positive integers",
                );
            };
            parsed.push(c as u32);
        }
        patch.insert("categories".to_string(), json!(parsed));
    }
    if patch.is_empty() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "bulk update requires at least one mutable field (enable, priority, categories)",
        );
    }

    // Preflight: resolve EVERY ID before mutating any indexer.
    let raw = match st.control.list_indexers().await {
        Ok(v) if v.is_array() || v.get("indexers").is_some_and(Value::is_array) => v,
        Ok(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "malformed indexer inventory from control plane",
            )
        }
        Err(e) => return monarr_err_response(&e),
    };
    let mut resolved_ids = Vec::with_capacity(id_tokens.len());
    for tok in id_tokens {
        let Some(mid) = unique_prowlarr_id(&raw, &tok) else {
            return json_err(StatusCode::NOT_FOUND, format!("indexer '{tok}' not found"));
        };
        if !resolved_ids.contains(&mid) {
            resolved_ids.push(mid);
        }
    }

    let patch_val = Value::Object(patch);
    let mut updated = Vec::with_capacity(resolved_ids.len());
    for mid in resolved_ids {
        match st
            .control
            .patch_runtime_indexer(&mid, patch_val.clone())
            .await
        {
            Ok(v) => updated.push(map_indexer_to_prowlarr(&v)),
            Err(e) => return monarr_err_response(&e),
        }
    }
    Json(Value::Array(updated)).into_response()
}

pub(super) async fn prowlarr_indexer_bulk_delete(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if !body.is_object() {
        return json_err(StatusCode::BAD_REQUEST, "expected a JSON object body");
    }
    let id_tokens = match parse_bulk_id_list(&body) {
        Ok(ids) => ids,
        Err((status, msg)) => return json_err(status, msg),
    };

    // Preflight: resolve EVERY ID before deleting any indexer.
    let raw = match st.control.list_indexers().await {
        Ok(v) if v.is_array() || v.get("indexers").is_some_and(Value::is_array) => v,
        Ok(_) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                "malformed indexer inventory from control plane",
            )
        }
        Err(e) => return monarr_err_response(&e),
    };
    let mut resolved_ids = Vec::with_capacity(id_tokens.len());
    for tok in id_tokens {
        let Some(mid) = unique_prowlarr_id(&raw, &tok) else {
            return json_err(StatusCode::NOT_FOUND, format!("indexer '{tok}' not found"));
        };
        if !resolved_ids.contains(&mid) {
            resolved_ids.push(mid);
        }
    }

    let mut deleted = Vec::with_capacity(resolved_ids.len());
    for mid in resolved_ids {
        if let Err(e) = st.control.delete_native_indexer(&mid).await {
            return monarr_err_response(&e);
        }
        deleted.push(prowlarr_stable_id(&mid));
    }
    Json(json!({
        "deleted": deleted.len(),
        "ids": deleted
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// 3. IndexerProxy Test & TestAll
// ---------------------------------------------------------------------------

fn validate_proxy_payload(row: &Value) -> Vec<Value> {
    let mut failures = Vec::new();
    let name = row
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if name.is_empty() {
        failures.push(validation_failure("name", "Proxy name is required"));
    }
    let impl_name = row
        .get("implementation")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let impl_lower = impl_name.to_ascii_lowercase();
    if !matches!(
        impl_lower.as_str(),
        "http" | "socks4" | "socks5" | "flaresolverr"
    ) {
        failures.push(validation_failure(
            "implementation",
            "Unsupported proxy implementation (expected Http, Socks4, Socks5, or FlareSolverr)",
        ));
    }

    let host_raw = field_value(row, "host")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if host_raw.is_empty() {
        failures.push(validation_failure("host", "Proxy host is required"));
    } else if impl_lower == "flaresolverr" {
        if validate_http_url_with_policy(host_raw, IpScopePolicy::AllowPrivateButBlockMetadata)
            .is_err()
        {
            failures.push(validation_failure(
                "host",
                "FlareSolverr host must be a valid non-metadata HTTP(S) URL",
            ));
        }
    } else {
        let probe_url = if host_raw.contains("://") {
            host_raw.to_string()
        } else {
            format!("http://{host_raw}")
        };
        if validate_http_url_with_policy(&probe_url, IpScopePolicy::AllowPrivateButBlockMetadata)
            .is_err()
        {
            failures.push(validation_failure(
                "host",
                "Proxy host is invalid or targets a blocked metadata address",
            ));
        }
    }

    if impl_lower != "flaresolverr" {
        let port_ok = field_value(row, "port").is_some_and(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                .is_some_and(|p| (1..=65535).contains(&p))
        });
        if !port_ok {
            failures.push(validation_failure(
                "port",
                "Proxy port must be an integer between 1 and 65535",
            ));
        }
    }
    failures
}

pub(super) async fn prowlarr_proxy_test(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if !body.is_object() {
        return json_err(StatusCode::BAD_REQUEST, "expected a proxy object");
    }
    let row = if body.get("fields").is_none()
        && body.get("host").is_none()
        && body
            .get("id")
            .and_then(Value::as_i64)
            .is_some_and(|id| id > 0)
    {
        let id = body["id"].as_i64().unwrap_or(0);
        match st
            .control
            .indexer_resource(IndexerResource::Proxy, IndexerResourceAction::Read(id))
            .await
        {
            Ok(v) => v,
            Err(e) => return monarr_err_response(&e),
        }
    } else {
        body
    };
    let failures = validate_proxy_payload(&row);
    let id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
    if failures.is_empty() {
        Json(json!({ "id": id, "isValid": true, "validationFailures": [] })).into_response()
    } else {
        (StatusCode::BAD_REQUEST, Json(Value::Array(failures))).into_response()
    }
}

pub(super) async fn prowlarr_proxy_test_all(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let rows = match st
        .control
        .indexer_resource(IndexerResource::Proxy, IndexerResourceAction::List)
        .await
    {
        Ok(v) => v.as_array().cloned().unwrap_or_default(),
        Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    let results: Vec<Value> = rows
        .iter()
        .map(|row| {
            let id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
            let failures = validate_proxy_payload(row);
            json!({
                "id": id,
                "isValid": failures.is_empty(),
                "validationFailures": failures
            })
        })
        .collect();
    Json(Value::Array(results)).into_response()
}

// ---------------------------------------------------------------------------
// 4. Applications Test, TestAll & Action
// ---------------------------------------------------------------------------

fn validate_application_payload(row: &Value) -> Vec<Value> {
    let mut failures = Vec::new();
    let name = row
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if name.is_empty() {
        failures.push(validation_failure("name", "Application name is required"));
    }
    let impl_name = row
        .get("implementation")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if impl_name.is_empty() {
        failures.push(validation_failure(
            "implementation",
            "Application implementation is required",
        ));
    }
    for url_key in ["prowlarrUrl", "baseUrl"] {
        if let Some(raw_url) = field_value(row, url_key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if validate_http_url_with_policy(raw_url, IpScopePolicy::AllowPrivateButBlockMetadata)
                .is_err()
            {
                failures.push(validation_failure(
                    url_key,
                    "URL is invalid or targets a blocked metadata address",
                ));
            }
        }
    }
    failures
}

pub(super) async fn prowlarr_applications_test(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if !body.is_object() {
        return json_err(StatusCode::BAD_REQUEST, "expected an application object");
    }
    let row = if body.get("name").is_none()
        && body.get("fields").is_none()
        && body
            .get("id")
            .and_then(Value::as_i64)
            .is_some_and(|id| id > 0)
    {
        let id = body["id"].as_i64().unwrap_or(0);
        match st
            .control
            .indexer_resource(
                IndexerResource::Application,
                IndexerResourceAction::Read(id),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return monarr_err_response(&e),
        }
    } else {
        body
    };
    let failures = validate_application_payload(&row);
    let id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
    if failures.is_empty() {
        Json(json!({ "id": id, "isValid": true, "validationFailures": [] })).into_response()
    } else {
        (StatusCode::BAD_REQUEST, Json(Value::Array(failures))).into_response()
    }
}

pub(super) async fn prowlarr_applications_test_all(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let rows = match st
        .control
        .indexer_resource(IndexerResource::Application, IndexerResourceAction::List)
        .await
    {
        Ok(v) => v.as_array().cloned().unwrap_or_default(),
        Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    let results: Vec<Value> = rows
        .iter()
        .map(|row| {
            let id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
            let failures = validate_application_payload(row);
            json!({
                "id": id,
                "isValid": failures.is_empty(),
                "validationFailures": failures
            })
        })
        .collect();
    Json(Value::Array(results)).into_response()
}

pub(super) async fn prowlarr_applications_action(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    body: axum::body::Bytes,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let payload = match parse_optional_json_object(&body) {
        Ok(v) => v,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    match name.trim().to_ascii_lowercase().as_str() {
        "sync" => {
            if let Some(app_id) = payload
                .get("id")
                .or_else(|| payload.get("applicationId"))
                .and_then(Value::as_i64)
                .filter(|&n| n > 0)
            {
                return match st.control.prowlarr_sync_application(app_id, payload).await {
                    Err(monarr_core::MonarrError::Policy(reason))
                        if reason == "indexer resource revision conflict" =>
                    {
                        json_err(StatusCode::PRECONDITION_FAILED, "stale resource revision")
                    }
                    res => json_control_result(res),
                };
            }
            let apps = match st
                .control
                .indexer_resource(IndexerResource::Application, IndexerResourceAction::List)
                .await
            {
                Ok(v) => v.as_array().cloned().unwrap_or_default(),
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => Vec::new(),
                Err(e) => return monarr_err_response(&e),
            };
            Json(json!({
                "action": "sync",
                "localOnly": true,
                "externalCalls": 0,
                "applicationCount": apps.len()
            }))
            .into_response()
        }
        "getsyncstatus" | "checkhealth" => {
            let apps = match st
                .control
                .indexer_resource(IndexerResource::Application, IndexerResourceAction::List)
                .await
            {
                Ok(v) => v.as_array().cloned().unwrap_or_default(),
                Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => Vec::new(),
                Err(e) => return monarr_err_response(&e),
            };
            Json(json!({
                "action": name,
                "ok": true,
                "localOnly": true,
                "applicationCount": apps.len()
            }))
            .into_response()
        }
        _ => json_err(StatusCode::BAD_REQUEST, "unsupported application action"),
    }
}

// ---------------------------------------------------------------------------
// 5. DownloadClient Test & TestAll
// ---------------------------------------------------------------------------

pub(super) fn validate_download_client_payload(row: &Value) -> Vec<Value> {
    let mut failures = Vec::new();
    let name = row
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if name.is_empty() {
        failures.push(validation_failure(
            "name",
            "Download client name is required",
        ));
    }
    let proto = row
        .get("protocol")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if !proto.is_empty()
        && !proto.eq_ignore_ascii_case("torrent")
        && !proto.eq_ignore_ascii_case("usenet")
    {
        failures.push(validation_failure(
            "protocol",
            "Unsupported protocol (expected torrent or usenet)",
        ));
    }
    if let Some(host) = field_value(row, "host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let probe = if host.contains("://") {
            host.to_string()
        } else {
            format!("http://{host}")
        };
        if validate_http_url_with_policy(&probe, IpScopePolicy::AllowPrivateButBlockMetadata)
            .is_err()
        {
            failures.push(validation_failure(
                "host",
                "Download client host is invalid or targets a blocked metadata address",
            ));
        }
    }
    failures
}

pub(super) async fn prowlarr_download_client_test(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if !body.is_object() {
        return json_err(StatusCode::BAD_REQUEST, "expected a download client object");
    }
    let row = if body.get("name").is_none()
        && body
            .get("id")
            .and_then(Value::as_i64)
            .is_some_and(|id| id > 0)
    {
        let target_id = body["id"].as_i64().unwrap_or(0);
        let clients = match st.control.prowlarr_download_clients().await {
            Ok(v) => v,
            Err(e) => return monarr_err_response(&e),
        };
        let Some(found) = clients.as_array().and_then(|rows| {
            rows.iter()
                .find(|c| c.get("id").and_then(Value::as_i64) == Some(target_id))
                .cloned()
        }) else {
            return json_err(StatusCode::NOT_FOUND, "unknown download client");
        };
        found
    } else {
        body
    };
    let failures = validate_download_client_payload(&row);
    let id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
    if failures.is_empty() {
        Json(json!({ "id": id, "isValid": true, "validationFailures": [] })).into_response()
    } else {
        (StatusCode::BAD_REQUEST, Json(Value::Array(failures))).into_response()
    }
}

pub(super) async fn prowlarr_download_client_test_all(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let clients = match st.control.prowlarr_download_clients().await {
        Ok(v) => v.as_array().cloned().unwrap_or_default(),
        Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    let results: Vec<Value> = clients
        .iter()
        .map(|row| {
            let id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
            let failures = validate_download_client_payload(row);
            json!({
                "id": id,
                "isValid": failures.is_empty(),
                "validationFailures": failures
            })
        })
        .collect();
    Json(Value::Array(results)).into_response()
}

// ---------------------------------------------------------------------------
// 6. Notification Get by ID, Test & TestAll
// ---------------------------------------------------------------------------

pub(super) async fn prowlarr_notification_get(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let channels = match st.control.notification_list_channels().await {
        Ok(v) => v
            .get("channels")
            .and_then(Value::as_array)
            .or_else(|| v.as_array())
            .cloned()
            .unwrap_or_default(),
        Err(e) => return monarr_err_response(&e),
    };
    let found = channels.into_iter().find(|ch| {
        ch.get("id").and_then(Value::as_str) == Some(id.as_str())
            || ch
                .get("id")
                .and_then(Value::as_i64)
                .is_some_and(|n| n.to_string() == id)
    });
    match found {
        Some(mut ch) => {
            super::parity_ext::scrub_arr_secrets_recursive(&mut ch);
            Json(ch).into_response()
        }
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("notification '{id}' not found"),
        ),
    }
}

fn validate_notification_payload(row: &Value) -> Vec<Value> {
    let mut failures = Vec::new();
    let name = row
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if name.is_empty() {
        failures.push(validation_failure("name", "Notification name is required"));
    }
    if let Some(raw_url) = field_value(row, "url")
        .or_else(|| field_value(row, "webHookUrl"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if validate_http_url_with_policy(raw_url, IpScopePolicy::AllowPrivateButBlockMetadata)
            .is_err()
        {
            failures.push(validation_failure(
                "url",
                "Notification URL is invalid or targets a blocked metadata address",
            ));
        }
    }
    failures
}

pub(super) async fn prowlarr_notification_test(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    if !body.is_object() {
        return json_err(StatusCode::BAD_REQUEST, "expected a notification object");
    }
    let existing_id = body.get("id").and_then(|v| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| v.as_i64().filter(|&n| n > 0).map(|n| n.to_string()))
    });
    if let Some(cid) =
        existing_id.filter(|_| body.get("name").is_none() && body.get("fields").is_none())
    {
        return match st.control.notification_test_channel(&cid).await {
            Ok(_) => Json(json!({ "id": cid, "isValid": true, "validationFailures": [] }))
                .into_response(),
            Err(e) => (
                err_status(&e),
                Json(json!([validation_failure("notification", e.to_string())])),
            )
                .into_response(),
        };
    }
    let failures = validate_notification_payload(&body);
    if failures.is_empty() {
        Json(json!({
            "id": body.get("id").cloned().unwrap_or_else(|| json!(0)),
            "isValid": true,
            "validationFailures": []
        }))
        .into_response()
    } else {
        (StatusCode::BAD_REQUEST, Json(Value::Array(failures))).into_response()
    }
}

pub(super) async fn prowlarr_notification_test_all(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let channels = match st.control.notification_list_channels().await {
        Ok(v) => v
            .get("channels")
            .and_then(Value::as_array)
            .or_else(|| v.as_array())
            .cloned()
            .unwrap_or_default(),
        Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    let mut results = Vec::with_capacity(channels.len());
    for ch in channels {
        let Some(cid) = ch.get("id").and_then(|v| {
            v.as_str()
                .map(ToOwned::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        }) else {
            continue;
        };
        match st.control.notification_test_channel(&cid).await {
            Ok(_) => results.push(json!({
                "id": ch.get("id").cloned().unwrap_or_else(|| json!(cid)),
                "isValid": true,
                "validationFailures": []
            })),
            Err(e) => results.push(json!({
                "id": ch.get("id").cloned().unwrap_or_else(|| json!(cid)),
                "isValid": false,
                "validationFailures": [validation_failure("notification", e.to_string())]
            })),
        }
    }
    Json(Value::Array(results)).into_response()
}

// ---------------------------------------------------------------------------
// 7. Custom Filters CRUD (durable ControlPlane-backed)
// ---------------------------------------------------------------------------

fn validate_custom_filter_body(
    body: &Value,
) -> std::result::Result<(String, String, Vec<Value>), &'static str> {
    if !body.is_object() {
        return Err("expected a custom filter object");
    }
    let filter_type = body
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .ok_or("custom filter 'type' is required")?;
    let label = body
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
        .ok_or("custom filter 'label' is required")?;
    let filters = body
        .get("filters")
        .and_then(Value::as_array)
        .ok_or("custom filter 'filters' must be an array")?;
    if filters.len() > 32 || !filters.iter().all(Value::is_object) {
        return Err("custom filter 'filters' must contain at most 32 filter objects");
    }
    Ok((filter_type.to_string(), label.to_string(), filters.clone()))
}

pub(super) async fn prowlarr_custom_filters_list_scoped(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    let Some(principal) =
        prowlarr_principal_for_request(&st, live.as_ref(), &headers, q.apikey.as_deref())
    else {
        return prowlarr_unauth();
    };
    json_control_result(st.control.prowlarr_custom_filters_list(&principal).await)
}

pub(super) async fn prowlarr_custom_filter_get(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    let Some(principal) =
        prowlarr_principal_for_request(&st, live.as_ref(), &headers, q.apikey.as_deref())
    else {
        return prowlarr_unauth();
    };
    let rows = match st.control.prowlarr_custom_filters_list(&principal).await {
        Ok(v) => v.as_array().cloned().unwrap_or_default(),
        Err(e) => return monarr_err_response(&e),
    };
    match rows
        .into_iter()
        .find(|r| r.get("id").and_then(Value::as_i64) == Some(id))
    {
        Some(row) => Json(row).into_response(),
        None => json_err(
            StatusCode::NOT_FOUND,
            format!("custom filter {id} not found"),
        ),
    }
}

pub(super) async fn prowlarr_custom_filter_create(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    let Some(principal) =
        prowlarr_principal_for_request(&st, live.as_ref(), &headers, q.apikey.as_deref())
    else {
        return prowlarr_unauth();
    };
    let (filter_type, label, filters) = match validate_custom_filter_body(&body) {
        Ok(v) => v,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    let mut payload = json!({
        "type": filter_type,
        "label": label,
        "filters": filters
    });
    super::parity_ext::scrub_arr_secrets_recursive(&mut payload);
    match st
        .control
        .prowlarr_custom_filter_upsert(&principal, None, payload)
        .await
    {
        Ok(mut row) => {
            if !row.is_object()
                || row
                    .get("id")
                    .and_then(Value::as_i64)
                    .is_none_or(|id| id <= 0)
            {
                return json_err(
                    StatusCode::BAD_GATEWAY,
                    "uncertain custom filter create outcome: missing ID",
                );
            }
            super::parity_ext::scrub_arr_secrets_recursive(&mut row);
            (StatusCode::CREATED, Json(row)).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn prowlarr_custom_filter_update(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
    Json(body): Json<Value>,
) -> Response {
    let Some(principal) =
        prowlarr_principal_for_request(&st, live.as_ref(), &headers, q.apikey.as_deref())
    else {
        return prowlarr_unauth();
    };
    let (filter_type, label, filters) = match validate_custom_filter_body(&body) {
        Ok(v) => v,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    let mut payload = json!({
        "type": filter_type,
        "label": label,
        "filters": filters
    });
    super::parity_ext::scrub_arr_secrets_recursive(&mut payload);
    match st
        .control
        .prowlarr_custom_filter_upsert(&principal, Some(id), payload)
        .await
    {
        Ok(mut row) => {
            if !row.is_object()
                || row
                    .get("id")
                    .and_then(Value::as_i64)
                    .is_none_or(|rid| rid <= 0)
            {
                return json_err(
                    StatusCode::BAD_GATEWAY,
                    "uncertain custom filter update outcome: missing ID",
                );
            }
            super::parity_ext::scrub_arr_secrets_recursive(&mut row);
            Json(row).into_response()
        }
        Err(e) => monarr_err_response(&e),
    }
}

pub(super) async fn prowlarr_custom_filter_delete(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    let Some(principal) =
        prowlarr_principal_for_request(&st, live.as_ref(), &headers, q.apikey.as_deref())
    else {
        return prowlarr_unauth();
    };
    match st
        .control
        .prowlarr_custom_filter_delete(&principal, id)
        .await
    {
        Ok(true) => Json(json!({ "deleted": true, "id": id })).into_response(),
        Ok(false) => json_err(
            StatusCode::NOT_FOUND,
            format!("custom filter {id} not found"),
        ),
        Err(e) => monarr_err_response(&e),
    }
}

// ---------------------------------------------------------------------------
// 8. Command Delete & System Tasks (durable ControlPlane-backed)
// ---------------------------------------------------------------------------

pub(super) async fn prowlarr_command_delete(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<u64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    match st.control.prowlarr_command_delete(id).await {
        Ok(true) => Json(json!({ "deleted": true, "id": id })).into_response(),
        Ok(false) => json_err(StatusCode::NOT_FOUND, format!("command {id} not found")),
        Err(e) => monarr_err_response(&e),
    }
}

fn scheduled_system_tasks(commands: &[Value]) -> Vec<Value> {
    let now = chrono::Utc::now();
    let last_run_for = |cmd_name: &str| -> String {
        commands
            .iter()
            .filter(|e| {
                e.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.eq_ignore_ascii_case(cmd_name))
            })
            .max_by_key(|e| e.get("id").and_then(Value::as_u64).unwrap_or(0))
            .and_then(|e| e.get("ended").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| now.to_rfc3339())
    };
    let defs: [(i64, &str, &str, i64); 5] = [
        (1, "Application Indexer Sync", "ApplicationIndexerSync", 60),
        (2, "Check Health", "HealthCheck", 360),
        (3, "RSS Sync", "RssSync", 15),
        (4, "Backup", "Backup", 10_080),
        (5, "Housekeeping", "Housekeeping", 1_440),
    ];
    defs.into_iter()
        .map(|(id, name, task_name, interval_mins)| {
            let last_exec = last_run_for(task_name);
            let next_exec = (now + chrono::Duration::minutes(interval_mins)).to_rfc3339();
            json!({
                "id": id,
                "name": name,
                "taskName": task_name,
                "interval": interval_mins,
                "lastExecution": last_exec,
                "lastStartTime": last_exec,
                "nextExecution": next_exec,
                "lastDuration": "00:00:00.0500000"
            })
        })
        .collect()
}

pub(super) async fn prowlarr_system_task_list(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let commands = match st.control.prowlarr_commands_list().await {
        Ok(v) => v.as_array().cloned().unwrap_or_default(),
        Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    Json(Value::Array(scheduled_system_tasks(&commands))).into_response()
}

pub(super) async fn prowlarr_system_task_get(
    State(st): State<WebAppState>,
    live: Option<Extension<crate::EffectiveWebConfig>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<i64>,
    Query(q): Query<ProwlarrApiKeyQuery>,
) -> Response {
    if !authorize_prowlarr_v1(&st, live.as_ref(), &headers, q.apikey.as_deref()) {
        return prowlarr_unauth();
    }
    let commands = match st.control.prowlarr_commands_list().await {
        Ok(v) => v.as_array().cloned().unwrap_or_default(),
        Err(monarr_core::MonarrError::ModuleNotCompiled(_)) => Vec::new(),
        Err(e) => return monarr_err_response(&e),
    };
    match scheduled_system_tasks(&commands)
        .into_iter()
        .find(|t| t.get("id").and_then(Value::as_i64) == Some(id))
    {
        Some(task) => Json(task).into_response(),
        None => json_err(StatusCode::NOT_FOUND, format!("system task {id} not found")),
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use monarr_core::config::WebConfig;
    use monarr_core::{EventBus, ModuleDescriptor, ModuleId, MonarrError, Result};
    use monarr_kernel::ControlPlane;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    type BulkTorznabCall = (Option<String>, BTreeMap<String, String>);

    #[derive(Default)]
    struct BulkMockControl {
        indexers: Mutex<Vec<Value>>,
        apps: Mutex<Vec<Value>>,
        proxies: Mutex<Vec<Value>>,
        download_clients: Mutex<Vec<Value>>,
        notifications: Mutex<Vec<Value>>,
        test_fail_ids: Mutex<Vec<String>>,
        patched: Mutex<Vec<(String, Value)>>,
        deleted: Mutex<Vec<String>>,
        reset_circuits: Mutex<Vec<String>>,
        tested_notifications: Mutex<Vec<String>>,
        prowlarr_downloads: Mutex<Vec<(String, String, String)>>,
        torznab_calls: Mutex<Vec<BulkTorznabCall>>,
        prowlarr_commands: Mutex<(u64, Vec<Value>)>,
        prowlarr_custom_filters: Mutex<(i64, HashMap<String, Vec<Value>>)>,
    }

    #[async_trait]
    impl ControlPlane for BulkMockControl {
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
            Ok(Value::Array(self.indexers.lock().unwrap().clone()))
        }
        async fn test_indexer(&self, id: &str) -> Result<String> {
            if self.test_fail_ids.lock().unwrap().iter().any(|x| x == id) {
                return Err(MonarrError::Indexer {
                    indexer: id.to_string(),
                    message: "upstream 502 with ?passkey=should-redact".to_string(),
                });
            }
            Ok("ok".to_string())
        }
        async fn patch_runtime_indexer(&self, id: &str, patch: Value) -> Result<Value> {
            self.patched
                .lock()
                .unwrap()
                .push((id.to_string(), patch.clone()));
            Ok(json!({
                "id": id,
                "name": id,
                "kind": "torznab",
                "enabled": patch.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                "priority": patch.get("priority").and_then(Value::as_i64).unwrap_or(25),
                "protocol": "torrent"
            }))
        }
        async fn delete_native_indexer(&self, id: &str) -> Result<Value> {
            self.deleted.lock().unwrap().push(id.to_string());
            Ok(json!({ "deleted": true, "id": id }))
        }
        async fn reset_indexer_circuit(&self, id: &str) -> Result<Value> {
            self.reset_circuits.lock().unwrap().push(id.to_string());
            Ok(json!({ "ok": true, "id": id }))
        }
        async fn prowlarr_download(
            &self,
            principal: &str,
            indexer: &str,
            reference: &str,
        ) -> Result<(Vec<u8>, String, String)> {
            self.prowlarr_downloads.lock().unwrap().push((
                principal.to_string(),
                indexer.to_string(),
                reference.to_string(),
            ));
            Ok((
                b"d4:infod1:ai1eee".to_vec(),
                "application/x-bittorrent".to_string(),
                "from-guid.torrent".to_string(),
            ))
        }
        async fn prowlarr_download_clients(&self) -> Result<Value> {
            Ok(Value::Array(self.download_clients.lock().unwrap().clone()))
        }
        async fn indexer_resource(
            &self,
            kind: IndexerResource,
            action: IndexerResourceAction,
        ) -> Result<Value> {
            let rows = match kind {
                IndexerResource::Application => self.apps.lock().unwrap().clone(),
                IndexerResource::Proxy => self.proxies.lock().unwrap().clone(),
                _ => vec![],
            };
            match action {
                IndexerResourceAction::List => Ok(Value::Array(rows)),
                IndexerResourceAction::Read(id) => rows
                    .into_iter()
                    .find(|r| r.get("id").and_then(Value::as_i64) == Some(id))
                    .ok_or_else(|| MonarrError::NotFound("resource not found".into())),
                _ => Err(MonarrError::ModuleNotCompiled(ModuleId::Indexers)),
            }
        }
        async fn notification_list_channels(&self) -> Result<Value> {
            Ok(json!({ "channels": self.notifications.lock().unwrap().clone() }))
        }
        async fn notification_test_channel(&self, id: &str) -> Result<Value> {
            self.tested_notifications
                .lock()
                .unwrap()
                .push(id.to_string());
            if id == "broken-notif" {
                return Err(MonarrError::Network("webhook timeout".into()));
            }
            Ok(json!({ "ok": true }))
        }
        async fn torznab_proxy_request_scoped(
            &self,
            indexer_id: Option<&str>,
            query_params: BTreeMap<String, String>,
            _principal: Option<&str>,
        ) -> Result<Value> {
            self.torznab_calls
                .lock()
                .unwrap()
                .push((indexer_id.map(ToOwned::to_owned), query_params));
            Ok(json!({
                "status_code": 200,
                "content_type": "application/xml; charset=utf-8",
                "body": "<?xml version=\"1.0\"?><caps/>"
            }))
        }
        async fn prowlarr_custom_filters_list(&self, principal_key: &str) -> Result<Value> {
            let store = self.prowlarr_custom_filters.lock().unwrap();
            let rows = store.1.get(principal_key).cloned().unwrap_or_default();
            Ok(Value::Array(rows))
        }
        async fn prowlarr_custom_filter_upsert(
            &self,
            principal_key: &str,
            id: Option<i64>,
            mut filter: Value,
        ) -> Result<Value> {
            let mut store = self.prowlarr_custom_filters.lock().unwrap();
            match id {
                None => {
                    store.0 = store.0.saturating_add(1);
                    let new_id = store.0;
                    filter["id"] = json!(new_id);
                    store
                        .1
                        .entry(principal_key.to_string())
                        .or_default()
                        .push(filter.clone());
                    Ok(filter)
                }
                Some(target_id) => {
                    let rows = store.1.get_mut(principal_key).ok_or_else(|| {
                        MonarrError::NotFound(format!("custom filter {target_id} not found"))
                    })?;
                    let slot = rows
                        .iter_mut()
                        .find(|r| r.get("id").and_then(Value::as_i64) == Some(target_id))
                        .ok_or_else(|| {
                            MonarrError::NotFound(format!("custom filter {target_id} not found"))
                        })?;
                    filter["id"] = json!(target_id);
                    *slot = filter.clone();
                    Ok(filter)
                }
            }
        }
        async fn prowlarr_custom_filter_delete(
            &self,
            principal_key: &str,
            id: i64,
        ) -> Result<bool> {
            let mut store = self.prowlarr_custom_filters.lock().unwrap();
            let Some(rows) = store.1.get_mut(principal_key) else {
                return Ok(false);
            };
            let before = rows.len();
            rows.retain(|r| r.get("id").and_then(Value::as_i64) != Some(id));
            Ok(rows.len() != before)
        }
        async fn prowlarr_commands_list(&self) -> Result<Value> {
            let store = self.prowlarr_commands.lock().unwrap();
            let rows: Vec<Value> = store.1.iter().rev().cloned().collect();
            Ok(Value::Array(rows))
        }
        async fn prowlarr_command_get(&self, id: u64) -> Result<Option<Value>> {
            let store = self.prowlarr_commands.lock().unwrap();
            Ok(store
                .1
                .iter()
                .find(|row| row.get("id").and_then(Value::as_u64) == Some(id))
                .cloned())
        }
        async fn prowlarr_command_record(&self, mut entry: Value) -> Result<Value> {
            let mut store = self.prowlarr_commands.lock().unwrap();
            store.0 = store.0.saturating_add(1);
            let id = store.0;
            entry["id"] = json!(id);
            if store.1.len() >= 256 {
                store.1.remove(0);
            }
            store.1.push(entry.clone());
            Ok(entry)
        }
        async fn prowlarr_command_delete(&self, id: u64) -> Result<bool> {
            let mut store = self.prowlarr_commands.lock().unwrap();
            let before = store.1.len();
            store
                .1
                .retain(|row| row.get("id").and_then(Value::as_u64) != Some(id));
            Ok(store.1.len() != before)
        }
    }

    fn app_with_token(ctrl: Arc<BulkMockControl>, token: &str) -> Router {
        let cfg = WebConfig {
            auth_token: Some(SecretString::new(token)),
            ..Default::default()
        };
        let state = WebAppState {
            cfg: cfg.clone(),
            control: ctrl,
            mcp: None,
            events: EventBus::new(16),
        };
        prowlarr_router()
            .with_state(state)
            .layer(Extension(crate::EffectiveWebConfig(cfg.into())))
    }

    fn torznab_app(ctrl: Arc<BulkMockControl>) -> Router {
        let cfg = WebConfig {
            torznab_api_key: Some(SecretString::new("tz-secret")),
            ..Default::default()
        };
        let state = WebAppState {
            cfg,
            control: ctrl,
            mcp: None,
            events: EventBus::new(16),
        };
        torznab_router().with_state(state)
    }

    #[tokio::test]
    async fn prowlarr_indexer_id_download_valid_fetch_and_ssrf_redirect_rejection() {
        let sibling_hits = Arc::new(AtomicUsize::new(0));
        let sibling_hits_c = Arc::clone(&sibling_hits);
        let sibling_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sibling_addr = sibling_listener.local_addr().unwrap();
        let sibling_srv = tokio::spawn(async move {
            let app = Router::new().fallback(move || {
                let c = Arc::clone(&sibling_hits_c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    b"d4:infod1:ai1eee".to_vec()
                }
            });
            let _ = axum::serve(sibling_listener, app).await;
        });

        let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let redir_sibling = format!("http://{sibling_addr}/stolen.torrent?passkey=sib-secret");
        let mock_srv = tokio::spawn(async move {
            let app = Router::new()
                .route(
                    "/ok.torrent",
                    get(|| async { b"d4:infod1:ai1eee".to_vec() }),
                )
                .route("/ok.nzb", get(|| async { "<nzb><file/></nzb>" }))
                .route("/bad.html", get(|| async { "<html>login required</html>" }))
                .route(
                    "/redir-meta",
                    get(|| async {
                        Response::builder()
                            .status(StatusCode::FOUND)
                            .header(
                                header::LOCATION,
                                "http://169.254.169.254/latest/meta-data?apikey=imds-secret",
                            )
                            .body(Body::empty())
                            .unwrap()
                    }),
                )
                .route(
                    "/redir-sibling",
                    get(move || {
                        let target = redir_sibling.clone();
                        async move {
                            Response::builder()
                                .status(StatusCode::FOUND)
                                .header(header::LOCATION, target)
                                .body(Body::empty())
                                .unwrap()
                        }
                    }),
                );
            let _ = axum::serve(mock_listener, app).await;
        });

        let ctrl = Arc::new(BulkMockControl::default());
        *ctrl.indexers.lock().unwrap() = vec![
            json!({
                "id": "idx-local",
                "name": "LocalMock",
                "redacted_url": format!("http://{mock_addr}/api"),
                "enabled": true
            }),
            json!({
                "id": "idx-disabled",
                "name": "DisabledMock",
                "redacted_url": format!("http://{mock_addr}/api"),
                "enabled": false
            }),
        ];

        // 1. Valid base64-encoded direct `.torrent` fetch for owning local mock.
        let b64_torrent = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!("http://{mock_addr}/ok.torrent?passkey=my-secret"));
        let resp = app_with_token(Arc::clone(&ctrl), "dl-key")
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/prowlarr/api/v1/indexer/idx-local/download?link={b64_torrent}&file=Movie.2025"
                    ))
                    .header("x-api-key", "dl-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/x-bittorrent")
        );
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok()),
            Some("attachment; filename=\"Movie.2025.torrent\"")
        );
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), b"d4:infod1:ai1eee");

        // 2. Valid `.nzb` fetch via numeric Prowlarr stable ID.
        let stable = prowlarr_stable_id("idx-local");
        let b64_nzb = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!("http://{mock_addr}/ok.nzb"));
        let nzb_resp = app_with_token(Arc::clone(&ctrl), "dl-key")
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/prowlarr/api/v1/indexer/{stable}/download?link={b64_nzb}&file=Show.S01E01"
                    ))
                    .header("x-api-key", "dl-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(nzb_resp.status(), StatusCode::OK);
        assert_eq!(
            nzb_resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/x-nzb")
        );
        assert_eq!(
            nzb_resp
                .headers()
                .get(header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok()),
            Some("attachment; filename=\"Show.S01E01.nzb\"")
        );

        // 3. Valid opaque `guid` delegates cleanly to ControlPlane::prowlarr_download.
        let guid = "a".repeat(32);
        let guid_resp = app_with_token(Arc::clone(&ctrl), "dl-key")
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/prowlarr/api/v1/indexer/idx-local/download?guid={guid}"
                    ))
                    .header("x-api-key", "dl-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(guid_resp.status(), StatusCode::OK);
        assert_eq!(ctrl.prowlarr_downloads.lock().unwrap().len(), 1);

        // 4. Disabled / unknown indexer -> 404.
        for bad_ix in ["idx-disabled", "no-such-ix"] {
            let r = app_with_token(Arc::clone(&ctrl), "dl-key")
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/prowlarr/api/v1/indexer/{bad_ix}/download?link={b64_torrent}"
                        ))
                        .header("x-api-key", "dl-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "bad_ix={bad_ix}");
        }

        // 5. SSRF (RFC1918, metadata, sibling loopback), embedded creds, bad redirects -> 403, zero secret leak.
        for bad_target in [
            format!("http://{sibling_addr}/stolen.torrent?passkey=leak-sib"),
            format!("http://{mock_addr}/redir-sibling?passkey=leak-own"),
            format!("http://{mock_addr}/redir-meta?passkey=leak-meta"),
            "http://169.254.169.254/latest/meta-data?apikey=leak-imds".to_string(),
            "http://10.0.0.5/file.torrent?passkey=leak-rfc".to_string(),
            format!("http://user:leak-pass@{mock_addr}/ok.torrent"),
            "file:///etc/passwd".to_string(),
        ] {
            let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bad_target);
            let r = app_with_token(Arc::clone(&ctrl), "dl-key")
                .oneshot(
                    Request::builder()
                        .uri(format!(
                            "/prowlarr/api/v1/indexer/idx-local/download?link={encoded}"
                        ))
                        .header("x-api-key", "dl-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "target={bad_target}");
            let body_text = String::from_utf8(
                axum::body::to_bytes(r.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(
                !body_text.contains("leak-") && !body_text.contains("sib-secret"),
                "leaked secret in {body_text}"
            );
        }
        assert_eq!(sibling_hits.load(Ordering::SeqCst), 0);

        // 6. HTML interstitial response is rejected with 502.
        let b64_html = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!("http://{mock_addr}/bad.html"));
        let html_resp = app_with_token(Arc::clone(&ctrl), "dl-key")
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/prowlarr/api/v1/indexer/idx-local/download?link={b64_html}"
                    ))
                    .header("x-api-key", "dl-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(html_resp.status(), StatusCode::BAD_GATEWAY);

        mock_srv.abort();
        sibling_srv.abort();
    }

    #[tokio::test]
    async fn prowlarr_bulk_test_action_customfilter_and_system_task_handlers_work_end_to_end() {
        let ctrl = Arc::new(BulkMockControl::default());
        *ctrl.indexers.lock().unwrap() = vec![
            json!({ "id": "idx-a", "name": "Alpha", "redacted_url": "https://a.example/api", "enabled": true }),
            json!({ "id": "idx-b", "name": "Beta", "redacted_url": "https://b.example/api", "enabled": true }),
        ];
        *ctrl.test_fail_ids.lock().unwrap() = vec!["idx-b".to_string()];
        *ctrl.proxies.lock().unwrap() = vec![json!({
            "id": 10,
            "name": "Socks5GW",
            "implementation": "Socks5",
            "fields": [
                { "name": "host", "value": "192.168.10.2" },
                { "name": "port", "value": 1080 }
            ]
        })];
        *ctrl.apps.lock().unwrap() = vec![json!({
            "id": 20,
            "name": "SonarrLocal",
            "implementation": "Sonarr",
            "fields": [
                { "name": "prowlarrUrl", "value": "http://127.0.0.1:8787" },
                { "name": "baseUrl", "value": "http://127.0.0.1:8989" }
            ]
        })];
        *ctrl.download_clients.lock().unwrap() = vec![json!({
            "id": 30,
            "name": "qBit",
            "protocol": "torrent",
            "implementation": "QBittorrent"
        })];
        *ctrl.notifications.lock().unwrap() = vec![
            json!({ "id": "notif-1", "name": "Discord", "kind": "discord" }),
            json!({ "id": "broken-notif", "name": "Broken", "kind": "webhook" }),
        ];

        let req_json = |method: &str, uri: &str, body: Option<Value>| {
            let ctrl = Arc::clone(&ctrl);
            let method = method.to_string();
            let uri = uri.to_string();
            async move {
                let mut builder = Request::builder()
                    .method(method.as_str())
                    .uri(&uri)
                    .header("x-api-key", "bulk-key");
                let body_val = if let Some(v) = body {
                    builder = builder.header("content-type", "application/json");
                    Body::from(v.to_string())
                } else {
                    Body::empty()
                };
                let resp = app_with_token(ctrl, "bulk-key")
                    .oneshot(builder.body(body_val).unwrap())
                    .await
                    .unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let parsed: Value = serde_json::from_slice(&bytes).unwrap();
                (status, parsed)
            }
        };

        // 1. POST /indexer/testall redacts secret passkeys from failure errors.
        let (st, testall) = req_json("POST", "/prowlarr/api/v1/indexer/testall", None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(testall.as_array().unwrap().len(), 2);
        assert_eq!(testall[0]["isValid"], true);
        assert_eq!(testall[1]["isValid"], false);
        assert!(!testall.to_string().contains("should-redact"));

        // 2. POST /indexer/action/resetCircuit & unknown action -> 400.
        let (st, act) = req_json(
            "POST",
            "/prowlarr/api/v1/indexer/action/resetCircuit",
            Some(json!({ "ids": ["idx-a"] })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(act["resetCount"], 1);
        assert_eq!(ctrl.reset_circuits.lock().unwrap().as_slice(), &["idx-a"]);

        let (st_bad_act, _) = req_json("POST", "/prowlarr/api/v1/indexer/action/evil", None).await;
        assert_eq!(st_bad_act, StatusCode::BAD_REQUEST);

        // 3. PUT & DELETE /indexer/bulk (fail-closed if any ID missing; succeeds when all valid).
        let (st_missing, _) = req_json(
            "PUT",
            "/prowlarr/api/v1/indexer/bulk",
            Some(json!({ "ids": ["idx-a", "missing"], "enable": false })),
        )
        .await;
        assert_eq!(st_missing, StatusCode::NOT_FOUND);
        assert!(ctrl.patched.lock().unwrap().is_empty());

        let (st_put, updated) = req_json(
            "PUT",
            "/prowlarr/api/v1/indexer/bulk",
            Some(json!({ "ids": [prowlarr_stable_id("idx-a"), "idx-b"], "enable": false, "priority": 10 })),
        )
        .await;
        assert_eq!(st_put, StatusCode::OK);
        assert_eq!(updated.as_array().unwrap().len(), 2);
        assert_eq!(ctrl.patched.lock().unwrap().len(), 2);

        let (st_del, del_val) = req_json(
            "DELETE",
            "/prowlarr/api/v1/indexer/bulk",
            Some(json!({ "ids": ["idx-b"] })),
        )
        .await;
        assert_eq!(st_del, StatusCode::OK);
        assert_eq!(del_val["deleted"], 1);
        assert_eq!(ctrl.deleted.lock().unwrap().as_slice(), &["idx-b"]);

        // 4. indexerProxy (camelCase) test/testall/schema & SSRF metadata refusal.
        let (st_pt, pt_val) = req_json(
            "POST",
            "/prowlarr/api/v1/indexerProxy/test",
            Some(json!({ "id": 10 })),
        )
        .await;
        assert_eq!(st_pt, StatusCode::OK);
        assert_eq!(pt_val["isValid"], true);

        let (st_pt_bad, _) = req_json(
            "POST",
            "/prowlarr/api/v1/indexerProxy/test",
            Some(json!({
                "name": "BadMeta",
                "implementation": "Http",
                "fields": [
                    { "name": "host", "value": "169.254.169.254" },
                    { "name": "port", "value": 80 }
                ]
            })),
        )
        .await;
        assert_eq!(st_pt_bad, StatusCode::BAD_REQUEST);

        let (st_pta, pta_val) =
            req_json("POST", "/prowlarr/api/v1/indexerProxy/testall", None).await;
        assert_eq!(st_pta, StatusCode::OK);
        assert_eq!(pta_val[0]["isValid"], true);

        let (st_ps, ps_val) = req_json("GET", "/prowlarr/api/v1/indexerProxy/schema", None).await;
        assert_eq!(st_ps, StatusCode::OK);
        assert!(!ps_val.as_array().unwrap().is_empty());

        // 5. applications test/testall/action, downloadclient test/testall, notification get/test/testall.
        let (st_at, at_val) = req_json("POST", "/prowlarr/api/v1/applications/testall", None).await;
        assert_eq!(st_at, StatusCode::OK);
        assert_eq!(at_val[0]["isValid"], true);

        let (st_aa, aa_val) = req_json(
            "POST",
            "/prowlarr/api/v1/applications/action/getSyncStatus",
            None,
        )
        .await;
        assert_eq!(st_aa, StatusCode::OK);
        assert_eq!(aa_val["applicationCount"], 1);

        let (st_dct, dct_val) =
            req_json("POST", "/prowlarr/api/v1/downloadclient/testall", None).await;
        assert_eq!(st_dct, StatusCode::OK);
        assert_eq!(dct_val[0]["isValid"], true);

        let (st_ng, ng_val) = req_json("GET", "/prowlarr/api/v1/notification/notif-1", None).await;
        assert_eq!(st_ng, StatusCode::OK);
        assert_eq!(ng_val["name"], "Discord");

        let (st_nta, nta_val) =
            req_json("POST", "/prowlarr/api/v1/notification/testall", None).await;
        assert_eq!(st_nta, StatusCode::OK);
        assert_eq!(nta_val[0]["isValid"], true);
        assert_eq!(nta_val[1]["isValid"], false);
        assert_eq!(
            ctrl.tested_notifications.lock().unwrap().as_slice(),
            &["notif-1", "broken-notif"]
        );

        // 6. customfilter CRUD (isolated by distinct principal "bulk-key").
        let (st_cf_c, cf_created) = req_json(
            "POST",
            "/prowlarr/api/v1/customfilter",
            Some(json!({ "type": "indexer", "label": "Private Only", "filters": [{ "key": "privacy", "value": "private" }] })),
        )
        .await;
        assert_eq!(st_cf_c, StatusCode::CREATED);
        let cf_id = cf_created["id"].as_i64().unwrap();

        let (st_cf_g, cf_got) = req_json(
            "GET",
            &format!("/prowlarr/api/v1/customfilter/{cf_id}"),
            None,
        )
        .await;
        assert_eq!(st_cf_g, StatusCode::OK);
        assert_eq!(cf_got["label"], "Private Only");

        let (st_cf_u, cf_upd) = req_json(
            "PUT",
            &format!("/prowlarr/api/v1/customfilter/{cf_id}"),
            Some(json!({ "type": "indexer", "label": "HD Only", "filters": [] })),
        )
        .await;
        assert_eq!(st_cf_u, StatusCode::OK);
        assert_eq!(cf_upd["label"], "HD Only");

        let (st_cf_d, _) = req_json(
            "DELETE",
            &format!("/prowlarr/api/v1/customfilter/{cf_id}"),
            None,
        )
        .await;
        assert_eq!(st_cf_d, StatusCode::OK);

        // 7. command execute/delete & system/task list/get backed by ControlPlane.
        let (st_cmd_c, cmd_created) = req_json(
            "POST",
            "/prowlarr/api/v1/command",
            Some(json!({ "name": "HealthCheck" })),
        )
        .await;
        assert_eq!(st_cmd_c, StatusCode::CREATED);
        let cmd_id = cmd_created["id"].as_u64().unwrap();

        let (st_tasks, tasks) = req_json("GET", "/prowlarr/api/v1/system/task", None).await;
        assert_eq!(st_tasks, StatusCode::OK);
        assert!(!tasks.as_array().unwrap().is_empty());

        let (st_task1, task1) = req_json("GET", "/prowlarr/api/v1/system/task/1", None).await;
        assert_eq!(st_task1, StatusCode::OK);
        assert_eq!(task1["taskName"], "ApplicationIndexerSync");

        let (st_task_missing, _) = req_json("GET", "/prowlarr/api/v1/system/task/999", None).await;
        assert_eq!(st_task_missing, StatusCode::NOT_FOUND);

        let (st_cmd_d, _) = req_json(
            "DELETE",
            &format!("/prowlarr/api/v1/command/{cmd_id}"),
            None,
        )
        .await;
        assert_eq!(st_cmd_d, StatusCode::OK);

        let (st_cmd_gone, _) =
            req_json("GET", &format!("/prowlarr/api/v1/command/{cmd_id}"), None).await;
        assert_eq!(st_cmd_gone, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn jackett_v2_torznab_routes_forward_combinators_with_auth() {
        let ctrl = Arc::new(BulkMockControl::default());
        for uri in [
            "/api/v2.0/indexers/all/results/torznab?t=caps&apikey=tz-secret",
            "/api/v2.0/indexers/idx1,idx2/results/torznab/api?t=caps&apikey=tz-secret",
            "/api/v2.0/indexers/tag:hd+type:private/results/torznab?t=caps&apikey=tz-secret",
            "/torznab/api/v2.0/indexers/idx1,tag:tv/results/torznab?t=caps&apikey=tz-secret",
        ] {
            let resp = torznab_app(Arc::clone(&ctrl))
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "uri={uri}");
        }
        {
            let calls = ctrl.torznab_calls.lock().unwrap();
            assert_eq!(calls.len(), 4);
            assert_eq!(calls[0].0.as_deref(), Some("all"));
            assert_eq!(calls[1].0.as_deref(), Some("idx1,idx2"));
            assert_eq!(calls[2].0.as_deref(), Some("tag:hd+type:private"));
            assert_eq!(calls[3].0.as_deref(), Some("idx1,tag:tv"));
        }

        // Unauthenticated Jackett combinator route fails closed with 401 XML error.
        let unauth = torznab_app(Arc::clone(&ctrl))
            .oneshot(
                Request::builder()
                    .uri("/api/v2.0/indexers/all/results/torznab?t=caps")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    }
}
