#!/usr/bin/env python3
"""Isolated CLI and offline daemon readback verification for `monarr readarr-preview` (P11).

Exercises the real `monarr` binary against a detached synthetic Readarr SQLite
snapshot matching the verified Readarr column subset:
  1. Isolated private temp directories, clean private environment, zero writes on dry-run.
  2. Fixture covering two works with identical titles, ebook vs audiobook on the same
     work, multiple explicit languages, audiobook narrator alternatives, explicit
     ISBN-13/ASIN metadata, and unresolved/held controls (missing language, missing
     narrator, missing medium, conflicting ebook narrator, orphan work, invalid ISBN).
  3. Default dry-run: sanitized JSON output, zero unapproved writes, source untouched,
     no paths/titles/narrators/source_instance/SQLite bytes leaked.
  4. Staging to `--stage-dir`: exclusively created private directory with `monarr.db`
     in native schema, unmonitored items and edition nodes only, deterministic IDs,
     edition `domain_meta_json` language + narrator, zero jobs/grabs/media/transfers/vault.
  5. Repeat staging to a distinct new directory: identical deterministic IDs and counts,
     first stage and source untouched.
  6. Refusal controls: existing `--stage-dir` refused without overwrite, missing/truncated
     snapshot refused fail-closed.
  7. Offline daemon readback with `book_catalog = true` (`media-books`) and all remote/
     downloader modules disabled, verifying `GET /api/v1/library` returns the staged
     unmonitored `book` and `audiobook` items.
"""

from __future__ import annotations

import argparse
import json
import os
import secrets
import shutil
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
import verify_reader_import as vri  # noqa: E402

COMMAND_TIMEOUT_SECS = 20
EXPECTED_SCHEMA = "monarr.readarr.catalog-preview.v1"

FORBIDDEN_LEAK_MARKERS = (
    "Synthetic Shared Work Title",
    "Edition Francaise",
    "Audio Alpha",
    "Audio Beta",
    "Work Two German Ebook",
    "Synthetic Narrator Alpha",
    "Synthetic Narrator Beta",
    "Conflicting Ebook Narrator",
    "secret-library",
    "9780306406157",
    "9780140449136",
    "9783161484100",
    "B000000102",
    "B000000103",
    "B000000104",
    "gr-work-1",
    "gr-work-2",
    "SQLite format 3",
)


def assert_text_no_leaks(text: str, extra_markers: list[str], label: str) -> None:
    for marker in (*FORBIDDEN_LEAK_MARKERS, *extra_markers):
        if marker and marker in text:
            raise AssertionError(f"{label}: output leaked forbidden marker {marker!r}")


def build_readarr_fixture(db_path: Path) -> None:
    """Create a detached Readarr-like SQLite snapshot using verified columns."""
    conn = sqlite3.connect(db_path)
    try:
        conn.execute("PRAGMA journal_mode = DELETE")
        conn.executescript(
            """
            CREATE TABLE Books (
                Id INTEGER PRIMARY KEY,
                ForeignBookId TEXT,
                Title TEXT
            );
            CREATE TABLE Editions (
                Id INTEGER PRIMARY KEY,
                BookId INTEGER NOT NULL,
                ForeignEditionId TEXT,
                Title TEXT,
                Language TEXT,
                Format TEXT,
                IsEbook INTEGER,
                Monitored INTEGER,
                Isbn13 TEXT,
                Asin TEXT,
                NarratorName TEXT
            );
            CREATE TABLE BookFiles (
                Id INTEGER PRIMARY KEY,
                EditionId INTEGER,
                Path TEXT,
                Narration TEXT
            );

            -- Two distinct works sharing the same title (must never dedup by title).
            INSERT INTO Books (Id, ForeignBookId, Title) VALUES
                (1, 'gr-work-1', 'Synthetic Shared Work Title'),
                (2, 'gr-work-2', 'Synthetic Shared Work Title');

            -- Work 1: ebook in eng + fra, audiobook with two narrator alternatives.
            INSERT INTO Editions (
                Id, BookId, ForeignEditionId, Title, Language, Format,
                IsEbook, Monitored, Isbn13, Asin, NarratorName
            ) VALUES
                (101, 1, 'ed-101', 'Synthetic Shared Work Title', 'eng', 'EPUB', 1, 1, '9780306406157', NULL, NULL),
                (102, 1, 'ed-102', 'Edition Francaise', 'fra', 'Kindle Edition', 1, 0, '9780140449136', 'B000000102', NULL),
                (103, 1, 'ed-103', 'Audio Alpha', 'eng', 'Audiobook', 0, 1, NULL, 'B000000103', 'Synthetic Narrator Alpha'),
                (104, 1, 'ed-104', 'Audio Beta', 'eng', 'Audiobook', 0, 1, NULL, 'B000000104', 'Synthetic Narrator Beta');

            -- Work 2: valid German ebook + unresolved/held control editions.
            INSERT INTO Editions (
                Id, BookId, ForeignEditionId, Title, Language, Format,
                IsEbook, Monitored, Isbn13, Asin, NarratorName
            ) VALUES
                (201, 2, 'ed-201', 'Work Two German Ebook', 'deu', 'EPUB', 1, 1, '9783161484100', NULL, NULL),
                (202, 2, 'ed-202', 'Missing Lang Control', NULL, 'EPUB', 1, 1, NULL, NULL, NULL),
                (203, 2, 'ed-203', 'Missing Narrator Control', 'eng', 'Audiobook', 0, 1, NULL, NULL, NULL),
                (204, 2, 'ed-204', 'Missing Medium Control', 'eng', NULL, NULL, 1, NULL, NULL, NULL),
                (205, 2, 'ed-205', 'Conflicting Narrator Control', 'eng', 'EPUB', 1, 1, NULL, NULL, 'Conflicting Ebook Narrator'),
                (206, 999, 'ed-206', 'Orphan Work Control', 'eng', 'EPUB', 1, 1, NULL, NULL, NULL),
                (207, 2, 'ed-207', 'Invalid ISBN Control', 'eng', 'EPUB', 1, 1, '9780306406150', NULL, NULL);

            -- Optional BookFiles evidence with private path sentinel (only extension is inspected).
            INSERT INTO BookFiles (Id, EditionId, Path, Narration) VALUES
                (1, 101, '/private/readarr/secret-library/work1/book.epub', NULL),
                (2, 103, '/private/readarr/secret-library/work1/audio.m4b', 'Synthetic Narrator Alpha');
            """
        )
        conn.commit()
    finally:
        conn.close()
    os.chmod(db_path, 0o600)
    vab.assert_no_sqlite_sidecars(db_path, context="readarr fixture")


def run_cli(
    binary: str,
    args: list[str],
    *,
    env: dict[str, str],
    cwd: Path,
) -> sp.CompletedProcess[str]:
    return sp.run(
        [binary, *args],
        env=env,
        cwd=str(cwd),
        stdin=sp.DEVNULL,
        capture_output=True,
        text=True,
        timeout=COMMAND_TIMEOUT_SECS,
        check=False,
    )


def assert_preview_payload(
    payload: dict[str, Any],
    *,
    dry_run: bool,
    applied: bool,
    label: str,
) -> None:
    if payload.get("schema") != EXPECTED_SCHEMA:
        raise AssertionError(f"{label}: unexpected schema {payload.get('schema')!r}")
    if payload.get("dry_run") is not dry_run:
        raise AssertionError(f"{label}: dry_run={payload.get('dry_run')!r}, expected {dry_run!r}")
    if payload.get("applied") is not applied:
        raise AssertionError(f"{label}: applied={payload.get('applied')!r}, expected {applied!r}")
    if payload.get("grants_issued") != 0:
        raise AssertionError(f"{label}: grants_issued={payload.get('grants_issued')!r}, expected 0")
    if payload.get("items") != 3:
        raise AssertionError(f"{label}: items={payload.get('items')!r}, expected 3")
    if payload.get("nodes") != 5:
        raise AssertionError(f"{label}: nodes={payload.get('nodes')!r}, expected 5")
    holds = payload.get("holds")
    if not isinstance(holds, dict) or not holds:
        raise AssertionError(f"{label}: expected non-empty holds object, got {holds!r}")
    for reason, count in holds.items():
        if not isinstance(reason, str) or not reason or not isinstance(count, int) or count <= 0:
            raise AssertionError(f"{label}: invalid hold entry {reason!r}: {count!r}")
    if sum(holds.values()) < 5:
        raise AssertionError(f"{label}: expected at least 5 held editions, got {holds!r}")


def inspect_staged_db(
    stage_dir: Path,
    root_leak_markers: list[str],
    meta_leak_markers: list[str],
    label: str,
) -> dict[str, Any]:
    if not stage_dir.exists() or stage_dir.is_symlink() or not stage_dir.is_dir():
        raise AssertionError(f"{label}: stage_dir must be a real non-symlink directory")
    if stat.S_IMODE(stage_dir.stat().st_mode) != 0o700:
        raise AssertionError(
            f"{label}: expected stage_dir mode 0700, got {oct(stat.S_IMODE(stage_dir.stat().st_mode))}"
        )

    db_path = stage_dir / "monarr.db"
    if not db_path.exists() or db_path.is_symlink() or not db_path.is_file():
        raise AssertionError(f"{label}: missing regular non-symlink monarr.db")
    vab.assert_no_sqlite_sidecars(db_path, context=f"{label} staged db")

    if vab.query_sqlite_ro(db_path, "PRAGMA quick_check") != [("ok",)]:
        raise AssertionError(f"{label}: PRAGMA quick_check failed on staged monarr.db")

    item_rows = vab.query_sqlite_ro(
        db_path,
        "SELECT id, kind, title, monitored, root_path, status, metadata_json FROM catalog_items ORDER BY id",
    )
    if len(item_rows) != 3:
        raise AssertionError(f"{label}: expected 3 catalog_items, got {len(item_rows)}")

    expected_root_prefix = str(stage_dir / "library")
    kinds: list[str] = []
    item_ids: list[str] = []
    item_kinds_by_id: dict[str, str] = {}
    for item_id, kind, _title, monitored, root_path, _status, meta_json in item_rows:
        if monitored != 0:
            raise AssertionError(f"{label}: staged item {item_id} has monitored={monitored}, expected 0")
        if not str(root_path).startswith(expected_root_prefix):
            raise AssertionError(
                f"{label}: staged item {item_id} root_path={root_path!r} outside {expected_root_prefix!r}"
            )
        if "secret-library" in str(meta_json) or "secret-library" in str(root_path):
            raise AssertionError(f"{label}: staged item {item_id} leaked source path")
        for marker in root_leak_markers:
            if marker and (marker in str(root_path)):
                raise AssertionError(f"{label}: staged item {item_id} root_path leaked {marker!r}")
        for marker in meta_leak_markers:
            if marker and (marker in str(meta_json)):
                raise AssertionError(f"{label}: staged item {item_id} metadata_json leaked {marker!r}")
        kinds.append(kind)
        item_ids.append(item_id)
        item_kinds_by_id[item_id] = kind

    if sorted(kinds) != ["audiobook", "book", "book"]:
        raise AssertionError(f"{label}: unexpected item kinds {kinds!r}")

    node_rows = vab.query_sqlite_ro(
        db_path,
        "SELECT id, catalog_item_id, node_kind, monitored, domain_meta_json FROM catalog_nodes ORDER BY id",
    )
    if len(node_rows) != 5:
        raise AssertionError(f"{label}: expected 5 catalog_nodes, got {len(node_rows)}")

    node_ids: list[str] = []
    languages: set[str] = set()
    narrators: set[str] = set()
    edition_ids: set[str] = set()
    for node_id, cat_item_id, node_kind, monitored, domain_meta_raw in node_rows:
        if monitored != 0:
            raise AssertionError(f"{label}: staged node {node_id} has monitored={monitored}, expected 0")
        if node_kind != "edition":
            raise AssertionError(f"{label}: staged node {node_id} has node_kind={node_kind!r}")
        if cat_item_id not in item_kinds_by_id:
            raise AssertionError(f"{label}: staged node {node_id} references unknown item {cat_item_id!r}")
        meta = json.loads(domain_meta_raw)
        lang = meta.get("language")
        if not isinstance(lang, str) or not lang:
            raise AssertionError(f"{label}: staged node {node_id} missing language in domain_meta_json")
        languages.add(lang)
        ed_id = meta.get("edition_id")
        if ed_id is None:
            raise AssertionError(f"{label}: staged node {node_id} missing edition_id in domain_meta_json")
        edition_ids.add(str(ed_id))
        if item_kinds_by_id[cat_item_id] == "audiobook":
            narrator = meta.get("narrator")
            if not isinstance(narrator, str) or not narrator:
                raise AssertionError(
                    f"{label}: audiobook node {node_id} missing narrator in domain_meta_json"
                )
            narrators.add(narrator)
        node_ids.append(node_id)

    if languages != {"eng", "fra", "deu"}:
        raise AssertionError(f"{label}: unexpected edition languages {languages!r}")
    if narrators != {"Synthetic Narrator Alpha", "Synthetic Narrator Beta"}:
        raise AssertionError(f"{label}: unexpected audiobook narrators {narrators!r}")
    if len(edition_ids) != 5:
        raise AssertionError(f"{label}: expected 5 distinct edition_ids, got {edition_ids!r}")

    for table in (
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

    vault_tables = vab.query_sqlite_ro(
        db_path,
        "SELECT name FROM sqlite_master WHERE type='table' AND name='secrets_vault'",
    )
    if vault_tables:
        vault_count = vab.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM secrets_vault")[0][0]
        if vault_count != 0:
            raise AssertionError(f"{label}: expected 0 rows in secrets_vault, got {vault_count}")

    return {
        "db_path": db_path,
        "db_sha256": vab.sha256_file(db_path),
        "item_ids": item_ids,
        "item_kinds_by_id": item_kinds_by_id,
        "node_ids": node_ids,
    }


def verify_offline_daemon_readback(
    binary: str,
    *,
    staged_db: Path,
    expected_items_by_id: dict[str, str],
    root: Path,
    active_children: list[Any],
) -> None:
    daemon_root = root / "daemon_readback"
    data_dir = daemon_root / "data"
    dl_root = daemon_root / "downloads"
    book_root = daemon_root / "books"
    tv_root = daemon_root / "tv"
    movie_root = daemon_root / "movies"
    music_root = daemon_root / "music"
    staging_dir = daemon_root / "staging"
    cwd_dir = daemon_root / "cwd"
    home_dir = daemon_root / "home"
    tmp_dir = daemon_root / "tmp"
    for d in (
        daemon_root,
        data_dir,
        dl_root,
        book_root,
        tv_root,
        movie_root,
        music_root,
        staging_dir,
        cwd_dir,
        home_dir,
        tmp_dir,
    ):
        d.mkdir(mode=0o700, exist_ok=True)
        os.chmod(d, 0o700)

    db_copy = data_dir / "monarr.db"
    shutil.copyfile(staged_db, db_copy)
    os.chmod(db_copy, 0o600)

    port = vab.free_loopback_port()
    auth_token = secrets.token_hex(32)
    cfg_path = daemon_root / "monarr.toml"
    vri.write_reader_import_config(
        cfg_path,
        data_dir=data_dir,
        db_path=db_copy,
        dl_root=dl_root,
        book_root=book_root,
        tv_root=tv_root,
        movie_root=movie_root,
        music_root=music_root,
        staging_dir=staging_dir,
        port=port,
        auth_token=auth_token,
        media_tv=False,
        book_catalog=True,
        illustrated_catalog=False,
        mediaserver=False,
    )

    leak_checks = [auth_token, str(daemon_root), str(staged_db)]
    env = vab.private_env(tmp_dir, home_dir)
    proc = vab.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)
    try:
        for kind in ("book", "audiobook"):
            expected_ids = {
                iid for iid, k in expected_items_by_id.items() if k == kind
            }
            resp = vri.local_api_json(
                port,
                "GET",
                f"/api/v1/library?kind={kind}",
                auth_token,
                leak_checks,
                expected=(200,),
            )
            items = resp.get("items") or []
            by_id = {item.get("id"): item for item in items if isinstance(item, dict)}
            if set(by_id.keys()) != expected_ids:
                raise AssertionError(
                    f"daemon readback ({kind}): ids={set(by_id.keys())!r}, expected={expected_ids!r}"
                )
            for item_id, item in by_id.items():
                if item.get("monitored") is not False:
                    raise AssertionError(
                        f"daemon readback ({kind}): item {item_id} monitored={item.get('monitored')!r}, expected False"
                    )
    finally:
        vab.stop_monarr(proc, active_children)


def run_verification(binary: str, *, keep_temp: bool) -> None:
    tmp_root = Path(tempfile.mkdtemp(prefix="monarr-readarr-preview-")).resolve()
    os.chmod(tmp_root, 0o700)
    active_children: list[Any] = []
    try:
        home_dir = tmp_root / "home"
        tmp_dir = tmp_root / "tmp"
        cwd_dir = tmp_root / "cwd"
        src_dir = tmp_root / "source"
        for d in (home_dir, tmp_dir, cwd_dir, src_dir):
            d.mkdir(mode=0o700)
            os.chmod(d, 0o700)
        env = vab.private_env(tmp_dir, home_dir)

        source_instance = "readarr-synthetic-instance-01"
        snapshot_path = src_dir / "readarr-detached.db"
        build_readarr_fixture(snapshot_path)
        snapshot_sha_before = vab.sha256_file(snapshot_path)

        leak_markers = [
            str(tmp_root),
            str(snapshot_path),
            source_instance,
        ]
        # `root_path` legitimately starts with `stage_dir / "library"` (under `tmp_root`),
        # so check it against source-only markers while checking `metadata_json` against `tmp_root` too.
        root_leak_markers = [
            str(src_dir),
            str(snapshot_path),
            source_instance,
        ]
        meta_leak_markers = [
            str(tmp_root),
            str(src_dir),
            str(snapshot_path),
        ]

        # 1. Default dry-run: read-only, sanitized counts + holds, zero writes.
        dry_proc = run_cli(
            binary,
            [
                "readarr-preview",
                "--snapshot",
                str(snapshot_path),
                "--source-instance",
                source_instance,
            ],
            env=env,
            cwd=cwd_dir,
        )
        if dry_proc.returncode != 0:
            raise AssertionError(f"dry-run failed with exit {dry_proc.returncode}")
        assert_text_no_leaks(dry_proc.stdout + dry_proc.stderr, leak_markers, "dry-run")
        dry_payload = json.loads(dry_proc.stdout)
        assert_preview_payload(dry_payload, dry_run=True, applied=False, label="dry-run")
        if list(cwd_dir.iterdir()) or list(home_dir.iterdir()) or list(tmp_dir.iterdir()):
            raise AssertionError("dry-run created unapproved files in cwd/home/tmp")
        vab.assert_no_sqlite_sidecars(snapshot_path, context="snapshot after dry-run")
        if vab.sha256_file(snapshot_path) != snapshot_sha_before:
            raise AssertionError("dry-run mutated source snapshot")
        print("PASS readarr_preview_dry_run", flush=True)

        # 2. First staging run into a new private directory.
        stage_dir_1 = tmp_root / "stage-one"
        stage1_proc = run_cli(
            binary,
            [
                "readarr-preview",
                "--snapshot",
                str(snapshot_path),
                "--source-instance",
                source_instance,
                "--stage-dir",
                str(stage_dir_1),
            ],
            env=env,
            cwd=cwd_dir,
        )
        if stage1_proc.returncode != 0:
            raise AssertionError(f"stage-one failed with exit {stage1_proc.returncode}")
        assert_text_no_leaks(
            stage1_proc.stdout + stage1_proc.stderr,
            [*leak_markers, str(stage_dir_1)],
            "stage-one",
        )
        stage1_payload = json.loads(stage1_proc.stdout)
        assert_preview_payload(stage1_payload, dry_run=False, applied=True, label="stage-one")
        if stage1_payload["holds"] != dry_payload["holds"]:
            raise AssertionError("stage-one holds diverged from dry-run holds")
        stage1_info = inspect_staged_db(
            stage_dir_1, root_leak_markers, meta_leak_markers, "stage-one"
        )
        vab.assert_no_sqlite_sidecars(snapshot_path, context="snapshot after stage-one")
        if vab.sha256_file(snapshot_path) != snapshot_sha_before:
            raise AssertionError("stage-one mutated source snapshot")
        print("PASS readarr_preview_stage_one", flush=True)

        # 3. Repeat staging into a distinct new directory: deterministic IDs, no clobber.
        stage_dir_2 = tmp_root / "stage-two"
        stage2_proc = run_cli(
            binary,
            [
                "readarr-preview",
                "--snapshot",
                str(snapshot_path),
                "--source-instance",
                source_instance,
                "--stage-dir",
                str(stage_dir_2),
            ],
            env=env,
            cwd=cwd_dir,
        )
        if stage2_proc.returncode != 0:
            raise AssertionError(f"stage-two failed with exit {stage2_proc.returncode}")
        assert_text_no_leaks(
            stage2_proc.stdout + stage2_proc.stderr,
            [*leak_markers, str(stage_dir_2)],
            "stage-two",
        )
        stage2_payload = json.loads(stage2_proc.stdout)
        assert_preview_payload(stage2_payload, dry_run=False, applied=True, label="stage-two")
        stage2_info = inspect_staged_db(
            stage_dir_2, root_leak_markers, meta_leak_markers, "stage-two"
        )
        if stage2_info["item_ids"] != stage1_info["item_ids"]:
            raise AssertionError("item IDs are not deterministic across repeat staging")
        if stage2_info["node_ids"] != stage1_info["node_ids"]:
            raise AssertionError("node IDs are not deterministic across repeat staging")
        if vab.sha256_file(stage1_info["db_path"]) != stage1_info["db_sha256"]:
            raise AssertionError("repeat staging mutated first stage database")
        if vab.sha256_file(snapshot_path) != snapshot_sha_before:
            raise AssertionError("repeat staging mutated source snapshot")
        print("PASS readarr_preview_repeat_stage_deterministic", flush=True)

        # 4. Negative controls: existing stage dir, missing snapshot, truncated snapshot.
        clobber_proc = run_cli(
            binary,
            [
                "readarr-preview",
                "--snapshot",
                str(snapshot_path),
                "--source-instance",
                source_instance,
                "--stage-dir",
                str(stage_dir_1),
            ],
            env=env,
            cwd=cwd_dir,
        )
        if clobber_proc.returncode == 0:
            raise AssertionError("staging into existing stage_dir_1 unexpectedly succeeded")
        assert_text_no_leaks(
            clobber_proc.stdout + clobber_proc.stderr,
            [*leak_markers, str(stage_dir_1)],
            "existing-stage-refusal",
        )
        if vab.sha256_file(stage1_info["db_path"]) != stage1_info["db_sha256"]:
            raise AssertionError("failed clobber attempt mutated existing stage database")

        missing_snap = src_dir / "missing-readarr.db"
        missing_proc = run_cli(
            binary,
            [
                "readarr-preview",
                "--snapshot",
                str(missing_snap),
                "--source-instance",
                source_instance,
            ],
            env=env,
            cwd=cwd_dir,
        )
        if missing_proc.returncode == 0:
            raise AssertionError("missing snapshot unexpectedly succeeded")
        assert_text_no_leaks(
            missing_proc.stdout + missing_proc.stderr,
            [*leak_markers, str(missing_snap)],
            "missing-snapshot-refusal",
        )

        truncated_snap = src_dir / "truncated-readarr.db"
        truncated_snap.write_bytes(b"SQLite format 3\x00truncated")
        os.chmod(truncated_snap, 0o600)
        trunc_stage = tmp_root / "stage-truncated"
        trunc_proc = run_cli(
            binary,
            [
                "readarr-preview",
                "--snapshot",
                str(truncated_snap),
                "--source-instance",
                source_instance,
                "--stage-dir",
                str(trunc_stage),
            ],
            env=env,
            cwd=cwd_dir,
        )
        if trunc_proc.returncode == 0:
            raise AssertionError("truncated snapshot unexpectedly succeeded")
        if trunc_stage.exists():
            raise AssertionError("truncated snapshot created stage directory")
        assert_text_no_leaks(
            trunc_proc.stdout + trunc_proc.stderr,
            [*leak_markers, str(truncated_snap), str(trunc_stage)],
            "truncated-snapshot-refusal",
        )
        print("PASS readarr_preview_negative_controls", flush=True)

        # 5. Offline daemon readback with media-books enabled and no remote access.
        verify_offline_daemon_readback(
            binary,
            staged_db=stage1_info["db_path"],
            expected_items_by_id=stage1_info["item_kinds_by_id"],
            root=tmp_root,
            active_children=active_children,
        )
        if vab.sha256_file(stage1_info["db_path"]) != stage1_info["db_sha256"]:
            raise AssertionError("offline daemon readback mutated stage_dir_1 database")
        if vab.sha256_file(snapshot_path) != snapshot_sha_before:
            raise AssertionError("offline daemon readback mutated source snapshot")
        print("PASS readarr_preview_offline_daemon_readback", flush=True)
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
        if not keep_temp:
            vab.cleanup_tempdir(tmp_root)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Verify `monarr readarr-preview` offline staging and daemon readback."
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
    print("PASS all readarr-preview verifications succeeded.", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vab.redacted_excepthook
    raise SystemExit(main())
