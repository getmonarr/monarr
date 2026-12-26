use crate::playout::{
    resolve_epg_programmes_with_playout, try_open_playout_stream_response, PlayoutStreamOutput,
};
use crate::protocols::auth::{
    authenticate_client_token, extract_peer_ip, format_channel_number, is_token_active_and_scoped,
    load_authorized_channel_for_token, load_scoped_channels, normalize_base_url,
    resolve_effective_stream_profile, unauthorized_response, ClientProtocolScope, ScopedChannel,
};
use crate::protocols::hdhr::set_live_stream_headers;
use crate::proxy::{read_live_hls_segment_for_profile, ClientConnectMeta, SubscribeOutcome};
use crate::LiveTvEngine;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, Extensions, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use chrono::{TimeZone, Utc};
use flate2::write::GzEncoder;
use flate2::Compression;
use monarr_core::escape_xml;
use monarr_db::livetv::LiveTvClientTokenRow;
use serde::Deserialize;
use std::io::Write;

#[derive(Debug, Default, Deserialize)]
struct LiveStreamQuery {
    #[serde(default)]
    client_id: Option<String>,
}

pub fn m3u_out_router(engine: LiveTvEngine) -> Router {
    Router::new()
        .route("/livetv/m3u/{token}", get(serve_m3u_playlist))
        .route("/livetv/epg/{token_ext}", get(serve_xmltv_epg))
        .route(
            "/livetv/stream/{token}/{channel_id}",
            get(serve_live_stream).head(serve_live_stream),
        )
        .route(
            "/livetv/hls/{token}/{channel_id}/{segment}",
            get(serve_live_hls_segment),
        )
        .route("/livetv/logo/{logo_sig}/{logo_id}", get(serve_signed_logo))
        .with_state(engine)
}

async fn serve_m3u_playlist(
    State(engine): State<LiveTvEngine>,
    AxumPath(token): AxumPath<String>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let peer_ip = extract_peer_ip(&ext);
    let tok =
        match authenticate_client_token(engine.db(), &token, ClientProtocolScope::M3u, peer_ip)
            .await
        {
            Ok(Some(t)) => t,
            Ok(None) => return unauthorized_response("unauthorized"),
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    monarr_kernel::redact_error(&e),
                )
                    .into_response()
            }
        };

    let channels = match load_scoped_channels(
        engine.db(),
        tok.profile_id.as_deref(),
        tok.allow_adult_groups,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let base_url = normalize_base_url(engine.config().hdhr_base_url.as_deref(), &headers);
    let m3u = render_tokenized_m3u(&engine, &base_url, &token, &channels);

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "audio/x-mpegurl; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        m3u,
    )
        .into_response()
}

pub fn render_tokenized_m3u(
    engine: &LiveTvEngine,
    base_url: &str,
    raw_token: &str,
    channels: &[ScopedChannel],
) -> String {
    let safe_base = sanitize_m3u_url(base_url);
    let safe_base_attr = escape_m3u_attr(&safe_base);
    let safe_token = sanitize_m3u_url(raw_token);
    let mut out = format!("#EXTM3U url-tvg=\"{safe_base_attr}/livetv/epg/{safe_token}.xml.gz\"\n");
    for sc in channels {
        let ch = &sc.channel;
        let chno = format_channel_number(sc.effective_number);
        let group_name = sc
            .group
            .as_ref()
            .map(|g| g.name.as_str())
            .unwrap_or("Live TV");
        let tvg_id = &ch.id;
        let logo_attr = if ch.logo_url_hint.is_some() {
            let logo_path = engine.logos().signed_logo_path(&ch.id);
            format!(
                " tvg-logo=\"{safe_base_attr}{}\"",
                escape_m3u_attr(&sanitize_m3u_url(&logo_path))
            )
        } else {
            String::new()
        };
        let catchup_attr = if let Some(mode) = ch.catchup_mode.as_deref().filter(|s| !s.is_empty())
        {
            format!(
                " catchup=\"{}\" catchup-days=\"{}\"",
                escape_m3u_attr(mode),
                ch.catchup_days.max(0)
            )
        } else {
            String::new()
        };
        out.push_str(&format!(
            "#EXTINF:-1 tvg-id=\"{}\" tvg-name=\"{}\" tvg-chno=\"{}\"{logo_attr} group-title=\"{}\"{catchup_attr},{}\n\
             {safe_base}/livetv/stream/{safe_token}/{}\n",
            escape_m3u_attr(tvg_id),
            escape_m3u_attr(&ch.name),
            chno,
            escape_m3u_attr(group_name),
            sanitize_m3u_text(&ch.name),
            sanitize_m3u_url(&ch.id),
        ));
    }
    out
}

async fn serve_xmltv_epg(
    State(engine): State<LiveTvEngine>,
    AxumPath(token_ext): AxumPath<String>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let (raw_token, gzip_requested) = if let Some(tok) = token_ext.strip_suffix(".xml.gz") {
        (tok, true)
    } else if let Some(tok) = token_ext.strip_suffix(".xml") {
        (tok, false)
    } else {
        return (
            StatusCode::NOT_FOUND,
            "expected <token>.xml or <token>.xml.gz",
        )
            .into_response();
    };

    let peer_ip = extract_peer_ip(&ext);
    let tok =
        match authenticate_client_token(engine.db(), raw_token, ClientProtocolScope::M3u, peer_ip)
            .await
        {
            Ok(Some(t)) => t,
            Ok(None) => return unauthorized_response("unauthorized"),
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    monarr_kernel::redact_error(&e),
                )
                    .into_response()
            }
        };

    let channels = match load_scoped_channels(
        engine.db(),
        tok.profile_id.as_deref(),
        tok.allow_adult_groups,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let base_url = normalize_base_url(engine.config().hdhr_base_url.as_deref(), &headers);
    let xml = match render_xmltv_for_channels(&engine, &base_url, &channels).await {
        Ok(x) => x,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    if gzip_requested {
        let compressed = match tokio::task::spawn_blocking(move || {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
            encoder.write_all(xml.as_bytes())?;
            encoder.finish()
        })
        .await
        {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(_)) | Err(_) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, "gzip encode failed").into_response();
            }
        };
        (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/gzip"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            compressed,
        )
            .into_response()
    } else {
        (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/xml; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            xml,
        )
            .into_response()
    }
}

pub async fn render_xmltv_for_channels(
    engine: &LiveTvEngine,
    base_url: &str,
    channels: &[ScopedChannel],
) -> monarr_core::Result<String> {
    let now_utc = Utc::now().timestamp();
    let window_start = now_utc
        .saturating_sub(i64::from(engine.config().default_retention_past_hours.max(1)) * 3600);
    let window_end = now_utc
        .saturating_add(i64::from(engine.config().default_retention_future_hours.max(1)) * 3600);

    let raw_channels: Vec<_> = channels.iter().map(|sc| sc.channel.clone()).collect();
    let (prog_map, _) = resolve_epg_programmes_with_playout(
        engine,
        &raw_channels,
        window_start,
        window_end,
        20_000,
    )
    .await?;

    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tv generator-info-name=\"Monarr LiveTV\">\n",
    );

    for sc in channels {
        let ch = &sc.channel;
        let xml_chan_id = &ch.id;
        out.push_str(&format!(
            "  <channel id=\"{}\">\n    <display-name>{}</display-name>\n",
            escape_xml(xml_chan_id),
            escape_xml(&ch.name)
        ));
        if ch.logo_url_hint.is_some() {
            let logo_path = engine.logos().signed_logo_path(&ch.id);
            out.push_str(&format!(
                "    <icon src=\"{}\" />\n",
                escape_xml(&format!("{base_url}{logo_path}"))
            ));
        }
        out.push_str("  </channel>\n");
    }

    for sc in channels {
        let ch = &sc.channel;
        let xml_chan_id = &ch.id;
        if let Some(progs) = prog_map.get(&ch.id) {
            for p in progs {
                let start_fmt = format_xmltv_utc(p.start_utc);
                let stop_fmt = format_xmltv_utc(p.stop_utc);
                out.push_str(&format!(
                    "  <programme start=\"{start_fmt}\" stop=\"{stop_fmt}\" channel=\"{}\">\n    <title>{}</title>\n",
                    escape_xml(xml_chan_id),
                    escape_xml(&p.title)
                ));
                if let Some(sub) = &p.subtitle {
                    out.push_str(&format!("    <sub-title>{}</sub-title>\n", escape_xml(sub)));
                }
                if let Some(desc) = &p.description {
                    out.push_str(&format!("    <desc>{}</desc>\n", escape_xml(desc)));
                }
                if let Some(cat) = &p.category {
                    out.push_str(&format!("    <category>{}</category>\n", escape_xml(cat)));
                }
                out.push_str("  </programme>\n");
            }
        }
    }

    out.push_str("</tv>\n");
    Ok(out)
}

async fn serve_live_stream(
    State(engine): State<LiveTvEngine>,
    AxumPath((token, channel_id)): AxumPath<(String, String)>,
    Query(query): Query<LiveStreamQuery>,
    method: Method,
    ext: Extensions,
) -> Response {
    let peer_ip = extract_peer_ip(&ext);
    let clean_channel_id = channel_id.strip_suffix(".ts").unwrap_or(&channel_id);

    let (tok_opt, channel, client_name, protocol, requested_session_id, owner_key, max_streams) =
        if token.starts_with("jfs_") {
            let Some(req_cid) = query.client_id.as_deref() else {
                return unauthorized_response("unauthorized");
            };
            let Some(grant) =
                engine
                    .hub()
                    .verify_jf_stream_token(&token, clean_channel_id, Some(req_cid))
            else {
                return unauthorized_response("unauthorized");
            };
            if !engine
                .hub()
                .is_jf_live_stream_active(&grant.sid, &grant.owner, clean_channel_id)
                .await
            {
                return unauthorized_response("unauthorized");
            }
            let (tok_opt, profile_id, allow_adult): (
                Option<LiveTvClientTokenRow>,
                Option<String>,
                bool,
            ) = if let Some(tok_id) = grant.owner.strip_prefix("tok:") {
                let Ok(Some(t)) = engine.db().get_livetv_client_token(tok_id).await else {
                    return unauthorized_response("unauthorized");
                };
                if !is_token_active_and_scoped(&t, ClientProtocolScope::M3u, peer_ip) {
                    return unauthorized_response("unauthorized");
                }
                let pid = t.profile_id.clone();
                let adult = t.allow_adult_groups;
                (Some(t), pid, adult)
            } else if engine.jellyfin_auth_token().is_some() && grant.owner == "jf-server" {
                (None, None, true)
            } else {
                return unauthorized_response("unauthorized");
            };

            let ch = match load_authorized_channel_for_token(
                engine.db(),
                clean_channel_id,
                profile_id.as_deref(),
                allow_adult,
            )
            .await
            {
                Ok(Some(c)) => c,
                Ok(None) => return (StatusCode::NOT_FOUND, "channel not found").into_response(),
                Err(e) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
                }
            };
            let cname = tok_opt
                .as_ref()
                .map(|t| t.name.clone())
                .unwrap_or_else(|| "Jellyfin".into());
            let max_s = tok_opt
                .as_ref()
                .map(|t| u32::try_from(t.max_concurrent_streams.max(1)).unwrap_or(2))
                .unwrap_or(4);
            (
                tok_opt,
                ch,
                cname,
                "jellyfin".to_string(),
                Some(grant.sid),
                Some(grant.owner),
                max_s,
            )
        } else {
            let tok = match authenticate_client_token(
                engine.db(),
                &token,
                ClientProtocolScope::M3u,
                peer_ip,
            )
            .await
            {
                Ok(Some(t)) => t,
                Ok(None) => return unauthorized_response("unauthorized"),
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        monarr_kernel::redact_error(&e),
                    )
                        .into_response()
                }
            };

            let ch = match load_authorized_channel_for_token(
                engine.db(),
                clean_channel_id,
                tok.profile_id.as_deref(),
                tok.allow_adult_groups,
            )
            .await
            {
                Ok(Some(c)) => c,
                Ok(None) => return (StatusCode::NOT_FOUND, "channel not found").into_response(),
                Err(e) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
                }
            };

            let cname = tok.name.clone();
            let owner = format!("tok:{}", tok.id);
            let max_s = u32::try_from(tok.max_concurrent_streams.max(1)).unwrap_or(2);
            (
                Some(tok),
                ch,
                cname,
                "m3u".to_string(),
                query.client_id,
                Some(owner),
                max_s,
            )
        };

    if let Some(resp) = try_open_playout_stream_response(
        &engine,
        &channel,
        PlayoutStreamOutput::MpegTs,
        method == Method::HEAD,
    )
    .await
    {
        return resp;
    }

    // HEAD acquires 0 upstream slots.
    if method == Method::HEAD {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::OK;
        set_live_stream_headers(resp.headers_mut());
        return resp;
    }

    let channel_profile = if let Some(pid) = tok_opt.as_ref().and_then(|t| t.profile_id.as_deref())
    {
        engine
            .db()
            .get_livetv_channel_profile(pid)
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    let stream_profile = match resolve_effective_stream_profile(
        engine.db(),
        &channel,
        tok_opt.as_ref(),
        channel_profile.as_ref(),
    )
    .await
    {
        Ok(p) => p,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let meta = ClientConnectMeta {
        token_id: tok_opt.as_ref().map(|t| t.id.clone()),
        client_name,
        client_ip: peer_ip
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "unknown".into()),
        protocol,
        max_concurrent_streams: max_streams,
        is_admin: false,
        requested_session_id,
        owner_key,
        priority: 0,
    };

    let ready_timeout =
        std::time::Duration::from_secs(stream_profile.startup_timeout_secs.clamp(2, 60) as u64);
    match engine
        .hub()
        .subscribe_channel_ready(&channel, &stream_profile, meta, ready_timeout)
        .await
    {
        Ok(SubscribeOutcome::Stream(handle)) => {
            let mut resp = Response::new(Body::from_stream(handle.into_byte_stream()));
            *resp.status_mut() = StatusCode::OK;
            set_live_stream_headers(resp.headers_mut());
            resp
        }
        Ok(SubscribeOutcome::Redirect(target)) => {
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::FOUND;
            if let Ok(val) = HeaderValue::from_str(target.as_str()) {
                resp.headers_mut().insert(header::LOCATION, val);
            }
            resp
        }
        Err(monarr_core::MonarrError::RateLimited { retry_after_ms }) => {
            let secs = (retry_after_ms / 1000).max(1);
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                format!("rate limited; retry after {retry_after_ms}ms"),
            )
                .into_response();
            if let Ok(hv) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, hv);
            }
            resp
        }
        Err(monarr_core::MonarrError::Parse(msg)) => (StatusCode::BAD_REQUEST, msg).into_response(),
        Err(monarr_core::MonarrError::Policy(msg)) => {
            (StatusCode::SERVICE_UNAVAILABLE, msg).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, monarr_kernel::redact_error(&e)).into_response(),
    }
}

async fn serve_live_hls_segment(
    State(engine): State<LiveTvEngine>,
    AxumPath((token, channel_id, segment)): AxumPath<(String, String, String)>,
    ext: Extensions,
) -> Response {
    let peer_ip = extract_peer_ip(&ext);
    let Ok(Some(tok)) =
        authenticate_client_token(engine.db(), &token, ClientProtocolScope::M3u, peer_ip).await
    else {
        return unauthorized_response("unauthorized");
    };

    let ch = match load_authorized_channel_for_token(
        engine.db(),
        &channel_id,
        tok.profile_id.as_deref(),
        tok.allow_adult_groups,
    )
    .await
    {
        Ok(Some(c)) => c,
        Ok(None) => return (StatusCode::NOT_FOUND, "segment not found").into_response(),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                monarr_kernel::redact_error(&e),
            )
                .into_response()
        }
    };

    let channel_profile = if let Some(pid) = tok.profile_id.as_deref() {
        engine
            .db()
            .get_livetv_channel_profile(pid)
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    let stream_profile = match resolve_effective_stream_profile(
        engine.db(),
        &ch,
        Some(&tok),
        channel_profile.as_ref(),
    )
    .await
    {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                monarr_kernel::redact_error(&e),
            )
                .into_response()
        }
    };

    // Cold-start HLS session on playlist request so FFmpeg produces segments instead of 404.
    if segment.ends_with(".m3u8")
        && stream_profile.output_format.eq_ignore_ascii_case("hls")
        && !engine
            .hub()
            .has_active_session(&ch.id, &stream_profile.id)
            .await
    {
        let meta = ClientConnectMeta {
            token_id: Some(tok.id.clone()),
            client_name: tok.name.clone(),
            client_ip: peer_ip
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "unknown".into()),
            protocol: "hls".into(),
            max_concurrent_streams: u32::try_from(tok.max_concurrent_streams.max(1)).unwrap_or(2),
            is_admin: false,
            requested_session_id: None,
            owner_key: Some(format!("tok:{}", tok.id)),
            priority: 0,
        };
        let wait_timeout =
            std::time::Duration::from_secs(stream_profile.startup_timeout_secs.clamp(2, 60) as u64);
        match engine
            .hub()
            .subscribe_channel_ready(&ch, &stream_profile, meta, wait_timeout)
            .await
        {
            Ok(SubscribeOutcome::Stream(handle)) => {
                // Keep a short-lived idle lease so subsequent segment fetches find the running producer.
                let hold_secs = stream_profile.read_timeout_secs.clamp(10, 60) as u64;
                tokio::spawn(async move {
                    let _keepalive = handle;
                    tokio::time::sleep(std::time::Duration::from_secs(hold_secs)).await;
                });
            }
            Ok(SubscribeOutcome::Redirect(_)) => {}
            Err(monarr_core::MonarrError::RateLimited { retry_after_ms }) => {
                let secs = (retry_after_ms / 1000).max(1);
                let mut resp = (
                    StatusCode::TOO_MANY_REQUESTS,
                    format!("rate limited; retry after {retry_after_ms}ms"),
                )
                    .into_response();
                if let Ok(hv) = HeaderValue::from_str(&secs.to_string()) {
                    resp.headers_mut().insert(header::RETRY_AFTER, hv);
                }
                return resp;
            }
            Err(e) => {
                return (StatusCode::BAD_GATEWAY, monarr_kernel::redact_error(&e)).into_response()
            }
        }
    }

    match read_live_hls_segment_for_profile(
        engine.data_dir(),
        &ch.id,
        Some(&stream_profile.id),
        &segment,
    )
    .await
    {
        Ok((bytes, ct)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, ct),
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        Err(monarr_core::MonarrError::Parse(msg)) => (StatusCode::BAD_REQUEST, msg).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "segment not found").into_response(),
    }
}

pub(crate) fn extract_vod_poster_url(metadata_json: &str) -> Option<String> {
    let meta: serde_json::Value = serde_json::from_str(metadata_json).ok()?;
    for key in ["stream_icon", "cover"] {
        if let Some(raw) = meta.get(key).and_then(serde_json::Value::as_str) {
            let trimmed = raw.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

async fn serve_signed_logo(
    State(engine): State<LiveTvEngine>,
    AxumPath((logo_sig, logo_id)): AxumPath<(String, String)>,
) -> Response {
    if !engine.logos().verify_logo_sig(&logo_id, &logo_sig) {
        return (StatusCode::FORBIDDEN, "invalid logo signature").into_response();
    }

    let (logo_url, allow_private) = if let Some(vod_id) = logo_id.strip_prefix("vod_") {
        let Some(mapping) = engine
            .db()
            .get_livetv_vod_mapping(vod_id)
            .await
            .ok()
            .flatten()
            .filter(|m| m.enabled)
        else {
            return (StatusCode::NOT_FOUND, "poster not found").into_response();
        };
        let Some(url) = extract_vod_poster_url(&mapping.metadata_json) else {
            return (StatusCode::NOT_FOUND, "vod item has no poster").into_response();
        };
        let allow_priv = engine
            .db()
            .get_livetv_source(&mapping.source_id)
            .await
            .ok()
            .flatten()
            .is_some_and(|s| s.allow_private_ip);
        (url, allow_priv)
    } else {
        let Some(channel) = engine
            .db()
            .get_livetv_channel(&logo_id)
            .await
            .ok()
            .flatten()
        else {
            return (StatusCode::NOT_FOUND, "logo not found").into_response();
        };
        let Some(url) = channel
            .logo_url_hint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return (StatusCode::NOT_FOUND, "channel has no logo").into_response();
        };
        // Determine whether the channel's primary source explicitly permits private IP fetches.
        let allow_priv = if let Ok(bound) = engine
            .db()
            .list_livetv_channel_bound_streams(&channel.id)
            .await
        {
            if let Some(first) = bound.first() {
                engine
                    .db()
                    .get_livetv_source(&first.stream.source_id)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|s| s.allow_private_ip)
            } else {
                false
            }
        } else {
            false
        };
        (url, allow_priv)
    };

    match engine
        .logos()
        .get_or_fetch_logo(&logo_id, &logo_url, allow_private)
        .await
    {
        Ok((bytes, ct)) => {
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = StatusCode::OK;
            if let Ok(ct_val) = HeaderValue::from_str(&ct) {
                resp.headers_mut().insert(header::CONTENT_TYPE, ct_val);
            }
            resp.headers_mut().insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            resp.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=86400"),
            );
            resp
        }
        Err(monarr_core::MonarrError::Parse(msg)) => {
            (StatusCode::UNSUPPORTED_MEDIA_TYPE, msg).into_response()
        }
        Err(monarr_core::MonarrError::Policy(msg)) => (StatusCode::FORBIDDEN, msg).into_response(),
        Err(_) => (StatusCode::BAD_GATEWAY, "failed fetching logo").into_response(),
    }
}

pub fn format_xmltv_utc(ts: i64) -> String {
    Utc.timestamp_opt(ts, 0)
        .single()
        .unwrap_or_else(Utc::now)
        .format("%Y%m%d%H%M%S +0000")
        .to_string()
}

pub fn escape_m3u_attr(s: &str) -> String {
    s.replace('"', "'").replace(['\r', '\n', '\0'], " ")
}

/// Strip CR/LF/NUL from M3U `#EXTINF` display labels so playlist directives cannot be injected.
pub fn sanitize_m3u_text(s: &str) -> String {
    s.replace(['\r', '\n', '\0'], " ")
}

/// Strip CR/LF/NUL from M3U URL lines so extra playlist lines/directives cannot be injected.
pub fn sanitize_m3u_url(s: &str) -> String {
    s.replace(['\r', '\n', '\0'], "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m3u_sanitizers_strip_newlines_and_null_bytes() {
        let injected = "News\r\n#EXTVLCOPT:network-caching=0\nhttp://evil.invalid/x.ts\0";
        let label = sanitize_m3u_text(injected);
        assert!(!label.contains('\n') && !label.contains('\r') && !label.contains('\0'));
        let url = sanitize_m3u_url("http://example.com/a\r\n#EXTINF:-1,Evil\0");
        assert!(!url.contains('\n') && !url.contains('\r') && !url.contains('\0'));
    }
}
