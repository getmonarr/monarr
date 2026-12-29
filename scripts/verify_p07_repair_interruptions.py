#!/usr/bin/env python3
"""Offline P07-B/C real-daemon SIGKILL, lost-ack, and helper-isolation verifier.

Stdlib-only verification driver that exercises a real disposable ``monarr``
daemon binary (no in-process Rust test mocks) across three end-to-end trials:

1. Trial 1 — Shipped daemon helper isolation + real SIGKILL in Window 1
   (between DB repair claim commit and replacement search) for a TV episode
   (Native NNTP -> Native NNTP, 2 reopens).
2. Trial 2 — Real SIGKILL & lost HTTP acknowledgement in Window 2 (after
   qBittorrent v5.3.1 accepts ``POST /api/v2/torrents/add``, before HTTP status
   line is sent) for a single-version Movie (Native NNTP -> loopback
   qBittorrent replacement, 2 reopens, hardlink ``st_nlink >= 2``).
3. Trial 3 — Real SIGKILL in Window 1 (between DB repair claim commit and
   replacement search) for a single-version Movie (Native NNTP -> Native NNTP,
   2 reopens).

Usage:
    python3 scripts/verify_p07_repair_interruptions.py --binary /abs/path/to/monarr
    python3 scripts/verify_p07_repair_interruptions.py --self-test
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import http.server
import json
import os
import secrets
import shutil
import signal
import socket
import socketserver
import sqlite3
import subprocess as sp
import sys
import tempfile
import threading
import time
import urllib.parse
import zlib
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

from first_library_news import _build_par2_set

HOST = "127.0.0.1"
SQLITE_MAGIC = b"SQLite format 3\x00"
SQLITE_SIDECAR_SUFFIXES = ("-wal", "-shm", "-journal")
EXPECTED_EXHAUSTION_REASON = "insufficient independent PAR2 recovery blocks"

TV_BAD_TITLE = "Night.Ferry.S01E01.1080p.WEB-DL-BAD"
TV_ALT_TITLE = "Night.Ferry.S01E01.1080p.WEB-DL-ALT"
TV_BAD_MEDIA_NAME = "Night.Ferry.S01E01.1080p.WEB-DL.mkv"
TV_ALT_MEDIA_NAME = "Night.Ferry.S01E01.1080p.WEB-DL-ALT.mkv"

MV_BAD_TITLE = "Night.Ferry.2024.1080p.WEB-DL-BAD"
MV_ALT_TITLE = "Night.Ferry.2024.1080p.WEB-DL-ALT"
MV_BAD_MEDIA_NAME = "Night.Ferry.2024.1080p.WEB-DL.mkv"
MV_ALT_MEDIA_NAME = "Night.Ferry.2024.1080p.WEB-DL-ALT.mkv"


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify Monarr P07-B/C real-daemon SIGKILL and lost-ack recovery."
    )
    parser.add_argument(
        "--binary",
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--par2",
        default=None,
        help="Optional absolute path to a reference PAR2 fixture generator. The default uses stdlib only.",
    )
    parser.add_argument(
        "--worker-dir",
        default=None,
        help="Optional confined usenet-worker socket directory (e.g. /scratch in paired Linux containers).",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline unit self-tests without booting monarr.",
    )
    args = parser.parse_args(argv)
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    return args


def validate_environment(binary_arg: str, par2_arg: str | None) -> tuple[str, str | None]:
    if not __debug__ or sys.flags.optimize != 0:
        raise SystemExit("refusing to run with -O (assertions disabled)")
    if not hasattr(os, "geteuid"):
        raise SystemExit("POSIX environment with os.geteuid is required")
    if os.geteuid() == 0:
        raise SystemExit("refusing to run as root")
    if sys.platform not in ("darwin", "linux"):
        raise SystemExit(f"unsupported platform: {sys.platform}")

    binary = Path(binary_arg)
    if not binary.is_absolute():
        raise SystemExit("--binary must be an absolute path")
    if not binary.exists() or not binary.is_file():
        raise SystemExit("--binary must point to an existing regular file")
    if not os.access(binary, os.X_OK):
        raise SystemExit("--binary must be executable")

    if par2_arg is not None:
        p = Path(par2_arg)
        if not (p.is_absolute() and p.is_file() and os.access(p, os.X_OK)):
            raise SystemExit("--par2 must be an absolute path to an executable fixture generator")
    return str(binary), par2_arg


def private_env(tmp_dir: Path, home_dir: Path, extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {
        "PATH": "/usr/bin:/bin",
        "HOME": str(home_dir),
        "TMPDIR": str(tmp_dir),
        "LC_ALL": "C",
    }
    if extra:
        env.update(extra)
    return env


def free_loopback_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind((HOST, 0))
        sock.listen(1)
        return int(sock.getsockname()[1])


def cleanup_tempdir(path_obj: Path | None) -> None:
    if not path_obj or not os.path.lexists(path_obj):
        return
    if path_obj.is_symlink() or not path_obj.is_dir():
        return
    try:
        os.chmod(path_obj, 0o700)
    except OSError:
        pass
    for root, dirs, _ in os.walk(path_obj, followlinks=False):
        for d in dirs:
            d_path = os.path.join(root, d)
            if not os.path.islink(d_path) and os.path.isdir(d_path):
                try:
                    os.chmod(d_path, 0o700)
                except OSError:
                    pass
    shutil.rmtree(path_obj, ignore_errors=True)


def raw_http(
    port: int,
    method: str,
    path: str,
    body: bytes | None = None,
    headers: dict[str, str] | None = None,
    timeout: float = 20.0,
) -> tuple[int, bytes, dict[str, str]]:
    conn = http.client.HTTPConnection(HOST, port, timeout=timeout)
    try:
        conn.request(method, path, body, headers or {})
        reply = conn.getresponse()
        return reply.status, reply.read(), {k.lower(): v for k, v in reply.getheaders()}
    finally:
        conn.close()


def assert_no_leaks(raw_bytes: bytes, secrets_and_paths: list[str]) -> None:
    assert SQLITE_MAGIC not in raw_bytes, "API response leaked SQLite bytes"
    text = raw_bytes.decode("utf-8", errors="replace")
    for sensitive in secrets_and_paths:
        if sensitive:
            assert sensitive not in text, "API response leaked secret or sensitive path"


def api_json(
    port: int,
    method: str,
    path: str,
    auth_token: str,
    secrets_and_paths: list[str],
    payload: Any = None,
    expected: tuple[int, ...] = (200,),
) -> Any:
    headers = {"Authorization": f"Bearer {auth_token}"}
    body: bytes | None = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(payload).encode("utf-8")
    status, data, _ = raw_http(port, method, path, body=body, headers=headers)
    assert_no_leaks(data, secrets_and_paths)
    assert status in expected, (
        f"{method} {path} returned HTTP {status}, expected {expected}: "
        f"{data.decode('utf-8', errors='replace')[:400]}"
    )
    return json.loads(data.decode("utf-8")) if data else None


def wait_for(fn: Any, timeout: float = 45.0, interval: float = 0.05) -> Any:
    deadline = time.monotonic() + timeout
    last_exc: Exception | None = None
    while time.monotonic() < deadline:
        try:
            result = fn()
            if result:
                return result
        except (ConnectionError, OSError, http.client.HTTPException) as exc:
            last_exc = exc
        time.sleep(interval)
    if last_exc is not None:
        raise TimeoutError(f"timed out waiting for condition (last error: {last_exc})")
    raise TimeoutError("timed out waiting for condition")


def boot_monarr(
    binary: str,
    config_path: Path,
    port: int,
    env: dict[str, str],
    cwd: Path,
    log_path: Path,
    active_children: list[sp.Popen[bytes]],
) -> sp.Popen[bytes]:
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

    def live() -> bool:
        if proc.poll() is not None:
            tail = log_path.read_text(encoding="utf-8", errors="replace")[-2000:]
            raise RuntimeError(
                f"monarr exited prematurely with status {proc.returncode}; log tail:\n{tail}"
            )
        status, _, _ = raw_http(port, "GET", "/livez")
        return status == 200

    wait_for(live, timeout=20.0, interval=0.05)
    return proc


def stop_monarr(proc: sp.Popen[bytes] | None, active_children: list[sp.Popen[bytes]]) -> None:
    if proc is None:
        return
    try:
        if proc.poll() is None:
            proc.terminate()
            try:
                rc = proc.wait(timeout=12)
            except sp.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
                raise RuntimeError("monarr did not stop cleanly on SIGTERM")
            if rc != 0:
                raise RuntimeError(f"monarr exited with non-zero status {rc}")
        else:
            rc = proc.returncode
            if rc != 0:
                raise RuntimeError(f"monarr already exited with non-zero status {rc}")
    finally:
        if proc in active_children:
            active_children.remove(proc)


def assert_no_shm_sidecar(db_path: Path, context: str = "database") -> None:
    shm_path = Path(f"{os.fspath(db_path)}-shm")
    assert not os.path.lexists(shm_path), f"unexpected SQLite -shm sidecar present on {context}"


def assert_no_sqlite_sidecars(db_path: Path, context: str = "database") -> None:
    db_str = os.fspath(db_path)
    for suffix in SQLITE_SIDECAR_SUFFIXES:
        sidecar = Path(f"{db_str}{suffix}")
        assert not os.path.lexists(sidecar), f"unexpected SQLite {suffix} sidecar on {context}"


def query_sqlite_ro(
    db_path: Path,
    sql: str,
    params: tuple[Any, ...] = (),
    *,
    allow_wal_copy: bool = False,
) -> list[tuple[Any, ...]]:
    """Read-only SQLite query against stopped `monarr.db`.

    When `allow_wal_copy=True` (post-SIGKILL inspection), copies `(db, db-wal)` to
    a private temp inspection dir before opening with `mode=ro` so WAL frames are
    observed while keeping the original `data_dir` untouched and strictly free of
    `-shm` sidecars.
    """
    path = Path(os.path.abspath(os.fspath(db_path)))
    assert not path.is_symlink(), "refusing to inspect symlinked SQLite database"
    assert path.is_file(), f"SQLite database path is not a regular file: {path}"
    assert_no_shm_sidecar(path, context="offline database before query")

    if allow_wal_copy and os.path.lexists(f"{path}-wal"):
        with tempfile.TemporaryDirectory(prefix="monarr-ro-inspect-") as tmp_insp:
            os.chmod(tmp_insp, 0o700)
            copy_db = Path(tmp_insp) / path.name
            shutil.copyfile(path, copy_db)
            shutil.copyfile(f"{path}-wal", f"{copy_db}-wal")
            uri = f"{copy_db.as_uri()}?mode=ro"
            conn = sqlite3.connect(uri, uri=True)
            try:
                rows = conn.execute(sql, params).fetchall()
            finally:
                conn.close()
        assert_no_shm_sidecar(path, context="offline database after WAL RO query")
        return rows

    assert_no_sqlite_sidecars(path, context="cleanly stopped database")
    uri = f"{path.as_uri()}?mode=ro&immutable=1"
    conn = sqlite3.connect(uri, uri=True)
    try:
        rows = conn.execute(sql, params).fetchall()
    finally:
        conn.close()
    assert_no_sqlite_sidecars(path, context="cleanly stopped database after query")
    return rows


def failed_window_key(item_id: str, node_id: str | None) -> str:
    return json.dumps(["failed_search_window:v1", item_id, node_id], separators=(",", ":"))


def read_failed_window_count(
    db_path: Path, item_id: str, node_id: str | None, *, allow_wal_copy: bool
) -> int:
    key = failed_window_key(item_id, node_id)
    rows = query_sqlite_ro(
        db_path,
        "SELECT value_json FROM kv_settings WHERE key = ?",
        (key,),
        allow_wal_copy=allow_wal_copy,
    )
    if not rows:
        return 0
    val = json.loads(rows[0][0])
    return len(val.get("entries", []))


def make_synthetic_mkv(label: str, size_bytes: int = 4096) -> bytes:
    ebml_header = (
        b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81\x01\x42\xf7\x81\x01\x42\xf2\x81\x04"
        b"\x42\xf3\x81\x08\x42\x82\x88matroska\x42\x87\x81\x04\x42\x85\x81\x02"
    )
    segment_header = b"\x18\x53\x80\x67\x01\xff\xff\xff\xff\xff\xff\xff"
    tag = hashlib.sha256(label.encode("utf-8")).digest()
    prefix = ebml_header + segment_header + tag
    pad_len = max(0, size_bytes - len(prefix))
    return prefix + (tag * ((pad_len // len(tag)) + 1))[:pad_len]


def bencode(value: Any) -> bytes:
    if isinstance(value, int):
        return f"i{value}e".encode("ascii")
    if isinstance(value, list):
        return b"l" + b"".join(bencode(item) for item in value) + b"e"
    if isinstance(value, dict):
        items = sorted(
            value.items(),
            key=lambda kv: kv[0].encode("utf-8") if isinstance(kv[0], str) else kv[0],
        )
        return b"d" + b"".join(bencode(k) + bencode(v) for k, v in items) + b"e"
    if isinstance(value, str):
        raw = value.encode("utf-8")
    elif isinstance(value, (bytes, bytearray)):
        raw = bytes(value)
    else:
        raise TypeError(f"unsupported bencode value type: {type(value).__name__}")
    return f"{len(raw)}:".encode("ascii") + raw


def bdecode_at(data: bytes, idx: int = 0) -> tuple[Any, int]:
    ch = data[idx : idx + 1]
    if ch == b"i":
        end = data.index(b"e", idx + 1)
        return int(data[idx + 1 : end]), end + 1
    if ch == b"l":
        out: list[Any] = []
        idx += 1
        while data[idx : idx + 1] != b"e":
            val, idx = bdecode_at(data, idx)
            out.append(val)
        return out, idx + 1
    if ch == b"d":
        out_d: dict[bytes, Any] = {}
        idx += 1
        while data[idx : idx + 1] != b"e":
            k, idx = bdecode_at(data, idx)
            v, idx = bdecode_at(data, idx)
            out_d[k] = v
        return out_d, idx + 1
    colon = data.index(b":", idx)
    length = int(data[idx:colon])
    start = colon + 1
    end = start + length
    return data[start:end], end


def bdecode(data: bytes) -> Any:
    val, end = bdecode_at(data, 0)
    assert end == len(data), "trailing bytes in bencoded payload"
    return val


def build_single_file_v1_torrent(
    filename: str, payload: bytes, announce_url: str = "http://127.0.0.1:1/announce"
) -> tuple[bytes, str]:
    piece_len = 16384
    pieces = b"".join(
        hashlib.sha1(payload[i : i + piece_len]).digest()
        for i in range(0, len(payload), piece_len)
    )
    info = {
        "length": len(payload),
        "name": filename,
        "piece length": piece_len,
        "pieces": pieces,
    }
    info_hash = hashlib.sha1(bencode(info)).hexdigest()
    torrent_bytes = bencode({"announce": announce_url, "info": info})
    return torrent_bytes, info_hash


def usenet_job_id(nzb_bytes: bytes, instance: str = "usenet") -> str:
    h = hashlib.sha256()
    if instance.lower() != "usenet":
        h.update(b"monarr:usenet:v1\0")
        h.update(instance.lower().encode("utf-8"))
        h.update(b"\0")
    h.update(nzb_bytes)
    return h.hexdigest()[:40]


def yenc_encode_body(raw_bytes: bytes) -> bytes:
    out = bytearray()
    for offset in range(0, len(raw_bytes), 64):
        chunk = raw_bytes[offset : offset + 64]
        for b in chunk:
            enc = (b + 42) & 0xFF
            if enc in (0, 9, 10, 13, 32, 46, 61):
                out.append(ord("="))
                out.append((enc + 64) & 0xFF)
            else:
                out.append(enc)
        out.extend(b"\r\n")
    return bytes(out)


def yenc_article(msg_id: str, filename: str, raw_bytes: bytes) -> bytes:
    crc = zlib.crc32(raw_bytes) & 0xFFFFFFFF
    header = (
        f"222 0 <{msg_id}> body\r\n"
        f"=ybegin line=128 size={len(raw_bytes)} name={filename}\r\n"
    ).encode("utf-8")
    body = yenc_encode_body(raw_bytes)
    footer = f"=yend size={len(raw_bytes)} crc32={crc:08x}\r\n.\r\n".encode("utf-8")
    return header + body + footer


def nzb_file_xml(subject: str, parts: list[tuple[int, int, str]]) -> str:
    segs = "".join(
        f'<segment bytes="{size}" number="{num}">{msg_id}</segment>'
        for num, size, msg_id in parts
    )
    return (
        f'<file subject="{subject}" poster="fixture">'
        f"<groups><group>alt.test</group></groups>"
        f"<segments>{segs}</segments></file>"
    )


def build_irreparable_par2_nzb(
    par2_bin: str | None, media_name: str, corrupt_slices: int = 4
) -> tuple[bytes, dict[str, bytes]]:
    payload = bytes(((i * 3 + 1) & 0xFF) for i in range(128))
    if par2_bin is None:
        index, recovery = _build_par2_set(media_name, payload, 32)
        par_files = [("release.par2", index), ("release.vol0+1.par2", recovery)]
    else:
        with tempfile.TemporaryDirectory(prefix="monarr-par2-fix-") as tmp_dir:
            fix_dir = Path(tmp_dir)
            os.chmod(fix_dir, 0o700)
            (fix_dir / media_name).write_bytes(payload)
            res = sp.run(
                [par2_bin, "create", "-q", "-s32", "-c1", "release.par2", media_name],
                cwd=str(fix_dir),
                stdin=sp.DEVNULL,
                stdout=sp.PIPE,
                stderr=sp.PIPE,
                timeout=30,
                check=False,
            )
            assert res.returncode == 0, f"par2 create failed: {res.stderr.decode('utf-8', 'replace')}"
            par_files = [(p.name, p.read_bytes()) for p in sorted(fix_dir.glob("*.par2"))]
            assert len(par_files) >= 2, "expected index and recovery .par2 files"

    damaged = bytearray(payload)
    for s in range(min(corrupt_slices, 4)):
        damaged[s * 32] ^= 0xFF
    damaged_bytes = bytes(damaged)
    articles = {"bad-media@fixture": yenc_article("bad-media@fixture", media_name, damaged_bytes)}
    parts_xml = [nzb_file_xml(media_name, [(1, len(damaged_bytes), "bad-media@fixture")])]
    for idx, (name, data) in enumerate(par_files):
        mid = f"par-{idx}@fixture"
        articles[mid] = yenc_article(mid, name, data)
        parts_xml.append(nzb_file_xml(name, [(1, len(data), mid)]))

    nzb_xml = (
        '<?xml version="1.0" encoding="UTF-8"?>'
        "<nzb>" + "".join(parts_xml) + "</nzb>"
    ).encode("utf-8")
    return nzb_xml, articles


def build_single_file_nzb(media_name: str, payload: bytes, msg_id: str) -> tuple[bytes, dict[str, bytes]]:
    nzb_xml = ("<nzb>" + nzb_file_xml(media_name, [(1, len(payload), msg_id)]) + "</nzb>").encode("utf-8")
    articles = {msg_id: yenc_article(msg_id, media_name, payload)}
    return nzb_xml, articles


class LoopbackNntpServer:
    """Minimal loopback NNTP server supporting AUTHINFO and BODY <msg-id>."""

    def __init__(self, articles: dict[str, bytes] | None = None) -> None:
        self.lock = threading.Lock()
        self.articles: dict[str, bytes] = dict(articles or {})
        self.body_requests: list[str] = []
        self._server: socketserver.ThreadingTCPServer | None = None
        self._thread: threading.Thread | None = None
        self.port: int = 0

    def add_articles(self, extra: dict[str, bytes]) -> None:
        with self.lock:
            self.articles.update(extra)

    def start(self) -> None:
        parent = self

        class ReusableTCPServer(socketserver.ThreadingTCPServer):
            allow_reuse_address = True
            daemon_threads = True

        class NntpHandler(socketserver.StreamRequestHandler):
            def handle(self) -> None:
                self.wfile.write(b"200 ready\r\n")
                self.wfile.flush()
                while True:
                    raw_line = self.rfile.readline()
                    if not raw_line:
                        break
                    line = raw_line.decode("utf-8", errors="replace").rstrip("\r\n")
                    upper = line.upper()
                    if upper == "QUIT":
                        self.wfile.write(b"205 bye\r\n")
                        self.wfile.flush()
                        break
                    if upper.startswith("AUTHINFO USER "):
                        self.wfile.write(b"381 password required\r\n")
                        self.wfile.flush()
                    elif upper.startswith("AUTHINFO PASS "):
                        self.wfile.write(b"281 ok\r\n")
                        self.wfile.flush()
                    elif line.startswith("BODY <") and line.endswith(">"):
                        msg_id = line[6:-1]
                        with parent.lock:
                            parent.body_requests.append(msg_id)
                            payload = parent.articles.get(msg_id)
                        if payload is not None:
                            self.wfile.write(payload)
                        else:
                            self.wfile.write(b"430 no such article\r\n")
                        self.wfile.flush()
                    else:
                        self.wfile.write(b"500 unknown command\r\n")
                        self.wfile.flush()

        self._server = ReusableTCPServer((HOST, 0), NntpHandler)
        self.port = int(self._server.server_address[1])
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=5)
            self._thread = None


class LoopbackIndexerServer:
    """Loopback Newznab + Torznab HTTP server with optional Window-1 SIGKILL gate."""

    def __init__(
        self,
        *,
        bad_title: str,
        alt_title: str,
        category: str,
        bad_nzb: bytes,
        alt_payload: bytes,
        alt_is_torrent: bool,
        alt_torrent_bytes: bytes | None = None,
        alt_torrent_hash: str | None = None,
        alt_nzb: bytes | None = None,
    ) -> None:
        self.bad_title = bad_title
        self.alt_title = alt_title
        self.category = category
        self.bad_nzb = bad_nzb
        self.alt_payload = alt_payload
        self.alt_is_torrent = alt_is_torrent
        self.alt_torrent_bytes = alt_torrent_bytes
        self.alt_torrent_hash = alt_torrent_hash
        self.alt_nzb = alt_nzb

        self.lock = threading.Lock()
        self.phase2 = False
        self.bad_fetches = 0
        self.alt_fetches = 0
        self.search_queries: list[str] = []

        # Window-1 SIGKILL hook
        self.kill_on_search = False
        self.target_pid: int | None = None
        self.ready_to_kill_event = threading.Event()
        self.sigkill_fired = threading.Event()

        self._server: http.server.ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self.port: int = 0

    def arm_sigkill_on_search(self, pid: int) -> None:
        with self.lock:
            self.target_pid = pid
            self.kill_on_search = True
            self.sigkill_fired.clear()

    def disarm_sigkill_on_search(self) -> None:
        with self.lock:
            self.kill_on_search = False
            self.target_pid = None

    def set_phase2(self, enabled: bool) -> None:
        with self.lock:
            self.phase2 = enabled

    def start(self) -> None:
        parent = self

        class ReusableHTTPServer(http.server.ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        class IndexerHandler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def send_bytes(self, code: int, data: bytes, ctype: str) -> None:
                self.send_response(code)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                params = urllib.parse.parse_qs(parsed.query, keep_blank_values=True)
                path = parsed.path

                if path in ("/api", "/nzb-api", "/tor-api"):
                    q_type = (params.get("t", [""])[0] or "").lower()
                    if q_type == "caps":
                        caps_xml = (
                            '<?xml version="1.0" encoding="UTF-8"?>\n'
                            "<caps>"
                            "<searching>"
                            '<search available="yes" supportedParams="q"/>'
                            '<tv-search available="yes" supportedParams="q,season,ep"/>'
                            '<movie-search available="yes" supportedParams="q,imdbid"/>'
                            "</searching>"
                            "<categories>"
                            '<category id="2000" name="Movies"/>'
                            '<category id="5000" name="TV"/>'
                            "</categories>"
                            "</caps>"
                        ).encode("utf-8")
                        return self.send_bytes(200, caps_xml, "application/xml; charset=utf-8")

                    with parent.lock:
                        parent.search_queries.append(self.path)
                        should_kill = parent.kill_on_search
                        kill_pid = parent.target_pid

                    if should_kill and kill_pid is not None:
                        # Ensure main thread has confirmed `repair_exhausted` on /api/v1/transfers
                        # before killing so there is zero race with SIGKILL.
                        parent.ready_to_kill_event.wait(timeout=20.0)
                        with parent.lock:
                            still_armed = parent.kill_on_search and not parent.sigkill_fired.is_set()
                            if still_armed:
                                parent.kill_on_search = False
                                parent.sigkill_fired.set()
                        if still_armed:
                            os.kill(kill_pid, signal.SIGKILL)
                            try:
                                self.connection.close()
                            except OSError:
                                pass
                            return

                    with parent.lock:
                        is_phase2 = parent.phase2

                    base = f"http://{HOST}:{parent.port}"
                    if path == "/tor-api":
                        assert parent.alt_is_torrent and parent.alt_torrent_hash
                        xml = (
                            '<?xml version="1.0" encoding="UTF-8"?>\n'
                            '<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/database">\n'
                            "  <channel>\n"
                            "    <item>\n"
                            f"      <title>{parent.alt_title}</title>\n"
                            "      <guid>alt-1</guid>\n"
                            f"      <link>{base}/get/alt-1</link>\n"
                            f'      <enclosure url="{base}/get/alt-1" length="4048576000" type="application/x-bittorrent"/>\n'
                            f'      <torznab:attr name="category" value="{parent.category}"/>\n'
                            '      <torznab:attr name="seeders" value="25"/>\n'
                            f'      <torznab:attr name="infohash" value="{parent.alt_torrent_hash}"/>\n'
                            "    </item>\n"
                            "  </channel>\n"
                            "</rss>\n"
                        ).encode("utf-8")
                        return self.send_bytes(200, xml, "application/xml; charset=utf-8")

                    items_xml = (
                        "    <item>\n"
                        f"      <title>{parent.bad_title}</title>\n"
                        "      <guid>bad-1</guid>\n"
                        f"      <link>{base}/get/bad-1</link>\n"
                        f'      <enclosure url="{base}/get/bad-1" length="1048576000" type="application/x-nzb"/>\n'
                        f'      <newznab:attr name="category" value="{parent.category}"/>\n'
                        "    </item>\n"
                    )
                    if is_phase2 and not parent.alt_is_torrent:
                        items_xml += (
                            "    <item>\n"
                            f"      <title>{parent.alt_title}</title>\n"
                            "      <guid>alt-1</guid>\n"
                            f"      <link>{base}/get/alt-1</link>\n"
                            f'      <enclosure url="{base}/get/alt-1" length="1048576000" type="application/x-nzb"/>\n'
                            f'      <newznab:attr name="category" value="{parent.category}"/>\n'
                            "    </item>\n"
                        )
                    xml = (
                        '<?xml version="1.0" encoding="UTF-8"?>\n'
                        '<rss version="2.0" xmlns:newznab="http://www.newznab.com/DTD/2010/feeds/attributes/">\n'
                        "  <channel>\n"
                        f"{items_xml}"
                        "  </channel>\n"
                        "</rss>\n"
                    ).encode("utf-8")
                    return self.send_bytes(200, xml, "application/xml; charset=utf-8")

                if path == "/get/bad-1":
                    with parent.lock:
                        is_phase2 = parent.phase2
                        if is_phase2:
                            parent.bad_fetches += 1
                    if is_phase2:
                        return self.send_bytes(404, b"blocklisted release", "text/plain")
                    return self.send_bytes(200, parent.bad_nzb, "application/x-nzb")

                if path == "/get/alt-1":
                    with parent.lock:
                        parent.alt_fetches += 1
                    if parent.alt_is_torrent:
                        assert parent.alt_torrent_bytes is not None
                        return self.send_bytes(
                            200, parent.alt_torrent_bytes, "application/x-bittorrent"
                        )
                    assert parent.alt_nzb is not None
                    return self.send_bytes(200, parent.alt_nzb, "application/x-nzb")

                return self.send_bytes(404, b"not found", "text/plain")

        self._server = ReusableHTTPServer((HOST, 0), IndexerHandler)
        self.port = int(self._server.server_address[1])
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=5)
            self._thread = None


def parse_multipart_fields(content_type: str, body: bytes) -> dict[str, bytes]:
    fields: dict[str, bytes] = {}
    if "boundary=" not in content_type:
        return fields
    boundary = content_type.split("boundary=", 1)[1].strip().strip('"')
    delim = f"--{boundary}".encode("ascii")
    for part in body.split(delim):
        if not part or part in (b"--", b"--\r\n", b"\r\n"):
            continue
        if part.startswith(b"\r\n"):
            part = part[2:]
        if b"\r\n\r\n" not in part:
            continue
        head_raw, payload = part.split(b"\r\n\r\n", 1)
        if payload.endswith(b"\r\n"):
            payload = payload[:-2]
        head = head_raw.decode("utf-8", errors="replace")
        for line in head.split("\r\n"):
            if line.lower().startswith("content-disposition:") and 'name="' in line:
                name = line.split('name="', 1)[1].split('"', 1)[0]
                fields[name] = payload
                break
    return fields


class LoopbackQbitV5Server:
    """Loopback qBittorrent v5.3.1 WebUI API v2 server with Window-2 lost-ack SIGKILL."""

    def __init__(
        self,
        *,
        save_path: Path,
        allowed_category: str,
        expected_info_hash: str,
        media_name: str,
        payload: bytes,
    ) -> None:
        self.save_path = save_path
        self.allowed_category = allowed_category
        self.expected_info_hash = expected_info_hash.lower()
        self.media_name = media_name
        self.payload = payload

        self.lock = threading.Lock()
        self.torrents: dict[str, dict[str, Any]] = {}
        self.add_requests = 0
        self.owner_tags: list[str] = []
        self.observed_categories: list[str] = []
        self.rid = 1

        self.kill_on_add = False
        self.target_pid: int | None = None
        self.ready_to_kill_event = threading.Event()
        self.sigkill_fired = threading.Event()

        self._server: http.server.ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self.port: int = 0

    def arm_sigkill_on_add(self, pid: int) -> None:
        with self.lock:
            self.target_pid = pid
            self.kill_on_add = True
            self.sigkill_fired.clear()

    def disarm_sigkill_on_add(self) -> None:
        with self.lock:
            self.kill_on_add = False
            self.target_pid = None

    def _files_payload(self) -> list[dict[str, Any]]:
        return [
            {
                "index": 0,
                "name": self.media_name,
                "size": len(self.payload),
                "progress": 1.0,
                "priority": 1,
            }
        ]

    def _trackers_payload(self) -> list[dict[str, Any]]:
        return [
            {
                "url": "http://127.0.0.1:1/announce",
                "status": 2,
                "tier": 0,
                "num_peers": 0,
                "num_seeds": 1,
                "num_leeches": 0,
                "msg": "Working",
            }
        ]

    def start(self) -> None:
        parent = self

        class ReusableHTTPServer(http.server.ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        class QbitHandler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def send_bytes(
                self,
                code: int,
                data: bytes,
                ctype: str,
                extra: tuple[tuple[str, str], ...] = (),
            ) -> None:
                self.send_response(code)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(data)))
                for k, v in extra:
                    self.send_header(k, v)
                self.end_headers()
                self.wfile.write(data)

            def send_json(self, code: int, obj: Any) -> None:
                self.send_bytes(code, json.dumps(obj).encode("utf-8"), "application/json")

            def do_GET(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                params = urllib.parse.parse_qs(parsed.query, keep_blank_values=True)
                path = parsed.path

                if path == "/api/v2/app/version":
                    return self.send_bytes(200, b"v5.3.1", "text/plain")

                if path == "/api/v2/app/webapiVersion":
                    return self.send_bytes(200, b"2.16.2", "text/plain")

                if path == "/api/v2/app/buildInfo":
                    return self.send_json(
                        200, {"libtorrent": "2.0.11.0", "qt": "6.8.0", "bitness": 64}
                    )

                if path == "/api/v2/app/preferences":
                    return self.send_json(
                        200,
                        {
                            "save_path": str(parent.save_path),
                            "max_active_uploads": 6,
                            "max_active_torrents": 8,
                        },
                    )

                if path == "/api/v2/transfer/info":
                    return self.send_json(
                        200,
                        {
                            "dl_info_speed": 0,
                            "up_info_speed": 0,
                            "dl_rate_limit": 0,
                            "up_rate_limit": 0,
                            "connection_status": "connected",
                        },
                    )

                if path == "/api/v2/torrents/categories":
                    return self.send_json(
                        200,
                        {
                            parent.allowed_category: {
                                "name": parent.allowed_category,
                                "savePath": str(parent.save_path),
                            }
                        },
                    )

                if path == "/api/v2/torrents/info":
                    hashes_param = params.get("hashes", [])
                    wanted = (
                        {h.strip().lower() for h in hashes_param[0].split("|") if h.strip()}
                        if hashes_param and hashes_param[0].strip()
                        else None
                    )
                    include_files = params.get("includeFiles", ["false"])[0].lower() == "true"
                    include_trackers = params.get("includeTrackers", ["false"])[0].lower() == "true"
                    with parent.lock:
                        rows = []
                        for h, row in parent.torrents.items():
                            if wanted is not None and h not in wanted:
                                continue
                            entry = dict(row)
                            if include_files:
                                entry["files"] = parent._files_payload()
                            if include_trackers:
                                entry["trackers"] = parent._trackers_payload()
                            rows.append(entry)
                    return self.send_json(200, rows)

                if path == "/api/v2/torrents/files":
                    h = (params.get("hash", [""])[0] or "").strip().lower()
                    with parent.lock:
                        if h not in parent.torrents:
                            return self.send_bytes(404, b"Not Found", "text/plain")
                    return self.send_json(200, parent._files_payload())

                if path == "/api/v2/torrents/trackers":
                    h = (params.get("hash", [""])[0] or "").strip().lower()
                    with parent.lock:
                        if h not in parent.torrents:
                            return self.send_bytes(404, b"Not Found", "text/plain")
                    return self.send_json(200, parent._trackers_payload())

                if path == "/api/v2/torrents/properties":
                    h = (params.get("hash", [""])[0] or "").strip().lower()
                    with parent.lock:
                        row = parent.torrents.get(h)
                    if row is None:
                        return self.send_bytes(404, b"Not Found", "text/plain")
                    return self.send_json(
                        200,
                        {
                            "save_path": str(parent.save_path),
                            "share_ratio": 1.0,
                            "seeding_time": 60,
                            "addition_date": row["added_on"],
                            "completion_date": row["completion_on"],
                            "piece_size": 16384,
                            "pieces_have": 1,
                            "pieces_num": 1,
                            "infohash_v1": h,
                            "infohash_v2": "",
                        },
                    )

                if path == "/api/v2/sync/maindata":
                    req_rid = int((params.get("rid", ["0"])[0] or "0"))
                    with parent.lock:
                        if req_rid == 0:
                            payload = {
                                "rid": parent.rid,
                                "full_update": True,
                                "torrents": {h: dict(r) for h, r in parent.torrents.items()},
                                "categories": {
                                    parent.allowed_category: {
                                        "name": parent.allowed_category,
                                        "savePath": str(parent.save_path),
                                    }
                                },
                                "tags": sorted(
                                    {
                                        t.strip()
                                        for r in parent.torrents.values()
                                        for t in r["tags"].split(",")
                                        if t.strip()
                                    }
                                ),
                                "server_state": {
                                    "dl_info_speed": 0,
                                    "up_info_speed": 0,
                                    "dl_rate_limit": 0,
                                    "up_rate_limit": 0,
                                },
                            }
                        else:
                            payload = {"rid": parent.rid, "full_update": False}
                    return self.send_json(200, payload)

                return self.send_bytes(404, b"Not Found", "text/plain")

            def do_POST(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                path = parsed.path
                size = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(size) if size > 0 else b""
                ctype = self.headers.get("Content-Type", "")

                if path == "/api/v2/auth/login":
                    return self.send_bytes(
                        200,
                        b"Ok.",
                        "text/plain",
                        (("Set-Cookie", "SID=loopback-qbit-sid; path=/"),),
                    )

                if path == "/api/v2/torrents/add":
                    fields = parse_multipart_fields(ctype, body)
                    tags_str = fields.get("tags", b"").decode("utf-8", errors="replace").strip()
                    category_str = (
                        fields.get("category", b"").decode("utf-8", errors="replace").strip()
                    )
                    torrent_raw = fields.get("torrents", b"")
                    if torrent_raw:
                        decoded = bdecode(torrent_raw)
                        uploaded_hash = hashlib.sha1(bencode(decoded[b"info"])).hexdigest().lower()
                        assert uploaded_hash == parent.expected_info_hash, (
                            f"unexpected info_hash {uploaded_hash} != {parent.expected_info_hash}"
                        )
                    assert category_str == parent.allowed_category, (
                        f"unexpected qBittorrent category {category_str!r}"
                    )

                    owner_tags = [
                        t.strip() for t in tags_str.split(",") if t.strip().startswith("monarr-")
                    ]
                    assert len(owner_tags) == 1, f"expected 1 monarr-<job_id> tag, got {tags_str!r}"

                    # Materialize completed movie file in download root before returning or killing.
                    completed_file = parent.save_path / parent.media_name
                    completed_file.write_bytes(parent.payload)
                    os.chmod(completed_file, 0o600)

                    now_ts = int(time.time())
                    with parent.lock:
                        parent.add_requests += 1
                        parent.owner_tags.extend(owner_tags)
                        parent.observed_categories.append(category_str)
                        parent.torrents[parent.expected_info_hash] = {
                            "hash": parent.expected_info_hash,
                            "name": parent.media_name,
                            "state": "stalledUP",
                            "category": category_str,
                            "tags": tags_str,
                            "save_path": str(parent.save_path),
                            "content_path": str(completed_file),
                            "size": len(parent.payload),
                            "downloaded": len(parent.payload),
                            "uploaded": 0,
                            "dlspeed": 0,
                            "upspeed": 0,
                            "progress": 1.0,
                            "ratio": 1.0,
                            "seeding_time": 60,
                            "added_on": now_ts,
                            "completion_on": now_ts,
                            "amount_left": 0,
                            "has_metadata": True,
                            "tracker": "http://127.0.0.1:1/announce",
                            "private": True,
                        }
                        parent.rid += 1
                        should_kill = parent.kill_on_add
                        kill_pid = parent.target_pid

                    if should_kill and kill_pid is not None:
                        parent.ready_to_kill_event.wait(timeout=20.0)
                        with parent.lock:
                            still_armed = parent.kill_on_add and not parent.sigkill_fired.is_set()
                            if still_armed:
                                parent.kill_on_add = False
                                parent.sigkill_fired.set()
                        if still_armed:
                            os.kill(kill_pid, signal.SIGKILL)
                            try:
                                self.connection.close()
                            except OSError:
                                pass
                            return

                    return self.send_json(
                        200,
                        {
                            "success_count": 1,
                            "failure_count": 0,
                            "pending_count": 0,
                            "added_torrent_ids": [parent.expected_info_hash],
                        },
                    )

                return self.send_bytes(404, b"Not Found", "text/plain")

        self._server = ReusableHTTPServer((HOST, 0), QbitHandler)
        self.port = int(self._server.server_address[1])
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=5)
            self._thread = None


def write_daemon_toml(
    cfg_path: Path,
    *,
    data_dir: Path,
    db_path: Path,
    dl_root: Path,
    tv_root: Path,
    movie_root: Path,
    staging_dir: Path,
    web_port: int,
    auth_token: str,
    nntp_port: int,
    newznab_url: str,
    newznab_cats: list[int],
    is_tv: bool,
    torznab_url: str | None = None,
    qbit_port: int | None = None,
    movie_category: str = "movies",
    allowed_write_categories: list[str] | None = None,
) -> None:
    bt_enabled = qbit_port is not None
    indexer_extra = ""
    if torznab_url is not None:
        indexer_extra = f"""
[[indexers]]
id = "loopback-tor"
name = "Loopback Torznab"
kind = "torznab"
url = {json.dumps(torznab_url)}
categories = {json.dumps(newznab_cats)}
burst = 30
requests_per_minute = 120
"""

    qbit_block = ""
    if qbit_port is not None:
        cats_toml = json.dumps(allowed_write_categories or [movie_category])
        qbit_block = f"""
[clients]
default_backend = "qbittorrent"
sync_interval_secs = 1
auto_reannounce_unregistered = false
enable_delta_sync = true

[clients.qbittorrent]
id = "qbittorrent"
url = "http://{HOST}:{qbit_port}"
username = "admin"
password = "adminpass"
read_only = true
allowed_write_categories = {cats_toml}
tuner_enabled = false
"""

    worker_dir_env = os.environ.get("MONARR_VERIFY_WORKER_DIR", "").strip()
    worker_dir_line = (
        f"worker_dir = {json.dumps(worker_dir_env)}\n" if worker_dir_env else ""
    )
    cfg_text = f"""[general]
data_dir = {json.dumps(str(data_dir))}
db_path = {json.dumps(str(db_path))}
shutdown_timeout_secs = 5
log_level = "info"
lock_runtime_mutations = false

[modules]
indexers = true
bt_external = {str(bt_enabled).lower()}
usenet = true
media_tv = {str(is_tv).lower()}
media_movies = {str(not is_tv).lower()}
media_subtitles = false
media_feeds = false
music_catalog = false
book_catalog = false
illustrated_catalog = false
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
mediaserver = true
plex = false
web = true
mcp = false

[mediaserver]
enable_web_player = true
enable_jellyfin_compat = false
enable_dlna = false

[globe]
auto_detect_wan_home = false

[web]
bind_addr = "{HOST}:{web_port}"
auth_token = {json.dumps(auth_token)}
auth_bypass_local_lan = false
enable_ui = false
enable_mcp_http = false
enable_sonarr_compat = false
enable_radarr_compat = false
enable_torznab_proxy = false
enable_seerr_compat = false
enable_requests_portal = false

[storage]
download_roots = [{json.dumps(str(dl_root))}]
media_roots = [{json.dumps(str(tv_root))}, {json.dumps(str(movie_root))}]
staging_dir = {json.dumps(str(staging_dir))}
import_mode = "hardlink"

[media]
tv_root = {json.dumps(str(tv_root))}
movie_root = {json.dumps(str(movie_root))}
tv_automation_enabled = {str(is_tv).lower()}
tv_automation_dry_run = false
movie_automation_enabled = {str(not is_tv).lower()}
movie_automation_dry_run = false
movie_download_category = {json.dumps(movie_category)}
auto_import_on_complete = true
rss_sync_interval_secs = 3600
adaptive_rss_windows = false
tv_metadata_refresh_interval_secs = 86400
movie_metadata_refresh_interval_secs = 86400
metadata_backfill_enabled = false

[usenet]
download_dir = {json.dumps(str(dl_root))}
verify_par2 = true
default_instance = "usenet"

[usenet.processing]
enabled = true
repair = true
par2_bin = "monarr-par2"
archive_bin = "monarr-archive"
{worker_dir_line}
[[usenet.servers]]
name = "local"
host = "{HOST}"
port = {nntp_port}
use_tls = false
connections = 1
priority = 0

[[indexers]]
id = "loopback"
name = "Loopback Newznab"
kind = "newznab"
url = {json.dumps(newznab_url)}
categories = {json.dumps(newznab_cats)}
burst = 30
requests_per_minute = 120
{indexer_extra}{qbit_block}"""
    cfg_path.write_text(cfg_text, encoding="utf-8")
    os.chmod(cfg_path, 0o600)


def wait_for_repair_exhausted(
    port: int,
    auth_token: str,
    info_hash: str,
    secrets_and_paths: list[str],
    proc: sp.Popen[bytes],
    log_path: Path,
) -> dict[str, Any]:
    def check() -> dict[str, Any] | None:
        if proc.poll() is not None:
            tail = log_path.read_text(encoding="utf-8", errors="replace")[-2000:]
            raise RuntimeError(
                f"monarr exited prematurely ({proc.returncode}) while awaiting repair_exhausted:\n{tail}"
            )
        body = api_json(port, "GET", "/api/v1/transfers", auth_token, secrets_and_paths)
        for row in body.get("transfers", []):
            if row.get("info_hash") == info_hash and row.get("state") == "error":
                return row
        return None

    row = wait_for(check, timeout=30.0, interval=0.05)
    assert row.get("client_state") == "repair_exhausted", f"unexpected client_state: {row}"
    assert row.get("tracker_status") == EXPECTED_EXHAUSTION_REASON, (
        f"unexpected tracker_status: {row}"
    )
    return row


def verify_video_streaming(
    port: int,
    auth_token: str,
    file_id: str,
    expected_bytes: bytes,
) -> None:
    headers = {"Authorization": f"Bearer {auth_token}"}
    st_full, full_body, _ = raw_http(
        port, "GET", f"/media/Videos/{file_id}/stream", headers=headers
    )
    assert st_full == 200, f"expected 200 on full stream, got {st_full}"
    assert full_body == expected_bytes, "stream full body mismatch"

    range_hdrs = {
        "Authorization": f"Bearer {auth_token}",
        "Range": "bytes=123-778",
    }
    st_part, part_body, part_resp_hdrs = raw_http(
        port, "GET", f"/media/Videos/{file_id}/stream", headers=range_hdrs
    )
    assert st_part == 206, f"expected 206 on Range stream, got {st_part}"
    assert part_resp_hdrs.get("content-range") == f"bytes 123-778/{len(expected_bytes)}", (
        f"unexpected Content-Range: {part_resp_hdrs.get('content-range')}"
    )
    assert part_body == expected_bytes[123:779], "stream 206 byte range mismatch"


def setup_trial_dirs(prefix: str) -> dict[str, Path]:
    root = Path(tempfile.mkdtemp(prefix=prefix)).resolve()
    os.chmod(root, 0o700)
    dirs: dict[str, Path] = {"root": root}
    for name in ("home", "tmp", "cwd", "data", "downloads", "tv", "movies", "staging"):
        p = root / name
        p.mkdir(mode=0o700, exist_ok=True)
        os.chmod(p, 0o700)
        dirs[name] = p
    dirs["db"] = dirs["data"] / "monarr.db"
    dirs["cfg"] = root / "monarr.toml"
    return dirs


def run_window1_sigkill_trial(
    binary: str,
    par2_bin: str | None,
    *,
    kind: str,
    hijack_worker_env: bool,
) -> dict[str, Any]:
    """Run Window-1 SIGKILL trial (TV or single-version Movie, Native NNTP -> Native NNTP)."""
    is_tv = kind == "tv"
    bad_title = TV_BAD_TITLE if is_tv else MV_BAD_TITLE
    alt_title = TV_ALT_TITLE if is_tv else MV_ALT_TITLE
    bad_media_name = TV_BAD_MEDIA_NAME if is_tv else MV_BAD_MEDIA_NAME
    alt_media_name = TV_ALT_MEDIA_NAME if is_tv else MV_ALT_MEDIA_NAME
    cat_num = "5000" if is_tv else "2000"
    cat_name = "tv" if is_tv else "movies"

    dirs = setup_trial_dirs(f"monarr-p07-w1-{kind}-")
    active_children: list[sp.Popen[bytes]] = []
    nntp_srv: LoopbackNntpServer | None = None
    idx_srv: LoopbackIndexerServer | None = None

    try:
        bad_nzb, bad_articles = build_irreparable_par2_nzb(par2_bin, bad_media_name, 4)
        alt_payload = make_synthetic_mkv(f"p07-w1-{kind}-alt", 4096)
        alt_nzb, alt_articles = build_single_file_nzb(
            alt_media_name, alt_payload, f"alt-w1-{kind}@fixture"
        )
        hash1 = usenet_job_id(bad_nzb)
        hash2 = usenet_job_id(alt_nzb)
        assert hash1 != hash2

        nntp_srv = LoopbackNntpServer({**bad_articles, **alt_articles})
        nntp_srv.start()

        idx_srv = LoopbackIndexerServer(
            bad_title=bad_title,
            alt_title=alt_title,
            category=cat_num,
            bad_nzb=bad_nzb,
            alt_payload=alt_payload,
            alt_is_torrent=False,
            alt_nzb=alt_nzb,
        )
        idx_srv.start()

        auth_token = secrets.token_hex(24)
        web_port1 = free_loopback_port()
        extra_env = (
            {"MONARR_TEST_WORKER_BIN": "/nonexistent/hijack-must-be-ignored"}
            if hijack_worker_env
            else None
        )
        env = private_env(dirs["tmp"], dirs["home"], extra=extra_env)
        secret_guards = [
            auth_token,
            "adminpass",
            str(dirs["cfg"]),
            str(dirs["data"]),
            str(dirs["db"]),
            "/nonexistent/hijack-must-be-ignored",
        ]

        write_daemon_toml(
            dirs["cfg"],
            data_dir=dirs["data"],
            db_path=dirs["db"],
            dl_root=dirs["downloads"],
            tv_root=dirs["tv"],
            movie_root=dirs["movies"],
            staging_dir=dirs["staging"],
            web_port=web_port1,
            auth_token=auth_token,
            nntp_port=nntp_srv.port,
            newznab_url=f"http://{HOST}:{idx_srv.port}/api",
            newznab_cats=[int(cat_num)],
            is_tv=is_tv,
            movie_category=cat_name,
        )

        # Boot 0: Initial daemon run until Window-1 SIGKILL.
        log0 = dirs["root"] / "daemon0.log"
        proc0 = boot_monarr(
            binary, dirs["cfg"], web_port1, env, dirs["cwd"], log0, active_children
        )
        idx_srv.arm_sigkill_on_search(proc0.pid)

        if is_tv:
            item_resp = api_json(
                web_port1,
                "POST",
                "/api/v1/library",
                auth_token,
                secret_guards,
                payload={"kind": "tv", "title": "Night Ferry", "year": 2024, "monitored": True},
                expected=(201,),
            )
            item_id = item_resp["id"]
            aired_at = (datetime.now(timezone.utc) - timedelta(days=1)).isoformat()
            ep_resp = api_json(
                web_port1,
                "POST",
                f"/api/v1/library/{item_id}/nodes",
                auth_token,
                secret_guards,
                payload={
                    "node_kind": "episode",
                    "index_number": 1,
                    "secondary_index": 1,
                    "title": "Episode 1",
                    "monitored": True,
                    "air_or_release_at": aired_at,
                    "status": "wanted",
                },
                expected=(201,),
            )
            node_id = ep_resp["id"]
            node_ids = [node_id]
        else:
            item_resp = api_json(
                web_port1,
                "POST",
                "/api/v1/library",
                auth_token,
                secret_guards,
                payload={
                    "kind": "movie",
                    "title": "Night Ferry",
                    "year": 2024,
                    "imdb_id": "tt9990001",
                    "monitored": True,
                },
                expected=(201,),
            )
            item_id = item_resp["id"]
            released_at = (datetime.now(timezone.utc) - timedelta(days=30)).isoformat()
            api_json(
                web_port1,
                "PATCH",
                f"/api/v1/movies/{item_id}",
                auth_token,
                secret_guards,
                payload={"digitalRelease": released_at},
                expected=(200,),
            )
            node_id = None
            node_ids = []

        grab_resp = api_json(
            web_port1,
            "POST",
            f"/api/v1/library/{item_id}/grab",
            auth_token,
            secret_guards,
            payload={
                "candidate": {
                    "id": "bad-1",
                    "indexer_id": "loopback",
                    "indexer_name": "Loopback Newznab",
                    "title": bad_title,
                    "download_url": f"http://{HOST}:{idx_srv.port}/get/bad-1",
                    "info_hash": None,
                    "size_bytes": 1048576000,
                    "seeders": None,
                    "leechers": None,
                    "is_freeleech": False,
                    "download_volume_factor": 1.0,
                    "upload_volume_factor": 1.0,
                    "published_at": None,
                    "categories": [int(cat_num)],
                    "imdb_id": None if is_tv else "tt9990001",
                    "tmdb_id": None,
                    "tvdb_id": None,
                    "protocol": "usenet",
                    "extra": {},
                },
                "node_ids": node_ids,
                "category": cat_name,
            },
            expected=(200,),
        )
        assert grab_resp["info_hash"] == hash1
        idx_srv.set_phase2(True)
        failed_binding_id = grab_resp["id"]

        wait_for_repair_exhausted(web_port1, auth_token, hash1, secret_guards, proc0, log0)
        idx_srv.ready_to_kill_event.set()

        assert idx_srv.sigkill_fired.wait(timeout=45.0), (
            "daemon did not reach Window-1 replacement search for SIGKILL"
        )
        t_kill = time.monotonic()
        rc0 = proc0.wait(timeout=10)
        assert rc0 == -signal.SIGKILL, f"expected -SIGKILL exit code, got {rc0}"
        if proc0 in active_children:
            active_children.remove(proc0)

        # Offline post-SIGKILL DB inspection (mode=ro, zero -shm sidecar).
        intent_rows = query_sqlite_ro(
            dirs["db"],
            "SELECT binding_id, catalog_item_id, node_id, failed_info_hash FROM video_repair_intents",
            allow_wal_copy=True,
        )
        assert len(intent_rows) == 1, f"expected 1 intent row, got {intent_rows}"
        assert intent_rows[0][0] == failed_binding_id
        assert intent_rows[0][1] == item_id
        assert intent_rows[0][2] == (node_id or "")
        assert intent_rows[0][3] == hash1

        bl_rows = query_sqlite_ro(
            dirs["db"],
            "SELECT protocol, info_hash FROM blocklist_entries WHERE catalog_item_id = ?",
            (item_id,),
            allow_wal_copy=True,
        )
        assert len(bl_rows) == 1 and bl_rows[0][0] == "usenet" and bl_rows[0][1] == hash1, (
            f"unexpected blocklist rows after SIGKILL: {bl_rows}"
        )

        assert read_failed_window_count(dirs["db"], item_id, node_id, allow_wal_copy=True) == 1
        mf_rows0 = query_sqlite_ro(
            dirs["db"], "SELECT id FROM media_files", allow_wal_copy=True
        )
        assert len(mf_rows0) == 0, f"expected 0 media_files after SIGKILL, got {mf_rows0}"
        with idx_srv.lock:
            assert idx_srv.alt_fetches == 0, "alt release fetched before Reopen #1"

        # Reopen #1: serve ALT release, import once, stream 200 + 206, stop cleanly.
        idx_srv.set_phase2(True)
        idx_srv.disarm_sigkill_on_search()
        web_port2 = free_loopback_port()
        write_daemon_toml(
            dirs["cfg"],
            data_dir=dirs["data"],
            db_path=dirs["db"],
            dl_root=dirs["downloads"],
            tv_root=dirs["tv"],
            movie_root=dirs["movies"],
            staging_dir=dirs["staging"],
            web_port=web_port2,
            auth_token=auth_token,
            nntp_port=nntp_srv.port,
            newznab_url=f"http://{HOST}:{idx_srv.port}/api",
            newznab_cats=[int(cat_num)],
            is_tv=is_tv,
            movie_category=cat_name,
        )
        log1 = dirs["root"] / "daemon1.log"
        proc1 = boot_monarr(
            binary, dirs["cfg"], web_port2, env, dirs["cwd"], log1, active_children
        )

        def imported_ready() -> dict[str, Any] | None:
            if proc1.poll() is not None:
                tail = log1.read_text(encoding="utf-8", errors="replace")[-2000:]
                raise RuntimeError(f"monarr exited during Reopen #1:\n{tail}")
            prov = api_json(
                web_port2,
                "GET",
                f"/api/v1/library/{item_id}/provenance",
                auth_token,
                secret_guards,
            )
            files = prov.get("files", [])
            if len(files) != 1:
                return None
            if is_tv:
                nodes = prov.get("nodes", [])
                if not (len(nodes) == 1 and nodes[0].get("status") == "available"):
                    return None
            else:
                if prov.get("item", {}).get("status") != "available":
                    return None
            return prov

        prov1 = wait_for(imported_ready, timeout=135.0, interval=0.1)
        reopen1_elapsed = time.monotonic() - t_kill
        file_entry = prov1["files"][0]
        file_id = file_entry["media_file_id"]
        imported_path = Path(file_entry["path"])
        expected_root = dirs["tv"] if is_tv else dirs["movies"]
        assert imported_path.is_relative_to(expected_root), (
            f"imported path {imported_path} not under {expected_root}"
        )
        assert imported_path.read_bytes() == alt_payload
        verify_video_streaming(web_port2, auth_token, file_id, alt_payload)

        with idx_srv.lock:
            assert idx_srv.bad_fetches == 0, f"bad_fetches={idx_srv.bad_fetches}"
            assert idx_srv.alt_fetches == 1, f"alt_fetches={idx_srv.alt_fetches}"

        stop_monarr(proc1, active_children)

        assert query_sqlite_ro(dirs["db"], "SELECT count(*) FROM video_repair_intents") == [(0,)]
        assert read_failed_window_count(dirs["db"], item_id, node_id, allow_wal_copy=False) == 1
        assert query_sqlite_ro(
            dirs["db"],
            "SELECT count(*) FROM blocklist_entries WHERE catalog_item_id = ?",
            (item_id,),
        ) == [(1,)]
        assert query_sqlite_ro(dirs["db"], "SELECT count(*) FROM media_files") == [(1,)]

        # Reopen #2: boot, wait >= 3.5s past reconcile tick, prove zero replay.
        web_port3 = free_loopback_port()
        write_daemon_toml(
            dirs["cfg"],
            data_dir=dirs["data"],
            db_path=dirs["db"],
            dl_root=dirs["downloads"],
            tv_root=dirs["tv"],
            movie_root=dirs["movies"],
            staging_dir=dirs["staging"],
            web_port=web_port3,
            auth_token=auth_token,
            nntp_port=nntp_srv.port,
            newznab_url=f"http://{HOST}:{idx_srv.port}/api",
            newznab_cats=[int(cat_num)],
            is_tv=is_tv,
            movie_category=cat_name,
        )
        log2 = dirs["root"] / "daemon2.log"
        proc2 = boot_monarr(
            binary, dirs["cfg"], web_port3, env, dirs["cwd"], log2, active_children
        )
        time.sleep(3.6)
        with idx_srv.lock:
            assert idx_srv.bad_fetches == 0, f"reopen2 bad_fetches={idx_srv.bad_fetches}"
            assert idx_srv.alt_fetches == 1, f"reopen2 alt_fetches={idx_srv.alt_fetches}"
        stop_monarr(proc2, active_children)

        assert read_failed_window_count(dirs["db"], item_id, node_id, allow_wal_copy=False) == 1
        assert query_sqlite_ro(dirs["db"], "SELECT count(*) FROM media_files") == [(1,)]
        assert query_sqlite_ro(dirs["db"], "SELECT count(*) FROM video_repair_intents") == [(0,)]

        return {
            "status": "PASS",
            "kind": kind,
            "hijack_env_ignored": hijack_worker_env,
            "sigkill_window": "window_1_claim_to_search",
            "reopen1_elapsed_secs": round(reopen1_elapsed, 3),
            "bad_fetches": 0,
            "alt_fetches": 1,
            "failed_search_window_entries": 1,
            "media_files": 1,
            "reopens_verified": 2,
        }
    finally:
        for proc in list(active_children):
            try:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)
            except Exception:
                try:
                    proc.kill()
                    proc.wait(timeout=5)
                except Exception:
                    pass
        if idx_srv is not None:
            idx_srv.stop()
        if nntp_srv is not None:
            nntp_srv.stop()
        cleanup_tempdir(dirs["root"])


def run_movie_window2_lost_ack_trial(
    binary: str, par2_bin: str | None, *, startup_lease_cleared: bool
) -> dict[str, Any]:
    """Trial 2: Single-version Movie, NNTP exhaustion -> Loopback qBittorrent v5.3.1 lost-ack SIGKILL."""
    dirs = setup_trial_dirs("monarr-p07-w2-movie-")
    active_children: list[sp.Popen[bytes]] = []
    nntp_srv: LoopbackNntpServer | None = None
    idx_srv: LoopbackIndexerServer | None = None
    qbit_srv: LoopbackQbitV5Server | None = None

    try:
        bad_nzb, bad_articles = build_irreparable_par2_nzb(par2_bin, MV_BAD_MEDIA_NAME, 4)
        alt_payload = make_synthetic_mkv("p07-w2-movie-alt", 4096)
        alt_torrent_bytes, alt_info_hash = build_single_file_v1_torrent(
            MV_ALT_MEDIA_NAME, alt_payload
        )
        hash1 = usenet_job_id(bad_nzb)

        nntp_srv = LoopbackNntpServer(bad_articles)
        nntp_srv.start()

        idx_srv = LoopbackIndexerServer(
            bad_title=MV_BAD_TITLE,
            alt_title=MV_ALT_TITLE,
            category="2000",
            bad_nzb=bad_nzb,
            alt_payload=alt_payload,
            alt_is_torrent=True,
            alt_torrent_bytes=alt_torrent_bytes,
            alt_torrent_hash=alt_info_hash,
        )
        idx_srv.start()

        qbit_srv = LoopbackQbitV5Server(
            save_path=dirs["downloads"],
            allowed_category="movies-pilot",
            expected_info_hash=alt_info_hash,
            media_name=MV_ALT_MEDIA_NAME,
            payload=alt_payload,
        )
        qbit_srv.start()

        auth_token = secrets.token_hex(24)
        web_port1 = free_loopback_port()
        env = private_env(dirs["tmp"], dirs["home"])
        secret_guards = [
            auth_token,
            "adminpass",
            str(dirs["cfg"]),
            str(dirs["data"]),
            str(dirs["db"]),
            "/nonexistent/hijack-must-be-ignored",
        ]

        write_daemon_toml(
            dirs["cfg"],
            data_dir=dirs["data"],
            db_path=dirs["db"],
            dl_root=dirs["downloads"],
            tv_root=dirs["tv"],
            movie_root=dirs["movies"],
            staging_dir=dirs["staging"],
            web_port=web_port1,
            auth_token=auth_token,
            nntp_port=nntp_srv.port,
            newznab_url=f"http://{HOST}:{idx_srv.port}/nzb-api",
            newznab_cats=[2000],
            is_tv=False,
            torznab_url=f"http://{HOST}:{idx_srv.port}/tor-api",
            qbit_port=qbit_srv.port,
            movie_category="movies-pilot",
            allowed_write_categories=["movies-pilot"],
        )

        # Boot 0: Run until Window-2 lost-ack SIGKILL inside POST /api/v2/torrents/add.
        log0 = dirs["root"] / "daemon0.log"
        proc0 = boot_monarr(
            binary, dirs["cfg"], web_port1, env, dirs["cwd"], log0, active_children
        )
        qbit_srv.arm_sigkill_on_add(proc0.pid)

        item_resp = api_json(
            web_port1,
            "POST",
            "/api/v1/library",
            auth_token,
            secret_guards,
            payload={
                "kind": "movie",
                "title": "Night Ferry",
                "year": 2024,
                "imdb_id": "tt9990001",
                "monitored": True,
            },
            expected=(201,),
        )
        item_id = item_resp["id"]
        released_at = (datetime.now(timezone.utc) - timedelta(days=30)).isoformat()
        api_json(
            web_port1,
            "PATCH",
            f"/api/v1/movies/{item_id}",
            auth_token,
            secret_guards,
            payload={"digitalRelease": released_at},
            expected=(200,),
        )

        grab_resp = api_json(
            web_port1,
            "POST",
            f"/api/v1/library/{item_id}/grab",
            auth_token,
            secret_guards,
            payload={
                "candidate": {
                    "id": "bad-1",
                    "indexer_id": "loopback",
                    "indexer_name": "Loopback Newznab",
                    "title": MV_BAD_TITLE,
                    "download_url": f"http://{HOST}:{idx_srv.port}/get/bad-1",
                    "info_hash": None,
                    "size_bytes": 1048576000,
                    "seeders": None,
                    "leechers": None,
                    "is_freeleech": False,
                    "download_volume_factor": 1.0,
                    "upload_volume_factor": 1.0,
                    "published_at": None,
                    "categories": [2000],
                    "imdb_id": "tt9990001",
                    "tmdb_id": None,
                    "tvdb_id": None,
                    "protocol": "usenet",
                    "extra": {},
                },
                "node_ids": [],
                "category": "movies-pilot",
            },
            expected=(200,),
        )
        assert grab_resp["info_hash"] == hash1
        idx_srv.set_phase2(True)

        wait_for_repair_exhausted(web_port1, auth_token, hash1, secret_guards, proc0, log0)
        qbit_srv.ready_to_kill_event.set()

        assert qbit_srv.sigkill_fired.wait(timeout=45.0), (
            "daemon did not reach Window-2 qBittorrent torrents/add for SIGKILL"
        )
        t_kill = time.monotonic()
        rc0 = proc0.wait(timeout=10)
        assert rc0 == -signal.SIGKILL, f"expected -SIGKILL exit code, got {rc0}"
        if proc0 in active_children:
            active_children.remove(proc0)

        with qbit_srv.lock:
            assert qbit_srv.add_requests == 1, f"expected add_requests=1, got {qbit_srv.add_requests}"

        # Offline post-SIGKILL DB inspection (mode=ro, zero -shm sidecar).
        ta_rows = query_sqlite_ro(
            dirs["db"],
            "SELECT job_id, info_hash, remote_id, ended_at FROM torrent_attempts",
            allow_wal_copy=True,
        )
        assert len(ta_rows) == 1, f"expected 1 torrent_attempts row, got {ta_rows}"
        assert ta_rows[0][1].lower() == alt_info_hash
        assert ta_rows[0][2] is None and ta_rows[0][3] is None, (
            f"expected unreceipted torrent_attempts row, got {ta_rows[0]}"
        )

        rec_rows = query_sqlite_ro(
            dirs["db"],
            "SELECT kind, id, info_hash FROM transfer_recovery",
            allow_wal_copy=True,
        )
        assert any(r[0] == "receipt" and r[1] == ta_rows[0][0] for r in rec_rows), (
            f"expected 1 receipt row in transfer_recovery, got {rec_rows}"
        )
        receipt_count = sum(1 for r in rec_rows if r[0] == "receipt")
        assert receipt_count == 1, f"expected 1 receipt row, got {rec_rows}"

        assert read_failed_window_count(dirs["db"], item_id, None, allow_wal_copy=True) == 1

        # Reopen #1: reconcile receipt via /api/v2/torrents/info, close intent with 0 adds,
        # hardlink-import movie, verify stream 200 + 206 and st_nlink >= 2.
        qbit_srv.disarm_sigkill_on_add()
        web_port2 = free_loopback_port()
        write_daemon_toml(
            dirs["cfg"],
            data_dir=dirs["data"],
            db_path=dirs["db"],
            dl_root=dirs["downloads"],
            tv_root=dirs["tv"],
            movie_root=dirs["movies"],
            staging_dir=dirs["staging"],
            web_port=web_port2,
            auth_token=auth_token,
            nntp_port=nntp_srv.port,
            newznab_url=f"http://{HOST}:{idx_srv.port}/nzb-api",
            newznab_cats=[2000],
            is_tv=False,
            torznab_url=f"http://{HOST}:{idx_srv.port}/tor-api",
            qbit_port=qbit_srv.port,
            movie_category="movies-pilot",
            allowed_write_categories=["movies-pilot"],
        )
        log1 = dirs["root"] / "daemon1.log"
        t_reopen1_boot = time.monotonic()
        proc1 = boot_monarr(
            binary, dirs["cfg"], web_port2, env, dirs["cwd"], log1, active_children
        )

        def movie_imported_ready() -> dict[str, Any] | None:
            if proc1.poll() is not None:
                tail = log1.read_text(encoding="utf-8", errors="replace")[-2000:]
                raise RuntimeError(f"monarr exited during Reopen #1:\n{tail}")
            prov = api_json(
                web_port2,
                "GET",
                f"/api/v1/library/{item_id}/provenance",
                auth_token,
                secret_guards,
            )
            files = prov.get("files", [])
            if len(files) == 1 and prov.get("item", {}).get("status") == "available":
                return prov
            return None

        prov1 = wait_for(movie_imported_ready, timeout=135.0, interval=0.1)
        # Ensure at least 3.5s since boot (first 2s reconcile tick + repair closure),
        # and if startup does not clear crashed leases, wait past the 90s lease expiry
        # + 92s reconcile tick so `video_repair_intents` is closed cleanly on Reopen #1.
        min_boot_wait = 3.5
        while time.monotonic() - t_reopen1_boot < min_boot_wait:
            assert proc1.poll() is None, "monarr exited unexpectedly during Reopen #1"
            time.sleep(0.2)
        if not startup_lease_cleared:
            while (time.monotonic() - t_kill < 96.0) or (
                time.monotonic() - t_reopen1_boot < 94.5
            ):
                assert proc1.poll() is None, "monarr exited unexpectedly awaiting lease expiry"
                time.sleep(0.5)
        file_entry = prov1["files"][0]
        file_id = file_entry["media_file_id"]
        imported_path = Path(file_entry["path"])
        seed_path = dirs["downloads"] / MV_ALT_MEDIA_NAME

        assert imported_path.is_relative_to(dirs["movies"]), (
            f"movie imported path {imported_path} not under {dirs['movies']}"
        )
        assert imported_path.read_bytes() == alt_payload
        seed_stat = os.stat(seed_path)
        imported_stat = os.stat(imported_path)
        assert seed_stat.st_nlink >= 2, f"expected hardlinked seed st_nlink >= 2, got {seed_stat.st_nlink}"
        assert seed_stat.st_ino == imported_stat.st_ino, "imported movie is not hardlinked to seed"

        verify_video_streaming(web_port2, auth_token, file_id, alt_payload)

        with qbit_srv.lock:
            assert qbit_srv.add_requests == 1, f"duplicate add on Reopen #1: {qbit_srv.add_requests}"
        with idx_srv.lock:
            assert idx_srv.bad_fetches == 0, f"bad_fetches={idx_srv.bad_fetches}"

        stop_monarr(proc1, active_children)

        # Reopen #2: boot, wait >= 3.5s past reconcile ticks, verify zero replays.
        web_port3 = free_loopback_port()
        write_daemon_toml(
            dirs["cfg"],
            data_dir=dirs["data"],
            db_path=dirs["db"],
            dl_root=dirs["downloads"],
            tv_root=dirs["tv"],
            movie_root=dirs["movies"],
            staging_dir=dirs["staging"],
            web_port=web_port3,
            auth_token=auth_token,
            nntp_port=nntp_srv.port,
            newznab_url=f"http://{HOST}:{idx_srv.port}/nzb-api",
            newznab_cats=[2000],
            is_tv=False,
            torznab_url=f"http://{HOST}:{idx_srv.port}/tor-api",
            qbit_port=qbit_srv.port,
            movie_category="movies-pilot",
            allowed_write_categories=["movies-pilot"],
        )
        log2 = dirs["root"] / "daemon2.log"
        proc2 = boot_monarr(
            binary, dirs["cfg"], web_port3, env, dirs["cwd"], log2, active_children
        )
        time.sleep(3.6)
        with qbit_srv.lock:
            assert qbit_srv.add_requests == 1, f"duplicate add on Reopen #2: {qbit_srv.add_requests}"
        with idx_srv.lock:
            assert idx_srv.bad_fetches == 0, f"reopen2 bad_fetches={idx_srv.bad_fetches}"
        stop_monarr(proc2, active_children)

        assert read_failed_window_count(dirs["db"], item_id, None, allow_wal_copy=False) == 1
        assert query_sqlite_ro(
            dirs["db"],
            "SELECT count(*) FROM blocklist_entries WHERE catalog_item_id = ?",
            (item_id,),
        ) == [(1,)]
        ta_final = query_sqlite_ro(
            dirs["db"],
            "SELECT remote_id, info_hash FROM torrent_attempts",
        )
        assert len(ta_final) == 1 and ta_final[0][0] is not None, (
            f"expected 1 receipted torrent_attempts row, got {ta_final}"
        )
        assert query_sqlite_ro(dirs["db"], "SELECT count(*) FROM transfer_recovery") == [(0,)]
        assert query_sqlite_ro(dirs["db"], "SELECT count(*) FROM video_repair_intents") == [(0,)]
        assert query_sqlite_ro(dirs["db"], "SELECT count(*) FROM media_files") == [(1,)]

        return {
            "status": "PASS",
            "kind": "movie",
            "sigkill_window": "window_2_lost_torrents_add_ack",
            "qbit_version": "v5.3.1",
            "add_requests": 1,
            "hardlink_nlink": seed_stat.st_nlink,
            "bad_fetches": 0,
            "failed_search_window_entries": 1,
            "torrent_attempts": 1,
            "transfer_recovery": 0,
            "video_repair_intents": 0,
            "media_files": 1,
            "reopens_verified": 2,
        }
    finally:
        for proc in list(active_children):
            try:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)
            except Exception:
                try:
                    proc.kill()
                    proc.wait(timeout=5)
                except Exception:
                    pass
        if qbit_srv is not None:
            qbit_srv.stop()
        if idx_srv is not None:
            idx_srv.stop()
        if nntp_srv is not None:
            nntp_srv.stop()
        cleanup_tempdir(dirs["root"])


def run_self_test() -> dict[str, Any]:
    """Offline unit self-tests for Python stdlib helpers (no monarr binary required)."""
    # 1. Bencode + single-file v1 torrent info_hash
    payload = make_synthetic_mkv("self-test", 2048)
    t_bytes, t_hash = build_single_file_v1_torrent("Sample.Movie.2024.mkv", payload)
    decoded = bdecode(t_bytes)
    assert decoded[b"info"][b"name"] == b"Sample.Movie.2024.mkv"
    assert decoded[b"info"][b"length"] == len(payload)
    assert hashlib.sha1(bencode(decoded[b"info"])).hexdigest() == t_hash

    # 2. yEnc encode + dot-safety + CRC32
    dot_heavy = bytes(range(256))
    art = yenc_article("msg-1@test", "blob.bin", dot_heavy)
    assert art.startswith(b"222 0 <msg-1@test> body\r\n=ybegin line=128 size=256 name=blob.bin\r\n")
    assert art.endswith(f"crc32={zlib.crc32(dot_heavy) & 0xFFFFFFFF:08x}\r\n.\r\n".encode("ascii"))
    body_lines = art.split(b"\r\n")[2:-2]
    assert all(not ln.startswith(b".") for ln in body_lines), "yEnc line started with unescaped '.'"

    # 3. Multipart parser
    boundary = "----monarrBoundary123"
    mp_body = (
        f"--{boundary}\r\n"
        'Content-Disposition: form-data; name="category"\r\n\r\n'
        "movies-pilot\r\n"
        f"--{boundary}\r\n"
        'Content-Disposition: form-data; name="tags"\r\n\r\n'
        "monarr-job-abc\r\n"
        f"--{boundary}\r\n"
        'Content-Disposition: form-data; name="torrents"; filename="x.torrent"\r\n'
        "Content-Type: application/x-bittorrent\r\n\r\n"
    ).encode("utf-8") + t_bytes + f"\r\n--{boundary}--\r\n".encode("utf-8")
    parsed = parse_multipart_fields(f"multipart/form-data; boundary={boundary}", mp_body)
    assert parsed["category"] == b"movies-pilot"
    assert parsed["tags"] == b"monarr-job-abc"
    assert parsed["torrents"] == t_bytes

    # 4. Failed search window key format matches Rust serde_json tuple serialization
    assert failed_window_key("item-1", "ep-1") == '["failed_search_window:v1","item-1","ep-1"]'
    assert failed_window_key("mv-1", None) == '["failed_search_window:v1","mv-1",null]'

    # 5. Post-SIGKILL SQLite WAL RO copy query keeps original directory free of -shm
    with tempfile.TemporaryDirectory(prefix="monarr-p07-selftest-db-") as tmp_dir:
        orig_dir = Path(tmp_dir) / "orig"
        orig_dir.mkdir(mode=0o700)
        db_file = orig_dir / "monarr.db"
        worker = sp.Popen(
            [
                sys.executable,
                "-c",
                (
                    "import sqlite3, sys, time; "
                    "c = sqlite3.connect(sys.argv[1]); "
                    "c.execute('PRAGMA locking_mode = EXCLUSIVE;'); "
                    "c.execute('PRAGMA journal_mode = WAL;'); "
                    "c.execute('PRAGMA synchronous = FULL;'); "
                    "c.execute('CREATE TABLE kv_settings (key TEXT PRIMARY KEY, value_json TEXT NOT NULL);'); "
                    "c.execute('INSERT INTO kv_settings VALUES (?, ?)', "
                    "('[\"failed_search_window:v1\",\"mv-1\",null]', '{\"entries\":[{\"hash\":\"h1\"}]}')); "
                    "c.commit(); "
                    "print('READY', flush=True); "
                    "time.sleep(30)"
                ),
                str(db_file),
            ],
            stdout=sp.PIPE,
            stderr=sp.DEVNULL,
        )
        try:
            assert worker.stdout is not None
            ready = worker.stdout.readline().decode("utf-8").strip()
            assert ready == "READY"
            os.kill(worker.pid, signal.SIGKILL)
            worker.wait(timeout=5)
        finally:
            if worker.poll() is None:
                worker.kill()
                worker.wait(timeout=5)

        assert_no_shm_sidecar(db_file, context="self-test after SIGKILL")
        assert read_failed_window_count(db_file, "mv-1", None, allow_wal_copy=True) == 1
        assert_no_shm_sidecar(db_file, context="self-test after WAL RO query")

    # 6. Exercise independent fixture generation even with an empty PATH.
    nzb_bytes, arts = build_irreparable_par2_nzb(None, TV_BAD_MEDIA_NAME, 4)
    assert len(usenet_job_id(nzb_bytes)) == 40
    assert set(arts) == {"bad-media@fixture", "par-0@fixture", "par-1@fixture"}

    return {
        "status": "PASS",
        "mode": "self_test",
        "par2_fixture_checked": True,
    }


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    os.umask(0o077)

    if args.self_test:
        summary = run_self_test()
        print(json.dumps(summary, indent=2), flush=True)
        return 0

    binary, par2_bin = validate_environment(args.binary, args.par2)
    worker_dir = args.worker_dir or os.environ.get("MONARR_VERIFY_WORKER_DIR", "").strip()
    if worker_dir:
        wd = Path(worker_dir)
        if not wd.is_absolute() or not wd.is_dir():
            raise SystemExit("--worker-dir must be an existing absolute directory")
        check = sp.run(
            [binary, "usenet-worker", "--healthcheck"],
            env={"MONARR_USENET_WORKER_DIR": str(wd)},
            stdin=sp.DEVNULL,
            stdout=sp.DEVNULL,
            stderr=sp.DEVNULL,
            timeout=5,
            check=False,
        )
        if check.returncode:
            raise SystemExit("private worker health check failed in --worker-dir")
        os.environ["MONARR_VERIFY_WORKER_DIR"] = str(wd)

    trial1 = run_window1_sigkill_trial(
        binary, par2_bin, kind="tv", hijack_worker_env=True
    )
    startup_lease_cleared = trial1["reopen1_elapsed_secs"] < 25.0
    trial2 = run_movie_window2_lost_ack_trial(
        binary, par2_bin, startup_lease_cleared=startup_lease_cleared
    )
    trial3 = run_window1_sigkill_trial(
        binary, par2_bin, kind="movie", hijack_worker_env=False
    )

    summary = {
        "status": "PASS",
        "trials_passed": 3,
        "trial_1_tv_helper_isolation_and_window1_sigkill": trial1,
        "trial_2_movie_window2_lost_add_ack_sigkill": trial2,
        "trial_3_movie_window1_sigkill": trial3,
    }
    print(json.dumps(summary, indent=2), flush=True)
    return 0


def redacted_excepthook(kind: Any, value: Any, tb: Any) -> None:
    while tb and tb.tb_next:
        tb = tb.tb_next
    fname = Path(tb.tb_frame.f_code.co_filename).name if tb else ""
    lineno = tb.tb_lineno if tb else 0
    print(
        json.dumps({"status": "FAIL", "error_type": kind.__name__, "file": fname, "line": lineno}),
        flush=True,
    )


if __name__ == "__main__":
    sys.excepthook = redacted_excepthook
    raise SystemExit(main())
