#!/usr/bin/env python3
"""Check automatic recovery and a second UTC key revision on two local members."""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import time

from mycelium_daily_quorum import EpochQuorum
from mycelium_handoff_profiles import _json, _read, _rpc
from mycelium_handoff_provider import Providers
from mycelium_handoff_renewal import HandoffRenewal, _after, _publish
from mycelium_handoff_service import ServiceProfiles
from verify_mycelium_quorum import check_private_activation
from verify_mycelium_services import artifacts, fingerprint
from verify_mycelium_standalone import BLOCK, Lab, changes, inventory, rpc, sha
from mycelium_handoff_seeds import handoff_seeds
from verify_mycelium_handoff import offer, verify


DAY = 86400
CASES = ("auth::testing::handoff_lab::prepare", "mail_lab::standalone::serve")


def _warmup(files, via_monarr):
    with tempfile.TemporaryDirectory(prefix="my-help-", dir="/tmp") as work:
        env = dict(PATH="/usr/bin:/bin", HOME=work, TMPDIR=work, TOKIO_WORKER_THREADS="2")
        flags = dict(cwd=work, env=env, stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=180)
        listing = subprocess.check_output([files["test_helper"], "--list", "--ignored"], text=True, **flags)
        assert all(f"{case}: test" in listing.splitlines() for case in CASES)
        programs = ["myceliumd", "mycelium-renewald", "monarr-storaged", "monarrbt"]
        if via_monarr:
            programs.append("monarr")
        for name in programs:
            subprocess.run([files[name], "--help"], stdout=subprocess.DEVNULL, check=True, **flags)


def _write_slot(folder, slot):
    assert set(slot) == {"epoch", "epoch_psk"}
    path = folder / f"epoch-{slot['epoch']['day']}.json"
    _publish(path, slot)
    assert stat.S_IMODE(path.lstat().st_mode) == 0o600 and _json(path) == slot


def _configure(root, groups):
    # Both quorums start with the same operator schedule. The fixture writes
    # it inline, but these services must only ever see the daily source.
    second = _json(root / "operator-revision-2.json")
    day = int(time.time()) // DAY
    first = None
    for group in groups.values():
        policy = _json(group.coordinator / "policy.json")
        tomorrow = policy.pop("next_epoch")
        today = {k: policy.pop(k) for k in ("epoch", "epoch_psk")}
        assert first is None or today == first
        first = today
        assert [(s["epoch"]["day"], s["epoch"]["rev"]) for s in (first, second, tomorrow)] == [
            (day, 1), (day, 2), (day + 1, 0)]
        assert len({s["epoch_psk"] for s in (first, second, tomorrow)}) == 3
        group.staged.append(second["epoch"])
        policy["epoch_source"] = "daily"
        for folder in [*group.witnesses, group.coordinator]:
            _publish(folder / "policy.json", policy)
            # Tomorrow's valid document cannot substitute for today's.
            _write_slot(folder, tomorrow)
            assert not os.path.lexists(folder / f"epoch-{day}.json")
    return day, (first, second)


def _inputs(groups):
    paths = []
    for role, group in groups.items():
        paths.extend(group.profile / name for name in (
            "member.pk8", "capmail.token", "standing.scap", "capmail.json", "capmail-trust.json", "renewal.json"))
        if role == "relay":
            paths.append(group.profile / "handoff.json")
        paths.extend(folder / "policy.json" for folder in [*group.witnesses, group.coordinator, group.issuer])
    return [hashlib.sha256(_read(path)).digest() for path in paths]


def _check_activation(profiles, group, status, slot, prior):
    path = group.profile / "renewal-active.json"
    record = _json(path)
    active, config = record["active"], record["config"]
    package = active["package"]
    check_private_activation(group.profile, path, package)
    assert all(package[k] == slot[k] for k in ("epoch", "epoch_psk"))
    assert package["membership"] == config["membership"] and package["swarm_id"] == config["swarm_id"]
    original = profiles.grants[group.member]
    assert all(config[k] == original[k] for k in ("issuer_key", "swarm_id", "mailbox"))
    assert config["membership"]["certificate"] == original["membership"]["certificate"]
    access = config["access"]["payload"]
    old = original["access"]["payload"]
    assert access["lease_id"] != old["lease_id"] and access == dict(old, lease_id=access["lease_id"])
    day = slot["epoch"]["day"]
    report = status["capmail"]["renewal"]
    assert (report["epoch_day"], report["epoch_revision"]) == (day, slot["epoch"]["rev"])
    assert report["last_installed"] // DAY == day
    permit = config["transport_permit"]
    assert permit["issued_at"] // DAY == day
    assert permit["issued_at"] <= time.time() < permit["expires_at"] <= (day + 1) * DAY
    if prior:
        assert active["base"] == prior["active"]["base"]
        assert package["lease"] != prior["active"]["package"]["lease"]
        assert package["epoch_psk"] != prior["active"]["package"]["epoch_psk"]
        assert access["lease_id"] != prior["config"]["access"]["payload"]["lease_id"]
        assert permit["issued_at"] > prior["config"]["transport_permit"]["issued_at"]
        if group.member == "receiver":
            assert config["handoff_permit"]["signature"] != prior["config"]["handoff_permit"]["signature"]
    # The shared helper ties all three key approvals and subnet attestations
    # to this lease and to the witnesses that the fixture actually started.
    counts = group.report()
    assert counts["observed_epoch_days"] == [day] and counts["staged_revision"] == slot["epoch"]["rev"]
    assert counts["observed_leases"] == slot["epoch"]["rev"]
    assert counts["observed_key_signatures"] == 3 * counts["observed_leases"]
    return record


def _exercise(profiles, groups, day, slots, lab, cleanup, epoch_publisher=None, *, via_monarr=False, recipient_pack=False):
    # The source keeps exactly three generated episodes. Both independent
    # tracker sessions read them across the outage and both rotations.
    original = lab.directory("sender-pool")
    source = lab.directory("receiver-pool")
    target = lab.directory("recipient-pool")
    data = [os.urandom(size) for size in (4 * BLOCK + 1031, 5 * BLOCK + 777, 3 * BLOCK + 2003)]
    for i, episode in enumerate(data):
        with (original / f"{i}.mkv").open("xb") as file:
            file.write(episode)
    publisher = lab.storage("sender-store", original)
    store = lab.storage("receiver-store", source, writable=True)
    destination = lab.storage("recipient-store", target, writable=True)
    # A handoff can export only signed receipts from the original peer.
    # Run that real exchange before starting the two-member recovery trial.
    sender, sending = profiles.start("sender")
    receiver, prior = profiles.start("receiver", sending["paired_listen"])
    seed = []
    for i, episode in enumerate(data):
        obj = lab.cli("monarr-storaged", "--socket", publisher, "adopt", f"fixture:{i}", original / f"{i}.mkv")
        seed.append(rpc(sender, "bind", object_id=obj["object_id"], sha256=sha(episode))["binding"])
    verify(original, data, seed)
    pack = rpc(receiver, "season", files=offer(sender, seed), execute=True)
    assert pack["complete"] and pack["received_bytes"] == sum(map(len, data))
    bindings = pack["bindings"]
    verify(source, data, bindings)
    holder, checkpoint, tracking = cleanup.enter_context(handoff_seeds(lab, store, source, bindings, data))
    checkpoint("enrolled")
    profiles.stop("sender")
    lab.stop("sender-store")
    profiles.stop("receiver")
    frozen = _inputs(groups)
    relay, initial = profiles.start("relay")
    assert initial["profile_id"] == prior["profile_id"] and relay == receiver
    listener = initial["paired_listen"]
    recipient, _ = profiles.start("recipient", listener)
    checkpoint("publisher_offline")
    members = dict(profiles.active)
    assert members.keys() == groups.keys()
    signers = [(group, dict(group.services)) for group in groups.values()]

    def wait_for(revision):
        deadline = time.monotonic() + 105
        sample = 0
        while time.monotonic() < deadline:
            assert int(time.time()) // DAY == day
            if time.monotonic() >= sample:
                for group, original in signers:
                    assert group.services == original
                    group._snapshot()
                sample = time.monotonic() + 25
            ready = {}
            for role, process in members.items():
                assert process is profiles.active[role] and process.poll() is None
                status = _rpc(profiles._socket(role), "status")
                if role == "relay":
                    assert status["paired_listen"] == listener
                report = status["capmail"]["renewal"]
                if revision is None:
                    assert report["last_installed"] is None and report["epoch_day"] is None
                    assert not os.path.lexists(groups[role].profile / "renewal-active.json")
                    if report["state"] != "renewal_unavailable" or report.get("held_at") != "quorum_request":
                        continue
                elif (report["state"] not in ("renewed", "current")
                      or report["epoch_revision"] != revision or report["epoch_day"] != day):
                    continue
                ready[role] = profiles._status(role)
            if ready.keys() == members.keys():
                assert _inputs(groups) == frozen
                return ready
            time.sleep(.5)
        raise TimeoutError("scheduled checks did not converge")

    # Enrollment itself needs a mailbox login. Wait for a later attempted
    # quorum request on each member before publishing any current-day key.
    wait_for(None)
    checkpoint("missing_today")
    assert not inventory(target)
    mail = {}
    for role, group in groups.items():
        counts = group.report()
        assert counts["coordinator_nonces"] > 0
        assert counts["observed_leases"] == counts["witnessed_requests"] == counts["issuer_grants"] == 0
        mail[role] = profiles._mail(role)["mail_logins"]
    reason = "a missing signer approval" if epoch_publisher else "only tomorrow's file"
    print(f"Both members held renewal with {reason}", file=sys.stderr, flush=True)
    records = {}
    delays = []
    partial = None
    season = client = pack_job = None
    app_evidence = {}
    remaining = len(data[-1]) - BLOCK
    for revision in (1, 2):
        if records:
            _after(max(_json(g.issuer / "nonces.json")["last"] for g in groups.values()))
        start = time.monotonic()
        if epoch_publisher is not None:
            slot = epoch_publisher.publish(revision)
        else:
            slot = slots[revision - 1]
            for group in groups.values():
                for witness in group.witnesses:
                    _write_slot(witness, slot)
            for group in groups.values():
                _write_slot(group.coordinator, slot)
        status = wait_for(revision)
        delays.append(round(time.monotonic() - start, 2))
        if epoch_publisher is not None:
            epoch_publisher.check_installed(slot)
        for role, group in groups.items():
            records[role] = _check_activation(profiles, group, status[role], slot, records.get(role))
            logins = profiles._mail(role)
            assert logins["mail_logins"] > mail[role] and not logins["mail_denials"]
            mail[role] = logins["mail_logins"]
        assert len({r["config"]["access"]["payload"]["lease_id"] for r in records.values()}) == 2
        print(f"Both members automatically installed revision {revision}", file=sys.stderr, flush=True)
        if revision == 1:
            season = offer(relay, bindings)
            if recipient_pack:
                from mycelium_handoff_monarr import recipient_monarr
                from mycelium_recipient_pack import RecipientPack
                pack_job = RecipientPack(cleanup, lab, holder, destination, data)
                client = cleanup.enter_context(recipient_monarr(lab, profiles, destination, recipient, pack=pack_job))
                first = pack_job.start(season, 12)
            else:
                first = rpc(recipient, "season", files=season, execute=True, max_blocks=12)
            assert not first["complete"] and first["paused"]["index"] == 2 and first["paused"]["offset"] == BLOCK
            assert first["received_bytes"] == sum(map(len, data)) - remaining
            partial = inventory(target)
            assert len(partial) == len(set(partial.values())) == 3
            changed = cleanup.enter_context(changes(target))
            if via_monarr:
                if client is None:
                    from mycelium_handoff_monarr import recipient_monarr
                    client = cleanup.enter_context(recipient_monarr(lab, profiles, destination, recipient))
                running = lab.active["mon"]
                before = lab.mon("transfers")["transfers"]
                with changes(*partial) as modified:
                    preview = client.season(season, execute=False)
                    assert preview["remaining_bytes"] == remaining and not modified()
                untouched = cleanup.enter_context(changes(*partial))
            checkpoint("paused_on_first_key")
        else:
            assert partial and inventory(target) == partial and not changed()
            assert offer(relay, bindings) == season
            plan = rpc(recipient, "season", files=season, execute=False)
            assert plan["preview"] and plan["remaining_bytes"] == remaining and plan["received_bytes"] == 0
            if client is not None:
                assert running is lab.active["mon"] and running.poll() is None
                assert lab.mon("transfers")["transfers"] == before and not untouched()

            def resume():
                if client is not None:
                    return client.season(season, execute=True)
                return rpc(recipient, "season", files=season, execute=True)

            resumed = resume()
            assert resumed["complete"] and resumed["received_bytes"] == remaining
            with changes(*partial) as modified:
                replay = resume()
                expected = client.expected_receipts() if client is not None else resumed["bindings"]
                assert replay["received_bytes"] == 0 and replay["bindings"] == expected
                assert verify(target, data, replay["bindings"]) == partial
                if client is not None:
                    if pack_job is not None:
                        assert "sender" not in profiles.active and "sender-store" not in lab.active
                        checkpoint("recipient_registered")
                        app_evidence["recipient_pack"] = pack_job.serve()
                        checkpoint("recipient_seeded")
                    assert rpc(relay, "revoke", id=season[-1]["id"])["revoked"]
                    client.season(season, execute=True, ok=False)
                    app_evidence["monarr"] = dict(client.report(expected_objects=len(data)),
                                                   same_process_across_rotation=True,
                                                   partial_unchanged_during_rotation=True)
                    if pack_job is not None:
                        app_evidence["recipient_pack"].update(pack_job.detach(resumed["bindings"]))
                assert not changed() and not modified()
            assert lab.health(destination)["writers"] == 0
            checkpoint("completed_on_second_key")
    for group in groups.values():
        counts = group.report()
        assert counts["witnessed_requests"] >= counts["issuer_grants"] >= 2
    return dict(synthetic=True, loopback=True, separate_hosts=False, real_time=True, epoch_day=day,
                tracking=tracking, physical_files_per_pool=3, resumed_bytes=remaining, replay_bytes=0,
                destination_inodes_preserved=True, revisions=[1, 2], held_without_today=2, automatic_renewals=4, shared_epoch_key=True,
                observed_key_signatures=12, manual_logins=0, bootstrap_role_switches=1, recovery_restarts=0, same_listener=True,
                unchanged_policies_and_enrollment=True, seconds_to_both_installed=delays, mail_logins=mail, **app_evidence)


def run_built(suite, *, quorum=False, via_monarr=False, recipient_pack=False):
    if recipient_pack and not via_monarr:
        raise ValueError("A recipient tracker test requires Monarr")
    if not __debug__:
        raise RuntimeError("Run without -O so assertions are enabled")
    files = artifacts(suite.parent.parent, suite)
    suite = files["test_helper"]
    binaries = suite.parent.parent
    original = fingerprint(files)
    _warmup(files, via_monarr)
    # This proof needs three ordinary polling cycles on one UTC date. If
    # started in the final few minutes, create fresh fixtures after rollover.
    remaining = DAY - time.time() % DAY
    if remaining < (450 if quorum else 330):
        print("Waiting for the new UTC day before enrollment", file=sys.stderr, flush=True)
        time.sleep(remaining + 1)
    assert fingerprint(artifacts(binaries, suite)) == original
    with tempfile.TemporaryDirectory(prefix="md-", dir="/tmp") as work, ExitStack() as cleanup:
        root = Path(work).resolve(strict=True)
        provider = Providers()
        cleanup.callback(provider.close)
        profiles = ServiceProfiles(suite, files["myceliumd"], root, provider=provider, renewal=True,
                                   midnight=True, epoch_quorum=quorum)
        groups = {role: HandoffRenewal(profiles, files["mycelium-renewald"], member=member)
                  for role, member in (("relay", "receiver"), ("recipient", "recipient"))}
        if quorum:
            day, slots = int(time.time()) // DAY, None
            publisher = EpochQuorum.handoff(profiles, groups, day, cleanup)
        else:
            day, slots = _configure(root, groups)
            publisher = None
        for group in groups.values():
            cleanup.enter_context(group)
        lab = Lab(root, binaries)
        cleanup.callback(lab.close)
        cleanup.callback(profiles.close)
        result = _exercise(profiles, groups, day, slots, lab, cleanup, publisher, via_monarr=via_monarr,
                           recipient_pack=recipient_pack)
        if publisher is not None:
            result["epoch_quorum"] = publisher.restart_and_retry()
            result["unchanged_member_policies_and_enrollment"] = result.pop("unchanged_policies_and_enrollment")
    assert fingerprint(artifacts(binaries, suite)) == original
    assert len(result["tracking"]["jobs"]) == 2
    result["executable_sha256"] = original
    return result


def _overnight(suite, *, via_monarr):
    """Wait before creating any identities, then follow the actual UTC clock once."""
    if not __debug__:
        raise RuntimeError("Run with assertions enabled")
    import verify_mycelium_handoff as handoff
    # Load modules that handoff imports on demand before the long wait.
    import mycelium_handoff_midnight  # noqa: F401
    import mycelium_handoff_monarr  # noqa: F401
    root = suite.parent.parent
    files = artifacts(root, suite)
    original = fingerprint(files)
    boundary = (int(time.time()) // DAY + 1) * DAY
    print(f"Waiting for UTC day {boundary // DAY}. No active test services.", file=sys.stderr, flush=True)
    while (delay := boundary - time.time() - 600) > 0:
        if delay >= DAY:
            raise RuntimeError("UTC date moved backwards")
        time.sleep(min(delay, 300))
    if not 90 <= boundary - time.time() <= 600:
        raise RuntimeError("Missed the UTC startup window")
    if fingerprint(artifacts(root, suite)) != original:
        raise RuntimeError("Executables changed while waiting")
    _warmup(files, via_monarr)
    if fingerprint(artifacts(root, suite)) != original or not 60 <= boundary - time.time() <= 600:
        raise RuntimeError("Invalid UTC window or changed startup binaries")
    result = handoff.run_built(suite, midnight_quorum=True, via_monarr=via_monarr, prebound_episode=True)
    epoch = result["renewal"]["epoch_quorum"]
    assert epoch["published_days"] == [boundary // DAY - 1, boundary // DAY]
    assert not epoch["operator_provisioned_epochs"] and result["renewal"]["actual_utc_midnight"]
    assert fingerprint(artifacts(root, suite)) == original
    result.update(executable_sha256=original, synthetic=True, separate_hosts=False)
    return result


def main():
    if not __debug__:
        raise SystemExit("Run without -O so assertions are enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--suite", type=Path, required=True)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--await-midnight-quorum", action="store_true",
                      help="Wait for the next UTC rollover and verify automatically generated keys on both days")
    mode.add_argument("--quorum", action="store_true",
                        help="Generate daily keys with three independent signer processes and a publisher")
    parser.add_argument("--via-monarr", action="store_true",
                        help="Keep Monarr running across key rotation and resume through its original profile")
    parser.add_argument("--recipient-pack", action="store_true",
                        help="Use Monarr and the third member's own tracker to check a received pack across revisions")
    args = parser.parse_args()
    if args.recipient_pack and (not args.via_monarr or args.await_midnight_quorum):
        parser.error("--recipient-pack needs --via-monarr and the same-day test")
    os.umask(0o077)
    try:
        suite = artifacts(args.bin_dir, args.suite)["test_helper"]
        with tempfile.TemporaryDirectory(prefix="my-env-", dir="/tmp") as work:
            os.environ.clear()
            os.environ.update(PATH="/usr/bin:/bin", HOME=work, TMPDIR=work, TOKIO_WORKER_THREADS="2")
            if args.await_midnight_quorum:
                result = _overnight(suite, via_monarr=args.via_monarr)
            else:
                result = run_built(suite, quorum=args.quorum, via_monarr=args.via_monarr,
                                   recipient_pack=args.recipient_pack)
    except Exception as exc:
        # A helper exception can contain a private RPC reply. Report the
        # failing call site without including its arguments or message.
        trace = exc.__traceback__
        frames = []
        while trace is not None:
            code = trace.tb_frame.f_code
            frames.append(f"{Path(code.co_filename).name}:{trace.tb_lineno}")
            trace = trace.tb_next
        raise SystemExit(f"Daily renewal failed in {' > '.join(frames)} ({type(exc).__name__})") from None
    print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
