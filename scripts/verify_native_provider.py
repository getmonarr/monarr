"""Standalone P05-B native Usenet provider verification fixture.

Invoke as:
    python3 scripts/verify_native_provider.py /absolute/path/to/monarr
"""

import base64
import hashlib
import http.client
import io
import json
import os
import secrets
import socket
import socketserver
import sqlite3
import struct
import subprocess as sp
import sys
import tempfile
import threading
import time
import zipfile
import zlib
from contextlib import ExitStack
from pathlib import Path
from xml.sax.saxutils import escape

from first_library_news import _yenc, _yenc_encode_bytes
from native_provider_tls import RejectedTLS

MAX_BODY_WIRE_BYTES = 16 * 1024 * 1024
HOST = "127.0.0.1"
phase = "init"


def _failure(kind, value, tb):
    while tb and tb.tb_next:
        tb = tb.tb_next
    line = tb.tb_lineno if tb else 0
    name = Path(tb.tb_frame.f_code.co_filename).name if tb else ""
    detail = str(value) if kind in (TimeoutError, AssertionError) and str(value) else ""
    if detail:
        print("FAIL", phase, kind.__name__, name, "line", line, detail, flush=True)
    else:
        print("FAIL", phase, kind.__name__, name, "line", line, flush=True)


sys.excepthook = _failure


def _ephemeral_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind((HOST, 0))
        return int(sock.getsockname()[1])


def _http(port: int, method: str, path: str, body=None, headers=None):
    conn = http.client.HTTPConnection(HOST, port, timeout=10)
    try:
        conn.request(method, path, body, headers or {})
        resp = conn.getresponse()
        return resp.status, resp.read()
    finally:
        conn.close()


def _wait(fn, fault: threading.Event, seconds: float = 20.0, diag=None):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        assert not fault.is_set(), "server_fault=1"
        try:
            res = fn()
            if res:
                return res
        except (OSError, http.client.HTTPException):
            pass
        time.sleep(0.1)
    detail = diag() if diag is not None else ""
    raise TimeoutError(detail)


class _NntpHandler(socketserver.StreamRequestHandler):
    def handle(self):
        srv = self.server.provider
        write = self.wfile.write
        flush = self.wfile.flush
        prior_430_seg2 = False
        try:
            write(b"200 fixture ready\r\n")
            flush()
            for raw_line in self.rfile:
                parts = raw_line.strip().split()
                if not parts:
                    continue
                cmd = parts[0].upper()
                args = parts[1:]
                if cmd == b"QUIT":
                    write(b"205 Bye\r\n")
                    flush()
                    return
                if cmd == b"BODY":
                    aid = args[0] if len(args) == 1 else b""
                    mode, payload = srv.next_body(aid, prior_430=prior_430_seg2)
                    if mode == "ok":
                        write(b"222 0 " + aid + b" body\r\n" + payload + b".\r\n")
                        flush()
                    elif mode == "trunc":
                        write(b"222 0 " + aid + b" body\r\n" + payload)
                        flush()
                        return
                    elif mode == "hold_then_ok":
                        body_bytes, entered_ev, release_ev = payload
                        entered_ev.set()
                        if not release_ev.wait(timeout=15.0):
                            return
                        write(b"222 0 " + aid + b" body\r\n" + body_bytes + b".\r\n")
                        flush()
                    else:
                        if aid == b"<seg2@fixture.invalid>":
                            prior_430_seg2 = True
                        write(b"430 absent\r\n")
                        flush()
                elif cmd == b"CAPABILITIES":
                    write(b"101 Capabilities\r\nVERSION 2\r\nREADER\r\n.\r\n")
                    flush()
                elif cmd == b"MODE":
                    write(b"200 reader mode\r\n")
                    flush()
                elif cmd == b"DATE":
                    write(b"111 20261212000000\r\n")
                    flush()
                elif cmd == b"GROUP":
                    write(b"211 1 1 1 alt.binaries.test\r\n")
                    flush()
                elif cmd == b"AUTHINFO" and len(args) >= 2:
                    write(b"381 password\r\n" if args[0].upper() == b"USER" else b"281 ok\r\n")
                    flush()
                else:
                    write(b"500 unknown\r\n")
                    flush()
        except OSError:
            pass
        except Exception:
            srv.fault.set()


class _NntpServer:
    def __init__(self, fault: threading.Event):
        self.fault = fault
        self._lock = threading.Lock()
        self._rules = {}
        self._counts = {}
        self._seg3_prior_430 = []
        self._tcp = socketserver.ThreadingTCPServer((HOST, 0), _NntpHandler)
        self._tcp.daemon_threads = True
        self._tcp.allow_reuse_address = True
        self._tcp.provider = self
        self.port = int(self._tcp.server_address[1])
        self._thread = threading.Thread(target=self._tcp.serve_forever, daemon=True)
        self._thread.start()

    def set_rules(self, rules: dict[bytes, tuple[str, bytes]]):
        with self._lock:
            self._rules = dict(rules)

    def next_body(self, aid: bytes, prior_430: bool = False) -> tuple[str, object]:
        with self._lock:
            self._counts[aid] = self._counts.get(aid, 0) + 1
            if aid == b"<seg3@fixture.invalid>":
                self._seg3_prior_430.append(prior_430)
            rule = self._rules.get(aid)
            if rule is None:
                self.fault.set()
                return ("430", b"")
            mode, payload = rule[0], rule[1]
            if mode == "forbid":
                self.fault.set()
                return ("430", b"")
            if mode == "hold_then_ok":
                return ("hold_then_ok", (payload, rule[2], rule[3]))
            return (mode, payload)

    def seg3_prior_430(self) -> list[bool]:
        with self._lock:
            return list(self._seg3_prior_430)

    def count(self, aid: bytes) -> int:
        with self._lock:
            return self._counts.get(aid, 0)

    def total_counts(self) -> int:
        with self._lock:
            return sum(self._counts.values())

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        self.close()

    def close(self):
        self._tcp.shutdown()
        self._tcp.server_close()


def _build_nzb(items: list[tuple[str, str, bytes]]) -> bytes:
    files = []
    for name, mid, data in items:
        safe_name = escape(name)
        safe_mid = escape(mid)
        files.append(
            f'<file poster="fixture@example.invalid" date="1700000000" '
            f'subject="&quot;{safe_name}&quot; yEnc (1/1)">'
            f"<groups><group>alt.binaries.test</group></groups><segments>"
            f'<segment number="1" bytes="{len(data)}">{safe_mid}</segment>'
            f"</segments></file>"
        )
    return (
        '<?xml version="1.0"?>'
        '<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">'
        + "".join(files)
        + "</nzb>"
    ).encode()


def _write_config(
    cfg_path: Path,
    data_dir: Path,
    db_path: Path,
    dl_dir: Path,
    web_port: int,
    admin_token: str,
    compat_key: str,
    quota_bytes: int,
    servers: list[dict],
    *,
    enable_mcp: bool = False,
    verified_handoff: bool = True,
    processing_cfg: dict | None = None,
):
    server_blocks = []
    for srv in servers:
        lines = [
            "[[usenet.servers]]",
            f'name="{srv["name"]}"',
            f'host="{srv.get("host", HOST)}"',
            f'port={srv["port"]}',
            f'use_tls={str(srv["use_tls"]).lower()}',
            f'connections={srv["connections"]}',
            f'priority={srv["priority"]}',
        ]
        if srv.get("username"):
            lines.append(f'username="{srv["username"]}"')
        if srv.get("password"):
            lines.append(f'password="{srv["password"]}"')
        server_blocks.append("\n".join(lines))

    proc_block = ""
    if processing_cfg is not None:
        proc_lines = [
            "[usenet.processing]",
            f'enabled={str(processing_cfg.get("enabled", True)).lower()}',
            f'repair={str(processing_cfg.get("repair", True)).lower()}',
            f'par2_bin="{processing_cfg.get("par2_bin", "monarr-par2")}"',
            f'archive_bin="{processing_cfg.get("archive_bin", "monarr-archive")}"',
        ]
        if processing_cfg.get("worker_dir") is not None:
            proc_lines.append(f'worker_dir="{processing_cfg["worker_dir"]}"')
        proc_block = "\n" + "\n".join(proc_lines) + "\n"

    mcp_flag = str(enable_mcp).lower()
    handoff_flag = str(verified_handoff).lower()
    cfg_path.write_text(
        f"""[general]
data_dir="{data_dir}"
db_path="{db_path}"
shutdown_timeout_secs=5
log_level="warn"
lock_runtime_mutations=false

[modules]
web=true
usenet=true
indexers=false
bt_external=false
media_tv=false
media_movies=false
media_subtitles=false
media_feeds=false
crossseed=false
guardian=false
racer=false
transcode=false
integrity=false
collections=false
policy_sync=false
requests=false
retention=false
notifications=false
live_tv=false
horizon=false
mediaserver=false
plex=false
mcp={mcp_flag}

[globe]
auto_detect_wan_home=false

[web]
bind_addr="{HOST}:{web_port}"
auth_token="{admin_token}"
auth_bypass_local_lan=false
enable_mcp_http={mcp_flag}
enable_sonarr_compat=false
enable_radarr_compat=false

[web.usenet_compat]
enabled=true
writable=true
verified_handoff={handoff_flag}
api_key="{compat_key}"
categories=["tv"]

[clients]
default_backend="usenet"
sync_interval_secs=2

[usenet]
default_instance="usenet"
download_dir="{dl_dir}"
max_active_downloads=1
daily_quota_bytes={quota_bytes}
{proc_block}
{chr(10).join(server_blocks)}
"""
    )


def _query_ro(db_path: Path, sql: str, params=()):
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        return conn.execute(sql, params).fetchall()
    finally:
        conn.close()


def _start_daemon(
    binary: Path,
    cfg_path: Path,
    root: Path,
    env: dict,
    web_port: int,
    fault: threading.Event,
    on_spawn=None,
):
    proc = sp.Popen(
        [str(binary), "-c", str(cfg_path), "serve"],
        cwd=str(root),
        env=env,
        stdout=sp.DEVNULL,
        stderr=sp.DEVNULL,
    )
    if on_spawn is not None:
        on_spawn(proc)
    last_status = None

    def _live():
        nonlocal last_status
        rc = proc.poll()
        assert rc is None, f"daemon_exit={rc}"
        status, _ = _http(web_port, "GET", "/livez")
        last_status = status
        return status == 200

    try:
        _wait(
            _live,
            fault,
            seconds=20.0,
            diag=lambda: f"last_status={last_status} daemon_exit={proc.poll()}",
        )
        return proc
    except BaseException:
        _stop_daemon(proc, kill=True)
        raise


def _stop_daemon(proc: sp.Popen, kill: bool = False):
    if proc.poll() is None:
        proc.kill() if kill else proc.terminate()
    try:
        proc.wait(timeout=10)
    except sp.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def main():
    global phase

    if not __debug__ or os.geteuid() == 0 or len(sys.argv) != 2:
        raise SystemExit("unsafe execution environment")

    binary = Path(sys.argv[1])
    if not binary.is_absolute() or not binary.is_file() or binary.is_symlink() or not os.access(binary, os.X_OK):
        raise SystemExit("unsafe binary path")

    os.umask(0o077)
    fault = threading.Event()
    threading.excepthook = lambda _: fault.set()

    with tempfile.TemporaryDirectory(dir="/tmp", prefix="mnp-") as tmp_root:
        root = Path(tmp_root).resolve()
        os.chdir(root)
        home_dir = root / "h"
        tmp_dir = root / "t"
        data_dir = root / "d"
        dl_dir = root / "dl"
        for d in (home_dir, tmp_dir, data_dir, dl_dir):
            d.mkdir(mode=0o700)

        child_env = {
            "PATH": "/usr/bin:/bin",
            "HOME": str(home_dir),
            "TMPDIR": str(tmp_dir),
            "XDG_CONFIG_HOME": str(home_dir / ".c"),
            "XDG_DATA_HOME": str(home_dir / ".d"),
            "XDG_CACHE_HOME": str(home_dir / ".k"),
            "NO_PROXY": "*",
            "no_proxy": "*",
        }

        admin_token = secrets.token_hex(24)
        compat_key = secrets.token_hex(24)
        tls_user = secrets.token_hex(12)
        tls_pass = secrets.token_hex(12)
        cfg_path = root / "private.toml"
        db_path = data_dir / "monarr.db"

        items = [
            ("Show.S01E01.mkv", "seg1@fixture.invalid", b"alpha-one-111111"),
            ("Show.S01E02.mkv", "seg2@fixture.invalid", b"beta-two-2222222"),
            ("Show.S01E03.mkv", "seg3@fixture.invalid", b"gamma-three-3333"),
        ]
        yenc_bodies = {mid: _yenc(data, name) for name, mid, data in items}
        yenc3 = yenc_bodies["seg3@fixture.invalid"]
        trunc3 = yenc3[: yenc3.index(b"\r\n") + 2]
        expected_digests = {name: hashlib.sha256(data).hexdigest() for name, _, data in items}
        nzb_bytes = _build_nzb(items)
        nzb_b64 = base64.b64encode(nzb_bytes).decode("ascii")

        proc = None
        with ExitStack() as stack:
            tls_expired = stack.enter_context(RejectedTLS(root, "expired"))
            tls_wrong = stack.enter_context(RejectedTLS(root, "wrong_identity"))
            tls_wrong_dns = stack.enter_context(RejectedTLS(root, "wrong_dns"))
            tls_untrusted_chain = stack.enter_context(RejectedTLS(root, "untrusted_intermediate"))
            primary = _NntpServer(fault)
            stack.callback(primary.close)
            backup = _NntpServer(fault)
            stack.callback(backup.close)

            def _cleanup_proc():
                if proc is not None:
                    _stop_daemon(proc, kill=True)

            stack.callback(_cleanup_proc)

            dns_host = HOST
            try:
                if any(info[4][0] == HOST for info in socket.getaddrinfo("localhost", None, socket.AF_INET)):
                    dns_host = "localhost"
            except OSError:
                pass

            servers = [
                {
                    "name": "tls_expired",
                    "port": tls_expired.port,
                    "use_tls": True,
                    "username": tls_user,
                    "password": tls_pass,
                    "connections": 1,
                    "priority": 0,
                },
                {
                    "name": "tls_wrong",
                    "port": tls_wrong.port,
                    "use_tls": True,
                    "username": tls_user,
                    "password": tls_pass,
                    "connections": 1,
                    "priority": 1,
                },
                {
                    "name": "tls_wrong_dns",
                    "host": dns_host,
                    "port": tls_wrong_dns.port,
                    "use_tls": True,
                    "username": tls_user,
                    "password": tls_pass,
                    "connections": 1,
                    "priority": 2,
                },
                {
                    "name": "tls_untrusted_chain",
                    "port": tls_untrusted_chain.port,
                    "use_tls": True,
                    "username": tls_user,
                    "password": tls_pass,
                    "connections": 1,
                    "priority": 3,
                },
                {
                    "name": "primary",
                    "port": primary.port,
                    "use_tls": False,
                    "connections": 1,
                    "priority": 4,
                },
                {
                    "name": "backup",
                    "port": backup.port,
                    "use_tls": False,
                    "connections": 1,
                    "priority": 5,
                },
            ]

            phase = "phase1_boot"
            # execute_download_job sets max_in_flight from the sum of all configured
            # provider connections. Phase 1 must include only the single-connection
            # primary so max_in_flight=1 fetches seg1 deterministically before seg2
            # hits the single 16 MiB daily BODY quota reservation.
            phase1_servers = [srv for srv in servers if srv["name"] == "primary"]
            assert len(phase1_servers) == 1
            primary.set_rules({
                b"<seg1@fixture.invalid>": ("ok", yenc_bodies["seg1@fixture.invalid"]),
                b"<seg2@fixture.invalid>": ("ok", yenc_bodies["seg2@fixture.invalid"]),
                b"<seg3@fixture.invalid>": ("ok", yenc_bodies["seg3@fixture.invalid"]),
            })
            backup.set_rules({
                b"<seg1@fixture.invalid>": ("forbid", b""),
                b"<seg2@fixture.invalid>": ("forbid", b""),
                b"<seg3@fixture.invalid>": ("forbid", b""),
            })

            web_port = _ephemeral_port()
            _write_config(
                cfg_path, data_dir, db_path, dl_dir, web_port,
                admin_token, compat_key, MAX_BODY_WIRE_BYTES, phase1_servers,
            )
            proc = _start_daemon(binary, cfg_path, root, child_env, web_port, fault)

            phase = "phase1_append"
            auth_basic = base64.b64encode(f"monarr:{compat_key}".encode()).decode("ascii")
            rpc_body = json.dumps({
                "id": "append-1",
                "method": "append",
                "params": ["", nzb_b64, "tv", 0, False, False, "", 0, "SCORE", False, []],
            })
            status, raw_reply = _http(
                web_port, "POST", "/nzbget/jsonrpc", rpc_body,
                {"Authorization": f"Basic {auth_basic}", "Content-Type": "application/json"},
            )
            assert status == 200, f"http_status={status}"
            append_res = json.loads(raw_reply)
            assert isinstance(append_res.get("result"), int) and append_res["result"] > 0

            phase = "phase1_quota_block"
            bearer = {"Authorization": f"Bearer {admin_token}"}
            last_st1 = None

            def _blocked():
                nonlocal last_st1
                rc = proc.poll()
                assert rc is None, f"daemon_exit={rc}"
                st, data = _http(web_port, "GET", "/api/v1/transfers", headers=bearer)
                last_st1 = st
                assert st == 200, f"http_status={st}"
                rows = json.loads(data)["transfers"]
                if len(rows) == 1 and rows[0].get("client_state") == "daily_quota":
                    return rows[0]
                return None

            blocked_row = _wait(
                _blocked,
                fault,
                seconds=20.0,
                diag=lambda: f"last_status={last_st1} daemon_exit={proc.poll()}",
            )
            assert blocked_row["downloaded_bytes"] == len(items[0][2])

            _stop_daemon(proc, kill=True)
            proc = None

            phase = "phase1_sqlite_verify"
            jobs = _query_ro(
                db_path,
                "SELECT instance_id, removed, manifest IS NOT NULL, "
                "json_extract(checkpoint, '$.info.client_state'), "
                "json_extract(checkpoint, '$.info.downloaded_bytes'), "
                "json_extract(checkpoint, '$.completed_segments') "
                "FROM usenet_jobs",
            )
            assert len(jobs) == 1
            assert jobs[0][:5] == ("usenet", 0, 0, "daily_quota", len(items[0][2]))
            assert json.loads(jobs[0][5]) == [[0, 0]]
            wire1 = len(yenc_bodies["seg1@fixture.invalid"]) + 3
            quota_rows = _query_ro(
                db_path,
                "SELECT json_extract(value_json, '$.charged') FROM kv_settings "
                "WHERE key='usenet.native.daily_body.v1'",
            )
            p1_counts = (
                primary.count(b"<seg1@fixture.invalid>"),
                primary.count(b"<seg2@fixture.invalid>"),
                primary.count(b"<seg3@fixture.invalid>"),
            )
            b1_counts = (
                backup.count(b"<seg1@fixture.invalid>"),
                backup.count(b"<seg2@fixture.invalid>"),
                backup.count(b"<seg3@fixture.invalid>"),
            )
            obs_q1 = quota_rows[0][0] if len(quota_rows) == 1 else None
            print(
                f"OBS phase1 primary={p1_counts} backup={b1_counts} charged={obs_q1}",
                flush=True,
            )
            assert quota_rows == [(wire1,)]
            assert primary.count(b"<seg1@fixture.invalid>") == 1
            assert primary.total_counts() == 1
            assert backup.total_counts() == 0
            print(
                f"PASS phase1_checkpoint primary={primary.total_counts()} "
                f"backup={backup.total_counts()} charged={wire1}",
                flush=True,
            )

            phase = "phase2_reopen"
            primary.set_rules({
                b"<seg1@fixture.invalid>": ("forbid", b""),
                b"<seg2@fixture.invalid>": ("430", b""),
                b"<seg3@fixture.invalid>": ("trunc", trunc3),
            })
            backup.set_rules({
                b"<seg1@fixture.invalid>": ("forbid", b""),
                b"<seg2@fixture.invalid>": ("ok", yenc_bodies["seg2@fixture.invalid"]),
                b"<seg3@fixture.invalid>": ("ok", yenc_bodies["seg3@fixture.invalid"]),
            })

            web_port = _ephemeral_port()
            _write_config(
                cfg_path, data_dir, db_path, dl_dir, web_port,
                admin_token, compat_key, MAX_BODY_WIRE_BYTES * 10, servers,
            )
            proc = _start_daemon(binary, cfg_path, root, child_env, web_port, fault)

            phase = "phase2_complete"
            last_st2 = None

            def _completed():
                nonlocal last_st2
                rc = proc.poll()
                assert rc is None, f"daemon_exit={rc}"
                st, data = _http(web_port, "GET", "/api/v1/transfers", headers=bearer)
                last_st2 = st
                assert st == 200, f"http_status={st}"
                rows = json.loads(data)["transfers"]
                if len(rows) == 1 and rows[0].get("state") == "completed":
                    return rows[0]
                return None

            _wait(
                _completed,
                fault,
                seconds=20.0,
                diag=lambda: f"last_status={last_st2} daemon_exit={proc.poll()}",
            )
            _stop_daemon(proc, kill=False)
            proc = None

            phase = "phase2_verify"
            assert not fault.is_set()
            assert _query_ro(db_path, "SELECT COUNT(*) FROM usenet_jobs") == [(1,)]
            assert _query_ro(db_path, "SELECT COUNT(*) FROM usenet_queue_ids") == [(1,)]
            done_rows = _query_ro(
                db_path,
                "SELECT instance_id, removed, manifest IS NOT NULL FROM usenet_jobs",
            )
            assert done_rows == [("usenet", 0, 1)]

            p2_counts = (
                primary.count(b"<seg1@fixture.invalid>"),
                primary.count(b"<seg2@fixture.invalid>"),
                primary.count(b"<seg3@fixture.invalid>"),
            )
            b2_counts = (
                backup.count(b"<seg1@fixture.invalid>"),
                backup.count(b"<seg2@fixture.invalid>"),
                backup.count(b"<seg3@fixture.invalid>"),
            )
            quota_rows2 = _query_ro(
                db_path,
                "SELECT json_extract(value_json, '$.charged') FROM kv_settings "
                "WHERE key='usenet.native.daily_body.v1'",
            )
            obs_q2 = quota_rows2[0][0] if len(quota_rows2) == 1 else None
            print(
                f"OBS phase2 primary={p2_counts} backup={b2_counts} charged={obs_q2}",
                flush=True,
            )

            seg3_prior_430 = primary.seg3_prior_430()
            assert len(seg3_prior_430) >= 2, f"seg3_prior_430={seg3_prior_430}"
            first_pooled = seg3_prior_430[0]
            second_pooled = (not first_pooled) and seg3_prior_430[1]
            if first_pooled:
                expected_seq = [True, False, False]
            elif second_pooled:
                expected_seq = [False, True, False]
            else:
                expected_seq = [False, False]
            assert seg3_prior_430 == expected_seq, (
                f"seg3_prior_430={seg3_prior_430} expected={expected_seq}"
            )
            # ServerPool::fetch_body_with_cancel reconnects once on Io when used_pooled;
            # providers.rs adds one priority retry on Io.
            expected_truncations = 2 + (1 if (first_pooled or second_pooled) else 0)

            assert primary.count(b"<seg1@fixture.invalid>") == 1
            assert primary.count(b"<seg2@fixture.invalid>") == 1
            assert primary.count(b"<seg3@fixture.invalid>") == expected_truncations
            assert primary.total_counts() == 2 + expected_truncations
            assert backup.count(b"<seg1@fixture.invalid>") == 0
            assert backup.count(b"<seg2@fixture.invalid>") == 1
            assert backup.count(b"<seg3@fixture.invalid>") == 1
            assert backup.total_counts() == 2

            exp_rejected = tls_expired.verify()
            wrong_rejected = tls_wrong.verify()
            dns_rejected = tls_wrong_dns.verify()
            chain_rejected = tls_untrusted_chain.verify()
            print(
                f"PASS phase2_tls expired_rejected={exp_rejected} wrong_rejected={wrong_rejected} "
                f"dns_rejected={dns_rejected} chain_rejected={chain_rejected}",
                flush=True,
            )

            wire2 = len(yenc_bodies["seg2@fixture.invalid"]) + 3
            wire3 = len(yenc_bodies["seg3@fixture.invalid"]) + 3
            expected_charged = wire1 + wire2 + expected_truncations * len(trunc3) + wire3
            assert quota_rows2 == [(expected_charged,)]

            for name, expected_digest in expected_digests.items():
                matches = list(dl_dir.rglob(name))
                assert len(matches) == 1
                assert hashlib.sha256(matches[0].read_bytes()).hexdigest() == expected_digest

            print(
                f"PASS phase2_recovery primary={primary.total_counts()} "
                f"backup={backup.total_counts()} charged={expected_charged} "
                f"first_pooled={first_pooled} second_pooled={second_pooled}",
                flush=True,
            )

        _run_phase3_provider_quota_and_dedup(binary, root, child_env, fault)
        _run_phase4_interrupt_continuity(binary, root, child_env, fault)
        print("PASS verify_native_provider", flush=True)


def _mcp_tool(web_port: int, admin_token: str, tool_name: str, arguments: dict) -> dict:
    payload = json.dumps({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool_name, "arguments": arguments},
    })
    st, raw = _http(
        web_port,
        "POST",
        "/mcp",
        payload,
        {
            "Authorization": f"Bearer {admin_token}",
            "Content-Type": "application/json",
        },
    )
    assert st == 200, f"mcp_status={st} body={raw[:300]}"
    rpc = json.loads(raw)
    assert "error" not in rpc, f"mcp_rpc_err={rpc}"
    res = rpc["result"]
    assert res.get("isError") is False, f"mcp_tool_err={res}"
    if "structuredContent" in res and isinstance(res["structuredContent"], dict):
        return res["structuredContent"]
    return json.loads(res["content"][0]["text"])


def _nzbget_rpc(web_port: int, compat_key: str, method: str, params: list) -> dict:
    auth_basic = base64.b64encode(f"monarr:{compat_key}".encode()).decode("ascii")
    st, raw = _http(
        web_port,
        "POST",
        "/nzbget/jsonrpc",
        json.dumps({"id": method, "method": method, "params": params}),
        {"Authorization": f"Basic {auth_basic}", "Content-Type": "application/json"},
    )
    assert st == 200, f"rpc_{method}_status={st} body={raw[:300]}"
    return json.loads(raw)


def _assert_redacted(label: str, raw_text: str, forbidden: list[str]):
    for s in forbidden:
        assert s and s not in raw_text, f"secret_or_path_leak in {label}"


def _build_nzb_files(file_specs: list[tuple[str, list[tuple[str, bytes]]]]) -> bytes:
    files = []
    for name, segments in file_specs:
        safe_name = escape(name)
        seg_xml = []
        for idx, (mid, chunk) in enumerate(segments, start=1):
            seg_xml.append(
                f'<segment number="{idx}" bytes="{len(chunk)}">{escape(mid)}</segment>'
            )
        files.append(
            f'<file poster="fixture@example.invalid" date="1700000000" '
            f'subject="&quot;{safe_name}&quot; yEnc (1/{len(segments)})">'
            f"<groups><group>alt.binaries.test</group></groups>"
            f'<segments>{"".join(seg_xml)}</segments></file>'
        )
    return (
        '<?xml version="1.0"?>'
        '<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">'
        + "".join(files)
        + "</nzb>"
    ).encode()


def _yenc_part_crc(
    chunk: bytes, name: str, part: int, total: int, begin: int, total_size: int, full_crc32: int | None = None
) -> bytes:
    end = begin + len(chunk) - 1
    head = (
        f"=ybegin part={part} total={total} line=128 size={total_size} name={name}\r\n"
        f"=ypart begin={begin} end={end}\r\n"
    ).encode()
    tail_crc = f" crc32={full_crc32:08x}" if full_crc32 is not None else ""
    tail = f"=yend size={len(chunk)} part={part} pcrc32={zlib.crc32(chunk):08x}{tail_crc}\r\n".encode()
    return head + _yenc_encode_bytes(chunk) + tail


def _stored_zip(entries: list[tuple[str, bytes]]) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_STORED) as zf:
        for name, data in entries:
            zf.writestr(name, data)
    return buf.getvalue()


def _par2_packet(pkt_type: bytes, set_id: bytes, body: bytes) -> bytes:
    assert len(pkt_type) == 16
    assert len(set_id) == 16
    assert len(body) % 4 == 0
    total_len = 64 + len(body)
    tail = set_id + pkt_type + body
    pkt_hash = hashlib.md5(tail).digest()
    return b"PAR2\x00PKT" + struct.pack("<Q", total_len) + pkt_hash + tail


def _build_par2_set(target_name: str, target_bytes: bytes, slice_size: int) -> tuple[bytes, bytes]:
    assert slice_size > 0 and slice_size % 4 == 0
    pad_name = target_name.encode("utf-8")
    pad_name += b"\x00" * ((4 - len(pad_name) % 4) % 4)
    full_md5 = hashlib.md5(target_bytes).digest()
    head_md5 = hashlib.md5(target_bytes[:16384]).digest()
    file_id = hashlib.md5(head_md5 + struct.pack("<Q", len(target_bytes)) + target_name.encode("utf-8")).digest()

    main_body = struct.pack("<QI", slice_size, 1) + file_id
    set_id = hashlib.md5(main_body).digest()
    main_pkt = _par2_packet(b"PAR 2.0\x00Main\x00\x00\x00\x00", set_id, main_body)
    desc_body = file_id + full_md5 + head_md5 + struct.pack("<Q", len(target_bytes)) + pad_name
    desc_pkt = _par2_packet(b"PAR 2.0\x00FileDesc", set_id, desc_body)

    ifsc_entries = bytearray()
    recv_xor = bytearray(slice_size)
    offset = 0
    while offset < len(target_bytes):
        chunk = target_bytes[offset : offset + slice_size]
        if len(chunk) < slice_size:
            chunk = chunk + b"\x00" * (slice_size - len(chunk))
        ifsc_entries.extend(hashlib.md5(chunk).digest())
        ifsc_entries.extend(struct.pack("<I", zlib.crc32(chunk) & 0xFFFFFFFF))
        for i, b in enumerate(chunk):
            recv_xor[i] ^= b
        offset += slice_size

    ifsc_pkt = _par2_packet(b"PAR 2.0\x00IFSC\x00\x00\x00\x00", set_id, file_id + bytes(ifsc_entries))
    recv_pkt = _par2_packet(b"PAR 2.0\x00RecvSlic", set_id, struct.pack("<I", 0) + bytes(recv_xor))
    index_par2 = main_pkt + desc_pkt + ifsc_pkt
    vol_par2 = main_pkt + desc_pkt + ifsc_pkt + recv_pkt
    return index_par2, vol_par2


class _ProxyUdsWorker:
    def __init__(self, worker_dir: Path, daemon_bin: Path, interrupt_on: str | None = None):
        self.worker_dir = worker_dir
        self.daemon_bin = daemon_bin
        self.interrupt_on = interrupt_on
        self.daemon_proc: sp.Popen | None = None
        self.seen_ops: list[tuple[str, list[str]]] = []
        self.interrupted = threading.Event()
        self.fault = threading.Event()
        self.sock_path = worker_dir / "worker.sock"
        if self.sock_path.exists():
            self.sock_path.unlink()
        self._srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._srv.bind(str(self.sock_path))
        os.chmod(self.sock_path, 0o600)
        self._srv.listen(8)
        self._srv.settimeout(0.2)
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def _run(self):
        while not self._stop.is_set():
            try:
                conn, _ = self._srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            threading.Thread(target=self._handle_conn, args=(conn,), daemon=True).start()

    def _handle_conn(self, conn: socket.socket):
        try:
            conn.settimeout(20.0)
            buf = bytearray()
            while b"\n" not in buf:
                chunk = conn.recv(4096)
                if not chunk:
                    return
                buf.extend(chunk)
            nl = buf.index(b"\n")
            req = json.loads(bytes(buf[:nl]).decode("utf-8"))
            key_len = req.get("key_len") or 0
            while len(buf) - (nl + 1) < key_len:
                chunk = conn.recv(4096)
                if not chunk:
                    return
                buf.extend(chunk)
            tool = req["tool"]
            args = req["args"]
            rel_dir = req["dir"]
            assert "/" not in rel_dir and "\\" not in rel_dir and rel_dir.startswith(".processing-")
            self.seen_ops.append((tool, list(args)))

            should_interrupt = False
            if self.interrupt_on == "par2_repair":
                should_interrupt = tool == "monarr-par2" and "repair" in args
            elif self.interrupt_on == "archive_stream":
                should_interrupt = tool == "monarr-archive"

            if should_interrupt and self.daemon_proc is not None and not self.interrupted.is_set():
                if tool == "monarr-archive":
                    magic = b"MARCSTR1"
                    conn.sendall(struct.pack(">I", len(magic)) + magic)
                self.daemon_proc.terminate()
                self.interrupted.set()
                # Hold socket open briefly so SIGTERM cancellation completes before EOF.
                time.sleep(2.0)
                return

            subcmd = "usenet-par2" if tool == "monarr-par2" else "usenet-archive"
            helper_env = {
                "LC_ALL": "C",
                "OMP_NUM_THREADS": "1",
                "TOKIO_WORKER_THREADS": "1",
                "MIMALLOC_DISALLOW_ARENA_ALLOC": "1",
            }
            work_dir = self.worker_dir / rel_dir
            child = sp.Popen(
                [str(self.daemon_bin), subcmd, *args],
                cwd=str(work_dir),
                env=helper_env,
                stdin=sp.DEVNULL,
                stdout=sp.PIPE,
                stderr=sp.DEVNULL,
            )
            assert child.stdout is not None
            while True:
                data = child.stdout.read(4096)
                if not data:
                    break
                conn.sendall(struct.pack(">I", len(data)) + data)
            rc = child.wait(timeout=15)
            conn.sendall(struct.pack(">I", 0) + bytes([rc & 0xFF]))
        except Exception:
            self.fault.set()
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        self.close()

    def close(self):
        self._stop.set()
        try:
            self._srv.close()
        except OSError:
            pass
        self._thread.join(timeout=2.0)
        if self.sock_path.exists():
            try:
                self.sock_path.unlink()
            except OSError:
                pass


def _run_phase3_provider_quota_and_dedup(
    binary: Path, root: Path, child_env: dict, fault: threading.Event
):
    global phase
    phase = "phase3_setup"
    p3 = root / "phase3"
    data_dir = p3 / "d"
    dl_dir = p3 / "dl"
    cfg_path = p3 / "private.toml"
    db_path = data_dir / "monarr.db"
    for d in (p3, data_dir, dl_dir):
        d.mkdir(mode=0o700)

    admin_token = secrets.token_hex(24)
    compat_key = secrets.token_hex(24)
    prov_user = secrets.token_hex(12)
    prov_pass = secrets.token_hex(12)

    p3_items = [
        ("Quota.S01E01.mkv", "p3s1@fixture.invalid", b"p3-first-article-bytes"),
        ("Quota.S01E02.mkv", "p3s2@fixture.invalid", b"p3-second-article-bytes"),
    ]
    p3_low = ("DupeLow.mkv", "p3dupe1@fixture.invalid", b"low-score-dupe-bytes")
    p3_hi = ("DupeHigh.mkv", "p3dupe2@fixture.invalid", b"high-score-dupe-bytes")
    y_map = {mid: _yenc(data, name) for name, mid, data in [*p3_items, p3_low, p3_hi]}

    proc = None
    with ExitStack() as stack:
        primary = _NntpServer(fault)
        stack.callback(primary.close)
        backup = _NntpServer(fault)
        stack.callback(backup.close)
        stack.callback(lambda: _stop_daemon(proc, kill=True) if proc is not None else None)

        primary.set_rules({
            b"<p3s1@fixture.invalid>": ("ok", y_map["p3s1@fixture.invalid"]),
            b"<p3s2@fixture.invalid>": ("forbid", b""),
            b"<p3dupe1@fixture.invalid>": ("forbid", b""),
            b"<p3dupe2@fixture.invalid>": ("forbid", b""),
        })
        backup.set_rules({
            b"<p3s1@fixture.invalid>": ("forbid", b""),
            b"<p3s2@fixture.invalid>": ("ok", y_map["p3s2@fixture.invalid"]),
            b"<p3dupe1@fixture.invalid>": ("forbid", b""),
            b"<p3dupe2@fixture.invalid>": ("ok", y_map["p3dupe2@fixture.invalid"]),
        })

        servers = [
            {
                "name": "primary",
                "port": primary.port,
                "use_tls": False,
                "username": prov_user,
                "password": prov_pass,
                "connections": 1,
                "priority": 0,
            },
            {
                "name": "backup",
                "port": backup.port,
                "use_tls": False,
                "username": prov_user,
                "password": prov_pass,
                "connections": 1,
                "priority": 1,
            },
        ]
        web_port = _ephemeral_port()
        _write_config(
            cfg_path,
            data_dir,
            db_path,
            dl_dir,
            web_port,
            admin_token,
            compat_key,
            MAX_BODY_WIRE_BYTES * 20,
            servers,
            enable_mcp=True,
            verified_handoff=False,
        )
        proc = _start_daemon(binary, cfg_path, p3, child_env, web_port, fault)
        bearer = {"Authorization": f"Bearer {admin_token}"}

        phase = "phase3_provider_quota_put"
        quota_body = {
            "providers": [
                {"name": "primary", "window": "daily", "limit_bytes": MAX_BODY_WIRE_BYTES},
            ]
        }
        preview = _mcp_tool(
            web_port,
            admin_token,
            "monarr_usenet_policy",
            {"action": "quotas_put", "body": quota_body},
        )
        assert preview.get("confirmation_required") is True
        tok = preview["confirm_token"]
        _mcp_tool(
            web_port,
            admin_token,
            "monarr_usenet_policy",
            {"action": "quotas_put", "body": quota_body, "confirm_token": tok},
        )

        # Verify UTC quota projection + redaction on MCP + compat.
        quotas = _mcp_tool(web_port, admin_token, "monarr_usenet_policy", {"action": "quotas_get"})
        assert quotas["providers"][0]["name"] == "primary"
        assert quotas["providers"][0]["window"] == "daily"
        assert quotas["providers"][0]["limit_bytes"] == MAX_BODY_WIRE_BYTES
        assert quotas["providers"][0]["reset_countdown_secs"] >= 1
        assert "T" in quotas["providers"][0]["next_reset_at_utc"]

        phase = "phase3_quota_failover"
        nzb1_b64 = base64.b64encode(_build_nzb([p3_items[0]])).decode("ascii")
        res1 = _nzbget_rpc(
            web_port,
            compat_key,
            "append",
            ["QuotaFirst", nzb1_b64, "tv", 0, False, False, "", 0, "SCORE", False, []],
        )
        assert isinstance(res1.get("result"), int) and res1["result"] > 0

        def _q1_done():
            st, data = _http(web_port, "GET", "/api/v1/transfers", headers=bearer)
            assert st == 200
            rows = json.loads(data)["transfers"]
            return rows[0] if len(rows) == 1 and rows[0].get("state") == "completed" else None

        _wait(_q1_done, fault, seconds=20.0)
        assert primary.count(b"<p3s1@fixture.invalid>") == 1
        assert backup.count(b"<p3s1@fixture.invalid>") == 0

        nzb2_b64 = base64.b64encode(_build_nzb([p3_items[1]])).decode("ascii")
        res2 = _nzbget_rpc(
            web_port,
            compat_key,
            "append",
            ["QuotaFailover", nzb2_b64, "tv", 0, False, False, "tvdb:9001:1", 20, "SCORE", False, []],
        )
        assert isinstance(res2.get("result"), int) and res2["result"] > 0

        def _q2_done():
            st, data = _http(web_port, "GET", "/api/v1/transfers", headers=bearer)
            assert st == 200
            rows = json.loads(data)["transfers"]
            done = [r for r in rows if r.get("state") == "completed"]
            return done if len(done) == 2 else None

        _wait(_q2_done, fault, seconds=20.0)
        assert primary.count(b"<p3s2@fixture.invalid>") == 0
        assert backup.count(b"<p3s2@fixture.invalid>") == 1

        vols = _nzbget_rpc(web_port, compat_key, "servervolumes", [])
        assert vols["result"][0]["ServerName"] == "primary"
        assert vols["result"][0]["QuotaExhausted"] is True

        phase = "phase3_score_dedup"
        dupe_low_b64 = base64.b64encode(_build_nzb([p3_low])).decode("ascii")
        dupe_hi_b64 = base64.b64encode(_build_nzb([p3_hi])).decode("ascii")
        low_res = _nzbget_rpc(
            web_port,
            compat_key,
            "append",
            ["DupeLower", dupe_low_b64, "tv", 0, False, False, "tvdb:9001:1", 10, "SCORE", False, []],
        )
        low_id = low_res["result"]
        hist = _nzbget_rpc(web_port, compat_key, "history", [False])["result"]
        assert any(r["NZBID"] == low_id and r["Status"] == "DELETED/DUPE" for r in hist)
        assert primary.count(b"<p3dupe1@fixture.invalid>") == 0
        assert backup.count(b"<p3dupe1@fixture.invalid>") == 0

        hi_res = _nzbget_rpc(
            web_port,
            compat_key,
            "append",
            ["DupeHigher", dupe_hi_b64, "tv", 0, False, False, "tvdb:9001:1", 30, "SCORE", False, []],
        )
        hi_id = hi_res["result"]
        assert hi_id != low_id

        def _hi_done():
            st, data = _http(web_port, "GET", "/api/v1/transfers", headers=bearer)
            assert st == 200
            rows = json.loads(data)["transfers"]
            completed = [r for r in rows if r.get("state") == "completed"]
            return completed if len(completed) == 3 else None

        _wait(_hi_done, fault, seconds=20.0)
        assert backup.count(b"<p3dupe2@fixture.invalid>") == 1

        # Redaction checks across config, transfers, compat, and MCP endpoints.
        secret_tokens = [admin_token, compat_key, prov_pass]
        st, raw_cfg = _http(web_port, "GET", "/api/v1/config", headers=bearer)
        assert st == 200
        _assert_redacted("/api/v1/config", raw_cfg.decode("utf-8", "replace"), secret_tokens)
        st, raw_xfer = _http(web_port, "GET", "/api/v1/transfers", headers=bearer)
        assert st == 200
        _assert_redacted("/api/v1/transfers", raw_xfer.decode("utf-8", "replace"), [*secret_tokens, prov_user])
        _assert_redacted(
            "nzbget_servervolumes",
            json.dumps(vols),
            [*secret_tokens, prov_user, str(root)],
        )
        _assert_redacted(
            "nzbget_history",
            json.dumps(hist),
            [*secret_tokens, prov_user, str(root)],
        )
        status_mcp = _mcp_tool(web_port, admin_token, "monarr_usenet_policy", {"action": "status"})
        _assert_redacted("mcp_status", json.dumps(status_mcp), [*secret_tokens, prov_user, str(root)])
        quotas_after = _mcp_tool(web_port, admin_token, "monarr_usenet_policy", {"action": "quotas_get"})
        assert quotas_after["providers"][0]["exhausted"] is True

        _stop_daemon(proc, kill=False)
        proc = None
        assert not fault.is_set()
        print(
            f"PASS phase3_quota_dedup primary={primary.total_counts()} backup={backup.total_counts()}",
            flush=True,
        )


def _run_phase4_interrupt_continuity(
    binary: Path, root: Path, child_env: dict, fault: threading.Event
):
    global phase
    phase = "phase4_setup"
    p4 = root / "phase4"
    data_dir = p4 / "d"
    dl_dir = p4 / "dl"
    worker_dir = p4 / "w"
    cfg_path = p4 / "private.toml"
    db_path = data_dir / "monarr.db"
    for d in (p4, data_dir, dl_dir, worker_dir):
        d.mkdir(mode=0o700)

    admin_token = secrets.token_hex(24)
    compat_key = secrets.token_hex(24)
    mkv_name = "Continuity.Show.S01E01.mkv"
    mkv_data = b"phase4-continuity-mkv-bytes-" * 42
    expected_mkv_sha = hashlib.sha256(mkv_data).hexdigest()

    zip_name = "continuity_pack.zip"
    zip_intact = _stored_zip([(mkv_name, mkv_data)])
    slice_size = 512
    assert len(zip_intact) > slice_size
    index_par2, vol_par2 = _build_par2_set(zip_name, zip_intact, slice_size)

    zip_damaged = bytearray(zip_intact)
    zip_damaged[slice_size] ^= 0x5A
    part1_bytes = bytes(zip_damaged[:slice_size])
    part2_bytes = bytes(zip_damaged[slice_size:])
    intact_crc32 = zlib.crc32(zip_intact) & 0xFFFFFFFF

    y_z1 = _yenc_part_crc(part1_bytes, zip_name, 1, 2, 1, len(zip_intact))
    y_z2 = _yenc_part_crc(
        part2_bytes, zip_name, 2, 2, slice_size + 1, len(zip_intact), full_crc32=intact_crc32
    )
    y_idx = _yenc(index_par2, "continuity_pack.par2")
    y_vol = _yenc(vol_par2, "continuity_pack.vol0+1.par2")

    nzb_bytes = _build_nzb_files([
        (zip_name, [("p4z1@fixture.invalid", part1_bytes), ("p4z2@fixture.invalid", part2_bytes)]),
        ("continuity_pack.par2", [("p4idx@fixture.invalid", index_par2)]),
        ("continuity_pack.vol0+1.par2", [("p4vol@fixture.invalid", vol_par2)]),
    ])
    nzb_b64 = base64.b64encode(nzb_bytes).decode("ascii")

    proc = None
    with ExitStack() as stack:
        nntp = _NntpServer(fault)
        stack.callback(nntp.close)
        stack.callback(lambda: _stop_daemon(proc, kill=True) if proc is not None else None)

        servers = [
            {
                "name": "primary",
                "port": nntp.port,
                "use_tls": False,
                "connections": 1,
                "priority": 0,
            }
        ]
        bearer = {"Authorization": f"Bearer {admin_token}"}
        auth_basic = base64.b64encode(f"monarr:{compat_key}".encode()).decode("ascii")

        # Boot 1: SIGKILL mid-download after p4z1 confirms and p4z2 blocks.
        phase = "phase4_boot1_download_sigkill"
        z2_entered = threading.Event()
        z2_release = threading.Event()
        nntp.set_rules({
            b"<p4z1@fixture.invalid>": ("ok", y_z1),
            b"<p4z2@fixture.invalid>": ("hold_then_ok", y_z2, z2_entered, z2_release),
            b"<p4idx@fixture.invalid>": ("ok", y_idx),
            b"<p4vol@fixture.invalid>": ("ok", y_vol),
        })
        web_port = _ephemeral_port()
        _write_config(
            cfg_path,
            data_dir,
            db_path,
            dl_dir,
            web_port,
            admin_token,
            compat_key,
            MAX_BODY_WIRE_BYTES * 20,
            servers,
            processing_cfg={"enabled": True, "repair": True, "worker_dir": str(worker_dir)},
        )
        # Keep worker socket alive cleanly during Boot 1.
        with _ProxyUdsWorker(worker_dir, binary) as worker1:
            proc = _start_daemon(
                binary,
                cfg_path,
                p4,
                child_env,
                web_port,
                fault,
                on_spawn=lambda p: setattr(worker1, "daemon_proc", p),
            )
            st, raw_rpc = _http(
                web_port,
                "POST",
                "/nzbget/jsonrpc",
                json.dumps({
                    "id": "p4-append",
                    "method": "append",
                    "params": ["ContinuityPack", nzb_b64, "tv", 0, False, False, "", 0, "SCORE", False, []],
                }),
                {"Authorization": f"Basic {auth_basic}", "Content-Type": "application/json"},
            )
            assert st == 200 and isinstance(json.loads(raw_rpc).get("result"), int)
            assert z2_entered.wait(timeout=15.0), "p4z2 never reached NNTP hold gate"
            _wait(
                lambda: (
                    lambda st, raw: st == 200
                    and any(r.get("downloaded_bytes", 0) >= len(part1_bytes) for r in json.loads(raw)["transfers"])
                )(*_http(web_port, "GET", "/api/v1/transfers", headers=bearer)),
                fault,
                seconds=10.0,
            )
            # Ensure save_native_usenet_article SQLite commit settles before SIGKILL.
            time.sleep(0.15)
            _stop_daemon(proc, kill=True)
            proc = None
            z2_release.set()
            assert _query_ro(
                db_path,
                "SELECT file_index, segment_index FROM usenet_article_progress ORDER BY file_index, segment_index",
            ) == [(0, 0)]
            assert not worker1.fault.is_set()

        # Boot 2: forbid p4z1 (no refetch), fetch remaining, SIGTERM inside monarr-par2 repair.
        phase = "phase4_boot2_par2_sigterm"
        nntp.set_rules({
            b"<p4z1@fixture.invalid>": ("forbid", b""),
            b"<p4z2@fixture.invalid>": ("ok", y_z2),
            b"<p4idx@fixture.invalid>": ("ok", y_idx),
            b"<p4vol@fixture.invalid>": ("ok", y_vol),
        })
        web_port = _ephemeral_port()
        _write_config(
            cfg_path,
            data_dir,
            db_path,
            dl_dir,
            web_port,
            admin_token,
            compat_key,
            MAX_BODY_WIRE_BYTES * 20,
            servers,
            processing_cfg={"enabled": True, "repair": True, "worker_dir": str(worker_dir)},
        )
        with _ProxyUdsWorker(worker_dir, binary, interrupt_on="par2_repair") as worker2:
            proc = sp.Popen(
                [str(binary), "-c", str(cfg_path), "serve"],
                cwd=str(p4),
                env=child_env,
                stdout=sp.DEVNULL,
                stderr=sp.DEVNULL,
            )
            worker2.daemon_proc = proc
            assert worker2.interrupted.wait(timeout=20.0), (
                f"monarr-par2 repair never interrupted: seen_ops={worker2.seen_ops} "
                f"worker_fault={worker2.fault.is_set()} daemon_exit={proc.poll()}"
            )
            rc2 = proc.wait(timeout=15)
            proc = None
            assert rc2 is not None and not worker2.fault.is_set()
        assert list(dl_dir.rglob(mkv_name)) == []

        # Boot 3: ALL articles forbidden! Resume repair -> SIGTERM inside monarr-archive stream promotion.
        phase = "phase4_boot3_archive_sigterm"
        nntp.set_rules({
            b"<p4z1@fixture.invalid>": ("forbid", b""),
            b"<p4z2@fixture.invalid>": ("forbid", b""),
            b"<p4idx@fixture.invalid>": ("forbid", b""),
            b"<p4vol@fixture.invalid>": ("forbid", b""),
        })
        web_port = _ephemeral_port()
        with _ProxyUdsWorker(worker_dir, binary, interrupt_on="archive_stream") as worker3:
            _write_config(
                cfg_path,
                data_dir,
                db_path,
                dl_dir,
                web_port,
                admin_token,
                compat_key,
                MAX_BODY_WIRE_BYTES * 20,
                servers,
                processing_cfg={"enabled": True, "repair": True, "worker_dir": str(worker_dir)},
            )
            proc = sp.Popen(
                [str(binary), "-c", str(cfg_path), "serve"],
                cwd=str(p4),
                env=child_env,
                stdout=sp.DEVNULL,
                stderr=sp.DEVNULL,
            )
            worker3.daemon_proc = proc
            assert worker3.interrupted.wait(timeout=20.0), (
                f"monarr-archive never interrupted: seen_ops={worker3.seen_ops} "
                f"worker_fault={worker3.fault.is_set()} daemon_exit={proc.poll()}"
            )
            rc3 = proc.wait(timeout=15)
            proc = None
            assert rc3 is not None and not worker3.fault.is_set()
        assert list(dl_dir.rglob(mkv_name)) == []

        # Boot 4: Direct OS sandbox (worker_dir = None), ALL articles forbidden, verify clean completion.
        phase = "phase4_boot4_direct_sandbox_complete"
        web_port = _ephemeral_port()
        _write_config(
            cfg_path,
            data_dir,
            db_path,
            dl_dir,
            web_port,
            admin_token,
            compat_key,
            MAX_BODY_WIRE_BYTES * 20,
            servers,
            processing_cfg={"enabled": True, "repair": True, "worker_dir": None},
        )
        proc = _start_daemon(binary, cfg_path, p4, child_env, web_port, fault)

        def _p4_done():
            rc = proc.poll()
            assert rc is None, f"daemon_exit={rc}"
            st, data = _http(web_port, "GET", "/api/v1/transfers", headers=bearer)
            assert st == 200
            rows = json.loads(data)["transfers"]
            return rows[0] if len(rows) == 1 and rows[0].get("state") == "completed" else None

        _wait(_p4_done, fault, seconds=25.0)
        _stop_daemon(proc, kill=False)
        proc = None
        assert not fault.is_set()

        expected_counts = {
            b"<p4z1@fixture.invalid>": 1,
            b"<p4z2@fixture.invalid>": 2,  # 1 interrupted Boot 1 hold + 1 Boot 2 completion (0 refetches on Boots 3-4)
            b"<p4idx@fixture.invalid>": 1,
            b"<p4vol@fixture.invalid>": 1,
        }
        for aid, want in expected_counts.items():
            got = nntp.count(aid)
            assert got == want, f"unexpected count for {aid!r}: got={got} want={want}"

        matches = list(dl_dir.rglob(mkv_name))
        assert len(matches) == 1, f"expected 1 promoted MKV, got {matches}"
        assert hashlib.sha256(matches[0].read_bytes()).hexdigest() == expected_mkv_sha
        assert _query_ro(db_path, "SELECT removed, manifest IS NOT NULL FROM usenet_jobs") == [(0, 1)]
        print(
            f"PASS phase4_continuity counts={{z1:{nntp.count(b'<p4z1@fixture.invalid>')},"
            f"z2:{nntp.count(b'<p4z2@fixture.invalid>')},idx:{nntp.count(b'<p4idx@fixture.invalid>')},"
            f"vol:{nntp.count(b'<p4vol@fixture.invalid>')}}}",
            flush=True,
        )


if __name__ == "__main__":
    main()
