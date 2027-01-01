#!/usr/bin/env python3
"""Exercise fresh membership issuance and authenticated peer continuity on loopback.

Generates ephemeral credentials only. No Fly session, CAPMail account, outside
endpoint, existing payload, or real witness identity is used. The optional
governance case transfers newly generated data between two private test pools.
The epoch-hint case keeps both leases fresh and the signed roster unchanged.
The UTC rollover case restores expired signed state from yesterday, then uses
today's authorized second slot. It does not change clocks or wait for midnight.
"""
import argparse
import base64
from datetime import datetime
from contextlib import ExitStack
import hashlib
import json
import os
import re
from pathlib import Path
import secrets
import select
import stat
import subprocess
import tempfile
import time

from verify_mycelium_renewal import build


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(4)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(4)
    if proc.stdout:
        proc.stdout.close()


def load(path):
    return json.loads(path.read_bytes())


def publish(path, data):
    temporary = path.with_suffix(".pending")
    with temporary.open("x") as f:
        os.chmod(temporary, 0o600)
        json.dump(data, f)
    temporary.replace(path)


def wait_for(paths, clients):
    end = time.monotonic() + 16
    while not all(p.exists() and p.stat().st_size for p in paths):
        assert time.monotonic() < end and all(c.poll() is None for c in clients), "worker rendezvous failed"
        time.sleep(0.05)


def standalone_grants(binary, root, members):
    """The offline profile issuer must validate the exact renewed member."""
    def issue(authority, source, execute):
        args = [binary, "issue-access", "--authority", authority, "--bundle", source]
        result = subprocess.run(args + (["--execute"] if execute else []),
                                capture_output=True, timeout=10,
                                env=dict(PATH="/usr/bin:/bin", HOME=str(root), TMPDIR=str(root)))
        assert b"scap1." not in result.stdout + result.stderr and b"@mail." not in result.stdout + result.stderr
        return result

    # Both negative previews run while both output paths are still empty.
    for i, member in enumerate(members):
        assert not (member / "application/capmail.json").exists()
        wrong = issue(root / f"pair{1 - i}/offline", member / "application", False)
        assert wrong.returncode != 0
    permits = []
    for i, member in enumerate(members):
        authority = root / f"pair{i}/offline"
        bundle = member / "application"
        target = bundle / "capmail.json"
        assert not target.exists()
        preview = issue(authority, bundle, False)
        assert preview.returncode == 0 and not json.loads(preview.stdout)["signed"]
        assert not target.exists()
        signed = issue(authority, bundle, True)
        assert signed.returncode == 0 and json.loads(signed.stdout)["signed"]
        profile = load(target)
        assert "epoch_psk" not in profile and "lease" not in profile
        access = profile["access"]["payload"]
        membership = load(bundle / "request.json")["membership"]
        assert access["member_id"] == membership["certificate"]["cert_id"]
        proofs = membership["subnet_attestations"]
        assert len(proofs) == 2 and all(p["payload"]["lease_id"] == access["lease_id"] for p in proofs)
        assert access["scopes"] == (["export"] if i == 0 else ["receive"])
        permit = profile["transport_permit"]
        assert permit["export"] == (i == 0) and permit["receive"] == (i == 1)
        assert permit["peer_sha256"] == access["peer_sha256"]
        permits.append(permit)
    assert permits[0]["peer_sha256"] == permits[1]["local_sha256"]
    assert permits[1]["peer_sha256"] == permits[0]["local_sha256"]


def observe_transfer(root, proc, release_revision):
    """Catch transient namespace changes even when endpoint inventories match."""
    from verify_mycelium_standalone import changes, inventory

    source, dest = root / "pools/s", root / "pools/d"
    def ready(name):
        wait_for([root / f"{name}.ready"], [proc])

    def release(name):
        (root / f"{name}.go").touch(mode=0o600, exist_ok=False)

    ready("adopt")
    with changes(source) as source_changed:
        original = inventory(source)
        assert list(original) == [source / "original.bin"]
        with changes(dest) as denied_changed:
            release("adopt")
            ready("initial-grants")
            release_revision()
            release("initial-grants")
            ready("allocate")
            assert not denied_changed() and not inventory(dest), "allocation before authorization"
        # This is the sole interval allowed to create the receiver's file.
        release("allocate")
        ready("resume")
        with changes(dest) as resumed_changed:
            partial = inventory(dest)
            assert len(partial) == 1
            assert next(iter(partial)).stat().st_size == 0, "data arrived before monitoring"
            release("resume")
            stdout, _ = proc.communicate(timeout=25)
            assert not resumed_changed(), "receiver namespace changed during transfer, revocation or resume"
            assert inventory(dest) == partial
        assert not source_changed(), "source namespace changed during adoption or transfer"
        assert inventory(source) == original
    return stdout


def start_profile_issuer(profile, coordinator, running, start):
    """Provision one member's online issuer after the offline issuer has finished."""
    issuer = profile.with_name(profile.name + "-issuer")
    offline = coordinator.parent / "offline"
    assert stat.S_ISDIR(issuer.lstat().st_mode) and stat.S_IMODE(issuer.lstat().st_mode) == 0o700
    assert {entry.name for entry in issuer.iterdir()} == {"cert.der", "key.der"}
    policy = load(offline / "policy.json")
    config = load(coordinator / "config.json")
    assert config["governance_generation"] == policy["governance_generation"] == 2
    assert config["swarm_id"] == policy["swarm_id"]
    assert config["node_pubkey_b64"] == policy["member_key"]
    assert config["member_id"] == load(profile / "capmail.json")["access"]["payload"]["member_id"]
    mailbox = load(profile / "capmail-trust.json")["mailbox"]
    publish(issuer / "config.json", dict(config, token=secrets.token_hex(32)))
    publish(issuer / "policy.json", dict(policy, mailbox=mailbox, expires_at=int(time.time()) + 43200))
    (offline / "issuer.pk8").rename(issuer / "issuer.pk8")
    running[issuer] = start(issuer, "profile-issuer")
    assert not load(issuer / "nonces.json")["nonces"]

    def endpoint(path, route):
        process, address = running[path]
        assert process.poll() is None and address.startswith("127.0.0.1:")
        return dict(url=f"https://{address}/{route}", token=load(path / "config.json")["token"],
                    tls_root_der=base64.b64encode((path / "cert.der").read_bytes()).decode())

    renewal = profile / "renewal.json"
    assert not renewal.exists()
    publish(renewal, dict(coordinator=dict(endpoint(coordinator, "renew"), sync_governance=True),
                          issuer=endpoint(issuer, "profile")))
    for path in [renewal, *(issuer / name for name in ("issuer.pk8", "cert.der", "key.der",
                                                       "config.json", "policy.json"))]:
        meta = path.lstat()
        assert stat.S_ISREG(meta.st_mode) and stat.S_IMODE(meta.st_mode) == 0o600 and meta.st_nlink == 1
    return issuer


def frozen_inputs(profile):
    return {name: hashlib.sha256((profile / name).read_bytes()).digest() for name in (
        "capmail.json", "standing.scap", "member.pk8", "capmail.token", "capmail-trust.json",
        "governance.json", "renewal.json")}


def check_private_activation(profile, path, package):
    # Inspect only the synthetic member profile, never a shared payload pool.
    # A second copy in a pending file, SQLite journal or backup is a failure.
    epoch = package["epoch_psk"].encode()
    key = base64.b64decode(epoch, validate=True)
    assert len(key) == 32 and any(key)
    lease = package["lease"].encode()
    prior = (profile / "standing.scap").read_bytes().strip()
    assert lease.startswith(b"scap1.") and lease != prior
    endpoints = load(profile / "renewal.json")
    member = (profile / "member.pk8").read_bytes()
    expected_files = [
        (epoch, path), (lease, path), (prior, profile / "standing.scap"),
        (member, profile / "member.pk8"),
        ((profile / "capmail.token").read_bytes().strip(), profile / "capmail.token"),
        *((e["token"].encode(), profile / "renewal.json") for e in endpoints.values()),
    ]
    for entry in profile.rglob("*"):
        meta = entry.lstat()
        if not stat.S_ISREG(meta.st_mode):
            continue
        data = entry.read_bytes()
        assert key not in data and base64.b64encode(member) not in data
        for secret, expected in expected_files:
            assert data.count(secret) == int(entry == expected)


def check_profile_grant(profile, group, issuer, frozen):
    """Verify the installed identity, reciprocal permit and exact active epoch."""
    assert frozen_inputs(profile) == frozen
    original = load(profile / "capmail.json")
    active_file = profile / "renewal-active.json"
    meta = active_file.lstat()
    assert stat.S_ISREG(meta.st_mode) and stat.S_IMODE(meta.st_mode) == 0o600 and meta.st_nlink == 1
    installed = load(active_file)
    renewed = installed["config"]
    package = installed["active"]["package"]
    check_private_activation(profile, active_file, package)
    assert len(installed["active"]["predecessor"]) == 64
    policy = load(issuer / "policy.json")
    coordinator_policy = load(group[0] / "policy.json")
    assert installed["active"]["history"] == policy["governance"] == coordinator_policy["governance"]
    assert re.fullmatch(r"[0-9a-f]{64}", installed["active"]["base"])
    assert package["epoch"] == coordinator_policy["epoch"]
    assert package["epoch_psk"] == coordinator_policy["epoch_psk"]
    assert len(package["key_signatures"]) == 2
    assert package["membership"] == renewed["membership"]
    assert package["swarm_id"] == renewed["swarm_id"] == policy["swarm_id"]
    assert renewed["issuer_key"] == policy["issuer_key"] == original["issuer_key"]
    assert renewed["mailbox"] == policy["mailbox"] == original["mailbox"]
    assert renewed["access"]["signer_pubkey_b64"] == policy["issuer_key"]
    assert renewed["access"]["swarm_id_hex"] == package["swarm_id"]
    assert renewed["membership"]["certificate"] == coordinator_policy["certificate"]
    prior_access = original["access"]["payload"]
    access = renewed["access"]["payload"]
    assert access["lease_id"] != prior_access["lease_id"]
    assert access == dict(prior_access, lease_id=access["lease_id"])
    assert access["member_id"] == load(issuer / "config.json")["member_id"]
    assert access["member_key"] == policy["member_key"] and access["profile_id"] == policy["profile_id"]
    assert access["scopes"] == policy["scopes"]
    permit = renewed["transport_permit"]
    assert permit["governance_generation"] == 2 and permit["signature"] != original["transport_permit"]["signature"]
    assert permit["approval"] == hashlib.sha256(renewed["access"]["signature_b64"].encode()).hexdigest()
    assert permit["local_sha256"] == policy["local_sha256"] and permit["peer_sha256"] == policy["peer_sha256"]
    assert permit["export"] == ("export" in access["scopes"])
    assert permit["receive"] == ("receive" in access["scopes"])
    assert all(proof["payload"]["lease_id"] == access["lease_id"]
               for proof in renewed["membership"]["subnet_attestations"])
    assert len(renewed["membership"]["subnet_attestations"]) == 2
    return installed


def check_revision_pins(prior, after):
    """Only the live quorum may move from revision 1 to 2 on the same roster."""
    assert after[3] == prior[3], "retired witness journal changed"
    old, new = prior[0]["epoch"], after[0]["epoch"]
    assert all(j["epoch"] == old for j in prior[:3])
    assert all(j["epoch"] == new for j in after[:3])
    assert new == dict(old, binding=new["binding"])
    before, current = old["binding"], new["binding"]
    assert before["rev"] == 1
    assert before["epoch_digest"] != current["epoch_digest"] and before["key_digest"] != current["key_digest"]
    assert current == dict(before, rev=2, epoch_digest=current["epoch_digest"], key_digest=current["key_digest"])


def verify_profile_renewal(profile, group, issuer, prior, frozen):
    """Prove the active quorum and separate issuer signed a fresh profile grant."""
    check_profile_grant(profile, group, issuer, frozen)
    after = [load(path / "nonces.json") for path in group]
    check_revision_pins(prior, after)
    assert all(before["nonces"].items() <= now["nonces"].items()
               for now, before in zip(after, prior))
    added = [set(now["nonces"]) - set(before["nonces"]) for now, before in zip(after, prior)]
    # A governance poll precedes every refresh of an enrolled member,
    # even while the permit and standing are still current.
    # Includes two checks per member against the pre-commit recovery database.
    # Receiver mailbox denials precede provisioning its renewal services.
    polls = 6 if profile.name == "sender" else 4
    assert len(added[0]) == polls + 2
    assert len(added[1]) == 2 and added[1] == added[2] < added[0]
    signed = set(load(issuer / "nonces.json")["nonces"])
    assert len(signed) == 2 and signed.isdisjoint(after[0]["nonces"])
    return dict(governance_polls=polls, quorum_renewals=2, witness_approvals=4, issuer_grants=2)


def issued_pair(suite, root, env, members, issuer, groups, running, start, *, wall_clock=False, integrated=False):
    """Use the same member keys and renewed leases in real standalone profiles.

    The real mailbox verifier talks to a synthetic HTTPS server on loopback.
    The CLI still issues and signs the actual reciprocal permits.
    """
    def case(name):
        test = "pair::tests::lab::" + name
        proc = subprocess.Popen([suite, "--ignored", "--exact", test], cwd=root,
                                env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        try:
            if name == "transfer":
                try:
                    output = observe_transfer(root, proc, release_revision)
                except AssertionError:
                    if proc.poll() in (None, 0):
                        raise
                    output, _ = proc.communicate(timeout=2)
            else:
                output, _ = proc.communicate(timeout=40)
            # Keep profile contents private while reporting a failing source line.
            location = re.search(rb"([a-z0-9_]+[.]rs:[0-9]+:[0-9]+)", output)
            where = location[1].decode() if location else "test missing or interrupted"
            assert proc.returncode == 0 and b"1 passed; 0 failed" in output, (test, where)
        finally:
            stop(proc)

    def wait_for_issuance():
        # A successor must have a later whole-second issue time even on
        # fast loopback. Never accelerate the validity clock or shorten TTLs.
        last = max(load(group[0] / "nonces.json")["last"] for group in groups)
        time.sleep(max(0, last + 1 - time.time()))

    def release_revision():
        from mycelium_timer import _stage_revision
        wait_for_issuance()
        _stage_revision(root, groups)

    case("prepare")
    pins = load(root / "pair-pins.json")
    assert len(pins) == 2 and pins[0]["local_sha256"] != pins[1]["local_sha256"]
    profiles = [root / "sender", root / "receiver"]
    for i, profile in enumerate(profiles):
        policy_file = root / f"pair{i}/offline/policy.json"
        policy = load(policy_file)
        assert policy["member_key"] == (members[i] / "lab-member.pub").read_text()
        assert policy["governance_generation"] == len(policy["governance"]) == 2
        policy.update(profile_id=pins[i]["profile_id"], local_sha256=pins[i]["local_sha256"],
                      peer_sha256=pins[1-i]["local_sha256"])
        publish(policy_file, policy)
        trust = {key: policy[key] for key in ("server", "server_key", "issuer_key", "swarm_id")}
        trust["mailbox"] = f"member{i}@mail.example.test"
        publish(profile / "capmail-trust.json", trust)
        publish(profile / "governance.json", policy["governance"])
        token = profile / "capmail.token"
        with token.open("x") as stream:
            os.fchmod(stream.fileno(), 0o600)
            stream.write(f"mbx_lab_only_member_{i}_private_synthetic_00000000001")

    standalone_grants(issuer, root, members)
    for profile, member in zip(profiles, members):
        (member / "lab-member.der").rename(profile / "member.pk8")
        for filename in ("capmail.json", "standing.scap"):
            (member / "application" / filename).rename(profile / filename)
    # Keep both final coordinators and their original witnesses online. Each
    # additional issuer has a distinct synthetic TLS key and bearer, never
    # supplied in process arguments, environment variables or the report.
    prior = [[load(path / "nonces.json") for path in group] for group in groups]
    issuers = [start_profile_issuer(p, group[0], running, start) for p, group in zip(profiles, groups)]
    frozen = [frozen_inputs(p) for p in profiles]
    assert len({load(path / "config.json")["token"] for path in running}) == len(running)
    assert len({(path / "cert.der").read_bytes() for path in running}) == len(running)
    wait_for_issuance()
    assert all(proc.poll() is None for proc, _ in running.values())
    if wall_clock:
        from mycelium_timer import timed_pair
        return timed_pair(root, suite, issuer.parent, env, groups, issuers, frozen, check_profile_grant,
                          integrated=integrated)
    normal = {path / "policy.json": load(path / "policy.json")
              for group in groups for path in group[:3]}
    case("transfer")
    revision = load(root / "operator-revision.json")
    assert all(load(path) == dict(policy, **revision) for path, policy in normal.items())
    assert all(proc.poll() is None for proc, _ in running.values())
    report = load(root / "pair-result.json")
    # Report only the test's counters and boolean outcomes. Neither config
    # documents nor free-form strings from the child may reach stdout.
    assert all(isinstance(v, int) for k, v in report.items() if k != "mailbox")
    assert all(isinstance(v, int) for k, v in report["mailbox"].items() if k not in ("explicit", "implicit"))
    assert report["governance_generation"] == report["member_transport_version"] == 2
    assert report["verified"] and report["original_inode_preserved"] and report["resumed_in_place"]
    assert report["allocation_markers_preserved"]
    assert report["discovery_pin_blocked_bearer"] and report["authority_withdrawn_before_allocation"]
    assert report["revocation_blocked_next_block"] and report["reauthenticated_before_resume"]
    mail = report["mailbox"]
    assert mail["explicit"] == [5, 5] and mail["implicit"] == [6, 5]
    assert mail["denied"] == 3 and mail["revoked"] == mail["wrong_selector"] == mail["domain_denied"] == 1
    assert mail["unexpected"] == 0 and mail["discovered"] == 13 and mail["successful"] == 21
    assert report["auto_renewed_profiles"] == 2 and report["matching_epoch_installed"]
    assert report["prior_grants_held"]
    assert report["timer_passes"] == 4 and report["epoch_permit_replacements"] == 2
    assert report["recovered_pending_profiles"] == report["tampered_epoch_denials"] == 2
    report["renewal_receipts"] = [
        verify_profile_renewal(p, group, service, before, initial)
        for p, group, service, before, initial in zip(profiles, groups, issuers, prior, frozen)
    ]
    assert report["sender_objects"] == report["receiver_objects"] == 1
    assert report["sender_bindings"] == 2 and report["receiver_bindings"] == 1
    assert report["observed_from_empty_inode"]
    assert report["mid_transfer_renewals"] == report["permit_reconnects"] == 2
    assert report["single_writer_during_renewals"] and report["export_deadline_preserved"]
    assert report["idle_channel_revoked"] and report["terminal_denial_dropped_channel"]
    assert report["received_bytes"] == 3 * 16384 + 42 and report["replay_bytes"] == 0
    assert report["bytes_after_reauthentication"] == 42
    report["directory_events"] = dict(source_unchanged=True, no_unauthorized_allocation=True,
                                      resume_and_replay_unchanged=True)
    return report


def epoch_state(group, revision, rejected=None):
    """Two signed governance polls and exactly one quorum grant per revision."""
    rounds = revision + 1
    journals = [load(path / "nonces.json") for path in group]
    collector, first, second = [set(j["nonces"]) for j in journals]
    if rejected is not None:
        # A failed round was consumed by the coordinator. Neither witness
        # could select an authorized key at that point.
        assert rejected in collector and rejected not in first | second
        collector.remove(rejected)
    assert len(collector) == 3 * rounds and len(first) == rounds
    assert first == second < collector
    pin = journals[0]["epoch"]
    assert all(j["epoch"] == pin for j in journals)
    assert len(pin["history"]) == 1 and pin["binding"]["rev"] == revision
    policy = load(group[0] / "policy.json")
    assert all(load(p / "policy.json") == policy for p in group)
    assert policy["governance_generation"] == 0 and not policy["governance"]
    selected = policy if rejected is None else policy["next_epoch"]
    if rejected is not None:
        assert set(selected) == {"epoch", "epoch_psk"}
        assert policy["epoch"]["day"] + 1 == selected["epoch"]["day"] == int(time.time()) // 86400
        assert policy["epoch"]["rev"] == 7 and policy["epoch_psk"] != selected["epoch_psk"]
    assert policy["lease_seconds"] == 21600 and selected["epoch"]["rev"] == revision
    assert pin["binding"]["day"] == selected["epoch"]["day"]
    assert pin["member"] == policy["certificate"]["cert_id"]
    if revision == 0:
        # A change in certificate, signer set, policy duration or eligibility
        # would give the worker a reason to refresh unrelated to the hint.
        following = load(group[0] / "next.json")
        assert all(load(p / "next.json") == following for p in group)
        if rejected is None:
            assert following == dict(policy, epoch=following["epoch"], epoch_psk=following["epoch_psk"])
            assert following["epoch_psk"] != selected["epoch_psk"]
        else:
            assert following == dict(policy, next_epoch=following["next_epoch"])
            assert following["next_epoch"]["epoch_psk"] != selected["epoch_psk"]
    return pin, collector, first


def run(suite, executable, root, pair_suite=None, *, epoch_hint=False, wall_clock=False, integrated=False,
        utc_rollover=False):
    governance = pair_suite is not None
    epoch_hint = epoch_hint or utc_rollover
    assert not (governance and epoch_hint)
    env = dict(PATH="/usr/bin:/bin", HOME=str(root), TMPDIR=str(root), MYCELIUM_SYNTHETIC_LAB="1")
    if governance:
        env["LAB_GOVERNANCE"] = "1"
    if wall_clock:
        assert governance
    if epoch_hint:
        env["LAB_EPOCH_HINT"] = "1"
    if utc_rollover:
        env["LAB_UTC_ROLLOVER"] = "1"
    with ExitStack() as cleanup:
        def spawn(args, directory, **kwargs):
            proc = subprocess.Popen(args, cwd=directory, **kwargs)
            cleanup.callback(stop, proc)
            return proc

        def lab(directory, case, **extra):
            return spawn([suite, "--ignored", "--exact", "live::tests::lab::" + case],
                         directory, env=dict(env, **extra),
                         stdout=subprocess.DEVNULL if epoch_hint else None,
                         stderr=subprocess.DEVNULL if epoch_hint else None)

        def start(path, role, address="127.0.0.1:0"):
            proc = spawn([executable, "--credentials", ".", "--role", role, "--listen", address],
                         path, env=env, stdout=subprocess.PIPE, text=True,
                         stderr=subprocess.DEVNULL if epoch_hint else None)
            # The journal must be durable before readiness. Cold process startup
            # is separate from signed HTTP, quorum and transfer deadlines.
            if not select.select([proc.stdout], [], [], 30)[0]:
                raise TimeoutError(f"{role} startup timed out (exit={proc.poll()}, "
                                   f"journal={(path / 'nonces.json').is_file()})")
            ready = proc.stdout.readline().strip().split()
            assert len(ready) == 2 and ready[0] == "ready" and ready[1].startswith("127.0.0.1:")
            return proc, ready[1]

        members = [root / f"member{i}" for i in range(2)]
        for member in members:
            member.mkdir(mode=0o700)
            assert lab(member, "member_key").wait(15) == 0
        public = [(m / "lab-member.pub").read_text() for m in members]
        assert lab(root, "quorum_setup", LAB_PUBLIC=public[0], LAB_OTHER_PUBLIC=public[1]).wait(15) == 0
        roles = 3 if epoch_hint else 4
        groups = [[root / f"pair{i}/role{j}" for j in range(roles)] for i in range(2)]
        clients, coordinators, running = [], [], {}
        for i, group in enumerate(groups):
            coordinator = group[0]
            assert not (coordinator / "witness.der").exists() and not (coordinator / "bundle.json").exists()
            (coordinator.parent / "bootstrap.json").replace(members[i] / "bootstrap.json")
            endpoints = []
            for slot, path in enumerate(group[1:], 1):
                if utc_rollover:
                    # Preserve a valid coordinator policy. Both witnesses in
                    # one group lack today's slot. In the other group they
                    # have a signed summary but yesterday's key was reused.
                    policy = load(path / "policy.json")
                    assert policy == load(coordinator / "policy.json")
                    if i == 0:
                        del policy["next_epoch"]
                    else:
                        policy["next_epoch"]["epoch_psk"] = policy["epoch_psk"]
                    publish(path / "policy.json", policy)
                proc, address = start(path, "witness")
                running[path] = (proc, address)
                endpoints.append(dict(id=load(path / "identity.json")["id"],
                                      url=f"https://{address}/approve",
                                      tls_root_der=base64.b64encode((path / "cert.der").read_bytes()).decode(),
                                      token=load(path / "config.json")["token"]))
                if governance or epoch_hint:
                    continue
                # Group A has one signer online. Group B has two who disagree.
                if slot == 3 or (i == 0 and slot == 2):
                    stop(proc)
                    if slot == 2:
                        recover_address = address
                if i == 1 and slot == 2:
                    original = load(path / "policy.json")
                    publish(path / "policy.json", dict(original, lease_seconds=140))
            publish(coordinator / "witnesses.json", dict(witnesses=endpoints))
            running[coordinator] = start(coordinator, "coordinator")
            coordinators.append(running[coordinator])

        for i, (_, address) in enumerate(coordinators):
            clients.append(lab(members[i], "member_renew", LAB_RELAY=address, LAB_PAIR=str(i)))
        failed = [None, None]
        if utc_rollover:
            wait_for([m / "rejected.json" for m in members], clients)
            for i, group in enumerate(groups):
                failed[i] = load(members[i] / "rejected.json")
                prior = load(group[0] / "nonces.json")
                assert set(prior["nonces"]) == {failed[i]}
                assert prior["epoch"]["binding"]["rev"] == 0
                assert prior["epoch"]["binding"]["day"] == int(time.time()) // 86400
                proc, address = coordinators[i]
                stop(proc)
                for path in group[1:]:
                    assert not load(path / "nonces.json")["nonces"]
                    publish(path / "policy.json", load(group[0] / "policy.json"))
                running[group[0]] = start(group[0], "coordinator", address)
                assert load(group[0] / "nonces.json") == prior
            for m in members:
                (m / "retry").write_text("1")
        if not governance and not epoch_hint:
            wait_for([m / "rejected.json" for m in members], clients)
            for i, group in enumerate(groups):
                nonce = load(members[i] / "rejected.json")["payload"]["nonce"]
                reserved = [nonce in load(path / "nonces.json")["nonces"] for path in group]
                # Once two sockets fail the collector cancels the last outstanding
                # call. The single healthy witness need not receive that first round.
                assert reserved[0] and not reserved[3] and reserved[2] == (i == 1)
                if i == 1:
                    assert reserved[1]
                # Both coordinators must remember their failed rounds across restart.
                proc, address = coordinators[i]
                stop(proc)
                start(group[0], "coordinator", address)
            start(groups[0][2], "witness", recover_address)
            publish(groups[1][2] / "policy.json", original)
            for m in members:
                (m / "retry").write_text("1")
        wait_for([m / "verified0" for m in members], clients)
        if epoch_hint:
            initial = [epoch_state(group, 0, rejected) for group, rejected in zip(groups, failed)]
            assert initial[0][0]["member"] != initial[1][0]["member"]
            assert initial[0][0]["binding"] == initial[1][0]["binding"]
        # A previously authorized revision is now released by the operator.
        # Neither the lease IDs nor any new lease signatures exist on disk.
        if governance:
            # Leave the removed signer online at its pinned address. Neither a
            # member nor its worker is restarted. Only operators repin config.
            checkpoint = load(groups[0][0] / "next.json")["governance"][-1]
            switch = datetime.fromisoformat(checkpoint["payload"]["issued_at"].replace("Z", "+00:00"))
            time.sleep(max(0, switch.timestamp() - time.time()))
        for group in groups:
            for index, path in enumerate(group):
                if governance and index == 3:
                    continue
                if governance:
                    proc, address = running[path]
                    stop(proc)
                    publish(path / "config.json", dict(load(path / "config.json"), governance_generation=2))
                (path / "next.json").replace(path / "policy.json")
                if governance:
                    running[path] = start(path, "witness" if index else "coordinator", address)
        for client in clients:
            assert client.wait(80) == 0
        for member, group in zip(members, groups):
            result = load(member / "membership-result.json")
            assert result["renewed_before_expiry"] and result["listener_preserved"]
            assert result["epoch_revision"] == 1 and result["state_after"] == "ACTIVE"
            assert result["denied_wrong_token"] and not result["repeated_request"]
            assert (member / "verified1").read_text() == "1"
            journal = [set(load(p / "nonces.json")["nonces"]) for p in group]
            if epoch_hint:
                assert result["governance_generation"] == 0
                assert (member / "addr0").read_bytes() == (member / "addr1").read_bytes()
                old, polls, grants = initial[members.index(member)]
                pin, observed, signed = epoch_state(group, 1, failed[members.index(member)])
                assert polls < observed and grants < signed
                assert pin == dict(old, binding=pin["binding"])
                assert pin["binding"]["day"] == old["binding"]["day"]
                assert pin["binding"]["key_digest"] != old["binding"]["key_digest"]
                assert all(running[p][0].poll() is None for p in group)
            elif governance:
                assert result["governance_generation"] == 2
                assert len(journal[0]) == 6  # One probe, three worker polls and two leases
                assert len(journal[1]) == 2 and journal[1] == journal[2] < journal[0]
                assert len(journal[3]) == 1 and journal[3] < journal[1]
                assert running[group[3]][0].poll() is None
                pins = [load(p / "nonces.json")["epoch"] for p in group]
                assert pins[0] == pins[1] == pins[2] and len(pins[0]["history"]) == 3
                assert pins[3]["history"] == pins[0]["history"][:2]
                assert pins[0]["history"][-1] == pins[0]["binding"]["governance_digest"]
            else:
                assert len(journal[0]) == 3 and not journal[3]
                failed = load(member / "rejected.json")["payload"]["nonce"]
                required = journal[0] - {failed}
                assert len(required) == 2
                assert all(required <= observed <= journal[0] for observed in journal[1:3])
                assert len(journal[2]) == (2 if member == members[0] else 3)
            assert all(not (p / "bundle.json").exists() for p in group)
        if governance:
            transfer = issued_pair(pair_suite, root, env, members, executable.with_name("myceliumd"),
                                   groups, running, start, wall_clock=wall_clock, integrated=integrated)
            assert all(proc.poll() is None for proc, _ in running.values())
            return dict(standalone_member_transfer=transfer, mailbox_probe="loopback_https_mcp", live_mailbox=False,
                        standalone_profile_grants=6, offline_profile_grants=2, online_profile_grants=4,
                        swapped_applications_denied=True,
                        reciprocal_permits=True, synthetic=True, loopback=True, distinct_machines=1,
                        members=2, roster=[5, 4], governance_generations=[0, 1, 2],
                        witness_thresholds=[3, 2], retired_witness_still_online=True,
                        poll_replay_denied=True, cross_domain_rejected=True,
                        preissued_active_leases=0, quorum_grants=8, rekey_before_half_life=True,
                        authenticated_peer_exchanges=4, revisions=[0, 1, 2],
                        listeners_preserved=True,
                        operator_provisioned_epochs=True, mailbox_used=True)
        standalone_grants(executable.with_name("myceliumd"), root, members)
        if epoch_hint:
            report = dict(synthetic=True, loopback=True, distinct_machines=1, members=2, roster=4,
                        eligible_online_per_member=2, governance_generation=0, unchanged_genesis=True,
                        preissued_active_leases=0, initial_lease_seconds=21600, epoch_hint=True,
                        same_utc_day=True, revisions=[0, 1], rekey_before_half_life=True,
                        governance_polls=8, quorum_grants=4, unchanged_hint_renewals=0,
                        authenticated_peer_exchanges=4, listeners_preserved=True,
                        standalone_profile_grants=2, swapped_applications_denied=True,
                        reciprocal_permits=True, operator_provisioned_epochs=True, mailbox_used=False)
            if utc_rollover:
                report.update(utc_rollover=True, same_utc_day=False, revisions=[7, 0, 1],
                              expired_prior_profiles=2, utc_days_per_member=2, live_midnight_crossing=False,
                              accelerated_clock=False, nested_slot_grants=4, rollback_denials=2,
                              missing_slot_refused=True, reused_epoch_key_refused=True,
                              coordinator_restarts=2, replay_denials_after_restart=2)
            return report
        return dict(standalone_profile_grants=2, swapped_applications_denied=True,
                    reciprocal_permits=True, synthetic=True, loopback=True, distinct_machines=1, members=2, roster=4,
                    eligible_online_per_member=2, preissued_active_leases=0,
                    quorum_grants=4, insufficient_quorum_denied=True,
                    contradictory_approvals_denied=True, replay_denied_after_restart=True,
                    authenticated_peer_exchanges=4, revisions=[0, 1], listeners_preserved=True,
                    operator_provisioned_epochs=True, mailbox_used=False)


def prebuilt(bin_dir, pair, membership):
    """Check trusted, freshly built executables before starting any members."""
    from verify_mycelium_services import artifacts, fingerprint

    files = artifacts(bin_dir, pair, membership)
    original = fingerprint(files)
    cases = {
        "test_helper": ("pair::tests::lab::prepare", "pair::tests::lab::transfer"),
        "membership_helper": tuple("live::tests::lab::" + case
                                   for case in ("member_key", "member_renew", "quorum_setup")),
    }
    with tempfile.TemporaryDirectory(prefix="my-help-", dir="/tmp") as work:
        env = dict(PATH="/usr/bin:/bin", HOME=work, TMPDIR=work, TOKIO_WORKER_THREADS="2")
        for role, path in files.items():
            args = ["--list", "--ignored"] if role in cases else ["--help"]
            lines = subprocess.check_output([path, *args], cwd=work, env=env, stdin=subprocess.DEVNULL,
                                            timeout=180, text=True).splitlines()
            if any(f"{case}: test" not in lines for case in cases.get(role, ())):
                raise ValueError("Missing membership rehearsal cases")

    def confirm():
        if original != fingerprint(artifacts(bin_dir, pair, membership)):
            raise RuntimeError("Membership rehearsal executables changed")
        return original

    confirm()
    return files["membership_helper"], files["mycelium-renewald"], files["test_helper"], confirm


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O so assertions are enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, help="Local trusted build with all five programs")
    parser.add_argument("--suite", type=Path, help="Matching myceliumd test executable in deps")
    parser.add_argument("--membership-suite", type=Path, help="Matching monarr_swarm test executable in deps")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--governance", action="store_true", help="Rotate a five-witness roster to four")
    mode.add_argument("--epoch-hint", action="store_true", help="Rekey fresh six-hour leases on an unchanged roster")
    mode.add_argument("--utc-rollover", action="store_true",
                      help="Restore yesterday's signed state and verify today's revision reset on loopback")
    mode.add_argument("--wall-clock", action="store_true",
                      help="Run both real service timers through a rekey and mailbox withdrawal on loopback")
    mode.add_argument("--integrated-timers", action="store_true",
                      help="Exercise normal member timers with Monarr and two active MonarrBT cross-seeds")
    options = parser.parse_args()
    wall_clock = options.wall_clock or options.integrated_timers
    os.umask(0o077)
    paths = options.bin_dir, options.suite, options.membership_suite
    confirm = None
    if any(paths):
        if not all(paths):
            parser.error("Provide --bin-dir, --suite and --membership-suite together")
        try:
            suite, relay, pair, confirm = prebuilt(*paths)
        except (ValueError, OSError) as exc:
            parser.error(str(exc))
        pair_suite = pair if options.governance or wall_clock else None
    else:
        suite, relay, pair_suite = build(quorum=True, governance=options.governance or wall_clock,
                                         storage=wall_clock, integrated=options.integrated_timers)
    # All newly issued revisions must be on the same UTC day.
    remaining = 86400 - time.time() % 86400
    minimum = 480 if wall_clock else 100
    if remaining < minimum:
        time.sleep(remaining + 1)
    # Both broker sockets must fit within Darwin's Unix socket path limit.
    with tempfile.TemporaryDirectory(prefix="my-quorum-", dir="/tmp") as work:
        if confirm:
            confirm()
        result = run(suite, relay, Path(work).resolve(), pair_suite, epoch_hint=options.epoch_hint,
                     wall_clock=wall_clock, integrated=options.integrated_timers, utc_rollover=options.utc_rollover)
        if confirm:
            result["executable_sha256"] = confirm()
        print(json.dumps(result, sort_keys=True))
