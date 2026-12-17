#!/usr/bin/env python3
"""Offline P08-F paired real NZBGet 26.3 and Monarr dedicated export proof.

Stdlib-only black-box verification in the Linux nonroot network-none /work
sandbox using the same consumer POST JSON-RPC + Basic profile against both
real /work/nzbget 26.3 (/jsonrpc) and /work/monarr (/nzbget/jsonrpc) with
synthetic loopback NNTP/yEnc.

Usage:
    python3 scripts/verify_nzbget_reference_compat.py --disposable
    python3 scripts/verify_nzbget_reference_compat.py --disposable --ordinary
    python3 scripts/verify_nzbget_reference_compat.py --ordinary
    python3 scripts/verify_nzbget_reference_compat.py --self-test
"""

import base64
import contextlib
import hashlib
import http.client
import io
import json
import os
import secrets
import socket
import subprocess as sp
import sys
import tempfile
import threading
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_native_provider as vnp
import verify_nzbget_export as vne
import verify_sab_loopback as vs
import verify_sab_reference_compat as vsrc

KNOWN_NZBGET_HISTORY_FIELDS = frozenset(
    {
        "Category",
        "DeleteStatus",
        "Deleted",
        "DestDir",
        "DownloadTimeSec",
        "DownloadedSizeHi",
        "DownloadedSizeLo",
        "DownloadedSizeMB",
        "DupeKey",
        "ExtraParBlocks",
        "FailedArticles",
        "FileSizeHi",
        "FileSizeLo",
        "FileSizeMB",
        "FinalDir",
        "HistoryTime",
        "ID",
        "Kind",
        "Log",
        "MarkStatus",
        "MaxPostTime",
        "MessageCount",
        "MinPostTime",
        "MoveStatus",
        "NZBFilename",
        "NZBID",
        "NZBName",
        "Name",
        "ParStatus",
        "ParTimeSec",
        "Parameters",
        "PostTotalTimeSec",
        "RemainingFileCount",
        "RemainingSizeHi",
        "RemainingSizeLo",
        "RepairTimeSec",
        "RetryData",
        "ScriptStatus",
        "ServerStats",
        "Status",
        "SuccessArticles",
        "TotalArticles",
        "URL",
        "UnpackStatus",
        "UnpackTimeSec",
    }
)

_HISTORY_STAGE_CATEGORIES = {
    "history_failed": "terminal_failed",
    "history_shape": "shape_error",
    "history_dup": "duplicate_slot",
    "nntp_fault": "nntp_fault",
    "proc_exited": "proc_exited",
}

_SUCCESS_STATUSES = frozenset({"SUCCESS/ALL", "SUCCESS/PAR", "SUCCESS/HEALTH"})

_KNOWN_DIAG_HISTORY_STATUS_PREFIXES = (
    "SUCCESS/",
    "FAILURE/",
    "DELETED/",
    "QUEUED",
    "FETCHING",
    "DOWNLOADING",
    "PP_QUEUED",
    "VERIFYING_SOURCES",
    "PAUSED",
)


def _sanitize_diag_status(status):
    if not isinstance(status, str) or not status:
        return "unknown"
    if status in _SUCCESS_STATUSES or any(
        status == p or (p.endswith("/") and status.startswith(p))
        for p in _KNOWN_DIAG_HISTORY_STATUS_PREFIXES
    ):
        if all(ch.isascii() and (ch.isalnum() or ch in "/_") for ch in status) and len(status) <= 32:
            return status
    return "unknown"


def reconcile_paused_group(client, *, label, proc, append_params, timeout=20.0):
    def poll_group_once():
        vsrc.require(proc.poll() is None, f"{label}_proc_exited")
        groups = client.rpc_ok("listgroups", [0], f"{label}_groups", req_id=8)
        vsrc.require(isinstance(groups, list), f"{label}_groups_shape")
        if len(groups) == 1:
            return groups
        vsrc.require(len(groups) == 0, f"{label}_group_dup")
        return None

    try:
        return vsrc.wait_stage(
            poll_group_once, timeout=timeout, stage=f"{label}_group_reconcile"
        )
    except vsrc.StageError as exc:
        stage = str(exc)
        history_count = "unknown"
        history_status = "none"
        diag_append_http = "skipped"
        diag_append_result = "skipped"
        if stage == f"{label}_group_reconcile":
            try:
                hist = client.rpc_ok("history", [False], f"{label}_diag_history", req_id=98)
                if isinstance(hist, list):
                    history_count = len(hist)
                    if len(hist) == 1 and isinstance(hist[0], dict):
                        history_status = _sanitize_diag_status(hist[0].get("Status"))
                    elif len(hist) > 1:
                        history_status = "multiple"
            except vsrc.StageError:
                history_count = "error"
                history_status = "error"
            if history_count == 0:
                try:
                    status_code, obj, _ = client.post_rpc(
                        "append",
                        append_params,
                        f"{label}_diag_append",
                        expected=(200, 400, 401, 403, 409, 500),
                        req_id=99,
                    )
                    diag_append_http = str(status_code)
                    if status_code == 200 and isinstance(obj, dict):
                        if obj.get("error") is not None:
                            diag_append_result = "rpc_error"
                        else:
                            res = obj.get("result")
                            diag_append_result = (
                                str(res) if type(res) is int else type(res).__name__
                            )
                    else:
                        diag_append_result = "none"
                except vsrc.StageError:
                    diag_append_http = "error"
                    diag_append_result = "error"

        leak_extra = ""
        if exc.leak_field in KNOWN_NZBGET_HISTORY_FIELDS or exc.leak_field == "unknown_field":
            if exc.leak_class in vsrc.LEAK_SENTINEL_CLASSES:
                leak_extra = f" leak_field={exc.leak_field} leak_class={exc.leak_class}"
        print(
            f"DIAG stage={stage} history_count={history_count} "
            f"history_status={history_status} diag_append_http={diag_append_http} "
            f"diag_append_result={diag_append_result}{leak_extra}",
            flush=True,
        )
        raise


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
            vsrc._classify_sentinel(matched, is_ref_root=is_ref_root)
            if matched
            else "unknown_sentinel"
        )
    if leak_class not in vsrc.LEAK_SENTINEL_CLASSES:
        leak_class = "unknown_sentinel"

    if "history" in stage:
        try:
            obj = json.loads(raw_bytes.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            obj = None
        if isinstance(obj, dict) and isinstance(obj.get("result"), list):
            for row in obj["result"]:
                if isinstance(row, dict):
                    for key, val in row.items():
                        if _value_has_leak(val, sentinels, check_sqlite=check_sqlite):
                            return (
                                key if key in KNOWN_NZBGET_HISTORY_FIELDS else "unknown_field",
                                leak_class,
                            )
    return "unknown_field", leak_class


class NzbgetRpcClient:
    """Consumer POST JSON-RPC + Basic client with strict leak checks."""

    def __init__(
        self,
        port,
        rpc_path,
        api_key,
        secrets_and_paths,
        *,
        username="monarr",
        ref_dest_root=None,
        ref_protected_roots=(),
    ):
        self.port = port
        self.rpc_path = rpc_path
        self.api_key = api_key
        self.username = username
        self.secrets_and_paths = tuple(secrets_and_paths)
        self.ref_dest_root = (
            Path(ref_dest_root) if ref_dest_root is not None else None
        )
        self.ref_protected_roots = tuple(ref_protected_roots)

    def _auth_header(self, api_key=None):
        key = self.api_key if api_key is None else api_key
        creds = base64.b64encode(f"{self.username}:{key}".encode("utf-8")).decode("ascii")
        return f"Basic {creds}"

    def _assert_no_leaks(self, data_bytes, sentinels, stage, *, is_ref_root=False):
        try:
            vb.assert_no_leaks(data_bytes, sentinels)
        except AssertionError as exc:
            leak_field, leak_class = _diagnose_leak(
                data_bytes, sentinels, stage, is_ref_root=is_ref_root
            )
            raise vsrc.StageError(
                f"{stage}_leak", leak_field=leak_field, leak_class=leak_class
            ) from exc

    def _redact_ref_history_paths(self, raw):
        try:
            obj = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            return raw
        if not (isinstance(obj, dict) and isinstance(obj.get("result"), list)):
            return raw
        sanitized_rows = []
        for row in obj["result"]:
            if isinstance(row, dict):
                row_copy = dict(row)
                for field in ("DestDir", "FinalDir"):
                    val = row_copy.get(field)
                    if self.ref_dest_root is not None and vsrc._is_strict_subpath(
                        val, self.ref_dest_root
                    ):
                        rel = Path(val).relative_to(self.ref_dest_root).as_posix()
                        row_copy[field] = f"<ref_dest>/{rel}"
                sanitized_rows.append(row_copy)
            else:
                sanitized_rows.append(row)
        sanitized_obj = dict(obj)
        sanitized_obj["result"] = sanitized_rows
        return json.dumps(sanitized_obj, ensure_ascii=False).encode("utf-8")

    def _check_response_leaks(self, raw, stage, *, allow_ref_dest=False):
        check_bytes = self._redact_ref_history_paths(raw) if allow_ref_dest else raw
        self._assert_no_leaks(
            check_bytes, self.secrets_and_paths, stage, is_ref_root=False
        )
        if self.ref_protected_roots:
            self._assert_no_leaks(
                check_bytes, self.ref_protected_roots, stage, is_ref_root=True
            )

    def post_rpc(
        self,
        method,
        params,
        stage,
        *,
        expected=(200,),
        api_key=None,
        req_id=1,
        extra_headers=None,
    ):
        headers = {
            "Content-Type": "application/json",
            "Authorization": self._auth_header(api_key),
        }
        if extra_headers:
            headers.update(extra_headers)
        body = json.dumps(
            {
                "jsonrpc": "2.0",
                "id": req_id,
                "method": method,
                "params": list(params),
            }
        ).encode("utf-8")
        conn = http.client.HTTPConnection(vb.HOST, self.port, timeout=vsrc.HTTP_TIMEOUT_SECS)
        try:
            conn.request("POST", self.rpc_path, body=body, headers=headers)
            resp = conn.getresponse()
            raw = resp.read(vsrc.MAX_RESPONSE_BYTES + 1)
            vsrc.require(len(raw) <= vsrc.MAX_RESPONSE_BYTES, f"{stage}_oversize")
            resp_headers = {k.lower(): v for k, v in resp.getheaders()}
        except vsrc.StageError:
            raise
        except (OSError, http.client.HTTPException) as exc:
            raise vsrc.StageError(stage) from exc
        finally:
            conn.close()

        allow_ref_dest = self.ref_dest_root is not None and method == "history"
        self._check_response_leaks(raw, stage, allow_ref_dest=allow_ref_dest)
        vsrc.require(resp.status in expected, stage)
        if resp.status != 200:
            return resp.status, None, resp_headers
        try:
            obj = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise vsrc.StageError(f"{stage}_json") from exc
        vsrc.require(isinstance(obj, dict), f"{stage}_json")
        return resp.status, obj, resp_headers

    def rpc_ok(self, method, params, stage, *, req_id=1):
        _, obj, _ = self.post_rpc(method, params, stage, expected=(200,), req_id=req_id)
        vsrc.require(obj.get("id") == req_id, f"{stage}_rpc_id")
        vsrc.require(obj.get("error") is None, f"{stage}_rpc_error")
        vsrc.require("result" in obj, f"{stage}_rpc_result")
        return obj["result"]

    def post_rpc_lost_response(self, method, params, stage, *, req_id=1):
        body = json.dumps(
            {
                "jsonrpc": "2.0",
                "id": req_id,
                "method": method,
                "params": list(params),
            }
        ).encode("utf-8")
        req = (
            f"POST {self.rpc_path} HTTP/1.1\r\n"
            f"Host: {vb.HOST}:{self.port}\r\n"
            f"Authorization: {self._auth_header()}\r\n"
            f"Content-Type: application/json\r\n"
            f"Content-Length: {len(body)}\r\n"
            f"Connection: close\r\n"
            f"\r\n"
        ).encode("ascii") + body
        try:
            with socket.create_connection(
                (vb.HOST, self.port), timeout=vsrc.HTTP_TIMEOUT_SECS
            ) as sock:
                sock.sendall(req)
                first = sock.recv(1)
                vsrc.require(bool(first), stage)
        except vsrc.StageError:
            raise
        except OSError as exc:
            raise vsrc.StageError(stage) from exc


def validate_nzbid(nzbid, *, stage):
    vsrc.require(type(nzbid) is int and nzbid > 0, stage)


_REF_CANONICAL_UNPACK_PARAM = {"Name": "*Unpack:", "Value": "yes"}


def validate_nzbget_params(
    params,
    drone,
    *,
    stage,
    allow_ref_unpack=False,
    require_ref_unpack=False,
):
    """Validate NZBGet group/history Parameters without allowing extras or duplicates."""
    vsrc.require(isinstance(params, list), stage)
    if drone is None:
        if params == []:
            vsrc.require(not (allow_ref_unpack and require_ref_unpack), stage)
            return
        if allow_ref_unpack and params == [_REF_CANONICAL_UNPACK_PARAM]:
            return
        raise vsrc.StageError(stage)

    vsrc.require(isinstance(drone, str) and bool(drone), stage)
    drone_pair = {"Name": "drone", "Value": drone}
    if params == [drone_pair]:
        vsrc.require(not (allow_ref_unpack and require_ref_unpack), stage)
        return
    if allow_ref_unpack and len(params) == 2:
        vsrc.require(
            drone_pair in params and _REF_CANONICAL_UNPACK_PARAM in params,
            stage,
        )
        return
    raise vsrc.StageError(stage)


def _validate_no_monarr_marker_fields(row, *, stage):
    for key in row:
        vsrc.require(
            isinstance(key, str)
            and "monarr" not in key.lower()
            and key.lower() != "drone",
            stage,
        )


def _parse_cli_mode(argv):
    args = list(argv)
    if args == ["--self-test"]:
        return "self_test", False
    if args == ["--disposable"]:
        return "run", False
    if args in (["--disposable", "--ordinary"], ["--ordinary"]):
        return "run", True
    raise vsrc.StageError("sandbox_args")


def validate_nzbget_sandbox_env(argv=None):
    mode, ordinary = _parse_cli_mode(sys.argv[1:] if argv is None else argv)
    vsrc.require(mode == "run", "sandbox_args")
    if not ordinary:
        vsrc.validate_sandbox_env()
        vsrc.require(Path("/work/nzbget").is_file(), "sandbox_binaries")
        return False

    vsrc.require(
        __debug__
        and sys.flags.optimize == 0
        and sys.platform == "linux"
        and hasattr(os, "geteuid")
        and os.geteuid() != 0
        and Path.cwd() == Path("/work"),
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
        raise vsrc.StageError("sandbox_net") from exc
    vsrc.require(
        net_ifaces == [(1, "lo")]
        and net_dev == ["lo"]
        and all(iface == "lo" for iface in net_route),
        "sandbox_net",
    )
    vsrc.require(
        Path("/work/monarr").is_file() and Path("/work/nzbget").is_file(),
        "sandbox_binaries",
    )
    return True


def write_nzbget_conf(nzbget_root, main_dir, dest_dir, port, password, nntp_port):
    for folder in (nzbget_root, main_dir, dest_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)
    conf_path = nzbget_root / "nzbget.conf"
    conf_path.write_text(
        f"""MainDir={main_dir}
DestDir={dest_dir}
InterDir=
DiskSpace=64
ControlIP={vb.HOST}
ControlPort={port}
ControlUsername=monarr
ControlPassword={password}
WriteLog=none
OutputMode=loggable
ParCheck=manual
DirectUnpack=no
Unpack=no
UnpackCleanupDisk=no
Server1.Host={vb.HOST}
Server1.Port={nntp_port}
Server1.Connections=1
Category1.Name=tv
Category1.DestDir={dest_dir}
""",
        encoding="utf-8",
    )
    os.chmod(conf_path, 0o600)
    return conf_path


def boot_nzbget_daemon(nzbget_root, conf_path, port, password, env, log_path, active_children):
    nzbget_env = dict(env)
    nzbget_env["HOME"] = str(nzbget_root)
    nzbget_env["LD_LIBRARY_PATH"] = ""
    try:
        fd = os.open(log_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "wb") as log_fh:
            proc = sp.Popen(
                ["/work/nzbget", "-c", str(conf_path), "-s"],
                env=nzbget_env,
                cwd=str(nzbget_root),
                stdin=sp.DEVNULL,
                stdout=log_fh,
                stderr=sp.STDOUT,
            )
    except OSError as exc:
        raise vsrc.StageError("nzbget_boot") from exc
    active_children.append(proc)
    probe = NzbgetRpcClient(port, "/jsonrpc", password, ())

    def alive():
        vsrc.require(proc.poll() is None, "nzbget_exited")
        try:
            ver = probe.rpc_ok("version", [], "nzbget_boot", req_id=1)
        except vsrc.StageError:
            return False
        return ver == "26.3"

    vsrc.wait_stage(alive, timeout=25.0, stage="nzbget_boot")
    return proc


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


def wait_completed_history(client, *, label, proc, nntp, fault, timeout=25.0):
    def poll_completed_history():
        vsrc.require(proc.poll() is None, f"{label}_proc_exited")
        vsrc.require(not fault.is_set(), f"{label}_nntp_fault")
        items = client.rpc_ok("history", [False], f"{label}_history", req_id=30)
        vsrc.require(isinstance(items, list), f"{label}_history_shape")
        vsrc.require(len(items) <= 1, f"{label}_history_dup")
        if len(items) == 1:
            row = items[0]
            vsrc.require(isinstance(row, dict), f"{label}_history_shape")
            status = row.get("Status")
            vsrc.require(isinstance(status, str), f"{label}_history_shape")
            if status in _SUCCESS_STATUSES:
                dest_dir = row.get("FinalDir") or row.get("DestDir")
                vsrc.require(
                    dest_dir is None or isinstance(dest_dir, str),
                    f"{label}_history_shape",
                )
                if dest_dir:
                    return row
                return None
            if status.startswith("FAILURE/") or status.startswith("DELETED/"):
                raise vsrc.StageError(f"{label}_history_failed")
        return None

    try:
        return vsrc.wait_stage(
            poll_completed_history, timeout=timeout, stage=f"{label}_history_complete"
        )
    except vsrc.StageError as exc:
        stage = str(exc)
        snap = vsrc._nntp_diag_snapshot(nntp, fault)
        category = _classify_history_stage(stage, label, int(snap["hits"]))
        if category not in vsrc.DIAG_CATEGORIES:
            category = "http_or_json_error"
        leak_extra = ""
        if exc.leak_field in KNOWN_NZBGET_HISTORY_FIELDS or exc.leak_field == "unknown_field":
            if exc.leak_class in vsrc.LEAK_SENTINEL_CLASSES:
                leak_extra = f" leak_field={exc.leak_field} leak_class={exc.leak_class}"
        print(
            f"DIAG stage={stage} category={category} "
            f"{vsrc._format_nntp_diag_fields(snap)}{leak_extra}",
            flush=True,
        )
        raise


def verify_nzbget_dest(dest_root, dest_dir_str, expected_sha256, payload, media_name):
    vsrc.require(dest_root.is_dir() and not dest_root.is_symlink(), "nzbget_dest_root")
    resolved_root = dest_root.resolve()
    vsrc.require(resolved_root.is_dir() and not resolved_root.is_symlink(), "nzbget_dest_root")
    dest_path = Path(dest_dir_str)
    vsrc.require(dest_path.is_absolute(), "nzbget_dest_abs")
    vsrc.require(".." not in dest_path.parts, "nzbget_dest_bound")
    vsrc.require(dest_path != resolved_root, "nzbget_dest_bound")
    try:
        dest_path.relative_to(resolved_root)
    except ValueError as exc:
        raise vsrc.StageError("nzbget_dest_bound") from exc
    vsrc.assert_no_symlinks_under(resolved_root, dest_path, "nzbget_dest_symlink")
    vsrc.require(dest_path.is_dir() and not dest_path.is_symlink(), "nzbget_dest_dir")
    entries = list(dest_path.iterdir())
    vsrc.require(len(entries) == 1 and entries[0].name == media_name, "nzbget_dest_entries")
    final_file = entries[0]
    vsrc.require(final_file.is_file() and not final_file.is_symlink(), "nzbget_dest_symlink")
    raw = final_file.read_bytes()
    vsrc.require(
        raw == payload and hashlib.sha256(raw).hexdigest() == expected_sha256,
        "nzbget_dest_bytes",
    )


def verify_monarr_peer_extensions_off(client, nzb_b64, title, nntp, fault):
    drone = secrets.token_hex(16)
    client.post_rpc(
        "monarr.output",
        [1, f"monarr_{drone}", "0" * 40],
        "monarr_peer_rpc_off",
        expected=(404,),
        req_id=2,
    )
    client.post_rpc(
        "append",
        [f"{title}.nzb", nzb_b64, "tv", 0, False, True, "", 0, "SCORE", False, []],
        "monarr_peer_header_off",
        expected=(400,),
        req_id=3,
        extra_headers={"X-Monarr-Verified-Handoff": "1"},
    )
    vsrc.require(
        client.rpc_ok("listgroups", [0], "monarr_peer_groups", req_id=4) == []
        and client.rpc_ok("history", [False], "monarr_peer_history", req_id=5) == []
        and not fault.is_set()
        and nntp.total_counts() == 0,
        "monarr_peer_side_effect",
    )


def run_paired_proof(
    client,
    *,
    label,
    proc,
    nntp,
    fault,
    nzb_b64,
    stale_b64,
    title,
    media_name,
    mid,
    payload,
    expected_sha256,
    wrong_key,
    dest_check,
    redacted_names,
    ordinary=False,
):
    ver = client.rpc_ok("version", [], f"{label}_version", req_id=1)
    if redacted_names:
        vsrc.require(
            isinstance(ver, str) and ver.startswith("2026.12-Monarr-"),
            f"{label}_version",
        )
    else:
        vsrc.require(ver == "26.3", f"{label}_version")

    g0 = client.rpc_ok("listgroups", [0], f"{label}_init_groups", req_id=2)
    h0 = client.rpc_ok("history", [False], f"{label}_init_history", req_id=3)
    vsrc.require(g0 == [] and h0 == [], f"{label}_init_empty")

    if ordinary:
        drone = None
        stale_params = [
            "Stale.S01E01.nzb",
            stale_b64,
            "tv",
            0,
            False,
            True,
            "",
            0,
            "SCORE",
            False,
            [],
        ]
    else:
        drone = secrets.token_hex(16)
        stale_params = [
            "Stale.S01E01.nzb",
            stale_b64,
            "tv",
            0,
            False,
            True,
            "",
            0,
            "all",
            ["drone", drone],
        ]

    # Wrong auth rejected before any queue mutation.
    client.post_rpc(
        "append",
        stale_params,
        f"{label}_wrong_auth_init",
        expected=(401, 403),
        api_key=wrong_key,
        req_id=4,
    )
    vsrc.require(
        client.rpc_ok("listgroups", [0], f"{label}_groups_after_bad_init", req_id=5) == []
        and client.rpc_ok("history", [False], f"{label}_history_after_bad_init", req_id=6) == []
        and not fault.is_set()
        and nntp.total_counts() == 0,
        f"{label}_wrong_auth_init_effect",
    )

    # Append paused while dropping response, then reconcile via listgroups.
    if ordinary:
        append_params = [
            f"{title}.nzb",
            nzb_b64,
            "tv",
            0,
            False,
            True,
            "",
            0,
            "SCORE",
            False,
            [],
        ]
    else:
        append_params = [
            f"{title}.nzb",
            nzb_b64,
            "tv",
            0,
            False,
            True,
            "",
            0,
            "all",
            ["drone", drone],
        ]
    client.post_rpc_lost_response("append", append_params, f"{label}_lost_append", req_id=7)

    groups = reconcile_paused_group(
        client, label=label, proc=proc, append_params=append_params, timeout=20.0
    )
    grow = groups[0]
    vsrc.require(isinstance(grow, dict), f"{label}_group_row")
    if ordinary:
        _validate_no_monarr_marker_fields(grow, stage=f"{label}_group_markers")
    job_id = grow.get("NZBID")
    validate_nzbid(job_id, stage=f"{label}_nzbid")
    vsrc.require(grow.get("Category") == "tv", f"{label}_group_cat")
    vsrc.require(grow.get("Status") == "PAUSED", f"{label}_group_status")
    g_name = grow.get("NZBName")
    vsrc.require(g_name == title, f"{label}_group_name")
    validate_nzbget_params(
        grow.get("Parameters"),
        drone,
        stage=f"{label}_group_params",
        allow_ref_unpack=not redacted_names,
        require_ref_unpack=not redacted_names,
    )

    # Repeated readback: still exactly one visible group, stable numeric ID, no NNTP hits.
    groups_again = client.rpc_ok("listgroups", [0], f"{label}_groups_repeat", req_id=9)
    vsrc.require(
        isinstance(groups_again, list)
        and len(groups_again) == 1
        and isinstance(groups_again[0], dict)
        and groups_again[0].get("NZBID") == job_id,
        f"{label}_groups_repeat",
    )
    vsrc.require(
        client.rpc_ok("history", [False], f"{label}_paused_history", req_id=10) == [],
        f"{label}_paused_history",
    )
    vsrc.require(not fault.is_set() and nntp.total_counts() == 0, f"{label}_paused_nntp")

    # Wrong auth rejected while paused group exists, with no side effect.
    client.post_rpc(
        "append",
        stale_params,
        f"{label}_wrong_auth_paused",
        expected=(401, 403),
        api_key=wrong_key,
        req_id=11,
    )
    groups_after_bad = client.rpc_ok("listgroups", [0], f"{label}_groups_after_bad", req_id=12)
    vsrc.require(
        isinstance(groups_after_bad, list)
        and len(groups_after_bad) == 1
        and groups_after_bad[0].get("NZBID") == job_id
        and nntp.total_counts() == 0,
        f"{label}_wrong_auth_side_effect",
    )

    # Resume single paused job and wait for single completed history entry.
    resumed = client.rpc_ok(
        "editqueue", ["GroupResume", "", [job_id]], f"{label}_resume", req_id=13
    )
    vsrc.require(resumed is True, f"{label}_resume")

    hrow = wait_completed_history(
        client, label=label, proc=proc, nntp=nntp, fault=fault, timeout=25.0
    )
    if ordinary:
        _validate_no_monarr_marker_fields(hrow, stage=f"{label}_history_markers")
    vsrc.require(hrow.get("NZBID") == job_id, f"{label}_history_id")
    if "ID" in hrow:
        vsrc.require(hrow.get("ID") == job_id, f"{label}_history_id")
    vsrc.require(hrow.get("Category") == "tv", f"{label}_history_cat")
    vsrc.require(hrow.get("Status") in _SUCCESS_STATUSES, f"{label}_history_status")
    h_name = hrow.get("NZBName")
    vsrc.require(h_name == title, f"{label}_history_name")
    validate_nzbget_params(
        hrow.get("Parameters"),
        drone,
        stage=f"{label}_history_params",
        allow_ref_unpack=not redacted_names,
        require_ref_unpack=False,
    )
    dest_dir = hrow.get("FinalDir") or hrow.get("DestDir")
    vsrc.require(isinstance(dest_dir, str) and bool(dest_dir), f"{label}_history_dest")

    if redacted_names:
        vsrc.require(
            dest_dir.startswith(f"{vsrc.CLIENT_ROOT}/monarr-") and title not in dest_dir,
            f"{label}_history_redaction",
        )
    else:
        vsrc.require(
            not dest_dir.startswith(f"{vsrc.CLIENT_ROOT}/monarr-"),
            f"{label}_history_name",
        )

    # Idempotent history readback and empty queue after completion.
    h_again = client.rpc_ok("history", [False], f"{label}_history_repeat", req_id=14)
    vsrc.require(
        isinstance(h_again, list)
        and len(h_again) == 1
        and isinstance(h_again[0], dict)
        and h_again[0].get("NZBID") == job_id
        and (h_again[0].get("FinalDir") or h_again[0].get("DestDir")) == dest_dir,
        f"{label}_history_repeat",
    )
    vsrc.require(
        client.rpc_ok("listgroups", [0], f"{label}_groups_done", req_id=15) == [],
        f"{label}_groups_done",
    )
    vsrc.require(
        not fault.is_set()
        and nntp.total_counts() == 1
        and nntp.count(f"<{mid}>".encode("ascii")) == 1,
        f"{label}_nntp_counts",
    )

    dest_check(dest_dir, expected_sha256, payload, media_name)
    return {
        "nzbid": job_id,
        "status": hrow["Status"],
        "category": hrow["Category"],
        "redacted": redacted_names,
        "ordinary": ordinary,
    }


def main():
    ordinary = validate_nzbget_sandbox_env()
    os.umask(0o077)

    active_children = []
    nntp_servers = []
    root = None
    try:
        prefix = "nzbget-ord-compat-" if ordinary else "nzbget-ref-compat-"
        root = Path(tempfile.mkdtemp(prefix=prefix, dir="/work")).resolve()
        os.chmod(root, 0o700)
        env = vsrc.build_sandbox_env(root)

        nzbget_root = root / "nzbget_profile"
        nzbget_main = nzbget_root / "main"
        nzbget_dest = nzbget_root / "dest"
        monarr_root = root / "monarr_profile"
        export_dir = monarr_root / "export"
        db_path = monarr_root / "data" / "monarr.db"
        for folder in (nzbget_root, nzbget_main, nzbget_dest, monarr_root, export_dir):
            folder.mkdir(mode=0o700, exist_ok=True)
            os.chmod(folder, 0o700)

        title = "Noche.S01E01"
        media_name = "Noche.S01E01.mkv"
        mid = "seg1@fixture.invalid"
        payload = b"monarr-nzbget-reference-compat-payload-0123456789"
        expected_sha256 = hashlib.sha256(payload).hexdigest()
        nzb_bytes = vnp._build_nzb([(media_name, mid, payload)])
        nzb_b64 = base64.b64encode(nzb_bytes).decode("ascii")
        stale_nzb = vnp._build_nzb(
            [("Stale.S01E01.mkv", "stale@fixture.invalid", b"stale-payload")]
        )
        stale_b64 = base64.b64encode(stale_nzb).decode("ascii")

        nzbget_key = secrets.token_hex(24)
        monarr_key = secrets.token_hex(24)
        wrong_key = secrets.token_hex(24)
        auth_token = secrets.token_hex(32)

        nzbget_secrets_and_paths = [
            nzbget_key,
            monarr_key,
            wrong_key,
            auth_token,
            str(monarr_root),
            str(export_dir),
            str(nzbget_main),
            str(nzbget_root / "nzbget.conf"),
            str(root / "home"),
            str(root / "tmp"),
            str(root / "nzbget.log"),
            mid,
            "fixture@example.invalid",
        ]
        monarr_secrets_and_paths = [
            *nzbget_secrets_and_paths,
            str(root),
            str(nzbget_root),
            str(nzbget_dest),
            str(db_path),
        ]

        # 1. Real /work/nzbget 26.3 proof.
        fault_nzbget = threading.Event()
        nntp_nzbget = vsrc._CompatNntpServer(fault_nzbget)
        nntp_servers.append(nntp_nzbget)
        nntp_nzbget.set_rules(
            {f"<{mid}>".encode("ascii"): ("ok", vnp._yenc(payload, media_name))}
        )

        nzbget_port = vb.free_loopback_port()
        nzbget_conf = write_nzbget_conf(
            nzbget_root, nzbget_main, nzbget_dest, nzbget_port, nzbget_key, nntp_nzbget.port
        )
        nzbget_proc = boot_nzbget_daemon(
            nzbget_root,
            nzbget_conf,
            nzbget_port,
            nzbget_key,
            env,
            root / "nzbget.log",
            active_children,
        )
        nzbget_client = NzbgetRpcClient(
            nzbget_port,
            "/jsonrpc",
            nzbget_key,
            nzbget_secrets_and_paths,
            ref_dest_root=nzbget_dest.resolve(),
            ref_protected_roots=(str(root), str(nzbget_root)),
        )
        nzbget_summary = run_paired_proof(
            nzbget_client,
            label="nzbget",
            proc=nzbget_proc,
            nntp=nntp_nzbget,
            fault=fault_nzbget,
            nzb_b64=nzb_b64,
            stale_b64=stale_b64,
            title=title,
            media_name=media_name,
            mid=mid,
            payload=payload,
            expected_sha256=expected_sha256,
            wrong_key=wrong_key,
            dest_check=lambda d, sha, data, name: verify_nzbget_dest(
                nzbget_dest, d, sha, data, name
            ),
            redacted_names=False,
            ordinary=ordinary,
        )
        vb.stop_monarr(nzbget_proc, active_children)
        nntp_nzbget.close()
        nntp_servers.remove(nntp_nzbget)
        print(
            "PASS nzbget_26_3_ordinary_paired_proof"
            if ordinary
            else "PASS nzbget_26_3_paired_proof",
            flush=True,
        )

        # 2. Monarr native NZBGet adapter with dedicated export.
        fault_monarr = threading.Event()
        nntp_monarr = vsrc._CompatNntpServer(fault_monarr)
        nntp_servers.append(nntp_monarr)
        nntp_monarr.set_rules(
            {f"<{mid}>".encode("ascii"): ("ok", vnp._yenc(payload, media_name))}
        )

        monarr_port = vb.free_loopback_port()
        monarr_log = monarr_root / "runtime.log"
        monarr_cfg = vne.write_export_config(
            monarr_root,
            f"{vb.HOST}:{monarr_port}",
            auth_token,
            monarr_key,
            db_path,
            export_dir,
            vsrc.CLIENT_ROOT,
            nntp_monarr.port,
            categories=("tv",),
        )
        try:
            monarr_proc = vs.boot_monarr_logged(
                "/work/monarr",
                monarr_cfg,
                monarr_port,
                env,
                monarr_root,
                monarr_log,
                active_children,
            )
        except Exception as exc:
            raise vsrc.StageError("monarr_boot") from exc

        monarr_client = NzbgetRpcClient(
            monarr_port, "/nzbget/jsonrpc", monarr_key, monarr_secrets_and_paths
        )
        verify_monarr_peer_extensions_off(
            monarr_client, nzb_b64, title, nntp_monarr, fault_monarr
        )
        monarr_summary = run_paired_proof(
            monarr_client,
            label="monarr",
            proc=monarr_proc,
            nntp=nntp_monarr,
            fault=fault_monarr,
            nzb_b64=nzb_b64,
            stale_b64=stale_b64,
            title=title,
            media_name=media_name,
            mid=mid,
            payload=payload,
            expected_sha256=expected_sha256,
            wrong_key=wrong_key,
            dest_check=lambda d, sha, data, name: vsrc.verify_monarr_storage(
                export_dir, d, sha, data, name
            ),
            redacted_names=True,
            ordinary=ordinary,
        )
        vb.stop_monarr(monarr_proc, active_children)
        vsrc.require(
            vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)], "monarr_sqlite"
        )
        vs.assert_no_log_leaks(
            monarr_log, [auth_token, monarr_key, wrong_key, media_name, mid]
        )
        nntp_monarr.close()
        nntp_servers.remove(nntp_monarr)
        print(
            "PASS monarr_nzbget_dedicated_ordinary_paired_proof"
            if ordinary
            else "PASS monarr_nzbget_dedicated_paired_proof",
            flush=True,
        )

        # 3. Compare shared semantics across real NZBGet 26.3 and Monarr.
        vsrc.require(
            nzbget_summary["status"] in _SUCCESS_STATUSES
            and monarr_summary["status"] in _SUCCESS_STATUSES
            and nzbget_summary["category"] == monarr_summary["category"] == "tv"
            and type(nzbget_summary["nzbid"]) is int
            and nzbget_summary["nzbid"] > 0
            and type(monarr_summary["nzbid"]) is int
            and monarr_summary["nzbid"] > 0
            and nzbget_summary["redacted"] is False
            and monarr_summary["redacted"] is True
            and nzbget_summary["ordinary"] is ordinary
            and monarr_summary["ordinary"] is ordinary,
            "paired_semantics_compare",
        )
        print(
            "PASS all_nzbget_ordinary_reference_compat_checks"
            if ordinary
            else "PASS all_nzbget_reference_compat_checks",
            flush=True,
        )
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
    """Offline negative validator checks for NZBID, leak detection, DestDir bounds, and diag."""
    validate_nzbid(1, stage="nzbget_nzbid")
    validate_nzbid(42, stage="monarr_nzbid")
    for bad_id in (0, -1, True, False, "1", 1.5, None):
        try:
            validate_nzbid(bad_id, stage="nzbget_nzbid")
        except vsrc.StageError as exc:
            vsrc.require(str(exc) == "nzbget_nzbid", "self_test_nzbid_stage")
        else:
            raise vsrc.StageError("self_test_nzbid_accept")

    test_drone = "drone-marker-123"
    drone_entry = {"Name": "drone", "Value": test_drone}
    unpack_entry = {"Name": "*Unpack:", "Value": "yes"}
    for ok_params, allow_unpack, require_unpack, stage_name in (
        ([drone_entry], False, False, "monarr_group_params"),
        ([drone_entry], False, False, "monarr_history_params"),
        ([drone_entry, unpack_entry], True, True, "nzbget_group_params"),
        ([unpack_entry, drone_entry], True, True, "nzbget_group_params"),
        ([drone_entry], True, False, "nzbget_history_params"),
        ([drone_entry, unpack_entry], True, False, "nzbget_history_params"),
        ([unpack_entry, drone_entry], True, False, "nzbget_history_params"),
    ):
        validate_nzbget_params(
            ok_params,
            test_drone,
            stage=stage_name,
            allow_ref_unpack=allow_unpack,
            require_ref_unpack=require_unpack,
        )

    for bad_params, allow_unpack, require_unpack, stage_name in (
        ([drone_entry, unpack_entry], False, False, "monarr_group_params"),
        ([drone_entry, unpack_entry], False, False, "monarr_history_params"),
        ([], False, False, "monarr_group_params"),
        ([{"Name": "drone", "Value": "wrong"}], False, False, "monarr_group_params"),
        ([drone_entry, drone_entry], False, False, "monarr_group_params"),
        ([{"Name": "drone", "Value": test_drone, "Secret": "leak"}], False, False, "monarr_group_params"),
        (None, False, False, "monarr_group_params"),
        ("bad", False, False, "monarr_group_params"),
        ([drone_entry], True, True, "nzbget_group_params"),
        ([unpack_entry], True, True, "nzbget_group_params"),
        ([drone_entry, {"Name": "*Unpack:", "Value": "no"}], True, True, "nzbget_group_params"),
        ([drone_entry, {"Name": "Unpack", "Value": "yes"}], True, True, "nzbget_group_params"),
        ([drone_entry, drone_entry], True, True, "nzbget_group_params"),
        ([unpack_entry, unpack_entry], True, True, "nzbget_group_params"),
        ([drone_entry, unpack_entry, {"Name": "extra", "Value": "secret"}], True, True, "nzbget_group_params"),
        ([drone_entry, {"Name": "*Unpack:", "Value": "yes", "Extra": "x"}], True, True, "nzbget_group_params"),
        ([], True, False, "nzbget_history_params"),
        ([unpack_entry], True, False, "nzbget_history_params"),
        ([drone_entry, {"Name": "*Unpack:", "Value": "no"}], True, False, "nzbget_history_params"),
        ([drone_entry, unpack_entry, {"Name": "other", "Value": "val"}], True, False, "nzbget_history_params"),
    ):
        try:
            validate_nzbget_params(
                bad_params,
                test_drone,
                stage=stage_name,
                allow_ref_unpack=allow_unpack,
                require_ref_unpack=require_unpack,
            )
        except vsrc.StageError as exc:
            vsrc.require(str(exc) == stage_name, "self_test_params_stage")
        else:
            raise vsrc.StageError("self_test_params_accept")

    fake_root = Path("/tmp/nzbget-ref-selftest")
    fake_nzbget_root = fake_root / "nzbget_profile"
    fake_dest = fake_nzbget_root / "dest"
    fake_main = fake_nzbget_root / "main"
    fake_monarr_root = fake_root / "monarr_profile"
    fake_protected_path = Path("/tmp/nzbget-protected-selftest")
    fake_key = "secret-key-value"
    fake_mid = "seg1@fixture.invalid"

    nzbget_client = NzbgetRpcClient(
        0,
        "/jsonrpc",
        fake_key,
        [fake_key, str(fake_monarr_root), str(fake_main), str(fake_protected_path), fake_mid],
        ref_dest_root=fake_dest,
        ref_protected_roots=(str(fake_root), str(fake_nzbget_root)),
    )
    monarr_client = NzbgetRpcClient(
        0,
        "/nzbget/jsonrpc",
        fake_key,
        [
            fake_key,
            str(fake_root),
            str(fake_nzbget_root),
            str(fake_monarr_root),
            str(fake_protected_path),
            fake_mid,
        ],
    )

    ok_dest = str(fake_dest / "Noche.S01E01")
    ok_hist = json.dumps(
        {"jsonrpc": "2.0", "id": 1, "result": [{"NZBID": 1, "DestDir": ok_dest}]}
    ).encode("utf-8")
    nzbget_client._check_response_leaks(ok_hist, "nzbget_history", allow_ref_dest=True)

    for bad_payload, allow_ref, expected_stage, expected_field, expected_class in (
        (ok_hist, False, "nzbget_groups_leak", "unknown_field", "ref_protected_root"),
        (
            json.dumps({"result": [{"DestDir": str(fake_protected_path / "x")}]}).encode(
                "utf-8"
            ),
            False,
            "nzbget_groups_leak",
            "unknown_field",
            "protected_path",
        ),
        (
            json.dumps({"result": [{"DestDir": str(fake_protected_path / "x")}]}).encode(
                "utf-8"
            ),
            True,
            "nzbget_history_leak",
            "DestDir",
            "protected_path",
        ),
        (
            json.dumps({"result": [{"DestDir": ok_dest, "NZBName": str(fake_root)}]}).encode(
                "utf-8"
            ),
            True,
            "nzbget_history_leak",
            "NZBName",
            "ref_protected_root",
        ),
        (
            json.dumps({"result": [{"DestDir": str(fake_main / "x")}]}).encode("utf-8"),
            True,
            "nzbget_history_leak",
            "DestDir",
            "protected_path",
        ),
        (
            json.dumps({"result": [{"DestDir": f"{fake_dest}/../main/x"}]}).encode("utf-8"),
            True,
            "nzbget_history_leak",
            "DestDir",
            "ref_protected_root",
        ),
        (
            json.dumps({"result": [{"DestDir": str(fake_dest)}]}).encode("utf-8"),
            True,
            "nzbget_history_leak",
            "DestDir",
            "ref_protected_root",
        ),
        (
            json.dumps({"result": [{"DestDir": ok_dest, "Name": fake_key}]}).encode("utf-8"),
            True,
            "nzbget_history_leak",
            "Name",
            "secret",
        ),
        (
            json.dumps({"result": [{"DestDir": ok_dest, "NZBName": fake_mid}]}).encode("utf-8"),
            True,
            "nzbget_history_leak",
            "NZBName",
            "fixture_id",
        ),
        (
            json.dumps({"result": [{"DestDir": ok_dest, "UnexpectedKey": fake_key}]}).encode(
                "utf-8"
            ),
            True,
            "nzbget_history_leak",
            "unknown_field",
            "secret",
        ),
    ):
        stage_name = expected_stage[: -len("_leak")]
        try:
            nzbget_client._check_response_leaks(
                bad_payload, stage_name, allow_ref_dest=allow_ref
            )
        except vsrc.StageError as exc:
            vsrc.require(str(exc) == expected_stage, "self_test_leak_stage")
            vsrc.require(exc.leak_field == expected_field, "self_test_leak_field")
            vsrc.require(exc.leak_class == expected_class, "self_test_leak_class")
        else:
            raise vsrc.StageError("self_test_leak_missed")

    try:
        monarr_client._check_response_leaks(ok_hist, "monarr_history", allow_ref_dest=True)
    except vsrc.StageError as exc:
        vsrc.require(str(exc) == "monarr_history_leak", "self_test_monarr_leak_stage")
        vsrc.require(exc.leak_field == "DestDir", "self_test_monarr_leak_field")
        vsrc.require(exc.leak_class == "protected_path", "self_test_monarr_leak_class")
    else:
        raise vsrc.StageError("self_test_monarr_leak_missed")

    # DestDir boundary negative validator checks.
    with tempfile.TemporaryDirectory(prefix="nzbget-selftest-") as tmp_dir:
        tmp_root = Path(tmp_dir).resolve()
        dest_root = tmp_root / "dest"
        dest_root.mkdir()
        outside = tmp_root / "outside"
        outside.mkdir()
        sub = dest_root / "job1"
        sub.mkdir()
        (sub / "a.mkv").write_bytes(b"ok")
        for bad_dest, expected_stage in (
            ("relative/path", "nzbget_dest_abs"),
            (str(dest_root), "nzbget_dest_bound"),
            (f"{dest_root}/../outside", "nzbget_dest_bound"),
            (str(outside), "nzbget_dest_bound"),
            (str(dest_root / "missing"), "nzbget_dest_dir"),
        ):
            try:
                verify_nzbget_dest(
                    dest_root,
                    bad_dest,
                    hashlib.sha256(b"ok").hexdigest(),
                    b"ok",
                    "a.mkv",
                )
            except vsrc.StageError as exc:
                vsrc.require(str(exc) == expected_stage, "self_test_dest_bound_stage")
            else:
                raise vsrc.StageError("self_test_dest_bound_accept")

        try:
            verify_nzbget_dest(
                dest_root,
                str(sub),
                hashlib.sha256(b"other").hexdigest(),
                b"other",
                "a.mkv",
            )
        except vsrc.StageError as exc:
            vsrc.require(str(exc) == "nzbget_dest_bytes", "self_test_dest_bytes_stage")
        else:
            raise vsrc.StageError("self_test_dest_bytes_accept")

    secret_val = "sensitive-secret-token"
    err_buf = io.StringIO()
    try:
        raise RuntimeError(f"unexpected {secret_val} in {fake_root}")
    except RuntimeError as exc:
        with contextlib.redirect_stdout(err_buf):
            _sanitized_excepthook(type(exc), exc, exc.__traceback__)
    err_out = err_buf.getvalue().strip()
    vsrc.require(
        err_out.startswith(f"FAIL stage=RuntimeError file={Path(__file__).name} line=")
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

    class _FakeRpcClient:
        def __init__(self, outcome):
            self._outcome = outcome

        def rpc_ok(self, method, params, stage, *, req_id=1):
            if isinstance(self._outcome, Exception):
                raise self._outcome
            return self._outcome

    fake_fault = threading.Event()
    for fake_outcome, fake_hits, expected_stage, expected_cat in (
        (
            vsrc.StageError("nzbget_history_leak", leak_field="NZBName", leak_class="protected_path"),
            0,
            "nzbget_history_leak",
            "leak_error",
        ),
        (
            [{"Status": "FAILURE/PAR", "DestDir": str(fake_root), "NZBName": secret_val}],
            1,
            "nzbget_history_failed",
            "terminal_failed",
        ),
        ("bad-shape", 0, "nzbget_history_shape", "shape_error"),
        ([{"Status": 123}], 0, "nzbget_history_shape", "shape_error"),
        ([{"Status": "SUCCESS/ALL"}, {"Status": "SUCCESS/ALL"}], 1, "nzbget_history_dup", "duplicate_slot"),
        ([{"Status": "SUCCESS/ALL", "DestDir": ""}], 1, "nzbget_history_complete", "read_timeout"),
        ([], 0, "nzbget_history_complete", "nntp_timeout"),
        ([], 1, "nzbget_history_complete", "read_timeout"),
    ):
        diag_buf = io.StringIO()
        try:
            with contextlib.redirect_stdout(diag_buf):
                wait_completed_history(
                    _FakeRpcClient(fake_outcome),
                    label="nzbget",
                    proc=_FakeProc(),
                    nntp=_FakeNntp(fake_hits),
                    fault=fake_fault,
                    timeout=0.05,
                )
        except vsrc.StageError as exc:
            vsrc.require(str(exc) == expected_stage, "self_test_history_diag_stage")
        else:
            raise vsrc.StageError("self_test_history_diag_missed")
        diag_out = diag_buf.getvalue().strip()
        vsrc.require(
            diag_out.startswith(f"DIAG stage={expected_stage} category={expected_cat} ")
            and f"nntp_hits={fake_hits}" in diag_out
            and secret_val not in diag_out
            and str(fake_root) not in diag_out,
            "self_test_history_diag_output",
        )

    class _FakeReconcileClient:
        def __init__(self, groups_outcome, history_outcome=None, append_outcome=None):
            self._groups_outcome = groups_outcome
            self._history_outcome = history_outcome if history_outcome is not None else []
            self._append_outcome = (
                append_outcome if append_outcome is not None else (200, {"result": 0}, {})
            )
            self.append_calls = 0

        def rpc_ok(self, method, params, stage, *, req_id=1):
            if method == "listgroups":
                if isinstance(self._groups_outcome, Exception):
                    raise self._groups_outcome
                return self._groups_outcome
            if method == "history":
                if isinstance(self._history_outcome, Exception):
                    raise self._history_outcome
                return self._history_outcome
            raise AssertionError(f"unexpected method {method}")

        def post_rpc(self, method, params, stage, *, expected=(200,), req_id=1):
            assert method == "append"
            self.append_calls += 1
            return self._append_outcome

    # Preserve StageError (e.g., leak_field / leak_class) without swallowing or probing append.
    leak_client = _FakeReconcileClient(
        vsrc.StageError("monarr_groups_leak", leak_field="NZBName", leak_class="protected_path")
    )
    leak_buf = io.StringIO()
    try:
        with contextlib.redirect_stdout(leak_buf):
            reconcile_paused_group(
                leak_client,
                label="monarr",
                proc=_FakeProc(),
                append_params=["a.nzb"],
                timeout=0.05,
            )
    except vsrc.StageError as exc:
        vsrc.require(str(exc) == "monarr_groups_leak", "self_test_reconcile_leak_stage")
        vsrc.require(exc.leak_field == "NZBName", "self_test_reconcile_leak_field")
        vsrc.require(exc.leak_class == "protected_path", "self_test_reconcile_leak_class")
    else:
        raise vsrc.StageError("self_test_reconcile_leak_missed")
    vsrc.require(leak_client.append_calls == 0, "self_test_reconcile_no_append_on_leak")
    vsrc.require(
        "leak_field=NZBName leak_class=protected_path" in leak_buf.getvalue(),
        "self_test_reconcile_leak_diag",
    )

    # Distinguish truly empty timeout (with post-failure append probe) from history-moved job.
    empty_client = _FakeReconcileClient([], history_outcome=[], append_outcome=(200, {"result": 0}, {}))
    empty_buf = io.StringIO()
    try:
        with contextlib.redirect_stdout(empty_buf):
            reconcile_paused_group(
                empty_client,
                label="monarr",
                proc=_FakeProc(),
                append_params=["a.nzb"],
                timeout=0.05,
            )
    except vsrc.StageError as exc:
        vsrc.require(str(exc) == "monarr_group_reconcile", "self_test_reconcile_empty_stage")
    else:
        raise vsrc.StageError("self_test_reconcile_empty_missed")
    vsrc.require(empty_client.append_calls == 1, "self_test_reconcile_diag_append_once")
    empty_diag = empty_buf.getvalue().strip()
    vsrc.require(
        "history_count=0 history_status=none diag_append_http=200 diag_append_result=0"
        in empty_diag,
        "self_test_reconcile_empty_diag",
    )

    hist_client = _FakeReconcileClient(
        [],
        history_outcome=[{"Status": "FAILURE/PAR", "DestDir": str(fake_root), "NZBName": secret_val}],
    )
    hist_buf = io.StringIO()
    try:
        with contextlib.redirect_stdout(hist_buf):
            reconcile_paused_group(
                hist_client,
                label="monarr",
                proc=_FakeProc(),
                append_params=["a.nzb"],
                timeout=0.05,
            )
    except vsrc.StageError as exc:
        vsrc.require(str(exc) == "monarr_group_reconcile", "self_test_reconcile_hist_stage")
    else:
        raise vsrc.StageError("self_test_reconcile_hist_missed")
    vsrc.require(hist_client.append_calls == 0, "self_test_reconcile_no_append_on_hist")
    hist_diag = hist_buf.getvalue().strip()
    vsrc.require(
        "history_count=1 history_status=FAILURE/PAR diag_append_http=skipped diag_append_result=skipped"
        in hist_diag
        and secret_val not in hist_diag
        and str(fake_root) not in hist_diag,
        "self_test_reconcile_hist_diag",
    )

    # Ordinary 11-argument append parameter and marker regressions (no drone, exact *Unpack:yes only).
    for ok_ord_params, allow_unpack, require_unpack, stage_name in (
        ([], False, False, "monarr_group_params"),
        ([], False, False, "monarr_history_params"),
        ([unpack_entry], True, True, "nzbget_group_params"),
        ([], True, False, "nzbget_history_params"),
        ([unpack_entry], True, False, "nzbget_history_params"),
    ):
        validate_nzbget_params(
            ok_ord_params,
            None,
            stage=stage_name,
            allow_ref_unpack=allow_unpack,
            require_ref_unpack=require_unpack,
        )

    for bad_ord_params, allow_unpack, require_unpack, stage_name in (
        ([drone_entry], False, False, "monarr_group_params"),
        ([unpack_entry], False, False, "monarr_group_params"),
        ([{"Name": "monarr", "Value": "1"}], False, False, "monarr_group_params"),
        (None, False, False, "monarr_group_params"),
        ([], True, True, "nzbget_group_params"),
        ([drone_entry], True, True, "nzbget_group_params"),
        ([drone_entry, unpack_entry], True, True, "nzbget_group_params"),
        ([unpack_entry, unpack_entry], True, True, "nzbget_group_params"),
        ([{"Name": "*Unpack:", "Value": "no"}], True, True, "nzbget_group_params"),
        ([unpack_entry, {"Name": "extra", "Value": "secret"}], True, True, "nzbget_group_params"),
        ([drone_entry], True, False, "nzbget_history_params"),
        ([drone_entry, unpack_entry], True, False, "nzbget_history_params"),
        ([{"Name": "*Unpack:", "Value": "no"}], True, False, "nzbget_history_params"),
    ):
        try:
            validate_nzbget_params(
                bad_ord_params,
                None,
                stage=stage_name,
                allow_ref_unpack=allow_unpack,
                require_ref_unpack=require_unpack,
            )
        except vsrc.StageError as exc:
            vsrc.require(str(exc) == stage_name, "self_test_ord_params_stage")
        else:
            raise vsrc.StageError("self_test_ord_params_accept")

    _validate_no_monarr_marker_fields(
        {"NZBID": 1, "NZBName": "Noche.S01E01", "Parameters": []},
        stage="monarr_group_markers",
    )
    for bad_marker_row in (
        {"NZBID": 1, "MonarrMarker": "1"},
        {"NZBID": 1, "monarr_id": "1"},
        {"NZBID": 1, "drone": "abc"},
    ):
        try:
            _validate_no_monarr_marker_fields(bad_marker_row, stage="monarr_group_markers")
        except vsrc.StageError as exc:
            vsrc.require(str(exc) == "monarr_group_markers", "self_test_marker_stage")
        else:
            raise vsrc.StageError("self_test_marker_accept")

    vsrc.require(_parse_cli_mode(["--self-test"]) == ("self_test", False), "self_test_cli_self")
    vsrc.require(_parse_cli_mode(["--disposable"]) == ("run", False), "self_test_cli_disp")
    vsrc.require(
        _parse_cli_mode(["--disposable", "--ordinary"]) == ("run", True),
        "self_test_cli_disp_ord",
    )
    vsrc.require(_parse_cli_mode(["--ordinary"]) == ("run", True), "self_test_cli_ord")
    for bad_argv in ([], ["--unknown"], ["--ordinary", "--extra"], ["--self-test", "--ordinary"]):
        try:
            _parse_cli_mode(bad_argv)
        except vsrc.StageError as exc:
            vsrc.require(str(exc) == "sandbox_args", "self_test_cli_bad_stage")
        else:
            raise vsrc.StageError("self_test_cli_bad_accept")

    print("PASS verify_nzbget_reference_compat_self_tests", flush=True)
    return 0


def _sanitized_excepthook(kind, value, tb):
    if kind is vsrc.StageError and str(value):
        if (
            value.leak_field in KNOWN_NZBGET_HISTORY_FIELDS
            or value.leak_field == "unknown_field"
        ) and value.leak_class in vsrc.LEAK_SENTINEL_CLASSES:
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
