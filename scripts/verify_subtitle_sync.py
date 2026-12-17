#!/usr/bin/env python3
"""Opt-in disposable real-daemon P09 subtitle track sync verification driver.

Exercises authenticated `POST /api/v1/subtitles/sync` with `track_id`,
`PostProcessJobKind::SubtitleSync` execution with real `ffmpeg`/`ffprobe`,
`GET /api/v1/postprocess/jobs`, `GET /api/v1/subtitles/history`, and
`GET /api/v1/subtitles/items/{id}/tracks` over ephemeral loopback.

Usage:
    python3 scripts/verify_subtitle_sync.py --binary /absolute/path/to/monarr
"""

import argparse
from datetime import datetime, timezone
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
import re
import secrets
import shutil
import sqlite3
import struct
import subprocess as sp
import sys
import tempfile
import threading
import urllib.parse
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_feed_ui as vfu
import verify_request_session as vrs
import verify_video_rescan as vvr

CATALOG_ITEM_ID = "movie-subsync-001"
MEDIA_FILE_ID = "mf-subsync-001"
TRACK_ID = "mf-subsync-001:Synth.Clip.2026.1080p.en.srt"
STALE_TRACK_ID = "mf-subsync-001:Synth.Clip.2026.1080p.fr.srt"
CATALOG_ITEM_ID_2 = "movie-subprov-002"
MEDIA_FILE_ID_2 = "mf-subprov-002"
CATALOG_ITEM_ID_3 = "movie-subsweep-003"
MEDIA_FILE_ID_3 = "mf-subsweep-003"
TRACK_UPDATED_AT = "2026-01-01T00:00:00Z"

SAMPLE_RATE = 8000
FRAME_MS = 50
FRAMES_PER_SECOND = 1000 // FRAME_MS
SAMPLES_PER_FRAME = SAMPLE_RATE // FRAMES_PER_SECOND
DURATION_SECS = 24
EXPECTED_OFFSET_MS = 1250

SOURCE_SRT = (
    "1\n00:00:03,000 --> 00:00:04,000\nHello\n\n"
    "2\n00:00:06,000 --> 00:00:08,000\nHow are you?\n\n"
    "3\n00:00:10,000 --> 00:00:11,000\nGood.\n\n"
    "4\n00:00:15,000 --> 00:00:17,000\nAnd you?\n\n"
    "5\n00:00:19,000 --> 00:00:20,000\nFine.\n"
)

FORCED_ES_SRT = (
    "1\n00:00:01,000 --> 00:00:02,500\n[CARTEL FORZADO]\n\n"
    "2\n00:00:05,000 --> 00:00:06,500\nSalida Norte\n"
)

HI_DE_SRT = (
    "1\n00:00:01,500 --> 00:00:03,000\n[DOOR CREAKS]\n\n"
    "2\n00:00:05,500 --> 00:00:07,000\n(SIGHS SOFTLY)\n"
)

MANUAL_EDIT_SRT = (
    "1\n00:00:04,250 --> 00:00:05,250\nOperator manual edit preserved\n\n"
    "2\n00:00:07,250 --> 00:00:09,250\nDo not overwrite\n"
)

TERMINAL_JOB_STATUSES = ("succeeded", "dead_letter", "cancelled", "blocked")


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Verify Monarr P09 subtitle lifecycle and sync against a disposable daemon."
    )
    parser.add_argument(
        "--binary",
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline Python unit self-tests without launching a daemon.",
    )
    args = parser.parse_args(argv)
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    return args


def parse_srt_timestamp_ms(token):
    m = re.fullmatch(r"(\d{1,2}):(\d{2}):(\d{2})[,.](\d{1,3})", token.strip())
    if not m:
        return None
    h, mn, s, ms = int(m.group(1)), int(m.group(2)), int(m.group(3)), m.group(4)
    ms_val = int(ms.ljust(3, "0")[:3])
    return ((h * 3600) + (mn * 60) + s) * 1000 + ms_val


def parse_srt_cues(srt_text):
    normalized = srt_text.lstrip("\ufeff").replace("\r\n", "\n").replace("\r", "\n")
    blocks = [b for b in re.split(r"\n\s*\n", normalized.strip()) if b.strip()]
    cues = []
    for block in blocks:
        lines = block.split("\n")
        timing_idx = 0
        if len(lines) >= 2 and "-->" in lines[1]:
            timing_idx = 1
        elif "-->" not in lines[0]:
            raise AssertionError(f"unexpected SRT cue block: {block!r}")
        left, right = lines[timing_idx].split("-->", 1)
        start_ms = parse_srt_timestamp_ms(left)
        end_tok = right.strip().split()[0]
        end_ms = parse_srt_timestamp_ms(end_tok)
        if start_ms is None or end_ms is None:
            raise AssertionError(f"invalid SRT timestamps in line: {lines[timing_idx]!r}")
        text = "\n".join(lines[timing_idx + 1 :])
        cues.append((start_ms, end_ms, text))
    return cues


def build_zip_bytes(filename, content_bytes):
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr(filename, content_bytes)
    return buf.getvalue()


class LoopbackSubtitleProviderServer:
    """Stdlib-only loopback Podnapisi/Gestdown/SubDL/OpenSubtitles mock server."""

    def __init__(self):
        self.requests = []
        self._lock = threading.Lock()
        parent = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format, *args):
                return

            def do_GET(self):
                parsed = urllib.parse.urlparse(self.path)
                params = urllib.parse.parse_qs(parsed.query)
                with parent._lock:
                    parent.requests.append((parsed.path, params))

                if parsed.path == "/subtitles/search/old":
                    q_kw = (params.get("sK") or [""])[0].lower()
                    q_lang = (params.get("sL") or ["en"])[0].lower()
                    xml_body = parent.build_podnapisi_search_xml(q_kw, q_lang)
                    data = xml_body.encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/xml; charset=utf-8")
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                    return

                if parsed.path.startswith("/subtitles/") and parsed.path.endswith("/download"):
                    pid = parsed.path[len("/subtitles/") : -len("/download")]
                    payload = parent.download_payload_for_pid(pid)
                    if payload is None:
                        self.send_response(404)
                        self.send_header("Content-Length", "0")
                        self.end_headers()
                        return
                    ctype, raw = payload
                    self.send_response(200)
                    self.send_header("Content-Type", ctype)
                    self.send_header("Content-Length", str(len(raw)))
                    self.end_headers()
                    self.wfile.write(raw)
                    return

                # Gestdown / SubDL / OpenSubtitles loopback fallback returns empty JSON.
                empty = b'{"matchingSubtitles":[],"results":[],"data":[]}'
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(empty)))
                self.end_headers()
                self.wfile.write(empty)

        self._server = ThreadingHTTPServer((vb.HOST, 0), Handler)
        self.port = self._server.server_address[1]
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)

    @property
    def base_url(self):
        return f"http://{vb.HOST}:{self.port}"

    def start(self):
        self._thread.start()
        return self

    def stop(self):
        self._server.shutdown()
        self._server.server_close()

    def build_podnapisi_search_xml(self, kw, lang):
        if "sweep clip" in kw or lang == "fr":
            return "<results></results>"

        if lang == "es":
            return """<results>
  <subtitle>
    <pid>pod-es-normal</pid>
    <title>Variant Track Clip</title>
    <release>Variant.Track.Clip.2026.1080p.WEB-DL-GRP</release>
    <language>es</language>
    <flags></flags>
    <downloads>400</downloads>
    <year>2026</year>
    <uploaderName>trusted</uploaderName>
  </subtitle>
  <subtitle>
    <pid>pod-es-forced</pid>
    <title>Variant Track Clip</title>
    <release>Variant.Track.Clip.2026.1080p.WEB-DL.FORCED-GRP</release>
    <language>es</language>
    <flags>n</flags>
    <downloads>1200</downloads>
    <year>2026</year>
    <uploaderName>trusted</uploaderName>
  </subtitle>
</results>"""

        if lang == "de":
            return """<results>
  <subtitle>
    <pid>pod-de-nonhi</pid>
    <title>Variant Track Clip</title>
    <release>Variant.Track.Clip.2026.1080p.WEB-DL-GRP</release>
    <language>de</language>
    <flags></flags>
    <downloads>600</downloads>
    <year>2026</year>
    <uploaderName>trusted</uploaderName>
  </subtitle>
  <subtitle>
    <pid>pod-de-hi</pid>
    <title>Variant Track Clip</title>
    <release>Variant.Track.Clip.2026.1080p.WEB-DL.SDH-GRP</release>
    <language>de</language>
    <flags>h</flags>
    <downloads>1500</downloads>
    <year>2026</year>
    <uploaderName>trusted</uploaderName>
  </subtitle>
</results>"""

        # Default English ranking fixture: exact 1080p WEB-DL release ranks above 720p HDTV low-match.
        return """<results>
  <subtitle>
    <pid>pod-en-low</pid>
    <title>Synth Clip</title>
    <release>Unrelated.720p.HDTV-LOW</release>
    <language>en</language>
    <flags></flags>
    <downloads>10</downloads>
    <year>2020</year>
  </subtitle>
  <subtitle>
    <pid>pod-en-best</pid>
    <title>Synth Clip</title>
    <release>Synth.Clip.2026.1080p.WEB-DL-GRP</release>
    <language>en</language>
    <flags></flags>
    <downloads>2500</downloads>
    <year>2026</year>
    <uploaderName>trusted</uploaderName>
  </subtitle>
  <subtitle>
    <pid>pod-en-forced</pid>
    <title>Synth Clip</title>
    <release>Synth.Clip.2026.1080p.FORCED-GRP</release>
    <language>en</language>
    <flags>n</flags>
    <downloads>300</downloads>
    <year>2026</year>
  </subtitle>
</results>"""

    def download_payload_for_pid(self, pid):
        if pid == "pod-es-forced":
            return (
                "application/zip",
                build_zip_bytes("forced.es.srt", FORCED_ES_SRT.encode("utf-8")),
            )
        if pid == "pod-de-hi":
            return ("application/x-subrip", HI_DE_SRT.encode("utf-8"))
        if pid in ("pod-en-best", "pod-en-low", "pod-en-forced"):
            return ("application/x-subrip", SOURCE_SRT.encode("utf-8"))
        return None


def require_ffmpeg_tools():
    ffmpeg_bin = shutil.which("ffmpeg")
    ffprobe_bin = shutil.which("ffprobe")
    if not ffmpeg_bin or not ffprobe_bin:
        raise SystemExit("real ffmpeg and ffprobe must be available on PATH")
    return str(Path(ffmpeg_bin).resolve()), str(Path(ffprobe_bin).resolve())


def build_private_env(tmp_dir, home_dir, ffmpeg_bin, ffprobe_bin, mock_provider_url=None):
    env = vb.private_env(tmp_dir, home_dir)
    extra_dirs = []
    for tool_path in (ffmpeg_bin, ffprobe_bin):
        parent = str(Path(tool_path).parent)
        if parent not in extra_dirs:
            extra_dirs.append(parent)
    env["PATH"] = os.pathsep.join(extra_dirs + ["/usr/bin", "/bin"])
    if mock_provider_url:
        env["MONARR_TEST_OPENSUBTITLES_BASE"] = mock_provider_url
        env["MONARR_TEST_SUBDL_API_BASE"] = mock_provider_url
        env["MONARR_TEST_SUBDL_DL_BASE"] = mock_provider_url
        env["MONARR_TEST_PODNAPISI_BASE"] = mock_provider_url
        env["MONARR_TEST_GESTDOWN_BASE"] = mock_provider_url
    return env


def write_subtitle_sync_config(
    profile_root,
    port,
    auth_token,
    db_path,
    ffmpeg_bin,
    ffprobe_bin,
):
    data_dir = profile_root / "data"
    tv_root = profile_root / "tv"
    movie_root = profile_root / "movies"
    dl_root = profile_root / "downloads"
    staging_dir = profile_root / "staging"
    for folder in (data_dir, tv_root, movie_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, parents=True, exist_ok=True)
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
media_movies=true
media_subtitles=true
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
bind_addr="{vb.HOST}:{port}"
auth_token="{auth_token}"
auth_bypass_local_lan=false
enable_ui=false
enable_mcp_http=false
enable_sonarr_compat=false
enable_radarr_compat=false
enable_requests_portal=false
enable_seerr_compat=false
assistant_auto_triage=false
assistant_native_incidents=false

[storage]
download_roots=["{dl_root}"]
media_roots=["{movie_root}"]
staging_dir="{staging_dir}"

[media]
tv_root="{tv_root}"
movie_root="{movie_root}"
ffprobe_bin="{ffprobe_bin}"
auto_import_on_complete=false
tv_automation_enabled=false
movie_automation_enabled=false

[arr.feeds]
ffmpeg_bin="{ffmpeg_bin}"

[arr.subtitles]
enabled=true
live_enabled=true
scan_interval_minutes=360
sync_mode="rust_audio"
sync_timeout_secs=30
sync_max_offset_secs=60

[arr.postprocess]
poll_interval_secs=1
""",
        encoding="utf-8",
    )
    os.chmod(config_path, 0o600)
    return config_path, movie_root


def write_pulse_wav(wav_path, shift_ms):
    """Write 24s 8kHz mono s16le WAV matching audio_sync.rs activity(shift_ms)."""
    total_frames = DURATION_SECS * FRAMES_PER_SECOND
    active = [False] * total_frames
    for start_s, end_s in ((3, 4), (6, 8), (10, 11), (15, 17), (19, 20)):
        idx_start = (start_s * 1000 + shift_ms) // FRAME_MS
        idx_end = (end_s * 1000 + shift_ms) // FRAME_MS
        for idx in range(idx_start, idx_end):
            active[idx] = True

    quiet_frame = b"\x00\x00" * SAMPLES_PER_FRAME
    loud_samples = [
        5000 if (i % 16) < 8 else -5000 for i in range(SAMPLES_PER_FRAME)
    ]
    loud_frame = struct.pack(f"<{SAMPLES_PER_FRAME}h", *loud_samples)

    pcm_data = b"".join(loud_frame if is_loud else quiet_frame for is_loud in active)
    data_size = len(pcm_data)
    header = struct.pack(
        "<4sI4s4sIHHIIHH4sI",
        b"RIFF",
        data_size + 36,
        b"WAVE",
        b"fmt ",
        16,
        1,
        1,
        SAMPLE_RATE,
        SAMPLE_RATE * 2,
        2,
        16,
        b"data",
        data_size,
    )
    wav_path.write_bytes(header + pcm_data)


def create_synthetic_clip(ffmpeg_bin, work_dir, video_path):
    wav_path = work_dir / "pulses.wav"
    write_pulse_wav(wav_path, EXPECTED_OFFSET_MS)
    sp.run(
        [
            ffmpeg_bin,
            "-nostdin",
            "-hide_banner",
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            f"color=c=black:s=64x64:r=1:d={DURATION_SECS}",
            "-i",
            str(wav_path),
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "mpeg4",
            "-c:a",
            "flac",
            "-metadata:s:a:0",
            "language=eng",
            str(video_path),
        ],
        stdin=sp.DEVNULL,
        stdout=sp.DEVNULL,
        stderr=sp.DEVNULL,
        timeout=60,
        check=True,
    )
    os.chmod(video_path, 0o600)


def seed_subtitle_fixture(db_path, movie_root, video_path, sidecar_path, stale_sidecar_path):
    vb.assert_no_sqlite_sidecars(db_path, context="before subtitle sync seed")
    size_bytes, dev, ino, sha256_digest, stat_token = vfu.compute_media_revision(video_path)
    srt_bytes = sidecar_path.read_bytes()
    srt_sha256 = hashlib.sha256(srt_bytes).hexdigest()

    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute("PRAGMA foreign_keys = ON")
        conn.execute(
            """
            INSERT INTO catalog_items (
                id, kind, title, year, external_id, monitored,
                quality_profile, root_path, status, metadata_json,
                created_at, updated_at
            ) VALUES (?, 'movie', 'Synth Clip', 2026, NULL, 1, 'default', ?, 'available', '{}', ?, ?)
            """,
            (CATALOG_ITEM_ID, str(movie_root), TRACK_UPDATED_AT, TRACK_UPDATED_AT),
        )
        conn.execute(
            """
            INSERT INTO media_files (
                id, catalog_item_id, path, size_bytes, dev, ino,
                quality_label, score, source_info_hash, imported_at, superseded
            ) VALUES (?, ?, ?, ?, ?, ?, '1080p', 100, NULL, ?, 0)
            """,
            (
                MEDIA_FILE_ID,
                CATALOG_ITEM_ID,
                str(video_path),
                size_bytes,
                dev,
                ino,
                TRACK_UPDATED_AT,
            ),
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
            INSERT INTO subtitle_tracks (
                id, media_file_id, catalog_item_id, path, language, format,
                forced, hearing_impaired, provider, provider_sub_id, release_name,
                score, hash_matched, synced, sync_engine, sync_offset_ms,
                sync_error, size_bytes, sha256, created_at, updated_at
            ) VALUES (?, ?, ?, ?, 'en', 'srt', 0, 0, 'manual', NULL, NULL,
                      100, 0, 0, 'none', NULL, NULL, ?, ?, ?, ?)
            """,
            (
                TRACK_ID,
                MEDIA_FILE_ID,
                CATALOG_ITEM_ID,
                str(sidecar_path),
                len(srt_bytes),
                srt_sha256,
                TRACK_UPDATED_AT,
                TRACK_UPDATED_AT,
            ),
        )
        conn.execute(
            """
            INSERT INTO subtitle_tracks (
                id, media_file_id, catalog_item_id, path, language, format,
                forced, hearing_impaired, provider, provider_sub_id, release_name,
                score, hash_matched, synced, sync_engine, sync_offset_ms,
                sync_error, size_bytes, sha256, created_at, updated_at
            ) VALUES (?, ?, ?, ?, 'fr', 'srt', 0, 0, 'manual', NULL, NULL,
                      100, 0, 0, 'none', NULL, NULL, 0, NULL, ?, ?)
            """,
            (
                STALE_TRACK_ID,
                MEDIA_FILE_ID,
                CATALOG_ITEM_ID,
                str(stale_sidecar_path),
                TRACK_UPDATED_AT,
                TRACK_UPDATED_AT,
            ),
        )
        conn.commit()
    finally:
        conn.close()
    return sha256_digest.hex()


def wait_for_subtitles_module_running(proc, port, auth_token, leaks, timeout=20.0):
    def ready():
        if proc.poll() is not None:
            raise RuntimeError(f"monarr exited prematurely with status {proc.returncode}")
        _, body, _ = vrs.http_json(
            port,
            "GET",
            "/api/v1/modules",
            leaks,
            headers={"Authorization": f"Bearer {auth_token}"},
            expected=(200,),
            route_template="/api/v1/modules",
        )
        by_id = {m.get("id"): m for m in body.get("modules", [])}
        desc = by_id.get("media-subtitles")
        if not desc:
            return None
        assert desc.get("enabled") is True, "expected media-subtitles enabled"
        assert desc.get("compiled") is True, "expected media-subtitles compiled"
        assert desc.get("last_error") is None, "unexpected media-subtitles last_error"
        if desc.get("state") != "running":
            return None
        return True

    return vb.wait_for(ready, timeout=timeout)


def assert_auth_negatives(port, auth_token, bad_token, strict_secrets):
    json_bytes = json.dumps({"track_id": TRACK_ID}).encode("utf-8")
    for headers, label in (
        (None, "no credentials"),
        ({"Authorization": f"Bearer {bad_token}"}, "bad bearer token"),
    ):
        req_headers = {"Content-Type": "application/json"}
        if headers:
            req_headers.update(headers)
        st, data, _ = vb.raw_http(
            port, "POST", "/api/v1/subtitles/sync", body=json_bytes, headers=req_headers
        )
        assert st == 401, f"expected 401 with {label} on POST /api/v1/subtitles/sync, got {st}"
        vb.assert_no_leaks(data, strict_secrets)

    # Reset auth-failure budget with a valid authenticated GET.
    vvr.bearer_json(port, "GET", "/api/v1/modules", auth_token, strict_secrets, expected=(200,))
    print("PASS auth_401_negatives", flush=True)


def assert_bad_and_stale_track_controls(
    port,
    auth_token,
    video_path,
    sidecar_path,
    stale_sidecar_path,
    orig_video_sha,
    orig_srt_bytes,
    media_secrets,
    strict_secrets,
):
    # Nonexistent track_id -> 404.
    vvr.bearer_json(
        port,
        "POST",
        "/api/v1/subtitles/sync",
        auth_token,
        strict_secrets,
        payload={"track_id": "nonexistent-track-id"},
        expected=(404,),
    )

    # Stale track_id pointing to missing sidecar on disk -> 404.
    vvr.bearer_json(
        port,
        "POST",
        "/api/v1/subtitles/sync",
        auth_token,
        strict_secrets,
        payload={"track_id": STALE_TRACK_ID},
        expected=(404,),
    )

    # Mixing track_id and video_path -> 400.
    vvr.bearer_json(
        port,
        "POST",
        "/api/v1/subtitles/sync",
        auth_token,
        media_secrets,
        payload={"track_id": TRACK_ID, "video_path": str(video_path)},
        expected=(400,),
    )

    # dry_run=true is rejected for track_id mode -> 403.
    vvr.bearer_json(
        port,
        "POST",
        "/api/v1/subtitles/sync",
        auth_token,
        strict_secrets,
        payload={"track_id": TRACK_ID, "dry_run": True},
        expected=(403,),
    )

    assert hashlib.sha256(video_path.read_bytes()).hexdigest() == orig_video_sha, (
        "original media modified after rejected track requests"
    )
    assert sidecar_path.read_bytes() == orig_srt_bytes, (
        "sidecar subtitle modified after rejected track requests"
    )
    assert not stale_sidecar_path.exists(), (
        "stale sidecar path created after rejected track requests"
    )
    print("PASS bad_and_stale_track_controls", flush=True)


def assert_offline_track_state(db_path, synced_size, synced_sha):
    vb.assert_no_sqlite_sidecars(db_path, context="after subtitle sync stop")
    conn = sqlite3.connect(str(db_path))
    try:
        row = conn.execute(
            """
            SELECT synced, sync_engine, sync_offset_ms, sync_error, size_bytes, sha256
            FROM subtitle_tracks
            WHERE id = ?
            """,
            (TRACK_ID,),
        ).fetchone()
        assert row is not None, "missing synced subtitle_tracks row in offline DB"
        synced, sync_engine, sync_offset_ms, sync_error, size_bytes, sha256 = row
        assert synced == 1, f"expected offline synced=1, got {synced}"
        assert sync_engine == "rust_audio", f"expected offline sync_engine=rust_audio, got {sync_engine}"
        assert sync_offset_ms == EXPECTED_OFFSET_MS, (
            f"expected offline sync_offset_ms={EXPECTED_OFFSET_MS}, got {sync_offset_ms}"
        )
        assert sync_error is None, f"unexpected offline sync_error: {sync_error}"
        assert size_bytes == synced_size, (
            f"offline DB size_bytes {size_bytes} != disk {synced_size}"
        )
        assert sha256 == synced_sha, (
            f"offline DB sha256 {sha256} != disk {synced_sha}"
        )

        stale_row = conn.execute(
            """
            SELECT synced, size_bytes, sha256
            FROM subtitle_tracks
            WHERE id = ?
            """,
            (STALE_TRACK_ID,),
        ).fetchone()
        assert stale_row is not None, "missing stale subtitle_tracks row in offline DB"
        assert stale_row == (0, 0, None), f"stale track mutated in offline DB: {stale_row}"

        hist_count = conn.execute(
            """
            SELECT COUNT(*)
            FROM subtitle_history
            WHERE catalog_item_id = ? AND media_file_id = ? AND action = 'synced'
            """,
            (CATALOG_ITEM_ID, MEDIA_FILE_ID),
        ).fetchone()[0]
        assert hist_count == 1, f"expected 1 offline synced history row, got {hist_count}"
    finally:
        conn.close()
    print("PASS offline_track_digest_and_size", flush=True)


def seed_extra_subtitle_movies(db_path, movie_root, video2_path, video3_path):
    vb.assert_no_sqlite_sidecars(db_path, context="before extra subtitle movie seed")
    items = [
        (CATALOG_ITEM_ID_2, MEDIA_FILE_ID_2, "Variant Track Clip", video2_path),
        (CATALOG_ITEM_ID_3, MEDIA_FILE_ID_3, "Sweep Clip", video3_path),
    ]
    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute("PRAGMA foreign_keys = ON")
        for cid, mfid, title, vp in items:
            size_bytes, dev, ino, sha256_digest, stat_token = vfu.compute_media_revision(vp)
            conn.execute(
                """
                INSERT INTO catalog_items (
                    id, kind, title, year, external_id, monitored,
                    quality_profile, root_path, status, metadata_json,
                    created_at, updated_at
                ) VALUES (?, 'movie', ?, 2026, NULL, 1, 'default', ?, 'available', '{}', ?, ?)
                """,
                (cid, title, str(movie_root), TRACK_UPDATED_AT, TRACK_UPDATED_AT),
            )
            conn.execute(
                """
                INSERT INTO media_files (
                    id, catalog_item_id, path, size_bytes, dev, ino,
                    quality_label, score, source_info_hash, imported_at, superseded
                ) VALUES (?, ?, ?, ?, ?, ?, '1080p', 100, NULL, ?, 0)
                """,
                (mfid, cid, str(vp), size_bytes, dev, ino, TRACK_UPDATED_AT),
            )
            conn.execute(
                """
                INSERT INTO media_file_revisions (media_file_id, sha256, stat_token)
                VALUES (?, ?, ?)
                """,
                (mfid, sha256_digest, stat_token),
            )
        conn.commit()
    finally:
        conn.close()


def assert_loopback_provider_discovery_and_ranking(
    port, auth_token, mock_server, media_secrets, strict_secrets
):
    prov_obj, _ = vvr.bearer_json(
        port,
        "GET",
        "/api/v1/subtitles/providers",
        auth_token,
        strict_secrets,
        expected=(200,),
    )
    providers = prov_obj.get("providers") or []
    prov_ids = {p.get("provider") for p in providers}
    assert {"opensubtitles", "subdl", "podnapisi", "gestdown"}.issubset(prov_ids), (
        f"missing native subtitle providers: {prov_ids}"
    )
    pod_entry = next(p for p in providers if p.get("provider") == "podnapisi")
    assert pod_entry.get("enabled") is True
    assert pod_entry.get("configured") is True

    # Search item via loopback Podnapisi provider and check native scoring/ranking.
    search_obj, _ = vvr.bearer_json(
        port,
        "POST",
        f"/api/v1/subtitles/items/{CATALOG_ITEM_ID}/search",
        auth_token,
        media_secrets,
        expected=(200,),
    )
    cands = search_obj.get("candidates") or []
    assert len(cands) >= 2, f"expected >=2 loopback candidates, got {len(cands)}"
    by_id = {c["candidate"]["provider_sub_id"]: c for c in cands}
    assert "pod-en-best" in by_id and "pod-en-low" in by_id, (
        f"missing expected loopback candidates: {list(by_id.keys())}"
    )
    best_score = by_id["pod-en-best"]["breakdown"]["score_pct"]
    low_score = by_id["pod-en-low"]["breakdown"]["score_pct"]
    assert best_score > low_score, (
        f"expected exact 1080p match score ({best_score}) > unrelated 720p ({low_score})"
    )
    # Candidates must be sorted descending by score_pct.
    scores = [c["breakdown"]["score_pct"] for c in cands]
    assert scores == sorted(scores, reverse=True), f"candidates not ranked descending: {scores}"
    assert any(path == "/subtitles/search/old" for path, _ in mock_server.requests), (
        "expected loopback Podnapisi search request"
    )
    print("PASS loopback_provider_discovery_and_ranking", flush=True)


def assert_forced_and_hi_track_selection(
    port, auth_token, movie2_dir, media_secrets, strict_secrets
):
    profile_payload = {
        "id": "prof-forced-hi",
        "name": "Forced ES + HI DE",
        "is_default": False,
        "items": [
            {"lang": "es", "forced": True, "hi": "exclude", "audio_exclude": False},
            {"lang": "de", "forced": False, "hi": "only", "audio_exclude": False},
        ],
        "min_score_movie": 50,
        "min_score_episode": 50,
        "upgrade_enabled": False,
        "auto_sync_enabled": False,
    }
    vvr.bearer_json(
        port,
        "POST",
        "/api/v1/subtitles/profiles",
        auth_token,
        strict_secrets,
        payload=profile_payload,
        expected=(200,),
    )
    vvr.bearer_json(
        port,
        "PUT",
        f"/api/v1/subtitles/items/{CATALOG_ITEM_ID_2}/profile",
        auth_token,
        strict_secrets,
        payload={"profile_id": "prof-forced-hi"},
        expected=(200,),
    )

    search_obj, _ = vvr.bearer_json(
        port,
        "POST",
        f"/api/v1/subtitles/items/{CATALOG_ITEM_ID_2}/search",
        auth_token,
        media_secrets,
        expected=(200,),
    )
    cands = search_obj.get("candidates") or []
    by_id = {c["candidate"]["provider_sub_id"]: c for c in cands}

    assert "pod-es-forced" in by_id and "pod-es-normal" in by_id, list(by_id.keys())
    assert by_id["pod-es-forced"]["meets_threshold"] is True, by_id["pod-es-forced"]
    assert by_id["pod-es-normal"]["meets_threshold"] is False, (
        "non-forced es candidate must be disqualified by forced slot"
    )

    assert "pod-de-hi" in by_id and "pod-de-nonhi" in by_id, list(by_id.keys())
    assert by_id["pod-de-hi"]["meets_threshold"] is True, by_id["pod-de-hi"]
    assert by_id["pod-de-nonhi"]["meets_threshold"] is False, (
        "non-HI de candidate must be disqualified by hi=only slot"
    )

    for chosen_id in ("pod-es-forced", "pod-de-hi"):
        cand = by_id[chosen_id]["candidate"]
        dl_job, _ = vvr.bearer_json(
            port,
            "POST",
            "/api/v1/subtitles/download",
            auth_token,
            media_secrets,
            payload={
                "catalog_item_id": CATALOG_ITEM_ID_2,
                "media_file_id": MEDIA_FILE_ID_2,
                "candidate": cand,
            },
            expected=(200,),
        )
        done = poll_postprocess_job(port, auth_token, dl_job["id"], media_secrets)
        assert done.get("status") == "succeeded", (
            f"download job {dl_job['id']} failed: {done.get('last_error')}"
        )

    forced_path = movie2_dir / "Variant.Track.Clip.2026.1080p.es.forced.srt"
    hi_path = movie2_dir / "Variant.Track.Clip.2026.1080p.de.sdh.srt"
    assert forced_path.exists(), f"missing forced sidecar {forced_path}"
    assert hi_path.exists(), f"missing HI sidecar {hi_path}"
    assert forced_path.read_text(encoding="utf-8") == FORCED_ES_SRT
    assert hi_path.read_text(encoding="utf-8") == HI_DE_SRT

    tracks_obj, _ = vvr.bearer_json(
        port,
        "GET",
        f"/api/v1/subtitles/items/{CATALOG_ITEM_ID_2}/tracks",
        auth_token,
        media_secrets,
        expected=(200,),
    )
    tracks = tracks_obj["files"][0]["tracks"]
    es_track = next(t for t in tracks if t["language"] == "es")
    de_track = next(t for t in tracks if t["language"] == "de")
    assert es_track["forced"] is True and es_track["hearing_impaired"] is False
    assert de_track["forced"] is False and de_track["hearing_impaired"] is True
    print("PASS forced_and_hi_track_selection", flush=True)


def assert_unchanged_second_sweep_and_manual_edit_preservation(
    port, auth_token, sidecar_path, media_secrets, strict_secrets
):
    # Bind item 3 to a French profile so scan 1 queues exactly one fetch job for mf-subsweep-003.
    vvr.bearer_json(
        port,
        "POST",
        "/api/v1/subtitles/profiles",
        auth_token,
        strict_secrets,
        payload={
            "id": "prof-fr-sweep",
            "name": "French Sweep",
            "is_default": False,
            "items": [{"lang": "fr", "forced": False, "hi": "exclude", "audio_exclude": False}],
            "upgrade_enabled": False,
            "auto_sync_enabled": False,
        },
        expected=(200,),
    )
    vvr.bearer_json(
        port,
        "PUT",
        f"/api/v1/subtitles/items/{CATALOG_ITEM_ID_3}/profile",
        auth_token,
        strict_secrets,
        payload={"profile_id": "prof-fr-sweep"},
        expected=(200,),
    )

    scan1, _ = vvr.bearer_json(
        port,
        "POST",
        "/api/v1/subtitles/scan",
        auth_token,
        media_secrets,
        payload={"dry_run": False},
        expected=(200,),
    )
    assert scan1.get("queued_count", 0) >= 1, f"expected >=1 queued on first scan: {scan1}"
    sweep_job_id = f"bazarr:fetch:{MEDIA_FILE_ID_3}"
    done_sweep = poll_postprocess_job(port, auth_token, sweep_job_id, media_secrets)
    assert done_sweep.get("status") == "succeeded", done_sweep
    detail = done_sweep.get("detail_json") or {}
    assert isinstance(detail.get("file_revision"), str) and detail.get("file_revision"), (
        f"fetch job missing file_revision binding: {detail}"
    )

    jobs_before, _ = vvr.bearer_json(
        port,
        "GET",
        "/api/v1/postprocess/jobs?limit=500",
        auth_token,
        media_secrets,
        expected=(200,),
    )
    count_before = len(jobs_before.get("jobs", []))

    # Second sweep with unchanged file revision must schedule ZERO duplicate jobs.
    scan2, _ = vvr.bearer_json(
        port,
        "POST",
        "/api/v1/subtitles/scan",
        auth_token,
        media_secrets,
        payload={"dry_run": False},
        expected=(200,),
    )
    assert scan2.get("queued_count") == 0, (
        f"unchanged second sweep scheduled duplicate jobs: {scan2}"
    )
    jobs_after, _ = vvr.bearer_json(
        port,
        "GET",
        "/api/v1/postprocess/jobs?limit=500",
        auth_token,
        media_secrets,
        expected=(200,),
    )
    assert len(jobs_after.get("jobs", [])) == count_before, (
        "unchanged second sweep created extra postprocess_jobs rows"
    )
    print("PASS unchanged_second_sweep_zero_duplicates", flush=True)

    # Manual-edit preservation / lock enforcement:
    # Edit sidecar on disk after recorded sync; subsequent sync holds/blocks without overwriting.
    sidecar_path.write_text(MANUAL_EDIT_SRT, encoding="utf-8")
    os.chmod(sidecar_path, 0o600)

    blocked_job, _ = vvr.bearer_json(
        port,
        "POST",
        "/api/v1/subtitles/sync",
        auth_token,
        media_secrets,
        payload={"track_id": TRACK_ID},
        expected=(200,),
    )
    done_blocked = poll_postprocess_job(port, auth_token, blocked_job["id"], media_secrets)
    assert done_blocked.get("status") == "blocked", (
        f"expected blocked job on manual edit, got {done_blocked}"
    )
    assert sidecar_path.read_text(encoding="utf-8") == MANUAL_EDIT_SRT, (
        "manual edit on disk was overwritten!"
    )

    # Third scan also respects manual lock / preserves manual edit.
    scan3, _ = vvr.bearer_json(
        port,
        "POST",
        "/api/v1/subtitles/scan",
        auth_token,
        media_secrets,
        payload={"dry_run": False},
        expected=(200,),
    )
    assert scan3.get("queued_count") == 0
    assert sidecar_path.read_text(encoding="utf-8") == MANUAL_EDIT_SRT
    print("PASS manual_edit_preservation_and_lock_enforcement", flush=True)


def poll_postprocess_job(port, auth_token, job_id, media_secrets, timeout=30.0):
    def check():
        obj, _ = vvr.bearer_json(
            port,
            "GET",
            "/api/v1/postprocess/jobs?limit=50",
            auth_token,
            media_secrets,
            expected=(200,),
        )
        for job in obj.get("jobs", []):
            if job.get("id") == job_id and job.get("status") in TERMINAL_JOB_STATUSES:
                return job
        return None

    return vb.wait_for(check, timeout=timeout)


def verify_subtitle_sync(binary):
    ffmpeg_bin, ffprobe_bin = require_ffmpeg_tools()
    active_children = []
    root = None
    mock_server = None

    try:
        root = Path(tempfile.mkdtemp(prefix="monarr-subsync-")).resolve()
        os.chmod(root, 0o700)

        mock_server = LoopbackSubtitleProviderServer().start()

        home_dir = root / "home"
        tmp_dir = root / "tmp"
        cwd = root / "cwd"
        work_dir = root / "work"
        for d in (home_dir, tmp_dir, cwd, work_dir):
            d.mkdir(mode=0o700)
        env = build_private_env(
            tmp_dir, home_dir, ffmpeg_bin, ffprobe_bin, mock_provider_url=mock_server.base_url
        )

        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        bad_token = secrets.token_hex(24)

        strict_secrets = [
            auth_token,
            bad_token,
            str(root),
            str(db_path),
            str(home_dir),
            str(tmp_dir),
            str(cwd),
        ]
        media_secrets = [
            auth_token,
            bad_token,
            str(db_path),
            str(home_dir),
            str(tmp_dir),
            str(cwd),
        ]

        cfg_path, movie_root = write_subtitle_sync_config(
            root, port, auth_token, db_path, ffmpeg_bin, ffprobe_bin
        )

        # Initialize fresh schema using monarr db check/checkpoint before offline seeding.
        vfu.run_db_migrate_check(binary, cfg_path, env, cwd)

        movie_dir = movie_root / "Synth Clip (2026)"
        movie_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        video_path = movie_dir / "Synth.Clip.2026.1080p.mkv"
        sidecar_path = movie_dir / "Synth.Clip.2026.1080p.en.srt"
        stale_sidecar_path = movie_dir / "Synth.Clip.2026.1080p.fr.srt"

        movie2_dir = movie_root / "Variant Track Clip (2026)"
        movie2_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        video2_path = movie2_dir / "Variant.Track.Clip.2026.1080p.mkv"
        video2_path.write_bytes(b"synthetic-forced-hi-movie-payload")
        os.chmod(video2_path, 0o600)

        movie3_dir = movie_root / "Sweep Clip (2026)"
        movie3_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        video3_path = movie3_dir / "Sweep.Clip.2026.1080p.mkv"
        video3_path.write_bytes(b"synthetic-sweep-movie-payload")
        os.chmod(video3_path, 0o600)

        create_synthetic_clip(ffmpeg_bin, work_dir, video_path)
        sidecar_path.write_text(SOURCE_SRT, encoding="utf-8")
        os.chmod(sidecar_path, 0o600)

        orig_srt_bytes = sidecar_path.read_bytes()
        orig_srt_sha = hashlib.sha256(orig_srt_bytes).hexdigest()
        orig_video_sha = seed_subtitle_fixture(
            db_path, movie_root, video_path, sidecar_path, stale_sidecar_path
        )
        seed_extra_subtitle_movies(db_path, movie_root, video2_path, video3_path)

        proc = vb.boot_monarr(binary, cfg_path, port, env, cwd, active_children)
        wait_for_subtitles_module_running(proc, port, auth_token, strict_secrets)

        assert_auth_negatives(port, auth_token, bad_token, strict_secrets)
        assert_bad_and_stale_track_controls(
            port,
            auth_token,
            video_path,
            sidecar_path,
            stale_sidecar_path,
            orig_video_sha,
            orig_srt_bytes,
            media_secrets,
            strict_secrets,
        )

        enqueued, _ = vvr.bearer_json(
            port,
            "POST",
            "/api/v1/subtitles/sync",
            auth_token,
            media_secrets,
            payload={"track_id": TRACK_ID},
            expected=(200,),
        )
        job_id = enqueued.get("id", "")
        assert job_id.startswith("sub-sync-"), f"unexpected job id prefix: {job_id}"
        assert enqueued.get("module_id") == "subtitles"
        assert enqueued.get("job_kind") == "subtitle_sync"
        assert enqueued.get("catalog_item_id") == CATALOG_ITEM_ID
        assert enqueued.get("media_file_id") == MEDIA_FILE_ID
        assert enqueued.get("dry_run") is False
        detail = enqueued.get("detail_json") or {}
        assert detail.get("track_id") == TRACK_ID
        assert detail.get("expected_track_path") == str(sidecar_path)
        expected_ts = detail.get("expected_track_updated_at")
        assert isinstance(expected_ts, str) and expected_ts, (
            "missing expected_track_updated_at in sync job detail_json"
        )
        parsed_ts = datetime.fromisoformat(expected_ts.replace("Z", "+00:00"))
        assert parsed_ts == datetime(2026, 1, 1, 0, 0, 0, tzinfo=timezone.utc), (
            f"unexpected expected_track_updated_at: {expected_ts}"
        )
        assert detail.get("expected_media_sha256") == orig_video_sha
        expected_track_sha = detail.get("expected_track_sha256")
        if expected_track_sha is not None:
            assert expected_track_sha == orig_srt_sha, (
                f"unexpected expected_track_sha256: {expected_track_sha}"
            )

        terminal_job = poll_postprocess_job(port, auth_token, job_id, media_secrets)
        assert terminal_job.get("status") == "succeeded", (
            f"expected succeeded job, got {terminal_job.get('status')}: {terminal_job.get('last_error')}"
        )
        result_json = terminal_job.get("result_json") or {}
        assert result_json.get("synced") is True
        assert result_json.get("sync_engine") == "rust_audio"
        assert result_json.get("sync_offset_ms") == EXPECTED_OFFSET_MS
        print("PASS track_sync_job_succeeded", flush=True)

        # Verify media bytes untouched and sidecar shifted by +1250ms with exact cue text preserved.
        assert hashlib.sha256(video_path.read_bytes()).hexdigest() == orig_video_sha, (
            "original media modified during subtitle sync"
        )
        synced_bytes = sidecar_path.read_bytes()
        synced_size = len(synced_bytes)
        synced_sha = hashlib.sha256(synced_bytes).hexdigest()
        assert synced_sha != orig_srt_sha, "sidecar sha256 unchanged after subtitle sync"
        synced_text = synced_bytes.decode("utf-8")
        assert "00:00:04,250 --> 00:00:05,250" in synced_text
        assert "00:00:20,250 --> 00:00:21,250" in synced_text
        assert synced_text != SOURCE_SRT
        orig_cues = parse_srt_cues(SOURCE_SRT)
        synced_cues = parse_srt_cues(synced_text)
        assert len(synced_cues) == len(orig_cues), (
            f"expected {len(orig_cues)} synced cues, got {len(synced_cues)}"
        )
        for (o_start, o_end, o_txt), (s_start, s_end, s_txt) in zip(orig_cues, synced_cues):
            assert s_txt == o_txt, f"cue text mutated: {s_txt!r} != {o_txt!r}"
            assert s_start == o_start + EXPECTED_OFFSET_MS, (
                f"expected start {o_start + EXPECTED_OFFSET_MS}, got {s_start}"
            )
            assert s_end == o_end + EXPECTED_OFFSET_MS, (
                f"expected end {o_end + EXPECTED_OFFSET_MS}, got {s_end}"
            )
        print("PASS cue_text_and_shifted_timestamps_verified", flush=True)

        # Verify subtitle history.
        history_obj, _ = vvr.bearer_json(
            port,
            "GET",
            "/api/v1/subtitles/history?limit=50",
            auth_token,
            strict_secrets,
            expected=(200,),
        )
        hist_matches = [
            row
            for row in history_obj.get("items", [])
            if row.get("catalog_item_id") == CATALOG_ITEM_ID
            and row.get("media_file_id") == MEDIA_FILE_ID
            and row.get("action") == "synced"
        ]
        assert len(hist_matches) == 1, f"expected 1 synced history row, got {len(hist_matches)}"
        assert hist_matches[0].get("sync_engine") == "rust_audio"
        hist_detail = hist_matches[0].get("detail_json") or {}
        assert hist_detail.get("offset_ms") == EXPECTED_OFFSET_MS
        assert hist_detail.get("error") is None

        # Verify track binding and persisted sync state.
        tracks_obj, _ = vvr.bearer_json(
            port,
            "GET",
            f"/api/v1/subtitles/items/{CATALOG_ITEM_ID}/tracks",
            auth_token,
            media_secrets,
            expected=(200,),
        )
        assert tracks_obj.get("item_id") == CATALOG_ITEM_ID
        files = tracks_obj.get("files") or []
        file_entry = next(
            (f for f in files if f.get("media_file_id") == MEDIA_FILE_ID),
            None,
        )
        assert file_entry is not None, "missing media_file_id in item tracks response"
        track_entry = next(
            (t for t in file_entry.get("tracks", []) if t.get("id") == TRACK_ID),
            None,
        )
        assert track_entry is not None, "missing synced track in item tracks response"
        assert track_entry.get("catalog_item_id") == CATALOG_ITEM_ID
        assert track_entry.get("media_file_id") == MEDIA_FILE_ID
        assert track_entry.get("path") == str(sidecar_path)
        assert track_entry.get("synced") is True
        assert track_entry.get("sync_engine") == "rust_audio"
        assert track_entry.get("sync_offset_ms") == EXPECTED_OFFSET_MS
        assert track_entry.get("sync_error") is None
        api_size = track_entry.get("size_bytes")
        if api_size is not None:
            assert api_size == synced_size, (
                f"track API size_bytes {api_size} != disk {synced_size}"
            )
        api_sha = track_entry.get("sha256")
        if api_sha is not None:
            assert api_sha == synced_sha, (
                f"track API sha256 {api_sha} != disk {synced_sha}"
            )
        print("PASS track_history_and_state_verified", flush=True)

        assert_loopback_provider_discovery_and_ranking(
            port, auth_token, mock_server, media_secrets, strict_secrets
        )
        assert_forced_and_hi_track_selection(
            port, auth_token, movie2_dir, media_secrets, strict_secrets
        )
        assert_unchanged_second_sweep_and_manual_edit_preservation(
            port, auth_token, sidecar_path, media_secrets, strict_secrets
        )

        vb.stop_monarr(proc, active_children)
        assert_offline_track_state(db_path, synced_size, synced_sha)
        print("PASS verify_subtitle_sync", flush=True)
    finally:
        if mock_server is not None:
            try:
                mock_server.stop()
            except Exception:
                pass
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
        if root is not None:
            vb.cleanup_tempdir(root)


def run_self_tests():
    parsed_st = parse_args(["--self-test"])
    assert parsed_st.self_test is True and parsed_st.binary is None
    parsed_bin = parse_args(["--binary", "/tmp/fake-monarr"])
    assert parsed_bin.self_test is False and parsed_bin.binary == "/tmp/fake-monarr"

    cues = parse_srt_cues(SOURCE_SRT)
    assert len(cues) == 5
    assert cues[0] == (3000, 4000, "Hello")
    assert cues[4] == (19000, 20000, "Fine.")

    with tempfile.TemporaryDirectory(prefix="monarr-subsync-selftest-") as td:
        td_path = Path(td)
        wav_path = td_path / "pulse.wav"
        write_pulse_wav(wav_path, EXPECTED_OFFSET_MS)
        wav_bytes = wav_path.read_bytes()
        assert wav_bytes[:4] == b"RIFF" and wav_bytes[8:12] == b"WAVE"
        expected_pcm_len = DURATION_SECS * FRAMES_PER_SECOND * SAMPLES_PER_FRAME * 2
        assert len(wav_bytes) == 44 + expected_pcm_len

        cfg_path, _ = write_subtitle_sync_config(
            td_path,
            18787,
            "tok-test",
            td_path / "monarr.db",
            "/usr/bin/ffmpeg",
            "/usr/bin/ffprobe",
        )
        cfg_txt = cfg_path.read_text(encoding="utf-8")
        assert 'sync_mode="rust_audio"' in cfg_txt
        assert "bazarr" not in cfg_txt.lower()

        srv = LoopbackSubtitleProviderServer().start()
        try:
            st, xml_data, _ = vb.raw_http(
                srv.port, "GET", "/subtitles/search/old?sXML=1&sK=Synth%20Clip&sL=en"
            )
            assert st == 200
            xml_txt = xml_data.decode("utf-8")
            assert "pod-en-best" in xml_txt and "pod-en-low" in xml_txt

            st_zip, zip_data, _ = vb.raw_http(srv.port, "GET", "/subtitles/pod-es-forced/download")
            assert st_zip == 200
            with zipfile.ZipFile(io.BytesIO(zip_data), "r") as zf:
                assert zf.read("forced.es.srt").decode("utf-8") == FORCED_ES_SRT
        finally:
            srv.stop()

    print("PASS verify_subtitle_sync --self-test", flush=True)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.self_test:
        run_self_tests()
        return 0
    binary = vb.validate_environment(args.binary)
    os.umask(0o077)
    verify_subtitle_sync(binary)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
