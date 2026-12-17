#!/usr/bin/env python3
"""Offline P08-F strictly POST-only SABnzbd compatibility verification driver.

Stdlib-only black-box verification for strictly POST-only SABnzbd credential
handling, category projection, and multipart upload guards against a disposable
Monarr process on macOS and Linux.

Usage:
    python3 scripts/verify_sab_loopback.py --binary /absolute/path/to/monarr
"""

import json
import os
import secrets
import subprocess as sp
import sys
import tempfile
import urllib.parse
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb

REJECTED_STATUSES = (400, 401, 403, 404, 405)


def make_profile_env(prefix):
    root = Path(tempfile.mkdtemp(prefix=prefix)).resolve()
    os.chmod(root, 0o700)
    home_dir = root / "home"
    tmp_dir = root / "tmp"
    cwd_dir = root / "cwd"
    for folder in (home_dir, tmp_dir, cwd_dir):
        folder.mkdir(mode=0o700)
    return root, vb.private_env(tmp_dir, home_dir), cwd_dir


def write_sab_config(
    profile_root,
    bind_addr,
    auth_token,
    sab_api_key,
    db_path,
    *,
    writable=False,
    categories=("tv",),
    log_level="debug",
):
    data_dir = profile_root / "data"
    media_root = profile_root / "media"
    dl_root = profile_root / "downloads"
    usenet_dl = dl_root / "usenet"
    staging_dir = profile_root / "staging"
    for folder in (data_dir, media_root, dl_root, usenet_dl, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    cats_toml = json.dumps(list(categories))

    config_path = profile_root / "monarr.toml"
    config_path.write_text(
        f"""[general]
data_dir="{data_dir}"
db_path="{db_path}"
shutdown_timeout_secs=5
log_level="{log_level}"
lock_runtime_mutations=false

[modules]
indexers=false
bt_external=false
usenet=true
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
web=true
mcp=false

[globe]
auto_detect_wan_home=false

[web]
bind_addr="{bind_addr}"
auth_token="{auth_token}"
auth_bypass_local_lan=false
enable_ui=false
enable_mcp_http=false
enable_sonarr_compat=false
enable_radarr_compat=false
enable_lidarr_compat=false
enable_torznab_proxy=false
enable_requests_portal=false
enable_seerr_compat=false
auth_max_failures=0
assistant_auto_triage=false
assistant_native_incidents=false

[web.usenet_compat]
enabled=true
api_key="{sab_api_key}"
writable={str(writable).lower()}
verified_handoff=false
categories={cats_toml}

[storage]
download_roots=["{dl_root}"]
media_roots=["{media_root}"]
staging_dir="{staging_dir}"

[usenet]
download_dir="{usenet_dl}"
verify_par2=true
""",
        encoding="utf-8",
    )
    os.chmod(config_path, 0o600)
    return config_path


def boot_monarr_logged(binary, config_path, port, env, cwd, log_path, active_children):
    fd = os.open(log_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "wb") as log_fh:
        proc = sp.Popen(
            [binary, "-c", str(config_path), "serve"],
            env=env,
            cwd=str(cwd),
            stdin=sp.DEVNULL,
            stdout=log_fh,
            stderr=sp.STDOUT,
        )
    active_children.append(proc)

    def live():
        if proc.poll() is not None:
            raise RuntimeError(f"monarr exited prematurely with status {proc.returncode}")
        status, _, _ = vb.raw_http(port, "GET", "/livez")
        return status == 200

    vb.wait_for(live, timeout=20.0)
    return proc


def assert_no_store_header(headers):
    assert headers.get("cache-control") == "no-store", (
        f"expected Cache-Control: no-store, got {headers.get('cache-control')!r}"
    )


def sab_request(port, method, params, secrets_and_paths, headers=None, expected=REJECTED_STATUSES):
    qs = urllib.parse.urlencode(params, doseq=True)
    path = f"/sabnzbd/api?{qs}" if qs else "/sabnzbd/api"
    status, data, resp_headers = vb.raw_http(port, method, path, headers=headers)
    assert status in expected, f"{method} /sabnzbd/api returned HTTP {status}, expected {expected}"
    vb.assert_no_leaks(data, secrets_and_paths)
    return status, data, resp_headers


def sab_post(port, form_fields, secrets_and_paths, query="", headers=None, expected=(200,)):
    req_headers = {"Content-Type": "application/x-www-form-urlencoded"}
    if headers:
        req_headers.update(headers)
    body = urllib.parse.urlencode(form_fields, doseq=True).encode("utf-8")
    path = f"/sabnzbd/api?{query}" if query else "/sabnzbd/api"
    status, data, resp_headers = vb.raw_http(
        port, "POST", path, body=body, headers=req_headers
    )
    assert status in expected, f"POST /sabnzbd/api returned HTTP {status}, expected {expected}"
    vb.assert_no_leaks(data, secrets_and_paths)
    return status, data, resp_headers


def encode_multipart(parts):
    boundary = f"----monarr-sab-{secrets.token_hex(8)}"
    chunks = []
    for part in parts:
        if len(part) == 2:
            name, value = part
            chunks.append(
                f"--{boundary}\r\n"
                f'Content-Disposition: form-data; name="{name}"\r\n\r\n'
                f"{value}\r\n".encode("utf-8")
            )
        elif len(part) == 4:
            name, filename, content_bytes, content_type = part
            chunks.append(
                f"--{boundary}\r\n"
                f'Content-Disposition: form-data; name="{name}"; filename="{filename}"\r\n'
                f"Content-Type: {content_type}\r\n\r\n".encode("utf-8")
            )
            chunks.append(content_bytes)
            chunks.append(b"\r\n")
        else:
            raise ValueError("unexpected multipart field tuple")
    chunks.append(f"--{boundary}--\r\n".encode("utf-8"))
    return boundary, b"".join(chunks)


def sab_multipart_post(
    port,
    parts,
    secrets_and_paths,
    query="",
    headers=None,
    expected=(200,),
):
    boundary, body = encode_multipart(parts)
    req_headers = {"Content-Type": f"multipart/form-data; boundary={boundary}"}
    if headers:
        req_headers.update(headers)
    path = f"/sabnzbd/api?{query}" if query else "/sabnzbd/api"
    status, data, resp_headers = vb.raw_http(
        port, "POST", path, body=body, headers=req_headers
    )
    assert status in expected, (
        f"POST multipart /sabnzbd/api returned HTTP {status}, expected {expected}"
    )
    vb.assert_no_leaks(data, secrets_and_paths)
    return status, data, resp_headers


def make_nzb(tag):
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">\n'
        f'  <file poster="poster@example.invalid" date="1700000000" subject="{tag}.mkv (1/1)">\n'
        "    <groups><group>alt.binaries.test</group></groups>\n"
        f'    <segments><segment bytes="1024" number="1">{tag}@example.invalid</segment></segments>\n'
        "  </file>\n"
        "</nzb>\n"
    ).encode("utf-8")


def assert_no_log_leaks(log_path, forbidden):
    raw = log_path.read_bytes()
    vb.assert_no_leaks(raw, forbidden)


def verify_post_only_rejection_and_reads(binary):
    active_children = []
    root = None
    try:
        root, env, cwd = make_profile_env("monarr-sab-post-only-")
        db_path = root / "data" / "monarr.db"
        log_path = root / "runtime.log"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        sab_key = secrets.token_hex(24)
        wrong_key = secrets.token_hex(24)
        secrets_and_paths = [auth_token, sab_key, wrong_key, str(root), str(db_path)]

        cfg = write_sab_config(
            root,
            f"{vb.HOST}:{port}",
            auth_token,
            sab_key,
            db_path,
            writable=False,
            categories=("tv",),
        )
        proc = boot_monarr_logged(binary, cfg, port, env, cwd, log_path, active_children)

        # 1. Strict rejection of GET and HEAD (with or without query credentials) on loopback.
        for method in ("GET", "HEAD"):
            sab_request(
                port,
                method,
                [("mode", "version"), ("apikey", sab_key), ("output", "json")],
                secrets_and_paths,
                expected=REJECTED_STATUSES,
            )
            sab_request(
                port,
                method,
                [],
                secrets_and_paths,
                expected=REJECTED_STATUSES,
            )

        # 2. Strict rejection of POST with query parameters, including valid key in URL + body.
        query_str = urllib.parse.urlencode(
            [("apikey", sab_key), ("mode", "version"), ("output", "json")]
        )
        sab_post(
            port,
            [],
            secrets_and_paths,
            query=query_str,
            expected=REJECTED_STATUSES,
        )
        sab_post(
            port,
            [("apikey", sab_key), ("mode", "version"), ("output", "json")],
            secrets_and_paths,
            query=query_str,
            expected=REJECTED_STATUSES,
        )

        # 3. Wrong key, admin token, and header-only key rejected on POST form.
        for bad_key in (wrong_key, auth_token):
            sab_post(
                port,
                [("apikey", bad_key), ("mode", "version"), ("output", "json")],
                secrets_and_paths,
                expected=(401, 403),
            )
        sab_post(
            port,
            [("mode", "version"), ("output", "json")],
            secrets_and_paths,
            headers={"X-Api-Key": sab_key},
            expected=(401, 403),
        )

        # 4. Genuinely supported POST form read modes and category projection.
        for mode in ("version", "queue", "history", "get_config", "get_cats"):
            _, data, headers = sab_post(
                port,
                [("apikey", sab_key), ("mode", mode), ("output", "json")],
                secrets_and_paths,
                expected=(200,),
            )
            assert_no_store_header(headers)
            obj = json.loads(data.decode("utf-8"))
            if mode == "version":
                assert isinstance(obj.get("version"), str) and obj["version"]
            elif mode == "queue":
                assert isinstance(obj.get("queue"), dict)
                assert isinstance(obj["queue"].get("slots"), list)
            elif mode == "history":
                assert isinstance(obj.get("history"), dict)
                assert isinstance(obj["history"].get("slots"), list)
            elif mode == "get_config":
                cfg_obj = obj.get("config")
                assert isinstance(cfg_obj, dict), f"expected config dict, got {obj}"
                cats = cfg_obj.get("categories")
                assert isinstance(cats, list), f"expected config.categories list, got {cfg_obj}"
                assert [c.get("name") for c in cats] == ["tv"], (
                    f"unexpected config.categories names: {cats}"
                )
                assert cfg_obj.get("misc") == {}, (
                    f"expected empty config.misc, got {cfg_obj.get('misc')!r}"
                )
                for forbidden_key in ("servers", "api_key", "nzb_key"):
                    assert forbidden_key not in cfg_obj, (
                        f"unexpected key {forbidden_key!r} in get_config"
                    )
            elif mode == "get_cats":
                assert obj == {"categories": ["tv"]}, f"unexpected get_cats payload: {obj}"

        # 5. Read-only permission refuses writes on POST form and multipart upload.
        _, sort_data, _ = sab_post(
            port,
            [("apikey", sab_key), ("mode", "queue"), ("name", "sort"), ("sort", "name")],
            secrets_and_paths,
            expected=(200,),
        )
        assert json.loads(sort_data.decode("utf-8")).get("status") is False

        _, ro_upload_data, _ = sab_multipart_post(
            port,
            [
                ("apikey", sab_key),
                ("mode", "addfile"),
                ("cat", "tv"),
                ("priority", "-2"),
                ("output", "json"),
                ("name", "readonly.nzb", make_nzb("readonly"), "application/x-nzb"),
            ],
            secrets_and_paths,
            expected=(200,),
        )
        assert json.loads(ro_upload_data.decode("utf-8")) == {"status": False, "nzo_ids": []}

        vb.stop_monarr(proc, active_children)
        assert_no_log_leaks(log_path, [sab_key, wrong_key, auth_token])
        print("PASS sab_post_only_rejection_and_reads", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def verify_post_multipart_uploads_and_guards(binary):
    active_children = []
    root = None
    try:
        root, env, cwd = make_profile_env("monarr-sab-uploads-")
        db_path = root / "data" / "monarr.db"
        log_path = root / "runtime.log"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        sab_key = secrets.token_hex(24)
        wrong_key = secrets.token_hex(24)
        secrets_and_paths = [auth_token, sab_key, wrong_key, str(root), str(db_path)]

        cfg = write_sab_config(
            root,
            f"{vb.HOST}:{port}",
            auth_token,
            sab_key,
            db_path,
            writable=True,
            categories=("tv",),
        )
        proc = boot_monarr_logged(binary, cfg, port, env, cwd, log_path, active_children)

        nzb_tv = make_nzb("tv-item-1")
        nzb_movies = make_nzb("movies-item-1")
        nzb_peer = make_nzb("peer-item-1")

        # 1. Multipart key AFTER file must be rejected before buffering upload.
        sab_multipart_post(
            port,
            [
                ("name", "late-key.nzb", nzb_tv, "application/x-nzb"),
                ("apikey", sab_key),
                ("mode", "addfile"),
                ("cat", "tv"),
                ("priority", "-2"),
                ("output", "json"),
            ],
            secrets_and_paths,
            expected=(401, 403),
        )

        # 2. Multipart with URL query string rejected even when body has valid key.
        sab_multipart_post(
            port,
            [
                ("apikey", sab_key),
                ("mode", "addfile"),
                ("cat", "tv"),
                ("priority", "-2"),
                ("name", "query-upload.nzb", nzb_tv, "application/x-nzb"),
            ],
            secrets_and_paths,
            query=urllib.parse.urlencode([("apikey", sab_key), ("mode", "addfile")]),
            expected=REJECTED_STATUSES,
        )

        # 3. Stale/wrong key and admin token rejected on multipart upload.
        for bad_key in (wrong_key, auth_token):
            sab_multipart_post(
                port,
                [
                    ("apikey", bad_key),
                    ("mode", "addfile"),
                    ("cat", "tv"),
                    ("priority", "-2"),
                    ("name", "bad-key.nzb", nzb_tv, "application/x-nzb"),
                ],
                secrets_and_paths,
                expected=(401, 403),
            )

        # 4. Positive multipart upload: body-only key BEFORE file.
        _, add_data, add_headers = sab_multipart_post(
            port,
            [
                ("apikey", sab_key),
                ("mode", "addfile"),
                ("cat", "tv"),
                ("priority", "-2"),
                ("output", "json"),
                ("name", "ordinary.nzb", nzb_tv, "application/x-nzb"),
            ],
            secrets_and_paths,
            expected=(200,),
        )
        assert_no_store_header(add_headers)
        add_obj = json.loads(add_data.decode("utf-8"))
        assert add_obj.get("status") is True, f"expected status=true, got {add_obj}"
        nzo_ids = add_obj.get("nzo_ids")
        assert (
            isinstance(nzo_ids, list)
            and len(nzo_ids) == 1
            and isinstance(nzo_ids[0], str)
            and nzo_ids[0].startswith("SABnzbd_nzo_")
        ), f"unexpected nzo_ids: {add_obj}"

        # 5. Idempotent re-upload of the same NZB returns the same nzo_id without duplication.
        _, idem_data, _ = sab_multipart_post(
            port,
            [
                ("apikey", sab_key),
                ("mode", "addfile"),
                ("cat", "tv"),
                ("priority", "-2"),
                ("output", "json"),
                ("name", "ordinary.nzb", nzb_tv, "application/x-nzb"),
            ],
            secrets_and_paths,
            expected=(200,),
        )
        idem_obj = json.loads(idem_data.decode("utf-8"))
        assert idem_obj == {"status": True, "nzo_ids": nzo_ids}, (
            f"expected idempotent nzo_ids {nzo_ids}, got {idem_obj}"
        )

        # 6. Unauthorized category is refused.
        _, bad_cat_data, _ = sab_multipart_post(
            port,
            [
                ("apikey", sab_key),
                ("mode", "addfile"),
                ("cat", "movies"),
                ("priority", "-2"),
                ("output", "json"),
                ("name", "movies.nzb", nzb_movies, "application/x-nzb"),
            ],
            secrets_and_paths,
            expected=(200,),
        )
        assert json.loads(bad_cat_data.decode("utf-8")) == {"status": False, "nzo_ids": []}

        # 7. Peer extensions off (verified_handoff=false) refuses handoff upload and monarr_output.
        peer_marker = secrets.token_hex(16)
        _, handoff_data, handoff_headers = sab_multipart_post(
            port,
            [
                ("apikey", sab_key),
                ("mode", "addfile"),
                ("cat", "tv"),
                ("priority", "-2"),
                ("nzbname", f"monarr_{peer_marker}"),
                ("output", "json"),
                ("name", f"monarr_{peer_marker}.nzb", nzb_peer, "application/x-nzb"),
            ],
            secrets_and_paths,
            headers={"x-monarr-verified-handoff": "1"},
            expected=(200,),
        )
        assert_no_store_header(handoff_headers)
        assert json.loads(handoff_data.decode("utf-8")) == {"status": False, "nzo_ids": []}

        # Malformed handoff header value is rejected before queueing.
        sab_multipart_post(
            port,
            [
                ("apikey", sab_key),
                ("mode", "addfile"),
                ("cat", "tv"),
                ("priority", "-2"),
                ("nzbname", f"monarr_{peer_marker}"),
                ("output", "json"),
                ("name", f"monarr_{peer_marker}.nzb", nzb_peer, "application/x-nzb"),
            ],
            secrets_and_paths,
            headers={"x-monarr-verified-handoff": "0"},
            expected=REJECTED_STATUSES,
        )

        sab_post(
            port,
            [
                ("apikey", sab_key),
                ("mode", "monarr_output"),
                ("nzo_id", nzo_ids[0]),
                ("marker", f"monarr_{peer_marker}"),
                ("info_hash", "0" * 40),
            ],
            secrets_and_paths,
            expected=REJECTED_STATUSES,
        )

        # 8. Queue reflects only the single authorized upload.
        _, queue_data, queue_headers = sab_post(
            port,
            [("apikey", sab_key), ("mode", "queue"), ("output", "json")],
            secrets_and_paths,
            expected=(200,),
        )
        assert_no_store_header(queue_headers)
        slots = json.loads(queue_data.decode("utf-8"))["queue"]["slots"]
        assert len(slots) == 1, f"expected 1 queued slot, got {len(slots)}"
        assert slots[0].get("nzo_id") == nzo_ids[0]
        assert slots[0].get("cat") == "tv"

        _, history_data, history_headers = sab_post(
            port,
            [("apikey", sab_key), ("mode", "history"), ("output", "json")],
            secrets_and_paths,
            expected=(200,),
        )
        assert_no_store_header(history_headers)
        history_slots = json.loads(history_data.decode("utf-8"))["history"]["slots"]
        assert history_slots == [], f"expected empty history, got {history_slots}"

        vb.stop_monarr(proc, active_children)
        assert_no_log_leaks(log_path, [sab_key, wrong_key, auth_token])
        print("PASS sab_post_multipart_uploads_and_guards", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def main(argv=None):
    args = vb.parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    os.umask(0o077)
    verify_post_only_rejection_and_reads(binary)
    verify_post_multipart_uploads_and_guards(binary)
    print("PASS all_sab_loopback_checks", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
