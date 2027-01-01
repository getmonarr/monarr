"""Measure owner startup and prove two different storage outage scenarios locally."""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import tempfile
import time

from mycelium_service_pool import _Route
from mycelium_timer_seeds import _observe
from verify_mycelium_standalone import (
    BLOCK, MARKER, Lab, audit_pool, bencode, changes, identity, inventory, rpc, sha,
)


def health(socket_path):
    # Probe the live protocol directly. Starting a second debug executable
    # would also measure its loader and could mask a slow first response.
    request = b'{"protocol":1,"request":{"op":"health"}}'
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(5)
        client.connect(str(socket_path))
        client.sendall(struct.pack(">II", len(request), 0) + request)
        with client.makefile("rb") as stream:
            size, data = struct.unpack(">II", stream.read(8))
            assert 0 < size <= 16384 and not data
            response = json.loads(stream.read(size))
    assert response.pop("result") == "health" and response["protocol"] == 1
    return response


def launch_owner(lab, store, pool):
    state = store.parent
    log = state / "startup.log"
    assert "owner" not in lab.active
    args = ["--socket", store, "--root", pool, "--state", state, "--startup-timing"]
    with log.open("wb") as out:
        launch = time.monotonic_ns()
        owner = subprocess.Popen([lab.bin / "monarr-storaged", *args],
                                 cwd=lab.base, env=lab.env, stdout=out, stderr=out)
    lab.active["owner"] = owner
    while True:
        assert owner.poll() is None, "storage exited during startup"
        assert time.monotonic_ns() - launch < 120 * 10**9, "no listening report within 120s"
        try:
            timing = json.loads(log.read_bytes())
            break
        except json.JSONDecodeError:
            time.sleep(.005)
    observed = time.monotonic_ns()
    assert timing.pop("event") == "storage_listening"
    assert set(timing) == {"main_to_listen_us", "store_open_us", "parse_us"}
    assert all(type(v) is int and v >= 0 for v in timing.values())
    assert timing["main_to_listen_us"] >= timing["parse_us"] + timing["store_open_us"]
    reply = health(store)
    ready = time.monotonic_ns()
    assert not reply["allow_writes"] and not reply.get("write_hold")
    timing["launch_to_observed_log_us"] = (observed - launch) // 1000
    timing["launch_to_health_us"] = (ready - launch) // 1000
    assert timing["launch_to_health_us"] >= timing["main_to_listen_us"]
    return reply, timing


def eventually(check, seconds=12):
    deadline = time.monotonic() + seconds
    while not check():
        assert time.monotonic() < deadline, "expected transition did not occur"
        time.sleep(.05)


def run(lab, delay, stack):
    pool = lab.directory("pool")
    library = lab.directory("pool/library")
    payload = pool / "original.bin"
    data = bytes((i * 29 + i // BLOCK) % 256 for i in range(3 * BLOCK + 42))
    with payload.open("xb") as f:
        f.write(data)
    original = identity(payload)
    store = lab.directory("owner") / "s"
    empty, first_launch = launch_owner(lab, store, pool)
    assert empty["objects"] == 0
    marker = (pool / MARKER).read_bytes()
    base_receipt = lab.cli("monarr-storaged", "--socket", store, "adopt", "fixture:startup", payload)
    obj = base_receipt["object_id"]
    myc = lab.myc("member", store)
    bound = rpc(myc, "bind", object_id=obj, sha256=sha(data))["binding"]
    assert bound["verified"] and bound["local_only"]
    pieces = b"".join(hashlib.sha1(data[i:i + BLOCK]).digest() for i in range(0, len(data), BLOCK))
    info = {"private": 1, "name": payload.name, "length": len(data), "piece length": BLOCK, "pieces": pieces}
    info_hash = hashlib.sha1(bencode(info)).digest()
    routes = [_Route(stack, job, info_hash, False, block_data=data) for job in ("a", "b")]
    state = lab.directory("bt")
    bt = state / "b"
    args = ["serve", "--state", state, "--socket", bt, "--storage", store, "--mycelium", myc,
            "--allow-loopback-fixtures", "--resume-seeding"]
    for route in routes:
        args.extend(["--allow-tracker", route.origin])

    def boot():
        return lab.start("bt", "monarrbt", args, lambda: rpc(bt, "status"))

    assert not boot()["sessions"]
    for route in routes:
        meta = state / f"{route.job}.torrent"
        with meta.open("xb") as f:
            f.write(bencode({"announce": route.origin + "/announce", "info": info}))
        added = rpc(bt, "add_objects", job=route.job, metainfo=str(meta), objects=[obj])
        assert added["verified"] and added["objects"] == [obj]
    # All three independent readers exist before releasing the fixture's slot.
    assert health(store)["bindings"] == 4
    lab.cli("monarr-storaged", "--socket", store, "detach", "fixture:startup")
    assert health(store)["bindings"] == 3
    lab.household(store, myc, bt, library)
    alias = library / "original.bin"
    import_args = ["import", bound["id"], "--name", alias.name, "--title", "Storage startup", "--execute"]
    with changes(payload, library) as mutation:
        imported = lab.mon(*import_args)
        assert imported["created"] and imported["method"] == "hardlink"
        assert not mutation(link=(payload, alias))
    names = {alias: original, payload: original}
    expected = health(store)
    assert (expected["objects"], expected["bindings"], expected["writers"]) == (1, 4, 0)
    assert expected["pool_id"] == empty["pool_id"]
    baseline = lab.base / "inventory.json"
    audit_pool(pool, baseline)
    changed = stack.enter_context(changes(pool, library, payload))

    def verify():
        assert inventory(pool) == names and payload.stat().st_nlink == 2
        assert payload.read_bytes() == data and (pool / MARKER).read_bytes() == marker
        assert not changed(), "payload or namespace changed during recovery"

    def hold(check):
        start = time.monotonic()
        while time.monotonic() - start < delay:
            check()
            verify()
            time.sleep(.15)
        check()
        return round(time.monotonic() - start, 3)

    verify()
    with ExitStack() as live:
        for route in routes:
            route.seed(live, bt, resume=True)
        assert rpc(bt, "status")["resume_jobs"] == ["a", "b"]
        previous = {r.job: r.peer_id for r in routes}
        assert len(set(previous.values())) == 2
        counts = dict(a=0, b=0)
        with _observe(routes, counts) as fresh:
            lab.stop("owner", crash=True)
            before = fresh()
            before_events = {r.job: len(r.events) for r in routes}
            assert not lab.mon("status")["storage_ready"]
            lab.mon(*import_args, ok=False)
            offline_duration = hold(fresh)
            after = fresh()
            offline_reads = {job: after[job] - before[job] for job in before}
            assert min(offline_reads.values()) >= 4
            offline_periodic = {r.job: len(r.events) - before_events[r.job] for r in routes}
            assert min(offline_periodic.values()) >= 1
            assert all(r.events[-1][0] == b"" and r.events[-1][1] > 0 for r in routes)
            restored, pinned_launch = launch_owner(lab, store, pool)
            assert restored == expected and lab.mon("status")["shared_pool"]
            assert all(v > after[k] for k, v in fresh().items())
        assert all(not r.errors and len(r.events) > 1 for r in routes)
        # Simulate a complete loss of the two processes. The tracker sockets,
        # Monarr, Mycelium, their authorizations and the pool stay in place.
        lab.stop("bt", crash=True)
        lab.stop("owner", crash=True)
    for route in routes:
        assert not route.errors and route.events[0] == (b"started", 0)
        route.events.clear()
        route.uploaded = 0
    boot()

    def waiting():
        status = rpc(bt, "status")
        assert not status["storage_ready"] and not status["network_announces"] and not status["sessions"]
        assert status["resume_jobs"] == ["a", "b"] and status["storage_pool_id"] == expected["pool_id"]
        assert all(not r.events and not r.errors for r in routes)
        return status["waiting_for_storage"] == ["a", "b"]

    eventually(waiting)
    assert lab.mon("jobs")["waiting_for_storage"] == ["a", "b"]

    def held():
        assert waiting(), "saved grants did not stay available for recovery"

    cold_wait = hold(held)
    assert not lab.mon("status")["storage_ready"]
    returned, cold_launch = launch_owner(lab, store, pool)
    assert returned == expected
    available = time.monotonic()
    for route in routes:
        route.peer.settimeout(15)
        route.accept(stack)
        assert route.peer_id not in previous.values() and route.events[0] == (b"started", 0)
    recovery_seconds = round(time.monotonic() - available, 3)
    assert len({r.peer_id for r in routes}) == 2
    assert len({r.port for r in routes}) == 2
    routes[1].read(1)
    reads = dict(a=0, b=0)
    with _observe(routes, reads) as fresh:
        for _ in range(4):
            fresh()
        assert lab.mon("status")["shared_pool"]
        assert rpc(myc, "inspect", id=bound["id"])["binding"]["object_id"] == obj
        assert lab.mon("library", imported["file_id"])["verified"]
        assert not lab.mon(*import_args)["created"]
        jobs = lab.mon("jobs")
        assert jobs["network_announces"] and jobs["waiting_for_storage"] == [] and not jobs["resume_failures"]
        assert len(jobs["sessions"]) == 2 and all(s["serving"] for s in jobs["sessions"])
        verify()
    eventually(lambda: all(r.events[-1] == (b"", r.uploaded) for r in routes))
    final = {r.job: r.finish(bt) for r in routes}
    assert final["b"]["wire_bytes"] - final["a"]["wire_bytes"] == BLOCK
    assert all(route["periodic"] >= 1 for route in final.values())
    lab.stop("bt")
    quiet = boot()
    assert not quiet["sessions"] and not quiet["resume_jobs"] and not quiet["waiting_for_storage"]
    assert health(store) == expected
    verify()
    audit_pool(pool, baseline, compare=True)
    verify()
    assert all(r.events[-1][0] == b"stopped" and not r.errors for r in routes)
    return dict(synthetic=True, loopback=True, separate_hosts=False, processes=4,
                first_launch=first_launch, pinned_launch=pinned_launch, cold_launch=cold_launch,
                outage_seconds=offline_duration, verified_reads_while_offline=offline_reads,
                periodic_while_offline=offline_periodic, waiting_seconds=cold_wait, premature_announces=0,
                health_to_both_peer_reads_seconds=recovery_seconds, fresh_tracker_identities=2,
                jobs=final, bindings=expected["bindings"], physical_files=1, names=2, writers=0,
                post_recovery_reads=reads, pool_changes=0, import_replayed=True,
                verified_profile_binding=True, restart_grants_after_unseed=0)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("verification requires Python assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--delay-seconds", type=int, default=70,
                        help="Time to withhold the owner in each of two phases (default 70s each)")
    args = parser.parse_args()
    if args.delay_seconds < 2:
        parser.error("allow at least two seconds per phase")
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="myboot-", dir="/tmp") as tmp, ExitStack() as stack:
        lab = Lab(Path(tmp).resolve(), args.bin_dir.resolve(strict=True))
        try:
            report = run(lab, args.delay_seconds, stack)
            print(json.dumps(report, sort_keys=True))
        finally:
            lab.close()
