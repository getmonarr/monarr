"""Real isolated NZBGet 26.3 profile for verify_first_library.py."""

import base64
import json
import re
import secrets
import socket
import threading
from pathlib import Path

EXPECTED = [("pack", "tv"), ("hd", "movies"), ("uhd", "movies"), ("better", "tv")]
READ_ONLY = ("version", "listgroups", "listfiles", "history", "status")


class Queue:
    def __init__(self, raw, start, wait, docs, accepted):
        self.raw, self._start, self.wait = raw, start, wait
        self.docs, self.accepted = docs, accepted
        self.password = secrets.token_hex(24)
        self.auth = "Basic " + base64.b64encode(f"monarr:{self.password}".encode()).decode()
        self.port = self.proc = self.hold_id = None
        self.lock = threading.Lock()
        self.seen, self.ids = [], {}

    def _free_port(self):
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            return s.getsockname()[1]

    def rpc(self, method, params=()):
        assert self.proc is not None and self.proc.poll() is None
        body = json.dumps({"method": method, "params": list(params), "id": 1})
        status, data, _ = self.raw(
            self.port, "POST", "/jsonrpc", body,
            {"Authorization": self.auth, "Content-Type": "application/json"},
        )
        assert status == 200
        reply = json.loads(data)
        assert reply.get("error") is None
        return reply["result"]

    def start(self, news_port):
        self.port = self._free_port()
        cfg_dir = Path("/work/config/nzbget")
        cfg_dir.mkdir(parents=True, exist_ok=True)
        conf = cfg_dir / "nzbget.conf"
        conf.write_text(f"""MainDir={cfg_dir}
DestDir=/jobs/source
InterDir=
DiskSpace=64
ControlIP=127.0.0.1
ControlPort={self.port}
ControlUsername=monarr
ControlPassword={self.password}
WriteLog=none
OutputMode=loggable
ParCheck=manual
DirectUnpack=no
Unpack=no
UnpackCleanupDisk=no
Server1.Host=127.0.0.1
Server1.Port={news_port}
Server1.Connections=1
Category1.Name=tv
Category1.DestDir=/jobs/source
Category2.Name=movies
Category2.DestDir=/jobs/source
""")
        env = {"HOME": str(cfg_dir), "LD_LIBRARY_PATH": ""}
        self.proc = self._start("/work/nzbget", "-c", str(conf), "-s", env=env)
        assert self.wait(lambda: self.rpc("version") == "26.3")
        assert self.rpc("history", [False]) == []
        assert self.rpc("listgroups", [0]) == []
        hold_id = self.rpc("append", [
            "hold.nzb",
            base64.b64encode(self.docs["hold"][0]).decode(),
            "tv",
            0,
            False,
            True,
            "",
            0,
            "SCORE",
            False,
            [],
        ])
        assert isinstance(hold_id, int) and hold_id > 0
        self.hold_id = hold_id
        assert self.wait(self.stopped)

    def stopped(self) -> bool:
        if self.hold_id is None:
            return False
        assert all(row["NZBID"] != self.hold_id for row in self.rpc("history", [False]))
        matches = [row for row in self.rpc("listgroups", [0]) if row["NZBID"] == self.hold_id]
        if not matches:
            return False
        row, = matches
        assert row["NZBName"] == "hold" and row["NZBFilename"] == "hold.nzb"
        assert row["Category"] == "tv"
        return (
            row["Status"] == "PAUSED"
            and row["RemainingSizeHi"] == row["FileSizeHi"]
            and row["RemainingSizeLo"] == row["FileSizeLo"]
        )

    def config(self):
        return f"""[clients]
default_backend="usenet"
sync_interval_secs=2
[usenet]
default_instance="origin"
[[usenet.queues]]
id="origin"
enabled=true
driver="nzbget"
url="http://127.0.0.1:19099"
username="monarr"
password="{self.password}"
categories=["tv","movies"]
local_root="/jobs/source"
remote_root="/jobs/source"
read_only=false
verified_handoff=false
poll_interval_secs=2
"""

    def relay(self, handler, path, body):
        assert handler.command == "POST" and path == "/jsonrpc"
        assert handler.headers.get("Authorization") == self.auth
        msg = json.loads(body)
        method, params = msg["method"], msg["params"]
        hdrs = {"Authorization": self.auth, "Content-Type": "application/json"}
        if method == "append":
            assert isinstance(params, list) and len(params) == 11
            raw_nzb = base64.b64decode(params[1], validate=True)
            key, = [k for k, (doc, _) in self.docs.items() if doc == raw_nzb]
            marker = params[6]
            assert params[5] is False and isinstance(marker, str)
            assert re.fullmatch(r"monarr_[0-9a-f]{32}", marker)
            assert params[0] == marker + ".nzb"
            with self.lock:
                assert len(self.seen) < len(EXPECTED)
                assert (key, params[2]) == EXPECTED[len(self.seen)]
                assert key not in self.seen
                status, data, _ = self.raw(self.port, "POST", "/jsonrpc", body, hdrs)
                assert status == 200
                res = json.loads(data)
                nzb_id = res["result"]
                assert res.get("error") is None and isinstance(nzb_id, int) and nzb_id > 0
                self.seen.append(key)
                self.ids[key] = (nzb_id, marker)
            if self.accepted(key):
                assert key == "pack"
                return
            return handler.respond(status, data, "application/json")
        assert method in READ_ONLY
        status, data, _ = self.raw(self.port, "POST", "/jsonrpc", body, hdrs)
        assert status == 200
        handler.respond(status, data, "application/json")

    def verify(self):
        assert self.seen == [k for k, _ in EXPECTED]
        groups = self.rpc("listgroups", [0])
        assert len(groups) == 1 and groups[0]["NZBID"] == self.hold_id
        assert self.stopped()
        rows = self.rpc("history", [False])
        assert len(rows) == len(EXPECTED)
        by_id = {row["NZBID"]: row for row in rows}
        assert len(by_id) == len(EXPECTED)
        for key, cat in EXPECTED:
            nzb_id, marker = self.ids[key]
            row = by_id[nzb_id]
            assert row["ID"] == nzb_id and row["NZBName"] == marker
            assert row["NZBFilename"] == marker + ".nzb" and row["DupeKey"] == marker
            assert row["Category"] == cat and row["Kind"] == "NZB"
            assert row["Deleted"] is False and row["DeleteStatus"] == "NONE"
            assert row["MarkStatus"] == "NONE" and row["HistoryTime"] > 0
            assert row["Status"] in ("SUCCESS/ALL", "SUCCESS/PAR", "SUCCESS/HEALTH")
            assert row["FailedArticles"] == 0 and row["RemainingFileCount"] == 0
            assert row["TotalArticles"] > 0 and row["SuccessArticles"] == row["TotalArticles"]
            for field in ("ParStatus", "UnpackStatus", "MoveStatus", "ScriptStatus"):
                assert row[field] in ("NONE", "SUCCESS", "SKIPPED")
            dest = Path(row.get("FinalDir") or row["DestDir"])
            assert dest.is_relative_to("/jobs/source") and dest.name == marker and dest.is_dir()
