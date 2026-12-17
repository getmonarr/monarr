#!/usr/bin/env python3
"""Offline P16-C real-daemon smoke for GET /api/v1/plex/history/combined and /export.

Stdlib-only loopback verification reusing Monarr verification script helpers.
Exercises authenticated filtering, strict scope/link/section denials, no
cross-viewer or cross-server disclosure, reopen completeness semantics, CSV
export parity, and sync replay idempotency against a disposable SQLite database.

Usage:
    python3 scripts/verify_combined_history.py --binary /absolute/path/to/monarr
"""

import csv
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import sqlite3
import sys
import threading

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_music_catalog as vmc
import verify_opml_transfer as vot

COMBINED_PATH = "/api/v1/plex/history/combined"
COMBINED_EXPORT_PATH = "/api/v1/plex/history/combined/export"
LEGACY_EXPORT_PATH = "/api/v1/plex/history/export"
LEGACY_EXPORT_FILENAME = "plex-history-aggregate.csv"
MACHINE_ID = "plex-m1-smoke"
OTHER_MACHINE_ID = "plex-m2-other"
SEC_UUID_1 = "sec-uuid-smoke-1"
SEC_UUID_3 = "sec-uuid-smoke-3"
ACCT_ALLOWED = "acct-allowed"
ACCT_OTHER = "acct-other"
ACCT_UNKNOWN = "acct-unknown"
PROFILE_ALLOWED = "alice-local"
PROFILE_OTHER = "bob-local"
OTHER_PRINCIPAL = "other-admin"
OTHER_SECTION_UUID = "sec-uuid-other-srv-1"
OTHER_SERVER_ORIGIN = f"http://{vb.HOST}:32499"
RATING_KEY_SHARED = "rk-shared-1"
CATALOG_ITEM_ID = "cat-shared-1"
MEDIA_FILE_ID = "mf-shared-1"
MOVIE_TITLE = "Shared Remote Film"
VIEWED_AT_ALLOWED = 1734000010
VIEWED_AT_OTHER = 1734000020
VIEWED_AT_OTHER_SERVER = 1734000099
EXPECTED_KEYS = {
    "plex_observed",
    "local_stops",
    "observed_count",
    "completeness",
    "total_count",
    "watermark_epoch",
}
COMBINED_EXPORT_HEADER = [
    "plex_observed",
    "local_stops",
    "observed_count",
    "completeness",
    "total_count",
    "watermark_epoch",
]
LEGACY_EXPORT_HEADER = [
    "observed_count",
    "completeness",
    "total_count",
    "watermark_epoch",
]


class LoopbackPlexFixture:
    """Minimal loopback Plex Media Server HTTP fixture."""

    def __init__(self, machine_id, section_uuid, movies_root, movie_file_path):
        self.machine_id = machine_id
        self.section_uuid = section_uuid
        self.movies_root = movies_root
        self.movie_file_path = movie_file_path
        self.lock = threading.Lock()
        self.history_hits = 0
        self.history_mode = "default"
        self.history_calls = []
        self.server = None
        self.thread = None
        self.port = 0

    def set_history_mode(self, mode):
        with self.lock:
            self.history_mode = mode

    def take_history_calls(self):
        with self.lock:
            calls = list(self.history_calls)
            self.history_calls.clear()
            return calls

    def _multipage_history_items(self):
        items = [
            {
                "ratingKey": RATING_KEY_SHARED,
                "title": MOVIE_TITLE,
                "type": "movie",
                "accountID": ACCT_ALLOWED,
                "account": "Allowed Viewer",
                "viewedAt": VIEWED_AT_ALLOWED,
            }
        ]
        for i in range(200):
            items.append(
                {
                    "ratingKey": RATING_KEY_SHARED,
                    "title": MOVIE_TITLE,
                    "type": "movie",
                    "accountID": ACCT_OTHER,
                    "account": "Other Viewer",
                    "viewedAt": VIEWED_AT_OTHER + i,
                }
            )
        return items

    def start(self):
        fixture = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def _send_json(self, status, payload):
                body = json.dumps(payload).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                path = self.path.split("?", 1)[0]
                if path == "/identity":
                    self._send_json(
                        200,
                        {
                            "MediaContainer": {
                                "machineIdentifier": fixture.machine_id,
                                "version": "1.40.0",
                                "friendlyName": "Loopback Plex",
                            }
                        },
                    )
                    return

                if path == "/status/sessions":
                    self._send_json(200, {"MediaContainer": {"size": 0, "Metadata": []}})
                    return

                if path == "/:/eventsource/notifications":
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Connection", "close")
                    self.end_headers()
                    self.wfile.write(b": ping\n\n")
                    self.wfile.flush()
                    return

                if path == "/library/sections":
                    self._send_json(
                        200,
                        {
                            "MediaContainer": {
                                "Directory": [
                                    {
                                        "key": "1",
                                        "title": "Movies",
                                        "type": "movie",
                                        "uuid": fixture.section_uuid,
                                        "Location": [{"path": str(fixture.movies_root)}],
                                    }
                                ]
                            }
                        },
                    )
                    return

                if path == "/library/sections/1/all":
                    self._send_json(
                        200,
                        {
                            "MediaContainer": {
                                "totalSize": 1,
                                "size": 1,
                                "Metadata": [
                                    {
                                        "ratingKey": RATING_KEY_SHARED,
                                        "title": MOVIE_TITLE,
                                        "type": "movie",
                                        "year": 2024,
                                        "guid": "tmdb://99001",
                                        "Guid": [{"id": "tmdb://99001"}],
                                        "Media": [{"Part": [{"file": str(fixture.movie_file_path)}]}],
                                        "viewCount": 1,
                                        "lastViewedAt": VIEWED_AT_ALLOWED,
                                        "addedAt": 1733000000,
                                    }
                                ],
                            }
                        },
                    )
                    return

                if path == "/status/sessions/history/all":
                    raw_start = self.headers.get("X-Plex-Container-Start")
                    raw_size = self.headers.get("X-Plex-Container-Size")
                    start = int(raw_start) if raw_start is not None and raw_start.isdigit() else 0
                    size = int(raw_size) if raw_size is not None and raw_size.isdigit() else 200
                    with fixture.lock:
                        fixture.history_hits += 1
                        mode = fixture.history_mode
                        fixture.history_calls.append((start, size))

                    if mode in ("multipage_fail_followup", "multipage_recover"):
                        all_items = fixture._multipage_history_items()
                        total_size = len(all_items)
                        if start > 0 and mode == "multipage_fail_followup":
                            self._send_json(503, {"error": "simulated followup page failure"})
                            return
                        page = all_items[start : start + size]
                        self._send_json(
                            200,
                            {
                                "MediaContainer": {
                                    "totalSize": total_size,
                                    "size": len(page),
                                    "Metadata": page,
                                }
                            },
                        )
                        return

                    self._send_json(
                        200,
                        {
                            "MediaContainer": {
                                "Metadata": [
                                    {
                                        "ratingKey": RATING_KEY_SHARED,
                                        "title": MOVIE_TITLE,
                                        "type": "movie",
                                        "accountID": ACCT_ALLOWED,
                                        "account": "Allowed Viewer",
                                        "viewedAt": VIEWED_AT_ALLOWED,
                                    },
                                    {
                                        "ratingKey": RATING_KEY_SHARED,
                                        "title": MOVIE_TITLE,
                                        "type": "movie",
                                        "accountID": ACCT_OTHER,
                                        "account": "Other Viewer",
                                        "viewedAt": VIEWED_AT_OTHER,
                                    },
                                ]
                            }
                        },
                    )
                    return

                self._send_json(404, {"error": "not found"})

        self.server = ThreadingHTTPServer((vb.HOST, 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        return self.port

    def stop(self):
        if self.server is not None:
            self.server.shutdown()
            self.server.server_close()
            self.server = None


def write_combined_history_config(
    profile_root,
    port,
    auth_token,
    db_path,
    plex_port,
    plex_token,
    record_playback_history=False,
):
    data_dir, movies_root, dl_root, staging_dir = (
        profile_root / n for n in ("data", "movies", "downloads", "staging")
    )
    for folder in (data_dir, movies_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    mediaserver_section = (
        "[mediaserver]\nrecord_playback_history=true\n"
        if record_playback_history
        else ""
    )

    cfg = profile_root / "monarr.toml"
    cfg.write_text(
        f'[general]\ndata_dir="{data_dir}"\ndb_path="{db_path}"\nshutdown_timeout_secs=5\n'
        f'log_level="warn"\nlock_runtime_mutations=false\n'
        f'[modules]\nplex=true\nweb=true\n'
        f'[globe]\nauto_detect_wan_home=false\n'
        f'[web]\nbind_addr="{vb.HOST}:{port}"\nauth_token="{auth_token}"\n'
        f'auth_bypass_local_lan=false\nenable_mcp_http=false\n'
        f'enable_sonarr_compat=false\nenable_radarr_compat=false\n'
        f'enable_requests_portal=false\nenable_seerr_compat=false\n'
        f'assistant_auto_triage=false\nassistant_native_incidents=false\n'
        f'[storage]\ndownload_roots=["{dl_root}"]\nmedia_roots=["{movies_root}"]\nstaging_dir="{staging_dir}"\n'
        f'[media]\nmovie_root="{movies_root}"\nauto_import_on_complete=false\n'
        f'tv_automation_enabled=false\nmovie_automation_enabled=false\n'
        f'{mediaserver_section}'
        f'[plex]\nenabled=true\nurl="http://{vb.HOST}:{plex_port}"\n'
        f'token="{plex_token}"\nmachine_id="{MACHINE_ID}"\nsections=[1, 3]\n'
        f'[[plex.history_links]]\nmachine_id="{MACHINE_ID}"\nsection_key="1"\n'
        f'section_uuid="{SEC_UUID_1}"\naccount_id="{ACCT_ALLOWED}"\n'
        f'local_profile="{PROFILE_ALLOWED}"\nprincipal_id="api-token"\n'
        f'[[plex.history_links]]\nmachine_id="{MACHINE_ID}"\nsection_key="1"\n'
        f'section_uuid="{SEC_UUID_1}"\naccount_id="{ACCT_OTHER}"\n'
        f'local_profile="{PROFILE_OTHER}"\nprincipal_id="{OTHER_PRINCIPAL}"\n'
        f'[[plex.history_links]]\nmachine_id="{MACHINE_ID}"\nsection_key="3"\n'
        f'section_uuid="{SEC_UUID_3}"\naccount_id="{ACCT_ALLOWED}"\n'
        f'local_profile="{PROFILE_ALLOWED}"\nprincipal_id="api-token"\n',
        encoding="utf-8",
    )
    os.chmod(cfg, 0o600)
    return cfg, movies_root


def wait_for_plex_connected(proc, port, auth_token, admin_leaks, timeout=20.0, diag=None):
    last_state = {"http": None, "health_state": None}

    def ready():
        if proc.poll() is not None:
            if diag is not None:
                diag["detail"] = f"exit_code={proc.returncode}"
            raise RuntimeError(f"monarr exited prematurely with status {proc.returncode}")
        status, data, _ = vb.raw_http(
            port, "GET", "/api/v1/plex/status", headers={"Authorization": f"Bearer {auth_token}"}
        )
        last_state["http"] = status
        if status != 200:
            if diag is not None:
                diag["detail"] = f"http={status}"
            return None
        if diag is not None:
            diag["detail"] = "http=200 leak_check=admin_status"
        vb.assert_no_leaks(data, admin_leaks)
        parsed = json.loads(data.decode("utf-8"))
        health = parsed.get("health") or {}
        hstate = health.get("state")
        if isinstance(hstate, str) and hstate in ("unconfigured", "connected", "degraded", "auth_failed"):
            last_state["health_state"] = hstate
        else:
            last_state["health_state"] = "unknown"
        if diag is not None:
            diag["detail"] = f"http=200 health_state={last_state['health_state']}"
        if hstate == "connected" and health.get("machine_id") == MACHINE_ID:
            return parsed
        return None

    try:
        return vb.wait_for(ready, timeout=timeout)
    except TimeoutError:
        if diag is not None:
            diag["detail"] = (
                f"timeout_s={timeout} last_http={last_state['http']} "
                f"last_health_state={last_state['health_state']}"
            )
        raise


def assert_admin_plex_status(
    port,
    auth_token,
    admin_leaks,
    combined_leaks,
    expect_synced_section=False,
    diag=None,
):
    for label, tok in (("missing_token", None), ("invalid_token", "invalid-plex-status-tok")):
        headers = {"Authorization": f"Bearer {tok}"} if tok is not None else {}
        status, data, _ = vb.raw_http(port, "GET", "/api/v1/plex/status", headers=headers)
        if diag is not None:
            diag["detail"] = f"unauth={label} http={status}"
        assert status == 401, f"GET /api/v1/plex/status ({label}) returned HTTP {status}, expected 401"
        if diag is not None:
            diag["detail"] = f"unauth={label} http=401 leak_check=strict"
        vb.assert_no_leaks(data, combined_leaks)

    status, data, _ = vb.raw_http(
        port, "GET", "/api/v1/plex/status", headers={"Authorization": f"Bearer {auth_token}"}
    )
    if diag is not None:
        diag["detail"] = f"http={status}"
    assert status == 200, f"GET /api/v1/plex/status returned HTTP {status}, expected 200"
    if diag is not None:
        diag["detail"] = "http=200 leak_check=admin_status"
    vb.assert_no_leaks(data, admin_leaks)
    parsed = json.loads(data.decode("utf-8"))
    health = parsed.get("health") or {}
    assert health.get("state") == "connected", f"expected connected health, got {health.get('state')}"
    assert health.get("machine_id") == MACHINE_ID, "expected configured machine_id in admin plex status"
    if expect_synced_section:
        sections = parsed.get("sections") or []
        matching = [s for s in sections if s.get("section_key") == "1"]
        assert len(matching) == 1, f"expected 1 synced section '1', got {len(matching)}"
        assert matching[0].get("uuid") == SEC_UUID_1, "expected synced section uuid in admin plex status"
    return parsed


def post_plex_sync(port, auth_token, admin_leaks, diag=None):
    if diag is not None:
        diag["detail"] = "leak_check=admin_sync"
    body = vot.bearer_json(port, "POST", "/api/v1/plex/sync", auth_token, admin_leaks)
    if diag is not None:
        diag["detail"] = f"http=200 complete={body.get('complete')} sections={body.get('sections_synced')}"
    assert body.get("complete") is True, f"expected complete=True from plex sync, got {body.get('complete')}"
    assert (body.get("sections_synced") or 0) >= 1, "expected at least 1 synced section"
    return body


def _sha256_canonical(obj):
    raw = json.dumps(obj, separators=(",", ":")).encode("utf-8")
    return hashlib.sha256(raw).hexdigest()


def seed_synthetic_history_and_stops(db_path, movies_root, movie_file):
    vb.assert_no_sqlite_sidecars(db_path, context="before combined history seed")
    now = "2026-01-01T00:00:00Z"
    movie_dir = movies_root / MOVIE_TITLE
    movie_dir.mkdir(mode=0o700, exist_ok=True)
    movie_file.write_bytes(b"\x00\x00\x00\x18ftypmp42")
    os.chmod(movie_file, 0o600)

    other_scope = f"machine:{OTHER_MACHINE_ID}"
    other_server_fp = hashlib.sha256(other_scope.encode("utf-8")).hexdigest()
    other_acct_fp = _sha256_canonical({"account": ACCT_ALLOWED})
    other_proj_key = "plex.history_projection.v1." + _sha256_canonical(
        {"server": other_scope, "account": ACCT_ALLOWED}
    )
    other_proj_val = json.dumps(
        {
            "server_scope_fp": other_server_fp,
            "account_scope_fp": other_acct_fp,
            "completeness": "complete",
            "watermark_epoch": VIEWED_AT_OTHER_SERVER,
            "per_library_watermarks": {"1": VIEWED_AT_OTHER_SERVER},
            "events": {
                "other-srv-d1": {
                    "rating_key": RATING_KEY_SHARED,
                    "section_key": "1",
                    "catalog_item_id": CATALOG_ITEM_ID,
                    "title": MOVIE_TITLE,
                    "account_id": ACCT_ALLOWED,
                    "viewed_at_epoch": VIEWED_AT_OTHER_SERVER,
                }
            },
        }
    )
    other_snap_key = f"plex.sync_snapshot.v1.{other_server_fp}"
    other_snap_val = json.dumps(
        {
            "server_scope": other_scope,
            "origin": OTHER_SERVER_ORIGIN,
            "updated_at": now,
            "sections": {
                "1": {
                    "section_key": "1",
                    "uuid": OTHER_SECTION_UUID,
                    "item_count": 1,
                    "rating_keys": [RATING_KEY_SHARED],
                    "last_complete_sync_at": now,
                }
            },
        }
    )

    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute(
            "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, "
            "quality_profile, root_path, status, metadata_json, created_at, updated_at) "
            "VALUES (?, 'movie', ?, 2024, 'tmdb://99001', 1, 'default', ?, 'available', '{}', ?, ?)",
            (CATALOG_ITEM_ID, MOVIE_TITLE, str(movie_dir), now, now),
        )
        conn.execute(
            "INSERT INTO media_files (id, catalog_item_id, path, size_bytes, dev, ino, "
            "quality_label, score, source_info_hash, imported_at, superseded) "
            "VALUES (?, ?, ?, ?, 1, 1, '1080p', 100, NULL, ?, 0)",
            (MEDIA_FILE_ID, CATALOG_ITEM_ID, str(movie_file), movie_file.stat().st_size, now),
        )
        for ev_id, profile, pos, completed in (
            ("stop-allowed-1", PROFILE_ALLOWED, 1800.0, 1),
            ("legacy-allowed-1", PROFILE_ALLOWED, 120.0, 0),
            ("stop-other-1", PROFILE_OTHER, 1900.0, 1),
        ):
            conn.execute(
                "INSERT INTO watch_events (id, catalog_item_id, media_file_id, profile_name, "
                "position_secs, duration_secs, completed, watched_at) "
                "VALUES (?, ?, ?, ?, ?, 3600.0, ?, ?)",
                (ev_id, CATALOG_ITEM_ID, MEDIA_FILE_ID, profile, pos, completed, now),
            )
        for stop_id in ("stop-allowed-1", "stop-other-1"):
            conn.execute(
                "INSERT INTO local_playback_stops (event_id) VALUES (?)",
                (stop_id,),
            )
        for kv_key, kv_val in ((other_proj_key, other_proj_val), (other_snap_key, other_snap_val)):
            conn.execute(
                "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?, ?, ?)",
                (kv_key, kv_val, now),
            )
        conn.commit()
    finally:
        conn.close()
    vb.assert_no_sqlite_sidecars(db_path, context="after combined history seed")


def assert_no_header_leaks(resp_headers, leaks):
    serialized = "\n".join(f"{k}: {v}" for k, v in resp_headers.items()).encode("utf-8")
    vb.assert_no_leaks(serialized, leaks)


def get_combined(port, query, auth_token, combined_leaks, expected=(200,), diag=None):
    headers = {"Authorization": f"Bearer {auth_token}"} if auth_token is not None else {}
    path = f"{COMBINED_PATH}?{query}" if query else COMBINED_PATH
    status, data, resp_headers = vb.raw_http(port, "GET", path, headers=headers)
    if diag is not None:
        diag["detail"] = f"http={status} expected={expected}"
    assert status in expected, f"GET {COMBINED_PATH} returned HTTP {status}, expected {expected}"
    assert resp_headers.get("cache-control") == "no-store", (
        f"expected Cache-Control: no-store, got {resp_headers.get('cache-control')}"
    )
    if diag is not None:
        diag["detail"] = f"http={status} leak_check=combined_strict"
    assert_no_header_leaks(resp_headers, combined_leaks)
    vb.assert_no_leaks(data, combined_leaks)
    return json.loads(data.decode("utf-8"))


def get_export(port, base_path, query, auth_token, leaks, expected=(200,), diag=None):
    headers = {"Authorization": f"Bearer {auth_token}"} if auth_token is not None else {}
    path = f"{base_path}?{query}" if query else base_path
    status, data, resp_headers = vb.raw_http(port, "GET", path, headers=headers)
    if diag is not None:
        diag["detail"] = f"http={status} expected={expected}"
    assert status in expected, f"GET {base_path} returned HTTP {status}, expected {expected}"
    assert resp_headers.get("cache-control") == "no-store", (
        f"expected Cache-Control: no-store, got {resp_headers.get('cache-control')}"
    )
    if diag is not None:
        diag["detail"] = f"http={status} leak_check=export_strict"
    assert_no_header_leaks(resp_headers, leaks)
    vb.assert_no_leaks(data, leaks)
    return status, data, resp_headers


def parse_single_row_csv(data, expected_header):
    text = data.decode("utf-8")
    assert text.endswith("\n"), "expected trailing newline in CSV export"
    lines = text.splitlines()
    assert len(lines) == 2, f"expected header + 1 data row in CSV, got {len(lines)} lines"
    rows = list(csv.reader(lines))
    assert len(rows) == 2, f"expected 2 parsed CSV rows, got {len(rows)}"
    header, row = rows[0], rows[1]
    assert header == expected_header, f"unexpected CSV header: {header!r}"
    assert len(row) == len(expected_header), (
        f"expected {len(expected_header)} CSV columns, got {len(row)}"
    )
    return row


def assert_combined_export_matches_json(port, query, auth_token, combined_leaks, json_body, diag=None):
    _, data, resp_headers = get_export(
        port, COMBINED_EXPORT_PATH, query, auth_token, combined_leaks, expected=(200,), diag=diag
    )
    content_type = resp_headers.get("content-type", "")
    assert content_type == "text/csv; charset=utf-8", (
        f"expected Content-Type text/csv; charset=utf-8, got {content_type!r}"
    )
    disposition = resp_headers.get("content-disposition", "")
    assert disposition.startswith('attachment; filename="') and disposition.endswith('.csv"'), (
        f"unexpected Content-Disposition: {disposition!r}"
    )
    filename = disposition[len('attachment; filename="'):-1]
    assert filename != LEGACY_EXPORT_FILENAME, (
        f"combined export filename must be distinct from legacy {LEGACY_EXPORT_FILENAME!r}"
    )
    row = parse_single_row_csv(data, COMBINED_EXPORT_HEADER)
    plex_obs_s, local_stops_s, obs_s, completeness_s, total_s, watermark_s = row
    assert plex_obs_s.isdigit(), f"plex_observed must be strictly numeric, got {plex_obs_s!r}"
    assert local_stops_s.isdigit(), f"local_stops must be strictly numeric, got {local_stops_s!r}"
    assert obs_s.isdigit(), f"observed_count must be strictly numeric, got {obs_s!r}"
    assert int(plex_obs_s) == json_body["plex_observed"], (
        f"CSV plex_observed={plex_obs_s} != JSON {json_body['plex_observed']}"
    )
    assert int(local_stops_s) == json_body["local_stops"], (
        f"CSV local_stops={local_stops_s} != JSON {json_body['local_stops']}"
    )
    assert int(obs_s) == json_body["observed_count"], (
        f"CSV observed_count={obs_s} != JSON {json_body['observed_count']}"
    )
    assert completeness_s in ("complete", "unknown"), (
        f"completeness must be known enum, got {completeness_s!r}"
    )
    assert completeness_s == json_body["completeness"], (
        f"CSV completeness={completeness_s!r} != JSON {json_body['completeness']!r}"
    )
    if json_body["total_count"] is None:
        assert total_s == "", f"expected empty total_count cell when null, got {total_s!r}"
    else:
        assert total_s.isdigit(), f"total_count must be strictly numeric, got {total_s!r}"
        assert int(total_s) == json_body["total_count"], (
            f"CSV total_count={total_s} != JSON {json_body['total_count']}"
        )
    if json_body["watermark_epoch"] is None:
        assert watermark_s == "", f"expected empty watermark_epoch cell when null, got {watermark_s!r}"
    else:
        assert watermark_s.lstrip("-").isdigit() and str(int(watermark_s)) == watermark_s, (
            f"watermark_epoch must be strictly numeric, got {watermark_s!r}"
        )
        assert int(watermark_s) == json_body["watermark_epoch"], (
            f"CSV watermark_epoch={watermark_s} != JSON {json_body['watermark_epoch']}"
        )


def assert_legacy_export(port, query, auth_token, combined_leaks, diag=None):
    _, data, resp_headers = get_export(
        port, LEGACY_EXPORT_PATH, query, auth_token, combined_leaks, expected=(200,), diag=diag
    )
    content_type = resp_headers.get("content-type", "")
    assert content_type == "text/csv; charset=utf-8", (
        f"expected legacy Content-Type text/csv; charset=utf-8, got {content_type!r}"
    )
    disposition = resp_headers.get("content-disposition", "")
    assert disposition == f'attachment; filename="{LEGACY_EXPORT_FILENAME}"', (
        f"unexpected legacy Content-Disposition: {disposition!r}"
    )
    row = parse_single_row_csv(data, LEGACY_EXPORT_HEADER)
    assert row == ["1", "complete", "1", str(VIEWED_AT_ALLOWED)], (
        f"unexpected legacy export row: {row!r}"
    )


def assert_combined_counts(body, expected_completeness, expected_total):
    assert set(body.keys()) == EXPECTED_KEYS, f"unexpected combined keys: {set(body.keys())}"
    assert body["plex_observed"] == 1, f"expected plex_observed=1, got {body['plex_observed']}"
    assert body["local_stops"] == 1, f"expected local_stops=1, got {body['local_stops']}"
    assert body["observed_count"] == 2, f"expected observed_count=2, got {body['observed_count']}"
    assert body["completeness"] == expected_completeness, (
        f"expected completeness={expected_completeness}, got {body['completeness']}"
    )
    assert body["total_count"] == expected_total, (
        f"expected total_count={expected_total}, got {body['total_count']}"
    )
    assert body["watermark_epoch"] == VIEWED_AT_ALLOWED, (
        f"expected watermark_epoch={VIEWED_AT_ALLOWED}, got {body['watermark_epoch']}"
    )


def verify_combined_history(binary):
    active_children, fixture, root = [], None, None
    diag = {"stage": "setup", "detail": ""}
    try:
        root, env, cwd = vmc.make_profile_env("monarr-combined-hist-")
        movies_root = root / "movies"
        movies_root.mkdir(mode=0o700, exist_ok=True)
        movie_file = movies_root / MOVIE_TITLE / "shared-remote-film.mkv"

        fixture = LoopbackPlexFixture(MACHINE_ID, SEC_UUID_1, movies_root, movie_file)
        plex_port = fixture.start()

        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        plex_token = secrets.token_hex(24)
        bad_token = secrets.token_hex(32)

        cfg, movies_root = write_combined_history_config(
            root, port, auth_token, db_path, plex_port, plex_token
        )

        # Admin status/sync may legitimately expose configured MACHINE_ID and synced SEC_UUID_1/movies_root,
        # but must never expose credentials, config/db/media paths, viewer/profile/principal, or other-server identity.
        admin_leaks = [
            auth_token,
            plex_token,
            bad_token,
            str(cfg),
            str(db_path),
            str(movie_file),
            OTHER_MACHINE_ID,
            OTHER_SECTION_UUID,
            OTHER_SERVER_ORIGIN,
            SEC_UUID_3,
            ACCT_ALLOWED,
            ACCT_OTHER,
            PROFILE_ALLOWED,
            PROFILE_OTHER,
            OTHER_PRINCIPAL,
            MOVIE_TITLE,
            "Allowed Viewer",
            "Other Viewer",
        ]
        # /combined responses must never expose any of the admin_leaks OR MACHINE_ID, SEC_UUID_1, or root path.
        combined_leaks = [*admin_leaks, ACCT_UNKNOWN, str(root), MACHINE_ID, SEC_UUID_1]

        # Boot 1: initialize fresh SQLite schema, then stop cleanly for offline seeding.
        diag = {"stage": "boot1_start", "detail": ""}
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        diag = {"stage": "boot1_plex_connected", "detail": ""}
        wait_for_plex_connected(proc, port, auth_token, admin_leaks, diag=diag)
        diag = {"stage": "boot1_admin_status", "detail": ""}
        assert_admin_plex_status(
            port, auth_token, admin_leaks, combined_leaks, expect_synced_section=False, diag=diag
        )
        diag = {"stage": "boot1_combined_403_opt_in_disabled", "detail": ""}
        get_combined(
            port,
            f"account_id={ACCT_ALLOWED}&section_key=1",
            auth_token,
            combined_leaks,
            expected=(403,),
            diag=diag,
        )
        diag = {"stage": "boot1_combined_export_403_opt_in_disabled", "detail": ""}
        get_export(
            port,
            COMBINED_EXPORT_PATH,
            f"account_id={ACCT_ALLOWED}&section_key=1",
            auth_token,
            combined_leaks,
            expected=(403,),
            diag=diag,
        )
        diag = {"stage": "boot1_stop", "detail": ""}
        vb.stop_monarr(proc, active_children)

        diag = {"stage": "seed_db", "detail": ""}
        seed_synthetic_history_and_stops(db_path, movies_root, movie_file)

        # Enable [mediaserver] record_playback_history=true opt-in for this explicit fixture before Boot 2.
        diag = {"stage": "enable_combined_history_opt_in", "detail": ""}
        write_combined_history_config(
            root, port, auth_token, db_path, plex_port, plex_token, record_playback_history=True
        )

        # Boot 2: sync Plex, verify denials, isolation, and replay idempotency.
        diag = {"stage": "boot2_start", "detail": ""}
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        diag = {"stage": "boot2_plex_connected", "detail": ""}
        wait_for_plex_connected(proc, port, auth_token, admin_leaks, diag=diag)
        diag = {"stage": "boot2_sync", "detail": ""}
        post_plex_sync(port, auth_token, admin_leaks, diag=diag)
        diag = {"stage": "boot2_admin_status_after_sync", "detail": ""}
        assert_admin_plex_status(
            port, auth_token, admin_leaks, combined_leaks, expect_synced_section=True, diag=diag
        )

        diag = {"stage": "boot2_combined_401_missing", "detail": ""}
        get_combined(
            port, f"account_id={ACCT_ALLOWED}&section_key=1", None, combined_leaks, expected=(401,), diag=diag
        )
        diag = {"stage": "boot2_combined_export_401_missing", "detail": ""}
        get_export(
            port,
            COMBINED_EXPORT_PATH,
            f"account_id={ACCT_ALLOWED}&section_key=1",
            None,
            combined_leaks,
            expected=(401,),
            diag=diag,
        )
        diag = {"stage": "boot2_combined_401_bad_token", "detail": ""}
        get_combined(
            port,
            f"account_id={ACCT_ALLOWED}&section_key=1",
            bad_token,
            combined_leaks,
            expected=(401,),
            diag=diag,
        )
        diag = {"stage": "boot2_combined_export_401_bad_token", "detail": ""}
        get_export(
            port,
            COMBINED_EXPORT_PATH,
            f"account_id={ACCT_ALLOWED}&section_key=1",
            bad_token,
            combined_leaks,
            expected=(401,),
            diag=diag,
        )
        diag = {"stage": "boot2_combined_400_empty_query", "detail": ""}
        get_combined(port, "", auth_token, combined_leaks, expected=(400,), diag=diag)
        diag = {"stage": "boot2_combined_export_400_empty_query", "detail": ""}
        get_export(port, COMBINED_EXPORT_PATH, "", auth_token, combined_leaks, expected=(400,), diag=diag)
        diag = {"stage": "boot2_combined_400_extra_param", "detail": ""}
        get_combined(
            port,
            f"account_id={ACCT_ALLOWED}&section_key=1&extra=1",
            auth_token,
            combined_leaks,
            expected=(400,),
            diag=diag,
        )
        diag = {"stage": "boot2_combined_export_400_extra_param", "detail": ""}
        get_export(
            port,
            COMBINED_EXPORT_PATH,
            f"account_id={ACCT_ALLOWED}&section_key=1&extra=1",
            auth_token,
            combined_leaks,
            expected=(400,),
            diag=diag,
        )

        diag = {"stage": "boot2_combined_allowed", "detail": ""}
        allowed_body = get_combined(
            port, f"account_id={ACCT_ALLOWED}&section_key=1", auth_token, combined_leaks, diag=diag
        )
        assert_combined_counts(allowed_body, "complete", 2)
        diag = {"stage": "boot2_combined_export_allowed", "detail": ""}
        assert_combined_export_matches_json(
            port, f"account_id={ACCT_ALLOWED}&section_key=1", auth_token, combined_leaks, allowed_body, diag=diag
        )
        diag = {"stage": "boot2_legacy_export_allowed", "detail": ""}
        assert_legacy_export(
            port, f"account_id={ACCT_ALLOWED}&section_key=1", auth_token, combined_leaks, diag=diag
        )

        # Cross-viewer, unknown viewer, unconfigured section, and incomplete/unsynced section denials.
        diag = {"stage": "boot2_combined_403_other_viewer", "detail": ""}
        get_combined(
            port, f"account_id={ACCT_OTHER}&section_key=1", auth_token, combined_leaks, expected=(403,), diag=diag
        )
        diag = {"stage": "boot2_combined_export_403_other_viewer", "detail": ""}
        get_export(
            port,
            COMBINED_EXPORT_PATH,
            f"account_id={ACCT_OTHER}&section_key=1",
            auth_token,
            combined_leaks,
            expected=(403,),
            diag=diag,
        )
        diag = {"stage": "boot2_combined_403_unknown_viewer", "detail": ""}
        get_combined(
            port, f"account_id={ACCT_UNKNOWN}&section_key=1", auth_token, combined_leaks, expected=(403,), diag=diag
        )
        diag = {"stage": "boot2_combined_export_403_unknown_viewer", "detail": ""}
        get_export(
            port,
            COMBINED_EXPORT_PATH,
            f"account_id={ACCT_UNKNOWN}&section_key=1",
            auth_token,
            combined_leaks,
            expected=(403,),
            diag=diag,
        )
        diag = {"stage": "boot2_combined_403_unconfigured_section", "detail": ""}
        get_combined(
            port, f"account_id={ACCT_ALLOWED}&section_key=2", auth_token, combined_leaks, expected=(403,), diag=diag
        )
        diag = {"stage": "boot2_combined_export_403_unconfigured_section", "detail": ""}
        get_export(
            port,
            COMBINED_EXPORT_PATH,
            f"account_id={ACCT_ALLOWED}&section_key=2",
            auth_token,
            combined_leaks,
            expected=(403,),
            diag=diag,
        )
        diag = {"stage": "boot2_combined_403_unsynced_section", "detail": ""}
        get_combined(
            port, f"account_id={ACCT_ALLOWED}&section_key=3", auth_token, combined_leaks, expected=(403,), diag=diag
        )
        diag = {"stage": "boot2_combined_export_403_unsynced_section", "detail": ""}
        get_export(
            port,
            COMBINED_EXPORT_PATH,
            f"account_id={ACCT_ALLOWED}&section_key=3",
            auth_token,
            combined_leaks,
            expected=(403,),
            diag=diag,
        )

        # Replay sync within same boot must be idempotent.
        diag = {"stage": "boot2_replay_sync", "detail": ""}
        post_plex_sync(port, auth_token, admin_leaks, diag=diag)
        diag = {"stage": "boot2_combined_replay", "detail": ""}
        replay_body = get_combined(
            port, f"account_id={ACCT_ALLOWED}&section_key=1", auth_token, combined_leaks, diag=diag
        )
        assert_combined_counts(replay_body, "complete", 2)
        diag = {"stage": "boot2_combined_export_replay", "detail": ""}
        assert_combined_export_matches_json(
            port, f"account_id={ACCT_ALLOWED}&section_key=1", auth_token, combined_leaks, replay_body, diag=diag
        )
        diag = {"stage": "boot2_stop", "detail": ""}
        vb.stop_monarr(proc, active_children)

        # Boot 3: reopen on persisted DB -> completeness is unknown until re-sync, then complete & idempotent.
        diag = {"stage": "boot3_start", "detail": ""}
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        diag = {"stage": "boot3_plex_connected", "detail": ""}
        wait_for_plex_connected(proc, port, auth_token, admin_leaks, diag=diag)
        diag = {"stage": "boot3_combined_before_sync", "detail": ""}
        reopen_before_sync = get_combined(
            port, f"account_id={ACCT_ALLOWED}&section_key=1", auth_token, combined_leaks, diag=diag
        )
        assert_combined_counts(reopen_before_sync, "unknown", None)
        diag = {"stage": "boot3_combined_export_before_sync", "detail": ""}
        assert_combined_export_matches_json(
            port,
            f"account_id={ACCT_ALLOWED}&section_key=1",
            auth_token,
            combined_leaks,
            reopen_before_sync,
            diag=diag,
        )

        diag = {"stage": "boot3_sync", "detail": ""}
        post_plex_sync(port, auth_token, admin_leaks, diag=diag)
        diag = {"stage": "boot3_combined_after_sync", "detail": ""}
        reopen_after_sync = get_combined(
            port, f"account_id={ACCT_ALLOWED}&section_key=1", auth_token, combined_leaks, diag=diag
        )
        assert_combined_counts(reopen_after_sync, "complete", 2)
        diag = {"stage": "boot3_combined_export_after_sync", "detail": ""}
        assert_combined_export_matches_json(
            port,
            f"account_id={ACCT_ALLOWED}&section_key=1",
            auth_token,
            combined_leaks,
            reopen_after_sync,
            diag=diag,
        )

        # Interrupted multi-page history sync: start page valid with larger totalSize,
        # followup page fails -> combined count must be unknown with null total and no cross-account attribution.
        diag = {"stage": "boot3_multipage_interrupted_sync", "detail": ""}
        fixture.take_history_calls()
        fixture.set_history_mode("multipage_fail_followup")
        post_plex_sync(port, auth_token, admin_leaks, diag=diag)
        interrupted_calls = fixture.take_history_calls()
        assert (0, 200) in interrupted_calls and (200, 200) in interrupted_calls, (
            f"expected start=0 and followup start=200 history calls, got {interrupted_calls}"
        )

        diag = {"stage": "boot3_multipage_interrupted_combined", "detail": ""}
        interrupted_body = get_combined(
            port, f"account_id={ACCT_ALLOWED}&section_key=1", auth_token, combined_leaks, diag=diag
        )
        assert_combined_counts(interrupted_body, "unknown", None)
        diag = {"stage": "boot3_multipage_interrupted_combined_export", "detail": ""}
        assert_combined_export_matches_json(
            port,
            f"account_id={ACCT_ALLOWED}&section_key=1",
            auth_token,
            combined_leaks,
            interrupted_body,
            diag=diag,
        )
        diag = {"stage": "boot3_multipage_interrupted_other_viewer_403", "detail": ""}
        get_combined(
            port, f"account_id={ACCT_OTHER}&section_key=1", auth_token, combined_leaks, expected=(403,), diag=diag
        )
        diag = {"stage": "boot3_multipage_interrupted_other_viewer_export_403", "detail": ""}
        get_export(
            port,
            COMBINED_EXPORT_PATH,
            f"account_id={ACCT_OTHER}&section_key=1",
            auth_token,
            combined_leaks,
            expected=(403,),
            diag=diag,
        )
        diag = {"stage": "boot3_multipage_interrupted_unknown_viewer_403", "detail": ""}
        get_combined(
            port, f"account_id={ACCT_UNKNOWN}&section_key=1", auth_token, combined_leaks, expected=(403,), diag=diag
        )
        diag = {"stage": "boot3_multipage_interrupted_unknown_viewer_export_403", "detail": ""}
        get_export(
            port,
            COMBINED_EXPORT_PATH,
            f"account_id={ACCT_UNKNOWN}&section_key=1",
            auth_token,
            combined_leaks,
            expected=(403,),
            diag=diag,
        )

        # Re-enable final page and verify recovered original complete count.
        diag = {"stage": "boot3_multipage_recover_sync", "detail": ""}
        fixture.set_history_mode("multipage_recover")
        post_plex_sync(port, auth_token, admin_leaks, diag=diag)
        recovered_calls = fixture.take_history_calls()
        assert (0, 200) in recovered_calls and (200, 200) in recovered_calls, (
            f"expected start=0 and final start=200 history calls, got {recovered_calls}"
        )

        diag = {"stage": "boot3_multipage_recovered_combined", "detail": ""}
        recovered_body = get_combined(
            port, f"account_id={ACCT_ALLOWED}&section_key=1", auth_token, combined_leaks, diag=diag
        )
        assert_combined_counts(recovered_body, "complete", 2)
        diag = {"stage": "boot3_multipage_recovered_combined_export", "detail": ""}
        assert_combined_export_matches_json(
            port,
            f"account_id={ACCT_ALLOWED}&section_key=1",
            auth_token,
            combined_leaks,
            recovered_body,
            diag=diag,
        )
        diag = {"stage": "boot3_multipage_recovered_other_viewer_403", "detail": ""}
        get_combined(
            port, f"account_id={ACCT_OTHER}&section_key=1", auth_token, combined_leaks, expected=(403,), diag=diag
        )
        diag = {"stage": "boot3_multipage_recovered_other_viewer_export_403", "detail": ""}
        get_export(
            port,
            COMBINED_EXPORT_PATH,
            f"account_id={ACCT_OTHER}&section_key=1",
            auth_token,
            combined_leaks,
            expected=(403,),
            diag=diag,
        )
        diag = {"stage": "boot3_multipage_recovered_unknown_viewer_403", "detail": ""}
        get_combined(
            port, f"account_id={ACCT_UNKNOWN}&section_key=1", auth_token, combined_leaks, expected=(403,), diag=diag
        )
        diag = {"stage": "boot3_multipage_recovered_unknown_viewer_export_403", "detail": ""}
        get_export(
            port,
            COMBINED_EXPORT_PATH,
            f"account_id={ACCT_UNKNOWN}&section_key=1",
            auth_token,
            combined_leaks,
            expected=(403,),
            diag=diag,
        )

        diag = {"stage": "boot3_stop", "detail": ""}
        vb.stop_monarr(proc, active_children)

        print("PASS combined_history_e2e", flush=True)
    except Exception as exc:
        detail = f" {diag['detail']}" if diag.get("detail") else ""
        print(f"FAIL_STAGE stage={diag.get('stage')} exc={type(exc).__name__}{detail}", flush=True)
        raise
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        if fixture is not None:
            try:
                fixture.stop()
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def main(argv=None):
    args = vb.parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    os.umask(0o077)
    verify_combined_history(binary)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
