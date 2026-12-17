#!/usr/bin/env python3
"""Scoped lost-notification receipt proof helper for P18-D verification."""

from __future__ import annotations

import http.client
import pathlib
import socket
import sqlite3
import sys
import tempfile
import threading
import time

SCRIPT_DIR = pathlib.Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_offline_snapshot as vos  # noqa: E402

HOST = "127.0.0.1"
CHANNEL_NAME = "lost-import-webhook"
WEBHOOK_PATH = "/lost-import"
MAX_HEADER_BYTES = 64 * 1024
MAX_BODY_BYTES = 1024 * 1024
CONN_TIMEOUT_SECS = 2.0


def _recv_until(sock: socket.socket, marker: bytes, limit: int, buf: bytearray) -> int:
    while True:
        idx = buf.find(marker)
        if idx != -1:
            return idx
        if len(buf) >= limit:
            raise ValueError("request header exceeds limit")
        chunk = sock.recv(4096)
        if not chunk:
            raise EOFError("unexpected EOF reading request headers")
        buf.extend(chunk)


def _consume_chunked_body(sock: socket.socket, initial: bytes) -> None:
    buf = bytearray(initial)
    consumed = 0
    while True:
        line_end = _recv_until(sock, b"\r\n", MAX_HEADER_BYTES, buf)
        size_line = bytes(buf[:line_end]).split(b";", 1)[0].strip()
        del buf[: line_end + 2]
        chunk_size = int(size_line, 16)
        if chunk_size == 0:
            while b"\r\n" not in buf and len(buf) < MAX_HEADER_BYTES:
                more = sock.recv(4096)
                if not more:
                    break
                buf.extend(more)
            return
        consumed += chunk_size
        if consumed > MAX_BODY_BYTES:
            raise ValueError("chunked body exceeds limit")
        needed = chunk_size + 2
        while len(buf) < needed:
            more = sock.recv(min(65536, needed - len(buf)))
            if not more:
                raise EOFError("unexpected EOF reading chunked body")
            buf.extend(more)
        del buf[:needed]


def _consume_request(sock: socket.socket) -> tuple[str, str, str]:
    sock.settimeout(CONN_TIMEOUT_SECS)
    buf = bytearray()
    header_end = _recv_until(sock, b"\r\n\r\n", MAX_HEADER_BYTES, buf)
    header_text = bytes(buf[:header_end]).decode("latin-1")
    rest = bytes(buf[header_end + 4 :])

    lines = header_text.split("\r\n")
    parts = lines[0].split(" ")
    if len(parts) < 2:
        raise ValueError("malformed request line")
    method = parts[0].strip().upper()
    path = parts[1].strip().split("?", 1)[0]

    content_length = 0
    chunked = False
    delivery_id = ""
    for line in lines[1:]:
        if ":" not in line:
            continue
        name, val = line.split(":", 1)
        lname = name.strip().lower()
        sval = val.strip()
        if lname == "content-length":
            content_length = int(sval)
        elif lname == "transfer-encoding" and "chunked" in sval.lower():
            chunked = True
        elif lname == "x-monarr-delivery-id":
            delivery_id = sval

    if chunked:
        _consume_chunked_body(sock, rest)
    elif content_length > 0:
        if content_length > MAX_BODY_BYTES:
            raise ValueError("content-length exceeds limit")
        remaining = content_length - len(rest)
        while remaining > 0:
            chunk = sock.recv(min(65536, remaining))
            if not chunk:
                raise EOFError("unexpected EOF reading request body")
            remaining -= len(chunk)

    return method, path, delivery_id


class LostImportReceiver:
    """Loopback webhook receiver that consumes full POSTs and closes without a reply."""

    def __init__(self) -> None:
        self._path = WEBHOOK_PATH
        self._sock: socket.socket | None = None
        self._port: int | None = None
        self._thread: threading.Thread | None = None
        self._stop_event = threading.Event()
        self._cond = threading.Condition()
        self._total_requests = 0
        self._unexpected_requests = 0
        self._accepted_posts = 0
        self._delivery_ids: list[str] = []

    def start(self) -> None:
        if self._sock is not None:
            raise RuntimeError("LostImportReceiver already started")
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            sock.bind((HOST, 0))
            sock.listen(16)
            sock.settimeout(0.2)
            self._port = sock.getsockname()[1]
            self._sock = sock
            self._stop_event.clear()
            thread = threading.Thread(
                target=self._serve_loop,
                name="lost-import-receiver",
                daemon=True,
            )
            self._thread = thread
            thread.start()
        except Exception:
            sock.close()
            self._sock = None
            self._port = None
            self._thread = None
            raise

    def stop(self) -> None:
        self._stop_event.set()
        with self._cond:
            self._cond.notify_all()
        sock = self._sock
        self._sock = None
        if sock is not None:
            try:
                sock.close()
            except OSError:
                pass
        thread = self._thread
        self._thread = None
        if thread is not None and thread.is_alive():
            thread.join(timeout=2.0)

    def _serve_loop(self) -> None:
        while not self._stop_event.is_set():
            sock = self._sock
            if sock is None:
                break
            try:
                conn, _ = sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            try:
                self._handle_conn(conn)
            finally:
                try:
                    conn.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                try:
                    conn.close()
                except OSError:
                    pass

    def _handle_conn(self, conn: socket.socket) -> None:
        try:
            method, path, delivery_id = _consume_request(conn)
            valid = method == "POST" and path == self._path and bool(delivery_id)
        except (OSError, ValueError, EOFError):
            valid = False
            delivery_id = ""
        with self._cond:
            self._total_requests += 1
            if valid:
                self._accepted_posts += 1
                self._delivery_ids.append(delivery_id)
            else:
                self._unexpected_requests += 1
            self._cond.notify_all()

    def config_block(self) -> str:
        if self._port is None:
            raise RuntimeError("LostImportReceiver must be started before config_block()")
        return (
            "\n[arr.notifications]\n"
            "dry_run = false\n"
            "max_retries = 1\n"
            "request_timeout_secs = 5\n"
            "allow_private_targets = false\n"
            "\n[[arr.notifications.channels]]\n"
            f'name = "{CHANNEL_NAME}"\n'
            'kind = "webhook"\n'
            f'target = "http://{HOST}:{self._port}{self._path}"\n'
            "enabled = true\n"
            "allow_local = true\n"
        )

    def assert_idle(self) -> None:
        with self._cond:
            assert self._total_requests == 0, (
                f"expected idle receiver, got total_requests={self._total_requests}"
            )
            assert self._unexpected_requests == 0, (
                f"expected 0 unexpected requests, got {self._unexpected_requests}"
            )
            assert self._accepted_posts == 0, (
                f"expected 0 accepted posts, got {self._accepted_posts}"
            )
            assert not self._delivery_ids, "expected no delivery IDs while idle"

    def wait_for_imports(self, timeout: float = 20.0) -> None:
        deadline = time.monotonic() + timeout
        with self._cond:
            while self._accepted_posts < 2 and self._unexpected_requests == 0:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(
                        f"timed out waiting for 2 import notifications (got {self._accepted_posts})"
                    )
                self._cond.wait(timeout=remaining)
            assert self._unexpected_requests == 0, (
                f"unexpected notification requests: {self._unexpected_requests}"
            )
            assert self._accepted_posts == 2, (
                f"expected 2 accepted POSTs, got {self._accepted_posts}"
            )
            assert self._total_requests == 2, (
                f"expected 2 total requests, got {self._total_requests}"
            )
            assert len(set(self._delivery_ids)) == 2, "expected 2 unique delivery IDs"

    def assert_no_retry(self) -> None:
        with self._cond:
            assert self._unexpected_requests == 0, (
                f"unexpected notification requests: {self._unexpected_requests}"
            )
            assert self._total_requests == 2, (
                f"expected 2 total requests without retries, got {self._total_requests}"
            )
            assert self._accepted_posts == 2, (
                f"expected 2 accepted POSTs without retries, got {self._accepted_posts}"
            )
            assert len(self._delivery_ids) == 2 and len(set(self._delivery_ids)) == 2, (
                "expected exactly 2 unique delivery IDs"
            )

    def receipts(self, db_path: pathlib.Path) -> tuple:
        self.assert_no_retry()
        with self._cond:
            observed_ids = set(self._delivery_ids)

        effect_rows = vos.query_sqlite_ro(
            db_path,
            "SELECT e.media_file_id, e.catalog_item_id, e.kind, e.season, e.episode, "
            "e.state, e.reason, f.source_info_hash "
            "FROM import_effects e "
            "JOIN media_files f ON f.id = e.media_file_id "
            "JOIN catalog_items c ON c.id = e.catalog_item_id "
            "ORDER BY e.season ASC, e.episode ASC, e.media_file_id ASC",
        )
        assert len(effect_rows) == 2, f"expected 2 import_effects rows, got {len(effect_rows)}"

        episodes: set[tuple[int, int]] = set()
        effects_by_file: dict[str, tuple] = {}
        for row in effect_rows:
            mf_id, item_id, kind, season, episode, state, reason, src_hash = row
            assert state == "held", f"expected import_effects.state='held', got {state!r}"
            assert reason == "check_delivery_history", (
                f"expected import_effects.reason='check_delivery_history', got {reason!r}"
            )
            assert season is not None and episode is not None, (
                "expected episode import_effects row with season and episode"
            )
            assert isinstance(src_hash, str) and src_hash, "missing source_info_hash"
            episodes.add((int(season), int(episode)))
            effects_by_file[mf_id] = row
        assert len(episodes) == 2, f"expected 2 distinct imported episodes, got {len(episodes)}"

        claim_rows = vos.query_sqlite_ro(
            db_path,
            "SELECT c.media_file_id, c.channel_digest, c.delivery_id, "
            "d.channel_name, d.channel_kind, d.event_kind, d.status, d.attempts, d.http_status "
            "FROM import_notification_claims c "
            "JOIN notification_deliveries d ON d.id = c.delivery_id "
            "ORDER BY c.media_file_id ASC, c.delivery_id ASC",
        )
        assert len(claim_rows) == 2, (
            f"expected 2 import_notification_claims rows, got {len(claim_rows)}"
        )

        claims_by_file: dict[str, tuple] = {}
        claimed_ids: set[str] = set()
        for row in claim_rows:
            mf_id, ch_digest, deliv_id, ch_name, ch_kind, ev_kind, status, attempts, http_status = row
            assert ch_name == CHANNEL_NAME, f"unexpected channel_name {ch_name!r}"
            assert ch_kind == "webhook", f"unexpected channel_kind {ch_kind!r}"
            assert ev_kind in ("file_imported", "media_upgraded"), (
                f"unexpected event_kind {ev_kind!r}"
            )
            assert status == "uncertain", f"expected status='uncertain', got {status!r}"
            assert attempts == 1, f"expected attempts=1, got {attempts!r}"
            assert http_status is None, f"expected http_status=None, got {http_status!r}"
            claims_by_file[mf_id] = (ch_digest, deliv_id, status, attempts)
            claimed_ids.add(deliv_id)

        assert set(claims_by_file) == set(effects_by_file), (
            "import_notification_claims does not match import_effects"
        )
        assert claimed_ids == observed_ids, (
            "claimed delivery_ids do not match observed x-monarr-delivery-id values"
        )

        all_deliveries = vos.query_sqlite_ro(
            db_path,
            "SELECT id, status, attempts FROM notification_deliveries",
        )
        assert len(all_deliveries) == 2, (
            f"expected 2 notification_deliveries rows, got {len(all_deliveries)}"
        )
        assert {r[0] for r in all_deliveries} == observed_ids, (
            "notification_deliveries IDs do not match observed delivery IDs"
        )

        pub_rows = vos.query_sqlite_ro(
            db_path,
            "SELECT key, json_extract(value_json, '$.committed'), "
            "json_extract(value_json, '$.file.id'), "
            "json_extract(value_json, '$.file.catalog_item_id'), "
            "json_extract(value_json, '$.file.source_info_hash') "
            "FROM kv_settings WHERE key LIKE 'publication.import.v1.%' "
            "ORDER BY key ASC",
        )
        pubs_by_file: dict[str, str] = {}
        for key, committed, pub_fid, pub_item, pub_hash in pub_rows:
            if committed != 1 or pub_fid not in effects_by_file:
                continue
            _, item_id, _, _, _, _, _, src_hash = effects_by_file[pub_fid]
            assert pub_item == item_id, "publication catalog_item_id mismatch"
            assert pub_hash == src_hash, "publication source_info_hash mismatch"
            pubs_by_file[pub_fid] = key
        assert set(pubs_by_file) == set(effects_by_file), (
            "missing committed publication manifest for imported media_file_id"
        )

        receipts_list = []
        for mf_id, item_id, kind, season, episode, state, reason, _ in effect_rows:
            ch_digest, deliv_id, status, attempts = claims_by_file[mf_id]
            receipts_list.append(
                (
                    mf_id,
                    item_id,
                    kind,
                    season,
                    episode,
                    state,
                    reason,
                    deliv_id,
                    status,
                    attempts,
                    ch_digest,
                    pubs_by_file[mf_id],
                )
            )
        return tuple(receipts_list)


def _seed_regression_db(db_path: pathlib.Path, deliv_ids: tuple[str, str]) -> None:
    conn = sqlite3.connect(str(db_path))
    try:
        conn.executescript(
            """
            CREATE TABLE catalog_items (
                id TEXT PRIMARY KEY, kind TEXT NOT NULL, title TEXT NOT NULL,
                root_path TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE media_files (
                id TEXT PRIMARY KEY, catalog_item_id TEXT NOT NULL, path TEXT NOT NULL UNIQUE,
                size_bytes INTEGER NOT NULL, source_info_hash TEXT, imported_at TEXT NOT NULL
            );
            CREATE TABLE import_effects (
                media_file_id TEXT NOT NULL PRIMARY KEY, catalog_item_id TEXT NOT NULL,
                kind TEXT NOT NULL, revision BLOB NOT NULL, imported_at TEXT NOT NULL,
                state TEXT NOT NULL, season INTEGER, episode INTEGER, reason TEXT
            );
            CREATE TABLE notification_deliveries (
                id TEXT PRIMARY KEY, channel_name TEXT NOT NULL, channel_kind TEXT NOT NULL,
                event_kind TEXT NOT NULL, status TEXT NOT NULL, attempts INTEGER NOT NULL,
                http_status INTEGER
            );
            CREATE TABLE import_notification_claims (
                media_file_id TEXT NOT NULL, channel_digest TEXT NOT NULL,
                delivery_id TEXT NOT NULL UNIQUE, PRIMARY KEY(media_file_id, channel_digest)
            );
            CREATE TABLE kv_settings (
                key TEXT PRIMARY KEY, value_json TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            """
        )
        conn.execute(
            "INSERT INTO catalog_items VALUES ('tv-1','tv','Show','/tv/Show','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')"
        )
        rev = b"\x11" * 32
        for idx, ep in enumerate((1, 2)):
            mf_id = f"mf-{ep}"
            conn.execute(
                "INSERT INTO media_files VALUES (?, 'tv-1', ?, 1024, 'abc123', '2026-01-01T00:00:00Z')",
                (mf_id, f"/tv/Show/S01E0{ep}.mkv"),
            )
            conn.execute(
                "INSERT INTO import_effects VALUES (?, 'tv-1', 'tv', ?, '2026-01-01T00:00:00Z', 'held', 1, ?, 'check_delivery_history')",
                (mf_id, rev, ep),
            )
            conn.execute(
                "INSERT INTO notification_deliveries VALUES (?, ?, 'webhook', 'file_imported', 'uncertain', 1, NULL)",
                (deliv_ids[idx], CHANNEL_NAME),
            )
            conn.execute(
                "INSERT INTO import_notification_claims VALUES (?, 'digest-1', ?)",
                (mf_id, deliv_ids[idx]),
            )
            conn.execute(
                "INSERT INTO kv_settings VALUES (?, ?, '2026-01-01T00:00:00Z')",
                (
                    f'publication.import.v1.["tv-1",null,"abc123","/dl/ep{ep}.mkv"]',
                    f'{{"committed":1,"binding":null,"file":{{"id":"{mf_id}","catalog_item_id":"tv-1","source_info_hash":"abc123"}}}}',
                ),
            )
        conn.commit()
    finally:
        conn.close()


def verify_local_regressions() -> None:
    recv = LostImportReceiver()
    recv.start()
    try:
        recv.assert_idle()
        block = recv.config_block()
        assert block.startswith("\n[arr.notifications]\n"), "config_block must start with newline"
        assert "dry_run = false" in block
        assert "max_retries = 1" in block
        assert "allow_private_targets = false" in block
        assert "allow_local = true" in block
        assert "webhook_secret" not in block

        port = int(block.split(f"http://{HOST}:", 1)[1].split(WEBHOOK_PATH, 1)[0])
        for did in ("deliv-1", "deliv-2"):
            conn = http.client.HTTPConnection(HOST, port, timeout=2.0)
            disconnected = False
            try:
                conn.request(
                    "POST",
                    WEBHOOK_PATH,
                    b'{"event_kind":"file_imported"}',
                    {"Content-Type": "application/json", "X-Monarr-Delivery-Id": did},
                )
                conn.getresponse()
            except http.client.RemoteDisconnected:
                disconnected = True
            finally:
                conn.close()
            assert disconnected, "expected receiver to close without reply"

        recv.wait_for_imports(timeout=2.0)
        recv.assert_no_retry()

        with tempfile.TemporaryDirectory(prefix="monarr-lost-notif-") as tmp:
            db_path = pathlib.Path(tmp) / "monarr.db"
            _seed_regression_db(db_path, ("deliv-1", "deliv-2"))
            r1 = recv.receipts(db_path)
            r2 = recv.receipts(db_path)
            assert r1 == r2 and len(r1) == 2

            conn = sqlite3.connect(str(db_path))
            conn.execute("UPDATE notification_deliveries SET attempts=2 WHERE id='deliv-1'")
            conn.commit()
            conn.close()
            failed = False
            try:
                recv.receipts(db_path)
            except AssertionError:
                failed = True
            assert failed, "expected receipts() to reject attempts != 1"
    finally:
        recv.stop()


if __name__ == "__main__":
    verify_local_regressions()
