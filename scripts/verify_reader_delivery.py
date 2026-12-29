#!/usr/bin/env python3
"""Isolated CLI + loopback HTTP verification for `monarr reader-delivery` (P11/P12).

Exercises the real `monarr` binary against a real committed publication
(created via `verify_reader_import.py` / `verify_reader_check.py` helpers) and
a disposable loopback Komga HTTP stub:
  1. Isolated temp dirs, config, SQLite DB, media, and clean private env.
  2. Unsent local status (`{"action":"status","state":"unsent"}`) with 0 writes
     and 0 HTTP requests.
  3. Pre-request refusals (nonzero exit, 0 HTTP requests, 0 receipt writes, no
     new DB, no secret/path leaks):
     - `--origin` without `--token-stdin`
     - invalid `--file-id` / `--identity`
     - wrong `--sha256` revision
     - deactivated `book_catalog` module
     - `lock_runtime_mutations = true`
     - missing DB file (must not create a new DB)
     - `--origin` without `--allow-library-scan` on an unsent target
  4. Readback mismatch (`state="readback_mismatch"`) -> `readback_required`
     local status -> readback-only recovery without `--allow-library-scan`
     (`state="confirmed"`, 0 duplicate POSTs) -> `confirmed` local status ->
     re-delivery on same target with 0 duplicate POSTs.
  5. Freshly opted-in scan once on a second target (`--instance komga-fresh`),
     followed by reopened same-target confirmation with 0 duplicate POSTs.
"""

from __future__ import annotations

import argparse
import hashlib
import http.server
import json
import os
import secrets
import shutil
import socketserver
import sqlite3
import subprocess
import sys
import tempfile
import threading
import urllib.parse
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_arr_backup as vab  # noqa: E402
import verify_reader_check as vrc  # noqa: E402
import verify_reader_import as vri  # noqa: E402

COMMAND_TIMEOUT_SECS = 20


class _ThreadingHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class FakeKomgaServer:
    """Loopback Komga HTTP stub recording all requests and serving readback JSON."""

    def __init__(
        self,
        *,
        api_key: str,
        library_id: str,
        series_id: str,
        book_id: str,
        page_count: int,
        saved_page: int,
    ) -> None:
        self._lock = threading.Lock()
        self._api_key = api_key
        self._library_id = library_id
        self._series_id = series_id
        self._book_id = book_id
        self._page_count = page_count
        self._saved_page = saved_page
        self._requests: list[dict[str, Any]] = []
        stub = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: object) -> None:
                return

            def _send_json(self, status: int, payload: dict[str, Any] | None) -> None:
                body = b"" if payload is None else json.dumps(payload).encode("utf-8")
                self.send_response(status)
                if payload is not None:
                    self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                if body:
                    self.wfile.write(body)

            def _record_and_check_auth(self, method: str) -> str | None:
                parsed = urllib.parse.urlsplit(self.path)
                api_key_hdr = self.headers.get("X-Api-Key")
                with stub._lock:
                    stub._requests.append(
                        {
                            "method": method,
                            "path": parsed.path,
                            "has_valid_api_key": api_key_hdr == stub._api_key,
                        }
                    )
                    expected_key = stub._api_key
                if api_key_hdr != expected_key:
                    self._send_json(401, {"error": "unauthorized"})
                    return None
                return parsed.path

            def do_GET(self) -> None:
                path = self._record_and_check_auth("GET")
                if path is None:
                    return
                with stub._lock:
                    book_id = stub._book_id
                    library_id = stub._library_id
                    series_id = stub._series_id
                    page_count = stub._page_count
                    saved_page = stub._saved_page
                if path == f"/api/v1/books/{book_id}":
                    self._send_json(
                        200,
                        {
                            "id": book_id,
                            "libraryId": library_id,
                            "seriesId": series_id,
                            "media": {"pagesCount": page_count},
                            "readProgress": {
                                "page": saved_page,
                                "completed": saved_page == page_count,
                            },
                        },
                    )
                    return
                self._send_json(404, {"error": "not found"})

            def do_POST(self) -> None:
                path = self._record_and_check_auth("POST")
                if path is None:
                    return
                with stub._lock:
                    library_id = stub._library_id
                if path == f"/api/v1/libraries/{library_id}/scan":
                    self._send_json(202, None)
                    return
                self._send_json(404, {"error": "not found"})

        self._server = _ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    @property
    def origin(self) -> str:
        port = int(self._server.server_address[1])
        return f"http://127.0.0.1:{port}"

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=5)

    def set_saved_page(self, saved_page: int) -> None:
        with self._lock:
            self._saved_page = saved_page

    def reset_requests(self) -> None:
        with self._lock:
            self._requests.clear()

    def snapshot_requests(self) -> list[dict[str, Any]]:
        with self._lock:
            return list(self._requests)


def run_cli(
    *,
    binary: str,
    cfg_path: Path,
    env: dict[str, str],
    cwd_dir: Path,
    leak_checks: list[str],
    args: list[str],
    stdin_text: str | None = None,
) -> subprocess.CompletedProcess[bytes]:
    cmd = [binary, "-c", str(cfg_path), "reader-delivery", *args]
    proc = subprocess.run(
        cmd,
        input=None if stdin_text is None else stdin_text.encode("utf-8"),
        capture_output=True,
        env=env,
        cwd=str(cwd_dir),
        timeout=COMMAND_TIMEOUT_SECS,
        check=False,
    )
    vab.assert_no_leaks(proc.stdout, leak_checks)
    vab.assert_no_leaks(proc.stderr, leak_checks)
    return proc


def parse_json_stdout(proc: subprocess.CompletedProcess[bytes], label: str) -> dict[str, Any]:
    if proc.returncode != 0:
        raise AssertionError(
            f"{label}: expected exit 0, got {proc.returncode}; stderr={proc.stderr.decode('utf-8', errors='replace')!r}"
        )
    text = proc.stdout.decode("utf-8", errors="strict").strip()
    try:
        payload = json.loads(text)
    except json.JSONDecodeError as exc:
        raise AssertionError(f"{label}: stdout is not valid JSON ({exc}): {text!r}") from exc
    if not isinstance(payload, dict):
        raise AssertionError(f"{label}: expected JSON object, got {payload!r}")
    return payload


SQLITE_COMPANION_SUFFIXES = ("-wal", "-shm", "-journal")


def _validate_confined_sqlite_path(
    db_path: Path,
    *,
    confined_root: Path | None = None,
) -> Path:
    """Validate that `db_path` and any SQLite companions are confined non-symlink files."""
    path = Path(os.path.abspath(os.fspath(db_path)))
    if not os.path.lexists(path):
        raise AssertionError(f"SQLite database does not exist: {path}")
    if path.is_symlink():
        raise AssertionError(f"refusing symlinked SQLite database: {path}")
    if not path.is_file():
        raise AssertionError(f"SQLite database path is not a regular file: {path}")

    if confined_root is not None:
        root_abs = Path(os.path.abspath(os.fspath(confined_root)))
        if root_abs.is_symlink() or not root_abs.is_dir():
            raise AssertionError(f"invalid confined SQLite root: {root_abs}")
        try:
            rel = path.relative_to(root_abs)
        except ValueError as exc:
            raise AssertionError(
                f"SQLite database {path} escapes confined root {root_abs}"
            ) from exc
        cursor = root_abs
        for part in rel.parts:
            cursor = cursor / part
            if cursor.is_symlink():
                raise AssertionError(f"refusing symlink in SQLite path: {cursor}")
        if not path.resolve().is_relative_to(root_abs.resolve()):
            raise AssertionError(
                f"resolved SQLite database {path} escapes confined root {root_abs}"
            )

    db_str = os.fspath(path)
    for suffix in SQLITE_COMPANION_SUFFIXES:
        companion = Path(f"{db_str}{suffix}")
        if os.path.lexists(companion):
            if companion.is_symlink():
                raise AssertionError(f"refusing symlinked SQLite {suffix} companion")
            if not companion.is_file():
                raise AssertionError(f"SQLite {suffix} companion is not a regular file")

    return path


def query_sqlite_ro_wal(
    db_path: Path,
    sql: str,
    params: tuple[Any, ...] = (),
    *,
    confined_root: Path | None = None,
    stopped_fixture: bool = False,
) -> list[tuple[Any, ...]]:
    """Query an existing SQLite DB in WAL-aware read-only mode (`PRAGMA query_only=ON`)."""
    path = _validate_confined_sqlite_path(db_path, confined_root=confined_root)
    # macOS SQLite can fail to read a checkpointed WAL-mode file without its
    # sidecars. Only a stopped, confined fixture may use the immutable reader.
    if stopped_fixture and confined_root is not None and not any(
        os.path.lexists(f"{path}{suffix}") for suffix in ("-wal", "-journal")
    ):
        if os.path.lexists(f"{path}-shm"):
            # The last CLI can leave just the shared-memory index. Keep it
            # untouched and read a private copy of the checkpointed database.
            with tempfile.TemporaryDirectory(dir=confined_root) as temp:
                snapshot = Path(temp) / "snapshot.db"
                shutil.copyfile(path, snapshot)
                rows = vab.query_sqlite_ro(snapshot, sql, params)
            if any(os.path.lexists(f"{path}{suffix}") for suffix in ("-wal", "-journal")):
                raise AssertionError("SQLite journal appeared during a stopped fixture read")
        else:
            rows = vab.query_sqlite_ro(path, sql, params)
        _validate_confined_sqlite_path(path, confined_root=confined_root)
        return rows
    uri = f"{path.as_uri()}?mode=ro"
    conn = sqlite3.connect(uri, uri=True)
    try:
        conn.execute("PRAGMA query_only=ON")
        rows = conn.execute(sql, params).fetchall()
    finally:
        conn.close()
    _validate_confined_sqlite_path(path, confined_root=confined_root)
    return rows


def fingerprint_sqlite_state(
    db_path: Path,
    *,
    confined_root: Path | None = None,
) -> tuple[tuple[int, str], tuple[int, str] | None]:
    """Fingerprint main DB bytes plus any nonempty `-wal` data, ignoring empty WAL and `-shm`."""
    path = _validate_confined_sqlite_path(db_path, confined_root=confined_root)
    db_bytes = path.read_bytes()
    main_fp = (len(db_bytes), hashlib.sha256(db_bytes).hexdigest())

    wal_path = Path(f"{os.fspath(path)}-wal")
    wal_fp: tuple[int, str] | None = None
    if os.path.lexists(wal_path):
        wal_bytes = wal_path.read_bytes()
        if wal_bytes:
            wal_fp = (len(wal_bytes), hashlib.sha256(wal_bytes).hexdigest())
    return (main_fp, wal_fp)


def assert_receipt_count(
    db_path: Path,
    expected_receipt_count: int,
    label: str,
    *,
    confined_root: Path | None = None,
) -> None:
    """Check receipt count after the fixture's daemon and CLI have exited."""
    rows = query_sqlite_ro_wal(
        db_path,
        "SELECT COUNT(*) FROM reader_deliveries",
        (),
        confined_root=confined_root,
        stopped_fixture=True,
    )
    if rows != [(expected_receipt_count,)]:
        raise AssertionError(
            f"{label}: reader_deliveries count={rows}, expected {expected_receipt_count}"
        )


def verify_wal_ro_verifier_regression(tmp_root: Path) -> None:
    """Focused regression for WAL-aware read-only verification and fingerprinting."""
    selftest_dir = tmp_root / "wal-verifier-selftest"
    selftest_dir.mkdir(mode=0o700, exist_ok=True)
    os.chmod(selftest_dir, 0o700)

    db_file = selftest_dir / "sample.db"
    conn = sqlite3.connect(db_file)
    try:
        conn.execute("PRAGMA journal_mode=WAL")
        conn.execute("PRAGMA wal_autocheckpoint=0")
        conn.execute("CREATE TABLE reader_deliveries (id INTEGER PRIMARY KEY)")
        conn.execute("INSERT INTO reader_deliveries DEFAULT VALUES")
        conn.commit()
        pending = fingerprint_sqlite_state(db_file, confined_root=selftest_dir)
        if pending[1] is None:
            raise AssertionError("wal-regression: expected a pending WAL")
        assert_receipt_count(db_file, 1, "wal-regression-pending", confined_root=selftest_dir)
        if fingerprint_sqlite_state(db_file, confined_root=selftest_dir) != pending:
            raise AssertionError("wal-regression: query modified the pending WAL or database")
        conn.execute("DELETE FROM reader_deliveries")
        conn.commit()
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchall()
    finally:
        conn.close()

    wal_file = Path(f"{os.fspath(db_file)}-wal")
    shm_file = Path(f"{os.fspath(db_file)}-shm")
    if os.path.lexists(wal_file):
        if wal_file.stat().st_size:
            raise AssertionError("wal-regression: checkpoint left a nonempty WAL")
        wal_file.unlink()
    if os.path.lexists(shm_file):
        shm_file.unlink()

    fp_before = fingerprint_sqlite_state(db_file, confined_root=selftest_dir)
    assert_receipt_count(db_file, 0, "wal-regression-checkpointed", confined_root=selftest_dir)
    vab.assert_no_sqlite_sidecars(db_file, context="checkpointed delivery fixture")
    if fingerprint_sqlite_state(db_file, confined_root=selftest_dir) != fp_before:
        raise AssertionError("wal-regression: query modified the checkpointed database")

    # A leftover index alone must not require creating a WAL in the fixture.
    shm_file.write_bytes(b"\x00" * 32)
    os.chmod(shm_file, 0o600)
    assert_receipt_count(db_file, 0, "wal-regression-index-only", confined_root=selftest_dir)
    if os.path.lexists(wal_file) or shm_file.read_bytes() != b"\x00" * 32:
        raise AssertionError("wal-regression: query modified the index-only fixture")

    # Empty -wal (length 0) and -shm must be allowed and fingerprint identically to absent -wal.
    wal_file.write_bytes(b"")
    os.chmod(wal_file, 0o600)
    fp_empty_wal = fingerprint_sqlite_state(db_file, confined_root=selftest_dir)
    if fp_empty_wal != fp_before:
        raise AssertionError("wal-regression: empty WAL and -shm changed persistent fingerprint")
    assert_receipt_count(db_file, 0, "wal-regression-empty-wal", confined_root=selftest_dir)

    # Nonempty -wal must change the fingerprint.
    wal_file.write_bytes(b"nonempty-wal-data")
    fp_nonempty_wal = fingerprint_sqlite_state(db_file, confined_root=selftest_dir)
    if fp_nonempty_wal == fp_before:
        raise AssertionError("wal-regression: nonempty WAL failed to change fingerprint")

    # Symlinked companion and missing DB must be refused without creating files.
    wal_file.unlink()
    wal_file.symlink_to(db_file)
    try:
        query_sqlite_ro_wal(
            db_file,
            "SELECT COUNT(*) FROM reader_deliveries",
            (),
            confined_root=selftest_dir,
        )
    except AssertionError:
        pass
    else:
        raise AssertionError("wal-regression: expected symlinked -wal companion to be refused")

    missing_file = selftest_dir / "missing.db"
    try:
        query_sqlite_ro_wal(
            missing_file,
            "SELECT COUNT(*) FROM reader_deliveries",
            (),
            confined_root=selftest_dir,
        )
    except AssertionError:
        pass
    else:
        raise AssertionError("wal-regression: expected missing DB to be refused")
    if os.path.lexists(missing_file):
        raise AssertionError("wal-regression: missing DB check created file")


def assert_cli_refused(
    proc: subprocess.CompletedProcess[bytes],
    stub: FakeKomgaServer,
    db_path: Path,
    expected_receipt_count: int,
    label: str,
    *,
    confined_root: Path | None = None,
) -> None:
    if proc.returncode == 0:
        raise AssertionError(
            f"{label}: expected nonzero exit on refusal, got 0; stdout={proc.stdout!r}"
        )
    reqs = stub.snapshot_requests()
    if reqs:
        raise AssertionError(f"{label}: expected 0 HTTP requests on refusal, got {reqs}")
    assert_receipt_count(
        db_path,
        expected_receipt_count,
        label,
        confined_root=confined_root,
    )


def shared_flags(
    *,
    file_id: str,
    sha256_hex: str,
    principal: str,
    instance: str,
    identity: str,
    edition: str | None = None,
) -> list[str]:
    flags = [
        "--file-id",
        file_id,
        "--sha256",
        sha256_hex,
        "--principal",
        principal,
        "--instance",
        instance,
        "--identity",
        identity,
    ]
    if edition is not None:
        flags.extend(["--edition", edition])
    return flags


def komga_subcommand(
    *,
    library_id: str,
    series_id: str,
    book_id: str,
    page_count: int,
    saved_page: int,
) -> list[str]:
    return [
        "komga",
        "--library",
        library_id,
        "--series",
        series_id,
        "--book",
        book_id,
        "--page-count",
        str(page_count),
        "--saved-page",
        str(saved_page),
    ]


def _strip_authorized_paths(
    obj: Any,
    *,
    allowed_exact_root: Path | None = None,
    allowed_dest_parent: Path | None = None,
) -> Any:
    if isinstance(obj, dict):
        cleaned: dict[str, Any] = {}
        for k, v in obj.items():
            if k == "root_path" and allowed_exact_root is not None and isinstance(v, str):
                if Path(v).resolve() != allowed_exact_root.resolve():
                    raise AssertionError(
                        f"unexpected root_path {v!r} != {str(allowed_exact_root)!r}"
                    )
                continue
            if k == "dest_path" and allowed_dest_parent is not None and isinstance(v, str):
                if not Path(v).resolve().is_relative_to(allowed_dest_parent.resolve()):
                    raise AssertionError(
                        f"unexpected dest_path {v!r} outside {str(allowed_dest_parent)!r}"
                    )
                continue
            cleaned[k] = _strip_authorized_paths(
                v,
                allowed_exact_root=allowed_exact_root,
                allowed_dest_parent=allowed_dest_parent,
            )
        return cleaned
    if isinstance(obj, list):
        return [
            _strip_authorized_paths(
                item,
                allowed_exact_root=allowed_exact_root,
                allowed_dest_parent=allowed_dest_parent,
            )
            for item in obj
        ]
    return obj


def assert_remaining_no_leaks(
    payload: Any,
    leak_checks: list[str],
    *,
    allowed_exact_root: Path | None = None,
    allowed_dest_parent: Path | None = None,
) -> None:
    cleaned = _strip_authorized_paths(
        payload,
        allowed_exact_root=allowed_exact_root,
        allowed_dest_parent=allowed_dest_parent,
    )
    vab.assert_no_leaks(json.dumps(cleaned).encode("utf-8"), leak_checks)


def seed_committed_comic(
    *,
    binary: str,
    cfg_path: Path,
    port: int,
    dl_root: Path,
    comic_root: Path,
    env: dict[str, str],
    cwd_dir: Path,
    auth_token: str,
    secrets_and_paths: list[str],
    leak_checks: list[str],
    active_children: list[Any],
) -> dict[str, str]:
    proc = vab.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)
    try:
        item = vri.local_api_json(
            port,
            "POST",
            "/api/v1/library",
            auth_token,
            secrets_and_paths,
            payload={"kind": "comic", "title": "Reader Delivery Comic", "monitored": True},
            expected=(201,),
        )
        if "root_path" not in item:
            raise AssertionError(f"seed_committed_comic: missing root_path in {item!r}")
        assert_remaining_no_leaks(item, leak_checks, allowed_exact_root=comic_root)
        item_id = str(item["id"])
        node = vri.local_api_json(
            port,
            "POST",
            f"/api/v1/library/{item_id}/nodes",
            auth_token,
            leak_checks,
            payload={
                "node_kind": "issue",
                "title": "Issue 1",
                "monitored": True,
                "index_number": 1,
                "status": "wanted",
            },
            expected=(201,),
        )
        node_id = str(node["id"])

        src_path = dl_root / "reader_delivery_comic.cbz"
        vrc.build_valid_cbz(src_path)
        src_sha = vab.sha256_file(src_path)

        resp = vri.submit_manual_import(
            port,
            auth_token,
            secrets_and_paths,
            src_path=src_path,
            item_id=item_id,
            node_id=node_id,
            release_title="Reader Delivery Comic Valid",
        )
        assert_remaining_no_leaks(resp, leak_checks, allowed_dest_parent=comic_root)
        imported = resp.get("imported") or []
        failed = resp.get("failed") or []
        if failed or len(imported) != 1:
            raise AssertionError(
                f"seed_committed_comic: expected 1 import and 0 failures, got {resp}"
            )
        imp = imported[0]
        media_file_id = str(imp["media_file_id"])
        dest_path = Path(imp["dest_path"])
        if not dest_path.resolve().is_relative_to(comic_root.resolve()):
            raise AssertionError(f"seed_committed_comic: unexpected dest_path {dest_path}")

        vri.assert_provenance_complete(
            port,
            auth_token,
            secrets_and_paths,
            item_id,
            node_id,
            media_file_id,
            dest_path,
            "seed_committed_comic",
        )
        return {
            "item_id": item_id,
            "node_id": node_id,
            "media_file_id": media_file_id,
            "sha256": src_sha,
        }
    finally:
        vab.stop_monarr(proc, active_children)


def run_verification(binary: str, keep_temp: bool) -> None:
    tmp_root = Path(tempfile.mkdtemp(prefix="monarr-reader-delivery-")).resolve()
    os.chmod(tmp_root, 0o700)
    active_children: list[Any] = []
    stub: FakeKomgaServer | None = None
    try:
        home_dir = tmp_root / "home"
        tmp_dir = tmp_root / "tmp"
        cwd_dir = tmp_root / "cwd"
        data_dir = tmp_root / "data"
        dl_root = tmp_root / "downloads"
        media_root = tmp_root / "media"
        book_root = media_root / "books"
        comic_root = book_root / "comics"
        manga_root = book_root / "manga"
        tv_root = media_root / "tv"
        movie_root = media_root / "movies"
        music_root = media_root / "music"
        staging_dir = tmp_root / "staging"
        for d in (
            home_dir,
            tmp_dir,
            cwd_dir,
            data_dir,
            dl_root,
            book_root,
            comic_root,
            manga_root,
            tv_root,
            movie_root,
            music_root,
            staging_dir,
        ):
            d.mkdir(parents=True, exist_ok=True)
            os.chmod(d, 0o700)

        db_path = data_dir / "monarr.db"
        cfg_path = tmp_root / "monarr.toml"
        port = vab.free_loopback_port()
        auth_token = secrets.token_hex(32)
        komga_token = f"komga-secret-{secrets.token_hex(16)}"
        env = vab.private_env(tmp_dir, home_dir)
        secrets_and_paths = [
            auth_token,
            komga_token,
            str(db_path),
            str(cfg_path),
            str(home_dir),
        ]
        leak_checks = [
            *secrets_and_paths,
            str(tmp_root),
        ]

        cfg_kwargs: dict[str, Any] = {
            "data_dir": data_dir,
            "db_path": db_path,
            "dl_root": dl_root,
            "book_root": book_root,
            "tv_root": tv_root,
            "movie_root": movie_root,
            "music_root": music_root,
            "staging_dir": staging_dir,
            "port": port,
            "auth_token": auth_token,
        }
        vri.write_reader_import_config(cfg_path, **cfg_kwargs)

        pub = seed_committed_comic(
            binary=binary,
            cfg_path=cfg_path,
            port=port,
            dl_root=dl_root,
            comic_root=comic_root,
            env=env,
            cwd_dir=cwd_dir,
            auth_token=auth_token,
            secrets_and_paths=secrets_and_paths,
            leak_checks=leak_checks,
            active_children=active_children,
        )

        principal = "reader-user-1"
        instance_primary = "komga-main"
        instance_fresh = "komga-fresh"
        library_id = "lib-comics-1"
        series_id = "series-1"
        book_id = "book-1"
        page_count = 120
        saved_page = 45

        stub = FakeKomgaServer(
            api_key=komga_token,
            library_id=library_id,
            series_id=series_id,
            book_id=book_id,
            page_count=page_count,
            saved_page=saved_page - 1,  # Start mismatched for readback_mismatch test.
        )
        stub.start()

        base_shared = shared_flags(
            file_id=pub["media_file_id"],
            sha256_hex=pub["sha256"],
            principal=principal,
            instance=instance_primary,
            identity=pub["item_id"],
        )
        komga_args = komga_subcommand(
            library_id=library_id,
            series_id=series_id,
            book_id=book_id,
            page_count=page_count,
            saved_page=saved_page,
        )

        # 1. Unsent local status: JSON only, 0 writes, 0 HTTP requests.
        verify_wal_ro_verifier_regression(tmp_root)
        before_unsent_fp = fingerprint_sqlite_state(db_path, confined_root=data_dir)
        assert_receipt_count(db_path, 0, "pre-unsent-status", confined_root=data_dir)
        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, *komga_args],
        )
        status_payload = parse_json_stdout(proc, "unsent-status")
        if status_payload != {"action": "status", "state": "unsent"}:
            raise AssertionError(f"unsent-status: unexpected payload {status_payload!r}")
        if stub.snapshot_requests():
            raise AssertionError("unsent-status: unexpected HTTP requests")
        after_unsent_fp = fingerprint_sqlite_state(db_path, confined_root=data_dir)
        if after_unsent_fp != before_unsent_fp:
            raise AssertionError(
                f"unsent-status: unexpected persistent SQLite write ({before_unsent_fp!r} -> {after_unsent_fp!r})"
            )
        assert_receipt_count(db_path, 0, "unsent-status", confined_root=data_dir)

        # 2. Pre-request refusals: missing token-stdin, invalid identity, wrong revision,
        #    deactivated module, locked controls, missing DB, and missing scan opt-in.
        origin_flags = ["--origin", stub.origin, "--token-stdin", "--loopback-fixture"]

        # 2a. --origin without --token-stdin
        assert_receipt_count(db_path, 0, "pre-missing-token-stdin", confined_root=data_dir)
        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, "--origin", stub.origin, "--loopback-fixture", "--allow-library-scan", *komga_args],
        )
        assert_cli_refused(proc, stub, db_path, 0, "missing-token-stdin", confined_root=data_dir)

        # 2b. Invalid file-id, invalid catalog identity, invalid edition, and wrong revision
        for label, bad_shared in (
            (
                "invalid-file-id",
                shared_flags(
                    file_id="nonexistent-file-id",
                    sha256_hex=pub["sha256"],
                    principal=principal,
                    instance=instance_primary,
                    identity=pub["item_id"],
                ),
            ),
            (
                "invalid-identity",
                shared_flags(
                    file_id=pub["media_file_id"],
                    sha256_hex=pub["sha256"],
                    principal=principal,
                    instance=instance_primary,
                    identity="wrong-catalog-item-id",
                ),
            ),
            (
                "invalid-edition",
                shared_flags(
                    file_id=pub["media_file_id"],
                    sha256_hex=pub["sha256"],
                    principal=principal,
                    instance=instance_primary,
                    identity=pub["item_id"],
                    edition="nonexistent-edition",
                ),
            ),
            (
                "wrong-revision",
                shared_flags(
                    file_id=pub["media_file_id"],
                    sha256_hex=("0" * 64) if pub["sha256"] != ("0" * 64) else ("1" * 64),
                    principal=principal,
                    instance=instance_primary,
                    identity=pub["item_id"],
                ),
            ),
        ):
            assert_receipt_count(db_path, 0, f"pre-{label}", confined_root=data_dir)
            stub.reset_requests()
            proc = run_cli(
                binary=binary,
                cfg_path=cfg_path,
                env=env,
                cwd_dir=cwd_dir,
                leak_checks=leak_checks,
                args=[*bad_shared, *origin_flags, "--allow-library-scan", *komga_args],
                stdin_text=komga_token,
            )
            assert_cli_refused(proc, stub, db_path, 0, label, confined_root=data_dir)

        # 2c. Deactivated media-illustrated (illustrated_catalog) module
        disabled_cfg = tmp_root / "monarr-disabled-illustrated.toml"
        vri.write_reader_import_config(
            disabled_cfg,
            **{**cfg_kwargs, "book_catalog": True, "illustrated_catalog": False},
        )
        assert_receipt_count(db_path, 0, "pre-deactivated-module", confined_root=data_dir)
        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=disabled_cfg,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=[*leak_checks, str(disabled_cfg)],
            args=[*base_shared, *origin_flags, "--allow-library-scan", *komga_args],
            stdin_text=komga_token,
        )
        assert_cli_refused(proc, stub, db_path, 0, "deactivated-module", confined_root=data_dir)

        # 2d. Locked runtime mutations
        locked_cfg = tmp_root / "monarr-locked.toml"
        locked_text = cfg_path.read_text(encoding="utf-8").replace(
            "lock_runtime_mutations = false",
            "lock_runtime_mutations = true",
        )
        locked_cfg.write_text(locked_text, encoding="utf-8")
        os.chmod(locked_cfg, 0o600)
        assert_receipt_count(db_path, 0, "pre-locked-mutations", confined_root=data_dir)
        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=locked_cfg,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=[*leak_checks, str(locked_cfg)],
            args=[*base_shared, *origin_flags, "--allow-library-scan", *komga_args],
            stdin_text=komga_token,
        )
        assert_cli_refused(proc, stub, db_path, 0, "locked-mutations", confined_root=data_dir)

        # 2e. Missing DB file must fail without creating a new DB
        missing_db_dir = tmp_root / "missing-db-dir"
        missing_db_path = missing_db_dir / "monarr.db"
        missing_db_cfg = tmp_root / "monarr-missing-db.toml"
        missing_db_cfg.write_text(
            cfg_path.read_text(encoding="utf-8").replace(str(db_path), str(missing_db_path)),
            encoding="utf-8",
        )
        os.chmod(missing_db_cfg, 0o600)
        assert_receipt_count(db_path, 0, "pre-missing-db", confined_root=data_dir)
        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=missing_db_cfg,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=[*leak_checks, str(missing_db_cfg), str(missing_db_path)],
            args=[*base_shared, *komga_args],
        )
        if proc.returncode == 0 or os.path.lexists(missing_db_path):
            raise AssertionError("missing-db: expected refusal without creating a new DB")
        for suffix in SQLITE_COMPANION_SUFFIXES:
            if os.path.lexists(Path(f"{os.fspath(missing_db_path)}{suffix}")):
                raise AssertionError(f"missing-db: unexpected {suffix} sidecar created")
        assert_receipt_count(db_path, 0, "missing-db", confined_root=data_dir)

        # 2f. Unsent target without --allow-library-scan refuses before HTTP requests
        assert_receipt_count(db_path, 0, "pre-missing-scan-opt-in", confined_root=data_dir)
        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, *origin_flags, *komga_args],
            stdin_text=komga_token,
        )
        assert_cli_refused(proc, stub, db_path, 0, "missing-scan-opt-in", confined_root=data_dir)

        # 3. Readback mismatch -> readback_required status -> readback-only recovery (0 duplicate POSTs).
        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, *origin_flags, "--allow-library-scan", *komga_args],
            stdin_text=komga_token,
        )
        mismatch_payload = parse_json_stdout(proc, "deliver-readback-mismatch")
        if mismatch_payload != {"action": "deliver", "state": "readback_mismatch"}:
            raise AssertionError(
                f"deliver-readback-mismatch: unexpected payload {mismatch_payload!r}"
            )
        reqs = stub.snapshot_requests()
        posts = [r for r in reqs if r["method"] == "POST"]
        gets = [r for r in reqs if r["method"] == "GET"]
        if (
            len(posts) != 1
            or posts[0]["path"] != f"/api/v1/libraries/{library_id}/scan"
            or len(gets) != 1
            or gets[0]["path"] != f"/api/v1/books/{book_id}"
            or not all(r["has_valid_api_key"] for r in reqs)
        ):
            raise AssertionError(f"deliver-readback-mismatch: unexpected requests {reqs}")

        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, *komga_args],
        )
        req_status = parse_json_stdout(proc, "readback-required-status")
        if req_status != {"action": "status", "state": "readback_required"}:
            raise AssertionError(f"readback-required-status: unexpected payload {req_status!r}")
        if stub.snapshot_requests():
            raise AssertionError("readback-required-status: unexpected HTTP requests")

        # Fix stub readback and recover without --allow-library-scan (readback-only recovery).
        stub.set_saved_page(saved_page)
        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, *origin_flags, *komga_args],
            stdin_text=komga_token,
        )
        recovered = parse_json_stdout(proc, "readback-only-recovery")
        if recovered != {"action": "deliver", "state": "confirmed"}:
            raise AssertionError(f"readback-only-recovery: unexpected payload {recovered!r}")
        reqs = stub.snapshot_requests()
        if (
            any(r["method"] == "POST" for r in reqs)
            or len(reqs) != 1
            or reqs[0]["method"] != "GET"
            or reqs[0]["path"] != f"/api/v1/books/{book_id}"
            or not reqs[0]["has_valid_api_key"]
        ):
            raise AssertionError(
                f"readback-only-recovery: expected exactly 1 authenticated GET and 0 POSTs, got {reqs}"
            )

        # Confirmed local status + reopened same-target confirm with 0 duplicate POSTs.
        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, *komga_args],
        )
        conf_status = parse_json_stdout(proc, "confirmed-status")
        if conf_status != {"action": "status", "state": "confirmed"}:
            raise AssertionError(f"confirmed-status: unexpected payload {conf_status!r}")
        if stub.snapshot_requests():
            raise AssertionError("confirmed-status: unexpected HTTP requests")

        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*base_shared, *origin_flags, "--allow-library-scan", *komga_args],
            stdin_text=komga_token,
        )
        reopen_primary = parse_json_stdout(proc, "reopen-same-target-primary")
        if reopen_primary != {"action": "deliver", "state": "confirmed"}:
            raise AssertionError(
                f"reopen-same-target-primary: unexpected payload {reopen_primary!r}"
            )
        reopen_reqs = stub.snapshot_requests()
        if any(r["method"] == "POST" for r in reopen_reqs) or not all(
            r["has_valid_api_key"] for r in reopen_reqs
        ):
            raise AssertionError(
                f"reopen-same-target-primary: unexpected duplicate POST or unauthenticated request {reopen_reqs}"
            )

        # 4. Freshly opted-in scan once on a distinct target (`komga-fresh`), then reopen same target.
        fresh_shared = shared_flags(
            file_id=pub["media_file_id"],
            sha256_hex=pub["sha256"],
            principal=principal,
            instance=instance_fresh,
            identity=pub["item_id"],
        )
        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*fresh_shared, *origin_flags, "--allow-library-scan", *komga_args],
            stdin_text=komga_token,
        )
        fresh_confirm = parse_json_stdout(proc, "fresh-opted-in-deliver")
        if fresh_confirm != {"action": "deliver", "state": "confirmed"}:
            raise AssertionError(
                f"fresh-opted-in-deliver: unexpected payload {fresh_confirm!r}"
            )
        fresh_reqs = stub.snapshot_requests()
        if (
            [r["method"] for r in fresh_reqs] != ["POST", "GET"]
            or fresh_reqs[0]["path"] != f"/api/v1/libraries/{library_id}/scan"
            or fresh_reqs[1]["path"] != f"/api/v1/books/{book_id}"
            or not all(r["has_valid_api_key"] for r in fresh_reqs)
        ):
            raise AssertionError(
                f"fresh-opted-in-deliver: expected authenticated [POST, GET], got {fresh_reqs}"
            )

        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=leak_checks,
            args=[*fresh_shared, *origin_flags, "--allow-library-scan", *komga_args],
            stdin_text=komga_token,
        )
        fresh_reopen = parse_json_stdout(proc, "fresh-reopen-same-target")
        if fresh_reopen != {"action": "deliver", "state": "confirmed"}:
            raise AssertionError(
                f"fresh-reopen-same-target: unexpected payload {fresh_reopen!r}"
            )
        fresh_reopen_reqs = stub.snapshot_requests()
        if any(r["method"] == "POST" for r in fresh_reopen_reqs) or not all(
            r["has_valid_api_key"] for r in fresh_reopen_reqs
        ):
            raise AssertionError(
                f"fresh-reopen-same-target: unexpected duplicate POST or unauthenticated request {fresh_reopen_reqs}"
            )

        # 5. Rejected Komga API key: claim is durably recorded before the uncertain POST,
        #    so 401 leaves the receipt in `readback_required` (`state='claimed'`) and
        #    any retry must perform readback only (no second POST, no token leak).
        bad_auth_shared = shared_flags(
            file_id=pub["media_file_id"],
            sha256_hex=pub["sha256"],
            principal=principal,
            instance="komga-bad-auth",
            identity=pub["item_id"],
        )
        bad_komga_token = f"komga-wrong-{secrets.token_hex(12)}"
        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=[*leak_checks, bad_komga_token],
            args=[*bad_auth_shared, *origin_flags, "--allow-library-scan", *komga_args],
            stdin_text=bad_komga_token,
        )
        if proc.returncode == 0:
            raise AssertionError("bad-api-key: expected nonzero exit on 401")
        bad_auth_reqs = stub.snapshot_requests()
        if len(bad_auth_reqs) != 1 or bad_auth_reqs[0]["has_valid_api_key"]:
            raise AssertionError(f"bad-api-key: unexpected requests {bad_auth_reqs}")
        assert_receipt_count(db_path, 3, "bad-api-key-claimed", confined_root=data_dir)
        claimed_rows = query_sqlite_ro_wal(
            db_path,
            "SELECT media_file_id, hex(target), hex(revision), state, confirmed_at, updated_at "
            "FROM reader_deliveries WHERE state != 'confirmed'",
            (),
            confined_root=data_dir,
            stopped_fixture=True,
        )
        if (
            len(claimed_rows) != 1
            or claimed_rows[0][0] != pub["media_file_id"]
            or claimed_rows[0][3] != "claimed"
            or claimed_rows[0][4] is not None
        ):
            raise AssertionError(f"bad-api-key-claimed: unexpected receipt row {claimed_rows!r}")

        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=[*leak_checks, bad_komga_token],
            args=[*bad_auth_shared, *komga_args],
        )
        bad_auth_status = parse_json_stdout(proc, "bad-api-key-status")
        if bad_auth_status != {"action": "status", "state": "readback_required"}:
            raise AssertionError(
                f"bad-api-key-status: expected readback_required after 401, got {bad_auth_status!r}"
            )
        if stub.snapshot_requests():
            raise AssertionError("bad-api-key-status: unexpected HTTP requests")
        status_rows = query_sqlite_ro_wal(
            db_path,
            "SELECT media_file_id, hex(target), hex(revision), state, confirmed_at, updated_at "
            "FROM reader_deliveries WHERE state != 'confirmed'",
            (),
            confined_root=data_dir,
            stopped_fixture=True,
        )
        if status_rows != claimed_rows:
            raise AssertionError(
                f"bad-api-key-status: receipt row changed ({claimed_rows!r} -> {status_rows!r})"
            )

        stub.reset_requests()
        proc = run_cli(
            binary=binary,
            cfg_path=cfg_path,
            env=env,
            cwd_dir=cwd_dir,
            leak_checks=[*leak_checks, bad_komga_token],
            args=[*bad_auth_shared, *origin_flags, "--allow-library-scan", *komga_args],
            stdin_text=bad_komga_token,
        )
        if proc.returncode == 0:
            raise AssertionError("bad-api-key-retry-readback: expected nonzero exit on 401")
        retry_reqs = stub.snapshot_requests()
        if (
            len(retry_reqs) != 1
            or any(r["method"] == "POST" for r in retry_reqs)
            or retry_reqs[0]["method"] != "GET"
            or retry_reqs[0]["path"] != f"/api/v1/books/{book_id}"
            or retry_reqs[0]["has_valid_api_key"]
        ):
            raise AssertionError(
                f"bad-api-key-retry-readback: expected 1 unauthenticated GET and 0 POSTs, got {retry_reqs}"
            )
        assert_receipt_count(db_path, 3, "bad-api-key-retry-readback", confined_root=data_dir)
        retry_rows = query_sqlite_ro_wal(
            db_path,
            "SELECT media_file_id, hex(target), hex(revision), state, confirmed_at, updated_at "
            "FROM reader_deliveries WHERE state != 'confirmed'",
            (),
            confined_root=data_dir,
            stopped_fixture=True,
        )
        if retry_rows != claimed_rows:
            raise AssertionError(
                f"bad-api-key-retry-readback: receipt row changed ({claimed_rows!r} -> {retry_rows!r})"
            )

        print("PASS: reader-delivery CLI and loopback HTTP verification succeeded.")
    finally:
        if stub is not None:
            stub.stop()
        for child in list(active_children):
            try:
                if child.poll() is None:
                    child.terminate()
                    child.wait(timeout=12)
            except Exception:
                try:
                    child.kill()
                    child.wait(timeout=5)
                except Exception:
                    pass
        if not keep_temp:
            vab.cleanup_tempdir(tmp_root)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify `monarr reader-delivery` CLI against a real committed publication and loopback HTTP."
    )
    parser.add_argument(
        "--binary",
        required=True,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--keep-temp",
        action="store_true",
        help="Keep temporary verification directory on exit.",
    )
    args = parser.parse_args(argv)

    os.umask(0o077)
    binary = vab.validate_environment(args.binary)
    run_verification(binary, keep_temp=args.keep_temp)
    return 0


if __name__ == "__main__":
    sys.excepthook = vab.redacted_excepthook
    raise SystemExit(main())
