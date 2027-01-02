"""Loopback-only cross-seeding fixture for the measured Mycelium wallet rehearsal."""
from concurrent.futures import ThreadPoolExecutor, wait
from contextlib import contextmanager, ExitStack
import hashlib
from http.server import BaseHTTPRequestHandler
import json
import os
from pathlib import Path
import re
import socket
from socketserver import TCPServer
import struct
import threading
import time
from urllib.parse import unquote_to_bytes

if __package__:
    from .verify_mycelium_standalone import (
        BLOCK, MARKER, Lab, audit_pool, bencode, changes, identity, inventory, rpc,
    )
else:
    from verify_mycelium_standalone import (
        BLOCK, MARKER, Lab, audit_pool, bencode, changes, identity, inventory, rpc,
    )

HOST = "127.0.0.1"
STARTERS = tuple("mycelium:" + byte * 16 for byte in ("aa", "ab", "ac"))
OWNER = STARTERS[1]
SIZE = 65 * 1024 * 1024 + 73
PIECE = 16 * BLOCK
FULL = SIZE // PIECE
TAIL = b"\x76" * (SIZE % PIECE)
FIRST = b"\x11" * 1031
LAST = b"\x33" * 2003


def _block(index):
    """Match service_probe.rs::generate without keeping a second file or buffer."""
    return struct.pack("<Q", index) + b"\x5a" * (BLOCK - 8)


def _middle():
    for i in range(SIZE // BLOCK):
        yield _block(i)
    yield TAIL


def _stage(pool, pack):
    """Create the initial synthetic data only in the publisher's fresh pool."""
    if pack:
        (pool / "Synthetic.S01").mkdir(mode=0o700)
    return _files(pool, pack)


def _files(pool, pack, received=None):
    """Reconstruct the original wire layout even when storage uses opaque names."""
    if received is not None:
        assert pack and isinstance(received, list) and len(received) == 3
        assert all(re.fullmatch(r"[a-f0-9]{32}", item["id"]) for item in received)
        paths = {pool / f"mycelium-{item['id']}.bin" for item in received}
        existing = inventory(pool)
        assert set(existing) == paths and len(set(existing.values())) == 3
        assert all(path.stat().st_nlink == 1 for path in existing)
    directory = pool / "Synthetic.S01" if pack else pool
    specs = [("synthetic-service.mkv", OWNER, _middle())]
    if pack:
        specs.insert(0, ("first.mkv", STARTERS[0], (FIRST,)))
        specs.append(("third.mkv", STARTERS[2], (LAST,)))
    # Private v1 tracker jobs hash across the real file boundaries. Mycelium
    # independently builds a padded hybrid torrent over these same objects.
    files, pieces = [], bytearray()
    part, left = hashlib.sha1(), PIECE
    for i, (name, owner, chunks) in enumerate(specs):
        if received is None:
            path = directory / name
        else:
            owner = "mycelium:" + received[i]["id"]
            path = pool / f"mycelium-{received[i]['id']}.bin"
        digest = hashlib.sha256()
        with path.open("xb" if received is None else "rb") as stream:
            if received is None:
                os.fchmod(stream.fileno(), 0o600)
            for expected in chunks:
                if received is None:
                    stream.write(expected)
                    data = expected
                else:
                    data = stream.read(len(expected))
                    assert data == expected, "received episode contents or order changed"
                digest.update(data)
                while data:
                    n = min(left, len(data))
                    part.update(data[:n])
                    left -= n
                    data = data[n:]
                    if not left:
                        pieces.extend(part.digest())
                        part, left = hashlib.sha1(), PIECE
            if received is None:
                stream.flush()
                os.fsync(stream.fileno())
            else:
                assert not stream.read(1) and digest.hexdigest() == received[i]["sha256"]
        files.append((path, owner, digest.hexdigest()))
    assert left == PIECE - len(TAIL) - (len(FIRST) + len(LAST) if pack else 0)
    pieces.extend(part.digest())
    info = {"private": 1, "piece length": PIECE, "pieces": bytes(pieces)}
    if pack:
        info.update(name=directory.name, files=[
            {"length": path.stat().st_size, "path": [name]}
            for (path, _, _), (name, _, _) in zip(files, specs)])
    else:
        info.update(name=files[0][0].name, length=SIZE)
    return files, info


def _bootstrap_bindings(lab, store, profile, files, receipts, received=None):
    """Inspect an existing receive, or replace a new pack's temporary starter owners."""
    assert len(files) == len(receipts) == 3
    owners = tuple(owner for _, owner, _ in files)
    if received is None:
        assert owners == STARTERS
    else:
        assert owners == tuple("mycelium:" + item["id"] for item in received)
        assert not set(owners).intersection(STARTERS)
    initial = lab.health(store)
    assert initial["objects"] == initial["bindings"] == 3 and initial["writers"] == 0
    assert not initial["allow_writes"]
    control = lab.directory("bootstrap") / "m"
    args = ["serve", "--profile", profile, "--socket", control, "--storage-socket", store]
    verified, rows = [], []
    try:
        status = lab.start("bootstrap", "myceliumd", args, lambda: rpc(control, "status"))
        member = status["profile_id"]
        assert all(isinstance(v, str) and v for v in (member, initial["pool_id"]))
        assert member and status["ready"] and status["local_only"] and status["storage_ready"]
        assert not status["peer_configured"] and not status["storage_writable"]
        assert status["storage_pool_id"] == initial["pool_id"]
        assert status["binding_count"] == (0 if received is None else 3)
        if received is not None:
            transfers = rpc(control, "transfers")
            assert transfers["next"] is None and len(transfers["transfers"]) == 3
            assert {t["id"] for t in transfers["transfers"]} == {item["id"] for item in received}
            assert all(t["received"] is True and t["state"] == "verified" and t["offset"] == t["size"]
                       for t in transfers["transfers"])
        guard = dict(expected_profile=member, expected_pool=initial["pool_id"],
                     expected_transport={"mode": "local"})
        for i, ((path, _, digest), receipt) in enumerate(zip(files, receipts)):
            assert receipt["bindings"] == 1 and receipt["sha256"] == digest
            if received is None:
                result = rpc(control, None, **guard,
                             request=dict(action="bind", object_id=receipt["object_id"], sha256=digest))
                assert not result["reused"]
                signed = result["binding"]
            else:
                signed = received[i]
            assert signed["local_only"] and signed["verified"]
            assert signed["public_key"] == member and signed["signature"]
            assert signed["bindings"] == (2 if received is None else 1)
            assert all(signed[k] == receipt[k] for k in ("object_id", "size", "sha256", "pieces_root"))
            assert re.fullmatch(r"[a-f0-9]{32}", signed["id"])
            # Inspect reloads the signed journal row, checks the storage pin,
            # verifies the manifest signature and resolves the real broker owner.
            check = rpc(control, None, **guard, request=dict(action="inspect", id=signed["id"]))
            assert check["storage_pool_id"] == initial["pool_id"] and check["binding"] == signed
            assert type(signed["size"]) is int and 0 <= signed["size"] < 1 << 64
            assert all(isinstance(signed[k], str) for k in ("object_id", "sha256", "pieces_root", "signature"))
            rows.append([signed[k] for k in ("id", "object_id", "sha256", "pieces_root", "size", "signature")])
            owner = "mycelium:" + signed["id"]
            assert owner not in STARTERS
            assert lab.cli("monarr-storaged", "--socket", store, "inspect", owner) == dict(
                receipt, bindings=signed["bindings"])
            verified.append((path, owner, digest))
        assert len({owner for _, owner, _ in verified}) == 3
        assert rpc(control, "status")["binding_count"] == 3
        assert lab.health(store) == dict(initial, bindings=6 if received is None else 3)
        # Match service_probe.rs::bindings_hash without changing episode order.
        rows.sort(key=lambda row: row[0])
        evidence = json.dumps([member, initial["pool_id"], rows], separators=(",", ":"), ensure_ascii=False)
        bindings_sha256 = hashlib.sha256(evidence.encode("ascii")).hexdigest()
    finally:
        if "bootstrap" in lab.active:
            process = lab.active["bootstrap"]
            lab.stop("bootstrap")
            assert process.returncode == 0 and not control.exists(), "member bootstrap did not shut down"

    # Do not release even the first starter until all replacements are verified
    # and the recipient profile has been closed cleanly for the wallet process.
    if received is None:
        for starter, (_, owner, _), receipt in zip(STARTERS, verified, receipts):
            assert lab.cli("monarr-storaged", "--socket", store, "detach", starter) == receipt
            assert lab.cli("monarr-storaged", "--socket", store, "inspect", owner) == receipt
    assert lab.health(store) == initial
    return member, verified, bindings_sha256


def _expected(index, pack):
    # Predict a wire block from its global piece position independently of
    # the broker and on-disk files. The prefix shifts every interior block.
    block = index * (PIECE // BLOCK)
    if not pack:
        return TAIL if index == FULL else _block(block)
    prefix = FIRST if index == 0 else _block(block - 1)[-len(FIRST):]
    return prefix + (TAIL + LAST if index == FULL else _block(block)[:-len(FIRST)])


class _Route:
    """An independent tracker and one exact tracker-authorized peer endpoint."""

    def __init__(self, stack, job, info_hash, pack, *, block_data=None, observe_announce=None):
        self.job = job
        self.pack = pack
        self.block_data = block_data
        self.handshake = b"\x13BitTorrent protocol" + bytes(8) + info_hash
        self.uploaded = 0
        self.events = []
        self.errors = []
        self.http_override = None
        self.peer = stack.enter_context(socket.socket())
        self.peer.bind((HOST, 0))
        self.peer.listen(1)
        self.peer.settimeout(8)
        endpoint = socket.inet_aton(HOST) + struct.pack(">H", self.peer.getsockname()[1])
        response = bencode({"interval": 1, "peers": endpoint})
        route = self

        class Tracker(BaseHTTPRequestHandler):
            timeout = 5

            def log_message(self, *_):
                pass

            def do_GET(self):
                try:
                    received = time.time()
                    assert self.client_address[0] == HOST
                    path, query = self.path.split("?", 1)
                    assert path == "/announce"
                    fields = {}
                    for pair in query.split("&"):
                        key, value = pair.split("=", 1)
                        assert key not in fields
                        fields[key] = unquote_to_bytes(value)
                    if observe_announce is not None:
                        # Observe at the receiving endpoint, before replying or
                        # counting the event. Never persist the request.
                        observe_announce(self.headers, fields)
                    assert fields["info_hash"] == info_hash
                    assert fields["downloaded"] == fields["left"] == b"0"
                    event = fields.get("event", b"")
                    peer_id, port = fields["peer_id"], int(fields["port"])
                    total = int(fields["uploaded"])
                    if not route.events:
                        assert event == b"started" and total == 0
                        assert len(peer_id) == 20 and port >= 1024
                        route.peer_id, route.port = peer_id, port
                    else:
                        assert event in (b"", b"stopped")
                        assert peer_id == route.peer_id and port == route.port
                        assert route.events[-1][0] != b"stopped" and total >= route.events[-1][1]
                    route.events.append((event, total))
                    override = route.http_override
                    reply = override(event, received) if override else None
                    status, headers, body = reply if reply is not None else (200, {}, response)
                except Exception as exc:
                    route.errors.append(exc)
                    self.send_error(400)
                    return
                self.send_response(status)
                for name, value in headers.items():
                    self.send_header(name, value)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        http = stack.enter_context(TCPServer((HOST, 0), Tracker))
        self.origin = f"http://{HOST}:{http.server_address[1]}"
        thread = threading.Thread(target=http.serve_forever, args=(.05,), daemon=True)
        thread.start()
        stack.callback(thread.join)
        stack.callback(http.shutdown)

    def _message(self):
        prefix = self.reader.read(4)
        if not prefix:
            raise EOFError("Peer closed during a verified read")
        length, = struct.unpack(">I", prefix)
        assert 0 < length <= BLOCK + 9
        return self.reader.read(length)

    def seed(self, stack, bt, *, resume=False):
        started = rpc(bt, "seed", job=self.job, tracker=self.origin, listen=f"{HOST}:0",
                      resume_on_restart=resume)
        assert not started["replayed"] and started["session"]["port"] == self.port
        assert started["session"]["resume_on_restart"] is resume
        self.accept(stack)

    def accept(self, stack):
        # Restart tests must accept an unsolicited connection without
        # issuing a second seed command that might conceal a boot failure.
        sock, addr = self.peer.accept()
        self.sock = stack.enter_context(sock)
        assert addr[0] == HOST
        self.sock.settimeout(6)
        self.reader = stack.enter_context(sock.makefile("rb"))
        assert self.reader.read(68) == self.handshake + self.peer_id
        self.sock.sendall(self.handshake + self.job.encode() * 20)
        count = FULL + 1 if self.block_data is None else (len(self.block_data) + BLOCK - 1) // BLOCK
        bitfield = ((1 << count) - 1) << (-count % 8)
        assert self._message() == b"\x05" + bitfield.to_bytes((count + 7) // 8, "big")
        self.sock.sendall(struct.pack(">IB", 1, 2))
        assert self._message() == b"\x01"
        self.read(0)

    def read(self, index):
        expected = (_expected(index, self.pack) if self.block_data is None
                    else self.block_data[index * BLOCK:(index + 1) * BLOCK])
        self.sock.sendall(struct.pack(">IBIII", 13, 6, index, 0, len(expected)))
        assert self._message() == struct.pack(">BII", 7, index, 0) + expected
        self.uploaded += len(expected)

    def finish(self, bt):
        stop = rpc(bt, "unseed", job=self.job)
        assert stop["stopped"] and stop["tracker_acknowledged"] and not self.errors
        assert self.events[-1] == (b"stopped", self.uploaded)
        assert stop["uploaded"] == self.uploaded
        return {"announces": len(self.events), "periodic": len(self.events) - 2,
                "wire_bytes": self.uploaded, "stopped_acknowledged": True}


@contextmanager
def _reading(routes, check_inventory, counts, after_reads):
    stop = threading.Event()
    errors = []
    progress = threading.Condition()
    completed = 0.0
    snapshot = {}

    def run():
        nonlocal completed, snapshot
        try:
            while not stop.wait(.1):
                started = time.monotonic()
                for route in routes:
                    if route.pack:
                        # Exercise both file transitions even in the round
                        # between a broker crash and the restart barrier.
                        route.read(0)
                        route.read(FULL)
                    # Rotate pieces so a cached first block cannot satisfy the test.
                    route.read(1 + counts[route.job] % (FULL - 1))
                    counts[route.job] += 1
                check_inventory()
                after_reads()
                with progress:
                    completed = started
                    snapshot = counts.copy()
                    progress.notify_all()
        except Exception as exc:
            with progress:
                errors.append(exc)
                progress.notify_all()

    def fresh_round():
        # A buffered read or a partially completed round cannot certify a
        # transition. Both peers must request new blocks after this call.
        since = time.monotonic()
        with progress:
            assert progress.wait_for(lambda: errors or completed > since, timeout=14), "seed reads stalled"
            if errors:
                raise errors[0]
            assert not any(route.errors for route in routes), "loopback tracker rejected announce"
            return snapshot.copy()

    worker = threading.Thread(target=run, daemon=True)
    worker.start()
    try:
        yield fresh_round
    finally:
        stop.set()
        worker.join(timeout=15)
        assert not worker.is_alive()
    if errors:
        raise errors[0]
    assert min(counts.values()) > 0, "external rehearsal ended before both peer reads"


def _verify_library_link(changed, pool, source, alias, linked_files):
    # A directory event alone cannot establish the exact name or inode.
    assert not changed(link=(source, alias)), "unexpected import events"
    assert inventory(pool) == linked_files and alias.stat().st_nlink == 2, "unexpected library alias"


@contextmanager
def service_pool(root, bin_dir, *, pack=False, checkpointed=False, library=None, received=None):
    """Yield the broker socket, binding and verified seed facts as subprocess env.

    The caller owns a fresh private workspace. Keep this context open throughout
    measurement and settlement. With checkpointed=True yield (env, checkpoint).
    Checkpointed packs enroll a fresh recipient/award-lab/profile and watch
    its empty legacy seeds directory from before bootstrap until final audit.
    Pass the three ordered signed bindings as received to reopen a completed
    member transfer instead. No payload file or Mycelium owner is created.
    Call checkpoint with a unique, public phase label while the broker is up.
    An optional library adapter for checkpointed packs prepares after enrollment.
    At during_renewal, import_episode(previewed, linked) must call previewed()
    before the link and linked() before replaying the import.
    A successful exit writes root/service-pool.json.
    """
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    assert not checkpointed or pack, "checkpointed reward rehearsal requires a season pack"
    root = Path(root).resolve(strict=True)
    assert root.stat().st_uid == os.getuid() and root.stat().st_mode & 0o077 == 0
    workspace = root / "service"
    if received is None:
        workspace.mkdir(mode=0o700)
    else:
        assert checkpointed and pack
        profile = root / "recipient" / "award-lab" / "profile"
        for path in (workspace, workspace / "store", workspace / "pool", profile, profile / "seeds"):
            assert path.resolve(strict=True) == path and path.is_dir()
            assert path.stat().st_uid == os.getuid() and path.stat().st_mode & 0o077 == 0
        assert not list((profile / "seeds").iterdir())
        assert (profile / "bindings.db").is_file()
        original_marker = (workspace / "pool" / MARKER).read_bytes()
        assert len(original_marker) == 64
    lab = Lab(workspace, Path(bin_dir).resolve(strict=True))
    pool = lab.directory("pool")
    if library is not None:
        assert pack and checkpointed, "library rehearsal requires a checkpointed season pack"
        alias = pool / "Library" / "Episode 2.mkv"
        alias.parent.mkdir(mode=0o700)
    files, info = _stage(pool, pack) if received is None else _files(pool, pack, received)
    nfiles = len(files)
    source, _, digest = files[nfiles // 2]
    assert source.stat().st_size == SIZE
    info_hash = hashlib.sha1(bencode(info)).digest()
    before = {path: identity(path) for path, _, _ in files}
    stamps = {path: path.stat() for path in before}
    ctimes = {path: stamp.st_ctime_ns for path, stamp in stamps.items()}
    expected = before
    linking = False
    linked_files = {**before, alias: before[source]} if library is not None else None

    def check_inventory():
        current = inventory(pool)
        assert current == expected or (linking and current == linked_files), "unexpected payload namespace"

    def check_seeds():
        for path, original in stamps.items():
            stat = path.stat()
            assert (stat.st_size, stat.st_mtime_ns, stat.st_mode, stat.st_uid) == (
                original.st_size, original.st_mtime_ns, original.st_mode, original.st_uid)
            assert stat.st_ctime_ns == ctimes[path]
            assert stat.st_nlink == (2 if path == source and expected is not before else 1)

    baseline = workspace / "inventory.json"
    assert inventory(pool) == before and all(path.stat().st_nlink == 1 for path in before)
    assert audit_pool(pool, baseline)["physical_files"] == nfiles
    with ExitStack() as stack:
        routes = [_Route(stack, name, info_hash, pack) for name in ("A", "B")]
        stack.callback(lab.close)
        # Storage creates the enrollment marker at the pool root on startup.
        # Begin watching the files and season directory before that first boot.
        watched = [*before]
        if pack:
            watched.append(source.parent)
        if library is not None:
            # Keep these two watches live across preview, link and replay.
            # Only linked() can consume the expected pair of link events.
            watched.remove(source)
            library_changed = stack.enter_context(changes(source, alias.parent))
        sources_changed = stack.enter_context(changes(*watched))
        store = lab.storage("store", pool)
        marker = (pool / MARKER).read_bytes()
        if received is not None:
            assert marker == original_marker
        with changes(pool) as changed:
            assert inventory(pool) == before
            receipts = []
            for path, owner, sha in files:
                if received is None:
                    receipt = lab.cli("monarr-storaged", "--socket", store, "adopt", owner, path)
                else:
                    receipt = lab.cli("monarr-storaged", "--socket", store, "inspect", owner)
                assert receipt["sha256"] == sha and receipt["size"] == path.stat().st_size
                assert (receipt["device"], receipt["inode"]) == before[path]
                receipts.append(receipt)
            objects = [r["object_id"] for r in receipts]
            assert len(set(objects)) == nfiles
            if checkpointed:
                recipient = root / "recipient" / "award-lab"
                assert recipient.resolve(strict=True) == recipient and recipient.stat().st_mode & 0o077 == 0
                profile = recipient / "profile"
                seeds = profile / "seeds"
                if received is None:
                    profile.mkdir(mode=0o700)
                    seeds.mkdir(mode=0o700)
                seeds_changed = stack.enter_context(changes(seeds))
                member, files, bindings_sha256 = _bootstrap_bindings(lab, store, profile, files, receipts, received)
                assert not seeds_changed() and not list(seeds.iterdir()), "unexpected bootstrap seed mutation"
                check_inventory()
                check_seeds()
            state = lab.directory("bt")
            bt = state / "b"
            args = ["serve", "--state", state, "--socket", bt, "--storage", store,
                    "--allow-loopback-fixtures"]
            for route in routes:
                args.extend(["--allow-tracker", route.origin])
            status = lab.start("bt", "monarrbt", args, lambda: rpc(bt, "status"))
            assert status["storage_ready"] and not status["network_announces"]
            for route in routes:
                torrent = workspace / f"{route.job}.torrent"
                raw = bencode({"announce": route.origin + "/announce", "info": info})
                with torrent.open("xb") as f:
                    f.write(raw)
                added = rpc(bt, "add_objects", job=route.job, metainfo=str(torrent), objects=objects)
                assert added["verified"] and added["receipts"] == [
                    {key: r[key] for key in ("object_id", "size", "sha256")} for r in receipts]
            first, second = routes
            first.seed(stack, bt)
            # Activation rechecks the full seed. Keep the existing TCP session
            # alive even on a debug build that needs longer than the idle limit.
            with ThreadPoolExecutor(max_workers=1) as worker:
                activation = worker.submit(second.seed, stack, bt)
                while not wait([activation], timeout=2).done:
                    first.sock.sendall(bytes(4))
                activation.result()
            second.read(FULL - 1)  # Distinguish the two trackers' upload counters.
            assert len({r.peer_id for r in routes}) == len({r.port for r in routes}) == 2
            health = lab.health(store)
            assert (health["objects"], health["bindings"], health["writers"]) == (nfiles, 3 * nfiles, 0)
            if library is not None:
                library.prepare(lab, store, pool, source, objects[nfiles // 2])
                assert lab.health(store) == health
            counts = {r.job: 0 for r in routes}
            reads_per_round = 3 if pack else 1
            # Process each barrier only after another complete round of real
            # peer reads. A healthy UI status cannot satisfy this check.
            stopped_at = {}
            recovered_after = {}

            def cycle_storage():
                if not stopped_at and (workspace / "outage-request").is_file():
                    lab.stop("store", crash=True)
                    stopped_at.update(counts)
                    (workspace / "outage-confirmed").touch(exist_ok=False)
                elif stopped_at and not recovered_after and (workspace / "restart-request").is_file():
                    for job, start in stopped_at.items():
                        assert counts[job] > start
                        recovered_after[job] = (counts[job] - start) * reads_per_round
                    assert lab.storage("store", pool) == store
                    assert lab.health(store) == health
                    (workspace / "restart-confirmed").touch(exist_ok=False)

            env = {"MYCELIUM_SERVICE_SOCKET": str(store), "MYCELIUM_SERVICE_OWNER": files[nfiles // 2][1],
                   "MYCELIUM_SERVICE_POOL": health["pool_id"],
                   "MYCELIUM_SERVICE_PATH": str(source), "MYCELIUM_SERVICE_SHA256": digest,
                   "MYCELIUM_SERVICE_OBJECT": objects[nfiles // 2]}
            if pack:
                approvals = [{"path": str(path), "owner": owner, **{
                    key: receipt[key] for key in ("object_id", "size", "sha256", "device", "inode")}}
                    for (path, owner, _), receipt in zip(files, receipts)]
                env["MYCELIUM_SERVICE_PACK"] = json.dumps(approvals)
            if checkpointed:
                env["MYCELIUM_SERVICE_PROFILE"] = member
                env["MYCELIUM_SERVICE_BINDINGS_SHA256"] = bindings_sha256
            phase_reads, phase_state = {}, {}
            with _reading(routes, check_inventory, counts, cycle_storage) as fresh_round:
                def record(phase):
                    assert re.fullmatch(r"[a-z][a-z0-9_]{0,47}", phase) and phase not in phase_reads
                    rounds = fresh_round()
                    state = lab.health(store)
                    assert state == health
                    current = inventory(pool)
                    assert current == expected and (pool / MARKER).read_bytes() == marker
                    check_seeds()
                    if library is not None:
                        assert not library_changed(), "unexpected library or episode mutation"
                    phase_reads[phase] = {job: n * reads_per_round for job, n in rounds.items()}
                    phase_state[phase] = {k: state[k] for k in ("objects", "bindings", "writers")}
                    phase_state[phase].update(names=len(current), physical_files=len(set(current.values())))
                    return phase_reads[phase].copy()

                def previewed():
                    nonlocal linking
                    assert not linking and expected is before
                    record("library_preview")
                    linking = True

                def linked():
                    nonlocal linking, expected, health
                    assert linking and expected is before
                    _verify_library_link(library_changed, pool, source, alias, linked_files)
                    # The link may change ctime, but no other change to the
                    # source is admissible. Preserve its original mtime and size.
                    ctimes[source] = source.stat().st_ctime_ns
                    # Drain any pre-link inventory sample before requiring the
                    # new name in all subsequent peer rounds, including replay.
                    fresh_round()
                    expected = linked_files
                    linking = False
                    health = dict(health, bindings=3 * nfiles + 1)
                    record("library_linked")

                def checkpoint(phase):
                    if library is not None and phase == "during_renewal":
                        assert expected is before and not linking
                        library.import_episode(previewed, linked)
                        assert expected is linked_files and not linking, "missing library link checkpoint"
                    return record(phase)

                yield (env, checkpoint) if checkpointed else env
                assert not checkpointed or phase_reads, "missing cross-seed checkpoints"
                if library is not None:
                    assert "during_renewal" in phase_reads and expected is linked_files
            assert len(recovered_after) == 2, "missing storage recovery"
            for route in routes:
                route.read(FULL)
            deadline = time.monotonic() + 6
            while any(r.events[-1] != (b"", r.uploaded) for r in routes):
                assert time.monotonic() < deadline, "tracker did not confirm both final block reads"
                time.sleep(.05)
            status = rpc(bt, "status")
            assert status["network_announces"] and len(status["sessions"]) == 2
            for session in status["sessions"]:
                assert session["serving"] and session["authorized_endpoints"] == 1
            reports = {}
            for route in routes:
                rounds = counts[route.job]
                report = dict(route.finish(bt), during_reads=rounds * reads_per_round)
                if pack:
                    report.update(cross_episode_reads_during=2 * rounds)
                reports[route.job] = report
            assert second.uploaded == first.uploaded + BLOCK
            assert lab.health(store) == health
            for (path, owner, _), receipt in zip(files, receipts):
                observed = lab.cli("monarr-storaged", "--socket", store, "inspect", owner)
                assert observed == dict(receipt, bindings=4 if library is not None and path == source else 3)
            lab.stop("bt")
            lab.stop("store")
            assert inventory(pool) == expected
            assert (pool / MARKER).read_bytes() == marker
            audit = audit_pool(pool, baseline, compare=True)
            assert audit["physical_files"] == nfiles and audit["names"] == len(expected)
            assert audit["extra_aliases"] == int(library is not None)
            assert audit["logical_bytes"] == SIZE + (len(FIRST) + len(LAST) if pack else 0)
            for path, _, sha in files:
                with path.open("rb") as stream:
                    final = hashlib.sha256()
                    for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                        final.update(chunk)
                assert final.hexdigest() == sha
            check_seeds()
            if checkpointed:
                assert not seeds_changed() and not list(seeds.iterdir()), "unexpected legacy seed mutation"
            if library is not None:
                assert not library_changed(), "unexpected library or episode mutation"
            assert not changed() and not sources_changed(), "transient payload namespace mutation"
    extra = {}
    if checkpointed:
        extra.update(peer_reads_by_phase=phase_reads, pool_state_by_phase=phase_state,
                     verified_member_bindings=nfiles, starter_bindings_remaining=0)
    if received is not None:
        extra.update(received_bindings_verified=len(received), original_storage_marker_preserved=True,
                     received_inodes_preserved=True)
    if library is not None:
        extra.update(library_link_verified=True, physical_files=audit["physical_files"],
                     names=audit["names"], extra_aliases=audit["extra_aliases"])
    with (root / "service-pool.json").open("x") as out:
        json.dump({"synthetic": True, "loopback": True, "jobs": reports,
                   "broker_objects": nfiles, "bindings": health["bindings"], "writers": 0,
                   "seed_links": source.stat().st_nlink,
                   "original_inode_preserved": True, "digest_verified": True,
                   "pool_directory_changes": 0, "distinct_tracker_identities": 2,
                   "peer_reads_while_broker_down": recovered_after, "broker_restarted": True, **extra}, out, sort_keys=True)
