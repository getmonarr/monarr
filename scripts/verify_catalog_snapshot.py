#!/usr/bin/env python3
"""Isolated CLI verification for `monarr import-arr` and `monarr review-video` (P07).

Stdlib-only local verification exercising the real `monarr` binary against
detached synthetic Sonarr, Radarr, and Prowlarr JSON array snapshots and
detached Sonarr/Radarr v3 full-graph object snapshots:
  1. Isolated private temp directories (0700), private `--config` (0600),
     clean private environment (`PATH`, `HOME`, `TMPDIR`, `LC_ALL`), zero
     credentials in CLI args, no running daemon or live HTTP calls.
  2. Synthetic Sonarr, Radarr, and Prowlarr array fixtures matching the shapes
     in `crates/monarr-media/src/import_arr.rs`, including normal items with
     disabled monitoring (`monitored: false`) and restricted records/paths.
  3. Dry-run (default without `--apply`): sanitized count-only JSON output,
     zero DB or workspace writes, input bytes unchanged.
  4. Apply twice (`--apply` repeated): first apply persists canonical native
     `catalog_items` rows staged as `unmonitored` with `monitored: false`,
     empty `root_path`, sanitized metadata/artwork, and excludes restricted
     items; second apply is idempotent (`imported == 0`) without overwriting
     existing rows; zero grants/requests, grabs, transfers, media files,
     catalog nodes, owners, or vault secrets; input bytes unchanged.
  5. Negative controls: symlink snapshot, >16 MiB overbound snapshot, malformed
     JSON, non-array JSON object with secret sentinel, non-object array
     element, missing file, directory path, and unknown `--kind` all fail
     closed with secret-free, path-free output.
  6. Detached `monarr review-video` CLI checks against Sonarr and Radarr v3
     full-graph object snapshots with real nonempty files under canonical
     temp roots: count-only JSON output, repeated-run stability, zero DB or
     file mutations, zero output leaks, and refusal of symlinks, traversal,
     outside files, false `hasFile` claims, mismatches, malformed snapshots,
     `--apply`, and `--url`.

Usage:
    python3 scripts/verify_catalog_snapshot.py --binary /absolute/path/to/monarr
"""

from __future__ import annotations

import argparse
from datetime import datetime, timedelta, timezone
import json
import os
import sqlite3
import stat
import subprocess as sp
import sys
import tempfile
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_arr_backup as vab  # noqa: E402

COMMAND_TIMEOUT_SECS = 20
MAX_SNAPSHOT_BYTES = 16 * 1024 * 1024
EXPECTED_SUMMARY_KEYS = frozenset(
    {"source", "dry_run", "discovered", "imported", "items", "indexers"}
)
EXPECTED_REVIEW_SUMMARY_KEYS = frozenset(
    {"kind", "titles", "files", "quality_profiles", "dry_run"}
)

FORBIDDEN_LEAK_MARKERS = (
    "Synthetic Severance",
    "Synthetic Arrival",
    "Restricted Path Show",
    "Restricted Root Show",
    "Restricted Kind Alias Show",
    "Restricted SeriesType Show",
    "Restricted Adult Flag",
    "Restricted Whisparr Path",
    "Restricted Root Folder",
    "Restricted Genre Movie",
    "Restricted Kind Movie",
    "SyntheticPrivateTracker",
    "tt11280740",
    "tt2543164",
    "329865",
    "synthetic-secret-token",
    "prowlarr.internal.example",
    "secret-prowlarr-token",
    "image.tmdb.org",
    "/synthetic-data/",
    "SQLite format 3",
)


def assert_text_no_leaks(text: str, extra_markers: list[str], label: str) -> None:
    for marker in (*FORBIDDEN_LEAK_MARKERS, *extra_markers):
        if marker and marker in text:
            raise AssertionError(f"{label}: output leaked forbidden marker {marker!r}")


def write_private_config(root: Path, db_path: Path) -> Path:
    data_dir = root / "data"
    dl_root = root / "downloads"
    tv_root = root / "tv"
    movie_root = root / "movies"
    staging_dir = root / "staging"
    for d in (data_dir, dl_root, tv_root, movie_root, staging_dir):
        d.mkdir(mode=0o700, exist_ok=True)
        os.chmod(d, 0o700)

    cfg_path = root / "monarr.toml"
    cfg_path.write_text(
        f"""[general]
data_dir="{data_dir}"
db_path="{db_path}"
shutdown_timeout_secs=5
log_level="warn"
lock_runtime_mutations=false

[modules]
indexers=false
bt_external=false
usenet=false
media_tv=true
media_movies=true
media_subtitles=false
media_feeds=false
crossseed=false
guardian=false
racer=false
transcode=false
integrity=false
collections=false
policy_sync=false
requests=false
retention=false
notifications=false
live_tv=false
horizon=false
mediaserver=false
plex=false
web=false
mcp=false

[globe]
auto_detect_wan_home=false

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
""",
        encoding="utf-8",
    )
    os.chmod(cfg_path, 0o600)
    return cfg_path


def write_readonly_json(path: Path, payload: Any) -> bytes:
    raw = json.dumps(payload).encode("utf-8")
    path.write_bytes(raw)
    os.chmod(path, 0o400)
    return raw


def run_cli(
    binary: str,
    cfg_path: Path,
    args: list[str],
    *,
    env: dict[str, str],
    cwd: Path,
) -> sp.CompletedProcess[str]:
    return sp.run(
        [binary, "--config", str(cfg_path), *args],
        env=env,
        cwd=str(cwd),
        stdin=sp.DEVNULL,
        capture_output=True,
        text=True,
        timeout=COMMAND_TIMEOUT_SECS,
        check=False,
    )


def assert_summary_shape(
    payload: dict[str, Any],
    *,
    source: str,
    dry_run: bool,
    discovered: int,
    imported: int,
    items: int,
    indexers: int,
    label: str,
) -> None:
    if set(payload.keys()) != EXPECTED_SUMMARY_KEYS:
        raise AssertionError(
            f"{label}: unexpected summary keys {sorted(payload.keys())!r}"
        )
    if payload["source"] != source:
        raise AssertionError(f"{label}: source={payload['source']!r}, expected {source!r}")
    if payload["dry_run"] is not dry_run:
        raise AssertionError(f"{label}: dry_run={payload['dry_run']!r}, expected {dry_run!r}")
    if payload["discovered"] != discovered:
        raise AssertionError(
            f"{label}: discovered={payload['discovered']!r}, expected {discovered!r}"
        )
    if payload["imported"] != imported:
        raise AssertionError(
            f"{label}: imported={payload['imported']!r}, expected {imported!r}"
        )
    if payload["items"] != items:
        raise AssertionError(f"{label}: items={payload['items']!r}, expected {items!r}")
    if payload["indexers"] != indexers:
        raise AssertionError(
            f"{label}: indexers={payload['indexers']!r}, expected {indexers!r}"
        )


def assert_input_unchanged(path: Path, expected_bytes: bytes, expected_sha: str, label: str) -> None:
    if path.is_symlink() or not path.is_file():
        raise AssertionError(f"{label}: input snapshot is no longer a regular non-symlink file")
    if path.read_bytes() != expected_bytes or vab.sha256_file(path) != expected_sha:
        raise AssertionError(f"{label}: input snapshot bytes changed")


def assert_video_review_summary_shape(
    payload: dict[str, Any],
    *,
    kind: str,
    titles: int,
    files: int,
    quality_profiles: int,
    label: str,
) -> None:
    if not isinstance(payload, dict) or set(payload.keys()) != EXPECTED_REVIEW_SUMMARY_KEYS:
        raise AssertionError(
            f"{label}: unexpected review-video summary keys {sorted(payload.keys())!r}"
        )
    if payload["kind"] != kind:
        raise AssertionError(f"{label}: kind={payload['kind']!r}, expected {kind!r}")
    for field, expected in (
        ("titles", titles),
        ("files", files),
        ("quality_profiles", quality_profiles),
    ):
        val = payload[field]
        if type(val) is not int or val != expected:
            raise AssertionError(f"{label}: {field}={val!r}, expected {expected!r}")
    if payload["dry_run"] is not True:
        raise AssertionError(f"{label}: dry_run={payload['dry_run']!r}, expected True")


def build_fixtures(src_dir: Path) -> dict[str, tuple[Path, bytes, str]]:
    sonarr_fixture = [
        {
            "title": "Synthetic Severance",
            "year": 2022,
            "imdbId": "tt11280740",
            "monitored": False,
            "path": "/synthetic-data/tv/Synthetic Severance",
            "rootFolderPath": "/synthetic-data/tv",
            "seriesType": "standard",
            "nextAiring": "2026-01-17T00:00:00Z",
            "statistics": {"episodeFileCount": 9},
            "images": [
                {
                    "coverType": "poster",
                    "remoteUrl": "https://image.tmdb.org/t/p/original/severance-poster.jpg",
                }
            ],
        },
        {
            "title": "Restricted Path Show",
            "path": "/synthetic-data/adult/Restricted Path Show",
            "rootFolderPath": "/synthetic-data/tv",
        },
        {
            "title": "Restricted Root Show",
            "path": "/synthetic-data/tv/Restricted Root Show",
            "rootFolderPath": " /synthetic-data/XXX ",
        },
        {
            "title": "Restricted Kind Alias Show",
            "kind": " Adult ",
            "path": "/synthetic-data/tv/Alias Show",
        },
        {
            "title": "Restricted SeriesType Show",
            "seriesType": "Whisparr",
            "path": "/synthetic-data/tv/Whisparr Show",
        },
    ]

    radarr_fixture = [
        {
            "title": "Synthetic Arrival",
            "year": 2016,
            "tmdbId": 329865,
            "imdbId": "tt2543164",
            "monitored": False,
            "path": "/synthetic-data/movies/Synthetic Arrival (2016)",
            "rootFolderPath": "/synthetic-data/movies",
            "minimumAvailability": "inCinemas",
            "inCinemas": "2016-11-11T00:00:00Z",
            "hasFile": False,
            "digitalRelease": "2017-01-31T00:00:00Z",
            "runtime": 116,
            "certification": "PG-13",
            "studio": "Paramount Pictures",
            "genres": ["Sci-Fi", "Young Adult"],
            "originalLanguage": {"name": "English"},
            "collection": {"tmdbId": 422837, "title": "Sci-Fi Collection"},
            "images": [
                {
                    "coverType": "poster",
                    "remoteUrl": "https://image.tmdb.org/t/p/original/arrival-poster.jpg",
                }
            ],
            "alternateTitles": [{"title": "Story of Your Life"}],
        },
        {
            "title": "Restricted Adult Flag",
            "adult": True,
            "path": "/synthetic-data/movies/Hidden",
        },
        {
            "title": "Restricted Whisparr Path",
            "path": "/synthetic-data/Whisparr/Hidden",
        },
        {
            "title": "Restricted Root Folder",
            "path": "/synthetic-data/movies/Hidden2",
            "rootFolderPath": "/synthetic-data/Adult",
        },
        {
            "title": "Restricted Genre Movie",
            "genres": ["Adult"],
            "path": "/synthetic-data/movies/Hidden3",
        },
        {
            "title": "Restricted Kind Movie",
            "kind": " xxx ",
            "path": "/synthetic-data/movies/Hidden4",
        },
    ]

    prowlarr_fixture = [
        {
            "id": 9,
            "name": "SyntheticPrivateTracker",
            "protocol": "usenet",
            "enable": True,
            "baseUrl": "https://prowlarr.internal.example/api",
            "apiKey": "secret-prowlarr-token",
        }
    ]

    fixtures: dict[str, tuple[Path, bytes, str]] = {}
    for name, data in (
        ("sonarr", sonarr_fixture),
        ("radarr", radarr_fixture),
        ("prowlarr", prowlarr_fixture),
    ):
        p = src_dir / f"{name}.json"
        raw = write_readonly_json(p, data)
        fixtures[name] = (p, raw, vab.sha256_file(p))
    return fixtures


OPTIONAL_ZERO_SIDE_EFFECT_TABLES = (
    "secrets_vault",
    "invitation_grants",
    "users",
    "user_invites",
    "user_invite_redemptions",
    "user_sessions",
    "pending_imports",
    "media_file_revisions",
    "import_effects",
    "request_approvals",
    "request_reservations",
)


def assert_zero_side_effect_tables(db_path: Path, label: str) -> None:
    for table in (
        "catalog_nodes",
        "media_files",
        "grab_history",
        "media_requests",
        "transfers",
        "transfer_bindings",
        "postprocess_jobs",
    ):
        count = vab.query_sqlite_ro(db_path, f"SELECT COUNT(*) FROM {table}")[0][0]
        if count != 0:
            raise AssertionError(f"{label}: expected 0 rows in {table}, got {count}")

    for table in OPTIONAL_ZERO_SIDE_EFFECT_TABLES:
        present = vab.query_sqlite_ro(
            db_path,
            "SELECT name FROM sqlite_master WHERE type='table' AND name=?",
            (table,),
        )
        if present:
            count = vab.query_sqlite_ro(db_path, f"SELECT COUNT(*) FROM {table}")[0][0]
            if count != 0:
                raise AssertionError(f"{label}: expected 0 rows in {table}, got {count}")


def inspect_native_db(
    db_path: Path,
    *,
    expect_tv: bool,
    expect_movie: bool,
    label: str,
) -> dict[str, Any]:
    if not db_path.exists() or db_path.is_symlink() or not db_path.is_file():
        raise AssertionError(f"{label}: missing regular non-symlink monarr.db")
    vab.assert_no_sqlite_sidecars(db_path, context=f"{label} db")

    if vab.query_sqlite_ro(db_path, "PRAGMA quick_check") != [("ok",)]:
        raise AssertionError(f"{label}: PRAGMA quick_check failed")

    rows = vab.query_sqlite_ro(
        db_path,
        "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json "
        "FROM catalog_items ORDER BY kind, title, id",
    )
    expected_count = int(expect_tv) + int(expect_movie)
    if len(rows) != expected_count:
        raise AssertionError(f"{label}: expected {expected_count} catalog_items, got {len(rows)}")

    by_kind: dict[str, tuple[Any, ...]] = {}
    for row in rows:
        item_id, kind, title, year, external_id, monitored, qprof, root_path, status, meta_raw = row
        if monitored != 0:
            raise AssertionError(f"{label}: item {item_id} has monitored={monitored}, expected 0")
        if root_path != "":
            raise AssertionError(f"{label}: item {item_id} has non-empty root_path {root_path!r}")
        if status != "unmonitored":
            raise AssertionError(f"{label}: item {item_id} has status {status!r}, expected 'unmonitored'")
        if "/synthetic-data/" in meta_raw:
            raise AssertionError(f"{label}: item {item_id} metadata leaked detached path")
        meta = json.loads(meta_raw)
        if "root_folder_path" in meta:
            raise AssertionError(f"{label}: item {item_id} unexpectedly persisted root_folder_path")
        if kind == "tv":
            if (
                item_id != "sonarr:imdb:tt11280740"
                or title != "Synthetic Severance"
                or year != 2022
                or external_id != "tt11280740"
                or qprof != "default"
            ):
                raise AssertionError(f"{label}: unexpected tv row {row!r}")
            if (
                meta.get("imported_from") != "sonarr"
                or meta.get("imdb_id") != "tt11280740"
                or meta.get("release_date") != "2026-01-17"
                or meta.get("poster_url") != "https://image.tmdb.org/t/p/original/severance-poster.jpg"
                or meta.get("fanart_url") is not None
                or meta.get("source_monitored") is not False
                or meta.get("source_has_file") is not True
            ):
                raise AssertionError(f"{label}: unexpected tv metadata {meta!r}")
        elif kind == "movie":
            if (
                item_id != "radarr:tmdb:329865"
                or title != "Synthetic Arrival"
                or year != 2016
                or external_id != "tt2543164"
                or qprof != "default"
            ):
                raise AssertionError(f"{label}: unexpected movie row {row!r}")
            if (
                meta.get("imported_from") != "radarr"
                or meta.get("tmdb_id") != 329865
                or meta.get("imdb_id") != "tt2543164"
                or meta.get("release_date") != "2017-01-31"
                or meta.get("minimum_availability") != "in_cinemas"
                or meta.get("minimumAvailability") != "inCinemas"
                or meta.get("collection_tmdb_id") != 422837
                or meta.get("runtime_mins") != 116
                or meta.get("certification") != "PG-13"
                or meta.get("poster_url") != "https://image.tmdb.org/t/p/original/arrival-poster.jpg"
                or meta.get("fanart_url") is not None
                or meta.get("source_monitored") is not False
                or meta.get("source_has_file") is not False
            ):
                raise AssertionError(f"{label}: unexpected movie metadata {meta!r}")
        else:
            raise AssertionError(f"{label}: unexpected catalog kind {kind!r}")
        by_kind[kind] = row

    if expect_tv and "tv" not in by_kind:
        raise AssertionError(f"{label}: missing tv item")
    if expect_movie and "movie" not in by_kind:
        raise AssertionError(f"{label}: missing movie item")

    assert_zero_side_effect_tables(db_path, label)

    return {
        "db_sha256": vab.sha256_file(db_path),
        "rows": rows,
    }


def verify_detached_untrusted_staging_regression(
    binary: str,
    *,
    env: dict[str, str],
    tmp_root: Path,
    cwd_dir: Path,
) -> None:
    """Regression for detached unmonitored staging, absent hints, and unsafe artwork/credential stripping."""
    reg_root = tmp_root / "detached-regression"
    reg_src = reg_root / "source"
    reg_root.mkdir(mode=0o700)
    os.chmod(reg_root, 0o700)
    reg_src.mkdir(mode=0o700)
    os.chmod(reg_src, 0o700)

    db_path = reg_root / "data" / "monarr.db"
    cfg_path = write_private_config(reg_root, db_path)

    sonarr_snap = reg_src / "sonarr_untrusted.json"
    sonarr_raw = write_readonly_json(
        sonarr_snap,
        [
            {
                "title": "Synthetic Andor",
                "year": 2022,
                "tvdbId": 391060,
                "imdbId": "tt9253284",
                "monitored": True,
                "path": "/synthetic-data/tv/Andor",
                "rootFolderPath": "/synthetic-data/tv",
                "firstAired": "2022-09-21T00:00:00Z",
                "statistics": {"episodeFileCount": 12},
                "images": [
                    {"coverType": "poster", "url": "/MediaCover/1/poster.jpg"},
                    {
                        "coverType": "poster",
                        "remoteUrl": "http://127.0.0.1:8989/MediaCover/1/poster.jpg",
                    },
                    {
                        "coverType": "fanart",
                        "remoteUrl": "https://user:pass@image.tmdb.org/t/p/original/bad.jpg",
                    },
                ],
            },
            {
                "title": "Synthetic Minimal Show",
                "year": 2023,
                "tvdbId": 400001,
                "path": "/synthetic-data/tv/Minimal",
            },
        ],
    )
    sonarr_sha = vab.sha256_file(sonarr_snap)

    radarr_snap = reg_src / "radarr_untrusted.json"
    radarr_raw = write_readonly_json(
        radarr_snap,
        [
            {
                "title": "Synthetic Dune",
                "year": 2021,
                "tmdbId": 438631,
                "imdbId": "tt1160419",
                "monitored": True,
                "hasFile": True,
                "path": "/synthetic-data/movies/Dune (2021)",
                "rootFolderPath": "/synthetic-data/movies",
                "digitalRelease": "2021-10-22T00:00:00Z",
                "images": [
                    {
                        "coverType": "poster",
                        "remoteUrl": "https://image.tmdb.org/t/p/original/dune.jpg?apikey=synthetic-artwork-secret",
                    },
                    {
                        "coverType": "fanart",
                        "remoteUrl": "https://image.tmdb.org/t/p/original/dune-fanart.jpg",
                    },
                ],
            },
            {
                "title": "Synthetic Minimal Movie",
                "year": 2024,
                "tmdbId": 500002,
                "path": "/synthetic-data/movies/Minimal (2024)",
            },
        ],
    )
    radarr_sha = vab.sha256_file(radarr_snap)

    extra_leaks = [
        str(reg_root),
        str(cfg_path),
        str(db_path),
        str(sonarr_snap),
        str(radarr_snap),
        "Synthetic Andor",
        "Synthetic Minimal Show",
        "Synthetic Dune",
        "Synthetic Minimal Movie",
        "tt9253284",
        "tt1160419",
        "391060",
        "438631",
        "400001",
        "500002",
        "user:pass",
        "synthetic-artwork-secret",
        "127.0.0.1:8989",
        "/MediaCover/",
    ]

    for kind, snap_path, snap_raw, snap_sha in (
        ("sonarr", sonarr_snap, sonarr_raw, sonarr_sha),
        ("radarr", radarr_snap, radarr_raw, radarr_sha),
    ):
        proc = run_cli(
            binary,
            cfg_path,
            ["import-arr", "--kind", kind, "--snapshot", str(snap_path), "--apply"],
            env=env,
            cwd=cwd_dir,
        )
        if proc.returncode != 0:
            raise AssertionError(f"detached-regression {kind} failed with exit {proc.returncode}")
        assert_text_no_leaks(proc.stdout + proc.stderr, extra_leaks, f"detached-regression-{kind}")
        assert_summary_shape(
            json.loads(proc.stdout),
            source=kind,
            dry_run=False,
            discovered=2,
            imported=2,
            items=2,
            indexers=0,
            label=f"detached-regression-{kind}",
        )
        assert_input_unchanged(snap_path, snap_raw, snap_sha, f"detached-regression-{kind}")

    vab.assert_no_sqlite_sidecars(db_path, context="detached-regression db")
    if vab.query_sqlite_ro(db_path, "PRAGMA quick_check") != [("ok",)]:
        raise AssertionError("detached-regression: PRAGMA quick_check failed")

    rows = vab.query_sqlite_ro(
        db_path,
        "SELECT id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json "
        "FROM catalog_items ORDER BY id",
    )
    if len(rows) != 4:
        raise AssertionError(f"detached-regression: expected 4 catalog_items, got {len(rows)}")

    by_id: dict[str, dict[str, Any]] = {}
    for item_id, kind, title, year, external_id, monitored, qprof, root_path, status, meta_raw in rows:
        if monitored != 0:
            raise AssertionError(f"detached-regression: {item_id} monitored={monitored}, expected 0")
        if root_path != "":
            raise AssertionError(f"detached-regression: {item_id} root_path={root_path!r}, expected ''")
        if status != "unmonitored":
            raise AssertionError(f"detached-regression: {item_id} status={status!r}, expected 'unmonitored'")
        for forbidden in (
            "/synthetic-data/",
            "/MediaCover/",
            "127.0.0.1:8989",
            "user:pass",
            "synthetic-artwork-secret",
        ):
            if forbidden in meta_raw:
                raise AssertionError(f"detached-regression: {item_id} metadata leaked {forbidden!r}")
        meta = json.loads(meta_raw)
        if "root_folder_path" in meta:
            raise AssertionError(f"detached-regression: {item_id} persisted root_folder_path")
        by_id[item_id] = {
            "kind": kind,
            "title": title,
            "year": year,
            "external_id": external_id,
            "qprof": qprof,
            "meta": meta,
        }

    andor = by_id.get("sonarr:tvdb:391060")
    if not andor or andor["kind"] != "tv" or andor["external_id"] != "tt9253284":
        raise AssertionError(f"detached-regression: unexpected Andor row {andor!r}")
    andor_meta = andor["meta"]
    if (
        andor_meta.get("source_monitored") is not True
        or andor_meta.get("source_has_file") is not True
        or andor_meta.get("release_date") != "2022-09-21"
        or andor_meta.get("poster_url") is not None
        or andor_meta.get("fanart_url") is not None
    ):
        raise AssertionError(f"detached-regression: unexpected Andor metadata {andor_meta!r}")

    min_show = by_id.get("sonarr:tvdb:400001")
    if not min_show or min_show["kind"] != "tv":
        raise AssertionError(f"detached-regression: unexpected Minimal Show row {min_show!r}")
    if "source_monitored" in min_show["meta"] or "source_has_file" in min_show["meta"]:
        raise AssertionError(
            f"detached-regression: Minimal Show synthesized absent source hints {min_show['meta']!r}"
        )

    dune = by_id.get("radarr:tmdb:438631")
    if not dune or dune["kind"] != "movie" or dune["external_id"] != "tt1160419":
        raise AssertionError(f"detached-regression: unexpected Dune row {dune!r}")
    dune_meta = dune["meta"]
    if (
        dune_meta.get("source_monitored") is not True
        or dune_meta.get("source_has_file") is not True
        or dune_meta.get("release_date") != "2021-10-22"
        or dune_meta.get("poster_url") is not None
        or dune_meta.get("fanart_url") != "https://image.tmdb.org/t/p/original/dune-fanart.jpg"
    ):
        raise AssertionError(f"detached-regression: unexpected Dune metadata {dune_meta!r}")

    min_movie = by_id.get("radarr:tmdb:500002")
    if not min_movie or min_movie["kind"] != "movie":
        raise AssertionError(f"detached-regression: unexpected Minimal Movie row {min_movie!r}")
    if "source_monitored" in min_movie["meta"] or "source_has_file" in min_movie["meta"]:
        raise AssertionError(
            f"detached-regression: Minimal Movie synthesized absent source hints {min_movie['meta']!r}"
        )

    assert_zero_side_effect_tables(db_path, "detached-regression")


def run_negative_controls(
    binary: str,
    cfg_path: Path,
    db_path: Path,
    src_dir: Path,
    valid_sonarr: Path,
    env: dict[str, str],
    cwd_dir: Path,
    leak_markers: list[str],
) -> None:
    db_sha_before = vab.sha256_file(db_path)

    # 1. Symlink snapshot must be rejected (both dry-run and --apply).
    symlink_path = src_dir / "symlink-sonarr.json"
    os.symlink(valid_sonarr, symlink_path)
    for extra_args, tag in (([], "symlink-dry"), (["--apply"], "symlink-apply")):
        proc = run_cli(
            binary,
            cfg_path,
            ["import-arr", "--kind", "sonarr", "--snapshot", str(symlink_path), *extra_args],
            env=env,
            cwd=cwd_dir,
        )
        if proc.returncode == 0:
            raise AssertionError(f"{tag}: symlink snapshot unexpectedly succeeded")
        assert_text_no_leaks(
            proc.stdout + proc.stderr,
            [*leak_markers, str(symlink_path)],
            tag,
        )

    # 2. Overbound (>16 MiB) snapshot must be rejected.
    overlimit_path = src_dir / "overlimit.json"
    with open(overlimit_path, "wb") as fh:
        fh.truncate(MAX_SNAPSHOT_BYTES + 1)
    os.chmod(overlimit_path, 0o400)
    over_proc = run_cli(
        binary,
        cfg_path,
        ["import-arr", "--kind", "radarr", "--snapshot", str(overlimit_path), "--apply"],
        env=env,
        cwd=cwd_dir,
    )
    if over_proc.returncode == 0:
        raise AssertionError("overlimit snapshot unexpectedly succeeded")
    assert_text_no_leaks(
        over_proc.stdout + over_proc.stderr,
        [*leak_markers, str(overlimit_path)],
        "overlimit",
    )

    # 3. Malformed JSON / non-array object with secret / non-object array element.
    bad_obj_path = src_dir / "object-secret.json"
    bad_obj_path.write_bytes(
        b'{"apiKey":"synthetic-secret-token-obj","url":"http://127.0.0.1:8989"}'
    )
    os.chmod(bad_obj_path, 0o400)

    bad_syntax_path = src_dir / "malformed-syntax.json"
    bad_syntax_path.write_bytes(b'[{"title":"synthetic-secret-token-syntax",')
    os.chmod(bad_syntax_path, 0o400)

    bad_elem_path = src_dir / "non-object-elem.json"
    bad_elem_path.write_bytes(b'["synthetic-secret-token-elem"]')
    os.chmod(bad_elem_path, 0o400)

    missing_path = src_dir / "does-not-exist.json"

    for bad_path, kind, tag in (
        (bad_obj_path, "sonarr", "object-root"),
        (bad_syntax_path, "radarr", "malformed-syntax"),
        (bad_elem_path, "sonarr", "non-object-element"),
        (missing_path, "radarr", "missing-file"),
        (src_dir, "sonarr", "directory-path"),
    ):
        proc = run_cli(
            binary,
            cfg_path,
            ["import-arr", "--kind", kind, "--snapshot", str(bad_path), "--apply"],
            env=env,
            cwd=cwd_dir,
        )
        if proc.returncode == 0:
            raise AssertionError(f"{tag}: invalid snapshot unexpectedly succeeded")
        assert_text_no_leaks(
            proc.stdout + proc.stderr,
            [*leak_markers, str(bad_path)],
            tag,
        )

    # 4. Unknown --kind must be rejected cleanly.
    bad_kind_proc = run_cli(
        binary,
        cfg_path,
        ["import-arr", "--kind", "readarr", "--snapshot", str(valid_sonarr)],
        env=env,
        cwd=cwd_dir,
    )
    if bad_kind_proc.returncode == 0:
        raise AssertionError("unknown --kind unexpectedly succeeded")
    assert_text_no_leaks(
        bad_kind_proc.stdout + bad_kind_proc.stderr,
        leak_markers,
        "unknown-kind",
    )

    if vab.sha256_file(db_path) != db_sha_before:
        raise AssertionError("negative controls mutated existing monarr.db")


def build_video_review_fixtures(review_root: Path) -> dict[str, Any]:
    tv_root = review_root / "media" / "tv"
    movie_root = review_root / "media" / "movies"
    outside_dir = review_root / "outside"
    snap_dir = review_root / "snapshots"
    for d in (tv_root, movie_root, outside_dir, snap_dir):
        d.mkdir(parents=True, mode=0o700, exist_ok=True)
        os.chmod(d, 0o700)
    tv_root = tv_root.resolve()
    movie_root = movie_root.resolve()
    outside_dir = outside_dir.resolve()
    snap_dir = snap_dir.resolve()

    series_dir = tv_root / "Severance (2022)"
    season_dir = series_dir / "Season 01"
    movie_dir = movie_root / "Dune Part Two (2024)"
    season_dir.mkdir(parents=True, mode=0o700)
    movie_dir.mkdir(parents=True, mode=0o700)
    os.chmod(series_dir, 0o700)
    os.chmod(season_dir, 0o700)
    os.chmod(movie_dir, 0o700)

    ep_file = season_dir / "Severance - S01E01 - Good News About Hell WEBDL-1080p.mkv"
    ep_bytes = b"synthetic-severance-s01e01-payload"
    ep_file.write_bytes(ep_bytes)
    os.chmod(ep_file, 0o400)
    ep_sha = vab.sha256_file(ep_file)

    movie_file = movie_dir / "Dune Part Two (2024) Bluray-2160p.mkv"
    movie_bytes = b"synthetic-dune-part-two-payload"
    movie_file.write_bytes(movie_bytes)
    os.chmod(movie_file, 0o400)
    movie_sha = vab.sha256_file(movie_file)

    outside_file = outside_dir / "OutsideSecret.mkv"
    outside_bytes = b"outside-secret-payload"
    outside_file.write_bytes(outside_bytes)
    os.chmod(outside_file, 0o400)
    outside_sha = vab.sha256_file(outside_file)

    now = datetime.now(timezone.utc).replace(microsecond=0)
    now_iso = now.isoformat().replace("+00:00", "Z")
    ep1_air = (now - timedelta(days=30)).isoformat().replace("+00:00", "Z")
    ep2_air = (now + timedelta(days=3)).isoformat().replace("+00:00", "Z")
    ep3_air = (now - timedelta(days=5)).isoformat().replace("+00:00", "Z")
    cinema_dt = (now + timedelta(days=5)).isoformat().replace("+00:00", "Z")
    digital_dt = (now + timedelta(days=12)).isoformat().replace("+00:00", "Z")
    physical_dt = (now + timedelta(days=20)).isoformat().replace("+00:00", "Z")

    sonarr_obj = {
        "series": [
            {
                "id": 10,
                "title": "Severance",
                "year": 2022,
                "tvdbId": 371980,
                "imdbId": "tt11280740",
                "tmdbId": 95396,
                "monitored": True,
                "status": "continuing",
                "seriesType": "standard",
                "qualityProfileId": 1,
                "path": str(series_dir),
                "network": "Apple TV+",
                "runtime": 50,
                "certification": "TV-MA",
                "seasonFolder": True,
                "useSceneNumbering": False,
                "tags": [1],
                "seasons": [{"seasonNumber": 1, "monitored": True}],
            }
        ],
        "episode": [
            {
                "id": 101,
                "seriesId": 10,
                "tvdbId": 88001,
                "episodeFileId": 501,
                "seasonNumber": 1,
                "episodeNumber": 1,
                "title": "Good News About Hell",
                "airDateUtc": ep1_air,
                "monitored": True,
                "hasFile": True,
            },
            {
                "id": 102,
                "seriesId": 10,
                "tvdbId": 88002,
                "episodeFileId": 0,
                "seasonNumber": 1,
                "episodeNumber": 2,
                "title": "Half Loop",
                "airDateUtc": ep2_air,
                "monitored": True,
                "hasFile": False,
            },
            {
                "id": 103,
                "seriesId": 10,
                "tvdbId": 88003,
                "episodeFileId": 0,
                "seasonNumber": 1,
                "episodeNumber": 3,
                "title": "In Perpetuity",
                "airDateUtc": ep3_air,
                "monitored": True,
                "hasFile": False,
            },
        ],
        "episodefile": [
            {
                "id": 501,
                "seriesId": 10,
                "seasonNumber": 1,
                "relativePath": "Season 01/Severance - S01E01 - Good News About Hell WEBDL-1080p.mkv",
                "path": str(ep_file),
                "size": len(ep_bytes),
                "dateAdded": now_iso,
                "sceneName": "Severance.S01E01.1080p.ATVP.WEB-DL.DDP5.1.Atmos.H.264-NTb",
                "releaseGroup": "NTb",
                "quality": {
                    "quality": {"id": 3, "name": "WEBDL-1080p"},
                    "revision": {"version": 1, "real": 0, "isRepack": False},
                },
                "languages": [{"id": 1, "name": "English"}],
            }
        ],
        "qualityprofile": [
            {
                "id": 1,
                "name": "WEB-2160p",
                "upgradeAllowed": True,
                "cutoff": 19,
                "minFormatScore": 0,
                "cutoffFormatScore": 1000,
                "items": [
                    {
                        "allowed": True,
                        "quality": {"id": 3, "name": "WEBDL-1080p"},
                        "items": [],
                    },
                    {
                        "allowed": True,
                        "quality": {"id": 19, "name": "WEBDL-2160p"},
                        "items": [],
                    },
                ],
                "formatItems": [{"format": 1, "name": "DV", "score": 500}],
            }
        ],
        "qualitydefinition": [],
        "customformat": [
            {
                "id": 1,
                "name": "DV",
                "includeCustomFormatWhenRenaming": True,
                "specifications": [
                    {
                        "name": "DV",
                        "implementation": "ReleaseTitleSpecification",
                        "negate": False,
                        "required": True,
                        "fields": [{"name": "value", "value": "(?i)\\bDV\\b"}],
                    }
                ],
            }
        ],
        "delayprofile": [
            {
                "id": 1,
                "name": "Default",
                "order": 1,
                "enableUsenet": True,
                "enableTorrent": True,
                "preferredProtocol": "torrent",
                "usenetDelay": 60,
                "torrentDelay": 120,
                "bypassIfHighestQuality": True,
                "bypassIfAboveCustomFormatScore": False,
                "minimumCustomFormatScore": 0,
                "tags": [],
            }
        ],
        "releaseprofile": [
            {
                "id": 1,
                "name": "Prefer NTb",
                "enabled": True,
                "required": [],
                "ignored": ["CAM"],
                "indexerId": 0,
                "tags": [1],
            }
        ],
        "naming": {
            "renameEpisodes": True,
            "replaceIllegalCharacters": True,
            "standardEpisodeFormat": "{Series Title} - S{season:00}E{episode:00} - {Episode Title} {Quality Full}",
        },
        "tag": [{"id": 1, "label": "appletv"}],
        "blocklist": {
            "records": [
                {
                    "id": 77,
                    "sourceTitle": "Severance.S01E02.1080p.BROKEN-BAD",
                    "date": now_iso,
                    "protocol": "torrent",
                    "indexer": "MockIndexer",
                    "message": "corrupt archive",
                    "seriesId": 10,
                    "episodeIds": [102],
                    "quality": {
                        "quality": {"id": 3, "name": "WEBDL-1080p"},
                        "revision": {"version": 1, "real": 0, "isRepack": False},
                    },
                }
            ]
        },
        "exclusions": [],
    }

    radarr_obj = {
        "movie": [
            {
                "id": 20,
                "title": "Dune: Part Two",
                "year": 2024,
                "tmdbId": 693134,
                "imdbId": "tt15239678",
                "monitored": True,
                "hasFile": True,
                "isAvailable": False,
                "minimumAvailability": "released",
                "status": "inCinemas",
                "inCinemas": cinema_dt,
                "digitalRelease": digital_dt,
                "physicalRelease": physical_dt,
                "qualityProfileId": 1,
                "path": str(movie_dir),
                "runtime": 166,
                "studio": "Legendary",
                "tags": [2],
                "collection": {"tmdbId": 726871, "title": "Dune Collection"},
                "movieFile": {
                    "id": 901,
                    "relativePath": "Dune Part Two (2024) Bluray-2160p.mkv",
                    "path": str(movie_file),
                    "size": len(movie_bytes),
                    "dateAdded": now_iso,
                    "sceneName": "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV-FraMeSToR",
                    "releaseGroup": "FraMeSToR",
                    "edition": "IMAX",
                    "quality": {
                        "quality": {"id": 31, "name": "Remux-2160p"},
                        "revision": {"version": 1, "real": 0, "isRepack": False},
                    },
                    "languages": [{"id": 1, "name": "English"}],
                },
            }
        ],
        "collection": [
            {
                "id": 3,
                "tmdbId": 726871,
                "title": "Dune Collection",
                "monitored": True,
                "qualityProfileId": 1,
                "rootFolderPath": str(movie_root),
                "overview": "Arrakis",
            }
        ],
        "qualityprofile": [
            {
                "id": 1,
                "name": "UHD-Remux",
                "upgradeAllowed": True,
                "cutoff": 31,
                "minFormatScore": 0,
                "cutoffFormatScore": 500,
                "items": [
                    {
                        "allowed": True,
                        "quality": {"id": 31, "name": "Remux-2160p"},
                        "items": [],
                    }
                ],
                "formatItems": [],
            }
        ],
        "qualitydefinition": [],
        "customformat": [],
        "delayprofile": [],
        "naming": {
            "renameMovies": True,
            "standardMovieFormat": "{Movie Title} ({Release Year}) {Quality Full}",
        },
        "tag": [{"id": 2, "label": "imax"}],
        "blocklist": {"records": []},
        "exclusions": [],
    }

    sonarr_snap = snap_dir / "sonarr_v3_snapshot.json"
    sonarr_raw = write_readonly_json(sonarr_snap, sonarr_obj)
    sonarr_sha = vab.sha256_file(sonarr_snap)

    radarr_snap = snap_dir / "radarr_v3_snapshot.json"
    radarr_raw = write_readonly_json(radarr_snap, radarr_obj)
    radarr_sha = vab.sha256_file(radarr_snap)

    return {
        "tv_root": tv_root,
        "movie_root": movie_root,
        "series_dir": series_dir,
        "movie_dir": movie_dir,
        "outside_dir": outside_dir,
        "snap_dir": snap_dir,
        "ep_file": (ep_file, ep_bytes, ep_sha),
        "movie_file": (movie_file, movie_bytes, movie_sha),
        "outside_file": (outside_file, outside_bytes, outside_sha),
        "sonarr": (sonarr_snap, sonarr_raw, sonarr_sha),
        "radarr": (radarr_snap, radarr_raw, radarr_sha),
    }


def verify_review_video(
    binary: str,
    *,
    cfg_path: Path,
    db_path: Path,
    env: dict[str, str],
    tmp_root: Path,
    cwd_dir: Path,
    home_dir: Path,
    tmp_dir: Path,
) -> None:
    """Verify `monarr review-video` offline in-memory graph review and negative controls."""
    review_root = (tmp_root / "review-video")
    review_root.mkdir(mode=0o700)
    os.chmod(review_root, 0o700)
    review_root = review_root.resolve()

    fx = build_video_review_fixtures(review_root)
    tv_root: Path = fx["tv_root"]
    movie_root: Path = fx["movie_root"]
    series_dir: Path = fx["series_dir"]
    movie_dir: Path = fx["movie_dir"]
    snap_dir: Path = fx["snap_dir"]
    ep_file, ep_bytes, ep_sha = fx["ep_file"]
    movie_file, movie_bytes, movie_sha = fx["movie_file"]
    outside_file, outside_bytes, outside_sha = fx["outside_file"]
    sonarr_snap, sonarr_raw, sonarr_sha = fx["sonarr"]
    radarr_snap, radarr_raw, radarr_sha = fx["radarr"]

    db_sha_before = vab.sha256_file(db_path)

    review_leak_markers = [
        str(tmp_root),
        str(review_root),
        str(tv_root),
        str(movie_root),
        str(series_dir),
        str(movie_dir),
        str(ep_file),
        str(movie_file),
        str(outside_file),
        str(sonarr_snap),
        str(radarr_snap),
        str(cfg_path),
        str(db_path),
        "Severance",
        "Good News About Hell",
        "Half Loop",
        "In Perpetuity",
        "Dune: Part Two",
        "Dune Part Two",
        "Dune Collection",
        "WEB-2160p",
        "UHD-Remux",
        "MockIndexer",
        "Severance.S01E02",
        "Dune.Part.Two",
        "tt15239678",
        "693134",
        "371980",
        "95396",
        "Apple TV+",
        "Legendary",
        "FraMeSToR",
        "appletv",
        "imax",
        "Arrakis",
        "OutsideSecret",
        "LeakSecret",
        "leaked-review-secret",
    ]

    def assert_state_intact(label: str) -> None:
        assert_input_unchanged(sonarr_snap, sonarr_raw, sonarr_sha, f"{label}-sonarr-snap")
        assert_input_unchanged(radarr_snap, radarr_raw, radarr_sha, f"{label}-radarr-snap")
        assert_input_unchanged(ep_file, ep_bytes, ep_sha, f"{label}-ep-file")
        assert_input_unchanged(movie_file, movie_bytes, movie_sha, f"{label}-movie-file")
        assert_input_unchanged(outside_file, outside_bytes, outside_sha, f"{label}-outside-file")
        vab.assert_no_sqlite_sidecars(db_path, context=f"{label} db")
        if vab.sha256_file(db_path) != db_sha_before:
            raise AssertionError(f"{label}: monarr.db changed during offline review-video")
        if list(cwd_dir.iterdir()) or list(home_dir.iterdir()) or list(tmp_dir.iterdir()):
            raise AssertionError(f"{label}: review-video wrote files in cwd/home/tmp")

    # 1. Positive runs (each executed twice to confirm stability and zero side effects).
    for kind, root_dir, snap_path in (
        ("sonarr", tv_root, sonarr_snap),
        ("radarr", movie_root, radarr_snap),
    ):
        first_payload: dict[str, Any] | None = None
        for attempt in (1, 2):
            label = f"review-video-{kind}-{attempt}"
            proc = run_cli(
                binary,
                cfg_path,
                [
                    "review-video",
                    "--kind",
                    kind,
                    "--root",
                    str(root_dir),
                    "--snapshot",
                    str(snap_path),
                ],
                env=env,
                cwd=cwd_dir,
            )
            if proc.returncode != 0:
                raise AssertionError(f"{label}: exited with {proc.returncode}")
            assert_text_no_leaks(proc.stdout + proc.stderr, review_leak_markers, label)
            payload = json.loads(proc.stdout)
            assert_video_review_summary_shape(
                payload,
                kind=kind,
                titles=1,
                files=1,
                quality_profiles=1,
                label=label,
            )
            if first_payload is None:
                first_payload = payload
            elif payload != first_payload:
                raise AssertionError(
                    f"{label}: repeated review output drifted: {payload!r} != {first_payload!r}"
                )
            assert_state_intact(label)
    print("PASS review_video_sonarr_radarr_repeated_stable", flush=True)

    # 2. Negative controls: symlinks, traversal, outside files, false claims,
    #    mismatch, malformed snapshots, --apply, and --url must all fail closed.
    neg_dir = snap_dir / "negative"
    neg_dir.mkdir(mode=0o700)
    os.chmod(neg_dir, 0o700)

    def write_neg_json(name: str, obj: Any) -> Path:
        p = neg_dir / name
        write_readonly_json(p, obj)
        return p

    sym_snap = neg_dir / "sym-sonarr.json"
    os.symlink(sonarr_snap, sym_snap)

    sym_root = review_root / "sym-tv-root"
    os.symlink(tv_root, sym_root)

    sym_ep_file = series_dir / "Season 01" / "Symlinked.mkv"
    os.symlink(outside_file, sym_ep_file)
    sym_media_snap = write_neg_json(
        "sym-media.json",
        {
            "series": [{"id": 10, "title": "Severance", "path": str(series_dir)}],
            "episodefile": [
                {
                    "id": 501,
                    "seriesId": 10,
                    "path": str(sym_ep_file),
                    "size": len(outside_bytes),
                }
            ],
        },
    )

    traversal_rel_snap = write_neg_json(
        "traversal-rel.json",
        {
            "series": [{"id": 10, "title": "Severance", "path": str(series_dir)}],
            "episodefile": [
                {
                    "id": 501,
                    "seriesId": 10,
                    "relativePath": "../../outside/OutsideSecret.mkv",
                    "size": len(outside_bytes),
                }
            ],
        },
    )

    outside_sonarr_snap = write_neg_json(
        "outside-sonarr.json",
        {
            "series": [{"id": 10, "title": "Severance", "path": str(series_dir)}],
            "episodefile": [
                {
                    "id": 501,
                    "seriesId": 10,
                    "path": str(outside_file),
                    "size": len(outside_bytes),
                }
            ],
        },
    )
    outside_radarr_snap = write_neg_json(
        "outside-radarr.json",
        {
            "movie": [
                {
                    "id": 20,
                    "title": "Dune: Part Two",
                    "year": 2024,
                    "tmdbId": 693134,
                    "hasFile": True,
                    "path": str(movie_dir),
                    "movieFile": {
                        "id": 901,
                        "path": str(outside_file),
                        "size": len(outside_bytes),
                    },
                }
            ]
        },
    )

    false_sonarr_true_no_id = write_neg_json(
        "false-sonarr-true-no-id.json",
        {
            "series": [{"id": 10, "title": "Severance", "path": str(series_dir)}],
            "episode": [
                {
                    "id": 101,
                    "seriesId": 10,
                    "seasonNumber": 1,
                    "episodeNumber": 1,
                    "hasFile": True,
                }
            ],
        },
    )
    false_sonarr_false_with_id = write_neg_json(
        "false-sonarr-false-with-id.json",
        {
            "series": [{"id": 10, "title": "Severance", "path": str(series_dir)}],
            "episodefile": [
                {
                    "id": 501,
                    "seriesId": 10,
                    "path": str(ep_file),
                    "size": len(ep_bytes),
                }
            ],
            "episode": [
                {
                    "id": 101,
                    "seriesId": 10,
                    "seasonNumber": 1,
                    "episodeNumber": 1,
                    "hasFile": False,
                    "episodeFileId": 501,
                }
            ],
        },
    )
    false_radarr_true_no_mf = write_neg_json(
        "false-radarr-true-no-mf.json",
        {
            "movie": [
                {
                    "id": 20,
                    "title": "Dune: Part Two",
                    "year": 2024,
                    "tmdbId": 693134,
                    "hasFile": True,
                    "path": str(movie_dir),
                }
            ]
        },
    )
    false_radarr_false_with_mf = write_neg_json(
        "false-radarr-false-with-mf.json",
        {
            "movie": [
                {
                    "id": 20,
                    "title": "Dune: Part Two",
                    "year": 2024,
                    "tmdbId": 693134,
                    "hasFile": False,
                    "path": str(movie_dir),
                    "movieFile": {
                        "id": 901,
                        "path": str(movie_file),
                        "size": len(movie_bytes),
                    },
                }
            ]
        },
    )

    series2_dir = tv_root / "Andor (2022)"
    series2_dir.mkdir(mode=0o700)
    os.chmod(series2_dir, 0o700)
    ep2_file = series2_dir / "Andor - S01E01.mkv"
    ep2_bytes = b"synthetic-andor-payload"
    ep2_file.write_bytes(ep2_bytes)
    os.chmod(ep2_file, 0o400)
    cross_series_snap = write_neg_json(
        "cross-series-leak.json",
        {
            "series": [
                {"id": 10, "title": "Severance", "tvdbId": 371980, "path": str(series_dir)},
                {"id": 11, "title": "Andor", "tvdbId": 391060, "path": str(series2_dir)},
            ],
            "episodefile": [
                {
                    "id": 502,
                    "seriesId": 11,
                    "path": str(ep2_file),
                    "size": len(ep2_bytes),
                }
            ],
            "episode": [
                {
                    "id": 101,
                    "seriesId": 10,
                    "seasonNumber": 1,
                    "episodeNumber": 1,
                    "hasFile": True,
                    "episodeFileId": 502,
                }
            ],
        },
    )

    size_mismatch_snap = write_neg_json(
        "size-mismatch.json",
        {
            "series": [{"id": 10, "title": "Severance", "path": str(series_dir)}],
            "episodefile": [
                {
                    "id": 501,
                    "seriesId": 10,
                    "path": str(ep_file),
                    "size": len(ep_bytes) + 1,
                }
            ],
        },
    )
    zero_size_snap = write_neg_json(
        "zero-size.json",
        {
            "series": [{"id": 10, "title": "Severance", "path": str(series_dir)}],
            "episodefile": [
                {
                    "id": 501,
                    "seriesId": 10,
                    "path": str(ep_file),
                    "size": 0,
                }
            ],
        },
    )
    zero_id_snap = write_neg_json(
        "zero-id.json",
        {
            "series": [{"id": 0, "title": "Severance", "path": str(series_dir)}],
        },
    )

    malformed_syntax_snap = neg_dir / "malformed-syntax.json"
    malformed_syntax_snap.write_bytes(b'{"series":[{"title":"LeakSecret",')
    os.chmod(malformed_syntax_snap, 0o400)

    array_root_snap = write_neg_json("array-root.json", [{"title": "LeakSecret"}])
    missing_key_snap = write_neg_json("missing-key.json", {"qualityprofile": []})
    unsafe_url_snap = write_neg_json(
        "unsafe-url.json",
        {
            "series": [
                {
                    "id": 10,
                    "title": "Severance",
                    "path": str(series_dir),
                    "images": [
                        {"coverType": "poster", "remoteUrl": "http://127.0.0.1:8989/poster.jpg"}
                    ],
                }
            ]
        },
    )
    cred_snap = write_neg_json(
        "cred-snap.json",
        {"apiKey": "leaked-review-secret", "series": []},
    )
    missing_snap = neg_dir / "does-not-exist.json"

    negative_cases: list[tuple[str, list[str]]] = [
        ("symlink-snapshot", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(sym_snap)]),
        ("symlink-root", ["review-video", "--kind", "sonarr", "--root", str(sym_root), "--snapshot", str(sonarr_snap)]),
        ("symlink-media-file", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(sym_media_snap)]),
        ("traversal-root", ["review-video", "--kind", "sonarr", "--root", f"{tv_root}/../tv", "--snapshot", str(sonarr_snap)]),
        ("traversal-relative-path", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(traversal_rel_snap)]),
        ("outside-file-sonarr", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(outside_sonarr_snap)]),
        ("outside-file-radarr", ["review-video", "--kind", "radarr", "--root", str(movie_root), "--snapshot", str(outside_radarr_snap)]),
        ("false-has-file-sonarr-true", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(false_sonarr_true_no_id)]),
        ("false-has-file-sonarr-false", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(false_sonarr_false_with_id)]),
        ("false-has-file-radarr-true", ["review-video", "--kind", "radarr", "--root", str(movie_root), "--snapshot", str(false_radarr_true_no_mf)]),
        ("false-has-file-radarr-false", ["review-video", "--kind", "radarr", "--root", str(movie_root), "--snapshot", str(false_radarr_false_with_mf)]),
        ("cross-series-leak", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(cross_series_snap)]),
        ("kind-mismatch-sonarr-radarr", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(radarr_snap)]),
        ("kind-mismatch-radarr-sonarr", ["review-video", "--kind", "radarr", "--root", str(movie_root), "--snapshot", str(sonarr_snap)]),
        ("size-mismatch", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(size_mismatch_snap)]),
        ("zero-size", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(zero_size_snap)]),
        ("zero-id", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(zero_id_snap)]),
        ("malformed-syntax", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(malformed_syntax_snap)]),
        ("array-root", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(array_root_snap)]),
        ("missing-series-key", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(missing_key_snap)]),
        ("missing-snapshot-file", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(missing_snap)]),
        ("directory-snapshot", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(neg_dir)]),
        ("unsafe-http-url", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(unsafe_url_snap)]),
        ("credential-field", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(cred_snap)]),
        ("refuse-apply-flag", ["review-video", "--kind", "sonarr", "--root", str(tv_root), "--snapshot", str(sonarr_snap), "--apply"]),
        ("refuse-url-flag", ["review-video", "--kind", "radarr", "--root", str(movie_root), "--snapshot", str(radarr_snap), "--url", "https://example.invalid"]),
    ]

    neg_extra_leaks = [
        *review_leak_markers,
        str(neg_dir),
        str(sym_snap),
        str(sym_root),
        str(sym_ep_file),
        str(series2_dir),
        str(ep2_file),
        str(missing_snap),
        "Andor",
    ]
    for tag, cli_args in negative_cases:
        proc = run_cli(binary, cfg_path, cli_args, env=env, cwd=cwd_dir)
        if proc.returncode == 0:
            raise AssertionError(f"review-video {tag}: invalid invocation unexpectedly succeeded")
        assert_text_no_leaks(proc.stdout + proc.stderr, neg_extra_leaks, f"review-video-{tag}")
        assert_state_intact(f"review-video-{tag}")
    print("PASS review_video_negative_controls", flush=True)


def run_verification(binary: str, *, keep_temp: bool) -> None:
    tmp_root = Path(tempfile.mkdtemp(prefix="monarr-catalog-snapshot-")).resolve()
    os.chmod(tmp_root, 0o700)
    try:
        home_dir = tmp_root / "home"
        tmp_dir = tmp_root / "tmp"
        cwd_dir = tmp_root / "cwd"
        src_dir = tmp_root / "source"
        for d in (home_dir, tmp_dir, cwd_dir, src_dir):
            d.mkdir(mode=0o700)
            os.chmod(d, 0o700)
        env = vab.private_env(tmp_dir, home_dir)

        db_path = tmp_root / "data" / "monarr.db"
        cfg_path = write_private_config(tmp_root, db_path)
        fixtures = build_fixtures(src_dir)

        leak_markers = [
            str(tmp_root),
            str(cfg_path),
            str(db_path),
            *[str(p) for p, _, _ in fixtures.values()],
        ]

        # 1. Dry-run for Sonarr, Radarr, and Prowlarr (zero DB writes, input unchanged).
        for kind, exp_disc, exp_items, exp_idx in (
            ("sonarr", 1, 1, 0),
            ("radarr", 1, 1, 0),
            ("prowlarr", 1, 0, 1),
        ):
            snap_path, snap_raw, snap_sha = fixtures[kind]
            proc = run_cli(
                binary,
                cfg_path,
                ["import-arr", "--kind", kind, "--snapshot", str(snap_path)],
                env=env,
                cwd=cwd_dir,
            )
            if proc.returncode != 0:
                raise AssertionError(f"dry-run {kind} failed with exit {proc.returncode}")
            assert_text_no_leaks(proc.stdout + proc.stderr, leak_markers, f"dry-run-{kind}")
            payload = json.loads(proc.stdout)
            assert_summary_shape(
                payload,
                source=kind,
                dry_run=True,
                discovered=exp_disc,
                imported=0,
                items=exp_items,
                indexers=exp_idx,
                label=f"dry-run-{kind}",
            )
            assert_input_unchanged(snap_path, snap_raw, snap_sha, f"dry-run-{kind}")
            if db_path.exists():
                raise AssertionError(f"dry-run {kind} created monarr.db")
        if list(cwd_dir.iterdir()) or list(home_dir.iterdir()) or list(tmp_dir.iterdir()):
            raise AssertionError("dry-run created unapproved files in cwd/home/tmp")
        print("PASS import_arr_dry_run", flush=True)

        # 2. Apply Sonarr twice (first persists 1, second is idempotent with 0 imported).
        sonarr_path, sonarr_raw, sonarr_sha = fixtures["sonarr"]
        s1 = run_cli(
            binary,
            cfg_path,
            ["import-arr", "--kind", "sonarr", "--snapshot", str(sonarr_path), "--apply"],
            env=env,
            cwd=cwd_dir,
        )
        if s1.returncode != 0:
            raise AssertionError(f"sonarr apply-1 failed with exit {s1.returncode}")
        assert_text_no_leaks(s1.stdout + s1.stderr, leak_markers, "sonarr-apply-1")
        assert_summary_shape(
            json.loads(s1.stdout),
            source="sonarr",
            dry_run=False,
            discovered=1,
            imported=1,
            items=1,
            indexers=0,
            label="sonarr-apply-1",
        )
        db_after_s1 = inspect_native_db(
            db_path, expect_tv=True, expect_movie=False, label="sonarr-apply-1"
        )
        assert_input_unchanged(sonarr_path, sonarr_raw, sonarr_sha, "sonarr-apply-1")

        s2 = run_cli(
            binary,
            cfg_path,
            ["import-arr", "--kind", "sonarr", "--snapshot", str(sonarr_path), "--apply"],
            env=env,
            cwd=cwd_dir,
        )
        if s2.returncode != 0:
            raise AssertionError(f"sonarr apply-2 failed with exit {s2.returncode}")
        assert_text_no_leaks(s2.stdout + s2.stderr, leak_markers, "sonarr-apply-2")
        assert_summary_shape(
            json.loads(s2.stdout),
            source="sonarr",
            dry_run=False,
            discovered=1,
            imported=0,
            items=1,
            indexers=0,
            label="sonarr-apply-2",
        )
        db_after_s2 = inspect_native_db(
            db_path, expect_tv=True, expect_movie=False, label="sonarr-apply-2"
        )
        if db_after_s2["rows"] != db_after_s1["rows"]:
            raise AssertionError("repeat sonarr apply modified existing catalog_items")
        assert_input_unchanged(sonarr_path, sonarr_raw, sonarr_sha, "sonarr-apply-2")
        print("PASS import_arr_sonarr_apply_twice_idempotent", flush=True)

        # 3. Apply Radarr twice (first persists 1, second is idempotent with 0 imported).
        radarr_path, radarr_raw, radarr_sha = fixtures["radarr"]
        r1 = run_cli(
            binary,
            cfg_path,
            ["import-arr", "--kind", "radarr", "--snapshot", str(radarr_path), "--apply"],
            env=env,
            cwd=cwd_dir,
        )
        if r1.returncode != 0:
            raise AssertionError(f"radarr apply-1 failed with exit {r1.returncode}")
        assert_text_no_leaks(r1.stdout + r1.stderr, leak_markers, "radarr-apply-1")
        assert_summary_shape(
            json.loads(r1.stdout),
            source="radarr",
            dry_run=False,
            discovered=1,
            imported=1,
            items=1,
            indexers=0,
            label="radarr-apply-1",
        )
        db_after_r1 = inspect_native_db(
            db_path, expect_tv=True, expect_movie=True, label="radarr-apply-1"
        )
        assert_input_unchanged(radarr_path, radarr_raw, radarr_sha, "radarr-apply-1")

        r2 = run_cli(
            binary,
            cfg_path,
            ["import-arr", "--kind", "radarr", "--snapshot", str(radarr_path), "--apply"],
            env=env,
            cwd=cwd_dir,
        )
        if r2.returncode != 0:
            raise AssertionError(f"radarr apply-2 failed with exit {r2.returncode}")
        assert_text_no_leaks(r2.stdout + r2.stderr, leak_markers, "radarr-apply-2")
        assert_summary_shape(
            json.loads(r2.stdout),
            source="radarr",
            dry_run=False,
            discovered=1,
            imported=0,
            items=1,
            indexers=0,
            label="radarr-apply-2",
        )
        db_after_r2 = inspect_native_db(
            db_path, expect_tv=True, expect_movie=True, label="radarr-apply-2"
        )
        if db_after_r2["rows"] != db_after_r1["rows"]:
            raise AssertionError("repeat radarr apply modified existing catalog_items")
        assert_input_unchanged(radarr_path, radarr_raw, radarr_sha, "radarr-apply-2")
        print("PASS import_arr_radarr_apply_twice_idempotent", flush=True)

        # 4. Apply Prowlarr (redacted stub count only, zero secrets/items persisted).
        prowlarr_path, prowlarr_raw, prowlarr_sha = fixtures["prowlarr"]
        p1 = run_cli(
            binary,
            cfg_path,
            ["import-arr", "--kind", "prowlarr", "--snapshot", str(prowlarr_path), "--apply"],
            env=env,
            cwd=cwd_dir,
        )
        if p1.returncode != 0:
            raise AssertionError(f"prowlarr apply failed with exit {p1.returncode}")
        assert_text_no_leaks(p1.stdout + p1.stderr, leak_markers, "prowlarr-apply")
        assert_summary_shape(
            json.loads(p1.stdout),
            source="prowlarr",
            dry_run=False,
            discovered=1,
            imported=0,
            items=0,
            indexers=1,
            label="prowlarr-apply",
        )
        inspect_native_db(
            db_path, expect_tv=True, expect_movie=True, label="prowlarr-apply"
        )
        assert_input_unchanged(prowlarr_path, prowlarr_raw, prowlarr_sha, "prowlarr-apply")
        print("PASS import_arr_prowlarr_redacted", flush=True)

        # 5. Negative controls (symlink, overbound >16 MiB, malformed, missing, dir, bad kind).
        run_negative_controls(
            binary,
            cfg_path,
            db_path,
            src_dir,
            sonarr_path,
            env,
            cwd_dir,
            leak_markers,
        )
        for kind in ("sonarr", "radarr", "prowlarr"):
            snap_path, snap_raw, snap_sha = fixtures[kind]
            assert_input_unchanged(snap_path, snap_raw, snap_sha, f"post-negatives-{kind}")
        print("PASS import_arr_negative_controls", flush=True)

        # 6. Regression: detached untrusted staging (monitored:true/hasFile:true -> unmonitored/empty root,
        # absent source hints omitted, unsafe/credentialed artwork stripped).
        verify_detached_untrusted_staging_regression(
            binary,
            env=env,
            tmp_root=tmp_root,
            cwd_dir=cwd_dir,
        )
        print("PASS import_arr_detached_untrusted_staging", flush=True)

        # 7. Detached offline `monarr review-video` CLI checks.
        verify_review_video(
            binary,
            cfg_path=cfg_path,
            db_path=db_path,
            env=env,
            tmp_root=tmp_root,
            cwd_dir=cwd_dir,
            home_dir=home_dir,
            tmp_dir=tmp_dir,
        )
    finally:
        if not keep_temp:
            vab.cleanup_tempdir(tmp_root)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify `monarr import-arr` offline snapshot migration."
    )
    parser.add_argument(
        "--binary",
        required=True,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--keep-temp",
        action="store_true",
        help="Keep temporary verification directory on exit.",
    )
    args = parser.parse_args(argv)

    os.umask(0o077)
    binary = vab.validate_environment(args.binary)
    run_verification(binary, keep_temp=args.keep_temp)
    print("PASS all import-arr snapshot verifications succeeded.", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vab.redacted_excepthook
    raise SystemExit(main())
