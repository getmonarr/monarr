#!/usr/bin/env python3
"""Verify the Fly rehearsal's real tracker fixture locally with a disposable payload."""
import argparse
import json
import os
from pathlib import Path
import tempfile
import time

from verify_mycelium_fly import tracker_evidence
from verify_mycelium_standalone import BLOCK, Lab, changes, inventory, rpc, sha


def exercise(lab):
    pool, meta, state, storage = (lab.directory(name) for name in ("pool", "meta", "bt", "store"))
    sample = pool / "test.bin"
    data = os.urandom(64 * BLOCK)
    with sample.open("xb") as out:
        out.write(data)
    original = inventory(pool)
    store, sock = storage / "s", state / "b"

    def broker():
        return lab.start("storage", "monarr-storaged", ["--state", storage, "--root", pool,
                         "--allow-writes", "--socket", store], lambda: lab.health(store))["pool_id"]

    def log():
        return [json.loads(line) for line in (lab.base / "fixture.log").read_text().splitlines()]

    def wait(event, count):
        deadline = time.monotonic() + (85 if event == "periodic" else 12)
        while time.monotonic() < deadline:
            rows = log()
            assert not any(r.get("event") == "rejected" for r in rows), rows[1:]
            assert lab.active["fixture"].poll() is None
            if sum(r.get("event") == event for r in rows) >= count:
                return
            time.sleep(.1)
        raise AssertionError((event, count, log()[1:]))

    def start_record():
        rows = log()
        assert rows
        return rows[0]

    def jobs(*args):
        return lab.cli("monarrbt", "--socket", sock, *args)

    def ready(expected):
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            status = jobs("status")
            if {s["job"]: s["announces"] for s in status["sessions"]} == expected:
                return status
            time.sleep(.1)
        raise AssertionError("MonarrBT did not acknowledge the expected tracker replies")

    pool_id = broker()
    origins = lab.start("fixture", "examples/lab_tracker", [sample, meta, "--outage-check"],
                        start_record)
    args = ["serve", "--storage", store, "--socket", sock, "--state", state,
            "--allow-loopback-fixtures", "--allow-tracker", origins["a"], "--allow-tracker", origins["b"]]
    lab.start("bt", "monarrbt", args, lambda: rpc(sock, "status"))
    with changes(pool, sample) as touched:
        obj = rpc(sock, "add", job="A", metainfo=str(meta / "A.torrent"), files=[str(sample)])["objects"]
        assert len(obj) == 1
        assert rpc(sock, "add_objects", job="B", metainfo=str(meta / "B.torrent"), objects=obj)["objects"] == obj
        for name in ("A", "B"):
            result = rpc(sock, "seed", job=name, tracker=origins[name.lower()], listen="127.0.0.1:0",
                         resume_on_restart=name == "B")
            assert not result["replayed"]
        wait("verified", 2)
        lab.stop("storage", crash=True)
        (meta / "broker_down").touch(exist_ok=False)
        wait("broker_down", 2)
        reads = [jobs("piece", name, "0") for name in ("A", "B")]
        assert broker() == pool_id
        (meta / "broker_recovered").touch(exist_ok=False)
        wait("broker_recovered", 2)
        reads.extend(jobs("piece", name, "0") for name in ("A", "B"))
        wait("periodic", 2)
        ready({"A": 2, "B": 2})
        a = jobs("unseed", "A")
        assert a["tracker_acknowledged"] and a["uploaded"] == 3 * BLOCK
        lab.stop("bt", crash=True)
        lab.start("bt", "monarrbt", args + ["--resume-seeding"], lambda: rpc(sock, "status"))
        wait("verified", 3)
        wait("periodic", 3)
        boot = ready({"B": 2})
        b = jobs("unseed", "B")
        assert b["tracker_acknowledged"] and b["uploaded"] == BLOCK
        wait("stopped", 2)
        final = jobs("status")
        proofs, updates = tracker_evidence([*log(), *reads, a, boot, b, final], pool_id)
        expected = [sha(data[i:i+BLOCK]) for i in range(0, 3 * BLOCK, BLOCK)]
        assert proofs["A"] == proofs["B"] == expected
        health = lab.health(store)
        assert health["objects"] == 1 and not health["writers"]
        assert not touched() and original == inventory(pool) and sample.read_bytes() == data
    return dict(synthetic=True, separate_hosts=False, live_tracker=False, loopback=True,
                tracker_updates=updates, acknowledged_stops=[a["uploaded"], b["uploaded"]],
                resumed_jobs=["B"], verified_cli_reads=len(reads), outage_reads=2, recovery_reads=2, original_inode_preserved=True,
                physical_files=1, observed_payload_changes=0)


def verify(binaries):
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    with tempfile.TemporaryDirectory(prefix="mytrack-", dir="/tmp") as tmp:
        lab = Lab(Path(tmp).resolve(), binaries)
        try:
            return exercise(lab)
        finally:
            lab.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", required=True, type=Path)
    os.umask(0o077)
    print(json.dumps(verify(parser.parse_args().bin_dir.resolve(strict=True)), sort_keys=True))
