#!/usr/bin/env python3
"""Exercise source loss across independent local pools using isolated TLS pairs.

The default models 25 members in small batches on a single Unix host. Each
outbound relationship has a separate profile on the replacement's one broker.
These synthetic identities establish no membership or reward entitlement.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import json
import os
import tempfile

from verify_mycelium_fly import isolated_endpoint
from verify_mycelium_standalone import BLOCK, REPO, Lab, changes, inventory, rpc, sha


def guarded_receive(lab, store, dest, request, pool):
    """Have Monarr authorize the first transfer into the replacement's pool."""
    status = rpc(dest, "status")
    local, peer = status["tls_certificate_sha256"], status["tls_peer_sha256"]
    assert local != peer
    envelope = dict(expected_profile=status["profile_id"], expected_pool=status["storage_pool_id"],
                    request=dict(action="receive", **request))
    transport = dict(mode="paired", local=local, peer=peer, isolated=True)
    env = {"MONARR_STORAGE_SOCKET": str(store), "MONARR_MYCELIUM_SOCKET": str(dest),
           "MONARR_MYCELIUM_PROFILE_ID": status["profile_id"],
           "MONARR_MYCELIUM_TLS_PEER_SHA256": peer, "MONARR_MYCELIUM_ISOLATED_PAIR": "1"}
    with changes(pool) as changed:
        for conflict in [dict(mode="local"), dict(transport, isolated=False),
                         dict(transport, local=peer), dict(transport, peer=local)]:
            held = rpc(dest, None, ok=False, expected_transport=conflict, **envelope)
            assert held["error"] == "transport_changed"
        assert not changed() and not inventory(pool)
    assert rpc(dest, "transfers")["transfers"] == []
    state = lab.start("mon", "monarr", ["--config", lab.config, "serve"],
                      lambda: lab.mon("status"), env)
    assert state["mycelium_ready"] and state["shared_pool"]
    try:
        return lab.mon("receive", request["id"], "--sha256", request["sha256"],
                       "--max-blocks", "6", "--execute")
    finally:
        lab.stop("mon")


def run(lab, members, width, via_monarr=False):
    sample = os.urandom(8 * BLOCK + 19)
    expected = sha(sample)
    pools = [lab.directory(f"p{i}") for i in range(members)]
    source = pools[0] / "original"
    source.write_bytes(sample)
    broker = lab.storage("s0", pools[0])
    obj = lab.cli("monarr-storaged", "--socket", broker, "adopt", "relay:source", source)["object_id"]

    def edge(i, sender_store, sender_object):
        sender, receiver = f"out{i}", f"in{i}"
        a, b = lab.base / f"ta{i}", lab.base / f"tb{i}"
        for identity in (a, b):
            lab.cli("myceliumd", "tls-init", "--identity", identity)

        def start(key, store, identity, peer, option, endpoint):
            profile = lab.directory(key)
            sock = profile / "m"
            args = ["serve", "--profile", profile, "--socket", sock, "--storage-socket", store,
                    "--tls-identity", identity, "--tls-peer-cert", peer / "cert.der",
                    "--isolated-pair", option, endpoint]
            status = lab.start(key, "myceliumd", args, lambda: rpc(sock, "status"))
            # Exercise the same continuity checks as the two-host rehearsal.
            isolated_endpoint(status, (identity / "cert.der").read_bytes(), (peer / "cert.der").read_bytes())
            return sock, status

        origin, status = start(sender, sender_store, a, b, "--tls-listen", "127.0.0.1:0")
        binding = rpc(origin, "bind", object_id=sender_object, sha256=expected)["binding"]
        grant = rpc(origin, "grant", id=binding["id"], ttl_seconds=900)
        request = dict(id=grant["export_id"], sha256=expected)
        dest_store = lab.storage(f"s{i}", pools[i], writable=True)

        def connect():
            return start(receiver, dest_store, b, a, "--tls-peer", status["paired_listen"])

        dest, initial = connect()
        assert initial["storage_pool_id"] != status["storage_pool_id"]
        rpc(dest, "receive", id=request["id"], sha256="0" * 64, ok=False)
        assert not inventory(pools[i])
        if via_monarr and i == 1:
            part = guarded_receive(lab, dest_store, dest, request, pools[i])
        else:
            part = rpc(dest, "receive", **request, max_blocks=6)
        assert part["received_bytes"] == 6 * BLOCK and not part["complete"]
        before = inventory(pools[i])
        assert len(before) == 1
        path = next(iter(before))
        assert path.read_bytes() == sample[:6 * BLOCK]
        with changes(pools[i]) as changed:
            if i % 2:
                lab.stop(receiver, crash=True)
                lab.stop(f"s{i}", crash=True)
                assert lab.storage(f"s{i}", pools[i], writable=True) == dest_store
                endpoint, restarted = connect()
                assert endpoint == dest
                isolated_endpoint(restarted, (b / "cert.der").read_bytes(), (a / "cert.der").read_bytes(),
                                  prior=initial)
            rest = rpc(dest, "receive", **request)
            assert rest["complete"] and rest["received_bytes"] == len(sample) - 6 * BLOCK
            assert rpc(dest, "receive", **request)["received_bytes"] == 0
            rpc(origin, "revoke", id=request["id"])
            assert not changed() and inventory(pools[i]) == before
        assert path.read_bytes() == sample
        health = lab.health(dest_store)
        assert health["pool_id"] == initial["storage_pool_id"]
        assert health["objects"] == 1 and health["writers"] == 0
        lab.stop(receiver)
        lab.stop(sender)
        if i != 1:
            lab.stop(f"s{i}")
        return dest_store, rest["binding"]["object_id"], health["pool_id"]

    original = inventory(pools[0])
    with changes(pools[0]) as changed:
        replacement, relay_id, relay_pool = edge(1, broker, obj)
        publisher_pool = lab.health(broker)["pool_id"]
        lab.stop("s0", crash=True)
        assert not changed() and original == inventory(pools[0])
    assert list(lab.active) == ["s1"], "publisher still running"
    print("PASS  Replacement verified, publisher offline, original preserved", flush=True)
    identity = inventory(pools[1])
    with changes(pools[1]) as changed:
        with ThreadPoolExecutor(width) as workers:
            rows = list(workers.map(lambda i: edge(i, replacement, relay_id), range(2, members)))
        assert not changed() and identity == inventory(pools[1])
    assert len({publisher_pool, relay_pool, *(item[2] for item in rows)}) == members
    assert lab.health(replacement)["objects"] == 1
    assert all(len(inventory(pool)) == 1 for pool in pools)
    print(json.dumps({"local_pools": members, "parallel_recipients": width,
                      "publisher_offline_receipts": members-2, "forced_receiver_restarts": members // 2,
                      "physical_files_per_pool": 1, "replayed_bytes": 0, "bytes_per_file": len(sample),
                      "profile_and_tls_pins_preserved": True, "pool_identity_preserved": True,
                      "monarr_started_replacement": via_monarr,
                      "transport_mismatches_held": 4 if via_monarr else 0,
                      "live_membership": False, "distinct_machines": 1}, sort_keys=True))


def main():
    if not __debug__:
        raise SystemExit("Run without -O so assertions are enabled")
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--bin-dir", type=Path, default=REPO / "target/debug")
    p.add_argument("--members", type=int, default=25, choices=range(3, 26))
    p.add_argument("--parallel", type=int, default=4, choices=range(1, 7))
    p.add_argument("--via-monarr", action="store_true",
                   help="Require Monarr to check TLS pins and start the replacement transfer")
    args = p.parse_args()
    with tempfile.TemporaryDirectory(prefix="myrelay-", dir="/tmp") as work:
        lab = Lab(Path(work).resolve(), args.bin_dir.resolve())
        try:
            run(lab, args.members, min(args.members-2, args.parallel), args.via_monarr)
        finally:
            lab.close()


if __name__ == "__main__":
    main()
