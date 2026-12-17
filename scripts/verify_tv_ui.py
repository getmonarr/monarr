#!/usr/bin/env python3
"""Isolated disposable P07 native TV/Movie UI pilot driver for scripts/verify_catalog_ui.cjs.

Usage:
    python3 scripts/verify_tv_ui.py --binary /absolute/path/to/monarr [--assets /path/to/assets] [--playback] [--hls] [--movie]
    python3 scripts/verify_tv_ui.py --self-test
"""

import argparse
import email.parser
import email.policy
import hashlib
import json
import os
import secrets
import shutil
import sqlite3
import subprocess as sp
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlencode, urlsplit
from xml.sax.saxutils import escape as xml_escape

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_catalog_ui as vcu
import verify_music_catalog as vmc

RELEASE_TITLE = "Night.Ferry.S01E01.1080p.WEB-DL-GRP"
MKV_FILENAME = f"{RELEASE_TITLE}.mkv"
MP4_FILENAME = f"{RELEASE_TITLE}.mp4"
TV_CATEGORY = "tv"
MOVIE_RELEASE_TITLE = "Glass.Harbor.2023.1080p.WEB-DL-GRP"
MOVIE_MKV_FILENAME = f"{MOVIE_RELEASE_TITLE}.mkv"
MOVIE_MP4_FILENAME = f"{MOVIE_RELEASE_TITLE}.mp4"
MOVIE_CATEGORY = "movies"
MIN_MKV_BYTES = 1025
RSS_ENCLOSURE_BYTES = 1 << 30
TV_PILOT_MODULES = ("media-tv", "media-movies", "indexers", "bt-external")
TV_PLAYBACK_MODULES = TV_PILOT_MODULES + ("media-server",)
PLAYBACK_DURATION_SECS = 24


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Isolated disposable P07 TV UI pilot launcher for verify_catalog_ui.cjs."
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
        "--playback",
        action="store_true",
        help="Enable mediaserver playback verification with a synthetic ~24s MP4.",
    )
    parser.add_argument(
        "--hls",
        action="store_true",
        help="With --playback, verify HLS transcoding playback via Playwright WebKit.",
    )
    parser.add_argument(
        "--movie",
        action="store_true",
        help="Run the independent native movie pilot instead of TV.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline unit checks for config, env, and protocol fixtures without booting monarr.",
    )
    args = parser.parse_args(argv)
    if args.hls and not args.playback:
        parser.error("--hls requires --playback")
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    return args


def bencode(value):
    if isinstance(value, int):
        return b"i%d" % value + b"e"
    if isinstance(value, list):
        return b"l" + b"".join(bencode(item) for item in value) + b"e"
    if isinstance(value, dict):
        return b"d" + b"".join(bencode(k) + bencode(v) for k, v in sorted(value.items())) + b"e"
    data = value.encode("utf-8") if isinstance(value, str) else value
    return str(len(data)).encode("ascii") + b":" + data


def create_valid_mkv(dest_path, ffmpeg_bin=None, sample_paths=None):
    ffmpeg = ffmpeg_bin or shutil.which("ffmpeg")
    if ffmpeg:
        sp.run(
            [
                ffmpeg,
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=1920x1080:r=4:d=1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1",
                "-c:v",
                "libx264",
                "-threads",
                "2",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                str(dest_path),
            ],
            stdin=sp.DEVNULL,
            stdout=sp.DEVNULL,
            stderr=sp.DEVNULL,
            timeout=30,
            check=True,
        )
    else:
        candidates = sample_paths or [
            Path("/work/samples/e1.mkv"),
            Path(__file__).resolve().parent.parent / "samples" / "e1.mkv",
        ]
        sample = next((p for p in candidates if p.is_file()), None)
        if sample is None:
            raise RuntimeError("ffmpeg or an existing sample MKV is required")
        shutil.copyfile(sample, dest_path)

    if not dest_path.is_file() or dest_path.stat().st_size < MIN_MKV_BYTES:
        raise RuntimeError("generated MKV is missing or below minimum size")
    return dest_path


def create_valid_mp4(dest_path, ffmpeg_bin=None, *, duration_secs=PLAYBACK_DURATION_SECS):
    ffmpeg = ffmpeg_bin or shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg is required for --playback MP4 generation")
    sp.run(
        [
            ffmpeg,
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            f"color=c=red:s=1920x1080:r=4:d={duration_secs}",
            "-f",
            "lavfi",
            "-i",
            f"sine=frequency=440:sample_rate=48000:duration={duration_secs}",
            "-c:v",
            "libx264",
            "-threads",
            "2",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "8",
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
            str(dest_path),
        ],
        stdin=sp.DEVNULL,
        stdout=sp.DEVNULL,
        stderr=sp.DEVNULL,
        timeout=60,
        check=True,
    )
    if not dest_path.is_file() or dest_path.stat().st_size < MIN_MKV_BYTES:
        raise RuntimeError("generated MP4 is missing or below minimum size")
    return dest_path


def build_single_file_torrent(mkv_path, announce_url):
    blob = mkv_path.read_bytes()
    if len(blob) < MIN_MKV_BYTES:
        raise RuntimeError("MKV payload is below minimum size")
    piece_len = 16384
    pieces = b"".join(
        hashlib.sha1(blob[i : i + piece_len]).digest()
        for i in range(0, len(blob), piece_len)
    )
    info = {
        "name": mkv_path.name,
        "length": len(blob),
        "piece length": piece_len,
        "pieces": pieces,
    }
    torrent_bytes = bencode({"announce": announce_url, "info": info})
    info_hash = hashlib.sha1(bencode(info)).hexdigest()
    return torrent_bytes, info_hash, len(blob)


def _parse_add_payload(content_type, body):
    fields = {}
    torrent_blob = None
    lower_ct = (content_type or "").lower()
    if lower_ct.startswith("multipart/form-data"):
        raw_msg = (
            b"Content-Type: "
            + content_type.encode("latin-1")
            + b"\r\nMIME-Version: 1.0\r\n\r\n"
            + body
        )
        msg = email.parser.BytesParser(policy=email.policy.default).parsebytes(raw_msg)
        for part in msg.iter_parts():
            name = part.get_param("name", header="content-disposition")
            if not name:
                continue
            payload = part.get_payload(decode=True) or b""
            if name == "torrents":
                torrent_blob = payload
            else:
                fields[name] = payload.decode("utf-8", errors="replace").strip()
    else:
        parsed = parse_qs(body.decode("utf-8", errors="replace"), keep_blank_values=True)
        for k, vals in parsed.items():
            if vals:
                fields[k] = vals[0].strip()
    return fields, torrent_blob


class PilotProtocolFixture:
    """Minimal loopback Torznab + qBittorrent WebUI v2 protocol fixture."""

    def __init__(
        self,
        dl_root,
        mkv_path,
        indexer_api_key,
        qbit_user,
        qbit_password,
        release_title=RELEASE_TITLE,
        category=TV_CATEGORY,
        movie=False,
    ):
        self.dl_root = Path(dl_root)
        self.mkv_path = Path(mkv_path)
        self.indexer_api_key = indexer_api_key
        self.qbit_user = qbit_user
        self.qbit_password = qbit_password
        self.release_title = release_title
        self.category = category
        self.movie = movie
        self.torrent_slug = "glass-harbor-2023" if movie else "night-ferry-s01e01"
        self.session_cookie = secrets.token_hex(16)
        self.lock = threading.Lock()
        self.adds = []
        self.gets = []
        self.rid = 0
        self.added_torrent = None
        self.server = None
        self.thread = None
        self.port = 0
        self.torrent_bytes = b""
        self.info_hash = ""
        self.mkv_size = 0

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

            def _send_json(self, status, obj):
                self._send(status, json.dumps(obj).encode("utf-8"), "application/json")

            def _has_qbit_session(self):
                cookie = self.headers.get("Cookie", "")
                return f"SID={fixture.session_cookie}" in cookie

            def _handle(self):
                parsed = urlsplit(self.path)
                path = parsed.path
                query = parse_qs(parsed.query, keep_blank_values=True)
                length = int(self.headers.get("Content-Length", 0) or 0)
                if not 0 <= length < 4 * 1024 * 1024:
                    return self._send(400, b"", "text/plain")
                body = self.rfile.read(length) if length > 0 else b""

                if path == "/api" and self.command == "GET":
                    if query.get("apikey") != [fixture.indexer_api_key]:
                        return self._send(403, b"forbidden", "text/plain")
                    t_val = (query.get("t") or [""])[0]
                    if t_val == "caps":
                        caps = (
                            '<?xml version="1.0" encoding="UTF-8"?>'
                            '<caps><searching>'
                            '<search available="yes" supportedParams="q"/>'
                            '<tv-search available="yes" supportedParams="q,season,ep"/>'
                            '<movie-search available="yes" supportedParams="q"/>'
                            '</searching><categories>'
                            '<category id="5000" name="TV"><subcat id="5040" name="TV/HD"/></category>'
                            '<category id="2000" name="Movies"><subcat id="2040" name="Movies/HD"/></category>'
                            '</categories></caps>'
                        )
                        return self._send(200, caps.encode("utf-8"), "application/xml")
                    allowed_t = ("movie", "search") if fixture.movie else ("tvsearch", "search")
                    if t_val not in allowed_t:
                        return self._send(400, b"unsupported search mode", "text/plain")
                    if fixture.movie and "cat" in query:
                        cats = [
                            c.strip()
                            for raw in query["cat"]
                            for c in raw.split(",")
                            if c.strip()
                        ]
                        if cats and not any(c.startswith("2") for c in cats):
                            return self._send(400, b"unexpected category", "text/plain")
                    torznab_cat = "2040" if fixture.movie else "5040"
                    dl_url = f"http://{vb.HOST}:{fixture.port}/get/{fixture.torrent_slug}"
                    rss = (
                        '<?xml version="1.0" encoding="UTF-8"?>'
                        '<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">'
                        "<channel>"
                        f"<item><title>{xml_escape(fixture.release_title)}</title>"
                        f"<guid>{xml_escape(fixture.torrent_slug)}</guid>"
                        f"<link>{xml_escape(dl_url)}</link>"
                        f'<enclosure url="{xml_escape(dl_url)}" length="{RSS_ENCLOSURE_BYTES}" '
                        'type="application/x-bittorrent"/>'
                        f'<torznab:attr name="category" value="{torznab_cat}"/>'
                        '<torznab:attr name="seeders" value="20"/>'
                        '<torznab:attr name="peers" value="25"/>'
                        f'<torznab:attr name="infohash" value="{fixture.info_hash}"/>'
                        "</item></channel></rss>"
                    )
                    return self._send(200, rss.encode("utf-8"), "application/xml")

                if path == f"/get/{fixture.torrent_slug}" and self.command == "GET":
                    with fixture.lock:
                        fixture.gets.append(fixture.torrent_slug)
                    return self._send(200, fixture.torrent_bytes, "application/x-bittorrent")

                if path == "/api/v2/auth/login" and self.command == "POST":
                    form = parse_qs(body.decode("utf-8", errors="replace"), keep_blank_values=True)
                    if (
                        form.get("username") == [fixture.qbit_user]
                        and form.get("password") == [fixture.qbit_password]
                    ):
                        return self._send(
                            200,
                            b"Ok.",
                            "text/plain",
                            [("Set-Cookie", f"SID={fixture.session_cookie}; Path=/; HttpOnly")],
                        )
                    return self._send(403, b"Fails.", "text/plain")

                if path.startswith("/api/v2/"):
                    if not self._has_qbit_session():
                        return self._send(403, b"Forbidden", "text/plain")
                    if path == "/api/v2/app/version":
                        return self._send(200, b"v5.0.4", "text/plain")
                    if path == "/api/v2/app/webapiVersion":
                        return self._send(200, b"2.11.4", "text/plain")
                    if path == "/api/v2/app/buildInfo":
                        return self._send_json(200, {"libtorrent": "2.0.11.0"})
                    if path == "/api/v2/app/preferences":
                        return self._send_json(
                            200,
                            {
                                "save_path": str(fixture.dl_root),
                                "max_active_uploads": 6,
                                "max_active_torrents": 8,
                            },
                        )
                    if path == "/api/v2/torrents/categories":
                        return self._send_json(
                            200,
                            {
                                fixture.category: {
                                    "name": fixture.category,
                                    "savePath": str(fixture.dl_root),
                                }
                            },
                        )
                    if path == "/api/v2/torrents/createCategory" and self.command == "POST":
                        return self._send(200, b"Ok.", "text/plain")
                    if path == "/api/v2/torrents/info":
                        with fixture.lock:
                            items = [dict(fixture.added_torrent)] if fixture.added_torrent else []
                        return self._send_json(200, items)
                    if path == "/api/v2/torrents/files":
                        req_hash = (query.get("hash") or [""])[0].lower()
                        with fixture.lock:
                            files = (
                                list(fixture.added_torrent["files"])
                                if fixture.added_torrent and req_hash == fixture.info_hash.lower()
                                else []
                            )
                        return self._send_json(200, files)
                    if path == "/api/v2/torrents/trackers":
                        with fixture.lock:
                            present = fixture.added_torrent is not None
                        trackers = (
                            [
                                {
                                    "url": f"http://{vb.HOST}:{fixture.port}/announce",
                                    "status": 2,
                                    "tier": 0,
                                    "num_peers": 1,
                                    "num_seeds": 1,
                                    "num_leeches": 0,
                                    "msg": "",
                                }
                            ]
                            if present
                            else []
                        )
                        return self._send_json(200, trackers)
                    if path == "/api/v2/sync/maindata":
                        with fixture.lock:
                            fixture.rid += 1
                            rid = fixture.rid
                            torrents = (
                                {fixture.info_hash: dict(fixture.added_torrent)}
                                if fixture.added_torrent
                                else {}
                            )
                            tags_str = fixture.added_torrent["tags"] if fixture.added_torrent else ""
                        tag_list = [t.strip() for t in tags_str.split(",") if t.strip()]
                        return self._send_json(
                            200,
                            {
                                "rid": rid,
                                "full_update": True,
                                "torrents": torrents,
                                "categories": {
                                    fixture.category: {
                                        "name": fixture.category,
                                        "savePath": str(fixture.dl_root),
                                    }
                                },
                                "tags": tag_list,
                                "server_state": {
                                    "connection_status": "connected",
                                    "dl_info_speed": 0,
                                    "up_info_speed": 0,
                                    "free_space_on_disk": 10 * 1024 * 1024 * 1024,
                                },
                            },
                        )
                    if path == "/api/v2/torrents/add" and self.command == "POST":
                        fields, torrent_blob = _parse_add_payload(
                            self.headers.get("Content-Type", ""), body
                        )
                        category = fields.get("category", "")
                        tags = fields.get("tags", "")
                        if (
                            category != fixture.category
                            or not tags
                            or torrent_blob != fixture.torrent_bytes
                        ):
                            return self._send(200, b"Fails.", "text/plain")
                        now_ts = int(time.time())
                        with fixture.lock:
                            fixture.adds.append(
                                {
                                    "hash": fixture.info_hash,
                                    "category": category,
                                    "tags": tags,
                                }
                            )
                            fixture.added_torrent = {
                                "hash": fixture.info_hash,
                                "name": fixture.release_title,
                                "state": "uploading",
                                "progress": 1.0,
                                "size": fixture.mkv_size,
                                "downloaded": fixture.mkv_size,
                                "uploaded": 0,
                                "dlspeed": 0,
                                "upspeed": 0,
                                "ratio": 1.0,
                                "seeding_time": 60,
                                "added_on": now_ts,
                                "completion_on": now_ts,
                                "last_activity": now_ts,
                                "category": category,
                                "tags": tags,
                                "save_path": str(fixture.dl_root),
                                "content_path": str(fixture.mkv_path),
                                "root_path": "",
                                "tracker": f"http://{vb.HOST}:{fixture.port}/announce",
                                "private": False,
                                "amount_left": 0,
                                "has_metadata": True,
                                "files": [
                                    {
                                        "index": 0,
                                        "name": fixture.mkv_path.name,
                                        "size": fixture.mkv_size,
                                        "progress": 1.0,
                                        "priority": 1,
                                    }
                                ],
                            }
                        return self._send(200, b"Ok.", "text/plain")
                    return self._send(404, b"", "text/plain")

                return self._send(404, b"", "text/plain")

            def do_GET(self):
                self._handle()

            def do_POST(self):
                self._handle()

        self.server = ThreadingHTTPServer((vb.HOST, 0), Handler)
        self.port = self.server.server_address[1]
        announce_url = f"http://{vb.HOST}:{self.port}/announce"
        self.torrent_bytes, self.info_hash, self.mkv_size = build_single_file_torrent(
            self.mkv_path, announce_url
        )
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        return self.port

    def stop(self):
        if self.server is not None:
            self.server.shutdown()
            self.server.server_close()
            self.server = None
        if self.thread is not None:
            self.thread.join(timeout=5)
            self.thread = None


def write_tv_ui_config(
    profile_root,
    port,
    auth_token,
    db_path,
    fixture_port,
    indexer_api_key,
    qbit_user,
    qbit_password,
    ffprobe_bin=None,
    ffmpeg_bin=None,
    playback=False,
    movie=False,
):
    q = json.dumps
    data_dir = profile_root / "data"
    tv_root = profile_root / "tv"
    movie_root = profile_root / "movies"
    dl_root = profile_root / "downloads"
    staging_dir = profile_root / "staging"
    for folder in (data_dir, tv_root, movie_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    ffprobe_line = f"ffprobe_bin = {q(ffprobe_bin)}\n" if ffprobe_bin else ""
    allowed_category = MOVIE_CATEGORY if movie else TV_CATEGORY
    movie_category_line = (
        f"movie_download_category = {q(MOVIE_CATEGORY)}\n" if movie else ""
    )
    mediaserver_enabled = "true" if playback else "false"
    mediaserver_ffmpeg_line = (
        f"ffmpeg_bin = {q(ffmpeg_bin)}\n" if playback and ffmpeg_bin else ""
    )
    mediaserver_section = (
        f"\n[mediaserver]\nenable_web_player = true\nenable_dlna = false\n{mediaserver_ffmpeg_line}"
        if playback
        else ""
    )
    config_path = profile_root / "monarr.toml"
    config_path.write_text(
        f"""[general]
data_dir = {q(str(data_dir))}
db_path = {q(str(db_path))}
shutdown_timeout_secs = 5
log_level = "warn"
lock_runtime_mutations = false

[modules]
indexers = true
bt_external = true
usenet = false
media_tv = true
media_movies = true
media_subtitles = false
media_feeds = false
music_catalog = false
book_catalog = false
illustrated_catalog = false
crossseed = false
guardian = false
racer = false
transcode = false
integrity = false
collections = false
policy_sync = false
requests = false
retention = false
notifications = false
live_tv = false
horizon = false
mediaserver = {mediaserver_enabled}
plex = false
web = true
mcp = false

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
enable_torznab_proxy = false
enable_requests_portal = false
enable_seerr_compat = false
assistant_auto_triage = false
assistant_native_incidents = false

[web.usenet_compat]
enabled = false

[storage]
download_roots = [{q(str(dl_root))}]
media_roots = [{q(str(tv_root))}, {q(str(movie_root))}]
staging_dir = {q(str(staging_dir))}
import_mode = "hardlink_or_copy"

[media]
tv_root = {q(str(tv_root))}
movie_root = {q(str(movie_root))}
tv_download_category = {q(TV_CATEGORY)}
{movie_category_line}auto_import_on_complete = true
tv_automation_enabled = false
tv_automation_dry_run = true
movie_automation_enabled = false
metadata_backfill_enabled = false
artwork_sidecar_read = false
artwork_sidecar_write = false
{ffprobe_line}
[clients]
default_backend = "qbittorrent"
sync_interval_secs = 2
auto_reannounce_unregistered = false

[clients.qbittorrent]
id = "pilot-qbit"
mode = "external"
url = {q(f"http://{vb.HOST}:{fixture_port}")}
username = {q(qbit_user)}
password = {q(qbit_password)}
read_only = true
allowed_write_categories = [{q(allowed_category)}]
tuner_enabled = false

[[indexers]]
id = "pilot-torznab"
name = "Pilot Torznab"
kind = "torznab"
url = {q(f"http://{vb.HOST}:{fixture_port}/api")}
api_key = {q(indexer_api_key)}
ignore_env_proxy = true
{mediaserver_section}""",
        encoding="utf-8",
    )
    os.chmod(config_path, 0o600)
    return config_path


def wait_for_tv_modules_running(
    proc, port, auth_token, secrets_and_paths, timeout=20.0, playback=False
):
    """Poll /api/v1/modules until native TV, movies, indexers, and external BT are running."""
    expected_modules = TV_PLAYBACK_MODULES if playback else TV_PILOT_MODULES

    def all_running():
        if proc.poll() is not None:
            raise RuntimeError(f"monarr exited prematurely with status {proc.returncode}")
        status, data, _ = vb.raw_http(
            port,
            "GET",
            "/api/v1/modules",
            headers={"Authorization": f"Bearer {auth_token}"},
        )
        assert status == 200, f"GET /api/v1/modules returned HTTP {status}"
        vb.assert_no_leaks(data, secrets_and_paths)
        payload = json.loads(data.decode("utf-8"))
        by_id = {mod.get("id"): mod for mod in payload.get("modules", [])}
        for mod_id in expected_modules:
            desc = by_id.get(mod_id)
            if not desc:
                return None
            assert desc.get("enabled") is True, f"expected {mod_id} enabled"
            assert desc.get("compiled") is True, f"expected {mod_id} compiled"
            assert desc.get("last_error") is None, f"unexpected {mod_id} last_error"
            state = desc.get("state")
            assert state not in ("disabled", "failed", "error", "stopped"), (
                f"unexpected {mod_id} state: {state}"
            )
            if state != "running":
                return None
        return True

    return vb.wait_for(all_running, timeout=timeout)


def build_tv_node_env(
    base_env,
    base_url,
    auth_token,
    assets_dir=None,
    source_env=None,
    playback_root=None,
    movie=False,
    hls=False,
):
    src = os.environ if source_env is None else source_env
    node_env = vcu.build_node_env(
        base_env,
        base_url,
        auth_token,
        assets_dir=assets_dir,
        source_env=src,
        tv_pilot=True,
    )
    if "PLAYWRIGHT_BROWSERS_PATH" in src:
        node_env["PLAYWRIGHT_BROWSERS_PATH"] = src["PLAYWRIGHT_BROWSERS_PATH"]
    if playback_root is not None:
        media_root = Path(playback_root)
        if not media_root.is_absolute():
            raise ValueError("playback_root must be an absolute path")
        node_env["MONARR_TV_PLAYBACK_ROOT"] = str(media_root)
    else:
        node_env.pop("MONARR_TV_PLAYBACK_ROOT", None)
    if movie:
        node_env["MONARR_PILOT_MOVIE"] = "1"
    else:
        node_env.pop("MONARR_PILOT_MOVIE", None)
    if hls:
        if playback_root is None:
            raise ValueError("hls requires playback_root")
        node_env["MONARR_TV_HLS"] = "1"
    else:
        node_env.pop("MONARR_TV_HLS", None)
    return node_env


def verify_playback_watch_progress(db_path, tv_root):
    db_file = Path(db_path).resolve()
    if not db_file.is_file():
        raise AssertionError("monarr database is missing after playback run")
    resolved_tv_root = str(Path(tv_root).resolve())
    conn = sqlite3.connect(f"{db_file.as_uri()}?mode=ro", uri=True)
    try:
        total_rows = conn.execute("SELECT COUNT(*) FROM watch_progress").fetchone()[0]
        rows = conn.execute(
            """
            SELECT wp.position_secs, mf.path
            FROM watch_progress wp
            JOIN media_files mf ON mf.id = wp.media_file_id
            """
        ).fetchall()
    finally:
        conn.close()

    assert total_rows == 1 and len(rows) == 1, (
        f"expected exactly 1 watch_progress row, observed {total_rows}"
    )
    position_secs, media_file_path = rows[0]
    resolved_media = Path(media_file_path).resolve()
    assert resolved_media.is_file(), "imported playback media file missing on disk"
    assert os.path.commonpath([str(resolved_media), resolved_tv_root]) == resolved_tv_root, (
        "watch_progress media file is outside disposable tv root"
    )
    assert resolved_media.suffix.lower() == ".mp4", "expected imported MP4 media file"
    assert 6.0 <= float(position_secs) <= 18.0, (
        f"expected durable watch_progress position in [6, 18]s, got {position_secs}"
    )


def run_tv_ui_pilot(binary, assets_dir=None, playback=False, movie=False, hls=False):
    if hls and not playback:
        raise ValueError("--hls requires --playback")
    helper = Path(__file__).resolve().with_name("verify_catalog_ui.cjs")
    if not helper.is_file():
        raise RuntimeError("missing verify_catalog_ui.cjs helper")
    node_bin = shutil.which("node")
    if not node_bin:
        raise RuntimeError("node executable is required on PATH")
    ffmpeg_bin = shutil.which("ffmpeg")
    ffprobe_bin = shutil.which("ffprobe")
    if hls and not ffmpeg_bin:
        raise RuntimeError("ffmpeg is required for --playback --hls")

    active_children = []
    fixture = None
    root = None
    try:
        prefix = "monarr-movie-ui-" if movie else "monarr-tv-ui-"
        root, env, cwd = vmc.make_profile_env(prefix)
        dl_root = root / "downloads"
        dl_root.mkdir(mode=0o700, exist_ok=True)
        release_title = MOVIE_RELEASE_TITLE if movie else RELEASE_TITLE
        category = MOVIE_CATEGORY if movie else TV_CATEGORY
        media_filename = f"{release_title}.mp4" if playback else f"{release_title}.mkv"
        media_path = dl_root / media_filename
        if playback:
            create_valid_mp4(media_path, ffmpeg_bin=ffmpeg_bin)
        else:
            create_valid_mkv(media_path, ffmpeg_bin=ffmpeg_bin)
        orig_sha256 = vb.sha256_file(media_path)

        indexer_api_key = secrets.token_hex(20)
        qbit_user = "pilot"
        qbit_password = secrets.token_hex(24)
        fixture = PilotProtocolFixture(
            dl_root,
            media_path,
            indexer_api_key,
            qbit_user,
            qbit_password,
            release_title=release_title,
            category=category,
            movie=movie,
        )
        fixture_port = fixture.start()

        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        cfg_path = write_tv_ui_config(
            root,
            port,
            auth_token,
            db_path,
            fixture_port,
            indexer_api_key,
            qbit_user,
            qbit_password,
            ffprobe_bin=ffprobe_bin,
            ffmpeg_bin=ffmpeg_bin,
            playback=playback,
            movie=movie,
        )
        secrets_and_paths = [
            auth_token,
            indexer_api_key,
            qbit_password,
            fixture.session_cookie,
            str(root),
            str(db_path),
            str(cfg_path),
            str(env["HOME"]),
            str(env["TMPDIR"]),
            str(cwd),
        ]

        proc = vb.boot_monarr(binary, cfg_path, port, env, cwd, active_children)
        wait_for_tv_modules_running(
            proc, port, auth_token, secrets_and_paths, timeout=20.0, playback=playback
        )

        base_url = f"http://{vb.HOST}:{port}"
        playback_root = ((root / "movies") if movie else (root / "tv")).resolve()
        node_env = build_tv_node_env(
            env,
            base_url,
            auth_token,
            assets_dir=assets_dir,
            playback_root=playback_root if playback else None,
            movie=movie,
            hls=hls,
        )
        res = sp.run(
            [node_bin, str(helper)],
            stdin=sp.DEVNULL,
            cwd=str(cwd),
            env=node_env,
            timeout=180 if hls else 120,
        )
        if res.returncode != 0:
            raise RuntimeError(f"verify_catalog_ui.cjs exited with status {res.returncode}")

        vb.stop_monarr(proc, active_children)

        with fixture.lock:
            adds = list(fixture.adds)
            gets = list(fixture.gets)
        assert len(adds) == 1, f"expected 1 client add, observed {len(adds)}"
        assert adds[0]["category"] == category
        assert adds[0]["hash"] == fixture.info_hash
        assert gets == [fixture.torrent_slug], f"unexpected torrent fetches: {len(gets)}"
        assert media_path.is_file() and not media_path.is_symlink()
        assert vb.sha256_file(media_path) == orig_sha256, "original media file was modified or removed"
        if playback:
            verify_playback_watch_progress(db_path, playback_root)

        if movie:
            if hls:
                label = "PASS movie_ui_hls_playback_fixture"
            else:
                label = "PASS movie_ui_playback_fixture" if playback else "PASS movie_ui_pilot_fixture"
        else:
            if hls:
                label = "PASS tv_ui_hls_playback_fixture"
            else:
                label = "PASS tv_ui_playback_fixture" if playback else "PASS tv_ui_pilot_fixture"
        print(label, flush=True)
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


def run_self_tests():
    assert parse_args(["--binary", "/usr/bin/true"]).playback is False
    assert parse_args(["--binary", "/usr/bin/true"]).hls is False
    assert parse_args(["--binary", "/usr/bin/true"]).movie is False
    assert parse_args(["--playback", "--binary", "/usr/bin/true"]).playback is True
    hls_args = parse_args(["--playback", "--hls", "--binary", "/usr/bin/true"])
    assert hls_args.playback is True and hls_args.hls is True
    try:
        parse_args(["--hls", "--binary", "/usr/bin/true"])
        raise AssertionError("expected --hls without --playback to fail")
    except SystemExit:
        pass
    assert parse_args(["--movie", "--binary", "/usr/bin/true"]).movie is True
    movie_playback_args = parse_args(["--movie", "--playback", "--binary", "/usr/bin/true"])
    assert movie_playback_args.movie is True and movie_playback_args.playback is True

    with tempfile.TemporaryDirectory(prefix="monarr-tv-ui-selftest-") as tmp:
        root = Path(tmp)
        dl_root = root / "downloads"
        dl_root.mkdir(mode=0o700)
        mkv_path = dl_root / MKV_FILENAME
        mkv_path.write_bytes(b"\x1a\x45\xdf\xa3" + b"0" * 2048)

        indexer_key = "ephemeral-indexer-key"
        qbit_pass = "ephemeral-qbit-pass"
        fixture = PilotProtocolFixture(dl_root, mkv_path, indexer_key, "pilot", qbit_pass)
        fixture_port = fixture.start()
        try:
            db_path = root / "data" / "monarr.db"
            port = 18081
            token = "ephemeral-web-token"
            cfg_path = write_tv_ui_config(
                root,
                port,
                token,
                db_path,
                fixture_port,
                indexer_key,
                "pilot",
                qbit_pass,
            )
            cfg_text = cfg_path.read_text(encoding="utf-8")
            for expected in (
                "media_tv = true",
                "media_movies = true",
                "indexers = true",
                "bt_external = true",
                "mediaserver = false",
                "enable_ui = true",
                "enable_sonarr_compat = false",
                "enable_radarr_compat = false",
                "metadata_backfill_enabled = false",
                'tv_download_category = "tv"',
                'allowed_write_categories = ["tv"]',
                f'bind_addr = "{vb.HOST}:{port}"',
            ):
                assert expected in cfg_text, f"missing expected config line: {expected}"
            assert "[mediaserver]" not in cfg_text
            assert "tmdb_api_key" not in cfg_text and "tvdb_api_key" not in cfg_text
            assert (cfg_path.stat().st_mode & 0o777) == 0o600

            node_env = build_tv_node_env(
                {
                    "PATH": "/usr/bin:/bin",
                    "MONARR_TV_PLAYBACK_ROOT": "/stale/path",
                    "MONARR_PILOT_MOVIE": "1",
                    "MONARR_TV_HLS": "1",
                },
                f"http://{vb.HOST}:{port}",
                token,
                source_env={},
            )
            assert node_env["MONARR_UI_TV_PILOT"] == "1"
            assert "MONARR_TV_PLAYBACK_ROOT" not in node_env
            assert "MONARR_PILOT_MOVIE" not in node_env
            assert "MONARR_TV_HLS" not in node_env

            playback_cfg_path = write_tv_ui_config(
                root,
                port,
                token,
                db_path,
                fixture_port,
                indexer_key,
                "pilot",
                qbit_pass,
                ffmpeg_bin="/opt/bin/ffmpeg",
                playback=True,
            )
            playback_cfg_text = playback_cfg_path.read_text(encoding="utf-8")
            for expected in (
                "mediaserver = true",
                "[mediaserver]",
                "enable_web_player = true",
                "enable_dlna = false",
                'ffmpeg_bin = "/opt/bin/ffmpeg"',
            ):
                assert expected in playback_cfg_text, f"missing playback config line: {expected}"

            tv_root = (root / "tv").resolve()
            playback_node_env = build_tv_node_env(
                {"PATH": "/usr/bin:/bin"},
                f"http://{vb.HOST}:{port}",
                token,
                source_env={},
                playback_root=tv_root,
            )
            assert playback_node_env["MONARR_UI_TV_PILOT"] == "1"
            assert playback_node_env["MONARR_TV_PLAYBACK_ROOT"] == str(tv_root)
            assert "MONARR_TV_HLS" not in playback_node_env

            hls_node_env = build_tv_node_env(
                {"PATH": "/usr/bin:/bin"},
                f"http://{vb.HOST}:{port}",
                token,
                source_env={"PLAYWRIGHT_BROWSERS_PATH": "/opt/pw-browsers"},
                playback_root=tv_root,
                hls=True,
            )
            assert hls_node_env["MONARR_TV_HLS"] == "1"
            assert hls_node_env["PLAYWRIGHT_BROWSERS_PATH"] == "/opt/pw-browsers"
            try:
                build_tv_node_env(
                    {"PATH": "/usr/bin:/bin"},
                    f"http://{vb.HOST}:{port}",
                    token,
                    source_env={},
                    hls=True,
                )
                raise AssertionError("expected hls=True without playback_root to fail")
            except ValueError:
                pass

            st_bad, _, _ = vb.raw_http(fixture_port, "GET", "/api?t=tvsearch&apikey=wrong")
            assert st_bad == 403
            st_rss, rss_body, _ = vb.raw_http(
                fixture_port, "GET", f"/api?t=tvsearch&apikey={indexer_key}"
            )
            assert st_rss == 200 and RELEASE_TITLE.encode("utf-8") in rss_body
            st_tor, tor_body, _ = vb.raw_http(fixture_port, "GET", "/get/night-ferry-s01e01")
            assert st_tor == 200 and tor_body == fixture.torrent_bytes

            st_login, _, hdrs = vb.raw_http(
                fixture_port,
                "POST",
                "/api/v2/auth/login",
                urlencode({"username": "pilot", "password": qbit_pass}),
                {"Content-Type": "application/x-www-form-urlencoded"},
            )
            assert st_login == 200
            cookie = hdrs["set-cookie"].split(";")[0]

            boundary = "pilotboundary123"
            add_body = (
                f"--{boundary}\r\n"
                'Content-Disposition: form-data; name="category"\r\n\r\n'
                f"{TV_CATEGORY}\r\n"
                f"--{boundary}\r\n"
                'Content-Disposition: form-data; name="tags"\r\n\r\n'
                "monarr-job1\r\n"
                f"--{boundary}\r\n"
                'Content-Disposition: form-data; name="torrents"; filename="pilot.torrent"\r\n'
                "Content-Type: application/x-bittorrent\r\n\r\n"
            ).encode("utf-8") + fixture.torrent_bytes + f"\r\n--{boundary}--\r\n".encode("utf-8")
            st_add, add_resp, _ = vb.raw_http(
                fixture_port,
                "POST",
                "/api/v2/torrents/add",
                add_body,
                {
                    "Cookie": cookie,
                    "Content-Type": f"multipart/form-data; boundary={boundary}",
                },
            )
            assert st_add == 200 and add_resp == b"Ok."

            st_info, info_body, _ = vb.raw_http(
                fixture_port, "GET", "/api/v2/torrents/info", headers={"Cookie": cookie}
            )
            assert st_info == 200
            info_rows = json.loads(info_body.decode("utf-8"))
            assert len(info_rows) == 1
            assert info_rows[0]["hash"] == fixture.info_hash
            assert info_rows[0]["category"] == TV_CATEGORY
            assert info_rows[0]["tags"] == "monarr-job1"

            mp4_path = dl_root / MP4_FILENAME
            mp4_path.write_bytes(b"\x00\x00\x00\x18ftypmp42" + b"0" * 2048)
            mp4_fixture = PilotProtocolFixture(dl_root, mp4_path, indexer_key, "pilot", qbit_pass)
            mp4_port = mp4_fixture.start()
            try:
                st_login_mp4, _, hdrs_mp4 = vb.raw_http(
                    mp4_port,
                    "POST",
                    "/api/v2/auth/login",
                    urlencode({"username": "pilot", "password": qbit_pass}),
                    {"Content-Type": "application/x-www-form-urlencoded"},
                )
                assert st_login_mp4 == 200
                mp4_cookie = hdrs_mp4["set-cookie"].split(";")[0]
                mp4_add_body = (
                    f"--{boundary}\r\n"
                    'Content-Disposition: form-data; name="category"\r\n\r\n'
                    f"{TV_CATEGORY}\r\n"
                    f"--{boundary}\r\n"
                    'Content-Disposition: form-data; name="tags"\r\n\r\n'
                    "monarr-job2\r\n"
                    f"--{boundary}\r\n"
                    'Content-Disposition: form-data; name="torrents"; filename="pilot.torrent"\r\n'
                    "Content-Type: application/x-bittorrent\r\n\r\n"
                ).encode("utf-8") + mp4_fixture.torrent_bytes + f"\r\n--{boundary}--\r\n".encode("utf-8")
                st_add_mp4, add_resp_mp4, _ = vb.raw_http(
                    mp4_port,
                    "POST",
                    "/api/v2/torrents/add",
                    mp4_add_body,
                    {
                        "Cookie": mp4_cookie,
                        "Content-Type": f"multipart/form-data; boundary={boundary}",
                    },
                )
                assert st_add_mp4 == 200 and add_resp_mp4 == b"Ok."
                st_files, files_body, _ = vb.raw_http(
                    mp4_port,
                    "GET",
                    f"/api/v2/torrents/files?hash={mp4_fixture.info_hash}",
                    headers={"Cookie": mp4_cookie},
                )
                assert st_files == 200
                file_rows = json.loads(files_body.decode("utf-8"))
                assert len(file_rows) == 1 and file_rows[0]["name"] == MP4_FILENAME
            finally:
                mp4_fixture.stop()

            imported_mp4 = tv_root / "Night Ferry" / "Season 01" / MP4_FILENAME
            imported_mp4.parent.mkdir(parents=True, exist_ok=True)
            imported_mp4.write_bytes(b"\x00\x00\x00\x18ftypmp42" + b"0" * 2048)
            db_path.parent.mkdir(parents=True, exist_ok=True)
            conn = sqlite3.connect(str(db_path))
            try:
                conn.execute(
                    "CREATE TABLE media_files (id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE)"
                )
                conn.execute(
                    "CREATE TABLE watch_progress ("
                    "media_file_id TEXT NOT NULL, profile_name TEXT NOT NULL, "
                    "position_secs REAL NOT NULL, duration_secs REAL NOT NULL, "
                    "completed INTEGER NOT NULL, updated_at TEXT NOT NULL, "
                    "PRIMARY KEY (media_file_id, profile_name))"
                )
                conn.execute(
                    "INSERT INTO media_files (id, path) VALUES (?, ?)",
                    ("mf-1", str(imported_mp4)),
                )
                conn.execute(
                    "INSERT INTO watch_progress "
                    "(media_file_id, profile_name, position_secs, duration_secs, completed, updated_at) "
                    "VALUES (?, ?, ?, ?, ?, ?)",
                    ("mf-1", "default", 12.0, 24.0, 0, "2026-01-01T00:00:00Z"),
                )
                conn.commit()
            finally:
                conn.close()
            verify_playback_watch_progress(db_path, tv_root)

            movie_cfg_path = write_tv_ui_config(
                root,
                port,
                token,
                db_path,
                fixture_port,
                indexer_key,
                "pilot",
                qbit_pass,
                playback=True,
                movie=True,
            )
            movie_cfg_text = movie_cfg_path.read_text(encoding="utf-8")
            for expected in (
                'movie_download_category = "movies"',
                'allowed_write_categories = ["movies"]',
                "mediaserver = true",
            ):
                assert expected in movie_cfg_text, f"missing movie config line: {expected}"
            assert 'allowed_write_categories = ["tv"]' not in movie_cfg_text

            movie_root = (root / "movies").resolve()
            movie_node_env = build_tv_node_env(
                {"PATH": "/usr/bin:/bin"},
                f"http://{vb.HOST}:{port}",
                token,
                source_env={},
                movie=True,
            )
            assert movie_node_env["MONARR_UI_TV_PILOT"] == "1"
            assert movie_node_env["MONARR_PILOT_MOVIE"] == "1"
            assert "MONARR_TV_PLAYBACK_ROOT" not in movie_node_env

            movie_playback_env = build_tv_node_env(
                {"PATH": "/usr/bin:/bin"},
                f"http://{vb.HOST}:{port}",
                token,
                source_env={},
                playback_root=movie_root,
                movie=True,
            )
            assert movie_playback_env["MONARR_PILOT_MOVIE"] == "1"
            assert movie_playback_env["MONARR_TV_PLAYBACK_ROOT"] == str(movie_root)

            movie_mp4_path = dl_root / MOVIE_MP4_FILENAME
            movie_mp4_path.write_bytes(b"\x00\x00\x00\x18ftypmp42" + b"0" * 2048)
            movie_fixture = PilotProtocolFixture(
                dl_root,
                movie_mp4_path,
                indexer_key,
                "pilot",
                qbit_pass,
                release_title=MOVIE_RELEASE_TITLE,
                category=MOVIE_CATEGORY,
                movie=True,
            )
            movie_port = movie_fixture.start()
            try:
                st_caps, caps_body, _ = vb.raw_http(
                    movie_port, "GET", f"/api?t=caps&apikey={indexer_key}"
                )
                assert st_caps == 200 and b'id="2040"' in caps_body
                st_wrong_t, _, _ = vb.raw_http(
                    movie_port, "GET", f"/api?t=tvsearch&apikey={indexer_key}"
                )
                assert st_wrong_t == 400
                st_m_rss, m_rss_body, _ = vb.raw_http(
                    movie_port, "GET", f"/api?t=movie&cat=2000,2040&apikey={indexer_key}"
                )
                assert st_m_rss == 200 and MOVIE_RELEASE_TITLE.encode("utf-8") in m_rss_body
                assert b'name="category" value="2040"' in m_rss_body
                st_m_search, m_search_body, _ = vb.raw_http(
                    movie_port, "GET", f"/api?t=search&cat=2000&apikey={indexer_key}"
                )
                assert st_m_search == 200 and MOVIE_RELEASE_TITLE.encode("utf-8") in m_search_body
                st_m_tor, m_tor_body, _ = vb.raw_http(
                    movie_port, "GET", "/get/glass-harbor-2023"
                )
                assert st_m_tor == 200 and m_tor_body == movie_fixture.torrent_bytes

                st_m_login, _, hdrs_m = vb.raw_http(
                    movie_port,
                    "POST",
                    "/api/v2/auth/login",
                    urlencode({"username": "pilot", "password": qbit_pass}),
                    {"Content-Type": "application/x-www-form-urlencoded"},
                )
                assert st_m_login == 200
                m_cookie = hdrs_m["set-cookie"].split(";")[0]

                bad_cat_body = (
                    f"--{boundary}\r\n"
                    'Content-Disposition: form-data; name="category"\r\n\r\n'
                    f"{TV_CATEGORY}\r\n"
                    f"--{boundary}\r\n"
                    'Content-Disposition: form-data; name="tags"\r\n\r\n'
                    "monarr-job-bad\r\n"
                    f"--{boundary}\r\n"
                    'Content-Disposition: form-data; name="torrents"; filename="pilot.torrent"\r\n'
                    "Content-Type: application/x-bittorrent\r\n\r\n"
                ).encode("utf-8") + movie_fixture.torrent_bytes + f"\r\n--{boundary}--\r\n".encode("utf-8")
                st_bad_cat, bad_cat_resp, _ = vb.raw_http(
                    movie_port,
                    "POST",
                    "/api/v2/torrents/add",
                    bad_cat_body,
                    {
                        "Cookie": m_cookie,
                        "Content-Type": f"multipart/form-data; boundary={boundary}",
                    },
                )
                assert st_bad_cat == 200 and bad_cat_resp == b"Fails."

                m_add_body = (
                    f"--{boundary}\r\n"
                    'Content-Disposition: form-data; name="category"\r\n\r\n'
                    f"{MOVIE_CATEGORY}\r\n"
                    f"--{boundary}\r\n"
                    'Content-Disposition: form-data; name="tags"\r\n\r\n'
                    "monarr-job-movie\r\n"
                    f"--{boundary}\r\n"
                    'Content-Disposition: form-data; name="torrents"; filename="pilot.torrent"\r\n'
                    "Content-Type: application/x-bittorrent\r\n\r\n"
                ).encode("utf-8") + movie_fixture.torrent_bytes + f"\r\n--{boundary}--\r\n".encode("utf-8")
                st_m_add, m_add_resp, _ = vb.raw_http(
                    movie_port,
                    "POST",
                    "/api/v2/torrents/add",
                    m_add_body,
                    {
                        "Cookie": m_cookie,
                        "Content-Type": f"multipart/form-data; boundary={boundary}",
                    },
                )
                assert st_m_add == 200 and m_add_resp == b"Ok."
                st_m_info, m_info_body, _ = vb.raw_http(
                    movie_port, "GET", "/api/v2/torrents/info", headers={"Cookie": m_cookie}
                )
                assert st_m_info == 200
                m_info_rows = json.loads(m_info_body.decode("utf-8"))
                assert len(m_info_rows) == 1
                assert m_info_rows[0]["hash"] == movie_fixture.info_hash
                assert m_info_rows[0]["category"] == MOVIE_CATEGORY
                assert m_info_rows[0]["name"] == MOVIE_RELEASE_TITLE
            finally:
                movie_fixture.stop()

            movie_db_path = root / "data" / "movie-selftest.db"
            imported_movie_mp4 = movie_root / "Glass Harbor (2023)" / MOVIE_MP4_FILENAME
            imported_movie_mp4.parent.mkdir(parents=True, exist_ok=True)
            imported_movie_mp4.write_bytes(b"\x00\x00\x00\x18ftypmp42" + b"0" * 2048)
            m_conn = sqlite3.connect(str(movie_db_path))
            try:
                m_conn.execute(
                    "CREATE TABLE media_files (id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE)"
                )
                m_conn.execute(
                    "CREATE TABLE watch_progress ("
                    "media_file_id TEXT NOT NULL, profile_name TEXT NOT NULL, "
                    "position_secs REAL NOT NULL, duration_secs REAL NOT NULL, "
                    "completed INTEGER NOT NULL, updated_at TEXT NOT NULL, "
                    "PRIMARY KEY (media_file_id, profile_name))"
                )
                m_conn.execute(
                    "INSERT INTO media_files (id, path) VALUES (?, ?)",
                    ("mf-movie-1", str(imported_movie_mp4)),
                )
                m_conn.execute(
                    "INSERT INTO watch_progress "
                    "(media_file_id, profile_name, position_secs, duration_secs, completed, updated_at) "
                    "VALUES (?, ?, ?, ?, ?, ?)",
                    ("mf-movie-1", "default", 12.0, 24.0, 0, "2026-01-01T00:00:00Z"),
                )
                m_conn.commit()
            finally:
                m_conn.close()
            verify_playback_watch_progress(movie_db_path, movie_root)
        finally:
            fixture.stop()

    print("PASS tv_ui_pilot_fixture_self_test", flush=True)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    os.umask(0o077)
    if args.self_test:
        run_self_tests()
        return 0
    binary = vb.validate_environment(args.binary)
    assets_dir = vcu.validate_assets_dir(args.assets)
    run_tv_ui_pilot(
        binary,
        assets_dir=assets_dir,
        playback=args.playback,
        movie=args.movie,
        hls=args.hls,
    )
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
