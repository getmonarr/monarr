"""Rehearse a three-signer daily epoch and its delivery to member renewal services."""
import base64
import os
import select
import stat
import subprocess
import time

from mycelium_handoff_profiles import _json, _loopback, _read
from mycelium_handoff_renewal import _publish, _stop


class EpochQuorum:
    """Only policy and public routing are supplied here. The services generate the key."""

    @classmethod
    def handoff(cls, profiles, groups, day, cleanup):
        assert profiles.env["MYCELIUM_HANDOFF_EPOCH_QUORUM"] == "1"
        assert set(groups) == {"relay", "recipient"}
        return cls(profiles.root, groups["relay"].binary, profiles._service_env(), groups, day, cleanup)

    def __init__(self, root, binary, env, groups, day, cleanup):
        assert set(groups) in ({"relay", "recipient"}, {"reward"})
        assert not any(root.glob("operator-revision-*.json"))
        self.groups = groups
        self.day = day
        self.cleanup = cleanup
        self.env = env
        self.binary = binary
        self.signers = [root / f"epoch-witness{i}" for i in (1, 2, 3)]
        self.publisher = root / "epoch-publisher"
        self.publisher.mkdir(mode=0o700)
        self.directories = [*self.signers, self.publisher]
        self.filename = f"epoch-{day}.json"
        self.processes = {}
        self.delays = []
        self.excluded = set()
        ids = [_json(p / "config.json")["id"] for p in self.signers]
        assert len(set(ids)) == 3
        source = _json(next(iter(groups.values())).coordinator / "policy.json")
        self.policy = {k: source[k] for k in ("swarm_id", "genesis", "governance_generation",
                                              "governance", "valid_from", "valid_until")}
        certs = {_read(p / "cert.der") for p in self.signers}
        tokens = {_json(p / "config.json")["token"] for p in self.signers}
        assert len(certs) == len(tokens) == 3
        for group in groups.values():
            assert not group.staged
            assert [_json(p / "identity.json")["id"] for p in group.witnesses] == ids
            group.daily_directories = dict(zip(group.witnesses, self.signers))
            group.daily_directories[group.coordinator] = self.publisher
            for path in group.daily_directories:
                policy = _json(path / "policy.json")
                assert policy["epoch_source"] == "daily"
                assert {"epoch", "epoch_psk", "next_epoch"}.isdisjoint(policy)
                assert not any(path.glob("epoch-*.json"))
                assert all(policy[k] == v for k, v in self.policy.items())
                assert _read(path / "cert.der") not in certs
                assert _json(path / "config.json")["token"] not in tokens
        self.policy.update(participants=sorted(ids), revision=1)
        for path in self.directories:
            _publish(path / "epoch-policy.json", self.policy)
        endpoints = []
        for path in self.signers:
            address = self._start_signer(path)
            endpoints.append(dict(_json(path / "config.json"), url=f"https://{address}/epoch",
                                  tls_root_der=base64.b64encode(_read(path / "cert.der")).decode()))
        endpoints.sort(key=lambda e: e["id"])
        _publish(self.publisher / "witnesses.json", dict(witnesses=endpoints))

        # All three listeners are reachable, but the third operator has yet
        # to authorize this epoch. Two signatures cannot publish anything.
        self.pending = self.signers[-1] / "epoch-policy.json"
        self.held = self.pending.with_suffix(".held")
        self.pending.rename(self.held)
        self.command = [self.binary, "epoch-publish", "--credentials", self.publisher]
        self._once(success=False)
        self._absent()
        # A delayed approval must not pin the publisher to an instant before
        # all authorizations overlap. No signer has voted at this point.
        assert all(not os.path.lexists(p / "epoch-round.json") for p in self.directories)
        self.worker = self._start(self.command, self.publisher)

    def _start(self, cmd, folder):
        proc = subprocess.Popen(cmd, cwd=folder, env=self.env, stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        self.cleanup.callback(_stop, proc)
        return proc

    def _start_signer(self, path, listen="127.0.0.1:0"):
        proc = self._start([self.binary, "epoch-witness", "--credentials", path, "--listen", listen], path)
        if not select.select([proc.stdout], [], [], 120)[0]:
            raise TimeoutError("epoch witness did not start")
        reply = proc.stdout.readline(128).split()
        assert len(reply) == 2 and reply[0] == "ready"
        _loopback(reply[1])
        assert listen == "127.0.0.1:0" or listen == reply[1]
        self.processes[path] = (proc, reply[1])
        return reply[1]

    def _once(self, *, success):
        result = subprocess.run([*self.command, "--once"], cwd=self.publisher, env=self.env,
                                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL, timeout=60)
        assert result.returncode == (0 if success else 1)
        assert all(proc.poll() is None for proc, _ in self.processes.values())

    def _absent(self):
        assert all(not os.path.lexists(p / self.filename) for p in self.directories)

    def _current(self, rev, *, day=None):
        day = self.day if day is None else day
        docs = []
        for folder in self.directories:
            path = folder / f"epoch-{day}.json"
            if not os.path.lexists(path):
                return None
            assert stat.S_IMODE(path.lstat().st_mode) == 0o600
            slot = _json(path)
            assert set(slot) == {"epoch", "epoch_psk"}
            epoch = slot["epoch"]
            if epoch["rev"] < rev:
                return None
            assert epoch["rev"] == rev and epoch["day"] == day
            assert epoch["swarm_id_hex"] == self.policy["swarm_id"]
            for ids in (epoch["committed_cert_ids"], epoch["revealed_cert_ids"],
                        [s["signer_cert_id"] for s in epoch["quorum_sigs"]]):
                assert sorted(ids) == self.policy["participants"]
            docs.append(slot)
        assert all(d == docs[0] for d in docs)
        return docs[0]

    def _accept(self, slot):
        assert slot["epoch_psk"] not in self.excluded
        self.excluded.add(slot["epoch_psk"])
        for group in self.groups.values():
            group.staged.append(slot["epoch"])
        return slot

    def observe_tomorrow(self):
        """Only observe the original publisher. No writes, policy changes or restarts."""
        assert self.worker.poll() is None
        assert all(proc.poll() is None for proc, _ in self.processes.values())
        tomorrow = self.day + 1
        early = any(os.path.lexists(p / f"epoch-{tomorrow}.json") for p in self.directories)
        # Read the clock after checking the files in case the call straddles midnight.
        now = int(time.time()) // 86400
        if now == self.day:
            assert not early, "publisher supplied tomorrow's key before the UTC boundary"
            return None
        assert now == tomorrow
        slot = self._current(self.policy["revision"], day=tomorrow)
        return self._accept(slot) if slot is not None else None

    def publish(self, rev):
        started = time.monotonic()
        assert self.worker.poll() is None
        if rev == 1:
            self._absent()
            assert all(not os.path.lexists(p / "epoch-round.json") for p in self.directories)
            # Its first permitted instant is later than the failed request.
            # A stale publisher timestamp would prevent recovery.
            _publish(self.held, dict(self.policy, valid_from=int(time.time())))
            self.held.rename(self.pending)
        else:
            assert rev == 2 and self._current(1)
            self.policy["revision"] = rev
            for path in self.directories:
                _publish(path / "epoch-policy.json", self.policy)
        while time.monotonic() - started < 60:
            assert self.worker.poll() is None
            assert all(proc.poll() is None for proc, _ in self.processes.values())
            slot = self._current(rev)
            if slot is not None:
                self.delays.append(round(time.monotonic() - started, 2))
                return self._accept(slot)
            time.sleep(.2)
        raise TimeoutError("automatic publication did not converge")

    def check_installed(self, slot):
        assert self.worker.poll() is None
        assert all(proc.poll() is None for proc, _ in self.processes.values())
        day = slot["epoch"]["day"]
        assert self._current(slot["epoch"]["rev"], day=day) == slot
        bindings = []
        for group in self.groups.values():
            for folder in group.daily_directories:
                # The renewal processes read from the four independent
                # producers. No local current-day file substitutes for them.
                assert not any(folder.glob("epoch-*.json"))
                pin = _json(folder / "nonces.json")["epoch"]
                assert pin["member"] == _json(folder / "config.json")["member_id"]
                bindings.append(pin["binding"])
        assert len(bindings) == 4 * len(self.groups) and all(binding == bindings[0] for binding in bindings)
        assert (bindings[0]["day"], bindings[0]["rev"]) == (day, slot["epoch"]["rev"])

    def restart_and_retry(self):
        # A restarted operator and a restarted signer must recover the same
        # successful decision, including every approval and the private key.
        before = self._current(2)
        assert before and len(self.delays) == 2 and self.worker.poll() is None
        _stop(self.worker)
        paths = [path / self.filename for path in self.directories]
        original = [path.stat() for path in paths]
        signer = self.signers[0]
        process, address = self.processes[signer]
        _stop(process)
        self._start_signer(signer, address)
        self._once(success=True)
        assert self._current(2) == before
        for path, old in zip(paths, original):
            current = path.stat()
            assert os.path.samestat(old, current) and old.st_mtime_ns == current.st_mtime_ns
        return dict(distinct_signers=len(self.signers), shared_daily_directories=len(self.directories),
                    independent_member_readers=sum(len(g.daily_directories) for g in self.groups.values()),
                    incomplete_quorum_held=True, no_premature_commit=True, late_authorization=True,
                    generated_revisions=len(self.delays), operator_provisioned_epochs=False,
                    seconds_to_all_documents=self.delays, same_decision_after_restart=True)
