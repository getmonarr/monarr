#!/usr/bin/env python3
"""Standalone daemon HTTP verification for P11-C / P12-C reader validation.

Exercises real production ``POST /api/v1/manual-import`` on ``book`` (EPUB) and
``comic`` / ``manga`` (CBZ) catalog occurrences against a disposable loopback
``monarr`` daemon configured with native reader modules only (``book_catalog``
and ``illustrated_catalog`` enabled; TV, movies, feeds, and music disabled):
  1. Isolated private temp directories, config, SQLite DB, and environment.
  2. Explicit library item + monitored occurrence node creation via HTTP API.
  3. Bounded negative-control boots (book-only, illustrated-only, and both
     disabled with TV alone) after seed and before import: disabled module
     list access is refused for its kinds, enabled kinds remain available, and
     no catalog or filesystem mutation occurs.
  4. Negative reader validation (corrupt missing-spine EPUB, truncated-page
     CBZ with valid extensions) -> exact ``offline reader validation failed``
     refusal, zero library files, zero provenance mappings.
  5. Positive manual-import -> single import per occurrence, exact raw bytes and
     SHA-256 match between source and library copy, source untouched, complete
     provenance coverage, and duplicate/hold refusal on replay.
  6. Clean daemon stop, read-only SQLite inspection, daemon restart, reopened
     ``available`` status with one exact mapping, and replay refusal after
     restart.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import io
import json
import os
import re
import secrets
import shutil
import subprocess as sp
import sys
import tempfile
import xml.sax.saxutils
import zipfile
from http.cookies import SimpleCookie
from pathlib import Path
from typing import Any, NamedTuple

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_arr_backup as vab  # noqa: E402
import verify_reader_check as vrc  # noqa: E402


READER_REFUSAL_SUBSTRING = "offline reader validation failed"


def write_reader_import_config(
    cfg_path: Path,
    *,
    data_dir: Path,
    db_path: Path,
    dl_root: Path,
    book_root: Path,
    tv_root: Path,
    movie_root: Path,
    music_root: Path,
    staging_dir: Path,
    port: int,
    auth_token: str,
    media_tv: bool = False,
    book_catalog: bool = True,
    illustrated_catalog: bool = True,
    mediaserver: bool = False,
    enable_ui: bool = False,
) -> None:
    mediaserver_section = (
        "\n[mediaserver]\nenable_web_player = true\n" if mediaserver else ""
    )
    cfg_text = f"""[general]
instance_name = "reader-import-verify"
data_dir = {json.dumps(str(data_dir))}
db_path = {json.dumps(str(db_path))}
log_level = "info"
log_json = false
lock_runtime_mutations = false

[modules]
indexers = false
bt_external = false
usenet = false
media_tv = {str(media_tv).lower()}
media_movies = false
media_subtitles = false
media_feeds = false
music_catalog = false
book_catalog = {str(book_catalog).lower()}
illustrated_catalog = {str(illustrated_catalog).lower()}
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
mediaserver = {str(mediaserver).lower()}
plex = false
web = true
mcp = false

[storage]
download_roots = [{json.dumps(str(dl_root))}]
media_roots = [{json.dumps(str(book_root))}]
staging_dir = {json.dumps(str(staging_dir))}
import_mode = "copy"

[media]
tv_root = {json.dumps(str(tv_root))}
movie_root = {json.dumps(str(movie_root))}
music_root = {json.dumps(str(music_root))}
book_root = {json.dumps(str(book_root))}
auto_import_on_complete = false

[web]
bind_addr = "{vab.HOST}:{port}"
auth_token = {json.dumps(auth_token)}
auth_bypass_local_lan = false
enable_ui = {str(enable_ui).lower()}
enable_mcp_http = false
enable_requests_portal = false
{mediaserver_section}"""
    cfg_path.write_text(cfg_text, encoding="utf-8")
    os.chmod(cfg_path, 0o600)


def list_files_under(root: Path) -> list[Path]:
    if not root.exists():
        return []
    return sorted(p for p in root.rglob("*") if p.is_file())


def local_api_json(
    port: int,
    method: str,
    path: str,
    auth_token: str,
    secrets_and_paths: list[str],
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
        raise AssertionError(f"{method} {path} returned HTTP {status}, expected {expected}")
    vab.assert_no_leaks(data, secrets_and_paths)
    return json.loads(data.decode("utf-8"))


def assert_auth_negatives(
    port: int,
    auth_token: str,
    leak_checks: list[str],
) -> None:
    bad_token = secrets.token_hex(32)
    for label, headers in (
        ("missing_auth", None),
        ("x_api_key_rejected", {"X-Api-Key": auth_token}),
        ("bad_bearer_token", {"Authorization": f"Bearer {bad_token}"}),
    ):
        status, data, _ = vab.raw_http(port, "GET", "/api/v1/library", headers=headers)
        if status != 401:
            raise AssertionError(f"{label}: GET /api/v1/library returned HTTP {status}, expected 401")
        vab.assert_no_leaks(data, leak_checks)


def assert_library_statuses(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    expected_statuses: dict[str, str],
    label: str,
) -> None:
    resp = local_api_json(
        port, "GET", "/api/v1/library", auth_token, secrets_and_paths, expected=(200,)
    )
    items = resp.get("items") or []
    by_id = {item.get("id"): item for item in items if isinstance(item, dict)}
    for item_id, expected_status in expected_statuses.items():
        item = by_id.get(item_id)
        if item is None:
            raise AssertionError(f"{label}: missing library item {item_id}")
        actual_status = item.get("status")
        if actual_status != expected_status:
            raise AssertionError(
                f"{label}: library item {item_id} status={actual_status!r}, expected {expected_status!r}"
            )


def assert_library_kind_refused(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    kind: str,
    expected_module: str,
    label: str,
) -> None:
    status, data, headers = vab.raw_http(
        port,
        "GET",
        f"/api/v1/library?kind={kind}",
        headers={"Authorization": f"Bearer {auth_token}"},
    )
    if status != 503:
        raise AssertionError(
            f"{label}: GET /api/v1/library?kind={kind} returned HTTP {status}, expected 503"
        )
    vab.assert_no_leaks(data, secrets_and_paths)
    if headers.get("x-monarr-module-unavailable") != "1":
        raise AssertionError(
            f"{label}: missing x-monarr-module-unavailable=1 header: {headers}"
        )
    if headers.get("x-monarr-module-state") != "disabled":
        raise AssertionError(
            f"{label}: expected x-monarr-module-state='disabled', got {headers.get('x-monarr-module-state')!r}"
        )
    body = json.loads(data.decode("utf-8"))
    if body.get("code") != "module_disabled" or body.get("state") != "disabled":
        raise AssertionError(f"{label}: unexpected disabled module payload: {body}")
    if body.get("module") != expected_module:
        raise AssertionError(
            f"{label}: expected module {expected_module!r}, got {body.get('module')!r}"
        )


def assert_library_kind_available(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    kind: str,
    expected_statuses: dict[str, str],
    label: str,
) -> None:
    resp = local_api_json(
        port,
        "GET",
        f"/api/v1/library?kind={kind}",
        auth_token,
        secrets_and_paths,
        expected=(200,),
    )
    items = resp.get("items") or []
    by_id = {item.get("id"): item for item in items if isinstance(item, dict)}
    for item_id, expected_status in expected_statuses.items():
        item = by_id.get(item_id)
        if item is None:
            raise AssertionError(f"{label}: missing {kind} item {item_id}")
        if item.get("kind") != kind:
            raise AssertionError(
                f"{label}: item {item_id} kind={item.get('kind')!r}, expected {kind!r}"
            )
        if item.get("status") != expected_status:
            raise AssertionError(
                f"{label}: item {item_id} status={item.get('status')!r}, expected {expected_status!r}"
            )


def _expected_node_ids(spec: dict[str, Any]) -> list[str]:
    if "occurrences" in spec:
        return [occ["node_id"] for occ in spec["occurrences"]]
    if "node_ids" in spec:
        return list(spec["node_ids"])
    return [spec["node_id"]]


def assert_seeded_unmutated(
    db_path: Path,
    specs: list[dict[str, Any]],
    label: str,
) -> None:
    for spec in specs:
        item_rows = vab.query_sqlite_ro(
            db_path,
            "SELECT status, root_path FROM catalog_items WHERE id = ?",
            (spec["item_id"],),
        )
        if item_rows != [("wanted", str(spec["item_root"]))]:
            raise AssertionError(
                f"{label} ({spec['label']}): catalog_items mutated: {item_rows}"
            )
        node_rows = vab.query_sqlite_ro(
            db_path,
            "SELECT id, status FROM catalog_nodes WHERE catalog_item_id = ?",
            (spec["item_id"],),
        )
        expected_nodes = sorted((nid, "wanted") for nid in _expected_node_ids(spec))
        if sorted(node_rows) != expected_nodes:
            raise AssertionError(
                f"{label} ({spec['label']}): catalog_nodes mutated: {node_rows} != {expected_nodes}"
            )
        file_rows = vab.query_sqlite_ro(
            db_path,
            "SELECT id, path FROM media_files WHERE catalog_item_id = ?",
            (spec["item_id"],),
        )
        if file_rows:
            raise AssertionError(
                f"{label} ({spec['label']}): unexpected media_files rows: {file_rows}"
            )
        item_files = list_files_under(spec["item_root"] / spec["title"])
        if item_files:
            raise AssertionError(
                f"{label} ({spec['label']}): unexpected library files created: {item_files}"
            )


def verify_negative_control_boots(
    *,
    binary: str,
    cfg_path: Path,
    cfg_kwargs: dict[str, Any],
    port: int,
    env: dict[str, str],
    cwd_dir: Path,
    active_children: list[Any],
    auth_token: str,
    secrets_and_paths: list[str],
    db_path: Path,
    specs: list[dict[str, Any]],
) -> None:
    cases = (
        {
            "label": "neg-book-only",
            "media_tv": False,
            "book_catalog": True,
            "illustrated_catalog": False,
            "enabled_kinds": ("book",),
            "disabled_kinds": (("comic", "media-illustrated"), ("manga", "media-illustrated")),
        },
        {
            "label": "neg-illustrated-only",
            "media_tv": False,
            "book_catalog": False,
            "illustrated_catalog": True,
            "enabled_kinds": ("comic", "manga"),
            "disabled_kinds": (("book", "media-books"),),
        },
        {
            "label": "neg-both-disabled-tv-only",
            "media_tv": True,
            "book_catalog": False,
            "illustrated_catalog": False,
            "enabled_kinds": (),
            "disabled_kinds": (
                ("book", "media-books"),
                ("comic", "media-illustrated"),
                ("manga", "media-illustrated"),
            ),
        },
    )
    for case in cases:
        write_reader_import_config(
            cfg_path,
            **cfg_kwargs,
            media_tv=case["media_tv"],
            book_catalog=case["book_catalog"],
            illustrated_catalog=case["illustrated_catalog"],
        )
        proc = vab.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)
        for kind, expected_module in case["disabled_kinds"]:
            assert_library_kind_refused(
                port,
                auth_token,
                secrets_and_paths,
                kind,
                expected_module,
                f"{case['label']}:{kind}",
            )
        for kind in case["enabled_kinds"]:
            expected_items = {
                spec["item_id"]: "wanted" for spec in specs if spec["kind"] == kind
            }
            assert_library_kind_available(
                port,
                auth_token,
                secrets_and_paths,
                kind,
                expected_items,
                f"{case['label']}:{kind}",
            )
        vab.stop_monarr(proc, active_children)
        assert_seeded_unmutated(db_path, specs, case["label"])


def assert_provenance_empty(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    item_id: str,
    node_id: str | list[str],
    label: str,
) -> None:
    expected_missing = sorted([node_id] if isinstance(node_id, str) else list(node_id))
    prov = local_api_json(
        port,
        "GET",
        f"/api/v1/library/{item_id}/provenance",
        auth_token,
        secrets_and_paths,
        expected=(200,),
    )
    files = prov.get("files") or []
    if files:
        raise AssertionError(f"{label}: expected no provenance files after refusal, got {files}")
    coverage = prov.get("coverage") or {}
    if coverage.get("complete") is not False:
        raise AssertionError(f"{label}: expected coverage.complete=False, got {coverage}")
    if coverage.get("covered") != []:
        raise AssertionError(f"{label}: expected coverage.covered=[], got {coverage}")
    if sorted(coverage.get("missing") or []) != expected_missing:
        raise AssertionError(
            f"{label}: expected coverage.missing={expected_missing}, got {coverage}"
        )


def assert_provenance_state(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    item_id: str,
    *,
    expected_status: str,
    expected_complete: bool,
    expected_covered: list[str],
    expected_missing: list[str],
    expected_files: list[tuple[str, Path]],
    label: str,
) -> None:
    prov = local_api_json(
        port,
        "GET",
        f"/api/v1/library/{item_id}/provenance",
        auth_token,
        secrets_and_paths,
        expected=(200,),
    )
    item = prov.get("item") or {}
    if item.get("status") != expected_status:
        raise AssertionError(
            f"{label}: expected item status {expected_status!r}, got {item.get('status')!r}"
        )
    files = prov.get("files") or []
    if len(files) != len(expected_files):
        raise AssertionError(
            f"{label}: expected {len(expected_files)} provenance file(s), got {len(files)}: {files}"
        )
    actual_pairs = sorted(
        (f.get("media_file_id"), Path(f.get("path", "")).resolve()) for f in files
    )
    expected_pairs = sorted((fid, dest.resolve()) for fid, dest in expected_files)
    if actual_pairs != expected_pairs:
        raise AssertionError(
            f"{label}: provenance file mismatch: {actual_pairs} != {expected_pairs}"
        )
    coverage = prov.get("coverage") or {}
    if coverage.get("complete") is not expected_complete:
        raise AssertionError(
            f"{label}: expected coverage.complete={expected_complete}, got {coverage}"
        )
    if sorted(coverage.get("covered") or []) != sorted(expected_covered):
        raise AssertionError(
            f"{label}: expected coverage.covered={sorted(expected_covered)}, got {coverage}"
        )
    if sorted(coverage.get("missing") or []) != sorted(expected_missing):
        raise AssertionError(
            f"{label}: expected coverage.missing={sorted(expected_missing)}, got {coverage}"
        )


def assert_provenance_complete(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    item_id: str,
    node_id: str,
    expected_file_id: str,
    expected_dest: Path,
    label: str,
) -> None:
    assert_provenance_state(
        port,
        auth_token,
        secrets_and_paths,
        item_id,
        expected_status="available",
        expected_complete=True,
        expected_covered=[node_id],
        expected_missing=[],
        expected_files=[(expected_file_id, expected_dest)],
        label=label,
    )


def submit_manual_import(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    *,
    src_path: Path,
    item_id: str,
    node_id: str,
    release_title: str,
) -> dict[str, Any]:
    return local_api_json(
        port,
        "POST",
        "/api/v1/manual-import",
        auth_token,
        secrets_and_paths,
        payload={
            "items": [
                {
                    "path": str(src_path),
                    "catalog_item_id": item_id,
                    "node_ids": [node_id],
                    "release_title": release_title,
                }
            ]
        },
        expected=(200,),
    )


def assert_import_refused(
    resp: dict[str, Any],
    *,
    label: str,
) -> str:
    imported = resp.get("imported") or []
    failed = resp.get("failed") or []
    if imported:
        raise AssertionError(f"{label}: archive unexpectedly imported: {imported}")
    if len(failed) != 1:
        raise AssertionError(f"{label}: expected exactly 1 failed entry, got {failed}")
    err = str(failed[0].get("error") or "").strip()
    if not err:
        raise AssertionError(f"{label}: expected non-empty error on refusal, got {failed[0]!r}")
    return err


def assert_refused_by_reader_validator(
    resp: dict[str, Any],
    *,
    label: str,
) -> None:
    err = assert_import_refused(resp, label=label)
    if READER_REFUSAL_SUBSTRING not in err:
        raise AssertionError(
            f"{label}: expected '{READER_REFUSAL_SUBSTRING}' refusal, got error={err!r}"
        )


def assert_replay_held(
    resp: dict[str, Any],
    *,
    label: str,
) -> None:
    imported = resp.get("imported") or []
    failed = resp.get("failed") or []
    if imported:
        raise AssertionError(f"{label}: replay unexpectedly imported duplicate: {imported}")
    if len(failed) != 1:
        raise AssertionError(f"{label}: expected 1 failed/held entry on replay, got {failed}")


def build_comic_info_xml(
    *,
    series: str | None = None,
    number: str | int | None = None,
    volume: str | int | None = None,
    language_iso: str | None = None,
    page_count: int = 3,
) -> bytes:
    """Build deterministic ComicInfo.xml bytes for CBZ identity fixtures."""
    lines = ['<?xml version="1.0" encoding="UTF-8"?>', "<ComicInfo>"]
    if series is not None:
        lines.append(f"  <Series>{xml.sax.saxutils.escape(str(series))}</Series>")
    if number is not None:
        lines.append(f"  <Number>{xml.sax.saxutils.escape(str(number))}</Number>")
    if volume is not None:
        lines.append(f"  <Volume>{xml.sax.saxutils.escape(str(volume))}</Volume>")
    if language_iso is not None:
        lines.append(
            f"  <LanguageISO>{xml.sax.saxutils.escape(str(language_iso))}</LanguageISO>"
        )
    lines.append(f"  <PageCount>{page_count}</PageCount>")
    lines.append("</ComicInfo>")
    return ("\n".join(lines) + "\n").encode("utf-8")


def build_variant_valid_cbz(
    path: Path,
    language_iso: str,
    *,
    series: str | None = None,
    number: str | int | None = None,
    volume: str | int | None = None,
) -> list[dict[str, object]]:
    """Build a valid CBZ with identical natural page names but distinct image/archive bytes."""
    p1_bytes, p1_sha = vrc.make_rgb_png(
        2, 2, [(11, 22, 33), (44, 55, 66), (77, 88, 99), (110, 121, 132)]
    )
    p2_bytes, p2_sha = vrc.make_rgb_png(
        3,
        2,
        [
            (16, 26, 36),
            (46, 56, 66),
            (76, 86, 96),
            (106, 116, 126),
            (136, 146, 156),
            (166, 176, 186),
        ],
    )
    p10_bytes, p10_sha = vrc.make_rgb_png(
        2,
        3,
        [(6, 16, 26), (36, 46, 56), (66, 76, 86), (96, 106, 116), (126, 136, 146), (156, 166, 176)],
    )
    comic_info = build_comic_info_xml(
        series=series,
        number=number,
        volume=volume,
        language_iso=language_iso,
        page_count=3,
    )
    vrc.write_zip(
        path,
        [
            ("ComicInfo.xml", comic_info),
            ("page10.png", p10_bytes),
            ("page1.png", p1_bytes),
            ("page2.png", p2_bytes),
        ],
    )
    return [
        {
            "path": "page1.png",
            "format": "png",
            "width": 2,
            "height": 2,
            "encoded_bytes": len(p1_bytes),
            "decoded_rgba_bytes": 2 * 2 * 4,
            "rgba_sha256": p1_sha,
        },
        {
            "path": "page2.png",
            "format": "png",
            "width": 3,
            "height": 2,
            "encoded_bytes": len(p2_bytes),
            "decoded_rgba_bytes": 3 * 2 * 4,
            "rgba_sha256": p2_sha,
        },
        {
            "path": "page10.png",
            "format": "png",
            "width": 2,
            "height": 3,
            "encoded_bytes": len(p10_bytes),
            "decoded_rgba_bytes": 2 * 3 * 4,
            "rgba_sha256": p10_sha,
        },
    ]


def verify_cbz_sqlite_proof(
    *,
    binary: Path,
    db_path: Path,
    src_path: Path,
    src_sha: str,
    media_file_id: str,
    rc_root: Path,
    label: str,
) -> list[str]:
    rc_cwd = rc_root / "cwd"
    rc_home = rc_root / "home"
    rc_cwd.mkdir(parents=True, exist_ok=True)
    rc_home.mkdir(parents=True, exist_ok=True)
    rc_proc = vrc.run_reader_check(binary, src_path, rc_cwd, vrc.make_isolated_env(rc_home))
    vrc.assert_no_stray_state(rc_cwd, rc_home, f"{label}:reader-check")
    manifest = vrc.assert_positive_result(rc_proc, f"{label}:reader-check", "cbz")
    if manifest.get("source_sha256") != src_sha:
        raise AssertionError(
            f"{label}: reader-check source_sha256 {manifest.get('source_sha256')!r} != {src_sha!r}"
        )
    manifest_pages = manifest.get("pages")
    if not isinstance(manifest_pages, list) or not manifest_pages:
        raise AssertionError(f"{label}: reader-check missing pages: {manifest!r}")
    if manifest.get("page_count") != len(manifest_pages):
        raise AssertionError(
            f"{label}: reader-check page_count {manifest.get('page_count')!r} != {len(manifest_pages)}"
        )

    expected_rev = bytes.fromhex(src_sha)
    rev_rows = vab.query_sqlite_ro(
        db_path,
        "SELECT sha256 FROM media_file_revisions WHERE media_file_id = ?",
        (media_file_id,),
    )
    if rev_rows != [(expected_rev,)]:
        raise AssertionError(
            f"{label}: media_file_revisions mismatch: {rev_rows!r} != {[(expected_rev,)]!r}"
        )

    rp_rows = vab.query_sqlite_ro(
        db_path,
        """
        SELECT revision, page_index, page_count, width, height, encoded_sha256, rgba_sha256
        FROM reader_pages
        WHERE media_file_id = ?
        ORDER BY page_index ASC
        """,
        (media_file_id,),
    )
    if len(rp_rows) != len(manifest_pages):
        raise AssertionError(
            f"{label}: expected {len(manifest_pages)} reader_pages rows, got {len(rp_rows)}"
        )

    page_names: list[str] = []
    with zipfile.ZipFile(src_path, "r") as zf:
        for expected_idx, (row, m_page) in enumerate(zip(rp_rows, manifest_pages), start=1):
            rev_blob, page_index, page_count, width, height, encoded_blob, rgba_blob = row
            if rev_blob != expected_rev:
                raise AssertionError(
                    f"{label}: page {expected_idx} revision mismatch: {rev_blob!r} != {expected_rev!r}"
                )
            if page_index != expected_idx:
                raise AssertionError(
                    f"{label}: expected 1-based page_index {expected_idx}, got {page_index}"
                )
            if page_count != len(manifest_pages):
                raise AssertionError(
                    f"{label}: page {expected_idx} page_count {page_count} != {len(manifest_pages)}"
                )
            if width != m_page["width"] or height != m_page["height"]:
                raise AssertionError(
                    f"{label}: page {expected_idx} dims {(width, height)} != {(m_page['width'], m_page['height'])}"
                )
            page_path = str(m_page["path"])
            expected_encoded = hashlib.sha256(zf.read(page_path)).digest()
            if encoded_blob != expected_encoded:
                raise AssertionError(
                    f"{label}: page {expected_idx} ({page_path}) encoded_sha256 mismatch"
                )
            expected_rgba = bytes.fromhex(str(m_page["rgba_sha256"]))
            if rgba_blob != expected_rgba:
                raise AssertionError(
                    f"{label}: page {expected_idx} ({page_path}) rgba_sha256 mismatch"
                )
            page_names.append(page_path)
    return page_names


def _other_sha256_hex(sha_hex: str) -> str:
    flipped = "0" if sha_hex[0] != "0" else "1"
    return flipped + sha_hex[1:]


def assert_exact_keys(obj: Any, expected_keys: set[str], stage: str) -> None:
    if not isinstance(obj, dict) or set(obj.keys()) != expected_keys:
        actual = sorted(obj.keys()) if isinstance(obj, dict) else type(obj).__name__
        raise AssertionError(
            f"{stage}: unexpected JSON keys {actual}, expected {sorted(expected_keys)}"
        )


class Viewer(NamedTuple):
    """Somebody who signed in to read."""

    user_id: str
    session: str


def media_request(
    port: int,
    method: str,
    path: str,
    *,
    stage: str,
    leak_checks: list[str],
    session: str | None = None,
    auth_token: str | None = None,
    claimed_user: str | None = None,
    payload: dict[str, Any] | None = None,
    expected: tuple[int, ...] = (200,),
) -> tuple[int, bytes, dict[str, str]]:
    headers: dict[str, str] = {}
    if session is not None:
        headers["Cookie"] = f"monarr_session={session}"
    if auth_token is not None:
        headers["Authorization"] = f"Bearer {auth_token}"
    if claimed_user is not None:
        headers["X-Monarr-User"] = claimed_user
    body: bytes | None = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(payload).encode("utf-8")
    status, data, resp_headers = vab.raw_http(port, method, path, body=body, headers=headers)
    if status not in expected:
        raise AssertionError(
            f"{stage}: {method} {path} returned HTTP {status}, expected {expected}"
        )
    if status != 200 or resp_headers.get("content-type", "").lower().startswith("application/json"):
        vab.assert_no_leaks(data, leak_checks)
    return status, data, resp_headers


def media_json(
    port: int,
    method: str,
    path: str,
    *,
    stage: str,
    leak_checks: list[str],
    session: str,
    payload: dict[str, Any] | None = None,
    expected: tuple[int, ...] = (200,),
) -> dict[str, Any]:
    _, data, _ = media_request(
        port,
        method,
        path,
        stage=stage,
        leak_checks=leak_checks,
        session=session,
        payload=payload,
        expected=expected,
    )
    parsed = json.loads(data.decode("utf-8"))
    if not isinstance(parsed, dict):
        raise AssertionError(f"{stage}: expected JSON object, got {type(parsed).__name__}")
    return parsed


def load_cbz_expected_pages(
    src_path: Path,
    pages_meta: list[dict[str, object]],
) -> list[dict[str, Any]]:
    expected: list[dict[str, Any]] = []
    with zipfile.ZipFile(src_path, "r") as zf:
        for idx, meta in enumerate(pages_meta, start=1):
            page_path = str(meta["path"])
            raw = zf.read(page_path)
            expected.append(
                {
                    "page_index": idx,
                    "path": page_path,
                    "width": int(meta["width"]),
                    "height": int(meta["height"]),
                    "bytes": raw,
                    "sha256": hashlib.sha256(raw).hexdigest(),
                }
            )
    return expected


def verify_native_manifest_and_pages(
    port: int,
    leak_checks: list[str],
    occ: dict[str, Any],
    *,
    session: str,
    expected_progress: dict[str, Any] | None,
    stage: str,
) -> None:
    media_file_id = str(occ["media_file_id"])
    revision = str(occ["src_sha"])
    expected_pages: list[dict[str, Any]] = occ["expected_pages"]

    manifest = media_json(
        port,
        "GET",
        f"/media/reader/items/{media_file_id}/manifest",
        stage=f"{stage}:manifest",
        leak_checks=leak_checks,
        session=session,
        expected=(200,),
    )
    assert_exact_keys(
        manifest,
        {"media_file_id", "revision", "page_count", "pages", "progress"},
        f"{stage}:manifest",
    )
    if manifest["media_file_id"] != media_file_id:
        raise AssertionError(
            f"{stage}: manifest media_file_id={manifest['media_file_id']!r} != {media_file_id!r}"
        )
    if manifest["revision"] != revision or manifest["revision"] != revision.lower():
        raise AssertionError(
            f"{stage}: manifest revision={manifest['revision']!r} != {revision!r}"
        )
    if manifest["page_count"] != len(expected_pages):
        raise AssertionError(
            f"{stage}: manifest page_count={manifest['page_count']!r} != {len(expected_pages)}"
        )
    actual_progress = manifest["progress"]
    if expected_progress is None:
        if actual_progress is not None:
            raise AssertionError(
                f"{stage}: expected null progress, got {actual_progress!r}"
            )
    else:
        assert_exact_keys(actual_progress, {"page_index", "completed"}, f"{stage}:progress")
        if actual_progress != expected_progress:
            raise AssertionError(
                f"{stage}: manifest progress={actual_progress!r} != {expected_progress!r}"
            )

    pages = manifest["pages"]
    if not isinstance(pages, list) or len(pages) != len(expected_pages):
        raise AssertionError(
            f"{stage}: manifest pages length mismatch: {pages!r}"
        )
    for idx, (actual_p, expected_p) in enumerate(zip(pages, expected_pages), start=1):
        assert_exact_keys(actual_p, {"page_index", "width", "height"}, f"{stage}:page-meta:{idx}")
        if actual_p["page_index"] != idx:
            raise AssertionError(
                f"{stage}: page {idx} index={actual_p['page_index']!r} != {idx}"
            )
        if actual_p["width"] != expected_p["width"] or actual_p["height"] != expected_p["height"]:
            raise AssertionError(
                f"{stage}: page {idx} dims={(actual_p['width'], actual_p['height'])} != {(expected_p['width'], expected_p['height'])}"
            )

        _, raw_page, headers = media_request(
            port,
            "GET",
            f"/media/reader/items/{media_file_id}/pages/{idx}?revision={revision}",
            stage=f"{stage}:page:{idx}",
            leak_checks=leak_checks,
            session=session,
            expected=(200,),
        )
        cache_control = headers.get("cache-control", "").lower()
        if "no-store" not in cache_control:
            raise AssertionError(
                f"{stage}: page {idx} missing no-store Cache-Control: {cache_control!r}"
            )
        nosniff = headers.get("x-content-type-options", "").lower()
        if nosniff != "nosniff":
            raise AssertionError(
                f"{stage}: page {idx} missing nosniff X-Content-Type-Options: {nosniff!r}"
            )
        content_type = headers.get("content-type", "").lower()
        if not content_type.startswith("image/png"):
            raise AssertionError(
                f"{stage}: page {idx} unexpected Content-Type: {content_type!r}"
            )
        actual_sha = hashlib.sha256(raw_page).hexdigest()
        if actual_sha != expected_p["sha256"] or raw_page != expected_p["bytes"]:
            raise AssertionError(
                f"{stage}: page {idx} digest/bytes mismatch: {actual_sha} != {expected_p['sha256']}"
            )


def verify_native_pages_negative_controls(
    port: int,
    auth_token: str,
    viewers: dict[str, Viewer],
    leak_checks: list[str],
    comic_occ: dict[str, Any],
    book_occ: dict[str, Any],
) -> None:
    comic_id = str(comic_occ["media_file_id"])
    comic_rev = str(comic_occ["src_sha"])
    stale_rev = _other_sha256_hex(comic_rev)
    book_id = str(book_occ["media_file_id"])
    book_rev = str(book_occ["src_sha"])
    bad_token = secrets.token_hex(32)

    # The sign-in says who is reading. A request that names somebody else is refused.
    someone_else = viewers["viewer-b"].user_id
    for auth_label, who, expected_codes in (
        ("missing-auth", {"claimed_user": someone_else}, (401,)),
        ("bad-token", {"auth_token": bad_token, "claimed_user": someone_else}, (401,)),
        ("bad-session", {"session": bad_token}, (401,)),
        ("session-as-other", {"session": viewers["viewer-a"].session, "claimed_user": someone_else}, (403,)),
        ("admin-token-as-other", {"auth_token": auth_token, "claimed_user": someone_else}, (403,)),
    ):
        media_request(
            port,
            "GET",
            f"/media/reader/items/{comic_id}/manifest",
            stage=f"neg-auth:{auth_label}:manifest",
            leak_checks=leak_checks,
            **who,
            expected=expected_codes,
        )
        media_request(
            port,
            "GET",
            f"/media/reader/items/{comic_id}/pages/1?revision={comic_rev}",
            stage=f"neg-auth:{auth_label}:page",
            leak_checks=leak_checks,
            **who,
            expected=expected_codes,
        )
        media_request(
            port,
            "POST",
            f"/media/reader/items/{comic_id}/progress",
            stage=f"neg-auth:{auth_label}:progress",
            leak_checks=leak_checks,
            **who,
            payload={"revision": comic_rev, "page_index": 1},
            expected=expected_codes,
        )

    for bad_page in (0, 4):
        media_request(
            port,
            "GET",
            f"/media/reader/items/{comic_id}/pages/{bad_page}?revision={comic_rev}",
            stage=f"neg-bad-page:get:{bad_page}",
            leak_checks=leak_checks,
            session=viewers["viewer-a"].session,
            expected=(404,),
        )
        media_request(
            port,
            "POST",
            f"/media/reader/items/{comic_id}/progress",
            stage=f"neg-bad-page:post:{bad_page}",
            leak_checks=leak_checks,
            session=viewers["viewer-a"].session,
            payload={"revision": comic_rev, "page_index": bad_page},
            expected=(400,),
        )

    media_request(
        port,
        "GET",
        f"/media/reader/items/{comic_id}/pages/1?revision={stale_rev}",
        stage="neg-stale-revision:page",
        leak_checks=leak_checks,
        session=viewers["viewer-a"].session,
        expected=(409,),
    )
    media_request(
        port,
        "POST",
        f"/media/reader/items/{comic_id}/progress",
        stage="neg-stale-revision:progress",
        leak_checks=leak_checks,
        session=viewers["viewer-a"].session,
        payload={"revision": stale_rev, "page_index": 1},
        expected=(409,),
    )
    media_request(
        port,
        "POST",
        f"/media/reader/items/{comic_id}/progress",
        stage="neg-unknown-field:progress",
        leak_checks=leak_checks,
        session=viewers["viewer-a"].session,
        payload={"revision": comic_rev, "page_index": 1, "unexpected": True},
        expected=(400,),
    )

    for non_cbz_label, target_id, target_rev in (
        ("missing-item", "missing-media-file-id", comic_rev),
        ("epub-item", book_id, book_rev),
    ):
        media_request(
            port,
            "GET",
            f"/media/reader/items/{target_id}/manifest",
            stage=f"neg-{non_cbz_label}:manifest",
            leak_checks=leak_checks,
            session=viewers["viewer-a"].session,
            expected=(404,),
        )
        media_request(
            port,
            "GET",
            f"/media/reader/items/{target_id}/pages/1?revision={target_rev}",
            stage=f"neg-{non_cbz_label}:page",
            leak_checks=leak_checks,
            session=viewers["viewer-a"].session,
            expected=(404,),
        )
        media_request(
            port,
            "POST",
            f"/media/reader/items/{target_id}/progress",
            stage=f"neg-{non_cbz_label}:progress",
            leak_checks=leak_checks,
            session=viewers["viewer-a"].session,
            payload={"revision": target_rev, "page_index": 1},
            expected=(404,),
        )

    # None of the refused requests may have saved a place for the person they named.
    verify_native_manifest_and_pages(
        port,
        leak_checks,
        comic_occ,
        session=viewers["viewer-b"].session,
        expected_progress=None,
        stage="neg-nothing-saved:comic:viewer-b",
    )


def verify_native_pages_progress_and_isolation(
    port: int,
    viewers: dict[str, Viewer],
    leak_checks: list[str],
    comic_occ: dict[str, Any],
    manga_en_occ: dict[str, Any],
    manga_fr_occ: dict[str, Any],
) -> None:
    comic_id = str(comic_occ["media_file_id"])
    comic_rev = str(comic_occ["src_sha"])
    manga_en_id = str(manga_en_occ["media_file_id"])
    manga_en_rev = str(manga_en_occ["src_sha"])

    p_comic_a = media_json(
        port,
        "POST",
        f"/media/reader/items/{comic_id}/progress",
        stage="progress-save:comic:viewer-a",
        leak_checks=leak_checks,
        session=viewers["viewer-a"].session,
        payload={"revision": comic_rev, "page_index": 2},
        expected=(200,),
    )
    assert_exact_keys(p_comic_a, {"page_index", "completed"}, "progress-save:comic:viewer-a")
    if p_comic_a != {"page_index": 2, "completed": False}:
        raise AssertionError(f"progress-save:comic:viewer-a unexpected payload: {p_comic_a!r}")

    p_comic_b = media_json(
        port,
        "POST",
        f"/media/reader/items/{comic_id}/progress",
        stage="progress-save:comic:viewer-b",
        leak_checks=leak_checks,
        session=viewers["viewer-b"].session,
        payload={"revision": comic_rev, "page_index": 1},
        expected=(200,),
    )
    assert_exact_keys(p_comic_b, {"page_index", "completed"}, "progress-save:comic:viewer-b")
    if p_comic_b != {"page_index": 1, "completed": False}:
        raise AssertionError(f"progress-save:comic:viewer-b unexpected payload: {p_comic_b!r}")

    p_manga_en_a = media_json(
        port,
        "POST",
        f"/media/reader/items/{manga_en_id}/progress",
        stage="progress-save:manga-en:viewer-a",
        leak_checks=leak_checks,
        session=viewers["viewer-a"].session,
        payload={"revision": manga_en_rev, "page_index": 3},
        expected=(200,),
    )
    assert_exact_keys(p_manga_en_a, {"page_index", "completed"}, "progress-save:manga-en:viewer-a")
    if p_manga_en_a != {"page_index": 3, "completed": True}:
        raise AssertionError(f"progress-save:manga-en:viewer-a unexpected payload: {p_manga_en_a!r}")

    for occ, viewer, exp_prog, label in (
        (comic_occ, "viewer-a", {"page_index": 2, "completed": False}, "isolation:comic:viewer-a"),
        (comic_occ, "viewer-b", {"page_index": 1, "completed": False}, "isolation:comic:viewer-b"),
        (manga_en_occ, "viewer-a", {"page_index": 3, "completed": True}, "isolation:manga-en:viewer-a"),
        (manga_fr_occ, "viewer-a", None, "isolation:manga-fr:viewer-a"),
    ):
        verify_native_manifest_and_pages(
            port,
            leak_checks,
            occ,
            session=viewers[viewer].session,
            expected_progress=exp_prog,
            stage=label,
        )


def verify_native_pages_tamper_and_disabled_module(
    *,
    binary: str,
    cfg_path: Path,
    cfg_kwargs: dict[str, Any],
    port: int,
    env: dict[str, str],
    cwd_dir: Path,
    active_children: list[Any],
    proc: Any,
    viewers: dict[str, Viewer],
    leak_checks: list[str],
    comic_occ: dict[str, Any],
    manga_en_occ: dict[str, Any],
) -> None:
    comic_id = str(comic_occ["media_file_id"])
    comic_rev = str(comic_occ["src_sha"])
    comic_dest = Path(comic_occ["dest_path"])
    with comic_dest.open("ab") as fh:
        fh.write(b"\x00tamper")

    for suffix, method, payload in (
        ("manifest", "GET", None),
        (f"pages/1?revision={comic_rev}", "GET", None),
        ("progress", "POST", {"revision": comic_rev, "page_index": 1}),
    ):
        media_request(
            port,
            method,
            f"/media/reader/items/{comic_id}/{suffix}",
            stage=f"tamper:{method}:{suffix.split('?', 1)[0]}",
            leak_checks=leak_checks,
            session=viewers["viewer-a"].session,
            payload=payload,
            expected=(404,),
        )

    verify_native_manifest_and_pages(
        port,
        leak_checks,
        manga_en_occ,
        session=viewers["viewer-a"].session,
        expected_progress={"page_index": 3, "completed": True},
        stage="tamper-untouched-manga-en",
    )

    vab.stop_monarr(proc, active_children)
    write_reader_import_config(
        cfg_path,
        **cfg_kwargs,
        illustrated_catalog=False,
        mediaserver=True,
    )
    proc = vab.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)
    manga_en_id = str(manga_en_occ["media_file_id"])
    manga_en_rev = str(manga_en_occ["src_sha"])
    for suffix, method, payload in (
        ("manifest", "GET", None),
        (f"pages/1?revision={manga_en_rev}", "GET", None),
        ("progress", "POST", {"revision": manga_en_rev, "page_index": 1}),
    ):
        media_request(
            port,
            method,
            f"/media/reader/items/{manga_en_id}/{suffix}",
            stage=f"disabled-illustrated:{method}:{suffix.split('?', 1)[0]}",
            leak_checks=leak_checks,
            session=viewers["viewer-a"].session,
            payload=payload,
            expected=(404,),
        )
    vab.stop_monarr(proc, active_children)


ALLOWED_READER_BROWSER_PHASES = frozenset(
    {
        "launch_browser",
        "install_isolation",
        "open_library",
        "open_comic_reader",
        "comic_decode_page1",
        "comic_next_page2",
        "comic_escape_cleanup",
        "comic_reopen_progress",
        "open_manga_reader",
        "manga_decode_lang1",
        "manga_next_page2",
        "manga_switch_lang2",
        "manga_escape_cleanup",
        "manga_reopen_progress",
        "done",
        "unknown",
    }
)


def extract_safe_reader_phase(stderr_text: str) -> str:
    if not isinstance(stderr_text, str):
        return "unknown"
    match = re.search(
        r"\bFAIL\s+verify_reader_ui\b[^\r\n]*?\bphase=([a-z0-9_]{1,64})\b",
        stderr_text,
    )
    if not match:
        return "unknown"
    phase = match.group(1)
    return phase if phase in ALLOWED_READER_BROWSER_PHASES else "unknown"


def redacted_excepthook(kind: Any, value: BaseException | None, tb: Any) -> None:
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        vab.redacted_excepthook(kind, value, tb)
    line = buf.getvalue().rstrip("\r\n")
    msg = str(value) if value is not None else ""
    match = re.search(r"\bphase=([a-z0-9_]{1,64})\b", msg)
    phase = (
        extract_safe_reader_phase(f"FAIL verify_reader_ui phase={match.group(1)}")
        if match
        else "unknown"
    )
    if phase != "unknown":
        print(f"{line} phase={phase}", flush=True)
    else:
        print(line, flush=True)


def validate_assets_dir(assets_arg: str | None) -> str | None:
    if assets_arg is None:
        return None
    assets_dir = Path(assets_arg)
    if not assets_dir.exists() or not assets_dir.is_dir():
        raise SystemExit("--assets must point to an existing directory")
    return str(assets_dir.resolve(strict=True))


def build_reader_node_env(
    base_env: dict[str, str],
    assets_dir: str | None = None,
    source_env: dict[str, str] | None = None,
) -> dict[str, str]:
    src = os.environ if source_env is None else source_env
    node_env = dict(base_env)
    for key in ("NODE_PATH", "CHROME_BIN", "PLAYWRIGHT_BROWSERS_PATH"):
        if key in src:
            node_env[key] = src[key]
    for key in ("MONARR_TEST_URL", "MONARR_TEST_TOKEN"):
        node_env.pop(key, None)
    if assets_dir is not None:
        node_env["MONARR_TEST_ASSETS"] = assets_dir
    else:
        node_env.pop("MONARR_TEST_ASSETS", None)
    return node_env


def create_synthetic_admin(
    port: int,
    auth_token: str,
    leak_checks: list[str],
    *,
    raw_http_fn: Any = None,
) -> Viewer:
    http_fn = vab.raw_http if raw_http_fn is None else raw_http_fn
    username = f"reader_ui_admin_{secrets.token_hex(4)}"
    password = secrets.token_hex(16)
    leak_checks.append(password)

    create_body = json.dumps(
        {
            "username": username,
            "display_name": "Reader UI Admin",
            "password": password,
            "role": "admin",
            "enabled": True,
        }
    ).encode("utf-8")
    status, data, _ = http_fn(
        port,
        "POST",
        "/api/v1/auth/users",
        body=create_body,
        headers={
            "Authorization": f"Bearer {auth_token}",
            "Content-Type": "application/json",
        },
    )
    if status != 201:
        raise AssertionError(f"POST /api/v1/auth/users returned HTTP {status}, expected 201")
    vab.assert_no_leaks(data, leak_checks)
    created = json.loads(data.decode("utf-8"))
    if not isinstance(created, dict) or not created.get("id"):
        raise AssertionError("POST /api/v1/auth/users missing created user id")

    login_body = json.dumps({"username": username, "password": password}).encode("utf-8")
    l_status, l_data, l_headers = http_fn(
        port,
        "POST",
        "/api/v1/auth/login",
        body=login_body,
        headers={"Content-Type": "application/json"},
    )
    if l_status != 200:
        raise AssertionError(f"POST /api/v1/auth/login returned HTTP {l_status}, expected 200")
    vab.assert_no_leaks(l_data, leak_checks)
    cookie = SimpleCookie()
    cookie.load(l_headers.get("set-cookie", ""))
    morsel = cookie.get("monarr_session")
    if morsel is None or not morsel.value:
        raise AssertionError("POST /api/v1/auth/login missing monarr_session Set-Cookie")
    session_cookie = morsel.value
    leak_checks.append(session_cookie)
    return Viewer(user_id=str(created["id"]), session=session_cookie)


def verify_reader_browser_ui(
    port: int,
    auth_token: str,
    leak_checks: list[str],
    env: dict[str, str],
    cwd_dir: Path,
    *,
    assets_dir: str | None = None,
) -> None:
    helper = Path(__file__).resolve().with_name("verify_reader_ui.cjs")
    if not helper.is_file():
        raise RuntimeError("missing verify_reader_ui.cjs helper")
    node_bin = shutil.which("node")
    if not node_bin:
        raise RuntimeError("node executable is required on PATH")

    session_cookie = create_synthetic_admin(port, auth_token, leak_checks).session
    base_url = f"http://{vab.HOST}:{port}"
    stdin_payload = json.dumps(
        {
            "base": base_url,
            "cookieName": "monarr_session",
            "cookieValue": session_cookie,
            "comicTitle": "Reader Verify Comic",
            "mangaTitle": "Reader Verify Manga",
            "expectedPages": 3,
        }
    )
    node_env = build_reader_node_env(env, assets_dir=assets_dir)
    res = sp.run(
        [node_bin, str(helper)],
        input=stdin_payload,
        text=True,
        capture_output=True,
        cwd=str(cwd_dir),
        env=node_env,
        timeout=120,
    )
    vab.assert_no_leaks(res.stdout.encode("utf-8"), leak_checks)
    vab.assert_no_leaks(res.stderr.encode("utf-8"), leak_checks)
    if res.returncode != 0:
        phase = extract_safe_reader_phase(res.stderr)
        raise RuntimeError(f"verify_reader_ui.cjs exited with status {res.returncode} (phase={phase})")
    if "PASS verify_reader_ui phase=done" not in res.stdout:
        raise RuntimeError("verify_reader_ui.cjs did not report PASS verify_reader_ui phase=done")
    for line in res.stdout.splitlines():
        if line.strip():
            print(line, flush=True)


def run_verification(
    binary: str,
    keep_temp: bool,
    native_pages: bool = False,
    browser: bool = False,
    assets_dir: str | None = None,
) -> None:
    tmp_root = Path(tempfile.mkdtemp(prefix="monarr-reader-import-")).resolve()
    os.chmod(tmp_root, 0o700)
    active_children: list[Any] = []
    try:
        home_dir = tmp_root / "home"
        tmp_dir = tmp_root / "tmp"
        cwd_dir = tmp_root / "cwd"
        data_dir = tmp_root / "data"
        dl_root = tmp_root / "downloads"
        media_root = tmp_root / "media"
        book_root = media_root / "books"
        tv_root = media_root / "tv"
        movie_root = media_root / "movies"
        music_root = media_root / "music"
        staging_dir = tmp_root / "staging"
        neg_stage = tmp_root / "neg-fixtures"
        for d in (
            home_dir,
            tmp_dir,
            cwd_dir,
            data_dir,
            dl_root,
            book_root,
            book_root / "comics",
            book_root / "manga",
            tv_root,
            movie_root,
            music_root,
            staging_dir,
            neg_stage,
        ):
            d.mkdir(parents=True, exist_ok=True)
            os.chmod(d, 0o700)

        db_path = data_dir / "monarr.db"
        cfg_path = tmp_root / "monarr.toml"
        port = vab.free_loopback_port()
        auth_token = secrets.token_hex(32)
        secrets_and_paths = [auth_token, str(db_path), str(home_dir), str(cfg_path)]
        leak_checks = [auth_token, str(tmp_root), str(db_path)]
        env = vab.private_env(tmp_dir, home_dir)

        cfg_kwargs: dict[str, Any] = {
            "data_dir": data_dir,
            "db_path": db_path,
            "dl_root": dl_root,
            "book_root": book_root,
            "tv_root": tv_root,
            "movie_root": movie_root,
            "music_root": music_root,
            "staging_dir": staging_dir,
            "port": port,
            "auth_token": auth_token,
        }
        write_reader_import_config(cfg_path, **cfg_kwargs)

        proc = vab.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)

        assert_auth_negatives(port, auth_token, leak_checks)

        # Create Book, Comic, and Manga catalog items and monitored occurrences via HTTP API.
        specs: list[dict[str, Any]] = [
            {
                "label": "book-epub",
                "kind": "book",
                "title": "Reader Verify Book",
                "expected_root": book_root,
                "occurrences": [
                    {
                        "label": "book-epub",
                        "node_kind": "edition",
                        "node_title": "First Edition",
                        "index_number": 1,
                        "domain_meta": {},
                        "ext": ".epub",
                    }
                ],
            },
            {
                "label": "comic-cbz",
                "kind": "comic",
                "title": "Reader Verify Comic",
                "expected_root": book_root / "comics",
                "occurrences": [
                    {
                        "label": "comic-cbz",
                        "node_kind": "issue",
                        "node_title": "Issue 1",
                        "index_number": 1,
                        "domain_meta": {},
                        "ext": ".cbz",
                    }
                ],
            },
            {
                "label": "manga-cbz",
                "kind": "manga",
                "title": "Reader Verify Manga",
                "expected_root": book_root / "manga",
                "occurrences": [
                    {
                        "label": "manga-cbz-en",
                        "node_kind": "chapter",
                        "node_title": "Chapter 1 (en)",
                        "index_number": 1,
                        "domain_meta": {"language": "en"},
                        "ext": ".cbz",
                    },
                    {
                        "label": "manga-cbz-fr",
                        "node_kind": "chapter",
                        "node_title": "Chapter 1 (fr)",
                        "index_number": 1,
                        "domain_meta": {"language": "fr"},
                        "ext": ".cbz",
                    },
                ],
            },
        ]

        for spec in specs:
            item = local_api_json(
                port,
                "POST",
                "/api/v1/library",
                auth_token,
                secrets_and_paths,
                payload={"kind": spec["kind"], "title": spec["title"], "monitored": True},
                expected=(201,),
            )
            item_id = item["id"]
            item_root = Path(item["root_path"])
            if item_root.resolve() != spec["expected_root"].resolve():
                raise AssertionError(
                    f"{spec['label']}: unexpected root_path {item_root} != {spec['expected_root']}"
                )
            spec["item_id"] = item_id
            spec["item_root"] = item_root
            for occ in spec["occurrences"]:
                node_payload: dict[str, Any] = {
                    "node_kind": occ["node_kind"],
                    "title": occ["node_title"],
                    "monitored": True,
                    "index_number": occ["index_number"],
                    "status": "wanted",
                }
                if occ["domain_meta"]:
                    node_payload["domain_meta"] = occ["domain_meta"]
                node = local_api_json(
                    port,
                    "POST",
                    f"/api/v1/library/{item_id}/nodes",
                    auth_token,
                    secrets_and_paths,
                    payload=node_payload,
                    expected=(201,),
                )
                node_id = node.get("id")
                if not isinstance(node_id, str) or not node_id.strip():
                    raise AssertionError(f"{occ['label']}: missing created node id: {node!r}")
                if occ["domain_meta"] and node.get("domain_meta") != occ["domain_meta"]:
                    raise AssertionError(
                        f"{occ['label']}: domain_meta mismatch: {node.get('domain_meta')!r} != {occ['domain_meta']!r}"
                    )
                occ["node_id"] = node_id

        assert_library_statuses(
            port,
            auth_token,
            secrets_and_paths,
            {spec["item_id"]: "wanted" for spec in specs},
            "initial-wanted",
        )

        # Bounded negative-control boots after seed and before import.
        vab.stop_monarr(proc, active_children)
        verify_negative_control_boots(
            binary=binary,
            cfg_path=cfg_path,
            cfg_kwargs=cfg_kwargs,
            port=port,
            env=env,
            cwd_dir=cwd_dir,
            active_children=active_children,
            auth_token=auth_token,
            secrets_and_paths=secrets_and_paths,
            db_path=db_path,
            specs=specs,
        )

        # Restore native reader config (book_catalog + illustrated_catalog only;
        # mediaserver enabled only in --native-pages mode, UI enabled only in --browser mode) and reboot.
        write_reader_import_config(
            cfg_path,
            **cfg_kwargs,
            mediaserver=native_pages,
            enable_ui=browser,
        )
        proc = vab.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)
        for spec in specs:
            assert_library_kind_available(
                port,
                auth_token,
                secrets_and_paths,
                spec["kind"],
                {spec["item_id"]: "wanted"},
                f"post-neg-controls:{spec['label']}",
            )

        # Build negative archives via verify_reader_check and stage them inside dl_root.
        valid_cbz_control = neg_stage / "valid_control.cbz"
        vrc.build_valid_cbz(valid_cbz_control)
        neg_cases = dict(vrc.build_negative_archives(neg_stage, valid_cbz_control))
        corrupt_epub_src = neg_cases["missing_epub_spine_target"]
        corrupt_cbz_src = neg_cases["truncated_png"]
        missing_declared_cbz_src = neg_cases["missing_declared_cbz_page"]

        corrupt_files = {
            "book-epub": dl_root / "corrupt_missing_spine.epub",
            "comic-cbz": dl_root / "corrupt_truncated_comic.cbz",
            "manga-cbz-en": dl_root / "corrupt_missing_declared_manga.cbz",
            "manga-cbz-fr": dl_root / "corrupt_truncated_manga.cbz",
        }
        shutil.copyfile(corrupt_epub_src, corrupt_files["book-epub"])
        shutil.copyfile(corrupt_cbz_src, corrupt_files["comic-cbz"])
        shutil.copyfile(missing_declared_cbz_src, corrupt_files["manga-cbz-en"])
        shutil.copyfile(corrupt_cbz_src, corrupt_files["manga-cbz-fr"])

        for spec in specs:
            all_node_ids = _expected_node_ids(spec)
            for occ in spec["occurrences"]:
                corrupt_path = corrupt_files[occ["label"]]
                corrupt_sha_before = vab.sha256_file(corrupt_path)
                resp = submit_manual_import(
                    port,
                    auth_token,
                    secrets_and_paths,
                    src_path=corrupt_path,
                    item_id=spec["item_id"],
                    node_id=occ["node_id"],
                    release_title=f"{spec['title']} {occ['node_title']} Corrupt",
                )
                assert_refused_by_reader_validator(resp, label=f"{occ['label']}:corrupt")
                if vab.sha256_file(corrupt_path) != corrupt_sha_before:
                    raise AssertionError(f"{occ['label']}: corrupt source modified on refusal")
                item_dir = spec["item_root"] / spec["title"]
                if list_files_under(item_dir):
                    raise AssertionError(
                        f"{occ['label']}: library files created despite refusal: {list_files_under(item_dir)}"
                    )
                assert_provenance_empty(
                    port,
                    auth_token,
                    secrets_and_paths,
                    spec["item_id"],
                    all_node_ids,
                    f"{occ['label']}:corrupt",
                )

        # Negative valid-but-conflicting CBZ checks before valid imports:
        # Each archive passes offline `monarr reader-check` as a valid CBZ, but carries
        # contradictory ComicInfo.xml metadata (LanguageISO, Series, or Number) and must
        # never cover the wrong manga chapter or pollute catalog/filesystem state.
        manga_spec = next(s for s in specs if s["label"] == "manga-cbz")
        manga_en_occ = next(o for o in manga_spec["occurrences"] if o["label"] == "manga-cbz-en")
        manga_fr_occ = next(o for o in manga_spec["occurrences"] if o["label"] == "manga-cbz-fr")
        manga_all_node_ids = _expected_node_ids(manga_spec)
        conflict_cases = (
            {
                "label": "conflict-language-iso",
                "target_occ": manga_en_occ,
                "path": dl_root / "conflict_lang_fr_for_en.cbz",
                "series": manga_spec["title"],
                "number": 1,
                "language_iso": "fr",
            },
            {
                "label": "conflict-series",
                "target_occ": manga_fr_occ,
                "path": dl_root / "conflict_wrong_series.cbz",
                "series": "Contradictory Manga Series",
                "number": 1,
                "language_iso": "fr",
            },
            {
                "label": "conflict-number",
                "target_occ": manga_en_occ,
                "path": dl_root / "conflict_wrong_number.cbz",
                "series": manga_spec["title"],
                "number": 2,
                "language_iso": "en",
            },
        )
        conflict_rc_root = tmp_root / "conflict-reader-check"
        for case in conflict_cases:
            conflict_path = case["path"]
            expected_pages = vrc.build_valid_cbz(
                conflict_path,
                comic_info=build_comic_info_xml(
                    series=case["series"],
                    number=case["number"],
                    language_iso=case["language_iso"],
                ),
            )
            rc_cwd = conflict_rc_root / case["label"] / "cwd"
            rc_home = conflict_rc_root / case["label"] / "home"
            rc_cwd.mkdir(parents=True, exist_ok=True)
            rc_home.mkdir(parents=True, exist_ok=True)
            rc_proc = vrc.run_reader_check(
                Path(binary), conflict_path, rc_cwd, vrc.make_isolated_env(rc_home)
            )
            vrc.assert_no_stray_state(rc_cwd, rc_home, f"{case['label']}:reader-check")
            manifest = vrc.assert_positive_result(rc_proc, f"{case['label']}:reader-check", "cbz")
            vrc.verify_positive_cbz(manifest, expected_pages, label=f"{case['label']}:reader-check")

            target_occ = case["target_occ"]
            conflict_sha_before = vab.sha256_file(conflict_path)
            resp = submit_manual_import(
                port,
                auth_token,
                secrets_and_paths,
                src_path=conflict_path,
                item_id=manga_spec["item_id"],
                node_id=target_occ["node_id"],
                release_title=f"{manga_spec['title']} {target_occ['node_title']} {case['label']}",
            )
            assert_import_refused(resp, label=case["label"])
            if vab.sha256_file(conflict_path) != conflict_sha_before:
                raise AssertionError(f"{case['label']}: conflicting source modified on refusal")
            manga_dir = manga_spec["item_root"] / manga_spec["title"]
            if list_files_under(manga_dir):
                raise AssertionError(
                    f"{case['label']}: library files created despite refusal: {list_files_under(manga_dir)}"
                )
            assert_provenance_empty(
                port,
                auth_token,
                secrets_and_paths,
                manga_spec["item_id"],
                manga_all_node_ids,
                case["label"],
            )
        assert_library_statuses(
            port,
            auth_token,
            secrets_and_paths,
            {spec["item_id"]: "wanted" for spec in specs},
            "post-conflicting-cbz-wanted",
        )

        # Build valid archives inside dl_root. The two manga language occurrences use
        # distinct valid CBZ source revisions with the same natural page names and
        # matching ComicInfo.xml Series/Number/LanguageISO metadata.
        valid_files = {
            "book-epub": dl_root / "valid_book.epub",
            "comic-cbz": dl_root / "valid_comic.cbz",
            "manga-cbz-en": dl_root / "valid_manga_ch1_en.cbz",
            "manga-cbz-fr": dl_root / "valid_manga_ch1_fr.cbz",
        }
        vrc.build_valid_epub(valid_files["book-epub"])
        expected_cbz_meta = {
            "comic-cbz": vrc.build_valid_cbz(valid_files["comic-cbz"]),
            "manga-cbz-en": vrc.build_valid_cbz(
                valid_files["manga-cbz-en"],
                comic_info=build_comic_info_xml(
                    series=manga_spec["title"],
                    number=1,
                    language_iso="en",
                ),
            ),
            "manga-cbz-fr": build_variant_valid_cbz(
                valid_files["manga-cbz-fr"],
                language_iso="fr",
                series=manga_spec["title"],
                number=1,
            ),
        }
        if vab.sha256_file(valid_files["manga-cbz-en"]) == vab.sha256_file(
            valid_files["manga-cbz-fr"]
        ):
            raise AssertionError("manga en and fr CBZ revisions must differ")

        for spec in specs:
            all_node_ids = _expected_node_ids(spec)
            imported_occs: list[dict[str, Any]] = []
            for occ in spec["occurrences"]:
                src_path = valid_files[occ["label"]]
                src_bytes = src_path.read_bytes()
                src_sha = vab.sha256_file(src_path)
                occ["src_path"] = src_path
                occ["src_sha"] = src_sha
                if occ["label"] in expected_cbz_meta:
                    occ["expected_pages"] = load_cbz_expected_pages(
                        src_path, expected_cbz_meta[occ["label"]]
                    )

                resp = submit_manual_import(
                    port,
                    auth_token,
                    secrets_and_paths,
                    src_path=src_path,
                    item_id=spec["item_id"],
                    node_id=occ["node_id"],
                    release_title=f"{spec['title']} {occ['node_title']} Valid",
                )
                imported = resp.get("imported") or []
                failed = resp.get("failed") or []
                if failed or len(imported) != 1:
                    raise AssertionError(
                        f"{occ['label']}: expected 1 import and 0 failures, got imported={imported} failed={failed}"
                    )
                imp = imported[0]
                if imp.get("catalog_item_id") != spec["item_id"]:
                    raise AssertionError(
                        f"{occ['label']}: imported catalog_item_id mismatch: {imp}"
                    )
                dest_path = Path(imp["dest_path"])
                if not dest_path.is_file():
                    raise AssertionError(f"{occ['label']}: dest_path missing: {dest_path}")
                if not dest_path.resolve().is_relative_to(spec["item_root"].resolve()):
                    raise AssertionError(
                        f"{occ['label']}: dest_path {dest_path} outside item_root {spec['item_root']}"
                    )
                if vab.sha256_file(dest_path) != src_sha or dest_path.read_bytes() != src_bytes:
                    raise AssertionError(f"{occ['label']}: dest bytes/sha differ from source")
                if not src_path.is_file() or vab.sha256_file(src_path) != src_sha:
                    raise AssertionError(f"{occ['label']}: source file modified or removed")

                occ["media_file_id"] = imp["media_file_id"]
                occ["dest_path"] = dest_path
                imported_occs.append(occ)

                covered_ids = [o["node_id"] for o in imported_occs]
                missing_ids = [nid for nid in all_node_ids if nid not in covered_ids]
                expected_files = [(o["media_file_id"], o["dest_path"]) for o in imported_occs]
                expected_complete = not missing_ids
                expected_status = "available" if expected_complete else "partial"

                assert_provenance_state(
                    port,
                    auth_token,
                    secrets_and_paths,
                    spec["item_id"],
                    expected_status=expected_status,
                    expected_complete=expected_complete,
                    expected_covered=covered_ids,
                    expected_missing=missing_ids,
                    expected_files=expected_files,
                    label=f"{occ['label']}:valid",
                )

                # Replay before restart: must be held/refused without duplicates.
                replay_resp = submit_manual_import(
                    port,
                    auth_token,
                    secrets_and_paths,
                    src_path=src_path,
                    item_id=spec["item_id"],
                    node_id=occ["node_id"],
                    release_title=f"{spec['title']} {occ['node_title']} Valid",
                )
                assert_replay_held(replay_resp, label=f"{occ['label']}:replay-pre-restart")
                assert_provenance_state(
                    port,
                    auth_token,
                    secrets_and_paths,
                    spec["item_id"],
                    expected_status=expected_status,
                    expected_complete=expected_complete,
                    expected_covered=covered_ids,
                    expected_missing=missing_ids,
                    expected_files=expected_files,
                    label=f"{occ['label']}:replay-pre-restart",
                )

        assert_library_statuses(
            port,
            auth_token,
            secrets_and_paths,
            {spec["item_id"]: "available" for spec in specs},
            "post-import-available",
        )

        book_occ = next(s["occurrences"][0] for s in specs if s["label"] == "book-epub")
        comic_occ = next(s["occurrences"][0] for s in specs if s["label"] == "comic-cbz")
        if native_pages:
            viewers = {
                name: create_synthetic_admin(port, auth_token, leak_checks)
                for name in ("viewer-a", "viewer-b")
            }
            assert viewers["viewer-a"].user_id != viewers["viewer-b"].user_id
            for occ, stage in (
                (comic_occ, "initial:comic"),
                (manga_en_occ, "initial:manga-en"),
                (manga_fr_occ, "initial:manga-fr"),
            ):
                verify_native_manifest_and_pages(
                    port,
                    leak_checks,
                    occ,
                    session=viewers["viewer-a"].session,
                    expected_progress=None,
                    stage=stage,
                )
            verify_native_pages_negative_controls(
                port, auth_token, viewers, leak_checks, comic_occ, book_occ
            )
            verify_native_pages_progress_and_isolation(
                port, viewers, leak_checks, comic_occ, manga_en_occ, manga_fr_occ
            )
            if browser:
                verify_reader_browser_ui(
                    port,
                    auth_token,
                    leak_checks,
                    env,
                    cwd_dir,
                    assets_dir=assets_dir,
                )
                for occ, viewer, exp_prog, stage in (
                    (comic_occ, "viewer-a", {"page_index": 2, "completed": False}, "post-browser-isolation:comic:viewer-a"),
                    (comic_occ, "viewer-b", {"page_index": 1, "completed": False}, "post-browser-isolation:comic:viewer-b"),
                    (manga_en_occ, "viewer-a", {"page_index": 3, "completed": True}, "post-browser-isolation:manga-en:viewer-a"),
                    (manga_fr_occ, "viewer-a", None, "post-browser-isolation:manga-fr:viewer-a"),
                ):
                    verify_native_manifest_and_pages(
                        port,
                        leak_checks,
                        occ,
                        session=viewers[viewer].session,
                        expected_progress=exp_prog,
                        stage=stage,
                    )

        # Clean stop and read-only SQLite verification.
        vab.stop_monarr(proc, active_children)

        manga_page_names_by_lang: dict[str, list[str]] = {}
        rc_root = tmp_root / "reader-check-verify"
        for spec in specs:
            item_rows = vab.query_sqlite_ro(
                db_path,
                "SELECT status, root_path FROM catalog_items WHERE id = ?",
                (spec["item_id"],),
            )
            if item_rows != [("available", str(spec["item_root"]))]:
                raise AssertionError(f"{spec['label']}: unexpected catalog_items row: {item_rows}")

            node_rows = vab.query_sqlite_ro(
                db_path,
                "SELECT id, status FROM catalog_nodes WHERE catalog_item_id = ?",
                (spec["item_id"],),
            )
            expected_nodes = sorted((occ["node_id"], "available") for occ in spec["occurrences"])
            if sorted(node_rows) != expected_nodes:
                raise AssertionError(
                    f"{spec['label']}: unexpected catalog_nodes rows: {node_rows} != {expected_nodes}"
                )

            file_rows = vab.query_sqlite_ro(
                db_path,
                "SELECT id, path FROM media_files WHERE catalog_item_id = ?",
                (spec["item_id"],),
            )
            actual_file_pairs = sorted((fid, Path(p).resolve()) for fid, p in file_rows)
            expected_file_pairs = sorted(
                (occ["media_file_id"], occ["dest_path"].resolve()) for occ in spec["occurrences"]
            )
            if actual_file_pairs != expected_file_pairs:
                raise AssertionError(
                    f"{spec['label']}: unexpected media_files rows: {actual_file_pairs} != {expected_file_pairs}"
                )

            for occ in spec["occurrences"]:
                detail_rows = vab.query_sqlite_ro(
                    db_path,
                    "SELECT node_ids_json FROM media_file_details WHERE media_file_id = ?",
                    (occ["media_file_id"],),
                )
                if len(detail_rows) != 1 or json.loads(detail_rows[0][0]) != [occ["node_id"]]:
                    raise AssertionError(
                        f"{occ['label']}: unexpected media_file_details rows: {detail_rows}"
                    )

                if occ["ext"] == ".cbz":
                    page_names = verify_cbz_sqlite_proof(
                        binary=Path(binary),
                        db_path=db_path,
                        src_path=occ["src_path"],
                        src_sha=occ["src_sha"],
                        media_file_id=occ["media_file_id"],
                        rc_root=rc_root / occ["label"],
                        label=occ["label"],
                    )
                    if spec["kind"] == "manga":
                        lang = str(occ["domain_meta"]["language"])
                        manga_page_names_by_lang[lang] = page_names
                else:
                    rev_rows = vab.query_sqlite_ro(
                        db_path,
                        "SELECT sha256 FROM media_file_revisions WHERE media_file_id = ?",
                        (occ["media_file_id"],),
                    )
                    expected_rev = bytes.fromhex(occ["src_sha"])
                    if rev_rows != [(expected_rev,)]:
                        raise AssertionError(
                            f"{occ['label']}: media_file_revisions mismatch: {rev_rows!r}"
                        )
                    rp_rows = vab.query_sqlite_ro(
                        db_path,
                        "SELECT page_index FROM reader_pages WHERE media_file_id = ?",
                        (occ["media_file_id"],),
                    )
                    if rp_rows:
                        raise AssertionError(
                            f"{occ['label']}: unexpected reader_pages rows for epub: {rp_rows}"
                        )

        if sorted(manga_page_names_by_lang.keys()) != ["en", "fr"]:
            raise AssertionError(
                f"expected manga page names for en and fr, got {manga_page_names_by_lang}"
            )
        if manga_page_names_by_lang["en"] != manga_page_names_by_lang["fr"]:
            raise AssertionError(
                f"manga en/fr natural page names differ: {manga_page_names_by_lang}"
            )

        # Restart daemon on same isolated DB/config and verify reopened state + replay hold.
        proc = vab.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)

        assert_library_statuses(
            port,
            auth_token,
            secrets_and_paths,
            {spec["item_id"]: "available" for spec in specs},
            "post-restart-available",
        )

        for spec in specs:
            all_node_ids = _expected_node_ids(spec)
            expected_files = [(occ["media_file_id"], occ["dest_path"]) for occ in spec["occurrences"]]
            assert_provenance_state(
                port,
                auth_token,
                secrets_and_paths,
                spec["item_id"],
                expected_status="available",
                expected_complete=True,
                expected_covered=all_node_ids,
                expected_missing=[],
                expected_files=expected_files,
                label=f"{spec['label']}:post-restart",
            )
            nodes_resp = local_api_json(
                port,
                "GET",
                f"/api/v1/library/{spec['item_id']}/nodes",
                auth_token,
                secrets_and_paths,
                expected=(200,),
            )
            if not isinstance(nodes_resp, list):
                raise AssertionError(
                    f"{spec['label']}: expected list from /nodes, got {nodes_resp!r}"
                )
            actual_nodes = sorted((n.get("id"), n.get("status")) for n in nodes_resp)
            expected_nodes = sorted((nid, "available") for nid in all_node_ids)
            if actual_nodes != expected_nodes:
                raise AssertionError(
                    f"{spec['label']}: unexpected nodes after restart: {nodes_resp}"
                )

            for occ in spec["occurrences"]:
                replay_after = submit_manual_import(
                    port,
                    auth_token,
                    secrets_and_paths,
                    src_path=occ["src_path"],
                    item_id=spec["item_id"],
                    node_id=occ["node_id"],
                    release_title=f"{spec['title']} {occ['node_title']} Valid",
                )
                assert_replay_held(replay_after, label=f"{occ['label']}:replay-post-restart")
                assert_provenance_state(
                    port,
                    auth_token,
                    secrets_and_paths,
                    spec["item_id"],
                    expected_status="available",
                    expected_complete=True,
                    expected_covered=all_node_ids,
                    expected_missing=[],
                    expected_files=expected_files,
                    label=f"{occ['label']}:replay-post-restart",
                )
            item_files = sorted(p.resolve() for p in list_files_under(spec["item_root"] / spec["title"]))
            expected_paths = sorted(occ["dest_path"].resolve() for occ in spec["occurrences"])
            if item_files != expected_paths:
                raise AssertionError(
                    f"{spec['label']}: unexpected files in library dir after replay: {item_files}"
                )

        if native_pages:
            for occ, viewer, exp_prog, stage in (
                (comic_occ, "viewer-a", {"page_index": 2, "completed": False}, "post-restart:comic:viewer-a"),
                (comic_occ, "viewer-b", {"page_index": 1, "completed": False}, "post-restart:comic:viewer-b"),
                (manga_en_occ, "viewer-a", {"page_index": 3, "completed": True}, "post-restart:manga-en:viewer-a"),
                (manga_fr_occ, "viewer-a", None, "post-restart:manga-fr:viewer-a"),
            ):
                verify_native_manifest_and_pages(
                    port,
                    leak_checks,
                    occ,
                    session=viewers[viewer].session,
                    expected_progress=exp_prog,
                    stage=stage,
                )
            verify_native_pages_tamper_and_disabled_module(
                binary=binary,
                cfg_path=cfg_path,
                cfg_kwargs=cfg_kwargs,
                port=port,
                env=env,
                cwd_dir=cwd_dir,
                active_children=active_children,
                proc=proc,
                viewers=viewers,
                leak_checks=leak_checks,
                comic_occ=comic_occ,
                manga_en_occ=manga_en_occ,
            )
            print("PASS: reader manual-import and native-pages verification succeeded for book (EPUB), comic (CBZ), and two-language manga (CBZ).")
        else:
            vab.stop_monarr(proc, active_children)
            print("PASS: reader manual-import verification succeeded for book (EPUB), comic (CBZ), and two-language manga (CBZ).")
    finally:
        for child in list(active_children):
            try:
                if child.poll() is None:
                    child.terminate()
                    child.wait(timeout=12)
            except Exception:
                try:
                    child.kill()
                    child.wait(timeout=5)
                except Exception:
                    pass
        if not keep_temp:
            vab.cleanup_tempdir(tmp_root)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify Monarr daemon manual-import reader validation for EPUB and CBZ."
    )
    parser.add_argument(
        "--binary",
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--keep-temp",
        action="store_true",
        help="Keep temporary verification directory on exit.",
    )
    parser.add_argument(
        "--native-pages",
        action="store_true",
        help="Enable mediaserver and verify native /media/reader endpoints for comic and manga CBZ imports.",
    )
    parser.add_argument(
        "--browser",
        action="store_true",
        help="Enable headless WebKit browser verification of /library/all Read button and reader.js (requires --native-pages).",
    )
    parser.add_argument(
        "--assets",
        default=None,
        help="Optional directory path for UI JS/WASM assets when running --browser.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline unit checks for CLI, config, env, and phase extraction without booting monarr.",
    )
    args = parser.parse_args(argv)
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    if args.browser and not args.native_pages:
        parser.error("--browser requires --native-pages")
    return args


def run_self_tests() -> None:
    default_args = parse_args(["--binary", "/usr/bin/true"])
    assert default_args.native_pages is False
    assert default_args.browser is False
    assert default_args.assets is None

    browser_args = parse_args(["--binary", "/usr/bin/true", "--native-pages", "--browser"])
    assert browser_args.native_pages is True
    assert browser_args.browser is True

    try:
        with contextlib.redirect_stderr(io.StringIO()):
            parse_args(["--binary", "/usr/bin/true", "--browser"])
    except SystemExit as exc:
        assert exc.code != 0
    else:
        raise AssertionError("expected SystemExit when --browser is passed without --native-pages")

    with tempfile.TemporaryDirectory(prefix="monarr-reader-selftest-") as tmp:
        root = Path(tmp)
        cfg_default = root / "default.toml"
        write_reader_import_config(
            cfg_default,
            data_dir=root / "data",
            db_path=root / "data" / "monarr.db",
            dl_root=root / "dl",
            book_root=root / "books",
            tv_root=root / "tv",
            movie_root=root / "movies",
            music_root=root / "music",
            staging_dir=root / "staging",
            port=18080,
            auth_token="ephemeral-token",
        )
        default_text = cfg_default.read_text(encoding="utf-8")
        assert "enable_ui = false" in default_text
        assert "mediaserver = false" in default_text

        cfg_browser = root / "browser.toml"
        write_reader_import_config(
            cfg_browser,
            data_dir=root / "data",
            db_path=root / "data" / "monarr.db",
            dl_root=root / "dl",
            book_root=root / "books",
            tv_root=root / "tv",
            movie_root=root / "movies",
            music_root=root / "music",
            staging_dir=root / "staging",
            port=18080,
            auth_token="ephemeral-token",
            mediaserver=True,
            enable_ui=True,
        )
        browser_text = cfg_browser.read_text(encoding="utf-8")
        assert "enable_ui = true" in browser_text
        assert "mediaserver = true" in browser_text

        assets_dir = root / "assets"
        assets_dir.mkdir()
        resolved_assets = validate_assets_dir(str(assets_dir))
        node_env = build_reader_node_env(
            {
                "PATH": "/usr/bin:/bin",
                "MONARR_TEST_URL": "http://stale",
                "MONARR_TEST_TOKEN": "stale-tok",
            },
            assets_dir=resolved_assets,
            source_env={"NODE_PATH": "/opt/pw", "PLAYWRIGHT_BROWSERS_PATH": "/opt/browsers"},
        )
        assert "MONARR_TEST_URL" not in node_env
        assert "MONARR_TEST_TOKEN" not in node_env
        assert node_env["NODE_PATH"] == "/opt/pw"
        assert node_env["PLAYWRIGHT_BROWSERS_PATH"] == "/opt/browsers"
        assert node_env["MONARR_TEST_ASSETS"] == resolved_assets

        leak_checks = ["ephemeral-token"]

        def mock_auth_http(port, method, path, body=None, headers=None):
            if path == "/api/v1/auth/users":
                payload = json.loads(body.decode("utf-8"))
                assert payload["role"] == "admin"
                assert payload["enabled"] is True
                return 201, json.dumps({"id": "admin-uid-1", "role": "admin"}).encode("utf-8"), {}
            if path == "/api/v1/auth/login":
                return (
                    200,
                    json.dumps({"user": {"id": "admin-uid-1", "role": "admin"}}).encode("utf-8"),
                    {"set-cookie": "monarr_session=sess-cookie-xyz; HttpOnly; SameSite=Lax; Path=/"},
                )
            raise AssertionError(f"unexpected path: {path}")

        viewer = create_synthetic_admin(
            18080,
            "ephemeral-token",
            leak_checks,
            raw_http_fn=mock_auth_http,
        )
        assert viewer == Viewer(user_id="admin-uid-1", session="sess-cookie-xyz")
        assert "sess-cookie-xyz" in leak_checks

    assert extract_safe_reader_phase("FAIL verify_reader_ui phase=comic_next_page2 err=Error\n") == "comic_next_page2"
    assert extract_safe_reader_phase("FAIL verify_reader_ui phase=evil_secret\n") == "unknown"
    assert extract_safe_reader_phase("raw stderr /tmp/secret\n") == "unknown"
    print("PASS reader_import_self_test", flush=True)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)

    os.umask(0o077)
    if args.self_test:
        run_self_tests()
        return 0
    binary = vab.validate_environment(args.binary)
    assets_dir = validate_assets_dir(args.assets)
    run_verification(
        binary,
        keep_temp=args.keep_temp,
        native_pages=args.native_pages,
        browser=args.browser,
        assets_dir=assets_dir,
    )
    return 0


if __name__ == "__main__":
    sys.excepthook = redacted_excepthook
    raise SystemExit(main())
