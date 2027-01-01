#!/usr/bin/env python3
"""Rehearse A -> B -> C after A exits. All identities, mail and trackers are local fixtures."""
import argparse
from contextlib import ExitStack, nullcontext
import json
import os
from pathlib import Path
import secrets
import subprocess
import tempfile
import time

from mycelium_handoff_profiles import HandoffProfiles
from mycelium_handoff_seeds import handoff_seeds
from mycelium_handoff_renewal import HandoffRenewal
from mycelium_handoff_rotation import Rotation
from verify_mycelium_renewal import ARGS, CARGO, ROOT, build_suites
from verify_mycelium_standalone import BLOCK, Lab, MARKER, changes, inventory, rpc, sha


def offer(service, bindings):
    offers = []
    for binding in bindings:
        grant = rpc(service, "grant", id=binding["id"], ttl_seconds=3600)
        assert grant["sha256"] == binding["sha256"] and grant["size"] == binding["size"]
        offers.append(dict(id=grant["export_id"], sha256=binding["sha256"]))
    assert len(set(f["id"] for f in offers)) == len(bindings)
    return offers


def verify(pool, payloads, bindings):
    files = inventory(pool)
    assert len(files) == len(set(files.values())) == len(payloads) == len(bindings)
    expected = {sha(data): len(data) for data in payloads}
    assert {sha(p.read_bytes()): p.stat().st_size for p in files} == expected
    assert all(p.stat().st_nlink == 1 for p in files)
    assert [b["sha256"] for b in bindings] == [sha(data) for data in payloads]
    assert all(b["verified"] and b["size"] == expected[b["sha256"]] for b in bindings)
    return files


def preview(service, offers, pool, size):
    assert not inventory(pool)
    with changes(pool) as changed:
        invalid = offers[:-1] + [dict(offers[-1], id="0" * 32)]
        rpc(service, "season", files=invalid, execute=True, ok=False)
        plan = rpc(service, "season", files=offers, execute=False)
        assert plan["preview"] and plan["remaining_bytes"] == size and plan["received_bytes"] == 0
        assert not changed() and not inventory(pool)
        assert rpc(service, "status")["binding_count"] == 0


def authorize_existing(lab, receiver, storage, path, offers, data, size):
    """Match the first episode in place. An onward grant will require its own receipt."""
    obj = lab.cli("monarr-storaged", "--socket", storage, "adopt", "fixture:existing", path)
    binding = rpc(receiver, "bind", object_id=obj["object_id"], sha256=sha(data))["binding"]
    pool = path.parent
    files = verify(pool, [data], [binding])
    previous = lab.health(storage)
    marker = (pool / MARKER).read_bytes()
    with changes(pool, path) as changed:
        invalid = offers[:-1] + [dict(offers[-1], id="0" * 32)]
        rpc(receiver, "season", files=invalid, execute=True, ok=False)
        plan = rpc(receiver, "season", files=offers, execute=False)
        assert plan["preview"] and plan["received_bytes"] == 0
        assert plan["files"][0]["state"] == "bound" and plan["remaining_bytes"] == size - len(data)
        assert plan["reusable_bytes"] == len(data)
        assert rpc(receiver, "status")["binding_count"] == 1
        for _ in range(2):
            used = rpc(receiver, "season", files=offers[:1], execute=True)
            assert used["complete"] and used["received_bytes"] == used["remaining_bytes"] == 0
            assert used["bindings"] == [binding]
        rows = rpc(receiver, "transfers")["transfers"]
        assert len(rows) == 1 and rows[0]["id"] == binding["id"] and rows[0]["received"] is False
        assert lab.health(storage) == previous and (pool / MARKER).read_bytes() == marker
        assert not changed() and inventory(pool) == files
    return binding, files[path]


def movie(service, item, pool, size):
    first = rpc(service, "receive", **item, max_blocks=2)
    assert first["received_bytes"] == 2 * BLOCK and not first["complete"]
    partial = inventory(pool)
    assert len(partial) == 1
    with changes(pool) as changed:
        rest = rpc(service, "receive", **item)
        assert rest["received_bytes"] == size - 2 * BLOCK and rest["complete"]
        replay = rpc(service, "receive", **item)
        assert replay["received_bytes"] == 0 and replay["binding"] == rest["binding"]
        assert not changed() and inventory(pool) == partial
    return rest["binding"]


def reject_supplement(profiles, relay, recipient, offers, pool):
    # Replace only disposable authorization metadata. The incoming signed
    # receive grant must never confer downstream rights, even for its holder.
    directory = profiles.root / "receiver"
    path = directory / "handoff.json"
    original = path.read_bytes()
    forged = json.loads(original)
    signed = forged["access"]["signature_b64"]
    forged["access"]["signature_b64"] = ("A" if signed[0] != "A" else "B") + signed[1:]
    with changes(pool) as changed:
        for invalid in ((directory / "capmail.json").read_bytes(), json.dumps(forged).encode()):
            try:
                path.write_bytes(invalid)
                rpc(relay, "authenticate")
                status = rpc(relay, "status")
                assert status["capmail"]["authenticated"] and not status["local_export_authorized"]
                assert not status["local_receive_authorized"]
                rpc(recipient, "receive", ok=False, **offers[0])
            finally:
                path.write_bytes(original)
            rpc(relay, "authenticate")
            assert rpc(relay, "status")["local_export_authorized"]
        assert not changed() and not inventory(pool)


def exercise(lab, profiles, rotation=None, *, via_monarr=False, prebound_episode=False):
    monarr = None
    payloads = [secrets.token_bytes(size) for size in
                (5 * BLOCK + 114, 4 * BLOCK + 1031, 5 * BLOCK + 777, 3 * BLOCK + 2003)]
    film, *episodes = payloads
    size = sum(map(len, episodes))
    pools = [lab.directory(role + "-pool") for role in ("sender", "receiver", "recipient")]
    a, b, c = pools
    for index, data in enumerate(payloads):
        with (a / f"{index}.mkv").open("xb") as file:
            file.write(data)
    existing = b / "existing.mkv"
    if prebound_episode:
        # Seed the empty second member's pool before the broker opens it.
        with existing.open("xb") as file:
            file.write(episodes[0])
    sa, sb, sc = [lab.storage(role + "-store", pool, writable=pool != a)
                  for role, pool in zip(("sender", "receiver", "recipient"), pools)]
    # The first 32 bytes identify the pool. The second half must change
    # on initial allocation, then stay fixed during recovery and replay.
    markers = [(pool / MARKER).read_bytes() for pool in pools]
    assert all(len(marker) == 64 for marker in markers)
    assert len({marker[:32] for marker in markers}) == 3

    def allocated(i):
        current = (pools[i] / MARKER).read_bytes()
        assert len(current) == 64 and current[:32] == markers[i][:32]
        assert current[32:] != markers[i][32:]
        markers[i] = current

    sender, initial = profiles.start("sender")
    receiver, original = profiles.start("receiver", initial["paired_listen"])
    source = []
    for index, data in enumerate(payloads):
        obj = lab.cli("monarr-storaged", "--socket", sa, "adopt", f"fixture:{index}", a / f"{index}.mkv")
        source.append(rpc(sender, "bind", object_id=obj["object_id"], sha256=sha(data))["binding"])
    originals = verify(a, payloads, source)
    upstream = offer(sender, source)
    reused = 0
    if prebound_episode:
        binding, original_file = authorize_existing(lab, receiver, sb, existing, upstream[1:], episodes[0], size)
        reused = len(episodes[0])
        received = rpc(receiver, "receive", **upstream[0])["binding"]
    else:
        preview(receiver, upstream[1:], b, size)
        received = movie(receiver, upstream[0], b, len(film))
    pack = rpc(receiver, "season", files=upstream[1:], execute=True)
    assert pack["complete"] and pack["received_bytes"] == size - reused
    if prebound_episode:
        assert pack["bindings"][0] == binding and inventory(b)[existing] == original_file
    middle = [received, *pack["bindings"]]
    copies = verify(b, payloads, middle)
    allocated(1)
    assert lab.health(sb)["writers"] == 0
    with handoff_seeds(lab, sb, b, middle[1:], episodes) as (_, checkpoint, tracking):
        checkpoint("original_online")
        profiles.stop("sender", crash=True)
        lab.stop("sender-store", crash=True)
        profiles.stop("receiver")
        assert inventory(a) == originals
        checkpoint("publisher_and_receiver_offline")
        relay, selected = profiles.start("relay")
        assert relay == receiver and selected["profile_id"] == original["profile_id"]
        assert selected["storage_pool_id"] == original["storage_pool_id"]
        assert selected["binding_count"] == len(payloads)
        if rotation:
            rotation.enroll(selected)
        for i, binding in enumerate(middle):
            recorded = rpc(relay, "inspect", id=binding["id"])["binding"]
            assert recorded == dict(binding, bindings=binding["bindings"] + (2 if i else 0))
        downstream = offer(relay, middle)
        assert downstream == offer(relay, middle)
        recipient, final = profiles.start("recipient", selected["paired_listen"])
        reject_supplement(profiles, relay, recipient, downstream, c)
        checkpoint("invalid_approvals_refused")
        preview(recipient, downstream[1:], c, size)
        received = movie(recipient, downstream[0], c, len(film))
        checkpoint("movie_replayed")
        season = downstream[1:]
        start = rpc(recipient, "season", files=season, execute=True, max_blocks=12)
        assert not start["complete"] and start["paused"]["index"] == 2
        assert start["paused"]["offset"] == BLOCK
        remaining = len(episodes[-1]) - BLOCK
        assert start["received_bytes"] == size - remaining
        partial = inventory(c)
        allocated(2)
        assert len(set(partial.values())) == len(partial) == 4
        checkpoint("season_paused")
        with changes(c) as changed:
            with changes(*partial) as modified:
                profiles.deny("relay")
                rpc(recipient, "season", files=season, execute=True, ok=False)
                assert not modified() and inventory(c) == partial
                checkpoint("mail_denied")
                profiles.restore("relay")
                if rotation:
                    if profiles.midnight:
                        rotation.cross(relay, recipient, season, remaining, checkpoint)
                    else:
                        rotation.recover(relay, recipient, season, remaining, checkpoint)
                    assert not modified() and inventory(c) == partial
                    assert offer(relay, middle) == downstream
            profiles.stop("recipient", crash=True)
            lab.stop("recipient-store", crash=True)
            assert lab.storage("recipient-store", c, writable=True) == sc
            recipient, recovered = profiles.start("recipient", selected["paired_listen"])
            assert recovered["profile_id"] == final["profile_id"]
            if via_monarr:
                from mycelium_handoff_monarr import recipient_monarr
                application = recipient_monarr(lab, profiles, sc, recipient)
            else:
                application = nullcontext()
            with application as client:
                def request(execute):
                    if client is not None:
                        return client.season(season, execute=execute)
                    return rpc(recipient, "season", files=season, execute=execute)

                with changes(*partial) as modified:
                    plan = request(False)
                    assert plan["preview"] and plan["remaining_bytes"] == remaining
                    assert plan["received_bytes"] == 0 and not modified()
                checkpoint("recipient_restarted")
                resumed = request(True)
                assert resumed["complete"] and resumed["received_bytes"] == remaining
                final_bindings = [received, *resumed["bindings"]]
                assert verify(c, payloads, final_bindings) == partial
                with changes(*partial) as modified:
                    replay = request(True)
                    assert replay["received_bytes"] == 0 and replay["bindings"] == resumed["bindings"]
                    assert rpc(relay, "revoke", id=season[-1]["id"])["revoked"]
                    rpc(recipient, "season", files=season, execute=True, ok=False)
                    if client is not None:
                        client.season(season, execute=True, ok=False)
                        monarr = client.report()
                    assert not modified()
            assert not changed()
        checkpoint("replay_and_revocation")
        if rotation and not profiles.midnight:
            with changes(c, *partial) as modified:
                rotation.withdraw(relay, recipient, downstream[0], checkpoint)
                assert not modified()
        profiles.stop("recipient")
        profiles.stop("relay")
        # Reopen the original pinned route without starting the publisher.
        back, status = profiles.start("receiver", initial["paired_listen"])
        for field in ("profile_id", "storage_pool_id", "tls_certificate_sha256", "tls_peer_sha256"):
            assert status[field] == original[field]
        assert status["binding_count"] == len(payloads)
        assert not any(item["active"] for item in rpc(back, "exports")["exports"])
        profiles.stop("receiver")
        checkpoint("original_pins_reopened")
    assert verify(b, payloads, middle) == copies and verify(a, payloads, source) == originals
    assert verify(c, payloads, final_bindings) == partial
    assert [(pool / MARKER).read_bytes() for pool in pools] == markers
    for store in (sb, sc):
        health = lab.health(store)
        assert health["writers"] == 0 and health["objects"] == 4
    results = dict(auth=profiles.report(), tracking=tracking, film_bytes=len(film), season_bytes=size,
                film_replay_bytes=0, season_replay_bytes=0, resumed_bytes=remaining, episodes=3,
                rejected_supplements=2, upstream_offline=True, invalid_last_grant_blocked=True,
                original_route_preserved=True, revoked_grant_blocked=True, physical_files_per_pool=4,
                destination_inodes_preserved_on_resume=True, writers_after_recovery=0)
    if prebound_episode:
        results["existing_episode"] = dict(reused_bytes=reused, received_bytes=0, unchanged_binding=True,
                                           original_inode_preserved=True, onward_grant_verified=True,
                                           other_episode_bytes_received=pack["received_bytes"])
    if rotation:
        results["renewal"] = rotation.report(status)
    if via_monarr:
        assert monarr
        results["monarr"] = monarr
    return results


def _check_midnight_window():
    if 86400 - time.time() % 86400 > 25 * 60:
        raise RuntimeError("Start within 25 minutes of UTC midnight")


def main():
    if not __debug__:
        raise RuntimeError("Run without -O so all checks execute")
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--renew", action="store_true", help="Also test scheduled handoff renewal and withdrawal")
    mode.add_argument("--midnight", action="store_true", help="Run the real UTC day change on both ends within 25 minutes of midnight")
    mode.add_argument("--midnight-quorum", action="store_true",
                      help="Cross UTC midnight with a resident publisher and three signers (implies --service)")
    parser.add_argument("--service", action="store_true", help="Launch the normal daemon with a separate private HTTPS provider")
    parser.add_argument("--via-monarr", action="store_true", help="Also use Monarr for the recovery and replay (implies --service)")
    parser.add_argument("--prebound-episode", action="store_true",
                        help="Start with the first episode already bound in the middle member's pool")
    args = parser.parse_args()
    if args.midnight_quorum:
        _check_midnight_window()
    os.umask(0o077)
    result = run_built(build(args.via_monarr), service=args.service, via_monarr=args.via_monarr,
                       renew=args.renew, midnight=args.midnight, midnight_quorum=args.midnight_quorum,
                       prebound_episode=args.prebound_episode)
    print(json.dumps(result, sort_keys=True))


def build(via_monarr):
    extra = ["-p", "monarr", "--bin", "monarr"] if via_monarr else []
    subprocess.run([CARGO, "build", *ARGS, "--no-default-features", "--bin", "myceliumd",
                    "--bin", "mycelium-renewald",
                    "-p", "monarr-storage", "--bin", "monarr-storaged",
                    "-p", "monarr-bt", "--bin", "monarrbt", *extra], cwd=ROOT, check=True)
    return build_suites("myceliumd")["myceliumd"]


def run_built(suite, *, service=False, via_monarr=False, renew=False, midnight=False, midnight_quorum=False,
              prebound_episode=False):
    if not __debug__ or sum((renew, midnight, midnight_quorum)) > 1:
        raise RuntimeError("Handoff requires assertions and a single renewal scenario")
    if midnight_quorum:
        _check_midnight_window()
        service = midnight = True
    binaries = suite.parent.parent
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="mh-") as work:
        root = Path(work).resolve(strict=True)
        with ExitStack() as cleanup:
            options = dict(renewal=renew or midnight, midnight=midnight, epoch_quorum=midnight_quorum)
            provider = None
            if service or via_monarr:
                from mycelium_handoff_provider import Providers
                from mycelium_handoff_service import ServiceProfiles
                provider = Providers()
                cleanup.callback(provider.close)
                profiles = ServiceProfiles(suite, binaries / "myceliumd", root, provider=provider, **options)
            else:
                profiles = HandoffProfiles(suite, binaries / "myceliumd", root, **options)
            lab = Lab(root, binaries)
            rotation = None
            if profiles.renewal:
                program = binaries / "mycelium-renewald"
                authority = HandoffRenewal(profiles, program)
                if midnight:
                    from mycelium_handoff_midnight import Midnight
                    recipient = HandoffRenewal(profiles, program, member="recipient")
                    publisher = None
                    if midnight_quorum:
                        from mycelium_daily_quorum import EpochQuorum
                        groups = {"relay": authority, "recipient": recipient}
                        publisher = EpochQuorum.handoff(profiles, groups, int(time.time()) // 86400, cleanup)
                        publisher.publish(1)
                    # Both groups must point at their shared daily sources before startup.
                    cleanup.enter_context(authority)
                    cleanup.enter_context(recipient)
                    rotation = Midnight(profiles, authority, recipient, publisher)
                else:
                    cleanup.enter_context(authority)
                    rotation = Rotation(profiles, authority)
            cleanup.callback(lab.close)
            cleanup.callback(profiles.close)
            results = exercise(lab, profiles, rotation, via_monarr=via_monarr, prebound_episode=prebound_episode)
            if provider:
                results["provider"] = provider.probes
    return results


if __name__ == "__main__":
    main()
