"""Verify settlement using the actual CLI and four isolated myceliumd launches.

The external lab issuer and measurement helpers have already stopped. Only
the test provider and read-only audits use the test executable here.
"""
from contextlib import contextmanager, ExitStack
import json
import os
import re
import subprocess
import time

if __package__:
    from .mycelium_handoff_profiles import _json, _read, _rpc
    from .mycelium_handoff_provider import Providers
else:
    from mycelium_handoff_profiles import _json, _read, _rpc
    from mycelium_handoff_provider import Providers


def _counts(provider):
    record = provider.completed(0, preflight=False)
    accepted, refused = record["implicit"][0], record["revoked"]
    assert record["implicit"] == record["explicit"] == [accepted, 0, 0]
    assert record["successful"] == 2 * accepted and record["discovered"] == accepted + refused
    assert record["denied"] == refused
    assert record["domain_denied"] == record["wrong_selector"] == record["unexpected"] == 0
    return accepted, refused


class Wallet:
    def __init__(self, suite, binary, member, provider, key):
        self.binary = binary
        self.suite = suite
        self.member = member
        self.profile = member / "profile"
        self.socket = member / "wallet.s"
        self.env = dict(PATH="/usr/bin:/bin", TMPDIR=str(member.parent), HOME=str(member.parent),
                        TOKIO_WORKER_THREADS="2")
        self.fixture = dict(self.env, MYCELIUM_SYNTHETIC_LAB="1")
        self.provider = provider
        self.key = key
        self.award = _json(member / "claim.json")["award"]
        assert self.award["id"] == key and len(key) == 32
        assert member == member.resolve(strict=True) and member.name == "award-lab"
        assert member.parent.name == "recipient" and not os.path.lexists(self.socket)
        self.original = _read(self.profile / "renewal-active.json")
        actor = json.loads(self.original)["config"]["access"]["payload"]
        assert actor["profile_id"] == self.award["profile_id"]
        assert actor["lease_id"] != self.award["lease_id"] and actor["scopes"] == ["reward"]
        assert actor["member_id"] == self.award["grant"]["member_id"]
        assert actor["member_key"] == self.award["grant"]["member_key"]
        self.audits = []

    def audit(self, step):
        assert not os.path.lexists(self.socket)
        assert _read(self.profile / "renewal-active.json") == self.original
        result = subprocess.run(
            [self.suite, "--ignored", "--exact", "rewards::tests::coordinator::lab::lab_wallet_audit"],
            env=dict(self.fixture, LAB_WALLET_STEP=step), cwd=self.member,
            stdin=subprocess.DEVNULL, capture_output=True, timeout=30)
        if result.returncode or b"1 passed; 0 failed" not in result.stdout:
            # Keep assertions about generated identities and signed receipts private.
            location = re.search(rb"([a-z0-9_]+[.]rs:[0-9]+:[0-9]+)", result.stdout + result.stderr)
            detail = location[1].decode() if location else "unavailable"
            raise RuntimeError(f"closed wallet audit failed at {step} ({detail})")
        self.audits.append(step)

    @contextmanager
    def open(self):
        before, denials = _counts(self.provider)
        assert not os.path.lexists(self.socket)
        child = subprocess.Popen(
            [self.binary, "--socket", self.socket, "serve", "--profile", self.profile, "--capmail"],
            cwd=self.member, env=self.env, stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            end = time.monotonic() + 30
            while child.poll() is None and time.monotonic() < end:
                try:
                    status = _rpc(self.socket, "status")
                except (FileNotFoundError, ConnectionRefusedError):
                    time.sleep(.05)
                    continue
                assert status["profile_id"] == self.award["profile_id"] and status["binding_count"] == 3
                assert status["capmail"]["authenticated"] and status["capmail"]["scopes"] == ["reward"]
                assert status["local_only"] and not any(status[k] for k in (
                    "local_receive_authorized", "local_export_authorized", "storage_ready", "peer_configured"))
                passed, denied = _counts(self.provider)
                assert passed > before and denied == denials
                break
            else:
                raise RuntimeError("standalone wallet did not authenticate")
            yield
        finally:
            if child.poll() is None:
                child.terminate()
            try:
                child.wait(timeout=20)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
                raise
            assert child.returncode == 0 and not os.path.lexists(self.socket)

    def cli(self, action, *, post=False, correction=None, execute=False, refused=None):
        cmd = [self.binary, "--socket", self.socket, "rewards", action]
        if action not in ("offers", "progress", "audit-wallet"):
            cmd.extend(["--id", self.key])
        if execute:
            assert action == "audit-wallet" and not post
            cmd.append("--execute")
        if correction is not None:
            assert action in ("correct", "acknowledge-correction") and correction in ("reverse", "restore")
            assert not post or action == "correct"
            cmd.extend(["--action", correction])
        result = subprocess.run([*cmd, *(["--post"] if post else [])], cwd=self.member, env=self.env,
                                stdin=subprocess.DEVNULL, capture_output=True, timeout=15)
        if action in ("progress", "audit-wallet"):
            assert not result.stderr, "private wallet command printed diagnostics"
        assert all(x not in result.stdout + result.stderr for x in (b"mbx_", b"@mail.", b"scap1."))
        try:
            reply = json.loads(result.stdout)
        except (ValueError, UnicodeDecodeError):
            raise RuntimeError(f"wallet {action} returned no usable reply ({result.returncode})") from None
        if result.returncode != int(refused is not None) or reply["ok"] is not (refused is None):
            code = reply.get("error")
            if not isinstance(code, str) or not re.fullmatch(r"(?:reward_[a-z_]{1,48}|authentication_required|invalid_reward_document|invalid_reward_id|invalid_reward_signature)", code):
                code = "unexpected_response"
            remaining = int(self.award["valid_until"] - time.time())
            raise RuntimeError(f"wallet {action} post={post} failed ({code}, {remaining}s left)")
        if refused is not None:
            assert reply == dict(ok=False, error=refused)
        elif action == "offers":
            # The signed offer names the original lease. A fresh login may
            # settle that service but cannot redisplay the old invitation.
            assert reply == dict(ok=True, offers=[], next=None, posted=False, transfer_started=False)
        elif action not in ("progress", "audit-wallet"):
            assert (reply["receipt"] if action == "settle" else reply)["id"] == self.key
        return reply


@contextmanager
def wallet_provider(suite, binary, member, key, changed_input):
    if not __debug__:
        raise RuntimeError("Run without -O so all checks execute")
    with ExitStack() as cleanup:
        provider = Providers()
        cleanup.callback(provider.close)
        wallet = Wallet(suite, binary, member, provider, key)
        trust_path = wallet.profile / "capmail-trust.json"
        trust = _json(trust_path)
        assert trust["server"] == "https://mail.example.test" and trust["mailbox"] == "member0@mail.example.test"
        assert "local_gateway" not in trust and _read(wallet.profile / "capmail.token").startswith(b"mbx_lab_only_member_0_")
        gateway, = provider.launch(suite, member, wallet.fixture, wallet=True)
        cleanup.enter_context(changed_input(trust_path, json.dumps(dict(trust, local_gateway=gateway)).encode()))
        assert _counts(provider) == (0, 0)
        yield wallet


def settle_wallet(suite, binary, member, key, checkpoint, changed_input, *, amount, seconds, rate):
    with wallet_provider(suite, binary, member, key, changed_input) as wallet:
        provider = wallet.provider
        wallet.audit("before")
        with wallet.open():
            checkpoint("fresh_login")
            wallet.cli("offers")
            receipt = wallet.cli("settle")["receipt"]
            assert not receipt["posted"] and receipt["amount_mbp"] == amount
            assert receipt["seconds"] == seconds and receipt["supplement_mbp_per_hour"] == rate
            provider._command(0, denied=True)
            refused = _rpc(wallet.socket, "authenticate", ok=False)
            assert refused["error"] == "capmail_access_denied"
            assert not _rpc(wallet.socket, "status")["capmail"]["authenticated"]
            wallet.cli("offers", refused="authentication_required")
            wallet.cli("settle", post=True, refused="authentication_required")
            checkpoint("production_wallet_denied")
        wallet.audit("preview")
        provider._command(0, denied=False)
        for retry, phase in [(False, "first"), (True, "replay")]:
            with wallet.open():
                checkpoint("replay_login" if retry else "posting_login")
                receipt = wallet.cli("settle", post=True)["receipt"]
                assert receipt["posted"] and receipt["replayed"] is retry and receipt["amount_mbp"] == amount
            wallet.audit(phase)
            checkpoint("replayed" if retry else "posted_wallet_offline")
        with wallet.open():
            receipt = wallet.cli("acknowledge")
            assert receipt["acknowledged"] and receipt["amount_mbp"] == amount
        wallet.audit("complete")
        logins, denied = _counts(provider)
        assert logins >= 4 and denied >= 1
        return dict(normal_daemon=True, external_loopback_mailbox=True, launches=4, verified_logins=logins,
                    revoked_mailbox_checks=denied, refused_post_before_credit=True, stopped_audits=wallet.audits,
                    previous_offer_absent=True, revoked_offers_refused=True,
                    same_renewed_identity=True, storage_attached=False, posted_mbp=amount, replay_added_mbp=0)

