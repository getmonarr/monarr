use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Outbound network / SSRF IP and hostname scope policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IpScopePolicy {
    /// Strict public internet only: blocks RFC1918, loopback, link-local, metadata,
    /// CGNAT, documentation, benchmarking, reserved, ULA, NAT64, 6to4, Teredo, etc.
    PublicOnly,
    /// Allows private/loopback LAN services while still strictly blocking link-local/cloud
    /// metadata endpoints, unspecified addresses, and multicast targets.
    AllowPrivateButBlockMetadata,
}

/// Canonicalize IPv4-embedded IPv6 representations (`::ffff:a.b.c.d`, `::ffff:0:a.b.c.d`,
/// and deprecated IPv4-compatible `::a.b.c.d` other than `::` and `::1`) to `IpAddr::V4`.
pub fn canonicalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return IpAddr::V4(v4);
            }
            let seg = v6.segments();
            // IPv4-translated IPv6 (SIIT RFC 2765): ::ffff:0:a.b.c.d
            if seg[0] == 0
                && seg[1] == 0
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0xffff
                && seg[5] == 0
            {
                return IpAddr::V4(Ipv4Addr::from(((seg[6] as u32) << 16) | (seg[7] as u32)));
            }
            // Deprecated IPv4-compatible IPv6 (RFC 4291): ::a.b.c.d, preserving :: and ::1 as IPv6.
            if seg[0] == 0
                && seg[1] == 0
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0
                && !v6.is_unspecified()
                && !v6.is_loopback()
            {
                return IpAddr::V4(Ipv4Addr::from(((seg[6] as u32) << 16) | (seg[7] as u32)));
            }
            IpAddr::V6(v6)
        }
    }
}

fn is_link_local_or_metadata_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_link_local()
        || v4 == Ipv4Addr::new(100, 100, 100, 200)
        || o[0] == 0
        || v4.is_broadcast()
        || v4.is_multicast()
}

/// Returns `true` when `ip` targets link-local, cloud metadata (`169.254.0.0/16`,
/// `100.100.100.200`, `fe80::/10`, `fd00:ec2::254`), `0.0.0.0/8`, `255.255.255.255`,
/// `::`, multicast, Teredo (`2001:0000::/32`), or local-use NAT64 (`64:ff9b:1::/48`) space.
/// Always blocked even when LAN/private opt-in is enabled.
pub fn is_link_local_or_metadata_ip(ip: IpAddr) -> bool {
    match canonicalize_ip(ip) {
        IpAddr::V4(v4) => is_link_local_or_metadata_v4(v4),
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            let is_link_local = (seg[0] & 0xffc0) == 0xfe80;
            let is_aws_imds_v6 = v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);
            // Teredo tunneling prefix 2001:0000::/32 (RFC 4380) can encapsulate arbitrary
            // XOR-obfuscated IPv4 metadata targets.
            let is_teredo = seg[0] == 0x2001 && seg[1] == 0x0000;
            // NAT64 local-use prefix 64:ff9b:1::/48 (RFC 8215) supports variable-length IPv4
            // embeddings that can reach metadata endpoints.
            let is_nat64_local = seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001;
            // NAT64 well-known prefix 64:ff9b::/96 embedding metadata/link-local/unspecified/multicast IPv4.
            let is_nat64_metadata = seg[0] == 0x0064
                && seg[1] == 0xff9b
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0
                && is_link_local_or_metadata_v4(Ipv4Addr::from(
                    ((seg[6] as u32) << 16) | (seg[7] as u32),
                ));
            // 6to4 2002::/16 embedding metadata/link-local/unspecified/multicast IPv4.
            let is_6to4_metadata = seg[0] == 0x2002
                && is_link_local_or_metadata_v4(Ipv4Addr::from(
                    ((seg[1] as u32) << 16) | (seg[2] as u32),
                ));
            v6.is_unspecified()
                || v6.is_multicast()
                || is_link_local
                || is_aws_imds_v6
                || is_teredo
                || is_nat64_local
                || is_nat64_metadata
                || is_6to4_metadata
        }
    }
}

fn is_non_public_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    is_link_local_or_metadata_v4(v4)
        || v4.is_private()
        || v4.is_loopback()
        || v4.is_documentation()
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT 100.64.0.0/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments 192.0.0.0/24
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // benchmarking 198.18.0.0/15
        || o[0] >= 240 // reserved 240.0.0.0/4
}

/// Returns `true` when `ip` is non-public (RFC1918, loopback, link-local/metadata,
/// CGNAT, IETF protocol assignments, documentation, benchmarking, reserved, ULA,
/// site-local, Discard, Teredo/2001::/23, 6to4, NAT64, IPv4-compat, IPv4-translated,
/// unspecified, broadcast, or multicast).
pub fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_non_public_v4(v4);
            }
            let seg = v6.segments();
            let is_ula = (seg[0] & 0xfe00) == 0xfc00;
            let is_link_local = (seg[0] & 0xffc0) == 0xfe80;
            let is_site_local = (seg[0] & 0xffc0) == 0xfec0;
            let is_discard = seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0;
            let is_doc = seg[0] == 0x2001 && seg[1] == 0x0db8;
            // IETF protocol assignments / Teredo 2001::/23
            let is_ietf_or_teredo = seg[0] == 0x2001 && (seg[1] & 0xfe00) == 0;
            let is_6to4 = seg[0] == 0x2002;
            // NAT64 well-known 64:ff9b::/96 (RFC 6052) & local-use 64:ff9b:1::/48 (RFC 8215)
            let is_nat64_wk = seg[0] == 0x0064
                && seg[1] == 0xff9b
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0;
            let is_nat64_local = seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001;
            // Deprecated IPv4-compatible ::/96 (RFC 4291)
            let is_ipv4_compat = seg[0] == 0
                && seg[1] == 0
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0;
            // IPv4-translated ::ffff:0:0/96 (RFC 2765)
            let is_ipv4_translated = seg[0] == 0
                && seg[1] == 0
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0xffff
                && seg[5] == 0;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_ula
                || is_link_local
                || is_site_local
                || is_discard
                || is_doc
                || is_ietf_or_teredo
                || is_6to4
                || is_nat64_wk
                || is_nat64_local
                || is_ipv4_compat
                || is_ipv4_translated
        }
    }
}

/// Returns `true` when `ip` must be blocked under `policy`.
pub fn is_ip_blocked(ip: IpAddr, policy: IpScopePolicy) -> bool {
    match policy {
        IpScopePolicy::PublicOnly => is_non_public_ip(ip),
        IpScopePolicy::AllowPrivateButBlockMetadata => is_link_local_or_metadata_ip(ip),
    }
}

/// Returns `true` when `host` is a restricted/internal/metadata hostname under `policy`.
/// Cloud metadata hostnames (`metadata`, `metadata.goog`, `metadata.google.internal`) are
/// blocked under BOTH policies; `localhost`/`*.localhost`/`*.local`/`*.internal`/`*.arpa`/
/// `ip6-localhost` are blocked under `PublicOnly`.
pub fn is_restricted_hostname(host: &str, policy: IpScopePolicy) -> bool {
    let normalized = host
        .trim()
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if normalized.is_empty() {
        return true;
    }
    if matches!(
        normalized.as_str(),
        "metadata" | "metadata.goog" | "metadata.google.internal"
    ) || normalized.ends_with(".metadata.goog")
        || normalized.ends_with(".metadata.google.internal")
    {
        return true;
    }
    match policy {
        IpScopePolicy::PublicOnly => {
            normalized == "localhost"
                || normalized.ends_with(".localhost")
                || normalized == "ip6-localhost"
                || normalized == "local"
                || normalized.ends_with(".local")
                || normalized == "internal"
                || normalized.ends_with(".internal")
                || normalized == "arpa"
                || normalized.ends_with(".arpa")
        }
        IpScopePolicy::AllowPrivateButBlockMetadata => false,
    }
}

/// Returns `true` iff `ip` is a globally routable unicast IPv4 address.
pub fn is_globally_routable_v4(ip: Ipv4Addr) -> bool {
    !is_non_public_v4(ip)
}

/// Returns `true` iff `ip` is a globally routable unicast IPv6 address in `2000::/3`.
pub fn is_globally_routable_v6(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    let in_global_unicast = (seg[0] & 0xe000) == 0x2000;
    in_global_unicast && ip.to_ipv4_mapped().is_none() && !is_non_public_ip(IpAddr::V6(ip))
}

/// Parse `X-Forwarded-For` header values right-to-left using `trusted_proxy_hops`
/// (1-indexed from the rightmost entry, returning `None` when `trusted_proxy_hops == 0`
/// or when fewer hops / an unparseable token is present at the target hop).
pub fn parse_xff_right_to_left<'a>(
    xff_values: impl IntoIterator<Item = &'a str>,
    trusted_proxy_hops: usize,
) -> Option<IpAddr> {
    let target_idx = trusted_proxy_hops.checked_sub(1)?;
    let values: Vec<&'a str> = xff_values.into_iter().collect();
    let mut idx = 0usize;
    for raw in values.into_iter().rev() {
        for part in raw.rsplit(',') {
            if idx == target_idx {
                return part.trim().parse::<IpAddr>().ok().map(canonicalize_ip);
            }
            idx += 1;
        }
    }
    None
}

/// Resolve the effective client IP from `connect_info` and optional `X-Forwarded-For`
/// header values. Returns `None` when `connect_info` is `None`. When `trusted_proxy_hops > 0`
/// and the direct peer is loopback, fails closed (`None`) if `X-Forwarded-For` is missing,
/// has fewer hops than `trusted_proxy_hops`, or contains an unparseable token at the target hop
/// instead of falling back to `127.0.0.1` / `::1`.
pub fn resolve_client_ip<'a>(
    connect_info: Option<SocketAddr>,
    xff_values: impl IntoIterator<Item = &'a str>,
    trusted_proxy_hops: usize,
) -> Option<IpAddr> {
    let sa = connect_info?;
    let peer_ip = canonicalize_ip(sa.ip());
    if trusted_proxy_hops > 0 && peer_ip.is_loopback() {
        return parse_xff_right_to_left(xff_values, trusted_proxy_hops);
    }
    Some(peer_ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalize_ip_unwraps_v4_embedded_v6_and_preserves_loopback_and_unspecified() {
        assert_eq!(
            canonicalize_ip("::ffff:169.254.169.254".parse().unwrap()),
            "169.254.169.254".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            canonicalize_ip("::ffff:0:192.168.1.10".parse().unwrap()),
            "192.168.1.10".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            canonicalize_ip("::10.0.0.5".parse().unwrap()),
            "10.0.0.5".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            canonicalize_ip("::1".parse().unwrap()),
            "::1".parse::<IpAddr>().unwrap()
        );
        assert!(canonicalize_ip("::1".parse().unwrap()).is_loopback());
        assert_eq!(
            canonicalize_ip("::".parse().unwrap()),
            "::".parse::<IpAddr>().unwrap()
        );
        assert!(canonicalize_ip("::".parse().unwrap()).is_unspecified());
    }

    #[test]
    fn ssrf_ip_matrix_covers_public_only_and_allow_private_block_metadata() {
        let always_blocked_metadata_and_special = [
            "0.0.0.0",
            "0.1.2.3",
            "169.254.169.254",
            "169.254.0.1",
            "100.100.100.200",
            "255.255.255.255",
            "224.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:0:169.254.169.254",
            "::169.254.169.254",
            "::ffff:0.0.0.1",
            "fe80::1",
            "fd00:ec2::254",
            "::",
            "ff02::1",
            "64:ff9b::169.254.169.254",
            "64:ff9b:1::1",
            "64:ff9b:1::169.254.169.254",
            "2001::1",
            "2001:0000:4136:e378:8000:63bf:5601:5601",
            "2002:a9fe:a9fe::1",
        ];
        for raw in always_blocked_metadata_and_special {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(
                is_link_local_or_metadata_ip(ip),
                "{raw} must be link-local/metadata"
            );
            assert!(is_non_public_ip(ip), "{raw} must be non-public");
            assert!(
                is_ip_blocked(ip, IpScopePolicy::PublicOnly),
                "{raw} must be blocked under PublicOnly"
            );
            assert!(
                is_ip_blocked(ip, IpScopePolicy::AllowPrivateButBlockMetadata),
                "{raw} must be blocked under AllowPrivateButBlockMetadata"
            );
        }

        let private_and_non_public_allowed_for_lan = [
            "10.0.0.1",
            "172.16.5.4",
            "192.168.1.50",
            "127.0.0.1",
            "100.64.0.1",
            "192.0.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "240.0.0.1",
            "::1",
            "fc00::1",
            "fd12:3456:789a::1",
            "fec0::1",
            "100::1",
            "2001:db8::1",
            "2001:2::1",
            "2002:0101:0101::1",
            "64:ff9b::8.8.8.8",
            "::8.8.8.8",
            "::ffff:0:8.8.8.8",
            "::ffff:192.168.1.1",
        ];
        for raw in private_and_non_public_allowed_for_lan {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(
                !is_link_local_or_metadata_ip(ip),
                "{raw} must NOT be link-local/metadata"
            );
            assert!(is_non_public_ip(ip), "{raw} must be non-public");
            assert!(
                is_ip_blocked(ip, IpScopePolicy::PublicOnly),
                "{raw} must be blocked under PublicOnly"
            );
            assert!(
                !is_ip_blocked(ip, IpScopePolicy::AllowPrivateButBlockMetadata),
                "{raw} must be allowed under AllowPrivateButBlockMetadata"
            );
        }

        for raw in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "::ffff:8.8.8.8",
            "2001:4860:4860::8888",
            "2606:4700:4700::1111",
        ] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(!is_non_public_ip(ip), "{raw} must be public");
            assert!(!is_ip_blocked(ip, IpScopePolicy::PublicOnly));
            assert!(!is_ip_blocked(
                ip,
                IpScopePolicy::AllowPrivateButBlockMetadata
            ));
        }

        assert!(is_globally_routable_v4("8.8.8.8".parse().unwrap()));
        assert!(!is_globally_routable_v4("100.64.0.1".parse().unwrap()));
        assert!(!is_globally_routable_v4("0.0.0.1".parse().unwrap()));
        assert!(is_globally_routable_v6(
            "2001:4860:4860::8888".parse().unwrap()
        ));
        assert!(!is_globally_routable_v6("2001::1".parse().unwrap()));
        assert!(!is_globally_routable_v6(
            "64:ff9b::8.8.8.8".parse().unwrap()
        ));
        assert!(!is_globally_routable_v6("::ffff:8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn restricted_hostname_matrix_enforces_scope_policies() {
        for meta in [
            "metadata",
            "metadata.",
            "metadata.goog",
            "metadata.google.internal",
            "METADATA.GOOGLE.INTERNAL.",
            "sub.metadata.google.internal",
        ] {
            assert!(is_restricted_hostname(meta, IpScopePolicy::PublicOnly));
            assert!(is_restricted_hostname(
                meta,
                IpScopePolicy::AllowPrivateButBlockMetadata
            ));
        }

        for local in [
            "localhost",
            "localhost.",
            "api.localhost",
            "nas.local",
            "prowlarr.internal",
            "1.168.192.in-addr.arpa",
            "ip6-localhost",
        ] {
            assert!(is_restricted_hostname(local, IpScopePolicy::PublicOnly));
            assert!(!is_restricted_hostname(
                local,
                IpScopePolicy::AllowPrivateButBlockMetadata
            ));
        }

        assert!(!is_restricted_hostname(
            "api.themoviedb.org",
            IpScopePolicy::PublicOnly
        ));
        assert!(is_restricted_hostname("", IpScopePolicy::PublicOnly));
        assert!(is_restricted_hostname(
            "   ",
            IpScopePolicy::AllowPrivateButBlockMetadata
        ));
    }

    #[test]
    fn resolve_client_ip_preserves_none_and_parses_right_to_left_only_for_trusted_loopback() {
        assert_eq!(resolve_client_ip(None, ["203.0.113.9"], 1), None);

        let loopback_peer: SocketAddr = "127.0.0.1:41234".parse().unwrap();
        let loopback_v6_peer: SocketAddr = "[::1]:41234".parse().unwrap();
        let remote_peer: SocketAddr = "198.51.100.10:41234".parse().unwrap();

        // Untrusted proxy hops (0): ignore XFF even from loopback.
        assert_eq!(
            resolve_client_ip(Some(loopback_peer), ["203.0.113.9"], 0),
            Some("127.0.0.1".parse().unwrap())
        );

        // Non-loopback peer: ignore XFF even when trusted_proxy_hops > 0.
        assert_eq!(
            resolve_client_ip(Some(remote_peer), ["203.0.113.9"], 1),
            Some("198.51.100.10".parse().unwrap())
        );

        // Right-to-left hop counting across multiple headers & spoofed leftmost entries.
        assert_eq!(
            resolve_client_ip(
                Some(loopback_peer),
                ["198.51.100.1, 203.0.113.5", "10.0.0.2"],
                1
            ),
            Some("10.0.0.2".parse().unwrap())
        );
        assert_eq!(
            resolve_client_ip(
                Some(loopback_v6_peer),
                ["198.51.100.1", "203.0.113.5, 10.0.0.2"],
                2
            ),
            Some("203.0.113.5".parse().unwrap())
        );
        // Fail closed (None) instead of falling back to loopback when trusted_proxy_hops > 0
        // and X-Forwarded-For is missing, short, or malformed.
        assert_eq!(
            resolve_client_ip(Some(loopback_peer), ["203.0.113.5"], 2),
            None
        );
        assert_eq!(
            resolve_client_ip(Some(loopback_peer), std::iter::empty::<&str>(), 1),
            None
        );
        assert_eq!(
            resolve_client_ip(Some(loopback_peer), ["not-an-ip"], 1),
            None
        );
        assert_eq!(
            resolve_client_ip(Some(loopback_peer), ["203.0.113.5, "], 1),
            None
        );
        assert_eq!(
            resolve_client_ip(Some(loopback_v6_peer), ["203.0.113.5"], 2),
            None
        );
        // Trailing empty comma cannot bypass hop index.
        assert_eq!(parse_xff_right_to_left(["203.0.113.5, "], 1), None);
    }
}
