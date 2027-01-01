"""Exercise the two-node readiness check using synthetic status text only."""
from datetime import datetime, timedelta, timezone
import hashlib
import io
import json
import re
from contextlib import redirect_stdout, redirect_stderr
from pathlib import Path
import tempfile
import unittest
from unittest import mock

from verify_mycelium_fly import isolated_endpoint
from inspect_mycelium_fly import CHECK, LAB, main, pair_ready, summarize, two_renewals


DECISION = datetime(2026, 12, 29, 4, 6, 0, tzinfo=timezone.utc)
START = DECISION - timedelta(seconds=3)
DAY = int(DECISION.timestamp()) // 86400


def observation(**changes):
    timestamp = "2026-12-29T04:05:12.123456789Z"
    data = dict(state="current", governance_generation=2, transport_ready=True,
                source_configured=True, checked_at=timestamp, last_governance_sync=timestamp,
                observed_at="2026-12-29T04:05:59.123456789Z", transport_epoch_day=DAY,
                transport_epoch_revision=0, transport_governance_generation=2,
                transport_key_bound=True, transport_issuer_activated=False,
                transport_lease_issued_at="2026-12-29T02:06:00Z",
                transport_lease_expires_at="2026-12-29T08:06:00Z",
                capmail_connected=True, capmail_last_poll_at=timestamp,
                lease_standing="ACTIVE", lease_ttl_secs=14400, psk_ttl_secs=3600,
                peer_transport_available=True, cryo_active=False)
    data.update(changes)
    # Model the filter in the SSH command without invoking any remote tool.
    raw = json.dumps({"membership_renewal": data, "capmail_address": "example@mail.invalid",
                      "member_id": "private-value"}, separators=(",", ":"))
    expression = CHECK.split("grep -Eo '", 1)[1].split("'", 1)[0]
    fields = [match[0] for match in re.finditer(expression, raw)]
    return ["HTTP/1.1 200 ", *fields, "isolated-rehearsal-clean", "2026-12-29T04:06:00Z"]


def captures():
    samples = []
    for index in range(3):
        when = DECISION + timedelta(hours=3 * index)
        reports = {}
        for n, app in enumerate(LAB):
            def at(seconds):
                return (when + timedelta(seconds=seconds)).isoformat()

            rows = observation(
                observed_at=at(-1), last_governance_sync=at(-12), capmail_last_poll_at=at(-15),
                checked_at=at(-17), transport_issuer_activated=index > 0,
                transport_lease_issued_at=at(-11 + n),
                transport_lease_expires_at=at(21589 + n), lease_ttl_secs=21590 + n,
                last_attempt=at(-13), last_installed=at(-9 + n),
            )
            rows[-1] = at(0)
            report = summarize(rows)
            report.update(inspection_started_at=at(-3), inspection_decided_at=at(0))
            reports[app] = report
        samples.append(reports)
    return samples


class LabStatusTests(unittest.TestCase):
    def ready(self, **changes):
        return pair_ready({LAB[0]: summarize(observation()),
                           LAB[1]: summarize(observation(**changes))}, START, DECISION)

    def test_restarted_endpoint_requires_original_identity_and_transport(self):
        local, peer = b"test local", b"test peer"
        old = dict(service="myceliumd", version=1, ready=True, paired_ready=True, storage_ready=True,
                   profile_id="test", storage_pool_id="a"*32, isolated_pair=True, local_only=False,
                   tls_certificate_sha256=hashlib.sha256(local).hexdigest(),
                   tls_peer_sha256=hashlib.sha256(peer).hexdigest())
        self.assertEqual(isolated_endpoint(dict(old), local, peer, prior=old), "a"*32)
        for key, value in [("profile_id", "other"), ("storage_pool_id", "b"*32),
                           ("tls_certificate_sha256", old["tls_peer_sha256"]),
                           ("tls_peer_sha256", old["tls_certificate_sha256"]),
                           ("isolated_pair", False), ("local_only", True), ("storage_ready", False)]:
            with self.subTest(field=key), self.assertRaises(AssertionError):
                isolated_endpoint({**old, key: value}, local, peer, prior=old)

    def test_both_members_and_only_status_fields(self):
        self.assertTrue(self.ready())
        report = summarize(observation())
        self.assertNotIn("private-value", json.dumps(report))
        self.assertNotIn("@mail", json.dumps(report))
        self.assertFalse(pair_ready({LAB[0]: report}, START, DECISION))

    def test_live_inbox_cannot_substitute_for_renewal(self):
        for changed in [dict(state="renewing"), dict(governance_generation=None),
                        dict(governance_generation=3), dict(source_configured=False),
                        dict(transport_ready=False), dict(peer_transport_available=False),
                        dict(psk_ttl_secs=0), dict(lease_ttl_secs=0), dict(cryo_active=True)]:
            with self.subTest(changed=changed):
                self.assertFalse(self.ready(**changed))

    def test_revision_zero_needs_verified_key_and_active_signed_interval(self):
        self.assertTrue(self.ready(transport_key_bound=True, transport_epoch_revision=0))
        for changed in [dict(transport_key_bound=False), dict(transport_key_bound=None),
                        dict(transport_key_bound=1),
                        dict(transport_lease_issued_at="2026-12-29T04:06:01Z"),
                        dict(transport_lease_expires_at="2026-12-29T04:06:03Z")]:
            with self.subTest(changed=changed):
                self.assertFalse(self.ready(**changed))

    def test_two_renewals_require_fresh_worker_grants_on_each_host(self):
        self.assertTrue(two_renewals(captures()))
        self.assertFalse(two_renewals(captures()[:2]))
        for app in LAB:
            for change in (
                dict(transport_issuer_activated=False), dict(transport_key_bound=False),
                dict(transport_lease_issued_at=captures()[1][app]["transport_lease_issued_at"]),
                dict(last_attempt=captures()[1][app]["last_attempt"]),
                dict(last_installed=captures()[1][app]["last_installed"]),
                dict(capmail_connected=False), dict(rehearsal_clean=False),
                dict(renewal_state="renewing"), dict(lease_standing="EXPIRED"),
            ):
                with self.subTest(app=app, change=change):
                    samples = captures()
                    samples[-1][app].update(change)
                    self.assertFalse(two_renewals(samples))
        repeated = captures()
        repeated[2] = repeated[1]
        self.assertFalse(two_renewals(repeated))
        copied = captures()
        copied[1][LAB[1]] = dict(copied[1][LAB[0]])
        self.assertFalse(two_renewals(copied))
        rollback = captures()
        for app in LAB:
            rollback[1][app]["transport_epoch_revision"] = 1
        self.assertFalse(two_renewals(rollback))

    def test_verify_local_observations_never_invokes_ssh_or_echoes_input(self):
        with tempfile.TemporaryDirectory() as folder, mock.patch("inspect_mycelium_fly.inspect") as ssh:
            files = [Path(folder) / f"capture{i}.json" for i in range(3)]
            for path, sample in zip(files, captures()):
                path.write_text(json.dumps(sample))
            out, err = io.StringIO(), io.StringIO()
            with mock.patch("sys.argv", ["inspect", "--verify-renewals", *map(str, files)]), \
                    redirect_stdout(out), redirect_stderr(err):
                self.assertEqual(main(), 0)
                files[1].write_text('{"field":"private-value","field":"private-value"}')
                self.assertEqual(main(), 1)
            self.assertTrue(json.loads(out.getvalue())["two_issuer_activations_per_host"])
            self.assertNotIn("private-value", out.getvalue() + err.getvalue())
            ssh.assert_not_called()

    def test_first_generation_is_valid_and_transition_is_visible(self):
        genesis = summarize(observation(governance_generation=0, transport_governance_generation=0))
        self.assertTrue(pair_ready(dict.fromkeys(LAB, genesis), START, DECISION))
        self.assertEqual(summarize(observation(state="renewing"))["renewal_state"], "renewing")

    def test_both_observations_must_be_recent(self):
        for field in ("capmail_last_poll_at", "checked_at", "last_governance_sync"):
            for value in (None, "2026-12-29T04:04:30Z", "2026-12-29T04:06:01Z"):
                self.assertFalse(self.ready(**{field: value}))

    def test_both_transports_must_agree_with_current_day_and_roster(self):
        for changed in [dict(transport_epoch_day=None), dict(transport_epoch_day=DAY-1),
                        dict(transport_epoch_revision=1), dict(transport_epoch_revision=None),
                        dict(transport_governance_generation=1),
                        dict(transport_governance_generation=None)]:
            with self.subTest(changed=changed):
                self.assertFalse(self.ready(**changed))
        for changed in [dict(transport_epoch_day=DAY-1), dict(transport_epoch_day=DAY+1),
                        dict(transport_governance_generation=3), dict(transport_epoch_revision=None)]:
            common = summarize(observation(**changed))
            self.assertFalse(pair_ready(dict.fromkeys(LAB, common), START, DECISION))

    def test_sample_age_consumes_lease_epoch_and_poll_windows(self):
        for field in ("psk_ttl_secs", "lease_ttl_secs"):
            with self.subTest(field=field):
                self.assertFalse(self.ready(**{field: 1}))
                self.assertFalse(self.ready(**{field: 4}))
                self.assertTrue(self.ready(**{field: 5}))
        for field in ("capmail_last_poll_at", "last_governance_sync", "checked_at"):
            report = summarize(observation(**{field: "2026-12-29T04:04:40Z"}))
            pair = dict.fromkeys(LAB, report)
            self.assertTrue(pair_ready(pair, START, DECISION))
            self.assertFalse(pair_ready(pair, START, DECISION + timedelta(seconds=10)))

    def test_remote_clocks_must_fit_the_local_observation_window(self):
        self.assertFalse(self.ready(observed_at=None))
        self.assertFalse(self.ready(observed_at="2026-12-29T04:05:53Z"))
        self.assertFalse(self.ready(observed_at="2026-12-29T04:06:02Z"))
        pair = dict.fromkeys(LAB, summarize(observation()))
        for offset in (-200, 200):
            shift = timedelta(seconds=offset)
            self.assertFalse(pair_ready(pair, START+shift, DECISION+shift))
        self.assertFalse(pair_ready(pair, DECISION, START))

    def test_day_change_between_sampling_and_verdict_holds_pair(self):
        t = "2026-12-29T23:59:59Z"
        rows = observation(checked_at=t, last_governance_sync=t, capmail_last_poll_at=t, observed_at=t)
        rows[-1] = t
        start = datetime.fromisoformat(t.replace("Z", "+00:00"))
        pair = dict.fromkeys(LAB, summarize(rows))
        self.assertFalse(pair_ready(pair, start, start+timedelta(seconds=1)))

    def test_refuse_ambiguous_or_unexpected_output(self):
        for extra in ('"state":"current"', '"unexpected":"value"'):
            lines = observation()
            lines.insert(-2, extra)
            with self.assertRaises(ValueError):
                summarize(lines)


if __name__ == "__main__":
    unittest.main()
