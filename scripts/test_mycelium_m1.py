"""The M1 summary must remain private on success and on partial failures."""
from contextlib import closing, redirect_stderr
import io
import json
from pathlib import Path
import sqlite3
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import verify_mycelium_m1 as gate
from mycelium_m1_follows import check_stopped_state


class PrivateBuildTests(unittest.TestCase):
    def test_only_both_private_discovery_assertions_count(self):
        guard = "!monarr_bt::PUBLIC_DISCOVERY_COMPILED"
        span = dict(is_primary=True, file_name="crates/monarr-swarm/src/peer_transport.rs",
                    text=[dict(text=f"const _: () = assert!({guard});")])
        message = dict(level="error", code=dict(code="E0080"),
                       message="assertion failed: " + guard, spans=[span])
        backend = dict(message, spans=[dict(span, file_name="crates/monarr-swarm/src/backend.rs")])

        def accepted(*messages, code=101, target="monarr_swarm", done=False):
            records = [dict(reason="compiler-message", message=m, target=dict(name=target)) for m in messages]
            records.append(dict(reason="build-finished", success=done))
            data = "\n".join(json.dumps(r, separators=(",", ":")) for r in records)
            return gate.public_discovery_blocked(SimpleNamespace(returncode=code, stdout=data))

        self.assertTrue(accepted(message, backend))
        self.assertTrue(accepted(backend, message))
        self.assertFalse(accepted())
        self.assertFalse(accepted(message))
        self.assertFalse(accepted(backend))
        self.assertFalse(accepted(message, backend, code=0))
        self.assertFalse(accepted(message, backend, done=True))
        self.assertFalse(accepted(message, message))
        self.assertFalse(accepted(message, backend, message))
        self.assertFalse(accepted(message, backend, target="another_package"))
        self.assertFalse(accepted(backend, dict(message, code=None)))
        self.assertFalse(accepted(backend, dict(message, message="unrelated assertion failed")))
        self.assertFalse(accepted(backend, dict(message, spans=[dict(span, file_name="other.rs")])))
        self.assertFalse(accepted(backend, dict(message, spans=[dict(span, is_primary=False)])))


class StoppedProfileTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory(prefix="closed fixture #")
        self.addCleanup(work.cleanup)
        base = Path(work.name).resolve()
        self.lab = SimpleNamespace(base=base, data=base / "household")
        self.profile = base / "owner"
        self.install = base / "client"
        self.operator = base / "operator"
        for directory in (self.lab.data, self.profile, self.install, self.operator):
            directory.mkdir()
        (self.install / "client.pk8").write_bytes(b"private-client-key")
        (self.operator / "operator.pk8").write_bytes(b"private-operator-key")
        grant = dict(id="grant-id", client="client-key-id", profile="owner-key-id",
                     follow_operator="operator-key-id", actor="operator-id")
        (self.install / "grant.json").write_text(json.dumps(dict(body=grant)))
        (self.lab.data / "monarr.db").write_bytes(b"synthetic household")
        (base / "mon.log").write_text("startup")
        self.journal = self.profile / "bindings.db"

    def audit(self):
        check_stopped_state(self.lab, self.profile, [self.install], [self.operator])

    def test_missing_database_cannot_be_created_by_audit(self):
        with self.assertRaises(sqlite3.OperationalError):
            self.audit()
        self.assertFalse(self.journal.exists())

    def create_closed_journal(self):
        with closing(sqlite3.connect(self.journal)) as db, db:
            db.executescript("""
                PRAGMA journal_mode=WAL;
                PRAGMA user_version=2;
                CREATE TABLE entries (id INTEGER);
                CREATE TABLE follow_operations (sequence INTEGER, record TEXT);
            """)
            for n, product in enumerate(("mycelium", "monarr"), 1):
                event = dict(sequence=n, id=f"event-{n}",
                             change=dict(target=dict(id="release-id", revision="private-revision")))
                record = dict(subject=f"subject-{n}", product=product, actor="local-actor",
                              grant_digest=f"digest-{n}", confirmation=f"confirmation-{n}",
                              authorization_digest=f"assertion-{n}",
                              operation=dict(event=event, request_id=f"request-{n}", digest=f"plan-{n}"))
                db.execute("INSERT INTO follow_operations VALUES (?,?)", (n, json.dumps(dict(body=record))))

    def test_missing_log_or_ambiguous_keys_cannot_pass(self):
        self.create_closed_journal()
        log = self.lab.base / "mon.log"
        log.unlink()
        with self.assertRaises(AssertionError):
            self.audit()
        log.touch()
        key = self.operator / "operator.pk8"
        key.write_bytes((self.install / "client.pk8").read_bytes())
        with self.assertRaises(AssertionError):
            self.audit()
        key.write_bytes(b"private-operator-key")
        key.rename(self.install / key.name)
        with self.assertRaises(AssertionError):
            self.audit()

    def test_closed_wal_and_deliberate_private_values(self):
        self.create_closed_journal()
        self.audit()
        for file, marker in [
            (self.lab.base / "mon.log", b"operator-key-id"),
            (self.lab.base / "mon.0.log", b"private-revision"),
            (self.lab.data / "monarr.db", b"request-1"),
            (self.lab.data / "monarr.db", b"plan-2"),
            (self.lab.data / "monarr.db", b"confirmation-2"),
            (self.lab.data / "monarr.db", b"assertion-2"),
            (self.lab.data / "monarr.db", b"event-1"),
            (self.lab.data / "aux.db", b"release-id"),
            (self.lab.data / "other.log", b"private-operator-key"),
            (self.profile / "owner.log", b"private-client-key"),
            (self.lab.base / "owner.0.log", b"private-operator-key"),
        ]:
            with self.subTest(file=file.name):
                file.write_bytes(b"before " + marker + b" after")
                with self.assertRaises(AssertionError):
                    self.audit()
                file.write_bytes(b"cleared")
                self.audit()


class ContractReportTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory(prefix="private-canary-")
        self.addCleanup(work.cleanup)
        self.base = Path(work.name)
        for name in gate.PROGRAMS:
            path = self.base / ("examples" if name.endswith("fixture") else "") / name
            path.parent.mkdir(exist_ok=True)
            path.write_bytes(name.encode())
            path.chmod(0o700)
        self.readers = dict(active=3, first_page=2, second_page=1, title="private-canary")
        self.follows = dict(retries=3, events=2, last_sequence=2, remaining=0, grant="private-canary")

    def run_prebuilt(self, result, sources=None, previous=None, web=False, embedded=False):
        log = io.StringIO()
        with patch.object(gate, "run_case", side_effect=result), redirect_stderr(log), \
                patch.object(gate, "source", side_effect=sources or [{}, {}]):
            report = gate.compare(self.base, previous, web, embedded)
        self.assertNotIn("private-canary", json.dumps(report) + log.getvalue())
        self.assertFalse(report["production_qualified"])
        self.assertTrue(report["prebuilt"])
        self.assertNotIn("rust", report)
        self.assertNotIn("private_transport", report)
        return report

    def test_only_passed_observations_and_fresh_file_are_eligible(self):
        report = self.run_prebuilt([self.readers, self.follows])
        self.assertTrue(report["ok"])
        self.assertEqual(set(report["executable_sha256"]), gate.PROGRAMS)
        self.assertEqual(set(report["cases"]), {"readers", "follows"})
        self.assertEqual(report["cases"]["follows"]["observed"]["events"], 2)
        destination = self.base / "summary.json"
        gate.write_report(destination, report)
        self.assertEqual(destination.stat().st_mode & 0o077, 0)
        with self.assertRaises(FileExistsError):
            gate.write_report(destination, {"ok": False})
        self.assertEqual(json.loads(destination.read_text()), report)

    def test_incomplete_or_malformed_evidence_cannot_pass(self):
        for first in (None, {}, RuntimeError("private-canary"), dict(self.readers, second_page=True)):
            report = self.run_prebuilt([first])
            self.assertFalse(report["ok"])
            self.assertEqual(report["cases"]["readers"]["status"], "failed")
            self.assertEqual(report["cases"]["follows"]["status"], "skipped")
        report = self.run_prebuilt([self.readers, dict(self.follows, events=3)])
        self.assertFalse(report["ok"])
        self.assertEqual(report["failed_stage"], "follows")

    def test_web_requires_both_pages_and_independent_revocation(self):
        observed = dict(active=3, first_page=1, second_page=2, remaining_grants=1, cookie="private-canary")
        for remaining in (1, 0, 2, True):
            result = self.run_prebuilt(
                [self.readers, self.follows, dict(observed, remaining_grants=remaining)], web=True)
            self.assertEqual(result["ok"], type(remaining) is int and remaining == 1)
            self.assertEqual(result["cases"]["web"]["status"], "passed" if result["ok"] else "failed")

    def test_embedded_requires_both_owner_modes_and_all_consent_checks(self):
        web = dict(active=3, first_page=1, second_page=2, remaining_grants=1)
        expected = dict(cli_reads=8, web_reads=7, rejected_approvals=4)
        for edits in ({}, {"rejected_approvals": 3}, {"web_reads": 6}, {"cli_reads": True}):
            observed = dict(expected, **edits, token="private-canary")
            report = self.run_prebuilt([self.readers, self.follows, web, observed], embedded=True)
            self.assertEqual(report["ok"], not edits)
            self.assertEqual(report["cases"]["web"]["status"], "passed")
            if edits:
                self.assertEqual(report["failed_stage"], "embedded")
            else:
                self.assertEqual(report["cases"]["embedded"]["observed"], expected)

    def test_changed_files_source_or_aliased_versions_invalidate_the_run(self):
        def replace(_binaries, _check):
            (self.base / "myceliumd").write_bytes(b"changed")
            return self.readers

        self.assertEqual(self.run_prebuilt(replace)["failed_stage"], "readers")
        drift = self.run_prebuilt([self.readers, self.follows], [{}, {"changed": True}])
        self.assertEqual(drift["failed_stage"], "completion")
        self.assertEqual(self.run_prebuilt([], previous=self.base)["failed_stage"], "build")


if __name__ == "__main__":
    unittest.main()
