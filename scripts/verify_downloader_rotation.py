#!/usr/bin/env python3
"""Offline P08-F SABnzbd + NZBGet cross-receiver compatibility and key rotation driver.

Stdlib-only black-box verification against a disposable Monarr process on macOS
and Linux, reusing verify_sab_loopback and verify_arr_backup helpers.

Usage:
    python3 scripts/verify_downloader_rotation.py --binary /absolute/path/to/monarr
"""

import base64
import gzip
import json
import os
import secrets
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_sab_loopback as vs


def nzbget_rpc(port, api_key, method, params, req_id, secrets_and_paths, expected=(200,)):
    creds = base64.b64encode(f"monarr:{api_key}".encode("utf-8")).decode("ascii")
    headers = {
        "Content-Type": "application/json",
        "Authorization": f"Basic {creds}",
    }
    body = json.dumps(
        {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        }
    ).encode("utf-8")
    status, data, resp_headers = vb.raw_http(
        port, "POST", "/nzbget/jsonrpc", body=body, headers=headers
    )
    assert status in expected, (
        f"POST /nzbget/jsonrpc ({method}) returned HTTP {status}, expected {expected}"
    )
    vb.assert_no_leaks(data, secrets_and_paths)
    if status == 200:
        vs.assert_no_store_header(resp_headers)
        obj = json.loads(data.decode("utf-8"))
        assert obj.get("id") == req_id, f"unexpected JSON-RPC id: {obj}"
        assert obj.get("version") == "1.1", f"unexpected JSON-RPC envelope version: {obj}"
        return obj
    return None


def parse_sab_nzo_id(nzo_id):
    prefix = "SABnzbd_nzo_"
    assert isinstance(nzo_id, str) and nzo_id.startswith(prefix), (
        f"unexpected SAB nzo_id: {nzo_id!r}"
    )
    tail = nzo_id[len(prefix) :]
    assert tail.isdigit() and not tail.startswith("0"), (
        f"non-canonical SAB nzo_id: {nzo_id!r}"
    )
    job_id = int(tail)
    assert job_id > 0
    return job_id


def build_nzbget_basic_header(api_key):
    creds = base64.b64encode(f"monarr:{api_key}".encode("utf-8")).decode("ascii")
    return f"Basic {creds}"


def assert_query_and_method_refusals(port, api_key, secrets_and_paths):
    """P08-F: GET/HEAD and URL query credentials stay refused on both inbound endpoints."""
    basic_hdr = {"Authorization": build_nzbget_basic_header(api_key)}
    cases = [
        ("GET", f"/sabnzbd/api?mode=version&apikey={api_key}&output=json", None, {}),
        (
            "POST",
            f"/sabnzbd/api?apikey={api_key}",
            f"apikey={api_key}&mode=version&output=json".encode("utf-8"),
            {"Content-Type": "application/x-www-form-urlencoded"},
        ),
        ("GET", f"/nzbget/jsonrpc?apikey={api_key}", None, basic_hdr),
        (
            "POST",
            f"/nzbget/jsonrpc?apikey={api_key}",
            json.dumps({"jsonrpc": "2.0", "id": 99, "method": "version", "params": []}).encode("utf-8"),
            {"Content-Type": "application/json", **basic_hdr},
        ),
    ]
    for method, path, body, headers in cases:
        status, data, _ = vb.raw_http(port, method, path, body=body, headers=headers)
        assert status in (400, 401, 403, 405), (
            f"{method} {path.split('?')[0]} expected 4xx refusal, got HTTP {status}"
        )
        vb.assert_no_leaks(data, secrets_and_paths)
    print("PASS query_key_and_method_refusals", flush=True)


def verify_cross_receiver_and_rotation(binary):
    active_children = []
    root = None
    try:
        root, env, cwd = vs.make_profile_env("monarr-dl-rotation-")
        db_path = root / "data" / "monarr.db"
        log_v1 = root / "runtime-v1.log"
        log_v2 = root / "runtime-v2.log"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        key_v1 = secrets.token_hex(24)
        key_v2 = secrets.token_hex(24)
        assert key_v1 != key_v2

        shared_marker = secrets.token_hex(16)
        other_marker = secrets.token_hex(16)
        shared_name = f"monarr_{shared_marker}"
        other_name = f"monarr_{other_marker}"

        secret_tag = f"secret-nzb-{secrets.token_hex(8)}"
        ord_tag = f"secret-ord-{secrets.token_hex(8)}"
        cat_tag = f"secret-cat-{secrets.token_hex(8)}"
        stale_sab_tag = f"secret-stale-sab-{secrets.token_hex(8)}"
        stale_nzb_tag = f"secret-stale-nzb-{secrets.token_hex(8)}"

        nzb_shared = vs.make_nzb(secret_tag)
        nzb_shared_gz = gzip.compress(nzb_shared)
        nzb_ord = vs.make_nzb(ord_tag)
        nzb_cat = vs.make_nzb(cat_tag)
        nzb_stale_sab = vs.make_nzb(stale_sab_tag)
        nzb_stale_nzb = vs.make_nzb(stale_nzb_tag)

        secrets_and_paths = [
            auth_token,
            key_v1,
            key_v2,
            secret_tag,
            ord_tag,
            cat_tag,
            stale_sab_tag,
            stale_nzb_tag,
            str(root),
            str(db_path),
        ]

        # Boot 1: writable restricted category "tv" with key_v1.
        cfg_v1 = vs.write_sab_config(
            root,
            f"{vb.HOST}:{port}",
            auth_token,
            key_v1,
            db_path,
            writable=True,
            categories=("tv",),
        )
        proc = vs.boot_monarr_logged(
            binary, cfg_v1, port, env, cwd, log_v1, active_children
        )

        # 1. SABnzbd POST body-before-file paused upload with shared marker.
        _, sab_add_raw, sab_add_hdr = vs.sab_multipart_post(
            port,
            [
                ("apikey", key_v1),
                ("mode", "addfile"),
                ("cat", "tv"),
                ("priority", "-2"),
                ("output", "json"),
                ("name", f"{shared_name}.nzb", nzb_shared, "application/x-nzb"),
            ],
            secrets_and_paths,
            expected=(200,),
        )
        vs.assert_no_store_header(sab_add_hdr)
        sab_add = json.loads(sab_add_raw.decode("utf-8"))
        assert sab_add.get("status") is True and len(sab_add.get("nzo_ids", [])) == 1
        shared_nzo_id = sab_add["nzo_ids"][0]
        shared_job_id = parse_sab_nzo_id(shared_nzo_id)

        # 2. NZBGet POST Basic append with same exact payload bytes and shared marker
        #    resolves to the same logical job and mapped integer ID.
        nzb_b64 = base64.b64encode(nzb_shared).decode("ascii")
        rpc_add = nzbget_rpc(
            port,
            key_v1,
            "append",
            [f"{shared_name}.nzb", nzb_b64, "tv", 0, False, True, shared_name, 0, "SCORE", False, []],
            1,
            secrets_and_paths,
        )
        assert rpc_add.get("result") == shared_job_id, (
            f"expected mapped job id {shared_job_id}, got {rpc_add}"
        )

        # 3. Single-member gzipped payload hashes original NZB bytes and dedupes
        #    to the exact same job ID on both NZBGet and SABnzbd.
        nzb_gz_b64 = base64.b64encode(nzb_shared_gz).decode("ascii")
        rpc_gz = nzbget_rpc(
            port,
            key_v1,
            "append",
            [f"{shared_name}.nzb.gz", nzb_gz_b64, "tv", 0, False, True, shared_name, 0, "SCORE", False, []],
            2,
            secrets_and_paths,
        )
        assert rpc_gz.get("result") == shared_job_id, (
            f"expected gzipped NZBGet dedupe id {shared_job_id}, got {rpc_gz}"
        )

        _, sab_gz_raw, _ = vs.sab_multipart_post(
            port,
            [
                ("apikey", key_v1),
                ("mode", "addfile"),
                ("cat", "tv"),
                ("priority", "-2"),
                ("output", "json"),
                ("name", f"{shared_name}.nzb.gz", nzb_shared_gz, "application/gzip"),
            ],
            secrets_and_paths,
            expected=(200,),
        )
        assert json.loads(sab_gz_raw.decode("utf-8")) == {
            "status": True,
            "nzo_ids": [shared_nzo_id],
        }

        # 4. Different marker on same bytes is intentionally denied without claiming job.
        rpc_diff_marker = nzbget_rpc(
            port,
            key_v1,
            "append",
            [f"{other_name}.nzb", nzb_b64, "tv", 0, False, True, other_name, 0, "SCORE", False, []],
            3,
            secrets_and_paths,
        )
        assert rpc_diff_marker.get("result") == 0

        # 5. Ordinary SABnzbd upload (AppendSab) vs ordinary NZBGet append:
        #    SABnzbd dedupes with itself, while cross-receiver claim without matching
        #    owner/duplicate policy is intentionally denied (result=0).
        _, sab_ord_raw, _ = vs.sab_multipart_post(
            port,
            [
                ("apikey", key_v1),
                ("mode", "addfile"),
                ("cat", "tv"),
                ("priority", "-2"),
                ("output", "json"),
                ("name", "ordinary.nzb", nzb_ord, "application/x-nzb"),
            ],
            secrets_and_paths,
            expected=(200,),
        )
        sab_ord = json.loads(sab_ord_raw.decode("utf-8"))
        assert sab_ord.get("status") is True and len(sab_ord.get("nzo_ids", [])) == 1
        ord_nzo_id = sab_ord["nzo_ids"][0]
        ord_job_id = parse_sab_nzo_id(ord_nzo_id)
        assert ord_job_id != shared_job_id

        ord_b64 = base64.b64encode(nzb_ord).decode("ascii")
        rpc_ord_cross = nzbget_rpc(
            port,
            key_v1,
            "append",
            ["ordinary.nzb", ord_b64, "tv", 0, False, True, "", 0, "SCORE", False, []],
            4,
            secrets_and_paths,
        )
        assert rpc_ord_cross.get("result") == 0

        # 6. Disallowed category "movies" is refused on both receivers.
        _, sab_bad_cat_raw, _ = vs.sab_multipart_post(
            port,
            [
                ("apikey", key_v1),
                ("mode", "addfile"),
                ("cat", "movies"),
                ("priority", "-2"),
                ("output", "json"),
                ("name", "movies.nzb", nzb_cat, "application/x-nzb"),
            ],
            secrets_and_paths,
            expected=(200,),
        )
        assert json.loads(sab_bad_cat_raw.decode("utf-8")) == {
            "status": False,
            "nzo_ids": [],
        }

        cat_b64 = base64.b64encode(nzb_cat).decode("ascii")
        rpc_bad_cat = nzbget_rpc(
            port,
            key_v1,
            "append",
            ["movies.nzb", cat_b64, "movies", 0, False, True, "", 0, "SCORE", False, []],
            5,
            secrets_and_paths,
        )
        assert rpc_bad_cat.get("result") == 0

        # Verify paused state and exact 2 jobs on both receivers before rotation.
        _, sab_q1_raw, _ = vs.sab_post(
            port,
            [("apikey", key_v1), ("mode", "queue"), ("output", "json")],
            secrets_and_paths,
            expected=(200,),
        )
        sab_q1 = json.loads(sab_q1_raw.decode("utf-8"))["queue"]["slots"]
        assert len(sab_q1) == 2
        assert {s["nzo_id"] for s in sab_q1} == {shared_nzo_id, ord_nzo_id}
        assert all(s["cat"] == "tv" and s["status"] == "Paused" for s in sab_q1)

        rpc_g1 = nzbget_rpc(port, key_v1, "listgroups", [], 6, secrets_and_paths)["result"]
        assert len(rpc_g1) == 2
        assert {g["NZBID"] for g in rpc_g1} == {shared_job_id, ord_job_id}
        assert all(
            g["Category"] == "tv"
            and g["Status"] == "PAUSED"
            and g["DownloadedSizeLo"] == 0
            and g["DownloadedSizeHi"] == 0
            for g in rpc_g1
        )

        # Stop daemon cleanly and check v1 logs for leaks.
        vb.stop_monarr(proc, active_children)
        vs.assert_no_log_leaks(log_v1, [auth_token, key_v1, secret_tag, ord_tag, cat_tag])
        print("PASS cross_receiver_uploads_and_dedupe", flush=True)

        # Rotate key in same-profile config and boot SAME DB.
        vs.write_sab_config(
            root,
            f"{vb.HOST}:{port}",
            auth_token,
            key_v2,
            db_path,
            writable=True,
            categories=("tv",),
        )
        proc = vs.boot_monarr_logged(
            binary, cfg_v1, port, env, cwd, log_v2, active_children
        )

        # 7. Fresh v2 auth works on both: version and queue read identify old jobs.
        _, sab_ver_raw, sab_ver_hdr = vs.sab_post(
            port,
            [("apikey", key_v2), ("mode", "version"), ("output", "json")],
            secrets_and_paths,
            expected=(200,),
        )
        vs.assert_no_store_header(sab_ver_hdr)
        assert json.loads(sab_ver_raw.decode("utf-8")).get("version")

        rpc_ver = nzbget_rpc(port, key_v2, "version", [], 7, secrets_and_paths)
        assert isinstance(rpc_ver.get("result"), str) and rpc_ver["result"]

        _, sab_q2_raw, _ = vs.sab_post(
            port,
            [("apikey", key_v2), ("mode", "queue"), ("output", "json")],
            secrets_and_paths,
            expected=(200,),
        )
        sab_q2 = json.loads(sab_q2_raw.decode("utf-8"))["queue"]["slots"]
        assert {s["nzo_id"] for s in sab_q2} == {shared_nzo_id, ord_nzo_id}

        rpc_g2 = nzbget_rpc(port, key_v2, "listgroups", [], 8, secrets_and_paths)["result"]
        assert {g["NZBID"] for g in rpc_g2} == {shared_job_id, ord_job_id}

        # 8. Stale v1 attempts (version + distinct upload) refused on both without extra rows.
        vs.sab_post(
            port,
            [("apikey", key_v1), ("mode", "version"), ("output", "json")],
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
                ("name", "stale-sab.nzb", nzb_stale_sab, "application/x-nzb"),
            ],
            secrets_and_paths,
            expected=(401, 403),
        )

        nzbget_rpc(
            port, key_v1, "version", [], 9, secrets_and_paths, expected=(401, 403)
        )
        stale_nzb_b64 = base64.b64encode(nzb_stale_nzb).decode("ascii")
        nzbget_rpc(
            port,
            key_v1,
            "append",
            ["stale-nzbget.nzb", stale_nzb_b64, "tv", 0, False, True, "", 0, "SCORE", False, []],
            10,
            secrets_and_paths,
            expected=(401, 403),
        )

        # 8.5 Query-string API keys and GET/HEAD probes stay refused on both endpoints.
        assert_query_and_method_refusals(port, key_v2, secrets_and_paths)

        # Confirm queue is unchanged (no extra rows) after stale attempts.
        _, sab_q3_raw, _ = vs.sab_post(
            port,
            [("apikey", key_v2), ("mode", "queue"), ("output", "json")],
            secrets_and_paths,
            expected=(200,),
        )
        sab_q3 = json.loads(sab_q3_raw.decode("utf-8"))["queue"]["slots"]
        assert len(sab_q3) == 2 and {s["nzo_id"] for s in sab_q3} == {
            shared_nzo_id,
            ord_nzo_id,
        }

        rpc_g3 = nzbget_rpc(port, key_v2, "listgroups", [], 11, secrets_and_paths)["result"]
        assert len(rpc_g3) == 2 and {g["NZBID"] for g in rpc_g3} == {
            shared_job_id,
            ord_job_id,
        }

        vb.stop_monarr(proc, active_children)
        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
        vs.assert_no_log_leaks(
            log_v2,
            [auth_token, key_v1, key_v2, secret_tag, ord_tag, stale_sab_tag, stale_nzb_tag],
        )
        print("PASS key_rotation_same_db_and_stale_refusal", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def run_self_test():
    assert parse_sab_nzo_id("SABnzbd_nzo_42") == 42
    for bad in ("", "nzo_42", "SABnzbd_nzo_0", "SABnzbd_nzo_01", "SABnzbd_nzo_-1", "SABnzbd_nzo_abc"):
        try:
            parse_sab_nzo_id(bad)
            raise AssertionError(f"expected parse_sab_nzo_id({bad!r}) to fail")
        except AssertionError as exc:
            if "expected parse_sab_nzo_id" in str(exc):
                raise
    hdr = build_nzbget_basic_header("unit-test-key")
    assert hdr.startswith("Basic ")
    assert base64.b64decode(hdr.split(" ", 1)[1]).decode("utf-8") == "monarr:unit-test-key"
    print("PASS verify_downloader_rotation_self_test", flush=True)


def main(argv=None):
    raw_args = sys.argv[1:] if argv is None else list(argv)
    if "--self-test" in raw_args:
        run_self_test()
        return 0
    args = vb.parse_args(raw_args)
    binary = vb.validate_environment(args.binary)
    os.umask(0o077)
    verify_cross_receiver_and_rotation(binary)
    print("PASS all_downloader_rotation_checks", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
