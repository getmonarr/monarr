#!/usr/bin/env python3
"""Offline P08-F paired real SABnzbd 5.1.3 and Monarr --dedicated client proof.

Stdlib-only black-box verification in the Linux nonroot network-none /work
sandbox using the same public POST-only body-key client against both real
SABnzbd 5.1.3 and Monarr (--dedicated) with synthetic loopback NNTP/yEnc.

Usage:
    python3 scripts/verify_sab_reference_compat.py --disposable
"""

import contextlib
import hashlib
import http.client
import io
import json
import os
import re
import secrets
import socket
import socketserver
import subprocess as sp
import sys
import tempfile
import threading
import urllib.parse
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_downloader_rotation as vdr
import verify_native_provider as vnp
import verify_sab_export as vse
import verify_sab_loopback as vs

MAX_RESPONSE_BYTES = 1024 * 1024
HTTP_TIMEOUT_SECS = 10
CLIENT_ROOT = "/imports"
SAB_NZO_RE = re.compile(r"^SABnzbd_nzo_[A-Za-z0-9_-]+$")


class StageError(RuntimeError):
    """Sanitized failure carrying only a stage identifier."""

    def __init__(self, stage, *, leak_field=None, leak_class=None):
        super().__init__(stage)
        self.leak_field = leak_field
        self.leak_class = leak_class


def require(cond, stage):
    if not cond:
        raise StageError(stage)


DIAG_CATEGORIES = frozenset(
    {
        "terminal_failed",
        "shape_error",
        "leak_error",
        "duplicate_slot",
        "nntp_fault",
        "proc_exited",
        "http_or_json_error",
        "nntp_timeout",
        "read_timeout",
    }
)

KNOWN_HISTORY_FIELDS = frozenset(
    {
        "action_line",
        "archive",
        "bytes",
        "category",
        "completed",
        "completename",
        "completeness",
        "day_size",
        "download_time",
        "downloaded",
        "duplicate_key",
        "fail_message",
        "has_rating",
        "id",
        "last_history_update",
        "loaded",
        "md5sum",
        "meta",
        "month_size",
        "name",
        "noofslots",
        "nzb_name",
        "nzo_id",
        "password",
        "path",
        "postproc_time",
        "pp",
        "ppsize",
        "report",
        "retry",
        "script",
        "script_line",
        "script_log",
        "series",
        "show_details",
        "size",
        "stage_log",
        "status",
        "storage",
        "total_size",
        "url",
        "url_info",
        "version",
        "week_size",
    }
)

LEAK_SENTINEL_CLASSES = frozenset(
    {
        "sqlite_magic",
        "secret",
        "protected_path",
        "fixture_id",
        "ref_protected_root",
        "unknown_sentinel",
    }
)


class _CompatNntpHandler(socketserver.StreamRequestHandler):
    def handle(self):
        srv = self.server.provider
        write = self.wfile.write
        flush = self.wfile.flush
        prior_430_seg2 = False
        srv.record_connect()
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
                    srv.record_cmd("quit")
                    write(b"205 Bye\r\n")
                    flush()
                    return
                if cmd in (b"BODY", b"ARTICLE"):
                    srv.record_cmd("body" if cmd == b"BODY" else "article")
                    aid = args[0] if len(args) == 1 else b""
                    mode, payload = srv.next_body(aid, prior_430=prior_430_seg2)
                    if mode == "ok":
                        if cmd == b"BODY":
                            write(b"222 0 " + aid + b" body\r\n" + payload + b".\r\n")
                        else:
                            write(
                                b"220 0 "
                                + aid
                                + b" article\r\nMessage-ID: "
                                + aid
                                + b"\r\nSubject: fixture\r\n\r\n"
                                + payload
                                + b".\r\n"
                            )
                        flush()
                    elif mode == "trunc":
                        if cmd == b"BODY":
                            write(b"222 0 " + aid + b" body\r\n" + payload)
                        else:
                            write(
                                b"220 0 "
                                + aid
                                + b" article\r\nMessage-ID: "
                                + aid
                                + b"\r\n\r\n"
                                + payload
                            )
                        flush()
                        return
                    else:
                        if aid == b"<seg2@fixture.invalid>":
                            prior_430_seg2 = True
                        write(b"430 absent\r\n")
                        flush()
                elif cmd == b"STAT":
                    srv.record_cmd("stat")
                    aid = args[0] if len(args) == 1 else b""
                    if srv.has_ok_rule(aid):
                        write(b"223 0 " + aid + b" status\r\n")
                    else:
                        write(b"430 absent\r\n")
                    flush()
                elif cmd == b"HEAD":
                    srv.record_cmd("head")
                    aid = args[0] if len(args) == 1 else b""
                    if srv.has_ok_rule(aid):
                        write(b"221 0 " + aid + b" head\r\nMessage-ID: " + aid + b"\r\n\r\n.\r\n")
                    else:
                        write(b"430 absent\r\n")
                    flush()
                elif cmd == b"CAPABILITIES":
                    srv.record_cmd("capabilities")
                    write(b"101 Capabilities\r\nVERSION 2\r\nREADER\r\n.\r\n")
                    flush()
                elif cmd == b"MODE":
                    srv.record_cmd("mode")
                    write(b"200 reader mode\r\n")
                    flush()
                elif cmd == b"DATE":
                    srv.record_cmd("date")
                    write(b"111 20261212000000\r\n")
                    flush()
                elif cmd == b"GROUP":
                    srv.record_cmd("group")
                    group_name = args[0] if len(args) == 1 else b"alt.binaries.test"
                    write(b"211 1 1 1 " + group_name + b"\r\n")
                    flush()
                else:
                    srv.record_cmd("unknown")
                    write(b"500 unknown\r\n")
                    flush()
        except OSError:
            pass
        except Exception:
            srv.fault.set()


class _CompatNntpServer(vnp._NntpServer):
    def __init__(self, fault: threading.Event):
        super().__init__(fault)
        self._tcp.RequestHandlerClass = _CompatNntpHandler
        self._diag = {
            "connected": False,
            "cmds": 0,
            "group": 0,
            "stat": 0,
            "head": 0,
            "body": 0,
            "article": 0,
            "unknown": 0,
        }

    def record_connect(self):
        with self._lock:
            self._diag["connected"] = True

    def record_cmd(self, name):
        with self._lock:
            self._diag["cmds"] += 1
            if name in self._diag:
                self._diag[name] += 1

    def has_ok_rule(self, aid: bytes) -> bool:
        with self._lock:
            rule = self._rules.get(aid)
            return rule is not None and rule[0] == "ok"

    def diag_snapshot(self):
        with self._lock:
            return {
                **self._diag,
                "hits": sum(self._counts.values()),
                "fault": self.fault.is_set(),
            }


_HISTORY_STAGE_CATEGORIES = {
    "history_failed": "terminal_failed",
    "history_shape": "shape_error",
    "history_dup": "duplicate_slot",
    "nntp_fault": "nntp_fault",
    "proc_exited": "proc_exited",
}

_NNTP_DIAG_BOOL_KEYS = ("connected", "fault")
_NNTP_DIAG_INT_KEYS = ("cmds", "group", "stat", "head", "body", "article", "unknown", "hits")


def _classify_history_stage(stage, label, nntp_hits):
    if stage.endswith("_leak"):
        return "leak_error"
    if stage == f"{label}_history_complete":
        return "nntp_timeout" if nntp_hits == 0 else "read_timeout"
    prefix = f"{label}_"
    if stage.startswith(prefix):
        cat = _HISTORY_STAGE_CATEGORIES.get(stage[len(prefix) :])
        if cat is not None:
            return cat
    return "http_or_json_error"


def _nntp_diag_snapshot(nntp, fault):
    if hasattr(nntp, "diag_snapshot"):
        return nntp.diag_snapshot()
    hits = int(nntp.total_counts())
    return {
        "connected": hits > 0,
        "cmds": hits,
        "group": 0,
        "stat": 0,
        "head": 0,
        "body": hits,
        "article": 0,
        "unknown": 0,
        "hits": hits,
        "fault": bool(fault.is_set()),
    }


def _format_nntp_diag_fields(snap):
    parts = [f"nntp_connected={bool(snap['connected'])}"]
    parts.extend(f"nntp_{k}={int(snap[k])}" for k in _NNTP_DIAG_INT_KEYS)
    parts.append(f"nntp_fault={bool(snap['fault'])}")
    return " ".join(parts)


def wait_completed_history(client, *, label, proc, nntp, fault, timeout=25.0):
    def poll_completed_history():
        require(proc.poll() is None, f"{label}_proc_exited")
        require(not fault.is_set(), f"{label}_nntp_fault")
        h_obj, _ = client.post_json([("mode", "history"), ("output", "json")], f"{label}_history")
        hist = h_obj.get("history")
        require(isinstance(hist, dict), f"{label}_history_shape")
        slots = hist.get("slots")
        require(isinstance(slots, list), f"{label}_history_shape")
        require(len(slots) <= 1, f"{label}_history_dup")
        if len(slots) == 1:
            slot = slots[0]
            require(isinstance(slot, dict), f"{label}_history_shape")
            status = slot.get("status")
            require(isinstance(status, str), f"{label}_history_shape")
            if status == "Completed":
                loaded = slot.get("loaded")
                storage = slot.get("storage")
                require(isinstance(loaded, bool), f"{label}_history_shape")
                require(isinstance(storage, str), f"{label}_history_shape")
                if not loaded and storage:
                    return slot
                return None
            if status in ("Failed", "Deleted"):
                raise StageError(f"{label}_history_failed")
        return None

    try:
        return wait_stage(poll_completed_history, timeout=timeout, stage=f"{label}_history_complete")
    except StageError as exc:
        stage = str(exc)
        snap = _nntp_diag_snapshot(nntp, fault)
        category = _classify_history_stage(stage, label, int(snap["hits"]))
        if category not in DIAG_CATEGORIES:
            category = "http_or_json_error"
        leak_extra = ""
        if exc.leak_field in KNOWN_HISTORY_FIELDS or exc.leak_field == "unknown_field":
            if exc.leak_class in LEAK_SENTINEL_CLASSES:
                leak_extra = f" leak_field={exc.leak_field} leak_class={exc.leak_class}"
        print(
            f"DIAG stage={stage} category={category} {_format_nntp_diag_fields(snap)}{leak_extra}",
            flush=True,
        )
        raise


def wait_stage(fn, *, timeout, stage):
    try:
        return vb.wait_for(fn, timeout=timeout)
    except TimeoutError as exc:
        raise StageError(stage) from exc


def is_exact_uuid4(value):
    """Return True iff value is a canonical lowercase RFC 4122 UUID v4 string."""
    if not isinstance(value, str):
        return False
    try:
        parsed = uuid.UUID(value)
    except ValueError:
        return False
    return parsed.variant == uuid.RFC_4122 and parsed.version == 4 and str(parsed) == value


def validate_nzo_id(nzo_id, *, redacted_names, label):
    """Validate nzo_id shape: legacy SABnzbd_nzo_<int> for Monarr, UUID4 for pinned 5.1.3."""
    stage = f"{label}_nzo_id"
    if redacted_names:
        require(isinstance(nzo_id, str) and bool(SAB_NZO_RE.fullmatch(nzo_id)), stage)
        try:
            vdr.parse_sab_nzo_id(nzo_id)
        except (AssertionError, ValueError) as exc:
            raise StageError(stage) from exc
    else:
        # Pinned SABnzbd 5.1.3 (nzbqueue.py) assigns nzo.nzo_id = str(uuid.uuid4()).
        require(is_exact_uuid4(nzo_id), stage)


def _is_strict_subpath(path_str, root_dir):
    if not isinstance(path_str, str) or not path_str:
        return False
    path = Path(path_str)
    if not path.is_absolute() or ".." in path.parts or path == root_dir:
        return False
    try:
        path.relative_to(root_dir)
        return True
    except ValueError:
        return False


def _classify_sentinel(sentinel, *, is_ref_root=False):
    if is_ref_root:
        return "ref_protected_root"
    if not isinstance(sentinel, str) or not sentinel:
        return "unknown_sentinel"
    if sentinel.startswith("/"):
        return "protected_path"
    if "@" in sentinel and "fixture" in sentinel:
        return "fixture_id"
    return "secret"


def _value_has_leak(val, sentinels, *, check_sqlite):
    if isinstance(val, str):
        val_text = val
    else:
        try:
            val_text = json.dumps(val, ensure_ascii=False)
        except (TypeError, ValueError):
            return False
    if check_sqlite and vb.SQLITE_MAGIC in val_text.encode("utf-8", errors="replace"):
        return True
    return any(s and s in val_text for s in sentinels)


def _diagnose_leak(raw_bytes, sentinels, stage, *, is_ref_root=False):
    check_sqlite = vb.SQLITE_MAGIC in raw_bytes
    if check_sqlite:
        leak_class = "sqlite_magic"
    else:
        text = raw_bytes.decode("utf-8", errors="replace")
        matched = next((s for s in sentinels if s and s in text), None)
        leak_class = (
            _classify_sentinel(matched, is_ref_root=is_ref_root)
            if matched
            else "unknown_sentinel"
        )
    if leak_class not in LEAK_SENTINEL_CLASSES:
        leak_class = "unknown_sentinel"

    if "history" in stage:
        try:
            obj = json.loads(raw_bytes.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            obj = None
        if isinstance(obj, dict) and isinstance(obj.get("history"), dict):
            hist = obj["history"]
            slots = hist.get("slots")
            if isinstance(slots, list):
                for slot in slots:
                    if isinstance(slot, dict):
                        for key, val in slot.items():
                            if _value_has_leak(val, sentinels, check_sqlite=check_sqlite):
                                return (
                                    key if key in KNOWN_HISTORY_FIELDS else "unknown_field",
                                    leak_class,
                                )
            for key, val in hist.items():
                if key == "slots":
                    continue
                if _value_has_leak(val, sentinels, check_sqlite=check_sqlite):
                    return (
                        key if key in KNOWN_HISTORY_FIELDS else "unknown_field",
                        leak_class,
                    )
    return "unknown_field", leak_class


class SabPostClient:
    """Public POST-only body-key SABnzbd client with no peer headers."""

    def __init__(
        self,
        port,
        api_path,
        api_key,
        secrets_and_paths,
        *,
        ref_complete_root=None,
        ref_incomplete_root=None,
        ref_protected_roots=(),
    ):
        self.port = port
        self.api_path = api_path
        self.api_key = api_key
        self.secrets_and_paths = tuple(secrets_and_paths)
        self.ref_complete_root = (
            Path(ref_complete_root) if ref_complete_root is not None else None
        )
        self.ref_incomplete_root = (
            Path(ref_incomplete_root) if ref_incomplete_root is not None else None
        )
        self.ref_protected_roots = tuple(ref_protected_roots)

    def _assert_no_leaks(self, data_bytes, sentinels, stage, *, is_ref_root=False):
        try:
            vb.assert_no_leaks(data_bytes, sentinels)
        except AssertionError as exc:
            leak_field, leak_class = _diagnose_leak(
                data_bytes, sentinels, stage, is_ref_root=is_ref_root
            )
            raise StageError(
                f"{stage}_leak", leak_field=leak_field, leak_class=leak_class
            ) from exc

    def _redact_ref_history_paths(self, raw):
        try:
            obj = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            return raw
        if not (
            isinstance(obj, dict)
            and isinstance(obj.get("history"), dict)
            and isinstance(obj["history"].get("slots"), list)
        ):
            return raw
        sanitized_slots = []
        for slot in obj["history"]["slots"]:
            if isinstance(slot, dict):
                slot_copy = dict(slot)
                for field, allowed_root, tag in (
                    ("storage", self.ref_complete_root, "<ref_storage>"),
                    ("path", self.ref_incomplete_root, "<ref_incomplete>"),
                ):
                    val = slot_copy.get(field)
                    if allowed_root is not None and _is_strict_subpath(val, allowed_root):
                        rel = Path(val).relative_to(allowed_root).as_posix()
                        slot_copy[field] = f"{tag}/{rel}"
                sanitized_slots.append(slot_copy)
            else:
                sanitized_slots.append(slot)
        sanitized_hist = dict(obj["history"])
        sanitized_hist["slots"] = sanitized_slots
        sanitized_obj = dict(obj)
        sanitized_obj["history"] = sanitized_hist
        return json.dumps(sanitized_obj, ensure_ascii=False).encode("utf-8")

    def _check_response_leaks(self, raw, stage, *, allow_ref_storage=False):
        check_bytes = self._redact_ref_history_paths(raw) if allow_ref_storage else raw
        self._assert_no_leaks(
            check_bytes, self.secrets_and_paths, stage, is_ref_root=False
        )
        if self.ref_protected_roots:
            self._assert_no_leaks(
                check_bytes, self.ref_protected_roots, stage, is_ref_root=True
            )

    def _post(self, body, content_type, stage, *, allow_ref_storage=False):
        conn = http.client.HTTPConnection(vb.HOST, self.port, timeout=HTTP_TIMEOUT_SECS)
        try:
            conn.request("POST", self.api_path, body=body, headers={"Content-Type": content_type})
            resp = conn.getresponse()
            raw = resp.read(MAX_RESPONSE_BYTES + 1)
            require(len(raw) <= MAX_RESPONSE_BYTES, f"{stage}_oversize")
            headers = {k.lower(): v for k, v in resp.getheaders()}
        except StageError:
            raise
        except (OSError, http.client.HTTPException) as exc:
            raise StageError(stage) from exc
        finally:
            conn.close()
        self._check_response_leaks(raw, stage, allow_ref_storage=allow_ref_storage)
        return resp.status, raw, headers

    def post_form(self, fields, stage, *, expected=(200,), api_key=None):
        key = self.api_key if api_key is None else api_key
        body = urllib.parse.urlencode([("apikey", key), *fields], doseq=True).encode("utf-8")
        allow_ref_storage = self.ref_complete_root is not None and any(
            k == "mode" and v == "history" for k, v in fields
        )
        status, raw, headers = self._post(
            body,
            "application/x-www-form-urlencoded",
            stage,
            allow_ref_storage=allow_ref_storage,
        )
        require(status in expected, stage)
        return status, raw, headers

    def post_json(self, fields, stage, *, api_key=None):
        _, raw, headers = self.post_form(fields, stage, expected=(200,), api_key=api_key)
        try:
            obj = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise StageError(f"{stage}_json") from exc
        require(isinstance(obj, dict), f"{stage}_json")
        return obj, headers

    def post_multipart(self, parts, stage, *, expected=(200,)):
        boundary, body = vs.encode_multipart(parts)
        status, raw, headers = self._post(
            body, f"multipart/form-data; boundary={boundary}", stage
        )
        require(status in expected, stage)
        return status, raw, headers

    def post_multipart_lost_response(self, parts, stage):
        boundary, body = vs.encode_multipart(parts)
        req = (
            f"POST {self.api_path} HTTP/1.1\r\n"
            f"Host: {vb.HOST}:{self.port}\r\n"
            f"Content-Type: multipart/form-data; boundary={boundary}\r\n"
            f"Content-Length: {len(body)}\r\n"
            f"Connection: close\r\n"
            f"\r\n"
        ).encode("ascii") + body
        try:
            with socket.create_connection((vb.HOST, self.port), timeout=HTTP_TIMEOUT_SECS) as sock:
                sock.sendall(req)
                first = sock.recv(1)
                require(bool(first), stage)
        except StageError:
            raise
        except OSError as exc:
            raise StageError(stage) from exc


def validate_sandbox_env():
    require(
        __debug__
        and sys.flags.optimize == 0
        and sys.platform == "linux"
        and hasattr(os, "geteuid")
        and os.geteuid() != 0
        and Path.cwd() == Path("/work")
        and sys.argv[1:] == ["--disposable"],
        "sandbox_args",
    )
    try:
        net_ifaces = socket.if_nameindex()
        net_dev = [
            line.split(":")[0].strip()
            for line in Path("/proc/net/dev").read_text(encoding="utf-8").splitlines()[2:]
        ]
        net_route = [
            line.split()[0]
            for line in Path("/proc/net/route").read_text(encoding="utf-8").splitlines()[1:]
        ]
    except OSError as exc:
        raise StageError("sandbox_net") from exc
    require(
        net_ifaces == [(1, "lo")]
        and net_dev == ["lo"]
        and all(iface == "lo" for iface in net_route),
        "sandbox_net",
    )
    require(
        Path("/work/app/sabnzbd/SABnzbd.py").is_file() and Path("/work/monarr").is_file(),
        "sandbox_binaries",
    )


def build_sandbox_env(root):
    home_dir = root / "home"
    tmp_dir = root / "tmp"
    for folder in (home_dir, tmp_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)
    env = {
        k: os.environ[k]
        for k in ("PYTHONPATH", "PYTHONHOME", "LD_LIBRARY_PATH")
        if k in os.environ
    }
    env.update(
        HOME=str(home_dir),
        TMPDIR=str(tmp_dir),
        PATH="/work/refbin:" + os.environ.get("PATH", "/usr/bin:/bin"),
        LANG="C.UTF-8",
        LC_ALL="C",
    )
    return env


def write_sab_ini(sab_root, sab_port, sab_key, nzb_key, nntp_port):
    for sub in ("incomplete", "complete", "admin", "logs"):
        folder = sab_root / sub
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)
    ini_path = sab_root / "test.ini"
    ini_path.write_text(
        f"""[misc]
host = {vb.HOST}
port = {sab_port}
url_base = ""
api_key = {sab_key}
nzb_key = {nzb_key}
auto_browser = 0
check_new_rel = 0
enable_https = 0
ipv6_hosting = 0
inet_exposure = 0
download_dir = {sab_root}/incomplete
complete_dir = {sab_root}/complete
admin_dir = {sab_root}/admin
log_dir = {sab_root}/logs
download_free = 0
enable_tv_sorting = 0
language = en
[servers]
[[loopback]]
name = loopback
host = {vb.HOST}
port = {nntp_port}
connections = 1
enable = 1
ssl = 0
priority = 0
[categories]
[[*]]
name = *
order = 0
pp = 0
script = None
priority = 0
[[tv]]
name = tv
order = 2
dir = tv
pp = 0
""",
        encoding="utf-8",
    )
    os.chmod(ini_path, 0o600)
    return ini_path


def boot_sab_daemon(sab_root, ini_path, sab_port, sab_key, env, log_path, active_children):
    try:
        fd = os.open(log_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "wb") as log_fh:
            proc = sp.Popen(
                [
                    sys.executable,
                    "-Bu",
                    "/work/app/sabnzbd/SABnzbd.py",
                    "--new",
                    "-f",
                    str(ini_path),
                    "-s",
                    f"{vb.HOST}:{sab_port}",
                    "-b",
                    "0",
                    "--disable-file-log",
                    "--console",
                ],
                env=env,
                cwd=str(sab_root),
                stdin=sp.DEVNULL,
                stdout=log_fh,
                stderr=sp.STDOUT,
            )
    except OSError as exc:
        raise StageError("sab_boot") from exc
    active_children.append(proc)
    probe = SabPostClient(sab_port, "/api", sab_key, ())

    def alive():
        require(proc.poll() is None, "sab_exited")
        try:
            ver, _ = probe.post_json([("mode", "version"), ("output", "json")], "sab_boot")
        except StageError:
            return False
        return ver.get("version") == "5.1.3"

    wait_stage(alive, timeout=35.0, stage="sab_boot")
    return proc


def assert_no_symlinks_under(base_dir, target_path, stage):
    cur = target_path
    while True:
        require(not cur.is_symlink(), stage)
        if cur == base_dir:
            return
        parent = cur.parent
        require(parent != cur, stage)
        cur = parent


def verify_sab_storage(sab_complete_dir, storage_str, expected_sha256, payload, media_name):
    tv_raw = sab_complete_dir / "tv"
    require(tv_raw.is_dir() and not tv_raw.is_symlink(), "sab_storage_root")
    tv_dir = tv_raw.resolve()
    require(tv_dir.is_dir() and not tv_dir.is_symlink(), "sab_storage_root")
    storage_path = Path(storage_str)
    require(storage_path.is_absolute(), "sab_storage_abs")
    require(".." not in storage_path.parts, "sab_storage_bound")
    try:
        storage_path.relative_to(tv_dir)
    except ValueError as exc:
        raise StageError("sab_storage_bound") from exc
    assert_no_symlinks_under(tv_dir, storage_path, "sab_storage_symlink")
    if storage_path.is_dir():
        entries = list(storage_path.iterdir())
        require(len(entries) == 1 and entries[0].name == media_name, "sab_storage_entries")
        exported_file = entries[0]
    else:
        require(storage_path.is_file() and storage_path.name == media_name, "sab_storage_file")
        exported_file = storage_path
    require(exported_file.is_file() and not exported_file.is_symlink(), "sab_storage_symlink")
    raw = exported_file.read_bytes()
    require(
        raw == payload and hashlib.sha256(raw).hexdigest() == expected_sha256,
        "sab_storage_bytes",
    )


def verify_monarr_storage(export_dir, storage_str, expected_sha256, payload, media_name):
    prefix = f"{CLIENT_ROOT}/monarr-"
    require(storage_str.startswith(prefix), "monarr_storage_prefix")
    leaf = storage_str[len(CLIENT_ROOT) + 1 :]
    require(
        leaf.startswith("monarr-") and "/" not in leaf and len(leaf) == len("monarr-") + 32,
        "monarr_storage_leaf",
    )
    require(export_dir.is_dir() and not export_dir.is_symlink(), "monarr_export_dir")
    entries = list(export_dir.iterdir())
    require(len(entries) == 1 and entries[0].name == leaf, "monarr_export_entries")
    leaf_dir = export_dir / leaf
    require(leaf_dir.is_dir() and not leaf_dir.is_symlink(), "monarr_export_symlink")
    files = list(leaf_dir.iterdir())
    require(len(files) == 1 and files[0].name == media_name, "monarr_export_files")
    exported_file = leaf_dir / media_name
    require(exported_file.is_file() and not exported_file.is_symlink(), "monarr_export_symlink")
    raw = exported_file.read_bytes()
    require(
        raw == payload and hashlib.sha256(raw).hexdigest() == expected_sha256,
        "monarr_export_bytes",
    )


def run_paired_proof(
    client,
    *,
    label,
    proc,
    nntp,
    fault,
    nzb_bytes,
    stale_nzb,
    title,
    media_name,
    mid,
    payload,
    expected_sha256,
    wrong_key,
    storage_check,
    redacted_names,
):
    ver_obj, _ = client.post_json([("mode", "version"), ("output", "json")], f"{label}_version")
    if redacted_names:
        try:
            vse.assert_sab_version(ver_obj, dedicated=True)
        except AssertionError as exc:
            raise StageError(f"{label}_version") from exc
    else:
        require(ver_obj.get("version") == "5.1.3", f"{label}_version")

    q0, _ = client.post_json([("mode", "queue"), ("output", "json")], f"{label}_init_queue")
    h0, _ = client.post_json([("mode", "history"), ("output", "json")], f"{label}_init_history")
    require(
        isinstance(q0.get("queue"), dict)
        and q0["queue"].get("slots") == []
        and isinstance(h0.get("history"), dict)
        and h0["history"].get("slots") == [],
        f"{label}_init_empty",
    )

    upload_parts = [
        ("apikey", client.api_key),
        ("mode", "addfile"),
        ("cat", "tv"),
        ("priority", "-2"),
        ("output", "json"),
        ("name", f"{title}.nzb", nzb_bytes, "application/x-nzb"),
    ]
    client.post_multipart_lost_response(upload_parts, f"{label}_lost_addfile")

    def poll_queue_once():
        require(proc.poll() is None, f"{label}_proc_exited")
        try:
            q_obj, _ = client.post_json([("mode", "queue"), ("output", "json")], f"{label}_queue")
        except StageError:
            return None
        queue = q_obj.get("queue")
        require(isinstance(queue, dict), f"{label}_queue_shape")
        slots = queue.get("slots")
        require(isinstance(slots, list), f"{label}_queue_shape")
        if len(slots) == 1:
            return q_obj
        require(len(slots) == 0, f"{label}_queue_dup")
        return None

    q_obj = wait_stage(poll_queue_once, timeout=20.0, stage=f"{label}_queue_reconcile")
    require(isinstance(q_obj["queue"].get("paused"), bool) and not q_obj["queue"]["paused"], f"{label}_queue_paused")
    qrow = q_obj["queue"]["slots"][0]
    require(isinstance(qrow, dict), f"{label}_queue_slot")
    nzo_id = qrow.get("nzo_id")
    validate_nzo_id(nzo_id, redacted_names=redacted_names, label=label)
    require(qrow.get("status") == "Paused", f"{label}_queue_status")
    require(qrow.get("cat") == "tv", f"{label}_queue_cat")
    q_fname = qrow.get("filename")
    require(isinstance(q_fname, str) and bool(q_fname), f"{label}_queue_filename")
    if redacted_names:
        require(q_fname.startswith("monarr_") and title not in q_fname, f"{label}_queue_redaction")
    else:
        require(not q_fname.startswith("monarr_"), f"{label}_queue_prefix")

    # Idempotent queue readback without a second addfile write.
    q_again, _ = client.post_json([("mode", "queue"), ("output", "json")], f"{label}_queue_repeat")
    require(
        len(q_again.get("queue", {}).get("slots", [])) == 1
        and q_again["queue"]["slots"][0].get("nzo_id") == nzo_id,
        f"{label}_queue_repeat",
    )
    require(not fault.is_set() and nntp.total_counts() == 0, f"{label}_paused_nntp")

    # Wrong key rejected on fresh add.
    bad_parts = [
        ("apikey", wrong_key),
        ("mode", "addfile"),
        ("cat", "tv"),
        ("priority", "-2"),
        ("output", "json"),
        ("name", "stale.nzb", stale_nzb, "application/x-nzb"),
    ]
    bad_status, bad_raw, _ = client.post_multipart(
        bad_parts, f"{label}_wrong_key_add", expected=(200, 401, 403)
    )
    if bad_status == 200:
        try:
            bad_obj = json.loads(bad_raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise StageError(f"{label}_wrong_key_json") from exc
        require(
            isinstance(bad_obj, dict)
            and bad_obj.get("status") is False
            and not bad_obj.get("nzo_ids"),
            f"{label}_wrong_key_add",
        )
    q_after_bad, _ = client.post_json(
        [("mode", "queue"), ("output", "json")], f"{label}_queue_after_bad"
    )
    require(
        len(q_after_bad.get("queue", {}).get("slots", [])) == 1
        and q_after_bad["queue"]["slots"][0].get("nzo_id") == nzo_id
        and nntp.total_counts() == 0,
        f"{label}_wrong_key_side_effect",
    )

    # Resume single paused job and wait for single completed history.
    res_obj, _ = client.post_json(
        [("mode", "queue"), ("name", "resume"), ("value", nzo_id), ("output", "json")],
        f"{label}_resume",
    )
    require(res_obj.get("status") is True and res_obj.get("nzo_ids") == [nzo_id], f"{label}_resume")

    hrow = wait_completed_history(
        client, label=label, proc=proc, nntp=nntp, fault=fault, timeout=25.0
    )
    require(hrow.get("nzo_id") == nzo_id, f"{label}_history_id")
    require(hrow.get("status") == "Completed", f"{label}_history_status")
    require(hrow.get("category") == "tv", f"{label}_history_cat")
    h_name = hrow.get("name")
    require(isinstance(h_name, str) and bool(h_name), f"{label}_history_name")
    require(isinstance(hrow.get("bytes"), int) and hrow["bytes"] == len(payload), f"{label}_history_bytes")
    require(isinstance(hrow.get("loaded"), bool) and hrow["loaded"] is False, f"{label}_history_loaded")
    require(
        isinstance(hrow.get("fail_message"), str) and hrow["fail_message"] == "",
        f"{label}_history_fail_msg",
    )
    require(
        isinstance(hrow.get("completed"), int) and hrow["completed"] > 0,
        f"{label}_history_completed",
    )
    storage = hrow.get("storage")
    require(isinstance(storage, str) and bool(storage), f"{label}_history_storage")

    if redacted_names:
        require(
            h_name.startswith("monarr_") and title not in h_name and title not in storage,
            f"{label}_history_redaction",
        )
    else:
        require(
            not h_name.startswith("monarr_")
            and title in h_name
            and not storage.startswith(f"{CLIENT_ROOT}/monarr-"),
            f"{label}_history_prefix",
        )

    # Idempotent history readback and empty queue after completion.
    h_again, _ = client.post_json([("mode", "history"), ("output", "json")], f"{label}_history_repeat")
    h_again_slots = h_again.get("history", {}).get("slots", [])
    require(
        len(h_again_slots) == 1
        and h_again_slots[0].get("nzo_id") == nzo_id
        and h_again_slots[0].get("storage") == storage,
        f"{label}_history_repeat",
    )
    q_done, _ = client.post_json([("mode", "queue"), ("output", "json")], f"{label}_queue_done")
    require(q_done.get("queue", {}).get("slots") == [], f"{label}_queue_done")
    require(
        not fault.is_set()
        and nntp.total_counts() == 1
        and nntp.count(f"<{mid}>".encode("ascii")) == 1,
        f"{label}_nntp_counts",
    )

    storage_check(storage, expected_sha256, payload, media_name)
    return {
        "nzo_id": nzo_id,
        "nzo_id_kind": "sabnzbd_nzo_int" if redacted_names else "uuid4",
        "status": hrow["status"],
        "category": hrow["category"],
        "bytes": hrow["bytes"],
        "redacted": redacted_names,
    }


def main():
    validate_sandbox_env()
    os.umask(0o077)

    active_children = []
    nntp_servers = []
    root = None
    try:
        root = Path(tempfile.mkdtemp(prefix="sab-ref-compat-", dir="/work")).resolve()
        os.chmod(root, 0o700)
        env = build_sandbox_env(root)

        sab_root = root / "sab_profile"
        monarr_root = root / "monarr_profile"
        export_dir = monarr_root / "export"
        db_path = monarr_root / "data" / "monarr.db"
        for folder in (sab_root, monarr_root, export_dir):
            folder.mkdir(mode=0o700, exist_ok=True)
            os.chmod(folder, 0o700)

        title = "Noche.S01E01"
        media_name = "Noche.S01E01.mkv"
        mid = "seg1@fixture.invalid"
        payload = b"monarr-sab-reference-compat-payload-0123456789"
        expected_sha256 = hashlib.sha256(payload).hexdigest()
        nzb_bytes = vnp._build_nzb([(media_name, mid, payload)])
        stale_nzb = vnp._build_nzb(
            [("Stale.S01E01.mkv", "stale@fixture.invalid", b"stale-payload")]
        )

        sab_key = secrets.token_hex(24)
        nzb_key = secrets.token_hex(16)
        monarr_key = secrets.token_hex(24)
        wrong_key = secrets.token_hex(24)
        auth_token = secrets.token_hex(32)
        sab_secrets_and_paths = [
            sab_key,
            nzb_key,
            monarr_key,
            wrong_key,
            auth_token,
            str(monarr_root),
            str(export_dir),
            str(sab_root / "incomplete"),
            str(sab_root / "admin"),
            str(sab_root / "logs"),
            str(sab_root / "test.ini"),
            str(root / "home"),
            str(root / "tmp"),
            str(root / "sab.log"),
            mid,
            "fixture@example.invalid",
        ]
        monarr_secrets_and_paths = [
            *sab_secrets_and_paths,
            str(root),
            str(sab_root),
            str(db_path),
        ]

        # 1. Real SABnzbd 5.1.3 proof.
        fault_sab = threading.Event()
        nntp_sab = _CompatNntpServer(fault_sab)
        nntp_servers.append(nntp_sab)
        nntp_sab.set_rules({f"<{mid}>".encode("ascii"): ("ok", vnp._yenc(payload, media_name))})

        sab_port = vb.free_loopback_port()
        sab_ini = write_sab_ini(sab_root, sab_port, sab_key, nzb_key, nntp_sab.port)
        sab_proc = boot_sab_daemon(
            sab_root, sab_ini, sab_port, sab_key, env, root / "sab.log", active_children
        )
        sab_client = SabPostClient(
            sab_port,
            "/api",
            sab_key,
            sab_secrets_and_paths,
            ref_complete_root=(sab_root / "complete").resolve(),
            ref_incomplete_root=(sab_root / "incomplete").resolve(),
            ref_protected_roots=(str(root), str(sab_root)),
        )
        sab_summary = run_paired_proof(
            sab_client,
            label="sab",
            proc=sab_proc,
            nntp=nntp_sab,
            fault=fault_sab,
            nzb_bytes=nzb_bytes,
            stale_nzb=stale_nzb,
            title=title,
            media_name=media_name,
            mid=mid,
            payload=payload,
            expected_sha256=expected_sha256,
            wrong_key=wrong_key,
            storage_check=lambda s, sha, data, name: verify_sab_storage(
                sab_root / "complete", s, sha, data, name
            ),
            redacted_names=False,
        )
        vb.stop_monarr(sab_proc, active_children)
        nntp_sab.close()
        nntp_servers.remove(nntp_sab)
        print("PASS sabnzbd_5_1_3_paired_proof", flush=True)

        # 2. Monarr --dedicated proof using the same public POST-only body-key client.
        fault_monarr = threading.Event()
        nntp_monarr = _CompatNntpServer(fault_monarr)
        nntp_servers.append(nntp_monarr)
        nntp_monarr.set_rules({f"<{mid}>".encode("ascii"): ("ok", vnp._yenc(payload, media_name))})

        monarr_port = vb.free_loopback_port()
        monarr_log = monarr_root / "runtime.log"
        monarr_cfg = vse.write_sab_nntp_config(
            monarr_root,
            f"{vb.HOST}:{monarr_port}",
            auth_token,
            monarr_key,
            db_path,
            nntp_monarr.port,
            categories=("tv",),
            export_dir=export_dir,
            client_root=CLIENT_ROOT,
        )
        try:
            monarr_proc = vs.boot_monarr_logged(
                "/work/monarr", monarr_cfg, monarr_port, env, monarr_root, monarr_log, active_children
            )
        except Exception as exc:
            raise StageError("monarr_boot") from exc

        monarr_client = SabPostClient(
            monarr_port, "/sabnzbd/api", monarr_key, monarr_secrets_and_paths
        )
        monarr_summary = run_paired_proof(
            monarr_client,
            label="monarr",
            proc=monarr_proc,
            nntp=nntp_monarr,
            fault=fault_monarr,
            nzb_bytes=nzb_bytes,
            stale_nzb=stale_nzb,
            title=title,
            media_name=media_name,
            mid=mid,
            payload=payload,
            expected_sha256=expected_sha256,
            wrong_key=wrong_key,
            storage_check=lambda s, sha, data, name: verify_monarr_storage(
                export_dir, s, sha, data, name
            ),
            redacted_names=True,
        )
        vb.stop_monarr(monarr_proc, active_children)
        require(vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)], "monarr_sqlite")
        vs.assert_no_log_leaks(monarr_log, [auth_token, monarr_key, wrong_key, media_name, mid])
        nntp_monarr.close()
        nntp_servers.remove(nntp_monarr)
        print("PASS monarr_dedicated_paired_proof", flush=True)

        # 3. Compare shared idempotency semantics across both.
        # Intentional ID shape difference: pinned 5.1.3 uses canonical UUID4, Monarr uses SABnzbd_nzo_<int>.
        require(
            sab_summary["status"] == monarr_summary["status"] == "Completed"
            and sab_summary["category"] == monarr_summary["category"] == "tv"
            and sab_summary["bytes"] == monarr_summary["bytes"] == len(payload)
            and sab_summary["nzo_id_kind"] == "uuid4"
            and monarr_summary["nzo_id_kind"] == "sabnzbd_nzo_int"
            and sab_summary["redacted"] is False
            and monarr_summary["redacted"] is True,
            "paired_semantics_compare",
        )
        print("PASS all_sab_reference_compat_checks", flush=True)
        return 0
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        for srv in list(nntp_servers):
            try:
                srv.close()
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def run_self_tests():
    """Offline regression checks for nzo_id shape and reference storage leak boundaries."""
    valid_uuid4 = str(uuid.uuid4())
    validate_nzo_id(valid_uuid4, redacted_names=False, label="sab")
    for bad_ref_id in (
        valid_uuid4.upper(),
        valid_uuid4.replace("-", ""),
        str(uuid.uuid5(uuid.NAMESPACE_DNS, "monarr.invalid")),
        "SABnzbd_nzo_1",
        "",
        None,
    ):
        try:
            validate_nzo_id(bad_ref_id, redacted_names=False, label="sab")
        except StageError as exc:
            require(str(exc) == "sab_nzo_id", "self_test_ref_nzo_stage")
        else:
            raise StageError("self_test_ref_nzo_accept")

    validate_nzo_id("SABnzbd_nzo_42", redacted_names=True, label="monarr")
    for bad_monarr_id in (valid_uuid4, "SABnzbd_nzo_0", "SABnzbd_nzo_abc", ""):
        try:
            validate_nzo_id(bad_monarr_id, redacted_names=True, label="monarr")
        except StageError as exc:
            require(str(exc) == "monarr_nzo_id", "self_test_monarr_nzo_stage")
        else:
            raise StageError("self_test_monarr_nzo_accept")

    fake_root = Path("/tmp/sab-ref-selftest")
    fake_sab_root = fake_root / "sab_profile"
    fake_complete = fake_sab_root / "complete"
    fake_incomplete = fake_sab_root / "incomplete"
    fake_monarr_root = fake_root / "monarr_profile"
    fake_key = "secret-key-value"
    fake_mid = "seg1@fixture.invalid"
    sab_client = SabPostClient(
        0,
        "/api",
        fake_key,
        [fake_key, str(fake_monarr_root), str(fake_incomplete), fake_mid],
        ref_complete_root=fake_complete,
        ref_incomplete_root=fake_incomplete,
        ref_protected_roots=(str(fake_root), str(fake_sab_root)),
    )
    monarr_client = SabPostClient(
        0,
        "/sabnzbd/api",
        fake_key,
        [fake_key, str(fake_root), str(fake_sab_root), str(fake_monarr_root), fake_mid],
    )

    ok_storage = str(fake_complete / "tv" / "Noche.S01E01")
    ok_path = str(fake_incomplete / "Noche.S01E01")
    ok_hist = json.dumps({"history": {"slots": [{"storage": ok_storage, "path": ok_path}]}}).encode(
        "utf-8"
    )
    sab_client._check_response_leaks(ok_hist, "sab_history", allow_ref_storage=True)

    for bad_payload, allow_ref, expected_stage, expected_field, expected_class in (
        (ok_hist, False, "sab_queue_leak", "unknown_field", "protected_path"),
        (
            json.dumps(
                {"history": {"slots": [{"storage": ok_storage, "fail_message": str(fake_root)}]}}
            ).encode("utf-8"),
            True,
            "sab_history_leak",
            "fail_message",
            "ref_protected_root",
        ),
        (
            json.dumps(
                {"history": {"slots": [{"storage": str(fake_incomplete / "x")}]}}
            ).encode("utf-8"),
            True,
            "sab_history_leak",
            "storage",
            "protected_path",
        ),
        (
            json.dumps(
                {"history": {"slots": [{"storage": f"{fake_complete}/tv/../incomplete/x"}]}}
            ).encode("utf-8"),
            True,
            "sab_history_leak",
            "storage",
            "ref_protected_root",
        ),
        (
            json.dumps(
                {"history": {"slots": [{"storage": ok_storage, "path": ok_storage}]}}
            ).encode("utf-8"),
            True,
            "sab_history_leak",
            "path",
            "ref_protected_root",
        ),
        (
            json.dumps(
                {"history": {"slots": [{"storage": ok_storage, "path": str(fake_incomplete)}]}}
            ).encode("utf-8"),
            True,
            "sab_history_leak",
            "path",
            "protected_path",
        ),
        (
            json.dumps(
                {
                    "history": {
                        "slots": [{"storage": ok_storage, "path": f"{fake_incomplete}/x/../y"}]
                    }
                }
            ).encode("utf-8"),
            True,
            "sab_history_leak",
            "path",
            "protected_path",
        ),
        (
            json.dumps(
                {"history": {"slots": [{"storage": ok_storage, "path": str(fake_incomplete / fake_key)}]}}
            ).encode("utf-8"),
            True,
            "sab_history_leak",
            "path",
            "secret",
        ),
        (
            json.dumps(
                {"history": {"slots": [{"storage": ok_storage, "path": str(fake_incomplete / fake_mid)}]}}
            ).encode("utf-8"),
            True,
            "sab_history_leak",
            "path",
            "fixture_id",
        ),
        (
            json.dumps({"history": {"slots": [{"storage": ok_storage, "name": fake_mid}]}}).encode(
                "utf-8"
            ),
            True,
            "sab_history_leak",
            "name",
            "fixture_id",
        ),
        (
            json.dumps(
                {"history": {"slots": [{"storage": ok_storage, "unexpected_secret_key": fake_key}]}}
            ).encode("utf-8"),
            True,
            "sab_history_leak",
            "unknown_field",
            "secret",
        ),
    ):
        stage_name = expected_stage[: -len("_leak")]
        try:
            sab_client._check_response_leaks(bad_payload, stage_name, allow_ref_storage=allow_ref)
        except StageError as exc:
            require(str(exc) == expected_stage, "self_test_leak_stage")
            require(exc.leak_field == expected_field, "self_test_leak_field")
            require(exc.leak_class == expected_class, "self_test_leak_class")
        else:
            raise StageError("self_test_leak_missed")

    try:
        monarr_client._check_response_leaks(ok_hist, "monarr_history", allow_ref_storage=True)
    except StageError as exc:
        require(str(exc) == "monarr_history_leak", "self_test_monarr_leak_stage")
        require(exc.leak_field == "storage", "self_test_monarr_leak_field")
        require(exc.leak_class == "protected_path", "self_test_monarr_leak_class")
    else:
        raise StageError("self_test_monarr_leak_missed")

    stage_buf = io.StringIO()
    with contextlib.redirect_stdout(stage_buf):
        _sanitized_excepthook(StageError, StageError("sab_boot"), None)
    require(stage_buf.getvalue().strip() == "FAIL stage=sab_boot", "self_test_stage_excepthook")

    leak_hook_buf = io.StringIO()
    with contextlib.redirect_stdout(leak_hook_buf):
        _sanitized_excepthook(
            StageError,
            StageError("sab_history_leak", leak_field="unknown_field", leak_class="secret"),
            None,
        )
    require(
        leak_hook_buf.getvalue().splitlines()
        == [
            "DIAG stage=sab_history_leak category=leak_error leak_field=unknown_field leak_class=secret",
            "FAIL stage=sab_history_leak",
        ],
        "self_test_leak_excepthook",
    )

    secret_val = "sensitive-secret-token"
    err_buf = io.StringIO()
    try:
        raise RuntimeError(f"unexpected {secret_val} in {fake_root}")
    except RuntimeError as exc:
        with contextlib.redirect_stdout(err_buf):
            _sanitized_excepthook(type(exc), exc, exc.__traceback__)
    err_out = err_buf.getvalue().strip()
    expected_name = Path(__file__).name
    require(
        err_out.startswith(f"FAIL stage=RuntimeError file={expected_name} line=")
        and secret_val not in err_out
        and str(fake_root) not in err_out,
        "self_test_sanitized_excepthook",
    )

    class _FakeProc:
        def poll(self):
            return None

    class _FakeNntp:
        def __init__(self, hits):
            self._hits = hits

        def total_counts(self):
            return self._hits

        def diag_snapshot(self):
            return {
                "connected": self._hits > 0,
                "cmds": self._hits,
                "group": 0,
                "stat": 0,
                "head": 0,
                "body": self._hits,
                "article": 0,
                "unknown": 0,
                "hits": self._hits,
                "fault": False,
            }

    class _FakeHistoryClient:
        def __init__(self, outcome):
            self._outcome = outcome

        def post_json(self, fields, stage, *, api_key=None):
            if isinstance(self._outcome, list):
                item = self._outcome.pop(0) if len(self._outcome) > 1 else self._outcome[0]
            else:
                item = self._outcome
            if isinstance(item, Exception):
                raise item
            return item, {}

    fake_fault = threading.Event()
    for fake_outcome, fake_hits, expected_stage, expected_cat in (
        (
            StageError("sab_history_leak", leak_field="nzb_name", leak_class="protected_path"),
            0,
            "sab_history_leak",
            "leak_error",
        ),
        (
            {
                "history": {
                    "slots": [
                        {
                            "status": "Failed",
                            "fail_message": secret_val,
                            "storage": str(fake_root),
                        }
                    ]
                }
            },
            1,
            "sab_history_failed",
            "terminal_failed",
        ),
        ({"history": {"slots": ["bad-slot"]}}, 0, "sab_history_shape", "shape_error"),
        ({"history": {"slots": [{"status": 123}]}}, 0, "sab_history_shape", "shape_error"),
        (
            {"history": {"slots": [{"status": "Completed", "storage": ok_storage}]}},
            1,
            "sab_history_shape",
            "shape_error",
        ),
        (
            {
                "history": {
                    "slots": [{"status": "Completed", "loaded": "false", "storage": ok_storage}]
                }
            },
            1,
            "sab_history_shape",
            "shape_error",
        ),
        (
            {"history": {"slots": [{"status": "Completed", "loaded": False}]}},
            1,
            "sab_history_shape",
            "shape_error",
        ),
        (
            {"history": {"slots": [{"status": "Completed", "loaded": False, "storage": 123}]}},
            1,
            "sab_history_shape",
            "shape_error",
        ),
        (
            {"history": {"slots": [{"status": "Completed", "loaded": True, "storage": ""}]}},
            1,
            "sab_history_complete",
            "read_timeout",
        ),
        (
            {"history": {"slots": [{"status": "Completed", "loaded": False, "storage": ""}]}},
            1,
            "sab_history_complete",
            "read_timeout",
        ),
        (
            {
                "history": {
                    "slots": [{"status": "Completed", "loaded": True, "storage": ok_storage}]
                }
            },
            1,
            "sab_history_complete",
            "read_timeout",
        ),
        ({"history": {"slots": []}}, 0, "sab_history_complete", "nntp_timeout"),
        ({"history": {"slots": []}}, 1, "sab_history_complete", "read_timeout"),
    ):
        diag_buf = io.StringIO()
        try:
            with contextlib.redirect_stdout(diag_buf):
                wait_completed_history(
                    _FakeHistoryClient(fake_outcome),
                    label="sab",
                    proc=_FakeProc(),
                    nntp=_FakeNntp(fake_hits),
                    fault=fake_fault,
                    timeout=0.05,
                )
        except StageError as exc:
            require(str(exc) == expected_stage, "self_test_history_diag_stage")
        else:
            raise StageError("self_test_history_diag_missed")
        diag_out = diag_buf.getvalue().strip()
        require(
            diag_out.startswith(f"DIAG stage={expected_stage} category={expected_cat} ")
            and f"nntp_hits={fake_hits}" in diag_out
            and (
                expected_stage != "sab_history_leak"
                or "leak_field=nzb_name leak_class=protected_path" in diag_out
            )
            and secret_val not in diag_out
            and str(fake_root) not in diag_out,
            "self_test_history_diag_output",
        )

    transient_slot = wait_completed_history(
        _FakeHistoryClient(
            [
                {"history": {"slots": [{"status": "Completed", "loaded": True, "storage": ""}]}},
                {"history": {"slots": [{"status": "Completed", "loaded": False, "storage": ""}]}},
                {
                    "history": {
                        "slots": [
                            {"status": "Completed", "loaded": False, "storage": ok_storage}
                        ]
                    }
                },
            ]
        ),
        label="sab",
        proc=_FakeProc(),
        nntp=_FakeNntp(1),
        fault=fake_fault,
        timeout=2.0,
    )
    require(
        transient_slot.get("loaded") is False and transient_slot.get("storage") == ok_storage,
        "self_test_history_transient_wait",
    )

    nntp_fault = threading.Event()
    nntp_srv = _CompatNntpServer(nntp_fault)
    try:
        nntp_payload = b"compat-nntp-payload"
        nntp_srv.set_rules(
            {f"<{fake_mid}>".encode("ascii"): ("ok", vnp._yenc(nntp_payload, "Noche.S01E01.mkv"))}
        )
        with socket.create_connection((vb.HOST, nntp_srv.port), timeout=2.0) as sock:
            rfile = sock.makefile("rb")
            greeting = rfile.readline()
            require(greeting.startswith(b"200 "), "self_test_nntp_greeting")
            for req, prefix in (
                (b"CAPABILITIES\r\n", b"101 "),
                (b"MODE READER\r\n", b"200 "),
                (b"GROUP alt.binaries.test\r\n", b"211 "),
                (f"STAT <{fake_mid}>\r\n".encode("ascii"), b"223 "),
                (f"BODY <{fake_mid}>\r\n".encode("ascii"), b"222 "),
                (f"ARTICLE <{fake_mid}>\r\n".encode("ascii"), b"220 "),
                (b"QUIT\r\n", b"205 "),
            ):
                sock.sendall(req)
                line = rfile.readline()
                require(line.startswith(prefix), "self_test_nntp_cmd_resp")
                if prefix in (b"101 ", b"222 ", b"220 "):
                    while True:
                        body_line = rfile.readline()
                        if body_line == b".\r\n" or not body_line:
                            break
        snap = nntp_srv.diag_snapshot()
        require(
            not nntp_fault.is_set()
            and nntp_srv.total_counts() == 2
            and snap["connected"] is True
            and snap["group"] == 1
            and snap["stat"] == 1
            and snap["body"] == 1
            and snap["article"] == 1
            and snap["unknown"] == 0
            and snap["hits"] == 2
            and snap["fault"] is False,
            "self_test_compat_nntp_diag",
        )
    finally:
        nntp_srv.close()

    print("PASS verify_sab_reference_compat_self_tests", flush=True)
    return 0


def _sanitized_excepthook(kind, value, tb):
    if kind is StageError and str(value):
        if (
            value.leak_field in KNOWN_HISTORY_FIELDS or value.leak_field == "unknown_field"
        ) and value.leak_class in LEAK_SENTINEL_CLASSES:
            print(
                f"DIAG stage={value} category=leak_error "
                f"leak_field={value.leak_field} leak_class={value.leak_class}",
                flush=True,
            )
        print(f"FAIL stage={value}", flush=True)
        return
    while tb and tb.tb_next:
        tb = tb.tb_next
    fname = Path(tb.tb_frame.f_code.co_filename).name if tb else ""
    lineno = tb.tb_lineno if tb else 0
    print(f"FAIL stage={kind.__name__} file={fname} line={lineno}", flush=True)


if __name__ == "__main__":
    sys.excepthook = _sanitized_excepthook
    if sys.argv[1:] == ["--self-test"]:
        raise SystemExit(run_self_tests())
    raise SystemExit(main())
