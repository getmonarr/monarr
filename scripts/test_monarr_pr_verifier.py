#!/usr/bin/env python3
"""Unit tests for scripts/monarr_pr_verifier.py."""

import gzip
import os
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

SCRIPTS_DIR = os.path.dirname(os.path.abspath(__file__))
if SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, SCRIPTS_DIR)

import monarr_pr_verifier as verifier


class TestDetermineChecks(unittest.TestCase):
    def _cmds(self, changed_files):
        return [cmd for _, cmd in verifier.determine_checks(changed_files)]

    def test_bt_change_schedules_clippy_chaos_and_swarm_conformance(self):
        cmds = self._cmds(["crates/monarr-bt/src/swarm.rs"])
        self.assertIn(
            [
                "cargo",
                "clippy",
                "-p",
                "monarr-bt",
                "--all-targets",
                "--all-features",
                "--",
                "-D",
                "warnings",
            ],
            cmds,
        )
        self.assertIn(
            ["cargo", "test", "-p", "monarr-bt", "--all-features", "--test", "chaos_conformance"],
            cmds,
        )
        self.assertIn(
            ["cargo", "test", "-p", "monarr-bt", "--test", "swarm_conformance"],
            cmds,
        )

    def test_all_bt_chaos_trigger_paths_schedule_chaos_suite(self):
        trigger_paths = (
            "crates/monarr-bt/src/lib.rs",
            "crates/monarr-metainfo/src/lib.rs",
            "crates/monarr-storage/src/lib.rs",
            "crates/monarr-core/src/lib.rs",
            "Cargo.toml",
            "Cargo.lock",
        )
        expected_chaos = [
            "cargo",
            "test",
            "-p",
            "monarr-bt",
            "--all-features",
            "--test",
            "chaos_conformance",
        ]
        for path in trigger_paths:
            with self.subTest(path=path):
                cmds = self._cmds([path])
                self.assertIn(expected_chaos, cmds)

    def test_ui_css_change_does_not_schedule_chaos_conformance(self):
        cmds = self._cmds(["crates/monarr-ui/styles/04-views.css"])
        joined = [" ".join(c) for c in cmds]
        self.assertFalse(any("chaos_conformance" in c for c in joined))
        self.assertFalse(any("swarm_conformance" in c for c in joined))
        self.assertFalse(any("clippy -p monarr-bt" in c for c in joined))

    def test_verifier_change_schedules_py_compile_and_unittest(self):
        for path in ("scripts/monarr_pr_verifier.py", "scripts/test_monarr_pr_verifier.py"):
            with self.subTest(path=path):
                cmds = self._cmds([path])
                self.assertIn(
                    [sys.executable, "-m", "py_compile", "scripts/monarr_pr_verifier.py"],
                    cmds,
                )
                self.assertIn(
                    [sys.executable, "-m", "unittest", "scripts/test_monarr_pr_verifier.py", "-v"],
                    cmds,
                )


class TestWasmGzipCapWithGlobeJs(unittest.TestCase):
    def _write_assets(self, root_dir, asset_payloads, globe_payload):
        ui_dir = os.path.join(root_dir, "crates", "monarr-web", "src", "ui")
        dist_dir = os.path.join(ui_dir, "dist")
        os.makedirs(dist_dir, exist_ok=True)
        for name, content in asset_payloads.items():
            with open(os.path.join(dist_dir, name), "wb") as fh:
                fh.write(content)
        globe_path = os.path.join(ui_dir, "globe.js")
        if globe_payload is not None:
            with open(globe_path, "wb") as fh:
                fh.write(globe_payload)
        return dist_dir, globe_path

    def test_includes_globe_js_and_rejects_when_combined_exceeds_limit(self):
        # Deterministic incompressible-ish pseudo-random bytes so gzip size is predictable.
        small_assets = {name: f"asset-{name}".encode("utf-8") for name in verifier.WASM_DIST_ASSET_NAMES}
        globe_bytes = bytes((i * 73 + 19) % 256 for i in range(4096))

        with tempfile.TemporaryDirectory() as tmp:
            dist_dir, _ = self._write_assets(tmp, small_assets, globe_bytes)
            dist_only_total = sum(
                len(gzip.compress(payload, compresslevel=9)) for payload in small_assets.values()
            )
            globe_gz = len(gzip.compress(globe_bytes, compresslevel=9))
            combined_total = dist_only_total + globe_gz

            # Passing at exact combined total
            total, breakdown = verifier.check_wasm_dist_gzip_cap(dist_dir, limit_bytes=combined_total)
            self.assertEqual(total, combined_total)
            self.assertIn("globe.js", breakdown)
            self.assertEqual(breakdown["globe.js"], globe_gz)

            # Rejecting when 4 assets alone fit under the limit, but 4 assets + globe.js exceed it
            tight_limit = dist_only_total + globe_gz - 1
            self.assertGreater(tight_limit, dist_only_total)
            with self.assertRaises(RuntimeError) as ctx:
                verifier.check_wasm_dist_gzip_cap(dist_dir, limit_bytes=tight_limit)
            self.assertIn("globe.js", str(ctx.exception))

    def test_rejects_when_globe_js_is_missing(self):
        small_assets = {name: b"ok" for name in verifier.WASM_DIST_ASSET_NAMES}
        with tempfile.TemporaryDirectory() as tmp:
            dist_dir, _ = self._write_assets(tmp, small_assets, globe_payload=None)
            with self.assertRaises(RuntimeError) as ctx:
                verifier.check_wasm_dist_gzip_cap(dist_dir, limit_bytes=1_048_576)
            self.assertIn("globe.js", str(ctx.exception))

    def test_inline_wasm_cap_check_py_includes_globe_js(self):
        small_assets = {name: b"ok" for name in verifier.WASM_DIST_ASSET_NAMES}
        with tempfile.TemporaryDirectory() as tmp:
            self._write_assets(tmp, small_assets, globe_payload=b"console.log('globe');")
            proc = subprocess.run(
                [sys.executable, "-c", verifier._WASM_CAP_CHECK_PY],
                cwd=tmp,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("globe.js", proc.stdout)

        # Verify inline script fails closed when globe.js is absent
        with tempfile.TemporaryDirectory() as tmp:
            self._write_assets(tmp, small_assets, globe_payload=None)
            proc = subprocess.run(
                [sys.executable, "-c", verifier._WASM_CAP_CHECK_PY],
                cwd=tmp,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("globe.js", proc.stderr)


class TestSubprocessEnvProxyStripping(unittest.TestCase):
    def test_strip_proxies_removes_all_proxy_vars_and_sets_chaos_seed(self):
        injected = {
            "HTTP_PROXY": "http://127.0.0.1:9999",
            "HTTPS_PROXY": "http://127.0.0.1:9999",
            "http_proxy": "http://127.0.0.1:9999",
            "https_proxy": "http://127.0.0.1:9999",
            "ALL_PROXY": "socks5://127.0.0.1:9999",
            "all_proxy": "socks5://127.0.0.1:9999",
            "CARGO_TARGET_DIR": "/tmp/shared-target",
        }
        with mock.patch.dict(os.environ, injected, clear=False):
            env = verifier.build_subprocess_env(
                repo_dir="/tmp/repo",
                preserve_target_dir=True,
                strip_proxies=True,
                chaos_seed=verifier.BT_CHAOS_DEFAULT_SEED,
            )
            for var in verifier.PROXY_ENV_VARS:
                self.assertNotIn(var, env)
            self.assertIn("127.0.0.1", env["NO_PROXY"])
            self.assertIn("localhost", env["NO_PROXY"])
            self.assertEqual(env["CHAOS_SEED"], verifier.BT_CHAOS_DEFAULT_SEED)
            self.assertEqual(env["CARGO_TARGET_DIR"], "/tmp/shared-target")

            env_default = verifier.build_subprocess_env(repo_dir="/tmp/repo", strip_proxies=False)
            self.assertEqual(env_default["HTTP_PROXY"], "http://127.0.0.1:9999")
            self.assertNotIn("CHAOS_SEED", env_default)


if __name__ == "__main__":
    unittest.main()
