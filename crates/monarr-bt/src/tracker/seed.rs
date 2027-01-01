//! A private seed owner grants peer access on the strength of the tracker
//! response. Ordinary tracker parsing intentionally permits partial results.
use super::*;
use reqwest::header::{HeaderMap, RETRY_AFTER};

const MAX_INTERVAL: u64 = 7 * 86_400;

pub(super) fn check_request(
    params: &AnnounceParams,
    guarded: bool,
    proxy: Option<&str>,
) -> Result<()> {
    let denied = || MonarrError::Policy("private seed tracker request refused".into());
    let raw = &params.announce_url;
    if !params.is_private
        || params.left != 0
        || params.event == AnnounceEvent::Completed
        || params.announce_dual_stack_ip
        || crate::net_guard::non_empty_opt(proxy).is_some()
        || params
            .key
            .as_ref()
            .is_some_and(|key| !key.bytes().all(|b| b.is_ascii_alphanumeric()))
        || params.tracker_id.as_ref().is_some_and(|id| id.len() > 512)
        || raw.len() > 4096
        || raw.trim() != raw
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return Err(denied());
    }
    let url = url::Url::parse(raw).map_err(|_| denied())?;
    let approved = if guarded {
        url.scheme() == "https"
    } else {
        url.scheme() == "http"
            && url.port().unwrap_or(0) >= 1024
            && url.host() == Some(url::Host::Ipv4(Ipv4Addr::LOCALHOST))
    };
    if !approved
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.query_pairs().any(|(name, _)| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "info_hash"
                    | "peer_id"
                    | "port"
                    | "uploaded"
                    | "downloaded"
                    | "left"
                    | "corrupt"
                    | "compact"
                    | "no_peer_id"
                    | "numwant"
                    | "key"
                    | "trackerid"
                    | "event"
                    | "ip"
                    | "ipv4"
                    | "ipv6"
                    | "supportcrypto"
                    | "requirecrypto"
            )
        })
    {
        return Err(denied());
    }
    Ok(())
}

fn failure(status: u16, retry: TrackerRetryDirective) -> AnnounceOutcome {
    // A tracker can echo the passkey, request target or private IPs verbatim.
    AnnounceOutcome::Failure(TrackerFailure {
        reason: "private seed tracker refused".into(),
        retry,
        http_status: Some(status),
        tracker_directed: matches!(retry, TrackerRetryDirective::AfterSecs(_)),
    })
}

pub(super) async fn response(resp: reqwest::Response, event: AnnounceEvent) -> AnnounceOutcome {
    let status = resp.status().as_u16();
    let declined = || failure(status, TrackerRetryDirective::Never);
    if !matches!(status, 200 | 204 | 429 | 503) {
        return declined();
    }
    let Some(wait) = retry_after(resp.headers()) else {
        return declined();
    };
    let Ok(body) = read_http_body_capped(resp, MAX_TRACKER_RESPONSE_BYTES).await else {
        return declined();
    };
    parse(status, event, &body, wait)
}

// Keep the longest valid instruction. An invalid or unrepresentable delay
// must not fall through to a shorter, locally chosen backoff.
fn retry_after(headers: &HeaderMap) -> Option<u64> {
    let mut wait = 0;
    for header in headers.get_all(RETRY_AFTER) {
        let text = header.to_str().ok()?.trim();
        let seconds = if text.bytes().all(|b| b.is_ascii_digit()) {
            text.parse::<u64>().ok()?
        } else {
            let date = DateTime::parse_from_rfc2822(text).ok()?.with_timezone(&Utc);
            let remaining = (date - Utc::now()).to_std().unwrap_or_default();
            remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0)
        };
        wait = wait.max(seconds.max(60));
    }
    Some(wait)
}

fn retry(status: u16, wait: u64) -> Option<AnnounceOutcome> {
    let directive = if wait > 0 {
        // Both monotonic scheduling and the durable unixepoch()+wait+1
        // journal must be able to represent the complete requested wait.
        Instant::now().checked_add(Duration::from_secs(wait))?;
        Utc::now()
            .timestamp()
            .checked_add(i64::try_from(wait).ok()?)?
            .checked_add(1)?;
        TrackerRetryDirective::AfterSecs(wait)
    } else if matches!(status, 429 | 503) {
        TrackerRetryDirective::Backoff
    } else {
        TrackerRetryDirective::Never
    };
    Some(failure(status, directive))
}

fn fatal(text: &str, status: u16) -> bool {
    let lower = text.to_ascii_lowercase();
    classify_fatal_failure_reason(text, Some(status)) == TrackerRetryDirective::Never
        || [
            "denied",
            "forbidden",
            "unauthorized",
            "unauthorised",
            "not authorised",
            "banned",
            "declined",
            "do not retry",
            "never retry",
            "no retry",
            "no-retry",
        ]
        .iter()
        .any(|word| lower.contains(word))
}

fn parse(status: u16, event: AnnounceEvent, body: &[u8], wait: u64) -> AnnounceOutcome {
    checked(status, event, body, wait)
        .unwrap_or_else(|| failure(status, TrackerRetryDirective::Never))
}

// None is a definitive refusal. Never salvage some peers from an ambiguous
// reply, and never retry a malformed refusal as though it were a server outage.
fn checked(status: u16, event: AnnounceEvent, body: &[u8], wait: u64) -> Option<AnnounceOutcome> {
    let stopped = event == AnnounceEvent::Stopped;
    if status == 204 && stopped && body.is_empty() {
        if wait > 0 {
            return retry(status, wait);
        }
        return decoded_http_announce(&BencodeValue::Dict(Default::default()), Some(status)).ok();
    }
    let busy = matches!(status, 429 | 503);
    if busy && body != b"de" && !matches!(body, [b'd', b'0'..=b'9', ..]) {
        // Ordinary HTTP rate limits and outages often have no tracker body.
        let text = std::str::from_utf8(body).ok()?;
        // "de" also encodes an empty dictionary. Only disambiguate familiar
        // outage words, keeping arbitrary trailing bytes a hard refusal.
        if text.starts_with("de")
            && !matches!(
                text.split([' ', '\t', '\r', '\n', ':', ',', '.']).next(),
                Some("deferred" | "delay" | "delayed" | "dependency" | "degraded")
            )
        {
            return None;
        }
        if fatal(text, status) || text.contains("failure reason") || text.contains("8:retry in") {
            return None;
        }
        return retry(status, wait);
    }
    let val = decode(body).ok()?;
    val.as_dict()?;
    // The bounded decoder accepts unordered dictionaries. Sorting keys
    // changes no lengths, but collapsing any duplicate (even nested), removing
    // trailing bytes or canonicalizing a number can only shorten the encoding.
    if val.encode().len() != body.len() {
        return None;
    }
    if let Some(reason) = val.dict_get("failure reason") {
        let reason = reason.as_str()?.trim();
        if reason.is_empty() || fatal(reason, status) {
            return None;
        }
        let minutes = match val.dict_get("retry in") {
            Some(BencodeValue::Int(n)) if *n > 0 => *n as u64,
            Some(_) => return None, // Includes explicit BEP 31 "never".
            None => 0,
        };
        return retry(status, wait.max(minutes.checked_mul(60)?));
    }
    if val.dict_get("retry in").is_some() {
        return None;
    }
    if busy {
        return retry(status, wait);
    }
    if status != 200 {
        return None;
    }
    let count = validate_success(&val, stopped)?;
    let AnnounceOutcome::Ok(reply) = decoded_http_announce(&val, Some(status)).ok()? else {
        return None;
    };
    // The common decoder skips unusable IPs, missing fields and zero ports.
    if reply.peers.len() != count {
        return None;
    }
    // A successful interval only schedules a live refresh. An explicit
    // Retry-After also binds cancellation and restart, so send it through
    // the durable wait path before authorizing any of the listed peers.
    if wait > 0 {
        let interval = if val.dict_get("interval").is_some() {
            reply.interval
        } else {
            0
        };
        return retry(
            status,
            wait.max(interval).max(reply.min_interval.unwrap_or(0)),
        );
    }
    Some(AnnounceOutcome::Ok(reply))
}

fn validate_success(val: &BencodeValue, stopped: bool) -> Option<usize> {
    for key in ["interval", "min interval"] {
        match val.dict_get(key) {
            Some(value) => {
                if !(1..=MAX_INTERVAL).contains(&u64::try_from(value.as_int()?).ok()?) {
                    return None;
                }
            }
            None if key == "interval" && !stopped => return None,
            None => {}
        }
    }
    for key in ["complete", "incomplete"] {
        if let Some(v) = val.dict_get(key) {
            u32::try_from(v.as_int()?).ok()?;
        }
    }
    if let Some(id) = val.dict_get("tracker id") {
        if id.as_bytes()?.len() > 512 {
            return None;
        }
    }
    if let Some(warning) = val.dict_get("warning message") {
        warning.as_str()?;
    }
    let v6 = val.dict_get("peers6");
    let count = match val.dict_get("peers") {
        Some(BencodeValue::Bytes(bytes)) if bytes.len().is_multiple_of(6) => bytes.len() / 6,
        Some(BencodeValue::List(peers)) => {
            for peer in peers {
                if let Some(id) = peer.dict_get("peer id") {
                    if id.as_bytes()?.len() != 20 {
                        return None;
                    }
                }
            }
            peers.len()
        }
        None if stopped || v6.is_some() => 0,
        _ => return None,
    };
    match v6 {
        Some(BencodeValue::Bytes(bytes)) if bytes.len().is_multiple_of(18) => {
            Some(count + bytes.len() / 18)
        }
        None => Some(count),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
