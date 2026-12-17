"""Protected Prowlarr and direct Newznab bound-grab helper for verify_first_library.py."""

import base64
import hashlib
import http.client
import json
import re
from pathlib import Path
from urllib.parse import urlencode


def assert_no_secrets(text: str, secrets_to_guard: tuple[str, ...]) -> None:
    """Assert none of the guarded secrets or upstream markers appear in text."""
    assert all(not secret or secret not in text for secret in secrets_to_guard)


_assert_no_secrets = assert_no_secrets


def prowlarr_call(raw, admin, path, data=None, expected=(200,), secrets_to_guard=()):
    """Call an authenticated Prowlarr v1 endpoint and assert no provider secrets leak."""
    verb = "GET" if data is None else "POST"
    status, body, _ = raw(
        8787,
        verb,
        "/prowlarr/api/v1/" + path,
        None if data is None else json.dumps(data),
        {"Authorization": "Bearer " + admin, "Content-Type": "application/json"},
    )
    if status not in expected:
        print("PROWLARR HTTP", status, path.split("?")[0].split("/")[-1], flush=True)
        raise AssertionError()
    text = body.decode("utf-8", errors="replace")
    _assert_no_secrets(text, secrets_to_guard)
    return json.loads(text) if text else None


def grab_pack(raw, admin, item, title, node_ids, revision, feed_key, doc_token, adds, gets, lost):
    """Resolve and submit the bound pack grab via authenticated Prowlarr v1 search."""
    assert raw(8787, "GET", "/prowlarr/api/v1/downloadclient")[0] == 401
    search_query = "search?" + urlencode(
        dict(query="Night Ferry", type="tvsearch", indexerIds="fixture")
    )
    assert raw(8787, "GET", "/prowlarr/api/v1/" + search_query)[0] == 401

    secrets_to_guard = (feed_key, doc_token, "private-", "127.0.0.1:19099")
    clients = prowlarr_call(raw, admin, "downloadclient", secrets_to_guard=secrets_to_guard)
    origin, = [c for c in clients if c.get("name") == "origin" and c.get("protocol") == "usenet"]
    client_id = origin["id"]
    assert isinstance(client_id, int) and client_id > 0

    results = prowlarr_call(raw, admin, search_query, secrets_to_guard=secrets_to_guard)
    chosen, = [r for r in results if r.get("title") == title]
    provider = chosen["indexerId"]
    guid = chosen["guid"]
    assert isinstance(provider, int) and provider > 0
    assert re.fullmatch(r"[a-f0-9]{32}", guid)
    assert chosen["downloadUrl"] == f"/prowlarr/api/v1/download/{provider}/{guid}"
    assert chosen["protocol"] == "usenet"

    body = {
        "indexerId": provider,
        "guid": guid,
        "downloadClientId": client_id,
        "catalogItemId": item,
        "nodeIds": list(node_ids),
        "protocol": "usenet",
        "category": "tv",
        "policyRevision": revision,
    }
    for bad_patch, expected_code in [
        ({"guid": "0" * 32}, 404),
        ({"policyRevision": "0" * 64}, 403),
        ({"policyRevision": None}, 400),
        ({"policyRevision": "invalid"}, 400),
    ]:
        prowlarr_call(
            raw,
            admin,
            "search",
            dict(body, **bad_patch),
            expected=(expected_code,),
            secrets_to_guard=secrets_to_guard,
        )
        assert not adds and not gets and not lost.is_set()

    code, reply, _ = raw(
        8787,
        "POST",
        "/prowlarr/api/v1/search",
        json.dumps(body),
        {"Authorization": "Bearer " + admin, "Content-Type": "application/json"},
    )
    _assert_no_secrets(reply.decode("utf-8", errors="replace"), secrets_to_guard)
    if not lost.is_set() or not 400 <= code < 600:
        print("protected submission", code, lost.is_set(), flush=True)
        raise AssertionError()
    print("PASS authenticated Prowlarr bound pack grab, forged guid & stale/null policy refused")


def _default_post_headers(host: str, port: int, path: str, body: str, headers: dict[str, str]):
    conn = http.client.HTTPConnection(host, port, timeout=25)
    try:
        conn.request("POST", path, body, headers)
        reply = conn.getresponse()
        return reply.status, [(k.lower(), v) for k, v in reply.getheaders()]
    finally:
        # Drop the response body to simulate a lost acknowledgement without retrying.
        conn.close()


def grab_pack_native(
    raw,
    api,
    query,
    admin,
    item,
    pack_hash,
    obj,
    feed_key,
    doc_token,
    adds,
    gets,
    lost,
    post_headers=None,
):
    """Verify policy guards, submit native pack grab with lost ack, and read back safely."""
    secrets_to_guard = tuple(
        s for s in (feed_key, doc_token, "private-", "127.0.0.1:19099", admin) if s
    )
    grab_path = f"/api/v1/library/{item}/grab"
    auth_headers = {"Authorization": "Bearer " + admin, "Content-Type": "application/json"}

    unauth_code, unauth_body, _ = raw(8787, "POST", grab_path, json.dumps(obj), {"Content-Type": "application/json"})
    assert unauth_code == 401, unauth_code
    assert_no_secrets(unauth_body.decode("utf-8", errors="replace"), secrets_to_guard)

    for bad, expected in [("0" * 64, 403), (None, 400)]:
        invalid = dict(obj, force=True, policy_revision=bad)
        code, reply, _ = raw(8787, "POST", grab_path, json.dumps(invalid), auth_headers)
        assert code == expected, (code, expected)
        assert_no_secrets(reply.decode("utf-8", errors="replace"), secrets_to_guard)
        assert not adds and not gets and not lost.is_set()
        pre_transfers = api("transfers")
        assert_no_secrets(json.dumps(pre_transfers), secrets_to_guard)
        assert not any(
            isinstance(row, dict) and row.get("info_hash") == pack_hash
            for row in pre_transfers.get("transfers", [])
        )
        if query is not None:
            assert query("SELECT COUNT(*) FROM external_usenet_submissions") == [(0,)]
            assert not query("SELECT 1 FROM grab_history WHERE info_hash=?", (pack_hash,))
            assert not query("SELECT 1 FROM transfer_bindings WHERE info_hash=?", (pack_hash,))
            assert not query("SELECT 1 FROM usenet_jobs WHERE info_hash=?", (pack_hash,))

    sender = post_headers or (lambda p, b, h: _default_post_headers("127.0.0.1", 8787, p, b, h))
    status, hdrs = sender(grab_path, json.dumps(obj), auth_headers)
    assert status in (200, 201, 202), status
    assert_no_secrets(json.dumps(hdrs), secrets_to_guard)
    lost.set()
    adds.append("pack")

    transfers = api("transfers")
    assert_no_secrets(json.dumps(transfers), secrets_to_guard)
    matches = [
        row for row in transfers.get("transfers", [])
        if isinstance(row, dict)
        and row.get("info_hash") == pack_hash
        and row.get("instance_id") == "usenet"
    ]
    assert len(matches) == 1
    assert gets == ["pack"], gets
    print("PASS direct Newznab protected pack grab, lost ack simulated, stale/null policy refused", flush=True)


def assert_no_db_leaks(query, secrets_to_guard: tuple[str, ...]) -> None:
    """Assert guarded secrets and upstream markers are absent from persisted Usenet/grab tables."""
    guarded = tuple(s for s in secrets_to_guard if s)
    if not guarded:
        return
    rows = []
    rows.extend(query("SELECT info_hash,instance_id,checkpoint,manifest FROM usenet_jobs"))
    rows.extend(query("SELECT id,info_hash,grab_explanation_json FROM transfer_bindings"))
    rows.extend(query("SELECT info_hash,release_title FROM grab_history"))
    for row in rows:
        for col in row:
            if col is not None:
                assert_no_secrets(str(col), guarded)


def assert_pre_grab_policy_denials_clean(query, pack_hash: str, hold_hash: str) -> None:
    """Assert offline SQLite has zero grab/submission rows after policy denials before pack grab."""
    assert query("SELECT COUNT(*) FROM external_usenet_submissions") == [(0,)]
    assert query("SELECT COUNT(*) FROM grab_history") == [(0,)]
    assert query("SELECT COUNT(*) FROM transfer_bindings") == [(0,)]
    assert query("SELECT COUNT(*) FROM transfer_file_bindings") == [(0,)]
    assert query("SELECT COUNT(*) FROM usenet_jobs WHERE info_hash != ?", (hold_hash,)) == [(0,)]
    assert not query("SELECT 1 FROM usenet_jobs WHERE info_hash=?", (pack_hash,))


def assert_mid_download_quota_crash(
    query,
    pack_hash: str,
    hold_hash: str,
    expected_generation: str,
) -> None:
    """Assert offline mid-download daily_quota crash state before corrupt submission."""
    rows = query(
        "SELECT instance_id,removed,manifest IS NULL,generation,checkpoint "
        "FROM usenet_jobs WHERE info_hash=?",
        (pack_hash,),
    )
    assert len(rows) == 1, rows
    inst, rem, no_manifest, gen, cp_raw = rows[0]
    assert (inst, rem, no_manifest, gen) == ("usenet", 0, 1, expected_generation), rows
    cp = json.loads(cp_raw)
    assert cp.get("completed_segments") == [[0, 0]], cp.get("completed_segments")
    info = cp.get("info") or {}
    assert info.get("client_state") == "daily_quota", info.get("client_state")
    assert isinstance(info.get("downloaded_bytes"), int) and info["downloaded_bytes"] > 0
    assert not query("SELECT 1 FROM media_files")
    assert not query("SELECT 1 FROM transfer_file_bindings")
    assert query("SELECT COUNT(*) FROM usenet_jobs WHERE info_hash=?", (hold_hash,)) == [(1,)]


def replay_corrupt_pre_publication(
    raw,
    api,
    admin: str,
    corrupt_doc: bytes,
    corrupt_hash: str,
    secrets_to_guard: tuple[str, ...],
) -> None:
    """Replay the same corrupt NZB after pre-publication restart and verify held terminal state."""
    payload = json.dumps({
        "nzb_base64": base64.b64encode(corrupt_doc).decode("ascii"),
        "category": "tv",
        "instance_id": "usenet",
    })
    code, body, _ = raw(
        8787,
        "POST",
        "/api/v1/transfers",
        payload,
        {"Authorization": "Bearer " + admin, "Content-Type": "application/json"},
    )
    text = body.decode("utf-8", errors="replace")
    assert_no_secrets(text, secrets_to_guard)
    if code in (200, 201, 202):
        parsed = json.loads(text)
        assert parsed.get("info_hash") == corrupt_hash, parsed
    else:
        assert 400 <= code < 500, code

    transfers = api("transfers")
    assert_no_secrets(json.dumps(transfers), secrets_to_guard)
    corrupt_rows = [
        r for r in transfers.get("transfers", [])
        if isinstance(r, dict)
        and r.get("info_hash") == corrupt_hash
        and r.get("instance_id") == "usenet"
    ]
    assert len(corrupt_rows) == 1, corrupt_rows
    assert corrupt_rows[0].get("state") == "error", corrupt_rows[0]
    assert corrupt_rows[0].get("client_state") in ("failed", "needs_attention"), corrupt_rows[0]


def assert_corrupt_replay_unchanged(
    query,
    corrupt_hash: str,
    expected_generation: str,
    expected_client_state: str,
) -> None:
    """Assert offline SQLite kept exact corrupt job identity, generation, and zero publication."""
    rows = query(
        "SELECT instance_id,generation,removed,manifest IS NULL,checkpoint "
        "FROM usenet_jobs WHERE info_hash=?",
        (corrupt_hash,),
    )
    assert len(rows) == 1, rows
    inst, gen, rem, no_manifest, cp_raw = rows[0]
    assert (inst, gen, rem, no_manifest) == ("usenet", expected_generation, 0, 1), rows
    info = json.loads(cp_raw)["info"]
    assert info["state"] == "error", info
    assert info["client_state"] == expected_client_state, info
    assert not query("SELECT 1 FROM transfer_bindings WHERE info_hash=?", (corrupt_hash,))
    assert not query("SELECT 1 FROM transfer_file_bindings WHERE info_hash=?", (corrupt_hash,))
    assert not query("SELECT 1 FROM media_files WHERE source_info_hash=?", (corrupt_hash,))


def assert_post_manifest_e01(
    query, driver, tv, pack_title, pack_hash, pack_nzb, remote_id, names, samples
):
    """Assert single persisted submission, grab history, and pack manifest at E01 crash."""
    if driver == "native":
        assert query("SELECT COUNT(*) FROM external_usenet_submissions") == [(0,)]
        grabs = query(
            "SELECT info_hash,catalog_item_id,release_title,indexer_id,outcome FROM grab_history"
        )
        assert grabs == [(pack_hash, tv, pack_title, "fixture", "snatched")]
        jobs = query(
            "SELECT info_hash,instance_id,generation,removed,manifest "
            "FROM usenet_jobs WHERE removed=0 AND manifest IS NOT NULL"
        )
        assert len(jobs) == 1
        j_hash, j_inst, j_gen, j_rem, j_manifest = jobs[0]
        assert (j_hash, j_inst, j_rem) == (pack_hash, "usenet", 0) and j_gen
    else:
        subs = query(
            "SELECT state,driver,instance_id,info_hash,category,remote_id,nzb_sha256,generation "
            "FROM external_usenet_submissions"
        )
        assert len(subs) == 1
        gen = subs[0][7]
        assert subs == [(
            "accepted",
            driver,
            "origin",
            pack_hash,
            "tv",
            remote_id,
            hashlib.sha256(pack_nzb).hexdigest(),
            gen,
        )]

        grabs = query(
            "SELECT info_hash,catalog_item_id,release_title,indexer_id,outcome FROM grab_history"
        )
        assert grabs == [(pack_hash, tv, pack_title, "fixture", "snatched")]

        jobs = query(
            "SELECT info_hash,instance_id,generation,removed,manifest "
            "FROM usenet_jobs WHERE removed=0 AND manifest IS NOT NULL"
        )
        assert len(jobs) == 1
        j_hash, j_inst, j_gen, j_rem, j_manifest = jobs[0]
        assert (j_hash, j_inst, j_gen, j_rem) == (pack_hash, "origin", gen, 0)
    manifest = json.loads(j_manifest)
    info = manifest["info"]
    assert info["state"] == "completed" and info["progress"] == 1
    files = info["files"]
    stamps = manifest["stamps"]
    assert len(files) == 2 and len(stamps) == 2

    expected_by_name = {names["e1"]: samples["e1"], names["e2"]: samples["e2"]}
    seen = set()
    source_root = Path("/jobs/source").resolve()
    for entry, stamp in zip(files, stamps):
        path = Path(entry["path"])
        name = path.name
        assert name in expected_by_name and name not in seen
        seen.add(name)
        expected_bytes = expected_by_name[name]
        assert entry["size_bytes"] == len(expected_bytes)
        assert entry["progress"] == 1
        assert path.is_absolute() and path.is_relative_to("/jobs/source")
        assert not path.is_symlink() and path.is_file()
        assert path.resolve().is_relative_to(source_root)
        assert path.read_bytes() == expected_bytes
        stat = path.stat()
        assert (stamp["device"], stamp["inode"], stamp["modified_ns"]) == (
            stat.st_dev,
            stat.st_ino,
            stat.st_mtime_ns,
        )
    assert seen == set(expected_by_name)
    if driver == "native":
        print("PASS zero external submissions, one grab history, one native pack manifest at E01 crash")
    else:
        print("PASS one external submission, one grab history, one pack manifest at E01 crash")


def _regression_self_test() -> None:
    """Run offline in-memory regression checks for native protected pack grab and leak guards."""
    import sqlite3
    import threading

    conn = sqlite3.connect(":memory:")
    conn.executescript(
        """
        CREATE TABLE external_usenet_submissions (id INTEGER PRIMARY KEY);
        CREATE TABLE grab_history (
            info_hash TEXT NOT NULL,
            catalog_item_id TEXT NOT NULL,
            release_title TEXT NOT NULL,
            indexer_id TEXT NOT NULL,
            outcome TEXT NOT NULL
        );
        CREATE TABLE transfer_bindings (
            id TEXT PRIMARY KEY,
            info_hash TEXT NOT NULL,
            grab_explanation_json TEXT NOT NULL
        );
        CREATE TABLE usenet_jobs (
            info_hash TEXT PRIMARY KEY,
            instance_id TEXT NOT NULL,
            checkpoint TEXT,
            generation TEXT,
            manifest TEXT,
            removed INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE transfer_file_bindings (
            info_hash TEXT NOT NULL,
            file_index INTEGER NOT NULL,
            catalog_node_id TEXT NOT NULL,
            media_file_id TEXT
        );
        CREATE TABLE media_files (source_info_hash TEXT);
        """
    )

    def q(sql: str, params=()):
        return conn.execute(sql, params).fetchall()

    feed_key = "feedsecret123"
    doc_token = "doctoken456"
    admin = "admintoken789"
    pack_hash = "a" * 40
    adds = []
    gets = []
    lost = threading.Event()

    def mock_raw(port, method, path, body=None, headers=None):
        if "Authorization" not in (headers or {}):
            return 401, b'{"error":"unauthorized"}', {}
        parsed = json.loads(body)
        if parsed.get("policy_revision") == "0" * 64:
            return 403, b'{"error":"stale policy_revision"}', {}
        return 400, b'{"error":"missing policy_revision"}', {}

    def mock_post_headers(path, body, headers):
        gets.append("pack")
        return 202, [("content-type", "application/json")]

    def mock_api(path):
        assert path == "transfers"
        if not gets:
            return {"transfers": []}
        return {"transfers": [{"info_hash": pack_hash, "instance_id": "usenet", "state": "queued"}]}

    grab_pack_native(
        mock_raw,
        mock_api,
        q,
        admin,
        "tv-1",
        pack_hash,
        {"candidate": {"title": "Night.Ferry.S01"}, "node_ids": ["episode-1", "episode-2"], "policy_revision": "b" * 64},
        feed_key,
        doc_token,
        adds,
        gets,
        lost,
        post_headers=mock_post_headers,
    )
    assert adds == ["pack"] and gets == ["pack"] and lost.is_set()

    # Live-daemon path passes query=None while SQLite is exclusively locked.
    adds_live = []
    gets_live = []
    lost_live = threading.Event()
    grab_pack_native(
        mock_raw,
        lambda path: {"transfers": [{"info_hash": pack_hash, "instance_id": "usenet", "state": "queued"}] if gets_live else []},
        None,
        admin,
        "tv-1",
        pack_hash,
        {"candidate": {"title": "Night.Ferry.S01"}, "node_ids": ["episode-1", "episode-2"], "policy_revision": "b" * 64},
        feed_key,
        doc_token,
        adds_live,
        gets_live,
        lost_live,
        post_headers=lambda p, b, h: (gets_live.append("pack"), (202, [("content-type", "application/json")]))[1],
    )
    assert adds_live == ["pack"] and gets_live == ["pack"] and lost_live.is_set()

    # Leak check must catch secret exposure in DB rows.
    conn.execute(
        "INSERT INTO grab_history VALUES(?,?,?,?,?)",
        (pack_hash, "tv-1", "Night.Ferry.S01", "fixture", "snatched"),
    )
    conn.execute(
        "INSERT INTO transfer_bindings VALUES('b-1', ?, '{}')",
        (pack_hash,),
    )
    conn.execute(
        "INSERT INTO usenet_jobs VALUES(?, 'usenet', '{}', 'gen-1', NULL, 0)",
        (pack_hash,),
    )
    assert_no_db_leaks(q, (feed_key, doc_token, "private-", "127.0.0.1:19099", admin))

    conn.execute("UPDATE transfer_bindings SET grab_explanation_json=? WHERE id='b-1'", (f'{{"url":"http://127.0.0.1:19099/get/pack?token={doc_token}"}}',))
    try:
        assert_no_db_leaks(q, (feed_key, doc_token, "private-", "127.0.0.1:19099", admin))
    except AssertionError:
        pass
    else:
        raise AssertionError("expected assert_no_db_leaks to fail on leaked doc_token")

    # Offline P06-D restart-proof helpers: pre-grab clean, mid-download quota crash, corrupt replay.
    hold_hash = "c" * 40
    corrupt_hash = "d" * 40
    conn.execute("DELETE FROM grab_history")
    conn.execute("DELETE FROM transfer_bindings")
    conn.execute("DELETE FROM usenet_jobs")
    conn.execute(
        "INSERT INTO usenet_jobs VALUES(?, 'usenet', '{\"info\":{\"state\":\"paused\"}}', 'gen-hold', NULL, 0)",
        (hold_hash,),
    )
    assert_pre_grab_policy_denials_clean(q, pack_hash, hold_hash)

    quota_cp = json.dumps({
        "completed_segments": [[0, 0]],
        "info": {"state": "downloading", "client_state": "daily_quota", "downloaded_bytes": 1024},
    })
    conn.execute(
        "INSERT INTO usenet_jobs VALUES(?, 'usenet', ?, 'gen-pack-1', NULL, 0)",
        (pack_hash, quota_cp),
    )
    assert_mid_download_quota_crash(q, pack_hash, hold_hash, "gen-pack-1")

    corrupt_cp = json.dumps({"info": {"state": "error", "client_state": "needs_attention"}})
    conn.execute(
        "INSERT INTO usenet_jobs VALUES(?, 'usenet', ?, 'gen-corrupt-1', NULL, 0)",
        (corrupt_hash, corrupt_cp),
    )
    replay_corrupt_pre_publication(
        lambda port, method, path, body=None, headers=None: (409, b'{"error":"already_exists"}', {}),
        lambda path: {
            "transfers": [
                {"info_hash": corrupt_hash, "instance_id": "usenet", "state": "error", "client_state": "needs_attention"},
            ]
        },
        admin,
        b"<nzb/>",
        corrupt_hash,
        (feed_key, doc_token, "private-", "127.0.0.1:19099", admin),
    )
    replay_corrupt_pre_publication(
        lambda port, method, path, body=None, headers=None: (202, json.dumps({"info_hash": corrupt_hash}).encode(), {}),
        lambda path: {
            "transfers": [
                {"info_hash": corrupt_hash, "instance_id": "usenet", "state": "error", "client_state": "failed"},
            ]
        },
        admin,
        b"<nzb/>",
        corrupt_hash,
        (feed_key, doc_token, "private-", "127.0.0.1:19099", admin),
    )
    assert_corrupt_replay_unchanged(q, corrupt_hash, "gen-corrupt-1", "needs_attention")


if __name__ == "__main__":
    _regression_self_test()
