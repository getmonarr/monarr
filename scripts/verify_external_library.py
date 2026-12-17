#!/usr/bin/env python3
"""Focused stdlib CLI verification for `monarr external-library` against loopback Jellyfin/Emby stubs."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import http.server
import json
import os
from pathlib import Path
import socketserver
import subprocess
import sys
import tempfile
import threading
import urllib.parse

COMMAND_TIMEOUT_SECS = 20

JF_TOKEN = "synthetic-jf-token-0123456789abcdef"
EMBY_TOKEN = "synthetic-emby-token-fedcba9876543210"
TEST_WEB_TOKEN = "pilot-web-token-0123456789abcdef"
TEST_INDEXER_KEY = "pilot-torznab-key-0123456789"
TEST_USERNAME = "pilot-user"
TEST_CATEGORY = "tv-pilot"
TEST_INSTANCE = "pilot-qbit"

FORBIDDEN_OUTPUT_MARKERS = (
    JF_TOKEN,
    EMBY_TOKEN,
    TEST_WEB_TOKEN,
    TEST_INDEXER_KEY,
    "Set-Cookie",
    "Cookie:",
    "SID=",
    "X-Emby-Token",
    "MediaBrowser",
)


@dataclass
class Sandbox:
    root: Path
    data_dir: Path
    downloads_dir: Path
    staging_dir: Path
    tv_dir: Path
    home_dir: Path
    config_path: Path


class _ThreadingHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class FakeMediaServer:
    """Trusted loopback Jellyfin/Emby stub recording request metadata in memory."""

    def __init__(self, server_id: str, path_prefix: str = "") -> None:
        self._lock = threading.Lock()
        self._server_id = server_id
        self._path_prefix = path_prefix.rstrip("/")
        self._pages: dict[int, tuple[int, dict[str, object]]] = {}
        self._refresh_statuses: list[int] = []
        self._requests: list[dict[str, object]] = []
        stub = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: object) -> None:
                return

            def _send_json(self, status: int, payload: dict[str, object] | None) -> None:
                body = b"" if payload is None else json.dumps(payload).encode("utf-8")
                self.send_response(status)
                if payload is not None:
                    self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                if body:
                    self.wfile.write(body)

            def _strip_prefix(self, raw_path: str) -> str | None:
                prefix = stub._path_prefix
                if not prefix:
                    return raw_path
                if raw_path == prefix:
                    return "/"
                if raw_path.startswith(prefix + "/"):
                    return raw_path[len(prefix) :]
                return None

            def _record(self, method: str, raw_path: str, query: dict[str, str]) -> None:
                with stub._lock:
                    stub._requests.append(
                        {
                            "method": method,
                            "path": raw_path,
                            "query": query,
                            "authorization": self.headers.get("Authorization"),
                            "emby_token": self.headers.get("X-Emby-Token"),
                            "cookie": self.headers.get("Cookie"),
                        }
                    )

            def _parse_url(self) -> tuple[str, dict[str, str]]:
                parsed = urllib.parse.urlsplit(self.path)
                raw_qs = urllib.parse.parse_qs(parsed.query, keep_blank_values=True)
                query = {k: v[0] if v else "" for k, v in raw_qs.items()}
                return parsed.path, query

            def _serve_items(self, query: dict[str, str]) -> None:
                try:
                    start = int(query.get("StartIndex", "0"))
                except ValueError:
                    start = 0
                with stub._lock:
                    page = stub._pages.get(start)
                if page is None:
                    self._send_json(
                        200,
                        {"Items": [], "TotalRecordCount": 0, "StartIndex": start},
                    )
                    return
                status, payload = page
                self._send_json(status, payload)

            def do_GET(self) -> None:
                raw_path, query = self._parse_url()
                self._record("GET", raw_path, query)
                rel = self._strip_prefix(raw_path)
                if rel is None:
                    self._send_json(404, {"error": "unexpected prefix"})
                    return
                if rel == "/System/Info/Public":
                    with stub._lock:
                        sid = stub._server_id
                    self._send_json(200, {"Id": sid})
                    return
                if rel == "/Items":
                    self._serve_items(query)
                    return
                parts = [p for p in rel.split("/") if p]
                if len(parts) == 3 and parts[0] == "Users" and parts[2] == "Items":
                    self._serve_items(query)
                    return
                self._send_json(404, {"error": "not found"})

            def do_POST(self) -> None:
                raw_path, query = self._parse_url()
                self._record("POST", raw_path, query)
                rel = self._strip_prefix(raw_path)
                if rel is None:
                    self._send_json(404, {"error": "unexpected prefix"})
                    return
                parts = [p for p in rel.split("/") if p]
                if len(parts) == 3 and parts[0] == "Items" and parts[2] == "Refresh":
                    with stub._lock:
                        status = (
                            stub._refresh_statuses.pop(0)
                            if stub._refresh_statuses
                            else 204
                        )
                    self._send_json(status, None if status == 204 else {"status": status})
                    return
                self._send_json(404, {"error": "not found"})

            def do_PUT(self) -> None:
                raw_path, query = self._parse_url()
                self._record("PUT", raw_path, query)
                self._send_json(404, {"error": "not found"})

            def do_DELETE(self) -> None:
                raw_path, query = self._parse_url()
                self._record("DELETE", raw_path, query)
                self._send_json(404, {"error": "not found"})

        self._server = _ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    @property
    def port(self) -> int:
        return int(self._server.server_address[1])

    @property
    def origin(self) -> str:
        return f"http://127.0.0.1:{self.port}{self._path_prefix}"

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)

    def set_server_id(self, server_id: str) -> None:
        with self._lock:
            self._server_id = server_id

    def clear_pages(self) -> None:
        with self._lock:
            self._pages.clear()

    def set_page(
        self, start_index: int, total_record_count: int, items: list[dict[str, object]]
    ) -> None:
        with self._lock:
            self._pages[start_index] = (
                200,
                {
                    "Items": items,
                    "TotalRecordCount": total_record_count,
                    "StartIndex": start_index,
                },
            )

    def set_page_error(self, start_index: int, status: int) -> None:
        with self._lock:
            self._pages[start_index] = (status, {"error": "injected"})

    def push_refresh_status(self, status: int) -> None:
        with self._lock:
            self._refresh_statuses.append(status)

    def reset_requests(self) -> None:
        with self._lock:
            self._requests.clear()

    def snapshot_requests(self) -> list[dict[str, object]]:
        with self._lock:
            return list(self._requests)


def make_item(
    item_id: str,
    server_id: str,
    source_id: str,
    user_data: dict[str, object] | None = None,
) -> dict[str, object]:
    item: dict[str, object] = {
        "Id": item_id,
        "ServerId": server_id,
        "MediaSources": [{"Id": source_id}],
    }
    if user_data is not None:
        item["UserData"] = user_data
    return item


def build_private_config(sandbox: Sandbox) -> str:
    """Build a disposable private Monarr config aligned with scripts/verify_tv_check.py."""
    return f"""[general]
data_dir = {json.dumps(str(sandbox.data_dir))}
db_path = {json.dumps(str(sandbox.data_dir / "app.db"))}
log_level = "info"

[modules]
indexers = true
bt_external = true
usenet = false
media_tv = true
media_movies = false
web = true
mcp = false
plex = false
guardian = false
crossseed = false

[web]
bind_addr = "127.0.0.1:8787"
auth_token = {json.dumps(TEST_WEB_TOKEN)}
auth_bypass_local_lan = false
enable_sonarr_compat = false
enable_radarr_compat = false
enable_torznab_proxy = false
enable_mcp_http = false

[storage]
download_roots = [{json.dumps(str(sandbox.downloads_dir))}]
media_roots = [{json.dumps(str(sandbox.tv_dir))}]
staging_dir = {json.dumps(str(sandbox.staging_dir))}
import_mode = "hardlink_or_copy"
delete_policy = "safe_hardlink"

[media]
tv_root = {json.dumps(str(sandbox.tv_dir))}
tv_download_category = {json.dumps(TEST_CATEGORY)}
auto_import_on_complete = true
tv_automation_enabled = false
tv_automation_dry_run = true

[clients]
default_backend = "qbittorrent"
sync_interval_secs = 5

[clients.qbittorrent]
id = {json.dumps(TEST_INSTANCE)}
mode = "external"
url = "http://127.0.0.1:8080"
username = {json.dumps(TEST_USERNAME)}
read_only = true
allowed_write_categories = [{json.dumps(TEST_CATEGORY)}]
tuner_enabled = false

[[indexers]]
id = "pilot-torznab"
name = "Pilot Torznab"
kind = "torznab"
url = "http://127.0.0.1:9117/api"
api_key = {json.dumps(TEST_INDEXER_KEY)}
"""


def write_private_config(path: Path, content: str) -> None:
    path.write_text(content, encoding="utf-8")
    os.chmod(path, 0o600)


def run_monarr(
    binary: Path,
    sandbox: Sandbox,
    args: list[str],
    stdin_data: str | None = None,
) -> subprocess.CompletedProcess[str]:
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(sandbox.home_dir),
        "TMPDIR": str(sandbox.root),
    }
    cmd = [str(binary), "-c", str(sandbox.config_path), *args]
    return subprocess.run(
        cmd,
        input=stdin_data,
        text=True,
        capture_output=True,
        env=env,
        timeout=COMMAND_TIMEOUT_SECS,
        check=False,
    )


def assert_no_leakage(output: str, label: str) -> None:
    for marker in FORBIDDEN_OUTPUT_MARKERS:
        assert marker not in output, f"{label}: leaked sensitive marker {marker!r}"


def parse_snapshot_json(stdout: str, label: str) -> dict[str, object]:
    data = json.loads(stdout)
    assert isinstance(data, dict), f"{label}: expected JSON object, got {type(data).__name__}"
    assert isinstance(data.get("complete"), bool), f"{label}: missing/invalid 'complete' bool"
    gen = data.get("generation")
    assert isinstance(gen, int) and not isinstance(gen, bool), f"{label}: missing/invalid 'generation' int"
    count = data.get("item_count")
    assert isinstance(count, int) and not isinstance(count, bool), f"{label}: missing/invalid 'item_count' int"
    for field in ("observed_count", "played_count"):
        val = data.get(field)
        assert val is None or (isinstance(val, int) and not isinstance(val, bool)), (
            f"{label}: invalid {field!r}: {val!r}"
        )
    return data


def parse_json_dict(stdout: str, label: str) -> dict[str, object]:
    data = json.loads(stdout)
    assert isinstance(data, dict), f"{label}: expected JSON object, got {type(data).__name__}"
    return data


def assert_server_auth_isolation(
    reqs: list[dict[str, object]],
    provider: str,
    expected_token: str,
    forbidden_token: str,
    label: str,
) -> None:
    for req in reqs:
        assert req["cookie"] is None, f"{label}: unexpected Cookie header sent"
        path = str(req["path"])
        auth = req["authorization"]
        emby_tok = req["emby_token"]
        if path.endswith("/System/Info/Public"):
            assert auth is None, f"{label}: public info must not receive Authorization"
            assert emby_tok is None, f"{label}: public info must not receive X-Emby-Token"
            continue

        if provider == "jellyfin":
            assert emby_tok is None, f"{label}: Jellyfin must not send X-Emby-Token"
            assert isinstance(auth, str) and f'Token="{expected_token}"' in auth, (
                f"{label}: Jellyfin request missing expected Authorization token"
            )
            assert forbidden_token not in auth, f"{label}: foreign token leaked to Jellyfin"
        elif provider == "emby":
            assert auth is None, f"{label}: Emby must not send Authorization"
            assert emby_tok == expected_token, f"{label}: Emby request missing expected X-Emby-Token"
            assert forbidden_token not in emby_tok, f"{label}: foreign token leaked to Emby"

        if req["method"] == "POST" and path.endswith("/Refresh"):
            query = req["query"]
            assert isinstance(query, dict)
            for key in query:
                assert not key.startswith("ReplaceAll"), f"{label}: unsafe query param {key}"
                assert key != "Recursive", f"{label}: unsafe Recursive query param"


def init_db_via_cli(binary: Path, sandbox: Sandbox) -> None:
    proc = run_monarr(binary, sandbox, ["check"])
    assert proc.returncode == 0, f"init_db_via_cli failed ({proc.returncode}): {proc.stderr}"
    assert_no_leakage(proc.stdout + proc.stderr, "init_db_via_cli")
    assert (sandbox.data_dir / "app.db").is_file(), "expected monarr check to initialize app.db"


def test_two_servers_same_item_distinct_snapshots_and_offline_read(
    binary: Path,
    sandbox: Sandbox,
    jf_srv: FakeMediaServer,
    emby_srv: FakeMediaServer,
) -> None:
    jf_srv.reset_requests()
    emby_srv.reset_requests()
    jf_srv.clear_pages()
    emby_srv.clear_pages()

    jf_srv.set_page(
        0,
        2,
        [
            make_item("shared-item", "jf-srv-1", "jf-src-1"),
            make_item("jf-extra", "jf-srv-1", "jf-src-2"),
        ],
    )
    emby_srv.set_page(
        0,
        1,
        [make_item("shared-item", "emby-srv-1", "emby-src-1")],
    )

    jf_scan = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "jellyfin",
            "--server",
            "jf-srv-1",
            "--library",
            "lib-1",
            "--viewer",
            "viewer-1",
            "--origin",
            jf_srv.origin,
            "--token-stdin",
        ],
        stdin_data=f"{JF_TOKEN}\n",
    )
    assert jf_scan.returncode == 0, f"jf scan failed: {jf_scan.stderr}"
    assert_no_leakage(jf_scan.stdout + jf_scan.stderr, "jf_scan")
    jf_data = parse_snapshot_json(jf_scan.stdout, "jf_scan")
    assert jf_data["complete"] is True
    assert jf_data["generation"] >= 1
    assert jf_data["item_count"] == 2

    emby_scan = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "emby",
            "--server",
            "emby-srv-1",
            "--library",
            "lib-1",
            "--viewer",
            "viewer-1",
            "--origin",
            emby_srv.origin,
            "--token-stdin",
        ],
        stdin_data=f"{EMBY_TOKEN}\n",
    )
    assert emby_scan.returncode == 0, f"emby scan failed: {emby_scan.stderr}"
    assert_no_leakage(emby_scan.stdout + emby_scan.stderr, "emby_scan")
    emby_data = parse_snapshot_json(emby_scan.stdout, "emby_scan")
    assert emby_data["complete"] is True
    assert emby_data["generation"] >= 1
    assert emby_data["item_count"] == 1

    assert_server_auth_isolation(
        jf_srv.snapshot_requests(), "jellyfin", JF_TOKEN, EMBY_TOKEN, "jf_scan"
    )
    assert_server_auth_isolation(
        emby_srv.snapshot_requests(), "emby", EMBY_TOKEN, JF_TOKEN, "emby_scan"
    )

    # Offline snapshot reads must succeed with zero HTTP requests.
    jf_srv.reset_requests()
    emby_srv.reset_requests()

    jf_off = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "jellyfin",
            "--server",
            "jf-srv-1",
            "--library",
            "lib-1",
            "--viewer",
            "viewer-1",
        ],
    )
    assert jf_off.returncode == 0, f"jf offline snapshot failed: {jf_off.stderr}"
    assert_no_leakage(jf_off.stdout + jf_off.stderr, "jf_offline")
    jf_off_data = parse_snapshot_json(jf_off.stdout, "jf_offline")
    assert jf_off_data["complete"] is True
    assert jf_off_data["generation"] == jf_data["generation"]
    assert jf_off_data["item_count"] == 2

    emby_off = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "emby",
            "--server",
            "emby-srv-1",
            "--library",
            "lib-1",
            "--viewer",
            "viewer-1",
        ],
    )
    assert emby_off.returncode == 0, f"emby offline snapshot failed: {emby_off.stderr}"
    assert_no_leakage(emby_off.stdout + emby_off.stderr, "emby_offline")
    emby_off_data = parse_snapshot_json(emby_off.stdout, "emby_offline")
    assert emby_off_data["complete"] is True
    assert emby_off_data["generation"] == emby_data["generation"]
    assert emby_off_data["item_count"] == 1

    assert jf_srv.snapshot_requests() == [], "offline read hit Jellyfin server"
    assert emby_srv.snapshot_requests() == [], "offline read hit Emby server"


def test_incomplete_page_marks_stale(
    binary: Path,
    sandbox: Sandbox,
    emby_srv: FakeMediaServer,
) -> None:
    emby_srv.reset_requests()
    emby_srv.clear_pages()

    page0 = [make_item(f"v1-item-{i}", "emby-srv-1", f"v1-src-{i}") for i in range(100)]
    page1 = [make_item(f"v1-item-{i}", "emby-srv-1", f"v1-src-{i}") for i in range(100, 150)]
    emby_srv.set_page(0, 150, page0)
    emby_srv.set_page(100, 150, page1)

    first = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "emby",
            "--server",
            "emby-srv-1",
            "--library",
            "lib-paged",
            "--viewer",
            "viewer-paged",
            "--origin",
            emby_srv.origin,
            "--token-stdin",
        ],
        stdin_data=f"{EMBY_TOKEN}\n",
    )
    assert first.returncode == 0, f"paged initial scan failed: {first.stderr}"
    assert_no_leakage(first.stdout + first.stderr, "paged_initial")
    first_data = parse_snapshot_json(first.stdout, "paged_initial")
    assert first_data["complete"] is True
    assert first_data["item_count"] == 150

    # Fail final page on rescan; prior 150 items must be retained but marked stale.
    emby_srv.set_page_error(100, 500)
    failed = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "emby",
            "--server",
            "emby-srv-1",
            "--library",
            "lib-paged",
            "--viewer",
            "viewer-paged",
            "--origin",
            emby_srv.origin,
            "--token-stdin",
        ],
        stdin_data=f"{EMBY_TOKEN}\n",
    )
    assert failed.returncode != 0, "expected incomplete paged scan to fail"
    assert_no_leakage(failed.stdout + failed.stderr, "paged_failed")

    stale = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "emby",
            "--server",
            "emby-srv-1",
            "--library",
            "lib-paged",
            "--viewer",
            "viewer-paged",
        ],
    )
    assert stale.returncode == 0, f"stale snapshot read failed: {stale.stderr}"
    assert_no_leakage(stale.stdout + stale.stderr, "paged_stale")
    stale_data = parse_snapshot_json(stale.stdout, "paged_stale")
    assert stale_data["complete"] is False
    assert stale_data["item_count"] == 150
    assert stale_data["generation"] > first_data["generation"]


def test_wrong_server_holds(
    binary: Path,
    sandbox: Sandbox,
    jf_srv: FakeMediaServer,
) -> None:
    jf_srv.reset_requests()
    jf_srv.clear_pages()
    jf_srv.set_server_id("jf-srv-1")
    jf_srv.set_page(0, 1, [make_item("pin-item", "jf-srv-1", "pin-src")])

    try:
        seed = run_monarr(
            binary,
            sandbox,
            [
                "external-library",
                "scan",
                "--provider",
                "jellyfin",
                "--server",
                "jf-srv-1",
                "--library",
                "lib-pin",
                "--viewer",
                "viewer-pin",
                "--origin",
                jf_srv.origin,
                "--token-stdin",
            ],
            stdin_data=f"{JF_TOKEN}\n",
        )
        assert seed.returncode == 0, f"seed scan failed: {seed.stderr}"
        assert_no_leakage(seed.stdout + seed.stderr, "wrong_server_seed")

        # Server identity changes before rescan -> must fail and mark snapshot stale.
        jf_srv.set_server_id("jf-srv-wrong")
        bad_scan = run_monarr(
            binary,
            sandbox,
            [
                "external-library",
                "scan",
                "--provider",
                "jellyfin",
                "--server",
                "jf-srv-1",
                "--library",
                "lib-pin",
                "--viewer",
                "viewer-pin",
                "--origin",
                jf_srv.origin,
                "--token-stdin",
            ],
            stdin_data=f"{JF_TOKEN}\n",
        )
        assert bad_scan.returncode != 0, "expected wrong server scan to fail"
        assert_no_leakage(bad_scan.stdout + bad_scan.stderr, "wrong_server_scan")

        snap = run_monarr(
            binary,
            sandbox,
            [
                "external-library",
                "snapshot",
                "--provider",
                "jellyfin",
                "--server",
                "jf-srv-1",
                "--library",
                "lib-pin",
                "--viewer",
                "viewer-pin",
            ],
        )
        assert snap.returncode == 0
        snap_data = parse_snapshot_json(snap.stdout, "wrong_server_snap")
        assert snap_data["complete"] is False
        assert snap_data["item_count"] == 1

        # Restore complete snapshot on a fresh scope, then change server ID before refresh.
        jf_srv.set_server_id("jf-srv-1")
        seed_ref = run_monarr(
            binary,
            sandbox,
            [
                "external-library",
                "scan",
                "--provider",
                "jellyfin",
                "--server",
                "jf-srv-1",
                "--library",
                "lib-pin-ref",
                "--viewer",
                "viewer-pin",
                "--origin",
                jf_srv.origin,
                "--token-stdin",
            ],
            stdin_data=f"{JF_TOKEN}\n",
        )
        assert seed_ref.returncode == 0, f"seed_ref scan failed: {seed_ref.stderr}"

        jf_srv.reset_requests()
        jf_srv.set_server_id("jf-srv-wrong")
        bad_refresh = run_monarr(
            binary,
            sandbox,
            [
                "external-library",
                "refresh",
                "--provider",
                "jellyfin",
                "--server",
                "jf-srv-1",
                "--library",
                "lib-pin-ref",
                "--viewer",
                "viewer-pin",
                "--origin",
                jf_srv.origin,
                "--token-stdin",
                "--allow-refresh",
                "--item",
                "pin-item",
                "--source",
                "pin-src",
                "--revision",
                "rev-wrong-srv",
            ],
            stdin_data=f"{JF_TOKEN}\n",
        )
        assert bad_refresh.returncode != 0, "expected wrong server refresh to fail"
        assert_no_leakage(bad_refresh.stdout + bad_refresh.stderr, "wrong_server_refresh")
        posts = [r for r in jf_srv.snapshot_requests() if r["method"] == "POST"]
        assert posts == [], f"expected zero POSTs on wrong server, got {posts}"
    finally:
        jf_srv.set_server_id("jf-srv-1")


def test_opt_out_no_refresh(
    binary: Path,
    sandbox: Sandbox,
    emby_srv: FakeMediaServer,
) -> None:
    emby_srv.reset_requests()
    emby_srv.clear_pages()
    emby_srv.set_page(0, 1, [make_item("item-optout", "emby-srv-1", "src-optout")])

    seed = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "emby",
            "--server",
            "emby-srv-1",
            "--library",
            "lib-optout",
            "--viewer",
            "viewer-optout",
            "--origin",
            emby_srv.origin,
            "--token-stdin",
        ],
        stdin_data=f"{EMBY_TOKEN}\n",
    )
    assert seed.returncode == 0, f"opt-out seed scan failed: {seed.stderr}"

    emby_srv.reset_requests()
    denied = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "refresh",
            "--provider",
            "emby",
            "--server",
            "emby-srv-1",
            "--library",
            "lib-optout",
            "--viewer",
            "viewer-optout",
            "--origin",
            emby_srv.origin,
            "--token-stdin",
            "--item",
            "item-optout",
            "--source",
            "src-optout",
            "--revision",
            "rev-optout-1",
        ],
        stdin_data=f"{EMBY_TOKEN}\n",
    )
    assert denied.returncode != 0, "expected refresh without --allow-refresh to be denied"
    assert_no_leakage(denied.stdout + denied.stderr, "opt_out_no_refresh")
    posts = [r for r in emby_srv.snapshot_requests() if r["method"] == "POST"]
    assert posts == [], f"expected zero POSTs when opted out, got {posts}"


def test_opt_in_exactly_one_despite_duplicate(
    binary: Path,
    sandbox: Sandbox,
    jf_srv: FakeMediaServer,
) -> None:
    jf_srv.reset_requests()
    jf_srv.clear_pages()
    jf_srv.set_page(0, 1, [make_item("item-optin", "jf-srv-1", "src-optin")])

    seed = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "jellyfin",
            "--server",
            "jf-srv-1",
            "--library",
            "lib-optin",
            "--viewer",
            "viewer-optin",
            "--origin",
            jf_srv.origin,
            "--token-stdin",
        ],
        stdin_data=f"{JF_TOKEN}\n",
    )
    assert seed.returncode == 0, f"opt-in seed scan failed: {seed.stderr}"

    jf_srv.reset_requests()
    jf_srv.push_refresh_status(204)
    refresh_args = [
        "external-library",
        "refresh",
        "--provider",
        "jellyfin",
        "--server",
        "jf-srv-1",
        "--library",
        "lib-optin",
        "--viewer",
        "viewer-optin",
        "--origin",
        jf_srv.origin,
        "--token-stdin",
        "--allow-refresh",
        "--item",
        "item-optin",
        "--source",
        "src-optin",
        "--revision",
        "rev-dup-1",
    ]

    first = run_monarr(binary, sandbox, refresh_args, stdin_data=f"{JF_TOKEN}\n")
    assert first.returncode == 0, f"first opt-in refresh failed: {first.stderr}"
    assert_no_leakage(first.stdout + first.stderr, "opt_in_first")
    parse_json_dict(first.stdout, "opt_in_first")

    dup = run_monarr(binary, sandbox, refresh_args, stdin_data=f"{JF_TOKEN}\n")
    assert dup.returncode == 0, f"duplicate opt-in refresh failed: {dup.stderr}"
    assert_no_leakage(dup.stdout + dup.stderr, "opt_in_dup")
    parse_json_dict(dup.stdout, "opt_in_dup")

    reqs = jf_srv.snapshot_requests()
    assert_server_auth_isolation(reqs, "jellyfin", JF_TOKEN, EMBY_TOKEN, "opt_in_dup")
    posts = [r for r in reqs if r["method"] == "POST"]
    assert len(posts) == 1, f"expected exactly 1 POST despite duplicate, got {len(posts)}"
    assert posts[0]["path"] == "/Items/item-optin/Refresh"


def test_lost_response_refresh_held_on_replay(
    binary: Path,
    sandbox: Sandbox,
    jf_srv: FakeMediaServer,
) -> None:
    jf_srv.reset_requests()
    jf_srv.push_refresh_status(500)
    lost_args = [
        "external-library",
        "refresh",
        "--provider",
        "jellyfin",
        "--server",
        "jf-srv-1",
        "--library",
        "lib-optin",
        "--viewer",
        "viewer-optin",
        "--origin",
        jf_srv.origin,
        "--token-stdin",
        "--allow-refresh",
        "--item",
        "item-optin",
        "--source",
        "src-optin",
        "--revision",
        "rev-lost-1",
    ]

    first = run_monarr(binary, sandbox, lost_args, stdin_data=f"{JF_TOKEN}\n")
    assert first.returncode != 0, "expected lost-response (HTTP 500) refresh to fail"
    assert_no_leakage(first.stdout + first.stderr, "lost_response_first")

    replay = run_monarr(binary, sandbox, lost_args, stdin_data=f"{JF_TOKEN}\n")
    assert replay.returncode == 0, f"lost-response replay failed: {replay.stderr}"
    assert_no_leakage(replay.stdout + replay.stderr, "lost_response_replay")
    parse_json_dict(replay.stdout, "lost_response_replay")

    posts = [r for r in jf_srv.snapshot_requests() if r["method"] == "POST"]
    assert len(posts) == 1, f"expected exactly 1 POST across lost-response replay, got {len(posts)}"


def assert_no_watch_state_leakage(
    output: str,
    extra_markers: tuple[str, ...],
    label: str,
) -> None:
    assert_no_leakage(output, label)
    for marker in (
        "PlaybackPositionTicks",
        "position_ticks",
        "PlayCount",
        "play_count",
        "LastPlayedDate",
        "last_played_at",
        "UserData",
        '"observed"',
        *extra_markers,
    ):
        assert marker not in output, f"{label}: leaked watch-state marker {marker!r}"


def test_watch_state_opt_out_and_missing_yield_null(
    binary: Path,
    sandbox: Sandbox,
    jf_srv: FakeMediaServer,
) -> None:
    jf_srv.reset_requests()
    jf_srv.clear_pages()
    jf_srv.set_page(
        0,
        1,
        [
            make_item(
                "watch-optout-item",
                "jf-srv-1",
                "watch-optout-src",
                user_data={
                    "Played": True,
                    "PlayCount": 42,
                    "PlaybackPositionTicks": 987654321,
                    "LastPlayedDate": "2026-01-15T12:34:56.0000000Z",
                },
            )
        ],
    )

    # Opted out (no --include-watch-state): server UserData must not populate counts.
    opt_out = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "jellyfin",
            "--server",
            "jf-srv-1",
            "--library",
            "lib-watch-optout",
            "--viewer",
            "viewer-watch-optout",
            "--origin",
            jf_srv.origin,
            "--token-stdin",
        ],
        stdin_data=f"{JF_TOKEN}\n",
    )
    assert opt_out.returncode == 0, f"watch opt-out scan failed: {opt_out.stderr}"
    assert_no_watch_state_leakage(
        opt_out.stdout + opt_out.stderr,
        ("watch-optout-item", "watch-optout-src", "viewer-watch-optout", "987654321", "42"),
        "watch_opt_out_scan",
    )
    opt_out_data = parse_snapshot_json(opt_out.stdout, "watch_opt_out_scan")
    assert opt_out_data["complete"] is True
    assert opt_out_data["item_count"] == 1
    assert opt_out_data.get("observed_count") is None
    assert opt_out_data.get("played_count") is None

    opt_out_snap = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "jellyfin",
            "--server",
            "jf-srv-1",
            "--library",
            "lib-watch-optout",
            "--viewer",
            "viewer-watch-optout",
        ],
    )
    assert opt_out_snap.returncode == 0, f"watch opt-out snapshot failed: {opt_out_snap.stderr}"
    opt_out_snap_data = parse_snapshot_json(opt_out_snap.stdout, "watch_opt_out_snap")
    assert opt_out_snap_data.get("observed_count") is None
    assert opt_out_snap_data.get("played_count") is None

    # Opted in (--include-watch-state) but server omits UserData: counts remain null.
    jf_srv.clear_pages()
    jf_srv.set_page(0, 1, [make_item("watch-missing-item", "jf-srv-1", "watch-missing-src")])
    missing = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "jellyfin",
            "--server",
            "jf-srv-1",
            "--library",
            "lib-watch-missing",
            "--viewer",
            "viewer-watch-missing",
            "--origin",
            jf_srv.origin,
            "--token-stdin",
            "--include-watch-state",
        ],
        stdin_data=f"{JF_TOKEN}\n",
    )
    assert missing.returncode == 0, f"watch missing-data scan failed: {missing.stderr}"
    assert_no_watch_state_leakage(
        missing.stdout + missing.stderr,
        ("watch-missing-item", "watch-missing-src", "viewer-watch-missing"),
        "watch_missing_scan",
    )
    missing_data = parse_snapshot_json(missing.stdout, "watch_missing_scan")
    assert missing_data["complete"] is True
    assert missing_data["item_count"] == 1
    assert missing_data.get("observed_count") is None
    assert missing_data.get("played_count") is None


def test_watch_state_scoped_viewers_and_servers_offline(
    binary: Path,
    sandbox: Sandbox,
    jf_srv: FakeMediaServer,
    emby_srv: FakeMediaServer,
) -> None:
    forbidden = (
        "shared-watch-item",
        "jf-watch-extra",
        "emby-watch-extra",
        "watch-src-a",
        "watch-src-b",
        "watch-src-emby",
        "viewer-watch-a",
        "viewer-watch-b",
        "jf-srv-1",
        "emby-srv-1",
        "lib-watch-shared",
        "987654321",
        "123450000",
        "42",
        "77",
    )

    # Viewer A on Jellyfin: 2 items observed, 1 played.
    jf_srv.reset_requests()
    jf_srv.clear_pages()
    jf_srv.set_page(
        0,
        2,
        [
            make_item(
                "shared-watch-item",
                "jf-srv-1",
                "watch-src-a",
                user_data={
                    "Played": True,
                    "PlayCount": 42,
                    "PlaybackPositionTicks": 0,
                    "LastPlayedDate": "2026-01-15T12:34:56.0000000Z",
                },
            ),
            make_item(
                "jf-watch-extra",
                "jf-srv-1",
                "watch-src-a-2",
                user_data={
                    "Played": False,
                    "PlayCount": 0,
                    "PlaybackPositionTicks": 987654321,
                },
            ),
        ],
    )
    jf_a = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "jellyfin",
            "--server",
            "jf-srv-1",
            "--library",
            "lib-watch-shared",
            "--viewer",
            "viewer-watch-a",
            "--origin",
            jf_srv.origin,
            "--token-stdin",
            "--include-watch-state",
        ],
        stdin_data=f"{JF_TOKEN}\n",
    )
    assert jf_a.returncode == 0, f"jf viewer-a watch scan failed: {jf_a.stderr}"
    assert_no_watch_state_leakage(jf_a.stdout + jf_a.stderr, forbidden, "jf_watch_a")
    jf_a_data = parse_snapshot_json(jf_a.stdout, "jf_watch_a")
    assert jf_a_data["complete"] is True
    assert jf_a_data["item_count"] == 2
    assert jf_a_data.get("observed_count") == 2
    assert jf_a_data.get("played_count") == 1

    # Viewer B on the same Jellyfin server & item id: 1 item observed, 0 played.
    jf_srv.clear_pages()
    jf_srv.set_page(
        0,
        1,
        [
            make_item(
                "shared-watch-item",
                "jf-srv-1",
                "watch-src-b",
                user_data={
                    "Played": False,
                    "PlayCount": 0,
                    "PlaybackPositionTicks": 123450000,
                },
            )
        ],
    )
    jf_b = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "jellyfin",
            "--server",
            "jf-srv-1",
            "--library",
            "lib-watch-shared",
            "--viewer",
            "viewer-watch-b",
            "--origin",
            jf_srv.origin,
            "--token-stdin",
            "--include-watch-state",
        ],
        stdin_data=f"{JF_TOKEN}\n",
    )
    assert jf_b.returncode == 0, f"jf viewer-b watch scan failed: {jf_b.stderr}"
    assert_no_watch_state_leakage(jf_b.stdout + jf_b.stderr, forbidden, "jf_watch_b")
    jf_b_data = parse_snapshot_json(jf_b.stdout, "jf_watch_b")
    assert jf_b_data["complete"] is True
    assert jf_b_data["item_count"] == 1
    assert jf_b_data.get("observed_count") == 1
    assert jf_b_data.get("played_count") == 0

    # Viewer A on Emby with same remote item id: 2 items observed, 2 played.
    emby_srv.reset_requests()
    emby_srv.clear_pages()
    emby_srv.set_page(
        0,
        2,
        [
            make_item(
                "shared-watch-item",
                "emby-srv-1",
                "watch-src-emby",
                user_data={"Played": True, "PlayCount": 77},
            ),
            make_item(
                "emby-watch-extra",
                "emby-srv-1",
                "watch-src-emby-2",
                user_data={"Played": True, "PlayCount": 3},
            ),
        ],
    )
    emby_a = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "emby",
            "--server",
            "emby-srv-1",
            "--library",
            "lib-watch-shared",
            "--viewer",
            "viewer-watch-a",
            "--origin",
            emby_srv.origin,
            "--token-stdin",
            "--include-watch-state",
        ],
        stdin_data=f"{EMBY_TOKEN}\n",
    )
    assert emby_a.returncode == 0, f"emby viewer-a watch scan failed: {emby_a.stderr}"
    assert_no_watch_state_leakage(emby_a.stdout + emby_a.stderr, forbidden, "emby_watch_a")
    emby_a_data = parse_snapshot_json(emby_a.stdout, "emby_watch_a")
    assert emby_a_data["complete"] is True
    assert emby_a_data["item_count"] == 2
    assert emby_a_data.get("observed_count") == 2
    assert emby_a_data.get("played_count") == 2

    assert_server_auth_isolation(
        jf_srv.snapshot_requests(), "jellyfin", JF_TOKEN, EMBY_TOKEN, "watch_jf_scan"
    )
    assert_server_auth_isolation(
        emby_srv.snapshot_requests(), "emby", EMBY_TOKEN, JF_TOKEN, "watch_emby_scan"
    )

    # Offline snapshot reads must remain scoped and issue zero HTTP requests.
    jf_srv.reset_requests()
    emby_srv.reset_requests()

    for label, args, expected in (
        (
            "off_jf_a",
            [
                "external-library",
                "snapshot",
                "--provider",
                "jellyfin",
                "--server",
                "jf-srv-1",
                "--library",
                "lib-watch-shared",
                "--viewer",
                "viewer-watch-a",
            ],
            (2, 2, 1),
        ),
        (
            "off_jf_b",
            [
                "external-library",
                "snapshot",
                "--provider",
                "jellyfin",
                "--server",
                "jf-srv-1",
                "--library",
                "lib-watch-shared",
                "--viewer",
                "viewer-watch-b",
            ],
            (1, 1, 0),
        ),
        (
            "off_emby_a",
            [
                "external-library",
                "snapshot",
                "--provider",
                "emby",
                "--server",
                "emby-srv-1",
                "--library",
                "lib-watch-shared",
                "--viewer",
                "viewer-watch-a",
            ],
            (2, 2, 2),
        ),
    ):
        snap = run_monarr(binary, sandbox, args)
        assert snap.returncode == 0, f"{label} failed: {snap.stderr}"
        assert_no_watch_state_leakage(snap.stdout + snap.stderr, forbidden, label)
        snap_data = parse_snapshot_json(snap.stdout, label)
        assert snap_data["complete"] is True
        assert (
            snap_data["item_count"],
            snap_data.get("observed_count"),
            snap_data.get("played_count"),
        ) == expected

    assert jf_srv.snapshot_requests() == [], "offline watch snapshot hit Jellyfin server"
    assert emby_srv.snapshot_requests() == [], "offline watch snapshot hit Emby server"


def test_watch_state_missing_played_yields_null_played_count(
    binary: Path,
    sandbox: Sandbox,
    jf_srv: FakeMediaServer,
) -> None:
    jf_srv.reset_requests()
    jf_srv.clear_pages()
    jf_srv.set_page(
        0,
        2,
        [
            make_item(
                "watch-partial-1",
                "jf-srv-1",
                "watch-partial-src-1",
                user_data={"Played": True, "PlayCount": 1},
            ),
            make_item(
                "watch-partial-2",
                "jf-srv-1",
                "watch-partial-src-2",
                user_data={"PlayCount": 9, "PlaybackPositionTicks": 555666777},
            ),
        ],
    )

    scan = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "jellyfin",
            "--server",
            "jf-srv-1",
            "--library",
            "lib-watch-partial",
            "--viewer",
            "viewer-watch-partial",
            "--origin",
            jf_srv.origin,
            "--token-stdin",
            "--include-watch-state",
        ],
        stdin_data=f"{JF_TOKEN}\n",
    )
    assert scan.returncode == 0, f"missing-played scan failed: {scan.stderr}"
    assert_no_watch_state_leakage(
        scan.stdout + scan.stderr,
        ("watch-partial-1", "watch-partial-2", "viewer-watch-partial", "555666777"),
        "watch_missing_played_scan",
    )
    data = parse_snapshot_json(scan.stdout, "watch_missing_played_scan")
    assert data["complete"] is True
    assert data["item_count"] == 2
    assert data.get("observed_count") == 2
    assert data.get("played_count") is None

    jf_srv.reset_requests()
    snap = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "jellyfin",
            "--server",
            "jf-srv-1",
            "--library",
            "lib-watch-partial",
            "--viewer",
            "viewer-watch-partial",
        ],
    )
    assert snap.returncode == 0, f"missing-played snapshot failed: {snap.stderr}"
    snap_data = parse_snapshot_json(snap.stdout, "watch_missing_played_snap")
    assert snap_data.get("observed_count") == 2
    assert snap_data.get("played_count") is None
    assert jf_srv.snapshot_requests() == [], "offline missing-played snapshot hit server"


def test_watch_state_incomplete_scan_yields_null_counts(
    binary: Path,
    sandbox: Sandbox,
    emby_srv: FakeMediaServer,
) -> None:
    emby_srv.reset_requests()
    emby_srv.clear_pages()

    page0 = [
        make_item(
            f"watch-inc-{i}",
            "emby-srv-1",
            f"watch-inc-src-{i}",
            user_data={"Played": (i % 2 == 0)},
        )
        for i in range(100)
    ]
    page1 = [
        make_item(
            f"watch-inc-{i}",
            "emby-srv-1",
            f"watch-inc-src-{i}",
            user_data={"Played": (i % 2 == 0)},
        )
        for i in range(100, 150)
    ]
    emby_srv.set_page(0, 150, page0)
    emby_srv.set_page(100, 150, page1)

    initial = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "emby",
            "--server",
            "emby-srv-1",
            "--library",
            "lib-watch-inc",
            "--viewer",
            "viewer-watch-inc",
            "--origin",
            emby_srv.origin,
            "--token-stdin",
            "--include-watch-state",
        ],
        stdin_data=f"{EMBY_TOKEN}\n",
    )
    assert initial.returncode == 0, f"watch incomplete initial scan failed: {initial.stderr}"
    initial_data = parse_snapshot_json(initial.stdout, "watch_inc_initial")
    assert initial_data["complete"] is True
    assert initial_data["item_count"] == 150
    assert initial_data.get("observed_count") == 150
    assert initial_data.get("played_count") == 75

    emby_srv.set_page_error(100, 500)
    failed = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "emby",
            "--server",
            "emby-srv-1",
            "--library",
            "lib-watch-inc",
            "--viewer",
            "viewer-watch-inc",
            "--origin",
            emby_srv.origin,
            "--token-stdin",
            "--include-watch-state",
        ],
        stdin_data=f"{EMBY_TOKEN}\n",
    )
    assert failed.returncode != 0, "expected incomplete watch scan to fail"
    assert_no_watch_state_leakage(
        failed.stdout + failed.stderr,
        ("viewer-watch-inc",),
        "watch_inc_failed",
    )

    stale = run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "emby",
            "--server",
            "emby-srv-1",
            "--library",
            "lib-watch-inc",
            "--viewer",
            "viewer-watch-inc",
        ],
    )
    assert stale.returncode == 0, f"watch incomplete snapshot failed: {stale.stderr}"
    stale_data = parse_snapshot_json(stale.stdout, "watch_inc_stale")
    assert stale_data["complete"] is False
    assert stale_data["item_count"] == 150
    assert stale_data.get("observed_count") is None
    assert stale_data.get("played_count") is None


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Verify `monarr external-library` CLI against loopback Jellyfin/Emby stubs."
    )
    parser.add_argument("--binary", required=True, type=Path, help="Path to the monarr binary")
    args = parser.parse_args()

    binary = args.binary.expanduser().resolve()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        print(f"error: --binary is not an executable file: {binary}", file=sys.stderr)
        return 2

    jf_srv = FakeMediaServer("jf-srv-1", path_prefix="")
    emby_srv = FakeMediaServer("emby-srv-1", path_prefix="/emby")
    jf_srv.start()
    emby_srv.start()
    try:
        with tempfile.TemporaryDirectory(prefix="monarr-external-library-") as tmp:
            root = Path(tmp)
            os.chmod(root, 0o700)
            sandbox = Sandbox(
                root=root,
                data_dir=root / "data",
                downloads_dir=root / "downloads",
                staging_dir=root / "staging",
                tv_dir=root / "tv",
                home_dir=root / "home",
                config_path=root / "monarr.toml",
            )
            for d in (
                sandbox.data_dir,
                sandbox.downloads_dir,
                sandbox.staging_dir,
                sandbox.tv_dir,
                sandbox.home_dir,
            ):
                d.mkdir(parents=True, exist_ok=True)
                os.chmod(d, 0o700)

            write_private_config(sandbox.config_path, build_private_config(sandbox))
            init_db_via_cli(binary, sandbox)

            test_two_servers_same_item_distinct_snapshots_and_offline_read(
                binary, sandbox, jf_srv, emby_srv
            )
            print("PASS test_two_servers_same_item_distinct_snapshots_and_offline_read")

            test_incomplete_page_marks_stale(binary, sandbox, emby_srv)
            print("PASS test_incomplete_page_marks_stale")

            test_wrong_server_holds(binary, sandbox, jf_srv)
            print("PASS test_wrong_server_holds")

            test_opt_out_no_refresh(binary, sandbox, emby_srv)
            print("PASS test_opt_out_no_refresh")

            test_opt_in_exactly_one_despite_duplicate(binary, sandbox, jf_srv)
            print("PASS test_opt_in_exactly_one_despite_duplicate")

            test_lost_response_refresh_held_on_replay(binary, sandbox, jf_srv)
            print("PASS test_lost_response_refresh_held_on_replay")

            test_watch_state_opt_out_and_missing_yield_null(binary, sandbox, jf_srv)
            print("PASS test_watch_state_opt_out_and_missing_yield_null")

            test_watch_state_scoped_viewers_and_servers_offline(
                binary, sandbox, jf_srv, emby_srv
            )
            print("PASS test_watch_state_scoped_viewers_and_servers_offline")

            test_watch_state_missing_played_yields_null_played_count(
                binary, sandbox, jf_srv
            )
            print("PASS test_watch_state_missing_played_yields_null_played_count")

            test_watch_state_incomplete_scan_yields_null_counts(
                binary, sandbox, emby_srv
            )
            print("PASS test_watch_state_incomplete_scan_yields_null_counts")
    finally:
        jf_srv.stop()
        emby_srv.stop()

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
