#!/usr/bin/env python3
"""Rehearse a broker upgrade on a generated, isolated season and local trackers."""
import argparse
from contextlib import closing, ExitStack
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile

from audit_mycelium_protections import compare
from mycelium_service_pool import _Route
from mycelium_timer_seeds import _observe
from release import mycelium_bundle as release
from verify_mycelium_coexistence import verified_programs
from verify_mycelium_season_pack import metainfo, write_meta
from verify_mycelium_standalone import BLOCK, MARKER, Lab, bencode, changes, inventory, rpc, sha


def _record(db, version):
    with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
        conn.execute("BEGIN")
        assert conn.execute("PRAGMA user_version").fetchone() == (version,)
        if version == 4:
            (seal,), = conn.execute("SELECT protection_seal FROM pool")
            assert isinstance(seal, bytes) and len(seal) == 32
        return list(conn.execute("SELECT size,tag FROM protected_files ORDER BY size,tag"))


def _exercise(lab, stack):
    stack.callback(lab.close)
    origin, member = lab.directory("source"), lab.directory("member")
    state, owner = lab.directory("bt"), lab.directory("storage")
    bt, store, db = state / "b", owner / "s", owner / "payload.db"
    library = lab.directory("member/library")
    material = {n: os.urandom(3 * BLOCK + n) for n in (4, 6, 9)}
    episode = member / "4.mkv"
    episode.write_bytes(material[4])
    source = lab.storage("source-store", origin)
    sender = lab.myc("sender", source)
    cmd = ["season"]
    for n, data in material.items():
        path = origin / f"{n}.mkv"
        with path.open("xb") as output:
            output.write(data)
        obj = lab.cli("monarr-storaged", "--socket", source, "adopt", f"source:{n}", path)
        row = rpc(sender, "bind", object_id=obj["object_id"], sha256=sha(data))["binding"]
        cmd.extend(["--file", row["id"] + ":" + sha(data)])
    serve = ["--state", owner, "--root", member, "--socket", store, "--allow-writes"]

    def launch(program="monarr-storaged"):
        return lab.start("owner", program, serve, lambda: lab.health(store))

    initial = launch("legacy")
    pool = initial["pool_id"]
    receiver = lab.myc("receiver", store, sender)
    info, data = metainfo({4: material[4]})
    routes = [_Route(stack, job, hashlib.sha1(bencode(info)).digest(), False, block_data=data)
              for job in "ab"]
    args = ["serve", "--state", state, "--socket", bt, "--storage", store, "--allow-loopback-fixtures"]
    for route in routes:
        args.extend(["--allow-tracker", route.origin])
    lab.start("bt", "monarrbt", args, lambda: rpc(bt, "status"))
    for route in routes:
        meta = write_meta(state / f"{route.job}.torrent", info, route)
        assert rpc(bt, "add", job=route.job, metainfo=meta, files=[str(episode)])["verified"]
        route.seed(stack, bt)
    lab.household(store, receiver, bt, library)
    counts = {r.job: 0 for r in routes}
    marker = member / MARKER
    seal = ["monarr-storaged", "--socket", store, "seal-v3"]
    with _observe(routes, counts) as fresh:
        fresh()
        first = lab.mon(*cmd, "--execute", "--max-blocks", "1")
        assert not first["complete"] and first["received_bytes"] == BLOCK
        baseline = inventory(member)
        partial, = set(baseline) - {episode}
        assert len(set(baseline.values())) == 2 and partial.read_bytes() == material[6][:BLOCK]
        # Here the v3 source and all intended rows are independently known
        # from test setup. Capture a metadata-only reference at that point.
        records = _record(db, 3)
        assert [size for size, _ in records] == [len(material[6]), len(material[9])]
        snapshot = lab.base / "known-v3.db"
        with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
            with closing(sqlite3.connect(snapshot)) as backup:
                conn.backup(backup)
        enrolled = marker.read_bytes()
        assert enrolled[:32] == pool.encode()
        lab.stop("owner", crash=True)
        fresh()
        held = launch()
        assert held["pool_id"] == pool and not held["allow_writes"]
        assert held["write_hold"] == "legacy_protections"
        with changes(member, library, episode, partial) as touched:
            lab.mon(*cmd, "--execute", ok=False)
            other = ("0" if pool[0] != "0" else "1") + pool[1:]
            lab.cli(*seal, other, ok=False)
            assert _record(db, 3) == records and marker.read_bytes() == enrolled
            assert not touched() and inventory(member) == baseline
        fresh()
        comparison = compare(db, snapshot, pool)
        assert comparison["matching_protected_rows"] == 2 and not comparison["upgrade_executed"]
        approved = lab.cli(*seal, pool)
        assert approved["allow_writes"] and approved["pool_id"] == pool
        lab.cli(*seal, pool, ok=False)
        sealed = marker.read_bytes()
        assert sealed != enrolled and sealed[:32] == enrolled[:32]
        assert _record(db, 4) == records
        lab.stop("owner", crash=True)
        fresh()
        old = subprocess.run([lab.executable("legacy"), *serve], cwd=lab.base, env=lab.env,
                             stdin=subprocess.DEVNULL, capture_output=True, timeout=10)
        assert old.returncode != 0 and b"unsupported storage journal version" in old.stderr
        # The old owner may close SQLite's last WAL connection. Let the
        # current owner reopen it before the read-only observer connects.
        reopened = launch()
        assert _record(db, 4) == records and marker.read_bytes() == sealed
        assert reopened["allow_writes"] and reopened["pool_id"] == pool
        resumed = lab.mon(*cmd, "--execute", "--max-blocks", "1")
        assert resumed["received_bytes"] == BLOCK and not resumed["complete"]
        assert partial.read_bytes() == material[6][:2 * BLOCK] and inventory(member) == baseline
        fresh()
        # Deliberately lose one *future* episode's metadata in our stopped
        # disposable journal. Preserve the generation and every payload inode.
        lab.stop("owner", crash=True)
        generation = marker.read_bytes()
        assert _record(db, 4) == records and db.resolve().parent == owner
        with closing(sqlite3.connect(db.as_uri() + "?mode=rw", uri=True)) as conn, conn:
            assert conn.execute("DELETE FROM protected_files WHERE size=? AND tag=?", records[1]).rowcount == 1
        assert _record(db, 4) == records[:1] and marker.read_bytes() == generation
        fresh()
        damaged = launch()
        assert damaged["pool_id"] == pool and not damaged["allow_writes"]
        assert damaged["write_hold"] == "protection_integrity"
        with changes(member, library, episode, partial) as touched:
            lab.cli(*seal, pool, ok=False)
            lab.mon(*cmd, "--execute", ok=False)
            assert inventory(member) == baseline and partial.read_bytes() == material[6][:2 * BLOCK]
            assert marker.read_bytes() == generation and _record(db, 4) == records[:1]
            assert not touched()
        fresh()
    original_jobs = {r.job: r.finish(bt) for r in routes}
    assert inventory(member) == baseline and episode.read_bytes() == material[4]
    return dict(synthetic=True, loopback=True, journal_from=3, journal_to=4,
                protected_before=len(records), legacy_writes_refused=True, wrong_pool_refused=True,
                prior_snapshot=comparison, downgrade_refused=True,
                replay_refused=True, allocation_marker_advanced=True, restarted_writable=True,
                partial_before=first["received_bytes"], resumed_bytes=resumed["received_bytes"],
                original_inodes_preserved=True, frozen_at=partial.stat().st_size, pool_files=2,
                lost_rows=1, damaged_marker_unchanged=True, damaged_writes_refused=True,
                damaged_reseal_refused=True, hold=damaged["write_hold"],
                original_jobs=original_jobs, cross_seed_reads=counts)


def verify(bundle, pin, legacy, legacy_pin):
    if not __debug__:
        raise RuntimeError("Run with assertions enabled")
    current, current_proof = verified_programs(bundle, pin)
    old_digest, old_stat = release.fingerprint(legacy)
    if old_digest != legacy_pin or old_digest == current_proof["executable_sha256"]["monarr-storaged"]:
        raise ValueError("A distinct, trusted v3 broker is required")

    def program(name):
        if name != "legacy":
            return current(name)
        if release.stamp(legacy.lstat()) != old_stat:
            raise ValueError("Legacy program changed")
        return legacy

    with tempfile.TemporaryDirectory(prefix="mjr-", dir="/tmp") as work, ExitStack() as stack:
        result = _exercise(Lab(Path(work).resolve(), program), stack)
    assert verified_programs(bundle, pin)[1] == current_proof
    assert release.fingerprint(legacy) == (old_digest, old_stat)
    return dict(result, manifest_sha256=pin, legacy_executable_sha256=old_digest)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--bundle-dir", type=Path, required=True)
    parser.add_argument("--manifest-sha256", required=True)
    parser.add_argument("--legacy-broker", type=Path, required=True)
    parser.add_argument("--legacy-sha256", required=True)
    parser.add_argument("--trust-local-binaries", action="store_true", required=True)
    args = parser.parse_args()
    os.umask(0o077)
    print(json.dumps(verify(args.bundle_dir, args.manifest_sha256, args.legacy_broker.resolve(strict=True),
                            args.legacy_sha256), sort_keys=True))
