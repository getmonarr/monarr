#!/usr/bin/env python3
"""Offline P16 authenticated local opt-in requester suggestions verification driver.

Stdlib-only local black-box regression script for Monarr's session-only
`/api/v1/requests/suggestions` GET and PUT endpoints over loopback.

Usage:
    python3 scripts/verify_request_suggestions.py --binary /absolute/path/to/monarr
"""

import hashlib
import os
import secrets
import sqlite3
import sys
import tempfile
import uuid
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_arr_backup as vb
import verify_request_session as vrs

HOST = "127.0.0.1"
SUGGESTIONS_PATH = "/api/v1/requests/suggestions"
EXPECTED_REASON = "Matches your watched genres"
EXPECTED_RESULT_KEYS = {"kind", "provider_id", "title", "year", "reason"}


def write_suggestions_config(
    profile_root,
    port,
    auth_token,
    seerr_key,
    db_path,
    *,
    horizon_enabled=True,
    requests_enabled=True,
):
    """Write an isolated Monarr TOML config with all external Horizon sources disabled."""
    data_dir = profile_root / "data"
    tv_root = profile_root / "tv"
    movie_root = profile_root / "movies"
    dl_root = profile_root / "downloads"
    staging_dir = profile_root / "staging"
    for folder in (data_dir, tv_root, movie_root, dl_root, staging_dir):
        folder.mkdir(mode=0o700, exist_ok=True)
        os.chmod(folder, 0o700)

    config_path = profile_root / "monarr.toml"
    config_path.write_text(
        f"""[general]
data_dir="{data_dir}"
db_path="{db_path}"
shutdown_timeout_secs=5
log_level="warn"
lock_runtime_mutations=false

[modules]
indexers=false
bt_external=false
usenet=false
media_tv=false
media_movies=false
media_subtitles=false
media_feeds=false
crossseed=false
guardian=false
racer=false
transcode=false
integrity=false
collections=false
policy_sync=false
requests={str(requests_enabled).lower()}
retention=false
notifications=false
live_tv=false
horizon={str(horizon_enabled).lower()}
mediaserver=false
plex=false
web=true
mcp=false

[globe]
auto_detect_wan_home=false

[horizon]
sync_interval_secs=0
enrich_library=false
merge_into_calendar=false

[horizon.sources]
tvmaze=false
pogdesign=false
epguides=false
dvdsreleasedates=false
bluray_rss=false
the_numbers=false
wikipedia=false
tmdb=false
tvdb=false

[horizon.curator]
enabled=false
backend="disabled"

[web]
bind_addr="{HOST}:{port}"
auth_token="{auth_token}"
auth_bypass_local_lan=false
enable_ui=false
enable_mcp_http=false
enable_sonarr_compat=false
enable_radarr_compat=false
enable_lidarr_compat=false
enable_requests_portal=true
enable_seerr_compat=true
seerr_compat_api_key="{seerr_key}"

[storage]
download_roots=["{dl_root}"]
media_roots=["{tv_root}","{movie_root}"]
staging_dir="{staging_dir}"

[media]
tv_root="{tv_root}"
movie_root="{movie_root}"
auto_import_on_complete=false
tv_automation_enabled=false
movie_automation_enabled=false
""",
        encoding="utf-8",
    )
    os.chmod(config_path, 0o600)
    return config_path


def utc_now_rfc3339():
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _stat_token(st):
    """Format stat metadata matching crates/monarr-db/src/catalog/revision.rs::stamp."""
    if os.name == "posix":
        return (
            f"{st.st_dev}:{st.st_ino}:{st.st_size}:"
            f"{st.st_ctime_ns // 1_000_000_000}:{st.st_ctime_ns % 1_000_000_000}:"
            f"{st.st_mtime_ns // 1_000_000_000}:{st.st_mtime_ns % 1_000_000_000}"
        )
    return f"{st.st_size}:{st.st_mtime_ns}"


def _seed_synthetic_media_file(conn, movie_root, catalog_item_id, filename, now):
    """Create a private synthetic media file under movie_root and record its active revision."""
    media_path = movie_root / filename
    payload = f"monarr-p16-synthetic-media:{catalog_item_id}\n".encode("utf-8")
    media_path.write_bytes(payload)
    os.chmod(media_path, 0o600)

    digest = hashlib.sha256(media_path.read_bytes()).digest()
    st = os.stat(media_path, follow_symlinks=False)
    stat_token = _stat_token(st)
    media_file_id = f"mf-{uuid.uuid4().hex[:12]}"

    conn.execute(
        """INSERT INTO media_files (
            id, catalog_item_id, path, size_bytes, dev, ino, quality_label, imported_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)""",
        (
            media_file_id,
            catalog_item_id,
            str(media_path),
            st.st_size,
            st.st_dev,
            st.st_ino,
            "WEBDL-1080p",
            now,
        ),
    )
    conn.execute(
        """INSERT INTO media_file_revisions (
            media_file_id, sha256, stat_token
        ) VALUES (?, ?, ?)""",
        (media_file_id, digest, stat_token),
    )


def seed_offline_catalog_and_horizon(
    db_path, movie_root, alice_req_id, alice_forged_req_id, bob_req_id
):
    """While daemon is stopped, link available movie requests to catalog & seed Horizon candidates."""
    assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]
    now = utc_now_rfc3339()

    alice_cat_id = f"cat-alice-{uuid.uuid4().hex[:12]}"
    alice_forged_cat_id = f"cat-alice-forged-{uuid.uuid4().hex[:12]}"
    bob_cat_id = f"cat-bob-{uuid.uuid4().hex[:12]}"
    alice_hz_id = f"hz-alice-{uuid.uuid4().hex[:12]}"
    alice_forged_hz_id = f"hz-alice-forged-{uuid.uuid4().hex[:12]}"
    bob_hz_id = f"hz-bob-{uuid.uuid4().hex[:12]}"

    conn = sqlite3.connect(os.fspath(db_path))
    try:
        conn.execute("PRAGMA foreign_keys = ON")

        # 1. Private request titles are isolation sentinels. They must not also be
        # names of publicly visible catalog or Horizon (Trending) titles.
        # Keep identical provider IDs so eligibility exercises real links.
        conn.execute(
            """INSERT INTO catalog_items (
                id, kind, title, year, external_id, monitored, quality_profile,
                root_path, status, metadata_json, created_at, updated_at
            ) VALUES (?, 'movie', ?, ?, ?, 1, 'default', ?, 'available', ?, ?, ?)""",
            (
                alice_cat_id,
                "Public Sci-Fi Film",
                2024,
                "550001",
                str(movie_root),
                '{"tmdb_id":550001}',
                now,
                now,
            ),
        )
        conn.execute(
            """INSERT INTO catalog_items (
                id, kind, title, year, external_id, monitored, quality_profile,
                root_path, status, metadata_json, created_at, updated_at
            ) VALUES (?, 'movie', ?, ?, ?, 1, 'default', ?, 'available', ?, ?, ?)""",
            (
                alice_forged_cat_id,
                "Public Comedy Film",
                2024,
                "550002",
                str(movie_root),
                '{"tmdb_id":550002}',
                now,
                now,
            ),
        )
        conn.execute(
            """INSERT INTO catalog_items (
                id, kind, title, year, external_id, monitored, quality_profile,
                root_path, status, metadata_json, created_at, updated_at
            ) VALUES (?, 'movie', ?, ?, ?, 1, 'default', ?, 'available', ?, ?, ?)""",
            (
                bob_cat_id,
                "Public Documentary Film",
                2024,
                "603003",
                str(movie_root),
                '{"tmdb_id":603003}',
                now,
                now,
            ),
        )

        # 1b. Synthetic private files + active media_files & media_file_revisions for real catalogs.
        #     Leave alice_forged_cat_id without a physical file or media_files/revision row.
        _seed_synthetic_media_file(
            conn, movie_root, alice_cat_id, f"{alice_cat_id}.mkv", now
        )
        _seed_synthetic_media_file(
            conn, movie_root, bob_cat_id, f"{bob_cat_id}.mkv", now
        )

        # 2. Mark HTTP-seeded requests as available and linked to catalog.
        cur = conn.execute(
            """UPDATE media_requests
               SET status = 'available', media_status = 'available',
                   catalog_item_id = ?, updated_at = ?
               WHERE id = ?""",
            (alice_cat_id, now, alice_req_id),
        )
        assert cur.rowcount == 1, "expected Alice request row to update"

        cur = conn.execute(
            """UPDATE media_requests
               SET status = 'available', media_status = 'available',
                   catalog_item_id = ?, updated_at = ?
               WHERE id = ?""",
            (alice_forged_cat_id, now, alice_forged_req_id),
        )
        assert cur.rowcount == 1, "expected Alice forged request row to update"

        cur = conn.execute(
            """UPDATE media_requests
               SET status = 'available', media_status = 'available',
                   catalog_item_id = ?, updated_at = ?
               WHERE id = ?""",
            (bob_cat_id, now, bob_req_id),
        )
        assert cur.rowcount == 1, "expected Bob request row to update"

        # 3. Link catalog items to active Horizon metadata for local genre lookup.
        conn.execute(
            """INSERT INTO horizon_titles (
                id, kind, title, normalized_title, year, tmdb_id, tvdb_id, genre,
                popularity_users, heat_score, first_seen_at, status, curation_state,
                catalog_item_id, updated_at
            ) VALUES (?, 'movie', ?, ?, 2024, 550001, NULL, 'Sci-Fi, Thriller',
                      80, 100, ?, 'released', 'active', ?, ?)""",
            (alice_hz_id, "Public Sci-Fi Film", "public sci-fi film", now, alice_cat_id, now),
        )
        conn.execute(
            """INSERT INTO horizon_titles (
                id, kind, title, normalized_title, year, tmdb_id, tvdb_id, genre,
                popularity_users, heat_score, first_seen_at, status, curation_state,
                catalog_item_id, updated_at
            ) VALUES (?, 'movie', ?, ?, 2024, 550002, NULL, 'Comedy',
                      50, 60, ?, 'released', 'active', ?, ?)""",
            (
                alice_forged_hz_id,
                "Public Comedy Film",
                "public comedy film",
                now,
                alice_forged_cat_id,
                now,
            ),
        )
        conn.execute(
            """INSERT INTO horizon_titles (
                id, kind, title, normalized_title, year, tmdb_id, tvdb_id, genre,
                popularity_users, heat_score, first_seen_at, status, curation_state,
                catalog_item_id, updated_at
            ) VALUES (?, 'movie', ?, ?, 2024, 603003, NULL, 'Documentary',
                      60, 70, ?, 'released', 'active', ?, ?)""",
            (bob_hz_id, "Public Documentary Film", "public documentary film", now, bob_cat_id, now),
        )

        # 4. Active popular Horizon candidates (related movie + related TV + unrelated movie).
        conn.execute(
            """INSERT INTO horizon_titles (
                id, kind, title, normalized_title, year, tmdb_id, tvdb_id, genre,
                popularity_users, heat_score, first_seen_at, status, curation_state,
                catalog_item_id, updated_at
            ) VALUES (?, 'movie', ?, ?, 2026, 880001, NULL, 'Sci-Fi, Action',
                      500, 900, ?, 'upcoming', 'active', NULL, ?)""",
            ("hz-cand-movie-880001", "Horizon Sci-Fi Candidate", "horizon sci-fi candidate", now, now),
        )
        conn.execute(
            """INSERT INTO horizon_titles (
                id, kind, title, normalized_title, year, tmdb_id, tvdb_id, genre,
                popularity_users, heat_score, first_seen_at, status, curation_state,
                catalog_item_id, updated_at
            ) VALUES (?, 'tv', ?, ?, 2025, NULL, 770002, 'Thriller, Drama',
                      400, 800, ?, 'upcoming', 'active', NULL, ?)""",
            ("hz-cand-tv-770002", "Horizon Thriller Series", "horizon thriller series", now, now),
        )
        conn.execute(
            """INSERT INTO horizon_titles (
                id, kind, title, normalized_title, year, tmdb_id, tvdb_id, genre,
                popularity_users, heat_score, first_seen_at, status, curation_state,
                catalog_item_id, updated_at
            ) VALUES (?, 'movie', ?, ?, 2026, 880099, NULL, 'Comedy',
                      999, 999, ?, 'upcoming', 'active', NULL, ?)""",
            ("hz-unrelated-880099", "Unrelated Comedy", "unrelated comedy", now, now),
        )

        conn.commit()
    finally:
        conn.close()

    assert vb.query_sqlite_ro(db_path, "PRAGMA quick_check") == [("ok",)]


def assert_suggestions_payload(payload, *, expected_enabled, forbidden_terms=()):
    """Validate strict P16 suggestions response schema and zero-leakage invariants."""
    assert isinstance(payload, dict), "suggestions response must be a JSON object"
    assert set(payload.keys()) == {"enabled", "results"}, (
        f"unexpected top-level keys: {sorted(payload.keys())}"
    )
    assert payload["enabled"] is expected_enabled
    results = payload["results"]
    assert isinstance(results, list)
    assert len(results) <= 12
    if not expected_enabled:
        assert results == []
        return

    for item in results:
        assert isinstance(item, dict)
        assert set(item.keys()) == EXPECTED_RESULT_KEYS, (
            f"unexpected result keys: {sorted(item.keys())}"
        )
        assert item["kind"] in ("movie", "tv")
        assert isinstance(item["provider_id"], int) and item["provider_id"] > 0
        assert isinstance(item["title"], str) and item["title"]
        assert item["year"] is None or isinstance(item["year"], int)
        assert item["reason"] == EXPECTED_REASON

    serialized = repr(payload)
    for term in forbidden_terms:
        if term:
            assert term not in serialized, "suggestions payload leaked forbidden peer or secret data"


def put_headers(port, session_token):
    return {
        "Cookie": f"monarr_session={session_token}",
        "Host": f"{HOST}:{port}",
        "Origin": f"http://{HOST}:{port}",
    }


def run_verification(binary):
    active_children = []
    root = Path(tempfile.mkdtemp(prefix="monarr-p16-")).resolve()
    os.chmod(root, 0o700)

    try:
        home_dir = root / "home"
        tmp_dir = root / "tmp"
        cwd_dir = root / "cwd"
        for folder in (home_dir, tmp_dir, cwd_dir):
            folder.mkdir(mode=0o700)
        env = vb.private_env(tmp_dir, home_dir)

        db_path = root / "data" / "monarr.db"
        movie_root = root / "movies"
        auth_token = secrets.token_hex(32)
        seerr_key = secrets.token_hex(24)
        base_secrets = [auth_token, seerr_key, str(root), str(db_path)]

        # Boot 1: register two local requester users and seed normal requests via HTTP.
        port1 = vb.free_loopback_port()
        cfg1 = write_suggestions_config(
            root, port1, auth_token, seerr_key, db_path, horizon_enabled=True
        )
        proc1 = vb.boot_monarr(binary, cfg1, port1, env, cwd_dir, active_children)

        alice_pw = secrets.token_hex(16)
        bob_pw = secrets.token_hex(16)
        all_secrets = list(base_secrets) + [alice_pw, bob_pw]

        alice_user = vrs.create_user(
            port1, auth_token, "alice_p16_u1", "Alice Requester", alice_pw, all_secrets
        )
        bob_user = vrs.create_user(
            port1, auth_token, "bob_p16_u2", "Bob Requester", bob_pw, all_secrets
        )
        alice_sess = vrs.login_user(port1, "alice_p16_u1", alice_pw, all_secrets)
        bob_sess = vrs.login_user(port1, "bob_p16_u2", bob_pw, all_secrets)
        all_secrets.extend([alice_sess, bob_sess])

        alice_req = vrs.submit_session_request(
            port1,
            alice_sess,
            {"kind": "movie", "title": "Alice Watched Film", "tmdb_id": 550001},
            all_secrets,
        )
        alice_forged_req = vrs.submit_session_request(
            port1,
            alice_sess,
            {"kind": "movie", "title": "Alice Forged Available Film", "tmdb_id": 550002},
            all_secrets,
        )
        bob_req = vrs.submit_session_request(
            port1,
            bob_sess,
            {"kind": "movie", "title": "Bob Private Film", "tmdb_id": 603003},
            all_secrets,
        )
        alice_req_id = alice_req["id"]
        alice_forged_req_id = alice_forged_req["id"]
        bob_req_id = bob_req["id"]
        vb.stop_monarr(proc1, active_children)
        print("PASS boot1_seed_users_and_http_requests", flush=True)

        # Offline SQLite seed while stopped: link available movies to catalog + Horizon candidate.
        seed_offline_catalog_and_horizon(
            db_path, movie_root, alice_req_id, alice_forged_req_id, bob_req_id
        )
        print("PASS offline_sqlite_seed", flush=True)

        # Boot 2: horizon=true (all external sources disabled), exercise P16 suggestions flow.
        port2 = vb.free_loopback_port()
        cfg2 = write_suggestions_config(
            root, port2, auth_token, seerr_key, db_path, horizon_enabled=True
        )
        proc2 = vb.boot_monarr(binary, cfg2, port2, env, cwd_dir, active_children)

        forbidden_for_alice = list(all_secrets) + [
            bob_user["id"],
            bob_req_id,
            "Bob Private Film",
            "bob_p16_u2",
            "Bob Requester",
        ]
        forbidden_for_bob = list(all_secrets) + [
            alice_user["id"],
            alice_req_id,
            "Alice Watched Film",
            "alice_p16_u1",
            "Alice Requester",
        ]

        # 1. Unauthorized cookie, admin Bearer token, API key, query params, and CSRF origin denial.
        vrs.http_json(
            port2,
            "GET",
            SUGGESTIONS_PATH,
            all_secrets,
            expected=(401,),
            route_template=SUGGESTIONS_PATH,
        )
        vrs.http_json(
            port2,
            "GET",
            SUGGESTIONS_PATH,
            all_secrets,
            headers={"Cookie": "monarr_session=invalid-bogus-token"},
            expected=(401,),
            route_template=SUGGESTIONS_PATH,
        )
        vrs.http_json(
            port2,
            "GET",
            SUGGESTIONS_PATH,
            all_secrets,
            headers={"Authorization": f"Bearer {auth_token}"},
            expected=(401, 403),
            route_template=SUGGESTIONS_PATH,
        )
        vrs.http_json(
            port2,
            "PUT",
            SUGGESTIONS_PATH,
            all_secrets,
            headers={"Authorization": f"Bearer {auth_token}"},
            payload={"op": "consent", "enabled": True},
            expected=(401, 403),
            route_template=SUGGESTIONS_PATH,
        )
        vrs.http_json(
            port2,
            "GET",
            SUGGESTIONS_PATH,
            all_secrets,
            headers={"X-Api-Key": seerr_key},
            expected=(401, 403),
            route_template=SUGGESTIONS_PATH,
        )
        vrs.http_json(
            port2,
            "GET",
            f"{SUGGESTIONS_PATH}?user_id={bob_user['id']}",
            all_secrets,
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=(400,),
            route_template=SUGGESTIONS_PATH,
        )
        vrs.http_json(
            port2,
            "PUT",
            SUGGESTIONS_PATH,
            all_secrets,
            headers={
                "Cookie": f"monarr_session={alice_sess}",
                "Host": f"{HOST}:{port2}",
                "Origin": "https://evil.example",
            },
            payload={"op": "consent", "enabled": True},
            expected=(403,),
            route_template=SUGGESTIONS_PATH,
        )

        # 2. Initial GET is opted out; watched/dismiss before opt-in are denied.
        _, init_body, _ = vrs.http_json(
            port2,
            "GET",
            SUGGESTIONS_PATH,
            forbidden_for_alice,
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=(200,),
            route_template=SUGGESTIONS_PATH,
        )
        assert_suggestions_payload(
            init_body, expected_enabled=False, forbidden_terms=forbidden_for_alice
        )

        vrs.http_json(
            port2,
            "PUT",
            SUGGESTIONS_PATH,
            all_secrets,
            headers=put_headers(port2, alice_sess),
            payload={"op": "watched", "request_id": alice_req_id},
            expected=(403,),
            route_template=SUGGESTIONS_PATH,
        )

        # 3. Opt in (consent=true) -> enabled=true, results=[] before marking any watched.
        _, consent_body, _ = vrs.http_json(
            port2,
            "PUT",
            SUGGESTIONS_PATH,
            forbidden_for_alice,
            headers=put_headers(port2, alice_sess),
            payload={"op": "consent", "enabled": True},
            expected=(200,),
            route_template=SUGGESTIONS_PATH,
        )
        assert_suggestions_payload(
            consent_body, expected_enabled=True, forbidden_terms=forbidden_for_alice
        )
        assert consent_body["results"] == []

        # 4. Cross-user denial: Alice cannot mark Bob's available request watched or forge user_id.
        vrs.http_json(
            port2,
            "PUT",
            SUGGESTIONS_PATH,
            all_secrets,
            headers=put_headers(port2, alice_sess),
            payload={"op": "watched", "request_id": bob_req_id},
            expected=(403,),
            route_template=SUGGESTIONS_PATH,
        )
        vrs.http_json(
            port2,
            "PUT",
            SUGGESTIONS_PATH,
            all_secrets,
            headers=put_headers(port2, alice_sess),
            payload={"op": "watched", "request_id": alice_req_id, "user_id": bob_user["id"]},
            expected=(400,),
            route_template=SUGGESTIONS_PATH,
        )

        # 4b. Forged 'available' request without an active media_file/revision must be denied.
        vrs.http_json(
            port2,
            "PUT",
            SUGGESTIONS_PATH,
            all_secrets,
            headers=put_headers(port2, alice_sess),
            payload={"op": "watched", "request_id": alice_forged_req_id},
            expected=(403,),
            route_template=SUGGESTIONS_PATH,
        )
        _, after_forged_get, _ = vrs.http_json(
            port2,
            "GET",
            SUGGESTIONS_PATH,
            forbidden_for_alice,
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=(200,),
            route_template=SUGGESTIONS_PATH,
        )
        assert_suggestions_payload(
            after_forged_get, expected_enabled=True, forbidden_terms=forbidden_for_alice
        )
        assert after_forged_get["results"] == []

        # 5. Mark Alice's own available request watched -> personal preview from Horizon candidates.
        _, watched_body, _ = vrs.http_json(
            port2,
            "PUT",
            SUGGESTIONS_PATH,
            forbidden_for_alice,
            headers=put_headers(port2, alice_sess),
            payload={"op": "watched", "request_id": alice_req_id},
            expected=(200,),
            route_template=SUGGESTIONS_PATH,
        )
        assert_suggestions_payload(
            watched_body, expected_enabled=True, forbidden_terms=forbidden_for_alice
        )
        returned_keys = {(r["kind"], r["provider_id"]) for r in watched_body["results"]}
        assert returned_keys == {("movie", 880001), ("tv", 770002)}, (
            f"unexpected suggestion keys: {returned_keys}"
        )

        _, get_preview, _ = vrs.http_json(
            port2,
            "GET",
            SUGGESTIONS_PATH,
            forbidden_for_alice,
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=(200,),
            route_template=SUGGESTIONS_PATH,
        )
        assert get_preview == watched_body

        # Bob remains opted out with zero leakage of Alice's watched genres/suggestions.
        _, bob_get, _ = vrs.http_json(
            port2,
            "GET",
            SUGGESTIONS_PATH,
            forbidden_for_bob,
            headers={"Cookie": f"monarr_session={bob_sess}"},
            expected=(200,),
            route_template=SUGGESTIONS_PATH,
        )
        assert_suggestions_payload(bob_get, expected_enabled=False, forbidden_terms=forbidden_for_bob)

        # 6. Dismiss movie candidate -> removed from personal preview, TV candidate remains.
        _, after_dismiss, _ = vrs.http_json(
            port2,
            "PUT",
            SUGGESTIONS_PATH,
            forbidden_for_alice,
            headers=put_headers(port2, alice_sess),
            payload={"op": "dismiss", "kind": "movie", "provider_id": 880001},
            expected=(200,),
            route_template=SUGGESTIONS_PATH,
        )
        assert_suggestions_payload(
            after_dismiss, expected_enabled=True, forbidden_terms=forbidden_for_alice
        )
        assert [(r["kind"], r["provider_id"]) for r in after_dismiss["results"]] == [
            ("tv", 770002)
        ]

        # 7. No dispatch/auto-request side effects: Alice still has only her original request.
        _, alice_req_list, _ = vrs.http_json(
            port2,
            "GET",
            "/seerr/api/v1/request?take=20&skip=0&filter=all",
            forbidden_for_alice,
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=(200,),
            route_template="/seerr/api/v1/request",
        )
        assert {r["id"] for r in alice_req_list["results"]} == {
            alice_req_id,
            alice_forged_req_id,
        }
        vb.stop_monarr(proc2, active_children)
        print("PASS boot2_opt_in_preview_dismiss_and_isolation", flush=True)

        # Boot 3: reopen with horizon=false; GET is gated, opt-out remains allowed and erases data.
        port3 = vb.free_loopback_port()
        cfg3 = write_suggestions_config(
            root, port3, auth_token, seerr_key, db_path, horizon_enabled=False
        )
        proc3 = vb.boot_monarr(binary, cfg3, port3, env, cwd_dir, active_children)

        vrs.http_json(
            port3,
            "GET",
            SUGGESTIONS_PATH,
            all_secrets,
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=(503,),
            route_template=SUGGESTIONS_PATH,
        )
        _, opt_out_body, _ = vrs.http_json(
            port3,
            "PUT",
            SUGGESTIONS_PATH,
            forbidden_for_alice,
            headers=put_headers(port3, alice_sess),
            payload={"op": "consent", "enabled": False},
            expected=(200,),
            route_template=SUGGESTIONS_PATH,
        )
        assert_suggestions_payload(
            opt_out_body, expected_enabled=False, forbidden_terms=forbidden_for_alice
        )
        vb.stop_monarr(proc3, active_children)

        # Verify immediate cascade deletion in SQLite while stopped.
        alice_uid = alice_user["id"]
        assert (
            vb.query_sqlite_ro(
                db_path,
                "SELECT COUNT(*) FROM requester_suggestion_prefs WHERE user_id = ?",
                (alice_uid,),
            )
            == [(0,)]
        )
        assert (
            vb.query_sqlite_ro(
                db_path,
                "SELECT COUNT(*) FROM requester_watched_requests WHERE user_id = ?",
                (alice_uid,),
            )
            == [(0,)]
        )
        assert (
            vb.query_sqlite_ro(
                db_path,
                "SELECT COUNT(*) FROM requester_dismissed_titles WHERE user_id = ?",
                (alice_uid,),
            )
            == [(0,)]
        )
        print("PASS boot3_opt_out_erasure_with_horizon_off", flush=True)

        # Boot 4: reopen with horizon=true; verify opted-out state and that re-enabling has no prior history.
        port4 = vb.free_loopback_port()
        cfg4 = write_suggestions_config(
            root, port4, auth_token, seerr_key, db_path, horizon_enabled=True
        )
        proc4 = vb.boot_monarr(binary, cfg4, port4, env, cwd_dir, active_children)

        _, post_reopen, _ = vrs.http_json(
            port4,
            "GET",
            SUGGESTIONS_PATH,
            forbidden_for_alice,
            headers={"Cookie": f"monarr_session={alice_sess}"},
            expected=(200,),
            route_template=SUGGESTIONS_PATH,
        )
        assert_suggestions_payload(
            post_reopen, expected_enabled=False, forbidden_terms=forbidden_for_alice
        )

        _, re_opt_in, _ = vrs.http_json(
            port4,
            "PUT",
            SUGGESTIONS_PATH,
            forbidden_for_alice,
            headers=put_headers(port4, alice_sess),
            payload={"op": "consent", "enabled": True},
            expected=(200,),
            route_template=SUGGESTIONS_PATH,
        )
        assert_suggestions_payload(
            re_opt_in, expected_enabled=True, forbidden_terms=forbidden_for_alice
        )
        assert re_opt_in["results"] == []
        vb.stop_monarr(proc4, active_children)
        print("PASS all_request_suggestions_checks", flush=True)
    finally:
        for proc in list(active_children):
            try:
                vb.stop_monarr(proc, active_children)
            except Exception:
                pass
        vb.cleanup_tempdir(root)


def main(argv=None):
    args = vb.parse_args(sys.argv[1:] if argv is None else argv)
    binary = vb.validate_environment(args.binary)
    os.umask(0o077)
    run_verification(binary)
    return 0


if __name__ == "__main__":
    sys.excepthook = vb.redacted_excepthook
    raise SystemExit(main())
