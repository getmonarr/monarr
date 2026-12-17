#!/usr/bin/env python3
"""Offline P08-F SABnzbd native queue, lost-ack reconciliation, and rotation driver.

Stdlib-only black-box verification against a disposable Monarr process on macOS
and Linux using synthetic loopback NNTP and reusing verify_arr_backup,
verify_sab_loopback, verify_downloader_rotation, and verify_native_provider.

Usage:
    python3 scripts/verify_sab_export.py --binary /absolute/path/to/monarr
    python3 scripts/verify_sab_export.py --binary /absolute/path/to/monarr --dedicated
"""

import argparse
import hashlib
import json
import os
import re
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


def write_sab_nntp_config(
    profile_root,
    bind_addr,
    auth_token,
    sab_key,
    db_path,
    nntp_port,
    *,
    categories=("tv",),
    export_dir=None,
    client_root=None,
):
    cfg_path = vs.write_sab_config(
        profile_root,
        bind_addr,
        auth_token,
        sab_key,
        db_path,
        writable=True,
        categories=categories,
    )
    export_toml = ""
    if export_dir is not None or client_root is not None:
        assert export_dir is not None and client_root is not None
        export_toml = f"""
[web.usenet_compat.sabnzbd_export]
directory="{export_dir}"
client_root="{client_root}"
"""
    extra = f"""{export_toml}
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


SAB_STANDALONE_VERSION_RE = re.compile(r"^Monarr \d+\.\d+\.\d+(?:[+-][0-9A-Za-z.-]+)?$")
SAB_DEDICATED_VERSION_RE = re.compile(
    r"^\d{4}\.\d{2}-Monarr-\d+\.\d+\.\d+(?:[+-][0-9A-Za-z.-]+)?$"
)


def assert_sab_version(ver_obj, *, dedicated):
    version = ver_obj.get("version")
    pattern = SAB_DEDICATED_VERSION_RE if dedicated else SAB_STANDALONE_VERSION_RE
    assert isinstance(version, str) and pattern.fullmatch(version), (
        f"unexpected SAB version: {ver_obj}"
    )


def wait_for_stage(fn, *, timeout, stage):
    try:
        return vb.wait_for(fn, timeout=timeout)
    except TimeoutError as exc:
        raise TimeoutError(f"timed out waiting for {stage}") from exc


def send_addfile_lost_response(port, parts):
    """Send a SABnzbd multipart addfile POST over loopback and drop before reading body."""
    boundary, body = vs.encode_multipart(parts)
    req = (
        f"POST /sabnzbd/api HTTP/1.1\r\n"
        f"Host: {vb.HOST}:{port}\r\n"
        f"Content-Type: multipart/form-data; boundary={boundary}\r\n"
        f"Content-Length: {len(body)}\r\n"
        f"Connection: close\r\n"
        f"\r\n"
    ).encode("ascii") + body
    with socket.create_connection((vb.HOST, port), timeout=10) as sock:
        sock.sendall(req)
        try:
            first = sock.recv(1)
        except TimeoutError as exc:
            raise TimeoutError("timed out waiting for lost-ack first reply byte") from exc
        assert first, "server closed connection before sending lost-ack reply"


def verify_sab_export_flow(binary, *, dedicated=False):
    active_children = []
    root = None
    nntp = None
    fault = threading.Event()
    try:
        nntp = vnp._NntpServer(fault)
        root, env, cwd = vs.make_profile_env("monarr-sab-export-")
        db_path = root / "data" / "monarr.db"
        usenet_dl = root / "downloads" / "usenet"
        export_dir = None
        client_root = None
        if dedicated:
            export_dir = root / "export"
            export_dir.mkdir(mode=0o700)
            os.chmod(export_dir, 0o700)
            client_root = "/imports"
        log_v1 = root / "runtime-v1.log"
        log_v2 = root / "runtime-v2.log"
        port = vb.free_loopback_port()

        auth_token = secrets.token_hex(32)
        key_v1 = secrets.token_hex(24)
        key_v2 = secrets.token_hex(24)
        assert key_v1 != key_v2

        peer_marker = secrets.token_hex(16)
        title = "Noche.S01E01"
        media_name = "Noche.S01E01.mkv"
        mid = "seg1@fixture.invalid"
        payload = b"monarr-sab-export-payload-0123456789"
        expected_sha256 = hashlib.sha256(payload).hexdigest()
        nzb_bytes = vnp._build_nzb([(media_name, mid, payload)])
        nntp.set_rules({f"<{mid}>".encode("ascii"): ("ok", vnp._yenc(payload, media_name))})

        stale_nzb = vnp._build_nzb(
            [("Stale.S01E01.mkv", "stale@fixture.invalid", b"stale-payload")]
        )

        secrets_and_paths = [
            auth_token,
            key_v1,
            key_v2,
            str(root),
            str(db_path),
            str(usenet_dl),
            media_name,
            mid,
            "fixture@example.invalid",
        ]
        if export_dir is not None:
            secrets_and_paths.append(str(export_dir))

        cfg_v1 = write_sab_nntp_config(
            root,
            f"{vb.HOST}:{port}",
            auth_token,
            key_v1,
            db_path,
            nntp.port,
            categories=("tv",),
            export_dir=export_dir,
            client_root=client_root,
        )
        proc = vs.boot_monarr_logged(
            binary, cfg_v1, port, env, cwd, log_v1, active_children
        )

        # 1. Public SAB body-authenticated POST endpoints with extensions disabled.
        _, ver_raw, ver_hdr = vs.sab_post(
            port,
            [("apikey", key_v1), ("mode", "version"), ("output", "json")],
            secrets_and_paths,
            expected=(200,),
        )
        vs.assert_no_store_header(ver_hdr)
        ver_obj = json.loads(ver_raw.decode("utf-8"))
        assert_sab_version(ver_obj, dedicated=dedicated)

        if dedicated:
            vdr.nzbget_rpc(
                port,
                key_v1,
                "version",
                [],
                1,
                secrets_and_paths,
                expected=(401, 403, 404, 409),
            )

        vs.sab_post(
            port,
            [
                ("apikey", key_v1),
                ("mode", "monarr_output"),
                ("nzo_id", "SABnzbd_nzo_1"),
                ("marker", f"monarr_{peer_marker}"),
                ("info_hash", "0" * 40),
            ],
            secrets_and_paths,
            expected=vs.REJECTED_STATUSES,
        )

        _, handoff_raw, _ = vs.sab_multipart_post(
            port,
            [
                ("apikey", key_v1),
                ("mode", "addfile"),
                ("cat", "tv"),
                ("priority", "-2"),
                ("nzbname", f"monarr_{peer_marker}"),
                ("output", "json"),
                ("name", f"monarr_{peer_marker}.nzb", nzb_bytes, "application/x-nzb"),
            ],
            secrets_and_paths,
            headers={"X-Monarr-Verified-Handoff": "1"},
            expected=(200,),
        )
        assert json.loads(handoff_raw.decode("utf-8")) == {"status": False, "nzo_ids": []}
        assert not fault.is_set() and nntp.total_counts() == 0

        # 2. Drop first paused upload reply, recover via queue, and replay without duplicate.
        upload_parts = [
            ("apikey", key_v1),
            ("mode", "addfile"),
            ("cat", "tv"),
            ("priority", "-2"),
            ("output", "json"),
            ("name", f"{title}.nzb", nzb_bytes, "application/x-nzb"),
        ]
        send_addfile_lost_response(port, upload_parts)

        def poll_reconciled_queue():
            _, q_raw, _ = vs.sab_post(
                port,
                [("apikey", key_v1), ("mode", "queue"), ("output", "json")],
                secrets_and_paths,
                expected=(200,),
            )
            queue = json.loads(q_raw.decode("utf-8"))["queue"]
            return queue if len(queue["slots"]) == 1 else None

        q_obj = wait_for_stage(
            poll_reconciled_queue,
            timeout=15.0,
            stage="lost-ack queue reconciliation",
        )
        assert q_obj.get("paused") is False
        slots = q_obj["slots"]
        assert len(slots) == 1
        qrow = slots[0]
        nzo_id = qrow["nzo_id"]
        vdr.parse_sab_nzo_id(nzo_id)
        assert qrow["status"] == "Paused"
        assert qrow["cat"] == "tv"
        assert isinstance(qrow["filename"], str) and qrow["filename"].startswith("monarr_")
        assert "storage" not in qrow

        _, replay_raw, _ = vs.sab_multipart_post(
            port, upload_parts, secrets_and_paths, expected=(200,)
        )
        assert json.loads(replay_raw.decode("utf-8")) == {
            "status": True,
            "nzo_ids": [nzo_id],
        }
        _, q_after_replay_raw, _ = vs.sab_post(
            port,
            [("apikey", key_v1), ("mode", "queue"), ("output", "json")],
            secrets_and_paths,
            expected=(200,),
        )
        q_after_replay_obj = json.loads(q_after_replay_raw.decode("utf-8"))["queue"]
        assert q_after_replay_obj.get("paused") is False
        q_after_replay = q_after_replay_obj["slots"]
        assert len(q_after_replay) == 1 and q_after_replay[0]["nzo_id"] == nzo_id
        assert not fault.is_set() and nntp.total_counts() == 0

        # 3. Resume, download from loopback NNTP, and verify native bytes/digest + history types.
        _, resume_raw, _ = vs.sab_post(
            port,
            [
                ("apikey", key_v1),
                ("mode", "queue"),
                ("name", "resume"),
                ("value", nzo_id),
                ("output", "json"),
            ],
            secrets_and_paths,
            expected=(200,),
        )
        assert json.loads(resume_raw.decode("utf-8")) == {
            "status": True,
            "nzo_ids": [nzo_id],
        }

        def poll_completed_history():
            assert not fault.is_set(), "synthetic NNTP server fault"
            _, h_raw, _ = vs.sab_post(
                port,
                [("apikey", key_v1), ("mode", "history"), ("output", "json")],
                secrets_and_paths,
                expected=(200,),
            )
            items = json.loads(h_raw.decode("utf-8"))["history"]["slots"]
            if len(items) == 1 and items[0].get("status") == "Completed":
                return items
            return None

        hist = wait_for_stage(
            poll_completed_history,
            timeout=20.0,
            stage="completed history entry",
        )
        assert len(hist) == 1
        hrow = hist[0]
        assert hrow["nzo_id"] == nzo_id
        assert hrow["status"] == "Completed"
        assert hrow["category"] == "tv"
        assert isinstance(hrow["name"], str) and hrow["name"].startswith("monarr_")
        assert title not in hrow["name"]
        assert type(hrow["bytes"]) is int and hrow["bytes"] == len(payload)
        assert hrow["percentage"] == "100.00"
        assert hrow["loaded"] is False
        assert hrow["fail_message"] == ""
        assert type(hrow["completed"]) is int and hrow["completed"] > 0

        storage = None
        leaf = None
        if dedicated:
            storage = hrow.get("storage")
            assert isinstance(storage, str) and storage.startswith(
                f"{client_root}/monarr-"
            ), f"unexpected SAB dedicated storage: {storage!r}"
            leaf = storage[len(client_root) + 1 :]
            assert (
                leaf.startswith("monarr-")
                and "/" not in leaf
                and len(leaf) == len("monarr-") + 32
            )
            assert title not in storage
        else:
            assert "storage" not in hrow

        _, q_done_raw, _ = vs.sab_post(
            port,
            [("apikey", key_v1), ("mode", "queue"), ("output", "json")],
            secrets_and_paths,
            expected=(200,),
        )
        q_done = json.loads(q_done_raw.decode("utf-8"))["queue"]
        assert q_done["slots"] == []
        assert q_done.get("paused") is False
        assert not fault.is_set()
        assert nntp.total_counts() == 1
        assert nntp.count(f"<{mid}>".encode("ascii")) == 1

        native_matches = [
            p
            for p in usenet_dl.rglob(media_name)
            if p.is_file() and not p.is_symlink()
        ]
        assert len(native_matches) == 1
        native_file = native_matches[0]
        native_bytes = native_file.read_bytes()
        assert native_bytes == payload
        assert hashlib.sha256(native_bytes).hexdigest() == expected_sha256

        exported_file = None
        if dedicated:
            export_entries = list(export_dir.iterdir())
            assert len(export_entries) == 1 and export_entries[0].name == leaf
            leaf_dir = export_dir / leaf
            assert leaf_dir.is_dir() and not leaf_dir.is_symlink()
            leaf_files = list(leaf_dir.iterdir())
            assert len(leaf_files) == 1 and leaf_files[0].name == media_name
            exported_file = leaf_dir / media_name
            assert exported_file.is_file() and not exported_file.is_symlink()
            exported_bytes = exported_file.read_bytes()
            assert exported_bytes == payload
            assert hashlib.sha256(exported_bytes).hexdigest() == expected_sha256

        vb.stop_monarr(proc, active_children)
        vs.assert_no_log_leaks(log_v1, [auth_token, key_v1, media_name, mid])
        print(
            "PASS sab_dedicated_export_completion"
            if dedicated
            else "PASS sab_lost_ack_reconcile_and_native_completion",
            flush=True,
        )

        # 4. Restart with rotated SAB key, reject stale grant, preserve history.
        write_sab_nntp_config(
            root,
            f"{vb.HOST}:{port}",
            auth_token,
            key_v2,
            db_path,
            nntp.port,
            categories=("tv",),
            export_dir=export_dir,
            client_root=client_root,
        )
        proc = vs.boot_monarr_logged(
            binary, cfg_v1, port, env, cwd, log_v2, active_children
        )

        for mode in ("version", "queue", "history"):
            vs.sab_post(
                port,
                [("apikey", key_v1), ("mode", mode), ("output", "json")],
                secrets_and_paths,
                expected=(401, 403),
            )
        vs.sab_multipart_post(
            port,
            [
                ("apikey", key_v1),
                ("mode", "addfile"),
                ("cat", "tv"),
                ("priority", "-2"),
                ("output", "json"),
                ("name", "stale.nzb", stale_nzb, "application/x-nzb"),
            ],
            secrets_and_paths,
            expected=(401, 403),
        )

        _, ver2_raw, _ = vs.sab_post(
            port,
            [("apikey", key_v2), ("mode", "version"), ("output", "json")],
            secrets_and_paths,
            expected=(200,),
        )
        assert_sab_version(json.loads(ver2_raw.decode("utf-8")), dedicated=dedicated)

        _, hist2_raw, _ = vs.sab_post(
            port,
            [("apikey", key_v2), ("mode", "history"), ("output", "json")],
            secrets_and_paths,
            expected=(200,),
        )
        hist2 = json.loads(hist2_raw.decode("utf-8"))["history"]["slots"]
        assert len(hist2) == 1
        assert hist2[0]["nzo_id"] == nzo_id
        assert hist2[0]["bytes"] == len(payload)
        if dedicated:
            assert hist2[0].get("storage") == storage
        else:
            assert "storage" not in hist2[0]

        _, q2_raw, _ = vs.sab_post(
            port,
            [("apikey", key_v2), ("mode", "queue"), ("output", "json")],
            secrets_and_paths,
            expected=(200,),
        )
        q2 = json.loads(q2_raw.decode("utf-8"))["queue"]
        assert q2["slots"] == []
        assert q2.get("paused") is False

        if dedicated:
            tampered = b"tampered-export-bytes-99999999999999999"
            exported_file.write_bytes(tampered)
            tamper_status, tamper_raw, _ = vs.sab_post(
                port,
                [("apikey", key_v2), ("mode", "history"), ("output", "json")],
                secrets_and_paths,
                expected=(200, 403, 409),
            )
            if tamper_status == 200:
                assert json.loads(tamper_raw.decode("utf-8"))["history"]["slots"] == []
            assert native_file.read_bytes() == payload
            assert exported_file.read_bytes() == tampered

        vb.stop_monarr(proc, active_children)
        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
        vs.assert_no_log_leaks(log_v2, [auth_token, key_v1, key_v2, media_name, mid])
        print(
            "PASS sab_dedicated_export_rotation_and_tamper_rejection"
            if dedicated
            else "PASS sab_rotation_and_stale_grant_rejection",
            flush=True,
        )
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


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Verify Monarr SABnzbd queue, lost-ack reconciliation, rotation, and optional dedicated export."
    )
    parser.add_argument(
        "--binary",
        required=True,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--dedicated",
        action="store_true",
        help="Enable [web.usenet_compat.sabnzbd_export] and verify isolated export directory and storage alias.",
    )
    return parser.parse_args(argv)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    os.umask(0o077)
    verify_sab_export_flow(binary, dedicated=args.dedicated)
    print(
        "PASS all_sab_dedicated_export_checks"
        if args.dedicated
        else "PASS all_sab_export_checks",
        flush=True,
    )
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
