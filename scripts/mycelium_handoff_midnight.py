"""Verify two live, synthetic handoff workers through the actual UTC day change."""
import hashlib
import sys
import time

if __package__:
    from .mycelium_handoff_profiles import _json, _read, _rpc
    from .verify_mycelium_quorum import check_private_activation
    from .verify_mycelium_standalone import rpc
else:
    from mycelium_handoff_profiles import _json, _read, _rpc
    from verify_mycelium_quorum import check_private_activation
    from verify_mycelium_standalone import rpc


DAY = 86400


def _digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def _preview(socket, files, remaining):
    try:
        plan = rpc(socket, "season", files=files, execute=False)
    except AssertionError:
        raise AssertionError("season preview refused") from None
    assert plan["preview"] and plan["received_bytes"] == 0
    assert plan["remaining_bytes"] == remaining > 0


class Midnight:
    """Observe two renewal workers, their enrollments and their shared route."""

    def __init__(self, profiles, middle, downstream, publisher=None):
        if not __debug__:
            raise RuntimeError("Run without -O so all checks execute")
        assert profiles.midnight and profiles.renewal
        assert profiles.env["MYCELIUM_SYNTHETIC_LAB"] == profiles.env["MYCELIUM_HANDOFF_MIDNIGHT"] == "1"
        assert middle.midnight and downstream.midnight
        assert (middle.member, downstream.member) == ("receiver", "recipient")
        assert middle.staged == downstream.staged
        self.profiles = profiles
        self.authorities = {"relay": middle, "recipient": downstream}
        self.day = middle.staged[0]["day"]
        self.boundary = (self.day + 1) * DAY
        assert 0 < self.boundary - time.time() <= 25 * 60, "start within 25 minutes of UTC midnight"
        self.publisher = publisher
        if publisher is not None:
            assert publisher.day == self.day and publisher.groups == self.authorities
            assert len(middle.staged) == 1 and middle.staged[0]["rev"] == 1
            first = publisher._current(1)
            assert first and first["epoch"] == middle.staged[0]
            assert publisher.observe_tomorrow() is None
            self.published = [first]
        else:
            assert [(e["day"], e["rev"]) for e in middle.staged] == [(self.day, 1), (self.day + 1, 0)]
        self.frozen = self._inputs()
        self.before = {}
        self.after = {}
        self.evidence = {}

    def _inputs(self):
        paths = []
        if self.publisher is not None:
            paths.extend(folder / "epoch-policy.json" for folder in self.publisher.directories)
            paths.append(self.publisher.publisher / "witnesses.json")
            paths.extend(folder / "config.json" for folder in self.publisher.signers)
        for role, authority in self.authorities.items():
            assert authority.profile == self.profiles.root / authority.member
            paths.extend(authority.profile / name for name in (
                "member.pk8", "capmail.token", "standing.scap", "capmail.json", "capmail-trust.json", "renewal.json"))
            if role == "relay":
                paths.append(authority.profile / "handoff.json")
            paths.extend(p / "policy.json" for p in (authority.coordinator, authority.issuer, *authority.witnesses))
        return [hashlib.sha256(_read(path)).digest() for path in paths]

    def _record(self, role, status, index):
        authority = self.authorities[role]
        member = authority.member
        path = authority.profile / "renewal-active.json"
        record = _json(path)
        active, cfg = record["active"], record["config"]
        package = active["package"]
        check_private_activation(authority.profile, path, package)
        original = self.profiles.grants[member]
        old = original["access"]["payload"]
        access = cfg["access"]["payload"]
        assert access["lease_id"] != old["lease_id"] and access == dict(old, lease_id=access["lease_id"])
        assert all(cfg[k] == original[k] for k in ("issuer_key", "swarm_id", "mailbox"))
        assert cfg["access"]["signer_pubkey_b64"] == cfg["issuer_key"]
        assert package["swarm_id"] == cfg["swarm_id"] and package["membership"] == cfg["membership"]
        assert cfg["membership"]["certificate"] == original["membership"]["certificate"]
        assert active["history"] == []
        if self.publisher is not None:
            slot = self.published[index]
        else:
            policy = _json(authority.coordinator / "policy.json")
            slot = policy["next_epoch"] if index else policy
        assert package["epoch"] == slot["epoch"] == authority.staged[index]
        assert package["epoch_psk"] == slot["epoch_psk"]
        assert len(package["key_signatures"]) == 3
        assert {k["signer_cert_id"] for k in package["key_signatures"]} == authority.witness_ids
        proofs = cfg["membership"]["subnet_attestations"]
        assert len(proofs) == len({p["signer_pubkey_b64"] for p in proofs}) == 3
        assert all(p["payload"]["lease_id"] == access["lease_id"] for p in proofs)
        incoming = cfg["transport_permit"]
        assert incoming["approval"] == _digest(cfg["access"]["signature_b64"])
        assert incoming["receive"] and not incoming["export"] and incoming["governance_generation"] == 0
        assert incoming["local_sha256"] == self.profiles.pins[member]
        assert incoming["peer_sha256"] == self.profiles.pins["sender" if role == "relay" else "relay"]
        assert incoming["issued_at"] // DAY == self.day + index
        assert incoming["issued_at"] <= time.time() < incoming["expires_at"] <= (self.day + index + 1) * DAY
        if not index:
            assert incoming["expires_at"] == self.boundary
        if role == "relay":
            extra = cfg["handoff_permit"]
            assert extra["approval"] == _digest("monarr.mycelium.handoff.v1/" + incoming["signature"])
            assert extra["local_sha256"] == self.profiles.pins["relay"]
            assert extra["peer_sha256"] == self.profiles.pins["recipient"]
            assert extra["export"] and not extra["receive"]
            assert all(extra[k] == incoming[k] for k in ("governance_generation", "issued_at", "expires_at"))
        else:
            assert "handoff_permit" not in cfg
        mail = status["capmail"]
        renewal = mail["renewal"]
        assert status["profile_id"] == old["profile_id"] and status["storage_pool_id"] == self.profiles.pools[member]
        assert status["local_export_authorized"] is (role == "relay")
        assert status["local_receive_authorized"] is (role == "recipient")
        assert mail["authenticated"] and mail["transport_permit_expires_at"] == incoming["expires_at"]
        assert renewal["epoch_day"] == self.day + index and renewal["epoch_revision"] == package["epoch"]["rev"]
        assert renewal["last_installed"] // DAY == self.day + index
        if index:
            prior = self.before[role]
            old_config = prior["config"]
            assert active["base"] == prior["active"]["base"]
            assert access["lease_id"] != old_config["access"]["payload"]["lease_id"]
            assert package["lease"] != prior["active"]["package"]["lease"]
            assert package["epoch_psk"] != prior["active"]["package"]["epoch_psk"]
            assert cfg["access"]["signature_b64"] != old_config["access"]["signature_b64"]
            permits = ("transport_permit", "handoff_permit") if role == "relay" else ("transport_permit",)
            for name in permits:
                assert cfg[name]["signature"] != old_config[name]["signature"]
        return record

    def enroll(self, selected):
        assert selected["capmail"]["renewal"]["state"] == "renewed"
        self.listener = selected["paired_listen"]
        self.before["relay"] = self._record("relay", selected, 0)
        self.authorities["relay"].report()

    def _observe_publication(self):
        if self.publisher is None or len(self.published) == 2:
            return
        slot = self.publisher.observe_tomorrow()
        if slot is not None:
            self.published.append(slot)
            self.evidence["epoch_quorum"] = dict(
                independent_member_readers=sum(len(g.daily_directories) for g in self.authorities.values()),
                distinct_signers=len(self.publisher.signers),
                shared_daily_directories=len(self.publisher.directories),
                published_days=[self.day, self.day + 1], operator_provisioned_epochs=False,
                seconds_to_observe_publication=round(time.time() - self.boundary, 3),
                post_boundary_policy_changes=0, publisher_restarts=0)

    def cross(self, relay, recipient, season, remaining, checkpoint):
        sockets = {"relay": relay, "recipient": recipient}
        assert all(s == self.profiles._socket(role) for role, s in sockets.items())
        processes = {role: self.profiles.active[role] for role in sockets}
        assert self.boundary - time.time() > 5, "too late to bootstrap the recipient before midnight"
        bootstrap = not (self.authorities["recipient"].profile / "renewal-active.json").exists()
        if bootstrap:
            _rpc(recipient, "authenticate")
        for role, authority in self.authorities.items():
            status = self.profiles._status(role)
            self.before[role] = self._record(role, status, 0)
            assert authority.report()["observed_epoch_days"] == [self.day]
        assert (self.before["relay"]["active"]["package"]["epoch_psk"]
                == self.before["recipient"]["active"]["package"]["epoch_psk"])
        if self.publisher is not None:
            self.publisher.check_installed(self.published[0])
            assert self.publisher.observe_tomorrow() is None
        assert self.frozen == self._inputs()
        _preview(recipient, season, remaining)
        checkpoint("both_members_before_midnight")
        start = time.monotonic()
        seconds = self.boundary - time.time()
        assert 0 < seconds <= 25 * 60
        deadline = start + seconds + 95
        sample = start
        samples = 0
        waiting = set(sockets)
        delays = {}
        retries = {role: set() for role in sockets}
        print(f"UTC midnight in {seconds:.1f}s, 2 members ready, {remaining} bytes pending",
              file=sys.stderr, flush=True)
        # No manual authentication, policy edits, transfers or restarts from
        # here until both workers have installed and activated tomorrow's key.
        while waiting:
            now = time.monotonic()
            if now > deadline:
                raise TimeoutError("scheduled handoff renewal did not complete on both members")
            self._observe_publication()
            # A member may install the new key between entering the loop and
            # reading its private record. Capture the publisher's decision first.
            can_sample = self.publisher is None or len(self.published) == 2 or time.time() < self.boundary - 3
            if now >= sample and can_sample:
                for authority in self.authorities.values():
                    # Sampling while requests are in flight must not assert
                    # that all witnesses have already journaled the request.
                    authority._snapshot()
                samples += 1
                sample = now + 25
                if self.boundary - time.time() > 20 and samples % 6 == 0:
                    checkpoint(f"waiting_for_midnight_{samples}")
            for role in list(waiting):
                assert self.profiles.active[role] is processes[role] and processes[role].poll() is None
                sent = time.time()
                status = _rpc(sockets[role], "status")
                if role == "relay":
                    assert status["paired_listen"] == self.listener
                report = status["capmail"]["renewal"]
                if sent < self.boundary:
                    continue
                checked = report["checked_at"]
                if (checked is not None and checked >= self.boundary
                        and report["state"] not in ("renewed", "current")
                        and checked not in retries[role]):
                    retries[role].add(checked)
                    print(f"UTC +{checked - self.boundary}s, {role} awaiting retry {len(retries[role])}",
                          file=sys.stderr, flush=True)
                if report["epoch_day"] != self.day + 1:
                    assert not status["local_export_authorized"] and not status["local_receive_authorized"]
                    continue
                if report["state"] == "checking":
                    continue
                assert report["state"] in ("renewed", "current")
                self._observe_publication()
                assert self.publisher is None or len(self.published) == 2
                status = self.profiles._status(role)
                self.after[role] = self._record(role, status, 1)
                delays[role] = status["capmail"]["renewal"]["last_installed"] - self.boundary
                waiting.remove(role)
            if waiting:
                time.sleep(min(2, max(.15, self.boundary - time.time())))
        assert (self.after["relay"]["active"]["package"]["epoch_psk"]
                == self.after["recipient"]["active"]["package"]["epoch_psk"])
        if self.publisher is not None:
            self.publisher.check_installed(self.published[1])
        assert self.frozen == self._inputs()
        _preview(recipient, season, remaining)
        checkpoint("both_members_after_midnight")
        print(f"UTC renewal complete, relay +{delays['relay']}s, recipient +{delays['recipient']}s, "
              f"{remaining} bytes pending", file=sys.stderr, flush=True)
        self.evidence.update(real_time=True, actual_utc_midnight=True, accelerated_clock=False,
                             staged_revisions=[e["rev"] for e in self.authorities["relay"].staged],
                             pre_boundary_recipient_bootstrap=bootstrap,
                             post_boundary_manual_logins=0, automatic_renewals=2,
                             seconds_after_midnight=delays, same_listener=True,
                             observed_failed_passes={role: len(attempts) for role, attempts in retries.items()},
                             nonce_samples=samples, bytes_remaining_during_renewal=remaining)

    def report(self, reopened):
        assert self.frozen == self._inputs() and len(self.after) == 2
        if self.publisher is not None:
            self.publisher.check_installed(self.published[1])
        assert reopened["local_receive_authorized"] and not reopened["local_export_authorized"]
        assert reopened["capmail"]["renewal"]["epoch_day"] == self.day + 1
        counts = {}
        for role, authority in self.authorities.items():
            assert _json(authority.profile / "renewal-active.json") == self.after[role]
            report = authority.report()
            assert report["observed_epoch_days"] == [self.day, self.day + 1]
            assert report["observed_leases"] == 2 and report["observed_key_signatures"] == 6
            assert report["issuer_grants"] >= 2 and report["witnessed_requests"] >= 2
            counts[role] = report
        return dict(self.evidence, original_receive_resumed=True, unchanged_enrollment=True,
                    renewed_handoff=True, renewed_recipient=True, authorities=counts)
