"""Native Monarr Usenet helper for the isolated Linux first-library trial."""

import json
import os
import sqlite3
import stat

_SAFE_TRANSFER_STATES = frozenset({
    "queued",
    "fetching_metadata",
    "checking",
    "downloading",
    "seeding",
    "paused",
    "completed",
    "error",
})
_SAFE_CLIENT_STATES = frozenset({
    "verified",
    "failed",
    "needs_attention",
    "held",
    "verifying",
    "publishing",
    "pending_unpack",
    "retrying",
    "recheck",
    "daily_quota",
    "files_paused",
    "file_schedule",
    "dupe_backup",
    "scheduled_resume",
    "submission_unknown",
    "submission_sending",
})
_CORRUPT_CLIENT_STATES = ("failed", "needs_attention")


def _safe_enum(value, allowed: frozenset[str]) -> str:
    if value is None:
        return "none"
    if isinstance(value, str) and value in allowed:
        return value
    return "other"


def _checkpoint_states(checkpoint_raw: str | None) -> tuple[bool, str | None, str | None]:
    if checkpoint_raw is None:
        return False, None, None
    try:
        data = json.loads(checkpoint_raw)
    except (TypeError, json.JSONDecodeError):
        return True, None, None
    info = data.get("info") if isinstance(data, dict) else None
    if not isinstance(info, dict):
        return True, None, None
    return True, info.get("state"), info.get("client_state")


def checkpoint_state(checkpoint_raw: str | None) -> str | None:
    """Return the transfer state from a serialized DurableUsenet checkpoint."""
    _, state, _ = _checkpoint_states(checkpoint_raw)
    return state


def _db_job_states(query, hashes: tuple[str, ...]) -> dict[str, tuple]:
    rows = query(
        "SELECT info_hash,instance_id,removed,manifest IS NOT NULL,checkpoint "
        "FROM usenet_jobs WHERE info_hash IN (?,?,?)",
        hashes,
    )
    out = {}
    for info_hash, instance_id, removed, has_manifest, checkpoint_raw in rows:
        has_checkpoint, state, client_state = _checkpoint_states(checkpoint_raw)
        out[info_hash] = (
            instance_id,
            removed,
            has_manifest,
            int(has_checkpoint),
            state,
            client_state,
        )
    return out


def _api_job_states(api) -> dict[str, dict]:
    rows = api("transfers").get("transfers", [])
    return {
        row["info_hash"]: row
        for row in rows
        if isinstance(row, dict) and row.get("instance_id") == "usenet" and "info_hash" in row
    }


def pre_publication_ready(
    api,
    pack_hash: str,
    corrupt_hash: str,
    hold_hash: str,
) -> bool:
    """Return True when API transfers show pack verified, corrupt terminal error, and hold paused."""
    api_rows = _api_job_states(api)
    pack_api = api_rows.get(pack_hash)
    corrupt_api = api_rows.get(corrupt_hash)
    hold_api = api_rows.get(hold_hash)
    return (
        pack_api is not None
        and pack_api.get("state") == "completed"
        and pack_api.get("client_state") == "verified"
        and corrupt_api is not None
        and corrupt_api.get("state") == "error"
        and corrupt_api.get("client_state") in _CORRUPT_CLIENT_STATES
        and hold_api is not None
        and hold_api.get("state") == "paused"
    )


def pre_publication_diagnostics(
    query,
    api,
    pack_hash: str,
    corrupt_hash: str,
    hold_hash: str,
) -> dict:
    """Build redacted enum-only diagnostics of usenet_jobs and transfer list states."""
    targets = (("pack", pack_hash), ("corrupt", corrupt_hash), ("hold", hold_hash))
    try:
        db_rows = _db_job_states(query, (pack_hash, corrupt_hash, hold_hash))
        db_error = None
    except sqlite3.Error as err:
        db_rows = {}
        db_error = type(err).__name__
    try:
        api_rows = _api_job_states(api)
        api_error = None
    except Exception as err:
        api_rows = {}
        api_error = type(err).__name__

    db_diag = {}
    api_diag = {}
    for label, info_hash in targets:
        row = db_rows.get(info_hash)
        if row is None:
            db_diag[label] = {"present": False}
        else:
            instance_id, removed, has_manifest, has_checkpoint, state, client_state = row
            db_diag[label] = {
                "present": True,
                "instance": "usenet" if instance_id == "usenet" else "other",
                "removed": int(bool(removed)),
                "manifest": bool(has_manifest),
                "checkpoint": bool(has_checkpoint),
                "state": _safe_enum(state, _SAFE_TRANSFER_STATES),
                "client_state": _safe_enum(client_state, _SAFE_CLIENT_STATES),
            }
        api_row = api_rows.get(info_hash)
        if api_row is None:
            api_diag[label] = {"present": False}
        else:
            api_diag[label] = {
                "present": True,
                "state": _safe_enum(api_row.get("state"), _SAFE_TRANSFER_STATES),
                "client_state": _safe_enum(api_row.get("client_state"), _SAFE_CLIENT_STATES),
            }

    out = {"db": db_diag, "api": api_diag}
    if db_error:
        out["db_error"] = db_error
    if api_error:
        out["api_error"] = api_error
    return out


WORKER_DIR = "/scratch"
WORKER_SOCK = "/scratch/worker.sock"


def worker_ready(sock_path: str = WORKER_SOCK) -> bool:
    """Match Monarr's private directory, socket type and owner requirements."""
    try:
        root = os.lstat(os.path.dirname(sock_path))
        sock = os.lstat(sock_path)
        return (
            stat.S_ISDIR(root.st_mode)
            and stat.S_ISSOCK(sock.st_mode)
            and root.st_uid == sock.st_uid == os.geteuid()
            and (root.st_mode | sock.st_mode) & 0o077 == 0
        )
    except OSError:
        return False


def config(primary_port: int, backup_port: int, archive: bool = False) -> str:
    """Return the TOML fragment for native Monarr Usenet with 430 failover."""
    processing = ""
    if archive:
        processing = (
            "[usenet.processing]\n"
            "enabled=true\n"
            f'worker_dir="{WORKER_DIR}"\n'
            'par2_bin="monarr-par2"\n'
            'archive_bin="monarr-archive"\n'
        )
    return f"""[clients]
default_backend="usenet"
sync_interval_secs=2
[usenet]
default_instance="usenet"
download_dir="/jobs/source"
[[usenet.servers]]
name="primary"
host="127.0.0.1"
port={primary_port}
use_tls=false
connections=1
priority=0
[[usenet.servers]]
name="backup"
host="127.0.0.1"
port={backup_port}
use_tls=false
connections=1
priority=1
{processing}"""


def _assert_unmanifested_job(
    query,
    info_hash: str,
    expected_state: str,
    allowed_client_states: tuple[str, ...] | None = None,
) -> None:
    """Assert a non-pack control job has expected checkpoint state, no manifest, and zero publication."""
    rows = query(
        "SELECT instance_id,removed,manifest IS NULL,checkpoint "
        "FROM usenet_jobs WHERE info_hash=?",
        (info_hash,),
    )
    assert len(rows) == 1, rows
    instance_id, removed, no_manifest, checkpoint_raw = rows[0]
    has_checkpoint, state, client_state = _checkpoint_states(checkpoint_raw)
    assert (
        instance_id == "usenet"
        and removed == 0
        and no_manifest == 1
        and has_checkpoint
        and state == expected_state
        and (allowed_client_states is None or client_state in allowed_client_states)
    ), rows
    assert not query("SELECT 1 FROM transfer_bindings WHERE info_hash=?", (info_hash,))
    assert not query("SELECT 1 FROM transfer_file_bindings WHERE info_hash=?", (info_hash,))
    assert not query("SELECT 1 FROM media_files WHERE source_info_hash=?", (info_hash,))


def assert_corrupt_unmanifested(query, corrupt_hash: str) -> None:
    """Assert the damaged archive control has terminal error status, no manifest, and zero publication."""
    _assert_unmanifested_job(query, corrupt_hash, "error", _CORRUPT_CLIENT_STATES)


def assert_hold_paused(query, hold_hash: str) -> None:
    """Assert the paused control has paused status, no manifest, and zero publication."""
    _assert_unmanifested_job(query, hold_hash, "paused")


def assert_cancelled_cleanup(query, cancelled_hash: str, hold_hash: str) -> None:
    """Assert a cancelled native Usenet job has no active row or bindings and hold stays paused."""
    assert query(
        "SELECT COUNT(*) FROM usenet_jobs WHERE info_hash=? AND instance_id='usenet' AND removed=0",
        (cancelled_hash,),
    ) == [(0,)]
    assert not query("SELECT 1 FROM transfer_bindings WHERE info_hash=?", (cancelled_hash,))
    assert not query("SELECT 1 FROM transfer_file_bindings WHERE info_hash=?", (cancelled_hash,))
    assert not query("SELECT 1 FROM media_files WHERE source_info_hash=?", (cancelled_hash,))
    assert_hold_paused(query, hold_hash)


def assert_pre_publication(query, pack_hash: str, corrupt_hash: str, hold_hash: str) -> str:
    """Assert verified manifest before publication, damaged control isolation, and paused hold."""
    rows = query(
        "SELECT instance_id,removed,manifest,checkpoint "
        "FROM usenet_jobs WHERE info_hash=?",
        (pack_hash,),
    )
    assert len(rows) == 1, rows
    instance_id, removed, manifest, checkpoint_raw = rows[0]
    has_checkpoint, state, client_state = _checkpoint_states(checkpoint_raw)
    assert (
        instance_id == "usenet"
        and removed == 0
        and has_checkpoint
        and state == "completed"
        and client_state == "verified"
    ), rows
    assert manifest is not None
    assert not query(
        "SELECT 1 FROM transfer_file_bindings WHERE info_hash=? AND media_file_id IS NOT NULL",
        (pack_hash,),
    )
    assert not query("SELECT 1 FROM media_files WHERE source_info_hash=?", (pack_hash,))
    assert_corrupt_unmanifested(query, corrupt_hash)
    assert_hold_paused(query, hold_hash)
    return manifest


def assert_immutable_manifest(query, pack_hash: str, corrupt_hash: str, expected_manifest: str) -> None:
    """Assert pack manifest did not change across restarts and corrupt control stayed unpublished."""
    rows = query(
        "SELECT manifest FROM usenet_jobs WHERE info_hash=? AND instance_id='usenet' AND removed=0",
        (pack_hash,),
    )
    assert rows == [(expected_manifest,)], rows
    assert_corrupt_unmanifested(query, corrupt_hash)


def assert_completed(query, docs, titles) -> None:
    """Run read-only SQLite assertions for completed native Usenet jobs."""
    assert query("SELECT COUNT(*) FROM external_usenet_submissions", ()) == [(0,)]
    assert query("SELECT COUNT(*) FROM torrent_attempts", ()) == [(0,)]
    assert not query("SELECT 1 FROM transfer_recovery", ())
    assert query(
        "SELECT COUNT(*) FROM usenet_jobs WHERE instance_id='usenet' AND removed=0 "
        "AND manifest IS NOT NULL AND checkpoint IS NOT NULL",
        (),
    ) == [(len(titles),)]
    for key, title in titles.items():
        _, info_hash = docs[key]
        job_rows = query(
            "SELECT instance_id,removed,manifest IS NOT NULL,checkpoint IS NOT NULL "
            "FROM usenet_jobs WHERE info_hash=?",
            (info_hash,),
        )
        assert job_rows == [("usenet", 0, 1, 1)], (key, job_rows)
        binding_rows = query(
            "SELECT release_title,state,attempt_id FROM transfer_bindings WHERE info_hash=?",
            (info_hash,),
        )
        assert binding_rows == [(title, "imported", "")], (key, binding_rows)
        grab_rows = query(
            "SELECT outcome FROM grab_history WHERE info_hash=? AND release_title=?",
            (info_hash, title),
        )
        assert grab_rows == [("snatched",)], (key, grab_rows)
        slot_rows = query(
            "SELECT media_file_id IS NOT NULL FROM transfer_file_bindings WHERE info_hash=?",
            (info_hash,),
        )
        assert slot_rows and all(bound == 1 for (bound,) in slot_rows), (key, slot_rows)


def _regression_self_test() -> None:
    """Run offline in-memory regression checks for checkpoint readiness and redacted diagnostics."""
    import json

    conn = sqlite3.connect(":memory:")
    conn.executescript(
        """
        CREATE TABLE usenet_jobs (
            info_hash TEXT PRIMARY KEY,
            instance_id TEXT NOT NULL,
            checkpoint TEXT,
            generation TEXT,
            manifest TEXT,
            removed INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE transfer_bindings (info_hash TEXT PRIMARY KEY);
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

    pack_h, corrupt_h, hold_h = "a" * 40, "b" * 40, "c" * 40

    def upsert(info_hash: str, state: str, client_state, manifest: str | None) -> None:
        cp = json.dumps({"info": {"state": state, "client_state": client_state}})
        conn.execute(
            "INSERT OR REPLACE INTO usenet_jobs(info_hash,instance_id,checkpoint,manifest,removed,updated_at) "
            "VALUES(?,'usenet',?,?,0,'2026-01-01T00:00:00Z')",
            (info_hash, cp, manifest),
        )

    api_rows = []
    api = lambda path: {"transfers": api_rows} if path == "transfers" else {}

    # Incomplete / held states must not satisfy pre_publication_ready.
    upsert(pack_h, "checking", "verifying", None)
    upsert(corrupt_h, "error", "held", None)
    upsert(hold_h, "paused", None, None)
    api_rows[:] = [
        {"info_hash": pack_h, "instance_id": "usenet", "state": "checking", "client_state": "verifying"},
        {"info_hash": corrupt_h, "instance_id": "usenet", "state": "error", "client_state": "held"},
        {"info_hash": hold_h, "instance_id": "usenet", "state": "paused", "client_state": None},
    ]
    assert not pre_publication_ready(api, pack_h, corrupt_h, hold_h)

    # Valid pre-publication API state for both needs_attention and failed terminal corrupt states.
    upsert(pack_h, "completed", "verified", '{"info":{}}')
    api_rows[0]["state"], api_rows[0]["client_state"] = "completed", "verified"
    for corrupt_client_state in ("needs_attention", "failed"):
        upsert(corrupt_h, "error", corrupt_client_state, None)
        api_rows[1]["client_state"] = corrupt_client_state
        assert pre_publication_ready(api, pack_h, corrupt_h, hold_h)
        assert assert_pre_publication(q, pack_h, corrupt_h, hold_h) == '{"info":{}}'

    # Paused control drift in API must fail readiness without touching SQLite.
    api_rows[2]["state"] = "downloading"
    assert not pre_publication_ready(api, pack_h, corrupt_h, hold_h)
    api_rows[2]["state"] = "paused"

    # Corrupt with an unexpected manifest or hold drift in SQLite must fail assert_pre_publication.
    upsert(corrupt_h, "error", "needs_attention", '{"info":{}}')
    try:
        assert_pre_publication(q, pack_h, corrupt_h, hold_h)
    except AssertionError:
        pass
    else:
        raise AssertionError("expected manifested corrupt job to fail assert_pre_publication")
    upsert(corrupt_h, "error", "needs_attention", None)

    upsert(hold_h, "downloading", None, None)
    try:
        assert_pre_publication(q, pack_h, corrupt_h, hold_h)
    except AssertionError:
        pass
    else:
        raise AssertionError("expected non-paused hold job to fail assert_pre_publication")
    upsert(hold_h, "paused", None, None)

    # assert_pre_publication and assert_corrupt_unmanifested checks:
    # slots are built on consumption, so no preassigned media or slots are required.
    assert assert_pre_publication(q, pack_h, corrupt_h, hold_h) == '{"info":{}}'
    assert checkpoint_state('{"info":{"state":"paused","client_state":null}}') == "paused"
    assert checkpoint_state(None) is None
    assert 'worker_dir="/scratch"' in config(1119, 1120, archive=True)
    assert "worker_dir" not in config(1119, 1120, archive=False)
    assert not worker_ready("/nonexistent/worker.sock")

    # Preassigned media before publication must fail assert_pre_publication.
    conn.execute("INSERT INTO transfer_file_bindings VALUES(?,0,'episode-1','mf-1')", (pack_h,))
    try:
        assert_pre_publication(q, pack_h, corrupt_h, hold_h)
    except AssertionError:
        pass
    else:
        raise AssertionError("expected preassigned slot to fail assert_pre_publication")
    conn.execute("DELETE FROM transfer_file_bindings WHERE info_hash=?", (pack_h,))

    # Locked SQLite during run must still allow API diagnostics while reporting OperationalError.
    def locked_q(sql: str, params=()):
        raise sqlite3.OperationalError("database is locked")

    locked_diag = pre_publication_diagnostics(locked_q, api, pack_h, corrupt_h, hold_h)
    assert locked_diag["db_error"] == "OperationalError"
    assert locked_diag["api"]["pack"]["state"] == "completed"
    assert locked_diag["api"]["pack"]["client_state"] == "verified"
    assert locked_diag["api"]["hold"]["state"] == "paused"

    # Redacted diagnostics must map unknown/secret-like values to 'other'.
    upsert(corrupt_h, "https://secret.example/token=abc", "/private/path/leak", None)
    api_rows[1]["state"] = "secret-state"
    api_rows[1]["client_state"] = "https://user:pass@host/nzb"
    diag = pre_publication_diagnostics(q, api, pack_h, corrupt_h, hold_h)
    assert diag["db"]["corrupt"]["state"] == "other"
    assert diag["db"]["corrupt"]["client_state"] == "other"
    assert diag["api"]["corrupt"]["state"] == "other"
    assert diag["api"]["corrupt"]["client_state"] == "other"
    assert "secret" not in json.dumps(diag) and "/private/path" not in json.dumps(diag)

    # Cancelled native Usenet job cleanup must pass once removed=1 and fail while active.
    cancelled_h = "d" * 40
    upsert(cancelled_h, "downloading", None, None)
    try:
        assert_cancelled_cleanup(q, cancelled_h, hold_h)
    except AssertionError:
        pass
    else:
        raise AssertionError("expected active cancelled_h to fail assert_cancelled_cleanup")
    conn.execute("UPDATE usenet_jobs SET removed=1 WHERE info_hash=?", (cancelled_h,))
    assert_cancelled_cleanup(q, cancelled_h, hold_h)


if __name__ == "__main__":
    _regression_self_test()
