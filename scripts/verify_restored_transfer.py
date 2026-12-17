#!/usr/bin/env python3
"""Offline P17-C TV restore + accepted remote writer verification trial.

Exercises a real ``monarr`` daemon against a loopback qBittorrent v2 + Torznab
fixture across an offline snapshot and restore boundary:
  1. Isolated private ``0700`` temp directories, isolated ``HOME``, private
     vault key file (``MONARR_VAULT_KEY_FILE``), and loopback-only HTTP.
  2. Initial boot with TV + Torznab + qBittorrent enabled: creates TV library
     item + E01/E02 nodes, grabs a synthetic TV pack torrent, and captures the
     ``monarr-...`` owner tag while the fixture holds the transfer pending.
  3. Cleanly stops and checkpoints the daemon, snapshots the pending DB and
     sealed config (``db snapshot``), atomically moves the original profile
     aside, and restores a private copy (``db restore-snapshot``) verifying
     exact prior config bytes and sealed vault record preservation.
  4. Disables indexing and new automation in the restored config, marks the
     loopback transfer completed, and boots twice sequentially on the restored
     DB (never two writers): observes single import of E01/E02, zero new adds
     or duplicate attempts, and intact input bytes + file identity.

Usage:
    python3 scripts/verify_restored_transfer.py --binary /absolute/path/to/monarr
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import io
import json
import os
import secrets
import socket
import sqlite3
import sys
import tempfile
import time
import urllib.parse
from pathlib import Path
from typing import Any
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_arr_backup as vab  # noqa: E402
import verify_integrity_search as vis  # noqa: E402
import verify_offline_snapshot as vos  # noqa: E402
import verify_reader_import as vri  # noqa: E402
import verify_torrent_archive as vta  # noqa: E402
import verify_transfer_duties as vtd  # noqa: E402
import verify_transfer_interruption as vti  # noqa: E402
import verify_transfer_notifications as vtn  # noqa: E402
import verify_transfer_return as vtr  # noqa: E402
import verify_transfer_shadow as vts  # noqa: E402


PACK_TITLE = "Night.Ferry.S01.1080p.WEB-DL-GRP"
E1_NAME = "Night.Ferry.S01E01.1080p.WEB-DL.mkv"
E2_NAME = "Night.Ferry.S01E02.1080p.WEB-DL.mkv"
NEIGHBOR_NAME = "Unrelated.Neighbor.S01E03.1080p.WEB-DL.mkv"


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify Monarr P17-C TV snapshot/restore with pending accepted transfer."
    )
    parser.add_argument(
        "--binary",
        required=True,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--shadow",
        action="store_true",
        help=(
            "Opt-in: after interactive search and before the grab, stop the original "
            "daemon, run isolated P18-C TV shadow dry-run equivalence, and restart "
            "the original daemon before grabbing."
        ),
    )
    parser.add_argument(
        "--return-binary",
        default=None,
        help=(
            "Opt-in: absolute path to a prior-version compatible monarr executable "
            "to run the second post-restore boot (P18-C/D handback)."
        ),
    )
    parser.add_argument(
        "--restore-fault",
        action="store_true",
        help=(
            "Opt-in: after original unavailability and before normal restore, inject "
            "damaged sealed config and damaged SQLite faults into private snapshot "
            "copies and verify fail-closed behavior."
        ),
    )
    parser.add_argument(
        "--lost-notification",
        action="store_true",
        help=(
            "Opt-in: enable P18-D lost-import notification receiver on restored boots "
            "only, verifying single delivery on boot 1 and no retry on boot 2."
        ),
    )
    parser.add_argument(
        "--cold-return",
        action="store_true",
        help=(
            "Opt-in: requires --lost-notification and --return-binary; after boot 1 "
            "graceful stop, checkpoint, and receipt verification, snapshot completed+held "
            "state and restore offline to a fresh root before boot 2."
        ),
    )
    parser.add_argument(
        "--preserve-duties",
        action="store_true",
        help=(
            "Opt-in: seed synthetic protected tracker policy and pending strike timer "
            "on the quiescent source DB before snapshot and verify disabled guardian "
            "plus intact duties before boot 1, after boot 1, and after boot 2."
        ),
    )
    parser.add_argument(
        "--changed-source",
        action="store_true",
        help=(
            "Opt-in: after boot 1 stop/restore and before boot 2 return, mutate one byte "
            "of a completed seed in disposable source_dir (replacing its inode via sibling "
            "temp+os.replace) and verify boot 2 does not reimport or alter source/target."
        ),
    )
    args = parser.parse_args(argv)
    if args.cold_return and (not args.lost_notification or args.return_binary is None):
        parser.error("--cold-return requires --lost-notification and --return-binary")
    return args


def _validate_return_binary(return_binary_arg: str) -> str:
    candidate = Path(return_binary_arg)
    if not candidate.is_absolute():
        raise SystemExit("--return-binary must be an absolute path")
    if not candidate.exists() or not candidate.is_file():
        raise SystemExit("--return-binary must point to an existing regular file")
    if not os.access(candidate, os.X_OK):
        raise SystemExit("--return-binary must be executable")
    return str(candidate.resolve())


def _build_boot2_context(
    *,
    binary: str,
    return_binary: str | None,
    base_env: dict[str, str],
) -> tuple[str, dict[str, str]]:
    if return_binary is None:
        return binary, base_env
    boot2_env = dict(base_env)
    boot2_env["MONARR_TEST_WORKER_BIN"] = return_binary
    assert boot2_env.get("MONARR_TEST_WORKER_BIN") == return_binary, (
        "MONARR_TEST_WORKER_BIN must match returning binary"
    )
    return return_binary, boot2_env


class _PendingAwareTorrentDict(dict):
    """Dict holding newly added torrents in downloading state until completed."""

    def __init__(self, fixture: PendingCompletionQbitFixture) -> None:
        super().__init__()
        self._fixture = fixture

    def __setitem__(self, key: str, value: dict[str, Any]) -> None:
        if not self._fixture.completed:
            row = dict(value)
            downloaded = self._fixture.total_size // 4
            row.update(
                {
                    "state": "downloading",
                    "progress": 0.25,
                    "downloaded": downloaded,
                    "amount_left": max(1, self._fixture.total_size - downloaded),
                    "dlspeed": 1024,
                    "completion_on": 0,
                    "seeding_time": 0,
                }
            )
            value = row
        super().__setitem__(key, value)
        self._fixture.rid += 1


class PendingCompletionQbitFixture(vta.LoopbackQbitTorznabFixture):
    """Loopback qBit + Torznab fixture that delays completion until mark_completed()."""

    def __init__(
        self,
        *,
        expected_username: str | None = None,
        expected_password: str | None = None,
        **kwargs: Any,
    ) -> None:
        super().__init__(**kwargs)
        self.expected_username = expected_username
        self.expected_password = expected_password
        self.completed = False
        self.login_calls = 0
        self.failed_login_calls = 0
        self.torrents = _PendingAwareTorrentDict(self)

    def _sync_maindata_payload(self, req_rid: int) -> dict[str, Any]:
        with self.lock:
            if req_rid == 0 or req_rid != self.rid:
                return {
                    "rid": self.rid,
                    "full_update": True,
                    "torrents": {h: dict(r) for h, r in self.torrents.items()},
                    "categories": {"tv": {"name": "tv", "savePath": self.save_path}},
                    "tags": sorted(
                        {
                            t.strip()
                            for r in self.torrents.values()
                            for t in r.get("tags", "").split(",")
                            if t.strip()
                        }
                    ),
                    "server_state": {
                        "dl_info_speed": 0,
                        "up_info_speed": 0,
                        "dl_rate_limit": 0,
                        "up_rate_limit": 0,
                    },
                }
            return {"rid": self.rid, "full_update": False}

    def start(self) -> None:
        super().start()
        assert self._server is not None
        parent = self
        base_handler = self._server.RequestHandlerClass

        class AuthValidatingHandler(base_handler):  # type: ignore[valid-type, misc]
            def _has_valid_session(self) -> bool:
                if parent.expected_password is None:
                    return True
                cookie = self.headers.get("Cookie", "")
                return "SID=loopback-session" in [
                    part.strip() for part in cookie.split(";") if part.strip()
                ]

            def do_GET(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                path = parsed.path
                if path.startswith("/api/v2/") and not self._has_valid_session():
                    return self.send_bytes(403, b"Forbidden", "text/plain")
                if path == "/api/v2/sync/maindata":
                    params = urllib.parse.parse_qs(parsed.query, keep_blank_values=True)
                    req_rid = int((params.get("rid", ["0"])[0] or "0"))
                    return self.send_json(200, parent._sync_maindata_payload(req_rid))
                return super().do_GET()

            def do_POST(self) -> None:
                path = urllib.parse.urlsplit(self.path).path
                if path == "/api/v2/auth/login" and parent.expected_password is not None:
                    size = int(self.headers.get("Content-Length", "0"))
                    body = self.rfile.read(size) if size > 0 else b""
                    form = urllib.parse.parse_qs(
                        body.decode("utf-8", errors="replace"),
                        keep_blank_values=True,
                    )
                    pw = form.get("password", [""])[0] or ""
                    user = form.get("username", [""])[0] or ""
                    pw_ok = pw == parent.expected_password
                    user_ok = (
                        parent.expected_username is None or user == parent.expected_username
                    )
                    with parent.lock:
                        if pw_ok and user_ok:
                            parent.login_calls += 1
                        else:
                            parent.failed_login_calls += 1
                    if pw_ok and user_ok:
                        return self.send_bytes(
                            200,
                            b"Ok.",
                            "text/plain",
                            (("Set-Cookie", "SID=loopback-session; path=/"),),
                        )
                    return self.send_bytes(403, b"Fails.", "text/plain")
                if path.startswith("/api/v2/") and not self._has_valid_session():
                    return self.send_bytes(403, b"Forbidden", "text/plain")
                return super().do_POST()

        self._server.RequestHandlerClass = AuthValidatingHandler

    def _files_payload(self) -> list[dict[str, Any]]:
        rows = super()._files_payload()
        if not self.completed:
            for row in rows:
                row["progress"] = 0.25
        return rows

    def mark_completed(self) -> None:
        with self.lock:
            self.completed = True
            row = self.torrents.get(self.info_hash)
            if row is not None:
                now_ts = int(time.time())
                row.update(
                    {
                        "state": "stalledUP",
                        "progress": 1.0,
                        "downloaded": self.total_size,
                        "amount_left": 0,
                        "dlspeed": 0,
                        "completion_on": now_ts,
                        "seeding_time": 60,
                    }
                )
            self.rid += 1


def redact_text(text: str, sensitive_items: list[str]) -> str:
    redacted = text
    for item in sorted((s for s in sensitive_items if s), key=len, reverse=True):
        redacted = redacted.replace(item, "<redacted>")
    return redacted


def _non_root_secrets(secrets_and_paths: list[str], root_dir: Path) -> list[str]:
    """Return all sensitive strings except the sandbox root prefix itself."""
    root_str = str(root_dir)
    return [item for item in secrets_and_paths if item and item != root_str]


def _validate_confined_file_path(
    raw_path: Any,
    *,
    expected_root_path: Path,
    label: str,
) -> None:
    assert isinstance(raw_path, str) and raw_path.strip(), (
        f"{label}: expected non-empty string file path"
    )
    file_path = Path(raw_path)
    assert file_path.is_absolute(), f"{label}: file path must be absolute"
    assert ".." not in file_path.parts, f"{label}: file path must not contain traversal segments"
    assert not file_path.is_symlink(), f"{label}: file path must not be a symlink"
    expected_root = expected_root_path.resolve()
    resolved_file = file_path.resolve()
    assert expected_root in resolved_file.parents, (
        f"{label}: file path escaped expected tv_root directory"
    )


def validate_privileged_library_item_response(
    raw_bytes: bytes,
    *,
    expected_root_path: Path,
    secrets_and_paths: list[str],
    pre_removal_secrets: list[str],
    label: str = "library_item",
) -> dict[str, Any]:
    """Validate exact root_path on a privileged library item response, then scan remaining data."""
    vab.assert_no_leaks(raw_bytes, pre_removal_secrets)
    obj = json.loads(raw_bytes.decode("utf-8"))
    assert isinstance(obj, dict), f"{label}: expected JSON object in library item response"
    assert "root_path" in obj, f"{label}: privileged library item response missing root_path"
    raw_root_path = obj.get("root_path")
    assert isinstance(raw_root_path, str) and raw_root_path == str(expected_root_path), (
        f"{label}: unexpected root_path={raw_root_path!r}, expected exact {str(expected_root_path)!r}"
    )
    sanitized = {k: v for k, v in obj.items() if k != "root_path"}
    vab.assert_no_leaks(json.dumps(sanitized).encode("utf-8"), secrets_and_paths)
    return obj


def validate_privileged_library_list_response(
    raw_bytes: bytes,
    *,
    expected_root_path: Path,
    secrets_and_paths: list[str],
    pre_removal_secrets: list[str],
    label: str = "library_list",
) -> dict[str, Any]:
    """Validate exact root_path on each item in GET /api/v1/library, then scan remaining data."""
    vab.assert_no_leaks(raw_bytes, pre_removal_secrets)
    obj = json.loads(raw_bytes.decode("utf-8"))
    assert isinstance(obj, dict), f"{label}: expected JSON object in library list response"
    items = obj.get("items")
    assert isinstance(items, list), f"{label}: expected items list in library list response"
    sanitized_items: list[Any] = []
    for idx, item in enumerate(items):
        assert isinstance(item, dict), f"{label}: library item[{idx}] is not a JSON object"
        assert "root_path" in item, f"{label}: library item[{idx}] missing root_path"
        raw_root_path = item.get("root_path")
        assert isinstance(raw_root_path, str) and raw_root_path == str(expected_root_path), (
            f"{label}: library item[{idx}] unexpected root_path={raw_root_path!r}, "
            f"expected exact {str(expected_root_path)!r}"
        )
        sanitized_items.append({k: v for k, v in item.items() if k != "root_path"})
    sanitized = dict(obj)
    sanitized["items"] = sanitized_items
    vab.assert_no_leaks(json.dumps(sanitized).encode("utf-8"), secrets_and_paths)
    return obj


def validate_privileged_provenance_response(
    raw_bytes: bytes,
    *,
    expected_root_path: Path,
    secrets_and_paths: list[str],
    pre_removal_secrets: list[str],
    expected_save_path: Path | None = None,
    label: str = "provenance",
) -> dict[str, Any]:
    """Validate authorized item.root_path, files[*].path, and transfers[*].live_transfer in provenance, then scan remaining data."""
    vab.assert_no_leaks(raw_bytes, pre_removal_secrets)
    obj = json.loads(raw_bytes.decode("utf-8"))
    assert isinstance(obj, dict), f"{label}: expected JSON object in provenance response"
    sanitized = dict(obj)

    item = obj.get("item")
    if isinstance(item, dict) and "root_path" in item:
        raw_root_path = item.get("root_path")
        assert isinstance(raw_root_path, str) and raw_root_path == str(expected_root_path), (
            f"{label}: provenance item unexpected root_path={raw_root_path!r}, "
            f"expected exact {str(expected_root_path)!r}"
        )
        sanitized["item"] = {k: v for k, v in item.items() if k != "root_path"}

    files_list = obj.get("files")
    if files_list is not None:
        assert isinstance(files_list, list), f"{label}: provenance files must be a list"
        sanitized_files: list[Any] = []
        for idx, fobj in enumerate(files_list):
            assert isinstance(fobj, dict), f"{label}: provenance files[{idx}] must be a JSON object"
            assert "path" in fobj, f"{label}: provenance files[{idx}] missing path"
            _validate_confined_file_path(
                fobj.get("path"),
                expected_root_path=expected_root_path,
                label=f"{label} files[{idx}]",
            )
            sanitized_files.append({k: v for k, v in fobj.items() if k != "path"})
        sanitized["files"] = sanitized_files

    transfers_list = obj.get("transfers")
    if transfers_list is not None:
        assert isinstance(transfers_list, list), f"{label}: provenance transfers must be a list"
        sanitized_transfers: list[Any] = []
        for idx, tobj in enumerate(transfers_list):
            assert isinstance(tobj, dict), (
                f"{label}: provenance transfers[{idx}] must be a JSON object"
            )
            sanitized_tobj = dict(tobj)
            live_transfer = tobj.get("live_transfer")
            if live_transfer is not None:
                assert expected_save_path is not None, (
                    f"{label}: expected_save_path required to validate provenance "
                    f"transfers[{idx}].live_transfer"
                )
                sanitized_tobj["live_transfer"] = _validate_and_sanitize_live_transfer(
                    live_transfer,
                    expected_save_path=expected_save_path,
                    label=f"{label}: provenance transfers[{idx}].live_transfer",
                )
            sanitized_transfers.append(sanitized_tobj)
        sanitized["transfers"] = sanitized_transfers

    vab.assert_no_leaks(json.dumps(sanitized).encode("utf-8"), secrets_and_paths)
    return obj


def validate_privileged_interactive_search_response(
    raw_bytes: bytes,
    *,
    expected_root_path: Path,
    secrets_and_paths: list[str],
    pre_removal_secrets: list[str],
    expected_queried_indexers: tuple[str, ...] | list[str] | None = ("fixture",),
    label: str = "interactive_search",
) -> dict[str, Any]:
    """Validate authorized item.root_path in interactive-search, then scan remaining data."""
    vab.assert_no_leaks(raw_bytes, pre_removal_secrets)
    obj = json.loads(raw_bytes.decode("utf-8"))
    assert isinstance(obj, dict), f"{label}: expected JSON object in interactive-search response"
    item = obj.get("item")
    assert isinstance(item, dict), f"{label}: interactive-search response missing item object"
    validate_privileged_library_item_response(
        json.dumps(item).encode("utf-8"),
        expected_root_path=expected_root_path,
        secrets_and_paths=secrets_and_paths,
        pre_removal_secrets=pre_removal_secrets,
        label=f"{label}.item",
    )
    if expected_queried_indexers is not None:
        queried = obj.get("queried_indexers")
        assert queried == list(expected_queried_indexers), (
            f"{label}: unexpected queried_indexers={queried!r}, "
            f"expected {list(expected_queried_indexers)!r}"
        )
        errors = obj.get("errors")
        assert not errors, f"{label}: interactive-search returned errors={errors!r}"
    sanitized = {k: v for k, v in obj.items() if k != "item"}
    vab.assert_no_leaks(json.dumps(sanitized).encode("utf-8"), secrets_and_paths)
    return obj


def _validate_confined_transfer_path(
    raw_path: Any,
    *,
    expected_save_path: Path,
    label: str,
    allow_relative: bool = False,
) -> None:
    assert isinstance(raw_path, str) and raw_path.strip(), (
        f"{label}: expected non-empty string transfer path"
    )
    path = Path(raw_path)
    assert ".." not in path.parts, f"{label}: transfer path must not contain traversal segments"
    if not path.is_absolute():
        assert allow_relative, f"{label}: transfer path must be absolute"
        assert path.parts, f"{label}: transfer path must not be empty"
        path = expected_save_path / path
    assert not path.is_symlink(), f"{label}: transfer path must not be a symlink"
    expected_root = expected_save_path.resolve()
    resolved = path.resolve()
    assert resolved == expected_root or expected_root in resolved.parents, (
        f"{label}: transfer path escaped expected source_dir"
    )


def _validate_and_sanitize_live_transfer(
    row: Any,
    *,
    expected_save_path: Path,
    label: str,
) -> dict[str, Any]:
    """Validate authorized path fields on a single live transfer and strip only those path fields."""
    assert isinstance(row, dict), f"{label} is not a JSON object"
    assert "save_path" in row, f"{label} missing save_path"
    raw_save_path = row.get("save_path")
    assert isinstance(raw_save_path, str) and raw_save_path == str(expected_save_path), (
        f"{label} unexpected save_path={raw_save_path!r}, "
        f"expected exact {str(expected_save_path)!r}"
    )
    for key in ("root_path", "content_path", "download_path"):
        if row.get(key) is not None:
            _validate_confined_transfer_path(
                row.get(key),
                expected_save_path=expected_save_path,
                label=f"{label}.{key}",
            )
    allowed_path_keys = ("save_path", "root_path", "content_path", "download_path")
    sanitized_row = {k: v for k, v in row.items() if k not in allowed_path_keys}
    files_list = row.get("files")
    if files_list is not None:
        assert isinstance(files_list, list), f"{label}.files must be a list"
        sanitized_files: list[Any] = []
        for fidx, fobj in enumerate(files_list):
            assert isinstance(fobj, dict), f"{label}.files[{fidx}] must be a JSON object"
            assert "path" in fobj, f"{label}.files[{fidx}] missing path"
            _validate_confined_transfer_path(
                fobj.get("path"),
                expected_save_path=expected_save_path,
                label=f"{label}.files[{fidx}].path",
                allow_relative=True,
            )
            sanitized_files.append({k: v for k, v in fobj.items() if k != "path"})
        sanitized_row["files"] = sanitized_files
    return sanitized_row


def validate_privileged_transfers_response(
    raw_bytes: bytes,
    *,
    expected_save_path: Path,
    secrets_and_paths: list[str],
    pre_removal_secrets: list[str],
    label: str = "transfers",
) -> dict[str, Any]:
    """Validate authorized transfer path fields under source_dir, then scan remaining data."""
    vab.assert_no_leaks(raw_bytes, pre_removal_secrets)
    obj = json.loads(raw_bytes.decode("utf-8"))
    assert isinstance(obj, dict), f"{label}: expected JSON object in transfers response"
    transfers = obj.get("transfers")
    assert isinstance(transfers, list), f"{label}: expected transfers list in transfers response"
    sanitized_transfers = [
        _validate_and_sanitize_live_transfer(
            row,
            expected_save_path=expected_save_path,
            label=f"{label}: transfers[{idx}]",
        )
        for idx, row in enumerate(transfers)
    ]
    sanitized = dict(obj)
    sanitized["transfers"] = sanitized_transfers
    vab.assert_no_leaks(json.dumps(sanitized).encode("utf-8"), secrets_and_paths)
    return obj


def privileged_api_json(
    port: int,
    method: str,
    path: str,
    auth_token: str,
    secrets_and_paths: list[str],
    *,
    validator: Any,
    payload: dict[str, Any] | None = None,
    expected: tuple[int, ...] = (200,),
) -> Any:
    headers: dict[str, str] = {"Authorization": f"Bearer {auth_token}"}
    body: bytes | None = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(payload).encode("utf-8")
    status, data, _ = vab.raw_http(port, method, path, body=body, headers=headers)
    if status not in expected:
        vab.assert_no_leaks(data, secrets_and_paths)
        raise AssertionError(f"{method} {path} returned HTTP {status}, expected {expected}")
    return validator(data)


def assert_tv_library_statuses(
    port: int,
    auth_token: str,
    *,
    expected_root_path: Path,
    secrets_and_paths: list[str],
    pre_removal_secrets: list[str],
    expected_statuses: dict[str, str],
    label: str,
) -> None:
    resp = privileged_api_json(
        port,
        "GET",
        "/api/v1/library",
        auth_token,
        secrets_and_paths,
        validator=lambda raw: validate_privileged_library_list_response(
            raw,
            expected_root_path=expected_root_path,
            secrets_and_paths=secrets_and_paths,
            pre_removal_secrets=pre_removal_secrets,
            label=label,
        ),
        expected=(200,),
    )
    by_id = {item.get("id"): item for item in resp["items"]}
    for item_id, expected_status in expected_statuses.items():
        item = by_id.get(item_id)
        assert item is not None, f"{label}: missing library item {item_id}"
        actual_status = item.get("status")
        assert actual_status == expected_status, (
            f"{label}: library item {item_id} status={actual_status!r}, expected {expected_status!r}"
        )


def _write_config(
    cfg_path: Path,
    *,
    data_dir: Path,
    db_path: Path,
    source_dir: Path,
    tv_root: Path,
    movie_root: Path,
    music_root: Path,
    book_root: Path,
    usenet_dir: Path,
    staging_dir: Path,
    web_port: int,
    auth_token: str,
    fixture_port: int | None = None,
    include_clients_and_indexers: bool = True,
) -> None:
    assert vab.HOST == "127.0.0.1", f"non-loopback HOST refused: {vab.HOST}"
    enable_active = "true" if include_clients_and_indexers else "false"
    sections = [
        f"""[general]
instance_name = "restored-transfer-verify"
data_dir = {json.dumps(str(data_dir))}
db_path = {json.dumps(str(db_path))}
shutdown_timeout_secs = 5
log_level = "warn"
log_json = false
lock_runtime_mutations = false

[modules]
indexers = {enable_active}
bt_external = {enable_active}
usenet = false
media_tv = {enable_active}
media_movies = false
media_subtitles = false
media_feeds = false
music_catalog = false
crossseed = false
guardian = false
racer = false
transcode = false
integrity = false
collections = false
policy_sync = false
requests = false
retention = false
notifications = false
live_tv = false
horizon = false
mediaserver = false
plex = false
web = {enable_active}
mcp = false

[globe]
auto_detect_wan_home = false

[web]
bind_addr = "{vab.HOST}:{web_port}"
auth_token = {json.dumps(auth_token)}
auth_bypass_local_lan = false
enable_ui = false
enable_mcp_http = false
enable_sonarr_compat = false
enable_radarr_compat = false
enable_torznab_proxy = false
enable_seerr_compat = false
enable_requests_portal = false""",
    ]
    if include_clients_and_indexers:
        assert fixture_port is not None, "fixture_port required when clients/indexers enabled"
        sections.append(
            f"""[clients]
default_backend = "qbittorrent"
sync_interval_secs = 1
auto_reannounce_unregistered = false
enable_delta_sync = true

[clients.qbittorrent]
id = "origin"
url = "http://{vab.HOST}:{fixture_port}"
username = "loopback"
password = "${{secret:qbit.password}}"
read_only = false
tuner_enabled = false"""
        )
    media_client_lines = (
        'tv_download_category = "tv"\ntv_torrent_instance = "origin"\n'
        if include_clients_and_indexers
        else ""
    )
    sections.append(
        f"""[storage]
download_roots = [{json.dumps(str(source_dir))}]
media_roots = [{json.dumps(str(tv_root))}]
staging_dir = {json.dumps(str(staging_dir))}
import_mode = "copy"

[media]
tv_root = {json.dumps(str(tv_root))}
movie_root = {json.dumps(str(movie_root))}
music_root = {json.dumps(str(music_root))}
book_root = {json.dumps(str(book_root))}
{media_client_lines}auto_import_on_complete = {enable_active}
tv_automation_enabled = false
movie_automation_enabled = false
metadata_backfill_enabled = false

[usenet]
download_dir = {json.dumps(str(usenet_dir))}

[usenet.processing]
enabled = false"""
    )
    if include_clients_and_indexers:
        assert fixture_port is not None
        sections.append(
            f"""[[indexers]]
id = "fixture"
name = "Loopback Torznab"
kind = "torznab"
url = "http://{vab.HOST}:{fixture_port}/api"
ignore_env_proxy = true"""
        )
    cfg_path.write_text("\n\n".join(sections) + "\n", encoding="utf-8")
    os.chmod(cfg_path, 0o600)


def write_vault_provision_config(
    cfg_path: Path,
    *,
    data_dir: Path,
    db_path: Path,
    source_dir: Path,
    tv_root: Path,
    movie_root: Path,
    music_root: Path,
    book_root: Path,
    usenet_dir: Path,
    staging_dir: Path,
    auth_token: str,
) -> None:
    """Write a private offline-only config with no clients/indexers for vault provisioning."""
    _write_config(
        cfg_path,
        data_dir=data_dir,
        db_path=db_path,
        source_dir=source_dir,
        tv_root=tv_root,
        movie_root=movie_root,
        music_root=music_root,
        book_root=book_root,
        usenet_dir=usenet_dir,
        staging_dir=staging_dir,
        web_port=0,
        auth_token=auth_token,
        include_clients_and_indexers=False,
    )


def write_source_config(
    cfg_path: Path,
    *,
    data_dir: Path,
    db_path: Path,
    source_dir: Path,
    tv_root: Path,
    movie_root: Path,
    music_root: Path,
    book_root: Path,
    usenet_dir: Path,
    staging_dir: Path,
    web_port: int,
    fixture_port: int,
    auth_token: str,
) -> None:
    _write_config(
        cfg_path,
        data_dir=data_dir,
        db_path=db_path,
        source_dir=source_dir,
        tv_root=tv_root,
        movie_root=movie_root,
        music_root=music_root,
        book_root=book_root,
        usenet_dir=usenet_dir,
        staging_dir=staging_dir,
        web_port=web_port,
        auth_token=auth_token,
        fixture_port=fixture_port,
        include_clients_and_indexers=True,
    )


def _repoint_restored_config(
    recovered_cfg_bytes: bytes,
    *,
    stale_dirs: tuple[Path, ...] | list[Path],
    rest_data_dir: Path,
    rest_db_path: Path,
    bind_addr: str,
    notification_config_block: str | None = None,
    expect_notifications: bool = False,
    require_arr_notifications: bool = False,
) -> bytes:
    """Repoint a recovered config to a target DB/data dir with indexing/automation disabled."""
    assert bind_addr.startswith("127.0.0.1:"), f"non-loopback bind_addr refused: {bind_addr}"
    want_notifications = expect_notifications or (notification_config_block is not None)
    lines = recovered_cfg_bytes.decode("utf-8").splitlines()
    out_lines: list[str] = []
    section: str | None = None
    replaced: set[tuple[str, str]] = set()

    for line in lines:
        stripped = line.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            section = stripped[1:-1].strip()
            out_lines.append(line)
            continue

        if "=" in line and not stripped.startswith("#"):
            key = line.split("=", 1)[0].strip()
            if section == "general" and key == "data_dir":
                out_lines.append(f"data_dir = {json.dumps(str(rest_data_dir))}")
                replaced.add(("general", "data_dir"))
                continue
            if section == "general" and key == "db_path":
                out_lines.append(f"db_path = {json.dumps(str(rest_db_path))}")
                replaced.add(("general", "db_path"))
                continue
            if section == "modules" and key == "indexers":
                out_lines.append("indexers = false")
                replaced.add(("modules", "indexers"))
                continue
            if (
                section == "modules"
                and key == "notifications"
                and want_notifications
            ):
                out_lines.append("notifications = true")
                replaced.add(("modules", "notifications"))
                continue
            if section == "web":
                if key == "bind_addr":
                    out_lines.append(f'bind_addr = "{bind_addr}"')
                    replaced.add(("web", "bind_addr"))
                    continue
                if key == "auth_bypass_local_lan":
                    assert stripped == "auth_bypass_local_lan = false"
                if key == "enable_mcp_http":
                    assert stripped == "enable_mcp_http = false"
            if section == "media" and key in (
                "tv_automation_enabled",
                "movie_automation_enabled",
                "metadata_backfill_enabled",
            ):
                out_lines.append(f"{key} = false")
                replaced.add(("media", key))
                continue

        out_lines.append(line)

    expected_keys = {
        ("general", "data_dir"),
        ("general", "db_path"),
        ("modules", "indexers"),
        ("web", "bind_addr"),
        ("media", "tv_automation_enabled"),
        ("media", "movie_automation_enabled"),
        ("media", "metadata_backfill_enabled"),
    }
    if want_notifications:
        expected_keys.add(("modules", "notifications"))
    assert replaced == expected_keys, f"missing config keys during repoint: {expected_keys - replaced}"

    new_text = "\n".join(out_lines) + "\n"
    if notification_config_block is not None:
        assert notification_config_block.startswith("\n"), (
            "notification_config_block must have a leading newline"
        )
        block = (
            notification_config_block
            if notification_config_block.endswith("\n")
            else f"{notification_config_block}\n"
        )
        new_text = f"{new_text}{block}"
    for stale_dir in stale_dirs:
        assert str(stale_dir) not in new_text, (
            f"restored config still references stale directory: {stale_dir}"
        )
    if sys.version_info >= (3, 11):
        import tomllib

        parsed = tomllib.loads(new_text)
        assert parsed["general"]["data_dir"] == str(rest_data_dir)
        assert parsed["general"]["db_path"] == str(rest_db_path)
        assert parsed["modules"]["indexers"] is False
        assert parsed["modules"]["notifications"] is want_notifications
        assert parsed["modules"]["bt_external"] is True
        assert parsed["modules"]["media_tv"] is True
        assert parsed["modules"]["web"] is True
        assert parsed["media"]["auto_import_on_complete"] is True
        assert parsed["media"]["tv_automation_enabled"] is False
        assert parsed["media"]["movie_automation_enabled"] is False
        assert parsed["media"]["metadata_backfill_enabled"] is False
        assert parsed["web"]["bind_addr"] == bind_addr
        assert parsed["clients"]["qbittorrent"]["password"] == "${secret:qbit.password}"
        assert [idx.get("id") for idx in parsed.get("indexers", [])] == ["fixture"]
        for idx in parsed.get("indexers", []):
            assert str(idx.get("url", "")).startswith("http://127.0.0.1:")
            assert idx.get("ignore_env_proxy") is True
        if require_arr_notifications and want_notifications:
            arr_notif = (parsed.get("arr") or {}).get("notifications")
            assert isinstance(arr_notif, dict), "rebased config missing [arr.notifications]"
            channels = arr_notif.get("channels")
            assert isinstance(channels, list) and len(channels) == 1, (
                f"rebased config expected 1 notification channel, got {channels!r}"
            )
            assert channels[0].get("name") == vtn.CHANNEL_NAME, (
                f"rebased config unexpected notification channel {channels[0]!r}"
            )
    return new_text.encode("utf-8")


def build_restored_config(
    recovered_cfg_bytes: bytes,
    *,
    src_profile_dir: Path,
    rest_data_dir: Path,
    rest_db_path: Path,
    bind_addr: str,
    notification_config_block: str | None = None,
) -> bytes:
    """Repoint recovered config to the restored DB/data dir with indexing/automation disabled."""
    return _repoint_restored_config(
        recovered_cfg_bytes,
        stale_dirs=(src_profile_dir,),
        rest_data_dir=rest_data_dir,
        rest_db_path=rest_db_path,
        bind_addr=bind_addr,
        notification_config_block=notification_config_block,
    )


def rebase_cold_return_config(
    recovered_cfg_bytes: bytes,
    *,
    stale_dirs: tuple[Path, ...] | list[Path],
    rest_data_dir: Path,
    rest_db_path: Path,
    bind_addr: str,
    expect_notifications: bool = False,
) -> bytes:
    """Rebase the second recovered cold-return config without duplicating notification tables."""
    return _repoint_restored_config(
        recovered_cfg_bytes,
        stale_dirs=stale_dirs,
        rest_data_dir=rest_data_dir,
        rest_db_path=rest_db_path,
        bind_addr=bind_addr,
        notification_config_block=None,
        expect_notifications=expect_notifications,
        require_arr_notifications=expect_notifications,
    )


def assert_tv_provenance(
    prov_obj: dict[str, Any],
    *,
    tv_id: str,
    info_hash: str,
    expected_node_shas: dict[str, str],
    label: str,
) -> dict[str, str]:
    item_obj = prov_obj.get("item") or {}
    assert item_obj.get("id") == tv_id and item_obj.get("status") == "available", (
        f"{label}: expected TV item available, got status={item_obj.get('status')!r}"
    )
    node_statuses = {
        n.get("id"): n.get("status")
        for n in (prov_obj.get("nodes") or [])
        if isinstance(n, dict)
    }
    assert node_statuses == {"episode-1": "available", "episode-2": "available"}, (
        f"{label}: unexpected node statuses {node_statuses!r}"
    )
    files_list = prov_obj.get("files") or []
    assert len(files_list) == 2, f"{label}: expected 2 provenance files, got {len(files_list)}"
    files_by_id: dict[str, dict[str, Any]] = {}
    for fobj in files_list:
        fid = fobj.get("media_file_id")
        assert isinstance(fid, str) and fid, f"{label}: missing media_file_id"
        assert (fobj.get("source_info_hash") or "").lower() == info_hash, (
            f"{label}: provenance file source_info_hash mismatch"
        )
        files_by_id[fid] = fobj
    assert len(files_by_id) == 2, f"{label}: duplicate media_file_id in provenance"

    node_to_fid: dict[str, str] = {}
    for bobj in prov_obj.get("file_bindings") or []:
        if not isinstance(bobj, dict):
            continue
        if (bobj.get("info_hash") or "").lower() != info_hash:
            continue
        assert bobj.get("catalog_item_id") == tv_id, f"{label}: file_binding catalog_item_id mismatch"
        assert bobj.get("imported_at") is not None, f"{label}: file_binding missing imported_at"
        nid = bobj.get("catalog_node_id")
        fid = bobj.get("media_file_id")
        assert nid in expected_node_shas and fid in files_by_id, (
            f"{label}: invalid file_binding node/file mapping"
        )
        node_to_fid[nid] = fid
    assert set(node_to_fid) == {"episode-1", "episode-2"} and len(set(node_to_fid.values())) == 2, (
        f"{label}: incomplete E01/E02 provenance node mapping"
    )
    for nid, exp_sha in expected_node_shas.items():
        fpath = Path(files_by_id[node_to_fid[nid]]["path"])
        assert fpath.is_file() and vab.sha256_file(fpath) == exp_sha, (
            f"{label}: {nid} digest mismatch via provenance"
        )
    return node_to_fid


def assert_pending_sqlite_state(
    db_path: Path,
    *,
    tv_id: str,
    job_id: str,
    info_hash: str,
    label: str,
) -> None:
    assert vos.query_sqlite_ro(
        db_path, "SELECT status FROM catalog_items WHERE id=?", (tv_id,)
    ) == [("wanted",)], f"{label}: expected wanted catalog_items before completion"
    assert vos.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM media_files") == [(0,)], (
        f"{label}: expected 0 media_files while transfer pending"
    )
    attempt_rows = vos.query_sqlite_ro(
        db_path,
        "SELECT job_id, driver, instance_id, lower(info_hash), remote_id, generation, "
        "explicit_owner, accepted_at, ended_at FROM torrent_attempts WHERE lower(info_hash)=?",
        (info_hash,),
    )
    assert len(attempt_rows) == 1, f"{label}: expected 1 torrent_attempts row, got {len(attempt_rows)}"
    db_job_id, drv, inst, db_hash, remote_id, gen, exp_owner, acc_at, end_at = attempt_rows[0]
    assert (
        db_job_id == job_id
        and drv == "qbittorrent"
        and inst == "origin"
        and db_hash == info_hash
        and isinstance(remote_id, str)
        and remote_id.lower() == info_hash
        and gen == 1
        and exp_owner == 1
        and acc_at is not None
        and end_at is None
    ), f"{label}: pending torrent_attempts owner/acceptance mismatch"

    binding_rows = vos.query_sqlite_ro(
        db_path,
        "SELECT state, attempt_id FROM transfer_bindings "
        "WHERE id=? AND lower(info_hash)=? AND catalog_item_id=? AND release_title=?",
        (job_id, info_hash, tv_id, PACK_TITLE),
    )
    assert len(binding_rows) == 1, f"{label}: expected 1 pending transfer_bindings row"
    state, attempt_id = binding_rows[0]
    assert state in ("snatched", "downloading") and attempt_id == job_id, (
        f"{label}: unexpected pending transfer_bindings state={state!r}"
    )


def assert_completed_sqlite_state(
    db_path: Path,
    *,
    tv_id: str,
    job_id: str,
    info_hash: str,
    expected_node_shas: dict[str, str],
    prov_ids: list[str],
    node_to_file: dict[str, str],
    label: str,
) -> None:
    assert vos.query_sqlite_ro(
        db_path, "SELECT status FROM catalog_items WHERE id=?", (tv_id,)
    ) == [("available",)], f"{label}: catalog_items status mismatch"
    assert vos.query_sqlite_ro(
        db_path,
        "SELECT id, status FROM catalog_nodes WHERE catalog_item_id=? ORDER BY id",
        (tv_id,),
    ) == [("episode-1", "available"), ("episode-2", "available")], (
        f"{label}: catalog_nodes status mismatch"
    )
    assert vos.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM media_files") == [(2,)], (
        f"{label}: expected 2 total media_files"
    )
    mf_rows = vos.query_sqlite_ro(
        db_path,
        "SELECT id, catalog_item_id, lower(coalesce(source_info_hash, '')), superseded "
        "FROM media_files WHERE superseded=0 ORDER BY path",
    )
    assert len(mf_rows) == 2, f"{label}: expected 2 active media_files"
    assert sorted(r[0] for r in mf_rows) == prov_ids, (
        f"{label}: active media_files IDs mismatch provenance"
    )
    for _, cid, src_hash, sup in mf_rows:
        assert cid == tv_id and src_hash == info_hash and sup == 0, (
            f"{label}: media_files metadata mismatch"
        )
    detail_rows = vos.query_sqlite_ro(
        db_path,
        "SELECT f.id, f.path, d.node_ids_json FROM media_files f "
        "JOIN media_file_details d ON d.media_file_id=f.id "
        "WHERE f.superseded=0 ORDER BY f.path",
    )
    assert len(detail_rows) == 2, f"{label}: expected 2 media_file_details rows"
    sql_node_to_fid: dict[str, str] = {}
    for fid, fpath_str, node_ids_json in detail_rows:
        nids = json.loads(node_ids_json)
        assert len(nids) == 1 and nids[0] in expected_node_shas, f"{label}: unexpected node_ids_json"
        nid = nids[0]
        assert vab.sha256_file(Path(fpath_str)) == expected_node_shas[nid], (
            f"{label}: SQL file digest mismatch for {nid}"
        )
        sql_node_to_fid[nid] = fid
    assert sql_node_to_fid == node_to_file, f"{label}: media_file_details mapping mismatch"

    tfb_rows = vos.query_sqlite_ro(
        db_path,
        "SELECT catalog_node_id, media_file_id FROM transfer_file_bindings "
        "WHERE lower(info_hash)=? ORDER BY file_index",
        (info_hash,),
    )
    assert len(tfb_rows) == 2 and dict(tfb_rows) == node_to_file, (
        f"{label}: transfer_file_bindings node mapping mismatch"
    )
    attempt_rows = vos.query_sqlite_ro(
        db_path,
        "SELECT job_id, driver, instance_id, lower(info_hash), generation, explicit_owner, "
        "accepted_at, ended_at FROM torrent_attempts",
    )
    assert len(attempt_rows) == 1, f"{label}: expected 1 total torrent_attempts row"
    db_job_id, drv, inst, db_hash, gen, exp_owner, acc_at, end_at = attempt_rows[0]
    assert (
        db_job_id == job_id
        and drv == "qbittorrent"
        and inst == "origin"
        and db_hash == info_hash
        and gen == 1
        and exp_owner == 1
        and acc_at is not None
        and end_at is None
    ), f"{label}: completed torrent_attempts mismatch"

    binding_rows = vos.query_sqlite_ro(
        db_path,
        "SELECT state, attempt_id FROM transfer_bindings WHERE id=? AND lower(info_hash)=?",
        (job_id, info_hash),
    )
    assert binding_rows == [("seeding", job_id)], (
        f"{label}: expected transfer_bindings state='seeding', got {binding_rows!r}"
    )
    assert vos.query_sqlite_ro(db_path, "SELECT 1 FROM transfer_recovery") == [], (
        f"{label}: transfer_recovery should be empty after completion"
    )


def assert_inputs_intact(seed_snapshots: dict[Path, tuple[bytes, str, int, int]]) -> None:
    for path, (exp_bytes, exp_sha, exp_dev, exp_ino) in seed_snapshots.items():
        vis.assert_source_unchanged(path, exp_bytes, exp_sha, exp_dev, exp_ino)


def mutate_completed_seed_in_source_dir(
    seed_path: Path,
    *,
    source_dir: Path,
    sandbox_root: Path,
    tv_root: Path,
    imported_before: dict[str, tuple[str, int, int]],
) -> tuple[bytes, str, int, int]:
    """Mutate one byte of a completed seed inside disposable source_dir only.

    Replaces the seed inode via sibling temp + os.replace so any hardlinked
    committed TV target remains unaffected, then verifies committed TV file
    SHAs and identities are unchanged.
    """
    resolved_root = sandbox_root.resolve()
    resolved_source = source_dir.resolve()
    resolved_tv = tv_root.resolve()
    assert resolved_root in resolved_source.parents, "source_dir must reside inside sandbox root"
    assert resolved_root in resolved_tv.parents, "tv_root must reside inside sandbox root"
    assert (
        resolved_source != resolved_tv
        and resolved_tv not in resolved_source.parents
        and resolved_source not in resolved_tv.parents
    ), "source_dir and tv_root must be disjoint"

    assert seed_path.is_absolute() and ".." not in seed_path.parts, (
        "seed_path must be an absolute normalized path"
    )
    assert seed_path.is_file() and not seed_path.is_symlink(), (
        f"seed_path must be a regular non-symlink file: {seed_path}"
    )
    resolved_seed = seed_path.resolve()
    assert resolved_source in resolved_seed.parents, (
        "seed_path must reside inside disposable source_dir"
    )
    assert resolved_tv not in resolved_seed.parents, "refusing to mutate inside tv_root"

    orig_bytes = seed_path.read_bytes()
    assert len(orig_bytes) > 0, f"seed_path must be non-empty: {seed_path}"
    orig_sha = hashlib.sha256(orig_bytes).hexdigest()
    orig_st = os.stat(seed_path)

    buf = bytearray(orig_bytes)
    buf[-1] ^= 0x01
    mutated_bytes = bytes(buf)
    assert len(mutated_bytes) == len(orig_bytes) and mutated_bytes != orig_bytes

    fd, tmp_name = tempfile.mkstemp(prefix=".seed-mutate-", dir=str(seed_path.parent))
    tmp_path = Path(tmp_name)
    try:
        os.chmod(tmp_path, 0o600)
        with os.fdopen(fd, "wb") as fh:
            fh.write(mutated_bytes)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp_path, seed_path)
    except BaseException:
        with contextlib.suppress(OSError):
            tmp_path.unlink()
        raise

    new_snap = vta.snapshot_file(seed_path)
    new_bytes, new_sha, new_dev, new_ino = new_snap
    assert new_bytes == mutated_bytes and new_sha != orig_sha, (
        "mutated seed content/digest check failed"
    )
    assert (new_dev, new_ino) != (orig_st.st_dev, orig_st.st_ino), (
        "expected seed inode replacement via sibling temp + os.replace"
    )
    assert imported_before, "expected at least one committed TV file before source mutation"
    for tv_path_str, (exp_sha, exp_dev, exp_ino) in imported_before.items():
        tv_path = Path(tv_path_str)
        assert tv_path.is_file() and not tv_path.is_symlink(), (
            f"committed TV file missing or symlink after source mutation: {tv_path}"
        )
        assert vab.sha256_file(tv_path) == exp_sha, (
            f"committed TV file SHA affected by source mutation: {tv_path}"
        )
        tv_st = os.stat(tv_path)
        assert (tv_st.st_dev, tv_st.st_ino) == (exp_dev, exp_ino), (
            f"committed TV file identity affected by source mutation: {tv_path}"
        )
    return new_snap


def assert_quiescent_sqlite_integrity(db_path: Path, *, vault_secret: str, label: str) -> None:
    """Verify quiescent SQLite integrity, foreign keys, sidecar absence, and no plaintext secret."""
    vos.assert_no_sqlite_sidecars(db_path, context=f"{label} quiescent database")
    assert vos.query_sqlite_ro(db_path, "PRAGMA integrity_check") == [("ok",)], (
        f"{label}: SQLite PRAGMA integrity_check failed"
    )
    assert vos.query_sqlite_ro(db_path, "PRAGMA foreign_key_check") == [], (
        f"{label}: SQLite PRAGMA foreign_key_check reported violations"
    )
    assert vault_secret.encode("utf-8") not in db_path.read_bytes(), (
        f"{label}: database contains plaintext vault secret"
    )


def snapshot_attempt_and_hold_rows(
    db_path: Path,
) -> tuple[list[tuple[Any, ...]], list[tuple[Any, ...]]]:
    """Read quiescent torrent_attempts and transfer_resolution_holds rows for comparison."""
    attempts = vos.query_sqlite_ro(
        db_path,
        "SELECT job_id, driver, instance_id, lower(info_hash), remote_id, generation, "
        "explicit_owner, accepted_at, ended_at FROM torrent_attempts ORDER BY job_id, generation",
    )
    holds = vos.query_sqlite_ro(
        db_path,
        "SELECT source, row_key, reason FROM transfer_resolution_holds ORDER BY source, row_key",
    )
    return attempts, holds


def compare_attempts_and_holds(
    source_attempts: list[tuple[Any, ...]],
    source_holds: list[tuple[Any, ...]],
    restored_attempts: list[tuple[Any, ...]],
    restored_holds: list[tuple[Any, ...]],
    *,
    label: str,
) -> dict[str, int]:
    """Compare source vs restored attempt and hold rows and fail on any loss or drift."""
    attempt_loss = len(set(source_attempts) - set(restored_attempts))
    hold_loss = len(set(source_holds) - set(restored_holds))
    assert restored_attempts == source_attempts, (
        f"{label}: torrent_attempts mismatch between source and restored (loss={attempt_loss})"
    )
    assert restored_holds == source_holds, (
        f"{label}: transfer_resolution_holds mismatch between source and restored (loss={hold_loss})"
    )
    return {
        "source_attempts": len(source_attempts),
        "restored_attempts": len(restored_attempts),
        "source_holds": len(source_holds),
        "restored_holds": len(restored_holds),
        "loss_count": attempt_loss + hold_loss,
    }


def format_trial_measurements(
    *,
    snapshot_ms: float,
    restore_ms: float,
    first_file_verified_ms: float,
    restore_to_verified_ms: float,
    boot2_verified_ms: float,
    comparison: dict[str, int],
    verified_files: int,
    expected_files: int,
    secrets_and_paths: list[str],
    shadow_used: bool = False,
    return_used: bool = False,
    restore_fault: bool = False,
    lost_notification_used: bool = False,
    cold_return_used: bool = False,
    duties_preserved: bool = False,
    changed_source_used: bool = False,
) -> str:
    """Format concise non-sensitive monotonic timings, comparison counts, and measured loss."""
    file_loss = max(0, expected_files - verified_files)
    total_loss = comparison["loss_count"] + file_loss
    summary = (
        f"snapshot_ms={snapshot_ms:.1f} restore_ms={restore_ms:.1f} "
        f"first_file_verified_ms={first_file_verified_ms:.1f} "
        f"restore_to_verified_ms={restore_to_verified_ms:.1f} "
        f"boot2_verified_ms={boot2_verified_ms:.1f} "
        f"attempts={comparison['restored_attempts']}/{comparison['source_attempts']} "
        f"holds={comparison['restored_holds']}/{comparison['source_holds']} "
        f"files={verified_files}/{expected_files} "
        f"loss_count={total_loss} "
        f"shadow_used={str(shadow_used).lower()} "
        f"return_used={str(return_used).lower()} "
        f"restore_fault={str(restore_fault).lower()} "
        f"lost_notification_used={str(lost_notification_used).lower()} "
        f"cold_return_used={str(cold_return_used).lower()}"
    )
    if duties_preserved:
        summary = f"{summary} duties_preserved=true"
    if changed_source_used:
        summary = f"{summary} changed_source_used=true"
    vos.assert_no_leaks(summary, secrets_and_paths)
    return summary


def _wait_port_released(port: int, *, label: str, timeout: float = 10.0) -> None:
    """Wait until a loopback TCP port stops accepting connections."""
    assert vab.HOST == "127.0.0.1", f"non-loopback HOST refused: {vab.HOST}"
    deadline = time.monotonic() + timeout
    while True:
        try:
            with socket.create_connection((vab.HOST, port), timeout=0.5):
                pass
        except ConnectionRefusedError:
            return
        except TimeoutError:
            pass
        if time.monotonic() >= deadline:
            raise AssertionError(f"{label}: port {port} remained reachable after stop")
        time.sleep(0.05)


_assert_shadow_winner_equivalence = vts.assert_shadow_winner_equivalence


def _cleanup_active_children(active_children: list[Any]) -> None:
    """Best-effort cleanup of any remaining child processes in active_children."""
    for child in list(active_children):
        try:
            vab.stop_monarr(child, active_children)
        except Exception:
            try:
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=5)
            except Exception:
                pass
            if child in active_children:
                active_children.remove(child)


def verify_local_regressions() -> None:
    """Fast self-tests for pending fixture transitions, restored config, and redaction."""
    vts.verify_local_regressions()
    vti.verify_local_regressions()
    vtd.verify_local_regressions()
    if callable(getattr(vtr, "verify_local_regressions", None)):
        vtr.verify_local_regressions()
    if callable(getattr(vtn, "verify_local_regressions", None)):
        vtn.verify_local_regressions()
    default_args = parse_args(["--binary", "/bin/true"])
    assert (
        default_args.shadow is False
        and default_args.return_binary is None
        and default_args.restore_fault is False
        and default_args.lost_notification is False
        and default_args.cold_return is False
        and default_args.preserve_duties is False
        and default_args.changed_source is False
    )
    opt_args = parse_args(
        [
            "--binary",
            "/bin/true",
            "--shadow",
            "--return-binary",
            "/bin/echo",
            "--restore-fault",
            "--lost-notification",
            "--cold-return",
            "--preserve-duties",
            "--changed-source",
        ]
    )
    assert (
        opt_args.shadow is True
        and opt_args.return_binary == "/bin/echo"
        and opt_args.restore_fault is True
        and opt_args.lost_notification is True
        and opt_args.cold_return is True
        and opt_args.preserve_duties is True
        and opt_args.changed_source is True
    )
    for bad_cold_argv in (
        ["--binary", "/bin/true", "--cold-return"],
        ["--binary", "/bin/true", "--cold-return", "--lost-notification"],
        ["--binary", "/bin/true", "--cold-return", "--return-binary", "/bin/echo"],
    ):
        cold_exit_code: int | str | None = None
        stderr_buf = io.StringIO()
        try:
            with contextlib.redirect_stderr(stderr_buf):
                parse_args(bad_cold_argv)
        except SystemExit as exc:
            cold_exit_code = exc.code
        captured_err = stderr_buf.getvalue()
        assert cold_exit_code == 2, (
            f"expected parse_args exit code 2 for {bad_cold_argv!r}, got {cold_exit_code!r}"
        )
        assert "usage:" in captured_err, (
            f"expected argparse usage on stderr for {bad_cold_argv!r}"
        )
        assert "error: --cold-return requires --lost-notification and --return-binary" in captured_err, (
            f"expected --cold-return diagnostic on stderr for {bad_cold_argv!r}"
        )

    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as srv_sock:
        srv_sock.bind((vab.HOST, 0))
        srv_sock.listen(socket.SOMAXCONN)
        busy_port = srv_sock.getsockname()[1]
        busy_failed = False
        try:
            _wait_port_released(busy_port, label="reg_port_busy", timeout=0.2)
        except AssertionError:
            busy_failed = True
        assert busy_failed, "expected _wait_port_released to fail while port is listening"
    _wait_port_released(busy_port, label="reg_port_released", timeout=2.0)

    with mock.patch("socket.create_connection", side_effect=TimeoutError("timed out")):
        timeout_failed = False
        try:
            _wait_port_released(busy_port, label="reg_port_timeout", timeout=0.05)
        except AssertionError:
            timeout_failed = True
        assert timeout_failed, "expected _wait_port_released not to treat TimeoutError as released"

    with mock.patch("socket.create_connection", side_effect=PermissionError("unexpected")):
        oserr_failed = False
        try:
            _wait_port_released(busy_port, label="reg_port_oserr", timeout=0.05)
        except PermissionError:
            oserr_failed = True
        assert oserr_failed, "expected _wait_port_released not to treat unexpected OSError as released"

    with mock.patch(
        "socket.create_connection",
        side_effect=[TimeoutError("timed out"), ConnectionRefusedError("closed")],
    ):
        _wait_port_released(busy_port, label="reg_port_timeout_then_refused", timeout=1.0)

    sample_approved = {
        "candidate": {"title": PACK_TITLE},
        "target_node_ids": ["episode-1", "episode-2"],
        "policy_revision": "rev-1",
        "custom_format_score": 25,
        "explanation": {"total_score": 525},
    }
    sample_winner = {
        "catalog_item_id": "tv-1",
        "release_title": PACK_TITLE,
        "target_node_ids": ["episode-1", "episode-2"],
        "category": "tv",
        "policy_revision": "rev-1",
        "custom_format_score": 25,
        "total_score": 525,
    }
    _assert_shadow_winner_equivalence(
        sample_winner, approved=sample_approved, label="reg_shadow_winner_ok"
    )
    for bad_key in ("policy_revision", "custom_format_score", "total_score"):
        bad_winner = {k: v for k, v in sample_winner.items() if k != bad_key}
        winner_failed = False
        try:
            _assert_shadow_winner_equivalence(
                bad_winner, approved=sample_approved, label=f"reg_shadow_missing_{bad_key}"
            )
        except AssertionError:
            winner_failed = True
        assert winner_failed, f"expected rejection when shadow winner misses {bad_key}"

    with tempfile.TemporaryDirectory(prefix="monarr-p17c-restore-reg-") as raw_tmp:
        reg_root = Path(raw_tmp).resolve()
        os.chmod(reg_root, 0o700)
        src_profile = reg_root / "profile"
        rest_dir = reg_root / "restored"
        src_profile.mkdir(mode=0o700)
        rest_dir.mkdir(mode=0o700)

        e1 = vta.make_synthetic_mkv("reg-e1", 1024)
        e2 = vta.make_synthetic_mkv("reg-e2", 1024)
        torrent_bytes, info_hash = vta.build_pack_torrent(
            PACK_TITLE, [(E1_NAME, e1), (E2_NAME, e2)]
        )
        fixture = PendingCompletionQbitFixture(
            pack_title=PACK_TITLE,
            torrent_bytes=torrent_bytes,
            info_hash=info_hash,
            save_path=reg_root,
            file_entries=[(E1_NAME, len(e1)), (E2_NAME, len(e2))],
            expected_username="loopback",
            expected_password="reg-qbit-pass",
        )
        fixture.torrents[info_hash] = {"hash": info_hash, "state": "stalledUP", "progress": 1.0}
        assert fixture.torrents[info_hash]["state"] == "downloading"
        assert fixture.torrents[info_hash]["progress"] == 0.25
        assert fixture.torrents[info_hash]["amount_left"] > 0
        assert all(f["progress"] == 0.25 for f in fixture._files_payload())
        fixture.mark_completed()
        assert fixture.torrents[info_hash]["state"] == "stalledUP"
        assert fixture.torrents[info_hash]["progress"] == 1.0
        assert fixture.torrents[info_hash]["amount_left"] == 0
        assert all(f["progress"] == 1.0 for f in fixture._files_payload())

        fixture.start()
        try:
            st_unauth, _, _ = vab.raw_http(fixture.port, "GET", "/api/v2/app/version")
            assert st_unauth == 403, f"expected 403 without qBit session cookie, got {st_unauth}"
            st_bad_pw, _, _ = vab.raw_http(
                fixture.port,
                "POST",
                "/api/v2/auth/login",
                body=b"username=loopback&password=wrong-password",
                headers={"Content-Type": "application/x-www-form-urlencoded"},
            )
            assert st_bad_pw == 403, f"expected 403 on wrong qBit password, got {st_bad_pw}"
            assert fixture.failed_login_calls == 1 and fixture.login_calls == 0
            st_ok, _, hdrs_ok = vab.raw_http(
                fixture.port,
                "POST",
                "/api/v2/auth/login",
                body=b"username=loopback&password=reg-qbit-pass",
                headers={"Content-Type": "application/x-www-form-urlencoded"},
            )
            assert st_ok == 200 and "SID=loopback-session" in hdrs_ok.get("set-cookie", ""), (
                "expected 200 and SID cookie on valid qBit login"
            )
            assert fixture.login_calls == 1 and fixture.failed_login_calls == 1
            st_authed, ver_body, _ = vab.raw_http(
                fixture.port,
                "GET",
                "/api/v2/app/version",
                headers={"Cookie": "SID=loopback-session"},
            )
            assert st_authed == 200 and ver_body == b"v5.0.4"
        finally:
            fixture.stop()

        sync_fixture = PendingCompletionQbitFixture(
            pack_title=PACK_TITLE,
            torrent_bytes=torrent_bytes,
            info_hash=info_hash,
            save_path=reg_root,
            file_entries=[(E1_NAME, len(e1)), (E2_NAME, len(e2))],
            expected_username="loopback",
            expected_password="reg-qbit-pass",
        )
        sync_fixture.start()
        try:
            st_sync_unauth, _, _ = vab.raw_http(
                sync_fixture.port, "GET", "/api/v2/sync/maindata?rid=0"
            )
            assert st_sync_unauth == 403, (
                f"expected 403 for unauthenticated sync/maindata, got {st_sync_unauth}"
            )
            st_sync_login, _, _ = vab.raw_http(
                sync_fixture.port,
                "POST",
                "/api/v2/auth/login",
                body=b"username=loopback&password=reg-qbit-pass",
                headers={"Content-Type": "application/x-www-form-urlencoded"},
            )
            assert st_sync_login == 200
            cookie_hdr = {"Cookie": "SID=loopback-session"}

            st0, body0, _ = vab.raw_http(
                sync_fixture.port, "GET", "/api/v2/sync/maindata?rid=0", headers=cookie_hdr
            )
            assert st0 == 200
            snap0 = json.loads(body0.decode("utf-8"))
            assert snap0["full_update"] is True and snap0["torrents"] == {}
            rid0 = snap0["rid"]

            st_noop, body_noop, _ = vab.raw_http(
                sync_fixture.port,
                "GET",
                f"/api/v2/sync/maindata?rid={rid0}",
                headers=cookie_hdr,
            )
            assert st_noop == 200
            snap_noop = json.loads(body_noop.decode("utf-8"))
            assert snap_noop["full_update"] is False and "torrents" not in snap_noop

            boundary = "regboundary"
            add_body = (
                f"--{boundary}\r\n"
                'Content-Disposition: form-data; name="tags"\r\n\r\n'
                "monarr-reg-1\r\n"
                f"--{boundary}\r\n"
                'Content-Disposition: form-data; name="category"\r\n\r\n'
                "tv\r\n"
                f"--{boundary}--\r\n"
            ).encode("utf-8")
            st_add, _, _ = vab.raw_http(
                sync_fixture.port,
                "POST",
                "/api/v2/torrents/add",
                body=add_body,
                headers={
                    "Cookie": "SID=loopback-session",
                    "Content-Type": f"multipart/form-data; boundary={boundary}",
                },
            )
            assert st_add == 200
            assert sync_fixture.rid != rid0

            st1, body1, _ = vab.raw_http(
                sync_fixture.port,
                "GET",
                f"/api/v2/sync/maindata?rid={rid0}",
                headers=cookie_hdr,
            )
            assert st1 == 200
            snap1 = json.loads(body1.decode("utf-8"))
            assert snap1["full_update"] is True and snap1["rid"] == sync_fixture.rid
            assert info_hash in snap1["torrents"]
            assert snap1["torrents"][info_hash]["state"] == "downloading"
            assert snap1["torrents"][info_hash]["tags"] == "monarr-reg-1"
            rid1 = snap1["rid"]

            st1_same, body1_same, _ = vab.raw_http(
                sync_fixture.port,
                "GET",
                f"/api/v2/sync/maindata?rid={rid1}",
                headers=cookie_hdr,
            )
            assert st1_same == 200
            snap1_same = json.loads(body1_same.decode("utf-8"))
            assert snap1_same["full_update"] is False and "torrents" not in snap1_same

            sync_fixture.mark_completed()
            assert sync_fixture.rid != rid1
            st2, body2, _ = vab.raw_http(
                sync_fixture.port,
                "GET",
                f"/api/v2/sync/maindata?rid={rid1}",
                headers=cookie_hdr,
            )
            assert st2 == 200
            snap2 = json.loads(body2.decode("utf-8"))
            assert snap2["full_update"] is True and snap2["rid"] == sync_fixture.rid
            assert snap2["torrents"][info_hash]["state"] == "stalledUP"
            assert snap2["torrents"][info_hash]["progress"] == 1.0
        finally:
            sync_fixture.stop()

        provision_cfg = src_profile / "monarr.provision.toml"
        write_vault_provision_config(
            provision_cfg,
            data_dir=src_profile / "data",
            db_path=src_profile / "data" / "monarr.db",
            source_dir=reg_root / "source",
            tv_root=reg_root / "tv",
            movie_root=reg_root / "movies",
            music_root=reg_root / "music",
            book_root=reg_root / "books",
            usenet_dir=reg_root / "usenet",
            staging_dir=reg_root / "staging",
            auth_token="synth-token",
        )
        provision_text = provision_cfg.read_text(encoding="utf-8")
        assert "[clients" not in provision_text and "[[indexers]]" not in provision_text
        assert "bt_external = false" in provision_text and "indexers = false" in provision_text

        orig_cfg = src_profile / "monarr.toml"
        write_source_config(
            orig_cfg,
            data_dir=src_profile / "data",
            db_path=src_profile / "data" / "monarr.db",
            source_dir=reg_root / "source",
            tv_root=reg_root / "tv",
            movie_root=reg_root / "movies",
            music_root=reg_root / "music",
            book_root=reg_root / "books",
            usenet_dir=reg_root / "usenet",
            staging_dir=reg_root / "staging",
            web_port=41001,
            fixture_port=41002,
            auth_token="synth-token",
        )
        repointed = build_restored_config(
            orig_cfg.read_bytes(),
            src_profile_dir=src_profile,
            rest_data_dir=rest_dir / "data",
            rest_db_path=rest_dir / "monarr.db",
            bind_addr="127.0.0.1:41003",
        ).decode("utf-8")
        assert str(src_profile) not in repointed
        assert "indexers = false" in repointed
        assert "guardian = false" in repointed
        assert "notifications = false" in repointed
        assert "tv_automation_enabled = false" in repointed
        assert "movie_automation_enabled = false" in repointed
        assert "metadata_backfill_enabled = false" in repointed
        assert 'password = "${secret:qbit.password}"' in repointed
        assert "btn.api_key" not in repointed

        repointed_notif = build_restored_config(
            orig_cfg.read_bytes(),
            src_profile_dir=src_profile,
            rest_data_dir=rest_dir / "data",
            rest_db_path=rest_dir / "monarr.db",
            bind_addr="127.0.0.1:41003",
            notification_config_block="\n[notifications]\nenabled = true\n",
        ).decode("utf-8")
        assert str(src_profile) not in repointed_notif
        assert "notifications = true" in repointed_notif
        assert "\n\n[notifications]\nenabled = true\n" in repointed_notif

        arr_notif_block = (
            "\n[arr.notifications]\n"
            "dry_run = false\n"
            "max_retries = 1\n"
            "request_timeout_secs = 5\n"
            "allow_private_targets = false\n"
            "\n[[arr.notifications.channels]]\n"
            f'name = "{vtn.CHANNEL_NAME}"\n'
            'kind = "webhook"\n'
            'target = "http://127.0.0.1:41999/lost-import"\n'
            "enabled = true\n"
            "allow_local = true\n"
        )
        boot1_cfg_bytes = build_restored_config(
            orig_cfg.read_bytes(),
            src_profile_dir=src_profile,
            rest_data_dir=rest_dir / "data",
            rest_db_path=rest_dir / "monarr.db",
            bind_addr="127.0.0.1:41003",
            notification_config_block=arr_notif_block,
        )
        cold_rest_dir = reg_root / "cold-restored"
        cold_rest_dir.mkdir(mode=0o700)
        rebased_cold = rebase_cold_return_config(
            boot1_cfg_bytes,
            stale_dirs=(src_profile, rest_dir),
            rest_data_dir=cold_rest_dir / "data",
            rest_db_path=cold_rest_dir / "monarr.db",
            bind_addr="127.0.0.1:41004",
            expect_notifications=True,
        ).decode("utf-8")
        assert str(src_profile) not in rebased_cold
        assert str(rest_dir) not in rebased_cold
        assert str(cold_rest_dir / "data") in rebased_cold
        assert str(cold_rest_dir / "monarr.db") in rebased_cold
        assert 'bind_addr = "127.0.0.1:41004"' in rebased_cold
        assert "notifications = true" in rebased_cold

        stale_failed = False
        try:
            rebase_cold_return_config(
                boot1_cfg_bytes + f"\n# stale {rest_dir}\n".encode("utf-8"),
                stale_dirs=(src_profile, rest_dir),
                rest_data_dir=cold_rest_dir / "data",
                rest_db_path=cold_rest_dir / "monarr.db",
                bind_addr="127.0.0.1:41004",
                expect_notifications=True,
            )
        except AssertionError:
            stale_failed = True
        assert stale_failed, "expected rebase_cold_return_config to reject stale directory reference"

        redacted = redact_text(
            f"error at {src_profile}/monarr.db token=synth-token",
            ["synth-token", str(src_profile)],
        )
        assert "synth-token" not in redacted and str(src_profile) not in redacted

        reg_tv_root = reg_root / "tv"
        reg_other_dir = reg_root / "other"
        reg_tv_root.mkdir(mode=0o700)
        reg_other_dir.mkdir(mode=0o700)
        reg_db = reg_root / "monarr.db"
        reg_ep_file = reg_tv_root / E1_NAME
        reg_ep_file.write_bytes(e1)
        reg_escape_link = reg_tv_root / "escape.mkv"
        reg_escape_link.symlink_to(reg_other_dir / "secret.mkv")

        reg_secrets = ["synth-token", str(reg_root), str(reg_db)]
        reg_pre_removal = _non_root_secrets(reg_secrets, reg_root)
        assert reg_pre_removal == ["synth-token", str(reg_db)]

        valid_item_raw = json.dumps(
            {
                "id": "tv-1",
                "kind": "tv",
                "title": "Night Ferry",
                "root_path": str(reg_tv_root),
            }
        ).encode("utf-8")
        parsed_item = validate_privileged_library_item_response(
            valid_item_raw,
            expected_root_path=reg_tv_root,
            secrets_and_paths=reg_secrets,
            pre_removal_secrets=reg_pre_removal,
            label="reg_item_valid",
        )
        assert parsed_item["id"] == "tv-1" and parsed_item["root_path"] == str(reg_tv_root)

        bad_item_payloads: list[tuple[str, bytes]] = [
            ("missing_root_path", json.dumps({"id": "tv-1"}).encode("utf-8")),
            ("none_root_path", json.dumps({"id": "tv-1", "root_path": None}).encode("utf-8")),
            (
                "subdir_root_path",
                json.dumps({"id": "tv-1", "root_path": str(reg_tv_root / "Night Ferry")}).encode(
                    "utf-8"
                ),
            ),
            (
                "sandbox_root_path",
                json.dumps({"id": "tv-1", "root_path": str(reg_root)}).encode("utf-8"),
            ),
            (
                "cred_in_root_path",
                json.dumps({"id": "tv-1", "root_path": str(reg_tv_root / "synth-token")}).encode(
                    "utf-8"
                ),
            ),
            (
                "leak_in_title",
                json.dumps(
                    {
                        "id": "tv-1",
                        "title": f"Leak {reg_root}",
                        "root_path": str(reg_tv_root),
                    }
                ).encode("utf-8"),
            ),
            ("sqlite_magic", vab.SQLITE_MAGIC + valid_item_raw),
        ]
        for case_name, raw_bad in bad_item_payloads:
            failed = False
            try:
                validate_privileged_library_item_response(
                    raw_bad,
                    expected_root_path=reg_tv_root,
                    secrets_and_paths=reg_secrets,
                    pre_removal_secrets=reg_pre_removal,
                    label=f"reg_item_{case_name}",
                )
            except (AssertionError, UnicodeDecodeError, json.JSONDecodeError):
                failed = True
            assert failed, f"expected rejection for invalid library item case {case_name}"

        valid_list_raw = json.dumps(
            {
                "items": [
                    {
                        "id": "tv-1",
                        "status": "available",
                        "root_path": str(reg_tv_root),
                    }
                ]
            }
        ).encode("utf-8")
        parsed_list = validate_privileged_library_list_response(
            valid_list_raw,
            expected_root_path=reg_tv_root,
            secrets_and_paths=reg_secrets,
            pre_removal_secrets=reg_pre_removal,
            label="reg_list_valid",
        )
        assert parsed_list["items"][0]["status"] == "available"

        for case_name, bad_list in (
            (
                "wrong_root_path",
                {"items": [{"id": "tv-1", "root_path": str(reg_other_dir)}]},
            ),
            (
                "leak_in_item_title",
                {
                    "items": [
                        {
                            "id": "tv-1",
                            "title": f"bad {reg_root}",
                            "root_path": str(reg_tv_root),
                        }
                    ]
                },
            ),
        ):
            failed = False
            try:
                validate_privileged_library_list_response(
                    json.dumps(bad_list).encode("utf-8"),
                    expected_root_path=reg_tv_root,
                    secrets_and_paths=reg_secrets,
                    pre_removal_secrets=reg_pre_removal,
                    label=f"reg_list_{case_name}",
                )
            except AssertionError:
                failed = True
            assert failed, f"expected rejection for invalid library list case {case_name}"

        valid_prov_raw = json.dumps(
            {
                "item": {"id": "tv-1", "status": "available", "root_path": str(reg_tv_root)},
                "files": [{"media_file_id": "mf-1", "path": str(reg_ep_file)}],
            }
        ).encode("utf-8")
        parsed_prov = validate_privileged_provenance_response(
            valid_prov_raw,
            expected_root_path=reg_tv_root,
            secrets_and_paths=reg_secrets,
            pre_removal_secrets=reg_pre_removal,
            label="reg_prov_valid",
        )
        assert parsed_prov["files"][0]["path"] == str(reg_ep_file)

        bad_prov_cases: list[tuple[str, dict[str, Any]]] = [
            (
                "item_root_mismatch",
                {"item": {"id": "tv-1", "root_path": str(reg_other_dir)}, "files": []},
            ),
            (
                "file_equals_tv_root",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "files": [{"media_file_id": "mf-1", "path": str(reg_tv_root)}],
                },
            ),
            (
                "file_outside_tv_root",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "files": [{"media_file_id": "mf-1", "path": str(reg_other_dir / E1_NAME)}],
                },
            ),
            (
                "file_traversal",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "files": [{"media_file_id": "mf-1", "path": f"{reg_tv_root}/../other/{E1_NAME}"}],
                },
            ),
            (
                "file_symlink_escape",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "files": [{"media_file_id": "mf-1", "path": str(reg_escape_link)}],
                },
            ),
            (
                "file_cred_leak",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "files": [{"media_file_id": "mf-1", "path": str(reg_tv_root / "synth-token.mkv")}],
                },
            ),
            (
                "root_leak_in_other_key",
                {
                    "item": {"id": "tv-1", "title": str(reg_root), "root_path": str(reg_tv_root)},
                    "files": [{"media_file_id": "mf-1", "path": str(reg_ep_file)}],
                },
            ),
        ]
        for case_name, bad_prov in bad_prov_cases:
            failed = False
            try:
                validate_privileged_provenance_response(
                    json.dumps(bad_prov).encode("utf-8"),
                    expected_root_path=reg_tv_root,
                    secrets_and_paths=reg_secrets,
                    pre_removal_secrets=reg_pre_removal,
                    label=f"reg_prov_{case_name}",
                )
            except AssertionError:
                failed = True
            assert failed, f"expected rejection for invalid provenance case {case_name}"

        valid_search_raw = json.dumps(
            {
                "item": {
                    "id": "tv-1",
                    "kind": "tv",
                    "title": "Night Ferry",
                    "root_path": str(reg_tv_root),
                },
                "queries": [{"text": "Night Ferry", "season": 1}],
                "total_results": 1,
                "approved_count": 1,
                "results": [
                    {
                        "candidate": {"title": PACK_TITLE, "protocol": "torrent"},
                        "approved": True,
                        "target_node_ids": ["episode-1", "episode-2"],
                        "policy_revision": "a" * 64,
                    }
                ],
                "errors": {},
                "duration_ms": 12,
                "queried_indexers": ["fixture"],
                "active_indexer_count": 1,
                "youtube_candidates": [],
            }
        ).encode("utf-8")
        parsed_search = validate_privileged_interactive_search_response(
            valid_search_raw,
            expected_root_path=reg_tv_root,
            secrets_and_paths=reg_secrets,
            pre_removal_secrets=reg_pre_removal,
            label="reg_search_valid",
        )
        assert parsed_search["item"]["root_path"] == str(reg_tv_root)

        bad_search_cases: list[tuple[str, dict[str, Any]]] = [
            ("missing_item", {"results": []}),
            (
                "wrong_item_root_path",
                {"item": {"id": "tv-1", "root_path": str(reg_other_dir)}, "results": []},
            ),
            (
                "subdir_item_root_path",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root / "Night Ferry")},
                    "results": [],
                },
            ),
            (
                "leak_in_results",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "results": [{"candidate": {"title": f"bad {reg_root}"}}],
                },
            ),
            (
                "leak_in_errors",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "errors": {"fixture": f"failed at {reg_root}"},
                },
            ),
            (
                "leak_in_item_title",
                {
                    "item": {
                        "id": "tv-1",
                        "title": f"Leak {reg_root}",
                        "root_path": str(reg_tv_root),
                    },
                    "results": [],
                },
            ),
            (
                "cred_in_queries",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "queries": [{"text": "synth-token"}],
                },
            ),
            (
                "unexpected_queried_indexer",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "queried_indexers": ["btn-rpc", "fixture"],
                    "errors": {},
                },
            ),
            (
                "empty_queried_indexers",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "queried_indexers": [],
                    "errors": {},
                },
            ),
            (
                "nonempty_errors",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "queried_indexers": ["fixture"],
                    "errors": {"btn-rpc": "timeout"},
                },
            ),
        ]
        for case_name, bad_search in bad_search_cases:
            failed = False
            try:
                validate_privileged_interactive_search_response(
                    json.dumps(bad_search).encode("utf-8"),
                    expected_root_path=reg_tv_root,
                    secrets_and_paths=reg_secrets,
                    pre_removal_secrets=reg_pre_removal,
                    label=f"reg_search_{case_name}",
                )
            except AssertionError:
                failed = True
            assert failed, f"expected rejection for invalid interactive-search case {case_name}"

        reg_source_dir = reg_root / "source"
        reg_source_dir.mkdir(mode=0o700)
        reg_pack_dir = reg_source_dir / PACK_TITLE
        reg_pack_dir.mkdir(mode=0o700)
        reg_src_ep = reg_pack_dir / E1_NAME
        reg_src_ep.write_bytes(e1)
        (reg_source_dir / "escape.mkv").symlink_to(reg_other_dir / "secret.mkv")
        valid_transfers_raw = json.dumps(
            {
                "transfers": [
                    {
                        "id": "tx-1",
                        "info_hash": info_hash,
                        "name": PACK_TITLE,
                        "instance_id": "origin",
                        "save_path": str(reg_source_dir),
                        "content_path": str(reg_pack_dir),
                        "root_path": str(reg_pack_dir),
                        "files": [
                            {"path": str(reg_src_ep), "size": len(e1)},
                            {"path": f"{PACK_TITLE}/{E1_NAME}", "size": len(e1)},
                        ],
                    }
                ],
                "total": 1,
            }
        ).encode("utf-8")
        parsed_transfers = validate_privileged_transfers_response(
            valid_transfers_raw,
            expected_save_path=reg_source_dir,
            secrets_and_paths=reg_secrets,
            pre_removal_secrets=reg_pre_removal,
            label="reg_transfers_valid",
        )
        assert parsed_transfers["transfers"][0]["save_path"] == str(reg_source_dir)

        bad_transfers_cases: list[tuple[str, dict[str, Any]]] = [
            (
                "wrong_save_path",
                {"transfers": [{"id": "tx-1", "save_path": str(reg_other_dir)}], "total": 1},
            ),
            (
                "content_path_outside_source",
                {
                    "transfers": [
                        {
                            "id": "tx-1",
                            "save_path": str(reg_source_dir),
                            "content_path": str(reg_other_dir / PACK_TITLE),
                        }
                    ],
                    "total": 1,
                },
            ),
            (
                "content_path_traversal",
                {
                    "transfers": [
                        {
                            "id": "tx-1",
                            "save_path": str(reg_source_dir),
                            "content_path": f"{reg_source_dir}/../other/{PACK_TITLE}",
                        }
                    ],
                    "total": 1,
                },
            ),
            (
                "leak_in_transfer_name",
                {
                    "transfers": [
                        {
                            "id": "tx-1",
                            "name": f"bad {reg_root}",
                            "save_path": str(reg_source_dir),
                        }
                    ],
                    "total": 1,
                },
            ),
            ("file_outside_source", {"transfers": [{"id": "tx-1", "save_path": str(reg_source_dir), "files": [{"path": str(reg_other_dir / E1_NAME)}]}], "total": 1}),
            ("file_rel_traversal", {"transfers": [{"id": "tx-1", "save_path": str(reg_source_dir), "files": [{"path": f"../other/{E1_NAME}"}]}], "total": 1}),
            ("file_rel_symlink", {"transfers": [{"id": "tx-1", "save_path": str(reg_source_dir), "files": [{"path": "escape.mkv"}]}], "total": 1}),
            ("file_leak_in_other_key", {"transfers": [{"id": "tx-1", "save_path": str(reg_source_dir), "files": [{"path": f"{PACK_TITLE}/{E1_NAME}", "name": str(reg_root)}]}], "total": 1}),
        ]
        for case_name, bad_transfers in bad_transfers_cases:
            failed = False
            try:
                validate_privileged_transfers_response(
                    json.dumps(bad_transfers).encode("utf-8"),
                    expected_save_path=reg_source_dir,
                    secrets_and_paths=reg_secrets,
                    pre_removal_secrets=reg_pre_removal,
                    label=f"reg_transfers_{case_name}",
                )
            except AssertionError:
                failed = True
            assert failed, f"expected rejection for invalid transfers case {case_name}"

        valid_prov_with_transfers_raw = json.dumps(
            {
                "item": {"id": "tv-1", "status": "available", "root_path": str(reg_tv_root)},
                "files": [{"media_file_id": "mf-1", "path": str(reg_ep_file)}],
                "transfers": [
                    {
                        "binding": {"id": "tx-1", "info_hash": info_hash, "state": "seeding"},
                        "live_transfer": {
                            "id": "tx-1",
                            "info_hash": info_hash,
                            "name": PACK_TITLE,
                            "instance_id": "origin",
                            "save_path": str(reg_source_dir),
                            "content_path": str(reg_pack_dir),
                            "root_path": str(reg_pack_dir),
                            "files": [
                                {"path": str(reg_src_ep), "size": len(e1)},
                                {"path": f"{PACK_TITLE}/{E1_NAME}", "size": len(e1)},
                            ],
                        },
                    }
                ],
            }
        ).encode("utf-8")
        parsed_prov_tx = validate_privileged_provenance_response(
            valid_prov_with_transfers_raw,
            expected_root_path=reg_tv_root,
            expected_save_path=reg_source_dir,
            secrets_and_paths=reg_secrets,
            pre_removal_secrets=reg_pre_removal,
            label="reg_prov_transfers_valid",
        )
        assert parsed_prov_tx["transfers"][0]["live_transfer"]["save_path"] == str(reg_source_dir)

        bad_prov_transfers_cases: list[tuple[str, dict[str, Any]]] = [
            (
                "transfer_not_object",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "transfers": ["bad"],
                },
            ),
            (
                "live_transfer_not_object",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "transfers": [{"binding": {"id": "tx-1"}, "live_transfer": "bad"}],
                },
            ),
            (
                "live_transfer_wrong_save_path",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "transfers": [
                        {
                            "binding": {"id": "tx-1"},
                            "live_transfer": {"id": "tx-1", "save_path": str(reg_other_dir)},
                        }
                    ],
                },
            ),
            (
                "live_transfer_content_path_outside_source",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "transfers": [
                        {
                            "binding": {"id": "tx-1"},
                            "live_transfer": {
                                "id": "tx-1",
                                "save_path": str(reg_source_dir),
                                "content_path": str(reg_other_dir / PACK_TITLE),
                            },
                        }
                    ],
                },
            ),
            (
                "live_transfer_file_rel_traversal",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "transfers": [
                        {
                            "binding": {"id": "tx-1"},
                            "live_transfer": {
                                "id": "tx-1",
                                "save_path": str(reg_source_dir),
                                "files": [{"path": f"../other/{E1_NAME}"}],
                            },
                        }
                    ],
                },
            ),
            (
                "live_transfer_file_rel_symlink",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "transfers": [
                        {
                            "binding": {"id": "tx-1"},
                            "live_transfer": {
                                "id": "tx-1",
                                "save_path": str(reg_source_dir),
                                "files": [{"path": "escape.mkv"}],
                            },
                        }
                    ],
                },
            ),
            (
                "leak_in_binding",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "transfers": [
                        {
                            "binding": {"id": "tx-1", "note": str(reg_root)},
                            "live_transfer": {"id": "tx-1", "save_path": str(reg_source_dir)},
                        }
                    ],
                },
            ),
            (
                "leak_in_unexpected_transfer_key",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "transfers": [
                        {
                            "binding": {"id": "tx-1"},
                            "extra": str(reg_root),
                            "live_transfer": {"id": "tx-1", "save_path": str(reg_source_dir)},
                        }
                    ],
                },
            ),
            (
                "leak_in_unexpected_live_transfer_key",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "transfers": [
                        {
                            "binding": {"id": "tx-1"},
                            "live_transfer": {
                                "id": "tx-1",
                                "save_path": str(reg_source_dir),
                                "extra": str(reg_root),
                            },
                        }
                    ],
                },
            ),
            (
                "cred_in_live_transfer_save_path",
                {
                    "item": {"id": "tv-1", "root_path": str(reg_tv_root)},
                    "transfers": [
                        {
                            "binding": {"id": "tx-1"},
                            "live_transfer": {"id": "tx-1", "save_path": "synth-token"},
                        }
                    ],
                },
            ),
        ]
        for case_name, bad_prov_tx in bad_prov_transfers_cases:
            failed = False
            try:
                validate_privileged_provenance_response(
                    json.dumps(bad_prov_tx).encode("utf-8"),
                    expected_root_path=reg_tv_root,
                    expected_save_path=reg_source_dir,
                    secrets_and_paths=reg_secrets,
                    pre_removal_secrets=reg_pre_removal,
                    label=f"reg_prov_transfers_{case_name}",
                )
            except AssertionError:
                failed = True
            assert failed, f"expected rejection for invalid provenance transfers case {case_name}"

        reg_sqlite_ok = reg_root / "sqlite_ok.db"
        conn = sqlite3.connect(reg_sqlite_ok)
        try:
            conn.executescript(
                "PRAGMA foreign_keys = ON;"
                "CREATE TABLE parent(id TEXT PRIMARY KEY);"
                "CREATE TABLE child(parent_id TEXT NOT NULL REFERENCES parent(id));"
                "INSERT INTO parent VALUES('p1');"
                "INSERT INTO child VALUES('p1');"
            )
            conn.commit()
        finally:
            conn.close()
        assert_quiescent_sqlite_integrity(
            reg_sqlite_ok, vault_secret="synth-token", label="reg_sqlite_ok"
        )

        reg_sqlite_fk_bad = reg_root / "sqlite_fk_bad.db"
        conn = sqlite3.connect(reg_sqlite_fk_bad)
        try:
            conn.executescript(
                "PRAGMA foreign_keys = OFF;"
                "CREATE TABLE parent(id TEXT PRIMARY KEY);"
                "CREATE TABLE child(parent_id TEXT NOT NULL REFERENCES parent(id));"
                "INSERT INTO child VALUES('missing');"
            )
            conn.commit()
        finally:
            conn.close()
        fk_failed = False
        try:
            assert_quiescent_sqlite_integrity(
                reg_sqlite_fk_bad, vault_secret="synth-token", label="reg_sqlite_fk_bad"
            )
        except AssertionError:
            fk_failed = True
        assert fk_failed, "expected rejection for SQLite foreign_key_check violation"

        reg_sqlite_plain = reg_root / "sqlite_plain.db"
        conn = sqlite3.connect(reg_sqlite_plain)
        try:
            conn.executescript("CREATE TABLE kv(v TEXT); INSERT INTO kv VALUES('synth-token');")
            conn.commit()
        finally:
            conn.close()
        plain_failed = False
        try:
            assert_quiescent_sqlite_integrity(
                reg_sqlite_plain, vault_secret="synth-token", label="reg_sqlite_plain"
            )
        except AssertionError:
            plain_failed = True
        assert plain_failed, "expected rejection for plaintext vault secret in SQLite DB"

        sample_attempt = ("job-1", "qbittorrent", "origin", info_hash, info_hash, 1, 1, "t1", None)
        sample_hold = ("attempt", "job-0", "legacy")
        comp_ok = compare_attempts_and_holds(
            [sample_attempt],
            [sample_hold],
            [sample_attempt],
            [sample_hold],
            label="reg_compare_ok",
        )
        assert comp_ok["loss_count"] == 0 and comp_ok["restored_attempts"] == 1
        for case_name, rest_attempts, rest_holds in (
            ("missing_attempt", [], [sample_hold]),
            ("missing_hold", [sample_attempt], []),
        ):
            comp_failed = False
            try:
                compare_attempts_and_holds(
                    [sample_attempt],
                    [sample_hold],
                    rest_attempts,
                    rest_holds,
                    label=f"reg_compare_{case_name}",
                )
            except AssertionError as exc:
                comp_failed = "loss=1" in str(exc)
            assert comp_failed, f"expected loss=1 failure for {case_name}"

        meas = format_trial_measurements(
            snapshot_ms=12.3,
            restore_ms=8.4,
            first_file_verified_ms=105.6,
            restore_to_verified_ms=114.0,
            boot2_verified_ms=42.1,
            comparison=comp_ok,
            verified_files=2,
            expected_files=2,
            secrets_and_paths=reg_secrets,
        )
        assert (
            "loss_count=0" in meas
            and "attempts=1/1" in meas
            and "holds=1/1" in meas
            and "shadow_used=false" in meas
            and "return_used=false" in meas
            and "restore_fault=false" in meas
            and "lost_notification_used=false" in meas
            and "cold_return_used=false" in meas
            and "duties_preserved" not in meas
            and "changed_source_used" not in meas
        )
        meas_opts = format_trial_measurements(
            snapshot_ms=12.3,
            restore_ms=8.4,
            first_file_verified_ms=105.6,
            restore_to_verified_ms=114.0,
            boot2_verified_ms=42.1,
            comparison=comp_ok,
            verified_files=2,
            expected_files=2,
            secrets_and_paths=reg_secrets,
            shadow_used=True,
            return_used=True,
            restore_fault=True,
            lost_notification_used=True,
            cold_return_used=True,
            duties_preserved=True,
            changed_source_used=True,
        )
        assert (
            "shadow_used=true" in meas_opts
            and "return_used=true" in meas_opts
            and "restore_fault=true" in meas_opts
            and "lost_notification_used=true" in meas_opts
            and "cold_return_used=true" in meas_opts
            and "duties_preserved=true" in meas_opts
            and "changed_source_used=true" in meas_opts
        )

        reg_nonexec = reg_root / "nonexec_bin"
        reg_nonexec.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        os.chmod(reg_nonexec, 0o600)
        reg_exec = reg_root / "exec_bin"
        reg_exec.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        os.chmod(reg_exec, 0o700)
        assert _validate_return_binary(str(reg_exec)) == str(reg_exec.resolve())
        for bad_ret in ("relative/monarr", str(reg_root / "missing"), str(reg_root), str(reg_nonexec)):
            ret_failed = False
            try:
                _validate_return_binary(bad_ret)
            except SystemExit:
                ret_failed = True
            assert ret_failed, f"expected _validate_return_binary rejection for {bad_ret}"

        base_env = {"PATH": "/usr/bin:/bin", "HOME": str(reg_root)}
        b2_default_bin, b2_default_env = _build_boot2_context(
            binary="/bin/true", return_binary=None, base_env=base_env
        )
        assert b2_default_bin == "/bin/true" and "MONARR_TEST_WORKER_BIN" not in b2_default_env
        b2_ret_bin, b2_ret_env = _build_boot2_context(
            binary="/bin/true", return_binary=str(reg_exec), base_env=base_env
        )
        assert b2_ret_bin == str(reg_exec)
        assert b2_ret_env.get("MONARR_TEST_WORKER_BIN") == str(reg_exec)
        assert "MONARR_TEST_WORKER_BIN" not in base_env

        for bad_kwargs in (
            {"cold_return": True},
            {"cold_return": True, "lost_notification": True},
            {"cold_return": True, "return_binary": str(reg_exec)},
        ):
            trial_arg_failed = False
            try:
                run_trial("/bin/true", **bad_kwargs)
            except ValueError:
                trial_arg_failed = True
            assert trial_arg_failed, f"expected run_trial rejection for {bad_kwargs!r}"

        # Regression: mutate_completed_seed_in_source_dir (copy, hardlink, confinement)
        reg_mut_tv = reg_tv_root / "mut_copy.mkv"
        reg_mut_tv.write_bytes(e1)
        reg_mut_tv_sha = vab.sha256_file(reg_mut_tv)
        reg_mut_tv_st = os.stat(reg_mut_tv)
        reg_mut_imported = {
            str(reg_mut_tv): (reg_mut_tv_sha, reg_mut_tv_st.st_dev, reg_mut_tv_st.st_ino)
        }
        reg_mut_src = reg_pack_dir / "mut_copy.mkv"
        reg_mut_src.write_bytes(e1)
        reg_mut_src_st = os.stat(reg_mut_src)
        reg_mut_snap = mutate_completed_seed_in_source_dir(
            reg_mut_src,
            source_dir=reg_source_dir,
            sandbox_root=reg_root,
            tv_root=reg_tv_root,
            imported_before=reg_mut_imported,
        )
        assert reg_mut_snap[0] != e1 and len(reg_mut_snap[0]) == len(e1)
        assert (reg_mut_snap[2], reg_mut_snap[3]) != (reg_mut_src_st.st_dev, reg_mut_src_st.st_ino)
        assert vab.sha256_file(reg_mut_tv) == reg_mut_tv_sha

        reg_hl_src = reg_pack_dir / "mut_hardlink.mkv"
        reg_hl_tv = reg_tv_root / "mut_hardlink.mkv"
        reg_hl_src.write_bytes(e2)
        os.link(reg_hl_src, reg_hl_tv)
        reg_hl_tv_st = os.stat(reg_hl_tv)
        assert reg_hl_tv_st.st_nlink == 2
        reg_hl_sha = vab.sha256_file(reg_hl_tv)
        reg_hl_imported = {
            str(reg_hl_tv): (reg_hl_sha, reg_hl_tv_st.st_dev, reg_hl_tv_st.st_ino)
        }
        reg_hl_snap = mutate_completed_seed_in_source_dir(
            reg_hl_src,
            source_dir=reg_source_dir,
            sandbox_root=reg_root,
            tv_root=reg_tv_root,
            imported_before=reg_hl_imported,
        )
        assert reg_hl_snap[0] != e2 and len(reg_hl_snap[0]) == len(e2)
        assert (reg_hl_snap[2], reg_hl_snap[3]) != (reg_hl_tv_st.st_dev, reg_hl_tv_st.st_ino)
        assert os.stat(reg_hl_src).st_nlink == 1
        assert os.stat(reg_hl_tv).st_nlink == 1
        assert reg_hl_tv.read_bytes() == e2 and vab.sha256_file(reg_hl_tv) == reg_hl_sha

        for bad_mut_case, bad_seed, bad_source in (
            ("outside_source_dir", reg_mut_tv, reg_source_dir),
            ("symlink_seed", reg_source_dir / "escape.mkv", reg_source_dir),
            ("source_outside_sandbox", reg_mut_src, reg_root),
        ):
            mut_failed = False
            try:
                mutate_completed_seed_in_source_dir(
                    bad_seed,
                    source_dir=bad_source,
                    sandbox_root=reg_root,
                    tv_root=reg_tv_root,
                    imported_before=reg_mut_imported,
                )
            except AssertionError:
                mut_failed = True
            assert mut_failed, f"expected mutate_completed_seed_in_source_dir rejection for {bad_mut_case}"


def run_trial(
    binary: str,
    *,
    shadow: bool = False,
    return_binary: str | None = None,
    restore_fault: bool = False,
    lost_notification: bool = False,
    cold_return: bool = False,
    preserve_duties: bool = False,
    changed_source: bool = False,
) -> None:
    if cold_return and (not lost_notification or return_binary is None):
        raise ValueError("--cold-return requires --lost-notification and --return-binary")
    step = "setup"
    os.umask(0o077)
    auth_token = secrets.token_hex(32)
    key_hex = secrets.token_hex(32)
    vault_secret = f"qbit-synth-{secrets.token_hex(16)}"
    secrets_and_paths: list[str] = [auth_token, key_hex, vault_secret]

    with tempfile.TemporaryDirectory(prefix="monarr-p17c-restore-") as raw_tmp:
        root = Path(raw_tmp).resolve()
        os.chmod(root, 0o700)

        tmp_dir = root / "tmp"
        home_dir = root / "home"
        work_cwd = root / "cwd"
        keys_dir = root / "keys"
        profile_dir = root / "profile"
        data_dir = profile_dir / "data"
        unavailable_dir = root / "unavailable"
        source_dir = root / "source"
        tv_root = root / "tv"
        movie_root = root / "movies"
        music_root = root / "music"
        book_root = root / "books"
        usenet_dir = root / "usenet"
        staging_dir = root / "staging"

        for folder in (
            tmp_dir,
            home_dir,
            work_cwd,
            keys_dir,
            profile_dir,
            data_dir,
            unavailable_dir,
            source_dir,
            tv_root,
            movie_root,
            music_root,
            book_root,
            usenet_dir,
            staging_dir,
        ):
            folder.mkdir(mode=0o700, exist_ok=True)
            os.chmod(folder, 0o700)

        key_file = keys_dir / "vault.key"
        key_file.write_text(f"{key_hex}\n", encoding="utf-8")
        os.chmod(key_file, 0o600)

        orig_db = data_dir / "monarr.db"
        provision_cfg = root / "provision.monarr.toml"
        orig_cfg = profile_dir / "monarr.toml"
        snap_dir = root / "snapshot-out"
        rest_dir = root / "restore-out"
        rest_db = rest_dir / "monarr.db"
        rest_cfg = rest_dir / "monarr.toml.recovered"
        secrets_and_paths.extend(
            [
                str(root),
                str(home_dir),
                str(key_file),
                str(profile_dir),
                str(provision_cfg),
                str(orig_cfg),
                str(orig_db),
                str(rest_cfg),
                str(rest_db),
            ]
        )
        pre_removal_secrets = _non_root_secrets(secrets_and_paths, root)

        e1_bytes = vta.make_synthetic_mkv("night-ferry-restore-e01", 4096)
        e2_bytes = vta.make_synthetic_mkv("night-ferry-restore-e02", 4608)
        neighbor_bytes = vta.make_synthetic_mkv("unrelated-neighbor-e03", 2048)

        pack_dir = source_dir / PACK_TITLE
        pack_dir.mkdir(mode=0o700, exist_ok=True)
        os.chmod(pack_dir, 0o700)

        e1_src = pack_dir / E1_NAME
        e2_src = pack_dir / E2_NAME
        neighbor_src = pack_dir / NEIGHBOR_NAME
        for path, payload in (
            (e1_src, e1_bytes),
            (e2_src, e2_bytes),
            (neighbor_src, neighbor_bytes),
        ):
            path.write_bytes(payload)
            os.chmod(path, 0o600)

        seed_snapshots = {
            e1_src: vta.snapshot_file(e1_src),
            e2_src: vta.snapshot_file(e2_src),
            neighbor_src: vta.snapshot_file(neighbor_src),
        }

        torrent_bytes, info_hash = vta.build_pack_torrent(
            PACK_TITLE, [(E1_NAME, e1_bytes), (E2_NAME, e2_bytes)]
        )
        fixture = PendingCompletionQbitFixture(
            pack_title=PACK_TITLE,
            torrent_bytes=torrent_bytes,
            info_hash=info_hash,
            save_path=source_dir,
            file_entries=[(E1_NAME, len(e1_bytes)), (E2_NAME, len(e2_bytes))],
            expected_username="loopback",
            expected_password=vault_secret,
        )
        fixture.start()
        web_port = vab.free_loopback_port()
        env = vos.private_env(
            tmp_dir,
            home_dir,
            {
                "MONARR_VAULT_KEY_FILE": str(key_file),
                "NO_PROXY": "127.0.0.1,localhost",
                "no_proxy": "127.0.0.1,localhost",
            },
        )

        write_vault_provision_config(
            provision_cfg,
            data_dir=data_dir,
            db_path=orig_db,
            source_dir=source_dir,
            tv_root=tv_root,
            movie_root=movie_root,
            music_root=music_root,
            book_root=book_root,
            usenet_dir=usenet_dir,
            staging_dir=staging_dir,
            auth_token=auth_token,
        )

        daemon: vis.MonarrDaemon | None = None
        active_children: list[Any] = []
        receiver: Any | None = None
        try:
            step = "seed_db_and_vault"
            rc_chk, out_chk, err_chk = vos.run_cli(
                binary, ["-c", str(provision_cfg), "db", "check"], env, work_cwd
            )
            assert rc_chk == 0, f"db check failed rc={rc_chk}"
            vos.verify_legacy_setup_json_output(
                out_chk,
                err_chk,
                orig_db,
                [auth_token, key_hex, vault_secret],
                secrets_and_paths,
                label="db check",
            )

            write_source_config(
                orig_cfg,
                data_dir=data_dir,
                db_path=orig_db,
                source_dir=source_dir,
                tv_root=tv_root,
                movie_root=movie_root,
                music_root=music_root,
                book_root=book_root,
                usenet_dir=usenet_dir,
                staging_dir=staging_dir,
                web_port=web_port,
                fixture_port=fixture.port,
                auth_token=auth_token,
            )
            orig_cfg_bytes = orig_cfg.read_bytes()

            rc_sec, out_sec, err_sec = vos.run_cli(
                binary,
                ["-c", str(orig_cfg), "secrets", "set", "qbit.password", "--from-stdin"],
                env,
                work_cwd,
                stdin_text=f"{vault_secret}\n",
            )
            assert rc_sec == 0, f"secrets set failed rc={rc_sec}"
            vos.assert_no_leaks(out_sec + "\n" + err_sec, secrets_and_paths)
            assert vault_secret.encode("utf-8") not in orig_db.read_bytes(), (
                "source database contains plaintext vault secret"
            )
            assert fixture.login_calls == 0 and fixture.failed_login_calls == 0, (
                f"unexpected qBit login before daemon boot: ok={fixture.login_calls}, "
                f"fail={fixture.failed_login_calls}"
            )

            step = "boot_initial_and_grab_pending"
            daemon = vis.MonarrDaemon(binary, orig_cfg, env, work_cwd, web_port)
            daemon.start()

            tv_item = privileged_api_json(
                web_port,
                "POST",
                "/api/v1/library",
                auth_token,
                secrets_and_paths,
                validator=lambda raw: validate_privileged_library_item_response(
                    raw,
                    expected_root_path=tv_root,
                    secrets_and_paths=secrets_and_paths,
                    pre_removal_secrets=pre_removal_secrets,
                    label="create_tv_library",
                ),
                payload={
                    "kind": "tv",
                    "title": "Night Ferry",
                    "year": 2024,
                    "monitored": True,
                    "root_path": str(tv_root),
                    "quality_profile": "hd-bluray-web",
                },
                expected=(200, 201),
            )
            tv_id = tv_item["id"]
            for ep in (1, 2):
                vri.local_api_json(
                    web_port,
                    "POST",
                    f"/api/v1/library/{tv_id}/nodes",
                    auth_token,
                    secrets_and_paths,
                    payload={
                        "id": f"episode-{ep}",
                        "title": f"Episode {ep}",
                        "node_kind": "episode",
                        "index_number": 1,
                        "secondary_index": ep,
                        "monitored": True,
                        "air_or_release_at": "2024-01-01T00:00:00Z",
                    },
                    expected=(200, 201),
                )

            search = privileged_api_json(
                web_port,
                "POST",
                f"/api/v1/library/{tv_id}/interactive-search",
                auth_token,
                secrets_and_paths,
                validator=lambda raw: validate_privileged_interactive_search_response(
                    raw,
                    expected_root_path=tv_root,
                    secrets_and_paths=secrets_and_paths,
                    pre_removal_secrets=pre_removal_secrets,
                    label="interactive_search",
                ),
                payload={"user_invoked": True, "include_youtube": False, "season": 1},
                expected=(200,),
            )
            assert search.get("queried_indexers") == ["fixture"], (
                f"unexpected queried_indexers: {search.get('queried_indexers')!r}"
            )
            assert not (search.get("errors") or []), "interactive-search returned errors"
            matches = [
                r
                for r in (search.get("results") or [])
                if (r.get("candidate") or {}).get("title") == PACK_TITLE
            ]
            assert len(matches) == 1 and matches[0].get("approved") is True, (
                f"expected 1 approved candidate, got {len(matches)}"
            )
            row = matches[0]
            if shadow:
                step = "shadow_dry_run_equivalence"
                orig_proc = daemon.proc
                daemon.stop()
                daemon = None
                assert orig_proc is not None and orig_proc.poll() is not None, (
                    "original daemon remained alive after stop before shadow"
                )
                _wait_port_released(web_port, label=step)

                winner = vts.compare_shadow(
                    binary,
                    orig_cfg,
                    root,
                    tv_id,
                    row,
                    auth_token,
                    fixture,
                    secrets_and_paths,
                    env,
                    work_cwd,
                    active_children,
                )
                _assert_shadow_winner_equivalence(winner, approved=row, label=step)
                assert not active_children, "shadow helper left active child processes"

                step = "restart_original_after_shadow"
                daemon = vis.MonarrDaemon(binary, orig_cfg, env, work_cwd, web_port)
                daemon.start()
                assert_tv_library_statuses(
                    web_port,
                    auth_token,
                    expected_root_path=tv_root,
                    secrets_and_paths=secrets_and_paths,
                    pre_removal_secrets=pre_removal_secrets,
                    expected_statuses={tv_id: "wanted"},
                    label=step,
                )

            grab = vri.local_api_json(
                web_port,
                "POST",
                f"/api/v1/library/{tv_id}/grab",
                auth_token,
                secrets_and_paths,
                payload={
                    "candidate": row["candidate"],
                    "node_ids": row["target_node_ids"],
                    "policy_revision": row["policy_revision"],
                    "instance_id": "origin",
                },
                expected=(200, 201, 202),
            )
            assert (grab.get("info_hash") or "").lower() == info_hash, "grab info_hash mismatch"
            job_id = (grab.get("attempt") or {}).get("job_id")
            assert isinstance(job_id, str) and job_id, "missing grab attempt job_id"
            assert fixture.add_calls == 1 and fixture.owner_tags == [f"monarr-{job_id}"], (
                "expected 1 accepted torrents/add with owner tag"
            )

            def pending_transfer_visible() -> list[dict[str, Any]] | None:
                rows = (
                    privileged_api_json(
                        web_port,
                        "GET",
                        "/api/v1/transfers",
                        auth_token,
                        secrets_and_paths,
                        validator=lambda raw: validate_privileged_transfers_response(
                            raw,
                            expected_save_path=source_dir,
                            secrets_and_paths=secrets_and_paths,
                            pre_removal_secrets=pre_removal_secrets,
                            label="pending_transfer_visible",
                        ),
                        expected=(200,),
                    ).get("transfers")
                    or []
                )
                matched = [
                    r
                    for r in rows
                    if isinstance(r, dict)
                    and r.get("instance_id") == "origin"
                    and (r.get("info_hash") or "").lower() == info_hash
                ]
                return matched if len(matched) == 1 else None

            vab.wait_for(pending_transfer_visible, timeout=20.0)
            assert vri.list_files_under(tv_root) == [], "unexpected import while transfer pending"
            assert fixture.login_calls >= 1 and fixture.failed_login_calls == 0, (
                f"unexpected qBit login counts before snapshot: ok={fixture.login_calls}, "
                f"fail={fixture.failed_login_calls}"
            )
            login_calls_before_restore = fixture.login_calls

            daemon.stop()
            daemon = None

            step = "checkpoint_and_verify_pending_db"
            rc_cp, out_cp, err_cp = vos.run_cli(
                binary, ["-c", str(orig_cfg), "db", "checkpoint"], env, work_cwd
            )
            assert rc_cp == 0, f"db checkpoint failed rc={rc_cp}"
            vos.verify_legacy_setup_json_output(
                out_cp,
                err_cp,
                orig_db,
                [auth_token, key_hex, vault_secret],
                secrets_and_paths,
                label="db checkpoint",
                check_not_busy=True,
            )
            vos.assert_no_sqlite_sidecars(orig_db, context="source database after checkpoint")
            assert_quiescent_sqlite_integrity(orig_db, vault_secret=vault_secret, label=step)
            assert_pending_sqlite_state(
                orig_db, tv_id=tv_id, job_id=job_id, info_hash=info_hash, label=step
            )
            expected_duties: dict[str, Any] | None = None
            if preserve_duties:
                step = "seed_pending_duties"
                expected_duties = vtd.seed_pending_duties(
                    orig_db,
                    job_id=job_id,
                    info_hash=info_hash,
                    config_path=orig_cfg,
                )
                assert_quiescent_sqlite_integrity(orig_db, vault_secret=vault_secret, label=step)
            orig_attempts, orig_holds = snapshot_attempt_and_hold_rows(orig_db)
            orig_vault_rows = vos.query_sqlite_ro(
                orig_db,
                "SELECT key, ciphertext, nonce FROM secrets_vault WHERE key = ?",
                ("qbit.password",),
            )
            assert len(orig_vault_rows) == 1, "vault entry missing before snapshot"

            step = "snapshot_pending_daemon"
            os.chmod(orig_cfg, 0o400)
            os.chmod(key_file, 0o400)
            t_snap_start = time.monotonic()
            rc_snap, out_snap, err_snap = vos.run_cli(
                binary,
                ["-c", str(orig_cfg), "db", "snapshot", "--output", str(snap_dir), "--key-file", str(key_file)],
                env,
                work_cwd,
            )
            snapshot_ms = round((time.monotonic() - t_snap_start) * 1000.0, 1)
            assert rc_snap == 0, f"db snapshot failed rc={rc_snap}"
            vos.assert_no_leaks(out_snap + "\n" + err_snap, secrets_and_paths)
            vos.verify_redacted_success_json(out_snap)
            vos.verify_dir_and_files(snap_dir, ["monarr.db", "config.sealed.json"])

            step = "move_original_aside_and_restore"
            os.replace(profile_dir, unavailable_dir / "profile")
            vos.assert_path_absent(profile_dir, "original profile directory")
            vos.assert_path_absent(orig_cfg, "original config path")
            vos.assert_path_absent(orig_db, "original database path")

            if restore_fault:
                step = "restore_fault_fail_closed"
                vti.inject_restore_faults(
                    binary=binary,
                    root=root,
                    snap_dir=snap_dir,
                    key_file=key_file,
                    env=env,
                    work_cwd=work_cwd,
                    profile_dir=profile_dir,
                    orig_cfg=orig_cfg,
                    orig_db=orig_db,
                    moved_orig_cfg=unavailable_dir / "profile" / "monarr.toml",
                    moved_orig_db=unavailable_dir / "profile" / "data" / "monarr.db",
                    tv_root=tv_root,
                    web_port=web_port,
                    fixture=fixture,
                    job_id=job_id,
                    info_hash=info_hash,
                    secrets_and_paths=secrets_and_paths,
                    active_children=active_children,
                    daemon=daemon,
                )
                step = "move_original_aside_and_restore"

            t_rest_start = time.monotonic()
            rc_rest, out_rest, err_rest = vos.run_cli(
                binary,
                ["db", "restore-snapshot", "--input", str(snap_dir), "--output", str(rest_dir), "--key-file", str(key_file)],
                env,
                work_cwd,
            )
            restore_ms = round((time.monotonic() - t_rest_start) * 1000.0, 1)
            assert rc_rest == 0, f"db restore-snapshot failed rc={rc_rest}"
            vos.assert_no_leaks(out_rest + "\n" + err_rest, secrets_and_paths)
            vos.verify_redacted_success_json(out_rest)
            vos.verify_dir_and_files(rest_dir, ["monarr.db", "monarr.toml.recovered"])
            assert rest_cfg.read_bytes() == orig_cfg_bytes, "restored config bytes differ from original"
            assert_quiescent_sqlite_integrity(rest_db, vault_secret=vault_secret, label=step)
            rest_vault_rows = vos.query_sqlite_ro(
                rest_db,
                "SELECT key, ciphertext, nonce FROM secrets_vault WHERE key = ?",
                ("qbit.password",),
            )
            assert rest_vault_rows == orig_vault_rows, "restored DB vault entry altered"
            assert_pending_sqlite_state(
                rest_db, tv_id=tv_id, job_id=job_id, info_hash=info_hash, label=step
            )
            rest_attempts_0, rest_holds_0 = snapshot_attempt_and_hold_rows(rest_db)
            compare_attempts_and_holds(
                orig_attempts,
                orig_holds,
                rest_attempts_0,
                rest_holds_0,
                label=step,
            )

            e1_sha = hashlib.sha256(e1_bytes).hexdigest()
            e2_sha = hashlib.sha256(e2_bytes).hexdigest()
            expected_node_shas = {"episode-1": e1_sha, "episode-2": e2_sha}

            def imported_ready(port: int) -> dict[str, Any] | None:
                prov_obj = privileged_api_json(
                    port,
                    "GET",
                    f"/api/v1/library/{tv_id}/provenance",
                    auth_token,
                    secrets_and_paths,
                    validator=lambda raw: validate_privileged_provenance_response(
                        raw,
                        expected_root_path=tv_root,
                        expected_save_path=source_dir,
                        secrets_and_paths=secrets_and_paths,
                        pre_removal_secrets=pre_removal_secrets,
                        label="imported_ready_provenance",
                    ),
                    expected=(200,),
                )
                item_obj = prov_obj.get("item") or {}
                node_statuses = {
                    n.get("id"): n.get("status")
                    for n in (prov_obj.get("nodes") or [])
                    if isinstance(n, dict)
                }
                files_list = prov_obj.get("files") or []
                file_ids = {
                    f.get("media_file_id")
                    for f in files_list
                    if isinstance(f, dict) and f.get("media_file_id")
                }
                bound_nodes = {
                    b.get("catalog_node_id"): b.get("media_file_id")
                    for b in (prov_obj.get("file_bindings") or [])
                    if isinstance(b, dict)
                    and (b.get("info_hash") or "").lower() == info_hash
                    and b.get("imported_at") is not None
                    and b.get("catalog_node_id") in expected_node_shas
                    and b.get("media_file_id") in file_ids
                }
                if (
                    item_obj.get("status") == "available"
                    and node_statuses == {"episode-1": "available", "episode-2": "available"}
                    and len(files_list) == 2
                    and len(file_ids) == 2
                    and len(bound_nodes) == 2
                    and len(set(bound_nodes.values())) == 2
                ):
                    return prov_obj
                return None

            step = "boot_restored_1_observe_completion"
            notif_config_block: str | None = None
            if lost_notification:
                receiver = vtn.LostImportReceiver()
                receiver.start()
                notif_config_block = receiver.config_block()

            rest_data_dir = rest_dir / "data"
            rest_data_dir.mkdir(mode=0o700, exist_ok=True)
            os.chmod(rest_data_dir, 0o700)
            rest_active_cfg = rest_dir / "monarr.toml"
            rest_port_1 = vab.free_loopback_port()
            rest_active_cfg.write_bytes(
                build_restored_config(
                    rest_cfg.read_bytes(),
                    src_profile_dir=profile_dir,
                    rest_data_dir=rest_data_dir,
                    rest_db_path=rest_db,
                    bind_addr=f"{vab.HOST}:{rest_port_1}",
                    notification_config_block=notif_config_block,
                )
            )
            os.chmod(rest_active_cfg, 0o600)

            if expected_duties is not None:
                vtd.assert_duties_preserved(
                    rest_db,
                    expected=expected_duties,
                    config_path=rest_active_cfg,
                    label="fresh_restored_before_boot1",
                )

            if receiver is not None:
                receiver.assert_idle()
            fixture.mark_completed()
            t_boot1_start = time.monotonic()
            daemon = vis.MonarrDaemon(binary, rest_active_cfg, env, work_cwd, rest_port_1)
            daemon.start()

            try:
                prov_1 = vab.wait_for(lambda: imported_ready(rest_port_1), timeout=30.0)
            except TimeoutError:
                transfers_now = (
                    privileged_api_json(
                        rest_port_1,
                        "GET",
                        "/api/v1/transfers",
                        auth_token,
                        secrets_and_paths,
                        validator=lambda raw: validate_privileged_transfers_response(
                            raw,
                            expected_save_path=source_dir,
                            secrets_and_paths=secrets_and_paths,
                            pre_removal_secrets=pre_removal_secrets,
                            label="boot1_timeout_transfers",
                        ),
                        expected=(200,),
                    ).get("transfers")
                    or []
                )
                imported_count = len(vri.list_files_under(tv_root))
                raise AssertionError(
                    f"restored daemon did not resume/import pending accepted transfer "
                    f"(transfers={len(transfers_now)}, imported_files={imported_count}, add_calls={fixture.add_calls})"
                ) from None

            node_to_file_1 = assert_tv_provenance(
                prov_1,
                tv_id=tv_id,
                info_hash=info_hash,
                expected_node_shas=expected_node_shas,
                label=step,
            )
            prov_ids_1 = sorted(f.get("media_file_id") for f in prov_1["files"])
            assert_tv_library_statuses(
                rest_port_1,
                auth_token,
                expected_root_path=tv_root,
                secrets_and_paths=secrets_and_paths,
                pre_removal_secrets=pre_removal_secrets,
                expected_statuses={tv_id: "available"},
                label=step,
            )
            tv_files_1 = vri.list_files_under(tv_root)
            assert len(tv_files_1) == 2, f"expected 2 imported files, got {len(tv_files_1)}"
            assert {vab.sha256_file(p) for p in tv_files_1} == {e1_sha, e2_sha}, (
                "imported SHA-256 mismatch"
            )
            t_first_file_verified = time.monotonic()
            first_file_verified_ms = round((t_first_file_verified - t_boot1_start) * 1000.0, 1)
            restore_to_verified_ms = round((t_first_file_verified - t_rest_start) * 1000.0, 1)
            assert not any(NEIGHBOR_NAME in str(p) for p in tv_files_1), (
                "unrelated neighbor unexpectedly imported"
            )
            assert fixture.add_calls == 1 and len(fixture.owner_tags) == 1, (
                f"unexpected client add_calls={fixture.add_calls} after restore"
            )
            assert fixture.login_calls > login_calls_before_restore and fixture.failed_login_calls == 0, (
                f"unexpected qBit login counts on restored boot 1: ok={fixture.login_calls}, "
                f"fail={fixture.failed_login_calls}"
            )
            login_calls_after_boot1 = fixture.login_calls
            assert_inputs_intact(seed_snapshots)
            imported_before = {
                str(p): (vab.sha256_file(p), os.stat(p).st_dev, os.stat(p).st_ino)
                for p in tv_files_1
            }
            if receiver is not None:
                receiver.wait_for_imports(timeout=20.0)

            boot1_proc = daemon.proc
            daemon.stop()
            daemon = None
            assert boot1_proc is not None and boot1_proc.poll() is not None, (
                "boot 1 daemon remained alive after stop before handback"
            )
            _wait_port_released(rest_port_1, label=f"{step}_port_release")
            rc_cp1, _, _ = vos.run_cli(
                binary, ["-c", str(rest_active_cfg), "db", "checkpoint"], env, work_cwd
            )
            assert rc_cp1 == 0, f"restored db checkpoint 1 failed rc={rc_cp1}"
            vos.assert_no_sqlite_sidecars(rest_db, context="restored database after boot 1")
            assert_quiescent_sqlite_integrity(rest_db, vault_secret=vault_secret, label=step)
            assert_completed_sqlite_state(
                rest_db,
                tv_id=tv_id,
                job_id=job_id,
                info_hash=info_hash,
                expected_node_shas=expected_node_shas,
                prov_ids=prov_ids_1,
                node_to_file=node_to_file_1,
                label=step,
            )
            if expected_duties is not None:
                vtd.assert_duties_preserved(
                    rest_db,
                    expected=expected_duties,
                    config_path=rest_active_cfg,
                    label="after_boot1_stop",
                )
            boot1_schema_version = vos.query_sqlite_ro(rest_db, "PRAGMA user_version")
            boot1_receipts = receiver.receipts(rest_db) if receiver is not None else None

            boot2_db = rest_db
            boot2_rest_dir = rest_dir
            boot2_data_dir = rest_data_dir
            boot2_active_cfg = rest_active_cfg
            boot2_base_env = env
            if cold_return:
                step = "cold_return_snapshot_and_restore"
                assert receiver is not None and boot1_receipts is not None and return_binary is not None
                cold_db = vtr.cold_return(
                    binary=binary,
                    root=root,
                    config=rest_active_cfg,
                    db=rest_db,
                    tv_root=tv_root,
                    key_file=key_file,
                    env=env,
                    cwd=work_cwd,
                    secrets=secrets_and_paths,
                    receiver=receiver,
                    receipts=boot1_receipts,
                    expected_node_shas=expected_node_shas,
                )
                assert cold_db != rest_db and cold_db.resolve() != rest_db.resolve(), (
                    "cold_return must restore to a distinct DB path"
                )
                assert cold_db.parent != rest_db.parent, (
                    "cold_return must restore to a distinct root directory"
                )
                assert cold_db.is_file() and not cold_db.is_symlink(), (
                    "cold_return restored DB missing or symlink"
                )
                assert_quiescent_sqlite_integrity(cold_db, vault_secret=vault_secret, label=step)
                assert vos.query_sqlite_ro(cold_db, "PRAGMA user_version") == boot1_schema_version, (
                    f"{step}: schema user_version drifted across cold_return"
                )
                assert receiver.receipts(cold_db) == boot1_receipts, (
                    f"{step}: cold_return receipts do not match boot 1 receipts"
                )

                boot2_db = cold_db
                boot2_rest_dir = cold_db.parent
                boot2_data_dir = boot2_rest_dir / "data"
                boot2_data_dir.mkdir(mode=0o700, exist_ok=True)
                os.chmod(boot2_data_dir, 0o700)
                boot2_active_cfg = boot2_rest_dir / "monarr.toml"
                cold_tmp_dir = boot2_rest_dir / "tmp"
                cold_home_dir = boot2_rest_dir / "home"
                cold_tmp_dir.mkdir(mode=0o700, exist_ok=True)
                cold_home_dir.mkdir(mode=0o700, exist_ok=True)
                os.chmod(cold_tmp_dir, 0o700)
                os.chmod(cold_home_dir, 0o700)
                boot2_base_env = vos.private_env(
                    cold_tmp_dir,
                    cold_home_dir,
                    {
                        "MONARR_VAULT_KEY_FILE": str(key_file),
                        "NO_PROXY": "127.0.0.1,localhost",
                        "no_proxy": "127.0.0.1,localhost",
                    },
                )
                secrets_and_paths.extend(
                    [
                        str(boot2_db),
                        str(boot2_active_cfg),
                        str(boot2_rest_dir / "monarr.toml.recovered"),
                        str(cold_tmp_dir),
                        str(cold_home_dir),
                    ]
                )
                pre_removal_secrets = _non_root_secrets(secrets_and_paths, root)

            if changed_source:
                step = "mutate_completed_seed_before_boot2"
                seed_snapshots[e1_src] = mutate_completed_seed_in_source_dir(
                    e1_src,
                    source_dir=source_dir,
                    sandbox_root=root,
                    tv_root=tv_root,
                    imported_before=imported_before,
                )
                assert_inputs_intact(seed_snapshots)

            step = "boot_restored_2_verify_idempotency"
            boot2_binary, boot2_env = _build_boot2_context(
                binary=binary, return_binary=return_binary, base_env=boot2_base_env
            )
            rest_port_2 = vab.free_loopback_port()
            if cold_return:
                stale_dirs = (profile_dir, rest_dir, tmp_dir, home_dir)
                assert boot2_env.get("HOME") == str(cold_home_dir), (
                    "boot 2 cold_return HOME mismatch"
                )
                assert boot2_env.get("TMPDIR") == str(cold_tmp_dir), (
                    "boot 2 cold_return TMPDIR mismatch"
                )
                assert boot2_env.get("MONARR_VAULT_KEY_FILE") == str(key_file), (
                    "boot 2 cold_return MONARR_VAULT_KEY_FILE mismatch"
                )
                assert key_file.is_file() and not key_file.is_symlink(), (
                    "boot 2 cold_return key_file missing or symlink"
                )
                for env_k, env_v in boot2_env.items():
                    for stale_dir in stale_dirs:
                        assert str(stale_dir) not in env_v, (
                            f"boot 2 cold_return env {env_k} references stale directory {stale_dir}"
                        )
                cold_recovered_cfg = cold_db.parent / "monarr.toml.recovered"
                assert cold_recovered_cfg.is_file() and not cold_recovered_cfg.is_symlink(), (
                    "cold_return second recovered config missing or symlink"
                )
                boot2_cfg_bytes = rebase_cold_return_config(
                    cold_recovered_cfg.read_bytes(),
                    stale_dirs=stale_dirs,
                    rest_data_dir=boot2_data_dir,
                    rest_db_path=boot2_db,
                    bind_addr=f"{vab.HOST}:{rest_port_2}",
                    expect_notifications=(notif_config_block is not None),
                )
                assert vault_secret.encode("utf-8") not in boot2_cfg_bytes, (
                    "boot 2 cold_return config contains plaintext vault secret"
                )
            else:
                boot2_cfg_bytes = build_restored_config(
                    rest_cfg.read_bytes(),
                    src_profile_dir=profile_dir,
                    rest_data_dir=boot2_data_dir,
                    rest_db_path=boot2_db,
                    bind_addr=f"{vab.HOST}:{rest_port_2}",
                    notification_config_block=notif_config_block,
                )
            boot2_active_cfg.write_bytes(boot2_cfg_bytes)
            os.chmod(boot2_active_cfg, 0o600)
            if expected_duties is not None and cold_return:
                vtd.assert_duties_preserved(
                    boot2_db,
                    expected=expected_duties,
                    config_path=boot2_active_cfg,
                    label="cold_return_before_boot2",
                )
            t_boot2_start = time.monotonic()
            daemon = vis.MonarrDaemon(boot2_binary, boot2_active_cfg, boot2_env, work_cwd, rest_port_2)
            daemon.start()

            def transfer_visible_boot2() -> list[dict[str, Any]] | None:
                rows = (
                    privileged_api_json(
                        rest_port_2,
                        "GET",
                        "/api/v1/transfers",
                        auth_token,
                        secrets_and_paths,
                        validator=lambda raw: validate_privileged_transfers_response(
                            raw,
                            expected_save_path=source_dir,
                            secrets_and_paths=secrets_and_paths,
                            pre_removal_secrets=pre_removal_secrets,
                            label="boot2_transfer_visible",
                        ),
                        expected=(200,),
                    ).get("transfers")
                    or []
                )
                matched = [
                    r
                    for r in rows
                    if isinstance(r, dict)
                    and r.get("instance_id") == "origin"
                    and (r.get("info_hash") or "").lower() == info_hash
                ]
                return matched if len(matched) == 1 else None

            vab.wait_for(transfer_visible_boot2, timeout=20.0)
            time.sleep(6.0 if receiver is not None else 2.0)
            if receiver is not None:
                receiver.assert_no_retry()

            prov_2 = privileged_api_json(
                rest_port_2,
                "GET",
                f"/api/v1/library/{tv_id}/provenance",
                auth_token,
                secrets_and_paths,
                validator=lambda raw: validate_privileged_provenance_response(
                    raw,
                    expected_root_path=tv_root,
                    expected_save_path=source_dir,
                    secrets_and_paths=secrets_and_paths,
                    pre_removal_secrets=pre_removal_secrets,
                    label=step,
                ),
                expected=(200,),
            )
            node_to_file_2 = assert_tv_provenance(
                prov_2,
                tv_id=tv_id,
                info_hash=info_hash,
                expected_node_shas=expected_node_shas,
                label=step,
            )
            assert node_to_file_2 == node_to_file_1, "media_file_id mapping changed on second boot"
            assert sorted(f.get("media_file_id") for f in (prov_2.get("files") or [])) == prov_ids_1, (
                "media_file_id set changed on second boot"
            )
            bindings_1 = sorted(
                (
                    b.get("catalog_node_id"),
                    b.get("media_file_id"),
                    b.get("imported_at"),
                )
                for b in (prov_1.get("file_bindings") or [])
                if isinstance(b, dict) and (b.get("info_hash") or "").lower() == info_hash
            )
            bindings_2 = sorted(
                (
                    b.get("catalog_node_id"),
                    b.get("media_file_id"),
                    b.get("imported_at"),
                )
                for b in (prov_2.get("file_bindings") or [])
                if isinstance(b, dict) and (b.get("info_hash") or "").lower() == info_hash
            )
            assert bindings_2 == bindings_1, "file_bindings imported_at or mapping changed on second boot"
            assert_tv_library_statuses(
                rest_port_2,
                auth_token,
                expected_root_path=tv_root,
                secrets_and_paths=secrets_and_paths,
                pre_removal_secrets=pre_removal_secrets,
                expected_statuses={tv_id: "available"},
                label=step,
            )
            imported_after = {
                str(p): (vab.sha256_file(p), os.stat(p).st_dev, os.stat(p).st_ino)
                for p in vri.list_files_under(tv_root)
            }
            assert imported_after == imported_before, "imported TV files changed on second boot"
            assert fixture.add_calls == 1 and fixture.owner_tags == [f"monarr-{job_id}"], (
                f"duplicate client add or owner tag drift on second boot: add_calls={fixture.add_calls}"
            )
            assert fixture.login_calls > login_calls_after_boot1 and fixture.failed_login_calls == 0, (
                f"unexpected qBit login counts on restored boot 2: ok={fixture.login_calls}, "
                f"fail={fixture.failed_login_calls}"
            )
            assert_inputs_intact(seed_snapshots)
            boot2_verified_ms = round((time.monotonic() - t_boot2_start) * 1000.0, 1)

            boot2_proc = daemon.proc
            daemon.stop()
            daemon = None
            assert boot2_proc is not None and boot2_proc.poll() is not None, (
                "boot 2 daemon remained alive after stop"
            )
            _wait_port_released(rest_port_2, label=f"{step}_port_release")
            rc_cp2, _, _ = vos.run_cli(
                boot2_binary, ["-c", str(boot2_active_cfg), "db", "checkpoint"], boot2_env, work_cwd
            )
            assert rc_cp2 == 0, f"restored db checkpoint 2 failed rc={rc_cp2}"
            vos.assert_no_sqlite_sidecars(boot2_db, context="restored database after boot 2")
            assert_quiescent_sqlite_integrity(boot2_db, vault_secret=vault_secret, label=step)
            assert_completed_sqlite_state(
                boot2_db,
                tv_id=tv_id,
                job_id=job_id,
                info_hash=info_hash,
                expected_node_shas=expected_node_shas,
                prov_ids=prov_ids_1,
                node_to_file=node_to_file_1,
                label=step,
            )
            if expected_duties is not None:
                vtd.assert_duties_preserved(
                    boot2_db,
                    expected=expected_duties,
                    config_path=boot2_active_cfg,
                    label="after_boot2_stop",
                )
                if cold_return:
                    vtd.assert_duties_preserved(
                        rest_db,
                        expected=expected_duties,
                        config_path=rest_active_cfg,
                        label="after_cold_return_boot1_db_intact",
                    )
            assert vos.query_sqlite_ro(boot2_db, "PRAGMA user_version") == boot1_schema_version, (
                f"{step}: schema user_version changed across second boot"
            )
            if receiver is not None:
                boot2_receipts = receiver.receipts(boot2_db)
                assert boot2_receipts == boot1_receipts, (
                    f"{step}: notification receipts changed across second boot"
                )
                if cold_return:
                    assert receiver.receipts(rest_db) == boot1_receipts, (
                        f"{step}: boot 1 DB receipts altered across cold_return boot 2"
                    )
            rest_attempts_final, rest_holds_final = snapshot_attempt_and_hold_rows(boot2_db)
            final_comparison = compare_attempts_and_holds(
                orig_attempts,
                orig_holds,
                rest_attempts_final,
                rest_holds_final,
                label=step,
            )
            measurements = format_trial_measurements(
                snapshot_ms=snapshot_ms,
                restore_ms=restore_ms,
                first_file_verified_ms=first_file_verified_ms,
                restore_to_verified_ms=restore_to_verified_ms,
                boot2_verified_ms=boot2_verified_ms,
                comparison=final_comparison,
                verified_files=len(imported_after),
                expected_files=len(expected_node_shas),
                secrets_and_paths=secrets_and_paths,
                shadow_used=shadow,
                return_used=(return_binary is not None),
                restore_fault=restore_fault,
                lost_notification_used=lost_notification,
                cold_return_used=cold_return,
                duties_preserved=(expected_duties is not None),
                changed_source_used=changed_source,
            )

            print(
                "PASS P17-C TV restored transfer trial: pending transfer snapshotted/restored, "
                "completed on restored DB with single import, zero duplicate adds/attempts, "
                f"and intact input identity across two boots ({measurements})"
            )
        except Exception as exc:
            raise SystemExit(
                f"FAIL step={step}: {type(exc).__name__}: {redact_text(str(exc), secrets_and_paths)}"
            ) from None
        finally:
            try:
                if daemon is not None:
                    daemon.stop()
            finally:
                try:
                    _cleanup_active_children(active_children)
                finally:
                    try:
                        if receiver is not None:
                            receiver.stop()
                    finally:
                        fixture.stop()


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    binary = str(Path(vab.validate_environment(args.binary)).resolve())
    return_binary = (
        _validate_return_binary(args.return_binary)
        if args.return_binary is not None
        else None
    )
    verify_local_regressions()
    run_trial(
        binary,
        shadow=args.shadow,
        return_binary=return_binary,
        restore_fault=args.restore_fault,
        lost_notification=args.lost_notification,
        cold_return=args.cold_return,
        preserve_duties=args.preserve_duties,
        changed_source=args.changed_source,
    )
    return 0


if __name__ == "__main__":
    sys.excepthook = vos.redacted_excepthook
    raise SystemExit(main())
