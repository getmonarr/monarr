#!/usr/bin/env python3
"""Standalone loopback verification for `monarr transfer-check`."""

from __future__ import annotations

import argparse
import base64
from dataclasses import dataclass, field
import http.client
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
import xml.etree.ElementTree as ET
from xml.sax.saxutils import escape as xml_escape

COMMAND_TIMEOUT_SECS = 30

DELUGE_HASH = "0123456789abcdef0123456789abcdef01234567"
ARIA2_GID = "2089b05ecca3d829"
RTORRENT_HASH = "fedcba9876543210fedcba9876543210fedcba98"
SLSKD_UUID = "11111111-2222-3333-4444-555555555555"
SLSKD_PEER = "synthetic-peer-alice"
RTORRENT_ACCOUNT = "synthetic-rpc-user"

SECRETS = {
    "deluge": "synthetic-deluge-secret-01",
    "aria2": "synthetic-aria2-secret-02",
    "rtorrent": "synthetic-rtorrent-secret-03",
    "slskd": "synthetic-slskd-secret-04",
}

SENSITIVE_TOKENS = (
    *SECRETS.values(),
    RTORRENT_ACCOUNT,
    SLSKD_PEER,
    DELUGE_HASH,
    ARIA2_GID,
    RTORRENT_HASH,
    SLSKD_UUID,
    "Release/movie.mkv",
    "Album/01 Track.flac",
    "Show/ep01.mkv",
    "01 Track.flac",
    "sess-aria2",
    "deluge-sess",
    "wrong-synthetic-secret",
)

VALID_STATES = {"paused", "active", "queued", "complete", "failed", "stopped"}


class VerificationError(AssertionError):
    """Raised when a transfer-check verification assertion fails."""


class _ThreadingHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


@dataclass
class Aria2Behavior:
    expected_token: str = f"token:{SECRETS['aria2']}"
    session_ids: list[str] = field(default_factory=lambda: ["sess-aria2-01"])
    duplicate_paths: bool = False
    unsafe_path: bool = False


@dataclass
class ServerState:
    lock: threading.Lock = field(default_factory=threading.Lock)
    mutations: list[str] = field(default_factory=list)
    calls: list[str] = field(default_factory=list)
    deluge_sessions: set[str] = field(default_factory=set)
    deluge_login_successes: int = 0
    deluge_session_deletes: int = 0
    deluge_paused: bool = False
    aria2: Aria2Behavior = field(default_factory=Aria2Behavior)
    aria2_session_calls: int = 0


def _xml_value(val: object) -> str:
    if isinstance(val, bool):
        return f"<value><boolean>{1 if val else 0}</boolean></value>"
    if isinstance(val, int):
        tag = "i4" if -(2**31) <= val < 2**31 else "i8"
        return f"<value><{tag}>{val}</{tag}></value>"
    if isinstance(val, str):
        return f"<value><string>{xml_escape(val)}</string></value>"
    if isinstance(val, list):
        inner = "".join(_xml_value(item) for item in val)
        return f"<value><array><data>{inner}</data></array></value>"
    raise ValueError(f"unsupported XML-RPC value type: {type(val)}")


def _parse_xml_value(node: ET.Element) -> object:
    if len(node) == 0:
        return node.text or ""
    child = node[0]
    tag = child.tag
    if tag in ("string",):
        return child.text or ""
    if tag in ("int", "i4", "i8"):
        return int(child.text or "0")
    if tag == "boolean":
        return (child.text or "0").strip() == "1"
    if tag == "array":
        data = child.find("data")
        if data is None:
            return []
        return [_parse_xml_value(v) for v in data.findall("value")]
    if tag == "struct":
        out: dict[str, object] = {}
        for member in child.findall("member"):
            name_el = member.find("name")
            val_el = member.find("value")
            if name_el is not None and val_el is not None:
                out[name_el.text or ""] = _parse_xml_value(val_el)
        return out
    return child.text or ""


def make_handler(state: ServerState) -> type[http.server.BaseHTTPRequestHandler]:
    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format: str, *args: object) -> None:
            return

        def _read_body(self) -> bytes:
            length = int(self.headers.get("Content-Length", "0"))
            return self.rfile.read(length) if length > 0 else b""

        def _send_bytes(
            self,
            status: int,
            content_type: str,
            payload: bytes,
            extra_headers: list[tuple[str, str]] | None = None,
        ) -> None:
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            if extra_headers:
                for k, v in extra_headers:
                    self.send_header(k, v)
            self.end_headers()
            self.wfile.write(payload)

        def _send_json(
            self,
            status: int,
            obj: object,
            extra_headers: list[tuple[str, str]] | None = None,
        ) -> None:
            self._send_bytes(
                status,
                "application/json",
                json.dumps(obj).encode("utf-8"),
                extra_headers=extra_headers,
            )

        def _record_call(self, label: str, *, is_mutation: bool = False) -> None:
            with state.lock:
                state.calls.append(label)
                if is_mutation:
                    state.mutations.append(label)

        def do_GET(self) -> None:
            path = urllib.parse.urlsplit(self.path).path
            expected_path = f"/api/v0/transfers/downloads/{SLSKD_PEER}/{SLSKD_UUID}"
            if path == expected_path:
                self._record_call("slskd:GET")
                if self.headers.get("X-API-Key") != SECRETS["slskd"]:
                    self._send_json(401, {"error": "unauthorized"})
                    return
                self._send_json(
                    200,
                    {
                        "id": SLSKD_UUID,
                        "username": SLSKD_PEER,
                        "direction": "Download",
                        "filename": "@@peer\\Music\\Artist\\01 Track.flac",
                        "size": 8192,
                        "bytesTransferred": 8192,
                        "state": "Completed, Succeeded",
                    },
                )
                return

            self._record_call(f"GET:{path}", is_mutation=True)
            self._send_json(404, {"error": "not found"})

        def do_POST(self) -> None:
            path = urllib.parse.urlsplit(self.path).path
            raw = self._read_body()
            if path == "/json":
                self._handle_deluge(raw)
            elif path == "/jsonrpc":
                self._handle_aria2(raw)
            elif path == "/RPC2":
                self._handle_rtorrent(raw)
            else:
                self._record_call(f"POST:{path}", is_mutation=True)
                self._send_json(404, {"error": "not found"})

        def _handle_deluge(self, raw: bytes) -> None:
            req = json.loads(raw.decode("utf-8"))
            req_id = req.get("id")
            method = req.get("method", "")
            params = req.get("params", [])

            if method == "auth.login":
                self._record_call("deluge:auth.login")
                if params == [SECRETS["deluge"]]:
                    with state.lock:
                        state.deluge_login_successes += 1
                        token = f"deluge-sess-{state.deluge_login_successes:02d}"
                        state.deluge_sessions.add(token)
                    self._send_json(
                        200,
                        {"id": req_id, "result": True, "error": None},
                        extra_headers=[
                            ("Set-Cookie", f"_session_id={token}; Path=/; HttpOnly")
                        ],
                    )
                else:
                    self._send_json(200, {"id": req_id, "result": False, "error": None})
                return

            cookie_hdr = self.headers.get("Cookie", "")
            cookie_tokens = [
                value
                for part in cookie_hdr.split(";")
                for name, sep, value in (part.strip().partition("="),)
                if sep and name == "_session_id"
            ]
            with state.lock:
                current_token = next(
                    (tok for tok in cookie_tokens if tok in state.deluge_sessions),
                    None,
                )
            if current_token is None:
                self._record_call(f"deluge:unauth:{method}")
                self._send_json(403, {"id": req_id, "result": None, "error": "auth"})
                return

            if method == "auth.delete_session" and params == []:
                self._record_call("deluge:auth.delete_session")
                with state.lock:
                    state.deluge_sessions.discard(current_token)
                    state.deluge_session_deletes += 1
                self._send_json(200, {"id": req_id, "result": True, "error": None})
                return

            if method == "web.connected":
                self._record_call("deluge:web.connected")
                self._send_json(200, {"id": req_id, "result": True, "error": None})
                return

            if method == "core.get_torrent_status":
                self._record_call("deluge:core.get_torrent_status")
                torrent_hash = params[0] if params else ""
                if torrent_hash != DELUGE_HASH:
                    self._send_json(200, {"id": req_id, "result": {}, "error": None})
                    return
                with state.lock:
                    paused = state.deluge_paused
                self._send_json(
                    200,
                    {
                        "id": req_id,
                        "result": {
                            "hash": DELUGE_HASH,
                            "paused": paused,
                            "state": "Paused" if paused else "Seeding",
                            "files": [
                                {
                                    "index": 0,
                                    "path": "Release/movie.mkv",
                                    "size": 2048,
                                    "offset": 0,
                                },
                                {
                                    "index": 1,
                                    "path": "Release/sample.mkv",
                                    "size": 512,
                                    "offset": 2048,
                                },
                            ],
                            "file_priorities": [1, 0],
                            "priorities": [1, 0],
                        },
                        "error": None,
                    },
                )
                return

            self._record_call(f"deluge:{method}", is_mutation=True)
            self._send_json(200, {"id": req_id, "result": None, "error": "forbidden"})

        def _handle_aria2(self, raw: bytes) -> None:
            req = json.loads(raw.decode("utf-8"))
            req_id = req.get("id")
            method = req.get("method", "")
            params = req.get("params", [])

            if method not in ("aria2.getSessionInfo", "aria2.tellStatus"):
                self._record_call(f"aria2:{method}", is_mutation=True)
                self._send_json(
                    200,
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {"code": 1, "message": "forbidden"},
                    },
                )
                return

            self._record_call(method)
            with state.lock:
                behavior = state.aria2
                if not params or params[0] != behavior.expected_token:
                    self._send_json(
                        200,
                        {
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": {"code": 1, "message": "unauthorized"},
                        },
                    )
                    return

                if method == "aria2.getSessionInfo":
                    idx = min(state.aria2_session_calls, len(behavior.session_ids) - 1)
                    sess_id = behavior.session_ids[idx]
                    state.aria2_session_calls += 1
                    self._send_json(
                        200,
                        {"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": sess_id}},
                    )
                    return

                if len(params) < 2 or params[1] != ARIA2_GID:
                    self._send_json(
                        200,
                        {
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": {"code": 1, "message": "not found"},
                        },
                    )
                    return

                if behavior.duplicate_paths:
                    files = [
                        {
                            "index": "1",
                            "path": "Album\\01 Track.flac",
                            "length": "1000",
                            "selected": "true",
                        },
                        {
                            "index": "2",
                            "path": "Album/01 Track.flac",
                            "length": "1000",
                            "selected": "true",
                        },
                    ]
                elif behavior.unsafe_path:
                    files = [
                        {
                            "index": "1",
                            "path": "../escape.flac",
                            "length": "1000",
                            "selected": "true",
                        }
                    ]
                else:
                    files = [
                        {
                            "index": "1",
                            "path": "Album/01 Track.flac",
                            "length": "1000",
                            "selected": "true",
                        },
                        {
                            "index": "2",
                            "path": "Album/02 Sample.flac",
                            "length": "500",
                            "selected": "false",
                        },
                    ]

                self._send_json(
                    200,
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "gid": ARIA2_GID,
                            "status": "complete",
                            "totalLength": "1500",
                            "files": files,
                        },
                    },
                )

        def _handle_rtorrent(self, raw: bytes) -> None:
            expected_auth = base64.b64encode(
                f"{RTORRENT_ACCOUNT}:{SECRETS['rtorrent']}".encode("utf-8")
            ).decode("ascii")
            if self.headers.get("Authorization") != f"Basic {expected_auth}":
                self._record_call("rtorrent:unauth")
                self._send_bytes(401, "text/plain", b"unauthorized")
                return

            root = ET.fromstring(raw.decode("utf-8"))
            method_name = root.findtext("methodName") or ""
            params = [
                _parse_xml_value(v)
                for v in root.findall("./params/param/value")
            ]

            def eval_rtorrent(name: str, call_params: list[object]) -> object:
                if name == "d.hash":
                    self._record_call("rtorrent:d.hash")
                    return RTORRENT_HASH
                if name == "d.is_active":
                    self._record_call("rtorrent:d.is_active")
                    return 1
                if name == "d.complete":
                    self._record_call("rtorrent:d.complete")
                    return 1
                if name in ("d.state", "d.is_open"):
                    self._record_call(f"rtorrent:{name}")
                    return 1
                if name == "f.multicall":
                    self._record_call("rtorrent:f.multicall")
                    return [
                        ["Show/ep01.mkv", 4096, 1],
                        ["Show/ep01.nfo", 256, 0],
                    ]
                self._record_call(f"rtorrent:{name}", is_mutation=True)
                raise ValueError(f"forbidden rtorrent method: {name}")

            try:
                if method_name == "system.multicall":
                    calls_list = params[0] if params and isinstance(params[0], list) else []
                    results = []
                    for entry in calls_list:
                        if not isinstance(entry, dict):
                            self._send_bytes(400, "text/plain", b"bad multicall")
                            return
                        sub_name = str(entry.get("methodName", ""))
                        sub_params = entry.get("params", [])
                        if not isinstance(sub_params, list):
                            sub_params = []
                        results.append([eval_rtorrent(sub_name, sub_params)])
                    resp_xml = (
                        '<?xml version="1.0" encoding="UTF-8"?>'
                        f"<methodResponse><params><param>{_xml_value(results)}</param></params></methodResponse>"
                    )
                else:
                    result = eval_rtorrent(method_name, params)
                    resp_xml = (
                        '<?xml version="1.0" encoding="UTF-8"?>'
                        f"<methodResponse><params><param>{_xml_value(result)}</param></params></methodResponse>"
                    )
            except ValueError:
                self._send_bytes(403, "text/plain", b"forbidden")
                return

            self._send_bytes(200, "text/xml", resp_xml.encode("utf-8"))

    return Handler


def make_isolated_env(home_dir: Path) -> dict[str, str]:
    env: dict[str, str] = {}
    for key in ("PATH", "LANG", "LC_ALL", "TERM", "TMPDIR", "SYSTEMROOT"):
        if key in os.environ:
            env[key] = os.environ[key]
    env["HOME"] = str(home_dir)
    env["XDG_CONFIG_HOME"] = str(home_dir / ".config")
    env["XDG_DATA_HOME"] = str(home_dir / ".local" / "share")
    env["XDG_CACHE_HOME"] = str(home_dir / ".cache")
    env["XDG_STATE_HOME"] = str(home_dir / ".local" / "state")
    return env


def run_transfer_check(
    binary: Path, payload: bytes, cwd: Path, env: dict[str, str]
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(binary), "transfer-check"],
        input=payload.decode("utf-8"),
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        timeout=COMMAND_TIMEOUT_SECS,
        check=False,
    )


def assert_no_leaks(
    proc: subprocess.CompletedProcess[str], endpoint_url: str, label: str
) -> None:
    combined = f"{proc.stdout}\n{proc.stderr}"
    for token in (*SENSITIVE_TOKENS, endpoint_url):
        if token in combined:
            raise VerificationError(f"{label}: sensitive token leaked in output: {token!r}")


def assert_no_disk_work(cwd: Path, home_dir: Path, label: str) -> None:
    for d, name in ((cwd, "cwd"), (home_dir, "HOME")):
        entries = list(d.iterdir())
        if entries:
            raise VerificationError(
                f"{label}: unexpected filesystem writes in {name}: {[p.name for p in entries]}"
            )


def assert_positive(
    proc: subprocess.CompletedProcess[str],
    endpoint_url: str,
    expected_provider: str,
    expected_files: int,
    expected_selected: int,
    expected_bytes: int,
    state: ServerState,
    label: str,
) -> dict[str, object]:
    if proc.returncode != 0:
        raise VerificationError(
            f"{label}: expected exit 0, got {proc.returncode}; stderr={proc.stderr!r}"
        )
    assert_no_leaks(proc, endpoint_url, label)
    with state.lock:
        if state.mutations:
            raise VerificationError(f"{label}: mutation RPC observed: {state.mutations}")

    try:
        out = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise VerificationError(f"{label}: stdout is not valid JSON: {exc}") from exc

    if not isinstance(out, dict):
        raise VerificationError(f"{label}: expected JSON object, got {type(out).__name__}")
    if out.get("provider") != expected_provider:
        raise VerificationError(f"{label}: wrong provider {out.get('provider')!r}")
    if out.get("read_only") is not True or out.get("writes_enabled") is not False:
        raise VerificationError(f"{label}: read_only/writes_enabled mismatch: {out!r}")
    if out.get("state") not in VALID_STATES:
        raise VerificationError(f"{label}: invalid state {out.get('state')!r}")
    if out.get("file_count") != expected_files:
        raise VerificationError(f"{label}: expected file_count={expected_files}, got {out.get('file_count')!r}")
    if out.get("selected_count") != expected_selected:
        raise VerificationError(f"{label}: expected selected_count={expected_selected}, got {out.get('selected_count')!r}")
    if out.get("selected_bytes") != expected_bytes:
        raise VerificationError(f"{label}: expected selected_bytes={expected_bytes}, got {out.get('selected_bytes')!r}")
    digest = out.get("manifest_sha256")
    if not isinstance(digest, str) or len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest):
        raise VerificationError(f"{label}: invalid manifest_sha256: {digest!r}")
    return out


def assert_refused(
    proc: subprocess.CompletedProcess[str], endpoint_url: str, label: str
) -> None:
    if proc.returncode == 0:
        raise VerificationError(
            f"{label}: expected nonzero exit, got 0; stdout={proc.stdout!r}"
        )
    assert_no_leaks(proc, endpoint_url, label)


def _deluge_rpc(
    port: int,
    method: str,
    params: list[object],
    session_token: str | None = None,
) -> tuple[int, dict[str, object], str | None]:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=COMMAND_TIMEOUT_SECS)
    try:
        headers = {"Content-Type": "application/json"}
        if session_token is not None:
            headers["Cookie"] = f"_session_id={session_token}"
        body = json.dumps({"id": 1, "method": method, "params": params})
        conn.request("POST", "/json", body=body, headers=headers)
        resp = conn.getresponse()
        payload = json.loads(resp.read().decode("utf-8"))
        new_token: str | None = None
        for hdr_val in resp.headers.get_all("Set-Cookie") or []:
            for part in hdr_val.split(";"):
                name, sep, value = part.strip().partition("=")
                if sep and name == "_session_id":
                    new_token = value
        return resp.status, payload, new_token
    finally:
        conn.close()


def verify_deluge_session_isolation(port: int, state: ServerState) -> None:
    status1, body1, tok1 = _deluge_rpc(port, "auth.login", [SECRETS["deluge"]])
    status2, body2, tok2 = _deluge_rpc(port, "auth.login", [SECRETS["deluge"]])
    if status1 != 200 or body1.get("result") is not True or not tok1:
        raise VerificationError(f"deluge_session_isolation: login 1 failed: {status1} {body1}")
    if status2 != 200 or body2.get("result") is not True or not tok2:
        raise VerificationError(f"deluge_session_isolation: login 2 failed: {status2} {body2}")
    if tok1 == tok2:
        raise VerificationError("deluge_session_isolation: expected distinct session tokens")

    del_status, del_body, _ = _deluge_rpc(port, "auth.delete_session", [], session_token=tok1)
    if del_status != 200 or del_body.get("result") is not True or del_body.get("error") is not None:
        raise VerificationError(f"deluge_session_isolation: delete 1 failed: {del_status} {del_body}")

    with state.lock:
        if tok1 in state.deluge_sessions or tok2 not in state.deluge_sessions:
            raise VerificationError("deluge_session_isolation: delete_session did not drop only current token")

    unauth_status, _, _ = _deluge_rpc(port, "web.connected", [], session_token=tok1)
    if unauth_status != 403:
        raise VerificationError(f"deluge_session_isolation: expected 403 for dropped token, got {unauth_status}")

    ok_status, ok_body, _ = _deluge_rpc(port, "web.connected", [], session_token=tok2)
    if ok_status != 200 or ok_body.get("result") is not True:
        raise VerificationError(f"deluge_session_isolation: remaining token failed: {ok_status} {ok_body}")

    del2_status, del2_body, _ = _deluge_rpc(port, "auth.delete_session", [], session_token=tok2)
    if del2_status != 200 or del2_body.get("result") is not True or del2_body.get("error") is not None:
        raise VerificationError(f"deluge_session_isolation: delete 2 failed: {del2_status} {del2_body}")

    re_del_status, _, _ = _deluge_rpc(port, "auth.delete_session", [], session_token=tok2)
    if re_del_status != 403:
        raise VerificationError(f"deluge_session_isolation: expected 403 for already-dropped token, got {re_del_status}")


def run_self_test() -> int:
    """Offline stdlib self-test for protocol fixtures and redaction guards (no binary required)."""
    # 1. XML-RPC value encoding and parsing round-trip.
    sample = [True, False, 42, 2**40, "a & b <c> > d", ["nested", 0]]
    parsed = _parse_xml_value(ET.fromstring(_xml_value(sample)))
    if parsed != sample:
        raise VerificationError(f"self_test_xml: round-trip mismatch: {parsed!r}")

    # 2. Isolated environment, disk-write guard, redaction guard, and report validators.
    with tempfile.TemporaryDirectory(prefix="monarr-transfer-check-selftest-") as tmp:
        root = Path(tmp)
        home_dir = root / "home"
        cwd = root / "cwd"
        home_dir.mkdir(mode=0o700)
        cwd.mkdir(mode=0o700)
        env = make_isolated_env(home_dir)
        if env["HOME"] != str(home_dir) or not env["XDG_CONFIG_HOME"].startswith(str(home_dir)):
            raise VerificationError("self_test_env: isolated HOME/XDG paths mismatch")
        assert_no_disk_work(cwd, home_dir, "self_test_clean_dirs")

        marker = cwd / "unexpected.tmp"
        marker.write_text("x", encoding="utf-8")
        try:
            assert_no_disk_work(cwd, home_dir, "self_test_dirty_dir")
        except VerificationError:
            pass
        else:
            raise VerificationError("self_test_dirty_dir: expected VerificationError")
        marker.unlink()

        good_json = json.dumps(
            {
                "provider": "aria2",
                "read_only": True,
                "writes_enabled": False,
                "state": "paused",
                "file_count": 2,
                "selected_count": 1,
                "selected_bytes": 1000,
                "manifest_sha256": "a" * 64,
            }
        )
        ok_proc = subprocess.CompletedProcess(
            ["monarr", "transfer-check"], 0, good_json, ""
        )
        clean_state = ServerState()
        assert_positive(
            ok_proc,
            "http://127.0.0.1:1/jsonrpc",
            "aria2",
            2,
            1,
            1000,
            clean_state,
            "self_test_positive",
        )

        # Writes enabled must be rejected.
        bad_write = subprocess.CompletedProcess(
            ["monarr", "transfer-check"],
            0,
            good_json.replace('"writes_enabled": false', '"writes_enabled": true'),
            "",
        )
        try:
            assert_positive(
                bad_write,
                "http://127.0.0.1:1/jsonrpc",
                "aria2",
                2,
                1,
                1000,
                clean_state,
                "self_test_writes_enabled",
            )
        except VerificationError:
            pass
        else:
            raise VerificationError("self_test_writes_enabled: expected VerificationError")

        # Sensitive token leak must be rejected.
        leaked = subprocess.CompletedProcess(
            ["monarr", "transfer-check"], 1, "", f"error: {SECRETS['deluge']}"
        )
        try:
            assert_refused(leaked, "http://127.0.0.1:1/json", "self_test_leak")
        except VerificationError:
            pass
        else:
            raise VerificationError("self_test_leak: expected leak detection")

        refused_ok = subprocess.CompletedProcess(
            ["monarr", "transfer-check"], 1, "", "transfer check held"
        )
        assert_refused(refused_ok, "http://127.0.0.1:1/json", "self_test_refused")

    # 3. Loopback fixture protocol & mutation-trap checks for all 4 providers.
    state = ServerState()
    server = _ThreadingHTTPServer(("127.0.0.1", 0), make_handler(state))
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        verify_deluge_session_isolation(port, state)

        # Deluge paused read + mutation trap.
        with state.lock:
            state.deluge_paused = True
        st, body, tok = _deluge_rpc(port, "auth.login", [SECRETS["deluge"]])
        if st != 200 or body.get("result") is not True or not tok:
            raise VerificationError("self_test_deluge: login failed")
        st, body, _ = _deluge_rpc(
            port,
            "core.get_torrent_status",
            [DELUGE_HASH, ["hash", "paused", "state", "files", "file_priorities"], False],
            session_token=tok,
        )
        res = body.get("result")
        if st != 200 or not isinstance(res, dict) or res.get("paused") is not True or res.get("state") != "Paused":
            raise VerificationError(f"self_test_deluge: unexpected paused status {body!r}")
        st, mut_body, _ = _deluge_rpc(
            port, "core.resume_torrent", [[DELUGE_HASH]], session_token=tok
        )
        if st != 200 or mut_body.get("error") != "forbidden":
            raise VerificationError("self_test_deluge: mutation was not rejected")
        _deluge_rpc(port, "auth.delete_session", [], session_token=tok)

        # aria2 read + mutation trap.
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=COMMAND_TIMEOUT_SECS)
        try:
            conn.request(
                "POST",
                "/jsonrpc",
                body=json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": "st1",
                        "method": "aria2.tellStatus",
                        "params": [f"token:{SECRETS['aria2']}", ARIA2_GID],
                    }
                ),
                headers={"Content-Type": "application/json"},
            )
            resp = conn.getresponse()
            a_body = json.loads(resp.read().decode("utf-8"))
            if resp.status != 200 or a_body["result"]["gid"] != ARIA2_GID:
                raise VerificationError(f"self_test_aria2: unexpected reply {a_body!r}")

            conn.request(
                "POST",
                "/jsonrpc",
                body=json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": "st2",
                        "method": "aria2.unpause",
                        "params": [f"token:{SECRETS['aria2']}", ARIA2_GID],
                    }
                ),
                headers={"Content-Type": "application/json"},
            )
            resp = conn.getresponse()
            mut_a = json.loads(resp.read().decode("utf-8"))
            if resp.status != 200 or mut_a.get("error", {}).get("message") != "forbidden":
                raise VerificationError("self_test_aria2: mutation was not rejected")

            # rTorrent Basic Auth + read + mutation trap.
            auth = base64.b64encode(
                f"{RTORRENT_ACCOUNT}:{SECRETS['rtorrent']}".encode("utf-8")
            ).decode("ascii")
            conn.request(
                "POST",
                "/RPC2",
                body=f'<?xml version="1.0"?><methodCall><methodName>d.hash</methodName><params><param>{_xml_value(RTORRENT_HASH)}</param></params></methodCall>',
                headers={"Content-Type": "text/xml", "Authorization": f"Basic {auth}"},
            )
            resp = conn.getresponse()
            rt_xml = resp.read().decode("utf-8")
            if resp.status != 200 or RTORRENT_HASH not in rt_xml:
                raise VerificationError("self_test_rtorrent: d.hash failed")

            conn.request(
                "POST",
                "/RPC2",
                body=f'<?xml version="1.0"?><methodCall><methodName>d.start</methodName><params><param>{_xml_value(RTORRENT_HASH)}</param></params></methodCall>',
                headers={"Content-Type": "text/xml", "Authorization": f"Basic {auth}"},
            )
            resp = conn.getresponse()
            _ = resp.read()
            if resp.status != 403:
                raise VerificationError(f"self_test_rtorrent: expected 403 on d.start, got {resp.status}")

            # slskd auth + read.
            conn.request(
                "GET",
                f"/api/v0/transfers/downloads/{SLSKD_PEER}/{SLSKD_UUID}",
                headers={"X-API-Key": SECRETS["slskd"]},
            )
            resp = conn.getresponse()
            sl_body = json.loads(resp.read().decode("utf-8"))
            if resp.status != 200 or sl_body.get("id") != SLSKD_UUID:
                raise VerificationError("self_test_slskd: GET download failed")
        finally:
            conn.close()

        with state.lock:
            expected_muts = {"deluge:core.resume_torrent", "aria2:aria2.unpause", "rtorrent:d.start"}
            if not expected_muts.issubset(set(state.mutations)):
                raise VerificationError(
                    f"self_test_mutations: expected {sorted(expected_muts)} in {state.mutations}"
                )
            if state.deluge_sessions:
                raise VerificationError(f"self_test_deluge: lingering sessions {state.deluge_sessions}")
    finally:
        server.shutdown()
        server.server_close()

    print("PASS verify_transfer_check --self-test")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify `monarr transfer-check` against loopback fixtures."
    )
    parser.add_argument(
        "--binary",
        required=False,
        help="Absolute path to the compiled monarr binary.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline stdlib fixture and guard self-tests without requiring --binary.",
    )
    args = parser.parse_args(argv)

    if args.self_test:
        rc = run_self_test()
        if rc != 0 or not args.binary:
            return rc

    if not args.binary:
        parser.error("--binary is required unless --self-test is specified")

    binary = Path(args.binary)
    if not binary.is_absolute():
        raise SystemExit(f"--binary must be an absolute path: {binary}")
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise SystemExit(f"--binary is not an executable file: {binary}")

    state = ServerState()
    server = _ThreadingHTTPServer(("127.0.0.1", 0), make_handler(state))
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()

    try:
        base_url = f"http://127.0.0.1:{port}"
        with tempfile.TemporaryDirectory(prefix="monarr-transfer-check-") as tmp:
            root = Path(tmp)
            os.chmod(root, 0o700)
            home_dir = root / "home"
            cwd = root / "cwd"
            home_dir.mkdir(mode=0o700)
            cwd.mkdir(mode=0o700)
            env = make_isolated_env(home_dir)

            positive_cases = [
                (
                    "deluge",
                    f"{base_url}/json",
                    {
                        "provider": "deluge",
                        "instance": "deluge-smoke",
                        "endpoint": f"{base_url}/json",
                        "job_id": DELUGE_HASH,
                        "secret": SECRETS["deluge"],
                    },
                    2,
                    1,
                    2048,
                ),
                (
                    "aria2",
                    f"{base_url}/jsonrpc",
                    {
                        "provider": "aria2",
                        "instance": "aria2-smoke",
                        "endpoint": f"{base_url}/jsonrpc",
                        "job_id": ARIA2_GID,
                        "secret": SECRETS["aria2"],
                    },
                    2,
                    1,
                    1000,
                ),
                (
                    "rtorrent",
                    f"{base_url}/RPC2",
                    {
                        "provider": "rtorrent",
                        "instance": "rtorrent-smoke",
                        "endpoint": f"{base_url}/RPC2",
                        "job_id": RTORRENT_HASH,
                        "secret": SECRETS["rtorrent"],
                        "account": RTORRENT_ACCOUNT,
                    },
                    2,
                    1,
                    4096,
                ),
                (
                    "slskd",
                    f"{base_url}/api/v0",
                    {
                        "provider": "slskd",
                        "instance": "slskd-smoke",
                        "endpoint": f"{base_url}/api/v0",
                        "job_id": SLSKD_UUID,
                        "secret": SECRETS["slskd"],
                        "peer": SLSKD_PEER,
                    },
                    1,
                    1,
                    8192,
                ),
            ]

            aria2_digest = ""
            for prov, ep, target, files_n, sel_n, sel_b in positive_cases:
                proc = run_transfer_check(binary, json.dumps(target).encode("utf-8"), cwd, env)
                out = assert_positive(proc, ep, prov, files_n, sel_n, sel_b, state, f"positive_{prov}")
                assert_no_disk_work(cwd, home_dir, f"positive_{prov}")
                if prov == "aria2":
                    aria2_digest = str(out["manifest_sha256"])
                print(f"PASS positive_{prov}")

            # Positive: paused Deluge two-reopen stability with writes disabled
            with state.lock:
                state.deluge_paused = True
            deluge_paused_base = {
                "provider": "deluge",
                "instance": "deluge-paused",
                "endpoint": f"{base_url}/json",
                "job_id": DELUGE_HASH,
                "secret": SECRETS["deluge"],
            }
            p1 = run_transfer_check(binary, json.dumps(deluge_paused_base).encode("utf-8"), cwd, env)
            o1 = assert_positive(p1, f"{base_url}/json", "deluge", 2, 1, 2048, state, "positive_deluge_paused_1")
            p2 = run_transfer_check(binary, json.dumps(deluge_paused_base).encode("utf-8"), cwd, env)
            o2 = assert_positive(p2, f"{base_url}/json", "deluge", 2, 1, 2048, state, "positive_deluge_paused_2")
            if o1.get("state") != "paused" or o1 != o2:
                raise VerificationError(f"positive_deluge_paused_reopen: mismatch {o1!r} vs {o2!r}")
            with state.lock:
                state.deluge_paused = False
            assert_no_disk_work(cwd, home_dir, "positive_deluge_paused_reopen")
            print("PASS positive_deluge_paused_reopen")

            # Pin match on aria2
            aria2_ep = f"{base_url}/jsonrpc"
            aria2_base = {
                "provider": "aria2",
                "instance": "aria2-smoke",
                "endpoint": aria2_ep,
                "job_id": ARIA2_GID,
                "secret": SECRETS["aria2"],
            }
            pinned = dict(aria2_base, expected_manifest_sha256=aria2_digest)
            proc = run_transfer_check(binary, json.dumps(pinned).encode("utf-8"), cwd, env)
            assert_positive(proc, aria2_ep, "aria2", 2, 1, 1000, state, "positive_aria2_pinned")
            assert_no_disk_work(cwd, home_dir, "positive_aria2_pinned")
            print("PASS positive_aria2_pinned")

            # Negative: unknown field / mutation request (must make 0 server calls)
            with state.lock:
                calls_before = len(state.calls)
            unknown_field = dict(aria2_base, action="resume")
            proc = run_transfer_check(binary, json.dumps(unknown_field).encode("utf-8"), cwd, env)
            assert_refused(proc, aria2_ep, "negative_unknown_field")
            with state.lock:
                if len(state.calls) != calls_before:
                    raise VerificationError("negative_unknown_field: unexpected server calls")
            print("PASS negative_unknown_field")

            # Negative: non-loopback endpoint (must make 0 server calls)
            non_loopback = dict(aria2_base, endpoint="http://192.0.2.10:6800/jsonrpc")
            proc = run_transfer_check(binary, json.dumps(non_loopback).encode("utf-8"), cwd, env)
            assert_refused(proc, "http://192.0.2.10:6800/jsonrpc", "negative_non_loopback")
            print("PASS negative_non_loopback")

            # Negative: mismatched expected_manifest_sha256
            bad_pin = dict(aria2_base, expected_manifest_sha256="0" * 64)
            proc = run_transfer_check(binary, json.dumps(bad_pin).encode("utf-8"), cwd, env)
            assert_refused(proc, aria2_ep, "negative_manifest_mismatch")
            print("PASS negative_manifest_mismatch")

            # Negative: mismatched expected_manifest_sha256 on deluge (must still delete session)
            deluge_ep = f"{base_url}/json"
            deluge_base = {
                "provider": "deluge",
                "instance": "deluge-smoke",
                "endpoint": deluge_ep,
                "job_id": DELUGE_HASH,
                "secret": SECRETS["deluge"],
            }
            with state.lock:
                logins_before = state.deluge_login_successes
                deletes_before = state.deluge_session_deletes
            bad_deluge_pin = dict(deluge_base, expected_manifest_sha256="0" * 64)
            proc = run_transfer_check(binary, json.dumps(bad_deluge_pin).encode("utf-8"), cwd, env)
            assert_refused(proc, deluge_ep, "negative_deluge_manifest_mismatch")
            with state.lock:
                if state.deluge_login_successes != logins_before + 2:
                    raise VerificationError(
                        "negative_deluge_manifest_mismatch: expected 2 successful deluge logins, "
                        f"got {state.deluge_login_successes - logins_before}"
                    )
                if state.deluge_session_deletes != deletes_before + 2:
                    raise VerificationError(
                        "negative_deluge_manifest_mismatch: expected 2 auth.delete_session calls "
                        f"after later failure, got {state.deluge_session_deletes - deletes_before}"
                    )
                if state.deluge_sessions:
                    raise VerificationError(
                        f"negative_deluge_manifest_mismatch: lingering deluge sessions: {sorted(state.deluge_sessions)}"
                    )
            print("PASS negative_deluge_manifest_mismatch")

            # Regression: deluge auth.delete_session drops only current token
            verify_deluge_session_isolation(port, state)
            print("PASS regression_deluge_session_isolation")

            # Negative: auth mismatch across all providers
            for prov, ep, target, *_ in positive_cases:
                bad_auth = dict(target, secret="wrong-synthetic-secret")
                proc = run_transfer_check(binary, json.dumps(bad_auth).encode("utf-8"), cwd, env)
                assert_refused(proc, ep, f"negative_auth_{prov}")
                print(f"PASS negative_auth_{prov}")

            # Negative: duplicate normalized paths
            with state.lock:
                state.aria2 = Aria2Behavior(duplicate_paths=True)
            proc = run_transfer_check(binary, json.dumps(aria2_base).encode("utf-8"), cwd, env)
            assert_refused(proc, aria2_ep, "negative_duplicate_paths")
            print("PASS negative_duplicate_paths")

            # Negative: unsafe traversal path
            with state.lock:
                state.aria2 = Aria2Behavior(unsafe_path=True)
            proc = run_transfer_check(binary, json.dumps(aria2_base).encode("utf-8"), cwd, env)
            assert_refused(proc, aria2_ep, "negative_unsafe_path")
            print("PASS negative_unsafe_path")

            # Negative: changing output identity between the two probes
            with state.lock:
                state.aria2 = Aria2Behavior(session_ids=["sess-aria2-01", "sess-aria2-02"])
                state.aria2_session_calls = 0
            proc = run_transfer_check(binary, json.dumps(aria2_base).encode("utf-8"), cwd, env)
            assert_refused(proc, aria2_ep, "negative_changing_identity")
            print("PASS negative_changing_identity")

            assert_no_disk_work(cwd, home_dir, "final")
            with state.lock:
                if state.mutations:
                    raise VerificationError(f"final: mutation RPC observed: {state.mutations}")
                if state.deluge_sessions:
                    raise VerificationError(
                        f"final: lingering deluge sessions: {sorted(state.deluge_sessions)}"
                    )
                if (
                    state.deluge_login_successes == 0
                    or state.deluge_session_deletes != state.deluge_login_successes
                ):
                    raise VerificationError(
                        "final: deluge session count mismatch: "
                        f"logins={state.deluge_login_successes}, "
                        f"deletes={state.deluge_session_deletes}"
                    )
    finally:
        server.shutdown()
        server.server_close()

    print("ALL transfer-check verifications passed.")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except VerificationError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        raise SystemExit(1)
