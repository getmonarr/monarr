"""Control three private TLS providers from a separate test process.

Only generated identities are accepted here. No DNS changes, global CAs, proxy
configuration or fixture switches reach the member service.
"""
import base64
import hashlib
import json
import os
import select
import subprocess
import time

if __package__:
    from .mycelium_handoff_profiles import _json, _loopback, _read
    from .mycelium_handoff_renewal import _publish
else:
    from mycelium_handoff_profiles import _json, _loopback, _read
    from mycelium_handoff_renewal import _publish


class Providers:
    members = ("sender", "receiver", "recipient")

    def __init__(self):
        if not __debug__:
            raise RuntimeError("Run without -O so all checks execute")
        self.proc = None
        self.buffer = b""
        self.ready = []
        self.probes = {}

    def _line(self):
        deadline = time.monotonic() + 120
        while True:
            if b"\n" in self.buffer:
                raw, self.buffer = self.buffer.split(b"\n", 1)
                if raw.startswith(b"mail-lab "):
                    return json.loads(raw[len(b"mail-lab "):])
                continue
            wait = deadline - time.monotonic()
            if wait <= 0 or not select.select([self.proc.stdout], [], [], wait)[0]:
                raise TimeoutError("local mailbox provider did not respond")
            block = os.read(self.proc.stdout.fileno(), 8192)
            if not block or len(self.buffer) > 32768:
                raise RuntimeError("invalid or incomplete response from mailbox fixture")
            self.buffer += block

    def _command(self, index, **args):
        assert self.proc.poll() is None and 0 <= index < 3
        self.proc.stdin.write(json.dumps(dict(index=index, **args)).encode() + b"\n")
        self.proc.stdin.flush()
        counts = self._line()
        assert set(counts) == {"discovered", "successful", "implicit", "explicit", "revoked",
                               "denied", "wrong_selector", "domain_denied", "unexpected"}
        for k, v in counts.items():
            if k in ("implicit", "explicit"):
                assert isinstance(v, list) and len(v) == 3 and all(type(n) is int and n >= 0 for n in v)
            else:
                assert type(v) is int and v >= 0
        return counts

    def launch(self, suite, root, env, *, wallet=False):
        assert self.proc is None and env["MYCELIUM_SYNTHETIC_LAB"] == "1"
        case = "serve_wallet" if wallet else "serve"
        self.proc = subprocess.Popen(
            [suite, "--ignored", "--exact", f"mail_lab::standalone::{case}", "--nocapture"],
            env=env, cwd=root, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, bufsize=0)
        routes = self._line()
        assert len(routes) == (1 if wallet else len(self.members))
        assert len({r["address"] for r in routes}) == len({r["tls_root_der"] for r in routes}) == len(routes)
        gateways = []
        for route in routes:
            assert set(route) == {"address", "tls_root_der"}
            _loopback(route["address"])
            assert 0 < len(base64.b64decode(route["tls_root_der"], validate=True)) <= 4096
            gateways.append(dict(hostname="mail.example.test", port=int(route["address"].split(":")[1]),
                                 tls_root_der=route["tls_root_der"]))
        return gateways

    def provider_root(self, profiles):
        return profiles.root

    def start(self, profiles):
        assert not profiles.active
        self.profiles = profiles
        assert set(profiles.grants) == {"sender", "receiver", "recipient", "relay"}
        gateways = self.launch(profiles.suite, self.provider_root(profiles), profiles.env)
        for index, (member, gateway) in enumerate(zip(self.members, gateways)):
            path = profiles.profile_path(member) / "capmail-trust.json"
            trust = _json(path)
            assert "local_gateway" not in trust and trust["server"] == "https://mail.example.test"
            assert trust["mailbox"] == f"member{index}@mail.example.test"
            assert _read(path.parent / "capmail.token").startswith(f"mbx_lab_only_member_{index}_".encode())
            _publish(path, dict(trust, local_gateway=gateway))
            self.ready.append((path, hashlib.sha256(_read(path)).digest()))
        for index in range(3):
            self._preflight(index)
        self.probes = dict(separate_process=True, tls_listeners=3, cli_checks=3,
                           mismatched_root_refused=3, discovery_pin_refused_before_token=3,
                           mismatched_mailbox_refused=3)

    def verify(self, index):
        path, digest = self.ready[index]
        assert self.proc.poll() is None and path.parent == self.profiles.profile_path(self.members[index])
        assert hashlib.sha256(_read(path)).digest() == digest
        assert _read(path.parent / "capmail.token").startswith(f"mbx_lab_only_member_{index}_".encode())

    def _check(self, index, expected):
        path, _ = self.ready[index]
        p = self.profiles
        result = p._run(p.binary, "check-mailbox", "--credentials", path.parent)
        # Compare only the public status object. Never log the full reply.
        assert (result.returncode == 0) is expected
        assert all(secret not in result.stdout + result.stderr
                   for secret in (b"mbx_lab_", b"@mail.", b"scap1.", b"tls_root_der"))
        if expected:
            assert json.loads(result.stdout) == dict(ok=True, mailbox_access=True, membership_checked=False)
        else:
            assert b"capmail_access_denied" in result.stderr

    def _preflight(self, index):
        self.verify(index)
        path, _ = self.ready[index]
        original = _json(path)
        other = _json(self.ready[(index + 1) % 3][0])
        before = self._command(index)
        assert before["discovered"] == before["successful"] == 0
        try:
            wrong = dict(original["local_gateway"], tls_root_der=other["local_gateway"]["tls_root_der"])
            _publish(path, dict(original, local_gateway=wrong))
            self._check(index, False)
            assert self._command(index) == before
            assert original["issuer_key"] != original["server_key"]
            _publish(path, dict(original, server_key=original["issuer_key"]))
            self._check(index, False)
            assert self._command(index) == dict(before, discovered=1)
            _publish(path, dict(original, mailbox=other["mailbox"]))
            self._check(index, False)
            implicit = [int(i == index) for i in range(3)]
            assert self._command(index) == dict(before, discovered=2, implicit=implicit, successful=1,
                                                denied=1, wrong_selector=1)
        finally:
            _publish(path, original)
        self.verify(index)
        self._check(index, True)
        assert self.snapshot(index) == dict(mail_logins=1, mail_denials=0)

    def completed(self, index, *, preflight):
        # A scheduled refresh can be between discovery and the two folder
        # calls. Wait only for that prefix to finish, never for a mismatch.
        baseline = int(preflight)
        deadline = time.monotonic() + 2
        while True:
            record = self._command(index)
            accepted = record["explicit"][index]
            assert record["wrong_selector"] == baseline
            assert record["denied"] == record["revoked"] + baseline
            assert record["unexpected"] == record["domain_denied"] == 0
            assert record["explicit"] == [accepted if i == index else 0 for i in range(3)]
            implicit = record["implicit"][index]
            assert record["implicit"] == [implicit if i == index else 0 for i in range(3)]
            assert record["successful"] == implicit + accepted
            pending = record["discovered"] - accepted - record["revoked"] - 2 * baseline
            if pending == 0:
                return record
            assert pending == 1 and implicit - accepted - baseline in (0, 1)
            if time.monotonic() >= deadline:
                raise TimeoutError("mailbox probe did not finish")
            time.sleep(.02)

    def snapshot(self, index):
        counts = self.completed(index, preflight=True)
        accepted, denied = counts["explicit"][index], counts["revoked"]
        # The preflight makes one discovery-only failure and one accepted
        # implicit call before the deliberate wrong-selector rejection.
        assert counts["implicit"] == [accepted + 1 if i == index else 0 for i in range(3)]
        assert counts["explicit"] == [accepted if i == index else 0 for i in range(3)]
        assert counts["successful"] == 2 * accepted + 1
        assert counts["discovered"] == accepted + denied + 2
        assert counts["denied"] == denied + 1 and counts["wrong_selector"] == 1
        assert counts["domain_denied"] == counts["unexpected"] == 0
        return dict(mail_logins=accepted, mail_denials=denied)

    def revoke(self, index, denied):
        self.verify(index)
        assert type(denied) is bool
        self._command(index, denied=denied)

    def close(self):
        if self.proc is None:
            return
        proc, self.proc = self.proc, None
        try:
            out, _ = proc.communicate(timeout=20)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.communicate()
            raise TimeoutError("synthetic mailbox shutdown stalled") from None
        finally:
            proc.stdout.close()
        assert proc.returncode == 0 and b"1 passed; 0 failed" in out

