#!/usr/bin/env python3
"""Offline P10-D/E standalone music E2E import and provenance verification driver.

Stdlib-only local verification (plus PATH ffmpeg for real FLAC generation) for
Monarr music catalog authorization, explicit-node manual import across two media
with shared recording_id, provenance reporting, alternate-edition isolation,
seed/SHA/tag preservation, and reboot persistence.

Usage:
    python3 scripts/verify_music_import.py --binary /absolute/path/to/monarr
"""

import json
import os
import secrets
import shutil
import sqlite3
import struct
import subprocess as sp
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_music_catalog as vmc

ARTIST_ID = "music-artist-1"
ARTIST_TITLE = "Neon Test Artist"
ARTIST_MBID = "22222222-2222-4222-8222-222222222222"
ALBUM_MBID = "33333333-3333-4333-8333-333333333333"
EDITION_PRIMARY = "ed-deluxe"
EDITION_PRIMARY_MBID = "44444444-4444-4444-8444-444444444441"
EDITION_ALT = "ed-standard"
EDITION_ALT_MBID = "44444444-4444-4444-8444-444444444442"
SHARED_RECORDING_ID = "11111111-1111-4111-8111-111111111111"

TRACK_D1_ID = "music-track-ed1-d1-t1"
TRACK_D1_MBID = "55555555-5555-4555-8555-555555555551"
TRACK_D2_ID = "music-track-ed1-d2-t1"
TRACK_D2_MBID = "55555555-5555-4555-8555-555555555552"
TRACK_ALT_ID = "music-track-ed2-d1-t1"
TRACK_ALT_MBID = "55555555-5555-4555-8555-555555555553"


def require_ffmpeg():
    """Locate ffmpeg on PATH without modifying the daemon's isolated env."""
    ffmpeg_bin = shutil.which("ffmpeg")
    if not ffmpeg_bin:
        raise SystemExit("ffmpeg executable is required on PATH")
    return ffmpeg_bin


def generate_tagged_flac(ffmpeg_bin, out_path, freq_hz, tags):
    """Generate a short real tagged FLAC file using PATH ffmpeg."""
    out_path.parent.mkdir(parents=True, exist_ok=True)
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
        "-c:a",
        "flac",
    ]
    for key, value in tags.items():
        cmd.extend(["-metadata", f"{key}={value}"])
    cmd.append(str(out_path))
    res = sp.run(cmd, stdin=sp.DEVNULL, capture_output=True, text=True, timeout=20)
    if res.returncode != 0:
        raise RuntimeError(f"ffmpeg failed ({res.returncode}): {res.stderr.strip()}")
    assert out_path.is_file() and out_path.stat().st_size > 0
    return vb.sha256_file(out_path)


def parse_flac_vorbis_comments(path):
    """Parse FLAC STREAMINFO presence and VORBIS_COMMENT key=value tags."""
    data = Path(path).read_bytes()
    assert data[:4] == b"fLaC", f"invalid FLAC magic in {path.name}"
    offset = 4
    saw_streaminfo = False
    comments = {}
    while offset + 4 <= len(data):
        header = data[offset]
        is_last = bool(header & 0x80)
        block_type = header & 0x7F
        length = int.from_bytes(data[offset + 1 : offset + 4], "big")
        offset += 4
        block = data[offset : offset + length]
        assert len(block) == length, f"truncated FLAC metadata block in {path.name}"
        offset += length
        if block_type == 0:
            saw_streaminfo = True
        elif block_type == 4:
            pos = 0
            vendor_len = struct.unpack_from("<I", block, pos)[0]
            pos += 4 + vendor_len
            count = struct.unpack_from("<I", block, pos)[0]
            pos += 4
            for _ in range(count):
                entry_len = struct.unpack_from("<I", block, pos)[0]
                pos += 4
                entry = block[pos : pos + entry_len].decode("utf-8", errors="replace")
                pos += entry_len
                if "=" in entry:
                    k, v = entry.split("=", 1)
                    comments[k.upper()] = v
        if is_last:
            break
    assert saw_streaminfo, f"missing FLAC STREAMINFO block in {path.name}"
    return comments


def _safe_route_template(path, route_template=None):
    """Return a safe route template without private filesystem paths."""
    if route_template is not None:
        return route_template
    return path.split("?", 1)[0]


def format_http_failure(method, route_template, status, expected):
    """Format a safe HTTP failure diagnostic with method, route template, and numeric status."""
    return f"FAIL http_status method={method} route={route_template} status={status} expected={expected}"


def api_bearer(
    port,
    method,
    path,
    auth_token,
    secrets_and_paths,
    payload=None,
    expected=(200,),
    route_template=None,
):
    """Send an authenticated Bearer request to the native Monarr API."""
    safe_route = _safe_route_template(path, route_template)
    headers = {"Authorization": f"Bearer {auth_token}"}
    body = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(payload).encode("utf-8")
    status, data, _ = vb.raw_http(port, method, path, body=body, headers=headers)
    if status not in expected:
        msg = format_http_failure(method, safe_route, status, expected)
        print(msg, flush=True)
        raise AssertionError(msg)
    vb.assert_no_leaks(data, secrets_and_paths)
    return json.loads(data.decode("utf-8")), data


def assert_auth_rejected(
    port,
    method,
    path,
    bad_token,
    secrets_and_paths,
    payload=None,
    route_template=None,
):
    """Verify missing and invalid Bearer tokens are rejected with HTTP 401."""
    safe_route = _safe_route_template(path, route_template)
    body = json.dumps(payload).encode("utf-8") if payload is not None else None
    base_headers = {"Content-Type": "application/json"} if body is not None else {}

    st_missing, data_missing, _ = vb.raw_http(port, method, path, body=body, headers=base_headers)
    if st_missing != 401:
        msg = format_http_failure(method, safe_route, st_missing, (401,))
        print(msg, flush=True)
        raise AssertionError(msg)
    vb.assert_no_leaks(data_missing, secrets_and_paths)

    bad_headers = dict(base_headers)
    bad_headers["Authorization"] = f"Bearer {bad_token}"
    st_bad, data_bad, _ = vb.raw_http(port, method, path, body=body, headers=bad_headers)
    if st_bad != 401:
        msg = format_http_failure(method, safe_route, st_bad, (401,))
        print(msg, flush=True)
        raise AssertionError(msg)
    vb.assert_no_leaks(data_bad, secrets_and_paths)


def seed_synthetic_music_catalog(db_path, music_root):
    """Seed one artist, two media in primary edition (shared recording_id), and one alternate edition."""
    vb.assert_no_sqlite_sidecars(db_path, context="before synthetic music catalog seed")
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
            (ARTIST_ID, ARTIST_TITLE, str(music_root), now, now),
        )
        editions = [
            (
                EDITION_PRIMARY,
                1,
                "Deluxe Edition",
                {"edition_id": EDITION_PRIMARY},
            ),
            (
                EDITION_ALT,
                2,
                "Standard Edition",
                {"edition_id": EDITION_ALT},
            ),
        ]
        for node_id, pos, title, domain_meta in editions:
            conn.execute(
                """
                INSERT INTO catalog_nodes (
                    id, catalog_item_id, parent_node_id, node_kind,
                    index_number, secondary_index, title, monitored,
                    air_or_release_at, status, cutoff_met, domain_meta_json,
                    created_at, updated_at
                ) VALUES (?, ?, NULL, 'edition', ?, NULL, ?, 1, NULL, 'wanted', 0, ?, ?, ?)
                """,
                (
                    node_id,
                    ARTIST_ID,
                    pos,
                    title,
                    json.dumps(domain_meta),
                    now,
                    now,
                ),
            )
        tracks = [
            (
                TRACK_D1_ID,
                EDITION_PRIMARY,
                1,
                1,
                "Shared Theme (Disc 1)",
                {"edition_id": EDITION_PRIMARY, "recording_id": SHARED_RECORDING_ID},
            ),
            (
                TRACK_D2_ID,
                EDITION_PRIMARY,
                1,
                2,
                "Shared Theme (Disc 2)",
                {"edition_id": EDITION_PRIMARY, "recording_id": SHARED_RECORDING_ID},
            ),
            (
                TRACK_ALT_ID,
                EDITION_ALT,
                1,
                1,
                "Shared Theme (Alt Edition)",
                {"edition_id": EDITION_ALT, "recording_id": SHARED_RECORDING_ID},
            ),
        ]
        for node_id, edition_id, pos, medium, title, domain_meta in tracks:
            conn.execute(
                """
                INSERT INTO catalog_nodes (
                    id, catalog_item_id, parent_node_id, node_kind,
                    index_number, secondary_index, title, monitored,
                    air_or_release_at, status, cutoff_met, domain_meta_json,
                    created_at, updated_at
                ) VALUES (?, ?, ?, 'track', ?, ?, ?, 1, NULL, 'wanted', 0, ?, ?, ?)
                """,
                (
                    node_id,
                    ARTIST_ID,
                    edition_id,
                    pos,
                    medium,
                    title,
                    json.dumps(domain_meta),
                    now,
                    now,
                ),
            )
        conn.commit()
    finally:
        conn.close()
    vb.assert_no_sqlite_sidecars(db_path, context="after synthetic music catalog seed")


def assert_provenance_state(prov, expected_covered, expected_missing):
    """Assert provenance coverage and music inspection match expected covered/missing node IDs."""
    assert prov["item"]["id"] == ARTIST_ID
    assert prov["item"]["kind"] == "music"

    coverage = prov.get("coverage")
    assert isinstance(coverage, dict), f"missing coverage in provenance: {prov}"
    assert set(coverage.get("covered", [])) == set(expected_covered)
    assert set(coverage.get("missing", [])) == set(expected_missing)
    assert coverage.get("complete") is (len(expected_missing) == 0 and len(expected_covered) > 0)

    music = prov.get("music")
    assert isinstance(music, dict), f"missing music detail in provenance: {prov}"
    assert music.get("item_id") == ARTIST_ID
    assert set(music.get("covered_node_ids", [])) == set(expected_covered)
    assert set(music.get("missing_node_ids", [])) == set(expected_missing)
    assert music.get("covered_count") == len(expected_covered)
    assert music.get("missing_count") == len(expected_missing)

    obligations = {o["node_id"]: o for o in music.get("obligations", [])}
    assert set(obligations) == {TRACK_D1_ID, TRACK_D2_ID, TRACK_ALT_ID}
    assert obligations[TRACK_D1_ID]["edition_id"] == EDITION_PRIMARY
    assert obligations[TRACK_D1_ID]["medium"] == 1
    assert obligations[TRACK_D1_ID]["position"] == 1
    assert obligations[TRACK_D1_ID]["recording_id"] == SHARED_RECORDING_ID
    assert obligations[TRACK_D2_ID]["edition_id"] == EDITION_PRIMARY
    assert obligations[TRACK_D2_ID]["medium"] == 2
    assert obligations[TRACK_D2_ID]["position"] == 1
    assert obligations[TRACK_D2_ID]["recording_id"] == SHARED_RECORDING_ID
    assert obligations[TRACK_ALT_ID]["edition_id"] == EDITION_ALT
    assert obligations[TRACK_ALT_ID]["medium"] == 1
    assert obligations[TRACK_ALT_ID]["position"] == 1
    assert obligations[TRACK_ALT_ID]["recording_id"] == SHARED_RECORDING_ID

    for nid in expected_covered:
        assert obligations[nid]["covered"] is True
        assert isinstance(obligations[nid].get("relative_path"), str) and obligations[nid]["relative_path"]
    for nid in expected_missing:
        assert obligations[nid]["covered"] is False
        assert obligations[nid].get("relative_path") is None


def assert_seeds_and_dest_preserved(seed_specs, imported_files):
    """Verify original seeds, destination files, SHA-256 digests, and FLAC tags are intact."""
    for seed_path, expected_sha, expected_tags in seed_specs:
        assert seed_path.is_file() and not seed_path.is_symlink()
        assert vb.sha256_file(seed_path) == expected_sha
        seed_tags = parse_flac_vorbis_comments(seed_path)
        for k, v in expected_tags.items():
            assert seed_tags.get(k) == v, f"seed tag mismatch for {k}: {seed_tags}"

    assert len(imported_files) == len(seed_specs)
    dest_paths = []
    for file_entry, (_, expected_sha, expected_tags) in zip(imported_files, seed_specs):
        dest_path = Path(file_entry["path"])
        assert dest_path.is_file() and not dest_path.is_symlink()
        assert vb.sha256_file(dest_path) == expected_sha
        dest_tags = parse_flac_vorbis_comments(dest_path)
        for k, v in expected_tags.items():
            assert dest_tags.get(k) == v, f"dest tag mismatch for {k}: {dest_tags}"
        dest_paths.append(dest_path)
    assert len(set(dest_paths)) == len(seed_specs), "distinct disc slots must not collide on disk"


def assert_no_remote_downloads(db_path):
    """Verify no transfers or grab history rows were created."""
    tb_count = vb.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM transfer_bindings")[0][0]
    gh_count = vb.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM grab_history")[0][0]
    assert tb_count == 0, f"unexpected transfer_bindings rows: {tb_count}"
    assert gh_count == 0, f"unexpected grab_history rows: {gh_count}"


def seed_music_import_lidarr_catalog(db_path, music_root):
    """Seed Artist -> Album -> Editions -> Tracks hierarchy with MusicBrainz IDs."""
    # Lazy import avoids circular dependency because verify_music_compat imports this module.
    import verify_music_compat as vmcompat

    vmcompat.seed_synthetic_lidarr_catalog(db_path, music_root)
    vb.assert_no_sqlite_sidecars(db_path, context="before music MBID seed")
    conn = sqlite3.connect(str(db_path))
    try:
        conn.execute("PRAGMA foreign_keys = ON")
        conn.execute(
            """
            UPDATE catalog_items
               SET external_id = ?,
                   metadata_json = ?
             WHERE id = ?
            """,
            (
                f"musicbrainz_artist:{ARTIST_MBID}",
                json.dumps({"foreign_artist_id": ARTIST_MBID}),
                ARTIST_ID,
            ),
        )
        node_meta_updates = [
            (
                vmcompat.ALBUM_ID,
                {"album_type": "Album", "foreign_album_id": ALBUM_MBID},
            ),
            (
                EDITION_PRIMARY,
                {"edition_id": EDITION_PRIMARY, "foreign_release_id": EDITION_PRIMARY_MBID},
            ),
            (
                EDITION_ALT,
                {"edition_id": EDITION_ALT, "foreign_release_id": EDITION_ALT_MBID},
            ),
            (
                TRACK_D1_ID,
                {
                    "edition_id": EDITION_PRIMARY,
                    "recording_id": SHARED_RECORDING_ID,
                    "foreign_track_id": TRACK_D1_MBID,
                },
            ),
            (
                TRACK_D2_ID,
                {
                    "edition_id": EDITION_PRIMARY,
                    "recording_id": SHARED_RECORDING_ID,
                    "foreign_track_id": TRACK_D2_MBID,
                },
            ),
            (
                TRACK_ALT_ID,
                {
                    "edition_id": EDITION_ALT,
                    "recording_id": SHARED_RECORDING_ID,
                    "foreign_track_id": TRACK_ALT_MBID,
                },
            ),
        ]
        for node_id, meta in node_meta_updates:
            conn.execute(
                "UPDATE catalog_nodes SET domain_meta_json = ? WHERE id = ? AND catalog_item_id = ?",
                (json.dumps(meta), node_id, ARTIST_ID),
            )
        conn.commit()
    finally:
        conn.close()
    vb.assert_no_sqlite_sidecars(db_path, context="after music MBID seed")


def assert_lidarr_foreign_links(port, lidarr_key, secrets_and_paths, expected_ids):
    """Verify stable MusicBrainz foreign ID links and filters across artist, album, release, and track."""
    import verify_music_compat as vmcompat

    _, artists_mb, _ = vmcompat.lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/artist?mbId={ARTIST_MBID}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/artist?mbId={uuid}",
    )
    assert isinstance(artists_mb, list) and len(artists_mb) == 1, f"expected 1 artist for mbId: {artists_mb}"
    artist = artists_mb[0]
    assert artist["id"] == expected_ids["artist_id"]
    assert artist.get("foreignArtistId") == ARTIST_MBID
    assert artist.get("mbId") == ARTIST_MBID

    _, albums_fid, _ = vmcompat.lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/album?foreignAlbumId={ALBUM_MBID}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/album?foreignAlbumId={uuid}",
    )
    assert isinstance(albums_fid, list) and len(albums_fid) == 1, f"expected 1 album for foreignAlbumId: {albums_fid}"
    album = albums_fid[0]
    assert album["id"] == expected_ids["album_id"]
    assert album.get("foreignAlbumId") == ALBUM_MBID

    releases_by_title = {r["title"]: r for r in album.get("releases", [])}
    assert set(releases_by_title) == {"Deluxe Edition", "Standard Edition"}
    assert releases_by_title["Deluxe Edition"]["id"] == expected_ids["release_ids"]["Deluxe Edition"]
    assert releases_by_title["Deluxe Edition"].get("foreignReleaseId") == EDITION_PRIMARY_MBID
    assert releases_by_title["Standard Edition"]["id"] == expected_ids["release_ids"]["Standard Edition"]
    assert releases_by_title["Standard Edition"].get("foreignReleaseId") == EDITION_ALT_MBID

    _, tracks, _ = vmcompat.lidarr_request(
        port,
        "GET",
        f"/lidarr/api/v1/track?albumId={expected_ids['album_id']}",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/track?albumId={id}",
    )
    expected_track_mbids = {
        "Shared Theme (Disc 1)": TRACK_D1_MBID,
        "Shared Theme (Disc 2)": TRACK_D2_MBID,
        "Shared Theme (Alt Edition)": TRACK_ALT_MBID,
    }
    assert len(tracks) == 3
    for tr in tracks:
        title = tr["title"]
        assert tr["id"] == expected_ids["track_ids"][title]
        assert tr.get("foreignRecordingId") == SHARED_RECORDING_ID
        assert tr.get("foreignTrackId") == expected_track_mbids[title]
        assert "albumReleaseId" not in tr

    return artist, album, tracks


def _assert_scoped_under_music_root(path_str, music_root, label):
    resolved_root = Path(music_root).resolve()
    resolved_target = Path(path_str).resolve()
    assert resolved_target == resolved_root or resolved_root in resolved_target.parents, (
        f"{label} outside authorized music_root: {path_str}"
    )


def assert_lidarr_imported_state(
    port, lidarr_key, secrets_and_paths, music_root, expected_ids, imported_specs
):
    """Validate Lidarr compat stats, trackfile identity/size/paths, and stable foreign ID links."""
    import verify_music_compat as vmcompat

    artist, album, tracks = assert_lidarr_foreign_links(
        port, lidarr_key, secrets_and_paths, expected_ids
    )
    _assert_scoped_under_music_root(artist["path"], music_root, "artist.path")
    if artist.get("rootFolderPath") is not None:
        _assert_scoped_under_music_root(artist["rootFolderPath"], music_root, "artist.rootFolderPath")

    expected_count = len(imported_specs)
    expected_size = sum(size for _, size in imported_specs.values())
    expected_pct = (expected_count / 3.0) * 100.0

    for label, stats in (("artist", artist["statistics"]), ("album", album["statistics"])):
        assert stats["trackCount"] == 3, f"{label} trackCount mismatch: {stats}"
        assert stats["totalTrackCount"] == 3, f"{label} totalTrackCount mismatch: {stats}"
        assert stats["trackFileCount"] == expected_count, f"{label} trackFileCount mismatch: {stats}"
        assert stats["sizeOnDisk"] == expected_size, f"{label} sizeOnDisk mismatch: {stats}"
        assert abs(stats["percentOfTracks"] - expected_pct) < 1e-6, (
            f"{label} percentOfTracks mismatch: {stats}"
        )
    assert artist["statistics"]["albumCount"] == 1

    tf_by_id = {}
    for tr in tracks:
        title = tr["title"]
        if title in imported_specs:
            exp_dest_path, exp_size = imported_specs[title]
            assert tr["hasFile"] is True, f"expected hasFile=True for {title}: {tr}"
            tf_id = tr["trackFileId"]
            assert isinstance(tf_id, int) and tf_id > 0
            tf = tr.get("trackFile")
            assert isinstance(tf, dict), f"expected trackFile object for {title}: {tr}"
            assert tf["id"] == tf_id
            assert tf["artistId"] == expected_ids["artist_id"]
            assert tf["albumId"] == expected_ids["album_id"]
            assert tf["size"] == exp_size
            _assert_scoped_under_music_root(tf["path"], music_root, f"trackFile[{title}].path")
            assert Path(tf["path"]).resolve() == Path(exp_dest_path).resolve()
            tf_by_id[tf_id] = (title, tf)
        else:
            assert tr["hasFile"] is False, f"expected hasFile=False for {title}: {tr}"
            assert tr["trackFileId"] == 0
            assert tr["trackFile"] is None

    assert len(tf_by_id) == expected_count

    for tf_path, tmpl in (
        ("/lidarr/api/v1/trackfile", "/lidarr/api/v1/trackfile"),
        (
            f"/lidarr/api/v1/trackfile?artistId={expected_ids['artist_id']}",
            "/lidarr/api/v1/trackfile?artistId={id}",
        ),
        (
            f"/lidarr/api/v1/trackfile?albumId={expected_ids['album_id']}",
            "/lidarr/api/v1/trackfile?albumId={id}",
        ),
    ):
        _, trackfiles, _ = vmcompat.lidarr_request(
            port, "GET", tf_path, lidarr_key, secrets_and_paths, route_template=tmpl
        )
        listed_by_id = {tf["id"]: tf for tf in trackfiles}
        assert set(listed_by_id) == set(tf_by_id), f"trackfile list mismatch for {tmpl}: {trackfiles}"
        for tf_id, (_, expected_tf) in tf_by_id.items():
            assert listed_by_id[tf_id] == expected_tf

    for tf_id, (_, expected_tf) in tf_by_id.items():
        _, tf_detail, _ = vmcompat.lidarr_request(
            port,
            "GET",
            f"/lidarr/api/v1/trackfile/{tf_id}",
            lidarr_key,
            secrets_and_paths,
            route_template="/lidarr/api/v1/trackfile/{id}",
        )
        assert tf_detail == expected_tf

    _, unmapped_files, _ = vmcompat.lidarr_request(
        port,
        "GET",
        "/lidarr/api/v1/trackfile?unmapped=true",
        lidarr_key,
        secrets_and_paths,
        route_template="/lidarr/api/v1/trackfile?unmapped=true",
    )
    assert unmapped_files == [], f"unexpected unmapped trackfiles: {unmapped_files}"

    return {title: tf_id for tf_id, (title, _) in tf_by_id.items()}


def verify_music_import_e2e(binary, ffmpeg_bin):
    import verify_music_compat as vmcompat

    active_children = []
    root = None
    try:
        root, env, cwd = vmc.make_profile_env("monarr-music-e2e-")
        db_path = root / "data" / "monarr.db"
        port = vb.free_loopback_port()
        auth_token = secrets.token_hex(32)
        bad_token = secrets.token_hex(32)
        lidarr_key = secrets.token_hex(32)
        bad_lidarr_key = secrets.token_hex(32)
        # 1. Initialize schema with music_catalog=false and lidarr_compat=false, then seed while stopped.
        cfg, (music_root, dl_root, staging_dir) = vmcompat.write_lidarr_compat_config(
            root,
            port,
            auth_token,
            lidarr_key,
            db_path,
            music_enabled=False,
            lidarr_enabled=False,
        )
        # Credentials and private env/internal paths must never leak in any response;
        # public catalog paths under music_root are allowed in library/provenance/manual-import.
        private_secrets_and_paths = [
            auth_token,
            bad_token,
            lidarr_key,
            bad_lidarr_key,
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
        vmcompat.lidarr_request(
            port,
            "GET",
            "/lidarr/api/v1/artist",
            lidarr_key,
            auth_secrets_and_paths,
            expected=(404,),
        )
        vb.stop_monarr(proc, active_children)

        seed_music_import_lidarr_catalog(db_path, music_root)
        orphan_parents = vb.query_sqlite_ro(
            db_path,
            """
            SELECT child.id, child.parent_node_id
            FROM catalog_nodes child
            LEFT JOIN catalog_nodes parent
              ON parent.id = child.parent_node_id
             AND parent.catalog_item_id = child.catalog_item_id
             AND parent.node_kind = 'edition'
             AND parent.monitored = 1
            WHERE child.catalog_item_id = ?
              AND child.node_kind = 'track'
              AND child.parent_node_id IS NOT NULL
              AND TRIM(child.parent_node_id) != ''
              AND parent.id IS NULL
            """,
            (ARTIST_ID,),
        )
        assert orphan_parents == [], f"tracks missing monitored edition parent: {orphan_parents}"

        # Generate two real short tagged FLAC tracks in download_roots for the two disc slots.
        inbox_dir = dl_root / "inbox"
        tags_d1 = {
            "ARTIST": ARTIST_TITLE,
            "ALBUM": "Deluxe Edition",
            "TITLE": "Shared Theme",
            "DISCNUMBER": "1",
            "TRACKNUMBER": "1",
            "MUSICBRAINZ_ARTISTID": ARTIST_MBID,
            "MUSICBRAINZ_ALBUMID": EDITION_PRIMARY_MBID,
            "MUSICBRAINZ_TRACKID": SHARED_RECORDING_ID,
            "MUSICBRAINZ_RELEASETRACKID": TRACK_D1_MBID,
        }
        tags_d2 = {
            "ARTIST": ARTIST_TITLE,
            "ALBUM": "Deluxe Edition",
            "TITLE": "Shared Theme",
            "DISCNUMBER": "2",
            "TRACKNUMBER": "1",
            "MUSICBRAINZ_ARTISTID": ARTIST_MBID,
            "MUSICBRAINZ_ALBUMID": EDITION_PRIMARY_MBID,
            "MUSICBRAINZ_TRACKID": SHARED_RECORDING_ID,
            "MUSICBRAINZ_RELEASETRACKID": TRACK_D2_MBID,
        }
        seed_d1 = inbox_dir / "disc1" / "01 - Shared Theme.flac"
        seed_d2 = inbox_dir / "disc2" / "01 - Shared Theme.flac"
        sha_d1 = generate_tagged_flac(ffmpeg_bin, seed_d1, 440, tags_d1)
        sha_d2 = generate_tagged_flac(ffmpeg_bin, seed_d2, 660, tags_d2)
        size_d1 = seed_d1.stat().st_size
        size_d2 = seed_d2.stat().st_size

        # 2. Boot with music_catalog=true and enable_lidarr_compat=true behind auth.
        cfg, _ = vmcompat.write_lidarr_compat_config(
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

        # Verify /api/v1/library?kind=music authorization (401 without/bad token, 200 with token).
        assert_auth_rejected(
            port,
            "GET",
            "/api/v1/library?kind=music",
            bad_token,
            auth_secrets_and_paths,
            route_template="/api/v1/library?kind=music",
        )
        assert_auth_rejected(
            port,
            "GET",
            f"/api/v1/library/{ARTIST_ID}/provenance",
            bad_token,
            auth_secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        lib_resp, _ = api_bearer(
            port,
            "GET",
            "/api/v1/library?kind=music",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library?kind=music",
        )
        lib_items = [it for it in lib_resp.get("items", []) if it.get("id") == ARTIST_ID]
        if len(lib_items) != 1:
            print(f"FAIL library_music_item count={len(lib_items)}", flush=True)
        assert len(lib_items) == 1, f"expected 1 seeded music item in /library?kind=music, got {len(lib_items)}"
        assert lib_items[0].get("kind") == "music"
        print("PASS music_library_kind_authorization", flush=True)

        # Verify /api/v1/library/{id}/nodes returns album, both monitored editions, and all 3 track nodes.
        nodes_before, _ = api_bearer(
            port,
            "GET",
            f"/api/v1/library/{ARTIST_ID}/nodes",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/nodes",
        )
        node_map_before = {n["id"]: n for n in nodes_before}
        assert set(node_map_before) == {
            vmcompat.ALBUM_ID,
            EDITION_PRIMARY,
            EDITION_ALT,
            TRACK_D1_ID,
            TRACK_D2_ID,
            TRACK_ALT_ID,
        }
        assert all(n["status"] == "wanted" for n in nodes_before)
        assert node_map_before[vmcompat.ALBUM_ID]["node_kind"] == "album"
        assert node_map_before[vmcompat.ALBUM_ID]["monitored"] is True
        assert node_map_before[vmcompat.ALBUM_ID]["parent_node_id"] is None
        for ed_id in (EDITION_PRIMARY, EDITION_ALT):
            assert node_map_before[ed_id]["node_kind"] == "edition"
            assert node_map_before[ed_id]["monitored"] is True
            assert node_map_before[ed_id]["parent_node_id"] == vmcompat.ALBUM_ID
        for tr_id, parent_ed in (
            (TRACK_D1_ID, EDITION_PRIMARY),
            (TRACK_D2_ID, EDITION_PRIMARY),
            (TRACK_ALT_ID, EDITION_ALT),
        ):
            assert node_map_before[tr_id]["node_kind"] == "track"
            assert node_map_before[tr_id]["monitored"] is True
            assert node_map_before[tr_id]["parent_node_id"] == parent_ed

        vmcompat.assert_lidarr_auth_and_methods(
            port,
            lidarr_key,
            bad_lidarr_key,
            auth_token,
            auth_secrets_and_paths,
            private_secrets_and_paths,
        )
        compat_ids = vmcompat.assert_lidarr_catalog_snapshot(
            port, lidarr_key, private_secrets_and_paths, music_root
        )
        assert_lidarr_foreign_links(port, lidarr_key, private_secrets_and_paths, compat_ids)

        # 3. Manual-import Disc 1 track with explicit node_ids -> 1 available, 1 missing in ed-1.
        exec1, _ = api_bearer(
            port,
            "POST",
            "/api/v1/manual-import",
            auth_token,
            private_secrets_and_paths,
            payload={
                "items": [
                    {
                        "path": str(seed_d1),
                        "catalog_item_id": ARTIST_ID,
                        "node_ids": [TRACK_D1_ID],
                        "release_title": f"{ARTIST_TITLE} - Deluxe Edition Disc 1",
                    }
                ]
            },
            expected=(200,),
            route_template="/api/v1/manual-import",
        )
        if len(exec1.get("imported", [])) != 1 or exec1.get("failed") != []:
            print(
                f"FAIL manual_import step=1 imported={len(exec1.get('imported', []))} failed={len(exec1.get('failed', []))}",
                flush=True,
            )
        assert len(exec1.get("imported", [])) == 1, "expected 1 imported in step 1"
        assert exec1.get("failed") == [], "unexpected manual-import failure in step 1"
        assert exec1["imported"][0].get("catalog_item_id") == ARTIST_ID
        assert Path(exec1["imported"][0]["dest_path"]).is_relative_to(music_root)

        prov1, _ = api_bearer(
            port,
            "GET",
            f"/api/v1/library/{ARTIST_ID}/provenance",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        assert_provenance_state(prov1, [TRACK_D1_ID], [TRACK_D2_ID, TRACK_ALT_ID])
        assert len(prov1.get("files", [])) == 1
        assert_seeds_and_dest_preserved([(seed_d1, sha_d1, tags_d1)], prov1["files"])
        assert_lidarr_imported_state(
            port,
            lidarr_key,
            private_secrets_and_paths,
            music_root,
            compat_ids,
            {"Shared Theme (Disc 1)": (exec1["imported"][0]["dest_path"], size_d1)},
        )
        print("PASS music_manual_import_one_available_one_missing", flush=True)

        # 4. Import Disc 2 exact position -> cumulative 2 mappings, alternate edition untouched.
        exec2, _ = api_bearer(
            port,
            "POST",
            "/api/v1/manual-import",
            auth_token,
            private_secrets_and_paths,
            payload={
                "items": [
                    {
                        "path": str(seed_d2),
                        "catalog_item_id": ARTIST_ID,
                        "node_ids": [TRACK_D2_ID],
                        "release_title": f"{ARTIST_TITLE} - Deluxe Edition Disc 2",
                    }
                ]
            },
            expected=(200,),
            route_template="/api/v1/manual-import",
        )
        if len(exec2.get("imported", [])) != 1 or exec2.get("failed") != []:
            print(
                f"FAIL manual_import step=2 imported={len(exec2.get('imported', []))} failed={len(exec2.get('failed', []))}",
                flush=True,
            )
        assert len(exec2.get("imported", [])) == 1, "expected 1 imported in step 2"
        assert exec2.get("failed") == [], "unexpected manual-import failure in step 2"
        assert exec2["imported"][0].get("catalog_item_id") == ARTIST_ID
        assert Path(exec2["imported"][0]["dest_path"]).is_relative_to(music_root)

        prov2, _ = api_bearer(
            port,
            "GET",
            f"/api/v1/library/{ARTIST_ID}/provenance",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        assert_provenance_state(prov2, [TRACK_D1_ID, TRACK_D2_ID], [TRACK_ALT_ID])
        files_by_id = {f["media_file_id"]: f for f in prov2.get("files", [])}
        mf1 = exec1["imported"][0]["media_file_id"]
        mf2 = exec2["imported"][0]["media_file_id"]
        assert mf1 != mf2 and set(files_by_id) == {mf1, mf2}
        assert_seeds_and_dest_preserved(
            [(seed_d1, sha_d1, tags_d1), (seed_d2, sha_d2, tags_d2)],
            [files_by_id[mf1], files_by_id[mf2]],
        )

        nodes_after, _ = api_bearer(
            port,
            "GET",
            f"/api/v1/library/{ARTIST_ID}/nodes",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/nodes",
        )
        node_map_after = {n["id"]: n for n in nodes_after}
        assert set(node_map_after) == set(node_map_before)
        assert node_map_after[TRACK_D1_ID]["status"] == "available"
        assert node_map_after[TRACK_D2_ID]["status"] == "available"
        assert node_map_after[TRACK_ALT_ID] == node_map_before[TRACK_ALT_ID], (
            "alternate edition node must remain completely unchanged"
        )
        assert node_map_after[EDITION_ALT] == node_map_before[EDITION_ALT], (
            "alternate edition parent node must remain completely unchanged"
        )
        imported_specs = {
            "Shared Theme (Disc 1)": (exec1["imported"][0]["dest_path"], size_d1),
            "Shared Theme (Disc 2)": (exec2["imported"][0]["dest_path"], size_d2),
        }
        tf_ids_after = assert_lidarr_imported_state(
            port,
            lidarr_key,
            private_secrets_and_paths,
            music_root,
            compat_ids,
            imported_specs,
        )
        print("PASS music_manual_import_cumulative_two_mappings", flush=True)

        # 5. Reboot daemon and verify cumulative mappings, SHAs, tags, and alternate edition unchanged.
        vb.stop_monarr(proc, active_children)
        assert_no_remote_downloads(db_path)

        proc = vb.boot_monarr(binary, cfg, port, env, cwd, active_children)
        vmc.wait_for_music_running(proc, port, auth_token, auth_secrets_and_paths, timeout=20.0)

        prov_reboot, _ = api_bearer(
            port,
            "GET",
            f"/api/v1/library/{ARTIST_ID}/provenance",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/provenance",
        )
        assert_provenance_state(prov_reboot, [TRACK_D1_ID, TRACK_D2_ID], [TRACK_ALT_ID])
        files_reboot = {f["media_file_id"]: f for f in prov_reboot.get("files", [])}
        assert set(files_reboot) == {mf1, mf2}
        assert files_reboot[mf1]["path"] == files_by_id[mf1]["path"]
        assert files_reboot[mf2]["path"] == files_by_id[mf2]["path"]
        assert_seeds_and_dest_preserved(
            [(seed_d1, sha_d1, tags_d1), (seed_d2, sha_d2, tags_d2)],
            [files_reboot[mf1], files_reboot[mf2]],
        )

        nodes_reboot, _ = api_bearer(
            port,
            "GET",
            f"/api/v1/library/{ARTIST_ID}/nodes",
            auth_token,
            private_secrets_and_paths,
            route_template="/api/v1/library/{id}/nodes",
        )
        node_map_reboot = {n["id"]: n for n in nodes_reboot}
        assert node_map_reboot[TRACK_ALT_ID] == node_map_before[TRACK_ALT_ID]
        assert node_map_reboot[EDITION_ALT] == node_map_before[EDITION_ALT]

        tf_ids_reboot = assert_lidarr_imported_state(
            port,
            lidarr_key,
            private_secrets_and_paths,
            music_root,
            compat_ids,
            imported_specs,
        )
        assert tf_ids_reboot == tf_ids_after, (
            f"trackFileIds drifted across restart: {tf_ids_after} != {tf_ids_reboot}"
        )

        vb.stop_monarr(proc, active_children)
        assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
        assert_no_remote_downloads(db_path)
        assert list(staging_dir.iterdir()) == [], f"unexpected files in staging: {list(staging_dir.iterdir())}"
        print("PASS music_manual_import_reboot_preserved", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def verify_diagnostics_regression():
    """Verify HTTP failure diagnostics and circular-import-safe module loading."""
    assert "verify_music_compat" not in sys.modules or __name__ != "__main__"
    msg = format_http_failure("GET", "/api/v1/library?kind=music", 503, (200,))
    assert "method=GET" in msg
    assert "route=/api/v1/library?kind=music" in msg
    assert "status=503" in msg
    assert "/tmp" not in msg and "Bearer" not in msg
    assert (
        _safe_route_template(
            f"/api/v1/library/{ARTIST_ID}/provenance",
            "/api/v1/library/{id}/provenance",
        )
        == "/api/v1/library/{id}/provenance"
    )
    assert (
        _safe_route_template(
            f"/lidarr/api/v1/album?foreignAlbumId={ALBUM_MBID}",
            "/lidarr/api/v1/album?foreignAlbumId={uuid}",
        )
        == "/lidarr/api/v1/album?foreignAlbumId={uuid}"
    )


def main(argv=None):
    args = vb.parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    ffmpeg_bin = require_ffmpeg()
    os.umask(0o077)
    verify_diagnostics_regression()
    verify_music_import_e2e(binary, ffmpeg_bin)
    print("PASS all_music_import_e2e_checks", flush=True)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
