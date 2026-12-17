"""Real isolated Transmission 4.0.6 profiles for verify_first_library.py."""

import base64
import json
import os
import threading
from pathlib import Path


def _bdecode(data, idx=0):
    token = data[idx:idx + 1]
    if token == b"i":
        end = data.index(b"e", idx + 1)
        return int(data[idx + 1:end]), end + 1
    if token == b"l":
        items = []
        idx += 1
        while data[idx:idx + 1] != b"e":
            item, idx = _bdecode(data, idx)
            items.append(item)
        return items, idx + 1
    if token == b"d":
        mapping = {}
        idx += 1
        while data[idx:idx + 1] != b"e":
            key, idx = _bdecode(data, idx)
            val, idx = _bdecode(data, idx)
            mapping[key] = val
        return mapping, idx + 1
    colon = data.index(b":", idx)
    size = int(data[idx:colon])
    start = colon + 1
    return data[start:start + size], start + size


class Transmission:
    header = "x-transmission-session-id"

    def __init__(self, raw, start, stop, wait, owner, mirror, docs, control):
        self.raw, self.start, self.stop, self.wait = raw, start, stop, wait
        self.owner, self.mirror, self.docs, self.control = owner, mirror, docs, control
        self.clients = {}
        self.headers = {}
        self.sessions = {}
        self.renewed = threading.Event()
        self.rotating = threading.Event()
        self.outage = threading.Event()
        self.offline = False

    def config(self):
        return """
[clients]
default_backend="transmission"
sync_interval_secs=2
auto_reannounce_unregistered=false
[[clients.transmission_instances]]
id="origin"
url="http://127.0.0.1:19099/origin/transmission/rpc"
read_only=false
[[clients.transmission_instances]]
id="mirror"
url="http://127.0.0.1:19099/mirror/transmission/rpc"
read_only=true
"""

    def client(self, port, root):
        profile = Path("/config", str(port))
        if port not in self.clients:
            profile.mkdir()
            addr = "127.0.0.1"
            (profile / "settings.json").write_text(json.dumps({
                "rpc-enabled": True, "rpc-bind-address": addr, "rpc-port": port,
                "rpc-whitelist": addr, "rpc-whitelist-enabled": True,
                "rpc-authentication-required": False, "peer-port": port + 1000,
                "bind-address-ipv4": addr, "dht-enabled": False, "pex-enabled": False,
                "lpd-enabled": False, "port-forwarding-enabled": False,
                "download-dir": "/jobs/" + root, "start-added-torrents": True,
                "watch-dir-enabled": False, "incomplete-dir-enabled": False,
                "default-trackers": "",
            }))
        else:
            assert self.clients[port].poll() is not None
        env = dict(os.environ, LD_LIBRARY_PATH="", HOME=str(profile))
        self.clients[port] = self.start("/work/transmission-daemon", "-f", "-g", str(profile), env=env)
        self.headers[port] = {"Content-Type": "application/json"}
        version = self.wait(lambda: self.rpc(port, "session-get")["version"])
        assert version.startswith("4.0.6")

    def rpc(self, port, method, **params):
        assert self.clients[port].poll() is None
        headers = self.headers[port]
        for _ in range(2):
            status, data, reply = self.raw(port, "POST", "/transmission/rpc",
                                           json.dumps(dict(method=method, arguments=params)), headers)
            if status == 409:
                headers[self.header] = reply[self.header]
                continue
            assert status == 200
            message = json.loads(data)
            assert message["result"] == "success"
            return message["arguments"]
        raise AssertionError()

    def rows(self, port):
        fields = ["hashString", "id", "labels", "status", "downloadDir", "downloadedEver",
                  "uploadedEver", "percentDone", "error", "files", "fileStats", "haveUnchecked",
                  "haveValid", "leftUntilDone", "totalSize", "sizeWhenDone", "trackerStats"]
        return self.rpc(port, "torrent-get", fields=fields)["torrents"]

    def _expected_trackers(self, doc):
        meta, end = _bdecode(doc)
        assert end == len(doc) and isinstance(meta, dict)
        expected = []
        if b"announce-list" in meta:
            for tier_idx, tier in enumerate(meta[b"announce-list"]):
                for url in tier:
                    expected.append((tier_idx, url.decode("utf-8", "replace")))
        elif b"announce" in meta:
            expected.append((0, meta[b"announce"].decode("utf-8", "replace")))
        return expected

    def _check_row_counters(self, row, expected_size):
        assert not row["error"] and not row["haveUnchecked"]
        assert row["percentDone"] == 1
        assert row["downloadedEver"] == 0 and row["uploadedEver"] == 0
        assert row["leftUntilDone"] == 0
        assert row["haveValid"] == row["totalSize"] == row["sizeWhenDone"] == expected_size

    def _check_tracker_stats(self, row, doc):
        stats = row["trackerStats"]
        assert isinstance(stats, list)
        expected = self._expected_trackers(doc)
        assert len(stats) == len(expected)
        if not expected:
            assert stats == []
            return
        observed = []
        for entry in stats:
            assert isinstance(entry, dict)
            assert isinstance(entry.get("announce"), str) and entry["announce"]
            assert isinstance(entry.get("tier"), int)
            assert isinstance(entry.get("id"), int)
            assert isinstance(entry.get("host"), str)
            observed.append((entry["tier"], entry["announce"]))
        assert sorted(observed) == sorted(expected)

    def _snapshot(self, port):
        snap = {}
        for row in self.rows(port):
            assert isinstance(row["id"], int) and row["id"] > 0
            snap[row["hashString"]] = (
                row["downloadDir"],
                row["downloadedEver"],
                row["uploadedEver"],
                row["haveValid"],
                row["haveUnchecked"],
                row["leftUntilDone"],
                row["totalSize"],
                row["sizeWhenDone"],
                row["percentDone"],
                [(f["name"], f["length"], f["bytesCompleted"]) for f in row["files"]],
                [(s["wanted"], s["priority"], s["bytesCompleted"]) for s in row["fileStats"]],
                [(t.get("tier"), t.get("announce")) for t in row["trackerStats"]],
            )
        return snap

    def relay(self, handler, path, body, accepted):
        port = {"/origin/transmission/rpc": self.owner, "/mirror/transmission/rpc": self.mirror}[path]
        assert handler.command == "POST"
        msg = json.loads(body)
        method, params = msg["method"], msg["arguments"]
        assert method in ("torrent-get", "session-get", "session-stats") or (
            port == self.owner and method == "torrent-add")
        if "ids" in params:
            assert all(isinstance(h, str) and len(h) == 40 for h in params["ids"])
        if port == self.mirror and self.offline:
            self.outage.set()
            return handler.respond(503, b"", "text/plain")
        token = handler.headers.get(self.header, "")
        headers = {"Content-Type": "application/json"}
        if token:
            headers[self.header] = token
        try:
            status, data, hdr = self.raw(port, "POST", "/transmission/rpc", body, headers)
        except ConnectionError:
            if port == self.owner and self.rotating.is_set() and method != "torrent-add":
                return handler.respond(503, b"", "text/plain")
            raise
        if status == 409:
            if port == self.owner and token and token != hdr[self.header]:
                self.renewed.set()
            return handler.respond(409, data, "text/plain", [(self.header, hdr[self.header])])
        assert status == 200
        self.sessions[port] = token
        if method == "torrent-add":
            torrent = base64.b64decode(params["metainfo"], validate=True)
            key, = [k for k, (doc, _) in self.docs.items() if doc == torrent]
            result = json.loads(data)
            assert result["result"] == "success"
            added = result["arguments"]["torrent-added"]
            assert added["hashString"] == self.docs[key][1]
            if accepted(key):
                return
        handler.respond(200, data, "application/json")

    def pause(self):
        doc, digest = self.control
        result = self.rpc(self.mirror, "torrent-add", metainfo=base64.b64encode(doc).decode(), paused=True)
        assert result["torrent-added"]["hashString"] == digest
        self.wait(self.stopped)
        original, = self.rows(self.owner)
        sibling, = self.rows(self.mirror)
        assert original["id"] == sibling["id"] and original["hashString"] != sibling["hashString"]
        print("PASS same numeric ID, different hashes on independent Transmission profiles")

    def stopped(self):
        row, = self.rows(self.mirror)
        assert row["hashString"] == self.control[1] and not row["labels"]
        self._check_tracker_stats(row, self.control[0])
        return row["status"] == 0 and row["percentDone"] == 1 and not row["haveUnchecked"]

    def disconnect(self):
        if self.mirror in self.clients and self.clients[self.mirror].poll() is None:
            self._mirror_snapshot = self._snapshot(self.mirror)
        self.offline = True
        self.stop(self.clients[self.mirror])

    def reconnect(self):
        self.client(self.mirror, "mirror")
        self.wait(self.stopped)
        if hasattr(self, "_mirror_snapshot"):
            assert self._snapshot(self.mirror) == self._mirror_snapshot
            row, = self.rows(self.mirror)
            self._check_row_counters(row, sum(f["length"] for f in row["files"]))
            self._check_tracker_stats(row, self.control[0])
        self.offline = False

    def rotate(self, inspect):
        # Reopen the same daemon profile while Monarr retains the old session.
        self.sessions.clear()
        inspect()
        self.wait(lambda: self.sessions.get(self.owner))
        before = self._snapshot(self.owner)
        old = self.headers[self.owner][self.header]
        self.rotating.set()
        try:
            self.stop(self.clients[self.owner])
            self.client(self.owner, "source")
        finally:
            self.rotating.clear()
        assert self.headers[self.owner][self.header] != old
        self.wait(lambda: len(self._snapshot(self.owner)) == len(before) and all(
            r["percentDone"] == 1 and not r["haveUnchecked"] for r in self.rows(self.owner)))
        assert self._snapshot(self.owner) == before
        inspect()
        self.wait(self.renewed.is_set)
        self.wait(lambda: self.sessions.get(self.owner) == self.headers[self.owner][self.header])
        print("PASS Transmission session rotated, renewed on challenge")

    def slots(self, port, key, names, samples):
        doc, digest = self.control if port == self.mirror else self.docs[key]
        row, = [r for r in self.rows(port) if r["hashString"] == digest]
        assert not row["error"] and not row["haveUnchecked"]
        expected_dir = "/jobs/mirror" if port == self.mirror else "/jobs/source"
        assert row["downloadDir"] == expected_dir
        if port == self.mirror:
            assert row["hashString"] != self.docs["pack"][1]
            assert row["status"] == 0 and not row["labels"]
            if self.owner in self.clients and self.clients[self.owner].poll() is None:
                assert any(r["id"] == row["id"] and r["hashString"] != row["hashString"]
                           for r in self.rows(self.owner))
        else:
            assert row["status"] == 6
            if key == "pack":
                assert row["hashString"] != self.control[1]
        selected = ("e1", "e2") if key == "pack" else (key,)
        assert len(row["files"]) == len(row["fileStats"]) == len(selected)
        total = 0
        for file, stats, k in zip(row["files"], row["fileStats"], selected):
            assert stats["wanted"] is True
            assert isinstance(stats["priority"], int) and stats["priority"] == 0
            assert Path(file["name"]).name == names[k]
            size = len(samples[k])
            assert stats["bytesCompleted"] == file["length"] == file["bytesCompleted"] == size
            total += size
        self._check_row_counters(row, total)
        self._check_tracker_stats(row, doc)

    def labels(self):
        assert self.renewed.is_set() and self.outage.is_set()
        labels = {}
        owner_rows = self.rows(self.owner)
        doc_by_hash = {digest: doc for doc, digest in self.docs.values()}
        total_uploaded = 0
        total_downloaded = 0
        total_valid = 0
        total_size = 0
        for row in owner_rows:
            assert row["percentDone"] == 1 and row["downloadDir"] == "/jobs/source"
            assert row["status"] == 6 and row["downloadedEver"] == row["uploadedEver"] == 0
            self._check_row_counters(row, sum(f["length"] for f in row["files"]))
            self._check_tracker_stats(row, doc_by_hash[row["hashString"]])
            total_uploaded += row["uploadedEver"]
            total_downloaded += row["downloadedEver"]
            total_valid += row["haveValid"]
            total_size += row["totalSize"]
            labels[row["hashString"]] = row["labels"]
        assert total_uploaded == 0 and total_downloaded == 0
        assert total_valid == total_size and total_valid > 0
        return labels
