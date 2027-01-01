"""Exercise the local artifact selector with inert scripts and disposable paths."""
from contextlib import redirect_stdout, redirect_stderr
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import verify_mycelium_services as services
import verify_mycelium_rewards as rewards


class Prebuilt(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name).resolve()
        self.bin = self.root / "x86_64-unknown-linux-musl" / "debug"
        self.bin.mkdir(parents=True, mode=0o700)
        self.deps = self.bin / "deps"
        self.deps.mkdir(mode=0o700)
        self.suite = self.deps / "myceliumd-0123456789abcdef"
        for name in services.PROGRAMS:
            self.program(self.bin / name, 'test "$*" = "--help"\n')
        rows = [f"echo '{case}: test'" for case in services.REQUIRED_CASES]
        self.program(self.suite, 'test "$*" = "--list --ignored"\n' + "\n".join(rows))
        self.flags = ["--bin-dir", str(self.bin), "--suite", str(self.suite)]

    def program(self, path, body):
        path.write_text("""#!/bin/sh
set -eu
test "$HOME" = "$TMPDIR"
test -z "${CARGO_TARGET_DIR-}${MONARR_STORAGE_SOCKET-}${MYCELIUM_SYNTHETIC_LAB-}"
""" + body + "\n")
        path.chmod(0o700)

    def test_cli_flags_must_be_paired(self):
        for incomplete in (self.flags[:2], self.flags[2:]):
            result = subprocess.run([sys.executable, "-B", services.__file__, *incomplete],
                                    cwd=self.root, env={"PATH": os.defpath, "HOME": str(self.root)},
                                    capture_output=True, timeout=10)
            self.assertEqual(result.returncode, 2)
            self.assertIn(b"--bin-dir and --suite", result.stderr)

    def test_explicit_artifacts_without_build_or_inherited_settings(self):
        original = rewards.DAEMON
        output = io.StringIO()

        def run(suite, **kwargs):
            self.assertEqual(suite, self.suite)
            self.assertEqual(set(os.environ), {"PATH", "TMPDIR", "HOME", "TOKIO_WORKER_THREADS"})
            return kwargs

        def wallet(suite, args):
            self.assertEqual(rewards.DAEMON, self.bin / "myceliumd")
            self.assertTrue(args.pack and args.managed)
            self.assertEqual(args.scheduled, args.wallet_service)
            if args.received or args.corrections:
                self.assertTrue(args.received and args.corrections and args.wallet_service)
                return run(suite, received=args.received, corrections=args.corrections)
            return run(suite, wallet_service=args.wallet_service)

        fake_env = dict(HOME=str(self.root), CARGO_TARGET_DIR="unwanted",
                        MYCELIUM_SYNTHETIC_LAB="unexpected", MONARR_STORAGE_SOCKET="unexpected")
        prior_mask = os.umask(0o077)
        try:
            with patch.dict(os.environ, fake_env, clear=True), patch.object(sys, "argv", ["test", *self.flags]), \
                    patch.object(services.handoff, "build", side_effect=AssertionError("unexpected build")), \
                    patch.object(services.mycelium_prefix_check, "check", side_effect=run), \
                    patch.object(services.handoff, "run_built", side_effect=run), \
                    patch.object(rewards, "run_built", side_effect=wallet), \
                    redirect_stderr(io.StringIO()), redirect_stdout(output):
                services.main()
        finally:
            os.umask(prior_mask)
        result = json.loads(output.getvalue())
        self.assertEqual(result["prefix"], {})
        self.assertEqual(result["direct"], {"service": True})
        self.assertEqual(result["integrated"], {"via_monarr": True, "renew": True})
        self.assertEqual(result["same_lease"], {"wallet_service": False})
        self.assertEqual(result["rewards"], {"wallet_service": True})
        self.assertEqual(result["received"], {"received": True, "corrections": True})
        self.assertEqual(result["executable_sha256"],
                         services.fingerprint(services.artifacts(self.bin, self.suite)))
        self.assertEqual(rewards.DAEMON, original)

    def test_overnight_pins_binaries_before_wait_and_accepts_only_expected_days(self):
        import verify_mycelium_daily as daily
        boundary = 21001 * daily.DAY
        result = dict(renewal=dict(actual_utc_midnight=True,
                                   epoch_quorum=dict(published_days=[21000, 21001],
                                                     operator_provisioned_epochs=False)))
        with patch.object(daily, "time") as clock, redirect_stderr(io.StringIO()), \
                patch.object(services.handoff, "run_built", return_value=result) as run:
            clock.time.side_effect = [boundary - t for t in (900, 900, 600, 600, 600)]
            report = daily._overnight(self.suite, via_monarr=True)
            clock.sleep.assert_called_once_with(300)
            run.assert_called_once_with(self.suite, midnight_quorum=True, via_monarr=True, prebound_episode=True)
            self.assertFalse(report["separate_hosts"])
            self.assertEqual(report["executable_sha256"], services.fingerprint(services.artifacts(self.bin, self.suite)))

    def test_overnight_never_runs_changed_binary_or_a_late_start(self):
        import verify_mycelium_daily as daily
        boundary = 21001 * daily.DAY
        for end, reason in [(10, "window"), (600, "changed")]:
            with self.subTest(end=end), redirect_stderr(io.StringIO()), \
                    patch.object(daily, "time") as clock, patch.object(daily, "_warmup") as warmup, \
                    patch.object(services.handoff, "run_built") as run:
                clock.time.side_effect = [boundary - t for t in (900, 900, end, end)]
                clock.sleep.side_effect = lambda _: self.program(self.suite, "exit 1")
                with self.assertRaisesRegex(RuntimeError, reason):
                    daily._overnight(self.suite, via_monarr=True)
                run.assert_not_called()
                warmup.assert_not_called()
                self.program(self.suite, "exit 0")

    def test_membership_suite_has_separate_identity_and_frozen_fingerprints(self):
        from verify_mycelium_quorum import prebuilt
        member = self.deps / "monarr_swarm-0123456789abcdef"
        os.link(self.suite, member)
        with self.assertRaises(ValueError):
            prebuilt(self.bin, self.suite, member)
        member.unlink()
        self.program(member, "echo 'live::tests::lab::member_key: test'")
        self.program(self.suite, "echo 'pair::tests::lab::prepare: test'\necho 'pair::tests::lab::transfer: test'")
        with self.assertRaisesRegex(ValueError, "Missing membership"):
            prebuilt(self.bin, self.suite, member)
        self.program(member, "\n".join(f"echo 'live::tests::lab::{case}: test'"
                                        for case in ("member_key", "member_renew", "quorum_setup")))
        suite, relay, pair, confirm = prebuilt(self.bin, self.suite, member)
        self.assertEqual((suite, relay, pair), (member, self.bin / "mycelium-renewald", self.suite))
        self.assertEqual(set(confirm()), {*services.PROGRAMS, "membership_helper", "test_helper"})
        self.program(member, "echo 'changed'")
        with self.assertRaisesRegex(RuntimeError, "changed"):
            confirm()

    def test_mixed_or_aliased_tree_refused(self):
        alias = self.root / "alias"
        alias.symlink_to(self.bin)
        wrong = self.root / "deps"
        wrong.mkdir(mode=0o700)
        for directory, helper in [
            (alias, self.suite), (self.bin, wrong / self.suite.name),
            (self.bin, self.deps / "monarr_swarm-0123456789abcdef"),
            (self.bin, self.bin / "myceliumd"), (self.bin, self.deps / "myceliumd-*.d")
        ]:
            with self.subTest(directory=directory, helper=helper), self.assertRaises(ValueError):
                services.artifacts(directory, helper)
        path = self.bin / "monarrbt"
        path.unlink()
        with self.assertRaises(FileNotFoundError):
            services.artifacts(self.bin, self.suite)
        path.symlink_to(self.suite)
        with self.assertRaises(ValueError):
            services.artifacts(self.bin, self.suite)
        path.unlink()
        os.link(self.bin / "monarr", path)
        with self.assertRaises(ValueError):
            services.artifacts(self.bin, self.suite)

    def test_permissions_and_file_type(self):
        for mode in (0o600, 0o777):
            self.suite.chmod(mode)
            with self.subTest(mode=mode), self.assertRaises(ValueError):
                services.artifacts(self.bin, self.suite)
        self.suite.unlink()
        os.mkfifo(self.suite, mode=0o700)
        with self.assertRaises(ValueError):
            services.artifacts(self.bin, self.suite)

    def test_old_suite_rejected_before_handoff(self):
        self.program(self.suite, "echo 'auth::testing::handoff_lab::prepare: test'")
        with patch.object(services.handoff, "run_built") as run, self.assertRaisesRegex(RuntimeError, "lacks"):
            services.verify(self.suite)
        run.assert_not_called()

    def test_changed_binary_halts_subsequent_exercises(self):
        def change(*args, **kwargs):
            self.program(self.bin / "monarr", "exit 1")
            return {}
        with patch.object(services.mycelium_prefix_check, "check", side_effect=change) as run, \
                patch.object(services.handoff, "run_built") as handoff, \
                redirect_stderr(io.StringIO()), self.assertRaisesRegex(RuntimeError, "changed"):
            services.verify(self.suite)
        run.assert_called_once_with(self.suite)
        handoff.assert_not_called()


if __name__ == "__main__":
    unittest.main()
