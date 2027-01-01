"""Run a synthetic member's renewal quorum and profile issuer on loopback."""
import base64
from contextlib import ExitStack
import json
import os
import select
import stat
import subprocess
import time

if __package__:
    from .mycelium_handoff_profiles import _json, _loopback, _read
else:
    from mycelium_handoff_profiles import _json, _loopback, _read


def _publish(path, value):
    pending = path.with_suffix(".pending")
    with pending.open("x") as f:
        os.fchmod(f.fileno(), 0o600)
        json.dump(value, f)
        f.flush()
        os.fsync(f.fileno())
    pending.replace(path)


def _stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
    proc.stdout.close()


def _after(issued):
    # The next lease must be strictly newer than its predecessor, including
    # when two synthetic checks run within the same whole UTC second.
    delay = issued + 1 - time.time()
    if delay > 0:
        assert delay <= 2
        time.sleep(delay)


class HandoffRenewal:
    """Run a separate renewal quorum for one synthetic member of the handoff."""

    def __init__(self, profiles, binary, *, member="receiver"):
        if not __debug__:
            raise RuntimeError("Run without -O so all checks execute")
        self.env = profiles.env
        assert self.env["MYCELIUM_SYNTHETIC_LAB"] == "1"
        self.midnight = self.env.get("MYCELIUM_HANDOFF_MIDNIGHT") == "1"
        assert member == "receiver" or (member == "recipient" and self.midnight)
        self.member = member
        self.root = profiles.root if member == "receiver" else profiles.root / "recipient-renewal"
        assert self.root.resolve(strict=True) == self.root
        self.binary = binary.resolve(strict=True)
        self.witnesses = [self.root / f"witness{i}" for i in (1, 2, 3)]
        self.coordinator = self.root / "coordinator"
        self.issuer = self.root / "issuer"
        self.policy = self.issuer / "policy.json"
        self.held = self.issuer / "policy.held"
        self.profile = profiles.root / member
        self.seen = {folder: set() for folder in [*self.witnesses, self.coordinator, self.issuer]}
        self.installed = {}
        self.epochs = set()
        self.services = {}
        self.daily_directories = {}
        self.cleanup = ExitStack()
        self.withdrawn = False
        start = _json(self.coordinator / "policy.json")
        if self.env.get("MYCELIUM_HANDOFF_EPOCH_QUORUM") == "1":
            assert self.midnight and start["epoch_source"] == "daily"
            assert {"epoch", "epoch_psk", "next_epoch"}.isdisjoint(start)
            assert all(_json(p / "policy.json") == start for p in self.witnesses)
            # Only the actual publisher may supply an epoch for this case.
            self.rev = None
            self.staged = []
        else:
            self.rev = start["epoch"]["rev"]
        if self.midnight and self.rev is not None:
            tomorrow = start["next_epoch"]
            assert tomorrow["epoch"]["day"] == start["epoch"]["day"] + 1
            assert tomorrow["epoch_psk"] != start["epoch_psk"]
            assert all(_json(p / "policy.json") == start for p in self.witnesses)
            self.staged = [start["epoch"], tomorrow["epoch"]]
        policy = _json(self.policy)
        if member == "receiver":
            assert policy["handoff"] == dict(local_sha256=profiles.pins["relay"],
                                             peer_sha256=profiles.pins["recipient"])
            assert policy["peer_sha256"] == profiles.pins["sender"]
        else:
            assert "handoff" not in policy and policy["peer_sha256"] == profiles.pins["relay"]
        assert policy["local_sha256"] == profiles.pins[member]
        primary = profiles.grants[member]
        assert all(policy[k] == primary[k] for k in ("issuer_key", "swarm_id", "mailbox"))
        assert all(policy[k] == primary["access"]["payload"][k] for k in (
            "member_key", "profile_id", "server", "server_key", "scopes"))
        if not self.midnight:
            # The online issuer signs a different ordering of exactly the
            # enrolled rights. Keep the offline grant and its signature intact.
            assert policy["scopes"] == ["receive", "reward"]
            self.pinned_handoff = dict(policy["handoff"])
            _publish(self.policy, dict(policy, scopes=["reward", "receive"]))

    def _start(self, folder, role, address="127.0.0.1:0"):
        command = [self.binary, "--credentials", ".", "--role", role, "--listen", address]
        if folder in self.daily_directories:
            assert role in ("witness", "coordinator")
            command.extend(["--daily-directory", self.daily_directories[folder]])
        proc = subprocess.Popen(
            command,
            cwd=folder, env=self.env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, text=True)
        self.cleanup.callback(_stop, proc)
        # Cold executable loading is separate from the protocol deadlines.
        if not select.select([proc.stdout], [], [], 120)[0]:
            raise TimeoutError(f"synthetic {role} did not become ready")
        ready = proc.stdout.readline().split()
        assert len(ready) == 2 and ready[0] == "ready", f"synthetic {role} did not start"
        _loopback(ready[1])
        assert address == "127.0.0.1:0" or ready[1] == address
        self.services[folder] = (proc, ready[1])
        return ready[1]

    def _endpoint(self, folder, role, route):
        address = self._start(folder, role)
        assert not _json(folder / "nonces.json")["nonces"]
        return dict(url=f"https://{address}/{route}", token=_json(folder / "config.json")["token"],
                    tls_root_der=base64.b64encode(_read(folder / "cert.der")).decode())

    def __enter__(self):
        try:
            # Only the middle member's issuer needs the offline key moved.
            # The midnight recipient authority is provisioned by the fixture.
            target = self.issuer / "issuer.pk8"
            key = self.root / "recipient-authority/issuer.pk8" if self.member == "receiver" else target
            assert key.resolve(strict=True) == key and stat.S_ISREG(key.stat().st_mode)
            assert key.stat().st_nlink == 1 and key.stat().st_uid == os.getuid()
            assert stat.S_IMODE(key.stat().st_mode) == 0o600
            if key != target:
                assert not os.path.lexists(target)
                key.rename(target)
            peers = [dict(self._endpoint(p, "witness", "approve"), id=_json(p / "identity.json")["id"])
                     for p in self.witnesses]
            self.witness_ids = {p["id"] for p in peers}
            assert len(self.witness_ids) == len(self.witnesses)
            assert not os.path.lexists(self.coordinator / "witnesses.json")
            _publish(self.coordinator / "witnesses.json", dict(witnesses=peers))
            coordinator = self._endpoint(self.coordinator, "coordinator", "renew")
            issuer = self._endpoint(self.issuer, "profile-issuer", "profile")
            renewal = self.profile / "renewal.json"
            assert not os.path.lexists(renewal)
            _after(_json(self.coordinator / "policy.json")["valid_from"])
            _publish(renewal, dict(coordinator=dict(coordinator, sync_governance=True), issuer=issuer))
            return self
        except BaseException:
            self.cleanup.close()
            raise

    def __exit__(self, *exc):
        self.cleanup.close()

    def _snapshot(self):
        # The service expires nonce records after 120 seconds. Keep a union
        # across the phase changes, without including any nonce in the report.
        for folder, seen in self.seen.items():
            assert self.services[folder][0].poll() is None
            seen.update(_json(folder / "nonces.json")["nonces"])
        # A journaled request can fail at the issuer. Count actual signatures
        # separately, only on the synthetic member's installed grant.
        path = self.profile / "renewal-active.json"
        if path.exists():
            record = _json(path)
            package = record["active"]["package"]
            lease = record["config"]["access"]["payload"]["lease_id"]
            signatures = package["key_signatures"]
            proofs = package["membership"]["subnet_attestations"]
            assert len(signatures) == len(proofs) == len(self.witnesses)
            assert {s["signer_cert_id"] for s in signatures} == self.witness_ids
            assert all(p["payload"]["lease_id"] == lease for p in proofs)
            assert len({p["signer_pubkey_b64"] for p in proofs}) == len(proofs)
            self.installed[lease] = len(signatures)
            if self.midnight:
                assert package["epoch"] in self.staged
                self.epochs.add(package["epoch"]["day"])
                self.rev = package["epoch"]["rev"]

    def after_last_grant(self):
        _after(_json(self.issuer / "nonces.json")["last"])

    def revision(self):
        assert not self.midnight
        self._snapshot()
        assert self.rev in (1, 2, 3, 4) and self.withdrawn == (self.rev == 4)
        slot = _json(self.root / f"operator-revision-{self.rev + 1}.json")
        assert set(slot) == {"epoch", "epoch_psk"} and slot["epoch"]["rev"] == self.rev + 1
        self.after_last_grant()
        # No advance is advertised until all signers have the same material.
        for folder in [*self.witnesses, self.coordinator]:
            path = folder / "policy.json"
            policy = _json(path)
            assert policy["epoch"]["rev"] == self.rev and policy["governance_generation"] == 0
            assert policy["epoch"]["day"] == slot["epoch"]["day"]
            assert policy["epoch_psk"] != slot["epoch_psk"]
            _publish(path, dict(policy, **slot))
        self.rev += 1
        return self.rev

    def suspend(self):
        self._snapshot()
        assert not os.path.lexists(self.held)
        self.policy.rename(self.held)
        self.before_outage = self.seen[self.issuer].copy()

    def resume(self):
        self._snapshot()
        assert self.before_outage == self.seen[self.issuer], "issuer approved work during outage"
        assert not os.path.lexists(self.policy)
        self.held.rename(self.policy)

    def set_recipient(self, peer):
        assert not self.midnight
        self._snapshot()
        assert not self.withdrawn and self.rev in (2, 3, 4)
        policy = _json(self.policy)
        assert policy["scopes"] == ["reward", "receive"]
        if peer is None:
            # Revision 2 temporarily omits the route. Only the withdrawal
            # before revision 5 ends the exercise.
            assert self.rev in (2, 4) and policy["handoff"] == self.pinned_handoff
            del policy["handoff"]
        elif "handoff" not in policy:
            assert self.rev == 2 and peer == self.pinned_handoff["peer_sha256"]
            policy["handoff"] = dict(self.pinned_handoff)
        else:
            assert self.rev in (2, 3)
            assert policy["handoff"]["peer_sha256"] != peer
            policy["handoff"]["peer_sha256"] = peer
        # The issuer pins the exact policy digest on startup. Rebind the same
        # port with unchanged credentials, TLS identity and replay journal.
        proc, address = self.services[self.issuer]
        _stop(proc)
        before = _json(self.issuer / "nonces.json")
        _publish(self.policy, policy)
        self._start(self.issuer, "profile-issuer", address)
        assert _json(self.issuer / "nonces.json") == before
        self.withdrawn = peer is None and self.rev == 4

    def report(self):
        """Call before and after the rollover and at least once per minute for long trials."""
        self._snapshot()
        requests = self.seen[self.coordinator]
        leases = self.seen[self.witnesses[0]]
        grants = self.seen[self.issuer]
        assert all(self.seen[p] == leases for p in self.witnesses)
        assert leases <= requests and grants.isdisjoint(requests)
        assert len(grants) <= len(leases)
        report = dict(synthetic=True, loopback=True, witnesses=len(self.witnesses),
                      coordinator_nonces=len(requests), governance_polls=len(requests - leases),
                      witnessed_requests=len(leases), witness_nonces=len(leases) * len(self.witnesses),
                      observed_leases=len(self.installed), observed_key_signatures=sum(self.installed.values()),
                      issuer_grants=len(grants), issuer_policy_withdrawn=self.withdrawn,
                      staged_revision=self.rev)
        if self.midnight:
            report.update(member=self.member, observed_epoch_days=sorted(self.epochs))
        return report
