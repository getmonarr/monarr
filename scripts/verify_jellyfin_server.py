#!/usr/bin/env python3
"""Independent offline qualification of `monarr external-library` against real Jellyfin."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

_SCRIPTS_DIR = Path(__file__).resolve().parent
if str(_SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS_DIR))

import verify_external_library as vel  # noqa: E402

JELLYFIN_PORT = 8096
JELLYFIN_ORIGIN = f"http://127.0.0.1:{JELLYFIN_PORT}"
JELLYFIN_USERS = "/Users"
WORK_ROOT = Path("/work")
STARTUP_TIMEOUT_SECS = 60.0
LIBRARY_DISCOVERY_TIMEOUT_SECS = 30.0
LIBRARY_SCAN_TIMEOUT_SECS = 60.0
SHUTDOWN_TIMEOUT_SECS = 15.0
FFMPEG_TIMEOUT_SECS = 30.0
HTTP_TIMEOUT_SECS = 5.0

PROXY_ENV_VARS = (
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "FTP_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "ftp_proxy",
    "no_proxy",
)

AUTH_CLIENT_HEADER = (
    'MediaBrowser Client="MonarrQual", '
    'Device="OfflineContainer", '
    'DeviceId="monarr-qual-1", '
    'Version="1.0.0"'
)

WATCH_STATE_LEAKAGE_MARKERS = (
    "PlaybackPositionTicks",
    "position_ticks",
    "PlayCount",
    "play_count",
    "LastPlayedDate",
    "last_played_at",
    "UserData",
    '"observed"',
)


class QualificationError(Exception):
    """Structured failure with distinct stage and optional safe HTTP status."""

    def __init__(
        self,
        stage: str,
        reason: str,
        http_status: int | None = None,
    ) -> None:
        super().__init__(reason)
        self.stage = stage
        self.reason = reason
        self.http_status = http_status

    def format_safe(self) -> str:
        status = str(self.http_status) if self.http_status is not None else "none"
        return f"FAIL stage={self.stage} http_status={status} reason={self.reason}"


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Refuse all HTTP 3xx redirects."""

    def redirect_request(  # type: ignore[override]
        self,
        req: urllib.request.Request,
        fp: object,
        code: int,
        msg: str,
        headers: object,
        newurl: str,
    ) -> urllib.request.Request | None:
        raise urllib.error.HTTPError(
            req.full_url,
            code,
            "redirect refused",
            headers,  # type: ignore[arg-type]
            fp,  # type: ignore[arg-type]
        )


def _build_loopback_opener() -> urllib.request.OpenerDirector:
    return urllib.request.build_opener(
        urllib.request.ProxyHandler({}),
        _NoRedirectHandler(),
    )


def ensure_loopback_url(url: str, stage: str) -> str:
    parsed = urllib.parse.urlsplit(url)
    if (
        parsed.scheme != "http"
        or parsed.hostname != "127.0.0.1"
        or parsed.port != JELLYFIN_PORT
    ):
        raise QualificationError(stage, "non-loopback or unexpected target URL")
    return url


def http_json(
    opener: urllib.request.OpenerDirector,
    method: str,
    path: str,
    stage: str,
    *,
    body: dict[str, object] | None = None,
    headers: dict[str, str] | None = None,
    expected_statuses: tuple[int, ...] = (200,),
    timeout: float = HTTP_TIMEOUT_SECS,
) -> tuple[int, object]:
    url = ensure_loopback_url(f"{JELLYFIN_ORIGIN}{path}", stage)
    req_headers = {"Accept": "application/json"}
    if headers:
        req_headers.update(headers)
    data: bytes | None = None
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        req_headers["Content-Type"] = "application/json"

    req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    try:
        with opener.open(req, timeout=timeout) as resp:
            status = int(resp.status)
            raw = resp.read()
    except urllib.error.HTTPError as exc:
        raise QualificationError(
            stage,
            f"HTTP {method} failed",
            http_status=int(exc.code),
        ) from None
    except urllib.error.URLError:
        raise QualificationError(stage, f"HTTP {method} loopback error") from None
    except TimeoutError:
        raise QualificationError(stage, f"HTTP {method} timed out") from None

    if status not in expected_statuses:
        raise QualificationError(
            stage,
            f"unexpected HTTP status for {method}",
            http_status=status,
        )

    if not raw:
        return status, None
    try:
        return status, json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise QualificationError(
            stage,
            "invalid JSON response",
            http_status=status,
        ) from None


def check_no_proxies(environ: dict[str, str] | os._Environ[str]) -> None:
    for var in PROXY_ENV_VARS:
        if environ.get(var, "").strip():
            raise QualificationError("preflight", "proxy environment variable set")


def check_linux_networkless_loopback() -> None:
    if sys.platform != "linux":
        raise QualificationError("preflight", "must run inside Linux container")

    check_no_proxies(os.environ)

    net_dir = Path("/sys/class/net")
    if not (net_dir / "lo").exists():
        raise QualificationError("preflight", "loopback interface unavailable")

    for iface in net_dir.iterdir():
        if iface.name == "lo":
            continue
        operstate_path = iface / "operstate"
        if operstate_path.is_file():
            state = operstate_path.read_text(encoding="utf-8").strip().lower()
            if state == "up":
                raise QualificationError("preflight", "non-loopback interface is up")

    route_path = Path("/proc/net/route")
    if route_path.is_file():
        lines = route_path.read_text(encoding="utf-8").splitlines()
        for line in lines[1:]:
            parts = line.split()
            if parts and parts[0] != "lo":
                raise QualificationError("preflight", "non-loopback route present")

    try:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.bind(("127.0.0.1", JELLYFIN_PORT))
    except OSError:
        raise QualificationError("preflight", "default Jellyfin port is not clean") from None


def validate_executable(path: Path, label: str) -> Path:
    resolved = path.expanduser().resolve()
    if not resolved.is_file() or not os.access(resolved, os.X_OK):
        raise QualificationError("preflight", f"{label} is not executable")
    return resolved


def assert_safe_output(
    output: str,
    stage: str,
    extra_secrets: tuple[str, ...],
    forbidden_paths: tuple[str, ...],
    forbidden_identifiers: tuple[str, ...] = (),
    *,
    forbid_watch_markers: bool = False,
) -> None:
    try:
        vel.assert_no_leakage(output, stage)
    except AssertionError:
        raise QualificationError(stage, "forbidden marker leaked in output") from None

    for secret in extra_secrets:
        if secret and secret in output:
            raise QualificationError(stage, "synthetic credential leaked in output")

    for ident in forbidden_identifiers:
        if ident and ident in output:
            raise QualificationError(stage, "identifier leaked in output")

    for raw_path in forbidden_paths:
        if raw_path and raw_path in output:
            raise QualificationError(stage, "raw filesystem path leaked in output")

    if forbid_watch_markers:
        for marker in WATCH_STATE_LEAKAGE_MARKERS:
            if marker in output:
                raise QualificationError(stage, "watch-state marker leaked in output")


def generate_short_video(ffmpeg_bin: Path, movies_dir: Path) -> Path:
    movie_dir = movies_dir / "Qualification Movie (2024)"
    movie_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(movie_dir, 0o700)
    video_path = movie_dir / "Qualification Movie (2024).mp4"

    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(movies_dir.parent),
        "TMPDIR": str(movies_dir.parent),
    }
    cmd = [
        str(ffmpeg_bin),
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=160x90:d=1:r=1",
        "-c:v",
        "mpeg4",
        "-pix_fmt",
        "yuv420p",
        str(video_path),
    ]
    try:
        proc = subprocess.run(
            cmd,
            env=env,
            capture_output=True,
            text=True,
            timeout=FFMPEG_TIMEOUT_SECS,
            check=False,
        )
    except subprocess.TimeoutExpired:
        raise QualificationError("generate_media", "ffmpeg timed out") from None

    if proc.returncode != 0 or not video_path.is_file() or video_path.stat().st_size == 0:
        raise QualificationError("generate_media", "ffmpeg failed to create synthetic video")
    return video_path


def build_jellyfin_env(
    server_bin: Path,
    ffmpeg_bin: Path,
    jf_root: Path,
    *,
    platform: str = sys.platform,
) -> dict[str, str]:
    """Build the isolated Jellyfin launch environment."""
    jf_config = jf_root / "config"
    jf_data = jf_root / "data"
    jf_log = jf_root / "log"
    jf_cache = jf_root / "cache"
    jf_home = jf_root / "home"
    jf_tmp = jf_root / "tmp"
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(jf_home),
        "TMPDIR": str(jf_tmp),
        "XDG_CONFIG_HOME": str(jf_config),
        "XDG_DATA_HOME": str(jf_data),
        "XDG_CACHE_HOME": str(jf_cache),
        "XDG_STATE_HOME": str(jf_log),
        "JELLYFIN_CONFIG_DIR": str(jf_config),
        "JELLYFIN_DATA_DIR": str(jf_data),
        "JELLYFIN_LOG_DIR": str(jf_log),
        "JELLYFIN_CACHE_DIR": str(jf_cache),
        "JELLYFIN_FFMPEG": str(ffmpeg_bin),
        "DOTNET_CLI_TELEMETRY_OPTOUT": "1",
    }
    if platform == "linux":
        env["LD_LIBRARY_PATH"] = str(server_bin.parent)
    return env


def launch_jellyfin(
    server_bin: Path,
    ffmpeg_bin: Path,
    jf_root: Path,
) -> tuple[subprocess.Popen[bytes], object, object]:
    jf_config = jf_root / "config"
    jf_data = jf_root / "data"
    jf_log = jf_root / "log"
    jf_cache = jf_root / "cache"
    jf_home = jf_root / "home"
    jf_tmp = jf_root / "tmp"
    for d in (jf_config, jf_data, jf_log, jf_cache, jf_home, jf_tmp):
        d.mkdir(parents=True, exist_ok=True)
        os.chmod(d, 0o700)

    env = build_jellyfin_env(server_bin, ffmpeg_bin, jf_root)
    cmd = [
        str(server_bin),
        "--configdir",
        str(jf_config),
        "--datadir",
        str(jf_data),
        "--logdir",
        str(jf_log),
        "--cachedir",
        str(jf_cache),
        "--nowebclient",
        "--ffmpeg",
        str(ffmpeg_bin),
    ]
    stdout_f = (jf_log / "stdout.log").open("wb")
    stderr_f = (jf_log / "stderr.log").open("wb")
    try:
        proc = subprocess.Popen(
            cmd,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=stdout_f,
            stderr=stderr_f,
            start_new_session=True,
        )
    except OSError:
        stdout_f.close()
        stderr_f.close()
        raise QualificationError("jellyfin_startup", "failed to spawn Jellyfin") from None
    return proc, stdout_f, stderr_f


def wait_for_jellyfin_ready(
    proc: subprocess.Popen[bytes],
    opener: urllib.request.OpenerDirector,
) -> None:
    deadline = time.monotonic() + STARTUP_TIMEOUT_SECS
    last_status: int | None = None
    while time.monotonic() < deadline:
        rc = proc.poll()
        if rc is not None:
            raise QualificationError(
                "jellyfin_startup",
                f"server exited during startup (code {rc})",
            )
        try:
            status, payload = http_json(
                opener,
                "GET",
                "/System/Info/Public",
                "jellyfin_startup",
                expected_statuses=(200,),
                timeout=2.0,
            )
            if isinstance(payload, dict) and isinstance(payload.get("Id"), str):
                return
            last_status = status
        except QualificationError as exc:
            last_status = exc.http_status
        time.sleep(0.5)

    raise QualificationError(
        "jellyfin_startup",
        "timed out waiting for Jellyfin public endpoint",
        http_status=last_status,
    )


def shutdown_jellyfin(proc: subprocess.Popen[bytes] | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=SHUTDOWN_TIMEOUT_SECS)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5.0)


def complete_startup_wizard(
    opener: urllib.request.OpenerDirector,
    username: str,
    password: str,
) -> None:
    http_json(
        opener,
        "POST",
        "/Startup/Configuration",
        "startup_wizard",
        body={
            "UICulture": "en-US",
            "MetadataCountryCode": "US",
            "PreferredMetadataLanguage": "en",
        },
        expected_statuses=(200, 204),
    )
    http_json(
        opener,
        "GET",
        "/Startup/User",
        "startup_wizard",
        expected_statuses=(200,),
    )
    http_json(
        opener,
        "POST",
        "/Startup/User",
        "startup_wizard",
        body={"Name": username, "Password": password},
        expected_statuses=(200, 204),
    )
    http_json(
        opener,
        "POST",
        "/Startup/RemoteAccess",
        "startup_wizard",
        body={"EnableRemoteAccess": False, "EnableAutomaticPortMapping": False},
        expected_statuses=(200, 204),
    )
    http_json(
        opener,
        "POST",
        "/Startup/Complete",
        "startup_wizard",
        body={},
        expected_statuses=(200, 204),
    )


def authenticate_synthetic_user(
    opener: urllib.request.OpenerDirector,
    username: str,
    password: str,
) -> tuple[str, str, str]:
    _, auth_data = http_json(
        opener,
        "POST",
        f"{JELLYFIN_USERS}/AuthenticateByName",
        "authenticate",
        body={"Username": username, "Pw": password},
        headers={"Authorization": AUTH_CLIENT_HEADER},
        expected_statuses=(200,),
    )
    if not isinstance(auth_data, dict):
        raise QualificationError("authenticate", "unexpected auth payload type")

    token = auth_data.get("AccessToken")
    server_id = auth_data.get("ServerId")
    user_obj = auth_data.get("User")
    viewer_id = user_obj.get("Id") if isinstance(user_obj, dict) else None
    if not (
        isinstance(token, str)
        and token
        and isinstance(server_id, str)
        and server_id
        and isinstance(viewer_id, str)
        and viewer_id
    ):
        raise QualificationError("authenticate", "missing token, server, or viewer id")

    _, pub_data = http_json(
        opener,
        "GET",
        "/System/Info/Public",
        "authenticate",
        expected_statuses=(200,),
    )
    if not isinstance(pub_data, dict) or pub_data.get("Id") != server_id:
        raise QualificationError("authenticate", "public server id mismatch")

    return token, server_id, viewer_id


def extract_unique_movie_edition(items_data: object, stage: str) -> tuple[str, str]:
    """Extract the unique (item_id, source_id) from a Jellyfin Items response."""
    if not isinstance(items_data, dict):
        raise QualificationError(stage, "unexpected movie items payload")

    total = items_data.get("TotalRecordCount")
    found = items_data.get("Items")
    if (
        not isinstance(total, int)
        or isinstance(total, bool)
        or total != 1
        or not isinstance(found, list)
        or len(found) != 1
    ):
        raise QualificationError(stage, "expected exactly one indexed movie")

    item = found[0]
    if not isinstance(item, dict):
        raise QualificationError(stage, "unexpected movie item entry")
    item_id = item.get("Id")
    if not isinstance(item_id, str) or not item_id:
        raise QualificationError(stage, "missing indexed movie id")

    media_sources = item.get("MediaSources")
    if not isinstance(media_sources, list) or len(media_sources) != 1:
        raise QualificationError(stage, "expected exactly one movie media source")

    source = media_sources[0]
    if not isinstance(source, dict):
        raise QualificationError(stage, "unexpected media source entry")
    source_id = source.get("Id")
    if not isinstance(source_id, str) or not source_id:
        raise QualificationError(stage, "missing movie media source id")

    return item_id, source_id


def build_jellyfin_items_path(
    viewer_id: str,
    library_id: str,
    *,
    start_index: int = 0,
    limit: int = 100,
    fields: str = "MediaSources",
) -> str:
    """Build the Jellyfin /Items discovery path matching external/http.rs."""
    qs = urllib.parse.urlencode(
        [
            ("UserId", viewer_id),
            ("ParentId", library_id),
            ("StartIndex", str(start_index)),
            ("Limit", str(limit)),
            ("Recursive", "true"),
            ("Fields", fields),
            ("IncludeItemTypes", "Movie,Episode"),
            ("EnableTotalRecordCount", "true"),
        ]
    )
    return f"/Items?{qs}"


def assert_unique_movie_played(
    items_data: object,
    expected_item_id: str,
    stage: str,
) -> None:
    """Verify actual Jellyfin server UserData reports Played=True for the unique movie."""
    if not isinstance(items_data, dict):
        raise QualificationError(stage, "unexpected movie items payload")

    total = items_data.get("TotalRecordCount")
    found = items_data.get("Items")
    if (
        not isinstance(total, int)
        or isinstance(total, bool)
        or total != 1
        or not isinstance(found, list)
        or len(found) != 1
    ):
        raise QualificationError(stage, "expected exactly one indexed movie")

    item = found[0]
    if not isinstance(item, dict) or item.get("Id") != expected_item_id:
        raise QualificationError(stage, "unexpected movie item entry")

    user_data = item.get("UserData")
    if not isinstance(user_data, dict) or user_data.get("Played") is not True:
        raise QualificationError(stage, "server UserData did not report Played=true")


def mark_movie_played(
    opener: urllib.request.OpenerDirector,
    token: str,
    viewer_id: str,
    library_id: str,
    item_id: str,
) -> None:
    """Mark the disposable movie played for the synthetic viewer and verify server UserData."""
    headers = {"Authorization": f'{AUTH_CLIENT_HEADER}, Token="{token}"'}
    _, played_data = http_json(
        opener,
        "POST",
        f"{JELLYFIN_USERS}/{urllib.parse.quote(viewer_id)}/PlayedItems/{urllib.parse.quote(item_id)}",
        "jellyfin_mark_played",
        headers=headers,
        expected_statuses=(200, 204),
    )
    if isinstance(played_data, dict) and played_data.get("Played") is not True:
        raise QualificationError(
            "jellyfin_mark_played",
            "mark-played response did not report Played=true",
        )

    items_path = build_jellyfin_items_path(
        viewer_id,
        library_id,
        start_index=0,
        limit=100,
        fields="MediaSources,UserData",
    )
    _, items_data = http_json(
        opener,
        "GET",
        items_path,
        "jellyfin_mark_played",
        headers=headers,
        expected_statuses=(200,),
    )
    assert_unique_movie_played(items_data, item_id, "jellyfin_mark_played")


def summarize_items_counts(items_data: object) -> tuple[int, int, int]:
    """Return (movie_count, total, media_sources_count) as safe numeric diagnostics."""
    if not isinstance(items_data, dict):
        return 0, 0, 0

    raw_total = items_data.get("TotalRecordCount")
    total = raw_total if isinstance(raw_total, int) and not isinstance(raw_total, bool) else 0

    found = items_data.get("Items")
    if not isinstance(found, list):
        return 0, total, 0

    movie_count = len(found)
    media_sources_count = 0
    for item in found:
        if isinstance(item, dict):
            sources = item.get("MediaSources")
            if isinstance(sources, list):
                media_sources_count += len(sources)
    return movie_count, total, media_sources_count


def format_items_diagnostics(items_data: object) -> str:
    """Format safe numeric-only diagnostics for item discovery failures."""
    movie_count, total, media_sources_count = summarize_items_counts(items_data)
    return f"movie_count={movie_count} total={total} media_sources={media_sources_count}"


def verify_virtual_folder_location(
    virtual_folders: object,
    library_id: str,
    movies_dir: Path,
    stage: str,
) -> None:
    """Verify the created Movies virtual folder includes the expected media path."""
    if not isinstance(virtual_folders, list):
        raise QualificationError(stage, "unexpected virtual folders payload")

    expected_path = str(movies_dir)
    matched_folder: dict[str, object] | None = None
    for entry in virtual_folders:
        if not isinstance(entry, dict):
            continue
        item_id = entry.get("ItemId")
        name = entry.get("Name")
        collection_type = entry.get("CollectionType")
        if (
            (isinstance(item_id, str) and item_id == library_id)
            or name == "Movies"
            or collection_type == "movies"
        ):
            matched_folder = entry
            break

    if matched_folder is None:
        raise QualificationError(stage, "Movies virtual folder not found")

    locations = matched_folder.get("Locations")
    if isinstance(locations, list) and expected_path in locations:
        return

    lib_opts = matched_folder.get("LibraryOptions")
    if isinstance(lib_opts, dict):
        path_infos = lib_opts.get("PathInfos")
        if isinstance(path_infos, list):
            for info in path_infos:
                if isinstance(info, dict) and info.get("Path") == expected_path:
                    return

    raise QualificationError(stage, "Movies library location mismatch")


def create_movies_library_and_wait(
    opener: urllib.request.OpenerDirector,
    token: str,
    viewer_id: str,
    movies_dir: Path,
) -> tuple[str, str, str]:
    auth_header = f'{AUTH_CLIENT_HEADER}, Token="{token}"'
    headers = {"Authorization": auth_header}

    qs = urllib.parse.urlencode(
        {
            "name": "Movies",
            "collectionType": "movies",
            "refreshLibrary": "true",
        }
    )
    http_json(
        opener,
        "POST",
        f"/Library/VirtualFolders?{qs}",
        "create_library",
        body={"LibraryOptions": {"PathInfos": [{"Path": str(movies_dir)}]}},
        headers=headers,
        expected_statuses=(200, 204),
    )

    library_id: str | None = None
    views_deadline = time.monotonic() + LIBRARY_DISCOVERY_TIMEOUT_SECS
    while time.monotonic() < views_deadline:
        _, views_data = http_json(
            opener,
            "GET",
            f"{JELLYFIN_USERS}/{urllib.parse.quote(viewer_id)}/Views",
            "create_library",
            headers=headers,
            expected_statuses=(200,),
        )
        items = views_data.get("Items") if isinstance(views_data, dict) else None
        if isinstance(items, list):
            for item in items:
                if not isinstance(item, dict):
                    continue
                if item.get("Name") == "Movies" or item.get("CollectionType") == "movies":
                    cand = item.get("Id")
                    if isinstance(cand, str) and cand:
                        library_id = cand
                        break
        if library_id is not None:
            break
        time.sleep(0.5)

    if library_id is None:
        raise QualificationError("create_library", "Movies library view not discovered")

    _, virtual_folders = http_json(
        opener,
        "GET",
        "/Library/VirtualFolders",
        "create_library",
        headers=headers,
        expected_statuses=(200,),
    )
    verify_virtual_folder_location(
        virtual_folders,
        library_id,
        movies_dir,
        "create_library",
    )

    items_path = build_jellyfin_items_path(viewer_id, library_id, start_index=0, limit=100)
    last_items_data: object = None
    explicit_refresh_triggered = False
    scan_deadline = time.monotonic() + LIBRARY_SCAN_TIMEOUT_SECS
    while time.monotonic() < scan_deadline:
        _, items_data = http_json(
            opener,
            "GET",
            items_path,
            "create_library",
            headers=headers,
            expected_statuses=(200,),
        )
        last_items_data = items_data
        if isinstance(items_data, dict):
            movie_count, total, media_sources_count = summarize_items_counts(items_data)
            if total > 1 or movie_count > 1:
                raise QualificationError(
                    "create_library",
                    f"expected exactly one indexed movie ({format_items_diagnostics(items_data)})",
                )
            if total == 1 and movie_count == 1:
                if media_sources_count > 1:
                    raise QualificationError(
                        "create_library",
                        f"expected exactly one movie media source ({format_items_diagnostics(items_data)})",
                    )
                if media_sources_count == 1:
                    item_id, source_id = extract_unique_movie_edition(
                        items_data, "create_library"
                    )
                    return library_id, item_id, source_id
            if not explicit_refresh_triggered and movie_count == 0 and total == 0:
                refresh_qs = urllib.parse.urlencode({"Recursive": "true"})
                http_json(
                    opener,
                    "POST",
                    f"/Items/{urllib.parse.quote(library_id)}/Refresh?{refresh_qs}",
                    "create_library",
                    headers=headers,
                    expected_statuses=(200, 202, 204),
                )
                explicit_refresh_triggered = True
        time.sleep(0.5)

    raise QualificationError(
        "create_library",
        f"generated movie not indexed before timeout ({format_items_diagnostics(last_items_data)})",
    )


def _assert_optional_count(
    val: object,
    expected: int | None,
    field: str,
    stage: str,
) -> None:
    if expected is None:
        if val is not None:
            raise QualificationError(stage, f"expected null {field}")
        return
    if not isinstance(val, int) or isinstance(val, bool) or val != expected:
        raise QualificationError(stage, f"unexpected {field}")


def assert_snapshot_state(
    data: dict[str, object],
    stage: str,
    *,
    expected_present: bool,
    expected_complete: bool | None = None,
    expected_generation: int | None,
    expected_item_count: int,
    expected_observed_count: int | None = None,
    expected_played_count: int | None = None,
) -> None:
    """Validate snapshot JSON fields without assuming generation is non-null."""
    present = data.get("present")
    if not isinstance(present, bool) or present is not expected_present:
        raise QualificationError(stage, "unexpected snapshot present state")

    if expected_complete is not None:
        complete = data.get("complete")
        if not isinstance(complete, bool) or complete is not expected_complete:
            raise QualificationError(stage, "unexpected snapshot complete state")

    if "generation" not in data:
        raise QualificationError(stage, "missing snapshot generation field")
    generation = data["generation"]
    if expected_generation is None:
        if generation is not None:
            raise QualificationError(stage, "expected null snapshot generation")
    elif (
        not isinstance(generation, int)
        or isinstance(generation, bool)
        or generation != expected_generation
    ):
        raise QualificationError(stage, "unexpected snapshot generation")

    item_count = data.get("item_count")
    if (
        not isinstance(item_count, int)
        or isinstance(item_count, bool)
        or item_count != expected_item_count
    ):
        raise QualificationError(stage, "unexpected snapshot item_count")

    _assert_optional_count(
        data.get("observed_count"),
        expected_observed_count,
        "observed_count",
        stage,
    )
    _assert_optional_count(
        data.get("played_count"),
        expected_played_count,
        "played_count",
        stage,
    )


def assert_scan_state(
    data: dict[str, object],
    stage: str,
    *,
    expected_complete: bool,
    min_generation: int,
    expected_item_count: int,
    expected_observed_count: int | None,
    expected_played_count: int | None,
) -> int:
    """Validate external-library scan JSON fields and return the generation."""
    complete = data.get("complete")
    if not isinstance(complete, bool) or complete is not expected_complete:
        raise QualificationError(stage, "unexpected scan complete state")

    generation = data.get("generation")
    if (
        not isinstance(generation, int)
        or isinstance(generation, bool)
        or generation < min_generation
    ):
        raise QualificationError(stage, "unexpected scan generation")

    item_count = data.get("item_count")
    if (
        not isinstance(item_count, int)
        or isinstance(item_count, bool)
        or item_count != expected_item_count
    ):
        raise QualificationError(stage, "unexpected scan item_count")

    _assert_optional_count(
        data.get("observed_count"),
        expected_observed_count,
        "observed_count",
        stage,
    )
    _assert_optional_count(
        data.get("played_count"),
        expected_played_count,
        "played_count",
        stage,
    )
    return generation


def run_scan_command(
    binary: Path,
    sandbox: vel.Sandbox,
    *,
    server_id: str,
    library_id: str,
    viewer_id: str,
    token: str,
    include_watch_state: bool,
    stage: str,
    extra_secrets: tuple[str, ...],
    forbidden_paths: tuple[str, ...],
    forbidden_identifiers: tuple[str, ...] = (),
    forbid_watch_markers: bool = False,
) -> subprocess.CompletedProcess[str]:
    args = [
        "external-library",
        "scan",
        "--provider",
        "jellyfin",
        "--server",
        server_id,
        "--library",
        library_id,
        "--viewer",
        viewer_id,
        "--origin",
        JELLYFIN_ORIGIN,
        "--token-stdin",
    ]
    if include_watch_state:
        args.append("--include-watch-state")

    proc = vel.run_monarr(
        binary,
        sandbox,
        args,
        stdin_data=f"{token}\n",
    )
    assert_safe_output(
        proc.stdout + proc.stderr,
        stage,
        extra_secrets,
        forbidden_paths,
        forbidden_identifiers,
        forbid_watch_markers=forbid_watch_markers,
    )
    return proc


def assert_refresh_state(
    data: dict[str, object],
    stage: str,
    *,
    expected_delivered: bool,
    expected_complete: bool,
    expected_generation: int,
    expected_item_count: int,
) -> None:
    """Validate external-library refresh JSON fields."""
    if data.get("action") != "refresh":
        raise QualificationError(stage, "unexpected refresh action")
    if data.get("provider") != "jellyfin":
        raise QualificationError(stage, "unexpected refresh provider")

    delivered = data.get("delivered")
    if not isinstance(delivered, bool) or delivered is not expected_delivered:
        raise QualificationError(stage, "unexpected refresh delivered state")

    complete = data.get("complete")
    if not isinstance(complete, bool) or complete is not expected_complete:
        raise QualificationError(stage, "unexpected refresh complete state")

    generation = data.get("generation")
    if (
        not isinstance(generation, int)
        or isinstance(generation, bool)
        or generation != expected_generation
    ):
        raise QualificationError(stage, "unexpected refresh generation")

    item_count = data.get("item_count")
    if (
        not isinstance(item_count, int)
        or isinstance(item_count, bool)
        or item_count != expected_item_count
    ):
        raise QualificationError(stage, "unexpected refresh item_count")


def run_refresh_command(
    binary: Path,
    sandbox: vel.Sandbox,
    *,
    server_id: str,
    library_id: str,
    viewer_id: str,
    item_id: str,
    source_id: str,
    revision: str,
    token: str,
    allow_refresh: bool,
    stage: str,
    extra_secrets: tuple[str, ...],
    forbidden_paths: tuple[str, ...],
    forbidden_identifiers: tuple[str, ...] = (),
) -> subprocess.CompletedProcess[str]:
    args = [
        "external-library",
        "refresh",
        "--provider",
        "jellyfin",
        "--server",
        server_id,
        "--library",
        library_id,
        "--viewer",
        viewer_id,
        "--origin",
        JELLYFIN_ORIGIN,
        "--token-stdin",
        "--item",
        item_id,
        "--source",
        source_id,
        "--revision",
        revision,
    ]
    if allow_refresh:
        args.append("--allow-refresh")

    proc = vel.run_monarr(
        binary,
        sandbox,
        args,
        stdin_data=f"{token}\n",
    )
    assert_safe_output(
        proc.stdout + proc.stderr,
        stage,
        extra_secrets,
        forbidden_paths,
        forbidden_identifiers,
    )
    return proc


def read_snapshot_dict(
    binary: Path,
    sandbox: vel.Sandbox,
    *,
    server_id: str,
    library_id: str,
    viewer_id: str,
    stage: str,
    extra_secrets: tuple[str, ...],
    forbidden_paths: tuple[str, ...],
    forbidden_identifiers: tuple[str, ...] = (),
    forbid_watch_markers: bool = False,
) -> dict[str, object]:
    proc = vel.run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "jellyfin",
            "--server",
            server_id,
            "--library",
            library_id,
            "--viewer",
            viewer_id,
        ],
    )
    assert_safe_output(
        proc.stdout + proc.stderr,
        stage,
        extra_secrets,
        forbidden_paths,
        forbidden_identifiers,
        forbid_watch_markers=forbid_watch_markers,
    )
    if proc.returncode != 0:
        raise QualificationError(stage, "snapshot command failed")
    try:
        return vel.parse_json_dict(proc.stdout, stage)
    except (AssertionError, json.JSONDecodeError):
        raise QualificationError(stage, "invalid snapshot JSON output") from None


def build_monarr_sandbox(root: Path) -> vel.Sandbox:
    monarr_root = root / "monarr"
    monarr_root.mkdir(parents=True, exist_ok=True)
    os.chmod(monarr_root, 0o700)
    sandbox = vel.Sandbox(
        root=monarr_root,
        data_dir=monarr_root / "data",
        downloads_dir=monarr_root / "downloads",
        staging_dir=monarr_root / "staging",
        tv_dir=monarr_root / "tv",
        home_dir=monarr_root / "home",
        config_path=monarr_root / "monarr.toml",
    )
    for d in (
        sandbox.data_dir,
        sandbox.downloads_dir,
        sandbox.staging_dir,
        sandbox.tv_dir,
        sandbox.home_dir,
    ):
        d.mkdir(parents=True, exist_ok=True)
        os.chmod(d, 0o700)
    vel.write_private_config(sandbox.config_path, vel.build_private_config(sandbox))
    return sandbox


def run_qualification(
    binary: Path,
    server_bin: Path,
    ffmpeg_bin: Path,
) -> int:
    check_linux_networkless_loopback()
    binary = validate_executable(binary, "binary")
    server_bin = validate_executable(server_bin, "server")
    ffmpeg_bin = validate_executable(ffmpeg_bin, "ffmpeg")

    if not WORK_ROOT.is_dir():
        raise QualificationError("preflight", "isolated work root missing")
    print("PASS stage=preflight")

    synthetic_user = f"qualuser_{secrets.token_hex(4)}"
    synthetic_password = secrets.token_urlsafe(18)
    opener = _build_loopback_opener()

    with tempfile.TemporaryDirectory(prefix="monarr-jf-qual-", dir=str(WORK_ROOT)) as tmp:
        root = Path(tmp)
        os.chmod(root, 0o700)
        movies_dir = root / "media" / "movies"
        movies_dir.parent.mkdir(parents=True, exist_ok=True)
        movies_dir.mkdir(parents=True, exist_ok=True)
        os.chmod(movies_dir.parent, 0o700)
        os.chmod(movies_dir, 0o700)

        forbidden_paths = (
            str(root),
            str(binary),
            str(server_bin),
            str(ffmpeg_bin),
        )

        generate_short_video(ffmpeg_bin, movies_dir)
        print("PASS stage=generate_media")

        sandbox = build_monarr_sandbox(root)
        try:
            vel.init_db_via_cli(binary, sandbox)
        except AssertionError:
            raise QualificationError("monarr_init", "monarr check failed") from None
        print("PASS stage=monarr_init")

        proc: subprocess.Popen[bytes] | None = None
        stdout_f = None
        stderr_f = None
        access_token = ""
        server_id = ""
        library_id = ""
        viewer_id = ""
        item_id = ""
        source_id = ""
        refresh_revision = f"qual-rev-{secrets.token_hex(6)}"
        forbidden_identifiers: tuple[str, ...] = (synthetic_user, refresh_revision)
        scan_generation = 0
        scan_item_count = 0

        try:
            proc, stdout_f, stderr_f = launch_jellyfin(server_bin, ffmpeg_bin, root / "jf")
            wait_for_jellyfin_ready(proc, opener)
            print("PASS stage=jellyfin_startup")

            complete_startup_wizard(opener, synthetic_user, synthetic_password)
            print("PASS stage=startup_wizard")

            access_token, server_id, viewer_id = authenticate_synthetic_user(
                opener, synthetic_user, synthetic_password
            )
            print("PASS stage=authenticate")

            library_id, item_id, source_id = create_movies_library_and_wait(
                opener, access_token, viewer_id, movies_dir
            )
            print("PASS stage=create_library")

            extra_secrets = (synthetic_password, access_token)
            forbidden_identifiers = (
                synthetic_user,
                server_id,
                library_id,
                viewer_id,
                item_id,
                source_id,
                refresh_revision,
            )

            scan_proc = run_scan_command(
                binary,
                sandbox,
                server_id=server_id,
                library_id=library_id,
                viewer_id=viewer_id,
                token=access_token,
                include_watch_state=False,
                stage="monarr_scan",
                extra_secrets=extra_secrets,
                forbidden_paths=forbidden_paths,
                forbidden_identifiers=forbidden_identifiers,
                forbid_watch_markers=True,
            )
            if scan_proc.returncode != 0:
                raise QualificationError("monarr_scan", "external-library scan failed")
            try:
                scan_data = vel.parse_snapshot_json(scan_proc.stdout, "monarr_scan")
            except (AssertionError, json.JSONDecodeError):
                raise QualificationError("monarr_scan", "invalid scan JSON output") from None
            scan_generation = assert_scan_state(
                scan_data,
                "monarr_scan",
                expected_complete=True,
                min_generation=1,
                expected_item_count=1,
                expected_observed_count=None,
                expected_played_count=None,
            )
            scan_item_count = int(scan_data["item_count"])
            print("PASS stage=monarr_scan")

            opt_out_proc = run_refresh_command(
                binary,
                sandbox,
                server_id=server_id,
                library_id=library_id,
                viewer_id=viewer_id,
                item_id=item_id,
                source_id=source_id,
                revision=refresh_revision,
                token=access_token,
                allow_refresh=False,
                stage="monarr_refresh_opt_out",
                extra_secrets=extra_secrets,
                forbidden_paths=forbidden_paths,
                forbidden_identifiers=forbidden_identifiers,
            )
            if opt_out_proc.returncode == 0:
                raise QualificationError(
                    "monarr_refresh_opt_out",
                    "refresh without --allow-refresh unexpectedly succeeded",
                )
            print("PASS stage=monarr_refresh_opt_out")

            bad_src_proc = run_refresh_command(
                binary,
                sandbox,
                server_id=server_id,
                library_id=library_id,
                viewer_id=viewer_id,
                item_id=item_id,
                source_id=f"{source_id}-unsupported",
                revision=refresh_revision,
                token=access_token,
                allow_refresh=True,
                stage="monarr_refresh_unsupported_source",
                extra_secrets=extra_secrets,
                forbidden_paths=forbidden_paths,
                forbidden_identifiers=forbidden_identifiers,
            )
            if bad_src_proc.returncode == 0:
                raise QualificationError(
                    "monarr_refresh_unsupported_source",
                    "refresh with unsupported source unexpectedly succeeded",
                )
            print("PASS stage=monarr_refresh_unsupported_source")

            first_refresh_proc = run_refresh_command(
                binary,
                sandbox,
                server_id=server_id,
                library_id=library_id,
                viewer_id=viewer_id,
                item_id=item_id,
                source_id=source_id,
                revision=refresh_revision,
                token=access_token,
                allow_refresh=True,
                stage="monarr_refresh_first",
                extra_secrets=extra_secrets,
                forbidden_paths=forbidden_paths,
                forbidden_identifiers=forbidden_identifiers,
            )
            if first_refresh_proc.returncode != 0:
                raise QualificationError("monarr_refresh_first", "initial edition refresh failed")
            try:
                first_refresh_data = vel.parse_json_dict(
                    first_refresh_proc.stdout, "monarr_refresh_first"
                )
            except (AssertionError, json.JSONDecodeError):
                raise QualificationError(
                    "monarr_refresh_first", "invalid refresh JSON output"
                ) from None
            assert_refresh_state(
                first_refresh_data,
                "monarr_refresh_first",
                expected_delivered=True,
                expected_complete=True,
                expected_generation=scan_generation,
                expected_item_count=scan_item_count,
            )
            print("PASS stage=monarr_refresh_first")

            reopen_refresh_proc = run_refresh_command(
                binary,
                sandbox,
                server_id=server_id,
                library_id=library_id,
                viewer_id=viewer_id,
                item_id=item_id,
                source_id=source_id,
                revision=refresh_revision,
                token=access_token,
                allow_refresh=True,
                stage="monarr_refresh_reopen",
                extra_secrets=extra_secrets,
                forbidden_paths=forbidden_paths,
                forbidden_identifiers=forbidden_identifiers,
            )
            if reopen_refresh_proc.returncode != 0:
                raise QualificationError(
                    "monarr_refresh_reopen", "reopened edition refresh failed"
                )
            try:
                reopen_refresh_data = vel.parse_json_dict(
                    reopen_refresh_proc.stdout, "monarr_refresh_reopen"
                )
            except (AssertionError, json.JSONDecodeError):
                raise QualificationError(
                    "monarr_refresh_reopen", "invalid refresh JSON output"
                ) from None
            assert_refresh_state(
                reopen_refresh_data,
                "monarr_refresh_reopen",
                expected_delivered=False,
                expected_complete=True,
                expected_generation=scan_generation,
                expected_item_count=scan_item_count,
            )
            print("PASS stage=monarr_refresh_reopen")

            wrong_proc = vel.run_monarr(
                binary,
                sandbox,
                [
                    "external-library",
                    "scan",
                    "--provider",
                    "jellyfin",
                    "--server",
                    f"{server_id}-wrong",
                    "--library",
                    library_id,
                    "--viewer",
                    viewer_id,
                    "--origin",
                    JELLYFIN_ORIGIN,
                    "--token-stdin",
                ],
                stdin_data=f"{access_token}\n",
            )
            assert_safe_output(
                wrong_proc.stdout + wrong_proc.stderr,
                "monarr_wrong_server",
                extra_secrets,
                forbidden_paths,
                forbidden_identifiers,
            )
            if wrong_proc.returncode == 0:
                raise QualificationError(
                    "monarr_wrong_server",
                    "wrong-server scan unexpectedly succeeded",
                )
            wrong_snap_data = read_snapshot_dict(
                binary,
                sandbox,
                server_id=f"{server_id}-wrong",
                library_id=library_id,
                viewer_id=viewer_id,
                stage="monarr_wrong_server",
                extra_secrets=extra_secrets,
                forbidden_paths=forbidden_paths,
                forbidden_identifiers=forbidden_identifiers,
            )
            assert_snapshot_state(
                wrong_snap_data,
                "monarr_wrong_server",
                expected_present=True,
                expected_complete=False,
                expected_generation=1,
                expected_item_count=0,
            )
            preserved_snap_data = read_snapshot_dict(
                binary,
                sandbox,
                server_id=server_id,
                library_id=library_id,
                viewer_id=viewer_id,
                stage="monarr_wrong_server",
                extra_secrets=extra_secrets,
                forbidden_paths=forbidden_paths,
                forbidden_identifiers=forbidden_identifiers,
            )
            assert_snapshot_state(
                preserved_snap_data,
                "monarr_wrong_server",
                expected_present=True,
                expected_complete=True,
                expected_generation=scan_generation,
                expected_item_count=scan_item_count,
            )
            print("PASS stage=monarr_wrong_server")

            unscanned_snap_data = read_snapshot_dict(
                binary,
                sandbox,
                server_id=server_id,
                library_id=library_id,
                viewer_id=f"{viewer_id}-unscanned",
                stage="monarr_unscanned_viewer",
                extra_secrets=extra_secrets,
                forbidden_paths=forbidden_paths,
                forbidden_identifiers=forbidden_identifiers,
                forbid_watch_markers=True,
            )
            assert_snapshot_state(
                unscanned_snap_data,
                "monarr_unscanned_viewer",
                expected_present=False,
                expected_generation=None,
                expected_item_count=0,
                expected_observed_count=None,
                expected_played_count=None,
            )
            print("PASS stage=monarr_unscanned_viewer")

            mark_movie_played(opener, access_token, viewer_id, library_id, item_id)
            print("PASS stage=jellyfin_mark_played")

            watch_scan_proc = run_scan_command(
                binary,
                sandbox,
                server_id=server_id,
                library_id=library_id,
                viewer_id=viewer_id,
                token=access_token,
                include_watch_state=True,
                stage="monarr_watch_scan_first",
                extra_secrets=extra_secrets,
                forbidden_paths=forbidden_paths,
                forbidden_identifiers=forbidden_identifiers,
                forbid_watch_markers=True,
            )
            if watch_scan_proc.returncode != 0:
                raise QualificationError(
                    "monarr_watch_scan_first",
                    "opted-in external-library scan failed",
                )
            try:
                watch_scan_data = vel.parse_snapshot_json(
                    watch_scan_proc.stdout, "monarr_watch_scan_first"
                )
            except (AssertionError, json.JSONDecodeError):
                raise QualificationError(
                    "monarr_watch_scan_first", "invalid watch scan JSON output"
                ) from None
            scan_generation = assert_scan_state(
                watch_scan_data,
                "monarr_watch_scan_first",
                expected_complete=True,
                min_generation=scan_generation + 1,
                expected_item_count=scan_item_count,
                expected_observed_count=1,
                expected_played_count=1,
            )
            print("PASS stage=monarr_watch_scan_first")

            repeat_watch_proc = run_scan_command(
                binary,
                sandbox,
                server_id=server_id,
                library_id=library_id,
                viewer_id=viewer_id,
                token=access_token,
                include_watch_state=True,
                stage="monarr_watch_scan_repeat",
                extra_secrets=extra_secrets,
                forbidden_paths=forbidden_paths,
                forbidden_identifiers=forbidden_identifiers,
                forbid_watch_markers=True,
            )
            if repeat_watch_proc.returncode != 0:
                raise QualificationError(
                    "monarr_watch_scan_repeat",
                    "repeat opted-in external-library scan failed",
                )
            try:
                repeat_watch_data = vel.parse_snapshot_json(
                    repeat_watch_proc.stdout, "monarr_watch_scan_repeat"
                )
            except (AssertionError, json.JSONDecodeError):
                raise QualificationError(
                    "monarr_watch_scan_repeat", "invalid repeat watch scan JSON output"
                ) from None
            scan_generation = assert_scan_state(
                repeat_watch_data,
                "monarr_watch_scan_repeat",
                expected_complete=True,
                min_generation=scan_generation + 1,
                expected_item_count=scan_item_count,
                expected_observed_count=1,
                expected_played_count=1,
            )
            reopened_watch_snap = read_snapshot_dict(
                binary,
                sandbox,
                server_id=server_id,
                library_id=library_id,
                viewer_id=viewer_id,
                stage="monarr_watch_scan_repeat",
                extra_secrets=extra_secrets,
                forbidden_paths=forbidden_paths,
                forbidden_identifiers=forbidden_identifiers,
                forbid_watch_markers=True,
            )
            assert_snapshot_state(
                reopened_watch_snap,
                "monarr_watch_scan_repeat",
                expected_present=True,
                expected_complete=True,
                expected_generation=scan_generation,
                expected_item_count=scan_item_count,
                expected_observed_count=1,
                expected_played_count=1,
            )
            print("PASS stage=monarr_watch_scan_repeat")

            untouched_watch_snap = read_snapshot_dict(
                binary,
                sandbox,
                server_id=server_id,
                library_id=library_id,
                viewer_id=f"{viewer_id}-unscanned",
                stage="monarr_watch_unscanned_viewer",
                extra_secrets=extra_secrets,
                forbidden_paths=forbidden_paths,
                forbidden_identifiers=forbidden_identifiers,
                forbid_watch_markers=True,
            )
            assert_snapshot_state(
                untouched_watch_snap,
                "monarr_watch_unscanned_viewer",
                expected_present=False,
                expected_generation=None,
                expected_item_count=0,
                expected_observed_count=None,
                expected_played_count=None,
            )
            print("PASS stage=monarr_watch_unscanned_viewer")
        finally:
            shutdown_jellyfin(proc)
            if stdout_f is not None:
                stdout_f.close()
            if stderr_f is not None:
                stderr_f.close()

        snap_data = read_snapshot_dict(
            binary,
            sandbox,
            server_id=server_id,
            library_id=library_id,
            viewer_id=viewer_id,
            stage="monarr_offline_snapshot",
            extra_secrets=(synthetic_password, access_token),
            forbidden_paths=forbidden_paths,
            forbidden_identifiers=forbidden_identifiers,
            forbid_watch_markers=True,
        )
        assert_snapshot_state(
            snap_data,
            "monarr_offline_snapshot",
            expected_present=True,
            expected_complete=True,
            expected_generation=scan_generation,
            expected_item_count=scan_item_count,
            expected_observed_count=1,
            expected_played_count=1,
        )
        print("PASS stage=monarr_offline_snapshot")

    print("PASS jellyfin_qualification")
    return 0


def run_self_test() -> int:
    """Focused stdlib regression checks for qualification helpers."""
    check_no_proxies({})
    try:
        check_no_proxies({"HTTP_PROXY": "http://127.0.0.1:8888"})
    except QualificationError as exc:
        assert exc.stage == "preflight"
    else:
        raise AssertionError("expected proxy env var to fail preflight")

    ensure_loopback_url(f"http://127.0.0.1:{JELLYFIN_PORT}/System/Info/Public", "preflight")
    for bad_url in (
        "https://127.0.0.1:8096/System/Info/Public",
        "http://localhost:8096/System/Info/Public",
        "http://192.0.2.10:8096/System/Info/Public",
        "http://127.0.0.1:9096/System/Info/Public",
    ):
        try:
            ensure_loopback_url(bad_url, "preflight")
        except QualificationError as exc:
            assert exc.stage == "preflight"
        else:
            raise AssertionError(f"expected non-loopback URL rejection: {bad_url}")

    handler = _NoRedirectHandler()
    req = urllib.request.Request(f"http://127.0.0.1:{JELLYFIN_PORT}/Startup/Complete")
    try:
        handler.redirect_request(req, None, 302, "Found", {}, "http://example.com/")
    except urllib.error.HTTPError as exc:
        assert exc.code == 302
    else:
        raise AssertionError("expected redirect to be refused")

    err = QualificationError("authenticate", "HTTP POST failed", http_status=401)
    safe = err.format_safe()
    assert safe == "FAIL stage=authenticate http_status=401 reason=HTTP POST failed"

    try:
        assert_safe_output(
            "leaked /work/secret/path",
            "monarr_scan",
            ("synth-secret",),
            ("/work/secret/path",),
        )
    except QualificationError as exc:
        assert exc.stage == "monarr_scan"
    else:
        raise AssertionError("expected raw path leakage to be rejected")

    fake_server = Path("/work/jellyfin/jellyfin")
    fake_ffmpeg = Path("/usr/bin/ffmpeg")
    fake_jf_root = Path("/work/jf-root")
    linux_env = build_jellyfin_env(
        fake_server,
        fake_ffmpeg,
        fake_jf_root,
        platform="linux",
    )
    assert linux_env["LD_LIBRARY_PATH"] == str(fake_server.parent)
    assert linux_env["JELLYFIN_FFMPEG"] == str(fake_ffmpeg)
    assert linux_env["DOTNET_CLI_TELEMETRY_OPTOUT"] == "1"
    assert set(linux_env.keys()) == {
        "PATH",
        "HOME",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "JELLYFIN_CONFIG_DIR",
        "JELLYFIN_DATA_DIR",
        "JELLYFIN_LOG_DIR",
        "JELLYFIN_CACHE_DIR",
        "JELLYFIN_FFMPEG",
        "DOTNET_CLI_TELEMETRY_OPTOUT",
        "LD_LIBRARY_PATH",
    }

    darwin_env = build_jellyfin_env(
        fake_server,
        fake_ffmpeg,
        fake_jf_root,
        platform="darwin",
    )
    assert "LD_LIBRARY_PATH" not in darwin_env

    assert_snapshot_state(
        {"present": True, "complete": False, "generation": 1, "item_count": 0},
        "monarr_wrong_server",
        expected_present=True,
        expected_complete=False,
        expected_generation=1,
        expected_item_count=0,
    )
    assert_snapshot_state(
        {"present": True, "complete": True, "generation": 2, "item_count": 1},
        "monarr_offline_snapshot",
        expected_present=True,
        expected_complete=True,
        expected_generation=2,
        expected_item_count=1,
    )
    assert_snapshot_state(
        {"present": False, "complete": False, "generation": None, "item_count": 0},
        "monarr_unscanned_viewer",
        expected_present=False,
        expected_generation=None,
        expected_item_count=0,
    )
    for bad_snap, stage, kwargs in (
        (
            {"present": False, "complete": False, "generation": 1, "item_count": 0},
            "monarr_wrong_server",
            {
                "expected_present": True,
                "expected_complete": False,
                "expected_generation": 1,
                "expected_item_count": 0,
            },
        ),
        (
            {"present": True, "complete": True, "generation": 1, "item_count": 0},
            "monarr_wrong_server",
            {
                "expected_present": True,
                "expected_complete": False,
                "expected_generation": 1,
                "expected_item_count": 0,
            },
        ),
        (
            {"present": True, "complete": False, "generation": True, "item_count": 0},
            "monarr_wrong_server",
            {
                "expected_present": True,
                "expected_complete": False,
                "expected_generation": 1,
                "expected_item_count": 0,
            },
        ),
        (
            {"present": False, "generation": 1, "item_count": 0},
            "monarr_unscanned_viewer",
            {
                "expected_present": False,
                "expected_generation": None,
                "expected_item_count": 0,
            },
        ),
        (
            {"present": False, "generation": None, "item_count": 1},
            "monarr_unscanned_viewer",
            {
                "expected_present": False,
                "expected_generation": None,
                "expected_item_count": 0,
            },
        ),
    ):
        try:
            assert_snapshot_state(bad_snap, stage, **kwargs)
        except QualificationError as exc:
            assert exc.stage == stage
        else:
            raise AssertionError(f"expected snapshot validation failure for {bad_snap}")

    try:
        assert_safe_output(
            "leaked server-id-123",
            "monarr_refresh_first",
            ("synth-secret",),
            ("/work/secret/path",),
            ("server-id-123",),
        )
    except QualificationError as exc:
        assert exc.stage == "monarr_refresh_first"
    else:
        raise AssertionError("expected identifier leakage to be rejected")

    extracted_item, extracted_source = extract_unique_movie_edition(
        {
            "TotalRecordCount": 1,
            "Items": [
                {
                    "Id": "item-1",
                    "MediaSources": [{"Id": "source-1"}],
                }
            ],
        },
        "create_library",
    )
    assert (extracted_item, extracted_source) == ("item-1", "source-1")

    for bad_items in (
        [],
        {"TotalRecordCount": 0, "Items": []},
        {"TotalRecordCount": 2, "Items": [{"Id": "a"}, {"Id": "b"}]},
        {"TotalRecordCount": True, "Items": [{"Id": "a"}]},
        {"TotalRecordCount": 1, "Items": [{"Id": "", "MediaSources": [{"Id": "s"}]}]},
        {"TotalRecordCount": 1, "Items": [{"Id": "a", "MediaSources": []}]},
        {
            "TotalRecordCount": 1,
            "Items": [{"Id": "a", "MediaSources": [{"Id": "s1"}, {"Id": "s2"}]}],
        },
        {"TotalRecordCount": 1, "Items": [{"Id": "a", "MediaSources": [{"Id": ""}]}]},
    ):
        try:
            extract_unique_movie_edition(bad_items, "create_library")
        except QualificationError as exc:
            assert exc.stage == "create_library"
        else:
            raise AssertionError(f"expected movie edition extraction failure for {bad_items}")

    assert_refresh_state(
        {
            "action": "refresh",
            "provider": "jellyfin",
            "delivered": True,
            "complete": True,
            "generation": 1,
            "item_count": 1,
        },
        "monarr_refresh_first",
        expected_delivered=True,
        expected_complete=True,
        expected_generation=1,
        expected_item_count=1,
    )
    assert_refresh_state(
        {
            "action": "refresh",
            "provider": "jellyfin",
            "delivered": False,
            "complete": True,
            "generation": 1,
            "item_count": 1,
        },
        "monarr_refresh_reopen",
        expected_delivered=False,
        expected_complete=True,
        expected_generation=1,
        expected_item_count=1,
    )
    for bad_refresh, stage, expected_delivered in (
        (
            {
                "action": "scan",
                "provider": "jellyfin",
                "delivered": True,
                "complete": True,
                "generation": 1,
                "item_count": 1,
            },
            "monarr_refresh_first",
            True,
        ),
        (
            {
                "action": "refresh",
                "provider": "emby",
                "delivered": True,
                "complete": True,
                "generation": 1,
                "item_count": 1,
            },
            "monarr_refresh_first",
            True,
        ),
        (
            {
                "action": "refresh",
                "provider": "jellyfin",
                "delivered": False,
                "complete": True,
                "generation": 1,
                "item_count": 1,
            },
            "monarr_refresh_first",
            True,
        ),
        (
            {
                "action": "refresh",
                "provider": "jellyfin",
                "delivered": True,
                "complete": True,
                "generation": 1,
                "item_count": 1,
            },
            "monarr_refresh_reopen",
            False,
        ),
        (
            {
                "action": "refresh",
                "provider": "jellyfin",
                "delivered": True,
                "complete": False,
                "generation": 1,
                "item_count": 1,
            },
            "monarr_refresh_first",
            True,
        ),
        (
            {
                "action": "refresh",
                "provider": "jellyfin",
                "delivered": True,
                "complete": True,
                "generation": True,
                "item_count": 1,
            },
            "monarr_refresh_first",
            True,
        ),
    ):
        try:
            assert_refresh_state(
                bad_refresh,
                stage,
                expected_delivered=expected_delivered,
                expected_complete=True,
                expected_generation=1,
                expected_item_count=1,
            )
        except QualificationError as exc:
            assert exc.stage == stage
        else:
            raise AssertionError(f"expected refresh validation failure for {bad_refresh}")

    items_path = build_jellyfin_items_path("viewer-1", "lib-1")
    parsed_items = urllib.parse.urlsplit(items_path)
    assert parsed_items.path == "/Items"
    assert urllib.parse.parse_qs(parsed_items.query) == {
        "UserId": ["viewer-1"],
        "ParentId": ["lib-1"],
        "StartIndex": ["0"],
        "Limit": ["100"],
        "Recursive": ["true"],
        "Fields": ["MediaSources"],
        "IncludeItemTypes": ["Movie,Episode"],
        "EnableTotalRecordCount": ["true"],
    }

    assert summarize_items_counts(None) == (0, 0, 0)
    assert format_items_diagnostics(None) == "movie_count=0 total=0 media_sources=0"
    assert summarize_items_counts({"TotalRecordCount": 1, "Items": [{"Id": "m1", "MediaSources": []}]}) == (
        1,
        1,
        0,
    )
    assert (
        format_items_diagnostics({"TotalRecordCount": 1, "Items": [{"Id": "m1", "MediaSources": [{"Id": "s1"}]}]})
        == "movie_count=1 total=1 media_sources=1"
    )
    assert (
        format_items_diagnostics(
            {
                "TotalRecordCount": 2,
                "Items": [
                    {"Id": "m1", "MediaSources": [{"Id": "s1"}]},
                    {"Id": "m2", "MediaSources": [{"Id": "s2"}]},
                ],
            }
        )
        == "movie_count=2 total=2 media_sources=2"
    )

    expected_movies_dir = Path("/work/qual/media/movies")
    verify_virtual_folder_location(
        [{"Name": "Movies", "ItemId": "lib-1", "Locations": [str(expected_movies_dir)]}],
        "lib-1",
        expected_movies_dir,
        "create_library",
    )
    verify_virtual_folder_location(
        [
            {
                "Name": "Movies",
                "ItemId": "lib-1",
                "Locations": [],
                "LibraryOptions": {"PathInfos": [{"Path": str(expected_movies_dir)}]},
            }
        ],
        "lib-1",
        expected_movies_dir,
        "create_library",
    )
    for bad_folders in (
        {},
        [],
        [{"Name": "Shows", "ItemId": "lib-2", "Locations": [str(expected_movies_dir)]}],
        [{"Name": "Movies", "ItemId": "lib-1", "Locations": ["/work/other/movies"]}],
    ):
        try:
            verify_virtual_folder_location(
                bad_folders,
                "lib-1",
                expected_movies_dir,
                "create_library",
            )
        except QualificationError as exc:
            assert exc.stage == "create_library"
        else:
            raise AssertionError(f"expected virtual folder validation failure for {bad_folders}")

    try:
        assert_safe_output(
            "leaked PlaybackPositionTicks",
            "monarr_watch_scan_first",
            ("synth-secret",),
            ("/work/secret/path",),
            forbid_watch_markers=True,
        )
    except QualificationError as exc:
        assert exc.stage == "monarr_watch_scan_first"
    else:
        raise AssertionError("expected watch-state marker leakage to be rejected")

    watch_items_path = build_jellyfin_items_path(
        "viewer-1", "lib-1", fields="MediaSources,UserData"
    )
    assert (
        urllib.parse.parse_qs(urllib.parse.urlsplit(watch_items_path).query)["Fields"]
        == ["MediaSources,UserData"]
    )

    assert_unique_movie_played(
        {"TotalRecordCount": 1, "Items": [{"Id": "item-1", "UserData": {"Played": True}}]},
        "item-1",
        "jellyfin_mark_played",
    )
    for bad_played in (
        {},
        {"TotalRecordCount": 0, "Items": []},
        {"TotalRecordCount": 1, "Items": [{"Id": "other", "UserData": {"Played": True}}]},
        {"TotalRecordCount": 1, "Items": [{"Id": "item-1"}]},
        {"TotalRecordCount": 1, "Items": [{"Id": "item-1", "UserData": {"Played": False}}]},
    ):
        try:
            assert_unique_movie_played(bad_played, "item-1", "jellyfin_mark_played")
        except QualificationError as exc:
            assert exc.stage == "jellyfin_mark_played"
        else:
            raise AssertionError(f"expected played validation failure for {bad_played}")

    assert (
        assert_scan_state(
            {
                "complete": True,
                "generation": 1,
                "item_count": 1,
                "observed_count": None,
                "played_count": None,
            },
            "monarr_scan",
            expected_complete=True,
            min_generation=1,
            expected_item_count=1,
            expected_observed_count=None,
            expected_played_count=None,
        )
        == 1
    )
    assert (
        assert_scan_state(
            {
                "complete": True,
                "generation": 2,
                "item_count": 1,
                "observed_count": 1,
                "played_count": 1,
            },
            "monarr_watch_scan_first",
            expected_complete=True,
            min_generation=2,
            expected_item_count=1,
            expected_observed_count=1,
            expected_played_count=1,
        )
        == 2
    )
    for bad_scan, scan_kwargs in (
        (
            {
                "complete": True,
                "generation": 1,
                "item_count": 1,
                "observed_count": 1,
                "played_count": 1,
            },
            {
                "expected_complete": True,
                "min_generation": 2,
                "expected_item_count": 1,
                "expected_observed_count": 1,
                "expected_played_count": 1,
            },
        ),
        (
            {
                "complete": True,
                "generation": 3,
                "item_count": 1,
                "observed_count": 2,
                "played_count": 1,
            },
            {
                "expected_complete": True,
                "min_generation": 3,
                "expected_item_count": 1,
                "expected_observed_count": 1,
                "expected_played_count": 1,
            },
        ),
        (
            {
                "complete": True,
                "generation": 2,
                "item_count": 1,
                "observed_count": 1,
                "played_count": None,
            },
            {
                "expected_complete": True,
                "min_generation": 2,
                "expected_item_count": 1,
                "expected_observed_count": 1,
                "expected_played_count": 1,
            },
        ),
        (
            {
                "complete": True,
                "generation": 2,
                "item_count": 1,
                "observed_count": True,
                "played_count": 1,
            },
            {
                "expected_complete": True,
                "min_generation": 2,
                "expected_item_count": 1,
                "expected_observed_count": 1,
                "expected_played_count": 1,
            },
        ),
        (
            {
                "complete": True,
                "generation": 1,
                "item_count": 1,
                "observed_count": 1,
                "played_count": None,
            },
            {
                "expected_complete": True,
                "min_generation": 1,
                "expected_item_count": 1,
                "expected_observed_count": None,
                "expected_played_count": None,
            },
        ),
    ):
        try:
            assert_scan_state(bad_scan, "monarr_watch_scan_first", **scan_kwargs)
        except QualificationError as exc:
            assert exc.stage == "monarr_watch_scan_first"
        else:
            raise AssertionError(f"expected scan validation failure for {bad_scan}")

    assert_snapshot_state(
        {
            "present": True,
            "complete": True,
            "generation": 3,
            "item_count": 1,
            "observed_count": 1,
            "played_count": 1,
        },
        "monarr_offline_snapshot",
        expected_present=True,
        expected_complete=True,
        expected_generation=3,
        expected_item_count=1,
        expected_observed_count=1,
        expected_played_count=1,
    )
    for bad_watch_snap, snap_kwargs in (
        (
            {
                "present": True,
                "complete": True,
                "generation": 3,
                "item_count": 1,
                "observed_count": 2,
                "played_count": 1,
            },
            {
                "expected_present": True,
                "expected_complete": True,
                "expected_generation": 3,
                "expected_item_count": 1,
                "expected_observed_count": 1,
                "expected_played_count": 1,
            },
        ),
        (
            {
                "present": True,
                "complete": True,
                "generation": 3,
                "item_count": 1,
                "observed_count": 1,
                "played_count": True,
            },
            {
                "expected_present": True,
                "expected_complete": True,
                "expected_generation": 3,
                "expected_item_count": 1,
                "expected_observed_count": 1,
                "expected_played_count": 1,
            },
        ),
        (
            {
                "present": True,
                "complete": True,
                "generation": 3,
                "item_count": 1,
                "observed_count": 1,
                "played_count": 0,
            },
            {
                "expected_present": True,
                "expected_complete": True,
                "expected_generation": 3,
                "expected_item_count": 1,
                "expected_observed_count": None,
                "expected_played_count": None,
            },
        ),
    ):
        try:
            assert_snapshot_state(bad_watch_snap, "monarr_offline_snapshot", **snap_kwargs)
        except QualificationError as exc:
            assert exc.stage == "monarr_offline_snapshot"
        else:
            raise AssertionError(
                f"expected watch snapshot validation failure for {bad_watch_snap}"
            )

    print("PASS self_test")
    return 0


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Offline qualification of `monarr external-library` against real Jellyfin."
    )
    parser.add_argument("--binary", type=Path, help="Path to the monarr binary")
    parser.add_argument("--server", type=Path, help="Path to the jellyfin server binary")
    parser.add_argument("--ffmpeg", type=Path, help="Path to the ffmpeg binary")
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run internal helper regression checks without launching Jellyfin.",
    )
    args = parser.parse_args(argv)
    if not args.self_test and (args.binary is None or args.server is None or args.ffmpeg is None):
        parser.error("--binary, --server, and --ffmpeg are required")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()
    try:
        return run_qualification(args.binary, args.server, args.ffmpeg)
    except QualificationError as exc:
        print(exc.format_safe(), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
