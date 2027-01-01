#!/usr/bin/env python3
"""Exercise live tracker waits and hold damaged payloads in disposable local pools."""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import tempfile
import threading
import time

from mycelium_service_pool import _Route
from mycelium_timer_seeds import _observe
from verify_mycelium_season_pack import metainfo, write_meta
from verify_mycelium_standalone import BLOCK, Lab, bencode, changes, inventory, rpc
from verify_mycelium_storage_startup import eventually


def _ordinary(lab, stack):
    """Damage the unrequested file in a live pack between normal updates."""
    stack.callback(lab.close)
    pool, state = lab.directory("pool"), lab.directory("state")
    episodes = {i: os.urandom(3 * BLOCK + 37) for i in (4, 9)}
    paths = {i: pool / f"{i}.bin" for i in episodes}
    for i, data in episodes.items():
        with paths[i].open("xb") as stream:
            stream.write(data)
    before = inventory(pool)
    assert len(set(before.values())) == len(episodes)
    store = lab.storage("storage", pool)
    bt = state / "b"
    args = ["serve", "--socket", bt, "--state", state, "--storage", store,
            "--allow-loopback-fixtures", "--resume-seeding"]
    routes, meta = {}, {}
    for job in "abp":
        info, wire = metainfo(episodes if job == "p" else {4: episodes[4]})
        route = _Route(stack, job, hashlib.sha1(bencode(info)).digest(), False, block_data=wire)
        routes[job] = route
        meta[job] = write_meta(state / (job + ".torrent"), info, route)
        args.extend(["--allow-tracker", route.origin])
    lab.start("bt", "monarrbt", args, lambda: rpc(bt, "status"))
    pack = routes["p"]
    original = rpc(bt, "add", job="a", metainfo=meta["a"], files=[str(paths[4])])["objects"]
    first = rpc(bt, "add_objects", job="b", metainfo=meta["b"], objects=original)
    assert first["objects"] == original
    packed = rpc(bt, "add", job="p", metainfo=meta["p"], files=[str(paths[i]) for i in (4, 9)])
    assert packed["objects"][:1] == original and len(set(packed["objects"])) == 2
    readers = [routes[k] for k in "ab"]
    for route in readers:
        route.seed(stack, bt, resume=True)
    counts = {r.job: 0 for r in readers}
    arrived, release = threading.Event(), threading.Event()

    def gate(event, received):
        if not event and not arrived.is_set():
            arrived.set()
            if not release.wait(5):
                raise AssertionError("missing damage checkpoint")

    pack.http_override = gate
    with _observe(readers, counts) as fresh, changes(pool, paths[4]) as touched:
        fresh()
        # These seeds must keep serving without any calls to the broker.
        pack.seed(stack, bt, resume=True)
        lab.stop("storage", crash=True)
        try:
            assert arrived.wait(6) and len(pack.events) == 2
            assert pack.uploaded == BLOCK  # only episode four was requested
            with paths[9].open("r+b", buffering=0) as f:
                stamp = os.fstat(f.fileno())
                assert stamp.st_nlink == 1 and f.seek(-1, os.SEEK_END) == len(episodes[9]) - 1
                assert f.write(bytes([episodes[9][-1] ^ 1])) == 1
                os.fsync(f.fileno())
            os.utime(paths[9], ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
            assert paths[9].stat().st_mtime_ns == stamp.st_mtime_ns
        finally:
            release.set()
        eventually(lambda: len(pack.events) >= 3)
        fresh()
        status = rpc(bt, "status")
        assert pack.events[2:] == [(b"stopped", BLOCK)], (
            "incorrect pack availability after ordinary refresh", pack.events[2:])
        assert not status["storage_ready"] and set(status["resume_jobs"]) == {"a", "b"}
        assert {j["job"]: j["state"] for j in status["jobs"]} == dict(a="verified", b="verified", p="held")
        assert not touched() and inventory(pool) == before
        fresh()
    outcomes = {route.job: route.finish(bt) for route in readers}
    assert all(not r.errors for r in routes.values()) and paths[4].read_bytes() == episodes[4]
    assert len(pack.events) == 3 and inventory(pool) == before
    return dict(synthetic=True, loopback=True, physical_files=2, original_inodes_preserved=True,
                unrequested_episode=9, restored_mtime=True, storage_offline=True, pack_held=True,
                updates_after_damage=0, pack_stopped=True, pack_restart_grant_withdrawn=True,
                cross_seed_reads=counts, original_jobs=outcomes)


def _exercise(lab, stack):
    stack.callback(lab.close)
    pool, state = lab.directory("pool"), lab.directory("state")
    # Only the four new, generated fixtures inside this temporary directory
    # can be changed. B and E cross-seed a single unaffected physical file.
    payload = {job: os.urandom(3 * BLOCK + 37) for job in "abcd"}
    paths = {job: pool / (job + ".bin") for job in payload}
    for job, path in paths.items():
        with path.open("xb") as out:
            out.write(payload[job])
    baseline = inventory(pool)
    store = lab.storage("storage", pool)
    bt = state / "b"
    args = ["serve", "--socket", bt, "--state", state, "--storage", store,
            "--allow-loopback-fixtures", "--resume-seeding"]
    routes, torrents = {}, {}
    for job in "abcde":
        data = payload["b" if job == "e" else job]
        info = metainfo({1: data})[0]
        route = _Route(stack, job, hashlib.sha1(bencode(info)).digest(), False, block_data=data)
        routes[job] = route
        torrents[job] = write_meta(state / (job + ".torrent"), info, route)
        args.extend(["--allow-tracker", route.origin])

    def status():
        assert not any(route.errors for route in routes.values())
        return rpc(bt, "status")

    def start():
        return lab.start("bt", "monarrbt", args, status)

    def states():
        return {row["job"]: row["state"] for row in status()["jobs"]}

    def damage(job, *, restore=False):
        assert job in ("a", "d") and inventory(pool) == baseline
        with paths[job].open("r+b", buffering=0) as file:
            assert os.fstat(file.fileno()).st_nlink == 1
            assert file.seek(-1, os.SEEK_END) == len(payload[job]) - 1
            last = payload[job][-1] ^ (0 if restore else 1)
            assert file.write(bytes([last])) == 1
            os.fsync(file.fileno())

    start()
    ids = {}
    for job, route in routes.items():
        if job == "e":
            result = rpc(bt, "add_objects", job=job, metainfo=torrents[job], objects=[ids["b"]])
        else:
            result = rpc(bt, "add", job=job, metainfo=torrents[job], files=[str(paths[job])])
        assert result["verified"]
        ids[job], = result["objects"]
        route.seed(stack, bt, resume=True)
    assert ids["e"] == ids["b"] and len(set(ids.values())) == 4
    readers = [routes["b"], routes["e"]]
    counts = {r.job: 0 for r in readers}
    a, c, d = (routes[k] for k in "acd")
    waits = {}

    def throttle(route):
        def reply(event, received):
            if not event and route.job not in waits:
                waits[route.job] = time.monotonic(), received, len(route.events)
                return 429, {"Retry-After": "8"}, b""
        return reply

    with _observe(readers, counts) as fresh, changes(pool, paths["b"], paths["c"]) as touched:
        fresh()
        # Prove these jobs worked before the last byte was changed.
        for route in (a, c, d):
            route.read(3)
        assert rpc(bt, "pack_proof", job="d")["file_count"] == 1
        for route in (a, c):
            eventually(lambda: route.events[-1] == (b"", route.uploaded))
            route.http_override = throttle(route)
        eventually(lambda: set(status()["tracker_retry_at"]) == {"a", "c"})
        deadlines = status()["tracker_retry_at"]
        rows = {row["job"]: row for row in status()["sessions"]}
        for route in (a, c):
            assert not rows[route.job]["serving"] and not rows[route.job]["authorized_endpoints"]
            assert deadlines[route.job] >= waits[route.job][1] + 60
            try:
                assert route.reader.read(1) == b""
            except ConnectionResetError:
                pass
        damage("a")
        damage("d")
        # Querying a proof must never leave an active corrupted pack marked
        # verified. Do not request its damaged piece to provoke the hold.
        rpc(bt, "pack_proof", job="d", ok=False)
        damaged_d = states()["d"]
        fresh()
        eventually(lambda: len(c.events) > waits["c"][2], seconds=80)
        elapsed = time.monotonic() - waits["c"][0]
        assert elapsed >= 60 and time.time() >= deadlines["c"]
        assert c.events[waits["c"][2]] == (b"", c.uploaded)
        c.accept(stack)
        c.read(3)
        fresh()
        eventually(lambda: time.time() > deadlines["a"] + 1 and
                   time.monotonic() - waits["a"][0] > 61)
        held = states()
        assert (damaged_d, held["a"], len(a.events) - waits["a"][2]) == ("held", "held", 0), (
            "stale availability after damage", damaged_d, held, len(a.events) - waits["a"][2])
        assert held == dict(a="held", b="verified", c="verified", d="held", e="verified")
        assert d.events[-1] == (b"stopped", d.uploaded)
        assert set(status()["resume_jobs"]) == {"b", "c", "e"}
        for route in (a, d):
            rpc(bt, "read", ok=False, job=route.job, index=0)
            rpc(bt, "recheck", ok=False, job=route.job)
        assert not touched() and inventory(pool) == baseline
        fresh()
        c.finish(bt)
    for route in readers:
        route.finish(bt)
    assert not status()["resume_jobs"]
    recorded = {job: len(r.events) for job, r in routes.items()}
    lab.stop("bt", crash=True)
    start()
    eventually(lambda: states() == held)
    # Repair in place and explicitly recheck. A repaired registration alone
    # can never resurrect the retired permission to contact a tracker.
    for job in "ad":
        damage(job, restore=True)
        assert rpc(bt, "recheck", job=job)["verified"]
    assert states() == {k: "verified" for k in routes}
    assert not status()["resume_jobs"] and not status()["network_announces"]
    assert recorded == {job: len(r.events) for job, r in routes.items()}
    assert inventory(pool) == baseline and not lab.health(store)["writers"]
    assert all(path.read_bytes() == payload[job] for job, path in paths.items())
    return dict(synthetic=True, loopback=True, physical_files=4, jobs=5,
                cross_seed_reads=counts, resumed_healthy_seconds=round(elapsed, 3),
                damaged_wait_announces_after_pause=0, damaged_proof_job_withdrawn=True,
                damaged_jobs_held_after_crash=True, original_inodes_preserved=True,
                implicit_announces_after_repair=0)


def verify(binaries):
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    with tempfile.TemporaryDirectory(prefix="mti-", dir="/tmp") as work, ExitStack() as stack:
        ordinary = _ordinary(Lab(Path(work).resolve(), binaries), stack)
    with tempfile.TemporaryDirectory(prefix="mti-", dir="/tmp") as work, ExitStack() as stack:
        evidence = _exercise(Lab(Path(work).resolve(), binaries), stack)
    evidence["ordinary_refresh"] = ordinary
    return evidence


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", required=True, type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    print(json.dumps(verify(args.bin_dir.resolve(strict=True)), sort_keys=True))
