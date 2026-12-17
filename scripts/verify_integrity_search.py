#!/usr/bin/env python3
"""Offline/loopback P09-D integrity replacement search verification driver.

Stdlib-only local black-box verification for:
  - Opt-in replacement search (`arr.integrity.trigger_reacquire_on_corrupt = true`)
  - Repeated detailed FFprobe + SHA-256 corruption detection (`POST /api/v1/integrity/scan`)
  - No early claim on first probe, single bounded movie search on second probe
  - Idempotency across repeat scans and daemon restarts
  - Disabled (`trigger_reacquire_on_corrupt = false`) and missing-root controls
  - Unchanged source media bytes/identity and zero grabs

Usage:
    python3 scripts/verify_integrity_search.py --binary /absolute/path/to/monarr
"""

import argparse
import contextlib
import hashlib
import http.server
import json
import os
import secrets
import shutil
import sqlite3
import stat
import struct
import subprocess as sp
import sys
import tempfile
import threading
import urllib.parse
from pathlib import Path

try:
    import verify_arr_backup as arr_backup
except ImportError:
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import verify_arr_backup as arr_backup


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Verify Monarr P09-D integrity replacement search behavior."
    )
    parser.add_argument(
        "--binary",
        required=False,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run stdlib-only offline regression self-tests without booting monarr.",
    )
    args = parser.parse_args(argv)
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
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

    ffprobe_path = shutil.which("ffprobe")
    if not ffprobe_path:
        raise SystemExit("ffprobe must be available on PATH")
    ffprobe_bin = Path(ffprobe_path)
    if not ffprobe_bin.is_file() or not os.access(ffprobe_bin, os.X_OK):
        raise SystemExit("ffprobe on PATH must be an executable regular file")

    ffmpeg_path = shutil.which("ffmpeg")
    if not ffmpeg_path:
        raise SystemExit("ffmpeg must be available on PATH")
    ffmpeg_bin = Path(ffmpeg_path)
    if not ffmpeg_bin.is_file() or not os.access(ffmpeg_bin, os.X_OK):
        raise SystemExit("ffmpeg on PATH must be an executable regular file")

    return str(binary), str(ffprobe_bin), str(ffmpeg_bin)


def daemon_env(tmp_dir, home_dir, ffprobe_bin, ffmpeg_bin=None):
    ffprobe_dir = str(Path(ffprobe_bin).parent)
    ffmpeg_dir = str(Path(ffmpeg_bin).parent) if ffmpeg_bin else ""
    path_parts = [ffprobe_dir, ffmpeg_dir, "/usr/bin", "/bin"]
    dedup_path = os.pathsep.join(dict.fromkeys(p for p in path_parts if p))
    return {
        "PATH": dedup_path,
        "HOME": str(home_dir),
        "TMPDIR": str(tmp_dir),
        "LC_ALL": "C",
    }


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(64 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def run_cli(binary, args, env, cwd, timeout=30):
    proc = sp.run(
        [binary, *args],
        env=env,
        cwd=str(cwd),
        text=True,
        capture_output=True,
        timeout=timeout,
        check=False,
    )
    return proc.returncode, proc.stdout, proc.stderr


class LoopbackTorznabServer:
    """Loopback-only Torznab test server that counts movie queries and serves no content."""

    EMPTY_TORZNAB_XML = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/database">\n'
        "  <channel>\n"
        "    <title>Local P09-D Torznab</title>\n"
        "  </channel>\n"
        "</rss>\n"
    ).encode("utf-8")

    def __init__(self, expected_apikey):
        self.expected_apikey = expected_apikey
        self.lock = threading.Lock()
        self.movie_queries = 0
        self.total_requests = 0
        self.unexpected_requests = []
        self._server = None
        self._thread = None
        self.port = None

    def start(self):
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                parsed = urllib.parse.urlsplit(self.path)
                params = urllib.parse.parse_qs(parsed.query, keep_blank_values=True)
                t_vals = params.get("t", [])
                apikey_vals = params.get("apikey", [])

                with parent.lock:
                    parent.total_requests += 1
                    if (
                        parsed.path == "/api"
                        and t_vals == ["movie"]
                        and apikey_vals == [parent.expected_apikey]
                    ):
                        parent.movie_queries += 1
                    else:
                        parent.unexpected_requests.append((self.command, parsed.path, t_vals))

                self.send_response(200)
                self.send_header("Content-Type", "application/xml; charset=utf-8")
                self.send_header("Content-Length", str(len(parent.EMPTY_TORZNAB_XML)))
                self.end_headers()
                self.wfile.write(parent.EMPTY_TORZNAB_XML)

            def log_message(self, format, *args):
                return

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self._server.server_address[1]
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def stop(self):
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=5)
            self._thread = None

    def snapshot(self):
        with self.lock:
            return self.movie_queries, self.total_requests, list(self.unexpected_requests)


def http_json(port, method, path, token=None, body=None, secrets_and_paths=()):
    data = None
    headers = {"Accept": "application/json"}
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        headers["Content-Type"] = "application/json"
    status, raw_bytes, _ = arr_backup.raw_http(port, method, path, body=data, headers=headers)
    if secrets_and_paths:
        arr_backup.assert_no_leaks(raw_bytes, secrets_and_paths)
    if not raw_bytes:
        return status, {}
    try:
        return status, json.loads(raw_bytes.decode("utf-8"))
    except (UnicodeDecodeError, ValueError):
        return status, {"_non_json": True, "status": status}


class MonarrDaemon:
    def __init__(self, binary, cfg_path, env, cwd, port):
        self.binary = binary
        self.cfg_path = cfg_path
        self.env = env
        self.cwd = cwd
        self.port = port
        self.active_children = []
        self.proc = None

    def start(self, timeout=20):
        assert self.proc is None, "daemon already started"
        try:
            self.proc = arr_backup.boot_monarr(
                self.binary,
                self.cfg_path,
                self.port,
                self.env,
                self.cwd,
                self.active_children,
            )
        except RuntimeError as exc:
            raise AssertionError(str(exc)) from None
        except TimeoutError:
            self.stop()
            status = None
            try:
                status, _, _ = arr_backup.raw_http(self.port, "GET", "/livez")
            except Exception:
                pass
            raise AssertionError(
                f"monarr daemon did not become ready on /livez (last_http_status={status})"
            ) from None

    def stop(self, timeout=10):
        if self.proc is None:
            return
        proc = self.proc
        self.proc = None
        arr_backup.stop_monarr(proc, self.active_children)


def write_test_config(
    root_dir,
    db_path,
    auth_token,
    web_port,
    torznab_port,
    torznab_apikey,
    trigger_reacquire_on_corrupt,
):
    data_dir = root_dir / "data"
    tv_root = root_dir / "tv"
    movie_root = root_dir / "movies"
    dl_root = root_dir / "downloads"
    staging_dir = root_dir / "staging"
    for folder in (data_dir, tv_root, movie_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    cfg_path = root_dir / "monarr.toml"
    cfg_text = (
        f"[general]\n"
        f'data_dir = "{data_dir}"\n'
        f'db_path = "{db_path}"\n'
        f"shutdown_timeout_secs = 5\n"
        f'log_level = "warn"\n'
        f"lock_runtime_mutations = false\n\n"
        f"[modules]\n"
        f"indexers = true\n"
        f"bt_external = false\n"
        f"usenet = false\n"
        f"media_tv = false\n"
        f"media_movies = true\n"
        f"media_subtitles = false\n"
        f"media_feeds = false\n"
        f"crossseed = false\n"
        f"guardian = false\n"
        f"racer = false\n"
        f"transcode = false\n"
        f"integrity = true\n"
        f"collections = false\n"
        f"policy_sync = false\n"
        f"requests = false\n"
        f"retention = false\n"
        f"notifications = false\n"
        f"live_tv = false\n"
        f"horizon = false\n"
        f"mediaserver = false\n"
        f"plex = false\n"
        f"web = true\n"
        f"mcp = false\n\n"
        f"[globe]\n"
        f"auto_detect_wan_home = false\n\n"
        f"[web]\n"
        f'bind_addr = "127.0.0.1:{web_port}"\n'
        f'auth_token = "{auth_token}"\n'
        f"auth_bypass_local_lan = false\n"
        f"enable_ui = false\n"
        f"enable_mcp_http = false\n\n"
        f"[storage]\n"
        f'download_roots = ["{dl_root}"]\n'
        f'media_roots = ["{movie_root}"]\n'
        f'staging_dir = "{staging_dir}"\n\n'
        f"[media]\n"
        f'tv_root = "{tv_root}"\n'
        f'movie_root = "{movie_root}"\n'
        f"auto_import_on_complete = false\n"
        f"tv_automation_enabled = false\n"
        f"movie_automation_enabled = false\n"
        f"metadata_backfill_enabled = false\n\n"
        f"[arr.integrity]\n"
        f"scan_interval_secs = 86400\n"
        f"trigger_reacquire_on_corrupt = {'true' if trigger_reacquire_on_corrupt else 'false'}\n\n"
        f"[[indexers]]\n"
        f'id = "p09d-torznab"\n'
        f'name = "P09D Loopback Torznab"\n'
        f'kind = "torznab"\n'
        f'url = "http://127.0.0.1:{torznab_port}/api"\n'
        f'api_key = "{torznab_apikey}"\n'
        f"enabled = true\n"
        f"categories = [2000]\n"
        f"hunt_enabled = false\n"
    )
    cfg_path.write_bytes(cfg_text.encode("utf-8"))
    os.chmod(cfg_path, 0o600)
    return cfg_path, movie_root


def valid_pcm_wav_bytes(sample_count=160, amplitude=1000):
    """Build a small, valid, decodable deterministic RIFF/WAVE PCM (16-bit mono, 8 kHz) fixture."""
    data_len = sample_count * 2
    riff_size = 36 + data_len
    header = struct.pack(
        "<4sI4s4sIHHIIHH4sI",
        b"RIFF",
        riff_size,
        b"WAVE",
        b"fmt ",
        16,
        1,
        1,
        8000,
        16000,
        2,
        16,
        b"data",
        data_len,
    )
    samples = bytearray()
    for i in range(sample_count):
        sample = amplitude if (i % 8) < 4 else -amplitude
        samples.extend(struct.pack("<h", sample))
    return header + bytes(samples)


def seed_active_media_file(db_path, file_id, catalog_item_id, file_path):
    st = os.stat(file_path)
    assert stat.S_ISREG(st.st_mode), "seeded media path must be a regular file"
    assert not os.path.islink(file_path), "seeded media path must not be a symlink"
    assert st.st_dev > 0 and st.st_ino > 0 and st.st_size > 0, (
        "seeded media file must have valid dev, ino, and non-zero size"
    )
    now = "2026-12-12T00:00:00Z"
    with contextlib.closing(sqlite3.connect(db_path)) as conn:
        with conn:
            conn.execute(
                "INSERT INTO media_files ("
                "id, catalog_item_id, path, size_bytes, dev, ino, "
                "quality_label, score, source_info_hash, imported_at, superseded"
                ") VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, 0)",
                (
                    file_id,
                    catalog_item_id,
                    str(file_path),
                    st.st_size,
                    st.st_dev,
                    st.st_ino,
                    "WEB-1080p",
                    1000,
                    now,
                ),
            )
    return st.st_dev, st.st_ino, st.st_size


def assert_detailed_corrupt_scan(
    payload,
    expected_sha256,
    expected_reacquire_recommended,
    expected_counts,
    label,
    allowed_probe_methods=("ffprobe",),
):
    assert isinstance(payload, dict), f"{label}: response must be JSON object"
    assert payload.get("deferred") is not True, f"{label}: scan unexpectedly deferred"
    report = payload.get("report")
    assert isinstance(report, dict), f"{label}: missing report"
    assert report.get("scanned") == 1, f"{label}: expected scanned=1, got {report.get('scanned')!r}"
    assert report.get("total_library_files") == 1, f"{label}: unexpected total_library_files"
    assert report.get("healthy") == 0, f"{label}: expected healthy=0"
    assert report.get("corrupt") == 1, f"{label}: expected corrupt=1"

    results = report.get("results")
    assert isinstance(results, list) and len(results) == 1, f"{label}: expected 1 result"
    assert results[0].get("healthy") is False, f"{label}: result.healthy must be False"
    assert results[0].get("reacquire_recommended") is expected_reacquire_recommended, (
        f"{label}: expected reacquire_recommended={expected_reacquire_recommended}, "
        f"got {results[0].get('reacquire_recommended')!r}"
    )

    entries = payload.get("entries")
    assert isinstance(entries, list) and len(entries) == 1, f"{label}: expected 1 entry"
    probe = entries[0].get("probe")
    assert isinstance(probe, dict), f"{label}: missing probe"
    assert probe.get("healthy") is False, f"{label}: probe.healthy must be False"
    assert probe.get("ffprobe_available") is True, f"{label}: ffprobe must be available"
    probe_method = probe.get("probe_method")
    assert probe_method in allowed_probe_methods, (
        f"{label}: expected probe_method in {allowed_probe_methods!r}, got {probe_method!r}"
    )
    assert probe.get("sha256") == expected_sha256, f"{label}: sha256 mismatch"
    detail = probe.get("detail") or ""
    if probe_method == "ffprobe":
        assert "ffprobe failed (exit Some(1)):" in detail, (
            f"{label}: expected trusted ffprobe exit(1) detail"
        )
    elif probe_method == "ffmpeg_decode":
        assert (
            "ffmpeg decode failed" in detail or "ffmpeg decode truncated" in detail
        ), f"{label}: expected trusted ffmpeg_decode detail, got {detail!r}"

    count_keys = (
        "replacement_search_candidates",
        "replacement_searches_claimed",
        "replacement_searches_triggered",
        "replacement_searches_skipped",
        "replacement_searches_failed",
    )
    if expected_counts is None:
        for k in count_keys:
            assert k not in payload, f"{label}: unexpected {k} when opt-in disabled"
    else:
        for k in count_keys:
            assert k in payload, f"{label}: missing {k}"
            assert payload[k] == expected_counts[k], (
                f"{label}: expected {k}={expected_counts[k]}, got {payload[k]!r}"
            )


def assert_missing_root_scan(payload, label):
    assert isinstance(payload, dict), f"{label}: response must be JSON object"
    assert payload.get("deferred") is not True, f"{label}: scan unexpectedly deferred"
    report = payload.get("report")
    assert isinstance(report, dict), f"{label}: missing report"
    assert report.get("scanned") == 1, f"{label}: expected scanned=1"
    assert report.get("healthy") == 0, f"{label}: expected healthy=0"
    assert report.get("corrupt") == 0, f"{label}: missing root must not classify as corrupt"

    results = report.get("results")
    assert isinstance(results, list) and len(results) == 1, f"{label}: expected 1 result"
    assert results[0].get("healthy") is False
    assert results[0].get("reacquire_recommended") is False
    assert "unavailable mount" in (results[0].get("detail") or ""), (
        f"{label}: expected unavailable mount detail"
    )
    assert report.get("total_library_files") == 1, f"{label}: unexpected total_library_files"

    entries = payload.get("entries")
    assert isinstance(entries, list) and len(entries) == 1, f"{label}: expected 1 entry"
    probe = entries[0].get("probe")
    assert isinstance(probe, dict), f"{label}: missing probe"
    assert probe.get("healthy") is False, f"{label}: probe.healthy must be False"
    assert probe.get("probe_method") == "mount_check", (
        f"{label}: expected probe_method=mount_check, got {probe.get('probe_method')!r}"
    )
    assert probe.get("sha256") is None, f"{label}: unavailable mount must not report sha256"
    assert "unavailable mount" in (probe.get("detail") or ""), (
        f"{label}: expected unavailable mount probe detail"
    )

    for k in (
        "replacement_search_candidates",
        "replacement_searches_claimed",
        "replacement_searches_triggered",
        "replacement_searches_skipped",
        "replacement_searches_failed",
    ):
        assert payload.get(k) == 0, f"{label}: expected {k}=0, got {payload.get(k)!r}"


def assert_detailed_healthy_scan(payload, expected_sha256, label):
    assert isinstance(payload, dict), f"{label}: response must be JSON object"
    assert payload.get("deferred") is not True, f"{label}: scan unexpectedly deferred"
    report = payload.get("report")
    assert isinstance(report, dict), f"{label}: missing report"
    assert report.get("scanned") == 1, f"{label}: expected scanned=1, got {report.get('scanned')!r}"
    assert report.get("total_library_files") == 1, f"{label}: unexpected total_library_files"
    assert report.get("healthy") == 1, f"{label}: expected healthy=1"
    assert report.get("corrupt") == 0, f"{label}: expected corrupt=0"

    results = report.get("results")
    assert isinstance(results, list) and len(results) == 1, f"{label}: expected 1 result"
    assert results[0].get("healthy") is True, f"{label}: result.healthy must be True"
    assert results[0].get("reacquire_recommended") is False, (
        f"{label}: healthy result must not recommend reacquire"
    )

    entries = payload.get("entries")
    assert isinstance(entries, list) and len(entries) == 1, f"{label}: expected 1 entry"
    probe = entries[0].get("probe")
    assert isinstance(probe, dict), f"{label}: missing probe"
    assert probe.get("healthy") is True, f"{label}: probe.healthy must be True"
    assert probe.get("ffprobe_available") is True, f"{label}: ffprobe must be available"
    assert probe.get("probe_method") == "ffprobe", (
        f"{label}: expected probe_method=ffprobe, got {probe.get('probe_method')!r}"
    )
    assert probe.get("sha256") == expected_sha256, f"{label}: sha256 mismatch"
    assert isinstance(probe.get("format_name"), str) and probe.get("format_name"), (
        f"{label}: expected non-empty format_name"
    )
    assert isinstance(probe.get("stream_count"), int) and probe.get("stream_count") >= 1, (
        f"{label}: expected stream_count >= 1"
    )
    assert "ffprobe ok" in (probe.get("detail") or ""), (
        f"{label}: expected ffprobe ok detail"
    )

    for k in (
        "replacement_search_candidates",
        "replacement_searches_claimed",
        "replacement_searches_triggered",
        "replacement_searches_skipped",
        "replacement_searches_failed",
    ):
        assert payload.get(k) == 0, f"{label}: expected {k}=0, got {payload.get(k)!r}"


def snapshot_library_mapping(db_path, media_file_id, catalog_item_id):
    mf_rows = arr_backup.query_sqlite_ro(
        db_path,
        "SELECT id, catalog_item_id, path, size_bytes, dev, ino, superseded "
        "FROM media_files WHERE id = ?",
        (media_file_id,),
    )
    assert len(mf_rows) == 1, f"expected 1 media_files row for {media_file_id}, got {len(mf_rows)}"
    assert mf_rows[0][6] == 0, f"media_file {media_file_id} unexpectedly superseded"

    cat_rows = arr_backup.query_sqlite_ro(
        db_path,
        "SELECT id, kind, title, root_path, monitored FROM catalog_items WHERE id = ?",
        (catalog_item_id,),
    )
    assert len(cat_rows) == 1, (
        f"expected 1 catalog_items row for {catalog_item_id}, got {len(cat_rows)}"
    )
    return mf_rows[0], cat_rows[0]


def assert_source_unchanged(media_file, expected_bytes, expected_sha, expected_dev, expected_ino):
    assert media_file.is_file() and not media_file.is_symlink(), "media file missing or symlinked"
    st = os.stat(media_file)
    assert stat.S_IMODE(st.st_mode) == 0o600, "media file permissions altered"
    assert st.st_dev == expected_dev and st.st_ino == expected_ino, "media file dev/ino altered"
    assert media_file.read_bytes() == expected_bytes, "media file bytes altered"
    assert sha256_file(media_file) == expected_sha, "media file sha256 altered"


def run_enabled_trial(binary, ffprobe_bin, ffmpeg_bin, root):
    trial_dir = root / "enabled"
    home_dir = trial_dir / "home"
    tmp_dir = trial_dir / "tmp"
    work_cwd = trial_dir / "cwd"
    for d in (trial_dir, home_dir, tmp_dir, work_cwd):
        d.mkdir(mode=0o700, parents=True, exist_ok=True)
        os.chmod(d, 0o700)

    env = daemon_env(tmp_dir, home_dir, ffprobe_bin, ffmpeg_bin)
    db_path = trial_dir / "data" / "monarr.db"
    auth_token = secrets.token_hex(24)
    torznab_apikey = secrets.token_hex(16)
    secret_values = (auth_token, torznab_apikey, str(db_path))
    web_port = arr_backup.free_loopback_port()

    torznab = LoopbackTorznabServer(torznab_apikey)
    torznab.start()
    daemon = None
    try:
        cfg_path, movie_root = write_test_config(
            trial_dir,
            db_path,
            auth_token,
            web_port,
            torznab.port,
            torznab_apikey,
            trigger_reacquire_on_corrupt=True,
        )

        rc, _, _ = run_cli(binary, ["-c", str(cfg_path), "db", "check"], env, work_cwd)
        assert rc == 0, f"db check failed: rc={rc}"

        movie_dir = movie_root / "Synthetic Corruption Trial (2025)"
        movie_dir.mkdir(mode=0o700)
        os.chmod(movie_dir, 0o700)
        media_file = movie_dir / "Synthetic.Corruption.Trial.2025.1080p.WEB-DL.mkv"
        corrupt_bytes = b"MONARR_P09D_INVALID_VIDEO_CONTAINER_BYTES\x00" * 32
        media_file.write_bytes(corrupt_bytes)
        os.chmod(media_file, 0o600)
        media_sha = sha256_file(media_file)

        # Seed active monitored movie via local native API, then attach active media_file dev/ino in stopped DB.
        daemon = MonarrDaemon(binary, cfg_path, env, work_cwd, web_port)
        daemon.start()
        status_unauth, _ = http_json(
            daemon.port,
            "POST",
            "/api/v1/integrity/scan",
            body={"detailed": True, "use_ffprobe": True, "include_sha256": True},
            secrets_and_paths=secret_values,
        )
        assert status_unauth == 401, (
            f"expected HTTP 401 for unauthenticated scan, got HTTP {status_unauth}"
        )

        status_add, created = http_json(
            daemon.port,
            "POST",
            "/api/v1/library",
            token=auth_token,
            body={
                "kind": "movie",
                "title": "Synthetic Corruption Trial",
                "year": 2025,
                "monitored": True,
                "root_path": str(movie_dir),
            },
            secrets_and_paths=secret_values,
        )
        assert status_add == 201, f"expected HTTP 201 creating movie, got HTTP {status_add}"
        catalog_item_id = created["id"]
        daemon.stop()

        rc_cp, _, _ = run_cli(binary, ["-c", str(cfg_path), "db", "checkpoint"], env, work_cwd)
        assert rc_cp == 0, f"db checkpoint failed: rc={rc_cp}"
        media_dev, media_ino, _ = seed_active_media_file(
            db_path, "mf-p09d-enabled", catalog_item_id, media_file
        )

        # Start daemon and run scan 1 -> no early claim, zero Torznab queries.
        daemon = MonarrDaemon(binary, cfg_path, env, work_cwd, web_port)
        daemon.start()
        scan_body = {"detailed": True, "use_ffprobe": True, "include_sha256": True}
        st1, p1 = http_json(
            daemon.port,
            "POST",
            "/api/v1/integrity/scan",
            token=auth_token,
            body=scan_body,
            secrets_and_paths=secret_values,
        )
        assert st1 == 200, f"enabled_scan_1 failed: expected HTTP 200, got HTTP {st1}"
        assert_detailed_corrupt_scan(
            p1,
            media_sha,
            expected_reacquire_recommended=False,
            expected_counts={
                "replacement_search_candidates": 0,
                "replacement_searches_claimed": 0,
                "replacement_searches_triggered": 0,
                "replacement_searches_skipped": 0,
                "replacement_searches_failed": 0,
            },
            label="enabled_scan_1",
        )
        mq, total, unexpected = torznab.snapshot()
        assert (mq, total, unexpected) == (0, 0, []), (
            f"early Torznab query on scan 1: movie_queries={mq} total={total} unexpected={len(unexpected)}"
        )

        # Scan 2 -> repeated detailed FFprobe corruption triggers exactly one claim and one movie search.
        st2, p2 = http_json(
            daemon.port,
            "POST",
            "/api/v1/integrity/scan",
            token=auth_token,
            body=scan_body,
            secrets_and_paths=secret_values,
        )
        assert st2 == 200, f"enabled_scan_2 failed: expected HTTP 200, got HTTP {st2}"
        assert_detailed_corrupt_scan(
            p2,
            media_sha,
            expected_reacquire_recommended=True,
            expected_counts={
                "replacement_search_candidates": 1,
                "replacement_searches_claimed": 1,
                "replacement_searches_triggered": 1,
                "replacement_searches_skipped": 0,
                "replacement_searches_failed": 0,
            },
            label="enabled_scan_2",
        )
        mq, total, unexpected = torznab.snapshot()
        assert (mq, total, unexpected) == (1, 1, []), (
            f"expected exactly 1 movie query after scan 2: movie_queries={mq} total={total} unexpected={len(unexpected)}"
        )

        # Scan 3 (repeat) -> zero additional claims or searches.
        st3, p3 = http_json(
            daemon.port,
            "POST",
            "/api/v1/integrity/scan",
            token=auth_token,
            body=scan_body,
            secrets_and_paths=secret_values,
        )
        assert st3 == 200, f"enabled_scan_3_repeat failed: expected HTTP 200, got HTTP {st3}"
        assert_detailed_corrupt_scan(
            p3,
            media_sha,
            expected_reacquire_recommended=False,
            expected_counts={
                "replacement_search_candidates": 0,
                "replacement_searches_claimed": 0,
                "replacement_searches_triggered": 0,
                "replacement_searches_skipped": 0,
                "replacement_searches_failed": 0,
            },
            label="enabled_scan_3_repeat",
        )
        mq, total, unexpected = torznab.snapshot()
        assert (mq, total, unexpected) == (1, 1, []), (
            f"repeat scan triggered extra Torznab query: movie_queries={mq} total={total} unexpected={len(unexpected)}"
        )

        # Restart daemon and scan 4 -> durable claim prevents any new search.
        daemon.stop()
        daemon = MonarrDaemon(binary, cfg_path, env, work_cwd, web_port)
        daemon.start()
        st4, p4 = http_json(
            daemon.port,
            "POST",
            "/api/v1/integrity/scan",
            token=auth_token,
            body=scan_body,
            secrets_and_paths=secret_values,
        )
        assert st4 == 200, f"enabled_scan_4_restart failed: expected HTTP 200, got HTTP {st4}"
        assert_detailed_corrupt_scan(
            p4,
            media_sha,
            expected_reacquire_recommended=False,
            expected_counts={
                "replacement_search_candidates": 0,
                "replacement_searches_claimed": 0,
                "replacement_searches_triggered": 0,
                "replacement_searches_skipped": 0,
                "replacement_searches_failed": 0,
            },
            label="enabled_scan_4_restart",
        )
        mq, total, unexpected = torznab.snapshot()
        assert (mq, total, unexpected) == (1, 1, []), (
            f"post-restart scan triggered extra Torznab query: movie_queries={mq} total={total} unexpected={len(unexpected)}"
        )
        daemon.stop()

        # Verify zero grabs and unchanged source files.
        rc_cp2, _, _ = run_cli(binary, ["-c", str(cfg_path), "db", "checkpoint"], env, work_cwd)
        assert rc_cp2 == 0, f"post-run db checkpoint failed: rc={rc_cp2}"
        assert arr_backup.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM transfer_bindings") == [(0,)]
        assert arr_backup.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM grab_history") == [(0,)]
        claims = arr_backup.query_sqlite_ro(
            db_path,
            "SELECT key FROM kv_settings WHERE key LIKE 'checkrr.replacement_claim.v1:%'",
        )
        assert len(claims) == 1, f"expected 1 durable claim row, got {len(claims)}"
        assert_source_unchanged(media_file, corrupt_bytes, media_sha, media_dev, media_ino)
        assert sorted(p.name for p in movie_dir.iterdir()) == [media_file.name]
        print("PASS enabled_repeated_ffprobe_single_search_restart_idempotent", flush=True)
    finally:
        if daemon is not None:
            daemon.stop()
        torznab.stop()


def run_disabled_control(binary, ffprobe_bin, ffmpeg_bin, root):
    ctrl_dir = root / "disabled-control"
    home_dir = ctrl_dir / "home"
    tmp_dir = ctrl_dir / "tmp"
    work_cwd = ctrl_dir / "cwd"
    for d in (ctrl_dir, home_dir, tmp_dir, work_cwd):
        d.mkdir(mode=0o700, parents=True, exist_ok=True)
        os.chmod(d, 0o700)

    env = daemon_env(tmp_dir, home_dir, ffprobe_bin, ffmpeg_bin)
    db_path = ctrl_dir / "data" / "monarr.db"
    auth_token = secrets.token_hex(24)
    torznab_apikey = secrets.token_hex(16)
    secret_values = (auth_token, torznab_apikey, str(db_path))
    web_port = arr_backup.free_loopback_port()

    torznab = LoopbackTorznabServer(torznab_apikey)
    torznab.start()
    daemon = None
    try:
        cfg_path, movie_root = write_test_config(
            ctrl_dir,
            db_path,
            auth_token,
            web_port,
            torznab.port,
            torznab_apikey,
            trigger_reacquire_on_corrupt=False,
        )
        rc, _, _ = run_cli(binary, ["-c", str(cfg_path), "db", "check"], env, work_cwd)
        assert rc == 0, f"disabled control db check failed: rc={rc}"

        movie_dir = movie_root / "Disabled Control Movie (2025)"
        movie_dir.mkdir(mode=0o700)
        os.chmod(movie_dir, 0o700)
        media_file = movie_dir / "Disabled.Control.Movie.2025.1080p.WEB-DL.mkv"
        corrupt_bytes = b"MONARR_P09D_DISABLED_CONTROL_BYTES\x00" * 32
        media_file.write_bytes(corrupt_bytes)
        os.chmod(media_file, 0o600)
        media_sha = sha256_file(media_file)

        daemon = MonarrDaemon(binary, cfg_path, env, work_cwd, web_port)
        daemon.start()
        status_add, created = http_json(
            daemon.port,
            "POST",
            "/api/v1/library",
            token=auth_token,
            body={
                "kind": "movie",
                "title": "Disabled Control Movie",
                "year": 2025,
                "monitored": True,
                "root_path": str(movie_dir),
            },
            secrets_and_paths=secret_values,
        )
        assert status_add == 201, (
            f"disabled control movie add failed: expected HTTP 201, got HTTP {status_add}"
        )
        catalog_item_id = created["id"]
        daemon.stop()

        rc_cp, _, _ = run_cli(binary, ["-c", str(cfg_path), "db", "checkpoint"], env, work_cwd)
        assert rc_cp == 0, f"disabled control checkpoint failed: rc={rc_cp}"
        media_dev, media_ino, _ = seed_active_media_file(
            db_path, "mf-p09d-disabled", catalog_item_id, media_file
        )

        daemon = MonarrDaemon(binary, cfg_path, env, work_cwd, web_port)
        daemon.start()
        scan_body = {"detailed": True, "use_ffprobe": True, "include_sha256": True}
        for idx, rec in ((1, False), (2, True)):
            st, payload = http_json(
                daemon.port,
                "POST",
                "/api/v1/integrity/scan",
                token=auth_token,
                body=scan_body,
                secrets_and_paths=secret_values,
            )
            assert st == 200, (
                f"disabled control scan {idx} failed: expected HTTP 200, got HTTP {st}"
            )
            assert_detailed_corrupt_scan(
                payload,
                media_sha,
                expected_reacquire_recommended=rec,
                expected_counts=None,
                label=f"disabled_control_scan_{idx}",
            )
        mq, total, unexpected = torznab.snapshot()
        assert (mq, total, unexpected) == (0, 0, []), (
            f"disabled control must issue 0 Torznab queries: movie_queries={mq} total={total} unexpected={len(unexpected)}"
        )
        daemon.stop()

        rc_cp2, _, _ = run_cli(binary, ["-c", str(cfg_path), "db", "checkpoint"], env, work_cwd)
        assert rc_cp2 == 0, f"disabled control post-run checkpoint failed: rc={rc_cp2}"
        assert arr_backup.query_sqlite_ro(
            db_path,
            "SELECT COUNT(*) FROM kv_settings WHERE key LIKE 'checkrr.replacement_claim.v1:%'",
        ) == [(0,)]
        assert arr_backup.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM transfer_bindings") == [(0,)]
        assert arr_backup.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM grab_history") == [(0,)]
        assert_source_unchanged(media_file, corrupt_bytes, media_sha, media_dev, media_ino)
        print("PASS disabled_control_no_claim_no_search", flush=True)
    finally:
        if daemon is not None:
            daemon.stop()
        torznab.stop()


def run_missing_root_control(binary, ffprobe_bin, ffmpeg_bin, root):
    ctrl_dir = root / "missing-root-control"
    home_dir = ctrl_dir / "home"
    tmp_dir = ctrl_dir / "tmp"
    work_cwd = ctrl_dir / "cwd"
    for d in (ctrl_dir, home_dir, tmp_dir, work_cwd):
        d.mkdir(mode=0o700, parents=True, exist_ok=True)
        os.chmod(d, 0o700)

    env = daemon_env(tmp_dir, home_dir, ffprobe_bin, ffmpeg_bin)
    db_path = ctrl_dir / "data" / "monarr.db"
    auth_token = secrets.token_hex(24)
    torznab_apikey = secrets.token_hex(16)
    secret_values = (auth_token, torznab_apikey, str(db_path))
    web_port = arr_backup.free_loopback_port()

    torznab = LoopbackTorznabServer(torznab_apikey)
    torznab.start()
    daemon = None
    try:
        cfg_path, movie_root = write_test_config(
            ctrl_dir,
            db_path,
            auth_token,
            web_port,
            torznab.port,
            torznab_apikey,
            trigger_reacquire_on_corrupt=True,
        )
        rc, _, _ = run_cli(binary, ["-c", str(cfg_path), "db", "check"], env, work_cwd)
        assert rc == 0, f"missing-root control db check failed: rc={rc}"

        missing_movie_dir = movie_root / "Missing Root Movie (2025)"
        missing_movie_dir.mkdir(mode=0o700)
        os.chmod(missing_movie_dir, 0o700)
        media_file = missing_movie_dir / "Missing.Root.Movie.2025.1080p.WEB-DL.wav"
        healthy_bytes = valid_pcm_wav_bytes()
        media_file.write_bytes(healthy_bytes)
        os.chmod(media_file, 0o600)
        media_sha = sha256_file(media_file)

        daemon = MonarrDaemon(binary, cfg_path, env, work_cwd, web_port)
        daemon.start()
        status_add, created = http_json(
            daemon.port,
            "POST",
            "/api/v1/library",
            token=auth_token,
            body={
                "kind": "movie",
                "title": "Missing Root Movie",
                "year": 2025,
                "monitored": True,
                "root_path": str(missing_movie_dir),
            },
            secrets_and_paths=secret_values,
        )
        assert status_add == 201, (
            f"missing-root control movie add failed: expected HTTP 201, got HTTP {status_add}"
        )
        catalog_item_id = created["id"]
        daemon.stop()

        rc_cp, _, _ = run_cli(binary, ["-c", str(cfg_path), "db", "checkpoint"], env, work_cwd)
        assert rc_cp == 0, f"missing-root control checkpoint failed: rc={rc_cp}"
        media_dev, media_ino, media_size = seed_active_media_file(
            db_path, "mf-p09d-missing-root", catalog_item_id, media_file
        )
        expected_mapping = (
            ("mf-p09d-missing-root", catalog_item_id, str(media_file), media_size, media_dev, media_ino, 0),
            (catalog_item_id, "movie", "Missing Root Movie", str(missing_movie_dir), 1),
        )
        assert snapshot_library_mapping(db_path, "mf-p09d-missing-root", catalog_item_id) == expected_mapping

        # Atomically park the movie root via sibling rename so the mount/root is unavailable without deleting media.
        parked_movie_dir = movie_root / ".Missing Root Movie (2025).offline"
        os.replace(missing_movie_dir, parked_movie_dir)
        assert not missing_movie_dir.exists() and parked_movie_dir.is_dir()

        daemon = MonarrDaemon(binary, cfg_path, env, work_cwd, web_port)
        daemon.start()
        scan_body = {"detailed": True, "use_ffprobe": True, "include_sha256": True}
        for idx in (1, 2):
            st, payload = http_json(
                daemon.port,
                "POST",
                "/api/v1/integrity/scan",
                token=auth_token,
                body=scan_body,
                secrets_and_paths=secret_values,
            )
            assert st == 200, (
                f"missing-root control scan {idx} failed: expected HTTP 200, got HTTP {st}"
            )
            assert_missing_root_scan(payload, label=f"missing_root_scan_{idx}")
        mq, total, unexpected = torznab.snapshot()
        assert (mq, total, unexpected) == (0, 0, []), (
            f"missing-root control must issue 0 Torznab queries: movie_queries={mq} total={total} unexpected={len(unexpected)}"
        )
        daemon.stop()

        rc_cp2, _, _ = run_cli(binary, ["-c", str(cfg_path), "db", "checkpoint"], env, work_cwd)
        assert rc_cp2 == 0, f"missing-root control post-run checkpoint failed: rc={rc_cp2}"
        assert arr_backup.query_sqlite_ro(
            db_path,
            "SELECT COUNT(*) FROM kv_settings WHERE key LIKE 'checkrr.replacement_claim.v1:%'",
        ) == [(0,)]
        assert arr_backup.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM transfer_bindings") == [(0,)]
        assert arr_backup.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM grab_history") == [(0,)]
        assert snapshot_library_mapping(db_path, "mf-p09d-missing-root", catalog_item_id) == expected_mapping
        assert arr_backup.query_sqlite_ro(
            db_path,
            "SELECT status FROM postprocess_jobs WHERE id = ?",
            ("checkrr:mf-p09d-missing-root",),
        ) == [("unavailable_mount",)]

        # Remount exact original via atomic sibling rename, reopen daemon, and rescan clean media.
        os.replace(parked_movie_dir, missing_movie_dir)
        assert not parked_movie_dir.exists() and missing_movie_dir.is_dir()
        assert_source_unchanged(media_file, healthy_bytes, media_sha, media_dev, media_ino)

        daemon = MonarrDaemon(binary, cfg_path, env, work_cwd, web_port)
        daemon.start()
        st_restored, payload_restored = http_json(
            daemon.port,
            "POST",
            "/api/v1/integrity/scan",
            token=auth_token,
            body=scan_body,
            secrets_and_paths=secret_values,
        )
        assert st_restored == 200, (
            f"missing-root restored scan failed: expected HTTP 200, got HTTP {st_restored}"
        )
        assert_detailed_healthy_scan(
            payload_restored, media_sha, label="missing_root_restored_scan"
        )
        mq, total, unexpected = torznab.snapshot()
        assert (mq, total, unexpected) == (0, 0, []), (
            f"restored-root rescan must issue 0 Torznab queries: movie_queries={mq} total={total} unexpected={len(unexpected)}"
        )
        daemon.stop()

        rc_cp3, _, _ = run_cli(binary, ["-c", str(cfg_path), "db", "checkpoint"], env, work_cwd)
        assert rc_cp3 == 0, f"missing-root restored checkpoint failed: rc={rc_cp3}"
        assert snapshot_library_mapping(db_path, "mf-p09d-missing-root", catalog_item_id) == expected_mapping
        assert arr_backup.query_sqlite_ro(
            db_path,
            "SELECT status FROM postprocess_jobs WHERE id = ?",
            ("checkrr:mf-p09d-missing-root",),
        ) == [("healthy",)]
        assert arr_backup.query_sqlite_ro(
            db_path,
            "SELECT COUNT(*) FROM kv_settings WHERE key LIKE 'checkrr.replacement_claim.v1:%'",
        ) == [(0,)]
        assert arr_backup.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM transfer_bindings") == [(0,)]
        assert arr_backup.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM grab_history") == [(0,)]
        assert_source_unchanged(media_file, healthy_bytes, media_sha, media_dev, media_ino)
        assert sorted(p.name for p in missing_movie_dir.iterdir()) == [media_file.name]
        print("PASS missing_root_control_unavailable_mount_no_search", flush=True)
        print("PASS missing_root_restored_mount_clean_rescan", flush=True)
    finally:
        if daemon is not None:
            daemon.stop()
        torznab.stop()


def run_truncated_header_valid_trial(binary, ffprobe_bin, ffmpeg_bin, root):
    """Truncated MKV with valid EBML/header metadata must be caught via ffmpeg decode."""
    trial_dir = root / "truncated-valid-header"
    home_dir = trial_dir / "home"
    tmp_dir = trial_dir / "tmp"
    work_cwd = trial_dir / "cwd"
    for d in (trial_dir, home_dir, tmp_dir, work_cwd):
        d.mkdir(mode=0o700, parents=True, exist_ok=True)
        os.chmod(d, 0o700)

    env = daemon_env(tmp_dir, home_dir, ffprobe_bin, ffmpeg_bin)
    db_path = trial_dir / "data" / "monarr.db"
    auth_token = secrets.token_hex(24)
    torznab_apikey = secrets.token_hex(16)
    secret_values = (auth_token, torznab_apikey, str(db_path))
    web_port = arr_backup.free_loopback_port()

    torznab = LoopbackTorznabServer(torznab_apikey)
    torznab.start()
    daemon = None
    try:
        cfg_path, movie_root = write_test_config(
            trial_dir,
            db_path,
            auth_token,
            web_port,
            torznab.port,
            torznab_apikey,
            trigger_reacquire_on_corrupt=True,
        )
        rc, _, _ = run_cli(binary, ["-c", str(cfg_path), "db", "check"], env, work_cwd)
        assert rc == 0, f"truncated trial db check failed: rc={rc}"

        movie_dir = movie_root / "Truncated Header Trial (2025)"
        movie_dir.mkdir(mode=0o700)
        os.chmod(movie_dir, 0o700)
        media_file = movie_dir / "Truncated.Header.Trial.2025.1080p.WEB-DL.mkv"
        raw_full = trial_dir / "full.mkv"
        gen_proc = sp.run(
            [
                ffmpeg_bin,
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=12",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000",
                "-t",
                "5",
                "-c:v",
                "mpeg4",
                "-c:a",
                "pcm_s16le",
                str(raw_full),
            ],
            env=env,
            cwd=str(work_cwd),
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        assert gen_proc.returncode == 0, f"ffmpeg fixture generation failed: rc={gen_proc.returncode}"
        full_bytes = raw_full.read_bytes()
        truncated_bytes = full_bytes[: max(4096, (len(full_bytes) * 45) // 100)]
        media_file.write_bytes(truncated_bytes)
        os.chmod(media_file, 0o600)
        raw_full.unlink()
        media_sha = sha256_file(media_file)

        # Confirm ffprobe sees a valid Matroska header while ffmpeg decode catches truncation.
        probe_check = sp.run(
            [ffprobe_bin, "-v", "error", "-show_format", "-show_streams", "-of", "json", str(media_file)],
            env=env,
            cwd=str(work_cwd),
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        assert probe_check.returncode == 0, "truncated MKV fixture must still parse in ffprobe"

        daemon = MonarrDaemon(binary, cfg_path, env, work_cwd, web_port)
        daemon.start()
        status_add, created = http_json(
            daemon.port,
            "POST",
            "/api/v1/library",
            token=auth_token,
            body={
                "kind": "movie",
                "title": "Truncated Header Trial",
                "year": 2025,
                "monitored": True,
                "root_path": str(movie_dir),
            },
            secrets_and_paths=secret_values,
        )
        assert status_add == 201, f"truncated trial movie add failed: HTTP {status_add}"
        catalog_item_id = created["id"]
        daemon.stop()

        rc_cp, _, _ = run_cli(binary, ["-c", str(cfg_path), "db", "checkpoint"], env, work_cwd)
        assert rc_cp == 0, f"truncated trial checkpoint failed: rc={rc_cp}"
        media_dev, media_ino, _ = seed_active_media_file(
            db_path, "mf-p09d-trunc-hdr", catalog_item_id, media_file
        )

        daemon = MonarrDaemon(binary, cfg_path, env, work_cwd, web_port)
        daemon.start()
        scan_body = {"detailed": True, "use_ffprobe": True, "include_sha256": True}
        st1, p1 = http_json(
            daemon.port,
            "POST",
            "/api/v1/integrity/scan",
            token=auth_token,
            body=scan_body,
            secrets_and_paths=secret_values,
        )
        assert st1 == 200, f"trunc_scan_1 failed: HTTP {st1}"
        assert_detailed_corrupt_scan(
            p1,
            media_sha,
            expected_reacquire_recommended=False,
            expected_counts={
                "replacement_search_candidates": 0,
                "replacement_searches_claimed": 0,
                "replacement_searches_triggered": 0,
                "replacement_searches_skipped": 0,
                "replacement_searches_failed": 0,
            },
            label="trunc_scan_1",
            allowed_probe_methods=("ffmpeg_decode",),
        )
        assert torznab.snapshot() == (0, 0, [])

        st2, p2 = http_json(
            daemon.port,
            "POST",
            "/api/v1/integrity/scan",
            token=auth_token,
            body=scan_body,
            secrets_and_paths=secret_values,
        )
        assert st2 == 200, f"trunc_scan_2 failed: HTTP {st2}"
        assert_detailed_corrupt_scan(
            p2,
            media_sha,
            expected_reacquire_recommended=True,
            expected_counts={
                "replacement_search_candidates": 1,
                "replacement_searches_claimed": 1,
                "replacement_searches_triggered": 1,
                "replacement_searches_skipped": 0,
                "replacement_searches_failed": 0,
            },
            label="trunc_scan_2",
            allowed_probe_methods=("ffmpeg_decode",),
        )
        assert torznab.snapshot() == (1, 1, [])

        # Repeat scan + restart remain single-search idempotent.
        daemon.stop()
        daemon = MonarrDaemon(binary, cfg_path, env, work_cwd, web_port)
        daemon.start()
        st3, p3 = http_json(
            daemon.port,
            "POST",
            "/api/v1/integrity/scan",
            token=auth_token,
            body=scan_body,
            secrets_and_paths=secret_values,
        )
        assert st3 == 200, f"trunc_scan_3_restart failed: HTTP {st3}"
        assert_detailed_corrupt_scan(
            p3,
            media_sha,
            expected_reacquire_recommended=False,
            expected_counts={
                "replacement_search_candidates": 0,
                "replacement_searches_claimed": 0,
                "replacement_searches_triggered": 0,
                "replacement_searches_skipped": 0,
                "replacement_searches_failed": 0,
            },
            label="trunc_scan_3_restart",
            allowed_probe_methods=("ffmpeg_decode",),
        )
        assert torznab.snapshot() == (1, 1, [])
        daemon.stop()

        rc_cp2, _, _ = run_cli(binary, ["-c", str(cfg_path), "db", "checkpoint"], env, work_cwd)
        assert rc_cp2 == 0
        assert arr_backup.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM transfer_bindings") == [(0,)]
        assert arr_backup.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM grab_history") == [(0,)]
        claims = arr_backup.query_sqlite_ro(
            db_path,
            "SELECT key FROM kv_settings WHERE key LIKE 'checkrr.replacement_claim.v1:%'",
        )
        assert len(claims) == 1
        assert_source_unchanged(media_file, truncated_bytes, media_sha, media_dev, media_ino)
        print("PASS truncated_valid_header_ffmpeg_decode_single_search", flush=True)
    finally:
        if daemon is not None:
            daemon.stop()
        torznab.stop()


def verify_integrity_response_regressions():
    sha = "a" * 64
    base_counts = {
        "replacement_search_candidates": 1,
        "replacement_searches_claimed": 1,
        "replacement_searches_triggered": 1,
        "replacement_searches_skipped": 0,
        "replacement_searches_failed": 0,
    }
    valid_payload = {
        "report": {
            "scanned": 1,
            "total_library_files": 1,
            "healthy": 0,
            "corrupt": 1,
            "results": [{"healthy": False, "reacquire_recommended": True}],
        },
        "entries": [
            {
                "probe": {
                    "healthy": False,
                    "ffprobe_available": True,
                    "probe_method": "ffprobe",
                    "sha256": sha,
                    "detail": "ffprobe failed (exit Some(1)): Invalid data found when processing input",
                }
            }
        ],
        **base_counts,
    }
    assert_detailed_corrupt_scan(valid_payload, sha, True, base_counts, "reg_valid")

    bad_payload = json.loads(json.dumps(valid_payload))
    bad_payload["entries"][0]["probe"]["probe_method"] = "magic_tail_fallback"
    failed = False
    try:
        assert_detailed_corrupt_scan(bad_payload, sha, True, base_counts, "reg_fallback")
    except AssertionError:
        failed = True
    assert failed, "fallback probe_method must be rejected when ffprobe is required"

    deferred_payload = {"deferred": True, "report": valid_payload["report"], "entries": valid_payload["entries"]}
    failed = False
    try:
        assert_detailed_corrupt_scan(deferred_payload, sha, True, None, "reg_deferred")
    except AssertionError:
        failed = True
    assert failed, "deferred scan must not be silently accepted"

    zero_counts = {k: 0 for k in base_counts}
    missing_payload = {
        "report": {
            "scanned": 1,
            "total_library_files": 1,
            "healthy": 0,
            "corrupt": 0,
            "results": [
                {
                    "healthy": False,
                    "reacquire_recommended": False,
                    "detail": "unavailable mount: root '/tmp/missing' unreachable",
                }
            ],
        },
        "entries": [
            {
                "probe": {
                    "healthy": False,
                    "ffprobe_available": False,
                    "probe_method": "mount_check",
                    "sha256": None,
                    "detail": "unavailable mount: root '/tmp/missing' unreachable",
                }
            }
        ],
        **zero_counts,
    }
    assert_missing_root_scan(missing_payload, "reg_missing_valid")

    bad_missing = json.loads(json.dumps(missing_payload))
    bad_missing["report"]["corrupt"] = 1
    failed = False
    try:
        assert_missing_root_scan(bad_missing, "reg_missing_corrupt")
    except AssertionError:
        failed = True
    assert failed, "missing root scan must not classify as corrupt"

    healthy_payload = {
        "report": {
            "scanned": 1,
            "total_library_files": 1,
            "healthy": 1,
            "corrupt": 0,
            "results": [{"healthy": True, "reacquire_recommended": False}],
        },
        "entries": [
            {
                "probe": {
                    "healthy": True,
                    "ffprobe_available": True,
                    "probe_method": "ffprobe",
                    "sha256": sha,
                    "format_name": "wav",
                    "stream_count": 1,
                    "detail": "ffprobe ok (format=wav, streams=1)",
                }
            }
        ],
        **zero_counts,
    }
    assert_detailed_healthy_scan(healthy_payload, sha, "reg_healthy_valid")

    bad_healthy = json.loads(json.dumps(healthy_payload))
    bad_healthy["entries"][0]["probe"]["probe_method"] = "magic_tail_fallback"
    failed = False
    try:
        assert_detailed_healthy_scan(bad_healthy, sha, "reg_healthy_fallback")
    except AssertionError:
        failed = True
    assert failed, "healthy scan must require ffprobe probe_method"

    decode_payload = json.loads(json.dumps(valid_payload))
    decode_payload["entries"][0]["probe"]["probe_method"] = "ffmpeg_decode"
    decode_payload["entries"][0]["probe"]["detail"] = (
        "ffmpeg decode truncated (decoded 2.00s < 5.00s expected)"
    )
    assert_detailed_corrupt_scan(
        decode_payload,
        sha,
        True,
        base_counts,
        "reg_ffmpeg_decode",
        allowed_probe_methods=("ffmpeg_decode",),
    )

    wav = valid_pcm_wav_bytes()
    assert wav[:4] == b"RIFF" and wav[8:12] == b"WAVE" and len(wav) == 44 + 160 * 2


def verify_livez_non_json_regression():
    class ProbeHandler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/livez":
                body = b"ok"
                status = 200
            elif self.path == "/err":
                body = b"opaque-non-json-error"
                status = 500
            else:
                body = b'{"leaked":"secret-token"}'
                status = 200
            self.send_response(status)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format, *args):
            return

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), ProbeHandler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        st_live, body_live, _ = arr_backup.raw_http(port, "GET", "/livez")
        assert st_live == 200 and body_live == b"ok", (
            f"expected HTTP 200 'ok' from /livez, got HTTP {st_live}"
        )

        st_err, parsed_err = http_json(port, "GET", "/err")
        assert st_err == 500 and parsed_err == {"_non_json": True, "status": 500}, (
            f"non-JSON HTTP {st_err} must not expose raw response body"
        )

        leaked = False
        try:
            http_json(port, "GET", "/leak", secrets_and_paths=("secret-token",))
        except AssertionError:
            leaked = True
        assert leaked, "http_json must reject responses containing secrets"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    os.umask(0o077)
    verify_integrity_response_regressions()
    verify_livez_non_json_regression()
    if args.self_test:
        print("PASS self_test verify_integrity_search", flush=True)
        return 0

    binary, ffprobe_bin, ffmpeg_bin = validate_environment(args.binary)
    root = Path(tempfile.mkdtemp(prefix="monarr-p09d-integrity-")).resolve()
    try:
        os.chmod(root, 0o700)
        run_enabled_trial(binary, ffprobe_bin, ffmpeg_bin, root)
        run_truncated_header_valid_trial(binary, ffprobe_bin, ffmpeg_bin, root)
        run_disabled_control(binary, ffprobe_bin, ffmpeg_bin, root)
        run_missing_root_control(binary, ffprobe_bin, ffmpeg_bin, root)
        print("PASS all p09d_integrity_replacement_search", flush=True)
        return 0
    finally:
        arr_backup.cleanup_tempdir(root)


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
