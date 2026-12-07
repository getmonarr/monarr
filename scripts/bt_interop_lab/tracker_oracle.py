#!/usr/bin/env python3
"""Private-tracker HTTP oracle for monarr-bt interoperability verification.

Pure Python 3 stdlib HTTP tracker implementing BEP-3/BEP-23/BEP-27 and
enforcing Gazelle / Ocelot / UNIT3D announce invariants:
  - Only registered private=1 info_hashes are accepted.
  - Monarr peers must send literal -MNxxxx- peer_id, Monarr/X.Y.Z User-Agent,
    compact=1, and no_peer_id=1.
  - Session key must remain constant for an active session.
  - Uploaded / downloaded counters must be monotonically non-decreasing.
  - event=completed must NEVER fire when left > 0 and must NEVER fire twice.
  - event=stopped must include numwant=0.

Records every announce to JSONL and exposes /health and /verify HTTP endpoints.
Exits non-zero if any registered torrent violates private=1 or any announce
violates tracker invariants.
"""

from __future__ import annotations

import argparse
import hashlib
import http.server
import json
import os
import re
import signal
import socket
import sys
import threading
import time
import urllib.parse
from pathlib import Path
from typing import Any


MN_PEER_ID_RE = re.compile(rb"^-MN\d{4}-")
MN_RAW_PEER_ID_RE = re.compile(r"^-MN\d{4}-")
MN_UA_RE = re.compile(r"^Monarr/\d+\.\d+\.\d+$")


def bencode_encode(value: Any) -> bytes:
    if isinstance(value, int):
        return f"i{value}e".encode("ascii")
    if isinstance(value, bytes):
        return f"{len(value)}:".encode("ascii") + value
    if isinstance(value, str):
        raw = value.encode("utf-8")
        return f"{len(raw)}:".encode("ascii") + raw
    if isinstance(value, list):
        return b"l" + b"".join(bencode_encode(item) for item in value) + b"e"
    if isinstance(value, dict):
        items = sorted(
            ((k if isinstance(k, bytes) else str(k).encode("utf-8")), v)
            for k, v in value.items()
        )
        out = [b"d"]
        for k, v in items:
            out.append(bencode_encode(k))
            out.append(bencode_encode(v))
        out.append(b"e")
        return b"".join(out)
    raise TypeError(f"unsupported bencode type: {type(value)!r}")


def _bencode_decode_at(data: bytes, idx: int) -> tuple[Any, int, tuple[int, int] | None]:
    if idx >= len(data):
        raise ValueError("unexpected end of bencode stream")
    ch = data[idx : idx + 1]
    if ch == b"i":
        end = data.index(b"e", idx + 1)
        num = int(data[idx + 1 : end].decode("ascii"))
        return num, end + 1, None
    if ch == b"l":
        pos = idx + 1
        out = []
        while pos < len(data) and data[pos : pos + 1] != b"e":
            item, pos, _ = _bencode_decode_at(data, pos)
            out.append(item)
        if pos >= len(data):
            raise ValueError("unterminated bencode list")
        return out, pos + 1, None
    if ch == b"d":
        pos = idx + 1
        out: dict[bytes, Any] = {}
        info_span: tuple[int, int] | None = None
        while pos < len(data) and data[pos : pos + 1] != b"e":
            key, pos, _ = _bencode_decode_at(data, pos)
            if not isinstance(key, bytes):
                raise ValueError("bencode dict key must be bytes")
            val_start = pos
            val, pos, _ = _bencode_decode_at(data, pos)
            if key == b"info" and info_span is None:
                info_span = (val_start, pos)
            out[key] = val
        if pos >= len(data):
            raise ValueError("unterminated bencode dict")
        return out, pos + 1, info_span
    if ch.isdigit():
        colon = data.index(b":", idx)
        length = int(data[idx:colon].decode("ascii"))
        start = colon + 1
        end = start + length
        if end > len(data):
            raise ValueError("truncated bencode byte string")
        return data[start:end], end, None
    raise ValueError(f"invalid bencode token at offset {idx}: {ch!r}")


def parse_private_torrent(path: Path) -> tuple[str, int, str]:
    raw = path.read_bytes()
    root, end, info_span = _bencode_decode_at(raw, 0)
    if end != len(raw) or not isinstance(root, dict) or info_span is None:
        raise ValueError(f"{path}: invalid .torrent root dict or missing info dict")
    info = root.get(b"info")
    if not isinstance(info, dict):
        raise ValueError(f"{path}: missing bencode info dictionary")
    if info.get(b"private") != 1:
        raise ValueError(f"{path}: refusing non-private torrent (info.private != 1)")
    info_hash_hex = hashlib.sha1(raw[info_span[0] : info_span[1]]).hexdigest()
    if b"length" in info:
        total_size = int(info[b"length"])
    elif b"files" in info and isinstance(info[b"files"], list):
        total_size = sum(
            int(f[b"length"])
            for f in info[b"files"]
            if isinstance(f, dict) and b"length" in f
        )
    else:
        raise ValueError(f"{path}: missing length or files list in info dict")
    name = info.get(b"name", b"unknown").decode("utf-8", errors="replace")
    return info_hash_hex, total_size, name


def parse_raw_query(query: str) -> dict[str, str]:
    parsed: dict[str, str] = {}
    if not query:
        return parsed
    for pair in query.split("&"):
        if not pair:
            continue
        k, sep, v = pair.partition("=")
        if sep:
            parsed[k] = v
    return parsed


class OracleState:
    def __init__(
        self,
        torrents_dir: Path | None,
        torrent_paths: list[Path],
        log_path: Path,
        interval: int,
        min_interval: int,
    ) -> None:
        self._lock = threading.Lock()
        self.torrents_dir = torrents_dir
        self.log_path = log_path
        self.interval = interval
        self.min_interval = min_interval
        self.registered: dict[str, dict[str, Any]] = {}
        self.loaded_files: set[Path] = set()
        self.swarms: dict[str, dict[tuple[str, int], str]] = {}
        self.sessions: dict[tuple[str, str], dict[str, Any]] = {}
        self.violations: list[str] = []
        self.announce_count = 0

        self.log_path.parent.mkdir(parents=True, exist_ok=True)
        for tp in torrent_paths:
            self._register_file(tp)
        self.refresh_torrents_dir()

    def _register_file(self, path: Path) -> None:
        resolved = path.resolve()
        if resolved in self.loaded_files:
            return
        ih_hex, total_size, name = parse_private_torrent(resolved)
        self.registered[ih_hex] = {
            "info_hash": ih_hex,
            "total_size": total_size,
            "name": name,
            "path": str(resolved),
        }
        self.swarms.setdefault(ih_hex, {})
        self.loaded_files.add(resolved)

    def refresh_torrents_dir(self) -> None:
        if self.torrents_dir is None or not self.torrents_dir.exists():
            return
        for tp in sorted(self.torrents_dir.glob("*.torrent")):
            self._register_file(tp)

    def _append_log(self, record: dict[str, Any]) -> None:
        with self.log_path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(record, sort_keys=True) + "\n")
            fh.flush()

    def handle_announce(
        self,
        raw_query: str,
        remote_ip: str,
        user_agent: str,
    ) -> tuple[int, bytes]:
        with self._lock:
            self.refresh_torrents_dir()
            self.announce_count += 1
            params = parse_raw_query(raw_query)
            ann_violations: list[str] = []

            raw_ih = params.get("info_hash", "")
            ih_bytes = urllib.parse.unquote_to_bytes(raw_ih)
            ih_hex = ih_bytes.hex() if len(ih_bytes) == 20 else ""
            if len(ih_bytes) != 20:
                ann_violations.append(
                    f"invalid info_hash byte length={len(ih_bytes)} in {raw_query}"
                )
            elif ih_hex not in self.registered:
                ann_violations.append(f"unregistered info_hash={ih_hex}")

            raw_pid = params.get("peer_id", "")
            pid_bytes = urllib.parse.unquote_to_bytes(raw_pid)
            pid_hex = pid_bytes.hex()
            pid_ascii = pid_bytes.decode("ascii", errors="replace")
            if len(pid_bytes) != 20:
                ann_violations.append(
                    f"invalid peer_id byte length={len(pid_bytes)} raw={raw_pid!r}"
                )

            is_monarr = pid_bytes.startswith(b"-MN")
            if is_monarr:
                if not MN_PEER_ID_RE.match(pid_bytes) or not MN_RAW_PEER_ID_RE.match(raw_pid):
                    ann_violations.append(
                        f"monarr peer_id violates literal -MNxxxx- RFC3986 format: raw={raw_pid!r}"
                    )
                if not MN_UA_RE.match(user_agent):
                    ann_violations.append(
                        f"monarr User-Agent violates Monarr/X.Y.Z format: {user_agent!r}"
                    )
                if params.get("no_peer_id") != "1":
                    ann_violations.append(
                        f"monarr announce missing no_peer_id=1: {raw_query}"
                    )

            if params.get("compact") != "1":
                ann_violations.append(f"announce missing compact=1: {raw_query}")

            key = params.get("key", "")
            if not key:
                ann_violations.append(f"announce missing session key: {raw_query}")

            def _parse_u64(field: str) -> int | None:
                raw_val = params.get(field)
                if raw_val is None:
                    ann_violations.append(f"missing {field}: {raw_query}")
                    return None
                try:
                    val = int(raw_val)
                    if val < 0:
                        raise ValueError("negative")
                    return val
                except ValueError:
                    ann_violations.append(f"invalid {field}={raw_val!r}: {raw_query}")
                    return None

            port = _parse_u64("port")
            uploaded = _parse_u64("uploaded")
            downloaded = _parse_u64("downloaded")
            left = _parse_u64("left")
            event = params.get("event", "")

            if ih_hex and pid_hex:
                sess_key = (ih_hex, pid_hex)
                sess = self.sessions.setdefault(
                    sess_key,
                    {
                        "peer_id": pid_ascii,
                        "user_agent": user_agent,
                        "active": False,
                        "key": key or None,
                        "last_uploaded": 0,
                        "last_downloaded": 0,
                        "completed_count": 0,
                        "started_count": 0,
                        "stopped_count": 0,
                        "events": [],
                    },
                )
                if sess["key"] and key and sess["key"] != key:
                    ann_violations.append(
                        f"session key changed for {ih_hex}/{pid_ascii}: {sess['key']} -> {key}"
                    )
                elif not sess["key"] and key:
                    sess["key"] = key

                if uploaded is not None:
                    if sess["active"] and uploaded < sess["last_uploaded"]:
                        ann_violations.append(
                            f"non-monotonic uploaded for {ih_hex}/{pid_ascii}: "
                            f"{sess['last_uploaded']} -> {uploaded}"
                        )
                    sess["last_uploaded"] = uploaded

                if downloaded is not None:
                    if sess["active"] and downloaded < sess["last_downloaded"]:
                        ann_violations.append(
                            f"non-monotonic downloaded for {ih_hex}/{pid_ascii}: "
                            f"{sess['last_downloaded']} -> {downloaded}"
                        )
                    sess["last_downloaded"] = downloaded

                if event == "started":
                    sess["started_count"] += 1
                    sess["active"] = True
                    sess["key"] = key or sess["key"]
                    if uploaded is not None:
                        sess["last_uploaded"] = uploaded
                    if downloaded is not None:
                        sess["last_downloaded"] = downloaded
                elif event == "completed":
                    if left is not None and left > 0:
                        ann_violations.append(
                            f"event=completed fired with left={left} > 0 for {ih_hex}/{pid_ascii}"
                        )
                    sess["completed_count"] += 1
                    if sess["completed_count"] > 1:
                        ann_violations.append(
                            f"double event=completed ({sess['completed_count']}) for {ih_hex}/{pid_ascii}"
                        )
                elif event == "stopped":
                    if params.get("numwant") != "0":
                        ann_violations.append(
                            f"event=stopped missing numwant=0 for {ih_hex}/{pid_ascii}: {raw_query}"
                        )
                    sess["stopped_count"] += 1
                    sess["active"] = False
                elif event != "":
                    ann_violations.append(f"unknown announce event={event!r}")

                sess["events"].append(event or "periodic")

            self.violations.extend(ann_violations)
            record = {
                "ts": time.time(),
                "remote_ip": remote_ip,
                "user_agent": user_agent,
                "info_hash": ih_hex,
                "peer_id": pid_ascii,
                "port": port,
                "uploaded": uploaded,
                "downloaded": downloaded,
                "left": left,
                "event": event or "periodic",
                "numwant": params.get("numwant"),
                "key": key,
                "raw_query": raw_query,
                "violations": ann_violations,
            }
            self._append_log(record)

            if ih_hex not in self.registered:
                return 200, bencode_encode({b"failure reason": b"unregistered torrent"})

            swarm = self.swarms.setdefault(ih_hex, {})
            peer_ip = remote_ip
            if peer_ip.startswith("::ffff:"):
                peer_ip = peer_ip[7:]

            if port is not None and 0 < port <= 65535:
                if event == "stopped":
                    swarm.pop((peer_ip, int(port)), None)
                else:
                    swarm[(peer_ip, int(port))] = pid_hex

            compact_peers = bytearray()
            for (p_ip, p_port), owner_pid in swarm.items():
                if port is not None and p_ip == peer_ip and p_port == int(port):
                    continue
                if owner_pid == pid_hex:
                    continue
                try:
                    compact_peers.extend(socket.inet_aton(p_ip))
                    compact_peers.extend(int(p_port).to_bytes(2, "big"))
                except OSError:
                    continue

            body = bencode_encode(
                {
                    b"interval": self.interval,
                    b"min interval": self.min_interval,
                    b"complete": 1,
                    b"incomplete": max(0, len(swarm) - 1),
                    b"peers": bytes(compact_peers),
                }
            )
            return 200, body

    def snapshot_verify(self) -> dict[str, Any]:
        with self._lock:
            self.refresh_torrents_dir()
            return {
                "ok": len(self.violations) == 0,
                "announce_count": self.announce_count,
                "registered_torrents": list(self.registered.keys()),
                "violations": list(self.violations),
                "sessions": {
                    f"{ih}:{pid[:16]}": data for (ih, pid), data in self.sessions.items()
                },
            }


def make_handler(oracle: OracleState) -> type[http.server.BaseHTTPRequestHandler]:
    class TrackerHandler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            parsed = urllib.parse.urlsplit(self.path)
            if parsed.path == "/health":
                snap = oracle.snapshot_verify()
                payload = json.dumps(
                    {
                        "status": "ok" if snap["ok"] else "violation",
                        "registered_torrents": len(snap["registered_torrents"]),
                        "announce_count": snap["announce_count"],
                        "violations": len(snap["violations"]),
                    }
                ).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return

            if parsed.path == "/verify":
                snap = oracle.snapshot_verify()
                code = 200 if snap["ok"] else 500
                payload = json.dumps(snap, indent=2).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return

            if parsed.path == "/announce":
                ua = self.headers.get("User-Agent", "")
                code, body = oracle.handle_announce(
                    parsed.query, self.client_address[0], ua
                )
                self.send_response(code)
                self.send_header("Content-Type", "text/plain")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return

            self.send_response(404)
            self.end_headers()

        def log_message(self, format: str, *args: Any) -> None:
            return

    return TrackerHandler


def main() -> int:
    parser = argparse.ArgumentParser(description="Private-tracker HTTP oracle")
    parser.add_argument("--host", default="0.0.0.0")
    parser.add_argument("--port", type=int, default=6969)
    parser.add_argument("--torrent", action="append", default=[])
    parser.add_argument("--torrents-dir", default="")
    parser.add_argument("--log", default="/logs/announces.jsonl")
    parser.add_argument("--interval", type=int, default=120)
    parser.add_argument("--min-interval", type=int, default=15)
    args = parser.parse_args()

    torrents_dir = Path(args.torrents_dir) if args.torrents_dir else None
    torrent_paths = [Path(p) for p in args.torrent]
    try:
        oracle = OracleState(
            torrents_dir=torrents_dir,
            torrent_paths=torrent_paths,
            log_path=Path(args.log),
            interval=args.interval,
            min_interval=args.min_interval,
        )
    except Exception as exc:
        print(f"tracker_oracle startup failed: {exc}", file=sys.stderr)
        return 2

    httpd = http.server.ThreadingHTTPServer((args.host, args.port), make_handler(oracle))

    def _stop_handler(_signum: int, _frame: Any) -> None:
        threading.Thread(target=httpd.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, _stop_handler)
    signal.signal(signal.SIGINT, _stop_handler)

    try:
        httpd.serve_forever()
    finally:
        httpd.server_close()

    snap = oracle.snapshot_verify()
    if not snap["ok"]:
        print(
            f"tracker_oracle detected {len(snap['violations'])} invariant violation(s):",
            file=sys.stderr,
        )
        for v in snap["violations"]:
            print(f"  - {v}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
