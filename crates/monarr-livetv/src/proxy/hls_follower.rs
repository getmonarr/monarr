use bytes::Bytes;
use monarr_core::{MonarrError, Result};
use monarr_kernel::{
    send_with_ssrf_redirects_with_policy, HttpClientPool, IpScopePolicy, MAX_SSRF_REDIRECT_HOPS,
};
use reqwest::Method;
use std::collections::VecDeque;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_SEEN_SEQUENCES: usize = 64;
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
    pub segments: Vec<(u64, String)>,
}

/// Pure-Rust HLS `.m3u8` follower with bounded 64-entry `VecDeque<u64>` seen-sequence tracker.
/// Resolves master playlists to the highest-bandwidth variant, detects encrypted or `.m4s`
/// playlists (escalating to `ffmpeg_remux`), and streams MPEG-TS segment bytes into `on_bytes`.
#[allow(clippy::too_many_arguments)]
pub async fn follow_hls_playlist<F>(
    http: &HttpClientPool,
    initial_url: &str,
    allow_private: bool,
    user_agent: Option<&str>,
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

    let mut seen: VecDeque<u64> = VecDeque::with_capacity(MAX_SEEN_SEQUENCES);
    let mut first_fetch = true;
    let mut stale_polls = 0u32;

    loop {
        if cancel.is_cancelled() {
            return Ok(());
        }

        let timeout = if first_fetch {
            startup_timeout
        } else {
            read_timeout
        };
        let playlist_text = tokio::time::timeout(
            timeout,
            fetch_text(http, media_url.as_str(), allow_private, user_agent),
        )
        .await
        .map_err(|_| {
            HlsFollowError::StreamError(MonarrError::Network("HLS playlist fetch timed out".into()))
        })?
        .map_err(HlsFollowError::StreamError)?;

        // Master playlist? Select highest-bandwidth variant and re-fetch immediately.
        if playlist_text.contains("#EXT-X-STREAM-INF") {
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

        // On initial join, start near the live edge (last 3 segments) so playback is live.
        let start_idx = if seen.is_empty() && parsed.segments.len() > 3 {
            parsed.segments.len() - 3
        } else {
            0
        };

        let mut fetched_any = false;
        for (seq, seg_url) in parsed.segments.iter().skip(start_idx) {
            if cancel.is_cancelled() {
                return Ok(());
            }
            if seen.contains(seq) {
                continue;
            }
            if seen.len() >= MAX_SEEN_SEQUENCES {
                seen.pop_front();
            }
            seen.push_back(*seq);
            fetched_any = true;

            let policy = if allow_private {
                IpScopePolicy::AllowPrivateButBlockMetadata
            } else {
                IpScopePolicy::PublicOnly
            };
            let mut resp = tokio::time::timeout(
                read_timeout,
                send_with_ssrf_redirects_with_policy(
                    http,
                    Method::GET,
                    seg_url,
                    policy,
                    true,
                    MAX_SSRF_REDIRECT_HOPS,
                    |mut rb, _| {
                        if let Some(ua) = user_agent.filter(|s| !s.trim().is_empty()) {
                            rb = rb.header(reqwest::header::USER_AGENT, ua);
                        }
                        rb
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
                                    "HLS segment read error: {e}"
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

/// Parse an HLS media playlist, returning `EscalationRequired` on encrypted keys or fMP4/m4s segments.
pub fn parse_media_playlist(
    base: &Url,
    playlist: &str,
) -> std::result::Result<ParsedMediaPlaylist, HlsFollowError> {
    let mut target_duration = 4.0f64;
    let mut media_sequence = 0u64;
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
        segments,
    })
}

async fn fetch_text(
    http: &HttpClientPool,
    url: &str,
    allow_private: bool,
    user_agent: Option<&str>,
) -> Result<String> {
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
        |mut rb, _| {
            if let Some(ua) = user_agent.filter(|s| !s.trim().is_empty()) {
                rb = rb.header(reqwest::header::USER_AGENT, ua);
            }
            rb
        },
    )
    .await?;

    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "HLS playlist returned HTTP {}",
            resp.status().as_u16()
        )));
    }

    let mut buf = Vec::with_capacity(8192);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| MonarrError::Network(format!("HLS playlist read failed: {e}")))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_PLAYLIST_BYTES {
            return Err(MonarrError::Parse(
                "HLS playlist exceeds 2 MiB limit".into(),
            ));
        }
        buf.extend_from_slice(&chunk);
    }

    String::from_utf8(buf)
        .map_err(|e| MonarrError::Parse(format!("HLS playlist not valid UTF-8: {e}")))
}
