#!/usr/bin/env python3
"""Check exact season reuse and tracker eligibility using generated media on loopback."""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import tempfile

from mycelium_pack_cases import check_v2, verify_v2
from mycelium_service_pool import _Route
from mycelium_timer_seeds import _observe
from verify_mycelium_standalone import BLOCK, Lab, audit_pool, bencode, changes, inventory, rpc, sha
from verify_mycelium_storage_startup import eventually


def metainfo(episodes):
    # The v1 pieces straddle episode boundaries. Build only metadata on disk.
    data = b"".join(episodes.values())
    pieces = b"".join(hashlib.sha1(data[i:i + BLOCK]).digest() for i in range(0, len(data), BLOCK))
    info = {"private": 1, "piece length": BLOCK, "pieces": pieces, "name": "Survey.S01"}
    if len(episodes) == 1:
        info.update(name=f"Survey.S01E{next(iter(episodes)):02}.mkv", length=len(data))
    else:
        info["files"] = [{"length": len(value), "path": [f"S01E{n:02}.mkv"]}
                         for n, value in episodes.items()]
    return info, data


def write_meta(path, info, route):
    with path.open("xb") as f:
        f.write(bencode({"announce": route.origin + "/announce", "info": info}))
    return str(path)


def source_proof(lab, store_a, source_ids, media, route, digest):
    # Get a trusted digest directly from a verified job on the holder's
    # socket. Deliberately give that job different paths and tracker URL.
    remote = lab.directory("origin-bt")
    origin_bt = remote / "b"
    lab.start("origin-bt", "monarrbt", ["serve", "--state", remote, "--socket", origin_bt,
              "--storage", store_a], lambda: rpc(origin_bt, "status"))
    info = metainfo(media)[0]
    info["name"] = "alternate"
    source_meta = write_meta(remote / "source.torrent", info, route)
    assert sha(Path(source_meta).read_bytes()) != digest
    assert rpc(origin_bt, "add_objects", job="source", metainfo=source_meta,
               objects=source_ids)["verified"]
    proof = lab.cli("monarrbt", "--socket", origin_bt, "pack-proof", "source")
    assert set(proof) == {"ok", "file_count", "source_proof"} and proof["file_count"] == 10
    assert len(proof["source_proof"]) == 64 and not rpc(origin_bt, "status")["network_announces"]
    lab.stop("origin-bt")
    return proof["source_proof"]


def exercise(lab, stack, *, different_ninth=False):
    stack.callback(lab.close)
    sizes = 3 * BLOCK + 37
    media = {i: os.urandom(sizes) for i in range(1, 11)}
    existing = (4, 9)
    missing = [i for i in media if i not in existing]
    origin, member = lab.directory("sender"), lab.directory("member")
    library = lab.directory("member/library")
    for i, data in media.items():
        (origin / f"source-{i}.mkv").write_bytes(data)
    store_a = lab.storage("sender-store", origin)
    sender = lab.myc("sender-profile", store_a)
    source_ids = []
    command = ["season"]
    for i, data in media.items():
        path = origin / f"source-{i}.mkv"
        obj = lab.cli("monarr-storaged", "--socket", store_a, "adopt", f"fixture:{i}", path)
        source_ids.append(obj["object_id"])
        binding = rpc(sender, "bind", object_id=obj["object_id"], sha256=sha(data))["binding"]
        command.extend(["--file", binding["id"] + ":" + sha(data)])
    paths = {i: member / f"already-seeding-{i}.mkv" for i in existing}
    other_ninth = bytes([media[9][0] ^ 1]) + media[9][1:]
    local = {4: media[4], 9: other_ninth if different_ninth else media[9]}
    for i, path in paths.items():
        path.write_bytes(local[i])
    baseline = lab.base / "initial.json"
    assert audit_pool(member, baseline)["physical_files"] == 2
    original = inventory(member)
    store = lab.storage("member-store", member, writable=True)
    receiver = lab.myc("member-profile", store, sender)
    state = lab.directory("bt")
    bt = state / "b"
    args = ["serve", "--state", state, "--socket", bt, "--storage", store,
            "--mycelium", receiver, "--allow-loopback-fixtures"]
    routes, envelopes = {}, {}
    for job, files in [("a", {4: local[4]}), ("b", {9: local[9]}), ("p", media)]:
        info, data = metainfo(files)
        route = _Route(stack, job, hashlib.sha1(bencode(info)).digest(), False, block_data=data)
        args.extend(["--allow-tracker", route.origin])
        routes[job] = route
        envelopes[job] = write_meta(state / (job + ".torrent"), info, route)
    lab.start("bt", "monarrbt", args, lambda: rpc(bt, "status"))
    old_ids = {}
    singles = [routes["a"], routes["b"]]
    for i, route in zip(existing, singles):
        added = rpc(bt, "add", job=route.job, metainfo=envelopes[route.job], files=[str(paths[i])])
        old_ids[i] = added["objects"][0]
        route.seed(stack, bt)
    lab.household(store, receiver, bt, library)
    reads = {"a": 0, "b": 0}
    pack = routes["p"]
    digest = sha(Path(envelopes["p"]).read_bytes())
    with _observe(singles, reads) as fresh:
        fresh()
        proof = source_proof(lab, store_a, source_ids, media, routes["a"], digest)
        fresh()
    base = ["season-pack", *command[1:], "--job", "p", "--metainfo"]
    source = ["--source-proof", proof]
    good = [*base, envelopes["p"], *source]
    if different_ninth:
        # A conflicting edition must never be treated as an exact match.
        # Stop at preview without asking for a second edition on disk.
        with _observe(singles, reads) as fresh, changes(member, library, *paths.values()) as touched:
            fresh()
            inventory_plan = lab.mon(*command)
            plan = lab.mon(*good)
            # The sender has the right pack. Only the local ninth differs.
            assert plan["pack"]["compatible"] and plan["pack"]["check"] == "source_proof_matched"
            assert plan["pack"]["torrent_sha256"] == digest
            assert not plan["pack"]["verified"] and not plan["pack"]["registered"]
            assert {j["job"] for j in rpc(bt, "status")["jobs"]} == {"a", "b"}
            for key in ("preview", "reusable_bytes", "remaining_bytes", "received_bytes"):
                assert plan[key] == inventory_plan[key], key
            assert plan["preview"] and plan["reusable_bytes"] == sizes
            assert plan["remaining_bytes"] == 9 * sizes and inventory(member) == original
            assert plan["received_bytes"] == 0 and not touched()
            fresh()
        for route in singles:
            eventually(lambda: route.events[-1] == (b"", route.uploaded))
            route.finish(bt)
        assert not pack.events and not pack.errors and not lab.health(store)["writers"]
        assert audit_pool(member, baseline, compare=True)["physical_files"] == 2
        return dict(preview_only=True, compatible_source=plan["pack"]["compatible"],
                    registered=plan["pack"]["registered"], reused_bytes=plan["reusable_bytes"],
                    remaining_bytes=plan["remaining_bytes"], received_bytes=plan["received_bytes"],
                    original_peer_reads=reads, physical_files=2, pack_announces=0)

    changed = dict(media)
    changed[9] = other_ninth
    different = write_meta(state / "different.torrent", metainfo(changed)[0], pack)
    with _observe(singles, reads) as fresh:
        fresh()
        v2 = check_v2(lab, state, bt, command, media, pack)
        fresh()
        execute = [*good, "--execute", "--torrent-sha256", digest]
        denied = {}
        with changes(member, library, *paths.values()) as touched:
            swapped = list(good)
            swapped[2], swapped[4] = swapped[4], swapped[2]
            short = ["season-pack", *command[1:-2], "--job", "p", "--metainfo", envelopes["p"], *source]
            for reason, query, slots in [
                    ("unconfirmed", [*base, envelopes["p"]], []),
                    ("wrong_content", [*base, different, *source], []),
                    ("permuted", swapped, []), ("missing_last", short, [10])]:
                preview = lab.mon(*query)
                test = preview["pack"]
                assert not test["compatible"] and not test["verified"] and not test["registered"]
                assert test["mismatched_slots"] == slots, test
                denied[reason] = test["check"]
                lab.mon(*query, "--execute", "--torrent-sha256", test["torrent_sha256"], ok=False)
            assert denied == {"unconfirmed": "trusted_source_proof_required",
                              "wrong_content": "source_proof_mismatch",
                              "permuted": "source_proof_mismatch", "missing_last": "file_map_mismatch"}
            plan = lab.mon(*good)
            assert plan["preview"] and plan["reusable_bytes"] == 2 * sizes
            assert plan["remaining_bytes"] == 8 * sizes and inventory(member) == original
            assert plan["pack"]["compatible"] and plan["pack"]["torrent_sha256"] == digest
            assert plan["pack"]["check"] == "source_proof_matched"
            assert proof not in json.dumps(plan) and pack.origin not in json.dumps(plan)
            lab.mon(*good, "--execute", ok=False)
            # Change only the tracker envelope after preview. The data still matches.
            replaced = write_meta(state / "changed-route.torrent", metainfo(media)[0], routes["b"])
            lab.mon(*base, replaced, *source, "--execute", "--torrent-sha256", digest, ok=False)
            pool = lab.health(store)["pool_id"]
            other_pool = lab.health(store_a)["pool_id"]
            assert pool != other_pool
            rpc(bt, "check_pack", ok=False, expected_pool=other_pool, job="p",
                metainfo=envelopes["p"], sha256s=list(map(sha, media.values())), source_proof=source[-1])
            assert not touched() and inventory(member) == original
            assert not lab.health(store)["writers"] and not pack.events and not pack.errors
        paused = lab.mon(*execute, "--max-blocks", "1")
        assert not paused["complete"] and paused["received_bytes"] == BLOCK
        assert not paused["pack"]["verified"] and not paused["pack"]["registered"]
        assert {j["job"] for j in rpc(bt, "status")["jobs"]} == {"a", "b"}
        assert not pack.events and not pack.errors
        fresh()
        finished = lab.mon(*execute)
        received = paused["received_bytes"] + finished["received_bytes"]
        assert finished["complete"] and received == 8 * sizes
        assert finished["pack"]["verified"] and not finished["pack"]["replayed"]
        assert not pack.events and not pack.errors
        ids = [row["object_id"] for row in finished["bindings"]]
        assert len(set(ids)) == len(ids) == 10
        assert all(ids[i-1] == old_ids[i] for i in existing)
        assert [x["sha256"] for x in finished["bindings"]] == list(map(sha, media.values()))
        retried = lab.mon(*execute)
        assert retried["received_bytes"] == 0 and retried["pack"]["replayed"]
        assert retried["pack"]["verified"]
        v2.update(verify_v2(lab, state, bt, command))
        assert not pack.events and not pack.errors
        fresh()
        # The sender cannot rescue a missing block during the verification test.
        lab.stop("sender-profile")
        lab.stop("sender-store")
        refusals = {}
        with changes(member, library, *paths.values()) as touched:
            for case, meta, objects in [("missing_episode", envelopes["p"], ids[:-1]),
                                        ("one_byte_changed_in_episode_9", different, ids)]:
                error = rpc(bt, "add_objects", ok=False, job="rejected", metainfo=meta, objects=objects)
                refusals[case] = error["error"]
                assert all(j["job"] != "rejected" for j in rpc(bt, "status")["jobs"])
                rpc(bt, "seed", ok=False, job="rejected", tracker=pack.origin, listen="127.0.0.1:0")
                assert not pack.events and not pack.errors
                fresh()
            assert refusals["missing_episode"] == "complete_file_map_required", refusals
            assert refusals["one_byte_changed_in_episode_9"] == "v1_piece_mismatch", refusals
            rpc(bt, "add_pack", ok=False, job="wrong-route", metainfo=replaced, objects=ids,
                expected_pool=pool, torrent_sha256=digest)
            rpc(bt, "add_pack", ok=False, job="wrong-pool", metainfo=envelopes["p"], objects=ids,
                expected_pool=other_pool, torrent_sha256=digest)
            assert {j["job"] for j in rpc(bt, "status")["jobs"]} == {"a", "b", "p", "v2", "hybrid"}
            full = rpc(bt, "add_pack", job="p", metainfo=envelopes["p"], objects=ids,
                       expected_pool=pool, torrent_sha256=digest)
            assert full["verified"] and full["objects"] == ids
            assert not pack.events
            pack.seed(stack, bt)
            assert pack.events[0] == (b"started", 0)
            for k in range(1, (10 * sizes + BLOCK - 1) // BLOCK):
                pack.read(k)
            assert pack.uploaded == 10 * sizes
            fresh()
            eventually(lambda: pack.events[-1] == (b"", pack.uploaded))
            result = pack.finish(bt)
            fresh()
            assert not touched(), "verification or seeding changed a stored file"
    jobs = {}
    for route in singles:
        eventually(lambda: route.events[-1] == (b"", route.uploaded))
        jobs[route.job] = route.finish(bt)
    after = audit_pool(member, baseline, compare=True)
    assert after["physical_files"] == after["names"] == 10 and after["logical_bytes"] == 10 * sizes
    assert not lab.health(store)["writers"]
    assert not rpc(bt, "status")["network_announces"]
    return dict(synthetic=True, loopback=True, episode_bytes=sizes, reused=list(existing),
                missing=missing, received_bytes=received, retry_bytes=retried["received_bytes"],
                pause_bytes=paused["received_bytes"], refused_before_transfer=denied,
                changed_route_and_wrong_pool_refused=True, v2_and_hybrid=v2,
                physical_files=10, incumbent_file_identities_preserved=True,
                rejected=refusals, rejected_pack_announces=0, pack=result, original_jobs=jobs,
                original_peer_reads=reads, pack_bytes_left=0, pack_tracker_downloaded=0,
                pack_completed_events=0, live_tracker_credit_verified=False)


def verify(binaries):
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    with tempfile.TemporaryDirectory(prefix="msn-", dir="/tmp") as work, ExitStack() as stack:
        evidence = exercise(Lab(Path(work).resolve(), binaries), stack)
    with tempfile.TemporaryDirectory(prefix="msn-", dir="/tmp") as work, ExitStack() as stack:
        lab = Lab(Path(work).resolve(), binaries)
        evidence["different_ninth"] = exercise(lab, stack, different_ninth=True)
    return evidence


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", required=True, type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    print(json.dumps(verify(args.bin_dir.resolve(strict=True)), sort_keys=True))
