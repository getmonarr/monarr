#!/usr/bin/env python3
"""Offline P08-F NZBGet consumer export, lost-ack reconciliation, and rotation driver.

Stdlib-only black-box verification against a disposable Monarr process on macOS
and Linux using synthetic loopback NNTP and reusing verify_arr_backup,
verify_sab_loopback, verify_downloader_rotation, and verify_native_provider.

Usage:
    python3 scripts/verify_nzbget_export.py --binary /absolute/path/to/monarr
"""

import base64
import json
import os
import secrets
import socket
import sys
import threading
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_downloader_rotation as vdr
import verify_native_provider as vnp
import verify_sab_loopback as vs


def write_export_config(
    profile_root,
    bind_addr,
    auth_token,
    compat_key,
    db_path,
    export_dir,
    client_root,
    nntp_port,
    *,
    categories=("tv",),
):
    cfg_path = vs.write_sab_config(
        profile_root,
        bind_addr,
        auth_token,
        compat_key,
        db_path,
        writable=True,
        categories=categories,
    )
    extra = f"""
[web.usenet_compat.nzbget_export]
directory="{export_dir}"
client_root="{client_root}"

[[usenet.servers]]
name="loopback"
host="{vb.HOST}"
port={nntp_port}
use_tls=false
connections=1
priority=0
"""
    cfg_path.write_text(cfg_path.read_text(encoding="utf-8") + extra, encoding="utf-8")
    os.chmod(cfg_path, 0o600)
    return cfg_path


def send_append_lost_response(port, api_key, params, req_id):
    """Send an NZBGet JSON-RPC append over loopback and close before reading any ack."""
    creds = base64.b64encode(f"monarr:{api_key}".encode("utf-8")).decode("ascii")
    body = json.dumps(
        {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "append",
            "params": params,
        }
    ).encode("utf-8")
    req = (
        f"POST /nzbget/jsonrpc HTTP/1.1\r\n"
        f"Host: {vb.HOST}:{port}\r\n"
        f"Authorization: Basic {creds}\r\n"
        f"Content-Type: application/json\r\n"
        f"Content-Length: {len(body)}\r\n"
        f"Connection: close\r\n"
        f"\r\n"
    ).encode("ascii") + body
    with socket.create_connection((vb.HOST, port), timeout=10) as sock:
        sock.sendall(req)
        sock.shutdown(socket.SHUT_WR)


def nzbget_rpc_with_headers(
    port, api_key, method, params, req_id, extra_headers, secrets_and_paths, expected
):
    creds = base64.b64encode(f"monarr:{api_key}".encode("utf-8")).decode("ascii")
    headers = {
        "Content-Type": "application/json",
        "Authorization": f"Basic {creds}",
    }
    headers.update(extra_headers)
    body = json.dumps(
        {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        }
    ).encode("utf-8")
    status, data, _ = vb.raw_http(
        port, "POST", "/nzbget/jsonrpc", body=body, headers=headers
    )
    assert status in expected, (
        f"POST /nzbget/jsonrpc ({method}) returned HTTP {status}, expected {expected}"
    )
    vb.assert_no_leaks(data, secrets_and_paths)
    return status, data


def verify_nzbget_export_flow(binary):
    active_children = []
    root = None
    nntp = None
    fault = threading.Event()
    try:
        nntp = vnp._NntpServer(fault)
        root, env, cwd = vs.make_profile_env("monarr-nzbget-export-")
        db_path = root / "data" / "monarr.db"
        export_dir = root / "export"
        export_dir.mkdir(mode=0o700)
        os.chmod(export_dir, 0o700)
        usenet_dl = root / "downloads" / "usenet"
        client_root = "/imports"
        log_v1 = root / "runtime-v1.log"
        log_v2 = root / "runtime-v2.log"
        port = vb.free_loopback_port()

        auth_token = secrets.token_hex(32)
        key_v1 = secrets.token_hex(24)
        key_v2 = secrets.token_hex(24)
        assert key_v1 != key_v2

        drone = secrets.token_hex(16)
        title = "Noche.S01E01"
        media_name = "Noche.S01E01.mkv"
        mid = "seg1@fixture.invalid"
        payload = b"monarr-nzbget-export-payload-0123456789"
        nzb_bytes = vnp._build_nzb([(media_name, mid, payload)])
        nzb_b64 = base64.b64encode(nzb_bytes).decode("ascii")
        nntp.set_rules({f"<{mid}>".encode("ascii"): ("ok", vnp._yenc(payload, media_name))})

        stale_nzb = vnp._build_nzb(
            [("Stale.S01E01.mkv", "stale@fixture.invalid", b"stale-payload")]
        )
        stale_b64 = base64.b64encode(stale_nzb).decode("ascii")

        secrets_and_paths = [
            auth_token,
            key_v1,
            key_v2,
            str(root),
            str(db_path),
            str(export_dir),
            str(usenet_dl),
            media_name,
            mid,
            "fixture@example.invalid",
        ]

        cfg_v1 = write_export_config(
            root,
            f"{vb.HOST}:{port}",
            auth_token,
            key_v1,
            db_path,
            export_dir,
            client_root,
            nntp.port,
            categories=("tv",),
        )
        proc = vs.boot_monarr_logged(
            binary, cfg_v1, port, env, cwd, log_v1, active_children
        )

        # 1. Consumer discovery & boundary checks: no private peer extensions or SABnzbd access.
        ver = vdr.nzbget_rpc(port, key_v1, "version", [], 1, secrets_and_paths)
        assert isinstance(ver.get("result"), str) and ver["result"].startswith(
            "2026.12-Monarr-"
        ), f"unexpected consumer version: {ver}"

        vs.sab_post(
            port,
            [("apikey", key_v1), ("mode", "version"), ("output", "json")],
            secrets_and_paths,
            expected=(401, 403, 404, 409),
        )
        vdr.nzbget_rpc(
            port,
            key_v1,
            "monarr.output",
            [1, f"monarr_{drone}", "0" * 40],
            2,
            secrets_and_paths,
            expected=(404,),
        )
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
        nzbget_rpc_with_headers(
            port,
            key_v1,
            "append",
            append_params,
            3,
            {"X-Monarr-Verified-Handoff": "1"},
            secrets_and_paths,
            expected=(400,),
        )
        assert (
            vdr.nzbget_rpc(port, key_v1, "listgroups", [], 4, secrets_and_paths)[
                "result"
            ]
            == []
        )
        assert (
            vdr.nzbget_rpc(port, key_v1, "history", [], 5, secrets_and_paths)["result"]
            == []
        )
        assert not fault.is_set() and nntp.total_counts() == 0

        # 2. Ordinary append with artificial lost response (no ack read by sender),
        #    followed by listgroups/history reconciliation without a second append.
        send_append_lost_response(port, key_v1, append_params, 4)

        def poll_reconciled_group():
            res = vdr.nzbget_rpc(
                port, key_v1, "listgroups", [], 5, secrets_and_paths
            )["result"]
            return res if len(res) == 1 else None

        groups = vb.wait_for(poll_reconciled_group, timeout=15.0)
        assert len(groups) == 1
        row = groups[0]
        job_id = row["NZBID"]
        assert isinstance(job_id, int) and job_id > 0
        assert row["NZBName"] == title
        assert row["Category"] == "tv"
        assert row["Status"] == "PAUSED"
        assert row["Parameters"] == [{"Name": "drone", "Value": drone}]
        assert "DestDir" not in row
        assert (
            vdr.nzbget_rpc(port, key_v1, "history", [], 6, secrets_and_paths)["result"]
            == []
        )
        assert not fault.is_set() and nntp.total_counts() == 0

        # 3. Resume, download from synthetic loopback NNTP, and verify detached export + native seed.
        resumed = vdr.nzbget_rpc(
            port, key_v1, "editqueue", ["GroupResume", "", [job_id]], 7, secrets_and_paths
        )
        assert resumed.get("result") is True

        def poll_completed_history():
            assert not fault.is_set(), "synthetic NNTP server fault"
            items = vdr.nzbget_rpc(
                port, key_v1, "history", [], 8, secrets_and_paths
            )["result"]
            if len(items) == 1 and items[0].get("Status") == "SUCCESS/ALL":
                return items
            return None

        hist = vb.wait_for(poll_completed_history, timeout=20.0)
        assert len(hist) == 1
        hrow = hist[0]
        assert hrow["NZBID"] == job_id
        assert hrow["NZBName"] == title
        assert hrow["Name"] == title
        assert hrow["MoveStatus"] == "SUCCESS"
        assert hrow["UnpackStatus"] == "NONE"
        assert hrow["Parameters"] == [{"Name": "drone", "Value": drone}]
        dest_dir = hrow.get("DestDir")
        assert isinstance(dest_dir, str) and dest_dir.startswith(f"{client_root}/monarr-")
        leaf = dest_dir[len(client_root) + 1 :]
        assert leaf.startswith("monarr-") and "/" not in leaf and len(leaf) == len("monarr-") + 32

        assert (
            vdr.nzbget_rpc(port, key_v1, "listgroups", [], 9, secrets_and_paths)["result"]
            == []
        )
        assert not fault.is_set()
        assert nntp.total_counts() == 1
        assert nntp.count(f"<{mid}>".encode("ascii")) == 1

        export_entries = list(export_dir.iterdir())
        assert len(export_entries) == 1 and export_entries[0].name == leaf
        leaf_dir = export_dir / leaf
        assert leaf_dir.is_dir() and not leaf_dir.is_symlink()
        leaf_files = list(leaf_dir.iterdir())
        assert len(leaf_files) == 1 and leaf_files[0].name == media_name
        exported_file = leaf_dir / media_name
        assert exported_file.is_file() and not exported_file.is_symlink()
        assert exported_file.read_bytes() == payload

        native_matches = [
            p
            for p in usenet_dl.rglob(media_name)
            if p.is_file() and not p.is_symlink()
        ]
        assert len(native_matches) == 1
        native_file = native_matches[0]
        assert native_file.read_bytes() == payload

        vb.stop_monarr(proc, active_children)
        vs.assert_no_log_leaks(log_v1, [auth_token, key_v1, media_name, mid])
        print("PASS nzbget_export_lost_ack_reconcile_and_detached_export", flush=True)

        # 4. Restart with rotated key, reject old credentials, reject modified export,
        #    and preserve operator/native bytes.
        write_export_config(
            root,
            f"{vb.HOST}:{port}",
            auth_token,
            key_v2,
            db_path,
            export_dir,
            client_root,
            nntp.port,
            categories=("tv",),
        )
        proc = vs.boot_monarr_logged(
            binary, cfg_v1, port, env, cwd, log_v2, active_children
        )

        for method, params, req_id in [
            ("version", [], 10),
            ("listgroups", [], 11),
            ("history", [], 12),
            (
                "append",
                [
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
                ],
                13,
            ),
        ]:
            vdr.nzbget_rpc(
                port, key_v1, method, params, req_id, secrets_and_paths, expected=(401, 403)
            )

        ver2 = vdr.nzbget_rpc(port, key_v2, "version", [], 14, secrets_and_paths)
        assert isinstance(ver2.get("result"), str) and ver2["result"].startswith(
            "2026.12-Monarr-"
        )
        hist2 = vdr.nzbget_rpc(port, key_v2, "history", [], 15, secrets_and_paths)[
            "result"
        ]
        assert len(hist2) == 1
        assert hist2[0]["NZBID"] == job_id
        assert hist2[0]["DestDir"] == dest_dir
        assert (
            vdr.nzbget_rpc(port, key_v2, "listgroups", [], 16, secrets_and_paths)[
                "result"
            ]
            == []
        )

        tampered = b"tampered-export-bytes-99999999999999999"
        exported_file.write_bytes(tampered)
        hist_after_tamper = vdr.nzbget_rpc(
            port, key_v2, "history", [], 17, secrets_and_paths
        )["result"]
        assert hist_after_tamper == []
        assert native_file.read_bytes() == payload
        assert exported_file.read_bytes() == tampered

        vb.stop_monarr(proc, active_children)
        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
        vs.assert_no_log_leaks(log_v2, [auth_token, key_v1, key_v2, media_name, mid])
        print("PASS nzbget_export_rotation_and_tamper_rejection", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        if nntp is not None:
            try:
                nntp.close()
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def main(argv=None):
    args = vb.parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    os.umask(0o077)
    verify_nzbget_export_flow(binary)
    print("PASS all_nzbget_export_checks", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
