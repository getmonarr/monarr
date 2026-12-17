#!/usr/bin/env python3
"""Opt-in pending transfer duties helper for P18-C snapshot/restore/return verification."""

from __future__ import annotations

import json
import os
import shutil
import sqlite3
import sys
import tempfile
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_offline_snapshot as vos  # noqa: E402

SYNTHETIC_RULE_ID = "trk-synthetic-duty"
SYNTHETIC_TRACKER_DOMAIN = "loopback.invalid"
SYNTHETIC_DISPLAY_NAME = "Synthetic Protected Duty"
SYNTHETIC_TRACKER_TAG = "keep"
STRIKES_KV_KEY = "guardian.cleanuperr_strikes"
DEFAULT_SEED_TIMESTAMP = "2026-12-13T00:00:00Z"


def _assert_regular_file(path: Path, *, label: str) -> Path:
    resolved = Path(path)
    assert not resolved.is_symlink(), f"{label} must not be a symlink: {resolved}"
    assert resolved.is_file(), f"{label} must be an existing regular file: {resolved}"
    return resolved


def assert_guardian_disabled(config_path: Path, *, label: str = "config") -> None:
    """Verify [modules].guardian is explicitly false so no live Guardian actions can run."""
    cfg = _assert_regular_file(config_path, label=f"{label} config")
    raw = cfg.read_text(encoding="utf-8")
    if sys.version_info >= (3, 11):
        import tomllib

        parsed = tomllib.loads(raw)
        modules = parsed.get("modules")
        assert isinstance(modules, dict), f"{label}: missing [modules] section"
        assert modules.get("guardian") is False, (
            f"{label}: expected modules.guardian = false, got {modules.get('guardian')!r}"
        )
        return

    in_modules = False
    guardian_val: str | None = None
    for line in raw.splitlines():
        stripped = line.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            in_modules = stripped[1:-1].strip() == "modules"
            continue
        if in_modules and "=" in stripped and not stripped.startswith("#"):
            key, val = stripped.split("=", 1)
            if key.strip() == "guardian":
                guardian_val = val.split("#", 1)[0].strip()
                break
    assert guardian_val == "false", (
        f"{label}: expected modules.guardian = false, got {guardian_val!r}"
    )


def _normalize_job_and_hash(job_id: str, info_hash: str) -> tuple[str, str]:
    norm_job = job_id.strip()
    norm_hash = info_hash.strip().lower()
    assert norm_job, "job_id must not be empty"
    assert norm_hash and all(c in "0123456789abcdef" for c in norm_hash), (
        "info_hash must be a non-empty hexadecimal string"
    )
    return norm_job, norm_hash


def _assert_live_job_and_hash(db_path: Path, *, job_id: str, info_hash: str, label: str) -> None:
    attempts = vos.query_sqlite_ro(
        db_path,
        "SELECT job_id, driver, instance_id, lower(info_hash), generation, explicit_owner, ended_at "
        "FROM torrent_attempts WHERE job_id = ? AND lower(info_hash) = ?",
        (job_id, info_hash),
    )
    assert len(attempts) == 1, f"{label}: expected 1 torrent_attempts row for {job_id}/{info_hash}"
    _, _, _, _, generation, _, ended_at = attempts[0]
    assert generation == 1 and ended_at is None, (
        f"{label}: expected active generation=1 attempt for {job_id}/{info_hash}"
    )

    bindings = vos.query_sqlite_ro(
        db_path,
        "SELECT id, lower(info_hash), attempt_id, blocklisted "
        "FROM transfer_bindings WHERE id = ? AND lower(info_hash) = ?",
        (job_id, info_hash),
    )
    assert len(bindings) == 1, f"{label}: expected 1 transfer_bindings row for {job_id}/{info_hash}"
    _, _, attempt_id, blocklisted = bindings[0]
    assert attempt_id == job_id and blocklisted == 0, (
        f"{label}: unexpected transfer_bindings owner/blocklist state: {bindings[0]!r}"
    )


def seed_pending_duties(
    db_path: Path,
    *,
    job_id: str,
    info_hash: str,
    config_path: Path | None = None,
    timestamp: str = DEFAULT_SEED_TIMESTAMP,
) -> dict[str, Any]:
    """Seed one synthetic protected tracker rule and persisted strike timer at quiescent source."""
    db_file = _assert_regular_file(db_path, label="source db")
    vos.assert_no_sqlite_sidecars(db_file, context="source database before seeding duties")
    if config_path is not None:
        assert_guardian_disabled(config_path, label="source_before_snapshot")

    norm_job, norm_hash = _normalize_job_and_hash(job_id, info_hash)
    _assert_live_job_and_hash(
        db_file, job_id=norm_job, info_hash=norm_hash, label="seed_pending_duties"
    )

    tables = {
        row[0]
        for row in vos.query_sqlite_ro(
            db_file,
            "SELECT name FROM sqlite_master WHERE type='table' "
            "AND name IN ('guardian_tracker_rules', 'kv_settings')",
        )
    }
    assert tables == {"guardian_tracker_rules", "kv_settings"}, (
        f"missing required guardian/kv tables in {db_file}: {sorted(tables)}"
    )
    assert (
        vos.query_sqlite_ro(
            db_file,
            "SELECT id FROM guardian_tracker_rules WHERE id = ? OR tracker_domain = ?",
            (SYNTHETIC_RULE_ID, SYNTHETIC_TRACKER_DOMAIN),
        )
        == []
    ), "synthetic guardian_tracker_rules row already present before seeding"
    assert (
        vos.query_sqlite_ro(
            db_file,
            "SELECT key FROM kv_settings WHERE key = ?",
            (STRIKES_KV_KEY,),
        )
        == []
    ), f"{STRIKES_KV_KEY} already present before seeding"

    strike_payload = {
        "entries": {
            norm_hash: {
                "downloaded_bytes": 1024,
                "progress_bits": 16384,
                "stalled_strikes": 1,
                "slow_strikes": 0,
                "first_stalled_at": timestamp,
                "first_slow_at": None,
            }
        }
    }
    strike_json = json.dumps(strike_payload, separators=(",", ":"), sort_keys=True)

    conn = sqlite3.connect(str(db_file))
    try:
        conn.execute("PRAGMA foreign_keys = ON")
        conn.execute("PRAGMA busy_timeout = 5000")
        conn.execute(
            "INSERT INTO guardian_tracker_rules ("
            "id, tracker_domain, display_name, tracker_tag, "
            "min_seed_hours, min_ratio, max_seed_days, max_ratio, max_inactive_days, "
            "enforce_hnr, protect_bonus_points, delete_policy, priority, enabled, updated_at"
            ") VALUES (?, ?, ?, ?, ?, ?, NULL, NULL, NULL, 1, 1, 'safe_hardlink', 100, 1, ?)",
            (
                SYNTHETIC_RULE_ID,
                SYNTHETIC_TRACKER_DOMAIN,
                SYNTHETIC_DISPLAY_NAME,
                SYNTHETIC_TRACKER_TAG,
                72.0,
                1.0,
                timestamp,
            ),
        )
        conn.execute(
            "INSERT INTO kv_settings (key, value_json, updated_at) VALUES (?, ?, ?)",
            (STRIKES_KV_KEY, strike_json, timestamp),
        )
        conn.commit()
    finally:
        conn.close()

    vos.assert_no_sqlite_sidecars(db_file, context="source database after seeding duties")
    return read_pending_duties(db_file, job_id=norm_job, info_hash=norm_hash)


def read_pending_duties(
    db_path: Path,
    *,
    job_id: str,
    info_hash: str,
) -> dict[str, Any]:
    """Read back synthetic protected duty rule and persisted strike timer via readonly SQLite."""
    db_file = _assert_regular_file(db_path, label="duties db")
    norm_job, norm_hash = _normalize_job_and_hash(job_id, info_hash)
    _assert_live_job_and_hash(
        db_file, job_id=norm_job, info_hash=norm_hash, label="read_pending_duties"
    )

    rule_rows = vos.query_sqlite_ro(
        db_file,
        "SELECT id, tracker_domain, display_name, tracker_tag, "
        "min_seed_hours, min_ratio, max_seed_days, max_ratio, max_inactive_days, "
        "enforce_hnr, protect_bonus_points, delete_policy, priority, enabled, updated_at "
        "FROM guardian_tracker_rules WHERE id = ? ORDER BY id ASC",
        (SYNTHETIC_RULE_ID,),
    )
    assert len(rule_rows) == 1, f"expected 1 synthetic tracker rule row, got {len(rule_rows)}"
    rule = rule_rows[0]
    assert rule[1] == SYNTHETIC_TRACKER_DOMAIN, f"unexpected tracker_domain: {rule[1]!r}"
    assert rule[9] == 1 and rule[10] == 1, "synthetic rule must keep HnR/bonus protection enabled"
    assert rule[11] == "safe_hardlink", f"unexpected delete_policy: {rule[11]!r}"
    assert rule[6] is None and rule[7] is None and rule[8] is None, (
        "synthetic rule must not set destructive max_* limits"
    )
    assert rule[13] == 1, "synthetic rule must remain enabled"

    kv_rows = vos.query_sqlite_ro(
        db_file,
        "SELECT value_json, updated_at FROM kv_settings WHERE key = ?",
        (STRIKES_KV_KEY,),
    )
    assert len(kv_rows) == 1, f"expected 1 {STRIKES_KV_KEY} row, got {len(kv_rows)}"
    decoded = json.loads(kv_rows[0][0])
    entries = decoded.get("entries")
    assert isinstance(entries, dict) and norm_hash in entries, (
        f"missing persisted strike entry for {norm_hash}"
    )
    entry = entries[norm_hash]
    assert isinstance(entry, dict), "strike entry must be a JSON object"
    assert entry.get("stalled_strikes") == 1 and entry.get("slow_strikes") == 0, (
        f"unexpected strike counts: {entry!r}"
    )
    assert entry.get("first_stalled_at") and entry.get("first_slow_at") is None, (
        f"unexpected strike timestamps: {entry!r}"
    )

    return {
        "job_id": norm_job,
        "info_hash": norm_hash,
        "tracker_rule": rule,
        "strike_entry": entry,
        "strike_updated_at": kv_rows[0][1],
    }


def assert_duties_preserved(
    db_path: Path,
    *,
    expected: dict[str, Any],
    config_path: Path | None = None,
    label: str,
) -> dict[str, Any]:
    """Assert pending duties match expected values and guardian remains disabled."""
    if config_path is not None:
        assert_guardian_disabled(config_path, label=label)
    observed = read_pending_duties(
        db_path,
        job_id=expected["job_id"],
        info_hash=expected["info_hash"],
    )
    assert observed == expected, (
        f"{label}: pending transfer duties drifted or were lost: "
        f"observed={observed!r} != expected={expected!r}"
    )
    return observed


def _seed_regression_db(db_path: Path, *, job_id: str, info_hash: str) -> None:
    conn = sqlite3.connect(str(db_path))
    try:
        conn.executescript(
            """
            CREATE TABLE catalog_items (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                title TEXT NOT NULL,
                root_path TEXT NOT NULL,
                status TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE torrent_attempts (
                job_id TEXT PRIMARY KEY NOT NULL,
                driver TEXT NOT NULL,
                instance_id TEXT NOT NULL COLLATE NOCASE,
                info_hash TEXT NOT NULL COLLATE NOCASE,
                category TEXT,
                target_json TEXT NOT NULL,
                remote_id TEXT,
                created_at TEXT NOT NULL,
                accepted_at TEXT,
                generation INTEGER NOT NULL CHECK(generation > 0),
                ended_at TEXT,
                end_reason TEXT,
                v2_hash TEXT,
                explicit_owner INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE transfer_bindings (
                id TEXT PRIMARY KEY,
                info_hash TEXT NOT NULL,
                catalog_item_id TEXT NOT NULL REFERENCES catalog_items(id) ON DELETE CASCADE,
                node_ids_json TEXT NOT NULL DEFAULT '[]',
                indexer_id TEXT,
                release_title TEXT NOT NULL,
                grab_score INTEGER,
                grab_explanation_json TEXT NOT NULL DEFAULT '{}',
                state TEXT NOT NULL DEFAULT 'snatched',
                hnr_protected INTEGER NOT NULL DEFAULT 0,
                blocklisted INTEGER NOT NULL DEFAULT 0,
                blocklist_reason TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                grab_cf_score INTEGER NOT NULL DEFAULT 0,
                attempt_id TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE guardian_tracker_rules (
                id TEXT PRIMARY KEY,
                tracker_domain TEXT NOT NULL UNIQUE,
                display_name TEXT NOT NULL,
                tracker_tag TEXT,
                min_seed_hours REAL NOT NULL DEFAULT 0.0,
                min_ratio REAL NOT NULL DEFAULT 0.0,
                max_seed_days REAL,
                max_ratio REAL,
                max_inactive_days REAL,
                enforce_hnr INTEGER NOT NULL DEFAULT 1,
                protect_bonus_points INTEGER NOT NULL DEFAULT 0,
                delete_policy TEXT NOT NULL DEFAULT 'safe_hardlink',
                priority INTEGER NOT NULL DEFAULT 100,
                enabled INTEGER NOT NULL DEFAULT 1,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE kv_settings (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            """
        )
        conn.execute(
            "INSERT INTO catalog_items VALUES "
            "('tv-1', 'tv', 'Show', '/tmp/tv', 'wanted', '2026-12-13T00:00:00Z', '2026-12-13T00:00:00Z')"
        )
        conn.execute(
            "INSERT INTO torrent_attempts ("
            "job_id, driver, instance_id, info_hash, category, target_json, remote_id, "
            "created_at, accepted_at, generation, ended_at, explicit_owner"
            ") VALUES (?, 'qbittorrent', 'origin', ?, 'tv', '{}', ?, "
            "'2026-12-13T00:00:00Z', '2026-12-13T00:00:00Z', 1, NULL, 1)",
            (job_id, info_hash, info_hash),
        )
        conn.execute(
            "INSERT INTO transfer_bindings ("
            "id, info_hash, catalog_item_id, node_ids_json, release_title, state, "
            "blocklisted, created_at, updated_at, attempt_id"
            ") VALUES (?, ?, 'tv-1', '[\"episode-1\"]', 'Show.S01', 'downloading', 0, "
            "'2026-12-13T00:00:00Z', '2026-12-13T00:00:00Z', ?)",
            (job_id, info_hash, job_id),
        )
        conn.commit()
    finally:
        conn.close()
    os.chmod(db_path, 0o600)


def verify_local_regressions() -> None:
    job_id = "job-reg-1"
    info_hash = "0123456789abcdef0123456789abcdef01234567"

    with tempfile.TemporaryDirectory(prefix="monarr-transfer-duties-reg-") as raw_tmp:
        root = Path(raw_tmp).resolve()
        os.chmod(root, 0o700)

        cfg_disabled = root / "monarr.disabled.toml"
        cfg_disabled.write_text("[modules]\nguardian = false\n", encoding="utf-8")
        os.chmod(cfg_disabled, 0o600)

        cfg_enabled = root / "monarr.enabled.toml"
        cfg_enabled.write_text("[modules]\nguardian = true\n", encoding="utf-8")
        os.chmod(cfg_enabled, 0o600)

        src_db = root / "source.db"
        _seed_regression_db(src_db, job_id=job_id, info_hash=info_hash)

        expected = seed_pending_duties(
            src_db,
            job_id=job_id,
            info_hash=info_hash,
            config_path=cfg_disabled,
        )
        assert_duties_preserved(
            src_db,
            expected=expected,
            config_path=cfg_disabled,
            label="fresh_before_restart",
        )

        # Simulate resumed import completing on restored DB without touching duties.
        rest_db = root / "restored.db"
        shutil.copyfile(src_db, rest_db)
        os.chmod(rest_db, 0o600)
        conn = sqlite3.connect(str(rest_db))
        try:
            conn.execute(
                "UPDATE transfer_bindings SET state = 'seeding' WHERE id = ?",
                (job_id,),
            )
            conn.commit()
        finally:
            conn.close()
        assert_duties_preserved(
            rest_db,
            expected=expected,
            config_path=cfg_disabled,
            label="after_resumed_import",
        )

        # Simulate cold return copy.
        ret_db = root / "return.db"
        shutil.copyfile(rest_db, ret_db)
        os.chmod(ret_db, 0o600)
        assert_duties_preserved(
            ret_db,
            expected=expected,
            config_path=cfg_disabled,
            label="after_return",
        )

        # Negative regressions: lost/changed rows and enabled guardian must fail closed.
        mutations = (
            ("lost_tracker_rule", f"DELETE FROM guardian_tracker_rules WHERE id = '{SYNTHETIC_RULE_ID}'"),
            ("changed_tracker_rule", f"UPDATE guardian_tracker_rules SET min_seed_hours = 0.0 WHERE id = '{SYNTHETIC_RULE_ID}'"),
            ("lost_strike_timer", f"DELETE FROM kv_settings WHERE key = '{STRIKES_KV_KEY}'"),
            (
                "changed_strike_timer",
                f"UPDATE kv_settings SET value_json = '{{\"entries\":{{\"{info_hash}\":{{\"stalled_strikes\":2,\"slow_strikes\":0,\"first_stalled_at\":\"2026-12-13T00:00:00Z\",\"first_slow_at\":null}}}}}}' WHERE key = '{STRIKES_KV_KEY}'",
            ),
            ("ended_attempt", f"UPDATE torrent_attempts SET ended_at = '2026-12-13T01:00:00Z' WHERE job_id = '{job_id}'"),
        )
        for case_name, sql in mutations:
            bad_db = root / f"bad-{case_name}.db"
            shutil.copyfile(ret_db, bad_db)
            os.chmod(bad_db, 0o600)
            bad_conn = sqlite3.connect(str(bad_db))
            try:
                bad_conn.execute(sql)
                bad_conn.commit()
            finally:
                bad_conn.close()

            failed = False
            try:
                assert_duties_preserved(
                    bad_db,
                    expected=expected,
                    config_path=cfg_disabled,
                    label=case_name,
                )
            except AssertionError:
                failed = True
            assert failed, f"expected assert_duties_preserved failure for {case_name}"

        guardian_enabled_failed = False
        try:
            assert_duties_preserved(
                ret_db,
                expected=expected,
                config_path=cfg_enabled,
                label="guardian_enabled",
            )
        except AssertionError:
            guardian_enabled_failed = True
        assert guardian_enabled_failed, "expected failure when modules.guardian = true"


if __name__ == "__main__":
    verify_local_regressions()
