#!/usr/bin/env python3
"""Offline P08-E user-scoped /seerr/api/v1/request session verification driver.

Stdlib-only local black-box regression script for Monarr's user-scoped
`/seerr/api/v1/request`, `/seerr/api/v1/request/count`, and
`/seerr/api/v1/request/{id}` endpoints over loopback.

Usage:
    python3 scripts/verify_request_session.py --binary /absolute/path/to/monarr
"""

import hashlib
import json
import os
import secrets
import sqlite3
import sys
import tempfile
from contextlib import closing, contextmanager
from http.cookies import SimpleCookie
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb

HOST = "127.0.0.1"
SHARED_DISPLAY_NAME = "Shared Requester"


def safe_route_template(path, route_template=None):
    """Return a redacted route template without query secrets or filesystem paths."""
    if route_template is not None:
        return route_template
    return path.split("?", 1)[0]


def format_http_failure(method, route_template, status, expected):
    """Format a leak-free HTTP failure message with method, route, and status."""
    return f"FAIL http_status method={method} route={route_template} status={status} expected={expected}"


def write_request_session_config(
    profile_root,
    port,
    auth_token,
    seerr_key,
    db_path,
    *,
    requests_enabled=True,
    enable_requests_portal=True,
    enable_seerr_compat=True,
):
    """Write an isolated Monarr TOML config for loopback request-session tests."""
    data_dir = profile_root / "data"
    tv_root = profile_root / "tv"
    movie_root = profile_root / "movies"
    dl_root = profile_root / "downloads"
    staging_dir = profile_root / "staging"
    for folder in (data_dir, tv_root, movie_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    config_path = profile_root / "monarr.toml"
    config_path.write_text(
        f"""[general]
data_dir="{data_dir}"
db_path="{db_path}"
shutdown_timeout_secs=5
log_level="warn"
lock_runtime_mutations=false

[modules]
indexers=false
bt_external=false
usenet=false
media_tv=false
media_movies=false
media_subtitles=false
media_feeds=false
crossseed=false
guardian=false
racer=false
transcode=false
integrity=false
collections=false
policy_sync=false
requests={str(requests_enabled).lower()}
retention=false
notifications=false
live_tv=false
horizon=false
mediaserver=false
plex=false
web=true
mcp=false

[globe]
auto_detect_wan_home=false

[web]
bind_addr="{HOST}:{port}"
auth_token="{auth_token}"
auth_bypass_local_lan=false
enable_ui=false
enable_mcp_http=false
enable_sonarr_compat=false
enable_radarr_compat=false
enable_lidarr_compat=false
enable_requests_portal={str(enable_requests_portal).lower()}
enable_seerr_compat={str(enable_seerr_compat).lower()}
seerr_compat_api_key="{seerr_key}"

[storage]
download_roots=["{dl_root}"]
media_roots=["{tv_root}","{movie_root}"]
staging_dir="{staging_dir}"

[media]
tv_root="{tv_root}"
movie_root="{movie_root}"
auto_import_on_complete=false
tv_automation_enabled=false
movie_automation_enabled=false
""",
        encoding="utf-8",
    )
    os.chmod(config_path, 0o600)
    return config_path


def http_json(
    port,
    method,
    path,
    secrets_and_paths,
    *,
    headers=None,
    payload=None,
    expected=(200,),
    route_template=None,
):
    """Send an HTTP request over loopback, assert status and no secret/path leaks."""
    safe_route = safe_route_template(path, route_template)
    req_headers = dict(headers or {})
    body = None
    if payload is not None:
        req_headers["Content-Type"] = "application/json"
        body = json.dumps(payload).encode("utf-8")
    status, data, resp_headers = vb.raw_http(
        port, method, path, body=body, headers=req_headers
    )
    if status not in expected:
        msg = format_http_failure(method, safe_route, status, expected)
        print(msg, flush=True)
        raise AssertionError(msg)
    vb.assert_no_leaks(data, secrets_and_paths)
    parsed = json.loads(data.decode("utf-8")) if data else None
    return status, parsed, resp_headers


def extract_session_cookie(resp_headers):
    """Extract the `monarr_session` cookie token from response headers."""
    set_cookie = resp_headers.get("set-cookie", "")
    cookie = SimpleCookie()
    cookie.load(set_cookie)
    morsel = cookie.get("monarr_session")
    assert morsel is not None and morsel.value, "missing monarr_session Set-Cookie"
    return morsel.value


def create_user(port, auth_token, username, display_name, password, secrets_and_paths):
    """Create a local requester user via native admin API."""
    _, user, _ = http_json(
        port,
        "POST",
        "/api/v1/auth/users",
        secrets_and_paths,
        headers={"Authorization": f"Bearer {auth_token}"},
        payload={
            "username": username,
            "display_name": display_name,
            "password": password,
            "role": "requester",
            "enabled": True,
        },
        expected=(201,),
        route_template="/api/v1/auth/users",
    )
    assert isinstance(user, dict) and user.get("id"), "expected created user id"
    assert user.get("display_name") == display_name
    return user


def login_user_with_details(port, username, password, secrets_and_paths):
    """Authenticate a local user and return `(session_token, session_id)`."""
    _, body, resp_headers = http_json(
        port,
        "POST",
        "/api/v1/auth/login",
        secrets_and_paths,
        payload={"username": username, "password": password},
        expected=(200,),
        route_template="/api/v1/auth/login",
    )
    assert isinstance(body, dict) and body.get("user", {}).get("id")
    cookie_tok = extract_session_cookie(resp_headers)
    body_tok = body.get("token")
    if isinstance(body_tok, str) and body_tok:
        assert body_tok == cookie_tok
    session_id = body.get("session_id")
    return cookie_tok, (session_id if isinstance(session_id, str) and session_id else None)


def login_user(port, username, password, secrets_and_paths):
    """Authenticate a local user and return their `monarr_session` cookie value."""
    session_token, _ = login_user_with_details(port, username, password, secrets_and_paths)
    return session_token


def session_write_headers(port, session_token):
    # Match the browser on cookie writes so tests reach the actual permission
    # check. Keep http_json neutral for explicit cross-origin and missing-origin cases.
    return {
        "Cookie": f"monarr_session={session_token}",
        "Origin": f"http://{HOST}:{port}",
    }


def submit_session_request(
    port, session_token, payload, secrets_and_paths, *, extra_headers=None, expected=(201,)
):
    """Submit a media request as an authenticated session user."""
    headers = session_write_headers(port, session_token)
    if extra_headers:
        headers.update(extra_headers)
    _, created, _ = http_json(
        port,
        "POST",
        "/api/v1/request",
        secrets_and_paths,
        headers=headers,
        payload=payload,
        expected=expected,
        route_template="/api/v1/request",
    )
    if 201 in expected:
        assert isinstance(created, dict) and created.get("id"), "expected created request id"
    return created


def seed_minimal_fixture(port, auth_token, seerr_key, secrets_and_paths):
    """Provision two same-display-name users, their requests, and one admin request."""
    alice_pw = secrets.token_hex(16)
    bob_pw = secrets.token_hex(16)
    all_secrets = list(secrets_and_paths) + [alice_pw, bob_pw]

    alice_user = create_user(
        port, auth_token, "alice_req_u1", SHARED_DISPLAY_NAME, alice_pw, all_secrets
    )
    bob_user = create_user(
        port, auth_token, "bob_req_u2", SHARED_DISPLAY_NAME, bob_pw, all_secrets
    )
    assert alice_user["id"] != bob_user["id"]

    alice_sess = login_user(port, "alice_req_u1", alice_pw, all_secrets)
    bob_sess = login_user(port, "bob_req_u2", bob_pw, all_secrets)
    all_secrets.extend([alice_sess, bob_sess])

    # Alice: 1 movie + 1 TV (for pagination + count breakdown).
    alice_movie = submit_session_request(
        port,
        alice_sess,
        {"kind": "movie", "title": "Alice Synthetic Film", "tmdb_id": 550001},
        secrets_and_paths,
    )
    alice_tv = submit_session_request(
        port,
        alice_sess,
        {
            "kind": "tv",
            "title": "Alice Synthetic Show",
            "tmdb_id": 953002,
            "season_numbers": [1],
        },
        secrets_and_paths,
    )

    # Bob: 1 movie.
    bob_movie = submit_session_request(
        port,
        bob_sess,
        {"kind": "movie", "title": "Bob Synthetic Film", "tmdb_id": 603003},
        secrets_and_paths,
    )

    # Service/admin request (unowned by either user) to ensure global > user scope.
    _, service_req, _ = http_json(
        port,
        "POST",
        "/api/v1/request",
        secrets_and_paths,
        headers={"Authorization": f"Bearer {auth_token}"},
        payload={"kind": "movie", "title": "Service Synthetic Film", "tmdb_id": 707004},
        expected=(201,),
        route_template="/api/v1/request",
    )
    assert isinstance(service_req, dict) and service_req.get("id")

    return {
        "alice": {
            "user": alice_user,
            "password": alice_pw,
            "session": alice_sess,
            "requests": [alice_movie, alice_tv],
        },
        "bob": {
            "user": bob_user,
            "password": bob_pw,
            "session": bob_sess,
            "requests": [bob_movie],
        },
        "service_req_id": service_req["id"],
        "all_secrets": all_secrets,
        "seerr_key": seerr_key,
    }


def assert_alice_reads_and_pagination(port, fixture, positive_secrets):
    """Verify Alice's user-scoped list, pagination totals, count, filter, and exact ID joins."""
    alice_sess = fixture["alice"]["session"]
    alice_reqs = fixture["alice"]["requests"]
    alice_ids = {r["id"] for r in alice_reqs}
    bob_id = fixture["bob"]["requests"][0]["id"]
    service_id = fixture["service_req_id"]

    # Alice list (all)
    _, alice_list, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request?take=20&skip=0&filter=all",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request",
    )
    assert alice_list["pageInfo"]["results"] == 2
    assert alice_list["pageInfo"]["pages"] == 1
    list_by_id = {r["id"]: r for r in alice_list["results"]}
    assert set(list_by_id) == alice_ids
    assert bob_id not in list_by_id and service_id not in list_by_id

    # Alice pagination totals (take=1, skip=0 then skip=1, and skip past end)
    _, page1, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request?take=1&skip=0&filter=all",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request",
    )
    assert page1["pageInfo"] == {"pages": 2, "pageSize": 1, "results": 2, "page": 1}
    assert len(page1["results"]) == 1

    _, page2, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request?take=1&skip=1&filter=all",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request",
    )
    assert page2["pageInfo"] == {"pages": 2, "pageSize": 1, "results": 2, "page": 2}
    assert len(page2["results"]) == 1
    assert {page1["results"][0]["id"], page2["results"][0]["id"]} == alice_ids

    _, page_past, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request?take=1&skip=2&filter=all",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request",
    )
    assert page_past["pageInfo"] == {"pages": 2, "pageSize": 1, "results": 2, "page": 3}
    assert page_past["results"] == []

    # Documented status filters
    for flt, expected_total in (
        ("pending", 2),
        ("unavailable", 2),
        ("approved", 0),
        ("available", 0),
        ("failed", 0),
    ):
        _, filtered, _ = http_json(
            port,
            "GET",
            f"/seerr/api/v1/request?take=20&skip=0&filter={flt}",
            positive_secrets,
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=(200,),
            route_template="/seerr/api/v1/request",
        )
        assert filtered["pageInfo"]["results"] == expected_total
        assert len(filtered["results"]) == expected_total

    # Sorted pagination (sort=added with desc/asc), mediaType filtering, and query validation
    for direction in ("desc", "asc"):
        _, s_p1, _ = http_json(
            port,
            "GET",
            f"/seerr/api/v1/request?take=1&skip=0&sort=added&sortDirection={direction}",
            positive_secrets,
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=(200,),
            route_template="/seerr/api/v1/request",
        )
        _, s_p2, _ = http_json(
            port,
            "GET",
            f"/seerr/api/v1/request?take=1&skip=1&sort=added&sortDirection={direction}",
            positive_secrets,
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=(200,),
            route_template="/seerr/api/v1/request",
        )
        assert s_p1["pageInfo"] == {"pages": 2, "pageSize": 1, "results": 2, "page": 1}
        assert s_p2["pageInfo"] == {"pages": 2, "pageSize": 1, "results": 2, "page": 2}
        assert len(s_p1["results"]) == 1 and len(s_p2["results"]) == 1
        paged_ids = {s_p1["results"][0]["id"], s_p2["results"][0]["id"]}
        assert paged_ids == alice_ids
        assert bob_id not in paged_ids and service_id not in paged_ids

    alice_by_kind = {r["kind"]: r["id"] for r in alice_reqs}
    media_union = set()
    for media_type in ("movie", "tv"):
        _, mt_res, _ = http_json(
            port,
            "GET",
            f"/seerr/api/v1/request?take=1&skip=0&sort=added&sortDirection=desc&mediaType={media_type}",
            positive_secrets,
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=(200,),
            route_template="/seerr/api/v1/request",
        )
        assert mt_res["pageInfo"] == {"pages": 1, "pageSize": 1, "results": 1, "page": 1}
        assert [r["id"] for r in mt_res["results"]] == [alice_by_kind[media_type]]
        media_union.add(mt_res["results"][0]["id"])
    assert media_union == alice_ids
    assert bob_id not in media_union and service_id not in media_union

    bob_user_id = fixture["bob"]["user"]["id"]
    for bad_query, expected_status in (
        ("take=1&sort=added&sortDirection=invalid", (400,)),
        (f"take=1&requestedBy={bob_user_id}", (400, 403)),
    ):
        _, err_body, _ = http_json(
            port,
            "GET",
            f"/seerr/api/v1/request?{bad_query}",
            fixture["all_secrets"],
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=expected_status,
            route_template="/seerr/api/v1/request",
        )
        assert not isinstance(err_body, dict) or "results" not in err_body

    # Alice count
    _, alice_count, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request/count",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request/count",
    )
    assert alice_count["total"] == 2
    assert alice_count["movie"] == 1
    assert alice_count["tv"] == 1
    assert alice_count["pending"] == 2

    # Alice detail + exact ID joins against submitted synthetic requests
    for req in alice_reqs:
        req_id = req["id"]
        _, detail, _ = http_json(
            port,
            "GET",
            f"/seerr/api/v1/request/{req_id}",
            positive_secrets,
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=(200,),
            route_template="/seerr/api/v1/request/{id}",
        )
        assert detail["id"] == req_id
        assert detail["type"] == req["kind"]
        assert detail["status"] == 1
        assert detail["media"]["mediaType"] == req["kind"]
        assert detail["media"]["tmdbId"] == req["tmdb_id"]
        assert detail["media"]["status"] == 2
        if req["kind"] == "tv":
            assert detail["seasons"] == [{"seasonNumber": 1}]
        assert list_by_id[req_id] == detail


def assert_bob_reads(port, fixture, positive_secrets):
    """Verify Bob's positive user-scoped list, count, and detail reads."""
    bob_sess = fixture["bob"]["session"]
    bob_id = fixture["bob"]["requests"][0]["id"]

    _, bob_list, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request?take=20&skip=0&filter=all",
        positive_secrets,
        headers={"Cookie": f"monarr_session={bob_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request",
    )
    assert bob_list["pageInfo"]["results"] == 1
    assert [r["id"] for r in bob_list["results"]] == [bob_id]

    _, bob_count, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request/count",
        positive_secrets,
        headers={"Cookie": f"monarr_session={bob_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request/count",
    )
    assert bob_count["total"] == 1
    assert bob_count["movie"] == 1
    assert bob_count["tv"] == 0

    _, bob_detail, _ = http_json(
        port,
        "GET",
        f"/seerr/api/v1/request/{bob_id}",
        positive_secrets,
        headers={"Cookie": f"monarr_session={bob_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request/{id}",
    )
    assert bob_detail["id"] == bob_id


def assert_admin_global_count(port, fixture, positive_secrets):
    """Verify admin X-Api-Key sees the global request count across all users."""
    _, admin_count, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request/count",
        positive_secrets,
        headers={"X-Api-Key": fixture["seerr_key"]},
        expected=(200,),
        route_template="/seerr/api/v1/request/count",
    )
    assert admin_count["total"] == 4


def assert_user_scoped_reads_and_pagination(
    port, fixture, positive_secrets, *, include_bob=True
):
    """Verify user-scoped list, count, detail, and pagination totals."""
    assert_alice_reads_and_pagination(port, fixture, positive_secrets)
    if include_bob:
        assert_bob_reads(port, fixture, positive_secrets)
    assert_admin_global_count(port, fixture, positive_secrets)


def assert_session_bearer_and_cookie_reads(
    port, session_token, expected_ids, expected_count, positive_secrets
):
    """Verify both Bearer and Cookie forms read the exact user's list and count."""
    for headers in (
        {"Authorization": f"Bearer {session_token}"},
        {"Cookie": f"monarr_session={session_token}"},
    ):
        _, list_body, _ = http_json(
            port,
            "GET",
            "/seerr/api/v1/request?take=20&skip=0&filter=all",
            positive_secrets,
            headers=headers,
            expected=(200,),
            route_template="/seerr/api/v1/request",
        )
        assert list_body["pageInfo"]["results"] == len(expected_ids)
        assert {r["id"] for r in list_body["results"]} == expected_ids

        _, count_body, _ = http_json(
            port,
            "GET",
            "/seerr/api/v1/request/count",
            positive_secrets,
            headers=headers,
            expected=(200,),
            route_template="/seerr/api/v1/request/count",
        )
        for key, val in expected_count.items():
            assert count_body[key] == val


def reset_auth_failures(port, alice_sess, positive_secrets, *, path="/seerr/api/v1/request/count"):
    """Issue a valid Alice session request to reset loopback auth-failure tracking."""
    _, _, resp_headers = http_json(
        port,
        "GET",
        path,
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template=path,
    )
    return resp_headers


def assert_session_denied_both_forms(
    port,
    session_token,
    target_req_id,
    seerr_key,
    negative_secrets,
    *,
    active_session=None,
    positive_secrets=None,
):
    """Verify an invalid/logged-out/expired session is denied for Bearer and Cookie without fallback."""
    cases = []
    for auth_headers in (
        {"Authorization": f"Bearer {session_token}"},
        {"Cookie": f"monarr_session={session_token}"},
    ):
        cases.extend(
            [
                ("/seerr/api/v1/request?take=20&skip=0&filter=all", auth_headers, "/seerr/api/v1/request"),
                ("/seerr/api/v1/request/count", auth_headers, "/seerr/api/v1/request/count"),
                (f"/seerr/api/v1/request/{target_req_id}", auth_headers, "/seerr/api/v1/request/{id}"),
                ("/seerr/api/v1/auth/me", auth_headers, "/seerr/api/v1/auth/me"),
                ("/api/v1/requests/mine", auth_headers, "/api/v1/requests/mine"),
            ]
        )
    cases.extend(
        [
            (
                "/seerr/api/v1/request?take=20&skip=0&filter=all",
                {"Cookie": f"monarr_session={session_token}", "X-Api-Key": seerr_key},
                "/seerr/api/v1/request",
            ),
            (
                "/seerr/api/v1/auth/me",
                {"Cookie": f"monarr_session={session_token}", "X-Api-Key": seerr_key},
                "/seerr/api/v1/auth/me",
            ),
        ]
    )
    for idx, (path, headers, route) in enumerate(cases):
        if idx > 0 and idx % 4 == 0 and active_session and positive_secrets is not None:
            reset_auth_failures(port, active_session, positive_secrets)
        _, body, _ = http_json(
            port,
            "GET",
            path,
            negative_secrets,
            headers=headers,
            expected=(401, 403),
            route_template=route,
        )
        assert not isinstance(body, list) and (
            not isinstance(body, dict)
            or ("results" not in body and "total" not in body and "id" not in body)
        )


def assert_separate_session_logout_revocation(
    port, fixture, positive_secrets, negative_secrets
):
    """Verify separate requester session Bearer/Cookie reads, native logout, and post-logout denial."""
    alice_pw = fixture["alice"]["password"]
    alice_sess = fixture["alice"]["session"]
    alice_reqs = fixture["alice"]["requests"]
    alice_ids = {r["id"] for r in alice_reqs}

    logout_sess, _ = login_user_with_details(
        port, "alice_req_u1", alice_pw, negative_secrets
    )
    fixture["all_secrets"].append(logout_sess)

    assert_session_bearer_and_cookie_reads(
        port,
        logout_sess,
        alice_ids,
        {"total": 2, "movie": 1, "tv": 1, "pending": 2},
        positive_secrets,
    )

    _, logout_body, _ = http_json(
        port,
        "POST",
        "/api/v1/auth/logout",
        negative_secrets,
        headers=session_write_headers(port, logout_sess),
        expected=(200,),
        route_template="/api/v1/auth/logout",
    )
    assert isinstance(logout_body, dict)
    assert logout_body.get("ok") is True and logout_body.get("revoked") is True

    assert_session_denied_both_forms(
        port,
        logout_sess,
        alice_reqs[0]["id"],
        fixture["seerr_key"],
        negative_secrets,
        active_session=alice_sess,
        positive_secrets=positive_secrets,
    )

    # Active requester session remains unaffected (also resets loopback auth-failure tracking).
    _, active_count, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request/count",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request/count",
    )
    assert active_count["total"] == 2
    print("PASS separate_session_logout_revocation", flush=True)


@contextmanager
def edit_stopped_request_fixture(db_path):
    """Edit a disposable profile only after confirming the daemon closed its WAL."""
    path = Path(db_path).absolute()
    assert path.is_file() and not path.is_symlink()
    vb.assert_no_sqlite_sidecars(path, context="stopped request fixture")
    # Some system SQLite libraries persist even an empty WAL and SHM. Use
    # SQLite's own journal transition while this fixture has one offline writer.
    # Preserve the daemon's WAL mode and the strict sidecar check on both sides.
    with closing(sqlite3.connect(path.as_uri() + "?mode=rw", uri=True)) as conn:
        lock = conn.execute("PRAGMA locking_mode=EXCLUSIVE").fetchone()
        assert lock == ("exclusive",)
        original = conn.execute("PRAGMA journal_mode").fetchone()
        assert original in (("wal",), ("delete",))
        if original == ("wal",):
            mode = conn.execute("PRAGMA journal_mode=DELETE").fetchone()
            assert mode == ("delete",)
        try:
            with conn:
                yield conn
        finally:
            if original == ("wal",):
                mode = conn.execute("PRAGMA journal_mode=WAL").fetchone()
                assert mode == original
    vb.assert_no_sqlite_sidecars(path, context="edited request fixture")


def expire_sacrificial_session_in_db(db_path, user_id, session_token, session_id=None):
    """Set `expires_at` into the past for a single sacrificial `user_sessions` row while stopped."""
    past_rfc3339 = "2020-01-01T00:00:00+00:00"
    token_hash = hashlib.sha256(session_token.encode("utf-8")).hexdigest()
    with edit_stopped_request_fixture(db_path) as conn:
        if session_id:
            cur = conn.execute(
                "UPDATE user_sessions SET expires_at = ? WHERE id = ? AND user_id = ?",
                (past_rfc3339, session_id, user_id),
            )
        else:
            cur = conn.execute(
                "UPDATE user_sessions SET expires_at = ? WHERE token_hash = ? AND user_id = ?",
                (past_rfc3339, token_hash, user_id),
            )
        assert cur.rowcount == 1, f"expected 1 sacrificial session row, updated {cur.rowcount}"
        active_remaining = conn.execute(
            "SELECT COUNT(*) FROM user_sessions WHERE user_id = ? AND expires_at > ? AND revoked_at IS NULL",
            (user_id, past_rfc3339),
        ).fetchone()[0]
        assert active_remaining >= 1


def assert_bob_revoked_denial(port, fixture, negative_secrets, positive_secrets):
    """Verify revoked Bob session, mixed-credential fallback, and login are denied."""
    bob_sess = fixture["bob"]["session"]
    bob_req_id = fixture["bob"]["requests"][0]["id"]
    alice_req_id = fixture["alice"]["requests"][0]["id"]
    alice_sess = fixture["alice"]["session"]

    denial_cases = (
        (
            "/seerr/api/v1/request",
            {"Cookie": f"monarr_session={bob_sess}"},
            (401,),
            False,
            "/seerr/api/v1/request",
        ),
        (
            "/seerr/api/v1/request/count",
            {"Cookie": f"monarr_session={bob_sess}"},
            (401,),
            False,
            "/seerr/api/v1/request/count",
        ),
        (
            f"/seerr/api/v1/request/{bob_req_id}",
            {"Cookie": f"monarr_session={bob_sess}"},
            (401,),
            False,
            "/seerr/api/v1/request/{id}",
        ),
        (
            f"/seerr/api/v1/request/{alice_req_id}",
            {"Cookie": f"monarr_session={bob_sess}"},
            (401,),
            False,
            "/seerr/api/v1/request/{id}",
        ),
        (
            "/seerr/api/v1/request",
            {"Cookie": f"monarr_session={bob_sess}", "X-Api-Key": fixture["seerr_key"]},
            (401,),
            False,
            "/seerr/api/v1/request",
        ),
        (
            "/seerr/api/v1/auth/me",
            {"Cookie": f"monarr_session={bob_sess}"},
            (401, 403),
            False,
            "/seerr/api/v1/auth/me",
        ),
        (
            "/seerr/api/v1/auth/me",
            {"Authorization": f"Bearer {bob_sess}"},
            (401, 403),
            False,
            "/seerr/api/v1/auth/me",
        ),
        (
            "/seerr/api/v1/auth/me",
            {"Cookie": f"monarr_session={bob_sess}", "X-Api-Key": fixture["seerr_key"]},
            (401, 403),
            False,
            "/seerr/api/v1/auth/me",
        ),
        (
            "/api/v1/requests/mine",
            {"Cookie": f"monarr_session={bob_sess}"},
            (401,),
            True,
            "/api/v1/requests/mine",
        ),
        (
            "/api/v1/requests/mine",
            {"Authorization": f"Bearer {bob_sess}"},
            (401,),
            True,
            "/api/v1/requests/mine",
        ),
    )
    for idx, (path, headers, expected_statuses, require_no_store, route) in enumerate(denial_cases):
        if idx > 0 and idx % 4 == 0:
            reset_auth_failures(port, alice_sess, positive_secrets)
        _, body, resp_headers = http_json(
            port,
            "GET",
            path,
            negative_secrets,
            headers=headers,
            expected=expected_statuses,
            route_template=route,
        )
        assert not isinstance(body, list) and (
            not isinstance(body, dict) or "results" not in body
        )
        if require_no_store:
            assert resp_headers.get("cache-control") == "private, no-store"

    # Disabled Bob cannot re-login.
    http_json(
        port,
        "POST",
        "/api/v1/auth/login",
        negative_secrets,
        payload={
            "username": "bob_req_u2",
            "password": fixture["bob"]["password"],
        },
        expected=(401,),
        route_template="/api/v1/auth/login",
    )

    # Reset auth-failure tracking on loopback with a valid Alice request.
    reset_auth_failures(port, alice_sess, positive_secrets)


def assert_cross_access_and_mixed_credentials(port, fixture, negative_secrets, positive_secrets):
    """Verify cross-user read/write isolation, anonymous rejection, and mixed-credential denial."""
    alice_sess = fixture["alice"]["session"]
    bob_sess = fixture["bob"]["session"]
    alice_id = fixture["alice"]["requests"][0]["id"]
    bob_id = fixture["bob"]["requests"][0]["id"]
    service_id = fixture["service_req_id"]
    seerr_key = fixture["seerr_key"]

    def reset_auth_failures():
        http_json(
            port,
            "GET",
            "/seerr/api/v1/request/count",
            positive_secrets,
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=(200,),
            route_template="/seerr/api/v1/request/count",
        )

    # Cross-user and service-request reads must return 404 identical to nonexistent ID.
    _, missing_body, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request/nonexistent-id-0",
        negative_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(404,),
        route_template="/seerr/api/v1/request/{id}",
    )
    for sess, target_id in (
        (alice_sess, bob_id),
        (alice_sess, service_id),
        (bob_sess, alice_id),
        (bob_sess, service_id),
    ):
        _, body, _ = http_json(
            port,
            "GET",
            f"/seerr/api/v1/request/{target_id}",
            negative_secrets,
            headers={"Cookie": f"monarr_session={sess}"},
            expected=(404,),
            route_template="/seerr/api/v1/request/{id}",
        )
        assert body == missing_body

    # Status is public. A requester must still be denied the administrative
    # status route and all attempts to moderate someone else's requests.
    _, status, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/status",
        negative_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/status",
    )
    assert isinstance(status.get("version"), str) and status["version"]
    assert "appDataPath" not in status and "totalRequests" not in status
    http_json(
        port,
        "GET",
        "/seerr/api/v1/status/appdata",
        negative_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(403,),
        route_template="/seerr/api/v1/status/appdata",
    )
    for mod_action in ("approve", "decline"):
        http_json(
            port,
            "POST",
            f"/api/v1/request/{bob_id}/{mod_action}",
            negative_secrets,
            headers=session_write_headers(port, alice_sess),
            expected=(403,),
            route_template=f"/api/v1/request/{{id}}/{mod_action}",
        )
    http_json(
        port,
        "DELETE",
        f"/api/v1/request/{bob_id}",
        negative_secrets,
        headers=session_write_headers(port, alice_sess),
        expected=(403, 404),
        route_template="/api/v1/request/{id}",
    )
    http_json(
        port,
        "DELETE",
        "/api/v1/request/nonexistent-id-0",
        negative_secrets,
        headers=session_write_headers(port, alice_sess),
        expected=(404,),
        route_template="/api/v1/request/{id}",
    )

    # Anonymous and bogus session cookies must be 401 (never global).
    bad_sess = secrets.token_hex(24)
    for path, route in (
        ("/seerr/api/v1/request", "/seerr/api/v1/request"),
        ("/seerr/api/v1/request/count", "/seerr/api/v1/request/count"),
        (f"/seerr/api/v1/request/{alice_id}", "/seerr/api/v1/request/{id}"),
    ):
        http_json(port, "GET", path, negative_secrets, expected=(401,), route_template=route)
        http_json(
            port,
            "GET",
            path,
            negative_secrets,
            headers={"Cookie": f"monarr_session={bad_sess}"},
            expected=(401,),
            route_template=route,
        )
    reset_auth_failures()

    # Mixed credentials must never fall through to global snapshot.
    for path, headers, route in (
        (
            "/seerr/api/v1/request",
            {"Cookie": f"monarr_session={alice_sess}", "X-Api-Key": seerr_key},
            "/seerr/api/v1/request",
        ),
        (
            "/seerr/api/v1/request/count",
            {"Cookie": f"monarr_session={alice_sess}", "X-Api-Key": seerr_key},
            "/seerr/api/v1/request/count",
        ),
        (
            f"/seerr/api/v1/request/{bob_id}",
            {"Cookie": f"monarr_session={alice_sess}", "X-Api-Key": seerr_key},
            "/seerr/api/v1/request/{id}",
        ),
        (
            f"/seerr/api/v1/request?apikey={seerr_key}",
            {"Cookie": f"monarr_session={alice_sess}"},
            "/seerr/api/v1/request?apikey=<redacted>",
        ),
        (
            "/seerr/api/v1/request",
            {
                "Cookie": f"monarr_session={alice_sess}",
                "Authorization": f"Bearer {seerr_key}",
            },
            "/seerr/api/v1/request",
        ),
        (
            "/seerr/api/v1/request",
            {"Cookie": f"monarr_session={bad_sess}", "X-Api-Key": seerr_key},
            "/seerr/api/v1/request",
        ),
    ):
        _, body, _ = http_json(
            port,
            "GET",
            path,
            negative_secrets,
            headers=headers,
            expected=(401, 403),
            route_template=route,
        )
        assert not isinstance(body, dict) or "results" not in body
    reset_auth_failures()


def assert_idempotency_and_same_target_replay(port, fixture, positive_secrets, negative_secrets):
    """Verify Idempotency-Key replay, key conflict, same-target duplicate rejection, and 3-item pagination."""
    alice_sess = fixture["alice"]["session"]
    bob_sess = fixture["bob"]["session"]
    idem_key = f"p08e-{secrets.token_hex(12)}"
    fixture["all_secrets"].append(idem_key)

    payload = {"kind": "movie", "title": "Alice Lifecycle Film", "tmdb_id": 880005}
    created = submit_session_request(
        port,
        alice_sess,
        payload,
        positive_secrets,
        extra_headers={"Idempotency-Key": idem_key},
    )
    lifecycle_id = created["id"]

    # Exact ID join via compatibility GET
    _, detail, _ = http_json(
        port,
        "GET",
        f"/seerr/api/v1/request/{lifecycle_id}",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request/{id}",
    )
    assert detail["id"] == lifecycle_id
    assert detail["status"] == 1
    assert detail["media"]["tmdbId"] == 880005

    # Exact replay with same Idempotency-Key returns same ID without incrementing count
    replayed = submit_session_request(
        port,
        alice_sess,
        payload,
        positive_secrets,
        extra_headers={"Idempotency-Key": idem_key},
    )
    assert replayed["id"] == lifecycle_id

    _, count_after, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request/count",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request/count",
    )
    assert count_after["total"] == 3
    assert count_after["movie"] == 2
    assert count_after["tv"] == 1

    # Conflicting payload with same Idempotency-Key must be rejected
    submit_session_request(
        port,
        alice_sess,
        {"kind": "movie", "title": "Alice Conflict Film", "tmdb_id": 880006},
        negative_secrets,
        extra_headers={"Idempotency-Key": idem_key},
        expected=(403,),
    )

    # Same-target replay with a different key or no key must be rejected
    submit_session_request(
        port,
        alice_sess,
        payload,
        negative_secrets,
        extra_headers={"Idempotency-Key": f"p08e-{secrets.token_hex(12)}"},
        expected=(403,),
    )
    submit_session_request(port, alice_sess, payload, negative_secrets, expected=(403,))

    # Cross-user access to the newly created request must return 404
    http_json(
        port,
        "GET",
        f"/seerr/api/v1/request/{lifecycle_id}",
        negative_secrets,
        headers={"Cookie": f"monarr_session={bob_sess}"},
        expected=(404,),
        route_template="/seerr/api/v1/request/{id}",
    )

    # take/skip pagination over 3 requests
    _, p1, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request?take=2&skip=0&filter=all",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request",
    )
    _, p2, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request?take=2&skip=2&filter=all",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request",
    )
    assert p1["pageInfo"] == {"pages": 2, "pageSize": 2, "results": 3, "page": 1}
    assert p2["pageInfo"] == {"pages": 2, "pageSize": 2, "results": 3, "page": 2}
    expected_ids = {r["id"] for r in fixture["alice"]["requests"]} | {lifecycle_id}
    assert {r["id"] for r in p1["results"]} | {r["id"] for r in p2["results"]} == expected_ids

    fixture["lifecycle_req"] = created
    fixture["lifecycle_idem_key"] = idem_key
    fixture["lifecycle_payload"] = payload


def assert_lifecycle_and_replay_across_restart(
    port, auth_token, fixture, positive_secrets, negative_secrets
):
    """Verify idempotency replay, same-target rejection, permission persistence, and lifecycle across restart."""
    alice_sess = fixture["alice"]["session"]
    bob_sess = fixture["bob"]["session"]
    lifecycle_id = fixture["lifecycle_req"]["id"]
    idem_key = fixture["lifecycle_idem_key"]
    payload = fixture["lifecycle_payload"]

    # Bob's role was changed to 'viewer' before restart: reads remain allowed, submissions are denied
    assert_bob_reads(port, fixture, positive_secrets)
    submit_session_request(
        port,
        bob_sess,
        {"kind": "movie", "title": "Bob Viewer Denied", "tmdb_id": 603099},
        negative_secrets,
        expected=(403,),
    )

    # Idempotency replay & same-target rejection persist across restart
    replayed = submit_session_request(
        port,
        alice_sess,
        payload,
        positive_secrets,
        extra_headers={"Idempotency-Key": idem_key},
    )
    assert replayed["id"] == lifecycle_id
    submit_session_request(
        port,
        alice_sess,
        payload,
        negative_secrets,
        extra_headers={"Idempotency-Key": f"p08e-{secrets.token_hex(12)}"},
        expected=(403,),
    )

    # Unknown ID moderation denial
    http_json(
        port,
        "POST",
        "/api/v1/request/nonexistent-id-0/decline",
        negative_secrets,
        headers={"Authorization": f"Bearer {auth_token}"},
        payload={"reason": "unknown"},
        expected=(404,),
        route_template="/api/v1/request/{id}/decline",
    )

    # Admin declines lifecycle_id; Alice sees Seerr declined status (3) and cannot self-delete
    http_json(
        port,
        "POST",
        f"/api/v1/request/{lifecycle_id}/decline",
        positive_secrets,
        headers={"Authorization": f"Bearer {auth_token}"},
        payload={"reason": "synthetic decline"},
        expected=(200,),
        route_template="/api/v1/request/{id}/decline",
    )
    _, declined_detail, _ = http_json(
        port,
        "GET",
        f"/seerr/api/v1/request/{lifecycle_id}",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request/{id}",
    )
    assert declined_detail["status"] == 3
    assert declined_detail["media"]["status"] == 1

    _, count_declined, _ = http_json(
        port,
        "GET",
        "/seerr/api/v1/request/count",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request/count",
    )
    assert count_declined["total"] == 3
    assert count_declined["pending"] == 2
    assert count_declined["declined"] == 1

    http_json(
        port,
        "DELETE",
        f"/api/v1/request/{lifecycle_id}",
        negative_secrets,
        headers=session_write_headers(port, alice_sess),
        expected=(403,),
        route_template="/api/v1/request/{id}",
    )

    # Admin deletes declined request; Alice sees 404
    http_json(
        port,
        "DELETE",
        f"/api/v1/request/{lifecycle_id}",
        positive_secrets,
        headers={"Authorization": f"Bearer {auth_token}"},
        expected=(200,),
        route_template="/api/v1/request/{id}",
    )
    http_json(
        port,
        "GET",
        f"/seerr/api/v1/request/{lifecycle_id}",
        negative_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(404,),
        route_template="/seerr/api/v1/request/{id}",
    )

    # Owner can delete their own pending request
    transient = submit_session_request(
        port,
        alice_sess,
        {"kind": "movie", "title": "Alice Transient Film", "tmdb_id": 880007},
        positive_secrets,
    )
    temp_id = transient["id"]
    http_json(
        port,
        "GET",
        f"/seerr/api/v1/request/{temp_id}",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request/{id}",
    )
    http_json(
        port,
        "DELETE",
        f"/api/v1/request/{temp_id}",
        positive_secrets,
        headers=session_write_headers(port, alice_sess),
        expected=(200,),
        route_template="/api/v1/request/{id}",
    )
    http_json(
        port,
        "GET",
        f"/seerr/api/v1/request/{temp_id}",
        negative_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(404,),
        route_template="/seerr/api/v1/request/{id}",
    )


def extract_list_entries(body, keys=("requests", "items", "issues", "results")):
    """Extract a list of entry dicts from either a raw JSON array or a wrapped object."""
    if isinstance(body, list):
        return body
    if isinstance(body, dict):
        for key in keys:
            val = body.get(key)
            if isinstance(val, list):
                return val
    raise AssertionError(f"expected list or wrapped list payload, got {type(body).__name__}")


def assert_native_requests_mine(
    port, auth_token, fixture, positive_secrets, negative_secrets, *, include_bob=True
):
    """Verify GET /api/v1/requests/mine returns session-scoped row objects with strict schema and denials."""
    alice_sess = fixture["alice"]["session"]
    alice_user_id = fixture["alice"]["user"]["id"]
    alice_ids = {r["id"] for r in fixture["alice"]["requests"]}
    bob_sess = fixture["bob"]["session"]
    bob_id = fixture["bob"]["requests"][0]["id"]
    bob_user_id = fixture["bob"]["user"]["id"]
    service_id = fixture["service_req_id"]
    seerr_key = fixture["seerr_key"]

    allowed_fields = frozenset(
        {
            "id",
            "user_id",
            "requested_by_user_id",
            "title",
            "kind",
            "status",
            "media_status",
            "created_at",
            "updated_at",
            "requested_by",
            "is_4k",
        }
    )

    def assert_mine_rows(headers, expected_ids, expected_user_id, forbidden_ids):
        _, rows, resp_headers = http_json(
            port,
            "GET",
            "/api/v1/requests/mine",
            positive_secrets,
            headers=headers,
            expected=(200,),
            route_template="/api/v1/requests/mine",
        )
        assert resp_headers.get("cache-control") == "private, no-store"
        assert isinstance(rows, list)
        row_ids = []
        for row in rows:
            assert isinstance(row, dict)
            unexpected = set(row.keys()) - allowed_fields
            assert not unexpected, f"unexpected fields in /api/v1/requests/mine row: {sorted(unexpected)}"
            row_id = row.get("id")
            assert isinstance(row_id, str) and row_id and row_id == row_id.strip()
            owner_values = [
                row.get(k)
                for k in ("user_id", "requested_by_user_id")
                if row.get(k) is not None
            ]
            assert owner_values and all(
                isinstance(val, str) and val == expected_user_id for val in owner_values
            )
            row_ids.append(row_id)
        assert len(row_ids) == len(set(row_ids)), "duplicate request ids in /api/v1/requests/mine"
        assert set(row_ids) == expected_ids
        for fid in forbidden_ids:
            assert fid not in row_ids

    # WEB-P1-04 accepts a login session in either form. Exercise the same
    # ownership, projection and no-store requirements on every successful read.
    def assert_session_rows(sess, expected_ids, expected_user_id, forbidden_ids):
        cookie = {"Cookie": f"monarr_session={sess}"}
        bearer = {"Authorization": f"Bearer {sess}"}
        for headers in (cookie, bearer, {**cookie, **bearer}):
            assert_mine_rows(headers, expected_ids, expected_user_id, forbidden_ids)

    assert_session_rows(alice_sess, alice_ids, alice_user_id, {bob_id, service_id})
    if include_bob:
        assert_session_rows(bob_sess, {bob_id}, bob_user_id, alice_ids | {service_id})

    path = "/api/v1/requests/mine"
    alice_cookie = {"Cookie": f"monarr_session={alice_sess}"}
    bad_sess = secrets.token_hex(24)
    # The configured-token middleware returns 401 when no identity validates.
    # An admin token or a user session mixed with an API key reaches the
    # personal endpoint, which rejects these credentials with 403.
    denial_cases = [
        (path, {}, 401),
        (path, {"Cookie": f"monarr_session={bad_sess}"}, 401),
        (path, {"Authorization": f"Bearer {bad_sess}"}, 401),
        (path, {"X-Api-Key": seerr_key}, 401),
        (path, {"Authorization": f"Bearer {auth_token}"}, 403),
        (path, {**alice_cookie, "Authorization": f"Bearer {auth_token}"}, 403),
        (path, {**alice_cookie, "X-Api-Key": seerr_key}, 403),
        (f"{path}?user_id={bob_user_id}", alice_cookie, 400),
        (f"{path}?take=5", alice_cookie, 400),
        (f"{path}?", alice_cookie, 400),
    ]
    for idx, (target, headers, status) in enumerate(denial_cases):
        if idx > 0 and idx % 4 == 0:
            reset_auth_failures(port, alice_sess, positive_secrets, path=path)
        _, body, resp_headers = http_json(
            port,
            "GET",
            target,
            negative_secrets,
            headers=headers,
            expected=(status,),
            route_template=path,
        )
        assert not isinstance(body, list)
        assert resp_headers.get("cache-control") == "private, no-store"

    # Reset auth-failure tracking on loopback with a valid Alice request.
    reset_headers = reset_auth_failures(
        port, alice_sess, positive_secrets, path="/api/v1/requests/mine"
    )
    assert reset_headers.get("cache-control") == "private, no-store"
    print("PASS native_requests_mine", flush=True)


def assert_shared_request_feed_redaction(port, fixture, positive_secrets):
    """Verify older shared feed GET /api/v1/request retains titles while redacting other users' PII."""
    alice_sess = fixture["alice"]["session"]
    alice_ids = {r["id"] for r in fixture["alice"]["requests"]}
    bob_id = fixture["bob"]["requests"][0]["id"]
    service_id = fixture["service_req_id"]

    _, feed_body, _ = http_json(
        port,
        "GET",
        "/api/v1/request",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/api/v1/request",
    )
    entries = extract_list_entries(feed_body, keys=("requests", "items"))
    by_id = {entry["id"]: entry for entry in entries if isinstance(entry, dict) and entry.get("id")}
    assert (alice_ids | {bob_id, service_id}).issubset(set(by_id))
    assert by_id[bob_id].get("title") == "Bob Synthetic Film"
    assert by_id[service_id].get("title") == "Service Synthetic Film"

    redacted_keys = (
        "user_id",
        "requested_by_user_id",
        "requester_id",
        "owner_id",
        "email",
        "user_email",
        "requested_by_email",
        "requester_email",
        "plex_email",
        "plex_id",
    )
    for other_id in (bob_id, service_id):
        other = by_id[other_id]
        for key in redacted_keys:
            assert key not in other, f"expected {key} redacted on shared feed entry"
    print("PASS shared_request_feed_redaction", flush=True)


def assert_issues_report_and_list(port, auth_token, fixture, positive_secrets, negative_secrets):
    """Verify user-scoped issue reporting/listing, admin visibility, and anti-spoofing/cross-user comment denial."""
    alice_sess = fixture["alice"]["session"]
    alice_user_id = fixture["alice"]["user"]["id"]
    bob_sess = fixture["bob"]["session"]
    bob_user_id = fixture["bob"]["user"]["id"]

    _, alice_issue, _ = http_json(
        port,
        "POST",
        "/api/v1/issues",
        positive_secrets,
        headers=session_write_headers(port, alice_sess),
        payload={
            "title": "Alice Synthetic Issue",
            "kind": "movie",
            "issue_type": "video",
            "message": "Alice synthetic video playback issue",
        },
        expected=(201,),
        route_template="/api/v1/issues",
    )
    assert isinstance(alice_issue, dict) and alice_issue.get("id")
    assert alice_issue.get("title") == "Alice Synthetic Issue"
    if "reported_by_user_id" in alice_issue and alice_issue["reported_by_user_id"] is not None:
        assert alice_issue["reported_by_user_id"] == alice_user_id

    _, bob_issue, _ = http_json(
        port,
        "POST",
        "/api/v1/issues",
        positive_secrets,
        headers=session_write_headers(port, bob_sess),
        payload={
            "title": "Bob Synthetic Issue",
            "kind": "tv",
            "issue_type": "audio",
            "message": "Bob synthetic audio sync issue",
        },
        expected=(201,),
        route_template="/api/v1/issues",
    )
    assert isinstance(bob_issue, dict) and bob_issue.get("id")
    assert bob_issue.get("title") == "Bob Synthetic Issue"
    if "reported_by_user_id" in bob_issue and bob_issue["reported_by_user_id"] is not None:
        assert bob_issue["reported_by_user_id"] == bob_user_id

    for sess, own_id, own_title, foreign_id, foreign_title, owner_uid in (
        (
            alice_sess,
            alice_issue["id"],
            "Alice Synthetic Issue",
            bob_issue["id"],
            "Bob Synthetic Issue",
            alice_user_id,
        ),
        (
            bob_sess,
            bob_issue["id"],
            "Bob Synthetic Issue",
            alice_issue["id"],
            "Alice Synthetic Issue",
            bob_user_id,
        ),
    ):
        for headers in (
            {"Cookie": f"monarr_session={sess}"},
            {"Authorization": f"Bearer {sess}"},
        ):
            _, listed, _ = http_json(
                port,
                "GET",
                "/api/v1/issues",
                positive_secrets,
                headers=headers,
                expected=(200,),
                route_template="/api/v1/issues",
            )
            entries = extract_list_entries(listed, keys=("issues", "items", "results"))
            listed_ids = {e.get("id") for e in entries if isinstance(e, dict)}
            listed_titles = {e.get("title") for e in entries if isinstance(e, dict)}
            assert own_id in listed_ids
            assert own_title in listed_titles
            assert foreign_id not in listed_ids
            assert foreign_title not in listed_titles
            for entry in entries:
                assert isinstance(entry, dict)
                owner_vals = [
                    entry.get(k)
                    for k in ("reported_by_user_id", "user_id")
                    if entry.get(k) is not None
                ]
                assert owner_vals and all(val == owner_uid for val in owner_vals)

    _, admin_listed, _ = http_json(
        port,
        "GET",
        "/api/v1/issues",
        positive_secrets,
        headers={"Authorization": f"Bearer {auth_token}"},
        expected=(200,),
        route_template="/api/v1/issues",
    )
    admin_entries = extract_list_entries(admin_listed, keys=("issues", "items", "results"))
    admin_ids = {e.get("id") for e in admin_entries if isinstance(e, dict)}
    assert {alice_issue["id"], bob_issue["id"]}.issubset(admin_ids)

    http_json(
        port,
        "GET",
        "/api/v1/issues",
        negative_secrets,
        headers={"Authorization": f"Bearer {alice_sess}", "X-Api-Key": fixture["seerr_key"]},
        expected=(403,),
        route_template="/api/v1/issues",
    )

    alice_issue_id = alice_issue["id"]
    alice_username = fixture["alice"]["user"].get("username", "alice_req_u1")
    _, alice_comment, _ = http_json(
        port,
        "POST",
        f"/api/v1/issues/{alice_issue_id}/comments",
        positive_secrets,
        headers=session_write_headers(port, alice_sess),
        payload={
            "body": "Alice synthetic issue comment",
            "author_name": "spoofed_author",
            "author_id": bob_user_id,
            "user_id": bob_user_id,
        },
        expected=(200, 201),
        route_template="/api/v1/issues/{id}/comments",
    )
    assert isinstance(alice_comment, dict) and alice_comment.get("id")
    assert alice_comment.get("issue_id") == alice_issue_id
    assert alice_comment.get("user_id") == alice_user_id
    assert alice_comment.get("author_name") == alice_username
    assert alice_comment.get("author_name") != "spoofed_author"
    assert alice_comment.get("body") == "Alice synthetic issue comment"

    # Status writes and single-issue lookup must preserve ownership and comments.
    issue_path = f"/api/v1/issues/{alice_issue_id}"
    admin_headers = {"Authorization": f"Bearer {auth_token}"}
    alice_headers = {"Cookie": f"monarr_session={alice_sess}"}
    http_json(
        port, "GET", issue_path, negative_secrets,
        headers={"Cookie": f"monarr_session={bob_sess}"},
        expected=(404,), route_template="/api/v1/issues/{id}",
    )
    for actor, payload, http_status, expected_status in (
        (session_write_headers(port, alice_sess), {"status": "resolved"}, 403, "open"),
        (admin_headers, {"status": "open"}, 200, "open"),
        (admin_headers, {"status": "invalid"}, 400, "open"),
        (admin_headers, {}, 400, "open"),
        (admin_headers, {"status": "resolved"}, 200, "resolved"),
        (admin_headers, {"status": "resolved"}, 200, "resolved"),
        (admin_headers, {"status": "open"}, 200, "open"),
    ):
        http_json(
            port, "PATCH", issue_path + "/status", positive_secrets,
            headers=actor, payload=payload, expected=(http_status,),
            route_template="/api/v1/issues/{id}/status",
        )
        _, detail, _ = http_json(
            port, "GET", issue_path, positive_secrets,
            headers=alice_headers, expected=(200,), route_template="/api/v1/issues/{id}",
        )
        assert detail["status"] == expected_status
        assert [c["id"] for c in detail["comments"]] == [alice_comment["id"]]

    missing_comment_status, missing_comment_body, _ = http_json(
        port,
        "POST",
        "/api/v1/issues/nonexistent-issue-id-0/comments",
        negative_secrets,
        headers=session_write_headers(port, bob_sess),
        payload={"body": "Bob comment on missing issue"},
        expected=(404,),
        route_template="/api/v1/issues/{id}/comments",
    )
    assert not isinstance(missing_comment_body, dict) or "id" not in missing_comment_body

    bob_comment_status, bob_comment_body, _ = http_json(
        port,
        "POST",
        f"/api/v1/issues/{alice_issue_id}/comments",
        negative_secrets,
        headers=session_write_headers(port, bob_sess),
        payload={"body": "Bob cross-user comment attempt"},
        expected=(403, 404),
        route_template="/api/v1/issues/{id}/comments",
    )
    assert bob_comment_status in (403, 404)
    assert not isinstance(bob_comment_body, dict) or "id" not in bob_comment_body

    spoof_title = "Alice Spoofed Reporter Issue"
    spoof_status, spoof_body, _ = http_json(
        port,
        "POST",
        "/api/v1/issues",
        negative_secrets,
        headers=session_write_headers(port, alice_sess),
        payload={
            "title": spoof_title,
            "kind": "movie",
            "issue_type": "subtitle",
            "message": "Attempted reporter spoofing",
            "reported_by_user_id": bob_user_id,
        },
        expected=(201, 400, 403),
        route_template="/api/v1/issues",
    )
    if spoof_status == 201:
        assert isinstance(spoof_body, dict) and spoof_body.get("id")
        assert spoof_body.get("reported_by_user_id") != bob_user_id
        if "reported_by_user_id" in spoof_body and spoof_body["reported_by_user_id"] is not None:
            assert spoof_body["reported_by_user_id"] == alice_user_id

    _, after_spoof, _ = http_json(
        port,
        "GET",
        "/api/v1/issues",
        positive_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/api/v1/issues",
    )
    after_entries = extract_list_entries(after_spoof, keys=("issues", "items", "results"))
    for entry in after_entries:
        if isinstance(entry, dict) and entry.get("title") == spoof_title:
            assert spoof_status == 201, "rejected spoof must not persist issue entry"
            assert entry.get("reported_by_user_id") != bob_user_id
    _, bob_after_spoof, _ = http_json(
        port,
        "GET",
        "/api/v1/issues",
        positive_secrets,
        headers={"Cookie": f"monarr_session={bob_sess}"},
        expected=(200,),
        route_template="/api/v1/issues",
    )
    bob_after_entries = extract_list_entries(bob_after_spoof, keys=("issues", "items", "results"))
    assert all(
        not (isinstance(entry, dict) and entry.get("title") == spoof_title)
        for entry in bob_after_entries
    )
    print("PASS issues_report_and_list", flush=True)


SEERR_AUTH_ME_FORBIDDEN_KEYS = frozenset(
    {
        "raw_user",
        "rawUser",
        "user_id",
        "userId",
        "internal_id",
        "internalId",
        "uuid",
        "permissions",
        "password",
        "password_hash",
        "passwordHash",
        "salt",
        "secret",
        "token",
        "session_id",
        "sessionId",
        "token_hash",
        "tokenHash",
        "api_key",
        "apiKey",
        "settings",
        "credentials",
        "credential",
        "provider",
        "providers",
        "plex_token",
        "plexToken",
        "jellyfin_token",
        "emby_token",
    }
)


def assert_seerr_auth_me(port, fixture, negative_secrets, *, include_bob=True):
    """Verify GET /seerr/api/v1/auth/me for enabled session principals via Cookie and Bearer."""
    alice_user_id = fixture["alice"]["user"]["id"]
    bob_user_id = fixture["bob"]["user"]["id"]
    me_secrets = list(negative_secrets) + [alice_user_id, bob_user_id]

    targets = [("alice", "alice_req_u1", "bob_req_u2")]
    if include_bob:
        targets.append(("bob", "bob_req_u2", "alice_req_u1"))

    for key, expected_username, other_username in targets:
        sess = fixture[key]["session"]
        responses = []
        for headers in (
            {"Cookie": f"monarr_session={sess}"},
            {"Authorization": f"Bearer {sess}"},
        ):
            _, body, resp_headers = http_json(
                port,
                "GET",
                "/seerr/api/v1/auth/me",
                me_secrets,
                headers=headers,
                expected=(200,),
                route_template="/seerr/api/v1/auth/me",
            )
            assert "no-store" in (resp_headers.get("cache-control") or "").lower()
            assert isinstance(body, dict)
            seerr_id = body.get("id")
            assert isinstance(seerr_id, int) and not isinstance(seerr_id, bool) and seerr_id > 0
            assert body.get("username") == expected_username
            assert isinstance(body.get("email"), str) and body["email"] == ""
            assert isinstance(body.get("createdAt"), str) and bool(body["createdAt"].strip())
            assert isinstance(body.get("updatedAt"), str) and bool(body["updatedAt"].strip())
            forbidden = SEERR_AUTH_ME_FORBIDDEN_KEYS & set(body.keys())
            assert not forbidden, f"forbidden keys in /seerr/api/v1/auth/me: {sorted(forbidden)}"
            serialized = json.dumps(body)
            assert other_username not in serialized
            responses.append(body)

        assert responses[0] == responses[1]
        expected_seerr_id = fixture[key].setdefault("seerr_id", responses[0]["id"])
        assert responses[0]["id"] == expected_seerr_id

    if include_bob:
        assert fixture["alice"]["seerr_id"] != fixture["bob"]["seerr_id"]
    print("PASS seerr_auth_me", flush=True)


def assert_seerr_auth_me_denials(port, auth_token, fixture, negative_secrets, positive_secrets):
    """Verify GET /seerr/api/v1/auth/me rejects anonymous, API key, admin token, and mixed credentials."""
    alice_sess = fixture["alice"]["session"]
    bob_sess = fixture["bob"]["session"]
    seerr_key = fixture["seerr_key"]
    bad_sess = secrets.token_hex(24)

    denial_cases = [
        ("/seerr/api/v1/auth/me", {}, "/seerr/api/v1/auth/me"),
        ("/seerr/api/v1/auth/me", {"Cookie": f"monarr_session={bad_sess}"}, "/seerr/api/v1/auth/me"),
        ("/seerr/api/v1/auth/me", {"Authorization": f"Bearer {bad_sess}"}, "/seerr/api/v1/auth/me"),
        ("/seerr/api/v1/auth/me", {"Authorization": f"Bearer {auth_token}"}, "/seerr/api/v1/auth/me"),
        ("/seerr/api/v1/auth/me", {"X-Api-Key": seerr_key}, "/seerr/api/v1/auth/me"),
        ("/seerr/api/v1/auth/me", {"Authorization": f"Bearer {seerr_key}"}, "/seerr/api/v1/auth/me"),
        (f"/seerr/api/v1/auth/me?apikey={seerr_key}", {}, "/seerr/api/v1/auth/me?apikey=<redacted>"),
        (
            f"/seerr/api/v1/auth/me?apikey={seerr_key}",
            {"Cookie": f"monarr_session={alice_sess}"},
            "/seerr/api/v1/auth/me?apikey=<redacted>",
        ),
        (
            "/seerr/api/v1/auth/me",
            {"Cookie": f"monarr_session={alice_sess}", "X-Api-Key": seerr_key},
            "/seerr/api/v1/auth/me",
        ),
        (
            "/seerr/api/v1/auth/me",
            {"Cookie": f"monarr_session={alice_sess}", "Authorization": f"Bearer {seerr_key}"},
            "/seerr/api/v1/auth/me",
        ),
        (
            "/seerr/api/v1/auth/me",
            {"Cookie": f"monarr_session={alice_sess}", "Authorization": f"Bearer {auth_token}"},
            "/seerr/api/v1/auth/me",
        ),
        (
            "/seerr/api/v1/auth/me",
            {"Cookie": f"monarr_session={alice_sess}", "Authorization": f"Bearer {bob_sess}"},
            "/seerr/api/v1/auth/me",
        ),
        (
            "/seerr/api/v1/auth/me",
            {"Cookie": f"monarr_session={bad_sess}", "X-Api-Key": seerr_key},
            "/seerr/api/v1/auth/me",
        ),
    ]
    for idx, (path, headers, route) in enumerate(denial_cases):
        if idx > 0 and idx % 4 == 0:
            reset_auth_failures(
                port, alice_sess, positive_secrets, path="/seerr/api/v1/auth/me"
            )
        _, body, _ = http_json(
            port,
            "GET",
            path,
            negative_secrets,
            headers=headers,
            expected=(401, 403),
            route_template=route,
        )
        assert not isinstance(body, dict) or ("id" not in body and "username" not in body)

    # Reset auth-failure tracking on loopback with a valid Alice request.
    reset_auth_failures(port, alice_sess, positive_secrets, path="/seerr/api/v1/auth/me")
    print("PASS seerr_auth_me_denials", flush=True)


def create_owned_seerr_request(port, fixture):
    """The same account must own a Seerr POST, its replay and its readback."""
    alice = fixture["alice"]["session"]
    headers = session_write_headers(port, alice)
    headers["Idempotency-Key"] = secrets.token_hex(18)
    hidden = fixture["all_secrets"] + [headers["Idempotency-Key"]]
    request_id = None
    # Sending the advertised defaults and omitting them are the same request.
    for defaults in ({"serverId": 0, "tags": []}, {}):
        _, row, _ = http_json(
            port, "POST", "/seerr/api/v1/request", hidden, headers=headers,
            payload={"mediaType": "movie", "mediaId": 880018, **defaults}, expected=(201,),
        )
        assert row["media"]["tmdbId"] == 880018 and row["status"] == 1
        assert isinstance(row["id"], str) and row["id"]
        if request_id is not None:
            assert request_id == row["id"]
        request_id = row["id"]
    _, detail, _ = http_json(
        port, "GET", f"/seerr/api/v1/request/{request_id}", hidden,
        headers={"Cookie": f"monarr_session={alice}"}, expected=(200,),
        route_template="/seerr/api/v1/request/{id}",
    )
    assert detail["id"] == request_id and detail["media"]["tmdbId"] == 880018
    return request_id, headers["Idempotency-Key"]


def verify_disabled_gates(
    binary, root, db_path, env, cwd, auth_token, seerr_key, fixture, active_children, replay_key
):
    """Verify fail-closed behavior when portal, seerr_compat, or requests module is disabled."""
    alice_sess = fixture["alice"]["session"]
    alice_id = fixture["alice"]["requests"][0]["id"]
    negative_secrets = fixture["all_secrets"] + [replay_key]
    existing = vb.query_sqlite_ro(db_path, "SELECT id, user_id FROM media_requests ORDER BY id")

    def check_denial(body, module_enabled):
        if not module_enabled:
            # A failed session or unrelated outage must not pass as a Requests shutdown.
            assert isinstance(body, dict) and body.get("module") == "requests"
        if isinstance(body, dict):
            assert not {"results", "media", "id"}.intersection(body)

    cases = (
        ("portal_disabled", True, False, True, (403,)),
        ("seerr_compat_disabled", True, True, False, (404,)),
        ("requests_module_disabled", False, True, True, (503,)),
    )
    for label, req_mod, portal_on, seerr_on, expected_statuses in cases:
        port = vb.free_loopback_port()
        cfg = write_request_session_config(
            root,
            port,
            auth_token,
            seerr_key,
            db_path,
            requests_enabled=req_mod,
            enable_requests_portal=portal_on,
            enable_seerr_compat=seerr_on,
        )
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        try:
            for path, route in (
                ("/seerr/api/v1/request", "/seerr/api/v1/request"),
                ("/seerr/api/v1/request/count", "/seerr/api/v1/request/count"),
                (f"/seerr/api/v1/request/{alice_id}", "/seerr/api/v1/request/{id}"),
                ("/seerr/api/v1/auth/me", "/seerr/api/v1/auth/me"),
            ):
                _, body, _ = http_json(
                    port,
                    "GET",
                    path,
                    negative_secrets,
                    headers={"Cookie": f"monarr_session={alice_sess}"},
                    expected=expected_statuses,
                    route_template=route,
                )
                check_denial(body, req_mod)
            # Even a previously successful request must recheck the current access rules.
            headers = session_write_headers(port, alice_sess)
            headers["Idempotency-Key"] = replay_key
            _, body, _ = http_json(
                port, "POST", "/seerr/api/v1/request", negative_secrets, headers=headers,
                payload={"mediaType": "movie", "mediaId": 880018}, expected=expected_statuses,
            )
            check_denial(body, req_mod)
        finally:
            vb.stop_monarr(proc, active_children)
        assert vb.query_sqlite_ro(db_path, "SELECT id, user_id FROM media_requests ORDER BY id") == existing
        print(f"PASS {label}_reads_and_replay_denied", flush=True)


def run_verification(binary):
    active_children = []
    root = Path(tempfile.mkdtemp(prefix="monarr-p08e-")).resolve()
    os.chmod(root, 0o700)

    try:
        home_dir = root / "home"
        tmp_dir = root / "tmp"
        cwd_dir = root / "cwd"
        for folder in (home_dir, tmp_dir, cwd_dir):
            folder.mkdir(mode=0o700)
        env = vb.private_env(tmp_dir, home_dir)

        db_path = root / "data" / "monarr.db"
        auth_token = secrets.token_hex(32)
        seerr_key = secrets.token_hex(24)
        base_secrets = [auth_token, seerr_key, str(root), str(db_path)]

        # Boot 1: register two users with identical display_name, submit requests, verify isolation.
        port1 = vb.free_loopback_port()
        cfg1 = write_request_session_config(root, port1, auth_token, seerr_key, db_path)
        proc1 = vb.boot_monarr(binary, cfg1, port1, env, cwd_dir, active_children)

        fixture = seed_minimal_fixture(port1, auth_token, seerr_key, base_secrets)
        positive_secrets = base_secrets + [
            fixture["alice"]["password"],
            fixture["bob"]["password"],
        ]
        negative_secrets = fixture["all_secrets"]

        assert_user_scoped_reads_and_pagination(port1, fixture, positive_secrets)
        assert_seerr_auth_me(port1, fixture, negative_secrets)
        assert_seerr_auth_me_denials(
            port1, auth_token, fixture, negative_secrets, positive_secrets
        )
        assert_native_requests_mine(
            port1, auth_token, fixture, positive_secrets, negative_secrets
        )
        assert_shared_request_feed_redaction(port1, fixture, positive_secrets)
        assert_issues_report_and_list(port1, auth_token, fixture, positive_secrets, negative_secrets)
        assert_separate_session_logout_revocation(
            port1, fixture, positive_secrets, negative_secrets
        )
        assert_cross_access_and_mixed_credentials(
            port1, fixture, negative_secrets, positive_secrets
        )
        assert_idempotency_and_same_target_replay(
            port1, fixture, positive_secrets, negative_secrets
        )

        # Issue an independent sacrificial session for Alice to test durable expiry across restart.
        expired_sess, expired_session_id = login_user_with_details(
            port1, "alice_req_u1", fixture["alice"]["password"], negative_secrets
        )
        fixture["all_secrets"].append(expired_sess)
        http_json(
            port1,
            "GET",
            "/seerr/api/v1/request/count",
            positive_secrets,
            headers={"Authorization": f"Bearer {expired_sess}"},
            expected=(200,),
            route_template="/seerr/api/v1/request/count",
        )

        # Downgrade Bob to 'viewer' before restart to verify permission persistence across restart.
        bob_id = fixture["bob"]["user"]["id"]
        http_json(
            port1,
            "PATCH",
            f"/api/v1/auth/users/{bob_id}",
            negative_secrets,
            headers={"Authorization": f"Bearer {auth_token}"},
            payload={"role": "viewer"},
            expected=(200,),
            route_template="/api/v1/auth/users/{id}",
        )
        vb.stop_monarr(proc1, active_children)
        print("PASS boot1_user_scoped_isolation_and_pagination", flush=True)

        # Verify SQLite state is clean after shutdown.
        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
        assert vb.query_sqlite_ro(db_path.with_name("telemetry.db"), "PRAGMA quick_check") == [("ok",)]
        assert (
            vb.query_sqlite_ro(
                db_path,
                "SELECT COUNT(*) FROM users WHERE display_name = ?",
                (SHARED_DISPLAY_NAME,),
            )
            == [(2,)]
        )

        # Expire only the sacrificial session row while daemon is stopped.
        expire_sacrificial_session_in_db(
            db_path,
            fixture["alice"]["user"]["id"],
            expired_sess,
            expired_session_id,
        )
        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]

        # A local title with no file allows the client to request it offline.
        with edit_stopped_request_fixture(db_path) as conn:
            conn.execute(
                """INSERT INTO catalog_items (
                    id, kind, title, year, external_id, monitored, quality_profile,
                    root_path, status, metadata_json, created_at, updated_at
                ) VALUES ('seerr-owner', 'movie', 'Seerr Owner Film', 2025, 'tmdb:880018',
                          0, 'default', ?, 'wanted', ?, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')""",
                (str(root / "movies"), json.dumps({"tmdb_id": 880018})),
            )

        # Boot 2: restart with same DB/data_dir; verify durability, expired session denial, permission change, and user revocation.
        port2 = vb.free_loopback_port()
        cfg2 = write_request_session_config(root, port2, auth_token, seerr_key, db_path)
        proc2 = vb.boot_monarr(binary, cfg2, port2, env, cwd_dir, active_children)

        assert_session_denied_both_forms(
            port2,
            expired_sess,
            fixture["alice"]["requests"][0]["id"],
            seerr_key,
            negative_secrets,
            active_session=fixture["alice"]["session"],
            positive_secrets=positive_secrets,
        )
        # Active requester session remains unaffected (also resets loopback auth-failure tracking).
        http_json(
            port2,
            "GET",
            "/seerr/api/v1/request/count",
            positive_secrets,
            headers={"Cookie": f"monarr_session={fixture['alice']['session']}"},
            expected=(200,),
            route_template="/seerr/api/v1/request/count",
        )
        print("PASS boot2_expired_session_denial", flush=True)

        # Changing a role revokes the old session in the user-update transaction.
        # Prove the old requester login stayed revoked across restart, then exercise
        # the same user's read access and write denial with a fresh viewer login.
        previous_bob_session = fixture["bob"]["session"]
        assert_session_denied_both_forms(
            port2,
            previous_bob_session,
            fixture["bob"]["requests"][0]["id"],
            seerr_key,
            negative_secrets,
            active_session=fixture["alice"]["session"],
            positive_secrets=positive_secrets,
        )
        viewer_session = login_user(
            port2, "bob_req_u2", fixture["bob"]["password"], negative_secrets
        )
        assert viewer_session != previous_bob_session
        fixture["bob"]["session"] = viewer_session
        fixture["all_secrets"].append(viewer_session)
        print("PASS boot2_role_change_revoked_old_session", flush=True)

        assert_lifecycle_and_replay_across_restart(
            port2, auth_token, fixture, positive_secrets, negative_secrets
        )
        assert_user_scoped_reads_and_pagination(port2, fixture, positive_secrets)
        assert_seerr_auth_me(port2, fixture, negative_secrets)
        assert_native_requests_mine(
            port2, auth_token, fixture, positive_secrets, negative_secrets
        )

        # A signed-in viewer can read their requests but cannot create new ones.
        # The Seerr route must reject Bob before looking up the movie.
        _, denied, _ = http_json(
            port2,
            "POST",
            "/seerr/api/v1/request",
            negative_secrets,
            headers=session_write_headers(port2, viewer_session),
            payload={"mediaType": "movie", "mediaId": 550},
            expected=(403,),
            route_template="/seerr/api/v1/request",
        )
        reason = "This account cannot request standard quality titles."
        assert denied == {"error": reason, "message": reason}
        print("PASS boot2_viewer_seerr_request_denial", flush=True)

        # Revoke Bob by disabling his account (revokes all sessions in DB).
        http_json(
            port2,
            "PATCH",
            f"/api/v1/auth/users/{bob_id}",
            negative_secrets,
            headers={"Authorization": f"Bearer {auth_token}"},
            payload={"enabled": False},
            expected=(200,),
            route_template="/api/v1/auth/users/{id}",
        )
        assert_bob_revoked_denial(port2, fixture, negative_secrets, positive_secrets)

        # Alice and admin global reads remain unaffected.
        assert_user_scoped_reads_and_pagination(
            port2, fixture, positive_secrets, include_bob=False
        )
        assert_seerr_auth_me(port2, fixture, negative_secrets, include_bob=False)
        assert_native_requests_mine(
            port2, auth_token, fixture, positive_secrets, negative_secrets, include_bob=False
        )
        account_request, replay_key = create_owned_seerr_request(port2, fixture)
        vb.stop_monarr(proc2, active_children)
        assert vb.query_sqlite_ro(
            db_path, "SELECT id, user_id, status FROM media_requests WHERE title = ?",
            ("Seerr Owner Film",),
        ) == [(account_request, fixture["alice"]["user"]["id"], "pending")]
        print("PASS boot2_owned_seerr_request_replay_and_readback", flush=True)
        print("PASS boot2_restart_durability_and_revoked_user", flush=True)

        # Disabled portal / seerr_compat / requests module gates.
        verify_disabled_gates(
            binary, root, db_path, env, cwd_dir, auth_token, seerr_key, fixture, active_children, replay_key
        )
        print("PASS all_request_session_checks", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def main(argv=None):
    args = vb.parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    os.umask(0o077)
    run_verification(binary)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
