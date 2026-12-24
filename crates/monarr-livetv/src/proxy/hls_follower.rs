use crate::proxy::ingest_pipe::add_source_headers;
use bytes::Bytes;
use monarr_core::{MonarrError, Result};
use monarr_kernel::{
    send_with_ssrf_redirects_with_policy, HttpClientPool, IpScopePolicy, MAX_SSRF_REDIRECT_HOPS,
};
use reqwest::Method;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_MASTER_HOPS: usize = 4;
const MAX_PLAYLIST_BYTES: usize = 2 * 1024 * 1024;

/// Failure classification from pure-Rust HLS following.
#[derive(Debug)]
pub enum HlsFollowError {
    /// Playlist uses encryption (`#EXT-X-KEY` != `NONE`) or fMP4/CMAF (`.m4s`/`#EXT-X-MAP`),
    /// requiring transparent escalation to `ffmpeg_remux`.
    EscalationRequired(String),
    /// Standard transport/parse/timeout error triggering failover.
    StreamError(MonarrError),
}

#[derive(Debug, Clone)]
pub struct ParsedMediaPlaylist {
    pub target_duration_secs: f64,
    pub media_sequence: u64,
    pub endlist: bool,
    pub segments: Vec<(u64, String)>,
}

/// Pure-Rust HLS `.m3u8` follower with strictly monotonic sequence tracking.
/// Resolves master playlists (bounded to 4 hops with cycle detection) to the highest-bandwidth
/// variant, detects encrypted, `.m4s`, `#EXT-X-BYTERANGE`, or demuxed `#EXT-X-MEDIA` playlists
/// (escalating to `ffmpeg_remux`), resolves relative URLs against post-redirect final URLs, and
/// streams MPEG-TS segment bytes into `on_bytes`. `headers` only go to the origin of `initial_url`.
#[allow(clippy::too_many_arguments)]
pub async fn follow_hls_playlist<F>(
    http: &HttpClientPool,
    initial_url: &str,
    allow_private: bool,
    user_agent: Option<&str>,
    headers: &HashMap<String, String>,
    startup_timeout: Duration,
    read_timeout: Duration,
    cancel: CancellationToken,
    mut on_bytes: F,
) -> std::result::Result<(), HlsFollowError>
where
    F: FnMut(Bytes) -> bool,
{
    let mut media_url = Url::parse(initial_url).map_err(|e| {
        HlsFollowError::StreamError(MonarrError::Parse(format!("invalid HLS URL: {e}")))
    })?;

    let source_origin = media_url.origin();
    let mut last_emitted_seq: Option<u64> = None;
    let mut initialized = false;
    let mut first_fetch = true;
    let mut stale_polls = 0u32;
    let mut master_hops = 0usize;
    let mut visited_masters: HashSet<String> = HashSet::new();

    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }

        let timeout = if first_fetch {
            startup_timeout
        } else {
            read_timeout
        };
        let (final_url, playlist_text) = tokio::time::timeout(
            timeout,
            fetch_text(
                http,
                media_url.as_str(),
                allow_private,
                user_agent,
                headers,
                media_url.origin() == source_origin,
            ),
        )
        .await
        .map_err(|_| {
            HlsFollowError::StreamError(MonarrError::Network("HLS playlist fetch timed out".into()))
        })?
        .map_err(HlsFollowError::StreamError)?;
        media_url = final_url;

        // Master playlist? Select highest-bandwidth variant with bounded hop & cycle detection.
        if playlist_text.contains("#EXT-X-STREAM-INF") {
            if playlist_text.lines().any(|l| {
                let t = l.trim();
                t.starts_with("#EXT-X-MEDIA:") && t.to_ascii_uppercase().contains("URI=")
            }) {
                return Err(HlsFollowError::EscalationRequired(
                    "demuxed HLS media rendition (#EXT-X-MEDIA with URI)".into(),
                ));
            }
            if !visited_masters.insert(media_url.to_string()) {
                return Err(HlsFollowError::StreamError(MonarrError::Parse(
                    "HLS master playlist redirect cycle detected".into(),
                )));
            }
            master_hops += 1;
            if master_hops > MAX_MASTER_HOPS {
                return Err(HlsFollowError::StreamError(MonarrError::Parse(format!(
                    "HLS master playlist exceeded {MAX_MASTER_HOPS} hops"
                ))));
            }
            let variant = select_best_variant(&media_url, &playlist_text).ok_or_else(|| {
                HlsFollowError::StreamError(MonarrError::Parse(
                    "HLS master playlist contained no usable variants".into(),
                ))
            })?;
            media_url = variant;
            continue;
        }

        let parsed = parse_media_playlist(&media_url, &playlist_text)?;
        first_fetch = false;

        // On initial join, start near the live edge (last 3 segments) and record the exact
        // sequence floor so poll #2 never replays older segments out of order.
        let segments_to_fetch: Vec<(u64, String)> = if !initialized {
            initialized = true;
            let start_idx = if parsed.segments.len() > 3 {
                parsed.segments.len() - 3
            } else {
                0
            };
            if let Some(&(first_seq, _)) = parsed.segments.get(start_idx) {
                last_emitted_seq = first_seq.checked_sub(1);
            }
            parsed.segments[start_idx..].to_vec()
        } else {
            parsed
                .segments
                .into_iter()
                .filter(|(seq, _)| last_emitted_seq.is_none_or(|last| *seq > last))
                .collect()
        };

        let mut fetched_any = false;
        for (seq, seg_url) in segments_to_fetch {
            if cancel.is_cancelled() {
                return Ok(());
            }
            last_emitted_seq = Some(last_emitted_seq.map_or(seq, |prev| prev.max(seq)));
            fetched_any = true;

            let policy = if allow_private {
                IpScopePolicy::AllowPrivateButBlockMetadata
            } else {
                IpScopePolicy::PublicOnly
            };
            let to_source = Url::parse(&seg_url).is_ok_and(|u| u.origin() == source_origin);
            let mut resp = tokio::time::timeout(
                read_timeout,
                send_with_ssrf_redirects_with_policy(
                    http,
                    Method::GET,
                    &seg_url,
                    policy,
                    true,
                    MAX_SSRF_REDIRECT_HOPS,
                    |rb, same_origin| {
                        add_source_headers(rb, user_agent, headers, to_source && same_origin)
                    },
                ),
            )
            .await
            .map_err(|_| {
                HlsFollowError::StreamError(MonarrError::Network(
                    "HLS segment connect timeout".into(),
                ))
            })?
            .map_err(HlsFollowError::StreamError)?;

            if !resp.status().is_success() {
                return Err(HlsFollowError::StreamError(MonarrError::Network(format!(
                    "HLS segment returned HTTP {}",
                    resp.status().as_u16()
                ))));
            }

            loop {
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    chunk_res = tokio::time::timeout(read_timeout, resp.chunk()) => {
                        match chunk_res {
                            Ok(Ok(Some(chunk))) => {
                                if !on_bytes(chunk) {
                                    return Ok(());
                                }
                            }
                            Ok(Ok(None)) => break,
                            Ok(Err(e)) => {
                                return Err(HlsFollowError::StreamError(MonarrError::Network(format!(
                                    "HLS segment read error: {}",
                                    monarr_kernel::redact_error(&e)
                                ))));
                            }
                            Err(_) => {
                                return Err(HlsFollowError::StreamError(MonarrError::Network(
                                    "HLS segment read timed out".into()
                                )));
                            }
                        }
                    }
                }
            }
        }

        if parsed.endlist {
            return Ok(());
        }

        if fetched_any {
            stale_polls = 0;
        } else {
            stale_polls += 1;
            if stale_polls >= 6 {
                return Err(HlsFollowError::StreamError(MonarrError::Network(
                    "HLS media playlist stalled (no new segments)".into(),
                )));
            }
        }

        let poll_secs = (parsed.target_duration_secs * 0.5).clamp(0.5, 3.0);
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            _ = tokio::time::sleep(Duration::from_secs_f64(poll_secs)) => {}
        }
    }
}

/// Select the highest-bandwidth stream variant from an HLS master playlist.
pub fn select_best_variant(base: &Url, playlist: &str) -> Option<Url> {
    let mut best: Option<(u64, Url)> = None;
    let mut pending_bw: Option<u64> = None;

    for raw in playlist.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let mut bw = 0u64;
            for part in rest.split(',') {
                if let Some((k, v)) = part.split_once('=') {
                    if k.trim().eq_ignore_ascii_case("BANDWIDTH") {
                        bw = v.trim().parse::<u64>().unwrap_or(0);
                    }
                }
            }
            pending_bw = Some(bw);
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some(bw) = pending_bw.take() {
            if let Ok(resolved) = base.join(line) {
                if best.as_ref().is_none_or(|(b, _)| bw >= *b) {
                    best = Some((bw, resolved));
                }
            }
        }
    }

    best.map(|(_, u)| u)
}

/// Parse an HLS media playlist, returning `EscalationRequired` on encrypted keys, byterange,
/// demuxed media renditions, or fMP4/m4s segments.
pub fn parse_media_playlist(
    base: &Url,
    playlist: &str,
) -> std::result::Result<ParsedMediaPlaylist, HlsFollowError> {
    let mut target_duration = 4.0f64;
    let mut media_sequence = 0u64;
    let mut endlist = false;
    let mut segments: Vec<(u64, String)> = Vec::new();
    let mut cur_seq: Option<u64> = None;

    for raw in playlist.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let upper = rest.to_ascii_uppercase();
            if !upper.contains("METHOD=NONE") {
                return Err(HlsFollowError::EscalationRequired(
                    "encrypted HLS playlist (#EXT-X-KEY)".into(),
                ));
            }
            continue;
        }
        if line.starts_with("#EXT-X-MAP:") {
            return Err(HlsFollowError::EscalationRequired(
                "fMP4/CMAF HLS playlist (#EXT-X-MAP)".into(),
            ));
        }
        if line.starts_with("#EXT-X-BYTERANGE:") {
            return Err(HlsFollowError::EscalationRequired(
                "byterange HLS playlist (#EXT-X-BYTERANGE)".into(),
            ));
        }
        if line.starts_with("#EXT-X-MEDIA:") && line.to_ascii_uppercase().contains("URI=") {
            return Err(HlsFollowError::EscalationRequired(
                "demuxed HLS media rendition (#EXT-X-MEDIA)".into(),
            ));
        }
        if line == "#EXT-X-ENDLIST" {
            endlist = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            if let Ok(d) = rest.trim().parse::<f64>() {
                if d.is_finite() && d > 0.0 {
                    target_duration = d;
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            if let Ok(seq) = rest.trim().parse::<u64>() {
                media_sequence = seq;
                cur_seq = Some(seq);
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        let seq = cur_seq.unwrap_or(media_sequence + segments.len() as u64);
        cur_seq = Some(seq + 1);
        let resolved = base.join(line).map_err(|e| {
            HlsFollowError::StreamError(MonarrError::Parse(format!("invalid HLS segment url: {e}")))
        })?;
        let path_lower = resolved.path().to_ascii_lowercase();
        if path_lower.ends_with(".m4s")
            || path_lower.ends_with(".mp4")
            || path_lower.ends_with(".cmfv")
        {
            return Err(HlsFollowError::EscalationRequired(format!(
                "fMP4 segment '{path_lower}' requires ffmpeg_remux"
            )));
        }
        segments.push((seq, resolved.to_string()));
    }

    Ok(ParsedMediaPlaylist {
        target_duration_secs: target_duration,
        media_sequence,
        endlist,
        segments,
    })
}

async fn fetch_text(
    http: &HttpClientPool,
    url: &str,
    allow_private: bool,
    user_agent: Option<&str>,
    headers: &HashMap<String, String>,
    to_source: bool,
) -> Result<(Url, String)> {
    let policy = if allow_private {
        IpScopePolicy::AllowPrivateButBlockMetadata
    } else {
        IpScopePolicy::PublicOnly
    };
    let mut resp = send_with_ssrf_redirects_with_policy(
        http,
        Method::GET,
        url,
        policy,
        false,
        MAX_SSRF_REDIRECT_HOPS,
        |rb, same_origin| add_source_headers(rb, user_agent, headers, to_source && same_origin),
    )
    .await?;

    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "HLS playlist returned HTTP {}",
            resp.status().as_u16()
        )));
    }

    let final_url = resp.url().clone();
    let mut buf = Vec::with_capacity(8192);
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        MonarrError::Network(format!(
            "HLS playlist read failed: {}",
            monarr_kernel::redact_error(&e)
        ))
    })? {
        if buf.len().saturating_add(chunk.len()) > MAX_PLAYLIST_BYTES {
            return Err(MonarrError::Parse(
                "HLS playlist exceeds 2 MiB limit".into(),
            ));
        }
        buf.extend_from_slice(&chunk);
    }

    let text = String::from_utf8(buf)
        .map_err(|e| MonarrError::Parse(format!("HLS playlist not valid UTF-8: {e}")))?;
    Ok((final_url, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_media_playlist_escalates_byterange_media_uri_and_resolves_base() {
        let base = Url::parse("https://cdn.example/live/edge/index.m3u8").unwrap();
        let ok = parse_media_playlist(
            &base,
            "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:4,\nseg100.ts\n#EXTINF:4,\nseg101.ts\n#EXT-X-ENDLIST\n",
        )
        .unwrap();
        assert!(ok.endlist);
        assert_eq!(ok.segments.len(), 2);
        assert_eq!(ok.segments[0].0, 100);
        assert_eq!(ok.segments[0].1, "https://cdn.example/live/edge/seg100.ts");
        assert_eq!(ok.segments[1].0, 101);

        assert!(matches!(
            parse_media_playlist(&base, "#EXTM3U\n#EXT-X-BYTERANGE:1000@0\nseg.ts\n",),
            Err(HlsFollowError::EscalationRequired(_))
        ));
        assert!(matches!(
            parse_media_playlist(
                &base,
                "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"audio.m3u8\"\n",
            ),
            Err(HlsFollowError::EscalationRequired(_))
        ));
    }
}
