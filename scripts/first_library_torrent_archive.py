"""qBittorrent native torrent-archive helper for the isolated Linux first-library trial."""

from collections import deque
import hashlib
import io
import json
import os
import sqlite3
import stat
import tempfile
import threading
import zipfile
from pathlib import Path

WORKER_SOCK = "/scratch/worker.sock"
_MAX_LOG_LINES = 512
_MAX_LOG_LINE_BYTES = 1024

# Static phrase -> static label mapping. Specific phrases precede wrapper phrases.
_ARCHIVE_WARNING_RULES: tuple[tuple[str, str, bool], ...] = (
    ("invalid archive root", "invalid_archive_root", True),
    ("invalid archive output", "invalid_archive_output", True),
    ("active attempt no longer valid", "attempt_invalid", True),
    ("attempt ownership mismatch", "attempt_ownership_mismatch", True),
    ("backend instance unavailable", "backend_unavailable", True),
    ("backend no longer owns attempt", "backend_unowned", True),
    ("transfer inspection failed", "transfer_inspection_failed", True),
    ("live torrent ownership or completion changed", "completion_changed", False),
    ("exact binding no longer active", "binding_inactive", True),
    ("binding claimed elsewhere", "binding_claimed_elsewhere", False),
    ("refusing torrent archive extraction", "refusing_archive_extraction", True),
    ("owned archive processing is disabled", "processing_disabled", True),
    (
        "owned archive processing requires native monarr-archive without external fallback",
        "requires_native_monarr_archive",
        True,
    ),
    ("media.torrent_archive_root is not configured", "archive_root_not_configured", True),
    (
        "torrent archive scratch root must be owned by current user with 0700 permissions",
        "archive_root_bad_permissions",
        True,
    ),
    (
        "owned archive scratch root must be owned by current user with 0700 permissions",
        "archive_root_bad_permissions",
        True,
    ),
    (
        "torrent_archive_root must be an explicitly configured storage.download_roots entry",
        "archive_root_not_in_download_roots",
        True,
    ),
    (
        "torrent archive source_root must be within a distinct explicitly configured storage.download_roots entry",
        "source_root_not_in_download_roots",
        True,
    ),
    ("torrent archive scratch_root must be disjoint from", "archive_root_not_disjoint", True),
    ("torrent archive source_root must be disjoint from", "source_root_not_disjoint", True),
    (
        "owned archive scratch root must not alias download or source root",
        "owned_archive_root_alias",
        True,
    ),
    (
        "owned archive scratch root must not alias isolated worker root",
        "owned_archive_worker_alias",
        True,
    ),
    ("isolated worker must use a separate scratch root", "worker_scratch_alias", True),
    ("private archive worker required", "worker_socket_or_perms_invalid", True),
    ("worker requires a private root and unix socket", "worker_socket_or_perms_invalid", True),
    ("usenet worker directory is busy or cannot be locked", "worker_dir_busy_or_locked", False),
    ("worker has unclaimed scratch, inspect before retrying", "worker_unclaimed_scratch", True),
    ("archive helper or its sandbox is unavailable, inputs retained", "archive_helper_unavailable", True),
    ("split zip requires the native archive worker", "split_zip_requires_native_worker", True),
    ("owned archive processing did not unpack any archive", "archive_not_unpacked", True),
    ("owned archive produced no verified output files", "archive_no_verified_outputs", True),
    ("owned archive lock path is not a regular file", "archive_lock_not_regular", True),
    ("owned archive output file must not be hard-linked", "archive_output_hardlinked", True),
    ("owned archive staged output must not be hard-linked", "archive_output_hardlinked", True),
    ("owned archive receipt must not be hard-linked", "archive_receipt_hardlinked", True),
    ("owned archive entry must be single-linked", "archive_entry_not_single_linked", True),
    ("insufficient disk space for usenet processing", "insufficient_disk_space", True),
    ("unsafe or ambiguous usenet filename", "unsafe_archive_filename", True),
    ("archive or parity data disguised as media", "disguised_archive_as_media", True),
    ("nested archive or parity file held for review", "nested_archive_held", True),
    ("duplicate archive entry or file count exceeded", "archive_output_duplicate_or_limit", True),
    ("cannot list archive, unsupported, encrypted or incomplete set", "archive_list_failed", True),
    (
        "archive extraction failed, encrypted, damaged or incomplete set",
        "archive_extraction_failed",
        True,
    ),
    ("no eligible media after usenet processing", "no_eligible_media_after_processing", True),
    ("missing archive volume", "missing_archive_volume", True),
    ("duplicate archive volume", "duplicate_archive_volume", True),
    ("duplicate transfer file slot or path", "duplicate_transfer_slot", True),
    ("torrent file path contains traversal", "archive_path_traversal", True),
    ("torrent file entry missing valid utf-8 filename", "archive_invalid_utf8_filename", True),
    ("duplicate selected archive entry name", "duplicate_archive_entry", True),
    ("empty selected archive file is not permitted", "empty_archive_entry", True),
    ("selected archive file is incomplete or unverified", "incomplete_archive_entry", True),
    ("all archive volumes marked donotdownload", "archive_volumes_excluded", True),
    (
        "torrent has excluded archive or parity parts; holding extraction",
        "excluded_archive_or_parity_parts",
        True,
    ),
    ("torrent contains mixed raw media and archive files", "mixed_raw_media_and_archive", True),
    ("torrent contains mixed unrelated files and archive files", "mixed_unrelated_and_archive", True),
    ("torrent contains multiple archive sets", "multiple_archive_sets", True),
    ("torrent missing accepted attempt ownership marker", "missing_ownership_marker", True),
    ("torrent has conflicting monarr ownership markers", "conflicting_ownership_markers", True),
    ("torrent is not in a completed state", "torrent_not_completed", False),
    ("torrent progress is incomplete", "torrent_progress_incomplete", False),
    ("torrent still has remaining bytes", "torrent_remaining_bytes", False),
    ("torrent pieces are incomplete or unverified", "torrent_pieces_incomplete", False),
    ("torrent contains no files", "torrent_no_files", True),
    ("torrent contains no supported archive files", "torrent_no_supported_archives", True),
    ("selected archive entry count outside processing limits", "archive_count_limit", True),
    ("selected archive input exceeds output byte limit", "archive_size_limit", True),
    ("holding torrent archive import: processor failed", "archive_processor_failed", True),
)
_FATAL_LABELS = frozenset(label for _, label, fatal in _ARCHIVE_WARNING_RULES if fatal)
_ORDERED_LABELS = tuple(dict.fromkeys(label for _, label, _ in _ARCHIVE_WARNING_RULES))


class BoundedDaemonLog:
    """Bounded in-memory daemon stderr/stdout capture for static warning classification."""

    def __init__(self, max_lines: int = _MAX_LOG_LINES, max_line_bytes: int = _MAX_LOG_LINE_BYTES):
        self._lines: deque[str] = deque(maxlen=max_lines)
        self._max_line_bytes = max_line_bytes
        self._lock = threading.Lock()
        self._threads: list[threading.Thread] = []

    def clear(self) -> None:
        with self._lock:
            self._lines.clear()

    def append_line(self, raw_line: bytes | str) -> None:
        if isinstance(raw_line, bytes):
            clipped = raw_line[: self._max_line_bytes]
            text = clipped.decode("utf-8", errors="replace").strip()
        else:
            text = raw_line[: self._max_line_bytes].strip()
        if not text:
            return
        with self._lock:
            self._lines.append(text)

    def attach(self, proc) -> None:
        stream = getattr(proc, "stdout", None)
        if stream is None:
            return

        def _drain() -> None:
            try:
                while True:
                    line = stream.readline(self._max_line_bytes + 1)
                    if not line:
                        break
                    self.append_line(line)
            except (OSError, ValueError):
                pass
            finally:
                try:
                    stream.close()
                except OSError:
                    pass

        thread = threading.Thread(target=_drain, daemon=True)
        thread.start()
        with self._lock:
            self._threads.append(thread)

    def classify(self) -> list[str]:
        with self._lock:
            snapshot = list(self._lines)
        return classify_archive_warnings(snapshot)

    def fatal_error(self) -> str | None:
        with self._lock:
            snapshot = list(self._lines)
        return check_fatal_archive_error(snapshot)


def classify_archive_warnings(lines: list[str] | tuple[str, ...]) -> list[str]:
    """Map captured daemon lines to sorted static warning labels without leaking raw text."""
    found: set[str] = set()
    for line in lines:
        lower = line.lower()
        for phrase, label, _ in _ARCHIVE_WARNING_RULES:
            if phrase in lower:
                found.add(label)
    return sorted(found)


def check_fatal_archive_error(lines: list[str] | tuple[str, ...]) -> str | None:
    """Return the most specific static fatal archive error label, if any."""
    labels = set(classify_archive_warnings(lines))
    for label in _ORDERED_LABELS:
        if label in labels and label in _FATAL_LABELS:
            return label
    return None


def worker_socket_ready(sock_path: str = WORKER_SOCK) -> bool:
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


def safe_archive_diagnostics(
    archive_root: Path,
    worker_sock: str = WORKER_SOCK,
    log_buffer: BoundedDaemonLog | None = None,
) -> dict:
    """Build safe boolean/static-label diagnostics for archive_root and worker socket."""
    root_exists = archive_root.is_dir() and not archive_root.is_symlink()
    has_receipt = False
    has_lock = False
    has_staged_dir = False
    has_output_dir = False

    if root_exists:
        try:
            for entry in archive_root.iterdir():
                name = entry.name
                if name == ".monarr-owned-archive-receipt.json" and entry.is_file():
                    has_receipt = True
                elif name.startswith(".lock-"):
                    has_lock = True
                elif (name.startswith(".stage-") or name.startswith(".owned-archive-")) and entry.is_dir():
                    has_staged_dir = True
                elif (
                    entry.is_dir()
                    and not entry.is_symlink()
                    and len(name) == 64
                    and all(ch in "0123456789abcdef" for ch in name)
                ):
                    has_output_dir = True
                    if (entry / ".monarr-owned-archive-receipt.json").is_file():
                        has_receipt = True
        except OSError:
            pass

    out: dict = {
        "archive_root_exists": root_exists,
        "has_receipt": has_receipt,
        "has_lock": has_lock,
        "has_staged_dir": has_staged_dir,
        "has_output_dir": has_output_dir,
        "worker_socket": worker_socket_ready(worker_sock),
    }
    if log_buffer is not None:
        out["warnings"] = log_buffer.classify()
    return out


def archive_filename(pack_title: str) -> str:
    """Return the deterministic single-file ZIP archive name for the season pack."""
    return pack_title + ".zip"


def build_deterministic_zip(names: dict[str, str], samples: dict[str, bytes]) -> bytes:
    """Build a deterministic ZIP containing only the two path-safe sample MKVs."""
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
        for key in ("e1", "e2"):
            info = zipfile.ZipInfo(filename=names[key], date_time=(2024, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = 0o644 << 16
            zf.writestr(info, samples[key])
    return buf.getvalue()


def build_pack_payload(
    root_dir: Path,
    pack_title: str,
    names: dict[str, str],
    samples: dict[str, bytes],
    encode,
) -> tuple[bytes, str]:
    """Write the deterministic pack ZIP under root_dir and return (.torrent bytes, info_hash)."""
    zip_name = archive_filename(pack_title)
    zip_bytes = build_deterministic_zip(names, samples)
    (root_dir / zip_name).write_bytes(zip_bytes)
    piece = 16384
    info = {
        "name": zip_name,
        "length": len(zip_bytes),
        "piece length": piece,
        "pieces": b"".join(
            hashlib.sha1(zip_bytes[i : i + piece]).digest()
            for i in range(0, len(zip_bytes), piece)
        ),
    }
    return encode({"info": info}), hashlib.sha1(encode(info)).hexdigest()


def check_qb_archive_slots(
    q_fn,
    port: int,
    pack_hash: str,
    pack_title: str,
    root_dir: Path,
) -> None:
    """Assert qBittorrent exposes only the single completed raw ZIP file slot."""
    expected_name = archive_filename(pack_title)
    expected_size = (root_dir / expected_name).stat().st_size
    rows = json.loads(q_fn(port, "torrents/files?hash=" + pack_hash))
    assert len(rows) == 1, rows
    row = rows[0]
    assert row["index"] == 0 and row["priority"] == 1 and row["progress"] == 1, row
    assert Path(row["name"]).name == expected_name and row["size"] == expected_size, row


def _find_archive_output_dir(archive_root: Path) -> Path:
    """Locate the single committed 64-hex verified directory under torrent_archive_root."""
    dirs = []
    for entry in archive_root.iterdir():
        if entry.name.startswith(".lock-"):
            assert entry.is_file() and not entry.is_symlink(), entry
            continue
        assert not entry.name.startswith(".stage-"), f"leftover staging dir: {entry.name}"
        assert entry.is_dir() and not entry.is_symlink(), entry
        assert len(entry.name) == 64 and all(ch in "0123456789abcdef" for ch in entry.name), entry.name
        assert (entry.stat().st_mode & 0o077) == 0, entry
        dirs.append(entry)
    assert len(dirs) == 1, dirs
    return dirs[0]


def _verify_receipt_and_derivatives(
    archive_dir: Path,
    raw_zip_path: Path,
    names: dict[str, str],
    samples: dict[str, bytes],
    evidence_fn,
) -> dict:
    """Verify .monarr-owned-archive-receipt.json and extracted derivative MKV evidence."""
    receipt_path = archive_dir / ".monarr-owned-archive-receipt.json"
    assert receipt_path.is_file() and not receipt_path.is_symlink()
    assert receipt_path.stat().st_nlink == 1
    receipt = json.loads(receipt_path.read_text())
    assert receipt.get("version") == 1, receipt

    raw_sha = hashlib.sha256(raw_zip_path.read_bytes()).hexdigest()
    entries = receipt["input"]["entries"]
    assert len(entries) == 1
    assert entries[0]["name"] == raw_zip_path.name
    assert entries[0]["size"] == raw_zip_path.stat().st_size
    assert entries[0]["sha256"] == raw_sha

    expected_outputs = sorted(
        (names[k], len(samples[k]), hashlib.sha256(samples[k]).hexdigest())
        for k in ("e1", "e2")
    )
    actual_outputs = [
        (out["relative_path"], out["size_bytes"], out["sha256"])
        for out in receipt["outputs"]
    ]
    assert actual_outputs == expected_outputs, (actual_outputs, expected_outputs)

    deriv_ids = {}
    for k in ("e1", "e2"):
        deriv_path = archive_dir / names[k]
        assert deriv_path.is_file() and not deriv_path.is_symlink()
        data = deriv_path.read_bytes()
        assert data == samples[k]
        st = deriv_path.stat()
        assert st.st_nlink == 1, (deriv_path, st.st_nlink)
        deriv_ids[k] = (st.st_dev, st.st_ino, hashlib.sha256(data).digest())

    dir_st = archive_dir.stat()
    return {
        "dir_id": (dir_st.st_dev, dir_st.st_ino),
        "receipt_ev": evidence_fn(receipt_path),
        "deriv_ids": deriv_ids,
    }


def _slot_rows(query_fn, pack_hash: str) -> list[tuple]:
    return query_fn(
        "SELECT file_index,catalog_node_id,media_file_id,relative_path,size_bytes "
        "FROM transfer_file_bindings WHERE info_hash=? ORDER BY file_index",
        (pack_hash,),
    )


def assert_e01_archive_state(
    query_fn,
    archive_root: Path,
    pack_hash: str,
    first_media: tuple[str, str],
    names: dict[str, str],
    samples: dict[str, bytes],
    evidence_fn,
    raw_archive_ev: tuple,
    raw_zip_path: Path,
) -> dict:
    """Verify E01 slot bindings, raw archive preservation, and per-derivative evidence."""
    assert evidence_fn(raw_zip_path) == raw_archive_ev
    assert Path(first_media[1]).read_bytes() == samples["e1"]

    slots = _slot_rows(query_fn, pack_hash)
    assert slots == [
        (1, "episode-1", first_media[0], names["e1"], len(samples["e1"])),
        (2, "episode-2", None, names["e2"], len(samples["e2"])),
    ], slots

    archive_dir = _find_archive_output_dir(archive_root)
    return _verify_receipt_and_derivatives(archive_dir, raw_zip_path, names, samples, evidence_fn)


def assert_e02_receipt_reuse(
    query_fn,
    archive_root: Path,
    pack_hash: str,
    first_id: str,
    second_id: str,
    names: dict[str, str],
    samples: dict[str, bytes],
    evidence_fn,
    e01_state: dict,
    raw_archive_ev: tuple,
    raw_zip_path: Path,
) -> None:
    """Verify E02 recovery reused the exact receipt and derivative files without re-extracting."""
    assert evidence_fn(raw_zip_path) == raw_archive_ev
    slots = _slot_rows(query_fn, pack_hash)
    assert slots == [
        (1, "episode-1", first_id, names["e1"], len(samples["e1"])),
        (2, "episode-2", second_id, names["e2"], len(samples["e2"])),
    ], slots

    archive_dir = _find_archive_output_dir(archive_root)
    current = _verify_receipt_and_derivatives(archive_dir, raw_zip_path, names, samples, evidence_fn)
    assert current["dir_id"] == e01_state["dir_id"]
    assert current["receipt_ev"] == e01_state["receipt_ev"]
    assert current["deriv_ids"] == e01_state["deriv_ids"]


def _regression_self_test() -> None:
    def _encode(v):
        if isinstance(v, int):
            return b"i%d" % v + b"e"
        if isinstance(v, list):
            return b"l" + b"".join(map(_encode, v)) + b"e"
        if isinstance(v, dict):
            return b"d" + b"".join(_encode(k) + _encode(x) for k, x in sorted(v.items())) + b"e"
        data = v.encode() if isinstance(v, str) else v
        return str(len(data)).encode() + b":" + data

    def _evidence(path: Path) -> tuple:
        s = path.stat()
        return (
            s.st_dev,
            s.st_ino,
            s.st_uid,
            s.st_gid,
            s.st_mode,
            s.st_nlink,
            s.st_mtime_ns,
            hashlib.sha256(path.read_bytes()).digest(),
        )

    names = {
        "e1": "Night.Ferry.S01E01.1080p.WEB-DL.mkv",
        "e2": "Night.Ferry.S01E02.1080p.WEB-DL.mkv",
    }
    samples = {"e1": b"E1" * 1024, "e2": b"E2" * 1024}
    pack_title = "Night.Ferry.S01.1080p.WEB-DL-GRP"

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        src_dir = root / "source"
        mir_dir = root / "mirror"
        arc_dir = root / "archive"
        tv_dir = root / "tv"
        for d in (src_dir, mir_dir, arc_dir, tv_dir):
            d.mkdir(mode=0o700)

        t1, h1 = build_pack_payload(src_dir, pack_title, names, samples, _encode)
        t2, h2 = build_pack_payload(mir_dir, pack_title, names, samples, _encode)
        assert (t1, h1) == (t2, h2)

        raw_zip = src_dir / archive_filename(pack_title)
        raw_ev = _evidence(raw_zip)
        with zipfile.ZipFile(raw_zip, "r") as zf:
            assert zf.namelist() == [names["e1"], names["e2"]]
            assert zf.read(names["e1"]) == samples["e1"]
            assert zf.read(names["e2"]) == samples["e2"]

        def fake_q(_port, path):
            assert path == f"torrents/files?hash={h1}"
            return json.dumps([
                {"index": 0, "priority": 1, "progress": 1, "name": raw_zip.name, "size": raw_zip.stat().st_size}
            ]).encode()

        check_qb_archive_slots(fake_q, 9099, h1, pack_title, src_dir)

        verified_dir = arc_dir / ("a" * 64)
        verified_dir.mkdir(mode=0o700)
        for k in ("e1", "e2"):
            (verified_dir / names[k]).write_bytes(samples[k])
        receipt_obj = {
            "version": 1,
            "input": {
                "entries": [
                    {
                        "name": raw_zip.name,
                        "size": raw_zip.stat().st_size,
                        "sha256": hashlib.sha256(raw_zip.read_bytes()).hexdigest(),
                    }
                ]
            },
            "outputs": [
                {
                    "relative_path": names[k],
                    "size_bytes": len(samples[k]),
                    "sha256": hashlib.sha256(samples[k]).hexdigest(),
                }
                for k in sorted(("e1", "e2"), key=lambda x: names[x])
            ],
        }
        (verified_dir / ".monarr-owned-archive-receipt.json").write_text(json.dumps(receipt_obj))

        e1_pub = tv_dir / names["e1"]
        e1_pub.write_bytes(samples["e1"])

        conn = sqlite3.connect(":memory:")
        conn.execute(
            "CREATE TABLE transfer_file_bindings("
            "info_hash TEXT, file_index INTEGER, catalog_node_id TEXT, "
            "media_file_id TEXT, relative_path TEXT, size_bytes INTEGER)"
        )
        conn.executemany(
            "INSERT INTO transfer_file_bindings VALUES(?,?,?,?,?,?)",
            [
                (h1, 1, "episode-1", "mf-1", names["e1"], len(samples["e1"])),
                (h1, 2, "episode-2", None, names["e2"], len(samples["e2"])),
            ],
        )
        q_fn = lambda sql, params=(): conn.execute(sql, params).fetchall()

        e01_state = assert_e01_archive_state(
            q_fn, arc_dir, h1, ("mf-1", str(e1_pub)), names, samples, _evidence, raw_ev, raw_zip
        )
        conn.execute(
            "UPDATE transfer_file_bindings SET media_file_id='mf-2' WHERE info_hash=? AND file_index=2",
            (h1,),
        )
        assert_e02_receipt_reuse(
            q_fn, arc_dir, h1, "mf-1", "mf-2", names, samples, _evidence, e01_state, raw_ev, raw_zip
        )

        # Hardlinked derivative (nlink > 1) must fail both E01 and E02 verification.
        e1_deriv = verified_dir / names["e1"]
        e1_hardlink = tv_dir / "hardlink.mkv"
        os.link(e1_deriv, e1_hardlink)
        try:
            for label, fn in (
                (
                    "E01",
                    lambda: assert_e01_archive_state(
                        q_fn, arc_dir, h1, ("mf-1", str(e1_pub)), names, samples, _evidence, raw_ev, raw_zip
                    ),
                ),
                (
                    "E02",
                    lambda: assert_e02_receipt_reuse(
                        q_fn, arc_dir, h1, "mf-1", "mf-2", names, samples, _evidence, e01_state, raw_ev, raw_zip
                    ),
                ),
            ):
                try:
                    fn()
                except AssertionError:
                    pass
                else:
                    raise AssertionError(f"expected hardlinked derivative to fail {label} check")
        finally:
            e1_hardlink.unlink()

        # Re-extracting E01 derivative (new inode) must fail receipt reuse check.
        e1_deriv.unlink()
        e1_deriv.write_bytes(samples["e1"])
        try:
            assert_e02_receipt_reuse(
                q_fn, arc_dir, h1, "mf-1", "mf-2", names, samples, _evidence, e01_state, raw_ev, raw_zip
            )
        except AssertionError:
            pass
        else:
            raise AssertionError("expected re-extracted derivative inode to fail reuse check")

        # Bounded daemon log classification and safe archive diagnostics regression.
        log_buf = BoundedDaemonLog(max_lines=3, max_line_bytes=256)
        log_buf.append_line(b"WARN irrelevant http://secret.example/token=abc123")
        log_buf.append_line("WARN holding torrent archive import: processor failed error=worker requires a private root and Unix socket /scratch/secret")
        log_buf.append_line("WARN torrent progress is incomplete")
        labels = log_buf.classify()
        assert labels == [
            "archive_processor_failed",
            "torrent_progress_incomplete",
            "worker_socket_or_perms_invalid",
        ], labels
        assert log_buf.fatal_error() == "worker_socket_or_perms_invalid"
        for lbl in labels:
            assert "/" not in lbl and "secret" not in lbl and "token" not in lbl

        # Single-link violation log classification precedes archive_processor_failed.
        hardlink_log = BoundedDaemonLog(max_lines=4, max_line_bytes=256)
        hardlink_log.append_line(
            "WARN holding torrent archive import: processor failed error=owned archive output file must not be hard-linked path=/secret/file.mkv"
        )
        assert hardlink_log.classify() == [
            "archive_output_hardlinked",
            "archive_processor_failed",
        ]
        assert hardlink_log.fatal_error() == "archive_output_hardlinked"

        # Bounded eviction drops oldest entries.
        log_buf.append_line("unrelated line 1")
        log_buf.append_line("unrelated line 2")
        assert log_buf.fatal_error() is None

        (arc_dir / ".lock-test").write_text("")
        (arc_dir / ".stage-test").mkdir(mode=0o700)
        diag = safe_archive_diagnostics(arc_dir, worker_sock=str(root / "missing.sock"), log_buffer=log_buf)
        assert diag == {
            "archive_root_exists": True,
            "has_receipt": True,
            "has_lock": True,
            "has_staged_dir": True,
            "has_output_dir": True,
            "worker_socket": False,
            "warnings": ["torrent_progress_incomplete"],
        }, diag


if __name__ == "__main__":
    _regression_self_test()
