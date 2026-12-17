"""Concurrent E02 direct-read contention helper for verify_first_library.py."""

import contextlib
import hashlib
import http.client
import io
import json
import os
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


def _qb_info_snapshot(q, port, torrent_hash, is_mirror):
    rows = json.loads(q(port, "torrents/info?hashes=" + torrent_hash))
    assert len(rows) == 1 and rows[0]["hash"] == torrent_hash
    row = rows[0]
    if is_mirror:
        assert row["state"] in ("stoppedUP", "pausedUP")
        assert row["save_path"] == "/jobs/mirror"
        assert not row["tags"]
    else:
        assert row["state"] in ("stalledUP", "uploading", "forcedUP")
        assert row["save_path"] == "/jobs/source"
    assert row["progress"] == 1 and row["amount_left"] == 0
    assert row["downloaded"] == 0 and row["uploaded"] == 0
    assert row.get("downloaded_session", 0) == 0 and row.get("uploaded_session", 0) == 0
    assert row["dlspeed"] == 0 and row["upspeed"] == 0
    assert row["size"] > 0 and row["total_size"] == row["size"] and row["completed"] == row["size"]
    assert row.get("trackers_count", 0) == 0
    flags = {
        "hash": row["hash"],
        "save_path": row["save_path"],
        "category": row.get("category", ""),
        "tags": sorted(t.strip() for t in row["tags"].split(",") if t.strip()),
        "progress": row["progress"],
        "amount_left": row["amount_left"],
        "size": row["size"],
        "total_size": row["total_size"],
        "completed": row["completed"],
        "downloaded": row["downloaded"],
        "uploaded": row["uploaded"],
        "downloaded_session": row.get("downloaded_session", 0),
        "uploaded_session": row.get("uploaded_session", 0),
        "dlspeed": row["dlspeed"],
        "upspeed": row["upspeed"],
        "seq_dl": row.get("seq_dl"),
        "f_l_piece_prio": row.get("f_l_piece_prio"),
        "super_seeding": row.get("super_seeding"),
        "auto_tmm": row.get("auto_tmm"),
        "force_start": row.get("force_start"),
    }
    files = json.loads(q(port, "torrents/files?hash=" + torrent_hash))
    slots = [
        (r["index"], Path(r["name"]).name, r["size"], r["priority"], r["progress"])
        for r in files
    ]
    trackers = json.loads(q(port, "torrents/trackers?hash=" + torrent_hash))
    assert all(t["url"].startswith("**") or t["url"].startswith("http://127.0.0.1") for t in trackers)
    assert not [t for t in trackers if not t["url"].startswith("**")]
    assert len(trackers) == len({t["url"] for t in trackers})
    tracker_snap = tuple((t["url"], t["tier"]) for t in trackers)
    return {"flags": flags, "slots": slots, "trackers": tracker_snap}


def _tx_info_snapshot(tx, port, torrent_hash, is_mirror):
    (row,) = [r for r in tx.rows(port) if r["hashString"] == torrent_hash]
    assert not row["error"] and not row["haveUnchecked"]
    assert row["percentDone"] == 1
    assert row["downloadedEver"] == 0 and row["uploadedEver"] == 0
    assert row["leftUntilDone"] == 0
    assert row["haveValid"] == row["totalSize"] == row["sizeWhenDone"] > 0
    if is_mirror:
        assert row["downloadDir"] == "/jobs/mirror"
        assert row["status"] == 0 and not row["labels"]
    else:
        assert row["downloadDir"] == "/jobs/source"
        assert row["status"] == 6
    flags = {
        "id": row["id"],
        "hashString": row["hashString"],
        "status": row["status"],
        "labels": list(row["labels"]),
        "downloadDir": row["downloadDir"],
        "downloadedEver": row["downloadedEver"],
        "uploadedEver": row["uploadedEver"],
        "haveValid": row["haveValid"],
        "haveUnchecked": row["haveUnchecked"],
        "leftUntilDone": row["leftUntilDone"],
        "totalSize": row["totalSize"],
        "sizeWhenDone": row["sizeWhenDone"],
        "percentDone": row["percentDone"],
    }
    slots = {
        "files": [(f["name"], f["length"], f["bytesCompleted"]) for f in row["files"]],
        "fileStats": [(s["wanted"], s["priority"], s["bytesCompleted"]) for s in row["fileStats"]],
    }
    trackers = [(t.get("tier"), t.get("announce")) for t in row["trackerStats"]]
    return {"flags": flags, "slots": slots, "trackers": trackers}


def capture_state(
    *,
    tx,
    q,
    owner,
    mirror,
    docs,
    control,
    titles,
    names,
    evidence,
    source_file,
    e2_library_path,
    other_path,
    protected_path,
    alias_path,
    stopped_mirror,
    requests,
):
    """Capture seeded inodes/hardlinks, selected slots, mirror, paused sibling, flags and trackers."""
    assert stopped_mirror()
    req_states = requests()
    assert req_states["hold"] == "pending"

    mirror_root = Path("/jobs/mirror") / titles["pack"]
    seed_inodes = {
        "e1_source": evidence(source_file("e1")),
        "e2_source": evidence(source_file("e2")),
        "e2_library": evidence(Path(e2_library_path)),
        "hd_source": evidence(source_file("hd")),
        "uhd_source": evidence(source_file("uhd")),
        "mirror_e1": evidence(mirror_root / names["e1"]),
        "mirror_e2": evidence(mirror_root / names["e2"]),
        "protected_seed": evidence(protected_path),
        "protected_alias": evidence(alias_path),
        "unrelated": evidence(other_path),
    }
    for key in ("e1_source", "e2_source", "e2_library", "hd_source", "uhd_source", "protected_seed", "protected_alias"):
        assert seed_inodes[key][5] == 2
    assert Path(e2_library_path).samefile(source_file("e2"))

    owner_keys = ("pack", "hd", "uhd")
    if tx is not None:
        owner_snap = {k: _tx_info_snapshot(tx, owner, docs[k][1], False) for k in owner_keys}
        mirror_snap = _tx_info_snapshot(tx, mirror, control[1], True)
        assert owner_snap["pack"]["flags"]["hashString"] != mirror_snap["flags"]["hashString"]
        assert owner_snap["pack"]["flags"]["downloadDir"] != mirror_snap["flags"]["downloadDir"]
        for snap in (*owner_snap.values(), mirror_snap):
            tid = snap["flags"]["id"]
            assert isinstance(tid, int) and not isinstance(tid, bool) and tid > 0
    else:
        owner_snap = {k: _qb_info_snapshot(q, owner, docs[k][1], False) for k in owner_keys}
        mirror_snap = _qb_info_snapshot(q, mirror, control[1], True)
        assert owner_snap["pack"]["flags"]["hash"] == mirror_snap["flags"]["hash"]
        assert owner_snap["pack"]["flags"]["save_path"] != mirror_snap["flags"]["save_path"]

    return {
        "seed_inodes": seed_inodes,
        "owner": owner_snap,
        "mirror": mirror_snap,
        "paused_sibling": req_states["hold"],
    }


_SENSITIVE_FLAG_FIELDS = frozenset({"id", "hash", "hashString", "save_path", "downloadDir", "category"})
_SAFE_OWNER_KEYS = frozenset({"pack", "hd", "uhd"})


def _is_safe_scalar(val):
    return val is None or isinstance(val, (bool, int, float))


def _format_scalar_diff(b_val, a_val):
    if _is_safe_scalar(b_val) and _is_safe_scalar(a_val):
        return f"before={b_val!r} after={a_val!r}"
    if isinstance(b_val, (str, bytes, list, tuple, dict, set)) and isinstance(a_val, (str, bytes, list, tuple, dict, set)):
        return f"changed len_before={len(b_val)} len_after={len(a_val)}"
    return "changed"


def _log_flags_diff(prefix, b_flags, a_flags):
    if not isinstance(b_flags, dict) or not isinstance(a_flags, dict):
        print(f"[assert_preserved] {prefix}.flags: type_changed", flush=True)
        return
    for key in sorted(set(b_flags) | set(a_flags)):
        if key not in b_flags:
            print(f"[assert_preserved] {prefix}.flags.{key}: missing_in_before", flush=True)
            continue
        if key not in a_flags:
            print(f"[assert_preserved] {prefix}.flags.{key}: missing_in_after", flush=True)
            continue
        b_val = b_flags[key]
        a_val = a_flags[key]
        if b_val == a_val:
            continue
        if key in ("labels", "tags"):
            if isinstance(b_val, (list, tuple)) and isinstance(a_val, (list, tuple)):
                if len(b_val) == len(a_val) and sorted(b_val) == sorted(a_val):
                    print(f"[assert_preserved] {prefix}.flags.{key}: order_only len={len(a_val)}", flush=True)
                else:
                    print(
                        f"[assert_preserved] {prefix}.flags.{key}: set_changed len_before={len(b_val)} len_after={len(a_val)}",
                        flush=True,
                    )
            else:
                print(f"[assert_preserved] {prefix}.flags.{key}: type_changed", flush=True)
        elif key in _SENSITIVE_FLAG_FIELDS:
            if isinstance(b_val, (str, bytes, list, tuple, dict, set)) and isinstance(a_val, (str, bytes, list, tuple, dict, set)):
                print(
                    f"[assert_preserved] {prefix}.flags.{key}: changed len_before={len(b_val)} len_after={len(a_val)}",
                    flush=True,
                )
            else:
                print(f"[assert_preserved] {prefix}.flags.{key}: changed", flush=True)
        else:
            print(f"[assert_preserved] {prefix}.flags.{key}: {_format_scalar_diff(b_val, a_val)}", flush=True)


def _log_slots_diff(prefix, b_slots, a_slots):
    if isinstance(b_slots, dict) and isinstance(a_slots, dict):
        b_files = b_slots.get("files")
        a_files = a_slots.get("files")
        if b_files != a_files:
            if not isinstance(b_files, (list, tuple)) or not isinstance(a_files, (list, tuple)):
                print(f"[assert_preserved] {prefix}.slots.files: type_changed", flush=True)
            elif len(b_files) != len(a_files):
                print(
                    f"[assert_preserved] {prefix}.slots.files: len_before={len(b_files)} len_after={len(a_files)}",
                    flush=True,
                )
            else:
                for idx, (bf, af) in enumerate(zip(b_files, a_files)):
                    if bf == af:
                        continue
                    if isinstance(bf, (list, tuple)) and isinstance(af, (list, tuple)) and len(bf) == 3 and len(af) == 3:
                        parts = []
                        if bf[0] != af[0]:
                            parts.append("name_changed=True")
                        if bf[1] != af[1]:
                            parts.append(f"length={_format_scalar_diff(bf[1], af[1])}")
                        if bf[2] != af[2]:
                            parts.append(f"bytesCompleted={_format_scalar_diff(bf[2], af[2])}")
                        print(f"[assert_preserved] {prefix}.slots.files[{idx}]: {', '.join(parts)}", flush=True)
                    else:
                        print(f"[assert_preserved] {prefix}.slots.files[{idx}]: changed", flush=True)

        b_stats = b_slots.get("fileStats")
        a_stats = a_slots.get("fileStats")
        if b_stats != a_stats:
            if not isinstance(b_stats, (list, tuple)) or not isinstance(a_stats, (list, tuple)):
                print(f"[assert_preserved] {prefix}.slots.fileStats: type_changed", flush=True)
            elif len(b_stats) != len(a_stats):
                print(
                    f"[assert_preserved] {prefix}.slots.fileStats: len_before={len(b_stats)} len_after={len(a_stats)}",
                    flush=True,
                )
            else:
                for idx, (bs, as_) in enumerate(zip(b_stats, a_stats)):
                    if bs == as_:
                        continue
                    if isinstance(bs, (list, tuple)) and isinstance(as_, (list, tuple)) and len(bs) == 3 and len(as_) == 3:
                        parts = []
                        if bs[0] != as_[0]:
                            parts.append(f"wanted={_format_scalar_diff(bs[0], as_[0])}")
                        if bs[1] != as_[1]:
                            parts.append(f"priority={_format_scalar_diff(bs[1], as_[1])}")
                        if bs[2] != as_[2]:
                            parts.append(f"bytesCompleted={_format_scalar_diff(bs[2], as_[2])}")
                        print(f"[assert_preserved] {prefix}.slots.fileStats[{idx}]: {', '.join(parts)}", flush=True)
                    else:
                        print(f"[assert_preserved] {prefix}.slots.fileStats[{idx}]: changed", flush=True)
        return

    if isinstance(b_slots, (list, tuple)) and isinstance(a_slots, (list, tuple)):
        if len(b_slots) != len(a_slots):
            print(
                f"[assert_preserved] {prefix}.slots: len_before={len(b_slots)} len_after={len(a_slots)}",
                flush=True,
            )
            return
        for idx, (bs, as_) in enumerate(zip(b_slots, a_slots)):
            if bs == as_:
                continue
            if isinstance(bs, (list, tuple)) and isinstance(as_, (list, tuple)) and len(bs) == 5 and len(as_) == 5:
                parts = []
                if bs[0] != as_[0]:
                    parts.append(f"index={_format_scalar_diff(bs[0], as_[0])}")
                if bs[1] != as_[1]:
                    parts.append("name_changed=True")
                if bs[2] != as_[2]:
                    parts.append(f"size={_format_scalar_diff(bs[2], as_[2])}")
                if bs[3] != as_[3]:
                    parts.append(f"priority={_format_scalar_diff(bs[3], as_[3])}")
                if bs[4] != as_[4]:
                    parts.append(f"progress={_format_scalar_diff(bs[4], as_[4])}")
                print(f"[assert_preserved] {prefix}.slots[{idx}]: {', '.join(parts)}", flush=True)
            else:
                print(f"[assert_preserved] {prefix}.slots[{idx}]: changed", flush=True)
        return

    print(f"[assert_preserved] {prefix}.slots: type_changed", flush=True)


def _log_trackers_diff(prefix, b_trackers, a_trackers):
    if not isinstance(b_trackers, (list, tuple)) or not isinstance(a_trackers, (list, tuple)):
        print(f"[assert_preserved] {prefix}.trackers: type_changed", flush=True)
        return
    if len(b_trackers) != len(a_trackers):
        print(
            f"[assert_preserved] {prefix}.trackers: len_before={len(b_trackers)} len_after={len(a_trackers)}",
            flush=True,
        )
        return
    for idx, (bt, at) in enumerate(zip(b_trackers, a_trackers)):
        if bt == at:
            continue
        if isinstance(bt, (list, tuple)) and isinstance(at, (list, tuple)) and len(bt) == 2 and len(at) == 2:
            parts = []
            if _is_safe_scalar(bt[0]) and _is_safe_scalar(at[0]):
                if bt[0] != at[0]:
                    parts.append(f"tier={_format_scalar_diff(bt[0], at[0])}")
                if bt[1] != at[1]:
                    parts.append("announce_changed=True")
            else:
                if bt[0] != at[0]:
                    parts.append("url_changed=True")
                if bt[1] != at[1]:
                    if _is_safe_scalar(bt[1]) and _is_safe_scalar(at[1]):
                        parts.append(f"tier={_format_scalar_diff(bt[1], at[1])}")
                    else:
                        parts.append("tier_changed=True")
            print(f"[assert_preserved] {prefix}.trackers[{idx}]: {', '.join(parts)}", flush=True)
        else:
            print(f"[assert_preserved] {prefix}.trackers[{idx}]: changed", flush=True)


def _log_snapshot_diff(prefix, b_snap, a_snap):
    if not isinstance(b_snap, dict) or not isinstance(a_snap, dict):
        print(f"[assert_preserved] {prefix}: type_changed", flush=True)
        return
    for section in ("flags", "slots", "trackers"):
        if section not in b_snap or section not in a_snap:
            if section in b_snap or section in a_snap:
                print(
                    f"[assert_preserved] {prefix}.{section}: missing_section before={section in b_snap} after={section in a_snap}",
                    flush=True,
                )
            continue
        b_sec = b_snap[section]
        a_sec = a_snap[section]
        if b_sec == a_sec:
            continue
        if section == "flags":
            _log_flags_diff(prefix, b_sec, a_sec)
        elif section == "slots":
            _log_slots_diff(prefix, b_sec, a_sec)
        else:
            _log_trackers_diff(prefix, b_sec, a_sec)


def _log_owner_diff(b_owner, a_owner):
    if not isinstance(b_owner, dict) or not isinstance(a_owner, dict):
        print("[assert_preserved] owner: type_changed", flush=True)
        return
    if set(b_owner) != set(a_owner):
        print(
            f"[assert_preserved] owner: keys_changed len_before={len(b_owner)} len_after={len(a_owner)}",
            flush=True,
        )
    for key in sorted(set(b_owner) & set(a_owner)):
        if b_owner[key] != a_owner[key]:
            safe_key = key if key in _SAFE_OWNER_KEYS else "<key>"
            _log_snapshot_diff(f"owner[{safe_key}]", b_owner[key], a_owner[key])


def _assert_profile_and_hash_binding(before, after):
    """Assert matched hash/different profile binding when those fields are present."""
    b_owner = before["owner"]
    a_owner = after["owner"]
    b_mirror = before["mirror"]
    a_mirror = after["mirror"]
    b_pack_flags = b_owner.get("pack", {}).get("flags", {})
    a_pack_flags = a_owner.get("pack", {}).get("flags", {})
    b_mirror_flags = b_mirror.get("flags", {})
    a_mirror_flags = a_mirror.get("flags", {})
    if "hash" in b_pack_flags and "hash" in b_mirror_flags:
        assert b_pack_flags["hash"] == a_pack_flags.get("hash")
        assert b_mirror_flags["hash"] == a_mirror_flags.get("hash")
        assert b_pack_flags["hash"] == b_mirror_flags["hash"]
    if "save_path" in b_pack_flags and "save_path" in b_mirror_flags:
        assert b_pack_flags["save_path"] != b_mirror_flags["save_path"]
    if "downloadDir" in b_pack_flags and "downloadDir" in b_mirror_flags:
        assert b_pack_flags["downloadDir"] != b_mirror_flags["downloadDir"]


def assert_preserved(before, after):
    """Assert seeded inodes/hardlinks, slots, mirror, paused sibling, flags and trackers are preserved."""
    assert before["seed_inodes"] == after["seed_inodes"]
    if before["owner"] != after["owner"]:
        _log_owner_diff(before["owner"], after["owner"])
    assert before["owner"] == after["owner"]
    if before["mirror"] != after["mirror"]:
        _log_snapshot_diff("mirror", before["mirror"], after["mirror"])
    assert before["mirror"] == after["mirror"]
    assert before["paused_sibling"] == after["paused_sibling"] == "pending"
    _assert_profile_and_hash_binding(before, after)


class ContentionSession:
    """Runs concurrent authorized 200 and 206 E02 reads synchronized with E01 replacement."""

    def __init__(self, raw, admin, e2_file_id, expected_bytes, fault, port=8787):
        self.raw = raw
        self.admin = admin
        self.e2_file_id = e2_file_id
        self.expected_bytes = expected_bytes
        self.fault = fault
        self.port = port
        self.range_start = 123 if len(expected_bytes) > 778 else 0
        self.range_end = 778 if len(expected_bytes) > 778 else max(0, len(expected_bytes) // 2)

        self.reader_ready = threading.Event()
        self.in_replacement = threading.Event()
        self.overlap_read_done = threading.Event()
        self.replacement_finished = threading.Event()
        self.post_replacement_read_done = threading.Event()
        self.stop_reading = threading.Event()
        self._lock = threading.Lock()

        self.total_full_reads = 0
        self.total_range_reads = 0
        self.overlap_full_reads = 0
        self.overlap_range_reads = 0
        self.post_replacement_reads = 0
        self.errors = []
        self._thread = None

    def _record_error(self, tag, detail):
        with self._lock:
            self.errors.append((tag, detail))
        self.fault.set()
        self.reader_ready.set()
        self.overlap_read_done.set()
        self.post_replacement_read_done.set()

    def _perform_read_pair(self):
        url = f"/media/Videos/{self.e2_file_id}/stream"
        headers = {"Authorization": "Bearer " + self.admin}
        status, full, _ = self.raw(self.port, "GET", url, headers=headers)
        if status != 200:
            self._record_error("full_status", status)
            return False
        if full != self.expected_bytes:
            self._record_error("full_mismatch", len(full))
            return False

        range_hdr = f"bytes={self.range_start}-{self.range_end}"
        status, part, hdr = self.raw(
            self.port,
            "GET",
            url,
            headers={**headers, "Range": range_hdr},
        )
        if status != 206:
            self._record_error("range_status", status)
            return False
        expected_cr = f"bytes {self.range_start}-{self.range_end}/{len(self.expected_bytes)}"
        if hdr.get("content-range") != expected_cr:
            self._record_error("range_header", hdr.get("content-range"))
            return False
        if part != self.expected_bytes[self.range_start : self.range_end + 1]:
            self._record_error("range_mismatch", len(part))
            return False
        return True

    def _reader_loop(self):
        try:
            while not self.stop_reading.is_set() and not self.fault.is_set():
                if not self._perform_read_pair():
                    break
                self.reader_ready.set()
                with self._lock:
                    self.total_full_reads += 1
                    self.total_range_reads += 1
                    if self.in_replacement.is_set() and not self.replacement_finished.is_set():
                        self.overlap_full_reads += 1
                        self.overlap_range_reads += 1
                        self.overlap_read_done.set()
                    if self.replacement_finished.is_set():
                        self.post_replacement_reads += 1
                        self.post_replacement_read_done.set()
        except Exception as err:
            self._record_error("exc", type(err).__name__)

    def start(self):
        url = f"/media/Videos/{self.e2_file_id}/stream"
        unauth_status = self.raw(self.port, "GET", url)[0]
        assert unauth_status == 401
        self._thread = threading.Thread(target=self._reader_loop, daemon=True)
        self._thread.start()
        assert self.reader_ready.wait(timeout=15)
        assert not self.errors and not self.fault.is_set()

    def on_better_download(self):
        self.in_replacement.set()
        assert self.overlap_read_done.wait(timeout=15)
        assert not self.errors and not self.fault.is_set()

    def finish(self):
        self.replacement_finished.set()
        assert self.post_replacement_read_done.wait(timeout=15)
        self.stop_reading.set()
        if self._thread is not None:
            self._thread.join(timeout=15)
            assert not self._thread.is_alive()
        assert not self.errors and not self.fault.is_set()
        assert self.total_full_reads >= 2 and self.total_range_reads >= 2
        assert self.overlap_full_reads >= 1 and self.overlap_range_reads >= 1
        assert self.post_replacement_reads >= 1
        return {
            "total_full": self.total_full_reads,
            "total_range": self.total_range_reads,
            "overlap_full": self.overlap_full_reads,
            "overlap_range": self.overlap_range_reads,
            "post_replacement": self.post_replacement_reads,
        }


class _ContentionRegressionTests(unittest.TestCase):
    """Focused regressions for synchronized E02 contention reads and preservation checks."""

    @staticmethod
    def _raw(port, method, path, body=None, headers=None):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        try:
            conn.request(method, path, body, headers or {})
            reply = conn.getresponse()
            return reply.status, reply.read(), {k.lower(): v for k, v in reply.getheaders()}
        finally:
            conn.close()

    def test_synchronized_overlap_reads(self):
        payload = b"E02-PAYLOAD-" * 200
        token = "unit-test-token"
        fault = threading.Event()
        session_holder = {}

        class MockStreamHandler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                if self.path == "/get/better":
                    session_holder["session"].on_better_download()
                    self.send_response(200)
                    self.send_header("Content-Length", "2")
                    self.end_headers()
                    self.wfile.write(b"ok")
                    return
                if self.headers.get("Authorization") != "Bearer " + token:
                    self.send_response(401)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                range_hdr = self.headers.get("Range")
                if range_hdr == "bytes=123-778":
                    chunk = payload[123:779]
                    self.send_response(206)
                    self.send_header("Content-Range", f"bytes 123-778/{len(payload)}")
                    self.send_header("Content-Length", str(len(chunk)))
                    self.end_headers()
                    self.wfile.write(chunk)
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

        server = ThreadingHTTPServer(("127.0.0.1", 0), MockStreamHandler)
        port = server.server_address[1]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            session = ContentionSession(self._raw, token, "e2-id", payload, fault, port=port)
            session_holder["session"] = session
            session.start()
            status, body, _ = self._raw(port, "GET", "/get/better")
            self.assertEqual(status, 200)
            self.assertEqual(body, b"ok")
            stats = session.finish()
            self.assertGreaterEqual(stats["overlap_full"], 1)
            self.assertGreaterEqual(stats["overlap_range"], 1)
            self.assertGreaterEqual(stats["post_replacement"], 1)
            self.assertFalse(fault.is_set())
        finally:
            server.shutdown()
            server.server_close()

    def test_assert_preserved_detects_mutations(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src.mkv"
            dst = root / "dst.mkv"
            src.write_bytes(b"sample")
            os.link(src, dst)
            ev = (1, 2, 1000, 1000, 0o600, 2, 12345, hashlib.sha256(b"sample").digest())
            baseline = {
                "seed_inodes": {"e2_source": ev},
                "owner": {"pack": {"flags": {"tags": ["monarr-1"]}, "slots": [(0, "e1.mkv", 6, 1, 1)], "trackers": ()}},
                "mirror": {"flags": {"tags": []}, "slots": [(0, "e1.mkv", 6, 1, 1)], "trackers": ()},
                "paused_sibling": "pending",
            }
            assert_preserved(baseline, dict(baseline))

            mutated_inode = dict(baseline, seed_inodes={"e2_source": (1, 999, 1000, 1000, 0o600, 2, 12345, ev[7])})
            with self.assertRaises(AssertionError):
                assert_preserved(baseline, mutated_inode)

            mutated_mirror = dict(baseline, mirror={"flags": {"tags": ["unexpected"]}, "slots": [(0, "e1.mkv", 6, 1, 1)], "trackers": ()})
            with self.assertRaises(AssertionError):
                assert_preserved(baseline, mutated_mirror)

            mutated_sibling = dict(baseline, paused_sibling="approved")
            with self.assertRaises(AssertionError):
                assert_preserved(baseline, mutated_sibling)

    def test_assert_preserved_diagnostic_is_failure_only_and_sanitized(self):
        ev = (1, 2, 1000, 1000, 0o600, 2, 12345, b"digest")
        baseline = {
            "seed_inodes": {"e2_source": ev},
            "owner": {
                "pack": {
                    "flags": {
                        "id": 99999,
                        "hashString": "deadbeef1234",
                        "labels": ["secret-label-a", "secret-label-b"],
                        "downloadedEver": 0,
                    },
                    "slots": {
                        "files": [("Secret.Episode.S01E01.mkv", 1024, 0)],
                        "fileStats": [(True, 0, 0)],
                    },
                    "trackers": [(0, "https://tracker.invalid/announce?passkey=SECRET_TOKEN")],
                }
            },
            "mirror": {
                "flags": {"id": 88888, "hashString": "cafebabe5678", "labels": []},
                "slots": {"files": [("Mirror.S01E01.mkv", 1024, 0)], "fileStats": [(True, 0, 0)]},
                "trackers": [],
            },
            "paused_sibling": "pending",
        }

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            assert_preserved(baseline, dict(baseline))
        self.assertEqual(buf.getvalue(), "")

        order_only = {
            **baseline,
            "owner": {
                "pack": {
                    **baseline["owner"]["pack"],
                    "flags": {
                        **baseline["owner"]["pack"]["flags"],
                        "labels": ["secret-label-b", "secret-label-a"],
                    },
                }
            },
        }
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), self.assertRaises(AssertionError):
            assert_preserved(baseline, order_only)
        out = buf.getvalue()
        self.assertIn("owner[pack].flags.labels: order_only len=2", out)
        self.assertNotIn("secret-label", out)

        multi_diff = {
            **baseline,
            "owner": {
                "pack": {
                    "flags": {
                        "id": 77777,
                        "hashString": "feedface9999",
                        "labels": ["secret-label-a"],
                        "downloadedEver": 128,
                    },
                    "slots": {
                        "files": [("Other.Secret.S01E01.mkv", 1024, 128)],
                        "fileStats": [(False, 1, 128)],
                    },
                    "trackers": [(0, "https://tracker.invalid/announce?passkey=OTHER_TOKEN")],
                }
            },
        }
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), self.assertRaises(AssertionError):
            assert_preserved(baseline, multi_diff)
        out = buf.getvalue()
        self.assertIn("owner[pack].flags.id: changed", out)
        self.assertIn("owner[pack].flags.hashString: changed", out)
        self.assertIn("owner[pack].flags.labels: set_changed len_before=2 len_after=1", out)
        self.assertIn("owner[pack].flags.downloadedEver: before=0 after=128", out)
        self.assertIn("owner[pack].slots.files[0]: name_changed=True, bytesCompleted=before=0 after=128", out)
        self.assertIn(
            "owner[pack].slots.fileStats[0]: wanted=before=True after=False, priority=before=0 after=1, bytesCompleted=before=0 after=128",
            out,
        )
        self.assertIn("owner[pack].trackers[0]: announce_changed=True", out)
        for secret in ("99999", "77777", "deadbeef1234", "feedface9999", "secret-label", "Secret.Episode", "Other.Secret", "SECRET_TOKEN", "OTHER_TOKEN"):
            self.assertNotIn(secret, out)

    def test_assert_preserved_requires_stable_numeric_id_and_profile_binding(self):
        ev = (1, 2, 1000, 1000, 0o600, 2, 12345, b"digest")
        tx_baseline = {
            "seed_inodes": {"e2_source": ev},
            "owner": {
                "pack": {
                    "flags": {"id": 1, "hashString": "a" * 40, "downloadDir": "/jobs/source", "labels": []},
                    "slots": {"files": [("e1.mkv", 10, 10)], "fileStats": [(True, 0, 10)]},
                    "trackers": [],
                },
                "uhd": {
                    "flags": {"id": 3, "hashString": "b" * 40, "downloadDir": "/jobs/source", "labels": []},
                    "slots": {"files": [("uhd.mkv", 20, 20)], "fileStats": [(True, 0, 20)]},
                    "trackers": [],
                },
            },
            "mirror": {
                "flags": {"id": 1, "hashString": "c" * 40, "downloadDir": "/jobs/mirror", "labels": []},
                "slots": {"files": [("e1.mkv", 10, 10)], "fileStats": [(True, 0, 10)]},
                "trackers": [],
            },
            "paused_sibling": "pending",
        }
        assert_preserved(tx_baseline, dict(tx_baseline))

        id_changed = {
            **tx_baseline,
            "owner": {
                **tx_baseline["owner"],
                "pack": {
                    **tx_baseline["owner"]["pack"],
                    "flags": {**tx_baseline["owner"]["pack"]["flags"], "id": 4},
                },
                "uhd": {
                    **tx_baseline["owner"]["uhd"],
                    "flags": {**tx_baseline["owner"]["uhd"]["flags"], "id": 2},
                },
            },
        }
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf), self.assertRaises(AssertionError):
            assert_preserved(tx_baseline, id_changed)
        out = buf.getvalue()
        self.assertIn("owner[pack].flags.id: changed", out)
        self.assertIn("owner[uhd].flags.id: changed", out)

        qb_baseline = {
            "seed_inodes": {"e2_source": ev},
            "owner": {
                "pack": {
                    "flags": {"hash": "d" * 40, "save_path": "/jobs/source", "tags": []},
                    "slots": [(0, "e1.mkv", 10, 1, 1)],
                    "trackers": (),
                },
            },
            "mirror": {
                "flags": {"hash": "d" * 40, "save_path": "/jobs/mirror", "tags": []},
                "slots": [(0, "e1.mkv", 10, 1, 1)],
                "trackers": (),
            },
            "paused_sibling": "pending",
        }
        assert_preserved(qb_baseline, dict(qb_baseline))

        same_profile = {
            **qb_baseline,
            "mirror": {
                **qb_baseline["mirror"],
                "flags": {**qb_baseline["mirror"]["flags"], "save_path": "/jobs/source"},
            },
        }
        with self.assertRaises(AssertionError):
            assert_preserved(qb_baseline, same_profile)


if __name__ == "__main__":
    unittest.main()
