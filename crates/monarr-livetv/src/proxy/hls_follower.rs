use crate::proxy::ingest_pipe::add_source_headers;
use crate::transport::playout::FragmentedHls;
use bytes::Bytes;
use monarr_core::{MonarrError, Result};
use monarr_kernel::{
    send_with_ssrf_redirects_with_policy, HttpClientPool, IpScopePolicy, MAX_SSRF_REDIRECT_HOPS,
};
use reqwest::{header, Method, StatusCode};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_MASTER_HOPS: usize = 4;
const MAX_PLAYLIST_BYTES: usize = 2 * 1024 * 1024;
// Relative URIs can expand to the full length of the base URL for each entry.
const MAX_RESOLVED_URL_BYTES: usize = 16 * 1024 * 1024;

/// Failure classification from pure-Rust HLS following.
#[derive(Debug)]
pub enum HlsFollowError {
    /// Playlist uses encryption, separate renditions or an unsupported container,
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
    pub init_url: Option<String>,
    /// Half-open slice of the initialization resource, if specified.
    pub init_range: Option<Range<u64>>,
    /// Half-open slices keyed by media sequence, resolved before live-edge selection.
    pub segment_ranges: HashMap<u64, Range<u64>>,
    pub segments: Vec<(u64, String)>,
}

/// Pure-Rust HLS `.m3u8` follower with strictly monotonic sequence tracking.
/// Resolves master playlists (bounded to 4 hops with cycle detection) to the highest-bandwidth
/// variant, converts clear multiplexed fMP4 files or byte ranges, escalates encrypted
/// or separate renditions, resolves relative URLs against post-redirect final URLs, and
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
    let source = SegmentSource {
        http,
        allow_private,
        user_agent,
        headers,
        read_timeout,
        origin: &source_origin,
        cancel: &cancel,
    };
    let mut init_resource = None;
    let mut fragmented = None;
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

        if playlist_text
            .lines()
            .any(|line| line.trim().starts_with("#EXT-X-SESSION-KEY:"))
        {
            return Err(HlsFollowError::EscalationRequired(
                "encrypted HLS presentation".into(),
            ));
        }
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
        let next_init = parsed.init_url.map(|url| (url, parsed.init_range));
        if initialized && init_resource != next_init {
            return Err(HlsFollowError::EscalationRequired(
                "HLS initialization changed".into(),
            ));
        }
        init_resource = next_init;

        // On initial join, start near the live edge (last 3 segments) and record the exact
        // sequence floor so poll #2 never replays older segments out of order.
        let segments_to_fetch: Vec<(u64, String)> = if !initialized {
            initialized = true;
            let start_idx = if !parsed.endlist && parsed.segments.len() > 3 {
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

            if let Some((url, range)) = &init_resource {
                let init = if fragmented.is_none() {
                    let Some(data) = source
                        .bounded(url, range.as_ref(), FragmentedHls::MAX_INIT)
                        .await?
                    else {
                        return Ok(());
                    };
                    Some(data)
                } else {
                    None
                };
                let Some(segment) = source
                    .bounded(
                        &seg_url,
                        parsed.segment_ranges.get(&seq),
                        FragmentedHls::MAX_MEDIA,
                    )
                    .await?
                else {
                    return Ok(());
                };
                let previous = fragmented.take();
                let job = tokio::task::spawn_blocking(move || {
                    let mut mux = match previous {
                        Some(mux) => mux,
                        None => FragmentedHls::new(init.ok_or("missing HLS initialization")?)?,
                    };
                    let out = mux.push(&segment)?;
                    Ok::<_, Box<dyn std::error::Error + Send + Sync>>((mux, Bytes::from(out)))
                });
                let (mux, mut out) = tokio::select! {
                    _=cancel.cancelled()=>return Ok(()),
                    result=job=>result.map_err(|_|HlsFollowError::StreamError(MonarrError::Parse("HLS conversion worker stopped".into())))?
                        .map_err(|_|HlsFollowError::EscalationRequired("unsupported HLS fMP4 stream".into()))?,
                };
                fragmented = Some(mux);
                while !out.is_empty() {
                    if cancel.is_cancelled() || !on_bytes(out.split_to(out.len().min(188 * 256))) {
                        return Ok(());
                    }
                }
            } else if !source
                .fetch(&seg_url, None, |bytes| Ok(on_bytes(bytes)))
                .await?
            {
                return Ok(());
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

/// Segment requests and initialization requests use the same redirect,
/// header and network checks, even when a playlist points to another host.
struct SegmentSource<'a> {
    http: &'a HttpClientPool,
    allow_private: bool,
    user_agent: Option<&'a str>,
    headers: &'a HashMap<String, String>,
    read_timeout: Duration,
    origin: &'a url::Origin,
    cancel: &'a CancellationToken,
}

impl SegmentSource<'_> {
    async fn fetch(
        &self,
        url: &str,
        range: Option<&Range<u64>>,
        mut emit: impl FnMut(Bytes) -> std::result::Result<bool, HlsFollowError>,
    ) -> std::result::Result<bool, HlsFollowError> {
        let policy = if self.allow_private {
            IpScopePolicy::AllowPrivateButBlockMetadata
        } else {
            IpScopePolicy::PublicOnly
        };
        let same = Url::parse(url).is_ok_and(|u| &u.origin() == self.origin);
        // A provider can supply its own headers. Replace any conflicting range
        // or content coding and apply the same byte selection after a redirect.
        let mut selection = header::HeaderMap::new();
        if let Some(range) = range {
            let value = format!("bytes={}-{}", range.start, range.end - 1);
            selection.insert(header::RANGE, value.parse().map_err(|_| invalid_range())?);
            selection.insert(
                header::ACCEPT_ENCODING,
                header::HeaderValue::from_static("identity"),
            );
        }
        let request = send_with_ssrf_redirects_with_policy(
            self.http,
            Method::GET,
            url,
            policy,
            true,
            MAX_SSRF_REDIRECT_HOPS,
            |rb, origin| {
                add_source_headers(rb, self.user_agent, self.headers, same && origin)
                    .headers(selection.clone())
            },
        );
        let mut resp = tokio::select! {
            _=self.cancel.cancelled()=>return Ok(false),
            res=tokio::time::timeout(self.read_timeout,request)=>res.map_err(|_|HlsFollowError::StreamError(
                MonarrError::Network("HLS segment connect timeout".into())))?.map_err(HlsFollowError::StreamError)?,
        };
        if let Some(range) = range {
            if resp.status() != StatusCode::PARTIAL_CONTENT || !matches_range(resp.headers(), range)
            {
                return Err(invalid_range_reply());
            }
        }
        if !resp.status().is_success() {
            return Err(HlsFollowError::StreamError(MonarrError::Network(format!(
                "HLS segment returned HTTP {}",
                resp.status().as_u16()
            ))));
        }
        loop {
            let chunk = tokio::select! {
                _=self.cancel.cancelled()=>return Ok(false),
                res=tokio::time::timeout(self.read_timeout,resp.chunk())=>res.map_err(|_|HlsFollowError::StreamError(MonarrError::Network("HLS segment read timed out".into())))?
                    .map_err(|e|HlsFollowError::StreamError(MonarrError::Network(format!("HLS segment read error: {}",monarr_kernel::redact_error(&e)))))?,
            };
            let Some(chunk) = chunk else { return Ok(true) };
            if !emit(chunk)? {
                return Ok(false);
            }
        }
    }

    async fn bounded(
        &self,
        url: &str,
        range: Option<&Range<u64>>,
        limit: usize,
    ) -> std::result::Result<Option<Vec<u8>>, HlsFollowError> {
        let expected = range.map(|r| (r.end - r.start) as usize);
        let mut data = Vec::new();
        let complete = self
            .fetch(url, range, |chunk| {
                let next_len = data.len().saturating_add(chunk.len());
                if expected.is_some_and(|size| next_len > size) {
                    return Err(invalid_range_reply());
                }
                if next_len > limit {
                    return Err(HlsFollowError::EscalationRequired(
                        "HLS fragment exceeds buffer limit".into(),
                    ));
                }
                data.extend_from_slice(&chunk);
                Ok(true)
            })
            .await?;
        if complete && expected.is_some_and(|size| data.len() != size) {
            return Err(invalid_range_reply());
        }
        Ok(complete.then_some(data))
    }
}

fn invalid_range() -> HlsFollowError {
    HlsFollowError::StreamError(MonarrError::Parse("invalid HLS byte range".into()))
}

fn invalid_range_reply() -> HlsFollowError {
    HlsFollowError::StreamError(MonarrError::Network(
        "invalid HLS byte range response".into(),
    ))
}

fn decimal(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > 20 || !s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

// RFC 8216 §4.3.2.2. An omitted offset is only defined when the preceding
// media segment in this playlist was a slice of this same resource.
fn parse_range(
    value: &str,
    previous_end: Option<u64>,
    limit: usize,
) -> std::result::Result<Range<u64>, HlsFollowError> {
    let (length, offset) = match value.split_once('@') {
        Some((len, start)) => (len, decimal(start)),
        None => (value, previous_end),
    };
    let start = offset.ok_or_else(invalid_range)?;
    let len = decimal(length)
        .filter(|&n| n > 0 && n <= limit as u64)
        .ok_or_else(invalid_range)?;
    let end = start.checked_add(len).ok_or_else(invalid_range)?;
    Ok(start..end)
}

// A quoted URI may contain commas. Consume entire quoted values, allowing
// either attribute order but never two URIs or two competing ranges.
fn parse_map(mut attrs: &str) -> std::result::Result<(&str, Option<Range<u64>>), HlsFollowError> {
    let mut uri = None;
    let mut range = None;
    loop {
        let (key, value) = attrs.trim().split_once('=').ok_or_else(invalid_range)?;
        let (value, rest) = value
            .strip_prefix('"')
            .and_then(|s| s.split_once('"'))
            .ok_or_else(invalid_range)?;
        match key {
            "URI" if uri.is_none() && !value.is_empty() => uri = Some(value),
            "BYTERANGE" if range.is_none() => {
                range = Some(parse_range(value, None, FragmentedHls::MAX_INIT)?)
            }
            _ => return Err(invalid_range()),
        }
        if rest.is_empty() {
            break;
        }
        attrs = rest.strip_prefix(',').ok_or_else(invalid_range)?;
    }
    Ok((uri.ok_or_else(invalid_range)?, range))
}

// Require one identity-encoded partial representation with the exact requested
// interval. Never treat a server's full-file response as a fragment.
fn matches_range(headers: &header::HeaderMap, range: &Range<u64>) -> bool {
    let mut values = headers.get_all(header::CONTENT_RANGE).iter();
    let Some((unit, spec)) = values
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
    else {
        return false;
    };
    let Some((span, total)) = spec.split_once('/') else {
        return false;
    };
    let Some((start, end)) = span.split_once('-') else {
        return false;
    };
    let mut lengths = headers.get_all(header::CONTENT_LENGTH).iter();
    let supplied = lengths
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(decimal);
    unit.eq_ignore_ascii_case("bytes")
        && values.next().is_none()
        && decimal(start) == Some(range.start)
        && decimal(end) == Some(range.end - 1)
        && (total == "*" || decimal(total).is_some_and(|size| size >= range.end))
        && supplied == Some(range.end - range.start)
        && lengths.next().is_none()
        && headers
            .get_all(header::CONTENT_ENCODING)
            .iter()
            .all(|v| v.as_bytes().eq_ignore_ascii_case(b"identity"))
        && !headers.get_all(header::CONTENT_TYPE).iter().any(|v| {
            v.as_bytes()
                .get(..10)
                .is_some_and(|t| t.eq_ignore_ascii_case(b"multipart/"))
        })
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

/// Parse clear TS or fMP4 media. TS byte ranges, separate renditions, encrypted
/// playlists and fMP4 without initialization still use the compatibility path.
pub fn parse_media_playlist(
    base: &Url,
    playlist: &str,
) -> std::result::Result<ParsedMediaPlaylist, HlsFollowError> {
    let mut target_duration = 4.0f64;
    let mut media_sequence = 0u64;
    let mut endlist = false;
    let mut init_url = None;
    let mut init_range = None;
    let mut pending_range = None;
    let mut segment_ranges = HashMap::<u64, Range<u64>>::new();
    let mut discontinuity = false;
    let mut segments: Vec<(u64, String)> = Vec::new();
    let mut cur_seq: Option<u64> = None;
    let mut resolved_bytes = 0usize;

    for raw in playlist.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let upper = rest.to_ascii_uppercase();
            if upper.trim() != "METHOD=NONE" {
                return Err(HlsFollowError::EscalationRequired(
                    "encrypted HLS playlist (#EXT-X-KEY)".into(),
                ));
            }
            continue;
        }
        if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            if !segments.is_empty() || init_url.is_some() {
                return Err(HlsFollowError::EscalationRequired(
                    "multiple or misplaced HLS maps".into(),
                ));
            }
            let (uri, range) = parse_map(attrs)?;
            init_range = range;
            init_url = Some(
                base.join(uri)
                    .map_err(|_| {
                        HlsFollowError::StreamError(MonarrError::Parse(
                            "invalid HLS initialization URL".into(),
                        ))
                    })?
                    .to_string(),
            );
            continue;
        }
        if line == "#EXT-X-DISCONTINUITY" {
            discontinuity = true;
        }
        if let Some(value) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            if pending_range.replace(value).is_some() {
                return Err(invalid_range());
            }
            continue;
        }
        if line == "#EXT-X-BYTERANGE" {
            return Err(invalid_range());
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
            if cur_seq.is_some() {
                return Err(HlsFollowError::StreamError(MonarrError::Parse(
                    "duplicate or misplaced HLS media sequence".into(),
                )));
            }
            media_sequence = rest.trim().parse::<u64>().map_err(|_| {
                HlsFollowError::StreamError(MonarrError::Parse("invalid HLS media sequence".into()))
            })?;
            cur_seq = Some(media_sequence);
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        let seq = cur_seq.unwrap_or(media_sequence);
        cur_seq = Some(seq.checked_add(1).ok_or_else(|| {
            HlsFollowError::StreamError(MonarrError::Parse("HLS sequence overflow".into()))
        })?);
        let resolved = base.join(line).map_err(|e| {
            HlsFollowError::StreamError(MonarrError::Parse(format!("invalid HLS segment url: {e}")))
        })?;
        if let Some(value) = pending_range.take() {
            if init_url.is_none() {
                return Err(HlsFollowError::EscalationRequired(
                    "HLS byte range without a fragmented MP4 map".into(),
                ));
            }
            let previous_end = segments
                .last()
                .filter(|(_, url)| url == resolved.as_str())
                .and_then(|(previous, _)| segment_ranges.get(previous))
                .map(|r| r.end);
            segment_ranges.insert(
                seq,
                parse_range(value, previous_end, FragmentedHls::MAX_MEDIA)?,
            );
        }
        let path_lower = resolved.path().to_ascii_lowercase();
        if init_url.is_none()
            && [".m4s", ".mp4", ".cmfv", ".cmfa"]
                .iter()
                .any(|ext| path_lower.ends_with(ext))
        {
            return Err(HlsFollowError::EscalationRequired(
                "fMP4 segment without initialization".into(),
            ));
        }
        resolved_bytes = resolved_bytes.saturating_add(resolved.as_str().len());
        if resolved_bytes > MAX_RESOLVED_URL_BYTES || segments.len() >= 65_536 {
            return Err(HlsFollowError::StreamError(MonarrError::Parse(
                "excessive HLS segment list".into(),
            )));
        }
        segments.push((seq, resolved.to_string()));
    }

    if pending_range.is_some() {
        return Err(invalid_range());
    }
    if init_url.is_some() && discontinuity {
        return Err(HlsFollowError::EscalationRequired(
            "discontinuous HLS fragments".into(),
        ));
    }
    Ok(ParsedMediaPlaylist {
        init_url,
        init_range,
        segment_ranges,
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

    #[tokio::test]
    async fn native_transport_clear_fmp4_hls(
    ) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use crate::transport::{live::Live, playout::Playout};
        use axum::{response::Redirect, routing::get, Router};
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../monarr-probe/tests/fixtures/gray-silence.mp4");
        let mut player = Playout::open(std::fs::File::open(fixture)?, 0, 0)?;
        let mut ts = Vec::new();
        while let Some((_, chunk)) = player.next_chunk()? {
            ts.extend(chunk);
        }
        let remux = |bytes: &[u8]| -> std::result::Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
            let mut web = Live::new(true);
            let mut movie = web.push(Some(bytes))?.unwrap_or_default();
            movie.extend(web.push(None)?.unwrap_or_default());
            Ok(movie)
        };
        let mut init = remux(&ts)?;
        let index = init
            .windows(4)
            .position(|w| w == b"moof")
            .ok_or("no media fragment")?;
        let media = init.split_off(index - 4);
        // A second origin serves one resource with an unrelated prefix, a
        // map, and a media fragment. Only the source gets the provider token.
        let split = 5 + init.len();
        let data = Bytes::from([vec![0; 5], init.clone(), media.clone()].concat());
        let total = data.len();
        let ranged = format!(
            "#EXTM3U\n#EXT-X-MAP:BYTERANGE=\"{}@5\",URI=\"../combined.mp4?key=a,b\"\n\
             #EXTINF:2,\n#EXT-X-BYTERANGE:{}@{split}\n../combined.mp4?key=a,b\n#EXT-X-ENDLIST\n",
            init.len(),
            media.len()
        );
        let ignored = ranged.replace("combined.mp4", "ignored.mp4");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let cdn_url = format!("http://{}/data", listener.local_addr()?);
        let cdn = Router::new().route(
            "/data",
            get(move |headers: header::HeaderMap| async move {
                use axum::response::IntoResponse;
                let ranges = headers.get_all(header::RANGE);
                if headers.contains_key("x-source-token")
                    || headers[header::ACCEPT_ENCODING] != "identity"
                    || ranges.iter().count() != 1
                {
                    return StatusCode::FORBIDDEN.into_response();
                }
                let requested = &headers[header::RANGE];
                let span = if requested == format!("bytes=5-{}", split - 1).as_str() {
                    5..split
                } else if requested == format!("bytes={split}-{}", total - 1).as_str() {
                    split..total
                } else {
                    return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                };
                let content = format!("bytes {}-{}/{total}", span.start, span.end - 1);
                (
                    StatusCode::PARTIAL_CONTENT,
                    [(header::CONTENT_RANGE, content)],
                    data.slice(span),
                )
                    .into_response()
            }),
        );
        let cdn_server = tokio::spawn(async move { axum::serve(listener, cdn).await });
        let app = Router::new()
            .route("/live/channel.m3u8", get(|| async {
                "#EXTM3U\n#EXT-X-MAP:URI=\"../init.mp4\"\n#EXTINF:2,\npart.m4s\n#EXT-X-ENDLIST\n"
            }))
            .route("/init.mp4", get(move || async move { init }))
            .route("/live/part.m4s", get(move || async move { media }))
            .route("/live/sliced.m3u8", get(move || async move { ranged }))
            .route("/live/ignored.m3u8", get(move || async move { ignored }))
            .route("/ignored.mp4", get(|| async { "whole resource" }))
            .route("/combined.mp4", get(move |h: header::HeaderMap| async move {
                assert_eq!(h["x-source-token"], "secret");
                assert_eq!(h.get_all(header::RANGE).iter().count(), 1);
                assert_eq!(h[header::ACCEPT_ENCODING], "identity");
                Redirect::temporary(&cdn_url)
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}/live", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let headers = HashMap::from([
            ("x-source-token".into(), "secret".into()),
            ("range".into(), "bytes=0-1".into()),
            ("accept-encoding".into(), "gzip".into()),
        ]);
        let pool = HttpClientPool::new()?;
        for path in ["channel", "sliced", "ignored"] {
            let mut output = Vec::new();
            let followed = follow_hls_playlist(
                &pool,
                &format!("{base}/{path}.m3u8"),
                true,
                None,
                &headers,
                Duration::from_secs(5),
                Duration::from_secs(5),
                CancellationToken::new(),
                |chunk| {
                    output.extend_from_slice(&chunk);
                    true
                },
            )
            .await;
            if path == "ignored" {
                assert!(matches!(followed, Err(HlsFollowError::StreamError(_))));
                assert!(output.is_empty());
            } else {
                followed.unwrap();
                assert_eq!(remux(&output)?, remux(&ts)?);
            }
        }
        server.abort();
        cdn_server.abort();
        Ok(())
    }

    #[test]
    fn native_transport_hls_ranges_require_the_previous_resource() {
        let base = Url::parse("https://cdn.example/live/index.m3u8").unwrap();
        let manifest = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n\
                        #EXT-X-MAP:URI=\"c.mp4\",BYTERANGE=\"24@0\"\n";
        let parse = |body: &str| parse_media_playlist(&base, &format!("{manifest}{body}"));
        let parsed = parse("#EXT-X-BYTERANGE:5@24\nc.mp4\n#EXT-X-BYTERANGE:3\n./c.mp4\n").unwrap();
        assert_eq!(parsed.init_range, Some(0..24));
        assert_eq!(parsed.segment_ranges[&7], 24..29);
        assert_eq!(parsed.segment_ranges[&8], 29..32);
        for bad in [
            "#EXT-X-BYTERANGE:1\nc.mp4",
            "#EXT-X-BYTERANGE:5@24\nc.mp4\n#EXT-X-BYTERANGE:3\nc.mp4?a",
            "#EXT-X-BYTERANGE:5@24\nc.mp4\nc.mp4\n#EXT-X-BYTERANGE:3\nc.mp4",
            "#EXT-X-BYTERANGE:5@24\n#EXT-X-BYTERANGE:1@4\nc.mp4",
            "#EXT-X-BYTERANGE:5@24",
            "#EXT-X-BYTERANGE:0@24\nc.mp4",
            "#EXT-X-BYTERANGE:+2@24\nc.mp4",
            "#EXT-X-BYTERANGE:16777217@24\nc.mp4",
            "#EXT-X-BYTERANGE:2@18446744073709551615\nc.mp4",
        ] {
            assert!(
                matches!(parse(bad), Err(HlsFollowError::StreamError(_))),
                "{bad}"
            );
        }
        assert!(parse_map("URI=\"m\",BYTERANGE=\"1048577@0\"").is_err());
        assert!(parse_map("URI=\"m\",BYTERANGE=\"4\"").is_err());
        assert!(parse_map("URI=\"m\",URI=\"n\"").is_err());
    }

    #[test]
    fn native_transport_hls_validates_partial_content() {
        let mut headers = header::HeaderMap::new();
        headers.insert(header::CONTENT_LENGTH, "4".parse().unwrap());
        for value in ["bytes 5-8/9", "bytes 5-8/*"] {
            headers.insert(header::CONTENT_RANGE, value.parse().unwrap());
            assert!(matches_range(&headers, &(5..9)));
        }
        for value in [
            "bytes 5-8/8",
            "bytes 4-7/9",
            "bytes 5-9/10",
            "bytes */9",
            "items 5-8/9",
        ] {
            headers.insert(header::CONTENT_RANGE, value.parse().unwrap());
            assert!(!matches_range(&headers, &(5..9)));
        }
        headers.insert(header::CONTENT_RANGE, "bytes 5-8/9".parse().unwrap());
        headers.append(header::CONTENT_RANGE, "bytes 5-8/9".parse().unwrap());
        assert!(!matches_range(&headers, &(5..9)));
        headers.insert(header::CONTENT_RANGE, "bytes 5-8/9".parse().unwrap());
        headers.insert(header::CONTENT_LENGTH, "3".parse().unwrap());
        assert!(!matches_range(&headers, &(5..9)));
        headers.insert(header::CONTENT_LENGTH, "4".parse().unwrap());
        headers.insert(header::CONTENT_ENCODING, "gzip".parse().unwrap());
        assert!(!matches_range(&headers, &(5..9)));
        headers.remove(header::CONTENT_ENCODING);
        headers.insert(
            header::CONTENT_TYPE,
            "multipart/byteranges".parse().unwrap(),
        );
        assert!(!matches_range(&headers, &(5..9)));
        headers.remove(header::CONTENT_TYPE);
        headers.remove(header::CONTENT_LENGTH);
        assert!(!matches_range(&headers, &(5..9)));
    }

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
