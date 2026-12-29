#!/usr/bin/env python3
"""Isolated disposable P10-12 UI daemon fixture launcher for scripts/verify_catalog_ui.cjs.

Usage:
    python3 scripts/verify_catalog_ui.py --binary /absolute/path/to/monarr [--assets /path/to/assets]
"""

import argparse
import json
import os
import secrets
import shutil
import sqlite3
import subprocess as sp
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_music_catalog as vmc


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Isolated disposable daemon fixture launcher for verify_catalog_ui.cjs."
    )
    parser.add_argument(
        "--binary",
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--assets",
        default=None,
        help="Optional directory path for UI JS/WASM assets.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline unit checks for config and env generation without booting monarr.",
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--races", action="store_true",
                      help="Run delayed responses, competing writes and compact layout checks.")
    mode.add_argument("--activity", action="store_true",
                      help="Check transfer queue interactions and removal previews with mocked clients.")
    mode.add_argument("--library-pages", action="store_true",
                      help="Measure first render, filtering and cross-page selection on disposable catalogs.")
    mode.add_argument("--screens", action="store_true",
                      help="Check the Library wall, the seeding rule and the Calendar with mocked data.")
    mode.add_argument("--first-use", action="store_true",
                      help="Measure the first visit to all 35 routes in an empty disposable profile.")
    mode.add_argument("--vod", action="store_true",
                      help="Check On Demand catalog loading, retries and downloads with a simulated TV provider.")
    mode.add_argument("--automation", action="store_true",
                      help="Check Manage -> Automation HFE rebuild, CSP, responsive layout and workflows with mocked data.")
    args = parser.parse_args(argv)
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    return args


def validate_assets_dir(assets_arg):
    if assets_arg is None:
        return None
    assets_dir = Path(assets_arg)
    if not assets_dir.exists() or not assets_dir.is_dir():
        raise SystemExit("--assets must point to an existing directory")
    return str(assets_dir.resolve(strict=True))


def write_catalog_ui_config(profile_root, port, auth_token, db_path, *, first_use=False):
    q = json.dumps
    data_dir = profile_root / "data"
    music_root = profile_root / "music"
    book_root = profile_root / "books"
    dl_root = profile_root / "downloads"
    staging_dir = profile_root / "staging"
    for folder in (data_dir, music_root, book_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    # Expose the first-use screens without providers or automatic media imports.
    enabled = q(first_use)
    extra_modules = "swarm = false\n" if first_use else ""
    extra_roots = ""
    if first_use:
        for key, name in (("tv_root", "tv"), ("movie_root", "movies")):
            folder = profile_root / name
            folder.mkdir(mode=0o700)
            extra_roots += f"{key} = {q(str(folder))}\n"

    config_path = profile_root / "monarr.toml"
    config_path.write_text(
        f"""[general]
data_dir = {q(str(data_dir))}
db_path = {q(str(db_path))}
shutdown_timeout_secs = 5
log_level = "warn"
lock_runtime_mutations = false

[modules]
{extra_modules}indexers = {enabled}
bt_external = {enabled}
usenet = {enabled}
media_tv = {enabled}
media_movies = {enabled}
media_subtitles = {enabled}
media_feeds = {enabled}
music_catalog = true
book_catalog = true
illustrated_catalog = true
crossseed = {enabled}
guardian = {enabled}
racer = {enabled}
transcode = {enabled}
integrity = {enabled}
collections = {enabled}
policy_sync = {enabled}
requests = {enabled}
retention = {enabled}
notifications = {enabled}
live_tv = {enabled}
horizon = {enabled}
mediaserver = {enabled}
plex = {enabled}
web = true
mcp = {enabled}

[globe]
auto_detect_wan_home = false

[web]
bind_addr = {q(f"{vb.HOST}:{port}")}
auth_token = {q(auth_token)}
auth_bypass_local_lan = false
enable_ui = true
enable_mcp_http = false
enable_sonarr_compat = false
enable_radarr_compat = false
enable_requests_portal = {enabled}
enable_seerr_compat = false
assistant_auto_triage = false
assistant_native_incidents = false

[storage]
download_roots = [{q(str(dl_root))}]
media_roots = [{q(str(music_root))}, {q(str(book_root))}]
staging_dir = {q(str(staging_dir))}

[media]
{extra_roots}music_root = {q(str(music_root))}
book_root = {q(str(book_root))}
auto_import_on_complete = false
tv_automation_enabled = false
movie_automation_enabled = false
""",
        encoding="utf-8",
    )
    os.chmod(config_path, 0o600)
    return config_path


def build_node_env(
    base_env,
    base_url,
    auth_token,
    assets_dir=None,
    source_env=None,
    tv_pilot=False,
):
    src = os.environ if source_env is None else source_env
    node_env = dict(base_env)
    for key in ("NODE_PATH", "CHROME_BIN", "PLAYWRIGHT_BROWSERS_PATH", "MONARR_TEST_BROWSER"):
        if key in src:
            node_env[key] = src[key]
    node_env["MONARR_TEST_URL"] = base_url
    node_env["MONARR_TEST_TOKEN"] = auth_token
    if assets_dir is not None:
        node_env["MONARR_TEST_ASSETS"] = assets_dir
    else:
        node_env.pop("MONARR_TEST_ASSETS", None)
    if tv_pilot:
        node_env["MONARR_UI_TV_PILOT"] = "1"
    else:
        node_env.pop("MONARR_UI_TV_PILOT", None)
    return node_env


def seed_window_fixture(db_path, root, count):
    """Only the private, stopped fixture is written. No client or media files are needed."""
    stamp = "2026-10-01T00:00:00Z"
    meta = json.dumps({"overview": "x" * 768, "network": "Guide"})
    with sqlite3.connect(db_path) as db:
        assert db.execute("SELECT COUNT(*) FROM catalog_items").fetchone()[0] == 0
        db.executemany(
            "INSERT INTO catalog_items(id, kind, title, root_path, monitored, metadata_json, created_at, updated_at) "
            "VALUES (?, 'music', ?, ?, 0, ?, ?, ?)",
            ((f"fixture-{i:05}", f"{'Amber' if i < count // 2 else 'Zephyr'} {i:05}",
              str(root / "music" / str(i)), meta, stamp, stamp) for i in range(count))
        )


def run_catalog_ui_fixture(binary, assets_dir=None, *, race=None, screen=None, catalog_size=0):
    script = "verify_catalog_races.cjs" if race else "verify_catalog_ui.cjs"
    if screen:
        script = f"verify_{screen}_ui.cjs"
    helper = Path(__file__).resolve().with_name(script)
    if not helper.is_file():
        raise RuntimeError(f"missing {helper.name} helper")
    node_bin = shutil.which("node")
    if not node_bin:
        raise RuntimeError("node executable is required on PATH")

    active_children = []
    root = None
    try:
        root, env, cwd = vmc.make_profile_env("monarr-catalog-ui-")
        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        full_profile = screen in ("first_use", "vod")
        cfg_path = write_catalog_ui_config(root, port, auth_token, db_path, first_use=full_profile)
        if race == "search":
            movies = root / "movies"
            movies.mkdir(mode=0o700)
            cfg_path.write_text(cfg_path.read_text().replace("media_movies = false", "media_movies = true") +
                                f"movie_root = {json.dumps(str(movies))}\n")
        secrets_and_paths = [
            auth_token,
            str(root),
            str(db_path),
            str(cfg_path),
            str(env["HOME"]),
            str(env["TMPDIR"]),
            str(cwd),
        ]

        proc = vb.boot_monarr(binary, cfg_path, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, secrets_and_paths, timeout=20.0)

        if catalog_size:
            vb.stop_monarr(proc, active_children)
            seed_window_fixture(db_path, root, catalog_size)
            proc = vb.boot_monarr(binary, cfg_path, port, env, cwd, active_children)
            vmc.wait_for_music_running(proc, port, auth_token, secrets_and_paths, timeout=20.0)

        base_url = f"http://{vb.HOST}:{port}"
        node_env = build_node_env(env, base_url, auth_token, assets_dir=assets_dir)
        node_env["MONARR_DISPOSABLE_CATALOG"] = "1"
        if catalog_size:
            node_env["MONARR_CATALOG_SIZE"] = str(catalog_size)
        if race:
            node_env["MONARR_CATALOG_RACE"] = race
            if os.environ.get("MONARR_CATALOG_SHOTS"):
                node_env["MONARR_CATALOG_SHOTS"] = str(Path(os.environ["MONARR_CATALOG_SHOTS"]).resolve(strict=True))
        if screen and os.environ.get("MONARR_SHOT_DIR"):
            node_env["MONARR_SHOT_DIR"] = str(Path(os.environ["MONARR_SHOT_DIR"]).resolve(strict=True))
        res = sp.run(
            [node_bin, str(helper)],
            stdin=sp.DEVNULL,
            cwd=str(cwd),
            env=node_env,
            timeout=480 if full_profile else 120,
        )
        if res.returncode != 0:
            raise RuntimeError(f"{helper.name} exited with status {res.returncode}")

        vb.stop_monarr(proc, active_children)
        if race == "search":
            with sqlite3.connect(f"file:{db_path}?mode=ro", uri=True) as db:
                rows = db.execute(
                    "SELECT external_id, COUNT(*), SUM(monitored) FROM catalog_items "
                    "WHERE kind = 'movie' GROUP BY external_id ORDER BY external_id"
                ).fetchall()
                assert rows == [("tmdb:5010001", 1, 1), ("tmdb:5010002", 1, 1), ("tmdb:5010003", 1, 1)], rows
                for name in ("Burn Cycle", "Corrected Bucket"):
                    assert db.execute("SELECT COUNT(*) FROM library_buckets WHERE name=?", (name,)).fetchone()[0] == 1
            print("PASS offline SQLite one monitored record per movie and one bucket per valid name", flush=True)
        print("PASS catalog_ui_fixture", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def run_self_tests():
    with tempfile.TemporaryDirectory(prefix="monarr-catalog-ui-selftest-") as tmp:
        root = Path(tmp)
        port = 18080
        token = "ephemeral-test-token"
        db_path = root / "data" / "monarr.db"
        cfg_path = write_catalog_ui_config(root, port, token, db_path)
        cfg_text = cfg_path.read_text(encoding="utf-8")

        for expected in (
            "music_catalog = true",
            "book_catalog = true",
            "illustrated_catalog = true",
            "web = true",
            "enable_ui = true",
            "media_tv = false",
            "media_movies = false",
            "indexers = false",
            "bt_external = false",
            "usenet = false",
            "auto_detect_wan_home = false",
            "auth_bypass_local_lan = false",
            f'bind_addr = "{vb.HOST}:{port}"',
        ):
            assert expected in cfg_text, f"missing expected config line: {expected}"

        assert (root / "music").is_dir()
        assert (root / "books").is_dir()

        # Exercise the optional profile independently. First-use must not start
        # a public swarm, import files automatically or skip authentication.
        full = root / "first-use"
        full.mkdir(mode=0o700)
        full_cfg = write_catalog_ui_config(full, port, token, full / "data" / "monarr.db", first_use=True)
        first_use_lines = full_cfg.read_text(encoding="utf-8").splitlines()
        for expected in (
            "requests = true", "enable_requests_portal = true", "media_subtitles = true",
            "swarm = false", "auto_import_on_complete = false", "auth_bypass_local_lan = false",
            "auto_detect_wan_home = false", f'bind_addr = "{vb.HOST}:{port}"',
        ):
            assert expected in first_use_lines, expected
        assert (full / "movies").is_dir() and (full / "tv").is_dir()

        assets_dir = root / "assets"
        assets_dir.mkdir()
        resolved_assets = validate_assets_dir(str(assets_dir))
        assert resolved_assets == str(assets_dir.resolve(strict=True))
        assert validate_assets_dir(None) is None

        try:
            validate_assets_dir(str(root / "missing-assets"))
        except SystemExit:
            pass
        else:
            raise AssertionError("expected SystemExit for missing --assets directory")

        env_with_assets = build_node_env(
            {"PATH": "/usr/bin:/bin"},
            f"http://{vb.HOST}:{port}",
            token,
            assets_dir=resolved_assets,
            source_env={"NODE_PATH": "/opt/node_modules", "CHROME_BIN": "/opt/chrome"},
        )
        assert env_with_assets["MONARR_TEST_URL"] == f"http://{vb.HOST}:{port}"
        assert env_with_assets["MONARR_TEST_TOKEN"] == token
        assert env_with_assets["MONARR_TEST_ASSETS"] == resolved_assets
        assert env_with_assets["NODE_PATH"] == "/opt/node_modules"
        assert env_with_assets["CHROME_BIN"] == "/opt/chrome"
        assert "MONARR_UI_TV_PILOT" not in env_with_assets

        env_no_assets = build_node_env(
            {
                "PATH": "/usr/bin:/bin",
                "MONARR_TEST_ASSETS": "/stale",
                "MONARR_UI_TV_PILOT": "1",
            },
            f"http://{vb.HOST}:{port}",
            token,
            assets_dir=None,
            source_env={},
        )
        assert "MONARR_TEST_ASSETS" not in env_no_assets
        assert "MONARR_UI_TV_PILOT" not in env_no_assets

        env_tv_pilot = build_node_env(
            {"PATH": "/usr/bin:/bin"},
            f"http://{vb.HOST}:{port}",
            token,
            assets_dir=resolved_assets,
            source_env={},
            tv_pilot=True,
        )
        assert env_tv_pilot["MONARR_UI_TV_PILOT"] == "1"

    print("PASS catalog_ui_fixture_self_test", flush=True)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    os.umask(0o077)
    if args.self_test:
        run_self_tests()
        return 0
    binary = vb.validate_environment(args.binary)
    assets_dir = validate_assets_dir(args.assets)
    if args.library_pages:
        for count in (1000, 10000):
            run_catalog_ui_fixture(binary, assets_dir=assets_dir, screen="library_pages", catalog_size=count)
    elif args.races:
        for race in ("manual", "search"):
            run_catalog_ui_fixture(binary, assets_dir=assets_dir, race=race)
    else:
        screen = (
            "activity"
            if args.activity
            else "screens"
            if args.screens
            else "first_use"
            if args.first_use
            else "vod"
            if args.vod
            else "automation"
            if args.automation
            else None
        )
        run_catalog_ui_fixture(binary, assets_dir=assets_dir, screen=screen)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
