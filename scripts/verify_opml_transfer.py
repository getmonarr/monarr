#!/usr/bin/env python3
"""Offline P14-D RSS OPML portable export/import API verification driver."""

import json
import os
import secrets
import sqlite3
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb

OPML_PATH = "/api/v1/feeds/rss/opml"
EXISTING_URL = "https://feeds.example.com/shows/existing.xml"
NEW_SAFE_URL = "https://feeds.example.org/radio.xml"
PRIVATE_URL = "https://private.example.org/feed.xml?token=secret-opml-tok"
PLANTED_LEAKS = [
    "Existing Private Show", "Private local notes", "Secret Token Feed",
    "Secret feed description", "secret-opml-tok", "Untrusted Radio Title",
    "Untrusted Radio Desc", "opml-q-secret", "frag-secret", "passsecret",
    "550e8400-e29b-41d4-a716-446655440000", "192.168.1.50", "leaked-bad.xml",
]
IMPORT_XML = f"""<?xml version="1.0" encoding="UTF-8"?>
<opml version="2.0">
  <head><title>Untrusted OPML</title></head>
  <body>
    <outline type="rss" text="Existing Override" title="Untrusted Existing" description="Do not apply" xmlUrl="{EXISTING_URL}" />
    <outline type="rss" text="Untrusted Radio Title" title="Untrusted Radio Title" description="Untrusted Radio Desc" xmlUrl="{NEW_SAFE_URL}" />
    <outline type="rss" text="Dup" xmlUrl="{NEW_SAFE_URL}" />
    <outline type="rss" text="Query" xmlUrl="https://feeds.example.org/q.xml?token=opml-q-secret" />
    <outline type="rss" text="Frag" xmlUrl="https://feeds.example.org/f.xml#frag-secret" />
    <outline type="rss" text="Auth" xmlUrl="https://user:passsecret@feeds.example.org/u.xml" />
    <outline type="rss" text="TokenPath" xmlUrl="https://feeds.example.org/auth/feed.xml" />
    <outline type="rss" text="UuidPath" xmlUrl="https://feeds.example.org/s/550e8400-e29b-41d4-a716-446655440000/rss.xml" />
    <outline type="rss" text="Loopback" xmlUrl="http://127.0.0.1:9000/local.xml" />
    <outline type="rss" text="PrivateNet" xmlUrl="http://192.168.1.50/rss.xml" />
  </body>
</opml>"""


def write_opml_config(profile_root, port, auth_token, db_path, lock_mutations=False):
    data_dir, feeds_root, dl_root, staging_dir = (
        profile_root / n for n in ("data", "feeds", "downloads", "staging")
    )
    for folder in (data_dir, feeds_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)
    cfg = profile_root / "monarr.toml"
    cfg.write_text(
        f'[general]\ndata_dir="{data_dir}"\ndb_path="{db_path}"\nshutdown_timeout_secs=5\n'
        f'log_level="warn"\nlock_runtime_mutations={str(lock_mutations).lower()}\n'
        f'[modules]\nmedia_feeds=true\nweb=true\n'
        f'[globe]\nauto_detect_wan_home=false\n'
        f'[web]\nbind_addr="{vb.HOST}:{port}"\nauth_token="{auth_token}"\n'
        f'auth_bypass_local_lan=false\nenable_mcp_http=false\n'
        f'enable_sonarr_compat=false\nenable_radarr_compat=false\n'
        f'enable_requests_portal=false\nenable_seerr_compat=false\n'
        f'assistant_auto_triage=false\nassistant_native_incidents=false\n'
        f'[storage]\ndownload_roots=["{dl_root}"]\nmedia_roots=["{feeds_root}"]\nstaging_dir="{staging_dir}"\n'
        f'[arr.feeds]\nroot_path="{feeds_root}"\n'
        f'[media]\nauto_import_on_complete=false\ntv_automation_enabled=false\nmovie_automation_enabled=false\n',
        encoding="utf-8",
    )
    os.chmod(cfg, 0o600)
    return cfg, feeds_root


def seed_existing_feeds(db_path, feeds_root):
    vb.assert_no_sqlite_sidecars(db_path, context="before opml seed")
    now = "2026-01-01T00:00:00Z"
    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute(
            "INSERT INTO rss_feeds (id, title, feed_url, feed_kind, enabled, output_root, "
            "folder_template, filename_template, description, retention_days, max_items_keep, "
            "poll_interval_secs, created_at, updated_at) "
            "VALUES (?, ?, ?, 'podcast', 1, ?, '{channel}', '{title}', ?, 30, 10, 900, ?, ?)",
            ("rss-existing-1", "Existing Private Show", EXISTING_URL, str(feeds_root), "Private local notes", now, now),
        )
        conn.execute(
            "INSERT INTO rss_feeds (id, title, feed_url, feed_kind, enabled, description, "
            "poll_interval_secs, created_at, updated_at) VALUES (?, ?, ?, 'podcast', 1, ?, 300, ?, ?)",
            ("rss-private-1", "Secret Token Feed", PRIVATE_URL, "Secret feed description", now, now),
        )
        conn.commit()
    finally:
        conn.close()
    vb.assert_no_sqlite_sidecars(db_path, context="after opml seed")


def bearer_json(port, method, path, auth_token, leaks, payload=None, expected=(200,)):
    headers = {"Authorization": f"Bearer {auth_token}"}
    body = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(payload).encode("utf-8")
    status, data, _ = vb.raw_http(port, method, path, body=body, headers=headers)
    assert status in expected, f"{method} {path} returned HTTP {status}, expected {expected}"
    vb.assert_no_leaks(data, leaks)
    return json.loads(data.decode("utf-8"))


def verify_opml_flow(binary):
    active_children, root = [], None
    try:
        root = Path(tempfile.mkdtemp(prefix="monarr-opml-")).resolve()
        os.chmod(root, 0o700)
        home_dir, tmp_dir, cwd_dir = root / "home", root / "tmp", root / "cwd"
        for d in (home_dir, tmp_dir, cwd_dir):
            d.mkdir(mode=0o700)
        env = vb.private_env(tmp_dir, home_dir)
        db_path = root / "data" / "monarr.db"
        port, auth_token = vb.free_loopback_port(), secrets.token_hex(32)
        leaks = [auth_token, str(root), str(db_path), *PLANTED_LEAKS]

        cfg, feeds_root = write_opml_config(root, port, auth_token, db_path, False)
        proc = vb.boot_monarr(binary, cfg, port, env, cwd_dir, active_children)
        vb.stop_monarr(proc, active_children)
        seed_existing_feeds(db_path, feeds_root)

        proc = vb.boot_monarr(binary, cfg, port, env, cwd_dir, active_children)
        assert vb.raw_http(port, "GET", OPML_PATH)[0] == 401
        assert vb.raw_http(port, "POST", OPML_PATH, b'{"xml":"<opml/>"}', {"Content-Type": "application/json"})[0] == 401

        exp1 = bearer_json(port, "GET", OPML_PATH, auth_token, leaks)
        assert set(exp1) == {"xml", "count", "omitted"} and exp1["count"] == 1 and exp1["omitted"] == 1
        assert EXISTING_URL in exp1["xml"] and 'title="Feed 1"' in exp1["xml"]

        bearer_json(port, "POST", OPML_PATH, auth_token, leaks, {"xml": "<opml/>", "extra": 1}, (400,))
        bad_xml = '<opml version="2.0"><body><outline xmlUrl="https://feeds.example.org/leaked-bad.xml" />'
        bearer_json(port, "POST", OPML_PATH, auth_token, leaks, {"xml": bad_xml, "apply": True}, (400,))

        for body in ({"xml": IMPORT_XML}, {"xml": IMPORT_XML, "apply": False}):
            assert bearer_json(port, "POST", OPML_PATH, auth_token, leaks, body) == {
                "dry_run": True, "count": 2, "omitted": 7, "inserted": 0,
            }
        assert bearer_json(port, "POST", OPML_PATH, auth_token, leaks, {"xml": IMPORT_XML, "apply": True}) == {
            "dry_run": False, "count": 2, "omitted": 7, "inserted": 1,
        }
        assert bearer_json(port, "POST", OPML_PATH, auth_token, leaks, {"xml": IMPORT_XML, "apply": True}) == {
            "dry_run": False, "count": 2, "omitted": 7, "inserted": 0,
        }
        vb.stop_monarr(proc, active_children)

        rows = vb.query_sqlite_ro(
            db_path,
            "SELECT id, title, feed_url, enabled, output_root, folder_template, filename_template, "
            "description, artwork_url, retention_days, max_items_keep, poll_interval_secs, last_polled_at "
            "FROM rss_feeds ORDER BY id ASC",
        )
        assert len(rows) == 3
        by_url = {r[2]: r for r in rows}
        assert by_url[EXISTING_URL][:12] == (
            "rss-existing-1", "Existing Private Show", EXISTING_URL, 1, str(feeds_root),
            "{channel}", "{title}", "Private local notes", None, 30, 10, 900,
        )
        nw = by_url[NEW_SAFE_URL]
        assert nw[3] == 0 and nw[7] is None and nw[8] is None and nw[12] is None
        assert nw[1].startswith("Feed ") and "Untrusted" not in nw[1]

        proc = vb.boot_monarr(binary, cfg, port, env, cwd_dir, active_children)
        exp2 = bearer_json(port, "GET", OPML_PATH, auth_token, leaks)
        assert exp2["count"] == 2 and exp2["omitted"] == 1
        assert EXISTING_URL in exp2["xml"] and NEW_SAFE_URL in exp2["xml"]
        assert 'title="Feed 1"' in exp2["xml"] and 'title="Feed 2"' in exp2["xml"]
        vb.stop_monarr(proc, active_children)

        cfg_locked, _ = write_opml_config(root, port, auth_token, db_path, True)
        proc = vb.boot_monarr(binary, cfg_locked, port, env, cwd_dir, active_children)
        bearer_json(port, "GET", OPML_PATH, auth_token, leaks)
        bearer_json(port, "POST", OPML_PATH, auth_token, leaks, {"xml": IMPORT_XML, "apply": False})
        bearer_json(port, "POST", OPML_PATH, auth_token, leaks, {"xml": IMPORT_XML, "apply": True}, (403,))
        vb.stop_monarr(proc, active_children)
        print("PASS opml_transfer_e2e", flush=True)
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
    verify_opml_flow(binary)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
