#!/usr/bin/env python3
"""Offline P11-12 native book and illustrated acquisition verification driver.

Exercises single approved native EPUB (``book``), CBZ (``comic``), and CBZ
(``manga``) occurrences through the real ``monarr`` daemon and public HTTP API
with loopback Torznab + qBittorrent v2 simulation:
  1. Isolated private ``0700`` directories, config, SQLite DB, and environment
     with video, music, and *arr compat modules disabled.
  2. Native library item + monitored occurrence node creation via HTTP API.
  3. Auth guards, ambiguous/invalid ``interactive-search`` rejection, and
     stale/missing/invalid/conflicting ``grab`` rejection with zero client adds.
  4. Approved ``interactive-search`` (``node_id``) and ``grab`` (``node_ids``
     + ``policy_revision``) -> single qBittorrent add with ``monarr-...``
     owner tag, automatic reader validation, and publication into exact
     occurrence.
  5. Original seed bytes unchanged, read-only SQLite inspection while stopped,
     and post-restart retention without duplicate client adds or imports.

Usage:
    python3 scripts/verify_reader_acquisition.py --binary /absolute/path/to/monarr
"""

from __future__ import annotations

import argparse
import json
import os
import secrets
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_arr_backup as vb  # noqa: E402
import verify_music_import as vmi  # noqa: E402
import verify_reader_check as vrc  # noqa: E402
import verify_reader_import as vri  # noqa: E402
import verify_torrent_archive as vta  # noqa: E402


READER_CASES: tuple[dict[str, Any], ...] = (
    {
        "label": "book-epub",
        "kind": "book",
        "title": "Reader Acq Book",
        "node_kind": "edition",
        "node_title": "First Edition",
        "other_node_title": "Deluxe Edition",
        "release_title": "Reader Acq Book - First Edition [EPUB]",
        "filename": "Reader.Acq.Book.First.Edition.epub",
        "subdir": None,
        "book_catalog": True,
        "illustrated_catalog": False,
        "builder": vrc.build_valid_epub,
    },
    {
        "label": "comic-cbz",
        "kind": "comic",
        "title": "Reader Acq Comic",
        "node_kind": "issue",
        "node_title": "Issue 1",
        "other_node_title": "Issue 2",
        "release_title": "Reader Acq Comic Issue 1 [CBZ]",
        "filename": "Reader.Acq.Comic.Issue.001.cbz",
        "subdir": "comics",
        "book_catalog": False,
        "illustrated_catalog": True,
        "builder": vrc.build_valid_cbz,
    },
    {
        "label": "manga-cbz",
        "kind": "manga",
        "title": "Reader Acq Manga",
        "node_kind": "chapter",
        "node_title": "Chapter 1",
        "other_node_title": "Chapter 2",
        "release_title": "Reader Acq Manga Chapter 1 [CBZ]",
        "filename": "Reader.Acq.Manga.Chapter.001.cbz",
        "subdir": "manga",
        "book_catalog": False,
        "illustrated_catalog": True,
        "builder": vrc.build_valid_cbz,
    },
)


NEGATIVE_INTERACTIVE_SEARCH_CASES: tuple[tuple[str, dict[str, Any], tuple[int, ...]], ...] = (
    ("interactive_search_ambiguous_node", {"user_invoked": True}, (403,)),
    ("interactive_search_missing_node", {"node_id": "missing-node", "user_invoked": True}, (404,)),
    ("interactive_search_empty_node", {"node_id": "", "user_invoked": True}, (403,)),
)


def negative_grab_cases(
    *,
    candidate: dict[str, Any],
    node_id: str,
    other_node_id: str,
    policy_revision: str,
) -> tuple[tuple[str, dict[str, Any], tuple[int, ...]], ...]:
    """Build deterministic negative grab contract cases with exact expected HTTP codes."""
    return (
        (
            "grab_stale_policy_revision",
            {
                "candidate": candidate,
                "node_ids": [node_id],
                "policy_revision": "0" * 64,
                "instance_id": "origin",
            },
            (403,),
        ),
        (
            "grab_empty_policy_revision",
            {
                "candidate": candidate,
                "node_ids": [node_id],
                "policy_revision": "",
                "instance_id": "origin",
            },
            (400,),
        ),
        (
            "grab_missing_policy_revision",
            {
                "candidate": candidate,
                "node_ids": [node_id],
                "policy_revision": None,
                "instance_id": "origin",
            },
            (400,),
        ),
        (
            "grab_missing_node",
            {
                "candidate": candidate,
                "node_ids": ["missing-node"],
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            (404,),
        ),
        (
            "grab_unmatched_other_node",
            {
                "candidate": candidate,
                "node_ids": [other_node_id],
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            (403,),
        ),
        (
            "grab_multi_node_rejected",
            {
                "candidate": candidate,
                "node_ids": [node_id, other_node_id],
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            (403,),
        ),
    )


def auth_rejected_specs(
    item_id: str, node_id: str
) -> tuple[tuple[str, str, dict[str, Any] | None, str], ...]:
    """Return unauthenticated/bad-token rejection specs for reader acquisition endpoints."""
    return (
        (
            "POST",
            f"/api/v1/library/{item_id}/interactive-search",
            {"node_id": node_id, "user_invoked": True},
            "/api/v1/library/{id}/interactive-search",
        ),
        (
            "POST",
            f"/api/v1/library/{item_id}/grab",
            {"node_ids": [node_id]},
            "/api/v1/library/{id}/grab",
        ),
        (
            "GET",
            f"/api/v1/library/{item_id}/provenance",
            None,
            "/api/v1/library/{id}/provenance",
        ),
        (
            "GET",
            f"/api/v1/library/{item_id}/nodes",
            None,
            "/api/v1/library/{id}/nodes",
        ),
        (
            "GET",
            "/api/v1/transfers",
            None,
            "/api/v1/transfers",
        ),
    )


def run_auth_rejected_pass(
    *,
    port: int,
    item_id: str,
    node_id: str,
    bad_token: str,
    secrets_and_paths: list[str],
    reject_fn: Any = vmi.assert_auth_rejected,
) -> None:
    """Run all rejected-credential checks in an isolated pass before verified admin actions."""
    for method, path, payload, route_template in auth_rejected_specs(item_id, node_id):
        reject_fn(
            port,
            method,
            path,
            bad_token,
            secrets_and_paths,
            payload=payload,
            route_template=route_template,
        )


def _api_bearer_case(
    *,
    label: str,
    case_name: str,
    port: int,
    method: str,
    path: str,
    auth_token: str,
    secrets_and_paths: list[str],
    payload: dict[str, Any] | None = None,
    expected: tuple[int, ...] = (200,),
    route_template: str | None = None,
) -> tuple[dict[str, Any], bytes]:
    """Execute an API call and tag any failure with the static case name without leaking secrets."""
    try:
        return vmi.api_bearer(
            port,
            method,
            path,
            auth_token,
            secrets_and_paths,
            payload=payload,
            expected=expected,
            route_template=route_template,
        )
    except AssertionError as exc:
        safe_msg = str(exc)
        for secret in secrets_and_paths:
            if secret:
                safe_msg = safe_msg.replace(secret, "[REDACTED]")
        print(f"FAIL {label}:{case_name}", flush=True)
        raise AssertionError(f"{label}:{case_name}: {safe_msg}") from exc


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    """Parse CLI options for manual or scheduled reader acquisition verification."""
    parser = argparse.ArgumentParser(
        description="Verify Monarr P11-12 native reader acquisition (manual or scheduled)."
    )
    parser.add_argument(
        "--binary",
        required=True,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--scheduled",
        action="store_true",
        help="Verify scheduled reader automation instead of manual interactive-search/grab.",
    )
    parser.add_argument(
        "--kind",
        choices=("book", "comic", "manga"),
        default=None,
        help="Run only the selected reader kind (for parallel runs).",
    )
    return parser.parse_args(argv)


def select_reader_cases(kind: str | None) -> tuple[dict[str, Any], ...]:
    """Return all reader cases or filter to a single requested kind."""
    if kind is None:
        return READER_CASES
    return tuple(case for case in READER_CASES if case["kind"] == kind)


def enable_reader_automation_config(
    cfg_path: Path,
    *,
    kind: str,
    item_id: str,
    download_category: str,
    search_interval_secs: int = 60,
) -> None:
    """Append an enabled [media.reader_automation.<kind>] section for a canary item."""
    text = cfg_path.read_text(encoding="utf-8")
    text += (
        f"\n[media.reader_automation.{kind}]\n"
        f"enabled = true\n"
        f"dry_run = false\n"
        f"canary_item_ids = [{json.dumps(item_id)}]\n"
        f"download_category = {json.dumps(download_category)}\n"
        f"search_interval_secs = {search_interval_secs}\n"
    )
    cfg_path.write_text(text, encoding="utf-8")
    os.chmod(cfg_path, 0o600)


def write_reader_acquisition_config(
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
    fixture_port: int,
    auth_token: str,
    book_catalog: bool,
    illustrated_catalog: bool,
) -> None:
    """Write an isolated reader-only Monarr config with loopback Torznab + qBittorrent."""
    vri.write_reader_import_config(
        cfg_path,
        data_dir=data_dir,
        db_path=db_path,
        dl_root=dl_root,
        book_root=book_root,
        tv_root=tv_root,
        movie_root=movie_root,
        music_root=music_root,
        staging_dir=staging_dir,
        port=port,
        auth_token=auth_token,
        media_tv=False,
        book_catalog=book_catalog,
        illustrated_catalog=illustrated_catalog,
    )
    text = cfg_path.read_text(encoding="utf-8")
    text = text.replace("indexers = false\n", "indexers = true\n", 1)
    text = text.replace("bt_external = false\n", "bt_external = true\n", 1)
    text = text.replace(
        "auto_import_on_complete = false\n",
        "auto_import_on_complete = true\n",
        1,
    )
    text += (
        f"\n[clients]\n"
        f'default_backend = "qbittorrent"\n'
        f"sync_interval_secs = 1\n"
        f"enable_delta_sync = true\n"
        f"\n[clients.qbittorrent]\n"
        f'id = "origin"\n'
        f'url = "http://{vb.HOST}:{fixture_port}"\n'
        f'username = ""\n'
        f'password = ""\n'
        f"read_only = false\n"
        f"tuner_enabled = false\n"
        f"\n[[indexers]]\n"
        f'id = "fixture"\n'
        f'name = "Loopback Reader Torznab"\n'
        f'kind = "torznab"\n'
        f'url = "http://{vb.HOST}:{fixture_port}/api"\n'
        f"ignore_env_proxy = true\n"
    )
    cfg_path.write_text(text, encoding="utf-8")
    os.chmod(cfg_path, 0o600)


def assert_sqlite_reader_acquisition_state(
    db_path: Path,
    *,
    item_id: str,
    node_id: str,
    other_node_id: str,
    info_hash: str,
    job_id: str,
    release_title: str,
    expected_media_file_id: str,
    expected_dest_path: Path,
    expected_explicit_owner: int = 1,
    label: str,
) -> None:
    """Verify exact single-occurrence SQLite persistence while daemon is stopped."""
    assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)], (
        f"{label}: SQLite quick_check failed"
    )

    mf_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT id, path, catalog_item_id, lower(coalesce(source_info_hash, '')), superseded "
        "FROM media_files WHERE catalog_item_id=? ORDER BY id",
        (item_id,),
    )
    assert len(mf_rows) == 1, f"{label}: expected 1 media_files row, got {len(mf_rows)}"
    mf_id, mf_path, cid, src_hash, sup = mf_rows[0]
    assert mf_id == expected_media_file_id, f"{label}: media_file_id mismatch"
    assert Path(mf_path).resolve() == expected_dest_path.resolve(), (
        f"{label}: media_files path mismatch"
    )
    assert cid == item_id and src_hash == info_hash and sup == 0, (
        f"{label}: media_files metadata mismatch"
    )

    detail_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT media_file_id, node_ids_json FROM media_file_details WHERE media_file_id=?",
        (mf_id,),
    )
    assert detail_rows == [(mf_id, f'["{node_id}"]')], (
        f"{label}: unexpected media_file_details: {detail_rows}"
    )

    node_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT id, status FROM catalog_nodes WHERE catalog_item_id=? ORDER BY index_number",
        (item_id,),
    )
    assert node_rows == [(node_id, "available"), (other_node_id, "wanted")], (
        f"{label}: unexpected catalog_nodes: {node_rows}"
    )

    attempt_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT job_id, driver, instance_id, lower(info_hash), explicit_owner, accepted_at, ended_at "
        "FROM torrent_attempts WHERE lower(info_hash)=?",
        (info_hash,),
    )
    assert len(attempt_rows) == 1, f"{label}: expected 1 torrent_attempts row"
    db_job_id, drv, inst, db_hash, exp_owner, acc_at, end_at = attempt_rows[0]
    assert (
        db_job_id == job_id
        and drv == "qbittorrent"
        and inst == "origin"
        and db_hash == info_hash
        and exp_owner == expected_explicit_owner
        and acc_at is not None
        and end_at is None
    ), f"{label}: torrent_attempts mismatch"

    binding_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT state, attempt_id FROM transfer_bindings "
        "WHERE id=? AND lower(info_hash)=? AND indexer_id='fixture' "
        "AND catalog_item_id=? AND release_title=?",
        (job_id, info_hash, item_id, release_title),
    )
    assert binding_rows == [("seeding", job_id)], (
        f"{label}: transfer_bindings mismatch: {binding_rows}"
    )

    grab_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT outcome FROM grab_history "
        "WHERE lower(info_hash)=? AND catalog_item_id=? AND release_title=? AND indexer_id='fixture'",
        (info_hash, item_id, release_title),
    )
    assert grab_rows == [("snatched",)], f"{label}: grab_history mismatch: {grab_rows}"


def validate_reader_provenance_payload(
    prov: dict[str, Any],
    *,
    item_id: str,
    node_id: str,
    other_node_id: str,
    info_hash: str,
    kind: str | None = None,
    job_id: str | None = None,
    release_title: str | None = None,
    expected_size_bytes: int | None = None,
    expected_file_id: str | None = None,
    expected_dest_path: Path | None = None,
    label: str,
) -> tuple[str, Path]:
    """Validate native provenance payload for occurrence identity, source linkage, and single file."""
    item = prov.get("item") or {}
    if item:
        assert item.get("id") == item_id, f"{label}: provenance item.id mismatch: {item.get('id')!r}"
        if kind is not None:
            assert item.get("kind") == kind, (
                f"{label}: provenance item.kind mismatch: {item.get('kind')!r}"
            )

    cov = prov.get("coverage") or {}
    files = prov.get("files") or []
    assert cov.get("covered") == [node_id], f"{label}: unexpected covered: {cov}"
    assert cov.get("missing") == [other_node_id], f"{label}: unexpected missing: {cov}"
    assert len(files) == 1, f"{label}: expected 1 provenance file, got {len(files)}"

    nodes = prov.get("nodes") or []
    assert all(n.get("catalog_item_id") == item_id for n in nodes), (
        f"{label}: provenance nodes catalog_item_id mismatch: {nodes}"
    )
    node_statuses = {n.get("id"): n.get("status") for n in nodes}
    assert node_statuses == {node_id: "available", other_node_id: "wanted"}, (
        f"{label}: unexpected provenance node statuses: {node_statuses}"
    )

    file_entry = files[0]
    assert (file_entry.get("source_info_hash") or "").lower() == info_hash, (
        f"{label}: source_info_hash mismatch"
    )
    if expected_size_bytes is not None:
        assert file_entry.get("size_bytes") == expected_size_bytes, (
            f"{label}: provenance size_bytes mismatch: {file_entry.get('size_bytes')!r}"
        )
    mf_id = file_entry["media_file_id"]
    dest_path = Path(file_entry["path"])
    if expected_file_id is not None:
        assert mf_id == expected_file_id, f"{label}: media_file_id changed across restart"
    if expected_dest_path is not None:
        assert dest_path.resolve() == expected_dest_path.resolve(), (
            f"{label}: dest_path changed across restart"
        )

    transfers = prov.get("transfers") or []
    assert len(transfers) == 1, f"{label}: expected 1 provenance transfer, got {len(transfers)}"
    binding = transfers[0].get("binding") or {}
    assert (binding.get("info_hash") or "").lower() == info_hash, (
        f"{label}: provenance transfer binding info_hash mismatch"
    )
    assert binding.get("catalog_item_id") == item_id, (
        f"{label}: provenance transfer binding catalog_item_id mismatch"
    )
    assert binding.get("node_ids") == [node_id], (
        f"{label}: provenance transfer binding node_ids mismatch: {binding.get('node_ids')}"
    )
    assert binding.get("indexer_id") == "fixture", (
        f"{label}: provenance transfer binding indexer_id mismatch"
    )
    if job_id is not None:
        assert binding.get("id") == job_id, f"{label}: provenance transfer binding id mismatch"
    if release_title is not None:
        assert binding.get("release_title") == release_title, (
            f"{label}: provenance transfer binding release_title mismatch"
        )

    grabs = prov.get("grab_history") or []
    assert len(grabs) == 1, f"{label}: expected 1 provenance grab_history row, got {len(grabs)}"
    grab_entry = grabs[0]
    assert (grab_entry.get("info_hash") or "").lower() == info_hash, (
        f"{label}: provenance grab_history info_hash mismatch"
    )
    assert grab_entry.get("catalog_item_id") == item_id, (
        f"{label}: provenance grab_history catalog_item_id mismatch"
    )
    assert grab_entry.get("node_id") == node_id, (
        f"{label}: provenance grab_history node_id mismatch"
    )
    assert grab_entry.get("indexer_id") == "fixture", (
        f"{label}: provenance grab_history indexer_id mismatch"
    )
    assert grab_entry.get("outcome") == "snatched", (
        f"{label}: provenance grab_history outcome mismatch"
    )
    if release_title is not None:
        assert grab_entry.get("release_title") == release_title, (
            f"{label}: provenance grab_history release_title mismatch"
        )

    return mf_id, dest_path


def assert_reader_provenance_and_files(
    *,
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    item_id: str,
    node_id: str,
    other_node_id: str,
    expected_root: Path,
    item_title: str,
    seed_path: Path,
    seed_bytes: bytes,
    seed_sha: str,
    info_hash: str,
    kind: str | None = None,
    job_id: str | None = None,
    release_title: str | None = None,
    expected_file_id: str | None = None,
    expected_dest_path: Path | None = None,
    label: str,
) -> tuple[str, Path]:
    """Verify API provenance, published byte/digest match, and untouched seed."""
    prov, _ = vmi.api_bearer(
        port,
        "GET",
        f"/api/v1/library/{item_id}/provenance",
        auth_token,
        secrets_and_paths,
        route_template="/api/v1/library/{id}/provenance",
    )
    mf_id, dest_path = validate_reader_provenance_payload(
        prov,
        item_id=item_id,
        node_id=node_id,
        other_node_id=other_node_id,
        info_hash=info_hash,
        kind=kind,
        job_id=job_id,
        release_title=release_title,
        expected_size_bytes=len(seed_bytes),
        expected_file_id=expected_file_id,
        expected_dest_path=expected_dest_path,
        label=label,
    )

    assert dest_path.is_file(), f"{label}: destination file missing"
    assert dest_path.resolve().is_relative_to(expected_root.resolve()), (
        f"{label}: destination outside expected root"
    )
    assert vb.sha256_file(dest_path) == seed_sha and dest_path.read_bytes() == seed_bytes, (
        f"{label}: published bytes differ from seed"
    )
    assert seed_path.is_file() and vb.sha256_file(seed_path) == seed_sha, (
        f"{label}: original seed modified or removed"
    )

    root_files = vri.list_files_under(expected_root)
    assert len(root_files) == 1 and root_files[0].resolve() == dest_path.resolve(), (
        f"{label}: unexpected files under root: {len(root_files)}"
    )
    lib_files = vri.list_files_under(expected_root / item_title)
    assert len(lib_files) == 1 and lib_files[0].resolve() == dest_path.resolve(), (
        f"{label}: unexpected library files: {len(lib_files)}"
    )
    return mf_id, dest_path


def verify_reader_acquisition_case(
    binary: str, case: dict[str, Any], *, scheduled: bool = False
) -> None:
    """Run one parametric offline acquisition + import + restart trial."""
    label = case["label"]
    active_children: list[Any] = []
    root: Path | None = None
    fixture: vta.LoopbackQbitTorznabFixture | None = None
    try:
        root = Path(tempfile.mkdtemp(prefix=f"monarr-reader-acq-{label}-")).resolve()
        os.chmod(root, 0o700)

        home_dir = root / "home"
        tmp_dir = root / "tmp"
        cwd_dir = root / "cwd"
        data_dir = root / "data"
        dl_root = root / "downloads"
        media_root = root / "media"
        book_root = media_root / "books"
        tv_root = media_root / "tv"
        movie_root = media_root / "movies"
        music_root = media_root / "music"
        staging_dir = root / "staging"
        for folder in (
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
        ):
            folder.mkdir(parents=True, exist_ok=True)
            os.chmod(folder, 0o700)

        db_path = data_dir / "monarr.db"
        cfg_path = root / "monarr.toml"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        bad_token = secrets.token_hex(32)
        env = vb.private_env(tmp_dir, home_dir)

        private_secrets_and_paths = [
            auth_token,
            bad_token,
            str(db_path),
            str(data_dir),
            str(home_dir),
            str(tmp_dir),
            str(cwd_dir),
            str(staging_dir),
            str(cfg_path),
        ]
        auth_secrets_and_paths = private_secrets_and_paths + [str(root)]

        release_title = case["release_title"]
        filename = case["filename"]
        seed_path = dl_root / release_title / filename
        seed_path.parent.mkdir(parents=True, exist_ok=True)
        case["builder"](seed_path)
        seed_bytes = seed_path.read_bytes()
        seed_sha = vb.sha256_file(seed_path)
        torrent_bytes, info_hash = vta.build_pack_torrent(
            release_title, [(filename, seed_bytes)]
        )

        fixture = vta.LoopbackQbitTorznabFixture(
            pack_title=release_title,
            torrent_bytes=torrent_bytes,
            info_hash=info_hash,
            save_path=dl_root,
            file_entries=[(filename, len(seed_bytes))],
        )
        fixture.start()

        write_reader_acquisition_config(
            cfg_path,
            data_dir=data_dir,
            db_path=db_path,
            dl_root=dl_root,
            book_root=book_root,
            tv_root=tv_root,
            movie_root=movie_root,
            music_root=music_root,
            staging_dir=staging_dir,
            port=port,
            fixture_port=fixture.port,
            auth_token=auth_token,
            book_catalog=case["book_catalog"],
            illustrated_catalog=case["illustrated_catalog"],
        )

        proc = vb.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)

        # 1. Create catalog item and two monitored occurrence nodes via public HTTP.
        expected_root = book_root / case["subdir"] if case["subdir"] else book_root
        item, _ = vmi.api_bearer(
            port,
            "POST",
            "/api/v1/library",
            auth_token,
            private_secrets_and_paths,
            payload={"kind": case["kind"], "title": case["title"], "monitored": True},
            expected=(201,),
            route_template="/api/v1/library",
        )
        item_id = item["id"]
        assert isinstance(item_id, str) and item_id.strip(), (
            f"{label}: created item missing valid id"
        )
        assert Path(item["root_path"]).resolve() == expected_root.resolve(), (
            f"{label}: unexpected item root_path"
        )

        node_primary, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{item_id}/nodes",
            auth_token,
            private_secrets_and_paths,
            payload={
                "node_kind": case["node_kind"],
                "title": case["node_title"],
                "monitored": True,
                "index_number": 1,
                "status": "wanted",
            },
            expected=(201,),
            route_template="/api/v1/library/{id}/nodes",
        )
        node_other, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{item_id}/nodes",
            auth_token,
            private_secrets_and_paths,
            payload={
                "node_kind": case["node_kind"],
                "title": case["other_node_title"],
                "monitored": True,
                "index_number": 2,
                "status": "wanted",
            },
            expected=(201,),
            route_template="/api/v1/library/{id}/nodes",
        )
        node_id = node_primary["id"]
        other_node_id = node_other["id"]
        assert isinstance(node_id, str) and node_id.strip(), (
            f"{label}: created primary node missing valid id"
        )
        assert isinstance(other_node_id, str) and other_node_id.strip(), (
            f"{label}: created secondary node missing valid id"
        )
        assert node_id != other_node_id, f"{label}: created node IDs must be distinct"
        assert (
            node_primary.get("catalog_item_id") == item_id
            and node_other.get("catalog_item_id") == item_id
        ), f"{label}: created node catalog_item_id mismatch"

        # 2. Rejected-credential pass in its own daemon lifecycle so AuthRateLimiter
        # does not lock out subsequent verified negative/positive admin requests.
        run_auth_rejected_pass(
            port=port,
            item_id=item_id,
            node_id=node_id,
            bad_token=bad_token,
            secrets_and_paths=auth_secrets_and_paths,
        )
        assert fixture.add_calls == 0 and not fixture.owner_tags, (
            f"{label}: rejected-credential pass must not dispatch to client"
        )
        vb.stop_monarr(proc, active_children)
        download_category: str | None = None
        if scheduled:
            download_category = f"monarr-reader-{case['kind']}-{secrets.token_hex(4)}"
            enable_reader_automation_config(
                cfg_path,
                kind=case["kind"],
                item_id=item_id,
                download_category=download_category,
                search_interval_secs=60,
            )
        proc = vb.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)

        job_id: str
        if not scheduled:
            # 2b. Ambiguous/invalid interactive-search rejections with verified admin token.
            for case_name, payload, expected_codes in NEGATIVE_INTERACTIVE_SEARCH_CASES:
                _api_bearer_case(
                    label=label,
                    case_name=case_name,
                    port=port,
                    method="POST",
                    path=f"/api/v1/library/{item_id}/interactive-search",
                    auth_token=auth_token,
                    secrets_and_paths=private_secrets_and_paths,
                    payload=payload,
                    expected=expected_codes,
                    route_template="/api/v1/library/{id}/interactive-search",
                )
            assert fixture.add_calls == 0 and not fixture.owner_tags, (
                f"{label}: invalid interactive-search must not dispatch to client"
            )

            # 3. Preview via interactive-search with explicit node_id -> policy_revision.
            search, _ = vmi.api_bearer(
                port,
                "POST",
                f"/api/v1/library/{item_id}/interactive-search",
                auth_token,
                private_secrets_and_paths,
                payload={"node_id": node_id, "user_invoked": True},
                expected=(200,),
                route_template="/api/v1/library/{id}/interactive-search",
            )
            assert not (search.get("errors") or []), (
                f"{label}: interactive-search errors: {search.get('errors')}"
            )
            matches = [
                r
                for r in (search.get("results") or [])
                if (r.get("candidate") or {}).get("title") == release_title
            ]
            assert len(matches) == 1, f"{label}: expected 1 matching candidate, got {len(matches)}"
            row = matches[0]
            assert row.get("approved") is True, f"{label}: expected approved candidate"
            assert row.get("title_matched") is True, f"{label}: expected title_matched=True"
            assert (row.get("candidate") or {}).get("protocol") == "torrent"
            assert row.get("target_node_ids") == [node_id], (
                f"{label}: unexpected target_node_ids: {row.get('target_node_ids')}"
            )
            policy_revision = row.get("policy_revision") or ""
            assert len(policy_revision) == 64 and all(
                ch in "0123456789abcdef" for ch in policy_revision
            ), f"{label}: invalid policy_revision"

            # 4. Stale, missing, unknown, and conflicting grab selections must not submit.
            for case_name, payload, expected_codes in negative_grab_cases(
                candidate=row["candidate"],
                node_id=node_id,
                other_node_id=other_node_id,
                policy_revision=policy_revision,
            ):
                _api_bearer_case(
                    label=label,
                    case_name=case_name,
                    port=port,
                    method="POST",
                    path=f"/api/v1/library/{item_id}/grab",
                    auth_token=auth_token,
                    secrets_and_paths=private_secrets_and_paths,
                    payload=payload,
                    expected=expected_codes,
                    route_template="/api/v1/library/{id}/grab",
                )
            assert fixture.add_calls == 0 and not fixture.owner_tags, (
                f"{label}: rejected grab must not dispatch to client"
            )
            print(f"PASS {label}_preview_and_negative_guards", flush=True)

            # 5. Approved grab with explicit node_ids + policy_revision -> single client add.
            grab, _ = vmi.api_bearer(
                port,
                "POST",
                f"/api/v1/library/{item_id}/grab",
                auth_token,
                private_secrets_and_paths,
                payload={
                    "candidate": row["candidate"],
                    "node_ids": [node_id],
                    "policy_revision": policy_revision,
                    "instance_id": "origin",
                },
                expected=(200,),
                route_template="/api/v1/library/{id}/grab",
            )
            assert (grab.get("info_hash") or "").lower() == info_hash, (
                f"{label}: grab info_hash mismatch"
            )
            attempt = grab.get("attempt") or {}
            assert attempt.get("instance_id") == "origin", f"{label}: grab instance_id mismatch"
            grab_job_id = attempt.get("job_id")
            assert isinstance(grab_job_id, str) and grab_job_id, (
                f"{label}: missing grab attempt job_id"
            )
            job_id = grab_job_id
            assert fixture.add_calls == 1 and fixture.owner_tags == [f"monarr-{job_id}"], (
                f"{label}: expected 1 client add with exact owner tag"
            )

        # 6. Wait for loopback qBittorrent completion and validated reader publication.
        def import_ready() -> dict[str, Any] | None:
            prov_obj, _ = vmi.api_bearer(
                port,
                "GET",
                f"/api/v1/library/{item_id}/provenance",
                auth_token,
                private_secrets_and_paths,
                route_template="/api/v1/library/{id}/provenance",
            )
            cov = prov_obj.get("coverage") or {}
            files = prov_obj.get("files") or []
            if cov.get("covered") == [node_id] and len(files) == 1:
                return prov_obj
            return None

        vb.wait_for(import_ready, timeout=90.0 if scheduled else 30.0)
        if scheduled:
            assert fixture.add_calls == 1 and len(fixture.owner_tags) == 1, (
                f"{label}: expected 1 scheduled client add with owner tag, "
                f"got add_calls={fixture.add_calls} tags={fixture.owner_tags}"
            )
            owner_tag = fixture.owner_tags[0]
            assert owner_tag.startswith("monarr-") and len(owner_tag) > len("monarr-"), (
                f"{label}: unexpected scheduled owner tag: {owner_tag!r}"
            )
            job_id = owner_tag.removeprefix("monarr-")
            tor_row = fixture.torrents.get(info_hash) or {}
            assert tor_row.get("category") == download_category, (
                f"{label}: expected download_category {download_category!r}, "
                f"got {tor_row.get('category')!r}"
            )
        mf_id, dest_path = assert_reader_provenance_and_files(
            port=port,
            auth_token=auth_token,
            secrets_and_paths=private_secrets_and_paths,
            item_id=item_id,
            node_id=node_id,
            other_node_id=other_node_id,
            expected_root=expected_root,
            item_title=case["title"],
            seed_path=seed_path,
            seed_bytes=seed_bytes,
            seed_sha=seed_sha,
            info_hash=info_hash,
            kind=case["kind"],
            job_id=job_id,
            release_title=release_title,
            label=f"{label}:before_restart",
        )
        assert list(staging_dir.iterdir()) == [], f"{label}: unexpected files in staging before restart"
        nodes_after, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{item_id}/nodes",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/nodes",
        )
        node_statuses = {n["id"]: n["status"] for n in nodes_after}
        assert node_statuses == {node_id: "available", other_node_id: "wanted"}, (
            f"{label}: unexpected node statuses: {node_statuses}"
        )
        print(
            f"PASS {label}_{'scheduled' if scheduled else 'grab'}_and_validated_publication",
            flush=True,
        )

        # 7. Stop daemon, inspect DB read-only, restart, and verify retention.
        expected_explicit_owner = 0 if scheduled else 1
        vb.stop_monarr(proc, active_children)
        assert_sqlite_reader_acquisition_state(
            db_path,
            item_id=item_id,
            node_id=node_id,
            other_node_id=other_node_id,
            info_hash=info_hash,
            job_id=job_id,
            release_title=release_title,
            expected_media_file_id=mf_id,
            expected_dest_path=dest_path,
            expected_explicit_owner=expected_explicit_owner,
            label=f"{label}:before_restart",
        )

        proc = vb.boot_monarr(binary, cfg_path, port, env, cwd_dir, active_children)

        def transfer_ready() -> list[dict[str, Any]] | None:
            tr_resp, _ = vmi.api_bearer(
                port,
                "GET",
                "/api/v1/transfers",
                auth_token,
                private_secrets_and_paths,
                route_template="/api/v1/transfers",
            )
            matched = [
                r
                for r in (tr_resp.get("transfers") or [])
                if isinstance(r, dict)
                and r.get("instance_id") == "origin"
                and (r.get("info_hash") or "").lower() == info_hash
            ]
            return matched if len(matched) == 1 else None

        vb.wait_for(transfer_ready, timeout=20.0)
        time.sleep(65.0 if scheduled else 1.5)

        vmi.assert_auth_rejected(
            port,
            "GET",
            f"/api/v1/library/{item_id}/provenance",
            bad_token,
            auth_secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        assert_reader_provenance_and_files(
            port=port,
            auth_token=auth_token,
            secrets_and_paths=private_secrets_and_paths,
            item_id=item_id,
            node_id=node_id,
            other_node_id=other_node_id,
            expected_root=expected_root,
            item_title=case["title"],
            seed_path=seed_path,
            seed_bytes=seed_bytes,
            seed_sha=seed_sha,
            info_hash=info_hash,
            kind=case["kind"],
            job_id=job_id,
            release_title=release_title,
            expected_file_id=mf_id,
            expected_dest_path=dest_path,
            label=f"{label}:after_restart",
        )
        nodes_after_restart, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{item_id}/nodes",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/nodes",
        )
        node_statuses_after_restart = {n["id"]: n["status"] for n in nodes_after_restart}
        assert node_statuses_after_restart == {node_id: "available", other_node_id: "wanted"}, (
            f"{label}: unexpected post-restart node statuses: {node_statuses_after_restart}"
        )
        assert fixture.add_calls == 1, f"{label}: duplicate client add after restart"

        vb.stop_monarr(proc, active_children)
        assert_sqlite_reader_acquisition_state(
            db_path,
            item_id=item_id,
            node_id=node_id,
            other_node_id=other_node_id,
            info_hash=info_hash,
            job_id=job_id,
            release_title=release_title,
            expected_media_file_id=mf_id,
            expected_dest_path=dest_path,
            expected_explicit_owner=expected_explicit_owner,
            label=f"{label}:after_restart",
        )
        assert list(staging_dir.iterdir()) == [], f"{label}: unexpected files in staging"
        print(
            f"PASS {label}_{'scheduled_' if scheduled else ''}post_restart_retained",
            flush=True,
        )
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        if fixture is not None:
            fixture.stop()
        vb.cleanup_tempdir(root)


def verify_reader_acquisition_helpers_regression() -> None:
    """Focused offline regression for parametric reader cases, contract codes, and isolated config."""
    assert [c["kind"] for c in READER_CASES] == ["book", "comic", "manga"]
    search_expectations = {
        name: expected for name, _payload, expected in NEGATIVE_INTERACTIVE_SEARCH_CASES
    }
    assert search_expectations == {
        "interactive_search_ambiguous_node": (403,),
        "interactive_search_missing_node": (404,),
        "interactive_search_empty_node": (403,),
    }
    grab_cases = negative_grab_cases(
        candidate={"title": "Fixture"},
        node_id="node-1",
        other_node_id="node-2",
        policy_revision="a" * 64,
    )
    grab_expectations = {name: expected for name, _payload, expected in grab_cases}
    assert grab_expectations == {
        "grab_stale_policy_revision": (403,),
        "grab_empty_policy_revision": (400,),
        "grab_missing_policy_revision": (400,),
        "grab_missing_node": (404,),
        "grab_unmatched_other_node": (403,),
        "grab_multi_node_rejected": (403,),
    }
    for _name, _payload, expected in NEGATIVE_INTERACTIVE_SEARCH_CASES + grab_cases:
        assert len(expected) == 1

    recorded_auth_rejects: list[tuple[int, str, str, str, dict[str, Any] | None, str | None]] = []

    def _record_reject(
        port: int,
        method: str,
        path: str,
        bad_token: str,
        _secrets: list[str],
        payload: dict[str, Any] | None = None,
        route_template: str | None = None,
    ) -> None:
        recorded_auth_rejects.append((port, method, path, bad_token, payload, route_template))

    run_auth_rejected_pass(
        port=18080,
        item_id="item-1",
        node_id="node-1",
        bad_token="bad-tok",
        secrets_and_paths=["bad-tok"],
        reject_fn=_record_reject,
    )
    assert [r[5] for r in recorded_auth_rejects] == [
        "/api/v1/library/{id}/interactive-search",
        "/api/v1/library/{id}/grab",
        "/api/v1/library/{id}/provenance",
        "/api/v1/library/{id}/nodes",
        "/api/v1/transfers",
    ]
    assert [r[1] for r in recorded_auth_rejects] == ["POST", "POST", "GET", "GET", "GET"]

    default_args = parse_args(["--binary", "/tmp/monarr"])
    assert default_args.scheduled is False and default_args.kind is None
    sched_args = parse_args(["--binary", "/tmp/monarr", "--scheduled", "--kind", "comic"])
    assert sched_args.scheduled is True and sched_args.kind == "comic"
    assert [c["kind"] for c in select_reader_cases(None)] == ["book", "comic", "manga"]
    assert [c["kind"] for c in select_reader_cases("manga")] == ["manga"]

    with tempfile.TemporaryDirectory(prefix="monarr-reader-acq-reg-") as raw_tmp:
        root = Path(raw_tmp).resolve()
        os.chmod(root, 0o700)
        cfg_path = root / "monarr.toml"
        for case in READER_CASES:
            write_reader_acquisition_config(
                cfg_path,
                data_dir=root / "data",
                db_path=root / "data" / "monarr.db",
                dl_root=root / "downloads",
                book_root=root / "books",
                tv_root=root / "tv",
                movie_root=root / "movies",
                music_root=root / "music",
                staging_dir=root / "staging",
                port=18080,
                fixture_port=19090,
                auth_token="test-token",
                book_catalog=case["book_catalog"],
                illustrated_catalog=case["illustrated_catalog"],
            )
            cfg_text = cfg_path.read_text(encoding="utf-8")
            assert "media_tv = false" in cfg_text
            assert "media_movies = false" in cfg_text
            assert "music_catalog = false" in cfg_text
            assert "indexers = true" in cfg_text
            assert "bt_external = true" in cfg_text
            assert "auto_import_on_complete = true" in cfg_text
            assert f"book_catalog = {str(case['book_catalog']).lower()}" in cfg_text
            assert f"illustrated_catalog = {str(case['illustrated_catalog']).lower()}" in cfg_text

            enable_reader_automation_config(
                cfg_path,
                kind=case["kind"],
                item_id=f"item-{case['kind']}",
                download_category=f"cat-{case['kind']}",
                search_interval_secs=60,
            )
            sched_cfg_text = cfg_path.read_text(encoding="utf-8")
            assert f"[media.reader_automation.{case['kind']}]" in sched_cfg_text
            assert "enabled = true" in sched_cfg_text
            assert "dry_run = false" in sched_cfg_text
            assert f'canary_item_ids = ["item-{case["kind"]}"]' in sched_cfg_text
            assert f'download_category = "cat-{case["kind"]}"' in sched_cfg_text
            assert "search_interval_secs = 60" in sched_cfg_text
            assert (cfg_path.stat().st_mode & 0o777) == 0o600

        sample_hash = "ab" * 20
        for case in READER_CASES:
            sample_dest = root / "books" / case["title"] / case["filename"]
            sample_prov = {
                "item": {"id": f"item-{case['kind']}", "kind": case["kind"]},
                "coverage": {"covered": ["node-1"], "missing": ["node-2"]},
                "nodes": [
                    {"id": "node-1", "catalog_item_id": f"item-{case['kind']}", "status": "available"},
                    {"id": "node-2", "catalog_item_id": f"item-{case['kind']}", "status": "wanted"},
                ],
                "files": [
                    {
                        "media_file_id": "mf-1",
                        "path": str(sample_dest),
                        "size_bytes": 128,
                        "source_info_hash": sample_hash.upper(),
                    }
                ],
                "transfers": [
                    {
                        "binding": {
                            "id": "job-1",
                            "info_hash": sample_hash,
                            "catalog_item_id": f"item-{case['kind']}",
                            "node_ids": ["node-1"],
                            "indexer_id": "fixture",
                            "release_title": case["release_title"],
                        }
                    }
                ],
                "grab_history": [
                    {
                        "info_hash": sample_hash,
                        "catalog_item_id": f"item-{case['kind']}",
                        "node_id": "node-1",
                        "indexer_id": "fixture",
                        "release_title": case["release_title"],
                        "outcome": "snatched",
                    }
                ],
            }
            got_id, got_path = validate_reader_provenance_payload(
                sample_prov,
                item_id=f"item-{case['kind']}",
                node_id="node-1",
                other_node_id="node-2",
                info_hash=sample_hash,
                kind=case["kind"],
                job_id="job-1",
                release_title=case["release_title"],
                expected_size_bytes=128,
                expected_file_id="mf-1",
                expected_dest_path=sample_dest,
                label=f"reg-{case['label']}",
            )
            assert got_id == "mf-1" and got_path == sample_dest

            bad_hash_prov = {
                **sample_prov,
                "files": [{**sample_prov["files"][0], "source_info_hash": "cd" * 20}],
            }
            for bad_label, bad_payload in (
                ("mismatched_source_hash", bad_hash_prov),
                ("mismatched_coverage", {**sample_prov, "coverage": {"covered": ["node-2"], "missing": ["node-1"]}}),
                ("duplicate_files", {**sample_prov, "files": sample_prov["files"] * 2}),
            ):
                try:
                    validate_reader_provenance_payload(
                        bad_payload,
                        item_id=f"item-{case['kind']}",
                        node_id="node-1",
                        other_node_id="node-2",
                        info_hash=sample_hash,
                        kind=case["kind"],
                        label=f"reg-{case['label']}-{bad_label}",
                    )
                except AssertionError:
                    pass
                else:
                    raise AssertionError(f"expected provenance validation failure for {bad_label}")


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    os.umask(0o077)
    verify_reader_acquisition_helpers_regression()
    for case in select_reader_cases(args.kind):
        verify_reader_acquisition_case(binary, case, scheduled=args.scheduled)
    mode_label = "scheduled_" if args.scheduled else ""
    print(f"PASS all_{mode_label}reader_acquisition_e2e_checks", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
