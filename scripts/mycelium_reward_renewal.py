"""Exercise a real scheduled quorum renewal between measurement and payment."""
import base64
from contextlib import contextmanager, ExitStack
import hashlib
import json
import os
import re
import select
import stat
import subprocess
import time
from types import SimpleNamespace

from mycelium_daily_quorum import EpochQuorum

from verify_mycelium_quorum import check_private_activation, publish, stop


def _read(path):
    assert path.resolve(strict=True) == path
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as file:
        meta = os.fstat(file.fileno())
        assert stat.S_ISREG(meta.st_mode) and meta.st_uid == os.getuid()
        assert meta.st_nlink == 1 and stat.S_IMODE(meta.st_mode) == 0o600
        assert 0 < meta.st_size <= 1024 * 1024
        data = file.read(meta.st_size + 1)
        assert len(data) == meta.st_size
        return data


def _load(path):
    return json.loads(_read(path))


def _freeze(profile):
    return {name: hashlib.sha256(_read(profile / name)).digest() for name in (
        "capmail.json", "standing.scap", "member.pk8", "capmail-trust.json", "capmail.token")}


def _start(stack, binary, path, role, route, *, daily=None):
    # Keep every listener and all provisioning material in this disposable lab.
    args = [binary, "--credentials", ".", "--role", role, "--listen", "127.0.0.1:0"]
    if daily is not None:
        assert role in ("witness", "coordinator")
        args.extend(["--daily-directory", daily])
    proc = subprocess.Popen(
        args,
        cwd=path, env=dict(PATH="/usr/bin:/bin", HOME=str(path), TMPDIR=str(path)),
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    stack.callback(stop, proc)
    if not select.select([proc.stdout], [], [], 30)[0]:
        raise TimeoutError(f"{role} did not signal readiness")
    address = re.fullmatch(rb"ready (127\.0\.0\.1:[0-9]+)", proc.stdout.readline().strip())
    assert address, f"{role} startup failed"
    assert not _load(path / "nonces.json")["nonces"]
    endpoint = dict(url=f"https://{address[1].decode()}/{route}",
                    tls_root_der=base64.b64encode(_read(path / "cert.der")).decode(),
                    token=_load(path / "config.json")["token"])
    return proc, endpoint


def _verify_activation(profile, original, policy, epoch, ids):
    path = profile / "renewal-active.json"
    installed = _load(path)
    active = installed["active"]
    config = installed["config"]
    package = active["package"]
    check_private_activation(profile, path, package)
    assert active["history"] == [] and epoch["governance_generation"] == 0
    assert package["epoch"] == epoch["epoch"] and package["epoch"]["rev"] == 1
    assert package["epoch_psk"] == epoch["epoch_psk"]
    assert package["swarm_id"] == config["swarm_id"] == original["swarm_id"] == policy["swarm_id"]
    assert package["membership"] == config["membership"]
    for field in ("genesis", "certificate"):
        assert package["membership"][field] == original["membership"][field] == epoch[field]
    assert len(package["key_signatures"]) == 3
    assert {s["signer_cert_id"] for s in package["key_signatures"]} == ids

    prior = original["access"]["payload"]
    access = config["access"]["payload"]
    assert config["issuer_key"] == original["issuer_key"] == policy["issuer_key"]
    assert config["mailbox"] == original["mailbox"] == policy["mailbox"]
    assert config["access"]["signer_pubkey_b64"] == policy["issuer_key"]
    assert config["access"]["signature_b64"] != original["access"]["signature_b64"]
    assert access["lease_id"] != prior["lease_id"] and access == dict(prior, lease_id=access["lease_id"])
    assert access["scopes"] == ["reward"] and config.get("transport_permit") is None
    assert access["profile_id"] == policy["profile_id"] and access["member_key"] == policy["member_key"]
    proofs = package["membership"]["subnet_attestations"]
    assert len(proofs) == 3 and len({p["signer_pubkey_b64"] for p in proofs}) == 3
    assert all(p["payload"] == dict(lease_id=access["lease_id"], member_cert_id=access["member_id"],
                                   subnet=epoch["subnet"]) for p in proofs)


@contextmanager
def scheduled_authorities(binary, root, profile, issuer_state, channel):
    """Run three witnesses, the coordinator and the original issuer until verify()."""
    group = [root / f"role{i}" for i in range(4)]
    coordinator, *witnesses = group
    issuer = root / "issuer"
    for directory in (root, *group, issuer, profile, issuer_state):
        meta = directory.lstat()
        assert directory.resolve(strict=True) == directory and stat.S_ISDIR(meta.st_mode)
        assert meta.st_uid == os.getuid() and stat.S_IMODE(meta.st_mode) == 0o700
    assert not (profile / "renewal-active.json").exists()
    renewal = profile / "renewal.json"
    assert not renewal.exists()
    frozen = _freeze(profile)
    original = _load(profile / "capmail.json")
    assert original == _load(channel / "application/capmail.json")
    actor = original["access"]["payload"]
    epoch = _load(coordinator / "policy.json")
    assert all(_load(w / "policy.json") == epoch for w in witnesses)
    policy = dict(_load(issuer_state / "enrollment.json"), governance_generation=0, governance=[],
                  mailbox=original["mailbox"], expires_at=int(time.time()) + 43200)
    assert policy["scopes"] == actor["scopes"] == ["reward"]
    for path in [*group, issuer]:
        config = _load(path / "config.json")
        assert config["member_id"] == actor["member_id"] and config["governance_generation"] == 0
        assert config["node_pubkey_b64"] == actor["member_key"] == policy["member_key"]
        assert config["swarm_id"] == original["swarm_id"] == policy["swarm_id"]
    assert {p.name for p in issuer.iterdir()} == {"config.json", "key.der", "cert.der"}
    publish(issuer / "policy.json", policy)

    with ExitStack() as stack:
        # Run the same independent exchange as the two-member handoff.
        # No new material is provisioned in the wallet or the issuer.
        roles = SimpleNamespace(witnesses=witnesses, coordinator=coordinator, staged=[])
        env = dict(PATH="/usr/bin:/bin", HOME=str(root), TMPDIR=str(root), TOKIO_WORKER_THREADS="2")
        panel = EpochQuorum(root, binary, env, {"reward": roles}, int(time.time()) // 86400, stack)
        slot = panel.publish(1)
        servers = []
        targets = []
        for path in witnesses:
            proc, target = _start(stack, binary, path, "witness", "approve",
                                  daily=roles.daily_directories[path])
            servers.append(proc)
            targets.append(dict(target, id=_load(path / "identity.json")["id"]))
        ids = {w["id"] for w in targets}
        assert len(ids) == 3
        publish(coordinator / "witnesses.json", dict(witnesses=targets))
        proc, quorum = _start(stack, binary, coordinator, "coordinator", "renew",
                              daily=roles.daily_directories[coordinator])
        servers.append(proc)

        # Hand off the same private key by rename. Stop the online signer
        # before returning its key for offline review, including on failure.
        offline = issuer_state / "reviewer/issuer.pk8"
        online = issuer / "issuer.pk8"
        key = offline.lstat()
        assert stat.S_ISREG(key.st_mode) and key.st_nlink == 1 and stat.S_IMODE(key.st_mode) == 0o600
        offline.rename(online)
        stack.callback(online.rename, offline)
        proc, signer = _start(stack, binary, issuer, "profile-issuer", "profile")
        servers.append(proc)
        for field in ("token", "tls_root_der", "url"):
            assert len({endpoint[field] for endpoint in [*targets, quorum, signer]}) == 5
        endpoints = dict(coordinator=dict(quorum, sync_governance=True), issuer=signer)
        publish(renewal, endpoints)

        def verify():
            assert all(proc.poll() is None for proc in servers)
            assert _freeze(profile) == frozen and _load(renewal) == endpoints
            assert not offline.exists() and os.path.samestat(key, online.lstat())
            panel.check_installed(slot)
            assert all(_load(path / "policy.json") == epoch for path in group)
            _verify_activation(profile, original, policy, dict(epoch, **slot), ids)
            journals = [_load(path / "nonces.json") for path in group]
            assert all(j["epoch"] == journals[0]["epoch"] for j in journals)
            assert journals[0]["epoch"]["binding"]["rev"] == 1
            polls, *votes = [set(j["nonces"]) for j in journals]
            grants = set(_load(issuer / "nonces.json")["nonces"])
            assert votes[0] == votes[1] == votes[2] < polls
            assert len(votes[0]) == len(grants) == 1 and grants.isdisjoint(polls)
            elapsed = int(_read(channel / "schedule.elapsed"))
            assert elapsed >= 59
            return dict(scheduled_renewals=len(votes[0]), scheduled_issuer_grants=len(grants),
                        scheduled_witness_approvals=len(votes), scheduled_governance_polls=len(polls - votes[0]),
                        scheduled_elapsed_seconds=elapsed, scheduled_epoch_revision=1,
                        scheduled_profile_preserved=True, scheduled_frozen_inputs=True,
                        scheduled_distinct_authorities=len(servers),
                        scheduled_epoch_publication=dict(
                            generated_after_measurement=True, operator_provisioned_epochs=False,
                            distinct_signers=len(panel.signers), independent_member_readers=len(group),
                            seconds_to_all_documents=panel.delays[0], incomplete_quorum_held=True))

        yield verify
