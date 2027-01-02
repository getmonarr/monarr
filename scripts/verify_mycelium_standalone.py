#!/usr/bin/env python3
"""Exercise the installed services using synthetic private torrents and private local sockets.

Each simulated member has an independent pool. No tracker, live configuration,
third-party media, downloads, credentials or administrator privileges needed.
"""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import select
import socket
import sys
import sqlite3
import struct
import subprocess
import tempfile
import threading
import time
from contextlib import closing, contextmanager
from concurrent.futures import ThreadPoolExecutor

BLOCK = 16 * 1024
REPO = Path(__file__).resolve().parents[1]
MARKER = ".monarr-storage-pool"


def sha(data):
    return hashlib.sha256(data).hexdigest()


def bencode(obj):
    if isinstance(obj, dict):
        return b"d" + b"".join(bencode(k) + bencode(v) for k, v in sorted(obj.items())) + b"e"
    if isinstance(obj, list):
        return b"l" + b"".join(map(bencode, obj)) + b"e"
    if isinstance(obj, int):
        return b"i%d" % obj + b"e"
    if isinstance(obj, str):
        obj = obj.encode()
    return b"%d:" % len(obj) + obj


def torrent(path, tracker, episodes):
    data = b"".join(episodes)
    pieces = b"".join(hashlib.sha1(data[i:i+BLOCK]).digest() for i in range(0, len(data), BLOCK))
    info = {"name": "survey", "private": 1, "piece length": BLOCK, "pieces": pieces}
    if len(episodes) == 1:
        info["length"] = len(data)
    else:
        info["files"] = [{"length": len(d), "path": [f"Episode-{i}.mkv"]} for i, d in enumerate(episodes)]
    path.write_bytes(bencode({"announce": f"https://{tracker}.invalid/announce", "info": info}))
    return hashlib.sha1(bencode(info)).digest()


def identity(path):
    stat = path.stat()
    return stat.st_dev, stat.st_ino


def inventory(root):
    files = {}
    for p in root.rglob("*"):
        assert not p.is_symlink(), ("unexpected alias", p)
        if p.is_file() and p.name != MARKER:
            files[p] = identity(p)
    return files


def audit_pool(root, baseline, *, compare=False):
    command = [sys.executable, "-B", str(REPO / "scripts/audit_mycelium_pool.py"), "--root", str(root)]
    if compare:
        command.extend(["--compare", str(baseline)])
    raw = subprocess.check_output(command, timeout=30)
    evidence = json.loads(raw)
    assert evidence["ok"] and evidence["incumbents_preserved"] and not evidence["duplicate_files"]
    if not compare:
        with os.fdopen(os.open(baseline, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "wb") as handle:
            handle.write(raw)
    return evidence


@contextmanager
def changes(*paths):
    """Detect transient namespace changes and writes to explicitly watched files.

    A caller watching a source file and its destination directory can consume
    one expected hardlink with changed(link=(source, destination)). Keep the
    same watches armed during the link and check inode identity separately.
    """
    if hasattr(select, "kqueue"):
        with closing(select.kqueue()) as queue:
            fds = []
            try:
                for path in paths:
                    fd = os.open(path, os.O_RDONLY)
                    fds.append(fd)
                    flags = select.KQ_NOTE_WRITE | select.KQ_NOTE_DELETE | select.KQ_NOTE_RENAME
                    if path.is_file():
                        flags |= select.KQ_NOTE_EXTEND | select.KQ_NOTE_LINK
                    event = select.kevent(fd, filter=select.KQ_FILTER_VNODE,
                                          flags=select.KQ_EV_ADD | select.KQ_EV_CLEAR,
                                          fflags=flags)
                    queue.control([event], 0, 0)
                def changed(*, link=None):
                    events = queue.control(None, len(fds), .05)
                    if link is None:
                        return bool(events)
                    source, destination = link
                    # Vnode events can coalesce. They attest the kinds of
                    # change but cannot identify the new directory entry.
                    expected = {fds[paths.index(source)]: select.KQ_NOTE_LINK,
                                fds[paths.index(destination.parent)]: select.KQ_NOTE_WRITE}
                    return (len(events) != 2 or
                            any(e.fflags != expected.get(e.ident) for e in events))

                yield changed
            finally:
                for fd in fds:
                    os.close(fd)
    elif sys.platform.startswith("linux"):
        import ctypes
        libc = ctypes.CDLL(None, use_errno=True)
        fd = libc.inotify_init1(os.O_CLOEXEC | os.O_NONBLOCK)
        assert fd >= 0
        try:
            watches = {}
            for path in paths:
                # Directories observe MOVED_FROM through MOVE_SELF. A receiver
                # may still write its existing partial. Explicitly pinned seed
                # files also observe IN_MODIFY and IN_ATTRIB (link changes).
                mask = 0xFC0 | (0x006 if path.is_file() else 0)
                watches[path] = libc.inotify_add_watch(fd, os.fsencode(path), mask)
                assert watches[path] >= 0

            def changed(*, link=None):
                ready = bool(select.select([fd], [], [], .05)[0])
                if link is None:
                    return ready
                source, destination = link
                expected = {(watches[source], 0x004, b""),  # IN_ATTRIB
                            (watches[destination.parent], 0x100, os.fsencode(destination.name))}  # IN_CREATE
                if not ready:
                    return True
                data = os.read(fd, 65536)
                pos = 0
                while pos < len(data):
                    wd, mask, _, size = struct.unpack_from("=iIII", data, pos)
                    pos += 16
                    name = data[pos:pos + size].rstrip(b"\0")
                    pos += size
                    event = wd, mask, name
                    if event not in expected:
                        return True
                    expected.remove(event)
                return bool(expected)

            yield changed
        finally:
            os.close(fd)
    else:
        raise RuntimeError("The transient-file check requires kqueue or inotify")


@contextmanager
def channel(path, action, **fields):
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(35)
        s.connect(str(path))
        body = {"action": action, **fields} if action is not None else fields
        s.sendall(json.dumps(body).encode() + b"\n")
        with s.makefile("rb") as f:
            yield json.loads(f.readline(2 << 20)), f


def rpc(path, action, *, ok=True, **fields):
    with channel(path, action, **fields) as (reply, _):
        assert reply["ok"] is ok, (path.name, action, reply)
        return reply


def probe_piece(bt, job, data, index):
    with channel(bt, "read", job=job, index=index) as (receipt, f):
        expected = data[BLOCK*index:BLOCK*(index+1)]
        assert receipt["ok"] and receipt["sha256"] == sha(expected), receipt
        assert f.read(receipt["bytes"]) == expected, "piece changed"


def wire(bt, job, info_hash, expected):
    def message():
        n = struct.unpack(">I", reader.read(4))[0]
        assert 0 < n <= BLOCK + 9
        return reader.read(n)

    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(8)
        s.connect(str(bt))
        s.sendall(json.dumps({"action": "peer", "job": job}).encode() + b"\n")
        with s.makefile("rb") as reader:
            assert json.loads(reader.readline())["protocol"] == "bittorrent"
            handshake = b"\x13BitTorrent protocol" + bytes(8) + info_hash
            s.sendall(handshake + bytes([7])*20)
            reply = reader.read(68)
            assert reply[:48] == handshake and len(reply) == 68
            assert message()[0] == 5
            s.sendall(struct.pack(">IB", 1, 2))
            assert message() == b"\x01"
            s.sendall(struct.pack(">IBIII", 13, 6, 0, 0, len(expected)))
            assert message() == b"\x07" + bytes(8) + expected
            return reply[-20:]


class Lab:
    def __init__(self, base, binaries):
        self.base = base
        self.bin = binaries
        self.env = {"HOME": str(base), "PATH": os.defpath, "TMPDIR": str(base),
                    "TOKIO_WORKER_THREADS": "2", "RUST_BACKTRACE": "1"}
        self.active = {}
        self.config = base / "monarr.toml"
        self.data = self.directory("household")
        # No inherited indexers, listeners, HTTP workers or managed media roots.
        self.config.write_text(f'''[general]
data_dir = "{self.data}"
db_path = "{self.data / 'monarr.db'}"
log_level = "warn"
[modules]
web = false
mcp = false
swarm = false
bt_native = false
bt_external = false
media_tv = false
media_movies = false
guardian = false
crossseed = false
mediaserver = false
plex = false
horizon = false
[storage]
download_roots = []
media_roots = []
''')

    def directory(self, name):
        p = self.base / name
        p.mkdir(mode=0o700, exist_ok=True)
        return p

    def stop(self, key, crash=False):
        proc = self.active.pop(key)
        if proc.poll() is None:
            proc.kill() if crash else proc.terminate()
            try:
                proc.wait(timeout=20)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
                raise
        if not crash:
            assert proc.returncode in (0, -15), (key, proc.returncode)

    def close(self):
        for key in reversed(list(self.active)):
            self.stop(key, crash=True)

    def executable(self, program):
        # A release rehearsal resolves each executable inside its own verified
        # package. Ordinary Cargo rehearsals have a single binary directory.
        return self.bin(program) if callable(self.bin) else self.bin / program

    def cli(self, program, *args, ok=True):
        p = subprocess.run([self.executable(program), *args], env=self.env, cwd=self.base,
                           text=True, capture_output=True, timeout=40)
        assert (p.returncode == 0) == ok, (program, args[:1], p.stdout[-300:], p.stderr[:300])
        return json.loads(p.stdout) if ok else p.stderr

    def mon(self, *args, ok=True):
        return self.cli("monarr", "--config", self.config, "ecosystem", *args, ok=ok)

    def health(self, path):
        return self.cli("monarr-storaged", "--socket", path, "status")

    def start(self, key, program, args, check, env=None):
        assert key not in self.active
        log = self.base / f"{key}.log"
        with log.open("wb") as out:
            proc = subprocess.Popen([self.executable(program), *args], cwd=self.base,
                                    env={**self.env, **(env or {})}, stdout=out, stderr=out)
        self.active[key] = proc
        deadline = time.monotonic() + 30
        error = None
        while proc.poll() is None and time.monotonic() < deadline:
            try:
                reply = check()
                if proc.poll() is None:
                    return reply
            except (OSError, ValueError, AssertionError) as e:
                error = e
            time.sleep(.075)
        raise RuntimeError(f"{key} startup failed {error} {log.read_text()[-1200:]}")

    def storage(self, key, root, writable=False, *, endpoint=None):
        state = self.directory(key)
        path = endpoint or state / "s"
        args = ["--state", state, "--root", root, "--socket", path]
        if writable:
            args.append("--allow-writes")
        s = self.start(key, "monarr-storaged", args, lambda: self.health(path))
        assert s["allow_writes"] == writable
        return path

    def myc(self, key, store=None, peer=None, *, wrong_pool=False):
        state = self.directory(key)
        path = state / "m"
        args = ["serve", "--profile", state, "--socket", path]
        if store:
            args.extend(["--storage-socket", store])
        if peer:
            args.extend(["--peer-socket", peer])
        s = self.start(key, "myceliumd", args, lambda: rpc(path, "status"))
        assert s["ready"] and s["local_only"] and s["storage_ready"] == (bool(store) and not wrong_pool), s
        return path

    def bt(self, store, myc=None):
        state = self.directory("bt")
        path = state / "b"
        args = ["serve", "--state", state, "--socket", path, "--storage", store]
        if myc:
            args.extend(["--mycelium", myc])
        s = self.start("bt", "monarrbt", args, lambda: rpc(path, "status"))
        assert not s["network_announces"] and s["storage_ready"]
        return path

    def household(self, store=None, myc=None, bt=None, library=None, wrong_profile=False, *, bt_down=False):
        env = {key: str(v) for key, v in [
            ("MONARR_STORAGE_SOCKET", store), ("MONARR_MYCELIUM_SOCKET", myc),
            ("MONARR_BT_SOCKET", bt), ("MONARR_ECOSYSTEM_LIBRARY", library)] if v}
        if myc:
            env["MONARR_MYCELIUM_PROFILE_ID"] = (
                "wrong-profile" if wrong_profile else rpc(myc, "status")["profile_id"]
            )
        s = self.start("mon", "monarr", ["--config", self.config, "serve"],
                       lambda: self.mon("status"), env)
        assert s["ready"] and not s["embedded_swarm"]
        assert s["storage_ready"] == bool(store) and s["mycelium_ready"] == (bool(myc) and not wrong_profile), s
        assert s["monarrbt_ready"] == (bool(bt) and not bt_down), s


@contextmanager
def continuous_reads(bt, data, root, allowed):
    """Repeat complete peer reads during changes, and sample the payload namespace."""
    stopped = threading.Event()
    errors = []
    counts = {"A": 0, "B": 0}

    def run():
        try:
            while not stopped.is_set():
                for job in counts:
                    probe_piece(bt, job, data, counts[job] % (len(data)//BLOCK))
                    counts[job] += 1
                current = inventory(root)
                if allowed is None:
                    assert len(set(current.values())) <= 10
                for path, physical in current.items():
                    if allowed is not None:
                        assert allowed.get(path) == physical, ("unexpected local payload", path)
                    else:
                        assert path.name in ("first.mkv", "Episode 6.mkv") or (
                            path.name.startswith("mycelium-") and path.suffix == ".bin"
                        ), ("unexpected season staging", path)
                stopped.wait(.025)
        except Exception as e:
            errors.append(e)

    reader = threading.Thread(target=run, daemon=True)
    reader.start()
    try:
        yield counts
    finally:
        stopped.set()
        reader.join(timeout=40)
        assert not reader.is_alive()
        if errors:
            raise errors[0]
    assert min(counts.values()) > 0


def verify(lab):
    base = lab.base
    # Negative control outside all pools. No payload or duplicated file.
    watch = lab.directory("watch")
    with changes(watch) as changed:
        with tempfile.NamedTemporaryFile(dir=watch):
            pass
        assert changed(), "transient namespace event missed"
    print("PASS  Directory event observer detected a transient test file", flush=True)
    only = lab.myc("only")
    assert rpc(only, "catalog", query="survey")["releases"] == []
    assert not list(base.rglob("monarr.db"))
    lab.stop("only")
    lab.household()
    lab.mon("bindings", ok=False)
    lab.stop("mon")
    print("PASS  Independent Mycelium and Monarr startup, no automatic pairing", flush=True)

    source = lab.directory("source")
    library = lab.directory("source/library")
    target = library / "Winter Survey.mkv"
    original = source / "episode.mkv"
    data = hashlib.shake_256(b"public test data").digest(50 * BLOCK)
    original.write_bytes(data)
    local = identity(original)
    intro = source / "intro.mkv"
    extra = b"intro" * 777
    intro.write_bytes(extra)
    occupied = library / "Occupied.mkv"
    occupied.write_bytes(b"existing library file")
    initial = inventory(source)
    baseline = base / "source.before.json"
    assert audit_pool(source, baseline)["physical_files"] == 3
    store = lab.storage("store", source)
    bad_config = base / "invalid.toml"
    bad_config.write_text(lab.config.read_text().replace(str(lab.data), str(library)))
    with changes(library) as changed:
        lab.cli("monarr", "--config", bad_config, "serve", ok=False)
        assert not changed(), "Monarr metadata created inside the payload pool"
    bt = lab.bt(store)
    rpc(bt, "mycelium", ok=False)
    receipts = []
    hashes = []
    for job in ("A", "B"):
        meta = base / f"{job}.torrent"
        hashes.append(torrent(meta, job.lower(), [data]))
        receipts.append(rpc(bt, "add", job=job, metainfo=str(meta), files=[str(original)])["receipts"][0])
    assert hashes[0] == hashes[1] and receipts[0] == receipts[1]
    assert receipts[0]["sha256"] == sha(data)
    obj = receipts[0]["object_id"]
    assert lab.health(store)["objects"] == 1
    assert len({wire(bt, j, hashes[0], data[:BLOCK]) for j in ("A", "B")}) == 2
    assert inventory(source) == initial
    print("PASS  Standalone MonarrBT, two private tracker jobs, two wire peers, one file", flush=True)

    # A season is an ordered view of files. Exercise a piece straddling a boundary.
    pack = base / "pack.torrent"
    torrent(pack, "pack", [extra, data])
    jobs = rpc(bt, "add", job="pack", metainfo=str(pack), files=[str(intro), str(original)])
    assert jobs["objects"][1] == obj and len(set(jobs["objects"])) == 2
    probe_piece(bt, "pack", extra + data, 0)
    rpc(bt, "detach", job="pack")
    assert intro.read_bytes() == extra
    allowed = {**initial, target: local}
    print("PASS  Season boundary reads and pack detach preserve both episode seeds", flush=True)

    # Reconnect the inspector without changing its registered jobs.
    lab.stop("bt")
    myc = lab.myc("sender", store)
    bt = lab.bt(store, myc)
    assert rpc(bt, "mycelium")["ready"]
    with continuous_reads(bt, data, source, allowed) as reads:
        rpc(myc, "bind", ok=False, object_id=obj, sha256="0"*64)
        assert rpc(myc, "status")["binding_count"] == 0
        binding = rpc(myc, "bind", object_id=obj, sha256=sha(data))["binding"]
        key = binding["id"]
        assert binding["verified"] and binding["local_only"]
        assert rpc(myc, "bind", object_id=obj, sha256=sha(data))["binding"]["id"] == key
        assert rpc(bt, "bindings")["bindings"][0]["id"] == key
        proof = rpc(bt, "mycelium_piece", id=key, offset=123, length=BLOCK)
        assert proof["sha256"] == sha(data[123:123+BLOCK]), proof
        lab.household(store, myc, library=library, wrong_profile=True)
        lab.mon("bindings", ok=False)
        lab.stop("mon")
        unlocked = lab.config.read_text()
        lab.config.write_text(unlocked.replace("[general]", "[general]\nlock_runtime_mutations = true"))
        lab.household(store, myc, library=library)
        assert lab.mon("bindings")["bindings"][0]["id"] == key
        catalog = lab.mon("catalog")
        assert catalog["releases"] == [] and catalog["local_matches"][0]["id"] == key
        cmd = ["import", key, "--name", target.name, "--title", "Winter Survey"]
        with changes(library) as changed:
            assert lab.mon(*cmd)["mutations_locked"]
            lab.mon(*cmd, "--execute", ok=False)
            assert not changed() and not target.exists()
        lab.stop("mon")
        lab.config.write_text(unlocked)
        print("PASS  Pairwise connections, profile pin, signed binding, unaligned reads and mutation lock", flush=True)

        lab.household(store, myc, bt, library)
        assert {j["job"] for j in lab.mon("jobs")["jobs"]} == {"A", "B"}
        assert lab.mon(*cmd)["preview"] and not target.exists()
        with changes(library) as changed:
            lab.mon("import", key, "--name", occupied.name, "--title", "Conflict", "--execute", ok=False)
            assert not changed() and occupied.read_bytes() == b"existing library file"
        lab.mon("import", key, "--name", "../escape", "--title", "bad", "--execute", ok=False)
        assert not (source / "escape").exists()
        imported = lab.mon(*cmd, "--execute")
        file_id = imported["file_id"]
        assert imported["created"] and imported["method"] == "hardlink"
        with changes(source, library) as changed:
            assert not lab.mon(*cmd, "--execute")["created"]
            assert not changed(), "replaying import changed the payload namespace"
        lab.mon(*cmd[:-1], "Different title", "--execute", ok=False)
        assert lab.mon("library", file_id)["sha256"] == sha(data)
        assert identity(target) == local and original.stat().st_nlink == 2
        assert lab.mon("offer", file_id)["preview"]
        assert lab.mon("offer", file_id, "--execute")["binding"]["id"] == key
        assert len(lab.mon("bindings")["bindings"]) == 1
        assert lab.health(store)["bindings"] == 4
        print("PASS  Monarr preview, import, retry, conflicting title, path escape and reciprocal offer", flush=True)

        # Missing broker must hold new work. Existing pinned BT peers still read.
        lab.stop("store", crash=True)
        for job in ("A", "B"):
            probe_piece(bt, job, data, 4)
        assert not lab.mon("status")["storage_ready"]
        lab.mon(*cmd, "--execute", ok=False)
        assert lab.storage("store", source) == store
        assert rpc(myc, "inspect", id=key)["binding"]["object_id"] == obj
        assert lab.mon("library", file_id)["verified"]
        print("PASS  Broker loss held new imports, both pinned jobs served and reconnected", flush=True)

        # The second member has its own independent disk namespace and trust state.
        dest = lab.directory("recipient")
        dest_store = lab.storage("remote", dest, writable=True)
        receiver = lab.myc("receiver", dest_store, myc)
        request = {"id": key, "sha256": sha(data)}
        rpc(receiver, "receive", id=key, sha256="f"*64, ok=False)
        assert not inventory(dest)
        # A valid source cannot authorize a receive in another member's pool.
        meta = rpc(receiver, "status")
        guard = dict(expected_profile=meta["profile_id"], expected_pool=meta["storage_pool_id"],
                     request=dict(action="receive", **request))
        origin = rpc(myc, "status")
        marker = (dest / MARKER).read_bytes()
        receive = ["receive", key, "--sha256", sha(data)]
        lab.stop("mon")
        with changes(source, dest) as changed:
            # A profile with the same signer and pool may have restarted in
            # another transport mode. Never fall back to an unguarded command.
            legacy = rpc(receiver, None, ok=False, **guard)
            assert legacy["error"] == "invalid_request"
            paired = dict(mode="paired", isolated=False, local="a"*64, peer="b"*64)
            assert rpc(receiver, None, ok=False, **guard,
                       expected_transport=paired)["error"] == "transport_changed"
            guard["expected_transport"] = dict(mode="local")
            for field in ("profile_id", "storage_pool_id"):
                conflict = "expected_profile" if field == "profile_id" else "expected_pool"
                reply = rpc(receiver, None, ok=False, **dict(guard, **{conflict: origin[field]}))
                assert reply["error"] == ("profile_changed" if field == "profile_id" else "storage_pool_changed")
            # Exercise each independent mismatch before starting any transfer.
            for owner, inspector in [(store, None), (dest_store, bt)]:
                lab.household(owner, receiver, inspector)
                assert lab.mon("status")["shared_pool"] is False
                lab.mon(*receive, "--execute", ok=False)
                lab.stop("mon")
            # Distinguish absent optional BT from a live wrong service.
            lab.household(dest_store, receiver, myc, bt_down=True)
            assert lab.mon("status")["shared_pool"] is None
            lab.mon(*receive, "--execute", ok=False)
            lab.stop("mon")
            lab.household(dest_store, receiver, dest_store.parent / "absent", bt_down=True)
            assert lab.mon("status")["shared_pool"] is None
            assert lab.mon(*receive)["preview"]
            lab.stop("mon")
            assert not changed() and not inventory(dest)
        assert (dest / MARKER).read_bytes() == marker
        assert rpc(receiver, "transfers")["transfers"] == []
        print("PASS  Wrong profile, Monarr pool and MonarrBT pool held before allocation", flush=True)
        print("PASS  Changed transport and wrong live service held, absent optional tracker allowed preview", flush=True)
        partial = rpc(receiver, "receive", **request, max_blocks=47)
        assert not partial["complete"] and partial["offset"] == 47*BLOCK
        before = inventory(dest)
        assert len(before) == 1
        path = next(iter(before))
        assert path.read_bytes() == data[:47*BLOCK]
        lab.stop("receiver", crash=True)
        lab.stop("remote", crash=True)
        # Restart the receiver with a healthy, writable but unrelated pool
        # already occupying the original socket. Restore the original broker
        # without restarting the receiver a second time.
        wrong = lab.directory("wrong-pool")
        lab.storage("alternate", wrong, writable=True, endpoint=dest_store)
        other_marker = (wrong / MARKER).read_bytes()
        with changes(source, dest, wrong) as changed:
            assert lab.myc("receiver", dest_store, myc, wrong_pool=True) == receiver
            declined = rpc(receiver, "receive", ok=False, **request)
            assert declined["error"] == "storage_pool_changed", declined
            assert not changed() and not inventory(wrong)
        assert (wrong / MARKER).read_bytes() == other_marker
        other = lab.health(dest_store)
        assert other["objects"] == other["writers"] == other["bindings"] == 0
        assert before == inventory(dest) and path.stat().st_size == 47 * BLOCK
        lab.stop("alternate")
        lab.storage("remote", dest, writable=True)
        assert rpc(receiver, "status")["storage_pool_id"] == meta["storage_pool_id"]
        print("PASS  Cold restart refused a replacement broker and rejoined the original pool", flush=True)
        lab.household(dest_store, receiver)
        assert lab.mon("status")["shared_pool"] is True
        assert lab.mon(*receive)["preview"]
        lab.mon("receive", "invalid", "--sha256", sha(data), ok=False)
        assert lab.mon("transfers")["transfers"][0]["offset"] == 47*BLOCK
        with changes(source, library, dest) as changed:
            done = lab.mon(*receive, "--execute")
            assert done["complete"] and done["received_bytes"] == 3*BLOCK, done
            replay = rpc(receiver, "receive", **request)
            assert replay["reused"] and replay["received_bytes"] == 0
            assert not changed(), "resume or replay created a new file"
        assert inventory(dest) == before and path.read_bytes() == data
        assert lab.health(dest_store)["objects"] == 1 and not lab.health(dest_store)["writers"]
        lab.stop("mon")
        lab.stop("sender")
        assert not lab.cli("monarrbt", "--socket", bt, "status")["network_announces"]
        rpc(bt, "bindings", ok=False)
        check = rpc(receiver, "read", id=done["binding"]["id"], offset=0, length=BLOCK)
        assert base64.b64decode(check["data_base64"], validate=True) == data[:BLOCK]
        lab.stop("receiver")
        lab.stop("remote")
        print("PASS  Second member, 94% crash restart, 3 remaining blocks, zero-byte retry, independent read", flush=True)

        lab.myc("sender", store)
        assert rpc(myc, "inspect", id=key)["binding"]["sha256"] == sha(data)
        lab.household(store, myc, bt, library)
        assert not lab.mon(*cmd, "--execute")["created"]
        rpc(myc, "detach", id=key)
        rpc(myc, "read", ok=False, id=key, offset=0, length=BLOCK)
        assert lab.health(store)["bindings"] == 3
        lab.stop("sender")
        assert not lab.mon("status")["mycelium_ready"]
        assert lab.mon("library", file_id)["verified"]
        lab.stop("mon")
        assert inventory(source) == allowed and sha(original.read_bytes()) == sha(data)
        assert len({wire(bt, j, hashes[0], data[:BLOCK]) for j in ("A", "B")}) == 2
    # Monarr is fully stopped. Refuse an immutable snapshot with an outstanding
    # WAL. This lets a read-only system SQLite inspect the checkpointed file
    # without creating a shared memory file or obtaining the writer lock.
    wal = lab.data / "monarr.db-wal"
    assert not wal.exists() or wal.stat().st_size == 0
    with sqlite3.connect(f"file:{lab.data / 'monarr.db'}?mode=ro&immutable=1", uri=True) as db:
        records = db.execute("""SELECT f.id, i.title, f.source_info_hash, f.path, lower(hex(r.sha256))
                     FROM media_files f JOIN catalog_items i ON i.id=f.catalog_item_id
                     JOIN media_file_revisions r ON r.media_file_id=f.id""").fetchall()
        assert records == [(file_id, "Winter Survey", None, str(target), sha(data))], records
    db.close()
    print("PASS  Mycelium detached. One library revision, unchanged source, peer reads", reads, flush=True)
    rpc(bt, "detach", job="A")
    probe_piece(bt, "B", data, 49)
    lab.stop("bt")
    assert lab.health(store)["bindings"] == 2
    lab.stop("store")
    lab.household()
    assert lab.mon("library", file_id)["verified"]
    lab.stop("mon")
    assert inventory(source) == allowed and inventory(dest) == before
    observed = audit_pool(source, baseline, compare=True)
    assert observed["names"] == 4 and observed["physical_files"] == 3
    print("PASS  Independent comparison preserved all three original names and files plus one library link", flush=True)
    print("PASS  Independent catalog after unpairing. One episode inode per member.", flush=True)
    return dict(physical_files=observed["physical_files"], names=observed["names"],
                original_peer_reads=reads)


def season(lab):
    # 1 known episode, 9 missing files comprising 50 blocks. Two independent
    # profiles, each in a distinct storage pool. No pack-shaped payload file.
    base = lab.base
    sender = lab.directory("origin")
    member = lab.directory("member")
    library = lab.directory("member/library")
    episodes = [hashlib.shake_256(f"survey/{i}".encode()).digest(n*BLOCK)
                for i, n in enumerate([5]*9 + [10])]
    originals = [sender / f"{i}.mkv" for i in range(10)]
    for path, content in zip(originals, episodes):
        path.write_bytes(content)
    first = member / "first.mkv"
    first.write_bytes(episodes[0])
    original_id = identity(first)
    baseline = base / "member.before.json"
    assert audit_pool(member, baseline)["physical_files"] == 1
    origin = lab.storage("origin-store", sender)
    src = lab.myc("origin-profile", origin)
    files = []
    cmd = ["season"]
    for i, (path, data) in enumerate(zip(originals, episodes)):
        r = lab.cli("monarr-storaged", "--socket", origin, "adopt", f"fixture:{i}", path)
        b = rpc(src, "bind", object_id=r["object_id"], sha256=sha(data))["binding"]
        files.append({"id": b["id"], "sha256": sha(data)})
        cmd += ["--file", b["id"] + ":" + sha(data)]
    store = lab.storage("member-store", member, writable=True)
    dst = lab.myc("member-profile", store, src)
    bt = lab.bt(store, dst)
    for job in ("A", "B"):
        meta = base / f"{job}.torrent"
        torrent(meta, job.lower(), episodes[:1])
        rpc(bt, "add", job=job, metainfo=str(meta), files=[str(first)])
    lab.household(store, dst, bt, library)
    with continuous_reads(bt, episodes[0], member, None) as reads:
        before = lab.health(store)
        bad = files[:-1] + [dict(files[-1], sha256="f"*64)]
        rpc(dst, "season", files=bad, execute=True, ok=False)
        plan = lab.mon(*cmd)
        assert plan["preview"] and plan["reusable_bytes"] == len(episodes[0])
        assert plan["remaining_bytes"] == 50*BLOCK
        assert lab.health(store) == before and inventory(member) == {first: original_id}
        assert rpc(dst, "status")["binding_count"] == 0
        print("PASS  All ten manifests checked before first write, one existing, nine missing", flush=True)
        progress = lab.mon(*cmd, "--execute", "--max-blocks", "47")
        assert progress["received_bytes"] == 47*BLOCK and not progress["complete"]
        assert progress["paused"]["index"] == 9 and progress["paused"]["offset"] == 7*BLOCK
        partial = inventory(member)
        assert len(set(partial.values())) == len(partial) == 10
        assert sum(p.stat().st_size for p in partial) == 52*BLOCK
        lab.stop("member-profile", crash=True)
        lab.stop("member-store", crash=True)
        assert lab.storage("member-store", member, writable=True) == store
        assert lab.myc("member-profile", store, src) == dst
        assert lab.mon(*cmd)["remaining_bytes"] == 3*BLOCK
        # The independent request for the final file and full-season replay
        # share a single receiver and writer. Either may arrive first.
        with changes(member, library, sender) as changed, ThreadPoolExecutor(max_workers=2) as workers:
            retry = workers.submit(lab.mon, *cmd, "--execute")
            single = workers.submit(rpc, dst, "receive", **files[-1])
            finished, last = retry.result(), single.result()
            assert not changed(), "season resume changed the payload namespace"
        assert finished["complete"] and last["complete"]
        assert finished["received_bytes"] + last["received_bytes"] == 3*BLOCK
        assert finished["bindings"][-1]["id"] == last["binding"]["id"]
        assert inventory(member) == partial
        assert sorted(sha(p.read_bytes()) for p in partial) == sorted(map(sha, episodes))
        with changes(member, library, sender) as changed:
            assert lab.mon(*cmd, "--execute")["received_bytes"] == 0
            assert not changed(), "season replay changed the payload namespace"
        print("PASS  Season resumed at 94%, concurrent retry fetched 3 blocks total, ten original inodes", flush=True)
        object_ids = [b["object_id"] for b in finished["bindings"]]
        meta = base / "full-season.torrent"
        torrent(meta, "season", episodes)
        pack = rpc(bt, "add_objects", job="season", metainfo=str(meta), objects=object_ids)
        assert pack["objects"] == object_ids and len(set(object_ids)) == 10
        probe_piece(bt, "season", b"".join(episodes), 25)
        sixth = finished["bindings"][5]
        imported = lab.mon("import", sixth["id"], "--name", "Episode 6.mkv", "--kind", "tv",
                           "--title", "Survey S01E06", "--execute")
        assert imported["created"]
        episode = library / "Episode 6.mkv"
        assert episode.read_bytes() == episodes[5] and identity(episode) in partial.values()
        assert len(inventory(member)) == 11 and len(set(inventory(member).values())) == 10
        assert lab.health(store)["objects"] == 10 and not lab.health(store)["writers"]
        lab.stop("origin-profile")
        lab.stop("origin-store")
        rpc(dst, "detach", id=sixth["id"])
        probe_piece(bt, "season", b"".join(episodes), 25)
        assert lab.mon("library", imported["file_id"])["verified"]
        rpc(bt, "detach", job="season")
        assert identity(first) == original_id
        for job in ("A", "B"):
            probe_piece(bt, job, episodes[0], 3)
        observed = audit_pool(member, baseline, compare=True)
        assert observed["names"] == 11 and observed["physical_files"] == 10
        assert observed["logical_bytes"] == sum(map(len, episodes))
        print("PASS  Season inventory preserved the original episode and found zero duplicate files", flush=True)
    print("PASS  Mycelium to MonarrBT pack, Monarr episode 6, 11 names for 10 physical files, peer reads", reads, flush=True)
    return dict(physical_files=observed["physical_files"], names=observed["names"],
                original_peer_reads=reads)


def run_case(binaries, check):
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    with tempfile.TemporaryDirectory(prefix="myc-", dir="/tmp") as work:
        lab = Lab(Path(work).resolve(), binaries)
        try:
            return check(lab)
        finally:
            lab.close()


def main():
    if not __debug__:
        raise SystemExit("Run without -O so assertions are enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=REPO / "target/debug")
    args = parser.parse_args()
    for check in (verify, season):
        run_case(args.bin_dir.resolve(), check)


if __name__ == "__main__":
    main()
