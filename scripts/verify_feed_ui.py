#!/usr/bin/env python3
"""Offline P14 feed archive verification driver for scripts/verify_feed_ui.cjs.

Usage:
    python3 scripts/verify_feed_ui.py --binary /absolute/path/to/monarr [--assets /path/to/assets] [--live-revoke | --auto-hls]
    python3 scripts/verify_feed_ui.py --self-test
"""

import argparse
import contextlib
import copy
import hashlib
import io
import json
import os
import re
import secrets
import shutil
import sqlite3
import subprocess as sp
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_catalog_ui as vcu
import verify_feed_playback as vfp
import verify_music_catalog as vmc
import verify_tv_ui as vtu

FEED_ID = "rss-feed-atlas-podcast"
FEED_ITEM_ID = "rss-item-harbor-echo"
CATALOG_ITEM_ID = "feed-catalog-atlas-podcast"
MEDIA_FILE_ID = "feed-file-harbor-echo"
FEED_TITLE = "Atlas Podcast"
EPISODE_TITLE = "Harbor Echo"
SYNTHETIC_FEED_URL = "https://feeds.example.invalid/atlas-podcast.xml"
SYNTHETIC_MEDIA_URL = "https://feeds.example.invalid/media/harbor-echo.mp4"
SYNTHETIC_MKV_MEDIA_URL = "https://feeds.example.invalid/media/harbor-echo.mkv"
MKV_MIME_TYPE = "video/x-matroska"
AUTO_HLS_DURATION_SECS = 20
CAPTION_TEXT = "Harbor caption"
MIN_MKV_BYTES = 1025


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Isolated disposable P14 feed archive verification driver."
    )
    parser.add_argument("--binary", help="Absolute path to local monarr executable.")
    parser.add_argument(
        "--assets",
        default=None,
        help="Optional directory path for UI JS/WASM assets.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline unit checks without booting monarr.",
    )
    mode_group = parser.add_mutually_exclusive_group()
    mode_group.add_argument(
        "--live-revoke",
        action="store_true",
        help="Also verify live feed root revocation while WebKit HLS playback is active.",
    )
    mode_group.add_argument(
        "--auto-hls",
        action="store_true",
        help="Verify automatic HLS remux playback and sidecar captions using a synthetic Matroska (.mkv) archive.",
    )
    parser.add_argument(
        "--revoke-duration", type=int, choices=(24, 70),
        help="Use the short diagnostic clip or the longer control for --live-revoke.",
    )
    args = parser.parse_args(argv)
    if args.revoke_duration is not None and not args.live_revoke:
        parser.error("--revoke-duration requires --live-revoke")
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    return args


def write_feed_ui_config(
    profile_root,
    port,
    auth_token,
    db_path,
    feeds_root,
    ffmpeg_bin=None,
    config_name="monarr.toml",
):
    q = json.dumps
    data_dir = profile_root / "data"
    dl_root = profile_root / "downloads"
    staging_dir = profile_root / "staging"
    for folder in (data_dir, feeds_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, parents=True, exist_ok=True)
        os.chmod(folder, 0o700)

    ffmpeg_line = f"ffmpeg_bin = {q(ffmpeg_bin)}\n" if ffmpeg_bin else ""
    config_path = profile_root / config_name
    config_path.write_text(
        f"""[general]
data_dir = {q(str(data_dir))}
db_path = {q(str(db_path))}
shutdown_timeout_secs = 5
log_level = "warn"
lock_runtime_mutations = false

[modules]
indexers = false
bt_external = false
usenet = false
media_tv = false
media_movies = false
media_subtitles = false
media_feeds = true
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
mediaserver = true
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
enable_requests_portal = false
enable_seerr_compat = false
assistant_auto_triage = false
assistant_native_incidents = false

[storage]
download_roots = [{q(str(dl_root))}]
media_roots = [{q(str(feeds_root))}]
staging_dir = {q(str(staging_dir))}

[arr.feeds]
root_path = {q(str(feeds_root))}

[mediaserver]
enable_web_player = true
enable_dlna = false
{ffmpeg_line}
[media]
auto_import_on_complete = false
tv_automation_enabled = false
movie_automation_enabled = false
""",
        encoding="utf-8",
    )
    os.chmod(config_path, 0o600)
    return config_path


def run_db_migrate_check(binary, cfg_path, env, cwd):
    for subcmd in (["db", "check"], ["db", "checkpoint"]):
        sp.run(
            [binary, "-c", str(cfg_path), *subcmd],
            env=env,
            cwd=str(cwd),
            stdin=sp.DEVNULL,
            stdout=sp.PIPE,
            stderr=sp.PIPE,
            timeout=25,
            check=True,
        )


def create_auto_hls_mkv(dest_path, ffmpeg_bin=None, duration_secs=AUTO_HLS_DURATION_SECS):
    """Generate a deterministic 640x360 24fps H264/AAC 2ch Matroska (.mkv) with 2s keyframes."""
    ffmpeg = ffmpeg_bin or shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg is required for synthetic Matroska (.mkv) generation")
    sp.run(
        [
            ffmpeg,
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            str(duration_secs),
            "-c:v",
            "libx264",
            "-threads",
            "2",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "veryfast",
            "-g",
            "48",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-b:a",
            "128k",
            str(dest_path),
        ],
        stdin=sp.DEVNULL,
        stdout=sp.DEVNULL,
        stderr=sp.DEVNULL,
        timeout=60,
        check=True,
    )
    if not dest_path.is_file() or dest_path.stat().st_size < MIN_MKV_BYTES:
        raise RuntimeError("generated MKV is missing or below minimum size")
    return dest_path


def write_sidecar_caption(media_path, caption_text=CAPTION_TEXT):
    """Write a deterministic .en.vtt sidecar caption visible from 0.2s to 14s."""
    caption_path = media_path.with_name(f"{media_path.stem}.en.vtt")
    caption_path.write_text(
        f"WEBVTT\n\n00:00:00.200 --> 00:00:14.000\n{caption_text}\n",
        encoding="utf-8",
    )
    os.chmod(caption_path, 0o600)
    return caption_path


def compute_media_revision(media_path):
    """Return (size_bytes, dev, ino, sha256_bytes, stat_token) matching monarr-db revision.rs."""
    st = os.lstat(media_path)
    stat_token = (
        f"{st.st_dev}:{st.st_ino}:{st.st_size}:"
        f"{st.st_ctime_ns // 1_000_000_000}:{st.st_ctime_ns % 1_000_000_000}:"
        f"{st.st_mtime_ns // 1_000_000_000}:{st.st_mtime_ns % 1_000_000_000}"
    )
    digest = hashlib.sha256(Path(media_path).read_bytes()).digest()
    return st.st_size, st.st_dev, st.st_ino, digest, stat_token


def seed_feed_archive(
    db_path,
    feeds_root,
    media_path,
    *,
    mime_type="video/mp4",
    media_url=SYNTHETIC_MEDIA_URL,
):
    vb.assert_no_sqlite_sidecars(db_path, context="before feed archive seed")
    size_bytes, dev, ino, sha256_digest, stat_token = compute_media_revision(media_path)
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
            ) VALUES (?, 'channel_feed', ?, 2026, NULL, 1, 'default', ?, 'available', '{}', ?, ?)
            """,
            (CATALOG_ITEM_ID, FEED_TITLE, str(feeds_root), now, now),
        )
        conn.execute(
            """
            INSERT INTO media_files (
                id, catalog_item_id, path, size_bytes, dev, ino,
                quality_label, score, source_info_hash, imported_at, superseded
            ) VALUES (?, ?, ?, ?, ?, ?, '1080p', 0, NULL, ?, 0)
            """,
            (MEDIA_FILE_ID, CATALOG_ITEM_ID, str(media_path), size_bytes, dev, ino, now),
        )
        conn.execute(
            """
            INSERT INTO media_file_revisions (media_file_id, sha256, stat_token)
            VALUES (?, ?, ?)
            """,
            (MEDIA_FILE_ID, sha256_digest, stat_token),
        )
        conn.execute(
            """
            INSERT INTO rss_feeds (
                id, title, feed_url, feed_kind, enabled, output_root,
                folder_template, filename_template, catalog_item_id,
                poll_interval_secs, last_polled_at, created_at, updated_at
            ) VALUES (?, ?, ?, 'podcast', 0, ?, '{channel}', '{title}', ?, 86400, ?, ?, ?)
            """,
            (
                FEED_ID,
                FEED_TITLE,
                SYNTHETIC_FEED_URL,
                str(feeds_root),
                CATALOG_ITEM_ID,
                now,
                now,
                now,
            ),
        )
        conn.execute(
            """
            INSERT INTO rss_feed_items (
                id, feed_id, item_guid, title, media_url, mime_type,
                expected_bytes, published_at, status, retry_count,
                media_file_id, file_path, file_size_bytes, downloaded_at,
                created_at, updated_at
            ) VALUES (?, ?, 'atlas-podcast-harbor-echo-001', ?, ?, ?, ?, ?, 'downloaded', 0, ?, ?, ?, ?, ?, ?)
            """,
            (
                FEED_ITEM_ID,
                FEED_ID,
                EPISODE_TITLE,
                media_url,
                mime_type,
                size_bytes,
                now,
                MEDIA_FILE_ID,
                str(media_path),
                size_bytes,
                now,
                now,
                now,
            ),
        )
        conn.commit()
    finally:
        conn.close()
    vb.assert_no_sqlite_sidecars(db_path, context="after feed archive seed")


def build_feed_node_env(
    base_env,
    assets_dir=None,
    source_env=None,
    *,
    live_revoke=False,
    revoke_fd=None,
    auto_hls=False,
):
    if live_revoke and auto_hls:
        raise ValueError("live_revoke and auto_hls are mutually exclusive")
    src = os.environ if source_env is None else source_env
    node_env = dict(base_env)
    for key in ("NODE_PATH", "CHROME_BIN", "PLAYWRIGHT_BROWSERS_PATH"):
        if key in src:
            node_env[key] = src[key]
    for key in ("MONARR_TEST_URL", "MONARR_TEST_TOKEN"):
        node_env.pop(key, None)
    if assets_dir is not None:
        node_env["MONARR_TEST_ASSETS"] = assets_dir
    else:
        node_env.pop("MONARR_TEST_ASSETS", None)
    node_env["MONARR_FEED_FILE_ID"] = MEDIA_FILE_ID
    node_env["MONARR_FEED_TITLE"] = FEED_TITLE
    node_env["MONARR_EPISODE_TITLE"] = EPISODE_TITLE
    if live_revoke:
        if revoke_fd is None:
            raise ValueError("revoke_fd is required when live_revoke is True")
        node_env["MONARR_FEED_LIVE_REVOKE"] = "1"
        node_env["MONARR_REVOKE_FD"] = str(revoke_fd)
    else:
        node_env.pop("MONARR_FEED_LIVE_REVOKE", None)
        node_env.pop("MONARR_REVOKE_FD", None)
    if auto_hls:
        node_env["MONARR_FEED_AUTO_HLS"] = "1"
    else:
        node_env.pop("MONARR_FEED_AUTO_HLS", None)
    return node_env


def _assert_authenticated_feed_get(
    port,
    path,
    auth_token,
    leaks,
    *,
    owned_id,
    redacted_field,
    expected_value,
    redacted_placeholder,
    raw_http_fn=None,
):
    http_fn = vb.raw_http if raw_http_fn is None else raw_http_fn
    status, data, _ = http_fn(
        port,
        "GET",
        path,
        headers={"Authorization": f"Bearer {auth_token}"},
    )
    assert status == 200, f"GET {path} returned HTTP {status}, expected 200"
    assert vb.SQLITE_MAGIC not in data, "API response leaked SQLite bytes"
    payload = json.loads(data.decode("utf-8"))
    assert isinstance(payload, dict), f"GET {path} expected JSON object"
    items = payload.get("items")
    assert isinstance(items, list), f"GET {path} expected items list"

    matched = [row for row in items if isinstance(row, dict) and row.get("id") == owned_id]
    assert len(matched) == 1, f"expected 1 owned row ({owned_id}) in {path}, got {len(matched)}"
    assert matched[0].get(redacted_field) == expected_value, (
        f"GET {path} owned row {owned_id} {redacted_field} mismatch"
    )

    redacted_payload = copy.deepcopy(payload)
    for row in redacted_payload["items"]:
        if isinstance(row, dict) and row.get("id") == owned_id:
            row[redacted_field] = redacted_placeholder
    redacted_bytes = json.dumps(redacted_payload, ensure_ascii=False).encode("utf-8")
    vb.assert_no_leaks(redacted_bytes, leaks)
    return payload


ALLOWED_BROWSER_PHASES = frozenset(
    {
        "launch_browser",
        "install_isolation",
        "open_library",
        "open_find_add",
        "find_add_dialog",
        "open_direct_entry",
        "direct_music_create",
        "detail_drawer_open",
        "add_edition_node",
        "add_track_node",
        "toggle_monitor",
        "verify_api",
        "verify_reload",
        "toggle_remonitor",
        "direct_tv_create",
        "series_detail_open",
        "add_tv_episode",
        "interactive_search",
        "review_approved_release",
        "grab_release",
        "poll_provenance",
        "playback_prepare",
        "playback_open",
        "playback_hls_start",
        "playback_range_check",
        "playback_seek_captions",
        "playback_seek_into_cue",
        "playback_subtitle_picker",
        "playback_cue_before_seek",
        "playback_seek_ranges",
        "playback_seek_landing",
        "playback_cue_after_seek",
        "playback_progress_save",
        "playback_hls_stop",
        "playback_resume",
        "done",
        "unknown",
    }
)


def extract_safe_browser_phase(stderr_text):
    if not isinstance(stderr_text, str):
        return "unknown"
    match = re.search(
        r"\bFAIL\s+verify_catalog_ui\b[^\r\n]*?\bphase=([a-z0-9_]{1,64})\b",
        stderr_text,
    )
    if not match:
        return "unknown"
    phase = match.group(1)
    return phase if phase in ALLOWED_BROWSER_PHASES else "unknown"


def redacted_excepthook(kind, value, tb):
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        vb.redacted_excepthook(kind, value, tb)
    line = buf.getvalue().rstrip("\r\n")
    msg = str(value) if value is not None else ""
    match = re.search(r"\bphase=([a-z0-9_]{1,64})\b", msg)
    phase = (
        extract_safe_browser_phase(f"FAIL verify_catalog_ui phase={match.group(1)}")
        if match
        else "unknown"
    )
    if phase != "unknown":
        print(f"{line} phase={phase}", flush=True)
    else:
        print(line, flush=True)


def verify_authenticated_feed_api_and_ranges(
    port,
    auth_token,
    media_bytes,
    leaks,
    expected_output_root,
    expected_file_path,
    *,
    expected_content_type=None,
    expected_hls_mode=None,
    raw_http_fn=None,
):
    http_fn = vb.raw_http if raw_http_fn is None else raw_http_fn
    assert http_fn(port, "GET", "/api/v1/feeds/rss")[0] == 401
    assert http_fn(port, "GET", "/api/v1/feeds/rss/items?status=downloaded")[0] == 401
    assert http_fn(port, "GET", f"/media/Videos/{MEDIA_FILE_ID}/stream")[0] == 401
    assert http_fn(port, "GET", f"/media/Videos/{MEDIA_FILE_ID}/media-info")[0] == 401

    feeds_resp = _assert_authenticated_feed_get(
        port,
        "/api/v1/feeds/rss",
        auth_token,
        leaks,
        owned_id=FEED_ID,
        redacted_field="output_root",
        expected_value=expected_output_root,
        redacted_placeholder="[REDACTED_OUTPUT_ROOT]",
        raw_http_fn=http_fn,
    )
    feed_rows = feeds_resp.get("items", [])
    matched_feeds = [f for f in feed_rows if f.get("id") == FEED_ID]
    assert len(matched_feeds) == 1, f"expected seeded feed in /api/v1/feeds/rss, got {len(matched_feeds)}"
    assert matched_feeds[0].get("title") == FEED_TITLE
    assert matched_feeds[0].get("enabled") is False
    assert matched_feeds[0].get("output_root") == expected_output_root

    items_resp = _assert_authenticated_feed_get(
        port,
        "/api/v1/feeds/rss/items?status=downloaded",
        auth_token,
        leaks,
        owned_id=FEED_ITEM_ID,
        redacted_field="file_path",
        expected_value=expected_file_path,
        redacted_placeholder="[REDACTED_FILE_PATH]",
        raw_http_fn=http_fn,
    )
    item_rows = items_resp.get("items", [])
    matched_items = [it for it in item_rows if it.get("id") == FEED_ITEM_ID]
    assert len(matched_items) == 1, (
        f"expected seeded item in /api/v1/feeds/rss/items?status=downloaded, got {len(matched_items)}"
    )
    item = matched_items[0]
    assert item.get("feed_id") == FEED_ID
    assert item.get("title") == EPISODE_TITLE
    assert item.get("status") == "downloaded"
    assert item.get("media_file_id") == MEDIA_FILE_ID
    assert item.get("file_path") == expected_file_path

    if expected_content_type is not None:
        st_200, body_200, hdrs_200 = http_fn(
            port,
            "GET",
            f"/media/Videos/{MEDIA_FILE_ID}/stream",
            headers={"Authorization": f"Bearer {auth_token}"},
        )
        assert st_200 == 200, f"expected 200 OK, got HTTP {st_200}"
        assert body_200 == media_bytes, "full stream byte mismatch"
        ct_200 = hdrs_200.get("content-type", "").split(";")[0].strip().lower()
        assert ct_200 == expected_content_type, (
            f"expected content-type {expected_content_type!r}, got {ct_200!r}"
        )

    total = len(media_bytes)
    range_end = min(1023, total - 1)
    st_206, body_206, hdrs_206 = http_fn(
        port,
        "GET",
        f"/media/Videos/{MEDIA_FILE_ID}/stream",
        headers={
            "Authorization": f"Bearer {auth_token}",
            "Range": f"bytes=0-{range_end}",
        },
    )
    assert st_206 == 206, f"expected 206 Partial Content, got HTTP {st_206}"
    assert body_206 == media_bytes[: range_end + 1], "206 byte range mismatch"
    assert hdrs_206.get("content-range") == f"bytes 0-{range_end}/{total}"
    if expected_content_type is not None:
        ct_206 = hdrs_206.get("content-type", "").split(";")[0].strip().lower()
        assert ct_206 == expected_content_type, (
            f"expected 206 content-type {expected_content_type!r}, got {ct_206!r}"
        )

    st_416, body_416, hdrs_416 = http_fn(
        port,
        "GET",
        f"/media/Videos/{MEDIA_FILE_ID}/stream",
        headers={
            "Authorization": f"Bearer {auth_token}",
            "Range": f"bytes={total + 1024}-",
        },
    )
    assert st_416 == 416, f"expected 416 Range Not Satisfiable, got HTTP {st_416}"
    vb.assert_no_leaks(body_416, leaks)
    assert hdrs_416.get("content-range") == f"bytes */{total}"

    if expected_hls_mode is not None:
        st_info, body_info, _ = http_fn(
            port,
            "GET",
            f"/media/Videos/{MEDIA_FILE_ID}/media-info",
            headers={"Authorization": f"Bearer {auth_token}"},
        )
        assert st_info == 200, f"GET media-info returned HTTP {st_info}, expected 200"
        vb.assert_no_leaks(body_info, leaks)
        info_json = json.loads(body_info.decode("utf-8"))
        assert info_json.get("id") == MEDIA_FILE_ID, "media-info id mismatch"
        assert info_json.get("web_player_enabled") is True, "web_player_enabled must be true"
        playback = info_json.get("playback")
        assert isinstance(playback, dict), "media-info missing playback summary"
        assert playback.get("direct_mp4") is False, (
            f"expected playback.direct_mp4=False, got {playback.get('direct_mp4')!r}"
        )
        assert playback.get("hls") == expected_hls_mode, (
            f"expected playback.hls={expected_hls_mode!r}, got {playback.get('hls')!r}"
        )


def _validate_safe_hls_path(raw_path, expected_prefix, leaks):
    assert isinstance(raw_path, str) and raw_path.startswith(expected_prefix), (
        f"unexpected HLS path prefix: {raw_path!r}"
    )
    assert "?" not in raw_path and "#" not in raw_path and ".." not in raw_path, (
        f"unsafe HLS path: {raw_path!r}"
    )
    vb.assert_no_leaks(raw_path.encode("utf-8"), leaks)
    return raw_path


def verify_live_feed_revoke(
    port,
    auth_token,
    denied_root,
    ready_info,
    leaks,
    *,
    raw_http_fn=None,
    sleep_fn=None,
):
    http_fn = vb.raw_http if raw_http_fn is None else raw_http_fn
    sleeper = time.sleep if sleep_fn is None else sleep_fn

    assert isinstance(ready_info, dict), "READY_FOR_LIVE_REVOKE payload must be a JSON object"
    hls_session_id = ready_info.get("hls_session_id")
    assert isinstance(hls_session_id, str) and hls_session_id.strip(), (
        "READY_FOR_LIVE_REVOKE missing hls_session_id"
    )
    hls_prefix = f"/media/Videos/{MEDIA_FILE_ID}/hls/"
    master_url = _validate_safe_hls_path(ready_info.get("master_url"), hls_prefix, leaks)
    next_segment_url = _validate_safe_hls_path(
        ready_info.get("next_segment_url"), hls_prefix, leaks
    )

    patch_payload = json.dumps(
        {
            "arr": {
                "feeds": {
                    "root_path": str(denied_root),
                    "allowed_output_roots": [],
                }
            }
        }
    ).encode("utf-8")
    patch_status, patch_body, _ = http_fn(
        port,
        "PATCH",
        "/api/v1/config",
        body=patch_payload,
        headers={
            "Authorization": f"Bearer {auth_token}",
            "Content-Type": "application/json",
        },
    )
    if patch_status != 200:
        raise RuntimeError(
            f"PATCH /api/v1/config returned HTTP {patch_status}; "
            "live feed root patching unsupported or rejected"
        )
    assert vb.SQLITE_MAGIC not in patch_body, "PATCH /api/v1/config leaked SQLite bytes"
    assert auth_token.encode("utf-8") not in patch_body, "PATCH /api/v1/config leaked auth token"
    patch_json = json.loads(patch_body.decode("utf-8"))
    feeds_cfg = patch_json.get("arr", {}).get("feeds", {})
    assert feeds_cfg.get("root_path") == str(denied_root), (
        "PATCH /api/v1/config did not update arr.feeds.root_path"
    )
    assert feeds_cfg.get("allowed_output_roots") == [], (
        "PATCH /api/v1/config did not clear arr.feeds.allowed_output_roots"
    )

    auth_headers = {"Authorization": f"Bearer {auth_token}"}
    drain_deadline = time.monotonic() + 10.0
    session_drained = False
    while True:
        sess_status, sess_body, _ = http_fn(
            port,
            "GET",
            "/media/hls/sessions",
            headers=auth_headers,
        )
        assert sess_status == 200, f"GET /media/hls/sessions failed with HTTP {sess_status}"
        vb.assert_no_leaks(sess_body, leaks)
        sess_json = json.loads(sess_body.decode("utf-8"))
        sessions = sess_json if isinstance(sess_json, list) else sess_json.get("sessions", [])
        if not any(isinstance(s, dict) and s.get("session_id") == hls_session_id for s in sessions):
            session_drained = True
            break
        if time.monotonic() >= drain_deadline:
            break
        sleeper(0.2)
    assert session_drained, "active HLS session/child slot was not drained after live root revoke"

    protected_probes = [
        ("media_stream", f"/media/Videos/{MEDIA_FILE_ID}/stream", auth_headers),
        (
            "media_range",
            f"/media/Videos/{MEDIA_FILE_ID}/stream",
            {"Authorization": f"Bearer {auth_token}", "Range": "bytes=0-1023"},
        ),
        ("media_info", f"/media/Videos/{MEDIA_FILE_ID}/media-info", auth_headers),
        ("hls_playlist", master_url, auth_headers),
        ("hls_next_segment", next_segment_url, auth_headers),
    ]
    for label, path, hdrs in protected_probes:
        st, body, _ = http_fn(port, "GET", path, headers=hdrs)
        assert st == 403, f"expected HTTP 403 on {label} after live revoke, got {st}"
        vb.assert_no_leaks(body, leaks)
        assert b"ftyp" not in body, f"{label} leaked MP4 bytes after live revoke"
        assert b"#EXTM3U" not in body, f"{label} leaked HLS playlist bytes after live revoke"
        if label == "hls_next_segment":
            assert len(body) < 512 and not body.startswith(b"\x47"), (
                "hls_next_segment leaked TS segment bytes after live revoke"
            )


def _run_browser_helper_with_live_revoke(
    node_bin,
    helper,
    stdin_payload,
    base_env,
    assets_dir,
    cwd,
    port,
    auth_token,
    denied_root,
    leaks,
):
    r_fd, w_fd = os.pipe()
    node_env = build_feed_node_env(
        base_env,
        assets_dir=assets_dir,
        live_revoke=True,
        revoke_fd=r_fd,
    )
    proc_cjs = sp.Popen(
        [node_bin, str(helper)],
        stdin=sp.PIPE,
        stdout=sp.PIPE,
        stderr=sp.PIPE,
        text=True,
        bufsize=1,
        cwd=str(cwd),
        env=node_env,
        pass_fds=(r_fd,),
    )
    os.close(r_fd)
    stderr_chunks = []
    stderr_thread = threading.Thread(
        target=lambda: stderr_chunks.append(proc_cjs.stderr.read()),
        daemon=True,
    )
    stderr_thread.start()
    timer = threading.Timer(120.0, proc_cjs.kill)
    timer.start()

    stdout_lines = []
    saw_ready = False
    try:
        proc_cjs.stdin.write(stdin_payload)
        proc_cjs.stdin.close()

        for line in proc_cjs.stdout:
            vb.assert_no_leaks(line.encode("utf-8"), leaks)
            stdout_lines.append(line)
            if line.startswith("READY_FOR_LIVE_REVOKE "):
                raw_json = line[len("READY_FOR_LIVE_REVOKE ") :].strip()
                ready_info = json.loads(raw_json)
                verify_live_feed_revoke(port, auth_token, denied_root, ready_info, leaks)
                saw_ready = True
                os.write(w_fd, b"REVOKE_DONE\n")
                os.close(w_fd)
                w_fd = -1

        rc = proc_cjs.wait(timeout=15)
    finally:
        timer.cancel()
        if w_fd != -1:
            try:
                os.close(w_fd)
            except OSError:
                pass
        if proc_cjs.poll() is None:
            proc_cjs.kill()
            proc_cjs.wait(timeout=5)
        stderr_thread.join(timeout=5)

    stderr_text = "".join(stderr_chunks)
    stdout_text = "".join(stdout_lines)
    vb.assert_no_leaks(stdout_text.encode("utf-8"), leaks)
    vb.assert_no_leaks(stderr_text.encode("utf-8"), leaks)
    for line in stderr_text.splitlines():
        if line.startswith("HLS_PROGRESS "):
            print(line, flush=True)
    if rc != 0:
        phase = extract_safe_browser_phase(stderr_text)
        raise RuntimeError(f"verify_feed_ui.cjs exited with status {rc} (phase={phase})")
    if not saw_ready:
        raise RuntimeError("verify_feed_ui.cjs did not reach READY_FOR_LIVE_REVOKE")
    if "PASS feed_archive_browser_playback" not in stdout_text:
        raise RuntimeError("verify_feed_ui.cjs did not report PASS feed_archive_browser_playback")
    if "PASS feed_archive_live_revoke" not in stdout_text:
        raise RuntimeError("verify_feed_ui.cjs did not report PASS feed_archive_live_revoke")
    for line in stdout_lines:
        if line.strip() and not line.startswith("READY_FOR_LIVE_REVOKE "):
            print(line.rstrip("\r\n"), flush=True)


def verify_feed_archive(binary, assets_dir=None, *, live_revoke=False, auto_hls=False, revoke_duration=70):
    if live_revoke and auto_hls:
        raise ValueError("live_revoke and auto_hls are mutually exclusive")
    helper = Path(__file__).resolve().with_name("verify_feed_ui.cjs")
    if not helper.is_file():
        raise RuntimeError("missing verify_feed_ui.cjs helper")
    node_bin = shutil.which("node")
    if not node_bin:
        raise RuntimeError("node executable is required on PATH")
    ffmpeg_bin = shutil.which("ffmpeg")
    if not ffmpeg_bin:
        raise RuntimeError("ffmpeg is required for synthetic media generation")

    active_children = []
    root = None
    try:
        root, env, cwd = vmc.make_profile_env("monarr-feed-ui-")
        feeds_root = (root / "feeds").resolve()
        denied_root = (root / "feeds-other").resolve()
        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)

        cfg_path = write_feed_ui_config(
            root, port, auth_token, db_path, feeds_root, ffmpeg_bin=ffmpeg_bin
        )
        run_db_migrate_check(binary, cfg_path, env, cwd)

        media_dir = feeds_root / FEED_TITLE
        media_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        if auto_hls:
            media_path = media_dir / f"{EPISODE_TITLE}.mkv"
            create_auto_hls_mkv(media_path, ffmpeg_bin=ffmpeg_bin)
            write_sidecar_caption(media_path)
            seed_feed_archive(
                db_path,
                feeds_root,
                media_path,
                mime_type=MKV_MIME_TYPE,
                media_url=SYNTHETIC_MKV_MEDIA_URL,
            )
        else:
            media_path = media_dir / f"{EPISODE_TITLE}.mp4"
            vtu.create_valid_mp4(
                media_path, ffmpeg_bin=ffmpeg_bin,
                duration_secs=revoke_duration if live_revoke else vtu.PLAYBACK_DURATION_SECS,
            )
            seed_feed_archive(db_path, feeds_root, media_path)
        media_bytes = media_path.read_bytes()
        orig_sha256 = vb.sha256_file(media_path)

        leaks = [
            auth_token,
            str(root),
            str(db_path),
            str(cfg_path),
            str(env["HOME"]),
            str(env["TMPDIR"]),
            str(cwd),
        ]

        proc = vb.boot_monarr(binary, cfg_path, port, env, cwd, active_children)
        vfp.wait_for_feed_modules_running(proc, port, auth_token, leaks)

        verify_authenticated_feed_api_and_ranges(
            port,
            auth_token,
            media_bytes,
            leaks,
            expected_output_root=str(feeds_root),
            expected_file_path=str(media_path),
            expected_content_type=MKV_MIME_TYPE if auto_hls else None,
            expected_hls_mode="remux" if auto_hls else None,
        )

        base_url = f"http://{vb.HOST}:{port}"
        stdin_payload = json.dumps({"base": base_url, "token": auth_token})
        if live_revoke:
            _run_browser_helper_with_live_revoke(
                node_bin,
                helper,
                stdin_payload,
                env,
                assets_dir,
                cwd,
                port,
                auth_token,
                denied_root,
                leaks,
            )
        else:
            node_env = build_feed_node_env(env, assets_dir=assets_dir, auto_hls=auto_hls)
            res = sp.run(
                [node_bin, str(helper)],
                input=stdin_payload,
                text=True,
                capture_output=True,
                cwd=str(cwd),
                env=node_env,
                timeout=120,
            )
            vb.assert_no_leaks(res.stdout.encode("utf-8"), leaks)
            vb.assert_no_leaks(res.stderr.encode("utf-8"), leaks)
            for line in res.stderr.splitlines():
                if line.startswith("HLS_PROGRESS "):
                    print(line, flush=True)
            if res.returncode != 0:
                phase = extract_safe_browser_phase(res.stderr)
                raise RuntimeError(
                    f"verify_feed_ui.cjs exited with status {res.returncode} (phase={phase})"
                )
            if "PASS feed_archive_browser_playback" not in res.stdout:
                raise RuntimeError("verify_feed_ui.cjs did not report PASS feed_archive_browser_playback")
            for line in res.stdout.splitlines():
                if line.strip():
                    print(line, flush=True)

        if auto_hls:
            sess_status, sess_body, _ = vb.raw_http(
                port,
                "GET",
                "/media/hls/sessions",
                headers={"Authorization": f"Bearer {auth_token}"},
            )
            assert sess_status == 200, f"GET /media/hls/sessions failed with HTTP {sess_status}"
            vb.assert_no_leaks(sess_body, leaks)
            sess_json = json.loads(sess_body.decode("utf-8"))
            sessions = sess_json if isinstance(sess_json, list) else sess_json.get("sessions", [])
            assert sessions == [], f"expected no active HLS sessions after close, got {len(sessions)}"

        vb.stop_monarr(proc, active_children)
        assert media_path.is_file() and not media_path.is_symlink()
        assert vb.sha256_file(media_path) == orig_sha256

        denied_port = vb.free_loopback_port()
        cfg_denied = write_feed_ui_config(
            root,
            denied_port,
            auth_token,
            db_path,
            denied_root,
            ffmpeg_bin=ffmpeg_bin,
            config_name="monarr-denied.toml",
        )
        leaks.append(str(cfg_denied))
        proc2 = vb.boot_monarr(binary, cfg_denied, denied_port, env, cwd, active_children)
        vfp.wait_for_feed_modules_running(proc2, denied_port, auth_token, leaks)

        st_denied_stream, body_denied_stream, _ = vb.raw_http(
            denied_port,
            "GET",
            f"/media/Videos/{MEDIA_FILE_ID}/stream",
            headers={"Authorization": f"Bearer {auth_token}", "Range": "bytes=0-1023"},
        )
        assert st_denied_stream == 403, (
            f"expected HTTP 403 after removing allowed root, got {st_denied_stream}"
        )
        vb.assert_no_leaks(body_denied_stream, leaks)

        st_denied_info, body_denied_info, _ = vb.raw_http(
            denied_port,
            "GET",
            f"/media/Videos/{MEDIA_FILE_ID}/media-info",
            headers={"Authorization": f"Bearer {auth_token}"},
        )
        assert st_denied_info == 403, (
            f"expected HTTP 403 on media-info after removing allowed root, got {st_denied_info}"
        )
        vb.assert_no_leaks(body_denied_info, leaks)

        vb.stop_monarr(proc2, active_children)
        assert media_path.is_file() and not media_path.is_symlink()
        assert vb.sha256_file(media_path) == orig_sha256, "archive bytes changed after denial check"

        print("PASS feed_archive_verification", flush=True)
    finally:
        for child in list(active_children):
            try:
                vb.stop_monarr(child, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def run_self_tests():
    default_args = parse_args(["--binary", "/usr/bin/true"])
    assert default_args.assets is None and default_args.live_revoke is False and default_args.auto_hls is False
    assert parse_args(["--binary", "/usr/bin/true", "--live-revoke"]).live_revoke is True
    assert parse_args(["--binary", "/usr/bin/true", "--auto-hls"]).auto_hls is True
    try:
        with contextlib.redirect_stderr(io.StringIO()):
            parse_args(["--binary", "/usr/bin/true", "--live-revoke", "--auto-hls"])
    except SystemExit as exc:
        assert exc.code != 0
    else:
        raise AssertionError("expected SystemExit when both --live-revoke and --auto-hls are passed")
    with tempfile.TemporaryDirectory(prefix="monarr-feed-ui-selftest-") as tmp:
        root = Path(tmp).resolve()
        feeds_root = root / "feeds"
        db_path = root / "data" / "monarr.db"
        db_path.parent.mkdir(parents=True, exist_ok=True)
        token = "ephemeral-feed-token"
        cfg = write_feed_ui_config(root, 18090, token, db_path, feeds_root)
        cfg_text = cfg.read_text(encoding="utf-8")
        for expected in (
            "media_feeds = true",
            "mediaserver = true",
            "web = true",
            "enable_ui = true",
            "auto_detect_wan_home = false",
            "auth_bypass_local_lan = false",
            f'root_path = {json.dumps(str(feeds_root))}',
        ):
            assert expected in cfg_text, f"missing expected config line: {expected}"
        assert (cfg.stat().st_mode & 0o777) == 0o600

        media_path = feeds_root / FEED_TITLE / f"{EPISODE_TITLE}.mp4"
        media_path.parent.mkdir(parents=True, exist_ok=True)
        media_path.write_bytes(b"\x00\x00\x00\x18ftypmp42" + b"a" * 2048)

        size_b, dev, ino, digest, token_str = compute_media_revision(media_path)
        assert len(digest) == 32 and size_b == media_path.stat().st_size
        assert len(token_str.split(":")) == 7 and f":{dev}:{ino}:{size_b}:" in f":{token_str}"

        conn = sqlite3.connect(str(db_path))
        try:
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
                    id TEXT PRIMARY KEY, catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
                    path TEXT NOT NULL UNIQUE, size_bytes INTEGER NOT NULL, dev INTEGER NOT NULL DEFAULT 0,
                    ino INTEGER NOT NULL DEFAULT 0, quality_label TEXT NOT NULL DEFAULT '',
                    score INTEGER NOT NULL DEFAULT 0, source_info_hash TEXT, imported_at TEXT NOT NULL,
                    superseded INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE media_file_revisions (
                    media_file_id TEXT PRIMARY KEY NOT NULL REFERENCES media_files(id) ON DELETE CASCADE,
                    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
                    stat_token TEXT NOT NULL
                );
                CREATE TABLE rss_feeds (
                    id TEXT PRIMARY KEY, title TEXT NOT NULL, feed_url TEXT NOT NULL UNIQUE,
                    feed_kind TEXT NOT NULL DEFAULT 'podcast', enabled INTEGER NOT NULL DEFAULT 1,
                    output_root TEXT, folder_template TEXT, filename_template TEXT,
                    catalog_item_id TEXT REFERENCES catalog_items(id) ON DELETE SET NULL,
                    poll_interval_secs INTEGER NOT NULL DEFAULT 3600, last_polled_at TEXT,
                    created_at TEXT NOT NULL, updated_at TEXT NOT NULL
                );
                CREATE TABLE rss_feed_items (
                    id TEXT PRIMARY KEY, feed_id TEXT NOT NULL REFERENCES rss_feeds(id) ON DELETE CASCADE,
                    item_guid TEXT NOT NULL, title TEXT NOT NULL, media_url TEXT NOT NULL,
                    mime_type TEXT, expected_bytes INTEGER, published_at TEXT,
                    status TEXT NOT NULL DEFAULT 'discovered', retry_count INTEGER NOT NULL DEFAULT 0,
                    media_file_id TEXT REFERENCES media_files(id) ON DELETE SET NULL,
                    file_path TEXT, file_size_bytes INTEGER, downloaded_at TEXT,
                    created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                    UNIQUE(feed_id, item_guid)
                );
                """
            )
            conn.commit()
        finally:
            conn.close()

        seed_feed_archive(db_path, feeds_root, media_path)
        rows = vb.query_sqlite_ro(
            db_path,
            "SELECT c.kind, f.enabled, i.status, r.stat_token FROM catalog_items c "
            "JOIN rss_feeds f ON f.catalog_item_id = c.id "
            "JOIN rss_feed_items i ON i.feed_id = f.id "
            "JOIN media_file_revisions r ON r.media_file_id = i.media_file_id",
        )
        assert rows == [("channel_feed", 0, "downloaded", token_str)]

        node_env = build_feed_node_env(
            {"PATH": "/usr/bin:/bin", "MONARR_TEST_URL": "http://stale", "MONARR_TEST_TOKEN": "stale"},
            assets_dir=str(root),
            source_env={"PLAYWRIGHT_BROWSERS_PATH": "/opt/pw"},
        )
        assert "MONARR_TEST_URL" not in node_env and "MONARR_TEST_TOKEN" not in node_env
        assert node_env["MONARR_TEST_ASSETS"] == str(root)
        assert node_env["MONARR_FEED_FILE_ID"] == MEDIA_FILE_ID
        assert node_env["MONARR_FEED_TITLE"] == FEED_TITLE
        assert node_env["MONARR_EPISODE_TITLE"] == EPISODE_TITLE
        assert node_env["PLAYWRIGHT_BROWSERS_PATH"] == "/opt/pw"
        assert "MONARR_FEED_LIVE_REVOKE" not in node_env
        assert "MONARR_REVOKE_FD" not in node_env

        revoke_env = build_feed_node_env(
            {"PATH": "/usr/bin:/bin", "MONARR_FEED_LIVE_REVOKE": "stale", "MONARR_REVOKE_FD": "99"},
            live_revoke=True,
            revoke_fd=7,
        )
        assert revoke_env["MONARR_FEED_LIVE_REVOKE"] == "1"
        assert revoke_env["MONARR_REVOKE_FD"] == "7"

        denied_root = root / "feeds-other"
        ready_info = {
            "hls_session_id": "hls-sess-1",
            "master_url": f"/media/Videos/{MEDIA_FILE_ID}/hls/master.m3u8",
            "next_segment_url": f"/media/Videos/{MEDIA_FILE_ID}/hls/master1.ts",
        }

        def mock_revoke_http(port, method, path, body=None, headers=None):
            if method == "PATCH" and path == "/api/v1/config":
                return (
                    200,
                    json.dumps(
                        {"arr": {"feeds": {"root_path": str(denied_root), "allowed_output_roots": []}}}
                    ).encode("utf-8"),
                    {},
                )
            if method == "GET" and path == "/media/hls/sessions":
                return 200, json.dumps({"sessions": []}).encode("utf-8"), {}
            return 403, json.dumps({"error": "outside allowed feed root"}).encode("utf-8"), {}

        verify_live_feed_revoke(
            18090,
            token,
            denied_root,
            ready_info,
            [token, str(root), str(db_path)],
            raw_http_fn=mock_revoke_http,
            sleep_fn=lambda _s: None,
        )

        try:
            verify_live_feed_revoke(
                18090,
                token,
                denied_root,
                ready_info,
                [token, str(root), str(db_path)],
                raw_http_fn=lambda *a, **kw: (501, b'{"error":"unsupported"}', {}),
                sleep_fn=lambda _s: None,
            )
        except RuntimeError:
            pass
        else:
            raise AssertionError("expected RuntimeError when PATCH /api/v1/config is unsupported")

        try:
            verify_live_feed_revoke(
                18090,
                token,
                denied_root,
                ready_info,
                [token, str(root), str(db_path)],
                raw_http_fn=lambda p, m, path, **kw: (
                    (200, json.dumps({"arr": {"feeds": {"root_path": str(denied_root), "allowed_output_roots": []}}}).encode("utf-8"), {})
                    if m == "PATCH"
                    else (200, json.dumps({"sessions": []}).encode("utf-8"), {})
                    if path == "/media/hls/sessions"
                    else (200, b"#EXTM3U", {})
                    if path.endswith("master.m3u8")
                    else (403, b'{"error":"denied"}', {})
                ),
                sleep_fn=lambda _s: None,
            )
        except AssertionError:
            pass
        else:
            raise AssertionError("expected AssertionError when HLS playlist is not 403 after revoke")

        try:
            verify_live_feed_revoke(
                18090,
                token,
                denied_root,
                ready_info,
                [token, str(root), str(db_path)],
                raw_http_fn=lambda p, m, path, **kw: (
                    (200, json.dumps({"arr": {"feeds": {"root_path": str(denied_root), "allowed_output_roots": []}}}).encode("utf-8"), {})
                    if m == "PATCH"
                    else (200, json.dumps({"sessions": [{"session_id": "hls-sess-1"}]}).encode("utf-8"), {})
                ),
                sleep_fn=lambda _s: None,
            )
        except AssertionError:
            pass
        else:
            raise AssertionError("expected AssertionError when HLS session is not drained")

        selftest_leaks = [token, str(root), str(db_path)]
        ok_feed_payload = json.dumps(
            {
                "items": [
                    {
                        "id": FEED_ID,
                        "title": FEED_TITLE,
                        "enabled": False,
                        "output_root": str(feeds_root),
                    }
                ]
            }
        ).encode("utf-8")
        parsed_feed = _assert_authenticated_feed_get(
            18090,
            "/api/v1/feeds/rss",
            token,
            selftest_leaks,
            owned_id=FEED_ID,
            redacted_field="output_root",
            expected_value=str(feeds_root),
            redacted_placeholder="[REDACTED_OUTPUT_ROOT]",
            raw_http_fn=lambda *a, **kw: (200, ok_feed_payload, {}),
        )
        assert parsed_feed["items"][0]["output_root"] == str(feeds_root)

        ok_item_payload = json.dumps(
            {
                "items": [
                    {
                        "id": FEED_ITEM_ID,
                        "feed_id": FEED_ID,
                        "title": EPISODE_TITLE,
                        "status": "downloaded",
                        "media_file_id": MEDIA_FILE_ID,
                        "file_path": str(media_path),
                    }
                ]
            }
        ).encode("utf-8")
        parsed_item = _assert_authenticated_feed_get(
            18090,
            "/api/v1/feeds/rss/items?status=downloaded",
            token,
            selftest_leaks,
            owned_id=FEED_ITEM_ID,
            redacted_field="file_path",
            expected_value=str(media_path),
            redacted_placeholder="[REDACTED_FILE_PATH]",
            raw_http_fn=lambda *a, **kw: (200, ok_item_payload, {}),
        )
        assert parsed_item["items"][0]["file_path"] == str(media_path)

        bad_root_payload = json.dumps(
            {"items": [{"id": FEED_ID, "output_root": str(root / "unexpected")}]}
        ).encode("utf-8")
        try:
            _assert_authenticated_feed_get(
                18090,
                "/api/v1/feeds/rss",
                token,
                selftest_leaks,
                owned_id=FEED_ID,
                redacted_field="output_root",
                expected_value=str(feeds_root),
                redacted_placeholder="[REDACTED_OUTPUT_ROOT]",
                raw_http_fn=lambda *a, **kw: (200, bad_root_payload, {}),
            )
        except AssertionError:
            pass
        else:
            raise AssertionError("expected AssertionError for unexpected output_root")

        other_field_leak_payload = json.dumps(
            {
                "items": [
                    {
                        "id": FEED_ID,
                        "output_root": str(feeds_root),
                        "feed_url": f"file://{db_path}",
                    }
                ]
            }
        ).encode("utf-8")
        try:
            _assert_authenticated_feed_get(
                18090,
                "/api/v1/feeds/rss",
                token,
                selftest_leaks,
                owned_id=FEED_ID,
                redacted_field="output_root",
                expected_value=str(feeds_root),
                redacted_placeholder="[REDACTED_OUTPUT_ROOT]",
                raw_http_fn=lambda *a, **kw: (200, other_field_leak_payload, {}),
            )
        except AssertionError:
            pass
        else:
            raise AssertionError("expected AssertionError for leak in non-redacted field")

        assert (
            extract_safe_browser_phase(
                "FAIL verify_catalog_ui phase=playback_hls_start err=TimeoutError kind=timeout\n"
            )
            == "playback_hls_start"
        )
        for new_phase in (
            "playback_seek_into_cue",
            "playback_subtitle_picker",
            "playback_cue_before_seek",
            "playback_seek_ranges",
            "playback_seek_landing",
            "playback_cue_after_seek",
        ):
            assert (
                extract_safe_browser_phase(
                    f"FAIL verify_catalog_ui phase={new_phase} err=TimeoutError kind=timeout\n"
                )
                == new_phase
            )
        assert extract_safe_browser_phase("FAIL verify_catalog_ui phase=not_allowlisted\n") == "unknown"
        assert extract_safe_browser_phase("FAIL verify_catalog_ui phase=../secret\n") == "unknown"
        assert extract_safe_browser_phase("raw stderr /tmp/secret\n") == "unknown"

        hook_out = io.StringIO()
        with contextlib.redirect_stdout(hook_out):
            redacted_excepthook(
                RuntimeError,
                RuntimeError("verify_feed_ui.cjs exited with status 1 (phase=playback_cue_before_seek)"),
                None,
            )
        assert hook_out.getvalue().strip() == "FAIL RuntimeError  line 0 phase=playback_cue_before_seek"

        hook_raw_out = io.StringIO()
        with contextlib.redirect_stdout(hook_raw_out):
            redacted_excepthook(
                RuntimeError,
                RuntimeError("secret /tmp/foo phase=evil_unlisted_phase"),
                None,
            )
        assert hook_raw_out.getvalue().strip() == "FAIL RuntimeError  line 0"
        assert "secret" not in hook_raw_out.getvalue()

        auto_hls_env = build_feed_node_env(
            {"PATH": "/usr/bin:/bin", "MONARR_FEED_AUTO_HLS": "stale"},
            auto_hls=False,
        )
        assert "MONARR_FEED_AUTO_HLS" not in auto_hls_env
        auto_hls_on_env = build_feed_node_env({"PATH": "/usr/bin:/bin"}, auto_hls=True)
        assert auto_hls_on_env["MONARR_FEED_AUTO_HLS"] == "1"
        assert "MONARR_FEED_LIVE_REVOKE" not in auto_hls_on_env
        try:
            build_feed_node_env({"PATH": "/usr/bin:/bin"}, live_revoke=True, revoke_fd=7, auto_hls=True)
        except ValueError:
            pass
        else:
            raise AssertionError("expected ValueError when both live_revoke and auto_hls are True")

        mkv_path = feeds_root / FEED_TITLE / f"{EPISODE_TITLE}.mkv"
        mkv_bytes = b"\x1a\x45\xdf\xa3" + b"m" * 2048
        mkv_path.write_bytes(mkv_bytes)
        caption_path = write_sidecar_caption(mkv_path)
        assert caption_path.name == f"{EPISODE_TITLE}.en.vtt"
        assert (caption_path.stat().st_mode & 0o777) == 0o600
        caption_body = caption_path.read_text(encoding="utf-8")
        assert "00:00:00.200 --> 00:00:14.000" in caption_body
        assert CAPTION_TEXT in caption_body

        mkv_db_path = root / "data" / "monarr-mkv.db"
        shutil.copyfile(db_path, mkv_db_path)
        conn_mkv = sqlite3.connect(str(mkv_db_path))
        try:
            conn_mkv.execute("DELETE FROM rss_feed_items")
            conn_mkv.execute("DELETE FROM rss_feeds")
            conn_mkv.execute("DELETE FROM media_file_revisions")
            conn_mkv.execute("DELETE FROM media_files")
            conn_mkv.execute("DELETE FROM catalog_items")
            conn_mkv.commit()
        finally:
            conn_mkv.close()
        seed_feed_archive(
            mkv_db_path,
            feeds_root,
            mkv_path,
            mime_type=MKV_MIME_TYPE,
            media_url=SYNTHETIC_MKV_MEDIA_URL,
        )
        mkv_rows = vb.query_sqlite_ro(
            mkv_db_path,
            "SELECT mime_type, media_url, file_path FROM rss_feed_items",
        )
        assert mkv_rows == [(MKV_MIME_TYPE, SYNTHETIC_MKV_MEDIA_URL, str(mkv_path))]

        mkv_item_payload = json.dumps(
            {
                "items": [
                    {
                        "id": FEED_ITEM_ID,
                        "feed_id": FEED_ID,
                        "title": EPISODE_TITLE,
                        "status": "downloaded",
                        "media_file_id": MEDIA_FILE_ID,
                        "file_path": str(mkv_path),
                    }
                ]
            }
        ).encode("utf-8")
        mkv_info_payload = json.dumps(
            {
                "id": MEDIA_FILE_ID,
                "web_player_enabled": True,
                "direct_play_url": f"/media/Videos/{MEDIA_FILE_ID}/stream",
                "hls_start_url": f"/media/Videos/{MEDIA_FILE_ID}/hls/start",
                "playback": {"direct_mp4": False, "hls": "remux"},
            }
        ).encode("utf-8")

        def mock_mkv_http(port, method, path, body=None, headers=None):
            hdrs = headers or {}
            if "Authorization" not in hdrs:
                return 401, b'{"error":"unauthorized"}', {}
            if path == "/api/v1/feeds/rss":
                return 200, ok_feed_payload, {}
            if path == "/api/v1/feeds/rss/items?status=downloaded":
                return 200, mkv_item_payload, {}
            if path == f"/media/Videos/{MEDIA_FILE_ID}/media-info":
                return 200, mkv_info_payload, {"content-type": "application/json"}
            if path == f"/media/Videos/{MEDIA_FILE_ID}/stream":
                rng = hdrs.get("Range")
                if not rng:
                    return 200, mkv_bytes, {"content-type": MKV_MIME_TYPE}
                if rng == "bytes=0-1023":
                    return (
                        206,
                        mkv_bytes[:1024],
                        {
                            "content-type": MKV_MIME_TYPE,
                            "content-range": f"bytes 0-1023/{len(mkv_bytes)}",
                        },
                    )
                return (
                    416,
                    b'{"error":"range not satisfiable"}',
                    {"content-range": f"bytes */{len(mkv_bytes)}"},
                )
            return 404, b'{"error":"not found"}', {}

        verify_authenticated_feed_api_and_ranges(
            18090,
            token,
            mkv_bytes,
            selftest_leaks,
            expected_output_root=str(feeds_root),
            expected_file_path=str(mkv_path),
            expected_content_type=MKV_MIME_TYPE,
            expected_hls_mode="remux",
            raw_http_fn=mock_mkv_http,
        )

        try:
            verify_authenticated_feed_api_and_ranges(
                18090,
                token,
                mkv_bytes,
                selftest_leaks,
                expected_output_root=str(feeds_root),
                expected_file_path=str(mkv_path),
                expected_content_type="video/mp4",
                expected_hls_mode="remux",
                raw_http_fn=mock_mkv_http,
            )
        except AssertionError:
            pass
        else:
            raise AssertionError("expected AssertionError on MKV content-type mismatch")

    print("PASS feed_archive_verification_self_test", flush=True)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    os.umask(0o077)
    if args.self_test:
        run_self_tests()
        return 0
    binary = vb.validate_environment(args.binary)
    assets_dir = vcu.validate_assets_dir(args.assets)
    verify_feed_archive(
        binary,
        assets_dir=assets_dir,
        live_revoke=args.live_revoke,
        revoke_duration=args.revoke_duration or 70,
        auto_hls=args.auto_hls,
    )
    return 0


if __name__ == "__main__":
    sys.excepthook = redacted_excepthook
    raise SystemExit(main())
