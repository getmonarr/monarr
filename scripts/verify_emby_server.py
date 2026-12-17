#!/usr/bin/env python3
"""Offline independent Emby server qualification for `monarr external-library`.

Runs only on Linux inside a disposable `--network=none` container with
loopback-only interfaces and a clean temporary workspace under `/work`.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import errno
import fcntl
import http.client
import ipaddress
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import verify_external_library as vel  # noqa: E402

EMBY_DEFAULT_PORT = 8096
EMBY_ORIGIN = f"http://127.0.0.1:{EMBY_DEFAULT_PORT}"
EMBY_USERS = f"{EMBY_ORIGIN}/Users"
EMBY_STARTUP_TIMEOUT_SECS = 60.0
EMBY_SHUTDOWN_TIMEOUT_SECS = 10.0
EMBY_INDEX_TIMEOUT_SECS = 60.0
HTTP_TIMEOUT_SECS = 10.0
FFMPEG_TIMEOUT_SECS = 30.0
POLL_INTERVAL_SECS = 0.5
WORK_ROOT = Path("/work")

IFF_UP = 0x1
IFF_LOOPBACK = 0x8
SIOCGIFCONF = 0x8912


class StageError(RuntimeError):
    """Error tagged with a named qualification stage and safe summary."""

    def __init__(self, stage: str, detail: str) -> None:
        self.stage = stage
        self.detail = detail
        super().__init__(f"[{stage}] {detail}")


@dataclass(frozen=True)
class EmbyContext:
    server_id: str
    user_id: str
    library_id: str
    access_token: str
    movie_id: str
    source_id: str


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(
        self,
        req: urllib.request.Request,
        fp: object,
        code: int,
        msg: str,
        headers: object,
        newurl: str,
    ) -> urllib.request.Request | None:
        raise StageError("http_client", f"unexpected HTTP redirect {code}")


def _build_loopback_opener() -> urllib.request.OpenerDirector:
    return urllib.request.build_opener(
        urllib.request.ProxyHandler({}),
        urllib.request.HTTPHandler(),
        _NoRedirectHandler(),
    )


def _assert_loopback_http_url(url: str, stage: str) -> None:
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme != "http" or parsed.hostname != "127.0.0.1":
        raise StageError(stage, "non-loopback or non-HTTP URL rejected")
    if parsed.port not in (None, EMBY_DEFAULT_PORT):
        raise StageError(stage, f"unexpected loopback port {parsed.port}")


def _http_json_raw(
    opener: urllib.request.OpenerDirector,
    method: str,
    url: str,
    stage: str,
    *,
    body: dict[str, object] | None = None,
    headers: dict[str, str] | None = None,
) -> tuple[int, object | None]:
    """Perform a no-redirect HTTP request to literal loopback and parse optional JSON."""
    _assert_loopback_http_url(url, stage)
    req_headers = {"Accept": "application/json"}
    if headers:
        req_headers.update(headers)
    data: bytes | None = None
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        req_headers["Content-Type"] = "application/json"
    elif method in ("POST", "PUT"):
        data = b""
        req_headers["Content-Length"] = "0"

    req = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    try:
        with opener.open(req, timeout=HTTP_TIMEOUT_SECS) as resp:
            status = int(resp.status)
            raw = resp.read(2 * 1024 * 1024)
    except urllib.error.HTTPError as exc:
        raise StageError(stage, f"HTTP {exc.code} on {method} {urllib.parse.urlsplit(url).path}") from None
    except urllib.error.URLError as exc:
        raise StageError(stage, f"URLError ({type(exc.reason).__name__})") from None
    except http.client.HTTPException as exc:
        raise StageError(stage, f"HTTPException ({type(exc).__name__})") from None
    except StageError:
        raise
    except OSError as exc:
        raise StageError(stage, f"OSError ({type(exc).__name__})") from None

    if not raw or not raw.strip():
        return status, None
    try:
        parsed = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise StageError(stage, f"invalid JSON response ({type(exc).__name__})") from None
    return status, parsed


def http_json(
    opener: urllib.request.OpenerDirector,
    method: str,
    url: str,
    stage: str,
    *,
    body: dict[str, object] | None = None,
    headers: dict[str, str] | None = None,
) -> tuple[int, dict[str, object] | None]:
    """Perform a no-redirect HTTP request to literal loopback and require a JSON object."""
    status, parsed = _http_json_raw(
        opener,
        method,
        url,
        stage,
        body=body,
        headers=headers,
    )
    if parsed is None:
        return status, None
    if not isinstance(parsed, dict):
        raise StageError(stage, f"expected JSON object, got {type(parsed).__name__}")
    return status, parsed


def _check_ipv4_interfaces_loopback() -> None:
    """Inspect active IPv4 interfaces via SIOCGIFCONF and require loopback only."""
    import array

    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        max_ifaces = 64
        buf_size = max_ifaces * 40
        names = array.array("B", b"\0" * buf_size)
        outbytes = struct.unpack(
            "iL",
            fcntl.ioctl(
                sock.fileno(),
                SIOCGIFCONF,
                struct.pack("iL", buf_size, names.buffer_info()[0]),
            ),
        )[0]
        raw = names.tobytes()[:outbytes]

    # struct ifreq on 64-bit Linux is 40 bytes; on 32-bit Linux is 32 bytes.
    step = 40 if struct.calcsize("P") == 8 else 32
    for offset in range(0, len(raw), step):
        entry = raw[offset : offset + step]
        if len(entry) < 24:
            continue
        iface = entry[:16].split(b"\0", 1)[0].decode("ascii", errors="replace")
        ip_str = socket.inet_ntoa(entry[20:24])
        addr = ipaddress.IPv4Address(ip_str)
        if iface != "lo" or not addr.is_loopback:
            raise StageError(
                "preflight",
                f"non-loopback IPv4 interface detected: {iface}",
            )


def _check_ipv6_interfaces_loopback() -> None:
    inet6_path = Path("/proc/net/if_inet6")
    if not inet6_path.is_file():
        return
    for line in inet6_path.read_text(encoding="utf-8", errors="replace").splitlines():
        parts = line.split()
        if len(parts) < 6:
            continue
        hex_addr, iface = parts[0], parts[5]
        try:
            packed = bytes.fromhex(hex_addr)
            addr = ipaddress.IPv6Address(packed)
        except ValueError:
            raise StageError("preflight", f"unparseable IPv6 address on {iface}") from None
        if iface != "lo" or not addr.is_loopback:
            raise StageError(
                "preflight",
                f"non-loopback IPv6 interface detected: {iface}",
            )


def _check_sysfs_interfaces_loopback() -> None:
    net_dir = Path("/sys/class/net")
    if not net_dir.is_dir():
        raise StageError("preflight", "/sys/class/net is unavailable")
    has_lo_up = False
    for iface_dir in sorted(net_dir.iterdir()):
        flags_file = iface_dir / "flags"
        if not flags_file.is_file():
            continue
        try:
            flags = int(flags_file.read_text(encoding="utf-8").strip(), 0)
        except ValueError:
            raise StageError("preflight", f"invalid interface flags for {iface_dir.name}") from None
        is_up = bool(flags & IFF_UP)
        is_loop = bool(flags & IFF_LOOPBACK)
        if iface_dir.name == "lo" and is_up and is_loop:
            has_lo_up = True
        elif is_up:
            raise StageError(
                "preflight",
                f"non-loopback network interface is up: {iface_dir.name}",
            )
    if not has_lo_up:
        raise StageError("preflight", "loopback interface 'lo' is not up")


def _check_port_free(port: int) -> None:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        try:
            sock.bind(("127.0.0.1", port))
        except OSError as exc:
            if exc.errno == errno.EADDRINUSE:
                raise StageError(
                    "preflight",
                    f"default Emby loopback port {port} is already in use",
                ) from None
            raise StageError(
                "preflight",
                f"failed loopback port check ({type(exc).__name__})",
            ) from None


def run_preflight(binary: Path, server_bin: Path, ffmpeg_bin: Path) -> None:
    if not sys.platform.startswith("linux"):
        raise StageError("preflight", f"Linux required, got {sys.platform}")
    if not WORK_ROOT.is_dir():
        raise StageError("preflight", "/work directory does not exist")
    for label, path in (
        ("--binary", binary),
        ("--server", server_bin),
        ("--ffmpeg", ffmpeg_bin),
    ):
        if not path.is_file() or not os.access(path, os.X_OK):
            raise StageError("preflight", f"{label} is not an executable regular file")
    _check_sysfs_interfaces_loopback()
    _check_ipv4_interfaces_loopback()
    _check_ipv6_interfaces_loopback()
    _check_port_free(EMBY_DEFAULT_PORT)


def assert_no_emby_leakage(
    output: str,
    label: str,
    dynamic_secrets: tuple[str, ...],
) -> None:
    vel.assert_no_leakage(output, label)
    for secret in dynamic_secrets:
        if secret and secret in output:
            raise StageError("leakage", f"{label}: leaked dynamic secret")
    home_str = str(Path.home())
    if home_str and home_str not in ("/", "/root") and home_str in output:
        raise StageError("leakage", f"{label}: leaked host user path")


def _package_root(binary_path: Path) -> Path:
    """Return the Emby package root for `system/EmbyServer` or `bin/ffmpeg`."""
    return binary_path.parent.parent


def _build_emby_server_cmd(
    server_bin: Path,
    ffmpeg_bin: Path,
    programdata_dir: Path,
) -> list[str]:
    cmd = [
        str(server_bin),
        "-programdata",
        str(programdata_dir),
        "-ffmpeg",
        str(ffmpeg_bin),
    ]
    for tool_name, flag in (("ffdetect", "-ffdetect"), ("ffprobe", "-ffprobe")):
        tool_bin = ffmpeg_bin.parent / tool_name
        if tool_bin.is_file() and os.access(tool_bin, os.X_OK):
            cmd.extend([flag, str(tool_bin)])
    return cmd


MOVIE_TITLE = "Moonlit Orchard (2024)"
MOVIE_DURATION_SECS = 600
MOVIE_FPS = 1
MOVIE_SIZE = "160x120"


def _build_ffmpeg_movie_cmd(ffmpeg_bin: Path, movie_file: Path) -> list[str]:
    """Build deterministic ffmpeg command for a minimal non-sample synthetic movie."""
    return [
        str(ffmpeg_bin),
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        f"color=c=black:s={MOVIE_SIZE}:d={MOVIE_DURATION_SECS}:r={MOVIE_FPS}",
        "-c:v",
        "mpeg4",
        "-pix_fmt",
        "yuv420p",
        "-an",
        str(movie_file),
    ]


def generate_short_video(ffmpeg_bin: Path, movie_file: Path) -> None:
    movie_file.parent.mkdir(parents=True, exist_ok=True)
    cmd = _build_ffmpeg_movie_cmd(ffmpeg_bin, movie_file)
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(movie_file.parent),
        "TMPDIR": str(movie_file.parent),
    }
    if "LD_LIBRARY_PATH" in os.environ:
        env["LD_LIBRARY_PATH"] = os.environ["LD_LIBRARY_PATH"]

    try:
        proc = subprocess.run(
            cmd,
            text=True,
            capture_output=True,
            env=env,
            cwd=str(_package_root(ffmpeg_bin)),
            timeout=FFMPEG_TIMEOUT_SECS,
            check=False,
        )
    except subprocess.TimeoutExpired:
        raise StageError("generate_media", "ffmpeg timed out generating synthetic movie") from None

    if proc.returncode != 0:
        raise StageError("generate_media", f"ffmpeg failed with exit code {proc.returncode}")
    if not movie_file.is_file() or movie_file.stat().st_size == 0:
        raise StageError("generate_media", "generated video file is missing or empty")


def start_emby_server(
    server_bin: Path,
    ffmpeg_bin: Path,
    programdata_dir: Path,
    emby_home: Path,
    emby_log: Path,
) -> subprocess.Popen[bytes]:
    for d in (
        programdata_dir,
        emby_home,
        emby_home / "xdg_data",
        emby_home / "xdg_config",
        emby_home / "xdg_cache",
        emby_home / "tmp",
    ):
        d.mkdir(parents=True, exist_ok=True)
        os.chmod(d, 0o700)

    cmd = _build_emby_server_cmd(server_bin, ffmpeg_bin, programdata_dir)

    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(emby_home),
        "TMPDIR": str(emby_home / "tmp"),
        "XDG_DATA_HOME": str(emby_home / "xdg_data"),
        "XDG_CONFIG_HOME": str(emby_home / "xdg_config"),
        "XDG_CACHE_HOME": str(emby_home / "xdg_cache"),
    }
    if "LD_LIBRARY_PATH" in os.environ:
        env["LD_LIBRARY_PATH"] = os.environ["LD_LIBRARY_PATH"]

    log_fh = emby_log.open("wb")
    try:
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=log_fh,
            stderr=subprocess.STDOUT,
            env=env,
            cwd=str(_package_root(server_bin)),
            start_new_session=True,
        )
    except Exception as exc:
        log_fh.close()
        raise StageError("start_emby", f"failed to spawn EmbyServer ({type(exc).__name__})") from None
    log_fh.close()
    return proc


def wait_for_emby_ready(
    proc: subprocess.Popen[bytes],
    opener: urllib.request.OpenerDirector,
) -> str:
    deadline = time.monotonic() + EMBY_STARTUP_TIMEOUT_SECS
    last_err = "not ready"
    while time.monotonic() < deadline:
        rc = proc.poll()
        if rc is not None:
            raise StageError("start_emby", f"EmbyServer exited early with code {rc}")
        try:
            status, payload = http_json(
                opener,
                "GET",
                f"{EMBY_ORIGIN}/System/Info/Public",
                "start_emby",
            )
            if status == 200 and payload is not None:
                sid = payload.get("Id")
                if isinstance(sid, str) and sid.strip():
                    return sid
                last_err = "public info missing Id"
        except StageError as exc:
            last_err = exc.detail
        time.sleep(POLL_INTERVAL_SECS)
    raise StageError("start_emby", f"EmbyServer startup timed out ({last_err})")


def stop_emby_server(proc: subprocess.Popen[bytes] | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=EMBY_SHUTDOWN_TIMEOUT_SECS)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5.0)


def complete_startup_wizard(
    opener: urllib.request.OpenerDirector,
    server_id: str,
    temp_user: str,
    temp_password: str,
) -> tuple[str, str]:
    http_json(
        opener,
        "POST",
        f"{EMBY_ORIGIN}/Startup/Configuration",
        "startup_wizard",
        body={
            "UICulture": "en-US",
            "MetadataCountryCode": "US",
            "PreferredMetadataLanguage": "en",
        },
    )
    http_json(
        opener,
        "GET",
        f"{EMBY_ORIGIN}/Startup/User",
        "startup_wizard",
    )
    http_json(
        opener,
        "POST",
        f"{EMBY_ORIGIN}/Startup/User",
        "startup_wizard",
        body={"Name": temp_user, "Password": temp_password},
    )
    http_json(
        opener,
        "POST",
        f"{EMBY_ORIGIN}/Startup/Complete",
        "startup_wizard",
    )

    auth_header = (
        'MediaBrowser Client="MonarrQual", Device="MonarrQual", '
        'DeviceId="monarr-qual-1", Version="1.0.0"'
    )
    _, auth_resp = http_json(
        opener,
        "POST",
        f"{EMBY_USERS}/AuthenticateByName",
        "authenticate_user",
        body={"Username": temp_user, "Pw": temp_password},
        headers={"X-Emby-Authorization": auth_header},
    )
    if auth_resp is None:
        raise StageError("authenticate_user", "empty authentication response")

    token = auth_resp.get("AccessToken")
    user_obj = auth_resp.get("User")
    if not isinstance(token, str) or not token.strip():
        raise StageError("authenticate_user", "missing AccessToken")
    if not isinstance(user_obj, dict) or not isinstance(user_obj.get("Id"), str):
        raise StageError("authenticate_user", "missing User.Id")
    user_id = str(user_obj["Id"]).strip()
    if not user_id:
        raise StageError("authenticate_user", "empty User.Id")

    auth_sid = auth_resp.get("ServerId")
    if isinstance(auth_sid, str) and auth_sid and auth_sid != server_id:
        raise StageError("authenticate_user", "ServerId mismatch against public info")

    return user_id, token


def _extract_virtual_folder_locations(
    payload: object,
    library_name: str,
) -> tuple[bool, list[str], str | None]:
    """Return `(found, locations, item_id)` for a named virtual folder."""
    entries: object = payload
    if isinstance(payload, dict):
        entries = payload.get("Items")
    if not isinstance(entries, list):
        return False, [], None
    for entry in entries:
        if not isinstance(entry, dict) or entry.get("Name") != library_name:
            continue
        raw_locations = entry.get("Locations")
        locations = (
            [loc for loc in raw_locations if isinstance(loc, str)]
            if isinstance(raw_locations, list)
            else []
        )
        raw_id = entry.get("ItemId")
        item_id = raw_id.strip() if isinstance(raw_id, str) and raw_id.strip() else None
        return True, locations, item_id
    return False, [], None


def _paths_match_expected(locations: list[str], expected_dir: Path) -> bool:
    """Return True only when Locations contains exactly the one expected media path."""
    if len(locations) != 1:
        return False
    return os.path.normpath(locations[0]) == os.path.normpath(str(expected_dir))


def _inspect_movies_library_locations(
    opener: urllib.request.OpenerDirector,
    auth_headers: dict[str, str],
    movies_dir: Path,
    stage: str,
) -> tuple[bool, list[str], bool]:
    _, payload = _http_json_raw(
        opener,
        "GET",
        f"{EMBY_ORIGIN}/Library/VirtualFolders",
        stage,
        headers=auth_headers,
    )
    found, locations, _ = _extract_virtual_folder_locations(payload, "Movies")
    return found, locations, found and _paths_match_expected(locations, movies_dir)


def _is_refresh_task_running(tasks_payload: object) -> bool | None:
    """Return True if RefreshLibrary is Running, False if Idle/other, None if unknown."""
    if not isinstance(tasks_payload, list):
        return None
    for entry in tasks_payload:
        if not isinstance(entry, dict) or entry.get("Key") != "RefreshLibrary":
            continue
        state = entry.get("State")
        if isinstance(state, str):
            return state == "Running"
    return None


def _query_refresh_task_running(
    opener: urllib.request.OpenerDirector,
    auth_headers: dict[str, str],
) -> bool | None:
    try:
        _, payload = _http_json_raw(
            opener,
            "GET",
            f"{EMBY_ORIGIN}/ScheduledTasks",
            "wait_index",
            headers=auth_headers,
        )
    except StageError:
        return None
    return _is_refresh_task_running(payload)


def _evaluate_indexed_movie_response(
    resp: dict[str, object] | None,
) -> tuple[bool, int, int, int]:
    """Check strict movie indexing criteria and return `(ok, movie_count, total, media_sources_count)`."""
    items = resp.get("Items") if isinstance(resp, dict) else None
    total = resp.get("TotalRecordCount") if isinstance(resp, dict) else None
    movie_count = len(items) if isinstance(items, list) else 0
    total_count = total if isinstance(total, int) and not isinstance(total, bool) else 0
    sources = (
        items[0].get("MediaSources")
        if isinstance(items, list) and len(items) >= 1 and isinstance(items[0], dict)
        else None
    )
    media_sources_count = len(sources) if isinstance(sources, list) else 0
    ok = (
        total_count == 1
        and movie_count == 1
        and isinstance(items, list)
        and isinstance(items[0], dict)
        and isinstance(items[0].get("Id"), str)
        and bool(items[0]["Id"].strip())
        and isinstance(sources, list)
        and media_sources_count >= 1
        and any(
            isinstance(src, dict)
            and isinstance(src.get("Id"), str)
            and bool(src["Id"].strip())
            for src in sources
        )
    )
    return ok, movie_count, total_count, media_sources_count


def _extract_indexed_movie_edition(resp: dict[str, object] | None) -> tuple[str, str] | None:
    """Extract `(movie_id, unique_source_id)` from a validated single-movie Items payload."""
    ok, _, _, _ = _evaluate_indexed_movie_response(resp)
    if not ok or not isinstance(resp, dict):
        return None
    items = resp.get("Items")
    if not isinstance(items, list) or len(items) != 1 or not isinstance(items[0], dict):
        return None
    raw_movie_id = items[0].get("Id")
    if not isinstance(raw_movie_id, str) or not raw_movie_id.strip():
        return None
    movie_id = raw_movie_id.strip()

    sources = items[0].get("MediaSources")
    if not isinstance(sources, list):
        return None
    source_ids: list[str] = []
    for src in sources:
        if not isinstance(src, dict):
            return None
        raw_src_id = src.get("Id")
        if not isinstance(raw_src_id, str) or not raw_src_id.strip():
            return None
        source_ids.append(raw_src_id.strip())
    if len(source_ids) != 1:
        return None
    return movie_id, source_ids[0]


@dataclass(frozen=True)
class WaitIndexDiagnostics:
    all_movies: int = -1
    all_videos: int = -1
    all_total: int = -1
    parent_movies: int = -1
    parent_videos: int = -1
    parent_total: int = -1
    library_id_match: int = -1
    refresh_running: int = -1
    diag_err: str = "none"


def _library_id_compatibility(library_id: str, vf_item_id: str | None) -> int:
    """Return 1 if VirtualFolders ItemId matches Views Id, 0 if mismatched, -1 if missing."""
    if not vf_item_id or not vf_item_id.strip():
        return -1
    return 1 if vf_item_id.strip() == library_id.strip() else 0


def _count_movie_video_items(resp: dict[str, object] | None) -> tuple[int, int, int]:
    """Return `(movie_count, video_count, total_count)` from an Emby Items payload."""
    if not isinstance(resp, dict):
        return -1, -1, -1
    items = resp.get("Items")
    total = resp.get("TotalRecordCount")
    total_count = total if isinstance(total, int) and not isinstance(total, bool) else -1
    if not isinstance(items, list):
        return 0, 0, total_count
    movie_count = 0
    video_count = 0
    for item in items:
        if not isinstance(item, dict):
            continue
        item_type = item.get("Type")
        if item_type == "Movie":
            movie_count += 1
        elif item_type == "Video":
            video_count += 1
    return movie_count, video_count, total_count


def _query_unfiltered_movie_video_counts(
    opener: urllib.request.OpenerDirector,
    user_id: str,
    auth_headers: dict[str, str],
    *,
    parent_id: str | None,
) -> tuple[int, int, int]:
    params: dict[str, str] = {
        "Recursive": "true",
        "IncludeItemTypes": "Movie,Video",
        "EnableTotalRecordCount": "true",
        "Limit": "50",
    }
    if parent_id is not None:
        params["ParentId"] = parent_id
    items_qs = urllib.parse.urlencode(params)
    _, resp = http_json(
        opener,
        "GET",
        f"{EMBY_USERS}/{urllib.parse.quote(user_id, safe='')}/Items?{items_qs}",
        "wait_index",
        headers=auth_headers,
    )
    return _count_movie_video_items(resp)


def _collect_wait_index_diagnostics(
    opener: urllib.request.OpenerDirector,
    user_id: str,
    library_id: str,
    auth_headers: dict[str, str],
    movies_dir: Path,
    *,
    default_paths_match: bool,
) -> tuple[bool, WaitIndexDiagnostics]:
    """Collect bounded non-sensitive numeric diagnostics after wait_index timeout."""
    assigned_paths_match = default_paths_match
    library_id_match = -1
    all_movies = all_videos = all_total = -1
    parent_movies = parent_videos = parent_total = -1
    refresh_running = -1
    err_classes: list[str] = []

    def _record_err(exc: Exception) -> None:
        cls_name = type(exc).__name__
        if cls_name not in err_classes and len(err_classes) < 3:
            err_classes.append(cls_name)

    try:
        _, payload = _http_json_raw(
            opener,
            "GET",
            f"{EMBY_ORIGIN}/Library/VirtualFolders",
            "wait_index",
            headers=auth_headers,
        )
        found, locations, vf_item_id = _extract_virtual_folder_locations(payload, "Movies")
        assigned_paths_match = found and _paths_match_expected(locations, movies_dir)
        library_id_match = _library_id_compatibility(library_id, vf_item_id)
    except Exception as exc:
        _record_err(exc)

    try:
        all_movies, all_videos, all_total = _query_unfiltered_movie_video_counts(
            opener, user_id, auth_headers, parent_id=None
        )
    except Exception as exc:
        _record_err(exc)

    try:
        parent_movies, parent_videos, parent_total = _query_unfiltered_movie_video_counts(
            opener, user_id, auth_headers, parent_id=library_id
        )
    except Exception as exc:
        _record_err(exc)

    try:
        refresh_state = _query_refresh_task_running(opener, auth_headers)
        refresh_running = -1 if refresh_state is None else int(refresh_state)
    except Exception as exc:
        _record_err(exc)

    diag_err = "+".join(err_classes) if err_classes else "none"
    return assigned_paths_match, WaitIndexDiagnostics(
        all_movies=all_movies,
        all_videos=all_videos,
        all_total=all_total,
        parent_movies=parent_movies,
        parent_videos=parent_videos,
        parent_total=parent_total,
        library_id_match=library_id_match,
        refresh_running=refresh_running,
        diag_err=diag_err,
    )


def _format_wait_index_timeout_detail(
    assigned_paths_match: bool,
    movie_count: int,
    total_count: int,
    media_sources_count: int,
    diagnostics: WaitIndexDiagnostics | None = None,
) -> str:
    diag = diagnostics if diagnostics is not None else WaitIndexDiagnostics()
    return (
        "generated movie edition was not indexed before timeout "
        f"(assigned_paths_match={int(assigned_paths_match)}, "
        f"movie_count={movie_count}, "
        f"total={total_count}, "
        f"media_sources_count={media_sources_count}, "
        f"all_movies={diag.all_movies}, "
        f"all_videos={diag.all_videos}, "
        f"all_total={diag.all_total}, "
        f"parent_movies={diag.parent_movies}, "
        f"parent_videos={diag.parent_videos}, "
        f"parent_total={diag.parent_total}, "
        f"library_id_match={diag.library_id_match}, "
        f"refresh_running={diag.refresh_running}, "
        f"diag_err={diag.diag_err})"
    )


def create_movies_library_and_wait_index(
    opener: urllib.request.OpenerDirector,
    user_id: str,
    access_token: str,
    movies_dir: Path,
) -> tuple[str, str, str]:
    auth_headers = {"X-Emby-Token": access_token}
    query = urllib.parse.urlencode(
        [
            ("name", "Movies"),
            ("collectionType", "movies"),
            ("paths", str(movies_dir)),
            ("refreshLibrary", "true"),
        ]
    )
    http_json(
        opener,
        "POST",
        f"{EMBY_ORIGIN}/Library/VirtualFolders?{query}",
        "create_library",
        body={
            "LibraryOptions": {
                "EnableRealtimeMonitor": False,
                "PathInfos": [{"Path": str(movies_dir)}],
            }
        },
        headers=auth_headers,
    )

    library_id: str | None = None
    deadline = time.monotonic() + EMBY_INDEX_TIMEOUT_SECS
    while time.monotonic() < deadline:
        _, views = http_json(
            opener,
            "GET",
            f"{EMBY_USERS}/{urllib.parse.quote(user_id, safe='')}/Views",
            "create_library",
            headers=auth_headers,
        )
        items = views.get("Items") if views else None
        if isinstance(items, list):
            for entry in items:
                if (
                    isinstance(entry, dict)
                    and entry.get("Name") == "Movies"
                    and isinstance(entry.get("Id"), str)
                ):
                    library_id = entry["Id"]
                    break
        if library_id:
            break
        time.sleep(POLL_INTERVAL_SECS)

    if not library_id:
        raise StageError("create_library", "Movies view did not appear before timeout")

    found, locations, paths_match = _inspect_movies_library_locations(
        opener, auth_headers, movies_dir, "create_library"
    )
    if found and not paths_match and len(locations) == 0:
        paths_query = urllib.parse.urlencode({"refreshLibrary": "true"})
        http_json(
            opener,
            "POST",
            f"{EMBY_ORIGIN}/Library/VirtualFolders/Paths?{paths_query}",
            "create_library",
            body={
                "Name": "Movies",
                "Path": str(movies_dir),
                "PathInfo": {"Path": str(movies_dir)},
            },
            headers=auth_headers,
        )
        found, locations, paths_match = _inspect_movies_library_locations(
            opener, auth_headers, movies_dir, "create_library"
        )

    if not found or not paths_match:
        raise StageError(
            "create_library",
            f"Movies library locations mismatch (assigned_paths_match=0, path_count={len(locations)})",
        )

    refreshed = False
    wait_start = time.monotonic()
    last_movie_count = 0
    last_total_count = 0
    last_media_sources_count = 0
    assigned_paths_match = paths_match
    while time.monotonic() < deadline:
        items_qs = urllib.parse.urlencode(
            {
                "ParentId": library_id,
                "Recursive": "true",
                "IncludeItemTypes": "Movie",
                "Fields": "MediaSources",
                "EnableTotalRecordCount": "true",
            }
        )
        _, resp = http_json(
            opener,
            "GET",
            f"{EMBY_USERS}/{urllib.parse.quote(user_id, safe='')}/Items?{items_qs}",
            "wait_index",
            headers=auth_headers,
        )
        ok, last_movie_count, last_total_count, last_media_sources_count = (
            _evaluate_indexed_movie_response(resp)
        )
        edition = _extract_indexed_movie_edition(resp) if ok else None
        if ok and edition is not None:
            return library_id, edition[0], edition[1]
        if not refreshed:
            scan_running = _query_refresh_task_running(opener, auth_headers)
            if scan_running is False or (
                scan_running is None and (time.monotonic() - wait_start) >= 2.0
            ):
                http_json(
                    opener,
                    "POST",
                    f"{EMBY_ORIGIN}/Library/Refresh",
                    "wait_index",
                    headers=auth_headers,
                )
                refreshed = True
        time.sleep(POLL_INTERVAL_SECS)

    assigned_paths_match, diagnostics = _collect_wait_index_diagnostics(
        opener,
        user_id,
        library_id,
        auth_headers,
        movies_dir,
        default_paths_match=assigned_paths_match,
    )

    raise StageError(
        "wait_index",
        _format_wait_index_timeout_detail(
            assigned_paths_match,
            last_movie_count,
            last_total_count,
            last_media_sources_count,
            diagnostics,
        ),
    )


def test_single_mapped_edition_scan(
    binary: Path,
    sandbox: vel.Sandbox,
    ctx: EmbyContext,
    secrets_tuple: tuple[str, ...],
) -> dict[str, object]:
    proc = vel.run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "emby",
            "--server",
            ctx.server_id,
            "--library",
            ctx.library_id,
            "--viewer",
            ctx.user_id,
            "--origin",
            EMBY_ORIGIN,
            "--token-stdin",
        ],
        stdin_data=f"{ctx.access_token}\n",
    )
    assert_no_emby_leakage(proc.stdout + proc.stderr, "monarr_scan", secrets_tuple)
    if proc.returncode != 0:
        raise StageError("monarr_scan", f"monarr scan failed with exit code {proc.returncode}")
    data = vel.parse_snapshot_json(proc.stdout, "monarr_scan")
    if data.get("provider") != "emby" or data.get("action") != "scan":
        raise StageError("monarr_scan", "unexpected action/provider in scan output")
    if data.get("complete") is not True or data.get("item_count") != 1:
        raise StageError("monarr_scan", "expected complete=true and item_count=1")
    if data.get("observed_count") is not None or data.get("played_count") is not None:
        raise StageError(
            "monarr_scan",
            "expected null observed/played counts without --include-watch-state",
        )
    if int(data["generation"]) < 1:
        raise StageError("monarr_scan", "expected generation >= 1")
    return data


def _wrong_scope_id(actual: str, default: str) -> str:
    return f"{default}-alt" if default == actual else default


def _assert_valid_snapshot(
    data: dict[str, object],
    expected_generation: object,
    stage: str,
    detail: str,
    *,
    expected_observed_count: object = None,
    expected_played_count: object = None,
) -> None:
    obs = data.get("observed_count")
    played = data.get("played_count")
    if (
        data.get("present") is not True
        or data.get("complete") is not True
        or data.get("item_count") != 1
        or data.get("generation") != expected_generation
        or isinstance(obs, bool)
        or isinstance(played, bool)
        or obs != expected_observed_count
        or played != expected_played_count
    ):
        raise StageError(stage, detail)


def _assert_failed_wrong_server_snapshot(
    data: dict[str, object],
    stage: str,
) -> None:
    if (
        data.get("present") is not True
        or data.get("generation") != 1
        or data.get("complete") is not False
        or data.get("item_count") != 0
        or data.get("observed_count") is not None
        or data.get("played_count") is not None
    ):
        raise StageError(
            stage,
            "wrong server snapshot must be present=true, generation=1, complete=false, item_count=0",
        )


def _assert_absent_snapshot(
    data: dict[str, object],
    stage: str,
    detail: str,
) -> None:
    if (
        data.get("present") is not False
        or data.get("complete") is not False
        or data.get("generation") is not None
        or data.get("item_count") != 0
        or data.get("observed_count") is not None
        or data.get("played_count") is not None
    ):
        raise StageError(stage, detail)


def _assert_refresh_delivery(
    data: dict[str, object],
    *,
    expected_delivered: bool,
    stage: str,
    detail: str,
) -> None:
    delivered = data.get("delivered")
    if not isinstance(delivered, bool) or delivered is not expected_delivered:
        raise StageError(stage, detail)


def test_single_item_edition_refresh(
    binary: Path,
    sandbox: vel.Sandbox,
    ctx: EmbyContext,
    expected_scan: dict[str, object],
    secrets_tuple: tuple[str, ...],
) -> None:
    wrong_source = _wrong_scope_id(ctx.source_id, "wrong-emby-source-id")
    wrong_source_proc = vel.run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "refresh",
            "--provider",
            "emby",
            "--server",
            ctx.server_id,
            "--library",
            ctx.library_id,
            "--viewer",
            ctx.user_id,
            "--origin",
            EMBY_ORIGIN,
            "--token-stdin",
            "--allow-refresh",
            "--item",
            ctx.movie_id,
            "--source",
            wrong_source,
            "--revision",
            "rev-emby-wrong-source-1",
        ],
        stdin_data=f"{ctx.access_token}\n",
    )
    assert_no_emby_leakage(
        wrong_source_proc.stdout + wrong_source_proc.stderr,
        "refresh_wrong_source_denied",
        secrets_tuple,
    )
    if wrong_source_proc.returncode == 0:
        raise StageError("edition_refresh", "expected wrong-source refresh to be denied")

    optout_proc = vel.run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "refresh",
            "--provider",
            "emby",
            "--server",
            ctx.server_id,
            "--library",
            ctx.library_id,
            "--viewer",
            ctx.user_id,
            "--origin",
            EMBY_ORIGIN,
            "--token-stdin",
            "--item",
            ctx.movie_id,
            "--source",
            ctx.source_id,
            "--revision",
            "rev-emby-optout-1",
        ],
        stdin_data=f"{ctx.access_token}\n",
    )
    assert_no_emby_leakage(
        optout_proc.stdout + optout_proc.stderr,
        "refresh_opt_out_denied",
        secrets_tuple,
    )
    if optout_proc.returncode == 0:
        raise StageError(
            "edition_refresh",
            "expected refresh without --allow-refresh to be denied",
        )

    refresh_args = [
        "external-library",
        "refresh",
        "--provider",
        "emby",
        "--server",
        ctx.server_id,
        "--library",
        ctx.library_id,
        "--viewer",
        ctx.user_id,
        "--origin",
        EMBY_ORIGIN,
        "--token-stdin",
        "--allow-refresh",
        "--item",
        ctx.movie_id,
        "--source",
        ctx.source_id,
        "--revision",
        "rev-emby-qual-1",
    ]
    first_proc = vel.run_monarr(
        binary,
        sandbox,
        refresh_args,
        stdin_data=f"{ctx.access_token}\n",
    )
    assert_no_emby_leakage(
        first_proc.stdout + first_proc.stderr,
        "refresh_authorized_first",
        secrets_tuple,
    )
    if first_proc.returncode != 0:
        raise StageError(
            "edition_refresh",
            f"authorized refresh failed with exit code {first_proc.returncode}",
        )
    first_data = vel.parse_json_dict(first_proc.stdout, "refresh_authorized_first")
    _assert_refresh_delivery(
        first_data,
        expected_delivered=True,
        stage="edition_refresh",
        detail="expected first authorized refresh to report delivered=true",
    )

    dup_proc = vel.run_monarr(
        binary,
        sandbox,
        refresh_args,
        stdin_data=f"{ctx.access_token}\n",
    )
    assert_no_emby_leakage(
        dup_proc.stdout + dup_proc.stderr,
        "refresh_authorized_duplicate",
        secrets_tuple,
    )
    if dup_proc.returncode != 0:
        raise StageError(
            "edition_refresh",
            f"duplicate refresh failed with exit code {dup_proc.returncode}",
        )
    dup_data = vel.parse_json_dict(dup_proc.stdout, "refresh_authorized_duplicate")
    _assert_refresh_delivery(
        dup_data,
        expected_delivered=False,
        stage="edition_refresh",
        detail="expected duplicate refresh on new CLI process to report delivered=false",
    )

    snap_proc = vel.run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "emby",
            "--server",
            ctx.server_id,
            "--library",
            ctx.library_id,
            "--viewer",
            ctx.user_id,
        ],
    )
    assert_no_emby_leakage(
        snap_proc.stdout + snap_proc.stderr,
        "refresh_snapshot_preserved",
        secrets_tuple,
    )
    if snap_proc.returncode != 0:
        raise StageError(
            "edition_refresh",
            f"snapshot read after refresh failed with exit code {snap_proc.returncode}",
        )
    snap_data = vel.parse_snapshot_json(snap_proc.stdout, "refresh_snapshot_preserved")
    _assert_valid_snapshot(
        snap_data,
        expected_scan["generation"],
        "edition_refresh",
        "existing valid snapshot generation was altered by refresh trial",
    )


def test_wrong_server_denied(
    binary: Path,
    sandbox: vel.Sandbox,
    ctx: EmbyContext,
    expected_scan: dict[str, object],
    secrets_tuple: tuple[str, ...],
) -> None:
    wrong_server = _wrong_scope_id(ctx.server_id, "wrong-emby-server-id")
    wrong_viewer = _wrong_scope_id(ctx.user_id, "wrong-emby-viewer-id")

    denied = vel.run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "emby",
            "--server",
            wrong_server,
            "--library",
            ctx.library_id,
            "--viewer",
            ctx.user_id,
            "--origin",
            EMBY_ORIGIN,
            "--token-stdin",
        ],
        stdin_data=f"{ctx.access_token}\n",
    )
    assert_no_emby_leakage(denied.stdout + denied.stderr, "wrong_server_denied", secrets_tuple)
    if denied.returncode == 0:
        raise StageError("wrong_server_denied", "expected mismatched server scan to be denied")

    wrong_snap = vel.run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "emby",
            "--server",
            wrong_server,
            "--library",
            ctx.library_id,
            "--viewer",
            ctx.user_id,
        ],
    )
    assert_no_emby_leakage(
        wrong_snap.stdout + wrong_snap.stderr, "wrong_server_snapshot", secrets_tuple
    )
    if wrong_snap.returncode != 0:
        raise StageError("wrong_server_denied", "wrong-server snapshot read failed")
    wrong_data = vel.parse_snapshot_json(wrong_snap.stdout, "wrong_server_snapshot")
    _assert_failed_wrong_server_snapshot(wrong_data, "wrong_server_denied")

    valid_snap = vel.run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "emby",
            "--server",
            ctx.server_id,
            "--library",
            ctx.library_id,
            "--viewer",
            ctx.user_id,
        ],
    )
    assert_no_emby_leakage(
        valid_snap.stdout + valid_snap.stderr, "valid_snapshot_preserved", secrets_tuple
    )
    if valid_snap.returncode != 0:
        raise StageError("wrong_server_denied", "valid snapshot read failed")
    valid_data = vel.parse_snapshot_json(valid_snap.stdout, "valid_snapshot_preserved")
    _assert_valid_snapshot(
        valid_data,
        expected_scan["generation"],
        "wrong_server_denied",
        "existing valid snapshot was altered",
    )

    wrong_viewer_snap = vel.run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "emby",
            "--server",
            ctx.server_id,
            "--library",
            ctx.library_id,
            "--viewer",
            wrong_viewer,
        ],
    )
    assert_no_emby_leakage(
        wrong_viewer_snap.stdout + wrong_viewer_snap.stderr,
        "wrong_viewer_snapshot",
        secrets_tuple,
    )
    if wrong_viewer_snap.returncode != 0:
        raise StageError("wrong_server_denied", "wrong-viewer snapshot read failed")
    wrong_viewer_data = vel.parse_json_dict(wrong_viewer_snap.stdout, "wrong_viewer_snapshot")
    _assert_absent_snapshot(
        wrong_viewer_data,
        "wrong_server_denied",
        "wrong viewer never-scanned scope unexpectedly persisted snapshot",
    )


def _extract_movie_user_data_played(
    resp: dict[str, object] | None,
    expected_movie_id: str,
) -> bool | None:
    """Extract `UserData.Played` boolean for the single expected movie item, or None."""
    if not isinstance(resp, dict):
        return None
    total = resp.get("TotalRecordCount")
    if total != 1 or isinstance(total, bool):
        return None
    items = resp.get("Items")
    if not isinstance(items, list) or len(items) != 1 or not isinstance(items[0], dict):
        return None
    raw_id = items[0].get("Id")
    if not isinstance(raw_id, str) or raw_id.strip() != expected_movie_id:
        return None
    user_data = items[0].get("UserData")
    if not isinstance(user_data, dict):
        return None
    played = user_data.get("Played")
    return played if isinstance(played, bool) else None


def _watch_state_leakage_markers(
    ctx: EmbyContext,
    secrets_tuple: tuple[str, ...],
) -> tuple[str, ...]:
    """Return sensitive IDs, URLs, secrets, and raw UserData field markers."""
    markers: list[str] = [s for s in secrets_tuple if s]
    for ident in (
        ctx.server_id,
        ctx.user_id,
        ctx.library_id,
        ctx.movie_id,
        ctx.source_id,
    ):
        if isinstance(ident, str) and len(ident) >= 6:
            markers.append(ident)
    markers.extend(
        (
            EMBY_ORIGIN,
            "127.0.0.1",
            "PlayedItems",
            "UserData",
            "PlaybackPositionTicks",
            "PlayCount",
        )
    )
    return tuple(dict.fromkeys(markers))


def _mark_emby_movie_played(
    opener: urllib.request.OpenerDirector,
    ctx: EmbyContext,
) -> None:
    """Mark the synthetic movie as played for the disposable user and verify server UserData."""
    auth_headers = {"X-Emby-Token": ctx.access_token}
    user_q = urllib.parse.quote(ctx.user_id, safe="")
    movie_q = urllib.parse.quote(ctx.movie_id, safe="")
    http_json(
        opener,
        "POST",
        f"{EMBY_USERS}/{user_q}/PlayedItems/{movie_q}",
        "mark_played",
        headers=auth_headers,
    )

    items_qs = urllib.parse.urlencode(
        {
            "ParentId": ctx.library_id,
            "Recursive": "true",
            "IncludeItemTypes": "Movie",
            "Fields": "MediaSources,UserData",
            "EnableTotalRecordCount": "true",
        }
    )
    _, resp = http_json(
        opener,
        "GET",
        f"{EMBY_USERS}/{user_q}/Items?{items_qs}",
        "verify_server_userdata",
        headers=auth_headers,
    )
    if _extract_movie_user_data_played(resp, ctx.movie_id) is not True:
        raise StageError(
            "verify_server_userdata",
            "expected Emby server UserData.Played=true after PlayedItems POST",
        )


def _run_emby_watch_scan(
    binary: Path,
    sandbox: vel.Sandbox,
    ctx: EmbyContext,
    leakage_markers: tuple[str, ...],
    label: str,
) -> dict[str, object]:
    proc = vel.run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "scan",
            "--provider",
            "emby",
            "--server",
            ctx.server_id,
            "--library",
            ctx.library_id,
            "--viewer",
            ctx.user_id,
            "--origin",
            EMBY_ORIGIN,
            "--token-stdin",
            "--include-watch-state",
        ],
        stdin_data=f"{ctx.access_token}\n",
    )
    assert_no_emby_leakage(proc.stdout + proc.stderr, label, leakage_markers)
    if proc.returncode != 0:
        raise StageError(
            "observed_playback",
            f"{label} failed with exit code {proc.returncode}",
        )
    data = vel.parse_snapshot_json(proc.stdout, label)
    if data.get("provider") != "emby" or data.get("action") != "scan":
        raise StageError(
            "observed_playback",
            f"unexpected action/provider in {label} output",
        )
    if data.get("complete") is not True or data.get("item_count") != 1:
        raise StageError(
            "observed_playback",
            f"expected complete=true and item_count=1 in {label}",
        )
    if data.get("observed_count") != 1 or data.get("played_count") != 1:
        raise StageError(
            "observed_playback",
            f"expected observed_count=1 and played_count=1 in {label}",
        )
    return data


def test_observed_playback_opt_in(
    opener: urllib.request.OpenerDirector,
    binary: Path,
    sandbox: vel.Sandbox,
    ctx: EmbyContext,
    expected_scan: dict[str, object],
    secrets_tuple: tuple[str, ...],
) -> dict[str, object]:
    _mark_emby_movie_played(opener, ctx)
    leakage_markers = _watch_state_leakage_markers(ctx, secrets_tuple)

    first_watch = _run_emby_watch_scan(
        binary,
        sandbox,
        ctx,
        leakage_markers,
        "monarr_watch_scan_first",
    )
    prev_gen = int(expected_scan["generation"])
    first_gen = int(first_watch["generation"])
    if first_gen <= prev_gen:
        raise StageError(
            "observed_playback",
            "expected opted-in watch-state scan to bump valid generation",
        )

    replay_watch = _run_emby_watch_scan(
        binary,
        sandbox,
        ctx,
        leakage_markers,
        "monarr_watch_scan_replay",
    )
    replay_gen = int(replay_watch["generation"])
    if replay_gen <= first_gen:
        raise StageError(
            "observed_playback",
            "expected replay watch-state scan to bump valid generation",
        )
    return replay_watch


def test_offline_snapshot_after_server_stop(
    binary: Path,
    sandbox: vel.Sandbox,
    ctx: EmbyContext,
    expected_scan: dict[str, object],
    secrets_tuple: tuple[str, ...],
    *,
    expected_observed_count: object = None,
    expected_played_count: object = None,
) -> None:
    leakage_markers = _watch_state_leakage_markers(ctx, secrets_tuple)
    snap = vel.run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "emby",
            "--server",
            ctx.server_id,
            "--library",
            ctx.library_id,
            "--viewer",
            ctx.user_id,
        ],
    )
    assert_no_emby_leakage(snap.stdout + snap.stderr, "offline_snapshot", leakage_markers)
    if snap.returncode != 0:
        raise StageError(
            "offline_snapshot",
            f"offline snapshot failed with exit code {snap.returncode}",
        )
    data = vel.parse_snapshot_json(snap.stdout, "offline_snapshot")
    _assert_valid_snapshot(
        data,
        expected_scan["generation"],
        "offline_snapshot",
        "offline snapshot did not match scanned edition",
        expected_observed_count=expected_observed_count,
        expected_played_count=expected_played_count,
    )

    wrong_server = _wrong_scope_id(ctx.server_id, "wrong-emby-server-id")
    wrong_snap = vel.run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "emby",
            "--server",
            wrong_server,
            "--library",
            ctx.library_id,
            "--viewer",
            ctx.user_id,
        ],
    )
    assert_no_emby_leakage(
        wrong_snap.stdout + wrong_snap.stderr, "offline_wrong_server_snapshot", secrets_tuple
    )
    if wrong_snap.returncode != 0:
        raise StageError(
            "offline_snapshot",
            f"offline wrong-server snapshot failed with exit code {wrong_snap.returncode}",
        )
    wrong_data = vel.parse_snapshot_json(wrong_snap.stdout, "offline_wrong_server_snapshot")
    _assert_failed_wrong_server_snapshot(wrong_data, "offline_snapshot")

    wrong_viewer = _wrong_scope_id(ctx.user_id, "wrong-emby-viewer-id")
    wrong_viewer_snap = vel.run_monarr(
        binary,
        sandbox,
        [
            "external-library",
            "snapshot",
            "--provider",
            "emby",
            "--server",
            ctx.server_id,
            "--library",
            ctx.library_id,
            "--viewer",
            wrong_viewer,
        ],
    )
    assert_no_emby_leakage(
        wrong_viewer_snap.stdout + wrong_viewer_snap.stderr,
        "offline_wrong_viewer_snapshot",
        secrets_tuple,
    )
    if wrong_viewer_snap.returncode != 0:
        raise StageError(
            "offline_snapshot",
            f"offline wrong-viewer snapshot failed with exit code {wrong_viewer_snap.returncode}",
        )
    wrong_viewer_data = vel.parse_json_dict(
        wrong_viewer_snap.stdout, "offline_wrong_viewer_snapshot"
    )
    _assert_absent_snapshot(
        wrong_viewer_data,
        "offline_snapshot",
        "offline wrong-viewer never-scanned scope unexpectedly persisted snapshot",
    )


def _run_self_tests() -> int:
    for bad_url in (
        "https://127.0.0.1:8096/System/Info/Public",
        "http://localhost:8096/System/Info/Public",
        "http://192.0.2.10:8096/System/Info/Public",
        "http://127.0.0.1:9999/System/Info/Public",
    ):
        try:
            _assert_loopback_http_url(bad_url, "self_test")
        except StageError:
            pass
        else:
            raise AssertionError(f"expected URL rejection for {bad_url}")

    _assert_loopback_http_url(f"{EMBY_ORIGIN}/System/Info/Public", "self_test")
    try:
        assert_no_emby_leakage("token=qual-secret-123", "self_test", ("qual-secret-123",))
    except StageError:
        pass
    else:
        raise AssertionError("expected dynamic secret leakage to be caught")

    with tempfile.TemporaryDirectory(prefix="monarr-emby-selftest-") as tmp:
        tmp_root = Path(tmp)
        pkg_root = tmp_root / "opt" / "emby-server"
        server_bin = pkg_root / "system" / "EmbyServer"
        ffmpeg_bin = pkg_root / "bin" / "ffmpeg"
        ffdetect_bin = pkg_root / "bin" / "ffdetect"
        ffprobe_bin = pkg_root / "bin" / "ffprobe"
        programdata_dir = tmp_root / "emby_programdata"
        server_bin.parent.mkdir(parents=True)
        ffmpeg_bin.parent.mkdir(parents=True)
        for exe in (server_bin, ffmpeg_bin, ffdetect_bin, ffprobe_bin):
            exe.write_text("", encoding="utf-8")
            os.chmod(exe, 0o700)

        assert _package_root(server_bin) == pkg_root
        assert _package_root(ffmpeg_bin) == pkg_root
        cmd = _build_emby_server_cmd(server_bin, ffmpeg_bin, programdata_dir)
        assert cmd == [
            str(server_bin),
            "-programdata",
            str(programdata_dir),
            "-ffmpeg",
            str(ffmpeg_bin),
            "-ffdetect",
            str(ffdetect_bin),
            "-ffprobe",
            str(ffprobe_bin),
        ]

        os.chmod(ffdetect_bin, 0o600)
        ffprobe_bin.unlink()
        cmd_minimal = _build_emby_server_cmd(server_bin, ffmpeg_bin, programdata_dir)
        assert cmd_minimal == [
            str(server_bin),
            "-programdata",
            str(programdata_dir),
            "-ffmpeg",
            str(ffmpeg_bin),
        ]

        expected_movies = tmp_root / "emby_media" / "Movies"
        vf_payload = [
            {"Name": "Shows", "Locations": [str(tmp_root / "shows")], "ItemId": "2"},
            {"Name": "Movies", "Locations": [str(expected_movies)], "ItemId": "3"},
        ]
        found, locs, item_id = _extract_virtual_folder_locations(vf_payload, "Movies")
        assert found is True and locs == [str(expected_movies)] and item_id == "3"
        assert _paths_match_expected(locs, expected_movies) is True
        assert _paths_match_expected([f"{expected_movies}/"], expected_movies) is True
        assert _paths_match_expected([], expected_movies) is False
        assert _paths_match_expected([str(expected_movies), str(tmp_root)], expected_movies) is False

        found_empty, locs_empty, _ = _extract_virtual_folder_locations(
            [{"Name": "Movies", "Locations": [], "ItemId": "3"}],
            "Movies",
        )
        assert found_empty is True and locs_empty == []
        assert _paths_match_expected(locs_empty, expected_movies) is False

        assert _is_refresh_task_running([{"Key": "RefreshLibrary", "State": "Running"}]) is True
        assert _is_refresh_task_running([{"Key": "RefreshLibrary", "State": "Idle"}]) is False
        assert _is_refresh_task_running([{"Key": "OtherTask", "State": "Running"}]) is None
        assert _is_refresh_task_running({}) is None

        assert _evaluate_indexed_movie_response(
            {
                "TotalRecordCount": 1,
                "Items": [{"Id": "m-1", "MediaSources": [{"Id": "ms-1"}]}],
            }
        ) == (True, 1, 1, 1)
        assert _evaluate_indexed_movie_response(
            {"TotalRecordCount": 1, "Items": [{"Id": "m-1", "MediaSources": []}]}
        ) == (False, 1, 1, 0)
        assert _evaluate_indexed_movie_response(
            {"TotalRecordCount": 1, "Items": [{"Id": "", "MediaSources": [{"Id": "ms-1"}]}]}
        ) == (False, 1, 1, 1)
        assert _evaluate_indexed_movie_response({"TotalRecordCount": 0, "Items": []}) == (
            False,
            0,
            0,
            0,
        )

        assert _extract_indexed_movie_edition(
            {
                "TotalRecordCount": 1,
                "Items": [{"Id": "m-1", "MediaSources": [{"Id": "ms-1"}]}],
            }
        ) == ("m-1", "ms-1")
        assert _extract_indexed_movie_edition(
            {
                "TotalRecordCount": 1,
                "Items": [
                    {"Id": "m-1", "MediaSources": [{"Id": "ms-1"}, {"Id": "ms-2"}]}
                ],
            }
        ) is None
        assert _extract_indexed_movie_edition(
            {"TotalRecordCount": 1, "Items": [{"Id": "m-1", "MediaSources": []}]}
        ) is None
        assert _extract_indexed_movie_edition(None) is None

        assert "sample" not in MOVIE_TITLE.lower()
        assert MOVIE_DURATION_SECS >= 300
        assert MOVIE_FPS == 1
        movie_target = expected_movies / MOVIE_TITLE / f"{MOVIE_TITLE}.mp4"
        ffmpeg_cmd = _build_ffmpeg_movie_cmd(ffmpeg_bin, movie_target)
        assert ffmpeg_cmd[-1] == str(movie_target)
        assert f"color=c=black:s={MOVIE_SIZE}:d={MOVIE_DURATION_SECS}:r={MOVIE_FPS}" in ffmpeg_cmd

        assert _library_id_compatibility("3", "3") == 1
        assert _library_id_compatibility("3", "4") == 0
        assert _library_id_compatibility("3", None) == -1
        assert _library_id_compatibility("3", "  ") == -1

        assert _count_movie_video_items(None) == (-1, -1, -1)
        assert _count_movie_video_items(
            {
                "TotalRecordCount": 3,
                "Items": [
                    {"Type": "Movie"},
                    {"Type": "Video"},
                    {"Type": "Video"},
                ],
            }
        ) == (1, 2, 3)

        detail = _format_wait_index_timeout_detail(
            True,
            0,
            0,
            0,
            WaitIndexDiagnostics(
                all_movies=0,
                all_videos=1,
                all_total=1,
                parent_movies=0,
                parent_videos=0,
                parent_total=0,
                library_id_match=1,
                refresh_running=0,
                diag_err="StageError",
            ),
        )
        assert detail == (
            "generated movie edition was not indexed before timeout "
            "(assigned_paths_match=1, movie_count=0, total=0, media_sources_count=0, "
            "all_movies=0, all_videos=1, all_total=1, "
            "parent_movies=0, parent_videos=0, parent_total=0, "
            "library_id_match=1, refresh_running=0, diag_err=StageError)"
        )

        assert _wrong_scope_id("srv-1", "wrong-emby-server-id") == "wrong-emby-server-id"
        assert _wrong_scope_id("wrong-emby-server-id", "wrong-emby-server-id") == (
            "wrong-emby-server-id-alt"
        )

        _assert_valid_snapshot(
            {"present": True, "complete": True, "generation": 1, "item_count": 1},
            1,
            "self_test",
            "valid snapshot rejected",
        )
        _assert_valid_snapshot(
            {
                "present": True,
                "complete": True,
                "generation": 2,
                "item_count": 1,
                "observed_count": 1,
                "played_count": 1,
            },
            2,
            "self_test",
            "valid watch snapshot rejected",
            expected_observed_count=1,
            expected_played_count=1,
        )
        for bad_watch_snap in (
            {
                "present": True,
                "complete": True,
                "generation": 2,
                "item_count": 1,
                "observed_count": True,
                "played_count": 1,
            },
            {
                "present": True,
                "complete": True,
                "generation": 2,
                "item_count": 1,
                "observed_count": 1,
                "played_count": 2,
            },
        ):
            try:
                _assert_valid_snapshot(
                    bad_watch_snap,
                    2,
                    "self_test",
                    "bad watch snapshot",
                    expected_observed_count=1,
                    expected_played_count=1,
                )
            except StageError:
                pass
            else:
                raise AssertionError(f"expected watch snapshot rejection for {bad_watch_snap}")

        assert _extract_movie_user_data_played(
            {
                "TotalRecordCount": 1,
                "Items": [{"Id": "m-1", "UserData": {"Played": True, "PlayCount": 1}}],
            },
            "m-1",
        ) is True
        assert _extract_movie_user_data_played(
            {
                "TotalRecordCount": 1,
                "Items": [{"Id": "m-1", "UserData": {"Played": False, "PlayCount": 2}}],
            },
            "m-1",
        ) is False
        assert _extract_movie_user_data_played(
            {
                "TotalRecordCount": 1,
                "Items": [{"Id": "m-1", "UserData": {"PlayCount": 3}}],
            },
            "m-1",
        ) is None
        assert _extract_movie_user_data_played(
            {
                "TotalRecordCount": 1,
                "Items": [{"Id": "m-other", "UserData": {"Played": True}}],
            },
            "m-1",
        ) is None

        sample_ctx = EmbyContext(
            server_id="srv-abcdef",
            user_id="usr-123456",
            library_id="3",
            access_token="tok-secret",
            movie_id="4",
            source_id="src-987654",
        )
        markers = _watch_state_leakage_markers(sample_ctx, ("tok-secret",))
        assert "srv-abcdef" in markers and "usr-123456" in markers and "src-987654" in markers
        assert "3" not in markers and "4" not in markers
        assert EMBY_ORIGIN in markers and "UserData" in markers and "PlayCount" in markers

        _assert_failed_wrong_server_snapshot(
            {"present": True, "complete": False, "generation": 1, "item_count": 0},
            "self_test",
        )
        for bad_wrong_snap in (
            {"present": False, "complete": False, "generation": 1, "item_count": 0},
            {"present": True, "complete": True, "generation": 1, "item_count": 0},
            {"present": True, "complete": False, "generation": 2, "item_count": 0},
            {"present": True, "complete": False, "generation": 1, "item_count": 1},
            {
                "present": True,
                "complete": False,
                "generation": 1,
                "item_count": 0,
                "observed_count": 1,
                "played_count": 0,
            },
        ):
            try:
                _assert_failed_wrong_server_snapshot(bad_wrong_snap, "self_test")
            except StageError:
                pass
            else:
                raise AssertionError(f"expected wrong-server snapshot rejection for {bad_wrong_snap}")

        _assert_absent_snapshot(
            {"present": False, "complete": False, "generation": None, "item_count": 0},
            "self_test",
            "absent snapshot rejected",
        )
        for bad_absent_snap in (
            {"present": True, "complete": False, "generation": None, "item_count": 0},
            {"present": False, "complete": True, "generation": None, "item_count": 0},
            {"present": False, "complete": False, "generation": 1, "item_count": 0},
            {"present": False, "complete": False, "generation": None, "item_count": 1},
        ):
            try:
                _assert_absent_snapshot(bad_absent_snap, "self_test", "bad absent")
            except StageError:
                pass
            else:
                raise AssertionError(f"expected absent snapshot rejection for {bad_absent_snap}")

        _assert_refresh_delivery(
            {"delivered": True},
            expected_delivered=True,
            stage="self_test",
            detail="delivered=true rejected",
        )
        _assert_refresh_delivery(
            {"delivered": False},
            expected_delivered=False,
            stage="self_test",
            detail="delivered=false rejected",
        )
        for bad_refresh in (
            {},
            {"delivered": False},
            {"delivered": "true"},
            {"delivered": 1},
        ):
            try:
                _assert_refresh_delivery(
                    bad_refresh,
                    expected_delivered=True,
                    stage="self_test",
                    detail="bad refresh",
                )
            except StageError:
                pass
            else:
                raise AssertionError(f"expected refresh delivery rejection for {bad_refresh}")

    print("PASS self_test")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Offline independent Emby server qualification for `monarr external-library`."
    )
    parser.add_argument("--binary", type=Path, help="Path to the monarr binary")
    parser.add_argument("--server", type=Path, help="Path to EmbyServer binary")
    parser.add_argument("--ffmpeg", type=Path, help="Path to ffmpeg binary")
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run pure-Python helper regression checks and exit",
    )
    args = parser.parse_args()

    if args.self_test:
        return _run_self_tests()

    if args.binary is None or args.server is None or args.ffmpeg is None:
        parser.error("--binary, --server, and --ffmpeg are required")

    binary = args.binary.expanduser().resolve()
    server_bin = args.server.expanduser().resolve()
    ffmpeg_bin = args.ffmpeg.expanduser().resolve()

    run_preflight(binary, server_bin, ffmpeg_bin)

    emby_proc: subprocess.Popen[bytes] | None = None
    opener = _build_loopback_opener()
    temp_user = f"qual-user-{secrets.token_hex(4)}"
    temp_password = secrets.token_urlsafe(18)

    with tempfile.TemporaryDirectory(prefix="monarr-emby-qual-", dir=str(WORK_ROOT)) as tmp:
        root = Path(tmp)
        os.chmod(root, 0o700)
        try:
            sandbox = vel.Sandbox(
                root=root,
                data_dir=root / "data",
                downloads_dir=root / "downloads",
                staging_dir=root / "staging",
                tv_dir=root / "tv",
                home_dir=root / "home",
                config_path=root / "monarr.toml",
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
            vel.init_db_via_cli(binary, sandbox)

            movies_dir = root / "emby_media" / "Movies"
            movie_file = movies_dir / MOVIE_TITLE / f"{MOVIE_TITLE}.mp4"
            generate_short_video(ffmpeg_bin, movie_file)

            emby_proc = start_emby_server(
                server_bin=server_bin,
                ffmpeg_bin=ffmpeg_bin,
                programdata_dir=root / "emby_programdata",
                emby_home=root / "emby_home",
                emby_log=root / "emby_server.log",
            )
            server_id = wait_for_emby_ready(emby_proc, opener)
            user_id, access_token = complete_startup_wizard(
                opener, server_id, temp_user, temp_password
            )
            library_id, movie_id, source_id = create_movies_library_and_wait_index(
                opener, user_id, access_token, movies_dir
            )
            ctx = EmbyContext(
                server_id=server_id,
                user_id=user_id,
                library_id=library_id,
                access_token=access_token,
                movie_id=movie_id,
                source_id=source_id,
            )
            secrets_tuple = (access_token, temp_password, temp_user)

            scan_data = test_single_mapped_edition_scan(binary, sandbox, ctx, secrets_tuple)
            print("PASS test_single_mapped_edition_scan")

            test_single_item_edition_refresh(
                binary, sandbox, ctx, scan_data, secrets_tuple
            )
            print("PASS test_single_item_edition_refresh")

            test_wrong_server_denied(binary, sandbox, ctx, scan_data, secrets_tuple)
            print("PASS test_wrong_server_denied")

            watch_scan_data = test_observed_playback_opt_in(
                opener, binary, sandbox, ctx, scan_data, secrets_tuple
            )
            print("PASS test_observed_playback_opt_in")

            stop_emby_server(emby_proc)
            emby_proc = None

            test_offline_snapshot_after_server_stop(
                binary,
                sandbox,
                ctx,
                watch_scan_data,
                secrets_tuple,
                expected_observed_count=1,
                expected_played_count=1,
            )
            print("PASS test_offline_snapshot_after_server_stop")
        finally:
            stop_emby_server(emby_proc)
            shutil.rmtree(root, ignore_errors=True)

    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except StageError as exc:
        print(f"FAIL {exc}", file=sys.stderr)
        raise SystemExit(1)
    except Exception as exc:
        print(f"FAIL [unexpected] {type(exc).__name__}", file=sys.stderr)
        raise SystemExit(1)
