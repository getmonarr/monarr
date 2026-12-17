#!/usr/bin/env python3
"""Standalone daemon HTTP verification for P11-C native Audiobook import.

Exercises real production ``POST /api/v1/manual-import`` on ``audiobook``
catalog occurrences (10-part MP3 edition + alternate M4B recording, plus a
chaptered single-file M4B audiobook) against a disposable loopback ``monarr``
daemon configured with ``book_catalog`` only:
  1. Isolated private temp directories, config, SQLite DB, HOME, and env.
  2. Explicit library item + edition/chapter occurrence seeding via HTTP API,
     matching ``audiobook_ten_part_edition_process_exit_recovers_part7_once``.
  3. Bounded negative-control boot (``book_catalog = false`` with TV enabled)
     refusing ``kind=audiobook`` with 503 without DB or filesystem mutation.
  4. Negative media validation (wrong track number, renamed non-audio payload,
     truncated MP3/M4B, corrupt MP3/M4B, out-of-bounds chapter M4B) never
     mutates coverage or storage.
  5. Positive manual-import of tagged multipart MP3s (with matching ``album``
     title), alternate M4B part, and chaptered single M4B -> exact raw bytes
     and SHA-256 match, source untouched, complete provenance coverage, and
     duplicate/hold refusal on replay.
  6. Clean daemon stop, read-only SQLite inspection, daemon restart, reopened
     ``available`` status verified once, and replay refusal after restart.
"""

from __future__ import annotations

import argparse
import json
import os
import secrets
import shutil
import sys
import tempfile
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_arr_backup as vab  # noqa: E402
import verify_audiobook_chapters as vac  # noqa: E402
import verify_reader_import as vri  # noqa: E402


PART_DURATION_SEC = 0.5


class AudiobookVerificationError(AssertionError):
    """Sanitized verification failure carrying step and category without paths or raw responses."""

    def __init__(self, message: str, *, step: str, category: str) -> None:
        super().__init__(message)
        self.step = step
        self.category = category


def classify_audiobook_failure(error: str) -> str:
    """Map a backend error string to a sanitized failure category token."""
    err = error.strip().lower()
    if not err:
        return "empty_error"
    if (
        "parent edition binding" in err
        or "resolve to an edition" in err
        or "edition_id metadata conflicts" in err
    ):
        return "parent_edition_binding"
    if "track number" in err and (
        "conflicts" in err or "exceeds" in err or "missing" in err or "invalid zero" in err
    ):
        return "track_mismatch"
    if "total_tracks" in err:
        return "total_tracks_mismatch"
    if "album metadata conflicts" in err:
        return "album_mismatch"
    if "language metadata conflicts" in err:
        return "language_mismatch"
    if (
        "chapter ends after" in err
        or "chapters are out of order" in err
        or "invalid chapter" in err
    ):
        return "chapter_out_of_bounds"
    if "audiobook inspection failed" in err:
        return "inspection_failed"
    if "zero duration" in err:
        return "zero_duration"
    if "already" in err or "held" in err or "duplicate" in err:
        return "duplicate_or_held"
    if "policy" in err or "protocol" in err:
        return "policy_violation"
    return "unknown_failure"


def verify_sanitized_classifier_self_check() -> None:
    """Focused regression check for failure classification and isolated defect enforcement."""
    cases = (
        ("audiobook chapter missing parent edition binding", "parent_edition_binding"),
        ("audiobook track number 2 conflicts with expected chapter 1", "track_mismatch"),
        ("audiobook total_tracks 9 conflicts with edition chapter count 10", "total_tracks_mismatch"),
        ("audiobook album metadata conflicts with expected title or edition", "album_mismatch"),
        ("audiobook language metadata conflicts with expected catalog language", "language_mismatch"),
        ("audiobook inspection failed: chapter ends after audio stream", "chapter_out_of_bounds"),
        ("audiobook inspection failed: ffprobe exited with error", "inspection_failed"),
        ("audiobook inspection failed: decoded duration mismatches probed duration", "inspection_failed"),
    )
    for raw_err, expected_cat in cases:
        actual_cat = classify_audiobook_failure(raw_err)
        if actual_cat != expected_cat:
            raise AudiobookVerificationError(
                f"classifier mismatch: expected {expected_cat}, got {actual_cat}",
                step="self-test",
                category="self_test_failure",
            )

    # Ensure assert_refused rejects a negative case that fails on parent binding instead of its defect.
    try:
        assert_refused(
            {
                "imported": [],
                "failed": [{"error": "audiobook chapter missing parent edition binding"}],
            },
            label="self-test-parent-mask",
            step="self-test",
            expected_category="inspection_failed",
        )
    except AudiobookVerificationError as exc:
        if exc.category != "parent_edition_binding":
            raise AudiobookVerificationError(
                f"expected parent_edition_binding category, got {exc.category}",
                step="self-test",
                category="self_test_failure",
            ) from exc
    else:
        raise AudiobookVerificationError(
            "assert_refused unexpectedly accepted parent_edition_binding",
            step="self-test",
            category="self_test_failure",
        )


def redacted_audiobook_excepthook(
    kind: type[BaseException], value: BaseException, tb: Any
) -> None:
    while tb and tb.tb_next:
        tb = tb.tb_next
    fname = Path(tb.tb_frame.f_code.co_filename).name if tb else ""
    lineno = tb.tb_lineno if tb else 0
    parts = ["FAIL", kind.__name__, fname, "line", str(lineno)]
    step = getattr(value, "step", None)
    category = getattr(value, "category", None)
    if isinstance(step, str) and step:
        parts.append(f"step={step}")
    if isinstance(category, str) and category:
        parts.append(f"category={category}")
    print(" ".join(parts), flush=True)


def write_audiobook_import_config(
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
    ffmpeg_bin: str,
    ffprobe_bin: str,
    port: int,
    auth_token: str,
    media_tv: bool = False,
    book_catalog: bool = True,
) -> None:
    cfg_text = f"""[general]
instance_name = "audiobook-import-verify"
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
illustrated_catalog = false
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
web = true
mcp = false

[globe]
auto_detect_wan_home = false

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
ffprobe_bin = {json.dumps(ffprobe_bin)}

[mediaserver]
ffmpeg_bin = {json.dumps(ffmpeg_bin)}

[web]
bind_addr = "{vab.HOST}:{port}"
auth_token = {json.dumps(auth_token)}
auth_bypass_local_lan = false
enable_ui = false
enable_mcp_http = false
enable_requests_portal = false
"""
    cfg_path.write_text(cfg_text, encoding="utf-8")
    os.chmod(cfg_path, 0o600)


def build_tagged_mp3_part(
    ffmpeg_bin: str,
    work_dir: Path,
    wav_path: Path,
    out_path: Path,
    *,
    part_num: int,
    total_parts: int,
    album_title: str,
) -> None:
    raw_mp3 = work_dir / f".raw_{out_path.name}"
    vac.encode_mp3(ffmpeg_bin, wav_path, raw_mp3, part_num, total_parts)
    vac.run_tool(
        [
            ffmpeg_bin,
            "-y",
            "-v",
            "error",
            "-nostdin",
            "-i",
            os.path.abspath(raw_mp3),
            "-c:a",
            "copy",
            "-metadata",
            f"album={album_title}",
            os.path.abspath(out_path),
        ],
        f"tag-mp3-{out_path.name}",
    )
    raw_mp3.unlink(missing_ok=True)


def build_tagged_chaptered_m4b(
    ffmpeg_bin: str,
    work_dir: Path,
    wav_path: Path,
    out_path: Path,
    *,
    chapters_ms: list[tuple[int, int, str]],
    album_title: str,
    label: str,
) -> None:
    meta_path = work_dir / f".meta_{out_path.stem}.ffmeta"
    raw_m4b = work_dir / f".raw_{out_path.name}"
    vac.write_ffmetadata(meta_path, chapters_ms)
    vac.encode_m4b(ffmpeg_bin, wav_path, meta_path, raw_m4b, label)
    vac.run_tool(
        [
            ffmpeg_bin,
            "-y",
            "-v",
            "error",
            "-nostdin",
            "-i",
            os.path.abspath(raw_m4b),
            "-map",
            "0",
            "-map_chapters",
            "0",
            "-c",
            "copy",
            "-metadata",
            f"album={album_title}",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
            os.path.abspath(out_path),
        ],
        f"tag-m4b-{label}",
    )
    raw_m4b.unlink(missing_ok=True)
    meta_path.unlink(missing_ok=True)


def seed_audiobook_catalog(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    audiobook_root: Path,
) -> dict[str, Any]:
    """Seed the 10-part + alternate edition audiobook and a single-M4B audiobook."""
    dune = vri.local_api_json(
        port,
        "POST",
        "/api/v1/library",
        auth_token,
        secrets_and_paths,
        payload={"kind": "audiobook", "title": "Dune", "monitored": True},
        expected=(201,),
    )
    dune_id = dune["id"]
    if Path(dune["root_path"]).resolve() != audiobook_root.resolve():
        raise AssertionError(
            f"dune: unexpected root_path {dune['root_path']} != {audiobook_root}"
        )

    def add_node(item_id: str, payload: dict[str, Any]) -> dict[str, Any]:
        return vri.local_api_json(
            port,
            "POST",
            f"/api/v1/library/{item_id}/nodes",
            auth_token,
            secrets_and_paths,
            payload=payload,
            expected=(201,),
        )

    # Exact edition/chapter structure from audiobook_ten_part_edition_process_exit_recovers_part7_once.
    add_node(
        dune_id,
        {
            "id": "ed-en",
            "node_kind": "edition",
            "index_number": 1,
            "monitored": True,
            "title": "English Unabridged",
            "status": "wanted",
            "domain_meta": {
                "language": "en",
                "edition_id": "ed-en",
                "manual_tags": ["selected-edition"],
            },
        },
    )
    en_parts: list[str] = []
    for i in range(1, 11):
        nid = f"ab-en-{i}"
        add_node(
            dune_id,
            {
                "id": nid,
                "node_kind": "chapter",
                "parent_node_id": "ed-en",
                "index_number": i,
                "monitored": True,
                "title": f"Part {i}",
                "status": "wanted",
                "domain_meta": {
                    "language": "en",
                    "edition_id": "ed-en",
                    "manual_tags": [f"manual-part-{i}"],
                },
            },
        )
        en_parts.append(nid)

    add_node(
        dune_id,
        {
            "id": "ed-es",
            "node_kind": "edition",
            "index_number": 2,
            "monitored": False,
            "title": "Spanish Translation",
            "status": "wanted",
            "domain_meta": {
                "language": "es",
                "edition_id": "ed-es",
                "manual_tags": ["spanish-translation"],
            },
        },
    )
    add_node(
        dune_id,
        {
            "id": "ab-es-1",
            "node_kind": "chapter",
            "parent_node_id": "ed-es",
            "index_number": 1,
            "monitored": False,
            "title": "Parte 1",
            "status": "wanted",
            "domain_meta": {
                "language": "es",
                "edition_id": "ed-es",
                "manual_tags": ["other-edition-tag"],
            },
        },
    )

    add_node(
        dune_id,
        {
            "id": "ed-alt",
            "node_kind": "edition",
            "index_number": 3,
            "monitored": True,
            "title": "Alternate Narrator",
            "status": "wanted",
            "domain_meta": {
                "language": "en",
                "edition_id": "ed-alt",
                "narrator": "Alternate",
                "manual_tags": ["alternate-edition"],
            },
        },
    )
    add_node(
        dune_id,
        {
            "id": "ab-alt-1",
            "node_kind": "chapter",
            "parent_node_id": "ed-alt",
            "index_number": 1,
            "monitored": True,
            "title": "Alternate Part 1",
            "status": "wanted",
            "domain_meta": {
                "language": "en",
                "edition_id": "ed-alt",
                "narrator": "Alternate",
                "manual_tags": ["alternate-part-1"],
            },
        },
    )

    single = vri.local_api_json(
        port,
        "POST",
        "/api/v1/library",
        auth_token,
        secrets_and_paths,
        payload={"kind": "audiobook", "title": "Dune M4B", "monitored": True},
        expected=(201,),
    )
    single_id = single["id"]
    if Path(single["root_path"]).resolve() != audiobook_root.resolve():
        raise AudiobookVerificationError(
            "dune-m4b: unexpected root_path",
            step="seed-catalog",
            category="seed_mismatch",
        )
    add_node(
        single_id,
        {
            "id": "ed-single",
            "node_kind": "edition",
            "index_number": 1,
            "monitored": True,
            "title": "Dune M4B",
            "status": "wanted",
            "domain_meta": {
                "language": "en",
                "edition_id": "ed-single",
                "manual_tags": ["single-m4b-edition"],
            },
        },
    )
    add_node(
        single_id,
        {
            "id": "ab-single-1",
            "node_kind": "chapter",
            "parent_node_id": "ed-single",
            "index_number": 1,
            "monitored": True,
            "title": "Full Book",
            "status": "wanted",
            "domain_meta": {
                "language": "en",
                "edition_id": "ed-single",
                "manual_tags": ["single-m4b-chapter"],
            },
        },
    )

    return {
        "dune": {
            "item_id": dune_id,
            "title": "Dune",
            "item_root": audiobook_root,
            "en_parts": en_parts,
            "alt_part": "ab-alt-1",
            "unmonitored_part": "ab-es-1",
            "monitored_nodes": en_parts + ["ab-alt-1"],
            "all_nodes": ["ed-en"] + en_parts + ["ed-es", "ab-es-1", "ed-alt", "ab-alt-1"],
        },
        "single": {
            "item_id": single_id,
            "title": "Dune M4B",
            "item_root": audiobook_root,
            "edition_id": "ed-single",
            "node_id": "ab-single-1",
            "monitored_nodes": ["ab-single-1"],
            "all_nodes": ["ed-single", "ab-single-1"],
        },
    }


def assert_seeded_unmutated(
    db_path: Path,
    catalog: dict[str, Any],
    label: str,
) -> None:
    for key, spec in catalog.items():
        item_rows = vab.query_sqlite_ro(
            db_path,
            "SELECT status, root_path FROM catalog_items WHERE id = ?",
            (spec["item_id"],),
        )
        if item_rows != [("wanted", str(spec["item_root"]))]:
            raise AudiobookVerificationError(
                f"{label} ({key}): catalog_items mutated",
                step=label,
                category="unexpected_mutation",
            )
        node_rows = vab.query_sqlite_ro(
            db_path,
            "SELECT id, status FROM catalog_nodes WHERE catalog_item_id = ?",
            (spec["item_id"],),
        )
        by_id = dict(node_rows)
        if set(by_id) != set(spec["all_nodes"]) or any(
            st != "wanted" for st in by_id.values()
        ):
            raise AudiobookVerificationError(
                f"{label} ({key}): catalog_nodes mutated",
                step=label,
                category="unexpected_mutation",
            )
        file_rows = vab.query_sqlite_ro(
            db_path,
            "SELECT id, path FROM media_files WHERE catalog_item_id = ?",
            (spec["item_id"],),
        )
        if file_rows:
            raise AudiobookVerificationError(
                f"{label} ({key}): unexpected media_files count={len(file_rows)}",
                step=label,
                category="unexpected_mutation",
            )
        item_files = vri.list_files_under(spec["item_root"] / spec["title"])
        if item_files:
            raise AudiobookVerificationError(
                f"{label} ({key}): unexpected library files count={len(item_files)}",
                step=label,
                category="unexpected_mutation",
            )


def assert_provenance_empty(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    item_id: str,
    expected_missing: list[str],
    label: str,
    *,
    step: str = "negative-media",
) -> None:
    prov = vri.local_api_json(
        port,
        "GET",
        f"/api/v1/library/{item_id}/provenance",
        auth_token,
        secrets_and_paths,
        expected=(200,),
    )
    files = prov.get("files") or []
    if files:
        raise AudiobookVerificationError(
            f"{label}: expected 0 provenance files, got {len(files)}",
            step=step,
            category="unexpected_mutation",
        )
    coverage = prov.get("coverage") or {}
    if coverage.get("complete") is not False:
        raise AudiobookVerificationError(
            f"{label}: expected coverage.complete=False",
            step=step,
            category="coverage_mismatch",
        )
    if coverage.get("covered") != []:
        raise AudiobookVerificationError(
            f"{label}: expected coverage.covered=[]",
            step=step,
            category="coverage_mismatch",
        )
    if sorted(coverage.get("missing") or []) != sorted(expected_missing):
        raise AudiobookVerificationError(
            f"{label}: coverage.missing mismatch",
            step=step,
            category="coverage_mismatch",
        )


def assert_provenance_complete(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    item_id: str,
    expected_nodes: list[str],
    expected_files: dict[str, Path],
    label: str,
    *,
    step: str = "positive-import",
) -> None:
    prov = vri.local_api_json(
        port,
        "GET",
        f"/api/v1/library/{item_id}/provenance",
        auth_token,
        secrets_and_paths,
        expected=(200,),
    )
    item = prov.get("item") or {}
    if item.get("status") != "available":
        raise AudiobookVerificationError(
            f"{label}: expected status 'available', got {item.get('status')!r}",
            step=step,
            category="unexpected_status",
        )
    files = prov.get("files") or []
    if len(files) != len(expected_files):
        raise AudiobookVerificationError(
            f"{label}: expected {len(expected_files)} provenance files, got {len(files)}",
            step=step,
            category="coverage_mismatch",
        )
    actual_by_id = {f.get("media_file_id"): Path(f.get("path", "")).resolve() for f in files}
    expected_resolved = {fid: p.resolve() for fid, p in expected_files.items()}
    if actual_by_id != expected_resolved:
        raise AudiobookVerificationError(
            f"{label}: provenance file mapping mismatch",
            step=step,
            category="coverage_mismatch",
        )
    coverage = prov.get("coverage") or {}
    if coverage.get("complete") is not True:
        raise AudiobookVerificationError(
            f"{label}: expected coverage.complete=True",
            step=step,
            category="coverage_mismatch",
        )
    if sorted(coverage.get("covered") or []) != sorted(expected_nodes):
        raise AudiobookVerificationError(
            f"{label}: coverage.covered mismatch",
            step=step,
            category="coverage_mismatch",
        )
    if coverage.get("missing") != []:
        raise AudiobookVerificationError(
            f"{label}: expected coverage.missing=[]",
            step=step,
            category="coverage_mismatch",
        )


def assert_refused(
    resp: dict[str, Any],
    *,
    label: str,
    step: str = "negative-media",
    expected_category: str,
    expected_substrings: tuple[str, ...] = (),
) -> None:
    imported = resp.get("imported") or []
    failed = resp.get("failed") or []
    if imported:
        raise AudiobookVerificationError(
            f"{label}: invalid audio unexpectedly imported (count={len(imported)})",
            step=step,
            category="unexpected_import",
        )
    if len(failed) != 1 or not str(failed[0].get("error") or "").strip():
        raise AudiobookVerificationError(
            f"{label}: expected 1 failed entry with error, got failed_count={len(failed)}",
            step=step,
            category="unexpected_failure_shape",
        )
    err = str(failed[0].get("error") or "").strip()
    actual_category = classify_audiobook_failure(err)
    if actual_category == "parent_edition_binding" and expected_category != "parent_edition_binding":
        raise AudiobookVerificationError(
            f"{label}: masked by parent edition binding instead of {expected_category}",
            step=step,
            category=actual_category,
        )
    if actual_category != expected_category:
        raise AudiobookVerificationError(
            f"{label}: expected failure category {expected_category!r}, got {actual_category!r}",
            step=step,
            category=actual_category,
        )
    err_lower = err.lower()
    for substr in expected_substrings:
        if substr.lower() not in err_lower:
            raise AudiobookVerificationError(
                f"{label}: failure did not match expected defect token for {expected_category}",
                step=step,
                category=actual_category,
            )


def run_verification(binary: str, keep_temp: bool) -> None:
    verify_sanitized_classifier_self_check()
    ffmpeg_bin = os.path.abspath(vac.resolve_binary("ffmpeg", "ffmpeg"))
    ffprobe_bin = os.path.abspath(vac.resolve_binary("ffprobe", "ffprobe"))
    if not Path(ffmpeg_bin).is_absolute() or not Path(ffprobe_bin).is_absolute():
        raise AssertionError("ffmpeg and ffprobe paths must be absolute")

    tmp_root = Path(tempfile.mkdtemp(prefix="monarr-audiobook-import-")).resolve()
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
        audiobook_root = book_root / "audiobooks"
        tv_root = media_root / "tv"
        movie_root = media_root / "movies"
        music_root = media_root / "music"
        staging_dir = tmp_root / "staging"
        work_dir = tmp_root / "work"
        for d in (
            home_dir,
            tmp_dir,
            cwd_dir,
            data_dir,
            dl_root,
            book_root,
            audiobook_root,
            tv_root,
            movie_root,
            music_root,
            staging_dir,
            work_dir,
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
            "ffmpeg_bin": ffmpeg_bin,
            "ffprobe_bin": ffprobe_bin,
            "port": port,
            "auth_token": auth_token,
        }
        write_audiobook_import_config(cfg_path, **cfg_kwargs)
        proc = vab.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)

        vri.assert_auth_negatives(port, auth_token, leak_checks)
        catalog = seed_audiobook_catalog(port, auth_token, secrets_and_paths, audiobook_root)
        vri.assert_library_statuses(
            port,
            auth_token,
            secrets_and_paths,
            {spec["item_id"]: "wanted" for spec in catalog.values()},
            "initial-wanted",
        )

        # Negative-control boot: book_catalog disabled with TV enabled refuses audiobook kind.
        vab.stop_monarr(proc, active_children)
        write_audiobook_import_config(
            cfg_path, **cfg_kwargs, media_tv=True, book_catalog=False
        )
        proc = vab.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)
        vri.assert_library_kind_refused(
            port,
            auth_token,
            secrets_and_paths,
            "audiobook",
            "media-books",
            "neg-books-disabled",
        )
        vab.stop_monarr(proc, active_children)
        assert_seeded_unmutated(db_path, catalog, "neg-books-disabled")

        # Restore native book_catalog config and reboot.
        write_audiobook_import_config(cfg_path, **cfg_kwargs)
        proc = vab.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)
        vri.assert_library_kind_available(
            port,
            auth_token,
            secrets_and_paths,
            "audiobook",
            {spec["item_id"]: "wanted" for spec in catalog.values()},
            "post-neg-control",
        )

        # Generate concise real audio fixtures via verify_audiobook_chapters helpers.
        tone_wavs: list[Path] = []
        tone_samples: list[list[int]] = []
        for idx, freq in enumerate(vac.CHAPTER_FREQS_HZ, start=1):
            samples = vac.generate_pcm_samples(freq, PART_DURATION_SEC)
            wav_path = work_dir / f"tone_{idx}.wav"
            vac.write_wav(wav_path, samples)
            tone_wavs.append(wav_path)
            tone_samples.append(samples)

        full_wav = work_dir / "full_chapters.wav"
        vac.write_wav(full_wav, [s for chunk in tone_samples for s in chunk])

        mp3_dir = dl_root / "dune-mp3"
        mp3_dir.mkdir(mode=0o700, exist_ok=True)
        mp3_parts: list[Path] = []
        for i in range(1, 11):
            part_path = mp3_dir / f"part-{i:02d}.mp3"
            build_tagged_mp3_part(
                ffmpeg_bin,
                work_dir,
                tone_wavs[(i - 1) % len(tone_wavs)],
                part_path,
                part_num=i,
                total_parts=10,
                album_title="Dune",
            )
            mp3_parts.append(part_path)

        alt_m4b = dl_root / "alt-part-01.m4b"
        build_tagged_chaptered_m4b(
            ffmpeg_bin,
            work_dir,
            tone_wavs[0],
            alt_m4b,
            chapters_ms=[(0, int(PART_DURATION_SEC * 1000), "Alternate Part 1")],
            album_title="Dune",
            label="alt-m4b",
        )

        single_m4b = dl_root / "dune-single.m4b"
        step_ms = int(PART_DURATION_SEC * 1000)
        build_tagged_chaptered_m4b(
            ffmpeg_bin,
            work_dir,
            full_wav,
            single_m4b,
            chapters_ms=[
                (0, step_ms, "Chapter 1"),
                (step_ms, 2 * step_ms, "Chapter 2"),
                (2 * step_ms, 3 * step_ms, "Chapter 3"),
            ],
            album_title="Dune M4B",
            label="single-m4b",
        )

        # Build negative media fixtures under dl_root.
        neg_dir = dl_root / "neg-audio"
        neg_dir.mkdir(mode=0o700, exist_ok=True)
        renamed_mp3 = neg_dir / "renamed_text.mp3"
        renamed_mp3.write_bytes(b"not-an-mp3-audio-stream" * 32)
        renamed_m4b = neg_dir / "renamed_text.m4b"
        renamed_m4b.write_bytes(b"not-an-m4b-container" * 32)

        mp3_raw = mp3_parts[0].read_bytes()
        truncated_mp3 = neg_dir / "truncated_part01.mp3"
        truncated_mp3.write_bytes(mp3_raw[: max(128, len(mp3_raw) // 3)])

        m4b_raw = single_m4b.read_bytes()
        truncated_m4b = neg_dir / "truncated_single.m4b"
        truncated_m4b.write_bytes(m4b_raw[: max(128, len(m4b_raw) // 3)])

        corrupt_mp3 = neg_dir / "corrupt.mp3"
        corrupt_mp3.write_bytes(b"\x00\xff\x13\x37" * 512)

        bad_chapters_m4b = neg_dir / "bad_chapters.m4b"
        build_tagged_chaptered_m4b(
            ffmpeg_bin,
            work_dir,
            full_wav,
            bad_chapters_m4b,
            chapters_ms=[
                (0, step_ms, "Chapter 1"),
                (step_ms, 2 * step_ms, "Chapter 2"),
                (2 * step_ms, 6 * step_ms, "Chapter 3 Beyond"),
            ],
            album_title="Dune M4B",
            label="bad-chapters",
        )

        dune_spec = catalog["dune"]
        single_spec = catalog["single"]
        negative_cases = [
            (
                "wrong-track-mp3",
                mp3_parts[1],
                dune_spec,
                "ab-en-1",
                "Dune Wrong Track",
                "track_mismatch",
                ("track number 2 conflicts with expected chapter 1",),
            ),
            (
                "renamed-mp3",
                renamed_mp3,
                dune_spec,
                "ab-en-1",
                "Dune Renamed MP3",
                "inspection_failed",
                ("audiobook inspection failed:",),
            ),
            (
                "truncated-mp3",
                truncated_mp3,
                dune_spec,
                "ab-en-1",
                "Dune Truncated MP3",
                "inspection_failed",
                ("audiobook inspection failed:",),
            ),
            (
                "corrupt-mp3",
                corrupt_mp3,
                dune_spec,
                "ab-en-1",
                "Dune Corrupt MP3",
                "inspection_failed",
                ("audiobook inspection failed:",),
            ),
            (
                "renamed-m4b",
                renamed_m4b,
                single_spec,
                single_spec["node_id"],
                "Dune M4B Renamed",
                "inspection_failed",
                ("audiobook inspection failed:",),
            ),
            (
                "truncated-m4b",
                truncated_m4b,
                single_spec,
                single_spec["node_id"],
                "Dune M4B Truncated",
                "inspection_failed",
                ("audiobook inspection failed:",),
            ),
            (
                "bad-chapters-m4b",
                bad_chapters_m4b,
                single_spec,
                single_spec["node_id"],
                "Dune M4B Bad Chapters",
                "chapter_out_of_bounds",
                ("audiobook inspection failed:", "chapter ends after"),
            ),
        ]
        for (
            label,
            src_path,
            spec,
            node_id,
            rel_title,
            expected_category,
            expected_substrings,
        ) in negative_cases:
            sha_before = vab.sha256_file(src_path)
            resp = vri.submit_manual_import(
                port,
                auth_token,
                secrets_and_paths,
                src_path=src_path,
                item_id=spec["item_id"],
                node_id=node_id,
                release_title=rel_title,
            )
            assert_refused(
                resp,
                label=label,
                step="negative-media",
                expected_category=expected_category,
                expected_substrings=expected_substrings,
            )
            if vab.sha256_file(src_path) != sha_before:
                raise AudiobookVerificationError(
                    f"{label}: negative source file modified on refusal",
                    step="negative-media",
                    category="source_mutated",
                )
            if vri.list_files_under(spec["item_root"] / spec["title"]):
                raise AudiobookVerificationError(
                    f"{label}: library files created on refusal",
                    step="negative-media",
                    category="unexpected_mutation",
                )
            assert_provenance_empty(
                port,
                auth_token,
                secrets_and_paths,
                spec["item_id"],
                spec["monitored_nodes"],
                label,
                step="negative-media",
            )

        vab.stop_monarr(proc, active_children)
        assert_seeded_unmutated(db_path, catalog, "post-negative-media")

        # Reboot and run positive imports.
        proc = vab.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)

        def import_and_verify_file(
            spec: dict[str, Any],
            node_id: str,
            src_path: Path,
            rel_title: str,
            label: str,
        ) -> tuple[str, Path]:
            src_bytes = src_path.read_bytes()
            src_sha = vab.sha256_file(src_path)
            resp = vri.submit_manual_import(
                port,
                auth_token,
                secrets_and_paths,
                src_path=src_path,
                item_id=spec["item_id"],
                node_id=node_id,
                release_title=rel_title,
            )
            imported = resp.get("imported") or []
            failed = resp.get("failed") or []
            if failed or len(imported) != 1:
                categories = [
                    classify_audiobook_failure(str(entry.get("error") or ""))
                    for entry in failed
                ]
                category = categories[0] if categories else "unexpected_import_count"
                raise AudiobookVerificationError(
                    f"{label}: expected 1 import and 0 failures "
                    f"(imported_count={len(imported)}, failed_count={len(failed)}, categories={categories})",
                    step="positive-import",
                    category=category,
                )
            imp = imported[0]
            if imp.get("catalog_item_id") != spec["item_id"]:
                raise AudiobookVerificationError(
                    f"{label}: catalog_item_id mismatch",
                    step="positive-import",
                    category="catalog_item_mismatch",
                )
            dest_path = Path(imp["dest_path"])
            if not dest_path.is_file():
                raise AudiobookVerificationError(
                    f"{label}: imported destination file missing",
                    step="positive-import",
                    category="missing_dest_file",
                )
            if not dest_path.resolve().is_relative_to(spec["item_root"].resolve()):
                raise AudiobookVerificationError(
                    f"{label}: imported destination outside item_root",
                    step="positive-import",
                    category="path_outside_root",
                )
            if vab.sha256_file(dest_path) != src_sha or dest_path.read_bytes() != src_bytes:
                raise AudiobookVerificationError(
                    f"{label}: dest bytes/sha differ from source",
                    step="positive-import",
                    category="byte_mismatch",
                )
            if not src_path.is_file() or vab.sha256_file(src_path) != src_sha:
                raise AudiobookVerificationError(
                    f"{label}: source file modified or removed",
                    step="positive-import",
                    category="source_mutated",
                )
            return imp["media_file_id"], dest_path

        dune_files: dict[str, Path] = {}
        dune_node_to_file: dict[str, str] = {}
        alt_fid, alt_dest = import_and_verify_file(
            dune_spec, dune_spec["alt_part"], alt_m4b, "Dune Alt", "dune:ab-alt-1"
        )
        dune_files[alt_fid] = alt_dest
        dune_node_to_file[dune_spec["alt_part"]] = alt_fid

        for idx, part_path in enumerate(mp3_parts, start=1):
            node_id = f"ab-en-{idx}"
            fid, dest = import_and_verify_file(
                dune_spec, node_id, part_path, f"Dune Part {idx}", f"dune:{node_id}"
            )
            dune_files[fid] = dest
            dune_node_to_file[node_id] = fid
            if idx < 10:
                vri.assert_library_statuses(
                    port,
                    auth_token,
                    secrets_and_paths,
                    {dune_spec["item_id"]: "partial"},
                    f"dune-partial-{idx}",
                )

        single_fid, single_dest = import_and_verify_file(
            single_spec,
            single_spec["node_id"],
            single_m4b,
            "Dune M4B",
            "single:ab-single-1",
        )
        single_files = {single_fid: single_dest}

        vri.assert_library_statuses(
            port,
            auth_token,
            secrets_and_paths,
            {dune_spec["item_id"]: "available", single_spec["item_id"]: "available"},
            "post-import-available",
        )
        assert_provenance_complete(
            port,
            auth_token,
            secrets_and_paths,
            dune_spec["item_id"],
            dune_spec["monitored_nodes"],
            dune_files,
            "dune:post-import",
        )
        assert_provenance_complete(
            port,
            auth_token,
            secrets_and_paths,
            single_spec["item_id"],
            single_spec["monitored_nodes"],
            single_files,
            "single:post-import",
        )

        # Replay before restart: must be held without duplicates.
        vri.assert_replay_held(
            vri.submit_manual_import(
                port,
                auth_token,
                secrets_and_paths,
                src_path=mp3_parts[6],
                item_id=dune_spec["item_id"],
                node_id="ab-en-7",
                release_title="Dune Part 7",
            ),
            label="dune:replay-part7-pre-restart",
        )
        vri.assert_replay_held(
            vri.submit_manual_import(
                port,
                auth_token,
                secrets_and_paths,
                src_path=single_m4b,
                item_id=single_spec["item_id"],
                node_id=single_spec["node_id"],
                release_title="Dune M4B",
            ),
            label="single:replay-pre-restart",
        )

        # Clean stop and read-only SQLite verification.
        vab.stop_monarr(proc, active_children)

        for spec, expected_files, expected_mapping_count in (
            (dune_spec, dune_files, 11),
            (single_spec, single_files, 1),
        ):
            item_rows = vab.query_sqlite_ro(
                db_path,
                "SELECT status, root_path FROM catalog_items WHERE id = ?",
                (spec["item_id"],),
            )
            if item_rows != [("available", str(spec["item_root"]))]:
                raise AssertionError(f"{spec['title']}: unexpected catalog_items: {item_rows}")

            node_rows = dict(
                vab.query_sqlite_ro(
                    db_path,
                    "SELECT id, status FROM catalog_nodes WHERE catalog_item_id = ?",
                    (spec["item_id"],),
                )
            )
            for nid in spec["monitored_nodes"]:
                if node_rows.get(nid) != "available":
                    raise AssertionError(f"{spec['title']}: node {nid} status={node_rows.get(nid)!r}")
            if "unmonitored_part" in spec and node_rows.get(spec["unmonitored_part"]) != "wanted":
                raise AssertionError(f"unmonitored part mutated: {node_rows}")

            file_rows = vab.query_sqlite_ro(
                db_path,
                "SELECT id, path FROM media_files WHERE catalog_item_id = ? AND superseded = 0",
                (spec["item_id"],),
            )
            if len(file_rows) != expected_mapping_count:
                raise AssertionError(
                    f"{spec['title']}: expected {expected_mapping_count} media_files, got {len(file_rows)}"
                )
            for fid, fpath in file_rows:
                if Path(fpath).resolve() != expected_files[fid].resolve():
                    raise AssertionError(f"{spec['title']}: DB path mismatch for {fid}: {fpath}")

        # Restart daemon on same isolated DB/config and verify reopened state + replay hold.
        proc = vab.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)
        vri.assert_library_statuses(
            port,
            auth_token,
            secrets_and_paths,
            {dune_spec["item_id"]: "available", single_spec["item_id"]: "available"},
            "post-restart-available",
        )
        assert_provenance_complete(
            port,
            auth_token,
            secrets_and_paths,
            dune_spec["item_id"],
            dune_spec["monitored_nodes"],
            dune_files,
            "dune:post-restart",
        )
        assert_provenance_complete(
            port,
            auth_token,
            secrets_and_paths,
            single_spec["item_id"],
            single_spec["monitored_nodes"],
            single_files,
            "single:post-restart",
        )

        dune_nodes = vri.local_api_json(
            port,
            "GET",
            f"/api/v1/library/{dune_spec['item_id']}/nodes",
            auth_token,
            secrets_and_paths,
            expected=(200,),
        )
        by_nid = {n["id"]: n for n in dune_nodes}
        for i in range(1, 11):
            nid = f"ab-en-{i}"
            if by_nid[nid]["status"] != "available":
                raise AssertionError(f"post-restart {nid} status={by_nid[nid]['status']!r}")
            if by_nid[nid]["domain_meta"].get("manual_tags") != [f"manual-part-{i}"]:
                raise AssertionError(f"post-restart {nid} manual_tags mutated")
        if by_nid["ab-es-1"]["monitored"] is not False or by_nid["ab-es-1"]["status"] != "wanted":
            raise AudiobookVerificationError(
                "post-restart ab-es-1 mutated",
                step="post-restart-verify",
                category="unexpected_mutation",
            )

        single_nodes = vri.local_api_json(
            port,
            "GET",
            f"/api/v1/library/{single_spec['item_id']}/nodes",
            auth_token,
            secrets_and_paths,
            expected=(200,),
        )
        single_by_nid = {n["id"]: n for n in single_nodes}
        ed_single = single_by_nid.get("ed-single") or {}
        if ed_single.get("node_kind") != "edition":
            raise AudiobookVerificationError(
                "post-restart single missing ed-single edition node",
                step="post-restart-verify",
                category="parent_edition_binding",
            )
        if (ed_single.get("domain_meta") or {}).get("edition_id") != "ed-single":
            raise AudiobookVerificationError(
                "post-restart ed-single edition_id metadata mismatch",
                step="post-restart-verify",
                category="parent_edition_binding",
            )
        ab_single = single_by_nid.get("ab-single-1") or {}
        if ab_single.get("parent_node_id") != "ed-single":
            raise AudiobookVerificationError(
                "post-restart ab-single-1 parent_node_id mismatch",
                step="post-restart-verify",
                category="parent_edition_binding",
            )
        if ab_single.get("status") != "available":
            raise AudiobookVerificationError(
                f"post-restart ab-single-1 status={ab_single.get('status')!r}",
                step="post-restart-verify",
                category="unexpected_status",
            )
        if (ab_single.get("domain_meta") or {}).get("edition_id") != "ed-single":
            raise AudiobookVerificationError(
                "post-restart ab-single-1 edition_id metadata mismatch",
                step="post-restart-verify",
                category="parent_edition_binding",
            )
        if (ab_single.get("domain_meta") or {}).get("manual_tags") != ["single-m4b-chapter"]:
            raise AudiobookVerificationError(
                "post-restart ab-single-1 manual_tags mutated",
                step="post-restart-verify",
                category="metadata_mismatch",
            )

        vri.assert_replay_held(
            vri.submit_manual_import(
                port,
                auth_token,
                secrets_and_paths,
                src_path=mp3_parts[6],
                item_id=dune_spec["item_id"],
                node_id="ab-en-7",
                release_title="Dune Part 7",
            ),
            label="dune:replay-part7-post-restart",
        )
        vri.assert_replay_held(
            vri.submit_manual_import(
                port,
                auth_token,
                secrets_and_paths,
                src_path=single_m4b,
                item_id=single_spec["item_id"],
                node_id=single_spec["node_id"],
                release_title="Dune M4B",
            ),
            label="single:replay-post-restart",
        )

        for spec, expected_files in ((dune_spec, dune_files), (single_spec, single_files)):
            disk_files = vri.list_files_under(spec["item_root"] / spec["title"])
            if sorted(p.resolve() for p in disk_files) != sorted(
                p.resolve() for p in expected_files.values()
            ):
                raise AssertionError(
                    f"{spec['title']}: unexpected library files after restart replay: {disk_files}"
                )

        vab.stop_monarr(proc, active_children)
        print(
            "PASS: audiobook manual-import verification succeeded for 10-part MP3 edition, "
            "alternate M4B part, and chaptered single M4B."
        )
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


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify Monarr daemon manual-import audiobook validation for MP3 and M4B."
    )
    parser.add_argument(
        "--binary",
        required=False,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--keep-temp",
        action="store_true",
        help="Keep temporary verification directory on exit.",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run in-process sanitized failure classifier and defect-isolation self-checks.",
    )
    args = parser.parse_args(argv)

    os.umask(0o077)
    if args.self_test:
        verify_sanitized_classifier_self_check()
        print("PASS: audiobook verification classifier self-test succeeded.")
        if not args.binary:
            return 0
    if not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    binary = vab.validate_environment(args.binary)
    run_verification(binary, keep_temp=args.keep_temp)
    return 0


if __name__ == "__main__":
    sys.excepthook = redacted_audiobook_excepthook
    raise SystemExit(main())
