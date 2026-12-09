/// Tracker domains belonging to BroadcasTheNet (BTN), which require a staff-whitelisted
/// external BitTorrent client (such as qBittorrent) verified against BTN's client whitelist.
pub const IMMUTABLE_BTN_TRACKER_DOMAINS: &[&str] = &["broadcasthe.net", "landof.tv"];

/// Tracker domains belonging to PassThePopcorn (PTP), which enforce PTP's stricter client whitelist.
pub const IMMUTABLE_PTP_TRACKER_DOMAINS: &[&str] = &["passthepopcorn.me"];

/// Strict-whitelist private tracker domains requiring an external whitelisted BitTorrent
/// client verified against tracker version policies.
pub const STRICT_WHITELIST_TRACKER_DOMAINS: &[&str] =
    &["broadcasthe.net", "landof.tv", "passthepopcorn.me"];

/// Canonical BTN unconditionally forbidden release groups (single source of truth shared across
/// scoring, maker preflight, and racer filters; match case-insensitively).
pub const BTN_FORBIDDEN_GROUPS_UNCONDITIONAL: &[&str] = &[
    "3LTON",
    "4yEo",
    "7VFr33104D",
    "AFG",
    "AniHLS",
    "AnimeRG",
    "AniURL",
    "DeadFish",
    "ELiTE",
    "eSc",
    "EVO",
    "FENiX",
    "FGT",
    "FUM",
    "GalaxyTV",
    "HAiKU",
    "Hi10",
    "ION10",
    "JIVE",
    "LOAD",
    "MeGusta",
    "mSD",
    "NhaNc3",
    "NOIVTC",
    "PlaySD",
    "playXD",
    "Pr1M371M3",
    "RAPiDCOWS",
    "REsuRRecTioN",
    "RMTeam",
    "SPASM",
    "Telly",
    "TM",
    "URANiME",
    "W45Ps",
    "xRed",
    "XS",
    "ZKBL",
    "ZmN",
    "ZMNT",
    "[Oj]",
];

/// Returns `true` when `group` matches any entry in [`BTN_FORBIDDEN_GROUPS_UNCONDITIONAL`]
/// (trimmed, ASCII case-insensitive).
pub fn is_btn_forbidden_group_unconditional(group: &str) -> bool {
    let trimmed = group.trim();
    !trimmed.is_empty()
        && BTN_FORBIDDEN_GROUPS_UNCONDITIONAL
            .iter()
            .any(|g| g.eq_ignore_ascii_case(trimmed))
}

/// Strict BTN zero-HTML-crawling guard using structured `url::Url` parsing.
/// For any host matching an immutable BTN tracker domain (`broadcasthe.net`, `landof.tv`,
/// or subdomains), permits **only** HTTP(S) URLs with exact path `/torrents.php` and an
/// exact `action=download` query pair (rejecting parameter pollution such as duplicate
/// conflicting `action` parameters, fragments, or alternate endpoints).
/// Non-BTN HTTP(S) URLs pass untouched.
pub fn assert_safe_btn_download_url(raw_url: &str) -> crate::Result<()> {
    let parsed = url::Url::parse(raw_url.trim()).map_err(|_| {
        crate::MonarrError::Policy("BTN anti-scraping guard: invalid download URL".into())
    })?;
    let Some(host) = parsed.host_str() else {
        return Err(crate::MonarrError::Policy(
            "BTN anti-scraping guard: download URL missing host".into(),
        ));
    };
    if !is_immutable_btn_tracker_domain(host) {
        return Ok(());
    }
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(crate::MonarrError::Policy(
            "BTN anti-scraping guard: refusing non-HTTP(S) BTN URL".into(),
        ));
    }
    if parsed.path() != "/torrents.php" {
        return Err(crate::MonarrError::Policy(
            "BTN anti-scraping guard: refusing non-download BTN HTML URL".into(),
        ));
    }
    let mut saw_download_action = false;
    for (k, v) in parsed.query_pairs() {
        if k.eq_ignore_ascii_case("action") {
            if k == "action" && v == "download" {
                saw_download_action = true;
            } else {
                return Err(crate::MonarrError::Policy(
                    "BTN anti-scraping guard: refusing non-download BTN HTML URL".into(),
                ));
            }
        }
    }
    if !saw_download_action {
        return Err(crate::MonarrError::Policy(
            "BTN anti-scraping guard: refusing non-download BTN HTML URL".into(),
        ));
    }
    Ok(())
}

fn normalize_host_or_domain(raw: &str, strip_leading_dot: bool) -> String {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix('[') {
        if let Some((inside, _)) = rest.split_once(']') {
            s = inside;
        }
    } else if let Some((head, port)) = s.rsplit_once(':') {
        if !head.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) {
            s = head;
        }
    }
    let s = s.trim().trim_end_matches('.');
    let s = if strip_leading_dot {
        s.trim_start_matches('.')
    } else {
        s
    };
    s.to_ascii_lowercase()
}

/// Returns `true` when `host` equals `domain` or is a subdomain of `domain`
/// (case-insensitive, trailing-dot safe, and optional `:port`-stripping).
pub fn host_matches_domain(host: &str, domain: &str) -> bool {
    let h = normalize_host_or_domain(host, false);
    let d = normalize_host_or_domain(domain, true);
    !d.is_empty() && (h == d || h.ends_with(&format!(".{d}")))
}

/// Returns `true` when `host` matches an immutable BTN tracker domain (`broadcasthe.net` or `landof.tv`).
pub fn is_immutable_btn_tracker_domain(host: &str) -> bool {
    IMMUTABLE_BTN_TRACKER_DOMAINS
        .iter()
        .any(|domain| host_matches_domain(host, domain))
}

/// Returns `true` when `host` matches an immutable PTP tracker domain (`passthepopcorn.me`).
pub fn is_immutable_ptp_tracker_domain(host: &str) -> bool {
    IMMUTABLE_PTP_TRACKER_DOMAINS
        .iter()
        .any(|domain| host_matches_domain(host, domain))
}

/// Returns `true` when `host` matches any strict-whitelist tracker domain (`broadcasthe.net`, `landof.tv`, `passthepopcorn.me`).
pub fn is_strict_whitelist_tracker_domain(host: &str) -> bool {
    STRICT_WHITELIST_TRACKER_DOMAINS
        .iter()
        .any(|domain| host_matches_domain(host, domain))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_matches_domain_and_btn_strict_helpers_enforce_boundaries() {
        assert!(host_matches_domain("landof.tv", "landof.tv"));
        assert!(host_matches_domain("TRACKER.LANDOF.TV.", "landof.tv"));
        assert!(host_matches_domain("tracker.landof.tv.:8443", "landof.tv"));
        assert!(host_matches_domain(
            "sub.passthepopcorn.me",
            ".passthepopcorn.me."
        ));
        assert!(!host_matches_domain("evil-landof.tv", "landof.tv"));
        assert!(!host_matches_domain("landof.tv.evil.com", "landof.tv"));
        assert!(!host_matches_domain("", "landof.tv"));
        assert!(!host_matches_domain("landof.tv", ""));

        assert!(is_immutable_btn_tracker_domain("broadcasthe.net"));
        assert!(is_immutable_btn_tracker_domain("irc.broadcasthe.net."));
        assert!(is_immutable_btn_tracker_domain("tracker.landof.tv:443"));
        assert!(!is_immutable_btn_tracker_domain("passthepopcorn.me"));
        assert!(!is_immutable_btn_tracker_domain("notbroadcasthe.net"));

        assert!(is_strict_whitelist_tracker_domain("broadcasthe.net"));
        assert!(is_strict_whitelist_tracker_domain("landof.tv"));
        assert!(is_strict_whitelist_tracker_domain(
            "please.passthepopcorn.me"
        ));
        assert!(!is_strict_whitelist_tracker_domain(
            "fake-passthepopcorn.me"
        ));
    }

    #[test]
    fn btn_download_url_guard_and_forbidden_groups_ssot() {
        // Valid BTN download URLs (exact /torrents.php + exact action=download query pair).
        assert!(assert_safe_btn_download_url(
            "https://broadcasthe.net/torrents.php?action=download&id=12345&authkey=ak&torrent_pass=tp"
        )
        .is_ok());
        assert!(assert_safe_btn_download_url(
            "https://www.broadcasthe.net./torrents.php?id=99&action=download"
        )
        .is_ok());
        // Non-BTN URLs pass through untouched.
        assert!(
            assert_safe_btn_download_url("https://passthepopcorn.me/torrents.php?id=1").is_ok()
        );

        // Unsafe BTN URLs must fail closed (HTML browse/details, spoofed query/fragment, HPP).
        for bad in [
            "not-a-url",
            "https://broadcasthe.net/",
            "https://broadcasthe.net/index.php",
            "https://broadcasthe.net/series.php?id=1&action=download",
            "https://broadcasthe.net/torrents.php?id=12345",
            "https://broadcasthe.net/torrents.php?id=12345#action=download",
            "https://broadcasthe.net/torrents.php?foo=action=download",
            "https://broadcasthe.net/torrents.php?action=downloadzip&id=1",
            "https://broadcasthe.net/torrents.php?action=download&action=browse&id=1",
            "https://broadcasthe.net/torrents.php?ACTION=download&id=1",
            "https://broadcasthe.net//torrents.php?action=download&id=1",
            "https://broadcasthe.net/torrents.php/extra?action=download&id=1",
            "https://landof.tv/user.php?action=download",
            "ftp://broadcasthe.net/torrents.php?action=download",
        ] {
            assert!(
                assert_safe_btn_download_url(bad).is_err(),
                "expected BTN download guard to reject '{bad}'"
            );
        }

        assert_eq!(BTN_FORBIDDEN_GROUPS_UNCONDITIONAL.len(), 41);
        assert!(is_btn_forbidden_group_unconditional("MeGusta"));
        assert!(is_btn_forbidden_group_unconditional("megusta"));
        assert!(is_btn_forbidden_group_unconditional("[oj]"));
        assert!(!is_btn_forbidden_group_unconditional("NTb"));
        assert!(!is_btn_forbidden_group_unconditional(""));
    }
}
