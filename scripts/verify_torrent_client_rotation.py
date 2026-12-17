#!/usr/bin/env python3
"""Offline P04-A / P04-B qBittorrent & Transmission session renewal, credential
rotation, and two-instance same-hash isolation verifier.

Stdlib-only loopback verification driver compatible with `--network=none`
containers on Linux and macOS.

Usage:
    python3 scripts/verify_torrent_client_rotation.py --self-test
    python3 scripts/verify_torrent_client_rotation.py --binary /absolute/path/to/monarr
"""

from __future__ import annotations

import argparse
import base64
import http.client
import http.server
import json
import os
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from pathlib import Path

HOST = "127.0.0.1"
SHARED_HASH = "aabbccddeeff00112233445566778899aabbccdd"


def free_loopback_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind((HOST, 0))
        return int(s.getsockname()[1])


def assert_no_leaks(payload: bytes | str, forbidden: list[str], context: str) -> None:
    text = payload.decode("utf-8", errors="replace") if isinstance(payload, bytes) else payload
    for secret in forbidden:
        assert secret and secret not in text, f"{context}: leaked secret/path {secret!r}"


def raw_http(
    port: int,
    method: str,
    path: str,
    *,
    body: bytes | None = None,
    headers: dict[str, str] | None = None,
    timeout: float = 15.0,
) -> tuple[int, bytes, dict[str, str]]:
    conn = http.client.HTTPConnection(HOST, port, timeout=timeout)
    try:
        conn.request(method, path, body=body, headers=headers or {})
        resp = conn.getresponse()
        data = resp.read()
        resp_headers = {k.lower(): v for k, v in resp.getheaders()}
        return resp.status, data, resp_headers
    finally:
        conn.close()


class LoopbackTransmissionPeer:
    """Loopback Transmission RPC peer supporting both legacy (RPC 17) and JSON-RPC 2.0 (RPC 6)."""

    def __init__(
        self,
        *,
        name: str,
        modern: bool,
        username: str,
        password: str,
        label: str,
        download_dir: str,
    ) -> None:
        self.name = name
        self.modern = modern
        self.username = username
        self.password = password
        self.label = label
        self.download_dir = download_dir
        self._lock = threading.Lock()
        self.sid_gen = 1
        self.force_409 = False
        self.seen_logins: list[str] = []
        self.seen_methods: list[str] = []
        self.seen_sids: list[str | None] = []
        self.writes: list[tuple[str, dict]] = []
        self.server: http.server.ThreadingHTTPServer | None = None
        self.thread: threading.Thread | None = None
        self.port = 0

    @property
    def url(self) -> str:
        return f"http://{HOST}:{self.port}/transmission/rpc"

    def current_sid(self) -> str:
        return f"{self.name}-sid-{self.sid_gen}"

    def rotate_password(self, new_password: str) -> None:
        with self._lock:
            self.password = new_password

    def trigger_session_renewal(self) -> None:
        with self._lock:
            self.force_409 = True

    def start(self) -> None:
        peer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt: str, *args: object) -> None:
                return

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length)
                auth = self.headers.get("Authorization", "")
                decoded_login = ""
                if auth.lower().startswith("basic "):
                    try:
                        decoded_login = base64.b64decode(auth[6:].strip()).decode("utf-8", errors="replace")
                    except Exception:
                        decoded_login = "<invalid>"
                req_sid = self.headers.get("X-Transmission-Session-Id")
                with peer._lock:
                    peer.seen_logins.append(decoded_login)
                    peer.seen_sids.append(req_sid)
                    expected_login = f"{peer.username}:{peer.password}"
                    if decoded_login != expected_login:
                        body = b"Unauthorized"
                        self.send_response(401)
                        self.send_header("Content-Length", str(len(body)))
                        self.send_header("Connection", "close")
                        self.end_headers()
                        self.wfile.write(body)
                        return

                    if req_sid != peer.current_sid() or peer.force_409:
                        if peer.force_409 and req_sid == peer.current_sid():
                            peer.sid_gen += 1
                            peer.force_409 = False
                        body = b"Conflict"
                        self.send_response(409)
                        self.send_header("X-Transmission-Session-Id", peer.current_sid())
                        if peer.modern:
                            self.send_header("X-Transmission-Rpc-Version", "6.0.1")
                        self.send_header("Content-Length", str(len(body)))
                        self.send_header("Connection", "close")
                        self.end_headers()
                        self.wfile.write(body)
                        return

                    req = json.loads(raw.decode("utf-8"))
                    method = req.get("method", "")
                    peer.seen_methods.append(method)
                    args = req.get("params", {}) if peer.modern else req.get("arguments", {})
                    if method not in ("session-get", "session_get", "torrent-get", "torrent_get"):
                        peer.writes.append((method, args))
                    req_id = req.get("id")
                    if method in ("session-get", "session_get"):
                        result = (
                            {"version": "4.1.1", "rpc_version_semver": "6.0.1", "rpc_version": 19}
                            if peer.modern
                            else {"version": "4.0.6", "rpc-version": 17}
                        )
                    elif method in ("torrent-get", "torrent_get"):
                        row = (
                            {
                                "id": 7,
                                "hash_string": SHARED_HASH,
                                "name": f"Shared-{peer.name}",
                                "status": 6,
                                "download_dir": peer.download_dir,
                                "added_date": 1700000000,
                                "error": 0,
                                "labels": [peer.label],
                                "metadata_percent_complete": 1.0,
                                "total_size": 100,
                                "left_until_done": 0,
                                "have_unchecked": 0,
                                "have_valid": 100,
                                "percent_done": 1.0,
                                "uploaded_ever": 50,
                                "upload_ratio": 1.2,
                                "seconds_seeding": 60,
                                "trackers": [{"announce": "https://tracker.example/announce"}],
                                "tracker_stats": [{"last_announce_result": "success"}],
                                "files": [{"name": "Item.mkv", "length": 100, "bytes_completed": 100}],
                                "file_stats": [{"bytes_completed": 100, "wanted": True, "priority": 0}],
                            }
                            if peer.modern
                            else {
                                "id": 7,
                                "hashString": SHARED_HASH,
                                "name": f"Shared-{peer.name}",
                                "status": 6,
                                "downloadDir": peer.download_dir,
                                "addedDate": 1700000000,
                                "error": 0,
                                "labels": [peer.label],
                                "metadataPercentComplete": 1.0,
                                "totalSize": 100,
                                "leftUntilDone": 0,
                                "haveUnchecked": 0,
                                "haveValid": 100,
                                "percentDone": 1.0,
                                "uploadedEver": 50,
                                "uploadRatio": 1.2,
                                "secondsSeeding": 60,
                                "trackers": [{"announce": "https://tracker.example/announce"}],
                                "trackerStats": [{"lastAnnounceResult": "success"}],
                                "files": [{"name": "Item.mkv", "length": 100, "bytesCompleted": 100}],
                                "fileStats": [{"bytesCompleted": 100, "wanted": True, "priority": 0}],
                            }
                        )
                        result = {"torrents": [row]}
                    else:
                        result = {}

                    payload = (
                        {"jsonrpc": "2.0", "id": req_id, "result": result}
                        if peer.modern
                        else {"result": "success", "arguments": result}
                    )
                    body = json.dumps(payload).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.send_header("Connection", "close")
                    self.end_headers()
                    self.wfile.write(body)

        self.server = http.server.ThreadingHTTPServer((HOST, 0), Handler)
        self.port = int(self.server.server_address[1])
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def stop(self) -> None:
        if self.server is not None:
            self.server.shutdown()
            self.server.server_close()
            self.server = None


class LoopbackQbitPeer:
    """Loopback qBittorrent 5.0.4 WebAPI v2 peer tracking cookies, credentials, and sync rid."""

    def __init__(
        self,
        *,
        name: str,
        username: str,
        password: str,
        category: str,
        save_path: str,
    ) -> None:
        self.name = name
        self.username = username
        self.password = password
        self.category = category
        self.save_path = save_path
        self._lock = threading.Lock()
        self.sid_gen = 0
        self.force_403 = False
        self.seen_cookies: list[str] = []
        self.seen_logins: list[tuple[str, str]] = []
        self.seen_rids: list[int] = []
        self.writes: list[str] = []
        self.server: http.server.ThreadingHTTPServer | None = None
        self.thread: threading.Thread | None = None
        self.port = 0

    @property
    def url(self) -> str:
        return f"http://{HOST}:{self.port}"

    def current_cookie(self) -> str:
        return f"SID={self.name}-cookie-{self.sid_gen}"

    def expire_session(self) -> None:
        with self._lock:
            self.force_403 = True

    def start(self) -> None:
        peer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt: str, *args: object) -> None:
                return

            def _send(
                self,
                status: int,
                body: bytes,
                *,
                content_type: str = "text/plain; charset=utf-8",
                extra_headers: dict[str, str] | None = None,
            ) -> None:
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                if extra_headers:
                    for k, v in extra_headers.items():
                        self.send_header(k, v)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)

            def _check_cookie(self) -> bool:
                cookie = self.headers.get("Cookie", "")
                with peer._lock:
                    if cookie:
                        peer.seen_cookies.append(cookie)
                    if peer.force_403:
                        peer.force_403 = False
                        return False
                    return peer.sid_gen > 0 and cookie == peer.current_cookie()

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length).decode("utf-8", errors="replace")
                path = urllib.parse.urlsplit(self.path).path
                if path == "/api/v2/auth/login":
                    cookie = self.headers.get("Cookie", "")
                    form = urllib.parse.parse_qs(raw, keep_blank_values=True)
                    u = form.get("username", [""])[0]
                    p = form.get("password", [""])[0]
                    with peer._lock:
                        if cookie:
                            peer.seen_cookies.append(cookie)
                        peer.seen_logins.append((u, p))
                        if u != peer.username or p != peer.password:
                            self._send(401, b"Fails.")
                            return
                        peer.sid_gen += 1
                        set_cookie = f"{peer.current_cookie()}; HttpOnly; Path=/"
                    self._send(200, b"Ok.", extra_headers={"Set-Cookie": set_cookie})
                    return

                if not self._check_cookie():
                    self._send(403, b"Forbidden")
                    return
                with peer._lock:
                    peer.writes.append(f"{path}:{raw}")
                self._send(200, b"")

            def do_GET(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                path = parsed.path
                query = urllib.parse.parse_qs(parsed.query)
                if not self._check_cookie():
                    self._send(403, b"Forbidden")
                    return
                if path == "/api/v2/app/version":
                    self._send(200, b"v5.0.4")
                elif path == "/api/v2/app/webapiVersion":
                    self._send(200, b"2.11.4")
                elif path == "/api/v2/app/buildInfo":
                    self._send(200, b'{"libtorrent":"2.0.10"}', content_type="application/json")
                elif path == "/api/v2/sync/maindata":
                    rid = int(query.get("rid", ["0"])[0])
                    with peer._lock:
                        peer.seen_rids.append(rid)
                    payload = {
                        "rid": 1 if rid == 0 else rid + 1,
                        "full_update": rid == 0,
                        "torrents": {
                            SHARED_HASH: {
                                "name": f"Shared-{peer.name}",
                                "category": peer.category,
                                "save_path": peer.save_path,
                                "content_path": f"{peer.save_path}/Item.mkv",
                                "state": "uploading",
                                "progress": 1.0,
                                "size": 100,
                            }
                        },
                    }
                    self._send(200, json.dumps(payload).encode("utf-8"), content_type="application/json")
                elif path == "/api/v2/torrents/info":
                    payload = [
                        {
                            "hash": SHARED_HASH,
                            "name": f"Shared-{peer.name}",
                            "category": peer.category,
                            "save_path": peer.save_path,
                            "content_path": f"{peer.save_path}/Item.mkv",
                            "state": "uploading",
                            "progress": 1.0,
                            "size": 100,
                        }
                    ]
                    self._send(200, json.dumps(payload).encode("utf-8"), content_type="application/json")
                elif path == "/api/v2/torrents/files":
                    payload = [{"index": 0, "name": "Item.mkv", "size": 100, "progress": 1.0, "priority": 1}]
                    self._send(200, json.dumps(payload).encode("utf-8"), content_type="application/json")
                elif path == "/api/v2/torrents/trackers":
                    payload = [{"url": "https://tracker.example/announce", "status": 2, "tier": 0, "msg": "ok"}]
                    self._send(200, json.dumps(payload).encode("utf-8"), content_type="application/json")
                else:
                    self._send(200, b"{}", content_type="application/json")

        self.server = http.server.ThreadingHTTPServer((HOST, 0), Handler)
        self.port = int(self.server.server_address[1])
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def stop(self) -> None:
        if self.server is not None:
            self.server.shutdown()
            self.server.server_close()
            self.server = None


def run_self_test() -> int:
    """Exercise loopback Transmission (RPC 17 + RPC 6) and qBittorrent peers without a binary."""
    tr_legacy = LoopbackTransmissionPeer(
        name="tr-legacy",
        modern=False,
        username="legacy-u",
        password="legacy-pw-v1",
        label="monarr-legacy",
        download_dir="/downloads/legacy",
    )
    tr_modern = LoopbackTransmissionPeer(
        name="tr-modern",
        modern=True,
        username="modern-u",
        password="modern-pw-v1",
        label="monarr-modern",
        download_dir="/downloads/modern",
    )
    qb_alpha = LoopbackQbitPeer(
        name="qb-alpha",
        username="alpha-u",
        password="alpha-pw-v1",
        category="tv-alpha",
        save_path="/downloads/alpha",
    )
    peers = [tr_legacy, tr_modern, qb_alpha]
    for p in peers:
        p.start()
    try:
        # Verify Transmission 409 challenge + RPC 6 negotiation + 401 on wrong password.
        bad_auth = base64.b64encode(b"modern-u:wrong").decode("ascii")
        st, _, _ = raw_http(
            tr_modern.port,
            "POST",
            "/transmission/rpc",
            body=json.dumps({"method": "session-get", "arguments": {}}).encode("utf-8"),
            headers={"Authorization": f"Basic {bad_auth}", "Content-Type": "application/json"},
        )
        assert st == 401

        good_auth = base64.b64encode(b"modern-u:modern-pw-v1").decode("ascii")
        st, _, hdrs = raw_http(
            tr_modern.port,
            "POST",
            "/transmission/rpc",
            body=json.dumps({"method": "session-get", "arguments": {}}).encode("utf-8"),
            headers={"Authorization": f"Basic {good_auth}", "Content-Type": "application/json"},
        )
        assert st == 409
        sid = hdrs["x-transmission-session-id"]
        assert hdrs["x-transmission-rpc-version"] == "6.0.1"

        st, data, _ = raw_http(
            tr_modern.port,
            "POST",
            "/transmission/rpc",
            body=json.dumps({"jsonrpc": "2.0", "id": 1, "method": "session_get", "params": {}}).encode("utf-8"),
            headers={
                "Authorization": f"Basic {good_auth}",
                "Content-Type": "application/json",
                "X-Transmission-Session-Id": sid,
            },
        )
        assert st == 200
        assert json.loads(data)["result"]["rpc_version_semver"] == "6.0.1"

        # Verify Transmission forced 409 renewal issues a new SID.
        tr_modern.trigger_session_renewal()
        st, _, hdrs2 = raw_http(
            tr_modern.port,
            "POST",
            "/transmission/rpc",
            body=json.dumps({"jsonrpc": "2.0", "id": 2, "method": "session_get", "params": {}}).encode("utf-8"),
            headers={
                "Authorization": f"Basic {good_auth}",
                "Content-Type": "application/json",
                "X-Transmission-Session-Id": sid,
            },
        )
        assert st == 409
        assert hdrs2["x-transmission-session-id"] != sid

        # Verify qBit cookie login + 403 expiry + re-login.
        st, data, hdrs = raw_http(
            qb_alpha.port,
            "POST",
            "/api/v2/auth/login",
            body=b"username=alpha-u&password=alpha-pw-v1",
            headers={"Content-Type": "application/x-www-form-urlencoded"},
        )
        assert st == 200 and data == b"Ok."
        cookie = hdrs["set-cookie"].split(";", 1)[0]
        st, data, _ = raw_http(qb_alpha.port, "GET", "/api/v2/sync/maindata?rid=0", headers={"Cookie": cookie})
        assert st == 200 and json.loads(data)["full_update"] is True
        qb_alpha.expire_session()
        st, _, _ = raw_http(qb_alpha.port, "GET", "/api/v2/sync/maindata?rid=1", headers={"Cookie": cookie})
        assert st == 403
    finally:
        for p in peers:
            p.stop()
    print("PASS verify_torrent_client_rotation --self-test")
    return 0


def boot_monarr(
    binary: Path,
    cfg_path: Path,
    port: int,
    env: dict[str, str],
    cwd: Path,
    log_path: Path,
) -> subprocess.Popen[bytes]:
    log_file = log_path.open("wb")
    proc = subprocess.Popen(
        [str(binary), "-c", str(cfg_path), "serve"],
        env=env,
        cwd=str(cwd),
        stdin=subprocess.DEVNULL,
        stdout=log_file,
        stderr=subprocess.STDOUT,
    )
    deadline = time.monotonic() + 25.0
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            log_file.close()
            raise RuntimeError(f"monarr exited early ({proc.returncode}): {log_path.read_text(errors='replace')}")
        try:
            st, _, _ = raw_http(port, "GET", "/livez", timeout=1.0)
            if st == 200:
                log_file.close()
                return proc
        except OSError:
            pass
        time.sleep(0.15)
    proc.terminate()
    log_file.close()
    raise RuntimeError(f"monarr did not become ready on port {port}")


def stop_monarr(proc: subprocess.Popen[bytes]) -> None:
    if proc.poll() is not None:
        return
    proc.send_signal(signal.SIGTERM)
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def api_json(
    port: int,
    auth_token: str,
    method: str,
    path: str,
    payload: dict | None,
    secrets_list: list[str],
    expected: tuple[int, ...] = (200,),
) -> dict | list:
    headers = {"Authorization": f"Bearer {auth_token}"}
    body = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(payload).encode("utf-8")
    st, data, _ = raw_http(port, method, path, body=body, headers=headers)
    assert st in expected, f"{method} {path} returned HTTP {st}: {data.decode('utf-8', errors='replace')}"
    assert_no_leaks(data, secrets_list, f"{method} {path}")
    return json.loads(data.decode("utf-8")) if data else {}


def list_transfers(
    port: int,
    auth_token: str,
    secrets_list: list[str],
) -> list[dict]:
    resp = api_json(port, auth_token, "GET", "/api/v1/transfers", None, secrets_list)
    if isinstance(resp, list):
        return resp
    assert isinstance(resp, dict) and isinstance(resp.get("transfers"), list), (
        f"unexpected /api/v1/transfers payload: {resp!r}"
    )
    return resp["transfers"]


def wait_for_transfers(
    port: int,
    auth_token: str,
    secrets_list: list[str],
    predicate,
    *,
    timeout: float = 8.0,
) -> list[dict]:
    deadline = time.monotonic() + timeout
    last: list[dict] = []
    while time.monotonic() < deadline:
        last = list_transfers(port, auth_token, secrets_list)
        if predicate(last):
            return last
        time.sleep(0.25)
    raise AssertionError(f"timed out waiting for expected transfer state; last={last!r}")


def verify_live_binary(binary: Path) -> int:
    root = Path(tempfile.mkdtemp(prefix="monarr-p04-rotation-")).resolve()
    os.chmod(root, 0o700)
    tr_primary_v1 = f"tr-prim-v1-{secrets.token_hex(6)}"
    tr_primary_v2 = f"tr-prim-v2-{secrets.token_hex(6)}"
    tr_named_v1 = f"tr-named-v1-{secrets.token_hex(6)}"
    tr_named_v2 = f"tr-named-v2-{secrets.token_hex(6)}"
    qb_alpha_pw = f"qb-alpha-{secrets.token_hex(6)}"
    qb_beta_pw = f"qb-beta-{secrets.token_hex(6)}"
    qb_gamma_pw = f"qb-gamma-{secrets.token_hex(6)}"
    auth_token = secrets.token_hex(24)

    all_secrets = [
        tr_primary_v1,
        tr_primary_v2,
        tr_named_v1,
        tr_named_v2,
        qb_alpha_pw,
        qb_beta_pw,
        qb_gamma_pw,
    ]

    dl_root = root / "downloads"
    data_dir = root / "data"
    staging_dir = root / "staging"
    media_dir = root / "media"
    home_dir = root / "home"
    tmp_dir = root / "tmp"
    for d in (dl_root, data_dir, staging_dir, media_dir, home_dir, tmp_dir):
        d.mkdir(mode=0o700, exist_ok=True)

    tr_legacy = LoopbackTransmissionPeer(
        name="primary",
        modern=False,
        username="tr-primary-u",
        password=tr_primary_v1,
        label="monarr-primary",
        download_dir=str(dl_root),
    )
    tr_modern = LoopbackTransmissionPeer(
        name="tr-modern",
        modern=True,
        username="tr-modern-u",
        password=tr_named_v1,
        label="monarr-modern",
        download_dir=str(dl_root),
    )
    qb_alpha = LoopbackQbitPeer(
        name="qb-alpha",
        username="alpha-u",
        password=qb_alpha_pw,
        category="tv-alpha",
        save_path=str(dl_root),
    )
    qb_beta = LoopbackQbitPeer(
        name="qb-beta",
        username="beta-u",
        password=qb_beta_pw,
        category="tv-beta",
        save_path=str(dl_root),
    )
    qb_gamma = LoopbackQbitPeer(
        name="qb-gamma",
        username="gamma-u",
        password=qb_gamma_pw,
        category="tv-gamma",
        save_path=str(dl_root),
    )

    peers = [tr_legacy, tr_modern, qb_alpha, qb_beta, qb_gamma]
    for p in peers:
        p.start()

    proc: subprocess.Popen[bytes] | None = None
    try:
        port = free_loopback_port()
        cfg_path = root / "monarr.toml"
        cfg_path.write_text(
            f"""[general]
data_dir = {json.dumps(str(data_dir))}
db_path = {json.dumps(str(data_dir / "monarr.db"))}
shutdown_timeout_secs = 5
log_level = "info"
lock_runtime_mutations = false

[modules]
bt_external = true
web = true
indexers = false
usenet = false
media_tv = false
media_movies = false
media_subtitles = false
media_feeds = false
crossseed = false
guardian = false
racer = false
transcode = false
integrity = false
collections = false
policy_sync = false
requests = false
retention = false
notifications = false
live_tv = false
horizon = false
mediaserver = false
plex = false
mcp = false

[globe]
enabled = false
auto_detect_wan_home = false

[web]
bind_addr = "{HOST}:{port}"
auth_token = {json.dumps(auth_token)}
auth_bypass_local_lan = false
enable_ui = false
enable_mcp_http = false

[storage]
download_roots = [{json.dumps(str(dl_root))}]
media_roots = [{json.dumps(str(media_dir))}]
staging_dir = {json.dumps(str(staging_dir))}

[clients]
default_backend = "qbittorrent"
sync_interval_secs = 1

[clients.qbittorrent]
id = "qb-alpha"
mode = "external"
url = {json.dumps(qb_alpha.url)}
username = "alpha-u"
password = {json.dumps(qb_alpha_pw)}
read_only = false

[[clients.qbittorrent_instances]]
id = "qb-beta"
mode = "external"
url = {json.dumps(qb_beta.url)}
username = "beta-u"
password = {json.dumps(qb_beta_pw)}
read_only = false

[clients.transmission]
url = {json.dumps(tr_legacy.url)}
username = "tr-primary-u"
read_only = false

[[clients.transmission_instances]]
id = "tr-modern"
url = {json.dumps(tr_modern.url)}
username = "tr-modern-u"
read_only = false
""",
            encoding="utf-8",
        )
        os.chmod(cfg_path, 0o600)

        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(home_dir),
            "TMPDIR": str(tmp_dir),
            "LANG": "C.UTF-8",
        }
        log1 = root / "boot1.log"
        proc = boot_monarr(binary, cfg_path, port, env, root, log1)

        # 1. Bind initial primary + named Transmission vault secrets via transition/secrets.
        api_json(
            port,
            auth_token,
            "POST",
            "/api/v1/transition/secrets",
            {
                "secrets": [
                    {"key": "clients.transmission.password", "value": tr_primary_v1},
                    {"key": "clients.transmission.tr-modern.password", "value": tr_named_v1},
                ]
            },
            all_secrets,
        )

        # 2. List transfers across all 4 active BT instances holding the exact same hash.
        wait_for_transfers(
            port,
            auth_token,
            all_secrets,
            lambda rows: {"qb-alpha", "qb-beta", "transmission", "tr-modern"}.issubset(
                {r["instance_id"] for r in rows if r.get("info_hash") == SHARED_HASH}
            ),
        )

        # 3. Force Transmission 409 session renewal on live RPC 17 & RPC 6 sessions,
        #    and force qBittorrent 403 session expiry -> re-login + rid=0 resync.
        tr_legacy.trigger_session_renewal()
        tr_modern.trigger_session_renewal()
        qb_alpha.expire_session()
        wait_for_transfers(
            port,
            auth_token,
            all_secrets,
            lambda rows: (
                {"qb-alpha", "qb-beta", "transmission", "tr-modern"}.issubset(
                    {r["instance_id"] for r in rows if r.get("info_hash") == SHARED_HASH}
                )
                and tr_legacy.sid_gen >= 2
                and tr_modern.sid_gen >= 2
                and qb_alpha.sid_gen >= 2
            ),
            timeout=15.0,
        )

        # 4. Rotate primary and named Transmission passwords live via transition/secrets.
        tr_modern.rotate_password(tr_named_v2)
        api_json(
            port,
            auth_token,
            "POST",
            "/api/v1/transition/secrets",
            {"secrets": [{"key": "clients.transmission.tr-modern.password", "value": tr_named_v2}]},
            all_secrets,
        )

        tr_legacy.rotate_password(tr_primary_v2)
        api_json(
            port,
            auth_token,
            "POST",
            "/api/v1/transition/secrets",
            {"secrets": [{"key": "clients.transmission.password", "value": tr_primary_v2}]},
            all_secrets,
        )

        wait_for_transfers(
            port,
            auth_token,
            all_secrets,
            lambda rows: (
                {"transmission", "tr-modern"}.issubset(
                    {r["instance_id"] for r in rows if r.get("info_hash") == SHARED_HASH}
                )
                and any(tr_primary_v2 in login for login in tr_legacy.seen_logins)
                and any(tr_named_v2 in login for login in tr_modern.seen_logins)
            ),
            timeout=15.0,
        )

        # 5. Replace qb-alpha with qb-gamma (different port on 127.0.0.1 + new password).
        api_json(
            port,
            auth_token,
            "PATCH",
            "/api/v1/config",
            {
                "clients": {
                    "qbittorrent": {
                        "id": "qb-alpha",
                        "url": qb_gamma.url,
                        "username": "gamma-u",
                        "password": qb_gamma_pw,
                    }
                }
            },
            all_secrets,
        )
        wait_for_transfers(
            port,
            auth_token,
            all_secrets,
            lambda rows: any(
                r.get("instance_id") == "qb-alpha" and r.get("category") == "tv-gamma"
                for r in rows
            ),
            timeout=15.0,
        )

        # 6. Restart Monarr (Boot 2: plaintext-file rebind restart check):
        #    - Rotated primary & named Transmission vault passwords survive reopen.
        #    - Rebound qb-alpha (now pointing to qb-gamma) must fail closed and NEVER
        #      send monarr.toml's plaintext qb_alpha_pw to qb-gamma!
        stop_monarr(proc)
        proc = None
        seen_legacy_before_reopen = len(tr_legacy.seen_logins)
        seen_modern_before_reopen = len(tr_modern.seen_logins)
        seen_gamma_before_reopen = len(qb_gamma.seen_logins)
        log2 = root / "boot2.log"
        proc = boot_monarr(binary, cfg_path, port, env, root, log2)
        wait_for_transfers(
            port,
            auth_token,
            all_secrets,
            lambda rows: (
                {"transmission", "tr-modern", "qb-beta"}.issubset(
                    {r["instance_id"] for r in rows if r.get("info_hash") == SHARED_HASH}
                )
                and any(
                    tr_primary_v2 in login
                    for login in tr_legacy.seen_logins[seen_legacy_before_reopen:]
                )
                and any(
                    tr_named_v2 in login
                    for login in tr_modern.seen_logins[seen_modern_before_reopen:]
                )
            ),
            timeout=15.0,
        )
        # Confirm Boot 2 never leaked qb_alpha_pw to qb-gamma.
        assert all(
            p != qb_alpha_pw and p != qb_beta_pw
            for _, p in qb_gamma.seen_logins[seen_gamma_before_reopen:]
        ), f"plaintext file password leaked to rebound qb-gamma on reboot: {qb_gamma.seen_logins}"

        # 7. Seal qb-gamma's password in vault via transition/secrets, confirm live recovery,
        #    then restart (Boot 3) and confirm vault-backed qBit rotation survives reopen.
        api_json(
            port,
            auth_token,
            "POST",
            "/api/v1/transition/secrets",
            {"secrets": [{"key": "clients.qbittorrent.qb-alpha.password", "value": qb_gamma_pw}]},
            all_secrets,
        )
        wait_for_transfers(
            port,
            auth_token,
            all_secrets,
            lambda rows: any(
                r.get("instance_id") == "qb-alpha" and r.get("category") == "tv-gamma"
                for r in rows
            ),
            timeout=15.0,
        )

        stop_monarr(proc)
        proc = None
        seen_gamma_before_boot3 = len(qb_gamma.seen_logins)
        log3 = root / "boot3.log"
        proc = boot_monarr(binary, cfg_path, port, env, root, log3)
        wait_for_transfers(
            port,
            auth_token,
            all_secrets,
            lambda rows: (
                {"qb-alpha", "qb-beta", "transmission", "tr-modern"}.issubset(
                    {r["instance_id"] for r in rows if r.get("info_hash") == SHARED_HASH}
                )
                and any(
                    r.get("instance_id") == "qb-alpha" and r.get("category") == "tv-gamma"
                    for r in rows
                )
                and any(
                    p == qb_gamma_pw
                    for _, p in qb_gamma.seen_logins[seen_gamma_before_boot3:]
                )
            ),
            timeout=15.0,
        )

        stop_monarr(proc)
        proc = None

        # 8. Audit zero cross-peer credential/cookie leakage and zero secret leaks in logs.
        for log_file in (log1, log2, log3):
            assert_no_leaks(log_file.read_bytes(), all_secrets, str(log_file.name))

        assert all(
            tr_named_v1 not in login and tr_named_v2 not in login
            for login in tr_legacy.seen_logins
        ), "named Transmission secret leaked to primary peer"
        assert all(
            tr_primary_v1 not in login and tr_primary_v2 not in login
            for login in tr_modern.seen_logins
        ), "primary Transmission secret leaked to named peer"
        assert qb_gamma.seen_logins, "expected qb-gamma to receive authenticated login"
        assert all(
            "qb-alpha" not in c and "qb-beta" not in c
            for c in qb_gamma.seen_cookies
        ), f"stale SID cookie leaked across same-host qBit port replacement: {qb_gamma.seen_cookies}"
        assert all(
            p in ("", qb_gamma_pw) for _, p in qb_gamma.seen_logins
        ), f"unexpected password sent to qb-gamma: {qb_gamma.seen_logins}"
        assert all(
            p == qb_gamma_pw for _, p in qb_gamma.seen_logins[seen_gamma_before_boot3:]
        ), f"vault-backed Boot 3 sent unexpected password to qb-gamma: {qb_gamma.seen_logins[seen_gamma_before_boot3:]}"
        assert tr_legacy.sid_gen >= 2 and tr_modern.sid_gen >= 2, (
            f"expected 409 session renewal on both Transmission dialects: "
            f"legacy={tr_legacy.sid_gen}, modern={tr_modern.sid_gen}"
        )
    finally:
        if proc is not None:
            stop_monarr(proc)
        for p in peers:
            p.stop()
        shutil.rmtree(root, ignore_errors=True)

    print("PASS verify_torrent_client_rotation (qBit + Transmission RPC 17/6 rotation & isolation)")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Verify qBittorrent and Transmission credential rotation, session renewal, and same-hash isolation."
    )
    parser.add_argument("--binary", type=Path, help="Path to the monarr binary")
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run loopback peer self-tests without invoking a monarr binary",
    )
    args = parser.parse_args()
    if args.self_test:
        return run_self_test()
    if args.binary is None:
        parser.error("the following arguments are required: --binary (or pass --self-test)")
    binary = args.binary.expanduser().resolve()
    if not binary.is_file() or not os.access(binary, os.X_OK):
        print(f"error: --binary is not an executable file: {binary}", file=sys.stderr)
        return 2
    return verify_live_binary(binary)


if __name__ == "__main__":
    raise SystemExit(main())
