"""Run two unaccelerated service loops on freshly issued synthetic identities."""
from contextlib import ExitStack
import hashlib
import json
import os
import re
import subprocess
import time

from mycelium_timer_pool import timer_pool
from verify_mycelium_standalone import channel, identity

ROLES = ("sender", "receiver")


def _read(path):
    return json.loads(path.read_bytes())


def _stage_revision(root, groups):
    # The operator's higher same-day revision goes to active witnesses first.
    # The coordinator can only advertise it after the witnesses are ready.
    revision = _read(root / "operator-revision.json")
    assert set(revision) == {"epoch", "epoch_psk"} and revision["epoch"]["rev"] == 2
    for index in (1, 2, 0):
        for group in groups:
            path = group[index] / "policy.json"
            policy = _read(path)
            assert policy["epoch"]["rev"] == 1 and policy["epoch"]["day"] == revision["epoch"]["day"]
            assert policy["epoch_psk"] != revision["epoch_psk"] and policy["lease_seconds"] == 21600
            assert policy["governance_generation"] == 2
            pending = path.with_suffix(".pending")
            with pending.open("x") as f:
                os.fchmod(f.fileno(), 0o600)
                json.dump(dict(policy, **revision), f)
                f.flush()
                os.fsync(f.fileno())
            pending.replace(path)


def _mail(root, role, accepted, denied):
    observed = _read(root / (role + ".mail.json"))
    assert observed["discovered"] == accepted + denied and observed["successful"] == 2 * accepted
    assert observed["revoked"] == observed["denied"] == denied
    assert observed["unexpected"] == observed["domain_denied"] == observed["wrong_selector"] == 0
    assert observed["implicit"] == observed["explicit"] == [accepted if name == role else 0 for name in ROLES]


def _snapshot(group, issuer):
    return [set(_read(folder / "nonces.json")["nonces"]) for folder in [*group, issuer]]


def _check_round(group, issuer, previous, grants, polls):
    # A nonce can age out during this multi-minute test. Count newly seen
    # nonces per phase, never assume an unbounded replay journal.
    current = _snapshot(group, issuer)
    added = [now - before for now, before in zip(current, previous)]
    assert current[3] == previous[3], "retired signer was contacted"
    assert len(added[0]) == polls + grants and len(added[1]) == len(added[4]) == grants
    assert added[1] == added[2] and added[1] <= added[0] and added[4].isdisjoint(added[0])
    return current


class _Service:
    def __init__(self, root, suite, env, index, group, issuer, frozen, verify):
        self.role = ROLES[index]
        self.index, self.root, self.suite, self.env = index, root, suite, env
        self.group, self.issuer, self.frozen, self.verify = group, issuer, frozen, verify
        self.profile = root / self.role
        self.control = self.profile / "m"
        self.pin = _read(self.profile / "capmail.json")
        self.before = _snapshot(group, issuer)
        self.active = self.profile / "renewal-active.json"
        assert not self.active.exists()
        self.process = None
        self.listener = None
        self.timestamps = []

    def start(self, endpoint=None):
        params = dict(self.env, MYCELIUM_TIMER_ROLE=self.role)
        if endpoint is not None:
            assert self.index == 1 and re.fullmatch(r"127[.]0[.]0[.]1:[0-9]+", endpoint)
            params["MYCELIUM_TIMER_SOURCE"] = endpoint
        assert not self.control.exists()
        self.process = subprocess.Popen(
            [self.suite, "--ignored", "--exact", "local::calendar_lab::serve"],
            env=params, cwd=self.root, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        self.inode = None
        self.listener = None

    def stop(self):
        if self.process is None:
            return
        proc, self.process = self.process, None
        if proc.poll() is None:
            proc.terminate()
        try:
            output, _ = proc.communicate(timeout=18)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
            raise
        # The daemon handles SIGTERM, drains clients and returns from its
        # test entry point. Silently selecting zero tests cannot succeed.
        assert proc.returncode == 0 and b"1 passed; 0 failed" in output
        assert not self.control.exists()

    def status(self):
        if self.process.poll() is not None:
            output, _ = self.process.communicate()
            where = re.search(rb"([a-z0-9_]+[.]rs:[0-9]+:[0-9]+)", output)
            detail = where[1].decode() if where else "service exited"
            self.process = None
            raise RuntimeError(f"{self.role} timer service failed ({detail})")
        if self.inode is None and not self.control.exists():
            return None
        with channel(self.control, "status") as (report, _):
            assert report["ok"] and report["paired_ready"] and report["storage_ready"]
        if self.inode is None:
            self.inode = identity(self.control)
            self.listener = report["paired_listen"]
        assert self.inode == identity(self.control) and self.listener == report["paired_listen"]
        assert (self.listener is None) == bool(self.index)
        assert not report["isolated_pair"] and report["member_transport_version"] == 2
        assert report["profile_id"] == self.pin["access"]["payload"]["profile_id"]
        return report

    def wait(self, state, rev, prior=None, timeout=95):
        last = "no status"
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            status = self.status()
            if status:
                auth = status["capmail"]
                renewal = auth["renewal"]
                # Status contains other private fields. Limit timeout details
                # to the daemon's fixed diagnostic codes.
                code = renewal["state"]
                stage = renewal.get("held_at", "none")
                if all(re.fullmatch(r"[a-z_]{1,48}", item) for item in (code, stage)):
                    last = f"{code} (stage {stage})"
                if renewal["state"] == state and renewal["epoch_revision"] == rev and (
                        prior is None or renewal["checked_at"] > prior):
                    ok = state != "capmail_access_denied"
                    assert auth["authenticated"] == ok
                    if state != "renewal_unavailable":
                        assert "held_at" not in renewal
                    assert status["local_export_authorized"] == (ok and self.index == 0)
                    assert status["local_receive_authorized"] == (ok and self.index == 1)
                    if ok:
                        assert auth["governance_generation"] == 2
                        assert auth["scopes"] == self.pin["access"]["payload"]["scopes"]
                        assert auth["transport_permit_expires_at"] > time.time()
                        if rev is not None:
                            active_permit = _read(self.active)["config"]["transport_permit"]
                            assert active_permit["expires_at"] == auth["transport_permit_expires_at"]
                    return renewal
            time.sleep(.25)
        raise TimeoutError(f"{self.role} failed to reach scheduled {state} (revision {rev}), last observed {last}")

    def initial(self):
        status = self.wait("enrolling", None, timeout=45)
        assert status["last_installed"] is None and not self.active.exists()
        self.timestamps.append(status["checked_at"])
        _mail(self.root, self.role, 1, 0)
        return self.listener

    def renewal(self, revision):
        status = self.wait("renewed", revision, self.timestamps[-1])
        assert status["last_installed"] == status["checked_at"]
        self.timestamps.append(status["checked_at"])
        assert self.timestamps[-1] - self.timestamps[-2] >= 30, "unexpected accelerated timer"
        _mail(self.root, self.role, revision + 1, 0)
        self.before = _check_round(self.group, self.issuer, self.before, 1, 1)
        record = self.verify(self.profile, self.group, self.issuer, self.frozen)
        package = record["active"]["package"]
        assert status["epoch_day"] == package["epoch"]["day"] and package["epoch"]["rev"] == revision
        permit = record["config"]["transport_permit"]
        assert permit["expires_at"] - time.time() > 300
        if revision == 2:
            old = self.latest
            assert record["active"]["base"] == old["active"]["base"]
            assert package["epoch_psk"] != old["active"]["package"]["epoch_psk"]
            assert package["epoch"]["day"] == old["active"]["package"]["epoch"]["day"]
            assert record["config"]["access"]["payload"]["lease_id"] != old["config"]["access"]["payload"]["lease_id"]
            assert permit["signature"] != old["config"]["transport_permit"]["signature"]
            assert old["config"]["transport_permit"]["expires_at"] - time.time() > 300
        self.latest = record
        self.stamp = (identity(self.active), hashlib.sha256(self.active.read_bytes()).digest())

    def unchanged(self, polls):
        assert self.stamp == (identity(self.active), hashlib.sha256(self.active.read_bytes()).digest())
        self.before = _check_round(self.group, self.issuer, self.before, 0, polls)
        assert self.verify(self.profile, self.group, self.issuer, self.frozen) == self.latest

    def restarted(self):
        status = self.wait("current", 2, timeout=40)
        assert status["last_installed"] is None
        _mail(self.root, self.role, 1, 0)
        self.unchanged(1)
        return self.listener


def timed_pair(root, suite, binary_dir, env, groups, issuers, frozen, verify, *, integrated=False):
    # Do not call authenticate. All refreshes are driven by the production
    # scheduler's wall clock, with a loopback-only test mailbox transport.
    with timer_pool(root, binary_dir) as pool, ExitStack() as cleanup:
        sender, receiver = services = [
            _Service(root, suite, env, i, groups[i], issuers[i], frozen[i], verify)
            for i in range(2)
        ]
        for service in services:
            cleanup.callback(service.stop)
        sender.start()
        receiver.start(sender.initial())
        receiver.initial()
        pool.bind()
        if integrated:
            pool.connect()
        pool.begin()
        for revision in (1, 2):
            for service in services:
                service.renewal(revision)
            assert sender.latest["active"]["package"]["epoch_psk"] == receiver.latest["active"]["package"]["epoch_psk"]
            if integrated:
                pool.checkpoint(f"revision_{revision}")
            if revision == 1:
                _stage_revision(root, groups)

        # A coordinator outage with a still-valid lease must be distinguishable
        # from a withdrawn mailbox. Neither should request another lease.
        policy = groups[0][0] / "policy.json"
        withheld = root / "operator-withheld.json"
        assert not withheld.exists()
        deny = root / "receiver.deny"
        policy.rename(withheld)
        try:
            deny.touch(mode=0o600, exist_ok=False)
            try:
                # The denied mailbox retries after 15s. Restore it as soon
                # as the hold is observed, independent of the sender check.
                held = receiver.wait("capmail_access_denied", None, receiver.timestamps[-1])
                assert held["last_installed"] == receiver.timestamps[-1]
                _mail(root, "receiver", 3, 1)
                pool.deny()
            finally:
                deny.unlink()
            outage = sender.wait("renewal_unavailable", 2, sender.timestamps[-1])
            assert outage["held_at"] == "governance_request"
            assert outage["last_installed"] == sender.timestamps[-1]
        finally:
            withheld.rename(policy)
        current = receiver.wait("current", 2, held["checked_at"], timeout=45)
        assert current["last_installed"] == receiver.timestamps[-1]
        _mail(root, "receiver", 4, 1)
        _mail(root, "sender", 4, 0)
        if integrated:
            pool.checkpoint("recovered")
        sender.unchanged(0)
        receiver.unchanged(2)

        # Restart both services on their original state. The signed grants,
        # active epochs, incomplete inode and export deadline must survive.
        receiver.stop()
        sender.stop()
        if integrated:
            pool.checkpoint("members_offline")
        sender.start()
        receiver.start(sender.restarted())
        receiver.restarted()
        if integrated:
            pool.checkpoint("restarted")
        transfer = pool.finish()
        transfer.update(real_time=True, accelerated_clock=False, manual_logins=0, scheduled_renewals=4,
                        automatic_mailbox_recovery_seconds=current["checked_at"] - held["checked_at"],
                        seconds_to_first_renewal=[s.timestamps[1] - s.timestamps[0] for s in services],
                        seconds_to_second_renewal=[s.timestamps[2] - s.timestamps[1] for s in services],
                        unchanged_governance_generation=2, original_profiles=2, consecutive_revisions=[1, 2],
                        same_day_rekey=True, reciprocal_permits_replaced=4, scheduled_mailbox_denials=1,
                        coordinator_outage="governance_request", current_permit_retained=True,
                        mailbox_provider="loopback_https", restarted_services=2, extra_grants_on_restart=0,
                        retired_witness_unchanged=True, listener_preserved_during_renewals=True,
                        profile_signers_unchanged=True, witness_approvals=8)
        return transfer
