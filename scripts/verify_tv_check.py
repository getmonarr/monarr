#!/usr/bin/env python3
"""Focused stdlib smoke test for `monarr tv-check` and `monarr movie-check` against loopback fixtures."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import shutil
import socketserver
import sqlite3
import subprocess
import sys
import tempfile
import threading
import urllib.parse

try:
    import tomllib
except ModuleNotFoundError:  # Python < 3.11
    tomllib = None  # type: ignore[assignment]


ALLOWED_ROUTES = {
    ("POST", "/api/v2/auth/login"),
    ("GET", "/api/v2/app/version"),
    ("GET", "/api/v2/app/webapiVersion"),
    ("GET", "/api/v2/app/buildInfo"),
}
SOURCE_CHECK_ROUTES = ALLOWED_ROUTES | {
    ("GET", "/api/v2/torrents/categories"),
    ("GET", "/api/v2/app/preferences"),
}
TORZNAB_CAPS_OK_XML = (
    '<caps><searching><tv-search available="yes" supportedParams="q,season,ep"/>'
    '</searching><categories><category id="5000" name="TV"/></categories></caps>'
)
TORZNAB_CAPS_MOVIE_OK_XML = (
    '<caps><searching><movie-search available="yes" supportedParams="q,imdbid"/>'
    '</searching><categories><category id="2000" name="Movies"/></categories></caps>'
)
TORZNAB_CAPS_UNSUPPORTED_XML = (
    '<caps><searching><tv-search available="no"/></searching>'
    '<categories><category id="2000" name="Movies"/></categories></caps>'
)

TEST_USERNAME = "pilot-user"
TEST_PASSWORD = "pilot-secret-pass-9876"
WRONG_PASSWORD = "wrong-secret-pass-0000"
TEST_CATEGORY = "tv-pilot"
TEST_MOVIE_CATEGORY = "movies-pilot"
TEST_INSTANCE = "pilot-qbit"
TEST_WEB_TOKEN = "pilot-web-token-0123456789abcdef"
TEST_INDEXER_KEY = "pilot-torznab-key-0123456789"
TEST_VAULT_SLOT = f"clients.qbittorrent.{TEST_INSTANCE}.password"
TEST_VAULT_REF = f"${{secret:{TEST_VAULT_SLOT}}}"
TEST_MISSING_VAULT_REF = "${secret:clients.qbittorrent.missing-slot.password}"
SYNTHETIC_VAULT_KEY = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
WRONG_VAULT_KEY = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210"
DOC_PATH = Path(__file__).resolve().parent.parent / "docs" / "TV_WITH_QBITTORRENT.md"


@dataclass
class Sandbox:
    root: Path
    data_dir: Path
    downloads_dir: Path
    staging_dir: Path
    tv_dir: Path
    movie_dir: Path
    home_dir: Path
    config_path: Path


class _ThreadingHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class LoopbackQbitFixture:
    """Disposable loopback qBittorrent WebUI stub logging only route names."""

    def __init__(self, expected_username: str, expected_password: str) -> None:
        self.expected_username = expected_username
        self.expected_password = expected_password
        self._lock = threading.Lock()
        self._routes: list[tuple[str, str]] = []
        self._unexpected_routes: list[tuple[str, str]] = []
        self._allow_source_routes = False
        self._categories_json = "{}"
        self._preferences_json = "{}"
        fixture = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: object) -> None:
                return

            def _record_route(self, method: str) -> str:
                route = urllib.parse.urlsplit(self.path).path
                entry = (method, route)
                with fixture._lock:
                    fixture._routes.append(entry)
                    allowed = SOURCE_CHECK_ROUTES if fixture._allow_source_routes else ALLOWED_ROUTES
                    if entry not in allowed:
                        fixture._unexpected_routes.append(entry)
                return route

            def _send_text(
                self, status: int, body: str, extra_headers: list[tuple[str, str]] | None = None
            ) -> None:
                payload = body.encode("utf-8")
                self.send_response(status)
                if extra_headers:
                    for name, value in extra_headers:
                        self.send_header(name, value)
                self.send_header("Content-Length", str(len(payload)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(payload)

            def _reject_unexpected(self, method: str) -> None:
                self._record_route(method)
                self._send_text(500, "unexpected endpoint")

            def do_POST(self) -> None:
                route = self._record_route("POST")
                if route != "/api/v2/auth/login":
                    self._send_text(500, "unexpected endpoint")
                    return
                try:
                    content_len = int(self.headers.get("Content-Length", "0"))
                except ValueError:
                    self._send_text(400, "invalid content length")
                    return
                if content_len < 0 or content_len > 65536:
                    self._send_text(413, "payload too large")
                    return
                raw_body = self.rfile.read(content_len).decode("utf-8", errors="replace")
                form = urllib.parse.parse_qs(raw_body, keep_blank_values=True)
                username = form.get("username", [""])[0]
                password = form.get("password", [""])[0]
                if (
                    username == fixture.expected_username
                    and password == fixture.expected_password
                ):
                    self._send_text(
                        200,
                        "Ok.",
                        [("Set-Cookie", "SID=stubsid; Path=/; HttpOnly")],
                    )
                else:
                    self._send_text(401, "Fails.")

            def do_GET(self) -> None:
                route = self._record_route("GET")
                cookie = self.headers.get("Cookie", "")
                if "SID=stubsid" not in cookie:
                    self._send_text(403, "Forbidden")
                    return
                if route == "/api/v2/app/version":
                    self._send_text(200, "v5.1.2")
                elif route == "/api/v2/app/webapiVersion":
                    self._send_text(200, "2.11.4")
                elif route == "/api/v2/app/buildInfo":
                    self._send_text(200, '{"libtorrent":"2.0.11"}')
                elif fixture._allow_source_routes and route == "/api/v2/torrents/categories":
                    self._send_text(
                        200,
                        fixture._categories_json,
                        [("Content-Type", "application/json")],
                    )
                elif fixture._allow_source_routes and route == "/api/v2/app/preferences":
                    self._send_text(
                        200,
                        fixture._preferences_json,
                        [("Content-Type", "application/json")],
                    )
                else:
                    self._send_text(500, "unexpected endpoint")

            def do_PUT(self) -> None:
                self._reject_unexpected("PUT")

            def do_DELETE(self) -> None:
                self._reject_unexpected("DELETE")

            def do_PATCH(self) -> None:
                self._reject_unexpected("PATCH")

            def do_HEAD(self) -> None:
                self._reject_unexpected("HEAD")

        self._server = _ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    @property
    def port(self) -> int:
        return int(self._server.server_address[1])

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)

    def reset_log(
        self,
        allow_source_routes: bool = False,
        categories_json: str = "{}",
        preferences_json: str = "{}",
    ) -> None:
        with self._lock:
            self._routes.clear()
            self._unexpected_routes.clear()
            self._allow_source_routes = allow_source_routes
            self._categories_json = categories_json
            self._preferences_json = preferences_json

    def snapshot_routes(self) -> tuple[list[tuple[str, str]], list[tuple[str, str]]]:
        with self._lock:
            return list(self._routes), list(self._unexpected_routes)


class LoopbackTorznabFixture:
    """Disposable loopback Torznab stub logging only route names and query type."""

    def __init__(self, expected_api_key: str) -> None:
        self.expected_api_key = expected_api_key
        self._lock = threading.Lock()
        self._routes: list[tuple[str, str, str]] = []
        self._unexpected_routes: list[tuple[str, str, str]] = []
        self._mode = "caps_ok"
        fixture = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: object) -> None:
                return

            def _send_response(
                self,
                status: int,
                body: str,
                extra_headers: list[tuple[str, str]] | None = None,
            ) -> None:
                payload = body.encode("utf-8")
                self.send_response(status)
                if extra_headers:
                    for name, value in extra_headers:
                        self.send_header(name, value)
                self.send_header("Content-Length", str(len(payload)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(payload)

            def _record(self, method: str, route: str, t_param: str) -> None:
                entry = (method, route, t_param)
                with fixture._lock:
                    fixture._routes.append(entry)
                    if entry != ("GET", "/api", "caps"):
                        fixture._unexpected_routes.append(entry)

            def _reject_unexpected(self, method: str) -> None:
                route = urllib.parse.urlsplit(self.path).path
                self._record(method, route, "")
                self._send_response(500, "unexpected endpoint")

            def do_GET(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                route = parsed.path
                params = urllib.parse.parse_qs(parsed.query, keep_blank_values=True)
                t_param = params.get("t", [""])[0]
                apikey = params.get("apikey", [""])[0]
                self._record("GET", route, t_param)

                if route != "/api" or t_param != "caps":
                    self._send_response(500, "unexpected endpoint")
                    return
                if apikey != fixture.expected_api_key:
                    self._send_response(401, "unauthorized")
                    return

                with fixture._lock:
                    mode = fixture._mode

                if mode == "caps_ok":
                    self._send_response(
                        200,
                        TORZNAB_CAPS_OK_XML,
                        [("Content-Type", "application/xml; charset=utf-8")],
                    )
                elif mode == "caps_movie_ok":
                    self._send_response(
                        200,
                        TORZNAB_CAPS_MOVIE_OK_XML,
                        [("Content-Type", "application/xml; charset=utf-8")],
                    )
                elif mode == "caps_unsupported":
                    self._send_response(
                        200,
                        TORZNAB_CAPS_UNSUPPORTED_XML,
                        [("Content-Type", "application/xml; charset=utf-8")],
                    )
                elif mode == "caps_redirect":
                    self._send_response(
                        302,
                        "",
                        [("Location", f"{fixture.url}/redirected")],
                    )
                else:
                    self._send_response(500, "unknown fixture mode")

            def do_POST(self) -> None:
                self._reject_unexpected("POST")

            def do_PUT(self) -> None:
                self._reject_unexpected("PUT")

            def do_DELETE(self) -> None:
                self._reject_unexpected("DELETE")

            def do_PATCH(self) -> None:
                self._reject_unexpected("PATCH")

            def do_HEAD(self) -> None:
                self._reject_unexpected("HEAD")

        self._server = _ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    @property
    def port(self) -> int:
        return int(self._server.server_address[1])

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)

    def reset_log(self, mode: str = "caps_ok") -> None:
        with self._lock:
            self._routes.clear()
            self._unexpected_routes.clear()
            self._mode = mode

    def snapshot_routes(self) -> tuple[list[tuple[str, str, str]], list[tuple[str, str, str]]]:
        with self._lock:
            return list(self._routes), list(self._unexpected_routes)


def build_guide_config(
    sandbox: Sandbox,
    qbit_url: str,
    allowed_write_categories: list[str],
    extra_toml: str = "",
    torznab_url: str = "http://127.0.0.1:9117/api",
    media_mode: str = "tv",
    qbit_password_ref: str | None = None,
) -> str:
    """Build a private config aligned with docs/TV_WITH_QBITTORRENT.md."""
    cats_toml = json.dumps(allowed_write_categories)
    if media_mode == "tv":
        media_tv_toml = "true"
        media_movies_toml = "false"
        media_roots_toml = json.dumps([str(sandbox.tv_dir)])
        media_section = f"""[media]
tv_root = {json.dumps(str(sandbox.tv_dir))}
tv_download_category = {json.dumps(TEST_CATEGORY)}
auto_import_on_complete = true
tv_automation_enabled = false
tv_automation_dry_run = true"""
    elif media_mode == "movie":
        media_tv_toml = "false"
        media_movies_toml = "true"
        media_roots_toml = json.dumps([str(sandbox.movie_dir)])
        media_section = f"""[media]
movie_root = {json.dumps(str(sandbox.movie_dir))}
movie_download_category = {json.dumps(TEST_MOVIE_CATEGORY)}
movie_canary_item_ids = []
auto_import_on_complete = true"""
    else:
        raise ValueError(f"unsupported media_mode: {media_mode}")

    qbit_password_line = (
        f"\npassword = {json.dumps(qbit_password_ref)}"
        if qbit_password_ref is not None
        else ""
    )

    return f"""[general]
data_dir = {json.dumps(str(sandbox.data_dir))}
db_path = {json.dumps(str(sandbox.data_dir / "app.db"))}
log_level = "info"

[modules]
indexers = true
bt_external = true
usenet = false
media_tv = {media_tv_toml}
media_movies = {media_movies_toml}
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
media_roots = {media_roots_toml}
staging_dir = {json.dumps(str(sandbox.staging_dir))}
import_mode = "hardlink_or_copy"
delete_policy = "safe_hardlink"

{media_section}

[clients]
default_backend = "qbittorrent"
sync_interval_secs = 5

[clients.qbittorrent]
id = {json.dumps(TEST_INSTANCE)}
mode = "external"
url = {json.dumps(qbit_url)}
username = {json.dumps(TEST_USERNAME)}{qbit_password_line}
read_only = true
allowed_write_categories = {cats_toml}
tuner_enabled = false

[[indexers]]
id = "pilot-torznab"
name = "Pilot Torznab"
kind = "torznab"
url = {json.dumps(torznab_url)}
api_key = {json.dumps(TEST_INDEXER_KEY)}
{extra_toml}"""


def extract_guide_toml(doc_path: Path = DOC_PATH) -> str:
    """Extract the fenced TOML config template from docs/TV_WITH_QBITTORRENT.md."""
    content = doc_path.read_text(encoding="utf-8")
    blocks = re.findall(r"```toml\r?\n(.*?)\r?\n```", content, flags=re.DOTALL)
    assert blocks, f"expected fenced toml block in {doc_path}"
    return blocks[0]


def build_doc_template_config(
    sandbox: Sandbox,
    qbit_url: str,
    *,
    allow_tv_category_write: bool = False,
) -> str:
    """Substitute only placeholders in the fenced doc template without stripping fields.

    Preserves the safe read-only doc default (`allowed_write_categories = []`) unless
    `allow_tv_category_write=True` is explicitly requested to exercise a scoped write grant.
    """
    cfg = extract_guide_toml()
    replacements = [
        ("/path/to/monarr-pilot", json.dumps(str(sandbox.root))[1:-1]),
        ("<set-a-private-random-token>", json.dumps(TEST_WEB_TOKEN)[1:-1]),
        ("<qbit-username>", json.dumps(TEST_USERNAME)[1:-1]),
        ("<set-indexer-api-key>", json.dumps(TEST_INDEXER_KEY)[1:-1]),
        ("http://127.0.0.1:8080", qbit_url),
        ('"tv-pilot"', json.dumps(TEST_CATEGORY)),
    ]
    for old, new in replacements:
        assert old in cfg, f"expected placeholder {old!r} in {DOC_PATH}"
        cfg = cfg.replace(old, new)

    assert "allowed_write_categories = []" in cfg, (
        f"expected safe read-only default `allowed_write_categories = []` in {DOC_PATH}"
    )
    if allow_tv_category_write:
        cfg = cfg.replace(
            "allowed_write_categories = []",
            f"allowed_write_categories = [{json.dumps(TEST_CATEGORY)}]",
            1,
        )

    for leftover in (
        "/path/to/monarr-pilot",
        "<set-a-private-random-token>",
        "<qbit-username>",
        "<set-indexer-api-key>",
    ):
        assert leftover not in cfg, f"unresolved placeholder {leftover!r} in doc template"
    assert qbit_url in cfg

    if tomllib is not None:
        parsed = tomllib.loads(cfg)
        qbit = parsed["clients"]["qbittorrent"]
        assert qbit["read_only"] is True
        expected_categories = [TEST_CATEGORY] if allow_tv_category_write else []
        assert qbit["allowed_write_categories"] == expected_categories
        assert parsed["media"]["tv_download_category"] == TEST_CATEGORY

    return cfg


def write_private_config(path: Path, content: str) -> None:
    path.write_text(content, encoding="utf-8")
    os.chmod(path, 0o600)


def snapshot_directories(sandbox: Sandbox) -> dict[str, list[str]]:
    dirs = {
        "data": sandbox.data_dir,
        "downloads": sandbox.downloads_dir,
        "staging": sandbox.staging_dir,
        "tv": sandbox.tv_dir,
        "movies": sandbox.movie_dir,
        "home": sandbox.home_dir,
    }
    state: dict[str, list[str]] = {}
    for label, base in dirs.items():
        entries: list[str] = []
        for root, dirnames, filenames in os.walk(base):
            rel_root = Path(root).relative_to(base)
            for d in sorted(dirnames):
                entries.append(str(rel_root / d) + "/")
            for f in sorted(filenames):
                entries.append(str(rel_root / f))
        state[label] = sorted(entries)
    return state


def create_sandbox(root: Path) -> Sandbox:
    os.chmod(root, 0o700)
    sandbox = Sandbox(
        root=root,
        data_dir=root / "data",
        downloads_dir=root / "downloads",
        staging_dir=root / "staging",
        tv_dir=root / "tv",
        movie_dir=root / "movies",
        home_dir=root / "home",
        config_path=root / "monarr.toml",
    )
    for d in (
        sandbox.data_dir,
        sandbox.downloads_dir,
        sandbox.staging_dir,
        sandbox.tv_dir,
        sandbox.movie_dir,
        sandbox.home_dir,
    ):
        d.mkdir(parents=True, exist_ok=True)
        os.chmod(d, 0o700)
    return sandbox


def _isolated_env(sandbox: Sandbox, vault_key: str | None = None) -> dict[str, str]:
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(sandbox.home_dir),
        "TMPDIR": str(sandbox.root),
    }
    if vault_key is not None:
        env["MONARR_VAULT_KEY"] = vault_key
    return env


def run_secrets_set(
    binary: Path,
    sandbox: Sandbox,
    key: str,
    secret_value: str,
    vault_key: str | None,
) -> subprocess.CompletedProcess[str]:
    env = _isolated_env(sandbox, vault_key=vault_key)
    cmd = [
        str(binary),
        "-c",
        str(sandbox.config_path),
        "secrets",
        "set",
        key,
        "--from-stdin",
    ]
    for arg in cmd:
        assert (
            secret_value not in arg
            and TEST_PASSWORD not in arg
            and SYNTHETIC_VAULT_KEY not in arg
            and WRONG_VAULT_KEY not in arg
        ), "secret must not appear on argv"
    return subprocess.run(
        cmd,
        input=f"{secret_value}\n",
        text=True,
        capture_output=True,
        env=env,
        timeout=20,
        check=False,
    )


def run_check(
    binary: Path,
    sandbox: Sandbox,
    subcommand: str,
    instance: str,
    password_stdin: str | None,
    check_sources: bool = False,
    vault_key: str | None = None,
) -> subprocess.CompletedProcess[str]:
    env = _isolated_env(sandbox, vault_key=vault_key)
    cmd = [str(binary), "-c", str(sandbox.config_path), subcommand, "--instance", instance]
    if check_sources:
        cmd.append("--check-sources")
    stdin_data: str | None = None
    if password_stdin is not None:
        cmd.append("--password-stdin")
        stdin_data = password_stdin
    for arg in cmd:
        assert (
            TEST_PASSWORD not in arg
            and TEST_INDEXER_KEY not in arg
            and SYNTHETIC_VAULT_KEY not in arg
            and WRONG_VAULT_KEY not in arg
        ), "secret must not appear on argv"
    return subprocess.run(
        cmd,
        input=stdin_data,
        text=True,
        capture_output=True,
        env=env,
        timeout=20,
        check=False,
    )


def run_tv_check(
    binary: Path,
    sandbox: Sandbox,
    instance: str,
    password_stdin: str | None,
    check_sources: bool = False,
    vault_key: str | None = None,
) -> subprocess.CompletedProcess[str]:
    return run_check(
        binary,
        sandbox,
        "tv-check",
        instance,
        password_stdin,
        check_sources=check_sources,
        vault_key=vault_key,
    )


def assert_no_leakage(
    output: str,
    fixture: LoopbackQbitFixture,
    sandbox: Sandbox,
    label: str,
    torznab_fixture: LoopbackTorznabFixture | None = None,
) -> None:
    forbidden = [
        TEST_PASSWORD,
        WRONG_PASSWORD,
        TEST_USERNAME,
        TEST_CATEGORY,
        TEST_MOVIE_CATEGORY,
        TEST_WEB_TOKEN,
        TEST_INDEXER_KEY,
        SYNTHETIC_VAULT_KEY,
        WRONG_VAULT_KEY,
        fixture.url,
        f":{fixture.port}",
        "127.0.0.1",
        "http://",
        "https://",
        str(sandbox.root),
        str(sandbox.data_dir),
        str(sandbox.downloads_dir),
        str(sandbox.staging_dir),
        str(sandbox.tv_dir),
        str(sandbox.movie_dir),
    ]
    if torznab_fixture is not None:
        forbidden.extend([torznab_fixture.url, f":{torznab_fixture.port}"])
    for token in forbidden:
        assert token not in output, f"{label}: leaked sensitive value"


def assert_directories_unchanged(before: dict[str, list[str]], sandbox: Sandbox, label: str) -> None:
    after = snapshot_directories(sandbox)
    assert after == before, f"{label}: unexpected directory/DB/vault mutation: {after}"
    for key, entries in after.items():
        assert entries == [], f"{label}: expected empty {key} directory, found {entries}"


def assert_no_vault_key_files(sandbox: Sandbox, label: str) -> None:
    for root, dirnames, filenames in os.walk(sandbox.root):
        for name in dirnames + filenames:
            assert name not in {".vault.key", "vault.key"}, (
                f"{label}: unexpected vault key file {Path(root) / name}"
            )


def _classify_vault_file(rel: str) -> str:
    if rel == "monarr.toml":
        return "config"
    if rel == "data/app.db":
        return "db"
    if rel == "data/app.db-wal":
        return "db-wal"
    if rel == "data/app.db-shm":
        return "db-shm"
    if rel == "data/app.db-journal":
        return "db-journal"
    if rel.startswith("data/"):
        return "data-other"
    return "other"


def _describe_file_meta_changes(before_meta: object, after_meta: object) -> str:
    if not isinstance(before_meta, list) or not isinstance(after_meta, list):
        return "unknown"
    before_map = {entry[0]: entry[1:] for entry in before_meta}
    after_map = {entry[0]: entry[1:] for entry in after_meta}
    changes: set[str] = set()
    for rel in sorted(set(before_map) | set(after_map)):
        cls = _classify_vault_file(str(rel))
        if rel not in before_map:
            changes.add(f"added:{cls}")
        elif rel not in after_map:
            changes.add(f"removed:{cls}")
        elif before_map[rel] != after_map[rel]:
            changes.add(f"modified:{cls}")
    return ", ".join(sorted(changes)) if changes else "none"


def snapshot_vault_state(sandbox: Sandbox) -> dict[str, object]:
    dirs = snapshot_directories(sandbox)
    file_meta: list[tuple[str, int, int, int, str]] = []
    targets: list[tuple[str, Path]] = [("monarr.toml", sandbox.config_path)]
    for root, _, filenames in os.walk(sandbox.data_dir):
        for name in sorted(filenames):
            p = Path(root) / name
            rel = f"data/{p.relative_to(sandbox.data_dir)}"
            targets.append((rel, p))
    for rel, p in sorted(targets, key=lambda item: item[0]):
        if p.exists():
            st = p.stat()
            digest = hashlib.sha256(p.read_bytes()).hexdigest()
            file_meta.append((rel, st.st_mode, st.st_size, st.st_mtime_ns, digest))

    db_schema: list[tuple[object, ...]] = []
    db_rows: dict[str, list[tuple[object, ...]]] = {}
    db_path = sandbox.data_dir / "app.db"
    if db_path.exists():
        # Inspect a private temporary copy of DB+WAL (excluding SHM) so sqlite3
        # never creates -shm or alters metadata in the sandbox under test.
        with tempfile.TemporaryDirectory(prefix="monarr-vault-inspect-") as tmp_dir:
            tmp_root = Path(tmp_dir)
            tmp_db = tmp_root / "app.db"
            shutil.copyfile(db_path, tmp_db)
            wal_path = sandbox.data_dir / "app.db-wal"
            if wal_path.exists():
                shutil.copyfile(wal_path, tmp_root / "app.db-wal")
            conn = sqlite3.connect(f"{tmp_db.as_uri()}?mode=ro", uri=True)
            try:
                db_schema = conn.execute(
                    "SELECT type, name, sql FROM sqlite_master ORDER BY type, name, sql"
                ).fetchall()
                tables = [
                    row[0]
                    for row in conn.execute(
                        "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name"
                    ).fetchall()
                ]
                for tbl in tables:
                    qtbl = '"' + tbl.replace('"', '""') + '"'
                    db_rows[tbl] = conn.execute(f"SELECT * FROM {qtbl}").fetchall()
            finally:
                conn.close()

    return {
        "dirs": dirs,
        "file_meta": file_meta,
        "db_schema": db_schema,
        "db_rows": db_rows,
    }


def assert_vault_state_unchanged(
    before: dict[str, object], sandbox: Sandbox, label: str
) -> None:
    assert_no_vault_key_files(sandbox, label)
    after = snapshot_vault_state(sandbox)
    if after["file_meta"] != before["file_meta"]:
        changed = _describe_file_meta_changes(before["file_meta"], after["file_meta"])
        raise AssertionError(f"{label}: unexpected file metadata/content mutation ({changed})")
    assert after["dirs"] == before["dirs"], f"{label}: unexpected directory mutation"
    assert after["db_schema"] == before["db_schema"], f"{label}: unexpected DB schema mutation"
    assert after["db_rows"] == before["db_rows"], f"{label}: unexpected DB content mutation"
    dirs = after["dirs"]
    assert isinstance(dirs, dict)
    for key in ("downloads", "staging", "tv", "movies", "home"):
        assert dirs[key] == [], f"{label}: expected empty {key} directory, found {dirs[key]}"


def assert_only_allowed_routes(
    fixture: LoopbackQbitFixture,
    label: str,
    allow_source_routes: bool = False,
) -> list[tuple[str, str]]:
    routes, unexpected = fixture.snapshot_routes()
    assert not unexpected, f"{label}: unexpected HTTP routes called: {unexpected}"
    allowed = SOURCE_CHECK_ROUTES if allow_source_routes else ALLOWED_ROUTES
    for method, route in routes:
        if allow_source_routes:
            if "/torrents/" in route:
                assert route == "/api/v2/torrents/categories", (
                    f"{label}: forbidden torrent enumeration route {route}"
                )
            if "preferences" in route:
                assert route == "/api/v2/app/preferences", (
                    f"{label}: forbidden preferences route {route}"
                )
        else:
            assert "/torrents/" not in route, f"{label}: forbidden torrent enumeration route {route}"
            assert "preferences" not in route, f"{label}: forbidden preferences route {route}"
        assert (method, route) in allowed, f"{label}: disallowed route {(method, route)}"
    return routes


def assert_torznab_caps_only(
    torznab_fixture: LoopbackTorznabFixture, label: str
) -> list[tuple[str, str, str]]:
    routes, unexpected = torznab_fixture.snapshot_routes()
    assert not unexpected, f"{label}: unexpected Torznab routes called: {unexpected}"
    assert routes, f"{label}: expected Torznab ?t=caps request"
    for entry in routes:
        assert entry == ("GET", "/api", "caps"), f"{label}: disallowed Torznab request {entry}"
    return routes


def test_external_password_stdin_scoped_write_category(
    binary: Path, fixture: LoopbackQbitFixture, sandbox: Sandbox
) -> None:
    fixture.reset_log()
    cfg_text = build_guide_config(sandbox, fixture.url, [TEST_CATEGORY])
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_tv_check(binary, sandbox, TEST_INSTANCE, f"{TEST_PASSWORD}\n")
    combined = proc.stdout + proc.stderr
    assert proc.returncode == 0, f"expected success, got {proc.returncode}: {proc.stderr}"
    assert_no_leakage(combined, fixture, sandbox, "scoped_write_category")

    report = json.loads(proc.stdout)
    assert report["ready_for_inspection_only"] is True
    assert report["app_version"] == "v5.1.2"
    assert report["api_version"] == "2.11.4"
    assert report["hardlink_possible"] is True
    assert report["read_only"] is True
    assert report["write_permitted"] is True
    assert report["tv_category_write_allowed"] is True
    assert report["auto_import_on_complete"] is True
    assert report["counts"] == {
        "download_roots": 1,
        "path_mappings": 0,
        "allowed_write_categories": 1,
        "tv_canary_items": 0,
    }

    routes = assert_only_allowed_routes(fixture, "scoped_write_category")
    assert ("POST", "/api/v2/auth/login") in routes
    assert ("GET", "/api/v2/app/version") in routes
    assert sandbox.config_path.read_text(encoding="utf-8") == cfg_text
    assert_directories_unchanged(before_dirs, sandbox, "scoped_write_category")


def test_external_password_stdin_read_only_without_category(
    binary: Path, fixture: LoopbackQbitFixture, sandbox: Sandbox
) -> None:
    fixture.reset_log()
    cfg_text = build_guide_config(sandbox, fixture.url, [])
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_tv_check(binary, sandbox, TEST_INSTANCE, f"{TEST_PASSWORD}\n")
    combined = proc.stdout + proc.stderr
    assert proc.returncode == 0, f"expected success, got {proc.returncode}: {proc.stderr}"
    assert_no_leakage(combined, fixture, sandbox, "read_only_without_category")

    report = json.loads(proc.stdout)
    assert report["ready_for_inspection_only"] is True
    assert report["read_only"] is True
    assert report["write_permitted"] is False
    assert report["tv_category_write_allowed"] is False
    assert report["counts"]["allowed_write_categories"] == 0

    routes = assert_only_allowed_routes(fixture, "read_only_without_category")
    assert ("POST", "/api/v2/auth/login") in routes
    assert ("GET", "/api/v2/app/version") in routes
    assert sandbox.config_path.read_text(encoding="utf-8") == cfg_text
    assert_directories_unchanged(before_dirs, sandbox, "read_only_without_category")


def test_wrong_instance_denied_pre_network(
    binary: Path, fixture: LoopbackQbitFixture, sandbox: Sandbox
) -> None:
    fixture.reset_log()
    cfg_text = build_guide_config(sandbox, fixture.url, [TEST_CATEGORY])
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_tv_check(binary, sandbox, "wrong-qbit-instance", f"{TEST_PASSWORD}\n")
    combined = proc.stdout + proc.stderr
    assert proc.returncode != 0, "expected wrong instance to be denied"
    assert "not configured" in proc.stderr
    assert_no_leakage(combined, fixture, sandbox, "wrong_instance")

    routes, unexpected = fixture.snapshot_routes()
    assert routes == [] and unexpected == [], f"expected zero network calls, got {routes}"
    assert_directories_unchanged(before_dirs, sandbox, "wrong_instance")


def test_ambiguous_instance_denied_pre_network(
    binary: Path, fixture: LoopbackQbitFixture, sandbox: Sandbox
) -> None:
    fixture.reset_log()
    extra = f"""
[[clients.qbittorrent_instances]]
id = {json.dumps(TEST_INSTANCE)}
mode = "external"
url = {json.dumps(fixture.url)}
username = {json.dumps(TEST_USERNAME)}
"""
    cfg_text = build_guide_config(sandbox, fixture.url, [TEST_CATEGORY], extra_toml=extra)
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_tv_check(binary, sandbox, TEST_INSTANCE, f"{TEST_PASSWORD}\n")
    combined = proc.stdout + proc.stderr
    assert proc.returncode != 0, "expected ambiguous instance to be denied"
    assert "multiple qBittorrent instances" in proc.stderr
    assert_no_leakage(combined, fixture, sandbox, "ambiguous_instance")

    routes, unexpected = fixture.snapshot_routes()
    assert routes == [] and unexpected == [], f"expected zero network calls, got {routes}"
    assert_directories_unchanged(before_dirs, sandbox, "ambiguous_instance")


def test_auth_failure_sanitized(
    binary: Path, fixture: LoopbackQbitFixture, sandbox: Sandbox
) -> None:
    fixture.reset_log()
    cfg_text = build_guide_config(sandbox, fixture.url, [TEST_CATEGORY])
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_tv_check(binary, sandbox, TEST_INSTANCE, f"{WRONG_PASSWORD}\n")
    combined = proc.stdout + proc.stderr
    assert proc.returncode != 0, "expected authentication failure to exit non-zero"
    assert "failed to connect to external qBittorrent or query capabilities" in proc.stderr
    assert_no_leakage(combined, fixture, sandbox, "auth_failure")

    routes = assert_only_allowed_routes(fixture, "auth_failure")
    assert routes == [("POST", "/api/v2/auth/login")], f"expected only login attempt, got {routes}"
    assert_directories_unchanged(before_dirs, sandbox, "auth_failure")


def test_doc_template_password_stdin_read_only_default(
    binary: Path, fixture: LoopbackQbitFixture, sandbox: Sandbox
) -> None:
    fixture.reset_log()
    cfg_text = build_doc_template_config(sandbox, fixture.url)
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_tv_check(binary, sandbox, TEST_INSTANCE, f"{TEST_PASSWORD}\n")
    combined = proc.stdout + proc.stderr
    assert proc.returncode == 0, f"expected success, got {proc.returncode}: {proc.stderr}"
    assert_no_leakage(combined, fixture, sandbox, "doc_template_default")

    report = json.loads(proc.stdout)
    assert report["ready_for_inspection_only"] is True
    assert report["app_version"] == "v5.1.2"
    assert report["api_version"] == "2.11.4"
    assert report["hardlink_possible"] is True
    assert report["read_only"] is True
    assert report["write_permitted"] is False
    assert report["tv_category_write_allowed"] is False
    assert report["auto_import_on_complete"] is True
    assert report["counts"] == {
        "download_roots": 1,
        "path_mappings": 0,
        "allowed_write_categories": 0,
        "tv_canary_items": 0,
    }

    routes = assert_only_allowed_routes(fixture, "doc_template_default")
    assert ("POST", "/api/v2/auth/login") in routes
    assert ("GET", "/api/v2/app/version") in routes
    assert sandbox.config_path.read_text(encoding="utf-8") == cfg_text
    assert not (sandbox.data_dir / "app.db").exists(), (
        "doc_template_default: unexpected DB file creation"
    )
    assert_directories_unchanged(before_dirs, sandbox, "doc_template_default")


def test_doc_template_password_stdin_read_only_scoped_category(
    binary: Path, fixture: LoopbackQbitFixture, sandbox: Sandbox
) -> None:
    fixture.reset_log()
    cfg_text = build_doc_template_config(
        sandbox, fixture.url, allow_tv_category_write=True
    )
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_tv_check(binary, sandbox, TEST_INSTANCE, f"{TEST_PASSWORD}\n")
    combined = proc.stdout + proc.stderr
    assert proc.returncode == 0, f"expected success, got {proc.returncode}: {proc.stderr}"
    assert_no_leakage(combined, fixture, sandbox, "doc_template")

    report = json.loads(proc.stdout)
    assert report["ready_for_inspection_only"] is True
    assert report["app_version"] == "v5.1.2"
    assert report["api_version"] == "2.11.4"
    assert report["hardlink_possible"] is True
    assert report["read_only"] is True
    assert report["write_permitted"] is True
    assert report["tv_category_write_allowed"] is True
    assert report["auto_import_on_complete"] is True
    assert report["counts"] == {
        "download_roots": 1,
        "path_mappings": 0,
        "allowed_write_categories": 1,
        "tv_canary_items": 0,
    }

    routes = assert_only_allowed_routes(fixture, "doc_template")
    assert ("POST", "/api/v2/auth/login") in routes
    assert ("GET", "/api/v2/app/version") in routes
    assert sandbox.config_path.read_text(encoding="utf-8") == cfg_text
    assert not (sandbox.data_dir / "app.db").exists(), "doc_template: unexpected DB file creation"
    assert_directories_unchanged(before_dirs, sandbox, "doc_template")


@dataclass(frozen=True)
class MediaSpec:
    media_mode: str
    subcommand: str
    category: str
    category_write_key: str
    canary_count_key: str
    torznab_ok_mode: str
    torznab_capable_key: str


TV_SPEC = MediaSpec(
    media_mode="tv",
    subcommand="tv-check",
    category=TEST_CATEGORY,
    category_write_key="tv_category_write_allowed",
    canary_count_key="tv_canary_items",
    torznab_ok_mode="caps_ok",
    torznab_capable_key="torznab_tv_capable",
)

MOVIE_SPEC = MediaSpec(
    media_mode="movie",
    subcommand="movie-check",
    category=TEST_MOVIE_CATEGORY,
    category_write_key="movie_category_write_allowed",
    canary_count_key="movie_canary_items",
    torznab_ok_mode="caps_movie_ok",
    torznab_capable_key="torznab_movie_capable",
)


def _qbit_categories_payload(save_path: Path | None, category: str = TEST_CATEGORY) -> str:
    if save_path is None:
        return json.dumps({})
    return json.dumps(
        {
            category: {
                "name": category,
                "savePath": str(save_path),
            }
        }
    )


def _qbit_preferences_payload(
    save_path: Path,
    auto_tmm_enabled: bool = True,
    use_category_paths_in_manual_mode: bool | None = None,
) -> str:
    payload: dict[str, object] = {
        "auto_tmm_enabled": auto_tmm_enabled,
        "save_path": str(save_path),
    }
    if use_category_paths_in_manual_mode is not None:
        payload["use_category_paths_in_manual_mode"] = use_category_paths_in_manual_mode
    return json.dumps(payload)


def _verify_scoped_write_category(
    binary: Path,
    fixture: LoopbackQbitFixture,
    sandbox: Sandbox,
    spec: MediaSpec,
    label: str,
) -> None:
    fixture.reset_log()
    cfg_text = build_guide_config(
        sandbox,
        fixture.url,
        [spec.category],
        media_mode=spec.media_mode,
    )
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_check(binary, sandbox, spec.subcommand, TEST_INSTANCE, f"{TEST_PASSWORD}\n")
    combined = proc.stdout + proc.stderr
    assert proc.returncode == 0, f"expected success, got {proc.returncode}: {proc.stderr}"
    assert_no_leakage(combined, fixture, sandbox, label)

    report = json.loads(proc.stdout)
    assert report["ready_for_inspection_only"] is True
    assert report["app_version"] == "v5.1.2"
    assert report["api_version"] == "2.11.4"
    assert report["hardlink_possible"] is True
    assert report["read_only"] is True
    assert report["write_permitted"] is True
    assert report[spec.category_write_key] is True
    assert report["auto_import_on_complete"] is True
    assert "source_checks" not in report, f"unexpected source_checks in default report: {report}"
    assert report["counts"] == {
        "download_roots": 1,
        "path_mappings": 0,
        "allowed_write_categories": 1,
        spec.canary_count_key: 0,
    }

    routes = assert_only_allowed_routes(fixture, label)
    assert ("POST", "/api/v2/auth/login") in routes
    assert ("GET", "/api/v2/app/version") in routes
    assert sandbox.config_path.read_text(encoding="utf-8") == cfg_text
    assert_directories_unchanged(before_dirs, sandbox, label)


def _verify_read_only_without_category(
    binary: Path,
    fixture: LoopbackQbitFixture,
    sandbox: Sandbox,
    spec: MediaSpec,
    label: str,
) -> None:
    fixture.reset_log()
    cfg_text = build_guide_config(sandbox, fixture.url, [], media_mode=spec.media_mode)
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_check(binary, sandbox, spec.subcommand, TEST_INSTANCE, f"{TEST_PASSWORD}\n")
    combined = proc.stdout + proc.stderr
    assert proc.returncode == 0, f"expected success, got {proc.returncode}: {proc.stderr}"
    assert_no_leakage(combined, fixture, sandbox, label)

    report = json.loads(proc.stdout)
    assert report["ready_for_inspection_only"] is True
    assert report["read_only"] is True
    assert report["write_permitted"] is False
    assert report[spec.category_write_key] is False
    assert report["counts"]["allowed_write_categories"] == 0

    routes = assert_only_allowed_routes(fixture, label)
    assert ("POST", "/api/v2/auth/login") in routes
    assert ("GET", "/api/v2/app/version") in routes
    assert sandbox.config_path.read_text(encoding="utf-8") == cfg_text
    assert_directories_unchanged(before_dirs, sandbox, label)


def _verify_wrong_instance_denied_pre_network(
    binary: Path,
    fixture: LoopbackQbitFixture,
    sandbox: Sandbox,
    spec: MediaSpec,
    label: str,
) -> None:
    fixture.reset_log()
    cfg_text = build_guide_config(
        sandbox,
        fixture.url,
        [spec.category],
        media_mode=spec.media_mode,
    )
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_check(binary, sandbox, spec.subcommand, "wrong-qbit-instance", f"{TEST_PASSWORD}\n")
    combined = proc.stdout + proc.stderr
    assert proc.returncode != 0, "expected wrong instance to be denied"
    assert "not configured" in proc.stderr
    assert_no_leakage(combined, fixture, sandbox, label)

    routes, unexpected = fixture.snapshot_routes()
    assert routes == [] and unexpected == [], f"expected zero network calls, got {routes}"
    assert_directories_unchanged(before_dirs, sandbox, label)


def _verify_auth_failure_sanitized(
    binary: Path,
    fixture: LoopbackQbitFixture,
    sandbox: Sandbox,
    spec: MediaSpec,
    label: str,
) -> None:
    fixture.reset_log()
    cfg_text = build_guide_config(
        sandbox,
        fixture.url,
        [spec.category],
        media_mode=spec.media_mode,
    )
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_check(binary, sandbox, spec.subcommand, TEST_INSTANCE, f"{WRONG_PASSWORD}\n")
    combined = proc.stdout + proc.stderr
    assert proc.returncode != 0, "expected authentication failure to exit non-zero"
    assert "failed to connect to external qBittorrent or query capabilities" in proc.stderr
    assert_no_leakage(combined, fixture, sandbox, label)

    routes = assert_only_allowed_routes(fixture, label)
    assert routes == [("POST", "/api/v2/auth/login")], f"expected only login attempt, got {routes}"
    assert_directories_unchanged(before_dirs, sandbox, label)


def _verify_check_sources_success(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
    spec: MediaSpec,
    label: str,
) -> None:
    fixture.reset_log(
        allow_source_routes=True,
        categories_json=_qbit_categories_payload(sandbox.downloads_dir, spec.category),
        preferences_json=_qbit_preferences_payload(sandbox.downloads_dir, auto_tmm_enabled=True),
    )
    torznab_fixture.reset_log(mode=spec.torznab_ok_mode)
    cfg_text = build_guide_config(
        sandbox,
        fixture.url,
        [spec.category],
        torznab_url=f"{torznab_fixture.url}/api",
        media_mode=spec.media_mode,
    )
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_check(
        binary,
        sandbox,
        spec.subcommand,
        TEST_INSTANCE,
        f"{TEST_PASSWORD}\n",
        check_sources=True,
    )
    combined = proc.stdout + proc.stderr
    assert proc.returncode == 0, f"expected success, got {proc.returncode}: {proc.stderr}"
    assert_no_leakage(
        combined, fixture, sandbox, label, torznab_fixture=torznab_fixture
    )

    report = json.loads(proc.stdout)
    assert report["ready_for_inspection_only"] is True
    assert report["app_version"] == "v5.1.2"
    assert report["api_version"] == "2.11.4"
    assert report["hardlink_possible"] is True
    assert report[spec.category_write_key] is True
    assert report["counts"] == {
        "download_roots": 1,
        "path_mappings": 0,
        "allowed_write_categories": 1,
        spec.canary_count_key: 0,
    }
    assert report["source_checks"] == {
        "category_path_verified": True,
        spec.torznab_capable_key: 1,
    }

    qbit_routes = assert_only_allowed_routes(
        fixture, label, allow_source_routes=True
    )
    assert qbit_routes.count(("GET", "/api/v2/torrents/categories")) == 1
    assert qbit_routes.count(("GET", "/api/v2/app/preferences")) == 1
    assert qbit_routes.index(("GET", "/api/v2/torrents/categories")) < qbit_routes.index(
        ("GET", "/api/v2/app/preferences")
    )
    assert_torznab_caps_only(torznab_fixture, label)
    assert sandbox.config_path.read_text(encoding="utf-8") == cfg_text
    assert not (sandbox.data_dir / "app.db").exists(), f"{label}: unexpected DB creation"
    assert_directories_unchanged(before_dirs, sandbox, label)


def _verify_check_sources_default_no_extra_network(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
    spec: MediaSpec,
    label: str,
) -> None:
    fixture.reset_log(allow_source_routes=False)
    torznab_fixture.reset_log(mode=spec.torznab_ok_mode)
    cfg_text = build_guide_config(
        sandbox,
        fixture.url,
        [spec.category],
        torznab_url=f"{torznab_fixture.url}/api",
        media_mode=spec.media_mode,
    )
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_check(binary, sandbox, spec.subcommand, TEST_INSTANCE, f"{TEST_PASSWORD}\n")
    combined = proc.stdout + proc.stderr
    assert proc.returncode == 0, f"expected success, got {proc.returncode}: {proc.stderr}"
    assert_no_leakage(
        combined, fixture, sandbox, label, torznab_fixture=torznab_fixture
    )

    report = json.loads(proc.stdout)
    assert "source_checks" not in report, f"unexpected source_checks in default report: {report}"
    assert_only_allowed_routes(fixture, label, allow_source_routes=False)
    torznab_routes, torznab_unexpected = torznab_fixture.snapshot_routes()
    assert torznab_routes == [] and torznab_unexpected == [], (
        f"expected zero Torznab requests without --check-sources, got {torznab_routes}"
    )
    assert sandbox.config_path.read_text(encoding="utf-8") == cfg_text
    assert_directories_unchanged(before_dirs, sandbox, label)


def _verify_check_sources_missing_category(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
    spec: MediaSpec,
    label: str,
) -> None:
    fixture.reset_log(
        allow_source_routes=True,
        categories_json=_qbit_categories_payload(None, spec.category),
        preferences_json=_qbit_preferences_payload(sandbox.downloads_dir, auto_tmm_enabled=True),
    )
    torznab_fixture.reset_log(mode=spec.torznab_ok_mode)
    cfg_text = build_guide_config(
        sandbox,
        fixture.url,
        [spec.category],
        torznab_url=f"{torznab_fixture.url}/api",
        media_mode=spec.media_mode,
    )
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_check(
        binary,
        sandbox,
        spec.subcommand,
        TEST_INSTANCE,
        f"{TEST_PASSWORD}\n",
        check_sources=True,
    )
    combined = proc.stdout + proc.stderr
    assert proc.returncode != 0, "expected missing qBittorrent category to fail --check-sources"
    assert_no_leakage(
        combined, fixture, sandbox, label, torznab_fixture=torznab_fixture
    )
    assert_only_allowed_routes(fixture, label, allow_source_routes=True)
    assert_directories_unchanged(before_dirs, sandbox, label)


def _verify_check_sources_category_outside_root(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
    spec: MediaSpec,
    label: str,
) -> None:
    fixture.reset_log(
        allow_source_routes=True,
        categories_json=_qbit_categories_payload(sandbox.staging_dir, spec.category),
        preferences_json=_qbit_preferences_payload(sandbox.downloads_dir, auto_tmm_enabled=True),
    )
    torznab_fixture.reset_log(mode=spec.torznab_ok_mode)
    cfg_text = build_guide_config(
        sandbox,
        fixture.url,
        [spec.category],
        torznab_url=f"{torznab_fixture.url}/api",
        media_mode=spec.media_mode,
    )
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_check(
        binary,
        sandbox,
        spec.subcommand,
        TEST_INSTANCE,
        f"{TEST_PASSWORD}\n",
        check_sources=True,
    )
    combined = proc.stdout + proc.stderr
    assert proc.returncode != 0, "expected category path outside download_roots to fail --check-sources"
    assert_no_leakage(
        combined, fixture, sandbox, label, torznab_fixture=torznab_fixture
    )
    assert_only_allowed_routes(fixture, label, allow_source_routes=True)
    assert_directories_unchanged(before_dirs, sandbox, label)


def _verify_check_sources_manual_mode_save_path_outside_root(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
    spec: MediaSpec,
    label: str,
) -> None:
    fixture.reset_log(
        allow_source_routes=True,
        categories_json=_qbit_categories_payload(sandbox.downloads_dir, spec.category),
        preferences_json=_qbit_preferences_payload(
            sandbox.staging_dir,
            auto_tmm_enabled=False,
            use_category_paths_in_manual_mode=False,
        ),
    )
    torznab_fixture.reset_log(mode=spec.torznab_ok_mode)
    cfg_text = build_guide_config(
        sandbox,
        fixture.url,
        [spec.category],
        torznab_url=f"{torznab_fixture.url}/api",
        media_mode=spec.media_mode,
    )
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_check(
        binary,
        sandbox,
        spec.subcommand,
        TEST_INSTANCE,
        f"{TEST_PASSWORD}\n",
        check_sources=True,
    )
    combined = proc.stdout + proc.stderr
    assert proc.returncode != 0, (
        "expected manual-mode save_path outside download_roots to fail --check-sources"
    )
    assert_no_leakage(
        combined, fixture, sandbox, label, torznab_fixture=torznab_fixture
    )
    qbit_routes = assert_only_allowed_routes(fixture, label, allow_source_routes=True)
    assert ("GET", "/api/v2/torrents/categories") in qbit_routes
    assert ("GET", "/api/v2/app/preferences") in qbit_routes
    assert_directories_unchanged(before_dirs, sandbox, label)


def _verify_check_sources_torznab_failure(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
    spec: MediaSpec,
    torznab_mode: str,
    failure_msg: str,
    label: str,
) -> None:
    fixture.reset_log(
        allow_source_routes=True,
        categories_json=_qbit_categories_payload(sandbox.downloads_dir, spec.category),
        preferences_json=_qbit_preferences_payload(sandbox.downloads_dir, auto_tmm_enabled=True),
    )
    torznab_fixture.reset_log(mode=torznab_mode)
    cfg_text = build_guide_config(
        sandbox,
        fixture.url,
        [spec.category],
        torznab_url=f"{torznab_fixture.url}/api",
        media_mode=spec.media_mode,
    )
    write_private_config(sandbox.config_path, cfg_text)
    before_dirs = snapshot_directories(sandbox)

    proc = run_check(
        binary,
        sandbox,
        spec.subcommand,
        TEST_INSTANCE,
        f"{TEST_PASSWORD}\n",
        check_sources=True,
    )
    combined = proc.stdout + proc.stderr
    assert proc.returncode != 0, failure_msg
    assert_no_leakage(
        combined, fixture, sandbox, label, torznab_fixture=torznab_fixture
    )
    assert_only_allowed_routes(fixture, label, allow_source_routes=True)
    assert_torznab_caps_only(torznab_fixture, label)
    assert_directories_unchanged(before_dirs, sandbox, label)


def test_check_sources_success(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_success(
        binary, fixture, torznab_fixture, sandbox, TV_SPEC, "check_sources_success"
    )


def test_check_sources_default_no_extra_network(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_default_no_extra_network(
        binary, fixture, torznab_fixture, sandbox, TV_SPEC, "default_no_extra_network"
    )


def test_check_sources_missing_category(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_missing_category(
        binary, fixture, torznab_fixture, sandbox, TV_SPEC, "check_sources_missing_category"
    )


def test_check_sources_category_outside_root(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_category_outside_root(
        binary, fixture, torznab_fixture, sandbox, TV_SPEC, "check_sources_outside_root"
    )


def test_check_sources_manual_mode_save_path_outside_root(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_manual_mode_save_path_outside_root(
        binary,
        fixture,
        torznab_fixture,
        sandbox,
        TV_SPEC,
        "check_sources_manual_mode_save_path_outside_root",
    )


def test_check_sources_unsupported_torznab_caps(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_torznab_failure(
        binary,
        fixture,
        torznab_fixture,
        sandbox,
        TV_SPEC,
        "caps_unsupported",
        "expected unsupported Torznab caps to fail --check-sources",
        "check_sources_unsupported_caps",
    )


def test_check_sources_redirect_torznab_caps(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_torznab_failure(
        binary,
        fixture,
        torznab_fixture,
        sandbox,
        TV_SPEC,
        "caps_redirect",
        "expected redirected Torznab caps to fail --check-sources",
        "check_sources_redirect_caps",
    )


def test_movie_external_password_stdin_scoped_write_category(
    binary: Path, fixture: LoopbackQbitFixture, sandbox: Sandbox
) -> None:
    _verify_scoped_write_category(
        binary, fixture, sandbox, MOVIE_SPEC, "movie_scoped_write_category"
    )


def test_movie_external_password_stdin_read_only_without_category(
    binary: Path, fixture: LoopbackQbitFixture, sandbox: Sandbox
) -> None:
    _verify_read_only_without_category(
        binary, fixture, sandbox, MOVIE_SPEC, "movie_read_only_without_category"
    )


def test_movie_wrong_instance_denied_pre_network(
    binary: Path, fixture: LoopbackQbitFixture, sandbox: Sandbox
) -> None:
    _verify_wrong_instance_denied_pre_network(
        binary, fixture, sandbox, MOVIE_SPEC, "movie_wrong_instance"
    )


def test_movie_auth_failure_sanitized(
    binary: Path, fixture: LoopbackQbitFixture, sandbox: Sandbox
) -> None:
    _verify_auth_failure_sanitized(
        binary, fixture, sandbox, MOVIE_SPEC, "movie_auth_failure"
    )


def test_movie_check_sources_success(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_success(
        binary, fixture, torznab_fixture, sandbox, MOVIE_SPEC, "movie_check_sources_success"
    )


def test_movie_check_sources_default_no_extra_network(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_default_no_extra_network(
        binary,
        fixture,
        torznab_fixture,
        sandbox,
        MOVIE_SPEC,
        "movie_default_no_extra_network",
    )


def test_movie_check_sources_missing_category(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_missing_category(
        binary,
        fixture,
        torznab_fixture,
        sandbox,
        MOVIE_SPEC,
        "movie_check_sources_missing_category",
    )


def test_movie_check_sources_category_outside_root(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_category_outside_root(
        binary,
        fixture,
        torznab_fixture,
        sandbox,
        MOVIE_SPEC,
        "movie_check_sources_outside_root",
    )


def test_movie_check_sources_manual_mode_save_path_outside_root(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_manual_mode_save_path_outside_root(
        binary,
        fixture,
        torznab_fixture,
        sandbox,
        MOVIE_SPEC,
        "movie_check_sources_manual_mode_save_path_outside_root",
    )


def test_movie_check_sources_tv_only_caps_fails(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_torznab_failure(
        binary,
        fixture,
        torznab_fixture,
        sandbox,
        MOVIE_SPEC,
        "caps_ok",
        "expected TV-only Torznab caps to fail movie-check --check-sources",
        "movie_check_sources_tv_only_caps",
    )


def test_movie_check_sources_redirect_torznab_caps(
    binary: Path,
    fixture: LoopbackQbitFixture,
    torznab_fixture: LoopbackTorznabFixture,
    sandbox: Sandbox,
) -> None:
    _verify_check_sources_torznab_failure(
        binary,
        fixture,
        torznab_fixture,
        sandbox,
        MOVIE_SPEC,
        "caps_redirect",
        "expected redirected Torznab caps to fail movie-check --check-sources",
        "movie_check_sources_redirect_caps",
    )


def _seed_vault_qbit_password(
    binary: Path,
    fixture: LoopbackQbitFixture,
    sandbox: Sandbox,
    vault_key: str,
    password_ref: str = TEST_VAULT_REF,
) -> str:
    cfg_text = build_guide_config(
        sandbox,
        fixture.url,
        [TEST_CATEGORY],
        qbit_password_ref=password_ref,
    )
    assert TEST_PASSWORD not in cfg_text, "plaintext password must not appear in config"
    assert SYNTHETIC_VAULT_KEY not in cfg_text, "vault key must not appear in config"
    assert password_ref in cfg_text, "expected vault reference in config"
    write_private_config(sandbox.config_path, cfg_text)

    proc = run_secrets_set(binary, sandbox, TEST_VAULT_SLOT, TEST_PASSWORD, vault_key)
    combined = proc.stdout + proc.stderr
    assert proc.returncode == 0, f"secrets set failed ({proc.returncode}): {proc.stderr}"
    assert_no_leakage(combined, fixture, sandbox, "vault_secrets_set")
    assert_no_vault_key_files(sandbox, "vault_secrets_set")
    assert (sandbox.data_dir / "app.db").is_file(), "expected secrets set to create app.db"
    return cfg_text


def test_vault_password_ref_tv_check_read_only(
    binary: Path, fixture: LoopbackQbitFixture
) -> None:
    with tempfile.TemporaryDirectory(prefix="monarr-tv-check-vault-") as tmp:
        sandbox = create_sandbox(Path(tmp))
        cfg_text = _seed_vault_qbit_password(binary, fixture, sandbox, SYNTHETIC_VAULT_KEY)
        before = snapshot_vault_state(sandbox)
        db_rows = before["db_rows"]
        assert isinstance(db_rows, dict) and "secrets_vault" in db_rows
        assert any(row[0] == TEST_VAULT_SLOT for row in db_rows["secrets_vault"]), (
            "expected seeded qBit password slot in secrets_vault"
        )

        fixture.reset_log()
        proc = run_tv_check(
            binary,
            sandbox,
            TEST_INSTANCE,
            password_stdin=None,
            vault_key=SYNTHETIC_VAULT_KEY,
        )
        combined = proc.stdout + proc.stderr
        assert proc.returncode == 0, f"expected vault tv-check success, got {proc.returncode}: {proc.stderr}"
        assert_no_leakage(combined, fixture, sandbox, "vault_tv_check")

        report = json.loads(proc.stdout)
        assert report["ready_for_inspection_only"] is True
        assert report["app_version"] == "v5.1.2"
        assert report["api_version"] == "2.11.4"
        assert report["hardlink_possible"] is True
        assert report["read_only"] is True
        assert report["write_permitted"] is True
        assert report["tv_category_write_allowed"] is True
        assert report["auto_import_on_complete"] is True

        routes = assert_only_allowed_routes(fixture, "vault_tv_check")
        assert ("POST", "/api/v2/auth/login") in routes
        assert ("GET", "/api/v2/app/version") in routes
        assert sandbox.config_path.read_text(encoding="utf-8") == cfg_text
        assert_vault_state_unchanged(before, sandbox, "vault_tv_check")


def test_vault_wrong_key_denied_pre_login(
    binary: Path, fixture: LoopbackQbitFixture
) -> None:
    with tempfile.TemporaryDirectory(prefix="monarr-tv-check-vault-wrong-key-") as tmp:
        sandbox = create_sandbox(Path(tmp))
        cfg_text = _seed_vault_qbit_password(binary, fixture, sandbox, SYNTHETIC_VAULT_KEY)
        before = snapshot_vault_state(sandbox)

        fixture.reset_log()
        proc = run_tv_check(
            binary,
            sandbox,
            TEST_INSTANCE,
            password_stdin=None,
            vault_key=WRONG_VAULT_KEY,
        )
        combined = proc.stdout + proc.stderr
        assert proc.returncode != 0, "expected wrong MONARR_VAULT_KEY to fail pre-login"
        assert_no_leakage(combined, fixture, sandbox, "vault_wrong_key")

        routes, unexpected = fixture.snapshot_routes()
        assert routes == [] and unexpected == [], f"expected zero network calls, got {routes}"
        assert sandbox.config_path.read_text(encoding="utf-8") == cfg_text
        assert_vault_state_unchanged(before, sandbox, "vault_wrong_key")


def test_vault_missing_env_key_denied_pre_login(
    binary: Path, fixture: LoopbackQbitFixture
) -> None:
    with tempfile.TemporaryDirectory(prefix="monarr-tv-check-vault-no-key-") as tmp:
        sandbox = create_sandbox(Path(tmp))
        cfg_text = _seed_vault_qbit_password(binary, fixture, sandbox, SYNTHETIC_VAULT_KEY)
        before = snapshot_vault_state(sandbox)

        fixture.reset_log()
        proc = run_tv_check(
            binary,
            sandbox,
            TEST_INSTANCE,
            password_stdin=None,
            vault_key=None,
        )
        combined = proc.stdout + proc.stderr
        assert proc.returncode != 0, "expected missing MONARR_VAULT_KEY to fail pre-login"
        assert_no_leakage(combined, fixture, sandbox, "vault_missing_env_key")

        routes, unexpected = fixture.snapshot_routes()
        assert routes == [] and unexpected == [], f"expected zero network calls, got {routes}"
        assert sandbox.config_path.read_text(encoding="utf-8") == cfg_text
        assert_vault_state_unchanged(before, sandbox, "vault_missing_env_key")


def test_vault_missing_secret_slot_denied_pre_login(
    binary: Path, fixture: LoopbackQbitFixture
) -> None:
    with tempfile.TemporaryDirectory(prefix="monarr-tv-check-vault-missing-slot-") as tmp:
        sandbox = create_sandbox(Path(tmp))
        _seed_vault_qbit_password(binary, fixture, sandbox, SYNTHETIC_VAULT_KEY)
        cfg_text = build_guide_config(
            sandbox,
            fixture.url,
            [TEST_CATEGORY],
            qbit_password_ref=TEST_MISSING_VAULT_REF,
        )
        write_private_config(sandbox.config_path, cfg_text)
        before = snapshot_vault_state(sandbox)

        fixture.reset_log()
        proc = run_tv_check(
            binary,
            sandbox,
            TEST_INSTANCE,
            password_stdin=None,
            vault_key=SYNTHETIC_VAULT_KEY,
        )
        combined = proc.stdout + proc.stderr
        assert proc.returncode != 0, "expected missing vault slot to fail pre-login"
        assert_no_leakage(combined, fixture, sandbox, "vault_missing_slot")

        routes, unexpected = fixture.snapshot_routes()
        assert routes == [] and unexpected == [], f"expected zero network calls, got {routes}"
        assert sandbox.config_path.read_text(encoding="utf-8") == cfg_text
        assert_vault_state_unchanged(before, sandbox, "vault_missing_slot")

    with tempfile.TemporaryDirectory(prefix="monarr-tv-check-vault-missing-db-") as tmp:
        empty_sandbox = create_sandbox(Path(tmp))
        cfg_text = build_guide_config(
            empty_sandbox,
            fixture.url,
            [TEST_CATEGORY],
            qbit_password_ref=TEST_VAULT_REF,
        )
        write_private_config(empty_sandbox.config_path, cfg_text)
        before_dirs = snapshot_directories(empty_sandbox)

        fixture.reset_log()
        proc = run_tv_check(
            binary,
            empty_sandbox,
            TEST_INSTANCE,
            password_stdin=None,
            vault_key=SYNTHETIC_VAULT_KEY,
        )
        combined = proc.stdout + proc.stderr
        assert proc.returncode != 0, "expected missing vault DB to fail pre-login"
        assert_no_leakage(combined, fixture, empty_sandbox, "vault_missing_db")

        routes, unexpected = fixture.snapshot_routes()
        assert routes == [] and unexpected == [], f"expected zero network calls, got {routes}"
        assert_no_vault_key_files(empty_sandbox, "vault_missing_db")
        assert_directories_unchanged(before_dirs, empty_sandbox, "vault_missing_db")


def test_vault_snapshot_preserves_wal_without_shm(
    _binary: Path, _fixture: LoopbackQbitFixture
) -> None:
    with tempfile.TemporaryDirectory(prefix="monarr-tv-check-wal-snapshot-") as tmp:
        sandbox = create_sandbox(Path(tmp))
        with tempfile.TemporaryDirectory(prefix="monarr-wal-seed-") as seed_tmp:
            seed_db = Path(seed_tmp) / "app.db"
            conn = sqlite3.connect(seed_db)
            try:
                conn.execute("PRAGMA journal_mode=WAL")
                conn.execute("PRAGMA wal_autocheckpoint=0")
                conn.execute("CREATE TABLE wal_probe (id INTEGER PRIMARY KEY, val TEXT)")
                conn.execute("INSERT INTO wal_probe (id, val) VALUES (1, 'from-wal')")
                conn.commit()
                shutil.copyfile(seed_db, sandbox.data_dir / "app.db")
                seed_wal = Path(f"{seed_db}-wal")
                assert seed_wal.is_file(), "expected WAL file during active WAL transaction"
                shutil.copyfile(seed_wal, sandbox.data_dir / "app.db-wal")
            finally:
                conn.close()

        assert not (sandbox.data_dir / "app.db-shm").exists()
        before = snapshot_vault_state(sandbox)
        assert not (sandbox.data_dir / "app.db-shm").exists(), (
            "snapshot_vault_state must not create app.db-shm"
        )
        file_names = [entry[0] for entry in before["file_meta"]]  # type: ignore[index]
        assert "data/app.db" in file_names and "data/app.db-wal" in file_names
        assert "data/app.db-shm" not in file_names
        db_rows = before["db_rows"]
        assert isinstance(db_rows, dict) and db_rows.get("wal_probe") == [(1, "from-wal")], (
            "snapshot_vault_state must inspect WAL contents"
        )
        assert_vault_state_unchanged(before, sandbox, "snapshot_wal_no_shm")

        (sandbox.data_dir / "app.db-shm").write_bytes(b"shm")
        try:
            assert_vault_state_unchanged(before, sandbox, "snapshot_shm_mutation")
        except AssertionError as exc:
            assert "added:db-shm" in str(exc), f"unexpected mutation diagnostic: {exc}"
        else:
            raise AssertionError("expected added app.db-shm to fail assert_vault_state_unchanged")


def run_self_test() -> int:
    """Offline check of docs/TV_WITH_QBITTORRENT.md template parsing and write-grant toggle."""
    with tempfile.TemporaryDirectory(prefix="monarr-tv-check-selftest-") as tmp:
        sandbox = create_sandbox(Path(tmp))
        qbit_url = "http://127.0.0.1:18080"
        ro_cfg = build_doc_template_config(sandbox, qbit_url)
        assert "allowed_write_categories = []" in ro_cfg
        scoped_cfg = build_doc_template_config(
            sandbox, qbit_url, allow_tv_category_write=True
        )
        assert f"allowed_write_categories = [{json.dumps(TEST_CATEGORY)}]" in scoped_cfg
    print("PASS verify_tv_check --self-test (doc template read-only default + explicit tv-pilot write grant)")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Smoke test `monarr tv-check` and `monarr movie-check` against disposable loopback fixtures."
    )
    parser.add_argument("--binary", type=Path, help="Path to the monarr binary")
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline doc-template assertions without invoking a monarr binary",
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

    fixture = LoopbackQbitFixture(TEST_USERNAME, TEST_PASSWORD)
    torznab_fixture = LoopbackTorznabFixture(TEST_INDEXER_KEY)
    fixture.start()
    torznab_fixture.start()
    try:
        with tempfile.TemporaryDirectory(prefix="monarr-tv-check-smoke-") as tmp:
            sandbox = create_sandbox(Path(tmp))

            tests = [
                test_external_password_stdin_scoped_write_category,
                test_external_password_stdin_read_only_without_category,
                test_wrong_instance_denied_pre_network,
                test_ambiguous_instance_denied_pre_network,
                test_auth_failure_sanitized,
                test_doc_template_password_stdin_read_only_default,
                test_doc_template_password_stdin_read_only_scoped_category,
                test_movie_external_password_stdin_scoped_write_category,
                test_movie_external_password_stdin_read_only_without_category,
                test_movie_wrong_instance_denied_pre_network,
                test_movie_auth_failure_sanitized,
            ]
            for test_fn in tests:
                test_fn(binary, fixture, sandbox)
                print(f"PASS {test_fn.__name__}")

            vault_tests = [
                test_vault_snapshot_preserves_wal_without_shm,
                test_vault_password_ref_tv_check_read_only,
                test_vault_wrong_key_denied_pre_login,
                test_vault_missing_env_key_denied_pre_login,
                test_vault_missing_secret_slot_denied_pre_login,
            ]
            for test_fn in vault_tests:
                test_fn(binary, fixture)
                print(f"PASS {test_fn.__name__}")

            source_tests = [
                test_check_sources_success,
                test_check_sources_default_no_extra_network,
                test_check_sources_missing_category,
                test_check_sources_category_outside_root,
                test_check_sources_manual_mode_save_path_outside_root,
                test_check_sources_unsupported_torznab_caps,
                test_check_sources_redirect_torznab_caps,
                test_movie_check_sources_success,
                test_movie_check_sources_default_no_extra_network,
                test_movie_check_sources_missing_category,
                test_movie_check_sources_category_outside_root,
                test_movie_check_sources_manual_mode_save_path_outside_root,
                test_movie_check_sources_tv_only_caps_fails,
                test_movie_check_sources_redirect_torznab_caps,
            ]
            for test_fn in source_tests:
                test_fn(binary, fixture, torznab_fixture, sandbox)
                print(f"PASS {test_fn.__name__}")
    finally:
        torznab_fixture.stop()
        fixture.stop()

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
