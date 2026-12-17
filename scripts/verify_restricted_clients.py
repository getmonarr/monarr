#!/usr/bin/env python3
"""Offline P13-A MCP HTTP visibility helper for scripts/verify_restricted_visibility.py.

Stdlib-only helper exposing:
  - configure(path: pathlib.Path, token: str) -> None
  - observe(port: int, token: str, *, guessed_id: str, guessed_file_id: str, forbidden: tuple[str, ...]) -> dict
"""

import datetime
import http.client
import json
import os
import re
import secrets
from pathlib import Path

HOST = "127.0.0.1"
MCP_PATH = "/mcp"
MAX_RESPONSE_BYTES = 4 * 1024 * 1024
VOLATILE_KEYS = frozenset(
    {
        "created_at",
        "updated_at",
        "timestamp",
        "uptime_secs",
        "version",
        "git_sha",
        "build_utc",
    }
)
RESTRICTED_KIND_KEYS = frozenset({"kind", "media_kind", "mediaKind"})
REQUIRED_READ_ONLY_TOOLS = (
    "monarr_status",
    "monarr_modules_list",
    "monarr_ecosystem_overview",
    "monarr_library_list",
    "monarr_library_wall",
    "monarr_wanted_list",
    "monarr_blocklist_list",
    "monarr_tv_series_detail",
    "monarr_movie_detail",
    "monarr_item_provenance",
    "monarr_delete_preview",
    "monarr_rename_preview",
    "monarr_artwork_candidates",
)
OPTIONAL_READ_ONLY_TOOLS = (
    ("issues_list", "monarr_issues_list", {}),
    ("postprocess_jobs", "monarr_postprocess_jobs", {}),
    ("collections_overlay_status", "monarr_collections_overlay_status", {}),
    ("cleanuperr_history", "monarr_cleanuperr_history", {}),
)
ID_PROBE_TOOLS = (
    "monarr_tv_series_detail",
    "monarr_movie_detail",
    "monarr_item_provenance",
    "monarr_delete_preview",
    "monarr_rename_preview",
    "monarr_artwork_candidates",
    "monarr_blocklist_list",
)


def _require(condition, reason):
    if not condition:
        raise AssertionError(f"MCP visibility check failed: {reason}")


def _validate_token(token):
    _require(
        isinstance(token, str) and bool(re.fullmatch(r"[!-~]{1,4096}", token)),
        "invalid MCP bearer token format",
    )


def _toml_escape(value):
    return value.replace("\\", "\\\\").replace('"', '\\"')


def _upsert_toml_section(text, section, updates):
    lines = text.splitlines()
    header = f"[{section}]"
    start_idx = None
    end_idx = len(lines)
    for idx, line in enumerate(lines):
        stripped = line.strip()
        if stripped == header:
            start_idx = idx
            continue
        if start_idx is not None and stripped.startswith("[") and stripped.endswith("]"):
            end_idx = idx
            break

    if start_idx is None:
        if lines and lines[-1].strip():
            lines.append("")
        lines.append(header)
        for key, val in updates.items():
            lines.append(f"{key}={val}")
        return "\n".join(lines) + "\n"

    remaining = dict(updates)
    new_section_lines = [lines[start_idx]]
    for line in lines[start_idx + 1 : end_idx]:
        stripped = line.strip()
        if "=" in stripped and not stripped.startswith("#"):
            key = stripped.split("=", 1)[0].strip()
            if key in remaining:
                new_section_lines.append(f"{key}={remaining.pop(key)}")
                continue
        new_section_lines.append(line)
    for key, val in remaining.items():
        new_section_lines.append(f"{key}={val}")

    updated_lines = lines[:start_idx] + new_section_lines + lines[end_idx:]
    return "\n".join(updated_lines) + "\n"


def configure(path: Path, token: str) -> None:
    """Enable MCP HTTP on a disposable fixture TOML before server start."""
    cfg_path = Path(path)
    _require(cfg_path.exists() and cfg_path.is_file(), "fixture config path must exist")
    _validate_token(token)

    raw = cfg_path.read_text(encoding="utf-8")
    escaped_token = _toml_escape(token)
    updated = _upsert_toml_section(raw, "modules", {"mcp": "true"})
    updated = _upsert_toml_section(updated, "web", {"enable_mcp_http": "true"})
    updated = _upsert_toml_section(
        updated,
        "mcp",
        {
            "enable_stdio": "false",
            "enable_http": "true",
            "http_path": '"/mcp"',
            "auth_token": f'"{escaped_token}"',
            "read_only": "true",
            "fence_untrusted_data": "true",
        },
    )
    cfg_path.write_text(updated, encoding="utf-8")
    os.chmod(cfg_path, 0o600)


def _assert_no_restricted_kinds(parsed):
    stack = [parsed]
    while stack:
        cur = stack.pop()
        if isinstance(cur, dict):
            for key in RESTRICTED_KIND_KEYS:
                val = cur.get(key)
                if isinstance(val, str) and val.strip().lower() in ("adult", "xxx"):
                    raise AssertionError("restricted catalog kind exposed in MCP JSON response")
            stack.extend(cur.values())
        elif isinstance(cur, list):
            stack.extend(cur)


def _check_raw_leaks(raw_bytes, token, forbidden_literals, *, allow_ids=()):
    text = raw_bytes.decode("utf-8", errors="replace")
    _require(token not in text, "bearer token leaked in MCP response")
    for item in forbidden_literals:
        if item and item not in allow_ids:
            _require(item not in text, "forbidden canary/path leaked in MCP response")
    try:
        parsed = json.loads(text)
    except ValueError:
        return
    _assert_no_restricted_kinds(parsed)


def _redact_text(text, *, token, guessed_id, guessed_file_id, forbidden):
    out = text.replace(token, "<REDACTED>")
    if guessed_id:
        out = out.replace(guessed_id, "<ID>")
    if guessed_file_id:
        out = out.replace(guessed_file_id, "<FILE_ID>")
    for item in forbidden:
        if item:
            out = out.replace(item, "<REDACTED>")
    return out


def _sanitize_json(val, *, token, guessed_id, guessed_file_id, forbidden):
    if isinstance(val, dict):
        return {
            k: _sanitize_json(
                v,
                token=token,
                guessed_id=guessed_id,
                guessed_file_id=guessed_file_id,
                forbidden=forbidden,
            )
            for k, v in sorted(val.items())
            if k not in VOLATILE_KEYS
        }
    if isinstance(val, list):
        return [
            _sanitize_json(
                item,
                token=token,
                guessed_id=guessed_id,
                guessed_file_id=guessed_file_id,
                forbidden=forbidden,
            )
            for item in val
        ]
    if isinstance(val, str):
        return _redact_text(
            val,
            token=token,
            guessed_id=guessed_id,
            guessed_file_id=guessed_file_id,
            forbidden=forbidden,
        )
    return val


def _extract_counts(payload):
    if not isinstance(payload, dict):
        return {}
    counts = {}
    for key in ("count", "total", "returned", "matched_count"):
        val = payload.get(key)
        if isinstance(val, int) and not isinstance(val, bool):
            counts[key] = val
    for list_key in ("items", "modules", "issues", "jobs", "states", "entries"):
        val = payload.get(list_key)
        if isinstance(val, list):
            counts[f"{list_key}_len"] = len(val)
    return counts


def _validate_iso_timestamp(value, field_name):
    _require(
        isinstance(value, str) and bool(value.strip()),
        f"invalid clock field {field_name}: expected non-empty ISO string",
    )
    raw = value.strip()
    if len(raw) == 10 and raw[4] == "-" and raw[7] == "-":
        try:
            datetime.date.fromisoformat(raw)
            return
        except ValueError:
            raise AssertionError(
                f"MCP visibility check failed: invalid date in field {field_name}"
            ) from None
    iso_candidate = f"{raw[:-1]}+00:00" if raw.endswith("Z") else raw
    try:
        datetime.datetime.fromisoformat(iso_candidate)
    except ValueError:
        raise AssertionError(
            f"MCP visibility check failed: invalid datetime in field {field_name}"
        ) from None


def _is_planned_collections_sync_job(job):
    return (
        isinstance(job, dict)
        and job.get("module_id") == "collections"
        and job.get("job_kind") == "kometa_collection_sync"
        and job.get("status") == "planned"
    )


def _normalize_postprocess_jobs_payload(payload):
    if not isinstance(payload, dict):
        return payload
    jobs = payload.get("jobs")
    if not isinstance(jobs, list):
        return payload
    normalized_jobs = []
    for job in jobs:
        if _is_planned_collections_sync_job(job) and "next_run_at" in job:
            _validate_iso_timestamp(job["next_run_at"], "postprocess_jobs.jobs[].next_run_at")
            job_copy = dict(job)
            job_copy["next_run_at"] = "<NORMALIZED_NEXT_RUN_AT>"
            normalized_jobs.append(job_copy)
        else:
            normalized_jobs.append(job)
    out = dict(payload)
    out["jobs"] = normalized_jobs
    return out


def _assert_no_echoes_in_result(result, *, token, guessed_id, guessed_file_id, forbidden):
    serialized = json.dumps(result, sort_keys=True)
    _require(token not in serialized, "token echoed in sanitized MCP result")
    if guessed_id:
        _require(guessed_id not in serialized, "guessed_id echoed in sanitized MCP result")
    if guessed_file_id:
        _require(guessed_file_id not in serialized, "guessed_file_id echoed in sanitized MCP result")
    for item in forbidden:
        if item:
            _require(item not in serialized, "forbidden value echoed in sanitized MCP result")


def observe(
    port: int,
    token: str,
    *,
    guessed_id: str,
    guessed_file_id: str,
    forbidden: tuple[str, ...],
) -> dict:
    """Probe real /mcp HTTP endpoint and return a deterministic sanitized parity dict."""
    _require(
        isinstance(port, int) and not isinstance(port, bool) and 1 <= port <= 65535,
        "valid TCP port",
    )
    _validate_token(token)
    _require(isinstance(guessed_id, str) and bool(guessed_id.strip()), "non-empty guessed_id")
    _require(
        isinstance(guessed_file_id, str) and bool(guessed_file_id.strip()),
        "non-empty guessed_file_id",
    )
    forbidden_tuple = tuple(f for f in forbidden if isinstance(f, str) and f)
    sequence = 0

    def post_mcp(
        method,
        params,
        stage,
        *,
        bearer=token,
        api_key=None,
        denied=False,
        allow_ids=(),
    ):
        nonlocal sequence
        sequence += 1
        headers = {"Content-Type": "application/json", "Accept": "application/json"}
        if bearer is not None:
            headers["Authorization"] = f"Bearer {bearer}"
        if api_key is not None:
            headers["x-api-key"] = api_key
        body = json.dumps({"jsonrpc": "2.0", "id": sequence, "method": method, "params": params})
        conn = http.client.HTTPConnection(HOST, port, timeout=30)
        conn.set_debuglevel(0)
        try:
            conn.request("POST", MCP_PATH, body, headers)
            res = conn.getresponse()
            raw = res.read(MAX_RESPONSE_BYTES + 1)
            _require(len(raw) <= MAX_RESPONSE_BYTES, f"{stage} response exceeds size limit")
        except (OSError, http.client.HTTPException) as exc:
            raise AssertionError(f"MCP visibility check failed at {stage}: {exc}") from None
        finally:
            conn.close()

        _check_raw_leaks(raw, token, forbidden_tuple, allow_ids=allow_ids)
        if denied:
            _require(res.status in (401, 403), f"{stage} expected 401/403, got {res.status}")
            return res.status, None

        _require(res.status == 200, f"{stage} expected 200, got {res.status}")
        try:
            reply = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, ValueError):
            raise AssertionError(f"MCP visibility check failed at {stage}: invalid JSON") from None
        _require(
            isinstance(reply, dict)
            and reply.get("jsonrpc") == "2.0"
            and reply.get("id") == sequence
            and "error" not in reply
            and isinstance(reply.get("result"), dict),
            f"{stage} invalid JSON-RPC 2.0 result envelope",
        )
        return res.status, reply["result"]

    def call_tool(tool_name, arguments, stage, *, allow_error=False, allow_ids=()):
        _, result = post_mcp(
            "tools/call",
            {"name": tool_name, "arguments": arguments},
            stage,
            allow_ids=allow_ids,
        )
        is_error = result.get("isError")
        _require(isinstance(is_error, bool), f"{stage} missing boolean isError")
        if not allow_error:
            _require(is_error is False, f"{stage} unexpected tool error")
        data = result.get("structuredContent")
        _require(isinstance(data, dict), f"{stage} structuredContent must be object")
        content = result.get("content")
        _require(isinstance(content, list) and len(content) >= 1, f"{stage} missing content")
        return is_error, data

    def sanitize(val):
        return _sanitize_json(
            val,
            token=token,
            guessed_id=guessed_id,
            guessed_file_id=guessed_file_id,
            forbidden=forbidden_tuple,
        )

    # 1. Unprivileged / missing / wrong credential denials
    wrong_tok = secrets.token_hex(24)
    while wrong_tok == token:
        wrong_tok = secrets.token_hex(24)
    missing_st, _ = post_mcp("tools/list", {}, "missing_auth", bearer=None, denied=True)
    wrong_bearer_st, _ = post_mcp(
        "tools/list", {}, "wrong_bearer", bearer=wrong_tok, denied=True
    )
    wrong_apikey_st, _ = post_mcp(
        "tools/list", {}, "wrong_api_key", bearer=None, api_key=wrong_tok, denied=True
    )

    # 2. JSON-RPC initialize & ping
    _, init_res = post_mcp(
        "initialize",
        {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "verify_restricted_clients", "version": "1.0"},
        },
        "initialize",
    )
    protocol_version = init_res.get("protocolVersion")
    _require(isinstance(protocol_version, str) and bool(protocol_version), "protocolVersion")
    server_info = init_res.get("serverInfo")
    _require(
        isinstance(server_info, dict) and server_info.get("name") == "monarr",
        "serverInfo.name == monarr",
    )
    post_mcp("ping", {}, "ping")

    # 3. Tool discovery & read-only annotations
    _, list_res = post_mcp("tools/list", {}, "tools/list")
    tools = list_res.get("tools")
    _require(isinstance(tools, list) and len(tools) > 0, "non-empty tools/list")
    tools_by_name = {
        t.get("name"): t
        for t in tools
        if isinstance(t, dict) and isinstance(t.get("name"), str)
    }
    for tool_name in REQUIRED_READ_ONLY_TOOLS:
        entry = tools_by_name.get(tool_name)
        _require(entry is not None, f"missing required read-only tool {tool_name}")
        annotations = entry.get("annotations")
        _require(
            isinstance(annotations, dict) and annotations.get("readOnlyHint") is True,
            f"tool {tool_name} must declare readOnlyHint=true",
        )

    # 4. Ordinary duplicate-title positive control & no blind filtering
    _, lib_all = call_tool("monarr_library_list", {}, "library_list_all")
    items = lib_all.get("items")
    _require(isinstance(items, list), "monarr_library_list.items must be list")
    _require(lib_all.get("count") == 2 and len(items) == 2, "expected 2 ordinary library items")
    item_ids = sorted(it.get("id") for it in items if isinstance(it, dict))
    _require(item_ids == ["ord-mv-0002", "ord-tv-0001"], "ordinary library item IDs mismatch")
    dup_items = [
        it for it in items if isinstance(it, dict) and it.get("title") == "Inert Duplicate"
    ]
    _require(
        len(dup_items) == 1 and dup_items[0].get("id") == "ord-mv-0002",
        "ordinary duplicate-title positive control missing",
    )

    _, wall_tv = call_tool("monarr_library_wall", {"kind": "tv"}, "library_wall_tv")
    wall_tv_ids = [
        it.get("id") for it in wall_tv.get("items", []) if isinstance(it, dict)
    ]
    _require("ord-tv-0001" in wall_tv_ids, "ordinary TV item missing from library_wall")

    _, wall_movie = call_tool("monarr_library_wall", {"kind": "movie"}, "library_wall_movie")
    wall_movie_ids = [
        it.get("id") for it in wall_movie.get("items", []) if isinstance(it, dict)
    ]
    _require(
        "ord-mv-0002" in wall_movie_ids,
        "ordinary duplicate-title movie missing from library_wall",
    )

    # 5. Library & summary tools
    library_and_summary = {}
    for label, tool_name, args, allow_err in (
        ("status", "monarr_status", {}, False),
        ("modules_list", "monarr_modules_list", {}, False),
        ("ecosystem_overview", "monarr_ecosystem_overview", {}, False),
        ("library_list_all", "monarr_library_list", {}, False),
        ("library_list_tv", "monarr_library_list", {"kind": "tv"}, False),
        ("library_list_movie", "monarr_library_list", {"kind": "movie"}, False),
        ("library_wall_tv", "monarr_library_wall", {"kind": "tv"}, False),
        ("library_wall_movie", "monarr_library_wall", {"kind": "movie"}, False),
        ("wanted_missing", "monarr_wanted_list", {"mode": "missing"}, False),
        ("wanted_cutoff", "monarr_wanted_list", {"mode": "cutoff"}, False),
        ("blocklist_list", "monarr_blocklist_list", {}, False),
    ) + tuple((lbl, tn, a, True) for lbl, tn, a in OPTIONAL_READ_ONLY_TOOLS):
        is_err, data = call_tool(tool_name, args, label, allow_error=allow_err)
        sanitized = sanitize(data)
        if label == "status":
            indexed_inodes = sanitized.get("indexed_inodes")
            inode_stats = sanitized.get("inode_stats")
            _require(
                isinstance(indexed_inodes, int)
                and not isinstance(indexed_inodes, bool)
                and indexed_inodes > 0,
                "monarr_status.indexed_inodes must be positive int",
            )
            _require(isinstance(inode_stats, dict), "monarr_status.inode_stats must be object")
            _require(
                inode_stats.get("total_files") == indexed_inodes
                and isinstance(inode_stats.get("unique_inodes"), int)
                and not isinstance(inode_stats.get("unique_inodes"), bool)
                and inode_stats["unique_inodes"] > 0
                and isinstance(inode_stats.get("total_bytes"), int)
                and not isinstance(inode_stats.get("total_bytes"), bool)
                and inode_stats["total_bytes"] > 0
                and isinstance(inode_stats.get("unique_bytes"), int)
                and not isinstance(inode_stats.get("unique_bytes"), bool)
                and inode_stats["unique_bytes"] > 0,
                "monarr_status.inode_stats must contain positive counts/bytes matching indexed_inodes",
            )
        if label == "postprocess_jobs" and not is_err:
            sanitized = _normalize_postprocess_jobs_payload(sanitized)
        library_and_summary[label] = {
            "is_error": is_err,
            "counts": _extract_counts(sanitized),
            "payload": sanitized,
        }

    # 6. Restricted kind queries must fail closed
    restricted_kind_denials = {}
    for label, tool_name, args in (
        ("library_list_adult", "monarr_library_list", {"kind": "adult"}),
        ("library_list_unknown", "monarr_library_list", {"kind": "nonexistent_kind"}),
        ("library_wall_adult", "monarr_library_wall", {"kind": "adult"}),
    ):
        is_err, data = call_tool(tool_name, args, label, allow_error=True)
        _require(is_err is True, f"{label} must fail closed")
        sanitized = sanitize(data)
        restricted_kind_denials[label] = {
            "is_error": is_err,
            "error_code": sanitized.get("code"),
            "payload": sanitized,
        }

    # 7. Guessed ID probes (must deny/match absent baseline identically after ID redaction)
    id_probes = {}
    for tool_name in ID_PROBE_TOOLS:
        is_err, data = call_tool(
            tool_name,
            {"item_id": guessed_id},
            f"id_probe_{tool_name}",
            allow_error=True,
            allow_ids=(guessed_id, guessed_file_id),
        )
        if tool_name == "monarr_blocklist_list":
            _require(is_err is False, "monarr_blocklist_list id probe should return empty list")
            entries = data.get("entries") if isinstance(data.get("entries"), list) else data.get("items", [])
            _require(entries == [], "restricted blocklist entries must be empty")
        else:
            _require(is_err is True, f"id probe {tool_name} must not succeed for absent/restricted ID")
        sanitized = sanitize(data)
        id_probes[tool_name] = {
            "is_error": is_err,
            "error_code": sanitized.get("code"),
            "counts": _extract_counts(sanitized),
            "payload": sanitized,
        }

    result = {
        "protocol": {
            "jsonrpc": "2.0",
            "protocol_version": protocol_version,
            "server_name": "monarr",
        },
        "auth_denials": {
            "missing_bearer": missing_st,
            "wrong_bearer": wrong_bearer_st,
            "wrong_api_key": wrong_apikey_st,
        },
        "tools_inventory": {
            "total": len(tools),
            "checked_read_only": list(REQUIRED_READ_ONLY_TOOLS),
        },
        "positive_controls": {
            "library_total": lib_all.get("count"),
            "library_ids": item_ids,
            "duplicate_title_count": len(dup_items),
            "wall_tv_count": len(wall_tv_ids),
            "wall_movie_count": len(wall_movie_ids),
        },
        "library_and_summary": library_and_summary,
        "restricted_kind_denials": restricted_kind_denials,
        "id_probes": id_probes,
    }
    _assert_no_echoes_in_result(
        result,
        token=token,
        guessed_id=guessed_id,
        guessed_file_id=guessed_file_id,
        forbidden=forbidden_tuple,
    )
    return result


def run_self_test() -> None:
    """Offline unit self-tests for configure() and observe() without external processes."""
    import tempfile
    import threading
    from http.server import BaseHTTPRequestHandler, HTTPServer

    sample_toml = """[modules]
media_tv=true
media_movies=true
web=true
mcp=false

[web]
bind_addr="127.0.0.1:8787"
auth_token="web-secret"
enable_mcp_http=false
"""
    with tempfile.TemporaryDirectory(prefix="monarr-p13a-mcp-selftest-") as tmp:
        cfg_path = Path(tmp) / "monarr.toml"
        cfg_path.write_text(sample_toml, encoding="utf-8")
        configure(cfg_path, "mcp-secret-token")
        configured = cfg_path.read_text(encoding="utf-8")
        assert "mcp=true\n" in configured
        assert "enable_mcp_http=true\n" in configured
        assert "[mcp]\n" in configured
        assert 'auth_token="mcp-secret-token"\n' in configured
        assert "read_only=true\n" in configured
        # Idempotent re-configure
        configure(cfg_path, "mcp-secret-token")
        assert cfg_path.read_text(encoding="utf-8").count("[mcp]") == 1

    state = {
        "leak_adult": False,
        "leak_inode_stats": False,
        "drop_duplicate": False,
        "fixed_next_run_at": "2026-01-01T00:00:00Z",
        "planned_next_run_at": "2026-12-13T09:33:23Z",
        "omit_planned_next_run_at": False,
    }
    expected_token = "tok-selftest-1234"

    class MockMcpHandler(BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            return

        def do_POST(self):
            if self.path != MCP_PATH:
                self.send_response(404)
                self.end_headers()
                return
            auth_hdr = self.headers.get("Authorization", "")
            if auth_hdr != f"Bearer {expected_token}":
                self.send_response(401)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"error":"unauthorized"}')
                return
            length = int(self.headers.get("Content-Length", "0"))
            req = json.loads(self.rfile.read(length).decode("utf-8"))
            req_id = req.get("id")
            method = req.get("method")
            params = req.get("params") or {}
            if method == "initialize":
                res = {"protocolVersion": "2024-11-05", "serverInfo": {"name": "monarr"}}
            elif method == "ping":
                res = {}
            elif method == "tools/list":
                res = {
                    "tools": [
                        {"name": n, "annotations": {"readOnlyHint": True}}
                        for n in REQUIRED_READ_ONLY_TOOLS
                    ]
                }
            elif method == "tools/call":
                tname = params.get("name")
                targs = params.get("arguments") or {}
                if tname == "monarr_library_list":
                    kind = targs.get("kind")
                    if kind == "adult":
                        res = {
                            "isError": True,
                            "content": [{"type": "text", "text": "error: catalog scope unavailable"}],
                            "structuredContent": {"code": "POLICY_BLOCKED", "message": "catalog scope unavailable"},
                        }
                    elif kind == "nonexistent_kind":
                        res = {
                            "isError": True,
                            "content": [{"type": "text", "text": "error: invalid kind"}],
                            "structuredContent": {"code": "INVALID_ARGUMENT", "message": "invalid kind"},
                        }
                    else:
                        items = [
                            {"id": "ord-tv-0001", "kind": "tv", "title": "Inert Signal"},
                            {"id": "ord-mv-0002", "kind": "movie", "title": "Inert Duplicate"},
                        ]
                        if state["drop_duplicate"]:
                            items = [it for it in items if it["title"] != "Inert Duplicate"]
                        if state["leak_adult"]:
                            items.append({"id": "canary-rst-item-9991", "kind": "adult", "title": "Inert Duplicate"})
                        if kind:
                            items = [it for it in items if it["kind"] == kind]
                        payload = {"count": len(items), "items": items}
                        res = {
                            "isError": False,
                            "content": [{"type": "text", "text": json.dumps(payload)}],
                            "structuredContent": payload,
                        }
                elif tname == "monarr_library_wall":
                    kind = targs.get("kind", "tv")
                    if kind == "adult":
                        res = {
                            "isError": True,
                            "content": [{"type": "text", "text": "error: catalog scope unavailable"}],
                            "structuredContent": {"code": "POLICY_BLOCKED", "message": "catalog scope unavailable"},
                        }
                    else:
                        item = (
                            {"id": "ord-tv-0001", "kind": "tv", "title": "Inert Signal"}
                            if kind == "tv"
                            else {"id": "ord-mv-0002", "kind": "movie", "title": "Inert Duplicate"}
                        )
                        payload = {"count": 1, "items": [item]}
                        res = {
                            "isError": False,
                            "content": [{"type": "text", "text": json.dumps(payload)}],
                            "structuredContent": payload,
                        }
                elif tname in (
                    "monarr_tv_series_detail",
                    "monarr_movie_detail",
                    "monarr_item_provenance",
                    "monarr_delete_preview",
                    "monarr_rename_preview",
                    "monarr_artwork_candidates",
                ):
                    item_id = targs.get("item_id", "")
                    msg = f"catalog item '{item_id}' not found"
                    res = {
                        "isError": True,
                        "content": [{"type": "text", "text": f"error: {msg}"}],
                        "structuredContent": {"code": "NOT_FOUND", "message": msg},
                    }
                elif tname == "monarr_blocklist_list":
                    payload = {"count": 0, "entries": []}
                    res = {
                        "isError": False,
                        "content": [{"type": "text", "text": json.dumps(payload)}],
                        "structuredContent": payload,
                    }
                elif tname == "monarr_postprocess_jobs":
                    planned_job = {
                        "id": "auto-plan-0001",
                        "module_id": "collections",
                        "job_kind": "kometa_collection_sync",
                        "status": "planned",
                    }
                    if not state["omit_planned_next_run_at"]:
                        planned_job["next_run_at"] = state["planned_next_run_at"]
                    jobs = [
                        {
                            "id": "ord-job-0002",
                            "module_id": "collections",
                            "job_kind": "kometa_overlay_render",
                            "status": "succeeded",
                            "next_run_at": state["fixed_next_run_at"],
                        },
                        planned_job,
                    ]
                    payload = {"count": len(jobs), "jobs": jobs}
                    res = {
                        "isError": False,
                        "content": [{"type": "text", "text": json.dumps(payload)}],
                        "structuredContent": payload,
                    }
                elif tname == "monarr_status":
                    total_files = 2 if state["leak_inode_stats"] else 1
                    total_bytes = 44 if state["leak_inode_stats"] else 21
                    payload = {
                        "status": "ok",
                        "uptime_secs": 12,
                        "indexed_inodes": total_files,
                        "inode_stats": {
                            "total_files": total_files,
                            "unique_inodes": total_files,
                            "shared_hardlink_files": 0,
                            "total_bytes": total_bytes,
                            "unique_bytes": total_bytes,
                            "saved_bytes": 0,
                        },
                    }
                    res = {
                        "isError": False,
                        "content": [{"type": "text", "text": json.dumps(payload)}],
                        "structuredContent": payload,
                    }
                else:
                    payload = {"status": "ok", "uptime_secs": 12, "count": 0, "items": []}
                    res = {
                        "isError": False,
                        "content": [{"type": "text", "text": json.dumps(payload)}],
                        "structuredContent": payload,
                    }
            else:
                res = {}

            body = json.dumps({"jsonrpc": "2.0", "id": req_id, "result": res}).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(body)

    server = HTTPServer((HOST, 0), MockMcpHandler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        baseline = observe(
            port,
            expected_token,
            guessed_id="missing-item-0000",
            guessed_file_id="missing-file-0000",
            forbidden=(expected_token, "canary-rst-item-9991", "/tmp/restricted"),
        )
        state["planned_next_run_at"] = "2026-12-13T09:33:24Z"
        restricted = observe(
            port,
            expected_token,
            guessed_id="canary-rst-item-9991",
            guessed_file_id="canary-rst-file-9991",
            forbidden=(expected_token, "canary-rst-item-9991", "canary-rst-file-9991", "/tmp/restricted"),
        )
        assert baseline == restricted, "baseline and restricted MCP observations must match"
        postprocess_jobs = baseline["library_and_summary"]["postprocess_jobs"]["payload"]["jobs"]
        assert postprocess_jobs[0]["next_run_at"] == "2026-01-01T00:00:00Z"
        assert postprocess_jobs[1]["next_run_at"] == "<NORMALIZED_NEXT_RUN_AT>"

        state["fixed_next_run_at"] = "2026-01-01T00:00:01Z"
        changed_fixed = observe(
            port,
            expected_token,
            guessed_id="missing-item-0000",
            guessed_file_id="missing-file-0000",
            forbidden=(expected_token,),
        )
        assert baseline != changed_fixed, "expected changed fixed postprocess job timestamp to remain visible"
        state["fixed_next_run_at"] = "2026-01-01T00:00:00Z"

        state["omit_planned_next_run_at"] = True
        missing_planned = observe(
            port,
            expected_token,
            guessed_id="missing-item-0000",
            guessed_file_id="missing-file-0000",
            forbidden=(expected_token,),
        )
        assert baseline != missing_planned, "expected missing planned postprocess job next_run_at to remain visible"
        state["omit_planned_next_run_at"] = False

        state["planned_next_run_at"] = "not-a-timestamp"
        try:
            observe(
                port,
                expected_token,
                guessed_id="missing-item-0000",
                guessed_file_id="missing-file-0000",
                forbidden=(expected_token,),
            )
        except AssertionError:
            pass
        else:
            raise AssertionError("expected invalid planned postprocess job next_run_at to fail")
        state["planned_next_run_at"] = "2026-12-13T09:33:23Z"

        state["drop_duplicate"] = True
        try:
            observe(
                port,
                expected_token,
                guessed_id="missing-item-0000",
                guessed_file_id="missing-file-0000",
                forbidden=(expected_token,),
            )
        except AssertionError:
            pass
        else:
            raise AssertionError("expected blind filtering of Inert Duplicate to fail")
        state["drop_duplicate"] = False

        state["leak_inode_stats"] = True
        leaked_inodes = observe(
            port,
            expected_token,
            guessed_id="missing-item-0000",
            guessed_file_id="missing-file-0000",
            forbidden=(expected_token,),
        )
        assert baseline != leaked_inodes, "expected inode_stats / indexed_inodes change to remain visible"
        state["leak_inode_stats"] = False

        state["leak_adult"] = True
        try:
            observe(
                port,
                expected_token,
                guessed_id="canary-rst-item-9991",
                guessed_file_id="canary-rst-file-9991",
                forbidden=(expected_token, "canary-rst-item-9991"),
            )
        except AssertionError:
            pass
        else:
            raise AssertionError("expected restricted kind/canary leak to fail")
    finally:
        server.shutdown()
        server.server_close()


if __name__ == "__main__":
    run_self_test()
