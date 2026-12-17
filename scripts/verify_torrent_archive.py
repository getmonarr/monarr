#!/usr/bin/env python3
"""Local black-box verification for P09-B torrent archive extraction & import.

Exercises a real ``monarr`` daemon with its native ``monarr-archive`` helper
against a synthetic loopback qBittorrent v2 + Torznab HTTP fixture:
  1. Isolated private ``0700`` temp directories (resolved paths), isolated
     ``HOME``, no credentials, and loopback-only HTTP.
  2. Synthetic split ``.zip.001`` and ``.zip.002`` stored segments containing
     ``S01E01`` and ``S01E02`` MKV media, plus a separate unrelated neighbor on
     disk that is absent from the client inventory.
  3. Direct Torznab loopback search and ``POST /api/v1/library/{id}/grab`` of
     a generated bencoded multi-file torrent, capturing the ``monarr-...``
     owner tag from ``POST /api/v2/torrents/add``.
  4. Native extraction into ``cfg.media.torrent_archive_root`` (private
     ``0700`` configured download root disjoint from source) with
     ``cfg.usenet.processing.enabled = true`` and ``archive_bin = "monarr-archive"``.
  5. Black-box assertions: E01 and E02 imported once, seed/neighbor bytes and
     inodes unchanged, and outputs idempotent after daemon restart.

Usage:
    python3 scripts/verify_torrent_archive.py --binary /absolute/path/to/monarr
"""

from __future__ import annotations

import argparse
import hashlib
import http.server
import inspect
import io
import json
import os
import secrets
import stat
import subprocess as sp
import sys
import tempfile
import threading
import time
import urllib.parse
import zipfile
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_arr_backup as vab  # noqa: E402
import verify_integrity_search as vis  # noqa: E402
import verify_reader_import as vri  # noqa: E402


PACK_TITLE = "Night.Ferry.S01.1080p.WEB-DL-GRP"
E1_NAME = "Night.Ferry.S01E01.1080p.WEB-DL.mkv"
E2_NAME = "Night.Ferry.S01E02.1080p.WEB-DL.mkv"
PART1_NAME = f"{PACK_TITLE}.zip.001"
PART2_NAME = f"{PACK_TITLE}.zip.002"
NEIGHBOR_NAME = "Unrelated.Neighbor.S01E03.1080p.WEB-DL.mkv"
SIBLING_ARCHIVE_NAME = "Sibling.Other.S01E03.1080p.WEB-DL.zip"
HOSTILE_TITLE = "Hostile.Nested.S01E01.1080p.WEB-DL-GRP"
HOSTILE_ZIP_NAME = f"{HOSTILE_TITLE}.zip"
DEFAULT_WORKER_DIR = Path("/jobs")


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify Monarr P09-B torrent archive extraction and TV import."
    )
    parser.add_argument(
        "--binary",
        default=None,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--worker-dir",
        default=None,
        help="Optional private 0700 directory hosting usenet-worker worker.sock (e.g. /jobs).",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline stdlib contract self-tests (requires no binary if --binary is omitted).",
    )
    args = parser.parse_args(argv)
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    return args


def bencode(value: Any) -> bytes:
    if isinstance(value, int):
        return f"i{value}e".encode("ascii")
    if isinstance(value, list):
        return b"l" + b"".join(bencode(item) for item in value) + b"e"
    if isinstance(value, dict):
        items = sorted(value.items(), key=lambda kv: kv[0].encode("utf-8") if isinstance(kv[0], str) else kv[0])
        return b"d" + b"".join(bencode(k) + bencode(v) for k, v in items) + b"e"
    raw = value.encode("utf-8") if isinstance(value, str) else value
    return f"{len(raw)}:".encode("ascii") + raw


def make_synthetic_mkv(label: str, size_bytes: int = 4096) -> bytes:
    """Build deterministic non-archive-magic synthetic Matroska bytes."""
    ebml_header = b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81\x01\x42\xf7\x81\x01\x42\xf2\x81\x04\x42\xf3\x81\x08\x42\x82\x88matroska\x42\x87\x81\x04\x42\x85\x81\x02"
    segment_header = b"\x18\x53\x80\x67\x01\xff\xff\xff\xff\xff\xff\xff"
    tag = hashlib.sha256(label.encode("utf-8")).digest()
    prefix = ebml_header + segment_header + tag
    pad_len = max(0, size_bytes - len(prefix))
    return prefix + (tag * ((pad_len // len(tag)) + 1))[:pad_len]


def build_stored_zip_entries(entries: list[tuple[str, bytes]]) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, mode="w", compression=zipfile.ZIP_STORED) as zf:
        for name, data in entries:
            info = zipfile.ZipInfo(filename=name, date_time=(2026, 12, 12, 0, 0, 0))
            info.compress_type = zipfile.ZIP_STORED
            zf.writestr(info, data)
    return buf.getvalue()


def build_split_stored_zip(entries: list[tuple[str, bytes]]) -> tuple[bytes, bytes]:
    raw_zip = build_stored_zip_entries(entries)
    mid = len(raw_zip) // 2
    return raw_zip[:mid], raw_zip[mid:]


def _validate_private_worker_dir(path: Path) -> Path:
    if not path.is_absolute():
        raise RuntimeError("--worker-dir must be an absolute path")
    if not path.exists() or path.is_symlink() or not path.is_dir():
        raise RuntimeError("worker_dir must be an existing non-symlink directory")
    st = os.stat(path, follow_symlinks=False)
    if st.st_uid != os.geteuid() or (stat.S_IMODE(st.st_mode) & 0o077) != 0:
        raise RuntimeError("worker_dir must be owned by current user with 0700 permissions")
    return path.resolve()


def worker_socket_ready(worker_dir: Path) -> bool:
    sock_path = worker_dir / "worker.sock"
    try:
        st = os.lstat(sock_path)
    except OSError:
        return False
    return (
        stat.S_ISSOCK(st.st_mode)
        and st.st_uid == os.geteuid()
        and (stat.S_IMODE(st.st_mode) & 0o077) == 0
    )


class WorkerDaemon:
    """Lifecycle wrapper for an automatic background ``monarr usenet-worker`` process."""

    def __init__(self, binary: str, worker_dir: Path, env: dict[str, str], cwd: Path) -> None:
        self.binary = binary
        self.worker_dir = worker_dir
        self.env = env
        self.cwd = cwd
        self.proc: sp.Popen[bytes] | None = None

    def start(self, timeout: float = 10.0) -> None:
        assert self.proc is None, "usenet-worker already started"
        self.proc = sp.Popen(
            [self.binary, "usenet-worker"],
            env=self.env,
            cwd=str(self.cwd),
            stdin=sp.DEVNULL,
            stdout=sp.DEVNULL,
            stderr=sp.DEVNULL,
        )

        def ready() -> bool:
            if self.proc is not None and self.proc.poll() is not None:
                raise RuntimeError(f"usenet-worker exited prematurely with status {self.proc.returncode}")
            return worker_socket_ready(self.worker_dir)

        vab.wait_for(ready, timeout=timeout)

    def stop(self) -> None:
        if self.proc is None:
            return
        proc = self.proc
        self.proc = None
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except sp.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)


def resolve_worker_dir(
    binary: str | None,
    worker_dir_arg: str | None,
    *,
    env: dict[str, str] | None = None,
    cwd: Path | None = None,
) -> tuple[Path | None, WorkerDaemon | None]:
    """Resolve optional worker_dir or auto-detect/spawn /jobs worker when bwrap is absent on Linux."""
    if worker_dir_arg is not None:
        wdir = _validate_private_worker_dir(Path(worker_dir_arg))
        if worker_socket_ready(wdir):
            return wdir, None
        if wdir == DEFAULT_WORKER_DIR and binary is not None and os.access(wdir, os.W_OK):
            daemon = WorkerDaemon(binary, wdir, env or dict(os.environ), cwd or wdir)
            daemon.start()
            return wdir, daemon
        raise RuntimeError("worker.sock is not ready in --worker-dir")

    bwrap = Path("/usr/bin/bwrap")
    needs_worker = sys.platform == "linux" and not (bwrap.is_file() and os.access(bwrap, os.X_OK))
    if not needs_worker:
        return None, None

    if DEFAULT_WORKER_DIR.exists():
        wdir = _validate_private_worker_dir(DEFAULT_WORKER_DIR)
        if worker_socket_ready(wdir):
            return wdir, None
        if binary is not None and os.access(wdir, os.W_OK):
            daemon = WorkerDaemon(binary, wdir, env or dict(os.environ), cwd or wdir)
            daemon.start()
            return wdir, daemon
    raise RuntimeError(
        "Linux container lacks /usr/bin/bwrap and private 0700 /jobs worker socket"
    )


def build_pack_torrent(pack_title: str, files: list[tuple[str, bytes]]) -> tuple[bytes, str]:
    blob = b"".join(data for _, data in files)
    piece_len = 16384
    pieces = b"".join(
        hashlib.sha1(blob[i : i + piece_len]).digest()
        for i in range(0, len(blob), piece_len)
    )
    info = {
        "name": pack_title,
        "files": [{"length": len(data), "path": [name]} for name, data in files],
        "piece length": piece_len,
        "pieces": pieces,
    }
    info_hash = hashlib.sha1(bencode(info)).hexdigest()
    return bencode({"info": info}), info_hash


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


class LoopbackQbitTorznabFixture:
    """Loopback-only Torznab + qBittorrent v2 HTTP fixture."""

    def __init__(
        self,
        *,
        pack_title: str,
        torrent_bytes: bytes,
        info_hash: str,
        save_path: Path,
        file_entries: list[tuple[str, int]],
    ) -> None:
        self.pack_title = pack_title
        self.torrent_bytes = torrent_bytes
        self.info_hash = info_hash.lower()
        self.save_path = str(save_path)
        self.content_path = str(save_path / pack_title)
        self.file_entries = file_entries
        self.total_size = sum(sz for _, sz in file_entries)
        self.lock = threading.RLock()
        self.releases: dict[str, dict[str, Any]] = {}
        self.release_order: list[str] = []
        self.torrents: dict[str, dict[str, Any]] = {}
        self.add_calls = 0
        self.owner_tags: list[str] = []
        self.rid = 1
        self._server: http.server.ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self.port: int = 0
        self.add_release(
            pack_title=pack_title,
            torrent_bytes=torrent_bytes,
            info_hash=info_hash,
            file_entries=file_entries,
            guid="p09b-pack-1",
        )

    def add_release(
        self,
        *,
        pack_title: str,
        torrent_bytes: bytes,
        info_hash: str,
        file_entries: list[tuple[str, int]],
        guid: str,
    ) -> None:
        h = info_hash.lower()
        with self.lock:
            self.releases[h] = {
                "pack_title": pack_title,
                "torrent_bytes": torrent_bytes,
                "info_hash": h,
                "file_entries": list(file_entries),
                "total_size": sum(sz for _, sz in file_entries),
                "guid": guid,
            }
            if h not in self.release_order:
                self.release_order.append(h)

    def start(self) -> None:
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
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

                if path == "/api":
                    with parent.lock:
                        releases = [dict(parent.releases[h]) for h in parent.release_order]
                    items_xml = []
                    for rel in releases:
                        url = f"http://127.0.0.1:{parent.port}/get/{rel['info_hash']}.torrent"
                        items_xml.append(
                            "    <item>\n"
                            f"      <title>{rel['pack_title']}</title>\n"
                            f"      <guid>{rel['guid']}</guid>\n"
                            f"      <link>{url}</link>\n"
                            f'      <enclosure url="{url}" length="{rel["total_size"]}" type="application/x-bittorrent"/>\n'
                            '      <torznab:attr name="seeders" value="20"/>\n'
                            f'      <torznab:attr name="infohash" value="{rel["info_hash"]}"/>\n'
                            "    </item>"
                        )
                    xml = (
                        '<?xml version="1.0" encoding="UTF-8"?>\n'
                        '<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/database">\n'
                        "  <channel>\n"
                        "    <title>P09-B Loopback Torznab</title>\n"
                        + "\n".join(items_xml)
                        + "\n  </channel>\n"
                        "</rss>\n"
                    ).encode("utf-8")
                    return self.send_bytes(200, xml, "application/xml; charset=utf-8")

                if path == "/get/pack.torrent":
                    return self.send_bytes(200, parent.torrent_bytes, "application/x-bittorrent")

                if path.startswith("/get/") and path.endswith(".torrent"):
                    h = path.removeprefix("/get/").removesuffix(".torrent").lower()
                    with parent.lock:
                        rel = parent.releases.get(h)
                    if rel is None:
                        return self.send_bytes(404, b"Not Found", "text/plain")
                    return self.send_bytes(200, rel["torrent_bytes"], "application/x-bittorrent")

                if path == "/api/v2/app/version":
                    return self.send_bytes(200, b"v5.0.4", "text/plain")

                if path == "/api/v2/app/webapiVersion":
                    return self.send_bytes(200, b"2.11.4", "text/plain")

                if path == "/api/v2/app/buildInfo":
                    return self.send_json(200, {"libtorrent": "2.0.10.0"})

                if path == "/api/v2/app/preferences":
                    return self.send_json(
                        200,
                        {
                            "save_path": parent.save_path,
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
                        {"tv": {"name": "tv", "savePath": parent.save_path}},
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
                                entry["files"] = parent._files_payload_for(h)
                            if include_trackers:
                                entry["trackers"] = parent._trackers_payload()
                            rows.append(entry)
                    return self.send_json(200, rows)

                if path == "/api/v2/torrents/files":
                    h = (params.get("hash", [""])[0] or "").strip().lower()
                    with parent.lock:
                        if h not in parent.torrents:
                            return self.send_bytes(404, b"Not Found", "text/plain")
                    return self.send_json(200, parent._files_payload_for(h))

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
                            "save_path": parent.save_path,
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
                        if req_rid == 0 or req_rid != parent.rid:
                            payload = {
                                "rid": parent.rid,
                                "full_update": True,
                                "torrents": {h: dict(r) for h, r in parent.torrents.items()},
                                "categories": {"tv": {"name": "tv", "savePath": parent.save_path}},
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
                        (("Set-Cookie", "SID=loopback-session; path=/"),),
                    )

                if path == "/api/v2/torrents/createCategory":
                    return self.send_bytes(200, b"", "text/plain")

                if path == "/api/v2/torrents/add":
                    fields = parse_multipart_fields(ctype, body)
                    tags_str = fields.get("tags", b"").decode("utf-8", errors="replace").strip()
                    category_str = fields.get("category", b"tv").decode("utf-8", errors="replace").strip()
                    torrent_blob = fields.get("torrents", b"")
                    now_ts = int(time.time())
                    with parent.lock:
                        parent.add_calls += 1
                        for tag in tags_str.split(","):
                            cleaned = tag.strip()
                            if cleaned.startswith("monarr-"):
                                parent.owner_tags.append(cleaned)
                        matched_rel = None
                        for rel in parent.releases.values():
                            if torrent_blob and rel["torrent_bytes"] == torrent_blob:
                                matched_rel = rel
                                break
                        if matched_rel is None:
                            matched_rel = parent.releases[parent.info_hash]
                        rel_hash = matched_rel["info_hash"]
                        rel_title = matched_rel["pack_title"]
                        rel_size = matched_rel["total_size"]
                        parent.torrents[rel_hash] = {
                            "hash": rel_hash,
                            "name": rel_title,
                            "state": "stalledUP",
                            "category": category_str,
                            "tags": tags_str,
                            "save_path": parent.save_path,
                            "content_path": f"{parent.save_path}/{rel_title}",
                            "root_path": f"{parent.save_path}/{rel_title}",
                            "size": rel_size,
                            "downloaded": rel_size,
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
                    return self.send_bytes(200, b"Ok.", "text/plain")

                if path == "/api/v2/torrents/addTags":
                    form = urllib.parse.parse_qs(body.decode("utf-8", errors="replace"))
                    hashes = form.get("hashes", [""])[0].split("|")
                    new_tags = [t.strip() for t in form.get("tags", [""])[0].split(",") if t.strip()]
                    with parent.lock:
                        for h in hashes:
                            row = parent.torrents.get(h.strip().lower())
                            if row is not None:
                                cur = [t.strip() for t in row["tags"].split(",") if t.strip()]
                                for nt in new_tags:
                                    if nt not in cur:
                                        cur.append(nt)
                                row["tags"] = ", ".join(cur)
                        parent.rid += 1
                    return self.send_bytes(200, b"", "text/plain")

                return self.send_bytes(404, b"Not Found", "text/plain")

        self._server = http.server.ThreadingHTTPServer((vab.HOST, 0), Handler)
        self.port = self._server.server_address[1]
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def _files_payload_for(self, info_hash: str | None = None) -> list[dict[str, Any]]:
        if len(inspect.signature(self._files_payload).parameters) == 0:
            return self._files_payload()
        return self._files_payload(info_hash)

    def _files_payload(self, info_hash: str | None = None) -> list[dict[str, Any]]:
        key = (info_hash or self.info_hash).lower()
        with self.lock:
            rel = self.releases[key]
            pack_title = rel["pack_title"]
            entries = list(rel["file_entries"])
        return [
            {
                "index": idx,
                "name": f"{pack_title}/{name}",
                "size": size,
                "progress": 1.0,
                "priority": 1,
            }
            for idx, (name, size) in enumerate(entries)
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

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=5)
            self._thread = None


def write_test_config(
    cfg_path: Path,
    *,
    data_dir: Path,
    db_path: Path,
    source_dir: Path,
    archive_root: Path,
    tv_root: Path,
    movie_root: Path,
    music_root: Path,
    book_root: Path,
    usenet_dir: Path,
    staging_dir: Path,
    web_port: int,
    fixture_port: int,
    auth_token: str,
    worker_dir: Path | None = None,
) -> None:
    worker_line = f"worker_dir = {json.dumps(str(worker_dir))}\n" if worker_dir is not None else ""
    cfg_text = f"""[general]
instance_name = "torrent-archive-verify"
data_dir = {json.dumps(str(data_dir))}
db_path = {json.dumps(str(db_path))}
shutdown_timeout_secs = 5
log_level = "info"
log_json = false
lock_runtime_mutations = false

[modules]
indexers = true
bt_external = true
usenet = false
media_tv = true
media_movies = false
media_subtitles = false
media_feeds = false
music_catalog = false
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
web = true
mcp = false

[globe]
auto_detect_wan_home = false

[web]
bind_addr = "{vab.HOST}:{web_port}"
auth_token = {json.dumps(auth_token)}
auth_bypass_local_lan = false
enable_ui = false
enable_mcp_http = false
enable_sonarr_compat = true
enable_radarr_compat = false
enable_torznab_proxy = false
enable_seerr_compat = false
enable_requests_portal = false

[clients]
default_backend = "qbittorrent"
sync_interval_secs = 1
auto_reannounce_unregistered = false
enable_delta_sync = true

[clients.qbittorrent]
id = "origin"
url = "http://{vab.HOST}:{fixture_port}"
username = ""
password = ""
read_only = false
tuner_enabled = false

[storage]
download_roots = [{json.dumps(str(source_dir))}, {json.dumps(str(archive_root))}]
media_roots = [{json.dumps(str(tv_root))}]
staging_dir = {json.dumps(str(staging_dir))}
import_mode = "copy"

[media]
tv_root = {json.dumps(str(tv_root))}
movie_root = {json.dumps(str(movie_root))}
music_root = {json.dumps(str(music_root))}
book_root = {json.dumps(str(book_root))}
tv_download_category = "tv"
tv_torrent_instance = "origin"
torrent_archive_root = {json.dumps(str(archive_root))}
auto_import_on_complete = true
tv_automation_enabled = false
movie_automation_enabled = false
metadata_backfill_enabled = false

[usenet]
download_dir = {json.dumps(str(usenet_dir))}

[usenet.processing]
enabled = true
repair = false
encrypted_zip = false
archive_bin = "monarr-archive"
{worker_line}

[[indexers]]
id = "fixture"
name = "Loopback Torznab"
kind = "torznab"
url = "http://{vab.HOST}:{fixture_port}/api"
ignore_env_proxy = true
"""
    cfg_path.write_text(cfg_text, encoding="utf-8")
    os.chmod(cfg_path, 0o600)


def snapshot_file(path: Path) -> tuple[bytes, str, int, int]:
    st = os.stat(path)
    return path.read_bytes(), vab.sha256_file(path), st.st_dev, st.st_ino


def snapshot_file_with_links(path: Path) -> tuple[bytes, str, int, int, int]:
    st = os.stat(path, follow_symlinks=False)
    return path.read_bytes(), vab.sha256_file(path), st.st_dev, st.st_ino, st.st_nlink


def assert_snapshot_with_links_unchanged(
    path: Path, snap: tuple[bytes, str, int, int, int]
) -> None:
    exp_bytes, exp_sha, exp_dev, exp_ino, exp_nlink = snap
    vis.assert_source_unchanged(path, exp_bytes, exp_sha, exp_dev, exp_ino)
    st = os.stat(path, follow_symlinks=False)
    assert st.st_nlink == exp_nlink, f"hardlink count changed for {path.name}"


def snapshot_dir_tree(root: Path) -> dict[str, tuple[str, int, int, int, int]]:
    snap: dict[str, tuple[str, int, int, int, int]] = {}
    for p in vri.list_files_under(root):
        st = os.stat(p, follow_symlinks=False)
        snap[str(p.relative_to(root))] = (
            vab.sha256_file(p),
            st.st_dev,
            st.st_ino,
            st.st_nlink,
            st.st_mtime_ns,
        )
    return snap


def run_self_tests() -> None:
    """Offline stdlib self-checks for archive builders, snapshots, and worker_dir validation."""
    with tempfile.TemporaryDirectory(prefix="monarr-p09b-ta-selftest-") as raw_tmp:
        root = Path(raw_tmp).resolve()
        os.chmod(root, 0o700)

        e1 = make_synthetic_mkv("selftest-e1", 1024)
        e2 = make_synthetic_mkv("selftest-e2", 1536)
        p1, p2 = build_split_stored_zip([(E1_NAME, e1), (E2_NAME, e2)])
        assert p1 and p2 and p1 + p2 == build_stored_zip_entries([(E1_NAME, e1), (E2_NAME, e2)])

        t_bytes, t_hash = build_pack_torrent(PACK_TITLE, [(PART1_NAME, p1), (PART2_NAME, p2)])
        assert len(t_hash) == 40 and b"piece length" in t_bytes

        hostile_zip = build_stored_zip_entries(
            [("../escape.mkv", b"evil"), ("inner.zip", build_stored_zip_entries([(E1_NAME, e1)]))]
        )
        with zipfile.ZipFile(io.BytesIO(hostile_zip), "r") as zf:
            assert set(zf.namelist()) == {"../escape.mkv", "inner.zip"}

        sample = root / "sample.bin"
        sample.write_bytes(b"source-bytes")
        os.chmod(sample, 0o600)
        snap4 = snapshot_file(sample)
        assert len(snap4) == 4
        snap5 = snapshot_file_with_links(sample)
        assert len(snap5) == 5 and snap5[4] == 1
        assert_snapshot_with_links_unchanged(sample, snap5)

        hardlink = root / "sample.hardlink"
        os.link(sample, hardlink)
        try:
            assert_snapshot_with_links_unchanged(sample, snap5)
        except AssertionError:
            pass
        else:
            raise AssertionError("assert_snapshot_with_links_unchanged must detect hardlink increase")
        hardlink.unlink()

        tree_dir = root / "tree"
        tree_dir.mkdir(mode=0o700)
        (tree_dir / "a.txt").write_bytes(b"aaa")
        t1 = snapshot_dir_tree(tree_dir)
        assert t1 == snapshot_dir_tree(tree_dir)
        (tree_dir / "b.txt").write_bytes(b"bbb")
        assert snapshot_dir_tree(tree_dir) != t1

        cfg_path = root / "monarr.toml"
        wdir = root / "worker"
        wdir.mkdir(mode=0o700)
        os.chmod(wdir, 0o700)
        write_test_config(
            cfg_path,
            data_dir=root / "data",
            db_path=root / "monarr.db",
            source_dir=root / "source",
            archive_root=root / "archive",
            tv_root=root / "tv",
            movie_root=root / "movies",
            music_root=root / "music",
            book_root=root / "books",
            usenet_dir=root / "usenet",
            staging_dir=root / "staging",
            web_port=18080,
            fixture_port=18081,
            auth_token="tok",
            worker_dir=wdir,
        )
        cfg_txt = cfg_path.read_text(encoding="utf-8")
        assert f'worker_dir = "{wdir}"' in cfg_txt

        # Reject missing worker.sock and permissive worker_dir permissions.
        try:
            resolve_worker_dir(None, str(wdir))
        except RuntimeError:
            pass
        else:
            raise AssertionError("resolve_worker_dir must reject worker_dir without worker.sock")
        os.chmod(wdir, 0o755)
        try:
            _validate_private_worker_dir(wdir)
        except RuntimeError:
            pass
        else:
            raise AssertionError("_validate_private_worker_dir must reject 0755 dir")
        os.chmod(wdir, 0o700)


def run_trial(binary: str, *, worker_dir_arg: str | None = None) -> None:
    step = "setup"
    os.umask(0o077)
    auth_token = secrets.token_hex(32)

    with tempfile.TemporaryDirectory(prefix="monarr-p09b-") as raw_tmp:
        root = Path(raw_tmp).resolve()
        os.chmod(root, 0o700)

        tmp_dir = root / "tmp"
        home_dir = root / "home"
        data_dir = root / "data"
        source_dir = root / "source"
        archive_root = root / "archive"
        tv_root = root / "tv"
        movie_root = root / "movies"
        music_root = root / "music"
        book_root = root / "books"
        usenet_dir = root / "usenet"
        staging_dir = root / "staging"

        for folder in (
            tmp_dir,
            home_dir,
            data_dir,
            source_dir,
            archive_root,
            tv_root,
            movie_root,
            music_root,
            book_root,
            usenet_dir,
            staging_dir,
        ):
            folder.mkdir(mode=0o700, exist_ok=True)
            os.chmod(folder, 0o700)

        db_path = data_dir / "monarr.db"
        cfg_path = root / "monarr.toml"

        e1_bytes = make_synthetic_mkv("night-ferry-s01e01", 4096)
        e2_bytes = make_synthetic_mkv("night-ferry-s01e02", 4608)
        part1_bytes, part2_bytes = build_split_stored_zip(
            [(E1_NAME, e1_bytes), (E2_NAME, e2_bytes)]
        )
        neighbor_bytes = make_synthetic_mkv("unrelated-neighbor-s01e03", 2048)
        sibling_archive_bytes = build_stored_zip_entries(
            [("Sibling.Other.S01E03.1080p.WEB-DL.mkv", make_synthetic_mkv("sibling-other-e3", 2048))]
        )

        pack_dir = source_dir / PACK_TITLE
        pack_dir.mkdir(mode=0o700, exist_ok=True)
        os.chmod(pack_dir, 0o700)

        part1_path = pack_dir / PART1_NAME
        part2_path = pack_dir / PART2_NAME
        neighbor_path = pack_dir / NEIGHBOR_NAME
        sibling_archive_path = pack_dir / SIBLING_ARCHIVE_NAME
        for path, payload in (
            (part1_path, part1_bytes),
            (part2_path, part2_bytes),
            (neighbor_path, neighbor_bytes),
            (sibling_archive_path, sibling_archive_bytes),
        ):
            path.write_bytes(payload)
            os.chmod(path, 0o600)

        seed_snapshots = {
            part1_path: snapshot_file_with_links(part1_path),
            part2_path: snapshot_file_with_links(part2_path),
            neighbor_path: snapshot_file_with_links(neighbor_path),
            sibling_archive_path: snapshot_file_with_links(sibling_archive_path),
        }

        hostile_zip_bytes = build_stored_zip_entries(
            [
                ("../escape.mkv", make_synthetic_mkv("hostile-escape", 1024)),
                ("inner.zip", build_stored_zip_entries([(E1_NAME, e1_bytes)])),
            ]
        )
        hostile_dir = source_dir / HOSTILE_TITLE
        hostile_dir.mkdir(mode=0o700, exist_ok=True)
        os.chmod(hostile_dir, 0o700)
        hostile_zip_path = hostile_dir / HOSTILE_ZIP_NAME
        hostile_zip_path.write_bytes(hostile_zip_bytes)
        os.chmod(hostile_zip_path, 0o600)
        hostile_snap = snapshot_file_with_links(hostile_zip_path)
        hostile_torrent_bytes, hostile_info_hash = build_pack_torrent(
            HOSTILE_TITLE, [(HOSTILE_ZIP_NAME, hostile_zip_bytes)]
        )

        torrent_bytes, info_hash = build_pack_torrent(
            PACK_TITLE, [(PART1_NAME, part1_bytes), (PART2_NAME, part2_bytes)]
        )

        fixture = LoopbackQbitTorznabFixture(
            pack_title=PACK_TITLE,
            torrent_bytes=torrent_bytes,
            info_hash=info_hash,
            save_path=source_dir,
            file_entries=[(PART1_NAME, len(part1_bytes)), (PART2_NAME, len(part2_bytes))],
        )
        fixture.start()
        web_port = vab.free_loopback_port()
        env = vab.private_env(tmp_dir, home_dir)
        secrets_and_paths = [auth_token, str(home_dir), str(db_path), str(cfg_path)]

        worker_dir, worker_daemon = resolve_worker_dir(
            binary, worker_dir_arg, env=env, cwd=root
        )

        write_test_config(
            cfg_path,
            data_dir=data_dir,
            db_path=db_path,
            source_dir=source_dir,
            archive_root=archive_root,
            tv_root=tv_root,
            movie_root=movie_root,
            music_root=music_root,
            book_root=book_root,
            usenet_dir=usenet_dir,
            staging_dir=staging_dir,
            web_port=web_port,
            fixture_port=fixture.port,
            auth_token=auth_token,
            worker_dir=worker_dir,
        )

        daemon = vis.MonarrDaemon(binary, cfg_path, env, root, web_port)
        try:
            step = "boot_initial"
            daemon.start()

            step = "create_tv_library"
            tv_item = vri.local_api_json(
                web_port,
                "POST",
                "/api/v1/library",
                auth_token,
                secrets_and_paths,
                payload={
                    "kind": "tv",
                    "title": "Night Ferry",
                    "year": 2024,
                    "monitored": True,
                    "root_path": str(tv_root),
                    "quality_profile": "hd-bluray-web",
                },
                expected=(200, 201),
            )
            tv_id = tv_item["id"]
            for ep in (1, 2):
                vri.local_api_json(
                    web_port,
                    "POST",
                    f"/api/v1/library/{tv_id}/nodes",
                    auth_token,
                    secrets_and_paths,
                    payload={
                        "id": f"episode-{ep}",
                        "title": f"Episode {ep}",
                        "node_kind": "episode",
                        "index_number": 1,
                        "secondary_index": ep,
                        "monitored": True,
                        "air_or_release_at": "2024-01-01T00:00:00Z",
                    },
                    expected=(200, 201),
                )

            step = "torznab_search_and_grab"
            search = vri.local_api_json(
                web_port,
                "POST",
                f"/api/v1/library/{tv_id}/interactive-search",
                auth_token,
                secrets_and_paths,
                payload={"user_invoked": True, "include_youtube": False, "season": 1},
                expected=(200,),
            )
            assert not (search.get("errors") or []), (
                f"{step}: interactive-search returned errors"
            )
            matches = [
                r
                for r in (search.get("results") or [])
                if (r.get("candidate") or {}).get("title") == PACK_TITLE
            ]
            assert len(matches) == 1 and matches[0].get("approved") is True, (
                f"{step}: expected 1 approved candidate, got {len(matches)}"
            )
            row = matches[0]
            assert row.get("title_matched") is True, f"{step}: candidate title_matched must be True"
            assert (row.get("candidate") or {}).get("protocol") == "torrent", (
                f"{step}: unexpected candidate protocol"
            )
            policy_revision = row.get("policy_revision") or ""
            assert len(policy_revision) == 64 and all(
                ch in "0123456789abcdef" for ch in policy_revision
            ), f"{step}: invalid policy_revision"
            cf_score = row.get("custom_format_score")
            assert isinstance(cf_score, int), f"{step}: missing integer custom_format_score"
            assert (row.get("quality") or {}).get("quality") == "webdl1080p", (
                f"{step}: unexpected candidate quality"
            )
            assert set(row.get("target_node_ids") or []) == {"episode-1", "episode-2"}, (
                f"{step}: unexpected target_node_ids"
            )

            for bad_rev, expected_code in (("0" * 64, 403), (None, 400)):
                vri.local_api_json(
                    web_port,
                    "POST",
                    f"/api/v1/library/{tv_id}/grab",
                    auth_token,
                    secrets_and_paths,
                    payload={
                        "candidate": row["candidate"],
                        "node_ids": row["target_node_ids"],
                        "policy_revision": bad_rev,
                        "instance_id": "origin",
                        "force": True,
                    },
                    expected=(expected_code,),
                )
            assert fixture.add_calls == 0 and not fixture.owner_tags, (
                f"{step}: invalid policy_revision grab must not dispatch to client"
            )

            grab = vri.local_api_json(
                web_port,
                "POST",
                f"/api/v1/library/{tv_id}/grab",
                auth_token,
                secrets_and_paths,
                payload={
                    "candidate": row["candidate"],
                    "node_ids": row["target_node_ids"],
                    "policy_revision": policy_revision,
                    "instance_id": "origin",
                },
                expected=(200, 201, 202),
            )
            assert (grab.get("info_hash") or "").lower() == info_hash, (
                f"{step}: grab info_hash mismatch"
            )
            attempt = grab.get("attempt") or {}
            assert attempt.get("instance_id") == "origin", (
                f"{step}: grab attempt instance_id mismatch"
            )
            job_id = attempt.get("job_id")
            assert isinstance(job_id, str) and job_id, f"{step}: missing grab attempt job_id"
            assert fixture.add_calls == 1 and len(fixture.owner_tags) == 1, (
                f"{step}: expected 1 torrents/add with owner tag, got adds={fixture.add_calls} tags={len(fixture.owner_tags)}"
            )
            owner_tag = fixture.owner_tags[0]
            assert owner_tag == f"monarr-{job_id}", f"{step}: owner tag mismatch"

            step = "wait_archive_extract_and_import"
            e1_sha = hashlib.sha256(e1_bytes).hexdigest()
            e2_sha = hashlib.sha256(e2_bytes).hexdigest()
            expected_node_shas = {"episode-1": e1_sha, "episode-2": e2_sha}

            def assert_tv_provenance(prov_obj: dict[str, Any], label: str) -> dict[str, str]:
                item_obj = prov_obj.get("item") or {}
                assert item_obj.get("id") == tv_id and item_obj.get("status") == "available", (
                    f"{label}: expected TV item available, got status={item_obj.get('status')!r}"
                )
                nodes_list = prov_obj.get("nodes") or []
                node_statuses = {
                    n.get("id"): n.get("status")
                    for n in nodes_list
                    if isinstance(n, dict)
                }
                assert node_statuses == {"episode-1": "available", "episode-2": "available"}, (
                    f"{label}: unexpected node statuses {node_statuses!r}"
                )
                files_list = prov_obj.get("files") or []
                assert len(files_list) == 2, f"{label}: expected 2 provenance files, got {len(files_list)}"
                files_by_id: dict[str, dict[str, Any]] = {}
                for fobj in files_list:
                    fid = fobj.get("media_file_id")
                    assert isinstance(fid, str) and fid, f"{label}: missing media_file_id"
                    assert (fobj.get("source_info_hash") or "").lower() == info_hash, (
                        f"{label}: provenance file source_info_hash mismatch"
                    )
                    files_by_id[fid] = fobj
                assert len(files_by_id) == 2, f"{label}: duplicate media_file_id in provenance"
                bindings_list = prov_obj.get("file_bindings") or []
                node_to_fid: dict[str, str] = {}
                for bobj in bindings_list:
                    if not isinstance(bobj, dict):
                        continue
                    if (bobj.get("info_hash") or "").lower() != info_hash:
                        continue
                    assert bobj.get("catalog_item_id") == tv_id, (
                        f"{label}: file_binding catalog_item_id mismatch"
                    )
                    assert bobj.get("imported_at") is not None, (
                        f"{label}: file_binding missing imported_at"
                    )
                    nid = bobj.get("catalog_node_id")
                    fid = bobj.get("media_file_id")
                    assert nid in expected_node_shas and fid in files_by_id, (
                        f"{label}: invalid file_binding node/file mapping"
                    )
                    node_to_fid[nid] = fid
                assert set(node_to_fid) == {"episode-1", "episode-2"} and len(set(node_to_fid.values())) == 2, (
                    f"{label}: incomplete E01/E02 provenance node mapping"
                )
                for nid, exp_sha in expected_node_shas.items():
                    fpath = Path(files_by_id[node_to_fid[nid]]["path"])
                    assert fpath.is_file() and vab.sha256_file(fpath) == exp_sha, (
                        f"{label}: {nid} digest mismatch via provenance"
                    )
                return node_to_fid

            def imported_ready() -> dict[str, Any] | None:
                prov_obj = vri.local_api_json(
                    web_port,
                    "GET",
                    f"/api/v1/library/{tv_id}/provenance",
                    auth_token,
                    secrets_and_paths,
                    expected=(200,),
                )
                item_obj = prov_obj.get("item") or {}
                node_statuses = {
                    n.get("id"): n.get("status")
                    for n in (prov_obj.get("nodes") or [])
                    if isinstance(n, dict)
                }
                files_list = prov_obj.get("files") or []
                file_ids = {
                    f.get("media_file_id")
                    for f in files_list
                    if isinstance(f, dict) and f.get("media_file_id")
                }
                bound_nodes = {
                    b.get("catalog_node_id"): b.get("media_file_id")
                    for b in (prov_obj.get("file_bindings") or [])
                    if isinstance(b, dict)
                    and (b.get("info_hash") or "").lower() == info_hash
                    and b.get("imported_at") is not None
                    and b.get("catalog_node_id") in expected_node_shas
                    and b.get("media_file_id") in file_ids
                }
                if (
                    item_obj.get("status") == "available"
                    and node_statuses == {"episode-1": "available", "episode-2": "available"}
                    and len(files_list) == 2
                    and len(file_ids) == 2
                    and len(bound_nodes) == 2
                    and len(set(bound_nodes.values())) == 2
                ):
                    return prov_obj
                return None

            prov = vab.wait_for(imported_ready, timeout=30.0)
            node_to_file_before = assert_tv_provenance(prov, step)
            vri.assert_library_statuses(
                web_port, auth_token, secrets_and_paths, {tv_id: "available"}, step
            )
            nodes_resp = vri.local_api_json(
                web_port,
                "GET",
                f"/api/v1/library/{tv_id}/nodes",
                auth_token,
                secrets_and_paths,
                expected=(200,),
            )
            assert isinstance(nodes_resp, list) and {
                n.get("id"): n.get("status") for n in nodes_resp if isinstance(n, dict)
            } == {"episode-1": "available", "episode-2": "available"}, (
                f"{step}: unexpected /nodes status"
            )

            step = "verify_imported_and_seed_integrity"
            tv_files = vri.list_files_under(tv_root)
            assert len(tv_files) == 2, f"{step}: expected 2 imported files, got {len(tv_files)}"
            tv_by_sha = {vab.sha256_file(p): p for p in tv_files}
            assert set(tv_by_sha) == {e1_sha, e2_sha}, (
                f"{step}: imported SHA-256 mismatch"
            )
            assert not any(NEIGHBOR_NAME in str(p) for p in tv_files), (
                f"{step}: unrelated neighbor unexpectedly imported"
            )
            assert not any(NEIGHBOR_NAME in str(p) for p in vri.list_files_under(archive_root)), (
                f"{step}: unrelated neighbor unexpectedly extracted"
            )
            assert not any("Sibling.Other" in str(p) for p in tv_files), (
                f"{step}: sibling archive unexpectedly imported"
            )
            assert not any(
                "Sibling.Other" in str(p) for p in vri.list_files_under(archive_root)
            ), f"{step}: sibling archive unexpectedly extracted"

            for path, snap in seed_snapshots.items():
                assert_snapshot_with_links_unchanged(path, snap)

            archive_snap_before = snapshot_dir_tree(archive_root)

            with fixture.lock:
                live_tags = fixture.torrents[info_hash]["tags"]
            assert owner_tag in live_tags, f"{step}: owner tag missing from client inventory"

            imported_before = {
                str(p): (vab.sha256_file(p), os.stat(p).st_dev, os.stat(p).st_ino)
                for p in tv_files
            }
            prov_ids_before = sorted(f.get("media_file_id") for f in prov["files"])

            def assert_sqlite_tv_state(
                label: str,
                allow_hostile_hash: str | None = None,
                hostile_tv_id: str | None = None,
                require_recovery_attempt: bool = False,
                expected_hold_code: str | None = None,
                expected_hold_reason: str | None = None,
            ) -> tuple[str, int, int, str | None, int, int, dict[str, Any]] | None:
                assert vab.query_sqlite_ro(
                    db_path, "SELECT status FROM catalog_items WHERE id=?", (tv_id,)
                ) == [("available",)], f"{label}: catalog_items status mismatch"
                assert vab.query_sqlite_ro(
                    db_path,
                    "SELECT id, status FROM catalog_nodes WHERE catalog_item_id=? ORDER BY id",
                    (tv_id,),
                ) == [("episode-1", "available"), ("episode-2", "available")], (
                    f"{label}: catalog_nodes status mismatch"
                )
                assert vab.query_sqlite_ro(
                    db_path, "SELECT COUNT(*) FROM media_files"
                ) == [(2,)], f"{label}: expected 2 total media_files"
                mf_rows = vab.query_sqlite_ro(
                    db_path,
                    "SELECT id, path, catalog_item_id, lower(coalesce(source_info_hash, '')), superseded "
                    "FROM media_files WHERE superseded=0 ORDER BY path",
                )
                assert len(mf_rows) == 2, f"{label}: expected 2 active media_files"
                assert sorted(r[0] for r in mf_rows) == prov_ids_before, (
                    f"{label}: active media_files IDs mismatch provenance"
                )
                for _, _, cid, src_hash, sup in mf_rows:
                    assert cid == tv_id and src_hash == info_hash and sup == 0, (
                        f"{label}: media_files metadata mismatch"
                    )
                detail_rows = vab.query_sqlite_ro(
                    db_path,
                    "SELECT f.id, f.path, d.node_ids_json FROM media_files f "
                    "JOIN media_file_details d ON d.media_file_id=f.id "
                    "WHERE f.superseded=0 ORDER BY f.path",
                )
                assert len(detail_rows) == 2, f"{label}: expected 2 media_file_details rows"
                sql_node_to_fid: dict[str, str] = {}
                for fid, fpath_str, node_ids_json in detail_rows:
                    nids = json.loads(node_ids_json)
                    assert len(nids) == 1 and nids[0] in expected_node_shas, (
                        f"{label}: unexpected node_ids_json"
                    )
                    nid = nids[0]
                    assert vab.sha256_file(Path(fpath_str)) == expected_node_shas[nid], (
                        f"{label}: SQL file digest mismatch for {nid}"
                    )
                    sql_node_to_fid[nid] = fid
                assert sql_node_to_fid == node_to_file_before, (
                    f"{label}: SQL media_file_details node mapping mismatch provenance"
                )
                tfb_rows = vab.query_sqlite_ro(
                    db_path,
                    "SELECT catalog_node_id, media_file_id FROM transfer_file_bindings "
                    "WHERE lower(info_hash)=? ORDER BY file_index",
                    (info_hash,),
                )
                assert len(tfb_rows) == 2 and dict(tfb_rows) == node_to_file_before, (
                    f"{label}: transfer_file_bindings node mapping mismatch"
                )
                attempt_rows = vab.query_sqlite_ro(
                    db_path,
                    "SELECT job_id, driver, instance_id, lower(info_hash), remote_id, generation, "
                    "explicit_owner, accepted_at, ended_at FROM torrent_attempts WHERE lower(info_hash)=?",
                    (info_hash,),
                )
                assert len(attempt_rows) == 1, f"{label}: expected 1 torrent_attempts row"
                db_job_id, drv, inst, db_hash, remote_id, gen, exp_owner, acc_at, end_at = attempt_rows[0]
                assert (
                    db_job_id == job_id
                    and drv == "qbittorrent"
                    and inst == "origin"
                    and db_hash == info_hash
                    and isinstance(remote_id, str)
                    and remote_id.lower() == info_hash
                    and gen == 1
                    and exp_owner == 1
                    and acc_at is not None
                    and end_at is None
                ), f"{label}: torrent_attempts owner/acceptance mismatch"
                binding_rows = vab.query_sqlite_ro(
                    db_path,
                    "SELECT grab_score, grab_cf_score, grab_explanation_json, state, attempt_id "
                    "FROM transfer_bindings WHERE id=? AND lower(info_hash)=? "
                    "AND indexer_id='fixture' AND catalog_item_id=? AND release_title=?",
                    (job_id, info_hash, tv_id, PACK_TITLE),
                )
                assert len(binding_rows) == 1, f"{label}: expected 1 transfer_bindings row"
                grab_score, grab_cf_score, expl_json, state, attempt_id = binding_rows[0]
                assert state == "seeding" and attempt_id == job_id, (
                    f"{label}: transfer_bindings state/attempt_id mismatch"
                )
                decision = json.loads(expl_json)
                assert decision.get("policy_revision") == policy_revision, (
                    f"{label}: transfer_bindings policy_revision mismatch"
                )
                assert decision.get("profile") == "hd-bluray-web", (
                    f"{label}: transfer_bindings profile mismatch"
                )
                assert decision.get("accepted") is True, (
                    f"{label}: transfer_bindings decision not accepted"
                )
                assert decision.get("custom_format_score") == grab_cf_score == cf_score, (
                    f"{label}: transfer_bindings custom_format_score mismatch"
                )
                assert decision.get("total_score") == grab_score == (
                    decision.get("base_quality_score", 0) + grab_cf_score
                ), f"{label}: transfer_bindings total_score mismatch"
                assert vab.query_sqlite_ro(
                    db_path,
                    "SELECT score FROM grab_history WHERE lower(info_hash)=? AND catalog_item_id=? "
                    "AND release_title=? AND indexer_id='fixture' AND outcome='snatched'",
                    (info_hash, tv_id, PACK_TITLE),
                ) == [(grab_score,)], f"{label}: grab_history score mismatch"
                if allow_hostile_hash is None:
                    assert vab.query_sqlite_ro(db_path, "SELECT 1 FROM transfer_recovery") == [], (
                        f"{label}: transfer_recovery should be empty"
                    )
                    return None
                assert (
                    vab.query_sqlite_ro(
                        db_path,
                        "SELECT 1 FROM transfer_recovery WHERE lower(info_hash) != ?",
                        (allow_hostile_hash.lower(),),
                    )
                    == []
                ), f"{label}: unexpected non-hostile transfer_recovery rows"
                hostile_rec = vab.query_sqlite_ro(
                    db_path,
                    "SELECT kind, revision, failures, last_outcome, due_ms, lease_until_ms "
                    "FROM transfer_recovery WHERE lower(info_hash) = ?",
                    (allow_hostile_hash.lower(),),
                )
                assert len(hostile_rec) == 1, (
                    f"{label}: expected 1 hostile transfer_recovery hold row, got {hostile_rec!r}"
                )
                h_kind, h_rev, h_failures, h_outcome, h_due_ms, h_lease_ms = hostile_rec[0]
                assert h_kind == "import", f"{label}: unexpected hostile recovery kind {h_kind!r}"
                assert isinstance(h_rev, int) and isinstance(h_failures, int), (
                    f"{label}: malformed revision/failures ({h_rev!r}, {h_failures!r})"
                )
                if require_recovery_attempt:
                    assert h_rev >= 1, (
                        f"{label}: expected hostile transfer_recovery claim revision>=1, "
                        f"got {h_rev!r} (failures={h_failures!r}, outcome={h_outcome!r})"
                    )
                    assert h_outcome == "check_files", (
                        f"{label}: expected definitive blocked last_outcome='check_files' "
                        f"(never 'waiting'), got {h_outcome!r}"
                    )
                    assert h_failures >= 1, (
                        f"{label}: expected hostile failures>=1, got {h_failures!r}"
                    )
                    assert isinstance(h_due_ms, int) and h_due_ms > 0 and h_lease_ms == 0, (
                        f"{label}: unexpected hostile recovery due/lease ({h_due_ms}, {h_lease_ms})"
                    )
                hostile_bindings = vab.query_sqlite_ro(
                    db_path,
                    "SELECT id, state FROM transfer_bindings WHERE lower(info_hash) = ?",
                    (allow_hostile_hash.lower(),),
                )
                assert len(hostile_bindings) == 1 and hostile_bindings[0][1] not in (
                    "imported",
                    "seeding",
                ), f"{label}: unexpected hostile transfer_bindings state {hostile_bindings!r}"
                hostile_binding_id = hostile_bindings[0][0]
                hold_rows = vab.query_sqlite_ro(
                    db_path,
                    "SELECT value_json FROM kv_settings WHERE key = ?",
                    (f"transfer.hold.v1.{hostile_binding_id}",),
                )
                assert len(hold_rows) == 1, (
                    f"{label}: missing durable transfer hold in kv_settings for {hostile_binding_id!r}"
                )
                hold_doc = json.loads(hold_rows[0][0])
                assert isinstance(hold_doc, dict), f"{label}: malformed durable hold payload"
                h_code = hold_doc.get("code")
                h_reason = hold_doc.get("reason")
                h_fp = hold_doc.get("source_fingerprint")
                h_rec_ms = hold_doc.get("recorded_at_ms")
                h_attempts = hold_doc.get("attempts")
                assert isinstance(h_code, str) and bool(h_code.strip()), (
                    f"{label}: empty durable hold code {h_code!r}"
                )
                assert isinstance(h_reason, str) and bool(h_reason.strip()), (
                    f"{label}: empty durable hold reason {h_reason!r}"
                )
                vab.assert_no_leaks(
                    h_reason.encode("utf-8"),
                    secrets_and_paths
                    + [str(root), str(source_dir), str(archive_root), str(staging_dir)],
                )
                assert (
                    isinstance(h_fp, str)
                    and len(h_fp) == 64
                    and all(c in "0123456789abcdef" for c in h_fp)
                ), f"{label}: invalid durable hold source_fingerprint {h_fp!r}"
                assert isinstance(h_rec_ms, int) and h_rec_ms > 0, (
                    f"{label}: invalid durable hold recorded_at_ms {h_rec_ms!r}"
                )
                assert isinstance(h_attempts, int) and h_attempts >= 1, (
                    f"{label}: invalid durable hold attempts {h_attempts!r}"
                )
                if expected_hold_code is not None:
                    assert h_code == expected_hold_code, (
                        f"{label}: durable hold code mismatch ({h_code!r} != {expected_hold_code!r})"
                    )
                if expected_hold_reason is not None:
                    assert h_reason == expected_hold_reason, (
                        f"{label}: durable hold reason mismatch"
                    )
                if hostile_tv_id is not None:
                    assert (
                        vab.query_sqlite_ro(
                            db_path,
                            "SELECT COUNT(*) FROM media_files WHERE catalog_item_id = ?",
                            (hostile_tv_id,),
                        )
                        == [(0,)]
                    ), f"{label}: hostile archive must produce 0 media_files"
                    hostile_nodes = vab.query_sqlite_ro(
                        db_path,
                        "SELECT id, status FROM catalog_nodes WHERE catalog_item_id = ? ORDER BY id",
                        (hostile_tv_id,),
                    )
                    assert (
                        len(hostile_nodes) == 1
                        and hostile_nodes[0][0] == "hostile-ep-1"
                        and hostile_nodes[0][1] in ("wanted", "missing", "snatched")
                    ), f"{label}: hostile-ep-1 must remain unimported, got {hostile_nodes!r}"
                return (h_kind, h_rev, h_failures, h_outcome, h_due_ms, h_lease_ms, hold_doc)

            step = "stop_and_check_sqlite_before_restart"
            daemon.stop()
            assert_sqlite_tv_state(step)

            step = "restart_and_verify_idempotency"
            daemon.start()

            def transfer_ready() -> list[dict[str, Any]] | None:
                rows = (
                    vri.local_api_json(
                        web_port,
                        "GET",
                        "/api/v1/transfers",
                        auth_token,
                        secrets_and_paths,
                        expected=(200,),
                    ).get("transfers")
                    or []
                )
                matched = [
                    r
                    for r in rows
                    if isinstance(r, dict)
                    and r.get("instance_id") == "origin"
                    and (r.get("info_hash") or "").lower() == info_hash
                ]
                return matched if len(matched) == 1 else None

            vab.wait_for(transfer_ready, timeout=20.0)
            time.sleep(2.0)

            prov_after = vri.local_api_json(
                web_port,
                "GET",
                f"/api/v1/library/{tv_id}/provenance",
                auth_token,
                secrets_and_paths,
                expected=(200,),
            )
            node_to_file_after = assert_tv_provenance(prov_after, step)
            assert node_to_file_after == node_to_file_before, (
                f"{step}: E01/E02 media_file_id mapping changed after restart"
            )
            assert sorted(f.get("media_file_id") for f in (prov_after.get("files") or [])) == prov_ids_before, (
                f"{step}: media_file_id set changed after restart"
            )
            vri.assert_library_statuses(
                web_port, auth_token, secrets_and_paths, {tv_id: "available"}, step
            )
            nodes_after = vri.local_api_json(
                web_port,
                "GET",
                f"/api/v1/library/{tv_id}/nodes",
                auth_token,
                secrets_and_paths,
                expected=(200,),
            )
            assert isinstance(nodes_after, list) and {
                n.get("id"): n.get("status") for n in nodes_after if isinstance(n, dict)
            } == {"episode-1": "available", "episode-2": "available"}, (
                f"{step}: unexpected /nodes status after restart"
            )
            tv_files_after = vri.list_files_under(tv_root)
            imported_after = {
                str(p): (vab.sha256_file(p), os.stat(p).st_dev, os.stat(p).st_ino)
                for p in tv_files_after
            }
            assert imported_after == imported_before, (
                f"{step}: imported TV files changed after restart"
            )
            assert snapshot_dir_tree(archive_root) == archive_snap_before, (
                f"{step}: archive_root changed after restart (unexpected re-extraction)"
            )
            for path, snap in seed_snapshots.items():
                assert_snapshot_with_links_unchanged(path, snap)

            step = "hostile_traversal_and_nested_hold"
            fixture.add_release(
                pack_title=HOSTILE_TITLE,
                torrent_bytes=hostile_torrent_bytes,
                info_hash=hostile_info_hash,
                file_entries=[(HOSTILE_ZIP_NAME, len(hostile_zip_bytes))],
                guid="p09b-hostile-1",
            )
            hostile_tv = vri.local_api_json(
                web_port,
                "POST",
                "/api/v1/library",
                auth_token,
                secrets_and_paths,
                payload={
                    "kind": "tv",
                    "title": "Hostile Nested",
                    "year": 2024,
                    "monitored": True,
                    "root_path": str(tv_root),
                    "quality_profile": "hd-bluray-web",
                },
                expected=(200, 201),
            )
            hostile_tv_id = hostile_tv["id"]
            vri.local_api_json(
                web_port,
                "POST",
                f"/api/v1/library/{hostile_tv_id}/nodes",
                auth_token,
                secrets_and_paths,
                payload={
                    "id": "hostile-ep-1",
                    "title": "Episode 1",
                    "node_kind": "episode",
                    "index_number": 1,
                    "secondary_index": 1,
                    "monitored": True,
                    "air_or_release_at": "2024-01-01T00:00:00Z",
                },
                expected=(200, 201),
            )
            hostile_search = vri.local_api_json(
                web_port,
                "POST",
                f"/api/v1/library/{hostile_tv_id}/interactive-search",
                auth_token,
                secrets_and_paths,
                payload={"user_invoked": True, "include_youtube": False, "season": 1},
                expected=(200,),
            )
            hostile_matches = [
                r
                for r in (hostile_search.get("results") or [])
                if (r.get("candidate") or {}).get("title") == HOSTILE_TITLE
            ]
            assert len(hostile_matches) == 1 and hostile_matches[0].get("approved") is True, (
                f"{step}: expected 1 approved hostile candidate"
            )
            h_row = hostile_matches[0]
            def is_empty_advisory_lock(rel: str) -> bool:
                return (
                    "/" not in rel
                    and rel.startswith(".lock-")
                    and len(rel) == 70
                    and all(c in "0123456789abcdef" for c in rel[6:])
                    and (archive_root / rel).is_file()
                    and not (archive_root / rel).is_symlink()
                    and os.stat(archive_root / rel, follow_symlinks=False).st_size == 0
                )

            locks_before_hostile = {
                rel for rel in snapshot_dir_tree(archive_root) if is_empty_advisory_lock(rel)
            }
            vri.local_api_json(
                web_port,
                "POST",
                f"/api/v1/library/{hostile_tv_id}/grab",
                auth_token,
                secrets_and_paths,
                payload={
                    "candidate": h_row["candidate"],
                    "node_ids": h_row["target_node_ids"],
                    "policy_revision": h_row["policy_revision"],
                    "instance_id": "origin",
                },
                expected=(200, 201, 202),
            )

            def hostile_transfer_present() -> bool:
                rows = (
                    vri.local_api_json(
                        web_port,
                        "GET",
                        "/api/v1/transfers",
                        auth_token,
                        secrets_and_paths,
                        expected=(200,),
                    ).get("transfers")
                    or []
                )
                return any(
                    isinstance(r, dict)
                    and (r.get("info_hash") or "").lower() == hostile_info_hash
                    for r in rows
                )

            vab.wait_for(hostile_transfer_present, timeout=20.0)

            def strip_empty_advisory_locks(
                snap: dict[str, tuple[str, int, int, int, int]]
            ) -> dict[str, tuple[str, int, int, int, int]]:
                return {rel: val for rel, val in snap.items() if not is_empty_advisory_lock(rel)}

            def hostile_attempt_observed_and_cleaned() -> set[str] | None:
                cur_snap = snapshot_dir_tree(archive_root)
                new_locks = {
                    rel for rel in cur_snap if is_empty_advisory_lock(rel)
                } - locks_before_hostile
                if len(new_locks) != 1:
                    return None
                if strip_empty_advisory_locks(cur_snap) != strip_empty_advisory_locks(
                    archive_snap_before
                ):
                    return None
                return new_locks

            hostile_locks = vab.wait_for(hostile_attempt_observed_and_cleaned, timeout=25.0)
            assert len(hostile_locks) == 1, f"{step}: expected 1 hostile archive advisory lock"
            # Allow the in-flight recovery defer transaction to settle before graceful stop.
            def hostile_node_still_unimported() -> bool:
                nodes = vri.local_api_json(
                    web_port,
                    "GET",
                    f"/api/v1/library/{hostile_tv_id}/nodes",
                    auth_token,
                    secrets_and_paths,
                    expected=(200,),
                )
                return isinstance(nodes, list) and any(
                    isinstance(n, dict)
                    and n.get("id") == "hostile-ep-1"
                    and n.get("status") in ("wanted", "missing", "snatched")
                    for n in nodes
                )

            def hostile_hold_surfaced() -> tuple[str, str, str] | None:
                detail = vri.local_api_json(
                    web_port,
                    "GET",
                    f"/api/v1/transfers/{hostile_info_hash}",
                    auth_token,
                    secrets_and_paths,
                    expected=(200,),
                )
                prov = detail.get("provenance") if isinstance(detail, dict) else None
                if not isinstance(prov, dict):
                    return None
                if (
                    prov.get("trackedDownloadStatus") != "warning"
                    or prov.get("trackedDownloadState") != "importBlocked"
                ):
                    return None
                prov_err = prov.get("errorMessage")
                holds = prov.get("holds") or []
                if not isinstance(prov_err, str) or not prov_err.strip() or not holds:
                    return None
                first_hold = holds[0]
                if not isinstance(first_hold, dict):
                    return None
                h_code = first_hold.get("code")
                h_reason = first_hold.get("reason")
                hold_obj = first_hold.get("hold") or {}
                h_fp = hold_obj.get("source_fingerprint") if isinstance(hold_obj, dict) else None
                if (
                    not isinstance(h_code, str)
                    or not h_code.strip()
                    or h_reason != prov_err
                    or not isinstance(h_fp, str)
                    or len(h_fp) != 64
                ):
                    return None
                vab.assert_no_leaks(
                    prov_err.encode("utf-8"),
                    secrets_and_paths
                    + [str(root), str(source_dir), str(archive_root), str(staging_dir)],
                )

                q_status, q_body, _ = vab.raw_http(
                    web_port,
                    "GET",
                    "/sonarr/api/v3/queue",
                    headers={"X-Api-Key": auth_token},
                )
                if q_status != 200:
                    return None
                vab.assert_no_leaks(q_body, secrets_and_paths)
                queue_doc = json.loads(q_body.decode("utf-8"))
                q_records = queue_doc.get("records") if isinstance(queue_doc, dict) else None
                if not isinstance(q_records, list):
                    return None
                matched = [
                    r
                    for r in q_records
                    if isinstance(r, dict)
                    and (r.get("downloadId") or "").lower() == hostile_info_hash
                ]
                if len(matched) != 1:
                    return None
                qrec = matched[0]
                if (
                    qrec.get("trackedDownloadStatus") != "warning"
                    or qrec.get("trackedDownloadState") != "importBlocked"
                    or qrec.get("errorMessage") != prov_err
                    or qrec.get("statusMessages")
                    != [{"title": h_code, "messages": [prov_err]}]
                ):
                    return None
                return (h_code, prov_err, h_fp)

            vab.wait_for(hostile_node_still_unimported, timeout=10.0)
            surfaced_before = vab.wait_for(hostile_hold_surfaced, timeout=25.0)
            time.sleep(0.5)

            assert strip_empty_advisory_locks(snapshot_dir_tree(archive_root)) == strip_empty_advisory_locks(
                archive_snap_before
            ), f"{step}: hostile archive altered archive_root"
            assert not (root / "escape.mkv").exists() and not (source_dir / "escape.mkv").exists(), (
                f"{step}: hostile traversal escaped"
            )
            assert {
                str(p): (vab.sha256_file(p), os.stat(p).st_dev, os.stat(p).st_ino)
                for p in vri.list_files_under(tv_root)
            } == imported_before, f"{step}: hostile archive altered tv_root"
            assert_snapshot_with_links_unchanged(hostile_zip_path, hostile_snap)
            for path, snap in seed_snapshots.items():
                assert_snapshot_with_links_unchanged(path, snap)

            daemon.stop()
            hostile_state_before = assert_sqlite_tv_state(
                step,
                allow_hostile_hash=hostile_info_hash,
                hostile_tv_id=hostile_tv_id,
                require_recovery_attempt=True,
                expected_hold_code=surfaced_before[0],
                expected_hold_reason=surfaced_before[1],
            )

            step = "reopen_after_hostile_hold"
            daemon.start()

            def both_transfers_hydrated() -> bool:
                rows = (
                    vri.local_api_json(
                        web_port,
                        "GET",
                        "/api/v1/transfers",
                        auth_token,
                        secrets_and_paths,
                        expected=(200,),
                    ).get("transfers")
                    or []
                )
                seen = {
                    (r.get("info_hash") or "").lower()
                    for r in rows
                    if isinstance(r, dict)
                }
                return info_hash in seen and hostile_info_hash in seen

            vab.wait_for(both_transfers_hydrated, timeout=20.0)
            surfaced_after = vab.wait_for(hostile_hold_surfaced, timeout=25.0)
            assert surfaced_after == surfaced_before, (
                f"{step}: surfaced durable hold changed after reopen"
            )
            time.sleep(2.0)
            assert hostile_node_still_unimported(), f"{step}: hostile-ep-1 changed after reopen"
            assert strip_empty_advisory_locks(snapshot_dir_tree(archive_root)) == strip_empty_advisory_locks(
                archive_snap_before
            ), f"{step}: hostile archive altered archive_root after reopen"
            assert not (root / "escape.mkv").exists() and not (source_dir / "escape.mkv").exists(), (
                f"{step}: hostile traversal escaped after reopen"
            )
            assert {
                str(p): (vab.sha256_file(p), os.stat(p).st_dev, os.stat(p).st_ino)
                for p in vri.list_files_under(tv_root)
            } == imported_before, f"{step}: hostile archive altered tv_root after reopen"
            assert_snapshot_with_links_unchanged(hostile_zip_path, hostile_snap)
            for path, snap in seed_snapshots.items():
                assert_snapshot_with_links_unchanged(path, snap)

            daemon.stop()
            hostile_state_after = assert_sqlite_tv_state(
                step,
                allow_hostile_hash=hostile_info_hash,
                hostile_tv_id=hostile_tv_id,
                require_recovery_attempt=True,
                expected_hold_code=surfaced_before[0],
                expected_hold_reason=surfaced_before[1],
            )
            assert hostile_state_before is not None and hostile_state_after is not None
            assert hostile_state_after[0] == hostile_state_before[0] == "import"
            assert hostile_state_after[3] == hostile_state_before[3] == "check_files"
            assert hostile_state_after[2] >= hostile_state_before[2] >= 1
            assert hostile_state_after[1] >= max(hostile_state_before[1], 1)
            assert (
                hostile_state_after[6]["source_fingerprint"]
                == hostile_state_before[6]["source_fingerprint"]
                == surfaced_before[2]
            )

            print(
                f"PASS P09-B torrent archive trial: E01+E02 extracted via monarr-archive, "
                f"imported once, sibling/seeds unchanged, hostile definitively blocked+held "
                f"(kind={hostile_state_after[0]} rev={hostile_state_after[1]} "
                f"failures={hostile_state_after[2]} outcome={hostile_state_after[3]} "
                f"code={surfaced_before[0]}) and preserved across reopen (step={step})"
            )
        except Exception as exc:
            detail = str(exc)
            for secret in secrets_and_paths:
                if secret:
                    detail = detail.replace(secret, "[REDACTED]")
            raise SystemExit(f"FAIL step={step}: {type(exc).__name__}: {detail}") from None
        finally:
            try:
                daemon.stop()
            finally:
                try:
                    if worker_daemon is not None:
                        worker_daemon.stop()
                finally:
                    fixture.stop()


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        run_self_tests()
        if not args.binary:
            print("PASS P09-B torrent archive self-test")
            return 0
    else:
        run_self_tests()
    binary = str(Path(vab.validate_environment(args.binary)).resolve())
    run_trial(binary, worker_dir_arg=args.worker_dir)
    return 0


if __name__ == "__main__":
    sys.excepthook = vab.redacted_excepthook
    raise SystemExit(main())
