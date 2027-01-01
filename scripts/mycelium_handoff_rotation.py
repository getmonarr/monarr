"""Assertions for live, paired handoff approvals on an isolated test swarm."""
import hashlib
import time

if __package__:
    from .mycelium_handoff_profiles import _json, _read
    from .verify_mycelium_quorum import check_private_activation
    from .verify_mycelium_standalone import rpc
else:
    from mycelium_handoff_profiles import _json, _read
    from verify_mycelium_quorum import check_private_activation
    from verify_mycelium_standalone import rpc


def _digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


class Rotation:
    def __init__(self, profiles, authority):
        self.profiles = profiles
        self.authority = authority
        self.directory = profiles.root / "receiver"
        self.path = self.directory / "renewal-active.json"
        self.immutable = self._inputs()
        self.seen = []
        self.evidence = {}

    def _inputs(self):
        return {name: hashlib.sha256(_read(self.directory / name)).digest() for name in (
            "capmail.json", "standing.scap", "member.pk8", "capmail.token",
            "capmail-trust.json", "renewal.json", "handoff.json")}

    def _record(self, revision, status, *, approved=True, other_peer=None):
        assert self.immutable == self._inputs()
        original = self.profiles.grants["receiver"]
        installed = _json(self.path)
        active = installed["active"]
        package = active["package"]
        check_private_activation(self.directory, self.path, package)
        config = installed["config"]
        incoming = config["transport_permit"]
        payload = config["access"]["payload"]
        old = original["access"]["payload"]
        assert old["scopes"] == ["receive", "reward"]
        assert payload["lease_id"] != old["lease_id"]
        assert payload == dict(old, lease_id=payload["lease_id"], scopes=["reward", "receive"])
        assert config["issuer_key"] == original["issuer_key"]
        assert config["membership"] == package["membership"]
        assert config["membership"]["certificate"] == original["membership"]["certificate"]
        assert len(package["key_signatures"]) == 3
        witnesses = config["membership"]["subnet_attestations"]
        assert len(witnesses) == 3 and len({w["signer_pubkey_b64"] for w in witnesses}) == 3
        assert all(w["payload"]["lease_id"] == payload["lease_id"] for w in witnesses)
        approved_epoch = _json(self.directory.parent / "coordinator/policy.json")
        assert approved_epoch["epoch"] == package["epoch"] and approved_epoch["epoch_psk"] == package["epoch_psk"]
        assert active["history"] == [] and package["epoch"]["rev"] == revision
        assert incoming["approval"] == _digest(config["access"]["signature_b64"])
        assert incoming["receive"] and not incoming["export"]
        assert incoming["local_sha256"] == self.profiles.pins["receiver"]
        assert incoming["peer_sha256"] == self.profiles.pins["sender"]
        assert incoming["governance_generation"] == 0
        assert incoming["issued_at"] <= time.time() < incoming["expires_at"]
        assert incoming["expires_at"] <= (package["epoch"]["day"] + 1) * 86400
        assert status["profile_id"] == old["profile_id"] and status["handoff"]
        assert status["local_export_authorized"] is approved and not status["local_receive_authorized"]
        mail = status["capmail"]
        assert mail["authenticated"] and mail["renewal"]["epoch_revision"] == revision
        assert mail["governance_generation"] == incoming["governance_generation"]
        if approved or other_peer:
            downstream = config["handoff_permit"]
            assert downstream["local_sha256"] == self.profiles.pins["relay"]
            assert downstream["peer_sha256"] == (other_peer or self.profiles.pins["recipient"])
            assert downstream["export"] and not downstream["receive"]
            assert downstream["approval"] == _digest("monarr.mycelium.handoff.v1/" + incoming["signature"])
            assert all(downstream[k] == incoming[k] for k in ("governance_generation", "issued_at", "expires_at"))
        else:
            assert "handoff_permit" not in config
        if approved:
            assert mail["transport_permit_expires_at"] == downstream["expires_at"]
            assert sorted(mail["scopes"]) == ["export", "reward"]
        else:
            assert mail["transport_permit_expires_at"] is None
            assert mail["scopes"] == ["reward"]
        for prior in self.seen:
            assert prior["config"]["access"]["payload"]["lease_id"] != payload["lease_id"]
            assert prior["config"]["transport_permit"]["signature"] != incoming["signature"]
            previous = prior["active"]["package"]
            if previous["epoch"]["rev"] == revision:
                assert revision == 2 and approved and "handoff_permit" not in prior["config"]
                assert previous["epoch"] == package["epoch"] and previous["epoch_psk"] == package["epoch_psk"]
            else:
                assert previous["epoch_psk"] != package["epoch_psk"]
            if (approved or other_peer) and "handoff_permit" in prior["config"]:
                assert prior["config"]["handoff_permit"]["signature"] != downstream["signature"]
        self.seen.append(installed)

    def enroll(self, status):
        assert status["capmail"]["renewal"]["state"] == "renewed"
        self._record(1, status)
        self.evidence["initial_online_grant"] = True

    def _repair(self, relay, recipient, season, remaining, checkpoint, omitted):
        # A valid receive renewal omitted the downstream route. Even existing
        # exports must be unusable, and B must retain reward access throughout.
        listener = omitted["paired_listen"]
        installed = _read(self.path)
        renewal = omitted["capmail"]["renewal"]
        assert renewal["last_installed"] == renewal["checked_at"]
        rpc(recipient, "season", files=season, execute=True, ok=False)
        checkpoint("handoff_omitted")
        before = self.authority.report()
        assert before["observed_leases"] == before["issuer_grants"] == 2
        assert before["witnessed_requests"] == 3  # Includes the issuer outage.

        # The first manual check makes a real early request. The issuer
        # signs a fresh lease, still without the handoff. A second check
        # should only poll governance while the independent retry cools down.
        for attempt in (1, 2):
            self.authority.after_last_grant()
            rpc(relay, "authenticate")
            held = rpc(relay, "status")
            mail = held["capmail"]
            assert held["paired_listen"] == listener and held["handoff"]
            assert not held["local_export_authorized"] and not held["local_receive_authorized"]
            assert mail["authenticated"] and mail["scopes"] == ["reward"]
            assert mail["transport_permit_expires_at"] is None and mail["governance_generation"] == 0
            assert mail["renewal"]["state"] == "current" and mail["renewal"]["epoch_revision"] == 2
            assert mail["renewal"]["last_installed"] == renewal["last_installed"]
            assert _read(self.path) == installed
            counts = self.authority.report()
            assert counts["governance_polls"] == before["governance_polls"] + attempt
            assert counts["issuer_grants"] == 3 and counts["witnessed_requests"] == 4
            assert counts["observed_leases"] == 2
        checkpoint("handoff_retry_held")

        # Restore ONLY the issuer policy. No further authenticate calls,
        # operator revision, listener restart or profile writes by the lab.
        self.authority.set_recipient(self.profiles.pins["recipient"])
        deadline = time.monotonic() + 145
        while time.monotonic() < deadline:
            status = rpc(relay, "status")
            assert status["paired_listen"] == listener
            mail = status["capmail"]
            assert mail["authenticated"] and not status["local_receive_authorized"]
            if status["local_export_authorized"]:
                assert mail["renewal"]["state"] == "renewed"
                break
            assert mail["scopes"] == ["reward"] and mail["transport_permit_expires_at"] is None
            time.sleep(.2)
        else:
            raise TimeoutError("no scheduled handoff recovery on the unchanged revision")
        self._record(2, status)
        counts = self.authority.report()
        assert counts["observed_leases"] == 3 and counts["issuer_grants"] == 4
        assert counts["witnessed_requests"] == 5 and counts["staged_revision"] == 2
        plan = rpc(recipient, "season", files=season, execute=False)
        assert plan["preview"] and plan["remaining_bytes"] == remaining and plan["received_bytes"] == 0
        checkpoint("handoff_renewed")
        self.evidence.update(reordered_scopes_preserved=True, omitted_handoff_reward_only=True,
                             denied_retry_preserved_grant=True, immediate_retry_throttled=True,
                             scheduled_handoff_recovery=True, same_epoch_and_key=True,
                             handoff_delay_seconds=mail["renewal"]["checked_at"] - renewal["checked_at"])

    def recover(self, relay, recipient, season, remaining, checkpoint):
        # Force the outage while a particular file is partially received.
        # Only the operator revises the authorized epoch. The member has to
        # learn the revision, request a lease and authenticate on its own.
        self.authority.suspend()
        assert self.authority.revision() == 2
        rpc(relay, "authenticate")
        held = rpc(relay, "status")
        report = held["capmail"]["renewal"]
        assert report["state"] == "renewal_unavailable" and report["held_at"] == "issuer_request"
        assert held["local_export_authorized"] and report["epoch_revision"] == 1
        assert _json(self.path) == self.seen[0]
        assert rpc(recipient, "season", files=season, execute=False)["remaining_bytes"] == remaining
        checkpoint("issuer_unavailable")
        self.authority.resume()
        self.authority.set_recipient(None)
        deadline = time.monotonic() + 95
        while time.monotonic() < deadline:
            status = rpc(relay, "status")
            assert status["paired_listen"] == held["paired_listen"]
            result = status["capmail"]["renewal"]
            if result["state"] == "renewed" and result["epoch_revision"] == 2:
                break
            assert status["local_export_authorized"]
            time.sleep(.2)
        else:
            raise TimeoutError("no automatic renewal after profile issuer recovery")
        self._record(2, status, approved=False)
        self._repair(relay, recipient, season, remaining, checkpoint, status)
        self.evidence.update(issuer_outage_preserved_previous_grant=True,
                             renewal_delay_seconds=result["checked_at"] - report["checked_at"],
                             scheduled_recovery=True, same_listener=True,
                             bytes_remaining_during_renewal=remaining)
        # A valid signature for a different recipient cannot override the
        # enrolled route. Keep the receiver's partial and all file grants.
        other = hashlib.sha256(_read(self.authority.issuer / "cert.der")).hexdigest()
        assert other not in self.profiles.pins.values()
        for revision, peer in [(3, other), (4, self.profiles.pins["recipient"])]:
            self.authority.set_recipient(peer)
            assert self.authority.revision() == revision
            rpc(relay, "authenticate")
            current = rpc(relay, "status")
            assert current["paired_listen"] == held["paired_listen"]
            assert current["capmail"]["renewal"]["state"] == "renewed"
            self._record(revision, current, approved=peer != other,
                         other_peer=other if peer == other else None)
            if peer == other:
                rpc(recipient, "season", files=season, execute=True, ok=False)
                checkpoint("different_recipient_held")
            else:
                plan = rpc(recipient, "season", files=season, execute=False)
                assert plan["preview"] and plan["remaining_bytes"] == remaining
                checkpoint("approved_recipient_restored")
        self.evidence.update(signed_wrong_recipient_blocked=True, original_recipient_restored=True)

    def withdraw(self, relay, recipient, film, checkpoint):
        # Use the same endpoint, issuer, member and peer certificates. Change
        # only the authority decision and the epoch that prompts a fresh check.
        self.authority.set_recipient(None)
        assert self.authority.revision() == 5
        rpc(relay, "authenticate")
        status = rpc(relay, "status")
        assert status["capmail"]["renewal"]["state"] == "renewed"
        self._record(5, status, approved=False)
        rpc(recipient, "receive", **film, ok=False)
        exports = rpc(relay, "exports")["exports"]
        assert len(exports) == 4 and not any(g["active"] for g in exports)
        assert any(g["export_id"] == film["id"] and not g["revoked"] for g in exports)
        checkpoint("handoff_withdrawn")
        self.evidence.update(issuer_withdrawal_blocked_existing_export=True,
                             membership_preserved=True, revisions=[1, 2, 3, 4, 5])

    def report(self, reopened):
        assert self.immutable == self._inputs()
        revisions = [item["active"]["package"]["epoch"]["rev"] for item in self.seen]
        assert revisions == [1, 2, 2, 3, 4, 5]
        assert _json(self.path) == self.seen[-1]
        assert reopened["local_receive_authorized"] and not reopened["local_export_authorized"]
        assert reopened["capmail"]["renewal"]["epoch_revision"] == 5
        counts = self.authority.report()
        assert counts["issuer_grants"] == 7 and counts["witnessed_requests"] == 8
        assert counts["observed_leases"] == 6 and counts["observed_key_signatures"] == 18
        assert counts["issuer_policy_withdrawn"] and counts["staged_revision"] == 5
        return dict(self.evidence, original_receive_resumed=True, unchanged_enrollment=True,
                    installed_revisions=revisions, authority=counts, real_time=True, same_day=True)
