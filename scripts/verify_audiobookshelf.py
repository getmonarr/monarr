#!/usr/bin/env python3
"""Disposable stdlib verification harness for Audiobookshelf v2.39.0 + Monarr reader_http."""

from __future__ import annotations

import argparse
import http.client
import json
import os
import re
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from typing import Any
from unittest import mock

EXACT_LIBTEST_NAME = (
    "domains::reader_http::real_reader_tests::"
    "real_reader_lost_refresh_reply_and_read_only_restart"
)

STARTUP_TIMEOUT_SECS = 30.0
SCAN_TIMEOUT_SECS = 30.0
FFMPEG_TIMEOUT_SECS = 30.0
LIBTEST_TIMEOUT_SECS = 120.0
SHUTDOWN_TIMEOUT_SECS = 10.0
HTTP_TIMEOUT_SECS = 10.0
POLL_INTERVAL_SECS = 0.25


class VerificationError(RuntimeError):
    """Sanitized verification failure without secrets, URLs, or raw payloads."""


def log(msg: str) -> None:
    print(f"[verify_audiobookshelf] {msg}", flush=True)


def validate_executable(path_str: str, label: str) -> Path:
    path = Path(path_str)
    if not path.is_file():
        raise VerificationError(f"{label} path does not exist or is not a file")
    if not os.access(path, os.X_OK):
        raise VerificationError(f"{label} path is not executable")
    return path.resolve()


def validate_regular_file(path_str: str, label: str) -> Path:
    path = Path(path_str)
    if not path.is_file():
        raise VerificationError(f"{label} path does not exist or is not a file")
    return path.resolve()


def resolve_app_root(entrypoint_path: Path) -> Path:
    parent = entrypoint_path.parent
    if parent.name == "dist-server":
        app_root = parent.parent
    elif (parent.parent / "package.json").is_file() and not (parent / "package.json").is_file():
        app_root = parent.parent
    else:
        app_root = parent
    if not app_root.is_dir():
        raise VerificationError("Audiobookshelf app root directory does not exist")
    return app_root.resolve()


def resolve_executable_in_path(name: str, path_value: str) -> Path | None:
    resolved = shutil.which(name, path=path_value)
    if not resolved:
        return None
    return validate_executable(resolved, name)


def validate_server_env(environ: dict[str, str] | os._Environ[str] | None = None) -> dict[str, str]:
    source = os.environ if environ is None else environ
    scoped: dict[str, str] = {}

    ld_library_path = source.get("LD_LIBRARY_PATH")
    if ld_library_path:
        scoped["LD_LIBRARY_PATH"] = ld_library_path

    nusqlite_dir = source.get("NUSQLITE3_DIR")
    if nusqlite_dir:
        dir_path = Path(nusqlite_dir)
        if not dir_path.is_dir():
            raise VerificationError("NUSQLITE3_DIR does not exist or is not a directory")
        scoped["NUSQLITE3_DIR"] = str(dir_path.resolve())

    nusqlite_path = source.get("NUSQLITE3_PATH")
    if nusqlite_path:
        file_path = Path(nusqlite_path)
        if not file_path.is_file():
            raise VerificationError("NUSQLITE3_PATH does not exist or is not a file")
        scoped["NUSQLITE3_PATH"] = str(file_path.resolve())

    ffmpeg_env = source.get("FFMPEG_PATH")
    if ffmpeg_env:
        scoped["FFMPEG_PATH"] = str(validate_executable(ffmpeg_env, "FFMPEG_PATH"))

    ffprobe_env = source.get("FFPROBE_PATH")
    if ffprobe_env:
        scoped["FFPROBE_PATH"] = str(validate_executable(ffprobe_env, "FFPROBE_PATH"))

    return scoped


def build_node_env(
    home_dir: Path,
    port: int,
    config_dir: Path,
    metadata_dir: Path,
    environ: dict[str, str] | os._Environ[str] | None = None,
    ffmpeg_path: Path | None = None,
    ffprobe_path: Path | None = None,
) -> dict[str, str]:
    source = os.environ if environ is None else environ
    sanitized_path = source.get("PATH", "/usr/local/bin:/usr/bin:/bin")
    env = {
        "PATH": sanitized_path,
        "HOME": str(home_dir),
        "TMPDIR": str(home_dir),
        "HOST": "127.0.0.1",
        "PORT": str(port),
        "CONFIG_PATH": str(config_dir),
        "METADATA_PATH": str(metadata_dir),
        "NODE_ENV": "production",
        "SOURCE": "docker",
    }
    env.update(validate_server_env(source))

    if ffmpeg_path is not None:
        env["FFMPEG_PATH"] = str(validate_executable(str(ffmpeg_path), "FFMPEG_PATH"))
    elif "FFMPEG_PATH" not in env:
        resolved_ffmpeg = resolve_executable_in_path("ffmpeg", sanitized_path)
        if resolved_ffmpeg is not None:
            env["FFMPEG_PATH"] = str(resolved_ffmpeg)

    if ffprobe_path is not None:
        env["FFPROBE_PATH"] = str(validate_executable(str(ffprobe_path), "FFPROBE_PATH"))
    elif "FFPROBE_PATH" not in env:
        candidate_ffprobe = (
            Path(env["FFMPEG_PATH"]).parent / "ffprobe" if "FFMPEG_PATH" in env else None
        )
        if (
            candidate_ffprobe is not None
            and candidate_ffprobe.is_file()
            and os.access(candidate_ffprobe, os.X_OK)
        ):
            env["FFPROBE_PATH"] = str(candidate_ffprobe.resolve())
        else:
            resolved_ffprobe = resolve_executable_in_path("ffprobe", sanitized_path)
            if resolved_ffprobe is not None:
                env["FFPROBE_PATH"] = str(resolved_ffprobe)

    return env


def allocate_loopback_port() -> int:
    for _ in range(16):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.bind(("127.0.0.1", 0))
            port = int(sock.getsockname()[1])
        if port > 1024 and not is_port_listening(port):
            return port
    raise VerificationError("failed to allocate unused loopback port > 1024")


def is_port_listening(port: int) -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.settimeout(0.25)
        return sock.connect_ex(("127.0.0.1", port)) == 0


def http_json(
    port: int,
    method: str,
    path: str,
    body: dict[str, Any] | None = None,
    token: str | None = None,
    allow_plain_ok: bool = False,
) -> tuple[int, Any]:
    headers: dict[str, str] = {"Accept": "application/json"}
    encoded_body: bytes | None = None
    if body is not None:
        encoded_body = json.dumps(body).encode("utf-8")
        headers["Content-Type"] = "application/json"
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"

    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=HTTP_TIMEOUT_SECS)
    try:
        conn.request(method, path, body=encoded_body, headers=headers)
        resp = conn.getresponse()
        raw = resp.read(2 * 1024 * 1024)
        if 300 <= resp.status < 400:
            raise VerificationError(
                f"unexpected HTTP redirect {resp.status} on {method} {path}"
            )
        if not raw:
            return resp.status, None
        if allow_plain_ok and resp.status == 200 and raw == b"OK":
            return resp.status, None
        try:
            parsed = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise VerificationError(
                f"invalid JSON response (HTTP {resp.status}) on {method} {path}"
            ) from exc
        return resp.status, parsed
    except VerificationError:
        raise
    except (OSError, http.client.HTTPException) as exc:
        raise VerificationError(
            f"HTTP transport error ({type(exc).__name__}) on {method} {path}"
        ) from exc
    finally:
        conn.close()


def generate_synthetic_audiobook(ffmpeg_path: Path, library_dir: Path, work_dir: Path) -> Path:
    book_dir = library_dir / "Synthetic Test Author" / "Synthetic Test Book"
    book_dir.mkdir(parents=True, exist_ok=True)
    audio_path = book_dir / "Synthetic Test Book.m4b"
    chapters_path = work_dir / "chapters.ffmetadata"

    chapters_content = (
        ";FFMETADATA1\n"
        "[CHAPTER]\n"
        "TIMEBASE=1/1000\n"
        "START=0\n"
        "END=5000\n"
        "title=Chapter 1\n"
        "\n"
        "[CHAPTER]\n"
        "TIMEBASE=1/1000\n"
        "START=5000\n"
        "END=10000\n"
        "title=Chapter 2\n"
    )
    chapters_path.write_text(chapters_content, encoding="utf-8")

    cmd = [
        str(ffmpeg_path),
        "-y",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=44100:duration=10",
        "-i",
        str(chapters_path),
        "-map",
        "0:a",
        "-map_metadata",
        "1",
        "-map_chapters",
        "1",
        "-c:a",
        "aac",
        "-b:a",
        "64k",
        "-ar",
        "44100",
        "-ac",
        "1",
        "-metadata",
        "title=Synthetic Test Book",
        "-metadata",
        "artist=Synthetic Test Author",
        "-metadata",
        "album=Synthetic Test Book",
        "-f",
        "mp4",
        str(audio_path),
    ]
    try:
        proc = subprocess.run(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            timeout=FFMPEG_TIMEOUT_SECS,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise VerificationError("ffmpeg timed out generating synthetic audiobook") from exc

    if proc.returncode != 0 or not audio_path.is_file() or audio_path.stat().st_size == 0:
        raise VerificationError(
            f"ffmpeg failed generating synthetic audiobook (exit {proc.returncode})"
        )
    return audio_path


class AbsServerProcess:
    """Manages an isolated Audiobookshelf Node.js child process."""

    def __init__(
        self,
        node_path: Path,
        entrypoint_path: Path,
        port: int,
        home_dir: Path,
        config_dir: Path,
        metadata_dir: Path,
        log_path: Path,
        app_root: Path | None = None,
        ffmpeg_path: Path | None = None,
        ffprobe_path: Path | None = None,
    ) -> None:
        self.node_path = node_path
        self.entrypoint_path = entrypoint_path
        self.app_root = app_root if app_root is not None else resolve_app_root(entrypoint_path)
        self.port = port
        self.home_dir = home_dir
        self.config_dir = config_dir
        self.metadata_dir = metadata_dir
        self.log_path = log_path
        self.ffmpeg_path = ffmpeg_path
        self.ffprobe_path = ffprobe_path
        self.proc: subprocess.Popen[bytes] | None = None
        self._log_file = None

    def start(self, expect_initialized: bool) -> None:
        if self.proc is not None:
            raise VerificationError("server process already started")
        if is_port_listening(self.port):
            raise VerificationError("loopback port already occupied before server start")

        env = build_node_env(
            home_dir=self.home_dir,
            port=self.port,
            config_dir=self.config_dir,
            metadata_dir=self.metadata_dir,
            ffmpeg_path=self.ffmpeg_path,
            ffprobe_path=self.ffprobe_path,
        )

        self._log_file = open(self.log_path, "ab")
        self.proc = subprocess.Popen(
            [str(self.node_path), str(self.entrypoint_path)],
            cwd=str(self.app_root),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=self._log_file,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )

        deadline = time.monotonic() + STARTUP_TIMEOUT_SECS
        while time.monotonic() < deadline:
            rc = self.proc.poll()
            if rc is not None:
                raise VerificationError(
                    f"Audiobookshelf process exited prematurely during startup (exit {rc})"
                )
            try:
                status, payload = http_json(self.port, "GET", "/status")
            except VerificationError:
                time.sleep(POLL_INTERVAL_SECS)
                continue

            if status == 200 and isinstance(payload, dict):
                self._verify_pinned_status(payload, expect_initialized)
                return
            time.sleep(POLL_INTERVAL_SECS)

        raise VerificationError("Audiobookshelf server failed to become ready within timeout")

    def _verify_pinned_status(self, payload: dict[str, Any], expect_initialized: bool) -> None:
        if self.proc is None or self.proc.poll() is not None:
            raise VerificationError("Audiobookshelf child process is not alive")

        app_name = payload.get("app")
        if isinstance(app_name, str) and app_name.lower() != "audiobookshelf":
            raise VerificationError("unexpected server app identity on loopback port")

        cfg_path = payload.get("ConfigPath")
        if isinstance(cfg_path, str) and os.path.realpath(cfg_path) != os.path.realpath(
            self.config_dir
        ):
            raise VerificationError(
                "loopback server ConfigPath does not match isolated fixture directory"
            )

        is_init = payload.get("isInit")
        if not isinstance(is_init, bool):
            raise VerificationError("server /status missing boolean isInit")
        if is_init != expect_initialized:
            raise VerificationError(
                f"unexpected server isInit={is_init} (expected {expect_initialized})"
            )

    def stop(self) -> None:
        if self.proc is None:
            return
        try:
            if self.proc.poll() is None:
                try:
                    os.killpg(self.proc.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                deadline = time.monotonic() + SHUTDOWN_TIMEOUT_SECS
                while time.monotonic() < deadline:
                    if self.proc.poll() is not None:
                        break
                    time.sleep(0.1)
                if self.proc.poll() is None:
                    try:
                        os.killpg(self.proc.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    self.proc.wait(timeout=5.0)
        finally:
            self.proc = None
            if self._log_file is not None:
                self._log_file.close()
                self._log_file = None


def initialize_and_login(port: int, username: str, password: str) -> str:
    status, _ = http_json(
        port,
        "POST",
        "/init",
        body={"newRoot": {"username": username, "password": password}},
        allow_plain_ok=True,
    )
    if status not in (200, 201, 204):
        raise VerificationError(f"Audiobookshelf /init failed with HTTP {status}")

    status, login_payload = http_json(
        port,
        "POST",
        "/login",
        body={"username": username, "password": password},
    )
    if status != 200 or not isinstance(login_payload, dict):
        raise VerificationError(f"Audiobookshelf /login failed with HTTP {status}")

    user_obj = login_payload.get("user")
    if not isinstance(user_obj, dict):
        raise VerificationError("Audiobookshelf /login response missing user object")

    token = user_obj.get("accessToken") or user_obj.get("token")
    if not isinstance(token, str) or not token.strip():
        raise VerificationError("Audiobookshelf /login response missing bearer token")
    return token


def create_and_scan_library(port: int, token: str, library_dir: Path) -> tuple[str, str]:
    status, lib_payload = http_json(
        port,
        "POST",
        "/api/libraries",
        body={
            "name": "Synthetic Audio Library",
            "folders": [{"fullPath": str(library_dir)}],
            "icon": "audiobookshelf",
            "mediaType": "book",
            "provider": "audible",
            "settings": {
                "coverAspectRatio": 1,
                "disableWatcher": True,
                "skipMatchingMediaWithAsin": False,
                "skipMatchingMediaWithIsbn": False,
            },
        },
        token=token,
    )
    if status not in (200, 201) or not isinstance(lib_payload, dict):
        raise VerificationError(f"POST /api/libraries failed with HTTP {status}")

    library_id = lib_payload.get("id")
    if not isinstance(library_id, str) or not library_id.strip():
        nested = lib_payload.get("library")
        if isinstance(nested, dict):
            library_id = nested.get("id")
    if not isinstance(library_id, str) or not library_id.strip():
        raise VerificationError("POST /api/libraries response missing library id")

    status, _ = http_json(
        port,
        "POST",
        f"/api/libraries/{library_id}/scan",
        token=token,
        allow_plain_ok=True,
    )
    if status not in (200, 202, 204):
        raise VerificationError(f"POST /api/libraries/{{id}}/scan failed with HTTP {status}")

    deadline = time.monotonic() + SCAN_TIMEOUT_SECS
    while time.monotonic() < deadline:
        status, items_payload = http_json(
            port, "GET", f"/api/libraries/{library_id}/items", token=token
        )
        if status == 200 and isinstance(items_payload, dict):
            results = items_payload.get("results")
            if isinstance(results, list):
                if len(results) > 1:
                    raise VerificationError(
                        f"expected 1 scanned item, found {len(results)}"
                    )
                if len(results) == 1:
                    item_id = results[0].get("id") if isinstance(results[0], dict) else None
                    if isinstance(item_id, str) and item_id.strip():
                        return library_id, item_id
        time.sleep(POLL_INTERVAL_SECS)

    raise VerificationError("timed out waiting for single scanned audiobook item")


def verify_item_and_chapters(
    port: int, token: str, library_id: str, item_id: str
) -> tuple[float, int, tuple[float, float]]:
    status, item_payload = http_json(
        port, "GET", f"/api/items/{item_id}?expanded=1", token=token
    )
    if status != 200 or not isinstance(item_payload, dict):
        raise VerificationError(f"GET /api/items/{{id}} failed with HTTP {status}")

    if item_payload.get("id") != item_id or item_payload.get("libraryId") != library_id:
        raise VerificationError("item metadata id/libraryId mismatch")

    media = item_payload.get("media")
    if not isinstance(media, dict):
        raise VerificationError("item metadata missing media object")

    duration = media.get("duration")
    if not isinstance(duration, (int, float)) or duration <= 0:
        raise VerificationError("item metadata missing positive media duration")
    duration_sec = float(duration)
    duration_ms = int(round(duration_sec * 1000.0))

    chapters = media.get("chapters")
    if not isinstance(chapters, list) or len(chapters) != 2:
        count = len(chapters) if isinstance(chapters, list) else 0
        raise VerificationError(f"expected 2 chapters, found {count}")

    ch1, ch2 = chapters[0], chapters[1]
    if not isinstance(ch1, dict) or not isinstance(ch2, dict):
        raise VerificationError("invalid chapter record structure")

    ch1_start = ch1.get("start")
    ch2_start = ch2.get("start")
    ch2_end = ch2.get("end")
    if (
        not isinstance(ch1_start, (int, float))
        or not isinstance(ch2_start, (int, float))
        or not isinstance(ch2_end, (int, float))
        or ch2_start <= ch1_start
        or ch2_end <= ch2_start
    ):
        raise VerificationError("chapter boundaries are invalid or non-monotonic")

    return duration_sec, duration_ms, (float(ch2_start), float(ch2_end))


def set_and_verify_chapter2_progress(
    port: int,
    token: str,
    item_id: str,
    duration_sec: float,
    duration_ms: int,
    ch2_bounds: tuple[float, float],
) -> int:
    ch2_start, ch2_end = ch2_bounds
    target_time_sec = round((ch2_start + ch2_end) / 2.0, 3)
    if not (ch2_start < target_time_sec < ch2_end and target_time_sec < duration_sec):
        raise VerificationError("computed chapter 2 offset out of bounds")

    status, _ = http_json(
        port,
        "PATCH",
        f"/api/me/progress/{item_id}",
        body={
            "duration": duration_sec,
            "currentTime": target_time_sec,
            "progress": target_time_sec / duration_sec,
            "isFinished": False,
        },
        token=token,
        allow_plain_ok=True,
    )
    if status not in (200, 201, 204):
        raise VerificationError(f"PATCH /api/me/progress/{{id}} failed with HTTP {status}")

    return verify_progress_readback(
        port=port,
        token=token,
        item_id=item_id,
        expected_duration_ms=duration_ms,
        ch2_bounds=ch2_bounds,
        expected_progress_ms=None,
    )


def verify_progress_readback(
    port: int,
    token: str,
    item_id: str,
    expected_duration_ms: int,
    ch2_bounds: tuple[float, float],
    expected_progress_ms: int | None,
) -> int:
    status, prog_payload = http_json(
        port, "GET", f"/api/me/progress/{item_id}", token=token
    )
    if status != 200 or not isinstance(prog_payload, dict):
        raise VerificationError(f"GET /api/me/progress/{{id}} failed with HTTP {status}")

    if prog_payload.get("libraryItemId") != item_id:
        raise VerificationError("progress readback libraryItemId mismatch")

    prog_duration = prog_payload.get("duration")
    current_time = prog_payload.get("currentTime")
    is_finished = prog_payload.get("isFinished")
    if (
        not isinstance(prog_duration, (int, float))
        or not isinstance(current_time, (int, float))
        or not isinstance(is_finished, bool)
    ):
        raise VerificationError("progress readback missing expected numeric/bool fields")

    if int(round(float(prog_duration) * 1000.0)) != expected_duration_ms:
        raise VerificationError("progress readback duration_ms mismatch")
    if is_finished:
        raise VerificationError("progress readback unexpectedly marked finished")

    ch2_start, ch2_end = ch2_bounds
    if not (ch2_start <= float(current_time) < ch2_end):
        raise VerificationError("progress readback offset is not within chapter 2")

    progress_ms = int(round(float(current_time) * 1000.0))
    if progress_ms <= 0 or progress_ms >= expected_duration_ms:
        raise VerificationError("progress readback progress_ms is not intermediate")

    if expected_progress_ms is not None and progress_ms != expected_progress_ms:
        raise VerificationError("progress readback progress_ms changed across restart")

    return progress_ms


def verify_single_remote_item_after_restart(
    port: int,
    token: str,
    library_id: str,
    item_id: str,
    expected_duration_ms: int,
    expected_progress_ms: int,
) -> None:
    status, items_payload = http_json(
        port, "GET", f"/api/libraries/{library_id}/items", token=token
    )
    if status != 200 or not isinstance(items_payload, dict):
        raise VerificationError(
            f"GET /api/libraries/{{id}}/items after restart failed with HTTP {status}"
        )

    results = items_payload.get("results")
    if not isinstance(results, list) or len(results) != 1:
        count = len(results) if isinstance(results, list) else -1
        raise VerificationError(f"expected 1 remote item after restart, found {count}")
    if not isinstance(results[0], dict) or results[0].get("id") != item_id:
        raise VerificationError("remote item id mismatch after restart")

    _, duration_ms, ch2_bounds = verify_item_and_chapters(port, token, library_id, item_id)
    if duration_ms != expected_duration_ms:
        raise VerificationError("item duration_ms changed after restart")

    verify_progress_readback(
        port=port,
        token=token,
        item_id=item_id,
        expected_duration_ms=expected_duration_ms,
        ch2_bounds=ch2_bounds,
        expected_progress_ms=expected_progress_ms,
    )


def run_libtest(
    test_bin: Path,
    home_dir: Path,
    port: int,
    library_id: str,
    item_id: str,
    duration_ms: int,
    progress_ms: int,
    token: str,
) -> None:
    case_payload = {
        "product": "audiobookshelf",
        "port": port,
        "library": library_id,
        "item": item_id,
        "kind": "audiobook",
        "duration_ms": duration_ms,
        "progress_ms": progress_ms,
    }

    child_env = {
        "PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
        "HOME": str(home_dir),
        "TMPDIR": str(home_dir),
        "MONARR_TEST_READER_CASE": json.dumps(case_payload, separators=(",", ":")),
        "MONARR_TEST_READER_KEY": token,
    }

    cmd = [
        str(test_bin),
        "--ignored",
        "--exact",
        EXACT_LIBTEST_NAME,
        "--nocapture",
        "--test-threads=1",
    ]
    try:
        proc = subprocess.run(
            cmd,
            env=child_env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=LIBTEST_TIMEOUT_SECS,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        raise VerificationError("libtest executable timed out") from exc

    output = proc.stdout.decode("utf-8", errors="replace") if proc.stdout else ""
    has_exact_name = EXACT_LIBTEST_NAME in output
    has_one_passed = bool(re.search(r"\b1 passed\b", output))
    if proc.returncode != 0 or not has_exact_name or not has_one_passed:
        raise VerificationError(
            f"libtest verification failed (exit={proc.returncode}, "
            f"exact_name={has_exact_name}, one_passed={has_one_passed})"
        )


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify Monarr Audiobookshelf reader_http against local Audiobookshelf v2.39.0."
    )
    parser.add_argument("--test-bin", help="Path to Cargo libtest executable")
    parser.add_argument("--node", help="Path to node binary")
    parser.add_argument("--entrypoint", help="Path to Audiobookshelf node entrypoint")
    parser.add_argument("--ffmpeg", help="Path to ffmpeg binary")
    parser.add_argument(
        "--ffprobe",
        help="Path to ffprobe binary (defaults to sibling of --ffmpeg or PATH)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run internal unit regression tests for environment and path handling",
    )
    args = parser.parse_args(argv)
    if not args.self_test:
        missing = [
            flag
            for flag, attr in (
                ("--test-bin", "test_bin"),
                ("--node", "node"),
                ("--entrypoint", "entrypoint"),
                ("--ffmpeg", "ffmpeg"),
            )
            if not getattr(args, attr)
        ]
        if missing:
            parser.error(f"the following arguments are required: {', '.join(missing)}")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(VerifyAudiobookshelfEnvTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    test_bin = validate_executable(args.test_bin, "--test-bin")
    node_path = validate_executable(args.node, "--node")
    entrypoint_path = validate_regular_file(args.entrypoint, "--entrypoint")
    app_root = resolve_app_root(entrypoint_path)
    ffmpeg_path = validate_executable(args.ffmpeg, "--ffmpeg")
    if args.ffprobe:
        ffprobe_path = validate_executable(args.ffprobe, "--ffprobe")
    else:
        sibling_ffprobe = ffmpeg_path.parent / "ffprobe"
        if sibling_ffprobe.is_file() and os.access(sibling_ffprobe, os.X_OK):
            ffprobe_path = sibling_ffprobe.resolve()
        else:
            resolved_ffprobe = resolve_executable_in_path(
                "ffprobe", os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin")
            )
            if resolved_ffprobe is None:
                raise VerificationError("ffprobe executable not found in ffmpeg directory or PATH")
            ffprobe_path = resolved_ffprobe
    validate_server_env()

    port = allocate_loopback_port()
    username = f"abs_ephem_{secrets.token_hex(4)}"
    password = secrets.token_hex(16)

    with tempfile.TemporaryDirectory(prefix="monarr-abs-verify-") as tmp_root:
        root = Path(tmp_root)
        home_dir = root / "home"
        config_dir = root / "config"
        metadata_dir = root / "metadata"
        library_dir = root / "library"
        work_dir = root / "work"
        test_home = root / "test-home"
        log_path = root / "abs.log"

        for d in (home_dir, config_dir, metadata_dir, library_dir, work_dir, test_home):
            d.mkdir(parents=True, exist_ok=True)

        log("generating synthetic two-chapter audiobook via ffmpeg")
        generate_synthetic_audiobook(ffmpeg_path, library_dir, work_dir)

        server = AbsServerProcess(
            node_path=node_path,
            entrypoint_path=entrypoint_path,
            app_root=app_root,
            port=port,
            home_dir=home_dir,
            config_dir=config_dir,
            metadata_dir=metadata_dir,
            log_path=log_path,
            ffmpeg_path=ffmpeg_path,
            ffprobe_path=ffprobe_path,
        )
        try:
            log("starting isolated Audiobookshelf server (initial boot)")
            server.start(expect_initialized=False)

            token = initialize_and_login(port, username, password)
            library_id, item_id = create_and_scan_library(port, token, library_dir)
            duration_sec, duration_ms, ch2_bounds = verify_item_and_chapters(
                port, token, library_id, item_id
            )
            progress_ms = set_and_verify_chapter2_progress(
                port, token, item_id, duration_sec, duration_ms, ch2_bounds
            )
            log(
                f"confirmed 2 chapters, duration_ms={duration_ms}, chapter2 progress_ms={progress_ms}"
            )

            log(f"running libtest {EXACT_LIBTEST_NAME}")
            run_libtest(
                test_bin=test_bin,
                home_dir=test_home,
                port=port,
                library_id=library_id,
                item_id=item_id,
                duration_ms=duration_ms,
                progress_ms=progress_ms,
                token=token,
            )
            log("libtest passed (1 passed)")

            log("restarting Audiobookshelf server with persisted isolated data")
            server.stop()
            server.start(expect_initialized=True)

            verify_single_remote_item_after_restart(
                port=port,
                token=token,
                library_id=library_id,
                item_id=item_id,
                expected_duration_ms=duration_ms,
                expected_progress_ms=progress_ms,
            )
            log("post-restart readback verified: 1 item, 2 chapters, exact duration and offset")
        finally:
            server.stop()

    return 0


class VerifyAudiobookshelfEnvTests(unittest.TestCase):
    """Focused regressions for scoped Node env, server env validation, and app root cwd."""

    def test_build_node_env_retains_scoped_vars_and_drops_ambient_auth(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            root = Path(tmp_dir)
            nusqlite_dir = root / "nusqlite3"
            nusqlite_dir.mkdir()
            nusqlite_file = nusqlite_dir / "nusqlite3.node"
            nusqlite_file.write_bytes(b"")

            ambient = {
                "PATH": "/work/usr/local/bin:/work/usr/bin:/usr/bin:/bin",
                "LD_LIBRARY_PATH": "/work/usr/lib/pulseaudio:/work/usr/local/lib:/work/usr/lib",
                "NUSQLITE3_DIR": str(nusqlite_dir),
                "NUSQLITE3_PATH": str(nusqlite_file),
                "AWS_SECRET_ACCESS_KEY": "ambient-secret",
                "GITHUB_TOKEN": "ambient-token",
                "MONARR_TEST_READER_KEY": "ambient-reader-key",
            }
            env = build_node_env(
                home_dir=root / "home",
                port=13378,
                config_dir=root / "config",
                metadata_dir=root / "metadata",
                environ=ambient,
            )
            self.assertEqual(env["PATH"], ambient["PATH"])
            self.assertEqual(env["LD_LIBRARY_PATH"], ambient["LD_LIBRARY_PATH"])
            self.assertEqual(env["NUSQLITE3_DIR"], str(nusqlite_dir.resolve()))
            self.assertEqual(env["NUSQLITE3_PATH"], str(nusqlite_file.resolve()))
            self.assertEqual(env["NODE_ENV"], "production")
            self.assertEqual(env["SOURCE"], "docker")
            self.assertNotIn("SKIP_BINARIES_CHECK", env)
            self.assertNotIn("AWS_SECRET_ACCESS_KEY", env)
            self.assertNotIn("GITHUB_TOKEN", env)
            self.assertNotIn("MONARR_TEST_READER_KEY", env)

    def test_resolve_app_root_from_dist_server_entrypoint(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            app_root = Path(tmp_dir) / "work" / "app"
            entrypoint = app_root / "dist-server" / "index.js"
            entrypoint.parent.mkdir(parents=True)
            entrypoint.write_text("", encoding="utf-8")

            self.assertEqual(resolve_app_root(entrypoint.resolve()), app_root.resolve())

    def test_validate_server_env_rejects_missing_nusqlite_paths(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            missing_dir = str(Path(tmp_dir) / "missing-dir")
            with self.assertRaises(VerificationError):
                validate_server_env({"NUSQLITE3_DIR": missing_dir})

            missing_file = str(Path(tmp_dir) / "missing.node")
            with self.assertRaises(VerificationError):
                validate_server_env({"NUSQLITE3_PATH": missing_file})

    def test_abs_server_process_uses_app_root_cwd_and_scoped_env(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            root = Path(tmp_dir)
            app_root = root / "work" / "app"
            entrypoint = app_root / "dist-server" / "index.js"
            entrypoint.parent.mkdir(parents=True)
            entrypoint.write_text("", encoding="utf-8")
            nusqlite_dir = root / "nusqlite3"
            nusqlite_dir.mkdir()
            nusqlite_file = nusqlite_dir / "nusqlite3.node"
            nusqlite_file.write_bytes(b"")

            config_dir = root / "config"
            config_dir.mkdir()
            fake_proc = mock.Mock()
            fake_proc.poll.return_value = None
            fake_proc.pid = 99999

            environ = {
                "PATH": "/work/usr/local/bin:/work/usr/bin:/usr/bin:/bin",
                "LD_LIBRARY_PATH": "/work/usr/lib/pulseaudio:/work/usr/local/lib:/work/usr/lib",
                "NUSQLITE3_DIR": str(nusqlite_dir),
                "NUSQLITE3_PATH": str(nusqlite_file),
                "GITHUB_TOKEN": "ambient-token",
            }
            server = AbsServerProcess(
                node_path=Path("/work/usr/local/bin/node"),
                entrypoint_path=entrypoint.resolve(),
                port=13378,
                home_dir=root / "home",
                config_dir=config_dir,
                metadata_dir=root / "metadata",
                log_path=root / "abs.log",
            )
            with (
                mock.patch.dict(os.environ, environ, clear=True),
                mock.patch(__name__ + ".is_port_listening", return_value=False),
                mock.patch(__name__ + ".subprocess.Popen", return_value=fake_proc) as popen_mock,
                mock.patch(
                    __name__ + ".http_json",
                    return_value=(
                        200,
                        {
                            "app": "audiobookshelf",
                            "ConfigPath": str(config_dir),
                            "isInit": False,
                        },
                    ),
                ),
            ):
                server.start(expect_initialized=False)
                server.proc = None
                if server._log_file is not None:
                    server._log_file.close()
                    server._log_file = None

            popen_mock.assert_called_once()
            kwargs = popen_mock.call_args.kwargs
            self.assertEqual(kwargs["cwd"], str(app_root.resolve()))
            self.assertEqual(kwargs["env"]["LD_LIBRARY_PATH"], environ["LD_LIBRARY_PATH"])
            self.assertEqual(kwargs["env"]["NUSQLITE3_DIR"], str(nusqlite_dir.resolve()))
            self.assertEqual(kwargs["env"]["NUSQLITE3_PATH"], str(nusqlite_file.resolve()))
            self.assertEqual(kwargs["env"]["NODE_ENV"], "production")
            self.assertEqual(kwargs["env"]["SOURCE"], "docker")
            self.assertNotIn("SKIP_BINARIES_CHECK", kwargs["env"])
            self.assertNotIn("GITHUB_TOKEN", kwargs["env"])

    def test_build_node_env_sets_docker_source_and_resolves_ffmpeg_ffprobe(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            root = Path(tmp_dir)
            bin_dir = root / "work" / "usr" / "bin"
            bin_dir.mkdir(parents=True)
            ffmpeg_bin = bin_dir / "ffmpeg"
            ffprobe_bin = bin_dir / "ffprobe"
            ffmpeg_bin.write_text("#!/bin/sh\n", encoding="utf-8")
            ffprobe_bin.write_text("#!/bin/sh\n", encoding="utf-8")
            ffmpeg_bin.chmod(0o755)
            ffprobe_bin.chmod(0o755)

            nusqlite_dir = root / "nusqlite3"
            nusqlite_dir.mkdir()
            nusqlite_file = nusqlite_dir / "nusqlite3.node"
            nusqlite_file.write_bytes(b"")

            ambient = {
                "PATH": f"{bin_dir}:/usr/bin:/bin",
                "LD_LIBRARY_PATH": "/work/usr/lib/pulseaudio:/work/usr/local/lib:/work/usr/lib",
                "NUSQLITE3_PATH": str(nusqlite_file),
                "SOURCE": "debian",
                "SKIP_BINARIES_CHECK": "1",
            }
            env = build_node_env(
                home_dir=root / "home",
                port=13378,
                config_dir=root / "config",
                metadata_dir=root / "metadata",
                environ=ambient,
            )
            self.assertEqual(env["NODE_ENV"], "production")
            self.assertEqual(env["SOURCE"], "docker")
            self.assertEqual(env["FFMPEG_PATH"], str(ffmpeg_bin.resolve()))
            self.assertEqual(env["FFPROBE_PATH"], str(ffprobe_bin.resolve()))
            self.assertEqual(env["NUSQLITE3_PATH"], str(nusqlite_file.resolve()))
            self.assertEqual(env["LD_LIBRARY_PATH"], ambient["LD_LIBRARY_PATH"])
            self.assertNotIn("SKIP_BINARIES_CHECK", env)

            explicit_dir = root / "explicit"
            explicit_dir.mkdir()
            explicit_ffmpeg = explicit_dir / "ffmpeg"
            explicit_ffprobe = explicit_dir / "ffprobe"
            explicit_ffmpeg.write_text("#!/bin/sh\n", encoding="utf-8")
            explicit_ffprobe.write_text("#!/bin/sh\n", encoding="utf-8")
            explicit_ffmpeg.chmod(0o755)
            explicit_ffprobe.chmod(0o755)

            explicit_env = build_node_env(
                home_dir=root / "home",
                port=13378,
                config_dir=root / "config",
                metadata_dir=root / "metadata",
                environ={"PATH": "/usr/bin:/bin"},
                ffmpeg_path=explicit_ffmpeg,
                ffprobe_path=explicit_ffprobe,
            )
            self.assertEqual(explicit_env["SOURCE"], "docker")
            self.assertEqual(explicit_env["FFMPEG_PATH"], str(explicit_ffmpeg.resolve()))
            self.assertEqual(explicit_env["FFPROBE_PATH"], str(explicit_ffprobe.resolve()))

    def test_validate_server_env_rejects_invalid_ffmpeg_ffprobe_paths(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            root = Path(tmp_dir)
            missing_ffmpeg = str(root / "missing-ffmpeg")
            with self.assertRaises(VerificationError):
                validate_server_env({"FFMPEG_PATH": missing_ffmpeg})

            non_exec_ffprobe = root / "ffprobe"
            non_exec_ffprobe.write_bytes(b"")
            non_exec_ffprobe.chmod(0o644)
            with self.assertRaises(VerificationError):
                validate_server_env({"FFPROBE_PATH": str(non_exec_ffprobe)})

    def test_http_json_plain_ok_only_accepted_when_explicitly_enabled(self) -> None:
        def make_conn(status: int, payload: bytes) -> mock.Mock:
            resp = mock.Mock()
            resp.status = status
            resp.read.return_value = payload
            conn = mock.Mock()
            conn.getresponse.return_value = resp
            return conn

        with mock.patch(
            __name__ + ".http.client.HTTPConnection",
            side_effect=[
                make_conn(200, b"OK"),
                make_conn(200, b"OK"),
                make_conn(201, b"OK"),
                make_conn(500, b"OK"),
                make_conn(200, b"ok"),
                make_conn(200, b"OK\n"),
                make_conn(200, b'{"ok":true}'),
            ],
        ):
            with self.assertRaises(VerificationError):
                http_json(13378, "POST", "/init", body={"a": 1})

            self.assertEqual(
                http_json(13378, "POST", "/init", body={"a": 1}, allow_plain_ok=True),
                (200, None),
            )

            for bad_case in range(4):
                with self.assertRaises(VerificationError, msg=f"case {bad_case}"):
                    http_json(13378, "POST", "/init", allow_plain_ok=True)

            self.assertEqual(
                http_json(13378, "POST", "/init", allow_plain_ok=True),
                (200, {"ok": True}),
            )

    def test_ack_operations_and_expanded_item_detail_paths(self) -> None:
        with mock.patch(
            __name__ + ".http_json",
            side_effect=[
                (200, None),
                (200, {"user": {"accessToken": "tok"}}),
            ],
        ) as http_mock:
            token = initialize_and_login(13378, "user", "pass")
            self.assertEqual(token, "tok")
            self.assertEqual(
                http_mock.call_args_list,
                [
                    mock.call(
                        13378,
                        "POST",
                        "/init",
                        body={"newRoot": {"username": "user", "password": "pass"}},
                        allow_plain_ok=True,
                    ),
                    mock.call(
                        13378,
                        "POST",
                        "/login",
                        body={"username": "user", "password": "pass"},
                    ),
                ],
            )

        with mock.patch(
            __name__ + ".http_json",
            side_effect=[
                (200, {"id": "lib-1"}),
                (200, None),
                (200, {"results": [{"id": "item-1"}]}),
            ],
        ) as http_mock:
            lib_id, item_id = create_and_scan_library(13378, "tok", Path("/tmp/lib"))
            self.assertEqual((lib_id, item_id), ("lib-1", "item-1"))
            self.assertEqual(len(http_mock.call_args_list), 3)
            self.assertNotIn("allow_plain_ok", http_mock.call_args_list[0].kwargs)
            self.assertEqual(
                http_mock.call_args_list[1],
                mock.call(
                    13378,
                    "POST",
                    "/api/libraries/lib-1/scan",
                    token="tok",
                    allow_plain_ok=True,
                ),
            )
            self.assertEqual(
                http_mock.call_args_list[2],
                mock.call(13378, "GET", "/api/libraries/lib-1/items", token="tok"),
            )

        with mock.patch(
            __name__ + ".http_json",
            return_value=(
                200,
                {
                    "id": "item-1",
                    "libraryId": "lib-1",
                    "media": {
                        "duration": 10.0,
                        "chapters": [
                            {"start": 0.0, "end": 5.0},
                            {"start": 5.0, "end": 10.0},
                        ],
                    },
                },
            ),
        ) as http_mock:
            duration_sec, duration_ms, ch2_bounds = verify_item_and_chapters(
                13378, "tok", "lib-1", "item-1"
            )
            self.assertEqual((duration_sec, duration_ms, ch2_bounds), (10.0, 10000, (5.0, 10.0)))
            http_mock.assert_called_once_with(
                13378, "GET", "/api/items/item-1?expanded=1", token="tok"
            )

        with mock.patch(
            __name__ + ".http_json",
            side_effect=[
                (200, None),
                (
                    200,
                    {
                        "libraryItemId": "item-1",
                        "duration": 10.0,
                        "currentTime": 7.5,
                        "isFinished": False,
                    },
                ),
            ],
        ) as http_mock:
            progress_ms = set_and_verify_chapter2_progress(
                13378, "tok", "item-1", 10.0, 10000, (5.0, 10.0)
            )
            self.assertEqual(progress_ms, 7500)
            self.assertEqual(len(http_mock.call_args_list), 2)
            self.assertTrue(http_mock.call_args_list[0].kwargs.get("allow_plain_ok"))
            self.assertEqual(
                http_mock.call_args_list[1],
                mock.call(13378, "GET", "/api/me/progress/item-1", token="tok"),
            )

    def test_http_json_rejects_redirects_and_redacts_bearer_token(self) -> None:
        secret_tok = "abs-secret-token-redaction-check"
        fake_resp = mock.MagicMock(status=302)
        fake_resp.read.return_value = b""
        fake_conn = mock.MagicMock()
        fake_conn.getresponse.return_value = fake_resp

        with mock.patch("http.client.HTTPConnection", return_value=fake_conn) as conn_cls:
            with self.assertRaises(VerificationError) as ctx:
                http_json(13378, "GET", "/api/items/item-1?expanded=1", token=secret_tok)
            conn_cls.assert_called_once_with("127.0.0.1", 13378, timeout=HTTP_TIMEOUT_SECS)
            self.assertNotIn(secret_tok, str(ctx.exception))
            self.assertIn("redirect 302", str(ctx.exception))

        # Invalid JSON response also never echoes bearer token or raw payload body.
        bad_resp = mock.MagicMock(status=500)
        bad_resp.read.return_value = f"leak {secret_tok}".encode("utf-8")
        bad_conn = mock.MagicMock()
        bad_conn.getresponse.return_value = bad_resp
        with mock.patch("http.client.HTTPConnection", return_value=bad_conn):
            with self.assertRaises(VerificationError) as ctx:
                http_json(13378, "GET", "/api/me/progress/item-1", token=secret_tok)
            self.assertNotIn(secret_tok, str(ctx.exception))


if __name__ == "__main__":
    try:
        sys.exit(main())
    except VerificationError as exc:
        log(f"ERROR: {exc}")
        sys.exit(1)
