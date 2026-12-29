#!/usr/bin/env python3
"""Offline P07-E and P17-C backup and separate-config restore verification driver.

Stdlib-only local verification for Monarr Sonarr/Radarr compatibility backup
and restore behavior on macOS and Linux.

Usage:
    python3 scripts/verify_arr_backup.py --binary /absolute/path/to/monarr
"""

import argparse
import hashlib
import http.client
import json
import os
import secrets
import shutil
import socket
import sqlite3
import stat
import subprocess as sp
import sys
import tempfile
import time
from pathlib import Path

HOST = "127.0.0.1"
SQLITE_MAGIC = b"SQLite format 3\x00"
SQLITE_SIDECAR_SUFFIXES = ("-wal", "-shm", "-journal")


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Verify Monarr Sonarr/Radarr backup and separate-config restore."
    )
    parser.add_argument(
        "--binary",
        required=True,
        help="Absolute path to local monarr executable.",
    )
    return parser.parse_args(argv)


def validate_environment(binary_arg):
    if not __debug__ or sys.flags.optimize != 0:
        raise SystemExit("refusing to run with -O (assertions disabled)")
    if not hasattr(os, "geteuid"):
        raise SystemExit("POSIX environment with os.geteuid is required")
    if os.geteuid() == 0:
        raise SystemExit("refusing to run as root")
    if sys.platform not in ("darwin", "linux"):
        raise SystemExit(f"unsupported platform: {sys.platform}")

    binary = Path(binary_arg)
    if not binary.is_absolute():
        raise SystemExit("--binary must be an absolute path")
    if not binary.exists() or not binary.is_file():
        raise SystemExit("--binary must point to an existing regular file")
    if not os.access(binary, os.X_OK):
        raise SystemExit("--binary must be executable")
    return str(binary)


def free_loopback_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind((HOST, 0))
        sock.listen(1)
        return sock.getsockname()[1]


def private_env(tmp_dir, home_dir):
    return {
        "PATH": "/usr/bin:/bin",
        "HOME": str(home_dir),
        "TMPDIR": str(tmp_dir),
        "LC_ALL": "C",
    }


def raw_http(port, method, path, body=None, headers=None):
    conn = http.client.HTTPConnection(HOST, port, timeout=25)
    try:
        conn.request(method, path, body, headers or {})
        reply = conn.getresponse()
        return reply.status, reply.read(), {k.lower(): v for k, v in reply.getheaders()}
    finally:
        conn.close()


def wait_for(fn, timeout=20.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            result = fn()
            if result:
                return result
        except (ConnectionError, OSError, http.client.HTTPException):
            pass
        time.sleep(0.1)
    raise TimeoutError("timed out waiting for condition")


def start_monarr(binary, config_path, env, cwd, active_children):
    proc = sp.Popen(
        [binary, "-c", str(config_path), "serve"],
        env=env,
        cwd=str(cwd),
        stdin=sp.DEVNULL,
        stdout=sp.DEVNULL,
        stderr=sp.DEVNULL,
    )
    active_children.append(proc)
    return proc


def stop_monarr(proc, active_children):
    if proc is None:
        return
    try:
        if proc.poll() is None:
            proc.terminate()
        try:
            rc = proc.wait(timeout=12)
        except sp.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
            raise RuntimeError("monarr did not stop cleanly on SIGTERM")
        if rc != 0:
            raise RuntimeError(f"monarr exited with non-zero status {rc}")
    finally:
        if proc in active_children:
            active_children.remove(proc)


def boot_monarr(binary, config_path, port, env, cwd, active_children):
    proc = start_monarr(binary, config_path, env, cwd, active_children)

    def live():
        if proc.poll() is not None:
            raise RuntimeError(f"monarr exited prematurely with status {proc.returncode}")
        status, _, _ = raw_http(port, "GET", "/livez")
        return status == 200

    wait_for(live, timeout=20.0)
    return proc


def write_profile_config(profile_root, domain, port, auth_token, compat_key, db_path):
    data_dir = profile_root / "data"
    tv_root = profile_root / "tv"
    movie_root = profile_root / "movies"
    dl_root = profile_root / "downloads"
    staging_dir = profile_root / "staging"
    for folder in (data_dir, tv_root, movie_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    is_sonarr = domain == "sonarr"
    is_radarr = domain == "radarr"
    key_line = (
        f'sonarr_compat_api_key="{compat_key}"'
        if is_sonarr
        else f'radarr_compat_api_key="{compat_key}"'
    )

    config_path = profile_root / "monarr.toml"
    config_path.write_text(
        f"""[general]
data_dir="{data_dir}"
db_path="{db_path}"
shutdown_timeout_secs=5
log_level="warn"
lock_runtime_mutations=false

[modules]
indexers=false
bt_external=false
usenet=false
media_tv={str(is_sonarr).lower()}
media_movies={str(is_radarr).lower()}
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
bind_addr="{HOST}:{port}"
auth_token="{auth_token}"
auth_bypass_local_lan=false
enable_mcp_http=false
enable_sonarr_compat={str(is_sonarr).lower()}
enable_radarr_compat={str(is_radarr).lower()}
{key_line}

[storage]
download_roots=["{dl_root}"]
media_roots=["{tv_root}","{movie_root}"]
staging_dir="{staging_dir}"

[media]
tv_root="{tv_root}"
movie_root="{movie_root}"
auto_import_on_complete=false
tv_automation_enabled=false
movie_automation_enabled=false
""",
        encoding="utf-8",
    )
    os.chmod(config_path, 0o600)
    return config_path


def assert_no_leaks(raw_bytes, secrets_and_paths):
    assert SQLITE_MAGIC not in raw_bytes, "API response leaked SQLite bytes"
    text = raw_bytes.decode("utf-8", errors="replace")
    for sensitive in secrets_and_paths:
        if sensitive:
            assert sensitive not in text, "API response leaked secret or sensitive path"


def api_json(port, method, path, api_key, secrets_and_paths, payload=None, expected=(200,)):
    headers = {"X-Api-Key": api_key}
    body = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(payload).encode("utf-8")
    status, data, _ = raw_http(port, method, path, body=body, headers=headers)
    assert status in expected, f"{method} {path} returned HTTP {status}, expected {expected}"
    assert_no_leaks(data, secrets_and_paths)
    return json.loads(data.decode("utf-8")), data


def poll_command(port, base, cmd_id, api_key, secrets_and_paths, terminal_statuses):
    def check():
        obj, _ = api_json(
            port,
            "GET",
            f"{base}/command/{cmd_id}",
            api_key,
            secrets_and_paths,
            expected=(200,),
        )
        if obj.get("status") in terminal_statuses:
            return obj
        return None

    return wait_for(check, timeout=15.0)


def assert_no_sqlite_sidecars(db_path, context="database"):
    db_str = os.fspath(db_path)
    for suffix in SQLITE_SIDECAR_SUFFIXES:
        sidecar = Path(f"{db_str}{suffix}")
        assert not os.path.lexists(sidecar), (
            f"unexpected SQLite {suffix} sidecar present on {context}"
        )


def query_sqlite_ro(db_path, sql, params=()):
    path = Path(os.path.abspath(os.fspath(db_path)))
    assert not path.is_symlink(), "refusing to inspect symlinked SQLite database"
    assert path.is_file(), "SQLite database path is not a regular file"
    assert_no_sqlite_sidecars(path, context="offline database")
    uri = f"{path.as_uri()}?mode=ro&immutable=1"
    conn = sqlite3.connect(uri, uri=True)
    try:
        conn.execute("PRAGMA query_only=ON")
        rows = conn.execute(sql, params).fetchall()
    finally:
        conn.close()
    assert_no_sqlite_sidecars(path, context="offline database after read-only query")
    return rows


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(128 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def verify_backup_files(backup_dir, domain, listing, expected_ids):
    assert backup_dir.is_dir() and not backup_dir.is_symlink()
    assert stat.S_IMODE(backup_dir.stat().st_mode) == 0o700
    assert len(listing) == len(expected_ids)
    assert [entry["id"] for entry in listing] == sorted(expected_ids, reverse=True)

    digests = {}
    for entry in listing:
        cid = entry["id"]
        assert "path" not in entry, "backup listing must not expose filesystem path"
        assert entry["name"] == f"{domain}-{cid}.sqlite3"
        assert entry["type"] == "manual"
        assert entry["monarrScope"] == "database"
        assert isinstance(entry["size"], int) and entry["size"] > 0
        assert isinstance(entry["time"], str) and entry["time"]

        sqlite_file = backup_dir / f"{domain}-{cid}.sqlite3"
        receipt_file = backup_dir / f"{domain}-{cid}.json"
        for fpath in (sqlite_file, receipt_file):
            assert fpath.is_file() and not fpath.is_symlink()
            assert stat.S_IMODE(fpath.stat().st_mode) == 0o600

        raw_bytes = sqlite_file.read_bytes()
        assert len(raw_bytes) == entry["size"]
        digest = hashlib.sha256(raw_bytes).hexdigest()

        receipt = json.loads(receipt_file.read_text(encoding="utf-8"))
        assert receipt["id"] == cid
        assert receipt["domain"] == domain
        assert receipt["size"] == len(raw_bytes)
        assert receipt["sha256"] == digest

        assert query_sqlite_ro(sqlite_file, "PRAGMA quick_check") == [("ok",)]
        digests[cid] = (len(raw_bytes), digest)
    return digests


def cleanup_tempdir(path_obj):
    if not path_obj or not os.path.lexists(path_obj):
        return
    if path_obj.is_symlink() or not path_obj.is_dir():
        return
    try:
        os.chmod(path_obj, 0o700)
    except OSError:
        pass
    for root, dirs, _ in os.walk(path_obj, followlinks=False):
        for d in dirs:
            d_path = os.path.join(root, d)
            if not os.path.islink(d_path) and os.path.isdir(d_path):
                try:
                    os.chmod(d_path, 0o700)
                except OSError:
                    pass
    shutil.rmtree(path_obj, ignore_errors=False)


def verify_domain(binary, domain):
    base = f"/{domain}/api/v3"
    active_children = []
    temp_dirs = []
    backup_dir = None

    try:
        orig_root = Path(tempfile.mkdtemp(prefix=f"monarr-{domain}-orig-")).resolve()
        temp_dirs.append(orig_root)
        os.chmod(orig_root, 0o700)

        orig_home = orig_root / "home"
        orig_tmp = orig_root / "tmp"
        orig_cwd = orig_root / "cwd"
        orig_home.mkdir(mode=0o700)
        orig_tmp.mkdir(mode=0o700)
        orig_cwd.mkdir(mode=0o700)
        orig_env = private_env(orig_tmp, orig_home)

        orig_db = orig_root / "data" / "monarr.db"
        backup_dir = orig_root / "data" / "monarr.db.arr-backups"
        orig_port = free_loopback_port()
        orig_auth = secrets.token_hex(32)
        orig_key = secrets.token_hex(24)
        orig_secrets = [
            orig_auth,
            orig_key,
            str(orig_root),
            str(orig_db),
            str(backup_dir),
        ]

        orig_cfg = write_profile_config(
            orig_root, domain, orig_port, orig_auth, orig_key, orig_db
        )
        proc = boot_monarr(binary, orig_cfg, orig_port, orig_env, orig_cwd, active_children)

        # 1. 401 negatives (missing key and invalid key on both listing and command)
        bad_key = secrets.token_hex(24)
        for method, path, body in (
            ("GET", f"{base}/system/backup", None),
            ("POST", f"{base}/command", json.dumps({"name": "Backup"}).encode("utf-8")),
        ):
            st_no_key, data_no_key, _ = raw_http(orig_port, method, path, body=body)
            assert st_no_key == 401, f"expected 401 without key, got {st_no_key}"
            assert_no_leaks(data_no_key, orig_secrets)

            st_bad_key, data_bad_key, _ = raw_http(
                orig_port,
                method,
                path,
                body=body,
                headers={"X-Api-Key": bad_key, "Content-Type": "application/json"},
            )
            assert st_bad_key == 401, f"expected 401 with bad key, got {st_bad_key}"
            assert_no_leaks(data_bad_key, orig_secrets)

        assert not backup_dir.exists(), "401 requests must not create backup directory"
        print(f"PASS {domain} auth_401_negatives", flush=True)

        # 2. Two successful backups + polling + independent file/SHA256 verification
        cmd_ids = []
        for _ in range(2):
            created, _ = api_json(
                orig_port,
                "POST",
                f"{base}/command",
                orig_key,
                orig_secrets,
                payload={"name": "Backup"},
                expected=(201,),
            )
            cid = created["id"]
            assert isinstance(cid, int) and cid > 0
            assert created.get("name") == "Backup"
            assert created.get("commandName") == "Backup"
            polled = poll_command(
                orig_port, base, cid, orig_key, orig_secrets, ("completed",)
            )
            assert polled["status"] == "completed"
            assert polled["result"] == "successful"
            assert isinstance(polled.get("ended"), str) and polled["ended"]
            cmd_ids.append(cid)

        assert len(set(cmd_ids)) == 2 and cmd_ids[1] > cmd_ids[0]
        cmd1_id, cmd2_id = cmd_ids

        listing_before, listing_before_raw = api_json(
            orig_port,
            "GET",
            f"{base}/system/backup",
            orig_key,
            orig_secrets,
            expected=(200,),
        )
        digests_before = verify_backup_files(backup_dir, domain, listing_before, cmd_ids)
        print(
            f"PASS {domain} two_backups_and_listing count=2 "
            f"size2={digests_before[cmd2_id][0]} sha256_2={digests_before[cmd2_id][1][:16]}...",
            flush=True,
        )

        # 3. 0500 read-only directory: still list 2 identical entries, POST returns 201 failed,
        #    no third file, then 0700 recovers.
        os.chmod(backup_dir, 0o500)
        listing_ro, listing_ro_raw = api_json(
            orig_port,
            "GET",
            f"{base}/system/backup",
            orig_key,
            orig_secrets,
            expected=(200,),
        )
        assert listing_ro_raw == listing_before_raw, "0500 listing must be byte-identical"
        assert listing_ro == listing_before

        ro_created, _ = api_json(
            orig_port,
            "POST",
            f"{base}/command",
            orig_key,
            orig_secrets,
            payload={"name": "Backup"},
            expected=(201,),
        )
        cmd3_id = ro_created["id"]
        assert cmd3_id > cmd2_id
        ro_polled = poll_command(
            orig_port, base, cmd3_id, orig_key, orig_secrets, ("failed",)
        )
        assert ro_polled["status"] == "failed"
        assert ro_polled["result"] == "unsuccessful"
        assert isinstance(ro_polled.get("ended"), str) and ro_polled["ended"]

        dir_entries = sorted(p.name for p in backup_dir.iterdir())
        expected_files = sorted(
            [
                f"{domain}-{cmd1_id}.sqlite3",
                f"{domain}-{cmd1_id}.json",
                f"{domain}-{cmd2_id}.sqlite3",
                f"{domain}-{cmd2_id}.json",
            ]
        )
        assert dir_entries == expected_files, "0500 failed backup must not leave extra files"
        for cid, (_, expected_sha) in digests_before.items():
            assert sha256_file(backup_dir / f"{domain}-{cid}.sqlite3") == expected_sha

        os.chmod(backup_dir, 0o700)
        listing_recovered, _ = api_json(
            orig_port,
            "GET",
            f"{base}/system/backup",
            orig_key,
            orig_secrets,
            expected=(200,),
        )
        assert listing_recovered == listing_before

        rec_created, _ = api_json(
            orig_port,
            "POST",
            f"{base}/command",
            orig_key,
            orig_secrets,
            payload={"name": "Backup"},
            expected=(201,),
        )
        cmd4_id = rec_created["id"]
        assert cmd4_id > cmd3_id
        rec_polled = poll_command(
            orig_port, base, cmd4_id, orig_key, orig_secrets, ("completed",)
        )
        assert rec_polled["status"] == "completed"
        assert rec_polled["result"] == "successful"
        assert isinstance(rec_polled.get("ended"), str) and rec_polled["ended"]

        listing_after_rec, _ = api_json(
            orig_port,
            "GET",
            f"{base}/system/backup",
            orig_key,
            orig_secrets,
            expected=(200,),
        )
        digests_after_rec = verify_backup_files(
            backup_dir, domain, listing_after_rec, [cmd1_id, cmd2_id, cmd4_id]
        )
        assert digests_after_rec[cmd1_id] == digests_before[cmd1_id]
        assert digests_after_rec[cmd2_id] == digests_before[cmd2_id]
        print(f"PASS {domain} readonly_0500_and_0700_recovery", flush=True)

        # 4. Stop cleanly and compare SQLite after stop
        stop_monarr(proc, active_children)
        assert query_sqlite_ro(orig_db, "PRAGMA quick_check") == [("ok",)]

        orig_rows = query_sqlite_ro(
            orig_db,
            "SELECT id, status, result, ended_at FROM arr_commands WHERE domain=? ORDER BY id",
            (domain,),
        )
        assert [(r[0], r[1], r[2]) for r in orig_rows] == [
            (cmd1_id, "completed", "successful"),
            (cmd2_id, "completed", "successful"),
            (cmd3_id, "failed", "unsuccessful"),
            (cmd4_id, "completed", "successful"),
        ]
        assert all(r[3] is not None for r in orig_rows)
        orig_cmd1_ended = orig_rows[0][3]

        second_artifact = backup_dir / f"{domain}-{cmd2_id}.sqlite3"
        assert sha256_file(second_artifact) == digests_before[cmd2_id][1]
        snap_rows = query_sqlite_ro(
            second_artifact,
            "SELECT id, status, result, ended_at FROM arr_commands WHERE domain=? ORDER BY id",
            (domain,),
        )
        assert snap_rows == [
            (cmd1_id, "completed", "successful", orig_cmd1_ended),
            (cmd2_id, "started", None, None),
        ]
        print(f"PASS {domain} sqlite_post_stop_comparison", flush=True)

        # 5. Copy second .sqlite3 artifact to a fresh profile WITH SEPARATE SYNTHETIC CONFIG
        #    and boot twice.
        rest_root = Path(tempfile.mkdtemp(prefix=f"monarr-{domain}-restored-")).resolve()
        temp_dirs.append(rest_root)
        os.chmod(rest_root, 0o700)

        rest_home = rest_root / "home"
        rest_tmp = rest_root / "tmp"
        rest_cwd = rest_root / "cwd"
        rest_data = rest_root / "data"
        rest_home.mkdir(mode=0o700)
        rest_tmp.mkdir(mode=0o700)
        rest_cwd.mkdir(mode=0o700)
        rest_data.mkdir(mode=0o700)
        rest_env = private_env(rest_tmp, rest_home)

        rest_db = rest_data / "monarr.db"
        shutil.copyfile(second_artifact, rest_db)
        os.chmod(rest_db, 0o600)
        assert sha256_file(rest_db) == digests_before[cmd2_id][1]

        rest_port = free_loopback_port()
        rest_auth = secrets.token_hex(32)
        rest_key = secrets.token_hex(24)
        assert rest_key != orig_key and rest_auth != orig_auth
        rest_secrets = [rest_auth, rest_key, orig_key, orig_auth, str(rest_root), str(rest_db)]

        rest_cfg = write_profile_config(
            rest_root, domain, rest_port, rest_auth, rest_key, rest_db
        )

        # Boot 1 on restored DB
        rest_proc = boot_monarr(binary, rest_cfg, rest_port, rest_env, rest_cwd, active_children)

        # Original key must be rejected on the separate synthetic config
        st_orig_key, _, _ = raw_http(
            rest_port, "GET", f"{base}/command", headers={"X-Api-Key": orig_key}
        )
        assert st_orig_key == 401

        boot1_cmd2, _ = api_json(
            rest_port,
            "GET",
            f"{base}/command/{cmd2_id}",
            rest_key,
            rest_secrets,
            expected=(200,),
        )
        assert boot1_cmd2["status"] in ("orphaned", "failed")
        assert boot1_cmd2["result"] == "unsuccessful"
        boot1_ended = boot1_cmd2.get("ended")
        assert isinstance(boot1_ended, str) and boot1_ended

        boot1_cmd1, _ = api_json(
            rest_port,
            "GET",
            f"{base}/command/{cmd1_id}",
            rest_key,
            rest_secrets,
            expected=(200,),
        )
        assert boot1_cmd1["status"] == "completed"
        assert boot1_cmd1["result"] == "successful"
        boot1_cmd1_ended = boot1_cmd1.get("ended")
        assert isinstance(boot1_cmd1_ended, str) and boot1_cmd1_ended

        boot1_list, _ = api_json(
            rest_port, "GET", f"{base}/command", rest_key, rest_secrets, expected=(200,)
        )
        assert [row["id"] for row in boot1_list] == [cmd2_id, cmd1_id]

        st_missing, _, _ = raw_http(
            rest_port,
            "GET",
            f"{base}/command/{cmd3_id}",
            headers={"X-Api-Key": rest_key},
        )
        assert st_missing == 404

        stop_monarr(rest_proc, active_children)

        # Boot 2 on same restored DB
        rest_proc = boot_monarr(binary, rest_cfg, rest_port, rest_env, rest_cwd, active_children)
        boot2_cmd2, _ = api_json(
            rest_port,
            "GET",
            f"{base}/command/{cmd2_id}",
            rest_key,
            rest_secrets,
            expected=(200,),
        )
        assert boot2_cmd2["status"] == boot1_cmd2["status"]
        assert boot2_cmd2["result"] == "unsuccessful"
        assert boot2_cmd2.get("ended") == boot1_ended, "orphaned ended time must be stable"

        boot2_cmd1, _ = api_json(
            rest_port,
            "GET",
            f"{base}/command/{cmd1_id}",
            rest_key,
            rest_secrets,
            expected=(200,),
        )
        assert boot2_cmd1["status"] == "completed"
        assert boot2_cmd1["result"] == "successful"
        assert boot2_cmd1.get("ended") == boot1_cmd1_ended

        boot2_list, _ = api_json(
            rest_port, "GET", f"{base}/command", rest_key, rest_secrets, expected=(200,)
        )
        assert [row["id"] for row in boot2_list] == [cmd2_id, cmd1_id]
        stop_monarr(rest_proc, active_children)

        # Originals still completed and artifact digests untouched
        orig_rows_after = query_sqlite_ro(
            orig_db,
            "SELECT id, status, result, ended_at FROM arr_commands WHERE domain=? ORDER BY id",
            (domain,),
        )
        assert orig_rows_after == orig_rows
        for cid, (_, expected_sha) in digests_after_rec.items():
            assert sha256_file(backup_dir / f"{domain}-{cid}.sqlite3") == expected_sha

        print(
            f"PASS {domain} restored_two_boots scope=database_only_separate_synthetic_config "
            f"interrupted_status={boot2_cmd2['status']}",
            flush=True,
        )
    finally:
        for proc in list(active_children):
            try:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=12)
            except Exception:
                try:
                    proc.kill()
                    proc.wait(timeout=5)
                except Exception:
                    pass
        if (
            backup_dir is not None
            and os.path.lexists(backup_dir)
            and not backup_dir.is_symlink()
            and backup_dir.is_dir()
        ):
            try:
                os.chmod(backup_dir, 0o700)
            except OSError:
                pass
        for tdir in reversed(temp_dirs):
            cleanup_tempdir(tdir)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    binary = validate_environment(args.binary)
    os.umask(0o077)
    for domain in ("sonarr", "radarr"):
        verify_domain(binary, domain)
    print(
        "PASS all_domains scope=database_only_separate_synthetic_config",
        flush=True,
    )
    return 0


def redacted_excepthook(kind, value, tb):
    while tb and tb.tb_next:
        tb = tb.tb_next
    fname = Path(tb.tb_frame.f_code.co_filename).name if tb else ""
    lineno = tb.tb_lineno if tb else 0
    print("FAIL", kind.__name__, fname, "line", lineno, flush=True)


if __name__ == "__main__":
    sys.excepthook = redacted_excepthook
    raise SystemExit(main())
