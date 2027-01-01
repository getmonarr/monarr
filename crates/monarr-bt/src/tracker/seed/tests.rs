use super::*;
use AnnounceEvent::{Started, Stopped};
use TrackerRetryDirective::{AfterSecs, Backoff, Never};

fn refused(outcome: AnnounceOutcome, expected: TrackerRetryDirective) {
    let AnnounceOutcome::Failure(f) = outcome else {
        panic!("invalid tracker reply authorized a seed")
    };
    assert_eq!(f.retry, expected);
    assert!(!f.reason.contains("secret"));
}

fn accepted(body: &[u8]) -> AnnounceResponse {
    let AnnounceOutcome::Ok(reply) = parse(200, Started, body, 0) else {
        panic!("valid private announce was rejected")
    };
    reply
}

#[test]
fn private_complete_seed_and_exact_http_fixture_only() {
    let mut params = AnnounceParams {
        is_private: true,
        announce_url: "https://tracker.example/announce?passkey=fixture".into(),
        ..Default::default()
    };
    assert!(check_request(&params, true, None).is_ok());
    assert!(check_request(&params, false, None).is_err());
    assert!(check_request(&params, true, Some("socks5://example.invalid")).is_err());
    params.is_private = false;
    assert!(check_request(&params, true, None).is_err());
    params.is_private = true;
    params.left = 1;
    assert!(check_request(&params, true, None).is_err());
    params.left = 0;
    for bad in [
        "udp://tracker.example:8080/announce",
        "http://tracker.example/announce",
        "http://localhost:9000/announce",
        "https://user@tracker.example/announce",
        "https://tracker.example/announce#fragment",
        "https://tracker.example/announce?passkey=a&up%6coaded=10",
        "https://tracker.example/announce?%69p=unexpected",
    ] {
        params.announce_url = bad.into();
        assert!(check_request(&params, true, None).is_err());
        assert!(check_request(&params, false, None).is_err());
    }
    params.announce_url = "http://127.0.0.1:8080/announce".into();
    assert!(check_request(&params, false, None).is_ok());
    assert!(check_request(&params, true, None).is_err());
}

#[test]
fn strict_success_keeps_unordered_binary_tracker_ids_empty_and_ipv6_peers() {
    let reply = accepted(b"d5:peers0:10:tracker id3:\xff\x00/8:intervali120ee");
    assert_eq!(reply.tracker_id.unwrap(), [255, 0, b'/']);
    assert_eq!(reply.interval, 120);
    assert!(reply.peers.is_empty());
    assert!(accepted(b"d8:intervali1e5:peerslee").peers.is_empty());
    let mut v6 = b"d8:intervali604800e6:peers618:".to_vec();
    v6.extend(Ipv6Addr::LOCALHOST.octets());
    v6.extend(9100u16.to_be_bytes());
    v6.push(b'e');
    assert_eq!(
        accepted(&v6).peers,
        ["[::1]:9100".parse::<SocketAddr>().unwrap()]
    );
    let reply = accepted(b"d5:peersld4:porti8999e2:ip9:127.0.0.1ee8:intervali10ee");
    assert_eq!(
        reply.peers,
        ["127.0.0.1:8999".parse::<SocketAddr>().unwrap()]
    );
    assert!(matches!(
        parse(200, Stopped, b"de", 0),
        AnnounceOutcome::Ok(_)
    ));
    assert!(matches!(
        parse(204, Stopped, b"", 0),
        AnnounceOutcome::Ok(_)
    ));
    refused(parse(204, Started, b"", 0), Never);
}

#[test]
fn malformed_success_never_authorizes_a_session_or_partial_peer_list() {
    for raw in [
        b"de".as_slice(),
        b"d8:intervali1ee",
        b"d5:peers0:e",
        b"d8:intervali0e5:peers0:e",
        b"d8:intervali604801e5:peers0:e",
        b"d8:intervali1e12:min intervali604801e5:peers0:e",
        b"d8:intervali1e5:peers0:10:tracker idi9ee",
        b"d8:intervali1e5:peers0:8:retry ini1ee",
        b"d8:intervali1e5:peers0:8:completei-1ee",
        b"d8:intervali1e5:peers0:5:peers0:e",
        b"d8:intervali01e5:peers0:e",
        b"d8:intervali1e5:peers7:\x7f\x00\x00\x01\x20\x20Xe",
        b"d8:intervali1e5:peers6:\x7f\x00\x00\x01\x00\x00e",
        b"d8:intervali1e6:peers61:xe",
        b"d8:intervali1e5:peersld2:ip9:127.0.0.1eee",
        b"d8:intervali1e5:peersld2:ip9:127.0.0.14:porti65536eeee",
        b"d8:intervali1e5:peersld2:ip9:127.0.0.14:porti5000e4:porti5001eeee",
        b"d8:intervali1e5:peersld2:ip9:127.0.0.14:porti5000eei1eee",
        b"d8:intervali1e5:peers0:ejunk",
    ] {
        for event in [Started, AnnounceEvent::None] {
            refused(parse(200, event, raw, 0), Never);
        }
    }
    let mut id = b"d8:intervali1e5:peers0:10:tracker id513:".to_vec();
    id.extend([255; 513]);
    id.push(b'e');
    refused(parse(200, Started, &id, 0), Never);
    // The existing general client retains its deliberately lenient parser.
    assert!(parse_http_announce_response(b"de").is_ok());
}

#[test]
fn malformed_or_explicit_refusals_override_all_retry_hints() {
    for status in [200, 429, 503] {
        for raw in [
            b"d14:failure reasoni1e8:intervali1e5:peers6:\x7f\x00\x00\x01\x20\x20e".as_slice(),
            b"d14:failure reason1:\xff8:intervali1e5:peers0:e",
            b"d14:failure reason0:e",
            b"d14:failure reason4:busy8:retry in5:nevere",
            b"d14:failure reason4:busy8:retry ini0ee",
            b"d14:failure reason4:busy14:failure reason4:busy8:retry ini2ee",
            b"d14:failure reason13:denied secret8:retry ini2ee",
            b"d14:failure reason15:invalid passkey8:retry ini2ee",
        ] {
            refused(parse(status, Started, raw, 120), Never);
        }
    }
}

#[test]
fn rate_limits_preserve_the_longest_http_or_bep31_instruction() {
    let busy = b"d14:failure reason4:busy8:retry ini5ee";
    let mut headers = HeaderMap::new();
    headers.append(RETRY_AFTER, "172800".parse().unwrap());
    headers.append(RETRY_AFTER, "90".parse().unwrap());
    let wait = retry_after(&headers).unwrap();
    assert_eq!(wait, 172800);
    for status in [200, 429, 503] {
        refused(parse(status, Started, busy, wait), AfterSecs(172800));
        refused(parse(status, Started, busy, 120), AfterSecs(300));
    }
    for status in [429, 503] {
        refused(parse(status, Started, b"", 0), Backoff);
        refused(
            parse(status, Started, b"temporarily unavailable", wait),
            AfterSecs(wait),
        );
        refused(parse(status, Started, b"denied secret", wait), Never);
    }
    headers.append(RETRY_AFTER, "invalid".parse().unwrap());
    assert!(retry_after(&headers).is_none());
}

#[test]
fn temporary_http_text_can_start_like_an_empty_dictionary() {
    for status in [429, 503] {
        for raw in [
            b"deferred for 120 seconds".as_slice(),
            b"dependency unavailable",
            b"delayed: maintenance",
            b"degraded",
        ] {
            refused(parse(status, Started, raw, 120), AfterSecs(120));
            refused(parse(status, AnnounceEvent::None, raw, 0), Backoff);
            refused(parse(200, Started, raw, 120), Never);
        }
        for raw in [
            b"denied secret".as_slice(),
            b"deferred: invalid passkey",
            b"dependency denied",
            b"deferred: DO NOT RETRY",
            b"deferred: 8:retry in5:never",
            b"deferred: failure reason",
            b"deferredjunk",
            b"dejunk",
            b"de\xff",
            b"d14:failure reason8:deferred",
        ] {
            refused(parse(status, Started, raw, 120), Never);
        }
    }
}

#[test]
fn explicit_wait_on_success_survives_start_refresh_and_stop() {
    let reply = b"d8:intervali100e12:min intervali200e5:peers0:e";
    for event in [Started, AnnounceEvent::None, Stopped] {
        refused(parse(200, event, reply, 60), AfterSecs(200));
        refused(parse(200, event, reply, 600), AfterSecs(600));
        refused(parse(200, event, b"d8:intervali0e5:peers0:e", 60), Never);
    }
    refused(parse(200, Stopped, b"de", 600), AfterSecs(600));
    refused(parse(204, Stopped, b"", 600), AfterSecs(600));
    refused(parse(204, Started, b"", 600), Never);
}
