"""Keep two independent loopback trackers serving B's verified season during handoff."""
from contextlib import contextmanager, ExitStack
import hashlib
from itertools import accumulate
import os
from pathlib import Path
import time

if __package__:
    from .mycelium_service_pool import _Route
    from .mycelium_timer_seeds import _observe
    from .verify_mycelium_standalone import BLOCK, MARKER, bencode, changes, inventory, rpc, sha
else:
    from mycelium_service_pool import _Route
    from mycelium_timer_seeds import _observe
    from verify_mycelium_standalone import BLOCK, MARKER, bencode, changes, inventory, rpc, sha


@contextmanager
def handoff_seeds(lab, store_socket, pool, bindings, episodes, *, partial=None):
    """Use only the existing broker references. Keep all tracker state outside the pool."""
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    pool = Path(pool).resolve(strict=True)
    assert pool.stat().st_uid == os.getuid() and pool.stat().st_mode & 0o077 == 0
    state = lab.base.resolve(strict=True) / "hb"
    assert not state.is_relative_to(pool) and "handoff-bt" not in lab.active
    state.mkdir(mode=0o700)
    bt = state / "b"
    n = len(episodes)
    assert n == len(bindings) and n >= 2
    assert len({b["public_key"] for b in bindings}) == 1
    assert len({b["object_id"] for b in bindings}) == len({sha(data) for data in episodes}) == n
    # Derive the private v1 pack independently from the synthetic input in
    # memory. No pack-shaped file or extra episode is created in any pool.
    data = b"".join(episodes)
    pieces = b"".join(hashlib.sha1(data[i:i + BLOCK]).digest() for i in range(0, len(data), BLOCK))
    info = {"private": 1, "name": "Survey.S01", "piece length": BLOCK, "pieces": pieces,
            "files": [{"length": len(item), "path": [f"Episode-{i}.mkv"]}
                      for i, item in enumerate(episodes, 1)]}
    info_hash = hashlib.sha1(bencode(info)).digest()
    boundaries = tuple(i // BLOCK for i in accumulate(map(len, episodes[:-1])) if i % BLOCK)
    assert boundaries, "handoff must exercise pieces crossing episode boundaries"
    last = (len(data) - 1) // BLOCK
    original = inventory(pool)
    marker = (pool / MARKER).read_bytes()
    marker_stat = (pool / MARKER).lstat()
    health = lab.health(store_socket)
    physical = len(set(original.values()))
    assert physical == health["objects"] + int(partial is not None) and not health["writers"]
    if partial is not None:
        target, expected_partial = partial
        assert target in original and target.stat().st_nlink == 1 and len(original) == physical
        meta = target.stat()
        assert meta.st_size == len(expected_partial) > 0
    assert all(p.parent == pool for p in original), "expected a flat synthetic payload pool"
    expected = dict(health, bindings=health["bindings"] + 2 * n)
    receipts = [{k: item[k] for k in ("object_id", "size", "sha256")} for item in bindings]
    report = dict(synthetic=True, loopback=True, jobs={}, checkpoints={}, episodes=n,
                  cross_episode_pieces=len(set(boundaries)), physical_files=physical)
    if partial is not None:
        report["partial_bytes"] = len(expected_partial)

    def inspect(binding):
        return lab.cli("monarr-storaged", "--socket", store_socket, "inspect", "mycelium:" + binding["id"])

    with ExitStack() as stack:
        changed = stack.enter_context(changes(pool, pool / MARKER, *original))
        pinned = {identity: stack.enter_context(path.open("rb")) for path, identity in original.items()}
        owners = []
        for binding, episode in zip(bindings, episodes):
            assert binding["verified"] and binding["size"] == len(episode) and binding["sha256"] == sha(episode)
            obj = inspect(binding)
            assert all(obj[k] == binding[k] for k in ("object_id", "pieces_root", "size", "sha256"))
            owners.append(obj)

        def verify_pool():
            current = inventory(pool)
            assert current == original, ("pool inventory changed", len(original), len(current))
            info = (pool / MARKER).lstat()
            assert os.path.samestat(info, marker_stat) and info.st_nlink == 1
            current_marker = (pool / MARKER).read_bytes()
            assert current_marker == marker, ("pool marker changed", len(marker), len(current_marker))
            if partial is not None:
                reader = pinned[original[target]]
                now = os.fstat(reader.fileno())
                assert (now.st_mtime_ns, now.st_ctime_ns) == (meta.st_mtime_ns, meta.st_ctime_ns)
                assert os.pread(reader.fileno(), len(expected_partial) + 1, 0) == expected_partial
            for obj, episode in zip(owners, episodes):
                reader = pinned[obj["device"], obj["inode"]]
                assert os.pread(reader.fileno(), len(episode) + 1, 0) == episode
            assert not changed(), "payload, storage marker or namespace changed"

        verify_pool()
        routes = [_Route(stack, name, info_hash, False, block_data=data) for name in ("a", "b")]
        args = ["serve", "--state", state, "--socket", bt, "--storage", store_socket,
                "--allow-loopback-fixtures"]
        for route in routes:
            args.extend(["--allow-tracker", route.origin])

        def cleanup():
            if "handoff-bt" in lab.active:
                lab.stop("handoff-bt", crash=True)

        stack.callback(cleanup)
        status = lab.start("handoff-bt", "monarrbt", args, lambda: rpc(bt, "status"))
        assert status["storage_ready"] and status["storage_pool_id"] == health["pool_id"]
        assert not status["jobs"] and not status["network_announces"]
        for route in routes:
            path = state / f"{route.job}.torrent"
            with path.open("xb") as file:
                os.fchmod(file.fileno(), 0o600)
                file.write(bencode({"announce": route.origin + "/announce", "info": info}))
            added = rpc(bt, "add_objects", job=route.job, metainfo=str(path),
                        objects=[b["object_id"] for b in bindings])
            assert added["verified"] and added["receipts"] == receipts
        assert lab.health(store_socket) == expected
        for route in routes:
            route.seed(stack, bt)
        first, second = routes
        assert first.peer_id != second.peer_id and first.port != second.port
        second.read(0)  # Distinguish the upload totals even though both jobs use the same files.
        for piece in range(1, last + 1):
            for route in routes:
                route.read(piece)

        counts = {route.job: 0 for route in routes}
        with _observe(routes, counts, pieces=(*boundaries, last, 0)) as fresh:
            def checkpoint(phase):
                assert phase and phase not in report["checkpoints"]
                verify_pool()
                current = fresh()
                report["checkpoints"][phase] = current
                return current.copy()

            yield bt, checkpoint, report
            assert report["checkpoints"], "no handoff phases observed"

        # Match both final byte totals on periodic updates and explicit stops.
        deadline = time.monotonic() + 8
        while any(r.events[-1] != (b"", r.uploaded) for r in routes):
            assert time.monotonic() < deadline and not any(r.errors for r in routes), "tracker totals stalled"
            time.sleep(.05)
        assert second.uploaded == first.uploaded + BLOCK
        for route in routes:
            assert route.events[0] == (b"started", 0)
            job = dict(route.finish(bt), during_reads=counts[route.job], initial_pieces=last + 1)
            assert job["periodic"] >= 1
            report["jobs"][route.job] = job
        inactive = rpc(bt, "status")
        assert not inactive["network_announces"] and not inactive["sessions"] and len(inactive["jobs"]) == 2
        lab.stop("handoff-bt")
        assert lab.health(store_socket) == expected
        for binding, obj in zip(bindings, owners):
            assert inspect(binding) == dict(obj, bindings=obj["bindings"] + 2)
        verify_pool()
        report.update(distinct_tracker_identities=2, bindings_after=expected["bindings"],
                      original_inodes_preserved=True, writers=0, pool_directory_changes=0)
