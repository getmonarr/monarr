#!/usr/bin/env python3
"""Offline P11-D native audiobook M4B acquisition verification driver.

Stdlib-only local loopback verification (plus PATH ffmpeg/ffprobe for genuine
chaptered M4B generation) for Monarr Audiobook single-occurrence selection
through native POST /api/v1/library/{id}/interactive-search (chapter/node
authority + policy_revision), POST /api/v1/library/{id}/grab, loopback
Torznab + qBittorrent v2 fixture completion, M4B audio proof and import,
conflicting/stale grab rejection with zero client adds, seed preservation,
and durable post-reopen provenance without video services or *arr compat.

Usage:
    python3 scripts/verify_audiobook_acquisition.py --binary /absolute/path/to/monarr [--scheduled]
"""

from __future__ import annotations

import argparse
import contextlib
import io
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
import verify_audiobook_chapters as vac  # noqa: E402
import verify_audiobook_import as vai  # noqa: E402
import verify_music_acquisition as vma  # noqa: E402
import verify_music_catalog as vmc  # noqa: E402
import verify_music_import as vmi  # noqa: E402
import verify_torrent_archive as vta  # noqa: E402

BOOK_MODULE_IDS = ("media_books", "book_catalog", "media-books")
ITEM_TITLE = "Dune M4B"
EDITION_ID = "ed-single"
CHAPTER_ID = "ab-single-1"
UNMONITORED_CHAPTER_ID = "ab-es-1"
SCHEDULED_SEARCH_INTERVAL_SECS = 60
SCHEDULED_IMPORT_TIMEOUT_SECS = 95.0
SCHEDULED_REOPEN_SETTLE_SECS = 65.0
SCHEDULED_DOWNLOAD_CATEGORY = "audiobook-acq"
SCHEDULED_CHAPTER_TITLE = "Full Book English"


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify Monarr native audiobook M4B acquisition (manual or scheduled)."
    )
    parser.add_argument(
        "--binary",
        required=True,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--scheduled",
        action="store_true",
        help="Verify scheduled automatic monitored chapter acquisition instead of manual search/grab.",
    )
    return parser.parse_args(argv)

INTERACTIVE_SEARCH_REJECTION_CASES: tuple[tuple[str, str, int], ...] = (
    ("non_occurrence_edition", EDITION_ID, 403),
    ("unmonitored_chapter", UNMONITORED_CHAPTER_ID, 403),
    ("missing_node", "missing-node", 404),
    ("empty_node_id", "", 403),
)

GRAB_POLICY_REVISION_REJECTION_CASES: tuple[tuple[str, str | None, int], ...] = (
    ("stale_policy_revision", "0" * 64, 403),
    ("empty_policy_revision", "", 400),
    ("missing_policy_revision", None, 400),
)

GRAB_NODE_REJECTION_CASES: tuple[tuple[str, list[str], int], ...] = (
    ("missing_node", ["missing-node"], 404),
    ("non_occurrence_edition", [EDITION_ID], 403),
    ("unmonitored_chapter", [UNMONITORED_CHAPTER_ID], 403),
    ("mixed_monitored_and_unmonitored", [CHAPTER_ID, UNMONITORED_CHAPTER_ID], 403),
)


def post_rejected_case(
    case_name: str,
    port: int,
    path: str,
    auth_token: str,
    secrets_and_paths: list[str],
    *,
    payload: dict[str, Any],
    expected_status: int,
    route_template: str,
) -> None:
    """Send an authenticated POST expected to fail with one exact status code."""
    try:
        vmi.api_bearer(
            port,
            "POST",
            path,
            auth_token,
            secrets_and_paths,
            payload=payload,
            expected=(expected_status,),
            route_template=route_template,
        )
    except AssertionError as exc:
        raise AssertionError(f"case={case_name} {exc}") from None


def build_audiobook_release_title(item_title: str, chapter_title: str) -> str:
    """Build a compatible single-M4B release title matching item, chapter, and M4B tokens."""
    return f"{item_title} - {chapter_title} [AAC M4B]"


def write_audiobook_acquisition_config(
    profile_root: Path,
    *,
    port: int,
    auth_token: str,
    db_path: Path,
    ffmpeg_bin: str,
    ffprobe_bin: str,
    fixture_port: int,
    book_catalog: bool = True,
    acquisition_enabled: bool = True,
    audiobook_automation_enabled: bool | None = None,
    audiobook_automation_dry_run: bool | None = None,
    audiobook_canary_item_ids: list[str] | None = None,
    audiobook_download_category: str | None = None,
    audiobook_search_interval_secs: int | None = None,
) -> tuple[Path, tuple[Path, Path, Path, Path]]:
    """Write an isolated book_catalog-only Monarr config without video services or *arr compat."""
    data_dir = profile_root / "data"
    dl_root = profile_root / "downloads"
    media_root = profile_root / "media"
    book_root = media_root / "books"
    audiobook_root = book_root / "audiobooks"
    tv_root = media_root / "tv"
    movie_root = media_root / "movies"
    music_root = media_root / "music"
    staging_dir = profile_root / "staging"
    for d in (
        data_dir,
        dl_root,
        media_root,
        book_root,
        audiobook_root,
        tv_root,
        movie_root,
        music_root,
        staging_dir,
    ):
        d.mkdir(mode=0o700, exist_ok=True)
        os.chmod(d, 0o700)

    cfg_path = profile_root / "monarr.toml"
    vai.write_audiobook_import_config(
        cfg_path,
        data_dir=data_dir,
        db_path=db_path,
        dl_root=dl_root,
        book_root=book_root,
        tv_root=tv_root,
        movie_root=movie_root,
        music_root=music_root,
        staging_dir=staging_dir,
        ffmpeg_bin=ffmpeg_bin,
        ffprobe_bin=ffprobe_bin,
        port=port,
        auth_token=auth_token,
        media_tv=False,
        book_catalog=book_catalog,
    )
    text = cfg_path.read_text(encoding="utf-8")
    if acquisition_enabled:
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
            f'name = "Loopback Audiobook Torznab"\n'
            f'kind = "torznab"\n'
            f'url = "http://{vb.HOST}:{fixture_port}/api"\n'
            f"ignore_env_proxy = true\n"
        )
    reader_lines: list[str] = []
    if audiobook_automation_enabled is not None:
        reader_lines.append(f"enabled = {str(bool(audiobook_automation_enabled)).lower()}")
    if audiobook_automation_dry_run is not None:
        reader_lines.append(f"dry_run = {str(bool(audiobook_automation_dry_run)).lower()}")
    if audiobook_canary_item_ids is not None:
        reader_lines.append(f"canary_item_ids = {json.dumps(list(audiobook_canary_item_ids))}")
    if audiobook_download_category is not None:
        reader_lines.append(f"download_category = {json.dumps(str(audiobook_download_category))}")
    if audiobook_search_interval_secs is not None:
        reader_lines.append(f"search_interval_secs = {int(audiobook_search_interval_secs)}")
    if reader_lines:
        text += "\n[media.reader_automation.audiobook]\n" + "\n".join(reader_lines) + "\n"
    cfg_path.write_text(text, encoding="utf-8")
    os.chmod(cfg_path, 0o600)
    return cfg_path, (audiobook_root, dl_root, staging_dir, book_root)


def get_book_module(port: int, auth_token: str, secrets_and_paths: list[str]) -> dict[str, Any]:
    """Fetch the single book_catalog module descriptor from /api/v1/modules."""
    payload, _ = vmi.api_bearer(
        port,
        "GET",
        "/api/v1/modules",
        auth_token,
        secrets_and_paths,
        route_template="/api/v1/modules",
    )
    matches = [
        mod for mod in payload.get("modules", []) if mod.get("id") in BOOK_MODULE_IDS
    ]
    assert len(matches) == 1, f"expected 1 book module descriptor, found {len(matches)}"
    return matches[0]


def wait_for_book_running(
    proc: Any,
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    timeout: float = 20.0,
) -> dict[str, Any]:
    """Poll /api/v1/modules until book_catalog is enabled, compiled, and running."""

    def is_running() -> dict[str, Any] | None:
        if proc.poll() is not None:
            raise RuntimeError(f"monarr exited prematurely with status {proc.returncode}")
        desc = get_book_module(port, auth_token, secrets_and_paths)
        assert desc.get("enabled") is True, f"expected book_catalog enabled, got {desc}"
        assert desc.get("compiled") is True, f"expected book_catalog compiled, got {desc}"
        assert desc.get("last_error") is None, f"unexpected book_catalog error: {desc}"
        state = desc.get("state")
        if state == "running":
            return desc
        assert state not in ("disabled", "failed", "error", "stopped"), (
            f"unexpected book_catalog state: {desc}"
        )
        return None

    return vb.wait_for(is_running, timeout=timeout)


def seed_single_m4b_audiobook(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    audiobook_root: Path,
) -> str:
    """Seed one audiobook item with a single monitored M4B chapter and an unmonitored edition."""
    item, _ = vmi.api_bearer(
        port,
        "POST",
        "/api/v1/library",
        auth_token,
        secrets_and_paths,
        payload={"kind": "audiobook", "title": ITEM_TITLE, "monitored": True},
        expected=(201,),
        route_template="/api/v1/library",
    )
    item_id = item["id"]
    assert Path(item["root_path"]).resolve() == audiobook_root.resolve(), (
        "audiobook root_path mismatch"
    )
    nodes = [
        {
            "id": EDITION_ID,
            "node_kind": "edition",
            "index_number": 1,
            "monitored": True,
            "title": ITEM_TITLE,
            "status": "wanted",
            "domain_meta": {
                "language": "en",
                "edition_id": EDITION_ID,
                "manual_tags": ["single-m4b-edition"],
            },
        },
        {
            "id": CHAPTER_ID,
            "node_kind": "chapter",
            "parent_node_id": EDITION_ID,
            "index_number": 1,
            "monitored": True,
            "title": "Full Book",
            "status": "wanted",
            "domain_meta": {
                "language": "en",
                "edition_id": EDITION_ID,
                "manual_tags": ["single-m4b-chapter"],
            },
        },
        {
            "id": "ed-es",
            "node_kind": "edition",
            "index_number": 2,
            "monitored": False,
            "title": "Spanish Translation",
            "status": "wanted",
            "domain_meta": {"language": "es", "edition_id": "ed-es"},
        },
        {
            "id": UNMONITORED_CHAPTER_ID,
            "node_kind": "chapter",
            "parent_node_id": "ed-es",
            "index_number": 1,
            "monitored": False,
            "title": "Parte 1",
            "status": "wanted",
            "domain_meta": {"language": "es", "edition_id": "ed-es"},
        },
    ]
    for node in nodes:
        created, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{item_id}/nodes",
            auth_token,
            secrets_and_paths,
            payload=node,
            expected=(201,),
            route_template="/api/v1/library/{id}/nodes",
        )
        assert created.get("id") == node["id"], "created catalog node id mismatch"
    seeded_nodes, _ = vmi.api_bearer(
        port,
        "GET",
        f"/api/v1/library/{item_id}/nodes",
        auth_token,
        secrets_and_paths,
        expected=(200,),
        route_template="/api/v1/library/{id}/nodes",
    )
    seeded_ids = {n.get("id") for n in seeded_nodes}
    expected_ids = {n["id"] for n in nodes}
    assert seeded_ids == expected_ids, (
        f"seeded node_ids mismatch: expected_count={len(expected_ids)} got_count={len(seeded_ids)}"
    )
    return item_id


def assert_sqlite_audiobook_acquisition_state(
    db_path: Path,
    item_id: str,
    info_hash: str,
    job_id: str,
    release_title: str,
    policy_revision: str | None,
    expected_media_file_id: str,
    expected_dest_path: str,
    label: str,
    *,
    expected_explicit_owner: int = 1,
    require_policy_revision: bool = True,
) -> None:
    """Verify exact single-occurrence audiobook SQLite persistence without duplicates."""
    assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)], (
        f"{label}: SQLite quick_check failed"
    )
    item_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT status FROM catalog_items WHERE id=?",
        (item_id,),
    )
    assert item_rows == [("available",)], f"{label}: catalog_items mismatch: {item_rows}"

    mf_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT id, path, catalog_item_id, lower(coalesce(source_info_hash, '')), superseded "
        "FROM media_files WHERE catalog_item_id=? ORDER BY id",
        (item_id,),
    )
    assert len(mf_rows) == 1, f"{label}: expected 1 media_files row, got {len(mf_rows)}"
    mf_id, mf_path, cid, src_hash, sup = mf_rows[0]
    assert mf_id == expected_media_file_id, f"{label}: media_file_id mismatch"
    assert Path(mf_path).resolve() == Path(expected_dest_path).resolve(), (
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
    assert detail_rows == [(mf_id, f'["{CHAPTER_ID}"]')], (
        f"{label}: unexpected media_file_details: {detail_rows}"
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
    if require_policy_revision:
        assert policy_revision, f"{label}: missing policy_revision"
    elif policy_revision is not None:
        assert len(policy_revision) == 64 and all(
            ch in "0123456789abcdef" for ch in policy_revision
        ), f"{label}: invalid policy_revision: {policy_revision!r}"


@contextlib.contextmanager
def audiobook_acquisition_fixture(
    binary: str,
    ffmpeg_bin: str,
    ffprobe_bin: str,
    *,
    chapter_title: str = "Full Book",
) -> Any:
    """Provision isolated temp profile, seeded single-M4B audiobook, and loopback Torznab/qBit."""
    active_children: list[Any] = []
    root: Path | None = None
    fixture: vta.LoopbackQbitTorznabFixture | None = None
    try:
        root, env, cwd = vmc.make_profile_env("monarr-audiobook-acq-")
        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        bad_token = secrets.token_hex(32)
        work_dir = root / "work"
        work_dir.mkdir(mode=0o700, exist_ok=True)

        # 1. Boot with book_catalog enabled and seed single-occurrence M4B audiobook via HTTP API.
        cfg, (audiobook_root, dl_root, staging_dir, _) = write_audiobook_acquisition_config(
            root,
            port=port,
            auth_token=auth_token,
            db_path=db_path,
            ffmpeg_bin=ffmpeg_bin,
            ffprobe_bin=ffprobe_bin,
            fixture_port=0,
            book_catalog=True,
            acquisition_enabled=False,
        )
        private_secrets_and_paths = [
            auth_token,
            bad_token,
            str(db_path),
            str(root / "data"),
            str(env["HOME"]),
            str(env["TMPDIR"]),
            str(cwd),
            str(staging_dir),
            str(cfg),
        ]
        auth_secrets_and_paths = private_secrets_and_paths + [str(root)]

        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        wait_for_book_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)
        item_id = seed_single_m4b_audiobook(
            port, auth_token, private_secrets_and_paths, audiobook_root
        )
        vb.stop_monarr(proc, active_children)

        # 2. Generate genuine temporary chaptered M4B with native album tag and build torrent.
        release_title = build_audiobook_release_title(ITEM_TITLE, chapter_title)
        tone_samples = [
            s
            for freq in vac.CHAPTER_FREQS_HZ
            for s in vac.generate_pcm_samples(freq, vai.PART_DURATION_SEC)
        ]
        full_wav = work_dir / "full_chapters.wav"
        vac.write_wav(full_wav, tone_samples)

        m4b_filename = "Dune M4B.m4b"
        seed_m4b = dl_root / release_title / m4b_filename
        seed_m4b.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        step_ms = int(vai.PART_DURATION_SEC * 1000)
        vai.build_tagged_chaptered_m4b(
            ffmpeg_bin,
            work_dir,
            full_wav,
            seed_m4b,
            chapters_ms=[
                (0, step_ms, "Chapter 1"),
                (step_ms, 2 * step_ms, "Chapter 2"),
                (2 * step_ms, 3 * step_ms, "Chapter 3"),
            ],
            album_title=ITEM_TITLE,
            label="acq-single-m4b",
        )
        seed_snapshot = vta.snapshot_file(seed_m4b)
        m4b_bytes, sha_m4b, _, _ = seed_snapshot

        torrent_bytes, info_hash = vta.build_pack_torrent(
            release_title, [(m4b_filename, m4b_bytes)]
        )
        fixture = vta.LoopbackQbitTorznabFixture(
            pack_title=release_title,
            torrent_bytes=torrent_bytes,
            info_hash=info_hash,
            save_path=dl_root,
            file_entries=[(m4b_filename, len(m4b_bytes))],
        )
        fixture.start()

        yield {
            "active_children": active_children,
            "root": root,
            "env": env,
            "cwd": cwd,
            "db_path": db_path,
            "port": port,
            "auth_token": auth_token,
            "bad_token": bad_token,
            "audiobook_root": audiobook_root,
            "dl_root": dl_root,
            "staging_dir": staging_dir,
            "private_secrets_and_paths": private_secrets_and_paths,
            "auth_secrets_and_paths": auth_secrets_and_paths,
            "item_id": item_id,
            "release_title": release_title,
            "seed_m4b": seed_m4b,
            "seed_snapshot": seed_snapshot,
            "m4b_bytes": m4b_bytes,
            "sha_m4b": sha_m4b,
            "info_hash": info_hash,
            "fixture": fixture,
        }
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        if fixture is not None:
            fixture.stop()
        vb.cleanup_tempdir(root)


def wait_for_audiobook_import_ready(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    item_id: str,
    *,
    timeout: float = 30.0,
) -> dict[str, Any]:
    """Wait until CHAPTER_ID is imported into provenance with 1 file."""

    def import_ready() -> dict[str, Any] | None:
        prov_obj, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{item_id}/provenance",
            auth_token,
            secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        cov = prov_obj.get("coverage") or {}
        files = prov_obj.get("files") or []
        if cov.get("complete") is True and cov.get("covered") == [CHAPTER_ID] and len(files) == 1:
            return prov_obj
        return None

    return vb.wait_for(import_ready, timeout=timeout)


def wait_for_audiobook_transfer_ready(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    info_hash: str,
    *,
    timeout: float = 20.0,
) -> list[dict[str, Any]]:
    """Wait until the grabbed transfer is visible in /api/v1/transfers."""

    def transfer_ready() -> list[dict[str, Any]] | None:
        tr_resp, _ = vmi.api_bearer(
            port,
            "GET",
            "/api/v1/transfers",
            auth_token,
            secrets_and_paths,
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

    return vb.wait_for(transfer_ready, timeout=timeout)


def assert_imported_audiobook_state(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    item_id: str,
    prov: dict[str, Any],
    info_hash: str,
    audiobook_root: Path,
    seed_m4b: Path,
    seed_snapshot: Any,
    m4b_bytes: bytes,
    sha_m4b: str,
    label: str,
    *,
    check_nodes: bool = True,
) -> tuple[str, Path]:
    """Verify exact single-M4B import, provenance, seed preservation, and chapter node statuses."""
    mf_id = prov["files"][0]["media_file_id"]
    dest_path = Path(prov["files"][0]["path"]).resolve()
    assert (prov["files"][0].get("source_info_hash") or "").lower() == info_hash

    vai.assert_provenance_complete(
        port,
        auth_token,
        secrets_and_paths,
        item_id,
        [CHAPTER_ID],
        {mf_id: dest_path},
        label,
    )
    imported_files = vma.list_files_under(audiobook_root)
    assert len(imported_files) == 1 and imported_files[0].resolve() == dest_path
    assert vb.sha256_file(dest_path) == sha_m4b and dest_path.read_bytes() == m4b_bytes
    assert vta.snapshot_file(seed_m4b) == seed_snapshot, f"{label}: seed M4B must remain untouched"

    if check_nodes:
        nodes_after, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{item_id}/nodes",
            auth_token,
            secrets_and_paths,
            route_template="/api/v1/library/{id}/nodes",
        )
        by_id = {n["id"]: n for n in nodes_after}
        assert by_id[CHAPTER_ID]["status"] == "available"
        assert by_id[UNMONITORED_CHAPTER_ID]["status"] == "wanted"
        assert by_id[UNMONITORED_CHAPTER_ID]["monitored"] is False

    return mf_id, dest_path


def verify_audiobook_acquisition_e2e(
    binary: str, ffmpeg_bin: str, ffprobe_bin: str
) -> None:
    with audiobook_acquisition_fixture(binary, ffmpeg_bin, ffprobe_bin) as ctx:
        active_children = ctx["active_children"]
        root = ctx["root"]
        env = ctx["env"]
        cwd = ctx["cwd"]
        db_path = ctx["db_path"]
        port = ctx["port"]
        auth_token = ctx["auth_token"]
        bad_token = ctx["bad_token"]
        audiobook_root = ctx["audiobook_root"]
        staging_dir = ctx["staging_dir"]
        private_secrets_and_paths = ctx["private_secrets_and_paths"]
        auth_secrets_and_paths = ctx["auth_secrets_and_paths"]
        item_id = ctx["item_id"]
        release_title = ctx["release_title"]
        seed_m4b = ctx["seed_m4b"]
        seed_snapshot = ctx["seed_snapshot"]
        m4b_bytes = ctx["m4b_bytes"]
        sha_m4b = ctx["sha_m4b"]
        info_hash = ctx["info_hash"]
        fixture = ctx["fixture"]

        # 3. Boot daemon with book_catalog, indexers, and bt_external enabled (no video or *arr).
        cfg, _ = write_audiobook_acquisition_config(
            root,
            port=port,
            auth_token=auth_token,
            db_path=db_path,
            ffmpeg_bin=ffmpeg_bin,
            ffprobe_bin=ffprobe_bin,
            fixture_port=fixture.port,
            book_catalog=True,
            acquisition_enabled=True,
        )
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        wait_for_book_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        vmi.assert_auth_rejected(
            port,
            "POST",
            f"/api/v1/library/{item_id}/interactive-search",
            bad_token,
            auth_secrets_and_paths,
            payload={"node_id": CHAPTER_ID, "user_invoked": True},
            route_template="/api/v1/library/{id}/interactive-search",
        )
        vmi.assert_auth_rejected(
            port,
            "POST",
            f"/api/v1/library/{item_id}/grab",
            bad_token,
            auth_secrets_and_paths,
            payload={"node_ids": [CHAPTER_ID]},
            route_template="/api/v1/library/{id}/grab",
        )

        # Invalid, unmonitored, missing, or non-chapter node_ids must be rejected before any client add.
        for case_name, bad_node, expected_status in INTERACTIVE_SEARCH_REJECTION_CASES:
            post_rejected_case(
                case_name,
                port,
                f"/api/v1/library/{item_id}/interactive-search",
                auth_token,
                private_secrets_and_paths,
                payload={"node_id": bad_node, "user_invoked": True},
                expected_status=expected_status,
                route_template="/api/v1/library/{id}/interactive-search",
            )
        assert fixture.add_calls == 0 and not fixture.owner_tags, (
            "invalid search must not dispatch to client"
        )
        print("PASS audiobook_interactive_search_node_authority_enforced", flush=True)

        # 4. Real interactive preview with explicit chapter node_id.
        search, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{item_id}/interactive-search",
            auth_token,
            private_secrets_and_paths,
            payload={"node_id": CHAPTER_ID, "user_invoked": True},
            expected=(200,),
            route_template="/api/v1/library/{id}/interactive-search",
        )
        assert not (search.get("errors") or []), f"interactive-search errors: {search.get('errors')}"
        matches = [
            r
            for r in (search.get("results") or [])
            if (r.get("candidate") or {}).get("title") == release_title
        ]
        assert len(matches) == 1, f"expected 1 matching candidate, got {len(matches)}"
        row = matches[0]
        assert row.get("approved") is True, f"expected approved candidate: {row}"
        assert row.get("title_matched") is True, f"expected title_matched=True: {row}"
        assert (row.get("candidate") or {}).get("protocol") == "torrent"
        assert row.get("target_node_ids") == [CHAPTER_ID], (
            f"unexpected target_node_ids: {row.get('target_node_ids')}"
        )
        policy_revision = row.get("policy_revision") or ""
        assert len(policy_revision) == 64 and all(
            ch in "0123456789abcdef" for ch in policy_revision
        ), f"invalid policy_revision: {policy_revision!r}"

        # Stale/missing policy_revision and conflicting node_ids or candidate must reject with 0 adds.
        for case_name, bad_rev, expected_status in GRAB_POLICY_REVISION_REJECTION_CASES:
            post_rejected_case(
                case_name,
                port,
                f"/api/v1/library/{item_id}/grab",
                auth_token,
                private_secrets_and_paths,
                payload={
                    "candidate": row["candidate"],
                    "node_ids": [CHAPTER_ID],
                    "policy_revision": bad_rev,
                    "instance_id": "origin",
                },
                expected_status=expected_status,
                route_template="/api/v1/library/{id}/grab",
            )
        for case_name, bad_nodes, expected_status in GRAB_NODE_REJECTION_CASES:
            post_rejected_case(
                case_name,
                port,
                f"/api/v1/library/{item_id}/grab",
                auth_token,
                private_secrets_and_paths,
                payload={
                    "candidate": row["candidate"],
                    "node_ids": bad_nodes,
                    "policy_revision": policy_revision,
                    "instance_id": "origin",
                },
                expected_status=expected_status,
                route_template="/api/v1/library/{id}/grab",
            )
        bad_cand = dict(row["candidate"])
        bad_cand["title"] = f"{ITEM_TITLE} [EXE]"
        post_rejected_case(
            "conflicting_candidate_exe",
            port,
            f"/api/v1/library/{item_id}/grab",
            auth_token,
            private_secrets_and_paths,
            payload={
                "candidate": bad_cand,
                "node_ids": [CHAPTER_ID],
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            expected_status=403,
            route_template="/api/v1/library/{id}/grab",
        )
        assert fixture.add_calls == 0 and not fixture.owner_tags, (
            "conflicting or stale grab must not dispatch to client"
        )
        print("PASS audiobook_grab_stale_and_conflicting_rejected_before_add", flush=True)

        # 5. Approved grab with explicit chapter node_id and policy_revision -> exactly one client add.
        grab, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{item_id}/grab",
            auth_token,
            private_secrets_and_paths,
            payload={
                "candidate": row["candidate"],
                "node_ids": [CHAPTER_ID],
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            expected=(200,),
            route_template="/api/v1/library/{id}/grab",
        )
        assert (grab.get("info_hash") or "").lower() == info_hash, "grab info_hash mismatch"
        attempt = grab.get("attempt") or {}
        assert attempt.get("instance_id") == "origin", "grab instance_id mismatch"
        job_id = attempt.get("job_id")
        assert isinstance(job_id, str) and job_id, "missing grab attempt job_id"
        assert fixture.add_calls == 1 and fixture.owner_tags == [f"monarr-{job_id}"], (
            f"unexpected torrents/add state: calls={fixture.add_calls}"
        )

        # 6. Wait for simulator completion, audio proof, and single-M4B import.
        prov = wait_for_audiobook_import_ready(
            port, auth_token, private_secrets_and_paths, item_id, timeout=30.0
        )
        mf_id, dest_path = assert_imported_audiobook_state(
            port,
            auth_token,
            private_secrets_and_paths,
            item_id,
            prov,
            info_hash,
            audiobook_root,
            seed_m4b,
            seed_snapshot,
            m4b_bytes,
            sha_m4b,
            "audiobook-acq:post-import",
        )
        print("PASS audiobook_m4b_grab_and_import_verified", flush=True)

        # 7. Stop, verify SQLite state, reopen daemon, and verify durable provenance + zero extra adds.
        vb.stop_monarr(proc, active_children)
        assert_sqlite_audiobook_acquisition_state(
            db_path,
            item_id,
            info_hash,
            job_id,
            release_title,
            policy_revision,
            mf_id,
            str(dest_path),
            "before_restart",
        )

        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        wait_for_book_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)
        wait_for_audiobook_transfer_ready(
            port, auth_token, private_secrets_and_paths, info_hash, timeout=20.0
        )
        time.sleep(1.0)

        prov_after, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{item_id}/provenance",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        mf_id_after, dest_path_after = assert_imported_audiobook_state(
            port,
            auth_token,
            private_secrets_and_paths,
            item_id,
            prov_after,
            info_hash,
            audiobook_root,
            seed_m4b,
            seed_snapshot,
            m4b_bytes,
            sha_m4b,
            "audiobook-acq:post-restart",
            check_nodes=False,
        )
        assert mf_id_after == mf_id and dest_path_after == dest_path
        assert fixture.add_calls == 1, "no duplicate client add permitted across restart"

        vb.stop_monarr(proc, active_children)
        assert_sqlite_audiobook_acquisition_state(
            db_path,
            item_id,
            info_hash,
            job_id,
            release_title,
            policy_revision,
            mf_id,
            str(dest_path),
            "after_restart",
        )
        assert list(staging_dir.iterdir()) == [], "unexpected files left in staging_dir"
        print("PASS audiobook_m4b_acquisition_post_restart_verified", flush=True)


def verify_audiobook_scheduled_acquisition_e2e(
    binary: str, ffmpeg_bin: str, ffprobe_bin: str
) -> None:
    """Verify scheduled automatic monitored chapter search, unique-category grab, import, and reopen idempotence."""
    with audiobook_acquisition_fixture(
        binary,
        ffmpeg_bin,
        ffprobe_bin,
        chapter_title=SCHEDULED_CHAPTER_TITLE,
    ) as ctx:
        active_children = ctx["active_children"]
        root = ctx["root"]
        env = ctx["env"]
        cwd = ctx["cwd"]
        db_path = ctx["db_path"]
        port = ctx["port"]
        auth_token = ctx["auth_token"]
        audiobook_root = ctx["audiobook_root"]
        staging_dir = ctx["staging_dir"]
        private_secrets_and_paths = ctx["private_secrets_and_paths"]
        auth_secrets_and_paths = ctx["auth_secrets_and_paths"]
        item_id = ctx["item_id"]
        release_title = ctx["release_title"]
        seed_m4b = ctx["seed_m4b"]
        seed_snapshot = ctx["seed_snapshot"]
        m4b_bytes = ctx["m4b_bytes"]
        sha_m4b = ctx["sha_m4b"]
        info_hash = ctx["info_hash"]
        fixture = ctx["fixture"]

        # Boot daemon with [media.reader_automation.audiobook] enabled for the seeded canary item only.
        cfg, _ = write_audiobook_acquisition_config(
            root,
            port=port,
            auth_token=auth_token,
            db_path=db_path,
            ffmpeg_bin=ffmpeg_bin,
            ffprobe_bin=ffprobe_bin,
            fixture_port=fixture.port,
            book_catalog=True,
            acquisition_enabled=True,
            audiobook_automation_enabled=True,
            audiobook_automation_dry_run=False,
            audiobook_canary_item_ids=[item_id],
            audiobook_download_category=SCHEDULED_DOWNLOAD_CATEGORY,
            audiobook_search_interval_secs=SCHEDULED_SEARCH_INTERVAL_SECS,
        )
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        wait_for_book_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        # Wait for the scheduled cycle to search, dispatch once with unique category, and import the M4B.
        prov = wait_for_audiobook_import_ready(
            port,
            auth_token,
            private_secrets_and_paths,
            item_id,
            timeout=SCHEDULED_IMPORT_TIMEOUT_SECS,
        )
        assert fixture.add_calls == 1 and len(fixture.owner_tags) == 1, (
            f"expected exactly 1 scheduled torrents/add, got adds={fixture.add_calls}"
        )
        owner_tag = fixture.owner_tags[0]
        assert owner_tag.startswith("monarr-"), f"unexpected owner tag: {owner_tag!r}"
        job_id = owner_tag[len("monarr-") :]
        assert job_id, "missing job_id from scheduled owner tag"
        torrent_row = fixture.torrents.get(info_hash) or {}
        assert torrent_row.get("name") == release_title, (
            f"expected matching M4B release {release_title!r}, got {torrent_row.get('name')!r}"
        )
        assert torrent_row.get("category") == SCHEDULED_DOWNLOAD_CATEGORY, (
            f"expected {SCHEDULED_DOWNLOAD_CATEGORY!r} download category, got {torrent_row.get('category')!r}"
        )

        mf_id, dest_path = assert_imported_audiobook_state(
            port,
            auth_token,
            private_secrets_and_paths,
            item_id,
            prov,
            info_hash,
            audiobook_root,
            seed_m4b,
            seed_snapshot,
            m4b_bytes,
            sha_m4b,
            "audiobook-acq:scheduled-post-import",
        )
        print("PASS audiobook_scheduled_m4b_search_add_and_import", flush=True)

        vb.stop_monarr(proc, active_children)
        assert_sqlite_audiobook_acquisition_state(
            db_path,
            item_id,
            info_hash,
            job_id,
            release_title,
            None,
            mf_id,
            str(dest_path),
            "scheduled_before_restart",
            expected_explicit_owner=0,
            require_policy_revision=False,
        )

        # Reopen daemon and allow a genuine 60s scheduled cycle (+65s settle); verify no duplicate add/import.
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        wait_for_book_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)
        reopen_running_at = time.monotonic()
        wait_for_audiobook_transfer_ready(
            port, auth_token, private_secrets_and_paths, info_hash, timeout=20.0
        )
        remaining_settle = SCHEDULED_REOPEN_SETTLE_SECS - (time.monotonic() - reopen_running_at)
        if remaining_settle > 0:
            time.sleep(remaining_settle)

        prov_after, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{item_id}/provenance",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        mf_id_after, dest_path_after = assert_imported_audiobook_state(
            port,
            auth_token,
            private_secrets_and_paths,
            item_id,
            prov_after,
            info_hash,
            audiobook_root,
            seed_m4b,
            seed_snapshot,
            m4b_bytes,
            sha_m4b,
            "audiobook-acq:scheduled-post-restart",
            check_nodes=False,
        )
        assert mf_id_after == mf_id and dest_path_after == dest_path
        assert fixture.add_calls == 1, "no duplicate client add permitted across scheduled restart"
        assert (fixture.torrents.get(info_hash) or {}).get("category") == SCHEDULED_DOWNLOAD_CATEGORY

        vb.stop_monarr(proc, active_children)
        assert_sqlite_audiobook_acquisition_state(
            db_path,
            item_id,
            info_hash,
            job_id,
            release_title,
            None,
            mf_id,
            str(dest_path),
            "scheduled_after_restart",
            expected_explicit_owner=0,
            require_policy_revision=False,
        )
        assert list(staging_dir.iterdir()) == [], "unexpected files left in staging_dir"
        print("PASS audiobook_scheduled_m4b_post_restart_verified", flush=True)


def verify_audiobook_acquisition_helpers_regression() -> None:
    """Focused offline regression for audiobook release formatting and config isolation."""
    title = build_audiobook_release_title(ITEM_TITLE, "Full Book")
    assert ITEM_TITLE in title
    assert "Full Book" in title
    assert "M4B" in title
    assert "English" not in title

    scheduled_title = build_audiobook_release_title(ITEM_TITLE, SCHEDULED_CHAPTER_TITLE)
    assert scheduled_title == f"{ITEM_TITLE} - {SCHEDULED_CHAPTER_TITLE} [AAC M4B]"
    assert ITEM_TITLE in scheduled_title
    assert "Full Book" in scheduled_title
    assert "English" in scheduled_title
    assert "M4B" in scheduled_title

    assert parse_args(["--binary", "/tmp/monarr"]).scheduled is False
    assert parse_args(["--binary", "/tmp/monarr", "--scheduled"]).scheduled is True

    with tempfile.TemporaryDirectory(prefix="monarr-audiobook-acq-reg-") as raw_tmp:
        root = Path(raw_tmp).resolve()
        os.chmod(root, 0o700)
        cfg_path, _ = write_audiobook_acquisition_config(
            root,
            port=18080,
            auth_token="test-token",
            db_path=root / "data" / "monarr.db",
            ffmpeg_bin="/usr/bin/ffmpeg",
            ffprobe_bin="/usr/bin/ffprobe",
            fixture_port=19090,
            book_catalog=True,
            acquisition_enabled=True,
        )
        cfg_text = cfg_path.read_text(encoding="utf-8")
        assert "media_tv = false" in cfg_text
        assert "media_movies = false" in cfg_text
        assert "music_catalog = false" in cfg_text
        assert "illustrated_catalog = false" in cfg_text
        assert "book_catalog = true" in cfg_text
        assert "indexers = true" in cfg_text
        assert "bt_external = true" in cfg_text
        assert "auto_import_on_complete = true" in cfg_text
        assert "enable_sonarr_compat" not in cfg_text
        assert "enable_radarr_compat" not in cfg_text
        assert "[media.reader_automation.audiobook]" not in cfg_text

        sched_cfg_path, _ = write_audiobook_acquisition_config(
            root,
            port=18081,
            auth_token="test-token",
            db_path=root / "data" / "monarr.db",
            ffmpeg_bin="/usr/bin/ffmpeg",
            ffprobe_bin="/usr/bin/ffprobe",
            fixture_port=19090,
            book_catalog=True,
            acquisition_enabled=True,
            audiobook_automation_enabled=True,
            audiobook_automation_dry_run=False,
            audiobook_canary_item_ids=["ab-item-1"],
            audiobook_download_category=SCHEDULED_DOWNLOAD_CATEGORY,
            audiobook_search_interval_secs=SCHEDULED_SEARCH_INTERVAL_SECS,
        )
        sched_text = sched_cfg_path.read_text(encoding="utf-8")
        assert "[media.reader_automation.audiobook]" in sched_text
        assert "enabled = true" in sched_text
        assert "dry_run = false" in sched_text
        assert 'canary_item_ids = ["ab-item-1"]' in sched_text
        assert f'download_category = "{SCHEDULED_DOWNLOAD_CATEGORY}"' in sched_text
        assert f"search_interval_secs = {SCHEDULED_SEARCH_INTERVAL_SECS}" in sched_text
        assert "media_tv = false" in sched_text
        assert "media_movies = false" in sched_text

    assert dict((c, s) for c, _, s in INTERACTIVE_SEARCH_REJECTION_CASES) == {
        "non_occurrence_edition": 403,
        "unmonitored_chapter": 403,
        "missing_node": 404,
        "empty_node_id": 403,
    }
    assert dict((c, s) for c, _, s in GRAB_POLICY_REVISION_REJECTION_CASES) == {
        "stale_policy_revision": 403,
        "empty_policy_revision": 400,
        "missing_policy_revision": 400,
    }
    assert dict((c, s) for c, _, s in GRAB_NODE_REJECTION_CASES) == {
        "missing_node": 404,
        "non_occurrence_edition": 403,
        "unmonitored_chapter": 403,
        "mixed_monitored_and_unmonitored": 403,
    }

    from unittest.mock import patch

    sentinel_item_id = "secret-item-id-123"
    sentinel_token = "secret-token-xyz"
    captured_out = io.StringIO()
    captured_err = io.StringIO()
    with patch.object(
        vb,
        "raw_http",
        return_value=(403, b'{"error":"rejected"}', {}),
    ):
        with contextlib.redirect_stdout(captured_out), contextlib.redirect_stderr(captured_err):
            try:
                post_rejected_case(
                    "missing_node",
                    18080,
                    f"/api/v1/library/{sentinel_item_id}/interactive-search",
                    sentinel_token,
                    [sentinel_token, sentinel_item_id],
                    payload={"node_id": "missing-node", "user_invoked": True},
                    expected_status=404,
                    route_template="/api/v1/library/{id}/interactive-search",
                )
            except AssertionError as exc:
                err_msg = str(exc)
                assert "case=missing_node" in err_msg
                assert "status=403" in err_msg
                assert "expected=(404,)" in err_msg
                assert sentinel_item_id not in err_msg
                assert sentinel_token not in err_msg
            else:
                raise AssertionError("expected post_rejected_case to raise on status mismatch")

    stdout_text = captured_out.getvalue()
    stderr_text = captured_err.getvalue()
    assert "FAIL http_status" in stdout_text
    assert "status=403" in stdout_text
    assert "expected=(404,)" in stdout_text
    assert sentinel_item_id not in stdout_text
    assert sentinel_token not in stdout_text
    assert stderr_text == ""
    assert sentinel_item_id not in stderr_text
    assert sentinel_token not in stderr_text


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    ffmpeg_bin = os.path.abspath(vac.resolve_binary("ffmpeg", "ffmpeg"))
    ffprobe_bin = os.path.abspath(vac.resolve_binary("ffprobe", "ffprobe"))
    os.umask(0o077)
    verify_audiobook_acquisition_helpers_regression()
    if args.scheduled:
        verify_audiobook_scheduled_acquisition_e2e(binary, ffmpeg_bin, ffprobe_bin)
        print("PASS all_audiobook_scheduled_acquisition_e2e_checks", flush=True)
    else:
        verify_audiobook_acquisition_e2e(binary, ffmpeg_bin, ffprobe_bin)
        print("PASS all_audiobook_acquisition_e2e_checks", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
