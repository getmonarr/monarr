#!/usr/bin/env python3
"""Offline P07 native RescanSeries and RescanMovie HTTP API verification driver.

Stdlib-only local verification for Monarr Sonarr/Radarr compatible RescanSeries
and RescanMovie command routes using a real disposable daemon, shared media
roots, multi-episode TV files, movie files, sibling isolation, symlink holds,
changed-inode holds, and same-DB restart persistence.

Usage:
    python3 scripts/verify_video_rescan.py --binary /absolute/path/to/monarr
"""

import argparse
import contextlib
import io
import json
import os
import re
import secrets
import shutil
import subprocess as sp
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb


AUTH_FAILURE_RESET_THRESHOLD = 4
SELECTION_REVISION_RE = re.compile(r"^[0-9a-f]{64}$")
WANTED_SEARCH_REPLY_KEYS = frozenset(
    {
        "kind",
        "cutoff",
        "preview_only",
        "count",
        "has_more",
        "next_after",
        "items",
        "selection_revision",
    }
)
WANTED_SEARCH_ITEM_KEYS = frozenset({"catalog_item_id", "node_id", "outcome"})
ALLOWED_BROWSER_PHASES = frozenset(
    {
        "launch_browser",
        "install_isolation",
        "open_wanted",
        "verify_lazy_backlog_unloaded",
        "open_missing_preview",
        "verify_tv_preview",
        "switch_to_movies",
        "verify_movie_preview",
        "close_missing_dialog",
        "open_cutoff_tab",
        "open_cutoff_preview",
        "close_cutoff_dialog",
        "verify_no_live_dispatch",
        "done",
        "unknown",
    }
)


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Verify Monarr native RescanSeries and RescanMovie HTTP routes."
    )
    parser.add_argument(
        "--binary",
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--browser",
        action="store_true",
        help="Also verify /pipeline/wanted backlog UI in headless WebKit against the local loopback daemon.",
    )
    parser.add_argument(
        "--assets",
        default=None,
        help="Optional directory path for UI JS/WASM assets when --browser is enabled.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline unit checks without booting monarr.",
    )
    args = parser.parse_args(argv)
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    return args


def validate_assets_dir(assets_arg):
    if assets_arg is None:
        return None
    assets_dir = Path(assets_arg)
    if not assets_dir.exists() or not assets_dir.is_dir():
        raise SystemExit("--assets must point to an existing directory")
    return str(assets_dir.resolve(strict=True))


def write_rescan_config(
    profile_root,
    port,
    auth_token,
    sonarr_key,
    radarr_key,
    db_path,
    *,
    enable_ui=False,
):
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
log_level="info"
lock_runtime_mutations=false

[modules]
indexers=false
bt_external=false
usenet=false
media_tv=true
media_movies=true
media_subtitles=false
media_feeds=false
crossseed=false
guardian=false
racer=false
transcode=false
integrity=false
collections=false
policy_sync=false
requests=false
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
bind_addr="{vb.HOST}:{port}"
auth_token="{auth_token}"
auth_bypass_local_lan=false
enable_ui={"true" if enable_ui else "false"}
enable_mcp_http=false
enable_sonarr_compat=true
enable_radarr_compat=true
sonarr_compat_api_key="{sonarr_key}"
radarr_compat_api_key="{radarr_key}"
enable_requests_portal=false
enable_seerr_compat=false
assistant_auto_triage=false
assistant_native_incidents=false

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
    return config_path, tv_root, movie_root


def boot_monarr_logged(binary, config_path, port, env, cwd, log_path, active_children):
    log_fh = open(log_path, "ab")
    try:
        os.chmod(log_path, 0o600)
        proc = sp.Popen(
            [binary, "-c", str(config_path), "serve"],
            env=env,
            cwd=str(cwd),
            stdin=sp.DEVNULL,
            stdout=log_fh,
            stderr=sp.STDOUT,
        )
    finally:
        log_fh.close()
    active_children.append(proc)

    def live():
        if proc.poll() is not None:
            raise RuntimeError(f"monarr exited prematurely with status {proc.returncode}")
        status, _, _ = vb.raw_http(port, "GET", "/livez")
        return status == 200

    vb.wait_for(live, timeout=20.0)
    return proc


def request_json(
    port,
    method,
    path,
    headers,
    secrets_and_paths,
    payload=None,
    expected=(200,),
):
    upper_method = method.upper()
    req_headers = dict(headers or {})
    body = None
    if payload is not None:
        req_headers["Content-Type"] = "application/json"
        body = json.dumps(payload).encode("utf-8")

    status, data, resp_headers = vb.raw_http(
        port, upper_method, path, body=body, headers=req_headers
    )
    vb.assert_no_leaks(data, secrets_and_paths)

    if status == 429 and 429 not in expected:
        retry_after = resp_headers.get("retry-after") if resp_headers else None
        detail = f"; retry-after={retry_after}" if retry_after is not None else ""
        raise AssertionError(
            f"{upper_method} {path} returned HTTP 429 (rate limited / auth lockout{detail}), "
            f"expected {expected}"
        )

    assert status in expected, (
        f"{upper_method} {path} returned HTTP {status}, expected {expected}"
    )
    return json.loads(data.decode("utf-8")), data


def bearer_json(port, method, path, auth_token, secrets_and_paths, payload=None, expected=(200,)):
    return request_json(
        port,
        method,
        path,
        {"Authorization": f"Bearer {auth_token}"},
        secrets_and_paths,
        payload=payload,
        expected=expected,
    )


def api_json(port, method, path, api_key, secrets_and_paths, payload=None, expected=(200,)):
    return request_json(
        port,
        method,
        path,
        {"X-Api-Key": api_key},
        secrets_and_paths,
        payload=payload,
        expected=expected,
    )


def assert_auth_negatives(port, bad_key, auth_token, secret_guards, media_secrets):
    failures_since_reset = 0

    def reset_auth_budget():
        nonlocal failures_since_reset
        bearer_json(
            port,
            "GET",
            "/api/v1/library",
            auth_token,
            media_secrets,
            expected=(200,),
        )
        failures_since_reset = 0

    for method, path, body, bad_header_name in (
        ("GET", "/sonarr/api/v3/command", None, "X-Api-Key"),
        (
            "POST",
            "/sonarr/api/v3/command",
            json.dumps({"name": "RescanSeries"}).encode("utf-8"),
            "X-Api-Key",
        ),
        ("GET", "/radarr/api/v3/command", None, "X-Api-Key"),
        (
            "POST",
            "/radarr/api/v3/command",
            json.dumps({"name": "RescanMovie"}).encode("utf-8"),
            "X-Api-Key",
        ),
        ("GET", "/api/v1/library", None, "Authorization"),
        (
            "POST",
            "/api/v1/wanted/missing/search",
            json.dumps({"kind": "tv"}).encode("utf-8"),
            "Authorization",
        ),
        (
            "POST",
            "/api/v1/wanted/cutoff/search",
            json.dumps({"kind": "movie"}).encode("utf-8"),
            "Authorization",
        ),
    ):
        for headers in (
            None,
            {
                bad_header_name: (
                    f"Bearer {bad_key}" if bad_header_name == "Authorization" else bad_key
                )
            },
        ):
            if failures_since_reset >= AUTH_FAILURE_RESET_THRESHOLD:
                reset_auth_budget()
            req_headers = dict(headers) if headers else {}
            if body is not None and req_headers:
                req_headers["Content-Type"] = "application/json"
            st, data, _ = vb.raw_http(port, method, path, body=body, headers=req_headers or None)
            label = "bad key" if headers else "no credentials"
            assert st == 401, f"expected 401 with {label} on {method} {path}, got {st}"
            vb.assert_no_leaks(data, secret_guards)
            failures_since_reset += 1

    reset_auth_budget()
    print("PASS auth_401_negatives", flush=True)


def run_command(port, base, api_key, secret_guards, payload, expected_status=201):
    obj, _ = api_json(
        port,
        "POST",
        f"{base}/command",
        api_key,
        secret_guards,
        payload=payload,
        expected=(expected_status,),
    )
    return obj


def atomic_replace_file(target_path, payload):
    tmp_path = target_path.with_name(f".replace-{target_path.name}")
    tmp_path.write_bytes(payload)
    os.replace(tmp_path, target_path)


def assert_wanted_search_negatives(port, auth_token, strict_secrets):
    for path in ("/api/v1/wanted/missing/search", "/api/v1/wanted/cutoff/search"):
        for payload, expected in (
            ({}, (400, 422)),
            ({"kind": "invalid"}, (400, 422)),
            ({"kind": "music"}, (400, 403, 422)),
            ({"kind": "tv", "unexpected": True}, (400, 422)),
            ({"kind": "tv", "limit": 26}, (400, 422)),
            ({"kind": "movie", "limit": 0}, (400, 422)),
            ({"kind": "tv", "limit": 5, "preview_only": False}, (400,)),
            (
                {
                    "kind": "tv",
                    "limit": 5,
                    "preview_only": False,
                    "expected_selection_revision": "",
                },
                (400,),
            ),
            (
                {
                    "kind": "tv",
                    "limit": 5,
                    "preview_only": False,
                    "expected_selection_revision": "not-hex",
                },
                (400,),
            ),
            (
                {
                    "kind": "tv",
                    "limit": 5,
                    "preview_only": False,
                    "expected_selection_revision": "0" * 63,
                },
                (400,),
            ),
            (
                {
                    "kind": "tv",
                    "limit": 5,
                    "preview_only": False,
                    "expected_selection_revision": "A" * 64,
                },
                (400,),
            ),
        ):
            bearer_json(
                port,
                "POST",
                path,
                auth_token,
                strict_secrets,
                payload=payload,
                expected=expected,
            )


def assert_wanted_search_response_shape(
    resp,
    expected_kind,
    expected_cutoff,
    expected_preview=True,
):
    assert isinstance(resp, dict), f"expected JSON object in {resp}"
    assert set(resp.keys()) == WANTED_SEARCH_REPLY_KEYS, (
        f"unexpected response keys {sorted(resp.keys())}, expected {sorted(WANTED_SEARCH_REPLY_KEYS)}"
    )
    assert resp.get("kind") == expected_kind, f"unexpected kind in {resp}"
    assert resp.get("cutoff") is expected_cutoff, f"unexpected cutoff in {resp}"
    assert resp.get("preview_only") is expected_preview, f"unexpected preview_only in {resp}"
    rev = resp.get("selection_revision")
    assert isinstance(rev, str) and SELECTION_REVISION_RE.fullmatch(rev), (
        f"expected 64-char lowercase hex selection_revision in {resp}"
    )
    items = resp.get("items")
    assert isinstance(items, list), f"expected items list in {resp}"
    assert resp.get("count") == len(items), f"count mismatch in {resp}"
    has_more = resp.get("has_more")
    assert isinstance(has_more, bool), f"expected bool has_more in {resp}"
    next_after = resp.get("next_after")
    if has_more:
        assert isinstance(next_after, str) and next_after, (
            f"expected non-empty next_after when has_more=True in {resp}"
        )
    else:
        assert next_after is None, f"expected next_after=None when has_more=False in {resp}"
    for item in items:
        assert isinstance(item, dict) and set(item.keys()) == WANTED_SEARCH_ITEM_KEYS, (
            f"unexpected item keys in {item}"
        )
        cid = item.get("catalog_item_id")
        nid = item.get("node_id")
        outcome = item.get("outcome")
        assert isinstance(cid, str) and cid, f"invalid catalog_item_id in {item}"
        assert nid is None or (isinstance(nid, str) and nid), f"invalid node_id in {item}"
        assert outcome in ("preview", "grabbed", "no_match", "held"), (
            f"unexpected outcome in {item}"
        )
        if expected_preview:
            assert outcome == "preview", f"expected preview outcome in {item}"


def collect_wanted_search_pages(
    port,
    path,
    kind,
    cutoff,
    auth_token,
    strict_secrets,
    limit=1,
    max_pages=10,
):
    pages = []
    seen_targets = []
    seen_set = set()
    after = None

    for _ in range(max_pages):
        payload = {"kind": kind, "limit": limit, "preview_only": True}
        if after is not None:
            payload["after"] = after
        page, _ = bearer_json(
            port,
            "POST",
            path,
            auth_token,
            strict_secrets,
            payload=payload,
            expected=(200,),
        )
        assert_wanted_search_response_shape(page, kind, cutoff, expected_preview=True)
        page_repeat, _ = bearer_json(
            port,
            "POST",
            path,
            auth_token,
            strict_secrets,
            payload=payload,
            expected=(200,),
        )
        assert_wanted_search_response_shape(page_repeat, kind, cutoff, expected_preview=True)
        assert page_repeat["selection_revision"] == page["selection_revision"], (
            f"selection_revision not stable for same page on {path}: {page} vs {page_repeat}"
        )
        assert page["count"] <= limit, f"page exceeded limit={limit}: {page}"
        for item in page["items"]:
            key = (item["catalog_item_id"], item["node_id"])
            assert key not in seen_set, f"duplicate target {key} across pages on {path}"
            seen_set.add(key)
            seen_targets.append(key)
        pages.append(page)
        if not page["has_more"]:
            return pages, seen_targets
        after = page["next_after"]

    raise AssertionError(f"paging exceeded max_pages={max_pages} on {path} for kind={kind}")


def verify_wanted_backlog_search(
    port,
    auth_token,
    strict_secrets,
    media_response_secrets,
    tv_target_id,
    tv_sibling_id,
    mv_target_id,
    mv_sibling_id,
    mv_released_missing_id,
):
    queue_before, _ = bearer_json(
        port, "GET", "/api/v1/activity/queue", auth_token, media_response_secrets
    )
    history_before, _ = bearer_json(
        port, "GET", "/api/v1/activity/history", auth_token, media_response_secrets
    )
    tv_prov_before, _ = bearer_json(
        port, "GET", f"/api/v1/library/{tv_target_id}/provenance", auth_token, media_response_secrets
    )
    mv_prov_before, _ = bearer_json(
        port, "GET", f"/api/v1/library/{mv_target_id}/provenance", auth_token, media_response_secrets
    )
    mv_released_prov_before, _ = bearer_json(
        port,
        "GET",
        f"/api/v1/library/{mv_released_missing_id}/provenance",
        auth_token,
        media_response_secrets,
    )
    missing_tv_before, _ = bearer_json(
        port, "GET", "/api/v1/wanted/missing?kind=tv", auth_token, media_response_secrets
    )
    missing_mv_before, _ = bearer_json(
        port, "GET", "/api/v1/wanted/missing?kind=movie", auth_token, media_response_secrets
    )
    cutoff_tv_before, _ = bearer_json(
        port, "GET", "/api/v1/wanted/cutoff?kind=tv", auth_token, media_response_secrets
    )
    cutoff_mv_before, _ = bearer_json(
        port, "GET", "/api/v1/wanted/cutoff?kind=movie", auth_token, media_response_secrets
    )

    assert_wanted_search_negatives(port, auth_token, strict_secrets)

    expected_missing_tv = {
        (tv_target_id, "nf-s01e03"),
        (tv_sibling_id, "hl-s01e01"),
    }
    missing_tv_before_targets = {
        (i["catalog_item_id"], i.get("node_id"))
        for i in missing_tv_before.get("items", [])
    }
    assert missing_tv_before_targets == expected_missing_tv, (
        f"unexpected GET wanted/missing tv targets before search: {missing_tv_before}"
    )

    missing_tv_default, _ = bearer_json(
        port,
        "POST",
        "/api/v1/wanted/missing/search",
        auth_token,
        strict_secrets,
        payload={"kind": "tv", "limit": 5, "preview_only": True},
        expected=(200,),
    )
    assert_wanted_search_response_shape(missing_tv_default, "tv", False, expected_preview=True)
    missing_tv_repeat, _ = bearer_json(
        port,
        "POST",
        "/api/v1/wanted/missing/search",
        auth_token,
        strict_secrets,
        payload={"kind": "tv", "limit": 5, "preview_only": True},
        expected=(200,),
    )
    assert_wanted_search_response_shape(missing_tv_repeat, "tv", False, expected_preview=True)
    assert missing_tv_repeat["selection_revision"] == missing_tv_default["selection_revision"], (
        "selection_revision must be stable for identical missing TV preview page"
    )
    assert missing_tv_default["count"] == len(expected_missing_tv)
    assert missing_tv_default["has_more"] is False
    missing_tv_preview_targets = {
        (i["catalog_item_id"], i["node_id"]) for i in missing_tv_default["items"]
    }
    assert missing_tv_preview_targets == expected_missing_tv
    assert missing_tv_preview_targets == missing_tv_before_targets

    tv_pages, tv_paged_targets = collect_wanted_search_pages(
        port,
        "/api/v1/wanted/missing/search",
        "tv",
        False,
        auth_token,
        strict_secrets,
        limit=1,
    )
    assert len(tv_pages) == len(expected_missing_tv)
    assert tv_pages[0]["has_more"] is True
    assert tv_pages[-1]["has_more"] is False
    assert tv_pages[0]["selection_revision"] != tv_pages[1]["selection_revision"], (
        "distinct pages must produce distinct selection_revision values"
    )
    assert set(tv_paged_targets) == expected_missing_tv

    expected_missing_mv = {(mv_released_missing_id, None)}
    missing_mv_before_targets = {
        (i["catalog_item_id"], i.get("node_id"))
        for i in missing_mv_before.get("items", [])
    }
    assert missing_mv_before_targets == expected_missing_mv, (
        f"unexpected GET wanted/missing movie targets before search: {missing_mv_before}"
    )
    assert mv_sibling_id not in {
        i["catalog_item_id"] for i in missing_mv_before.get("items", [])
    }, "unknown-date sibling movie must not be listed in wanted/missing"
    assert mv_target_id not in {
        i["catalog_item_id"] for i in missing_mv_before.get("items", [])
    }, "available target movie must not be listed in wanted/missing"

    missing_mv_default, _ = bearer_json(
        port,
        "POST",
        "/api/v1/wanted/missing/search",
        auth_token,
        strict_secrets,
        payload={"kind": "movie", "limit": 5, "preview_only": True},
        expected=(200,),
    )
    assert_wanted_search_response_shape(missing_mv_default, "movie", False, expected_preview=True)
    missing_mv_repeat, _ = bearer_json(
        port,
        "POST",
        "/api/v1/wanted/missing/search",
        auth_token,
        strict_secrets,
        payload={"kind": "movie", "limit": 5, "preview_only": True},
        expected=(200,),
    )
    assert_wanted_search_response_shape(missing_mv_repeat, "movie", False, expected_preview=True)
    assert missing_mv_repeat["selection_revision"] == missing_mv_default["selection_revision"], (
        "selection_revision must be stable for identical missing movie preview page"
    )
    assert missing_mv_default["selection_revision"] != missing_tv_default["selection_revision"], (
        "TV and movie preview pages must produce distinct selection_revision values"
    )
    assert missing_mv_default["count"] == len(expected_missing_mv)
    assert missing_mv_default["has_more"] is False
    missing_mv_preview_targets = {
        (i["catalog_item_id"], i["node_id"]) for i in missing_mv_default["items"]
    }
    assert missing_mv_preview_targets == expected_missing_mv
    assert missing_mv_preview_targets == missing_mv_before_targets
    assert mv_sibling_id not in {
        i["catalog_item_id"] for i in missing_mv_default["items"]
    }, "unknown-date sibling movie must not be returned by wanted/missing/search"

    for kind, cutoff_before in (("tv", cutoff_tv_before), ("movie", cutoff_mv_before)):
        cutoff_resp, _ = bearer_json(
            port,
            "POST",
            "/api/v1/wanted/cutoff/search",
            auth_token,
            strict_secrets,
            payload={"kind": kind, "limit": 5, "preview_only": True},
            expected=(200,),
        )
        assert_wanted_search_response_shape(cutoff_resp, kind, True, expected_preview=True)
        cutoff_repeat, _ = bearer_json(
            port,
            "POST",
            "/api/v1/wanted/cutoff/search",
            auth_token,
            strict_secrets,
            payload={"kind": kind, "limit": 5, "preview_only": True},
            expected=(200,),
        )
        assert_wanted_search_response_shape(cutoff_repeat, kind, True, expected_preview=True)
        assert cutoff_repeat["selection_revision"] == cutoff_resp["selection_revision"], (
            f"selection_revision must be stable for identical cutoff {kind} preview page"
        )
        expected_cutoff_total = len(cutoff_before.get("items", []))
        assert cutoff_resp["count"] == min(expected_cutoff_total, 5)
        assert cutoff_resp["has_more"] is (expected_cutoff_total > 5)
        if expected_cutoff_total >= 2:
            cutoff_pages, cutoff_paged_targets = collect_wanted_search_pages(
                port,
                "/api/v1/wanted/cutoff/search",
                kind,
                True,
                auth_token,
                strict_secrets,
                limit=1,
                max_pages=expected_cutoff_total + 1,
            )
            assert len(cutoff_pages) == expected_cutoff_total
            assert len(cutoff_paged_targets) == expected_cutoff_total

    # Disabled automation no-overreach: live submit with valid revision must not grab or mutate.
    for live_kind, live_rev in (
        ("tv", missing_tv_default["selection_revision"]),
        ("movie", missing_mv_default["selection_revision"]),
    ):
        live_status, live_raw, _ = vb.raw_http(
            port,
            "POST",
            "/api/v1/wanted/missing/search",
            body=json.dumps(
                {
                    "kind": live_kind,
                    "limit": 5,
                    "preview_only": False,
                    "expected_selection_revision": live_rev,
                }
            ).encode("utf-8"),
            headers={
                "Authorization": f"Bearer {auth_token}",
                "Content-Type": "application/json",
            },
        )
        vb.assert_no_leaks(live_raw, strict_secrets)
        assert live_status in (200, 403), (
            f"unexpected status {live_status} on disabled-automation live {live_kind} search"
        )
        if live_status == 200:
            live_obj = json.loads(live_raw.decode("utf-8"))
            assert_wanted_search_response_shape(live_obj, live_kind, False, expected_preview=False)
            assert all(it["outcome"] != "grabbed" for it in live_obj["items"]), (
                f"disabled automation must not grab items: {live_obj}"
            )

    # Target-set mutation changes selection_revision and triggers 409 on stale revision.
    bearer_json(
        port,
        "PATCH",
        f"/api/v1/library/{tv_sibling_id}/nodes/hl-s01e01",
        auth_token,
        media_response_secrets,
        payload={"monitored": False},
        expected=(200,),
    )
    missing_tv_changed, _ = bearer_json(
        port,
        "POST",
        "/api/v1/wanted/missing/search",
        auth_token,
        strict_secrets,
        payload={"kind": "tv", "limit": 5, "preview_only": True},
        expected=(200,),
    )
    assert_wanted_search_response_shape(missing_tv_changed, "tv", False, expected_preview=True)
    assert missing_tv_changed["selection_revision"] != missing_tv_default["selection_revision"], (
        "selection_revision must change when wanted target set changes"
    )
    stale_status, stale_raw, _ = vb.raw_http(
        port,
        "POST",
        "/api/v1/wanted/missing/search",
        body=json.dumps(
            {
                "kind": "tv",
                "limit": 5,
                "preview_only": False,
                "expected_selection_revision": missing_tv_default["selection_revision"],
            }
        ).encode("utf-8"),
        headers={
            "Authorization": f"Bearer {auth_token}",
            "Content-Type": "application/json",
        },
    )
    vb.assert_no_leaks(stale_raw, strict_secrets)
    assert stale_status in (403, 409), (
        f"expected 409 (or 403 when automation disabled) on stale revision, got {stale_status}"
    )
    bearer_json(
        port,
        "PATCH",
        f"/api/v1/library/{tv_sibling_id}/nodes/hl-s01e01",
        auth_token,
        media_response_secrets,
        payload={"monitored": True},
        expected=(200,),
    )
    missing_tv_restored, _ = bearer_json(
        port,
        "POST",
        "/api/v1/wanted/missing/search",
        auth_token,
        strict_secrets,
        payload={"kind": "tv", "limit": 5, "preview_only": True},
        expected=(200,),
    )
    assert_wanted_search_response_shape(missing_tv_restored, "tv", False, expected_preview=True)
    assert missing_tv_restored["selection_revision"] == missing_tv_default["selection_revision"], (
        "selection_revision must match original after restoring target set"
    )

    queue_after, _ = bearer_json(
        port, "GET", "/api/v1/activity/queue", auth_token, media_response_secrets
    )
    history_after, _ = bearer_json(
        port, "GET", "/api/v1/activity/history", auth_token, media_response_secrets
    )
    tv_prov_after, _ = bearer_json(
        port, "GET", f"/api/v1/library/{tv_target_id}/provenance", auth_token, media_response_secrets
    )
    mv_prov_after, _ = bearer_json(
        port, "GET", f"/api/v1/library/{mv_target_id}/provenance", auth_token, media_response_secrets
    )
    mv_released_prov_after, _ = bearer_json(
        port,
        "GET",
        f"/api/v1/library/{mv_released_missing_id}/provenance",
        auth_token,
        media_response_secrets,
    )
    missing_tv_after, _ = bearer_json(
        port, "GET", "/api/v1/wanted/missing?kind=tv", auth_token, media_response_secrets
    )
    missing_mv_after, _ = bearer_json(
        port, "GET", "/api/v1/wanted/missing?kind=movie", auth_token, media_response_secrets
    )
    cutoff_tv_after, _ = bearer_json(
        port, "GET", "/api/v1/wanted/cutoff?kind=tv", auth_token, media_response_secrets
    )
    cutoff_mv_after, _ = bearer_json(
        port, "GET", "/api/v1/wanted/cutoff?kind=movie", auth_token, media_response_secrets
    )

    assert queue_after == queue_before, f"queue changed on preview: {queue_after}"
    assert history_after == history_before, f"history changed on preview: {history_after}"
    assert tv_prov_after == tv_prov_before, f"TV provenance changed on preview: {tv_prov_after}"
    assert mv_prov_after == mv_prov_before, f"movie provenance changed on preview: {mv_prov_after}"
    assert mv_released_prov_after == mv_released_prov_before, (
        f"released missing movie provenance changed on preview: {mv_released_prov_after}"
    )
    assert missing_tv_after == missing_tv_before
    assert missing_mv_after == missing_mv_before
    assert {
        (i["catalog_item_id"], i.get("node_id"))
        for i in missing_mv_after.get("items", [])
    } == expected_missing_mv
    assert cutoff_tv_after == cutoff_tv_before
    assert cutoff_mv_after == cutoff_mv_before
    print("PASS wanted_backlog_search_preview_and_paging", flush=True)


def extract_safe_browser_phase(stderr_text):
    if not isinstance(stderr_text, str):
        return "unknown"
    match = re.search(
        r"\bFAIL\s+verify_backlog_ui\b[^\r\n]*?\bphase=([a-z0-9_]{1,64})\b",
        stderr_text,
    )
    if not match:
        return "unknown"
    phase = match.group(1)
    return phase if phase in ALLOWED_BROWSER_PHASES else "unknown"


def redacted_excepthook(kind, value, tb):
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        vb.redacted_excepthook(kind, value, tb)
    line = buf.getvalue().rstrip("\r\n")
    msg = str(value) if value is not None else ""
    match = re.search(r"\bphase=([a-z0-9_]{1,64})\b", msg)
    phase = (
        extract_safe_browser_phase(f"FAIL verify_backlog_ui phase={match.group(1)}")
        if match
        else "unknown"
    )
    if phase != "unknown":
        print(f"{line} phase={phase}", flush=True)
    else:
        print(line, flush=True)


def build_backlog_node_env(base_env, assets_dir=None, source_env=None):
    src = os.environ if source_env is None else source_env
    node_env = dict(base_env)
    for key in ("NODE_PATH", "CHROME_BIN", "PLAYWRIGHT_BROWSERS_PATH"):
        if key in src:
            node_env[key] = src[key]
    for key in ("MONARR_TEST_URL", "MONARR_TEST_TOKEN"):
        node_env.pop(key, None)
    if assets_dir is not None:
        node_env["MONARR_TEST_ASSETS"] = assets_dir
    else:
        node_env.pop("MONARR_TEST_ASSETS", None)
    return node_env


def run_backlog_browser_verification(
    node_bin,
    helper,
    port,
    auth_token,
    env,
    cwd,
    leaks,
    *,
    assets_dir=None,
):
    base_url = f"http://{vb.HOST}:{port}"
    stdin_payload = json.dumps({"base": base_url, "token": auth_token})
    node_env = build_backlog_node_env(env, assets_dir=assets_dir)
    res = sp.run(
        [node_bin, str(helper)],
        input=stdin_payload,
        text=True,
        capture_output=True,
        cwd=str(cwd),
        env=node_env,
        timeout=120,
    )
    vb.assert_no_leaks(res.stdout.encode("utf-8"), leaks)
    vb.assert_no_leaks(res.stderr.encode("utf-8"), leaks)
    if res.returncode != 0:
        phase = extract_safe_browser_phase(res.stderr)
        raise RuntimeError(
            f"verify_backlog_ui.cjs exited with status {res.returncode} (phase={phase})"
        )
    if "PASS verify_backlog_ui" not in res.stdout:
        raise RuntimeError("verify_backlog_ui.cjs did not report PASS verify_backlog_ui")
    for line in res.stdout.splitlines():
        stripped = line.strip()
        if stripped.startswith("PASS verify_backlog_ui"):
            print(stripped, flush=True)


def verify_video_rescan(binary, *, browser=False, assets_dir=None):
    helper = None
    node_bin = None
    if browser:
        helper = Path(__file__).resolve().with_name("verify_backlog_ui.cjs")
        if not helper.is_file():
            raise RuntimeError("missing verify_backlog_ui.cjs helper")
        node_bin = shutil.which("node")
        if not node_bin:
            raise RuntimeError("node executable is required on PATH for --browser")

    active_children = []
    root = None

    try:
        root = Path(tempfile.mkdtemp(prefix="monarr-video-rescan-")).resolve()
        os.chmod(root, 0o700)

        home_dir = root / "home"
        tmp_dir = root / "tmp"
        cwd = root / "cwd"
        outside_dir = root / "outside"
        for d in (home_dir, tmp_dir, cwd, outside_dir):
            d.mkdir(mode=0o700)
        env = vb.private_env(tmp_dir, home_dir)

        db_path = root / "data" / "monarr.db"
        log_path = tmp_dir / "monarr.log"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        sonarr_key = secrets.token_hex(24)
        radarr_key = secrets.token_hex(24)
        bad_key = secrets.token_hex(24)

        strict_secrets = [
            auth_token,
            sonarr_key,
            radarr_key,
            bad_key,
            str(root),
            str(db_path),
            str(home_dir),
        ]
        media_response_secrets = [
            auth_token,
            sonarr_key,
            radarr_key,
            bad_key,
            str(db_path),
            str(home_dir),
        ]

        cfg_path, tv_root, movie_root = write_rescan_config(
            root, port, auth_token, sonarr_key, radarr_key, db_path, enable_ui=browser
        )

        # Ordered controlled paths under shared tv_root and movie_root.
        tv_show_dir = tv_root / "Night Ferry"
        tv_season_dir = tv_show_dir / "Season 01"
        tv_sibling_dir = tv_root / "Harbor Lights"
        tv_sibling_season_dir = tv_sibling_dir / "Season 01"
        mv_target_dir = movie_root / "Glass Harbor (2022)"
        mv_sibling_dir = movie_root / "Salt Meadow (2021)"
        for d in (tv_season_dir, tv_sibling_season_dir, mv_target_dir, mv_sibling_dir):
            d.mkdir(parents=True, mode=0o700, exist_ok=True)

        ep_multi_path = tv_season_dir / "Night.Ferry.S01E01E02.1080p.WEB-DL.mkv"
        ep_multi_path.write_bytes(b"SYNTHETIC-TV-MULTI-EPISODE-V1")
        ep_symlink_target = outside_dir / "Outside.Night.Ferry.S01E03.mkv"
        ep_symlink_target.write_bytes(b"SYNTHETIC-OUTSIDE-TV-TARGET")
        ep_symlink_path = tv_season_dir / "Night.Ferry.S01E03.1080p.WEB-DL.mkv"
        os.symlink(ep_symlink_target, ep_symlink_path)

        tv_sibling_file = tv_sibling_season_dir / "Harbor.Lights.S01E01.1080p.WEB-DL.mkv"
        tv_sibling_file.write_bytes(b"SYNTHETIC-TV-SIBLING-UNTOUCHED")

        mv_file_path = mv_target_dir / "Glass.Harbor.2022.1080p.BluRay.mkv"
        mv_file_path.write_bytes(b"SYNTHETIC-MOVIE-TARGET-V1")
        mv_symlink_target = outside_dir / "Outside.Glass.Harbor.mkv"
        mv_symlink_target.write_bytes(b"SYNTHETIC-OUTSIDE-MOVIE-TARGET")
        mv_symlink_path = mv_target_dir / "Glass.Harbor.2022.2160p.WEB-DL.mkv"
        os.symlink(mv_symlink_target, mv_symlink_path)

        mv_sibling_file = mv_sibling_dir / "Salt.Meadow.2021.1080p.BluRay.mkv"
        mv_sibling_file.write_bytes(b"SYNTHETIC-MOVIE-SIBLING-UNTOUCHED")

        proc = boot_monarr_logged(
            binary, cfg_path, port, env, cwd, log_path, active_children
        )

        # 1. Auth 401 negatives (resetting before AuthRateLimiter ban threshold)
        assert_auth_negatives(port, bad_key, auth_token, strict_secrets, media_response_secrets)

        # 2. Seed catalog items and episodes via native offline HTTP API
        tv_target, _ = bearer_json(
            port,
            "POST",
            "/api/v1/library",
            auth_token,
            media_response_secrets,
            payload={
                "kind": "tv",
                "title": "Night Ferry",
                "year": 2024,
                "monitored": True,
                "root_path": str(tv_show_dir),
                "quality_profile": "default",
            },
            expected=(201,),
        )
        tv_target_id = tv_target["id"]

        for ep_num, ep_title in (
            (1, "First Crossing"),
            (2, "Second Watch"),
            (3, "Third Signal"),
        ):
            bearer_json(
                port,
                "POST",
                f"/api/v1/library/{tv_target_id}/nodes",
                auth_token,
                media_response_secrets,
                payload={
                    "id": f"nf-s01e{ep_num:02d}",
                    "title": ep_title,
                    "node_kind": "episode",
                    "index_number": 1,
                    "secondary_index": ep_num,
                    "monitored": True,
                    "air_or_release_at": f"2024-01-0{ep_num}T00:00:00Z",
                },
                expected=(200, 201),
            )

        tv_sibling, _ = bearer_json(
            port,
            "POST",
            "/api/v1/library",
            auth_token,
            media_response_secrets,
            payload={
                "kind": "tv",
                "title": "Harbor Lights",
                "year": 2025,
                "monitored": True,
                "root_path": str(tv_sibling_dir),
                "quality_profile": "default",
            },
            expected=(201,),
        )
        bearer_json(
            port,
            "POST",
            f"/api/v1/library/{tv_sibling['id']}/nodes",
            auth_token,
            media_response_secrets,
            payload={
                "id": "hl-s01e01",
                "title": "Beacon",
                "node_kind": "episode",
                "index_number": 1,
                "secondary_index": 1,
                "monitored": True,
                "air_or_release_at": "2025-01-01T00:00:00Z",
            },
            expected=(200, 201),
        )

        # Target movie uses shared movie_root directly to verify derive_sole_owned_dir.
        mv_target, _ = bearer_json(
            port,
            "POST",
            "/api/v1/library",
            auth_token,
            media_response_secrets,
            payload={
                "kind": "movie",
                "title": "Glass Harbor",
                "year": 2022,
                "monitored": True,
                "root_path": str(movie_root),
                "quality_profile": "default",
            },
            expected=(201,),
        )
        mv_target_id = mv_target["id"]

        mv_sibling, _ = bearer_json(
            port,
            "POST",
            "/api/v1/library",
            auth_token,
            media_response_secrets,
            payload={
                "kind": "movie",
                "title": "Salt Meadow",
                "year": 2021,
                "monitored": True,
                "root_path": str(mv_sibling_dir),
                "quality_profile": "default",
            },
            expected=(201,),
        )

        series_list, _ = api_json(
            port, "GET", "/sonarr/api/v3/series", sonarr_key, media_response_secrets
        )
        series_by_title = {s["title"]: s["id"] for s in series_list}
        sid1 = series_by_title["Night Ferry"]
        sid2 = series_by_title["Harbor Lights"]

        movie_list, _ = api_json(
            port, "GET", "/radarr/api/v3/movie", radarr_key, media_response_secrets
        )
        movies_by_title = {m["title"]: m["id"] for m in movie_list}
        mid1 = movies_by_title["Glass Harbor"]
        mid2 = movies_by_title["Salt Meadow"]
        print("PASS seed_catalog_via_api", flush=True)

        # 3. Missing ID, multiple IDs, and path supplied cannot broaden
        for payload in (
            {"name": "RescanSeries"},
            {"name": "RescanSeries", "seriesIds": [sid1, sid2]},
            {"name": "RescanSeries", "seriesId": sid1, "path": str(tv_root)},
            {"name": "RescanSeries", "seriesId": sid1, "seriesIds": [sid2]},
        ):
            run_command(
                port,
                "/sonarr/api/v3",
                sonarr_key,
                strict_secrets,
                payload,
                expected_status=400,
            )

        for payload in (
            {"name": "RescanMovie"},
            {"name": "RescanMovie", "movieIds": [mid1, mid2]},
            {"name": "RescanMovie", "movieId": mid1, "path": str(movie_root)},
            {"name": "RescanMovie", "movieId": mid1, "movieIds": [mid2]},
        ):
            run_command(
                port,
                "/radarr/api/v3",
                radarr_key,
                strict_secrets,
                payload,
                expected_status=400,
            )

        for sid in (sid1, sid2):
            ef_list, _ = api_json(
                port, "GET", f"/sonarr/api/v3/episodefile?seriesId={sid}", sonarr_key, media_response_secrets
            )
            assert ef_list == [], f"expected no episodefiles after rejected RescanSeries, got {ef_list}"
        for mid in (mid1, mid2):
            mf_list, _ = api_json(
                port, "GET", f"/radarr/api/v3/moviefile?movieId={mid}", radarr_key, media_response_secrets
            )
            assert mf_list == [], f"expected no moviefiles after rejected RescanMovie, got {mf_list}"
        print("PASS negative_target_and_path_guards", flush=True)

        # 4. dryRun preview without registering
        tv_preview = run_command(
            port,
            "/sonarr/api/v3",
            sonarr_key,
            strict_secrets,
            {"name": "RescanSeries", "seriesId": sid1, "dryRun": True},
            expected_status=201,
        )
        assert tv_preview["status"] == "preview"
        assert tv_preview["result"] == "preview"
        assert tv_preview["monarrResult"]["outcome"] == "preview"
        assert tv_preview["monarrResult"]["scan"] == {
            "preview": True,
            "scanned": 2,
            "added": 1,
            "unchanged": 0,
            "held": 1,
        }

        mv_preview = run_command(
            port,
            "/radarr/api/v3",
            radarr_key,
            strict_secrets,
            {"name": "RescanMovie", "movieId": mid1, "dryRun": True},
            expected_status=201,
        )
        assert mv_preview["status"] == "preview"
        assert mv_preview["result"] == "preview"
        assert mv_preview["monarrResult"]["outcome"] == "preview"
        assert mv_preview["monarrResult"]["scan"] == {
            "preview": True,
            "scanned": 2,
            "added": 1,
            "unchanged": 0,
            "held": 1,
        }

        ef_after_preview, _ = api_json(
            port, "GET", f"/sonarr/api/v3/episodefile?seriesId={sid1}", sonarr_key, media_response_secrets
        )
        mf_after_preview, _ = api_json(
            port, "GET", f"/radarr/api/v3/moviefile?movieId={mid1}", radarr_key, media_response_secrets
        )
        assert ef_after_preview == [] and mf_after_preview == []
        print("PASS dry_run_preview_without_registering", flush=True)

        # 5. Targeted apply and idempotent replay (multi-episode TV + Movie)
        tv_apply = run_command(
            port,
            "/sonarr/api/v3",
            sonarr_key,
            strict_secrets,
            {"name": "RescanSeries", "seriesId": sid1, "dryRun": False},
            expected_status=201,
        )
        assert tv_apply["status"] == "completed"
        assert tv_apply["result"] == "successful"
        assert tv_apply["monarrResult"]["outcome"] == "executed"
        assert tv_apply["monarrResult"]["scan"] == {
            "preview": False,
            "scanned": 2,
            "added": 1,
            "unchanged": 0,
            "held": 1,
        }

        tv_replay = run_command(
            port,
            "/sonarr/api/v3",
            sonarr_key,
            strict_secrets,
            {"name": "RescanSeries", "seriesId": sid1, "dryRun": False},
            expected_status=201,
        )
        assert tv_replay["status"] == "completed"
        assert tv_replay["result"] == "successful"
        assert tv_replay["monarrResult"]["scan"] == {
            "preview": False,
            "scanned": 2,
            "added": 0,
            "unchanged": 1,
            "held": 1,
        }

        ef_target, _ = api_json(
            port, "GET", f"/sonarr/api/v3/episodefile?seriesId={sid1}", sonarr_key, media_response_secrets
        )
        assert len(ef_target) == 1, f"expected 1 episodefile, got {ef_target}"
        assert ef_target[0]["path"] == str(ep_multi_path)
        ef_id = ef_target[0]["id"]

        eps_target, _ = api_json(
            port, "GET", f"/sonarr/api/v3/episode?seriesId={sid1}", sonarr_key, media_response_secrets
        )
        ep_by_num = {e["episodeNumber"]: e for e in eps_target}
        assert ep_by_num[1]["hasFile"] is True and ep_by_num[1]["episodeFileId"] == ef_id
        assert ep_by_num[2]["hasFile"] is True and ep_by_num[2]["episodeFileId"] == ef_id
        assert ep_by_num[3]["hasFile"] is False

        ef_sibling, _ = api_json(
            port, "GET", f"/sonarr/api/v3/episodefile?seriesId={sid2}", sonarr_key, media_response_secrets
        )
        assert ef_sibling == [], f"sibling series must remain untouched: {ef_sibling}"

        mv_apply = run_command(
            port,
            "/radarr/api/v3",
            radarr_key,
            strict_secrets,
            {"name": "RescanMovie", "movieId": mid1, "dryRun": False},
            expected_status=201,
        )
        assert mv_apply["status"] == "completed"
        assert mv_apply["result"] == "successful"
        assert mv_apply["monarrResult"]["outcome"] == "executed"
        assert mv_apply["monarrResult"]["scan"] == {
            "preview": False,
            "scanned": 2,
            "added": 1,
            "unchanged": 0,
            "held": 1,
        }

        mv_replay = run_command(
            port,
            "/radarr/api/v3",
            radarr_key,
            strict_secrets,
            {"name": "RescanMovie", "movieId": mid1, "dryRun": False},
            expected_status=201,
        )
        assert mv_replay["status"] == "completed"
        assert mv_replay["result"] == "successful"
        assert mv_replay["monarrResult"]["scan"] == {
            "preview": False,
            "scanned": 2,
            "added": 0,
            "unchanged": 1,
            "held": 1,
        }

        mf_target, _ = api_json(
            port, "GET", f"/radarr/api/v3/moviefile?movieId={mid1}", radarr_key, media_response_secrets
        )
        assert len(mf_target) == 1, f"expected 1 moviefile, got {mf_target}"
        assert mf_target[0]["path"] == str(mv_file_path)
        mf_id = mf_target[0]["id"]

        mf_sibling, _ = api_json(
            port, "GET", f"/radarr/api/v3/moviefile?movieId={mid2}", radarr_key, media_response_secrets
        )
        assert mf_sibling == [], f"sibling movie must remain untouched: {mf_sibling}"

        # Symlinks and sibling files on disk remain intact.
        assert ep_symlink_path.is_symlink() and mv_symlink_path.is_symlink()
        assert tv_sibling_file.read_bytes() == b"SYNTHETIC-TV-SIBLING-UNTOUCHED"
        assert mv_sibling_file.read_bytes() == b"SYNTHETIC-MOVIE-SIBLING-UNTOUCHED"
        print("PASS targeted_apply_and_idempotent_replay", flush=True)

        # 6. Restart on the same DB and confirm command receipts, files, and associations
        vb.stop_monarr(proc, active_children)
        proc = None
        vb.assert_no_sqlite_sidecars(db_path, context="after first stop")

        proc = boot_monarr_logged(
            binary, cfg_path, port, env, cwd, log_path, active_children
        )

        sonarr_cmds, _ = api_json(
            port, "GET", "/sonarr/api/v3/command", sonarr_key, strict_secrets
        )
        sonarr_cmds_by_id = {c["id"]: c for c in sonarr_cmds}
        for cid, exp_status in (
            (tv_preview["id"], "preview"),
            (tv_apply["id"], "completed"),
            (tv_replay["id"], "completed"),
        ):
            assert cid in sonarr_cmds_by_id, f"missing persisted Sonarr command {cid}"
            assert sonarr_cmds_by_id[cid]["status"] == exp_status
            got_one, _ = api_json(
                port, "GET", f"/sonarr/api/v3/command/{cid}", sonarr_key, strict_secrets
            )
            assert got_one["status"] == exp_status

        radarr_cmds, _ = api_json(
            port, "GET", "/radarr/api/v3/command", radarr_key, strict_secrets
        )
        radarr_cmds_by_id = {c["id"]: c for c in radarr_cmds}
        for cid, exp_status in (
            (mv_preview["id"], "preview"),
            (mv_apply["id"], "completed"),
            (mv_replay["id"], "completed"),
        ):
            assert cid in radarr_cmds_by_id, f"missing persisted Radarr command {cid}"
            assert radarr_cmds_by_id[cid]["status"] == exp_status
            got_one, _ = api_json(
                port, "GET", f"/radarr/api/v3/command/{cid}", radarr_key, strict_secrets
            )
            assert got_one["status"] == exp_status

        ef_restarted, _ = api_json(
            port, "GET", f"/sonarr/api/v3/episodefile?seriesId={sid1}", sonarr_key, media_response_secrets
        )
        assert len(ef_restarted) == 1 and ef_restarted[0]["id"] == ef_id
        assert ef_restarted[0]["path"] == str(ep_multi_path)
        eps_restarted, _ = api_json(
            port, "GET", f"/sonarr/api/v3/episode?seriesId={sid1}", sonarr_key, media_response_secrets
        )
        ep_r_by_num = {e["episodeNumber"]: e for e in eps_restarted}
        assert ep_r_by_num[1]["hasFile"] is True and ep_r_by_num[1]["episodeFileId"] == ef_id
        assert ep_r_by_num[2]["hasFile"] is True and ep_r_by_num[2]["episodeFileId"] == ef_id
        assert ep_r_by_num[3]["hasFile"] is False

        mf_restarted, _ = api_json(
            port, "GET", f"/radarr/api/v3/moviefile?movieId={mid1}", radarr_key, media_response_secrets
        )
        assert len(mf_restarted) == 1 and mf_restarted[0]["id"] == mf_id
        assert mf_restarted[0]["path"] == str(mv_file_path)

        tv_prov, _ = bearer_json(
            port, "GET", f"/api/v1/library/{tv_target_id}/provenance", auth_token, media_response_secrets
        )
        assert len(tv_prov.get("files", [])) == 1
        assert tv_prov["files"][0]["path"] == str(ep_multi_path)
        mv_prov, _ = bearer_json(
            port, "GET", f"/api/v1/library/{mv_target_id}/provenance", auth_token, media_response_secrets
        )
        assert len(mv_prov.get("files", [])) == 1
        assert mv_prov["files"][0]["path"] == str(mv_file_path)

        # Idempotent replay after restart
        tv_post_restart = run_command(
            port,
            "/sonarr/api/v3",
            sonarr_key,
            strict_secrets,
            {"name": "RescanSeries", "seriesId": sid1, "dryRun": False},
            expected_status=201,
        )
        assert tv_post_restart["monarrResult"]["scan"] == {
            "preview": False,
            "scanned": 2,
            "added": 0,
            "unchanged": 1,
            "held": 1,
        }
        mv_post_restart = run_command(
            port,
            "/radarr/api/v3",
            radarr_key,
            strict_secrets,
            {"name": "RescanMovie", "movieId": mid1, "dryRun": False},
            expected_status=201,
        )
        assert mv_post_restart["monarrResult"]["scan"] == {
            "preview": False,
            "scanned": 2,
            "added": 0,
            "unchanged": 1,
            "held": 1,
        }
        print("PASS restart_same_db_persistence", flush=True)

        # 6b. P07 native bounded wanted missing/cutoff search preview, validation, and paging.
        # Seed a deterministic released, absent movie target so movie wanted/missing
        # has an explicit positive target while Salt Meadow (unknown release date) stays excluded.
        mv_released_missing_dir = movie_root / "Cedar Cove (2020)"
        mv_released_missing_dir.mkdir(parents=True, mode=0o700, exist_ok=True)
        mv_released_missing, _ = bearer_json(
            port,
            "POST",
            "/api/v1/library",
            auth_token,
            media_response_secrets,
            payload={
                "kind": "movie",
                "title": "Cedar Cove",
                "year": 2020,
                "monitored": True,
                "root_path": str(mv_released_missing_dir),
                "quality_profile": "default",
            },
            expected=(201,),
        )
        mv_released_missing_id = mv_released_missing["id"]
        bearer_json(
            port,
            "PATCH",
            f"/api/v1/movies/{mv_released_missing_id}",
            auth_token,
            media_response_secrets,
            payload={
                "minimum_availability": "released",
                "digital_release": "2020-06-01T00:00:00Z",
            },
            expected=(200,),
        )

        verify_wanted_backlog_search(
            port,
            auth_token,
            strict_secrets,
            media_response_secrets,
            tv_target_id,
            tv_sibling["id"],
            mv_target_id,
            mv_sibling["id"],
            mv_released_missing_id,
        )

        if browser:
            run_backlog_browser_verification(
                node_bin,
                helper,
                port,
                auth_token,
                env,
                cwd,
                strict_secrets,
                assets_dir=assets_dir,
            )

        # 7. Changed inode must be held (preview) and rejected/not re-registered (apply)
        atomic_replace_file(ep_multi_path, b"SYNTHETIC-TV-MULTI-EPISODE-V2-CHANGED-INODE")
        atomic_replace_file(mv_file_path, b"SYNTHETIC-MOVIE-TARGET-V2-CHANGED-INODE")

        tv_chg_preview = run_command(
            port,
            "/sonarr/api/v3",
            sonarr_key,
            strict_secrets,
            {"name": "RescanSeries", "seriesId": sid1, "dryRun": True},
            expected_status=201,
        )
        assert tv_chg_preview["monarrResult"]["scan"] == {
            "preview": True,
            "scanned": 2,
            "added": 0,
            "unchanged": 0,
            "held": 2,
        }
        mv_chg_preview = run_command(
            port,
            "/radarr/api/v3",
            radarr_key,
            strict_secrets,
            {"name": "RescanMovie", "movieId": mid1, "dryRun": True},
            expected_status=201,
        )
        assert mv_chg_preview["monarrResult"]["scan"] == {
            "preview": True,
            "scanned": 2,
            "added": 0,
            "unchanged": 0,
            "held": 2,
        }

        tv_chg_apply = run_command(
            port,
            "/sonarr/api/v3",
            sonarr_key,
            strict_secrets,
            {"name": "RescanSeries", "seriesId": sid1, "dryRun": False},
            expected_status=201,
        )
        assert tv_chg_apply["monarrResult"]["scan"] == {
            "preview": False,
            "scanned": 2,
            "added": 0,
            "unchanged": 0,
            "held": 2,
        }
        mv_chg_apply = run_command(
            port,
            "/radarr/api/v3",
            radarr_key,
            strict_secrets,
            {"name": "RescanMovie", "movieId": mid1, "dryRun": False},
            expected_status=201,
        )
        assert mv_chg_apply["monarrResult"]["scan"] == {
            "preview": False,
            "scanned": 2,
            "added": 0,
            "unchanged": 0,
            "held": 2,
        }

        ef_after_chg, _ = api_json(
            port, "GET", f"/sonarr/api/v3/episodefile?seriesId={sid1}", sonarr_key, media_response_secrets
        )
        mf_after_chg, _ = api_json(
            port, "GET", f"/radarr/api/v3/moviefile?movieId={mid1}", radarr_key, media_response_secrets
        )
        assert ef_after_chg == [] and mf_after_chg == []
        print("PASS changed_inode_held_and_rejected", flush=True)

        # 8. Stop cleanly, verify SQLite state read-only, and check daemon logs for secret leaks
        vb.stop_monarr(proc, active_children)
        proc = None
        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]

        active_mf = vb.query_sqlite_ro(
            db_path, "SELECT COUNT(*) FROM media_files WHERE superseded = 0"
        )
        assert active_mf == [(0,)], f"expected 0 active media_files after changed-inode hold, got {active_mf}"

        cmd_rows = vb.query_sqlite_ro(
            db_path,
            "SELECT domain, id, status, result FROM arr_commands ORDER BY domain, id",
        )
        radarr_rows = [r for r in cmd_rows if r[0] == "radarr"]
        sonarr_rows = [r for r in cmd_rows if r[0] == "sonarr"]
        assert len(radarr_rows) >= 5 and len(sonarr_rows) >= 5, (
            f"expected persisted radarr and sonarr command receipts, got {cmd_rows}"
        )

        log_bytes = log_path.read_bytes()
        vb.assert_no_leaks(log_bytes, [auth_token, sonarr_key, radarr_key, bad_key])
        print("PASS offline_sqlite_and_log_leak_guard", flush=True)
    finally:
        for child in list(active_children):
            try:
                vb.stop_monarr(child, active_children)
            except Exception:
                try:
                    child.kill()
                except OSError:
                    pass
        vb.cleanup_tempdir(root)


def run_self_tests():
    with tempfile.TemporaryDirectory(prefix="monarr-video-rescan-selftest-") as tmp:
        root = Path(tmp)
        port = 18080
        token = "ephemeral-test-token"
        sonarr_key = "ephemeral-sonarr-key"
        radarr_key = "ephemeral-radarr-key"
        db_path = root / "data" / "monarr.db"

        default_cfg, _, _ = write_rescan_config(
            root, port, token, sonarr_key, radarr_key, db_path
        )
        default_text = default_cfg.read_text(encoding="utf-8")
        assert "enable_ui=false" in default_text
        assert "tv_automation_enabled=false" in default_text
        assert "movie_automation_enabled=false" in default_text

        browser_cfg, _, _ = write_rescan_config(
            root, port, token, sonarr_key, radarr_key, db_path, enable_ui=True
        )
        assert "enable_ui=true" in browser_cfg.read_text(encoding="utf-8")

        node_env = build_backlog_node_env(
            {
                "PATH": "/usr/bin:/bin",
                "MONARR_TEST_URL": "http://stale",
                "MONARR_TEST_TOKEN": "stale",
            },
            assets_dir=str(root),
            source_env={"NODE_PATH": "/opt/pw", "PLAYWRIGHT_BROWSERS_PATH": "/opt/browsers"},
        )
        assert "MONARR_TEST_URL" not in node_env and "MONARR_TEST_TOKEN" not in node_env
        assert node_env["MONARR_TEST_ASSETS"] == str(root)
        assert node_env["NODE_PATH"] == "/opt/pw"
        assert node_env["PLAYWRIGHT_BROWSERS_PATH"] == "/opt/browsers"

        assert extract_safe_browser_phase("FAIL verify_backlog_ui phase=verify_tv_preview err=Error") == "verify_tv_preview"
        assert extract_safe_browser_phase("FAIL verify_backlog_ui phase=bogus_phase") == "unknown"
        assert extract_safe_browser_phase("raw stderr /tmp/secret") == "unknown"

        sample_rev = "0123456789abcdef" * 4
        sample_reply = {
            "kind": "tv",
            "cutoff": False,
            "preview_only": True,
            "count": 1,
            "has_more": False,
            "next_after": None,
            "items": [{"catalog_item_id": "cat-1", "node_id": "ep-1", "outcome": "preview"}],
            "selection_revision": sample_rev,
        }
        assert_wanted_search_response_shape(sample_reply, "tv", False, expected_preview=True)

        bad_rev_reply = dict(sample_reply, selection_revision="A" * 64)
        try:
            assert_wanted_search_response_shape(bad_rev_reply, "tv", False, expected_preview=True)
        except AssertionError:
            pass
        else:
            raise AssertionError("expected AssertionError for uppercase selection_revision")

        extra_key_reply = dict(sample_reply, extra=1)
        try:
            assert_wanted_search_response_shape(extra_key_reply, "tv", False, expected_preview=True)
        except AssertionError:
            pass
        else:
            raise AssertionError("expected AssertionError for unexpected response key")

    print("PASS video_rescan_self_test", flush=True)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    os.umask(0o077)
    if args.self_test:
        run_self_tests()
        return 0
    binary = vb.validate_environment(args.binary)
    assets_dir = validate_assets_dir(args.assets)
    verify_video_rescan(binary, browser=args.browser, assets_dir=assets_dir)
    print("ALL VIDEO RESCAN VERIFICATION CHECKS PASSED", flush=True)
    return 0


if __name__ == "__main__":
    if "--browser" in sys.argv[1:] or "--self-test" in sys.argv[1:]:
        sys.excepthook = redacted_excepthook
    raise SystemExit(main())
