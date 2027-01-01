"""Private synthetic payloads for the standalone CAPMail timer rehearsal."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, ExitStack
import hashlib
import json
import os
from pathlib import Path
import time

from verify_mycelium_standalone import BLOCK, MARKER, Lab, changes, channel, identity, inventory, sha


def _control(socket, action, **args):
    with channel(socket, action, **args) as (reply, _):
        assert reply["ok"] is True, f"timer rehearsal {action} failed"
        return reply


def _stamp(path):
    meta = path.stat()
    assert meta.st_nlink == 1
    return meta.st_dev, meta.st_ino, meta.st_size, meta.st_mtime_ns, meta.st_ctime_ns


class _Transfer:
    def __init__(self, root, lab, stack):
        self.root, self.lab, self.stack = root, lab, stack
        self.integrated = None
        self.sender, self.receiver = root / "sender/m", root / "receiver/m"
        self.source, self.dest = root / "sender-pool", root / "receiver-pool"
        self.src, self.dst = root / "sender-store/s", root / "receiver-store/s"
        for directory in (self.source, self.dest, self.src.parent, self.dst.parent):
            directory.mkdir(mode=0o700)
        self.data = hashlib.shake_256(b"mycelium timer synthetic seed").digest(3 * BLOCK + 42)
        self.original = self.source / "original.bin"
        with self.original.open("xb") as file:
            os.fchmod(file.fileno(), 0o600)
            file.write(self.data)
            file.flush()
            os.fsync(file.fileno())
        self.original_stamp = _stamp(self.original)
        # Pin both payloads throughout the timer waits to preclude inode reuse.
        self.seed = stack.enter_context(self.original.open("rb"))
        lab.storage("source", self.source, endpoint=self.src)
        lab.storage("destination", self.dest, writable=True, endpoint=self.dst)
        self.src_marker = (self.source / MARKER).read_bytes()
        self.empty_marker = (self.dest / MARKER).read_bytes()
        self.source_changed = stack.enter_context(changes(self.source))
        self.empty_changed = stack.enter_context(changes(self.dest))

    def bind(self) -> tuple[str, str]:
        sender = _control(self.sender, "status")
        receiver = _control(self.receiver, "status")
        assert sender["local_export_authorized"] and receiver["local_receive_authorized"]
        assert all(m["paired_ready"] and not m["isolated_pair"] for m in (sender, receiver))
        assert sender["tls_peer_sha256"] == receiver["tls_certificate_sha256"]
        assert receiver["tls_peer_sha256"] == sender["tls_certificate_sha256"]
        assert sender["storage_pool_id"] == self.lab.health(self.src)["pool_id"]
        assert receiver["storage_pool_id"] == self.lab.health(self.dst)["pool_id"]
        assert sender["storage_pool_id"] != receiver["storage_pool_id"]
        obj = self.lab.cli("monarr-storaged", "--socket", self.src, "adopt", "fixture:timer", self.original)
        assert (obj["device"], obj["inode"]) == identity(self.original)
        self.adopted = obj
        digest = sha(self.data)
        binding = _control(self.sender, "bind", object_id=obj["object_id"], sha256=digest)["binding"]
        assert binding["verified"] and binding["bindings"] == 2
        self.binding = binding["id"]
        started = int(time.time())
        grant = _control(self.sender, "grant", id=self.binding, ttl_seconds=600)
        self.expires = grant["expires_at"]
        assert not grant["reused"] and self.expires >= started + 600
        assert grant["size"] == len(self.data) and grant["sha256"] == digest
        self.request = dict(id=grant["export_id"], sha256=digest)
        return grant["export_id"], digest

    def connect(self):
        """Keep the original tracker sessions and both household processes running."""
        from mycelium_timer_seeds import timer_seeds

        self.integrated = self.stack.enter_context(ExitStack())
        self.reads = self.integrated.enter_context(
            timer_seeds(self.root, self.lab, self.src, self.adopted, self.data))
        self.steps = {}
        self.client = Lab(self.lab.directory("client"), self.lab.bin)
        self.integrated.callback(self.client.close)
        pins = json.loads((self.root / "pair-pins.json").read_bytes())
        for i, (lab, socket, store, peer) in enumerate((
                (self.lab, self.sender, self.src, "receiver"),
                (self.client, self.receiver, self.dst, "sender"))):
            env = dict(MONARR_STORAGE_SOCKET=str(store), MONARR_MYCELIUM_SOCKET=str(socket),
                       MONARR_MYCELIUM_PROFILE_ID=pins[i]["profile_id"],
                       MONARR_MYCELIUM_TLS_PEER_SHA256=sha((self.root / f"{peer}-transport/cert.der").read_bytes()))
            if i == 0:
                env["MONARR_BT_SOCKET"] = str(lab.base / "bt/b")
            lab.start("mon", "monarr", ["--config", lab.config, "serve"], lambda: lab.mon("status"), env)
            self.integrated.callback(lab.stop, "mon")
        self.checkpoint("connected")

    def checkpoint(self, phase):
        # A stopped member takes only its own authorization offline. The
        # storage broker and independently approved tracker jobs stay up.
        assert phase not in self.steps
        for i, lab in enumerate((self.lab, self.client)):
            status = lab.mon("status")
            available = phase != "members_offline" and not (i == 1 and phase == "denied")
            assert status["ready"] and status["storage_ready"] and not status["embedded_swarm"]
            assert status["monarrbt_ready"] is (i == 0)
            assert status["mycelium_ready"] is available
            assert status["shared_pool"] is (True if available else None)
        jobs = self.lab.mon("jobs")
        assert jobs["network_announces"] and {row["job"] for row in jobs["jobs"]} == {"a", "b"}
        if phase in ("connected", "restarted"):
            binding, = self.lab.mon("bindings")["bindings"]
            assert binding["id"] == self.binding and binding["verified"]
            assert binding["object_id"] == self.adopted["object_id"]
        self.steps[phase] = self.reads()

    def begin(self):
        assert not self.empty_changed() and not inventory(self.dest)
        assert (self.dest / MARKER).read_bytes() == self.empty_marker
        ready, release = self.root / "resume.ready", self.root / "resume.go"
        assert not ready.exists() and not release.exists()
        # The test-only hook pauses the real TLS requester before block zero.
        # Arm the second watch while the newly reserved inode is still empty.
        with ThreadPoolExecutor(max_workers=1) as worker:
            pull = worker.submit(_control, self.receiver, "receive", **self.request, max_blocks=1)
            until = time.monotonic() + 15
            while not ready.exists():
                assert not pull.done() and time.monotonic() < until, "missing pre-write barrier"
                time.sleep(.025)
            self.dest_changed = self.stack.enter_context(changes(self.dest))
            self.partial, = inventory(self.dest)
            self.reader = self.stack.enter_context(self.partial.open("rb"))
            self.inode = identity(self.partial)
            assert self.inode != identity(self.original) and _stamp(self.partial)[2] == 0
            assert self.empty_changed() and self.lab.health(self.dst)["writers"] == 1
            self.marker = (self.dest / MARKER).read_bytes()
            assert self.marker != self.empty_marker
            release.touch(mode=0o600, exist_ok=False)
            part = pull.result(timeout=15)
        assert (self.root / "resume.released").is_file()
        assert not part["complete"] and part["offset"] == part["received_bytes"] == BLOCK
        self.target = part["id"]
        assert self.partial.name == f"mycelium-{self.target}.bin"
        self.paused = _stamp(self.partial)
        self._check(BLOCK)

    def _check(self, offset):
        assert not self.source_changed() and not self.dest_changed(), "unexpected payload namespace change"
        assert (self.source / MARKER).read_bytes() == self.src_marker
        assert (self.dest / MARKER).read_bytes() == self.marker
        assert inventory(self.source) == {self.original: self.original_stamp[:2]}
        assert inventory(self.dest) == {self.partial: self.inode}
        assert _stamp(self.original) == self.original_stamp
        assert os.pread(self.seed.fileno(), len(self.data) + 1, 0) == self.data
        assert _stamp(self.partial)[2] == offset
        assert os.pread(self.reader.fileno(), offset + 1, 0) == self.data[:offset]
        complete = offset == len(self.data)
        if not complete:
            assert _stamp(self.partial) == self.paused
        incoming = _control(self.receiver, "transfers")["transfers"]
        assert incoming == [dict(id=self.target, state="verified" if complete else "receiving",
                                 received=True, size=len(self.data), offset=offset)]
        sender, receiver = self.lab.health(self.src), self.lab.health(self.dst)
        assert sender["writers"] == receiver["writers"] == 0
        assert sender["objects"] == 1 and sender["bindings"] == (4 if self.integrated else 2)
        assert receiver["objects"] == receiver["bindings"] == int(complete)
        assert receiver["allow_writes"] and not receiver.get("write_hold")
        return sender, receiver

    def deny(self):
        status = _control(self.receiver, "status")
        assert not status["capmail"]["authenticated"] and not status["local_receive_authorized"]
        before = self._check(BLOCK)
        with channel(self.receiver, "receive", **self.request) as (reply, _):
            assert reply == dict(ok=False, error="authentication_required")
        if self.integrated:
            self.checkpoint("denied")
        assert self._check(BLOCK) == before
        self.denied = True

    def finish(self):
        assert self.denied
        self._check(BLOCK)
        grants = _control(self.sender, "exports")["exports"]
        assert grants == [dict(export_id=self.request["id"], binding_id=self.binding, active=True,
                               revoked=False, expires_at=self.expires)]
        if self.integrated:
            # First block came through standalone Mycelium. Resume from
            # Monarr through the pinned profile and the same storage pool.
            done = self.client.mon("receive", self.request["id"], "--sha256", self.request["sha256"], "--execute")
        else:
            done = _control(self.receiver, "receive", **self.request)
        assert done["complete"] and not done["reused"] and done["binding"]["verified"]
        assert done["received_bytes"] == len(self.data) - BLOCK and done["binding"]["id"] == self.target
        assert done["binding"]["sha256"] == self.request["sha256"]
        before = _stamp(self.partial)
        retry = _control(self.receiver, "receive", **self.request)
        assert retry == dict(done, reused=True, received_bytes=0)
        assert _stamp(self.partial) == before
        evidence = {}
        if self.integrated:
            assert self.client.mon("bindings")["bindings"] == [done["binding"]]
            self.checkpoint("verified")
            self.integrated.close()
            evidence = dict(monarr_clients=2, monarr_resumed=True, monarr_verified_receipts=True,
                            peer_reads=self.steps, cross_seeds=json.loads((self.root / "timer-seeds.json").read_bytes()))
        sender, receiver = self._check(len(self.data))
        return dict(verified=True, received_bytes=BLOCK + done["received_bytes"], replay_bytes=retry["received_bytes"],
                    original_inode_preserved=True, resumed_in_place=True, denied_while_withdrawn=self.denied,
                    export_deadline_preserved=True, allocation_markers_preserved=True, prewrite_observed=True,
                    sender_objects=sender["objects"], receiver_objects=receiver["objects"],
                    sender_bindings=sender["bindings"], receiver_bindings=receiver["bindings"],
                    sender_links=self.original.stat().st_nlink, receiver_links=self.partial.stat().st_nlink, **evidence)


@contextmanager
def timer_pool(root: Path, binary_dir: Path):
    """Keep both real brokers and directory watches alive through the timer rehearsal."""
    root = root.resolve(strict=True)
    if not __debug__ or root.stat().st_uid != os.getuid() or root.stat().st_mode & 0o077:
        raise RuntimeError("timer pool requires a private synthetic test directory and assertions")
    # Lab also creates a household directory, config and logs. Isolate those
    # from both member profiles, both storage sockets and all payloads.
    work = root / "timer-control"
    work.mkdir(mode=0o700)
    lab = Lab(work, binary_dir.resolve(strict=True))
    with ExitStack() as stack:
        stack.callback(lab.close)
        yield _Transfer(root, lab, stack)
