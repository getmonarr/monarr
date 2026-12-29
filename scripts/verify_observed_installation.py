#!/usr/bin/env python3
"""Read-only observed installation inventory check on a disposable local native instance.

Stdlib-only harness that:
1. Creates an isolated temporary synthetic native TV profile with web enabled and
   local qBittorrent explicitly disabled/fixture-only (no real --config, real paths,
   real keys, or remote network).
2. Runs `check`, `modules`, and `status` against the disposable local instance,
   probes its loopback daemon (`/livez`, `/readyz`, `/api/v1/status`, `/api/v1/modules`),
   and reads the real registered SQLite `schema_migrations` version read-only.
3. Derives real binary, Cargo.lock, UI lock/bundle digests, actual feature-mapped
   compiled module availability, PATH helper observations, and supported redacted
   storage roles.
4. Generates `monarr.installation.v1` with operator budgets intentionally omitted
   and runs `xtask check-installation` on `sonarr.monitor` (native), asserting HOLD.
5. Emits a compact, private, redacted JSON summary with explicit unknowns and
   missing inventory (consumers/schedules/budgets).
"""

from __future__ import annotations

import argparse
import contextlib
import io
import json
import os
import re
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

try:
    from scripts.installation_profile_startup import (
        HELPER_REPORT_SLOTS,
        _allocate_loopback_port,
        _isolated_env,
        _loopback_get,
        _toml_quote,
        discover_path_helpers,
        redact_text,
    )
    from scripts.verify_installation_profile import (
        check_no_output_leakage,
        check_no_qualification_claim,
        derive_offline_digests,
        invoke_check_installation,
        load_canonical_workflow_ids,
        resolve_workflows_csv,
        summarize_workflows,
        validate_executable,
        validate_local_decision,
        write_private_manifest,
    )
except ImportError:
    from installation_profile_startup import (
        HELPER_REPORT_SLOTS,
        _allocate_loopback_port,
        _isolated_env,
        _loopback_get,
        _toml_quote,
        discover_path_helpers,
        redact_text,
    )
    from verify_installation_profile import (
        check_no_output_leakage,
        check_no_qualification_claim,
        derive_offline_digests,
        invoke_check_installation,
        load_canonical_workflow_ids,
        resolve_workflows_csv,
        summarize_workflows,
        validate_executable,
        validate_local_decision,
        write_private_manifest,
    )

SYNTHETIC_INSTANCE_ID = "synthetic-observed-native-tv-01"
SYNTHETIC_ACCOUNT = "synthetic_local_svc"

MODULE_ID_TO_FEATURE = {
    "cross-seed": "crossseed",
    "media-server": "mediaserver",
}

_RAW_PATH_VALUE_RE = re.compile(
    r"(?:"
    r"^/"
    r"|(?:^|[\s=:\"'(\[])/(?!/)"
    r"|(?:^|[\s=:\"'(\[])[A-Za-z]:[\\/]"
    r"|(?:^|[\s=:\"'(\[])\\\\[^\\]+\\[^\\]+"
    r"|/(?:Users|Volumes|home|tmp|var/folders|private/tmp|private/var/folders)/"
    r")"
)
_LOOPBACK_ADDR_RE = re.compile(
    r"(?:\b127\.0\.0\.1:\d+\b|\blocalhost:\d+\b|\[::1\]:\d+)"
)
_STRICT_NUMERIC_VERSION_RE = re.compile(r"^\d{1,6}(?:\.\d{1,6}){1,3}$")
_HELPER_VERSION_SUFFIX_RE = re.compile(r"^(?:[-+~_][A-Za-z0-9.+~_-]+)?$")
_SHA256_HEX_RE = re.compile(r"^[0-9a-f]{64}$")
# Parse historical evidence for compatibility. Live discovery skips retired tools.
_HELPER_VERSION_PREFIXES: dict[str, tuple[str, ...]] = {
    "ffmpeg": ("ffmpeg version ",),
    "ffprobe": ("ffprobe version ",),
    "par2": (
        "par2cmdline-turbo version ",
        "par2cmdline version ",
        "par2 version ",
    ),
}


def _normalize_helper_version(name: str, raw_version: object) -> str | None:
    """Normalize a recognized helper version to 2-4 dot-separated numeric parts."""
    if not isinstance(raw_version, str):
        return None
    text = raw_version.strip()
    if not text:
        return None
    if _STRICT_NUMERIC_VERSION_RE.fullmatch(text) and len(text) <= 32:
        return text
    prefixes = _HELPER_VERSION_PREFIXES.get(name, ())
    first_line = next((ln.strip() for ln in text.splitlines() if ln.strip()), "")
    for prefix in prefixes:
        if first_line.startswith(prefix):
            rest = first_line[len(prefix) :].strip()
            if not rest:
                return None
            token = rest.split()[0]
            version_token = token[1:] if token.startswith(("n", "v")) else token
            match = re.match(r"^([0-9.]+)(.*)$", version_token)
            if not match:
                return None
            candidate, suffix = match.group(1), match.group(2)
            if (
                _STRICT_NUMERIC_VERSION_RE.fullmatch(candidate)
                and len(candidate) <= 32
                and _HELPER_VERSION_SUFFIX_RE.fullmatch(suffix)
            ):
                return candidate
            return None
    return None


def _sanitize_helper_reason(reason: object) -> str | None:
    """Redact paths and secrets from a helper-check reason string."""
    if reason is None:
        return None
    if not isinstance(reason, str):
        return "invalid_reason_type"
    cleaned = redact_text(reason).strip()
    if not cleaned:
        return None
    if _RAW_PATH_VALUE_RE.search(cleaned) or _LOOPBACK_ADDR_RE.search(cleaned):
        return "redacted_path_or_addr"
    return cleaned[:120]


def evaluate_helper_check_report(
    report: object,
    helpers_info: dict[str, dict[str, object]],
) -> tuple[bool, dict[str, object]]:
    """Compare monarr helper-check output against independent PATH helper identity."""
    if not isinstance(report, dict) or not isinstance(report.get("helpers"), list):
        return False, {
            "requested": True,
            "status": "malformed",
            "passed": False,
            "hold_retained": True,
            "matched_helpers": [],
            "held_helpers": list(HELPER_REPORT_SLOTS),
            "mismatched_helpers": [],
            "helpers": [],
            "error": _format_sanitized_diagnostic(
                "helper_check", "invalid_schema", "schema_error"
            ),
        }

    by_name: dict[str, dict[str, object]] = {}
    for item in report["helpers"]:
        if not isinstance(item, dict):
            by_name.clear()
            break
        name = item.get("name")
        if not isinstance(name, str) or name not in HELPER_REPORT_SLOTS or name in by_name:
            by_name.clear()
            break
        by_name[name] = item

    if set(by_name) != set(HELPER_REPORT_SLOTS):
        return False, {
            "requested": True,
            "status": "malformed",
            "passed": False,
            "hold_retained": True,
            "matched_helpers": [],
            "held_helpers": list(HELPER_REPORT_SLOTS),
            "mismatched_helpers": [],
            "helpers": [],
            "error": _format_sanitized_diagnostic(
                "helper_check", "incomplete_helpers", "schema_error"
            ),
        }

    evaluated: list[dict[str, object]] = []
    matched_helpers: list[str] = []
    held_helpers: list[str] = []
    mismatched_helpers: list[str] = []
    has_malformed = False

    for name in HELPER_REPORT_SLOTS:
        entry = by_name[name]
        enabled = entry.get("enabled")
        verified = entry.get("verified")
        path_info = helpers_info.get(name, {})
        path_found = bool(path_info.get("found_in_path"))

        if (
            not isinstance(enabled, bool)
            or not isinstance(verified, bool)
            or (verified and not enabled)
        ):
            has_malformed = True
            held_helpers.append(name)
            evaluated.append(
                {
                    "name": name,
                    "enabled": bool(enabled) if isinstance(enabled, bool) else False,
                    "verified": False,
                    "path_found": path_found,
                    "sha256_match": False,
                    "version_match": False,
                    "normalized_version": None,
                    "held": True,
                    "status": "malformed",
                    "reason": "invalid_enabled_verified_state",
                }
            )
            continue

        if not enabled:
            held_helpers.append(name)
            evaluated.append(
                {
                    "name": name,
                    "enabled": False,
                    "verified": False,
                    "path_found": path_found,
                    "sha256_match": False,
                    "version_match": False,
                    "normalized_version": None,
                    "held": True,
                    "status": "disabled",
                    "reason": _sanitize_helper_reason(entry.get("reason")) or "disabled",
                }
            )
            continue

        if not verified:
            held_helpers.append(name)
            evaluated.append(
                {
                    "name": name,
                    "enabled": True,
                    "verified": False,
                    "path_found": path_found,
                    "sha256_match": False,
                    "version_match": False,
                    "normalized_version": None,
                    "held": True,
                    "status": "held",
                    "reason": _sanitize_helper_reason(entry.get("reason")) or "unverified",
                }
            )
            continue

        cmd_sha = entry.get("sha256")
        cmd_ver = _normalize_helper_version(name, entry.get("version"))
        if (
            not isinstance(cmd_sha, str)
            or not _SHA256_HEX_RE.fullmatch(cmd_sha)
            or cmd_ver is None
        ):
            has_malformed = True
            held_helpers.append(name)
            evaluated.append(
                {
                    "name": name,
                    "enabled": True,
                    "verified": False,
                    "path_found": path_found,
                    "sha256_match": False,
                    "version_match": False,
                    "normalized_version": None,
                    "held": True,
                    "status": "malformed",
                    "reason": "malformed_verified_metadata",
                }
            )
            continue

        path_sha = path_info.get("sha256")
        path_ver = _normalize_helper_version(name, path_info.get("version"))
        sha_match = path_found and isinstance(path_sha, str) and cmd_sha == path_sha
        ver_match = path_found and path_ver is not None and cmd_ver == path_ver

        if sha_match and ver_match:
            matched_helpers.append(name)
            evaluated.append(
                {
                    "name": name,
                    "enabled": True,
                    "verified": True,
                    "path_found": True,
                    "sha256_match": True,
                    "version_match": True,
                    "normalized_version": cmd_ver,
                    "held": False,
                    "status": "matched",
                    "reason": None,
                }
            )
        else:
            mismatched_helpers.append(name)
            held_helpers.append(name)
            if not path_found:
                mismatch_reason = "path_helper_missing"
            elif not sha_match:
                mismatch_reason = "sha256_mismatch"
            else:
                mismatch_reason = "version_mismatch"
            evaluated.append(
                {
                    "name": name,
                    "enabled": True,
                    "verified": False,
                    "path_found": path_found,
                    "sha256_match": sha_match,
                    "version_match": ver_match,
                    "normalized_version": None,
                    "held": True,
                    "status": "mismatch",
                    "reason": mismatch_reason,
                }
            )

    if has_malformed:
        overall_status = "malformed"
        ok = False
    elif mismatched_helpers:
        overall_status = "mismatch"
        ok = False
    elif matched_helpers:
        overall_status = "matched"
        ok = True
    else:
        overall_status = "held_disabled"
        ok = True

    return ok, {
        "requested": True,
        "status": overall_status,
        "passed": ok,
        "hold_retained": True,
        "matched_helpers": matched_helpers,
        "held_helpers": held_helpers,
        "mismatched_helpers": mismatched_helpers,
        "helpers": evaluated,
        "error": None,
    }


def map_module_to_feature(module_id: str) -> str:
    """Map a runtime ModuleId string to its Cargo feature name."""
    return MODULE_ID_TO_FEATURE.get(module_id, module_id)


def _prepare_new_private_output_dir(output_dir: Path, repo_root: Path) -> Path:
    """Create a brand-new 0700 output directory outside the checkout."""
    resolved = output_dir.resolve()
    if resolved == repo_root or repo_root in resolved.parents:
        raise ValueError("--output-dir must be outside --repo-root")
    if resolved.exists():
        raise ValueError(f"--output-dir must be a NEW directory, already exists: {output_dir}")
    resolved.mkdir(parents=True, mode=0o700, exist_ok=False)
    os.chmod(resolved, 0o700)
    if stat.S_IMODE(resolved.stat().st_mode) != 0o700:
        raise RuntimeError(f"failed to enforce 0700 permissions on {output_dir}")
    return resolved


def _format_sanitized_diagnostic(
    step: str,
    code: int | str,
    category: str,
) -> str:
    """Format a sanitized error diagnostic with only step, code, and category (no raw output)."""
    clean_step = re.sub(r"[^a-zA-Z0-9._-]+", "_", str(step)).strip("_") or "unknown"
    clean_code = re.sub(r"[^a-zA-Z0-9._-]+", "_", str(code)).strip("_") or "unknown"
    clean_cat = re.sub(r"[^a-zA-Z0-9._-]+", "_", str(category)).strip("_") or "error"
    return f"step={clean_step} code={clean_code} category={clean_cat}"


def write_synthetic_native_tv_config(
    config_path: Path,
    *,
    instance_name: str,
    data_dir: Path,
    library_dir: Path,
    port: int,
    qbit_port: int | None = None,
) -> tuple[Path, dict[str, Path]]:
    """Write an isolated synthetic native TV + web config with qBittorrent disabled/fixture-only."""
    if qbit_port is None:
        qbit_port = _allocate_loopback_port()
        while qbit_port == port:
            qbit_port = _allocate_loopback_port()
    if (
        not isinstance(qbit_port, int)
        or isinstance(qbit_port, bool)
        or not (1 <= qbit_port <= 65535)
    ):
        raise ValueError("qbit_port must be a valid numeric port (1..65535)")
    if qbit_port == port:
        raise ValueError("qbit_port must be distinct from service port")
    dl_root = library_dir / "downloads"
    media_root = library_dir / "media"
    staging_dir = library_dir / "staging"
    tv_root = media_root / "tv"
    for d in (
        dl_root,
        tv_root,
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
            "usenet = false",
            "media_tv = true",
            "media_movies = false",
            "media_subtitles = false",
            "media_feeds = false",
            "crossseed = false",
            "guardian = false",
            "racer = false",
            "transcode = false",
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
            "[clients.qbittorrent]",
            'id = "synthetic-qbit-fixture"',
            f"url = {_toml_quote(f'http://127.0.0.1:{qbit_port}')}",
            'mode = "external"',
            "read_only = true",
            'default_category = "tv-synthetic"',
            "",
            "[storage]",
            f"download_roots = [{_toml_quote(str(dl_root))}]",
            f"media_roots = [{_toml_quote(str(media_root))}]",
            f"staging_dir = {_toml_quote(str(staging_dir))}",
            "",
            "[media]",
            f"tv_root = {_toml_quote(str(tv_root))}",
            f"movie_root = {_toml_quote(str(media_root / 'movies'))}",
            f"music_root = {_toml_quote(str(media_root / 'music'))}",
            f"book_root = {_toml_quote(str(media_root / 'books'))}",
            "metadata_backfill_enabled = false",
            "",
            "[globe]",
            "enabled = false",
            "auto_detect_wan_home = false",
            "",
        ]
    )
    fd = os.open(config_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(toml_text)
    except Exception:
        os.chmod(config_path, 0o600)
        raise
    storage_paths = {
        "config": config_path,
        "download_roots": dl_root,
        "media_roots": media_root,
        "staging_dir": staging_dir,
    }
    return config_path, storage_paths


def _run_monarr_cli_json(
    binary_path: Path,
    config_path: Path,
    subcommand: str,
    *,
    cwd: Path,
    env: dict[str, str],
    temp_paths: tuple[Path, ...],
    timeout_secs: float = 20.0,
) -> dict[str, object]:
    del temp_paths
    step = f"monarr_{subcommand}"
    try:
        proc = subprocess.run(
            [str(binary_path), "--config", str(config_path), subcommand],
            cwd=str(cwd),
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=timeout_secs,
            check=False,
        )
    except subprocess.TimeoutExpired:
        raise RuntimeError(
            _format_sanitized_diagnostic(step, "timeout", "timeout")
        ) from None
    except OSError:
        raise RuntimeError(
            _format_sanitized_diagnostic(step, "os_error", "io_error")
        ) from None
    except subprocess.SubprocessError:
        raise RuntimeError(
            _format_sanitized_diagnostic(step, "subprocess_error", "process_error")
        ) from None
    if proc.returncode != 0:
        raise RuntimeError(
            _format_sanitized_diagnostic(step, proc.returncode, "exit_nonzero")
        )
    try:
        parsed = json.loads(proc.stdout)
    except (json.JSONDecodeError, ValueError):
        raise RuntimeError(
            _format_sanitized_diagnostic(step, "invalid_json", "parse_error")
        ) from None
    if not isinstance(parsed, dict):
        raise RuntimeError(
            _format_sanitized_diagnostic(step, "non_object_json", "schema_error")
        )
    return parsed


def _read_registered_schema_version(db_path: Path) -> str:
    """Read the highest applied migration version from SQLite read-only."""
    if not db_path.is_file():
        raise FileNotFoundError("disposable SQLite database was not created")
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        row = conn.execute("SELECT MAX(version) FROM schema_migrations").fetchone()
    finally:
        conn.close()
    if not row or row[0] is None:
        raise RuntimeError("schema_migrations table has no registered version")
    return str(int(row[0]))


def _probe_disposable_daemon(
    binary_path: Path,
    config_path: Path,
    *,
    port: int,
    cwd: Path,
    env: dict[str, str],
    timeout_secs: float,
    temp_paths: tuple[Path, ...],
) -> dict[str, object]:
    """Start disposable loopback daemon and observe /livez, /readyz, status, and modules."""
    proc = subprocess.Popen(
        [
            str(binary_path),
            "--config",
            str(config_path),
            "serve",
            "--bind",
            f"127.0.0.1:{port}",
        ],
        cwd=str(cwd),
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    readyz_body: dict[str, object] | None = None
    livez_ok = False
    http_status: dict[str, object] | None = None
    http_modules: list[dict[str, object]] = []
    cli_status: dict[str, object] | None = None
    error_msg: str | None = None

    try:
        deadline = time.monotonic() + timeout_secs
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                try:
                    proc.communicate(timeout=2)
                except subprocess.TimeoutExpired:
                    pass
                exit_code = proc.returncode if proc.returncode is not None else "unknown"
                error_msg = _format_sanitized_diagnostic(
                    "daemon_serve", exit_code, "process_exit"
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
            error_msg = _format_sanitized_diagnostic(
                "http_readyz", "timeout", "readiness_timeout"
            )

        if readyz_body is not None:
            try:
                l_code, l_raw = _loopback_get(port, "/livez", timeout_secs=2.0)
                livez_ok = l_code == 200 and l_raw.strip() == "ok"
                if not livez_ok and error_msg is None:
                    error_msg = _format_sanitized_diagnostic(
                        "http_livez",
                        l_code if l_code != 200 else "unexpected_body",
                        "http_error" if l_code != 200 else "schema_error",
                    )
            except (OSError, ValueError):
                livez_ok = False
                if error_msg is None:
                    error_msg = _format_sanitized_diagnostic(
                        "http_livez", "transport_error", "io_error"
                    )

            try:
                s_code, s_raw = _loopback_get(port, "/api/v1/status", timeout_secs=2.0)
                if s_code == 200:
                    http_status = json.loads(s_raw)
                elif error_msg is None:
                    error_msg = _format_sanitized_diagnostic(
                        "http_status", s_code, "http_error"
                    )
            except (json.JSONDecodeError, ValueError):
                if error_msg is None:
                    error_msg = _format_sanitized_diagnostic(
                        "http_status", "invalid_json", "parse_error"
                    )
            except OSError:
                if error_msg is None:
                    error_msg = _format_sanitized_diagnostic(
                        "http_status", "transport_error", "io_error"
                    )

            try:
                m_code, m_raw = _loopback_get(port, "/api/v1/modules", timeout_secs=2.0)
                if m_code == 200:
                    m_json = json.loads(m_raw)
                    http_modules = [
                        item for item in (m_json.get("modules") or []) if isinstance(item, dict)
                    ]
                elif error_msg is None:
                    error_msg = _format_sanitized_diagnostic(
                        "http_modules", m_code, "http_error"
                    )
            except (json.JSONDecodeError, ValueError):
                if error_msg is None:
                    error_msg = _format_sanitized_diagnostic(
                        "http_modules", "invalid_json", "parse_error"
                    )
            except OSError:
                if error_msg is None:
                    error_msg = _format_sanitized_diagnostic(
                        "http_modules", "transport_error", "io_error"
                    )

            cli_status = _run_monarr_cli_json(
                binary_path,
                config_path,
                "status",
                cwd=cwd,
                env=env,
                temp_paths=temp_paths,
                timeout_secs=timeout_secs,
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

    return {
        "livez_ok": livez_ok,
        "readyz_ok": readyz_body is not None,
        "http_status": http_status,
        "http_modules": http_modules,
        "cli_status": cli_status,
        "error": error_msg,
    }


def build_observed_manifest(
    *,
    digests: dict[str, object],
    schema_version: str,
    check_report: dict[str, object],
    modules_list: list[dict[str, object]],
    helpers_info: dict[str, dict[str, object]],
    storage_paths: dict[str, Path],
    canonical_ids: set[str],
) -> tuple[dict[str, object], list[str]]:
    """Build monarr.installation.v1 from observed measurements only (budgets omitted)."""
    if "sonarr.monitor" not in canonical_ids:
        raise ValueError("canonical workflows.csv missing sonarr.monitor")

    compiled_features: list[str] = []
    seen_features: set[str] = set()
    manifest_modules: list[dict[str, object]] = []

    raw_version = str(check_report.get("version") or "").strip()
    observed_version = raw_version if raw_version else f"observed-{str(digests['binary_sha256'])[:8]}"
    raw_git_sha = str(check_report.get("git_sha") or "").strip()
    observed_revision = (
        raw_git_sha
        if raw_git_sha and raw_git_sha.lower() not in ("unknown", "none", "unset")
        else f"observed-{str(digests['binary_sha256'])[:12]}"
    )

    for mod in modules_list:
        mod_id = str(mod.get("id") or "").strip()
        if not mod_id:
            continue
        feature = map_module_to_feature(mod_id)
        compiled = bool(mod.get("compiled"))
        enabled = bool(mod.get("enabled"))
        state = str(mod.get("state") or "")
        if compiled and feature not in seen_features:
            seen_features.add(feature)
            compiled_features.append(feature)

        entry: dict[str, object] = {
            "name": mod_id,
            "feature": feature,
            "enabled": enabled,
            "verified": compiled and (not enabled or state == "running"),
        }
        if enabled:
            entry["version"] = observed_version
            entry["account"] = SYNTHETIC_ACCOUNT
        manifest_modules.append(entry)

    if not compiled_features:
        raise RuntimeError("no compiled features derived from observed modules")

    helpers_list: list[dict[str, object]] = []
    for name in HELPER_REPORT_SLOTS:
        info = helpers_info[name]
        found = bool(info.get("found_in_path"))
        entry = {
            "name": name,
            # PATH presence alone does not enable or verify a helper in the service.
            "enabled": False,
            "verified": False,
        }
        if found:
            entry["version"] = info["version"]
            entry["sha256"] = info["sha256"]
        helpers_list.append(entry)

    db_healthy = bool(check_report.get("db_healthy"))
    mounts = [
        {
            "role": "config",
            "fs_type": "unknown",
            "ownership": SYNTHETIC_ACCOUNT,
            "verified": storage_paths["config"].is_file(),
        },
        {
            "role": "sqlite_db",
            "fs_type": "unknown",
            "ownership": SYNTHETIC_ACCOUNT,
            "verified": db_healthy,
        },
        {
            "role": "download_roots",
            "fs_type": "unknown",
            "ownership": SYNTHETIC_ACCOUNT,
            "verified": storage_paths["download_roots"].is_dir(),
        },
        {
            "role": "media_roots",
            "fs_type": "unknown",
            "ownership": SYNTHETIC_ACCOUNT,
            "verified": storage_paths["media_roots"].is_dir(),
        },
        {
            "role": "staging_dir",
            "fs_type": "unknown",
            "ownership": SYNTHETIC_ACCOUNT,
            "verified": storage_paths["staging_dir"].is_dir(),
        },
    ]

    manifest: dict[str, object] = {
        "schema": "monarr.installation.v1",
        "redacted": True,
        "instance_id": SYNTHETIC_INSTANCE_ID,
        "build": {
            "revision": observed_revision,
            "profile": "synthetic-disposable-local",
            "features": compiled_features,
            "lock_sha256": digests["cargo_lock_sha256"],
            "image_digest": f"sha256:{digests['binary_sha256']}",
            "schema_version": schema_version,
        },
        "ui": {
            "lock_sha256": digests["ui_lock_sha256"],
            "bundle_sha256": digests["ui_bundle_sha256"],
            "assets": digests["ui_assets"],
            # enable_ui=false and checkout assets do not verify served binary UI.
            "verified": False,
        },
        "modules": manifest_modules,
        "helpers": helpers_list,
        "mounts": mounts,
        # Operator budgets intentionally omitted so evaluator must HOLD.
        "required_workflows": [
            {
                "id": "sonarr.monitor",
                "ownership": "native",
                "fallback_policy": "none",
                "depends_on_modules": ["media-tv"],
                "depends_on_helpers": [],
                "requires_ui": True,
                "verified": True,
            }
        ],
    }
    return manifest, compiled_features


def _contains_sensitive_or_raw_values(
    value: object, forbidden_literals: tuple[str, ...]
) -> bool:
    """Return True if any serialized value leaks raw paths, loopback ports, or forbidden literals."""
    serialized = json.dumps(value, sort_keys=True)
    for lit in forbidden_literals:
        if lit and lit in serialized:
            return True
    if _LOOPBACK_ADDR_RE.search(serialized):
        return True

    def _walk(node: object) -> bool:
        if isinstance(node, dict):
            return any(_walk(k) or _walk(v) for k, v in node.items())
        if isinstance(node, list):
            return any(_walk(item) for item in node)
        if isinstance(node, str):
            if any(lit and lit in node for lit in forbidden_literals):
                return True
            if _RAW_PATH_VALUE_RE.search(node) or _LOOPBACK_ADDR_RE.search(node):
                return True
            if redact_text(node) != node:
                return True
            return False
        return False

    return _walk(value)


def run_observed_installation(
    *,
    binary_path: Path,
    xtask_path: Path,
    repo_root: Path,
    output_dir: Path | None = None,
    timeout_secs: float = 20.0,
    helper_check: bool = False,
) -> tuple[bool, dict[str, object]]:
    """Run read-only observed installation inventory on a disposable local native instance."""
    xtask_bin = validate_executable(xtask_path, "--xtask")
    monarr_bin = validate_executable(binary_path, "--binary")
    repo_root = repo_root.resolve()
    out_dir_resolved = (
        _prepare_new_private_output_dir(output_dir, repo_root)
        if output_dir is not None
        else None
    )

    canonical_ids = load_canonical_workflow_ids(resolve_workflows_csv(repo_root))
    digests = derive_offline_digests(repo_root, monarr_bin)
    helpers_info = discover_path_helpers()

    with tempfile.TemporaryDirectory(prefix="monarr-observed-install-") as raw_dir:
        tmpdir = Path(raw_dir).resolve()
        os.chmod(tmpdir, 0o700)
        if tmpdir == repo_root or repo_root in tmpdir.parents:
            raise RuntimeError("TemporaryDirectory must be outside checkout")
        temp_paths = (tmpdir, Path(raw_dir))

        home_dir = tmpdir / "home"
        config_dir = tmpdir / "config"
        data_dir = tmpdir / "data"
        library_dir = tmpdir / "library"
        for d in (home_dir, config_dir, data_dir, library_dir):
            d.mkdir(parents=True, exist_ok=True)
            os.chmod(d, 0o700)

        port = _allocate_loopback_port()
        qbit_port = _allocate_loopback_port()
        while qbit_port == port:
            qbit_port = _allocate_loopback_port()
        config_path, storage_paths = write_synthetic_native_tv_config(
            config_dir / "monarr.toml",
            instance_name=SYNTHETIC_INSTANCE_ID,
            data_dir=data_dir,
            library_dir=library_dir,
            port=port,
            qbit_port=qbit_port,
        )
        env = _isolated_env(home_dir, config_dir, data_dir, config_path)

        check_report = _run_monarr_cli_json(
            monarr_bin,
            config_path,
            "check",
            cwd=tmpdir,
            env=env,
            temp_paths=temp_paths,
            timeout_secs=timeout_secs,
        )
        modules_cli = _run_monarr_cli_json(
            monarr_bin,
            config_path,
            "modules",
            cwd=tmpdir,
            env=env,
            temp_paths=temp_paths,
            timeout_secs=timeout_secs,
        )
        if helper_check:
            try:
                helper_check_raw = _run_monarr_cli_json(
                    monarr_bin,
                    config_path,
                    "helper-check",
                    cwd=tmpdir,
                    env=env,
                    temp_paths=temp_paths,
                    timeout_secs=timeout_secs,
                )
                helper_check_ok, helper_check_summary = evaluate_helper_check_report(
                    helper_check_raw, helpers_info
                )
            except RuntimeError as exc:
                helper_check_ok = False
                helper_check_summary = {
                    "requested": True,
                    "status": "malformed",
                    "passed": False,
                    "hold_retained": True,
                    "matched_helpers": [],
                    "held_helpers": list(HELPER_REPORT_SLOTS),
                    "mismatched_helpers": [],
                    "helpers": [],
                    "error": str(exc),
                }
        else:
            helper_check_ok = True
            helper_check_summary = {
                "requested": False,
                "status": "not_requested",
                "hold_retained": True,
            }
        daemon = _probe_disposable_daemon(
            monarr_bin,
            config_path,
            port=port,
            cwd=tmpdir,
            env=env,
            timeout_secs=timeout_secs,
            temp_paths=temp_paths,
        )

        schema_version = _read_registered_schema_version(data_dir / "monarr.db")
        modules_list = [
            m
            for m in (
                daemon.get("http_modules")
                or modules_cli.get("modules")
                or []
            )
            if isinstance(m, dict)
        ]

        manifest, compiled_features = build_observed_manifest(
            digests=digests,
            schema_version=schema_version,
            check_report=check_report,
            modules_list=modules_list,
            helpers_info=helpers_info,
            storage_paths=storage_paths,
            canonical_ids=canonical_ids,
        )

        manifest_path = write_private_manifest(
            tmpdir, "observed_installation.v1.json", manifest
        )
        try:
            rc, xtask_out, xtask_err = invoke_check_installation(
                xtask_bin, repo_root, manifest_path
            )
            xtask_error_diag: str | None = None
            if rc != 0:
                xtask_error_diag = _format_sanitized_diagnostic(
                    "xtask_check_installation", rc, "exit_nonzero"
                )
            elif xtask_out is None:
                xtask_error_diag = _format_sanitized_diagnostic(
                    "xtask_check_installation", "missing_output", "schema_error"
                )
            elif xtask_err:
                xtask_error_diag = _format_sanitized_diagnostic(
                    "xtask_check_installation", rc, "stderr_present"
                )
        except (json.JSONDecodeError, ValueError):
            rc = -1
            xtask_out = None
            xtask_error_diag = _format_sanitized_diagnostic(
                "xtask_check_installation", "invalid_json", "parse_error"
            )
        except OSError:
            rc = -1
            xtask_out = None
            xtask_error_diag = _format_sanitized_diagnostic(
                "xtask_check_installation", "os_error", "io_error"
            )

        no_qual = xtask_out is not None and check_no_qualification_claim(xtask_out)
        valid_decision = xtask_out is not None and validate_local_decision(xtask_out)
        no_leak = xtask_out is not None and check_no_output_leakage(xtask_out)
        holds = list(xtask_out.get("installation_holds") or []) if xtask_out else []
        wfs = summarize_workflows(xtask_out) if xtask_out else []
        decision = (xtask_out.get("local_decision") or {}) if xtask_out else {}

        evaluator_held = (
            rc == 0
            and no_qual
            and valid_decision
            and no_leak
            and xtask_out is not None
            and xtask_out.get("safety_hold") is True
            and "missing_budget:all" in holds
            and decision.get("action") == "retain"
            and decision.get("live_switch_authorized") is False
            and decision.get("retirement_authorized") is False
            and decision.get("live_actions_or_proposals") is False
            and wfs
            == [
                {
                    "id": "sonarr.monitor",
                    "status": "held",
                    "holds": ["missing_budget:all", "unverified_ui"],
                }
            ]
        )

        http_status = daemon.get("http_status")
        daemon_ok = (
            bool(daemon.get("livez_ok"))
            and bool(daemon.get("readyz_ok"))
            and isinstance(http_status, dict)
            and http_status.get("instance_name") == SYNTHETIC_INSTANCE_ID
            and daemon.get("error") is None
        )

        passed = (
            evaluator_held
            and daemon_ok
            and bool(check_report.get("db_healthy"))
            and helper_check_ok
        )

        summary: dict[str, object] = {
            "schema": "monarr.observed_installation_summary.v1",
            "passed": passed,
            "redacted": True,
            "readiness_claim": False,
            "qualification_claim": False,
            "disposable_native_instance": True,
            "real_profile_touched": False,
            "live_writes_performed": False,
            "recommendation": "hold_no_switch",
            "observed": {
                "schema_version": schema_version,
                "db_healthy": bool(check_report.get("db_healthy")),
                "db_journal_mode": check_report.get("db_journal_mode"),
                "binary_sha256": digests["binary_sha256"],
                "cargo_lock_sha256": digests["cargo_lock_sha256"],
                "ui_lock_sha256": digests["ui_lock_sha256"],
                "ui_bundle_sha256": digests["ui_bundle_sha256"],
                "ui_enabled": False,
                "ui_verified": False,
                "ui_assets_source": "checkout_unserved",
                "compiled_features_count": len(compiled_features),
                "compiled_features": compiled_features,
                "compiled_features_source": "inferred_from_observed_modules",
                "compiled_features_verified": False,
                "daemon_livez_ok": bool(daemon.get("livez_ok")),
                "daemon_readyz_ok": bool(daemon.get("readyz_ok")),
                "daemon_error": daemon.get("error"),
                "qbittorrent_fixture_mode": "disabled_read_only",
                "helpers_found_in_path": {
                    name: bool(helpers_info[name]["found_in_path"])
                    for name in HELPER_REPORT_SLOTS
                },
                "helpers_enabled_in_service": False,
                "helpers_verified": False,
                "storage_roles": [
                    {
                        "role": m["role"],
                        "fs_type": m["fs_type"],
                        "verified": m["verified"],
                    }
                    for m in manifest["mounts"]
                ],
            },
            "xtask_check": {
                "exit_code": rc,
                "safety_hold": xtask_out.get("safety_hold") if xtask_out else None,
                "installation_holds": holds,
                "workflows": wfs,
                "local_decision_action": decision.get("action"),
                "live_switch_authorized": decision.get("live_switch_authorized"),
                "retirement_authorized": decision.get("retirement_authorized"),
                "error": xtask_error_diag,
            },
            "missing_inventory": {
                "budgets": "intentionally_omitted_operator_budgets",
                "consumers": "not_observed_in_disposable_local_probe",
                "schedules": "not_observed_in_disposable_local_probe",
            },
            "unknowns": [
                "operator_budgets_not_supplied",
                "live_consumers_not_observed",
                "live_schedules_not_observed",
                "filesystem_type_not_measured",
                "ui_disabled_not_served_by_binary",
                "build_features_inferred_from_observed_modules_only",
                "path_helpers_not_enabled_or_verified_in_service",
            ],
            "helper_check": helper_check_summary,
        }

        forbidden_literals = (
            str(tmpdir),
            str(repo_root),
            str(monarr_bin),
            str(xtask_bin),
            str(out_dir_resolved) if out_dir_resolved else "",
        )
        if _contains_sensitive_or_raw_values(manifest, forbidden_literals):
            raise RuntimeError("redacted manifest failed sensitive/raw path check")
        if xtask_out is not None and _contains_sensitive_or_raw_values(
            xtask_out, forbidden_literals
        ):
            raise RuntimeError("redacted evaluator response failed sensitive/raw path check")
        if _contains_sensitive_or_raw_values(summary, forbidden_literals):
            raise RuntimeError("redacted summary failed sensitive/raw path check")

        if out_dir_resolved is not None:
            write_private_manifest(out_dir_resolved, "observed_installation.v1.json", manifest)
            if xtask_out is not None:
                write_private_manifest(out_dir_resolved, "xtask_report.json", xtask_out)
            write_private_manifest(out_dir_resolved, "summary.json", summary)

        return passed, summary


class ObservedInstallationTests(unittest.TestCase):
    """Focused stdlib regressions for observed installation inventory."""

    def test_map_module_to_feature_handles_aliases(self) -> None:
        self.assertEqual(map_module_to_feature("cross-seed"), "crossseed")
        self.assertEqual(map_module_to_feature("media-server"), "mediaserver")
        self.assertEqual(map_module_to_feature("media-tv"), "media-tv")
        self.assertEqual(map_module_to_feature("web"), "web")

    def test_observed_installation_omits_budgets_holds_and_redacts_summary(self) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        xtask_stub_src = (
            "#!/usr/bin/env python3\n"
            "import json, sys\n"
            "manifest = json.load(open(sys.argv[2], encoding='utf-8'))\n"
            "inst_holds = ['missing_budget:all'] if 'budgets' not in manifest else []\n"
            "ui_verified = bool((manifest.get('ui') or {}).get('verified'))\n"
            "wfs = []\n"
            "for wf in manifest['required_workflows']:\n"
            "    wf_holds = list(inst_holds)\n"
            "    if wf.get('requires_ui') and not ui_verified:\n"
            "        wf_holds.append('unverified_ui')\n"
            "    wf_holds = sorted(set(wf_holds))\n"
            "    wfs.append({'id': wf['id'], 'status': 'held' if wf_holds else 'ready', 'holds': wf_holds})\n"
            "print(json.dumps({\n"
            "    'schema': 'monarr.installation_check.v1',\n"
            "    'evidence_intake_only': True,\n"
            "    'qualification_claim': False,\n"
            "    'safety_hold': bool(inst_holds or any(w['holds'] for w in wfs)),\n"
            "    'installation_holds': inst_holds,\n"
            "    'workflows': wfs,\n"
            "    'local_decision': {\n"
            "        'action': 'retain',\n"
            "        'live_switch_authorized': False,\n"
            "        'retirement_authorized': False,\n"
            "        'references_source': 'declared_inputs',\n"
            "        'boot_proof': False,\n"
            "        'live_actions_or_proposals': False,\n"
            "        'blocked_workflows': [w['id'] for w in wfs if w['status'] == 'held'],\n"
            "        'return_points': [],\n"
            "    },\n"
            "}))\n"
        )
        monarr_stub_src = (
            "#!/usr/bin/env python3\n"
            "import argparse, http.server, json, os, re, sqlite3\n"
            "from pathlib import Path\n"
            "p = argparse.ArgumentParser()\n"
            "p.add_argument('--config', required=True)\n"
            "sub = p.add_subparsers(dest='cmd', required=True)\n"
            "sub.add_parser('check')\n"
            "sub.add_parser('modules')\n"
            "sub.add_parser('status')\n"
            "srv = sub.add_parser('serve')\n"
            "srv.add_argument('--bind', required=True)\n"
            "args = p.parse_args()\n"
            "cfg = open(args.config, encoding='utf-8').read()\n"
            "inst = re.search(r'instance_name\\s*=\\s*\"([^\"]+)\"', cfg).group(1)\n"
            "data_dir = Path(re.search(r'data_dir\\s*=\\s*\"([^\"]+)\"', cfg).group(1))\n"
            "db = data_dir / 'monarr.db'\n"
            "conn = sqlite3.connect(db)\n"
            "conn.execute('CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY)')\n"
            "conn.execute('INSERT OR IGNORE INTO schema_migrations(version) VALUES (61)')\n"
            "conn.commit(); conn.close()\n"
            "mods = [\n"
            "    {'id': 'media-tv', 'compiled': True, 'enabled': True, 'state': 'running'},\n"
            "    {'id': 'web', 'compiled': True, 'enabled': True, 'state': 'running'},\n"
            "    {'id': 'cross-seed', 'compiled': True, 'enabled': False, 'state': 'disabled'},\n"
            "    {'id': 'usenet', 'compiled': False, 'enabled': False, 'state': 'not_compiled'},\n"
            "]\n"
            "if args.cmd == 'check':\n"
            "    print(json.dumps({'version': '0.1.0', 'git_sha': 'abc1234', 'db_healthy': True, 'db_journal_mode': 'wal'}))\n"
            "elif args.cmd == 'modules':\n"
            "    print(json.dumps({'modules': mods}))\n"
            "elif args.cmd == 'status':\n"
            "    print(json.dumps({'status': {'instance_name': inst, 'db_journal_mode': 'wal'}, 'modules': mods}))\n"
            "elif args.cmd == 'serve':\n"
            "    host, port_s = args.bind.rsplit(':', 1)\n"
            "    class H(http.server.BaseHTTPRequestHandler):\n"
            "        def log_message(self, *a): pass\n"
            "        def do_GET(self):\n"
            "            if self.path == '/livez':\n"
            "                self.send_response(200); self.end_headers(); self.wfile.write(b'ok'); return\n"
            "            if self.path == '/readyz':\n"
            "                body = json.dumps({'status': 'ok', 'service': 'monarr'}).encode()\n"
            "            elif self.path == '/api/v1/status':\n"
            "                body = json.dumps({'instance_name': inst, 'db_journal_mode': 'wal'}).encode()\n"
            "            elif self.path == '/api/v1/modules':\n"
            "                body = json.dumps({'modules': mods}).encode()\n"
            "            else:\n"
            "                self.send_response(404); self.end_headers(); return\n"
            "            self.send_response(200); self.send_header('Content-Type', 'application/json'); self.end_headers(); self.wfile.write(body)\n"
            "    http.server.HTTPServer((host, int(port_s)), H).serve_forever()\n"
        )

        with tempfile.TemporaryDirectory(prefix="monarr-observed-test-") as raw_dir:
            tmp = Path(raw_dir)
            xtask_stub = tmp / "xtask_stub.py"
            xtask_stub.write_text(xtask_stub_src, encoding="utf-8")
            os.chmod(xtask_stub, 0o700)

            monarr_stub = tmp / "monarr_stub.py"
            monarr_stub.write_text(monarr_stub_src, encoding="utf-8")
            os.chmod(monarr_stub, 0o700)

            out_dir = tmp / "private_out"
            ok, summary = run_observed_installation(
                binary_path=monarr_stub,
                xtask_path=xtask_stub,
                repo_root=repo_root,
                output_dir=out_dir,
                timeout_secs=10.0,
            )
            self.assertTrue(ok, msg=json.dumps(summary, indent=2))
            self.assertEqual(summary["observed"]["schema_version"], "61")
            self.assertEqual(
                summary["observed"]["compiled_features"],
                ["media-tv", "web", "crossseed"],
            )
            self.assertEqual(summary["xtask_check"]["installation_holds"], ["missing_budget:all"])
            self.assertEqual(
                summary["xtask_check"]["workflows"],
                [
                    {
                        "id": "sonarr.monitor",
                        "status": "held",
                        "holds": ["missing_budget:all", "unverified_ui"],
                    }
                ],
            )
            self.assertEqual(summary["xtask_check"]["local_decision_action"], "retain")
            self.assertFalse(summary["xtask_check"]["live_switch_authorized"])
            self.assertFalse(summary["xtask_check"]["retirement_authorized"])
            self.assertFalse(summary["readiness_claim"])
            self.assertFalse(summary["qualification_claim"])
            self.assertFalse(summary["observed"]["ui_verified"])
            self.assertFalse(summary["observed"]["compiled_features_verified"])
            self.assertEqual(
                summary["observed"]["compiled_features_source"],
                "inferred_from_observed_modules",
            )
            self.assertFalse(summary["observed"]["helpers_verified"])
            self.assertFalse(summary["live_writes_performed"])
            self.assertEqual(summary["recommendation"], "hold_no_switch")
            self.assertIn("budgets", summary["missing_inventory"])
            self.assertIn("consumers", summary["missing_inventory"])
            self.assertIn("schedules", summary["missing_inventory"])
            self.assertEqual(stat.S_IMODE(out_dir.stat().st_mode), 0o700)
            self.assertTrue((out_dir / "summary.json").is_file())
            self.assertEqual(stat.S_IMODE((out_dir / "summary.json").stat().st_mode), 0o600)

            with self.assertRaises(ValueError):
                run_observed_installation(
                    binary_path=monarr_stub,
                    xtask_path=xtask_stub,
                    repo_root=repo_root,
                    output_dir=out_dir,
                    timeout_secs=10.0,
                )

            # Rerunning without --output-dir succeeds cleanly without leaking.
            with contextlib.redirect_stdout(io.StringIO()):
                rc = main(
                    [
                        "--binary",
                        str(monarr_stub),
                        "--xtask",
                        str(xtask_stub),
                        "--repo-root",
                        str(repo_root),
                    ]
                )
            self.assertEqual(rc, 0)

    def test_synthetic_qbit_uses_valid_distinct_loopback_port(self) -> None:
        with tempfile.TemporaryDirectory(prefix="monarr-qbit-port-test-") as raw_dir:
            tmp = Path(raw_dir)
            service_port = _allocate_loopback_port()
            cfg_path, _ = write_synthetic_native_tv_config(
                tmp / "monarr.toml",
                instance_name=SYNTHETIC_INSTANCE_ID,
                data_dir=tmp / "data",
                library_dir=tmp / "library",
                port=service_port,
            )
            cfg_text = cfg_path.read_text(encoding="utf-8")
            self.assertIn(f'bind_addr = "127.0.0.1:{service_port}"', cfg_text)
            qbit_match = re.search(
                r'\[clients\.qbittorrent\][^\[]*url\s*=\s*"http://127\.0\.0\.1:(\d+)"',
                cfg_text,
            )
            self.assertIsNotNone(qbit_match, msg=cfg_text)
            qbit_port = int(qbit_match.group(1))
            self.assertGreaterEqual(qbit_port, 1)
            self.assertLessEqual(qbit_port, 65535)
            self.assertNotEqual(qbit_port, service_port)

            with self.assertRaises(ValueError):
                write_synthetic_native_tv_config(
                    tmp / "bad_zero.toml",
                    instance_name=SYNTHETIC_INSTANCE_ID,
                    data_dir=tmp / "data",
                    library_dir=tmp / "library",
                    port=service_port,
                    qbit_port=0,
                )
            with self.assertRaises(ValueError):
                write_synthetic_native_tv_config(
                    tmp / "bad_same.toml",
                    instance_name=SYNTHETIC_INSTANCE_ID,
                    data_dir=tmp / "data",
                    library_dir=tmp / "library",
                    port=service_port,
                    qbit_port=service_port,
                )

    def test_error_diagnostics_omit_raw_output_and_disclose_step_code_category(self) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory(prefix="monarr-diag-test-") as raw_dir:
            tmp = Path(raw_dir)
            cfg_path = tmp / "monarr.toml"
            cfg_path.write_text("[general]\n", encoding="utf-8")
            env = dict(os.environ)

            failing_cli = tmp / "failing_cli.py"
            failing_cli.write_text(
                "#!/usr/bin/env python3\n"
                "import sys\n"
                "if sys.argv[3] == 'check':\n"
                "    sys.stderr.write('RAW_STDERR_SECRET_MARKER /Users/alice/leak\\n')\n"
                "    sys.exit(2)\n"
                "sys.stdout.write('RAW_STDOUT_SECRET_MARKER {not json')\n",
                encoding="utf-8",
            )
            os.chmod(failing_cli, 0o700)

            with self.assertRaises(RuntimeError) as ctx_exit:
                _run_monarr_cli_json(
                    failing_cli,
                    cfg_path,
                    "check",
                    cwd=tmp,
                    env=env,
                    temp_paths=(tmp,),
                )
            self.assertEqual(
                str(ctx_exit.exception),
                "step=monarr_check code=2 category=exit_nonzero",
            )
            self.assertNotIn("RAW_STDERR_SECRET_MARKER", str(ctx_exit.exception))

            with self.assertRaises(RuntimeError) as ctx_json:
                _run_monarr_cli_json(
                    failing_cli,
                    cfg_path,
                    "modules",
                    cwd=tmp,
                    env=env,
                    temp_paths=(tmp,),
                )
            self.assertEqual(
                str(ctx_json.exception),
                "step=monarr_modules code=invalid_json category=parse_error",
            )
            self.assertNotIn("RAW_STDOUT_SECRET_MARKER", str(ctx_json.exception))

            failing_daemon = tmp / "failing_daemon.py"
            failing_daemon.write_text(
                "#!/usr/bin/env python3\n"
                "import sys\n"
                "sys.stderr.write('RAW_DAEMON_STDERR_MARKER\\n')\n"
                "sys.exit(3)\n",
                encoding="utf-8",
            )
            os.chmod(failing_daemon, 0o700)
            daemon_res = _probe_disposable_daemon(
                failing_daemon,
                cfg_path,
                port=_allocate_loopback_port(),
                cwd=tmp,
                env=env,
                timeout_secs=2.0,
                temp_paths=(tmp,),
            )
            self.assertEqual(
                daemon_res["error"],
                "step=daemon_serve code=3 category=process_exit",
            )
            self.assertNotIn("RAW_DAEMON_STDERR_MARKER", str(daemon_res["error"]))

            xtask_fail = tmp / "xtask_fail.py"
            xtask_fail.write_text(
                "#!/usr/bin/env python3\n"
                "import sys\n"
                "sys.stderr.write('RAW_XTASK_STDERR_MARKER\\n')\n"
                "sys.exit(4)\n",
                encoding="utf-8",
            )
            os.chmod(xtask_fail, 0o700)

            monarr_ok = tmp / "monarr_ok.py"
            monarr_ok.write_text(
                "#!/usr/bin/env python3\n"
                "import argparse, http.server, json, re, sqlite3\n"
                "from pathlib import Path\n"
                "p = argparse.ArgumentParser()\n"
                "p.add_argument('--config', required=True)\n"
                "sub = p.add_subparsers(dest='cmd', required=True)\n"
                "sub.add_parser('check')\n"
                "sub.add_parser('modules')\n"
                "sub.add_parser('status')\n"
                "srv = sub.add_parser('serve')\n"
                "srv.add_argument('--bind', required=True)\n"
                "args = p.parse_args()\n"
                "cfg = open(args.config, encoding='utf-8').read()\n"
                "inst = re.search(r'instance_name\\s*=\\s*\"([^\"]+)\"', cfg).group(1)\n"
                "data_dir = Path(re.search(r'data_dir\\s*=\\s*\"([^\"]+)\"', cfg).group(1))\n"
                "conn = sqlite3.connect(data_dir / 'monarr.db')\n"
                "conn.execute('CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY)')\n"
                "conn.execute('INSERT OR IGNORE INTO schema_migrations(version) VALUES (61)')\n"
                "conn.commit(); conn.close()\n"
                "mods = [{'id': 'media-tv', 'compiled': True, 'enabled': True, 'state': 'running'}, {'id': 'web', 'compiled': True, 'enabled': True, 'state': 'running'}]\n"
                "if args.cmd == 'check':\n"
                "    print(json.dumps({'version': '0.1.0', 'git_sha': 'abc1234', 'db_healthy': True, 'db_journal_mode': 'wal'}))\n"
                "elif args.cmd == 'modules':\n"
                "    print(json.dumps({'modules': mods}))\n"
                "elif args.cmd == 'status':\n"
                "    print(json.dumps({'status': {'instance_name': inst}, 'modules': mods}))\n"
                "elif args.cmd == 'serve':\n"
                "    host, port_s = args.bind.rsplit(':', 1)\n"
                "    class H(http.server.BaseHTTPRequestHandler):\n"
                "        def log_message(self, *a): pass\n"
                "        def do_GET(self):\n"
                "            if self.path == '/livez':\n"
                "                self.send_response(200); self.end_headers(); self.wfile.write(b'ok'); return\n"
                "            if self.path == '/readyz':\n"
                "                body = json.dumps({'status': 'ok', 'service': 'monarr'}).encode()\n"
                "            elif self.path == '/api/v1/status':\n"
                "                body = json.dumps({'instance_name': inst}).encode()\n"
                "            elif self.path == '/api/v1/modules':\n"
                "                body = json.dumps({'modules': mods}).encode()\n"
                "            else:\n"
                "                self.send_response(404); self.end_headers(); return\n"
                "            self.send_response(200); self.send_header('Content-Type', 'application/json'); self.end_headers(); self.wfile.write(body)\n"
                "    http.server.HTTPServer((host, int(port_s)), H).serve_forever()\n",
                encoding="utf-8",
            )
            os.chmod(monarr_ok, 0o700)

            ok, summary = run_observed_installation(
                binary_path=monarr_ok,
                xtask_path=xtask_fail,
                repo_root=repo_root,
                timeout_secs=5.0,
            )
            self.assertFalse(ok)
            self.assertEqual(
                summary["xtask_check"]["error"],
                "step=xtask_check_installation code=4 category=exit_nonzero",
            )
            self.assertNotIn("RAW_XTASK_STDERR_MARKER", json.dumps(summary))

    def test_sensitive_or_raw_values_accepts_safe_scalars_and_rejects_paths_and_secrets(
        self,
    ) -> None:
        safe_payload = {
            "empty": "",
            "recommendation": "hold_no_switch",
            "schema_version": "61",
            "db_journal_mode": "wal",
            "version": "0.1.0",
            "digest": "sha256:0123456789abcdef",
            "diagnostic": "step=xtask_check_installation code=4 category=exit_nonzero",
            "helper_version": "ffmpeg version 6.1.1",
            "docs_url": "https://example.com/docs",
            "date_label": "2026/12/13",
            "count": 3,
            "ok": True,
            "missing": None,
        }
        self.assertFalse(
            _contains_sensitive_or_raw_values(safe_payload, ("forbidden-token",))
        )

        rejected_values = [
            "/",
            "/etc/passwd",
            "/opt/homebrew/bin/ffmpeg",
            "/Users/alice/monarr",
            str(Path("/Volumes") / "Example" / "media"),
            "/home/bob/.config",
            "/tmp/monarr-123",
            "/var/folders/ab/cd/T/x",
            "error reading /Users/alice/secret.toml",
            "config=/etc/monarr/monarr.toml",
            "embedded/Users/alice/file",
            "embedded/private/tmp/file",
            "C:\\Users\\alice\\monarr",
            "D:/monarr/data",
            "failed at C:\\Windows\\System32",
            "\\\\server\\share\\monarr",
            "http://127.0.0.1:8080/readyz",
            "http://localhost:9090/status",
            "http://[::1]:8080/livez",
            "Bearer top-secret-token",
            "api_key=supersecret",
            "contains forbidden-token inside",
        ]
        for bad in rejected_values:
            with self.subTest(bad=bad):
                self.assertTrue(
                    _contains_sensitive_or_raw_values(
                        {"field": bad}, ("forbidden-token",)
                    )
                )

    def test_persisted_private_outputs_reject_raw_values_in_manifest_or_xtask_response(
        self,
    ) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        monarr_tmpl = (
            "#!/usr/bin/env python3\n"
            "import argparse, http.server, json, re, sqlite3\n"
            "from pathlib import Path\n"
            "p = argparse.ArgumentParser()\n"
            "p.add_argument('--config', required=True)\n"
            "sub = p.add_subparsers(dest='cmd', required=True)\n"
            "sub.add_parser('check')\n"
            "sub.add_parser('modules')\n"
            "sub.add_parser('status')\n"
            "srv = sub.add_parser('serve')\n"
            "srv.add_argument('--bind', required=True)\n"
            "args = p.parse_args()\n"
            "cfg = open(args.config, encoding='utf-8').read()\n"
            "inst = re.search(r'instance_name\\s*=\\s*\"([^\"]+)\"', cfg).group(1)\n"
            "data_dir = Path(re.search(r'data_dir\\s*=\\s*\"([^\"]+)\"', cfg).group(1))\n"
            "conn = sqlite3.connect(data_dir / 'monarr.db')\n"
            "conn.execute('CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY)')\n"
            "conn.execute('INSERT OR IGNORE INTO schema_migrations(version) VALUES (61)')\n"
            "conn.commit(); conn.close()\n"
            "mods = [{'id': 'media-tv', 'compiled': True, 'enabled': True, 'state': 'running'}, {'id': 'web', 'compiled': True, 'enabled': True, 'state': 'running'}]\n"
            "if args.cmd == 'check':\n"
            "    print(json.dumps({'version': __VERSION__, 'git_sha': 'abc1234', 'db_healthy': True, 'db_journal_mode': 'wal'}))\n"
            "elif args.cmd == 'modules':\n"
            "    print(json.dumps({'modules': mods}))\n"
            "elif args.cmd == 'status':\n"
            "    print(json.dumps({'status': {'instance_name': inst}, 'modules': mods}))\n"
            "elif args.cmd == 'serve':\n"
            "    host, port_s = args.bind.rsplit(':', 1)\n"
            "    class H(http.server.BaseHTTPRequestHandler):\n"
            "        def log_message(self, *a): pass\n"
            "        def do_GET(self):\n"
            "            if self.path == '/livez':\n"
            "                self.send_response(200); self.end_headers(); self.wfile.write(b'ok'); return\n"
            "            if self.path == '/readyz':\n"
            "                body = json.dumps({'status': 'ok', 'service': 'monarr'}).encode()\n"
            "            elif self.path == '/api/v1/status':\n"
            "                body = json.dumps({'instance_name': inst}).encode()\n"
            "            elif self.path == '/api/v1/modules':\n"
            "                body = json.dumps({'modules': mods}).encode()\n"
            "            else:\n"
            "                self.send_response(404); self.end_headers(); return\n"
            "            self.send_response(200); self.send_header('Content-Type', 'application/json'); self.end_headers(); self.wfile.write(body)\n"
            "    http.server.HTTPServer((host, int(port_s)), H).serve_forever()\n"
        )
        xtask_tmpl = (
            "#!/usr/bin/env python3\n"
            "import json\n"
            "print(json.dumps({\n"
            "    'schema': 'monarr.installation_check.v1',\n"
            "    'evidence_intake_only': True,\n"
            "    'qualification_claim': False,\n"
            "    'safety_hold': True,\n"
            "    'installation_holds': ['missing_budget:all'],\n"
            "    'workflows': [{'id': 'sonarr.monitor', 'status': 'held', 'holds': ['missing_budget:all']}],\n"
            "    'local_decision': {\n"
            "        'action': 'retain',\n"
            "        'live_switch_authorized': False,\n"
            "        'retirement_authorized': False,\n"
            "        'references_source': __REF_SRC__,\n"
            "        'boot_proof': False,\n"
            "        'live_actions_or_proposals': False,\n"
            "        'blocked_workflows': ['sonarr.monitor'],\n"
            "        'return_points': [],\n"
            "    },\n"
            "}))\n"
        )
        cases = [
            ("manifest_leak", "'/Users/alice/leak'", "'declared_inputs'"),
            ("xtask_leak", "'0.1.0'", "'/Users/alice/leak'"),
        ]
        with tempfile.TemporaryDirectory(prefix="monarr-redact-persist-test-") as raw_dir:
            tmp = Path(raw_dir)
            for idx, (label, version_lit, ref_src_lit) in enumerate(cases):
                with self.subTest(case=label):
                    monarr_stub = tmp / f"monarr_{idx}.py"
                    monarr_stub.write_text(
                        monarr_tmpl.replace("__VERSION__", version_lit),
                        encoding="utf-8",
                    )
                    os.chmod(monarr_stub, 0o700)

                    xtask_stub = tmp / f"xtask_{idx}.py"
                    xtask_stub.write_text(
                        xtask_tmpl.replace("__REF_SRC__", ref_src_lit),
                        encoding="utf-8",
                    )
                    os.chmod(xtask_stub, 0o700)

                    out_dir = tmp / f"out_{idx}"
                    with self.assertRaises(RuntimeError):
                        run_observed_installation(
                            binary_path=monarr_stub,
                            xtask_path=xtask_stub,
                            repo_root=repo_root,
                            output_dir=out_dir,
                            timeout_secs=5.0,
                        )
                    for fname in (
                        "observed_installation.v1.json",
                        "xtask_report.json",
                        "summary.json",
                    ):
                        self.assertFalse((out_dir / fname).exists())

    def test_no_unearned_authority_and_api_cli_gate_failures(self) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory(prefix="monarr-authority-test-") as raw_dir:
            tmp = Path(raw_dir)
            cfg_path = tmp / "monarr.toml"
            cfg_path.write_text("[general]\n", encoding="utf-8")
            dl_dir = tmp / "dl"
            media_dir = tmp / "media"
            staging_dir = tmp / "staging"
            for d in (dl_dir, media_dir, staging_dir):
                d.mkdir()
            storage_paths = {
                "config": cfg_path,
                "download_roots": dl_dir,
                "media_roots": media_dir,
                "staging_dir": staging_dir,
            }
            digests = {
                "binary_sha256": "1" * 64,
                "cargo_lock_sha256": "2" * 64,
                "ui_lock_sha256": "3" * 64,
                "ui_bundle_sha256": "4" * 64,
                "ui_assets": {"index.html": "5" * 64},
            }
            helpers_info = {
                "ffmpeg": {"found_in_path": True, "version": "6.1.1", "sha256": "a" * 64},
                "ffprobe": {"found_in_path": False, "version": None, "sha256": None},
                "par2": {"found_in_path": True, "version": "0.8.1", "sha256": "b" * 64},
            }
            manifest, features = build_observed_manifest(
                digests=digests,
                schema_version="61",
                check_report={"version": "0.1.0", "git_sha": "abc1234", "db_healthy": True},
                modules_list=[
                    {"id": "media-tv", "compiled": True, "enabled": True, "state": "running"},
                    {"id": "web", "compiled": True, "enabled": True, "state": "running"},
                ],
                helpers_info=helpers_info,
                storage_paths=storage_paths,
                canonical_ids={"sonarr.monitor"},
            )
            self.assertEqual(features, ["media-tv", "web"])
            self.assertNotIn("budgets", manifest)
            self.assertFalse(manifest["ui"]["verified"])
            for helper in manifest["helpers"]:
                self.assertFalse(helper["enabled"])
                self.assertFalse(helper["verified"])
            for mount in manifest["mounts"]:
                self.assertEqual(mount["fs_type"], "unknown")
            self.assertFalse(_contains_sensitive_or_raw_values(manifest, (str(tmp),)))

            monarr_bad_db = tmp / "monarr_bad_db.py"
            monarr_bad_db.write_text(
                "#!/usr/bin/env python3\n"
                "import argparse, http.server, json, re, sqlite3\n"
                "from pathlib import Path\n"
                "p = argparse.ArgumentParser()\n"
                "p.add_argument('--config', required=True)\n"
                "sub = p.add_subparsers(dest='cmd', required=True)\n"
                "sub.add_parser('check')\n"
                "sub.add_parser('modules')\n"
                "sub.add_parser('status')\n"
                "srv = sub.add_parser('serve')\n"
                "srv.add_argument('--bind', required=True)\n"
                "args = p.parse_args()\n"
                "cfg = open(args.config, encoding='utf-8').read()\n"
                "inst = re.search(r'instance_name\\s*=\\s*\"([^\"]+)\"', cfg).group(1)\n"
                "data_dir = Path(re.search(r'data_dir\\s*=\\s*\"([^\"]+)\"', cfg).group(1))\n"
                "conn = sqlite3.connect(data_dir / 'monarr.db')\n"
                "conn.execute('CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY)')\n"
                "conn.execute('INSERT OR IGNORE INTO schema_migrations(version) VALUES (61)')\n"
                "conn.commit(); conn.close()\n"
                "mods = [{'id': 'media-tv', 'compiled': True, 'enabled': True, 'state': 'running'}, {'id': 'web', 'compiled': True, 'enabled': True, 'state': 'running'}]\n"
                "if args.cmd == 'check':\n"
                "    print(json.dumps({'version': '0.1.0', 'git_sha': 'abc1234', 'db_healthy': False, 'db_journal_mode': 'wal'}))\n"
                "elif args.cmd == 'modules':\n"
                "    print(json.dumps({'modules': mods}))\n"
                "elif args.cmd == 'status':\n"
                "    print(json.dumps({'status': {'instance_name': inst}, 'modules': mods}))\n"
                "elif args.cmd == 'serve':\n"
                "    host, port_s = args.bind.rsplit(':', 1)\n"
                "    class H(http.server.BaseHTTPRequestHandler):\n"
                "        def log_message(self, *a): pass\n"
                "        def do_GET(self):\n"
                "            if self.path == '/livez':\n"
                "                self.send_response(200); self.end_headers(); self.wfile.write(b'ok'); return\n"
                "            if self.path == '/readyz':\n"
                "                body = json.dumps({'status': 'ok', 'service': 'monarr'}).encode()\n"
                "            elif self.path == '/api/v1/status':\n"
                "                body = json.dumps({'instance_name': inst}).encode()\n"
                "            elif self.path == '/api/v1/modules':\n"
                "                body = json.dumps({'modules': mods}).encode()\n"
                "            else:\n"
                "                self.send_response(404); self.end_headers(); return\n"
                "            self.send_response(200); self.send_header('Content-Type', 'application/json'); self.end_headers(); self.wfile.write(body)\n"
                "    http.server.HTTPServer((host, int(port_s)), H).serve_forever()\n",
                encoding="utf-8",
            )
            os.chmod(monarr_bad_db, 0o700)

            xtask_stub = tmp / "xtask_stub.py"
            xtask_stub.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys\n"
                "manifest = json.load(open(sys.argv[2], encoding='utf-8'))\n"
                "inst_holds = ['missing_budget:all'] if 'budgets' not in manifest else []\n"
                "ui_verified = bool((manifest.get('ui') or {}).get('verified'))\n"
                "wfs = []\n"
                "for wf in manifest['required_workflows']:\n"
                "    wf_holds = sorted(set(inst_holds + (['unverified_ui'] if wf.get('requires_ui') and not ui_verified else [])))\n"
                "    wfs.append({'id': wf['id'], 'status': 'held' if wf_holds else 'ready', 'holds': wf_holds})\n"
                "print(json.dumps({\n"
                "    'schema': 'monarr.installation_check.v1',\n"
                "    'evidence_intake_only': True,\n"
                "    'qualification_claim': False,\n"
                "    'safety_hold': True,\n"
                "    'installation_holds': inst_holds,\n"
                "    'workflows': wfs,\n"
                "    'local_decision': {\n"
                "        'action': 'retain',\n"
                "        'live_switch_authorized': False,\n"
                "        'retirement_authorized': False,\n"
                "        'references_source': 'declared_inputs',\n"
                "        'boot_proof': False,\n"
                "        'live_actions_or_proposals': False,\n"
                "        'blocked_workflows': ['sonarr.monitor'],\n"
                "        'return_points': [],\n"
                "    },\n"
                "}))\n",
                encoding="utf-8",
            )
            os.chmod(xtask_stub, 0o700)

            ok, summary = run_observed_installation(
                binary_path=monarr_bad_db,
                xtask_path=xtask_stub,
                repo_root=repo_root,
                timeout_secs=5.0,
            )
            self.assertFalse(ok)
            self.assertFalse(summary["observed"]["db_healthy"])
            self.assertTrue(summary["observed"]["daemon_livez_ok"])
            self.assertTrue(summary["observed"]["daemon_readyz_ok"])
            self.assertFalse(summary["readiness_claim"])
            self.assertFalse(summary["qualification_claim"])
            self.assertFalse(_contains_sensitive_or_raw_values(summary, (str(tmp), str(repo_root))))

    def _make_helper_check_stubs(self, tmp: Path, helper_check_body: str) -> tuple[Path, Path]:
        xtask_stub = tmp / "xtask_hc_stub.py"
        xtask_stub.write_text(
            "#!/usr/bin/env python3\n"
            "import json, sys\n"
            "manifest = json.load(open(sys.argv[2], encoding='utf-8'))\n"
            "inst_holds = ['missing_budget:all'] if 'budgets' not in manifest else []\n"
            "ui_verified = bool((manifest.get('ui') or {}).get('verified'))\n"
            "wfs = []\n"
            "for wf in manifest['required_workflows']:\n"
            "    wf_holds = sorted(set(inst_holds + (['unverified_ui'] if wf.get('requires_ui') and not ui_verified else [])))\n"
            "    wfs.append({'id': wf['id'], 'status': 'held' if wf_holds else 'ready', 'holds': wf_holds})\n"
            "print(json.dumps({\n"
            "    'schema': 'monarr.installation_check.v1',\n"
            "    'evidence_intake_only': True,\n"
            "    'qualification_claim': False,\n"
            "    'safety_hold': True,\n"
            "    'installation_holds': inst_holds,\n"
            "    'workflows': wfs,\n"
            "    'local_decision': {\n"
            "        'action': 'retain',\n"
            "        'live_switch_authorized': False,\n"
            "        'retirement_authorized': False,\n"
            "        'references_source': 'declared_inputs',\n"
            "        'boot_proof': False,\n"
            "        'live_actions_or_proposals': False,\n"
            "        'blocked_workflows': ['sonarr.monitor'],\n"
            "        'return_points': [],\n"
            "    },\n"
            "}))\n",
            encoding="utf-8",
        )
        os.chmod(xtask_stub, 0o700)

        monarr_stub = tmp / "monarr_hc_stub.py"
        monarr_stub.write_text(
            "#!/usr/bin/env python3\n"
            "import argparse, http.server, json, re, sqlite3, sys\n"
            "from pathlib import Path\n"
            "p = argparse.ArgumentParser()\n"
            "p.add_argument('--config', required=True)\n"
            "sub = p.add_subparsers(dest='cmd', required=True)\n"
            "sub.add_parser('check')\n"
            "sub.add_parser('modules')\n"
            "sub.add_parser('status')\n"
            "sub.add_parser('helper-check')\n"
            "srv = sub.add_parser('serve')\n"
            "srv.add_argument('--bind', required=True)\n"
            "args = p.parse_args()\n"
            "cfg = open(args.config, encoding='utf-8').read()\n"
            "inst = re.search(r'instance_name\\s*=\\s*\"([^\"]+)\"', cfg).group(1)\n"
            "data_dir = Path(re.search(r'data_dir\\s*=\\s*\"([^\"]+)\"', cfg).group(1))\n"
            "conn = sqlite3.connect(data_dir / 'monarr.db')\n"
            "conn.execute('CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY)')\n"
            "conn.execute('INSERT OR IGNORE INTO schema_migrations(version) VALUES (61)')\n"
            "conn.commit(); conn.close()\n"
            "mods = [{'id': 'media-tv', 'compiled': True, 'enabled': True, 'state': 'running'}, {'id': 'web', 'compiled': True, 'enabled': True, 'state': 'running'}]\n"
            "if args.cmd == 'check':\n"
            "    print(json.dumps({'version': '0.1.0', 'git_sha': 'abc1234', 'db_healthy': True, 'db_journal_mode': 'wal'}))\n"
            "elif args.cmd == 'modules':\n"
            "    print(json.dumps({'modules': mods}))\n"
            "elif args.cmd == 'status':\n"
            "    print(json.dumps({'status': {'instance_name': inst}, 'modules': mods}))\n"
            "elif args.cmd == 'helper-check':\n"
            f"{helper_check_body}\n"
            "elif args.cmd == 'serve':\n"
            "    host, port_s = args.bind.rsplit(':', 1)\n"
            "    class H(http.server.BaseHTTPRequestHandler):\n"
            "        def log_message(self, *a): pass\n"
            "        def do_GET(self):\n"
            "            if self.path == '/livez':\n"
            "                self.send_response(200); self.end_headers(); self.wfile.write(b'ok'); return\n"
            "            if self.path == '/readyz':\n"
            "                body = json.dumps({'status': 'ok', 'service': 'monarr'}).encode()\n"
            "            elif self.path == '/api/v1/status':\n"
            "                body = json.dumps({'instance_name': inst}).encode()\n"
            "            elif self.path == '/api/v1/modules':\n"
            "                body = json.dumps({'modules': mods}).encode()\n"
            "            else:\n"
            "                self.send_response(404); self.end_headers(); return\n"
            "            self.send_response(200); self.send_header('Content-Type', 'application/json'); self.end_headers(); self.wfile.write(body)\n"
            "    http.server.HTTPServer((host, int(port_s)), H).serve_forever()\n",
            encoding="utf-8",
        )
        os.chmod(monarr_stub, 0o700)
        return monarr_stub, xtask_stub

    def test_helper_check_match_verifies_sha256_and_normalized_version(self) -> None:
        import hashlib

        repo_root = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory(prefix="monarr-hc-match-") as raw_dir:
            tmp = Path(raw_dir)
            path_bin = tmp / "path_bin"
            path_bin.mkdir()
            ffmpeg_bin = path_bin / "ffmpeg"
            ffmpeg_bin.write_text(
                "#!/bin/sh\necho 'ffmpeg version 7.1.1-static Copyright (c) FFmpeg'\n",
                encoding="utf-8",
            )
            os.chmod(ffmpeg_bin, 0o755)
            ffmpeg_sha = hashlib.sha256(ffmpeg_bin.read_bytes()).hexdigest()

            payload = json.dumps(
                {
                    "helpers": [
                        {
                            "name": "ffprobe",
                            "enabled": False,
                            "verified": False,
                            "version": None,
                            "sha256": None,
                            "reason": "disabled",
                        },
                        {
                            "name": "ffmpeg",
                            "enabled": True,
                            "verified": True,
                            "version": "7.1.1",
                            "sha256": ffmpeg_sha,
                            "reason": None,
                        },
                        {
                            "name": "par2",
                            "enabled": False,
                            "verified": False,
                            "version": None,
                            "sha256": None,
                            "reason": "disabled",
                        },
                    ]
                }
            )
            monarr_stub, xtask_stub = self._make_helper_check_stubs(
                tmp, f"    print({payload!r})"
            )
            patched_path = f"{path_bin}{os.pathsep}{os.environ.get('PATH', '')}"
            with mock.patch.dict(os.environ, {"PATH": patched_path}):
                ok, summary = run_observed_installation(
                    binary_path=monarr_stub,
                    xtask_path=xtask_stub,
                    repo_root=repo_root,
                    timeout_secs=10.0,
                    helper_check=True,
                )
                self.assertTrue(ok, msg=json.dumps(summary, indent=2))
                hc = summary["helper_check"]
                self.assertTrue(hc["requested"])
                self.assertEqual(hc["status"], "matched")
                self.assertTrue(hc["passed"])
                self.assertTrue(hc["hold_retained"])
                self.assertEqual(hc["matched_helpers"], ["ffmpeg"])
                self.assertEqual(hc["held_helpers"], ["ffprobe", "par2"])
                self.assertEqual(hc["mismatched_helpers"], [])
                self.assertTrue(summary["xtask_check"]["safety_hold"])
                self.assertEqual(summary["recommendation"], "hold_no_switch")
                self.assertFalse(summary["readiness_claim"])
                self.assertFalse(
                    _contains_sensitive_or_raw_values(summary, (str(tmp), str(repo_root)))
                )

                buf = io.StringIO()
                with contextlib.redirect_stdout(buf):
                    rc = main(
                        [
                            "--binary",
                            str(monarr_stub),
                            "--xtask",
                            str(xtask_stub),
                            "--repo-root",
                            str(repo_root),
                            "--helper-check",
                        ]
                    )
                self.assertEqual(rc, 0)
                cli_summary = json.loads(buf.getvalue())
                self.assertEqual(cli_summary["helper_check"]["status"], "matched")

    def test_helper_check_disabled_helpers_stay_held(self) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory(prefix="monarr-hc-disabled-") as raw_dir:
            tmp = Path(raw_dir)
            payload = json.dumps(
                {
                    "helpers": [
                        {
                            "name": name,
                            "enabled": False,
                            "verified": False,
                            "version": None,
                            "sha256": None,
                            "reason": "disabled",
                        }
                        for name in HELPER_REPORT_SLOTS
                    ]
                }
            )
            monarr_stub, xtask_stub = self._make_helper_check_stubs(
                tmp, f"    print({payload!r})"
            )
            ok, summary = run_observed_installation(
                binary_path=monarr_stub,
                xtask_path=xtask_stub,
                repo_root=repo_root,
                timeout_secs=10.0,
                helper_check=True,
            )
            self.assertTrue(ok)
            hc = summary["helper_check"]
            self.assertEqual(hc["status"], "held_disabled")
            self.assertTrue(hc["hold_retained"])
            self.assertEqual(hc["matched_helpers"], [])
            self.assertEqual(hc["held_helpers"], ["ffmpeg", "ffprobe", "par2"])
            self.assertTrue(all(h["held"] and not h["verified"] for h in hc["helpers"]))
            self.assertTrue(summary["xtask_check"]["safety_hold"])

    def test_helper_check_malformed_output_retains_hold_and_fails(self) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        cases = [
            ("invalid_json", "    print('{not-json')"),
            ("missing_helpers", "    print('{\"unexpected\": 1}')"),
            (
                "non_numeric_verified_version",
                "    print("
                + repr(
                    json.dumps(
                        {
                            "helpers": [
                                {"name": "ffmpeg", "enabled": False, "verified": False, "reason": "/Users/alice/raw/path"},
                                {"name": "ffprobe", "enabled": True, "verified": True, "version": "latest", "sha256": "a" * 64},
                                {"name": "par2", "enabled": False, "verified": False, "reason": "disabled"},
                            ]
                        }
                    )
                )
                + ")",
            ),
        ]
        with tempfile.TemporaryDirectory(prefix="monarr-hc-malformed-") as raw_dir:
            tmp = Path(raw_dir)
            for label, body in cases:
                with self.subTest(case=label):
                    monarr_stub, xtask_stub = self._make_helper_check_stubs(tmp, body)
                    ok, summary = run_observed_installation(
                        binary_path=monarr_stub,
                        xtask_path=xtask_stub,
                        repo_root=repo_root,
                        timeout_secs=10.0,
                        helper_check=True,
                    )
                    self.assertFalse(ok)
                    hc = summary["helper_check"]
                    self.assertEqual(hc["status"], "malformed")
                    self.assertFalse(hc["passed"])
                    self.assertTrue(hc["hold_retained"])
                    self.assertTrue(summary["xtask_check"]["safety_hold"])
                    self.assertFalse(
                        _contains_sensitive_or_raw_values(summary, (str(tmp), str(repo_root)))
                    )

    def test_helper_check_hash_mismatch_retains_hold_and_fails(self) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory(prefix="monarr-hc-mismatch-") as raw_dir:
            tmp = Path(raw_dir)
            path_bin = tmp / "path_bin"
            path_bin.mkdir()
            ffmpeg_bin = path_bin / "ffmpeg"
            ffmpeg_bin.write_text(
                "#!/bin/sh\necho 'ffmpeg version 7.1.1'\n",
                encoding="utf-8",
            )
            os.chmod(ffmpeg_bin, 0o755)
            payload = json.dumps(
                {
                    "helpers": [
                        {"name": "ffprobe", "enabled": False, "verified": False, "version": None, "sha256": None, "reason": "disabled"},
                        {"name": "ffmpeg", "enabled": True, "verified": True, "version": "7.1.1", "sha256": "0" * 64, "reason": None},
                        {"name": "par2", "enabled": False, "verified": False, "version": None, "sha256": None, "reason": "disabled"},
                    ]
                }
            )
            monarr_stub, xtask_stub = self._make_helper_check_stubs(
                tmp, f"    print({payload!r})"
            )
            patched_path = f"{path_bin}{os.pathsep}{os.environ.get('PATH', '')}"
            with mock.patch.dict(os.environ, {"PATH": patched_path}):
                ok, summary = run_observed_installation(
                    binary_path=monarr_stub,
                    xtask_path=xtask_stub,
                    repo_root=repo_root,
                    timeout_secs=10.0,
                    helper_check=True,
                )
            self.assertFalse(ok)
            hc = summary["helper_check"]
            self.assertEqual(hc["status"], "mismatch")
            self.assertFalse(hc["passed"])
            self.assertTrue(hc["hold_retained"])
            self.assertEqual(hc["mismatched_helpers"], ["ffmpeg"])
            self.assertIn("ffmpeg", hc["held_helpers"])
            self.assertTrue(summary["xtask_check"]["safety_hold"])

    def test_normalize_helper_version_aligns_with_helper_check_banners(self) -> None:
        valid_cases = [
            ("ffprobe", "4.4.1", "4.4.1"),
            (
                "ffprobe",
                "ffprobe version n4.4.1 Copyright (c) 2007-2021 the FFmpeg developers\n",
                "4.4.1",
            ),
            (
                "ffmpeg",
                "ffmpeg version n6.1.1-static Copyright (c) FFmpeg\n",
                "6.1.1",
            ),
            (
                "ffmpeg",
                "ffmpeg version v4.4.1 Copyright (c) 2000-2021 the FFmpeg developers\n",
                "4.4.1",
            ),
            (
                "ffprobe",
                "ffprobe version 4.4.2-0ubuntu0.22.04.1 Copyright (c) FFmpeg",
                "4.4.2",
            ),
            (
                "ffprobe",
                "ffprobe version n4.4.1+dfsg~deb12u1",
                "4.4.1",
            ),
            ("par2", "par2cmdline version 0.8.1", "0.8.1"),
            ("par2", "par2cmdline-turbo version 1.1.0", "1.1.0"),
        ]
        for name, raw, expected in valid_cases:
            with self.subTest(name=name, raw=raw):
                self.assertEqual(_normalize_helper_version(name, raw), expected)

        rejected_cases = [
            ("ffprobe", "ffmpeg version n4.4.1 Copyright (c) FFmpeg"),
            ("ffmpeg", "ffprobe version 7.1.1 Copyright (c) FFmpeg"),
            ("ffprobe", "n4.4.1"),
            ("ffmpeg", "v2.0.0"),
            ("ffprobe", "4.4.1-static"),
            ("ffprobe", "ffprobe version nightly"),
            ("ffprobe", "ffprobe version nv4.4.1"),
            ("ffprobe", "ffprobe version n4"),
            ("ffprobe", "ffprobe version 4.4.1-"),
            ("ffprobe", "ffprobe version 4.4.1foo"),
            ("ffprobe", "ffprobe version 1.2.3.4.5"),
            ("ffprobe", "ffprobe version 4..4.1"),
            ("ffprobe", None),
            ("ffprobe", ""),
        ]
        for name, raw in rejected_cases:
            with self.subTest(name=name, raw=raw):
                self.assertIsNone(_normalize_helper_version(name, raw))

    def test_helper_check_match_accepts_ffmpeg_n_prefixed_banner_and_blocks_mismatch(
        self,
    ) -> None:
        import hashlib

        repo_root = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory(prefix="monarr-hc-nver-") as raw_dir:
            tmp = Path(raw_dir)
            path_bin = tmp / "path_bin"
            path_bin.mkdir()
            ffmpeg_bin = path_bin / "ffmpeg"
            ffmpeg_bin.write_text(
                "#!/bin/sh\necho 'ffmpeg version n4.4.1 Copyright (c) 2007-2021 the FFmpeg developers'\n",
                encoding="utf-8",
            )
            os.chmod(ffmpeg_bin, 0o755)
            ffmpeg_sha = hashlib.sha256(ffmpeg_bin.read_bytes()).hexdigest()

            match_payload = json.dumps(
                {
                    "helpers": [
                        {
                            "name": "ffprobe",
                            "enabled": False,
                            "verified": False,
                            "version": None,
                            "sha256": None,
                            "reason": "disabled",
                        },
                        {
                            "name": "ffmpeg",
                            "enabled": True,
                            "verified": True,
                            "version": "4.4.1",
                            "sha256": ffmpeg_sha,
                            "reason": None,
                        },
                        {
                            "name": "par2",
                            "enabled": False,
                            "verified": False,
                            "version": None,
                            "sha256": None,
                            "reason": "disabled",
                        },
                    ]
                }
            )
            monarr_stub, xtask_stub = self._make_helper_check_stubs(
                tmp, f"    print({match_payload!r})"
            )
            patched_path = f"{path_bin}{os.pathsep}{os.environ.get('PATH', '')}"
            with mock.patch.dict(os.environ, {"PATH": patched_path}):
                ok, summary = run_observed_installation(
                    binary_path=monarr_stub,
                    xtask_path=xtask_stub,
                    repo_root=repo_root,
                    timeout_secs=10.0,
                    helper_check=True,
                )
            self.assertTrue(ok, msg=json.dumps(summary, indent=2))
            hc = summary["helper_check"]
            self.assertEqual(hc["status"], "matched")
            self.assertTrue(hc["passed"])
            self.assertTrue(hc["hold_retained"])
            self.assertEqual(hc["matched_helpers"], ["ffmpeg"])
            self.assertEqual(hc["mismatched_helpers"], [])

            mismatch_payload = json.dumps(
                {
                    "helpers": [
                        {
                            "name": "ffprobe",
                            "enabled": False,
                            "verified": False,
                            "version": None,
                            "sha256": None,
                            "reason": "disabled",
                        },
                        {
                            "name": "ffmpeg",
                            "enabled": True,
                            "verified": True,
                            "version": "4.4.2",
                            "sha256": ffmpeg_sha,
                            "reason": None,
                        },
                        {
                            "name": "par2",
                            "enabled": False,
                            "verified": False,
                            "version": None,
                            "sha256": None,
                            "reason": "disabled",
                        },
                    ]
                }
            )
            monarr_mismatch, xtask_mismatch = self._make_helper_check_stubs(
                tmp, f"    print({mismatch_payload!r})"
            )
            with mock.patch.dict(os.environ, {"PATH": patched_path}):
                ok_mismatch, summary_mismatch = run_observed_installation(
                    binary_path=monarr_mismatch,
                    xtask_path=xtask_mismatch,
                    repo_root=repo_root,
                    timeout_secs=10.0,
                    helper_check=True,
                )
            self.assertFalse(ok_mismatch)
            hc_mismatch = summary_mismatch["helper_check"]
            self.assertEqual(hc_mismatch["status"], "mismatch")
            self.assertFalse(hc_mismatch["passed"])
            self.assertTrue(hc_mismatch["hold_retained"])
            self.assertEqual(hc_mismatch["mismatched_helpers"], ["ffmpeg"])
            self.assertIn("ffmpeg", hc_mismatch["held_helpers"])

    def test_helper_check_no_opt_in_skips_command_and_preserves_default(self) -> None:
        repo_root = Path(__file__).resolve().parent.parent
        with tempfile.TemporaryDirectory(prefix="monarr-hc-nooptin-") as raw_dir:
            tmp = Path(raw_dir)
            monarr_stub, xtask_stub = self._make_helper_check_stubs(
                tmp, "    sys.exit(99)"
            )
            ok, summary = run_observed_installation(
                binary_path=monarr_stub,
                xtask_path=xtask_stub,
                repo_root=repo_root,
                timeout_secs=10.0,
            )
            self.assertTrue(ok)
            self.assertFalse(summary["helper_check"]["requested"])
            self.assertEqual(summary["helper_check"]["status"], "not_requested")
            self.assertTrue(summary["helper_check"]["hold_retained"])
            self.assertFalse(summary["observed"]["helpers_enabled_in_service"])
            self.assertFalse(summary["observed"]["helpers_verified"])
            self.assertTrue(summary["xtask_check"]["safety_hold"])


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Read-only observed installation inventory on a disposable local native instance."
    )
    parser.add_argument(
        "--binary",
        required=True,
        type=Path,
        help="Path to explicit local disposable monarr executable.",
    )
    parser.add_argument(
        "--xtask",
        required=True,
        type=Path,
        help="Path to explicit local xtask executable.",
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="Checkout root containing Cargo.lock and docs/arr-rebuild/evidence/workflows.csv.",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=None,
        help="Optional NEW private directory (created 0700) to store redacted outputs.",
    )
    parser.add_argument(
        "--timeout-secs",
        type=float,
        default=20.0,
        help="Startup readiness timeout in seconds for the disposable daemon.",
    )
    parser.add_argument(
        "--helper-check",
        action="store_true",
        default=False,
        help="Optional explicit helper-check verification against the disposable config.",
    )
    args = parser.parse_args(argv)

    ok, summary = run_observed_installation(
        binary_path=args.binary,
        xtask_path=args.xtask,
        repo_root=args.repo_root,
        output_dir=args.output_dir,
        timeout_secs=args.timeout_secs,
        helper_check=args.helper_check,
    )
    print(json.dumps(summary, indent=2))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
