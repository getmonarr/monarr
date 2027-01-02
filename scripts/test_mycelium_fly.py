"""Offline checks for the synthetic Fly rehearsal. No remote calls or credentials."""
from contextlib import redirect_stdout
import io
import ipaddress
import json
from pathlib import Path
import subprocess
import tempfile
import threading
import unittest
from unittest.mock import Mock, patch

from verify_mycelium_fly import (
    check_entries,
    check_grant_denials,
    check_grant_previews,
    membership_roundtrip,
    tracker_evidence,
    tracker_transcript,
)


class RenewalTests(unittest.TestCase):
    def test_only_the_member_can_signal_the_first_revision_is_installed(self):
        authority = Mock(app="authority", area="issuer")
        member = Mock(app="receiver", area="member", user="fixture", temp="staging")
        started, applied, rotated = (threading.Event() for _ in range(3))

        def transfer(*args):
            if args[3] == "get":
                setup = dict(token="fixture", tls_root_der="fixture",
                             old=dict(lease="expired", membership={}, swarm_id="fixture"))
                Path(args[-1]).write_text(json.dumps(setup))

        def issuer(command, *_):
            if command == "renewal-authority":
                return "[::1]:23456"
            if command == "renewal-rotate":
                self.assertTrue(applied.is_set())
                rotated.set()
                return ""
            self.assertEqual(command, "renewal-close")
            return "2"

        def receiver(command, *_):
            if command == "renewal-member-key":
                return "x"*43
            if command == "renewal-applied":
                self.assertTrue(started.wait(5))
                self.assertFalse(rotated.is_set())
                applied.set()
                return ""
            self.assertEqual(command, "renewal-client")
            started.set()
            self.assertTrue(rotated.wait(5))
            return json.dumps(dict(synthetic=True, transport_ready=True, denied_wrong_token=True,
                                   mailbox_used=False, repeated_request=False, state_before="EXPIRED",
                                   state_after="ACTIVE", lease_ttl_secs=120, psk_ttl_secs=120,
                                   listener_preserved=True, renewed_before_expiry=True, epoch_revision=1))

        member.run.side_effect = receiver
        authority.run.side_effect = issuer
        with patch("verify_mycelium_fly.execute", side_effect=transfer), redirect_stdout(io.StringIO()):
            result = membership_roundtrip(authority, member, ipaddress.ip_address("::1"))
        self.assertEqual(result["relay_requests_accepted"], 2)


def transcript():
    rows = []
    for job, session in (("A", 1), ("B", 1), ("B", 2)):
        def announce(event, uploaded, elapsed):
            rows.append(dict(job=job, session=session, event=event, left=0, downloaded=0,
                             uploaded=uploaded, elapsed_ms=elapsed, interval_secs=60))

        announce("started", 0, 0)
        phases = ["verified", "broker_down", "broker_recovered"] if session == 1 else ["verified"]
        for index, name in enumerate(phases):
            rows.append(dict(job=job, session=session, event=name, piece=index,
                             bytes=16384, sha256=str(index) * 64))
        announce("periodic", len(phases) * 16384, 60000)
        if job == "A" or session == 2:
            announce("stopped", len(phases) * 16384, 150)
    return rows


def receipts():
    rows = [dict(ok=True, job=job, index=0, bytes=16384, sha256="0" * 64)
            for job in ("A", "B") for _ in range(2)]
    status = dict(storage_pool_id="pool", resume_seeding=True, resume_failures={})
    return rows + [
        dict(ok=True, stopped=True, job="A", uploaded=49152, tracker_acknowledged=True),
        dict(status, resume_jobs=["B"], network_announces=True,
             sessions=[dict(job="B", announces=2, uploaded=16384,
                            serving=True, resume_on_restart=True)]),
        dict(ok=True, stopped=True, job="B", uploaded=16384, tracker_acknowledged=True,
             resume_revoked=True),
        dict(status, resume_jobs=[], network_announces=False, sessions=[]),
    ]


class TrackerTests(unittest.TestCase):
    def test_regular_announces_and_restart_from_zero(self):
        proofs, updates = tracker_evidence(receipts() + transcript(), "pool")
        self.assertEqual(proofs["A"], proofs["B"])
        self.assertEqual([r["uploaded"] for r in updates["A"]], [49152])
        self.assertEqual([r["uploaded"] for r in updates["B"]], [49152, 16384])
        self.assertEqual([r["session"] for r in updates["B"]], [1, 2])

    def test_missing_early_rejected_or_extra_frames_fail(self):
        rows = transcript()
        for candidate in (rows[:4]+rows[5:], rows[:-1], rows+[rows[-1]],
                          rows+[{"job": "A", "event": "rejected"}]):
            with self.assertRaises(AssertionError):
                tracker_transcript(candidate)
        for field, invalid in (("elapsed_ms", 59999), ("interval_secs", 1), ("left", 1),
                               ("downloaded", 1), ("session", 2), ("uploaded", 16384),
                               ("left", False)):
            rows = transcript()
            rows[4][field] = invalid
            with self.subTest(field=field), self.assertRaises(AssertionError):
                tracker_transcript(rows)

    def test_wrong_piece_or_counters_fail(self):
        for pos, key, bad in ((0, "uploaded", 1), (1, "piece", 1), (2, "sha256", "e"*64),
                              (3, "bytes", 1), (5, "uploaded", 0), (-4, "uploaded", 49152),
                              (-3, "sha256", "d"*64), (-2, "uploaded", 65536),
                              (-1, "uploaded", 49152)):
            rows = transcript()
            rows[pos][key] = bad
            with self.subTest(position=pos, field=key), self.assertRaises(AssertionError):
                tracker_transcript(rows)

    def test_daemon_receipts_cannot_replace_tracker_proof(self):
        with self.assertRaises(AssertionError):
            tracker_evidence(receipts(), "pool")
        for index, field, value in ((0, "sha256", "e"*64), (1, "index", 1), (2, "bytes", 0),
                                    (4, "uploaded", 0), (4, "stopped", False),
                                    (5, "network_announces", False),
                                    (5, "storage_pool_id", "other"), (5, "sessions", []),
                                    (6, "tracker_acknowledged", False), (6, "resume_revoked", False),
                                    (7, "network_announces", True)):
            rows = receipts()
            rows[index][field] = value
            with self.subTest(index=index), self.assertRaises(AssertionError):
                tracker_evidence(rows+transcript(), "pool")

    def test_unexpected_payload_cannot_hide_beside_two_valid_links(self):
        lines = ["n\tpool\tmycelium-abc.bin", "n\tpool/library\tlab.mkv",
                 "1:2:1048576", "1:2:1048576"]
        check_entries(lines, "1:2", None, "abc")
        for entry in ("1:3:1048576", "1:3:1", "1:2:1048576",
                      "n\tpool\ttemp.bin", "d\tpool\ttemp.bin"):
            with self.subTest(entry=entry), self.assertRaises(AssertionError):
                check_entries(lines + [entry], "1:2", None, "abc")

    def test_both_routes_work_before_they_are_explicitly_revoked(self):
        offers = ["a"*32, "b"*32]
        digest = "c"*64
        previews = [dict(ok=True, preview=True, received_bytes=0, remaining_bytes=0,
                         files=[dict(id=i, sha256=digest, state="bound")]) for i in offers]
        check_grant_previews(previews, offers, digest)
        with self.assertRaises(AssertionError):
            check_grant_previews(previews[::-1], offers, digest)
        denied = dict(ok=False, error="peer_refused")
        check_grant_denials([denied, denied])
        for invalid in ([], [denied], [denied, dict(ok=False, error="paired_peer_unavailable")],
                        [dict(ok=False, error="storage_unavailable"), denied]):
            with self.assertRaises(AssertionError):
                check_grant_denials(invalid)


class LabReadinessTests(unittest.TestCase):
    def run_helpers(self, body):
        # Extract only the shell wait functions. Do not enter the host's
        # command dispatcher or start any daemon.
        source = Path(__file__).with_name("mycelium_lab_node.sh").read_text()
        helpers = source[source.index("wait_peers() {"):source.index("broker() {")]
        with tempfile.TemporaryDirectory() as directory:
            result = subprocess.run(["/bin/sh", "-eu", "-c", helpers + body],
                                    cwd=directory, text=True, capture_output=True, timeout=5)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.splitlines()

    def test_status_waits_for_both_replies_and_emits_only_ready_snapshots(self):
        lines = self.run_helpers(r"""
          : >ticks
          sleep() { echo tick >>ticks; }
          jobs() {
            case "$(wc -l <ticks | tr -d ' ')" in
              0) echo '{"sessions":[{"announces":2},{"announces":1}]}' ;;
              1) echo '{"sessions":[{"announces":2},{"announces":2}]}' ;;
              2) echo '{"sessions":[{"announces":20}]}' ;;
              3) echo '{"sessions":[{"announces":2,"job":"B"}]}' ;;
              *) return 1 ;;
            esac
          }
          wait_announces 2
          wait_announces 1
        """)
        self.assertEqual([json.loads(line)["sessions"] for line in lines], [
            [{"announces": 2}, {"announces": 2}], [{"announces": 2, "job": "B"}]])

    def test_rejected_and_duplicate_tracker_events_fail_even_if_target_was_met(self):
        self.run_helpers(r"""
          echo "$$" >tracker.pid
          echo '{"event":"periodic"}' >tracker.log
          wait_peers periodic 1
          if wait_peers periodic 0; then exit 1; fi
          echo '{"event":"rejected"}' >>tracker.log
          if wait_peers periodic 1; then exit 1; fi
        """)

    def test_watcher_drains_only_its_own_markers(self):
        lines = self.run_helpers(r"""
          mkdir -p metadata/writes
          echo "$$" >writes.pid
          printf 'w\tmetadata/writes\tready\n' >writes.log
          sleep() {
            test -s metadata/writes/end
            printf 'c\tpool/library/lab.mkv\nw\tpool\tend\nw\tmetadata/writes\tend\n' >>writes.log
          }
          watch_marker writes end
          watch_events writes
        """)
        self.assertEqual(lines, ["c\tpool/library/lab.mkv", "w\tpool\tend"])


if __name__ == "__main__":
    unittest.main()
