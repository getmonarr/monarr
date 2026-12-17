"""Real isolated SABnzbd 5.1.3 profile for verify_first_library.py."""

import json
import os
import re
import secrets
import socket
import sys
import threading
from email import policy
from email.parser import BytesParser
from pathlib import Path
from urllib.parse import parse_qs, urlencode


class Queue:
    ORDER = (("pack", b"tv"), ("hd", b"movies"), ("uhd", b"movies"), ("better", b"tv"))
    PERMITTED = {
        "version": set(),
        "queue": {"start", "limit", "nzo_ids"},
        "history": {"start", "limit", "nzo_ids"},
        "get_files": {"value"},
    }

    def __init__(self, raw, start, wait, docs, accepted):
        self.raw, self._start, self.wait = raw, start, wait
        self.docs, self.accepted = docs, accepted
        self.key = secrets.token_hex(24)
        self.port = 0
        self.proc = None
        self.hold_id = None
        self.adds = []
        self._lock = threading.Lock()
        self._hd_stage = "idle"
        self._hd_dir_obs = 0
        self._hd_file = None
        self._hd_dir = None
        self._hd_unrelated = None

    def start(self, news_port):
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        root = Path("/work/config")
        for name in ("incomplete", "admin", "logs", "tmp"):
            (root / name).mkdir(parents=True, exist_ok=True)
        Path("/jobs/source").mkdir(parents=True, exist_ok=True)
        ini = root / "sabnzbd.ini"
        ini.write_text(
            f"[misc]\nhost = 127.0.0.1\nport = {self.port}\nurl_base = \"\"\n"
            f"api_key = {self.key}\nnzb_key = {secrets.token_hex(16)}\n"
            f"auto_browser = 0\ncheck_new_rel = 0\nenable_https = 0\nipv6_hosting = 0\n"
            f"inet_exposure = 0\ndownload_dir = {root}/incomplete\ncomplete_dir = /jobs/source\n"
            f"admin_dir = {root}/admin\nlog_dir = {root}/logs\ndownload_free = 0\n"
            "enable_tv_sorting = 0\nenable_movie_sorting = 0\nenable_date_sorting = 0\n"
            "folder_rename = 1\nflat_unpack = 0\ndirect_unpack = 0\nenable_unrar = 0\n"
            "enable_unzip = 0\nenable_7zip = 0\nenable_all_par = 0\npar_option = \"\"\n"
            "pre_check = 0\nignore_samples = 0\nsanitize_safe = 0\nreplace_dots = 0\n"
            "replace_spaces = 0\ndeobfuscate_final_filenames = 0\nlanguage = en\n"
            "[servers]\n[[loopback]]\nname = loopback\nhost = 127.0.0.1\n"
            f"port = {news_port}\nconnections = 1\nenable = 1\nssl = 0\npriority = 0\n"
            "[categories]\n[[tv]]\nname = tv\ndir = tv\npp = 0\n"
            "[[movies]]\nname = movies\ndir = movies\npp = 0\n"
        )
        env = {k: os.environ[k] for k in ("PYTHONPATH", "PYTHONHOME", "LD_LIBRARY_PATH") if k in os.environ}
        path = os.environ.get("PATH", "")
        env.update(HOME=str(root), TMPDIR=str(root / "tmp"),
                   PATH=f"/work/refbin:{path}" if path else "/work/refbin", LANG="C.UTF-8")
        self.proc = self._start(
            sys.executable, "-Bu", "/work/app/sabnzbd/SABnzbd.py",
            "--new", "-f", str(ini), "-s", f"127.0.0.1:{self.port}",
            "-b", "0", "--disable-file-log", "--console", env=env,
        )
        self.wait(lambda: self.api("version")["version"] == "5.1.3")
        assert not self.api("queue")["queue"]["slots"]
        assert not self.api("history")["history"]["slots"]
        boundary = secrets.token_hex(16)
        body = b""
        for k, v in dict(mode="addfile", output="json", apikey=self.key, cat="tv", priority="-2").items():
            body += f'--{boundary}\r\nContent-Disposition: form-data; name="{k}"\r\n\r\n{v}\r\n'.encode()
        body += (
            f'--{boundary}\r\nContent-Disposition: form-data; name="name"; filename="hold.nzb"\r\n'
            f'Content-Type: application/x-nzb\r\n\r\n'
        ).encode() + self.docs["hold"][0] + f"\r\n--{boundary}--\r\n".encode()
        status, data, _ = self.raw(
            self.port, "POST", "/api", body,
            {"Content-Type": f"multipart/form-data; boundary={boundary}"},
        )
        reply = json.loads(data)
        assert status == 200 and reply.get("status") is True
        nzo_ids = reply.get("nzo_ids", [])
        assert len(nzo_ids) == 1 and isinstance(nzo_ids[0], str) and nzo_ids[0]
        self.hold_id = nzo_ids[0]
        self.wait(self.stopped)

    def stopped(self) -> bool:
        assert self.hold_id
        queue = self.api("queue")["queue"]
        rows = [row for row in queue["slots"] if row["nzo_id"] == self.hold_id]
        if not rows:
            return False
        row, = rows
        assert not queue["paused"]
        assert row["status"] == "Paused" and row["cat"] == "tv"
        assert float(row["percentage"]) == 0 and row["mbleft"] == row["mb"]
        assert self.hold_id not in {
            item["nzo_id"] for item in self.api("history")["history"]["slots"]
        }
        return True

    def api(self, mode, **params):
        assert self.proc is not None and self.proc.poll() is None
        data = urlencode(dict(mode=mode, output="json", apikey=self.key, **params))
        status, body, _ = self.raw(
            self.port, "POST", "/api", data,
            {"Content-Type": "application/x-www-form-urlencoded"},
        )
        assert status == 200
        return json.loads(body)

    def config(self):
        return f"""[clients]
default_backend="usenet"
sync_interval_secs=2
[usenet]
default_instance="origin"
[[usenet.queues]]
id="origin"
enabled=true
driver="sabnzbd"
url="http://127.0.0.1:19099"
api_key="{self.key}"
categories=["tv","movies"]
local_root="/jobs/source"
remote_root="/jobs/source"
read_only=false
verified_handoff=false
poll_interval_secs=2
"""

    def relay(self, handler, path, body):
        assert handler.command == "POST" and path == "/api"
        assert 0 < len(body) < 1024**2
        typ = handler.headers.get("Content-Type", "")
        if typ.startswith("multipart/form-data;"):
            parts = BytesParser(policy=policy.default).parsebytes(
                b"Content-Type: " + typ.encode() + b"\r\nMIME-Version: 1.0\r\n\r\n" + body
            )
            fields = {}
            for part in parts.iter_parts():
                k = part.get_param("name", header="content-disposition")
                assert k and k not in fields
                fields[k] = part.get_payload(decode=True)
            marker = fields.pop("nzbname", b"").decode()
            assert re.fullmatch(r"monarr_[a-f0-9]{32}", marker)
            key, = [k for k, (doc, _) in self.docs.items() if doc == fields.get("name")]
            idx = len(self.adds)
            assert key != "hold" and idx < len(self.ORDER)
            expected_key, expected_cat = self.ORDER[idx]
            assert key == expected_key
            assert fields == {
                "name": self.docs[key][0], "mode": b"addfile", "output": b"json",
                "apikey": self.key.encode(), "cat": expected_cat,
            }
            status, data, _ = self.raw(self.port, "POST", "/api", body, {"Content-Type": typ})
            reply = json.loads(data)
            assert status == 200 and reply.get("status") is True
            nzo_ids = reply.get("nzo_ids", [])
            assert len(nzo_ids) == 1 and isinstance(nzo_ids[0], str) and nzo_ids[0]
            self.adds.append((key, marker, nzo_ids[0]))
            if self.accepted(key):
                return
            return handler.respond(status, data, "application/json")
        assert typ.startswith("application/x-www-form-urlencoded")
        fields = parse_qs(body.decode(), keep_blank_values=True, strict_parsing=True)
        assert all(len(v) == 1 for v in fields.values())
        assert fields.get("apikey") == [self.key] and fields.get("output") == ["json"]
        mode = fields["mode"][0]
        assert mode in self.PERMITTED
        assert set(fields) <= {"mode", "apikey", "output"} | self.PERMITTED[mode]
        status, data, _ = self.raw(self.port, "POST", "/api", body, {"Content-Type": typ})
        if status == 200 and mode == "history":
            data = self._maybe_inject_hd_history(data)
        handler.respond(status, data, "application/json")

    @staticmethod
    def _check_sandbox():
        if not __debug__ or sys.platform != "linux" or os.geteuid() == 0 or Path.cwd() != Path("/work"):
            raise RuntimeError("unsafe execution environment")
        jobs = Path("/jobs")
        source = Path("/jobs/source")
        assert jobs.is_dir() and not jobs.is_symlink()
        assert source.is_dir() and not source.is_symlink()

    @staticmethod
    def _validate_below_source(source: Path, path: Path):
        assert path.is_absolute() and path.is_relative_to(source) and path != source and ".." not in path.parts
        cur = source
        for part in path.relative_to(source).parts:
            cur = cur / part
            assert not cur.is_symlink()
        assert path.resolve().is_relative_to(source.resolve())

    def _maybe_inject_hd_history(self, data: bytes) -> bytes:
        with self._lock:
            hd_entry = next((entry for entry in self.adds if entry[0] == "hd"), None)
        if hd_entry is None:
            return data
        _, marker, nzo_id = hd_entry
        reply = json.loads(data)
        slots = reply.get("history", {}).get("slots", [])
        for slot in slots:
            if (
                slot.get("nzo_id") == nzo_id
                and slot.get("status") == "Completed"
                and slot.get("loaded") is False
                and not (slot.get("fail_message") or "").strip()
                and slot.get("name") == marker
                and slot.get("category") == "movies"
            ):
                return self._mutate_hd_history(reply, slot, marker)
        return data

    def _mutate_hd_history(self, reply: dict, slot: dict, marker: str) -> bytes:
        with self._lock:
            if self._hd_stage == "idle":
                self._check_sandbox()
                source = Path("/jobs/source")
                raw_storage = slot.get("storage")
                assert isinstance(raw_storage, str) and raw_storage
                p = Path(raw_storage)
                self._validate_below_source(source, p)
                if p.is_dir():
                    assert p.name == marker
                    mkvs = [c for c in p.iterdir() if c.suffix == ".mkv"]
                    assert len(mkvs) == 1 and mkvs[0].is_file() and not mkvs[0].is_symlink()
                    target, parent_dir = mkvs[0], p
                else:
                    assert p.is_file() and not p.is_symlink() and p.suffix == ".mkv"
                    target, parent_dir = p, p.parent
                    assert parent_dir.name == marker
                    self._validate_below_source(source, parent_dir)
                    assert [c for c in parent_dir.iterdir() if c.suffix == ".mkv"] == [target]
                unrelated = parent_dir / "unrelated.mkv"
                assert not unrelated.exists() and not unrelated.is_symlink()
                self._hd_file = target
                self._hd_dir = parent_dir
                self._hd_unrelated = unrelated
                self._hd_stage = "dir"
                slot["storage"] = str(self._hd_file)
            elif self._hd_stage == "dir":
                self._check_sandbox()
                assert self._hd_unrelated is not None and self._hd_dir is not None
                if self._hd_dir_obs == 0:
                    with self._hd_unrelated.open("xb") as output:
                        output.write(b"synthetic-unrelated-mkv-challenge")
                self._hd_dir_obs += 1
                slot["storage"] = str(self._hd_dir)
            else:
                assert self._hd_file is not None
                slot["storage"] = str(self._hd_file)
        return json.dumps(reply).encode()

    def challenge(self, api):
        self._check_sandbox()
        hd_hash = self.docs["hd"][1]

        def saw_single_file_rejection():
            detail = api("transfers/" + hd_hash)
            info = detail["info"]
            assert info["state"] != "completed"
            with self._lock:
                obs = self._hd_dir_obs
            return (
                obs >= 3
                and info["state"] == "checking"
                and info.get("client_state") == "awaiting_confirmation"
                and "single-file" in (info.get("error_message") or "")
            )

        self.wait(saw_single_file_rejection, seconds=45)
        print("PASS changed single-file grant held across three directory observations")

        source = Path("/jobs/source")
        orig = Path("/jobs/source_orig")
        swap = Path("/jobs/source_swap")
        assert not orig.exists() and not orig.is_symlink()
        assert not swap.exists() and not swap.is_symlink()
        swap.mkdir()
        original_root = source.stat()
        original_file = self._hd_file.stat()
        swapped = False
        try:
            entries = [p.name for p in source.iterdir()]
            source.rename(orig)
            swap.rename(source)
            swapped = True
            for name in entries:
                (orig / name).rename(source / name)
            assert not os.path.samestat(source.stat(), original_root)
            assert os.path.samestat(self._hd_file.stat(), original_file)
            with self._lock:
                self._hd_stage = "swap"

            def saw_mount_changed():
                detail = api("transfers/" + hd_hash)
                info = detail["info"]
                assert info["state"] != "completed"
                return (
                    info["state"] == "checking"
                    and info.get("client_state") == "awaiting_confirmation"
                    and "mount changed" in (info.get("error_message") or "")
                )

            self.wait(saw_mount_changed, seconds=20)
        finally:
            if swapped:
                for name in [p.name for p in source.iterdir()]:
                    (source / name).rename(orig / name)
                source.rename(swap)
                orig.rename(source)
            if swap.exists():
                swap.rmdir()
        assert os.path.samestat(source.stat(), original_root)
        assert os.path.samestat(self._hd_file.stat(), original_file)
        print("PASS substituted root held despite unchanged file, restored original root")
        with self._lock:
            self._hd_stage = "done"

    def verify(self):
        assert [k for k, _, _ in self.adds] == [k for k, _ in self.ORDER]
        assert len({nzo_id for _, _, nzo_id in self.adds}) == len(self.ORDER)
        assert self.stopped()
        queued = {row["nzo_id"] for row in self.api("queue")["queue"]["slots"]}
        assert queued == {self.hold_id}
        history_slots = self.api("history")["history"]["slots"]
        history = {row["nzo_id"]: row for row in history_slots}
        assert len(history_slots) == len(history) == len(self.ORDER)
        for key, marker, nzo_id in self.adds:
            assert nzo_id not in queued and nzo_id in history
            row = history[nzo_id]
            assert row["status"] == "Completed" and row["loaded"] is False
            assert not row["fail_message"].strip()
            assert row["category"] == ("tv" if key in ("pack", "better") else "movies")
            assert row["name"] == marker and row["nzb_name"] == marker + ".nzb"
        with self._lock:
            hd_file = self._hd_file
            hd_dir = self._hd_dir
            hd_unrelated = self._hd_unrelated
            hd_stage = self._hd_stage
        self._check_sandbox()
        assert hd_stage == "done"
        assert hd_file is not None and hd_dir is not None and hd_unrelated is not None
        assert hd_file.is_file() and not hd_file.is_symlink()
        assert hd_unrelated.is_file() and not hd_unrelated.is_symlink()
        assert hd_unrelated.read_bytes() == b"synthetic-unrelated-mkv-challenge"
        assert {p.name for p in hd_dir.iterdir()} == {hd_file.name, "unrelated.mkv"}
