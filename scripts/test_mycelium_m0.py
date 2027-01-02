"""Faults in the observer or the evidence path must hold the synthetic M0 gate."""
from contextlib import nullcontext, redirect_stderr
from email.message import Message
import io
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

import mycelium_baseline as baseline
import verify_mycelium_m0 as gate
from mycelium_baseline import MissingObservation, PrivateField


class RenewalTests(unittest.TestCase):
    def setUp(self):
        private = tempfile.TemporaryDirectory()
        self.addCleanup(private.cleanup)
        self.state = Path(private.name)
        self.member = self.state / "member"
        self.member.mkdir()
        self.current = self.state / "bundle.json"
        self.current.write_text("first")
        (self.state / "next.json").write_text("second")
        self.journal = self.state / "nonces.json"
        self.journal.write_text('{"nonces":{"one":1}}')
        self.ready = self.member / "renewal-v0.ready"
        self.client = Mock()
        self.client.poll.return_value = None

    def test_relay_reservation_alone_never_rotates_the_bundle(self):
        def accepted(_):
            self.assertEqual(self.current.read_text(), "first")
            self.ready.write_bytes(b"1")

        with patch.object(gate.renewal.time, "sleep", side_effect=accepted) as wait:
            gate.renewal.rotate_when_applied(self.state, self.member, self.client)
        wait.assert_called_once()
        self.assertEqual(self.current.read_text(), "second")

    def test_missing_receiver_or_inconsistent_journal_keeps_first_grant(self):
        self.client.poll.return_value = 1
        with self.assertRaises(AssertionError):
            gate.renewal.rotate_when_applied(self.state, self.member, self.client)
        self.client.poll.return_value = None
        self.ready.write_bytes(b"1")
        for records in ({}, {"one": 1, "two": 2}):
            self.journal.write_text(json.dumps({"nonces": records}))
            with self.assertRaises(AssertionError):
                gate.renewal.rotate_when_applied(self.state, self.member, self.client)
        self.assertEqual(self.current.read_text(), "first")

    def test_relay_requires_a_complete_local_address_before_the_deadline(self):
        read, write = os.pipe()
        with os.fdopen(read, "rb") as reader, os.fdopen(write, "wb", buffering=0) as writer:
            writer.write(b"ready 127.0.")
            with self.assertRaises(TimeoutError):
                gate.renewal.relay_address(reader, timeout=.05)
            writer.write(b"ready 127.0.0.1:12345\n")
            self.assertEqual(gate.renewal.relay_address(reader), "127.0.0.1:12345")
            for line in (b"ready 127.0.0.1:65536\n", b"ready 192.0.2.1:12345\n", b"unexpected\n"):
                writer.write(line)
                with self.assertRaises(RuntimeError):
                    gate.renewal.relay_address(reader)
            writer.close()
            with self.assertRaises(RuntimeError):
                gate.renewal.relay_address(reader)


class ObserverTests(unittest.TestCase):
    def setUp(self):
        self.headers = Message()
        self.headers["User-Agent"] = "Monarr/0.1.4"
        self.headers["Host"] = "127.0.0.1:11111"
        self.headers["Accept"] = "*/*"
        self.fields = dict(info_hash=b"h"*20, peer_id=b"-MN0104-aB1234567890", port=b"1234", key=b"ABCDEF01",
                           uploaded=b"0", downloaded=b"0", left=b"0", corrupt=b"0",
                           compact=b"1", no_peer_id=b"1", numwant=b"50")

    def test_trace_requires_exact_events_both_boundaries_and_negative_control(self):
        trace = baseline.AnnounceTrace()
        events = [(b"started", 0), (b"", 1024), (b"stopped", 1024)]
        for event, total in events:
            fields = dict(self.fields, uploaded=str(total).encode())
            if event:
                fields["event"] = event
            if event == b"stopped":
                fields["numwant"] = b"0"
            trace.observe(self.headers, fields)
        self.assertEqual(trace.finish(events), 3)
        self.assertNotIn("ABCDEF01", repr(vars(trace)))
        for incomplete in [[], events[1:], events[:2], events[::2], events + events[-1:]]:
            with self.subTest(incomplete=incomplete), self.assertRaises(MissingObservation):
                trace.finish(incomplete)
        trace.detected = False
        with self.assertRaises(MissingObservation):
            trace.finish(events)

    def test_tracker_requires_monarr_peer_identity_and_event_specific_counters(self):
        baseline.check_announce(self.headers, self.fields)
        for change in (dict(peer_id=b"private-canary".ljust(20, b"x")),
                       dict(peer_id=b"-MN0105-aB1234567890"), dict(peer_id=b"-MN0104-aB123456789/"),
                       dict(key=b"abcdef01"), dict(port=b"99999"), dict(numwant=b"0"),
                       dict(event=b"started", numwant=b"0"), dict(event=b"stopped", numwant=b"50")):
            with self.subTest(change=change), self.assertRaises(PrivateField):
                baseline.check_announce(self.headers, dict(self.fields, **change))
        self.headers.replace_header("User-Agent", "Monarr/1.2.34")
        baseline.check_announce(self.headers, dict(self.fields, peer_id=b"-MN1234-aB1234567890"))

    def test_tracker_routes_cannot_share_an_identity_or_endpoint(self):
        first = Mock(origin="first", peer_id=b"a"*20, port=1234)
        second = dict(origin="second", peer_id=b"b"*20, port=1235)
        baseline.check_distinct_routes(first, Mock(**second))
        for field in second:
            reused = dict(second, **{field: getattr(first, field)})
            with self.subTest(field=field), self.assertRaises(MissingObservation):
                baseline.check_distinct_routes(first, Mock(**reused))

    def test_private_fields_and_free_text_are_never_returned_in_errors(self):
        for field in ("local_profile", "passkey", "uploaded", "key", "port", "event"):
            with self.subTest(field=field), self.assertRaises(PrivateField) as error:
                baseline.check_announce(self.headers, dict(self.fields, **{field: b"private-canary"}))
            self.assertNotIn("private-canary", str(error.exception))
        self.headers["Authorization"] = "private-canary"
        with self.assertRaises(PrivateField) as error:
            baseline.check_announce(self.headers, self.fields)
        self.assertNotIn("private-canary", str(error.exception))

    def test_missing_field_or_repeated_header_cannot_count_as_privacy_detection(self):
        incomplete = self.fields.copy()
        del incomplete["uploaded"]
        with self.assertRaises(MissingObservation):
            baseline.check_announce(self.headers, incomplete)
        self.headers.defects.append(ValueError())
        with self.assertRaises(MissingObservation):
            baseline.check_announce(self.headers, self.fields)
        self.headers.defects.clear()
        self.headers["host"] = "127.0.0.1:11111"
        with self.assertRaises(MissingObservation):
            baseline.check_announce(self.headers, self.fields)

    def test_real_copy_between_scans_and_blind_watch(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work).resolve()
            self.assertEqual(baseline.transient_copy(root), 1)
            self.assertEqual([p.name for p in root.iterdir()], ["original"])
        for value in (False, None, True):
            with self.subTest(value=value), tempfile.TemporaryDirectory() as work, \
                    patch.object(baseline, "changes", return_value=nullcontext(lambda: value)), \
                    self.assertRaises(MissingObservation):
                baseline.transient_copy(Path(work).resolve())

    def test_interrupt_needs_a_specific_failure_and_new_bytes_on_the_other_reader(self):
        first, other = Mock(), Mock(uploaded=0)
        with self.assertRaises(MissingObservation):
            baseline.observe_interruption(first, other)  # first kept reading
        first.read.side_effect = TimeoutError
        with self.assertRaises(TimeoutError):
            baseline.observe_interruption(first, other)
        first.read.side_effect = BrokenPipeError
        with self.assertRaises(MissingObservation):
            baseline.observe_interruption(first, other)  # other did not advance
        other.read.side_effect = lambda _: setattr(other, "uploaded", baseline.BLOCK)
        self.assertTrue(baseline.observe_interruption(first, other))
        first.sock.shutdown.assert_not_called()

    def test_no_peer_bytes_cannot_be_a_throughput_sample(self):
        with self.assertRaises(MissingObservation):
            baseline.measure(Mock(uploaded=0))

    def test_unknown_permission_or_alias_blocks_inventory(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work).resolve()
            path = root / "payload"
            path.touch(mode=0o600)
            link = root / "alias"
            link.symlink_to(path)
            self.assertEqual(baseline.private_layout(root, [root], [], [path])["devices"], 1)
            path.chmod(0o644)
            for unsafe in [path, link]:
                with self.assertRaises(MissingObservation):
                    baseline.private_layout(root, [root], [], [unsafe])


class GateTests(unittest.TestCase):
    def test_missing_control_reader_or_window_holds_an_otherwise_complete_report(self):
        controls = dict(transient_duplicates=1, interrupted_reader=True, rejected_private_fields=2)
        window = dict(reads=baseline.ROUNDS * baseline.PIECES, verified_bytes=baseline.ROUNDS * baseline.SIZE,
                      bytes_per_second=100, elapsed_ns=100, median_ns=3, max_ns=10)
        peer = dict(seed_to_first_piece_ns=1, continuous_reads=4, before=window, during_service=window,
                    tracker=dict(periodic=1, announces=3, stopped_acknowledged=True, wire_bytes=400000))
        peers = dict(a=peer, b=peer)
        layout = dict(devices=1, private_directories=7, private_sockets=4, private_files=9, block_bytes=4096,
                      available_bytes=1024, privileged=False, payload_owner_can_write=True)
        inventory = dict(profiles=1, active_jobs=2, pending_jobs=0, broker_objects=1, broker_bindings=2,
                         broker_writers=0, broker_allows_writes=False, embedded_swarm=False,
                         external_clients_configured=0, host_writer_exclusion_verified=False, layout=layout)
        workload = dict(payload_bytes=baseline.SIZE, block_bytes=baseline.BLOCK, full_reads_per_window=baseline.ROUNDS,
                        concurrent_seeds=2, cache="warm", new_payload_budget_bytes=0, spending_budget_mbp=0)
        result = dict(controls=controls, peers=peers, physical_files=1, inventory=inventory, workload=workload)
        with patch.object(gate, "run_case", return_value=result) as run:
            self.assertEqual(gate.observer_case(None), result)
            run.return_value = dict(result, inventory=dict(inventory, layout=dict(layout, path="private-canary")),
                                    peers=dict(peers, a=dict(peer, before=dict(window, id="private-canary"))))
            self.assertEqual(gate.observer_case(None), result)
            for bad in [dict(controls=dict(controls, transient_duplicates=False)),
                        dict(controls=dict(controls, interrupted_reader=None)),
                        dict(controls=dict(controls, rejected_private_fields=1)),
                        dict(inventory=dict(inventory, broker_writers=False)),
                        dict(inventory=dict(inventory, layout=dict(layout, privileged="private-canary"))),
                        dict(workload=dict(workload, cache="private-canary")),
                        dict(peers={"a": peer}),
                        dict(peers=dict(peers, a=dict(peer, continuous_reads=0))),
                        dict(peers=dict(peers, b=dict(peer, before=dict(window, max_ns=True)))),
                        dict(peers=dict(peers, b=dict(peer, during_service=dict(window, reads=0))))]:
                run.return_value = dict(result, **bad)
                with self.subTest(bad=bad), self.assertRaises(MissingObservation):
                    gate.observer_case(None)

    def test_rust_tests_cannot_inherit_crash_child_directory(self):
        key = "MONARR_SWARM_SIGKILL_CHILD_DIR"
        with patch.dict(os.environ, {key: "/private-canary", "CARGO_TARGET_DIR": "fixture"}), \
                patch.object(gate.subprocess, "run", side_effect=RuntimeError) as run:
            with self.assertRaises(RuntimeError):
                gate.rust("monarr-swarm", ["--lib"], gate.MIGRATIONS)
            env = run.call_args.kwargs["env"]
            self.assertNotIn(key, env)
            self.assertEqual(env["CARGO_TARGET_DIR"], "fixture")
            self.assertEqual(os.environ[key], "/private-canary")

    def test_smoke_uses_reported_artifacts_and_rejects_mixed_or_partial_builds(self):
        with tempfile.TemporaryDirectory() as work, patch.dict(os.environ, {"CARGO_TARGET_DIR": work}), \
                patch.object(gate.subprocess, "run") as run:
            root = Path(work).resolve() / "native-target" / "debug"
            (root / "deps").mkdir(parents=True, mode=0o700)
            root.chmod(0o700)
            rows = []
            for name in sorted(set(gate.services.PROGRAMS) - {"mycelium-renewald"}):
                program = root / name
                program.write_bytes(b"fixture")
                program.chmod(0o700)
                rows.append(dict(reason="compiler-artifact", target=dict(name=name),
                                 executable=str(program), profile=dict(test=False)))

            def build(artifacts):
                output = "\n".join(map(json.dumps, artifacts))
                run.return_value = subprocess.CompletedProcess([], 0, stdout=output)
                return gate.prepare("smoke")

            selected, files = build(rows)
            self.assertEqual(selected, root)
            self.assertEqual(files["myceliumd"], root / "myceliumd")
            for bad in (rows[:-1], rows + rows[:1]):
                with self.assertRaises(MissingObservation):
                    build(bad)
            first = Path(rows[0]["executable"])
            rows[0]["executable"] = str(first.rename(Path(work) / first.name))
            with self.assertRaises(MissingObservation):
                build(rows)

    def test_empty_ignored_duplicate_or_partial_rust_selection_fails(self):
        rows = "test a ... ok\ntest b ... ok\ntest result: ok. 2 passed; 0 failed; 0 ignored; 4 filtered out\n"
        self.assertEqual(gate.rust_result(rows, ("a", "b")), 2)
        for bad in ["", rows * 2, rows.replace("0 ignored", "1 ignored"), rows.replace("b ...", "a ..."),
                    rows.replace("b ...", "c ..."), "test result: ok. 0 passed; 0 failed; 0 ignored;"]:
            with self.subTest(bad=bad), self.assertRaises(MissingObservation):
                gate.rust_result(bad, ("a", "b"))

    def test_missing_or_unmeasured_original_reader_is_a_failure(self):
        for bad in ({}, {"a": 1}, {"a": 1, "b": False}, {"a": True, "b": 1}, {"a": 0, "b": 1}):
            with self.subTest(bad=bad), self.assertRaises(MissingObservation):
                gate.original_reads({"original_peer_reads": bad}, "ab")

    def test_skipped_scenario_is_never_green(self):
        def partial(root, files, record):
            record("storage_startup", lambda: dict(physical_files=1))

        with patch.object(gate, "revision", return_value={"commit": "f"*40, "dirty": False}), \
                patch.object(gate, "prepare", return_value=(Path("/tmp"), {"bin": Path(sys.executable).resolve()})), \
                patch.object(gate, "extended", side_effect=partial), redirect_stderr(io.StringIO()):
            result = gate.verify("extended")
        self.assertFalse(result["ok"])
        self.assertEqual(result["failed_stage"], "completion")
        self.assertEqual(result["cases"]["storage_startup"]["status"], "passed")
        self.assertEqual(result["cases"]["governance"]["status"], "skipped")
        self.assertFalse(result["production_qualified"])

    def test_abort_does_not_disclose_a_reply_or_claim_later_work(self):
        def aborted(*args):
            raise RuntimeError("private-canary")

        output = io.StringIO()
        with patch.object(gate, "revision", return_value={}), patch.object(gate, "rust", side_effect=aborted), \
                redirect_stderr(output):
            result = gate.verify("smoke")
        self.assertFalse(result["ok"])
        self.assertNotIn("private-canary", json.dumps(result) + output.getvalue())
        self.assertEqual(result["cases"]["migration"]["status"], "failed")
        self.assertEqual(result["cases"]["season"]["status"], "skipped")

    def test_changed_binary_holds_the_gate(self):
        with tempfile.TemporaryDirectory() as work:
            program = Path(work) / "bin"
            program.write_bytes(b"before")
            program.chmod(0o700)

            def change():
                program.write_bytes(b"after")
                return dict(physical_files=1)

            with patch.object(gate, "revision", return_value={}), \
                    patch.object(gate, "prepare", return_value=(Path(work), {"bin": program})), \
                    patch.object(gate, "extended", side_effect=lambda root, files, record:
                                 record("storage_startup", change)), redirect_stderr(io.StringIO()):
                result = gate.verify("extended")
        self.assertFalse(result["ok"])
        self.assertEqual(result["failed_stage"], "storage_startup")
        self.assertEqual(result["failure_reason"], "executables_changed")

    def test_report_is_private_and_never_replaces_an_old_result(self):
        with tempfile.TemporaryDirectory() as work:
            path = Path(work) / "result"
            gate.write_report(path, {"ok": False})
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
            with self.assertRaises(FileExistsError):
                gate.write_report(path, {"ok": True})
            self.assertEqual(json.loads(path.read_text()), {"ok": False})

    def test_subprocess_diagnostics_stay_out_of_json(self):
        trial = """
import subprocess, sys
import verify_mycelium_m0 as gate
with gate.diagnostics():
    print("python log")
    subprocess.run([sys.executable, "-c", "print('child log')"], check=True)
gate.write_report(None, {"ok": True})
"""
        result = subprocess.run([sys.executable, "-B", "-c", trial], cwd=Path(gate.__file__).parent,
                                capture_output=True, check=True, timeout=15)
        self.assertEqual(json.loads(result.stdout), {"ok": True})
        self.assertIn(b"python log", result.stderr)
        self.assertIn(b"child log", result.stderr)

    def test_combined_summaries_exclude_private_data_and_require_real_counts(self):
        wallet = dict(original_inode_preserved=True, distinct_witnesses=2, samples_per_check=8,
                      observer_payload_files=0, replay_added_mbp=0, profile_id="private-canary")
        for name in ("received", "rewards", "same_lease"):
            self.assertNotIn("private-canary", json.dumps(gate.combined_summary(name, wallet)))
            for value in (False, None, "private-canary", -1, 0, 7):
                with self.assertRaises(MissingObservation):
                    gate.combined_summary(name, dict(wallet, samples_per_check=value))
            with self.assertRaises(MissingObservation):
                gate.combined_summary(name, dict(wallet, observer_payload_files=1))

    def test_handoff_requires_verified_transfer_and_no_replay(self):
        result = dict(upstream_offline=True, original_route_preserved=True, writers_after_recovery=0,
                      film_bytes=10, season_bytes=50, resumed_bytes=20, film_replay_bytes=0,
                      season_replay_bytes=0, physical_files_per_pool=4)
        for name in ("direct", "integrated"):
            self.assertEqual(gate.combined_summary(name, result)["film_bytes"], 10)
            for bad in (dict(film_bytes=0), dict(season_bytes=0), dict(resumed_bytes=0),
                        dict(film_replay_bytes=1), dict(season_replay_bytes=1), dict(physical_files_per_pool=5)):
                with self.subTest(bad=bad), self.assertRaises(MissingObservation):
                    gate.combined_summary(name, dict(result, **bad))

    def test_optimized_python_cannot_skip_assertions(self):
        result = subprocess.run([sys.executable, "-B", "-O", gate.__file__], capture_output=True,
                                env={"PATH": os.defpath}, timeout=15)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"Run without -O", result.stderr)
        self.assertEqual(result.stdout, b"")


if __name__ == "__main__":
    unittest.main()
