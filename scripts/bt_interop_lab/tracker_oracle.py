#!/usr/bin/env python3
"""Private-tracker HTTP/1.1 oracle for monarr-bt interoperability & soak verification.

Pure Python 3 stdlib HTTP tracker implementing BEP-3/BEP-23/BEP-27 and
enforcing Gazelle / Ocelot / UNIT3D announce invariants:
  - Only registered private=1 info_hashes are accepted.
  - Monarr peers must send literal -MNxxxx- peer_id, Monarr/X.Y.Z User-Agent,
    compact=1, no_peer_id=1, and an 8-hex session key.
  - Event ordering must begin with event=started (no periodic/completed/stopped
    before started, and no non-started event after stopped).
  - Session key must remain constant for an active session.
  - Uploaded / downloaded counters must be monotonically non-decreasing.
  - event=completed must NEVER fire when left > 0 and must NEVER fire twice.
  - event=stopped must include numwant=0.
  - Periodic announces must respect min_interval pacing.

Records every announce to a buffered JSONL stream and exposes /health, /verify,
and /admin/outage HTTP/1.1 endpoints with explicit Content-Length headers.
Exits non-zero if any registered torrent violates private=1 or any announce
violates tracker invariants.
"""

from __future__ import annotations

import argparse
import hashlib
import http.server
import json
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
HEX8_RE = re.compile(r"^[0-9a-fA-F]{8}$")
MAX_STORED_VIOLATIONS = 500
TORRENTS_DIR_CACHE_SECS = 1.0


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
        # info_hash -> {(ip, port): (pid_hex, is_seeder)}
        self.swarms: dict[str, dict[tuple[str, int], tuple[str, bool]]] = {}
        self.sessions: dict[tuple[str, str], dict[str, Any]] = {}
        self.violations: list[str] = []
        self.violations_total = 0
        self.announce_count = 0
        self.outage_503_count = 0
        self._outage_until = 0.0
        self._torrents_dir_last_check = 0.0
        self._torrents_dir_mtime_ns: int | None = None

        self.log_path.parent.mkdir(parents=True, exist_ok=True)
        self._log_fh = self.log_path.open("a", encoding="utf-8", buffering=65536)
        self._log_writes_since_flush = 0
        self._log_last_flush = time.monotonic()

        for tp in torrent_paths:
            self._register_file(tp)
        self.refresh_torrents_dir(force=True)

    def close(self) -> None:
        with self._lock:
            if self._log_fh is not None and not self._log_fh.closed:
                self._log_fh.flush()
                self._log_fh.close()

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

    def refresh_torrents_dir(self, force: bool = False) -> None:
        if self.torrents_dir is None or not self.torrents_dir.exists():
            return
        now = time.monotonic()
        if not force and (now - self._torrents_dir_last_check) < TORRENTS_DIR_CACHE_SECS:
            return
        self._torrents_dir_last_check = now
        dir_mtime_ns = self.torrents_dir.stat().st_mtime_ns
        if not force and self._torrents_dir_mtime_ns == dir_mtime_ns:
            return
        self._torrents_dir_mtime_ns = dir_mtime_ns
        for tp in sorted(self.torrents_dir.glob("*.torrent")):
            self._register_file(tp)

    def _append_log(self, record: dict[str, Any], force_flush: bool = False) -> None:
        self._log_fh.write(json.dumps(record, sort_keys=True) + "\n")
        self._log_writes_since_flush += 1
        now = time.monotonic()
        if (
            force_flush
            or self._log_writes_since_flush >= 32
            or (now - self._log_last_flush) >= 1.0
        ):
            self._log_fh.flush()
            self._log_writes_since_flush = 0
            self._log_last_flush = now

    def set_outage(self, secs: int) -> dict[str, Any]:
        clamped = max(0, min(600, secs))
        with self._lock:
            now = time.monotonic()
            self._outage_until = now + clamped if clamped > 0 else 0.0
            return {
                "outage_active": clamped > 0,
                "duration_secs": clamped,
                "outage_503_count": self.outage_503_count,
            }

    def _record_violations(self, ann_violations: list[str]) -> None:
        if not ann_violations:
            return
        self.violations_total += len(ann_violations)
        remaining = MAX_STORED_VIOLATIONS - len(self.violations)
        if remaining > 0:
            self.violations.extend(ann_violations[:remaining])

    def handle_announce(
        self,
        raw_query: str,
        remote_ip: str,
        user_agent: str,
    ) -> tuple[int, bytes, dict[str, str]]:
        with self._lock:
            now_mono = time.monotonic()
            if now_mono < self._outage_until:
                self.outage_503_count += 1
                retry_after = max(1, min(30, int(self._outage_until - now_mono + 0.999)))
                return (
                    503,
                    b"tracker temporarily unavailable\n",
                    {"Retry-After": str(retry_after)},
                )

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
            else:
                if ih_hex not in self.registered:
                    self.refresh_torrents_dir(force=True)
                if ih_hex not in self.registered:
                    ann_violations.append(f"unregistered info_hash={ih_hex}")

            raw_pid = params.get("peer_id", "")
            pid_bytes = urllib.parse.unquote_to_bytes(raw_pid)
            pid_hex = pid_bytes.hex()
            pid_ascii = pid_bytes.decode("ascii", errors="replace")
            if len(pid_bytes) != 20:
                ann_violations.append(
                    f"invalid peer_id byte length={len(pid_bytes)} raw={raw_pid!r}"
                )

            key = params.get("key", "")
            if not key:
                ann_violations.append(f"announce missing session key: {raw_query}")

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
                if key and not HEX8_RE.match(key):
                    ann_violations.append(
                        f"monarr session key violates 8-hex format: {key!r}"
                    )

            if params.get("compact") != "1":
                ann_violations.append(f"announce missing compact=1: {raw_query}")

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
            event_label = event or "periodic"

            if ih_hex and pid_hex:
                sess_key = (ih_hex, pid_hex)
                sess = self.sessions.setdefault(
                    sess_key,
                    {
                        "peer_id": pid_ascii,
                        "user_agent": user_agent,
                        "active": False,
                        "seeder": False,
                        "key": key or None,
                        "last_uploaded": 0,
                        "last_downloaded": 0,
                        "last_left": None,
                        "last_announce_mono": None,
                        "started_count": 0,
                        "completed_count": 0,
                        "stopped_count": 0,
                        "periodic_count": 0,
                        "first_event": None,
                        "last_event": None,
                    },
                )
                if sess["first_event"] is None:
                    sess["first_event"] = event_label
                sess["last_event"] = event_label

                if sess["key"] and key and sess["key"] != key:
                    ann_violations.append(
                        f"session key changed for {ih_hex}/{pid_ascii}: {sess['key']} -> {key}"
                    )
                elif not sess["key"] and key:
                    sess["key"] = key

                if event != "started":
                    if sess["started_count"] == 0:
                        ann_violations.append(
                            f"event={event_label} arrived before event=started for {ih_hex}/{pid_ascii}"
                        )
                    elif not sess["active"] and sess["stopped_count"] > 0:
                        ann_violations.append(
                            f"event={event_label} arrived after event=stopped without new started for {ih_hex}/{pid_ascii}"
                        )

                if (
                    event == ""
                    and sess["active"]
                    and sess["last_announce_mono"] is not None
                    and self.min_interval > 1
                ):
                    elapsed = now_mono - float(sess["last_announce_mono"])
                    if elapsed + 1.0 < float(self.min_interval):
                        ann_violations.append(
                            f"min_interval violated for {ih_hex}/{pid_ascii}: "
                            f"elapsed={elapsed:.2f}s < min_interval={self.min_interval}s"
                        )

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

                if left is not None:
                    sess["last_left"] = left

                if event == "started":
                    sess["started_count"] += 1
                    sess["active"] = True
                    sess["seeder"] = left == 0
                    sess["key"] = key or sess["key"]
                    sess["last_announce_mono"] = now_mono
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
                    sess["seeder"] = True
                    sess["last_announce_mono"] = now_mono
                elif event == "stopped":
                    if params.get("numwant") != "0":
                        ann_violations.append(
                            f"event=stopped missing numwant=0 for {ih_hex}/{pid_ascii}: {raw_query}"
                        )
                    sess["stopped_count"] += 1
                    sess["active"] = False
                    sess["last_announce_mono"] = None
                elif event == "":
                    sess["periodic_count"] += 1
                    if left is not None:
                        sess["seeder"] = left == 0
                    sess["last_announce_mono"] = now_mono
                else:
                    ann_violations.append(f"unknown announce event={event!r}")

            self._record_violations(ann_violations)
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
                "event": event_label,
                "numwant": params.get("numwant"),
                "key": key,
                "raw_query": raw_query,
                "violations": ann_violations,
            }
            self._append_log(record, force_flush=bool(ann_violations))

            if ih_hex not in self.registered:
                return 200, bencode_encode({b"failure reason": b"unregistered torrent"}), {}

            swarm = self.swarms.setdefault(ih_hex, {})
            peer_ip = remote_ip
            if peer_ip.startswith("::ffff:"):
                peer_ip = peer_ip[7:]

            if port is not None and 0 < port <= 65535:
                if event == "stopped":
                    swarm.pop((peer_ip, int(port)), None)
                else:
                    swarm[(peer_ip, int(port))] = (pid_hex, left == 0)

            complete_count = sum(1 for _, is_seed in swarm.values() if is_seed)
            incomplete_count = sum(1 for _, is_seed in swarm.values() if not is_seed)

            compact_peers = bytearray()
            for (p_ip, p_port), (owner_pid, _is_seed) in swarm.items():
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
                    b"complete": complete_count,
                    b"incomplete": incomplete_count,
                    b"peers": bytes(compact_peers),
                }
            )
            return 200, body, {}

    def _public_session_view(self, data: dict[str, Any]) -> dict[str, Any]:
        return {
            "peer_id": data["peer_id"],
            "user_agent": data["user_agent"],
            "active": data["active"],
            "seeder": data["seeder"],
            "key": data["key"],
            "last_uploaded": data["last_uploaded"],
            "last_downloaded": data["last_downloaded"],
            "last_left": data["last_left"],
            "started_count": data["started_count"],
            "completed_count": data["completed_count"],
            "stopped_count": data["stopped_count"],
            "periodic_count": data["periodic_count"],
            "first_event": data["first_event"],
            "last_event": data["last_event"],
        }

    def snapshot_verify(self) -> dict[str, Any]:
        with self._lock:
            self.refresh_torrents_dir()
            if self._log_fh is not None and not self._log_fh.closed:
                self._log_fh.flush()
                self._log_writes_since_flush = 0
                self._log_last_flush = time.monotonic()

            monarr_sessions = [
                v for v in self.sessions.values() if str(v.get("peer_id", "")).startswith("-MN")
            ]
            monarr_started = sum(1 for v in monarr_sessions if v["started_count"] > 0)
            monarr_stopped = sum(
                1 for v in monarr_sessions if not v["active"] and v["stopped_count"] > 0
            )
            return {
                "ok": self.violations_total == 0,
                "announce_count": self.announce_count,
                "outage_503_count": self.outage_503_count,
                "outage_active": time.monotonic() < self._outage_until,
                "registered_torrents": list(self.registered.keys()),
                "violations_total": self.violations_total,
                "violations": list(self.violations),
                "session_summary": {
                    "total_sessions": len(self.sessions),
                    "monarr_sessions": len(monarr_sessions),
                    "monarr_started": monarr_started,
                    "monarr_stopped": monarr_stopped,
                },
                "sessions": {
                    f"{ih}:{pid[:16]}": self._public_session_view(data)
                    for (ih, pid), data in self.sessions.items()
                },
            }


def make_handler(oracle: OracleState) -> type[http.server.BaseHTTPRequestHandler]:
    class TrackerHandler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def _send_bytes(
            self,
            code: int,
            content_type: str,
            payload: bytes,
            extra_headers: dict[str, str] | None = None,
        ) -> None:
            self.send_response(code)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Cache-Control", "no-store")
            if extra_headers:
                for hk, hv in extra_headers.items():
                    self.send_header(hk, hv)
            self.end_headers()
            self.wfile.write(payload)

        def do_GET(self) -> None:
            parsed = urllib.parse.urlsplit(self.path)
            if parsed.path == "/health":
                snap = oracle.snapshot_verify()
                payload = json.dumps(
                    {
                        "status": "ok" if snap["ok"] else "violation",
                        "registered_torrents": len(snap["registered_torrents"]),
                        "announce_count": snap["announce_count"],
                        "outage_active": snap["outage_active"],
                        "outage_503_count": snap["outage_503_count"],
                        "violations": snap["violations_total"],
                        "session_summary": snap["session_summary"],
                    }
                ).encode("utf-8")
                self._send_bytes(200, "application/json", payload)
                return

            if parsed.path == "/verify":
                snap = oracle.snapshot_verify()
                code = 200 if snap["ok"] else 500
                payload = json.dumps(snap, indent=2).encode("utf-8")
                self._send_bytes(code, "application/json", payload)
                return

            if parsed.path == "/announce":
                ua = self.headers.get("User-Agent", "")
                code, body, extra = oracle.handle_announce(
                    parsed.query, self.client_address[0], ua
                )
                self._send_bytes(code, "text/plain", body, extra)
                return

            self._send_bytes(404, "application/json", b'{"error":"not found"}\n')

        def do_POST(self) -> None:
            parsed = urllib.parse.urlsplit(self.path)
            content_len = int(self.headers.get("Content-Length", "0") or "0")
            if content_len > 0:
                _ = self.rfile.read(min(content_len, 65536))
            if parsed.path == "/admin/outage":
                qs = urllib.parse.parse_qs(parsed.query)
                try:
                    secs = int(qs.get("secs", ["120"])[0])
                except ValueError:
                    self._send_bytes(400, "application/json", b'{"error":"invalid secs"}\n')
                    return
                res = oracle.set_outage(secs)
                self._send_bytes(
                    200,
                    "application/json",
                    json.dumps(res).encode("utf-8"),
                )
                return
            self._send_bytes(404, "application/json", b'{"error":"not found"}\n')

        def log_message(self, format: str, *args: Any) -> None:
            return

    return TrackerHandler


class OracleHTTPServer(http.server.ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def main() -> int:
    parser = argparse.ArgumentParser(description="Private-tracker HTTP/1.1 oracle")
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

    httpd = OracleHTTPServer((args.host, args.port), make_handler(oracle))

    def _stop_handler(_signum: int, _frame: Any) -> None:
        threading.Thread(target=httpd.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, _stop_handler)
    signal.signal(signal.SIGINT, _stop_handler)

    try:
        httpd.serve_forever()
    finally:
        snap = oracle.snapshot_verify()
        oracle.close()
        httpd.server_close()

    if not snap["ok"]:
        print(
            f"tracker_oracle detected {snap['violations_total']} invariant violation(s):",
            file=sys.stderr,
        )
        for v in snap["violations"]:
            print(f"  - {v}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
