#!/usr/bin/env python3
"""Offline P11-C native 10-part MP3 audiobook pack acquisition verification driver.

FFmpeg generates tagged MP3 files for the test. The loopback daemon runs with
no media helpers on PATH. The test checks selection for Monarr Audiobook 10-part MP3 edition
through native POST /api/v1/library/{id}/interactive-search, wrong-narrator
rejection, POST /api/v1/library/{id}/grab, loopback Torznab + qBittorrent v2
completion, interruption at part 7 via destination conflict with watch_progress
preservation, recovery after conflict removal without duplicate adds/effects/imports,
and sibling isolation.

Usage:
    python3 scripts/verify_audiobook_pack.py --binary /absolute/path/to/monarr
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import secrets
import sqlite3
import sys
import tempfile
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_arr_backup as vb  # noqa: E402
import verify_audiobook_acquisition as vaa  # noqa: E402
import verify_audiobook_chapters as vac  # noqa: E402
import verify_audiobook_import as vai  # noqa: E402
import verify_music_acquisition as vma  # noqa: E402
import verify_music_catalog as vmc  # noqa: E402
import verify_music_import as vmi  # noqa: E402
import verify_torrent_archive as vta  # noqa: E402

ITEM_TITLE = "Quiet Harbor"
QUALITY_PROFILE = "audiobook-mp3"
EDITION_ID = "ed-en"
EDITION_TITLE = "Unabridged"
NARRATOR = "River Reed"
WRONG_NARRATOR = "Morgan Vale"
UNMONITORED_EDITION_ID = "ed-es"
UNMONITORED_CHAPTER_ID = "ab-es-1"
TOTAL_PARTS = 10
BLOCKED_PART_NUM = 7
PART_IDS: tuple[str, ...] = tuple(f"ab-en-{i}" for i in range(1, TOTAL_PARTS + 1))
BLOCKED_PART_ID = PART_IDS[BLOCKED_PART_NUM - 1]
PARTIAL_PART_IDS: tuple[str, ...] = tuple(
    nid for idx, nid in enumerate(PART_IDS, start=1) if idx != BLOCKED_PART_NUM
)
PROGRESS_PROFILE = "default"

# MediaManager::run_shared_event_loop ticks first at ~2s, then every 30s (second tick at ~32s),
# while the first transfer_recovery retry is not due until ~15s after restart. A 30s wait expires
# before the 32s tick; 50s bounds one complete scheduler window plus import completion margin.
FIRST_RECOVERY_TIMEOUT_SECS = 50.0
PART_NUM_BY_ID: dict[str, int] = {nid: idx for idx, nid in enumerate(PART_IDS, start=1)}
ALLOWED_TRANSFER_STATE_LABELS: frozenset[str] = frozenset(
    {
        "ready_to_import",
        "importing",
        "seeding",
        "downloading",
        "queued",
        "paused",
        "stalled",
        "failed",
        "error",
    }
)

VALID_RELEASE = (
    "Quiet.Harbor.Unabridged.Narrated.by.River.Reed.English.Complete.10.Parts.MP3"
)
WRONG_NARRATOR_RELEASE = (
    "Quiet.Harbor.Unabridged.Narrated.by.Morgan.Vale.English.Complete.10.Parts.MP3"
)

INTERACTIVE_SEARCH_REJECTION_CASES: tuple[tuple[str, str, int], ...] = (
    ("unmonitored_edition", UNMONITORED_EDITION_ID, 403),
    ("unmonitored_chapter", UNMONITORED_CHAPTER_ID, 403),
    ("missing_node", "missing-node", 404),
    ("empty_node_id", "", 403),
)

GRAB_NODE_REJECTION_CASES: tuple[tuple[str, list[str], int], ...] = (
    ("missing_node", ["missing-node"], 404),
    ("partial_node_set", list(PART_IDS[:2]), 403),
    ("cross_edition_selection", [PART_IDS[0], UNMONITORED_CHAPTER_ID], 403),
)


def part_filename(part_num: int) -> str:
    """Return deterministic MP3 filename for part_num (1-based)."""
    return f"Part {part_num:02d}.mp3"


def format_first_recovery_timeout_diagnostics(
    prov_obj: dict[str, Any] | None,
    transfers_resp: dict[str, Any] | None,
    valid_hash: str,
) -> str:
    """Format static-only timeout diagnostics (part numbers and allowlisted state label)."""
    if isinstance(prov_obj, dict):
        cov = prov_obj.get("coverage") or {}
        raw_missing = cov.get("missing") or []
        missing_parts: Any = sorted(
            PART_NUM_BY_ID[nid]
            for nid in raw_missing
            if isinstance(nid, str) and nid in PART_NUM_BY_ID
        )
    else:
        missing_parts = "unknown"

    if isinstance(transfers_resp, dict):
        matched_states = [
            str(r.get("state") or "").strip().lower()
            for r in (transfers_resp.get("transfers") or [])
            if isinstance(r, dict)
            and r.get("instance_id") == "origin"
            and (r.get("info_hash") or "").lower() == valid_hash
        ]
        if not matched_states:
            state_label = "absent"
        else:
            raw_state = matched_states[0]
            state_label = raw_state if raw_state in ALLOWED_TRANSFER_STATE_LABELS else "unknown"
    else:
        state_label = "unavailable"

    return f"first_recovery_timeout: missing_parts={missing_parts} transfer_state={state_label}"


def expected_part_dest(audiobook_root: Path, node_id: str, filename: str) -> Path:
    """Compute Monarr's deterministic destination path for an audiobook chapter part."""
    encoded = node_id.encode("utf-8").hex()
    return audiobook_root / ITEM_TITLE / f"part-{encoded}" / filename


def build_narrated_mp3_part(
    ffmpeg_bin: str,
    work_dir: Path,
    wav_path: Path,
    out_path: Path,
    *,
    part_num: int,
    total_parts: int,
    album_title: str,
    language: str,
    narrator: str,
) -> None:
    """Encode a deterministic MP3 part with track, album, language, and explicit narrator."""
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
            "-metadata",
            f"language={language}",
            "-metadata",
            f"narrator={narrator}",
            os.path.abspath(out_path),
        ],
        f"tag-narrated-mp3-{out_path.name}",
    )
    raw_mp3.unlink(missing_ok=True)


def seed_ten_part_audiobook(
    port: int,
    auth_token: str,
    secrets_and_paths: list[str],
    audiobook_root: Path,
) -> str:
    """Seed Quiet Harbor with an Unabridged English 10-part edition and unmonitored sibling."""
    item, _ = vmi.api_bearer(
        port,
        "POST",
        "/api/v1/library",
        auth_token,
        secrets_and_paths,
        payload={
            "kind": "audiobook",
            "title": ITEM_TITLE,
            "quality_profile": QUALITY_PROFILE,
            "monitored": True,
        },
        expected=(201,),
        route_template="/api/v1/library",
    )
    item_id = item["id"]
    assert Path(item["root_path"]).resolve() == audiobook_root.resolve(), (
        "audiobook root_path mismatch"
    )

    nodes: list[dict[str, Any]] = [
        {
            "id": EDITION_ID,
            "node_kind": "edition",
            "index_number": 1,
            "monitored": True,
            "title": EDITION_TITLE,
            "status": "wanted",
            "domain_meta": {
                "language": "en",
                "edition_id": EDITION_ID,
                "narrator": NARRATOR,
                "abridged": False,
            },
        },
        *[
            {
                "id": nid,
                "node_kind": "chapter",
                "parent_node_id": EDITION_ID,
                "index_number": idx,
                "monitored": True,
                "title": f"Part {idx}",
                "status": "wanted",
                "domain_meta": {
                    "language": "en",
                    "edition_id": EDITION_ID,
                },
            }
            for idx, nid in enumerate(PART_IDS, start=1)
        ],
        {
            "id": UNMONITORED_EDITION_ID,
            "node_kind": "edition",
            "index_number": 2,
            "monitored": False,
            "title": "Spanish Translation",
            "status": "wanted",
            "domain_meta": {
                "language": "es",
                "edition_id": UNMONITORED_EDITION_ID,
                "narrator": "Otro Narrador",
                "abridged": False,
            },
        },
        {
            "id": UNMONITORED_CHAPTER_ID,
            "node_kind": "chapter",
            "parent_node_id": UNMONITORED_EDITION_ID,
            "index_number": 1,
            "monitored": False,
            "title": "Parte 1",
            "status": "wanted",
            "domain_meta": {
                "language": "es",
                "edition_id": UNMONITORED_EDITION_ID,
            },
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
    assert {n.get("id") for n in seeded_nodes} == {n["id"] for n in nodes}, (
        "seeded catalog nodes mismatch"
    )
    return item_id


def seed_watch_progress(
    db_path: Path,
    node_to_mf: dict[str, str],
) -> dict[str, tuple[str, float, float, int, str]]:
    """Seed scoped watch_progress rows for the 9 imported parts while daemon is stopped."""
    vb.assert_no_sqlite_sidecars(db_path, context="before_seed_watch_progress")
    expected: dict[str, tuple[str, float, float, int, str]] = {}
    conn = sqlite3.connect(str(db_path))
    try:
        # macOS system SQLite can retain a zero-byte WAL and an SHM file
        # after a clean write. Use an exclusive rollback journal just for
        # this offline fixture edit, then restore the daemon's journal mode.
        restore_wal = False
        if sys.platform == "darwin":
            lock_mode = conn.execute("PRAGMA locking_mode=EXCLUSIVE").fetchone()
            assert lock_mode == ("exclusive",)
            restore_wal = conn.execute("PRAGMA journal_mode").fetchone() == ("wal",)
            if restore_wal:
                journal = conn.execute("PRAGMA journal_mode=DELETE").fetchone()
                assert journal == ("delete",)
        conn.execute("PRAGMA foreign_keys = ON")
        for idx, nid in enumerate(PARTIAL_PART_IDS, start=1):
            mf_id = node_to_mf[nid]
            pos = 10.0 * idx
            dur = 100.0
            completed = 1 if idx <= 4 else 0
            updated_at = f"2026-12-12T00:{idx:02d}:00Z"
            conn.execute(
                "INSERT INTO watch_progress "
                "(media_file_id, profile_name, position_secs, duration_secs, completed, updated_at) "
                "VALUES (?, ?, ?, ?, ?, ?)",
                (mf_id, PROGRESS_PROFILE, pos, dur, completed, updated_at),
            )
            expected[mf_id] = (PROGRESS_PROFILE, pos, dur, completed, updated_at)
        conn.commit()
        if restore_wal:
            journal = conn.execute("PRAGMA journal_mode=WAL").fetchone()
            assert journal == ("wal",)
    finally:
        conn.close()
    vb.assert_no_sqlite_sidecars(db_path, context="after_seed_watch_progress")
    return expected


def assert_watch_progress_state(
    db_path: Path,
    expected_progress: dict[str, tuple[str, float, float, int, str]],
    label: str,
) -> None:
    """Verify all seeded watch_progress rows are preserved without loss or duplication."""
    progress_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT media_file_id, profile_name, position_secs, duration_secs, completed, updated_at "
        "FROM watch_progress ORDER BY media_file_id",
    )
    assert len(progress_rows) == len(expected_progress), (
        f"{label}: expected {len(expected_progress)} watch_progress rows, got {len(progress_rows)}"
    )
    for mf_id, prof, pos, dur, comp, upd in progress_rows:
        assert expected_progress.get(mf_id) == (prof, pos, dur, comp, upd), (
            f"{label}: watch_progress mismatch for {mf_id}"
        )


def assert_sqlite_pack_state(
    db_path: Path,
    item_id: str,
    info_hash: str,
    job_id: str,
    release_title: str,
    expected_status: str,
    expected_node_ids: tuple[str, ...],
    expected_binding_states: tuple[str, ...],
    label: str,
) -> dict[str, str]:
    """Verify SQLite persistence for media_files, details, import_effects, and transfers."""
    expected_count = len(expected_node_ids)
    vb.assert_no_sqlite_sidecars(db_path, context=label)
    assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)], (
        f"{label}: SQLite quick_check failed"
    )
    item_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT status, quality_profile FROM catalog_items WHERE id=?",
        (item_id,),
    )
    assert item_rows == [(expected_status, QUALITY_PROFILE)], (
        f"{label}: catalog_items mismatch: {item_rows}"
    )

    mf_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT id, path, lower(coalesce(source_info_hash, '')), superseded "
        "FROM media_files WHERE catalog_item_id=? ORDER BY id",
        (item_id,),
    )
    assert len(mf_rows) == expected_count, (
        f"{label}: expected {expected_count} active media_files, got {len(mf_rows)}"
    )
    node_to_mf: dict[str, str] = {}
    for mf_id, mf_path, src_hash, sup in mf_rows:
        assert src_hash == info_hash and sup == 0, f"{label}: media_files metadata mismatch"
        assert Path(mf_path).is_file(), f"{label}: missing media file on disk"
        detail_rows = vb.query_sqlite_ro(
            db_path,
            "SELECT media_file_id, node_ids_json FROM media_file_details WHERE media_file_id=?",
            (mf_id,),
        )
        assert len(detail_rows) == 1, f"{label}: expected 1 detail row for {mf_id}"
        parsed_nodes = json.loads(detail_rows[0][1])
        assert len(parsed_nodes) == 1, f"{label}: expected single node mapping"
        node_to_mf[parsed_nodes[0]] = mf_id

    assert len(node_to_mf) == expected_count and sorted(node_to_mf) == sorted(expected_node_ids), (
        f"{label}: mapped nodes mismatch"
    )

    effect_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT media_file_id FROM import_effects WHERE catalog_item_id=?",
        (item_id,),
    )
    assert len(effect_rows) == expected_count, (
        f"{label}: expected {expected_count} import_effects, got {len(effect_rows)}"
    )
    assert {r[0] for r in effect_rows} == set(node_to_mf.values()), (
        f"{label}: import_effects media_file_ids mismatch"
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
        and exp_owner == 1
        and acc_at is not None
        and end_at is None
    ), f"{label}: torrent_attempts mismatch"

    binding_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT state, attempt_id, blocklisted FROM transfer_bindings "
        "WHERE id=? AND lower(info_hash)=? AND indexer_id='fixture' "
        "AND catalog_item_id=? AND release_title=?",
        (job_id, info_hash, item_id, release_title),
    )
    assert len(binding_rows) == 1, f"{label}: expected 1 transfer_bindings row, got {binding_rows}"
    b_state, b_attempt_id, b_blocklisted = binding_rows[0]
    assert (
        b_state in expected_binding_states
        and b_attempt_id == job_id
        and b_blocklisted == 0
    ), f"{label}: transfer_bindings mismatch: {binding_rows}"

    grab_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT outcome FROM grab_history "
        "WHERE lower(info_hash)=? AND catalog_item_id=? AND release_title=? AND indexer_id='fixture'",
        (info_hash, item_id, release_title),
    )
    assert grab_rows == [("snatched",)], f"{label}: grab_history mismatch: {grab_rows}"
    return node_to_mf


def assert_complete_runtime_state(
    port: int,
    auth_token: str,
    private_secrets_and_paths: list[str],
    item_id: str,
    valid_hash: str,
    prov_obj: dict[str, Any],
    audiobook_root: Path,
    staging_dir: Path,
    seed_paths: dict[str, Path],
    part_snapshots: dict[str, tuple[bytes, str, int, int]],
    fixture_valid: vta.LoopbackQbitTorznabFixture,
    fixture_wrong: vta.LoopbackQbitTorznabFixture,
    label: str,
) -> None:
    """Verify complete 10-part provenance, node status, sibling isolation, and zero extra adds."""
    expected_files: dict[str, Path] = {}
    for fentry in prov_obj["files"]:
        mf_id = fentry["media_file_id"]
        fpath = Path(fentry["path"]).resolve()
        assert (fentry.get("source_info_hash") or "").lower() == valid_hash
        expected_files[mf_id] = fpath

    vai.assert_provenance_complete(
        port,
        auth_token,
        private_secrets_and_paths,
        item_id,
        list(PART_IDS),
        expected_files,
        label,
    )

    nodes_after, _ = vmi.api_bearer(
        port,
        "GET",
        f"/api/v1/library/{item_id}/nodes",
        auth_token,
        private_secrets_and_paths,
        route_template="/api/v1/library/{id}/nodes",
    )
    by_id = {n["id"]: n for n in nodes_after}
    for nid in PART_IDS:
        assert by_id[nid]["status"] == "available", f"{label}: expected {nid} available"
        assert vta.snapshot_file(seed_paths[nid]) == part_snapshots[nid], (
            f"{label}: seed file for {nid} mutated"
        )
    assert by_id[UNMONITORED_EDITION_ID]["monitored"] is False
    assert by_id[UNMONITORED_CHAPTER_ID]["monitored"] is False
    assert by_id[UNMONITORED_CHAPTER_ID]["status"] == "wanted"

    imported_disk = vma.list_files_under(audiobook_root)
    assert len(imported_disk) == TOTAL_PARTS, (
        f"{label}: expected {TOTAL_PARTS} files under audiobook_root, got {len(imported_disk)}"
    )
    assert {vb.sha256_file(p) for p in imported_disk} == {
        snap[1] for snap in part_snapshots.values()
    }, f"{label}: imported MP3 SHA-256 set mismatch"
    assert fixture_valid.add_calls == 1, f"{label}: no duplicate client add permitted across restart"
    assert fixture_wrong.add_calls == 0
    assert list(staging_dir.iterdir()) == [], f"{label}: unexpected files left in staging_dir"


def verify_audiobook_pack_e2e(binary: str, ffmpeg_bin: str) -> None:
    active_children: list[Any] = []
    root: Path | None = None
    fixture_valid: vta.LoopbackQbitTorznabFixture | None = None
    fixture_wrong: vta.LoopbackQbitTorznabFixture | None = None
    try:
        root, env, cwd = vmc.make_profile_env("monarr-audiobook-pack-")
        # The fixture generator runs in Python's environment. The daemon
        # and all its children get no external media tools.
        env["PATH"] = str(Path(env["HOME"]) / "no-helpers")
        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        bad_token = secrets.token_hex(32)
        work_dir = root / "work"
        work_dir.mkdir(mode=0o700, exist_ok=True)

        # 1. Boot with book_catalog enabled and seed Quiet Harbor 10-part edition via HTTP API.
        cfg, (audiobook_root, dl_root, staging_dir, _) = vaa.write_audiobook_acquisition_config(
            root,
            port=port,
            auth_token=auth_token,
            db_path=db_path,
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
        vaa.wait_for_book_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)
        item_id = seed_ten_part_audiobook(
            port, auth_token, private_secrets_and_paths, audiobook_root
        )
        vb.stop_monarr(proc, active_children)

        # 2. Generate 10 distinct tagged MP3s (track n/10, album=Quiet Harbor, language=eng, narrator=River Reed).
        valid_dir = dl_root / VALID_RELEASE
        valid_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        part_blobs: list[tuple[str, bytes]] = []
        part_snapshots: dict[str, tuple[bytes, str, int, int]] = {}
        seed_paths: dict[str, Path] = {}
        for idx, nid in enumerate(PART_IDS, start=1):
            wav_path = work_dir / f"tone_{idx:02d}.wav"
            samples = vac.generate_pcm_samples(300.0 + 40.0 * idx, vai.PART_DURATION_SEC)
            vac.write_wav(wav_path, samples)
            fname = part_filename(idx)
            mp3_path = valid_dir / fname
            build_narrated_mp3_part(
                ffmpeg_bin,
                work_dir,
                wav_path,
                mp3_path,
                part_num=idx,
                total_parts=TOTAL_PARTS,
                album_title=ITEM_TITLE,
                language="eng",
                narrator=NARRATOR,
            )
            wav_path.unlink(missing_ok=True)
            snap = vta.snapshot_file(mp3_path)
            part_blobs.append((fname, snap[0]))
            part_snapshots[nid] = snap
            seed_paths[nid] = mp3_path

        assert len({snap[1] for snap in part_snapshots.values()}) == TOTAL_PARTS, (
            "10 MP3 parts must have distinct SHA-256 digests"
        )

        valid_torrent, valid_hash = vta.build_pack_torrent(VALID_RELEASE, part_blobs)
        fixture_valid = vta.LoopbackQbitTorznabFixture(
            pack_title=VALID_RELEASE,
            torrent_bytes=valid_torrent,
            info_hash=valid_hash,
            save_path=dl_root,
            file_entries=[(name, len(data)) for name, data in part_blobs],
        )
        fixture_valid.start()

        wrong_torrent, wrong_hash = vta.build_pack_torrent(WRONG_NARRATOR_RELEASE, part_blobs)
        fixture_wrong = vta.LoopbackQbitTorznabFixture(
            pack_title=WRONG_NARRATOR_RELEASE,
            torrent_bytes=wrong_torrent,
            info_hash=wrong_hash,
            save_path=dl_root,
            file_entries=[(name, len(data)) for name, data in part_blobs],
        )
        fixture_wrong.start()

        # 3. Boot daemon with book_catalog, indexers (valid + wrong narrator), and bt_external.
        cfg, _ = vaa.write_audiobook_acquisition_config(
            root,
            port=port,
            auth_token=auth_token,
            db_path=db_path,
            fixture_port=fixture_valid.port,
            book_catalog=True,
            acquisition_enabled=True,
        )
        cfg_text = cfg.read_text(encoding="utf-8") + (
            f"\n[[indexers]]\n"
            f'id = "fixture-wrong"\n'
            f'name = "Loopback Wrong Narrator Torznab"\n'
            f'kind = "torznab"\n'
            f'url = "http://{vb.HOST}:{fixture_wrong.port}/api"\n'
            f"ignore_env_proxy = true\n"
        )
        cfg.write_text(cfg_text, encoding="utf-8")
        os.chmod(cfg, 0o600)

        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vaa.wait_for_book_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        vmi.assert_auth_rejected(
            port,
            "POST",
            f"/api/v1/library/{item_id}/interactive-search",
            bad_token,
            auth_secrets_and_paths,
            payload={"node_id": EDITION_ID, "user_invoked": True},
            route_template="/api/v1/library/{id}/interactive-search",
        )
        for case_name, bad_node, expected_status in INTERACTIVE_SEARCH_REJECTION_CASES:
            vaa.post_rejected_case(
                case_name,
                port,
                f"/api/v1/library/{item_id}/interactive-search",
                auth_token,
                private_secrets_and_paths,
                payload={"node_id": bad_node, "user_invoked": True},
                expected_status=expected_status,
                route_template="/api/v1/library/{id}/interactive-search",
            )

        # 4. Interactive search on edition: wrong narrator rejected, valid 10-part pack approved.
        search, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{item_id}/interactive-search",
            auth_token,
            private_secrets_and_paths,
            payload={"node_id": EDITION_ID, "user_invoked": True},
            expected=(200,),
            route_template="/api/v1/library/{id}/interactive-search",
        )
        assert not (search.get("errors") or []), f"interactive-search errors: {search.get('errors')}"
        results = search.get("results") or []
        wrong_matches = [
            r for r in results if (r.get("candidate") or {}).get("title") == WRONG_NARRATOR_RELEASE
        ]
        assert len(wrong_matches) == 1, f"expected 1 wrong-narrator candidate, got {len(wrong_matches)}"
        assert wrong_matches[0].get("approved") is False, "wrong narrator candidate must be rejected"
        assert wrong_matches[0].get("title_matched") is False, (
            f"wrong narrator candidate must fail title_matched: {wrong_matches[0]}"
        )

        valid_matches = [
            r for r in results if (r.get("candidate") or {}).get("title") == VALID_RELEASE
        ]
        assert len(valid_matches) == 1, f"expected 1 valid candidate, got {len(valid_matches)}"
        row = valid_matches[0]
        assert row.get("approved") is True, f"expected approved candidate: {row}"
        assert row.get("title_matched") is True, f"expected title_matched=True: {row}"
        assert row.get("target_node_ids") == list(PART_IDS), (
            f"unexpected target_node_ids: {row.get('target_node_ids')}"
        )
        policy_revision = row.get("policy_revision") or ""
        assert len(policy_revision) == 64 and all(
            ch in "0123456789abcdef" for ch in policy_revision
        ), "invalid policy_revision"

        # Reject grabbing wrong-narrator candidate, stale revision, or partial/cross-edition nodes.
        vaa.post_rejected_case(
            "wrong_narrator_grab",
            port,
            f"/api/v1/library/{item_id}/grab",
            auth_token,
            private_secrets_and_paths,
            payload={
                "candidate": wrong_matches[0]["candidate"],
                "node_ids": list(PART_IDS),
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            expected_status=403,
            route_template="/api/v1/library/{id}/grab",
        )
        for case_name, bad_rev, expected_status in vaa.GRAB_POLICY_REVISION_REJECTION_CASES:
            vaa.post_rejected_case(
                case_name,
                port,
                f"/api/v1/library/{item_id}/grab",
                auth_token,
                private_secrets_and_paths,
                payload={
                    "candidate": row["candidate"],
                    "node_ids": list(PART_IDS),
                    "policy_revision": bad_rev,
                    "instance_id": "origin",
                },
                expected_status=expected_status,
                route_template="/api/v1/library/{id}/grab",
            )
        for case_name, bad_nodes, expected_status in GRAB_NODE_REJECTION_CASES:
            vaa.post_rejected_case(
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
        assert fixture_valid.add_calls == 0 and fixture_wrong.add_calls == 0, (
            "rejected grabs must not dispatch to client"
        )
        print("PASS audiobook_pack_wrong_narrator_and_invalid_rejected", flush=True)

        # 5. Block destination 7 with an unrelated file before grabbing valid 10-part pack.
        blocker_path = expected_part_dest(
            audiobook_root, PART_IDS[BLOCKED_PART_NUM - 1], part_filename(BLOCKED_PART_NUM)
        )
        blocker_path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        blocker_path.write_bytes(b"unrelated-destination-7-blocker-intact\n")
        os.chmod(blocker_path, 0o600)
        blocker_snapshot = vta.snapshot_file(blocker_path)

        grab, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{item_id}/grab",
            auth_token,
            private_secrets_and_paths,
            payload={
                "candidate": row["candidate"],
                "node_ids": list(PART_IDS),
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            expected=(200,),
            route_template="/api/v1/library/{id}/grab",
        )
        assert (grab.get("info_hash") or "").lower() == valid_hash, "grab info_hash mismatch"
        job_id = (grab.get("attempt") or {}).get("job_id")
        assert isinstance(job_id, str) and job_id, "missing grab attempt job_id"
        assert fixture_valid.add_calls == 1 and fixture_valid.owner_tags == [f"monarr-{job_id}"]
        assert fixture_wrong.add_calls == 0

        # 6. Wait for 9 imports (1..10 except 7) and confirm part 7 blocker remains completely intact.
        def nine_imported_missing_part7() -> dict[str, Any] | None:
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
            if (
                len(files) == len(PARTIAL_PART_IDS)
                and cov.get("complete") is False
                and sorted(cov.get("covered") or []) == sorted(PARTIAL_PART_IDS)
                and (cov.get("missing") or []) == [BLOCKED_PART_ID]
            ):
                return prov_obj
            return None

        prov_partial = vb.wait_for(nine_imported_missing_part7, timeout=30.0)
        assert len(prov_partial.get("files") or []) == len(PARTIAL_PART_IDS), (
            "expected import to remain interrupted at 9 files (missing part 7)"
        )
        assert (prov_partial.get("coverage") or {}).get("complete") is False
        assert (prov_partial.get("coverage") or {}).get("missing") == [BLOCKED_PART_ID]

        nodes_partial, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{item_id}/nodes",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/nodes",
        )
        partial_by_id = {n["id"]: n for n in nodes_partial}
        for nid in PARTIAL_PART_IDS:
            assert partial_by_id[nid]["status"] == "available", f"expected {nid} available"
        assert partial_by_id[BLOCKED_PART_ID]["status"] != "available", (
            f"blocked {BLOCKED_PART_ID} must not be available"
        )
        assert partial_by_id[UNMONITORED_EDITION_ID]["monitored"] is False
        assert partial_by_id[UNMONITORED_CHAPTER_ID]["monitored"] is False
        assert partial_by_id[UNMONITORED_CHAPTER_ID]["status"] == "wanted"
        assert vta.snapshot_file(blocker_path) == blocker_snapshot, (
            "unrelated blocker file at destination 7 was mutated"
        )
        assert fixture_valid.add_calls == 1 and fixture_wrong.add_calls == 0
        print("PASS audiobook_pack_interrupted_at_part7_and_blocker_intact", flush=True)

        # 7. Stop daemon, verify 9-import SQLite state, seed watch_progress, remove conflict, restart.
        vb.stop_monarr(proc, active_children)
        original_nine_ids = assert_sqlite_pack_state(
            db_path,
            item_id,
            valid_hash,
            job_id,
            VALID_RELEASE,
            "partial",
            PARTIAL_PART_IDS,
            ("ready_to_import",),
            "before_restart_partial",
        )
        expected_progress = seed_watch_progress(db_path, original_nine_ids)
        blocker_path.unlink()

        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vaa.wait_for_book_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        def all_ten_imported() -> dict[str, Any] | None:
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
            if (
                cov.get("complete") is True
                and not (cov.get("missing") or [])
                and sorted(cov.get("covered") or []) == sorted(PART_IDS)
                and len(files) == TOTAL_PARTS
            ):
                return prov_obj
            return None

        def transfer_present() -> list[dict[str, Any]] | None:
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
                and (r.get("info_hash") or "").lower() == valid_hash
                and str(r.get("state") or "").lower() == "seeding"
            ]
            return matched if len(matched) == 1 else None

        try:
            prov_final = vb.wait_for(all_ten_imported, timeout=FIRST_RECOVERY_TIMEOUT_SECS)
        except TimeoutError as exc:
            prov_diag: dict[str, Any] | None = None
            tr_diag: dict[str, Any] | None = None
            try:
                prov_diag, _ = vmi.api_bearer(
                    port,
                    "GET",
                    f"/api/v1/library/{item_id}/provenance",
                    auth_token,
                    private_secrets_and_paths,
                    route_template="/api/v1/library/{id}/provenance",
                )
            except Exception:
                prov_diag = None
            try:
                tr_diag, _ = vmi.api_bearer(
                    port,
                    "GET",
                    "/api/v1/transfers",
                    auth_token,
                    private_secrets_and_paths,
                    route_template="/api/v1/transfers",
                )
            except Exception:
                tr_diag = None
            raise TimeoutError(
                format_first_recovery_timeout_diagnostics(prov_diag, tr_diag, valid_hash)
            ) from exc
        vb.wait_for(transfer_present, timeout=20.0)

        # 8. Verify 10 singles complete, 9 original IDs retained, seeds untouched, no sibling mutations.
        assert_complete_runtime_state(
            port,
            auth_token,
            private_secrets_and_paths,
            item_id,
            valid_hash,
            prov_final,
            audiobook_root,
            staging_dir,
            seed_paths,
            part_snapshots,
            fixture_valid,
            fixture_wrong,
            "audiobook-pack:post-restart-1",
        )

        vb.stop_monarr(proc, active_children)
        final_node_to_mf = assert_sqlite_pack_state(
            db_path,
            item_id,
            valid_hash,
            job_id,
            VALID_RELEASE,
            "available",
            PART_IDS,
            ("seeding",),
            "after_restart_1_complete",
        )
        for nid, orig_mf_id in original_nine_ids.items():
            assert final_node_to_mf.get(nid) == orig_mf_id, (
                f"original media_file_id not retained for {nid}"
            )
        assert_watch_progress_state(db_path, expected_progress, "after_restart_1_complete")
        print("PASS audiobook_pack_resumed_and_completed_10_parts", flush=True)

        # 9. Second restart must be idempotent: still 10 active, same IDs, progress, 1 add, 1 effect/part.
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vaa.wait_for_book_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)
        prov_second = vb.wait_for(all_ten_imported, timeout=30.0)
        vb.wait_for(transfer_present, timeout=20.0)
        assert_complete_runtime_state(
            port,
            auth_token,
            private_secrets_and_paths,
            item_id,
            valid_hash,
            prov_second,
            audiobook_root,
            staging_dir,
            seed_paths,
            part_snapshots,
            fixture_valid,
            fixture_wrong,
            "audiobook-pack:post-restart-2",
        )

        vb.stop_monarr(proc, active_children)
        second_node_to_mf = assert_sqlite_pack_state(
            db_path,
            item_id,
            valid_hash,
            job_id,
            VALID_RELEASE,
            "available",
            PART_IDS,
            ("seeding",),
            "after_restart_2_complete",
        )
        assert second_node_to_mf == final_node_to_mf, (
            "second restart changed media_file_id mappings"
        )
        assert_watch_progress_state(db_path, expected_progress, "after_restart_2_complete")
        print("PASS audiobook_pack_second_restart_idempotent", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        if fixture_valid is not None:
            fixture_valid.stop()
        if fixture_wrong is not None:
            fixture_wrong.stop()
        vb.cleanup_tempdir(root)


def verify_audiobook_pack_helpers_regression() -> None:
    """Focused offline regression for 10-part pack constants, dest path, torrent, and redaction."""
    assert ITEM_TITLE == "Quiet Harbor"
    assert QUALITY_PROFILE == "audiobook-mp3"
    dotted_title = ITEM_TITLE.replace(" ", ".")
    dotted_narrator = NARRATOR.replace(" ", ".")
    dotted_wrong_narrator = WRONG_NARRATOR.replace(" ", ".")
    assert dotted_title in VALID_RELEASE
    assert dotted_narrator in VALID_RELEASE and "10.Parts.MP3" in VALID_RELEASE
    assert (
        dotted_title in WRONG_NARRATOR_RELEASE
        and dotted_wrong_narrator in WRONG_NARRATOR_RELEASE
        and dotted_narrator not in WRONG_NARRATOR_RELEASE
    )
    assert len(PART_IDS) == 10
    assert BLOCKED_PART_ID == "ab-en-7"
    assert PARTIAL_PART_IDS == (
        "ab-en-1",
        "ab-en-2",
        "ab-en-3",
        "ab-en-4",
        "ab-en-5",
        "ab-en-6",
        "ab-en-8",
        "ab-en-9",
        "ab-en-10",
    )

    with tempfile.TemporaryDirectory(prefix="monarr-audiobook-pack-reg-") as raw_tmp:
        tmp_root = Path(raw_tmp).resolve()
        os.chmod(tmp_root, 0o700)
        reg_db = tmp_root / "pack.db"
        reg_item = "item-reg-1"
        reg_job = "job-reg-1"
        reg_hash = "ab" * 20
        conn = sqlite3.connect(str(reg_db))
        try:
            conn.executescript(
                """
                CREATE TABLE catalog_items (
                    id TEXT PRIMARY KEY,
                    status TEXT NOT NULL,
                    quality_profile TEXT NOT NULL
                );
                CREATE TABLE media_files (
                    id TEXT PRIMARY KEY,
                    catalog_item_id TEXT NOT NULL,
                    path TEXT NOT NULL,
                    source_info_hash TEXT,
                    superseded INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE media_file_details (
                    media_file_id TEXT PRIMARY KEY,
                    node_ids_json TEXT NOT NULL
                );
                CREATE TABLE import_effects (
                    media_file_id TEXT PRIMARY KEY,
                    catalog_item_id TEXT NOT NULL
                );
                CREATE TABLE torrent_attempts (
                    job_id TEXT PRIMARY KEY,
                    driver TEXT NOT NULL,
                    instance_id TEXT NOT NULL,
                    info_hash TEXT NOT NULL,
                    explicit_owner INTEGER NOT NULL,
                    accepted_at TEXT,
                    ended_at TEXT
                );
                CREATE TABLE transfer_bindings (
                    id TEXT PRIMARY KEY,
                    info_hash TEXT NOT NULL,
                    indexer_id TEXT,
                    catalog_item_id TEXT NOT NULL,
                    release_title TEXT NOT NULL,
                    state TEXT NOT NULL,
                    attempt_id TEXT NOT NULL,
                    blocklisted INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE grab_history (
                    info_hash TEXT NOT NULL,
                    catalog_item_id TEXT NOT NULL,
                    release_title TEXT NOT NULL,
                    indexer_id TEXT NOT NULL,
                    outcome TEXT NOT NULL
                );
                CREATE TABLE watch_progress (
                    media_file_id TEXT NOT NULL,
                    profile_name TEXT NOT NULL,
                    position_secs REAL NOT NULL,
                    duration_secs REAL NOT NULL,
                    completed INTEGER NOT NULL,
                    updated_at TEXT NOT NULL,
                    PRIMARY KEY (media_file_id, profile_name)
                );
                """
            )
            conn.execute(
                "INSERT INTO catalog_items (id, status, quality_profile) VALUES (?, ?, ?)",
                (reg_item, "partial", QUALITY_PROFILE),
            )
            conn.execute(
                "INSERT INTO torrent_attempts "
                "(job_id, driver, instance_id, info_hash, explicit_owner, accepted_at, ended_at) "
                "VALUES (?, 'qbittorrent', 'origin', ?, 1, '2026-12-12T00:00:00Z', NULL)",
                (reg_job, reg_hash),
            )
            conn.execute(
                "INSERT INTO transfer_bindings "
                "(id, info_hash, indexer_id, catalog_item_id, release_title, state, attempt_id, blocklisted) "
                "VALUES (?, ?, 'fixture', ?, ?, 'ready_to_import', ?, 0)",
                (reg_job, reg_hash, reg_item, VALID_RELEASE, reg_job),
            )
            conn.execute(
                "INSERT INTO grab_history "
                "(info_hash, catalog_item_id, release_title, indexer_id, outcome) "
                "VALUES (?, ?, ?, 'fixture', 'snatched')",
                (reg_hash, reg_item, VALID_RELEASE),
            )
            for idx, nid in enumerate(PARTIAL_PART_IDS, start=1):
                mf_id = f"mf-{nid}"
                fpath = tmp_root / f"part-{idx}.mp3"
                fpath.write_bytes(b"mp3")
                conn.execute(
                    "INSERT INTO media_files (id, catalog_item_id, path, source_info_hash, superseded) "
                    "VALUES (?, ?, ?, ?, 0)",
                    (mf_id, reg_item, str(fpath), reg_hash),
                )
                conn.execute(
                    "INSERT INTO media_file_details (media_file_id, node_ids_json) VALUES (?, ?)",
                    (mf_id, json.dumps([nid])),
                )
                conn.execute(
                    "INSERT INTO import_effects (media_file_id, catalog_item_id) VALUES (?, ?)",
                    (mf_id, reg_item),
                )
            conn.commit()
        finally:
            conn.close()

        reg_nine = assert_sqlite_pack_state(
            reg_db,
            reg_item,
            reg_hash,
            reg_job,
            VALID_RELEASE,
            "partial",
            PARTIAL_PART_IDS,
            ("ready_to_import",),
            "regression_partial_9",
        )
        assert sorted(reg_nine) == sorted(PARTIAL_PART_IDS)
        reg_progress = seed_watch_progress(reg_db, reg_nine)
        assert len(reg_progress) == 9
        assert_watch_progress_state(reg_db, reg_progress, "regression_partial_9")

        conn = sqlite3.connect(str(reg_db))
        try:
            mf7 = f"mf-{BLOCKED_PART_ID}"
            fpath7 = tmp_root / "part-7.mp3"
            fpath7.write_bytes(b"mp3")
            conn.execute(
                "INSERT INTO media_files (id, catalog_item_id, path, source_info_hash, superseded) "
                "VALUES (?, ?, ?, ?, 0)",
                (mf7, reg_item, str(fpath7), reg_hash),
            )
            conn.execute(
                "INSERT INTO media_file_details (media_file_id, node_ids_json) VALUES (?, ?)",
                (mf7, json.dumps([BLOCKED_PART_ID])),
            )
            conn.execute(
                "INSERT INTO import_effects (media_file_id, catalog_item_id) VALUES (?, ?)",
                (mf7, reg_item),
            )
            conn.execute("UPDATE catalog_items SET status = 'available' WHERE id = ?", (reg_item,))
            conn.execute("UPDATE transfer_bindings SET state = 'seeding' WHERE id = ?", (reg_job,))
            conn.commit()
        finally:
            conn.close()

        reg_ten = assert_sqlite_pack_state(
            reg_db,
            reg_item,
            reg_hash,
            reg_job,
            VALID_RELEASE,
            "available",
            PART_IDS,
            ("seeding",),
            "regression_complete_10",
        )
        assert len(reg_ten) == 10
        for nid, orig_mf in reg_nine.items():
            assert reg_ten[nid] == orig_mf
        assert_watch_progress_state(reg_db, reg_progress, "regression_complete_10")

    dest7 = expected_part_dest(Path("/tmp/audiobooks"), "ab-en-7", part_filename(7))
    assert dest7.name == "Part 07.mp3"
    assert dest7.parent.name == f"part-{'ab-en-7'.encode('utf-8').hex()}"
    assert dest7.parent.parent.name == "Quiet Harbor"

    torrent_bytes, info_hash = vta.build_pack_torrent(
        VALID_RELEASE,
        [(part_filename(i), f"part-{i}".encode("ascii")) for i in range(1, 11)],
    )
    assert len(info_hash) == 40 and all(c in "0123456789abcdef" for c in info_hash)
    assert b"Part 07.mp3" in torrent_bytes

    assert dict((c, s) for c, _, s in INTERACTIVE_SEARCH_REJECTION_CASES) == {
        "unmonitored_edition": 403,
        "unmonitored_chapter": 403,
        "missing_node": 404,
        "empty_node_id": 403,
    }
    assert dict((c, s) for c, _, s in vaa.GRAB_POLICY_REVISION_REJECTION_CASES) == {
        "stale_policy_revision": 403,
        "empty_policy_revision": 400,
        "missing_policy_revision": 400,
    }
    assert dict((c, s) for c, _, s in GRAB_NODE_REJECTION_CASES) == {
        "missing_node": 404,
        "partial_node_set": 403,
        "cross_edition_selection": 403,
    }

    from unittest.mock import patch

    sentinel_item_id = "secret-item-id-999"
    sentinel_token = "secret-token-pack"
    captured_out = io.StringIO()
    captured_err = io.StringIO()
    with patch.object(
        vb,
        "raw_http",
        return_value=(403, b'{"error":"rejected"}', {}),
    ):
        with contextlib.redirect_stdout(captured_out), contextlib.redirect_stderr(captured_err):
            try:
                vaa.post_rejected_case(
                    "wrong_narrator_grab",
                    18080,
                    f"/api/v1/library/{sentinel_item_id}/grab",
                    sentinel_token,
                    [sentinel_token, sentinel_item_id],
                    payload={"node_ids": list(PART_IDS)},
                    expected_status=200,
                    route_template="/api/v1/library/{id}/grab",
                )
            except AssertionError as exc:
                err_msg = str(exc)
                assert "case=wrong_narrator_grab" in err_msg
                assert sentinel_item_id not in err_msg
                assert sentinel_token not in err_msg
            else:
                raise AssertionError("expected post_rejected_case to raise on status mismatch")

    stdout_text = captured_out.getvalue()
    stderr_text = captured_err.getvalue()
    assert sentinel_item_id not in stdout_text and sentinel_token not in stdout_text
    assert stderr_text == ""

    assert FIRST_RECOVERY_TIMEOUT_SECS >= 50.0
    diag_hash = "cd" * 20
    diag_blocked = format_first_recovery_timeout_diagnostics(
        {
            "coverage": {"complete": False, "missing": [BLOCKED_PART_ID]},
            "files": [{"path": "/tmp/secret-root/Part 01.mp3"}],
        },
        {
            "transfers": [
                {
                    "instance_id": "origin",
                    "info_hash": diag_hash,
                    "state": "ready_to_import",
                    "save_path": "/tmp/secret-root/downloads",
                }
            ]
        },
        diag_hash,
    )
    assert diag_blocked == "first_recovery_timeout: missing_parts=[7] transfer_state=ready_to_import"
    assert "/tmp/secret-root" not in diag_blocked
    assert diag_hash not in diag_blocked
    assert BLOCKED_PART_ID not in diag_blocked

    diag_adversarial = format_first_recovery_timeout_diagnostics(
        {"coverage": {"missing": ["/tmp/secret-node"]}},
        {
            "transfers": [
                {
                    "instance_id": "origin",
                    "info_hash": diag_hash,
                    "state": "/tmp/secret-state",
                }
            ]
        },
        diag_hash,
    )
    assert diag_adversarial == "first_recovery_timeout: missing_parts=[] transfer_state=unknown"
    assert "/tmp/secret" not in diag_adversarial

    assert (
        format_first_recovery_timeout_diagnostics(None, None, diag_hash)
        == "first_recovery_timeout: missing_parts=unknown transfer_state=unavailable"
    )
    assert (
        format_first_recovery_timeout_diagnostics(
            {"coverage": {"missing": []}}, {"transfers": []}, diag_hash
        )
        == "first_recovery_timeout: missing_parts=[] transfer_state=absent"
    )


def main(argv: list[str] | None = None) -> int:
    args = vb.parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    ffmpeg_bin = os.path.abspath(vac.resolve_binary("ffmpeg", "ffmpeg"))
    os.umask(0o077)
    verify_audiobook_pack_helpers_regression()
    verify_audiobook_pack_e2e(binary, ffmpeg_bin)
    print("PASS all_audiobook_pack_e2e_checks", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
