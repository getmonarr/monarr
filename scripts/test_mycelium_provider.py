"""Only a probe that reached a complete mailbox decision may count as a login."""
import unittest
from unittest.mock import Mock, patch

from mycelium_handoff_provider import Providers
from mycelium_wallet_service import _counts


def record(**changes):
    counts = dict(discovered=4, successful=3, implicit=[0, 2, 0], explicit=[0, 1, 0],
                  revoked=1, denied=2, wrong_selector=1, domain_denied=0, unexpected=0)
    counts.update(changes)
    return counts


class Counters(unittest.TestCase):
    def setUp(self):
        self.provider = Providers()

    def test_wait_for_both_folder_checks(self):
        self.provider._command = Mock(side_effect=[
            record(discovered=5),
            record(discovered=5, successful=4, implicit=[0, 3, 0]),
            record(discovered=5, successful=5, implicit=[0, 3, 0], explicit=[0, 2, 0]),
        ])
        self.assertEqual(self.provider.snapshot(1), dict(mail_logins=2, mail_denials=1))

    def test_wallet_refusal_is_distinct_from_a_completed_login(self):
        self.provider._command = Mock(return_value=record(
            discovered=2, implicit=[1, 0, 0], explicit=[1, 0, 0], successful=2,
            wrong_selector=0, denied=1))
        self.assertEqual(_counts(self.provider), (1, 1))

    def test_never_retry_bad_evidence(self):
        for bad in [record(discovered=3), record(discovered=6),
                    record(discovered=5, explicit=[1, 0, 0]), record(wrong_selector=2),
                    record(unexpected=1), record(denied=3), record(domain_denied=1),
                    record(successful=4, implicit=[0, 3, 0])]:
            with self.subTest(bad=bad):
                self.provider._command = Mock(side_effect=[bad, record()])
                with self.assertRaises(AssertionError):
                    self.provider.snapshot(1)
                self.provider._command.assert_called_once_with(1)

    def test_incomplete_probe_cannot_count_as_success(self):
        self.provider._command = Mock(return_value=record(discovered=5))
        with patch("mycelium_handoff_provider.time.monotonic", side_effect=[0, 3]):
            with self.assertRaises(TimeoutError):
                self.provider.snapshot(1)


if __name__ == "__main__":
    unittest.main()
