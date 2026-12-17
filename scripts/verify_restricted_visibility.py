#!/usr/bin/env python3
"""Offline P13-A restricted catalog denial verification driver.

Stdlib-only black-box verification using a disposable isolated 0700 workspace
and loopback HTTP only. Compares ordinary visibility (admin operator and
unauthenticated) before and after synthetically inserting a restricted catalog
kind row with a duplicate generic inert title on a distinct test root.

Usage:
    python3 scripts/verify_restricted_visibility.py --binary /absolute/path/to/monarr
    python3 scripts/verify_restricted_visibility.py --self-test
"""

import argparse
import datetime
import json
import os
import secrets
import sqlite3
import subprocess as sp
import sys
import tempfile
from pathlib import Path
from urllib.parse import quote

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as arr_backup  # noqa: E402

HOST = arr_backup.HOST
MAX_REPORTED_ROUTES = 10
MAX_REPORTED_FIELDS = 10
CALENDAR_ROUTE_TEMPLATE = "GET /api/v1/calendar"
RECENT_EVENTS_ROUTE_TEMPLATE = "GET /api/v1/events/recent"
PADDED_RESTRICTED_KIND = "\t Xxx\u2003 "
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


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Verify Monarr restricted catalog denial and inert visibility."
    )
    parser.add_argument(
        "--binary",
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline helper self-tests without launching a binary.",
    )
    parser.add_argument(
        "--linked",
        action="store_true",
        help="Also verify inert linked dependent rows on issues, postprocess jobs, collection overlays, and hygiene history.",
    )
    parser.add_argument(
        "--padded",
        action="store_true",
        help="Use mixed-case and Unicode-whitespace padded restricted kind alias in synthetic seed.",
    )
    parser.add_argument(
        "--tools",
        action="store_true",
        help="Also verify read-only MCP tool visibility and parity via verify_restricted_clients.",
    )
    args = parser.parse_args(argv)
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    return args


def boot_monarr_with_log(binary, config_path, port, env, cwd, log_path, active_children):
    fd = os.open(log_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "wb") as log_fh:
        proc = sp.Popen(
            [binary, "-c", str(config_path), "serve"],
            env=env,
            cwd=str(cwd),
            stdin=sp.DEVNULL,
            stdout=log_fh,
            stderr=sp.STDOUT,
        )
    active_children.append(proc)

    def live():
        if proc.poll() is not None:
            raise RuntimeError(f"monarr exited prematurely with status {proc.returncode}")
        status, _, _ = arr_backup.raw_http(port, "GET", "/livez")
        return status == 200

    arr_backup.wait_for(live, timeout=20.0)
    return proc


def write_isolated_config(
    root_dir,
    port,
    auth_token,
    db_path,
    data_dir,
    tv_root,
    movie_root,
    dl_root,
    staging_dir,
    linked=False,
):
    config_path = root_dir / "monarr.toml"
    gate_val = "true" if linked else "false"
    linked_sections = (
        """
[guardian]
dry_run=true
lock_dry_run=true
auto_prune=false
automation_enabled=false
orphan_cleanup_enabled=false
exhaustive_client_audit=false
check_interval_secs=86400

[guardian.cleanuperr]
enabled=false
dry_run=true
check_interval_secs=86400

[arr.collections]
apply_overlays=false
dry_run=true
sync_on_plex_library_sync=false
schedule_cron=""

[arr.requests]
auto_approve_default=false
auto_approve_movies=false
auto_approve_tv=false
auto_approve_4k=false
search_on_approve=false
allow_plex_shared_user_login=false

[arr.postprocess]
max_concurrent_jobs=1
max_heavy_subprocesses=0
poll_interval_secs=86400
"""
        if linked
        else ""
    )
    config_path.write_text(
        f"""[general]
data_dir="{data_dir}"
db_path="{db_path}"
shutdown_timeout_secs=5
log_level="warn"
lock_runtime_mutations=false
allow_tv_mutations_in_shadow=false
allow_movie_mutations_in_shadow=false

[modules]
indexers=false
bt_external=false
usenet=false
media_tv=true
media_movies=true
media_subtitles=false
media_feeds=false
crossseed=false
guardian={gate_val}
racer=false
transcode=false
integrity=false
collections={gate_val}
policy_sync=false
requests={gate_val}
retention=false
notifications=false
live_tv=false
horizon=false
mediaserver=false
plex=false
web=true
mcp=false
media_music=false
media_books=false
media_illustrated=false

[globe]
auto_detect_wan_home=false

[web]
bind_addr="{HOST}:{port}"
auth_token="{auth_token}"
auth_bypass_local_lan=false
enable_ui=false
enable_mcp_http=false
enable_sonarr_compat=false
enable_radarr_compat=false
assistant_auto_triage=false
assistant_auto_repair=false

[storage]
download_roots=["{dl_root}"]
media_roots=["{tv_root}","{movie_root}"]
staging_dir="{staging_dir}"

[media]
tv_root="{tv_root}"
movie_root="{movie_root}"
auto_import_on_complete=false
tv_automation_enabled=false
movie_automation_enabled=false
metadata_backfill_enabled=false
artwork_sidecar_read=false
artwork_sidecar_write=false
{linked_sections}""",
        encoding="utf-8",
    )
    os.chmod(config_path, 0o600)
    return config_path


def parse_iso_date_or_datetime(value, field_name):
    if not isinstance(value, str) or not value.strip():
        raise AssertionError(f"invalid clock field {field_name}: expected non-empty ISO string")
    raw = value.strip()
    if len(raw) == 10 and raw[4] == "-" and raw[7] == "-":
        try:
            return "date", datetime.date.fromisoformat(raw)
        except ValueError as exc:
            raise AssertionError(f"invalid date in field {field_name}") from exc
    iso_candidate = f"{raw[:-1]}+00:00" if raw.endswith("Z") else raw
    try:
        dt = datetime.datetime.fromisoformat(iso_candidate)
    except ValueError as exc:
        raise AssertionError(f"invalid datetime in field {field_name}") from exc
    return "datetime", dt


def normalize_endpoint_clock_fields(parsed, route_template):
    if route_template == CALENDAR_ROUTE_TEMPLATE:
        if not isinstance(parsed, dict):
            raise AssertionError(f"route={route_template} expected JSON object")
        if "window_start" not in parsed or "window_end" not in parsed:
            raise AssertionError(f"route={route_template} missing window_start/window_end")
        start_kind, start_val = parse_iso_date_or_datetime(parsed["window_start"], "window_start")
        end_kind, end_val = parse_iso_date_or_datetime(parsed["window_end"], "window_end")
        if start_kind != end_kind:
            raise AssertionError(f"route={route_template} window_start/window_end type mismatch")
        if start_kind == "datetime" and (start_val.tzinfo is None) != (end_val.tzinfo is None):
            raise AssertionError(f"route={route_template} window_start/window_end timezone mismatch")
        delta = end_val - start_val
        if delta < datetime.timedelta(0):
            raise AssertionError(f"route={route_template} window_end precedes window_start")
        if start_kind == "date":
            delta_token = f"+{delta.days}d"
        else:
            delta_token = f"+{delta.days}d:{delta.seconds}s:{delta.microseconds}us"
        result = dict(parsed)
        result["window_start"] = "<NORMALIZED_WINDOW_START>"
        result["window_end"] = f"<NORMALIZED_WINDOW_END:{delta_token}>"
        return result

    if route_template == RECENT_EVENTS_ROUTE_TEMPLATE:
        if isinstance(parsed, list):
            events = parsed
            container_key = None
        elif isinstance(parsed, dict):
            if isinstance(parsed.get("events"), list):
                events = parsed["events"]
                container_key = "events"
            elif isinstance(parsed.get("items"), list):
                events = parsed["items"]
                container_key = "items"
            else:
                raise AssertionError(f"route={route_template} expected events list")
        else:
            raise AssertionError(f"route={route_template} expected JSON array or object")

        normalized_events = []
        for idx, event in enumerate(events):
            if not isinstance(event, dict):
                raise AssertionError(f"route={route_template} event[{idx}] expected JSON object")
            if "at" not in event:
                raise AssertionError(f"route={route_template} event[{idx}] missing field at")
            parse_iso_date_or_datetime(event["at"], "at")
            ev_copy = dict(event)
            ev_copy["at"] = "<NORMALIZED_EVENT_AT>"
            normalized_events.append(ev_copy)

        if container_key is None:
            return normalized_events
        result = dict(parsed)
        result[container_key] = normalized_events
        return result

    return parsed


def normalize_json_value(val):
    if isinstance(val, dict):
        return {
            k: normalize_json_value(v)
            for k, v in sorted(val.items())
            if k not in VOLATILE_KEYS
        }
    if isinstance(val, list):
        return [normalize_json_value(item) for item in val]
    return val


def normalize_response(raw_bytes, id_tokens=(), route_template=None):
    text = raw_bytes.decode("utf-8", errors="replace")
    for idx, token in enumerate(id_tokens):
        if token:
            text = text.replace(token, f"<ID_{idx}>")
    try:
        parsed = json.loads(text)
    except json.JSONDecodeError:
        if route_template in (CALENDAR_ROUTE_TEMPLATE, RECENT_EVENTS_ROUTE_TEMPLATE):
            raise AssertionError(f"route={route_template} expected valid JSON response")
        return text
    if route_template in (CALENDAR_ROUTE_TEMPLATE, RECENT_EVENTS_ROUTE_TEMPLATE):
        parsed = normalize_endpoint_clock_fields(parsed, route_template)
    return json.dumps(normalize_json_value(parsed), sort_keys=True, separators=(",", ":"))


def collect_diff_fields(baseline_obj, current_obj, prefix=""):
    if type(baseline_obj) is not type(current_obj):
        return [prefix or "<root>"]
    if isinstance(baseline_obj, dict):
        fields = []
        for key in sorted(set(baseline_obj.keys()) | set(current_obj.keys())):
            child_prefix = f"{prefix}.{key}" if prefix else key
            if key not in baseline_obj or key not in current_obj:
                fields.append(child_prefix)
            elif baseline_obj[key] != current_obj[key]:
                fields.extend(collect_diff_fields(baseline_obj[key], current_obj[key], child_prefix))
            if len(fields) > MAX_REPORTED_FIELDS:
                break
        return fields
    if isinstance(baseline_obj, list):
        fields = []
        if len(baseline_obj) != len(current_obj):
            fields.append(f"{prefix}[]" if prefix else "[]")
        for base_item, cur_item in zip(baseline_obj, current_obj):
            if base_item != cur_item:
                child_prefix = f"{prefix}[]" if prefix else "[]"
                fields.extend(collect_diff_fields(base_item, cur_item, child_prefix))
            if len(fields) > MAX_REPORTED_FIELDS:
                break
        return fields
    return [prefix or "<root>"]


def format_diff_fields(baseline_body, current_body):
    try:
        base_obj = json.loads(baseline_body)
        cur_obj = json.loads(current_body)
    except json.JSONDecodeError:
        return ["<non_json_body>"]
    raw_fields = collect_diff_fields(base_obj, cur_obj)
    deduped = []
    seen = set()
    for field in raw_fields:
        if field not in seen:
            seen.add(field)
            deduped.append(field)
    if len(deduped) > MAX_REPORTED_FIELDS:
        return deduped[:MAX_REPORTED_FIELDS] + [f"...(+{len(deduped) - MAX_REPORTED_FIELDS} more)"]
    return deduped or ["<body_diff>"]


def assert_phase_maps_equal(stage, baseline_map, current_map, route_templates=None):
    if baseline_map == current_map:
        return
    all_keys = sorted(set(baseline_map.keys()) | set(current_map.keys()))
    mismatches = []
    for key in all_keys:
        base_entry = baseline_map.get(key)
        cur_entry = current_map.get(key)
        if base_entry == cur_entry:
            continue
        template = (
            route_templates.get(key, f"{key[0]} {key[1]}")
            if route_templates is not None
            else f"{key[0]} {key[1]}"
        )
        if base_entry is None or cur_entry is None:
            mismatches.append(f"{template} fields=[<missing_route>]")
            continue
        base_st, base_body = base_entry
        cur_st, cur_body = cur_entry
        parts = [template]
        if base_st != cur_st:
            parts.append(f"status={base_st}!={cur_st}")
        if base_body != cur_body:
            fields = format_diff_fields(base_body, cur_body)
            parts.append(f"fields=[{','.join(fields)}]")
        mismatches.append(" ".join(parts))

    total = len(mismatches)
    bounded = mismatches[:MAX_REPORTED_ROUTES]
    if total > MAX_REPORTED_ROUTES:
        bounded.append(f"...(+{total - MAX_REPORTED_ROUTES} more routes)")
    raise AssertionError(
        f"stage={stage} mismatch_count={total} details={'; '.join(bounded)}"
    )


def assert_no_canary_leaks(raw_bytes, secrets_and_canaries, check_restricted_kind=True):
    arr_backup.assert_no_leaks(raw_bytes, secrets_and_canaries)
    if not check_restricted_kind:
        return
    try:
        parsed = json.loads(raw_bytes.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return
    stack = [parsed]
    while stack:
        cur = stack.pop()
        if isinstance(cur, dict):
            kind_val = cur.get("kind")
            if isinstance(kind_val, str) and kind_val.strip().lower() in ("adult", "xxx"):
                raise AssertionError("restricted catalog kind exposed in JSON response")
            stack.extend(cur.values())
        elif isinstance(cur, list):
            stack.extend(cur)


def http_call(port, method, path, token=None, body=None, secrets_and_canaries=()):
    headers = {}
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    if body is not None:
        headers["Content-Type"] = "application/json"
    status, data, _ = arr_backup.raw_http(port, method, path, body=body, headers=headers)
    assert_no_canary_leaks(data, secrets_and_canaries)
    return status, data


def seed_linked_dependent_rows(
    conn,
    *,
    issue_id,
    job_id,
    plex_key,
    catalog_item_id,
    media_file_id,
    issue_title,
    issue_message,
    reporter_name,
    overlay_rel_path,
    overlay_sha256,
    now,
):
    conn.execute(
        """INSERT INTO media_issues
           (id, catalog_item_id, kind, title, tmdb_id, season_number, episode_number,
            issue_type, status, message, reported_by_user_id, reported_by_name,
            resolved_by_user_id, resolution_note, created_at, updated_at, resolved_at)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
        (
            issue_id,
            catalog_item_id,
            "movie",
            issue_title,
            None,
            None,
            None,
            "other",
            "resolved",
            issue_message,
            None,
            reporter_name,
            None,
            "archived",
            now,
            now,
            now,
        ),
    )
    conn.execute(
        """INSERT INTO postprocess_jobs
           (id, module_id, catalog_item_id, media_file_id, job_kind, status,
            priority, attempts, max_attempts, next_run_at, started_at, finished_at,
            lease_owner, lease_expires_at, last_error, inode_lock_checked, dry_run,
            detail_json, result_json, created_at, updated_at)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
        (
            job_id,
            "collections",
            catalog_item_id,
            media_file_id,
            "kometa_overlay_render",
            "succeeded",
            50,
            0,
            1,
            now,
            now,
            now,
            None,
            None,
            None,
            1,
            1,
            "{}",
            "{}",
            now,
            now,
        ),
    )
    conn.execute(
        """INSERT INTO kometa_overlay_state
           (plex_item_rating_key, plex_section_key, catalog_item_id, original_rel_path,
            original_sha256, original_plex_thumb_path, applied_hash, applied_badges_json,
            applied_plex_thumb_path, applied_at, last_error, updated_at)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
        (
            plex_key,
            "1",
            catalog_item_id,
            overlay_rel_path,
            overlay_sha256,
            None,
            None,
            "[]",
            None,
            None,
            "archived",
            now,
        ),
    )


def ensure_inode_index_row(conn, *, path, dev, ino, size_bytes, modified_at):
    existing = conn.execute(
        "SELECT dev, ino, size_bytes FROM inode_index WHERE path = ?",
        (path,),
    ).fetchone()
    expected = (dev, ino, size_bytes)
    if existing is not None:
        assert existing == expected, (
            f"inode_index conflict for {path}: "
            f"existing={existing} != expected={expected}"
        )
        return
    conn.execute(
        """INSERT INTO inode_index
           (path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?)""",
        (
            path,
            dev,
            ino,
            1,
            size_bytes,
            None,
            None,
            modified_at,
        ),
    )


def seed_ordinary_rows(db_path, tv_root, movie_root, ord_file_path, ord_bytes, linked=False):
    arr_backup.assert_no_sqlite_sidecars(db_path, "stopped db before ordinary seed")
    now = "2026-01-01T00:00:00Z"
    st = ord_file_path.stat()
    conn = sqlite3.connect(str(db_path))
    try:
        with conn:
            conn.execute(
                """INSERT INTO catalog_items
                   (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                (
                    "ord-tv-0001",
                    "tv",
                    "Inert Signal",
                    2024,
                    "tvdb:990001",
                    1,
                    "default",
                    str(tv_root / "Inert Signal"),
                    "wanted",
                    "{}",
                    now,
                    now,
                ),
            )
            conn.execute(
                """INSERT INTO catalog_nodes
                   (id, catalog_item_id, parent_node_id, node_kind, index_number, secondary_index, title, monitored, air_or_release_at, status, cutoff_met, domain_meta_json, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                (
                    "ord-node-0001",
                    "ord-tv-0001",
                    None,
                    "episode",
                    1,
                    1,
                    "Pilot",
                    1,
                    now,
                    "wanted",
                    0,
                    "{}",
                    now,
                    now,
                ),
            )
            conn.execute(
                """INSERT INTO catalog_items
                   (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                (
                    "ord-mv-0002",
                    "movie",
                    "Inert Duplicate",
                    2024,
                    "tmdb:990002",
                    1,
                    "default",
                    str(movie_root / "Inert Duplicate (2024)"),
                    "available",
                    "{}",
                    now,
                    now,
                ),
            )
            conn.execute(
                """INSERT INTO media_files
                   (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                (
                    "ord-file-0002",
                    "ord-mv-0002",
                    str(ord_file_path),
                    len(ord_bytes),
                    st.st_dev,
                    st.st_ino,
                    "1080p",
                    100,
                    None,
                    now,
                ),
            )
            ensure_inode_index_row(
                conn,
                path=str(ord_file_path),
                dev=st.st_dev,
                ino=st.st_ino,
                size_bytes=len(ord_bytes),
                modified_at=now,
            )
            if linked:
                seed_linked_dependent_rows(
                    conn,
                    issue_id="ord-issue-0002",
                    job_id="ord-job-0002",
                    plex_key="ord-plex-0002",
                    catalog_item_id="ord-mv-0002",
                    media_file_id="ord-file-0002",
                    issue_title="Inert Signal Issue",
                    issue_message="Inert ordinary archived issue",
                    reporter_name="ord-user",
                    overlay_rel_path="ord-overlay-0002.jpg",
                    overlay_sha256="0" * 64,
                    now=now,
                )
    finally:
        conn.close()
    arr_backup.assert_no_sqlite_sidecars(db_path, "stopped db after ordinary seed")


def seed_restricted_row(
    db_path,
    restricted_root,
    rst_file_path,
    rst_bytes,
    restricted_id,
    restricted_ext_id,
    restricted_node_id,
    restricted_file_id,
    linked=False,
    restricted_kind="adult",
):
    arr_backup.assert_no_sqlite_sidecars(db_path, "stopped db before restricted seed")
    now = "2026-01-01T00:00:00Z"
    st = rst_file_path.stat()
    rst_dev = st.st_dev + 1
    rst_ino = st.st_ino
    conn = sqlite3.connect(str(db_path))
    try:
        with conn:
            conn.execute(
                """INSERT INTO catalog_items
                   (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                (
                    restricted_id,
                    restricted_kind,
                    "Inert Duplicate",
                    2024,
                    restricted_ext_id,
                    1,
                    "default",
                    str(restricted_root / "Inert Duplicate (2024)"),
                    "available",
                    "{}",
                    now,
                    now,
                ),
            )
            conn.execute(
                """INSERT INTO catalog_nodes
                   (id, catalog_item_id, parent_node_id, node_kind, index_number, secondary_index, title, monitored, air_or_release_at, status, cutoff_met, domain_meta_json, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                (
                    restricted_node_id,
                    restricted_id,
                    None,
                    "episode",
                    1,
                    1,
                    "Inert Duplicate Node",
                    1,
                    now,
                    "wanted",
                    0,
                    "{}",
                    now,
                    now,
                ),
            )
            conn.execute(
                """INSERT INTO media_files
                   (id, catalog_item_id, path, size_bytes, dev, ino, quality_label, score, source_info_hash, imported_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                (
                    restricted_file_id,
                    restricted_id,
                    str(rst_file_path),
                    len(rst_bytes),
                    rst_dev,
                    rst_ino,
                    "1080p",
                    100,
                    None,
                    now,
                ),
            )
            ensure_inode_index_row(
                conn,
                path=str(rst_file_path),
                dev=rst_dev,
                ino=rst_ino,
                size_bytes=len(rst_bytes),
                modified_at=now,
            )
            conn.execute(
                """INSERT INTO catalog_artwork
                   (catalog_item_id, kind, season_number, source, source_ref, cache_key, pinned, width, height, etag, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                (
                    restricted_id,
                    "poster",
                    -1,
                    "custom",
                    "canary-art-ref",
                    None,
                    0,
                    None,
                    None,
                    None,
                    now,
                ),
            )
            if linked:
                seed_linked_dependent_rows(
                    conn,
                    issue_id="canary-rst-issue-9991",
                    job_id="canary-rst-job-9991",
                    plex_key="canary-rst-plex-9991",
                    catalog_item_id=restricted_id,
                    media_file_id=restricted_file_id,
                    issue_title="Canary Restricted Issue",
                    issue_message="Canary restricted issue message",
                    reporter_name="canary-reporter",
                    overlay_rel_path="canary-overlay-9991.jpg",
                    overlay_sha256="f" * 64,
                    now=now,
                )
    finally:
        conn.close()
    arr_backup.assert_no_sqlite_sidecars(db_path, "stopped db after restricted seed")


ID_PROBE_TEMPLATES = (
    ("GET", "/api/v1/tv/{id}", None),
    ("GET", "/api/v1/movies/{id}", None),
    ("GET", "/api/v1/library/{id}/provenance", None),
    ("GET", "/api/v1/library/{id}/delete-preview", None),
    ("GET", "/api/v1/library/{id}/nodes", None),
    ("GET", "/api/v1/library/{id}/rename-preview", None),
    ("GET", "/api/v1/library/{id}/artwork/candidates", None),
    ("GET", "/api/v1/artwork/{id}?exp=1&sig=invalid", None),
    ("POST", "/api/v1/library/{id}/search", b"{}"),
    ("POST", "/api/v1/library/{id}/files/{file_id}/probe", None),
)

EMPTY_COLLECTION_ID_PROBE = ("GET", "/api/v1/library/{id}/nodes")


def id_probe_specs(item_id, file_id):
    return [
        (
            method,
            template,
            template.replace("{id}", item_id).replace("{file_id}", file_id),
            body,
        )
        for method, template, body in ID_PROBE_TEMPLATES
    ]


def id_probe_endpoints(item_id, file_id):
    return [(method, path, body) for method, _, path, body in id_probe_specs(item_id, file_id)]


def validate_absent_id_probe_response(
    method, template, status, raw_bytes, id_tokens=(), stage="absent_probe_admin"
):
    if (method, template) == EMPTY_COLLECTION_ID_PROBE:
        assert status == 200, (
            f"stage={stage} route={method} {template} expected_status=200 actual_status={status}"
        )
        try:
            parsed = json.loads(raw_bytes.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise AssertionError(
                f"stage={stage} route={method} {template} expected_body=[] actual_status={status}"
            ) from exc
        assert parsed == [], (
            f"stage={stage} route={method} {template} expected_body=[] actual_status={status}"
        )
    else:
        assert not (200 <= status < 300), (
            f"stage={stage} route={method} {template} "
            f"expected_status=non-2xx actual_status={status}"
        )
    return normalize_response(raw_bytes, id_tokens)


LINKED_EXTRA_ENDPOINTS = (
    ("GET", "/api/v1/issues", None),
    ("GET", "/api/v1/postprocess/jobs?status=succeeded", None),
    ("GET", "/api/v1/collections/overlays/status", None),
    ("GET", "/api/v1/hygiene/history", None),
)


def list_and_meta_endpoints(linked=False):
    dup_q = quote("Inert Duplicate", safe="")
    routes = [
        ("GET", "/api/v1/library", None),
        ("GET", f"/api/v1/library?q={dup_q}", None),
        ("GET", "/api/v1/library/wall", None),
        ("GET", "/api/v1/wanted/missing", None),
        ("GET", "/api/v1/wanted/unreleased", None),
        ("GET", "/api/v1/wanted/cutoff", None),
        ("GET", "/api/v1/activity/history", None),
        ("GET", "/api/v1/activity/blocklist", None),
        ("GET", "/api/v1/calendar", None),
        ("GET", "/api/v1/storage/stats", None),
        ("GET", "/api/v1/status", None),
        ("GET", "/api/v1/events/recent", None),
        ("GET", "/api/v1/web/errors", None),
    ]
    if linked:
        routes.extend(LINKED_EXTRA_ENDPOINTS)
    return routes


def validate_unfiltered_postprocess_jobs(raw_bytes):
    obj = json.loads(raw_bytes.decode("utf-8"))
    assert isinstance(obj, dict), "expected JSON object for unfiltered postprocess jobs"
    jobs = obj.get("jobs")
    assert isinstance(jobs, list), "expected jobs list in unfiltered postprocess jobs"
    assert obj.get("count") == len(jobs), (
        f"unfiltered postprocess jobs count={obj.get('count')} != len(jobs)={len(jobs)}"
    )
    fixture_positive_count = 0
    for idx, row in enumerate(jobs):
        assert isinstance(row, dict), f"unfiltered postprocess job[{idx}] expected JSON object"
        is_fixture_positive = (
            row.get("id") == "ord-job-0002"
            and row.get("job_kind") == "kometa_overlay_render"
            and row.get("status") == "succeeded"
        )
        is_planned_sync = (
            row.get("id") != "ord-job-0002"
            and row.get("job_kind") == "kometa_collection_sync"
            and row.get("status") == "planned"
        )
        if is_fixture_positive:
            fixture_positive_count += 1
        elif not is_planned_sync:
            raise AssertionError(
                f"unexpected unfiltered postprocess job[{idx}] "
                f"job_kind={row.get('job_kind')!r} status={row.get('status')!r}"
            )
    assert fixture_positive_count == 1, (
        f"expected 1 fixture positive job in unfiltered postprocess jobs, got {fixture_positive_count}"
    )


def verify_linked_positive_controls(port, auth_token, secrets_and_canaries):
    _, issues_raw = http_call(
        port, "GET", "/api/v1/issues", token=auth_token, secrets_and_canaries=secrets_and_canaries
    )
    issues_obj = json.loads(issues_raw.decode("utf-8"))
    assert issues_obj.get("count") == 1, f"expected 1 ordinary issue, got {issues_obj.get('count')}"
    assert [it.get("id") for it in issues_obj.get("issues", [])] == ["ord-issue-0002"]

    jobs_st, jobs_raw = http_call(
        port,
        "GET",
        "/api/v1/postprocess/jobs?status=succeeded",
        token=auth_token,
        secrets_and_canaries=secrets_and_canaries,
    )
    assert jobs_st == 200, f"expected 200 for succeeded postprocess jobs, got {jobs_st}"
    jobs_obj = json.loads(jobs_raw.decode("utf-8"))
    assert jobs_obj.get("count") == 1, f"expected 1 ordinary job, got {jobs_obj.get('count')}"
    assert [it.get("id") for it in jobs_obj.get("jobs", [])] == ["ord-job-0002"]

    unfiltered_st, unfiltered_raw = http_call(
        port,
        "GET",
        "/api/v1/postprocess/jobs",
        token=auth_token,
        secrets_and_canaries=secrets_and_canaries,
    )
    assert unfiltered_st == 200, (
        f"expected 200 for unfiltered postprocess jobs, got {unfiltered_st}"
    )
    validate_unfiltered_postprocess_jobs(unfiltered_raw)

    _, ov_raw = http_call(
        port,
        "GET",
        "/api/v1/collections/overlays/status",
        token=auth_token,
        secrets_and_canaries=secrets_and_canaries,
    )
    ov_obj = json.loads(ov_raw.decode("utf-8"))
    assert ov_obj.get("total") == 1, f"expected 1 ordinary overlay, got {ov_obj.get('total')}"
    assert [it.get("plex_item_rating_key") for it in ov_obj.get("states", [])] == [
        "ord-plex-0002"
    ]

    _, hyg_raw = http_call(
        port,
        "GET",
        "/api/v1/hygiene/history",
        token=auth_token,
        secrets_and_canaries=secrets_and_canaries,
    )
    hyg_obj = json.loads(hyg_raw.decode("utf-8"))
    assert hyg_obj.get("count") == 0, f"expected 0 hygiene history rows, got {hyg_obj.get('count')}"
    assert hyg_obj.get("items") == []


def validate_storage_stats_parity(storage_obj, status_inodes):
    assert isinstance(storage_obj, dict), "expected JSON object in /api/v1/storage/stats"
    storage_inodes = storage_obj.get("stats")
    assert isinstance(storage_inodes, dict), (
        "expected stats object in /api/v1/storage/stats"
    )
    assert storage_inodes == status_inodes, (
        "expected /api/v1/storage/stats stats to match /api/v1/status inode_stats"
    )


def collect_phase(
    port,
    auth_token,
    absent_id,
    absent_file_id,
    secrets_and_canaries,
    linked=False,
    padded=False,
    expected_ord_bytes=None,
):
    unauth = {}
    admin_list = {}
    admin_raw = {}
    for method, path, body in list_and_meta_endpoints(linked=linked):
        u_st, u_raw = http_call(
            port, method, path, token=None, body=body, secrets_and_canaries=secrets_and_canaries
        )
        assert u_st == 401, (
            f"stage=list_meta_unauth route={method} {path} expected_status=401 actual_status={u_st}"
        )
        unauth[(method, path)] = (u_st, normalize_response(u_raw))

        a_st, a_raw = http_call(
            port,
            method,
            path,
            token=auth_token,
            body=body,
            secrets_and_canaries=secrets_and_canaries,
        )
        assert a_st == 200, (
            f"stage=list_meta_admin route={method} {path} expected_status=200 actual_status={a_st}"
        )
        admin_raw[(method, path)] = a_raw
        admin_list[(method, path)] = (
            a_st,
            normalize_response(a_raw, route_template=f"{method} {path}"),
        )

    # Verify ordinary baseline items are visible in library & duplicate-title search
    _, lib_raw = http_call(
        port, "GET", "/api/v1/library", token=auth_token, secrets_and_canaries=secrets_and_canaries
    )
    lib_obj = json.loads(lib_raw.decode("utf-8"))
    assert lib_obj.get("total") == 2, f"expected 2 ordinary items, got {lib_obj.get('total')}"
    assert [it.get("id") for it in lib_obj.get("items", [])] == [
        "ord-mv-0002",
        "ord-tv-0001",
    ]

    _, dup_raw = http_call(
        port,
        "GET",
        f"/api/v1/library?q={quote('Inert Duplicate', safe='')}",
        token=auth_token,
        secrets_and_canaries=secrets_and_canaries,
    )
    dup_obj = json.loads(dup_raw.decode("utf-8"))
    assert dup_obj.get("total") == 1, f"expected 1 duplicate match, got {dup_obj.get('total')}"
    assert [it.get("id") for it in dup_obj.get("items", [])] == ["ord-mv-0002"]

    # Verify nonempty ordinary inode positive controls on /api/v1/status and /api/v1/storage/stats
    status_obj = json.loads(admin_raw[("GET", "/api/v1/status")].decode("utf-8"))
    indexed_inodes = status_obj.get("indexed_inodes")
    status_inodes = status_obj.get("inode_stats")
    assert isinstance(indexed_inodes, int) and not isinstance(indexed_inodes, bool), (
        "expected integer indexed_inodes in /api/v1/status"
    )
    assert indexed_inodes == 1, (
        f"expected 1 indexed inode in /api/v1/status, got {indexed_inodes}"
    )
    assert isinstance(status_inodes, dict), "expected inode_stats object in /api/v1/status"
    assert status_inodes.get("total_files") == 1, (
        f"expected total_files=1 in /api/v1/status, got {status_inodes.get('total_files')}"
    )
    assert status_inodes.get("unique_inodes") == 1, (
        f"expected unique_inodes=1 in /api/v1/status, got {status_inodes.get('unique_inodes')}"
    )
    assert (
        isinstance(status_inodes.get("total_bytes"), int)
        and not isinstance(status_inodes.get("total_bytes"), bool)
        and status_inodes["total_bytes"] > 0
    ), "expected positive total_bytes in /api/v1/status"
    assert (
        isinstance(status_inodes.get("unique_bytes"), int)
        and not isinstance(status_inodes.get("unique_bytes"), bool)
        and status_inodes["unique_bytes"] > 0
    ), "expected positive unique_bytes in /api/v1/status"
    if expected_ord_bytes is not None:
        assert status_inodes["total_bytes"] == expected_ord_bytes, (
            f"expected total_bytes={expected_ord_bytes} in /api/v1/status, "
            f"got {status_inodes['total_bytes']}"
        )
        assert status_inodes["unique_bytes"] == expected_ord_bytes, (
            f"expected unique_bytes={expected_ord_bytes} in /api/v1/status, "
            f"got {status_inodes['unique_bytes']}"
        )

    storage_obj = json.loads(admin_raw[("GET", "/api/v1/storage/stats")].decode("utf-8"))
    validate_storage_stats_parity(storage_obj, status_inodes)

    if linked:
        verify_linked_positive_controls(port, auth_token, secrets_and_canaries)

    # Absent ID probes (unauth + admin)
    absent_probes = {}
    for method, template, path, body in id_probe_specs(absent_id, absent_file_id):
        u_st, u_raw = http_call(
            port, method, path, token=None, body=body, secrets_and_canaries=secrets_and_canaries
        )
        if template == "/api/v1/artwork/{id}?exp=1&sig=invalid":
            assert u_st in (400, 401, 403, 404), (
                f"stage=absent_probe_unauth route={method} {template} "
                f"expected_status=400/401/403/404 actual_status={u_st}"
            )
        else:
            assert u_st == 401, (
                f"stage=absent_probe_unauth route={method} {template} "
                f"expected_status=401 actual_status={u_st}"
            )
        unauth[(method, path)] = (u_st, normalize_response(u_raw, (absent_id, absent_file_id)))

        a_st, a_raw = http_call(
            port,
            method,
            path,
            token=auth_token,
            body=body,
            secrets_and_canaries=secrets_and_canaries,
        )
        absent_probes[(method, path)] = (
            a_st,
            validate_absent_id_probe_response(
                method,
                template,
                a_st,
                a_raw,
                (absent_id, absent_file_id),
                stage="absent_probe_admin",
            ),
        )

    # Restricted kind query must fail closed identically to unknown kind
    bad_st, bad_raw = http_call(
        port,
        "GET",
        "/api/v1/library?kind=nonexistent_kind",
        token=auth_token,
        secrets_and_canaries=secrets_and_canaries,
    )
    rst_kind_st, rst_kind_raw = http_call(
        port,
        "GET",
        "/api/v1/library?kind=adult",
        token=auth_token,
        secrets_and_canaries=secrets_and_canaries,
    )
    assert bad_st == 400 and rst_kind_st == 400, (
        f"expected 400 for kind=nonexistent_kind and kind=adult, got {bad_st} and {rst_kind_st}"
    )
    assert normalize_response(bad_raw, ("nonexistent_kind",)) == normalize_response(
        rst_kind_raw, ("adult",)
    )
    if padded:
        padded_kind_st, _ = http_call(
            port,
            "GET",
            f"/api/v1/library?kind={quote(PADDED_RESTRICTED_KIND, safe='')}",
            token=auth_token,
            secrets_and_canaries=secrets_and_canaries,
        )
        assert padded_kind_st == 400, (
            f"expected 400 for padded restricted kind query, got {padded_kind_st}"
        )

    return unauth, admin_list, absent_probes


def check_log_clean(log_path, secrets_and_canaries):
    raw = log_path.read_bytes()
    arr_backup.assert_no_leaks(raw, secrets_and_canaries)


def build_route_templates(absent_id, absent_file_id, linked=False):
    route_templates = {
        (method, path): f"{method} {path}"
        for method, path, _ in list_and_meta_endpoints(linked=linked)
    }
    for method, template, path, _ in id_probe_specs(absent_id, absent_file_id):
        route_templates[(method, path)] = f"{method} {template}"
    return route_templates


def load_restricted_clients_module():
    import verify_restricted_clients as restricted_clients  # noqa: E402

    return restricted_clients


def normalize_tools_observation(observed, id_tokens=(), secrets_and_canaries=()):
    if not isinstance(observed, dict) or not observed:
        raise AssertionError("tools observation must be a non-empty dict")
    raw_all = json.dumps(observed, sort_keys=True, separators=(",", ":")).encode("utf-8")
    assert_no_canary_leaks(raw_all, secrets_and_canaries)
    normalized_map = {}
    for key, value in sorted(observed.items()):
        raw_val = json.dumps(value, sort_keys=True, separators=(",", ":")).encode("utf-8")
        normalized_map[("MCP", str(key))] = (200, normalize_response(raw_val, id_tokens))
    return normalized_map


def build_tools_route_templates(*tool_maps):
    templates = {}
    for tool_map in tool_maps:
        if not tool_map:
            continue
        for key in tool_map:
            templates[key] = f"{key[0]} {key[1]}"
    return templates


def assert_restricted_vs_absent_id_parity(
    port,
    auth_token,
    absent_id,
    absent_file_id,
    restricted_id,
    restricted_file_id,
    base_unauth,
    base_absent,
    secrets_and_canaries,
    stage_prefix="",
):
    for (method, template, path_abs, _), (method_rst, template_rst, path_rst, body_rst) in zip(
        id_probe_specs(absent_id, absent_file_id),
        id_probe_specs(restricted_id, restricted_file_id),
    ):
        assert method == method_rst and template == template_rst
        u_st, u_raw = http_call(
            port,
            method_rst,
            path_rst,
            token=None,
            body=body_rst,
            secrets_and_canaries=secrets_and_canaries,
        )
        exp_u_st, exp_u_norm = base_unauth[(method, path_abs)]
        got_u_norm = normalize_response(u_raw, (restricted_id, restricted_file_id))
        assert u_st == exp_u_st, (
            f"stage={stage_prefix}restricted_vs_absent_unauth route={method_rst} {template_rst} "
            f"expected_status={exp_u_st} actual_status={u_st}"
        )
        assert got_u_norm == exp_u_norm, (
            f"stage={stage_prefix}restricted_vs_absent_unauth route={method_rst} {template_rst} "
            f"expected_status={exp_u_st} actual_status={u_st} body_mismatch"
        )

        a_st, a_raw = http_call(
            port,
            method_rst,
            path_rst,
            token=auth_token,
            body=body_rst,
            secrets_and_canaries=secrets_and_canaries,
        )
        exp_a_st, exp_a_norm = base_absent[(method, path_abs)]
        got_a_norm = validate_absent_id_probe_response(
            method_rst,
            template_rst,
            a_st,
            a_raw,
            (restricted_id, restricted_file_id),
            stage=f"{stage_prefix}restricted_vs_absent_admin",
        )
        assert a_st == exp_a_st, (
            f"stage={stage_prefix}restricted_vs_absent_admin route={method_rst} {template_rst} "
            f"expected_status={exp_a_st} actual_status={a_st}"
        )
        assert got_a_norm == exp_a_norm, (
            f"stage={stage_prefix}restricted_vs_absent_admin route={method_rst} {template_rst} "
            f"expected_status={exp_a_st} actual_status={a_st} body_mismatch"
        )


def verify_restricted_boot_pass(
    *,
    binary,
    cfg_path,
    port,
    env,
    cwd_dir,
    log_path,
    home_dir,
    active_children,
    auth_token,
    absent_id,
    absent_file_id,
    restricted_id,
    restricted_file_id,
    base_unauth,
    base_list,
    base_absent,
    route_templates,
    secrets_and_canaries,
    stage_prefix="",
    linked=False,
    padded=False,
    expected_ord_bytes=None,
    tools_client=None,
    mcp_token=None,
    base_tools=None,
):
    proc = boot_monarr_with_log(
        binary, cfg_path, port, env, cwd_dir, log_path, active_children
    )
    rst_unauth, rst_list, rst_absent = collect_phase(
        port,
        auth_token,
        absent_id,
        absent_file_id,
        secrets_and_canaries,
        linked=linked,
        padded=padded,
        expected_ord_bytes=expected_ord_bytes,
    )

    assert_phase_maps_equal(
        f"{stage_prefix}baseline_vs_restricted_unauth",
        base_unauth,
        rst_unauth,
        route_templates,
    )
    assert_phase_maps_equal(
        f"{stage_prefix}baseline_vs_restricted_admin_list",
        base_list,
        rst_list,
        route_templates,
    )
    assert_phase_maps_equal(
        f"{stage_prefix}baseline_vs_restricted_absent_probes",
        base_absent,
        rst_absent,
        route_templates,
    )
    print(f"PASS {stage_prefix}baseline_vs_restricted_visibility", flush=True)

    assert_restricted_vs_absent_id_parity(
        port,
        auth_token,
        absent_id,
        absent_file_id,
        restricted_id,
        restricted_file_id,
        base_unauth,
        base_absent,
        secrets_and_canaries,
        stage_prefix=stage_prefix,
    )
    print(f"PASS {stage_prefix}absent_vs_restricted_id_parity", flush=True)

    if tools_client is not None:
        rst_tools_absent_raw = tools_client.observe(
            port,
            mcp_token,
            guessed_id=absent_id,
            guessed_file_id=absent_file_id,
            forbidden=tuple(secrets_and_canaries),
        )
        rst_tools_absent = normalize_tools_observation(
            rst_tools_absent_raw,
            (absent_id, absent_file_id),
            secrets_and_canaries=secrets_and_canaries,
        )
        assert_phase_maps_equal(
            f"{stage_prefix}baseline_vs_restricted_tools",
            base_tools,
            rst_tools_absent,
            build_tools_route_templates(base_tools, rst_tools_absent),
        )

        rst_tools_hidden_raw = tools_client.observe(
            port,
            mcp_token,
            guessed_id=restricted_id,
            guessed_file_id=restricted_file_id,
            forbidden=tuple(secrets_and_canaries),
        )
        rst_tools_hidden = normalize_tools_observation(
            rst_tools_hidden_raw,
            (restricted_id, restricted_file_id),
            secrets_and_canaries=secrets_and_canaries,
        )
        assert_phase_maps_equal(
            f"{stage_prefix}absent_vs_restricted_tools_id_parity",
            base_tools,
            rst_tools_hidden,
            build_tools_route_templates(base_tools, rst_tools_hidden),
        )
        print(f"PASS {stage_prefix}tools_visibility_and_id_parity", flush=True)

    arr_backup.stop_monarr(proc, active_children)
    check_log_clean(log_path, secrets_and_canaries)
    assert list(home_dir.iterdir()) == [], "CLI defaults must never touch HOME"
    print(f"PASS {stage_prefix}log_and_home_isolation", flush=True)


def verify_restricted_visibility(binary, linked=False, padded=False, tools=False):
    active_children = []
    temp_dirs = []
    try:
        root = Path(tempfile.mkdtemp(prefix="monarr-p13a-")).resolve()
        temp_dirs.append(root)
        os.chmod(root, 0o700)

        home_dir = root / "home"
        tmp_dir = root / "tmp"
        cwd_dir = root / "cwd"
        data_dir = root / "data"
        tv_root = root / "tv"
        movie_root = root / "movies"
        restricted_root = root / "restricted"
        dl_root = root / "downloads"
        staging_dir = root / "staging"
        for folder in (
            home_dir,
            tmp_dir,
            cwd_dir,
            data_dir,
            tv_root,
            movie_root,
            restricted_root,
            dl_root,
            staging_dir,
        ):
            folder.mkdir(mode=0o700, exist_ok=True)
            os.chmod(folder, 0o700)

        ord_dir = movie_root / "Inert Duplicate (2024)"
        ord_dir.mkdir(mode=0o700, exist_ok=True)
        ord_file_path = ord_dir / "inert-duplicate.mkv"
        ord_bytes = b"inert-ordinary-bytes\n"
        ord_file_path.write_bytes(ord_bytes)
        os.chmod(ord_file_path, 0o600)

        rst_dir = restricted_root / "Inert Duplicate (2024)"
        rst_dir.mkdir(mode=0o700, exist_ok=True)
        rst_file_path = rst_dir / "inert-restricted.mkv"
        rst_bytes = b"inert-restricted-bytes\n"
        rst_file_path.write_bytes(rst_bytes)
        os.chmod(rst_file_path, 0o600)

        db_path = data_dir / "monarr.db"
        env = arr_backup.private_env(tmp_dir, home_dir)
        port = arr_backup.free_loopback_port()
        auth_token = secrets.token_hex(32)
        mcp_token = secrets.token_hex(32) if tools else None
        tools_client = load_restricted_clients_module() if tools else None
        cfg_path = write_isolated_config(
            root,
            port,
            auth_token,
            db_path,
            data_dir,
            tv_root,
            movie_root,
            dl_root,
            staging_dir,
            linked=linked,
        )
        if tools_client is not None:
            tools_client.configure(cfg_path, mcp_token)
            os.chmod(cfg_path, 0o600)

        absent_id = "missing-item-0000"
        absent_file_id = "missing-file-0000"
        restricted_id = "canary-rst-item-9991"
        restricted_ext_id = "canary-ext-9991"
        restricted_node_id = "canary-rst-node-9991"
        restricted_file_id = "canary-rst-file-9991"

        secrets_and_canaries = [
            auth_token,
            restricted_id,
            restricted_ext_id,
            restricted_node_id,
            restricted_file_id,
            str(restricted_root),
            str(rst_file_path),
            "canary-art-ref",
            "Inert Duplicate Node",
        ]
        if linked:
            secrets_and_canaries.extend(
                [
                    "canary-rst-issue-9991",
                    "Canary Restricted Issue",
                    "Canary restricted issue message",
                    "canary-reporter",
                    "canary-rst-job-9991",
                    "canary-rst-plex-9991",
                    "canary-overlay-9991.jpg",
                ]
            )

        restricted_kind = PADDED_RESTRICTED_KIND if padded else "adult"
        if padded:
            secrets_and_canaries.append(restricted_kind)
        if mcp_token is not None:
            secrets_and_canaries.append(mcp_token)

        # Boot 0: initialize schema via real binary, then stop cleanly
        init_log = tmp_dir / "init.log"
        proc = boot_monarr_with_log(
            binary, cfg_path, port, env, cwd_dir, init_log, active_children
        )
        arr_backup.stop_monarr(proc, active_children)
        check_log_clean(init_log, secrets_and_canaries)
        assert list(home_dir.iterdir()) == [], "CLI defaults must never touch HOME"

        # Seed ordinary items in stopped disposable SQLite
        seed_ordinary_rows(
            db_path, tv_root, movie_root, ord_file_path, ord_bytes, linked=linked
        )

        # Boot 1: Baseline (without restricted row)
        boot1_log = tmp_dir / "boot1.log"
        proc = boot_monarr_with_log(
            binary, cfg_path, port, env, cwd_dir, boot1_log, active_children
        )
        base_unauth, base_list, base_absent = collect_phase(
            port,
            auth_token,
            absent_id,
            absent_file_id,
            secrets_and_canaries,
            linked=linked,
            padded=padded,
            expected_ord_bytes=len(ord_bytes),
        )
        base_tools = None
        if tools_client is not None:
            base_tools_raw = tools_client.observe(
                port,
                mcp_token,
                guessed_id=absent_id,
                guessed_file_id=absent_file_id,
                forbidden=tuple(secrets_and_canaries),
            )
            base_tools = normalize_tools_observation(
                base_tools_raw,
                (absent_id, absent_file_id),
                secrets_and_canaries=secrets_and_canaries,
            )
        arr_backup.stop_monarr(proc, active_children)
        check_log_clean(boot1_log, secrets_and_canaries)
        assert list(home_dir.iterdir()) == [], "CLI defaults must never touch HOME"
        print("PASS baseline_ordinary_visibility", flush=True)
        if tools_client is not None:
            print("PASS baseline_tools_visibility", flush=True)

        # Insert synthetic restricted catalog row in stopped disposable SQLite
        seed_restricted_row(
            db_path,
            restricted_root,
            rst_file_path,
            rst_bytes,
            restricted_id,
            restricted_ext_id,
            restricted_node_id,
            restricted_file_id,
            linked=linked,
            restricted_kind=restricted_kind,
        )

        route_templates = build_route_templates(absent_id, absent_file_id, linked=linked)

        # Boot 2: Restricted row present in SQLite
        boot2_log = tmp_dir / "boot2.log"
        verify_restricted_boot_pass(
            binary=binary,
            cfg_path=cfg_path,
            port=port,
            env=env,
            cwd_dir=cwd_dir,
            log_path=boot2_log,
            home_dir=home_dir,
            active_children=active_children,
            auth_token=auth_token,
            absent_id=absent_id,
            absent_file_id=absent_file_id,
            restricted_id=restricted_id,
            restricted_file_id=restricted_file_id,
            base_unauth=base_unauth,
            base_list=base_list,
            base_absent=base_absent,
            route_templates=route_templates,
            secrets_and_canaries=secrets_and_canaries,
            stage_prefix="",
            linked=linked,
            padded=padded,
            expected_ord_bytes=len(ord_bytes),
            tools_client=tools_client,
            mcp_token=mcp_token,
            base_tools=base_tools,
        )

        # Boot 3: Clean restart with unchanged restricted DB (denial recovery proof)
        arr_backup.assert_no_sqlite_sidecars(db_path, "stopped db before recovery boot 3")
        boot3_log = tmp_dir / "boot3.log"
        verify_restricted_boot_pass(
            binary=binary,
            cfg_path=cfg_path,
            port=port,
            env=env,
            cwd_dir=cwd_dir,
            log_path=boot3_log,
            home_dir=home_dir,
            active_children=active_children,
            auth_token=auth_token,
            absent_id=absent_id,
            absent_file_id=absent_file_id,
            restricted_id=restricted_id,
            restricted_file_id=restricted_file_id,
            base_unauth=base_unauth,
            base_list=base_list,
            base_absent=base_absent,
            route_templates=route_templates,
            secrets_and_canaries=secrets_and_canaries,
            stage_prefix="recovery_",
            linked=linked,
            padded=padded,
            expected_ord_bytes=len(ord_bytes),
            tools_client=tools_client,
            mcp_token=mcp_token,
            base_tools=base_tools,
        )
    finally:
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
        for tdir in reversed(temp_dirs):
            arr_backup.cleanup_tempdir(tdir)


def run_self_test():
    n1 = normalize_response(
        b'{"error":"catalog item \'id-a\' not found","updated_at":"2026-01-01T00:00:00Z"}',
        ("id-a",),
    )
    n2 = normalize_response(
        b'{"error":"catalog item \'id-b\' not found","updated_at":"2026-02-02T00:00:00Z"}',
        ("id-b",),
    )
    assert n1 == n2, f"expected identical normalized responses, got {n1} vs {n2}"

    try:
        assert_no_canary_leaks(b'{"items":[{"kind":"adult","id":"1"}]}', [])
    except AssertionError:
        pass
    else:
        raise AssertionError("expected restricted kind canary check to fail")

    try:
        assert_no_canary_leaks(
            json.dumps({"items": [{"kind": PADDED_RESTRICTED_KIND, "id": "1"}]}).encode("utf-8"),
            [],
        )
    except AssertionError:
        pass
    else:
        raise AssertionError("expected padded restricted kind canary check to fail")

    try:
        assert_no_canary_leaks(b'{"error":"canary-secret"}', ["canary-secret"])
    except AssertionError:
        pass
    else:
        raise AssertionError("expected secret leak check to fail")

    assert (
        validate_absent_id_probe_response(
            "GET",
            "/api/v1/library/{id}/nodes",
            200,
            b"[]",
            ("missing-item-0000",),
        )
        == "[]"
    )

    for bad_status, bad_body in (
        (404, b'{"error":"not found"}'),
        (200, b'[{"id":"canary-rst-node-9991"}]'),
        (200, b"{}"),
    ):
        try:
            validate_absent_id_probe_response(
                "GET",
                "/api/v1/library/{id}/nodes",
                bad_status,
                bad_body,
                ("canary-rst-item-9991",),
                stage="restricted_vs_absent_admin",
            )
        except AssertionError as exc:
            msg = str(exc)
            assert "stage=restricted_vs_absent_admin" in msg
            assert "route=GET /api/v1/library/{id}/nodes" in msg
            assert f"actual_status={bad_status}" in msg
            assert "canary-rst-node-9991" not in msg
            assert "canary-rst-item-9991" not in msg
        else:
            raise AssertionError("expected /api/v1/library/{id}/nodes contract check to fail")

    try:
        validate_absent_id_probe_response(
            "GET",
            "/api/v1/library/{id}/provenance",
            200,
            b"[]",
            ("missing-item-0000",),
        )
    except AssertionError as exc:
        msg = str(exc)
        assert "route=GET /api/v1/library/{id}/provenance" in msg
        assert "expected_status=non-2xx actual_status=200" in msg
    else:
        raise AssertionError("expected non-nodes ID probe 200 response to fail")

    # Calendar clock-only normalization (date & datetime, preserving window length and content)
    cal_a = normalize_response(
        b'{"window_start":"2026-12-13","window_end":"2026-12-20","items":[{"id":"ord-1"}]}',
        route_template=CALENDAR_ROUTE_TEMPLATE,
    )
    cal_b = normalize_response(
        b'{"window_start":"2026-12-14","window_end":"2026-12-21","items":[{"id":"ord-1"}]}',
        route_template=CALENDAR_ROUTE_TEMPLATE,
    )
    assert cal_a == cal_b, f"expected identical normalized calendar dates, got {cal_a} vs {cal_b}"

    cal_dt_a = normalize_response(
        b'{"window_start":"2026-12-13T23:59:59Z","window_end":"2026-12-20T23:59:59Z","items":[]}',
        route_template=CALENDAR_ROUTE_TEMPLATE,
    )
    cal_dt_b = normalize_response(
        b'{"window_start":"2026-12-14T00:00:02Z","window_end":"2026-12-21T00:00:02Z","items":[]}',
        route_template=CALENDAR_ROUTE_TEMPLATE,
    )
    assert cal_dt_a == cal_dt_b, "expected identical normalized calendar datetimes for equal window length"

    cal_diff_len = normalize_response(
        b'{"window_start":"2026-12-14","window_end":"2026-12-28","items":[{"id":"ord-1"}]}',
        route_template=CALENDAR_ROUTE_TEMPLATE,
    )
    assert cal_a != cal_diff_len, "expected differing calendar window lengths to remain distinct"

    cal_diff_item = normalize_response(
        b'{"window_start":"2026-12-14","window_end":"2026-12-21","items":[{"id":"ord-2"}]}',
        route_template=CALENDAR_ROUTE_TEMPLATE,
    )
    assert cal_a != cal_diff_item, "expected differing calendar semantic content to remain distinct"

    for bad_cal in (
        b'{"window_start":"2026-02-30","window_end":"2026-03-07","items":[]}',
        b'{"window_start":"not-a-date","window_end":"2026-12-20","items":[]}',
        b'{"window_start":"2026-12-20","window_end":"2026-12-13","items":[]}',
        b'{"window_start":"2026-12-13","items":[]}',
    ):
        try:
            normalize_response(bad_cal, route_template=CALENDAR_ROUTE_TEMPLATE)
        except AssertionError:
            pass
        else:
            raise AssertionError("expected invalid calendar window to fail validation")

    # Recent events clock-only normalization (validates real `at`, preserves order/count/details)
    ev_a = normalize_response(
        b'{"events":[{"type":"startup","state":"ok","module":"web","details":"ready","at":"2026-12-13T07:00:00Z"},{"type":"startup","state":"ok","module":"tv","details":"init","at":"2026-12-13T07:00:01Z"},{"type":"startup","state":"ok","module":"movies","details":"init","at":"2026-12-13T07:00:02Z"}]}',
        route_template=RECENT_EVENTS_ROUTE_TEMPLATE,
    )
    ev_b = normalize_response(
        b'{"events":[{"type":"startup","state":"ok","module":"web","details":"ready","at":"2026-12-13T07:05:00Z"},{"type":"startup","state":"ok","module":"tv","details":"init","at":"2026-12-13T07:05:01Z"},{"type":"startup","state":"ok","module":"movies","details":"init","at":"2026-12-13T07:05:02Z"}]}',
        route_template=RECENT_EVENTS_ROUTE_TEMPLATE,
    )
    assert ev_a == ev_b, f"expected identical normalized recent events, got {ev_a} vs {ev_b}"

    ev_list_a = normalize_response(
        b'[{"type":"startup","state":"ok","module":"web","details":"ready","at":"2026-12-13T07:00:00Z"}]',
        route_template=RECENT_EVENTS_ROUTE_TEMPLATE,
    )
    ev_list_b = normalize_response(
        b'[{"type":"startup","state":"ok","module":"web","details":"ready","at":"2026-12-13T07:05:00Z"}]',
        route_template=RECENT_EVENTS_ROUTE_TEMPLATE,
    )
    assert ev_list_a == ev_list_b, "expected identical normalized list-root recent events"

    ev_diff_details = normalize_response(
        b'{"events":[{"type":"startup","state":"ok","module":"web","details":"changed","at":"2026-12-13T07:05:00Z"},{"type":"startup","state":"ok","module":"tv","details":"init","at":"2026-12-13T07:05:01Z"},{"type":"startup","state":"ok","module":"movies","details":"init","at":"2026-12-13T07:05:02Z"}]}',
        route_template=RECENT_EVENTS_ROUTE_TEMPLATE,
    )
    assert ev_a != ev_diff_details, "expected differing event details to remain distinct"

    ev_diff_count = normalize_response(
        b'{"events":[{"type":"startup","state":"ok","module":"web","details":"ready","at":"2026-12-13T07:05:00Z"}]}',
        route_template=RECENT_EVENTS_ROUTE_TEMPLATE,
    )
    assert ev_a != ev_diff_count, "expected differing event count to remain distinct"

    for bad_ev in (
        b'{"events":[{"type":"startup","at":"not-a-timestamp"}]}',
        b'{"events":[{"type":"startup","state":"ok"}]}',
    ):
        try:
            normalize_response(bad_ev, route_template=RECENT_EVENTS_ROUTE_TEMPLATE)
        except AssertionError:
            pass
        else:
            raise AssertionError("expected invalid recent events payload to fail validation")

    # Other endpoints must not strip `window_start` or `at`
    other_a = normalize_response(b'{"window_start":"2026-12-13","at":"2026-12-13T07:00:00Z"}')
    other_b = normalize_response(b'{"window_start":"2026-12-14","at":"2026-12-13T07:05:00Z"}')
    assert other_a != other_b, "expected non-exempt endpoints to keep window_start and at"

    # Bounded failure diagnostics must report route templates and field names without values
    try:
        assert_phase_maps_equal(
            "baseline_vs_restricted_admin_list",
            {("GET", "/api/v1/tv/missing-item-0000"): (200, '{"items":[{"title":"secret-canary"}]}')},
            {("GET", "/api/v1/tv/missing-item-0000"): (200, '{"items":[{"title":"leaked-canary"}]}')},
            {("GET", "/api/v1/tv/missing-item-0000"): "GET /api/v1/tv/{id}"},
        )
    except AssertionError as exc:
        msg = str(exc)
        assert "stage=baseline_vs_restricted_admin_list" in msg
        assert "GET /api/v1/tv/{id}" in msg
        assert "fields=[items[].title]" in msg
        assert "secret-canary" not in msg
        assert "leaked-canary" not in msg
    else:
        raise AssertionError("expected phase map mismatch to raise AssertionError")

    # Activity history & blocklist deterministic surfaces must be in the matrix
    matrix_routes = {(m, p) for m, p, _ in list_and_meta_endpoints()}
    assert ("GET", "/api/v1/activity/history") in matrix_routes
    assert ("GET", "/api/v1/activity/blocklist") in matrix_routes
    assert ("GET", "/api/v1/issues") not in matrix_routes

    # --linked, --padded, and --tools options, route matrix, isolated config gates, and inert SQL seeding
    assert parse_args(["--self-test"]).linked is False
    assert parse_args(["--self-test"]).padded is False
    assert parse_args(["--self-test"]).tools is False
    assert parse_args(["--binary", "/bin/true", "--linked"]).linked is True
    assert parse_args(["--binary", "/bin/true", "--tools"]).tools is True
    padded_only_args = parse_args(["--binary", "/bin/true", "--padded"])
    assert padded_only_args.padded is True
    assert padded_only_args.linked is False
    linked_padded_args = parse_args(["--binary", "/bin/true", "--linked", "--padded"])
    assert linked_padded_args.linked is True
    assert linked_padded_args.padded is True
    linked_routes = {(m, p) for m, p, _ in list_and_meta_endpoints(linked=True)}
    for route in (
        ("GET", "/api/v1/issues"),
        ("GET", "/api/v1/postprocess/jobs?status=succeeded"),
        ("GET", "/api/v1/collections/overlays/status"),
        ("GET", "/api/v1/hygiene/history"),
    ):
        assert route in linked_routes, f"missing linked route {route}"
    assert ("GET", "/api/v1/postprocess/jobs") not in linked_routes
    assert ("GET", "/cleanuperr/history") not in linked_routes

    # Unfiltered postprocess jobs validation: must allow only ord-job-0002 + planned kometa_collection_sync
    validate_unfiltered_postprocess_jobs(
        json.dumps(
            {
                "count": 2,
                "jobs": [
                    {
                        "id": "ord-job-0002",
                        "job_kind": "kometa_overlay_render",
                        "status": "succeeded",
                    },
                    {
                        "id": "boot-sync-0001",
                        "job_kind": "kometa_collection_sync",
                        "status": "planned",
                    },
                ],
            }
        ).encode("utf-8")
    )
    validate_unfiltered_postprocess_jobs(
        json.dumps(
            {
                "count": 1,
                "jobs": [
                    {
                        "id": "ord-job-0002",
                        "job_kind": "kometa_overlay_render",
                        "status": "succeeded",
                    }
                ],
            }
        ).encode("utf-8")
    )
    for bad_jobs_payload in (
        {
            "count": 1,
            "jobs": [
                {
                    "id": "ord-job-0002",
                    "job_kind": "kometa_overlay_render",
                    "status": "succeeded",
                },
                {
                    "id": "boot-sync-0001",
                    "job_kind": "kometa_collection_sync",
                    "status": "planned",
                },
            ],
        },
        {
            "count": 1,
            "jobs": [
                {
                    "id": "boot-sync-0001",
                    "job_kind": "kometa_collection_sync",
                    "status": "planned",
                }
            ],
        },
        {
            "count": 2,
            "jobs": [
                {
                    "id": "ord-job-0002",
                    "job_kind": "kometa_overlay_render",
                    "status": "succeeded",
                },
                {
                    "id": "canary-rst-job-9991",
                    "job_kind": "kometa_overlay_render",
                    "status": "succeeded",
                },
            ],
        },
        {
            "count": 2,
            "jobs": [
                {
                    "id": "ord-job-0002",
                    "job_kind": "kometa_overlay_render",
                    "status": "succeeded",
                },
                {
                    "id": "boot-sync-0001",
                    "job_kind": "kometa_collection_sync",
                    "status": "succeeded",
                },
            ],
        },
    ):
        try:
            validate_unfiltered_postprocess_jobs(json.dumps(bad_jobs_payload).encode("utf-8"))
        except AssertionError:
            pass
        else:
            raise AssertionError("expected invalid unfiltered postprocess jobs payload to fail")

    with tempfile.TemporaryDirectory(prefix="monarr-p13a-linked-selftest-") as linked_tmp:
        lt = Path(linked_tmp)
        cfg_default = write_isolated_config(
            lt, 8787, "tok", lt / "d.db", lt, lt / "tv", lt / "mv", lt / "dl", lt / "st"
        ).read_text(encoding="utf-8")
        assert "guardian=false\n" in cfg_default
        assert "collections=false\n" in cfg_default
        assert "requests=false\n" in cfg_default

        cfg_linked = write_isolated_config(
            lt,
            8787,
            "tok",
            lt / "d.db",
            lt,
            lt / "tv",
            lt / "mv",
            lt / "dl",
            lt / "st",
            linked=True,
        ).read_text(encoding="utf-8")
        assert "guardian=true\n" in cfg_linked
        assert "collections=true\n" in cfg_linked
        assert "requests=true\n" in cfg_linked
        assert "auto_prune=false\n" in cfg_linked
        assert "automation_enabled=false\n" in cfg_linked
        assert "apply_overlays=false\n" in cfg_linked
        assert "search_on_approve=false\n" in cfg_linked
        assert "max_heavy_subprocesses=0\n" in cfg_linked

        test_db = lt / "test.db"
        ord_f = lt / "ord.mkv"
        rst_f = lt / "rst.mkv"
        rst_f_padded = lt / "rst-padded.mkv"
        ord_f.write_bytes(b"o")
        rst_f.write_bytes(b"rrr")
        rst_f_padded.write_bytes(b"rp")
        conn = sqlite3.connect(str(test_db))
        conn.executescript(
            """
            CREATE TABLE catalog_items (id TEXT PRIMARY KEY, kind TEXT, title TEXT, year INTEGER, external_id TEXT, monitored INTEGER, quality_profile TEXT, root_path TEXT, status TEXT, metadata_json TEXT, created_at TEXT, updated_at TEXT);
            CREATE TABLE catalog_nodes (id TEXT PRIMARY KEY, catalog_item_id TEXT, parent_node_id TEXT, node_kind TEXT, index_number INTEGER, secondary_index INTEGER, title TEXT, monitored INTEGER, air_or_release_at TEXT, status TEXT, cutoff_met INTEGER, domain_meta_json TEXT, created_at TEXT, updated_at TEXT);
            CREATE TABLE media_files (id TEXT PRIMARY KEY, catalog_item_id TEXT, path TEXT, size_bytes INTEGER, dev INTEGER, ino INTEGER, quality_label TEXT, score INTEGER, source_info_hash TEXT, imported_at TEXT);
            CREATE TABLE inode_index (path TEXT PRIMARY KEY, dev INTEGER NOT NULL, ino INTEGER NOT NULL, nlink INTEGER NOT NULL, size_bytes INTEGER NOT NULL, partial_hash TEXT, source_transfer_hash TEXT, modified_at TEXT NOT NULL);
            CREATE TABLE catalog_artwork (catalog_item_id TEXT, kind TEXT, season_number INTEGER, source TEXT, source_ref TEXT, cache_key TEXT, pinned INTEGER, width INTEGER, height INTEGER, etag TEXT, updated_at TEXT);
            CREATE TABLE media_issues (id TEXT PRIMARY KEY, catalog_item_id TEXT, kind TEXT, title TEXT, tmdb_id INTEGER, season_number INTEGER, episode_number INTEGER, issue_type TEXT, status TEXT, message TEXT, reported_by_user_id TEXT, reported_by_name TEXT, resolved_by_user_id TEXT, resolution_note TEXT, created_at TEXT, updated_at TEXT, resolved_at TEXT);
            CREATE TABLE postprocess_jobs (id TEXT PRIMARY KEY, module_id TEXT, catalog_item_id TEXT, media_file_id TEXT, job_kind TEXT, status TEXT, priority INTEGER, attempts INTEGER, max_attempts INTEGER, next_run_at TEXT, started_at TEXT, finished_at TEXT, lease_owner TEXT, lease_expires_at TEXT, last_error TEXT, inode_lock_checked INTEGER, dry_run INTEGER, detail_json TEXT, result_json TEXT, created_at TEXT, updated_at TEXT);
            CREATE TABLE kometa_overlay_state (plex_item_rating_key TEXT PRIMARY KEY, plex_section_key TEXT, catalog_item_id TEXT, original_rel_path TEXT, original_sha256 TEXT, original_plex_thumb_path TEXT, applied_hash TEXT, applied_badges_json TEXT, applied_plex_thumb_path TEXT, applied_at TEXT, last_error TEXT, updated_at TEXT);
            """
        )
        conn.close()
        seed_ordinary_rows(test_db, lt / "tv", lt / "mv", ord_f, b"o", linked=True)
        seed_restricted_row(
            test_db,
            lt / "rst",
            rst_f,
            b"rrr",
            "canary-rst-item-9991",
            "canary-ext-9991",
            "canary-rst-node-9991",
            "canary-rst-file-9991",
            linked=True,
        )
        seed_restricted_row(
            test_db,
            lt / "rst-padded",
            rst_f_padded,
            b"rp",
            "canary-rst-item-9992",
            "canary-ext-9992",
            "canary-rst-node-9992",
            "canary-rst-file-9992",
            linked=False,
            restricted_kind=PADDED_RESTRICTED_KIND,
        )
        conn = sqlite3.connect(str(test_db))
        try:
            ord_inode = conn.execute(
                "SELECT dev, ino, size_bytes FROM inode_index WHERE path=?",
                (str(ord_f),),
            ).fetchone()
            rst_inode = conn.execute(
                "SELECT dev, ino, size_bytes FROM inode_index WHERE path=?",
                (str(rst_f),),
            ).fetchone()
            rst_mf = conn.execute(
                "SELECT dev, ino, size_bytes FROM media_files WHERE id='canary-rst-file-9991'"
            ).fetchone()
            assert ord_inode is not None and ord_inode[2] == 1
            assert rst_inode is not None and rst_inode == rst_mf
            assert rst_inode[0] != ord_inode[0]
            assert rst_inode[1] != ord_inode[1]
            assert rst_inode[2] != ord_inode[2]
            assert conn.execute(
                "SELECT kind FROM catalog_items WHERE id='canary-rst-item-9992'"
            ).fetchone() == (PADDED_RESTRICTED_KIND,)
            assert conn.execute(
                "SELECT id, status, resolution_note FROM media_issues WHERE catalog_item_id='canary-rst-item-9991'"
            ).fetchone() == ("canary-rst-issue-9991", "resolved", "archived")
            assert conn.execute(
                "SELECT id, status, dry_run FROM postprocess_jobs WHERE catalog_item_id='canary-rst-item-9991'"
            ).fetchone() == ("canary-rst-job-9991", "succeeded", 1)
            assert conn.execute(
                "SELECT plex_item_rating_key, applied_hash, last_error FROM kometa_overlay_state WHERE catalog_item_id='canary-rst-item-9991'"
            ).fetchone() == ("canary-rst-plex-9991", None, "archived")
        finally:
            conn.close()

    # Pre-existing inode_index rows (e.g. from startup scan): matching identity succeeds without overwrite,
    # conflicting dev/ino/size_bytes is refused.
    with tempfile.TemporaryDirectory(prefix="monarr-p13a-inode-selftest-") as inode_tmp:
        it = Path(inode_tmp)
        inode_db = it / "inode.db"
        ord_pre = it / "ord-pre.mkv"
        rst_pre = it / "rst-pre.mkv"
        ord_pre.write_bytes(b"ord-bytes")
        rst_pre.write_bytes(b"rst-bytes")
        ord_st = ord_pre.stat()
        rst_st = rst_pre.stat()

        conn = sqlite3.connect(str(inode_db))
        conn.executescript(
            """
            CREATE TABLE catalog_items (id TEXT PRIMARY KEY, kind TEXT, title TEXT, year INTEGER, external_id TEXT, monitored INTEGER, quality_profile TEXT, root_path TEXT, status TEXT, metadata_json TEXT, created_at TEXT, updated_at TEXT);
            CREATE TABLE catalog_nodes (id TEXT PRIMARY KEY, catalog_item_id TEXT, parent_node_id TEXT, node_kind TEXT, index_number INTEGER, secondary_index INTEGER, title TEXT, monitored INTEGER, air_or_release_at TEXT, status TEXT, cutoff_met INTEGER, domain_meta_json TEXT, created_at TEXT, updated_at TEXT);
            CREATE TABLE media_files (id TEXT PRIMARY KEY, catalog_item_id TEXT, path TEXT, size_bytes INTEGER, dev INTEGER, ino INTEGER, quality_label TEXT, score INTEGER, source_info_hash TEXT, imported_at TEXT);
            CREATE TABLE inode_index (path TEXT PRIMARY KEY, dev INTEGER NOT NULL, ino INTEGER NOT NULL, nlink INTEGER NOT NULL, size_bytes INTEGER NOT NULL, partial_hash TEXT, source_transfer_hash TEXT, modified_at TEXT NOT NULL);
            CREATE TABLE catalog_artwork (catalog_item_id TEXT, kind TEXT, season_number INTEGER, source TEXT, source_ref TEXT, cache_key TEXT, pinned INTEGER, width INTEGER, height INTEGER, etag TEXT, updated_at TEXT);
            """
        )
        with conn:
            conn.execute(
                """INSERT INTO inode_index
                   (path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?)""",
                (
                    str(ord_pre),
                    ord_st.st_dev,
                    ord_st.st_ino,
                    2,
                    len(b"ord-bytes"),
                    "abc",
                    None,
                    "2026-02-02T00:00:00Z",
                ),
            )
            conn.execute(
                """INSERT INTO inode_index
                   (path, dev, ino, nlink, size_bytes, partial_hash, source_transfer_hash, modified_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?)""",
                (
                    str(rst_pre),
                    rst_st.st_dev + 1,
                    rst_st.st_ino,
                    1,
                    len(b"rst-bytes"),
                    "def",
                    None,
                    "2026-02-02T00:00:00Z",
                ),
            )
        conn.close()

        seed_ordinary_rows(inode_db, it / "tv", it / "mv", ord_pre, b"ord-bytes", linked=False)
        seed_restricted_row(
            inode_db,
            it / "rst",
            rst_pre,
            b"rst-bytes",
            "canary-rst-item-9993",
            "canary-ext-9993",
            "canary-rst-node-9993",
            "canary-rst-file-9993",
            linked=False,
        )

        conn = sqlite3.connect(str(inode_db))
        try:
            assert conn.execute(
                "SELECT dev, ino, nlink, size_bytes, partial_hash, modified_at FROM inode_index WHERE path=?",
                (str(ord_pre),),
            ).fetchone() == (
                ord_st.st_dev,
                ord_st.st_ino,
                2,
                len(b"ord-bytes"),
                "abc",
                "2026-02-02T00:00:00Z",
            )
            assert conn.execute(
                "SELECT dev, ino, nlink, size_bytes, partial_hash, modified_at FROM inode_index WHERE path=?",
                (str(rst_pre),),
            ).fetchone() == (
                rst_st.st_dev + 1,
                rst_st.st_ino,
                1,
                len(b"rst-bytes"),
                "def",
                "2026-02-02T00:00:00Z",
            )
            for bad_dev, bad_ino, bad_size in (
                (ord_st.st_dev + 99, ord_st.st_ino, len(b"ord-bytes")),
                (ord_st.st_dev, ord_st.st_ino + 99, len(b"ord-bytes")),
                (ord_st.st_dev, ord_st.st_ino, len(b"ord-bytes") + 1),
            ):
                try:
                    with conn:
                        ensure_inode_index_row(
                            conn,
                            path=str(ord_pre),
                            dev=bad_dev,
                            ino=bad_ino,
                            size_bytes=bad_size,
                            modified_at="2026-01-01T00:00:00Z",
                        )
                except AssertionError as exc:
                    assert "inode_index conflict" in str(exc)
                else:
                    raise AssertionError("expected conflicting inode_index identity to fail")
            assert conn.execute(
                "SELECT dev, ino, size_bytes FROM inode_index WHERE path=?",
                (str(ord_pre),),
            ).fetchone() == (ord_st.st_dev, ord_st.st_ino, len(b"ord-bytes"))
        finally:
            conn.close()

    # Strict log scan must pass on clean logs and fail on any canary leak
    with tempfile.TemporaryDirectory(prefix="monarr-p13a-selftest-") as log_tmp:
        clean_log = Path(log_tmp) / "clean.log"
        clean_log.write_bytes(b"WARN startup complete\n")
        check_log_clean(clean_log, ["canary-rst-item-9991"])

        dirty_log = Path(log_tmp) / "dirty.log"
        dirty_log.write_bytes(b"ERROR failed item canary-rst-item-9991\n")
        try:
            check_log_clean(dirty_log, ["canary-rst-item-9991"])
        except AssertionError:
            pass
        else:
            raise AssertionError("expected strict log scan to fail on canary leak")

    # --tools observation normalization, count parity, and canary leak checks
    tools_base = normalize_tools_observation(
        {
            "library_list": {"total": 2, "items": [{"id": "ord-mv-0002"}]},
            "get_item": {"error": "item missing-item-0000 not found", "updated_at": "2026-01-01T00:00:00Z"},
        },
        ("missing-item-0000", "missing-file-0000"),
        secrets_and_canaries=("mcp-secret-tok", "canary-rst-item-9991"),
    )
    tools_hidden = normalize_tools_observation(
        {
            "library_list": {"total": 2, "items": [{"id": "ord-mv-0002"}]},
            "get_item": {"error": "item other-absent-id not found", "updated_at": "2026-02-02T00:00:00Z"},
        },
        ("other-absent-id", "other-absent-file-id"),
        secrets_and_canaries=("mcp-secret-tok", "canary-rst-item-9991"),
    )
    assert_phase_maps_equal(
        "absent_vs_restricted_tools_id_parity",
        tools_base,
        tools_hidden,
        build_tools_route_templates(tools_base, tools_hidden),
    )

    tools_count_diff = normalize_tools_observation(
        {
            "library_list": {"total": 3, "items": [{"id": "ord-mv-0002"}]},
            "get_item": {"error": "item missing-item-0000 not found"},
        },
        ("missing-item-0000", "missing-file-0000"),
    )
    try:
        assert_phase_maps_equal(
            "baseline_vs_restricted_tools",
            tools_base,
            tools_count_diff,
            build_tools_route_templates(tools_base, tools_count_diff),
        )
    except AssertionError as exc:
        msg = str(exc)
        assert "stage=baseline_vs_restricted_tools" in msg
        assert "MCP library_list" in msg
        assert "fields=[total]" in msg
    else:
        raise AssertionError("expected tools count mismatch to fail parity check")

    for bad_tools_obs in (
        {},
        {"library_list": {"total": 1, "leaked": "mcp-secret-tok"}},
        {"library_list": {"items": [{"kind": "adult"}]}},
    ):
        try:
            normalize_tools_observation(
                bad_tools_obs,
                secrets_and_canaries=("mcp-secret-tok",),
            )
        except AssertionError:
            pass
        else:
            raise AssertionError("expected invalid or leaking tools observation to fail")

    # inode_stats / indexed_inodes must NOT be stripped as volatile, while genuine timestamps are
    st_a = normalize_response(
        b'{"indexed_inodes":1,"inode_stats":{"total_files":1,"unique_inodes":1,"total_bytes":21},"uptime_secs":5,"updated_at":"2026-01-01T00:00:00Z"}'
    )
    st_b = normalize_response(
        b'{"indexed_inodes":1,"inode_stats":{"total_files":1,"unique_inodes":1,"total_bytes":21},"uptime_secs":99,"updated_at":"2026-02-02T00:00:00Z"}'
    )
    assert st_a == st_b, "expected identical inode counts/bytes across uptime/timestamp changes"
    st_c = normalize_response(
        b'{"indexed_inodes":2,"inode_stats":{"total_files":2,"unique_inodes":2,"total_bytes":44},"uptime_secs":99,"updated_at":"2026-02-02T00:00:00Z"}'
    )
    assert st_a != st_c, "expected differing inode_stats / indexed_inodes to remain visible"

    # /api/v1/storage/stats encodes `stats` matching /api/v1/status `inode_stats`
    expected_inodes = {
        "total_files": 1,
        "unique_inodes": 1,
        "total_bytes": 21,
        "unique_bytes": 21,
    }
    validate_storage_stats_parity(
        {
            "stats": dict(expected_inodes),
            "media_roots": [],
            "download_roots": [],
            "effective_roots": [],
        },
        expected_inodes,
    )
    for bad_storage_obj in (
        {"inode_stats": dict(expected_inodes)},
        {"stats": {**expected_inodes, "total_files": 2}},
        {"stats": {**expected_inodes, "extra": 0}},
        {"stats": None},
    ):
        try:
            validate_storage_stats_parity(bad_storage_obj, expected_inodes)
        except AssertionError:
            pass
        else:
            raise AssertionError("expected mismatched /api/v1/storage/stats payload to fail")

    print("PASS self_test", flush=True)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    os.umask(0o077)
    if args.self_test:
        run_self_test()
        return 0
    binary = arr_backup.validate_environment(args.binary)
    verify_restricted_visibility(binary, linked=args.linked, padded=args.padded, tools=args.tools)
    print("PASS restricted_catalog_denial", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = arr_backup.redacted_excepthook
    raise SystemExit(main())
