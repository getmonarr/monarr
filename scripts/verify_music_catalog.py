#!/usr/bin/env python3
"""Offline P10-B music catalog worker lifecycle verification driver.

Stdlib-only local verification for Monarr MusicCatalogModule enabled/disabled
behavior, DB KV cursor/summary persistence, SIGTERM cancellation, and disabled
reboot preservation.

Usage:
    python3 scripts/verify_music_catalog.py --binary /absolute/path/to/monarr
"""

import json
import os
import secrets
import sqlite3
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb

MUSIC_CURSOR_KV_KEY = "media_music.shadow_scan.cursor.v1"
MUSIC_SUMMARY_KV_KEY = "media_music.shadow_scan.summary.v1"
MUSIC_MODULE_IDS = ("media_music", "music_catalog", "media-music")


def write_music_config(profile_root, port, auth_token, db_path, music_enabled):
    data_dir = profile_root / "data"
    music_root = profile_root / "music"
    dl_root = profile_root / "downloads"
    staging_dir = profile_root / "staging"
    for folder in (data_dir, music_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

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
media_tv=false
media_movies=false
media_subtitles=false
media_feeds=false
music_catalog={str(music_enabled).lower()}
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
bind_addr="{vb.HOST}:{port}"
auth_token="{auth_token}"
auth_bypass_local_lan=false
enable_mcp_http=false
enable_sonarr_compat=false
enable_radarr_compat=false
enable_requests_portal=false
enable_seerr_compat=false
assistant_auto_triage=false
assistant_native_incidents=false

[storage]
download_roots=["{dl_root}"]
media_roots=["{music_root}"]
staging_dir="{staging_dir}"

[media]
auto_import_on_complete=false
tv_automation_enabled=false
movie_automation_enabled=false
""",
        encoding="utf-8",
    )
    os.chmod(config_path, 0o600)
    return config_path, (music_root, dl_root, staging_dir)


def get_music_module(port, auth_token, secrets_and_paths):
    status, data, _ = vb.raw_http(
        port,
        "GET",
        "/api/v1/modules",
        headers={"Authorization": f"Bearer {auth_token}"},
    )
    assert status == 200, f"GET /api/v1/modules returned HTTP {status}"
    vb.assert_no_leaks(data, secrets_and_paths)
    payload = json.loads(data.decode("utf-8"))
    matches = [
        mod
        for mod in payload.get("modules", [])
        if mod.get("id") in MUSIC_MODULE_IDS
    ]
    assert len(matches) == 1, f"expected 1 music module descriptor, found {len(matches)}"
    return matches[0]


def assert_disabled_music_module(mod):
    """Verify disabled ModuleDescriptor shape and expected disabled state."""
    assert "health" not in mod, f"unexpected health field in music module descriptor: {mod}"
    assert mod.get("enabled") is False, f"expected music disabled, got {mod}"
    assert mod.get("state") == "disabled", f"expected music state=disabled, got {mod}"
    assert mod.get("last_error") is None, f"unexpected music module last_error: {mod}"


def wait_for_music_running(proc, port, auth_token, secrets_and_paths, timeout=20.0):
    """Poll /api/v1/modules until MusicCatalogModule is enabled, compiled, and running."""

    def is_running():
        if proc.poll() is not None:
            raise RuntimeError(f"monarr exited prematurely with status {proc.returncode}")
        desc = get_music_module(port, auth_token, secrets_and_paths)
        assert "health" not in desc, f"unexpected health field in music module descriptor: {desc}"
        assert desc.get("enabled") is True, f"expected music enabled, got {desc}"
        assert desc.get("compiled") is True, f"expected music compiled, got {desc}"
        assert desc.get("last_error") is None, f"unexpected music module last_error: {desc}"
        state = desc.get("state")
        if state == "running":
            return desc
        assert state not in ("disabled", "failed", "error", "stopped"), (
            f"unexpected music module state: {desc}"
        )
        return None

    return vb.wait_for(is_running, timeout=timeout)


def read_music_kv(db_path):
    rows = vb.query_sqlite_ro(
        db_path,
        "SELECT key, value_json FROM kv_settings WHERE key IN (?, ?)",
        (MUSIC_CURSOR_KV_KEY, MUSIC_SUMMARY_KV_KEY),
    )
    return {k: v for k, v in rows}


def seed_music_catalog_item(db_path, music_root):
    vb.assert_no_sqlite_sidecars(db_path, context="before music seed")
    now = "2026-01-01T00:00:00Z"
    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute("PRAGMA foreign_keys = ON")
        conn.execute(
            """
            INSERT INTO catalog_items (
                id, kind, title, year, external_id, monitored,
                quality_profile, root_path, status, metadata_json,
                created_at, updated_at
            ) VALUES (?, 'music', ?, 2024, NULL, 1, 'lossless', ?, 'wanted', '{}', ?, ?)
            """,
            ("music-artist-1", "Smoke Artist", str(music_root), now, now),
        )
        conn.execute(
            """
            INSERT INTO catalog_nodes (
                id, catalog_item_id, parent_node_id, node_kind,
                index_number, secondary_index, title, monitored,
                air_or_release_at, status, cutoff_met, domain_meta_json,
                created_at, updated_at
            ) VALUES (?, ?, 'ed-1', 'track', 1, 1, ?, 1, NULL, 'wanted', 0, ?, ?, ?)
            """,
            (
                "music-track-1",
                "music-artist-1",
                "Smoke Track 01",
                json.dumps({"edition_id": "ed-1"}),
                now,
                now,
            ),
        )
        conn.commit()
    finally:
        conn.close()
    vb.assert_no_sqlite_sidecars(db_path, context="after music seed")


def assert_dirs_empty(dirs):
    for d in dirs:
        assert d.is_dir() and not d.is_symlink()
        assert list(d.iterdir()) == [], f"unexpected files written in {d.name}"


def make_profile_env(prefix):
    root = Path(tempfile.mkdtemp(prefix=prefix)).resolve()
    os.chmod(root, 0o700)
    home_dir = root / "home"
    tmp_dir = root / "tmp"
    cwd_dir = root / "cwd"
    for folder in (home_dir, tmp_dir, cwd_dir):
        folder.mkdir(mode=0o700)
    return root, vb.private_env(tmp_dir, home_dir), cwd_dir


def verify_disabled_fresh(binary):
    active_children = []
    root = None
    try:
        root, env, cwd = make_profile_env("monarr-music-off-")
        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        secrets_and_paths = [auth_token, str(root), str(db_path)]

        cfg, empty_dirs = write_music_config(
            root, port, auth_token, db_path, music_enabled=False
        )
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        mod = get_music_module(port, auth_token, secrets_and_paths)
        assert_disabled_music_module(mod)
        time.sleep(0.4)
        vb.stop_monarr(proc, active_children)

        kv = read_music_kv(db_path)
        assert kv == {}, f"disabled music worker unexpectedly wrote KV keys: {list(kv)}"
        assert_dirs_empty(empty_dirs)
        print("PASS music_catalog_disabled_fresh", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def verify_enabled_and_reboot_disabled(binary):
    active_children = []
    root = None
    try:
        root, env, cwd = make_profile_env("monarr-music-on-")
        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        secrets_and_paths = [auth_token, str(root), str(db_path)]

        # 1. Initialize schema with music_catalog=false, then seed one music item while stopped.
        cfg, empty_dirs = write_music_config(
            root, port, auth_token, db_path, music_enabled=False
        )
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        mod = get_music_module(port, auth_token, secrets_and_paths)
        assert_disabled_music_module(mod)
        vb.stop_monarr(proc, active_children)
        assert read_music_kv(db_path) == {}

        music_root = empty_dirs[0]
        seed_music_catalog_item(db_path, music_root)

        # 2. Boot with music_catalog=true, wait for real worker scan completion, cancel via SIGTERM.
        cfg, empty_dirs = write_music_config(
            root, port, auth_token, db_path, music_enabled=True
        )
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)

        wait_for_music_running(proc, port, auth_token, secrets_and_paths, timeout=20.0)
        # Allow bounded grace for the running worker to complete its first 1-item scan cycle.
        time.sleep(1.0)
        vb.stop_monarr(proc, active_children)

        kv_after_enabled = read_music_kv(db_path)
        assert MUSIC_CURSOR_KV_KEY in kv_after_enabled, "missing music cursor KV after scan"
        assert MUSIC_SUMMARY_KV_KEY in kv_after_enabled, "missing music summary KV after scan"

        cursor = json.loads(kv_after_enabled[MUSIC_CURSOR_KV_KEY])
        summary = json.loads(kv_after_enabled[MUSIC_SUMMARY_KV_KEY])
        assert cursor == {
            "after_id": "",
            "through_id": None,
            "pages_scanned": 0,
            "items_scanned": 0,
        }, f"unexpected cursor: {cursor}"
        assert summary["items_scanned"] == 1
        assert summary["complete_items"] == 0
        assert summary["incomplete_items"] == 1
        assert summary["error_items"] == 0
        assert summary["covered_occurrences"] == 0
        assert summary["missing_occurrences"] == 1
        assert summary["cycle_completed"] is True
        assert isinstance(summary.get("last_scan_at"), str) and summary["last_scan_at"]
        assert_dirs_empty(empty_dirs)
        print("PASS music_catalog_enabled_scan_and_sigterm", flush=True)

        # 3. Reboot with music_catalog=false and verify cursor/summary remain unchanged.
        cfg, empty_dirs = write_music_config(
            root, port, auth_token, db_path, music_enabled=False
        )
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        mod = get_music_module(port, auth_token, secrets_and_paths)
        assert_disabled_music_module(mod)
        time.sleep(0.4)
        vb.stop_monarr(proc, active_children)

        kv_after_disabled_reboot = read_music_kv(db_path)
        assert kv_after_disabled_reboot == kv_after_enabled, (
            "disabled reboot mutated music cursor/summary KV state"
        )
        assert_dirs_empty(empty_dirs)
        print("PASS music_catalog_disabled_reboot_unchanged", flush=True)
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
    verify_disabled_fresh(binary)
    verify_enabled_and_reboot_disabled(binary)
    print("PASS all_music_catalog_checks", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
