#!/usr/bin/env python3
"""Disposable end-to-end verification script for Komga 1.30.3 against Monarr libtest."""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import secrets
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import zipfile
import zlib
from pathlib import Path
from typing import Any

TARGET_TEST_NAME = (
    "domains::reader_http::real_reader_tests::"
    "real_reader_lost_refresh_reply_and_read_only_restart"
)
STARTUP_TIMEOUT_SECS = 95.0
SCAN_POLL_TIMEOUT_SECS = 60.0
HTTP_TIMEOUT_SECS = 15.0
PAGE_COUNT = 6
SAVED_PAGE = 3
MAX_ERROR_BODY_BYTES = 8192
ALLOWED_ERROR_REASONS = frozenset(
    {
        "INVALID_PARAMETER",
        "MISSING_HEADER",
        "PAGE_NOT_FOUND",
        "BAD_REQUEST",
        "UNAUTHORIZED",
        "FORBIDDEN",
        "NOT_FOUND",
        "METHOD_NOT_ALLOWED",
        "UNSUPPORTED_MEDIA_TYPE",
        "INTERNAL_SERVER_ERROR",
    }
)
_STATIC_SAFE_PATHS = frozenset(
    {
        "/v3/api-docs",
        "/api/v1/claim",
        "/api/v2/users/me",
        "/api/v2/users/me/api-keys",
        "/api/v1/libraries",
        "/api/v1/books",
    }
)
_PATH_SANITIZE_RULES: tuple[tuple[re.Pattern[str], str], ...] = (
    (
        re.compile(r"^/api/v1/libraries/[^/]+/scan$"),
        "/api/v1/libraries/{libraryId}/scan",
    ),
    (
        re.compile(r"^/api/v1/books/[^/]+/pages/[^/]+$"),
        "/api/v1/books/{bookId}/pages/{pageNumber}",
    ),
    (
        re.compile(r"^/api/v1/books/[^/]+/read-progress$"),
        "/api/v1/books/{bookId}/read-progress",
    ),
    (
        re.compile(r"^/api/v1/books/[^/]+$"),
        "/api/v1/books/{bookId}",
    ),
    (
        re.compile(r"^/api/v1/series/[^/]+/books$"),
        "/api/v1/series/{seriesId}/books",
    ),
)


class VerificationError(RuntimeError):
    """Sanitized verification failure without secrets, full URLs, or raw records."""

    def __init__(
        self,
        message: str,
        *,
        status_code: int | None = None,
        error_reason: str | None = None,
    ) -> None:
        super().__init__(message)
        self.status_code = status_code
        self.error_reason = error_reason


def sanitize_http_path(path: str) -> str:
    """Strip query details and dynamic IDs from an HTTP path for safe error reporting."""
    base_path = path.split("?", 1)[0]
    if base_path in _STATIC_SAFE_PATHS:
        return base_path
    for pattern, template in _PATH_SANITIZE_RULES:
        if pattern.match(base_path):
            return template
    return "<redacted-path>"


def extract_sanitized_error_reason(raw_body: bytes) -> str | None:
    """Inspect a bounded JSON error body and return an allowlisted reason category only."""
    if not raw_body or len(raw_body) > MAX_ERROR_BODY_BYTES:
        return None
    try:
        payload = json.loads(raw_body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return None
    if not isinstance(payload, dict):
        return None
    for key in ("code", "reason", "error", "title"):
        val = payload.get(key)
        if isinstance(val, str):
            normalized = val.strip().upper().replace(" ", "_").replace("-", "_")
            if normalized in ALLOWED_ERROR_REASONS:
                return normalized
    return None


def allocate_loopback_port() -> int:
    """Bind an ephemeral loopback port > 1024 and release it for Komga."""
    for _ in range(16):
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
            if port > 1024:
                return port
    raise VerificationError("failed to allocate ephemeral loopback port > 1024")


def make_png_bytes(width: int, height: int, rgb: tuple[int, int, int]) -> bytes:
    """Generate a minimal valid RGB PNG image using Python stdlib only."""
    r, g, b = rgb
    row = b"\x00" + bytes((r, g, b)) * width
    raw = row * height

    def chunk(chunk_type: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(chunk_type + data) & 0xFFFFFFFF
        return (
            struct.pack(">I", len(data))
            + chunk_type
            + data
            + struct.pack(">I", crc)
        )

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    idat = zlib.compress(raw, level=6)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", idat)
        + chunk(b"IEND", b"")
    )


def create_synthetic_cbz(dest_path: Path, seed_offset: int) -> list[bytes]:
    """Create a synthetic valid CBZ archive with 6 ordered distinct PNG pages."""
    dest_path.parent.mkdir(parents=True, exist_ok=True)
    pages: list[bytes] = []
    with zipfile.ZipFile(dest_path, "w", compression=zipfile.ZIP_STORED) as zf:
        for page_num in range(1, PAGE_COUNT + 1):
            rgb = (
                (page_num * 37 + seed_offset) % 256,
                (page_num * 73 + seed_offset * 3) % 256,
                (page_num * 109 + seed_offset * 7) % 256,
            )
            png_bytes = make_png_bytes(32, 32, rgb)
            pages.append(png_bytes)
            zf.writestr(f"{page_num:03d}.png", png_bytes)
    return pages


class LoopbackHttpClient:
    """Minimal loopback-only HTTP client with proxy bypass and sanitized errors."""

    def __init__(self, port: int) -> None:
        if port <= 1024 or port > 65535:
            raise VerificationError("invalid loopback port")
        self._base_url = f"http://127.0.0.1:{port}"
        self._opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def request(
        self,
        method: str,
        path: str,
        *,
        headers: dict[str, str] | None = None,
        json_body: Any = None,
        timeout: float = HTTP_TIMEOUT_SECS,
    ) -> tuple[int, bytes]:
        if not path.startswith("/"):
            raise VerificationError("HTTP path must start with '/'")
        req_headers = dict(headers or {})
        data: bytes | None = None
        if json_body is not None:
            data = json.dumps(json_body).encode("utf-8")
            req_headers.setdefault("Content-Type", "application/json")
        req = urllib.request.Request(
            f"{self._base_url}{path}",
            data=data,
            headers=req_headers,
            method=method,
        )
        try:
            with self._opener.open(req, timeout=timeout) as resp:
                return resp.status, resp.read()
        except urllib.error.HTTPError as exc:
            safe_path = sanitize_http_path(path)
            raw_error_body = b""
            try:
                raw_error_body = exc.read(MAX_ERROR_BODY_BYTES + 1)
            except OSError:
                raw_error_body = b""
            finally:
                exc.close()
            reason = extract_sanitized_error_reason(raw_error_body)
            detail = f" ({reason})" if reason else ""
            raise VerificationError(
                f"HTTP {exc.code}{detail} on {method} {safe_path}",
                status_code=exc.code,
                error_reason=reason,
            ) from None
        except (urllib.error.URLError, OSError, TimeoutError) as exc:
            safe_path = sanitize_http_path(path)
            raise VerificationError(
                f"transport error ({type(exc).__name__}) on {method} {safe_path}"
            ) from None

    def request_json(
        self,
        method: str,
        path: str,
        *,
        headers: dict[str, str] | None = None,
        json_body: Any = None,
    ) -> tuple[int, Any]:
        status, raw = self.request(
            method, path, headers=headers, json_body=json_body
        )
        if not raw:
            return status, None
        try:
            return status, json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            safe_path = sanitize_http_path(path)
            raise VerificationError(
                f"invalid JSON response ({type(exc).__name__}) on {method} {safe_path}"
            ) from None


def build_komga_env(user_home: Path, java_tmp: Path) -> dict[str, str]:
    """Build a minimal isolated environment for the Komga JVM process."""
    return {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(user_home),
        "TMPDIR": str(java_tmp),
        "LANG": "C.UTF-8",
        "LC_ALL": "C.UTF-8",
    }


def start_komga(
    *,
    java_path: Path,
    jar_path: Path,
    work_dir: Path,
    user_home: Path,
    java_tmp: Path,
    config_dir: Path,
    port: int,
    log_path: Path,
) -> tuple[subprocess.Popen[bytes], Any]:
    """Start Komga bound strictly to 127.0.0.1 with startup scan disabled."""
    cmd = [
        str(java_path),
        f"-Duser.home={user_home}",
        f"-Djava.io.tmpdir={java_tmp}",
        "-Djava.awt.headless=true",
        "-XX:ActiveProcessorCount=3",
        "-Xmx512m",
        "-jar",
        str(jar_path),
        "--server.address=127.0.0.1",
        f"--server.port={port}",
        f"--komga.config-dir={config_dir}",
        "--komga.libraries-scan-startup=false",
    ]
    log_handle = log_path.open("ab")
    try:
        proc = subprocess.Popen(
            cmd,
            cwd=str(work_dir),
            env=build_komga_env(user_home, java_tmp),
            stdin=subprocess.DEVNULL,
            stdout=log_handle,
            stderr=subprocess.STDOUT,
        )
    except Exception:
        log_handle.close()
        raise
    return proc, log_handle


def stop_komga(proc: subprocess.Popen[bytes] | None, log_handle: Any) -> None:
    """Deterministically terminate Komga and close its log handle."""
    try:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=10)
    finally:
        if log_handle is not None:
            log_handle.close()


def wait_for_komga_claim_state(
    client: LoopbackHttpClient,
    proc: subprocess.Popen[bytes],
    *,
    expected_claimed: bool,
) -> None:
    """Poll GET /api/v1/claim until Komga responds and matches expected claim state."""
    deadline = time.monotonic() + STARTUP_TIMEOUT_SECS
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise VerificationError(
                f"Komga exited prematurely with status {proc.returncode}"
            )
        try:
            status, payload = client.request_json("GET", "/api/v1/claim")
            if status == 200 and isinstance(payload, dict) and "isClaimed" in payload:
                is_claimed = bool(payload["isClaimed"])
                if is_claimed is not expected_claimed:
                    raise VerificationError(
                        f"unexpected Komga claim state: expected {expected_claimed}"
                    )
                return
        except VerificationError as exc:
            if "unexpected Komga claim state" in str(exc):
                raise
        time.sleep(0.5)
    raise VerificationError("timed out waiting for Komga startup")


def resolve_schema(openapi: dict[str, Any], schema: dict[str, Any]) -> dict[str, Any]:
    """Resolve a top-level $ref in an OpenAPI v3 schema object."""
    ref = schema.get("$ref")
    if isinstance(ref, str) and ref.startswith("#/components/schemas/"):
        name = ref.split("/")[-1]
        resolved = openapi.get("components", {}).get("schemas", {}).get(name)
        if isinstance(resolved, dict):
            return resolved
    return schema


def build_library_creation_dto(
    openapi: dict[str, Any],
    *,
    name: str,
    root_path: Path,
) -> dict[str, Any]:
    """Construct LibraryCreationDto from /v3/api-docs with boolean defaults false except scanCbx."""
    schemas = openapi.get("components", {}).get("schemas", {})
    raw_dto = schemas.get("LibraryCreationDto")
    if not isinstance(raw_dto, dict):
        raise VerificationError("OpenAPI schema missing LibraryCreationDto")

    dto_schema = resolve_schema(openapi, raw_dto)
    properties = dto_schema.get("properties")
    if not isinstance(properties, dict):
        raise VerificationError("LibraryCreationDto missing properties")

    overrides: dict[str, Any] = {
        "name": name,
        "root": str(root_path),
        "scanCbx": True,
        "scanInterval": "DISABLED",
        "seriesCover": "FIRST",
        "scanDirectoryExclusions": [],
    }

    payload: dict[str, Any] = {}
    required = set(dto_schema.get("required") or [])
    for prop_name, raw_prop in properties.items():
        if prop_name in overrides:
            payload[prop_name] = overrides[prop_name]
            continue
        if not isinstance(raw_prop, dict):
            continue
        prop = resolve_schema(openapi, raw_prop)
        prop_type = prop.get("type")
        if prop_type == "boolean":
            payload[prop_name] = False
        elif prop_type == "array" and prop_name in required:
            payload[prop_name] = []
        elif prop_name in required:
            if "default" in prop:
                payload[prop_name] = prop["default"]
            elif isinstance(prop.get("enum"), list) and prop["enum"]:
                payload[prop_name] = prop["enum"][0]
            elif prop_type == "integer":
                payload[prop_name] = 0
            elif prop_type == "string":
                payload[prop_name] = ""

    for key, val in overrides.items():
        if key not in properties:
            raise VerificationError(
                f"LibraryCreationDto missing expected property '{key}'"
            )
        payload[key] = val

    return payload


def verify_openapi_contract(client: LoopbackHttpClient) -> dict[str, Any]:
    """Fetch /v3/api-docs and confirm required Komga paths exist."""
    status, openapi = client.request_json("GET", "/v3/api-docs")
    if status != 200 or not isinstance(openapi, dict):
        raise VerificationError("failed to fetch Komga /v3/api-docs")
    paths = openapi.get("paths")
    if not isinstance(paths, dict):
        raise VerificationError("OpenAPI document missing paths")
    for required_path in (
        "/api/v1/claim",
        "/api/v2/users/me/api-keys",
        "/api/v1/libraries",
        "/api/v1/books",
        "/api/v1/books/{bookId}",
        "/api/v1/books/{bookId}/read-progress",
        "/api/v1/books/{bookId}/pages/{pageNumber}",
    ):
        if required_path not in paths:
            raise VerificationError(
                f"OpenAPI document missing required path '{required_path}'"
            )
    return openapi


def claim_and_create_api_key(client: LoopbackHttpClient) -> str:
    """Claim fresh Komga instance and issue an ephemeral synthetic API key."""
    email = f"fixture-{secrets.token_hex(6)}@example.invalid"
    password = secrets.token_urlsafe(24)

    claim_status, _ = client.request(
        "POST",
        "/api/v1/claim",
        headers={
            "X-Komga-Email": email,
            "X-Komga-Password": password,
        },
    )
    if claim_status not in (200, 201, 204):
        raise VerificationError(f"unexpected claim status {claim_status}")

    basic_token = base64.b64encode(f"{email}:{password}".encode("utf-8")).decode(
        "ascii"
    )
    key_status, key_resp = client.request_json(
        "POST",
        "/api/v2/users/me/api-keys",
        headers={"Authorization": f"Basic {basic_token}"},
        json_body={"comment": f"monarr-fixture-{secrets.token_hex(4)}"},
    )
    if (
        key_status not in (200, 201)
        or not isinstance(key_resp, dict)
        or not isinstance(key_resp.get("key"), str)
        or not key_resp["key"]
    ):
        raise VerificationError("failed to create Komga API key")
    return key_resp["key"]


def confirm_empty_instance(
    client: LoopbackHttpClient, api_headers: dict[str, str]
) -> None:
    """Verify the newly claimed Komga instance has no libraries or books."""
    _, libs = client.request_json("GET", "/api/v1/libraries", headers=api_headers)
    if not isinstance(libs, list) or len(libs) != 0:
        raise VerificationError("expected empty library list on fresh instance")
    _, books = client.request_json("GET", "/api/v1/books", headers=api_headers)
    if not isinstance(books, dict):
        raise VerificationError("unexpected /api/v1/books payload")
    content = books.get("content")
    if not isinstance(content, list) or len(content) != 0:
        raise VerificationError("expected zero books on fresh instance")


def scan_and_wait_book_ready(
    client: LoopbackHttpClient,
    api_headers: dict[str, str],
    library_id: str,
) -> tuple[str, str]:
    """Trigger library scan and poll until one book is READY with expected page count."""
    scan_status, _ = client.request(
        "POST",
        f"/api/v1/libraries/{library_id}/scan",
        headers=api_headers,
    )
    if scan_status not in (200, 202, 204):
        raise VerificationError(f"unexpected scan status {scan_status}")

    deadline = time.monotonic() + SCAN_POLL_TIMEOUT_SECS
    book_id: str | None = None
    while time.monotonic() < deadline:
        _, books_page = client.request_json(
            "GET",
            f"/api/v1/books?library_id={library_id}",
            headers=api_headers,
        )
        content = (
            books_page.get("content") if isinstance(books_page, dict) else None
        )
        if isinstance(content, list) and len(content) == 1:
            candidate = content[0]
            if isinstance(candidate, dict) and isinstance(candidate.get("id"), str):
                book_id = candidate["id"]
                _, book_detail = client.request_json(
                    "GET",
                    f"/api/v1/books/{book_id}",
                    headers=api_headers,
                )
                if isinstance(book_detail, dict):
                    media = book_detail.get("media") or {}
                    if (
                        book_detail.get("libraryId") == library_id
                        and isinstance(book_detail.get("seriesId"), str)
                        and book_detail["seriesId"]
                        and media.get("status") == "READY"
                        and media.get("pagesCount") == PAGE_COUNT
                    ):
                        return book_id, book_detail["seriesId"]
        elif isinstance(content, list) and len(content) > 1:
            raise VerificationError("expected exactly 1 book in library")
        time.sleep(0.5)

    raise VerificationError(
        f"timed out waiting for book readiness (last book_id present={book_id is not None})"
    )


def set_and_verify_read_progress(
    client: LoopbackHttpClient,
    api_headers: dict[str, str],
    book_id: str,
    page: int,
) -> None:
    """Set read-progress page via PATCH and verify readback matches."""
    patch_status, _ = client.request(
        "PATCH",
        f"/api/v1/books/{book_id}/read-progress",
        headers=api_headers,
        json_body={"page": page, "completed": False},
    )
    if patch_status not in (200, 204):
        raise VerificationError(f"unexpected read-progress PATCH status {patch_status}")

    _, book_detail = client.request_json(
        "GET",
        f"/api/v1/books/{book_id}",
        headers=api_headers,
    )
    read_progress = (
        book_detail.get("readProgress") if isinstance(book_detail, dict) else None
    )
    if not isinstance(read_progress, dict) or read_progress.get("page") != page:
        raise VerificationError("read-progress readback did not match saved page")


def run_libtest_case(
    *,
    test_bin: Path,
    tmp_root: Path,
    port: int,
    library_id: str,
    book_id: str,
    series_id: str,
    kind: str,
    api_key: str,
) -> None:
    """Execute the pinned Cargo libtest binary for one book case."""
    case_payload = {
        "product": "komga",
        "port": port,
        "library": library_id,
        "item": book_id,
        "kind": kind,
        "series": series_id,
        "page_count": PAGE_COUNT,
        "saved_page": SAVED_PAGE,
    }
    child_env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(tmp_root),
        "TMPDIR": str(tmp_root),
        "MONARR_TEST_READER_CASE": json.dumps(case_payload),
        "MONARR_TEST_READER_KEY": api_key,
    }
    cmd = [
        str(test_bin),
        "--ignored",
        "--exact",
        TARGET_TEST_NAME,
        "--nocapture",
        "--test-threads=1",
    ]
    proc = subprocess.run(
        cmd,
        cwd=str(tmp_root),
        env=child_env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
    )
    combined_output = f"{proc.stdout}\n{proc.stderr}"
    if proc.returncode != 0:
        raise VerificationError(
            f"libtest failed for kind={kind} with exit code {proc.returncode}"
        )
    if "1 passed" not in combined_output or TARGET_TEST_NAME not in combined_output:
        raise VerificationError(
            f"libtest output missing '1 passed' or exact test name for kind={kind}"
        )


def check_page_streaming_role(
    client: Any, api_headers: dict[str, str]
) -> bool | None:
    """Ephemerally inspect /api/v2/users/me for PAGE_STREAMING role without modifying auth."""
    try:
        status, user_info = client.request_json(
            "GET", "/api/v2/users/me", headers=api_headers
        )
    except VerificationError:
        return None
    if status != 200 or not isinstance(user_info, dict):
        return None
    roles = user_info.get("roles")
    if not isinstance(roles, list):
        return None
    return "PAGE_STREAMING" in roles or "ROLE_PAGE_STREAMING" in roles


def verify_persisted_book_after_restart(
    client: Any,
    api_headers: dict[str, str],
    *,
    library_id: str,
    series_id: str,
    book_id: str,
    expected_pages: list[bytes],
) -> None:
    """Verify saved page, one book per series, and ordered PNG page bytes after restart."""
    _, book_detail = client.request_json(
        "GET",
        f"/api/v1/books/{book_id}",
        headers=api_headers,
    )
    if not isinstance(book_detail, dict):
        raise VerificationError("missing book detail after restart")
    if book_detail.get("libraryId") != library_id:
        raise VerificationError("libraryId mismatch after restart")
    if book_detail.get("seriesId") != series_id:
        raise VerificationError("seriesId mismatch after restart")
    media = book_detail.get("media") or {}
    if media.get("status") != "READY" or media.get("pagesCount") != PAGE_COUNT:
        raise VerificationError("media status or page_count mismatch after restart")
    read_progress = book_detail.get("readProgress") or {}
    if read_progress.get("page") != SAVED_PAGE:
        raise VerificationError("saved page mismatch after restart")

    _, series_books = client.request_json(
        "GET",
        f"/api/v1/series/{series_id}/books",
        headers=api_headers,
    )
    series_content = (
        series_books.get("content") if isinstance(series_books, dict) else None
    )
    if (
        not isinstance(series_content, list)
        or len(series_content) != 1
        or series_content[0].get("id") != book_id
    ):
        raise VerificationError("expected exactly one book in series after restart")

    page_headers = {**api_headers, "Accept": "image/png"}
    for page_num, expected_bytes in enumerate(expected_pages, start=1):
        page_path = (
            f"/api/v1/books/{book_id}/pages/{page_num}"
            "?zero_based=false&contentNegotiation=false"
        )
        try:
            status, page_bytes = client.request(
                "GET",
                page_path,
                headers=page_headers,
            )
        except VerificationError as exc:
            if exc.status_code in (401, 403):
                has_role = check_page_streaming_role(client, api_headers)
                if has_role is not None:
                    raise VerificationError(
                        f"page {page_num} inaccessible "
                        f"(HTTP {exc.status_code}, PAGE_STREAMING_role={has_role})",
                        status_code=exc.status_code,
                        error_reason=exc.error_reason,
                    ) from None
            raise
        if status != 200 or page_bytes != expected_bytes:
            raise VerificationError(
                f"page bytes mismatch for page {page_num} after restart"
            )


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify Komga 1.30.3 against Monarr real_reader_tests."
    )
    parser.add_argument(
        "--test-bin",
        required=False,
        type=Path,
        help="Path to Cargo libtest executable",
    )
    parser.add_argument(
        "--jar",
        required=False,
        type=Path,
        help="Path to verified local Komga 1.30.3 JAR",
    )
    parser.add_argument(
        "--java",
        required=False,
        type=Path,
        help="Path to Java executable",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline regressions for path sanitization, error allowlist, and PNG page pinning",
    )
    args = parser.parse_args(argv)
    if not args.self_test and (
        args.test_bin is None or args.jar is None or args.java is None
    ):
        parser.error("--test-bin, --jar, and --java are required unless --self-test is set")
    return args


def run_self_tests() -> None:
    """Focused offline regressions for sanitization, error allowlist, and page pinning."""
    assert sanitize_http_path("/api/v1/books/secret-book-123/pages/1?zero_based=false") == (
        "/api/v1/books/{bookId}/pages/{pageNumber}"
    )
    assert sanitize_http_path("/api/v1/libraries/lib-xyz/scan") == (
        "/api/v1/libraries/{libraryId}/scan"
    )
    assert sanitize_http_path("/api/v1/unknown/secret-id") == "<redacted-path>"

    assert (
        extract_sanitized_error_reason(
            json.dumps(
                {"error": "PAGE_NOT_FOUND", "message": "raw secret path /tmp/x"}
            ).encode("utf-8")
        )
        == "PAGE_NOT_FOUND"
    )
    assert (
        extract_sanitized_error_reason(
            json.dumps({"title": "Bad Request", "path": "/api/v1/books/id1"}).encode(
                "utf-8"
            )
        )
        == "BAD_REQUEST"
    )
    assert (
        extract_sanitized_error_reason(
            json.dumps({"error": "UNLISTED_INTERNAL_DETAIL"}).encode("utf-8")
        )
        is None
    )
    assert extract_sanitized_error_reason(b"not-json") is None

    expected_pages = [make_png_bytes(8, 8, (i * 10, i * 20, i * 30)) for i in range(1, PAGE_COUNT + 1)]
    seen_requests: list[tuple[str, str | None]] = []

    class _StubClient:
        def __init__(self, *, forbid_page: bool = False, has_role: bool = False) -> None:
            self._forbid_page = forbid_page
            self._has_role = has_role

        def request_json(
            self,
            method: str,
            path: str,
            *,
            headers: dict[str, str] | None = None,
            json_body: Any = None,
        ) -> tuple[int, Any]:
            if path == "/api/v1/books/book-secret":
                return 200, {
                    "libraryId": "lib-secret",
                    "seriesId": "series-secret",
                    "media": {"status": "READY", "pagesCount": PAGE_COUNT},
                    "readProgress": {"page": SAVED_PAGE},
                }
            if path == "/api/v1/series/series-secret/books":
                return 200, {"content": [{"id": "book-secret"}]}
            if path == "/api/v2/users/me":
                roles = ["ADMIN", "PAGE_STREAMING"] if self._has_role else ["ADMIN"]
                return 200, {"roles": roles}
            raise AssertionError(f"unexpected JSON path: {path}")

        def request(
            self,
            method: str,
            path: str,
            *,
            headers: dict[str, str] | None = None,
            json_body: Any = None,
        ) -> tuple[int, bytes]:
            seen_requests.append((path, (headers or {}).get("Accept")))
            if self._forbid_page:
                raise VerificationError(
                    "HTTP 403 (FORBIDDEN) on GET /api/v1/books/{bookId}/pages/{pageNumber}",
                    status_code=403,
                    error_reason="FORBIDDEN",
                )
            prefix = "/api/v1/books/book-secret/pages/"
            suffix = "?zero_based=false&contentNegotiation=false"
            assert path.startswith(prefix) and path.endswith(suffix)
            assert not path.endswith("/raw")
            page_num = int(path[len(prefix) : -len(suffix)])
            return 200, expected_pages[page_num - 1]

    verify_persisted_book_after_restart(
        _StubClient(),
        {"X-API-Key": "ephemeral"},
        library_id="lib-secret",
        series_id="series-secret",
        book_id="book-secret",
        expected_pages=expected_pages,
    )
    assert len(seen_requests) == PAGE_COUNT
    assert all(accept == "image/png" for _, accept in seen_requests)

    try:
        verify_persisted_book_after_restart(
            _StubClient(forbid_page=True, has_role=False),
            {"X-API-Key": "ephemeral"},
            library_id="lib-secret",
            series_id="series-secret",
            book_id="book-secret",
            expected_pages=expected_pages,
        )
    except VerificationError as exc:
        msg = str(exc)
        assert "PAGE_STREAMING_role=False" in msg
        assert "book-secret" not in msg
    else:
        raise AssertionError("expected VerificationError on HTTP 403")


def validate_inputs(test_bin: Path, jar: Path, java: Path) -> None:
    for label, path in (
        ("--test-bin", test_bin),
        ("--jar", jar),
        ("--java", java),
    ):
        if not path.is_file():
            raise VerificationError(f"{label} does not point to a file")


def run_verification(test_bin: Path, jar: Path, java: Path) -> None:
    validate_inputs(test_bin, jar, java)
    port = allocate_loopback_port()
    client = LoopbackHttpClient(port)

    tmp_root = Path(tempfile.mkdtemp(prefix="monarr-komga-verify-"))
    proc: subprocess.Popen[bytes] | None = None
    log_handle: Any = None
    try:
        user_home = tmp_root / "user.home"
        java_tmp = tmp_root / "java.tmp"
        config_dir = tmp_root / "komga.config"
        comic_root = tmp_root / "libraries" / "comic"
        manga_root = tmp_root / "libraries" / "manga"
        child_tmp = tmp_root / "libtest.tmp"
        log_path = tmp_root / "komga.log"

        for directory in (
            user_home,
            java_tmp,
            config_dir,
            comic_root,
            manga_root,
            child_tmp,
        ):
            directory.mkdir(parents=True, exist_ok=True)

        comic_pages = create_synthetic_cbz(
            comic_root / "Synthetic Comic Series" / "Synthetic Comic 01.cbz",
            seed_offset=11,
        )
        manga_pages = create_synthetic_cbz(
            manga_root / "Synthetic Manga Series" / "Synthetic Manga 01.cbz",
            seed_offset=97,
        )

        proc, log_handle = start_komga(
            java_path=java,
            jar_path=jar,
            work_dir=tmp_root,
            user_home=user_home,
            java_tmp=java_tmp,
            config_dir=config_dir,
            port=port,
            log_path=log_path,
        )
        wait_for_komga_claim_state(client, proc, expected_claimed=False)
        openapi = verify_openapi_contract(client)
        api_key = claim_and_create_api_key(client)
        api_headers = {"X-API-Key": api_key}
        confirm_empty_instance(client, api_headers)

        cases = [
            ("comic", "Fixture Comics", comic_root, comic_pages),
            ("manga", "Fixture Manga", manga_root, manga_pages),
        ]
        pinned: list[dict[str, Any]] = []

        for kind, lib_name, lib_root, pages in cases:
            dto = build_library_creation_dto(
                openapi, name=lib_name, root_path=lib_root
            )
            lib_status, lib_resp = client.request_json(
                "POST",
                "/api/v1/libraries",
                headers=api_headers,
                json_body=dto,
            )
            if (
                lib_status not in (200, 201)
                or not isinstance(lib_resp, dict)
                or not isinstance(lib_resp.get("id"), str)
            ):
                raise VerificationError(f"failed to create library for kind={kind}")
            library_id = lib_resp["id"]

            book_id, series_id = scan_and_wait_book_ready(
                client, api_headers, library_id
            )
            set_and_verify_read_progress(
                client, api_headers, book_id, SAVED_PAGE
            )
            run_libtest_case(
                test_bin=test_bin,
                tmp_root=child_tmp,
                port=port,
                library_id=library_id,
                book_id=book_id,
                series_id=series_id,
                kind=kind,
                api_key=api_key,
            )
            pinned.append(
                {
                    "kind": kind,
                    "library_id": library_id,
                    "series_id": series_id,
                    "book_id": book_id,
                    "pages": pages,
                }
            )
            print(
                f"verify_komga: pre-restart book ready "
                f"(kind={kind}, book={len(pinned)}/{len(cases)}, "
                f"pages={len(pages)}, saved_page={SAVED_PAGE})"
            )

        stop_komga(proc, log_handle)
        proc = None
        log_handle = None

        proc, log_handle = start_komga(
            java_path=java,
            jar_path=jar,
            work_dir=tmp_root,
            user_home=user_home,
            java_tmp=java_tmp,
            config_dir=config_dir,
            port=port,
            log_path=log_path,
        )
        wait_for_komga_claim_state(client, proc, expected_claimed=True)

        for entry in pinned:
            verify_persisted_book_after_restart(
                client,
                api_headers,
                library_id=entry["library_id"],
                series_id=entry["series_id"],
                book_id=entry["book_id"],
                expected_pages=entry["pages"],
            )
            print(
                f"verify_komga: post-restart book verified "
                f"(kind={entry['kind']}, pages={len(entry['pages'])}, "
                f"saved_page={SAVED_PAGE})"
            )
    finally:
        stop_komga(proc, log_handle)
        shutil.rmtree(tmp_root, ignore_errors=True)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    try:
        if args.self_test:
            run_self_tests()
            print("verify_komga: SELF-TEST PASSED")
            return 0
        run_verification(args.test_bin, args.jar, args.java)
    except VerificationError as exc:
        print(f"verify_komga: FAILED: {exc}", file=sys.stderr)
        return 1
    except Exception as exc:
        print(
            f"verify_komga: FAILED: unexpected {type(exc).__name__}",
            file=sys.stderr,
        )
        return 1
    print(f"verify_komga: PASSED ({TARGET_TEST_NAME}, 2 books verified)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
