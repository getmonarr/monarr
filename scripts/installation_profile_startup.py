#!/usr/bin/env python3
"""Isolated local service startup and PATH helper evidence check for Monarr.

Stdlib-only harness that:
1. Discovers actual helper executables in PATH (ffmpeg, ffprobe, par2) and
   derives real SHA-256 digests and version strings without leaking local paths
   into redacted installation manifests.
2. Compares two local installation profiles via `xtask check-installation`:
   - Baseline profile with discovered PATH helpers enabled.
   - Comparison profile with one discovered helper disabled/absent, asserting
     that exact dependent workflows are held (`disabled_helper:<name>`) with
     explicit no-automatic-fallback policy (`fallback_policy == "hold"`), while
     unaffected workflows remain `ready`.
3. Launches the actual disposable `monarr` service binary in a private 0700
   TemporaryDirectory (isolated HOME, XDG_CONFIG_HOME, XDG_DATA_HOME, config,
   vault/secrets/data dir, and library roots; loopback 127.0.0.1 only; no
   network or external service integrations) and reads back `/livez`, `/readyz`,
   `/api/v1/status`, and `/api/v1/modules` for both profiles.

Exact invocation:
    python3 scripts/installation_profile_startup.py \\
        --xtask /path/to/xtask \\
        --binary /path/to/monarr

Or via the combined fixture:
    python3 scripts/verify_installation_profile.py \\
        --xtask /path/to/xtask \\
        --binary /path/to/monarr \\
        --isolated-check

Limitations:
    - `monarr` `/readyz`, `/api/v1/status`, and `/api/v1/modules` report daemon,
      database, and module readiness; they do not expose per-helper hold status.
      Helper-level workflow holds and no-automatic-fallback enforcement are
      verified by `xtask check-installation` using real binary and PATH helper
      evidence, while the daemon endpoints verify actual isolated startup and
      that unaffected modules (`media-tv`) remain `running`.
    - At least one of `ffmpeg`, `ffprobe`, or `par2` must exist in `PATH` to
      produce real helper executable evidence; missing helpers are never faked.
"""

from __future__ import annotations

import argparse
import csv
import hashlib
import json
import os
import re
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path

REQUIRED_PATH_HELPERS = ("ffmpeg", "ffprobe", "par2")

UI_ASSET_CANDIDATES = (
    "index.html",
    "monarr_ui.css",
    "monarr_ui.js",
    "monarr_ui_bg.wasm",
    "monarr_boot.js",
    "globe.min.js",
    "monarr_globe.js",
    "monarr_globe_bg.wasm",
)

KNOWN_LIMITATIONS = [
    "Daemon /readyz, /api/v1/status, and /api/v1/modules verify database and module readiness only; they do not expose per-helper hold status.",
    "Helper-level workflow holds and explicit no-automatic-fallback enforcement are verified via `xtask check-installation` using real binary and PATH helper evidence.",
    "At least one actual helper executable (ffmpeg, ffprobe, or par2) must be present in PATH; absent helpers are recorded as disabled/unverified rather than fabricated.",
]

_SECRET_PATTERNS = (
    re.compile(r"Bearer\s+[A-Za-z0-9._~+/=-]+", re.IGNORECASE),
    re.compile(r"Basic\s+[A-Za-z0-9+/=]+", re.IGNORECASE),
    re.compile(r"-----BEGIN [^-]+-----.*?-----END [^-]+-----", re.DOTALL),
    re.compile(r"\b(?:ghp|gho|xoxb|xoxp)_[A-Za-z0-9_-]+\b"),
    re.compile(r"\b(?:glpat-|sk-|AKIA|qbt_)[A-Za-z0-9_-]+\b"),
    re.compile(r"([a-zA-Z][a-zA-Z0-9+.-]*://)([^/\s:@]+:[^/\s@]+@)"),
    re.compile(
        r"(\b(?:api_key|apikey|password|passwd|secret|token|vault_key|passphrase)\s*[=:]\s*)([^\s,;\"']+)",
        re.IGNORECASE,
    ),
)

_TEMP_PATH_RE = re.compile(
    r"(?:/private)?/(?:tmp|var/folders)/[^\s'\"<>]+",
)


def redact_text(text: str, temp_paths: tuple[Path, ...] = ()) -> str:
    """Redact secrets and temporary filesystem paths from diagnostic output."""
    if not text:
        return text
    redacted = text
    for path in sorted(temp_paths, key=lambda p: len(str(p)), reverse=True):
        for candidate in {str(path), str(path.resolve())}:
            if candidate:
                redacted = redacted.replace(candidate, "<TEMP_DIR>")
    tmp_root = tempfile.gettempdir()
    if tmp_root:
        redacted = redacted.replace(tmp_root, "<TEMP_ROOT>")
    redacted = _TEMP_PATH_RE.sub("<TEMP_PATH>", redacted)
    for idx, pattern in enumerate(_SECRET_PATTERNS):
        if idx in (5, 6):
            redacted = pattern.sub(r"\1[REDACTED]", redacted)
        else:
            redacted = pattern.sub("[REDACTED]", redacted)
    return redacted


def _sha256_file(path: Path) -> str:
    if not path.is_file():
        raise ValueError("expected regular file for digest")
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while chunk := fh.read(65536):
            h.update(chunk)
    return h.hexdigest()


def _validate_executable(path: Path, label: str) -> Path:
    resolved = path.resolve()
    if not resolved.is_file():
        raise ValueError(f"{label} is not a regular file")
    if not os.access(resolved, os.X_OK):
        raise ValueError(f"{label} is not executable")
    return resolved


def _resolve_workflows_csv(repo_root: Path) -> Path:
    for rel in (
        Path("docs/arr-rebuild/evidence/workflows.csv"),
        Path("docs/arr-rebuild/workflows.csv"),
    ):
        candidate = repo_root / rel
        if candidate.is_file():
            return candidate
    raise FileNotFoundError(
        "canonical workflows.csv not found under docs/arr-rebuild/evidence/ or docs/arr-rebuild/"
    )


def _load_canonical_workflow_ids(csv_path: Path) -> set[str]:
    ids: set[str] = set()
    with csv_path.open("r", encoding="utf-8", newline="") as fh:
        for row in csv.DictReader(fh):
            key = (row.get("key") or "").strip()
            owner = (row.get("owner") or "").strip()
            if key and owner != "web":
                ids.add(key)
    if not ids:
        raise ValueError("no canonical workflow IDs loaded from workflows.csv")
    return ids


def _derive_offline_digests(repo_root: Path, binary_path: Path) -> dict[str, object]:
    cargo_lock = _sha256_file(repo_root / "Cargo.lock")
    ui_lock = _sha256_file(repo_root / "crates/monarr-ui/Cargo.lock")
    binary_sha = _sha256_file(binary_path)

    dist_dir = repo_root / "crates/monarr-web/src/ui/dist"
    assets: dict[str, str] = {}
    for name in UI_ASSET_CANDIDATES:
        asset_path = dist_dir / name
        if asset_path.is_file():
            assets[name] = _sha256_file(asset_path)
    if not assets:
        raise FileNotFoundError("no UI dist assets found in crates/monarr-web/src/ui/dist")

    bundle_hasher = hashlib.sha256()
    for name in sorted(assets):
        bundle_hasher.update(f"{name}:{assets[name]}\n".encode("utf-8"))

    return {
        "cargo_lock_sha256": cargo_lock,
        "binary_sha256": binary_sha,
        "ui_lock_sha256": ui_lock,
        "ui_bundle_sha256": bundle_hasher.hexdigest(),
        "ui_assets": assets,
    }


def _probe_helper_version(name: str, executable: Path) -> str:
    """Probe a concise version line for a PATH helper without exposing paths."""
    flag_sets = (["-version"], ["--version"]) if name != "par2" else (["--version"], ["-V"])
    for flags in flag_sets:
        try:
            proc = subprocess.run(
                [str(executable), *flags],
                stdin=subprocess.DEVNULL,
                capture_output=True,
                text=True,
                timeout=5,
                check=False,
            )
        except (OSError, subprocess.SubprocessError):
            continue
        raw = (proc.stdout or proc.stderr or "").strip()
        if raw:
            first_line = raw.splitlines()[0].strip()
            cleaned = redact_text(first_line)[:120]
            if cleaned and not cleaned.startswith("/"):
                return cleaned
    return "present-in-path"


def discover_path_helpers(
    names: tuple[str, ...] = REQUIRED_PATH_HELPERS,
) -> dict[str, dict[str, object]]:
    """Discover actual helper executables in PATH and record real digests."""
    discovered: dict[str, dict[str, object]] = {}
    for name in names:
        located = shutil.which(name)
        if not located:
            discovered[name] = {
                "name": name,
                "found_in_path": False,
                "sha256": None,
                "version": None,
            }
            continue
        resolved = Path(located).resolve()
        if not resolved.is_file() or not os.access(resolved, os.X_OK):
            discovered[name] = {
                "name": name,
                "found_in_path": False,
                "sha256": None,
                "version": None,
            }
            continue
        discovered[name] = {
            "name": name,
            "found_in_path": True,
            "sha256": _sha256_file(resolved),
            "version": _probe_helper_version(name, resolved),
        }
    return discovered


def build_helper_manifest(
    digests: dict[str, object],
    canonical_ids: set[str],
    helpers_info: dict[str, dict[str, object]],
    disabled_helper: str | None = None,
) -> dict[str, object]:
    """Build a redacted installation manifest backed by real binary/helper digests."""
    required_ids = ("sonarr.monitor", "sabnzbd.native", "tdarr.convert")
    missing = [wf for wf in required_ids if wf not in canonical_ids]
    if missing:
        raise ValueError(f"canonical workflows.csv missing expected IDs: {missing}")

    helpers_list: list[dict[str, object]] = []
    for name in REQUIRED_PATH_HELPERS:
        info = helpers_info[name]
        is_enabled = bool(info["found_in_path"]) and name != disabled_helper
        entry: dict[str, object] = {
            "name": name,
            "enabled": is_enabled,
            "verified": is_enabled,
        }
        if is_enabled:
            entry["version"] = info["version"]
            entry["sha256"] = info["sha256"]
        helpers_list.append(entry)

    return {
        "schema": "monarr.installation.v1",
        "redacted": True,
        "instance_id": "isolated-local-profile-01",
        "build": {
            "revision": "local-isolated-check",
            "profile": "isolated-local",
            "features": ["media-tv", "usenet", "transcode", "web"],
            "lock_sha256": digests["cargo_lock_sha256"],
            "image_digest": f"sha256:{digests['binary_sha256']}",
            "schema_version": "17",
        },
        "ui": {
            "lock_sha256": digests["ui_lock_sha256"],
            "bundle_sha256": digests["ui_bundle_sha256"],
            "assets": digests["ui_assets"],
            "verified": True,
        },
        "modules": [
            {
                "name": "media-tv",
                "feature": "media-tv",
                "enabled": True,
                "version": "0.1.0-local",
                "account": "isolated_svc_monarr",
                "verified": True,
            },
            {
                "name": "usenet",
                "feature": "usenet",
                "enabled": True,
                "version": "0.1.0-local",
                "account": "isolated_svc_monarr",
                "verified": True,
            },
            {
                "name": "transcode",
                "feature": "transcode",
                "enabled": True,
                "version": "0.1.0-local",
                "account": "isolated_svc_monarr",
                "verified": True,
            },
        ],
        "helpers": helpers_list,
        "mounts": [
            {
                "role": "config",
                "fs_type": "local",
                "ownership": "isolated_svc_monarr",
                "verified": True,
            },
            {
                "role": "sqlite_db",
                "fs_type": "local",
                "ownership": "isolated_svc_monarr",
                "verified": True,
            },
        ],
        "budgets": {
            "max_interruption_seconds": 30,
            "max_data_loss_seconds": 0,
            "max_memory_mb": 2048,
            "max_scratch_mb": 10240,
            "max_concurrent_jobs": 4,
        },
        "required_workflows": [
            {
                "id": "sonarr.monitor",
                "ownership": "native",
                "fallback_policy": "none",
                "depends_on_modules": ["media-tv"],
                "depends_on_helpers": [],
                "requires_ui": True,
                "verified": True,
            },
            {
                "id": "sabnzbd.native",
                "ownership": "native",
                "fallback_policy": "hold",
                "depends_on_modules": ["usenet"],
                "depends_on_helpers": ["par2"],
                "requires_ui": False,
                "verified": True,
            },
            {
                "id": "tdarr.convert",
                "ownership": "native",
                "fallback_policy": "hold",
                "depends_on_modules": ["transcode"],
                "depends_on_helpers": ["ffmpeg", "ffprobe"],
                "requires_ui": False,
                "verified": True,
            },
        ],
    }


def select_comparison_helper(helpers_info: dict[str, dict[str, object]]) -> str:
    """Choose one discovered PATH helper to disable in the comparison profile."""
    for candidate in ("par2", "ffmpeg", "ffprobe"):
        if helpers_info.get(candidate, {}).get("found_in_path"):
            return candidate
    raise RuntimeError(
        "none of required PATH helpers (ffmpeg, ffprobe, par2) were found in PATH"
    )


def _write_private_file(path: Path, content: str) -> Path:
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(content)
    except Exception:
        os.chmod(path, 0o600)
        raise
    return path


def _invoke_xtask_check(
    xtask_bin: Path,
    repo_root: Path,
    manifest_path: Path,
    temp_paths: tuple[Path, ...],
    timeout_secs: float = 30.0,
) -> tuple[int, dict[str, object] | None, str]:
    try:
        proc = subprocess.run(
            [str(xtask_bin), "check-installation", str(manifest_path)],
            cwd=str(repo_root),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=timeout_secs,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return (
            -1,
            None,
            f"xtask check-installation timed out after {timeout_secs:g}s",
        )
    except OSError as exc:
        detail = exc.strerror or type(exc).__name__
        return (
            -1,
            None,
            redact_text(f"xtask check-installation OS error: {detail}", temp_paths),
        )
    except subprocess.SubprocessError as exc:
        return (
            -1,
            None,
            f"xtask check-installation subprocess error: {type(exc).__name__}",
        )

    if proc.returncode != 0:
        stderr_msg = redact_text(proc.stderr.strip(), temp_paths)
        if not stderr_msg:
            stderr_msg = f"xtask check-installation exited with code {proc.returncode}"
        return proc.returncode, None, stderr_msg

    try:
        parsed = json.loads(proc.stdout)
    except (json.JSONDecodeError, ValueError):
        return -1, None, "xtask check-installation returned invalid JSON"

    if not isinstance(parsed, dict):
        return -1, None, "xtask check-installation returned unexpected non-object JSON"

    return proc.returncode, parsed, redact_text(proc.stderr.strip(), temp_paths)


def _workflow_map(report: dict[str, object]) -> dict[str, dict[str, object]]:
    return {
        str(wf.get("id")): wf
        for wf in (report.get("workflows") or [])
        if isinstance(wf, dict) and wf.get("id")
    }


def _allocate_loopback_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _toml_quote(value: str) -> str:
    escaped = value.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def write_isolated_config(
    config_path: Path,
    *,
    instance_name: str,
    data_dir: Path,
    library_dir: Path,
    port: int,
    usenet_enabled: bool,
    transcode_enabled: bool,
) -> Path:
    """Write an isolated, loopback-only monarr.toml with no external integrations."""
    dl_root = library_dir / "downloads"
    media_root = library_dir / "media"
    staging_dir = library_dir / "staging"
    for d in (
        dl_root,
        media_root / "tv",
        media_root / "movies",
        media_root / "music",
        media_root / "books",
        staging_dir,
    ):
        d.mkdir(parents=True, exist_ok=True)
        os.chmod(d, 0o700)

    toml_text = "\n".join(
        [
            "[general]",
            f"instance_name = {_toml_quote(instance_name)}",
            f"data_dir = {_toml_quote(str(data_dir))}",
            'log_level = "warn"',
            "log_json = false",
            "shutdown_timeout_secs = 5",
            "lock_runtime_mutations = true",
            "",
            "[modules]",
            "indexers = false",
            "bt_external = false",
            f"usenet = {'true' if usenet_enabled else 'false'}",
            "media_tv = true",
            "media_movies = false",
            "media_subtitles = false",
            "media_feeds = false",
            "crossseed = false",
            "guardian = false",
            "racer = false",
            f"transcode = {'true' if transcode_enabled else 'false'}",
            "integrity = false",
            "collections = false",
            "policy_sync = false",
            "requests = false",
            "retention = false",
            "notifications = false",
            "live_tv = false",
            "horizon = false",
            "mediaserver = false",
            "plex = false",
            "web = true",
            "mcp = false",
            "",
            "[web]",
            f"bind_addr = {_toml_quote(f'127.0.0.1:{port}')}",
            "enable_ui = false",
            "enable_mcp_http = false",
            "enable_sonarr_compat = false",
            "enable_radarr_compat = false",
            "auth_bypass_local_lan = false",
            "assistant_auto_triage = false",
            "assistant_auto_repair = false",
            "",
            "[storage]",
            f"download_roots = [{_toml_quote(str(dl_root))}]",
            f"media_roots = [{_toml_quote(str(media_root))}]",
            f"staging_dir = {_toml_quote(str(staging_dir))}",
            "",
            "[media]",
            f"tv_root = {_toml_quote(str(media_root / 'tv'))}",
            f"movie_root = {_toml_quote(str(media_root / 'movies'))}",
            f"music_root = {_toml_quote(str(media_root / 'music'))}",
            f"book_root = {_toml_quote(str(media_root / 'books'))}",
            "metadata_backfill_enabled = false",
            "",
            "[usenet.processing]",
            f"enabled = {'true' if usenet_enabled else 'false'}",
            "repair = false",
            "",
            "[arr.transcode]",
            "dry_run = true",
            "",
            "[globe]",
            "enabled = false",
            "auto_detect_wan_home = false",
            "",
        ]
    )
    return _write_private_file(config_path, toml_text)


def _loopback_get(
    port: int, path: str, timeout_secs: float = 2.0
) -> tuple[int, str]:
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", method="GET")
    try:
        with opener.open(req, timeout=timeout_secs) as resp:
            return int(resp.status), resp.read(262144).decode("utf-8", errors="replace")
    except urllib.error.HTTPError as exc:
        body = exc.read(65536).decode("utf-8", errors="replace") if exc.fp else ""
        return int(exc.code), body


def _isolated_env(
    home_dir: Path, config_dir: Path, data_dir: Path, config_path: Path
) -> dict[str, str]:
    env = dict(os.environ)
    for key in (
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "MONARR_VAULT_KEY",
        "MONARR_VAULT_KEY_FILE",
    ):
        env.pop(key, None)
    env["HOME"] = str(home_dir)
    env["XDG_CONFIG_HOME"] = str(config_dir)
    env["XDG_DATA_HOME"] = str(data_dir)
    env["MONARR_CONFIG"] = str(config_path)
    env["NO_PROXY"] = "127.0.0.1,localhost"
    env["no_proxy"] = "127.0.0.1,localhost"
    return env


def probe_disposable_service(
    binary_path: Path,
    *,
    profile_label: str,
    instance_name: str,
    profile_dir: Path,
    usenet_enabled: bool,
    transcode_enabled: bool,
    timeout_secs: float,
    temp_paths: tuple[Path, ...],
) -> dict[str, object]:
    """Start disposable monarr on loopback and read back /livez, /readyz, status, modules."""
    home_dir = profile_dir / "home"
    config_dir = profile_dir / "config"
    data_dir = profile_dir / "data"
    library_dir = profile_dir / "library"
    for d in (home_dir, config_dir, data_dir, library_dir):
        d.mkdir(parents=True, exist_ok=True)
        os.chmod(d, 0o700)

    port = _allocate_loopback_port()
    config_path = write_isolated_config(
        config_dir / "monarr.toml",
        instance_name=instance_name,
        data_dir=data_dir,
        library_dir=library_dir,
        port=port,
        usenet_enabled=usenet_enabled,
        transcode_enabled=transcode_enabled,
    )
    env = _isolated_env(home_dir, config_dir, data_dir, config_path)

    proc = subprocess.Popen(
        [
            str(binary_path),
            "--config",
            str(config_path),
            "serve",
            "--bind",
            f"127.0.0.1:{port}",
        ],
        cwd=str(profile_dir),
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )

    readyz_body: dict[str, object] | None = None
    livez_ok = False
    status_body: dict[str, object] | None = None
    modules_by_id: dict[str, dict[str, object]] = {}
    error_msg: str | None = None

    try:
        deadline = time.monotonic() + timeout_secs
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                _, stderr_text = proc.communicate(timeout=2)
                error_msg = redact_text(
                    f"service exited early ({proc.returncode}): {stderr_text.strip()}",
                    temp_paths,
                )
                break
            try:
                code, raw = _loopback_get(port, "/readyz", timeout_secs=1.5)
                if code == 200:
                    parsed = json.loads(raw)
                    if (
                        isinstance(parsed, dict)
                        and parsed.get("status") == "ok"
                        and parsed.get("service") == "monarr"
                    ):
                        readyz_body = parsed
                        break
            except (OSError, ValueError):
                pass
            time.sleep(0.15)

        if readyz_body is None and error_msg is None:
            error_msg = f"timed out waiting for /readyz on 127.0.0.1:{port}"

        if readyz_body is not None:
            l_code, l_raw = _loopback_get(port, "/livez", timeout_secs=2.0)
            livez_ok = l_code == 200 and l_raw.strip() == "ok"

            s_code, s_raw = _loopback_get(port, "/api/v1/status", timeout_secs=2.0)
            if s_code == 200:
                status_body = json.loads(s_raw)
            else:
                error_msg = redact_text(
                    f"/api/v1/status returned HTTP {s_code}: {s_raw}", temp_paths
                )

            m_code, m_raw = _loopback_get(port, "/api/v1/modules", timeout_secs=2.0)
            if m_code == 200:
                m_json = json.loads(m_raw)
                for item in m_json.get("modules") or []:
                    if isinstance(item, dict) and item.get("id"):
                        modules_by_id[str(item["id"])] = item
            else:
                error_msg = redact_text(
                    f"/api/v1/modules returned HTTP {m_code}: {m_raw}", temp_paths
                )
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=3)
        if proc.stdout:
            proc.stdout.close()
        if proc.stderr:
            proc.stderr.close()

    media_tv = modules_by_id.get("media-tv") or {}
    unaffected_running = (
        media_tv.get("enabled") is True and media_tv.get("state") == "running"
    )
    status_ok = (
        isinstance(status_body, dict)
        and status_body.get("instance_name") == instance_name
        and str(status_body.get("db_journal_mode") or "").lower() not in ("", "unknown")
    )
    passed = (
        error_msg is None
        and livez_ok
        and readyz_body is not None
        and status_ok
        and unaffected_running
    )

    return {
        "profile": profile_label,
        "passed": passed,
        "loopback_only": True,
        "livez_ok": livez_ok,
        "readyz": readyz_body,
        "instance_name_matched": (
            isinstance(status_body, dict)
            and status_body.get("instance_name") == instance_name
        ),
        "db_journal_mode": (
            status_body.get("db_journal_mode") if isinstance(status_body, dict) else None
        ),
        "unaffected_module": {
            "id": "media-tv",
            "enabled": media_tv.get("enabled"),
            "state": media_tv.get("state"),
            "running": unaffected_running,
        },
        "error": error_msg,
    }


def run_isolated_startup_check(
    xtask_path: Path,
    binary_path: Path,
    repo_root: Path,
    timeout_secs: float = 20.0,
) -> tuple[bool, dict[str, object]]:
    """Run isolated service startup and two-profile helper comparison."""
    xtask_bin = _validate_executable(xtask_path, "--xtask")
    monarr_bin = _validate_executable(binary_path, "--binary")
    repo_root = repo_root.resolve()

    canonical_ids = _load_canonical_workflow_ids(_resolve_workflows_csv(repo_root))
    digests = _derive_offline_digests(repo_root, monarr_bin)
    helpers_info = discover_path_helpers()

    with tempfile.TemporaryDirectory(prefix="monarr-install-startup-") as raw_dir:
        tmpdir = Path(raw_dir).resolve()
        os.chmod(tmpdir, 0o700)
        if tmpdir == repo_root or repo_root in tmpdir.parents:
            raise RuntimeError("TemporaryDirectory must be outside checkout")
        mode = stat.S_IMODE(tmpdir.stat().st_mode)
        if mode != 0o700:
            raise RuntimeError(f"failed to enforce 0700 perms on temp dir: {oct(mode)}")
        temp_paths = (tmpdir, Path(raw_dir))

        try:
            target_helper = select_comparison_helper(helpers_info)
        except RuntimeError as exc:
            err = redact_text(str(exc), temp_paths)
            return False, {
                "schema": "monarr.installation_startup_check.v1",
                "passed": False,
                "helpers_discovered": helpers_info,
                "error": err,
                "limitations": KNOWN_LIMITATIONS,
            }

        manifest_a = build_helper_manifest(
            digests, canonical_ids, helpers_info, disabled_helper=None
        )
        manifest_b = build_helper_manifest(
            digests, canonical_ids, helpers_info, disabled_helper=target_helper
        )

        p_a = _write_private_file(
            tmpdir / "profile_a_baseline.json", json.dumps(manifest_a, indent=2) + "\n"
        )
        p_b = _write_private_file(
            tmpdir / "profile_b_helper_disabled.json",
            json.dumps(manifest_b, indent=2) + "\n",
        )

        rc_a, out_a, err_a = _invoke_xtask_check(xtask_bin, repo_root, p_a, temp_paths)
        rc_b, out_b, err_b = _invoke_xtask_check(xtask_bin, repo_root, p_b, temp_paths)

        wf_a = _workflow_map(out_a) if out_a else {}
        wf_b = _workflow_map(out_b) if out_b else {}

        expected_blocked = (
            "sabnzbd.native" if target_helper == "par2" else "tdarr.convert"
        )
        expected_hold = f"disabled_helper:{target_helper}"

        blocked_wf = wf_b.get(expected_blocked) or {}
        unaffected_wf = wf_b.get("sonarr.monitor") or {}
        baseline_dep_wf = wf_a.get(expected_blocked) or {}

        no_qual_a = (
            out_a is not None
            and out_a.get("evidence_intake_only") is True
            and out_a.get("qualification_claim") is False
        )
        no_qual_b = (
            out_b is not None
            and out_b.get("evidence_intake_only") is True
            and out_b.get("qualification_claim") is False
        )
        no_fallback_credit = (
            blocked_wf.get("fallback_policy") == "hold"
            and blocked_wf.get("status") == "held"
            and expected_hold in (blocked_wf.get("holds") or [])
        )
        unaffected_ready = (
            unaffected_wf.get("status") == "ready"
            and (unaffected_wf.get("holds") or []) == []
        )
        baseline_dep_ok = (
            baseline_dep_wf.get("status") == "ready"
            if (
                target_helper == "par2"
                or (
                    helpers_info["ffmpeg"]["found_in_path"]
                    and helpers_info["ffprobe"]["found_in_path"]
                )
            )
            else True
        )

        xtask_comparison_ok = (
            rc_a == 0
            and rc_b == 0
            and no_qual_a
            and no_qual_b
            and baseline_dep_ok
            and no_fallback_credit
            and unaffected_ready
        )

        # Launch isolated disposable service binary for both profiles.
        par2_usable = bool(helpers_info["par2"]["found_in_path"])
        media_helpers_usable = bool(
            helpers_info["ffmpeg"]["found_in_path"]
            and helpers_info["ffprobe"]["found_in_path"]
        )
        svc_a = probe_disposable_service(
            monarr_bin,
            profile_label="baseline_helpers_enabled",
            instance_name="monarr-isolated-baseline",
            profile_dir=tmpdir / "svc_a",
            usenet_enabled=par2_usable,
            transcode_enabled=media_helpers_usable,
            timeout_secs=timeout_secs,
            temp_paths=temp_paths,
        )
        svc_b = probe_disposable_service(
            monarr_bin,
            profile_label=f"helper_disabled_{target_helper}",
            instance_name="monarr-isolated-helper-disabled",
            profile_dir=tmpdir / "svc_b",
            usenet_enabled=par2_usable and target_helper != "par2",
            transcode_enabled=media_helpers_usable
            and target_helper not in ("ffmpeg", "ffprobe"),
            timeout_secs=timeout_secs,
            temp_paths=temp_paths,
        )

        all_ok = xtask_comparison_ok and bool(svc_a["passed"]) and bool(svc_b["passed"])

        summary = {
            "schema": "monarr.installation_startup_check.v1",
            "passed": all_ok,
            "isolated_temp_env": True,
            "loopback_only": True,
            "network_integrations_enabled": False,
            "helpers_discovered": helpers_info,
            "disabled_helper_compared": target_helper,
            "xtask_profile_comparison": {
                "passed": xtask_comparison_ok,
                "baseline_exit_code": rc_a,
                "disabled_exit_code": rc_b,
                "blocked_dependent_workflow": expected_blocked,
                "expected_hold": expected_hold,
                "actual_blocked_status": blocked_wf.get("status"),
                "actual_blocked_holds": blocked_wf.get("holds"),
                "explicit_no_automatic_fallback_policy": blocked_wf.get("fallback_policy"),
                "unaffected_workflow_ready": unaffected_ready,
                "errors": [e for e in (err_a, err_b) if e],
            },
            "service_readback": {
                "baseline": svc_a,
                "helper_disabled": svc_b,
            },
            "limitations": KNOWN_LIMITATIONS,
        }
        return all_ok, summary


class InstallationProfileStartupTests(unittest.TestCase):
    """Focused stdlib regressions for isolated service startup & helper comparison."""

    def test_redact_text_strips_secrets_and_temp_paths(self) -> None:
        with tempfile.TemporaryDirectory(prefix="monarr-redact-test-") as raw_dir:
            tmp = Path(raw_dir)
            sample = (
                f"failed reading {tmp}/secrets/vault.key with Bearer tok_secret123 "
                "and api_key=supersecret https://user:pass@127.0.0.1:8080/api"
            )
            redacted = redact_text(sample, (tmp,))
            self.assertNotIn(str(tmp), redacted)
            self.assertNotIn("tok_secret123", redacted)
            self.assertNotIn("supersecret", redacted)
            self.assertNotIn("user:pass@", redacted)
            self.assertIn("<TEMP_DIR>", redacted)
            self.assertIn("[REDACTED]", redacted)

    def test_isolated_startup_check_compares_profiles_and_verifies_loopback_readback(
        self,
    ) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        xtask_stub_src = (
            "#!/usr/bin/env python3\n"
            "import json, sys\n"
            "manifest = json.load(open(sys.argv[2], encoding='utf-8'))\n"
            "helpers = {h['name']: h for h in manifest.get('helpers', [])}\n"
            "wfs = []\n"
            "any_hold = False\n"
            "for wf in manifest['required_workflows']:\n"
            "    holds = []\n"
            "    for dep in wf.get('depends_on_helpers', []):\n"
            "        if not helpers[dep]['enabled']:\n"
            "            holds.append(f'disabled_helper:{dep}')\n"
            "    holds.sort()\n"
            "    if holds:\n"
            "        any_hold = True\n"
            "    wfs.append({\n"
            "        'id': wf['id'],\n"
            "        'ownership': wf['ownership'],\n"
            "        'fallback_policy': wf['fallback_policy'],\n"
            "        'status': 'held' if holds else 'ready',\n"
            "        'holds': holds,\n"
            "    })\n"
            "print(json.dumps({\n"
            "    'schema': 'monarr.installation_check.v1',\n"
            "    'evidence_intake_only': True,\n"
            "    'qualification_claim': False,\n"
            "    'safety_hold': any_hold,\n"
            "    'installation_holds': [],\n"
            "    'workflows': wfs,\n"
            "}))\n"
        )
        monarr_stub_src = (
            "#!/usr/bin/env python3\n"
            "import argparse, http.server, json, os, re, sys\n"
            "parser = argparse.ArgumentParser()\n"
            "parser.add_argument('--config', required=True)\n"
            "sub = parser.add_subparsers(dest='cmd', required=True)\n"
            "srv = sub.add_parser('serve')\n"
            "srv.add_argument('--bind', required=True)\n"
            "args = parser.parse_args()\n"
            "cfg_text = open(args.config, encoding='utf-8').read()\n"
            "m = re.search(r'instance_name\\s*=\\s*\"([^\"]+)\"', cfg_text)\n"
            "inst = m.group(1) if m else 'unknown'\n"
            "assert os.environ.get('MONARR_CONFIG') == args.config\n"
            "host, port_s = args.bind.rsplit(':', 1)\n"
            "assert host == '127.0.0.1'\n"
            "class Handler(http.server.BaseHTTPRequestHandler):\n"
            "    def log_message(self, *a): pass\n"
            "    def do_GET(self):\n"
            "        if self.path == '/livez':\n"
            "            self.send_response(200); self.end_headers(); self.wfile.write(b'ok'); return\n"
            "        if self.path == '/readyz':\n"
            "            body = json.dumps({'status': 'ok', 'service': 'monarr'}).encode()\n"
            "        elif self.path == '/api/v1/status':\n"
            "            body = json.dumps({'instance_name': inst, 'db_journal_mode': 'wal'}).encode()\n"
            "        elif self.path == '/api/v1/modules':\n"
            "            body = json.dumps({'modules': [{'id': 'media-tv', 'enabled': True, 'state': 'running'}]}).encode()\n"
            "        else:\n"
            "            self.send_response(404); self.end_headers(); return\n"
            "        self.send_response(200)\n"
            "        self.send_header('Content-Type', 'application/json')\n"
            "        self.end_headers()\n"
            "        self.wfile.write(body)\n"
            "http.server.HTTPServer((host, int(port_s)), Handler).serve_forever()\n"
        )

        with tempfile.TemporaryDirectory(prefix="monarr-startup-test-") as raw_dir:
            tmp = Path(raw_dir)
            bin_dir = tmp / "path_helpers"
            bin_dir.mkdir(mode=0o700)
            for name in REQUIRED_PATH_HELPERS:
                helper = bin_dir / name
                helper.write_text(
                    f"#!/usr/bin/env python3\nprint('{name} 1.0.0-test')\n",
                    encoding="utf-8",
                )
                os.chmod(helper, 0o700)

            xtask_stub = tmp / "xtask_stub.py"
            xtask_stub.write_text(xtask_stub_src, encoding="utf-8")
            os.chmod(xtask_stub, 0o700)

            monarr_stub = tmp / "monarr_stub.py"
            monarr_stub.write_text(monarr_stub_src, encoding="utf-8")
            os.chmod(monarr_stub, 0o700)

            orig_path = os.environ.get("PATH", "")
            os.environ["PATH"] = f"{bin_dir}{os.pathsep}{orig_path}"
            try:
                ok, summary = run_isolated_startup_check(
                    xtask_stub, monarr_stub, repo_root, timeout_secs=10.0
                )
            finally:
                os.environ["PATH"] = orig_path

            self.assertTrue(ok, msg=json.dumps(summary, indent=2))
            self.assertEqual(summary["disabled_helper_compared"], "par2")
            cmp_info = summary["xtask_profile_comparison"]
            self.assertEqual(cmp_info["blocked_dependent_workflow"], "sabnzbd.native")
            self.assertEqual(cmp_info["actual_blocked_status"], "held")
            self.assertEqual(
                cmp_info["explicit_no_automatic_fallback_policy"], "hold"
            )
            self.assertTrue(cmp_info["unaffected_workflow_ready"])
            self.assertTrue(summary["service_readback"]["baseline"]["passed"])
            self.assertTrue(summary["service_readback"]["helper_disabled"]["passed"])

    def test_invoke_xtask_check_handles_timeout_and_errors_cleanly(self) -> None:
        with tempfile.TemporaryDirectory(prefix="monarr-xtask-err-test-") as raw_dir:
            tmp = Path(raw_dir)
            temp_paths = (tmp, tmp.resolve())
            manifest = tmp / "manifest.json"
            manifest.write_text("{}\n", encoding="utf-8")

            slow_xtask = tmp / "slow_xtask.py"
            slow_xtask.write_text(
                "#!/usr/bin/env python3\nimport time\ntime.sleep(5)\n",
                encoding="utf-8",
            )
            os.chmod(slow_xtask, 0o700)

            rc, parsed, err = _invoke_xtask_check(
                slow_xtask, tmp, manifest, temp_paths, timeout_secs=0.2
            )
            self.assertEqual(rc, -1)
            self.assertIsNone(parsed)
            self.assertIn("timed out", err)
            self.assertNotIn(str(tmp), err)
            self.assertNotIn(str(slow_xtask), err)
            self.assertNotIn(str(manifest), err)

            bad_json_xtask = tmp / "bad_json_xtask.py"
            bad_json_xtask.write_text(
                "#!/usr/bin/env python3\nprint('not-json')\n",
                encoding="utf-8",
            )
            os.chmod(bad_json_xtask, 0o700)

            rc, parsed, err = _invoke_xtask_check(
                bad_json_xtask, tmp, manifest, temp_paths
            )
            self.assertEqual(rc, -1)
            self.assertIsNone(parsed)
            self.assertIn("invalid JSON", err)
            self.assertNotIn(str(tmp), err)

            rc, parsed, err = _invoke_xtask_check(
                tmp / "missing_xtask", tmp, manifest, temp_paths
            )
            self.assertEqual(rc, -1)
            self.assertIsNone(parsed)
            self.assertIn("OS error", err)
            self.assertNotIn(str(tmp), err)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Isolated local service startup and PATH helper evidence check."
    )
    parser.add_argument(
        "--xtask",
        required=True,
        type=Path,
        help="Path to explicit local xtask executable.",
    )
    parser.add_argument(
        "--binary",
        required=True,
        type=Path,
        help="Path to explicit local disposable monarr executable.",
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="Checkout root containing Cargo.lock and docs/arr-rebuild/evidence/workflows.csv.",
    )
    parser.add_argument(
        "--timeout-secs",
        type=float,
        default=20.0,
        help="Startup readiness timeout in seconds for each isolated service instance.",
    )
    args = parser.parse_args(argv)

    ok, summary = run_isolated_startup_check(
        args.xtask, args.binary, args.repo_root, timeout_secs=args.timeout_secs
    )
    print(json.dumps(summary, indent=2))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
