#!/usr/bin/env python3
"""Offline P08-E genuine external teleseerr client verification driver.

Stdlib-only local verification script that exercises an unmodified external
Nikamura/teleseerr `src/seerr/client.ts` over loopback against a disposable
Monarr instance using Node's native TypeScript type stripping.

Usage:
    python3 scripts/verify_teleseerr.py \
        --binary /absolute/path/to/monarr \
        --node /absolute/path/to/node \
        --client /absolute/path/to/client.ts
"""

import argparse
import contextlib
import http.client
import http.server
import io
import json
import os
import secrets
import subprocess as sp
import sys
import tempfile
import threading
import urllib.parse
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_request_session as vrs

HOST = "127.0.0.1"
TARGET_MEDIA_ID = 990001
JS_MAX_SAFE_INTEGER = 9007199254740991
TMDB_EXPECTED_ENDPOINT = f"/3/movie/{TARGET_MEDIA_ID}"
TMDB_EXPECTED_LANGUAGE = "en-US"
TMDB_EXPECTED_APPEND = "external_ids"
EXPECTED_CLIENT_SHA256 = (
    "3107ab70471bebfcc181893f410d8678d79bf4e83bd65401640140ff5ebc54d9"
)
PROXY_ENV_KEYS = (
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
)

CONFIG_JS = """import fs from "node:fs";

const raw = fs.readFileSync(0, "utf8");
const auth = JSON.parse(raw);
const parsed = new URL(auth.seerrUrl);
if (parsed.protocol !== "http:" || parsed.hostname !== "127.0.0.1") {
  throw new Error("SEERR_URL must use literal 127.0.0.1 loopback");
}

export const config = Object.freeze({
  SEERR_URL: auth.seerrUrl,
  SEERR_API_KEY: auth.apiKey,
});
"""

LOGGER_JS = """export const log = Object.freeze({
  debug() {},
  warn() {},
});
"""

HARNESS_MJS = """const ALLOWED_CREATE_ERRORS = new Set([
  "NO_SEASONS",
  "UNKNOWN",
  "DUPLICATE",
  "QUOTA",
  "BLACKLISTED",
  "NO_PERMISSION",
]);

let lastHttpStatus = null;
let lastFetchErrorClass = null;

function sanitizeCreateError(rawError) {
  if (rawError === undefined || rawError === null || rawError === "") {
    return null;
  }
  const normalized = String(rawError).trim().toUpperCase();
  return ALLOWED_CREATE_ERRORS.has(normalized) ? normalized : "UNKNOWN";
}

function classifyHttpStatus(status) {
  if (status === 401 || status === 403) {
    return "auth";
  }
  if (status === 404 || status === 502 || status === 504) {
    return "lookup";
  }
  if (status >= 400) {
    return "unsupported_response";
  }
  return null;
}

function classifyFetchException(err) {
  const code = String(err?.cause?.code ?? err?.code ?? "").toUpperCase();
  if (
    code === "ENOTFOUND" ||
    code === "EAI_AGAIN" ||
    code === "ECONNREFUSED" ||
    code === "ETIMEDOUT" ||
    code === "ECONNRESET"
  ) {
    return "lookup";
  }
  return "unsupported_response";
}

function extractRequestUrl(input) {
  if (typeof input === "string") {
    return input;
  }
  if (input instanceof URL) {
    return input.toString();
  }
  if (input && typeof input === "object" && typeof input.url === "string") {
    return input.url;
  }
  return "";
}

const originalFetch = globalThis.fetch;
if (typeof originalFetch !== "function") {
  throw new Error("global fetch is unavailable");
}

// Transparent test-only loopback tap: captures only status/error class and returns Response unmodified.
globalThis.fetch = async function loopbackFetchTap(input, init) {
  const rawUrl = extractRequestUrl(input);
  let parsed;
  try {
    parsed = new URL(rawUrl);
  } catch {
    lastFetchErrorClass = "unsupported_response";
    throw new Error("fetch tap rejected invalid URL");
  }
  if (parsed.protocol !== "http:" || parsed.hostname !== "127.0.0.1") {
    lastFetchErrorClass = "auth";
    throw new Error("fetch tap restricted to http://127.0.0.1 loopback");
  }
  try {
    const response = await originalFetch(input, init);
    lastHttpStatus = typeof response.status === "number" ? response.status : null;
    lastFetchErrorClass =
      typeof response.status === "number"
        ? classifyHttpStatus(response.status)
        : "unsupported_response";
    return response;
  } catch (err) {
    lastFetchErrorClass = classifyFetchException(err);
    throw err;
  }
};

const { createRequest, getRequest, getRequests } = await import("./seerr/client.ts");

function sanitizeRequest(req) {
  if (!req || typeof req !== "object") {
    return null;
  }
  const media = req.media && typeof req.media === "object" ? req.media : {};
  return {
    id: req.id ?? null,
    idType: typeof req.id,
    type: req.type ?? null,
    status: req.status ?? null,
    mediaType: media.mediaType ?? null,
    tmdbId: media.tmdbId ?? null,
    mediaStatus: media.status ?? null,
  };
}

const [, , op, arg1, arg2] = process.argv;

try {
  if (op === "create") {
    const mediaId = Number(arg1);
    if (!Number.isInteger(mediaId) || mediaId <= 0) {
      throw new Error("mediaId must be a positive integer");
    }
    const res = await createRequest({ mediaType: "movie", mediaId });
    process.stdout.write(
      JSON.stringify({
        ok: true,
        stage: "createRequest",
        httpStatus: lastHttpStatus,
        fetchErrorClass: lastFetchErrorClass,
        result: {
          success: Boolean(res?.success),
          error: sanitizeCreateError(res?.error),
          requestId: res?.requestId ?? null,
          requestIdType: typeof res?.requestId,
          status: res?.status ?? null,
        },
      }) + "\\n"
    );
  } else if (op === "detail") {
    if (!arg1) {
      throw new Error("request id is required");
    }
    // Preserve IDs as returned (including non-numeric strings) without coercion.
    const req = await getRequest(arg1);
    process.stdout.write(
      JSON.stringify({
        ok: true,
        stage: "getRequest",
        httpStatus: lastHttpStatus,
        fetchErrorClass: lastFetchErrorClass,
        result: sanitizeRequest(req),
      }) + "\\n"
    );
  } else if (op === "list") {
    const take = Number(arg1);
    const skip = Number(arg2);
    const data = await getRequests({ take, skip, sort: "added" });
    const pageInfo =
      data?.pageInfo && typeof data.pageInfo === "object"
        ? {
            page: data.pageInfo.page ?? null,
            pages: data.pageInfo.pages ?? null,
            pageSize: data.pageInfo.pageSize ?? null,
            results: data.pageInfo.results ?? null,
          }
        : null;
    const results = Array.isArray(data?.results)
      ? data.results.map(sanitizeRequest)
      : [];
    process.stdout.write(
      JSON.stringify({
        ok: true,
        stage: "getRequests",
        httpStatus: lastHttpStatus,
        fetchErrorClass: lastFetchErrorClass,
        result: { pageInfo, results },
      }) + "\\n"
    );
  } else {
    throw new Error(`unknown operation: ${String(op)}`);
  }
} catch (err) {
  const httpStatus =
    typeof err?.status === "number"
      ? err.status
      : typeof err?.response?.status === "number"
        ? err.response.status
        : lastHttpStatus;
  process.stdout.write(
    JSON.stringify({
      ok: false,
      stage: op || "unknown",
      httpStatus,
      fetchErrorClass: lastFetchErrorClass,
      errorName: err?.name ? String(err.name) : "Error",
    }) + "\\n"
  );
  process.exitCode = 1;
}
"""


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Verify unmodified teleseerr Seerr client against disposable Monarr."
    )
    parser.add_argument(
        "--binary",
        required=True,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--node",
        required=True,
        help="Absolute path to Node executable (e.g. Node 26.12.1).",
    )
    parser.add_argument(
        "--client",
        required=True,
        help="Absolute path to unmodified teleseerr src/seerr/client.ts.",
    )
    parser.add_argument(
        "--numeric-ids",
        action="store_true",
        default=False,
        help="Enable web.seerr_compat_numeric_ids=true and verify numeric Seerr request IDs.",
    )
    return parser.parse_args(argv)


def validate_executable(path_arg, flag_name):
    path = Path(path_arg)
    if not path.is_absolute():
        raise SystemExit(f"{flag_name} must be an absolute path")
    if not path.exists() or not path.is_file():
        raise SystemExit(f"{flag_name} must point to an existing regular file")
    if not os.access(path, os.X_OK):
        raise SystemExit(f"{flag_name} must be executable")
    return str(path)


def validate_and_hash_client(client_arg):
    client_path = Path(client_arg)
    if not client_path.is_absolute():
        raise SystemExit("--client must be an absolute path")
    if not client_path.exists() or not client_path.is_file():
        raise SystemExit("--client must point to an existing regular file")
    actual_sha = vb.sha256_file(client_path)
    if actual_sha != EXPECTED_CLIENT_SHA256:
        raise SystemExit(
            f"--client SHA256 mismatch: expected {EXPECTED_CLIENT_SHA256}, got {actual_sha}"
        )
    return client_path


def cleared_private_env(tmp_dir, home_dir):
    env = vb.private_env(tmp_dir, home_dir)
    for key in PROXY_ENV_KEYS:
        env.pop(key, None)
    return env


def build_isolated_package(pkg_dir, client_path):
    """Create an isolated temp ES module package with immutable client.ts."""
    pkg_dir.mkdir(mode=0o700, exist_ok=True)
    os.chmod(pkg_dir, 0o700)

    for sub in ("seerr", "tmp", "home"):
        sub_dir = pkg_dir / sub
        sub_dir.mkdir(mode=0o700, exist_ok=True)
        os.chmod(sub_dir, 0o700)

    (pkg_dir / "package.json").write_text(
        json.dumps({"type": "module", "private": True}, indent=2) + "\n",
        encoding="utf-8",
    )
    os.chmod(pkg_dir / "package.json", 0o600)

    (pkg_dir / "config.js").write_text(CONFIG_JS, encoding="utf-8")
    os.chmod(pkg_dir / "config.js", 0o600)

    (pkg_dir / "logger.js").write_text(LOGGER_JS, encoding="utf-8")
    os.chmod(pkg_dir / "logger.js", 0o600)

    (pkg_dir / "harness.mjs").write_text(HARNESS_MJS, encoding="utf-8")
    os.chmod(pkg_dir / "harness.mjs", 0o600)

    copied_client = pkg_dir / "seerr" / "client.ts"
    copied_client.write_bytes(client_path.read_bytes())
    os.chmod(copied_client, 0o400)
    assert vb.sha256_file(copied_client) == EXPECTED_CLIENT_SHA256


def run_node_harness(
    node_bin,
    pkg_dir,
    port,
    api_key,
    secrets_and_paths,
    active_children,
    op,
    *args,
    timeout=20.0,
):
    """Run the short JS harness with loopback SEERR_URL and SEERR_API_KEY via stdin only."""
    seerr_url = f"http://{HOST}:{port}/seerr"
    parsed = urllib.parse.urlsplit(seerr_url)
    assert parsed.scheme == "http"
    assert parsed.hostname == HOST
    assert parsed.port == port
    assert parsed.path == "/seerr"

    stdin_payload = json.dumps({"seerrUrl": seerr_url, "apiKey": api_key}).encode("utf-8")
    env = cleared_private_env(pkg_dir / "tmp", pkg_dir / "home")
    cmd = [node_bin, str(pkg_dir / "harness.mjs"), op, *(str(a) for a in args)]

    proc = sp.Popen(
        cmd,
        env=env,
        cwd=str(pkg_dir),
        stdin=sp.PIPE,
        stdout=sp.PIPE,
        stderr=sp.PIPE,
    )
    active_children.append(proc)
    try:
        stdout_bytes, stderr_bytes = proc.communicate(input=stdin_payload, timeout=timeout)
    except sp.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)
        raise RuntimeError(f"node harness timed out during stage={op}")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        if proc in active_children:
            active_children.remove(proc)

    vb.assert_no_leaks(stdout_bytes, secrets_and_paths)
    vb.assert_no_leaks(stderr_bytes, secrets_and_paths)

    text = stdout_bytes.decode("utf-8").strip()
    parsed_out = json.loads(text) if text else {}
    return proc.returncode, parsed_out


ALLOWED_CREATE_ERRORS = frozenset({
    "NO_SEASONS",
    "UNKNOWN",
    "DUPLICATE",
    "QUOTA",
    "BLACKLISTED",
    "NO_PERMISSION",
})

ALLOWED_FETCH_ERROR_CLASSES = frozenset({
    "unsupported_response",
    "lookup",
    "auth",
})


def sanitize_create_error(raw_error):
    """Return a finite sanitized createRequest error enum or None."""
    if raw_error is None:
        return None
    if not isinstance(raw_error, str):
        return "UNKNOWN"
    normalized = raw_error.strip().upper()
    if not normalized:
        return None
    return normalized if normalized in ALLOWED_CREATE_ERRORS else "UNKNOWN"


def sanitize_fetch_error_class(raw_class):
    """Return a finite sanitized fetch error class or None."""
    if raw_class is None:
        return None
    if not isinstance(raw_class, str):
        return "unsupported_response"
    normalized = raw_class.strip().lower()
    if not normalized:
        return None
    return normalized if normalized in ALLOWED_FETCH_ERROR_CLASSES else "unsupported_response"


def safe_error_label(raw_label):
    """Return a short, leak-free error label without URLs or secret content."""
    if not isinstance(raw_label, str):
        return "Error"
    cleaned = "".join(ch for ch in raw_label.strip() if ch.isalnum() or ch in ("_", "-", "."))
    return cleaned[:64] or "Error"


def format_harness_failure(phase, out, rc, *, default_error_label="Error"):
    """Format a safe diagnostic containing only phase, HTTP status, error label, and fetch error class."""
    return build_harness_failure(
        phase, out, rc, default_error_label=default_error_label
    ).format_line(prefix="")


class SanitizedHarnessFailure(Exception):
    """Exception carrying only finite, sanitized diagnostic fields (no raw assertions or secrets)."""

    def __init__(self, phase, rc, http_status, error_label, fetch_error_class):
        self.phase = safe_error_label(phase)
        self.rc = rc if isinstance(rc, int) and not isinstance(rc, bool) else None
        self.http_status = (
            http_status
            if isinstance(http_status, int) and not isinstance(http_status, bool)
            else None
        )
        self.error_label = safe_error_label(error_label)
        self.fetch_error_class = sanitize_fetch_error_class(fetch_error_class)
        super().__init__(self.format_line())

    def format_line(self, prefix="FAIL "):
        status_str = str(self.http_status) if self.http_status is not None else "none"
        rc_str = str(self.rc) if self.rc is not None else "none"
        return (
            f"{prefix}phase={self.phase} rc={rc_str} http_status={status_str} "
            f"error_label={self.error_label} "
            f"fetch_error_class={self.fetch_error_class or 'none'}"
        )


def build_harness_failure(phase, out, rc, *, default_error_label="Error"):
    """Build a SanitizedHarnessFailure from a node harness JSON payload."""
    out = out if isinstance(out, dict) else {}
    http_status = out.get("httpStatus")
    create_err = sanitize_create_error((out.get("result") or {}).get("error"))
    fetch_err_class = sanitize_fetch_error_class(out.get("fetchErrorClass"))
    err_label = safe_error_label(create_err or out.get("errorName") or default_error_label)
    return SanitizedHarnessFailure(
        phase=phase,
        rc=rc,
        http_status=http_status,
        error_label=err_label,
        fetch_error_class=fetch_err_class,
    )


def raise_harness_failure(phase, out, rc, *, default_error_label="Error"):
    """Raise a SanitizedHarnessFailure so top-level output stays finite and leak-free."""
    raise build_harness_failure(
        phase, out, rc, default_error_label=default_error_label
    )


def teleseerr_excepthook(kind, value, tb):
    """Surface sanitized finite failure code and HTTP status at top level without raw strings."""
    if isinstance(value, SanitizedHarnessFailure):
        print(value.format_line(), flush=True)
        return
    vb.redacted_excepthook(kind, value, tb)


class LoopbackTmdbFixture:
    """Strictly loopback-only stdlib HTTP fixture for TMDB movie detail 990001."""

    def __init__(self, expected_api_key):
        if not isinstance(expected_api_key, str) or not expected_api_key.strip():
            raise ValueError("expected_api_key must be a non-empty string")
        self._expected_api_key = expected_api_key
        self._lock = threading.Lock()
        self._counters = {
            "total_requests": 0,
            "valid_requests": 0,
            "rejected_requests": 0,
            "unauthorized_requests": 0,
            "not_found_requests": 0,
            "last_error_status": None,
        }
        fixture = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format, *args):
                # Never log request URLs, query secrets, or payloads.
                return

            def _send_json(self, status_code, payload):
                body = json.dumps(payload).encode("utf-8")
                self.send_response(status_code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)

            def _reject(self, status_code, status_message, *, counter_key=None):
                with fixture._lock:
                    fixture._counters["total_requests"] += 1
                    fixture._counters["rejected_requests"] += 1
                    if counter_key is not None:
                        fixture._counters[counter_key] += 1
                    fixture._counters["last_error_status"] = status_code
                self._send_json(
                    status_code,
                    {
                        "status_code": status_code,
                        "status_message": status_message,
                        "success": False,
                    },
                )

            def do_GET(self):
                parsed = urllib.parse.urlsplit(self.path)
                query = urllib.parse.parse_qs(parsed.query, keep_blank_values=True)
                key_vals = query.get("api_key", [])
                if len(key_vals) != 1 or not secrets.compare_digest(
                    key_vals[0], fixture._expected_api_key
                ):
                    self._reject(
                        401,
                        "Invalid API key",
                        counter_key="unauthorized_requests",
                    )
                    return

                if parsed.path != TMDB_EXPECTED_ENDPOINT:
                    self._reject(
                        404,
                        "Not found",
                        counter_key="not_found_requests",
                    )
                    return

                if query.get("language") != [TMDB_EXPECTED_LANGUAGE] or query.get(
                    "append_to_response"
                ) != [TMDB_EXPECTED_APPEND]:
                    self._reject(400, "Unexpected query parameters")
                    return

                with fixture._lock:
                    fixture._counters["total_requests"] += 1
                    fixture._counters["valid_requests"] += 1

                self._send_json(
                    200,
                    {
                        "id": TARGET_MEDIA_ID,
                        "title": f"Synthetic Teleseerr Movie {TARGET_MEDIA_ID}",
                        "release_date": "2026-01-15",
                        "poster_path": f"/synthetic{TARGET_MEDIA_ID}.jpg",
                        "external_ids": {
                            "imdb_id": "tt9900001",
                            "tvdb_id": None,
                        },
                    },
                )

            def _reject_method(self):
                self._reject(405, "Method not allowed")

            do_POST = _reject_method
            do_PUT = _reject_method
            do_DELETE = _reject_method
            do_PATCH = _reject_method
            do_HEAD = _reject_method

        self._server = http.server.ThreadingHTTPServer((HOST, 0), Handler)
        self._server.daemon_threads = True
        bound_host, bound_port = self._server.server_address
        assert bound_host == HOST and bound_port > 0, "TMDB fixture must bind literal 127.0.0.1"
        self.port = bound_port
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    @property
    def base_url(self):
        return f"http://{HOST}:{self.port}/3"

    def snapshot(self):
        with self._lock:
            return dict(self._counters)

    def reset_counters(self):
        with self._lock:
            self._counters = {
                "total_requests": 0,
                "valid_requests": 0,
                "rejected_requests": 0,
                "unauthorized_requests": 0,
                "not_found_requests": 0,
                "last_error_status": None,
            }

    def close(self):
        try:
            self._server.shutdown()
        finally:
            self._server.server_close()
            self._thread.join(timeout=5)

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        self.close()
        return False


def write_teleseerr_config(
    profile_root,
    port,
    auth_token,
    seerr_key,
    db_path,
    *,
    tmdb_api_key=None,
    tmdb_base_url=None,
    media_movies=False,
    seerr_compat_numeric_ids=False,
):
    """Write isolated Monarr config and inject [web] / [media] settings when provided."""
    config_path = vrs.write_request_session_config(
        profile_root, port, auth_token, seerr_key, db_path
    )
    raw_toml = config_path.read_text(encoding="utf-8")
    modified = False
    if seerr_compat_numeric_ids:
        assert "\n[web]\n" in raw_toml, "expected [web] section in generated config"
        raw_toml = raw_toml.replace(
            "\n[web]\n",
            "\n[web]\nseerr_compat_numeric_ids=true\n",
            1,
        )
        modified = True
    if media_movies:
        assert "\nmedia_movies=false\n" in raw_toml, "expected media_movies=false in generated config"
        raw_toml = raw_toml.replace("\nmedia_movies=false\n", "\nmedia_movies=true\n", 1)
        modified = True
    media_lines = []
    if tmdb_api_key is not None:
        assert isinstance(tmdb_api_key, str) and tmdb_api_key.strip(), "tmdb_api_key must be non-empty"
        media_lines.append(f'tmdb_api_key="{tmdb_api_key}"')
    if tmdb_base_url is not None:
        parsed = urllib.parse.urlsplit(tmdb_base_url)
        assert parsed.scheme == "http" and parsed.hostname == HOST and parsed.port, (
            "tmdb_base_url must use explicit literal 127.0.0.1"
        )
        media_lines.append(f'tmdb_base_url="{tmdb_base_url}"')
    if media_lines:
        assert "\n[media]\n" in raw_toml, "expected [media] section in generated config"
        raw_toml = raw_toml.replace(
            "\n[media]\n",
            "\n[media]\n" + "\n".join(media_lines) + "\n",
            1,
        )
        modified = True
    if modified:
        config_path.write_text(raw_toml, encoding="utf-8")
        os.chmod(config_path, 0o600)
    return config_path


def assert_tmdb_fixture_rejects_invalid(tmdb_fixture, wrong_tmdb_key):
    """Verify loopback TMDB fixture rejects wrong key, wrong ID, and wrong path."""
    valid_key = tmdb_fixture._expected_api_key
    checks = (
        (
            "wrong_tmdb_key",
            f"/3/movie/{TARGET_MEDIA_ID}?api_key={wrong_tmdb_key}&language={TMDB_EXPECTED_LANGUAGE}&append_to_response={TMDB_EXPECTED_APPEND}",
            401,
        ),
        (
            "wrong_movie_id",
            f"/3/movie/990002?api_key={valid_key}&language={TMDB_EXPECTED_LANGUAGE}&append_to_response={TMDB_EXPECTED_APPEND}",
            404,
        ),
        (
            "wrong_media_path",
            f"/3/tv/{TARGET_MEDIA_ID}?api_key={valid_key}&language={TMDB_EXPECTED_LANGUAGE}&append_to_response={TMDB_EXPECTED_APPEND}",
            404,
        ),
    )
    for label, path, expected_status in checks:
        conn = http.client.HTTPConnection(HOST, tmdb_fixture.port, timeout=5)
        try:
            conn.request("GET", path)
            resp = conn.getresponse()
            resp.read()
            assert resp.status == expected_status, (
                f"FAIL phase=tmdb_fixture_self_check check={label} http_status={resp.status} expected={expected_status}"
            )
        finally:
            conn.close()

    snap = tmdb_fixture.snapshot()
    assert snap == {
        "total_requests": 3,
        "valid_requests": 0,
        "rejected_requests": 3,
        "unauthorized_requests": 1,
        "not_found_requests": 2,
        "last_error_status": 404,
    }, f"FAIL phase=tmdb_fixture_self_check unexpected_counters={snap}"
    tmdb_fixture.reset_counters()


def assert_diagnostic_sanitization():
    """Regression check for finite createRequest error enum and fetch error class sanitization."""
    for code in ALLOWED_CREATE_ERRORS:
        assert sanitize_create_error(code) == code
        assert sanitize_create_error(code.lower()) == code
    assert sanitize_create_error(None) is None
    assert sanitize_create_error("") is None
    assert sanitize_create_error("http://127.0.0.1:8787/seerr?apikey=secret") == "UNKNOWN"
    assert sanitize_create_error({"raw": "payload"}) == "UNKNOWN"

    for err_cls in ALLOWED_FETCH_ERROR_CLASSES:
        assert sanitize_fetch_error_class(err_cls) == err_cls
    assert sanitize_fetch_error_class(None) is None
    assert sanitize_fetch_error_class("arbitrary_text") == "unsupported_response"

    msg = format_harness_failure(
        "boot1_createRequest",
        {
            "ok": True,
            "httpStatus": 403,
            "fetchErrorClass": "auth",
            "result": {"success": False, "error": "NO_PERMISSION"},
        },
        0,
        default_error_label="success_false",
    )
    assert msg == (
        "phase=boot1_createRequest rc=0 http_status=403 "
        "error_label=NO_PERMISSION fetch_error_class=auth"
    ), f"unexpected formatted failure: {msg}"

    err = build_harness_failure(
        "boot1_createRequest",
        {
            "ok": True,
            "httpStatus": 403,
            "fetchErrorClass": "auth",
            "result": {"success": False, "error": "NO_PERMISSION"},
        },
        0,
        default_error_label="success_false",
    )
    assert isinstance(err, SanitizedHarnessFailure)
    assert err.format_line() == (
        "FAIL phase=boot1_createRequest rc=0 http_status=403 "
        "error_label=NO_PERMISSION fetch_error_class=auth"
    )

    secret_err = build_harness_failure(
        "boot1_createRequest",
        {
            "ok": False,
            "httpStatus": 500,
            "fetchErrorClass": "http://127.0.0.1/secret",
            "errorName": "Error",
            "result": {"success": False, "error": "http://127.0.0.1/?apikey=supersecret"},
        },
        1,
        default_error_label="Error",
    )
    line = secret_err.format_line()
    assert "supersecret" not in line and "127.0.0.1" not in line
    assert line == (
        "FAIL phase=boot1_createRequest rc=1 http_status=500 "
        "error_label=UNKNOWN fetch_error_class=unsupported_response"
    )


def assert_fetch_tap_and_error_sanitization(node_bin):
    """Regression check for transparent loopback fetch tap, unmodified Response, and error enum sanitization."""
    tap_root = Path(tempfile.mkdtemp(prefix="monarr-p08e-fetchtap-")).resolve()
    os.chmod(tap_root, 0o700)

    class TapTestHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            return

        def do_POST(self):
            body = json.dumps({"error": "secret-payload-should-not-leak"}).encode("utf-8")
            self.send_response(403)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

    server = http.server.ThreadingHTTPServer((HOST, 0), TapTestHandler)
    server.daemon_threads = True
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        port = server.server_address[1]
        for sub in ("seerr", "tmp", "home"):
            sub_dir = tap_root / sub
            sub_dir.mkdir(mode=0o700, exist_ok=True)
            os.chmod(sub_dir, 0o700)
        (tap_root / "package.json").write_text(
            json.dumps({"type": "module", "private": True}, indent=2) + "\n",
            encoding="utf-8",
        )
        (tap_root / "config.js").write_text(CONFIG_JS, encoding="utf-8")
        (tap_root / "logger.js").write_text(LOGGER_JS, encoding="utf-8")
        (tap_root / "harness.mjs").write_text(HARNESS_MJS, encoding="utf-8")
        (tap_root / "seerr" / "client.ts").write_text(
            """import { config } from "../config.js";

export async function createRequest(input: { mediaType: string; mediaId: number }) {
  if (input.mediaId === 103) {
    await fetch("http://example.com/blocked");
    return { success: true };
  }
  const resp = await fetch(`${config.SEERR_URL}/api/v1/request`, { method: "POST" });
  const body = await resp.json();
  if (resp.status !== 403 || body?.error !== "secret-payload-should-not-leak") {
    throw new Error("tap modified response");
  }
  if (input.mediaId === 102) {
    return { success: false, error: "http://127.0.0.1/leaked-payload" };
  }
  return { success: false, error: "NO_PERMISSION" };
}

export async function getRequest(_id: string) {
  return null;
}

export async function getRequests(_opts: { take: number; skip: number; sort: string }) {
  return { pageInfo: null, results: [] };
}
""",
            encoding="utf-8",
        )
        tap_secrets = ["secret-payload-should-not-leak", "leaked-payload", str(tap_root)]
        children = []

        rc1, out1 = run_node_harness(
            node_bin, tap_root, port, "tap-key", tap_secrets, children, "create", 101
        )
        assert rc1 == 0 and out1.get("ok") is True
        assert out1.get("httpStatus") == 403
        assert out1.get("fetchErrorClass") == "auth"
        assert out1["result"]["success"] is False
        assert out1["result"]["error"] == "NO_PERMISSION"

        rc2, out2 = run_node_harness(
            node_bin, tap_root, port, "tap-key", tap_secrets, children, "create", 102
        )
        assert rc2 == 0 and out2.get("ok") is True
        assert out2.get("httpStatus") == 403
        assert out2.get("fetchErrorClass") == "auth"
        assert out2["result"]["success"] is False
        assert out2["result"]["error"] == "UNKNOWN"

        rc3, out3 = run_node_harness(
            node_bin, tap_root, port, "tap-key", tap_secrets, children, "create", 103
        )
        assert rc3 != 0 and out3.get("ok") is False
        assert out3.get("fetchErrorClass") == "auth"
    finally:
        try:
            server.shutdown()
        finally:
            server.server_close()
            thread.join(timeout=5)
        vb.cleanup_tempdir(tap_root)


def assert_misconfig_no_tmdb_lookup(
    binary,
    node_bin,
    pkg_dir,
    root,
    env,
    cwd_dir,
    active_children,
    tmdb_fixture,
    auth_token,
    seerr_key,
    base_secrets,
):
    """Verify missing media.tmdb_api_key fails closed without contacting TMDB or external hosts."""
    misconfig_root = root / "misconfig"
    misconfig_root.mkdir(mode=0o700)
    os.chmod(misconfig_root, 0o700)
    misconfig_db = misconfig_root / "data" / "monarr.db"
    misconfig_port = vb.free_loopback_port()
    cfg = write_teleseerr_config(
        misconfig_root,
        misconfig_port,
        auth_token,
        seerr_key,
        misconfig_db,
        tmdb_api_key=None,
        tmdb_base_url=tmdb_fixture.base_url,
    )
    proc = vb.boot_monarr(binary, cfg, misconfig_port, env, cwd_dir, active_children)
    try:
        secrets_list = list(base_secrets) + [str(misconfig_root), str(misconfig_db)]
        rc_create, out_create = run_node_harness(
            node_bin,
            pkg_dir,
            misconfig_port,
            seerr_key,
            secrets_list,
            active_children,
            "create",
            TARGET_MEDIA_ID,
        )
        if (
            rc_create == 0
            and out_create.get("ok") is True
            and (out_create.get("result") or {}).get("success") is True
        ):
            raise_harness_failure(
                "boot0_misconfig_unexpected_success",
                out_create,
                rc_create,
                default_error_label="unexpected_success",
            )
        snap = tmdb_fixture.snapshot()
        assert snap["total_requests"] == 0, (
            f"FAIL phase=misconfig_no_lookup total_requests={snap['total_requests']} "
            f"last_error_status={snap['last_error_status']}"
        )
    finally:
        vb.stop_monarr(proc, active_children)
    print("PASS boot0_misconfig_no_tmdb_lookup", flush=True)


def assert_denied_loopback_tmdb_no_lookup(
    binary,
    node_bin,
    pkg_dir,
    root,
    env,
    cwd_dir,
    active_children,
    tmdb_fixture,
    auth_token,
    seerr_key,
    tmdb_api_key,
    base_secrets,
):
    """Verify loopback TMDB base URL is denied (403 NO_PERMISSION) with zero upstream lookups."""
    denied_root = root / "loopback_denied"
    denied_root.mkdir(mode=0o700)
    os.chmod(denied_root, 0o700)
    denied_db = denied_root / "data" / "monarr.db"
    denied_port = vb.free_loopback_port()
    cfg = write_teleseerr_config(
        denied_root,
        denied_port,
        auth_token,
        seerr_key,
        denied_db,
        tmdb_api_key=tmdb_api_key,
        tmdb_base_url=tmdb_fixture.base_url,
    )
    proc = vb.boot_monarr(binary, cfg, denied_port, env, cwd_dir, active_children)
    try:
        secrets_list = list(base_secrets) + [str(denied_root), str(denied_db)]
        rc_create, out_create = run_node_harness(
            node_bin,
            pkg_dir,
            denied_port,
            seerr_key,
            secrets_list,
            active_children,
            "create",
            TARGET_MEDIA_ID,
        )
        if not (rc_create == 0 and out_create.get("ok") is True):
            raise_harness_failure("loopback_denied_create", out_create, rc_create)
        if out_create.get("httpStatus") != 403:
            raise_harness_failure(
                "loopback_denied_http_status",
                out_create,
                rc_create,
                default_error_label="unexpected_status",
            )
        if out_create.get("fetchErrorClass") != "auth":
            raise_harness_failure(
                "loopback_denied_error_class",
                out_create,
                rc_create,
                default_error_label="unexpected_error_class",
            )
        res = out_create.get("result") or {}
        if res.get("success") is not False or res.get("error") != "NO_PERMISSION":
            raise_harness_failure(
                "loopback_denied_error_code",
                out_create,
                rc_create,
                default_error_label="unexpected_result",
            )
        snap = tmdb_fixture.snapshot()
        assert snap["total_requests"] == 0, (
            f"FAIL phase=loopback_denied_no_lookup total_requests={snap['total_requests']} "
            f"last_error_status={snap['last_error_status']}"
        )
    finally:
        vb.stop_monarr(proc, active_children)
    print("PASS boot_denied_loopback_tmdb_no_lookup", flush=True)


def validate_privileged_library_item_response(
    raw_bytes, expected_media_root, secrets_and_paths, pre_removal_secrets
):
    """Validate original bytes, confine admin root_path to media root, strip it, and check remaining bytes."""
    vb.assert_no_leaks(raw_bytes, pre_removal_secrets)
    created_item = json.loads(raw_bytes.decode("utf-8"))
    assert isinstance(created_item, dict), "expected JSON object from admin library create"
    assert "root_path" in created_item, "expected admin library response to include root_path"
    raw_root_path = created_item.pop("root_path")
    assert isinstance(raw_root_path, str) and raw_root_path.strip(), (
        "expected non-empty string root_path"
    )
    root_path_obj = Path(raw_root_path)
    assert root_path_obj.is_absolute(), "admin root_path must be absolute"
    assert ".." not in root_path_obj.parts, "admin root_path must not contain traversal segments"
    assert not root_path_obj.is_symlink(), "admin root_path must not be a symlink"
    expected_root = Path(expected_media_root).resolve()
    resolved_root = root_path_obj.resolve()
    assert resolved_root == expected_root or expected_root in resolved_root.parents, (
        "admin root_path escaped dedicated disposable media directory"
    )
    remaining_bytes = json.dumps(created_item).encode("utf-8")
    vb.assert_no_leaks(remaining_bytes, secrets_and_paths)
    return created_item


def assert_admin_library_root_path_validation():
    """Regression check for privileged admin root_path confinement, stripping, and leak checks."""
    reg_root = Path(tempfile.mkdtemp(prefix="monarr-p08e-rootcheck-")).resolve()
    os.chmod(reg_root, 0o700)
    try:
        movie_root = reg_root / "movies"
        tv_root = reg_root / "tv"
        data_dir = reg_root / "data"
        db_path = data_dir / "monarr.db"
        for folder in (movie_root, tv_root, data_dir):
            folder.mkdir(mode=0o700, exist_ok=True)
            os.chmod(folder, 0o700)

        secret_val = "reg-secret-token-value"
        all_secrets = [secret_val, str(reg_root), str(db_path)]
        pre_removal_secrets = [secret_val, str(db_path), str(data_dir)]

        # Positive cases: exact movie_root and subdirectory inside movie_root.
        for valid_root in (str(movie_root), str(movie_root / "Synthetic Movie (2026)")):
            payload = json.dumps(
                {
                    "id": "item-1",
                    "kind": "movie",
                    "title": "Synthetic Movie",
                    "root_path": valid_root,
                }
            ).encode("utf-8")
            parsed = validate_privileged_library_item_response(
                payload, movie_root, all_secrets, pre_removal_secrets
            )
            assert "root_path" not in parsed
            assert parsed["id"] == "item-1" and parsed["title"] == "Synthetic Movie"

        # Negative cases: missing, wrong type, wrong directory, traversal, symlink escape, and leaks.
        escape_link = movie_root / "escape_link"
        escape_link.symlink_to(data_dir)
        outside_dir = Path("/tmp/monarr-outside-media-root")

        bad_cases = [
            {"id": "item-1", "kind": "movie", "title": "Missing root_path"},
            {"id": "item-1", "kind": "movie", "title": "None root_path", "root_path": None},
            {"id": "item-1", "kind": "movie", "title": "Empty root_path", "root_path": ""},
            {"id": "item-1", "kind": "movie", "title": "Sandbox root", "root_path": str(reg_root)},
            {"id": "item-1", "kind": "movie", "title": "Wrong media dir", "root_path": str(tv_root)},
            {"id": "item-1", "kind": "movie", "title": "Data dir", "root_path": str(data_dir)},
            {"id": "item-1", "kind": "movie", "title": "DB path", "root_path": str(db_path)},
            {"id": "item-1", "kind": "movie", "title": "Outside dir", "root_path": str(outside_dir)},
            {"id": "item-1", "kind": "movie", "title": "Relative path", "root_path": "movies/sub"},
            {
                "id": "item-1",
                "kind": "movie",
                "title": "Traversal path",
                "root_path": f"{movie_root}/../data",
            },
            {
                "id": "item-1",
                "kind": "movie",
                "title": "Symlink escape",
                "root_path": str(escape_link),
            },
            {
                "id": "item-1",
                "kind": "movie",
                "title": "Secret in root_path",
                "root_path": str(movie_root / secret_val),
            },
            {
                "id": "item-1",
                "kind": "movie",
                "title": f"Leak in title {reg_root}",
                "root_path": str(movie_root),
            },
        ]
        for bad_obj in bad_cases:
            raw_bad = json.dumps(bad_obj).encode("utf-8")
            failed = False
            try:
                validate_privileged_library_item_response(
                    raw_bad, movie_root, all_secrets, pre_removal_secrets
                )
            except AssertionError:
                failed = True
            assert failed, f"expected rejection for invalid admin library payload: {bad_obj.get('title')}"
    finally:
        vb.cleanup_tempdir(reg_root)


def provision_native_movie_catalog_item(
    port,
    auth_token,
    media_id,
    title,
    secrets_and_paths,
    *,
    expected_media_root,
    pre_removal_secrets,
):
    """Provision a disposable Monarr movie catalog item via the admin library API."""
    headers = {
        "Authorization": f"Bearer {auth_token}",
        "Content-Type": "application/json",
    }
    body = json.dumps(
        {
            "kind": "movie",
            "title": title,
            "year": 2026,
            "external_id": f"tmdb:{media_id}",
            "tmdb_id": media_id,
            "monitored": True,
        }
    ).encode("utf-8")
    status, data, _ = vb.raw_http(
        port, "POST", "/api/v1/library", body=body, headers=headers
    )
    if status != 201:
        msg = vrs.format_http_failure("POST", "/api/v1/library", status, (201,))
        print(msg, flush=True)
        raise AssertionError(msg)
    created_item = validate_privileged_library_item_response(
        data, expected_media_root, secrets_and_paths, pre_removal_secrets
    )
    assert isinstance(created_item, dict) and created_item.get("id"), (
        "expected created catalog item id"
    )
    assert created_item.get("kind") == "movie"
    assert created_item.get("external_id") == f"tmdb:{media_id}"
    meta = created_item.get("metadata_json") or {}
    assert meta.get("tmdb_id") == media_id
    return created_item


def assert_admin_library_denied(
    port, headers, expected_status, all_secrets, *, forbidden_ids=()
):
    """Verify GET /api/v1/library returns the exact expected denial status without leaks."""
    status, denied_body, denied_headers = vrs.http_json(
        port,
        "GET",
        "/api/v1/library",
        all_secrets,
        headers=headers,
        expected=(expected_status,),
        route_template="/api/v1/library",
    )
    assert status == expected_status
    vb.assert_no_leaks(json.dumps(denied_headers).encode("utf-8"), all_secrets)
    assert not isinstance(denied_body, list), "denied /api/v1/library must not return a list"
    if isinstance(denied_body, dict):
        for forbidden_key in ("root_path", "path", "id", "requestId", "results", "items"):
            assert forbidden_key not in denied_body, (
                f"denied /api/v1/library exposed {forbidden_key}"
            )
    if denied_body is not None:
        serialized = json.dumps(denied_body)
        for forbidden_id in forbidden_ids:
            if forbidden_id is not None and len(str(forbidden_id)) >= 4:
                assert str(forbidden_id) not in serialized, (
                    "denied /api/v1/library exposed forbidden ID"
                )


def assert_admin_library_denial_statuses():
    """Regression check for exact per-auth /api/v1/library denial statuses (401 vs 403) and leak guards."""
    seerr_key = "reg-seerr-key-value"
    session_token = "reg-session-token-value"
    leaked_path = "/tmp/monarr-reg-secret-path"
    forbidden_req_id = "req-990001"
    secrets_list = [seerr_key, session_token, leaked_path]
    mode = {"leak": None}

    class DenialHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            return

        def do_GET(self):
            if self.path != "/api/v1/library":
                self.send_response(404)
                self.end_headers()
                return
            api_key = self.headers.get("X-Api-Key")
            cookie = self.headers.get("Cookie", "")
            if api_key == seerr_key:
                status, payload = 401, {"error": "unauthorized"}
            elif cookie == f"monarr_session={session_token}":
                status, payload = 403, {"error": "forbidden"}
            else:
                status, payload = 401, {"error": "unauthorized"}

            if mode["leak"] == "path":
                payload = {"error": f"denied at {leaked_path}"}
            elif mode["leak"] == "cred":
                payload = {"error": f"bad token {session_token}"}
            elif mode["leak"] == "id":
                payload = {"error": "forbidden", "id": forbidden_req_id}

            body = json.dumps(payload).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)

    server = http.server.ThreadingHTTPServer((HOST, 0), DenialHandler)
    server.daemon_threads = True
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        port = server.server_address[1]
        assert_admin_library_denied(
            port,
            {"X-Api-Key": seerr_key},
            401,
            secrets_list,
            forbidden_ids=(forbidden_req_id,),
        )
        assert_admin_library_denied(
            port,
            {"Cookie": f"monarr_session={session_token}"},
            403,
            secrets_list,
            forbidden_ids=(forbidden_req_id,),
        )

        # Reject swapped statuses: neither auth type may accept the other's status.
        for headers, wrong_status in (
            ({"X-Api-Key": seerr_key}, 403),
            ({"Cookie": f"monarr_session={session_token}"}, 401),
        ):
            failed = False
            try:
                with contextlib.redirect_stdout(io.StringIO()):
                    assert_admin_library_denied(
                        port, headers, wrong_status, secrets_list
                    )
            except AssertionError:
                failed = True
            assert failed, f"expected rejection when expecting HTTP {wrong_status}"

        # Reject path, credential, and ID leaks in denial payloads.
        for leak_mode in ("path", "cred", "id"):
            mode["leak"] = leak_mode
            failed = False
            try:
                assert_admin_library_denied(
                    port,
                    {"Cookie": f"monarr_session={session_token}"},
                    403,
                    secrets_list,
                    forbidden_ids=(forbidden_req_id,),
                )
            except AssertionError:
                failed = True
            assert failed, f"expected leak guard to reject {leak_mode} exposure"
    finally:
        try:
            server.shutdown()
        finally:
            server.server_close()
            thread.join(timeout=5)


def assert_unprivileged_readers_no_leaks(port, seerr_key, fixture, created_id, all_secrets):
    """Verify Teleseerr and unprivileged session readers never receive secrets or sandbox/DB paths."""
    _, detail, _ = vrs.http_json(
        port,
        "GET",
        f"/seerr/api/v1/request/{created_id}",
        all_secrets,
        headers={"X-Api-Key": seerr_key},
        expected=(200,),
        route_template="/seerr/api/v1/request/{id}",
    )
    assert isinstance(detail, dict)
    assert "root_path" not in detail
    assert "root_path" not in (detail.get("media") or {})

    _, listing, _ = vrs.http_json(
        port,
        "GET",
        "/seerr/api/v1/request?take=10&skip=0&sort=added",
        all_secrets,
        headers={"X-Api-Key": seerr_key},
        expected=(200,),
        route_template="/seerr/api/v1/request",
    )
    assert isinstance(listing, dict) and isinstance(listing.get("results"), list)

    alice_sess = fixture["alice"]["session"]
    _, alice_list, _ = vrs.http_json(
        port,
        "GET",
        "/seerr/api/v1/request?take=20&skip=0&filter=all",
        all_secrets,
        headers={"Cookie": f"monarr_session={alice_sess}"},
        expected=(200,),
        route_template="/seerr/api/v1/request",
    )
    assert isinstance(alice_list, dict) and isinstance(alice_list.get("results"), list)

    forbidden_ids = (
        created_id,
        fixture["alice"]["user"].get("id"),
        fixture["bob"]["user"].get("id"),
        fixture.get("service_req_id"),
    )
    # Unprivileged readers must be denied admin library access with exact per-auth statuses and no leaks:
    # X-Api-Key Seerr => HTTP 401, valid requester-session Cookie => HTTP 403.
    for headers, expected_status in (
        ({"X-Api-Key": seerr_key}, 401),
        ({"Cookie": f"monarr_session={alice_sess}"}, 403),
    ):
        assert_admin_library_denied(
            port,
            headers,
            expected_status,
            all_secrets,
            forbidden_ids=forbidden_ids,
        )

    # Reset loopback auth-failure tracking after negative 401/403 checks.
    vrs.http_json(
        port,
        "GET",
        "/seerr/api/v1/request/count",
        all_secrets,
        headers={"X-Api-Key": seerr_key},
        expected=(200,),
        route_template="/seerr/api/v1/request/count",
    )


def is_valid_seerr_numeric_id(value):
    """Return True iff value is a positive integer within JS safe-integer range."""
    return (
        isinstance(value, int)
        and not isinstance(value, bool)
        and 1 <= value <= JS_MAX_SAFE_INTEGER
    )


def assert_seerr_numeric_id(value, *, context="requestId"):
    """Assert value is a positive JS-safe integer Seerr request ID."""
    assert is_valid_seerr_numeric_id(value), (
        f"FAIL phase={context} expected positive integer <= {JS_MAX_SAFE_INTEGER}, "
        f"got type={type(value).__name__}"
    )


def assert_numeric_id_validation():
    """Regression check for Seerr numeric request ID validation bounds and types."""
    for valid_id in (1, 42, JS_MAX_SAFE_INTEGER):
        assert is_valid_seerr_numeric_id(valid_id)
        assert_seerr_numeric_id(valid_id, context="regression_valid")

    for invalid_id in (
        0,
        -1,
        JS_MAX_SAFE_INTEGER + 1,
        True,
        False,
        "1",
        "uuid-123",
        None,
        1.5,
    ):
        assert not is_valid_seerr_numeric_id(invalid_id)
        failed = False
        try:
            assert_seerr_numeric_id(invalid_id, context="regression_invalid")
        except AssertionError:
            failed = True
        assert failed, f"expected rejection for invalid numeric id {invalid_id!r}"


def describe_id_shape(request_id):
    """Document returned ID shape, noting non-numeric strings vs TS `number` type."""
    if isinstance(request_id, str):
        if request_id.isdigit():
            return "numeric_string"
        return "nonnumeric_string_vs_ts_number"
    if isinstance(request_id, int) and not isinstance(request_id, bool):
        return "number"
    return type(request_id).__name__


def assert_created_identity_in_detail_and_pagination(
    node_bin,
    pkg_dir,
    port,
    seerr_key,
    secrets_and_paths,
    active_children,
    created_id,
    media_id,
    expected_status,
    *,
    numeric_ids=False,
):
    """Prove created identity across detail and paginated getRequests(sort='added')."""
    if numeric_ids:
        assert_seerr_numeric_id(created_id, context="detail_created_id")
    rc, detail_out = run_node_harness(
        node_bin, pkg_dir, port, seerr_key, secrets_and_paths, active_children, "detail", created_id
    )
    if not (rc == 0 and detail_out.get("ok") is True):
        raise_harness_failure("getRequest_detail", detail_out, rc)
    detail = detail_out["result"]
    assert detail is not None, "getRequest returned null"
    if numeric_ids:
        assert detail.get("idType") == "number", (
            f"expected JS number idType in getRequest, got {detail.get('idType')}"
        )
        assert_seerr_numeric_id(detail.get("id"), context="getRequest_detail_id")
    assert detail["id"] == created_id
    assert detail["type"] == "movie"
    assert detail["status"] == expected_status
    assert detail["mediaType"] == "movie"
    assert detail["tmdbId"] == media_id

    # Paginate all 5 requests (4 fixture + 1 created) with take=2, sort='added' (sortDirection=desc).
    seen_ids = []
    matched_listing_item = None
    for skip, expected_page, expected_len in ((0, 1, 2), (2, 2, 2), (4, 3, 1), (6, 4, 0)):
        rc, list_out = run_node_harness(
            node_bin,
            pkg_dir,
            port,
            seerr_key,
            secrets_and_paths,
            active_children,
            "list",
            2,
            skip,
        )
        if not (rc == 0 and list_out.get("ok") is True):
            raise_harness_failure("getRequests_list", list_out, rc)
        page_info = list_out["result"]["pageInfo"]
        results = list_out["result"]["results"]
        assert page_info == {
            "page": expected_page,
            "pages": 3,
            "pageSize": 2,
            "results": 5,
        }, f"unexpected pageInfo at skip={skip}: {page_info}"
        assert len(results) == expected_len, f"unexpected page length at skip={skip}"
        for item in results:
            if numeric_ids:
                assert item.get("idType") == "number", (
                    f"expected JS number idType in getRequests, got {item.get('idType')}"
                )
                assert_seerr_numeric_id(item.get("id"), context="getRequests_list_id")
            seen_ids.append(item["id"])
            if item["id"] == created_id:
                matched_listing_item = item

    assert len(seen_ids) == 5 and len(set(seen_ids)) == 5, "pagination yielded duplicates or missing items"
    assert matched_listing_item is not None, "created request missing from paginated listing"
    assert matched_listing_item == detail


def assert_wrong_key_fails(
    node_bin, pkg_dir, port, seerr_key, wrong_key, secrets_and_paths, active_children, created_id
):
    """Verify wrong SEERR_API_KEY fails on createRequest, getRequest, and getRequests without mutating state."""
    # Interleave a valid key request after each 401 to avoid triggering auth throttling.
    rc_create, out_create = run_node_harness(
        node_bin, pkg_dir, port, wrong_key, secrets_and_paths, active_children, "create", 990002
    )
    assert not (rc_create == 0 and out_create.get("result", {}).get("success") is True), (
        "createRequest unexpectedly succeeded with wrong key"
    )
    vrs.http_json(
        port,
        "GET",
        "/seerr/api/v1/request/count",
        secrets_and_paths,
        headers={"X-Api-Key": seerr_key},
        expected=(200,),
        route_template="/seerr/api/v1/request/count",
    )

    rc_detail, out_detail = run_node_harness(
        node_bin, pkg_dir, port, wrong_key, secrets_and_paths, active_children, "detail", created_id
    )
    assert rc_detail != 0 or out_detail.get("ok") is not True or out_detail.get("result") is None, (
        "getRequest unexpectedly succeeded with wrong key"
    )
    vrs.http_json(
        port,
        "GET",
        "/seerr/api/v1/request/count",
        secrets_and_paths,
        headers={"X-Api-Key": seerr_key},
        expected=(200,),
        route_template="/seerr/api/v1/request/count",
    )

    rc_list, out_list = run_node_harness(
        node_bin, pkg_dir, port, wrong_key, secrets_and_paths, active_children, "list", 5, 0
    )
    assert (
        rc_list != 0
        or out_list.get("ok") is not True
        or not (out_list.get("result") or {}).get("results")
    ), "getRequests unexpectedly succeeded with wrong key"

    # Confirm with valid key that count remained 5 and loopback auth-failure counter resets cleanly.
    rc_check, out_check = run_node_harness(
        node_bin, pkg_dir, port, seerr_key, secrets_and_paths, active_children, "list", 5, 0
    )
    assert rc_check == 0 and out_check.get("ok") is True
    assert out_check["result"]["pageInfo"]["results"] == 5


def assert_boot2_numeric_lifecycle_and_decisions(
    node_bin,
    pkg_dir,
    port,
    auth_token,
    seerr_key,
    secrets_and_paths,
    active_children,
    tmdb_fixture,
    created_id,
    target_media_id,
    created_status,
):
    """Verify X-Api-Key/Bearer-only decision denials, dual-auth decline, 409 approve conflict, and re-create."""
    assert_seerr_numeric_id(created_id, context="boot2_decision_created_id")

    # 1. X-Api-Key alone has no decision rights (403 on decline and approve).
    for action in ("decline", "approve"):
        vrs.http_json(
            port,
            "POST",
            f"/seerr/api/v1/request/{created_id}/{action}",
            secrets_and_paths,
            headers={"X-Api-Key": seerr_key},
            expected=(403,),
            route_template=f"/seerr/api/v1/request/{{id}}/{action}",
        )
    # Reset loopback auth-failure tracking after negative 403 checks.
    vrs.http_json(
        port,
        "GET",
        "/seerr/api/v1/request/count",
        secrets_and_paths,
        headers={"X-Api-Key": seerr_key},
        expected=(200,),
        route_template="/seerr/api/v1/request/count",
    )

    # 1b. Bearer auth_token alone fails Seerr compat gate (401 on decline and approve).
    for action in ("decline", "approve"):
        vrs.http_json(
            port,
            "POST",
            f"/seerr/api/v1/request/{created_id}/{action}",
            secrets_and_paths,
            headers={"Authorization": f"Bearer {auth_token}"},
            expected=(401,),
            route_template=f"/seerr/api/v1/request/{{id}}/{action}",
        )
        # Interleave a valid key request after each 401 to avoid triggering auth throttling.
        vrs.http_json(
            port,
            "GET",
            "/seerr/api/v1/request/count",
            secrets_and_paths,
            headers={"X-Api-Key": seerr_key},
            expected=(200,),
            route_template="/seerr/api/v1/request/count",
        )

    # Confirm created_id is still pending via real Teleseerr getRequest.
    rc_pre, out_pre = run_node_harness(
        node_bin, pkg_dir, port, seerr_key, secrets_and_paths, active_children, "detail", created_id
    )
    if not (rc_pre == 0 and out_pre.get("ok") is True):
        raise_harness_failure("boot2_pre_decline_getRequest", out_pre, rc_pre)
    pre_detail = out_pre["result"]
    assert pre_detail is not None
    assert pre_detail["id"] == created_id and pre_detail.get("idType") == "number"
    assert pre_detail["status"] == created_status

    # 2. Authenticated Monarr admin with Seerr compat key (X-Api-Key + Bearer auth_token) declines the pending integer id.
    _, declined_body, _ = vrs.http_json(
        port,
        "POST",
        f"/seerr/api/v1/request/{created_id}/decline",
        secrets_and_paths,
        headers={
            "X-Api-Key": seerr_key,
            "Authorization": f"Bearer {auth_token}",
        },
        expected=(200,),
        route_template="/seerr/api/v1/request/{id}/decline",
    )
    assert isinstance(declined_body, dict)
    assert declined_body.get("id") == created_id
    assert_seerr_numeric_id(declined_body.get("id"), context="boot2_decline_reply_id")
    assert declined_body.get("status") == 3

    # Verify declined state through real Teleseerr getRequest.
    rc_dec, out_dec = run_node_harness(
        node_bin, pkg_dir, port, seerr_key, secrets_and_paths, active_children, "detail", created_id
    )
    if not (rc_dec == 0 and out_dec.get("ok") is True):
        raise_harness_failure("boot2_post_decline_getRequest", out_dec, rc_dec)
    dec_detail = out_dec["result"]
    assert dec_detail is not None
    assert dec_detail["id"] == created_id and dec_detail.get("idType") == "number"
    assert dec_detail["status"] == 3
    assert dec_detail["tmdbId"] == target_media_id

    # 3. Try conflicting approval on declined request -> 409 Conflict.
    vrs.http_json(
        port,
        "POST",
        f"/seerr/api/v1/request/{created_id}/approve",
        secrets_and_paths,
        headers={
            "X-Api-Key": seerr_key,
            "Authorization": f"Bearer {auth_token}",
        },
        expected=(409,),
        route_template="/seerr/api/v1/request/{id}/approve",
    )

    # 4. Real client re-creates same title using existing catalog mapping with no extra provider.
    pre_recreate_snap = tmdb_fixture.snapshot()
    assert pre_recreate_snap["total_requests"] == 0, (
        f"FAIL phase=boot2_pre_recreate_tmdb_counter total_requests={pre_recreate_snap['total_requests']}"
    )
    rc_recreate, recreate_out = run_node_harness(
        node_bin, pkg_dir, port, seerr_key, secrets_and_paths, active_children, "create", target_media_id
    )
    if not (rc_recreate == 0 and recreate_out.get("ok") is True):
        raise_harness_failure("boot2_recreateRequest", recreate_out, rc_recreate)
    recreate_res = recreate_out["result"]
    if recreate_res.get("success") is not True:
        raise_harness_failure(
            "boot2_recreateRequest",
            recreate_out,
            rc_recreate,
            default_error_label="success_false",
        )
    recreated_id = recreate_res.get("requestId")
    if recreated_id is None or recreated_id == "":
        raise_harness_failure(
            "boot2_recreateRequest",
            recreate_out,
            rc_recreate,
            default_error_label="missing_request_id",
        )
    assert recreate_res.get("requestIdType") == "number", (
        f"expected JS number requestIdType on recreate, got {recreate_res.get('requestIdType')}"
    )
    assert_seerr_numeric_id(recreated_id, context="boot2_recreateRequest")
    assert recreated_id != created_id, "re-created request must receive a distinct pending ID"
    assert recreate_res.get("status") == 1, (
        f"expected re-created request status 1 (pending), got {recreate_res.get('status')}"
    )

    post_recreate_snap = tmdb_fixture.snapshot()
    assert post_recreate_snap["total_requests"] == 0, (
        f"FAIL phase=boot2_recreate_no_tmdb_lookup unexpected_counters={post_recreate_snap}"
    )

    # Verify re-created request is pending and original declined request is untouched.
    rc_new, out_new = run_node_harness(
        node_bin, pkg_dir, port, seerr_key, secrets_and_paths, active_children, "detail", recreated_id
    )
    if not (rc_new == 0 and out_new.get("ok") is True):
        raise_harness_failure("boot2_recreated_getRequest", out_new, rc_new)
    new_detail = out_new["result"]
    assert new_detail is not None
    assert new_detail["id"] == recreated_id and new_detail.get("idType") == "number"
    assert new_detail["status"] == 1
    assert new_detail["tmdbId"] == target_media_id

    rc_orig, out_orig = run_node_harness(
        node_bin, pkg_dir, port, seerr_key, secrets_and_paths, active_children, "detail", created_id
    )
    if not (rc_orig == 0 and out_orig.get("ok") is True):
        raise_harness_failure("boot2_original_untouched_getRequest", out_orig, rc_orig)
    orig_detail = out_orig["result"]
    assert orig_detail is not None
    assert orig_detail["id"] == created_id and orig_detail.get("idType") == "number"
    assert orig_detail["status"] == 3
    assert orig_detail["tmdbId"] == target_media_id

    print("PASS boot2_numeric_decisions_and_recreate", flush=True)
    return recreated_id


def assert_revoked_key_and_rotated_key(
    node_bin,
    pkg_dir,
    port,
    old_seerr_key,
    new_seerr_key,
    secrets_and_paths,
    active_children,
    created_id,
    recreated_id,
    target_media_id,
):
    """Verify revoked Seerr key is denied on all operations and rotated key succeeds."""
    # Interleave a valid rotated-key request after each 401 to avoid triggering auth throttling.
    rc_create, out_create = run_node_harness(
        node_bin, pkg_dir, port, old_seerr_key, secrets_and_paths, active_children, "create", 990002
    )
    assert not (rc_create == 0 and out_create.get("result", {}).get("success") is True), (
        "createRequest unexpectedly succeeded with revoked key"
    )
    assert out_create.get("httpStatus") == 401 and out_create.get("fetchErrorClass") == "auth"
    vrs.http_json(
        port,
        "GET",
        "/seerr/api/v1/request/count",
        secrets_and_paths,
        headers={"X-Api-Key": new_seerr_key},
        expected=(200,),
        route_template="/seerr/api/v1/request/count",
    )

    rc_detail, out_detail = run_node_harness(
        node_bin, pkg_dir, port, old_seerr_key, secrets_and_paths, active_children, "detail", recreated_id
    )
    assert rc_detail != 0 or out_detail.get("ok") is not True or out_detail.get("result") is None, (
        "getRequest unexpectedly succeeded with revoked key"
    )
    assert out_detail.get("httpStatus") == 401 and out_detail.get("fetchErrorClass") == "auth"
    vrs.http_json(
        port,
        "GET",
        "/seerr/api/v1/request/count",
        secrets_and_paths,
        headers={"X-Api-Key": new_seerr_key},
        expected=(200,),
        route_template="/seerr/api/v1/request/count",
    )

    rc_list, out_list = run_node_harness(
        node_bin, pkg_dir, port, old_seerr_key, secrets_and_paths, active_children, "list", 10, 0
    )
    assert (
        rc_list != 0
        or out_list.get("ok") is not True
        or not (out_list.get("result") or {}).get("results")
    ), "getRequests unexpectedly succeeded with revoked key"
    assert out_list.get("httpStatus") == 401 and out_list.get("fetchErrorClass") == "auth"

    # New key must succeed on detail and paginated listing, preserving both numeric IDs.
    for req_id, expected_status in ((created_id, 3), (recreated_id, 1)):
        rc_d, out_d = run_node_harness(
            node_bin, pkg_dir, port, new_seerr_key, secrets_and_paths, active_children, "detail", req_id
        )
        if not (rc_d == 0 and out_d.get("ok") is True):
            raise_harness_failure("boot3_rotated_key_getRequest", out_d, rc_d)
        d_res = out_d["result"]
        assert d_res is not None
        assert d_res["id"] == req_id and d_res.get("idType") == "number"
        assert d_res["status"] == expected_status
        assert d_res["tmdbId"] == target_media_id

    rc_l, out_l = run_node_harness(
        node_bin, pkg_dir, port, new_seerr_key, secrets_and_paths, active_children, "list", 10, 0
    )
    if not (rc_l == 0 and out_l.get("ok") is True):
        raise_harness_failure("boot3_rotated_key_getRequests", out_l, rc_l)
    l_res = out_l["result"]
    assert l_res["pageInfo"]["results"] == 6
    by_id = {}
    for item in l_res["results"]:
        assert item.get("idType") == "number"
        assert_seerr_numeric_id(item.get("id"), context="boot3_rotated_key_list_id")
        by_id[item["id"]] = item
    assert created_id in by_id and by_id[created_id]["status"] == 3
    assert recreated_id in by_id and by_id[recreated_id]["status"] == 1


def run_verification(binary, node_bin, client_path, *, numeric_ids=False):
    active_children = []
    root = Path(tempfile.mkdtemp(prefix="monarr-p08e-teleseerr-")).resolve()
    os.chmod(root, 0o700)

    try:
        home_dir = root / "home"
        tmp_dir = root / "tmp"
        cwd_dir = root / "cwd"
        pkg_dir = root / "teleseerr-pkg"
        for folder in (home_dir, tmp_dir, cwd_dir):
            folder.mkdir(mode=0o700)
        env = cleared_private_env(tmp_dir, home_dir)
        build_isolated_package(pkg_dir, client_path)

        db_path = root / "data" / "monarr.db"
        auth_token = secrets.token_hex(32)
        seerr_key = secrets.token_hex(24)
        wrong_key = secrets.token_hex(24)
        tmdb_api_key = secrets.token_hex(16)
        wrong_tmdb_key = secrets.token_hex(16)
        base_secrets = [
            auth_token,
            seerr_key,
            wrong_key,
            tmdb_api_key,
            wrong_tmdb_key,
            str(root),
            str(db_path),
        ]

        assert_diagnostic_sanitization()
        assert_numeric_id_validation()
        assert_admin_library_root_path_validation()
        assert_admin_library_denial_statuses()
        assert_fetch_tap_and_error_sanitization(node_bin)
        with LoopbackTmdbFixture(tmdb_api_key) as tmdb_fixture:
            assert_tmdb_fixture_rejects_invalid(tmdb_fixture, wrong_tmdb_key)
            assert_misconfig_no_tmdb_lookup(
                binary,
                node_bin,
                pkg_dir,
                root,
                env,
                cwd_dir,
                active_children,
                tmdb_fixture,
                auth_token,
                seerr_key,
                base_secrets,
            )
            assert_denied_loopback_tmdb_no_lookup(
                binary,
                node_bin,
                pkg_dir,
                root,
                env,
                cwd_dir,
                active_children,
                tmdb_fixture,
                auth_token,
                seerr_key,
                tmdb_api_key,
                base_secrets,
            )

            # Boot 1: no tmdb_api_key; provision isolated user-scoped fixture + native movie
            # catalog item (external_id='tmdb:990001' / metadata_json.tmdb_id=990001) and
            # exercise unmodified teleseerr client against local records with zero network.
            port1 = vb.free_loopback_port()
            cfg1 = write_teleseerr_config(
                root,
                port1,
                auth_token,
                seerr_key,
                db_path,
                tmdb_api_key=None,
                tmdb_base_url=None,
                media_movies=True,
                seerr_compat_numeric_ids=numeric_ids,
            )
            proc1 = vb.boot_monarr(binary, cfg1, port1, env, cwd_dir, active_children)

            fixture = vrs.seed_minimal_fixture(port1, auth_token, seerr_key, base_secrets)
            all_secrets = list(fixture["all_secrets"]) + [
                wrong_key,
                tmdb_api_key,
                wrong_tmdb_key,
            ]
            target_media_id = TARGET_MEDIA_ID
            provision_native_movie_catalog_item(
                port1,
                auth_token,
                target_media_id,
                f"Synthetic Teleseerr Movie {target_media_id}",
                all_secrets,
                expected_media_root=root / "movies",
                pre_removal_secrets=[s for s in all_secrets if s != str(root)]
                + [str(db_path.parent)],
            )

            pre_create_snap = tmdb_fixture.snapshot()
            assert pre_create_snap["total_requests"] == 0, (
                f"FAIL phase=pre_create_tmdb_counter total_requests={pre_create_snap['total_requests']}"
            )

            rc_create, create_out = run_node_harness(
                node_bin,
                pkg_dir,
                port1,
                seerr_key,
                all_secrets,
                active_children,
                "create",
                target_media_id,
            )
            if not (rc_create == 0 and create_out.get("ok") is True):
                raise_harness_failure("boot1_createRequest", create_out, rc_create)
            create_res = create_out["result"]
            if create_res.get("success") is not True:
                raise_harness_failure(
                    "boot1_createRequest",
                    create_out,
                    rc_create,
                    default_error_label="success_false",
                )
            created_id = create_res.get("requestId")
            if created_id is None or created_id == "":
                raise_harness_failure(
                    "boot1_createRequest",
                    create_out,
                    rc_create,
                    default_error_label="missing_request_id",
                )
            if numeric_ids:
                assert create_res.get("requestIdType") == "number", (
                    f"expected JS number requestIdType, got {create_res.get('requestIdType')}"
                )
                assert_seerr_numeric_id(created_id, context="boot1_createRequest")
            created_status = create_res["status"]
            id_shape = describe_id_shape(created_id)
            print(f"INFO created_id_shape={id_shape}", flush=True)

            post_create_snap = tmdb_fixture.snapshot()
            assert post_create_snap["total_requests"] == 0, (
                f"FAIL phase=boot1_no_upstream_tmdb_lookup unexpected_counters={post_create_snap}"
            )

            assert_created_identity_in_detail_and_pagination(
                node_bin,
                pkg_dir,
                port1,
                seerr_key,
                all_secrets,
                active_children,
                created_id,
                target_media_id,
                created_status,
                numeric_ids=numeric_ids,
            )
            assert_unprivileged_readers_no_leaks(
                port1, seerr_key, fixture, created_id, all_secrets
            )

            before_wrong_key_snap = tmdb_fixture.snapshot()
            assert_wrong_key_fails(
                node_bin,
                pkg_dir,
                port1,
                seerr_key,
                wrong_key,
                all_secrets,
                active_children,
                created_id,
            )
            after_wrong_key_snap = tmdb_fixture.snapshot()
            assert after_wrong_key_snap == before_wrong_key_snap, (
                "FAIL phase=wrong_key_no_tmdb_lookup "
                f"before={before_wrong_key_snap['total_requests']} "
                f"after={after_wrong_key_snap['total_requests']}"
            )
            assert after_wrong_key_snap["total_requests"] == 0

            vb.stop_monarr(proc1, active_children)
            print("PASS boot1_teleseerr_create_detail_pagination_wrong_key", flush=True)

            assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]

            # Boot 2: restart Monarr on a fresh loopback port with same DB and verify durability.
            port2 = vb.free_loopback_port()
            cfg2 = write_teleseerr_config(
                root,
                port2,
                auth_token,
                seerr_key,
                db_path,
                tmdb_api_key=None,
                tmdb_base_url=None,
                media_movies=True,
                seerr_compat_numeric_ids=numeric_ids,
            )
            proc2 = vb.boot_monarr(binary, cfg2, port2, env, cwd_dir, active_children)

            assert_created_identity_in_detail_and_pagination(
                node_bin,
                pkg_dir,
                port2,
                seerr_key,
                all_secrets,
                active_children,
                created_id,
                target_media_id,
                created_status,
                numeric_ids=numeric_ids,
            )
            assert_unprivileged_readers_no_leaks(
                port2, seerr_key, fixture, created_id, all_secrets
            )
            after_boot2_snap = tmdb_fixture.snapshot()
            assert after_boot2_snap == before_wrong_key_snap, (
                "FAIL phase=boot2_no_unexpected_tmdb_lookup "
                f"before={before_wrong_key_snap['total_requests']} "
                f"after={after_boot2_snap['total_requests']}"
            )
            assert after_boot2_snap["total_requests"] == 0
            if numeric_ids:
                recreated_id = assert_boot2_numeric_lifecycle_and_decisions(
                    node_bin,
                    pkg_dir,
                    port2,
                    auth_token,
                    seerr_key,
                    all_secrets,
                    active_children,
                    tmdb_fixture,
                    created_id,
                    target_media_id,
                    created_status,
                )
            vb.stop_monarr(proc2, active_children)
            print("PASS boot2_teleseerr_restart_durability", flush=True)

            if numeric_ids:
                assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
                rotated_seerr_key = secrets.token_hex(24)
                all_secrets_boot3 = list(all_secrets) + [rotated_seerr_key]
                port3 = vb.free_loopback_port()
                cfg3 = write_teleseerr_config(
                    root,
                    port3,
                    auth_token,
                    rotated_seerr_key,
                    db_path,
                    tmdb_api_key=None,
                    tmdb_base_url=None,
                    media_movies=True,
                    seerr_compat_numeric_ids=True,
                )
                proc3 = vb.boot_monarr(binary, cfg3, port3, env, cwd_dir, active_children)
                assert_revoked_key_and_rotated_key(
                    node_bin,
                    pkg_dir,
                    port3,
                    seerr_key,
                    rotated_seerr_key,
                    all_secrets_boot3,
                    active_children,
                    created_id,
                    recreated_id,
                    target_media_id,
                )
                after_boot3_snap = tmdb_fixture.snapshot()
                assert after_boot3_snap["total_requests"] == 0, (
                    f"FAIL phase=boot3_no_unexpected_tmdb_lookup total_requests={after_boot3_snap['total_requests']}"
                )
                vb.stop_monarr(proc3, active_children)
                print("PASS boot3_seerr_key_revocation_numeric_ids", flush=True)

            print("PASS all_teleseerr_checks", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    node_bin = validate_executable(args.node, "--node")
    client_path = validate_and_hash_client(args.client)
    os.umask(0o077)
    run_verification(binary, node_bin, client_path, numeric_ids=args.numeric_ids)
    return 0


if __name__ == "__main__":
    sys.excepthook = teleseerr_excepthook
    raise SystemExit(main())
