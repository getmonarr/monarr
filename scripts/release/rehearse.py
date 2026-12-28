#!/usr/bin/env python3
"""Run a 26 → 27 (Swarm off) → 26 rehearsal using only a fresh, disposable profile.

Requires two host-native Monarr binaries and the candidate's matching manifest.
Never uses the active profile, Docker, SSH, media files, or a supplied API key.
"""
import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import secrets
import shutil
import sqlite3
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import verify_arr_backup as fixture
import verify_music_catalog as music
from release import module_gate as gate
from release import restore_set

FILES = ("monarr.db", "telemetry.db", ".vault.key")
OLD_ROUTES = gate.ASSET_ROUTES - {p for p in gate.ASSET_ROUTES if "/monarr-swarm." in p}


def write_profile(root, port):
    for directory in ("data", "music", "downloads", "staging", "home", "tmp"):
        (root / directory).mkdir(mode=0o700)
    config = root / "monarr.toml"
    config.write_text(f"""[general]
data_dir="{root}/data"
db_path="{root}/data/monarr.db"
shutdown_timeout_secs=5
log_level="warn"

[modules]
indexers=true
bt_external=true
usenet=true
media_tv=true
media_movies=true
media_subtitles=true
media_feeds=true
music_catalog=true
book_catalog=true
illustrated_catalog=true
crossseed=true
guardian=true
racer=true
transcode=true
integrity=true
collections=true
policy_sync=true
requests=true
retention=true
notifications=true
live_tv=true
horizon=true
mediaserver=true
plex=true
web=true
mcp=true

[web]
bind_addr="{fixture.HOST}:{port}"
auth_bypass_local_lan=false
enable_mcp_http=false
enable_sonarr_compat=false
enable_radarr_compat=false
enable_requests_portal=false
enable_seerr_compat=false
assistant_auto_triage=false
assistant_native_incidents=false

[storage]
download_roots=["{root}/downloads"]
media_roots=["{root}/music"]
staging_dir="{root}/staging"

[globe]
auto_detect_wan_home=false

[media]
auto_import_on_complete=false
tv_automation_enabled=false
movie_automation_enabled=false

[horizon.sources]
tvmaze=false
pogdesign=false
epguides=false
dvdsreleasedates=false
bluray_rss=false
the_numbers=false
wikipedia=false
tmdb=false
tvdb=false
reddit_buzz=false
""", encoding="utf-8")
    config.chmod(0o600)
    return config


def offline_check(data):
    for name in FILES:
        path = data / name
        assert not path.is_symlink() and path.is_file() and path.stat().st_size
        if name.endswith(".db"):
            assert fixture.query_sqlite_ro(path, "PRAGMA quick_check") == [("ok",)]
    db = data / "monarr.db"
    assert fixture.query_sqlite_ro(db, "SELECT id FROM catalog_items") == [("music-artist-1",)]
    assert fixture.query_sqlite_ro(db, "SELECT id FROM catalog_nodes") == [("music-track-1",)]
    return fixture.query_sqlite_ro(db, "SELECT MAX(version) FROM schema_migrations")[0][0]


def check_writer(db):
    # A second process cannot acquire a write transaction in the disposable profile.
    # The probe never issues a write, even if the exclusive lease has been lost.
    conn = sqlite3.connect(db.as_uri() + "?mode=rw", uri=True, timeout=0)
    try:
        conn.execute("BEGIN IMMEDIATE")
    except sqlite3.OperationalError as exc:
        if "locked" not in str(exc).lower():
            raise
    else:
        conn.rollback()
        raise RuntimeError("A second database writer was admitted")
    finally:
        conn.close()
    assert not Path(str(db) + "-shm").exists()


def check_server(port, token, spec, data, routes):
    headers = {"Authorization": "Bearer " + token}

    def get(path):
        code, body, meta = fixture.raw_http(port, "GET", path, headers=headers)
        if code != 200 or not body:
            raise RuntimeError(f"Expected authenticated data from {path}, got HTTP {code}")
        if meta.get("content-encoding") == "gzip":
            body = gzip.decompress(body)
        return body

    # No plaintext token in config or inherited environment. Authentication
    # proves that the old vault entry is still readable with the restored key.
    assert fixture.raw_http(port, "GET", "/api/v1/status")[0] in (401, 403)

    def ready():
        status = json.loads(get("/api/v1/status"))
        try:
            gate.check_modules(status, json.loads(get("/api/v1/modules")), spec)
        except gate.StartingModule:
            return False
        return True

    fixture.wait_for(ready, timeout=20)
    assert json.loads(get("/api/v1/health"))["status"] == "ok"
    assert [row["id"] for row in json.loads(get("/api/v1/library"))["items"]] == ["music-artist-1"]
    check_writer(data / "monarr.db")
    return {route: hashlib.sha256(get(route)).hexdigest() for route in sorted(routes)}


def rehearse(root, previous, candidate, plan, manifest):
    port = fixture.free_loopback_port()
    config = write_profile(root, port)
    env = fixture.private_env(root / "tmp", root / "home")
    data = root / "data"
    token = secrets.token_hex(32)
    subprocess.run(
        [previous, "-c", str(config), "secrets", "set", "web.auth_token", "--from-stdin"],
        env=env, cwd=root, input=(token + "\n").encode(), stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL, check=True, timeout=30,
    )
    # macOS system SQLite may retain an empty WAL after seeding. Use a
    # rollback journal just for the offline fixture. Monarr sets WAL on boot.
    seed = sqlite3.connect(data / "monarr.db")
    try:
        seed.execute("PRAGMA locking_mode=EXCLUSIVE")
        assert seed.execute("PRAGMA journal_mode=DELETE").fetchone()[0] == "delete"
    finally:
        seed.close()
    music.seed_music_catalog_item(data / "monarr.db", root / "music")
    assert token.encode() not in (data / "monarr.db").read_bytes()
    plan_file = root / "module-plan.json"
    plan_file.write_text(json.dumps(plan), encoding="utf-8")
    active = []

    def phase(binary, role, routes):
        try:
            fixture.boot_monarr(binary, config, port, env, root, active)
            digests = check_server(port, token, plan[role], data, routes)
            subprocess.run([
                "bash", str(HERE / "verify-idle.sh"), "--skip-plex", "--stage", role,
                "--module-plan", str(plan_file), "--monarr-url", f"http://{fixture.HOST}:{port}",
            ], env=dict(env, MONARR_API_KEY=token), cwd=root, check=True, timeout=60)
        finally:
            for proc in active[:]:
                fixture.stop_monarr(proc, active)
        schema = offline_check(data)
        print(f"{role} {plan[role]['git_sha']} passed · schema {schema} · {len(digests)} assets", flush=True)
        return schema, digests

    original, old_assets = phase(previous, "previous", OLD_ROUTES)
    backup = root / "backup"
    backup.mkdir(mode=0o700)
    lines = []
    for name, path in restore_set.destinations(data, "").items():
        checksum = restore_set.digest(path)
        shutil.copy2(path, backup / name)
        restore_set.check(backup / name, checksum)
        lines.append(f"{checksum}\t{name}\t{path}\n")
    manifest_file = backup / "manifest.tsv"
    manifest_file.write_text("".join(lines), encoding="utf-8")
    backup_sha = restore_set.digest(manifest_file)

    upgraded, assets = phase(candidate, "candidate", gate.ASSET_ROUTES)
    assert upgraded >= original
    if assets != manifest["served_assets_sha256"]:
        raise RuntimeError("Candidate served different asset bytes from its manifest")

    # Change the disposable key after candidate shutdown so restoring just
    # monarr.db would fail authentication. Never start the old build on the migrated schema.
    subprocess.run([candidate, "-c", str(config), "secrets", "rotate-key"],
                   env=env, cwd=root, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                   check=True, timeout=30)
    assert restore_set.digest(data / ".vault.key") != restore_set.digest(backup / "data.vault.key")
    restore_set.restore(backup, backup_sha, data)
    assert offline_check(data) == original
    restored, restored_assets = phase(previous, "previous", OLD_ROUTES)
    assert restored == original and restored_assets == old_assets
    print("PASS restored database, telemetry, vault authentication, assets and single-writer ownership")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--previous", required=True)
    parser.add_argument("--candidate", required=True)
    parser.add_argument("--module-plan", required=True)
    parser.add_argument("--manifest", required=True)
    args = parser.parse_args()
    previous = fixture.validate_environment(args.previous)
    candidate = fixture.validate_environment(args.candidate)
    plan = gate.release_plan(args.module_plan)
    if plan["previous"]["profile"] != gate.PREVIOUS or plan["candidate"]["profile"] != gate.SWARM_OFF:
        parser.error("Rehearsal requires mediacenter-26 → mediacenter-27-swarm-off")
    manifest = gate.read_json(args.manifest)
    gate.check_bundle(manifest, plan["candidate"], plan["candidate"]["git_sha"], restore_set.digest(Path(candidate)))
    with tempfile.TemporaryDirectory(prefix="monarr-rehearse-") as tmp:
        rehearse(Path(tmp).resolve(), previous, candidate, plan, manifest)


if __name__ == "__main__":
    main()
