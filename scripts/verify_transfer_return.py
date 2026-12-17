#!/usr/bin/env python3
"""Cold notification recovery helper for P18-D transfer return verification."""

from __future__ import annotations

import json
import os
import shutil
import sqlite3
import sys
import tempfile
from pathlib import Path
from typing import Any
from unittest import mock

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_offline_snapshot as vos  # noqa: E402


def _snapshot_tv_tree(tv_root: Path) -> dict[str, tuple[str, int, int, int]]:
    assert tv_root.is_dir() and not tv_root.is_symlink(), "tv_root must be a regular directory"
    snap: dict[str, tuple[str, int, int, int]] = {}
    for root_str, dirnames, filenames in os.walk(tv_root, followlinks=False):
        root_path = Path(root_str)
        for dname in dirnames:
            dpath = root_path / dname
            assert not dpath.is_symlink(), f"unexpected symlink directory in tv_root: {dpath}"
        for fname in filenames:
            fpath = root_path / fname
            assert fpath.is_file() and not fpath.is_symlink(), (
                f"unexpected non-regular file in tv_root: {fpath}"
            )
            st = os.stat(fpath)
            rel = str(fpath.relative_to(tv_root))
            snap[rel] = (vos.sha256_file(fpath), st.st_size, st.st_dev, st.st_ino)
    return snap


def _read_publications(db_path: Path) -> list[tuple[Any, ...]]:
    rows = vos.query_sqlite_ro(
        db_path,
        "SELECT key, value_json FROM kv_settings "
        "WHERE key LIKE 'publication.import.v1.%' ORDER BY key ASC",
    )
    assert rows, "missing committed publication manifests in kv_settings"
    return rows


def _read_attempts(db_path: Path) -> list[tuple[Any, ...]]:
    has_table = vos.query_sqlite_ro(
        db_path,
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='torrent_attempts'",
    )
    if not has_table:
        return []
    return vos.query_sqlite_ro(
        db_path,
        "SELECT job_id, driver, instance_id, lower(info_hash), remote_id, generation, "
        "explicit_owner, accepted_at, ended_at FROM torrent_attempts ORDER BY job_id, generation",
    )


def _verify_committed_tv_readback(
    db_path: Path,
    tv_root: Path,
    tv_files: dict[str, tuple[str, int, int, int]],
    *,
    label: str,
    expected_node_shas: dict[str, str] | None = None,
) -> None:
    has_status = any(
        row[1] == "status"
        for row in vos.query_sqlite_ro(db_path, "PRAGMA table_info(catalog_items)")
    )
    if has_status:
        items = vos.query_sqlite_ro(
            db_path, "SELECT id, status FROM catalog_items WHERE kind='tv' ORDER BY id ASC"
        )
        assert items, f"{label}: missing committed TV catalog_items"
        assert all(status == "available" for _, status in items), (
            f"{label}: unexpected TV catalog_items status {items!r}"
        )

    has_superseded = any(
        row[1] == "superseded"
        for row in vos.query_sqlite_ro(db_path, "PRAGMA table_info(media_files)")
    )
    where_clause = "WHERE superseded=0 " if has_superseded else ""
    mf_rows = vos.query_sqlite_ro(
        db_path, f"SELECT id, path, size_bytes FROM media_files {where_clause}ORDER BY path ASC"
    )
    assert mf_rows, f"{label}: missing committed media_files rows"
    resolved_tv_root = tv_root.resolve()
    mf_by_id: dict[str, tuple[Path, str, int]] = {}
    for mf_id, raw_path, size_bytes in mf_rows:
        assert isinstance(mf_id, str) and mf_id, f"{label}: invalid media_files id {mf_id!r}"
        fpath = Path(raw_path)
        assert fpath.is_absolute() and not fpath.is_symlink() and fpath.is_file(), (
            f"{label}: committed media file missing or invalid: {raw_path}"
        )
        resolved_file = fpath.resolve()
        assert resolved_tv_root in resolved_file.parents, (
            f"{label}: committed media file escaped tv_root: {raw_path}"
        )
        rel = str(resolved_file.relative_to(resolved_tv_root))
        assert rel in tv_files and size_bytes == tv_files[rel][1], (
            f"{label}: committed media file size/presence mismatch for {rel}"
        )
        actual_sha = vos.sha256_file(resolved_file)
        assert actual_sha == tv_files[rel][0], (
            f"{label}: committed media file sha256 mismatch for {rel}"
        )
        mf_by_id[mf_id] = (resolved_file, actual_sha, size_bytes)
    assert len(mf_by_id) == len(mf_rows), f"{label}: duplicate media_files id"

    pub_rows = _read_publications(db_path)
    pub_mf_ids: set[str] = set()
    for pub_key, value_json in pub_rows:
        pub = json.loads(value_json)
        assert isinstance(pub, dict) and pub.get("committed") == 1, (
            f"{label}: uncommitted or invalid publication {pub_key!r}"
        )
        file_obj = pub.get("file")
        assert isinstance(file_obj, dict), f"{label}: publication missing file object {pub_key!r}"
        pub_mf_id = file_obj.get("id")
        assert isinstance(pub_mf_id, str) and pub_mf_id in mf_by_id, (
            f"{label}: publication {pub_key!r} references missing/inactive media_file {pub_mf_id!r}"
        )
        if file_obj.get("path") is not None:
            pub_path = Path(file_obj["path"])
            assert pub_path.is_absolute() and not pub_path.is_symlink() and pub_path.is_file(), (
                f"{label}: publication {pub_key!r} file path invalid: {file_obj['path']!r}"
            )
            assert pub_path.resolve() == mf_by_id[pub_mf_id][0], (
                f"{label}: publication {pub_key!r} file path mismatch"
            )
        pub_mf_ids.add(pub_mf_id)
    assert pub_mf_ids == set(mf_by_id.keys()), (
        f"{label}: stored publication mapping does not match active media_files"
    )

    if expected_node_shas is not None:
        assert len(mf_by_id) == len(expected_node_shas), (
            f"{label}: active media_files count {len(mf_by_id)} != expected {len(expected_node_shas)}"
        )
        assert sorted(v[1] for v in mf_by_id.values()) == sorted(expected_node_shas.values()), (
            f"{label}: committed media_files sha256 set mismatch against expected_node_shas"
        )
        has_details = bool(
            vos.query_sqlite_ro(
                db_path,
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='media_file_details'",
            )
        )
        if has_details:
            detail_rows = vos.query_sqlite_ro(
                db_path,
                "SELECT media_file_id, node_ids_json FROM media_file_details",
            )
            details_node_to_mf: dict[str, str] = {}
            for mf_id, node_ids_json in detail_rows:
                if mf_id not in mf_by_id:
                    continue
                for nid in json.loads(node_ids_json):
                    details_node_to_mf[nid] = mf_id
            assert set(details_node_to_mf.keys()) == set(expected_node_shas.keys()), (
                f"{label}: media_file_details nodes {set(details_node_to_mf)!r} != {set(expected_node_shas)!r}"
            )
            for nid, exp_sha in expected_node_shas.items():
                mf_id = details_node_to_mf[nid]
                assert mf_id in pub_mf_ids and mf_by_id[mf_id][1] == exp_sha, (
                    f"{label}: media_file_details sha256 mismatch for {nid}"
                )
        has_tfb = bool(
            vos.query_sqlite_ro(
                db_path,
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='transfer_file_bindings'",
            )
        )
        if has_tfb:
            tfb_rows = vos.query_sqlite_ro(
                db_path,
                "SELECT catalog_node_id, media_file_id FROM transfer_file_bindings",
            )
            tfb_node_to_mf = {nid: mf_id for nid, mf_id in tfb_rows if mf_id in mf_by_id}
            assert set(tfb_node_to_mf.keys()) == set(expected_node_shas.keys()), (
                f"{label}: transfer_file_bindings nodes {set(tfb_node_to_mf)!r} != {set(expected_node_shas)!r}"
            )
            for nid, exp_sha in expected_node_shas.items():
                mf_id = tfb_node_to_mf[nid]
                assert mf_id in pub_mf_ids and mf_by_id[mf_id][1] == exp_sha, (
                    f"{label}: transfer_file_bindings sha256 mismatch for {nid}"
                )


def cold_return(
    *,
    binary: str,
    root: Path,
    config: Path,
    db: Path,
    tv_root: Path,
    key_file: Path,
    env: dict,
    cwd: Path,
    secrets: list,
    receiver,
    receipts: tuple,
    expected_node_shas: dict[str, str] | None = None,
) -> Path:
    """Run a second cold snapshot and offline restore, returning the new restored DB path."""
    root = Path(root)
    config = Path(config)
    db = Path(db)
    tv_root = Path(tv_root)
    key_file = Path(key_file)
    cwd = Path(cwd)

    assert root.is_dir() and not root.is_symlink(), "root must be a regular directory"
    assert config.is_file() and not config.is_symlink(), "config must be a regular file"
    assert db.is_file() and not db.is_symlink(), "db must be a regular file"
    assert key_file.is_file() and not key_file.is_symlink(), "key_file must be a regular file"
    assert cwd.is_dir() and not cwd.is_symlink(), "cwd must be a regular directory"

    vos.assert_no_sqlite_sidecars(db, context="source database before cold_return")
    receiver.assert_no_retry()
    assert receiver.receipts(db) == receipts, "source receipts mismatch before cold_return"

    cfg_bytes_before = config.read_bytes()
    key_bytes_before = key_file.read_bytes()
    src_dump = vos.verify_and_dump_sqlite(db)
    src_tv_files = _snapshot_tv_tree(tv_root)
    src_pubs = _read_publications(db)
    src_attempts = _read_attempts(db)
    _verify_committed_tv_readback(
        db,
        tv_root,
        src_tv_files,
        label="cold_return_source",
        expected_node_shas=expected_node_shas,
    )

    work_dir = Path(tempfile.mkdtemp(prefix="cold-return-", dir=root))
    os.chmod(work_dir, 0o700)
    snap_dir = work_dir / "snapshot-out"
    rest_dir = work_dir / "restore-out"
    leak_secrets = list(secrets) + [str(work_dir), str(snap_dir), str(rest_dir)]

    rc_snap, out_snap, err_snap = vos.run_cli(
        binary,
        [
            "-c",
            str(config),
            "db",
            "snapshot",
            "--output",
            str(snap_dir),
            "--key-file",
            str(key_file),
        ],
        env,
        cwd,
    )
    assert rc_snap == 0, f"cold_return db snapshot failed rc={rc_snap}"
    vos.assert_no_leaks(out_snap + "\n" + err_snap, leak_secrets)
    vos.verify_redacted_success_json(out_snap)
    vos.verify_dir_and_files(snap_dir, ["monarr.db", "config.sealed.json"])
    snap_db_bytes = (snap_dir / "monarr.db").read_bytes()
    snap_cfg_bytes = (snap_dir / "config.sealed.json").read_bytes()

    rc_rest, out_rest, err_rest = vos.run_cli(
        binary,
        [
            "db",
            "restore-snapshot",
            "--input",
            str(snap_dir),
            "--output",
            str(rest_dir),
            "--key-file",
            str(key_file),
        ],
        env,
        cwd,
    )
    assert rc_rest == 0, f"cold_return db restore-snapshot failed rc={rc_rest}"
    vos.assert_no_leaks(out_rest + "\n" + err_rest, leak_secrets)
    vos.verify_redacted_success_json(out_rest)
    vos.verify_dir_and_files(rest_dir, ["monarr.db", "monarr.toml.recovered"])

    assert config.is_file() and not config.is_symlink(), "source config missing after cold_return"
    assert config.read_bytes() == cfg_bytes_before, "source config bytes altered during cold_return"
    assert key_file.is_file() and not key_file.is_symlink(), "key_file missing after cold_return"
    assert key_file.read_bytes() == key_bytes_before, "key_file bytes altered during cold_return"
    assert (snap_dir / "monarr.db").read_bytes() == snap_db_bytes, (
        "snapshot database bytes altered during restore"
    )
    assert (snap_dir / "config.sealed.json").read_bytes() == snap_cfg_bytes, (
        "snapshot sealed config bytes altered during restore"
    )
    assert _snapshot_tv_tree(tv_root) == src_tv_files, "tv_root files altered during cold_return"
    assert db.is_file() and not db.is_symlink(), "source db missing after cold_return"
    assert vos.verify_and_dump_sqlite(db) == src_dump, (
        "source db contents or integrity altered during cold_return"
    )

    rest_db = rest_dir / "monarr.db"
    rest_cfg = rest_dir / "monarr.toml.recovered"
    assert rest_cfg.read_bytes() == cfg_bytes_before, (
        "restored config bytes differ from source config"
    )
    assert vos.verify_and_dump_sqlite(rest_db) == src_dump, (
        "restored db contents or integrity differ from source db"
    )
    assert _read_publications(rest_db) == src_pubs, "publication manifests altered across cold_return"
    assert _read_attempts(rest_db) == src_attempts, "attempts altered across cold_return"
    _verify_committed_tv_readback(
        rest_db,
        tv_root,
        src_tv_files,
        label="cold_return_restored",
        expected_node_shas=expected_node_shas,
    )

    assert receiver.receipts(db) == receipts, "source receipts altered during cold_return"
    assert receiver.receipts(rest_db) == receipts, (
        "restored receipts do not match expected tuple"
    )
    receiver.assert_no_retry()
    return rest_db


class _StubReceiver:
    """Minimal offline receiver stub for local regression checks."""

    def __init__(self) -> None:
        self.retry_checks = 0

    def assert_no_retry(self) -> None:
        self.retry_checks += 1

    def receipts(self, db_path: Path) -> tuple:
        self.assert_no_retry()
        rows = vos.query_sqlite_ro(
            db_path,
            "SELECT e.media_file_id, e.state, d.id, d.status, d.attempts, c.channel_digest "
            "FROM import_effects e "
            "JOIN import_notification_claims c ON c.media_file_id = e.media_file_id "
            "JOIN notification_deliveries d ON d.id = c.delivery_id "
            "ORDER BY e.media_file_id ASC",
        )
        assert len(rows) == 2
        for _, state, _, status, attempts, _ in rows:
            assert state == "held" and status == "uncertain" and attempts == 1
        return tuple(rows)


def _seed_regression_db(db_path: Path, tv_root: Path) -> None:
    conn = sqlite3.connect(str(db_path))
    try:
        conn.executescript(
            """
            CREATE TABLE catalog_items (
                id TEXT PRIMARY KEY, kind TEXT NOT NULL, title TEXT NOT NULL,
                root_path TEXT NOT NULL, status TEXT NOT NULL,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE media_files (
                id TEXT PRIMARY KEY, catalog_item_id TEXT NOT NULL, path TEXT NOT NULL UNIQUE,
                size_bytes INTEGER NOT NULL, source_info_hash TEXT,
                imported_at TEXT NOT NULL, superseded INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE import_effects (
                media_file_id TEXT NOT NULL PRIMARY KEY, catalog_item_id TEXT NOT NULL,
                kind TEXT NOT NULL, revision BLOB NOT NULL, imported_at TEXT NOT NULL,
                state TEXT NOT NULL, season INTEGER, episode INTEGER, reason TEXT
            );
            CREATE TABLE notification_deliveries (
                id TEXT PRIMARY KEY, channel_name TEXT NOT NULL, channel_kind TEXT NOT NULL,
                event_kind TEXT NOT NULL, status TEXT NOT NULL, attempts INTEGER NOT NULL,
                http_status INTEGER
            );
            CREATE TABLE import_notification_claims (
                media_file_id TEXT NOT NULL, channel_digest TEXT NOT NULL,
                delivery_id TEXT NOT NULL UNIQUE, PRIMARY KEY(media_file_id, channel_digest)
            );
            CREATE TABLE kv_settings (
                key TEXT PRIMARY KEY, value_json TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE media_file_details (
                media_file_id TEXT PRIMARY KEY, node_ids_json TEXT NOT NULL
            );
            CREATE TABLE torrent_attempts (
                job_id TEXT NOT NULL, driver TEXT NOT NULL, instance_id TEXT NOT NULL,
                info_hash TEXT NOT NULL, remote_id TEXT NOT NULL, generation INTEGER NOT NULL,
                explicit_owner INTEGER NOT NULL, accepted_at TEXT, ended_at TEXT
            );
            """
        )
        conn.execute(
            "INSERT INTO catalog_items VALUES ('tv-1','tv','Show',?,'available','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
            (str(tv_root),),
        )
        conn.execute(
            "INSERT INTO torrent_attempts VALUES ('job-1','qbittorrent','origin','abc123','abc123',1,1,'2026-01-01T00:00:00Z',NULL)"
        )
        for ep in (1, 2):
            ep_path = tv_root / f"Show.S01E0{ep}.mkv"
            payload = f"ep-{ep}".encode("utf-8")
            ep_path.write_bytes(payload)
            os.chmod(ep_path, 0o600)
            mf_id = f"mf-{ep}"
            deliv_id = f"deliv-{ep}"
            conn.execute(
                "INSERT INTO media_files VALUES (?, 'tv-1', ?, ?, 'abc123', '2026-01-01T00:00:00Z', 0)",
                (mf_id, str(ep_path), len(payload)),
            )
            conn.execute(
                "INSERT INTO import_effects VALUES (?, 'tv-1', 'tv', ?, '2026-01-01T00:00:00Z', 'held', 1, ?, 'check_delivery_history')",
                (mf_id, b"\x11" * 32, ep),
            )
            conn.execute(
                "INSERT INTO notification_deliveries VALUES (?, 'lost-import-webhook', 'webhook', 'file_imported', 'uncertain', 1, NULL)",
                (deliv_id,),
            )
            conn.execute(
                "INSERT INTO import_notification_claims VALUES (?, 'digest-1', ?)",
                (mf_id, deliv_id),
            )
            conn.execute(
                "INSERT INTO media_file_details VALUES (?, ?)",
                (mf_id, json.dumps([f"episode-{ep}"])),
            )
            conn.execute(
                "INSERT INTO kv_settings VALUES (?, ?, '2026-01-01T00:00:00Z')",
                (
                    f'publication.import.v1.["tv-1",null,"abc123","/dl/ep{ep}.mkv"]',
                    f'{{"committed":1,"file":{{"id":"{mf_id}","catalog_item_id":"tv-1","source_info_hash":"abc123"}}}}',
                ),
            )
        conn.commit()
    finally:
        conn.close()
    os.chmod(db_path, 0o600)


def verify_local_regressions() -> None:
    with tempfile.TemporaryDirectory(prefix="monarr-cold-return-reg-") as raw_tmp:
        root = Path(raw_tmp).resolve()
        os.chmod(root, 0o700)
        src_dir = root / "source-profile"
        tv_root = root / "tv"
        src_dir.mkdir(mode=0o700)
        tv_root.mkdir(mode=0o700)

        cfg = src_dir / "monarr.toml"
        cfg.write_bytes(b'[general]\ninstance_name = "reg"\n')
        os.chmod(cfg, 0o600)
        key_file = root / "vault.key"
        key_file.write_text("00" * 32 + "\n", encoding="utf-8")
        os.chmod(key_file, 0o600)
        db = src_dir / "monarr.db"
        _seed_regression_db(db, tv_root)
        expected_node_shas = {
            "episode-1": vos.sha256_file(tv_root / "Show.S01E01.mkv"),
            "episode-2": vos.sha256_file(tv_root / "Show.S01E02.mkv"),
        }

        recv = _StubReceiver()
        expected_receipts = recv.receipts(db)
        reg_secrets = [str(root), "reg-secret-token"]
        corrupt_delivery = False
        leak_output = False
        fail_rc = False

        def fake_run_cli(binary: str, args: list[str], env: dict, cwd: Path, **_: Any) -> tuple[int, str, str]:
            if fail_rc:
                return 2, "", "snapshot failed"
            if "snapshot" in args:
                out_dir = Path(args[args.index("--output") + 1])
                out_dir.mkdir(mode=0o700)
                shutil.copyfile(db, out_dir / "monarr.db")
                os.chmod(out_dir / "monarr.db", 0o600)
                (out_dir / "config.sealed.json").write_bytes(b'{"sealed":true}\n')
                os.chmod(out_dir / "config.sealed.json", 0o600)
                extra = "reg-secret-token" if leak_output else ""
                return 0, json.dumps(vos.EXPECTED_JSON), extra
            if "restore-snapshot" in args:
                in_dir = Path(args[args.index("--input") + 1])
                out_dir = Path(args[args.index("--output") + 1])
                out_dir.mkdir(mode=0o700)
                rest_db = out_dir / "monarr.db"
                shutil.copyfile(in_dir / "monarr.db", rest_db)
                os.chmod(rest_db, 0o600)
                if corrupt_delivery:
                    conn = sqlite3.connect(str(rest_db))
                    conn.execute("UPDATE notification_deliveries SET status='sent', attempts=2 WHERE id='deliv-1'")
                    conn.commit()
                    conn.close()
                shutil.copyfile(cfg, out_dir / "monarr.toml.recovered")
                os.chmod(out_dir / "monarr.toml.recovered", 0o600)
                return 0, json.dumps(vos.EXPECTED_JSON), ""
            raise AssertionError(f"unexpected CLI args: {args!r}")

        with mock.patch.object(vos, "run_cli", side_effect=fake_run_cli):
            restored_db = cold_return(
                binary="/bin/true",
                root=root,
                config=cfg,
                db=db,
                tv_root=tv_root,
                key_file=key_file,
                env={},
                cwd=root,
                secrets=reg_secrets,
                receiver=recv,
                receipts=expected_receipts,
                expected_node_shas=expected_node_shas,
            )
            assert restored_db != db and restored_db.is_file()
            assert restored_db.parent.parent.parent == root
            assert db.is_file() and cfg.is_file()
            assert recv.receipts(restored_db) == expected_receipts

            ep1_path = tv_root / "Show.S01E01.mkv"
            orig_ep1_bytes = ep1_path.read_bytes()
            sub_ep1_bytes = b"xx-1"
            assert len(sub_ep1_bytes) == len(orig_ep1_bytes)
            snap_before_sub = _snapshot_tv_tree(tv_root)
            ep1_path.write_bytes(sub_ep1_bytes)
            os.chmod(ep1_path, 0o600)
            try:
                sub_readback_failed = False
                try:
                    _verify_committed_tv_readback(
                        db,
                        tv_root,
                        snap_before_sub,
                        label="reg_same_size_sub_readback",
                    )
                except AssertionError:
                    sub_readback_failed = True
                assert sub_readback_failed, "expected readback rejection for same-sized substituted bytes"

                sub_cold_failed = False
                try:
                    cold_return(
                        binary="/bin/true",
                        root=root,
                        config=cfg,
                        db=db,
                        tv_root=tv_root,
                        key_file=key_file,
                        env={},
                        cwd=root,
                        secrets=reg_secrets,
                        receiver=recv,
                        receipts=expected_receipts,
                        expected_node_shas=expected_node_shas,
                    )
                except AssertionError:
                    sub_cold_failed = True
                assert sub_cold_failed, "expected cold_return rejection for same-sized substituted bytes"
            finally:
                ep1_path.write_bytes(orig_ep1_bytes)
                os.chmod(ep1_path, 0o600)

            for flag_name in ("corrupt_delivery", "leak_output", "fail_rc"):
                corrupt_delivery = flag_name == "corrupt_delivery"
                leak_output = flag_name == "leak_output"
                fail_rc = flag_name == "fail_rc"
                failed = False
                try:
                    cold_return(
                        binary="/bin/true",
                        root=root,
                        config=cfg,
                        db=db,
                        tv_root=tv_root,
                        key_file=key_file,
                        env={},
                        cwd=root,
                        secrets=reg_secrets,
                        receiver=recv,
                        receipts=expected_receipts,
                    )
                except AssertionError:
                    failed = True
                assert failed, f"expected cold_return rejection for {flag_name}"


if __name__ == "__main__":
    verify_local_regressions()
