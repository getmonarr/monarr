#!/usr/bin/env python3
"""Verify all six local service startup orders, individual crashes and shared reads."""
import argparse
import base64
from contextlib import ExitStack
import hashlib
import itertools
import json
import os
from pathlib import Path
import signal
import tempfile

from mycelium_service_pool import _Route
from mycelium_timer_seeds import _observe
from verify_mycelium_standalone import BLOCK, MARKER, Lab, bencode, changes, identity, inventory, rpc, sha
from verify_mycelium_storage_startup import eventually, health


PRODUCTS = ("myceliumd", "monarrbt", "monarr")


def exercise(lab, order, stack, *, tracker_recovery=False):
    stack.callback(lab.close)
    pool, library = lab.directory("pool"), lab.directory("pool/library")
    original, alias = pool / "original.bin", library / "feature.mkv"
    data = os.urandom(3 * BLOCK + 42)
    with original.open("xb") as file:
        file.write(data)
    inode = identity(original)
    store = lab.storage("owner", pool)
    marker = (pool / MARKER).read_bytes()
    changed = stack.enter_context(changes(pool, library, original))
    obj = lab.cli("monarr-storaged", "--socket", store, "adopt", "fixture:original", original)
    oid, digest = obj["object_id"], sha(data)
    assert obj["sha256"] == digest and (obj["device"], obj["inode"]) == inode
    pool_id = health(store)["pool_id"]

    member = lab.directory("myceliumd") / "m"
    state = lab.directory("monarrbt")
    bt = state / "b"
    pieces = b"".join(hashlib.sha1(data[i:i + BLOCK]).digest() for i in range(0, len(data), BLOCK))
    info = {"private": 1, "name": original.name, "length": len(data), "pieces": pieces, "piece length": BLOCK}
    info_hash = hashlib.sha1(bencode(info)).digest()
    routes = [_Route(stack, job, info_hash, False, block_data=data) for job in ("a", "b")]
    bt_args = ["serve", "--state", state, "--socket", bt, "--storage", store, "--mycelium", member,
               "--allow-loopback-fixtures", "--resume-seeding"]
    for route in routes:
        bt_args.extend(["--allow-tracker", route.origin])
    binding = None

    def interrupt(name):
        process = lab.active[name]
        assert process.poll() is None
        lab.stop(name, crash=True)
        assert process.returncode == -signal.SIGKILL

    def launch(product):
        nonlocal binding
        if product == "myceliumd":
            assert lab.myc(product, store) == member
            if binding is None:
                rpc(member, "bind", ok=False, object_id=oid, sha256="0" * 64)
                assert rpc(member, "status")["binding_count"] == 0
                binding = rpc(member, "bind", object_id=oid, sha256=digest)["binding"]
                assert binding["verified"] and binding["local_only"] and binding["object_id"] == oid
            else:
                assert rpc(member, "bind", object_id=oid, sha256=digest)["reused"]
        elif product == "monarrbt":
            status = lab.start(product, product, bt_args, lambda: rpc(bt, "status"))
            assert status["storage_ready"] and status["storage_pool_id"] == pool_id
            if not status["jobs"]:
                assert not status["network_announces"] and not status["resume_jobs"]
                for route in routes:
                    meta = state / f"{route.job}.torrent"
                    with meta.open("xb") as file:
                        file.write(bencode({"announce": route.origin + "/announce", "info": info}))
                    added = rpc(bt, "add_objects", job=route.job, metainfo=str(meta), objects=[oid])
                    assert added["verified"] and added["objects"] == [oid]
        else:
            assert product == "monarr"
            env = dict(MONARR_STORAGE_SOCKET=str(store), MONARR_MYCELIUM_SOCKET=str(member),
                       MONARR_BT_SOCKET=str(bt), MONARR_ECOSYSTEM_LIBRARY=str(library))
            # A local-only profile has no ID until its first launch.
            if binding:
                env["MONARR_MYCELIUM_PROFILE_ID"] = binding["public_key"]
            lab.start(product, product, ["--config", lab.config, "serve"], lambda: lab.mon("status"), env)

    def check_services():
        assert all(proc.poll() is None for proc in lab.active.values())
        myc_up, bt_up, mon_up = (name in lab.active for name in PRODUCTS)
        if myc_up:
            status = rpc(member, "status")
            assert status["profile_id"] == binding["public_key"] and status["binding_count"] == 1
            assert status["storage_pool_id"] == pool_id and status["local_only"]
            result = rpc(member, "read", id=binding["id"], offset=15, length=BLOCK)
            assert base64.b64decode(result["data_base64"], validate=True) == data[15:15 + BLOCK]
        if bt_up:
            assert {j["job"] for j in rpc(bt, "status")["jobs"]} == {"a", "b"}
            rows = rpc(bt, "bindings", ok=myc_up)
            if myc_up:
                assert [b["object_id"] for b in rows["bindings"]] == [oid]
                proof = rpc(bt, "mycelium_piece", id=binding["id"], offset=15, length=BLOCK)
                assert proof["range_verified"] and proof["sha256"] == sha(data[15:15 + BLOCK])
        if mon_up:
            status = lab.mon("status")
            assert status["ready"] and status["storage_ready"] and not status["embedded_swarm"]
            assert status["shared_pool"] is (True if myc_up and bt_up else None)
            assert status["mycelium_ready"] is myc_up and status["monarrbt_ready"] is bt_up
            rows = lab.mon("bindings", ok=myc_up)
            if myc_up:
                assert [b["id"] for b in rows["bindings"]] == [binding["id"]]
            jobs = lab.mon("jobs", ok=bt_up)
            if bt_up:
                assert {j["job"] for j in jobs["jobs"]} == {"a", "b"}

    # No product is bootstrapped ahead of its turn. The first client must
    # tolerate missing endpoints, then discover them without being restarted.
    for product in order:
        launch(product)
        check_services()
        counts = health(store)
        readers = int("myceliumd" in lab.active) + 2 * int("monarrbt" in lab.active)
        assert (counts["objects"], counts["bindings"], counts["writers"]) == (1, 1 + readers, 0)
        assert not changed() and inventory(pool) == {original: inode}
    lab.cli("monarr-storaged", "--socket", store, "detach", "fixture:original")
    command = ["import", binding["id"], "--name", alias.name, "--title", "Coexistence"]
    assert lab.mon(*command)["preview"] and not changed()
    imported = lab.mon(*command, "--execute")
    assert imported["created"] and imported["method"] == "hardlink"
    assert not changed(link=(original, alias))
    expected = health(store)
    assert expected["pool_id"] == pool_id
    assert (expected["objects"], expected["bindings"], expected["writers"]) == (1, 4, 0)

    def verify():
        assert inventory(pool) == {original: inode, alias: inode} and original.stat().st_nlink == 2
        assert original.read_bytes() == data and (pool / MARKER).read_bytes() == marker
        assert not changed(), "unexpected namespace change or payload write"
        if "owner" in lab.active:
            assert health(store) == expected

    def integrated():
        check_services()
        assert lab.mon("library", imported["file_id"])["verified"]
        assert not lab.mon(*command, "--execute")["created"]
        assert lab.mon("offer", imported["file_id"], "--execute")["binding"]["id"] == binding["id"]
        assert rpc(member, "inspect", id=binding["id"])["binding"] == dict(binding, bindings=4)
        verify()

    integrated()
    reads = {"a": 0, "b": 0}
    during = {}
    with ExitStack() as live:
        for route in routes:
            route.seed(live, bt, resume=True)
        old_ids = {r.peer_id for r in routes}
        assert len(old_ids) == 2 and len({r.port for r in routes}) == 2
        assert rpc(bt, "status")["resume_jobs"] == ["a", "b"]
        with _observe(routes, reads) as fresh:
            for name in ("monarr", "myceliumd", "owner"):
                interrupt(name)
                before = fresh()
                if name == "owner":
                    assert not lab.mon("status")["storage_ready"]
                    lab.mon(*command, "--execute", ok=False)
                else:
                    check_services()
                    if name == "myceliumd":
                        lab.mon(*command, "--execute", ok=False)
                        assert lab.mon("library", imported["file_id"])["verified"]
                verify()
                after = fresh()
                # Both the first and the last request began after the crash.
                during[name] = {job: 1 + after[job] - before[job] for job in reads}
                if name == "owner":
                    assert lab.storage(name, pool) == store
                else:
                    launch(name)
                integrated()
                fresh()
        eventually(lambda: all(r.events[-1] == (b"", r.uploaded) for r in routes))
        assert all(not r.errors for r in routes)
        interrupt("monarrbt")

    # BT cannot serve while dead. Its two saved opt-ins must recover
    # without issuing another seed command or touching the other processes.
    check_services()
    assert lab.mon("library", imported["file_id"])["verified"]
    verify()
    for route in routes:
        route.events.clear()
        route.uploaded = 0
    launch("monarrbt")
    for route in routes:
        route.accept(stack)
        assert route.peer_id not in old_ids
    assert len({r.peer_id for r in routes}) == len({r.port for r in routes}) == 2
    routes[1].read(1)
    with _observe(routes, reads):
        integrated()
    eventually(lambda: all(r.events[-1] == (b"", r.uploaded) for r in routes))
    jobs = {r.job: r.finish(bt) for r in routes}
    assert jobs["b"]["wire_bytes"] - jobs["a"]["wire_bytes"] == BLOCK
    status = rpc(bt, "status")
    assert not status["resume_jobs"] and not status["sessions"] and not status["network_announces"]
    extra = {}
    if tracker_recovery:
        from mycelium_tracker_wait import exercise_recovery
        extra["tracker_recovery"] = exercise_recovery(bt, routes, interrupt, launch, integrated)
    for product in reversed(order):
        lab.stop(product)
    verify()
    return dict(order=order, reads_during_outages=during, resumed_jobs=jobs,
                fresh_tracker_identities=2, physical_files=1, names=2, bindings=4,
                original_inode_preserved=True, writers=0, unexpected_pool_changes=0, **extra)


def verified_programs(out_dir, pin):
    from release import mycelium_bundle as release

    evidence = release.bundle("verify", release.VERSION, out_dir, manifest_sha256=pin)
    root = out_dir / evidence["release"]
    programs = {}
    for name, relative in release.PROGRAMS.items():
        path = root / relative
        checksum, before = release.fingerprint(path, packaged=True)
        if checksum != evidence["executable_sha256"][name]:
            raise RuntimeError("Program changed after verification")
        programs[name] = path, before

    def executable(name):
        path, before = programs[name]
        if path.resolve(strict=True) != path or release.stamp(path.lstat()) != before:
            raise RuntimeError("Program changed during rehearsal")
        return path

    return executable, evidence


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    sources = parser.add_mutually_exclusive_group(required=True)
    sources.add_argument("--bin-dir", type=Path)
    sources.add_argument("--bundle-dir", type=Path)
    parser.add_argument("--manifest-sha256")
    parser.add_argument("--trust-local-binaries", action="store_true",
                        help="Allow execution from independently verified product directories")
    parser.add_argument("--tracker-recovery", action="store_true",
                        help="Also test two real tracker delays, automatic restart and opt-out once (about two minutes)")
    parser.add_argument("--season-pack", action="store_true",
                        help="Also check v1, v2 and hybrid season packs on the same verified programs")
    parser.add_argument("--tracker-integrity", action="store_true",
                        help="Check live recovery with healthy and damaged disposable fixtures (about one minute)")
    args = parser.parse_args()
    os.umask(0o077)
    evidence = {}
    if args.bundle_dir is not None:
        if not (args.manifest_sha256 and args.trust_local_binaries):
            parser.error("Supply the saved --manifest-sha256 and --trust-local-binaries for trusted packages")
        binaries, evidence = verified_programs(args.bundle_dir, args.manifest_sha256)
    else:
        if args.manifest_sha256 or args.trust_local_binaries:
            parser.error("Package options require --bundle-dir")
        binaries = args.bin_dir.resolve(strict=True)
    records = []
    for order in itertools.permutations(PRODUCTS):
        with tempfile.TemporaryDirectory(prefix="mco-", dir="/tmp") as tmp, ExitStack() as cleanup:
            records.append(exercise(Lab(Path(tmp).resolve(), binaries), order, cleanup,
                                    tracker_recovery=args.tracker_recovery and order == PRODUCTS))
    result = dict(synthetic=True, loopback=True, separate_hosts=False, orders=records)
    if args.tracker_recovery:
        result["tracker_recovery"] = records[0].pop("tracker_recovery")
    if args.season_pack:
        from verify_mycelium_season_pack import verify as verify_season
        result["season_pack"] = verify_season(binaries)
    if args.tracker_integrity:
        from verify_mycelium_tracker_integrity import verify as verify_integrity
        result["tracker_integrity"] = verify_integrity(binaries)
    if evidence:
        if verified_programs(args.bundle_dir, args.manifest_sha256)[1] != evidence:
            raise RuntimeError("Package set changed during rehearsal")
        result["bundle"] = evidence
    print(json.dumps(result, sort_keys=True))
