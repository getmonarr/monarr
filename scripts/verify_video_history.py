#!/usr/bin/env python3
"""Offline P07 TV+movie native video history verification driver.

Stdlib-only local verification for /sonarr/api/v3/history/{since,series} and
/radarr/api/v3/history/{since,movie} using synthetic SQLite catalog/history rows.

Usage:
    python3 scripts/verify_video_history.py --binary /absolute/path/to/monarr
"""

import json
import os
import secrets
import sqlite3
import sys
import tempfile
from pathlib import Path
from urllib.parse import quote

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as helper

OUTCOME_CASES = [
    ("gh-01", "snatched", "grabbed", "2026-12-01T10:00:00Z"),
    ("gh-02", "grabbed", "grabbed", "2026-12-01T10:05:00Z"),
    ("gh-03", "imported", "downloadFolderImported", "2026-12-01T10:10:00Z"),
    ("gh-04", "failed", "downloadFailed", "2026-12-01T10:15:00Z"),
    ("gh-05", "blocklisted", "downloadIgnored", "2026-12-01T10:20:00Z"),
    ("gh-06", "ignored", "downloadIgnored", "2026-12-01T10:25:00Z"),
    ("gh-07", "other_custom", "unknown", "2026-12-01T10:30:00Z"),
]


def assert_status(port, path, api_key, expected_status, secrets_and_paths):
    headers = {"X-Api-Key": api_key} if api_key is not None else {}
    status, data, _ = helper.raw_http(port, "GET", path, headers=headers)
    assert status == expected_status, f"GET {path} -> {status}, expected {expected_status}"
    helper.assert_no_leaks(data, secrets_and_paths)
    return data


def seed_database(db_path, root_dir, domain):
    helper.assert_no_sqlite_sidecars(db_path, context="stopped database before seed")
    now = "2026-12-01T00:00:00Z"
    tv_root = str(root_dir / "tv" / "Severance")
    mv_root = str(root_dir / "movies" / "The Matrix (1999)")
    conn = sqlite3.connect(os.fspath(db_path))
    try:
        conn.execute(
            "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at) "
            "VALUES (?, 'tv', 'Severance', 2022, 'tvdb:371980', 1, 'default', ?, 'wanted', ?, ?, ?)",
            ("sonarr:101", tv_root, json.dumps({"tvdb_id": 371980, "sonarr_id": 101}), now, now),
        )
        conn.execute(
            "INSERT INTO catalog_items (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at) "
            "VALUES (?, 'movie', 'The Matrix', 1999, 'tmdb:603', 1, 'default', ?, 'wanted', ?, ?, ?)",
            ("radarr:603", mv_root, json.dumps({"tmdb_id": 603, "imdb_id": "tt0133093"}), now, now),
        )
        for nid, season, ep, ep_title in (
            ("sonarr:101:s01e01", 1, 1, "Good News About Hell"),
            ("sonarr:101:s02e01", 2, 1, "Hello Ms Cobel"),
        ):
            conn.execute(
                "INSERT INTO catalog_nodes (id, catalog_item_id, node_kind, index_number, secondary_index, title, monitored, status, cutoff_met, domain_meta_json, created_at, updated_at) "
                "VALUES (?, 'sonarr:101', 'episode', ?, ?, ?, 1, 'wanted', 0, '{}', ?, ?)",
                (nid, season, ep, ep_title, now, now),
            )

        target_item = "sonarr:101" if domain == "sonarr" else "radarr:603"
        cross_item = "radarr:603" if domain == "sonarr" else "sonarr:101"
        node_s1 = "sonarr:101:s01e01" if domain == "sonarr" else None
        node_s2 = "sonarr:101:s02e01" if domain == "sonarr" else None

        for gid, outcome, _, ts in OUTCOME_CASES:
            nid = node_s1 if (domain == "sonarr" and gid != "gh-07") else node_s2
            title = (
                f"Severance.S0{'2' if gid == 'gh-07' else '1'}E01.1080p.WEB-DL-{gid}"
                if domain == "sonarr"
                else f"The.Matrix.1999.1080p.BluRay-{gid}"
            )
            conn.execute(
                "INSERT INTO grab_history (id, indexer_id, catalog_item_id, node_id, info_hash, release_title, score, outcome, reason, created_at) "
                "VALUES (?, 'idx-1', ?, ?, ?, ?, 100, ?, NULL, ?)",
                (gid, target_item, nid, f"deadbeef{gid.replace('-', '')}", title, outcome, ts),
            )

        # Mixed-offset identical UTC instant (12:00:00Z == 14:00:00+02:00) for tiebreak test.
        for gid, ts in (("tie-b", "2026-12-01T12:00:00Z"), ("tie-a", "2026-12-01T14:00:00+02:00")):
            title = (
                f"Severance.S02E01.1080p.WEB-DL-{gid}"
                if domain == "sonarr"
                else f"The.Matrix.1999.1080p.BluRay-{gid}"
            )
            conn.execute(
                "INSERT INTO grab_history (id, indexer_id, catalog_item_id, node_id, info_hash, release_title, score, outcome, reason, created_at) "
                "VALUES (?, 'idx-1', ?, ?, ?, ?, 100, 'grabbed', NULL, ?)",
                (gid, target_item, node_s2, f"cafebabe{gid.replace('-', '')}", title, ts),
            )

        # Cross-domain row that must never leak into the active domain's history.
        conn.execute(
            "INSERT INTO grab_history (id, indexer_id, catalog_item_id, node_id, info_hash, release_title, score, outcome, reason, created_at) "
            "VALUES ('cross-1', 'idx-1', ?, NULL, '00001111', 'CrossDomain.Release.1080p', 50, 'grabbed', NULL, '2026-12-01T13:00:00Z')",
            (cross_item,),
        )
        conn.commit()
    finally:
        conn.close()
    helper.assert_no_sqlite_sidecars(db_path, context="stopped database after seed")


def extract_gid(source_title):
    parts = source_title.rsplit("-", 2)
    assert len(parts) == 3 and parts[1] and parts[2], f"unexpected sourceTitle suffix: {source_title!r}"
    return f"{parts[1]}-{parts[2]}"


def check_row_shape(rows, domain, expected_item_id):
    assert isinstance(rows, list)
    id_key = "seriesId" if domain == "sonarr" else "movieId"
    for row in rows:
        assert isinstance(row.get("id"), int) and row["id"] > 0
        assert isinstance(row.get("sourceTitle"), str) and row["sourceTitle"]
        assert isinstance(row.get("date"), str) and row["date"]
        assert isinstance(row.get("eventType"), str) and row["eventType"]
        assert isinstance(row.get("quality"), dict)
        assert row.get(id_key) == expected_item_id
        assert "CrossDomain" not in row["sourceTitle"]
        if domain == "sonarr":
            assert isinstance(row.get("episodeId"), int) and row["episodeId"] > 0
            assert "movieId" not in row
        else:
            assert "seriesId" not in row and "episodeId" not in row


def verify_domain(binary, domain):
    base = f"/{domain}/api/v3"
    item_route = "series" if domain == "sonarr" else "movie"
    item_param = "seriesId" if domain == "sonarr" else "movieId"
    include_param = "includeSeries" if domain == "sonarr" else "includeMovie"
    include_key = "series" if domain == "sonarr" else "movie"
    active_children = []
    root = Path(tempfile.mkdtemp(prefix=f"monarr-vh-{domain}-")).resolve()
    os.chmod(root, 0o700)

    try:
        home_dir, tmp_dir, cwd_dir = root / "home", root / "tmp", root / "cwd"
        for d in (home_dir, tmp_dir, cwd_dir):
            d.mkdir(mode=0o700)
        env = helper.private_env(tmp_dir, home_dir)
        db_path = root / "data" / "monarr.db"
        auth_token, compat_key = secrets.token_hex(32), secrets.token_hex(24)
        bad_key = secrets.token_hex(24)
        secrets_list = [auth_token, compat_key, str(db_path), str(home_dir), str(tmp_dir)]

        # 1. Boot once to initialize schema/migrations, stop cleanly, then seed SQLite.
        port1 = helper.free_loopback_port()
        cfg = helper.write_profile_config(root, domain, port1, auth_token, compat_key, db_path)
        proc = helper.boot_monarr(binary, cfg, port1, env, cwd_dir, active_children)
        helper.stop_monarr(proc, active_children)
        seed_database(db_path, root, domain)

        # 2. Boot with seeded DB and resolve mapped item ID from existing catalog endpoint.
        port2 = helper.free_loopback_port()
        cfg = helper.write_profile_config(root, domain, port2, auth_token, compat_key, db_path)
        proc = helper.boot_monarr(binary, cfg, port2, env, cwd_dir, active_children)

        catalog, _ = helper.api_json(port2, "GET", f"{base}/{item_route}", compat_key, secrets_list)
        expected_title = "Severance" if domain == "sonarr" else "The Matrix"
        matched = [x for x in catalog if x.get("title") == expected_title]
        assert len(matched) == 1, f"expected single {expected_title} row, got {catalog}"
        item_id = matched[0]["id"]

        # 3. Auth denial (missing & wrong key) on both routes.
        for path in (
            f"{base}/history/since?date=2026-12-01T00:00:00Z",
            f"{base}/history/{item_route}?{item_param}={item_id}",
        ):
            assert_status(port2, path, None, 401, secrets_list)
            assert_status(port2, path, bad_key, 401, secrets_list)

        # 4. All 7 outcome mappings & eventType filtering.
        since_all, _ = helper.api_json(
            port2, "GET", f"{base}/history/since?date=2026-12-01T00:00:00Z", compat_key, secrets_list
        )
        check_row_shape(since_all, domain, item_id)
        assert len(since_all) == 9, f"expected 9 rows, got {len(since_all)}"
        by_suffix = {extract_gid(r["sourceTitle"]): r["eventType"] for r in since_all}
        for gid, _, expected_et, _ in OUTCOME_CASES:
            assert by_suffix[gid] == expected_et, f"{gid}: {by_suffix[gid]} != {expected_et}"

        for expected_et in ("grabbed", "downloadFolderImported", "downloadFailed", "downloadIgnored", "unknown"):
            et_rows, _ = helper.api_json(
                port2,
                "GET",
                f"{base}/history/{item_route}?{item_param}={item_id}&eventType={expected_et}",
                compat_key,
                secrets_list,
            )
            assert et_rows and all(r["eventType"] == expected_et for r in et_rows)

        # 5. Mixed-offset same-instant ordering (asc on /since, desc on /series|/movie).
        assert [extract_gid(r["sourceTitle"]) for r in since_all[-2:]] == ["tie-a", "tie-b"]
        item_all, _ = helper.api_json(
            port2, "GET", f"{base}/history/{item_route}?{item_param}={item_id}", compat_key, secrets_list
        )
        check_row_shape(item_all, domain, item_id)
        assert [extract_gid(r["sourceTitle"]) for r in item_all[:2]] == ["tie-b", "tie-a"]

        # 6. Date filter (with non-UTC offset) and season filter (TV only).
        since_cut, _ = helper.api_json(
            port2,
            "GET",
            f"{base}/history/since?date={quote('2026-12-01T14:00:00+02:00')}",
            compat_key,
            secrets_list,
        )
        assert [extract_gid(r["sourceTitle"]) for r in since_cut] == ["tie-a", "tie-b"]
        if domain == "sonarr":
            s1, _ = helper.api_json(
                port2, "GET", f"{base}/history/series?seriesId={item_id}&seasonNumber=1", compat_key, secrets_list
            )
            s2, _ = helper.api_json(
                port2, "GET", f"{base}/history/series?seriesId={item_id}&seasonNumber=2", compat_key, secrets_list
            )
            assert len(s1) == 6 and all("S01E01" in r["sourceTitle"] for r in s1)
            assert len(s2) == 3 and all("S02E01" in r["sourceTitle"] for r in s2)

        # 7. Include flags.
        inc_on, _ = helper.api_json(
            port2,
            "GET",
            f"{base}/history/{item_route}?{item_param}={item_id}&{include_param}=true"
            + ("&includeEpisode=true" if domain == "sonarr" else ""),
            compat_key,
            secrets_list,
        )
        assert inc_on[0][include_key]["id"] == item_id
        assert include_key not in item_all[0]
        if domain == "sonarr":
            assert inc_on[0]["episode"]["seriesId"] == item_id
            assert "episode" not in item_all[0]

        # 8. Wrong ID (404), cross-domain ID (404), and malformed/duplicate/cross-domain params (400).
        cross_id = 603 if domain == "sonarr" else 101
        assert_status(port2, f"{base}/history/{item_route}?{item_param}=9999999", compat_key, 404, secrets_list)
        assert_status(port2, f"{base}/history/{item_route}?{item_param}={cross_id}", compat_key, 404, secrets_list)

        bad_queries = [
            f"{base}/history/since",
            f"{base}/history/since?date=not-a-date",
            f"{base}/history/since?date=2026-12-01T00:00:00Z&date=2026-12-01T00:00:00Z",
            f"{base}/history/since?date=2026-12-01T00:00:00Z&unknown=1",
            f"{base}/history/since?date=2026-12-01T00:00:00Z&{item_param}={item_id}",
            f"{base}/history/since?date=%ZZ",
            f"{base}/history/{item_route}",
            f"{base}/history/{item_route}?{item_param}=0",
            f"{base}/history/{item_route}?{item_param}={item_id}&{item_param}={item_id}",
            f"{base}/history/{item_route}?{item_param}={item_id}&date=2026-12-01T00:00:00Z",
            f"{base}/history/{item_route}?{item_param}={item_id}&eventType=bogus",
            f"{base}/history/{item_route}?{item_param}={item_id}&{include_param}=yes",
        ]
        if domain == "sonarr":
            bad_queries.extend([
                f"{base}/history/since?date=2026-12-01T00:00:00Z&seasonNumber=1",
                f"{base}/history/series?seriesId={item_id}&seasonNumber=-1",
                f"{base}/history/series?seriesId={item_id}&includeMovie=true",
                f"{base}/history/series?movieId=603",
                f"{base}/history/since?date=2026-12-01T00:00:00Z&eventType=movieFolderImported",
            ])
        else:
            bad_queries.extend([
                f"{base}/history/movie?movieId={item_id}&seasonNumber=1",
                f"{base}/history/movie?movieId={item_id}&includeSeries=true",
                f"{base}/history/movie?movieId={item_id}&includeEpisode=true",
                f"{base}/history/movie?seriesId=101",
                f"{base}/history/since?date=2026-12-01T00:00:00Z&eventType=episodeFileDeleted",
            ])
        for bad in bad_queries:
            assert_status(port2, bad, compat_key, 400, secrets_list)

        # 9. Reopen and compare.
        helper.stop_monarr(proc, active_children)
        helper.assert_no_sqlite_sidecars(db_path, context="after stop before reopen")
        port3 = helper.free_loopback_port()
        cfg = helper.write_profile_config(root, domain, port3, auth_token, compat_key, db_path)
        proc = helper.boot_monarr(binary, cfg, port3, env, cwd_dir, active_children)

        since_reopen, _ = helper.api_json(
            port3, "GET", f"{base}/history/since?date=2026-12-01T00:00:00Z", compat_key, secrets_list
        )
        item_reopen, _ = helper.api_json(
            port3, "GET", f"{base}/history/{item_route}?{item_param}={item_id}", compat_key, secrets_list
        )
        assert since_reopen == since_all, "since history changed across reopen"
        assert item_reopen == item_all, "item history changed across reopen"
        helper.stop_monarr(proc, active_children)
        print(f"PASS domain={domain} routes=since,{item_route} rows={len(since_all)}", flush=True)
    finally:
        for child in list(active_children):
            try:
                helper.stop_monarr(child, active_children)
            except Exception:
                pass
        helper.cleanup_tempdir(root)


def check_extract_gid():
    assert extract_gid("Severance.S01E01.1080p.WEB-DL-gh-01") == "gh-01"
    assert extract_gid("The.Matrix.1999.1080p.BluRay-tie-a") == "tie-a"
    assert extract_gid("Severance.S02E01.1080p.WEB-DL-tie-b") == "tie-b"


def main(argv=None):
    check_extract_gid()
    args = helper.parse_args(argv)
    binary = helper.validate_environment(args.binary)
    os.umask(0o077)
    for domain in ("sonarr", "radarr"):
        verify_domain(binary, domain)
    print("PASS all_domains=sonarr,radarr routes=4", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = helper.redacted_excepthook
    raise SystemExit(main())
