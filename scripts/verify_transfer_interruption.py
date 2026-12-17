#!/usr/bin/env python3
"""Fail-closed restore fault injection helper for P18-D verification."""

from __future__ import annotations

import os
import pathlib
import shutil
import socket
import sys
import tempfile
from typing import Any
from unittest import mock

SCRIPT_DIR = pathlib.Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_arr_backup as vab  # noqa: E402
import verify_offline_snapshot as vos  # noqa: E402


def _assert_port_refused(port: int, *, label: str) -> None:
    """Assert that a loopback TCP port immediately refuses connections."""
    assert vab.HOST == "127.0.0.1", f"non-loopback HOST refused: {vab.HOST}"
    try:
        with socket.create_connection((vab.HOST, port), timeout=0.5):
            raise AssertionError(f"{label}: port {port} unexpectedly accepted connection")
    except ConnectionRefusedError:
        return


def _snapshot_fixture_state(fixture: Any) -> dict[str, Any]:
    return {
        "add_calls": fixture.add_calls,
        "owner_tags": list(fixture.owner_tags),
        "torrents": sorted(fixture.torrents.keys()),
        "login_calls": getattr(fixture, "login_calls", 0),
        "failed_login_calls": getattr(fixture, "failed_login_calls", 0),
    }


def _assert_fault_invariants(
    *,
    label: str,
    snap_dir: pathlib.Path,
    snap_db_sha: str,
    snap_sealed_sha: str,
    moved_orig_cfg: pathlib.Path,
    moved_orig_cfg_sha: str,
    moved_orig_db: pathlib.Path,
    moved_orig_db_sha: str,
    profile_dir: pathlib.Path,
    orig_cfg: pathlib.Path,
    orig_db: pathlib.Path,
    tv_root: pathlib.Path,
    work_cwd: pathlib.Path,
    web_port: int,
    fixture: Any,
    fixture_before: dict[str, Any],
    job_id: str,
    info_hash: str,
    active_children: list[Any],
    daemon: Any,
) -> None:
    assert daemon is None, f"{label}: daemon must remain stopped"
    assert not active_children, f"{label}: active child processes remained"
    _assert_port_refused(web_port, label=label)

    vos.assert_path_absent(profile_dir, f"{label}: original profile directory")
    vos.assert_path_absent(orig_cfg, f"{label}: original config path")
    vos.assert_path_absent(orig_db, f"{label}: original database path")

    vos.verify_dir_and_files(snap_dir, ["monarr.db", "config.sealed.json"])
    assert vos.sha256_file(snap_dir / "monarr.db") == snap_db_sha, (
        f"{label}: original snapshot DB digest altered"
    )
    assert vos.sha256_file(snap_dir / "config.sealed.json") == snap_sealed_sha, (
        f"{label}: original snapshot sealed config digest altered"
    )

    assert moved_orig_cfg.is_file() and vos.sha256_file(moved_orig_cfg) == moved_orig_cfg_sha, (
        f"{label}: moved original config digest altered"
    )
    vos.assert_no_sqlite_sidecars(moved_orig_db, context=f"{label}: moved original DB")
    assert moved_orig_db.is_file() and vos.sha256_file(moved_orig_db) == moved_orig_db_sha, (
        f"{label}: moved original DB digest altered"
    )

    assert list(tv_root.iterdir()) == [], f"{label}: unexpected files in tv_root"
    assert list(work_cwd.iterdir()) == [], f"{label}: work_cwd must remain empty"

    assert _snapshot_fixture_state(fixture) == fixture_before, (
        f"{label}: loopback fixture state mutated during failed restore"
    )
    assert fixture.add_calls == 1, f"{label}: expected exactly 1 original submission"
    assert fixture.owner_tags == [f"monarr-{job_id}"], f"{label}: owner tag drifted"
    assert sorted(fixture.torrents.keys()) == [info_hash.lower()], (
        f"{label}: fixture torrent set drifted"
    )


def inject_restore_faults(
    *,
    binary: str,
    root: pathlib.Path,
    snap_dir: pathlib.Path,
    key_file: pathlib.Path,
    env: dict[str, str],
    work_cwd: pathlib.Path,
    profile_dir: pathlib.Path,
    orig_cfg: pathlib.Path,
    orig_db: pathlib.Path,
    moved_orig_cfg: pathlib.Path,
    moved_orig_db: pathlib.Path,
    tv_root: pathlib.Path,
    web_port: int,
    fixture: Any,
    job_id: str,
    info_hash: str,
    secrets_and_paths: list[str],
    active_children: list[Any],
    daemon: Any = None,
) -> None:
    """Inject damaged sealed config and SQLite faults into private snapshot copies.

    Verifies fail-closed restore behavior: nonzero exit, no readable or active output,
    intact original snapshot/config/DB digests, single original submission, same job/owner,
    unavailable originals, refused web port, and no active daemon.
    """
    snap_db = snap_dir / "monarr.db"
    snap_sealed = snap_dir / "config.sealed.json"
    snap_db_sha = vos.sha256_file(snap_db)
    snap_sealed_sha = vos.sha256_file(snap_sealed)
    moved_orig_cfg_sha = vos.sha256_file(moved_orig_cfg)
    moved_orig_db_sha = vos.sha256_file(moved_orig_db)
    fixture_before = _snapshot_fixture_state(fixture)

    _assert_fault_invariants(
        label="restore_fault_precheck",
        snap_dir=snap_dir,
        snap_db_sha=snap_db_sha,
        snap_sealed_sha=snap_sealed_sha,
        moved_orig_cfg=moved_orig_cfg,
        moved_orig_cfg_sha=moved_orig_cfg_sha,
        moved_orig_db=moved_orig_db,
        moved_orig_db_sha=moved_orig_db_sha,
        profile_dir=profile_dir,
        orig_cfg=orig_cfg,
        orig_db=orig_db,
        tv_root=tv_root,
        work_cwd=work_cwd,
        web_port=web_port,
        fixture=fixture,
        fixture_before=fixture_before,
        job_id=job_id,
        info_hash=info_hash,
        active_children=active_children,
        daemon=daemon,
    )

    fault_root = root / "restore-fault"
    fault_root.mkdir(mode=0o700, exist_ok=True)
    os.chmod(fault_root, 0o700)

    # 1. Damaged sealed config in a private copy of the pending snapshot.
    corrupt_cfg_in = fault_root / "corrupt-sealed-config-in"
    corrupt_cfg_out = fault_root / "corrupt-sealed-config-out"
    corrupt_cfg_in.mkdir(mode=0o700)
    os.chmod(corrupt_cfg_in, 0o700)
    shutil.copyfile(snap_db, corrupt_cfg_in / "monarr.db")
    os.chmod(corrupt_cfg_in / "monarr.db", 0o600)
    sealed_bytes = bytearray(snap_sealed.read_bytes())
    assert sealed_bytes, "snapshot config.sealed.json must not be empty"
    sealed_bytes[len(sealed_bytes) // 2] ^= 0xFF
    (corrupt_cfg_in / "config.sealed.json").write_bytes(bytes(sealed_bytes))
    os.chmod(corrupt_cfg_in / "config.sealed.json", 0o600)

    vos.expect_failure(
        binary,
        [
            "db",
            "restore-snapshot",
            "--input",
            str(corrupt_cfg_in),
            "--output",
            str(corrupt_cfg_out),
            "--key-file",
            str(key_file),
        ],
        env,
        work_cwd,
        corrupt_cfg_out,
        secrets_and_paths,
        label="restore_fault_corrupt_sealed_config",
    )
    _assert_fault_invariants(
        label="restore_fault_corrupt_sealed_config",
        snap_dir=snap_dir,
        snap_db_sha=snap_db_sha,
        snap_sealed_sha=snap_sealed_sha,
        moved_orig_cfg=moved_orig_cfg,
        moved_orig_cfg_sha=moved_orig_cfg_sha,
        moved_orig_db=moved_orig_db,
        moved_orig_db_sha=moved_orig_db_sha,
        profile_dir=profile_dir,
        orig_cfg=orig_cfg,
        orig_db=orig_db,
        tv_root=tv_root,
        work_cwd=work_cwd,
        web_port=web_port,
        fixture=fixture,
        fixture_before=fixture_before,
        job_id=job_id,
        info_hash=info_hash,
        active_children=active_children,
        daemon=daemon,
    )

    # 2. Damaged SQLite database in a separate private copy of the pending snapshot.
    corrupt_db_in = fault_root / "corrupt-sqlite-db-in"
    corrupt_db_out = fault_root / "corrupt-sqlite-db-out"
    corrupt_db_in.mkdir(mode=0o700)
    os.chmod(corrupt_db_in, 0o700)
    shutil.copyfile(snap_sealed, corrupt_db_in / "config.sealed.json")
    os.chmod(corrupt_db_in / "config.sealed.json", 0o600)
    (corrupt_db_in / "monarr.db").write_bytes(b"NOT_A_VALID_SQLITE_DATABASE_FILE")
    os.chmod(corrupt_db_in / "monarr.db", 0o600)

    vos.expect_failure(
        binary,
        [
            "db",
            "restore-snapshot",
            "--input",
            str(corrupt_db_in),
            "--output",
            str(corrupt_db_out),
            "--key-file",
            str(key_file),
        ],
        env,
        work_cwd,
        corrupt_db_out,
        secrets_and_paths,
        label="restore_fault_corrupt_sqlite_db",
    )
    _assert_fault_invariants(
        label="restore_fault_corrupt_sqlite_db",
        snap_dir=snap_dir,
        snap_db_sha=snap_db_sha,
        snap_sealed_sha=snap_sealed_sha,
        moved_orig_cfg=moved_orig_cfg,
        moved_orig_cfg_sha=moved_orig_cfg_sha,
        moved_orig_db=moved_orig_db,
        moved_orig_db_sha=moved_orig_db_sha,
        profile_dir=profile_dir,
        orig_cfg=orig_cfg,
        orig_db=orig_db,
        tv_root=tv_root,
        work_cwd=work_cwd,
        web_port=web_port,
        fixture=fixture,
        fixture_before=fixture_before,
        job_id=job_id,
        info_hash=info_hash,
        active_children=active_children,
        daemon=daemon,
    )


def verify_local_regressions() -> None:
    """Fast self-tests for fail-closed restore fault injection invariants."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as srv_sock:
        srv_sock.bind((vab.HOST, 0))
        srv_sock.listen(socket.SOMAXCONN)
        busy_port = srv_sock.getsockname()[1]
        busy_failed = False
        try:
            _assert_port_refused(busy_port, label="reg_port_busy")
        except AssertionError:
            busy_failed = True
        assert busy_failed, "expected _assert_port_refused to fail on listening port"
    _assert_port_refused(busy_port, label="reg_port_refused")

    class _StubFixture:
        def __init__(self, job_id: str, info_hash: str) -> None:
            self.add_calls = 1
            self.owner_tags = [f"monarr-{job_id}"]
            self.torrents = {info_hash: {"hash": info_hash}}
            self.login_calls = 2
            self.failed_login_calls = 0

    with tempfile.TemporaryDirectory(prefix="monarr-p18d-fault-reg-") as raw_tmp:
        reg_root = pathlib.Path(raw_tmp).resolve()
        os.chmod(reg_root, 0o700)

        snap_dir = reg_root / "snap"
        moved_dir = reg_root / "unavailable" / "profile"
        moved_data = moved_dir / "data"
        work_cwd = reg_root / "cwd"
        tv_root = reg_root / "tv"
        for d in (snap_dir, moved_data, work_cwd, tv_root):
            d.mkdir(parents=True, mode=0o700)
            os.chmod(d, 0o700)

        (snap_dir / "monarr.db").write_bytes(b"SQLite format 3\x00reg-db")
        (snap_dir / "config.sealed.json").write_bytes(b'{"sealed":"reg-payload"}')
        os.chmod(snap_dir / "monarr.db", 0o600)
        os.chmod(snap_dir / "config.sealed.json", 0o600)

        moved_orig_cfg = moved_dir / "monarr.toml"
        moved_orig_db = moved_data / "monarr.db"
        moved_orig_cfg.write_bytes(b"[general]\n")
        moved_orig_db.write_bytes(b"SQLite format 3\x00orig-db")
        os.chmod(moved_orig_cfg, 0o400)
        os.chmod(moved_orig_db, 0o600)

        key_file = reg_root / "vault.key"
        key_file.write_text("00" * 32 + "\n", encoding="utf-8")
        os.chmod(key_file, 0o400)

        profile_dir = reg_root / "profile"
        orig_cfg = profile_dir / "monarr.toml"
        orig_db = profile_dir / "data" / "monarr.db"

        job_id = "job-reg-1"
        info_hash = "a" * 40
        fixture = _StubFixture(job_id, info_hash)
        snap_db_sha = vos.sha256_file(snap_dir / "monarr.db")
        snap_sealed_sha = vos.sha256_file(snap_dir / "config.sealed.json")
        moved_orig_cfg_sha = vos.sha256_file(moved_orig_cfg)
        moved_orig_db_sha = vos.sha256_file(moved_orig_db)
        baseline_fixture_state = _snapshot_fixture_state(fixture)

        def _make_case_kwargs(case_name: str) -> dict[str, Any]:
            case_root = reg_root / case_name
            case_root.mkdir(mode=0o700)
            os.chmod(case_root, 0o700)
            return {
                "binary": "/bin/false",
                "root": case_root,
                "snap_dir": snap_dir,
                "key_file": key_file,
                "env": {"PATH": "/usr/bin:/bin"},
                "work_cwd": work_cwd,
                "profile_dir": profile_dir,
                "orig_cfg": orig_cfg,
                "orig_db": orig_db,
                "moved_orig_cfg": moved_orig_cfg,
                "moved_orig_db": moved_orig_db,
                "tv_root": tv_root,
                "web_port": busy_port,
                "fixture": _StubFixture(job_id, info_hash),
                "job_id": job_id,
                "info_hash": info_hash,
                "secrets_and_paths": ["synth-secret"],
                "active_children": [],
                "daemon": None,
            }

        # Happy path: nonzero CLI return with no output artifacts passes all invariants.
        happy_kwargs = _make_case_kwargs("case-happy")
        with mock.patch.object(vos, "run_cli", return_value=(1, "", "rejected")):
            inject_restore_faults(**happy_kwargs)

        # Reusing the same fault root must still fail closed with FileExistsError.
        with mock.patch.object(vos, "run_cli", return_value=(1, "", "rejected")):
            reused_root_failed = False
            try:
                inject_restore_faults(**happy_kwargs)
            except FileExistsError:
                reused_root_failed = True
            assert reused_root_failed, "expected FileExistsError when reusing existing fault root"

        # Zero return code must be rejected.
        rc0_kwargs = _make_case_kwargs("case-rc0")
        with mock.patch.object(vos, "run_cli", return_value=(0, "{}", "")):
            rc0_failed = False
            try:
                inject_restore_faults(**rc0_kwargs)
            except AssertionError as exc:
                rc0_failed = (
                    "expected failure for restore_fault_corrupt_sealed_config, got rc=0"
                    in str(exc)
                )
            assert rc0_failed, "expected failure when restore command returns rc=0"

        # Usable output created despite nonzero rc must be rejected.
        artifact_kwargs = _make_case_kwargs("case-artifact")

        def _write_artifact_and_fail(binary, args, env, cwd, stdin_text=None, timeout=30):
            out_idx = args.index("--output") + 1
            out_dir = pathlib.Path(args[out_idx])
            out_dir.mkdir(mode=0o700, exist_ok=True)
            (out_dir / "monarr.db").write_bytes(b"unexpected")
            return 1, "", "failed after writing"

        with mock.patch.object(vos, "run_cli", side_effect=_write_artifact_and_fail):
            artifact_failed = False
            try:
                inject_restore_faults(**artifact_kwargs)
            except AssertionError as exc:
                artifact_failed = "failed command created usable artifact monarr.db" in str(exc)
            assert artifact_failed, "expected failure when failed restore leaves monarr.db"

        # Fixture side effect during restore must be rejected.
        fixture_kwargs = _make_case_kwargs("case-fixture-mutation")
        mutated_fixture = fixture_kwargs["fixture"]

        def _mutate_fixture_and_fail(binary, args, env, cwd, stdin_text=None, timeout=30):
            mutated_fixture.add_calls += 1
            return 1, "", "mutated"

        with mock.patch.object(vos, "run_cli", side_effect=_mutate_fixture_and_fail):
            fixture_failed = False
            try:
                inject_restore_faults(**fixture_kwargs)
            except AssertionError as exc:
                fixture_failed = (
                    "loopback fixture state mutated during failed restore" in str(exc)
                )
            assert fixture_failed, "expected failure when fixture add_calls changes"

        # Actual snapshot, moved originals, and baseline fixture must remain untouched.
        assert vos.sha256_file(snap_dir / "monarr.db") == snap_db_sha
        assert vos.sha256_file(snap_dir / "config.sealed.json") == snap_sealed_sha
        assert vos.sha256_file(moved_orig_cfg) == moved_orig_cfg_sha
        assert vos.sha256_file(moved_orig_db) == moved_orig_db_sha
        assert _snapshot_fixture_state(fixture) == baseline_fixture_state
