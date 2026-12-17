#!/usr/bin/env python3
"""Offline P10-E synthetic Lidarr v1 compatibility verification driver.

Stdlib-only local black-box verification for Monarr's `/lidarr/api/v1`
compatibility surface with native `music_catalog` enabled: read-only catalog
endpoints, dedicated `X-Api-Key` authentication, edition/release projection,
missing-file counts, mutation rejection, stable numeric IDs across daemon
restart, disabled-by-default `RescanFolders` command surface, and opt-in
`RescanFolders` execution including local drop-reply `Idempotency-Key` retry.

Usage:
    python3 scripts/verify_music_compat.py --binary /absolute/path/to/monarr
"""

import http.client
import json
import os
import secrets
import shutil
import sqlite3
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_music_catalog as vmc
import verify_music_import as vmi

ALBUM_ID = "music-album-1"
ALBUM_TITLE = "Neon Synthetic Album"
MUTATION_METHODS = ("POST", "PUT", "PATCH", "DELETE")
LIDARR_ENDPOINTS = ("artist", "album", "track", "trackfile")


def write_lidarr_compat_config(
    profile_root,
    port,
    auth_token,
    lidarr_key,
    db_path,
    music_enabled=True,
    lidarr_enabled=True,
    lidarr_rescan_enabled=False,
):
    """Write a music-only Monarr config with dedicated Lidarr compat settings."""
    cfg_path, dirs = vmc.write_music_config(
        profile_root, port, auth_token, db_path, music_enabled=music_enabled
    )
    text = cfg_path.read_text(encoding="utf-8")
    anchor = "enable_radarr_compat=false\n"
    assert anchor in text, "expected enable_radarr_compat=false in base music config"
    compat_block = (
        f"{anchor}"
        f"enable_lidarr_compat={str(lidarr_enabled).lower()}\n"
        f'lidarr_compat_api_key="{lidarr_key}"\n'
    )
    if lidarr_rescan_enabled:
        compat_block += "enable_lidarr_rescan=true\n"
    cfg_path.write_text(text.replace(anchor, compat_block, 1), encoding="utf-8")
    os.chmod(cfg_path, 0o600)
    return cfg_path, dirs


def seed_synthetic_lidarr_catalog(db_path, music_root):
    """Extend the synthetic music seed with an album parent for both editions."""
    vmi.seed_synthetic_music_catalog(db_path, music_root)
    vb.assert_no_sqlite_sidecars(db_path, context="before lidarr album link seed")
    now = "2026-01-01T00:00:00Z"
    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute("PRAGMA foreign_keys = ON")
        conn.execute(
            """
            INSERT INTO catalog_nodes (
                id, catalog_item_id, parent_node_id, node_kind,
                index_number, secondary_index, title, monitored,
                air_or_release_at, status, cutoff_met, domain_meta_json,
                created_at, updated_at
            ) VALUES (?, ?, NULL, 'album', 1, NULL, ?, 1, ?, 'wanted', 0, ?, ?, ?)
            """,
            (
                ALBUM_ID,
                vmi.ARTIST_ID,
                ALBUM_TITLE,
                "2024-06-01T00:00:00Z",
                json.dumps({"album_type": "Album"}),
                now,
                now,
            ),
        )
        conn.execute(
            """
            UPDATE catalog_nodes
               SET parent_node_id = ?
             WHERE catalog_item_id = ?
               AND node_kind = 'edition'
            """,
            (ALBUM_ID, vmi.ARTIST_ID),
        )
        conn.commit()
    finally:
        conn.close()
    vb.assert_no_sqlite_sidecars(db_path, context="after lidarr album link seed")


def lidarr_request(
    port,
    method,
    path,
    api_key,
    secrets_and_paths,
    expected=(200,),
    headers=None,
    body=None,
    route_template=None,
):
    """Send a request to `/lidarr/...` and verify status and leak-free body."""
    safe_route = vmi._safe_route_template(path, route_template)
    req_headers = dict(headers or {})
    if api_key is not None:
        req_headers["X-Api-Key"] = api_key
    status, data, resp_headers = vb.raw_http(
        port, method, path, body=body, headers=req_headers
    )
    if status not in expected:
        msg = vmi.format_http_failure(method, safe_route, status, expected)
        print(msg, flush=True)
        raise AssertionError(msg)
    vb.assert_no_leaks(data, secrets_and_paths)
    parsed = json.loads(data.decode("utf-8")) if data else None
    return status, parsed, resp_headers


def assert_lidarr_auth_and_methods(
    port,
    lidarr_key,
    bad_key,
    admin_token,
    secrets_and_paths,
    positive_secrets_and_paths,
):
    """Verify X-Api-Key-only auth, query/bearer rejection, and read-only enforcement."""

    def positive_control(base_path):
        lidarr_request(
            port,
            "GET",
            base_path,
            api_key=lidarr_key,
            secrets_and_paths=positive_secrets_and_paths,
            expected=(200,),
            route_template=base_path,
        )

    def assert_denied_group(base_path, probes):
        for path, api_key, headers, route_template in probes:
            lidarr_request(
                port,
                "GET",
                path,
                api_key=api_key,
                headers=headers,
                secrets_and_paths=secrets_and_paths,
                expected=(401,),
                route_template=route_template,
            )
        # Reset consecutive auth-failure rate-limit state with a valid GET on the same endpoint.
        positive_control(base_path)

    for resource in LIDARR_ENDPOINTS:
        base_path = f"/lidarr/api/v1/{resource}"

        # Missing credentials, wrong X-Api-Key, and native admin Bearer token as X-Api-Key -> 401/403
        assert_denied_group(
            base_path,
            [
                (base_path, None, None, base_path),
                (base_path, bad_key, None, base_path),
                (base_path, admin_token, None, base_path),
            ],
        )

        # Bearer auth (both admin token and lidarr key) -> 401/403
        assert_denied_group(
            base_path,
            [
                (base_path, None, {"Authorization": f"Bearer {admin_token}"}, base_path),
                (base_path, None, {"Authorization": f"Bearer {lidarr_key}"}, base_path),
            ],
        )

        # Query-string credentials -> 401/403 (even when X-Api-Key header is also set)
        for q_param in ("apikey", "api_key", "x-api-key", "token"):
            q_path = f"{base_path}?{q_param}={lidarr_key}"
            q_route = f"{base_path}?{q_param}=<redacted>"
            assert_denied_group(
                base_path,
                [
                    (q_path, None, None, q_route),
                    (q_path, lidarr_key, None, q_route),
                ],
            )

        # Mutations must be rejected (405 Method Not Allowed with Allow: GET)
        for method in MUTATION_METHODS:
            body = b"{}" if method in ("POST", "PUT", "PATCH") else None
            headers = {"Content-Type": "application/json"} if body is not None else {}
            _, _, resp_headers = lidarr_request(
                port,
                method,
                base_path,
                api_key=lidarr_key,
                headers=headers,
                body=body,
                secrets_and_paths=secrets_and_paths,
                expected=(405,),
                route_template=base_path,
            )
            assert resp_headers.get("allow") == "GET", (
                f"expected Allow: GET on {method} {base_path}, got {resp_headers.get('allow')}"
            )

    print("PASS lidarr_compat_auth_and_readonly_enforced", flush=True)


def assert_lidarr_catalog_snapshot(port, lidarr_key, secrets_and_paths, music_root):
    """Verify artist, album, editions/releases, track occurrences, missing counts, and filters."""
    _, artists, _ = lidarr_request(
        port, "GET", "/lidarr/api/v1/artist", lidarr_key, secrets_and_paths
    )
    assert isinstance(artists, list) and len(artists) == 1, (
        f"expected 1 artist, got {len(artists) if isinstance(artists, list) else type(artists).__name__}"
    )
    artist = artists[0]
    artist_id = artist["id"]
    assert isinstance(artist_id, int) and artist_id > 0
    assert artist["artistName"] == vmi.ARTIST_TITLE
    assert artist["monitored"] is True

    artist_path = artist.get("path")
    assert isinstance(artist_path, str) and artist_path, "expected non-empty artist path"
    resolved_music_root = Path(music_root).resolve()
    resolved_artist_path = Path(artist_path).resolve()
    assert (
        resolved_artist_path == resolved_music_root
        or resolved_music_root in resolved_artist_path.parents
    ), "artist path outside authorized media root"
    root_folder_path = artist.get("rootFolderPath")
    if root_folder_path is not None:
        resolved_root_folder = Path(root_folder_path).resolve()
        assert (
            resolved_root_folder == resolved_music_root
            or resolved_music_root in resolved_root_folder.parents
        ), "artist rootFolderPath outside authorized media root"

    artist_stats = artist["statistics"]
    assert artist_stats["albumCount"] == 1
    assert artist_stats["trackCount"] == 3
    assert artist_stats["totalTrackCount"] == 3
    assert artist_stats["trackFileCount"] == 0
    assert artist_stats["sizeOnDisk"] == 0
    assert artist_stats["percentOfTracks"] == 0.0

    _, artist_detail, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/artist/{artist_id}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/artist/{id}",
    )
    assert artist_detail == artist
    lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/artist/999999",
        lidarr_key,
        secrets_and_paths,
        expected=(404,),
        route_template="/lidarr/api/v1/artist/{id}",
    )

    # Album list, artistId filter, detail, and two editions in .releases
    _, albums, _ = lidarr_request(
        port, "GET", "/lidarr/api/v1/album", lidarr_key, secrets_and_paths
    )
    assert isinstance(albums, list) and len(albums) == 1, f"expected 1 album, got {albums}"
    album = albums[0]
    album_id = album["id"]
    assert isinstance(album_id, int) and album_id > 0
    assert album["artistId"] == artist_id
    assert album["title"] == ALBUM_TITLE
    assert album["monitored"] is True

    album_stats = album["statistics"]
    assert album_stats["trackCount"] == 3
    assert album_stats["totalTrackCount"] == 3
    assert album_stats["trackFileCount"] == 0
    assert album_stats["sizeOnDisk"] == 0
    assert album_stats["percentOfTracks"] == 0.0

    releases = album.get("releases")
    assert isinstance(releases, list) and len(releases) == 2, f"expected 2 releases, got {releases}"
    by_rel_title = {r["title"]: r for r in releases}
    assert set(by_rel_title) == {"Deluxe Edition", "Standard Edition"}

    deluxe_rel = by_rel_title["Deluxe Edition"]
    std_rel = by_rel_title["Standard Edition"]
    deluxe_rel_id = deluxe_rel["id"]
    std_rel_id = std_rel["id"]
    assert isinstance(deluxe_rel_id, int) and deluxe_rel_id > 0
    assert isinstance(std_rel_id, int) and std_rel_id > 0
    assert deluxe_rel_id != std_rel_id
    assert deluxe_rel["albumId"] == album_id and deluxe_rel["monitored"] is True
    assert std_rel["albumId"] == album_id and std_rel["monitored"] is True
    assert deluxe_rel["trackCount"] == 2 and deluxe_rel["mediumCount"] == 2
    assert std_rel["trackCount"] == 1 and std_rel["mediumCount"] == 1

    _, albums_filtered, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/album?artistId={artist_id}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/album?artistId={id}",
    )
    assert albums_filtered == albums

    _, albums_empty, _ = lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/album?artistId=999999",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/album?artistId={id}",
    )
    assert albums_empty == []

    _, album_detail, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/album/{album_id}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/album/{id}",
    )
    assert album_detail == album

    # Track occurrences: 3 tracks, missing files, internal albumReleaseId stripped
    _, tracks, _ = lidarr_request(
        port, "GET", "/lidarr/api/v1/track", lidarr_key, secrets_and_paths
    )
    assert isinstance(tracks, list) and len(tracks) == 3, f"expected 3 tracks, got {tracks}"
    by_track_title = {t["title"]: t for t in tracks}
    assert set(by_track_title) == {
        "Shared Theme (Disc 1)",
        "Shared Theme (Disc 2)",
        "Shared Theme (Alt Edition)",
    }
    for t in tracks:
        assert isinstance(t["id"], int) and t["id"] > 0
        assert t["artistId"] == artist_id
        assert t["albumId"] == album_id
        assert t["foreignRecordingId"] == vmi.SHARED_RECORDING_ID
        assert t["hasFile"] is False
        assert t["trackFileId"] == 0
        assert t["trackFile"] is None
        assert "albumReleaseId" not in t

    assert by_track_title["Shared Theme (Disc 1)"]["mediumNumber"] == 1
    assert by_track_title["Shared Theme (Disc 2)"]["mediumNumber"] == 2
    assert by_track_title["Shared Theme (Alt Edition)"]["mediumNumber"] == 1

    # Track filters: artistId, albumId, albumReleaseId, and detail
    _, tracks_by_artist, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/track?artistId={artist_id}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/track?artistId={id}",
    )
    assert tracks_by_artist == tracks

    _, tracks_by_album, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/track?albumId={album_id}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/track?albumId={id}",
    )
    assert tracks_by_album == tracks

    _, tracks_deluxe, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/track?artistId={artist_id}&albumId={album_id}&albumReleaseId={deluxe_rel_id}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/track?artistId={id}&albumId={id}&albumReleaseId={id}",
    )
    assert {t["title"] for t in tracks_deluxe} == {
        "Shared Theme (Disc 1)",
        "Shared Theme (Disc 2)",
    }

    _, tracks_std, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/track?albumReleaseId={std_rel_id}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/track?albumReleaseId={id}",
    )
    assert [t["title"] for t in tracks_std] == ["Shared Theme (Alt Edition)"]

    sample_track = tracks[0]
    _, track_detail, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/track/{sample_track['id']}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/track/{id}",
    )
    assert track_detail == sample_track

    # Zero imports -> zero trackfiles
    for tf_path, tmpl in (
        ("/lidarr/api/v1/trackfile", "/lidarr/api/v1/trackfile"),
        (
            f"/lidarr/api/v1/trackfile?artistId={artist_id}",
            "/lidarr/api/v1/trackfile?artistId={id}",
        ),
        (
            f"/lidarr/api/v1/trackfile?albumId={album_id}",
            "/lidarr/api/v1/trackfile?albumId={id}",
        ),
    ):
        _, trackfiles, _ = lidarr_request(
            port, "GET", tf_path, lidarr_key, secrets_and_paths, route_template=tmpl
        )
        assert trackfiles == [], f"expected empty trackfiles for {tmpl}, got {trackfiles}"

    lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/trackfile/1",
        lidarr_key,
        secrets_and_paths,
        expected=(404,),
        route_template="/lidarr/api/v1/trackfile/{id}",
    )

    return {
        "artist_id": artist_id,
        "album_id": album_id,
        "release_ids": {
            "Deluxe Edition": deluxe_rel_id,
            "Standard Edition": std_rel_id,
        },
        "track_ids": {t["title"]: t["id"] for t in tracks},
    }


def assert_lidarr_reads_auth_and_methods(
    port,
    lidarr_key,
    bad_key,
    admin_token,
    secrets_and_paths,
    positive_secrets_and_paths,
):
    """Verify X-Api-Key-only auth and read-only enforcement on calendar, wanted, and lookup."""
    endpoints = (
        ("/lidarr/api/v1/calendar", "/lidarr/api/v1/calendar"),
        ("/lidarr/api/v1/wanted/missing", "/lidarr/api/v1/wanted/missing"),
        ("/lidarr/api/v1/album/lookup?term=Neon", "/lidarr/api/v1/album/lookup?term=Neon"),
        ("/lidarr/api/v1/artist/lookup?term=Neon", "/lidarr/api/v1/artist/lookup?term=Neon"),
    )

    def positive_control(path, tmpl):
        lidarr_request(
            port,
            "GET",
            path,
            lidarr_key,
            positive_secrets_and_paths,
            expected=(200,),
            route_template=tmpl,
        )

    def assert_denied_group(ctrl_path, ctrl_tmpl, probes):
        for path, api_key, headers, route_template in probes:
            lidarr_request(
                port,
                "GET",
                path,
                api_key=api_key,
                headers=headers,
                secrets_and_paths=secrets_and_paths,
                expected=(401,),
                route_template=route_template,
            )
        positive_control(ctrl_path, ctrl_tmpl)

    for ctrl_path, ctrl_tmpl in endpoints:
        base_only = ctrl_path.split("?", 1)[0]
        assert_denied_group(
            ctrl_path,
            ctrl_tmpl,
            [
                (ctrl_path, None, None, ctrl_tmpl),
                (ctrl_path, bad_key, None, ctrl_tmpl),
                (ctrl_path, admin_token, None, ctrl_tmpl),
            ],
        )
        assert_denied_group(
            ctrl_path,
            ctrl_tmpl,
            [
                (ctrl_path, None, {"Authorization": f"Bearer {admin_token}"}, ctrl_tmpl),
                (ctrl_path, None, {"Authorization": f"Bearer {lidarr_key}"}, ctrl_tmpl),
            ],
        )
        sep = "&" if "?" in ctrl_path else "?"
        for q_param in ("apikey", "api_key", "x-api-key", "token"):
            q_path = f"{ctrl_path}{sep}{q_param}={lidarr_key}"
            q_route = f"{ctrl_tmpl}{sep}{q_param}=<redacted>"
            assert_denied_group(
                ctrl_path,
                ctrl_tmpl,
                [
                    (q_path, None, None, q_route),
                    (q_path, lidarr_key, None, q_route),
                ],
            )
        for method in MUTATION_METHODS:
            body = b"{}" if method in ("POST", "PUT", "PATCH") else None
            headers = {"Content-Type": "application/json"} if body is not None else {}
            _, _, resp_headers = lidarr_request(
                port,
                method,
                base_only,
                api_key=lidarr_key,
                headers=headers,
                body=body,
                secrets_and_paths=secrets_and_paths,
                expected=(405,),
                route_template=base_only,
            )
            assert resp_headers.get("allow") == "GET", (
                f"expected Allow: GET on {method} {base_only}, got {resp_headers.get('allow')}"
            )

    print("PASS lidarr_compat_reads_auth_and_readonly_enforced", flush=True)


def assert_lidarr_empty_reads(port, lidarr_key, secrets_and_paths):
    """Verify calendar, wanted/missing, and local lookup return empty results on an empty library."""
    _, cal, _ = lidarr_request(
        port, "GET", "/lidarr/api/v1/calendar", lidarr_key, secrets_and_paths
    )
    assert cal == [], f"expected empty calendar on empty library, got {cal}"
    lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/calendar/1",
        lidarr_key,
        secrets_and_paths,
        expected=(404,),
        route_template="/lidarr/api/v1/calendar/{id}",
    )

    _, missing, _ = lidarr_request(
        port, "GET", "/lidarr/api/v1/wanted/missing", lidarr_key, secrets_and_paths
    )
    assert isinstance(missing, dict), f"expected paging object, got {missing}"
    assert missing.get("page") == 1, f"expected page=1, got {missing}"
    assert missing.get("pageSize") == 10, f"expected pageSize=10, got {missing}"
    assert missing.get("sortKey") == "releaseDate", f"expected sortKey=releaseDate, got {missing}"
    assert missing.get("sortDirection") == "descending", (
        f"expected sortDirection=descending, got {missing}"
    )
    assert missing.get("totalRecords") == 0, f"expected totalRecords=0, got {missing}"
    assert missing.get("records") == [], f"expected empty records, got {missing}"
    lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/wanted/missing/1",
        lidarr_key,
        secrets_and_paths,
        expected=(404,),
        route_template="/lidarr/api/v1/wanted/missing/{id}",
    )

    _, album_hits, _ = lidarr_request(
        port, "GET", "/lidarr/api/v1/album/lookup?term=Neon", lidarr_key, secrets_and_paths
    )
    assert album_hits == [], f"expected empty album lookup on empty library, got {album_hits}"
    _, artist_hits, _ = lidarr_request(
        port, "GET", "/lidarr/api/v1/artist/lookup?term=Neon", lidarr_key, secrets_and_paths
    )
    assert artist_hits == [], f"expected empty artist lookup on empty library, got {artist_hits}"
    print("PASS lidarr_compat_empty_library_reads", flush=True)


def assert_lidarr_lookup_validation(port, lidarr_key, secrets_and_paths):
    """Verify invalid, duplicate, and unsupported query parameters are refused on lookup."""
    for base in ("/lidarr/api/v1/album/lookup", "/lidarr/api/v1/artist/lookup"):
        for bad_path, tmpl in (
            (base, base),
            (f"{base}?term=", f"{base}?term="),
            (f"{base}?term=%20%20", f"{base}?term=%20%20"),
            (f"{base}?term=Neon&term=Test", f"{base}?term=...&term=..."),
            (f"{base}?term=Neon&unknown=1", f"{base}?term=...&unknown=..."),
        ):
            lidarr_request(
                port,
                "GET",
                bad_path,
                lidarr_key,
                secrets_and_paths,
                expected=(400,),
                route_template=tmpl,
            )


def assert_lidarr_reads_snapshot(port, lidarr_key, secrets_and_paths, ids):
    """Verify calendar, wanted/missing, and local lookup against the seeded 1-artist library."""
    artist_id = ids["artist_id"]
    album_id = ids["album_id"]

    _, expected_artist, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/artist/{artist_id}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/artist/{id}",
    )
    _, expected_album, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/album/{album_id}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/album/{id}",
    )
    assert expected_album.get("releaseDate"), "expected seeded album releaseDate"
    assert expected_album["statistics"]["trackCount"] == 3
    assert expected_album["statistics"]["trackFileCount"] == 0

    # Local lookup: positive queries, case-insensitive, non-matching, and invalid/duplicate terms.
    _, artist_hits, artist_lookup_headers = lidarr_request(
        port, "GET", "/lidarr/api/v1/artist/lookup?term=neon", lidarr_key, secrets_and_paths
    )
    assert artist_lookup_headers.get("x-monarr-lookup-scope") == "catalog"
    assert artist_hits == [expected_artist], f"unexpected artist lookup hits: {artist_hits}"
    _, artist_miss, _ = lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/artist/lookup?term=nonexistent-local-999",
        lidarr_key,
        secrets_and_paths,
    )
    assert artist_miss == []

    _, album_hits, album_lookup_headers = lidarr_request(
        port, "GET", "/lidarr/api/v1/album/lookup?term=synthetic", lidarr_key, secrets_and_paths
    )
    assert album_lookup_headers.get("x-monarr-lookup-scope") == "catalog"
    assert album_hits == [expected_album], f"unexpected album lookup hits: {album_hits}"
    _, album_miss, _ = lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/album/lookup?term=nonexistent-local-999",
        lidarr_key,
        secrets_and_paths,
    )
    assert album_miss == []
    assert_lidarr_lookup_validation(port, lidarr_key, secrets_and_paths)

    # Calendar: positive window, negative window, detail, 404, and unsupported filter refusal.
    _, cal_hit, _ = lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/calendar?start=2024-05-01T00:00:00Z&end=2024-07-01T00:00:00Z",
        lidarr_key,
        secrets_and_paths,
    )
    assert cal_hit == [expected_album], f"unexpected calendar hit: {cal_hit}"

    _, cal_with_artist, _ = lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/calendar?start=2024-05-01T00:00:00Z&end=2024-07-01T00:00:00Z&includeArtist=true",
        lidarr_key,
        secrets_and_paths,
    )
    assert len(cal_with_artist) == 1
    assert cal_with_artist[0].get("artist") == expected_artist

    _, cal_empty, _ = lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/calendar?start=2020-01-01T00:00:00Z&end=2020-02-01T00:00:00Z",
        lidarr_key,
        secrets_and_paths,
    )
    assert cal_empty == []

    _, cal_detail, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/calendar/{album_id}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/calendar/{id}",
    )
    assert cal_detail == expected_album

    lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/calendar/999999",
        lidarr_key,
        secrets_and_paths,
        expected=(404,),
        route_template="/lidarr/api/v1/calendar/{id}",
    )
    for bad_cal in (
        "/lidarr/api/v1/calendar?tags=1",
        "/lidarr/api/v1/calendar?start=not-a-date",
        "/lidarr/api/v1/calendar?start=2024-07-01T00:00:00Z&end=2024-05-01T00:00:00Z",
        f"/lidarr/api/v1/calendar/{album_id}?includeArtist=true",
    ):
        lidarr_request(
            port,
            "GET",
            bad_cal,
            lidarr_key,
            secrets_and_paths,
            expected=(400,),
            route_template=bad_cal,
        )

    # Wanted missing: positive paging result, detail, 404, and invalid params refusal.
    _, missing_page, _ = lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/wanted/missing?page=1&pageSize=10&sortKey=releaseDate&sortDirection=descending&includeArtist=true&monitored=true",
        lidarr_key,
        secrets_and_paths,
    )
    assert missing_page["page"] == 1
    assert missing_page["pageSize"] == 10
    assert missing_page["sortKey"] == "releaseDate"
    assert missing_page["sortDirection"] == "descending"
    assert missing_page["totalRecords"] == 1
    assert len(missing_page["records"]) == 1
    assert missing_page["records"][0]["id"] == album_id
    assert missing_page["records"][0]["statistics"]["trackCount"] == 3
    assert missing_page["records"][0]["statistics"]["trackFileCount"] == 0
    assert missing_page["records"][0].get("artist") == expected_artist

    _, missing_detail, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/wanted/missing/{album_id}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/wanted/missing/{id}",
    )
    assert missing_detail == expected_album

    lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/wanted/missing/999999",
        lidarr_key,
        secrets_and_paths,
        expected=(404,),
        route_template="/lidarr/api/v1/wanted/missing/{id}",
    )
    for bad_missing in (
        "/lidarr/api/v1/wanted/missing?page=0",
        "/lidarr/api/v1/wanted/missing?pageSize=0",
        "/lidarr/api/v1/wanted/missing?sortKey=bogus",
        "/lidarr/api/v1/wanted/missing?sortDirection=sideways",
        "/lidarr/api/v1/wanted/missing?monitored=false",
        "/lidarr/api/v1/wanted/missing?unknown=1",
        f"/lidarr/api/v1/wanted/missing/{album_id}?includeArtist=true",
    ):
        lidarr_request(
            port,
            "GET",
            bad_missing,
            lidarr_key,
            secrets_and_paths,
            expected=(400,),
            route_template=bad_missing,
        )

    print("PASS lidarr_compat_calendar_wanted_lookup_snapshot", flush=True)


def verify_lidarr_compat_e2e(binary):
    active_children = []
    root = None
    try:
        root, env, cwd = vmc.make_profile_env("monarr-lidarr-compat-")
        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        lidarr_key = secrets.token_hex(32)
        bad_key = secrets.token_hex(32)

        # 1. Initialize schema with music_catalog=false and lidarr_compat=false.
        cfg, (music_root, _dl_root, staging_dir) = write_lidarr_compat_config(
            root,
            port,
            auth_token,
            lidarr_key,
            db_path,
            music_enabled=False,
            lidarr_enabled=False,
        )
        private_secrets_and_paths = [
            auth_token,
            lidarr_key,
            bad_key,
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
        # Disabled compat surface must return 404 even with valid X-Api-Key.
        for disabled_path in (
            "/lidarr/api/v1/artist",
            "/lidarr/api/v1/calendar",
            "/lidarr/api/v1/wanted/missing",
            "/lidarr/api/v1/album/lookup?term=Neon",
            "/lidarr/api/v1/artist/lookup?term=Neon",
        ):
            lidarr_request(
                port,
                "GET",
                disabled_path,
                lidarr_key,
                auth_secrets_and_paths,
                expected=(404,),
            )
        vb.stop_monarr(proc, active_children)

        # 1b. Boot with music_catalog=true and lidarr_compat=true on empty library.
        cfg, _ = write_lidarr_compat_config(
            root,
            port,
            auth_token,
            lidarr_key,
            db_path,
            music_enabled=True,
            lidarr_enabled=True,
        )
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)
        assert_lidarr_empty_reads(port, lidarr_key, private_secrets_and_paths)
        vb.stop_monarr(proc, active_children)

        # 2. Seed synthetic artist + album + two editions + three missing tracks.
        seed_synthetic_lidarr_catalog(db_path, music_root)

        # 3. Boot with native music_catalog=true and enable_lidarr_compat=true.
        cfg, _ = write_lidarr_compat_config(
            root,
            port,
            auth_token,
            lidarr_key,
            db_path,
            music_enabled=True,
            lidarr_enabled=True,
        )
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        assert_lidarr_auth_and_methods(
            port,
            lidarr_key,
            bad_key,
            auth_token,
            auth_secrets_and_paths,
            private_secrets_and_paths,
        )
        assert_lidarr_reads_auth_and_methods(
            port,
            lidarr_key,
            bad_key,
            auth_token,
            auth_secrets_and_paths,
            private_secrets_and_paths,
        )
        ids_before = assert_lidarr_catalog_snapshot(
            port, lidarr_key, private_secrets_and_paths, music_root
        )
        assert_lidarr_reads_snapshot(
            port, lidarr_key, private_secrets_and_paths, ids_before
        )
        # Command scope must stay disabled unless enable_lidarr_rescan=true:
        # GET /command* returns 404 and POST /command returns 405 with Allow: GET.
        lidarr_request(
            port,
            "GET",
            "/lidarr/api/v1/command",
            lidarr_key,
            private_secrets_and_paths,
            expected=(404,),
        )
        lidarr_request(
            port,
            "GET",
            "/lidarr/api/v1/command/1",
            lidarr_key,
            private_secrets_and_paths,
            expected=(404,),
            route_template="/lidarr/api/v1/command/{id}",
        )
        _, _, disabled_cmd_post_headers = lidarr_request(
            port,
            "POST",
            "/lidarr/api/v1/command",
            lidarr_key,
            private_secrets_and_paths,
            headers={"Content-Type": "application/json"},
            body=json.dumps(
                {"name": "RescanFolders", "artistIds": [ids_before["artist_id"]]}
            ).encode("utf-8"),
            expected=(405,),
        )
        assert disabled_cmd_post_headers.get("allow") == "GET", (
            "expected Allow: GET on POST /lidarr/api/v1/command when rescan disabled, "
            f"got {disabled_cmd_post_headers.get('allow')}"
        )
        print("PASS lidarr_compat_catalog_and_filters", flush=True)

        # 4. Restart daemon and verify numeric IDs remain stable across reboot.
        vb.stop_monarr(proc, active_children)
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        ids_after = assert_lidarr_catalog_snapshot(
            port, lidarr_key, private_secrets_and_paths, music_root
        )
        assert ids_after == ids_before, (
            f"numeric compat IDs drifted across restart: {ids_before} != {ids_after}"
        )
        assert_lidarr_reads_snapshot(
            port, lidarr_key, private_secrets_and_paths, ids_after
        )
        print("PASS lidarr_compat_stable_numeric_ids_across_restart", flush=True)

        vb.stop_monarr(proc, active_children)
        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
        vmi.assert_no_remote_downloads(db_path)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def _seed_second_artist(db_path, music_root):
    """Seed a second known artist for Idempotency-Key rebind conflict checks."""
    now = "2026-01-01T00:00:00Z"
    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute("PRAGMA foreign_keys = ON")
        conn.execute(
            """
            INSERT INTO catalog_items (
                id, kind, title, year, external_id, monitored,
                quality_profile, root_path, status, metadata_json,
                created_at, updated_at
            ) VALUES (?, 'music', ?, 2024, NULL, 1, 'lossless', ?, 'wanted', '{}', ?, ?)
            """,
            ("music-artist-2", "Neon Second Artist", str(music_root), now, now),
        )
        conn.commit()
    finally:
        conn.close()


def _send_duplicate_idempotency_header(
    port, lidarr_key, payload_bytes, idem_key, secrets_and_paths
):
    """Send a POST /lidarr/api/v1/command with two Idempotency-Key headers."""
    conn = http.client.HTTPConnection(vb.HOST, port, timeout=25)
    try:
        conn.putrequest("POST", "/lidarr/api/v1/command")
        conn.putheader("X-Api-Key", lidarr_key)
        conn.putheader("Content-Type", "application/json")
        conn.putheader("Content-Length", str(len(payload_bytes)))
        conn.putheader("Idempotency-Key", idem_key)
        conn.putheader("Idempotency-Key", idem_key)
        conn.endheaders(payload_bytes)
        reply = conn.getresponse()
        data = reply.read()
    finally:
        conn.close()
    assert reply.status == 400, f"expected 400 for duplicate Idempotency-Key, got {reply.status}"
    vb.assert_no_leaks(data, secrets_and_paths)


def _assert_lidarr_command_auth_and_validation(
    port,
    lidarr_key,
    bad_key,
    admin_token,
    artist_id,
    artist_folder,
    music_root,
    auth_secrets_and_paths,
    private_secrets_and_paths,
):
    """Verify X-Api-Key-only auth and strict RescanFolders input validation."""
    cmd_path = "/lidarr/api/v1/command"
    valid_bytes = json.dumps(
        {"name": "RescanFolders", "artistIds": [artist_id]}
    ).encode("utf-8")

    def reset_auth_limit():
        lidarr_request(
            port,
            "GET",
            cmd_path,
            lidarr_key,
            private_secrets_and_paths,
            expected=(200,),
        )

    for method, path, api_key, headers, body, route_tmpl in (
        ("GET", cmd_path, None, None, None, cmd_path),
        ("GET", cmd_path, bad_key, None, None, cmd_path),
        ("GET", cmd_path, admin_token, None, None, cmd_path),
        ("GET", cmd_path, None, {"Authorization": f"Bearer {admin_token}"}, None, cmd_path),
        ("GET", cmd_path, None, {"Authorization": f"Bearer {lidarr_key}"}, None, cmd_path),
        ("GET", f"{cmd_path}?apikey={lidarr_key}", lidarr_key, None, None, f"{cmd_path}?apikey=<redacted>"),
        ("POST", cmd_path, None, {"Content-Type": "application/json"}, valid_bytes, cmd_path),
        ("POST", cmd_path, bad_key, {"Content-Type": "application/json"}, valid_bytes, cmd_path),
        ("POST", cmd_path, admin_token, {"Content-Type": "application/json"}, valid_bytes, cmd_path),
        (
            "POST",
            f"{cmd_path}?apikey={lidarr_key}",
            lidarr_key,
            {"Content-Type": "application/json"},
            valid_bytes,
            f"{cmd_path}?apikey=<redacted>",
        ),
    ):
        lidarr_request(
            port,
            method,
            path,
            api_key,
            auth_secrets_and_paths,
            expected=(401,),
            headers=headers,
            body=body,
            route_template=route_tmpl,
        )
        reset_auth_limit()

    lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/command/999999",
        lidarr_key,
        private_secrets_and_paths,
        expected=(404,),
        route_template="/lidarr/api/v1/command/{id}",
    )

    invalid_payloads = [
        ({"name": "RescanArtist", "artistIds": [artist_id]}, (400,)),
        ({"name": "DownloadedAlbumsScan", "path": artist_folder}, (400,)),
        ({"name": "RescanFolders", "artistIds": [0]}, (400,)),
        ({"name": "RescanFolders", "artistIds": [-1]}, (400,)),
        ({"name": "RescanFolders", "artistIds": [999999]}, (404,)),
        ({"name": "RescanFolders", "artistIds": [artist_id, artist_id]}, (400,)),
        ({"name": "RescanFolders", "artistIds": [artist_id], "folders": [str(music_root)]}, (400,)),
        ({"name": "RescanFolders", "artistIds": [artist_id], "folders": []}, (400,)),
        ({"name": "RescanFolders", "artistIds": [artist_id], "filter": "all"}, (400,)),
        ({"name": "RescanFolders", "artistIds": [artist_id], "addNewArtists": True}, (400,)),
        ({"name": "RescanFolders", "artistIds": [artist_id], "unknownField": 1}, (400,)),
    ]
    for payload, expected_codes in invalid_payloads:
        lidarr_request(
            port,
            "POST",
            cmd_path,
            lidarr_key,
            private_secrets_and_paths,
            expected=expected_codes,
            headers={"Content-Type": "application/json"},
            body=json.dumps(payload).encode("utf-8"),
        )

    for bad_idem in ("   ", "has space"):
        lidarr_request(
            port,
            "POST",
            cmd_path,
            lidarr_key,
            private_secrets_and_paths,
            expected=(400,),
            headers={"Content-Type": "application/json", "Idempotency-Key": bad_idem},
            body=valid_bytes,
        )

    _send_duplicate_idempotency_header(
        port, lidarr_key, valid_bytes, "dup-idem-key", private_secrets_and_paths
    )

    _, cmds_after_invalid, _ = lidarr_request(
        port, "GET", cmd_path, lidarr_key, private_secrets_and_paths
    )
    assert cmds_after_invalid == [], (
        f"invalid command probes must not create commands: count={len(cmds_after_invalid)}"
    )


def verify_lidarr_rescan_e2e(binary):
    """Verify enabled RescanFolders against an already imported known-only artist."""
    ffmpeg_bin = shutil.which("ffmpeg")
    assert ffmpeg_bin, "ffmpeg executable is required on PATH for RescanFolders import setup"
    active_children = []
    root = None
    try:
        root, env, cwd = vmc.make_profile_env("monarr-lidarr-rescan-")
        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        lidarr_key = secrets.token_hex(32)
        bad_key = secrets.token_hex(32)
        idem_key = f"rescan-{secrets.token_hex(16)}"

        cfg, (music_root, dl_root, staging_dir) = write_lidarr_compat_config(
            root,
            port,
            auth_token,
            lidarr_key,
            db_path,
            music_enabled=False,
            lidarr_enabled=False,
            lidarr_rescan_enabled=False,
        )
        private_secrets_and_paths = [
            auth_token,
            lidarr_key,
            bad_key,
            idem_key,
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
        _seed_second_artist(db_path, music_root)

        seed_d1 = dl_root / "inbox" / "disc1" / "01 - Shared Theme.flac"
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
        sha_d1 = vmi.generate_tagged_flac(ffmpeg_bin, seed_d1, 440, tags_d1)

        # Enable enable_lidarr_rescan only in this explicit temp TOML.
        cfg, _ = write_lidarr_compat_config(
            root,
            port,
            auth_token,
            lidarr_key,
            db_path,
            music_enabled=True,
            lidarr_enabled=True,
            lidarr_rescan_enabled=True,
        )
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        imported, _ = vmi.api_bearer(
            port,
            "POST",
            "/api/v1/manual-import",
            auth_token,
            private_secrets_and_paths,
            payload={
                "items": [
                    {
                        "path": str(seed_d1),
                        "catalog_item_id": vmi.ARTIST_ID,
                        "node_ids": [vmi.TRACK_D1_ID],
                        "release_title": f"{vmi.ARTIST_TITLE} - Deluxe Edition Disc 1",
                    }
                ]
            },
            expected=(200,),
            route_template="/api/v1/manual-import",
        )
        assert len(imported.get("imported", [])) == 1 and imported.get("failed") == []
        assert imported["imported"][0].get("catalog_item_id") == vmi.ARTIST_ID
        dest_path = Path(imported["imported"][0]["dest_path"])
        assert dest_path.is_relative_to(music_root)
        dest_sha_before = vb.sha256_file(dest_path)

        _, artists_before, _ = lidarr_request(
            port, "GET", "/lidarr/api/v1/artist", lidarr_key, private_secrets_and_paths
        )
        artist_before = next(a for a in artists_before if a["artistName"] == vmi.ARTIST_TITLE)
        other_artist = next(a for a in artists_before if a["artistName"] == "Neon Second Artist")
        artist_id = artist_before["id"]
        other_artist_id = other_artist["id"]
        artist_folder = artist_before["path"]
        assert artist_before["statistics"]["trackFileCount"] == 1
        assert artist_before["statistics"]["sizeOnDisk"] > 0

        _, tracks_before, _ = lidarr_request(
            port,
            "GET",
            f"/lidarr/api/v1/track?artistId={artist_id}",
            lidarr_key,
            private_secrets_and_paths,
            route_template="/lidarr/api/v1/track?artistId={id}",
        )
        _, trackfiles_before, _ = lidarr_request(
            port,
            "GET",
            f"/lidarr/api/v1/trackfile?artistId={artist_id}",
            lidarr_key,
            private_secrets_and_paths,
            route_template="/lidarr/api/v1/trackfile?artistId={id}",
        )
        prov_before, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{vmi.ARTIST_ID}/provenance",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        vmi.assert_seeds_and_dest_preserved([(seed_d1, sha_d1, tags_d1)], prov_before.get("files", []))

        _assert_lidarr_command_auth_and_validation(
            port,
            lidarr_key,
            bad_key,
            auth_token,
            artist_id,
            artist_folder,
            music_root,
            auth_secrets_and_paths,
            private_secrets_and_paths,
        )

        # Send valid RescanFolders POST with Idempotency-Key and discard reply.
        rescan_payload = json.dumps(
            {
                "name": "RescanFolders",
                "artistIds": [artist_id],
                "folders": [artist_folder],
                "filter": "known",
                "addNewArtists": False,
            }
        ).encode("utf-8")
        lidarr_request(
            port,
            "POST",
            "/lidarr/api/v1/command",
            lidarr_key,
            private_secrets_and_paths,
            expected=(201,),
            headers={"Content-Type": "application/json", "Idempotency-Key": idem_key},
            body=rescan_payload,
        )

        # Retry POST with identical Idempotency-Key and body to receive the same command ID.
        _, created, _ = lidarr_request(
            port,
            "POST",
            "/lidarr/api/v1/command",
            lidarr_key,
            private_secrets_and_paths,
            expected=(201,),
            headers={"Content-Type": "application/json", "Idempotency-Key": idem_key},
            body=rescan_payload,
        )
        cmd_id = created["id"]
        assert isinstance(cmd_id, int) and cmd_id > 0
        assert created.get("name") == "RescanFolders"
        assert created.get("body") == {"name": "RescanFolders", "artistIds": [artist_id]}
        assert artist_folder not in json.dumps(created), (
            "explicit folder must not be visible in command create readback"
        )

        # Poll GET /lidarr/api/v1/command/{id} until terminal.
        def poll_terminal_rescan():
            _, detail, _ = lidarr_request(
                port,
                "GET",
                f"/lidarr/api/v1/command/{cmd_id}",
                lidarr_key,
                private_secrets_and_paths,
                route_template="/lidarr/api/v1/command/{id}",
            )
            if isinstance(detail.get("ended"), str) or detail.get("status") in (
                "completed",
                "failed",
                "aborted",
            ):
                return detail
            return None

        cmd_detail = vb.wait_for(poll_terminal_rescan, timeout=20.0)
        assert cmd_detail["id"] == cmd_id
        assert cmd_detail.get("name") == "RescanFolders"
        assert cmd_detail.get("status") == "completed"
        assert isinstance(cmd_detail.get("ended"), str) and cmd_detail["ended"]
        assert cmd_detail.get("body") == {"name": "RescanFolders", "artistIds": [artist_id]}
        assert artist_folder not in json.dumps(cmd_detail), (
            "explicit folder must not be visible in command detail readback"
        )

        # Active command list must exclude terminal commands.
        _, cmds_active, _ = lidarr_request(
            port, "GET", "/lidarr/api/v1/command", lidarr_key, private_secrets_and_paths
        )
        assert cmds_active == [], "expected no terminal rows in command list"

        # Rebinding the same Idempotency-Key to a different artist is denied with 403
        # (claim_lidarr_rescan returns MonarrError::Policy; MonarrError has no separate conflict variant).
        _, rebind_err, _ = lidarr_request(
            port,
            "POST",
            "/lidarr/api/v1/command",
            lidarr_key,
            private_secrets_and_paths,
            expected=(403,),
            headers={"Content-Type": "application/json", "Idempotency-Key": idem_key},
            body=json.dumps({"name": "RescanFolders", "artistIds": [other_artist_id]}).encode(
                "utf-8"
            ),
        )
        rebind_err_text = json.dumps(rebind_err) if rebind_err is not None else ""
        assert idem_key not in rebind_err_text, "raw Idempotency-Key must not leak in 403 body"
        assert artist_folder not in rebind_err_text, (
            "original artist folder must not leak in 403 body"
        )
        assert str(artist_id) not in rebind_err_text, (
            "original artist ID must not leak in 403 body"
        )
        assert str(cmd_id) not in rebind_err_text, (
            "original command ID must not leak in 403 body"
        )

        _, cmds_after_rebind, _ = lidarr_request(
            port, "GET", "/lidarr/api/v1/command", lidarr_key, private_secrets_and_paths
        )
        assert cmds_after_rebind == [], "rejected rebind must not enqueue any command"

        # Stop daemon and verify offline SQLite command count is 1 (zero additional rows) with no raw key stored.
        vb.stop_monarr(proc, active_children)
        cmd_rows = vb.query_sqlite_ro(
            db_path,
            "SELECT id, name, status, body_json, COALESCE(message, ''), COALESCE(result_json, '') "
            "FROM arr_commands WHERE domain = 'lidarr'",
        )
        assert len(cmd_rows) == 1, (
            f"expected 1 lidarr arr_commands row (zero additional rows on 403 rebind), got {len(cmd_rows)}"
        )
        assert cmd_rows[0][0] == cmd_id
        assert cmd_rows[0][1] == "RescanFolders"
        assert cmd_rows[0][2] == "completed"
        for col in cmd_rows[0][1:]:
            assert idem_key not in str(col), "raw Idempotency-Key must never be stored"
            assert artist_folder not in str(col), "explicit folder path must never be persisted"

        # Restart and verify idempotent replay returns the same ID with no duplicates.
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        _, replay, _ = lidarr_request(
            port,
            "POST",
            "/lidarr/api/v1/command",
            lidarr_key,
            private_secrets_and_paths,
            expected=(201,),
            headers={"Content-Type": "application/json", "Idempotency-Key": idem_key},
            body=rescan_payload,
        )
        assert replay["id"] == cmd_id, "replay returned mismatched command id"
        assert replay.get("name") == "RescanFolders"
        assert replay.get("body") == {"name": "RescanFolders", "artistIds": [artist_id]}
        assert artist_folder not in json.dumps(replay), (
            "explicit folder must not be visible in command replay readback"
        )

        _, cmds_after_replay, _ = lidarr_request(
            port, "GET", "/lidarr/api/v1/command", lidarr_key, private_secrets_and_paths
        )
        assert cmds_after_replay == [], "expected no terminal rows in command list after replay"

        _, replay_detail, _ = lidarr_request(
            port,
            "GET",
            f"/lidarr/api/v1/command/{cmd_id}",
            lidarr_key,
            private_secrets_and_paths,
            route_template="/lidarr/api/v1/command/{id}",
        )
        assert replay_detail["id"] == cmd_id
        assert replay_detail.get("status") == "completed"
        assert replay_detail.get("body") == {"name": "RescanFolders", "artistIds": [artist_id]}
        assert artist_folder not in json.dumps(replay_detail), (
            "explicit folder must not be visible in command replay detail readback"
        )

        # Verify known folder scanned and disk/positions unchanged.
        _, artist_after, _ = lidarr_request(
            port,
            "GET",
            f"/lidarr/api/v1/artist/{artist_id}",
            lidarr_key,
            private_secrets_and_paths,
            route_template="/lidarr/api/v1/artist/{id}",
        )
        assert artist_after["statistics"] == artist_before["statistics"]
        _, tracks_after, _ = lidarr_request(
            port,
            "GET",
            f"/lidarr/api/v1/track?artistId={artist_id}",
            lidarr_key,
            private_secrets_and_paths,
            route_template="/lidarr/api/v1/track?artistId={id}",
        )
        assert tracks_after == tracks_before
        _, trackfiles_after, _ = lidarr_request(
            port,
            "GET",
            f"/lidarr/api/v1/trackfile?artistId={artist_id}",
            lidarr_key,
            private_secrets_and_paths,
            route_template="/lidarr/api/v1/trackfile?artistId={id}",
        )
        assert trackfiles_after == trackfiles_before
        prov_after, _ = vmi.api_bearer(
            port,
            "GET",
            f"/api/v1/library/{vmi.ARTIST_ID}/provenance",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        assert prov_after == prov_before
        assert vb.sha256_file(dest_path) == dest_sha_before

        vb.stop_monarr(proc, active_children)
        assert (
            vb.query_sqlite_ro(
                db_path, "SELECT id FROM arr_commands WHERE domain = 'lidarr'"
            )
            == [(cmd_id,)]
        )
        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
        vmi.assert_no_remote_downloads(db_path)
        print("PASS lidarr_compat_rescan_folders_e2e", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def _seed_reads_matrix_catalog(db_path, music_root):
    """Seed released-missing, released-unmonitored, unreleased, and covered albums."""
    vb.assert_no_sqlite_sidecars(db_path, context="before reads matrix seed")
    now = "2026-01-01T00:00:00Z"
    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute("PRAGMA foreign_keys = ON")
        conn.execute(
            """
            INSERT INTO catalog_items (
                id, kind, title, year, external_id, monitored,
                quality_profile, root_path, status, metadata_json,
                created_at, updated_at
            ) VALUES (?, 'music', ?, 2024, NULL, 1, 'lossless', ?, 'wanted', '{}', ?, ?)
            """,
            ("matrix-artist-1", "Neon Matrix Artist", str(music_root), now, now),
        )
        albums = [
            ("matrix-alb-missing", "Matrix Missing Album", 1, "2024-06-01T00:00:00Z"),
            ("matrix-alb-unmonitored", "Matrix Unmonitored Album", 0, "2024-06-15T00:00:00Z"),
            ("matrix-alb-unreleased", "Matrix Unreleased Album", 1, "2099-06-01T00:00:00Z"),
            ("matrix-alb-covered", "Matrix Covered Album", 1, "2024-05-15T00:00:00Z"),
        ]
        for idx, (alb_id, title, monitored, rel_at) in enumerate(albums, start=1):
            conn.execute(
                """
                INSERT INTO catalog_nodes (
                    id, catalog_item_id, parent_node_id, node_kind,
                    index_number, secondary_index, title, monitored,
                    air_or_release_at, status, cutoff_met, domain_meta_json,
                    created_at, updated_at
                ) VALUES (?, 'matrix-artist-1', NULL, 'album', ?, NULL, ?, ?, ?, 'wanted', 0, ?, ?, ?)
                """,
                (alb_id, idx, title, monitored, rel_at, json.dumps({"album_type": "Album"}), now, now),
            )
            ed_id = f"{alb_id}-ed"
            conn.execute(
                """
                INSERT INTO catalog_nodes (
                    id, catalog_item_id, parent_node_id, node_kind,
                    index_number, secondary_index, title, monitored,
                    air_or_release_at, status, cutoff_met, domain_meta_json,
                    created_at, updated_at
                ) VALUES (?, 'matrix-artist-1', ?, 'edition', 1, NULL, 'Standard Edition', ?, NULL, 'wanted', 0, ?, ?, ?)
                """,
                (ed_id, alb_id, monitored, json.dumps({"edition_id": ed_id}), now, now),
            )
            tr_id = f"{alb_id}-tr1"
            conn.execute(
                """
                INSERT INTO catalog_nodes (
                    id, catalog_item_id, parent_node_id, node_kind,
                    index_number, secondary_index, title, monitored,
                    air_or_release_at, status, cutoff_met, domain_meta_json,
                    created_at, updated_at
                ) VALUES (?, 'matrix-artist-1', ?, 'track', 1, 1, ?, ?, NULL, 'wanted', 0, ?, ?, ?)
                """,
                (
                    tr_id,
                    ed_id,
                    f"{title} Track 1",
                    monitored,
                    json.dumps({"edition_id": ed_id, "recording_id": vmi.SHARED_RECORDING_ID}),
                    now,
                    now,
                ),
            )
        conn.commit()
    finally:
        conn.close()
    vb.assert_no_sqlite_sidecars(db_path, context="after reads matrix seed")


def _seed_reads_matrix_history(db_path, music_root):
    """Seed valid music grab_history rows plus orphan, foreign-node, and non-music exclusions."""
    vb.assert_no_sqlite_sidecars(db_path, context="before reads matrix history seed")
    now = "2026-01-01T00:00:00Z"
    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute("PRAGMA foreign_keys = ON")
        conn.execute(
            """
            INSERT INTO catalog_items (
                id, kind, title, year, external_id, monitored,
                quality_profile, root_path, status, metadata_json,
                created_at, updated_at
            ) VALUES (?, 'movie', ?, 2024, NULL, 1, 'default', ?, 'wanted', '{}', ?, ?)
            """,
            ("nonmusic-movie-1", "Nonmusic Movie", str(music_root), now, now),
        )
        conn.execute(
            """
            INSERT INTO catalog_nodes (
                id, catalog_item_id, parent_node_id, node_kind,
                index_number, secondary_index, title, monitored,
                air_or_release_at, status, cutoff_met, domain_meta_json,
                created_at, updated_at
            ) VALUES (?, 'nonmusic-movie-1', NULL, 'movie', 1, NULL, 'Nonmusic Movie', 1, NULL, 'wanted', 0, '{}', ?, ?)
            """,
            ("nonmusic-node-1", now, now),
        )
        history_rows = [
            (
                "hist-music-1",
                "idx-1",
                "matrix-artist-1",
                "matrix-alb-missing",
                "deadbeef01",
                "Neon.Matrix.Artist.Missing.Album.FLAC",
                100,
                "snatched",
                "private-history-reason-sentinel",
                "2026-01-10T01:00:00Z",
            ),
            (
                "hist-music-2",
                "idx-1",
                "matrix-artist-1",
                "matrix-alb-missing-ed",
                "deadbeef02",
                "Neon.Matrix.Artist.Edition.FLAC",
                120,
                "imported",
                None,
                "2026-01-11T02:00:00Z",
            ),
            (
                "hist-music-3",
                "idx-1",
                "matrix-artist-1",
                "matrix-alb-covered-tr1",
                "deadbeef03",
                "Neon.Matrix.Artist.Track.FLAC",
                80,
                "failed",
                "private-history-reason-sentinel",
                "2026-01-12T03:00:00Z",
            ),
            (
                "hist-music-4",
                "idx-1",
                "matrix-artist-1",
                "matrix-alb-covered",
                "deadbeef04",
                "Neon.Matrix.Artist.Covered.FLAC",
                60,
                "ignored",
                None,
                "2026-01-13T04:00:00Z",
            ),
            (
                "hist-orphan-art",
                "idx-1",
                "nonexistent-artist-999",
                None,
                "deadbeef91",
                "Orphan.Artist.FLAC",
                10,
                "snatched",
                None,
                "2026-01-14T05:00:00Z",
            ),
            (
                "hist-orphan-node",
                "idx-1",
                "matrix-artist-1",
                "nonexistent-node-999",
                "deadbeef92",
                "Orphan.Node.FLAC",
                10,
                "snatched",
                None,
                "2026-01-14T05:01:00Z",
            ),
            (
                "hist-foreign-node",
                "idx-1",
                "matrix-artist-1",
                "nonmusic-node-1",
                "deadbeef93",
                "Foreign.Node.FLAC",
                10,
                "snatched",
                None,
                "2026-01-14T05:02:00Z",
            ),
            (
                "hist-nonmusic",
                "idx-1",
                "nonmusic-movie-1",
                "nonmusic-node-1",
                "deadbeef94",
                "Nonmusic.Movie.MKV",
                10,
                "snatched",
                None,
                "2026-01-14T05:03:00Z",
            ),
        ]
        conn.executemany(
            """
            INSERT INTO grab_history (
                id, indexer_id, catalog_item_id, node_id, info_hash,
                release_title, score, outcome, reason, created_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            history_rows,
        )
        conn.commit()
    finally:
        conn.close()
    vb.assert_no_sqlite_sidecars(db_path, context="after reads matrix history seed")
    return tuple(row[0] for row in history_rows)


def _row_sort_key(row):
    """Return a total-order sort key for SQLite rows containing NULLs or mixed types."""
    return tuple(
        (0, "", "") if val is None else (1, type(val).__qualname__, repr(val))
        for val in row
    )


def _capture_seeded_grab_history_snapshot(db_path, expected_ids=None):
    """Capture an immutable sorted grab_history snapshot and assert zero transfer_bindings."""
    vb.assert_no_sqlite_sidecars(db_path, context="before seeded grab_history snapshot")
    tb_count = vb.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM transfer_bindings")[0][0]
    if tb_count != 0:
        raise AssertionError(f"unexpected transfer_bindings rows: {tb_count}")
    rows = vb.query_sqlite_ro(db_path, "SELECT * FROM grab_history")
    snapshot = tuple(sorted((tuple(row) for row in rows), key=_row_sort_key))
    if expected_ids is not None:
        expected_id_set = set(expected_ids)
        actual_id_set = {row[0] for row in snapshot}
        if len(snapshot) != len(expected_id_set) or actual_id_set != expected_id_set:
            raise AssertionError(
                f"unexpected seeded grab_history rows: expected_count={len(expected_id_set)} actual_count={len(snapshot)}"
            )
    return snapshot


def _assert_seeded_grab_history_unchanged(db_path, expected_snapshot):
    """Assert zero transfer_bindings and exact raw sorted grab_history match without logging raw values."""
    vb.assert_no_sqlite_sidecars(db_path, context="before seeded grab_history verification")
    tb_count = vb.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM transfer_bindings")[0][0]
    if tb_count != 0:
        raise AssertionError(f"unexpected transfer_bindings rows: {tb_count}")
    rows = vb.query_sqlite_ro(db_path, "SELECT * FROM grab_history")
    actual_snapshot = tuple(sorted((tuple(row) for row in rows), key=_row_sort_key))
    if actual_snapshot != expected_snapshot:
        raise AssertionError(
            f"grab_history snapshot mismatch: expected_count={len(expected_snapshot)} actual_count={len(actual_snapshot)}"
        )


def _assert_lidarr_history_auth_and_methods(
    port,
    lidarr_key,
    bad_key,
    admin_token,
    auth_secrets_and_paths,
    private_secrets_and_paths,
    artist_id,
):
    """Verify X-Api-Key-only auth and read-only enforcement on Lidarr history endpoints."""
    endpoints = (
        ("/lidarr/api/v1/history", "/lidarr/api/v1/history"),
        (
            f"/lidarr/api/v1/history/artist?artistId={artist_id}",
            "/lidarr/api/v1/history/artist?artistId={id}",
        ),
        (
            "/lidarr/api/v1/history/since?date=2026-01-01T00:00:00Z",
            "/lidarr/api/v1/history/since?date=2026-01-01T00:00:00Z",
        ),
    )
    for ctrl_path, ctrl_tmpl in endpoints:
        base_only = ctrl_path.split("?", 1)[0]
        sep = "&" if "?" in ctrl_path else "?"
        denied_groups = [
            [
                (ctrl_path, None, None, ctrl_tmpl),
                (ctrl_path, bad_key, None, ctrl_tmpl),
                (ctrl_path, admin_token, None, ctrl_tmpl),
            ],
            [
                (ctrl_path, None, {"Authorization": f"Bearer {admin_token}"}, ctrl_tmpl),
                (ctrl_path, None, {"Authorization": f"Bearer {lidarr_key}"}, ctrl_tmpl),
            ],
        ]
        for q_param in ("apikey", "api_key", "x-api-key", "token"):
            q_path = f"{ctrl_path}{sep}{q_param}={lidarr_key}"
            q_route = f"{ctrl_tmpl}{sep}{q_param}=<redacted>"
            denied_groups.append([(q_path, None, None, q_route), (q_path, lidarr_key, None, q_route)])
        for probes in denied_groups:
            for path, api_key, headers, route_template in probes:
                lidarr_request(
                    port,
                    "GET",
                    path,
                    api_key=api_key,
                    headers=headers,
                    secrets_and_paths=auth_secrets_and_paths,
                    expected=(401,),
                    route_template=route_template,
                )
            lidarr_request(
                port,
                "GET",
                ctrl_path,
                lidarr_key,
                private_secrets_and_paths,
                expected=(200,),
                route_template=ctrl_tmpl,
            )
        for method in MUTATION_METHODS:
            body = b"{}" if method in ("POST", "PUT", "PATCH") else None
            headers = {"Content-Type": "application/json"} if body is not None else {}
            _, _, resp_headers = lidarr_request(
                port,
                method,
                base_only,
                api_key=lidarr_key,
                headers=headers,
                body=body,
                secrets_and_paths=auth_secrets_and_paths,
                expected=(405,),
                route_template=base_only,
            )
            assert resp_headers.get("allow") == "GET", (
                f"expected Allow: GET on {method} {base_only}, got {resp_headers.get('allow')}"
            )
    print("PASS lidarr_history_auth_and_readonly_enforced", flush=True)


def _assert_lidarr_history_matrix(
    port,
    lidarr_key,
    secrets_and_paths,
    artist_id,
    missing_id,
    covered_id,
    covered_track_id,
):
    """Verify /history, /history/artist, /history/since filtering, paging, enums, and negatives."""
    _, page1, _ = lidarr_request(
        port, "GET", "/lidarr/api/v1/history?page=1&pageSize=2", lidarr_key, secrets_and_paths
    )
    assert page1["page"] == 1 and page1["pageSize"] == 2
    assert page1["totalRecords"] == 4, f"expected 4 filtered music history records, got {page1}"
    assert [r["eventType"] for r in page1["records"]] == ["downloadIgnored", "downloadFailed"]
    for r in page1["records"]:
        assert isinstance(r["id"], int) and r["id"] > 0
        assert r["artistId"] == artist_id

    _, page2, _ = lidarr_request(
        port, "GET", "/lidarr/api/v1/history?page=2&pageSize=2", lidarr_key, secrets_and_paths
    )
    assert page2["page"] == 2 and page2["pageSize"] == 2 and page2["totalRecords"] == 4
    assert [r["eventType"] for r in page2["records"]] == ["downloadImported", "grabbed"]

    all_records = page1["records"] + page2["records"]
    row_sigs = [(r["id"], r["eventType"], r["date"]) for r in all_records]
    assert len({r["id"] for r in all_records}) == 4, "history compat IDs must be distinct"

    _, repeated_artists, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/history?artistIds={artist_id}&artistIds=999999",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/history?artistIds={id}&artistIds=999999",
    )
    assert repeated_artists["totalRecords"] == 4
    assert [r["id"] for r in repeated_artists["records"]] == [r["id"] for r in all_records]

    _, unknown_artists_page, _ = lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/history?artistIds=999999",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/history?artistIds=999999",
    )
    assert unknown_artists_page["totalRecords"] == 0
    assert unknown_artists_page["records"] == []

    for num_code, enum_name in (
        (1, "grabbed"),
        (8, "downloadImported"),
        (4, "downloadFailed"),
        (10, "downloadIgnored"),
    ):
        for ev_val in (str(num_code), enum_name):
            _, ev_page, _ = lidarr_request(
                port,
                "GET",
                f"/lidarr/api/v1/history?eventType={ev_val}",
                lidarr_key,
                secrets_and_paths,
                route_template="/lidarr/api/v1/history?eventType={ev}",
            )
            assert ev_page["totalRecords"] == 1
            assert [r["eventType"] for r in ev_page["records"]] == [enum_name]

    _, by_artist, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/history/artist?artistId={artist_id}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/history/artist?artistId={id}",
    )
    assert isinstance(by_artist, list) and [r["id"] for r in by_artist] == [
        r["id"] for r in all_records
    ]

    _, by_album, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/history/artist?artistId={artist_id}&albumId={missing_id}&includeArtist=true&includeAlbum=true&includeTrack=true",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/history/artist?artistId={id}&albumId={id}&includeArtist=true&includeAlbum=true&includeTrack=true",
    )
    assert isinstance(by_album, list)
    assert [r["eventType"] for r in by_album] == ["downloadImported", "grabbed"]
    for r in by_album:
        assert r["artist"]["id"] == artist_id
        assert r["album"]["id"] == missing_id

    _, by_covered_album, _ = lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/history/artist?artistId={artist_id}&albumId={covered_id}&includeTrack=true",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/history/artist?artistId={id}&albumId={id}&includeTrack=true",
    )
    assert [r["eventType"] for r in by_covered_album] == ["downloadIgnored", "downloadFailed"]
    failed_row = next(r for r in by_covered_album if r["eventType"] == "downloadFailed")
    assert failed_row["track"]["id"] == covered_track_id

    _, unknown_artist_hist, _ = lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/history/artist?artistId=999999",
        lidarr_key,
        secrets_and_paths,
        expected=(404,),
        route_template="/lidarr/api/v1/history/artist?artistId={id}",
    )
    assert not isinstance(unknown_artist_hist, list)
    assert not (isinstance(unknown_artist_hist, dict) and unknown_artist_hist.get("records"))

    _, since_exact, _ = lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/history/since?date=2026-01-12T03:00:00Z",
        lidarr_key,
        secrets_and_paths,
    )
    assert [r["eventType"] for r in since_exact] == ["downloadFailed", "downloadIgnored"]
    since_exact_dates = []
    for row in since_exact:
        parsed_dt = datetime.fromisoformat(row["date"].replace("Z", "+00:00"))
        assert parsed_dt.tzinfo is not None, f"expected timezone-aware date in {row}"
        since_exact_dates.append(parsed_dt)
    boundary_dt = datetime(2026, 1, 12, 3, 0, 0, tzinfo=timezone.utc)
    later_dt = datetime(2026, 1, 13, 4, 0, 0, tzinfo=timezone.utc)
    assert since_exact_dates[0] == boundary_dt
    assert since_exact_dates == [boundary_dt, later_dt]

    _, since_after_boundary, _ = lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/history/since?date=2026-01-12T03:00:01Z",
        lidarr_key,
        secrets_and_paths,
    )
    assert [r["eventType"] for r in since_after_boundary] == ["downloadIgnored"]
    after_dt = datetime.fromisoformat(since_after_boundary[0]["date"].replace("Z", "+00:00"))
    assert after_dt.tzinfo is not None, f"expected timezone-aware date in {since_after_boundary[0]}"
    assert after_dt == later_dt

    _, since_future, _ = lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/history/since?date=2099-01-01T00:00:00Z",
        lidarr_key,
        secrets_and_paths,
    )
    assert since_future == []

    for bad_path in (
        "/lidarr/api/v1/history?page=0",
        "/lidarr/api/v1/history?pageSize=0",
        "/lidarr/api/v1/history?eventType=bogus",
        "/lidarr/api/v1/history?eventType=99",
        "/lidarr/api/v1/history?eventType=-1",
        "/lidarr/api/v1/history?unknown=1",
        "/lidarr/api/v1/history/artist",
        "/lidarr/api/v1/history/artist?artistId=0",
        "/lidarr/api/v1/history/artist?artistId=-1",
        "/lidarr/api/v1/history/since",
        "/lidarr/api/v1/history/since?date=not-a-date",
    ):
        lidarr_request(
            port,
            "GET",
            bad_path,
            lidarr_key,
            secrets_and_paths,
            expected=(400,),
            route_template=bad_path,
        )
    lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/history/999999",
        lidarr_key,
        secrets_and_paths,
        expected=(404,),
        route_template="/lidarr/api/v1/history/{id}",
    )
    print("PASS lidarr_history_matrix", flush=True)
    return row_sigs


def verify_lidarr_reads_matrix_e2e(binary):
    """Verify calendar/wanted/lookup across released, unmonitored, unreleased, and covered albums."""
    ffmpeg_bin = shutil.which("ffmpeg")
    assert ffmpeg_bin, "ffmpeg executable is required on PATH for covered album setup"
    active_children = []
    root = None
    try:
        root, env, cwd = vmc.make_profile_env("monarr-lidarr-reads-")
        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        lidarr_key = secrets.token_hex(32)
        bad_key = secrets.token_hex(32)

        cfg, (music_root, dl_root, staging_dir) = write_lidarr_compat_config(
            root,
            port,
            auth_token,
            lidarr_key,
            db_path,
            music_enabled=False,
            lidarr_enabled=False,
        )
        private_secrets_and_paths = [
            auth_token,
            lidarr_key,
            bad_key,
            "private-history-reason-sentinel",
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

        _seed_reads_matrix_catalog(db_path, music_root)
        vmi.assert_no_remote_downloads(db_path)
        seeded_history_ids = _seed_reads_matrix_history(db_path, music_root)
        seeded_grab_history = _capture_seeded_grab_history_snapshot(
            db_path, expected_ids=seeded_history_ids
        )
        seed_covered = dl_root / "inbox" / "covered" / "01 - Covered.flac"
        vmi.generate_tagged_flac(
            ffmpeg_bin,
            seed_covered,
            440,
            {
                "ARTIST": "Neon Matrix Artist",
                "ALBUM": "Matrix Covered Album",
                "TITLE": "Matrix Covered Album Track 1",
                "TRACKNUMBER": "1",
                "DISCNUMBER": "1",
                "MUSICBRAINZ_TRACKID": vmi.SHARED_RECORDING_ID,
            },
        )

        cfg, _ = write_lidarr_compat_config(
            root,
            port,
            auth_token,
            lidarr_key,
            db_path,
            music_enabled=True,
            lidarr_enabled=True,
        )
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        imported, _ = vmi.api_bearer(
            port,
            "POST",
            "/api/v1/manual-import",
            auth_token,
            private_secrets_and_paths,
            payload={
                "items": [
                    {
                        "path": str(seed_covered),
                        "catalog_item_id": "matrix-artist-1",
                        "node_ids": ["matrix-alb-covered-tr1"],
                        "release_title": "Neon Matrix Artist - Matrix Covered Album",
                    }
                ]
            },
            expected=(200,),
            route_template="/api/v1/manual-import",
        )
        assert len(imported.get("imported", [])) == 1 and imported.get("failed") == []

        _, albums, _ = lidarr_request(
            port, "GET", "/lidarr/api/v1/album", lidarr_key, private_secrets_and_paths
        )
        by_title = {a["title"]: a for a in albums}
        missing_id = by_title["Matrix Missing Album"]["id"]
        unmon_id = by_title["Matrix Unmonitored Album"]["id"]
        unrel_id = by_title["Matrix Unreleased Album"]["id"]
        covered_id = by_title["Matrix Covered Album"]["id"]
        assert by_title["Matrix Covered Album"]["statistics"]["trackCount"] == 1
        assert by_title["Matrix Covered Album"]["statistics"]["trackFileCount"] == 1

        # Calendar: default excludes unmonitored; unmonitored=true includes it; 2099 window hits unreleased only.
        _, cal_2024_mon, _ = lidarr_request(
            port,
            "GET",
            "/lidarr/api/v1/calendar?start=2024-05-01T00:00:00Z&end=2024-07-01T00:00:00Z",
            lidarr_key,
            private_secrets_and_paths,
        )
        assert [a["id"] for a in cal_2024_mon] == [covered_id, missing_id]
        assert all("artist" not in a for a in cal_2024_mon)

        _, cal_2024_all, _ = lidarr_request(
            port,
            "GET",
            "/lidarr/api/v1/calendar?start=2024-05-01T00:00:00Z&end=2024-07-01T00:00:00Z&unmonitored=true",
            lidarr_key,
            private_secrets_and_paths,
        )
        assert [a["id"] for a in cal_2024_all] == [covered_id, missing_id, unmon_id]

        _, cal_2099, _ = lidarr_request(
            port,
            "GET",
            "/lidarr/api/v1/calendar?start=2099-05-01T00:00:00Z&end=2099-07-01T00:00:00Z",
            lidarr_key,
            private_secrets_and_paths,
        )
        assert [a["id"] for a in cal_2099] == [unrel_id]

        # Wanted missing: excludes unreleased, covered, and unmonitored; monitored=false is refused with 400.
        _, missing_def, _ = lidarr_request(
            port, "GET", "/lidarr/api/v1/wanted/missing", lidarr_key, private_secrets_and_paths
        )
        assert missing_def["page"] == 1
        assert missing_def["pageSize"] == 10
        assert missing_def["sortKey"] == "releaseDate"
        assert missing_def["sortDirection"] == "descending"
        assert missing_def["totalRecords"] == 1
        assert [r["id"] for r in missing_def["records"]] == [missing_id]
        assert "artist" not in missing_def["records"][0]

        _, missing_unmon_err, _ = lidarr_request(
            port,
            "GET",
            "/lidarr/api/v1/wanted/missing?monitored=false",
            lidarr_key,
            private_secrets_and_paths,
            expected=(400,),
        )
        assert isinstance(missing_unmon_err, dict) and "records" not in missing_unmon_err, (
            f"expected 400 error object without records for monitored=false, got {missing_unmon_err}"
        )

        for non_missing_id in (unrel_id, covered_id, unmon_id):
            lidarr_request(
                port,
                "GET",
                f"/lidarr/api/v1/wanted/missing/{non_missing_id}",
                lidarr_key,
                private_secrets_and_paths,
                expected=(404,),
                route_template="/lidarr/api/v1/wanted/missing/{id}",
            )

        # Lookup matches local albums/artists without side effects.
        _, lookup_matrix, lookup_matrix_headers = lidarr_request(
            port,
            "GET",
            "/lidarr/api/v1/album/lookup?term=Matrix",
            lidarr_key,
            private_secrets_and_paths,
        )
        assert lookup_matrix_headers.get("x-monarr-lookup-scope") == "catalog"
        assert len(lookup_matrix) == 4
        _, lookup_artist, lookup_artist_headers = lidarr_request(
            port,
            "GET",
            "/lidarr/api/v1/artist/lookup?term=Matrix",
            lidarr_key,
            private_secrets_and_paths,
        )
        assert lookup_artist_headers.get("x-monarr-lookup-scope") == "catalog"
        assert len(lookup_artist) == 1 and lookup_artist[0]["artistName"] == "Neon Matrix Artist"
        matrix_artist_id = lookup_artist[0]["id"]

        _, covered_tracks, _ = lidarr_request(
            port,
            "GET",
            f"/lidarr/api/v1/track?albumId={covered_id}",
            lidarr_key,
            private_secrets_and_paths,
            route_template="/lidarr/api/v1/track?albumId={id}",
        )
        covered_track_id = covered_tracks[0]["id"]

        _assert_lidarr_history_auth_and_methods(
            port,
            lidarr_key,
            bad_key,
            auth_token,
            auth_secrets_and_paths,
            private_secrets_and_paths,
            matrix_artist_id,
        )
        history_sigs_before = _assert_lidarr_history_matrix(
            port,
            lidarr_key,
            private_secrets_and_paths,
            matrix_artist_id,
            missing_id,
            covered_id,
            covered_track_id,
        )

        # Restart daemon and verify history compat IDs remain stable across reboot.
        vb.stop_monarr(proc, active_children)
        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)
        history_sigs_after = _assert_lidarr_history_matrix(
            port,
            lidarr_key,
            private_secrets_and_paths,
            matrix_artist_id,
            missing_id,
            covered_id,
            covered_track_id,
        )
        assert history_sigs_after == history_sigs_before, (
            f"history compat IDs drifted across restart: {history_sigs_before} != {history_sigs_after}"
        )
        print("PASS lidarr_history_stable_ids_across_restart", flush=True)

        vb.stop_monarr(proc, active_children)
        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
        _assert_seeded_grab_history_unchanged(db_path, seeded_grab_history)
        print("PASS lidarr_compat_reads_matrix_e2e", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def verify_seeded_grab_history_snapshot_regression():
    """Verify seeded grab_history snapshot immutability, transfer_bindings check, and safe mismatch errors."""
    sentinel = "private-history-reason-sentinel"
    mutated_sentinel = "private-history-reason-mutated-sentinel"
    with tempfile.TemporaryDirectory(prefix="monarr-grab-snap-reg-") as tmpdir:
        db_path = Path(tmpdir) / "reg.db"
        conn = sqlite3.connect(str(db_path))
        try:
            conn.execute("CREATE TABLE transfer_bindings (id TEXT PRIMARY KEY)")
            conn.execute(
                "CREATE TABLE grab_history (id TEXT PRIMARY KEY, node_id TEXT, reason TEXT)"
            )
            conn.executemany(
                "INSERT INTO grab_history (id, node_id, reason) VALUES (?, ?, ?)",
                [("h-b", None, sentinel), ("h-a", "node-1", None)],
            )
            conn.commit()
        finally:
            conn.close()

        snap = _capture_seeded_grab_history_snapshot(db_path, expected_ids=("h-a", "h-b"))
        assert isinstance(snap, tuple) and all(isinstance(row, tuple) for row in snap)
        assert [row[0] for row in snap] == ["h-a", "h-b"]
        _assert_seeded_grab_history_unchanged(db_path, snap)

        # Unexpected extra seeded grab must not be masked by expected_ids check.
        try:
            _capture_seeded_grab_history_snapshot(db_path, expected_ids=("h-a",))
        except AssertionError as exc:
            assert sentinel not in str(exc) and "h-b" not in str(exc)
        else:
            raise AssertionError("expected unexpected seeded grab_history check to fail")

        # In-place mutation (same count, different raw value) must fail without logging raw values.
        conn = sqlite3.connect(str(db_path))
        try:
            conn.execute("UPDATE grab_history SET reason = ? WHERE id = 'h-b'", (mutated_sentinel,))
            conn.commit()
        finally:
            conn.close()
        try:
            _assert_seeded_grab_history_unchanged(db_path, snap)
        except AssertionError as exc:
            err = str(exc)
            assert "grab_history snapshot mismatch:" in err
            assert "expected_count=2" in err and "actual_count=2" in err
            assert sentinel not in err and mutated_sentinel not in err and "h-b" not in err
        else:
            raise AssertionError("expected grab_history mutation check to fail")

        # Unexpected transfer_bindings row must fail even when grab_history is restored.
        conn = sqlite3.connect(str(db_path))
        try:
            conn.execute("UPDATE grab_history SET reason = ? WHERE id = 'h-b'", (sentinel,))
            conn.execute("INSERT INTO transfer_bindings (id) VALUES ('tb-1')")
            conn.commit()
        finally:
            conn.close()
        for fn in (
            lambda: _capture_seeded_grab_history_snapshot(db_path, expected_ids=("h-a", "h-b")),
            lambda: _assert_seeded_grab_history_unchanged(db_path, snap),
        ):
            try:
                fn()
            except AssertionError as exc:
                assert "tb-1" not in str(exc) and sentinel not in str(exc)
            else:
                raise AssertionError("expected transfer_bindings check to fail")


def main(argv=None):
    args = vb.parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    os.umask(0o077)
    msg = vmi.format_http_failure(
        "GET", "/lidarr/api/v1/artist?apikey=<redacted>", 401, (200,)
    )
    assert "method=GET" in msg
    assert "route=/lidarr/api/v1/artist?apikey=<redacted>" in msg
    assert "status=401" in msg
    assert "X-Api-Key" not in msg and "Bearer" not in msg
    verify_seeded_grab_history_snapshot_regression()
    verify_lidarr_compat_e2e(binary)
    verify_lidarr_rescan_e2e(binary)
    verify_lidarr_reads_matrix_e2e(binary)
    print("PASS all_music_compat_checks", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
