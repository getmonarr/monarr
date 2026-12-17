#!/usr/bin/env python3
"""Offline P10-D native two-disc music album acquisition verification driver.

Stdlib-only local verification (plus PATH ffmpeg for real FLAC/lossy generation)
for Monarr Music Edition selection through native POST interactive search
(explicit monitored edition node_id), POST /api/v1/library/{id}/grab with exact
leaf node_ids and policy_revision, loopback Torznab + qBittorrent v2 stub
completion, two-disc FLAC import with shared track number and filename,
lossy-to-lossless upgrade policy, wrong-edition isolation, duplicate prevention,
and post-restart persistence.

Usage:
    python3 scripts/verify_album_acquisition.py --binary /absolute/path/to/monarr
"""

import hashlib
import json
import os
import secrets
import sqlite3
import subprocess as sp
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_music_acquisition as vma
import verify_music_catalog as vmc
import verify_music_compat as vmcompat
import verify_music_import as vmi
import verify_torrent_archive as vta

ALBUM_TITLE = "Cobalt Horizon"
EDITION_TITLE = "Deluxe Edition"
TRACK_FILENAME = "01 - Shared Theme.flac"
# MediaManager::run_shared_event_loop ticks first at ~2s, then every 30s (second tick at ~32s);
# allow 55s for normal recovery retry after restart plus FLAC import completion.
FIRST_RECOVERY_TIMEOUT_SECS = 55.0


def expected_track_dest(music_root, node_id, filename=TRACK_FILENAME):
    """Compute Monarr's deterministic destination path for a music track occurrence."""
    encoded = node_id.encode("utf-8").hex()
    return Path(music_root) / vmi.ARTIST_TITLE / f"part-{encoded}" / filename


def build_album_release_title(artist_title, album_title, edition_title):
    """Build a two-disc FLAC album release title compatible with catalog/packs.rs."""
    return f"{artist_title} - {album_title} ({edition_title}) [2CD] [FLAC]"


def build_multidisc_torrent(pack_title, files):
    """Build a BEP-3 multi-file torrent supporting relative subdirectory paths."""
    blob = b"".join(data for _, data in files)
    piece_len = 16384
    pieces = b"".join(
        hashlib.sha1(blob[i : i + piece_len]).digest()
        for i in range(0, len(blob), piece_len)
    )
    info = {
        "name": pack_title,
        "files": [
            {"length": len(data), "path": [part for part in rel_path.split("/") if part]}
            for rel_path, data in files
        ],
        "piece length": piece_len,
        "pieces": pieces,
    }
    info_hash = hashlib.sha1(vta.bencode(info)).hexdigest()
    return vta.bencode({"info": info}), info_hash


def generate_tagged_lossy(ffmpeg_bin, base_dir, freq_hz, tags):
    """Generate a real short tagged lossy audio seed (MP3 if available, else M4A)."""
    base_dir.mkdir(parents=True, exist_ok=True)
    candidates = [
        (base_dir / "01 - Shared Theme.mp3", ["-c:a", "libmp3lame", "-b:a", "128k"]),
        (base_dir / "01 - Shared Theme.m4a", ["-c:a", "aac", "-b:a", "128k"]),
    ]
    last_err = None
    for out_path, codec_args in candidates:
        cmd = [
            ffmpeg_bin,
            "-nostdin",
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            f"sine=frequency={freq_hz}:duration=0.25",
            *codec_args,
        ]
        for key, value in tags.items():
            cmd.extend(["-metadata", f"{key}={value}"])
        cmd.append(str(out_path))
        res = sp.run(cmd, stdin=sp.DEVNULL, capture_output=True, text=True, timeout=20)
        if res.returncode == 0 and out_path.is_file() and out_path.stat().st_size > 0:
            return out_path, vb.sha256_file(out_path)
        last_err = res.stderr.strip()
        if out_path.exists():
            out_path.unlink()
    raise RuntimeError(f"ffmpeg lossy generation failed: {last_err}")


def seed_two_disc_album_catalog(db_path, music_root):
    """Seed music catalog with a distinct album title for two-disc pack assessment."""
    vmi.seed_music_import_lidarr_catalog(db_path, music_root)
    vb.assert_no_sqlite_sidecars(db_path, context="before album title update")
    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute("PRAGMA foreign_keys = ON")
        conn.execute(
            "UPDATE catalog_nodes SET title = ? WHERE id = ? AND catalog_item_id = ?",
            (ALBUM_TITLE, vmcompat.ALBUM_ID, vmi.ARTIST_ID),
        )
        conn.commit()
    finally:
        conn.close()
    vb.assert_no_sqlite_sidecars(db_path, context="after album title update")


INTERACTIVE_SEARCH_REJECT_CASES = (
    ("album_interactive_search_omitted_node_id", {"user_invoked": True}, (403,)),
    ("album_interactive_search_empty_node_id", {"node_id": "", "user_invoked": True}, (403,)),
    (
        "album_interactive_search_album_node_rejected",
        {"node_id": vmcompat.ALBUM_ID, "user_invoked": True},
        (403,),
    ),
    (
        "album_interactive_search_alt_edition_rejected",
        {"node_id": vmi.EDITION_ALT, "user_invoked": True},
        (403,),
    ),
    (
        "album_interactive_search_missing_node_id",
        {"node_id": "missing-node", "user_invoked": True},
        (404,),
    ),
)

GRAB_BAD_REVISION_CASES = (
    ("album_grab_stale_policy_revision", "0" * 64, (403,)),
    ("album_grab_empty_policy_revision", "", (400,)),
    ("album_grab_missing_policy_revision", None, (400,)),
)

GRAB_BAD_NODE_CASES = (
    ("album_grab_missing_node_id", ["missing-node"], (404,)),
    ("album_grab_parent_edition_node_id", [vmi.EDITION_PRIMARY], (403,)),
    ("album_grab_partial_changed_grant", [vmi.TRACK_D1_ID], (403,)),
    ("album_grab_cross_edition_selection", [vmi.TRACK_D1_ID, vmi.TRACK_ALT_ID], (403,)),
)


def assert_flac_audio_readback(ffmpeg_bin, seed_path, dest_path, label):
    """Decode both seed and imported FLAC audio streams and verify identical PCM readback."""
    def decode_pcm_sha256(path):
        res = sp.run(
            [ffmpeg_bin, "-nostdin", "-v", "error", "-i", str(path), "-f", "s16le", "-"],
            stdin=sp.DEVNULL,
            capture_output=True,
            timeout=20,
        )
        assert res.returncode == 0, (
            f"{label}: ffmpeg audio readback failed for {path.name}: "
            f"{res.stderr.decode('utf-8', errors='replace').strip()}"
        )
        assert not res.stderr, (
            f"{label}: ffmpeg audio readback stderr for {path.name}: "
            f"{res.stderr.decode('utf-8', errors='replace').strip()}"
        )
        assert len(res.stdout) > 0, f"{label}: empty decoded PCM stream for {path.name}"
        return hashlib.sha256(res.stdout).hexdigest()

    assert decode_pcm_sha256(dest_path) == decode_pcm_sha256(seed_path), (
        f"{label}: decoded audio stream mismatch for {dest_path.name}"
    )


def resolve_two_disc_provenance_files(prov, music_root):
    """Map two-disc provenance files via obligation.relative_path and reject unmatched entries."""
    music_root_resolved = Path(music_root).resolve()
    obligations = {o["node_id"]: o for o in (prov.get("music") or {}).get("obligations", [])}
    rel_d1 = obligations[vmi.TRACK_D1_ID].get("relative_path")
    rel_d2 = obligations[vmi.TRACK_D2_ID].get("relative_path")
    assert isinstance(rel_d1, str) and rel_d1, f"missing relative_path for {vmi.TRACK_D1_ID}"
    assert isinstance(rel_d2, str) and rel_d2, f"missing relative_path for {vmi.TRACK_D2_ID}"
    assert rel_d1 != rel_d2, f"two-disc relative_path collision: {rel_d1!r}"
    assert Path(rel_d1).name == TRACK_FILENAME and Path(rel_d2).name == TRACK_FILENAME, (
        f"expected duplicate leaf filename {TRACK_FILENAME!r}, got {(rel_d1, rel_d2)!r}"
    )
    assert obligations[vmi.TRACK_ALT_ID].get("relative_path") is None

    files_by_rel = {}
    for entry in prov.get("files") or []:
        resolved_path = Path(entry["path"]).resolve()
        rel = resolved_path.relative_to(music_root_resolved).as_posix()
        assert rel in {rel_d1, rel_d2}, f"unmatched provenance file relative_path: {rel!r}"
        assert rel not in files_by_rel, f"duplicate provenance file relative_path: {rel!r}"
        assert (music_root_resolved / rel).resolve() == resolved_path, (
            f"provenance path mismatch for {rel!r}"
        )
        files_by_rel[rel] = entry

    assert set(files_by_rel) == {rel_d1, rel_d2}, (
        f"expected provenance files for {(rel_d1, rel_d2)!r}, got {sorted(files_by_rel)!r}"
    )
    return files_by_rel[rel_d1], files_by_rel[rel_d2]


def assert_two_disc_runtime_state(
    port,
    auth_token,
    private_secrets_and_paths,
    ffmpeg_bin,
    music_root,
    prov,
    info_hash,
    lossy_mf_id,
    lossy_score,
    lossy_dest_path,
    lossy_seed,
    lossy_sha,
    seed_alt,
    sha_alt,
    seed_d1,
    sha_d1,
    tags_d1,
    seed_d2,
    sha_d2,
    tags_d2,
    label,
):
    """Verify two-disc provenance, per-disc lossless ID/score, audio readback, retained seeds, and node statuses."""
    vmi.assert_provenance_state(prov, [vmi.TRACK_D1_ID, vmi.TRACK_D2_ID], [vmi.TRACK_ALT_ID])
    mf_d1, mf_d2 = resolve_two_disc_provenance_files(prov, music_root)

    assert mf_d1["media_file_id"] != mf_d2["media_file_id"]
    assert mf_d1["media_file_id"] != lossy_mf_id and mf_d2["media_file_id"] != lossy_mf_id
    assert mf_d1["path"] != mf_d2["path"]
    assert Path(mf_d1["path"]).name == TRACK_FILENAME and Path(mf_d2["path"]).name == TRACK_FILENAME
    assert (mf_d1.get("source_info_hash") or "").lower() == info_hash
    assert (mf_d2.get("source_info_hash") or "").lower() == info_hash
    assert isinstance(mf_d1.get("score"), int) and mf_d1["score"] > lossy_score, (
        f"{label}: expected disc 1 lossless score > lossy score ({lossy_score}), got {mf_d1.get('score')}"
    )
    assert isinstance(mf_d2.get("score"), int) and mf_d2["score"] > lossy_score, (
        f"{label}: expected disc 2 lossless score > lossy score ({lossy_score}), got {mf_d2.get('score')}"
    )
    assert mf_d1.get("size_bytes") == seed_d1.stat().st_size
    assert mf_d2.get("size_bytes") == seed_d2.stat().st_size
    for disc_label, mf_entry in (("d1", mf_d1), ("d2", mf_d2)):
        for num_field in ("dev", "ino", "nlink"):
            assert isinstance(mf_entry.get(num_field), int), (
                f"{label}_{disc_label}: missing numeric {num_field}"
            )
        assert mf_entry["nlink"] >= 1

    vmi.assert_seeds_and_dest_preserved(
        [(seed_d1, sha_d1, tags_d1), (seed_d2, sha_d2, tags_d2)],
        [mf_d1, mf_d2],
    )
    assert_flac_audio_readback(ffmpeg_bin, seed_d1, Path(mf_d1["path"]), f"{label}_d1")
    assert_flac_audio_readback(ffmpeg_bin, seed_d2, Path(mf_d2["path"]), f"{label}_d2")

    # Verify wrong-edition seed, older lossy seed, and superseded file remain untouched.
    assert vb.sha256_file(seed_alt) == sha_alt
    assert lossy_seed.is_file() and not lossy_seed.is_symlink()
    assert vb.sha256_file(lossy_seed) == lossy_sha
    assert lossy_dest_path.is_file() and not lossy_dest_path.is_symlink()
    assert vb.sha256_file(lossy_dest_path) == lossy_sha

    music_files = vma.list_files_under(music_root)
    assert len(music_files) == 3, (
        f"{label}: expected 2 active FLACs + 1 superseded lossy file under music_root, got {len(music_files)}"
    )
    expected_paths = {
        Path(mf_d1["path"]).resolve(),
        Path(mf_d2["path"]).resolve(),
        lossy_dest_path.resolve(),
    }
    assert {p.resolve() for p in music_files} == expected_paths, (
        f"{label}: unexpected file set under music_root"
    )
    assert {vb.sha256_file(p) for p in music_files} == {sha_d1, sha_d2, lossy_sha}
    assert {vb.sha256_file(Path(f["path"])) for f in prov["files"]} == {sha_d1, sha_d2}

    nodes_after, _ = vmi.api_bearer(
        port,
        "GET",
        f"/api/v1/library/{vmi.ARTIST_ID}/nodes",
        auth_token,
        private_secrets_and_paths,
        route_template="/api/v1/library/{id}/nodes",
    )
    node_statuses = {n["id"]: n["status"] for n in nodes_after}
    assert node_statuses[vmi.TRACK_D1_ID] == "available"
    assert node_statuses[vmi.TRACK_D2_ID] == "available"
    assert node_statuses[vmi.TRACK_ALT_ID] == "wanted"
    assert node_statuses[vmi.EDITION_ALT] == "wanted"
    return mf_d1, mf_d2


def assert_sqlite_album_acquisition_state(
    db_path,
    info_hash,
    job_id,
    release_title,
    policy_revision,
    expected_mappings,
    expected_superseded,
    label,
    expected_binding_states=("seeding",),
):
    """Verify exact two-disc SQLite persistence, superseded lossy seed, and single acquisition."""
    vb.assert_no_sqlite_sidecars(db_path, context=label)
    assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)], (
        f"{label}: SQLite quick_check failed"
    )
    expected_count = len(expected_mappings)
    active_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT id, path, catalog_item_id, lower(coalesce(source_info_hash, '')), superseded "
        "FROM media_files WHERE catalog_item_id=? AND superseded=0 ORDER BY id",
        (vmi.ARTIST_ID,),
    )
    assert len(active_rows) == expected_count, (
        f"{label}: expected {expected_count} active media_files rows, got {len(active_rows)}"
    )
    by_id = {mf_id: (mf_path, cid, src_hash, sup) for mf_id, mf_path, cid, src_hash, sup in active_rows}
    assert set(by_id) == set(expected_mappings.values()), f"{label}: active media_file_ids mismatch"

    for node_id, mf_id in expected_mappings.items():
        mf_path, cid, src_hash, sup = by_id[mf_id]
        assert cid == vmi.ARTIST_ID and src_hash == info_hash and sup == 0, (
            f"{label}: active media_files metadata mismatch for {node_id}"
        )
        assert Path(mf_path).is_file(), f"{label}: missing active dest file for {node_id}"
        detail_rows = vb.query_sqlite_ro(
            db_path,
            "SELECT media_file_id, node_ids_json FROM media_file_details WHERE media_file_id=?",
            (mf_id,),
        )
        assert detail_rows == [(mf_id, json.dumps([node_id]))], (
            f"{label}: unexpected media_file_details for {node_id}: {detail_rows}"
        )

    superseded_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT id, path, superseded FROM media_files WHERE catalog_item_id=? AND superseded=1",
        (vmi.ARTIST_ID,),
    )
    assert len(superseded_rows) == 1, f"{label}: expected 1 superseded lossy media_files row"
    sup_id, sup_path, sup_flag = superseded_rows[0]
    exp_sup_id, exp_sup_path = expected_superseded
    assert (
        sup_id == exp_sup_id
        and Path(sup_path).resolve() == Path(exp_sup_path).resolve()
        and sup_flag == 1
    ), f"{label}: superseded media_files mismatch: {superseded_rows[0]}"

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
        "SELECT state, attempt_id FROM transfer_bindings "
        "WHERE id=? AND lower(info_hash)=? AND indexer_id='fixture' "
        "AND catalog_item_id=? AND release_title=?",
        (job_id, info_hash, vmi.ARTIST_ID, release_title),
    )
    assert len(binding_rows) == 1, f"{label}: expected 1 transfer_bindings row, got {binding_rows}"
    b_state, b_attempt_id = binding_rows[0]
    assert b_state in expected_binding_states and b_attempt_id == job_id, (
        f"{label}: transfer_bindings mismatch: {binding_rows}"
    )

    grab_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT outcome FROM grab_history "
        "WHERE lower(info_hash)=? AND catalog_item_id=? AND release_title=? AND indexer_id='fixture'",
        (info_hash, vmi.ARTIST_ID, release_title),
    )
    assert grab_rows == [("snatched",)], f"{label}: grab_history mismatch: {grab_rows}"
    assert policy_revision, f"{label}: missing policy_revision"


def verify_album_acquisition_e2e(binary, ffmpeg_bin):
    active_children = []
    root = None
    fixture = None
    try:
        root, env, cwd = vmc.make_profile_env("monarr-album-acq-")
        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        bad_token = secrets.token_hex(32)
        lidarr_key = secrets.token_hex(32)

        # 1. Initialize schema with music/indexers/bt_external disabled, then seed catalog while stopped.
        cfg, (music_root, dl_root, staging_dir) = vma.write_music_acquisition_config(
            root,
            port,
            auth_token,
            lidarr_key,
            db_path,
            fixture_port=0,
            music_enabled=False,
            acquisition_enabled=False,
        )
        private_secrets_and_paths = [
            auth_token,
            bad_token,
            lidarr_key,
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
        vmc.assert_disabled_music_module(
            vmc.get_music_module(port, auth_token, auth_secrets_and_paths)
        )
        vb.stop_monarr(proc, active_children)

        seed_two_disc_album_catalog(db_path, music_root)

        # 2. Generate two-disc FLACs (shared track number and filename), wrong-edition FLAC, and lossy seed.
        release_title = build_album_release_title(vmi.ARTIST_TITLE, ALBUM_TITLE, EDITION_TITLE)
        tags_d1 = {
            "ARTIST": vmi.ARTIST_TITLE,
            "ALBUM": ALBUM_TITLE,
            "TITLE": "Shared Theme",
            "DISCNUMBER": "1",
            "TRACKNUMBER": "1",
            "MUSICBRAINZ_ARTISTID": vmi.ARTIST_MBID,
            "MUSICBRAINZ_ALBUMID": vmi.EDITION_PRIMARY_MBID,
            "MUSICBRAINZ_TRACKID": vmi.SHARED_RECORDING_ID,
            "MUSICBRAINZ_RELEASETRACKID": vmi.TRACK_D1_MBID,
        }
        tags_d2 = {
            "ARTIST": vmi.ARTIST_TITLE,
            "ALBUM": ALBUM_TITLE,
            "TITLE": "Shared Theme",
            "DISCNUMBER": "2",
            "TRACKNUMBER": "1",
            "MUSICBRAINZ_ARTISTID": vmi.ARTIST_MBID,
            "MUSICBRAINZ_ALBUMID": vmi.EDITION_PRIMARY_MBID,
            "MUSICBRAINZ_TRACKID": vmi.SHARED_RECORDING_ID,
            "MUSICBRAINZ_RELEASETRACKID": vmi.TRACK_D2_MBID,
        }
        tags_alt = {
            "ARTIST": vmi.ARTIST_TITLE,
            "ALBUM": ALBUM_TITLE,
            "TITLE": "Shared Theme",
            "DISCNUMBER": "1",
            "TRACKNUMBER": "1",
            "MUSICBRAINZ_ARTISTID": vmi.ARTIST_MBID,
            "MUSICBRAINZ_ALBUMID": vmi.EDITION_ALT_MBID,
            "MUSICBRAINZ_TRACKID": vmi.SHARED_RECORDING_ID,
            "MUSICBRAINZ_RELEASETRACKID": vmi.TRACK_ALT_MBID,
        }

        rel_d1 = f"Disc 1/{TRACK_FILENAME}"
        rel_d2 = f"Disc 2/{TRACK_FILENAME}"
        seed_d1 = dl_root / release_title / rel_d1
        seed_d2 = dl_root / release_title / rel_d2
        seed_alt = dl_root / "wrong-edition" / TRACK_FILENAME

        sha_d1 = vmi.generate_tagged_flac(ffmpeg_bin, seed_d1, 440, tags_d1)
        sha_d2 = vmi.generate_tagged_flac(ffmpeg_bin, seed_d2, 660, tags_d2)
        sha_alt = vmi.generate_tagged_flac(ffmpeg_bin, seed_alt, 880, tags_alt)
        assert len({sha_d1, sha_d2, sha_alt}) == 3, "FLAC fixtures must have distinct digests"

        lossy_seed, lossy_sha = generate_tagged_lossy(
            ffmpeg_bin, dl_root / "lossy-seed", 330, tags_d1
        )

        d1_bytes = seed_d1.read_bytes()
        d2_bytes = seed_d2.read_bytes()
        torrent_bytes, info_hash = build_multidisc_torrent(
            release_title, [(rel_d1, d1_bytes), (rel_d2, d2_bytes)]
        )

        fixture = vta.LoopbackQbitTorznabFixture(
            pack_title=release_title,
            torrent_bytes=torrent_bytes,
            info_hash=info_hash,
            save_path=dl_root,
            file_entries=[(rel_d1, len(d1_bytes)), (rel_d2, len(d2_bytes))],
        )
        fixture.start()

        # 3. Boot daemon with music_catalog, indexers, and bt_external enabled.
        cfg, _ = vma.write_music_acquisition_config(
            root,
            port,
            auth_token,
            lidarr_key,
            db_path,
            fixture_port=fixture.port,
            music_enabled=True,
            acquisition_enabled=True,
        )
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        # Auth guards on search and grab routes.
        vmi.assert_auth_rejected(
            port,
            "POST",
            f"/api/v1/library/{vmi.ARTIST_ID}/interactive-search",
            bad_token,
            auth_secrets_and_paths,
            payload={"node_id": vmi.EDITION_PRIMARY, "user_invoked": True},
            route_template="/api/v1/library/{id}/interactive-search",
        )
        vmi.assert_auth_rejected(
            port,
            "POST",
            f"/api/v1/library/{vmi.ARTIST_ID}/grab",
            bad_token,
            auth_secrets_and_paths,
            payload={"node_ids": [vmi.TRACK_D1_ID, vmi.TRACK_D2_ID]},
            route_template="/api/v1/library/{id}/grab",
        )

        # 4. Manual-import the older lossy seed for TRACK_D1_ID to verify lossy->lossless upgrade policy.
        exec_lossy, _ = vma.assert_api_case(
            "album_seed_lossy_manual_import",
            port,
            "POST",
            "/api/v1/manual-import",
            auth_token,
            private_secrets_and_paths,
            payload={
                "items": [
                    {
                        "path": str(lossy_seed),
                        "catalog_item_id": vmi.ARTIST_ID,
                        "node_ids": [vmi.TRACK_D1_ID],
                        "release_title": f"{vmi.ARTIST_TITLE} - {ALBUM_TITLE} [MP3]",
                    }
                ]
            },
            expected=(200,),
            route_template="/api/v1/manual-import",
        )
        assert len(exec_lossy.get("imported", [])) == 1 and exec_lossy.get("failed") == []
        assert exec_lossy["imported"][0].get("catalog_item_id") == vmi.ARTIST_ID
        assert Path(exec_lossy["imported"][0]["dest_path"]).resolve().is_relative_to(music_root.resolve())
        assert vb.sha256_file(lossy_seed) == lossy_sha

        prov_seed, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{vmi.ARTIST_ID}/provenance",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        vmi.assert_provenance_state(
            prov_seed, [vmi.TRACK_D1_ID], [vmi.TRACK_D2_ID, vmi.TRACK_ALT_ID]
        )
        assert len(prov_seed.get("files") or []) == 1, "expected 1 lossy provenance file before upgrade"
        lossy_mf = prov_seed["files"][0]
        lossy_mf_id = lossy_mf["media_file_id"]
        lossy_score = lossy_mf["score"]
        lossy_dest_path = Path(lossy_mf["path"]).resolve()
        assert lossy_mf_id == exec_lossy["imported"][0]["media_file_id"]
        assert lossy_dest_path == Path(exec_lossy["imported"][0]["dest_path"]).resolve()
        assert vb.sha256_file(lossy_dest_path) == lossy_sha
        assert isinstance(lossy_score, int)
        print("PASS album_lossy_seed_imported_before_upgrade", flush=True)

        # 5. Reject disallowed search selectors before any client add.
        for case_name, payload, expected_codes in INTERACTIVE_SEARCH_REJECT_CASES:
            vma.assert_api_case(
                case_name,
                port,
                "POST",
                f"/api/v1/library/{vmi.ARTIST_ID}/interactive-search",
                auth_token,
                private_secrets_and_paths,
                payload=payload,
                expected=expected_codes,
                route_template="/api/v1/library/{id}/interactive-search",
            )
        assert fixture.add_calls == 0 and not fixture.owner_tags
        print("PASS album_interactive_search_invalid_rejected", flush=True)

        # 6. Native POST interactive search with explicit monitored full music edition.
        search, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{vmi.ARTIST_ID}/interactive-search",
            auth_token,
            private_secrets_and_paths,
            payload={"node_id": vmi.EDITION_PRIMARY, "user_invoked": True},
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
        assert row.get("approved") is True, f"expected approved upgrade candidate: {row}"
        assert row.get("title_matched") is True, f"expected title_matched=True: {row}"
        assert (row.get("candidate") or {}).get("protocol") == "torrent"
        assert row.get("target_node_ids") == [vmi.TRACK_D1_ID, vmi.TRACK_D2_ID], (
            f"unexpected target_node_ids: {row.get('target_node_ids')}"
        )
        policy_revision = row.get("policy_revision") or ""
        assert len(policy_revision) == 64 and all(
            ch in "0123456789abcdef" for ch in policy_revision
        ), f"invalid policy_revision: {policy_revision!r}"

        # Stale/missing policy_revision, changed-grant partial node_ids, and cross-edition node_ids must be rejected.
        for case_name, bad_rev, expected_codes in GRAB_BAD_REVISION_CASES:
            vma.assert_api_case(
                case_name,
                port,
                "POST",
                f"/api/v1/library/{vmi.ARTIST_ID}/grab",
                auth_token,
                private_secrets_and_paths,
                payload={
                    "candidate": row["candidate"],
                    "node_ids": [vmi.TRACK_D1_ID, vmi.TRACK_D2_ID],
                    "policy_revision": bad_rev,
                    "instance_id": "origin",
                },
                expected=expected_codes,
                route_template="/api/v1/library/{id}/grab",
            )
        for case_name, bad_node_ids, expected_codes in GRAB_BAD_NODE_CASES:
            vma.assert_api_case(
                case_name,
                port,
                "POST",
                f"/api/v1/library/{vmi.ARTIST_ID}/grab",
                auth_token,
                private_secrets_and_paths,
                payload={
                    "candidate": row["candidate"],
                    "node_ids": bad_node_ids,
                    "policy_revision": policy_revision,
                    "instance_id": "origin",
                },
                expected=expected_codes,
                route_template="/api/v1/library/{id}/grab",
            )
        assert fixture.add_calls == 0 and not fixture.owner_tags
        print("PASS album_grab_stale_and_changed_grant_rejected_before_add", flush=True)

        # 7. Block Disc 2 destination with an unrelated foreign file, then grab with exact leaf node_ids -> 1 client add.
        blocker_path = expected_track_dest(music_root, vmi.TRACK_D2_ID, TRACK_FILENAME)
        blocker_path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        blocker_path.write_bytes(b"unrelated-disc2-foreign-blocker-intact\n")
        os.chmod(blocker_path, 0o600)
        blocker_snapshot = vta.snapshot_file(blocker_path)

        grab, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{vmi.ARTIST_ID}/grab",
            auth_token,
            private_secrets_and_paths,
            payload={
                "candidate": row["candidate"],
                "node_ids": [vmi.TRACK_D1_ID, vmi.TRACK_D2_ID],
                "policy_revision": policy_revision,
                "instance_id": "origin",
            },
            expected=(200,),
            route_template="/api/v1/library/{id}/grab",
        )
        assert (grab.get("info_hash") or "").lower() == info_hash, "grab info_hash mismatch"
        assert grab.get("catalog_item_id") == vmi.ARTIST_ID, "grab catalog_item_id mismatch"
        assert grab.get("node_ids") == [vmi.TRACK_D1_ID, vmi.TRACK_D2_ID], "grab node_ids mismatch"
        assert grab.get("indexer_id") == "fixture", "grab indexer_id mismatch"
        assert grab.get("release_title") == release_title, "grab release_title mismatch"
        assert grab.get("state") == "snatched", f"unexpected grab state: {grab.get('state')!r}"
        attempt = grab.get("attempt") or {}
        assert attempt.get("instance_id") == "origin", "grab instance_id mismatch"
        assert attempt.get("driver") == "qbittorrent", "grab attempt driver mismatch"
        assert (attempt.get("info_hash") or "").lower() == info_hash, "grab attempt info_hash mismatch"
        assert isinstance(attempt.get("generation"), int) and attempt["generation"] >= 1
        job_id = attempt.get("job_id")
        assert isinstance(job_id, str) and job_id, "missing grab attempt job_id"
        assert grab.get("id") == job_id, "grab binding id must match attempt job_id"
        assert fixture.add_calls == 1 and fixture.owner_tags == [f"monarr-{job_id}"]

        # 8. Wait for Disc 1 FLAC import/upgrade while Disc 2 remains interrupted by the foreign blocker.
        def partial_disc1_imported():
            prov_obj, _ = vmi.api_bearer(
                port,
                "GET",
                f"/api/v1/library/{vmi.ARTIST_ID}/provenance",
                auth_token,
                private_secrets_and_paths,
                route_template="/api/v1/library/{id}/provenance",
            )
            cov = prov_obj.get("coverage") or {}
            files = prov_obj.get("files") or []
            if (
                set(cov.get("covered") or []) == {vmi.TRACK_D1_ID}
                and len(files) == 1
                and (files[0].get("source_info_hash") or "").lower() == info_hash
            ):
                return prov_obj
            return None

        prov_partial = vb.wait_for(partial_disc1_imported, timeout=30.0)
        vmi.assert_provenance_state(
            prov_partial, [vmi.TRACK_D1_ID], [vmi.TRACK_D2_ID, vmi.TRACK_ALT_ID]
        )
        assert len(prov_partial.get("files") or []) == 1, "expected 1 active FLAC while disc 2 blocked"
        mf_d1_partial = prov_partial["files"][0]
        assert mf_d1_partial["media_file_id"] != lossy_mf_id
        assert (mf_d1_partial.get("source_info_hash") or "").lower() == info_hash
        assert isinstance(mf_d1_partial.get("score"), int) and mf_d1_partial["score"] > lossy_score, (
            f"partial_d1: expected lossless score > lossy score ({lossy_score}), got {mf_d1_partial.get('score')}"
        )
        assert mf_d1_partial.get("size_bytes") == seed_d1.stat().st_size
        vmi.assert_seeds_and_dest_preserved([(seed_d1, sha_d1, tags_d1)], [mf_d1_partial])
        assert_flac_audio_readback(ffmpeg_bin, seed_d1, Path(mf_d1_partial["path"]), "partial_d1")

        assert seed_d2.is_file() and not seed_d2.is_symlink() and vb.sha256_file(seed_d2) == sha_d2
        assert vb.sha256_file(seed_alt) == sha_alt
        assert lossy_seed.is_file() and not lossy_seed.is_symlink() and vb.sha256_file(lossy_seed) == lossy_sha
        assert lossy_dest_path.is_file() and not lossy_dest_path.is_symlink() and vb.sha256_file(lossy_dest_path) == lossy_sha
        assert vta.snapshot_file(blocker_path) == blocker_snapshot, (
            "foreign blocker file at Disc 2 destination was mutated"
        )
        partial_music_files = vma.list_files_under(music_root)
        assert {p.resolve() for p in partial_music_files} == {
            Path(mf_d1_partial["path"]).resolve(),
            lossy_dest_path.resolve(),
            blocker_path.resolve(),
        }, f"unexpected partial file set under music_root: {partial_music_files}"

        nodes_partial, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{vmi.ARTIST_ID}/nodes",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/nodes",
        )
        partial_statuses = {n["id"]: n["status"] for n in nodes_partial}
        assert partial_statuses[vmi.TRACK_D1_ID] == "available"
        assert partial_statuses[vmi.TRACK_D2_ID] != "available"
        assert partial_statuses[vmi.TRACK_ALT_ID] == "wanted"
        assert partial_statuses[vmi.EDITION_ALT] == "wanted"
        assert fixture.add_calls == 1 and fixture.owner_tags == [f"monarr-{job_id}"]
        print("PASS album_interrupted_at_disc2_and_blocker_intact", flush=True)

        # 9. Stop daemon, verify partial SQLite state, check identity and remove ONLY owned blocker,
        # then restart and allow normal retry (first tick 2s, second 32s, allow 55s).
        expected_superseded = (lossy_mf_id, lossy_dest_path)
        vb.stop_monarr(proc, active_children)
        assert_sqlite_album_acquisition_state(
            db_path,
            info_hash,
            job_id,
            release_title,
            policy_revision,
            {vmi.TRACK_D1_ID: mf_d1_partial["media_file_id"]},
            expected_superseded,
            "before_recovery_partial",
            expected_binding_states=("ready_to_import",),
        )
        assert vta.snapshot_file(blocker_path) == blocker_snapshot
        assert blocker_path.resolve() == expected_track_dest(
            music_root, vmi.TRACK_D2_ID, TRACK_FILENAME
        ).resolve()
        assert blocker_path.resolve() not in {
            Path(mf_d1_partial["path"]).resolve(),
            lossy_dest_path.resolve(),
        }
        blocker_path.unlink()
        assert (
            Path(mf_d1_partial["path"]).is_file()
            and vb.sha256_file(Path(mf_d1_partial["path"])) == sha_d1
        )
        assert lossy_dest_path.is_file() and vb.sha256_file(lossy_dest_path) == lossy_sha

        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        def import_ready():
            prov_obj, _ = vmi.api_bearer(
                port,
                "GET",
                f"/api/v1/library/{vmi.ARTIST_ID}/provenance",
                auth_token,
                private_secrets_and_paths,
                route_template="/api/v1/library/{id}/provenance",
            )
            cov = prov_obj.get("coverage") or {}
            files = prov_obj.get("files") or []
            if (
                set(cov.get("covered") or []) == {vmi.TRACK_D1_ID, vmi.TRACK_D2_ID}
                and len(files) == 2
                and all((f.get("source_info_hash") or "").lower() == info_hash for f in files)
            ):
                return prov_obj
            return None

        prov = vb.wait_for(import_ready, timeout=FIRST_RECOVERY_TIMEOUT_SECS)
        mf_d1, mf_d2 = assert_two_disc_runtime_state(
            port,
            auth_token,
            private_secrets_and_paths,
            ffmpeg_bin,
            music_root,
            prov,
            info_hash,
            lossy_mf_id,
            lossy_score,
            lossy_dest_path,
            lossy_seed,
            lossy_sha,
            seed_alt,
            sha_alt,
            seed_d1,
            sha_d1,
            tags_d1,
            seed_d2,
            sha_d2,
            tags_d2,
            "before_restart",
        )
        assert mf_d1["media_file_id"] == mf_d1_partial["media_file_id"], (
            "disc 1 mapping ID changed across recovery retry"
        )
        assert Path(mf_d1["path"]).resolve() == Path(mf_d1_partial["path"]).resolve()
        assert mf_d1["score"] == mf_d1_partial["score"]
        assert fixture.add_calls == 1, "no duplicate client add permitted on recovery retry"

        # Verify upgrade policy rejects equal-quality re-search after lossless import.
        re_search, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{vmi.ARTIST_ID}/interactive-search",
            auth_token,
            private_secrets_and_paths,
            payload={"node_id": vmi.EDITION_PRIMARY, "user_invoked": True},
            expected=(200,),
            route_template="/api/v1/library/{id}/interactive-search",
        )
        re_matches = [
            r
            for r in (re_search.get("results") or [])
            if (r.get("candidate") or {}).get("title") == release_title
        ]
        assert len(re_matches) == 1 and re_matches[0].get("approved") is False, (
            f"equal-quality FLAC must not be re-approved after import: {re_matches}"
        )
        print("PASS album_two_disc_flac_imported_and_upgraded", flush=True)

        expected_mappings = {
            vmi.TRACK_D1_ID: mf_d1["media_file_id"],
            vmi.TRACK_D2_ID: mf_d2["media_file_id"],
        }

        # 10. Stop daemon, verify SQLite state, final restart, and verify idempotency.
        vb.stop_monarr(proc, active_children)
        assert_sqlite_album_acquisition_state(
            db_path,
            info_hash,
            job_id,
            release_title,
            policy_revision,
            expected_mappings,
            expected_superseded,
            "before_restart",
        )

        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        def transfer_ready():
            tr_resp, _ = vmi.api_bearer(
                port,
                "GET",
                "/api/v1/transfers",
                auth_token,
                private_secrets_and_paths,
                route_template="/api/v1/transfers",
            )
            rows = tr_resp.get("transfers") or []
            matched = [
                r
                for r in rows
                if isinstance(r, dict)
                and r.get("instance_id") == "origin"
                and (r.get("info_hash") or "").lower() == info_hash
            ]
            return matched if len(matched) == 1 else None

        vb.wait_for(transfer_ready, timeout=20.0)
        time.sleep(1.5)

        prov_after, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{vmi.ARTIST_ID}/provenance",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        mf_d1_after, mf_d2_after = assert_two_disc_runtime_state(
            port,
            auth_token,
            private_secrets_and_paths,
            ffmpeg_bin,
            music_root,
            prov_after,
            info_hash,
            lossy_mf_id,
            lossy_score,
            lossy_dest_path,
            lossy_seed,
            lossy_sha,
            seed_alt,
            sha_alt,
            seed_d1,
            sha_d1,
            tags_d1,
            seed_d2,
            sha_d2,
            tags_d2,
            "after_restart",
        )
        assert mf_d1_after["media_file_id"] == expected_mappings[vmi.TRACK_D1_ID]
        assert mf_d2_after["media_file_id"] == expected_mappings[vmi.TRACK_D2_ID]
        assert Path(mf_d1_after["path"]).resolve() == Path(mf_d1["path"]).resolve()
        assert Path(mf_d2_after["path"]).resolve() == Path(mf_d2["path"]).resolve()
        assert mf_d1_after["score"] == mf_d1["score"]
        assert mf_d2_after["score"] == mf_d2["score"]
        assert fixture.add_calls == 1, "no duplicate client add permitted across restart"

        vb.stop_monarr(proc, active_children)
        assert_sqlite_album_acquisition_state(
            db_path,
            info_hash,
            job_id,
            release_title,
            policy_revision,
            expected_mappings,
            expected_superseded,
            "after_restart",
        )
        assert list(staging_dir.iterdir()) == [], f"unexpected files in staging: {list(staging_dir.iterdir())}"
        print("PASS album_acquisition_post_restart_verified", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        if fixture is not None:
            fixture.stop()
        vb.cleanup_tempdir(root)


def verify_album_acquisition_helpers_regression():
    """Focused offline regression for album release formatting, multi-disc torrent, and reject contracts."""
    title = build_album_release_title(vmi.ARTIST_TITLE, ALBUM_TITLE, EDITION_TITLE)
    assert vmi.ARTIST_TITLE in title
    assert ALBUM_TITLE in title
    assert EDITION_TITLE in title
    assert "[2CD]" in title
    assert "[FLAC]" in title

    torrent_bytes, info_hash = build_multidisc_torrent(
        title,
        [(f"Disc 1/{TRACK_FILENAME}", b"d1"), (f"Disc 2/{TRACK_FILENAME}", b"d2")],
    )
    assert len(info_hash) == 40 and all(c in "0123456789abcdef" for c in info_hash)
    assert b"6:Disc 1" in torrent_bytes and b"6:Disc 2" in torrent_bytes
    track_bytes = TRACK_FILENAME.encode("utf-8")
    assert f"{len(track_bytes)}:".encode("ascii") + track_bytes in torrent_bytes

    assert {name: expected for name, _, expected in INTERACTIVE_SEARCH_REJECT_CASES} == {
        "album_interactive_search_omitted_node_id": (403,),
        "album_interactive_search_empty_node_id": (403,),
        "album_interactive_search_album_node_rejected": (403,),
        "album_interactive_search_alt_edition_rejected": (403,),
        "album_interactive_search_missing_node_id": (404,),
    }
    assert {name: expected for name, _, expected in GRAB_BAD_REVISION_CASES} == {
        "album_grab_stale_policy_revision": (403,),
        "album_grab_empty_policy_revision": (400,),
        "album_grab_missing_policy_revision": (400,),
    }
    assert {name: (nids, expected) for name, nids, expected in GRAB_BAD_NODE_CASES} == {
        "album_grab_missing_node_id": (["missing-node"], (404,)),
        "album_grab_parent_edition_node_id": ([vmi.EDITION_PRIMARY], (403,)),
        "album_grab_partial_changed_grant": ([vmi.TRACK_D1_ID], (403,)),
        "album_grab_cross_edition_selection": ([vmi.TRACK_D1_ID, vmi.TRACK_ALT_ID], (403,)),
    }

    with tempfile.TemporaryDirectory(prefix="monarr-album-prov-reg-") as raw_tmp:
        music_root = Path(raw_tmp).resolve() / "music"
        music_root.mkdir(parents=True, exist_ok=True)
        rel_d1 = f"{vmi.ARTIST_TITLE}/part-d1/{TRACK_FILENAME}"
        rel_d2 = f"{vmi.ARTIST_TITLE}/part-d2/{TRACK_FILENAME}"
        sample_prov = {
            "files": [
                {
                    "media_file_id": "mf-d2",
                    "path": str(music_root / rel_d2),
                    "source_info_hash": "a" * 40,
                    "score": 900,
                    "size_bytes": 123,
                    "dev": 1,
                    "ino": 2,
                    "nlink": 1,
                },
                {
                    "media_file_id": "mf-d1",
                    "path": str(music_root / rel_d1),
                    "source_info_hash": "a" * 40,
                    "score": 900,
                    "size_bytes": 123,
                    "dev": 1,
                    "ino": 3,
                    "nlink": 1,
                },
            ],
            "music": {
                "obligations": [
                    {"node_id": vmi.TRACK_D1_ID, "relative_path": rel_d1},
                    {"node_id": vmi.TRACK_D2_ID, "relative_path": rel_d2},
                    {"node_id": vmi.TRACK_ALT_ID, "relative_path": None},
                ]
            },
        }
        mapped_d1, mapped_d2 = resolve_two_disc_provenance_files(sample_prov, music_root)
        assert mapped_d1["media_file_id"] == "mf-d1"
        assert mapped_d2["media_file_id"] == "mf-d2"

        unmatched_prov = {
            "files": sample_prov["files"]
            + [{"media_file_id": "mf-extra", "path": str(music_root / "extra" / TRACK_FILENAME)}],
            "music": sample_prov["music"],
        }
        try:
            resolve_two_disc_provenance_files(unmatched_prov, music_root)
        except AssertionError:
            pass
        else:
            raise AssertionError("expected unmatched provenance entry to be rejected")

        assert FIRST_RECOVERY_TIMEOUT_SECS >= 55.0
        dest_d1 = expected_track_dest(music_root, vmi.TRACK_D1_ID, TRACK_FILENAME)
        dest_d2 = expected_track_dest(music_root, vmi.TRACK_D2_ID, TRACK_FILENAME)
        assert dest_d2.name == TRACK_FILENAME
        assert dest_d2.parent.name == f"part-{vmi.TRACK_D2_ID.encode('utf-8').hex()}"
        assert dest_d2.parent.parent.name == vmi.ARTIST_TITLE
        assert dest_d1 != dest_d2

        reg_db = Path(raw_tmp).resolve() / "album_reg.db"
        reg_hash = "ab" * 20
        reg_job = "job-album-reg-1"
        reg_lossy_path = music_root / "lossy.mp3"
        reg_lossy_path.write_bytes(b"mp3")
        dest_d1.parent.mkdir(parents=True, exist_ok=True)
        dest_d1.write_bytes(b"flac-d1")
        conn = sqlite3.connect(str(reg_db))
        try:
            conn.executescript(
                """
                CREATE TABLE media_files (
                    id TEXT PRIMARY KEY,
                    path TEXT NOT NULL,
                    catalog_item_id TEXT NOT NULL,
                    source_info_hash TEXT,
                    superseded INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE media_file_details (
                    media_file_id TEXT PRIMARY KEY,
                    node_ids_json TEXT NOT NULL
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
                    attempt_id TEXT NOT NULL
                );
                CREATE TABLE grab_history (
                    info_hash TEXT NOT NULL,
                    catalog_item_id TEXT NOT NULL,
                    release_title TEXT NOT NULL,
                    indexer_id TEXT NOT NULL,
                    outcome TEXT NOT NULL
                );
                """
            )
            conn.execute(
                "INSERT INTO media_files (id, path, catalog_item_id, source_info_hash, superseded) "
                "VALUES ('mf-lossy', ?, ?, NULL, 1)",
                (str(reg_lossy_path), vmi.ARTIST_ID),
            )
            conn.execute(
                "INSERT INTO media_files (id, path, catalog_item_id, source_info_hash, superseded) "
                "VALUES ('mf-d1', ?, ?, ?, 0)",
                (str(dest_d1), vmi.ARTIST_ID, reg_hash),
            )
            conn.execute(
                "INSERT INTO media_file_details (media_file_id, node_ids_json) VALUES ('mf-d1', ?)",
                (json.dumps([vmi.TRACK_D1_ID]),),
            )
            conn.execute(
                "INSERT INTO torrent_attempts "
                "(job_id, driver, instance_id, info_hash, explicit_owner, accepted_at, ended_at) "
                "VALUES (?, 'qbittorrent', 'origin', ?, 1, '2026-12-12T00:00:00Z', NULL)",
                (reg_job, reg_hash),
            )
            conn.execute(
                "INSERT INTO transfer_bindings "
                "(id, info_hash, indexer_id, catalog_item_id, release_title, state, attempt_id) "
                "VALUES (?, ?, 'fixture', ?, ?, 'ready_to_import', ?)",
                (reg_job, reg_hash, vmi.ARTIST_ID, title, reg_job),
            )
            conn.execute(
                "INSERT INTO grab_history "
                "(info_hash, catalog_item_id, release_title, indexer_id, outcome) "
                "VALUES (?, ?, ?, 'fixture', 'snatched')",
                (reg_hash, vmi.ARTIST_ID, title),
            )
            conn.commit()
        finally:
            conn.close()

        assert_sqlite_album_acquisition_state(
            reg_db,
            reg_hash,
            reg_job,
            title,
            "a" * 64,
            {vmi.TRACK_D1_ID: "mf-d1"},
            ("mf-lossy", reg_lossy_path),
            "regression_partial_disc1",
            expected_binding_states=("ready_to_import",),
        )

        dest_d2.parent.mkdir(parents=True, exist_ok=True)
        dest_d2.write_bytes(b"flac-d2")
        conn = sqlite3.connect(str(reg_db))
        try:
            conn.execute(
                "INSERT INTO media_files (id, path, catalog_item_id, source_info_hash, superseded) "
                "VALUES ('mf-d2', ?, ?, ?, 0)",
                (str(dest_d2), vmi.ARTIST_ID, reg_hash),
            )
            conn.execute(
                "INSERT INTO media_file_details (media_file_id, node_ids_json) VALUES ('mf-d2', ?)",
                (json.dumps([vmi.TRACK_D2_ID]),),
            )
            conn.execute("UPDATE transfer_bindings SET state = 'seeding' WHERE id = ?", (reg_job,))
            conn.commit()
        finally:
            conn.close()

        assert_sqlite_album_acquisition_state(
            reg_db,
            reg_hash,
            reg_job,
            title,
            "a" * 64,
            {vmi.TRACK_D1_ID: "mf-d1", vmi.TRACK_D2_ID: "mf-d2"},
            ("mf-lossy", reg_lossy_path),
            "regression_complete_two_disc",
        )


def main(argv=None):
    args = vb.parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    ffmpeg_bin = vmi.require_ffmpeg()
    os.umask(0o077)
    verify_album_acquisition_helpers_regression()
    verify_album_acquisition_e2e(binary, ffmpeg_bin)
    print("PASS all_album_acquisition_e2e_checks", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
