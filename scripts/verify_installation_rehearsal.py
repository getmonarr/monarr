#!/usr/bin/env python3
"""Bounded offline disposable P17-B installation and recovery rehearsal for Monarr.

Exercises:
1. Fresh install (`init-config`, `check`, `modules`, `serve`, `/livez`, `/readyz`).
2. CLI `local_status` Unix socket queries (`status`, `modules`) while daemon owns SQLite.
3. Loopback prefix-stripping HTTP proxy rejecting non-prefix paths.
4. Auth enforcement (invalid Bearer / login / session refused) + admin `/api/v1/status` & `/api/v1/modules`.
5. Static UI asset verification by SHA-256 short content hash (`ETag` and asset manifest links).
6. Session login and `Set-Cookie` `Path=` rewrite under prefix (or named hold if `requests` unavailable).
7. Authenticated MCP HTTP `initialize` and `tools/list` (or named hold if `mcp` unavailable).
8. Graceful `SIGTERM` shutdown and restart over the populated SQLite DB, verifying persisted state.

Strictly offline and loopback-only (`127.0.0.1`). Uses disposable temporary directories and
ephemeral generated credentials; never passes secrets in CLI arguments or prints private paths.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import http.client
import http.server
import json
import os
import re
import secrets
import shutil
import signal
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from dataclasses import dataclass, field
from typing import Any
from urllib import parse as urlparse

DEFAULT_PREFIX = "/monarr"
DEFAULT_TIMEOUT_SECS = 20.0
MCP_PROTOCOL_VERSION = "2024-11-05"
VAULT_FIXTURE_KEY = "web.seerr_compat_api_key"
VAULT_MASK_PREFIX = "\u2022\u2022\u2022\u2022"
PROXY_ENV_VARS = (
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "http_proxy",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
)
HOP_BY_HOP_HEADERS = frozenset(
    {
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailers",
        "transfer-encoding",
        "upgrade",
        "proxy-connection",
    }
)


class StageFailure(RuntimeError):
    """Raised when a specific rehearsal stage fails an assertion."""

    def __init__(self, stage: str, message: str) -> None:
        super().__init__(f"[{stage}] {message}")
        self.stage = stage
        self.message = message


def short_hash(raw: bytes) -> str:
    """Match `crates/monarr-web/ui_bundle.rs::short_hash` (first 8 bytes of SHA-256, hex)."""
    return hashlib.sha256(raw).hexdigest()[:16]


def normalize_prefix(prefix: str) -> str:
    trimmed = "/" + prefix.strip().strip("/")
    if trimmed == "/":
        raise ValueError("prefix must be non-empty (e.g. '/monarr')")
    return trimmed


def strip_prefix_path(raw_path: str, prefix: str) -> str | None:
    """Strip `prefix` from request path, or return None if path does not match `prefix`."""
    norm = normalize_prefix(prefix)
    parsed = urlparse.urlsplit(raw_path)
    path = parsed.path or "/"
    if path == norm:
        stripped = "/"
    elif path.startswith(norm + "/"):
        stripped = path[len(norm) :]
        if not stripped.startswith("/"):
            stripped = "/" + stripped
    else:
        return None
    if parsed.query:
        return f"{stripped}?{parsed.query}"
    return stripped


def rewrite_set_cookie_path(cookie_header: str, prefix: str) -> str:
    """Rewrite `Path=/...` in a `Set-Cookie` header to include the ingress `prefix`."""
    norm = normalize_prefix(prefix)

    def _repl(match: re.Match[str]) -> str:
        lead = match.group(1)
        orig_path = match.group(2).strip()
        if not orig_path.startswith("/"):
            orig_path = "/" + orig_path
        if orig_path == norm or orig_path.startswith(norm + "/"):
            new_path = orig_path
        elif orig_path == "/":
            new_path = norm + "/"
        else:
            new_path = norm + orig_path
        return f"{lead}{new_path}"

    return re.sub(r"(?i)(;\s*Path=)([^;]+)", _repl, cookie_header)


def rewrite_location_header(location: str, prefix: str) -> str:
    """Rewrite relative `Location: /...` redirects to include `prefix`."""
    norm = normalize_prefix(prefix)
    if location.startswith("/") and not location.startswith("//"):
        if location == norm or location.startswith(norm + "/"):
            return location
        return norm + location
    return location


def pick_free_loopback_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def sanitized_subprocess_env(config_path: str) -> dict[str, str]:
    env = dict(os.environ)
    for var in PROXY_ENV_VARS:
        env.pop(var, None)
    env["NO_PROXY"] = "127.0.0.1,localhost"
    env["no_proxy"] = "127.0.0.1,localhost"
    env["MONARR_CONFIG"] = config_path
    return env


def build_disposable_toml(
    data_dir: str,
    bind_addr: str,
    auth_token: str,
    *,
    enable_requests: bool = False,
) -> str:
    """Build a minimal loopback-only `monarr.toml` with disposable paths and ephemeral token."""
    req_flag = "true" if enable_requests else "false"
    return (
        "[general]\n"
        'instance_name = "monarr-rehearsal"\n'
        f'data_dir = "{data_dir}"\n'
        'log_level = "info"\n'
        "log_json = false\n"
        "shutdown_timeout_secs = 5\n"
        "lock_runtime_mutations = false\n"
        "\n"
        "[modules]\n"
        "web = true\n"
        "mcp = true\n"
        f"requests = {req_flag}\n"
        "\n"
        "[web]\n"
        f'bind_addr = "{bind_addr}"\n'
        "enable_ui = true\n"
        "enable_mcp_http = true\n"
        "auth_bypass_local_lan = false\n"
        "trusted_proxy_hops = 0\n"
        "cookie_secure = false\n"
        f'auth_token = "{auth_token}"\n'
        "\n"
        "[mcp]\n"
        "enable_stdio = true\n"
        "enable_http = true\n"
        'http_path = "/mcp"\n'
        "read_only = false\n"
        "\n"
        "[storage]\n"
        f'download_roots = ["{os.path.join(data_dir, "downloads")}"]\n'
        f'media_roots = ["{os.path.join(data_dir, "media")}"]\n'
        f'staging_dir = "{os.path.join(data_dir, "staging")}"\n'
    )


class _ThreadingHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class PrefixStripProxyServer:
    """Loopback-only prefix-stripping HTTP reverse proxy for P17-B ingress rehearsal."""

    def __init__(self, backend_port: int, prefix: str = DEFAULT_PREFIX, timeout: float = 10.0) -> None:
        self.backend_port = backend_port
        self.prefix = normalize_prefix(prefix)
        self.timeout = timeout
        self.rejected_non_prefix_count = 0
        self.forwarded_count = 0
        self._lock = threading.Lock()
        self._server: _ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self.port: int = 0

    def __enter__(self) -> "PrefixStripProxyServer":
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: Any) -> None:
                return

            def _handle(self) -> None:
                stripped = strip_prefix_path(self.path, parent.prefix)
                if stripped is None:
                    with parent._lock:
                        parent.rejected_non_prefix_count += 1
                    payload = json.dumps(
                        {"error": "non-prefix path rejected by ingress proxy"}
                    ).encode("utf-8")
                    self.send_response(404)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.send_header("Connection", "close")
                    self.end_headers()
                    if self.command != "HEAD":
                        self.wfile.write(payload)
                    return

                with parent._lock:
                    parent.forwarded_count += 1

                content_length = int(self.headers.get("Content-Length", "0") or "0")
                req_body = self.rfile.read(content_length) if content_length > 0 else None

                fwd_headers: dict[str, str] = {}
                for k, v in self.headers.items():
                    kl = k.lower()
                    if kl in HOP_BY_HOP_HEADERS or kl == "host" or kl == "content-length":
                        continue
                    fwd_headers[k] = v
                fwd_headers["Host"] = f"127.0.0.1:{parent.backend_port}"
                fwd_headers["X-Forwarded-Prefix"] = parent.prefix
                fwd_headers["Connection"] = "close"

                conn = http.client.HTTPConnection("127.0.0.1", parent.backend_port, timeout=parent.timeout)
                try:
                    conn.request(self.command, stripped, body=req_body, headers=fwd_headers)
                    resp = conn.getresponse()
                    resp_body = resp.read()
                    self.send_response(resp.status)
                    for hdr_name, hdr_val in resp.getheaders():
                        hl = hdr_name.lower()
                        if hl in HOP_BY_HOP_HEADERS or hl == "content-length":
                            continue
                        if hl == "set-cookie":
                            hdr_val = rewrite_set_cookie_path(hdr_val, parent.prefix)
                        elif hl == "location":
                            hdr_val = rewrite_location_header(hdr_val, parent.prefix)
                        self.send_header(hdr_name, hdr_val)
                    self.send_header("Content-Length", str(len(resp_body)))
                    self.send_header("Connection", "close")
                    self.end_headers()
                    if self.command != "HEAD":
                        self.wfile.write(resp_body)
                finally:
                    conn.close()

            def do_GET(self) -> None:
                self._handle()

            def do_HEAD(self) -> None:
                self._handle()

            def do_POST(self) -> None:
                self._handle()

            def do_PUT(self) -> None:
                self._handle()

            def do_PATCH(self) -> None:
                self._handle()

            def do_DELETE(self) -> None:
                self._handle()

        self._server = _ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = int(self._server.server_address[1])
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
        if self._thread is not None:
            self._thread.join(timeout=3.0)


@dataclass
class HttpResponse:
    status: int
    headers: list[tuple[str, str]]
    body: bytes

    def get_headers(self, name: str) -> list[str]:
        target = name.lower()
        return [v for k, v in self.headers if k.lower() == target]

    def get_header(self, name: str) -> str | None:
        vals = self.get_headers(name)
        return vals[0] if vals else None

    def json(self) -> Any:
        return json.loads(self.body.decode("utf-8"))


def http_call(
    port: int,
    method: str,
    path: str,
    *,
    headers: dict[str, str] | None = None,
    json_body: Any = None,
    timeout: float = 10.0,
) -> HttpResponse:
    req_headers = dict(headers or {})
    body_bytes: bytes | None = None
    if json_body is not None:
        body_bytes = json.dumps(json_body).encode("utf-8")
        req_headers.setdefault("Content-Type", "application/json")
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        conn.request(method, path, body=body_bytes, headers=req_headers)
        resp = conn.getresponse()
        raw = resp.read()
        return HttpResponse(status=resp.status, headers=resp.getheaders(), body=raw)
    finally:
        conn.close()


def run_cli(
    binary: str,
    config_path: str,
    args: list[str],
    *,
    timeout: float,
    stage: str,
    stdin_text: str | None = None,
) -> tuple[int, str, str]:
    cmd = [binary, "--config", config_path, *args]
    try:
        proc = subprocess.run(
            cmd,
            env=sanitized_subprocess_env(config_path),
            input=stdin_text,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise StageFailure(stage, f"CLI command timed out after {timeout:.1f}s: {' '.join(args)}") from exc
    return proc.returncode, proc.stdout, proc.stderr


def wait_for_daemon_ready(port: int, proc: subprocess.Popen[str], timeout: float, stage: str) -> None:
    deadline = time.monotonic() + timeout
    last_err = "listener did not respond"
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise StageFailure(stage, f"daemon exited early with code {proc.returncode}")
        try:
            live = http_call(port, "GET", "/livez", timeout=1.5)
            ready = http_call(port, "GET", "/readyz", timeout=1.5)
            if live.status == 200 and ready.status == 200:
                payload = ready.json()
                if payload.get("status") == "ok":
                    return
                last_err = f"/readyz status={payload.get('status')!r}"
            else:
                last_err = f"/livez={live.status} /readyz={ready.status}"
        except Exception as exc:
            last_err = type(exc).__name__
        time.sleep(0.15)
    raise StageFailure(stage, f"daemon readiness timed out after {timeout:.1f}s ({last_err})")


def stop_daemon(proc: subprocess.Popen[str], timeout: float, stage: str) -> int:
    if proc.poll() is None:
        proc.send_signal(signal.SIGTERM)
        try:
            rc = proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5.0)
            raise StageFailure(stage, f"daemon did not exit within {timeout:.1f}s on SIGTERM")
    else:
        rc = proc.returncode or 0
    if rc != 0:
        raise StageFailure(stage, f"daemon exited with non-zero code {rc}")
    return rc


def parse_json_stdout(stdout: str, stage: str, label: str) -> Any:
    try:
        return json.loads(stdout)
    except json.JSONDecodeError as exc:
        raise StageFailure(stage, f"{label} did not emit valid JSON: {exc}") from exc


def verify_cli_socket(binary: str, config_path: str, timeout: float, stage: str) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    rc_st, out_st, err_st = run_cli(binary, config_path, ["status"], timeout=timeout, stage=stage)
    if rc_st != 0:
        raise StageFailure(stage, f"`monarr status` failed (rc={rc_st}): {err_st.strip()[:240]}")
    st_payload = parse_json_stdout(out_st, stage, "monarr status")
    status_obj = st_payload.get("status")
    if not isinstance(status_obj, dict):
        raise StageFailure(stage, "CLI status response missing 'status' object")
    if str(status_obj.get("db_journal_mode", "")).lower() != "wal":
        raise StageFailure(stage, f"expected db_journal_mode='wal', got {status_obj.get('db_journal_mode')!r}")

    rc_mod, out_mod, err_mod = run_cli(binary, config_path, ["modules"], timeout=timeout, stage=stage)
    if rc_mod != 0:
        raise StageFailure(stage, f"`monarr modules` failed (rc={rc_mod}): {err_mod.strip()[:240]}")
    mod_payload = parse_json_stdout(out_mod, stage, "monarr modules")
    mods = mod_payload.get("modules")
    if not isinstance(mods, list) or not mods:
        raise StageFailure(stage, "CLI modules response missing non-empty 'modules' list")
    return status_obj, mods


def verify_proxy_auth_and_admin(proxy_port: int, prefix: str, auth_token: str, stage: str) -> dict[str, Any]:
    # 1. Non-prefix paths must be rejected at the proxy without reaching Monarr.
    for bad_path in ("/", "/api/v1/status", f"{prefix}-other/api/v1/status"):
        resp = http_call(proxy_port, "GET", bad_path, headers={"Authorization": f"Bearer {auth_token}"})
        if resp.status != 404:
            raise StageFailure(stage, f"non-prefix path {bad_path!r} returned {resp.status}, expected 404")

    # 2. Unauthenticated and invalid credentials must be refused.
    for label, hdrs in (
        ("unauthenticated", {}),
        ("invalid_bearer", {"Authorization": "Bearer invalid-rehearsal-token"}),
    ):
        for route in ("/api/v1/status", "/api/v1/modules"):
            resp = http_call(proxy_port, "GET", f"{prefix}{route}", headers=hdrs)
            if resp.status != 401:
                raise StageFailure(stage, f"{label} GET {route} returned {resp.status}, expected 401")

    # 3. Valid Bearer token succeeds.
    auth_hdr = {"Authorization": f"Bearer {auth_token}"}
    st_resp = http_call(proxy_port, "GET", f"{prefix}/api/v1/status", headers=auth_hdr)
    if st_resp.status != 200:
        raise StageFailure(stage, f"authenticated GET /api/v1/status returned {st_resp.status}")
    st_json = st_resp.json()
    if str(st_json.get("db_journal_mode", "")).lower() != "wal":
        raise StageFailure(stage, f"HTTP status db_journal_mode={st_json.get('db_journal_mode')!r}")

    mod_resp = http_call(proxy_port, "GET", f"{prefix}/api/v1/modules", headers=auth_hdr)
    if mod_resp.status != 200:
        raise StageFailure(stage, f"authenticated GET /api/v1/modules returned {mod_resp.status}")
    mod_json = mod_resp.json()
    if not isinstance(mod_json.get("modules"), list) or not mod_json["modules"]:
        raise StageFailure(stage, "HTTP /api/v1/modules returned empty modules list")

    return {"status": st_json, "modules": mod_json["modules"]}


def verify_static_ui_assets(
    proxy_port: int,
    prefix: str,
    repo_root: str | None,
    stage: str,
) -> dict[str, str]:
    routes = {
        "index_html": ("/", None),
        "monarr_ui_css": ("/assets/monarr-ui.css", os.path.join("crates", "monarr-web", "src", "ui", "dist", "monarr_ui.css")),
        "monarr_ui_js": ("/assets/monarr-ui.js", os.path.join("crates", "monarr-web", "src", "ui", "dist", "monarr_ui.js")),
        "monarr_ui_wasm": ("/assets/monarr-ui.wasm", os.path.join("crates", "monarr-web", "src", "ui", "dist", "monarr_ui_bg.wasm")),
        "monarr_boot_js": ("/assets/monarr-boot.js", None),
        "monarr_player_js": ("/assets/monarr-player.js", os.path.join("crates", "monarr-web", "src", "ui", "player.js")),
    }
    hashes: dict[str, str] = {}
    texts: dict[str, str] = {}

    for key, (route, rel_src) in routes.items():
        resp = http_call(proxy_port, "GET", f"{prefix}{route}")
        if resp.status != 200:
            raise StageFailure(stage, f"GET {route} returned {resp.status}")
        etag = (resp.get_header("ETag") or "").strip().strip('"')
        computed = short_hash(resp.body)
        if etag != computed:
            raise StageFailure(stage, f"{route} ETag {etag!r} != short_hash(body) {computed!r}")
        hashes[key] = computed

        # Also verify gzip-negotiated response decompresses to the identical content hash.
        gz_resp = http_call(proxy_port, "GET", f"{prefix}{route}", headers={"Accept-Encoding": "gzip"})
        if gz_resp.status != 200:
            raise StageFailure(stage, f"gzip GET {route} returned {gz_resp.status}")
        if (gz_resp.get_header("Content-Encoding") or "").lower() == "gzip":
            plain = gzip.decompress(gz_resp.body)
            if short_hash(plain) != computed:
                raise StageFailure(stage, f"{route} gzip-decompressed hash mismatch")

        if rel_src and repo_root:
            src_path = os.path.join(repo_root, rel_src)
            if os.path.isfile(src_path):
                with open(src_path, "rb") as fh:
                    disk_hash = short_hash(fh.read())
                if disk_hash != computed:
                    raise StageFailure(stage, f"{route} served hash {computed} != repo source hash {disk_hash}")

        if key in ("index_html", "monarr_boot_js"):
            texts[key] = resp.body.decode("utf-8", "replace")

    html = texts["index_html"]
    for ref in (
        f"/assets/monarr-ui.css?v={hashes['monarr_ui_css']}",
        f"/assets/monarr-boot.js?v={hashes['monarr_boot_js']}",
    ):
        if ref not in html:
            raise StageFailure(stage, f"index.html missing expected versioned asset reference {ref!r}")

    boot_js = texts["monarr_boot_js"]
    for ref in (
        f"/assets/monarr-ui.js?v={hashes['monarr_ui_js']}",
        f"/assets/monarr-player.js?v={hashes['monarr_player_js']}",
        f"/assets/monarr-ui.wasm?v={hashes['monarr_ui_wasm']}",
    ):
        if ref not in boot_js:
            raise StageFailure(stage, f"monarr-boot.js missing expected versioned asset reference {ref!r}")

    return hashes


def verify_mcp_http(
    proxy_port: int,
    prefix: str,
    auth_token: str,
    stage: str,
    holds: dict[str, str],
) -> dict[str, Any] | None:
    mcp_url = f"{prefix}/mcp"
    unauth = http_call(
        proxy_port,
        "POST",
        mcp_url,
        json_body={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
    )
    if unauth.status == 404:
        holds["mcp_http"] = "HOLD: MCP HTTP endpoint disabled or not compiled (404)"
        return None
    if unauth.status != 401:
        raise StageFailure(stage, f"unauthenticated POST /mcp returned {unauth.status}, expected 401")

    auth_hdr = {"Authorization": f"Bearer {auth_token}"}
    init_resp = http_call(
        proxy_port,
        "POST",
        mcp_url,
        headers=auth_hdr,
        json_body={
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "monarr-rehearsal", "version": "0.1.0"},
            },
        },
    )
    if init_resp.status == 503 and init_resp.get_header("x-monarr-module-unavailable") == "1":
        state = init_resp.get_header("x-monarr-module-state") or "unavailable"
        holds["mcp_http"] = f"HOLD: mcp module {state} in this build"
        return None
    if init_resp.status != 200:
        raise StageFailure(stage, f"MCP initialize returned {init_resp.status}")
    init_json = init_resp.json()
    result = init_json.get("result") or {}
    if result.get("protocolVersion") != MCP_PROTOCOL_VERSION:
        raise StageFailure(stage, f"MCP protocolVersion={result.get('protocolVersion')!r}")
    if (result.get("serverInfo") or {}).get("name") != "monarr":
        raise StageFailure(stage, f"MCP serverInfo.name={(result.get('serverInfo') or {}).get('name')!r}")

    tools_resp = http_call(
        proxy_port,
        "POST",
        mcp_url,
        headers=auth_hdr,
        json_body={"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
    )
    if tools_resp.status != 200:
        raise StageFailure(stage, f"MCP tools/list returned {tools_resp.status}")
    tools = ((tools_resp.json().get("result") or {}).get("tools")) or []
    tool_names = {t.get("name") for t in tools if isinstance(t, dict)}
    for required in ("monarr_status", "monarr_modules_list"):
        if required not in tool_names:
            raise StageFailure(stage, f"MCP tools/list missing required tool {required!r}")
    return {"protocolVersion": result.get("protocolVersion"), "tool_count": len(tools)}


def verify_session_login_and_cookie(
    proxy_port: int,
    prefix: str,
    username: str,
    password: str,
    stage: str,
) -> str:
    bad_login = http_call(
        proxy_port,
        "POST",
        f"{prefix}/api/v1/auth/login",
        json_body={"username": username, "password": password + "-wrong"},
    )
    if bad_login.status != 401:
        raise StageFailure(stage, f"invalid session login returned {bad_login.status}, expected 401")

    login_resp = http_call(
        proxy_port,
        "POST",
        f"{prefix}/api/v1/auth/login",
        json_body={"username": username, "password": password},
    )
    if login_resp.status != 200:
        raise StageFailure(stage, f"valid session login returned {login_resp.status}")

    set_cookies = login_resp.get_headers("Set-Cookie")
    session_cookie_hdr = next((c for c in set_cookies if c.startswith("monarr_session=")), None)
    if not session_cookie_hdr:
        raise StageFailure(stage, "login response missing Set-Cookie: monarr_session=...")
    expected_path_attr = f"Path={normalize_prefix(prefix)}/"
    if expected_path_attr not in session_cookie_hdr:
        raise StageFailure(stage, f"proxy did not rewrite cookie Path to {expected_path_attr!r}")

    cookie_pair = session_cookie_hdr.split(";", 1)[0]
    me_resp = http_call(proxy_port, "GET", f"{prefix}/api/v1/auth/me", headers={"Cookie": cookie_pair})
    if me_resp.status != 200 or not me_resp.json().get("authenticated"):
        raise StageFailure(stage, "session cookie failed /api/v1/auth/me check")

    st_resp = http_call(proxy_port, "GET", f"{prefix}/api/v1/status", headers={"Cookie": cookie_pair})
    if st_resp.status != 200:
        raise StageFailure(stage, f"session cookie failed /api/v1/status ({st_resp.status})")

    bad_cookie_st = http_call(
        proxy_port,
        "GET",
        f"{prefix}/api/v1/status",
        headers={"Cookie": "monarr_session=bogus-invalid-session"},
    )
    if bad_cookie_st.status != 401:
        raise StageFailure(stage, f"invalid session cookie returned {bad_cookie_st.status}, expected 401")
    return cookie_pair


def logout_session_cookie(
    proxy_port: int,
    prefix: str,
    cookie_pair: str,
    stage: str,
) -> None:
    logout_resp = http_call(
        proxy_port,
        "POST",
        f"{prefix}/api/v1/auth/logout",
        headers={"Cookie": cookie_pair},
    )
    if logout_resp.status != 200:
        raise StageFailure(stage, f"POST /api/v1/auth/logout returned {logout_resp.status}")
    logout_json = logout_resp.json()
    if logout_json.get("ok") is not True or logout_json.get("revoked") is not True:
        raise StageFailure(stage, f"logout response did not confirm revocation: {logout_json!r}")

    expected_path_attr = f"Path={normalize_prefix(prefix)}/"
    for hdr in logout_resp.get_headers("Set-Cookie"):
        if hdr.startswith("monarr_session=") and expected_path_attr not in hdr:
            raise StageFailure(stage, f"logout Set-Cookie Path was not rewritten to {expected_path_attr!r}")

    post_logout_st = http_call(
        proxy_port,
        "GET",
        f"{prefix}/api/v1/status",
        headers={"Cookie": cookie_pair},
    )
    if post_logout_st.status != 401:
        raise StageFailure(stage, f"revoked session cookie still accepted after logout ({post_logout_st.status})")


def verify_revoked_session_cookie(
    proxy_port: int,
    prefix: str,
    cookie_pair: str,
    stage: str,
) -> None:
    st_resp = http_call(
        proxy_port,
        "GET",
        f"{prefix}/api/v1/status",
        headers={"Cookie": cookie_pair},
    )
    if st_resp.status != 401:
        raise StageFailure(stage, f"revoked session cookie accepted on /api/v1/status ({st_resp.status})")

    me_resp = http_call(
        proxy_port,
        "GET",
        f"{prefix}/api/v1/auth/me",
        headers={"Cookie": cookie_pair},
    )
    if me_resp.status == 200 and me_resp.json().get("authenticated") is True:
        raise StageFailure(stage, "revoked session cookie still reports authenticated=true on /api/v1/auth/me")
    if me_resp.status not in (200, 401):
        raise StageFailure(stage, f"revoked session cookie /api/v1/auth/me returned unexpected {me_resp.status}")


def verify_rotated_auth_token(
    proxy_port: int,
    prefix: str,
    old_token: str,
    new_token: str,
    expected_sync_interval: int,
    stage: str,
) -> None:
    old_hdr = {"Authorization": f"Bearer {old_token}"}
    for route in ("/api/v1/status", "/api/v1/modules", "/api/v1/config"):
        resp = http_call(proxy_port, "GET", f"{prefix}{route}", headers=old_hdr)
        if resp.status != 401:
            raise StageFailure(stage, f"previous auth_token still accepted on GET {route} ({resp.status})")

    # Verify the previous token cannot mutate persisted state.
    unauth_patch = http_call(
        proxy_port,
        "PATCH",
        f"{prefix}/api/v1/config",
        headers=old_hdr,
        json_body={"clients": {"sync_interval_secs": expected_sync_interval + 17}},
    )
    if unauth_patch.status != 401:
        raise StageFailure(
            stage,
            f"previous auth_token PATCH /api/v1/config returned {unauth_patch.status}, expected 401",
        )

    verify_proxy_auth_and_admin(proxy_port, prefix, new_token, stage)

    cfg_resp = http_call(
        proxy_port,
        "GET",
        f"{prefix}/api/v1/config",
        headers={"Authorization": f"Bearer {new_token}"},
    )
    if cfg_resp.status != 200:
        raise StageFailure(stage, f"replacement auth_token GET /api/v1/config returned {cfg_resp.status}")
    sync_val = ((cfg_resp.json().get("clients") or {}).get("sync_interval_secs"))
    if sync_val != expected_sync_interval:
        raise StageFailure(
            stage,
            f"persisted clients.sync_interval_secs={sync_val!r}, expected {expected_sync_interval} (possible unauthorized mutation)",
        )


def expected_secret_hint(secret_value: str) -> str:
    """Match `crates/monarr-core/src/vault.rs::mask_secret_hint`."""
    trimmed = secret_value.strip()
    if len(trimmed) >= 12:
        return f"{VAULT_MASK_PREFIX}{trimmed[-4:]}"
    return VAULT_MASK_PREFIX


def assert_no_raw_secret(
    payload_text: str,
    raw_secrets: tuple[str, ...],
    stage: str,
    context: str,
) -> None:
    for secret in raw_secrets:
        if secret and secret in payload_text:
            raise StageFailure(stage, f"raw vault secret leaked in {context}")


def find_secret_entry(
    payload: dict[str, Any],
    key: str,
    stage: str,
    source: str,
) -> dict[str, Any]:
    if payload.get("encryption") != "aes-256-gcm":
        raise StageFailure(stage, f"{source} encryption={payload.get('encryption')!r}, expected 'aes-256-gcm'")
    if payload.get("write_only") is not True:
        raise StageFailure(stage, f"{source} write_only={payload.get('write_only')!r}, expected True")
    entries = payload.get("secrets")
    if not isinstance(entries, list):
        raise StageFailure(stage, f"{source} missing 'secrets' list")
    for entry in entries:
        if isinstance(entry, dict) and entry.get("key") == key:
            return entry
    raise StageFailure(stage, f"{source} missing vault slot {key!r}")


def verify_cli_vault_secret_set(
    binary: str,
    config_path: str,
    key: str,
    secret_value: str,
    timeout: float,
    stage: str,
) -> str:
    rc, out, err = run_cli(
        binary,
        config_path,
        ["secrets", "set", key, "--from-stdin"],
        timeout=timeout,
        stage=stage,
        stdin_text=secret_value + "\n",
    )
    assert_no_raw_secret(out + "\n" + err, (secret_value,), stage, "CLI secrets set output")
    if rc != 0:
        raise StageFailure(stage, f"`monarr secrets set {key} --from-stdin` failed (rc={rc}): {err.strip()[:200]}")
    payload = parse_json_stdout(out, stage, "monarr secrets set")
    if payload.get("status") != "stored" or payload.get("key") != key:
        raise StageFailure(stage, f"unexpected secrets set response: {payload!r}")
    hint = expected_secret_hint(secret_value)
    if payload.get("hint") != hint:
        raise StageFailure(stage, f"secrets set hint={payload.get('hint')!r}, expected {hint!r}")
    return hint


def verify_cli_vault_secret_list(
    binary: str,
    config_path: str,
    key: str,
    expected_hint: str,
    raw_secrets: tuple[str, ...],
    timeout: float,
    stage: str,
) -> None:
    rc, out, err = run_cli(binary, config_path, ["secrets", "list"], timeout=timeout, stage=stage)
    assert_no_raw_secret(out + "\n" + err, raw_secrets, stage, "CLI secrets list output")
    if rc != 0:
        raise StageFailure(stage, f"`monarr secrets list` failed (rc={rc}): {err.strip()[:200]}")
    payload = parse_json_stdout(out, stage, "monarr secrets list")
    entry = find_secret_entry(payload, key, stage, "CLI secrets list")
    if entry.get("configured") is not True:
        raise StageFailure(stage, f"CLI secrets list {key!r} configured={entry.get('configured')!r}, expected True")
    if entry.get("hint") != expected_hint:
        raise StageFailure(stage, f"CLI secrets list {key!r} hint={entry.get('hint')!r}, expected {expected_hint!r}")


def verify_api_vault_secret_state(
    proxy_port: int,
    prefix: str,
    auth_token: str,
    key: str,
    expected_hint: str,
    raw_secrets: tuple[str, ...],
    stage: str,
) -> None:
    auth_hdr = {"Authorization": f"Bearer {auth_token}"}

    sec_resp = http_call(proxy_port, "GET", f"{prefix}/api/v1/secrets", headers=auth_hdr)
    sec_text = sec_resp.body.decode("utf-8", "replace")
    assert_no_raw_secret(sec_text, raw_secrets, stage, "GET /api/v1/secrets")
    if sec_resp.status != 200:
        raise StageFailure(stage, f"GET /api/v1/secrets returned {sec_resp.status}")
    entry = find_secret_entry(sec_resp.json(), key, stage, "GET /api/v1/secrets")
    if entry.get("configured") is not True:
        raise StageFailure(stage, f"GET /api/v1/secrets {key!r} configured={entry.get('configured')!r}")
    if entry.get("hint") != expected_hint:
        raise StageFailure(stage, f"GET /api/v1/secrets {key!r} hint={entry.get('hint')!r}, expected {expected_hint!r}")

    cfg_resp = http_call(proxy_port, "GET", f"{prefix}/api/v1/config", headers=auth_hdr)
    cfg_text = cfg_resp.body.decode("utf-8", "replace")
    assert_no_raw_secret(cfg_text, raw_secrets, stage, "GET /api/v1/config")
    if cfg_resp.status != 200:
        raise StageFailure(stage, f"GET /api/v1/config returned {cfg_resp.status}")
    web_cfg = cfg_resp.json().get("web") or {}
    if key == VAULT_FIXTURE_KEY and "seerr_compat_api_key" in web_cfg:
        if web_cfg["seerr_compat_api_key"] not in (None, "[REDACTED]"):
            raise StageFailure(
                stage,
                f"GET /api/v1/config web.seerr_compat_api_key not redacted ({web_cfg['seerr_compat_api_key']!r})",
            )

    st_resp = http_call(proxy_port, "GET", f"{prefix}/api/v1/status", headers=auth_hdr)
    st_text = st_resp.body.decode("utf-8", "replace")
    assert_no_raw_secret(st_text, raw_secrets, stage, "GET /api/v1/status")
    if st_resp.status != 200:
        raise StageFailure(stage, f"GET /api/v1/status returned {st_resp.status}")


def rotate_api_vault_secret(
    proxy_port: int,
    prefix: str,
    auth_token: str,
    key: str,
    new_secret: str,
    prev_hint: str,
    raw_secrets: tuple[str, ...],
    stage: str,
) -> str:
    resp = http_call(
        proxy_port,
        "POST",
        f"{prefix}/api/v1/secrets/{key}",
        headers={"Authorization": f"Bearer {auth_token}"},
        json_body={"value": new_secret},
    )
    body_text = resp.body.decode("utf-8", "replace")
    assert_no_raw_secret(body_text, raw_secrets, stage, f"POST /api/v1/secrets/{key}")
    if resp.status != 200:
        raise StageFailure(stage, f"POST /api/v1/secrets/{key} returned {resp.status}")
    payload = resp.json()
    new_hint = expected_secret_hint(new_secret)
    if payload.get("status") != "stored" or payload.get("key") != key:
        raise StageFailure(stage, f"unexpected secrets rotate response: {payload!r}")
    if payload.get("hint") != new_hint or new_hint == prev_hint:
        raise StageFailure(stage, f"rotated hint={payload.get('hint')!r}, expected new hint {new_hint!r}")
    return new_hint


def verify_vault_stale_grant(
    proxy_port: int,
    prefix: str,
    active_secret: str,
    stale_secret: str | None,
    stage: str,
) -> None:
    unauth = http_call(proxy_port, "GET", f"{prefix}/seerr/api/v1/status")
    if unauth.status != 401:
        raise StageFailure(stage, f"unauthenticated GET /seerr/api/v1/status returned {unauth.status}, expected 401")

    if stale_secret:
        for label, hdrs in (
            ("X-Api-Key", {"X-Api-Key": stale_secret}),
            ("Bearer", {"Authorization": f"Bearer {stale_secret}"}),
        ):
            stale_resp = http_call(proxy_port, "GET", f"{prefix}/seerr/api/v1/status", headers=hdrs)
            if stale_resp.status != 401:
                raise StageFailure(
                    stage,
                    f"stale vault secret ({label}) still accepted on /seerr/api/v1/status ({stale_resp.status})",
                )

    ok_resp = http_call(
        proxy_port,
        "GET",
        f"{prefix}/seerr/api/v1/status",
        headers={"X-Api-Key": active_secret},
    )
    if ok_resp.status != 200:
        raise StageFailure(stage, f"active vault secret GET /seerr/api/v1/status returned {ok_resp.status}")


def verify_offline_db_snapshot(
    binary: str,
    config_path: str,
    data_dir: str,
    tmp_dir: str,
    raw_secrets: tuple[str, ...],
    timeout: float,
    stage: str,
    holds: dict[str, str],
) -> tuple[bool, bool]:
    if not sys.platform.startswith(("linux", "darwin")):
        holds["offline_db_snapshot"] = f"HOLD: db snapshot unsupported on platform {sys.platform}"
        return False, False

    vault_key_path = os.path.join(data_dir, ".vault.key")
    if not os.path.isfile(vault_key_path):
        raise StageFailure(stage, "expected vault master key file is missing in disposable data_dir")

    rc_cp, _, err_cp = run_cli(binary, config_path, ["db", "checkpoint"], timeout=timeout, stage=stage)
    if rc_cp != 0:
        raise StageFailure(stage, f"`monarr db checkpoint` failed (rc={rc_cp}): {err_cp.strip()[:200]}")

    with open(vault_key_path, "r", encoding="utf-8") as fh:
        real_key_hex = fh.read().strip().lower()
    wrong_key_hex = secrets.token_hex(32)
    while wrong_key_hex == real_key_hex:
        wrong_key_hex = secrets.token_hex(32)

    wrong_key_path = os.path.join(tmp_dir, "wrong.vault.key")
    with open(wrong_key_path, "w", encoding="utf-8") as fh:
        fh.write(wrong_key_hex + "\n")
    os.chmod(wrong_key_path, 0o600)

    snap_wrong_dir = os.path.join(tmp_dir, "snapshot-wrong-key")
    rc_sw, out_sw, err_sw = run_cli(
        binary,
        config_path,
        ["db", "snapshot", "--output", snap_wrong_dir, "--key-file", wrong_key_path],
        timeout=timeout,
        stage=stage,
    )
    assert_no_raw_secret(out_sw + "\n" + err_sw, raw_secrets, stage, "wrong-key db snapshot output")
    if rc_sw == 0 or os.path.exists(snap_wrong_dir):
        raise StageFailure(stage, "db snapshot unexpectedly succeeded with wrong vault key")

    snap_ok_dir = os.path.join(tmp_dir, "snapshot-ok")
    rc_so, out_so, err_so = run_cli(
        binary,
        config_path,
        ["db", "snapshot", "--output", snap_ok_dir, "--key-file", vault_key_path],
        timeout=timeout,
        stage=stage,
    )
    assert_no_raw_secret(out_so + "\n" + err_so, raw_secrets, stage, "db snapshot output")
    if rc_so != 0:
        raise StageFailure(stage, f"`monarr db snapshot` failed (rc={rc_so}): {err_so.strip()[:200]}")
    snap_json = parse_json_stdout(out_so, stage, "monarr db snapshot")
    if snap_json.get("ok") is not True:
        raise StageFailure(stage, f"db snapshot did not report ok=true: {snap_json!r}")
    for fname in ("monarr.db", "config.sealed.json"):
        if not os.path.isfile(os.path.join(snap_ok_dir, fname)):
            raise StageFailure(stage, f"db snapshot missing expected file {fname!r}")

    restore_wrong_dir = os.path.join(tmp_dir, "restore-wrong-key")
    rc_rw, out_rw, err_rw = run_cli(
        binary,
        config_path,
        ["db", "restore-snapshot", "--input", snap_ok_dir, "--output", restore_wrong_dir, "--key-file", wrong_key_path],
        timeout=timeout,
        stage=stage,
    )
    assert_no_raw_secret(out_rw + "\n" + err_rw, raw_secrets, stage, "wrong-key db restore-snapshot output")
    if rc_rw == 0 or os.path.exists(restore_wrong_dir):
        raise StageFailure(stage, "db restore-snapshot unexpectedly succeeded with wrong vault key")

    restore_ok_dir = os.path.join(tmp_dir, "restore-ok")
    rc_ro, out_ro, err_ro = run_cli(
        binary,
        config_path,
        ["db", "restore-snapshot", "--input", snap_ok_dir, "--output", restore_ok_dir, "--key-file", vault_key_path],
        timeout=timeout,
        stage=stage,
    )
    assert_no_raw_secret(out_ro + "\n" + err_ro, raw_secrets, stage, "db restore-snapshot output")
    if rc_ro != 0:
        raise StageFailure(stage, f"`monarr db restore-snapshot` failed (rc={rc_ro}): {err_ro.strip()[:200]}")
    restore_json = parse_json_stdout(out_ro, stage, "monarr db restore-snapshot")
    if restore_json.get("ok") is not True:
        raise StageFailure(stage, f"db restore-snapshot did not report ok=true: {restore_json!r}")
    for fname in ("monarr.db", "monarr.toml.recovered"):
        if not os.path.isfile(os.path.join(restore_ok_dir, fname)):
            raise StageFailure(stage, f"db restore-snapshot missing expected file {fname!r}")

    return True, True


@dataclass
class RehearsalReport:
    ok: bool = False
    stages_passed: list[str] = field(default_factory=list)
    holds: dict[str, str] = field(default_factory=dict)
    ui_asset_hashes: dict[str, str] = field(default_factory=dict)
    mcp_http: dict[str, Any] | None = None
    persisted_sync_interval_secs: int | None = None
    session_persisted_across_restart: bool = False
    auth_token_rotated_across_restart: bool = False
    revoked_session_denied_after_restart: bool = False
    vault_secret_created_and_listed: bool = False
    vault_secret_rotated_across_restart: bool = False
    vault_secret_redacted: bool = False
    vault_stale_grant_denied: bool = False
    offline_snapshot_verified: bool = False
    offline_snapshot_wrong_key_refused: bool = False
    error: str | None = None


def run_rehearsal(
    binary: str,
    *,
    prefix: str = DEFAULT_PREFIX,
    repo_root: str | None = None,
    timeout: float = DEFAULT_TIMEOUT_SECS,
    keep_temp: bool = False,
) -> RehearsalReport:
    report = RehearsalReport()
    norm_prefix = normalize_prefix(prefix)
    if not os.path.isfile(binary) or not os.access(binary, os.X_OK):
        raise StageFailure("preflight", "provided --binary is missing or not executable")

    tmp_obj = tempfile.TemporaryDirectory(prefix="monarr-p17b-")
    tmp_dir = tmp_obj.name
    try:
        os.chmod(tmp_dir, 0o700)
        data_dir = os.path.join(tmp_dir, "data")
        for sub in ("downloads", "media", "staging"):
            os.makedirs(os.path.join(data_dir, sub), exist_ok=True)
        cfg_path = os.path.join(tmp_dir, "monarr.toml")

        # Stage 1: Fresh install init-config + check + modules probe
        rc_ic, _, err_ic = run_cli(binary, cfg_path, ["init-config", "--output", cfg_path], timeout=timeout, stage="fresh_init_config")
        if rc_ic != 0 or not os.path.isfile(cfg_path):
            raise StageFailure("fresh_init_config", f"init-config failed (rc={rc_ic}): {err_ic.strip()[:200]}")

        auth_token = secrets.token_hex(24)
        port1 = pick_free_loopback_port()
        with open(cfg_path, "w", encoding="utf-8") as fh:
            fh.write(build_disposable_toml(data_dir, f"127.0.0.1:{port1}", auth_token, enable_requests=False))
        os.chmod(cfg_path, 0o600)

        rc_chk, out_chk, err_chk = run_cli(binary, cfg_path, ["check"], timeout=timeout, stage="fresh_check")
        if rc_chk != 0:
            raise StageFailure("fresh_check", f"check failed (rc={rc_chk}): {err_chk.strip()[:200]}")
        chk_json = parse_json_stdout(out_chk, "fresh_check", "monarr check")
        if not chk_json.get("db_healthy"):
            raise StageFailure("fresh_check", "db_healthy is not true on fresh install")

        rc_mod, out_mod, err_mod = run_cli(binary, cfg_path, ["modules"], timeout=timeout, stage="fresh_modules_probe")
        if rc_mod != 0:
            raise StageFailure("fresh_modules_probe", f"modules probe failed (rc={rc_mod}): {err_mod.strip()[:200]}")
        mods_probe = parse_json_stdout(out_mod, "fresh_modules_probe", "monarr modules").get("modules", [])
        requests_compiled = any(
            isinstance(m, dict) and m.get("id") == "requests" and m.get("compiled") is True
            for m in mods_probe
        )
        if requests_compiled:
            with open(cfg_path, "w", encoding="utf-8") as fh:
                fh.write(build_disposable_toml(data_dir, f"127.0.0.1:{port1}", auth_token, enable_requests=True))
            os.chmod(cfg_path, 0o600)
        report.stages_passed.append("fresh_install_preflight")

        # Create genuine vault-stored fixture credential via CLI `--from-stdin` + `secrets list`.
        vault_secret_1 = f"monarr-p17b-v1-{secrets.token_hex(8)}"
        vault_secret_2 = f"monarr-p17b-v2-{secrets.token_hex(8)}"
        while vault_secret_2[-4:] == vault_secret_1[-4:]:
            vault_secret_2 = f"monarr-p17b-v2-{secrets.token_hex(8)}"
        vault_raw_secrets = (vault_secret_1, vault_secret_2)
        vault_hint_1 = verify_cli_vault_secret_set(
            binary, cfg_path, VAULT_FIXTURE_KEY, vault_secret_1, timeout, "fresh_vault_secret_create"
        )
        verify_cli_vault_secret_list(
            binary,
            cfg_path,
            VAULT_FIXTURE_KEY,
            vault_hint_1,
            (vault_secret_1,),
            timeout,
            "fresh_vault_secret_create",
        )
        report.vault_secret_created_and_listed = True
        report.stages_passed.append("fresh_vault_secret_create")

        # Stage 2: Boot fresh daemon, verify CLI local_status, proxy, UI assets, auth, MCP, synthetic state
        proc1 = subprocess.Popen(
            [binary, "--config", cfg_path, "serve", "--bind", f"127.0.0.1:{port1}"],
            env=sanitized_subprocess_env(cfg_path),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        session_user = "rehearsal-admin"
        session_pw = secrets.token_urlsafe(18)
        session_created = False
        try:
            wait_for_daemon_ready(port1, proc1, timeout, "fresh_boot")
            report.stages_passed.append("fresh_boot")

            verify_cli_socket(binary, cfg_path, timeout, "fresh_cli_socket")
            report.stages_passed.append("fresh_cli_socket")

            with PrefixStripProxyServer(port1, prefix=norm_prefix, timeout=timeout) as proxy:
                verify_proxy_auth_and_admin(proxy.port, norm_prefix, auth_token, "fresh_proxy_auth")
                report.stages_passed.append("fresh_proxy_auth")

                report.ui_asset_hashes = verify_static_ui_assets(proxy.port, norm_prefix, repo_root, "fresh_static_ui_hashes")
                report.stages_passed.append("fresh_static_ui_hashes")

                # Persist synthetic config overlay in SQLite across restart.
                auth_hdr = {"Authorization": f"Bearer {auth_token}"}
                patch_resp = http_call(
                    proxy.port,
                    "PATCH",
                    f"{norm_prefix}/api/v1/config",
                    headers=auth_hdr,
                    json_body={"clients": {"sync_interval_secs": 11}},
                )
                if patch_resp.status != 200:
                    raise StageFailure("fresh_persist_state", f"PATCH /api/v1/config returned {patch_resp.status}")

                # Create synthetic admin user for session login + cookie path rewrite if requests is compiled.
                if requests_compiled:
                    user_resp = http_call(
                        proxy.port,
                        "POST",
                        f"{norm_prefix}/api/v1/auth/users",
                        headers=auth_hdr,
                        json_body={"username": session_user, "password": session_pw, "role": "admin"},
                    )
                    if user_resp.status == 201:
                        session_created = True
                        verify_session_login_and_cookie(proxy.port, norm_prefix, session_user, session_pw, "fresh_session_cookie")
                        report.stages_passed.append("fresh_session_cookie")
                    elif user_resp.status == 503:
                        report.holds["session_login_cookie_rewrite"] = "HOLD: requests module unavailable (503)"
                    else:
                        raise StageFailure("fresh_session_cookie", f"POST /api/v1/auth/users returned {user_resp.status}")
                else:
                    report.holds["session_login_cookie_rewrite"] = "HOLD: requests module not compiled in binary"

                report.mcp_http = verify_mcp_http(proxy.port, norm_prefix, auth_token, "fresh_mcp_http", report.holds)
                if report.mcp_http is not None:
                    report.stages_passed.append("fresh_mcp_http")

                verify_api_vault_secret_state(
                    proxy.port,
                    norm_prefix,
                    auth_token,
                    VAULT_FIXTURE_KEY,
                    vault_hint_1,
                    vault_raw_secrets,
                    "fresh_vault_secret_verify",
                )
                if requests_compiled:
                    verify_vault_stale_grant(
                        proxy.port,
                        norm_prefix,
                        vault_secret_1,
                        None,
                        "fresh_vault_secret_verify",
                    )
                vault_hint_2 = rotate_api_vault_secret(
                    proxy.port,
                    norm_prefix,
                    auth_token,
                    VAULT_FIXTURE_KEY,
                    vault_secret_2,
                    vault_hint_1,
                    vault_raw_secrets,
                    "fresh_vault_secret_rotate",
                )
                verify_api_vault_secret_state(
                    proxy.port,
                    norm_prefix,
                    auth_token,
                    VAULT_FIXTURE_KEY,
                    vault_hint_2,
                    vault_raw_secrets,
                    "fresh_vault_secret_rotate",
                )
                if requests_compiled:
                    verify_vault_stale_grant(
                        proxy.port,
                        norm_prefix,
                        vault_secret_2,
                        vault_secret_1,
                        "fresh_vault_secret_rotate",
                    )
                report.stages_passed.append("fresh_vault_secret_rotate")
        finally:
            stop_daemon(proc1, timeout, "fresh_shutdown")
            if proc1.stderr:
                proc1.stderr.close()
        report.stages_passed.append("fresh_shutdown")

        # Stage 3: Restart over populated DB on a new loopback port and verify persisted state
        port2 = pick_free_loopback_port()
        with open(cfg_path, "w", encoding="utf-8") as fh:
            fh.write(build_disposable_toml(data_dir, f"127.0.0.1:{port2}", auth_token, enable_requests=requests_compiled))
        os.chmod(cfg_path, 0o600)

        proc2 = subprocess.Popen(
            [binary, "--config", cfg_path, "serve", "--bind", f"127.0.0.1:{port2}"],
            env=sanitized_subprocess_env(cfg_path),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        session_cookie: str | None = None
        try:
            wait_for_daemon_ready(port2, proc2, timeout, "populated_restart_boot")
            report.stages_passed.append("populated_restart_boot")

            verify_cli_socket(binary, cfg_path, timeout, "populated_restart_cli_socket")
            report.stages_passed.append("populated_restart_cli_socket")

            with PrefixStripProxyServer(port2, prefix=norm_prefix, timeout=timeout) as proxy2:
                verify_proxy_auth_and_admin(proxy2.port, norm_prefix, auth_token, "populated_restart_proxy_auth")
                report.stages_passed.append("populated_restart_proxy_auth")

                cfg_resp = http_call(
                    proxy2.port,
                    "GET",
                    f"{norm_prefix}/api/v1/config",
                    headers={"Authorization": f"Bearer {auth_token}"},
                )
                if cfg_resp.status != 200:
                    raise StageFailure("populated_restart_state", f"GET /api/v1/config returned {cfg_resp.status}")
                sync_val = ((cfg_resp.json().get("clients") or {}).get("sync_interval_secs"))
                if sync_val != 11:
                    raise StageFailure("populated_restart_state", f"persisted clients.sync_interval_secs={sync_val!r}, expected 11")
                report.persisted_sync_interval_secs = sync_val

                if session_created:
                    session_cookie = verify_session_login_and_cookie(
                        proxy2.port, norm_prefix, session_user, session_pw, "populated_restart_session_cookie"
                    )
                    logout_session_cookie(
                        proxy2.port, norm_prefix, session_cookie, "populated_restart_session_cookie"
                    )
                    report.session_persisted_across_restart = True
                    report.stages_passed.append("populated_restart_session_cookie")

                mcp2 = verify_mcp_http(proxy2.port, norm_prefix, auth_token, "populated_restart_mcp_http", report.holds)
                if mcp2 is not None:
                    report.stages_passed.append("populated_restart_mcp_http")

                verify_api_vault_secret_state(
                    proxy2.port,
                    norm_prefix,
                    auth_token,
                    VAULT_FIXTURE_KEY,
                    vault_hint_2,
                    vault_raw_secrets,
                    "populated_restart_vault_secret",
                )
                report.vault_secret_redacted = True
                report.vault_secret_rotated_across_restart = True
                if requests_compiled:
                    verify_vault_stale_grant(
                        proxy2.port,
                        norm_prefix,
                        vault_secret_2,
                        vault_secret_1,
                        "populated_restart_vault_secret",
                    )
                    report.vault_stale_grant_denied = True
                else:
                    report.holds["vault_stale_grant"] = "HOLD: requests module not compiled in binary"
                report.stages_passed.append("populated_restart_vault_secret")
        finally:
            stop_daemon(proc2, timeout, "populated_restart_shutdown")
            if proc2.stderr:
                proc2.stderr.close()
        report.stages_passed.append("populated_restart_shutdown")

        # Stage 4: Third boot after synthetic auth_token rotation over populated DB
        rotated_auth_token = secrets.token_hex(24)
        while rotated_auth_token == auth_token:
            rotated_auth_token = secrets.token_hex(24)
        port3 = pick_free_loopback_port()
        with open(cfg_path, "w", encoding="utf-8") as fh:
            fh.write(
                build_disposable_toml(
                    data_dir,
                    f"127.0.0.1:{port3}",
                    rotated_auth_token,
                    enable_requests=requests_compiled,
                )
            )
        os.chmod(cfg_path, 0o600)

        proc3 = subprocess.Popen(
            [binary, "--config", cfg_path, "serve", "--bind", f"127.0.0.1:{port3}"],
            env=sanitized_subprocess_env(cfg_path),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            wait_for_daemon_ready(port3, proc3, timeout, "rotated_token_boot")
            report.stages_passed.append("rotated_token_boot")

            verify_cli_socket(binary, cfg_path, timeout, "rotated_token_cli_socket")
            report.stages_passed.append("rotated_token_cli_socket")

            with PrefixStripProxyServer(port3, prefix=norm_prefix, timeout=timeout) as proxy3:
                verify_rotated_auth_token(
                    proxy3.port,
                    norm_prefix,
                    auth_token,
                    rotated_auth_token,
                    11,
                    "rotated_token_proxy_auth",
                )
                report.auth_token_rotated_across_restart = True
                report.stages_passed.append("rotated_token_proxy_auth")

                if session_created and session_cookie:
                    verify_revoked_session_cookie(
                        proxy3.port,
                        norm_prefix,
                        session_cookie,
                        "rotated_token_revoked_session",
                    )
                    report.revoked_session_denied_after_restart = True
                    report.stages_passed.append("rotated_token_revoked_session")

                mcp3 = verify_mcp_http(
                    proxy3.port,
                    norm_prefix,
                    rotated_auth_token,
                    "rotated_token_mcp_http",
                    report.holds,
                )
                if mcp3 is not None:
                    old_mcp = http_call(
                        proxy3.port,
                        "POST",
                        f"{norm_prefix}/mcp",
                        headers={"Authorization": f"Bearer {auth_token}"},
                        json_body={
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "initialize",
                            "params": {
                                "protocolVersion": MCP_PROTOCOL_VERSION,
                                "capabilities": {},
                                "clientInfo": {"name": "monarr-rehearsal", "version": "0.1.0"},
                            },
                        },
                    )
                    if old_mcp.status != 401:
                        raise StageFailure(
                            "rotated_token_mcp_http",
                            f"previous auth_token still accepted on POST /mcp ({old_mcp.status})",
                        )
                    report.stages_passed.append("rotated_token_mcp_http")
        finally:
            stop_daemon(proc3, timeout, "rotated_token_shutdown")
            if proc3.stderr:
                proc3.stderr.close()
        report.stages_passed.append("rotated_token_shutdown")

        verify_cli_vault_secret_list(
            binary,
            cfg_path,
            VAULT_FIXTURE_KEY,
            vault_hint_2,
            vault_raw_secrets,
            timeout,
            "post_restart_vault_secret_cli_list",
        )
        report.stages_passed.append("post_restart_vault_secret_cli_list")

        snap_ok, snap_wrong_refused = verify_offline_db_snapshot(
            binary,
            cfg_path,
            data_dir,
            tmp_dir,
            vault_raw_secrets,
            timeout,
            "offline_db_snapshot",
            report.holds,
        )
        report.offline_snapshot_verified = snap_ok
        report.offline_snapshot_wrong_key_refused = snap_wrong_refused
        if snap_ok and snap_wrong_refused:
            report.stages_passed.append("offline_db_snapshot")

        report.ok = True
        return report
    finally:
        if not keep_temp:
            shutil.rmtree(tmp_dir, ignore_errors=True)
        else:
            tmp_obj._finalizer.detach()  # type: ignore[attr-defined]


class TestInstallationRehearsal(unittest.TestCase):
    """Offline unit regressions for prefix-stripping proxy, cookie rewrite, and hashing."""

    def test_strip_prefix_path_rejects_non_prefix_and_preserves_query(self) -> None:
        self.assertIsNone(strip_prefix_path("/", "/monarr"))
        self.assertIsNone(strip_prefix_path("/api/v1/status", "/monarr"))
        self.assertIsNone(strip_prefix_path("/monarr-extra/api/v1/status", "/monarr"))
        self.assertEqual(strip_prefix_path("/monarr", "/monarr"), "/")
        self.assertEqual(strip_prefix_path("/monarr/", "/monarr"), "/")
        self.assertEqual(
            strip_prefix_path("/monarr/api/v1/status?verbose=1", "/monarr"),
            "/api/v1/status?verbose=1",
        )

    def test_rewrite_set_cookie_path_under_prefix(self) -> None:
        raw = "monarr_session=tok123; HttpOnly; SameSite=Lax; Path=/; Max-Age=86400"
        rewritten = rewrite_set_cookie_path(raw, "/monarr")
        self.assertIn("Path=/monarr/;", rewritten)
        self.assertNotIn("Path=/;", rewritten)

        sub = "monarr_play=abc; HttpOnly; SameSite=Strict; Path=/media/Videos/1/"
        self.assertIn("Path=/monarr/media/Videos/1/", rewrite_set_cookie_path(sub, "/monarr"))

    def test_short_hash_matches_16_hex_sha256_prefix(self) -> None:
        payload = b"monarr-ui-asset"
        expected = hashlib.sha256(payload).hexdigest()[:16]
        self.assertEqual(short_hash(payload), expected)
        self.assertEqual(len(short_hash(payload)), 16)

    def test_proxy_rejects_non_prefix_and_rewrites_backend_cookie(self) -> None:
        class StubBackend(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_GET(self) -> None:
                body = json.dumps({"path": self.path}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Set-Cookie", "monarr_session=xyz; HttpOnly; Path=/; Max-Age=60")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        backend = _ThreadingHTTPServer(("127.0.0.1", 0), StubBackend)
        b_port = int(backend.server_address[1])
        b_thread = threading.Thread(target=backend.serve_forever, daemon=True)
        b_thread.start()
        try:
            with PrefixStripProxyServer(b_port, prefix="/monarr") as proxy:
                bad = http_call(proxy.port, "GET", "/api/v1/status")
                self.assertEqual(bad.status, 404)
                self.assertEqual(proxy.rejected_non_prefix_count, 1)

                good = http_call(proxy.port, "GET", "/monarr/api/v1/status?x=1")
                self.assertEqual(good.status, 200)
                self.assertEqual(good.json()["path"], "/api/v1/status?x=1")
                cookie = good.get_header("Set-Cookie") or ""
                self.assertIn("Path=/monarr/;", cookie)
        finally:
            backend.shutdown()
            backend.server_close()
            b_thread.join(timeout=2.0)

    def test_disposable_toml_contains_no_cli_secrets_and_uses_loopback(self) -> None:
        toml_text = build_disposable_toml("/tmp/d", "127.0.0.1:8787", "tok-test-123", enable_requests=True)
        self.assertIn('bind_addr = "127.0.0.1:8787"', toml_text)
        self.assertIn("auth_bypass_local_lan = false", toml_text)
        self.assertIn("requests = true", toml_text)

    def test_proxy_forwards_logout_and_rewrites_clear_cookie_path(self) -> None:
        seen_cookies: list[str] = []

        class LogoutStubBackend(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_POST(self) -> None:
                seen_cookies.append(self.headers.get("Cookie", ""))
                body = json.dumps({"ok": True, "revoked": True}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Set-Cookie", "monarr_session=; HttpOnly; Path=/; Max-Age=0")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        backend = _ThreadingHTTPServer(("127.0.0.1", 0), LogoutStubBackend)
        b_port = int(backend.server_address[1])
        b_thread = threading.Thread(target=backend.serve_forever, daemon=True)
        b_thread.start()
        try:
            with PrefixStripProxyServer(b_port, prefix="/monarr") as proxy:
                resp = http_call(
                    proxy.port,
                    "POST",
                    "/monarr/api/v1/auth/logout",
                    headers={"Cookie": "monarr_session=sess-abc"},
                )
                self.assertEqual(resp.status, 200)
                self.assertEqual(resp.json(), {"ok": True, "revoked": True})
                self.assertEqual(seen_cookies, ["monarr_session=sess-abc"])
                clear_cookie = resp.get_header("Set-Cookie") or ""
                self.assertIn("Path=/monarr/;", clear_cookie)
                self.assertNotIn("Path=/;", clear_cookie)
        finally:
            backend.shutdown()
            backend.server_close()
            b_thread.join(timeout=2.0)

    def test_rotated_auth_token_toml_replaces_token_and_retains_loopback(self) -> None:
        old_toml = build_disposable_toml("/tmp/d", "127.0.0.1:8787", "tok-old-1", enable_requests=True)
        new_toml = build_disposable_toml("/tmp/d", "127.0.0.1:8788", "tok-new-2", enable_requests=True)
        self.assertIn('auth_token = "tok-old-1"', old_toml)
        self.assertNotIn("tok-old-1", new_toml)
        self.assertIn('auth_token = "tok-new-2"', new_toml)
        self.assertIn('bind_addr = "127.0.0.1:8788"', new_toml)
        self.assertIn("auth_bypass_local_lan = false", new_toml)

    def test_expected_secret_hint_masks_prefix_and_short_values(self) -> None:
        self.assertEqual(expected_secret_hint("monarr-p17b-v1-abcd1234"), f"{VAULT_MASK_PREFIX}1234")
        self.assertEqual(expected_secret_hint("  abcdefghijkl  "), f"{VAULT_MASK_PREFIX}ijkl")
        self.assertEqual(expected_secret_hint("short"), VAULT_MASK_PREFIX)

    def test_assert_no_raw_secret_detects_leak_without_exposing_secret(self) -> None:
        secret = "monarr-p17b-raw-secret-9876"
        assert_no_raw_secret('{"hint": "\u2022\u2022\u2022\u20229876"}', (secret,), "unit", "test")
        with self.assertRaises(StageFailure) as ctx:
            assert_no_raw_secret(f'{{"value": "{secret}"}}', (secret,), "unit", "GET /api/v1/secrets")
        self.assertNotIn(secret, ctx.exception.message)

    def test_find_secret_entry_validates_write_only_aes_catalog(self) -> None:
        payload = {
            "encryption": "aes-256-gcm",
            "write_only": True,
            "secrets": [
                {"key": "btn.api_key", "configured": False, "hint": None},
                {"key": VAULT_FIXTURE_KEY, "configured": True, "hint": f"{VAULT_MASK_PREFIX}9999"},
            ],
        }
        entry = find_secret_entry(payload, VAULT_FIXTURE_KEY, "unit", "test")
        self.assertTrue(entry["configured"])
        self.assertEqual(entry["hint"], f"{VAULT_MASK_PREFIX}9999")
        with self.assertRaises(StageFailure):
            find_secret_entry({"encryption": "none", "write_only": True, "secrets": []}, VAULT_FIXTURE_KEY, "unit", "test")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Offline P17-B Monarr installation & recovery rehearsal.")
    parser.add_argument("--binary", help="Path to compiled monarr binary")
    parser.add_argument("--prefix", default=DEFAULT_PREFIX, help="Ingress proxy path prefix (default: /monarr)")
    parser.add_argument(
        "--repo-root",
        default=os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
        help="Optional Monarr repository root for static UI source hash cross-check",
    )
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT_SECS, help="Per-stage timeout in seconds")
    parser.add_argument("--keep-temp", action="store_true", help="Retain disposable temp directory on exit")
    parser.add_argument("--self-test", action="store_true", help="Run embedded unittest regressions only")
    args = parser.parse_args(argv)

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(TestInstallationRehearsal)
        res = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if res.wasSuccessful() else 1

    if not args.binary:
        parser.error("--binary is required unless --self-test is passed")

    try:
        rep = run_rehearsal(
            args.binary,
            prefix=args.prefix,
            repo_root=args.repo_root,
            timeout=args.timeout,
            keep_temp=args.keep_temp,
        )
        print(
            json.dumps(
                {
                    "ok": rep.ok,
                    "stages_passed": rep.stages_passed,
                    "holds": rep.holds,
                    "ui_asset_hashes": rep.ui_asset_hashes,
                    "mcp_http": rep.mcp_http,
                    "persisted_sync_interval_secs": rep.persisted_sync_interval_secs,
                    "session_persisted_across_restart": rep.session_persisted_across_restart,
                    "auth_token_rotated_across_restart": rep.auth_token_rotated_across_restart,
                    "revoked_session_denied_after_restart": rep.revoked_session_denied_after_restart,
                    "vault_secret_created_and_listed": rep.vault_secret_created_and_listed,
                    "vault_secret_rotated_across_restart": rep.vault_secret_rotated_across_restart,
                    "vault_secret_redacted": rep.vault_secret_redacted,
                    "vault_stale_grant_denied": rep.vault_stale_grant_denied,
                    "offline_snapshot_verified": rep.offline_snapshot_verified,
                    "offline_snapshot_wrong_key_refused": rep.offline_snapshot_wrong_key_refused,
                },
                indent=2,
            )
        )
        return 0
    except StageFailure as exc:
        print(json.dumps({"ok": False, "failed_stage": exc.stage, "error": exc.message}, indent=2), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
