"""Test the UTC observer on disposable records. No daemons or host clock edits."""
import json
from contextlib import redirect_stderr
from io import StringIO
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

from mycelium_daily_quorum import EpochQuorum
from mycelium_handoff_midnight import DAY, Midnight
import mycelium_handoff_midnight as midnight
from mycelium_handoff_renewal import _publish
import verify_mycelium_handoff as handoff


class MidnightPublisherTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        panel = self.panel = EpochQuorum.__new__(EpochQuorum)
        panel.day = 20000
        panel.policy = dict(participants=["a", "b", "c"], revision=1, swarm_id="fixture")
        panel.worker = Mock()
        panel.worker.poll.return_value = None
        panel.signers = [self.root / name for name in panel.policy["participants"]]
        panel.publisher = self.root / "publisher"
        panel.directories = panel.signers + [panel.publisher]
        panel.processes = {}
        for folder in panel.directories:
            folder.mkdir()
            if folder != panel.publisher:
                proc = Mock()
                proc.poll.return_value = None
                panel.processes[folder] = (proc, "loopback")
        panel.groups = {}
        for name in ("relay", "recipient"):
            folders = {self.root / f"{name}-{i}": source for i, source in enumerate(panel.directories)}
            for folder in folders:
                folder.mkdir()
                _publish(folder / "config.json", dict(member_id=name))
                _publish(folder / "nonces.json", dict(member=name, epoch=dict(
                    member=name, binding=dict(day=panel.day + 1, rev=1))))
            panel.groups[name] = SimpleNamespace(daily_directories=folders, staged=[])
        panel.excluded = set()
        self.first = panel._accept(self.slot(panel.day, "first"))
        for folder in panel.directories:
            _publish(folder / f"epoch-{panel.day}.json", self.first)
        self.next = self.slot(panel.day + 1, "second")
        observer = self.observer = Midnight.__new__(Midnight)
        observer.day = panel.day
        observer.boundary = (panel.day + 1) * DAY
        observer.publisher = panel
        observer.authorities = panel.groups
        observer.published = [self.first]
        observer.evidence = {}

    def slot(self, day, key):
        ids = self.panel.policy["participants"]
        return dict(epoch_psk=key, epoch=dict(day=day, rev=1, swarm_id_hex="fixture",
                    committed_cert_ids=ids, revealed_cert_ids=ids,
                    quorum_sigs=[dict(signer_cert_id=i) for i in ids]))

    def write(self, folders, slot):
        for folder in folders:
            _publish(folder / f"epoch-{self.panel.day + 1}.json", slot)

    def observe(self, seconds):
        with patch("time.time", return_value=self.observer.boundary + seconds):
            self.observer._observe_publication()

    def test_waits_for_all_four_files_and_records_no_secrets(self):
        self.observe(-1)
        self.observe(0)
        self.write(self.panel.signers, self.next)
        self.observe(1)
        self.assertEqual(self.observer.published, [self.first])
        self.write([self.panel.publisher], self.next)
        self.observe(2)
        self.observe(3)
        self.panel.check_installed(self.next)
        for group in self.panel.groups.values():
            self.assertEqual(group.staged, [self.first["epoch"], self.next["epoch"]])
        evidence = self.observer.evidence["epoch_quorum"]
        self.assertEqual(evidence["seconds_to_observe_publication"], 2)
        self.assertEqual(evidence["independent_member_readers"], 8)
        self.assertEqual(evidence["published_days"], [20000, 20001])
        self.assertNotIn("epoch_psk", json.dumps(evidence))

    def test_refuses_premature_or_reused_epoch(self):
        self.write([self.panel.publisher], self.next)
        with self.assertRaises(AssertionError):
            self.observe(-1)
        self.write(self.panel.directories, dict(self.next, epoch_psk="first"))
        with self.assertRaises(AssertionError):
            self.observe(1)

    def test_refuses_disagreement_missing_signer_or_wrong_utc_slot(self):
        self.write(self.panel.signers, self.next)
        self.write([self.panel.publisher], dict(self.next, epoch_psk="different"))
        with self.assertRaises(AssertionError):
            self.observe(1)
        for override in (dict(quorum_sigs=[]), dict(day=self.panel.day), dict(rev=2)):
            with self.subTest(fields=override):
                self.write(self.panel.directories, dict(self.next, epoch=dict(self.next["epoch"], **override)))
                with self.assertRaises(AssertionError):
                    self.observe(1)

    def test_refuses_stale_authority_pin_and_private_fallback(self):
        self.write(self.panel.directories, self.next)
        self.observe(1)
        folder = next(iter(self.panel.groups["recipient"].daily_directories))
        state = folder / "nonces.json"
        data = json.loads(state.read_bytes())
        valid = data["epoch"]["binding"]["day"]
        data["epoch"]["binding"]["day"] -= 1
        _publish(state, data)
        with self.assertRaises(AssertionError):
            self.panel.check_installed(self.next)
        data["epoch"]["binding"]["day"] = valid
        _publish(state, data)
        self.write([folder], self.next)
        with self.assertRaises(AssertionError):
            self.panel.check_installed(self.next)

    def test_rejects_out_of_window_before_service_setup(self):
        with patch("time.time", return_value=self.observer.boundary - 1501):
            with self.assertRaisesRegex(RuntimeError, "25 minutes"):
                handoff.run_built(None, midnight_quorum=True)
        with self.assertRaisesRegex(RuntimeError, "single renewal"):
            handoff.run_built(None, midnight_quorum=True, midnight=True)

    def test_held_members_wait_for_publication_then_automatically_recover(self):
        # Exercise just the observer's polling order. No fixture login, key
        # provisioning hook or transfer should be requested during the gap.
        observer, panel = self.observer, self.panel
        observer.before, observer.after = {}, {}
        observer.listener = "fixture"
        observer.frozen = []
        observer._inputs = lambda: []
        processes = {}
        for name, group in panel.groups.items():
            group.profile = self.root / name
            group.profile.mkdir()
            (group.profile / "renewal-active.json").touch()
            group.report = lambda: dict(observed_epoch_days=[panel.day])
            group._snapshot = Mock()
            processes[name] = Mock()
            processes[name].poll.return_value = None

        def pins(day):
            for name, group in panel.groups.items():
                for folder in group.daily_directories:
                    _publish(folder / "nonces.json", dict(epoch=dict(member=name, binding=dict(day=day, rev=1))))

        pins(panel.day)
        seconds = -6

        def advance(delay):
            nonlocal seconds
            seconds += delay
            if seconds >= 1 and not (panel.publisher / f"epoch-{panel.day + 1}.json").exists():
                self.write(panel.directories, self.next)
                pins(panel.day + 1)

        def status(role, action="status"):
            self.assertEqual(action, "status")
            held = 0 <= seconds < 1
            report = dict(epoch_day=panel.day + int(seconds >= 1), checked_at=int(observer.boundary + seconds),
                          state="renewal_unavailable" if held else "renewed", last_installed=int(observer.boundary + seconds))
            return dict(capmail=dict(renewal=report), paired_listen=observer.listener,
                        local_export_authorized=False, local_receive_authorized=False)

        def record(role, state, index):
            self.assertEqual(observer.published[index]["epoch"]["day"], state["capmail"]["renewal"]["epoch_day"])
            return dict(active=dict(package=observer.published[index]))

        observer._record = record
        observer.profiles = SimpleNamespace(active=processes, _socket=lambda role: role, _status=status)
        clock = Mock()
        clock.time.side_effect = lambda: observer.boundary + seconds
        clock.monotonic.side_effect = lambda: 100 + seconds
        clock.sleep.side_effect = advance
        with patch.object(midnight, "time", clock), patch("mycelium_daily_quorum.time", clock), \
                patch.object(midnight, "_rpc", side_effect=status), patch.object(midnight, "_preview") as preview, \
                redirect_stderr(StringIO()):
            observer.cross("relay", "recipient", ["season"], 34771, Mock())
        self.assertEqual(preview.call_count, 2)
        self.assertEqual(observer.evidence["post_boundary_manual_logins"], 0)
        self.assertEqual(observer.evidence["observed_failed_passes"], {"relay": 1, "recipient": 1})
        self.assertEqual(observer.evidence["staged_revisions"], [1, 1])


if __name__ == "__main__":
    unittest.main()
