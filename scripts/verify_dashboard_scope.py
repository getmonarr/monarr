#!/usr/bin/env python3
"""Offline P16 opt-in dashboard bearer digest scope verification driver.

Stdlib-only local black-box regression script for Monarr's scoped dashboard
Bearer token (`web.dashboard_token_sha256`), `GET /api/v1/dashboard/health`,
and `GET /api/v1/metrics` over loopback.

Usage:
    python3 scripts/verify_dashboard_scope.py --binary /absolute/path/to/monarr
"""

import hashlib
import os
import secrets
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_request_session as vrs

HOST = "127.0.0.1"
DASH_HEALTH_PATH = "/api/v1/dashboard/health"
METRICS_PATH = "/api/v1/metrics"
ALLOWED_HEALTH_KEYS = {"status", "service", "jobs"}
ALLOWED_JOB_KEYS = {"known", "active", "held"}
FORBIDDEN_METRICS_SUBSTRINGS = (
    "auth_token",
    "dashboard_token",
    "seerr_compat",
    "password",
    "db_path",
    "monarr_dash_",
)


def make_dashboard_token():
    """Generate a valid `monarr_dash_<64-hex>` token and its lowercase SHA-256 hex digest."""
    token = f"monarr_dash_{secrets.token_hex(32)}"
    digest = hashlib.sha256(token.encode("ascii")).hexdigest()
    return token, digest


def write_dashboard_config(
    profile_root,
    port,
    auth_token,
    seerr_key,
    db_path,
    *,
    dashboard_token_sha256=None,
):
    """Write an isolated Monarr TOML config for loopback dashboard scope tests."""
    data_dir = profile_root / "data"
    tv_root = profile_root / "tv"
    movie_root = profile_root / "movies"
    dl_root = profile_root / "downloads"
    staging_dir = profile_root / "staging"
    for folder in (data_dir, tv_root, movie_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    dash_line = (
        f'dashboard_token_sha256="{dashboard_token_sha256}"\n'
        if dashboard_token_sha256 is not None
        else ""
    )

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
requests=true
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
enable_requests_portal=true
enable_seerr_compat=true
seerr_compat_api_key="{seerr_key}"
{dash_line}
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


def http_text(
    port,
    method,
    path,
    secrets_and_paths,
    *,
    headers=None,
    expected=(200,),
    route_template=None,
):
    """Send an HTTP request over loopback, assert status, no leaks, and return text."""
    safe_route = vrs.safe_route_template(path, route_template)
    status, data, resp_headers = vb.raw_http(
        port, method, path, headers=dict(headers or {})
    )
    if status not in expected:
        msg = vrs.format_http_failure(method, safe_route, status, expected)
        print(msg, flush=True)
        raise AssertionError(msg)
    vb.assert_no_leaks(data, secrets_and_paths)
    return status, data.decode("utf-8", errors="replace"), resp_headers


def assert_dashboard_health_ok(port, dash_token, secrets_and_paths):
    """Verify `GET /api/v1/dashboard/health` succeeds with minimal non-sensitive schema."""
    _, body, resp_headers = vrs.http_json(
        port,
        "GET",
        DASH_HEALTH_PATH,
        secrets_and_paths,
        headers={"Authorization": f"Bearer {dash_token}"},
        expected=(200,),
        route_template=DASH_HEALTH_PATH,
    )
    assert resp_headers.get("cache-control") == "no-store", (
        "expected Cache-Control: no-store on dashboard health"
    )
    assert isinstance(body, dict), "expected JSON object from dashboard health"
    assert set(body.keys()) == ALLOWED_HEALTH_KEYS, (
        f"unexpected dashboard health keys: {sorted(body.keys())}"
    )
    assert body["status"] == "ok", f"unexpected health status: {body['status']!r}"
    assert body["service"] == "monarr", f"unexpected service name: {body['service']!r}"
    jobs = body["jobs"]
    assert isinstance(jobs, dict), "expected jobs object in dashboard health"
    assert set(jobs.keys()) <= ALLOWED_JOB_KEYS, (
        f"unexpected jobs keys: {sorted(jobs.keys())}"
    )
    assert isinstance(jobs.get("known"), bool), "expected boolean jobs.known"
    if jobs["known"]:
        assert isinstance(jobs.get("active"), int) and jobs["active"] >= 0
        assert isinstance(jobs.get("held"), int) and jobs["held"] >= 0


def assert_dashboard_metrics_ok(port, dash_token, secrets_and_paths):
    """Verify `GET /api/v1/metrics` succeeds with OpenMetrics text and no sensitive data."""
    _, text, resp_headers = http_text(
        port,
        "GET",
        METRICS_PATH,
        secrets_and_paths,
        headers={"Authorization": f"Bearer {dash_token}"},
        expected=(200,),
        route_template=METRICS_PATH,
    )
    ctype = resp_headers.get("content-type", "")
    assert "text/plain" in ctype, f"unexpected metrics content-type: {ctype!r}"
    assert "no-store" in resp_headers.get("cache-control", ""), (
        "expected no-store Cache-Control on metrics"
    )
    assert "monarr_runtime_up 1" in text, "expected monarr_runtime_up 1 in metrics"
    assert "# EOF" in text, "expected OpenMetrics EOF marker"
    lower = text.lower()
    for term in FORBIDDEN_METRICS_SUBSTRINGS:
        assert term not in lower, f"forbidden term {term!r} found in metrics output"


def assert_dashboard_scope_denials(port, dash_token, user_sess, secrets_and_paths):
    """Verify dashboard token is denied on mutations, user/admin routes, and smuggling."""
    dash_headers = {"Authorization": f"Bearer {dash_token}"}

    # Mutations on allowed or other routes must be denied (403).
    for method, path, payload in (
        ("POST", DASH_HEALTH_PATH, {}),
        ("POST", METRICS_PATH, {}),
        ("PATCH", "/api/v1/config", {}),
        ("POST", "/api/v1/auth/users", {"username": "x"}),
        ("POST", "/api/v1/request", {"kind": "movie", "title": "Denied", "tmdb_id": 1}),
    ):
        vrs.http_json(
            port,
            method,
            path,
            secrets_and_paths,
            headers=dash_headers,
            payload=payload,
            expected=(403,),
            route_template=path,
        )

    # Admin and user/session routes must be denied (403).
    for path in (
        "/api/v1/status",
        "/api/v1/config",
        "/api/v1/auth/users",
        "/api/v1/auth/me",
        "/api/v1/request",
        "/seerr/api/v1/request",
    ):
        vrs.http_json(
            port,
            "GET",
            path,
            secrets_and_paths,
            headers=dash_headers,
            expected=(403,),
            route_template=path,
        )

    # Query params or mixed session cookie on allowed dashboard routes must be denied (403).
    vrs.http_json(
        port,
        "GET",
        f"{DASH_HEALTH_PATH}?probe=1",
        secrets_and_paths,
        headers=dash_headers,
        expected=(403,),
        route_template=DASH_HEALTH_PATH,
    )
    vrs.http_json(
        port,
        "GET",
        f"{METRICS_PATH}?probe=1",
        secrets_and_paths,
        headers=dash_headers,
        expected=(403,),
        route_template=METRICS_PATH,
    )
    vrs.http_json(
        port,
        "GET",
        DASH_HEALTH_PATH,
        secrets_and_paths,
        headers={**dash_headers, "Cookie": f"monarr_session={user_sess}"},
        expected=(403,),
        route_template=DASH_HEALTH_PATH,
    )


def run_verification(binary):
    active_children = []
    root = Path(tempfile.mkdtemp(prefix="monarr-p16-dash-")).resolve()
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
        tok1, digest1 = make_dashboard_token()
        tok2, digest2 = make_dashboard_token()
        wrong_dash_tok, _ = make_dashboard_token()
        user_pw = secrets.token_hex(16)

        all_secrets = [
            auth_token,
            seerr_key,
            tok1,
            digest1,
            tok2,
            digest2,
            wrong_dash_tok,
            user_pw,
            str(root),
            str(db_path),
        ]

        # Boot 1: opt-in dashboard_token_sha256=digest1, temporary user, scope + auth denials.
        port1 = vb.free_loopback_port()
        cfg1 = write_dashboard_config(
            root,
            port1,
            auth_token,
            seerr_key,
            db_path,
            dashboard_token_sha256=digest1,
        )
        proc1 = vb.boot_monarr(binary, cfg1, port1, env, cwd_dir, active_children)

        vrs.create_user(
            port1, auth_token, "dash_user_1", "Dashboard Test User", user_pw, all_secrets
        )
        user_sess = vrs.login_user(port1, "dash_user_1", user_pw, all_secrets)
        all_secrets.append(user_sess)

        # Positive checks reset AuthRateLimiter failure counter before/after 401 checks.
        assert_dashboard_health_ok(port1, tok1, all_secrets)
        assert_dashboard_metrics_ok(port1, tok1, all_secrets)

        # Unauthenticated, wrong token, admin token, and session cookie denied on dashboard routes.
        vrs.http_json(
            port1,
            "GET",
            DASH_HEALTH_PATH,
            all_secrets,
            expected=(401,),
            route_template=DASH_HEALTH_PATH,
        )
        vrs.http_json(
            port1,
            "GET",
            METRICS_PATH,
            all_secrets,
            expected=(401,),
            route_template=METRICS_PATH,
        )
        vrs.http_json(
            port1,
            "GET",
            DASH_HEALTH_PATH,
            all_secrets,
            headers={"Authorization": f"Bearer {wrong_dash_tok}"},
            expected=(401,),
            route_template=DASH_HEALTH_PATH,
        )
        vrs.http_json(
            port1,
            "GET",
            METRICS_PATH,
            all_secrets,
            headers={"Authorization": f"Bearer {wrong_dash_tok}"},
            expected=(401,),
            route_template=METRICS_PATH,
        )
        vrs.http_json(
            port1,
            "GET",
            DASH_HEALTH_PATH,
            all_secrets,
            headers={"Authorization": f"Bearer {auth_token}"},
            expected=(401,),
            route_template=DASH_HEALTH_PATH,
        )
        vrs.http_json(
            port1,
            "GET",
            DASH_HEALTH_PATH,
            all_secrets,
            headers={"Cookie": f"monarr_session={user_sess}"},
            expected=(401,),
            route_template=DASH_HEALTH_PATH,
        )

        # Reset rate limiter on loopback before scope denial checks.
        assert_dashboard_health_ok(port1, tok1, all_secrets)
        assert_dashboard_scope_denials(port1, tok1, user_sess, all_secrets)

        vb.stop_monarr(proc1, active_children)
        print("PASS boot1_dashboard_scope_and_denials", flush=True)

        # Boot 2: rotate digest1 -> digest2 across restart; old tok1 must be excluded.
        port2 = vb.free_loopback_port()
        cfg2 = write_dashboard_config(
            root,
            port2,
            auth_token,
            seerr_key,
            db_path,
            dashboard_token_sha256=digest2,
        )
        proc2 = vb.boot_monarr(binary, cfg2, port2, env, cwd_dir, active_children)

        assert_dashboard_health_ok(port2, tok2, all_secrets)
        assert_dashboard_metrics_ok(port2, tok2, all_secrets)
        assert_dashboard_scope_denials(port2, tok2, user_sess, all_secrets)

        for path in (DASH_HEALTH_PATH, METRICS_PATH, "/api/v1/status"):
            vrs.http_json(
                port2,
                "GET",
                path,
                all_secrets,
                headers={"Authorization": f"Bearer {tok1}"},
                expected=(401,),
                route_template=path,
            )

        vb.stop_monarr(proc2, active_children)
        print("PASS boot2_dashboard_token_rotation_excludes_old", flush=True)

        # Boot 3: dashboard_token_sha256 omitted (disabled); dashboard tokens must be rejected.
        port3 = vb.free_loopback_port()
        cfg3 = write_dashboard_config(
            root,
            port3,
            auth_token,
            seerr_key,
            db_path,
            dashboard_token_sha256=None,
        )
        proc3 = vb.boot_monarr(binary, cfg3, port3, env, cwd_dir, active_children)

        for tok in (tok1, tok2):
            for path in (DASH_HEALTH_PATH, METRICS_PATH):
                vrs.http_json(
                    port3,
                    "GET",
                    path,
                    all_secrets,
                    headers={"Authorization": f"Bearer {tok}"},
                    expected=(401,),
                    route_template=path,
                )

        # Admin token still works on /api/v1/status and /api/v1/metrics, but not dashboard health.
        vrs.http_json(
            port3,
            "GET",
            "/api/v1/status",
            all_secrets,
            headers={"Authorization": f"Bearer {auth_token}"},
            expected=(200,),
            route_template="/api/v1/status",
        )
        http_text(
            port3,
            "GET",
            METRICS_PATH,
            all_secrets,
            headers={"Authorization": f"Bearer {auth_token}"},
            expected=(200,),
            route_template=METRICS_PATH,
        )
        vrs.http_json(
            port3,
            "GET",
            DASH_HEALTH_PATH,
            all_secrets,
            headers={"Authorization": f"Bearer {auth_token}"},
            expected=(401,),
            route_template=DASH_HEALTH_PATH,
        )

        vb.stop_monarr(proc3, active_children)
        print("PASS boot3_dashboard_disabled_rejects", flush=True)
        print("PASS all_dashboard_scope_checks", flush=True)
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
