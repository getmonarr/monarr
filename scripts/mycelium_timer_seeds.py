"""Loopback MonarrBT peers for the independent CAPMail timer rehearsal."""

from contextlib import contextmanager, ExitStack
import hashlib
import json
import os
from pathlib import Path
import threading
import time

if __package__:
    from .mycelium_service_pool import _Route
    from .verify_mycelium_standalone import BLOCK, bencode, rpc, sha
else:
    from mycelium_service_pool import _Route
    from verify_mycelium_standalone import BLOCK, bencode, rpc, sha


@contextmanager
def _observe(routes, counts, *, pieces=(1, 2, 3, 0)):
    """Keep both original tracker-authorized peer connections busy across member restarts."""
    stopped = threading.Event()
    progress = threading.Condition()
    completed = 0.0
    failed = False

    def read():
        nonlocal completed, failed
        try:
            while not stopped.wait(.25):
                start = time.monotonic()
                for route in routes:
                    # The timer fixture has four pieces. A handoff can instead
                    # rotate over a season's unaligned episode boundaries.
                    route.read(pieces[counts[route.job] % len(pieces)])
                    assert not route.errors
                with progress:
                    for route in routes:
                        counts[route.job] += 1
                    completed = start
                    progress.notify_all()
        except Exception:
            with progress:
                failed = True
                progress.notify_all()

    def checkpoint():
        # A buffered success from before a renewal or daemon restart is
        # insufficient. Both wire requests must begin after this checkpoint.
        since = time.monotonic()
        with progress:
            assert progress.wait_for(lambda: failed or completed > since, timeout=14), "seed reads stalled"
            assert not failed and not any(r.errors for r in routes), "loopback seed session failed"
            return counts.copy()

    worker = threading.Thread(target=read, daemon=True)
    worker.start()
    try:
        yield checkpoint
        checkpoint()
    finally:
        stopped.set()
        worker.join(timeout=14)
        assert not worker.is_alive(), "loopback reader did not stop"
    assert not failed


@contextmanager
def timer_seeds(root, lab, store_socket, adopted_receipt, data):
    """Attach two tracker jobs to one existing broker object without opening any payload path."""
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    root = Path(root).resolve(strict=True)
    assert root.stat().st_uid == os.getuid() and root.stat().st_mode & 0o077 == 0
    assert len(data) == adopted_receipt["size"] == 3 * BLOCK + 42
    assert sha(data) == adopted_receipt["sha256"]
    before = lab.health(store_socket)
    assert (before["objects"], before["bindings"], before["writers"]) == (1, 2, 0)
    pieces = b"".join(hashlib.sha1(data[i:i + BLOCK]).digest() for i in range(0, len(data), BLOCK))
    info = {"private": 1, "name": "original.bin", "length": len(data), "piece length": BLOCK, "pieces": pieces}
    info_hash = hashlib.sha1(bencode(info)).digest()
    state = lab.base / "bt"
    state.mkdir(mode=0o700)
    bt = state / "b"
    report = root / "timer-seeds.json"
    assert not report.exists() and "bt" not in lab.active

    with ExitStack() as stack:
        routes = [_Route(stack, job, info_hash, False, block_data=data) for job in ("a", "b")]
        args = ["serve", "--state", state, "--socket", bt, "--storage", store_socket,
                "--allow-loopback-fixtures"]
        for route in routes:
            args.extend(["--allow-tracker", route.origin])

        # On interruption, terminate only this synthetic daemon. Never detach
        # a job, change a reservation, or stop either member's storage broker.
        def cleanup():
            if "bt" in lab.active:
                lab.stop("bt", crash=True)

        stack.callback(cleanup)
        status = lab.start("bt", "monarrbt", args, lambda: rpc(bt, "status"))
        assert status["storage_ready"] and status["storage_pool_id"] == before["pool_id"]
        assert not status["jobs"] and not status["network_announces"]
        receipt = {key: adopted_receipt[key] for key in ("object_id", "size", "sha256")}
        for route in routes:
            torrent = state / f"{route.job}.torrent"
            with torrent.open("xb") as file:
                os.fchmod(file.fileno(), 0o600)
                file.write(bencode({"announce": route.origin + "/announce", "info": info}))
            added = rpc(bt, "add_objects", job=route.job, metainfo=str(torrent), objects=[receipt["object_id"]])
            assert added["verified"] and added["receipts"] == [receipt]
        for route in routes:
            route.seed(stack, bt)
        first, second = routes
        assert first.peer_id != second.peer_id and first.port != second.port
        second.read(1)  # Keep the trackers' upload totals distinguishable.
        assert lab.health(store_socket) == dict(before, bindings=4)
        counts = {route.job: 0 for route in routes}
        with _observe(routes, counts) as checkpoint:
            yield checkpoint

        # Both trackers must see the exact final totals on ordinary periodic
        # announces before either job sends its stopped event.
        for route in routes:
            route.read(3)
        deadline = time.monotonic() + 6
        while any(r.events[-1] != (b"", r.uploaded) for r in routes):
            assert time.monotonic() < deadline and not any(r.errors for r in routes), "tracker totals not confirmed"
            time.sleep(.05)
        status = rpc(bt, "status")
        assert status["network_announces"] and len(status["sessions"]) == 2
        assert all(s["serving"] and s["authorized_endpoints"] == 1 for s in status["sessions"])
        jobs = {}
        for route in routes:
            assert route.events[0] == (b"started", 0)
            jobs[route.job] = dict(route.finish(bt), during_reads=counts[route.job])
            assert jobs[route.job]["periodic"] >= 1
        assert second.uploaded == first.uploaded + BLOCK
        inactive = rpc(bt, "status")
        assert not inactive["network_announces"] and not inactive["sessions"] and len(inactive["jobs"]) == 2
        lab.stop("bt")
        assert lab.health(store_socket) == dict(before, bindings=4)
        original = lab.cli("monarr-storaged", "--socket", store_socket, "inspect", "fixture:timer")
        assert original == dict(adopted_receipt, bindings=4)

    with report.open("x") as file:
        os.fchmod(file.fileno(), 0o600)
        json.dump(dict(synthetic=True, loopback=True, distinct_tracker_identities=2, jobs=jobs,
                       broker_objects=1, bindings=4, writers=0), file, sort_keys=True)
