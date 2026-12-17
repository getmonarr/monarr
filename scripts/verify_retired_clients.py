#!/usr/bin/env python3
"""Offline P06-A/P07 retired-client cutover black-box verification driver.

Stdlib-only local verification for Monarr Usenet native-only cutover and
retired Sonarr/Radarr live-sync removal:
  1. Enabled legacy [[usenet.queues]] (SABnzbd / NZBGet) -> redacted early config rejection.
  2. Retired usenet.default_instance -> redacted early config rejection.
  3. Disabled legacy [[usenet.queues]] with native [usenet] -> clean boot, zero traffic
     to disabled queue, healthy native-only routing, single Prowlarr downloadclient
     MonarrUsenet, no legacy owner selectable, and runtime patch rejection.
  4. Enabled legacy Sonarr/Radarr [[arr_sync]] -> either explicit rejection or clean
     start with zero HTTP traffic on discovery, library/indexer sync, and restart.

Usage:
    python3 scripts/verify_retired_clients.py --binary /absolute/path/to/monarr
    python3 scripts/verify_retired_clients.py --self-test
"""

import argparse
import base64
import hashlib
import json
import os
import secrets
import socket
import socketserver
import sqlite3
import subprocess as sp
import sys
import tempfile
import threading
import time
from contextlib import ExitStack
from pathlib import Path
from urllib.parse import quote
from xml.sax.saxutils import escape

sys.path.insert(0, str(Path(__file__).resolve().parent))
from first_library_news import _yenc
import verify_arr_backup as vb


RETIRED_CLIENT_NAMES = frozenset({"sabnzbd", "nzbget"})
RETIRED_OUTGOING_TARGETS = frozenset({"sonarr", "radarr", "sabnzbd", "nzbget"})
DUMMY_TRANSFER_HASH = "0" * 40


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Verify Monarr retired-client cutover and native-only Usenet routing."
    )
    parser.add_argument(
        "--binary",
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline unit checks without booting monarr.",
    )
    args = parser.parse_args(argv)
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    return args


class LoopbackTrafficSink:
    """Ephemeral 127.0.0.1 TCP listener that records any connection attempt."""

    def __init__(self):
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._sock.bind((vb.HOST, 0))
        self._sock.listen(16)
        self._sock.settimeout(0.1)
        self.port = self._sock.getsockname()[1]
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self._connections = []
        self._thread = threading.Thread(target=self._serve, daemon=True)

    @property
    def url(self):
        return f"http://{vb.HOST}:{self.port}"

    def __enter__(self):
        self._thread.start()
        return self

    def __exit__(self, exc_type, exc, tb):
        self._stop.set()
        try:
            self._sock.close()
        except OSError:
            pass
        self._thread.join(timeout=2.0)

    def _serve(self):
        while not self._stop.is_set():
            try:
                conn, addr = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            try:
                with self._lock:
                    self._connections.append((addr[0], addr[1]))
            finally:
                try:
                    conn.close()
                except OSError:
                    pass

    def connection_count(self):
        with self._lock:
            return len(self._connections)

    def assert_zero_traffic(self, context):
        count = self.connection_count()
        assert count == 0, f"expected 0 connections to synthetic sink ({context}), got {count}"


def toml_escape(value):
    return (
        str(value)
        .replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\n", "\\n")
        .replace("\r", "\\r")
        .replace("\t", "\\t")
    )


def write_retired_clients_config(
    profile_root,
    port,
    auth_token,
    sonarr_key,
    radarr_key,
    db_path,
    *,
    usenet_enabled=True,
    indexers_enabled=True,
    default_instance=None,
    usenet_queues=(),
    arr_sync=(),
):
    data_dir = profile_root / "data"
    tv_root = profile_root / "tv"
    movie_root = profile_root / "movies"
    dl_root = profile_root / "downloads"
    usenet_dl_dir = dl_root / "usenet"
    staging_dir = profile_root / "staging"
    for folder in (data_dir, tv_root, movie_root, dl_root, usenet_dl_dir, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    lines = [
        "[general]",
        f'data_dir="{toml_escape(data_dir)}"',
        f'db_path="{toml_escape(db_path)}"',
        "shutdown_timeout_secs=5",
        'log_level="info"',
        "lock_runtime_mutations=false",
        "",
        "[modules]",
        f"indexers={str(bool(indexers_enabled)).lower()}",
        "bt_external=false",
        f"usenet={str(bool(usenet_enabled)).lower()}",
        "media_tv=true",
        "media_movies=true",
        "media_subtitles=false",
        "media_feeds=false",
        "crossseed=false",
        "guardian=false",
        "racer=false",
        "transcode=false",
        "integrity=false",
        "collections=false",
        "policy_sync=false",
        "requests=false",
        "retention=false",
        "notifications=false",
        "live_tv=false",
        "horizon=false",
        "mediaserver=false",
        "plex=false",
        "web=true",
        "mcp=false",
        "",
        "[globe]",
        "auto_detect_wan_home=false",
        "",
        "[web]",
        f'bind_addr="{vb.HOST}:{port}"',
        f'auth_token="{toml_escape(auth_token)}"',
        "auth_bypass_local_lan=false",
        "enable_ui=false",
        "enable_mcp_http=false",
        "enable_sonarr_compat=true",
        "enable_radarr_compat=true",
        f'sonarr_compat_api_key="{toml_escape(sonarr_key)}"',
        f'radarr_compat_api_key="{toml_escape(radarr_key)}"',
        "enable_requests_portal=false",
        "enable_seerr_compat=false",
        "assistant_auto_triage=false",
        "assistant_native_incidents=false",
        "",
        "[storage]",
        f'download_roots=["{toml_escape(dl_root)}"]',
        f'media_roots=["{toml_escape(tv_root)}","{toml_escape(movie_root)}"]',
        f'staging_dir="{toml_escape(staging_dir)}"',
        "",
        "[media]",
        f'tv_root="{toml_escape(tv_root)}"',
        f'movie_root="{toml_escape(movie_root)}"',
        "auto_import_on_complete=false",
        "tv_automation_enabled=false",
        "movie_automation_enabled=false",
        "",
        "[usenet]",
        f'download_dir="{toml_escape(usenet_dl_dir)}"',
    ]
    if default_instance is not None:
        lines.append(f'default_instance="{toml_escape(default_instance)}"')

    for queue in usenet_queues:
        lines.extend(
            [
                "",
                "[[usenet.queues]]",
                f'id="{toml_escape(queue["id"])}"',
                f'enabled={str(bool(queue["enabled"])).lower()}',
                f'driver="{toml_escape(queue["driver"])}"',
                f'url="{toml_escape(queue["url"])}"',
            ]
        )
        if queue.get("api_key") is not None:
            lines.append(f'api_key="{toml_escape(queue["api_key"])}"')
        if queue.get("password") is not None:
            lines.append(f'password="{toml_escape(queue["password"])}"')

    for src in arr_sync:
        lines.extend(
            [
                "",
                "[[arr_sync]]",
                f'id="{toml_escape(src["id"])}"',
                f'name="{toml_escape(src["name"])}"',
                f'kind="{toml_escape(src["kind"])}"',
                f'url="{toml_escape(src["url"])}"',
                f'api_key="{toml_escape(src["api_key"])}"',
                f'enabled={str(bool(src.get("enabled", True))).lower()}',
                f'sync_indexers={str(bool(src.get("sync_indexers", True))).lower()}',
                f'sync_library={str(bool(src.get("sync_library", True))).lower()}',
            ]
        )

    config_path = profile_root / "monarr.toml"
    config_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    os.chmod(config_path, 0o600)
    return config_path


def assert_safe_actionable_refusal(
    returncode,
    raw_output,
    context,
    secrets_and_paths,
    required_tokens,
):
    assert returncode is not None and 0 < returncode < 128, (
        f"expected clean non-crash refusal exit code (1..127) for {context}, got {returncode}"
    )
    vb.assert_no_leaks(raw_output, secrets_and_paths)
    text = raw_output.decode("utf-8", errors="replace")
    lowered = text.lower()
    assert "panicked at" not in lowered and "sigsegv" not in lowered and "sigabrt" not in lowered, (
        f"process crashed/panicked instead of refusing cleanly ({context})"
    )
    for token_group in required_tokens:
        if isinstance(token_group, str):
            assert token_group.lower() in lowered, (
                f"expected actionable '{token_group}' guidance in {context} output"
            )
        else:
            assert any(tok.lower() in lowered for tok in token_group), (
                f"expected one of {token_group} in {context} output"
            )


def run_cli_expect_rejected(
    binary,
    config_path,
    subcommand,
    env,
    cwd,
    secrets_and_paths,
    required_tokens=("offline migration", "[[usenet.servers]]"),
):
    res = sp.run(
        [binary, "-c", str(config_path), subcommand],
        env=env,
        cwd=str(cwd),
        stdin=sp.DEVNULL,
        stdout=sp.PIPE,
        stderr=sp.STDOUT,
        timeout=15,
    )
    assert_safe_actionable_refusal(
        res.returncode,
        res.stdout,
        f"'{subcommand}' on retired config",
        secrets_and_paths,
        required_tokens,
    )


def boot_monarr_logged(binary, config_path, port, env, cwd, log_path, active_children):
    log_fh = open(log_path, "ab")
    try:
        os.chmod(log_path, 0o600)
        proc = sp.Popen(
            [binary, "-c", str(config_path), "serve"],
            env=env,
            cwd=str(cwd),
            stdin=sp.DEVNULL,
            stdout=log_fh,
            stderr=sp.STDOUT,
        )
    finally:
        log_fh.close()
    active_children.append(proc)

    def live():
        if proc.poll() is not None:
            raise RuntimeError(f"monarr exited prematurely with status {proc.returncode}")
        status, _, _ = vb.raw_http(port, "GET", "/livez")
        return status == 200

    vb.wait_for(live, timeout=20.0)
    return proc


def request_json(
    port,
    method,
    path,
    headers,
    secrets_and_paths,
    payload=None,
    expected=(200,),
):
    upper_method = method.upper()
    req_headers = dict(headers or {})
    body = None
    if payload is not None:
        req_headers["Content-Type"] = "application/json"
        body = json.dumps(payload).encode("utf-8")

    status, data, resp_headers = vb.raw_http(
        port, upper_method, path, body=body, headers=req_headers
    )
    vb.assert_no_leaks(data, secrets_and_paths)

    if status == 429 and 429 not in expected:
        retry_after = resp_headers.get("retry-after") if resp_headers else None
        detail = f"; retry-after={retry_after}" if retry_after is not None else ""
        raise AssertionError(
            f"{upper_method} {path} returned HTTP 429 (rate limited{detail}), expected {expected}"
        )

    assert status in expected, (
        f"{upper_method} {path} returned HTTP {status}, expected {expected}"
    )
    return json.loads(data.decode("utf-8")), data


def bearer_json(port, method, path, auth_token, secrets_and_paths, payload=None, expected=(200,)):
    return request_json(
        port,
        method,
        path,
        {"Authorization": f"Bearer {auth_token}"},
        secrets_and_paths,
        payload=payload,
        expected=expected,
    )


def api_json(port, method, path, api_key, secrets_and_paths, payload=None, expected=(200,)):
    return request_json(
        port,
        method,
        path,
        {"X-Api-Key": api_key},
        secrets_and_paths,
        payload=payload,
        expected=expected,
    )


def validate_routing_native_only(routing):
    assert isinstance(routing, dict), "routing response must be a JSON object"
    registered = routing.get("registered_backends")
    assert isinstance(registered, list), "registered_backends must be a list"
    lowered = [str(x).lower() for x in registered]
    assert "usenet" in lowered, f"expected 'usenet' in registered_backends, got {registered}"
    for legacy in RETIRED_CLIENT_NAMES:
        assert legacy not in lowered, f"legacy backend '{legacy}' must not be registered"
    clients = routing.get("clients", [])
    assert isinstance(clients, list), "clients must be a list"
    for entry in clients:
        backend = str(entry.get("backend", "")).lower()
        assert backend not in RETIRED_CLIENT_NAMES, f"retired client in routing: {entry}"


def validate_prowlarr_single_usenet_client(clients):
    assert isinstance(clients, list), "prowlarr downloadclient response must be a list"
    assert len(clients) == 1, f"expected exactly 1 downloadclient (MonarrUsenet), got {len(clients)}"
    client = clients[0]
    assert client.get("implementation") == "MonarrUsenet", (
        f"expected implementation MonarrUsenet, got {client.get('implementation')}"
    )
    assert client.get("protocol") == "usenet", f"expected protocol usenet, got {client.get('protocol')}"
    assert client.get("name") == "usenet", f"expected name usenet, got {client.get('name')}"
    assert client.get("monarrInstanceId") == "usenet", (
        f"expected monarrInstanceId usenet, got {client.get('monarrInstanceId')}"
    )
    assert client.get("enable") is True, "MonarrUsenet downloadclient must be enabled"
    assert isinstance(client.get("id"), int) and client["id"] > 0, (
        f"expected positive integer id, got {client.get('id')}"
    )
    return client


def validate_default_discovery_excludes_retired(discovery):
    assert isinstance(discovery, dict), "discovery response must be a JSON object"
    apps = discovery.get("apps")
    assert isinstance(apps, list), f"discovery response must contain 'apps' list, got {discovery}"
    seen_ids = set()
    for entry in apps:
        assert isinstance(entry, dict), f"discovery app entry must be an object, got {entry}"
        for field in ("id", "name", "kind"):
            val = entry.get(field)
            if val is not None:
                norm = str(val).strip().lower()
                assert norm not in RETIRED_OUTGOING_TARGETS, (
                    f"default discovery must not contain retired target '{norm}' in {entry}"
                )
        entry_id = str(entry.get("id", "")).strip().lower()
        if entry_id:
            seen_ids.add(entry_id)
    assert "qbittorrent" in seen_ids, (
        f"expected 'qbittorrent' to remain selectable in default discovery, got {sorted(seen_ids)}"
    )


def routing_stable_snapshot(routing):
    assert isinstance(routing, dict), "routing response must be a JSON object"
    registered = routing.get("registered_backends")
    assert isinstance(registered, list), "registered_backends must be a list"
    return {
        "default_backend": routing.get("default_backend"),
        "tracker_routes": routing.get("tracker_routes"),
        "registered_backends": sorted(str(x) for x in registered),
    }


def verify_qbit_selectable(port, auth_token, secrets_and_paths, sink, context):
    routing_qbit, _ = bearer_json(
        port,
        "POST",
        "/api/v1/transfers/routing",
        auth_token,
        secrets_and_paths,
        payload={"default_backend": "qbittorrent"},
        expected=(200,),
    )
    assert routing_qbit.get("default_backend") == "qbittorrent", (
        f"expected default_backend 'qbittorrent' ({context}), got {routing_qbit}"
    )
    validate_routing_native_only(routing_qbit)
    sink.assert_zero_traffic(f"qbittorrent routing selection ({context})")


def verify_routing_retired_backends_rejected(
    port, auth_token, secrets_and_paths, sink, context
):
    baseline_obj, _ = bearer_json(
        port,
        "GET",
        "/api/v1/transfers/routing",
        auth_token,
        secrets_and_paths,
        expected=(200,),
    )
    validate_routing_native_only(baseline_obj)
    baseline_snapshot = routing_stable_snapshot(baseline_obj)
    valid_other_backend = (
        "usenet" if baseline_snapshot.get("default_backend") == "qbittorrent" else "qbittorrent"
    )

    rejected_edits = []
    for bad_backend in ("sabnzbd", "nzbget"):
        rejected_edits.append(
            (f"default_backend={bad_backend}", {"default_backend": bad_backend})
        )
        rejected_edits.append(
            (
                f"default_backend={valid_other_backend}+tracker_routes={bad_backend}",
                {
                    "default_backend": valid_other_backend,
                    "tracker_routes": {"tracker.example": bad_backend},
                },
            )
        )

    for label, payload in rejected_edits:
        bearer_json(
            port,
            "POST",
            "/api/v1/transfers/routing",
            auth_token,
            secrets_and_paths,
            payload=payload,
            expected=(400,),
        )
        after_obj, _ = bearer_json(
            port,
            "GET",
            "/api/v1/transfers/routing",
            auth_token,
            secrets_and_paths,
            expected=(200,),
        )
        validate_routing_native_only(after_obj)
        after_snapshot = routing_stable_snapshot(after_obj)
        assert after_snapshot == baseline_snapshot, (
            f"rejected routing edit {label} mutated routing state ({context}): "
            f"before={baseline_snapshot}, after={after_snapshot}"
        )

    sink.assert_zero_traffic(f"retired routing rejection ({context})")


def verify_prowlarr_and_stale_usenet_ids(
    port, auth_token, secrets_and_paths, sink, context, legacy_instance_id=None
):
    dl_clients, _ = api_json(
        port,
        "GET",
        "/prowlarr/api/v1/downloadclient",
        auth_token,
        secrets_and_paths,
        expected=(200,),
    )
    only_client = validate_prowlarr_single_usenet_client(dl_clients)

    single_client, _ = api_json(
        port,
        "GET",
        f"/prowlarr/api/v1/downloadclient/{only_client['id']}",
        auth_token,
        secrets_and_paths,
        expected=(200,),
    )
    assert single_client == only_client

    # Stale / unknown numeric downloadclient IDs must return 404; non-positive IDs 400.
    stale_numeric_ids = [only_client["id"] + 1, 999999999]
    if only_client["id"] != 1:
        stale_numeric_ids.append(1)
    for stale_id in stale_numeric_ids:
        request_json(
            port,
            "GET",
            f"/prowlarr/api/v1/downloadclient/{stale_id}",
            {"X-Api-Key": auth_token},
            secrets_and_paths,
            expected=(404,),
        )
    request_json(
        port,
        "GET",
        "/prowlarr/api/v1/downloadclient/0",
        {"X-Api-Key": auth_token},
        secrets_and_paths,
        expected=(400,),
    )

    # Stale numeric native Usenet client ID and legacy queue ID must be refused on native Usenet route.
    bearer_json(
        port,
        "GET",
        f"/api/v1/transfers/{DUMMY_TRANSFER_HASH}/usenet/{only_client['id']}",
        auth_token,
        secrets_and_paths,
        expected=(404,),
    )
    if legacy_instance_id:
        bearer_json(
            port,
            "GET",
            f"/api/v1/transfers/{DUMMY_TRANSFER_HASH}/usenet/{legacy_instance_id}",
            auth_token,
            secrets_and_paths,
            expected=(404,),
        )
    sink.assert_zero_traffic(f"prowlarr and stale usenet ID checks ({context})")


def validate_prowlarr_application_redacted(
    app_row, expected_name, expected_impl, forbidden_secrets
):
    assert isinstance(app_row, dict), f"application row must be a JSON object, got {app_row}"
    assert isinstance(app_row.get("id"), int) and app_row["id"] > 0, (
        f"expected positive integer application id, got {app_row.get('id')}"
    )
    assert isinstance(app_row.get("revision"), int), (
        f"expected integer revision on application row, got {app_row.get('revision')}"
    )
    assert app_row.get("name") == expected_name, (
        f"expected application name '{expected_name}', got {app_row.get('name')}"
    )
    assert app_row.get("implementation") == expected_impl, (
        f"expected implementation '{expected_impl}', got {app_row.get('implementation')}"
    )
    fields = app_row.get("fields", [])
    assert isinstance(fields, list), f"application fields must be a list, got {fields}"
    for field in fields:
        if isinstance(field, dict) and str(field.get("name", "")).lower() == "apikey":
            val = field.get("value")
            assert val is None or val == "********", (
                f"expected redacted apiKey field in application row, got {val!r}"
            )
    serialized = json.dumps(app_row)
    for secret in forbidden_secrets:
        assert secret not in serialized, "application descriptor leaked secret"


def validate_retired_app_sync_error(err_obj, forbidden_secrets):
    assert isinstance(err_obj, dict), f"error response must be a JSON object, got {err_obj}"
    msg = err_obj.get("error")
    assert isinstance(msg, str) and msg.strip(), (
        f"expected non-empty error message in {err_obj}"
    )
    assert "retired" in msg.lower(), f"expected retired-sync policy error, got {msg!r}"
    for secret in forbidden_secrets:
        assert secret not in msg, "sync error response echoed secret"


def verify_prowlarr_retired_applications_sync(
    port, auth_token, secrets_and_paths, sink, context
):
    st_no, data_no, _ = vb.raw_http(port, "GET", "/prowlarr/api/v1/applications")
    assert st_no == 401, f"expected 401 without auth on /prowlarr/api/v1/applications, got {st_no}"
    vb.assert_no_leaks(data_no, secrets_and_paths)

    initial_apps, _ = api_json(
        port,
        "GET",
        "/prowlarr/api/v1/applications",
        auth_token,
        secrets_and_paths,
        expected=(200,),
    )
    assert isinstance(initial_apps, list), (
        f"expected list from GET /prowlarr/api/v1/applications, got {initial_apps}"
    )

    app_sonarr_key = f"app-sonarr-{secrets.token_hex(12)}"
    app_radarr_key = f"app-radarr-{secrets.token_hex(12)}"
    app_disabled_key = f"app-disabled-{secrets.token_hex(12)}"
    app_secrets = [app_sonarr_key, app_radarr_key, app_disabled_key]
    secrets_and_paths.extend(app_secrets)

    descriptors = [
        (
            "Sonarr",
            "Sonarr",
            True,
            {
                "implementation": "Sonarr",
                "name": "Sonarr",
                "enable": True,
                "syncLevel": "fullSync",
                "fields": [
                    {"name": "baseUrl", "value": sink.url},
                    {"name": "apiKey", "value": app_sonarr_key},
                    {"name": "prowlarrUrl", "value": sink.url},
                    {"name": "allowWrites", "value": True},
                ],
            },
        ),
        (
            "Radarr",
            "Radarr",
            True,
            {
                "implementation": "Radarr",
                "name": "Radarr",
                "enable": True,
                "syncLevel": "fullSync",
                "fields": [
                    {"name": "baseUrl", "value": sink.url},
                    {"name": "apiKey", "value": app_radarr_key},
                    {"name": "prowlarrUrl", "value": sink.url},
                    {"name": "allowWrites", "value": True},
                ],
            },
        ),
        (
            "DisabledSonarr",
            "Sonarr",
            False,
            {
                "implementation": "Sonarr",
                "name": "DisabledSonarr",
                "enable": False,
                "syncLevel": "disabled",
                "fields": [
                    {"name": "baseUrl", "value": sink.url},
                    {"name": "apiKey", "value": app_disabled_key},
                    {"name": "prowlarrUrl", "value": sink.url},
                ],
            },
        ),
    ]

    created_by_id = {}
    active_ids = []
    disabled_id = None
    for expected_name, expected_impl, is_active, payload in descriptors:
        created, _ = api_json(
            port,
            "POST",
            "/prowlarr/api/v1/applications",
            auth_token,
            secrets_and_paths,
            payload=payload,
            expected=(201,),
        )
        validate_prowlarr_application_redacted(
            created, expected_name, expected_impl, app_secrets
        )
        app_id = created["id"]
        created_by_id[app_id] = created
        if is_active:
            active_ids.append(app_id)
        else:
            disabled_id = app_id

    unknown_id = max(created_by_id) + 9999
    api_json(
        port,
        "GET",
        f"/prowlarr/api/v1/applications/{unknown_id}",
        auth_token,
        secrets_and_paths,
        expected=(404,),
    )
    for req_payload in ({}, {"dryRun": False, "confirm": True, "revision": 1}):
        api_json(
            port,
            "POST",
            f"/prowlarr/api/v1/applications/{unknown_id}/sync",
            auth_token,
            secrets_and_paths,
            payload=req_payload,
            expected=(404,),
        )

    assert disabled_id is not None
    disabled_before, _ = api_json(
        port,
        "GET",
        f"/prowlarr/api/v1/applications/{disabled_id}",
        auth_token,
        secrets_and_paths,
        expected=(200,),
    )
    disabled_sync, _ = api_json(
        port,
        "POST",
        f"/prowlarr/api/v1/applications/{disabled_id}/sync",
        auth_token,
        secrets_and_paths,
        payload={},
        expected=(200,),
    )
    assert disabled_sync.get("disabled") is True, f"expected disabled no-op: {disabled_sync}"
    assert disabled_sync.get("writes") == 0, f"expected 0 writes for disabled: {disabled_sync}"
    assert disabled_sync.get("changes") == [], f"expected empty changes for disabled: {disabled_sync}"
    assert disabled_sync.get("revision") == disabled_before["revision"]
    created_by_id[disabled_id] = disabled_before

    for app_id in active_ids:
        current_app, _ = api_json(
            port,
            "GET",
            f"/prowlarr/api/v1/applications/{app_id}",
            auth_token,
            secrets_and_paths,
            expected=(200,),
        )
        current_rev = current_app["revision"]
        err_preview, _ = api_json(
            port,
            "POST",
            f"/prowlarr/api/v1/applications/{app_id}/sync",
            auth_token,
            secrets_and_paths,
            payload={},
            expected=(403,),
        )
        validate_retired_app_sync_error(err_preview, app_secrets)

        err_apply, _ = api_json(
            port,
            "POST",
            f"/prowlarr/api/v1/applications/{app_id}/sync",
            auth_token,
            secrets_and_paths,
            payload={"dryRun": False, "confirm": True, "revision": current_rev},
            expected=(403,),
        )
        validate_retired_app_sync_error(err_apply, app_secrets)

        after_app, _ = api_json(
            port,
            "GET",
            f"/prowlarr/api/v1/applications/{app_id}",
            auth_token,
            secrets_and_paths,
            expected=(200,),
        )
        assert after_app == current_app, (
            f"application {app_id} mutated after refused sync ({context})"
        )
        created_by_id[app_id] = after_app

    sink.assert_zero_traffic(f"prowlarr retired applications sync ({context})")
    return created_by_id, active_ids, app_secrets


def verify_prowlarr_applications_unchanged_after_restart(
    port,
    auth_token,
    secrets_and_paths,
    sink,
    expected_apps_by_id,
    active_ids,
    app_secrets,
    context,
):
    sink.assert_zero_traffic(f"prowlarr applications immediately after restart ({context})")
    listed, _ = api_json(
        port,
        "GET",
        "/prowlarr/api/v1/applications",
        auth_token,
        secrets_and_paths,
        expected=(200,),
    )
    assert isinstance(listed, list), f"expected list from GET /prowlarr/api/v1/applications, got {listed}"
    listed_by_id = {row["id"]: row for row in listed if isinstance(row, dict) and "id" in row}
    for app_id, expected_row in expected_apps_by_id.items():
        assert listed_by_id.get(app_id) == expected_row, (
            f"listed application {app_id} changed after restart ({context})"
        )
        row_after, _ = api_json(
            port,
            "GET",
            f"/prowlarr/api/v1/applications/{app_id}",
            auth_token,
            secrets_and_paths,
            expected=(200,),
        )
        assert row_after == expected_row, (
            f"application {app_id} changed after restart ({context})"
        )

    for app_id in active_ids:
        current_rev = expected_apps_by_id[app_id]["revision"]
        for payload in ({}, {"dryRun": False, "confirm": True, "revision": current_rev}):
            err_obj, _ = api_json(
                port,
                "POST",
                f"/prowlarr/api/v1/applications/{app_id}/sync",
                auth_token,
                secrets_and_paths,
                payload=payload,
                expected=(403,),
            )
            validate_retired_app_sync_error(err_obj, app_secrets)

    sink.assert_zero_traffic(f"prowlarr applications restart verification ({context})")


def make_isolated_profile(prefix):
    root = Path(tempfile.mkdtemp(prefix=prefix)).resolve()
    os.chmod(root, 0o700)
    home_dir = root / "home"
    tmp_dir = root / "tmp"
    cwd_dir = root / "cwd"
    for folder in (home_dir, tmp_dir, cwd_dir):
        folder.mkdir(mode=0o700)
        os.chmod(folder, 0o700)
    return root, vb.private_env(tmp_dir, home_dir), cwd_dir


def verify_enabled_legacy_queue_rejected(binary, sink):
    for driver in ("sabnzbd", "nzbget"):
        root, env, cwd = make_isolated_profile(f"monarr-ret-{driver}-")
        try:
            url_pass = f"urlpass-{secrets.token_hex(12)}"
            api_key = f"apikey-{secrets.token_hex(12)}"
            password = f"queuepw-{secrets.token_hex(12)}"
            auth_token = secrets.token_hex(32)
            sonarr_key = secrets.token_hex(24)
            radarr_key = secrets.token_hex(24)
            db_path = root / "data" / "monarr.db"
            port = vb.free_loopback_port()

            cfg_path = write_retired_clients_config(
                root,
                port,
                auth_token,
                sonarr_key,
                radarr_key,
                db_path,
                usenet_enabled=True,
                indexers_enabled=False,
                usenet_queues=[
                    {
                        "id": f"legacy-{driver}",
                        "enabled": True,
                        "driver": driver,
                        "url": f"http://legacyuser:{url_pass}@{vb.HOST}:{sink.port}",
                        "api_key": api_key,
                        "password": password,
                    }
                ],
            )
            secrets_and_paths = [url_pass, api_key, password, auth_token, sonarr_key, radarr_key]
            for subcmd in ("check", "serve"):
                run_cli_expect_rejected(binary, cfg_path, subcmd, env, cwd, secrets_and_paths)
            sink.assert_zero_traffic(f"enabled legacy {driver} queue")
        finally:
            vb.cleanup_tempdir(root)
    print("PASS enabled_legacy_queues_rejected_redacted", flush=True)


def verify_retired_default_instance_rejected(binary):
    for bad_default in ("sab-old", "nzbget", ""):
        root, env, cwd = make_isolated_profile("monarr-ret-def-")
        try:
            auth_token = secrets.token_hex(32)
            sonarr_key = secrets.token_hex(24)
            radarr_key = secrets.token_hex(24)
            db_path = root / "data" / "monarr.db"
            port = vb.free_loopback_port()

            cfg_path = write_retired_clients_config(
                root,
                port,
                auth_token,
                sonarr_key,
                radarr_key,
                db_path,
                usenet_enabled=True,
                indexers_enabled=False,
                default_instance=bad_default,
            )
            secrets_and_paths = [auth_token, sonarr_key, radarr_key]
            for subcmd in ("check", "serve"):
                run_cli_expect_rejected(binary, cfg_path, subcmd, env, cwd, secrets_and_paths)
        finally:
            vb.cleanup_tempdir(root)
    print("PASS retired_default_instance_rejected_redacted", flush=True)


def verify_native_usenet_with_disabled_legacy_queue(binary, sink):
    root, env, cwd = make_isolated_profile("monarr-ret-native-")
    active_children = []
    proc = None
    try:
        auth_token = secrets.token_hex(32)
        sonarr_key = secrets.token_hex(24)
        radarr_key = secrets.token_hex(24)
        legacy_key = f"disabled-key-{secrets.token_hex(12)}"
        legacy_pw = f"disabled-pw-{secrets.token_hex(12)}"
        bad_key = secrets.token_hex(24)
        db_path = root / "data" / "monarr.db"
        log_path = root / "monarr.log"
        port = vb.free_loopback_port()

        cfg_path = write_retired_clients_config(
            root,
            port,
            auth_token,
            sonarr_key,
            radarr_key,
            db_path,
            usenet_enabled=True,
            indexers_enabled=True,
            default_instance="usenet",
            usenet_queues=[
                {
                    "id": "sab-legacy-disabled",
                    "enabled": False,
                    "driver": "sabnzbd",
                    "url": sink.url,
                    "api_key": legacy_key,
                    "password": legacy_pw,
                }
            ],
        )
        secrets_and_paths = [
            auth_token,
            sonarr_key,
            radarr_key,
            legacy_key,
            legacy_pw,
            bad_key,
        ]
        proc = boot_monarr_logged(binary, cfg_path, port, env, cwd, log_path, active_children)

        # Auth negatives first (without tripping rate limiters).
        for path, hdr_name in (
            ("/api/v1/status", "Authorization"),
            ("/api/v1/transfers/routing", "Authorization"),
            ("/prowlarr/api/v1/downloadclient", "X-Api-Key"),
        ):
            st_no, data_no, _ = vb.raw_http(port, "GET", path)
            assert st_no == 401, f"expected 401 without auth on {path}, got {st_no}"
            vb.assert_no_leaks(data_no, secrets_and_paths)

            bad_val = f"Bearer {bad_key}" if hdr_name == "Authorization" else bad_key
            st_bad, data_bad, _ = vb.raw_http(port, "GET", path, headers={hdr_name: bad_val})
            assert st_bad == 401, f"expected 401 with bad auth on {path}, got {st_bad}"
            vb.assert_no_leaks(data_bad, secrets_and_paths)

        # Healthy native-only status & routing.
        status_obj, _ = bearer_json(port, "GET", "/api/v1/status", auth_token, secrets_and_paths)
        usenet_status = status_obj.get("usenet")
        assert isinstance(usenet_status, dict), f"expected usenet status object, got {status_obj}"
        assert usenet_status.get("external_instances") == [], (
            f"expected empty external_instances, got {usenet_status.get('external_instances')}"
        )
        assert isinstance(usenet_status.get("native"), dict), "expected native usenet status"
        for client in status_obj.get("clients", []):
            backend = str(client.get("backend", "")).lower()
            assert backend not in RETIRED_CLIENT_NAMES, f"retired client in status: {client}"

        routing_obj, _ = bearer_json(
            port, "GET", "/api/v1/transfers/routing", auth_token, secrets_and_paths
        )
        validate_routing_native_only(routing_obj)

        discover_obj, _ = bearer_json(
            port, "GET", "/api/v1/arr/discover", auth_token, secrets_and_paths, expected=(200,)
        )
        validate_default_discovery_excludes_retired(discover_obj)
        sink.assert_zero_traffic("disabled legacy queue default discovery")

        verify_qbit_selectable(
            port, auth_token, secrets_and_paths, sink, "disabled legacy queue"
        )
        verify_prowlarr_and_stale_usenet_ids(
            port,
            auth_token,
            secrets_and_paths,
            sink,
            "disabled legacy queue",
            legacy_instance_id="sab-legacy-disabled",
        )

        # Transfers list is empty and legacy owner is not selectable.
        transfers_obj, _ = bearer_json(
            port, "GET", "/api/v1/transfers", auth_token, secrets_and_paths
        )
        assert transfers_obj.get("transfers") == []
        assert transfers_obj.get("total") == 0

        # Config view redacts disabled legacy queue secrets.
        cfg_obj, _ = bearer_json(port, "GET", "/api/v1/config", auth_token, secrets_and_paths)
        assert len(cfg_obj.get("usenet", {}).get("queues", [])) == 1

        # Runtime config patch must also refuse enabling legacy queue or retired default_instance.
        patch_secret = f"patch-pw-{secrets.token_hex(12)}"
        secrets_and_paths.append(patch_secret)
        bearer_json(
            port,
            "PATCH",
            "/api/v1/config",
            auth_token,
            secrets_and_paths,
            payload={
                "usenet": {
                    "queues": [
                        {
                            "id": "sab-legacy-disabled",
                            "enabled": True,
                            "driver": "sabnzbd",
                            "url": sink.url,
                            "password": patch_secret,
                        }
                    ]
                }
            },
            expected=(400,),
        )
        bearer_json(
            port,
            "PATCH",
            "/api/v1/config",
            auth_token,
            secrets_and_paths,
            payload={"usenet": {"default_instance": "sab-legacy-disabled"}},
            expected=(400,),
        )

        verify_routing_retired_backends_rejected(
            port, auth_token, secrets_and_paths, sink, "disabled legacy queue"
        )

        apps_by_id, active_app_ids, app_secrets = verify_prowlarr_retired_applications_sync(
            port, auth_token, secrets_and_paths, sink, "disabled legacy queue"
        )

        vb.stop_monarr(proc, active_children)
        proc = None

        # Restart on the same config and DB to verify stored applications remain unchanged and inert.
        proc = boot_monarr_logged(binary, cfg_path, port, env, cwd, log_path, active_children)
        verify_prowlarr_applications_unchanged_after_restart(
            port,
            auth_token,
            secrets_and_paths,
            sink,
            apps_by_id,
            active_app_ids,
            app_secrets,
            "disabled legacy queue",
        )
        vb.stop_monarr(proc, active_children)
        proc = None

        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
        vb.assert_no_leaks(log_path.read_bytes(), secrets_and_paths)
        sink.assert_zero_traffic("disabled legacy queue + native usenet")
        print("PASS native_usenet_healthy_disabled_queue_inert", flush=True)
    finally:
        for child in list(active_children):
            try:
                vb.stop_monarr(child, active_children)
            except Exception:
                try:
                    child.kill()
                except OSError:
                    pass
        vb.cleanup_tempdir(root)


def verify_legacy_arr_sync_no_traffic(binary, sink):
    root, env, cwd = make_isolated_profile("monarr-ret-arrsync-")
    active_children = []
    proc = None
    try:
        auth_token = secrets.token_hex(32)
        sonarr_key = secrets.token_hex(24)
        radarr_key = secrets.token_hex(24)
        arr_sonarr_key = f"arr-sonarr-{secrets.token_hex(12)}"
        arr_radarr_key = f"arr-radarr-{secrets.token_hex(12)}"
        db_path = root / "data" / "monarr.db"
        log_path = root / "monarr.log"
        port = vb.free_loopback_port()

        cfg_path = write_retired_clients_config(
            root,
            port,
            auth_token,
            sonarr_key,
            radarr_key,
            db_path,
            usenet_enabled=True,
            indexers_enabled=True,
            default_instance="usenet",
            arr_sync=[
                {
                    "id": "legacy-sonarr",
                    "name": "Legacy Sonarr",
                    "kind": "sonarr",
                    "url": sink.url,
                    "api_key": arr_sonarr_key,
                    "enabled": True,
                    "sync_indexers": True,
                    "sync_library": True,
                },
                {
                    "id": "legacy-radarr",
                    "name": "Legacy Radarr",
                    "kind": "radarr",
                    "url": sink.url,
                    "api_key": arr_radarr_key,
                    "enabled": True,
                    "sync_indexers": True,
                    "sync_library": True,
                },
            ],
        )
        secrets_and_paths = [
            auth_token,
            sonarr_key,
            radarr_key,
            arr_sonarr_key,
            arr_radarr_key,
        ]

        rejected = False
        rejected_rc = None
        try:
            proc = boot_monarr_logged(binary, cfg_path, port, env, cwd, log_path, active_children)
        except RuntimeError:
            rejected = True
            for child in list(active_children):
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=5)
                else:
                    rejected_rc = child.returncode
                active_children.remove(child)
            proc = None

        if rejected:
            arr_sync_tokens = (
                ("arr_sync", "sonarr", "radarr"),
                ("offline migration", "remove", "unsupported", "no longer supported", "retired", "deprecated"),
            )
            assert_safe_actionable_refusal(
                rejected_rc,
                log_path.read_bytes(),
                "rejected legacy arr_sync serve",
                secrets_and_paths,
                arr_sync_tokens,
            )
            run_cli_expect_rejected(
                binary,
                cfg_path,
                "check",
                env,
                cwd,
                secrets_and_paths,
                required_tokens=arr_sync_tokens,
            )
            sink.assert_zero_traffic("explicitly rejected legacy arr_sync")
            print("PASS legacy_arr_sync_rejected_no_traffic", flush=True)
            return

        # Started cleanly: prove zero HTTP traffic after startup, discovery, library, indexers, and restart separately.
        sink.assert_zero_traffic("arr_sync boot 1 startup")

        discover_obj, _ = bearer_json(
            port, "GET", "/api/v1/arr/discover", auth_token, secrets_and_paths, expected=(200,)
        )
        validate_default_discovery_excludes_retired(discover_obj)
        sink.assert_zero_traffic("arr_sync after GET /api/v1/arr/discover")

        bearer_json(
            port,
            "POST",
            "/api/v1/library/discover",
            auth_token,
            secrets_and_paths,
            payload={"roots": [], "sync_arr": True, "dry_run": True},
            expected=(200,),
        )
        sink.assert_zero_traffic("arr_sync after POST /api/v1/library/discover")

        bearer_json(
            port,
            "POST",
            "/api/v1/indexers/sync",
            auth_token,
            secrets_and_paths,
            expected=(200,),
        )
        sink.assert_zero_traffic("arr_sync after POST /api/v1/indexers/sync")

        verify_qbit_selectable(port, auth_token, secrets_and_paths, sink, "arr_sync boot 1")
        verify_prowlarr_and_stale_usenet_ids(
            port, auth_token, secrets_and_paths, sink, "arr_sync boot 1"
        )
        verify_routing_retired_backends_rejected(
            port, auth_token, secrets_and_paths, sink, "arr_sync boot 1"
        )

        vb.stop_monarr(proc, active_children)
        proc = None
        sink.assert_zero_traffic("arr_sync after boot 1 stop")

        # Restart on the same config and DB, verify still zero traffic.
        proc = boot_monarr_logged(binary, cfg_path, port, env, cwd, log_path, active_children)
        sink.assert_zero_traffic("arr_sync immediately after restart")
        bearer_json(port, "GET", "/api/v1/status", auth_token, secrets_and_paths, expected=(200,))
        discover_restart_obj, _ = bearer_json(
            port, "GET", "/api/v1/arr/discover", auth_token, secrets_and_paths, expected=(200,)
        )
        validate_default_discovery_excludes_retired(discover_restart_obj)
        sink.assert_zero_traffic("arr_sync discovery after restart")
        time.sleep(0.2)
        vb.stop_monarr(proc, active_children)
        proc = None

        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
        vb.assert_no_leaks(log_path.read_bytes(), secrets_and_paths)
        sink.assert_zero_traffic("arr_sync after restart stop")
        print("PASS legacy_arr_sync_zero_traffic_and_restart", flush=True)
    finally:
        for child in list(active_children):
            try:
                vb.stop_monarr(child, active_children)
            except Exception:
                try:
                    child.kill()
                except OSError:
                    pass
        vb.cleanup_tempdir(root)


def seed_retired_predecessor_incomplete_job(
    db_path,
    movie_root,
    retired_hash,
    *,
    instance_id="sab-old",
    binding_id="bind-retired-sab-old",
    generation="2026-12-01T00:00:00Z",
    now_iso="2026-12-01T00:05:00Z",
):
    path = Path(os.path.abspath(os.fspath(db_path)))
    assert not path.is_symlink(), "refusing to seed symlinked SQLite database"
    assert path.is_file(), "SQLite database path must exist before seeding"
    vb.assert_no_sqlite_sidecars(path, context="before retired predecessor seed")

    conn = sqlite3.connect(os.fspath(path))
    try:
        conn.execute(
            """
            INSERT INTO catalog_items(
                id, kind, title, year, external_id, monitored,
                quality_profile, root_path, status, metadata_json, created_at, updated_at
            ) VALUES (?, 'movie', 'Retired Job Movie', 2024, NULL, 1, 'HD-1080p', ?, 'wanted', '{"tmdb_id":99901}', ?, ?)
            """,
            (
                "radarr:99901",
                str(Path(movie_root) / "Retired Job Movie (2024)"),
                now_iso,
                now_iso,
            ),
        )
        conn.execute(
            """
            INSERT INTO usenet_jobs(info_hash, instance_id, checkpoint, generation, manifest, removed, updated_at)
            VALUES (?, ?, '{"driver":"sabnzbd","remote_id":"SABnzbd_nzo_old123"}', ?, NULL, 0, ?)
            """,
            (retired_hash, instance_id, generation, now_iso),
        )
        conn.execute(
            """
            INSERT INTO external_usenet_submissions(
                instance_id, info_hash, generation, binding_id, driver,
                marker, category, nzb_sha256, remote_id, state, reason, updated_at
            ) VALUES (?, ?, ?, ?, 'sabnzbd', NULL, 'movies', NULL, 'SABnzbd_nzo_old123', 'accepted', NULL, ?)
            """,
            (instance_id, retired_hash, generation, binding_id, now_iso),
        )
        conn.execute(
            """
            INSERT INTO transfer_bindings(
                id, info_hash, catalog_item_id, node_ids_json, indexer_id, release_title,
                grab_score, grab_explanation_json, state, hnr_protected, blocklisted,
                blocklist_reason, created_at, updated_at, grab_cf_score, attempt_id
            ) VALUES (?, ?, 'radarr:99901', '[]', 'nzbgeek', 'Retired.Job.Movie.2024.1080p.WEB-DL-GRP',
                      100, '{}', 'downloading', 0, 0, NULL, ?, ?, 0, '')
            """,
            (binding_id, retired_hash, now_iso, now_iso),
        )
        conn.commit()
        try:
            conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        except sqlite3.DatabaseError:
            pass
    finally:
        conn.close()
    vb.assert_no_sqlite_sidecars(path, context="after retired predecessor seed")


def assert_retired_job_quarantined(
    db_path,
    movie_root,
    retired_hash,
    *,
    instance_id="sab-old",
    binding_id="bind-retired-sab-old",
):
    assert vb.query_sqlite_ro(
        db_path, "SELECT COUNT(*) FROM usenet_jobs WHERE instance_id = 'usenet'"
    ) == [(0,)], "retired job must never be reassigned to native 'usenet'"
    assert vb.query_sqlite_ro(
        db_path,
        "SELECT instance_id, removed FROM usenet_jobs WHERE info_hash = ?",
        (retired_hash,),
    ) == [(instance_id, 0)], "retired usenet_jobs row must remain quarantined and unremoved"
    assert vb.query_sqlite_ro(
        db_path,
        "SELECT state, binding_id FROM external_usenet_submissions WHERE instance_id = ? AND info_hash = ?",
        (instance_id, retired_hash),
    ) == [("accepted", binding_id)], "external_usenet_submissions row must remain intact"
    assert vb.query_sqlite_ro(
        db_path,
        "SELECT state, blocklisted FROM transfer_bindings WHERE id = ?",
        (binding_id,),
    ) == [("downloading", 0)], "retired transfer_bindings row must remain inert"
    assert vb.query_sqlite_ro(
        db_path, "SELECT COUNT(*) FROM media_files"
    ) == [(0,)], "unverified file must never be published into media_files"
    assert vb.query_sqlite_ro(
        db_path, "SELECT status FROM catalog_items WHERE id = 'radarr:99901'"
    ) == [("wanted",)], "movie status must remain wanted when unverified completion arrives"
    published_files = [p for p in Path(movie_root).rglob("*") if p.is_file()]
    assert not published_files, (
        f"expected zero published files in movie library, found {published_files}"
    )


def verify_retired_predecessor_incomplete_job_quarantined(binary, sink):
    root, env, cwd = make_isolated_profile("monarr-ret-oldjob-")
    active_children = []
    proc = None
    try:
        auth_token = secrets.token_hex(32)
        sonarr_key = secrets.token_hex(24)
        radarr_key = secrets.token_hex(24)
        legacy_key = f"sabold-key-{secrets.token_hex(12)}"
        legacy_pw = f"sabold-pw-{secrets.token_hex(12)}"
        db_path = root / "data" / "monarr.db"
        log_path = root / "monarr.log"
        movie_root = root / "movies"
        port = vb.free_loopback_port()
        retired_hash = "a" * 40

        cfg_path = write_retired_clients_config(
            root,
            port,
            auth_token,
            sonarr_key,
            radarr_key,
            db_path,
            usenet_enabled=True,
            indexers_enabled=False,
            default_instance="usenet",
            usenet_queues=[
                {
                    "id": "sab-old",
                    "enabled": False,
                    "driver": "sabnzbd",
                    "url": sink.url,
                    "api_key": legacy_key,
                    "password": legacy_pw,
                }
            ],
        )
        secrets_and_paths = [auth_token, sonarr_key, radarr_key, legacy_key, legacy_pw]

        # Initialize DB schema via clean boot + stop before offline seeding.
        proc = boot_monarr_logged(binary, cfg_path, port, env, cwd, log_path, active_children)
        vb.stop_monarr(proc, active_children)
        proc = None

        seed_retired_predecessor_incomplete_job(db_path, movie_root, retired_hash)

        # Stage an unverified 0-byte file in a scratch folder outside the library.
        scratch_dir = root / "downloads" / "sab-old-scratch"
        scratch_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        unverified_file = scratch_dir / "Retired.Job.Movie.2024.1080p.WEB-DL-GRP.mkv"
        unverified_file.write_bytes(b"")
        os.chmod(unverified_file, 0o600)

        proc = boot_monarr_logged(binary, cfg_path, port, env, cwd, log_path, active_children)
        sink.assert_zero_traffic("retired incomplete job boot 1")

        status_obj, _ = bearer_json(port, "GET", "/api/v1/status", auth_token, secrets_and_paths)
        usenet_status = status_obj.get("usenet", {})
        assert usenet_status.get("external_instances") == []

        transfers_obj, _ = bearer_json(
            port, "GET", "/api/v1/transfers", auth_token, secrets_and_paths
        )
        assert transfers_obj.get("transfers") == []
        assert transfers_obj.get("total") == 0

        for owner in ("sab-old", "usenet"):
            bearer_json(
                port,
                "GET",
                f"/api/v1/transfers/{retired_hash}/usenet/{owner}",
                auth_token,
                secrets_and_paths,
                expected=(404,),
            )

        # Delayed completion / manual-import probe on the unverified scratch file must not publish.
        bearer_json(
            port,
            "GET",
            f"/api/v1/manual-import?folder={quote(str(scratch_dir))}&kind=movie",
            auth_token,
            secrets_and_paths,
            expected=(200,),
        )
        mi_resp, _ = bearer_json(
            port,
            "POST",
            "/api/v1/manual-import",
            auth_token,
            secrets_and_paths,
            payload={
                "items": [
                    {
                        "path": str(unverified_file),
                        "catalog_item_id": "radarr:99901",
                        "release_title": "Retired.Job.Movie.2024.1080p.WEB-DL-GRP",
                        "info_hash": retired_hash,
                    }
                ]
            },
            expected=(200, 400, 403, 422),
        )
        if "imported" in mi_resp:
            assert mi_resp["imported"] == [], (
                f"unverified file must not be imported: {mi_resp}"
            )
            assert len(mi_resp.get("failed", [])) == 1, (
                f"expected failed entry for unverified file: {mi_resp}"
            )

        sink.assert_zero_traffic("retired incomplete job delayed completion probe")

        vb.stop_monarr(proc, active_children)
        proc = None

        # Restart once to verify the retired job remains quarantined/inert across restart.
        proc = boot_monarr_logged(binary, cfg_path, port, env, cwd, log_path, active_children)
        bearer_json(port, "GET", "/api/v1/status", auth_token, secrets_and_paths)
        transfers_after, _ = bearer_json(
            port, "GET", "/api/v1/transfers", auth_token, secrets_and_paths
        )
        assert transfers_after.get("transfers") == []
        bearer_json(
            port,
            "GET",
            f"/api/v1/transfers/{retired_hash}/usenet/usenet",
            auth_token,
            secrets_and_paths,
            expected=(404,),
        )
        vb.stop_monarr(proc, active_children)
        proc = None

        assert_retired_job_quarantined(db_path, movie_root, retired_hash)
        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
        vb.assert_no_leaks(log_path.read_bytes(), secrets_and_paths)
        sink.assert_zero_traffic("retired incomplete job quarantined across restart")
        print("PASS retired_predecessor_incomplete_job_quarantined", flush=True)
    finally:
        for child in list(active_children):
            try:
                vb.stop_monarr(child, active_children)
            except Exception:
                try:
                    child.kill()
                except OSError:
                    pass
        vb.cleanup_tempdir(root)


def run_self_tests():
    with LoopbackTrafficSink() as sink:
        sink.assert_zero_traffic("unused sink")
        with socket.create_connection((vb.HOST, sink.port), timeout=2.0):
            pass
        vb.wait_for(lambda: sink.connection_count() == 1, timeout=2.0)

    with tempfile.TemporaryDirectory(prefix="monarr-ret-selftest-") as tmp:
        root = Path(tmp)
        db_path = root / "data" / "monarr.db"
        cfg_path = write_retired_clients_config(
            root,
            18080,
            "tok",
            "skey",
            "rkey",
            db_path,
            default_instance="usenet",
            usenet_queues=[
                {
                    "id": "sab-old",
                    "enabled": False,
                    "driver": "sabnzbd",
                    "url": "http://127.0.0.1:18081",
                    "api_key": "k",
                }
            ],
            arr_sync=[
                {
                    "id": "sonarr-1",
                    "name": "Sonarr",
                    "kind": "sonarr",
                    "url": "http://127.0.0.1:8989",
                    "api_key": "ak",
                }
            ],
        )
        text = cfg_path.read_text(encoding="utf-8")
        assert 'default_instance="usenet"' in text
        assert "[[usenet.queues]]" in text
        assert "[[arr_sync]]" in text
        assert (os.stat(cfg_path).st_mode & 0o777) == 0o600

    validate_routing_native_only({"registered_backends": ["usenet"], "clients": []})
    for bad_routing in (
        {"registered_backends": [], "clients": []},
        {"registered_backends": ["usenet", "sabnzbd"], "clients": []},
        {"registered_backends": ["usenet"], "clients": [{"backend": "nzbget"}]},
    ):
        try:
            validate_routing_native_only(bad_routing)
        except AssertionError:
            pass
        else:
            raise AssertionError(f"expected AssertionError for {bad_routing}")

    snap_a = routing_stable_snapshot(
        {
            "default_backend": "qbittorrent",
            "tracker_routes": {"t1": "usenet"},
            "registered_backends": ["usenet", "qbittorrent"],
            "clients": [{"backend": "usenet", "healthy": True}],
            "timestamp": 1,
        }
    )
    snap_b = routing_stable_snapshot(
        {
            "default_backend": "qbittorrent",
            "tracker_routes": {"t1": "usenet"},
            "registered_backends": ["qbittorrent", "usenet"],
            "clients": [{"backend": "usenet", "healthy": False}],
            "timestamp": 2,
        }
    )
    assert snap_a == snap_b
    assert snap_a != routing_stable_snapshot(
        {
            "default_backend": "usenet",
            "tracker_routes": {"t1": "usenet"},
            "registered_backends": ["qbittorrent", "usenet"],
        }
    )
    assert snap_a != routing_stable_snapshot(
        {
            "default_backend": "qbittorrent",
            "tracker_routes": {"t1": "sabnzbd"},
            "registered_backends": ["qbittorrent", "usenet"],
        }
    )

    valid_client = {
        "id": 42,
        "name": "usenet",
        "monarrInstanceId": "usenet",
        "enable": True,
        "protocol": "usenet",
        "implementation": "MonarrUsenet",
    }
    assert validate_prowlarr_single_usenet_client([valid_client]) == valid_client
    for bad_clients in (
        [],
        [valid_client, valid_client],
        [dict(valid_client, implementation="Sabnzbd")],
        [dict(valid_client, name="sab-old")],
    ):
        try:
            validate_prowlarr_single_usenet_client(bad_clients)
        except AssertionError:
            pass
        else:
            raise AssertionError(f"expected AssertionError for {bad_clients}")

    validate_default_discovery_excludes_retired(
        {"apps": [{"id": "prowlarr", "name": "Prowlarr"}, {"id": "qbittorrent", "name": "qBittorrent"}]}
    )
    for bad_disc in (
        {"apps": []},
        {"apps": [{"id": "qbittorrent", "name": "qBittorrent"}, {"id": "sonarr", "name": "Sonarr"}]},
        {"apps": [{"id": "qbittorrent", "name": "qBittorrent"}, {"id": "radarr", "name": "Radarr"}]},
        {"apps": [{"id": "qbittorrent", "name": "qBittorrent"}, {"id": "sabnzbd", "name": "SABnzbd"}]},
        {"apps": [{"id": "qbittorrent", "name": "qBittorrent"}, {"id": "nzbget", "name": "NZBGet"}]},
    ):
        try:
            validate_default_discovery_excludes_retired(bad_disc)
        except AssertionError:
            pass
        else:
            raise AssertionError(f"expected AssertionError for {bad_disc}")

    assert_safe_actionable_refusal(
        1,
        b"Config error: run offline migration and configure [[usenet.servers]]",
        "self-test refusal",
        ["secret-tok"],
        ("offline migration", "[[usenet.servers]]"),
    )
    for bad_rc, bad_out in (
        (0, b"offline migration [[usenet.servers]]"),
        (-11, b"offline migration [[usenet.servers]]"),
        (137, b"offline migration [[usenet.servers]]"),
        (1, b"thread 'main' panicked at offline migration [[usenet.servers]]"),
        (1, b"generic config error without guidance"),
        (1, b"offline migration [[usenet.servers]] secret-tok"),
    ):
        try:
            assert_safe_actionable_refusal(
                bad_rc,
                bad_out,
                "self-test bad refusal",
                ["secret-tok"],
                ("offline migration", "[[usenet.servers]]"),
            )
        except AssertionError:
            pass
        else:
            raise AssertionError(f"expected AssertionError for rc={bad_rc}, out={bad_out!r}")

    validate_prowlarr_application_redacted(
        {
            "id": 1,
            "revision": 2,
            "name": "Sonarr",
            "implementation": "Sonarr",
            "fields": [{"name": "apiKey", "value": "********"}],
        },
        "Sonarr",
        "Sonarr",
        ["app-secret-1"],
    )
    for bad_app in (
        {
            "id": 1,
            "revision": 2,
            "name": "Sonarr",
            "implementation": "Sonarr",
            "fields": [{"name": "apiKey", "value": "app-secret-1"}],
        },
        {
            "id": 0,
            "revision": 2,
            "name": "Sonarr",
            "implementation": "Sonarr",
            "fields": [],
        },
    ):
        try:
            validate_prowlarr_application_redacted(
                bad_app, "Sonarr", "Sonarr", ["app-secret-1"]
            )
        except AssertionError:
            pass
        else:
            raise AssertionError(f"expected AssertionError for {bad_app}")

    validate_retired_app_sync_error(
        {"error": "external application sync is retired; use zero-hop internal sync"},
        ["app-secret-1"],
    )
    for bad_err in (
        {"error": ""},
        {"error": "unexpected internal failure"},
        {"error": "external application sync is retired: app-secret-1"},
    ):
        try:
            validate_retired_app_sync_error(bad_err, ["app-secret-1"])
        except AssertionError:
            pass
        else:
            raise AssertionError(f"expected AssertionError for {bad_err}")

    with tempfile.TemporaryDirectory(prefix="monarr-ret-selftest-db-") as tmp:
        root = Path(tmp)
        db_path = root / "monarr.db"
        movie_root = root / "movies"
        movie_root.mkdir(mode=0o700, parents=True, exist_ok=True)
        conn = sqlite3.connect(os.fspath(db_path))
        conn.executescript(
            """
            CREATE TABLE catalog_items (
                id TEXT PRIMARY KEY, kind TEXT NOT NULL, title TEXT NOT NULL, year INTEGER,
                external_id TEXT, monitored INTEGER NOT NULL DEFAULT 1,
                quality_profile TEXT NOT NULL DEFAULT 'default', root_path TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'wanted', metadata_json TEXT NOT NULL DEFAULT '{}',
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE media_files (
                id TEXT PRIMARY KEY, catalog_item_id TEXT NOT NULL, path TEXT NOT NULL UNIQUE,
                size_bytes INTEGER NOT NULL, dev INTEGER NOT NULL DEFAULT 0,
                ino INTEGER NOT NULL DEFAULT 0, quality_label TEXT NOT NULL DEFAULT '',
                score INTEGER NOT NULL DEFAULT 0, source_info_hash TEXT, imported_at TEXT NOT NULL
            );
            CREATE TABLE usenet_jobs (
                info_hash TEXT PRIMARY KEY, instance_id TEXT NOT NULL, checkpoint TEXT,
                generation TEXT, manifest TEXT, removed INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE external_usenet_submissions (
                instance_id TEXT NOT NULL, info_hash TEXT NOT NULL, generation TEXT NOT NULL,
                binding_id TEXT, driver TEXT, marker TEXT, category TEXT, nzb_sha256 TEXT,
                remote_id TEXT, state TEXT NOT NULL, reason TEXT, updated_at TEXT NOT NULL,
                PRIMARY KEY (instance_id, info_hash, generation)
            );
            CREATE TABLE transfer_bindings (
                id TEXT PRIMARY KEY, info_hash TEXT NOT NULL, catalog_item_id TEXT NOT NULL,
                node_ids_json TEXT NOT NULL DEFAULT '[]', indexer_id TEXT,
                release_title TEXT NOT NULL, grab_score INTEGER,
                grab_explanation_json TEXT NOT NULL DEFAULT '{}',
                state TEXT NOT NULL DEFAULT 'snatched', hnr_protected INTEGER NOT NULL DEFAULT 0,
                blocklisted INTEGER NOT NULL DEFAULT 0, blocklist_reason TEXT,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                grab_cf_score INTEGER NOT NULL DEFAULT 0, attempt_id TEXT NOT NULL DEFAULT ''
            );
            """
        )
        conn.commit()
        conn.close()
        retired_hash = "b" * 40
        seed_retired_predecessor_incomplete_job(db_path, movie_root, retired_hash)
        assert_retired_job_quarantined(db_path, movie_root, retired_hash)

        # Negative check: reassigning to 'usenet' must trip assert_retired_job_quarantined.
        conn = sqlite3.connect(os.fspath(db_path))
        conn.execute("UPDATE usenet_jobs SET instance_id = 'usenet' WHERE info_hash = ?", (retired_hash,))
        conn.commit()
        conn.close()
        try:
            assert_retired_job_quarantined(db_path, movie_root, retired_hash)
        except AssertionError:
            pass
        else:
            raise AssertionError("expected AssertionError when retired job reassigned to 'usenet'")

        xml_nzb = _build_lifecycle_nzb([("Test.mkv", "self@example.invalid", b"abc")])
        assert b"<nzb " in xml_nzb and b"self@example.invalid" in xml_nzb
        assert _sha256(b"abc") == hashlib.sha256(b"abc").hexdigest()

    print("PASS retired_clients_self_test", flush=True)


def _sha256(data):
    return hashlib.sha256(data).hexdigest()


def _build_lifecycle_nzb(items):
    files = []
    for name, mid, data in items:
        files.append(
            f'<file poster="fixture@example.invalid" date="1700000000" '
            f'subject="&quot;{escape(name)}&quot; yEnc (1/1)">'
            f"<groups><group>alt.binaries.test</group></groups><segments>"
            f'<segment number="1" bytes="{len(data)}">{escape(mid)}</segment>'
            f"</segments></file>"
        )
    return (
        '<?xml version="1.0"?>'
        '<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">'
        + "".join(files)
        + "</nzb>"
    ).encode("utf-8")


class _LoopbackNntpHandler(socketserver.StreamRequestHandler):
    def handle(self):
        srv = self.server.provider
        write = self.wfile.write
        flush = self.wfile.flush
        try:
            write(b"200 fixture ready\r\n")
            flush()
            for raw_line in self.rfile:
                parts = raw_line.strip().split()
                if not parts:
                    continue
                cmd = parts[0].upper()
                args = parts[1:]
                if cmd == b"QUIT":
                    write(b"205 Bye\r\n")
                    flush()
                    return
                if cmd == b"AUTHINFO" and len(args) >= 2:
                    if args[0].upper() == b"USER":
                        write(b"381 password\r\n")
                    else:
                        write(b"281 ok\r\n")
                    flush()
                    continue
                if cmd == b"CAPABILITIES":
                    write(b"101 Capabilities:\r\nVERSION 2\r\nREADER\r\n.\r\n")
                    flush()
                    continue
                if cmd == b"GROUP" and args:
                    write(b"211 1 1 1 " + args[0] + b"\r\n")
                    flush()
                    continue
                if cmd == b"BODY":
                    aid = args[0] if len(args) == 1 else b""
                    mode, payload = srv.next_body(aid)
                    if mode == "ok":
                        write(b"222 0 " + aid + b" body\r\n" + payload + b".\r\n")
                        flush()
                    elif mode == "hold_then_ok":
                        body_bytes, entered_ev, release_ev = payload
                        entered_ev.set()
                        if not release_ev.wait(timeout=15.0):
                            return
                        write(b"222 0 " + aid + b" body\r\n" + body_bytes + b".\r\n")
                        flush()
                    else:
                        write(b"430 absent\r\n")
                        flush()
                    continue
                if cmd in (b"DATE", b"MODE"):
                    write(b"111 20261214000000\r\n" if cmd == b"DATE" else b"200 ok\r\n")
                    flush()
                    continue
                write(b"500 unsupported\r\n")
                flush()
        except OSError:
            pass


class _LoopbackNntpServer:
    def __init__(self, fault):
        self.fault = fault
        self._lock = threading.Lock()
        self._rules = {}
        self._counts = {}
        srv = socketserver.ThreadingTCPServer((vb.HOST, 0), _LoopbackNntpHandler)
        srv.daemon_threads = True
        srv.provider = self
        self._srv = srv
        self.port = srv.server_address[1]
        self._thread = threading.Thread(target=srv.serve_forever, daemon=True)
        self._thread.start()

    def set_rules(self, rules):
        with self._lock:
            self._rules = dict(rules)

    def count(self, aid):
        with self._lock:
            return self._counts.get(aid, 0)

    def next_body(self, aid):
        with self._lock:
            self._counts[aid] = self._counts.get(aid, 0) + 1
            rule = self._rules.get(aid)
            if rule is None:
                self.fault.set()
                return ("430", b"")
            mode = rule[0]
            if mode == "forbid":
                self.fault.set()
                return ("430", b"")
            if mode == "hold_then_ok":
                return ("hold_then_ok", (rule[1], rule[2], rule[3]))
            return (mode, rule[1])

    def close(self):
        self._srv.shutdown()
        self._srv.server_close()
        self._thread.join(timeout=2.0)


def _append_native_usenet_toml(
    cfg_path,
    nntp_port,
    nntp_user,
    nntp_pass,
    *,
    compat_key=None,
    compat_export_dir=None,
):
    extra = [
        "",
        "[clients]",
        'default_backend="usenet"',
        "sync_interval_secs=2",
        "",
        "[[usenet.servers]]",
        'name="native-primary"',
        f'host="{vb.HOST}"',
        f"port={nntp_port}",
        "use_tls=false",
        f'username="{toml_escape(nntp_user)}"',
        f'password="{toml_escape(nntp_pass)}"',
        "connections=1",
        "priority=0",
    ]
    if compat_key is not None:
        extra.extend(
            [
                "",
                "[web.usenet_compat]",
                "enabled=true",
                "writable=true",
                "verified_handoff=false",
                f'api_key="{toml_escape(compat_key)}"',
                'categories=["tv","movies"]',
            ]
        )
        if compat_export_dir is not None:
            extra.extend(
                [
                    "",
                    "[web.usenet_compat.nzbget_export]",
                    f'directory="{toml_escape(compat_export_dir)}"',
                    'client_root="/imports/nzbget"',
                ]
            )
    with open(cfg_path, "a", encoding="utf-8") as fh:
        fh.write("\n".join(extra) + "\n")
    os.chmod(cfg_path, 0o600)


def _assert_reload_and_dispatch_isolation(
    port,
    auth_token,
    secrets_and_paths,
    sink,
    nzb_b64,
    *,
    retired_ids,
    context,
):
    # Invalid config reload attempts against retired queues/defaults fail closed.
    bad_patch_secret = f"patch-bad-{secrets.token_hex(8)}"
    secrets_and_paths.append(bad_patch_secret)
    for bad_id in retired_ids:
        bearer_json(
            port,
            "PATCH",
            "/api/v1/config",
            auth_token,
            secrets_and_paths,
            payload={
                "usenet": {
                    "queues": [
                        {
                            "id": bad_id,
                            "enabled": True,
                            "driver": "nzbget" if "nzb" in bad_id else "sabnzbd",
                            "url": sink.url,
                            "password": bad_patch_secret,
                        }
                    ]
                }
            },
            expected=(400,),
        )
        bearer_json(
            port,
            "PATCH",
            "/api/v1/config",
            auth_token,
            secrets_and_paths,
            payload={"usenet": {"default_instance": bad_id}},
            expected=(400,),
        )

    # Valid non-usenet hot-reload succeeds without touching retired paths.
    reloaded, _ = bearer_json(
        port,
        "PATCH",
        "/api/v1/config",
        auth_token,
        secrets_and_paths,
        payload={"clients": {"sync_interval_secs": 3}},
        expected=(200,),
    )
    assert reloaded.get("clients", {}).get("sync_interval_secs") == 3
    sink.assert_zero_traffic(f"{context}: config reload")

    verify_routing_retired_backends_rejected(
        port, auth_token, secrets_and_paths, sink, f"{context}: routing reload"
    )

    # Retired dispatch targets must fail closed with zero sink calls.
    for target_id in (*retired_ids, "sabnzbd", "nzbget"):
        bearer_json(
            port,
            "POST",
            "/api/v1/transfers",
            auth_token,
            secrets_and_paths,
            payload={
                "nzb_base64": nzb_b64,
                "preferred_backend": "usenet",
                "instance_id": target_id,
            },
            expected=(400, 403, 404, 422),
        )
        bearer_json(
            port,
            "POST",
            "/api/v1/transfers",
            auth_token,
            secrets_and_paths,
            payload={
                "nzb_base64": nzb_b64,
                "preferred_backend": "usenet",
                "preferred_backend_name": target_id,
            },
            expected=(400, 403, 404, 422),
        )
    sink.assert_zero_traffic(f"{context}: blocked retired dispatch")

    created, _ = bearer_json(
        port,
        "POST",
        "/api/v1/transfers",
        auth_token,
        secrets_and_paths,
        payload={
            "nzb_base64": nzb_b64,
            "preferred_backend": "usenet",
            "category": "tv",
        },
        expected=(201,),
    )
    assert created.get("backend") == "usenet"
    assert created.get("instance_id") == "usenet"
    sink.assert_zero_traffic(f"{context}: native dispatch")
    return created


def verify_fresh_native_usenet_lifecycle(binary, sink):
    root, env, cwd = make_isolated_profile("monarr-ret-fresh-")
    active_children = []
    fault = threading.Event()
    proc = None
    try:
        db_path = root / "data" / "monarr.db"
        log_path = root / "daemon.log"
        auth_token = f"tok-{secrets.token_hex(16)}"
        sonarr_key = f"son-{secrets.token_hex(12)}"
        radarr_key = f"rad-{secrets.token_hex(12)}"
        nntp_user = f"nntp-u-{secrets.token_hex(8)}"
        nntp_pass = f"nntp-p-{secrets.token_hex(8)}"
        secrets_and_paths = [auth_token, sonarr_key, radarr_key, nntp_pass]

        items = [
            ("Fresh.Show.S01E01.part1.bin", "fresh1@fixture.invalid", b"fresh-part-one-11111"),
            ("Fresh.Show.S01E01.part2.bin", "fresh2@fixture.invalid", b"fresh-part-two-22222"),
        ]
        y_map = {mid: _yenc(data, name) for name, mid, data in items}
        nzb_b64 = base64.b64encode(_build_lifecycle_nzb(items)).decode("ascii")

        with ExitStack() as stack:
            nntp = _LoopbackNntpServer(fault)
            stack.callback(nntp.close)
            hold_entered = threading.Event()
            hold_release = threading.Event()
            nntp.set_rules(
                {
                    b"<fresh1@fixture.invalid>": ("ok", y_map["fresh1@fixture.invalid"]),
                    b"<fresh2@fixture.invalid>": (
                        "hold_then_ok",
                        y_map["fresh2@fixture.invalid"],
                        hold_entered,
                        hold_release,
                    ),
                }
            )

            port = vb.free_loopback_port()
            cfg_path = write_retired_clients_config(
                root,
                port,
                auth_token,
                sonarr_key,
                radarr_key,
                db_path,
                usenet_enabled=True,
                indexers_enabled=False,
                default_instance=None,
                usenet_queues=[],
            )
            _append_native_usenet_toml(cfg_path, nntp.port, nntp_user, nntp_pass)

            # Boot 1: startup -> reload -> native dispatch -> article progress -> clean shutdown mid-job.
            proc = boot_monarr_logged(binary, cfg_path, port, env, cwd, log_path, active_children)
            sink.assert_zero_traffic("fresh native startup")
            routing, _ = bearer_json(
                port, "GET", "/api/v1/transfers/routing", auth_token, secrets_and_paths
            )
            validate_routing_native_only(routing)

            _assert_reload_and_dispatch_isolation(
                port,
                auth_token,
                secrets_and_paths,
                sink,
                nzb_b64,
                retired_ids=("sab-retired", "nzbget-retired"),
                context="fresh native",
            )
            assert hold_entered.wait(timeout=15.0), "fresh2 NNTP hold never reached"
            vb.wait_for(
                lambda: any(
                    r.get("downloaded_bytes", 0) >= len(items[0][2])
                    for r in bearer_json(
                        port, "GET", "/api/v1/transfers", auth_token, secrets_and_paths
                    )[0].get("transfers", [])
                ),
                timeout=10.0,
            )
            vb.stop_monarr(proc, active_children)
            proc = None
            hold_release.set()
            vb.assert_no_sqlite_sidecars(db_path, context="fresh native clean stop")
            chk_fresh = vb.query_sqlite_ro(
                db_path,
                "SELECT json_extract(checkpoint, '$.completed_segments') FROM usenet_jobs WHERE instance_id='usenet'",
            )
            assert len(chk_fresh) == 1 and json.loads(chk_fresh[0][0]) == [[0, 0]]

            # Boot 2: forbid fresh1 (no refetch), complete fresh2 -> clean shutdown.
            nntp.set_rules(
                {
                    b"<fresh1@fixture.invalid>": ("forbid", b""),
                    b"<fresh2@fixture.invalid>": ("ok", y_map["fresh2@fixture.invalid"]),
                }
            )
            port = vb.free_loopback_port()
            cfg_path = write_retired_clients_config(
                root,
                port,
                auth_token,
                sonarr_key,
                radarr_key,
                db_path,
                usenet_enabled=True,
                indexers_enabled=False,
                default_instance=None,
                usenet_queues=[],
            )
            _append_native_usenet_toml(cfg_path, nntp.port, nntp_user, nntp_pass)

            proc = boot_monarr_logged(binary, cfg_path, port, env, cwd, log_path, active_children)

            def _fresh_done():
                rows, _ = bearer_json(
                    port, "GET", "/api/v1/transfers", auth_token, secrets_and_paths
                )
                t = rows.get("transfers", [])
                return t[0] if len(t) == 1 and t[0].get("state") == "completed" else None

            vb.wait_for(_fresh_done, timeout=20.0)
            vb.stop_monarr(proc, active_children)
            proc = None

            assert not fault.is_set(), "fresh1 was refetched across restart!"
            assert nntp.count(b"<fresh1@fixture.invalid>") == 1
            assert nntp.count(b"<fresh2@fixture.invalid>") == 2
            dl_dir = root / "downloads" / "usenet"
            for fname, _, payload in items:
                found = list(dl_dir.rglob(fname))
                assert len(found) == 1 and _sha256(found[0].read_bytes()) == _sha256(payload)
            vb.assert_no_sqlite_sidecars(db_path, context="fresh native final shutdown")
            assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
            vb.assert_no_leaks(log_path.read_bytes(), secrets_and_paths)
            sink.assert_zero_traffic("fresh native full lifecycle")
            print("PASS fresh_native_usenet_lifecycle", flush=True)
    finally:
        if proc is not None and proc.poll() is None:
            vb.stop_monarr(proc, active_children)
        for child in list(active_children):
            vb.stop_monarr(child, active_children)
        vb.cleanup_tempdir(root)


def verify_upgraded_retired_clients_full_lifecycle(binary, sink):
    root, env, cwd = make_isolated_profile("monarr-ret-upg-")
    active_children = []
    fault = threading.Event()
    proc = None
    try:
        db_path = root / "data" / "monarr.db"
        log_path = root / "daemon.log"
        movie_root = root / "movies"
        dl_root = root / "downloads"
        auth_token = f"tok-{secrets.token_hex(16)}"
        sonarr_key = f"son-{secrets.token_hex(12)}"
        radarr_key = f"rad-{secrets.token_hex(12)}"
        compat_key = f"cmp-{secrets.token_hex(12)}"
        sab_key = f"sab-{secrets.token_hex(12)}"
        sab_pw = f"sabpw-{secrets.token_hex(12)}"
        nzb_key = f"nzb-{secrets.token_hex(12)}"
        nzb_pw = f"nzbpw-{secrets.token_hex(12)}"
        nntp_user = f"nntp-u-{secrets.token_hex(8)}"
        nntp_pass = f"nntp-p-{secrets.token_hex(8)}"
        secrets_and_paths = [
            auth_token,
            sonarr_key,
            radarr_key,
            compat_key,
            sab_key,
            sab_pw,
            nzb_key,
            nzb_pw,
            nntp_pass,
        ]

        compat_export_dir = root / "compat_export"
        compat_export_dir.mkdir(mode=0o700)
        os.chmod(compat_export_dir, 0o700)

        items = [
            ("Upgraded.Show.S01E01.part1.bin", "upg1@fixture.invalid", b"upg-part-one-11111"),
            ("Upgraded.Show.S01E01.part2.bin", "upg2@fixture.invalid", b"upg-part-two-22222"),
        ]
        y_map = {mid: _yenc(data, name) for name, mid, data in items}
        nzb_b64 = base64.b64encode(_build_lifecycle_nzb(items)).decode("ascii")

        with ExitStack() as stack:
            nntp = _LoopbackNntpServer(fault)
            stack.callback(nntp.close)
            port = vb.free_loopback_port()
            queues = [
                {
                    "id": "sab-old",
                    "enabled": False,
                    "driver": "sabnzbd",
                    "url": sink.url,
                    "api_key": sab_key,
                    "password": sab_pw,
                },
                {
                    "id": "nzbget-old",
                    "enabled": False,
                    "driver": "nzbget",
                    "url": sink.url,
                    "api_key": nzb_key,
                    "password": nzb_pw,
                },
            ]
            cfg_path = write_retired_clients_config(
                root,
                port,
                auth_token,
                sonarr_key,
                radarr_key,
                db_path,
                usenet_enabled=True,
                indexers_enabled=False,
                default_instance="usenet",
                usenet_queues=queues,
            )
            _append_native_usenet_toml(
                cfg_path,
                nntp.port,
                nntp_user,
                nntp_pass,
                compat_key=compat_key,
                compat_export_dir=compat_export_dir,
            )

            # Boot 0: initialize schema cleanly before offline migration/seeding.
            proc = boot_monarr_logged(binary, cfg_path, port, env, cwd, log_path, active_children)
            vb.stop_monarr(proc, active_children)
            proc = None
            vb.assert_no_sqlite_sidecars(db_path, context="upgraded schema init")

            sab_hash = "c" * 40
            nzb_hash = "d" * 40
            seed_retired_predecessor_incomplete_job(
                db_path,
                movie_root,
                sab_hash,
                instance_id="sab-old",
                binding_id="bind-retired-sab-old",
            )
            conn = sqlite3.connect(os.fspath(db_path))
            try:
                conn.execute(
                    """
                    INSERT INTO catalog_items(
                        id, kind, title, year, external_id, monitored,
                        quality_profile, root_path, status, metadata_json, created_at, updated_at
                    ) VALUES ('radarr:99902', 'movie', 'Retired NZBGet Movie', 2024, NULL, 1, 'HD-1080p', ?, 'wanted', '{"tmdb_id":99902}', '2026-12-01T00:05:00Z', '2026-12-01T00:05:00Z')
                    """,
                    (str(movie_root / "Retired NZBGet Movie (2024)"),),
                )
                conn.execute(
                    """
                    INSERT INTO usenet_jobs(info_hash, instance_id, checkpoint, generation, manifest, removed, updated_at)
                    VALUES (?, 'nzbget-old', '{"driver":"nzbget","remote_id":42}', '2026-12-01T00:00:00Z', '{"files":["Retired.NZBGet.Movie.mkv"]}', 0, '2026-12-01T00:05:00Z')
                    """,
                    (nzb_hash,),
                )
                conn.execute(
                    """
                    INSERT INTO external_usenet_submissions(
                        instance_id, info_hash, generation, binding_id, driver,
                        marker, category, nzb_sha256, remote_id, state, reason, updated_at
                    ) VALUES ('nzbget-old', ?, '2026-12-01T00:00:00Z', 'bind-retired-nzbget-old', 'nzbget', NULL, 'movies', NULL, '42', 'accepted', NULL, '2026-12-01T00:05:00Z')
                    """,
                    (nzb_hash,),
                )
                conn.execute(
                    """
                    INSERT INTO transfer_bindings(
                        id, info_hash, catalog_item_id, node_ids_json, indexer_id, release_title,
                        grab_score, grab_explanation_json, state, hnr_protected, blocklisted,
                        blocklist_reason, created_at, updated_at, grab_cf_score, attempt_id
                    ) VALUES ('bind-retired-nzbget-old', ?, 'radarr:99902', '[]', 'nzbgeek', 'Retired.NZBGet.Movie.2024.1080p.WEB-DL-GRP',
                              100, '{}', 'completed', 0, 0, NULL, '2026-12-01T00:05:00Z', '2026-12-01T00:05:00Z', 0, '')
                    """,
                    (nzb_hash,),
                )
                conn.commit()
                conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            finally:
                conn.close()

            # Legacy unverified scratch + offline transition exports + W13 compat export artifact.
            sab_scratch = dl_root / "sabnzbd" / "retired_unverified.mkv"
            sab_scratch.parent.mkdir(mode=0o700, exist_ok=True)
            sab_scratch_bytes = b"quarantined-sab-scratch-bytes"
            sab_scratch.write_bytes(sab_scratch_bytes)
            os.chmod(sab_scratch, 0o600)

            exports_dir = root / "data" / "transition" / "exports"
            exports_dir.mkdir(parents=True, mode=0o700, exist_ok=True)
            export_toml = exports_dir / "upgraded.toml"
            export_manifest = exports_dir / "offline_manifest.json"
            export_toml_bytes = b"# preserved transition export\n"
            export_manifest_bytes = b'{"format":"monarr.offline_export.v1","sab":"sab-old","nzbget":"nzbget-old"}\n'
            export_toml.write_bytes(export_toml_bytes)
            export_manifest.write_bytes(export_manifest_bytes)
            os.chmod(export_toml, 0o600)
            os.chmod(export_manifest, 0o600)

            compat_marker = compat_export_dir / "compat-export-marker.json"
            compat_marker_bytes = b'{"w13_compat":"separate-boundary"}\n'
            compat_marker.write_bytes(compat_marker_bytes)
            os.chmod(compat_marker, 0o600)

            # Boot 1: startup + reload + native dispatch + pause on upg2 -> clean shutdown.
            hold_entered = threading.Event()
            hold_release = threading.Event()
            nntp.set_rules(
                {
                    b"<upg1@fixture.invalid>": ("ok", y_map["upg1@fixture.invalid"]),
                    b"<upg2@fixture.invalid>": (
                        "hold_then_ok",
                        y_map["upg2@fixture.invalid"],
                        hold_entered,
                        hold_release,
                    ),
                }
            )
            proc = boot_monarr_logged(binary, cfg_path, port, env, cwd, log_path, active_children)
            sink.assert_zero_traffic("upgraded startup")

            transfers, _ = bearer_json(
                port, "GET", "/api/v1/transfers", auth_token, secrets_and_paths
            )
            assert transfers.get("transfers") == [], f"quarantined jobs surfaced: {transfers}"

            # W13 compat history must stay completely isolated from quarantined predecessor jobs.
            auth_basic = base64.b64encode(f"monarr:{compat_key}".encode()).decode("ascii")
            hst, hraw, _ = vb.raw_http(
                port,
                "POST",
                "/nzbget/jsonrpc",
                body=json.dumps({"id": "h1", "method": "history", "params": [False]}).encode(),
                headers={
                    "Authorization": f"Basic {auth_basic}",
                    "Content-Type": "application/json",
                },
            )
            assert hst == 200 and json.loads(hraw.decode("utf-8"))["result"] == []

            _assert_reload_and_dispatch_isolation(
                port,
                auth_token,
                secrets_and_paths,
                sink,
                nzb_b64,
                retired_ids=("sab-old", "nzbget-old"),
                context="upgraded retired",
            )
            assert hold_entered.wait(timeout=15.0), "upg2 NNTP hold never reached"
            vb.wait_for(
                lambda: any(
                    r.get("downloaded_bytes", 0) >= len(items[0][2])
                    for r in bearer_json(
                        port, "GET", "/api/v1/transfers", auth_token, secrets_and_paths
                    )[0].get("transfers", [])
                ),
                timeout=10.0,
            )
            vb.stop_monarr(proc, active_children)
            proc = None
            hold_release.set()
            vb.assert_no_sqlite_sidecars(db_path, context="upgraded pre-recovery stop")
            chk_upg = vb.query_sqlite_ro(
                db_path,
                "SELECT json_extract(checkpoint, '$.completed_segments') FROM usenet_jobs WHERE instance_id='usenet'",
            )
            assert len(chk_upg) == 1 and json.loads(chk_upg[0][0]) == [[0, 0]]

            # Boot 2: forbid upg1, resume & complete upg2, check everything preserved & shut down.
            nntp.set_rules(
                {
                    b"<upg1@fixture.invalid>": ("forbid", b""),
                    b"<upg2@fixture.invalid>": ("ok", y_map["upg2@fixture.invalid"]),
                }
            )
            proc = boot_monarr_logged(binary, cfg_path, port, env, cwd, log_path, active_children)

            def _upg_done():
                rows, _ = bearer_json(
                    port, "GET", "/api/v1/transfers", auth_token, secrets_and_paths
                )
                t = rows.get("transfers", [])
                if (
                    len(t) == 1
                    and t[0].get("state") == "completed"
                    and t[0].get("info_hash") not in (sab_hash, nzb_hash)
                ):
                    return t[0]
                return None

            _wait_res = vb.wait_for(_upg_done, timeout=20.0)
            assert _wait_res["instance_id"] == "usenet"
            vb.stop_monarr(proc, active_children)
            proc = None

            assert not fault.is_set(), "upg1 refetched on upgraded restart!"
            assert nntp.count(b"<upg1@fixture.invalid>") == 1
            assert nntp.count(b"<upg2@fixture.invalid>") == 2

            # Quarantined predecessors, scratch files, offline exports, and W13 compat artifact stay intact.
            rows = vb.query_sqlite_ro(
                db_path,
                "SELECT info_hash, instance_id, manifest IS NOT NULL, removed FROM usenet_jobs "
                "WHERE instance_id IN ('sab-old', 'nzbget-old') ORDER BY instance_id",
            )
            assert rows == [(nzb_hash, "nzbget-old", 1, 0), (sab_hash, "sab-old", 0, 0)]
            assert vb.query_sqlite_ro(
                db_path,
                "SELECT COUNT(*) FROM usenet_jobs WHERE instance_id = 'usenet'",
            ) == [(1,)]
            assert sab_scratch.read_bytes() == sab_scratch_bytes
            assert export_toml.read_bytes() == export_toml_bytes
            assert export_manifest.read_bytes() == export_manifest_bytes
            assert compat_marker.read_bytes() == compat_marker_bytes

            vb.assert_no_sqlite_sidecars(db_path, context="upgraded final shutdown")
            assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
            vb.assert_no_leaks(log_path.read_bytes(), secrets_and_paths)
            sink.assert_zero_traffic("upgraded retired full lifecycle")
            print("PASS upgraded_retired_clients_full_lifecycle", flush=True)
    finally:
        if proc is not None and proc.poll() is None:
            vb.stop_monarr(proc, active_children)
        for child in list(active_children):
            vb.stop_monarr(child, active_children)
        vb.cleanup_tempdir(root)


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    os.umask(0o077)
    if args.self_test:
        run_self_tests()
        return 0
    binary = vb.validate_environment(args.binary)
    with LoopbackTrafficSink() as sink:
        verify_enabled_legacy_queue_rejected(binary, sink)
        verify_retired_default_instance_rejected(binary)
        verify_native_usenet_with_disabled_legacy_queue(binary, sink)
        verify_legacy_arr_sync_no_traffic(binary, sink)
        verify_retired_predecessor_incomplete_job_quarantined(binary, sink)
        verify_fresh_native_usenet_lifecycle(binary, sink)
        verify_upgraded_retired_clients_full_lifecycle(binary, sink)
    print("ALL RETIRED CLIENT VERIFICATION CHECKS PASSED", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
