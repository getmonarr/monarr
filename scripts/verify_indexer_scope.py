#!/usr/bin/env python3
"""Offline P03-A/B/C/D indexer scope, pagination, proxy isolation, and silent-predecessor verification.

Stdlib-only local black-box verification exercising a real Monarr daemon against:
  - Two synthetic Newznab loopback HTTP providers (recording observed direct requests)
  - A silent predecessor recorder fleet for retired Prowlarr / Jackett / NZBHydra2 / Sonarr / Radarr endpoints
  - An unavailable mandatory proxy (bound non-listening loopback socket)

Verifies:
  - Observed direct provider requests (caps, search, paged walk, attachment downloads)
  - Silent predecessor recorders receive 0 hits across boot, search, paged walk, download, app-sync, and restart
  - Retired [[arr_sync]] and retired external /prowlarr/api/v1/applications sync refuse writes with 0 outbound hits
  - Overlapping pages and per-consumer opaque IDs/links (Prowlarr v1 + Torznab)
  - Stale pinned Torznab download tokens and Prowlarr release refs after mutation and restart
  - Direct provider request counters remain 0 when protected by an unavailable mandatory proxy
  - Zero secret/path leaks across responses and error paths

Usage:
    python3 scripts/verify_indexer_scope.py --binary /absolute/path/to/monarr
    python3 scripts/verify_indexer_scope.py --self-test
"""

import argparse
import http.server
import inspect
import json
import os
import secrets
import socket
import sys
import tempfile
import threading
import urllib.parse
import xml.etree.ElementTree as ET
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb


class SyntheticNewznabServer:
    """Loopback HTTP server emulating a Newznab provider with direct hit counters."""

    def __init__(self, provider_id, api_key):
        self.provider_id = provider_id
        self.api_key = api_key
        self._lock = threading.Lock()
        self.caps_hits = 0
        self.api_hits = 0
        self.download_hits = 0
        self.last_apikey = None
        self.generation = 1
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format, *args):
                return

            def do_GET(self):
                parsed = urllib.parse.urlparse(self.path)
                params = urllib.parse.parse_qs(parsed.query)
                with outer._lock:
                    expected_key = outer.api_key
                if params.get("apikey", [""])[0] != expected_key:
                    self.send_response(401)
                    self.end_headers()
                    return

                if parsed.path == "/api":
                    t_param = params.get("t", ["search"])[0]
                    if t_param == "caps":
                        with outer._lock:
                            outer.caps_hits += 1
                            outer.last_apikey = expected_key
                        body = (
                            '<?xml version="1.0" encoding="UTF-8"?>'
                            "<caps>"
                            f'<server title="{outer.provider_id}"/>'
                            '<limits max="250" default="100"/>'
                            "<searching>"
                            '<search available="yes" supportedParams="q"/>'
                            '<tv-search available="yes" supportedParams="q,tvdbid,season,ep"/>'
                            '<movie-search available="yes" supportedParams="q,imdbid,tmdbid"/>'
                            "</searching>"
                            "<categories>"
                            '<category id="5000" name="TV">'
                            '<subcat id="5040" name="TV/HD"/>'
                            "</category>"
                            "</categories>"
                            "</caps>"
                        ).encode("utf-8")
                        self.send_response(200)
                        self.send_header("Content-Type", "application/xml; charset=utf-8")
                        self.send_header("Content-Length", str(len(body)))
                        self.end_headers()
                        self.wfile.write(body)
                        return

                    with outer._lock:
                        outer.api_hits += 1
                        outer.last_apikey = expected_key
                        gen = outer.generation
                    base = f"http://{vb.HOST}:{outer.port}"
                    items = []
                    for idx in (1, 2):
                        title = f"Example.Show.S01E0{idx}.{outer.provider_id}.1080p"
                        guid = f"{outer.provider_id}-guid-{gen}-{idx}"
                        dl = f"{base}/download/{outer.provider_id}/{idx}?apikey={outer.api_key}"
                        items.append(
                            "<item>"
                            f"<title>{title}</title>"
                            f"<guid>{guid}</guid>"
                            f"<pubDate>Mon, 01 Jan 2026 00:0{idx}:00 +0000</pubDate>"
                            f'<enclosure url="{dl}" length="1024" type="application/x-nzb"/>'
                            '<newznab:attr name="category" value="5040"/>'
                            "</item>"
                        )
                    rss = (
                        '<?xml version="1.0" encoding="UTF-8"?>'
                        '<rss version="2.0" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/">'
                        f"<channel><title>{outer.provider_id}</title>{''.join(items)}</channel>"
                        "</rss>"
                    ).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/rss+xml; charset=utf-8")
                    self.send_header("Content-Length", str(len(rss)))
                    self.end_headers()
                    self.wfile.write(rss)
                    return

                if parsed.path.startswith(f"/download/{outer.provider_id}/"):
                    item_idx = parsed.path.rsplit("/", 1)[-1]
                    with outer._lock:
                        outer.download_hits += 1
                        gen = outer.generation
                    nzb = (
                        f'<nzb><file subject="{outer.provider_id}-{item_idx}-{gen}"/></nzb>'
                    ).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/x-nzb")
                    self.send_header("Content-Length", str(len(nzb)))
                    self.end_headers()
                    self.wfile.write(nzb)
                    return

                self.send_response(404)
                self.end_headers()

        self._server = http.server.ThreadingHTTPServer((vb.HOST, 0), Handler)
        self.port = self._server.server_address[1]
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def set_api_key(self, new_key):
        with self._lock:
            self.api_key = new_key

    def probe_state(self):
        with self._lock:
            return self.caps_hits, self.api_hits, self.download_hits, self.last_apikey

    def counts(self):
        with self._lock:
            return self.api_hits, self.download_hits

    def close(self):
        self._server.shutdown()
        self._server.server_close()


class SilentPredecessorRecorder:
    """Loopback HTTP recorder for retired predecessor endpoints that must stay completely silent."""

    def __init__(self, label):
        self.label = label
        self._lock = threading.Lock()
        self.hits = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format, *args):
                return

            def _record_and_reject(self):
                parsed = urllib.parse.urlparse(self.path)
                with outer._lock:
                    outer.hits.append((self.command, parsed.path))
                self.send_response(500)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def do_GET(self):
                self._record_and_reject()

            def do_POST(self):
                self._record_and_reject()

            def do_PUT(self):
                self._record_and_reject()

            def do_DELETE(self):
                self._record_and_reject()

            def do_HEAD(self):
                self._record_and_reject()

            def do_OPTIONS(self):
                self._record_and_reject()

            def do_PATCH(self):
                self._record_and_reject()

        self._server = http.server.ThreadingHTTPServer((vb.HOST, 0), Handler)
        self.port = self._server.server_address[1]
        self.url = f"http://{vb.HOST}:{self.port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def hit_count(self):
        with self._lock:
            return len(self.hits)

    def assert_silent(self, stage):
        with self._lock:
            count = len(self.hits)
            recorded = list(self.hits)
        assert count == 0, (
            f"expected 0 hits on silent predecessor recorder '{self.label}' ({stage}), "
            f"got {count}: {recorded}"
        )

    def close(self):
        self._server.shutdown()
        self._server.server_close()


class SilentPredecessorFleet:
    """Group of loopback silent predecessor recorders for retired managers and aggregators."""

    PREDECESSORS = ("prowlarr", "jackett", "nzbhydra2", "sonarr", "radarr")

    def __init__(self):
        self.recorders = {
            name: SilentPredecessorRecorder(name) for name in self.PREDECESSORS
        }

    def guarded_endpoints(self):
        return [f"{vb.HOST}:{rec.port}" for rec in self.recorders.values()]

    def assert_all_silent(self, stage):
        for rec in self.recorders.values():
            rec.assert_silent(stage)

    def close(self):
        for rec in self.recorders.values():
            rec.close()


def _toml_escape(value):
    return (
        str(value)
        .replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\n", "\\n")
        .replace("\r", "\\r")
        .replace("\t", "\\t")
    )


def write_indexer_config(
    profile_root,
    port,
    auth_token,
    torznab_key,
    db_path,
    provider_a,
    provider_b,
    proxy_b_port=None,
    retired_arr_sync=(),
):
    data_dir = profile_root / "data"
    dl_root = profile_root / "downloads"
    media_root = profile_root / "media"
    staging_dir = profile_root / "staging"
    for folder in (data_dir, dl_root, media_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    proxy_b_line = (
        f'proxy_url="http://{vb.HOST}:{proxy_b_port}"\n' if proxy_b_port is not None else ""
    )
    arr_sync_blocks = []
    for src in retired_arr_sync:
        arr_sync_blocks.append(
            f"""
[[arr_sync]]
id="{_toml_escape(src['id'])}"
name="{_toml_escape(src['name'])}"
kind="{_toml_escape(src['kind'])}"
url="{_toml_escape(src['url'])}"
api_key="{_toml_escape(src['api_key'])}"
enabled={str(bool(src.get('enabled', True))).lower()}
sync_indexers={str(bool(src.get('sync_indexers', True))).lower()}
sync_library={str(bool(src.get('sync_library', True))).lower()}
"""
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
indexers=true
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
enable_mcp_http=false
enable_torznab_proxy=true
torznab_api_key="{torznab_key}"
enable_seerr_compat=false

[storage]
download_roots=["{dl_root}"]
media_roots=["{media_root}"]
staging_dir="{staging_dir}"

[[indexers]]
id="{provider_a.provider_id}"
name="Provider A"
kind="newznab"
url="http://{vb.HOST}:{provider_a.port}/api"
api_key="{provider_a.api_key}"
enabled=true
requests_per_minute=120
burst=30
priority=25
categories=[5040]

[[indexers]]
id="{provider_b.provider_id}"
name="Provider B"
kind="newznab"
url="http://{vb.HOST}:{provider_b.port}/api"
api_key="{provider_b.api_key}"
enabled=true
requests_per_minute=120
burst=30
priority=25
categories=[5040]
{proxy_b_line}{"".join(arr_sync_blocks)}""",
        encoding="utf-8",
    )
    os.chmod(config_path, 0o600)
    return config_path


def _scrubbed_op(op, method):
    """Return a sanitized operation label free of URLs, queries, or path details."""
    cleaned = "".join(ch if ch.isalnum() or ch in ("_", "-") else "_" for ch in str(op or method))
    return cleaned.strip("_") or str(method)


def _caller_line():
    frame = inspect.currentframe()
    try:
        while frame is not None:
            if frame.f_code.co_name in (
                "verify_indexer_scope",
                "verify_prowlarr_newznab",
                "verify_prowlarr_indexer_crud",
                "verify_retired_predecessors_and_app_sync",
            ):
                return frame.f_lineno
            frame = frame.f_back
    finally:
        del frame
    return 0


def _request_checked(
    port,
    method,
    path,
    secrets_and_paths,
    op,
    headers=None,
    payload=None,
    expected=(200,),
):
    req_headers = dict(headers or {})
    body = None
    if payload is not None:
        req_headers["Content-Type"] = "application/json"
        body = json.dumps(payload).encode("utf-8")
    status, data, resp_headers = vb.raw_http(port, method, path, body=body, headers=req_headers)
    safe_op = _scrubbed_op(op, method)
    if status not in expected:
        line = _caller_line()
        print(
            f"FAIL_HTTP line={line} op={safe_op} status={status} expected={expected}",
            flush=True,
        )
        raise AssertionError(
            f"line={line} op={safe_op} returned HTTP {status}, expected {expected}"
        )
    vb.assert_no_leaks(data, secrets_and_paths)
    return status, data, resp_headers


def _json_checked(port, method, path, secrets_and_paths, op, headers, payload, expected):
    status, data, resp_headers = _request_checked(
        port,
        method,
        path,
        secrets_and_paths,
        op,
        headers=headers,
        payload=payload,
        expected=expected,
    )
    parsed = json.loads(data.decode("utf-8")) if data else None
    return status, parsed, resp_headers


def native_api_json(
    port, method, path, auth_token, secrets_and_paths, op, payload=None, expected=(200,)
):
    """Call a native `/api/v1/*` endpoint using `Authorization: Bearer <auth_token>`."""
    headers = {"Authorization": f"Bearer {auth_token}"} if auth_token is not None else {}
    return _json_checked(port, method, path, secrets_and_paths, op, headers, payload, expected)


def prowlarr_json(
    port, method, path, api_key, secrets_and_paths, op, payload=None, expected=(200,)
):
    """Call a `/prowlarr/api/v1/*` endpoint using `X-Api-Key`."""
    headers = {"X-Api-Key": api_key} if api_key is not None else {}
    return _json_checked(port, method, path, secrets_and_paths, op, headers, payload, expected)


def prowlarr_raw(port, method, path, api_key, secrets_and_paths, op, expected=(200,)):
    """Call a raw `/prowlarr/api/v1/*` endpoint using `X-Api-Key`."""
    headers = {"X-Api-Key": api_key} if api_key is not None else {}
    return _request_checked(
        port, method, path, secrets_and_paths, op, headers=headers, expected=expected
    )


def torznab_raw(port, path, secrets_and_paths, op, torznab_key=None, expected=(200,)):
    """Call a `/torznab/*` endpoint using `X-Api-Key` (or query `apikey` when None)."""
    headers = {"X-Api-Key": torznab_key} if torznab_key is not None else {}
    return _request_checked(
        port, "GET", path, secrets_and_paths, op, headers=headers, expected=expected
    )


def extract_torznab_items(xml_bytes):
    root = ET.fromstring(xml_bytes)
    channel = root.find("channel")
    assert channel is not None, "missing <channel> in Torznab RSS response"
    items = []
    for item in channel.findall("item"):
        title = item.findtext("title") or ""
        enclosure = item.find("enclosure")
        assert enclosure is not None, "missing <enclosure> in Torznab item"
        url = enclosure.attrib.get("url", "")
        parsed = urllib.parse.urlparse(url)
        qs = urllib.parse.parse_qs(parsed.query)
        token = qs.get("token", [""])[0]
        assert len(token) == 32, f"expected 32-char opaque token, got len={len(token)}"
        items.append({"title": title, "path": parsed.path, "qs": qs, "token": token})
    return items


def extract_field_value(item, name):
    for field in item.get("fields", []):
        if str(field.get("name", "")).lower() == name.lower():
            return field.get("value")
    return None


def extract_category_ids(item):
    cats = item.get("capabilities", {}).get("categories", [])
    return [c.get("id") for c in cats if isinstance(c, dict) and isinstance(c.get("id"), int)]


def verify_prowlarr_indexer_crud(
    monarr_port,
    auth_token,
    torznab_key,
    leak_secrets,
    servers,
):
    """Verify authenticated disposable Prowlarr-compat indexer CRUD for Torznab/Newznab."""
    # Auth and payload validation negatives on POST /prowlarr/api/v1/indexer.
    for op, api_key in (
        ("prowlarr_indexer_create_missing_auth", None),
        ("prowlarr_indexer_create_wrong_key", "wrong-key"),
        ("prowlarr_indexer_create_torznab_key_rejected", torznab_key),
    ):
        prowlarr_json(
            monarr_port,
            "POST",
            "/prowlarr/api/v1/indexer",
            api_key,
            leak_secrets,
            op=op,
            payload={"name": "Unauthorized", "implementation": "Torznab"},
            expected=(401,),
        )

    for op, bad_payload in (
        (
            "prowlarr_indexer_create_missing_baseurl",
            {"name": "Missing URL", "implementation": "Torznab", "fields": []},
        ),
        (
            "prowlarr_indexer_create_embedded_apikey_url",
            {
                "name": "Embedded Secret",
                "implementation": "Torznab",
                "fields": [{"name": "baseUrl", "value": f"http://{vb.HOST}:9/api?apikey=bad"}],
            },
        ),
        (
            "prowlarr_indexer_create_non_numeric_cats",
            {
                "name": "Bad Cats",
                "implementation": "Torznab",
                "categories": ["tv"],
                "fields": [{"name": "baseUrl", "value": f"http://{vb.HOST}:9/api"}],
            },
        ),
    ):
        prowlarr_json(
            monarr_port,
            "POST",
            "/prowlarr/api/v1/indexer",
            auth_token,
            leak_secrets,
            op=op,
            payload=bad_payload,
            expected=(400,),
        )

    for impl_name, expected_kind in (("Torznab", "torznab"), ("Newznab", "newznab")):
        key_v1 = secrets.token_hex(16)
        key_v2 = secrets.token_hex(16)
        leak_secrets.extend([key_v1, key_v2])

        srv = SyntheticNewznabServer(f"crud-{expected_kind}", key_v1)
        servers.append(srv)
        base_url = f"http://{vb.HOST}:{srv.port}/api"

        # 1. Create via POST /prowlarr/api/v1/indexer
        _, created, _ = prowlarr_json(
            monarr_port,
            "POST",
            "/prowlarr/api/v1/indexer",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_create_{expected_kind}",
            payload={
                "name": f"Disposable {impl_name} CRUD",
                "implementation": impl_name,
                "enable": True,
                "priority": 15,
                "categories": [5040, 5030],
                "fields": [
                    {"name": "baseUrl", "value": base_url},
                    {"name": "apiKey", "value": key_v1},
                ],
            },
            expected=(201,),
        )
        pid = created.get("id")
        monarr_id = created.get("monarrId")
        assert isinstance(pid, int) and pid > 0, f"expected positive int id, got {pid!r}"
        assert isinstance(monarr_id, str) and monarr_id
        assert created.get("implementation") == expected_kind
        assert created.get("enable") is True
        assert created.get("priority") == 15
        assert extract_field_value(created, "baseUrl") == base_url
        assert extract_field_value(created, "apiKey") is None
        assert extract_category_ids(created) == [5040, 5030]

        # 2. GET/reopen verify status and live loopback probe + search with key_v1
        _, fetched, _ = prowlarr_json(
            monarr_port,
            "GET",
            f"/prowlarr/api/v1/indexer/{pid}",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_get_{expected_kind}",
        )
        assert fetched.get("id") == pid and fetched.get("monarrId") == monarr_id
        assert fetched.get("implementation") == expected_kind
        assert fetched.get("enable") is True
        assert fetched.get("priority") == 15
        assert extract_field_value(fetched, "baseUrl") == base_url
        assert extract_field_value(fetched, "apiKey") is None
        assert extract_category_ids(fetched) == [5040, 5030]

        _, ix_list, _ = prowlarr_json(
            monarr_port,
            "GET",
            "/prowlarr/api/v1/indexer",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_list_with_{expected_kind}",
        )
        assert any(ix.get("id") == pid and ix.get("monarrId") == monarr_id for ix in ix_list)

        _, test_v1, _ = prowlarr_json(
            monarr_port,
            "POST",
            f"/prowlarr/api/v1/indexer/{pid}/test",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_test_v1_{expected_kind}",
        )
        assert test_v1.get("ok") is True
        assert srv.probe_state()[:2] == (1, 0) and srv.probe_state()[3] == key_v1

        _, search_v1_bytes, _ = torznab_raw(
            monarr_port,
            f"/torznab/{monarr_id}/api?t=search&q=Example",
            leak_secrets,
            op=f"prowlarr_indexer_search_v1_{expected_kind}",
            torznab_key=torznab_key,
        )
        assert len(extract_torznab_items(search_v1_bytes)) == 2
        assert srv.probe_state()[:2] == (1, 1) and srv.probe_state()[3] == key_v1

        # 3. Rotate key on loopback server so key_v1 is rejected (proves real rotation, not echo).
        srv.set_api_key(key_v2)

        for op, api_key in (
            (f"prowlarr_indexer_put_missing_auth_{expected_kind}", None),
            (f"prowlarr_indexer_put_wrong_key_{expected_kind}", "wrong-key"),
            (f"prowlarr_indexer_put_torznab_key_{expected_kind}", torznab_key),
        ):
            prowlarr_json(
                monarr_port,
                "PUT",
                f"/prowlarr/api/v1/indexer/{pid}",
                api_key,
                leak_secrets,
                op=op,
                payload={"priority": 99},
                expected=(401,),
            )

        # Origin change without explicit apiKey rebinding must be refused.
        prowlarr_json(
            monarr_port,
            "PUT",
            f"/prowlarr/api/v1/indexer/{pid}",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_put_origin_change_no_key_{expected_kind}",
            payload={
                "fields": [{"name": "baseUrl", "value": f"http://{vb.HOST}:{srv.port + 1}/api"}],
            },
            expected=(403,),
        )

        # 4. PUT update enable/priority/categories and rotate key_v2
        _, updated_rot, _ = prowlarr_json(
            monarr_port,
            "PUT",
            f"/prowlarr/api/v1/indexer/{pid}",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_put_rotate_{expected_kind}",
            payload={
                "id": pid,
                "name": f"Disposable {impl_name} CRUD",
                "implementation": impl_name,
                "enable": False,
                "priority": 42,
                "categories": [5000, 5040],
                "fields": [
                    {"name": "baseUrl", "value": base_url},
                    {"name": "apiKey", "value": key_v2},
                ],
            },
        )
        assert updated_rot.get("enable") is False
        assert updated_rot.get("priority") == 42
        assert extract_category_ids(updated_rot) == [5000, 5040]
        assert extract_field_value(updated_rot, "apiKey") is None

        _, reopened_rot, _ = prowlarr_json(
            monarr_port,
            "GET",
            f"/prowlarr/api/v1/indexer/{pid}",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_get_after_rotate_{expected_kind}",
        )
        assert reopened_rot.get("enable") is False
        assert reopened_rot.get("priority") == 42
        assert extract_category_ids(reopened_rot) == [5000, 5040]
        assert extract_field_value(reopened_rot, "apiKey") is None

        _, test_v2, _ = prowlarr_json(
            monarr_port,
            "POST",
            f"/prowlarr/api/v1/indexer/{pid}/test",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_test_v2_{expected_kind}",
        )
        assert test_v2.get("ok") is True
        assert srv.probe_state()[:2] == (2, 1) and srv.probe_state()[3] == key_v2

        # 5. PUT with masked apiKey ("***") preserves key_v2 while updating enable/priority/categories
        _, updated_masked, _ = prowlarr_json(
            monarr_port,
            "PUT",
            f"/prowlarr/api/v1/indexer/{pid}",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_put_masked_{expected_kind}",
            payload={
                "id": pid,
                "enable": True,
                "priority": 33,
                "categories": [5040],
                "fields": [
                    {"name": "baseUrl", "value": base_url},
                    {"name": "apiKey", "value": "***"},
                ],
            },
        )
        assert updated_masked.get("enable") is True
        assert updated_masked.get("priority") == 33
        assert extract_category_ids(updated_masked) == [5040]
        assert extract_field_value(updated_masked, "apiKey") is None

        _, test_masked, _ = prowlarr_json(
            monarr_port,
            "POST",
            f"/prowlarr/api/v1/indexer/{pid}/test",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_test_masked_{expected_kind}",
        )
        assert test_masked.get("ok") is True
        assert srv.probe_state()[:2] == (3, 1) and srv.probe_state()[3] == key_v2

        _, search_v2_bytes, _ = torznab_raw(
            monarr_port,
            f"/torznab/{monarr_id}/api?t=search&q=Example",
            leak_secrets,
            op=f"prowlarr_indexer_search_v2_{expected_kind}",
            torznab_key=torznab_key,
        )
        assert len(extract_torznab_items(search_v2_bytes)) == 2
        assert srv.probe_state()[:2] == (3, 2) and srv.probe_state()[3] == key_v2

        # 6. PUT with omitted apiKey preserves key_v2 while updating priority
        _, updated_omitted, _ = prowlarr_json(
            monarr_port,
            "PUT",
            f"/prowlarr/api/v1/indexer/{pid}",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_put_omitted_{expected_kind}",
            payload={
                "id": pid,
                "priority": 28,
                "fields": [{"name": "baseUrl", "value": base_url}],
            },
        )
        assert updated_omitted.get("enable") is True
        assert updated_omitted.get("priority") == 28
        assert extract_category_ids(updated_omitted) == [5040]
        assert extract_field_value(updated_omitted, "apiKey") is None

        _, test_omitted, _ = prowlarr_json(
            monarr_port,
            "POST",
            f"/prowlarr/api/v1/indexer/{pid}/test",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_test_omitted_{expected_kind}",
        )
        assert test_omitted.get("ok") is True
        assert srv.probe_state()[:2] == (4, 2) and srv.probe_state()[3] == key_v2

        # 7. DELETE auth negatives + disposable cleanup + 404 verification
        for op, api_key in (
            (f"prowlarr_indexer_delete_missing_auth_{expected_kind}", None),
            (f"prowlarr_indexer_delete_wrong_key_{expected_kind}", "wrong-key"),
            (f"prowlarr_indexer_delete_torznab_key_{expected_kind}", torznab_key),
        ):
            prowlarr_json(
                monarr_port,
                "DELETE",
                f"/prowlarr/api/v1/indexer/{pid}",
                api_key,
                leak_secrets,
                op=op,
                expected=(401,),
            )

        _, deleted, _ = prowlarr_json(
            monarr_port,
            "DELETE",
            f"/prowlarr/api/v1/indexer/{pid}",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_delete_{expected_kind}",
        )
        assert deleted.get("deleted") is True

        prowlarr_json(
            monarr_port,
            "GET",
            f"/prowlarr/api/v1/indexer/{pid}",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_get_after_delete_{expected_kind}",
            expected=(404,),
        )
        prowlarr_json(
            monarr_port,
            "PUT",
            f"/prowlarr/api/v1/indexer/{pid}",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_put_after_delete_{expected_kind}",
            payload={"priority": 10},
            expected=(404,),
        )

        _, ix_after, _ = prowlarr_json(
            monarr_port,
            "GET",
            "/prowlarr/api/v1/indexer",
            auth_token,
            leak_secrets,
            op=f"prowlarr_indexer_list_after_delete_{expected_kind}",
        )
        assert {ix.get("monarrId") for ix in ix_after} == {"provider-a", "provider-b"}

    print("PASS prowlarr_indexer_crud_torznab_newznab", flush=True)


def verify_prowlarr_newznab(
    monarr_port,
    auth_token,
    torznab_key,
    prowlarr_ids,
    provider_a,
    provider_b,
    leak_secrets,
):
    """Verify Prowlarr v1 /indexer/categories and scoped /indexer/{id}/newznab."""
    pid_a = prowlarr_ids["provider-a"]
    pid_b = prowlarr_ids["provider-b"]

    # Hierarchical categories + auth/query negatives.
    prowlarr_json(
        monarr_port,
        "GET",
        "/prowlarr/api/v1/indexer/categories",
        None,
        leak_secrets,
        op="prowlarr_categories_missing_auth",
        expected=(401,),
    )
    prowlarr_json(
        monarr_port,
        "GET",
        "/prowlarr/api/v1/indexer/categories",
        "wrong-key",
        leak_secrets,
        op="prowlarr_categories_wrong_key",
        expected=(401,),
    )
    prowlarr_json(
        monarr_port,
        "GET",
        "/prowlarr/api/v1/indexer/categories?apikey=wrong-key",
        auth_token,
        leak_secrets,
        op="prowlarr_categories_wrong_query_key",
        expected=(401,),
    )
    prowlarr_json(
        monarr_port,
        "GET",
        "/prowlarr/api/v1/indexer/categories?foo=bar",
        auth_token,
        leak_secrets,
        op="prowlarr_categories_unsupported_param",
        expected=(400,),
    )
    prowlarr_json(
        monarr_port,
        "GET",
        f"/prowlarr/api/v1/indexer/categories?apikey={auth_token}&apikey={auth_token}",
        auth_token,
        leak_secrets,
        op="prowlarr_categories_duplicate_apikey",
        expected=(400,),
    )

    _, cats, _ = prowlarr_json(
        monarr_port,
        "GET",
        "/prowlarr/api/v1/indexer/categories",
        auth_token,
        leak_secrets,
        op="prowlarr_categories_list",
    )
    assert isinstance(cats, list) and len(cats) > 0, "expected non-empty category list"
    by_id = {}
    for parent in cats:
        p_id = parent.get("id")
        subs = parent.get("subCategories")
        assert isinstance(p_id, int) and p_id % 1000 == 0
        assert isinstance(parent.get("name"), str) and parent["name"]
        assert isinstance(subs, list)
        by_id[p_id] = parent
        for sub in subs:
            s_id = sub.get("id")
            assert isinstance(s_id, int) and s_id != p_id and s_id // 1000 == p_id // 1000
            assert isinstance(sub.get("name"), str) and sub["name"]
            assert sub.get("subCategories") == []
    assert 5000 in by_id and any(s["id"] == 5040 for s in by_id[5000]["subCategories"])
    assert 2000 in by_id and len(by_id[2000]["subCategories"]) > 0

    a_api_0, a_dl_0 = provider_a.counts()
    b_api_0, b_dl_0 = provider_b.counts()

    # Auth negatives on /indexer/{id}/newznab must not fan out.
    for op, api_key, qs in (
        ("prowlarr_newznab_missing_auth", None, "t=caps"),
        ("prowlarr_newznab_wrong_key", "wrong-key", "t=caps"),
        ("prowlarr_newznab_torznab_key_rejected", torznab_key, "t=caps"),
        ("prowlarr_newznab_wrong_query_key", auth_token, "t=caps&apikey=wrong-key"),
    ):
        prowlarr_raw(
            monarr_port,
            "GET",
            f"/prowlarr/api/v1/indexer/{pid_a}/newznab?{qs}",
            api_key,
            leak_secrets,
            op=op,
            expected=(401,),
        )

    # Exact caps for each provider.
    _, caps_a_bytes, caps_a_hdrs = prowlarr_raw(
        monarr_port,
        "GET",
        f"/prowlarr/api/v1/indexer/{pid_a}/newznab?t=caps",
        auth_token,
        leak_secrets,
        op="prowlarr_newznab_caps_a",
    )
    assert "xml" in caps_a_hdrs.get("content-type", "").lower()
    caps_a = ET.fromstring(caps_a_bytes)
    assert caps_a.tag == "caps"
    assert caps_a.find("limits") is not None
    assert caps_a.find("searching") is not None
    cats_el = caps_a.find("categories")
    assert cats_el is not None and len(cats_el.findall("category")) > 0

    _, caps_b_bytes, _ = prowlarr_raw(
        monarr_port,
        "GET",
        f"/prowlarr/api/v1/indexer/{pid_b}/newznab?t=caps",
        auth_token,
        leak_secrets,
        op="prowlarr_newznab_caps_b",
    )
    assert ET.fromstring(caps_b_bytes).tag == "caps"

    # Aggregate, malformed, and unknown IDs must be refused without fan-out.
    for bad_id in ("all", "ALL", "0", "-1", "provider-a"):
        prowlarr_raw(
            monarr_port,
            "GET",
            f"/prowlarr/api/v1/indexer/{bad_id}/newznab?t=caps",
            auth_token,
            leak_secrets,
            op=f"prowlarr_newznab_bad_id_{bad_id}",
            expected=(400,),
        )
    unknown_id = max(pid_a, pid_b) + 9999
    prowlarr_raw(
        monarr_port,
        "GET",
        f"/prowlarr/api/v1/indexer/{unknown_id}/newznab?t=caps",
        auth_token,
        leak_secrets,
        op="prowlarr_newznab_unknown_id",
        expected=(404,),
    )

    # Malformed and duplicate filters must be refused without fan-out.
    bad_queries = (
        "q=Example",
        "t=invalid",
        "t=caps&q=Example",
        "t=search&genre=scifi",
        "t=search&walkId=walk-1",
        f"t=search&indexerIds={pid_a}",
        "t=search&q=a&q=b",
        "t=search&q=a&Q=b",
        "t=search&cat=5000&cat=5040",
        "t=search&cat=6000",
        "t=search&cat=abc",
        "t=search&limit=0",
        "t=search&tvdbid=0",
        "t=search&imdbid=bad",
    )
    for idx, qs in enumerate(bad_queries):
        prowlarr_raw(
            monarr_port,
            "GET",
            f"/prowlarr/api/v1/indexer/{pid_a}/newznab?{qs}",
            auth_token,
            leak_secrets,
            op=f"prowlarr_newznab_bad_filter_{idx}",
            expected=(400,),
        )

    assert provider_a.counts() == (a_api_0, a_dl_0), "unexpected fan-out to provider-a"
    assert provider_b.counts() == (b_api_0, b_dl_0), "unexpected fan-out to provider-b"

    # Single-provider search on provider-a (header auth) + existing Torznab download gate.
    _, search_a_bytes, _ = prowlarr_raw(
        monarr_port,
        "GET",
        f"/prowlarr/api/v1/indexer/{pid_a}/newznab?t=search&q=Example&cat=5040&limit=2",
        auth_token,
        leak_secrets,
        op="prowlarr_newznab_search_a",
    )
    assert provider_a.counts() == (a_api_0 + 1, a_dl_0)
    assert provider_b.counts() == (b_api_0, b_dl_0)
    items_a = extract_torznab_items(search_a_bytes)
    assert len(items_a) == 2
    assert all("provider-a" in it["title"] and "provider-b" not in it["title"] for it in items_a)
    assert all(it["path"] == "/torznab/provider-a/download" and "apikey" not in it["qs"] for it in items_a)

    _, dl_a_bytes, _ = torznab_raw(
        monarr_port,
        f"{items_a[0]['path']}?token={items_a[0]['token']}",
        leak_secrets,
        op="prowlarr_newznab_download_a",
        torznab_key=torznab_key,
    )
    assert b"<nzb>" in dl_a_bytes and b"provider-a" in dl_a_bytes and b"provider-b" not in dl_a_bytes
    assert provider_a.counts() == (a_api_0 + 1, a_dl_0 + 1)
    assert provider_b.counts() == (b_api_0, b_dl_0)

    # Single-provider search on provider-b (query auth with auth_token must not embed auth_token).
    _, search_b_bytes, _ = prowlarr_raw(
        monarr_port,
        "GET",
        f"/prowlarr/api/v1/indexer/{pid_b}/newznab?t=search&q=Example&apikey={auth_token}",
        None,
        leak_secrets,
        op="prowlarr_newznab_search_b",
    )
    assert provider_a.counts() == (a_api_0 + 1, a_dl_0 + 1)
    assert provider_b.counts() == (b_api_0 + 1, b_dl_0)
    items_b = extract_torznab_items(search_b_bytes)
    assert len(items_b) == 2
    assert all("provider-b" in it["title"] and "provider-a" not in it["title"] for it in items_b)
    assert all(it["path"] == "/torznab/provider-b/download" and "apikey" not in it["qs"] for it in items_b)

    print("PASS prowlarr_newznab_categories_and_scoped_endpoint", flush=True)


def build_retired_arr_sync_entries(fleet):
    """Build retired [[arr_sync]] definitions pointing at silent predecessor recorders."""
    entries = []
    guarded_secrets = []
    for kind, label, sync_library in (
        ("prowlarr", "Retired Prowlarr", False),
        ("sonarr", "Retired Sonarr", True),
        ("radarr", "Retired Radarr", True),
    ):
        key = f"retired-{kind}-{secrets.token_hex(12)}"
        guarded_secrets.append(key)
        entries.append(
            {
                "id": f"retired-{kind}",
                "name": label,
                "kind": kind,
                "url": fleet.recorders[kind].url,
                "api_key": key,
                "enabled": True,
                "sync_indexers": True,
                "sync_library": sync_library,
            }
        )
    return entries, guarded_secrets


def verify_retired_predecessors_and_app_sync(
    monarr_port,
    auth_token,
    leak_secrets,
    fleet,
    stage,
    existing_app_ids=None,
):
    """Verify retired [[arr_sync]] and /prowlarr/api/v1/applications stay silent across sync attempts."""
    _, sync_rep, _ = native_api_json(
        monarr_port,
        "POST",
        "/api/v1/indexers/sync",
        auth_token,
        leak_secrets,
        op=f"native_indexers_sync_{stage}",
        expected=(200,),
    )
    assert isinstance(sync_rep, dict), f"expected object from /api/v1/indexers/sync, got {sync_rep!r}"
    assert sync_rep.get("sources") == [], f"expected empty sources on retired arr_sync: {sync_rep!r}"
    assert sync_rep.get("synced_count") == 0, f"expected 0 synced_count: {sync_rep!r}"
    assert sync_rep.get("errors") == {}, f"expected empty errors: {sync_rep!r}"
    fleet.assert_all_silent(f"{stage}_native_indexers_sync")

    if existing_app_ids is None:
        app_sonarr_key = f"app-sonarr-{secrets.token_hex(12)}"
        app_radarr_key = f"app-radarr-{secrets.token_hex(12)}"
        app_disabled_key = f"app-disabled-{secrets.token_hex(12)}"
        leak_secrets.extend([app_sonarr_key, app_radarr_key, app_disabled_key])

        descriptors = (
            (
                "sonarr",
                True,
                {
                    "name": "Retired Sonarr Predecessor",
                    "implementation": "Sonarr",
                    "configContract": "SonarrSettings",
                    "enable": True,
                    "syncLevel": "fullSync",
                    "tags": [],
                    "fields": [
                        {"name": "baseUrl", "value": fleet.recorders["sonarr"].url},
                        {"name": "apiKey", "value": app_sonarr_key},
                        {"name": "prowlarrUrl", "value": fleet.recorders["prowlarr"].url},
                        {"name": "syncCategories", "value": [5040]},
                        {"name": "allowWrites", "value": True},
                    ],
                },
            ),
            (
                "radarr",
                True,
                {
                    "name": "Retired Radarr Predecessor",
                    "implementation": "Radarr",
                    "configContract": "RadarrSettings",
                    "enable": True,
                    "syncLevel": "fullSync",
                    "tags": [],
                    "fields": [
                        {"name": "baseUrl", "value": fleet.recorders["radarr"].url},
                        {"name": "apiKey", "value": app_radarr_key},
                        {"name": "prowlarrUrl", "value": fleet.recorders["prowlarr"].url},
                        {"name": "syncCategories", "value": [2040]},
                        {"name": "allowWrites", "value": True},
                    ],
                },
            ),
            (
                "sonarr",
                False,
                {
                    "name": "Disabled Sonarr Predecessor",
                    "implementation": "Sonarr",
                    "configContract": "SonarrSettings",
                    "enable": False,
                    "syncLevel": "disabled",
                    "tags": [],
                    "fields": [
                        {"name": "baseUrl", "value": fleet.recorders["sonarr"].url},
                        {"name": "apiKey", "value": app_disabled_key},
                        {"name": "prowlarrUrl", "value": fleet.recorders["prowlarr"].url},
                    ],
                },
            ),
        )
        active_ids = []
        disabled_id = None
        for _, is_active, payload in descriptors:
            _, created, _ = prowlarr_json(
                monarr_port,
                "POST",
                "/prowlarr/api/v1/applications",
                auth_token,
                leak_secrets,
                op=f"prowlarr_create_retired_app_{stage}",
                payload=payload,
                expected=(201,),
            )
            assert extract_field_value(created, "apiKey") in (None, "********")
            if is_active:
                active_ids.append(created["id"])
            else:
                disabled_id = created["id"]
    else:
        active_ids, disabled_id = existing_app_ids

    _, disabled_before, _ = prowlarr_json(
        monarr_port,
        "GET",
        f"/prowlarr/api/v1/applications/{disabled_id}",
        auth_token,
        leak_secrets,
        op=f"prowlarr_get_disabled_app_{stage}",
    )
    _, disabled_sync, _ = prowlarr_json(
        monarr_port,
        "POST",
        f"/prowlarr/api/v1/applications/{disabled_id}/sync",
        auth_token,
        leak_secrets,
        op=f"prowlarr_sync_disabled_app_{stage}",
        payload={},
        expected=(200,),
    )
    assert disabled_sync.get("disabled") is True
    assert disabled_sync.get("writes") == 0
    assert disabled_sync.get("changes") == []
    assert disabled_sync.get("revision") == disabled_before.get("revision")

    for app_id in active_ids:
        _, app_before, _ = prowlarr_json(
            monarr_port,
            "GET",
            f"/prowlarr/api/v1/applications/{app_id}",
            auth_token,
            leak_secrets,
            op=f"prowlarr_get_retired_app_{stage}",
        )
        rev = app_before["revision"]
        for req_op, req_body in (
            (f"prowlarr_retired_app_preview_{stage}", {"dryRun": True}),
            (
                f"prowlarr_retired_app_apply_{stage}",
                {"dryRun": False, "confirm": True, "revision": rev},
            ),
        ):
            _, err_obj, _ = prowlarr_json(
                monarr_port,
                "POST",
                f"/prowlarr/api/v1/applications/{app_id}/sync",
                auth_token,
                leak_secrets,
                op=req_op,
                payload=req_body,
                expected=(403,),
            )
            err_msg = str(err_obj.get("error", ""))
            assert "retired" in err_msg.lower(), f"expected retired error, got {err_obj!r}"
        _, app_after, _ = prowlarr_json(
            monarr_port,
            "GET",
            f"/prowlarr/api/v1/applications/{app_id}",
            auth_token,
            leak_secrets,
            op=f"prowlarr_get_retired_app_after_{stage}",
        )
        assert app_after == app_before, "retired application mutated after refused sync"

    fleet.assert_all_silent(f"{stage}_retired_applications_sync")
    return active_ids, disabled_id


def verify_indexer_scope(binary, newznab=False):
    active_children = []
    servers = []
    dead_proxy_sock = None
    root = None

    try:
        root = Path(tempfile.mkdtemp(prefix="monarr-indexer-scope-")).resolve()
        os.chmod(root, 0o700)
        home_dir = root / "home"
        tmp_dir = root / "tmp"
        cwd_dir = root / "cwd"
        home_dir.mkdir(mode=0o700)
        tmp_dir.mkdir(mode=0o700)
        cwd_dir.mkdir(mode=0o700)
        env = vb.private_env(tmp_dir, home_dir)

        key_a = secrets.token_hex(16)
        key_b = secrets.token_hex(16)
        auth_token = secrets.token_hex(32)
        torznab_key_v1 = secrets.token_hex(24)
        torznab_key_v2 = secrets.token_hex(24)

        provider_a = SyntheticNewznabServer("provider-a", key_a)
        provider_b = SyntheticNewznabServer("provider-b", key_b)
        fleet = SilentPredecessorFleet()
        servers.extend([provider_a, provider_b, *fleet.recorders.values()])

        retired_arr_sync, retired_keys = build_retired_arr_sync_entries(fleet)

        # Bound, non-listening loopback socket for deterministic mandatory proxy failure.
        dead_proxy_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        dead_proxy_sock.bind((vb.HOST, 0))
        dead_proxy_port = dead_proxy_sock.getsockname()[1]

        monarr_port = vb.free_loopback_port()
        db_path = root / "data" / "monarr.db"
        cfg_path = write_indexer_config(
            root,
            monarr_port,
            auth_token,
            torznab_key_v1,
            db_path,
            provider_a,
            provider_b,
            proxy_b_port=None,
            retired_arr_sync=retired_arr_sync,
        )

        # Upstream provider keys, retired predecessor secrets/endpoints, and root path must never leak.
        leak_secrets = [
            key_a,
            key_b,
            auth_token,
            torznab_key_v1,
            torznab_key_v2,
            str(root),
            str(db_path),
            *retired_keys,
            *fleet.guarded_endpoints(),
        ]
        # Query-param Torznab links intentionally embed the active torznab_key, never upstream keys.
        torznab_link_secrets = [
            key_a,
            key_b,
            auth_token,
            str(root),
            str(db_path),
            *retired_keys,
            *fleet.guarded_endpoints(),
        ]

        proc = vb.boot_monarr(binary, cfg_path, monarr_port, env, cwd_dir, active_children)
        fleet.assert_all_silent("boot_1_startup")

        # 1. Auth negatives + provider inventory + observed direct caps probe
        torznab_raw(
            monarr_port,
            "/torznab/all/api?t=caps&apikey=wrong-key",
            leak_secrets,
            op="torznab_caps_invalid_key",
            expected=(401,),
        )

        _, ix_list, _ = prowlarr_json(
            monarr_port,
            "GET",
            "/prowlarr/api/v1/indexer",
            auth_token,
            leak_secrets,
            op="prowlarr_list_indexers",
        )
        assert isinstance(ix_list, list) and len(ix_list) == 2
        prowlarr_ids = {ix["monarrId"]: ix["id"] for ix in ix_list}
        assert set(prowlarr_ids) == {"provider-a", "provider-b"}

        # Native /api/v1 requires Authorization: Bearer; X-Api-Key must be rejected with 401.
        prowlarr_json(
            monarr_port,
            "POST",
            "/api/v1/indexers/provider-a/test",
            auth_token,
            leak_secrets,
            op="native_indexer_test_rejects_x_api_key",
            expected=(401,),
        )
        assert provider_a.probe_state()[:2] == (0, 0)
        _, pa_ok_test, _ = native_api_json(
            monarr_port,
            "POST",
            "/api/v1/indexers/provider-a/test",
            auth_token,
            leak_secrets,
            op="native_indexer_test_accepts_bearer",
            expected=(200,),
        )
        assert isinstance(pa_ok_test, dict) and pa_ok_test.get("ok") is True
        assert provider_a.probe_state()[:2] == (1, 0), "expected observed direct caps hit on provider-a"
        assert provider_b.probe_state()[:2] == (0, 0), "unexpected probe hit on provider-b"
        fleet.assert_all_silent("inventory_and_auth_negatives")
        print("PASS indexer_inventory_and_auth_negatives", flush=True)

        # 2. Overlapping pages + per-consumer IDs/links (Prowlarr v1 + Torznab) + observed direct hits
        a_api_0, a_dl_0 = provider_a.counts()
        b_api_0, b_dl_0 = provider_b.counts()
        _, p_page1, p_hdrs1 = prowlarr_json(
            monarr_port,
            "GET",
            "/prowlarr/api/v1/search?q=Example&offset=0&limit=2&walkId=walk-1",
            auth_token,
            leak_secrets,
            op="prowlarr_search_walk1_page1",
        )
        assert p_hdrs1.get("x-total-count") == "4", f"expected total 4, got {p_hdrs1.get('x-total-count')}"
        assert len(p_page1) == 2

        _, p_page2, _ = prowlarr_json(
            monarr_port,
            "GET",
            "/prowlarr/api/v1/search?q=Example&offset=1&limit=2",
            auth_token,
            leak_secrets,
            op="prowlarr_search_overlap_page2",
        )
        assert len(p_page2) == 2
        assert p_page1[1]["title"] == p_page2[0]["title"]
        assert p_page1[1]["monarrIndexerId"] == p_page2[0]["monarrIndexerId"]

        _, p_walk_page2, _ = prowlarr_json(
            monarr_port,
            "GET",
            "/prowlarr/api/v1/search?q=Example&offset=2&limit=2&walkId=walk-1",
            auth_token,
            leak_secrets,
            op="prowlarr_search_walk1_page2",
        )
        assert len(p_walk_page2) == 2

        prowlarr_json(
            monarr_port,
            "GET",
            "/prowlarr/api/v1/search?q=Example&offset=2&limit=2&walkId=unknown-walk",
            auth_token,
            leak_secrets,
            op="prowlarr_search_unknown_walk",
            expected=(409,),
        )

        # Prowlarr download link round-trip
        first_row = p_page1[0]
        assert first_row["downloadUrl"].startswith("/prowlarr/api/v1/download/")
        _, dl_bytes, _ = prowlarr_raw(
            monarr_port,
            "GET",
            first_row["downloadUrl"],
            auth_token,
            leak_secrets,
            op="prowlarr_download_roundtrip",
        )
        assert b"<nzb>" in dl_bytes

        # Torznab overlapping pages + per-consumer link key isolation
        _, t1_bytes, _ = torznab_raw(
            monarr_port,
            f"/torznab/all/api?t=search&q=Example&offset=0&limit=2&apikey={torznab_key_v1}",
            torznab_link_secrets,
            op="torznab_search_query_page1",
        )
        t1_items = extract_torznab_items(t1_bytes)
        assert len(t1_items) == 2
        assert all(torznab_key_v1 in item["qs"].get("apikey", []) for item in t1_items)

        _, t2_bytes, _ = torznab_raw(
            monarr_port,
            f"/torznab/all/api?t=search&q=Example&offset=1&limit=2&apikey={torznab_key_v1}",
            torznab_link_secrets,
            op="torznab_search_query_page2",
        )
        t2_items = extract_torznab_items(t2_bytes)
        assert len(t2_items) == 2
        assert t1_items[1]["title"] == t2_items[0]["title"]

        # Header-auth Torznab consumer must not receive apikey in generated download links.
        _, th_bytes, _ = torznab_raw(
            monarr_port,
            "/torznab/all/api?t=search&q=Example&offset=0&limit=2",
            leak_secrets,
            op="torznab_search_header_auth",
            torznab_key=torznab_key_v1,
        )
        th_items = extract_torznab_items(th_bytes)
        assert all("apikey" not in item["qs"] for item in th_items)

        # Cross-surface ref isolation: Prowlarr guid is invalid on Torznab and vice versa.
        torznab_raw(
            monarr_port,
            f"/torznab/{first_row['monarrIndexerId']}/download?token={first_row['guid']}",
            leak_secrets,
            op="torznab_cross_surface_ref_reject",
            torznab_key=torznab_key_v1,
            expected=(404,),
        )
        a_api_1, a_dl_1 = provider_a.counts()
        b_api_1, b_dl_1 = provider_b.counts()
        assert a_api_1 > a_api_0 and b_api_1 > b_api_0, "expected observed direct search hits on both providers"
        assert (a_dl_1 - a_dl_0) + (b_dl_1 - b_dl_0) == 1, "expected exactly 1 observed direct download hit"
        fleet.assert_all_silent("overlapping_pages_and_download")
        print("PASS overlapping_pages_and_per_consumer_links", flush=True)

        if newznab:
            verify_prowlarr_newznab(
                monarr_port,
                auth_token,
                torznab_key_v1,
                prowlarr_ids,
                provider_a,
                provider_b,
                leak_secrets,
            )
            fleet.assert_all_silent("prowlarr_newznab")

        # 3. Retired [[arr_sync]] and retired /prowlarr/api/v1/applications stay silent
        retired_app_ids = verify_retired_predecessors_and_app_sync(
            monarr_port,
            auth_token,
            leak_secrets,
            fleet,
            stage="boot_1",
        )
        print("PASS retired_predecessors_and_app_sync_silent", flush=True)

        # 4. Stale pinned Torznab & Prowlarr refs after mutation
        _, pin_t_bytes, _ = torznab_raw(
            monarr_port,
            "/torznab/provider-a/api?t=search&q=Example",
            leak_secrets,
            op="torznab_pin_search",
            torznab_key=torznab_key_v1,
        )
        pinned_torznab_token = extract_torznab_items(pin_t_bytes)[0]["token"]

        _, pin_p_rows, _ = prowlarr_json(
            monarr_port,
            "GET",
            "/prowlarr/api/v1/search?indexerIds=provider-a&q=Example",
            auth_token,
            leak_secrets,
            op="prowlarr_pin_search",
        )
        pinned_prowlarr_dl = pin_p_rows[0]["downloadUrl"]

        # Mutate resource revision via tag creation.
        prowlarr_json(
            monarr_port,
            "POST",
            "/prowlarr/api/v1/tag",
            auth_token,
            leak_secrets,
            op="prowlarr_create_mutation_tag",
            payload={"label": "scope-mutation"},
            expected=(201,),
        )

        a_dl_before_stale = provider_a.counts()[1]
        torznab_raw(
            monarr_port,
            f"/torznab/provider-a/download?token={pinned_torznab_token}",
            leak_secrets,
            op="torznab_stale_download_after_mutation",
            torznab_key=torznab_key_v1,
            expected=(404,),
        )

        prowlarr_raw(
            monarr_port,
            "GET",
            pinned_prowlarr_dl,
            auth_token,
            leak_secrets,
            op="prowlarr_stale_download_after_mutation",
            expected=(404,),
        )
        assert provider_a.counts()[1] == a_dl_before_stale, "stale ref triggered direct download"
        fleet.assert_all_silent("stale_pinned_refs_after_mutation")
        print("PASS stale_pinned_refs_after_mutation", flush=True)

        # 5. Issue fresh refs, then rotate torznab_key, enable unavailable
        #    mandatory proxy on provider-b, and restart daemon with retired [[arr_sync]].
        _, pre_t_bytes, _ = torznab_raw(
            monarr_port,
            "/torznab/provider-a/api?t=search&q=Example",
            leak_secrets,
            op="torznab_pre_restart_search",
            torznab_key=torznab_key_v1,
        )
        pre_restart_token = extract_torznab_items(pre_t_bytes)[0]["token"]

        _, pre_p_rows, _ = prowlarr_json(
            monarr_port,
            "GET",
            "/prowlarr/api/v1/search?indexerIds=provider-a&q=Example",
            auth_token,
            leak_secrets,
            op="prowlarr_pre_restart_search",
        )
        pre_restart_prowlarr_dl = pre_p_rows[0]["downloadUrl"]

        vb.stop_monarr(proc, active_children)
        fleet.assert_all_silent("boot_1_stop")

        write_indexer_config(
            root,
            monarr_port,
            auth_token,
            torznab_key_v2,
            db_path,
            provider_a,
            provider_b,
            proxy_b_port=dead_proxy_port,
            retired_arr_sync=retired_arr_sync,
        )
        proc = vb.boot_monarr(binary, cfg_path, monarr_port, env, cwd_dir, active_children)
        fleet.assert_all_silent("boot_2_restart")

        # Old torznab key is rejected; new key is accepted.
        torznab_raw(
            monarr_port,
            "/torznab/provider-a/api?t=caps",
            leak_secrets,
            op="torznab_old_key_rejected",
            torznab_key=torznab_key_v1,
            expected=(401,),
        )

        torznab_raw(
            monarr_port,
            "/torznab/provider-a/api?t=caps",
            leak_secrets,
            op="torznab_new_key_accepted",
            torznab_key=torznab_key_v2,
            expected=(200,),
        )

        # Pre-restart pinned Torznab & Prowlarr refs must be rejected after restart.
        a_dl_before_restart_stale = provider_a.counts()[1]
        torznab_raw(
            monarr_port,
            f"/torznab/provider-a/download?token={pre_restart_token}",
            leak_secrets,
            op="torznab_stale_download_after_restart",
            torznab_key=torznab_key_v2,
            expected=(404,),
        )

        prowlarr_raw(
            monarr_port,
            "GET",
            pre_restart_prowlarr_dl,
            auth_token,
            leak_secrets,
            op="prowlarr_stale_download_after_restart",
            expected=(404,),
        )
        assert provider_a.counts()[1] == a_dl_before_restart_stale

        # Retired [[arr_sync]] and retired applications stay silent after restart too.
        verify_retired_predecessors_and_app_sync(
            monarr_port,
            auth_token,
            leak_secrets,
            fleet,
            stage="boot_2_restart",
            existing_app_ids=retired_app_ids,
        )
        print("PASS rotation_and_daemon_restart_invalidation", flush=True)

        # 6. Unavailable mandatory proxy on provider-b: direct counters must stay 0.
        b_api_before, b_dl_before = provider_b.counts()

        st_test, test_obj, _ = native_api_json(
            monarr_port,
            "POST",
            "/api/v1/indexers/provider-b/test",
            auth_token,
            leak_secrets,
            op="native_test_provider_b_proxy_outage",
            expected=(200, 502, 503),
        )
        assert st_test != 200 or (isinstance(test_obj, dict) and test_obj.get("ok") is False)

        prowlarr_json(
            monarr_port,
            "GET",
            f"/prowlarr/api/v1/search?indexerIds={prowlarr_ids['provider-b']}&q=Example",
            auth_token,
            leak_secrets,
            op="prowlarr_search_provider_b_proxy_outage",
            expected=(502, 503),
        )

        torznab_raw(
            monarr_port,
            "/torznab/provider-b/api?t=search&q=Example",
            leak_secrets,
            op="torznab_search_provider_b_proxy_outage",
            torznab_key=torznab_key_v2,
            expected=(502, 503),
        )

        b_api_after, b_dl_after = provider_b.counts()
        assert b_api_after == b_api_before, (
            f"expected 0 direct API hits on proxy outage, got {b_api_after - b_api_before}"
        )
        assert b_dl_after == b_dl_before, (
            f"expected 0 direct download hits on proxy outage, got {b_dl_after - b_dl_before}"
        )

        # Unproxied provider-a continues to serve normally (observed direct requests increment).
        a_caps_before, a_api_healthy_before = provider_a.probe_state()[:2]
        _, pa_test_obj, _ = native_api_json(
            monarr_port,
            "POST",
            "/api/v1/indexers/provider-a/test",
            auth_token,
            leak_secrets,
            op="native_test_provider_a_healthy",
            expected=(200,),
        )
        assert isinstance(pa_test_obj, dict) and pa_test_obj.get("ok") is True

        _, pa_ok_bytes, _ = torznab_raw(
            monarr_port,
            "/torznab/provider-a/api?t=search&q=Example",
            leak_secrets,
            op="torznab_search_provider_a_healthy",
            torznab_key=torznab_key_v2,
            expected=(200,),
        )
        assert len(extract_torznab_items(pa_ok_bytes)) == 2
        a_caps_after, a_api_healthy_after = provider_a.probe_state()[:2]
        assert a_caps_after == a_caps_before + 1 and a_api_healthy_after == a_api_healthy_before + 1
        fleet.assert_all_silent("mandatory_proxy_outage")
        print("PASS mandatory_proxy_outage_zero_direct_hits", flush=True)

        # 7. Authenticated disposable Prowlarr-compat CRUD trial for Torznab/Newznab
        verify_prowlarr_indexer_crud(
            monarr_port,
            auth_token,
            torznab_key_v2,
            leak_secrets,
            servers,
        )
        fleet.assert_all_silent("prowlarr_crud")

        vb.stop_monarr(proc, active_children)
        fleet.assert_all_silent("final_shutdown")
        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
        print("PASS all_indexer_scope_checks", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        for srv in servers:
            try:
                srv.close()
            except Exception:
                pass
        if dead_proxy_sock is not None:
            try:
                dead_proxy_sock.close()
            except OSError:
                pass
        vb.cleanup_tempdir(root)


def run_self_test():
    """Offline stdlib self-test for SilentPredecessorFleet, config generation, and leak checks."""
    fleet = SilentPredecessorFleet()
    try:
        fleet.assert_all_silent("initial")
        assert len(fleet.guarded_endpoints()) == len(SilentPredecessorFleet.PREDECESSORS)

        # Simulated unauthorized probe to a silent predecessor must be recorded and trip assert_silent.
        sonarr_rec = fleet.recorders["sonarr"]
        status, _, _ = vb.raw_http(sonarr_rec.port, "POST", "/api/v3/indexer?apikey=secret-token")
        assert status == 500
        assert sonarr_rec.hit_count() == 1
        try:
            fleet.assert_all_silent("after_probe")
        except AssertionError:
            pass
        else:
            raise AssertionError("expected assert_all_silent to fail after simulated predecessor hit")

        # Non-probed recorders stay silent.
        for name, rec in fleet.recorders.items():
            if name != "sonarr":
                rec.assert_silent("unprobed")

        entries, keys = build_retired_arr_sync_entries(fleet)
        assert len(entries) == 3 and len(keys) == 3
        with tempfile.TemporaryDirectory(prefix="monarr-scope-selftest-") as tmp:
            root = Path(tmp)
            srv_a = SyntheticNewznabServer("provider-a", "ka")
            srv_b = SyntheticNewznabServer("provider-b", "kb")
            try:
                cfg = write_indexer_config(
                    root,
                    18080,
                    "tok",
                    "tz",
                    root / "data" / "monarr.db",
                    srv_a,
                    srv_b,
                    proxy_b_port=19090,
                    retired_arr_sync=entries,
                )
                text = cfg.read_text(encoding="utf-8")
                assert text.count("[[arr_sync]]") == 3
                assert 'kind="prowlarr"' in text and 'kind="sonarr"' in text and 'kind="radarr"' in text
                assert 'proxy_url="http://127.0.0.1:19090"' in text
            finally:
                srv_a.close()
                srv_b.close()
    finally:
        fleet.close()
    print("PASS indexer_scope_self_test", flush=True)


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Verify Monarr indexer scope, pagination, proxy isolation, and silent predecessors."
    )
    parser.add_argument(
        "--binary",
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--newznab",
        action="store_true",
        default=False,
        help="Also verify Prowlarr v1 /indexer/categories and /indexer/{id}/newznab.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        default=False,
        help="Run offline stdlib unit checks without booting monarr.",
    )
    args = parser.parse_args(argv)
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    return args


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    os.umask(0o077)
    if args.self_test:
        run_self_test()
        return 0
    binary = vb.validate_environment(args.binary)
    verify_indexer_scope(binary, newznab=args.newznab)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
