"""Three synthetic members, four CLI-issued pair grants and loopback mailbox probes."""
from contextlib import ExitStack
from hashlib import sha256
import json
import os
import re
import signal
import stat
import subprocess
import time

if __package__:
    from .verify_mycelium_standalone import rpc
else:
    from verify_mycelium_standalone import rpc


# Profile directory, reciprocal TLS endpoint, mailbox index, allowed direction.
_ROLES = {
    "sender": ("sender", "receiver", 0, "export"),
    "receiver": ("receiver", "sender", 1, "receive"),
    "relay": ("receiver", "recipient", 1, "export"),
    "recipient": ("recipient", "relay", 2, "receive"),
}


def _read(path):
    assert path.resolve(strict=True) == path
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as f:
        meta = os.fstat(f.fileno())
        assert stat.S_ISREG(meta.st_mode) and meta.st_nlink == 1
        assert meta.st_uid == os.getuid() and not meta.st_mode & 0o077
        assert 0 < meta.st_size <= 256 * 1024
        return f.read(meta.st_size)


def _json(path):
    return json.loads(_read(path))


def _loopback(address):
    assert isinstance(address, str) and re.fullmatch(r"127[.]0[.]0[.]1:[1-9][0-9]{0,4}", address)
    assert int(address.split(":")[1]) < 65536


def _rpc(path, action, ok=True):
    try:
        return rpc(path, action, ok=ok)
    except AssertionError:
        # rpc's ordinary assertion includes the full private response.
        raise AssertionError(f"unexpected handoff {action} response") from None


def _passed(process, output, stage):
    if process.returncode or b"1 passed; 0 failed" not in output:
        where = re.search(rb"([a-z0-9_]+[.]rs:[0-9]+:[0-9]+)", output)
        detail = where[1].decode() if where else "test did not complete"
        raise RuntimeError(f"synthetic handoff {stage} failed ({detail})")


class HandoffProfiles:
    """Own the lab processes only. The caller owns the private root and storage daemons."""

    roles = _ROLES

    def profile_path(self, member):
        return self.root / member

    def storage_path(self, member):
        return self.root / f"{member}-store"

    def __init__(self, suite, binary, root, *, renewal=False, midnight=False, epoch_quorum=False):
        if not __debug__:
            raise RuntimeError("Run without -O so assertions are enabled")
        assert root.is_absolute() and root.is_dir() and not root.is_symlink()
        self.root = root.resolve(strict=True)
        assert self.root.stat().st_uid == os.getuid() and not self.root.stat().st_mode & 0o077
        assert not any(self.root.iterdir())
        self.suite = suite.resolve(strict=True)
        self.binary = binary.resolve(strict=True)
        self.env = dict(HOME=str(self.root), TMPDIR=str(self.root), PATH="/usr/bin:/bin",
                        MYCELIUM_SYNTHETIC_LAB="1", TOKIO_WORKER_THREADS="2")
        assert not midnight or renewal
        self.midnight = midnight
        self.renewal = renewal
        if midnight:
            self.env["MYCELIUM_HANDOFF_MIDNIGHT"] = "1"
        if renewal:
            self.env["MYCELIUM_HANDOFF_RENEW"] = "1"
        if epoch_quorum:
            assert midnight and renewal
            self.env["MYCELIUM_HANDOFF_EPOCH_QUORUM"] = "1"
        self.active = {}
        self.history = {role: [] for role in self.roles}
        self.pools = {}
        self.grants = {}
        prepare = self._run(self.suite, "--ignored", "--exact", "auth::testing::handoff_lab::prepare")
        _passed(prepare, prepare.stdout, "prepare")
        self.pins = {r: sha256(_read(self.root / f"{r}-transport/cert.der")).hexdigest() for r in self.roles}
        assert len(set(self.pins.values())) == 4
        # The test issuer owns a single key. Move it between the independent
        # pinned policy directories without reading it into the orchestrator.
        key = self.root / "sender-authority/issuer.pk8"
        for role in self.roles:
            authority = self.root / f"{role}-authority"
            target = authority / "issuer.pk8"
            if target != key:
                assert not os.path.lexists(target)
                key = key.rename(target)
            self._issue(role, authority)
        self._check_members()

    def _run(self, *args):
        return subprocess.run(args, env=self.env, cwd=self.root, timeout=120,
                              stdin=subprocess.DEVNULL, capture_output=True)

    def _grant_path(self, role):
        name = "handoff.json" if role == "relay" else "capmail.json"
        return self.profile_path(self.roles[role][0]) / name

    def _issue(self, role, authority):
        member, peer, index, scope = self.roles[role]
        profile = self.profile_path(member)
        bundle = self.root / f"{role}-application"
        config = bundle / "capmail.json"
        policy = _json(authority / "policy.json")
        request = _json(bundle / "request.json")
        trust = _json(profile / "capmail-trust.json")
        assert request["mailbox"] == trust["mailbox"] == f"member{index}@mail.example.test"
        assert trust["server"] == "https://mail.example.test"
        assert all(trust[k] == policy[k] for k in ("issuer_key", "swarm_id", "server", "server_key"))
        assert _read(profile / "standing.scap") == _read(bundle / "standing.scap")
        assert policy["local_sha256"] == self.pins[role] and policy["peer_sha256"] == self.pins[peer]
        assert policy["scopes"] == [scope, "reward"]
        command = [self.binary, "issue-access", "--authority", authority, "--bundle", bundle]
        for execute in (False, True):
            assert not os.path.lexists(config)
            proc = self._run(*command, *(["--execute"] if execute else []))
            assert proc.returncode == 0, f"{role} access issuance failed"
            assert b"scap1." not in proc.stdout + proc.stderr and b"@mail." not in proc.stdout + proc.stderr
            assert json.loads(proc.stdout) == dict(ok=True, preview=not execute, signed=execute,
                                                   scopes=policy["scopes"], peer_pinned=True)
        grant = _json(config)
        assert grant["mailbox"] == request["mailbox"] and grant["membership"] == request["membership"]
        assert all(grant[k] == policy[k] for k in ("issuer_key", "swarm_id"))
        payload = grant["access"]["payload"]
        certificate = request["membership"]["certificate"]
        assert payload["member_id"] == certificate["cert_id"]
        assert payload["member_key"] == certificate["member_ed25519_pubkey_b64"]
        witnesses = request["membership"]["subnet_attestations"]
        assert witnesses and all(w["payload"]["lease_id"] == payload["lease_id"]
                                 and w["payload"]["member_cert_id"] == payload["member_id"] for w in witnesses)
        assert all(payload[k] == policy[k] for k in (
            "peer_sha256", "profile_id", "member_key", "server", "server_key", "scopes"))
        permit = grant["transport_permit"]
        assert permit["approval"] == sha256(grant["access"]["signature_b64"].encode()).hexdigest()
        assert all(permit[k] == policy[k] for k in ("local_sha256", "peer_sha256", "governance_generation"))
        assert permit["export"] is (scope == "export") and permit["receive"] is (scope == "receive")
        assert permit["governance_generation"] == 0 and permit["expires_at"] > time.time()
        destination = self._grant_path(role)
        assert not os.path.lexists(destination)
        config.rename(destination)
        self.grants[role] = grant

    def _check_members(self):
        for role, grant in self.grants.items():
            assert grant == _json(self._grant_path(role))
        for field in ("swarm_id", "issuer_key"):
            assert len({g[field] for g in self.grants.values()}) == 1
        assert self.grants["relay"]["membership"] == self.grants["receiver"]["membership"]
        for field in ("profile_id", "member_id", "member_key", "lease_id"):
            identities = {role: g["access"]["payload"][field] for role, g in self.grants.items()}
            assert identities["receiver"] == identities["relay"] and len(set(identities.values())) == 3

    def _socket(self, role):
        return self.profile_path(self.roles[role][0]) / "m"

    def _status(self, role, authenticated=True):
        member, peer, _, scope = self.roles[role]
        status = _rpc(self._socket(role), "status")
        grant = self.grants[role]
        payload = grant["access"]["payload"]
        assert status["service"] == "myceliumd" and status["profile_id"] == payload["profile_id"]
        assert status["storage_ready"] and status["storage_pool_id"]
        assert self.pools.setdefault(member, status["storage_pool_id"]) == status["storage_pool_id"]
        assert len(set(self.pools.values())) == len(self.pools)
        assert status["paired_ready"] and not status["isolated_pair"]
        assert status["member_transport_version"] == 2 and status["handoff"] is (role == "relay")
        assert status["tls_certificate_sha256"] == self.pins[role]
        assert status["tls_peer_sha256"] == self.pins[peer]
        assert status["paired_peer"] is (scope == "receive")
        if scope == "export":
            _loopback(status["paired_listen"])
        else:
            assert status["paired_listen"] is None
        auth = status["capmail"]
        assert auth["configured"] and auth["authenticated"] is authenticated
        assert status["local_receive_authorized"] is (authenticated and scope == "receive")
        assert status["local_export_authorized"] is (authenticated and scope == "export")
        if authenticated:
            assert sorted(auth["scopes"]) == sorted(payload["scopes"]) and auth["governance_generation"] == 0
            permit = grant["transport_permit"]
            record = self.profile_path(member) / "renewal-active.json"
            rotating = (self.renewal and member == "receiver") or (self.midnight and member == "recipient")
            if rotating and record.exists():
                config = _json(record)["config"]
                permit = config["handoff_permit" if role == "relay" else "transport_permit"]
                assert permit["local_sha256"] == self.pins[role] and permit["peer_sha256"] == self.pins[peer]
            assert auth["transport_permit_expires_at"] == permit["expires_at"] > time.time()
        return status

    def start(self, role, source=None):
        member, _, _, scope = self.roles[role]
        assert all(self.roles[r][0] != member for r in self.active)
        self._check_members()
        env = dict(self.env, MYCELIUM_HANDOFF_ROLE=role)
        if scope == "receive":
            _loopback(source)
            env["MYCELIUM_TIMER_SOURCE"] = source
        else:
            assert source is None
        control = self._socket(role)
        # The provider publishes by atomic replacement. A restart must have
        # its own successful mailbox evidence before it can join the run.
        evidence = self.root / f"{role}.mail.json"
        previous = evidence.stat() if evidence.exists() else None
        proc = subprocess.Popen([self.suite, "--ignored", "--exact", "local::calendar_lab::serve"],
                                env=env, cwd=self.root, stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        try:
            end = time.monotonic() + 60
            while time.monotonic() < end:
                if proc.poll() is not None:
                    _passed(proc, proc.communicate()[0], role)
                    raise RuntimeError(f"{role} exited before becoming ready")
                try:
                    status = self._status(role)
                except (FileNotFoundError, ConnectionRefusedError):
                    # Leave recovery of a crashed listener's socket to the daemon.
                    time.sleep(.05)
                    continue
                self._mail(role)
                assert previous is None or not os.path.samestat(previous, evidence.stat())
                self.active[role] = proc
                return control, status
            raise TimeoutError(f"{role} did not become ready")
        except BaseException:
            if proc.poll() is None:
                proc.kill()
                proc.communicate()
            raise

    def _mail(self, role):
        record = _json(self.root / f"{role}.mail.json")
        assert set(record) == {"discovered", "successful", "implicit", "explicit", "revoked",
                               "denied", "wrong_selector", "domain_denied", "unexpected"}
        for name, value in record.items():
            if name in ("implicit", "explicit"):
                assert isinstance(value, list) and len(value) == 3
                assert all(type(n) is int and n >= 0 for n in value)
            else:
                assert type(value) is int and value >= 0
        index = self.roles[role][2]
        accepted, denied = record["implicit"][index], record["revoked"]
        assert accepted > 0
        assert record["implicit"] == record["explicit"] == [accepted if i == index else 0 for i in range(3)]
        assert record["successful"] == 2 * accepted and record["discovered"] == accepted + denied
        assert record["denied"] == denied
        assert record["wrong_selector"] == record["domain_denied"] == record["unexpected"] == 0
        return dict(mail_logins=accepted, mail_denials=denied)

    def deny(self, role):
        assert self.active[role].poll() is None
        before = self._mail(role)
        os.close(os.open(self.root / f"{role}.deny", os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600))
        reply = _rpc(self._socket(role), "authenticate", ok=False)
        assert reply["error"] == "capmail_access_denied"
        assert self._mail(role)["mail_denials"] > before["mail_denials"]
        return self._status(role, authenticated=False)

    def restore(self, role):
        assert self.active[role].poll() is None
        before = self._mail(role)
        (self.root / f"{role}.deny").unlink()
        _rpc(self._socket(role), "authenticate")
        assert self._mail(role)["mail_logins"] > before["mail_logins"]
        return self._status(role)

    def stop(self, role, crash=False):
        proc = self.active.pop(role, None)
        if proc is None:
            return
        if proc.poll() is None:
            proc.send_signal(signal.SIGKILL if crash else signal.SIGTERM)
        try:
            output, _ = proc.communicate(timeout=20)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.communicate()
            raise TimeoutError(f"{role} shutdown timed out") from None
        if crash:
            assert proc.returncode == -signal.SIGKILL
        else:
            _passed(proc, output, role)
            assert not self._socket(role).exists()
        self.history[role].append(dict(self._mail(role), crashes=int(crash)))

    def close(self):
        with ExitStack() as cleanup:
            for role in self.active:
                cleanup.callback(self.stop, role)

    def report(self):
        """Return aggregate evidence only, including all previous process lifetimes."""
        self._check_members()
        assert len(set(self.pools.values())) == 3
        roles = {}
        for role, history in self.history.items():
            runs = list(history)
            if role in self.active:
                assert self.active[role].poll() is None
                runs.append(dict(self._mail(role), crashes=0))
            assert runs, f"{role} was never exercised"
            roles[role] = dict(launches=len(runs))
            for field in ("mail_logins", "mail_denials", "crashes"):
                roles[role][field] = sum(run[field] for run in runs)
        return dict(synthetic=True, loopback=True, real_mailboxes=False, member_profiles=3,
                    distinct_pools=3, signed_grants=4, distinct_tls_identities=4,
                    principal_preserved=True, roles=roles)
