#!/usr/bin/env python3
"""Offline P17-C database and configuration snapshot/restore verification driver.

Stdlib-only local verification for:
  - monarr -c <config> db snapshot --output <dir> --key-file <file>
  - monarr db restore-snapshot --input <dir> --output <dir> --key-file <file>

Usage:
    python3 scripts/verify_offline_snapshot.py --binary /absolute/path/to/monarr
"""

import argparse
import contextlib
import hashlib
import http.client
import io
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

SQLITE_MAGIC = b"SQLite format 3\x00"
SQLITE_SIDECAR_SUFFIXES = ("-wal", "-shm", "-journal")
EXPECTED_JSON = {
    "ok": True,
    "scope": "database_and_configuration",
    "activated": False,
}


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Verify Monarr offline db snapshot and restore-snapshot CLI commands."
    )
    parser.add_argument(
        "--binary",
        required=True,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--boot-copy",
        action="store_true",
        help=(
            "Opt-in: after offline validation, boot two isolated service starts "
            "against a disposable copy of the recovered profile."
        ),
    )
    parser.add_argument(
        "--rehydrate-copy",
        action="store_true",
        help=(
            "Opt-in (implies --boot-copy): back up synthetic fixture media/staging bytes "
            "before original becomes unavailable, remap paths/stat tokens in another "
            "disposable copy after sha/size checks, and verify two clean starts."
        ),
    )
    args = parser.parse_args(argv)
    if args.rehydrate_copy:
        args.boot_copy = True
    return args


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


def private_env(tmp_dir, home_dir, extra=None):
    env = {
        "PATH": "/usr/bin:/bin",
        "HOME": str(home_dir),
        "TMPDIR": str(tmp_dir),
        "LC_ALL": "C",
    }
    if extra:
        env.update(extra)
    return env


def run_cli(binary, args, env, cwd, stdin_text=None, timeout=30):
    proc = sp.run(
        [binary, *args],
        env=env,
        cwd=str(cwd),
        input=stdin_text,
        text=True,
        capture_output=True,
        timeout=timeout,
        check=False,
    )
    return proc.returncode, proc.stdout, proc.stderr


def assert_no_leaks(text, sensitive_items):
    assert "SQLite format 3" not in text, "CLI output leaked SQLite header"
    for item in sensitive_items:
        if item:
            assert item not in text, "CLI output leaked sensitive value or private path"


def verify_legacy_setup_json_output(
    out,
    err,
    expected_db_path,
    synthetic_credentials,
    sensitive_items,
    label,
    check_not_busy=False,
):
    assert_no_leaks(out + "\n" + err, synthetic_credentials)
    obj = json.loads(out)
    assert isinstance(obj, dict), f"{label} did not emit a JSON object"
    assert obj.get("db_path") == str(expected_db_path), (
        f"{label} emitted unexpected db_path"
    )
    if check_not_busy:
        assert obj.get("busy") == 0, f"{label} reported busy state"
    sanitized_obj = {k: v for k, v in obj.items() if k != "db_path"}
    assert_no_leaks(json.dumps(sanitized_obj) + "\n" + err, sensitive_items)
    return obj


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(128 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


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
        rows = conn.execute(sql, params).fetchall()
    finally:
        conn.close()
    assert_no_sqlite_sidecars(path, context="offline database after read-only query")
    return rows


def quote_ident(name):
    return '"' + name.replace('"', '""') + '"'


def verify_and_dump_sqlite(db_path):
    assert query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
    assert query_sqlite_ro(db_path, "PRAGMA integrity_check") == [("ok",)]
    assert query_sqlite_ro(db_path, "PRAGMA foreign_key_check") == []

    tables = [
        row[0]
        for row in query_sqlite_ro(
            db_path,
            "SELECT name FROM sqlite_master WHERE type='table' "
            "AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
    ]
    assert tables, "database contains no application tables"
    dump = {}
    for table in tables:
        rows = query_sqlite_ro(db_path, f"SELECT * FROM {quote_ident(table)}")
        dump[table] = sorted(rows, key=lambda r: repr(r))
    return dump


def verify_dir_and_files(directory, expected_names):
    assert directory.exists() and directory.is_dir() and not directory.is_symlink()
    assert stat.S_IMODE(directory.stat().st_mode) == 0o700
    entries = sorted(p.name for p in directory.iterdir())
    assert entries == sorted(expected_names), f"unexpected entries: {entries}"
    for name in expected_names:
        fpath = directory / name
        assert fpath.is_file() and not fpath.is_symlink()
        mode = stat.S_IMODE(fpath.stat().st_mode)
        assert (mode & 0o077) == 0, f"permissive mode {oct(mode)} on {name}"


def verify_redacted_success_json(stdout):
    obj = json.loads(stdout)
    assert obj == EXPECTED_JSON, f"unexpected JSON output: {obj!r}"


def assert_path_absent(path_obj, label="path"):
    assert not os.path.lexists(path_obj), f"{label} unexpectedly exists"


def assert_external_media_intact(
    media_path,
    expected_bytes,
    expected_sha,
    snap_dir=None,
    rest_dir=None,
):
    assert media_path.is_file() and not media_path.is_symlink(), (
        "external media file missing or symlinked"
    )
    assert stat.S_IMODE(media_path.stat().st_mode) == 0o600, (
        "external media file permissions altered"
    )
    assert sha256_file(media_path) == expected_sha, (
        "external media file digest altered"
    )
    assert media_path.read_bytes() == expected_bytes, (
        "external media file bytes altered"
    )
    if snap_dir is not None:
        assert not os.path.lexists(snap_dir / media_path.name), (
            "external media file was bundled into snapshot directory"
        )
        assert expected_bytes not in (snap_dir / "monarr.db").read_bytes(), (
            "external media bytes were bundled into snapshot database"
        )
        assert expected_bytes not in (snap_dir / "config.sealed.json").read_bytes(), (
            "external media bytes were bundled into sealed config"
        )
    if rest_dir is not None:
        assert not os.path.lexists(rest_dir / media_path.name), (
            "external media file was implicitly copied into restore directory"
        )


def assert_no_usable_output(out_dir, sentinel_path=None, sentinel_sha=None):
    if out_dir.exists() and not out_dir.is_symlink() and out_dir.is_dir():
        for forbidden in (
            "monarr.db",
            "config.sealed.json",
            "monarr.toml.recovered",
            "monarr.toml",
        ):
            assert not (out_dir / forbidden).exists(), (
                f"failed command created usable artifact {forbidden}"
            )
    if sentinel_path is not None:
        assert sentinel_path.is_file()
        assert sha256_file(sentinel_path) == sentinel_sha


def write_minimal_config(root_dir, db_path, auth_token, marker):
    data_dir = root_dir / "data"
    tv_root = root_dir / "tv"
    movie_root = root_dir / "movies"
    dl_root = root_dir / "downloads"
    staging_dir = root_dir / "staging"
    for folder in (data_dir, tv_root, movie_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    # Sentinel media file to verify external/library roots are excluded from snapshots.
    media_sentinel = tv_root / "library-sentinel.mkv"
    media_sentinel.write_bytes(b"monarr-library-root-excluded")
    os.chmod(media_sentinel, 0o600)

    cfg_path = root_dir / "monarr.toml"
    cfg_text = (
        f"# synthetic-marker: {marker}\n"
        f"[general]\n"
        f'data_dir = "{data_dir}"\n'
        f'db_path = "{db_path}"\n'
        f"shutdown_timeout_secs = 5\n"
        f'log_level = "warn"\n'
        f"lock_runtime_mutations = false\n\n"
        f"[modules]\n"
        f"indexers = false\n"
        f"bt_external = false\n"
        f"usenet = false\n"
        f"media_tv = false\n"
        f"media_movies = false\n"
        f"media_subtitles = false\n"
        f"media_feeds = false\n"
        f"crossseed = false\n"
        f"guardian = false\n"
        f"racer = false\n"
        f"transcode = false\n"
        f"integrity = false\n"
        f"collections = false\n"
        f"policy_sync = false\n"
        f"requests = false\n"
        f"retention = false\n"
        f"notifications = false\n"
        f"live_tv = false\n"
        f"horizon = false\n"
        f"mediaserver = false\n"
        f"plex = false\n"
        f"web = false\n"
        f"mcp = false\n\n"
        f"[globe]\n"
        f"auto_detect_wan_home = false\n\n"
        f"[web]\n"
        f'bind_addr = "127.0.0.1:0"\n'
        f'auth_token = "{auth_token}"\n'
        f"auth_bypass_local_lan = false\n"
        f"enable_mcp_http = false\n\n"
        f"[storage]\n"
        f'download_roots = ["{dl_root}"]\n'
        f'media_roots = ["{tv_root}", "{movie_root}"]\n'
        f'staging_dir = "{staging_dir}"\n\n'
        f"[media]\n"
        f'tv_root = "{tv_root}"\n'
        f'movie_root = "{movie_root}"\n'
        f"auto_import_on_complete = false\n"
        f"tv_automation_enabled = false\n"
        f"movie_automation_enabled = false\n"
    )
    cfg_path.write_bytes(cfg_text.encode("utf-8"))
    os.chmod(cfg_path, 0o600)
    return cfg_path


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


def expect_failure(
    binary,
    args,
    env,
    cwd,
    out_dir,
    sensitive_items,
    sentinel_path=None,
    sentinel_sha=None,
    label="cli command",
):
    rc, out, err = run_cli(binary, args, env, cwd)
    assert rc != 0, f"expected failure for {label}, got rc=0"
    assert_no_leaks(out + "\n" + err, sensitive_items)
    assert_no_usable_output(out_dir, sentinel_path=sentinel_path, sentinel_sha=sentinel_sha)


def format_stat_token(st):
    return (
        f"{st.st_dev}:{st.st_ino}:{st.st_size}:"
        f"{int(st.st_ctime)}:{st.st_ctime_ns % 1_000_000_000}:"
        f"{int(st.st_mtime)}:{st.st_mtime_ns % 1_000_000_000}"
    )


def copy_independent_file(src_path, dst_path, expected_sha=None, expected_size=None):
    assert src_path.is_file() and not src_path.is_symlink(), (
        f"invalid source file for independent copy: {src_path}"
    )
    shutil.copyfile(src_path, dst_path)
    os.chmod(dst_path, 0o600)
    src_st = src_path.stat()
    dst_st = dst_path.stat()
    assert dst_st.st_nlink == 1, "copied file must not be hardlinked"
    assert (dst_st.st_dev, dst_st.st_ino) != (src_st.st_dev, src_st.st_ino), (
        "copied file shares inode with source"
    )
    if expected_size is not None:
        assert dst_st.st_size == expected_size, "copied file size mismatch"
    if expected_sha is not None:
        assert sha256_file(dst_path) == expected_sha, "copied file digest mismatch"
    return dst_path


def seed_pending_cold_restore_fixtures(db_path, tv_root, staging_dir, pending_job_id, now_iso):
    """Manually seed deterministic, non-sensitive pending DB fixtures using the real schema.

    Note: These fixtures are seeded directly into SQLite (without launching daemons or
    network clients) to cover pending/retry jobs, media_files + media_file_revisions,
    transfer claim/clock, paused usenet input, held import_effects, and staged move receipts.
    """
    lib_file = tv_root / "p17c-fixture-episode.mkv"
    lib_bytes = b"monarr-p17c-cold-restore-library-fixture-v1\n"
    lib_file.write_bytes(lib_bytes)
    os.chmod(lib_file, 0o600)
    lib_sha_bytes = hashlib.sha256(lib_bytes).digest()
    lib_sha_hex = lib_sha_bytes.hex()
    lib_stat = lib_file.stat()
    stat_token = format_stat_token(lib_stat)

    staged_source = staging_dir / "p17c-staged-move.mkv"
    staged_bytes = b"monarr-p17c-staged-source-v1\n"
    staged_source.write_bytes(staged_bytes)
    os.chmod(staged_source, 0o600)
    staged_sha_hex = hashlib.sha256(staged_bytes).hexdigest()
    staged_stat = staged_source.stat()

    retry_job_id = "p17c-retry-job-0001"
    catalog_item_id = "p17c-catalog-item-0001"
    media_file_id = "p17c-media-file-0001"
    binding_id = "p17c-transfer-binding-0001"
    transfer_hash = "a" * 40
    usenet_hash = "b" * 40
    usenet_generation = now_iso
    claim_revision = 7
    lease_until_ms = 4102444800000
    policy_digest = hashlib.sha256(b"p17c-offline-policy-digest-v1").digest()
    import_reason = "offline-p17c-uncertain-effect-hold"
    receipt_key = "publication.import.v1.p17c-staged-move-0001"

    pending_detail = json.dumps(
        {"simulated": True, "disconnected": True, "manual_fixture": True, "note": "offline-p17c-pending-job"}
    )
    retry_detail = json.dumps(
        {"simulated": True, "disconnected": True, "manual_fixture": True, "stage": "retry"}
    )
    checkpoint_json = json.dumps(
        {
            "generation": 1,
            "info": {
                "info_hash": usenet_hash,
                "state": "paused",
                "client_state": None,
                "category": None,
                "downloaded_bytes": 0,
            },
            "schedule": {"priority": 0},
            "initial_sab_priority": 0,
            "completed_segments": [],
            "file_states": [
                {
                    "sanitized_name": None,
                    "checks": {},
                    "downloaded_bytes": 0,
                    "completed_segments": 0,
                    "finalized": False,
                }
            ],
        },
        separators=(",", ":"),
    )
    receipt_json = json.dumps(
        {
            "committed": 0,
            "retire": 0,
            "binding": binding_id,
            "file": {
                "id": media_file_id,
                "catalog_item_id": catalog_item_id,
                "source_info_hash": transfer_hash,
            },
            "video": {
                "source": str(staged_source),
                "destination": str(lib_file),
            },
        },
        separators=(",", ":"),
    )

    with contextlib.closing(sqlite3.connect(db_path)) as conn:
        with conn:
            conn.execute(
                "INSERT INTO catalog_items ("
                "id, kind, title, year, external_id, monitored, quality_profile, "
                "root_path, status, metadata_json, created_at, updated_at"
                ") VALUES (?, 'tv', 'P17C Fixture Show', 2026, 'tvdb-900001', 1, 'default', ?, 'continuing', '{}', ?, ?)",
                (catalog_item_id, str(tv_root), now_iso, now_iso),
            )
            conn.execute(
                "INSERT INTO media_files ("
                "id, catalog_item_id, path, size_bytes, dev, ino, quality_label, "
                "score, source_info_hash, imported_at, superseded"
                ") VALUES (?, ?, ?, ?, ?, ?, 'WEBDL-1080p', 100, ?, ?, 0)",
                (
                    media_file_id,
                    catalog_item_id,
                    str(lib_file),
                    lib_stat.st_size,
                    lib_stat.st_dev,
                    lib_stat.st_ino,
                    transfer_hash,
                    now_iso,
                ),
            )
            conn.execute(
                "INSERT INTO media_file_revisions (media_file_id, sha256, stat_token) "
                "VALUES (?, ?, ?)",
                (media_file_id, lib_sha_bytes, stat_token),
            )
            conn.execute(
                "INSERT INTO postprocess_jobs ("
                "id, module_id, catalog_item_id, media_file_id, job_kind, status, "
                "priority, attempts, max_attempts, next_run_at, inode_lock_checked, "
                "dry_run, detail_json, result_json, created_at, updated_at"
                ") VALUES (?, ?, NULL, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    pending_job_id,
                    "postprocess",
                    "verify_offline_snapshot",
                    "pending",
                    50,
                    0,
                    5,
                    now_iso,
                    1,
                    1,
                    pending_detail,
                    "{}",
                    now_iso,
                    now_iso,
                ),
            )
            conn.execute(
                "INSERT INTO postprocess_jobs ("
                "id, module_id, catalog_item_id, media_file_id, job_kind, status, "
                "priority, attempts, max_attempts, next_run_at, last_error, inode_lock_checked, "
                "dry_run, detail_json, result_json, created_at, updated_at"
                ") VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    retry_job_id,
                    "postprocess",
                    catalog_item_id,
                    media_file_id,
                    "verify_offline_snapshot_retry",
                    "retry",
                    60,
                    1,
                    5,
                    now_iso,
                    "offline-p17c-retry-backoff",
                    1,
                    1,
                    retry_detail,
                    "{}",
                    now_iso,
                    now_iso,
                ),
            )
            conn.execute(
                "INSERT INTO transfer_bindings ("
                "id, info_hash, catalog_item_id, node_ids_json, indexer_id, release_title, "
                "grab_score, grab_explanation_json, state, hnr_protected, blocklisted, "
                "blocklist_reason, created_at, updated_at, grab_cf_score, attempt_id"
                ") VALUES (?, ?, ?, '[\"ep-1\"]', 'synth-indexer', 'P17C.Fixture.Release', "
                "100, '{}', 'ready_to_import', 0, 0, NULL, ?, ?, 0, '')",
                (binding_id, transfer_hash, catalog_item_id, now_iso, now_iso),
            )
            conn.execute(
                "UPDATE transfer_claim_clock SET revision = ? WHERE singleton = 1",
                (claim_revision,),
            )
            conn.execute(
                "UPDATE transfer_recovery "
                "SET revision = ?, due_ms = 0, lease_until_ms = ?, failures = 1, "
                "last_outcome = 'ClientUnavailable' "
                "WHERE kind = 'import' AND id = ?",
                (claim_revision, lease_until_ms, binding_id),
            )
            conn.execute(
                "INSERT INTO usenet_jobs ("
                "info_hash, instance_id, checkpoint, generation, manifest, removed, updated_at"
                ") VALUES (?, 'usenet', ?, ?, NULL, 0, ?)",
                (usenet_hash, checkpoint_json, usenet_generation, now_iso),
            )
            conn.execute(
                "INSERT INTO usenet_queue_ids (info_hash, generation, paused_files) "
                "VALUES (?, ?, '[0]')",
                (usenet_hash, usenet_generation),
            )
            conn.execute(
                "INSERT INTO import_effects ("
                "media_file_id, catalog_item_id, kind, revision, imported_at, state, "
                "hardlinked, is_upgrade, season, episode, custom_format_score, "
                "next_attempt, attempts, policy_digest, reason, updated_at"
                ") VALUES (?, ?, 'tv', ?, ?, 'held', 0, 0, 1, 1, 100, 0, 1, ?, ?, 1765497600)",
                (
                    media_file_id,
                    catalog_item_id,
                    lib_sha_bytes,
                    now_iso,
                    policy_digest,
                    import_reason,
                ),
            )
            conn.execute(
                "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?, ?, ?)",
                (receipt_key, receipt_json, now_iso),
            )

    return {
        "lib_file": lib_file,
        "lib_bytes": lib_bytes,
        "lib_sha_bytes": lib_sha_bytes,
        "lib_sha_hex": lib_sha_hex,
        "lib_size": lib_stat.st_size,
        "lib_dev": lib_stat.st_dev,
        "lib_ino": lib_stat.st_ino,
        "stat_token": stat_token,
        "now_iso": now_iso,
        "pending_job_id": pending_job_id,
        "pending_detail": pending_detail,
        "retry_job_id": retry_job_id,
        "retry_detail": retry_detail,
        "catalog_item_id": catalog_item_id,
        "media_file_id": media_file_id,
        "binding_id": binding_id,
        "transfer_hash": transfer_hash,
        "claim_revision": claim_revision,
        "lease_until_ms": lease_until_ms,
        "usenet_hash": usenet_hash,
        "usenet_generation": usenet_generation,
        "checkpoint_json": checkpoint_json,
        "policy_digest": policy_digest,
        "import_reason": import_reason,
        "receipt_key": receipt_key,
        "receipt_json": receipt_json,
        "staged_source": staged_source,
        "staged_bytes": staged_bytes,
        "staged_sha_hex": staged_sha_hex,
        "staged_size": staged_stat.st_size,
    }


def verify_pending_cold_restore_fixtures(db_path, fixtures):
    pending_rows = query_sqlite_ro(
        db_path,
        "SELECT id, module_id, job_kind, status, attempts, dry_run, detail_json "
        "FROM postprocess_jobs WHERE id = ?",
        (fixtures["pending_job_id"],),
    )
    assert pending_rows == [
        (
            fixtures["pending_job_id"],
            "postprocess",
            "verify_offline_snapshot",
            "pending",
            0,
            1,
            fixtures["pending_detail"],
        )
    ], f"pending job missing or altered: {pending_rows!r}"

    retry_rows = query_sqlite_ro(
        db_path,
        "SELECT id, catalog_item_id, media_file_id, job_kind, status, attempts, last_error, dry_run, detail_json "
        "FROM postprocess_jobs WHERE id = ?",
        (fixtures["retry_job_id"],),
    )
    assert retry_rows == [
        (
            fixtures["retry_job_id"],
            fixtures["catalog_item_id"],
            fixtures["media_file_id"],
            "verify_offline_snapshot_retry",
            "retry",
            1,
            "offline-p17c-retry-backoff",
            1,
            fixtures["retry_detail"],
        )
    ], f"retry job missing or altered: {retry_rows!r}"

    media_rows = query_sqlite_ro(
        db_path,
        "SELECT f.id, f.catalog_item_id, f.path, f.size_bytes, f.dev, f.ino, "
        "f.source_info_hash, f.imported_at, f.superseded, r.sha256, r.stat_token "
        "FROM media_files f JOIN media_file_revisions r ON r.media_file_id = f.id "
        "WHERE f.id = ?",
        (fixtures["media_file_id"],),
    )
    assert media_rows == [
        (
            fixtures["media_file_id"],
            fixtures["catalog_item_id"],
            str(fixtures["lib_file"]),
            fixtures["lib_size"],
            fixtures["lib_dev"],
            fixtures["lib_ino"],
            fixtures["transfer_hash"],
            fixtures["now_iso"],
            0,
            fixtures["lib_sha_bytes"],
            fixtures["stat_token"],
        )
    ], f"media_files/revision missing or altered: {media_rows!r}"

    binding_rows = query_sqlite_ro(
        db_path,
        "SELECT id, info_hash, catalog_item_id, state, blocklisted, attempt_id "
        "FROM transfer_bindings WHERE id = ?",
        (fixtures["binding_id"],),
    )
    assert binding_rows == [
        (
            fixtures["binding_id"],
            fixtures["transfer_hash"],
            fixtures["catalog_item_id"],
            "ready_to_import",
            0,
            "",
        )
    ], f"transfer_binding missing or altered: {binding_rows!r}"

    claim_clock_rows = query_sqlite_ro(
        db_path,
        "SELECT singleton, revision FROM transfer_claim_clock",
    )
    assert claim_clock_rows == [(1, fixtures["claim_revision"])], (
        f"transfer_claim_clock altered: {claim_clock_rows!r}"
    )

    recovery_rows = query_sqlite_ro(
        db_path,
        "SELECT kind, id, info_hash, attempt_id, revision, due_ms, lease_until_ms, failures, last_outcome "
        "FROM transfer_recovery WHERE kind = 'import' AND id = ?",
        (fixtures["binding_id"],),
    )
    assert recovery_rows == [
        (
            "import",
            fixtures["binding_id"],
            fixtures["transfer_hash"],
            "",
            fixtures["claim_revision"],
            0,
            fixtures["lease_until_ms"],
            1,
            "ClientUnavailable",
        )
    ], f"transfer_recovery claim missing or altered: {recovery_rows!r}"

    usenet_rows = query_sqlite_ro(
        db_path,
        "SELECT j.info_hash, j.instance_id, j.checkpoint, j.generation, j.removed, "
        "q.first_file_id, q.file_count, q.paused_files "
        "FROM usenet_jobs j JOIN usenet_queue_ids q "
        "ON q.info_hash = j.info_hash AND q.generation = j.generation "
        "WHERE j.info_hash = ?",
        (fixtures["usenet_hash"],),
    )
    assert len(usenet_rows) == 1, f"paused usenet fixture missing: {usenet_rows!r}"
    u_row = usenet_rows[0]
    assert u_row[:5] == (
        fixtures["usenet_hash"],
        "usenet",
        fixtures["checkpoint_json"],
        fixtures["usenet_generation"],
        0,
    ), f"paused usenet job altered: {u_row!r}"
    assert u_row[5] is not None and u_row[5] >= 1, f"invalid usenet first_file_id: {u_row!r}"
    assert u_row[6] == 1 and u_row[7] == "[0]", f"paused usenet file holds altered: {u_row!r}"

    effect_rows = query_sqlite_ro(
        db_path,
        "SELECT media_file_id, catalog_item_id, kind, revision, imported_at, state, "
        "attempts, policy_digest, reason FROM import_effects WHERE media_file_id = ?",
        (fixtures["media_file_id"],),
    )
    assert effect_rows == [
        (
            fixtures["media_file_id"],
            fixtures["catalog_item_id"],
            "tv",
            fixtures["lib_sha_bytes"],
            fixtures["now_iso"],
            "held",
            1,
            fixtures["policy_digest"],
            fixtures["import_reason"],
        )
    ], f"held import_effect missing or altered: {effect_rows!r}"

    receipt_rows = query_sqlite_ro(
        db_path,
        "SELECT key, value_json FROM kv_settings WHERE key = ?",
        (fixtures["receipt_key"],),
    )
    assert receipt_rows == [(fixtures["receipt_key"], fixtures["receipt_json"])], (
        f"staged file move receipt missing or altered: {receipt_rows!r}"
    )


def allocate_loopback_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def probe_loopback_http(port, path, timeout=1.0):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        conn.request("GET", path, headers={"Host": f"127.0.0.1:{port}"})
        resp = conn.getresponse()
        body = resp.read()
        return resp.status, body
    finally:
        conn.close()


def build_disposable_boot_config(
    recovered_cfg_bytes,
    src_dir,
    boot_dir,
    boot_db,
    bind_addr,
):
    """Repoint a recovered synthetic config strictly to disposable 0700 dirs.

    Enables only the loopback Web UI/API module with hardened auth; all dispatch,
    automation, and other modules remain disabled.
    """
    assert bind_addr.startswith("127.0.0.1:"), f"non-loopback bind_addr refused: {bind_addr}"
    boot_data = boot_dir / "data"
    boot_tv = boot_dir / "tv"
    boot_movie = boot_dir / "movies"
    boot_dl = boot_dir / "downloads"
    boot_staging = boot_dir / "staging"

    lines = recovered_cfg_bytes.decode("utf-8").splitlines()
    out_lines = []
    section = None
    replaced = set()

    for line in lines:
        stripped = line.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            section = stripped[1:-1].strip()
            out_lines.append(line)
            continue

        if "=" in line and not stripped.startswith("#"):
            key = line.split("=", 1)[0].strip()
            if section == "general" and key == "data_dir":
                out_lines.append(f'data_dir = "{boot_data}"')
                replaced.add(("general", "data_dir"))
                continue
            if section == "general" and key == "db_path":
                out_lines.append(f'db_path = "{boot_db}"')
                replaced.add(("general", "db_path"))
                continue
            if section == "modules":
                if key == "web":
                    out_lines.append("web = true")
                    replaced.add(("modules", "web"))
                    continue
                assert stripped == f"{key} = false", (
                    f"unexpected enabled module in boot-copy config: {stripped}"
                )
            if section == "globe" and key == "auto_detect_wan_home":
                assert stripped == "auto_detect_wan_home = false"
            if section == "web":
                if key == "bind_addr":
                    out_lines.append(f'bind_addr = "{bind_addr}"')
                    replaced.add(("web", "bind_addr"))
                    continue
                if key == "auth_bypass_local_lan":
                    assert stripped == "auth_bypass_local_lan = false"
                if key == "enable_mcp_http":
                    assert stripped == "enable_mcp_http = false"
            if section == "storage":
                if key == "download_roots":
                    out_lines.append(f'download_roots = ["{boot_dl}"]')
                    replaced.add(("storage", "download_roots"))
                    continue
                if key == "media_roots":
                    out_lines.append(f'media_roots = ["{boot_tv}", "{boot_movie}"]')
                    replaced.add(("storage", "media_roots"))
                    continue
                if key == "staging_dir":
                    out_lines.append(f'staging_dir = "{boot_staging}"')
                    replaced.add(("storage", "staging_dir"))
                    continue
            if section == "media":
                if key == "tv_root":
                    out_lines.append(f'tv_root = "{boot_tv}"')
                    replaced.add(("media", "tv_root"))
                    continue
                if key == "movie_root":
                    out_lines.append(f'movie_root = "{boot_movie}"')
                    replaced.add(("media", "movie_root"))
                    continue
                if key in (
                    "auto_import_on_complete",
                    "tv_automation_enabled",
                    "movie_automation_enabled",
                ):
                    assert stripped == f"{key} = false"

        out_lines.append(line)

    expected_keys = {
        ("general", "data_dir"),
        ("general", "db_path"),
        ("modules", "web"),
        ("web", "bind_addr"),
        ("storage", "download_roots"),
        ("storage", "media_roots"),
        ("storage", "staging_dir"),
        ("media", "tv_root"),
        ("media", "movie_root"),
    }
    assert replaced == expected_keys, f"missing config keys during repoint: {expected_keys - replaced}"

    new_text = "\n".join(out_lines) + "\n"
    assert str(src_dir) not in new_text, "disposable boot config still references original src_dir"
    if sys.version_info >= (3, 11):
        import tomllib

        parsed = tomllib.loads(new_text)
        assert parsed["modules"]["web"] is True
        assert all(
            v is False for k, v in parsed["modules"].items() if k != "web"
        )
        assert parsed["web"]["bind_addr"] == bind_addr
        assert parsed["web"]["auth_bypass_local_lan"] is False
        assert parsed["web"]["enable_mcp_http"] is False
        assert bool(parsed["web"]["auth_token"])
        assert parsed["globe"]["auto_detect_wan_home"] is False
        assert parsed["media"]["auto_import_on_complete"] is False
        assert parsed["media"]["tv_automation_enabled"] is False
        assert parsed["media"]["movie_automation_enabled"] is False
    return new_text.encode("utf-8")


def verify_no_duplicate_boot_fixture_rows(db_path, fixtures):
    expected_counts = (
        ("catalog_items", 1),
        ("media_files", 1),
        ("media_file_revisions", 1),
        ("postprocess_jobs", 2),
        ("transfer_bindings", 1),
        ("transfer_recovery", 1),
        ("usenet_jobs", 1),
        ("usenet_queue_ids", 1),
        ("import_effects", 1),
    )
    for table, expected_count in expected_counts:
        rows = query_sqlite_ro(db_path, f"SELECT COUNT(*) FROM {quote_ident(table)}")
        assert rows == [(expected_count,)], (
            f"unexpected row count in {table}: {rows!r} != {expected_count}"
        )
    receipt_rows = query_sqlite_ro(
        db_path,
        "SELECT COUNT(*) FROM kv_settings WHERE key = ?",
        (fixtures["receipt_key"],),
    )
    assert receipt_rows == [(1,)], (
        f"unexpected staged receipt count in kv_settings: {receipt_rows!r}"
    )


def run_boot_copy_instance(
    binary,
    boot_cfg,
    boot_env,
    boot_cwd,
    port,
    sensitive_credentials,
    startup_timeout=15.0,
    shutdown_timeout=15.0,
):
    started = time.monotonic()
    proc = sp.Popen(
        [binary, "-c", str(boot_cfg), "serve"],
        env=boot_env,
        cwd=str(boot_cwd),
        stdin=sp.DEVNULL,
        stdout=sp.PIPE,
        stderr=sp.PIPE,
        text=True,
    )
    out = ""
    err = ""
    try:
        deadline = time.monotonic() + startup_timeout
        live = False
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                raise AssertionError(
                    f"monarr serve exited prematurely during boot with rc={proc.returncode}"
                )
            try:
                status, body = probe_loopback_http(port, "/livez", timeout=1.0)
                if status == 200 and body == b"ok":
                    live = True
                    break
            except (OSError, http.client.HTTPException):
                pass
            time.sleep(0.1)
        assert live, f"monarr serve /livez did not become ready within {startup_timeout}s"

        unauth_status, _ = probe_loopback_http(port, "/api/v1/status", timeout=2.0)
        assert unauth_status in (401, 403), (
            f"expected hardened auth rejection on /api/v1/status, got {unauth_status}"
        )

        shutdown_start = time.monotonic()
        proc.terminate()
        try:
            out, err = proc.communicate(timeout=shutdown_timeout)
        except sp.TimeoutExpired:
            proc.kill()
            out, err = proc.communicate(timeout=5.0)
            raise AssertionError(
                f"monarr serve exceeded bounded shutdown timeout ({shutdown_timeout}s)"
            )
        shutdown_elapsed = time.monotonic() - shutdown_start
        assert proc.returncode == 0, f"monarr serve exited with rc={proc.returncode}"
        assert shutdown_elapsed <= shutdown_timeout
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                out_rem, err_rem = proc.communicate(timeout=5.0)
                out += out_rem or ""
                err += err_rem or ""
            except sp.TimeoutExpired:
                proc.kill()
                out_rem, err_rem = proc.communicate(timeout=5.0)
                out += out_rem or ""
                err += err_rem or ""
    assert_no_leaks(out + "\n" + err, sensitive_credentials)
    return time.monotonic() - started


def create_disposable_profile_dirs(profile_dir):
    subdirs = {
        "root": profile_dir,
        "home": profile_dir / "home",
        "tmp": profile_dir / "tmp",
        "cwd": profile_dir / "cwd",
        "data": profile_dir / "data",
        "tv": profile_dir / "tv",
        "movies": profile_dir / "movies",
        "downloads": profile_dir / "downloads",
        "staging": profile_dir / "staging",
    }
    for d in subdirs.values():
        d.mkdir(mode=0o700, exist_ok=True)
        os.chmod(d, 0o700)
    return subdirs


def verify_fixture_state_counts(db_path):
    assert query_sqlite_ro(
        db_path, "SELECT COUNT(*) FROM postprocess_jobs WHERE status = 'pending'"
    ) == [(1,)], "unexpected pending job count"
    assert query_sqlite_ro(
        db_path, "SELECT COUNT(*) FROM postprocess_jobs WHERE status = 'retry'"
    ) == [(1,)], "unexpected retry job count"
    assert query_sqlite_ro(
        db_path, "SELECT COUNT(*) FROM usenet_queue_ids WHERE paused_files = '[0]'"
    ) == [(1,)], "unexpected paused usenet count"
    assert query_sqlite_ro(
        db_path, "SELECT COUNT(*) FROM import_effects WHERE state = 'held'"
    ) == [(1,)], "unexpected held import_effects count"


def boot_and_verify_disposable_instance(
    binary,
    boot_cfg,
    boot_env,
    boot_cwd,
    rest_cfg_bytes,
    src_dir,
    profile_dir,
    boot_db,
    orig_vault_rows,
    synthetic_credentials,
    synthetic_secret,
    boot_idx,
    label,
):
    port = allocate_loopback_port()
    cfg_bytes = build_disposable_boot_config(
        rest_cfg_bytes,
        src_dir,
        profile_dir,
        boot_db,
        f"127.0.0.1:{port}",
    )
    if boot_cfg.exists():
        os.chmod(boot_cfg, 0o600)
    boot_cfg.write_bytes(cfg_bytes)
    os.chmod(boot_cfg, 0o400)

    boot_elapsed = run_boot_copy_instance(
        binary,
        boot_cfg,
        boot_env,
        boot_cwd,
        port,
        synthetic_credentials,
    )
    assert_no_sqlite_sidecars(boot_db, context=f"{label} DB after boot {boot_idx}")
    verify_and_dump_sqlite(boot_db)
    boot_vault_rows = query_sqlite_ro(
        boot_db,
        "SELECT key, ciphertext, nonce FROM secrets_vault WHERE key = ?",
        ("btn.api_key",),
    )
    assert boot_vault_rows == orig_vault_rows, (
        f"vault record altered on {label} boot {boot_idx}"
    )
    assert synthetic_secret.encode("utf-8") not in boot_db.read_bytes(), (
        f"plaintext synthetic secret appeared in {label} DB on boot {boot_idx}"
    )
    assert_path_absent(src_dir, f"original profile directory after {label} boot {boot_idx}")
    return boot_elapsed


def verify_boot_copy_two_starts(
    binary,
    root,
    src_dir,
    rest_db,
    rest_cfg,
    key_file,
    fixtures,
    orig_vault_rows,
    synthetic_credentials,
    synthetic_secret,
):
    """Boot two isolated service instances against a disposable copy of the recovered profile.

    Limitation: synthetic media/staging paths in the seeded DB rows still reference the
    unavailable original profile path (denial preserved; original path is not rehydrated).
    """
    dirs = create_disposable_profile_dirs(root / "boot-copy")
    boot_db = dirs["data"] / "monarr.db"
    shutil.copyfile(rest_db, boot_db)
    os.chmod(boot_db, 0o600)
    assert_no_sqlite_sidecars(boot_db, context="disposable boot DB before boot 1")

    rest_cfg_bytes = rest_cfg.read_bytes()
    boot_cfg = dirs["root"] / "monarr.toml"
    boot_env = private_env(
        dirs["tmp"],
        dirs["home"],
        {
            "MONARR_VAULT_KEY_FILE": str(key_file),
            "NO_PROXY": "*",
            "no_proxy": "*",
        },
    )

    total_started = time.monotonic()
    for boot_idx in (1, 2):
        boot_elapsed = boot_and_verify_disposable_instance(
            binary=binary,
            boot_cfg=boot_cfg,
            boot_env=boot_env,
            boot_cwd=dirs["cwd"],
            rest_cfg_bytes=rest_cfg_bytes,
            src_dir=src_dir,
            profile_dir=dirs["root"],
            boot_db=boot_db,
            orig_vault_rows=orig_vault_rows,
            synthetic_credentials=synthetic_credentials,
            synthetic_secret=synthetic_secret,
            boot_idx=boot_idx,
            label="boot-copy",
        )
        verify_pending_cold_restore_fixtures(boot_db, fixtures)
        verify_no_duplicate_boot_fixture_rows(boot_db, fixtures)
        print(
            f"PASS boot_copy_{boot_idx} livez_and_shutdown elapsed_secs={boot_elapsed:.3f}",
            flush=True,
        )

    total_elapsed = time.monotonic() - total_started
    print(
        f"PASS boot_copy_two_starts boots=2 elapsed_secs={total_elapsed:.3f}",
        flush=True,
    )


def rehydrate_disposable_profile(
    rehydrate_db,
    rehydrate_tv,
    rehydrate_lib,
    rehydrate_staged,
    fixtures,
):
    """Remap synthetic catalog root, media path/dev/ino/stat_token, and kv receipt in one tx.

    Checks media/staged sha256 and byte sizes before opening the write transaction, and
    enforces exact row guards on every UPDATE.
    """
    assert rehydrate_lib.is_file() and not rehydrate_lib.is_symlink(), (
        "rehydrated media file missing or symlinked"
    )
    assert rehydrate_staged.is_file() and not rehydrate_staged.is_symlink(), (
        "rehydrated staged file missing or symlinked"
    )

    db_media = query_sqlite_ro(
        rehydrate_db,
        "SELECT f.size_bytes, r.sha256 FROM media_files f "
        "JOIN media_file_revisions r ON r.media_file_id = f.id WHERE f.id = ?",
        (fixtures["media_file_id"],),
    )
    assert db_media == [(fixtures["lib_size"], fixtures["lib_sha_bytes"])], (
        f"unexpected DB media digest/size before rehydrate: {db_media!r}"
    )

    lib_stat = rehydrate_lib.stat()
    assert lib_stat.st_size == fixtures["lib_size"], "rehydrated media size mismatch"
    assert sha256_file(rehydrate_lib) == fixtures["lib_sha_hex"], (
        "rehydrated media sha256 mismatch"
    )

    staged_stat = rehydrate_staged.stat()
    assert staged_stat.st_size == fixtures["staged_size"], "rehydrated staged size mismatch"
    assert sha256_file(rehydrate_staged) == fixtures["staged_sha_hex"], (
        "rehydrated staged sha256 mismatch"
    )

    new_stat_token = format_stat_token(lib_stat)
    receipt_obj = json.loads(fixtures["receipt_json"])
    assert receipt_obj["video"]["source"] == str(fixtures["staged_source"]), (
        "unexpected receipt video.source before rehydrate"
    )
    assert receipt_obj["video"]["destination"] == str(fixtures["lib_file"]), (
        "unexpected receipt video.destination before rehydrate"
    )
    receipt_obj["video"]["source"] = str(rehydrate_staged)
    receipt_obj["video"]["destination"] = str(rehydrate_lib)
    new_receipt_json = json.dumps(receipt_obj, separators=(",", ":"))
    old_tv_root = str(fixtures["lib_file"].parent)

    with contextlib.closing(sqlite3.connect(rehydrate_db, isolation_level=None)) as conn:
        conn.execute("BEGIN IMMEDIATE")
        try:
            cur = conn.execute(
                "UPDATE catalog_items SET root_path = ? WHERE id = ? AND root_path = ?",
                (str(rehydrate_tv), fixtures["catalog_item_id"], old_tv_root),
            )
            assert cur.rowcount == 1, f"catalog_items row guard failed: {cur.rowcount}"

            cur = conn.execute(
                "UPDATE media_files SET path = ?, dev = ?, ino = ? "
                "WHERE id = ? AND catalog_item_id = ? AND path = ? AND size_bytes = ? "
                "AND dev = ? AND ino = ?",
                (
                    str(rehydrate_lib),
                    lib_stat.st_dev,
                    lib_stat.st_ino,
                    fixtures["media_file_id"],
                    fixtures["catalog_item_id"],
                    str(fixtures["lib_file"]),
                    fixtures["lib_size"],
                    fixtures["lib_dev"],
                    fixtures["lib_ino"],
                ),
            )
            assert cur.rowcount == 1, f"media_files row guard failed: {cur.rowcount}"

            cur = conn.execute(
                "UPDATE media_file_revisions SET stat_token = ? "
                "WHERE media_file_id = ? AND sha256 = ? AND stat_token = ?",
                (
                    new_stat_token,
                    fixtures["media_file_id"],
                    fixtures["lib_sha_bytes"],
                    fixtures["stat_token"],
                ),
            )
            assert cur.rowcount == 1, (
                f"media_file_revisions row guard failed: {cur.rowcount}"
            )

            cur = conn.execute(
                "UPDATE kv_settings SET value_json = ? WHERE key = ? AND value_json = ?",
                (new_receipt_json, fixtures["receipt_key"], fixtures["receipt_json"]),
            )
            assert cur.rowcount == 1, f"kv_settings receipt row guard failed: {cur.rowcount}"

            conn.execute("COMMIT")
        except Exception:
            conn.execute("ROLLBACK")
            raise

    assert_no_sqlite_sidecars(rehydrate_db, context="rehydrated DB after remap transaction")
    rehydrated_fixtures = dict(fixtures)
    rehydrated_fixtures.update(
        {
            "lib_file": rehydrate_lib,
            "lib_dev": lib_stat.st_dev,
            "lib_ino": lib_stat.st_ino,
            "stat_token": new_stat_token,
            "staged_source": rehydrate_staged,
            "receipt_json": new_receipt_json,
        }
    )
    return rehydrated_fixtures


def verify_rehydrate_copy_two_starts(
    binary,
    root,
    src_dir,
    rest_db,
    rest_cfg,
    key_file,
    fixtures,
    backup_lib,
    backup_staged,
    orig_vault_rows,
    synthetic_credentials,
    synthetic_secret,
):
    """Rehydrate synthetic fixture bytes into another disposable copy and boot twice.

    Limitation: synthetic offline fixture remap only; not a production media restore.
    """
    # 1. Separate negative disposable trial: sha/size mismatch must prevent any DB update.
    neg_dirs = create_disposable_profile_dirs(root / "rehydrate-negative")
    neg_db = neg_dirs["data"] / "monarr.db"
    shutil.copyfile(rest_db, neg_db)
    os.chmod(neg_db, 0o600)
    neg_db_sha_before = sha256_file(neg_db)
    neg_db_dump_before = verify_and_dump_sqlite(neg_db)
    neg_lib = copy_independent_file(
        backup_lib,
        neg_dirs["tv"] / fixtures["lib_file"].name,
    )
    neg_lib.write_bytes(b"tampered-" + fixtures["lib_bytes"])
    os.chmod(neg_lib, 0o600)
    neg_staged = copy_independent_file(
        backup_staged,
        neg_dirs["staging"] / fixtures["staged_source"].name,
        expected_sha=fixtures["staged_sha_hex"],
        expected_size=fixtures["staged_size"],
    )
    mismatch_rejected = False
    try:
        rehydrate_disposable_profile(
            rehydrate_db=neg_db,
            rehydrate_tv=neg_dirs["tv"],
            rehydrate_lib=neg_lib,
            rehydrate_staged=neg_staged,
            fixtures=fixtures,
        )
    except AssertionError:
        mismatch_rejected = True
    assert mismatch_rejected, "rehydrate_disposable_profile allowed sha/size mismatch"
    assert sha256_file(neg_db) == neg_db_sha_before, (
        "failed rehydrate mismatch modified disposable DB"
    )
    assert verify_and_dump_sqlite(neg_db) == neg_db_dump_before, (
        "failed rehydrate mismatch altered disposable DB rows"
    )
    print("PASS rehydrate_copy_mismatch_rejected", flush=True)

    # 2. Positive rehydrate disposable copy + two clean boots with disabled dispatch.
    total_started = time.monotonic()
    dirs = create_disposable_profile_dirs(root / "rehydrate-copy")
    rehydrate_db = dirs["data"] / "monarr.db"
    shutil.copyfile(rest_db, rehydrate_db)
    os.chmod(rehydrate_db, 0o600)
    assert_no_sqlite_sidecars(rehydrate_db, context="rehydrate disposable DB before remap")

    rehydrate_lib = copy_independent_file(
        backup_lib,
        dirs["tv"] / fixtures["lib_file"].name,
        expected_sha=fixtures["lib_sha_hex"],
        expected_size=fixtures["lib_size"],
    )
    rehydrate_staged = copy_independent_file(
        backup_staged,
        dirs["staging"] / fixtures["staged_source"].name,
        expected_sha=fixtures["staged_sha_hex"],
        expected_size=fixtures["staged_size"],
    )

    rehydrated_fixtures = rehydrate_disposable_profile(
        rehydrate_db=rehydrate_db,
        rehydrate_tv=dirs["tv"],
        rehydrate_lib=rehydrate_lib,
        rehydrate_staged=rehydrate_staged,
        fixtures=fixtures,
    )

    rest_cfg_bytes = rest_cfg.read_bytes()
    boot_cfg = dirs["root"] / "monarr.toml"
    boot_env = private_env(
        dirs["tmp"],
        dirs["home"],
        {
            "MONARR_VAULT_KEY_FILE": str(key_file),
            "NO_PROXY": "*",
            "no_proxy": "*",
        },
    )

    for boot_idx in (1, 2):
        boot_elapsed = boot_and_verify_disposable_instance(
            binary=binary,
            boot_cfg=boot_cfg,
            boot_env=boot_env,
            boot_cwd=dirs["cwd"],
            rest_cfg_bytes=rest_cfg_bytes,
            src_dir=src_dir,
            profile_dir=dirs["root"],
            boot_db=rehydrate_db,
            orig_vault_rows=orig_vault_rows,
            synthetic_credentials=synthetic_credentials,
            synthetic_secret=synthetic_secret,
            boot_idx=boot_idx,
            label="rehydrate-copy",
        )
        assert query_sqlite_ro(
            rehydrate_db,
            "SELECT root_path FROM catalog_items WHERE id = ?",
            (rehydrated_fixtures["catalog_item_id"],),
        ) == [(str(dirs["tv"]),)], "remapped catalog_items.root_path altered"
        verify_pending_cold_restore_fixtures(rehydrate_db, rehydrated_fixtures)
        verify_no_duplicate_boot_fixture_rows(rehydrate_db, rehydrated_fixtures)
        verify_fixture_state_counts(rehydrate_db)
        assert_external_media_intact(
            rehydrate_lib,
            fixtures["lib_bytes"],
            fixtures["lib_sha_hex"],
        )
        lib_st = rehydrate_lib.stat()
        assert (lib_st.st_dev, lib_st.st_ino) == (
            rehydrated_fixtures["lib_dev"],
            rehydrated_fixtures["lib_ino"],
        ), "rehydrated media identity altered across boot"
        assert_external_media_intact(
            rehydrate_staged,
            fixtures["staged_bytes"],
            fixtures["staged_sha_hex"],
        )
        print(
            f"PASS rehydrate_copy_{boot_idx} livez_and_shutdown elapsed_secs={boot_elapsed:.3f}",
            flush=True,
        )

    total_elapsed = time.monotonic() - total_started
    print(
        f"PASS rehydrate_copy_two_starts boots=2 recovery_duration_secs={total_elapsed:.3f} "
        "bytes_lost=0 limitation=synthetic_offline_fixture_remap_not_production_restore",
        flush=True,
    )


def verify_offline_snapshot(binary, boot_copy=False, rehydrate_copy=False):
    if rehydrate_copy:
        boot_copy = True
    root = Path(tempfile.mkdtemp(prefix="monarr-p17c-snapshot-")).resolve()
    try:
        os.chmod(root, 0o700)
        home_dir = root / "home"
        tmp_dir = root / "tmp"
        work_cwd = root / "cwd"
        src_dir = root / "src"
        keys_dir = root / "keys"
        external_media_dir = root / "external-media"
        for d in (home_dir, tmp_dir, work_cwd, src_dir, keys_dir, external_media_dir):
            d.mkdir(mode=0o700)
            os.chmod(d, 0o700)

        env = private_env(tmp_dir, home_dir)

        orig_db = src_dir / "data" / "monarr.db"
        synthetic_marker = f"p17c-marker-{secrets.token_hex(12)}"
        synthetic_auth = secrets.token_hex(24)
        synthetic_secret = f"btn-synth-{secrets.token_hex(16)}"
        pending_job_id = f"p17c-pending-job-{secrets.token_hex(8)}"
        pending_job_now = "2026-12-12T00:00:00Z"
        pending_job_detail = json.dumps(
            {"simulated": True, "disconnected": True, "note": "offline-p17c-pending-job"}
        )

        external_media_file = external_media_dir / "user-owned-media.mkv"
        external_media_bytes = b"monarr-user-owned-external-media-" + secrets.token_bytes(32)
        external_media_file.write_bytes(external_media_bytes)
        os.chmod(external_media_file, 0o600)
        external_media_sha = sha256_file(external_media_file)

        key_hex = secrets.token_hex(32)
        wrong_key_hex = secrets.token_hex(32)
        assert key_hex != wrong_key_hex

        key_file = keys_dir / "vault.key"
        key_file.write_text(f"{key_hex}\n", encoding="utf-8")
        os.chmod(key_file, 0o600)

        wrong_key_file = keys_dir / "wrong.key"
        wrong_key_file.write_text(f"{wrong_key_hex}\n", encoding="utf-8")
        os.chmod(wrong_key_file, 0o400)

        orig_cfg = write_minimal_config(src_dir, orig_db, synthetic_auth, synthetic_marker)
        orig_cfg_bytes = orig_cfg.read_bytes()
        orig_cfg_sha = sha256_file(orig_cfg)

        synthetic_credentials = [
            synthetic_marker,
            synthetic_auth,
            synthetic_secret,
            key_hex,
            wrong_key_hex,
        ]
        sensitive_items = [
            *synthetic_credentials,
            pending_job_id,
            str(root),
            str(src_dir),
            str(orig_cfg),
            str(orig_db),
            str(key_file),
            str(wrong_key_file),
            str(external_media_dir),
            str(external_media_file),
        ]

        # 1. Create actual DB via `db check`.
        rc, out, err = run_cli(binary, ["-c", str(orig_cfg), "db", "check"], env, work_cwd)
        assert rc == 0, f"db check failed with rc={rc}"
        check_obj = verify_legacy_setup_json_output(
            out,
            err,
            orig_db,
            synthetic_credentials,
            sensitive_items,
            label="db check",
        )
        assert check_obj.get("ok") is True
        assert orig_db.is_file()
        assert orig_db.read_bytes()[:16] == SQLITE_MAGIC

        # 2. Seed encrypted synthetic value via `secrets set` and verify it is stored encrypted.
        seed_env = private_env(tmp_dir, home_dir, {"MONARR_VAULT_KEY_FILE": str(key_file)})
        rc_sec, out_sec, err_sec = run_cli(
            binary,
            ["-c", str(orig_cfg), "secrets", "set", "btn.api_key", "--from-stdin"],
            seed_env,
            work_cwd,
            stdin_text=f"{synthetic_secret}\n",
        )
        assert rc_sec == 0, f"secrets set failed with rc={rc_sec}"
        assert_no_leaks(out_sec + "\n" + err_sec, synthetic_credentials)
        assert synthetic_secret.encode("utf-8") not in orig_db.read_bytes(), (
            "source database contains plaintext synthetic secret"
        )

        # 2b. Manually seed deterministic non-sensitive pending DB fixtures using the real schema
        # (no daemon launch or network activity): pending/retry jobs, media_files + digest revision,
        # transfer claim/clock, paused usenet input, held import_effects, and staged move receipt.
        fixtures = seed_pending_cold_restore_fixtures(
            orig_db,
            src_dir / "tv",
            src_dir / "staging",
            pending_job_id,
            pending_job_now,
        )

        # Checkpoint WAL so source DB is clean before read-only snapshot checks.
        rc_cp, out_cp, err_cp = run_cli(binary, ["-c", str(orig_cfg), "db", "checkpoint"], env, work_cwd)
        assert rc_cp == 0, f"db checkpoint failed with rc={rc_cp}"
        verify_legacy_setup_json_output(
            out_cp,
            err_cp,
            orig_db,
            synthetic_credentials,
            sensitive_items,
            label="db checkpoint",
            check_not_busy=True,
        )
        assert_no_sqlite_sidecars(orig_db, context="source database after checkpoint")

        # Make source config and key file strictly read-only (0400) before snapshot.
        os.chmod(orig_cfg, 0o400)
        os.chmod(key_file, 0o400)
        orig_db_sha = sha256_file(orig_db)
        orig_db_dump = verify_and_dump_sqlite(orig_db)
        orig_vault_rows = query_sqlite_ro(
            orig_db,
            "SELECT key, ciphertext, nonce FROM secrets_vault WHERE key = ?",
            ("btn.api_key",),
        )
        assert len(orig_vault_rows) == 1, "synthetic vault entry missing before snapshot"
        assert len(orig_vault_rows[0][1]) > 0 and len(orig_vault_rows[0][2]) > 0, (
            "synthetic vault entry has empty ciphertext or nonce"
        )
        verify_pending_cold_restore_fixtures(orig_db, fixtures)
        assert_external_media_intact(
            fixtures["lib_file"],
            fixtures["lib_bytes"],
            fixtures["lib_sha_hex"],
        )
        assert_no_sqlite_sidecars(orig_db, context="source database after read-only inspection")
        assert sha256_file(orig_db) == orig_db_sha, (
            "read-only inspection modified source database digest"
        )
        print("PASS setup_db_and_readonly_sources", flush=True)

        backup_lib = None
        backup_staged = None
        if rehydrate_copy:
            rehydrate_backup_dir = root / "rehydrate-backup"
            rehydrate_backup_dir.mkdir(mode=0o700)
            os.chmod(rehydrate_backup_dir, 0o700)
            backup_lib = copy_independent_file(
                fixtures["lib_file"],
                rehydrate_backup_dir / fixtures["lib_file"].name,
                expected_sha=fixtures["lib_sha_hex"],
                expected_size=fixtures["lib_size"],
            )
            backup_staged = copy_independent_file(
                fixtures["staged_source"],
                rehydrate_backup_dir / fixtures["staged_source"].name,
                expected_sha=fixtures["staged_sha_hex"],
                expected_size=fixtures["staged_size"],
            )

        # 3. Happy path: `monarr -c <cfg> db snapshot --output <dir> --key-file <file>`
        snap_dir = root / "snapshot-out"
        rc_snap, out_snap, err_snap = run_cli(
            binary,
            ["-c", str(orig_cfg), "db", "snapshot", "--output", str(snap_dir), "--key-file", str(key_file)],
            env,
            work_cwd,
        )
        assert rc_snap == 0, f"db snapshot failed with rc={rc_snap}"
        assert_no_leaks(out_snap + "\n" + err_snap, sensitive_items)
        verify_redacted_success_json(out_snap)

        verify_dir_and_files(snap_dir, ["monarr.db", "config.sealed.json"])
        snap_db = snap_dir / "monarr.db"
        snap_sealed = snap_dir / "config.sealed.json"
        snap_db_sha = sha256_file(snap_db)
        snap_sealed_sha = sha256_file(snap_sealed)

        sealed_bytes = snap_sealed.read_bytes()
        sealed_obj = json.loads(sealed_bytes.decode("utf-8"))
        assert isinstance(sealed_obj, dict)
        assert synthetic_marker.encode("utf-8") not in sealed_bytes
        assert synthetic_auth.encode("utf-8") not in sealed_bytes
        assert key_hex.encode("utf-8") not in sealed_bytes
        assert synthetic_secret.encode("utf-8") not in sealed_bytes

        snap_db_dump = verify_and_dump_sqlite(snap_db)
        assert snap_db_dump == orig_db_dump, "snapshot DB rows differ from source DB"
        assert synthetic_secret.encode("utf-8") not in snap_db.read_bytes()
        assert b"monarr-library-root-excluded" not in snap_db.read_bytes()
        assert b"monarr-library-root-excluded" not in sealed_bytes
        assert_external_media_intact(
            external_media_file,
            external_media_bytes,
            external_media_sha,
            snap_dir=snap_dir,
        )
        assert_external_media_intact(
            fixtures["lib_file"],
            fixtures["lib_bytes"],
            fixtures["lib_sha_hex"],
            snap_dir=snap_dir,
        )

        # Verify source bytes, digest, sidecar absence, and read-only permissions remain intact.
        assert_no_sqlite_sidecars(orig_db, context="source database after snapshot")
        assert sha256_file(orig_db) == orig_db_sha, "snapshot modified source database digest"
        assert orig_cfg.read_bytes() == orig_cfg_bytes
        assert sha256_file(orig_cfg) == orig_cfg_sha
        assert stat.S_IMODE(orig_cfg.stat().st_mode) == 0o400
        assert stat.S_IMODE(key_file.stat().st_mode) == 0o400
        print("PASS snapshot_create", flush=True)

        # 4. Source-side negative cases while original profile is at its source path.
        neg_root = root / "negatives"
        neg_root.mkdir(mode=0o700)

        # 4a. Independent valid wrong key (snapshot creation with populated vault)
        expect_failure(
            binary,
            ["-c", str(orig_cfg), "db", "snapshot", "--output", str(neg_root / "wrong-key-snap-out"), "--key-file", str(wrong_key_file)],
            env,
            work_cwd,
            neg_root / "wrong-key-snap-out",
            sensitive_items,
            label="snapshot wrong-key",
        )

        # 4b. Absent key (snapshot)
        absent_key = keys_dir / "missing.key"
        expect_failure(
            binary,
            ["-c", str(orig_cfg), "db", "snapshot", "--output", str(neg_root / "absent-key-snap"), "--key-file", str(absent_key)],
            env,
            work_cwd,
            neg_root / "absent-key-snap",
            sensitive_items,
            label="snapshot absent-key",
        )

        # 4c. Symlinks (snapshot key-file, snapshot output dir)
        sym_key = neg_root / "sym.key"
        os.symlink(key_file, sym_key)
        expect_failure(
            binary,
            ["-c", str(orig_cfg), "db", "snapshot", "--output", str(neg_root / "sym-key-snap"), "--key-file", str(sym_key)],
            env,
            work_cwd,
            neg_root / "sym-key-snap",
            sensitive_items,
            label="snapshot symlink-key",
        )

        sym_out_target = neg_root / "sym-out-target"
        sym_out_target.mkdir(mode=0o700)
        sym_out = neg_root / "sym-out"
        os.symlink(sym_out_target, sym_out)
        expect_failure(
            binary,
            ["-c", str(orig_cfg), "db", "snapshot", "--output", str(sym_out), "--key-file", str(key_file)],
            env,
            work_cwd,
            sym_out_target,
            sensitive_items,
            label="snapshot symlink-output",
        )

        # 4d. Existing destination (snapshot)
        existing_snap_out = neg_root / "existing-snap-out"
        existing_snap_out.mkdir(mode=0o700)
        snap_sentinel = existing_snap_out / "keep.txt"
        snap_sentinel.write_text("existing-snap", encoding="utf-8")
        snap_sentinel_sha = sha256_file(snap_sentinel)
        expect_failure(
            binary,
            ["-c", str(orig_cfg), "db", "snapshot", "--output", str(existing_snap_out), "--key-file", str(key_file)],
            env,
            work_cwd,
            existing_snap_out,
            sensitive_items,
            sentinel_path=snap_sentinel,
            sentinel_sha=snap_sentinel_sha,
            label="snapshot existing-destination",
        )

        # 4e. Malformed profile (snapshot)
        bad_cfg = neg_root / "malformed.toml"
        bad_cfg.write_text("[general\nnot = [valid\n", encoding="utf-8")
        os.chmod(bad_cfg, 0o600)
        expect_failure(
            binary,
            ["-c", str(bad_cfg), "db", "snapshot", "--output", str(neg_root / "malformed-out"), "--key-file", str(key_file)],
            env,
            work_cwd,
            neg_root / "malformed-out",
            sensitive_items,
            label="snapshot malformed-config",
        )

        # 4f. Missing source DB (snapshot)
        missing_db_root = neg_root / "missing-db-src"
        missing_db_root.mkdir(mode=0o700)
        missing_db_path = missing_db_root / "data" / "nonexistent.db"
        missing_db_cfg = write_minimal_config(
            missing_db_root, missing_db_path, secrets.token_hex(16), "missing-db"
        )
        expect_failure(
            binary,
            ["-c", str(missing_db_cfg), "db", "snapshot", "--output", str(neg_root / "missing-db-snap-out"), "--key-file", str(key_file)],
            env,
            work_cwd,
            neg_root / "missing-db-snap-out",
            sensitive_items,
            label="snapshot missing-source-db",
        )
        assert not missing_db_path.exists(), "snapshot must not create a missing source DB"

        # 4g. Independent copy of source DB with live WAL sidecar (must refuse with zero source mutation)
        wal_src_root = neg_root / "wal-src"
        wal_src_root.mkdir(mode=0o700)
        wal_db = wal_src_root / "data" / "monarr.db"
        wal_auth = secrets.token_hex(16)
        wal_marker = f"p17c-wal-{secrets.token_hex(8)}"
        wal_cfg = write_minimal_config(wal_src_root, wal_db, wal_auth, wal_marker)
        shutil.copyfile(orig_db, wal_db)
        os.chmod(wal_db, 0o600)
        wal_sidecar = Path(f"{wal_db}-wal")
        wal_sidecar.write_bytes(b"synthetic-uncheckpointed-wal-sidecar")
        os.chmod(wal_sidecar, 0o600)

        wal_db_sha = sha256_file(wal_db)
        wal_sidecar_sha = sha256_file(wal_sidecar)
        wal_cfg_sha = sha256_file(wal_cfg)
        wal_sensitive = [*sensitive_items, wal_auth, wal_marker, str(wal_src_root), str(wal_cfg), str(wal_db)]

        expect_failure(
            binary,
            ["-c", str(wal_cfg), "db", "snapshot", "--output", str(neg_root / "wal-src-snap-out"), "--key-file", str(key_file)],
            env,
            work_cwd,
            neg_root / "wal-src-snap-out",
            wal_sensitive,
            label="snapshot source-with-wal",
        )
        assert wal_db.is_file() and not wal_db.is_symlink()
        assert wal_sidecar.is_file() and not wal_sidecar.is_symlink()
        assert sha256_file(wal_db) == wal_db_sha, "source DB with WAL was mutated on rejected snapshot"
        assert sha256_file(wal_sidecar) == wal_sidecar_sha, "WAL sidecar was mutated on rejected snapshot"
        assert sha256_file(wal_cfg) == wal_cfg_sha, "source config was mutated on rejected snapshot"
        assert sorted(p.name for p in (wal_src_root / "data").iterdir()) == [
            "monarr.db",
            "monarr.db-wal",
        ], "rejected WAL snapshot created or removed files in source data dir"

        # 5. Make stopped original profile unavailable via atomic move inside private temp dir before restore.
        unavailable_dir = root / "unavailable"
        unavailable_dir.mkdir(mode=0o700)
        os.chmod(unavailable_dir, 0o700)
        moved_src_dir = unavailable_dir / "src"
        os.replace(src_dir, moved_src_dir)
        moved_orig_db = moved_src_dir / "data" / "monarr.db"
        moved_orig_cfg = moved_src_dir / "monarr.toml"
        moved_lib_file = moved_src_dir / "tv" / fixtures["lib_file"].name
        assert moved_orig_db.is_file() and moved_orig_cfg.is_file()
        assert_path_absent(src_dir, "original profile directory")
        assert_path_absent(orig_cfg, "original config path")
        assert_path_absent(orig_db, "original database path")
        assert_external_media_intact(
            external_media_file,
            external_media_bytes,
            external_media_sha,
            snap_dir=snap_dir,
        )
        assert_external_media_intact(
            moved_lib_file,
            fixtures["lib_bytes"],
            fixtures["lib_sha_hex"],
            snap_dir=snap_dir,
        )
        print("PASS original_profile_unavailable_atomic_move", flush=True)

        # 6. Happy path: `monarr db restore-snapshot --input <dir> --output <dir> --key-file <file>`
        # while the stored original profile path remains absent.
        rest_dir = root / "restore-out"
        rc_rest, out_rest, err_rest = run_cli(
            binary,
            ["db", "restore-snapshot", "--input", str(snap_dir), "--output", str(rest_dir), "--key-file", str(key_file)],
            env,
            work_cwd,
        )
        assert rc_rest == 0, f"db restore-snapshot failed with rc={rc_rest}"
        assert_no_leaks(out_rest + "\n" + err_rest, sensitive_items)
        verify_redacted_success_json(out_rest)

        verify_dir_and_files(rest_dir, ["monarr.db", "monarr.toml.recovered"])
        rest_db = rest_dir / "monarr.db"
        rest_cfg = rest_dir / "monarr.toml.recovered"
        assert rest_cfg.read_bytes() == orig_cfg_bytes, "restored config bytes differ from original"
        assert synthetic_marker.encode("utf-8") in rest_cfg.read_bytes()
        assert synthetic_auth.encode("utf-8") in rest_cfg.read_bytes()
        assert not (rest_dir / "monarr.toml").exists(), "restore must not write active monarr.toml"
        assert not (work_cwd / "monarr.toml").exists()
        assert not (home_dir / "monarr.toml").exists()
        assert_path_absent(src_dir, "original profile directory after restore")
        assert_path_absent(orig_cfg, "original config path after restore")
        assert_path_absent(orig_db, "original database path after restore")

        rest_db_dump = verify_and_dump_sqlite(rest_db)
        assert rest_db_dump == orig_db_dump, "restored DB rows differ from source DB"
        verify_pending_cold_restore_fixtures(rest_db, fixtures)
        rest_vault_rows = query_sqlite_ro(
            rest_db,
            "SELECT key, ciphertext, nonce FROM secrets_vault WHERE key = ?",
            ("btn.api_key",),
        )
        assert rest_vault_rows == orig_vault_rows, (
            "restored DB missing or altered sealed vault record"
        )
        assert synthetic_secret.encode("utf-8") not in rest_db.read_bytes(), (
            "restored database contains plaintext synthetic secret"
        )
        assert_external_media_intact(
            external_media_file,
            external_media_bytes,
            external_media_sha,
            snap_dir=snap_dir,
            rest_dir=rest_dir,
        )
        assert_external_media_intact(
            moved_lib_file,
            fixtures["lib_bytes"],
            fixtures["lib_sha_hex"],
            snap_dir=snap_dir,
            rest_dir=rest_dir,
        )
        assert list(work_cwd.iterdir()) == [], "isolated cwd must remain empty"
        print("PASS snapshot_restore_unactivated_exact_bytes", flush=True)

        # 6b. Duplicate restore into the already-populated restore directory must refuse cleanly.
        rest_db_sha = sha256_file(rest_db)
        rest_cfg_sha = sha256_file(rest_cfg)
        rc_dup, out_dup, err_dup = run_cli(
            binary,
            ["db", "restore-snapshot", "--input", str(snap_dir), "--output", str(rest_dir), "--key-file", str(key_file)],
            env,
            work_cwd,
        )
        assert rc_dup != 0, "expected failure for duplicate restore-snapshot into existing output"
        assert_no_leaks(out_dup + "\n" + err_dup, sensitive_items)
        verify_dir_and_files(rest_dir, ["monarr.db", "monarr.toml.recovered"])
        assert sha256_file(rest_db) == rest_db_sha, "duplicate restore modified restored DB"
        assert sha256_file(rest_cfg) == rest_cfg_sha, "duplicate restore modified restored config"
        assert_path_absent(src_dir, "original profile directory after duplicate restore")
        assert_path_absent(orig_cfg, "original config path after duplicate restore")
        assert_path_absent(orig_db, "original database path after duplicate restore")
        print("PASS duplicate_restore_refused", flush=True)

        # 7. Restore-side negative cases while stored original path remains absent.
        # 7a. Independent valid wrong key (restore)
        expect_failure(
            binary,
            ["db", "restore-snapshot", "--input", str(snap_dir), "--output", str(neg_root / "wrong-key-out"), "--key-file", str(wrong_key_file)],
            env,
            work_cwd,
            neg_root / "wrong-key-out",
            sensitive_items,
            label="restore-snapshot wrong-key",
        )

        # 7b. Absent key (restore)
        expect_failure(
            binary,
            ["db", "restore-snapshot", "--input", str(snap_dir), "--output", str(neg_root / "absent-key-rest"), "--key-file", str(absent_key)],
            env,
            work_cwd,
            neg_root / "absent-key-rest",
            sensitive_items,
            label="restore-snapshot absent-key",
        )

        # 7c. Swapped files in snapshot input
        swapped_dir = neg_root / "swapped-in"
        swapped_dir.mkdir(mode=0o700)
        shutil.copyfile(snap_sealed, swapped_dir / "monarr.db")
        shutil.copyfile(snap_db, swapped_dir / "config.sealed.json")
        expect_failure(
            binary,
            ["db", "restore-snapshot", "--input", str(swapped_dir), "--output", str(neg_root / "swapped-out"), "--key-file", str(key_file)],
            env,
            work_cwd,
            neg_root / "swapped-out",
            sensitive_items,
            label="restore-snapshot swapped-files",
        )

        # 7d. Corrupt config.sealed.json
        corrupt_cfg_dir = neg_root / "corrupt-cfg-in"
        corrupt_cfg_dir.mkdir(mode=0o700)
        shutil.copyfile(snap_db, corrupt_cfg_dir / "monarr.db")
        corrupt_bytes = bytearray(sealed_bytes)
        corrupt_bytes[len(corrupt_bytes) // 2] ^= 0xFF
        (corrupt_cfg_dir / "config.sealed.json").write_bytes(bytes(corrupt_bytes))
        expect_failure(
            binary,
            ["db", "restore-snapshot", "--input", str(corrupt_cfg_dir), "--output", str(neg_root / "corrupt-cfg-out"), "--key-file", str(key_file)],
            env,
            work_cwd,
            neg_root / "corrupt-cfg-out",
            sensitive_items,
            label="restore-snapshot corrupt-sealed-config",
        )

        # 7e. Corrupt monarr.db in snapshot input
        corrupt_db_dir = neg_root / "corrupt-db-in"
        corrupt_db_dir.mkdir(mode=0o700)
        shutil.copyfile(snap_sealed, corrupt_db_dir / "config.sealed.json")
        (corrupt_db_dir / "monarr.db").write_bytes(b"NOT_A_VALID_SQLITE_DATABASE_FILE")
        expect_failure(
            binary,
            ["db", "restore-snapshot", "--input", str(corrupt_db_dir), "--output", str(neg_root / "corrupt-db-out"), "--key-file", str(key_file)],
            env,
            work_cwd,
            neg_root / "corrupt-db-out",
            sensitive_items,
            label="restore-snapshot corrupt-db",
        )

        # 7f. Symlinks (restore key-file, output dir, input file)
        expect_failure(
            binary,
            ["db", "restore-snapshot", "--input", str(snap_dir), "--output", str(neg_root / "sym-key-rest"), "--key-file", str(sym_key)],
            env,
            work_cwd,
            neg_root / "sym-key-rest",
            sensitive_items,
            label="restore-snapshot symlink-key",
        )
        expect_failure(
            binary,
            ["db", "restore-snapshot", "--input", str(snap_dir), "--output", str(sym_out), "--key-file", str(key_file)],
            env,
            work_cwd,
            sym_out_target,
            sensitive_items,
            label="restore-snapshot symlink-output",
        )

        sym_in_file_dir = neg_root / "sym-in-file-dir"
        sym_in_file_dir.mkdir(mode=0o700)
        os.symlink(snap_db, sym_in_file_dir / "monarr.db")
        shutil.copyfile(snap_sealed, sym_in_file_dir / "config.sealed.json")
        expect_failure(
            binary,
            ["db", "restore-snapshot", "--input", str(sym_in_file_dir), "--output", str(neg_root / "sym-in-file-out"), "--key-file", str(key_file)],
            env,
            work_cwd,
            neg_root / "sym-in-file-out",
            sensitive_items,
            label="restore-snapshot symlink-input-file",
        )

        # 7g. Existing destination (restore)
        existing_rest_out = neg_root / "existing-rest-out"
        existing_rest_out.mkdir(mode=0o700)
        rest_sentinel = existing_rest_out / "keep.txt"
        rest_sentinel.write_text("existing-rest", encoding="utf-8")
        rest_sentinel_sha = sha256_file(rest_sentinel)
        expect_failure(
            binary,
            ["db", "restore-snapshot", "--input", str(snap_dir), "--output", str(existing_rest_out), "--key-file", str(key_file)],
            env,
            work_cwd,
            existing_rest_out,
            sensitive_items,
            sentinel_path=rest_sentinel,
            sentinel_sha=rest_sentinel_sha,
            label="restore-snapshot existing-destination",
        )

        # 7h. Missing DB in restore input
        missing_in_dir = neg_root / "missing-db-in"
        missing_in_dir.mkdir(mode=0o700)
        shutil.copyfile(snap_sealed, missing_in_dir / "config.sealed.json")
        expect_failure(
            binary,
            ["db", "restore-snapshot", "--input", str(missing_in_dir), "--output", str(neg_root / "missing-db-rest-out"), "--key-file", str(key_file)],
            env,
            work_cwd,
            neg_root / "missing-db-rest-out",
            sensitive_items,
            label="restore-snapshot missing-db",
        )

        # 7i. Snapshot bundle with extra file / WAL sidecar on restore-snapshot
        extra_bundle_dir = neg_root / "extra-bundle-in"
        extra_bundle_dir.mkdir(mode=0o700)
        shutil.copyfile(snap_db, extra_bundle_dir / "monarr.db")
        shutil.copyfile(snap_sealed, extra_bundle_dir / "config.sealed.json")
        (extra_bundle_dir / "monarr.db-wal").write_bytes(b"unexpected-wal")
        expect_failure(
            binary,
            ["db", "restore-snapshot", "--input", str(extra_bundle_dir), "--output", str(neg_root / "extra-bundle-out"), "--key-file", str(key_file)],
            env,
            work_cwd,
            neg_root / "extra-bundle-out",
            sensitive_items,
            label="restore-snapshot extra-bundle-file",
        )
        print("PASS negative_cases", flush=True)

        # 8. Final integrity & immutability check on absent original path, moved profile, snapshot bundle, and external media.
        assert_path_absent(src_dir, "original profile directory at final check")
        assert_path_absent(orig_cfg, "original config path at final check")
        assert_path_absent(orig_db, "original database path at final check")
        assert_no_sqlite_sidecars(moved_orig_db, context="moved source database at final check")
        assert sha256_file(moved_orig_db) == orig_db_sha, "moved source database digest changed"
        assert moved_orig_cfg.read_bytes() == orig_cfg_bytes
        assert sha256_file(moved_orig_cfg) == orig_cfg_sha
        assert stat.S_IMODE(moved_orig_cfg.stat().st_mode) == 0o400
        assert stat.S_IMODE(key_file.stat().st_mode) == 0o400
        assert verify_and_dump_sqlite(moved_orig_db) == orig_db_dump
        assert sha256_file(snap_db) == snap_db_sha
        assert sha256_file(snap_sealed) == snap_sealed_sha
        assert_external_media_intact(
            external_media_file,
            external_media_bytes,
            external_media_sha,
            snap_dir=snap_dir,
            rest_dir=rest_dir,
        )
        assert_external_media_intact(
            moved_lib_file,
            fixtures["lib_bytes"],
            fixtures["lib_sha_hex"],
            snap_dir=snap_dir,
            rest_dir=rest_dir,
        )
        assert sha256_file(snap_sealed) == snap_sealed_sha
        print(
            "PASS all scope=database_and_configuration activated=false",
            flush=True,
        )
        if boot_copy:
            verify_boot_copy_two_starts(
                binary=binary,
                root=root,
                src_dir=src_dir,
                rest_db=rest_db,
                rest_cfg=rest_cfg,
                key_file=key_file,
                fixtures=fixtures,
                orig_vault_rows=orig_vault_rows,
                synthetic_credentials=synthetic_credentials,
                synthetic_secret=synthetic_secret,
            )
            # Re-verify unactivated rest_dir, absent original profile, and external media after boot-copy.
            verify_dir_and_files(rest_dir, ["monarr.db", "monarr.toml.recovered"])
            assert sha256_file(rest_db) == rest_db_sha, "boot-copy modified unactivated rest_db"
            assert sha256_file(rest_cfg) == rest_cfg_sha, "boot-copy modified unactivated rest_cfg"
            assert rest_cfg.read_bytes() == orig_cfg_bytes
            assert_path_absent(src_dir, "original profile directory after boot-copy")
            assert_path_absent(orig_cfg, "original config path after boot-copy")
            assert_path_absent(orig_db, "original database path after boot-copy")
            assert_no_sqlite_sidecars(moved_orig_db, context="moved source database after boot-copy")
            assert sha256_file(moved_orig_db) == orig_db_sha
            assert sha256_file(moved_orig_cfg) == orig_cfg_sha
            assert_external_media_intact(
                external_media_file,
                external_media_bytes,
                external_media_sha,
                snap_dir=snap_dir,
                rest_dir=rest_dir,
            )
            assert_external_media_intact(
                moved_lib_file,
                fixtures["lib_bytes"],
                fixtures["lib_sha_hex"],
                snap_dir=snap_dir,
                rest_dir=rest_dir,
            )
        if rehydrate_copy:
            verify_rehydrate_copy_two_starts(
                binary=binary,
                root=root,
                src_dir=src_dir,
                rest_db=rest_db,
                rest_cfg=rest_cfg,
                key_file=key_file,
                fixtures=fixtures,
                backup_lib=backup_lib,
                backup_staged=backup_staged,
                orig_vault_rows=orig_vault_rows,
                synthetic_credentials=synthetic_credentials,
                synthetic_secret=synthetic_secret,
            )
            # Re-verify unactivated rest_dir, absent original profile, backups, and external media.
            verify_dir_and_files(rest_dir, ["monarr.db", "monarr.toml.recovered"])
            assert sha256_file(rest_db) == rest_db_sha, "rehydrate-copy modified unactivated rest_db"
            assert sha256_file(rest_cfg) == rest_cfg_sha, "rehydrate-copy modified unactivated rest_cfg"
            assert rest_cfg.read_bytes() == orig_cfg_bytes
            assert_path_absent(src_dir, "original profile directory after rehydrate-copy")
            assert_path_absent(orig_cfg, "original config path after rehydrate-copy")
            assert_path_absent(orig_db, "original database path after rehydrate-copy")
            assert_no_sqlite_sidecars(moved_orig_db, context="moved source database after rehydrate-copy")
            assert sha256_file(moved_orig_db) == orig_db_sha
            assert sha256_file(moved_orig_cfg) == orig_cfg_sha
            assert sha256_file(backup_lib) == fixtures["lib_sha_hex"]
            assert sha256_file(backup_staged) == fixtures["staged_sha_hex"]
            assert_external_media_intact(
                external_media_file,
                external_media_bytes,
                external_media_sha,
                snap_dir=snap_dir,
                rest_dir=rest_dir,
            )
            assert_external_media_intact(
                moved_lib_file,
                fixtures["lib_bytes"],
                fixtures["lib_sha_hex"],
                snap_dir=snap_dir,
                rest_dir=rest_dir,
            )
        return 0
    finally:
        cleanup_tempdir(root)


def verify_setup_and_redaction_regressions():
    expected_db = "/tmp/synth-root/data/monarr.db"
    creds = ["synth-secret-value"]
    sensitive = [*creds, "/tmp/synth-root", expected_db]

    ok_cp = json.dumps({"db_path": expected_db, "busy": 0, "log_frames": 0, "checkpointed_frames": 0})
    parsed = verify_legacy_setup_json_output(
        ok_cp, "", expected_db, creds, sensitive, label="regression checkpoint", check_not_busy=True
    )
    assert parsed["db_path"] == expected_db

    for bad_out, bad_err, check_busy in (
        (json.dumps({"db_path": "/tmp/synth-root/other.db", "busy": 0}), "", True),
        (json.dumps({"db_path": expected_db, "busy": 1}), "", True),
        (json.dumps({"db_path": expected_db, "extra": "synth-secret-value"}), "", False),
        (json.dumps({"db_path": expected_db, "extra": "/tmp/synth-root/cfg"}), "", False),
        (json.dumps({"db_path": expected_db}), "/tmp/synth-root/cfg", False),
    ):
        failed = False
        try:
            verify_legacy_setup_json_output(
                bad_out, bad_err, expected_db, creds, sensitive, label="regression", check_not_busy=check_busy
            )
        except AssertionError:
            failed = True
        assert failed, "regression check unexpectedly passed"

    def trigger_leak():
        assert_no_leaks("leaked-user-secret", ["leaked-user-secret"])

    buf = io.StringIO()
    try:
        trigger_leak()
    except AssertionError as exc:
        with contextlib.redirect_stdout(buf):
            redacted_excepthook(type(exc), exc, exc.__traceback__)
    hook_out = buf.getvalue().strip()
    assert "assert_no_leaks" in hook_out
    assert "parent trigger_leak line " in hook_out
    assert "leaked-user-secret" not in hook_out
    assert "CLI output leaked" not in hook_out


def verify_unavailable_profile_and_media_regressions():
    reg_root = Path(tempfile.mkdtemp(prefix="monarr-p17c-reg-")).resolve()
    try:
        os.chmod(reg_root, 0o700)
        src_dir = reg_root / "src"
        unavail_dir = reg_root / "unavailable"
        snap_dir = reg_root / "snap"
        rest_dir = reg_root / "rest"
        ext_dir = reg_root / "external-media"
        for d in (src_dir, unavail_dir, snap_dir, rest_dir, ext_dir):
            d.mkdir(mode=0o700)
            os.chmod(d, 0o700)

        ext_bytes = b"synthetic-external-media-regression"
        ext_file = ext_dir / "user-owned.mkv"
        ext_file.write_bytes(ext_bytes)
        os.chmod(ext_file, 0o600)
        ext_sha = sha256_file(ext_file)

        (snap_dir / "monarr.db").write_bytes(b"placeholder-db")
        (snap_dir / "config.sealed.json").write_bytes(b"{}")

        moved_src = unavail_dir / "src"
        present_failed = False
        try:
            assert_path_absent(src_dir, "regression source")
        except AssertionError:
            present_failed = True
        assert present_failed, "assert_path_absent unexpectedly passed on existing path"

        os.replace(src_dir, moved_src)
        assert_path_absent(src_dir, "regression source after atomic move")
        assert_external_media_intact(ext_file, ext_bytes, ext_sha, snap_dir=snap_dir, rest_dir=rest_dir)

        bundled_file = snap_dir / ext_file.name
        bundled_file.write_bytes(ext_bytes)
        bundle_failed = False
        try:
            assert_external_media_intact(ext_file, ext_bytes, ext_sha, snap_dir=snap_dir)
        except AssertionError:
            bundle_failed = True
        assert bundle_failed, "assert_external_media_intact unexpectedly allowed bundled file"
        bundled_file.unlink()

        copied_rest = rest_dir / ext_file.name
        copied_rest.write_bytes(ext_bytes)
        copy_failed = False
        try:
            assert_external_media_intact(ext_file, ext_bytes, ext_sha, rest_dir=rest_dir)
        except AssertionError:
            copy_failed = True
        assert copy_failed, "assert_external_media_intact unexpectedly allowed copied file in restore"
        copied_rest.unlink()

        (snap_dir / "monarr.db").write_bytes(ext_bytes)
        bytes_failed = False
        try:
            assert_external_media_intact(ext_file, ext_bytes, ext_sha, snap_dir=snap_dir)
        except AssertionError:
            bytes_failed = True
        assert bytes_failed, "assert_external_media_intact unexpectedly allowed media bytes in snapshot db"
    finally:
        cleanup_tempdir(reg_root)


def verify_cold_restore_fixture_regressions():
    """Isolated self-test for pending cold-restore fixture seeding and tamper detection."""
    reg_root = Path(tempfile.mkdtemp(prefix="monarr-p17c-fixture-reg-")).resolve()
    try:
        os.chmod(reg_root, 0o700)
        tv_root = reg_root / "tv"
        staging_dir = reg_root / "staging"
        tv_root.mkdir(mode=0o700)
        staging_dir.mkdir(mode=0o700)
        db_path = reg_root / "reg.db"

        with contextlib.closing(sqlite3.connect(db_path)) as conn:
            with conn:
                conn.executescript(
                    """
                    CREATE TABLE catalog_items (
                        id TEXT PRIMARY KEY, kind TEXT NOT NULL, title TEXT NOT NULL,
                        year INTEGER, external_id TEXT, monitored INTEGER NOT NULL DEFAULT 1,
                        quality_profile TEXT NOT NULL DEFAULT 'default', root_path TEXT NOT NULL,
                        status TEXT NOT NULL DEFAULT 'wanted', metadata_json TEXT NOT NULL DEFAULT '{}',
                        created_at TEXT NOT NULL, updated_at TEXT NOT NULL
                    );
                    CREATE TABLE media_files (
                        id TEXT PRIMARY KEY, catalog_item_id TEXT NOT NULL, path TEXT NOT NULL UNIQUE,
                        size_bytes INTEGER NOT NULL, dev INTEGER NOT NULL DEFAULT 0,
                        ino INTEGER NOT NULL DEFAULT 0, quality_label TEXT NOT NULL DEFAULT '',
                        score INTEGER NOT NULL DEFAULT 0, source_info_hash TEXT,
                        imported_at TEXT NOT NULL, superseded INTEGER NOT NULL DEFAULT 0
                    );
                    CREATE TABLE media_file_revisions (
                        media_file_id TEXT PRIMARY KEY NOT NULL,
                        sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
                        stat_token TEXT NOT NULL
                    );
                    CREATE TABLE postprocess_jobs (
                        id TEXT PRIMARY KEY, module_id TEXT NOT NULL, catalog_item_id TEXT,
                        media_file_id TEXT, job_kind TEXT NOT NULL, status TEXT NOT NULL,
                        priority INTEGER NOT NULL DEFAULT 50, attempts INTEGER NOT NULL DEFAULT 0,
                        max_attempts INTEGER NOT NULL DEFAULT 5, next_run_at TEXT NOT NULL,
                        last_error TEXT, inode_lock_checked INTEGER NOT NULL DEFAULT 1,
                        dry_run INTEGER NOT NULL DEFAULT 1, detail_json TEXT NOT NULL DEFAULT '{}',
                        result_json TEXT NOT NULL DEFAULT '{}', created_at TEXT NOT NULL,
                        updated_at TEXT NOT NULL
                    );
                    CREATE TABLE transfer_bindings (
                        id TEXT PRIMARY KEY, info_hash TEXT NOT NULL, catalog_item_id TEXT NOT NULL,
                        node_ids_json TEXT NOT NULL DEFAULT '[]', indexer_id TEXT,
                        release_title TEXT NOT NULL, grab_score INTEGER,
                        grab_explanation_json TEXT NOT NULL DEFAULT '{}',
                        state TEXT NOT NULL DEFAULT 'snatched', hnr_protected INTEGER NOT NULL DEFAULT 0,
                        blocklisted INTEGER NOT NULL DEFAULT 0, blocklist_reason TEXT,
                        created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                        grab_cf_score INTEGER NOT NULL DEFAULT 0, attempt_id TEXT NOT NULL DEFAULT ''
                    );
                    CREATE TABLE transfer_recovery (
                        kind TEXT NOT NULL, id TEXT NOT NULL, info_hash TEXT NOT NULL,
                        attempt_id TEXT NOT NULL DEFAULT '', revision INTEGER NOT NULL DEFAULT 0,
                        due_ms INTEGER NOT NULL DEFAULT 0, lease_until_ms INTEGER NOT NULL DEFAULT 0,
                        failures INTEGER NOT NULL DEFAULT 0, last_outcome TEXT,
                        created_at TEXT NOT NULL, PRIMARY KEY(kind, id)
                    );
                    CREATE TRIGGER transfer_import_pending AFTER INSERT ON transfer_bindings
                    WHEN NEW.blocklisted = 0 AND NEW.state IN ('snatched', 'downloading', 'ready_to_import')
                    BEGIN
                        INSERT INTO transfer_recovery(kind, id, info_hash, attempt_id, created_at)
                        VALUES ('import', NEW.id, NEW.info_hash, NEW.attempt_id, NEW.created_at);
                    END;
                    CREATE TABLE transfer_claim_clock (
                        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                        revision INTEGER NOT NULL
                    );
                    INSERT INTO transfer_claim_clock(singleton, revision) VALUES (1, 0);
                    CREATE TABLE usenet_jobs (
                        info_hash TEXT PRIMARY KEY, instance_id TEXT NOT NULL,
                        checkpoint TEXT, generation TEXT, manifest TEXT,
                        removed INTEGER NOT NULL DEFAULT 0, updated_at TEXT NOT NULL
                    );
                    CREATE TABLE usenet_queue_ids (
                        id INTEGER PRIMARY KEY AUTOINCREMENT, info_hash TEXT NOT NULL UNIQUE,
                        generation TEXT NOT NULL, first_file_id INTEGER,
                        file_count INTEGER NOT NULL DEFAULT 0, paused_files TEXT
                    );
                    CREATE TABLE usenet_file_sequence (
                        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                        next_id INTEGER NOT NULL
                    );
                    INSERT INTO usenet_file_sequence(singleton, next_id) VALUES (1, 1);
                    CREATE TRIGGER usenet_reserve_file_ids AFTER INSERT ON usenet_queue_ids
                    BEGIN
                        UPDATE usenet_queue_ids SET
                            first_file_id = (SELECT next_id FROM usenet_file_sequence WHERE singleton = 1),
                            file_count = coalesce((
                                SELECT json_array_length(checkpoint, '$.file_states') FROM usenet_jobs
                                WHERE info_hash = NEW.info_hash AND generation = NEW.generation
                            ), 0)
                        WHERE id = NEW.id;
                        UPDATE usenet_file_sequence SET next_id = next_id + (
                            SELECT file_count FROM usenet_queue_ids WHERE id = NEW.id
                        ) WHERE singleton = 1;
                    END;
                    CREATE TABLE import_effects (
                        media_file_id TEXT NOT NULL PRIMARY KEY, catalog_item_id TEXT NOT NULL,
                        kind TEXT NOT NULL, revision BLOB NOT NULL CHECK (length(revision) = 32),
                        imported_at TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'reserved',
                        hardlinked INTEGER NOT NULL DEFAULT 0, is_upgrade INTEGER NOT NULL DEFAULT 0,
                        season INTEGER, episode INTEGER, custom_format_score INTEGER,
                        next_attempt INTEGER NOT NULL DEFAULT 0, attempts INTEGER NOT NULL DEFAULT 0,
                        policy_digest BLOB, reason TEXT, updated_at INTEGER NOT NULL DEFAULT 0
                    );
                    CREATE TABLE kv_settings (
                        key TEXT PRIMARY KEY, value_json TEXT NOT NULL, updated_at TEXT NOT NULL
                    );
                    """
                )

        fixtures = seed_pending_cold_restore_fixtures(
            db_path, tv_root, staging_dir, "p17c-reg-pending-job", "2026-12-12T00:00:00Z"
        )
        verify_pending_cold_restore_fixtures(db_path, fixtures)

        for sql, params in (
            ("UPDATE transfer_claim_clock SET revision = 0 WHERE singleton = 1", ()),
            ("UPDATE usenet_queue_ids SET paused_files = '[]' WHERE info_hash = ?", (fixtures["usenet_hash"],)),
            ("UPDATE import_effects SET state = 'done' WHERE media_file_id = ?", (fixtures["media_file_id"],)),
            ("DELETE FROM kv_settings WHERE key = ?", (fixtures["receipt_key"],)),
            ("UPDATE media_file_revisions SET sha256 = zeroblob(32) WHERE media_file_id = ?", (fixtures["media_file_id"],)),
        ):
            tamper_db = reg_root / "tamper.db"
            shutil.copyfile(db_path, tamper_db)
            with contextlib.closing(sqlite3.connect(tamper_db)) as conn:
                with conn:
                    conn.execute(sql, params)
            tamper_failed = False
            try:
                verify_pending_cold_restore_fixtures(tamper_db, fixtures)
            except AssertionError:
                tamper_failed = True
            assert tamper_failed, f"verify_pending_cold_restore_fixtures missed tamper: {sql}"
    finally:
        cleanup_tempdir(reg_root)


def create_p17c_fixture_schema(db_path):
    with contextlib.closing(sqlite3.connect(db_path)) as conn:
        with conn:
            conn.executescript(
                """
                CREATE TABLE catalog_items (
                    id TEXT PRIMARY KEY, kind TEXT NOT NULL, title TEXT NOT NULL,
                    year INTEGER, external_id TEXT, monitored INTEGER NOT NULL DEFAULT 1,
                    quality_profile TEXT NOT NULL DEFAULT 'default', root_path TEXT NOT NULL,
                    status TEXT NOT NULL DEFAULT 'wanted', metadata_json TEXT NOT NULL DEFAULT '{}',
                    created_at TEXT NOT NULL, updated_at TEXT NOT NULL
                );
                CREATE TABLE media_files (
                    id TEXT PRIMARY KEY, catalog_item_id TEXT NOT NULL, path TEXT NOT NULL UNIQUE,
                    size_bytes INTEGER NOT NULL, dev INTEGER NOT NULL DEFAULT 0,
                    ino INTEGER NOT NULL DEFAULT 0, quality_label TEXT NOT NULL DEFAULT '',
                    score INTEGER NOT NULL DEFAULT 0, source_info_hash TEXT,
                    imported_at TEXT NOT NULL, superseded INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE media_file_revisions (
                    media_file_id TEXT PRIMARY KEY NOT NULL,
                    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
                    stat_token TEXT NOT NULL
                );
                CREATE TABLE postprocess_jobs (
                    id TEXT PRIMARY KEY, module_id TEXT NOT NULL, catalog_item_id TEXT,
                    media_file_id TEXT, job_kind TEXT NOT NULL, status TEXT NOT NULL,
                    priority INTEGER NOT NULL DEFAULT 50, attempts INTEGER NOT NULL DEFAULT 0,
                    max_attempts INTEGER NOT NULL DEFAULT 5, next_run_at TEXT NOT NULL,
                    last_error TEXT, inode_lock_checked INTEGER NOT NULL DEFAULT 1,
                    dry_run INTEGER NOT NULL DEFAULT 1, detail_json TEXT NOT NULL DEFAULT '{}',
                    result_json TEXT NOT NULL DEFAULT '{}', created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                CREATE TABLE transfer_bindings (
                    id TEXT PRIMARY KEY, info_hash TEXT NOT NULL, catalog_item_id TEXT NOT NULL,
                    node_ids_json TEXT NOT NULL DEFAULT '[]', indexer_id TEXT,
                    release_title TEXT NOT NULL, grab_score INTEGER,
                    grab_explanation_json TEXT NOT NULL DEFAULT '{}',
                    state TEXT NOT NULL DEFAULT 'snatched', hnr_protected INTEGER NOT NULL DEFAULT 0,
                    blocklisted INTEGER NOT NULL DEFAULT 0, blocklist_reason TEXT,
                    created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                    grab_cf_score INTEGER NOT NULL DEFAULT 0, attempt_id TEXT NOT NULL DEFAULT ''
                );
                CREATE TABLE transfer_recovery (
                    kind TEXT NOT NULL, id TEXT NOT NULL, info_hash TEXT NOT NULL,
                    attempt_id TEXT NOT NULL DEFAULT '', revision INTEGER NOT NULL DEFAULT 0,
                    due_ms INTEGER NOT NULL DEFAULT 0, lease_until_ms INTEGER NOT NULL DEFAULT 0,
                    failures INTEGER NOT NULL DEFAULT 0, last_outcome TEXT,
                    created_at TEXT NOT NULL, PRIMARY KEY(kind, id)
                );
                CREATE TRIGGER transfer_import_pending AFTER INSERT ON transfer_bindings
                WHEN NEW.blocklisted = 0 AND NEW.state IN ('snatched', 'downloading', 'ready_to_import')
                BEGIN
                    INSERT INTO transfer_recovery(kind, id, info_hash, attempt_id, created_at)
                    VALUES ('import', NEW.id, NEW.info_hash, NEW.attempt_id, NEW.created_at);
                END;
                CREATE TABLE transfer_claim_clock (
                    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                    revision INTEGER NOT NULL
                );
                INSERT INTO transfer_claim_clock(singleton, revision) VALUES (1, 0);
                CREATE TABLE usenet_jobs (
                    info_hash TEXT PRIMARY KEY, instance_id TEXT NOT NULL,
                    checkpoint TEXT, generation TEXT, manifest TEXT,
                    removed INTEGER NOT NULL DEFAULT 0, updated_at TEXT NOT NULL
                );
                CREATE TABLE usenet_queue_ids (
                    id INTEGER PRIMARY KEY AUTOINCREMENT, info_hash TEXT NOT NULL UNIQUE,
                    generation TEXT NOT NULL, first_file_id INTEGER,
                    file_count INTEGER NOT NULL DEFAULT 0, paused_files TEXT
                );
                CREATE TABLE usenet_file_sequence (
                    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                    next_id INTEGER NOT NULL
                );
                INSERT INTO usenet_file_sequence(singleton, next_id) VALUES (1, 1);
                CREATE TRIGGER usenet_reserve_file_ids AFTER INSERT ON usenet_queue_ids
                BEGIN
                    UPDATE usenet_queue_ids SET
                        first_file_id = (SELECT next_id FROM usenet_file_sequence WHERE singleton = 1),
                        file_count = coalesce((
                            SELECT json_array_length(checkpoint, '$.file_states') FROM usenet_jobs
                            WHERE info_hash = NEW.info_hash AND generation = NEW.generation
                        ), 0)
                    WHERE id = NEW.id;
                    UPDATE usenet_file_sequence SET next_id = next_id + (
                        SELECT file_count FROM usenet_queue_ids WHERE id = NEW.id
                    ) WHERE singleton = 1;
                END;
                CREATE TABLE import_effects (
                    media_file_id TEXT NOT NULL PRIMARY KEY, catalog_item_id TEXT NOT NULL,
                    kind TEXT NOT NULL, revision BLOB NOT NULL CHECK (length(revision) = 32),
                    imported_at TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'reserved',
                    hardlinked INTEGER NOT NULL DEFAULT 0, is_upgrade INTEGER NOT NULL DEFAULT 0,
                    season INTEGER, episode INTEGER, custom_format_score INTEGER,
                    next_attempt INTEGER NOT NULL DEFAULT 0, attempts INTEGER NOT NULL DEFAULT 0,
                    policy_digest BLOB, reason TEXT, updated_at INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE kv_settings (
                    key TEXT PRIMARY KEY, value_json TEXT NOT NULL, updated_at TEXT NOT NULL
                );
                """
            )


def verify_boot_copy_config_and_count_regressions():
    """Isolated self-test for --boot-copy CLI opt-in, config repointing, and duplicate checks."""
    default_args = parse_args(["--binary", "/bin/true"])
    assert default_args.boot_copy is False
    opt_in_args = parse_args(["--binary", "/bin/true", "--boot-copy"])
    assert opt_in_args.boot_copy is True

    reg_root = Path(tempfile.mkdtemp(prefix="monarr-p17c-boot-reg-")).resolve()
    try:
        os.chmod(reg_root, 0o700)
        src_dir = reg_root / "src"
        boot_dir = reg_root / "boot-copy"
        src_dir.mkdir(mode=0o700)
        boot_dir.mkdir(mode=0o700)
        orig_cfg = write_minimal_config(
            src_dir, src_dir / "data" / "monarr.db", "synth-auth-token", "synth-marker"
        )
        boot_db = boot_dir / "data" / "monarr.db"
        repointed = build_disposable_boot_config(
            orig_cfg.read_bytes(),
            src_dir,
            boot_dir,
            boot_db,
            "127.0.0.1:41234",
        ).decode("utf-8")
        assert str(src_dir) not in repointed
        assert "web = true" in repointed
        assert 'bind_addr = "127.0.0.1:41234"' in repointed
        assert 'auth_token = "synth-auth-token"' in repointed
        assert "auth_bypass_local_lan = false" in repointed
        assert "enable_mcp_http = false" in repointed
        assert "auto_import_on_complete = false" in repointed

        non_loopback_failed = False
        try:
            build_disposable_boot_config(
                orig_cfg.read_bytes(),
                src_dir,
                boot_dir,
                boot_db,
                "0.0.0.0:41234",
            )
        except AssertionError:
            non_loopback_failed = True
        assert non_loopback_failed, "build_disposable_boot_config allowed non-loopback bind"

        tv_root = boot_dir / "tv"
        staging_dir = boot_dir / "staging"
        tv_root.mkdir(mode=0o700)
        staging_dir.mkdir(mode=0o700)
        db_path = reg_root / "boot-reg.db"
        create_p17c_fixture_schema(db_path)
        fixtures = seed_pending_cold_restore_fixtures(
            db_path, tv_root, staging_dir, "p17c-boot-reg-pending", "2026-12-12T00:00:00Z"
        )
        verify_no_duplicate_boot_fixture_rows(db_path, fixtures)
        with contextlib.closing(sqlite3.connect(db_path)) as conn:
            with conn:
                conn.execute(
                    "INSERT INTO postprocess_jobs ("
                    "id, module_id, job_kind, status, next_run_at, created_at, updated_at"
                    ") VALUES ('dup-job', 'postprocess', 'dup', 'pending', '2026-12-12T00:00:00Z', "
                    "'2026-12-12T00:00:00Z', '2026-12-12T00:00:00Z')"
                )
        dup_failed = False
        try:
            verify_no_duplicate_boot_fixture_rows(db_path, fixtures)
        except AssertionError:
            dup_failed = True
        assert dup_failed, "verify_no_duplicate_boot_fixture_rows missed duplicate job row"
    finally:
        cleanup_tempdir(reg_root)


def verify_rehydrate_copy_regressions():
    """Isolated self-test for --rehydrate-copy CLI opt-in, remap transaction, and mismatch guards."""
    default_args = parse_args(["--binary", "/bin/true"])
    assert default_args.rehydrate_copy is False
    assert default_args.boot_copy is False
    rehydrate_args = parse_args(["--binary", "/bin/true", "--rehydrate-copy"])
    assert rehydrate_args.rehydrate_copy is True
    assert rehydrate_args.boot_copy is True

    reg_root = Path(tempfile.mkdtemp(prefix="monarr-p17c-rehydrate-reg-")).resolve()
    try:
        os.chmod(reg_root, 0o700)
        src_tv = reg_root / "src" / "tv"
        src_staging = reg_root / "src" / "staging"
        backup_dir = reg_root / "rehydrate-backup"
        reh_tv = reg_root / "rehydrate-copy" / "tv"
        reh_staging = reg_root / "rehydrate-copy" / "staging"
        for d in (src_tv, src_staging, backup_dir, reh_tv, reh_staging):
            d.mkdir(parents=True, mode=0o700, exist_ok=True)
            os.chmod(d, 0o700)

        src_db = reg_root / "src" / "monarr.db"
        create_p17c_fixture_schema(src_db)
        fixtures = seed_pending_cold_restore_fixtures(
            src_db, src_tv, src_staging, "p17c-rehydrate-reg-pending", "2026-12-12T00:00:00Z"
        )
        backup_lib = copy_independent_file(
            fixtures["lib_file"],
            backup_dir / fixtures["lib_file"].name,
            expected_sha=fixtures["lib_sha_hex"],
            expected_size=fixtures["lib_size"],
        )
        backup_staged = copy_independent_file(
            fixtures["staged_source"],
            backup_dir / fixtures["staged_source"].name,
            expected_sha=fixtures["staged_sha_hex"],
            expected_size=fixtures["staged_size"],
        )

        # Positive remap in disposable copy
        reh_db = reg_root / "rehydrate-copy" / "monarr.db"
        shutil.copyfile(src_db, reh_db)
        reh_lib = copy_independent_file(
            backup_lib,
            reh_tv / fixtures["lib_file"].name,
            expected_sha=fixtures["lib_sha_hex"],
            expected_size=fixtures["lib_size"],
        )
        reh_staged = copy_independent_file(
            backup_staged,
            reh_staging / fixtures["staged_source"].name,
            expected_sha=fixtures["staged_sha_hex"],
            expected_size=fixtures["staged_size"],
        )
        rehydrated = rehydrate_disposable_profile(
            rehydrate_db=reh_db,
            rehydrate_tv=reh_tv,
            rehydrate_lib=reh_lib,
            rehydrate_staged=reh_staged,
            fixtures=fixtures,
        )
        assert query_sqlite_ro(
            reh_db,
            "SELECT root_path FROM catalog_items WHERE id = ?",
            (rehydrated["catalog_item_id"],),
        ) == [(str(reh_tv),)]
        verify_pending_cold_restore_fixtures(reh_db, rehydrated)
        verify_fixture_state_counts(reh_db)

        # Negative 1: media sha mismatch blocks update
        neg_db = reg_root / "neg-sha.db"
        shutil.copyfile(src_db, neg_db)
        neg_db_sha = sha256_file(neg_db)
        neg_lib = reg_root / "neg-lib.mkv"
        neg_lib.write_bytes(b"X" + fixtures["lib_bytes"][1:])
        sha_failed = False
        try:
            rehydrate_disposable_profile(
                rehydrate_db=neg_db,
                rehydrate_tv=reh_tv,
                rehydrate_lib=neg_lib,
                rehydrate_staged=reh_staged,
                fixtures=fixtures,
            )
        except AssertionError:
            sha_failed = True
        assert sha_failed, "rehydrate_disposable_profile missed media sha mismatch"
        assert sha256_file(neg_db) == neg_db_sha

        # Negative 2: row guard failure rolls back entire transaction
        guard_db = reg_root / "neg-guard.db"
        shutil.copyfile(src_db, guard_db)
        with contextlib.closing(sqlite3.connect(guard_db)) as conn:
            with conn:
                conn.execute(
                    "UPDATE media_file_revisions SET stat_token = 'tampered' WHERE media_file_id = ?",
                    (fixtures["media_file_id"],),
                )
        guard_dump_before = verify_and_dump_sqlite(guard_db)
        guard_failed = False
        try:
            rehydrate_disposable_profile(
                rehydrate_db=guard_db,
                rehydrate_tv=reh_tv,
                rehydrate_lib=reh_lib,
                rehydrate_staged=reh_staged,
                fixtures=fixtures,
            )
        except AssertionError:
            guard_failed = True
        assert guard_failed, "rehydrate_disposable_profile missed row guard failure"
        assert verify_and_dump_sqlite(guard_db) == guard_dump_before, (
            "failed row guard did not roll back earlier updates"
        )
    finally:
        cleanup_tempdir(reg_root)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    binary = validate_environment(args.binary)
    os.umask(0o077)
    verify_setup_and_redaction_regressions()
    verify_unavailable_profile_and_media_regressions()
    verify_cold_restore_fixture_regressions()
    verify_boot_copy_config_and_count_regressions()
    verify_rehydrate_copy_regressions()
    return verify_offline_snapshot(
        binary, boot_copy=args.boot_copy, rehydrate_copy=args.rehydrate_copy
    )


def redacted_excepthook(kind, value, tb):
    this_file = Path(__file__).name
    frames = []
    cur = tb
    while cur is not None:
        code = cur.tb_frame.f_code
        frames.append((Path(code.co_filename).name, code.co_name, cur.tb_lineno))
        cur = cur.tb_next

    parts = ["FAIL", kind.__name__]
    if frames:
        fname, func, lineno = frames[-1]
        parts.extend([fname, func, "line", str(lineno)])
        for p_file, p_func, p_line in reversed(frames[:-1]):
            if p_file == this_file:
                parts.extend(["parent", p_func, "line", str(p_line)])
                break
    else:
        parts.extend(["", "line", "0"])
    print(*parts, flush=True)


if __name__ == "__main__":
    sys.excepthook = redacted_excepthook
    raise SystemExit(main())
