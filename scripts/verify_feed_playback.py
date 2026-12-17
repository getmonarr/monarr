#!/usr/bin/env python3
"""Offline P14-P15 public feed policy guard verification driver.

Standard non-test Monarr builds enforce IpScopePolicy::PublicOnly for RSS feed
URLs (both metadata and enclosures), refusing loopback URLs before any outbound
HTTP request is made.

Usage:
    python3 scripts/verify_feed_playback.py --binary /absolute/path/to/monarr [--expect-local-denial]
"""

import argparse
from email.utils import formatdate
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import sys
import threading
from xml.sax.saxutils import escape as xml_escape

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_music_catalog as vmc
import verify_opml_transfer as vot

EXPECTED_RUNNING_IDS = ("media-feeds", "media-server")
EPISODE_GUID = "ep-001-loopback-podcast"
EPISODE_TITLE = "Loopback Podcast Episode 01"


class LoopbackPodcastFixture:
    """Minimal loopback RSS 2.0 podcast + MP4 enclosure HTTP fixture."""

    def __init__(self, media_bytes=b"\x00\x00\x00\x18ftypmp42"):
        self.media_bytes = media_bytes
        self.etag = '"loopback-ep-001"'
        self.last_modified = formatdate(usegmt=True)
        self.lock = threading.Lock()
        self.feed_hits = 0
        self.media_hits = 0
        self.server = None
        self.thread = None
        self.port = 0

    def start(self):
        fixture = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def _send(self, status, body, content_type, extra_headers=()):
                self.send_response(status)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Content-Type", content_type)
                for k, v in extra_headers:
                    self.send_header(k, v)
                self.end_headers()
                if body:
                    self.wfile.write(body)

            def do_GET(self):
                if self.path == "/feed.xml":
                    with fixture.lock:
                        fixture.feed_hits += 1
                    enclosure_url = f"http://{vb.HOST}:{fixture.port}/media/episode.mp4"
                    rss = (
                        '<?xml version="1.0" encoding="UTF-8"?>\n'
                        '<rss version="2.0">\n'
                        "  <channel>\n"
                        "    <title>Loopback Podcast</title>\n"
                        f"    <link>http://{vb.HOST}:{fixture.port}/</link>\n"
                        "    <description>Synthetic loopback podcast fixture</description>\n"
                        "    <item>\n"
                        f"      <title>{xml_escape(EPISODE_TITLE)}</title>\n"
                        f"      <guid isPermaLink=\"false\">{xml_escape(EPISODE_GUID)}</guid>\n"
                        f"      <pubDate>{fixture.last_modified}</pubDate>\n"
                        f'      <enclosure url="{xml_escape(enclosure_url)}" '
                        f'length="{len(fixture.media_bytes)}" type="video/mp4" />\n'
                        "    </item>\n"
                        "  </channel>\n"
                        "</rss>\n"
                    ).encode("utf-8")
                    self._send(
                        200,
                        rss,
                        "application/rss+xml; charset=utf-8",
                        [("ETag", '"feed-v1"'), ("Last-Modified", fixture.last_modified)],
                    )
                    return

                if self.path == "/media/episode.mp4":
                    with fixture.lock:
                        fixture.media_hits += 1
                    total = len(fixture.media_bytes)
                    rng = self.headers.get("Range")
                    if rng and rng.startswith("bytes="):
                        spec = rng[6:].strip()
                        start_s, _, end_s = spec.partition("-")
                        start = int(start_s) if start_s else 0
                        end = int(end_s) if end_s else total - 1
                        if start >= total or end < start:
                            self._send(
                                416,
                                b"",
                                "application/octet-stream",
                                [("Content-Range", f"bytes */{total}")],
                            )
                            return
                        end = min(end, total - 1)
                        chunk = fixture.media_bytes[start : end + 1]
                        self._send(
                            206,
                            chunk,
                            "video/mp4",
                            [
                                ("Accept-Ranges", "bytes"),
                                ("Content-Range", f"bytes {start}-{end}/{total}"),
                                ("ETag", fixture.etag),
                                ("Last-Modified", fixture.last_modified),
                            ],
                        )
                        return
                    self._send(
                        200,
                        fixture.media_bytes,
                        "video/mp4",
                        [
                            ("Accept-Ranges", "bytes"),
                            ("ETag", fixture.etag),
                            ("Last-Modified", fixture.last_modified),
                        ],
                    )
                    return

                self._send(404, b"not found", "text/plain")

        self.server = ThreadingHTTPServer((vb.HOST, 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        return self.port

    def stop(self):
        if self.server is not None:
            self.server.shutdown()
            self.server.server_close()
            self.server = None


def write_feed_playback_config(profile_root, port, auth_token, db_path):
    data_dir, feeds_root, dl_root, staging_dir = (
        profile_root / n for n in ("data", "feeds", "downloads", "staging")
    )
    for folder in (data_dir, feeds_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)
    cfg = profile_root / "monarr.toml"
    cfg.write_text(
        f'[general]\ndata_dir="{data_dir}"\ndb_path="{db_path}"\nshutdown_timeout_secs=5\n'
        f'log_level="warn"\nlock_runtime_mutations=false\n'
        f'[modules]\nmedia_feeds=true\nmediaserver=true\nweb=true\n'
        f'[globe]\nauto_detect_wan_home=false\n'
        f'[web]\nbind_addr="{vb.HOST}:{port}"\nauth_token="{auth_token}"\n'
        f'auth_bypass_local_lan=false\nenable_mcp_http=false\n'
        f'enable_sonarr_compat=false\nenable_radarr_compat=false\n'
        f'enable_requests_portal=false\nenable_seerr_compat=false\n'
        f'assistant_auto_triage=false\nassistant_native_incidents=false\n'
        f'[storage]\ndownload_roots=["{dl_root}"]\nmedia_roots=["{feeds_root}"]\nstaging_dir="{staging_dir}"\n'
        f'[arr.feeds]\nroot_path="{feeds_root}"\n'
        f'[mediaserver]\nenable_web_player=true\nenable_dlna=false\n'
        f'[media]\nauto_import_on_complete=false\ntv_automation_enabled=false\nmovie_automation_enabled=false\n',
        encoding="utf-8",
    )
    os.chmod(cfg, 0o600)
    return cfg, feeds_root


def wait_for_feed_modules_running(proc, port, auth_token, leaks, timeout=20.0):
    def ready():
        if proc.poll() is not None:
            raise RuntimeError(f"monarr exited prematurely with status {proc.returncode}")
        status, data, _ = vb.raw_http(
            port, "GET", "/api/v1/modules", headers={"Authorization": f"Bearer {auth_token}"}
        )
        assert status == 200, f"GET /api/v1/modules returned HTTP {status}"
        vb.assert_no_leaks(data, leaks)
        by_id = {m.get("id"): m for m in json.loads(data.decode("utf-8")).get("modules", [])}
        for mod_id in EXPECTED_RUNNING_IDS:
            desc = by_id.get(mod_id)
            if not desc:
                return None
            assert desc.get("enabled") is True, f"expected {mod_id} enabled"
            assert desc.get("compiled") is True, f"expected {mod_id} compiled"
            assert desc.get("last_error") is None, f"unexpected {mod_id} last_error"
            if desc.get("state") != "running":
                return None
        return True

    return vb.wait_for(ready, timeout=timeout)


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Verify Monarr public feed policy guard refuses loopback feed URLs."
    )
    parser.add_argument(
        "--binary",
        required=True,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--expect-local-denial",
        action="store_true",
        help="Expect explicit public-only policy refusal for loopback feed URLs (default).",
    )
    return parser.parse_args(argv)


def assert_public_only_policy_refusal(status, raw_bytes, leaks, context):
    vb.assert_no_leaks(raw_bytes, leaks)
    assert status == 403, f"{context}: expected HTTP 403 Policy refusal, got HTTP {status}"
    try:
        parsed = json.loads(raw_bytes.decode("utf-8"))
    except ValueError as exc:
        raise AssertionError(f"{context}: expected JSON error body, got invalid JSON: {exc}") from exc
    assert isinstance(parsed, dict) and isinstance(parsed.get("error"), str), (
        f"{context}: expected JSON object with string 'error' field"
    )
    err_lower = parsed["error"].lower()
    assert "protocol/policy violation" in err_lower, (
        f"{context}: expected typed policy violation error, got: {parsed['error'][:200]}"
    )
    assert "unsafe feed url" in err_lower, (
        f"{context}: expected unsafe feed URL refusal, got: {parsed['error'][:200]}"
    )
    assert "refusing disallowed outbound ip address" in err_lower, (
        f"{context}: expected public-only IP refusal, got: {parsed['error'][:200]}"
    )


def verify_public_feed_policy_guard(binary):
    active_children, fixture, root = [], None, None
    try:
        root, env, cwd = vmc.make_profile_env("monarr-feed-guard-")
        fixture = LoopbackPodcastFixture()
        fixture_port = fixture.start()

        db_path = root / "data" / "monarr.db"
        port, auth_token = vb.free_loopback_port(), secrets.token_hex(32)
        cfg, feeds_root = write_feed_playback_config(root, port, auth_token, db_path)
        leaks = [
            auth_token,
            str(db_path),
            str(cfg),
            str(env["HOME"]),
            str(env["TMPDIR"]),
            str(cwd),
        ]

        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        wait_for_feed_modules_running(proc, port, auth_token, leaks)

        feed_url = f"http://{vb.HOST}:{fixture_port}/feed.xml"
        add_headers = {
            "Authorization": f"Bearer {auth_token}",
            "Content-Type": "application/json",
        }

        dry_body = json.dumps(
            {"feed_url": feed_url, "feed_kind": "podcast", "enabled": True, "dry_run": True}
        ).encode("utf-8")
        st_dry, dry_raw, _ = vb.raw_http(
            port, "POST", "/api/v1/feeds/rss", body=dry_body, headers=add_headers
        )
        assert_public_only_policy_refusal(st_dry, dry_raw, leaks, "POST /api/v1/feeds/rss (dry_run)")

        add_body = json.dumps(
            {"feed_url": feed_url, "feed_kind": "podcast", "enabled": True}
        ).encode("utf-8")
        st_add, add_raw, _ = vb.raw_http(
            port, "POST", "/api/v1/feeds/rss", body=add_body, headers=add_headers
        )
        assert_public_only_policy_refusal(st_add, add_raw, leaks, "POST /api/v1/feeds/rss")

        with fixture.lock:
            assert fixture.feed_hits == 0, (
                f"expected 0 loopback feed metadata fetches, got {fixture.feed_hits}"
            )
            assert fixture.media_hits == 0, (
                f"expected 0 loopback enclosure fetches, got {fixture.media_hits}"
            )

        feeds_list = vot.bearer_json(port, "GET", "/api/v1/feeds/rss", auth_token, leaks)
        assert feeds_list.get("items") == [], (
            f"expected no persisted feeds after loopback refusal, got {feeds_list.get('items')}"
        )
        assert feeds_list.get("total", 0) == 0 and feeds_list.get("count", 0) == 0

        items_list = vot.bearer_json(port, "GET", "/api/v1/feeds/rss/items", auth_token, leaks)
        assert items_list.get("items") == [], (
            f"expected no persisted feed items after loopback refusal, got {items_list.get('items')}"
        )
        assert items_list.get("count", 0) == 0

        downloaded_files = [p for p in feeds_root.rglob("*") if p.is_file()]
        assert downloaded_files == [], (
            f"expected no downloaded feed bytes under feeds_root, found {len(downloaded_files)} files"
        )

        vb.stop_monarr(proc, active_children)
        print("PASS public_feed_policy_guard", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        if fixture is not None:
            try:
                fixture.stop()
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    os.umask(0o077)
    verify_public_feed_policy_guard(binary)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
