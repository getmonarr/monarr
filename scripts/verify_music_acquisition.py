#!/usr/bin/env python3
"""Offline P10-D native music track acquisition verification driver.

Stdlib-only local verification (plus PATH ffmpeg for real FLAC generation) for
Monarr Music Track selection through native POST interactive search (explicit
node_id), POST /api/v1/library/{id}/grab with node_ids and policy_revision,
loopback Torznab + qBittorrent v2 stub completion, single-FLAC import,
wrong-edition isolation, duplicate prevention, and post-restart persistence.

Usage:
    python3 scripts/verify_music_acquisition.py --binary /absolute/path/to/monarr [--scheduled]
"""

import argparse
import contextlib
import json
import os
import secrets
import sqlite3
import sys
import tempfile
import time
import urllib.parse
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_music_catalog as vmc
import verify_music_compat as vmcompat
import verify_music_import as vmi
import verify_torrent_archive as vta


def parse_args(argv=None):
    parser = argparse.ArgumentParser(
        description="Verify Monarr native music track acquisition (manual or scheduled)."
    )
    parser.add_argument(
        "--binary",
        required=True,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--scheduled",
        action="store_true",
        help="Verify scheduled automatic monitored track acquisition instead of manual search/grab.",
    )
    return parser.parse_args(argv)


def build_music_release_title(artist_title, track_title):
    """Build a single-track FLAC release title matching artist, track, and FLAC token."""
    return f"{artist_title} - {track_title} [FLAC]"


INTERACTIVE_SEARCH_REJECT_CASES = (
    ("music_interactive_search_omitted_node_id", {"user_invoked": True}, (403,)),
    (
        "music_interactive_search_invalid_parent_edition_alt",
        {"node_id": vmi.EDITION_ALT, "user_invoked": True},
        (403,),
    ),
    ("music_interactive_search_empty_node_id", {"node_id": "", "user_invoked": True}, (403,)),
    (
        "music_interactive_search_missing_node_id",
        {"node_id": "missing-node", "user_invoked": True},
        (404,),
    ),
)

GRAB_BAD_REVISION_CASES = (
    ("music_grab_stale_policy_revision", "0" * 64, (403,)),
    ("music_grab_empty_policy_revision", "", (400,)),
    ("music_grab_missing_policy_revision", None, (400,)),
)

GRAB_BAD_NODE_CASES = (
    ("music_grab_missing_node_id", ["missing-node"], (404,)),
    ("music_grab_invalid_parent_edition_alt", [vmi.EDITION_ALT], (403,)),
    ("music_grab_cross_edition_selection", [vmi.TRACK_D1_ID, vmi.TRACK_ALT_ID], (403,)),
)


def assert_api_case(
    case_name,
    port,
    method,
    path,
    auth_token,
    secrets_and_paths,
    *,
    payload,
    expected,
    route_template,
):
    """Run an authenticated API check and tag failures with static case_name without leaking inputs."""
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
        raise AssertionError(f"{case_name}: {exc}") from None


def write_music_acquisition_config(
    profile_root,
    port,
    auth_token,
    lidarr_key,
    db_path,
    fixture_port,
    *,
    music_enabled=True,
    acquisition_enabled=True,
    music_automation_enabled=None,
    music_automation_dry_run=None,
    music_canary_item_ids=None,
    music_download_category=None,
    music_search_interval_secs=None,
):
    """Write an isolated music-only Monarr config with TV and movies disabled."""
    cfg_path, (music_root, dl_root, staging_dir) = vmcompat.write_lidarr_compat_config(
        profile_root,
        port,
        auth_token,
        lidarr_key,
        db_path,
        music_enabled=music_enabled,
        lidarr_enabled=False,
    )
    text = cfg_path.read_text(encoding="utf-8")
    if acquisition_enabled:
        text = text.replace("indexers=false\n", "indexers=true\n", 1)
        text = text.replace("bt_external=false\n", "bt_external=true\n", 1)
    media_extras = [f'music_root="{music_root}"', "auto_import_on_complete=true"]
    if music_automation_enabled is not None:
        media_extras.append(f"music_automation_enabled={str(bool(music_automation_enabled)).lower()}")
    if music_automation_dry_run is not None:
        media_extras.append(f"music_automation_dry_run={str(bool(music_automation_dry_run)).lower()}")
    if music_canary_item_ids is not None:
        media_extras.append(f"music_canary_item_ids={json.dumps(list(music_canary_item_ids))}")
    if music_download_category is not None:
        media_extras.append(f"music_download_category={json.dumps(str(music_download_category))}")
    if music_search_interval_secs is not None:
        media_extras.append(f"music_search_interval_secs={int(music_search_interval_secs)}")
    text = text.replace(
        "auto_import_on_complete=false\n",
        "\n".join(media_extras) + "\n",
        1,
    )
    text = text.replace(
        f'staging_dir="{staging_dir}"\n',
        f'staging_dir="{staging_dir}"\nimport_mode="copy"\n',
        1,
    )
    if acquisition_enabled:
        text += (
            f"\n[clients]\n"
            f'default_backend="qbittorrent"\n'
            f"sync_interval_secs=1\n"
            f"enable_delta_sync=true\n"
            f"\n[clients.qbittorrent]\n"
            f'id="origin"\n'
            f'url="http://{vb.HOST}:{fixture_port}"\n'
            f'username=""\n'
            f'password=""\n'
            f"read_only=false\n"
            f"tuner_enabled=false\n"
            f"\n[[indexers]]\n"
            f'id="fixture"\n'
            f'name="Loopback Music Torznab"\n'
            f'kind="torznab"\n'
            f'url="http://{vb.HOST}:{fixture_port}/api"\n'
            f"ignore_env_proxy=true\n"
        )
    cfg_path.write_text(text, encoding="utf-8")
    os.chmod(cfg_path, 0o600)
    return cfg_path, (music_root, dl_root, staging_dir)


def list_files_under(root):
    """Return sorted regular files under root."""
    if not root.exists():
        return []
    return sorted(p for p in root.rglob("*") if p.is_file())


def assert_sqlite_music_acquisition_state(
    db_path,
    info_hash,
    job_id,
    release_title,
    policy_revision,
    expected_media_file_id,
    expected_dest_path,
    label,
    *,
    require_exact_query_count=True,
    expected_query_count=1,
    require_policy_revision=True,
    expected_explicit_owner=1,
):
    """Verify exact single-track SQLite persistence without duplicates."""
    assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)], (
        f"{label}: SQLite quick_check failed"
    )
    mf_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT id, path, catalog_item_id, lower(coalesce(source_info_hash, '')), superseded "
        "FROM media_files WHERE catalog_item_id=? ORDER BY id",
        (vmi.ARTIST_ID,),
    )
    assert len(mf_rows) == 1, f"{label}: expected 1 media_files row, got {len(mf_rows)}"
    mf_id, mf_path, cid, src_hash, sup = mf_rows[0]
    assert mf_id == expected_media_file_id, f"{label}: media_file_id mismatch"
    assert Path(mf_path).resolve() == Path(expected_dest_path).resolve(), (
        f"{label}: media_files path mismatch"
    )
    assert cid == vmi.ARTIST_ID and src_hash == info_hash and sup == 0, (
        f"{label}: media_files metadata mismatch"
    )

    detail_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT media_file_id, node_ids_json FROM media_file_details WHERE media_file_id=?",
        (mf_id,),
    )
    assert detail_rows == [(mf_id, f'["{vmi.TRACK_D1_ID}"]')], (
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
        (job_id, info_hash, vmi.ARTIST_ID, release_title),
    )
    assert binding_rows == [("seeding", job_id)], (
        f"{label}: transfer_bindings mismatch: {binding_rows}"
    )

    grab_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT outcome FROM grab_history "
        "WHERE lower(info_hash)=? AND catalog_item_id=? AND release_title=? AND indexer_id='fixture'",
        (info_hash, vmi.ARTIST_ID, release_title),
    )
    assert grab_rows == [("snatched",)], f"{label}: grab_history mismatch: {grab_rows}"
    history_rows = vb.query_sqlite_ro(
        db_path,
        "SELECT event_type, indexer_id, successful, lower(coalesce(download_id, '')), coalesce(title, '') "
        "FROM indexer_history ORDER BY id",
    )
    if require_exact_query_count and expected_query_count == 1:
        assert history_rows == [
            (2, "fixture", 1, "", ""),
            (1, "fixture", 1, info_hash, release_title),
        ], f"{label}: indexer_history mismatch: {history_rows}"
    else:
        grab_events = [row for row in history_rows if row[0] == 1]
        query_events = [row for row in history_rows if row[0] == 2]
        assert len(history_rows) == len(grab_events) + len(query_events), (
            f"{label}: unexpected indexer_history event types: {history_rows}"
        )
        assert grab_events == [
            (1, "fixture", 1, info_hash, release_title)
        ], f"{label}: indexer_history grab mismatch: {history_rows}"
        if require_exact_query_count:
            assert len(query_events) == expected_query_count and all(
                row == (2, "fixture", 1, "", "") for row in query_events
            ), f"{label}: indexer_history query mismatch: {history_rows}"
        else:
            assert len(query_events) >= expected_query_count and all(
                row == (2, "fixture", 1, "", "") for row in query_events
            ), f"{label}: indexer_history query mismatch: {history_rows}"
    if require_policy_revision:
        assert policy_revision, f"{label}: missing policy_revision"


def resolve_prowlarr_fixture_indexer_id(indexers_payload, monarr_id="fixture"):
    """Resolve the numeric Prowlarr indexerId from /prowlarr/api/v1/indexer without guessing."""
    assert isinstance(indexers_payload, list) and len(indexers_payload) == 1, (
        f"expected 1 prowlarr indexer, got {len(indexers_payload) if isinstance(indexers_payload, list) else type(indexers_payload).__name__}"
    )
    matched = [ix for ix in indexers_payload if isinstance(ix, dict) and ix.get("monarrId") == monarr_id]
    assert len(matched) == 1, f"expected 1 prowlarr indexer for {monarr_id}, got {len(matched)}"
    indexer_id = matched[0].get("id")
    assert isinstance(indexer_id, int) and indexer_id > 0, f"invalid prowlarr indexerId: {indexer_id!r}"
    return indexer_id


def assert_prowlarr_stats_sanitized(stats_payload, stats_bytes, forbidden_tokens):
    """Verify /prowlarr/api/v1/indexerstats omits titles, infohashes, secrets, and URLs."""
    vb.assert_no_leaks(stats_bytes, forbidden_tokens)
    serialized = json.dumps(stats_payload, sort_keys=True)
    for token in forbidden_tokens:
        if token:
            assert token not in serialized, "prowlarr stats leaked forbidden token"


def validate_prowlarr_history_page(
    records,
    total_records,
    fixture_prowlarr_id,
    info_hash,
    release_title,
    *,
    expected_queries,
    require_exact_queries=True,
):
    """Validate Prowlarr history records for 1 approved grab and expected query count."""
    assert isinstance(records, list), f"expected history records list, got {type(records).__name__}"
    assert total_records == len(records), (
        f"history totalRecords={total_records} != len(records)={len(records)}"
    )
    grab_records = [r for r in records if isinstance(r, dict) and r.get("eventType") == "releaseGrabbed"]
    query_records = [r for r in records if isinstance(r, dict) and r.get("eventType") == "indexerQuery"]
    assert len(records) == len(grab_records) + len(query_records), (
        f"unexpected history event types: {[r.get('eventType') for r in records if isinstance(r, dict)]}"
    )
    assert len(grab_records) == 1, f"expected 1 grab history record, got {len(grab_records)}"
    if require_exact_queries:
        assert len(query_records) == expected_queries, (
            f"expected {expected_queries} query history records, got {len(query_records)}"
        )
    else:
        assert len(query_records) >= expected_queries, (
            f"expected at least {expected_queries} query history records, got {len(query_records)}"
        )

    record_ids = [r.get("id") for r in records]
    assert all(isinstance(rec_id, int) and rec_id > 0 for rec_id in record_ids), (
        f"history records missing positive integer ids: {record_ids!r}"
    )
    assert len(set(record_ids)) == len(record_ids), f"history record IDs must be distinct: {record_ids!r}"

    grab_rec = grab_records[0]
    assert grab_rec.get("successful") is True, "expected successful grab history row"
    assert grab_rec.get("indexerId") == fixture_prowlarr_id, "grab history indexerId mismatch"
    assert grab_rec.get("downloadId") == info_hash, "grab history downloadId mismatch"
    assert (grab_rec.get("data") or {}).get("grabTitle") == release_title, "grab history title mismatch"

    for query_rec in query_records:
        assert query_rec.get("successful") is True, "expected successful query history row"
        assert query_rec.get("indexerId") == fixture_prowlarr_id, "query history indexerId mismatch"
        assert (query_rec.get("data") or {}).get("queryResults") == "1", "query history result count mismatch"

    return grab_rec, query_records


def assert_prowlarr_indexer_stats_snapshot(
    port,
    auth_token,
    secrets_and_paths,
    fixture_prowlarr_id,
    forbidden_stats_tokens,
    *,
    expected_queries,
):
    """Verify /prowlarr/api/v1/indexerstats for torrent queries/grabs and empty usenet stats."""
    stats, stats_bytes = vmi.api_bearer(
        port,
        "GET",
        f"/prowlarr/api/v1/indexerstats?protocols=torrent&indexers={fixture_prowlarr_id}",
        auth_token,
        secrets_and_paths,
        route_template="/prowlarr/api/v1/indexerstats",
    )
    assert_prowlarr_stats_sanitized(stats, stats_bytes, forbidden_stats_tokens)
    stat_indexers = stats.get("indexers") or []
    assert len(stat_indexers) == 1, f"expected 1 indexer stats row, got {len(stat_indexers)}"
    stat_row = stat_indexers[0]
    assert stat_row.get("indexerId") == fixture_prowlarr_id, "indexerstats indexerId mismatch"
    assert "monarrId" not in stat_row, "monarrId must not be exposed in indexerstats"
    assert stat_row.get("numberOfQueries") == expected_queries, (
        f"expected {expected_queries} queries, got {stat_row.get('numberOfQueries')}"
    )
    assert stat_row.get("numberOfGrabs") == 1, f"expected 1 grab, got {stat_row.get('numberOfGrabs')}"
    assert stat_row.get("numberOfFailedQueries") == 0, "expected 0 failed queries"
    assert stat_row.get("numberOfFailedGrabs") == 0, "expected 0 failed grabs"
    assert stats.get("userAgents") == [
        {"userAgent": "", "numberOfQueries": expected_queries, "numberOfGrabs": 1}
    ]
    assert stats.get("hosts") == [
        {"host": "", "numberOfQueries": expected_queries, "numberOfGrabs": 1}
    ]

    usenet_stats, _ = vmi.api_bearer(
        port,
        "GET",
        "/prowlarr/api/v1/indexerstats?protocols=usenet",
        auth_token,
        secrets_and_paths,
        route_template="/prowlarr/api/v1/indexerstats",
    )
    assert usenet_stats == {"indexers": [], "userAgents": [], "hosts": []}, (
        "unrelated protocol appeared in indexerstats"
    )
    return stats


def assert_prowlarr_ledger_snapshot(
    port,
    auth_token,
    secrets_and_paths,
    fixture_prowlarr_id,
    info_hash,
    release_title,
    forbidden_stats_tokens,
    *,
    expected_queries=1,
):
    """Verify Prowlarr v1 history and indexerstats match the approved music queries + single grab."""
    page, _ = vmi.api_bearer(
        port,
        "GET",
        "/prowlarr/api/v1/history?page=1&pageSize=10",
        auth_token,
        secrets_and_paths,
        route_template="/prowlarr/api/v1/history",
    )
    records = page.get("records") or []
    grab_rec, query_records = validate_prowlarr_history_page(
        records,
        page.get("totalRecords"),
        fixture_prowlarr_id,
        info_hash,
        release_title,
        expected_queries=expected_queries,
        require_exact_queries=True,
    )
    if expected_queries == 1:
        assert records == [grab_rec, query_records[0]], "unexpected manual history record ordering"

    earliest_rec = records[-1]
    since_qs = urllib.parse.urlencode({"date": earliest_rec["date"]})
    since_rows, _ = vmi.api_bearer(
        port,
        "GET",
        f"/prowlarr/api/v1/history/since?{since_qs}",
        auth_token,
        secrets_and_paths,
        route_template="/prowlarr/api/v1/history/since",
    )
    assert since_rows == list(reversed(records)), "unstable /prowlarr/api/v1/history/since ordering"
    since_dates = [r.get("date") for r in since_rows]
    assert all(isinstance(d, str) and d for d in since_dates) and since_dates == sorted(since_dates), (
        "non-chronological /prowlarr/api/v1/history/since dates"
    )

    by_indexer, _ = vmi.api_bearer(
        port,
        "GET",
        f"/prowlarr/api/v1/history/indexer?indexerId={fixture_prowlarr_id}&eventType=1",
        auth_token,
        secrets_and_paths,
        route_template="/prowlarr/api/v1/history/indexer",
    )
    assert by_indexer == [grab_rec], "unexpected /prowlarr/api/v1/history/indexer rows"

    by_download, _ = vmi.api_bearer(
        port,
        "GET",
        f"/prowlarr/api/v1/history?downloadId={info_hash}",
        auth_token,
        secrets_and_paths,
        route_template="/prowlarr/api/v1/history",
    )
    assert by_download.get("totalRecords") == 1 and by_download.get("records") == [grab_rec], (
        "unexpected /prowlarr/api/v1/history?downloadId filter result"
    )

    stats = assert_prowlarr_indexer_stats_snapshot(
        port,
        auth_token,
        secrets_and_paths,
        fixture_prowlarr_id,
        forbidden_stats_tokens,
        expected_queries=expected_queries,
    )
    return page, stats


def assert_prowlarr_scheduled_reopen_ledger(
    port,
    auth_token,
    secrets_and_paths,
    fixture_prowlarr_id,
    info_hash,
    release_title,
    forbidden_stats_tokens,
    *,
    min_queries=3,
    initial_grab_rec=None,
):
    """Verify Prowlarr v1 history and indexerstats show no duplicate grab after scheduled reopen."""
    page, _ = vmi.api_bearer(
        port,
        "GET",
        "/prowlarr/api/v1/history?page=1&pageSize=50",
        auth_token,
        secrets_and_paths,
        route_template="/prowlarr/api/v1/history",
    )
    records = page.get("records") or []
    grab_rec, query_records = validate_prowlarr_history_page(
        records,
        page.get("totalRecords"),
        fixture_prowlarr_id,
        info_hash,
        release_title,
        expected_queries=min_queries,
        require_exact_queries=False,
    )
    if initial_grab_rec is not None:
        assert grab_rec == initial_grab_rec, "grab history record changed after scheduled reopen"

    since_qs = urllib.parse.urlencode({"date": records[-1]["date"]})
    since_rows, _ = vmi.api_bearer(
        port,
        "GET",
        f"/prowlarr/api/v1/history/since?{since_qs}",
        auth_token,
        secrets_and_paths,
        route_template="/prowlarr/api/v1/history/since",
    )
    assert since_rows == list(reversed(records)), "unstable /prowlarr/api/v1/history/since ordering after reopen"

    by_download, _ = vmi.api_bearer(
        port,
        "GET",
        f"/prowlarr/api/v1/history?downloadId={info_hash}",
        auth_token,
        secrets_and_paths,
        route_template="/prowlarr/api/v1/history",
    )
    assert by_download.get("totalRecords") == 1 and by_download.get("records") == [grab_rec], (
        f"expected 1 grab record for downloadId after reopen, got {by_download.get('totalRecords')}"
    )

    by_indexer, _ = vmi.api_bearer(
        port,
        "GET",
        f"/prowlarr/api/v1/history/indexer?indexerId={fixture_prowlarr_id}&eventType=1",
        auth_token,
        secrets_and_paths,
        route_template="/prowlarr/api/v1/history/indexer",
    )
    assert by_indexer == [grab_rec], "duplicate grab appeared in /prowlarr/api/v1/history/indexer after reopen"

    assert_prowlarr_indexer_stats_snapshot(
        port,
        auth_token,
        secrets_and_paths,
        fixture_prowlarr_id,
        forbidden_stats_tokens,
        expected_queries=len(query_records),
    )


@contextlib.contextmanager
def music_acquisition_fixture(binary, ffmpeg_bin):
    """Set up isolated music-only DB, seeded catalog, real FLACs, and loopback fixture."""
    active_children = []
    root = None
    fixture = None
    try:
        root, env, cwd = vmc.make_profile_env("monarr-music-acq-")
        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        bad_token = secrets.token_hex(32)
        lidarr_key = secrets.token_hex(32)

        # 1. Initialize schema with music/indexers/bt_external disabled, then seed catalog while stopped.
        cfg, (music_root, dl_root, staging_dir) = write_music_acquisition_config(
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

        vmi.seed_music_import_lidarr_catalog(db_path, music_root)

        # 2. Generate real tagged FLAC for approved primary edition track and a wrong-edition FLAC.
        release_title = build_music_release_title(vmi.ARTIST_TITLE, "Shared Theme (Disc 1)")
        tags_d1 = {
            "ARTIST": vmi.ARTIST_TITLE,
            "ALBUM": "Deluxe Edition",
            "TITLE": "Shared Theme",
            "DISCNUMBER": "1",
            "TRACKNUMBER": "1",
            "MUSICBRAINZ_ARTISTID": vmi.ARTIST_MBID,
            "MUSICBRAINZ_ALBUMID": vmi.EDITION_PRIMARY_MBID,
            "MUSICBRAINZ_TRACKID": vmi.SHARED_RECORDING_ID,
            "MUSICBRAINZ_RELEASETRACKID": vmi.TRACK_D1_MBID,
        }
        tags_alt = {
            "ARTIST": vmi.ARTIST_TITLE,
            "ALBUM": "Standard Edition",
            "TITLE": "Shared Theme",
            "DISCNUMBER": "1",
            "TRACKNUMBER": "1",
            "MUSICBRAINZ_ARTISTID": vmi.ARTIST_MBID,
            "MUSICBRAINZ_ALBUMID": vmi.EDITION_ALT_MBID,
            "MUSICBRAINZ_TRACKID": vmi.SHARED_RECORDING_ID,
            "MUSICBRAINZ_RELEASETRACKID": vmi.TRACK_ALT_MBID,
        }
        track_filename = "01 - Shared Theme.flac"
        seed_d1 = dl_root / release_title / track_filename
        seed_alt = dl_root / "wrong-edition" / track_filename
        sha_d1 = vmi.generate_tagged_flac(ffmpeg_bin, seed_d1, 440, tags_d1)
        sha_alt = vmi.generate_tagged_flac(ffmpeg_bin, seed_alt, 880, tags_alt)
        assert sha_d1 != sha_alt, "wrong-edition FLAC must have a distinct digest"

        d1_bytes = seed_d1.read_bytes()
        torrent_bytes, info_hash = vta.build_pack_torrent(
            release_title, [(track_filename, d1_bytes)]
        )

        fixture = vta.LoopbackQbitTorznabFixture(
            pack_title=release_title,
            torrent_bytes=torrent_bytes,
            info_hash=info_hash,
            save_path=dl_root,
            file_entries=[(track_filename, len(d1_bytes))],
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
            "lidarr_key": lidarr_key,
            "music_root": music_root,
            "dl_root": dl_root,
            "staging_dir": staging_dir,
            "private_secrets_and_paths": private_secrets_and_paths,
            "auth_secrets_and_paths": auth_secrets_and_paths,
            "release_title": release_title,
            "tags_d1": tags_d1,
            "seed_d1": seed_d1,
            "seed_alt": seed_alt,
            "sha_d1": sha_d1,
            "sha_alt": sha_alt,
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


SCHEDULED_SEARCH_INTERVAL_SECS = 60
SCHEDULED_IMPORT_TIMEOUT_SECS = 95.0
SCHEDULED_REOPEN_SETTLE_SECS = 65.0


def extract_prowlarr_query_count(stats_payload, fixture_prowlarr_id):
    """Extract numeric query count for fixture_prowlarr_id from indexerstats payload."""
    for row in stats_payload.get("indexers") or []:
        if isinstance(row, dict) and row.get("indexerId") == fixture_prowlarr_id:
            count = row.get("numberOfQueries")
            return count if isinstance(count, int) else 0
    return 0


def format_scheduled_timeout_diagnostics(
    port,
    auth_token,
    secrets_and_paths,
    fixture_prowlarr_id,
    fixture,
):
    """Return terse, secret-free query/add count diagnostics for scheduled import timeouts."""
    query_count = "unknown"
    try:
        stats, _ = vmi.api_bearer(
            port,
            "GET",
            f"/prowlarr/api/v1/indexerstats?protocols=torrent&indexers={fixture_prowlarr_id}",
            auth_token,
            secrets_and_paths,
            route_template="/prowlarr/api/v1/indexerstats",
        )
        query_count = extract_prowlarr_query_count(stats, fixture_prowlarr_id)
    except Exception:
        pass
    return f"queries={query_count}, adds={int(fixture.add_calls)}"


def wait_for_imported_track(port, auth_token, secrets_and_paths, timeout=30.0):
    """Wait until TRACK_D1_ID is imported into provenance with 1 file."""
    def import_ready():
        prov_obj, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{vmi.ARTIST_ID}/provenance",
            auth_token,
            secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        cov = prov_obj.get("coverage") or {}
        files = prov_obj.get("files") or []
        if cov.get("covered") == [vmi.TRACK_D1_ID] and len(files) == 1:
            return prov_obj
        return None

    return vb.wait_for(import_ready, timeout=timeout)


def wait_for_transfer_ready(port, auth_token, secrets_and_paths, info_hash, timeout=20.0):
    """Wait until the grabbed transfer is visible in /api/v1/transfers."""
    def transfer_ready():
        tr_resp, _ = vmi.api_bearer(
            port,
            "GET",
            "/api/v1/transfers",
            auth_token,
            secrets_and_paths,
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

    return vb.wait_for(transfer_ready, timeout=timeout)


def assert_imported_single_flac_state(
    port,
    auth_token,
    secrets_and_paths,
    prov,
    info_hash,
    seed_d1,
    sha_d1,
    tags_d1,
    seed_alt,
    sha_alt,
    music_root,
):
    """Verify exact single-FLAC import, wrong-edition isolation, and node statuses."""
    vmi.assert_provenance_state(prov, [vmi.TRACK_D1_ID], [vmi.TRACK_D2_ID, vmi.TRACK_ALT_ID])
    assert (prov["files"][0].get("source_info_hash") or "").lower() == info_hash
    vmi.assert_seeds_and_dest_preserved([(seed_d1, sha_d1, tags_d1)], prov["files"])

    music_files = list_files_under(music_root)
    assert len(music_files) == 1, f"expected 1 imported FLAC, got {len(music_files)}"
    assert vb.sha256_file(music_files[0]) == sha_d1
    assert vb.sha256_file(music_files[0]) != sha_alt, "wrong-edition digest must never be imported"
    assert vb.sha256_file(seed_alt) == sha_alt, "wrong-edition seed file must remain untouched"

    nodes_after, _ = vmi.api_bearer(
        port,
        "GET",
        f"/api/v1/library/{vmi.ARTIST_ID}/nodes",
        auth_token,
        secrets_and_paths,
        route_template="/api/v1/library/{id}/nodes",
    )
    node_statuses = {n["id"]: n["status"] for n in nodes_after}
    assert node_statuses[vmi.TRACK_D1_ID] == "available"
    assert node_statuses[vmi.TRACK_D2_ID] == "wanted"
    assert node_statuses[vmi.TRACK_ALT_ID] == "wanted"
    assert node_statuses[vmi.EDITION_ALT] == "wanted"
    return music_files


def verify_music_acquisition_e2e(binary, ffmpeg_bin):
    with music_acquisition_fixture(binary, ffmpeg_bin) as ctx:
        active_children = ctx["active_children"]
        root = ctx["root"]
        env = ctx["env"]
        cwd = ctx["cwd"]
        db_path = ctx["db_path"]
        port = ctx["port"]
        auth_token = ctx["auth_token"]
        bad_token = ctx["bad_token"]
        lidarr_key = ctx["lidarr_key"]
        music_root = ctx["music_root"]
        staging_dir = ctx["staging_dir"]
        private_secrets_and_paths = ctx["private_secrets_and_paths"]
        auth_secrets_and_paths = ctx["auth_secrets_and_paths"]
        release_title = ctx["release_title"]
        tags_d1 = ctx["tags_d1"]
        seed_d1 = ctx["seed_d1"]
        seed_alt = ctx["seed_alt"]
        sha_d1 = ctx["sha_d1"]
        sha_alt = ctx["sha_alt"]
        info_hash = ctx["info_hash"]
        fixture = ctx["fixture"]

        # 3. Boot daemon with music_catalog, indexers, and bt_external enabled (TV/movies disabled).
        cfg, _ = write_music_acquisition_config(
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
            payload={"node_id": vmi.TRACK_D1_ID, "user_invoked": True},
            route_template="/api/v1/library/{id}/interactive-search",
        )
        vmi.assert_auth_rejected(
            port,
            "POST",
            f"/api/v1/library/{vmi.ARTIST_ID}/grab",
            bad_token,
            auth_secrets_and_paths,
            payload={"node_ids": [vmi.TRACK_D1_ID]},
            route_template="/api/v1/library/{id}/grab",
        )
        vmi.assert_auth_rejected(
            port,
            "GET",
            "/prowlarr/api/v1/history?page=1&pageSize=10",
            bad_token,
            auth_secrets_and_paths,
            route_template="/prowlarr/api/v1/history",
        )
        vmi.assert_auth_rejected(
            port,
            "GET",
            "/prowlarr/api/v1/indexerstats",
            bad_token,
            auth_secrets_and_paths,
            route_template="/prowlarr/api/v1/indexerstats",
        )

        prowlarr_indexers, _ = vmi.api_bearer(
            port,
            "GET",
            "/prowlarr/api/v1/indexer",
            auth_token,
            private_secrets_and_paths,
            route_template="/prowlarr/api/v1/indexer",
        )
        fixture_prowlarr_id = resolve_prowlarr_fixture_indexer_id(prowlarr_indexers, "fixture")
        forbidden_stats_tokens = private_secrets_and_paths + [
            release_title,
            info_hash,
            vmi.ARTIST_TITLE,
            "Shared Theme",
            "http://",
            "https://",
            f":{fixture.port}",
            "fixture",
        ]

        # Verify all seeded catalog node IDs exist before running acquisition contract checks.
        seeded_nodes, _ = assert_api_case(
            "music_seeded_nodes_present",
            port,
            "GET",
            f"/api/v1/library/{vmi.ARTIST_ID}/nodes",
            auth_token,
            private_secrets_and_paths,
            payload=None,
            expected=(200,),
            route_template="/api/v1/library/{id}/nodes",
        )
        seeded_node_ids = {n["id"] for n in seeded_nodes}
        expected_seeded_ids = {
            vmcompat.ALBUM_ID,
            vmi.EDITION_PRIMARY,
            vmi.EDITION_ALT,
            vmi.TRACK_D1_ID,
            vmi.TRACK_D2_ID,
            vmi.TRACK_ALT_ID,
        }
        assert expected_seeded_ids.issubset(seeded_node_ids), (
            "music_seeded_nodes_present: missing expected seeded catalog node IDs"
        )

        # Ambiguous (omitted node_id), invalid parent/empty node_id (403), and missing node_id (404) must fail before any client add.
        for case_name, payload, expected_codes in INTERACTIVE_SEARCH_REJECT_CASES:
            assert_api_case(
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
        assert fixture.add_calls == 0 and not fixture.owner_tags, (
            "ambiguous/invalid/missing search must not dispatch to client"
        )
        empty_hist, _ = vmi.api_bearer(
            port,
            "GET",
            "/prowlarr/api/v1/history?page=1&pageSize=10",
            auth_token,
            private_secrets_and_paths,
            route_template="/prowlarr/api/v1/history",
        )
        assert empty_hist.get("totalRecords") == 0 and empty_hist.get("records") == [], (
            "rejected interactive searches must not record indexer history"
        )
        empty_stats, empty_stats_bytes = vmi.api_bearer(
            port,
            "GET",
            f"/prowlarr/api/v1/indexerstats?protocols=torrent&indexers={fixture_prowlarr_id}",
            auth_token,
            private_secrets_and_paths,
            route_template="/prowlarr/api/v1/indexerstats",
        )
        assert_prowlarr_stats_sanitized(empty_stats, empty_stats_bytes, forbidden_stats_tokens)
        assert empty_stats == {"indexers": [], "userAgents": [], "hosts": []}, (
            "rejected interactive searches must not record indexer stats"
        )
        print("PASS music_interactive_search_ambiguous_rejected", flush=True)

        # 4. Native POST interactive search with explicit Track node_id.
        search, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{vmi.ARTIST_ID}/interactive-search",
            auth_token,
            private_secrets_and_paths,
            payload={"node_id": vmi.TRACK_D1_ID, "user_invoked": True},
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
        assert row.get("target_node_ids") == [vmi.TRACK_D1_ID], (
            f"unexpected target_node_ids: {row.get('target_node_ids')}"
        )
        policy_revision = row.get("policy_revision") or ""
        assert len(policy_revision) == 64 and all(
            ch in "0123456789abcdef" for ch in policy_revision
        ), f"invalid policy_revision: {policy_revision!r}"

        # Stale / missing policy_revision, missing node_ids (404), and invalid/cross-selection node_ids (403) must be rejected before client add.
        for case_name, bad_rev, expected_codes in GRAB_BAD_REVISION_CASES:
            assert_api_case(
                case_name,
                port,
                "POST",
                f"/api/v1/library/{vmi.ARTIST_ID}/grab",
                auth_token,
                private_secrets_and_paths,
                payload={
                    "candidate": row["candidate"],
                    "node_ids": [vmi.TRACK_D1_ID],
                    "policy_revision": bad_rev,
                    "instance_id": "origin",
                },
                expected=expected_codes,
                route_template="/api/v1/library/{id}/grab",
            )
        for case_name, bad_node_ids, expected_codes in GRAB_BAD_NODE_CASES:
            assert_api_case(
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
        assert fixture.add_calls == 0 and not fixture.owner_tags, (
            "stale, invalid, or missing-node grab must not dispatch to client"
        )
        pre_grab_hist, _ = vmi.api_bearer(
            port,
            "GET",
            "/prowlarr/api/v1/history?page=1&pageSize=10",
            auth_token,
            private_secrets_and_paths,
            route_template="/prowlarr/api/v1/history",
        )
        assert pre_grab_hist.get("totalRecords") == 1, (
            f"expected only 1 query row before approved grab, got {pre_grab_hist.get('totalRecords')}"
        )
        assert (pre_grab_hist.get("records") or [{}])[0].get("eventType") == "indexerQuery"
        pre_grab_stats, pre_grab_stats_bytes = vmi.api_bearer(
            port,
            "GET",
            f"/prowlarr/api/v1/indexerstats?protocols=torrent&indexers={fixture_prowlarr_id}",
            auth_token,
            private_secrets_and_paths,
            route_template="/prowlarr/api/v1/indexerstats",
        )
        assert_prowlarr_stats_sanitized(pre_grab_stats, pre_grab_stats_bytes, forbidden_stats_tokens)
        assert (pre_grab_stats.get("indexers") or [{}])[0].get("numberOfQueries") == 1
        assert (pre_grab_stats.get("indexers") or [{}])[0].get("numberOfGrabs") == 0
        assert (pre_grab_stats.get("indexers") or [{}])[0].get("numberOfFailedGrabs") == 0
        print("PASS music_grab_stale_and_invalid_rejected_before_add", flush=True)

        # 5. Approved grab with explicit node_ids and policy_revision -> exactly one client add.
        grab, _ = vmi.api_bearer(
            port,
            "POST",
            f"/api/v1/library/{vmi.ARTIST_ID}/grab",
            auth_token,
            private_secrets_and_paths,
            payload={
                "candidate": row["candidate"],
                "node_ids": [vmi.TRACK_D1_ID],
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
        assert fixture.add_calls == 1 and len(fixture.owner_tags) == 1, (
            f"expected exactly 1 torrents/add, got adds={fixture.add_calls}"
        )
        owner_tag = fixture.owner_tags[0]
        assert owner_tag == f"monarr-{job_id}", "owner tag mismatch"

        # 6. Wait for stub qBittorrent completion and automatic single-FLAC import.
        prov = wait_for_imported_track(port, auth_token, private_secrets_and_paths, timeout=30.0)
        music_files = assert_imported_single_flac_state(
            port,
            auth_token,
            private_secrets_and_paths,
            prov,
            info_hash,
            seed_d1,
            sha_d1,
            tags_d1,
            seed_alt,
            sha_alt,
            music_root,
        )
        ledger_snapshot_before = assert_prowlarr_ledger_snapshot(
            port,
            auth_token,
            private_secrets_and_paths,
            fixture_prowlarr_id,
            info_hash,
            release_title,
            forbidden_stats_tokens,
        )
        print("PASS music_track_grab_and_single_flac_imported", flush=True)

        mf_id = prov["files"][0]["media_file_id"]
        dest_path = prov["files"][0]["path"]

        # 7. Stop daemon, verify SQLite state, restart, and verify idempotent mapping and no duplicates.
        vb.stop_monarr(proc, active_children)
        assert_sqlite_music_acquisition_state(
            db_path,
            info_hash,
            job_id,
            release_title,
            policy_revision,
            mf_id,
            dest_path,
            "before_restart",
        )

        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        wait_for_transfer_ready(port, auth_token, private_secrets_and_paths, info_hash, timeout=20.0)
        time.sleep(1.5)

        prov_after, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{vmi.ARTIST_ID}/provenance",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        vmi.assert_provenance_state(prov_after, [vmi.TRACK_D1_ID], [vmi.TRACK_D2_ID, vmi.TRACK_ALT_ID])
        assert len(prov_after["files"]) == 1
        assert prov_after["files"][0]["media_file_id"] == mf_id
        assert prov_after["files"][0]["path"] == dest_path
        vmi.assert_seeds_and_dest_preserved([(seed_d1, sha_d1, tags_d1)], prov_after["files"])

        music_files_after = list_files_under(music_root)
        assert len(music_files_after) == 1 and music_files_after[0] == music_files[0]
        assert vb.sha256_file(music_files_after[0]) == sha_d1
        assert fixture.add_calls == 1, "no duplicate client add permitted across restart"
        ledger_snapshot_after = assert_prowlarr_ledger_snapshot(
            port,
            auth_token,
            private_secrets_and_paths,
            fixture_prowlarr_id,
            info_hash,
            release_title,
            forbidden_stats_tokens,
        )
        assert ledger_snapshot_after == ledger_snapshot_before, (
            "prowlarr history or indexerstats changed across restart"
        )

        vb.stop_monarr(proc, active_children)
        assert_sqlite_music_acquisition_state(
            db_path,
            info_hash,
            job_id,
            release_title,
            policy_revision,
            mf_id,
            dest_path,
            "after_restart",
        )
        assert list(staging_dir.iterdir()) == [], f"unexpected files in staging: {list(staging_dir.iterdir())}"
        print("PASS music_track_acquisition_post_restart_verified", flush=True)


def verify_music_scheduled_acquisition_e2e(binary, ffmpeg_bin):
    """Verify scheduled automatic monitored track search, music-category grab, import, and reopen idempotence."""
    with music_acquisition_fixture(binary, ffmpeg_bin) as ctx:
        active_children = ctx["active_children"]
        root = ctx["root"]
        env = ctx["env"]
        cwd = ctx["cwd"]
        db_path = ctx["db_path"]
        port = ctx["port"]
        auth_token = ctx["auth_token"]
        lidarr_key = ctx["lidarr_key"]
        music_root = ctx["music_root"]
        staging_dir = ctx["staging_dir"]
        private_secrets_and_paths = ctx["private_secrets_and_paths"]
        auth_secrets_and_paths = ctx["auth_secrets_and_paths"]
        release_title = ctx["release_title"]
        tags_d1 = ctx["tags_d1"]
        seed_d1 = ctx["seed_d1"]
        seed_alt = ctx["seed_alt"]
        sha_d1 = ctx["sha_d1"]
        sha_alt = ctx["sha_alt"]
        info_hash = ctx["info_hash"]
        fixture = ctx["fixture"]

        # Boot daemon with scheduled music automation enabled for the seeded canary artist only.
        cfg, _ = write_music_acquisition_config(
            root,
            port,
            auth_token,
            lidarr_key,
            db_path,
            fixture_port=fixture.port,
            music_enabled=True,
            acquisition_enabled=True,
            music_automation_enabled=True,
            music_automation_dry_run=False,
            music_canary_item_ids=[vmi.ARTIST_ID],
            music_download_category="music",
            music_search_interval_secs=SCHEDULED_SEARCH_INTERVAL_SECS,
        )
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        prowlarr_indexers, _ = vmi.api_bearer(
            port,
            "GET",
            "/prowlarr/api/v1/indexer",
            auth_token,
            private_secrets_and_paths,
            route_template="/prowlarr/api/v1/indexer",
        )
        fixture_prowlarr_id = resolve_prowlarr_fixture_indexer_id(prowlarr_indexers, "fixture")
        forbidden_stats_tokens = private_secrets_and_paths + [
            release_title,
            info_hash,
            vmi.ARTIST_TITLE,
            "Shared Theme",
            "http://",
            "https://",
            f":{fixture.port}",
            "fixture",
        ]

        # Wait for the scheduled cycle to search, add with category="music", and import the approved FLAC.
        try:
            prov = wait_for_imported_track(
                port,
                auth_token,
                private_secrets_and_paths,
                timeout=SCHEDULED_IMPORT_TIMEOUT_SECS,
            )
        except TimeoutError:
            diag = format_scheduled_timeout_diagnostics(
                port,
                auth_token,
                private_secrets_and_paths,
                fixture_prowlarr_id,
                fixture,
            )
            raise TimeoutError(f"scheduled import timed out ({diag})") from None
        assert fixture.add_calls == 1 and len(fixture.owner_tags) == 1, (
            f"expected exactly 1 scheduled torrents/add, got adds={fixture.add_calls}"
        )
        owner_tag = fixture.owner_tags[0]
        assert owner_tag.startswith("monarr-"), f"unexpected owner tag: {owner_tag!r}"
        job_id = owner_tag[len("monarr-"):]
        assert job_id, "missing job_id from scheduled owner tag"
        torrent_row = fixture.torrents.get(info_hash) or {}
        assert torrent_row.get("category") == "music", (
            f"expected music download category, got {torrent_row.get('category')!r}"
        )

        music_files = assert_imported_single_flac_state(
            port,
            auth_token,
            private_secrets_and_paths,
            prov,
            info_hash,
            seed_d1,
            sha_d1,
            tags_d1,
            seed_alt,
            sha_alt,
            music_root,
        )
        scheduled_page_before, _ = assert_prowlarr_ledger_snapshot(
            port,
            auth_token,
            private_secrets_and_paths,
            fixture_prowlarr_id,
            info_hash,
            release_title,
            forbidden_stats_tokens,
            expected_queries=3,
        )
        initial_grab_rec = next(
            r for r in scheduled_page_before["records"] if r.get("eventType") == "releaseGrabbed"
        )
        print("PASS music_scheduled_track_search_add_and_import", flush=True)

        mf_id = prov["files"][0]["media_file_id"]
        dest_path = prov["files"][0]["path"]

        vb.stop_monarr(proc, active_children)
        assert_sqlite_music_acquisition_state(
            db_path,
            info_hash,
            job_id,
            release_title,
            None,
            mf_id,
            dest_path,
            "scheduled_before_restart",
            expected_query_count=3,
            require_policy_revision=False,
            expected_explicit_owner=0,
        )

        # Reopen daemon and allow a genuine 60s scheduled cycle; verify no duplicate add/import.
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)
        reopen_running_at = time.monotonic()
        wait_for_transfer_ready(port, auth_token, private_secrets_and_paths, info_hash, timeout=20.0)
        remaining_settle = SCHEDULED_REOPEN_SETTLE_SECS - (time.monotonic() - reopen_running_at)
        if remaining_settle > 0:
            time.sleep(remaining_settle)

        prov_after, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{vmi.ARTIST_ID}/provenance",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        vmi.assert_provenance_state(prov_after, [vmi.TRACK_D1_ID], [vmi.TRACK_D2_ID, vmi.TRACK_ALT_ID])
        assert len(prov_after["files"]) == 1
        assert prov_after["files"][0]["media_file_id"] == mf_id
        assert prov_after["files"][0]["path"] == dest_path
        vmi.assert_seeds_and_dest_preserved([(seed_d1, sha_d1, tags_d1)], prov_after["files"])

        music_files_after = list_files_under(music_root)
        assert len(music_files_after) == 1 and music_files_after[0] == music_files[0]
        assert vb.sha256_file(music_files_after[0]) == sha_d1
        assert fixture.add_calls == 1, "no duplicate client add permitted on scheduled reopen"
        assert (fixture.torrents.get(info_hash) or {}).get("category") == "music"
        assert_prowlarr_scheduled_reopen_ledger(
            port,
            auth_token,
            private_secrets_and_paths,
            fixture_prowlarr_id,
            info_hash,
            release_title,
            forbidden_stats_tokens,
            min_queries=3,
            initial_grab_rec=initial_grab_rec,
        )

        vb.stop_monarr(proc, active_children)
        assert_sqlite_music_acquisition_state(
            db_path,
            info_hash,
            job_id,
            release_title,
            None,
            mf_id,
            dest_path,
            "scheduled_after_restart",
            require_exact_query_count=False,
            expected_query_count=3,
            require_policy_revision=False,
            expected_explicit_owner=0,
        )
        assert list(staging_dir.iterdir()) == [], f"unexpected files in staging: {list(staging_dir.iterdir())}"
        print("PASS music_scheduled_acquisition_post_restart_verified", flush=True)


def verify_music_acquisition_helpers_regression():
    """Focused offline regression for release title formatting, negative case contracts, and config isolation."""
    title = build_music_release_title(vmi.ARTIST_TITLE, "Shared Theme (Disc 1)")
    assert vmi.ARTIST_TITLE in title
    assert "Shared Theme" in title
    assert "FLAC" in title

    search_cases = {name: (payload, expected) for name, payload, expected in INTERACTIVE_SEARCH_REJECT_CASES}
    assert len(search_cases) == len(INTERACTIVE_SEARCH_REJECT_CASES)
    assert search_cases["music_interactive_search_omitted_node_id"] == ({"user_invoked": True}, (403,))
    assert search_cases["music_interactive_search_invalid_parent_edition_alt"] == (
        {"node_id": vmi.EDITION_ALT, "user_invoked": True},
        (403,),
    )
    assert search_cases["music_interactive_search_empty_node_id"] == (
        {"node_id": "", "user_invoked": True},
        (403,),
    )
    assert search_cases["music_interactive_search_missing_node_id"] == (
        {"node_id": "missing-node", "user_invoked": True},
        (404,),
    )

    grab_rev_cases = {name: expected for name, _, expected in GRAB_BAD_REVISION_CASES}
    assert grab_rev_cases == {
        "music_grab_stale_policy_revision": (403,),
        "music_grab_empty_policy_revision": (400,),
        "music_grab_missing_policy_revision": (400,),
    }

    grab_node_cases = {name: (node_ids, expected) for name, node_ids, expected in GRAB_BAD_NODE_CASES}
    assert grab_node_cases == {
        "music_grab_missing_node_id": (["missing-node"], (404,)),
        "music_grab_invalid_parent_edition_alt": ([vmi.EDITION_ALT], (403,)),
        "music_grab_cross_edition_selection": ([vmi.TRACK_D1_ID, vmi.TRACK_ALT_ID], (403,)),
    }

    with tempfile.TemporaryDirectory(prefix="monarr-music-acq-reg-") as raw_tmp:
        root = Path(raw_tmp).resolve()
        os.chmod(root, 0o700)
        cfg_path, _ = write_music_acquisition_config(
            root,
            port=18080,
            auth_token="test-token",
            lidarr_key="test-lidarr-key",
            db_path=root / "data" / "monarr.db",
            fixture_port=19090,
            music_enabled=True,
            acquisition_enabled=True,
        )
        cfg_text = cfg_path.read_text(encoding="utf-8")
        assert "media_tv=false" in cfg_text
        assert "media_movies=false" in cfg_text
        assert "tv_automation_enabled=false" in cfg_text
        assert "movie_automation_enabled=false" in cfg_text
        assert "music_catalog=true" in cfg_text
        assert "indexers=true" in cfg_text
        assert "bt_external=true" in cfg_text
        assert "auto_import_on_complete=true" in cfg_text
        assert "music_automation_enabled" not in cfg_text

        sched_cfg_path, _ = write_music_acquisition_config(
            root,
            port=18080,
            auth_token="test-token",
            lidarr_key="test-lidarr-key",
            db_path=root / "data" / "monarr.db",
            fixture_port=19090,
            music_enabled=True,
            acquisition_enabled=True,
            music_automation_enabled=True,
            music_automation_dry_run=False,
            music_canary_item_ids=[vmi.ARTIST_ID],
            music_download_category="music",
            music_search_interval_secs=SCHEDULED_SEARCH_INTERVAL_SECS,
        )
        sched_cfg_text = sched_cfg_path.read_text(encoding="utf-8")
        assert "tv_automation_enabled=false" in sched_cfg_text
        assert "movie_automation_enabled=false" in sched_cfg_text
        assert "music_automation_enabled=true" in sched_cfg_text
        assert "music_automation_dry_run=false" in sched_cfg_text
        assert f'music_canary_item_ids=["{vmi.ARTIST_ID}"]' in sched_cfg_text
        assert 'music_download_category="music"' in sched_cfg_text
        assert f"music_search_interval_secs={SCHEDULED_SEARCH_INTERVAL_SECS}" in sched_cfg_text
        assert SCHEDULED_SEARCH_INTERVAL_SECS >= 60
        assert SCHEDULED_IMPORT_TIMEOUT_SECS <= 95.0
        assert SCHEDULED_REOPEN_SETTLE_SECS >= 65.0

        reg_db = root / "reg.db"
        reg_dest = root / "dest.flac"
        reg_dest.write_bytes(b"flac")
        reg_hash = "b" * 40
        reg_job = "job-reg-1"
        reg_title = "Neon Test Artist - Shared Theme [FLAC]"
        with sqlite3.connect(reg_db) as conn:
            conn.executescript(
                """
                CREATE TABLE media_files (id INTEGER PRIMARY KEY, path TEXT, catalog_item_id TEXT, source_info_hash TEXT, superseded INTEGER);
                CREATE TABLE media_file_details (media_file_id INTEGER, node_ids_json TEXT);
                CREATE TABLE torrent_attempts (job_id TEXT, driver TEXT, instance_id TEXT, info_hash TEXT, explicit_owner INTEGER, accepted_at TEXT, ended_at TEXT);
                CREATE TABLE transfer_bindings (id TEXT, info_hash TEXT, indexer_id TEXT, catalog_item_id TEXT, release_title TEXT, state TEXT, attempt_id TEXT);
                CREATE TABLE grab_history (info_hash TEXT, catalog_item_id TEXT, release_title TEXT, indexer_id TEXT, outcome TEXT);
                CREATE TABLE indexer_history (id INTEGER PRIMARY KEY, event_type INTEGER, indexer_id TEXT, successful INTEGER, download_id TEXT, title TEXT);
                """
            )
            conn.execute(
                "INSERT INTO media_files VALUES (1, ?, ?, ?, 0)",
                (str(reg_dest), vmi.ARTIST_ID, reg_hash),
            )
            conn.execute("INSERT INTO media_file_details VALUES (1, ?)", (f'["{vmi.TRACK_D1_ID}"]',))
            conn.execute(
                "INSERT INTO torrent_attempts VALUES (?, 'qbittorrent', 'origin', ?, 1, '2026-01-01T00:00:00Z', NULL)",
                (reg_job, reg_hash),
            )
            conn.execute(
                "INSERT INTO transfer_bindings VALUES (?, ?, 'fixture', ?, ?, 'seeding', ?)",
                (reg_job, reg_hash, vmi.ARTIST_ID, reg_title, reg_job),
            )
            conn.execute(
                "INSERT INTO grab_history VALUES (?, ?, ?, 'fixture', 'snatched')",
                (reg_hash, vmi.ARTIST_ID, reg_title),
            )
            conn.execute("INSERT INTO indexer_history VALUES (1, 2, 'fixture', 1, '', '')")
            conn.execute(
                "INSERT INTO indexer_history VALUES (2, 1, 'fixture', 1, ?, ?)",
                (reg_hash, reg_title),
            )
        assert_sqlite_music_acquisition_state(
            reg_db, reg_hash, reg_job, reg_title, "rev-1", 1, str(reg_dest), "reg_manual"
        )
        try:
            assert_sqlite_music_acquisition_state(
                reg_db,
                reg_hash,
                reg_job,
                reg_title,
                None,
                1,
                str(reg_dest),
                "reg_manual_expect_implicit",
                require_policy_revision=False,
                expected_explicit_owner=0,
            )
        except AssertionError:
            pass
        else:
            raise AssertionError("expected expected_explicit_owner=0 to reject explicit_owner=1")
        with sqlite3.connect(reg_db) as conn:
            conn.execute("UPDATE torrent_attempts SET explicit_owner = 0 WHERE job_id = ?", (reg_job,))
        assert_sqlite_music_acquisition_state(
            reg_db,
            reg_hash,
            reg_job,
            reg_title,
            None,
            1,
            str(reg_dest),
            "reg_scheduled",
            require_policy_revision=False,
            expected_explicit_owner=0,
        )
        try:
            assert_sqlite_music_acquisition_state(
                reg_db, reg_hash, reg_job, reg_title, "rev-1", 1, str(reg_dest), "reg_scheduled_expect_pinned"
            )
        except AssertionError:
            pass
        else:
            raise AssertionError("expected default expected_explicit_owner=1 to reject explicit_owner=0")

    default_args = parse_args(["--binary", "/tmp/monarr"])
    assert default_args.binary == "/tmp/monarr" and default_args.scheduled is False
    sched_args = parse_args(["--binary", "/tmp/monarr", "--scheduled"])
    assert sched_args.binary == "/tmp/monarr" and sched_args.scheduled is True

    resolved_id = resolve_prowlarr_fixture_indexer_id(
        [{"id": 42, "monarrId": "fixture", "name": "Loopback Music Torznab"}],
        "fixture",
    )
    assert resolved_id == 42

    clean_stats = {
        "indexers": [
            {
                "indexerId": 42,
                "indexerName": "Loopback Music Torznab",
                "numberOfQueries": 1,
                "numberOfGrabs": 1,
                "numberOfFailedQueries": 0,
                "numberOfFailedGrabs": 0,
            }
        ],
        "userAgents": [{"userAgent": "", "numberOfQueries": 1, "numberOfGrabs": 1}],
        "hosts": [{"host": "", "numberOfQueries": 1, "numberOfGrabs": 1}],
    }
    assert_prowlarr_stats_sanitized(
        clean_stats,
        json.dumps(clean_stats).encode("utf-8"),
        ["secret-tok", "0" * 40, "Neon Test Artist - Shared Theme [FLAC]", "http://", "fixture"],
    )
    assert extract_prowlarr_query_count(clean_stats, 42) == 1
    assert extract_prowlarr_query_count({"indexers": []}, 42) == 0
    for bad_token in ("0" * 40, "Neon Test Artist - Shared Theme [FLAC]", "http://127.0.0.1", "fixture"):
        leaked = json.dumps({"indexers": [{"indexerName": bad_token}]}).encode("utf-8")
        try:
            assert_prowlarr_stats_sanitized(json.loads(leaked), leaked, [bad_token])
        except AssertionError:
            pass
        else:
            raise AssertionError(f"expected stats leak check to reject {bad_token!r}")

    reg_hash = "a" * 40
    reg_title = "Neon Test Artist - Shared Theme (Disc 1) [FLAC]"
    manual_records = [
        {
            "id": 2,
            "eventType": "releaseGrabbed",
            "successful": True,
            "indexerId": 42,
            "downloadId": reg_hash,
            "data": {"grabTitle": reg_title},
        },
        {
            "id": 1,
            "eventType": "indexerQuery",
            "successful": True,
            "indexerId": 42,
            "data": {"queryResults": "1"},
        },
    ]
    grab_manual, queries_manual = validate_prowlarr_history_page(
        manual_records,
        2,
        42,
        reg_hash,
        reg_title,
        expected_queries=1,
        require_exact_queries=True,
    )
    assert grab_manual["id"] == 2 and len(queries_manual) == 1

    scheduled_records = [
        {"id": 4, "eventType": "indexerQuery", "successful": True, "indexerId": 42, "data": {"queryResults": "1"}},
        {"id": 3, "eventType": "indexerQuery", "successful": True, "indexerId": 42, "data": {"queryResults": "1"}},
        {
            "id": 2,
            "eventType": "releaseGrabbed",
            "successful": True,
            "indexerId": 42,
            "downloadId": reg_hash,
            "data": {"grabTitle": reg_title},
        },
        {"id": 1, "eventType": "indexerQuery", "successful": True, "indexerId": 42, "data": {"queryResults": "1"}},
    ]
    grab_sched, queries_sched = validate_prowlarr_history_page(
        scheduled_records,
        4,
        42,
        reg_hash,
        reg_title,
        expected_queries=3,
        require_exact_queries=True,
    )
    assert grab_sched["id"] == 2 and len(queries_sched) == 3

    reopen_records = [
        {"id": 6, "eventType": "indexerQuery", "successful": True, "indexerId": 42, "data": {"queryResults": "1"}},
        {"id": 5, "eventType": "indexerQuery", "successful": True, "indexerId": 42, "data": {"queryResults": "1"}},
    ] + scheduled_records
    _, queries_reopen = validate_prowlarr_history_page(
        reopen_records,
        6,
        42,
        reg_hash,
        reg_title,
        expected_queries=3,
        require_exact_queries=False,
    )
    assert len(queries_reopen) == 5

    dup_grab_records = scheduled_records + [
        {
            "id": 5,
            "eventType": "releaseGrabbed",
            "successful": True,
            "indexerId": 42,
            "downloadId": reg_hash,
            "data": {"grabTitle": reg_title},
        }
    ]
    for bad_records, bad_total, bad_expected_queries in (
        (dup_grab_records, 5, 3),
        ([dict(scheduled_records[0], id=1)] + scheduled_records[1:], 4, 3),
        ([dict(scheduled_records[0], data={"queryResults": "0"})] + scheduled_records[1:], 4, 3),
        (scheduled_records[1:], 3, 3),
    ):
        try:
            validate_prowlarr_history_page(
                bad_records,
                bad_total,
                42,
                reg_hash,
                reg_title,
                expected_queries=bad_expected_queries,
                require_exact_queries=True,
            )
        except AssertionError:
            pass
        else:
            raise AssertionError("expected validate_prowlarr_history_page to reject invalid history records")


def main(argv=None):
    args = parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    ffmpeg_bin = vmi.require_ffmpeg()
    os.umask(0o077)
    verify_music_acquisition_helpers_regression()
    if args.scheduled:
        verify_music_scheduled_acquisition_e2e(binary, ffmpeg_bin)
        print("PASS all_music_scheduled_acquisition_e2e_checks", flush=True)
    else:
        verify_music_acquisition_e2e(binary, ffmpeg_bin)
        print("PASS all_music_acquisition_e2e_checks", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
