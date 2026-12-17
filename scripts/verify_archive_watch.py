#!/usr/bin/env python3
"""Local black-box verification for P09-B native archive watch inbox.

Exercises a real ``monarr`` daemon with its native ``monarr-archive`` helper
and no external services, BitTorrent, Usenet, or auth interactions:
  1. Isolated private ``0700`` temp directories (resolved paths), isolated
     ``HOME``, explicit ``storage.download_roots = [watch, scratch]``, and
     ``[modules] media_tv = true`` only (plus ``web = true`` for ``/livez``).
  2. Default-off (``archive_watch_dir`` unset) and ``lock_runtime_mutations = true``
     controls produce zero scratch files and zero KV receipts.
  3. Enabled run extracts synthetic split ``.zip.001`` / ``.zip.002`` from
     ``<archive_watch_dir>/release-one`` into a ``torrent_archive_root`` subdir
     within 35s with exact bytes, one ``archive.watch.receipt.v1.%`` KV row,
     zero ``media_files``, and unchanged seeds/neighbor.
  4. Symlink child and mixed archive+media child are held without extraction;
     restarting the daemon produces no second extraction (exact files/inodes).

Usage:
    python3 scripts/verify_archive_watch.py --binary /absolute/path/to/monarr
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import secrets
import stat
import struct
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import verify_arr_backup as vab  # noqa: E402
import verify_integrity_search as vis  # noqa: E402
import verify_reader_import as vri  # noqa: E402
import verify_torrent_archive as vta  # noqa: E402


RECEIPT_FILENAME = ".monarr-owned-archive-receipt.json"
POLL_SETTLE_SECS = 7.0
RECEIPT_SQL = (
    "SELECT key, value_json FROM kv_settings "
    "WHERE key LIKE 'archive.watch.receipt.v1.%' ORDER BY key"
)
ROOT_PIN_SQL = (
    "SELECT key, value_json FROM kv_settings "
    "WHERE key LIKE 'archive.watch.root.v1.%' ORDER BY key"
)


class SanitizedDiagnosticError(RuntimeError):
    """Error whose message contains only sanitized counts, static invariants, and policy reasons."""

    def __init__(self, message: str, *, invariant: str | None = None) -> None:
        super().__init__(message)
        self.invariant = invariant


def require(condition: bool, invariant: str) -> None:
    """Assert an invariant with a static, redacted label."""
    if not condition:
        raise SanitizedDiagnosticError(invariant, invariant=invariant)


def extract_tb_lineno(exc: BaseException) -> int:
    """Return the innermost traceback line number without exposing file paths."""
    tb = exc.__traceback__
    while tb is not None and tb.tb_next is not None:
        tb = tb.tb_next
    return tb.tb_lineno if tb is not None else 0


def format_sanitized_failure(step: str, exc: BaseException) -> str:
    """Format a redacted failure line with step, static invariant/error, and line number."""
    lineno = extract_tb_lineno(exc)
    if isinstance(exc, SanitizedDiagnosticError):
        if exc.invariant:
            return f"FAIL step={step} invariant={exc.invariant} line={lineno}"
        return f"FAIL step={step} line={lineno}: {exc}"
    return f"FAIL step={step} error={type(exc).__name__} line={lineno}"


def u64_stat(value: int, invariant: str) -> int:
    """Normalize POSIX stat dev/ino to unsigned 64-bit matching Rust MetadataExt."""
    require(
        isinstance(value, int) and not isinstance(value, bool),
        invariant,
    )
    require(-(1 << 63) <= value < (1 << 64), invariant)
    return value & 0xFFFFFFFFFFFFFFFF


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify Monarr P09-B native archive watch inbox."
    )
    parser.add_argument(
        "--binary",
        default=None,
        help="Absolute path to local monarr executable.",
    )
    parser.add_argument(
        "--worker-dir",
        default=None,
        help="Optional private 0700 directory hosting usenet-worker worker.sock (e.g. /jobs).",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline stdlib contract self-tests (requires no binary if --binary is omitted).",
    )
    args = parser.parse_args(argv)
    if not args.self_test and not args.binary:
        parser.error("--binary is required unless --self-test is specified")
    return args


def write_watch_config(
    cfg_path: Path,
    *,
    data_dir: Path,
    db_path: Path,
    watch_dir: Path,
    scratch_dir: Path,
    tv_root: Path,
    movie_root: Path,
    music_root: Path,
    book_root: Path,
    usenet_dir: Path,
    staging_dir: Path,
    web_port: int,
    auth_token: str,
    archive_watch_dir: Path | None,
    lock_runtime_mutations: bool,
    worker_dir: Path | None = None,
) -> None:
    watch_line = (
        f"archive_watch_dir = {json.dumps(str(archive_watch_dir))}\n"
        if archive_watch_dir is not None
        else ""
    )
    worker_line = f"worker_dir = {json.dumps(str(worker_dir))}\n" if worker_dir is not None else ""
    cfg_text = f"""[general]
instance_name = "archive-watch-verify"
data_dir = {json.dumps(str(data_dir))}
db_path = {json.dumps(str(db_path))}
shutdown_timeout_secs = 5
log_level = "info"
log_json = false
lock_runtime_mutations = {str(lock_runtime_mutations).lower()}

[modules]
indexers = false
bt_external = false
usenet = false
media_tv = true
media_movies = false
media_subtitles = false
media_feeds = false
music_catalog = false
crossseed = false
guardian = false
racer = false
transcode = false
integrity = false
collections = false
policy_sync = false
requests = false
retention = false
notifications = false
live_tv = false
horizon = false
mediaserver = false
plex = false
web = true
mcp = false

[globe]
auto_detect_wan_home = false

[web]
bind_addr = "{vab.HOST}:{web_port}"
auth_token = {json.dumps(auth_token)}
auth_bypass_local_lan = false
enable_ui = false
enable_mcp_http = false
enable_sonarr_compat = false
enable_radarr_compat = false
enable_torznab_proxy = false
enable_seerr_compat = false
enable_requests_portal = false

[storage]
download_roots = [{json.dumps(str(watch_dir))}, {json.dumps(str(scratch_dir))}]
media_roots = [{json.dumps(str(tv_root))}]
staging_dir = {json.dumps(str(staging_dir))}
import_mode = "copy"

[media]
tv_root = {json.dumps(str(tv_root))}
movie_root = {json.dumps(str(movie_root))}
music_root = {json.dumps(str(music_root))}
book_root = {json.dumps(str(book_root))}
torrent_archive_root = {json.dumps(str(scratch_dir))}
{watch_line}auto_import_on_complete = false
tv_automation_enabled = false
movie_automation_enabled = false
metadata_backfill_enabled = false

[usenet]
download_dir = {json.dumps(str(usenet_dir))}

[usenet.processing]
enabled = true
repair = false
encrypted_zip = false
archive_bin = "monarr-archive"
{worker_line}"""
    cfg_path.write_text(cfg_text, encoding="utf-8")
    os.chmod(cfg_path, 0o600)


def write_private_file(path: Path, data: bytes) -> None:
    path.write_bytes(data)
    os.chmod(path, 0o600)


def assert_all_sources_unchanged(
    snapshots: dict[Path, tuple[bytes, str, int, int] | tuple[bytes, str, int, int, int]],
) -> None:
    for path, snap in snapshots.items():
        if len(snap) == 5:
            vta.assert_snapshot_with_links_unchanged(path, snap)
        else:
            exp_bytes, exp_sha, exp_dev, exp_ino = snap
            vis.assert_source_unchanged(path, exp_bytes, exp_sha, exp_dev, exp_ino)


def snapshot_extracted(
    scratch_dir: Path,
) -> dict[str, tuple[str, int, int, int, int, int, int]]:
    snap: dict[str, tuple[str, int, int, int, int, int, int]] = {}
    for p in vri.list_files_under(scratch_dir):
        st = os.stat(p, follow_symlinks=False)
        snap[str(p)] = (
            vab.sha256_file(p),
            st.st_dev,
            st.st_ino,
            st.st_nlink,
            st.st_size,
            st.st_mtime_ns,
            stat.S_IMODE(st.st_mode),
        )
    return snap


def compute_watch_binding(
    watch_dir: Path,
    child_dir: Path,
    entries: list[tuple[str, Path, bytes]],
) -> tuple[str, str, str]:
    """Compute (binding_hex, binding_id, binding_hash) matching watch.rs & receipt.rs."""
    w_st = os.stat(watch_dir, follow_symlinks=False)
    c_st = os.stat(child_dir, follow_symlinks=False)
    w_dev = u64_stat(w_st.st_dev, "watch_stat_dev_invalid")
    w_ino = u64_stat(w_st.st_ino, "watch_stat_ino_invalid")
    c_dev = u64_stat(c_st.st_dev, "child_stat_dev_invalid")
    c_ino = u64_stat(c_st.st_ino, "child_stat_ino_invalid")
    h = hashlib.sha256()
    h.update(b"monarr:archive_watch:binding:v1\0")
    h.update(struct.pack(">QQQQ", w_dev, w_ino, c_dev, c_ino))
    sorted_entries = sorted(entries, key=lambda item: item[0])
    h.update(struct.pack(">Q", len(sorted_entries)))
    for name, path, data in sorted_entries:
        p_st = os.stat(path, follow_symlinks=False)
        p_dev = u64_stat(p_st.st_dev, "entry_stat_dev_invalid")
        p_ino = u64_stat(p_st.st_ino, "entry_stat_ino_invalid")
        name_b = name.encode("utf-8")
        digest_b = hashlib.sha256(data).hexdigest().encode("ascii")
        h.update(struct.pack(">Q", len(name_b)))
        h.update(name_b)
        h.update(struct.pack(">QQQ", len(data), p_dev, p_ino))
        h.update(struct.pack(">Q", len(digest_b)))
        h.update(digest_b)
    binding_hex = h.hexdigest()
    binding_id = f"watch:{binding_hex}"
    binding_hash = hashlib.sha256(binding_id.encode("utf-8")).hexdigest()
    return binding_hex, binding_id, binding_hash


def compute_outputs_digest(outputs: dict[str, bytes]) -> str:
    """Compute outputs_digest matching outputs_digest_hex in watch.rs."""
    h = hashlib.sha256()
    h.update(b"monarr:archive_watch:outputs:v1\0")
    sorted_names = sorted(outputs.keys())
    h.update(struct.pack(">Q", len(sorted_names)))
    for rel_path in sorted_names:
        data = outputs[rel_path]
        rel_b = rel_path.encode("utf-8")
        sha_b = hashlib.sha256(data).hexdigest().encode("ascii")
        h.update(struct.pack(">Q", len(rel_b)))
        h.update(rel_b)
        h.update(struct.pack(">Q", len(data)))
        h.update(struct.pack(">Q", len(sha_b)))
        h.update(sha_b)
    return h.hexdigest()


def wait_for_healthy_readiness(
    web_port: int,
    daemon: vis.MonarrDaemon,
    timeout: float = 20.0,
) -> None:
    """Wait until /readyz reports HTTP 200 and status=ok."""

    def ready() -> bool:
        require(
            daemon.proc is not None and daemon.proc.poll() is None,
            "daemon_exited_before_readyz",
        )
        status, body, _ = vab.raw_http(web_port, "GET", "/readyz")
        if status != 200:
            return False
        payload = json.loads(body.decode("utf-8"))
        return isinstance(payload, dict) and payload.get("status") == "ok"

    try:
        vab.wait_for(ready, timeout=timeout)
    except TimeoutError:
        raise SanitizedDiagnosticError(
            "readyz_timeout",
            invariant="readyz_timeout",
        ) from None


def validate_kv_receipt_row(
    row: tuple[Any, Any],
    *,
    expected_binding_hex: str,
    expected_binding_id: str,
    watch_dev: int,
    watch_ino: int,
    child_dev: int,
    child_ino: int,
    expected_output_count: int,
    expected_outputs_digest: str,
) -> dict[str, Any]:
    """Validate WatchReceipt KV key and JSON payload against watch.rs schema."""
    require(isinstance(row, (tuple, list)) and len(row) == 2, "receipt_row_shape_invalid")
    r_key, r_val_raw = row
    require(
        r_key == f"archive.watch.receipt.v1.{expected_binding_hex}",
        "receipt_key_mismatch",
    )
    require(isinstance(r_val_raw, str), "receipt_value_not_string")
    try:
        r_val = json.loads(r_val_raw)
    except (UnicodeDecodeError, ValueError):
        raise SanitizedDiagnosticError("receipt_json_invalid", invariant="receipt_json_invalid") from None
    require(isinstance(r_val, dict), "receipt_payload_not_object")
    expected_payload = {
        "binding_id": expected_binding_id,
        "watch_dev": watch_dev,
        "watch_ino": watch_ino,
        "child_dev": child_dev,
        "child_ino": child_ino,
        "output_count": expected_output_count,
        "outputs_digest": expected_outputs_digest,
    }
    require(
        set(r_val.keys()) == set(expected_payload.keys()),
        "receipt_payload_keys_mismatch",
    )
    for field in ("watch_dev", "watch_ino", "child_dev", "child_ino", "output_count"):
        require(
            isinstance(r_val[field], int) and not isinstance(r_val[field], bool),
            f"receipt_{field}_type_invalid",
        )
    require(r_val == expected_payload, "receipt_payload_mismatch")
    return r_val


def validate_kv_root_pin_row(
    row: tuple[Any, Any],
    *,
    watch_dir: Path,
    watch_dev: int,
    watch_ino: int,
) -> dict[str, Any]:
    """Validate PinnedRootIdentity KV key and JSON payload against watch.rs schema."""
    require(isinstance(row, (tuple, list)) and len(row) == 2, "root_pin_row_shape_invalid")
    rp_key, rp_val_raw = row
    expected_key = (
        f"archive.watch.root.v1.{hashlib.sha256(str(watch_dir).encode('utf-8')).hexdigest()}"
    )
    require(rp_key == expected_key, "root_pin_key_mismatch")
    require(isinstance(rp_val_raw, str), "root_pin_value_not_string")
    try:
        rp_val = json.loads(rp_val_raw)
    except (UnicodeDecodeError, ValueError):
        raise SanitizedDiagnosticError("root_pin_json_invalid", invariant="root_pin_json_invalid") from None
    require(isinstance(rp_val, dict), "root_pin_payload_not_object")
    require(set(rp_val.keys()) == {"dev", "ino"}, "root_pin_payload_keys_mismatch")
    for field in ("dev", "ino"):
        require(
            isinstance(rp_val[field], int) and not isinstance(rp_val[field], bool),
            f"root_pin_{field}_type_invalid",
        )
    require(
        rp_val == {"dev": watch_dev, "ino": watch_ino},
        "root_pin_payload_mismatch",
    )
    return rp_val


def inspect_scratch_layout(
    *,
    scratch_dir: Path,
    expected_binding_hash: str,
    expected_binding_id: str,
    expected_source_root: Path,
    expected_episodes: dict[str, bytes],
    allowed_lock_hashes: set[str] | None = None,
) -> tuple[list[Path] | None, str, dict[str, int]]:
    """Validate persistent owned-archive scratch layout; return (files, reason, counts)."""
    counts = {
        "verified_dirs": 0,
        "other_dirs": 0,
        "episode_files": 0,
        "receipt_files": 0,
        "lock_files": 0,
        "other_files": 0,
        "symlinks": 0,
    }
    if not scratch_dir.exists() or scratch_dir.is_symlink() or not scratch_dir.is_dir():
        return None, "scratch_root_invalid", counts

    valid_lock_names = (
        {f".lock-{h}" for h in allowed_lock_hashes}
        if allowed_lock_hashes is not None
        else {f".lock-{expected_binding_hash}"}
    )
    verified_dir: Path | None = None
    lock_paths: list[Path] = []

    for entry in scratch_dir.iterdir():
        if entry.is_symlink():
            counts["symlinks"] += 1
        elif entry.name in valid_lock_names:
            if entry.is_file():
                counts["lock_files"] += 1
                lock_paths.append(entry)
            else:
                counts["other_files"] += 1
        elif entry.name == expected_binding_hash:
            if entry.is_dir():
                counts["verified_dirs"] += 1
                verified_dir = entry
            else:
                counts["other_files"] += 1
        elif entry.is_dir():
            counts["other_dirs"] += 1
        else:
            counts["other_files"] += 1

    receipt_path: Path | None = None
    found_episodes: dict[str, Path] = {}
    if verified_dir is not None:
        for item in verified_dir.iterdir():
            if item.is_symlink():
                counts["symlinks"] += 1
            elif item.is_dir():
                counts["other_dirs"] += 1
            elif item.name == RECEIPT_FILENAME and item.is_file():
                counts["receipt_files"] += 1
                receipt_path = item
            elif item.name in expected_episodes and item.is_file():
                counts["episode_files"] += 1
                found_episodes[item.name] = item
            else:
                counts["other_files"] += 1

    if counts["symlinks"] > 0:
        return None, "unexpected_symlink", counts
    if counts["other_dirs"] > 0:
        return None, "unexpected_directory", counts
    if counts["other_files"] > 0:
        return None, "unexpected_file", counts
    if counts["verified_dirs"] != 1 or verified_dir is None:
        return None, "waiting_for_verified_dir", counts
    if counts["lock_files"] > len(valid_lock_names):
        return None, "unexpected_lock_count", counts
    for lock_path in lock_paths:
        l_st = os.stat(lock_path, follow_symlinks=False)
        if l_st.st_nlink != 1 or stat.S_IMODE(l_st.st_mode) != 0o600:
            return None, "invalid_lock_permissions", counts
    if counts["episode_files"] != len(expected_episodes):
        return None, "waiting_for_episode_files", counts
    if counts["receipt_files"] != 1 or receipt_path is None:
        return None, "waiting_for_receipt_file", counts

    r_st = os.stat(receipt_path, follow_symlinks=False)
    if r_st.st_nlink != 1 or stat.S_IMODE(r_st.st_mode) != 0o600:
        return None, "invalid_receipt_permissions", counts
    try:
        receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, ValueError):
        return None, "invalid_receipt_json", counts

    if not isinstance(receipt, dict) or receipt.get("version") != 1:
        return None, "unsupported_receipt_version", counts
    inp = receipt.get("input")
    if not isinstance(inp, dict) or inp.get("binding_id") != expected_binding_id:
        return None, "receipt_binding_mismatch", counts
    if inp.get("source_root") != str(expected_source_root):
        return None, "receipt_source_root_mismatch", counts
    inp_entries = inp.get("entries")
    if not isinstance(inp_entries, list) or len(inp_entries) != len(expected_episodes):
        return None, "receipt_input_entries_mismatch", counts

    outputs = receipt.get("outputs")
    if not isinstance(outputs, list) or len(outputs) != len(expected_episodes):
        return None, "receipt_output_count_mismatch", counts

    expected_digests = {
        name: hashlib.sha256(data).hexdigest()
        for name, data in expected_episodes.items()
    }
    expected_outputs = [
        {
            "relative_path": name,
            "size_bytes": len(expected_episodes[name]),
            "sha256": expected_digests[name],
        }
        for name in sorted(expected_episodes)
    ]
    if outputs != expected_outputs:
        return None, "receipt_outputs_mismatch", counts

    ordered_paths: list[Path] = []
    for name in sorted(expected_episodes):
        ep_path = found_episodes[name]
        ep_st = os.stat(ep_path, follow_symlinks=False)
        if ep_st.st_nlink != 1:
            return None, "invalid_episode_link_count", counts
        if vab.sha256_file(ep_path) != expected_digests[name] or ep_path.read_bytes() != expected_episodes[name]:
            return None, "episode_digest_mismatch", counts
        ordered_paths.append(ep_path)

    return ordered_paths, "ready", counts


def run_layout_contract_regression_checks() -> None:
    """Self-check persistent scratch layout validation for receipts, locks, and unexpected files."""
    with tempfile.TemporaryDirectory(prefix="monarr-p09b-selftest-") as raw:
        root = Path(raw).resolve()
        watch_dir = root / "watch"
        release_dir = watch_dir / "release-one"
        scratch_dir = root / "scratch"
        for d in (watch_dir, release_dir, scratch_dir):
            d.mkdir(mode=0o700, exist_ok=True)
            os.chmod(d, 0o700)

        p1 = release_dir / vta.PART1_NAME
        p2 = release_dir / vta.PART2_NAME
        write_private_file(p1, b"part1")
        write_private_file(p2, b"part2")
        e1 = b"ep1-bytes"
        e2 = b"ep2-bytes"
        episodes = {vta.E1_NAME: e1, vta.E2_NAME: e2}

        _, binding_id, binding_hash = compute_watch_binding(
            watch_dir, release_dir, [(vta.PART1_NAME, p1, b"part1"), (vta.PART2_NAME, p2, b"part2")]
        )
        vdir = scratch_dir / binding_hash
        vdir.mkdir(mode=0o700)
        write_private_file(vdir / vta.E1_NAME, e1)
        write_private_file(vdir / vta.E2_NAME, e2)

        files, reason, _ = inspect_scratch_layout(
            scratch_dir=scratch_dir,
            expected_binding_hash=binding_hash,
            expected_binding_id=binding_id,
            expected_source_root=release_dir,
            expected_episodes=episodes,
        )
        assert files is None and reason == "waiting_for_receipt_file"

        receipt_obj = {
            "version": 1,
            "input": {
                "binding_id": binding_id,
                "source_root": str(release_dir),
                "entries": [{"name": vta.PART1_NAME}, {"name": vta.PART2_NAME}],
                "limits": {"max_files": 128, "max_output_bytes": 1024 * 1024},
            },
            "outputs": [
                {
                    "relative_path": name,
                    "size_bytes": len(episodes[name]),
                    "sha256": hashlib.sha256(episodes[name]).hexdigest(),
                }
                for name in sorted(episodes)
            ],
        }
        write_private_file(vdir / RECEIPT_FILENAME, json.dumps(receipt_obj).encode("utf-8"))
        files, reason, counts = inspect_scratch_layout(
            scratch_dir=scratch_dir,
            expected_binding_hash=binding_hash,
            expected_binding_id=binding_id,
            expected_source_root=release_dir,
            expected_episodes=episodes,
        )
        assert files is not None and len(files) == 2 and reason == "ready"
        assert counts["receipt_files"] == 1 and counts["lock_files"] == 0

        lock_file = scratch_dir / f".lock-{binding_hash}"
        write_private_file(lock_file, b"")
        files, reason, counts = inspect_scratch_layout(
            scratch_dir=scratch_dir,
            expected_binding_hash=binding_hash,
            expected_binding_id=binding_id,
            expected_source_root=release_dir,
            expected_episodes=episodes,
        )
        assert files is not None and len(files) == 2 and reason == "ready"
        assert counts["lock_files"] == 1

        wrong_lock = scratch_dir / ".lock-0000"
        write_private_file(wrong_lock, b"")
        files, reason, _ = inspect_scratch_layout(
            scratch_dir=scratch_dir,
            expected_binding_hash=binding_hash,
            expected_binding_id=binding_id,
            expected_source_root=release_dir,
            expected_episodes=episodes,
        )
        assert files is None and reason == "unexpected_file"
        wrong_lock.unlink()

        extra_file = vdir / "unexpected.txt"
        write_private_file(extra_file, b"x")
        files, reason, _ = inspect_scratch_layout(
            scratch_dir=scratch_dir,
            expected_binding_hash=binding_hash,
            expected_binding_id=binding_id,
            expected_source_root=release_dir,
            expected_episodes=episodes,
        )
        assert files is None and reason == "unexpected_file"
        extra_file.unlink()

        write_private_file(vdir / vta.E2_NAME, b"tampered")
        files, reason, _ = inspect_scratch_layout(
            scratch_dir=scratch_dir,
            expected_binding_hash=binding_hash,
            expected_binding_id=binding_id,
            expected_source_root=release_dir,
            expected_episodes=episodes,
        )
        assert files is None and reason == "episode_digest_mismatch"

        # Focused regressions for WatchReceipt / PinnedRootIdentity KV schemas,
        # st_ino/st_dev signedness normalization, and redacted failure formatting.
        digest_a = compute_outputs_digest({vta.E1_NAME: e1, vta.E2_NAME: e2})
        digest_b = compute_outputs_digest({vta.E2_NAME: e2, vta.E1_NAME: e1})
        assert len(digest_a) == 64 and digest_a == digest_b
        assert digest_a != compute_outputs_digest({vta.E1_NAME: e1, vta.E2_NAME: b"changed"})

        assert u64_stat(42, "test_u64") == 42
        assert u64_stat(-1, "test_u64") == (1 << 64) - 1
        for bad_stat in (True, "42", 1 << 64, -(1 << 63) - 1):
            try:
                u64_stat(bad_stat, "test_u64_bad")  # type: ignore[arg-type]
            except SanitizedDiagnosticError as exc:
                assert exc.invariant == "test_u64_bad"
            else:
                raise AssertionError("u64_stat unexpectedly accepted invalid input")

        binding_hex = binding_id.removeprefix("watch:")
        receipt_key = f"archive.watch.receipt.v1.{binding_hex}"
        valid_receipt = {
            "binding_id": binding_id,
            "watch_dev": 11,
            "watch_ino": 22,
            "child_dev": 33,
            "child_ino": 44,
            "output_count": 2,
            "outputs_digest": digest_a,
        }
        assert (
            validate_kv_receipt_row(
                (receipt_key, json.dumps(valid_receipt)),
                expected_binding_hex=binding_hex,
                expected_binding_id=binding_id,
                watch_dev=11,
                watch_ino=22,
                child_dev=33,
                child_ino=44,
                expected_output_count=2,
                expected_outputs_digest=digest_a,
            )
            == valid_receipt
        )

        missing_digest = dict(valid_receipt)
        del missing_digest["outputs_digest"]
        try:
            validate_kv_receipt_row(
                (receipt_key, json.dumps(missing_digest)),
                expected_binding_hex=binding_hex,
                expected_binding_id=binding_id,
                watch_dev=11,
                watch_ino=22,
                child_dev=33,
                child_ino=44,
                expected_output_count=2,
                expected_outputs_digest=digest_a,
            )
        except SanitizedDiagnosticError as exc:
            assert exc.invariant == "receipt_payload_keys_mismatch"
        else:
            raise AssertionError("missing outputs_digest must be rejected")

        root_pin_key = f"archive.watch.root.v1.{hashlib.sha256(str(watch_dir).encode('utf-8')).hexdigest()}"
        assert validate_kv_root_pin_row(
            (root_pin_key, json.dumps({"dev": 11, "ino": 22})),
            watch_dir=watch_dir,
            watch_dev=11,
            watch_ino=22,
        ) == {"dev": 11, "ino": 22}

        try:
            validate_kv_root_pin_row(
                (root_pin_key, json.dumps({"dev": 11, "ino": True})),
                watch_dir=watch_dir,
                watch_dev=11,
                watch_ino=22,
            )
        except SanitizedDiagnosticError as exc:
            assert exc.invariant == "root_pin_ino_type_invalid"
        else:
            raise AssertionError("bool root_pin ino must be rejected")

        try:
            require(False, "sample_static_invariant")
        except SanitizedDiagnosticError as exc:
            msg = format_sanitized_failure("sample_substep", exc)
            assert msg.startswith("FAIL step=sample_substep invariant=sample_static_invariant line=")
            assert str(root) not in msg

        try:
            raise AssertionError(str(root))
        except AssertionError as exc:
            msg = format_sanitized_failure("sample_substep", exc)
            assert msg.startswith("FAIL step=sample_substep error=AssertionError line=")
            assert str(root) not in msg

        # Verify allowed_lock_hashes permits explicit held-child lock hashes while
        # rejecting unknown locks, and verify write_watch_config emits worker_dir.
        extra_hash = "ab" * 32
        extra_lock = scratch_dir / f".lock-{extra_hash}"
        write_private_file(extra_lock, b"")
        write_private_file(vdir / vta.E2_NAME, e2)
        files, reason, _ = inspect_scratch_layout(
            scratch_dir=scratch_dir,
            expected_binding_hash=binding_hash,
            expected_binding_id=binding_id,
            expected_source_root=release_dir,
            expected_episodes=episodes,
        )
        assert files is None and reason == "unexpected_file"
        files, reason, counts = inspect_scratch_layout(
            scratch_dir=scratch_dir,
            expected_binding_hash=binding_hash,
            expected_binding_id=binding_id,
            expected_source_root=release_dir,
            expected_episodes=episodes,
            allowed_lock_hashes={binding_hash, extra_hash},
        )
        assert files is not None and reason == "ready" and counts["lock_files"] == 2
        extra_lock.unlink()

        cfg_path = root / "watch.toml"
        wdir = root / "worker"
        wdir.mkdir(mode=0o700)
        os.chmod(wdir, 0o700)
        write_watch_config(
            cfg_path,
            data_dir=root / "data",
            db_path=root / "monarr.db",
            watch_dir=watch_dir,
            scratch_dir=scratch_dir,
            tv_root=root / "tv",
            movie_root=root / "movies",
            music_root=root / "music",
            book_root=root / "books",
            usenet_dir=root / "usenet",
            staging_dir=root / "staging",
            web_port=18080,
            auth_token="tok",
            archive_watch_dir=watch_dir,
            lock_runtime_mutations=False,
            worker_dir=wdir,
        )
        assert f'worker_dir = "{wdir}"' in cfg_path.read_text(encoding="utf-8")


def assert_no_extraction(
    *,
    scratch_dir: Path,
    db_path: Path,
    snapshots: dict[Path, tuple[bytes, str, int, int] | tuple[bytes, str, int, int, int]],
) -> None:
    require(vri.list_files_under(scratch_dir) == [], "control_scratch_unexpected_files")
    require(list(scratch_dir.iterdir()) == [], "control_scratch_unexpected_entries")
    require(vab.query_sqlite_ro(db_path, RECEIPT_SQL) == [], "control_unexpected_kv_receipts")
    require(
        vab.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM media_files") == [(0,)],
        "control_unexpected_media_files",
    )
    assert_all_sources_unchanged(snapshots)


def run_trial(binary: str, *, worker_dir_arg: str | None = None) -> None:
    step = "setup"
    os.umask(0o077)
    auth_token = secrets.token_hex(32)

    with tempfile.TemporaryDirectory(prefix="monarr-p09b-watch-") as raw_tmp:
        root = Path(raw_tmp).resolve()
        os.chmod(root, 0o700)

        tmp_dir = root / "tmp"
        home_dir = root / "home"
        data_dir = root / "data"
        watch_dir = root / "watch"
        scratch_dir = root / "scratch"
        outside_dir = root / "outside"
        tv_root = root / "tv"
        movie_root = root / "movies"
        music_root = root / "music"
        book_root = root / "books"
        usenet_dir = root / "usenet"
        staging_dir = root / "staging"

        for folder in (
            tmp_dir,
            home_dir,
            data_dir,
            watch_dir,
            scratch_dir,
            outside_dir,
            tv_root,
            movie_root,
            music_root,
            book_root,
            usenet_dir,
            staging_dir,
        ):
            folder.mkdir(mode=0o700, exist_ok=True)
            os.chmod(folder, 0o700)

        e1_bytes = vta.make_synthetic_mkv("watch-ferry-s01e01", 4096)
        e2_bytes = vta.make_synthetic_mkv("watch-ferry-s01e02", 4608)
        part1_bytes, part2_bytes = vta.build_split_stored_zip(
            [(vta.E1_NAME, e1_bytes), (vta.E2_NAME, e2_bytes)]
        )
        neighbor_bytes = vta.make_synthetic_mkv("unrelated-neighbor-s01e03", 2048)
        sibling_archive_bytes = vta.build_stored_zip_entries(
            [("Sibling.Archive.S01E05.1080p.WEB-DL.mkv", vta.make_synthetic_mkv("watch-sibling-e5", 2048))]
        )
        mixed_extra_bytes = vta.make_synthetic_mkv("mixed-child-extra-s01e04", 2048)

        release_dir = watch_dir / "release-one"
        release_dir.mkdir(mode=0o700)
        os.chmod(release_dir, 0o700)
        part1_path = release_dir / vta.PART1_NAME
        part2_path = release_dir / vta.PART2_NAME
        write_private_file(part1_path, part1_bytes)
        write_private_file(part2_path, part2_bytes)

        neighbor_path = watch_dir / vta.NEIGHBOR_NAME
        write_private_file(neighbor_path, neighbor_bytes)
        sibling_archive_path = watch_dir / "Sibling.Archive.S01E05.zip"
        write_private_file(sibling_archive_path, sibling_archive_bytes)

        mixed_dir = watch_dir / "mixed-child"
        mixed_dir.mkdir(mode=0o700)
        os.chmod(mixed_dir, 0o700)
        mixed_p1 = mixed_dir / "Mixed.Pack.S01.zip.001"
        mixed_p2 = mixed_dir / "Mixed.Pack.S01.zip.002"
        mixed_extra = mixed_dir / "Mixed.Extra.S01E01.mkv"
        write_private_file(mixed_p1, part1_bytes)
        write_private_file(mixed_p2, part2_bytes)
        write_private_file(mixed_extra, mixed_extra_bytes)

        # Held adversarial children alphabetically before release-one so their
        # lock/hold state settles before release-one finishes extraction.
        nested_dir = watch_dir / "a-nested-child"
        nested_dir.mkdir(mode=0o700)
        os.chmod(nested_dir, 0o700)
        nested_zip_bytes = vta.build_stored_zip_entries(
            [("inner.zip", vta.build_stored_zip_entries([(vta.E1_NAME, e1_bytes)]))]
        )
        nested_zip_path = nested_dir / "Nested.Outer.S01.zip"
        write_private_file(nested_zip_path, nested_zip_bytes)

        traversal_dir = watch_dir / "a-traversal-child"
        traversal_dir.mkdir(mode=0o700)
        os.chmod(traversal_dir, 0o700)
        traversal_zip_bytes = vta.build_stored_zip_entries(
            [("../escape.mkv", vta.make_synthetic_mkv("watch-escape", 1024))]
        )
        traversal_zip_path = traversal_dir / "Hostile.Traversal.S01.zip"
        write_private_file(traversal_zip_path, traversal_zip_bytes)

        unsupported_dir = watch_dir / "a-unsupported-child"
        unsupported_dir.mkdir(mode=0o700)
        os.chmod(unsupported_dir, 0o700)
        unsupported_iso_path = unsupported_dir / "Release.Disc.S01.iso"
        write_private_file(unsupported_iso_path, b"ISO-9660-UNSUPPORTED-IMAGE")

        sym_target = outside_dir / "symlink-target"
        sym_target.mkdir(mode=0o700)
        os.chmod(sym_target, 0o700)
        sym_p1 = sym_target / "Symlink.Pack.S01.zip.001"
        sym_p2 = sym_target / "Symlink.Pack.S01.zip.002"
        write_private_file(sym_p1, part1_bytes)
        write_private_file(sym_p2, part2_bytes)
        os.symlink(sym_target, watch_dir / "symlink-child")

        source_snapshots = {
            p: vta.snapshot_file_with_links(p)
            for p in (
                part1_path,
                part2_path,
                neighbor_path,
                sibling_archive_path,
                mixed_p1,
                mixed_p2,
                mixed_extra,
                nested_zip_path,
                traversal_zip_path,
                unsupported_iso_path,
                sym_p1,
                sym_p2,
            )
        }

        expected_episodes = {vta.E1_NAME: e1_bytes, vta.E2_NAME: e2_bytes}
        expected_outputs_digest = compute_outputs_digest(expected_episodes)
        expected_binding_hex, expected_binding_id, expected_binding_hash = (
            compute_watch_binding(
                watch_dir,
                release_dir,
                [
                    (vta.PART1_NAME, part1_path, part1_bytes),
                    (vta.PART2_NAME, part2_path, part2_bytes),
                ],
            )
        )
        _, _, nested_binding_hash = compute_watch_binding(
            watch_dir,
            nested_dir,
            [("Nested.Outer.S01.zip", nested_zip_path, nested_zip_bytes)],
        )
        _, _, traversal_binding_hash = compute_watch_binding(
            watch_dir,
            traversal_dir,
            [("Hostile.Traversal.S01.zip", traversal_zip_path, traversal_zip_bytes)],
        )
        allowed_lock_hashes = {
            expected_binding_hash,
            nested_binding_hash,
            traversal_binding_hash,
        }
        watch_stat = os.stat(watch_dir, follow_symlinks=False)
        release_stat = os.stat(release_dir, follow_symlinks=False)
        watch_dev = u64_stat(watch_stat.st_dev, "watch_stat_dev_invalid")
        watch_ino = u64_stat(watch_stat.st_ino, "watch_stat_ino_invalid")
        release_dev = u64_stat(release_stat.st_dev, "child_stat_dev_invalid")
        release_ino = u64_stat(release_stat.st_ino, "child_stat_ino_invalid")

        db_path = data_dir / "monarr.db"
        cfg_path = root / "monarr.toml"
        web_port = vab.free_loopback_port()
        env = vab.private_env(tmp_dir, home_dir)
        worker_dir, worker_daemon = vta.resolve_worker_dir(
            binary, worker_dir_arg, env=env, cwd=root
        )

        def make_cfg(watch_opt: Path | None, locked: bool) -> None:
            write_watch_config(
                cfg_path,
                data_dir=data_dir,
                db_path=db_path,
                watch_dir=watch_dir,
                scratch_dir=scratch_dir,
                tv_root=tv_root,
                movie_root=movie_root,
                music_root=music_root,
                book_root=book_root,
                usenet_dir=usenet_dir,
                staging_dir=staging_dir,
                web_port=web_port,
                auth_token=auth_token,
                archive_watch_dir=watch_opt,
                lock_runtime_mutations=locked,
                worker_dir=worker_dir,
            )

        daemon: vis.MonarrDaemon | None = None
        try:
            for ctrl_name, watch_opt, locked in (
                ("control_default_off", None, False),
                ("control_lock_runtime_mutations", watch_dir, True),
            ):
                step = f"{ctrl_name}.start_daemon"
                make_cfg(watch_opt, locked)
                daemon = vis.MonarrDaemon(binary, cfg_path, env, root, web_port)
                daemon.start()
                step = f"{ctrl_name}.wait_readyz"
                wait_for_healthy_readiness(web_port, daemon)
                step = f"{ctrl_name}.settle_and_stop"
                time.sleep(POLL_SETTLE_SECS)
                daemon.stop()
                daemon = None
                step = f"{ctrl_name}.verify_no_extraction"
                assert_no_extraction(
                    scratch_dir=scratch_dir,
                    db_path=db_path,
                    snapshots=source_snapshots,
                )

            step = "enabled_extract_release_one.start_daemon"
            make_cfg(watch_dir, False)
            daemon = vis.MonarrDaemon(binary, cfg_path, env, root, web_port)
            daemon.start()
            step = "enabled_extract_release_one.wait_readyz"
            wait_for_healthy_readiness(web_port, daemon)

            last_diag: dict[str, Any] = {
                "reason": "unstarted",
                "counts": {},
            }

            def extracted_ready() -> list[Path] | None:
                files, reason, counts = inspect_scratch_layout(
                    scratch_dir=scratch_dir,
                    expected_binding_hash=expected_binding_hash,
                    expected_binding_id=expected_binding_id,
                    expected_source_root=release_dir,
                    expected_episodes=expected_episodes,
                    allowed_lock_hashes=allowed_lock_hashes,
                )
                last_diag["reason"] = reason
                last_diag["counts"] = counts
                return files

            step = "enabled_extract_release_one.wait_for_scratch_receipt"
            try:
                extracted_files = vab.wait_for(extracted_ready, timeout=35.0)
            except TimeoutError:
                daemon_alive = daemon.proc is not None and daemon.proc.poll() is None
                counts_str = ",".join(
                    f"{k}={v}" for k, v in sorted(last_diag["counts"].items())
                )
                raise SanitizedDiagnosticError(
                    f"timeout reason={last_diag['reason']} "
                    f"counts=[{counts_str}] "
                    f"daemon_alive={daemon_alive}",
                    invariant="extract_timeout",
                ) from None

            step = "enabled_extract_release_one.verify_outputs"
            require(
                extracted_files is not None and len(extracted_files) == 2,
                "extracted_file_count_mismatch",
            )
            require(
                vri.list_files_under(tv_root) == [],
                "unexpected_files_in_tv_root",
            )
            assert_all_sources_unchanged(source_snapshots)
            extracted_before = snapshot_extracted(scratch_dir)

            # Allow the worker to finish committing the durable KV receipt after writing
            # the scratch output receipt, and verify the daemon remains healthy.
            step = "enabled_extract_release_one.settle_db_commit"
            wait_for_healthy_readiness(web_port, daemon)
            time.sleep(1.0)

            step = "stop_and_verify_receipt_before_restart.stop_daemon"
            daemon.stop()
            daemon = None

            step = "stop_and_verify_receipt_before_restart.verify_zero_media_and_catalog"
            require(
                vab.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM media_files") == [(0,)],
                "media_files_nonzero",
            )
            require(
                vab.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM catalog_items") == [(0,)],
                "catalog_items_nonzero",
            )

            # If SIGTERM stopped the worker after scratch output receipt creation but
            # before the KV receipt transaction committed, run one bounded restart-safe
            # replay reconciliation so WatchReceipt is committed without re-extracting.
            step = "stop_and_verify_receipt_before_restart.read_kv_receipt"
            receipts_before: list[Any] = vab.query_sqlite_ro(db_path, RECEIPT_SQL)
            if len(receipts_before) == 0:
                step = "stop_and_verify_receipt_before_restart.reconcile_kv_commit"
                daemon = vis.MonarrDaemon(binary, cfg_path, env, root, web_port)
                daemon.start()
                wait_for_healthy_readiness(web_port, daemon)
                time.sleep(POLL_SETTLE_SECS)
                daemon.stop()
                daemon = None
                require(
                    snapshot_extracted(scratch_dir) == extracted_before,
                    "scratch_changed_during_reconcile",
                )
                receipts_before = vab.query_sqlite_ro(db_path, RECEIPT_SQL)

            step = "stop_and_verify_receipt_before_restart.verify_receipt_count"
            require(len(receipts_before) == 1, "receipt_row_count_mismatch")
            step = "stop_and_verify_receipt_before_restart.verify_receipt_schema"
            validate_kv_receipt_row(
                receipts_before[0],
                expected_binding_hex=expected_binding_hex,
                expected_binding_id=expected_binding_id,
                watch_dev=watch_dev,
                watch_ino=watch_ino,
                child_dev=release_dev,
                child_ino=release_ino,
                expected_output_count=len(expected_episodes),
                expected_outputs_digest=expected_outputs_digest,
            )

            step = "stop_and_verify_receipt_before_restart.verify_root_pin_count"
            root_pins_before: list[Any] = vab.query_sqlite_ro(db_path, ROOT_PIN_SQL)
            require(len(root_pins_before) == 1, "root_pin_row_count_mismatch")
            step = "stop_and_verify_receipt_before_restart.verify_root_pin_schema"
            validate_kv_root_pin_row(
                root_pins_before[0],
                watch_dir=watch_dir,
                watch_dev=watch_dev,
                watch_ino=watch_ino,
            )

            step = "restart_and_verify_idempotency.start_daemon"
            daemon = vis.MonarrDaemon(binary, cfg_path, env, root, web_port)
            daemon.start()
            step = "restart_and_verify_idempotency.wait_readyz"
            wait_for_healthy_readiness(web_port, daemon)
            step = "restart_and_verify_idempotency.settle_and_stop"
            time.sleep(POLL_SETTLE_SECS)
            daemon.stop()
            daemon = None

            step = "restart_and_verify_idempotency.verify_scratch_snapshot"
            require(
                snapshot_extracted(scratch_dir) == extracted_before,
                "scratch_changed_after_restart",
            )
            step = "restart_and_verify_idempotency.verify_scratch_layout"
            files_after, reason_after, _ = inspect_scratch_layout(
                scratch_dir=scratch_dir,
                expected_binding_hash=expected_binding_hash,
                expected_binding_id=expected_binding_id,
                expected_source_root=release_dir,
                expected_episodes=expected_episodes,
                allowed_lock_hashes=allowed_lock_hashes,
            )
            require(
                files_after is not None and len(files_after) == 2 and reason_after == "ready",
                "scratch_layout_invalid_after_restart",
            )
            step = "restart_and_verify_idempotency.verify_db_and_sources"
            require(
                vri.list_files_under(tv_root) == [],
                "unexpected_files_in_tv_root_after_restart",
            )
            require(
                vab.query_sqlite_ro(db_path, "SELECT COUNT(*) FROM media_files") == [(0,)],
                "media_files_nonzero_after_restart",
            )
            require(
                vab.query_sqlite_ro(db_path, RECEIPT_SQL) == receipts_before,
                "kv_receipt_changed_after_restart",
            )
            require(
                vab.query_sqlite_ro(db_path, ROOT_PIN_SQL) == root_pins_before,
                "kv_root_pin_changed_after_restart",
            )
            assert_all_sources_unchanged(source_snapshots)

            print(
                f"PASS P09-B archive watch trial: release-one extracted once, "
                f"controls/symlink/mixed/nested/traversal/unsupported held, sibling unchanged, idempotent across restart (step={step})"
            )
        except Exception as exc:
            raise SystemExit(format_sanitized_failure(step, exc)) from None
        finally:
            try:
                if daemon is not None:
                    daemon.stop()
            finally:
                if worker_daemon is not None:
                    worker_daemon.stop()


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    run_layout_contract_regression_checks()
    if args.self_test and not args.binary:
        print("PASS P09-B archive watch self-test")
        return 0
    binary = str(Path(vab.validate_environment(args.binary)).resolve())
    run_trial(binary, worker_dir_arg=args.worker_dir)
    return 0


if __name__ == "__main__":
    sys.excepthook = vab.redacted_excepthook
    raise SystemExit(main())
